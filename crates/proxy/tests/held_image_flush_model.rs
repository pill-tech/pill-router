//! An exhaustive model of where a Responses `image_generation_call` image
//! lands. Every input of up to `N` items over a small alphabet, with one
//! `image_generation_call` inserted at every position, is parsed, signed
//! for the target family as the engine does on a translation, built for
//! Anthropic, Chat and Gemini, and checked against each wire's tool-call
//! rule.
//! An input counts as invalid only when it fails while the same input
//! without the image passes: the image itself broke it.
//!
//! The same inputs are swept again with each `function_call_output` in
//! turn holding an `input_image` in its `output`: the parser lifts it to a
//! user image held like a generated one, so it must reach every wire and
//! never break a tool turn.
//!
//! An Anthropic client's turns are swept too ([`ATok`]): every sequence
//! of tool uses, tool results, text, thinking and empty messages, sent
//! with each block in a message of its own (split) and with consecutive
//! same-role blocks in one message (unsplit), with each `tool_result` in
//! turn holding an `image`. The parser lifts it after the run of results,
//! which may go on over several user messages, so the build for every
//! wire must keep it and never break a tool turn.
//!
//! A chat client's messages are swept the same way ([`CTok`]): tool
//! calls, `tool` messages, text, assistant messages that add only
//! thinking or blank text, or nothing, and user messages that add
//! nothing, with each `tool` message in turn holding an `image_url`.
//!
//! - Anthropic: after merging consecutive same-role messages (the server
//!   does), every assistant `tool_use` is answered by `tool_result` blocks
//!   at the start of the next user message.
//! - Chat: every assistant `tool_calls` message is followed directly by a
//!   `tool` message for each call.
//! - Gemini: a model content with N `functionCall` parts is followed
//!   directly by a `user` content of exactly N `functionResponse` parts
//!   and nothing else, and every content with a `functionResponse` is
//!   such an answer (400 INVALID_ARGUMENT otherwise: "the number of
//!   function response parts is equal to the number of function call
//!   parts of the function call turn").

use pill_router_core::signatures::{SignatureNamespace, ThoughtSignatureStore};
use pill_router_core::{ApiDialect, ModelFamily};
use pill_router_proxy::dialect::{build_request, parse_request};
use pill_router_proxy::thinking::sanitize_signatures;
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug)]
enum Tok {
    Fc1,
    Fc2,
    Fco1,
    Fco2,
    /// A `reasoning` item with no `encrypted_content`.
    Reasoning,
    /// A `reasoning` item with `encrypted_content`.
    ReasoningEnc,
    User,
    Assistant,
    UserEmpty,
    AssistantEmpty,
    /// An assistant message holding one empty `output_text`.
    AssistantEmptyText,
    Developer,
    System,
}

const ALPHABET: &[Tok] = &[
    Tok::Fc1,
    Tok::Fc2,
    Tok::Fco1,
    Tok::Fco2,
    Tok::Reasoning,
    Tok::ReasoningEnc,
    Tok::User,
    Tok::Assistant,
    Tok::UserEmpty,
    Tok::AssistantEmpty,
    Tok::AssistantEmptyText,
    Tok::Developer,
    Tok::System,
];

/// The committed test's alphabet, trimmed so that it runs in seconds. The
/// tokens left out add no part (an empty assistant message, `developer`,
/// `system`, like the empty user message kept) or act as one kept does on
/// every wire (signed reasoning: the Anthropic and Gemini runs strip its
/// foreign signature; the Chat run keeps it, and the Chat writer drops every
/// thinking part anyway). With no signed token here, the strip is pinned
/// by the full sweep and the engine test, not by this alphabet. An
/// assistant message holding only empty text is kept: it adds a canonical
/// turn that Gemini and chat never send (G4).
const COMMITTED: &[Tok] = &[
    Tok::Fc1,
    Tok::Fc2,
    Tok::Fco1,
    Tok::Fco2,
    Tok::Reasoning,
    Tok::User,
    Tok::Assistant,
    Tok::UserEmpty,
    Tok::AssistantEmptyText,
];

type Check = fn(&[Value], &ThoughtSignatureStore) -> Result<Value, String>;

fn item(t: Tok) -> Value {
    let msg =
        |role: &str, content: Value| json!({"type": "message", "role": role, "content": content});
    let text = |s: &str| json!([{"type": "input_text", "text": s}]);
    match t {
        Tok::Fc1 | Tok::Fc2 => {
            let id = if matches!(t, Tok::Fc1) { "c1" } else { "c2" };
            json!({"type": "function_call", "call_id": id, "name": "f", "arguments": "{}"})
        }
        Tok::Fco1 | Tok::Fco2 => {
            let id = if matches!(t, Tok::Fco1) { "c1" } else { "c2" };
            json!({"type": "function_call_output", "call_id": id, "output": "ok"})
        }
        Tok::Reasoning => {
            json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": "r"}]})
        }
        Tok::ReasoningEnc => json!({"type": "reasoning",
            "summary": [{"type": "summary_text", "text": "r"}], "encrypted_content": "gAAA"}),
        Tok::User => msg("user", text("u")),
        Tok::Assistant => msg("assistant", json!([{"type": "output_text", "text": "a"}])),
        Tok::UserEmpty => msg("user", json!([])),
        Tok::AssistantEmpty => msg("assistant", json!([])),
        Tok::AssistantEmptyText => msg("assistant", json!([{"type": "output_text", "text": ""}])),
        Tok::Developer => msg("developer", text("d")),
        Tok::System => msg("system", text("s")),
    }
}

fn igc() -> Value {
    json!({"type": "image_generation_call", "id": "ig_1", "result": "iVBORw0KGgo="})
}

/// The base64 of the image a tool output holds (a lifted image).
const LIFTED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAE=";

/// A `function_call_output`'s `output` holding text and an image.
fn output_with_image() -> Value {
    json!([{"type": "input_text", "text": "ok"},
        {"type": "input_image", "image_url": format!("data:image/png;base64,{LIFTED}")}])
}

fn built(
    input: &[Value],
    wire: ApiDialect,
    family: ModelFamily,
    model: &str,
    store: &ThoughtSignatureStore,
) -> Result<Value, String> {
    let body = json!({"model": "m", "input": input});
    let mut req = parse_request(ApiDialect::OpenaiResponses, &body)?;
    // The engine's step on a translation: a signature the target family
    // cannot replay is stripped (an OpenAI one, for Anthropic), so the
    // Anthropic writer drops that thinking. Chat keeps it, but its writer
    // sends no thinking at all.
    sanitize_signatures(&mut req, family, "m", SignatureNamespace::Private, store);
    build_request(wire, &req, model).map_err(|e| e.to_string())
}

fn ids(blocks: &[Value], ty: &str, key: &str) -> Vec<String> {
    blocks
        .iter()
        .filter(|b| b["type"] == ty)
        .map(|b| b[key].as_str().unwrap_or_default().to_string())
        .collect()
}

fn anthropic_ok(input: &[Value], store: &ThoughtSignatureStore) -> Result<Value, String> {
    anthropic_valid(built(
        input,
        ApiDialect::AnthropicMessages,
        ModelFamily::Claude,
        "claude-sonnet-4-5",
        store,
    )?)
}

/// Whether Anthropic body `v` keeps the tool-call rule.
fn anthropic_valid(v: Value) -> Result<Value, String> {
    // The server merges consecutive same-role messages.
    let mut merged: Vec<(String, Vec<Value>)> = Vec::new();
    for m in v["messages"].as_array().into_iter().flatten() {
        let role = m["role"].as_str().unwrap_or_default().to_string();
        let blocks = m["content"].as_array().cloned().unwrap_or_default();
        match merged.last_mut() {
            Some((r, b)) if *r == role => b.extend(blocks),
            _ => merged.push((role, blocks)),
        }
    }
    for (i, (role, blocks)) in merged.iter().enumerate() {
        if role == "user"
            && let Some(first_other) = blocks.iter().position(|b| b["type"] != "tool_result")
            && blocks[first_other..]
                .iter()
                .any(|b| b["type"] == "tool_result")
        {
            return Err(format!("a tool_result after another block: {v}"));
        }
        let calls = ids(blocks, "tool_use", "id");
        if role != "assistant" || calls.is_empty() {
            continue;
        }
        let Some((next_role, next)) = merged.get(i + 1) else {
            return Err(format!("unanswered tool_use: {v}"));
        };
        let lead = next.iter().take_while(|b| b["type"] == "tool_result");
        let answered: HashSet<&str> = lead.filter_map(|b| b["tool_use_id"].as_str()).collect();
        if next_role != "user" || calls.iter().any(|c| !answered.contains(c.as_str())) {
            return Err(format!("tool_use not answered first: {v}"));
        }
    }
    Ok(v)
}

fn gemini_ok(input: &[Value], store: &ThoughtSignatureStore) -> Result<Value, String> {
    gemini_valid(built(
        input,
        ApiDialect::GeminiNative,
        ModelFamily::Gemini,
        "gemini-2.5-pro",
        store,
    )?)
}

/// Whether Gemini body `v` keeps the function-call rule: each model
/// content with N `functionCall` parts is followed directly by a `user`
/// content of exactly N parts, all `functionResponse`, and no other
/// content holds a `functionResponse`.
fn gemini_valid(v: Value) -> Result<Value, String> {
    let contents = v["contents"].as_array().cloned().unwrap_or_default();
    let count = |c: &Value, k: &str| {
        c["parts"]
            .as_array()
            .map_or(0, |p| p.iter().filter(|p| p.get(k).is_some()).count())
    };
    let mut answers = HashSet::new();
    for (i, c) in contents.iter().enumerate() {
        let calls = count(c, "functionCall");
        if c["role"] != "model" || calls == 0 {
            continue;
        }
        let Some(next) = contents.get(i + 1) else {
            return Err(format!("unanswered functionCall: {v}"));
        };
        let parts = next["parts"].as_array().map_or(0, Vec::len);
        if next["role"] != "user" || count(next, "functionResponse") != calls || parts != calls {
            return Err(format!(
                "{calls} functionCall not answered by exactly {calls} functionResponse: {v}"
            ));
        }
        answers.insert(i + 1);
    }
    for (i, c) in contents.iter().enumerate() {
        if count(c, "functionResponse") > 0 && !answers.contains(&i) {
            return Err(format!("a functionResponse outside an answer: {v}"));
        }
    }
    Ok(v)
}

/// G1 on Gemini body `v`, for any input (a well-formed tool turn or
/// not): no content holds a `functionResponse` beside another part, and
/// no two adjacent `user` contents both hold one, since the responses of
/// a run of user messages go in one content. A model turn that adds no
/// content (only unsigned thinking, or only empty text, say) must not
/// split that run, so no content holds an empty text part that is not a
/// thought (G4: it is never sent).
fn gemini_g1(v: Value) -> Result<Value, String> {
    let contents = v["contents"].as_array().cloned().unwrap_or_default();
    let empty_text = |p: &Value| p["text"] == "" && p.get("thought").is_none();
    if contents.iter().any(|c| {
        c["parts"]
            .as_array()
            .is_some_and(|p| p.iter().any(empty_text))
    }) {
        return Err(format!("an empty text part: {v}"));
    }
    let responses = |c: &Value| {
        c["parts"].as_array().map_or(0, |p| {
            p.iter()
                .filter(|p| p.get("functionResponse").is_some())
                .count()
        })
    };
    for (i, c) in contents.iter().enumerate() {
        let n = responses(c);
        if n > 0 && c["parts"].as_array().map_or(0, Vec::len) != n {
            return Err(format!("a functionResponse beside another part: {v}"));
        }
        if n > 0
            && c["role"] == "user"
            && contents
                .get(i + 1)
                .is_some_and(|d| d["role"] == "user" && responses(d) > 0)
        {
            return Err(format!("a tool answer split over two contents: {v}"));
        }
    }
    Ok(v)
}

/// Whether chat body `v` holds no empty assistant message (no content and
/// no tool calls), which would orphan the `tool` messages after it.
fn chat_no_empty_assistant(v: Value) -> Result<Value, String> {
    let empty = |m: &Value| {
        m["role"] == "assistant"
            && m["tool_calls"].as_array().is_none_or(Vec::is_empty)
            && m["content"].as_str().is_none_or(str::is_empty)
            && !m["content"].is_array()
    };
    if v["messages"].as_array().into_iter().flatten().any(empty) {
        return Err(format!("an empty assistant message: {v}"));
    }
    Ok(v)
}

fn chat_ok(input: &[Value], store: &ThoughtSignatureStore) -> Result<Value, String> {
    chat_valid(built(
        input,
        ApiDialect::OpenaiChat,
        ModelFamily::Openai,
        "gpt-5",
        store,
    )?)
}

/// Whether chat body `v` keeps the tool-call rule.
fn chat_valid(v: Value) -> Result<Value, String> {
    let msgs = v["messages"].as_array().cloned().unwrap_or_default();
    for (i, m) in msgs.iter().enumerate() {
        let calls = ids(
            m["tool_calls"].as_array().map(Vec::as_slice).unwrap_or(&[]),
            "function",
            "id",
        );
        if m["role"] != "assistant" || calls.is_empty() {
            continue;
        }
        let answered: HashSet<&str> = msgs[i + 1..]
            .iter()
            .take_while(|n| n["role"] == "tool")
            .filter_map(|n| n["tool_call_id"].as_str())
            .collect();
        if calls.iter().any(|c| !answered.contains(c.as_str())) {
            return Err(format!("tool_calls not answered directly: {v}"));
        }
    }
    Ok(v)
}

#[derive(Default, Debug)]
struct Counts {
    /// Image-free inputs.
    inputs: usize,
    /// Image-free inputs that already fail, per wire (not the image's doing).
    base_invalid: [usize; 3],
    /// Inputs with the image that fail while the image-free one passes.
    with_image: usize,
    invalid: [usize; 3],
    /// Inputs with a tool output's image (one per `function_call_output`).
    lifted: usize,
    /// Of those, the ones whose build fails or lacks the image while the
    /// image-free one passes.
    lift_invalid: [usize; 3],
    /// Image-free inputs whose Gemini build splits or mixes a tool answer
    /// ([`gemini_g1`]), and whose chat build holds an empty assistant
    /// message ([`chat_no_empty_assistant`]): every input, valid or not.
    g1_invalid: [usize; 2],
    examples: Vec<String>,
}

impl Counts {
    fn add(&mut self, o: Counts) {
        self.inputs += o.inputs;
        self.with_image += o.with_image;
        self.lifted += o.lifted;
        for w in 0..3 {
            self.base_invalid[w] += o.base_invalid[w];
            self.invalid[w] += o.invalid[w];
            self.lift_invalid[w] += o.lift_invalid[w];
        }
        for w in 0..2 {
            self.g1_invalid[w] += o.g1_invalid[w];
        }
        self.examples.extend(o.examples);
        self.examples.truncate(8);
    }
}

/// Every sequence of 1..=`max_len` tokens starting with `first`.
fn sweep_from(first: Tok, alphabet: &[Tok], max_len: usize) -> Counts {
    let store = ThoughtSignatureStore::new(64, None);
    let checks: [Check; 3] = [anthropic_ok, chat_ok, gemini_ok];
    let mut c = Counts::default();
    for len in 1..=max_len {
        // An odometer over the tail.
        let mut digits = vec![0usize; len - 1];
        loop {
            let seq: Vec<Tok> = std::iter::once(first)
                .chain(digits.iter().map(|&d| alphabet[d]))
                .collect();
            let items: Vec<Value> = seq.iter().map(|&t| item(t)).collect();
            c.inputs += 1;
            let base: Vec<bool> = checks.iter().map(|f| f(&items, &store).is_ok()).collect();
            // G1 on image-free input, whatever else is wrong with it.
            let g1 = [
                built(
                    &items,
                    ApiDialect::GeminiNative,
                    ModelFamily::Gemini,
                    "gemini-2.5-pro",
                    &store,
                )
                .and_then(gemini_g1),
                built(
                    &items,
                    ApiDialect::OpenaiChat,
                    ModelFamily::Openai,
                    "gpt-5",
                    &store,
                )
                .and_then(chat_no_empty_assistant),
            ];
            for (w, r) in g1.into_iter().enumerate() {
                if let Err(e) = r {
                    c.g1_invalid[w] += 1;
                    if c.examples.len() < 8 {
                        c.examples.push(format!("{seq:?} image-free: {e}"));
                    }
                }
            }
            for (w, ok) in base.iter().enumerate() {
                if !ok {
                    c.base_invalid[w] += 1;
                }
            }
            // One image suffices: no flush decision reads the held images
            // (the lookahead skips image items), so n images are n
            // independent one-image placements.
            for pos in 0..=items.len() {
                let mut with = items.clone();
                with.insert(pos, igc());
                c.with_image += 1;
                for (w, f) in checks.iter().enumerate() {
                    if !base[w] {
                        continue;
                    }
                    if let Err(e) = f(&with, &store) {
                        c.invalid[w] += 1;
                        if c.examples.len() < 8 {
                            c.examples.push(format!("{seq:?} image at {pos}: {e}"));
                        }
                    }
                }
            }
            // A tool output's image, lifted: each `function_call_output`
            // in turn holds one. It must reach the wire, never between an
            // assistant turn's calls and their results.
            for (pos, t) in seq.iter().enumerate() {
                if !matches!(t, Tok::Fco1 | Tok::Fco2) {
                    continue;
                }
                let mut with = items.clone();
                with[pos]["output"] = output_with_image();
                c.lifted += 1;
                for (w, f) in checks.iter().enumerate() {
                    if !base[w] {
                        continue;
                    }
                    let err = match f(&with, &store) {
                        Ok(v) if v.to_string().contains(LIFTED) => continue,
                        Ok(v) => format!("the image was dropped: {v}"),
                        Err(e) => e,
                    };
                    c.lift_invalid[w] += 1;
                    if c.examples.len() < 8 {
                        c.examples
                            .push(format!("{seq:?} image in output {pos}: {err}"));
                    }
                }
            }
            let mut k = 0;
            while k < digits.len() {
                digits[k] += 1;
                if digits[k] < alphabet.len() {
                    break;
                }
                digits[k] = 0;
                k += 1;
            }
            if k == digits.len() {
                break;
            }
        }
    }
    c
}

fn sweep(alphabet: &[Tok], max_len: usize) -> Counts {
    let mut total = Counts::default();
    let parts: Vec<Counts> = std::thread::scope(|s| {
        let handles: Vec<_> = alphabet
            .iter()
            .map(|&first| s.spawn(move || sweep_from(first, alphabet, max_len)))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for p in parts {
        total.add(p);
    }
    println!(
        "inputs {} (+{} with an image, +{} with a tool output's image) · \
         base invalid anthropic {} chat {} gemini {} · invalid anthropic {} chat {} gemini {} · \
         lifted invalid anthropic {} chat {} gemini {} · g1 invalid gemini {} chat {}",
        total.inputs,
        total.with_image,
        total.lifted,
        total.base_invalid[0],
        total.base_invalid[1],
        total.base_invalid[2],
        total.invalid[0],
        total.invalid[1],
        total.invalid[2],
        total.lift_invalid[0],
        total.lift_invalid[1],
        total.lift_invalid[2],
        total.g1_invalid[0],
        total.g1_invalid[1],
    );
    total
}

/// One block (or empty message) of an Anthropic client's turns.
#[derive(Clone, Copy, Debug)]
enum ATok {
    /// An assistant `tool_use` with id `t1` / `t2`.
    Tu1,
    Tu2,
    /// A user `tool_result` for `t1` / `t2`.
    Tr1,
    Tr2,
    UText,
    AText,
    /// An assistant `thinking` block with no signature.
    AThinking,
    /// An assistant text block with empty text (string content `""` when
    /// split): no wire's assistant turn keeps it.
    AEmptyText,
    /// A user message with no blocks.
    UEmpty,
    /// A user message with string content (a text block when unsplit).
    UString,
}

const A_ALPHABET: &[ATok] = &[
    ATok::Tu1,
    ATok::Tu2,
    ATok::Tr1,
    ATok::Tr2,
    ATok::UText,
    ATok::AText,
    ATok::AThinking,
    ATok::AEmptyText,
    ATok::UEmpty,
    ATok::UString,
];

/// The committed test's Anthropic alphabet: a user string message acts
/// as a text block does.
const A_COMMITTED: &[ATok] = &[
    ATok::Tu1,
    ATok::Tu2,
    ATok::Tr1,
    ATok::Tr2,
    ATok::UText,
    ATok::AText,
    ATok::AThinking,
    ATok::AEmptyText,
    ATok::UEmpty,
];

/// The Anthropic messages for `seq`, each token in a message of its own
/// (`split`) or consecutive same-role tokens in one, with the tool result
/// at `image_at` holding text and an image.
fn anthropic_messages(seq: &[ATok], split: bool, image_at: Option<usize>) -> Vec<Value> {
    let mut msgs: Vec<(&str, Value)> = Vec::new();
    for (i, &t) in seq.iter().enumerate() {
        let result = |id: &str| {
            let content = if image_at == Some(i) {
                json!([{"type": "text", "text": "ok"}, {"type": "image",
                    "source": {"type": "base64", "media_type": "image/png", "data": LIFTED}}])
            } else {
                json!("ok")
            };
            json!({"type": "tool_result", "tool_use_id": id, "content": content})
        };
        let (role, block) = match t {
            ATok::Tu1 => (
                "assistant",
                Some(json!({"type": "tool_use", "id": "t1", "name": "f", "input": {}})),
            ),
            ATok::Tu2 => (
                "assistant",
                Some(json!({"type": "tool_use", "id": "t2", "name": "f", "input": {}})),
            ),
            ATok::Tr1 => ("user", Some(result("t1"))),
            ATok::Tr2 => ("user", Some(result("t2"))),
            ATok::UText | ATok::UString => ("user", Some(json!({"type": "text", "text": "u"}))),
            ATok::AText => ("assistant", Some(json!({"type": "text", "text": "a"}))),
            ATok::AThinking => (
                "assistant",
                Some(json!({"type": "thinking", "thinking": "t"})),
            ),
            ATok::AEmptyText => ("assistant", Some(json!({"type": "text", "text": ""}))),
            ATok::UEmpty => ("user", None),
        };
        match t {
            ATok::UString if split => {
                msgs.push((role, json!("u")));
                continue;
            }
            ATok::AEmptyText if split => {
                msgs.push((role, json!("")));
                continue;
            }
            _ => {}
        }
        let blocks = Value::Array(block.into_iter().collect());
        match msgs.last_mut() {
            Some((r, Value::Array(b))) if !split && *r == role => {
                b.extend(blocks.as_array().unwrap().iter().cloned())
            }
            _ => msgs.push((role, blocks)),
        }
    }
    msgs.into_iter()
        .map(|(role, content)| json!({"role": role, "content": content}))
        .collect()
}

/// The Anthropic client's body built for each wire, checked.
fn anthropic_client(messages: Vec<Value>) -> [Result<Value, String>; 3] {
    let body = json!({"model": "m", "max_tokens": 10, "messages": messages});
    let req = match parse_request(ApiDialect::AnthropicMessages, &body) {
        Ok(r) => r,
        Err(e) => return [Err(e.clone()), Err(e.clone()), Err(e)],
    };
    let build = |wire, model| build_request(wire, &req, model).map_err(|e| e.to_string());
    [
        build(ApiDialect::AnthropicMessages, "claude-sonnet-4-5").and_then(anthropic_valid),
        build(ApiDialect::OpenaiChat, "gpt-5").and_then(chat_valid),
        build(ApiDialect::GeminiNative, "gemini-2.5-pro").and_then(gemini_valid),
    ]
}

/// Every Anthropic sequence of 1..=`max_len` tokens starting with
/// `first`, split and unsplit, with each tool result in turn holding an
/// image (counted in [`Counts::lifted`] and [`Counts::lift_invalid`]).
fn anthropic_sweep_from(first: ATok, alphabet: &[ATok], max_len: usize) -> Counts {
    let mut c = Counts::default();
    for len in 1..=max_len {
        let mut digits = vec![0usize; len - 1];
        loop {
            let seq: Vec<ATok> = std::iter::once(first)
                .chain(digits.iter().map(|&d| alphabet[d]))
                .collect();
            for split in [false, true] {
                c.inputs += 1;
                let base = anthropic_client(anthropic_messages(&seq, split, None));
                for (w, r) in base.iter().enumerate() {
                    if r.is_err() {
                        c.base_invalid[w] += 1;
                    }
                }
                for (pos, t) in seq.iter().enumerate() {
                    if !matches!(t, ATok::Tr1 | ATok::Tr2) {
                        continue;
                    }
                    c.lifted += 1;
                    let with = anthropic_client(anthropic_messages(&seq, split, Some(pos)));
                    for (w, r) in with.into_iter().enumerate() {
                        if base[w].is_err() {
                            continue;
                        }
                        let err = match r {
                            Ok(v) if v.to_string().contains(LIFTED) => continue,
                            Ok(v) => format!("the image was dropped: {v}"),
                            Err(e) => e,
                        };
                        c.lift_invalid[w] += 1;
                        if c.examples.len() < 8 {
                            let how = if split { "split" } else { "unsplit" };
                            c.examples
                                .push(format!("{seq:?} {how}, image in result {pos}: {err}"));
                        }
                    }
                }
            }
            let mut k = 0;
            while k < digits.len() {
                digits[k] += 1;
                if digits[k] < alphabet.len() {
                    break;
                }
                digits[k] = 0;
                k += 1;
            }
            if k == digits.len() {
                break;
            }
        }
    }
    c
}

fn anthropic_sweep(alphabet: &[ATok], max_len: usize) -> Counts {
    let mut total = Counts::default();
    let parts: Vec<Counts> = std::thread::scope(|s| {
        let handles: Vec<_> = alphabet
            .iter()
            .map(|&first| s.spawn(move || anthropic_sweep_from(first, alphabet, max_len)))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for p in parts {
        total.add(p);
    }
    println!(
        "anthropic client: inputs {} (split and unsplit; +{} with a tool result's image) · \
         base invalid anthropic {} chat {} gemini {} · \
         lifted invalid anthropic {} chat {} gemini {}",
        total.inputs,
        total.lifted,
        total.base_invalid[0],
        total.base_invalid[1],
        total.base_invalid[2],
        total.lift_invalid[0],
        total.lift_invalid[1],
        total.lift_invalid[2],
    );
    total
}

/// One message of a chat client's turns.
#[derive(Clone, Copy, Debug)]
enum CTok {
    /// An assistant message calling `c1` and `c2`.
    Calls,
    /// A `tool` message for `c1` / `c2`.
    Tool1,
    Tool2,
    UText,
    AText,
    /// An assistant message with `content: ""`.
    AEmpty,
    /// An assistant message with `content: null`.
    ANull,
    /// An assistant message with only `reasoning_content` (`content:
    /// null`).
    AReasoning,
    System,
    /// An assistant message of only whitespace text, which the Anthropic
    /// writer drops (the chat and Gemini writers send it).
    ABlank,
    /// A user message with `content: ""`, which adds no part.
    UEmpty,
    /// A user message with `content: null`, which adds no part.
    UNull,
}

/// The full chat alphabet.
const C_ALPHABET: &[CTok] = &[
    CTok::Calls,
    CTok::Tool1,
    CTok::Tool2,
    CTok::UText,
    CTok::AText,
    CTok::AEmpty,
    CTok::ANull,
    CTok::AReasoning,
    CTok::System,
    CTok::ABlank,
    CTok::UEmpty,
    CTok::UNull,
];

/// The committed test's chat alphabet: the spec's tokens.
const C_COMMITTED: &[CTok] = &[
    CTok::Calls,
    CTok::Tool1,
    CTok::Tool2,
    CTok::UText,
    CTok::AText,
    CTok::AEmpty,
    CTok::ANull,
    CTok::AReasoning,
    CTok::System,
    CTok::UEmpty,
    CTok::UNull,
];

/// The chat messages for `seq`, with the `tool` message at `image_at`
/// holding text and an image.
fn chat_messages(seq: &[CTok], image_at: Option<usize>) -> Vec<Value> {
    let call = |id: &str| json!({"id": id, "type": "function", "function": {"name": "f", "arguments": "{}"}});
    seq.iter()
        .enumerate()
        .map(|(i, &t)| {
            let tool = |id: &str| {
                let content = if image_at == Some(i) {
                    json!([{"type": "text", "text": "ok"}, {"type": "image_url",
                        "image_url": {"url": format!("data:image/png;base64,{LIFTED}")}}])
                } else {
                    json!("ok")
                };
                json!({"role": "tool", "tool_call_id": id, "content": content})
            };
            match t {
                CTok::Calls => json!({"role": "assistant", "content": null,
                    "tool_calls": [call("c1"), call("c2")]}),
                CTok::Tool1 => tool("c1"),
                CTok::Tool2 => tool("c2"),
                CTok::UText => json!({"role": "user", "content": "u"}),
                CTok::AText => json!({"role": "assistant", "content": "a"}),
                CTok::AEmpty => json!({"role": "assistant", "content": ""}),
                CTok::ANull => json!({"role": "assistant", "content": null}),
                CTok::AReasoning => {
                    json!({"role": "assistant", "content": null, "reasoning_content": "r"})
                }
                CTok::System => json!({"role": "system", "content": "s"}),
                CTok::ABlank => json!({"role": "assistant", "content": " "}),
                CTok::UEmpty => json!({"role": "user", "content": ""}),
                CTok::UNull => json!({"role": "user", "content": null}),
            }
        })
        .collect()
}

/// The chat client's body built for each wire, checked.
fn chat_client(messages: Vec<Value>) -> [Result<Value, String>; 3] {
    let body = json!({"model": "m", "messages": messages});
    let req = match parse_request(ApiDialect::OpenaiChat, &body) {
        Ok(r) => r,
        Err(e) => return [Err(e.clone()), Err(e.clone()), Err(e)],
    };
    let build = |wire, model| build_request(wire, &req, model).map_err(|e| e.to_string());
    [
        build(ApiDialect::AnthropicMessages, "claude-sonnet-4-5").and_then(anthropic_valid),
        build(ApiDialect::OpenaiChat, "gpt-5").and_then(chat_valid),
        build(ApiDialect::GeminiNative, "gemini-2.5-pro").and_then(gemini_valid),
    ]
}

/// Every chat sequence of 1..=`max_len` tokens starting with `first`,
/// with each `tool` message in turn holding an image (counted in
/// [`Counts::lifted`] and [`Counts::lift_invalid`]).
fn chat_sweep_from(first: CTok, alphabet: &[CTok], max_len: usize) -> Counts {
    let mut c = Counts::default();
    for len in 1..=max_len {
        let mut digits = vec![0usize; len - 1];
        loop {
            let seq: Vec<CTok> = std::iter::once(first)
                .chain(digits.iter().map(|&d| alphabet[d]))
                .collect();
            c.inputs += 1;
            let base = chat_client(chat_messages(&seq, None));
            for (w, r) in base.iter().enumerate() {
                if r.is_err() {
                    c.base_invalid[w] += 1;
                }
            }
            for (pos, t) in seq.iter().enumerate() {
                if !matches!(t, CTok::Tool1 | CTok::Tool2) {
                    continue;
                }
                c.lifted += 1;
                let with = chat_client(chat_messages(&seq, Some(pos)));
                for (w, r) in with.into_iter().enumerate() {
                    if base[w].is_err() {
                        continue;
                    }
                    let err = match r {
                        Ok(v) if v.to_string().contains(LIFTED) => continue,
                        Ok(v) => format!("the image was dropped: {v}"),
                        Err(e) => e,
                    };
                    c.lift_invalid[w] += 1;
                    if c.examples.len() < 8 {
                        c.examples
                            .push(format!("{seq:?}, image in tool message {pos}: {err}"));
                    }
                }
            }
            let mut k = 0;
            while k < digits.len() {
                digits[k] += 1;
                if digits[k] < alphabet.len() {
                    break;
                }
                digits[k] = 0;
                k += 1;
            }
            if k == digits.len() {
                break;
            }
        }
    }
    c
}

fn chat_sweep(alphabet: &[CTok], max_len: usize) -> Counts {
    let mut total = Counts::default();
    let parts: Vec<Counts> = std::thread::scope(|s| {
        let handles: Vec<_> = alphabet
            .iter()
            .map(|&first| s.spawn(move || chat_sweep_from(first, alphabet, max_len)))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for p in parts {
        total.add(p);
    }
    println!(
        "chat client: inputs {} (+{} with a tool message's image) · \
         base invalid anthropic {} chat {} gemini {} · \
         lifted invalid anthropic {} chat {} gemini {}",
        total.inputs,
        total.lifted,
        total.base_invalid[0],
        total.base_invalid[1],
        total.base_invalid[2],
        total.lift_invalid[0],
        total.lift_invalid[1],
        total.lift_invalid[2],
    );
    total
}

/// The chat client's committed bound: up to five messages. Before, an
/// image was placed before every assistant message, so one with empty or
/// null content between the `tool` messages answering one turn (which
/// adds no part) left it inside the run (`user[tr c1, image, tr c2]`), and
/// one of only thinking, which the Anthropic writer drops, did the same,
/// as did a user message that adds no part (`content` of `""` or `null`).
#[test]
fn a_chat_tool_image_never_breaks_a_tool_turn() {
    let c = chat_sweep(C_COMMITTED, 5);
    assert!(c.lifted > 0);
    assert_eq!(c.lift_invalid, [0, 0, 0], "{:#?}", c.examples);
}

/// The chat client's full sweep: the whole chat alphabet up to seven
/// messages (slow: run with `--ignored` in release).
#[test]
#[ignore]
fn a_chat_tool_image_never_breaks_a_tool_turn_up_to_seven() {
    let c = chat_sweep(C_ALPHABET, 7);
    assert!(c.lifted > 0);
    assert_eq!(c.lift_invalid, [0, 0, 0], "{:#?}", c.examples);
}

/// The Anthropic client's committed bound: up to five tokens, split and
/// unsplit. Before, an image in a run split over two user messages was
/// placed inside the run (`[user: TR t1, image] [user: TR t2]`), which
/// both wires refuse.
#[test]
fn an_anthropic_tool_result_image_never_breaks_a_tool_turn() {
    let c = anthropic_sweep(A_COMMITTED, 5);
    assert!(c.lifted > 0);
    assert_eq!(c.lift_invalid, [0, 0, 0], "{:#?}", c.examples);
}

/// The committed bound: up to five items plus the image. G1 holds on
/// every image-free input too (before, a model turn with no Gemini part,
/// such as `Fc1 Fc2 Fco1 Reasoning Fco2`, split the tool answer).
#[test]
fn an_image_never_breaks_a_tool_turn_on_the_wire() {
    let c = sweep(COMMITTED, 5);
    assert!(c.inputs > 0);
    assert_eq!(c.g1_invalid, [0, 0], "{:#?}", c.examples);
    assert_eq!(c.invalid, [0, 0, 0], "{:#?}", c.examples);
    assert!(c.lifted > 0);
    assert_eq!(c.lift_invalid, [0, 0, 0], "{:#?}", c.examples);
}

/// The full sweep: the whole alphabet, up to seven items plus the image,
/// then the whole Anthropic alphabet up to seven tokens, split and
/// unsplit (slow: run with `--ignored` in release).
#[test]
#[ignore]
fn an_image_never_breaks_a_tool_turn_on_the_wire_up_to_seven() {
    let c = sweep(ALPHABET, 7);
    assert_eq!(c.g1_invalid, [0, 0], "{:#?}", c.examples);
    assert_eq!(c.invalid, [0, 0, 0], "{:#?}", c.examples);
    assert_eq!(c.lift_invalid, [0, 0, 0], "{:#?}", c.examples);
    let c = anthropic_sweep(A_ALPHABET, 7);
    assert!(c.lifted > 0);
    assert_eq!(c.lift_invalid, [0, 0, 0], "{:#?}", c.examples);
}

/// The function calls and responses of Gemini body `v`, by content:
/// `model[fc,fc] user[fr,fr]` as `["model:fc,fc", "user:fr,fr"]` (other
/// parts as `text`, `thought`, ...).
fn gemini_shape(v: &Value) -> Vec<String> {
    v["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let parts: Vec<&str> = c["parts"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| {
                    if p.get("functionCall").is_some() {
                        "fc"
                    } else if p.get("functionResponse").is_some() {
                        "fr"
                    } else if p.get("thought").is_some() {
                        "thought"
                    } else {
                        "text"
                    }
                })
                .collect();
            format!(
                "{}:{}",
                c["role"].as_str().unwrap_or_default(),
                parts.join(",")
            )
        })
        .collect()
}

/// F1: a model turn with no Gemini part between the results that answer
/// one turn's calls (`[fc c1, fc c2, fco c1, reasoning, fco c2]`, the
/// reasoning unsigned for Gemini) adds no content and splits no answer:
/// Gemini gets `model[fc,fc] user[fr,fr]`, and chat gets no empty
/// assistant message between the `tool` messages. Before, Gemini got
/// `model[fc,fc] user[fr] user[fr]` (a 400) and chat an empty assistant
/// message that orphaned the second `tool` message. The Responses client,
/// with the reasoning and with an empty assistant message.
#[test]
fn an_empty_model_turn_never_splits_a_tool_answer_from_responses() {
    let store = ThoughtSignatureStore::new(64, None);
    for between in [Tok::Reasoning, Tok::AssistantEmpty] {
        let seq = [Tok::User, Tok::Fc1, Tok::Fc2, Tok::Fco1, between, Tok::Fco2];
        let items: Vec<Value> = seq.iter().map(|&t| item(t)).collect();
        let g = gemini_ok(&items, &store).unwrap_or_else(|e| panic!("{seq:?}: {e}"));
        assert_eq!(
            gemini_shape(&g),
            ["user:text", "model:fc,fc", "user:fr,fr"],
            "{seq:?}: {g}"
        );
        chat_ok(&items, &store)
            .and_then(chat_no_empty_assistant)
            .unwrap_or_else(|e| panic!("{seq:?}: {e}"));
        anthropic_ok(&items, &store).unwrap_or_else(|e| panic!("{seq:?}: {e}"));
    }
    // The committed alphabet's own sequence, with no leading user turn.
    let items: Vec<Value> = [Tok::Fc1, Tok::Fc2, Tok::Fco1, Tok::Reasoning, Tok::Fco2]
        .iter()
        .map(|&t| item(t))
        .collect();
    let g = gemini_ok(&items, &store).unwrap();
    assert_eq!(gemini_shape(&g), ["model:fc,fc", "user:fr,fr"], "{g}");
    chat_ok(&items, &store).unwrap();
}

/// F1 for a chat client: an assistant message holding only
/// `reasoning_content` between two `tool` messages.
#[test]
fn an_empty_model_turn_never_splits_a_tool_answer_from_chat() {
    let call = |id: &str| json!({"id": id, "type": "function", "function": {"name": "f", "arguments": "{}"}});
    let body = json!({"model": "m", "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": null, "tool_calls": [call("c1"), call("c2")]},
        {"role": "tool", "tool_call_id": "c1", "content": "ok"},
        {"role": "assistant", "content": null, "reasoning_content": "thinking it over"},
        {"role": "tool", "tool_call_id": "c2", "content": "ok"}]});
    let req = parse_request(ApiDialect::OpenaiChat, &body).unwrap();
    let g = build_request(ApiDialect::GeminiNative, &req, "gemini-2.5-pro")
        .map_err(|e| e.to_string())
        .and_then(gemini_valid)
        .unwrap();
    assert_eq!(
        gemini_shape(&g),
        ["user:text", "model:fc,fc", "user:fr,fr"],
        "{g}"
    );
    build_request(ApiDialect::OpenaiChat, &req, "gpt-5")
        .map_err(|e| e.to_string())
        .and_then(chat_valid)
        .and_then(chat_no_empty_assistant)
        .unwrap();
}

/// F1 for an Anthropic client: an assistant message holding only an
/// unsigned `thinking` block, or only a `redacted_thinking`, between the
/// two `tool_result` messages.
#[test]
fn an_empty_model_turn_never_splits_a_tool_answer_from_anthropic() {
    for between in [
        json!([{"type": "thinking", "thinking": "thinking it over"}]),
        json!([{"type": "redacted_thinking", "data": "EmwKAhgBEgyRedactedData"}]),
    ] {
        let body = json!({"model": "m", "max_tokens": 10, "messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "f", "input": {}},
                {"type": "tool_use", "id": "t2", "name": "f", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]},
            {"role": "assistant", "content": between},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t2", "content": "ok"}]}]});
        let [anth, chat, gem] = anthropic_client(body["messages"].as_array().unwrap().clone());
        anth.unwrap_or_else(|e| panic!("{between}: {e}"));
        let chat = chat.unwrap_or_else(|e| panic!("{between}: {e}"));
        chat_no_empty_assistant(chat).unwrap();
        let g = gem.unwrap_or_else(|e| panic!("{between}: {e}"));
        assert_eq!(
            gemini_shape(&g),
            ["user:text", "model:fc,fc", "user:fr,fr"],
            "{between}: {g}"
        );
    }
}

/// F1 on chat with an image: once the dropped reasoning turn no longer
/// splits the user run, the run's results may come in two canonical user
/// messages with a user message (the held image, text) between them. The
/// chat writer sends the run's `tool` messages first, then its `user`
/// messages (as the Gemini writer does), so the image never lands between
/// two `tool` messages of one turn. The sweep's own failures
/// (`[Fc1, Fco2, Reasoning, User, Fco1]` with the image after `Fc1`) and the
/// matched-ids shape, with a generated image and a tool output's image.
/// Anthropic refuses all three inputs with no image (the user text sits
/// before the late result), and Gemini refuses the first; the other two
/// are Gemini-valid (`user[fr,fr] user[u]`: the Gemini writer moves the
/// run's text after its responses), image or not, and keep G1.
#[test]
fn a_held_image_never_splits_a_chat_tool_run_across_a_dropped_turn() {
    let store = ThoughtSignatureStore::new(64, None);
    // (input, where the generated image goes, whether Gemini takes it)
    let cases: [(&[Tok], usize, bool); 3] = [
        (
            &[Tok::Fc1, Tok::Fco2, Tok::Reasoning, Tok::User, Tok::Fco1],
            1,
            false,
        ),
        (
            &[
                Tok::Fc1,
                Tok::Fc2,
                Tok::Fco1,
                Tok::Reasoning,
                Tok::User,
                Tok::Fco2,
            ],
            3,
            true,
        ),
        (
            &[
                Tok::Fc1,
                Tok::Fc2,
                Tok::Fco1,
                Tok::ReasoningEnc,
                Tok::User,
                Tok::Fco2,
            ],
            3,
            true,
        ),
    ];
    for (seq, at, gemini) in cases {
        let items: Vec<Value> = seq.iter().map(|&t| item(t)).collect();
        let mut generated = items.clone();
        generated.insert(at, igc());
        let mut lifted = items.clone();
        let fco = seq
            .iter()
            .position(|t| matches!(t, Tok::Fco1 | Tok::Fco2))
            .unwrap();
        lifted[fco]["output"] = output_with_image();
        // Valid on chat without the image (Anthropic refuses the user
        // text before the late result, image or not).
        chat_ok(&items, &store).unwrap_or_else(|e| panic!("{seq:?}: {e}"));
        assert!(anthropic_ok(&items, &store).is_err(), "{seq:?}");
        assert_eq!(gemini_ok(&items, &store).is_ok(), gemini, "{seq:?}");
        for (with, image) in [(&generated, "iVBORw0KGgo="), (&lifted, LIFTED)] {
            let v = chat_ok(with, &store).unwrap_or_else(|e| panic!("{seq:?}: {e}"));
            assert!(v.to_string().contains(image), "{seq:?}: {v}");
            if gemini {
                let g = gemini_ok(with, &store)
                    .and_then(gemini_g1)
                    .unwrap_or_else(|e| panic!("{seq:?}: {e}"));
                assert!(g.to_string().contains(image), "{seq:?}: {g}");
            }
        }
    }
}

/// G4: an assistant message holding only empty text between the results
/// that answer one turn's calls adds no Gemini content, so the answer
/// stays one content: `model[fc,fc] user[fr,fr]`. Before, the Gemini
/// writer sent `model[{text: ""}]` there, which split the answer.
#[test]
fn an_empty_text_model_turn_never_splits_a_tool_answer_on_gemini() {
    let store = ThoughtSignatureStore::new(64, None);
    let seq = [
        Tok::Fc1,
        Tok::Fc2,
        Tok::Fco1,
        Tok::AssistantEmptyText,
        Tok::Fco2,
    ];
    let items: Vec<Value> = seq.iter().map(|&t| item(t)).collect();
    let g = gemini_ok(&items, &store)
        .and_then(gemini_g1)
        .unwrap_or_else(|e| panic!("{seq:?}: {e}"));
    assert_eq!(gemini_shape(&g), ["model:fc,fc", "user:fr,fr"], "{g}");
}

/// The blocks of each message of Anthropic body `v` once the server
/// merges consecutive same-role messages, by type.
fn anthropic_merged_types(v: &Value) -> Vec<(String, Vec<String>)> {
    let mut merged: Vec<(String, Vec<String>)> = Vec::new();
    for m in v["messages"].as_array().into_iter().flatten() {
        let role = m["role"].as_str().unwrap_or_default().to_string();
        let types = m["content"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|b| b["type"].as_str().unwrap_or_default().to_string());
        match merged.last_mut() {
            Some((r, t)) if *r == role => t.extend(types),
            _ => merged.push((role, types.collect())),
        }
    }
    merged
}

/// G5: an Anthropic tool result's image is held past an assistant message
/// whose every block is (unsigned) thinking when the next content is that
/// run's tool results: `[tu1, tu2] [tr1+img] [thinking] [tr2]` reaches
/// Anthropic as `[tr1, tr2, img]` once merged. Before, the image was placed
/// at the thinking turn, which the writer drops: `[tr1, img, tr2]`.
#[test]
fn an_anthropic_tool_result_image_waits_past_a_thinking_only_turn() {
    use ATok::*;
    let seq = [Tu1, Tu2, Tr1, AThinking, Tr2];
    let [anth, ..] = anthropic_client(anthropic_messages(&seq, true, Some(2)));
    let v = anth.unwrap_or_else(|e| panic!("{e}"));
    assert!(v.to_string().contains(LIFTED), "{v}");
    let merged = anthropic_merged_types(&v);
    assert_eq!(
        merged.last().map(|(_, t)| t.as_slice()),
        Some(&["tool_result", "tool_result", "image"].map(String::from)[..]),
        "{v}"
    );
    // Unsplit (both calls in one assistant message, as chat needs), every
    // wire keeps the image and the tool-call rule.
    for r in anthropic_client(anthropic_messages(&seq, false, Some(2))) {
        let v = r.unwrap_or_else(|e| panic!("{e}"));
        assert!(v.to_string().contains(LIFTED), "{v}");
    }
}

/// G5: an Anthropic tool result's image is held past an empty assistant
/// message (`content: []`) as past a thinking-only one: `[tu1, tu2]
/// [tr1+img] [assistant: []] [tr2]` reaches Anthropic as
/// `[tr1, tr2, img]` once merged. Before, the image was placed at the
/// empty turn, which the writer skips: `[tr1, img, tr2]`.
#[test]
fn an_anthropic_tool_result_image_waits_past_an_empty_assistant_turn() {
    let tu = |id: &str| json!({"type": "tool_use", "id": id, "name": "f", "input": {}});
    let tr1 = json!({"type": "tool_result", "tool_use_id": "t1", "content": [
        {"type": "text", "text": "ok"},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": LIFTED}}]});
    let tr2 = json!({"type": "tool_result", "tool_use_id": "t2", "content": "ok"});
    let tail = [
        json!({"role": "user", "content": [tr1]}),
        json!({"role": "assistant", "content": []}),
        json!({"role": "user", "content": [tr2]}),
    ];
    let split: Vec<Value> = [
        json!({"role": "assistant", "content": [tu("t1")]}),
        json!({"role": "assistant", "content": [tu("t2")]}),
    ]
    .into_iter()
    .chain(tail.iter().cloned())
    .collect();
    let [anth, ..] = anthropic_client(split);
    let v = anth.unwrap_or_else(|e| panic!("{e}"));
    assert!(v.to_string().contains(LIFTED), "{v}");
    let merged = anthropic_merged_types(&v);
    assert_eq!(
        merged.last().map(|(_, t)| t.as_slice()),
        Some(&["tool_result", "tool_result", "image"].map(String::from)[..]),
        "{v}"
    );
    // Unsplit (both calls in one assistant message, as chat needs), every
    // wire keeps the image and the tool-call rule.
    let unsplit: Vec<Value> =
        std::iter::once(json!({"role": "assistant", "content": [tu("t1"), tu("t2")]}))
            .chain(tail.iter().cloned())
            .collect();
    for r in anthropic_client(unsplit) {
        let v = r.unwrap_or_else(|e| panic!("{e}"));
        assert!(v.to_string().contains(LIFTED), "{v}");
    }
}

/// G5 guard (passes on base too): before a signed thinking turn followed
/// by user text, the image still lands right after its tool result.
#[test]
fn guard_an_anthropic_tool_result_image_before_thinking_then_text_stays_put() {
    let body = json!({"model": "m", "max_tokens": 10, "messages": [
        {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "f", "input": {}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [
            {"type": "text", "text": "ok"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": LIFTED}}]}]},
        {"role": "assistant", "content": [{"type": "thinking", "thinking": "t", "signature": "sig"}]},
        {"role": "user", "content": [{"type": "text", "text": "u"}]}]});
    let req = parse_request(ApiDialect::AnthropicMessages, &body).unwrap();
    let v = build_request(ApiDialect::AnthropicMessages, &req, "claude-sonnet-4-5").unwrap();
    let merged = anthropic_merged_types(&v);
    assert_eq!(merged.len(), 4, "{v}");
    assert_eq!(
        merged[1],
        (
            "user".to_string(),
            vec!["tool_result".into(), "image".into()]
        ),
        "{v}"
    );
    assert_eq!(merged[2].0, "assistant", "{v}");
}
