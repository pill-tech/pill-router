//! OpenAI Responses API (also used by `/v1/responses/compact`).

use bytes::Bytes;
use serde_json::{Map, Value, json};
use std::collections::HashMap;

use super::call_order::CallOrder;
use super::muse::{self, MuseReply};
use super::{
    Assembled, Decoder, OutPart, Writer, flatten_text, new_id, norm_stop, now_unix, refusal_text,
    thinking_effort, tool_choice_from_openai, tool_choice_to_openai,
};
use crate::canonical::{
    CanonMessage, CanonTool, CanonicalRequest, ContentPart, ImageSource, Role, StreamEvent, Usage,
    classify_error_text,
};
use crate::sse::{SseFrame, SseParser, frame};

/// Fields the parse maps to canonical ones; every other field travels in
/// `extra` back to a same-origin build only. `reasoning`, `tools` and
/// `tool_choice` are not among them: they are parsed (`reasoning`'s
/// `effort` into `thinking`, function tools and the choice into their
/// canonical forms), but the client's values travel whole too, so a
/// same-origin build sends them as passthrough would
/// ([`super::build_request`]).
const KNOWN: &[&str] = &[
    "model",
    "instructions",
    "input",
    "max_output_tokens",
    "temperature",
    "stream",
];

fn push_part(messages: &mut Vec<CanonMessage>, role: Role, part: ContentPart) {
    match messages.last_mut() {
        Some(m) if m.role == role => m.content.push(part),
        _ => messages.push(CanonMessage {
            role,
            content: vec![part],
        }),
    }
}

/// What a Responses `input` item is to the held-image flush.
#[derive(Clone, Copy, PartialEq)]
enum Item {
    /// An `image_generation_call`, or the images lifted from a
    /// `function_call_output`'s `output` (right after its result): held.
    Images,
    /// A `function_call_output`.
    Fco,
    Reasoning,
    /// An assistant turn of only blank text, which the Anthropic writer
    /// drops (the chat and Gemini writers drop empty text): to the flush,
    /// as a `reasoning` item.
    EmptyAssistant,
    /// A `message` of role `user` or none.
    UserMessage,
    Other,
}

pub fn parse_request(body: &Value) -> Result<CanonicalRequest, String> {
    let obj = body
        .as_object()
        .ok_or("request body must be a JSON object")?;
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .ok_or("missing `model`")?
        .to_string();
    let mut system: Vec<String> = Vec::new();
    // A non-string `instructions` is leading `developer` content: its text
    // comes first in the system text ([`instructions_text`]).
    match obj.get("instructions") {
        Some(Value::String(i)) => system.push(i.clone()),
        i @ Some(Value::Array(_) | Value::Object(_)) => {
            let text = instructions_text(i);
            if !text.is_empty() {
                system.push(text);
            }
        }
        _ => {}
    }
    let mut messages: Vec<CanonMessage> = Vec::new();
    // Images of `image_generation_call` items, held until their turn ends
    // and placed after the tool results that answer it (Anthropic and Chat
    // want every `tool_use` answered in the next message, `tool_result`
    // blocks first). Pass 1 parses each item to the parts it adds; pass 2
    // places them. The images of a `function_call_output`'s `output` are
    // lifted the same way: held from right after their tool result, so they
    // follow the whole run of results that answers the turn, in source
    // order (with parallel calls, N images follow N results, and that order
    // is the only link from an image to its call). An item that adds no
    // part (an empty message, a `system` / `developer` one, another image)
    // never flushes. The held images flush at the end of `input`; before a
    // user-role `message` (role `user` or none); and before any other item
    // but a `function_call_output`, when the last placed turn is not an
    // assistant turn, except a `reasoning` item (or an assistant turn of
    // only blank text) whose next part-adding item (past further such
    // items) is a `function_call_output`: a writer may drop that reasoning,
    // and the Anthropic writer drops that blank text (chat and Gemini drop
    // empty text), joining the results around it into one turn. So
    // an image never lands between an assistant turn's tool calls and their
    // results on the wire, whatever sits between them.
    let mut held_images: Vec<ContentPart> = Vec::new();
    let flush_images = |messages: &mut Vec<CanonMessage>, held: &mut Vec<ContentPart>| {
        for part in held.drain(..) {
            push_part(messages, Role::User, part);
        }
    };
    match obj.get("input") {
        Some(Value::String(s)) => push_part(
            &mut messages,
            Role::User,
            ContentPart::Text { text: s.clone() },
        ),
        Some(Value::Array(items)) => {
            // Pass 1: each part-adding item's kind, turn role and parts.
            let mut parsed: Vec<(Item, Role, Vec<ContentPart>)> = Vec::new();
            for item in items {
                let ty = item
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("message");
                let kind = match ty {
                    "image_generation_call" => {
                        let image = super::media_wire::parse_image_generation_call(item);
                        parsed.push((Item::Images, Role::User, image.into_iter().collect()));
                        continue;
                    }
                    "function_call_output" => Item::Fco,
                    "reasoning" => Item::Reasoning,
                    "message"
                        if matches!(
                            item.get("role").and_then(Value::as_str),
                            None | Some("user")
                        ) =>
                    {
                        Item::UserMessage
                    }
                    _ => Item::Other,
                };
                // This item's parts, by turn (each arm adds one role).
                let mut item_out: Vec<CanonMessage> = Vec::new();
                // Images lifted from a tool output: held, as generated ones.
                let mut lifted: Vec<ContentPart> = Vec::new();
                match ty {
                    // The thinking text: each `summary` element's string
                    // `text`, then each `content` element's (such as a
                    // `reasoning_text`), in order, joined by "\n", empties
                    // skipped, and once when the two say the same (the
                    // router's own shape for Muse Code). Words in any other
                    // shape mark the request `wire_items`
                    // ([`super::MediaShape::wire_items`]).
                    "reasoning" => {
                        let words = |key: &str| {
                            item.get(key)
                                .and_then(Value::as_array)
                                .into_iter()
                                .flatten()
                                .filter_map(|x| x.get("text").and_then(Value::as_str))
                                .filter(|t| !t.is_empty())
                                .collect::<Vec<_>>()
                                .join("\n")
                        };
                        let (summary, content) = (words("summary"), words("content"));
                        let text = if summary.is_empty() || summary == content {
                            content
                        } else if content.is_empty() {
                            summary
                        } else {
                            format!("{summary}\n{content}")
                        };
                        push_part(
                            &mut item_out,
                            Role::Assistant,
                            ContentPart::Thinking {
                                text,
                                signature: item
                                    .get("encrypted_content")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                            },
                        );
                    }
                    "function_call" => push_part(
                        &mut item_out,
                        Role::Assistant,
                        ContentPart::ToolUse {
                            id: item
                                .get("call_id")
                                .or_else(|| item.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            name: item
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            input: super::parse_args(
                                item.get("arguments")
                                    .and_then(Value::as_str)
                                    .unwrap_or("{}"),
                            ),
                            signature: None,
                        },
                    ),
                    "function_call_output" => {
                        let output = item.get("output").unwrap_or(&Value::Null);
                        push_part(
                            &mut item_out,
                            Role::User,
                            ContentPart::ToolResult {
                                tool_use_id: item
                                    .get("call_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                content: flatten_text(output),
                                is_error: false,
                            },
                        );
                        lifted = output_images(output);
                    }
                    "message" => {
                        let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
                        if role == "system" || role == "developer" {
                            system.push(system_text(item.get("content").unwrap_or(&Value::Null)));
                            continue;
                        }
                        let r = if role == "assistant" {
                            Role::Assistant
                        } else {
                            Role::User
                        };
                        match item.get("content") {
                            Some(Value::String(s)) => {
                                push_part(&mut item_out, r, ContentPart::Text { text: s.clone() })
                            }
                            Some(Value::Array(parts)) => {
                                for p in parts {
                                    // A bare string, or a type-less part
                                    // with a string `text`: text, in place.
                                    if let Some(text) = super::untyped_text(p) {
                                        push_part(
                                            &mut item_out,
                                            r,
                                            ContentPart::Text { text: text.into() },
                                        );
                                        continue;
                                    }
                                    match p.get("type").and_then(Value::as_str) {
                                        Some("input_text") | Some("output_text") | Some("text") => {
                                            push_part(
                                                &mut item_out,
                                                r,
                                                ContentPart::Text {
                                                    text: p
                                                        .get("text")
                                                        .and_then(Value::as_str)
                                                        .unwrap_or_default()
                                                        .into(),
                                                },
                                            )
                                        }
                                        Some("refusal") => {
                                            if let Some(text) = refusal_text(p) {
                                                push_part(
                                                    &mut item_out,
                                                    r,
                                                    ContentPart::Text { text },
                                                )
                                            }
                                        }
                                        Some("input_image") => {
                                            push_part(&mut item_out, r, input_image(p))
                                        }
                                        _ => {
                                            if let Some(part) =
                                                super::media_wire::parse_responses_part(p)
                                            {
                                                push_part(&mut item_out, r, part)
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    // A bare content part at the top level: user content,
                    // in place, read as a message part is.
                    _ => {
                        let part = match ty {
                            "input_text" => item
                                .get("text")
                                .and_then(Value::as_str)
                                .map(|text| ContentPart::Text { text: text.into() }),
                            "input_image" => Some(input_image(item)),
                            _ => super::media_wire::parse_responses_part(item),
                        };
                        if let Some(part) = part {
                            push_part(&mut item_out, Role::User, part)
                        }
                    }
                }
                for turn in item_out {
                    let empty_text = turn.role == Role::Assistant
                        && turn.content.iter().all(
                            |p| matches!(p, ContentPart::Text { text } if text.trim().is_empty()),
                        );
                    let kind = if kind == Item::Other && empty_text {
                        Item::EmptyAssistant
                    } else {
                        kind
                    };
                    parsed.push((kind, turn.role, turn.content));
                }
                if !lifted.is_empty() {
                    parsed.push((Item::Images, Role::User, lifted));
                }
            }
            // Pass 2: place the held images, then each item's parts.
            let kinds: Vec<Item> = parsed.iter().map(|(k, ..)| *k).collect();
            for (i, (kind, role, parts)) in parsed.into_iter().enumerate() {
                let after_user = messages.last().is_none_or(|m| m.role == Role::User);
                let flush = match kind {
                    Item::Images => {
                        held_images.extend(parts);
                        continue;
                    }
                    Item::UserMessage => true,
                    Item::Fco => false,
                    Item::Other => after_user,
                    Item::Reasoning | Item::EmptyAssistant => {
                        after_user
                            && kinds[i + 1..].iter().find(|k| {
                                !matches!(k, Item::Images | Item::Reasoning | Item::EmptyAssistant)
                            }) != Some(&Item::Fco)
                    }
                };
                if flush {
                    flush_images(&mut messages, &mut held_images);
                }
                for part in parts {
                    push_part(&mut messages, role, part);
                }
            }
            flush_images(&mut messages, &mut held_images);
        }
        _ => {}
    }
    let function = |t: &Value| {
        if t.get("type").and_then(Value::as_str) != Some("function") {
            return None;
        }
        Some(CanonTool {
            name: t.get("name")?.as_str()?.to_string(),
            description: t
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string),
            input_schema: t
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"})),
        })
    };
    // Muse Code's namespaces: each tool under the name its history has.
    let is_muse = muse::is_muse_request(body);
    let mut tools = Vec::new();
    for t in super::arr(obj.get("tools")) {
        match muse::function_namespace(t).filter(|_| is_muse) {
            Some((namespace, inner)) => {
                tools.extend(inner.iter().filter_map(function).map(|t| CanonTool {
                    name: format!("{namespace}.{}", t.name),
                    ..t
                }))
            }
            None => tools.extend(function(t)),
        }
    }
    let extra: Map<String, Value> = obj
        .iter()
        .filter(|(k, _)| !KNOWN.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Ok(CanonicalRequest {
        model,
        system: (!system.is_empty()).then(|| system.join("\n\n")),
        messages,
        max_tokens: obj.get("max_output_tokens").and_then(Value::as_u64),
        temperature: obj.get("temperature").and_then(Value::as_f64),
        stream: obj.get("stream").and_then(Value::as_bool).unwrap_or(false),
        tools,
        tool_choice: obj.get("tool_choice").map(tool_choice_from_openai),
        parallel_tool_calls: obj.get("parallel_tool_calls").and_then(Value::as_bool),
        thinking: obj
            .get("reasoning")
            .and_then(|r| r.get("effort"))
            .and_then(Value::as_str)
            .map(|e| json!({"effort": e})),
        extra,
        origin: None,
    })
}

pub fn build_request(
    req: &CanonicalRequest,
    upstream_model: &str,
) -> Result<Value, super::BuildError> {
    let mut input = Vec::new();
    for m in &req.messages {
        let (role, text_type) = match m.role {
            Role::User => ("user", "input_text"),
            Role::Assistant => ("assistant", "output_text"),
        };
        let mut parts = Vec::new();
        let flush = |parts: &mut Vec<Value>, input: &mut Vec<Value>| {
            if !parts.is_empty() {
                input.push(
                    json!({"type": "message", "role": role, "content": std::mem::take(parts)}),
                );
            }
        };
        for p in &m.content {
            match p {
                ContentPart::Text { text } => parts.push(json!({"type": text_type, "text": text})),
                ContentPart::Image { source } => {
                    parts.push(json!({"type": "input_image", "image_url": source.as_data_url()}))
                }
                // An assistant turn holds no media on this wire.
                ContentPart::Media { kind, .. } if m.role == Role::Assistant => {
                    return Err(super::BuildError::MediaUnmapped { kind: *kind });
                }
                ContentPart::Media {
                    kind,
                    source,
                    filename,
                } => parts.push(super::media_wire::responses_part(
                    *kind,
                    source,
                    filename.as_deref(),
                )?),
                ContentPart::Thinking {
                    text,
                    signature: Some(sig),
                } => {
                    flush(&mut parts, &mut input);
                    input.push(json!({
                        "type": "reasoning",
                        "summary": [{"type": "summary_text", "text": text}],
                        "encrypted_content": sig
                    }));
                }
                ContentPart::Thinking { .. } => {}
                ContentPart::ToolUse {
                    id,
                    name,
                    input: args,
                    ..
                } => {
                    flush(&mut parts, &mut input);
                    input.push(json!({"type": "function_call", "call_id": id, "name": name, "arguments": args.to_string()}));
                }
                ContentPart::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } => {
                    flush(&mut parts, &mut input);
                    input.push(json!({"type": "function_call_output", "call_id": tool_use_id, "output": content}));
                }
            }
        }
        flush(&mut parts, &mut input);
    }
    let mut out = json!({"model": upstream_model, "input": input, "stream": req.stream});
    let o = out.as_object_mut().expect("object");
    // `store`: a Responses client's own (in `extra`, merged back by
    // [`super::build_request`]) on a same-origin rebuild, so the body says
    // what passthrough would: its value as sent, or no key when it sent
    // none (a `previous_response_id` on the next turn must find this
    // response stored when the client asked for that). A request from any
    // other wire is never stored. Codex HTTP OAuth forces `false` itself.
    if req.origin != Some(pill_router_core::ApiDialect::OpenaiResponses) {
        o.insert("store".into(), json!(false));
    }
    if let Some(s) = &req.system {
        o.insert("instructions".into(), json!(s));
    }
    if let Some(m) = req.max_tokens {
        o.insert("max_output_tokens".into(), json!(m));
    }
    if let Some(t) = req.temperature {
        o.insert("temperature".into(), json!(t));
    }
    if !req.tools.is_empty() {
        o.insert(
            "tools".into(),
            Value::Array(
                req.tools
                    .iter()
                    .map(|t| json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.input_schema}))
                    .collect(),
            ),
        );
    }
    if let Some(tc) = &req.tool_choice {
        o.insert("tool_choice".into(), tool_choice_to_openai(tc, true));
    }
    // One tool call per turn ([`CanonicalRequest::one_call_per_turn`]).
    if req.one_call_per_turn() {
        o.insert("parallel_tool_calls".into(), json!(false));
    }
    if let Some(e) = req.thinking.as_ref().and_then(thinking_effort) {
        o.insert("reasoning".into(), json!({"effort": e, "summary": "auto"}));
        o.insert("include".into(), json!(["reasoning.encrypted_content"]));
    }
    Ok(out)
}

pub(crate) fn usage_from(u: &Value) -> Usage {
    let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let cached = u
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Usage {
        input_tokens: g("input_tokens").saturating_sub(cached),
        output_tokens: g("output_tokens"),
        reasoning_tokens: u
            .get("output_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_read_tokens: cached,
        cache_write_tokens: 0,
        ..Default::default()
    }
}

fn error_from(e: &Value) -> StreamEvent {
    let kind = e
        .get("code")
        .or_else(|| e.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("error");
    let message = e.get("message").and_then(Value::as_str).unwrap_or(kind);
    StreamEvent::Error {
        kind: classify_error_text(kind, message),
        message: format!("{kind}: {message}"),
    }
}

/// An `input_image` part (in a message's `content`, or bare at the top
/// level of `input`) as a canonical image, by its `image_url` string or
/// `image_url.url`. One given by file id only, or with no non-blank string
/// URL at all, has no canonical form (it marks
/// [`super::MediaShape::opaque`]: passthrough only), so the empty URL it
/// would parse to is never sent.
fn input_image(p: &Value) -> ContentPart {
    let url = p
        .get("image_url")
        .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)))
        .unwrap_or_default();
    ContentPart::Image {
        source: ImageSource::from_url(url),
    }
}

/// An output item with no neutral translation (`custom_tool_call`,
/// `local_shell_call`, `mcp_call`, `web_search_call`, ...): real upstream
/// output, carried verbatim as [`StreamEvent::RawItem`].
fn is_opaque_item(ty: &str) -> bool {
    !ty.is_empty()
        && !matches!(
            ty,
            "message" | "reasoning" | "function_call" | "image_generation_call"
        )
}

/// The text of a `system` / `developer` message's `content`: as
/// [`flatten_text`], with a `refusal` part's text kept too.
fn system_text(content: &Value) -> String {
    match content {
        Value::Array(parts) => parts
            .iter()
            .filter_map(system_part_text)
            .collect::<Vec<_>>()
            .join("\n"),
        other => flatten_text(other),
    }
}

/// The text of one part of system content: a `refusal` part's
/// ([`refusal_text`]), else its `text` string, else the part itself when
/// it is a string. Media and other parts have none.
fn system_part_text(p: &Value) -> Option<String> {
    match p.get("type").and_then(Value::as_str) {
        Some("refusal") => refusal_text(p),
        _ => p
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| p.as_str().map(str::to_string)),
    }
}

/// The text of a non-string Responses `instructions` (an array, or an
/// object as a one-element array), read as leading `developer` content:
/// each element's text by [`super::instruction_element`], joined by
/// newlines, with an element that has none (an empty part, a message item
/// with no text) left out, so no blank line enters the join. A bare
/// string or a content part gives its text as a system message's part
/// does ([`system_text`], `refusal` included); a message item, all text
/// or not, gives its `content`'s system text, so every message's text is
/// kept exactly once; any other element gives none (it marks
/// [`super::MediaShape::wire_items`]). The Codex HTTP OAuth normalize
/// reads the same elements with [`codex_instructions_text`].
pub(crate) fn instructions_text(instructions: Option<&Value>) -> String {
    instructions_text_of(instructions, false)
}

/// The text the Codex HTTP OAuth normalize
/// ([`crate::oauth::normalize_codex_responses_body`]) folds into
/// `instructions`: as [`instructions_text`], but only of the elements it
/// does not prepend to `input` as sent, so no text is sent twice: text
/// parts and bare strings ([`super::is_text_part`]) and all-text message
/// items ([`super::Instruction::TextMessage`]). A message item with any
/// other part ([`super::Instruction::Message`]) is prepended whole, its
/// text with it.
pub(crate) fn codex_instructions_text(instructions: Option<&Value>) -> String {
    instructions_text_of(instructions, true)
}

fn instructions_text_of(instructions: Option<&Value>, codex: bool) -> String {
    use super::Instruction;
    let content = |m: &Value| system_text(m.get("content").unwrap_or(&Value::Null));
    super::instruction_elements(instructions)
        .iter()
        .filter_map(|el| match super::instruction_element(el) {
            Instruction::Part(p) if !codex || super::is_text_part(p) => system_part_text(p),
            Instruction::TextMessage(m) => Some(content(m)),
            Instruction::Message(m) if !codex => Some(content(m)),
            Instruction::Part(_) | Instruction::Message(_) | Instruction::Other(_) => None,
        })
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The images of a `function_call_output`'s `output` array, lifted to
/// canonical user images (the tool result keeps its text, which may be
/// empty; the router adds no words): each `input_image` part, in order,
/// except one given by file id alone, which has no canonical form (it
/// marks [`super::MediaShape::opaque`]: passthrough only). The parser
/// holds them like a generated image, so they follow the turn's run of
/// tool results.
fn output_images(output: &Value) -> Vec<ContentPart> {
    output
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p.get("type").and_then(Value::as_str) == Some("input_image"))
        .filter_map(|p| {
            let url = super::url_of(p.get("image_url"));
            if url.is_none() && p.get("file_id").and_then(Value::as_str).is_some() {
                return None;
            }
            Some(ContentPart::Image {
                source: ImageSource::from_url(url.unwrap_or_default()),
            })
        })
        .collect()
}

fn non_empty_str(v: &Value, key: &str) -> bool {
    v.get(key)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

/// Events of a finished `message` item: its `output_text` parts when `text`,
/// its `refusal` parts when `refusal` (either may already have streamed).
fn message_events(item: &Value, text: bool, refusal: bool, out: &mut Vec<StreamEvent>) {
    for c in item
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if text && let Some(t) = c.get("text").and_then(Value::as_str) {
            out.push(StreamEvent::TextDelta {
                text: t.to_string(),
            });
        }
        if refusal && non_empty_str(c, "refusal") {
            out.push(StreamEvent::RefusalDelta {
                text: c["refusal"].as_str().unwrap_or_default().to_string(),
            });
        }
    }
}

fn item_events(item: &Value, out: &mut Vec<StreamEvent>) {
    match item.get("type").and_then(Value::as_str) {
        Some("message") => message_events(item, true, true, out),
        Some("reasoning") => {
            let text = item
                .get("summary")
                .and_then(Value::as_array)
                .map(|s| {
                    s.iter()
                        .filter_map(|x| x.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            if !text.is_empty() {
                out.push(StreamEvent::ThinkingDelta { text });
            }
            if let Some(sig) = item.get("encrypted_content").and_then(Value::as_str) {
                out.push(StreamEvent::SignatureDelta {
                    signature: sig.to_string(),
                });
                if !sig.is_empty() {
                    // Encrypted-only reasoning is real output even without a summary.
                    out.push(StreamEvent::Progress);
                }
            }
        }
        Some("function_call") => {
            let id = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            out.push(StreamEvent::ToolCallStart {
                id: id.clone(),
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            });
            out.push(StreamEvent::ToolCallDelta {
                id,
                arguments: item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            });
        }
        Some("image_generation_call") => {
            if let Some(r) = item.get("result").and_then(Value::as_str) {
                out.push(StreamEvent::ImageOutput {
                    media_type: format!(
                        "image/{}",
                        item.get("output_format")
                            .and_then(Value::as_str)
                            .unwrap_or("png")
                    ),
                    data: r.to_string(),
                });
            }
        }
        Some(t) if is_opaque_item(t) => out.push(StreamEvent::RawItem { item: item.clone() }),
        _ => {}
    }
}

fn completed_events(resp: &Value, saw_tool: bool, out: &mut Vec<StreamEvent>) {
    if let Some(u) = resp.get("usage").filter(|u| u.is_object()) {
        out.push(StreamEvent::Usage {
            usage: usage_from(u),
        });
    }
    let status = resp
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let reason = if status == "incomplete" {
        resp.get("incomplete_details")
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .map(norm_stop)
            .unwrap_or_else(|| "max_tokens".into())
    } else if saw_tool {
        "tool_use".into()
    } else {
        "end_turn".into()
    };
    out.push(StreamEvent::Stop { reason });
}

/// What an event of a Responses stream may name its function call by.
#[derive(Clone, PartialEq, Eq, Hash)]
enum CallKey {
    Item(String),
    CallId(String),
    Output(u64),
    /// Any call of the reply, for an event that names none we know: the
    /// latest, while it goes on.
    Any,
}

impl CallKey {
    /// Those of a `function_call` item. Its `call_id` comes first: that is
    /// the call's own, also where items share an id.
    fn of_item(item: &Value, output: Option<u64>) -> Vec<Self> {
        let s = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or_default();
        Self::list(
            [
                Self::CallId(s("call_id").into()),
                Self::Item(s("id").into()),
            ],
            output,
        )
    }

    /// Those of an event about an item: some upstreams give the `call_id` as
    /// the `item_id`.
    fn of_event(item_id: &str, output: Option<u64>) -> Vec<Self> {
        Self::list(
            [Self::Item(item_id.into()), Self::CallId(item_id.into())],
            output,
        )
    }

    /// Bytes of text in one copy of the key.
    fn len(&self) -> usize {
        match self {
            Self::Item(id) | Self::CallId(id) => id.len(),
            Self::Output(_) | Self::Any => 0,
        }
    }

    /// The keys there are, the first to try first.
    fn list(ids: [Self; 2], output: Option<u64>) -> Vec<Self> {
        ids.into_iter()
            .filter(|key| !matches!(key, Self::Item(id) | Self::CallId(id) if id.is_empty()))
            .chain(output.map(Self::Output))
            .chain([Self::Any])
            .collect()
    }
}

/// The two events that end a call, each with its arguments in full.
#[derive(Clone, Copy)]
enum Done {
    Arguments,
    Item,
}

/// The calls that share a [`CallKey`].
#[derive(Default)]
struct Keyed {
    /// The latest, by its place in the order.
    last: usize,
    /// How many still wait for each [`Done`] event.
    waiting: [usize; 2],
}

struct KnownCall {
    keys: Vec<CallKey>,
    /// Which [`Done`] events came.
    done: [bool; 2],
}

/// Decodes a Responses stream.
///
/// The wire tags each event with its item, so an upstream may send the
/// function calls of one turn interleaved, with each other and with other
/// output: [`CallOrder`] hands them out one after another. A call ends at
/// its `function_call_arguments.done`, at its `output_item.done` or once its
/// arguments are a whole JSON value, whichever comes first.
///
/// OpenAI names a call by its item id and `output_index` in every event.
/// Others leave out one or both, change the id from event to event, or send
/// the `call_id` as the item id: [`CallKey`] tries each in turn.
pub struct ResponsesDecoder {
    order: CallOrder,
    /// Every call, by its place in `order`.
    calls: Vec<KnownCall>,
    by_key: HashMap<CallKey, Keyed>,
    streamed_text: bool,
    streamed_refusal: bool,
    streamed_reasoning: bool,
}

impl Default for ResponsesDecoder {
    fn default() -> Self {
        Self {
            order: CallOrder::with_told_ends(),
            calls: Vec::new(),
            by_key: HashMap::new(),
            streamed_text: false,
            streamed_refusal: false,
            streamed_reasoning: false,
        }
    }
}

impl ResponsesDecoder {
    /// The `function_call` item of an `output_item.added`.
    fn call_start(&mut self, item: &Value, output: Option<u64>, out: &mut Vec<StreamEvent>) {
        let s = |k: &str| item.get(k).and_then(Value::as_str);
        let keys = CallKey::of_item(item, output);
        if let Some(before) = self.by_key.get(&keys[0]) {
            // Later events with this key are the new call's.
            self.order.end(before.last, out);
        }
        let call_id = s("call_id").or(s("id")).unwrap_or_default();
        let name = s("name").unwrap_or_default();
        // Kept once with the call, and once in `by_key` when new there.
        let key_bytes = keys
            .iter()
            .map(|key| key.len() * (1 + usize::from(!self.by_key.contains_key(key))))
            .sum();
        let pos = self.order.start_keyed(call_id, name, key_bytes, out);
        for key in &keys {
            let keyed = self.by_key.entry(key.clone()).or_default();
            keyed.last = pos;
            keyed.waiting = keyed.waiting.map(|n| n + 1);
        }
        self.calls.push(KnownCall {
            keys,
            done: [false; 2],
        });
    }

    /// The call that more arguments belong to: the latest one of the first
    /// key any call has. `None` when the reply has no call, or when the event
    /// names none we know and the latest has ended.
    fn call_at(&self, keys: &[CallKey]) -> Option<usize> {
        let (key, keyed) = keys
            .iter()
            .find_map(|key| Some((key, self.by_key.get(key)?)))?;
        (!self.is_past(key, keyed.last)).then_some(keyed.last)
    }

    /// Whether `key` finds the call at `pos` only for being the latest, and
    /// that one has ended: the event is about a call that never started.
    fn is_past(&self, key: &CallKey, pos: usize) -> bool {
        *key == CallKey::Any && self.order.has_ended(pos)
    }

    /// The call a `done` event ends. As [`ResponsesDecoder::call_at`], but a
    /// key that an earlier call shares, still waiting for this event, does
    /// not tell the two apart: the arguments could be that one's. Also the
    /// key that found it.
    fn call_done_at<'k>(&self, done: Done, keys: &'k [CallKey]) -> Option<(&'k CallKey, usize)> {
        keys.iter().find_map(|key| {
            let keyed = self.by_key.get(key)?;
            let own = usize::from(!self.calls[keyed.last].done[done as usize]);
            (keyed.waiting[done as usize] == own).then_some((key, keyed.last))
        })
    }

    /// A call is finished, with these `arguments` in full: news only when
    /// none streamed.
    fn call_done(
        &mut self,
        done: Done,
        keys: &[CallKey],
        arguments: &str,
        out: &mut Vec<StreamEvent>,
    ) {
        let Some((key, pos)) = self.call_done_at(done, keys) else {
            return;
        };
        let past = self.is_past(key, pos);
        let call = &mut self.calls[pos];
        if !std::mem::replace(&mut call.done[done as usize], true) {
            for key in &call.keys {
                if let Some(keyed) = self.by_key.get_mut(key) {
                    keyed.waiting[done as usize] -= 1;
                }
            }
        }
        // Counted above all the same: it may be the late `done` of this call,
        // whose arguments were whole before it. Any it brings are not.
        if past {
            return;
        }
        if !self.order.has_arguments(pos) {
            if !arguments.is_empty() {
                self.order.arguments(pos, arguments, out);
            } else if matches!(done, Done::Arguments) {
                // None so far: its `output_item.done` may still bring them.
                return;
            }
        }
        self.order.end(pos, out);
    }

    /// What a finished `item` names its call by. One with a `call_id` that no
    /// call has is not given to another call just for its `output_index`.
    fn done_item_keys(&self, item: &Value, output: Option<u64>) -> Vec<CallKey> {
        let has_call_id = |keys: &[CallKey]| matches!(keys[0], CallKey::CallId(_));
        let mut keys = CallKey::of_item(item, output);
        if has_call_id(&keys) {
            keys.retain(|key| match key {
                CallKey::CallId(_) | CallKey::Item(_) => true,
                CallKey::Output(_) => self
                    .by_key
                    .get(key)
                    .is_some_and(|keyed| !has_call_id(&self.calls[keyed.last].keys)),
                CallKey::Any => false,
            });
        } else if keys.len() > 1 {
            // It names a call, if not one we know.
            keys.pop();
        }
        keys
    }
}

impl Decoder for ResponsesDecoder {
    fn frame(&mut self, f: &SseFrame) -> Vec<StreamEvent> {
        let Ok(v) = serde_json::from_str::<Value>(&f.data) else {
            return Vec::new();
        };
        let ty = v
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| f.event.clone())
            .unwrap_or_default();
        let s = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let output = v.get("output_index").and_then(Value::as_u64);
        let mut out = Vec::new();
        // Output that is not a call's, put in order below.
        let mut content = Vec::new();
        match ty.as_str() {
            "response.created" => {
                let r = v.get("response").unwrap_or(&Value::Null);
                out.push(StreamEvent::MessageStart {
                    id: r.get("id").and_then(Value::as_str).map(str::to_string),
                    model: r.get("model").and_then(Value::as_str).map(str::to_string),
                });
            }
            "response.output_text.delta" => {
                let text = s("delta");
                if !text.is_empty() {
                    self.streamed_text = true;
                }
                content.push(StreamEvent::TextDelta { text });
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.streamed_reasoning = true;
                content.push(StreamEvent::ThinkingDelta { text: s("delta") });
            }
            "response.output_item.added" => {
                let item = v.get("item").unwrap_or(&Value::Null);
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
                if item_type == "function_call" {
                    self.call_start(item, output, &mut out);
                } else if is_opaque_item(item_type) {
                    // A tool/action item with no neutral translation. Empty
                    // `message`/`reasoning` shells are not progress yet, and an
                    // `image_generation_call` commits at its `done` (the image).
                    content.push(StreamEvent::Progress);
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = s("item_id");
                match self.call_at(&CallKey::of_event(&item_id, output)) {
                    Some(pos) => self.order.arguments(pos, &s("delta"), &mut out),
                    // For a call that never started: none it could join.
                    None if self.order.has_calls() => {}
                    None => content.push(StreamEvent::ToolCallDelta {
                        id: item_id,
                        arguments: s("delta"),
                    }),
                }
            }
            "response.function_call_arguments.done" => {
                let item_id = s("item_id");
                let keys = CallKey::of_event(&item_id, output);
                self.call_done(Done::Arguments, &keys, &s("arguments"), &mut out);
            }
            "response.custom_tool_call_input.delta"
            | "response.mcp_call_arguments.delta"
            | "response.code_interpreter_call_code.delta" => {
                if !s("delta").is_empty() {
                    content.push(StreamEvent::Progress);
                }
            }
            "response.refusal.delta" => {
                let text = s("delta");
                if !text.is_empty() {
                    self.streamed_refusal = true;
                    content.push(StreamEvent::RefusalDelta { text });
                }
            }
            // A finished custom tool call is progress even with an empty input.
            "response.custom_tool_call_input.done" => content.push(StreamEvent::Progress),
            "response.refusal.done" => {
                let refusal = s("refusal");
                if !refusal.is_empty() {
                    if self.streamed_refusal {
                        content.push(StreamEvent::Progress);
                    } else {
                        // Only the final text arrived: it is the refusal.
                        self.streamed_refusal = true;
                        content.push(StreamEvent::RefusalDelta { text: refusal });
                    }
                }
            }
            "response.output_item.done" => {
                let item = v.get("item").unwrap_or(&Value::Null);
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        let arguments = item.get("arguments").and_then(Value::as_str);
                        let keys = self.done_item_keys(item, output);
                        self.call_done(Done::Item, &keys, arguments.unwrap_or_default(), &mut out);
                    }
                    Some("reasoning") => {
                        if !self.streamed_reasoning {
                            item_events(item, &mut content);
                        } else if let Some(sig) =
                            item.get("encrypted_content").and_then(Value::as_str)
                        {
                            content.push(StreamEvent::SignatureDelta {
                                signature: sig.to_string(),
                            });
                            if !sig.is_empty() {
                                content.push(StreamEvent::Progress);
                            }
                        }
                        self.streamed_reasoning = false;
                    }
                    Some("message") => {
                        // Replay only the parts that did not stream.
                        message_events(
                            item,
                            !self.streamed_text,
                            !self.streamed_refusal,
                            &mut content,
                        );
                        self.streamed_text = false;
                        self.streamed_refusal = false;
                    }
                    Some("image_generation_call") => item_events(item, &mut content),
                    Some(t) if is_opaque_item(t) => {
                        content.push(StreamEvent::RawItem { item: item.clone() })
                    }
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" => {
                self.order.release_all(&mut out);
                completed_events(
                    v.get("response").unwrap_or(&Value::Null),
                    self.order.has_calls(),
                    &mut out,
                );
            }
            "response.failed" => {
                self.order.release_all(&mut out);
                let e = v
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .cloned()
                    .unwrap_or_else(|| json!({"code": "failed", "message": "response failed"}));
                out.push(error_from(&e));
            }
            "error" => {
                self.order.release_all(&mut out);
                out.push(error_from(v.get("error").unwrap_or(&v)));
            }
            _ => {}
        }
        for ev in content {
            self.order.content(ev, &mut out);
        }
        self.order.sign_of_life(&mut out);
        out
    }

    fn finish(&mut self) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        self.order.release_all(&mut out);
        out
    }

    fn held_bytes(&self) -> usize {
        self.order.held_bytes()
    }

    fn held_output_bytes(&self) -> usize {
        self.order.held_output_bytes()
    }

    fn stop_holding(&mut self) -> Vec<StreamEvent> {
        self.order.stop_holding()
    }
}

pub fn decode_json(v: &Value) -> Vec<StreamEvent> {
    if let Some(e) = v.get("error").filter(|e| e.is_object()) {
        return vec![error_from(e)];
    }
    let mut out = vec![StreamEvent::MessageStart {
        id: v.get("id").and_then(Value::as_str).map(str::to_string),
        model: v.get("model").and_then(Value::as_str).map(str::to_string),
    }];
    let mut saw_tool = false;
    for item in v
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        saw_tool |= item.get("type").and_then(Value::as_str) == Some("function_call");
        item_events(item, &mut out);
    }
    // Only a Responses object completes: other 2xx JSON (`{"status":"ok"}`)
    // must not read as a finished, empty response.
    if v.get("output").is_some()
        || v.get("usage").is_some()
        || matches!(
            v.get("status").and_then(Value::as_str),
            Some("completed" | "incomplete")
        )
    {
        completed_events(v, saw_tool, &mut out);
    }
    out
}

/// Rebuilds a non-streaming Responses object from a Responses SSE stream
/// without the round trip through [`Assembled`], which would invent new item
/// ids and drop annotations, `incomplete_details`, refusal parts and any
/// other field it does not model.
///
/// Fed the raw upstream bytes; keeps every `response.output_item.done` item
/// and the `response` of `response.completed` / `response.incomplete`.
#[derive(Debug, Default)]
pub struct ResponsesCollector {
    parser: SseParser,
    /// `(output_index, item)` in arrival order.
    items: Vec<(Option<u64>, Value)>,
    response: Option<Value>,
}

impl ResponsesCollector {
    pub fn push(&mut self, raw: &[u8]) {
        for f in self.parser.push(raw) {
            self.frame(&f);
        }
    }

    /// Flush a trailing frame not terminated by a blank line.
    pub fn finish(&mut self) {
        if let Some(f) = self.parser.finish() {
            self.frame(&f);
        }
    }

    fn frame(&mut self, f: &SseFrame) {
        // Most frames are deltas: skip them before parsing any JSON.
        const KEPT: [&str; 3] = [
            "response.output_item.done",
            "response.completed",
            "response.incomplete",
        ];
        let wanted = match f.event.as_deref() {
            Some(ev) => KEPT.contains(&ev),
            None => KEPT.iter().any(|k| f.data.contains(k)),
        };
        if !wanted {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(&f.data) else {
            return;
        };
        let ty = v
            .get("type")
            .and_then(Value::as_str)
            .or(f.event.as_deref())
            .unwrap_or_default();
        match ty {
            "response.output_item.done" => {
                if let Some(item) = v.get("item").filter(|i| i.is_object()) {
                    let idx = v.get("output_index").and_then(Value::as_u64);
                    self.items.push((idx, item.clone()));
                }
            }
            "response.completed" | "response.incomplete" => {
                if let Some(r) = v.get("response").filter(|r| r.is_object()) {
                    self.response = Some(r.clone());
                }
            }
            _ => {}
        }
    }

    /// The upstream's final response object, verbatim except that `model` is
    /// the client's, an empty `output` is filled from the streamed items, and
    /// reasoning `encrypted_content` is removed unless `keep_signatures`.
    /// `None` when the stream carried no final response.
    pub fn into_response(self, model: &str, keep_signatures: bool) -> Option<Value> {
        let mut resp = self.response?;
        let output_empty = resp
            .get("output")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty);
        if output_empty {
            // By `output_index`; items without one keep arrival order, last
            // (the sort is stable).
            let mut items = self.items;
            items.sort_by_key(|(i, _)| i.unwrap_or(u64::MAX));
            resp["output"] = Value::Array(items.into_iter().map(|(_, it)| it).collect());
        }
        resp["model"] = json!(model);
        if !resp.get("object").is_some_and(Value::is_string) {
            resp["object"] = json!("response");
        }
        if !keep_signatures {
            for it in resp["output"].as_array_mut().into_iter().flatten() {
                if it.get("type").and_then(Value::as_str) == Some("reasoning")
                    && let Some(o) = it.as_object_mut()
                {
                    o.remove("encrypted_content");
                }
            }
        }
        Some(resp)
    }
}

fn usage_json(u: &Usage) -> Value {
    let input = u
        .input_tokens
        .saturating_add(u.cache_read_tokens)
        .saturating_add(u.cache_write_tokens);
    json!({
        "input_tokens": input,
        "input_tokens_details": {"cached_tokens": u.cache_read_tokens},
        "output_tokens": u.output_tokens,
        "output_tokens_details": {"reasoning_tokens": u.reasoning_tokens},
        "total_tokens": input.saturating_add(u.output_tokens)
    })
}

fn output_items(a: &Assembled) -> Vec<Value> {
    let mut items = Vec::new();
    for p in &a.parts {
        match p {
            OutPart::Text(t) => items.push(json!({
                "type": "message", "id": new_id("msg"), "status": "completed", "role": "assistant",
                "content": [{"type": "output_text", "text": t, "annotations": []}]
            })),
            OutPart::Thinking { text, signature } => {
                let mut it = json!({"type": "reasoning", "id": new_id("rs"),
                    "summary": [{"type": "summary_text", "text": text}]});
                if let Some(s) = signature {
                    it["encrypted_content"] = json!(s);
                }
                items.push(it);
            }
            OutPart::ToolCall {
                id,
                name,
                arguments,
            } => items.push(json!({
                "type": "function_call", "id": new_id("fc"), "call_id": id, "name": name,
                "arguments": arguments, "status": "completed"
            })),
            OutPart::Image { media_type, data } => items.push(json!({
                "type": "image_generation_call", "id": new_id("ig"), "status": "completed",
                "output_format": media_type.trim_start_matches("image/"), "result": data
            })),
            OutPart::Refusal(r) => items.push(json!({
                "type": "message", "id": new_id("msg"), "status": "completed", "role": "assistant",
                "content": [{"type": "refusal", "refusal": r}]
            })),
            OutPart::Raw(item) => items.push(item.clone()),
        }
    }
    items
}

pub fn assemble(a: &Assembled, model: &str) -> Value {
    // Clients map `incomplete` to a stop reason only through
    // `incomplete_details.reason`, so the two always go together.
    let incomplete_reason = match a.stop.as_deref() {
        Some("max_tokens") => Some("max_output_tokens"),
        // Output that cannot be used as is (see `output_unusable`): the
        // closest documented reason, so clients treat it as cut off.
        Some(r) if super::output_unusable(r) => Some("max_output_tokens"),
        // A policy refusal is how OpenAI reports a blocked answer.
        Some("refusal") => Some("content_filter"),
        _ => None,
    };
    let mut out = json!({
        "id": a.id.clone().unwrap_or_else(|| new_id("resp")),
        "object": "response",
        "created_at": now_unix(),
        "model": model,
        "status": if incomplete_reason.is_some() { "incomplete" } else { "completed" },
        "output": output_items(a),
        "usage": usage_json(&a.usage)
    });
    if let Some(reason) = incomplete_reason {
        out["incomplete_details"] = json!({"reason": reason});
    }
    out
}

#[derive(PartialEq, Clone, Copy)]
enum Open {
    Message,
    /// An assistant message holding one `refusal` content part.
    Refusal,
    Reasoning,
    Call,
}

pub struct ResponsesWriter {
    id: String,
    model: String,
    started: bool,
    seq: u64,
    output_index: u64,
    open: Option<(Open, String)>,
    /// Text (message), refusal, summary (reasoning) or arguments (call) of the open item.
    open_text: String,
    /// `(call_id, name)` of the open function call.
    open_call: Option<(String, String)>,
    /// Every finished item, as its `response.output_item.done` sent it: the
    /// terminal event's `output`.
    items: Vec<Value>,
    /// Usage and stop reason only: the output is in `items`.
    acc: Assembled,
    /// Forward `encrypted_content` only for OpenAI-produced reasoning.
    keep_signatures: bool,
    /// The client is Muse Code.
    muse: Option<MuseReply>,
    keepalive: super::Keepalive,
}

impl ResponsesWriter {
    pub fn new(model: &str) -> Self {
        Self {
            id: new_id("resp"),
            model: model.to_string(),
            started: false,
            seq: 0,
            output_index: 0,
            open: None,
            open_text: String::new(),
            open_call: None,
            items: Vec::new(),
            acc: Assembled::default(),
            keep_signatures: true,
            muse: None,
            keepalive: super::Keepalive::default(),
        }
    }

    /// Keepalives at most every `every` (tests shorten it).
    #[cfg(test)]
    pub(crate) fn with_keepalive_every(mut self, every: std::time::Duration) -> Self {
        self.keepalive = super::Keepalive::every(every);
        self
    }

    /// Writer for a response produced by `producer`.
    pub fn for_producer(model: &str, producer: pill_router_core::ModelFamily) -> Self {
        let mut w = Self::new(model);
        w.keep_signatures = producer.compatible_with(&pill_router_core::ModelFamily::Openai);
        w
    }

    /// The same writer for a reply to Muse Code.
    pub(super) fn for_muse(mut self, muse: MuseReply) -> Self {
        self.muse = Some(muse);
        self
    }

    fn ev(&mut self, ty: &str, mut data: Value) -> Bytes {
        data["type"] = json!(ty);
        data["sequence_number"] = json!(self.seq);
        self.seq += 1;
        frame(Some(ty), &data.to_string())
    }

    fn ensure_started(&mut self, out: &mut Vec<Bytes>) {
        if !self.started {
            self.started = true;
            let r = json!({"id": self.id, "object": "response", "created_at": now_unix(),
                "model": self.model, "status": "in_progress", "output": []});
            out.push(self.ev("response.created", json!({"response": r.clone()})));
            out.push(self.ev("response.in_progress", json!({"response": r})));
        }
    }

    /// The upstream is at work with nothing to write. Some clients time out
    /// on events and never see a comment, so a started stream gets an event
    /// of a type they do not know and skip. Never a second
    /// `response.in_progress`: its empty `output` resets the state some
    /// clients build from the stream.
    fn on_progress(&mut self, out: &mut Vec<Bytes>) {
        if !self.started {
            self.keepalive.on_progress(out);
        } else if self.keepalive.due() {
            out.push(self.ev("keepalive", json!({})));
        }
    }

    /// Finish `item`: its `response.output_item.done`, and its place in the
    /// terminal `output`.
    fn item_done(&mut self, mut item: Value, out: &mut Vec<Bytes>) {
        if let Some(muse) = &self.muse {
            muse.finish_item(&mut item);
        }
        out.push(self.ev(
            "response.output_item.done",
            json!({"output_index": self.output_index, "item": item}),
        ));
        self.items.push(item);
        self.output_index += 1;
    }

    fn close(&mut self, out: &mut Vec<Bytes>) {
        self.close_signed(None, out);
    }

    /// Finish the open item, if any: the `done` events of its part, then the
    /// item with its whole content. `signature` is a reasoning item's.
    fn close_signed(&mut self, signature: Option<&str>, out: &mut Vec<Bytes>) {
        let Some((kind, item_id)) = self.open.take() else {
            return;
        };
        let idx = self.output_index;
        let text = std::mem::take(&mut self.open_text);
        let call = self.open_call.take();
        let item = match kind {
            Open::Message | Open::Refusal => {
                let part = content_part(kind, &text);
                out.push(if kind == Open::Refusal {
                    self.ev(
                        "response.refusal.done",
                        json!({"item_id": item_id, "output_index": idx, "content_index": 0,
                            "refusal": text}),
                    )
                } else {
                    self.ev(
                        "response.output_text.done",
                        json!({"item_id": item_id, "output_index": idx, "content_index": 0,
                            "text": text, "logprobs": []}),
                    )
                });
                out.push(self.ev(
                    "response.content_part.done",
                    json!({"item_id": item_id, "output_index": idx, "content_index": 0,
                        "part": part}),
                ));
                json!({"type": "message", "id": item_id, "role": "assistant",
                    "status": "completed", "content": [part]})
            }
            Open::Reasoning => {
                let mut summary = Vec::new();
                // The first text opened the part: without any there is none.
                if !text.is_empty() {
                    let part = json!({"type": "summary_text", "text": text});
                    out.push(self.ev(
                        "response.reasoning_summary_text.done",
                        json!({"item_id": item_id, "output_index": idx, "summary_index": 0,
                            "text": text}),
                    ));
                    out.push(self.ev(
                        "response.reasoning_summary_part.done",
                        json!({"item_id": item_id, "output_index": idx, "summary_index": 0,
                            "part": part}),
                    ));
                    summary.push(part);
                }
                let mut it = json!({"type": "reasoning", "id": item_id, "summary": summary});
                if let Some(sig) = signature {
                    it["encrypted_content"] = json!(sig);
                }
                it
            }
            Open::Call => {
                out.push(self.ev(
                    "response.function_call_arguments.done",
                    json!({"item_id": item_id, "output_index": idx, "arguments": text}),
                ));
                let (call_id, name) = call.unwrap_or_default();
                json!({"type": "function_call", "id": item_id, "call_id": call_id,
                    "name": name, "arguments": text, "status": "completed"})
            }
        };
        self.item_done(item, out);
    }

    fn ensure_open(&mut self, kind: Open, out: &mut Vec<Bytes>) -> String {
        if let Some((k, id)) = &self.open
            && *k == kind
        {
            return id.clone();
        }
        self.close(out);
        self.open_text.clear();
        self.open_call = None;
        let item_id = new_id(match kind {
            Open::Message | Open::Refusal => "msg",
            Open::Reasoning => "rs",
            Open::Call => "fc",
        });
        let idx = self.output_index;
        let item = match kind {
            Open::Message | Open::Refusal => {
                json!({"type": "message", "id": item_id, "role": "assistant", "status": "in_progress", "content": []})
            }
            Open::Reasoning => json!({"type": "reasoning", "id": item_id, "summary": []}),
            Open::Call => json!({"type": "function_call", "id": item_id}),
        };
        out.push(self.ev(
            "response.output_item.added",
            json!({"output_index": idx, "item": item}),
        ));
        if matches!(kind, Open::Message | Open::Refusal) {
            out.push(self.ev(
                "response.content_part.added",
                json!({"item_id": item_id, "output_index": idx, "content_index": 0,
                    "part": content_part(kind, "")}),
            ));
        }
        self.open = Some((kind, item_id.clone()));
        item_id
    }
}

/// The one content part of a message item: refusal text for
/// [`Open::Refusal`], else output text.
fn content_part(kind: Open, text: &str) -> Value {
    if kind == Open::Refusal {
        json!({"type": "refusal", "refusal": text})
    } else {
        json!({"type": "output_text", "text": text, "annotations": []})
    }
}

impl Writer for ResponsesWriter {
    fn write(&mut self, ev: &StreamEvent) -> Vec<Bytes> {
        let mut out = Vec::new();
        match ev {
            StreamEvent::MessageStart { .. } => self.ensure_started(&mut out),
            StreamEvent::TextDelta { text } => {
                self.ensure_started(&mut out);
                let item_id = self.ensure_open(Open::Message, &mut out);
                self.open_text.push_str(text);
                let idx = self.output_index;
                out.push(self.ev(
                    "response.output_text.delta",
                    json!({"item_id": item_id, "output_index": idx, "content_index": 0,
                        "delta": text, "logprobs": []}),
                ));
            }
            StreamEvent::RefusalDelta { text } => {
                self.ensure_started(&mut out);
                let item_id = self.ensure_open(Open::Refusal, &mut out);
                self.open_text.push_str(text);
                let idx = self.output_index;
                out.push(self.ev(
                    "response.refusal.delta",
                    json!({"item_id": item_id, "output_index": idx, "content_index": 0, "delta": text}),
                ));
            }
            StreamEvent::RawItem { item } => {
                // An opaque item arrives finished: added and done together, verbatim.
                self.ensure_started(&mut out);
                self.close(&mut out);
                let idx = self.output_index;
                out.push(self.ev(
                    "response.output_item.added",
                    json!({"output_index": idx, "item": item}),
                ));
                self.item_done(item.clone(), &mut out);
            }
            StreamEvent::ThinkingDelta { text } => {
                self.ensure_started(&mut out);
                let item_id = self.ensure_open(Open::Reasoning, &mut out);
                // The summary part opens with its first text, so an item
                // that only carries a signature has none.
                if !text.is_empty() {
                    let idx = self.output_index;
                    if self.open_text.is_empty() {
                        out.push(self.ev(
                            "response.reasoning_summary_part.added",
                            json!({"item_id": item_id, "output_index": idx, "summary_index": 0,
                                "part": {"type": "summary_text", "text": ""}}),
                        ));
                    }
                    self.open_text.push_str(text);
                    out.push(self.ev(
                        "response.reasoning_summary_text.delta",
                        json!({"item_id": item_id, "output_index": idx, "summary_index": 0, "delta": text}),
                    ));
                } else if out.is_empty() {
                    self.on_progress(&mut out);
                }
            }
            StreamEvent::SignatureDelta { signature } => {
                if !self.keep_signatures {
                    // Foreign-family signature: finish any open reasoning unsigned.
                    if matches!(self.open, Some((Open::Reasoning, _))) {
                        self.close(&mut out);
                    }
                    return out;
                }
                self.ensure_started(&mut out);
                self.ensure_open(Open::Reasoning, &mut out);
                self.close_signed(Some(signature), &mut out);
            }
            StreamEvent::ToolCallStart { id, name } => {
                self.ensure_started(&mut out);
                self.close(&mut out);
                let name = match &self.muse {
                    Some(muse) => muse.tool_name(name).to_string(),
                    None => name.clone(),
                };
                let item_id = new_id("fc");
                let idx = self.output_index;
                out.push(self.ev(
                    "response.output_item.added",
                    json!({"output_index": idx, "item": {"type": "function_call", "id": item_id,
                        "call_id": id, "name": name, "arguments": ""}}),
                ));
                self.open = Some((Open::Call, item_id));
                self.open_text.clear();
                self.open_call = Some((id.clone(), name));
            }
            StreamEvent::ToolCallDelta { arguments, .. } => {
                if let Some((Open::Call, item_id)) = self.open.clone() {
                    self.open_text.push_str(arguments);
                    let idx = self.output_index;
                    out.push(self.ev(
                        "response.function_call_arguments.delta",
                        json!({"item_id": item_id, "output_index": idx, "delta": arguments}),
                    ));
                }
            }
            StreamEvent::ImageOutput { media_type, data } => {
                self.ensure_started(&mut out);
                self.close(&mut out);
                let id = new_id("ig");
                let idx = self.output_index;
                out.push(self.ev(
                    "response.output_item.added",
                    json!({"output_index": idx, "item": {"type": "image_generation_call",
                        "id": id, "status": "in_progress"}}),
                ));
                let item = json!({"type": "image_generation_call", "id": id,
                    "status": "completed", "output_format": media_type.trim_start_matches("image/"),
                    "result": data});
                self.item_done(item, &mut out);
            }
            StreamEvent::Usage { .. } | StreamEvent::Stop { .. } => self.acc.push(ev),
            // Upstream still working (a silent think): keep the stream alive.
            StreamEvent::Progress | StreamEvent::Keepalive => self.on_progress(&mut out),
            StreamEvent::Error { kind, message } => {
                let code = super::in_band_error_type(*kind, "upstream_error");
                out.push(self.ev("error", json!({"code": code, "message": message})));
            }
        }
        self.keepalive.wrote(&out);
        out
    }

    fn emitted_message_id(&self) -> Option<&str> {
        self.started.then_some(self.id.as_str())
    }

    fn finish(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.ensure_started(&mut out);
        self.close(&mut out);
        let mut full = assemble(&self.acc, &self.model);
        full["id"] = json!(self.id);
        // The streamed items themselves: `assemble` would mint new ids.
        full["output"] = Value::Array(std::mem::take(&mut self.items));
        let terminal = if full["status"] == "incomplete" {
            "response.incomplete"
        } else {
            "response.completed"
        };
        out.push(self.ev(terminal, json!({"response": full})));
        out
    }
}

pub fn image_url_of(source: &ImageSource) -> String {
    source.as_data_url()
}

#[cfg(test)]
mod writer_tests {
    use super::*;
    use crate::sse::SseParser;
    use pill_router_core::ModelFamily;

    fn run(w: &mut ResponsesWriter, evs: &[StreamEvent]) -> Vec<Value> {
        let mut bytes = Vec::new();
        for e in evs {
            for b in w.write(e) {
                bytes.extend_from_slice(&b);
            }
        }
        for b in w.finish() {
            bytes.extend_from_slice(&b);
        }
        SseParser::new()
            .push(&bytes)
            .into_iter()
            .map(|f| serde_json::from_str(&f.data).unwrap())
            .collect()
    }

    fn done_items(frames: &[Value]) -> Vec<Value> {
        frames
            .iter()
            .filter(|f| f["type"] == "response.output_item.done")
            .map(|f| f["item"].clone())
            .collect()
    }

    #[test]
    fn output_item_done_carries_content_calls_and_summaries() {
        let mut w = ResponsesWriter::for_producer("m", ModelFamily::Openai);
        let frames = run(
            &mut w,
            &[
                StreamEvent::ThinkingDelta { text: "pla".into() },
                StreamEvent::ThinkingDelta { text: "n".into() },
                StreamEvent::SignatureDelta {
                    signature: "enc".into(),
                },
                StreamEvent::TextDelta { text: "hel".into() },
                StreamEvent::TextDelta { text: "lo".into() },
                StreamEvent::ToolCallStart {
                    id: "call_1".into(),
                    name: "lookup".into(),
                },
                StreamEvent::ToolCallDelta {
                    id: "call_1".into(),
                    arguments: "{\"q\":".into(),
                },
                StreamEvent::ToolCallDelta {
                    id: "call_1".into(),
                    arguments: "1}".into(),
                },
            ],
        );
        let items = done_items(&frames);
        assert_eq!(items.len(), 3, "{frames:?}");
        assert_eq!(items[0]["type"], "reasoning");
        assert_eq!(items[0]["summary"][0]["text"], "plan");
        assert_eq!(items[0]["encrypted_content"], "enc");
        assert_eq!(items[1]["content"][0]["text"], "hello");
        assert_eq!(items[2]["call_id"], "call_1");
        assert_eq!(items[2]["name"], "lookup");
        assert_eq!(items[2]["arguments"], "{\"q\":1}");
        assert!(
            frames
                .iter()
                .any(|f| f["type"] == "response.function_call_arguments.done"
                    && f["arguments"] == "{\"q\":1}")
        );
    }

    #[test]
    fn foreign_signatures_are_not_sent_to_responses_clients() {
        let mut w = ResponsesWriter::for_producer("m", ModelFamily::Claude);
        let frames = run(
            &mut w,
            &[
                StreamEvent::ThinkingDelta { text: "t".into() },
                StreamEvent::SignatureDelta {
                    signature: "claude-sig".into(),
                },
                StreamEvent::TextDelta { text: "x".into() },
            ],
        );
        let dump = serde_json::to_string(&frames).unwrap();
        assert!(!dump.contains("claude-sig"), "{dump}");
        assert_eq!(done_items(&frames)[0]["summary"][0]["text"], "t");
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    use crate::dialect::anthropic::AnthropicWriter;
    use crate::dialect::openai_chat::ChatWriter;

    fn decode(frames: &[Value]) -> Vec<StreamEvent> {
        let mut d = ResponsesDecoder::default();
        frames
            .iter()
            .flat_map(|v| {
                d.frame(&SseFrame {
                    event: v["type"].as_str().map(str::to_string),
                    data: v.to_string(),
                })
            })
            .collect()
    }

    fn progressed(evs: &[StreamEvent]) -> bool {
        evs.iter().any(StreamEvent::is_progress)
    }

    fn created() -> Value {
        json!({"type": "response.created", "response": {"id": "resp_1", "model": "gpt", "output": []}})
    }

    fn completed() -> Value {
        json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed",
            "output": [], "usage": {"input_tokens": 3, "output_tokens": 0}}})
    }

    #[test]
    fn progress_marker_is_progress() {
        assert!(StreamEvent::Progress.is_progress());
    }

    #[test]
    fn non_function_call_items_added_are_progress() {
        for ty in [
            "custom_tool_call",
            "local_shell_call",
            "shell_call",
            "computer_call",
            "apply_patch_call",
            "web_search_call",
            "mcp_call",
            "mcp_list_tools",
            "mcp_approval_request",
            "code_interpreter_call",
            "file_search_call",
        ] {
            let evs = decode(&[
                created(),
                json!({"type": "response.output_item.added", "output_index": 0,
                    "item": {"type": ty, "id": "it_1", "status": "in_progress"}}),
            ]);
            assert!(evs.contains(&StreamEvent::Progress), "{ty}: {evs:?}");
            assert!(progressed(&evs), "{ty}");
            // Never translated into a neutral function call.
            assert!(
                !evs.iter()
                    .any(|e| matches!(e, StreamEvent::ToolCallStart { .. })),
                "{ty}: {evs:?}"
            );
        }
    }

    #[test]
    fn function_call_added_is_unchanged() {
        let evs = decode(&[json!({"type": "response.output_item.added",
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "lookup"}})]);
        assert_eq!(
            evs,
            vec![StreamEvent::ToolCallStart {
                id: "call_1".into(),
                name: "lookup".into()
            }]
        );
    }

    #[test]
    fn custom_tool_call_input_deltas_and_done() {
        let delta = |d: &str| {
            json!({"type": "response.custom_tool_call_input.delta", "item_id": "ctc_1",
                "output_index": 0, "delta": d})
        };
        assert_eq!(decode(&[delta("ls -la")]), vec![StreamEvent::Progress]);
        assert!(decode(&[delta("")]).is_empty());
        let done = json!({"type": "response.custom_tool_call_input.done", "item_id": "ctc_1",
            "output_index": 0, "input": ""});
        assert_eq!(decode(&[done]), vec![StreamEvent::Progress]);
    }

    #[test]
    fn other_tool_argument_deltas() {
        for ty in [
            "response.mcp_call_arguments.delta",
            "response.code_interpreter_call_code.delta",
        ] {
            assert_eq!(
                decode(&[json!({"type": ty, "item_id": "x", "delta": "{"})]),
                vec![StreamEvent::Progress],
                "{ty}"
            );
            assert!(
                decode(&[json!({"type": ty, "item_id": "x", "delta": ""})]).is_empty(),
                "{ty}"
            );
        }
    }

    fn refusal(text: &str) -> StreamEvent {
        StreamEvent::RefusalDelta { text: text.into() }
    }

    fn refusals(evs: &[StreamEvent]) -> String {
        evs.iter()
            .filter_map(|e| match e {
                StreamEvent::RefusalDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn refusal_deltas_done_and_message_item() {
        let delta =
            |d: &str| json!({"type": "response.refusal.delta", "item_id": "msg_1", "delta": d});
        assert_eq!(decode(&[delta("I can't")]), vec![refusal("I can't")]);
        assert!(decode(&[delta("")]).is_empty());
        let done =
            |r: &str| json!({"type": "response.refusal.done", "item_id": "msg_1", "refusal": r});
        // A `done` with no deltas before it carries the refusal itself.
        assert_eq!(
            decode(&[done("I can't help")]),
            vec![refusal("I can't help")]
        );
        assert!(decode(&[done("")]).is_empty());

        let item = json!({"type": "message", "id": "msg_1", "role": "assistant",
            "status": "completed",
            "content": [{"type": "refusal", "refusal": "I can't help with that."}]});
        let item_done = json!({"type": "response.output_item.done", "output_index": 0,
            "item": item});
        let evs = decode(&[created(), item_done.clone(), completed()]);
        assert_eq!(refusals(&evs), "I can't help with that.", "{evs:?}");
        assert!(progressed(&evs));

        // Streamed deltas, the `done` and the finished item: the refusal once.
        let evs = decode(&[
            created(),
            delta("I can't help "),
            delta("with that."),
            done("I can't help with that."),
            item_done,
            completed(),
        ]);
        assert_eq!(refusals(&evs), "I can't help with that.", "{evs:?}");
        // The next message's refusal is decoded again (flags reset).
        let evs2 = decode(&[
            delta("No."),
            json!({"type": "response.output_item.done", "output_index": 0, "item":
                {"type": "message", "content": [{"type": "refusal", "refusal": "No."}]}}),
            json!({"type": "response.output_item.done", "output_index": 1, "item":
                {"type": "message", "content": [{"type": "refusal", "refusal": "Still no."}]}}),
        ]);
        assert_eq!(refusals(&evs2), "No.Still no.", "{evs2:?}");
    }

    #[test]
    fn streamed_text_with_unstreamed_refusal_part_emits_only_the_refusal() {
        let evs = decode(&[
            json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "Hi"}),
            json!({"type": "response.output_item.done", "output_index": 0,
                "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": [
                    {"type": "output_text", "text": "Hi"},
                    {"type": "refusal", "refusal": "but no."}]}}),
        ]);
        assert_eq!(
            evs,
            vec![
                StreamEvent::TextDelta { text: "Hi".into() },
                refusal("but no.")
            ]
        );
        // And the reverse: a streamed refusal with an unstreamed text part.
        let evs = decode(&[
            json!({"type": "response.refusal.delta", "item_id": "msg_1", "delta": "No."}),
            json!({"type": "response.output_item.done", "output_index": 0,
                "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": [
                    {"type": "refusal", "refusal": "No."},
                    {"type": "output_text", "text": "Sorry."}]}}),
        ]);
        assert_eq!(
            evs,
            vec![
                refusal("No."),
                StreamEvent::TextDelta {
                    text: "Sorry.".into()
                }
            ]
        );
    }

    #[test]
    fn encrypted_only_reasoning_done_is_progress() {
        let evs = decode(&[
            created(),
            json!({"type": "response.output_item.added", "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
            json!({"type": "response.output_item.done", "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "gAAAAenc"}}),
        ]);
        assert!(
            evs.contains(&StreamEvent::SignatureDelta {
                signature: "gAAAAenc".into()
            }),
            "{evs:?}"
        );
        assert!(evs.contains(&StreamEvent::Progress), "{evs:?}");
        assert!(
            !evs.iter()
                .any(|e| matches!(e, StreamEvent::ThinkingDelta { .. })),
            "{evs:?}"
        );
    }

    #[test]
    fn streamed_reasoning_done_still_carries_signature() {
        let evs = decode(&[
            json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "delta": "plan"}),
            json!({"type": "response.output_item.done", "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_1",
                    "summary": [{"type": "summary_text", "text": "plan"}], "encrypted_content": "enc"}}),
        ]);
        assert_eq!(
            evs.iter()
                .filter(|e| matches!(e, StreamEvent::ThinkingDelta { .. }))
                .count(),
            1,
            "{evs:?}"
        );
        assert!(evs.contains(&StreamEvent::SignatureDelta {
            signature: "enc".into()
        }));
    }

    #[test]
    fn opaque_item_done_is_a_verbatim_raw_item() {
        let item = json!({"type": "custom_tool_call", "id": "ctc_1", "call_id": "call_1",
            "name": "exec", "input": "ls", "status": "completed"});
        let evs = decode(&[
            json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        ]);
        assert_eq!(evs, vec![StreamEvent::RawItem { item }]);
        assert!(progressed(&evs));
    }

    #[test]
    fn empty_completed_response_is_not_progress() {
        let evs = decode(&[created(), completed()]);
        assert!(!progressed(&evs), "{evs:?}");
        assert!(!evs.contains(&StreamEvent::Progress));
    }

    #[test]
    fn empty_message_and_reasoning_shells_are_not_progress() {
        for ty in ["message", "reasoning"] {
            let shell = json!({"type": ty, "id": "it_1", "content": [], "summary": []});
            let evs = decode(&[
                created(),
                json!({"type": "response.output_item.added", "output_index": 0, "item": shell}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": shell}),
                completed(),
            ]);
            assert!(!progressed(&evs), "{ty}: {evs:?}");

            let failed = decode(&[
                created(),
                json!({"type": "response.output_item.added", "output_index": 0, "item": shell}),
                json!({"type": "response.failed", "response": {"error":
                    {"code": "server_error", "message": "boom"}}}),
            ]);
            assert!(!progressed(&failed), "{ty}: {failed:?}");
            assert!(
                failed
                    .iter()
                    .any(|e| matches!(e, StreamEvent::Error { .. }))
            );
        }
        // Empty `encrypted_content` and an empty refusal are not progress either.
        let evs = decode(&[
            json!({"type": "response.output_item.done", "item": {"type": "reasoning",
                "summary": [], "encrypted_content": ""}}),
            json!({"type": "response.output_item.done", "item": {"type": "message",
                "content": [{"type": "refusal", "refusal": ""}]}}),
        ]);
        assert!(!progressed(&evs), "{evs:?}");
    }

    #[test]
    fn missing_or_empty_item_type_is_not_progress() {
        for item in [
            json!({"id": "x"}),
            json!({"type": "", "id": "x"}),
            json!({"type": 7}),
        ] {
            let evs = decode(&[
                json!({"type": "response.output_item.added", "item": item}),
                json!({"type": "response.output_item.done", "item": item}),
            ]);
            assert!(evs.is_empty(), "{item}: {evs:?}");
        }
        assert!(decode(&[json!({"type": "response.output_item.added"})]).is_empty());
    }

    #[test]
    fn decode_json_of_non_api_json_only_opens_a_message() {
        for v in [
            json!({"status": "ok"}),
            json!({"detail": "not found"}),
            json!({}),
        ] {
            let evs = decode_json(&v);
            assert!(
                evs.iter()
                    .all(|e| matches!(e, StreamEvent::MessageStart { .. })),
                "{v}: {evs:?}"
            );
        }
        // a real, empty Responses object still completes
        for v in [
            json!({"status": "completed", "output": []}),
            json!({"output": []}),
            json!({"usage": {"input_tokens": 1, "output_tokens": 0}}),
            json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}}),
        ] {
            let evs = decode_json(&v);
            assert!(
                evs.iter().any(|e| matches!(e, StreamEvent::Stop { .. })),
                "{v}: {evs:?}"
            );
        }
    }

    #[test]
    fn decode_json_opaque_outputs_are_progress() {
        let resp = |output: Value| {
            json!({"id": "resp_1", "model": "gpt", "status": "completed", "output": output,
                "usage": {"input_tokens": 1, "output_tokens": 1}})
        };
        for output in [
            json!([{"type": "custom_tool_call", "call_id": "call_1", "name": "exec", "input": "ls"}]),
            json!([{"type": "message", "role": "assistant",
                "content": [{"type": "refusal", "refusal": "No."}]}]),
            json!([{"type": "reasoning", "summary": [], "encrypted_content": "enc"}]),
        ] {
            let evs = decode_json(&resp(output.clone()));
            assert!(progressed(&evs), "{output}: {evs:?}");
        }
        assert!(!progressed(&decode_json(&resp(json!([])))));
        // The opaque item and the refusal survive the round trip.
        let ctc = json!({"type": "custom_tool_call", "call_id": "call_1", "name": "exec",
            "input": "ls"});
        let evs = decode_json(&resp(json!([ctc,
            {"type": "message", "role": "assistant",
                "content": [{"type": "refusal", "refusal": "No."}]}])));
        assert!(evs.contains(&StreamEvent::RawItem { item: ctc.clone() }));
        assert!(evs.contains(&refusal("No.")));
        let out = assemble(&Assembled::from_events(&evs), "m");
        assert_eq!(out["output"][0], ctc);
        assert_eq!(
            out["output"][1]["content"][0],
            json!({"type": "refusal", "refusal": "No."})
        );
    }

    #[test]
    fn image_generation_shell_then_failure_is_not_progress() {
        let evs = decode(&[
            created(),
            json!({"type": "response.output_item.added", "output_index": 0,
                "item": {"type": "image_generation_call", "id": "ig_1", "status": "in_progress"}}),
            json!({"type": "response.failed", "response": {"error":
                {"code": "server_error", "message": "image generation failed"}}}),
        ]);
        assert!(!progressed(&evs), "{evs:?}");
        assert!(!evs.contains(&StreamEvent::Progress), "{evs:?}");
        assert_eq!(
            evs.iter()
                .filter(|e| matches!(e, StreamEvent::Error { .. }))
                .count(),
            1,
            "{evs:?}"
        );
        // The finished image is still progress, at its `output_item.done`.
        let done = decode(&[
            json!({"type": "response.output_item.done", "output_index": 0,
            "item": {"type": "image_generation_call", "id": "ig_1", "status": "completed",
                "output_format": "png", "result": "AAAA"}}),
        ]);
        assert!(progressed(&done), "{done:?}");
    }

    #[test]
    fn refusal_message_after_streamed_text_is_progress() {
        // An empty text delta does not mark the message as streamed.
        let evs = decode(&[
            json!({"type": "response.output_text.delta", "item_id": "msg_0", "delta": ""}),
            json!({"type": "response.output_item.done", "output_index": 0,
                "item": {"type": "message", "id": "msg_0", "role": "assistant",
                    "content": [{"type": "refusal", "refusal": "No."}]}}),
        ]);
        assert!(evs.contains(&refusal("No.")), "{evs:?}");

        // A streamed text message is not replayed at its `done`, and the next
        // (refusal-only) message is still decoded.
        let evs = decode(&[
            json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "Hi"}),
            json!({"type": "response.output_item.done", "output_index": 0,
                "item": {"type": "message", "id": "msg_1", "role": "assistant",
                    "content": [{"type": "output_text", "text": "Hi"}]}}),
            json!({"type": "response.output_item.done", "output_index": 1,
                "item": {"type": "message", "id": "msg_2", "role": "assistant",
                    "content": [{"type": "refusal", "refusal": "I can't help with that."}]}}),
        ]);
        assert_eq!(
            evs.iter()
                .filter(|e| matches!(e, StreamEvent::TextDelta { .. }))
                .count(),
            1,
            "{evs:?}"
        );
        assert_eq!(
            evs.last(),
            Some(&refusal("I can't help with that.")),
            "{evs:?}"
        );
    }

    #[test]
    fn empty_summary_delta_then_encrypted_reasoning_is_progress() {
        let evs = decode(&[
            json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "delta": ""}),
            json!({"type": "response.output_item.done", "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_1", "summary": [],
                    "encrypted_content": "gAAAAenc"}}),
        ]);
        assert!(
            evs.contains(&StreamEvent::SignatureDelta {
                signature: "gAAAAenc".into()
            }),
            "{evs:?}"
        );
        assert!(evs.contains(&StreamEvent::Progress), "{evs:?}");
    }

    #[test]
    fn writers_and_assembler_ignore_progress() {
        let mut chat = ChatWriter::new("m");
        let mut anth = AnthropicWriter::new("m");
        let mut resp = ResponsesWriter::new("m");
        let writers: [&mut dyn Writer; 3] = [&mut chat, &mut anth, &mut resp];
        for w in writers {
            assert!(w.write(&StreamEvent::Progress).is_empty());
            let _ = w.write(&StreamEvent::MessageStart {
                id: None,
                model: None,
            });
            assert!(w.write(&StreamEvent::Progress).is_empty());
        }
        let a = Assembled::from_events(&[StreamEvent::Progress, StreamEvent::Progress]);
        assert!(a.parts.is_empty());
        assert!(!a.has_output());
        assert!(a.error.is_none() && a.stop.is_none());
        // The Responses writer's final object is unchanged by a Progress marker.
        let mut w = ResponsesWriter::new("m");
        w.write(&StreamEvent::Progress);
        let tail = w.finish();
        let frames = crate::sse::SseParser::new().push(&tail.concat());
        let done: Value = serde_json::from_str(&frames.last().unwrap().data).unwrap();
        assert_eq!(done["response"]["output"], json!([]));
    }
}

#[cfg(test)]
mod raw_and_refusal_tests {
    use super::*;
    use crate::dialect::{anthropic, openai_chat};
    use pill_router_core::ModelFamily;

    fn written(w: &mut dyn Writer, evs: &[StreamEvent]) -> Vec<Value> {
        let mut bytes = Vec::new();
        for e in evs {
            for b in w.write(e) {
                bytes.extend_from_slice(&b);
            }
        }
        for b in w.finish() {
            bytes.extend_from_slice(&b);
        }
        SseParser::new()
            .push(&bytes)
            .into_iter()
            .filter(|f| f.data != "[DONE]")
            .map(|f| serde_json::from_str(&f.data).unwrap())
            .collect()
    }

    fn ctc() -> Value {
        json!({"type": "custom_tool_call", "id": "ctc_1", "call_id": "call_exec_1",
            "name": "exec", "input": "ls -la", "status": "completed"})
    }

    fn events() -> Vec<StreamEvent> {
        vec![
            StreamEvent::MessageStart {
                id: Some("resp_up".into()),
                model: Some("gpt".into()),
            },
            StreamEvent::RefusalDelta {
                text: "I can't ".into(),
            },
            StreamEvent::RefusalDelta {
                text: "help.".into(),
            },
            StreamEvent::RawItem { item: ctc() },
            StreamEvent::Stop {
                reason: "end_turn".into(),
            },
        ]
    }

    #[test]
    fn responses_writer_streams_refusals_and_raw_items() {
        let mut w = ResponsesWriter::for_producer("m", ModelFamily::Openai);
        let frames = written(&mut w, &events());
        let deltas: String = frames
            .iter()
            .filter(|f| f["type"] == "response.refusal.delta")
            .map(|f| f["delta"].as_str().unwrap())
            .collect();
        assert_eq!(deltas, "I can't help.");
        assert!(
            frames
                .iter()
                .any(|f| f["type"] == "response.refusal.done" && f["refusal"] == "I can't help.")
        );
        let done: Vec<&Value> = frames
            .iter()
            .filter(|f| f["type"] == "response.output_item.done")
            .map(|f| &f["item"])
            .collect();
        assert_eq!(done.len(), 2, "{frames:?}");
        assert_eq!(
            done[0]["content"],
            json!([{"type": "refusal", "refusal": "I can't help."}])
        );
        assert_eq!(*done[1], ctc());
        let last = frames.last().unwrap();
        assert_eq!(last["type"], "response.completed");
        assert_eq!(last["response"]["output"][1], ctc());
        assert_eq!(
            last["response"]["output"][0]["content"][0]["refusal"],
            "I can't help."
        );
    }

    #[test]
    fn chat_maps_refusals_and_drops_raw_items() {
        let a = Assembled::from_events(&events());
        let v = openai_chat::assemble(&a, "m");
        let msg = &v["choices"][0]["message"];
        assert_eq!(msg["refusal"], "I can't help.");
        assert!(msg["content"].is_null(), "{msg}");
        assert!(!v.to_string().contains("custom_tool_call"), "{v}");

        let mut w = openai_chat::ChatWriter::new("m");
        let frames = written(&mut w, &events());
        let refusal: String = frames
            .iter()
            .filter_map(|f| f["choices"][0]["delta"]["refusal"].as_str())
            .collect();
        assert_eq!(refusal, "I can't help.");
        assert!(
            !serde_json::to_string(&frames)
                .unwrap()
                .contains("custom_tool_call")
        );
    }

    #[test]
    fn anthropic_maps_refusals_to_text_and_drops_raw_items() {
        let a = Assembled::from_events(&events());
        let v = anthropic::assemble(&a, "m");
        assert_eq!(
            v["content"],
            json!([{"type": "text", "text": "I can't help."}]),
            "{v}"
        );

        let mut w = anthropic::AnthropicWriter::new("m");
        let frames = written(&mut w, &events());
        let text: String = frames
            .iter()
            .filter(|f| f["delta"]["type"] == "text_delta")
            .map(|f| f["delta"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(text, "I can't help.");
        assert!(
            !serde_json::to_string(&frames)
                .unwrap()
                .contains("custom_tool_call")
        );
    }

    fn sse_of(frames: &[Value]) -> String {
        frames
            .iter()
            .map(|v| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap()))
            .collect()
    }

    fn collect(body: &str, split: usize) -> ResponsesCollector {
        let mut c = ResponsesCollector::default();
        for part in body.as_bytes().chunks(split) {
            c.push(part);
        }
        c.finish();
        c
    }

    #[test]
    fn collector_keeps_the_final_response_verbatim() {
        let msg = json!({"type": "message", "id": "msg_up", "role": "assistant",
            "status": "incomplete", "content": [{"type": "output_text", "text": "hel",
                "annotations": [{"type": "url_citation", "url": "https://example.com"}]}]});
        let resp = json!({"id": "resp_up", "object": "response", "model": "gpt-up",
            "status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"},
            "output": [msg], "usage": {"input_tokens": 3, "output_tokens": 1},
            "service_tier": "default"});
        let body = sse_of(&[
            json!({"type": "response.created", "response": {"id": "resp_up", "output": []}}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": msg}),
            json!({"type": "response.incomplete", "response": resp}),
        ]);
        for split in [1, 7, body.len()] {
            let out = collect(&body, split)
                .into_response("client-model", true)
                .unwrap();
            let mut want = resp.clone();
            want["model"] = json!("client-model");
            assert_eq!(out, want, "split {split}");
        }
    }

    #[test]
    fn collector_fills_empty_output_in_index_order_and_strips_foreign_signatures() {
        let rs = json!({"type": "reasoning", "id": "rs_up", "summary": [],
            "encrypted_content": "gAAAA-sig"});
        let body = sse_of(&[
            json!({"type": "response.output_item.done", "output_index": 1, "item": ctc()}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": rs}),
            // Codex reports `output: []` and no `object` on its final response.
            json!({"type": "response.completed", "response": {"id": "resp_up",
                "status": "completed", "output": [], "usage": {"input_tokens": 1}}}),
        ]);
        let out = collect(&body, 5).into_response("m", true).unwrap();
        assert_eq!(out["object"], "response");
        assert_eq!(out["model"], "m");
        assert_eq!(out["output"], json!([rs, ctc()]));

        let out = collect(&body, 5).into_response("m", false).unwrap();
        assert!(out["output"][0].get("encrypted_content").is_none(), "{out}");
        assert_eq!(out["output"][0]["id"], "rs_up");
        assert!(!out.to_string().contains("gAAAA-sig"));
    }

    #[test]
    fn collector_orders_indexed_items_first_and_unindexed_in_arrival_order() {
        let it = |id: &str| json!({"type": "custom_tool_call", "id": id});
        let body = sse_of(&[
            json!({"type": "response.output_item.done", "item": it("late_a")}),
            json!({"type": "response.output_item.done", "output_index": 2, "item": it("two")}),
            json!({"type": "response.output_item.done", "item": it("late_b")}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": it("zero")}),
            json!({"type": "response.output_item.done", "output_index": 1, "item": it("one")}),
            json!({"type": "response.completed", "response": {"id": "r", "output": []}}),
        ]);
        let out = collect(&body, 9).into_response("m", true).unwrap();
        let ids: Vec<&str> = out["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["zero", "one", "two", "late_a", "late_b"]);
    }

    #[test]
    fn collector_skips_delta_frames_and_reads_event_less_frames_by_type() {
        let mut c = ResponsesCollector::default();
        // A delta whose text mentions a kept type is still not a kept frame.
        c.frame(&SseFrame {
            event: Some("response.output_text.delta".into()),
            data: json!({"type": "response.output_text.delta",
                "delta": "response.completed"})
            .to_string(),
        });
        assert!(c.response.is_none() && c.items.is_empty());
        // Frames with no `event:` line are matched on their data.
        c.frame(&SseFrame {
            event: None,
            data: json!({"type": "response.output_item.done", "output_index": 0,
                "item": ctc()})
            .to_string(),
        });
        c.frame(&SseFrame {
            event: None,
            data: json!({"type": "response.completed", "response": {"id": "r", "output": []}})
                .to_string(),
        });
        let out = c.into_response("m", true).unwrap();
        assert_eq!(out["output"], json!([ctc()]));
    }

    #[test]
    fn collector_without_a_final_response_yields_none() {
        let body = sse_of(&[
            json!({"type": "response.output_item.done", "output_index": 0, "item": ctc()}),
        ]);
        assert!(collect(&body, 3).into_response("m", true).is_none());
        // An unterminated trailing frame is still read at `finish`.
        let tail = format!(
            "data: {}",
            json!({"type": "response.completed", "response": {"id": "r", "output": []}})
        );
        let out = collect(&tail, 4).into_response("m", true).unwrap();
        assert_eq!(out["id"], "r");
    }
}

#[cfg(test)]
mod incomplete_tests {
    use super::*;
    use crate::sse::SseParser;

    #[test]
    fn absurd_token_counts_saturate() {
        let near = u64::MAX - 1;
        // The input sum overflows on its own.
        let v = usage_json(&Usage {
            input_tokens: near,
            output_tokens: near,
            cache_read_tokens: near,
            cache_write_tokens: near,
            ..Default::default()
        });
        assert_eq!(v["input_tokens"], u64::MAX);
        assert_eq!(v["output_tokens"], near);
        assert_eq!(v["total_tokens"], u64::MAX);
        // Only the total does.
        let v = usage_json(&Usage {
            input_tokens: near,
            output_tokens: near,
            ..Default::default()
        });
        assert_eq!(v["input_tokens"], near);
        assert_eq!(v["total_tokens"], u64::MAX);
    }

    #[test]
    fn assemble_marks_max_tokens_incomplete_with_reason() {
        let a = Assembled {
            parts: vec![OutPart::Text("cut of".into())],
            stop: Some("max_tokens".into()),
            ..Default::default()
        };
        let v = assemble(&a, "m");
        assert_eq!(v["status"], "incomplete");
        assert_eq!(
            v["incomplete_details"],
            json!({"reason": "max_output_tokens"})
        );
        // And it decodes back to the same stop reason.
        let evs = decode_json(&v);
        assert!(
            evs.iter()
                .any(|e| matches!(e, StreamEvent::Stop { reason } if reason == "max_tokens"))
        );
    }

    #[test]
    fn assemble_completed_has_no_incomplete_details() {
        for stop in [
            None,
            Some("end_turn"),
            Some("tool_use"),
            Some("stop_sequence"),
        ] {
            let a = Assembled {
                stop: stop.map(str::to_string),
                ..Default::default()
            };
            let v = assemble(&a, "m");
            assert_eq!(v["status"], "completed", "{stop:?}");
            assert!(v.get("incomplete_details").is_none(), "{stop:?}");
        }
    }

    fn stream(stop: &str) -> Vec<(Option<String>, Value)> {
        let mut w = ResponsesWriter::new("m");
        let mut bytes = Vec::new();
        for e in [
            StreamEvent::TextDelta { text: "hel".into() },
            StreamEvent::Stop {
                reason: stop.into(),
            },
        ] {
            for b in w.write(&e) {
                bytes.extend_from_slice(&b);
            }
        }
        for b in w.finish() {
            bytes.extend_from_slice(&b);
        }
        SseParser::new()
            .push(&bytes)
            .into_iter()
            .map(|f| (f.event, serde_json::from_str(&f.data).unwrap()))
            .collect()
    }

    #[test]
    fn writer_ends_max_tokens_stream_with_response_incomplete() {
        let frames = stream("max_tokens");
        let (event, last) = frames.last().unwrap();
        assert_eq!(event.as_deref(), Some("response.incomplete"));
        assert_eq!(last["type"], "response.incomplete");
        assert_eq!(last["response"]["status"], "incomplete");
        assert_eq!(
            last["response"]["incomplete_details"]["reason"],
            "max_output_tokens"
        );
        assert!(
            !frames
                .iter()
                .any(|(_, f)| f["type"] == "response.completed")
        );
    }

    #[test]
    fn writer_ends_normal_stream_with_response_completed() {
        let frames = stream("end_turn");
        let (event, last) = frames.last().unwrap();
        assert_eq!(event.as_deref(), Some("response.completed"));
        assert_eq!(last["response"]["status"], "completed");
        assert!(last["response"].get("incomplete_details").is_none());
    }
}
