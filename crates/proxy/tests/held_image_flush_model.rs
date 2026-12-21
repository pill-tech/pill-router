//! An exhaustive model of where a Responses `image_generation_call` image
//! lands. Every input of up to `N` items over a small alphabet, with one
//! `image_generation_call` inserted at every position, is parsed, signed
//! for the target family as the engine does on a translation, built for
//! Anthropic and for Chat, and checked against each wire's tool-call rule.
//! An input counts as invalid only when it fails while the same input
//! without the image passes: the image itself broke it.
//!
//! The same inputs are swept again with each `function_call_output` in
//! turn holding an `input_image` in its `output`: the parser lifts it to a
//! user image held like a generated one, so it must reach both wires and
//! never break a tool turn.
//!
//! - Anthropic: after merging consecutive same-role messages (the server
//!   does), every assistant `tool_use` is answered by `tool_result` blocks
//!   at the start of the next user message.
//! - Chat: every assistant `tool_calls` message is followed directly by a
//!   `tool` message for each call.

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
    Tok::Developer,
    Tok::System,
];

/// The committed test's alphabet, trimmed so that it runs in seconds. The
/// tokens left out add no part (an empty assistant message, `developer`,
/// `system`, like the empty user message kept) or act as one kept does on
/// both wires (signed reasoning: the Anthropic run strips its foreign
/// signature; the Chat run keeps it, and the Chat writer drops every
/// thinking part anyway). With no signed token here, the strip is pinned
/// by the full sweep and the engine test, not by this alphabet.
const COMMITTED: &[Tok] = &[
    Tok::Fc1,
    Tok::Fc2,
    Tok::Fco1,
    Tok::Fco2,
    Tok::Reasoning,
    Tok::User,
    Tok::Assistant,
    Tok::UserEmpty,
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
    sanitize_signatures(&mut req, family, SignatureNamespace::Private, store);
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
    let v = built(
        input,
        ApiDialect::AnthropicMessages,
        ModelFamily::Claude,
        "claude-sonnet-4-5",
        store,
    )?;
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

fn chat_ok(input: &[Value], store: &ThoughtSignatureStore) -> Result<Value, String> {
    let v = built(
        input,
        ApiDialect::OpenaiChat,
        ModelFamily::Openai,
        "gpt-5",
        store,
    )?;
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
    base_invalid: [usize; 2],
    /// Inputs with the image that fail while the image-free one passes.
    with_image: usize,
    invalid: [usize; 2],
    /// Inputs with a tool output's image (one per `function_call_output`).
    lifted: usize,
    /// Of those, the ones whose build fails or lacks the image while the
    /// image-free one passes.
    lift_invalid: [usize; 2],
    examples: Vec<String>,
}

impl Counts {
    fn add(&mut self, o: Counts) {
        self.inputs += o.inputs;
        self.with_image += o.with_image;
        self.lifted += o.lifted;
        for w in 0..2 {
            self.base_invalid[w] += o.base_invalid[w];
            self.invalid[w] += o.invalid[w];
            self.lift_invalid[w] += o.lift_invalid[w];
        }
        self.examples.extend(o.examples);
        self.examples.truncate(8);
    }
}

/// Every sequence of 1..=`max_len` tokens starting with `first`.
fn sweep_from(first: Tok, alphabet: &[Tok], max_len: usize) -> Counts {
    let store = ThoughtSignatureStore::new(64, None);
    let checks: [Check; 2] = [anthropic_ok, chat_ok];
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
         base invalid anthropic {} chat {} · invalid anthropic {} chat {} · \
         lifted invalid anthropic {} chat {}",
        total.inputs,
        total.with_image,
        total.lifted,
        total.base_invalid[0],
        total.base_invalid[1],
        total.invalid[0],
        total.invalid[1],
        total.lift_invalid[0],
        total.lift_invalid[1],
    );
    total
}

/// The committed bound: up to five items plus the image.
#[test]
fn an_image_never_breaks_a_tool_turn_on_the_wire() {
    let c = sweep(COMMITTED, 5);
    assert_eq!(c.invalid, [0, 0], "{:#?}", c.examples);
    assert!(c.lifted > 0);
    assert_eq!(c.lift_invalid, [0, 0], "{:#?}", c.examples);
}

/// The full sweep: the whole alphabet, up to seven items plus the image
/// (slow: run with `--ignored` in release).
#[test]
#[ignore]
fn an_image_never_breaks_a_tool_turn_on_the_wire_up_to_seven() {
    let c = sweep(ALPHABET, 7);
    assert_eq!(c.invalid, [0, 0], "{:#?}", c.examples);
    assert_eq!(c.lift_invalid, [0, 0], "{:#?}", c.examples);
}
