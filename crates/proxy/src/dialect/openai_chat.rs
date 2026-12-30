//! OpenAI Chat Completions API.

use bytes::Bytes;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};

use super::{
    Assembled, Decoder, OutPart, Writer, flatten_text, new_id, norm_stop, now_unix,
    thinking_effort, tool_choice_from_openai, tool_choice_to_openai,
};
use crate::canonical::{
    CanonMessage, CanonTool, CanonicalRequest, ContentPart, ImageSource, Role, StreamEvent, Usage,
    classify_error_text,
};
use crate::sse::{SseFrame, frame};

/// Fields the canonical request holds, so never copied into `extra`. Not
/// `tools` and `tool_choice`: the parser reads them, but they travel in
/// `extra` too, so a same-origin rebuild sends them as the client did
/// ([`super::build_request`]; [`super::MediaShape::wire_tools`]). Nothing
/// of `extra` crosses wires.
const KNOWN: &[&str] = &[
    "model",
    "messages",
    "max_tokens",
    "max_completion_tokens",
    "temperature",
    "stream",
    "stream_options",
    "reasoning_effort",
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

/// A chat message, as the parser reads it.
enum Msg {
    /// A `system` / `developer` message's text.
    System(String),
    /// A `tool` message's result and the images lifted from its content.
    Tool(ContentPart, Vec<ContentPart>),
    /// Any other message's turn role and parts.
    Turn(Role, Vec<ContentPart>),
}

impl Msg {
    /// A message of any role that adds no part (a user `content` of `""`,
    /// `null` or `[]`, say): transparent to the held tool images, as a
    /// `system` / `developer` message is.
    fn adds_nothing(&self) -> bool {
        matches!(self, Msg::Turn(_, parts) if parts.is_empty())
    }

    /// An assistant message that adds only thinking or blank text, or
    /// nothing (no tool calls, refusal words or media).
    fn quiet(&self) -> bool {
        match self {
            Msg::Turn(Role::Assistant, parts) => parts.iter().all(|p| match p {
                ContentPart::Thinking { .. } => true,
                ContentPart::Text { text } => text.trim().is_empty(),
                _ => false,
            }),
            _ => false,
        }
    }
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
    let mut messages: Vec<CanonMessage> = Vec::new();
    // Images lifted from `tool` messages, held until the run of tool
    // messages ends and placed after it, in source order, in the same user
    // turn (with parallel calls, N images follow N results, and that order
    // is the only link from an image to its call). A `system` /
    // `developer` message, or any message that adds no part, never places
    // them. Nor does a quiet assistant message (one that adds only thinking or blank text,
    // or nothing: no tool calls, refusal or media) whose next message
    // adding a part (past `system` / `developer` messages, ones that add
    // no part and further quiet ones) is a `tool` message: most writers drop that thinking,
    // and the Anthropic writer drops that blank text (chat and Gemini drop
    // empty text), joining the results around it into one turn, as the
    // Anthropic and Responses parses hold them. Pass 1 parses each message
    // to the parts it adds; pass 2 places them.
    let mut parsed: Vec<Msg> = Vec::new();
    for m in obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("missing `messages`")?
    {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        parsed.push(match role {
            "system" | "developer" => {
                Msg::System(flatten_text(m.get("content").unwrap_or(&Value::Null)))
            }
            "tool" => {
                let content = m.get("content").unwrap_or(&Value::Null);
                Msg::Tool(
                    ContentPart::ToolResult {
                        tool_use_id: m
                            .get("tool_call_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        content: flatten_text(content),
                        is_error: false,
                    },
                    tool_images(content).collect(),
                )
            }
            _ => {
                let r = if role == "assistant" {
                    Role::Assistant
                } else {
                    Role::User
                };
                let mut parts = Vec::new();
                // Thinking: the first source with text, in the order
                // [`request_reasoning`] reads them: `reasoning_content`,
                // `reasoning` (as the response decoder,
                // [`plain_reasoning`]), `reasoning_text`, the
                // `reasoning_details` text/summary ([`details_text`]), the
                // `thinking_blocks` thinking. A lower source with text is a
                // mirror of the higher one. A key the parse cannot read is
                // marked passthrough only by the scan
                // ([`super::is_uncanonical_chat_reasoning`]).
                //
                // Never with a signature: a chat request's origin family is
                // OpenAI, so a client signature (a Claude or Gemini one from
                // behind a gateway) would be kept for an OpenAI target and
                // sent on as `encrypted_content`. A signed or encrypted
                // payload is pinned by the scan instead
                // ([`super::has_pinned_chat_reasoning`]).
                if let Some(text) = request_reasoning(m) {
                    parts.push(ContentPart::Thinking {
                        text,
                        signature: None,
                    });
                }
                match m.get("content") {
                    Some(Value::String(s)) if !s.is_empty() => {
                        parts.push(ContentPart::Text { text: s.clone() })
                    }
                    Some(Value::Array(items)) => {
                        for it in items {
                            // A bare string, or a type-less part with a
                            // string `text`: text, in place.
                            if let Some(text) = super::untyped_text(it) {
                                parts.push(ContentPart::Text { text: text.into() });
                                continue;
                            }
                            match it.get("type").and_then(Value::as_str) {
                                Some("text") => parts.push(ContentPart::Text {
                                    text: it
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .into(),
                                }),
                                Some("image_url") => {
                                    let url = it
                                        .get("image_url")
                                        .and_then(|u| u.get("url").or(Some(u)))
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    parts.push(ContentPart::Image {
                                        source: ImageSource::from_url(url),
                                    })
                                }
                                // A refusal part: its text, as sent.
                                Some("refusal") => parts.extend(
                                    super::refusal_text(it).map(|text| ContentPart::Text { text }),
                                ),
                                _ => parts.extend(super::media_wire::parse_chat_part(it)),
                            }
                        }
                    }
                    _ => {}
                }
                // An assistant's `refusal` (the router's own output shape,
                // resent): assistant text after its content, before its
                // tool calls, with no marker added.
                if r == Role::Assistant {
                    parts.extend(super::refusal_text(m).map(|text| ContentPart::Text { text }));
                }
                // Each entry as a function call. One that is not (a
                // `custom` call, a missing `function` or `name`, a
                // non-string `arguments`) is marked passthrough only by
                // the scan ([`super::is_uncanonical_chat_tool_call`]), so
                // it never crosses wires as an empty-named call.
                for tc in m
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let f = tc.get("function").unwrap_or(&Value::Null);
                    parts.push(ContentPart::ToolUse {
                        id: tc
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: f
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        input: super::parse_args(
                            f.get("arguments").and_then(Value::as_str).unwrap_or("{}"),
                        ),
                        signature: None,
                    });
                }
                Msg::Turn(r, parts)
            }
        });
    }
    // Per message, whether the next message from it on that adds a part,
    // past `system` / `developer`, partless and quiet ones, is a `tool`
    // message (one backward pass, so the lookahead stays linear).
    let mut run_goes_on = vec![false; parsed.len()];
    let mut next = false;
    for (i, m) in parsed.iter().enumerate().rev() {
        match m {
            Msg::System(_) => {}
            m if m.adds_nothing() || m.quiet() => {}
            Msg::Tool(..) => next = true,
            Msg::Turn(..) => next = false,
        }
        run_goes_on[i] = next;
    }
    let mut held: Vec<ContentPart> = Vec::new();
    for (i, m) in parsed.into_iter().enumerate() {
        let holds = m.quiet() && run_goes_on.get(i + 1) == Some(&true);
        match m {
            Msg::System(text) => system.push(text),
            Msg::Tool(result, images) => {
                push_part(&mut messages, Role::User, result);
                held.extend(images);
            }
            // Adds nothing, so places nothing.
            Msg::Turn(_, parts) if parts.is_empty() => {}
            Msg::Turn(r, parts) => {
                if !holds {
                    for p in held.drain(..) {
                        push_part(&mut messages, Role::User, p);
                    }
                }
                for p in parts {
                    push_part(&mut messages, r, p);
                }
            }
        }
    }
    for p in held {
        push_part(&mut messages, Role::User, p);
    }
    let tools = obj
        .get("tools")
        .and_then(Value::as_array)
        .map(|ts| {
            ts.iter()
                .filter_map(|t| {
                    let f = t.get("function")?;
                    Some(CanonTool {
                        name: f.get("name")?.as_str()?.to_string(),
                        description: f
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        input_schema: f
                            .get("parameters")
                            .cloned()
                            .unwrap_or_else(|| json!({"type": "object"})),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let extra: Map<String, Value> = obj
        .iter()
        .filter(|(k, _)| !KNOWN.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Ok(CanonicalRequest {
        model,
        system: (!system.is_empty()).then(|| system.join("\n\n")),
        messages,
        max_tokens: obj
            .get("max_completion_tokens")
            .or_else(|| obj.get("max_tokens"))
            .and_then(Value::as_u64),
        temperature: obj.get("temperature").and_then(Value::as_f64),
        stream: obj.get("stream").and_then(Value::as_bool).unwrap_or(false),
        tools,
        tool_choice: obj.get("tool_choice").map(tool_choice_from_openai),
        parallel_tool_calls: obj.get("parallel_tool_calls").and_then(Value::as_bool),
        thinking: obj
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(|e| json!({"effort": e})),
        extra,
        origin: None,
    })
}

/// The images of a `tool` message's `content` array, lifted to canonical
/// user images (the tool result keeps its text, which may be empty; the
/// router adds no words): each `image_url` part, in order. The parser
/// places them after the run of tool messages.
fn tool_images(content: &Value) -> impl Iterator<Item = ContentPart> + '_ {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p.get("type").and_then(Value::as_str) == Some("image_url"))
        .map(|p| ContentPart::Image {
            source: ImageSource::from_url(super::url_of(p.get("image_url")).unwrap_or_default()),
        })
}

pub fn build_request(
    req: &CanonicalRequest,
    upstream_model: &str,
) -> Result<Value, super::BuildError> {
    let mut messages = Vec::new();
    if let Some(s) = &req.system {
        messages.push(json!({"role": "system", "content": s}));
    }
    // The run of consecutive user messages since the last assistant
    // message sent: its `tool` messages and its `user` messages, placed by
    // [`push_user_run`].
    let mut tools: Vec<Value> = Vec::new();
    let mut users: Vec<Value> = Vec::new();
    for m in &req.messages {
        match m.role {
            Role::User => {
                let mut parts = Vec::new();
                for p in &m.content {
                    match p {
                        ContentPart::Text { text } => parts.push(json!({"type": "text", "text": text})),
                        ContentPart::Image { source } => {
                            parts.push(json!({"type": "image_url", "image_url": {"url": source.as_data_url()}}))
                        }
                        ContentPart::Media {
                            kind,
                            source,
                            filename,
                        } => parts.push(super::media_wire::chat_part(
                            *kind,
                            source,
                            filename.as_deref(),
                        )?),
                        ContentPart::ToolResult {
                            tool_use_id, content, ..
                        } => tools.push(json!({"role": "tool", "tool_call_id": tool_use_id, "content": content})),
                        _ => {}
                    }
                }
                // A user turn sends no empty text part beside another part
                // (its tool results too); whitespace is still sent. A user
                // turn of only empty text is sent unchanged, never dropped.
                let empty_text = |p: &Value| p["type"] == "text" && p["text"] == "";
                let other_result = m
                    .content
                    .iter()
                    .any(|p| matches!(p, ContentPart::ToolResult { .. }));
                if other_result || parts.iter().any(|p| !empty_text(p)) {
                    parts.retain(|p| !empty_text(p));
                }
                if !parts.is_empty() {
                    let content = if parts.len() == 1 && parts[0]["type"] == "text" {
                        parts[0]["text"].clone()
                    } else {
                        Value::Array(parts)
                    };
                    users.push(json!({"role": "user", "content": content}));
                }
            }
            Role::Assistant => {
                let mut text = String::new();
                let mut calls = Vec::new();
                for p in &m.content {
                    match p {
                        ContentPart::Text { text: t } => text.push_str(t),
                        ContentPart::ToolUse {
                            id, name, input, ..
                        } => calls.push(json!({
                            "id": id, "type": "function",
                            "function": {"name": name, "arguments": input.to_string()}
                        })),
                        // An assistant turn holds no media on this wire.
                        ContentPart::Media { kind, .. } => {
                            return Err(super::BuildError::MediaUnmapped { kind: *kind });
                        }
                        _ => {}
                    }
                }
                // An assistant turn with neither text nor calls (only
                // thinking, which this wire cannot carry) adds no message:
                // an empty assistant message between the `tool` messages
                // answering one turn's calls would orphan the later ones.
                if text.is_empty() && calls.is_empty() {
                    continue;
                }
                push_user_run(&mut messages, &mut tools, &mut users);
                let mut msg = json!({"role": "assistant", "content": text});
                if !calls.is_empty() {
                    msg["tool_calls"] = Value::Array(calls);
                }
                messages.push(msg);
            }
        }
    }
    push_user_run(&mut messages, &mut tools, &mut users);
    let mut out = json!({"model": upstream_model, "messages": messages, "stream": req.stream});
    let o = out.as_object_mut().expect("object");
    if req.stream {
        o.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if let Some(m) = req.max_tokens {
        o.insert("max_tokens".into(), json!(m));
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
                    .map(|t| {
                        json!({"type": "function", "function": {
                            "name": t.name, "description": t.description, "parameters": t.input_schema
                        }})
                    })
                    .collect(),
            ),
        );
    }
    if let Some(tc) = &req.tool_choice {
        o.insert("tool_choice".into(), tool_choice_to_openai(tc, false));
    }
    // One tool call per turn ([`CanonicalRequest::one_call_per_turn`]).
    if req.one_call_per_turn() {
        o.insert("parallel_tool_calls".into(), json!(false));
    }
    if let Some(e) = req.thinking.as_ref().and_then(thinking_effort) {
        o.insert("reasoning_effort".into(), json!(e));
    }
    Ok(out)
}

/// Push the run of consecutive canonical user messages since the last
/// assistant message sent onto `messages`: every `tool` message of the run
/// first, in source order, then every `user` message, in source order.
/// Chat wants an assistant turn's `tool_calls` answered by the `tool`
/// messages right after it, so a user message (a lifted tool-result image,
/// text) must never go between them, even when the results that answer
/// one turn come in several canonical messages (split by the client, or
/// joined across an assistant turn this wire drops, such as one holding
/// only thinking). The Gemini writer's run rule, on this wire.
fn push_user_run(messages: &mut Vec<Value>, tools: &mut Vec<Value>, users: &mut Vec<Value>) {
    messages.append(tools);
    messages.append(users);
}

/// Split every assistant message carrying more than `max` `tool_calls` into
/// consecutive assistant messages of at most `max` calls each, for upstreams
/// that cap the calls per message.
///
/// Each chunk is immediately followed by the `role: "tool"` results of its
/// own calls, taken from the contiguous run of tool messages after the
/// original assistant message (whatever their order there; repeated
/// `tool_call_id`s are paired first in, first out). Only the first chunk keeps
/// the original message's content and extra fields; later chunks carry empty
/// content (`null` when the original's was `null` or absent). Tool messages of
/// the run that pair with no call follow the last chunk in their original
/// order, so nothing is dropped. `max == 0` disables splitting.
pub fn split_oversized_tool_calls(body: &mut Value, max: usize) {
    if max == 0 {
        return;
    }
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let role_is = |m: &Value, r: &str| m.get("role").and_then(Value::as_str) == Some(r);
    let oversized = |m: &Value| {
        role_is(m, "assistant")
            && m.get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|c| c.len() > max)
    };
    if !messages.iter().any(oversized) {
        return;
    }
    let old = std::mem::take(messages);
    let mut out = Vec::with_capacity(old.len() + 8);
    let mut it = old.into_iter().peekable();
    while let Some(mut msg) = it.next() {
        if !oversized(&msg) {
            out.push(msg);
            continue;
        }
        let Some(Value::Array(calls)) = msg.as_object_mut().and_then(|o| o.remove("tool_calls"))
        else {
            out.push(msg);
            continue;
        };
        // The contiguous tool results answering this message, indexed by id.
        let mut run: Vec<Option<Value>> = Vec::new();
        while let Some(t) = it.next_if(|m| role_is(m, "tool")) {
            run.push(Some(t));
        }
        let mut by_id: HashMap<String, VecDeque<usize>> = HashMap::new();
        for (i, t) in run.iter().enumerate() {
            if let Some(id) = t
                .as_ref()
                .and_then(|t| t.get("tool_call_id"))
                .and_then(Value::as_str)
            {
                by_id.entry(id.to_string()).or_default().push_back(i);
            }
        }
        let continuation_content = if msg.get("content").is_none_or(Value::is_null) {
            Value::Null
        } else {
            Value::String(String::new())
        };
        let mut first = Some(msg);
        let mut calls = calls.into_iter().peekable();
        while calls.peek().is_some() {
            let chunk: Vec<Value> = calls.by_ref().take(max).collect();
            let ids: Vec<String> = chunk
                .iter()
                .filter_map(|c| c.get("id").and_then(Value::as_str).map(str::to_string))
                .collect();
            let mut m = first.take().unwrap_or_else(
                || json!({"role": "assistant", "content": continuation_content.clone()}),
            );
            m["tool_calls"] = Value::Array(chunk);
            out.push(m);
            for id in ids {
                let slot = by_id.get_mut(&id).and_then(VecDeque::pop_front);
                if let Some(t) = slot.and_then(|i| run[i].take()) {
                    out.push(t);
                }
            }
        }
        out.extend(run.into_iter().flatten());
    }
    *messages = out;
}

pub(crate) fn usage_from(u: &Value) -> Usage {
    let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let cached = u
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning = u
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Usage {
        input_tokens: g("prompt_tokens").saturating_sub(cached),
        output_tokens: g("completion_tokens"),
        reasoning_tokens: reasoning,
        cache_read_tokens: cached,
        cache_write_tokens: 0,
        ..Default::default()
    }
}

fn error_event(v: &Value) -> StreamEvent {
    let e = v.get("error").unwrap_or(v);
    let kind = e
        .get("type")
        .or_else(|| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("error");
    let message = e.get("message").and_then(Value::as_str).unwrap_or(kind);
    StreamEvent::Error {
        kind: classify_error_text(kind, message),
        message: format!("{kind}: {message}"),
    }
}

fn image_event(img: &Value) -> Option<StreamEvent> {
    let url = img
        .get("image_url")
        .and_then(|u| u.get("url"))
        .and_then(Value::as_str)?;
    match ImageSource::from_url(url) {
        ImageSource::Base64 { media_type, data } => {
            Some(StreamEvent::ImageOutput { media_type, data })
        }
        ImageSource::Url { .. } => None,
    }
}

/// A non-empty string at `v`.
fn non_empty(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// The plain reasoning of a chat `message` or `delta`: the first non-empty
/// string of `reasoning_content`, `reasoning`. Shared by the request parse
/// and the response decoder ([`reasoning_events`]); upstreams that send
/// both mirror one text, so `reasoning_content` wins.
fn plain_reasoning(m: &Value) -> Option<&str> {
    non_empty(m.get("reasoning_content")).or_else(|| non_empty(m.get("reasoning")))
}

/// The text of a chat `message`'s or `delta`'s `reasoning_details`: each
/// entry's non-empty `text`, else its non-empty `summary`, concatenated in
/// order (empty when there is none). Shared by the request parse
/// ([`request_reasoning`]) and the response decoder ([`reasoning_events`]).
fn details_text(m: &Value) -> String {
    let mut text = String::new();
    for e in m
        .get("reasoning_details")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(t) = non_empty(e.get("text")).or_else(|| non_empty(e.get("summary"))) {
            text.push_str(t);
        }
    }
    text
}

/// The reasoning text of a chat request `message`: the first source with
/// text, in this order: [`plain_reasoning`] (`reasoning_content`, then
/// `reasoning`); a non-empty string `reasoning_text` (GitHub Copilot);
/// the `reasoning_details` text ([`details_text`], OpenRouter); the
/// non-empty `thinking` strings of `thinking_blocks` entries of type
/// `thinking`, concatenated in order (LiteLLM). Clients that send several
/// mirror one text, so the first wins. Signatures and encrypted payloads
/// are never read: the scan pins them
/// ([`super::has_pinned_chat_reasoning`]).
fn request_reasoning(m: &Value) -> Option<String> {
    if let Some(r) = plain_reasoning(m).or_else(|| non_empty(m.get("reasoning_text"))) {
        return Some(r.to_string());
    }
    let details = details_text(m);
    if !details.is_empty() {
        return Some(details);
    }
    let blocks: String = m
        .get("thinking_blocks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("thinking"))
        .filter_map(|b| non_empty(b.get("thinking")))
        .collect();
    (!blocks.is_empty()).then_some(blocks)
}

/// Reasoning carried by a Chat Completions `delta` or `message`.
///
/// The plain `reasoning_content` / `reasoning` string wins; the structured
/// `reasoning_details` array (`reasoning.text`, `reasoning.summary`,
/// `reasoning.encrypted`) supplies text only when no plain string is present,
/// since upstreams that send both mirror the same text in each. An opaque
/// entry with no readable text but a non-empty payload (encrypted `data`, or
/// only a thinking `signature`) is still real output: it yields a
/// [`StreamEvent::Progress`] marker. Gemini thought signatures (`format`
/// `google-gemini*`) are the exception: Gemini can end an empty reply with a
/// signed empty part, which must stay an empty completion, as it does for
/// native Gemini. Readable text counts whatever the `format`. The text is
/// [`details_text`], which the request parse shares.
fn reasoning_events(m: &Value, out: &mut Vec<StreamEvent>) {
    if let Some(r) = plain_reasoning(m) {
        out.push(StreamEvent::ThinkingDelta {
            text: r.to_string(),
        });
        return;
    }
    let text = details_text(m);
    if !text.is_empty() {
        out.push(StreamEvent::ThinkingDelta { text });
        return;
    }
    // No entry has readable text, so each is looked at for a payload.
    let opaque = m
        .get("reasoning_details")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|e| {
            (non_empty(e.get("data")).is_some() || non_empty(e.get("signature")).is_some())
                && !is_gemini_format(e)
        });
    if opaque {
        out.push(StreamEvent::Progress);
    }
}

/// A `reasoning_details` entry produced by a Gemini model (`format`
/// `google-gemini-v1`, `google-gemini-v2`, ...).
fn is_gemini_format(e: &Value) -> bool {
    const PREFIX: &str = "google-gemini";
    e.get("format")
        .and_then(Value::as_str)
        .and_then(|f| f.get(..PREFIX.len()))
        .is_some_and(|p| p.eq_ignore_ascii_case(PREFIX))
}

/// A refusal carried by a Chat Completions `delta` or `message`.
fn refusal_event(m: &Value, out: &mut Vec<StreamEvent>) {
    if let Some(r) = m
        .get("refusal")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.push(StreamEvent::RefusalDelta {
            text: r.to_string(),
        });
    }
}

/// Finds the end of one JSON value as its text arrives in pieces.
///
/// Only the end matters, not whether the value is valid: once the outer
/// bracket or quote has closed, no further text can belong to it. A bare
/// number never ends here (another digit may follow), nor does empty text.
#[derive(Default)]
struct ValueEnd {
    depth: usize,
    in_string: bool,
    escaped: bool,
    /// Letters outside any bracket or string: `true`, `false`, `null`.
    word: String,
    ended: bool,
}

impl ValueEnd {
    /// The value has begun and more of it must come: a bracket or quote is
    /// open, or a word is unfinished. Not so for a bare number.
    fn is_open(&self) -> bool {
        !self.ended
            && (self.in_string
                || self.depth > 0
                || !self.word.is_empty()
                    && ["true", "false", "null"]
                        .iter()
                        .any(|w| w.starts_with(&self.word)))
    }

    fn push(&mut self, text: &str) {
        for c in text.chars() {
            if self.ended {
                return;
            }
            if self.in_string {
                match c {
                    _ if self.escaped => self.escaped = false,
                    '\\' => self.escaped = true,
                    '"' => {
                        self.in_string = false;
                        self.ended = self.depth == 0;
                    }
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => self.in_string = true,
                '{' | '[' => self.depth += 1,
                '}' | ']' => {
                    self.depth = self.depth.saturating_sub(1);
                    self.ended = self.depth == 0;
                }
                _ if self.depth == 0 && c.is_ascii_alphabetic() && self.word.len() < 5 => {
                    self.word.push(c);
                    self.ended = matches!(self.word.as_str(), "true" | "false" | "null");
                }
                _ => {}
            }
        }
    }
}

/// One tool call of the reply.
struct Call {
    id: String,
    name: String,
    /// Arguments read while the call is held.
    arguments: String,
    end: ValueEnd,
}

/// Something held back behind an unfinished tool call.
enum Held {
    /// A call, by its place in [`ChatDecoder::calls`].
    Call(usize),
    /// Anything else that came after a held call.
    Content(StreamEvent),
}

/// Payload bytes of a held content event.
fn content_len(ev: &StreamEvent) -> usize {
    match ev {
        StreamEvent::TextDelta { text }
        | StreamEvent::ThinkingDelta { text }
        | StreamEvent::RefusalDelta { text } => text.len(),
        StreamEvent::ToolCallDelta { arguments, .. } => arguments.len(),
        StreamEvent::ImageOutput { data, .. } => data.len(),
        _ => 0,
    }
}

/// Decodes a Chat Completions stream.
///
/// The wire tags each tool call delta with its call's `index`, so an
/// upstream may send the calls of one turn interleaved. The writers know one
/// open call at a time, so the calls are handed out one after another: a
/// call that starts before the arguments of the one before it are a whole
/// JSON value is held, with everything after it, until they are, until
/// another call takes over that `index`, or until the reply ends. Content
/// that comes inside a call's arguments is held the same way: a writer would
/// close the call for it.
#[derive(Default)]
pub struct ChatDecoder {
    started: bool,
    /// A `finish_reason` (or `[DONE]`) has ended the reply.
    stopped: bool,
    /// Every call, in the order they started.
    calls: Vec<Call>,
    /// The latest call of each `index`, by its place in `calls`.
    by_index: HashMap<u64, usize>,
    /// The last call handed out, by its place in `calls`: the calls after it
    /// are held.
    live: Option<usize>,
    held: VecDeque<Held>,
    held_bytes: usize,
    /// Hold nothing: every event is handed out as it is read.
    unordered: bool,
}

impl ChatDecoder {
    /// A call starts at `index`.
    fn call_start(&mut self, index: u64, id: &str, name: &str, out: &mut Vec<StreamEvent>) {
        let pos = self.calls.len();
        if let Some(before) = self.by_index.insert(index, pos) {
            // Later deltas of this index are the new call's.
            self.calls[before].end.ended = true;
        }
        self.held_bytes += id.len() + name.len();
        self.calls.push(Call {
            id: id.to_string(),
            name: name.to_string(),
            arguments: String::new(),
            end: ValueEnd::default(),
        });
        self.held.push_back(Held::Call(pos));
        self.release(self.unordered, out);
    }

    /// More arguments for the call at `index`.
    fn call_delta(&mut self, index: u64, arguments: &str, out: &mut Vec<StreamEvent>) {
        let Some(&pos) = self.by_index.get(&index) else {
            // No call has started at this index.
            let ev = StreamEvent::ToolCallDelta {
                id: String::new(),
                arguments: arguments.to_string(),
            };
            return self.content(ev, out);
        };
        let call = &mut self.calls[pos];
        call.end.push(arguments);
        if self.unordered || self.live == Some(pos) {
            out.push(StreamEvent::ToolCallDelta {
                id: call.id.clone(),
                arguments: arguments.to_string(),
            });
        } else if self.live.is_none_or(|live| pos > live) {
            call.arguments.push_str(arguments);
            self.held_bytes += arguments.len();
        }
        // Else a later call is open, and a writer would add this to that
        // one: trailing space of a whole value, or more of a call that the
        // end of the reply cut off.
        self.release(false, out);
    }

    /// Output that is not a call's: held too while a call is, to stay behind
    /// it, and while it would cut the arguments of the call handed out last.
    fn content(&mut self, ev: StreamEvent, out: &mut Vec<StreamEvent>) {
        let inside = self.live.is_some_and(|live| self.calls[live].end.is_open());
        let hold = !self.unordered && (inside || !self.held.is_empty());
        if !hold || matches!(ev, StreamEvent::Progress) {
            out.push(ev);
        } else {
            self.held_bytes += content_len(&ev);
            self.held.push_back(Held::Content(ev));
        }
    }

    /// Hand out what is held, in order, up to the next call that has to wait
    /// for the one before it (or everything, with `all`).
    fn release(&mut self, all: bool, out: &mut Vec<StreamEvent>) {
        while all || self.live.is_none_or(|live| self.calls[live].end.ended) {
            match self.held.pop_front() {
                Some(Held::Call(pos)) => {
                    let call = &mut self.calls[pos];
                    let arguments = std::mem::take(&mut call.arguments);
                    self.held_bytes -= call.id.len() + call.name.len() + arguments.len();
                    out.push(StreamEvent::ToolCallStart {
                        id: call.id.clone(),
                        name: call.name.clone(),
                    });
                    if !arguments.is_empty() {
                        out.push(StreamEvent::ToolCallDelta {
                            id: call.id.clone(),
                            arguments,
                        });
                    }
                    self.live = Some(pos);
                }
                Some(Held::Content(ev)) => {
                    self.held_bytes -= content_len(&ev);
                    out.push(ev);
                }
                None => return,
            }
        }
    }
}

impl Decoder for ChatDecoder {
    fn frame(&mut self, f: &SseFrame) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        if f.data.trim() == "[DONE]" {
            self.release(true, &mut out);
            // Some OpenAI-compatible upstreams never send a `finish_reason`:
            // `[DONE]` still ends the reply (never a second stop).
            if self.started && !self.stopped {
                self.stopped = true;
                let reason = if self.calls.is_empty() {
                    "end_turn"
                } else {
                    "tool_use"
                };
                out.push(StreamEvent::Stop {
                    reason: reason.into(),
                });
            }
            return out;
        }
        let Ok(v) = serde_json::from_str::<Value>(&f.data) else {
            return out;
        };
        if v.get("error").is_some() {
            self.release(true, &mut out);
            out.push(error_event(&v));
            return out;
        }
        if !self.started {
            self.started = true;
            out.push(StreamEvent::MessageStart {
                id: v.get("id").and_then(Value::as_str).map(str::to_string),
                model: v.get("model").and_then(Value::as_str).map(str::to_string),
            });
        }
        // Whether the frame carried output, handed out or not.
        let mut output = false;
        for choice in v
            .get("choices")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let d = choice.get("delta").unwrap_or(&Value::Null);
            let mut content = Vec::new();
            reasoning_events(d, &mut content);
            if let Some(t) = d
                .get("content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                content.push(StreamEvent::TextDelta {
                    text: t.to_string(),
                });
            }
            refusal_event(d, &mut content);
            output |= !content.is_empty();
            for ev in content {
                self.content(ev, &mut out);
            }
            for tc in d
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0);
                let f = tc.get("function").unwrap_or(&Value::Null);
                if let Some(id) = tc.get("id").and_then(Value::as_str) {
                    let name = f.get("name").and_then(Value::as_str).unwrap_or_default();
                    self.call_start(idx, id, name, &mut out);
                    output = true;
                }
                if let Some(a) = f
                    .get("arguments")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.call_delta(idx, a, &mut out);
                    output = true;
                }
            }
            for ev in d
                .get("images")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(image_event)
            {
                self.content(ev, &mut out);
                output = true;
            }
            if let Some(r) = choice.get("finish_reason").and_then(Value::as_str) {
                self.stopped = true;
                // Some upstreams send an empty reason with every chunk.
                if !r.is_empty() {
                    self.release(true, &mut out);
                }
                out.push(StreamEvent::Stop {
                    reason: norm_stop(r),
                });
            }
        }
        // Held output is still the upstream at work. Not `Progress`: that
        // counts as output, and these bytes count once they are handed out.
        if output && !out.iter().any(StreamEvent::is_progress) {
            out.push(StreamEvent::Keepalive);
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            out.push(StreamEvent::Usage {
                usage: usage_from(u),
            });
        }
        out
    }

    fn finish(&mut self) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        self.release(true, &mut out);
        out
    }

    fn held_bytes(&self) -> usize {
        self.held_bytes
    }

    fn stop_holding(&mut self) -> Vec<StreamEvent> {
        self.unordered = true;
        self.finish()
    }
}

pub fn decode_json(v: &Value) -> Vec<StreamEvent> {
    if v.get("error").is_some() {
        return vec![error_event(v)];
    }
    let mut out = vec![StreamEvent::MessageStart {
        id: v.get("id").and_then(Value::as_str).map(str::to_string),
        model: v.get("model").and_then(Value::as_str).map(str::to_string),
    }];
    let mut stop = None;
    for choice in v
        .get("choices")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let m = choice.get("message").unwrap_or(&Value::Null);
        reasoning_events(m, &mut out);
        if let Some(t) = m
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            out.push(StreamEvent::TextDelta {
                text: t.to_string(),
            });
        }
        refusal_event(m, &mut out);
        for tc in m
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let f = tc.get("function").unwrap_or(&Value::Null);
            let id = tc
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            out.push(StreamEvent::ToolCallStart {
                id: id.clone(),
                name: f
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            });
            out.push(StreamEvent::ToolCallDelta {
                id,
                arguments: f
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            });
        }
        for img in m
            .get("images")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            out.extend(image_event(img));
        }
        stop = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(norm_stop);
    }
    if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
        out.push(StreamEvent::Usage {
            usage: usage_from(u),
        });
    }
    if let Some(r) = stop {
        out.push(StreamEvent::Stop { reason: r });
    }
    out
}

fn finish_reason(stop: Option<&str>, saw_tool: bool) -> &'static str {
    match stop {
        Some("max_tokens") => "length",
        Some("tool_use") => "tool_calls",
        Some("refusal") => "content_filter",
        // Output that cannot be used as is: Claude's `schema_enforcement_failed`
        // (never matched the schema: discard it, run none of its tool calls)
        // and `model_context_window_exceeded` (cut off). `length` is the
        // closest Chat Completions value that says so (SDK parse helpers
        // refuse it), even after a tool call.
        Some(r) if super::output_unusable(r) => "length",
        _ if saw_tool => "tool_calls",
        _ => "stop",
    }
}

fn usage_json(u: &Usage) -> Value {
    let prompt = u
        .input_tokens
        .saturating_add(u.cache_read_tokens)
        .saturating_add(u.cache_write_tokens);
    json!({
        "prompt_tokens": prompt,
        "completion_tokens": u.output_tokens,
        "total_tokens": prompt.saturating_add(u.output_tokens),
        "prompt_tokens_details": {"cached_tokens": u.cache_read_tokens},
        "completion_tokens_details": {"reasoning_tokens": u.reasoning_tokens}
    })
}

pub struct ChatWriter {
    id: String,
    model: String,
    created: i64,
    started: bool,
    tool_index: HashMap<String, usize>,
    usage: Usage,
    stop: Option<String>,
    keepalive: super::Keepalive,
}

impl ChatWriter {
    pub fn new(model: &str) -> Self {
        Self {
            id: new_id("chatcmpl"),
            model: model.to_string(),
            created: now_unix(),
            started: false,
            tool_index: HashMap::new(),
            usage: Usage::default(),
            stop: None,
            keepalive: super::Keepalive::default(),
        }
    }

    /// Keepalive comments at most every `every` (tests shorten it).
    #[cfg(test)]
    pub(crate) fn with_keepalive_every(mut self, every: std::time::Duration) -> Self {
        self.keepalive = super::Keepalive::every(every);
        self
    }

    fn chunk(&self, delta: Value, finish: Option<&str>) -> Bytes {
        let data = json!({
            "id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
        });
        frame(None, &data.to_string())
    }

    fn ensure_started(&mut self, out: &mut Vec<Bytes>) {
        if !self.started {
            self.started = true;
            out.push(self.chunk(json!({"role": "assistant", "content": ""}), None));
        }
    }
}

impl Writer for ChatWriter {
    fn write(&mut self, ev: &StreamEvent) -> Vec<Bytes> {
        let mut out = Vec::new();
        match ev {
            StreamEvent::MessageStart { .. } => self.ensure_started(&mut out),
            StreamEvent::TextDelta { text } => {
                self.ensure_started(&mut out);
                out.push(self.chunk(json!({"content": text}), None));
            }
            StreamEvent::ThinkingDelta { text } => {
                self.ensure_started(&mut out);
                out.push(self.chunk(json!({"reasoning_content": text}), None));
            }
            StreamEvent::RefusalDelta { text } => {
                self.ensure_started(&mut out);
                out.push(self.chunk(json!({"refusal": text}), None));
            }
            // Upstream still working (a silent think): keep the stream alive.
            StreamEvent::Progress | StreamEvent::Keepalive => self.keepalive.on_progress(&mut out),
            // Opaque Responses items have no Chat Completions form.
            StreamEvent::RawItem { .. } => {}
            StreamEvent::SignatureDelta { .. }
            | StreamEvent::Usage { .. }
            | StreamEvent::Stop { .. } => {
                if let StreamEvent::Usage { usage } = ev {
                    self.usage.merge(usage);
                }
                if let StreamEvent::Stop { reason } = ev {
                    self.stop = Some(reason.clone());
                }
            }
            StreamEvent::ToolCallStart { id, name } => {
                self.ensure_started(&mut out);
                let idx = self.tool_index.len();
                self.tool_index.insert(id.clone(), idx);
                out.push(self.chunk(
                    json!({"tool_calls": [{"index": idx, "id": id, "type": "function",
                        "function": {"name": name, "arguments": ""}}]}),
                    None,
                ));
            }
            StreamEvent::ToolCallDelta { id, arguments } => {
                let idx = self.tool_index.get(id).copied().unwrap_or(0);
                out.push(self.chunk(
                    json!({"tool_calls": [{"index": idx, "function": {"arguments": arguments}}]}),
                    None,
                ));
            }
            StreamEvent::ImageOutput { media_type, data } => {
                self.ensure_started(&mut out);
                out.push(self.chunk(
                    json!({"images": [{"type": "image_url",
                        "image_url": {"url": format!("data:{media_type};base64,{data}")}}]}),
                    None,
                ));
            }
            StreamEvent::Error { kind, message } => {
                let ty = super::in_band_error_type(*kind, "upstream_error");
                out.push(frame(
                    None,
                    &json!({"error": {"message": message, "type": ty}}).to_string(),
                ));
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
        let fr = finish_reason(self.stop.as_deref(), !self.tool_index.is_empty());
        out.push(self.chunk(json!({}), Some(fr)));
        let data = json!({
            "id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model,
            "choices": [], "usage": usage_json(&self.usage)
        });
        out.push(frame(None, &data.to_string()));
        out.push(frame(None, "[DONE]"));
        out
    }
}

pub fn assemble(a: &Assembled, model: &str) -> Value {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    let mut images = Vec::new();
    let mut refusal = String::new();
    for p in &a.parts {
        match p {
            OutPart::Text(t) => text.push_str(t),
            OutPart::Thinking { text: t, .. } => reasoning.push_str(t),
            OutPart::ToolCall { id, name, arguments } => calls.push(json!({
                "id": id, "type": "function", "function": {"name": name, "arguments": arguments}
            })),
            OutPart::Image { media_type, data } => images.push(json!({
                "type": "image_url", "image_url": {"url": format!("data:{media_type};base64,{data}")}
            })),
            OutPart::Refusal(r) => refusal.push_str(r),
            // Opaque Responses items have no Chat Completions form.
            OutPart::Raw(_) => {}
        }
    }
    let content = if text.is_empty() && (!calls.is_empty() || !refusal.is_empty()) {
        Value::Null
    } else {
        json!(text)
    };
    let mut message = json!({"role": "assistant", "content": content});
    if !refusal.is_empty() {
        message["refusal"] = json!(refusal);
    }
    if !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    if !calls.is_empty() {
        message["tool_calls"] = Value::Array(calls);
    }
    if !images.is_empty() {
        message["images"] = Value::Array(images);
    }
    json!({
        "id": a.id.clone().unwrap_or_else(|| new_id("chatcmpl")),
        "object": "chat.completion",
        "created": now_unix(),
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason(a.stop.as_deref(), a.has_tool_calls())
        }],
        "usage": usage_json(&a.usage)
    })
}

#[cfg(test)]
mod done_tests {
    use super::*;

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
        assert_eq!(v["prompt_tokens"], u64::MAX);
        assert_eq!(v["completion_tokens"], near);
        assert_eq!(v["total_tokens"], u64::MAX);
        // Only the total does.
        let v = usage_json(&Usage {
            input_tokens: near,
            output_tokens: near,
            ..Default::default()
        });
        assert_eq!(v["prompt_tokens"], near);
        assert_eq!(v["total_tokens"], u64::MAX);
    }

    fn data(d: &str) -> SseFrame {
        SseFrame {
            event: None,
            data: d.to_string(),
        }
    }

    fn stops(evs: &[StreamEvent]) -> Vec<String> {
        evs.iter()
            .filter_map(|e| match e {
                StreamEvent::Stop { reason } => Some(reason.clone()),
                _ => None,
            })
            .collect()
    }

    const DELTA: &str =
        r#"{"id":"c","model":"m","choices":[{"index":0,"delta":{"content":"hi"}}]}"#;

    #[test]
    fn done_without_finish_reason_ends_the_reply() {
        let mut d = ChatDecoder::default();
        assert!(stops(&d.frame(&data(DELTA))).is_empty());
        assert_eq!(stops(&d.frame(&data("[DONE]"))), vec!["end_turn"]);
        // A repeated `[DONE]` never stops twice.
        assert!(d.frame(&data("[DONE]")).is_empty());
    }

    #[test]
    fn done_after_finish_reason_adds_no_second_stop() {
        let mut d = ChatDecoder::default();
        d.frame(&data(DELTA));
        let fin = r#"{"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
        assert_eq!(stops(&d.frame(&data(fin))).len(), 1);
        assert!(d.frame(&data("[DONE]")).is_empty());
    }

    #[test]
    fn done_after_tool_calls_stops_for_tool_use_and_never_before_start() {
        let mut d = ChatDecoder::default();
        // `[DONE]` alone (no reply at all) is not a completion.
        assert!(d.frame(&data("[DONE]")).is_empty());
        let call = r#"{"id":"c","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"f","arguments":"{}"}}]}}]}"#;
        d.frame(&data(call));
        assert_eq!(stops(&d.frame(&data("[DONE]"))), vec!["tool_use"]);
    }
}

#[cfg(test)]
mod held_call_tests {
    use super::*;

    /// Whether `pieces`, in order, end a value, and at which piece.
    fn ends_at(pieces: &[&str]) -> Option<usize> {
        let mut end = ValueEnd::default();
        pieces.iter().position(|p| {
            end.push(p);
            end.ended
        })
    }

    #[test]
    fn a_value_ends_with_its_outer_bracket_quote_or_word() {
        assert_eq!(ends_at(&["{", "\"a\": [1, {}]", "}"]), Some(2));
        assert_eq!(ends_at(&[" [", "]"]), Some(1));
        // Brackets and escaped quotes inside a string end nothing, wherever
        // the pieces split.
        assert_eq!(ends_at(&["{\"a\":\"}\\", "\"}", "\"", "}"]), Some(3));
        assert_eq!(ends_at(&["\"a\\\\", "\""]), Some(1));
        assert_eq!(ends_at(&["nu", "ll"]), Some(1));
        assert_eq!(ends_at(&["true"]), Some(0));
        // Nothing yet, or a number that may go on.
        assert_eq!(ends_at(&["", " \n"]), None);
        assert_eq!(ends_at(&["1", "2"]), None);
        assert_eq!(ends_at(&["{\"a\": {}"]), None);
    }

    #[test]
    fn the_end_of_the_stream_releases_what_is_held() {
        let frame = |tc: Value| SseFrame {
            event: None,
            data: json!({"choices": [{"index": 0, "delta": {"tool_calls": [tc]}}]}).to_string(),
        };
        let mut d = ChatDecoder::default();
        d.frame(&frame(json!({"index": 0, "id": "a",
            "function": {"name": "f", "arguments": "{"}})));
        assert_eq!(d.held_bytes(), 0);
        d.frame(&frame(json!({"index": 1, "id": "b",
            "function": {"name": "g", "arguments": "{}"}})));
        // The id, the name and the arguments.
        assert_eq!(d.held_bytes(), 4);
        assert_eq!(
            d.finish(),
            [
                StreamEvent::ToolCallStart {
                    id: "b".into(),
                    name: "g".into()
                },
                StreamEvent::ToolCallDelta {
                    id: "b".into(),
                    arguments: "{}".into()
                }
            ]
        );
        assert_eq!(d.held_bytes(), 0);
        assert!(d.finish().is_empty());
    }
}

#[cfg(test)]
mod reasoning_and_refusal_tests {
    use super::*;
    use serde_json::json;

    /// Content events of one streamed delta (no `MessageStart`).
    fn delta(d: Value) -> Vec<StreamEvent> {
        let mut dec = ChatDecoder::default();
        let chunk = json!({"id": "c", "model": "m", "choices": [{"index": 0, "delta": d}]});
        dec.frame(&SseFrame {
            event: None,
            data: chunk.to_string(),
        })
        .into_iter()
        .filter(|e| !matches!(e, StreamEvent::MessageStart { .. }))
        .collect()
    }

    /// Content events of one non-streaming message.
    fn message(m: Value) -> Vec<StreamEvent> {
        decode_json(&json!({"id": "c", "model": "m", "choices": [{"index": 0, "message": m, "finish_reason": "stop"}]}))
            .into_iter()
            .filter(|e| !matches!(e, StreamEvent::MessageStart { .. } | StreamEvent::Stop { .. }))
            .collect()
    }

    fn thinking(t: &str) -> StreamEvent {
        StreamEvent::ThinkingDelta { text: t.into() }
    }

    fn refusal(t: &str) -> StreamEvent {
        StreamEvent::RefusalDelta { text: t.into() }
    }

    #[test]
    fn refusals_decode_in_stream_and_json() {
        assert_eq!(
            delta(json!({"refusal": "I can't help."})),
            [refusal("I can't help.")]
        );
        assert_eq!(
            message(json!({"content": null, "refusal": "No."})),
            [refusal("No.")]
        );
        assert!(delta(json!({"refusal": ""})).is_empty());
        assert!(delta(json!({"refusal": null})).is_empty());
        assert!(message(json!({"content": "", "refusal": null})).is_empty());
        assert!(
            delta(json!({"refusal": "No."}))
                .iter()
                .any(StreamEvent::is_progress)
        );
    }

    #[test]
    fn refusals_round_trip_through_the_chat_writer() {
        let mut w = ChatWriter::new("m");
        let bytes: Vec<u8> = w
            .write(&refusal("No."))
            .into_iter()
            .chain(w.finish())
            .flat_map(|b| b.to_vec())
            .collect();
        let mut dec = ChatDecoder::default();
        let evs: Vec<StreamEvent> = crate::sse::SseParser::new()
            .push(&bytes)
            .iter()
            .flat_map(|f| dec.frame(f))
            .collect();
        assert!(evs.contains(&refusal("No.")), "{evs:?}");
    }

    #[test]
    fn reasoning_details_text_and_summary_are_thinking() {
        let d = json!({"reasoning_details": [
            {"type": "reasoning.text", "text": "step one. ", "index": 0},
            {"type": "reasoning.summary", "summary": "short", "index": 1}
        ]});
        assert_eq!(delta(d.clone()), [thinking("step one. short")]);
        assert_eq!(message(d), [thinking("step one. short")]);
    }

    #[test]
    fn opaque_reasoning_details_with_a_payload_are_progress() {
        for d in [
            json!({"reasoning_details": [{"type": "reasoning.encrypted", "data": "gAAAA"}]}),
            json!({"reasoning_details": [{"type": "x", "data": "opaque"}]}),
            // A signature-only entry (Claude thinking with its text omitted).
            json!({"reasoning_details": [{"type": "reasoning.text", "signature": "EqQBCkgIBRAB"}]}),
            json!({"reasoning_details": [{"type": "reasoning.text", "text": "", "signature": "EqQ"}]}),
        ] {
            assert_eq!(delta(d.clone()), [StreamEvent::Progress], "{d}");
            assert_eq!(message(d.clone()), [StreamEvent::Progress], "{d}");
        }
        // Empty entries are nothing.
        for d in [
            json!({"reasoning_details": []}),
            json!({"reasoning_details": [{"type": "reasoning.text", "text": ""}]}),
            json!({"reasoning_details": [{"type": "x", "data": ""}]}),
            json!({"reasoning_details": [{"type": "reasoning.encrypted"}]}),
            json!({"reasoning_details": [{"type": "reasoning.encrypted", "data": ""}]}),
            json!({"reasoning_details": [{"type": "reasoning.text", "signature": ""}]}),
        ] {
            assert!(delta(d.clone()).is_empty(), "{d}");
            assert!(message(d.clone()).is_empty(), "{d}");
        }
    }

    #[test]
    fn gemini_thought_signatures_in_reasoning_details_are_not_progress() {
        for d in [
            json!({"reasoning_details": [{"type": "reasoning.encrypted", "data": "EtcMsig",
                "format": "google-gemini-v1", "index": 0}]}),
            json!({"reasoning_details": [{"type": "reasoning.encrypted", "data": "EtcMsig",
                "format": "google-gemini-v2", "index": 0}]}),
            json!({"reasoning_details": [{"type": "reasoning.encrypted", "data": "EtcMsig",
                "format": "Google-Gemini-V1"}]}),
            json!({"reasoning_details": [{"type": "reasoning.text", "signature": "EtcMsig",
                "format": "google-gemini-v1"}]}),
        ] {
            assert!(delta(d.clone()).is_empty(), "{d}");
            assert!(message(d.clone()).is_empty(), "{d}");
        }
        // Readable Gemini reasoning is still thinking.
        for e in [
            json!({"type": "reasoning.text", "text": "plan", "format": "google-gemini-v1"}),
            json!({"type": "reasoning.summary", "summary": "plan", "format": "google-gemini-v1"}),
        ] {
            let d = json!({"reasoning_details": [e]});
            assert_eq!(delta(d.clone()), [thinking("plan")], "{d}");
            assert_eq!(message(d.clone()), [thinking("plan")], "{d}");
        }
        // A signed Gemini answer is just its content.
        let d = json!({"content": "hi", "reasoning_details": [{"type": "reasoning.encrypted",
            "data": "EtcMsig", "format": "google-gemini-v1"}]});
        let hi = [StreamEvent::TextDelta { text: "hi".into() }];
        assert_eq!(delta(d.clone()), hi);
        assert_eq!(message(d), hi);
        // Other formats keep their opaque payload as progress.
        for d in [
            json!({"reasoning_details": [{"type": "reasoning.encrypted", "data": "x",
                "format": "anthropic-claude-v1"}]}),
            json!({"reasoning_details": [{"type": "reasoning.text", "signature": "EqQ",
                "format": "anthropic-claude-v1"}]}),
            json!({"reasoning_details": [{"type": "reasoning.encrypted", "data": "x",
                "format": "openai-responses-v1"}]}),
            json!({"reasoning_details": [{"type": "reasoning.encrypted", "data": "x",
                "format": "gemini"}]}),
            json!({"reasoning_details": [{"type": "reasoning.encrypted", "data": "x"}]}),
        ] {
            assert_eq!(delta(d.clone()), [StreamEvent::Progress], "{d}");
            assert_eq!(message(d.clone()), [StreamEvent::Progress], "{d}");
        }
    }

    #[test]
    fn reasoning_details_never_double_the_plain_reasoning() {
        for key in ["reasoning", "reasoning_content"] {
            let d = json!({
                key: "think",
                "reasoning_details": [{"type": "reasoning.text", "text": "think"}]
            });
            assert_eq!(delta(d.clone()), [thinking("think")], "{key}");
            assert_eq!(message(d), [thinking("think")], "{key}");
        }
        // Plain text plus an encrypted entry: just the text.
        let d = json!({
            "reasoning": "think",
            "reasoning_details": [{"type": "reasoning.encrypted", "data": "gAAAA"}]
        });
        assert_eq!(delta(d), [thinking("think")]);
    }

    #[test]
    fn reasoning_then_content_then_refusal_keep_their_order() {
        assert_eq!(
            delta(json!({
                "reasoning_details": [{"type": "reasoning.text", "text": "t"}],
                "content": "c",
                "refusal": "r"
            })),
            [
                thinking("t"),
                StreamEvent::TextDelta { text: "c".into() },
                refusal("r")
            ]
        );
    }
}

#[cfg(test)]
mod split_tests {
    use super::*;

    fn call(id: &str) -> Value {
        json!({"id": id, "type": "function", "function": {"name": "f", "arguments": "{}"}})
    }

    fn result(id: &str) -> Value {
        json!({"role": "tool", "tool_call_id": id, "content": format!("r-{id}")})
    }

    fn ids(n: usize, prefix: &str) -> Vec<String> {
        (0..n).map(|i| format!("{prefix}{i}")).collect()
    }

    fn assistant(content: Value, ids: &[String]) -> Value {
        json!({"role": "assistant", "content": content,
            "tool_calls": ids.iter().map(|i| call(i)).collect::<Vec<_>>()})
    }

    fn body(messages: Vec<Value>) -> Value {
        json!({"model": "m", "messages": messages})
    }

    fn call_ids(m: &Value) -> Vec<String> {
        m["tool_calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap().to_string())
            .collect()
    }

    /// Every assistant message within the cap, and each run of tool results
    /// answering exactly the calls of the assistant message before it.
    fn assert_valid(messages: &[Value], max: usize) {
        let mut pending: Vec<String> = Vec::new();
        for m in messages {
            if m["role"] == "tool" {
                let id = m["tool_call_id"].as_str().unwrap().to_string();
                let pos = pending.iter().position(|p| *p == id);
                assert!(pos.is_some(), "tool result {id} answers no pending call");
                pending.remove(pos.unwrap());
                continue;
            }
            assert!(
                pending.is_empty(),
                "unanswered calls {pending:?} before {m}"
            );
            if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
                assert!(calls.len() <= max, "{} calls > {max}", calls.len());
                pending = call_ids(m);
            }
        }
    }

    #[test]
    fn within_cap_or_disabled_is_untouched() {
        let ids5 = ids(5, "c");
        let mut msgs = vec![json!({"role": "user", "content": "go"})];
        msgs.push(assistant(json!("hi"), &ids5));
        msgs.extend(ids5.iter().map(|i| result(i)));
        let original = body(msgs);

        let mut b = original.clone();
        split_oversized_tool_calls(&mut b, 5);
        assert_eq!(b, original);

        let mut b = original.clone();
        split_oversized_tool_calls(&mut b, 0);
        assert_eq!(b, original);

        // No messages array at all.
        let mut b = json!({"model": "m"});
        split_oversized_tool_calls(&mut b, 1);
        assert_eq!(b, json!({"model": "m"}));
    }

    #[test]
    fn sixty_nine_calls_split_32_32_5_with_their_results() {
        let all = ids(69, "call_");
        let mut msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "go"}),
        ];
        let mut a = assistant(json!("thinking out loud"), &all);
        a["reasoning_content"] = json!("why");
        a["vendor_extra"] = json!({"k": 1});
        msgs.push(a);
        msgs.extend(all.iter().map(|i| result(i)));
        msgs.push(json!({"role": "user", "content": "next"}));
        let mut b = body(msgs);
        split_oversized_tool_calls(&mut b, 32);
        let out = b["messages"].as_array().unwrap();
        assert_valid(out, 32);
        // system, user, 3 x (assistant + results), user
        assert_eq!(out.len(), 2 + 3 + 69 + 1);
        assert_eq!(out[0]["role"], "system");
        assert_eq!(out[1]["role"], "user");

        let mut i = 2;
        for (n, (lo, hi)) in [(0, 32), (32, 64), (64, 69)].into_iter().enumerate() {
            let a = &out[i];
            assert_eq!(a["role"], "assistant");
            assert_eq!(call_ids(a), all[lo..hi].to_vec());
            if n == 0 {
                assert_eq!(a["content"], "thinking out loud");
                assert_eq!(a["reasoning_content"], "why");
                assert_eq!(a["vendor_extra"], json!({"k": 1}));
            } else {
                assert_eq!(a["content"], "");
                assert!(a.get("reasoning_content").is_none());
                assert!(a.get("vendor_extra").is_none());
            }
            for (k, id) in all[lo..hi].iter().enumerate() {
                assert_eq!(out[i + 1 + k], result(id));
            }
            i += 1 + (hi - lo);
        }
        assert_eq!(out[i], json!({"role": "user", "content": "next"}));
    }

    #[test]
    fn null_content_stays_null_on_continuations() {
        let all = ids(3, "c");
        let mut msgs = vec![assistant(Value::Null, &all)];
        msgs.extend(all.iter().map(|i| result(i)));
        let mut b = body(msgs);
        split_oversized_tool_calls(&mut b, 2);
        let out = b["messages"].as_array().unwrap();
        assert_valid(out, 2);
        assert!(out[0]["content"].is_null());
        assert_eq!(out[3]["role"], "assistant");
        assert!(out[3]["content"].is_null());
    }

    #[test]
    fn out_of_order_results_are_paired_to_their_chunk() {
        let all = ids(6, "c");
        let mut msgs = vec![assistant(json!(""), &all)];
        // Results arrive in reverse.
        msgs.extend(all.iter().rev().map(|i| result(i)));
        let mut b = body(msgs);
        split_oversized_tool_calls(&mut b, 4);
        let out = b["messages"].as_array().unwrap();
        assert_valid(out, 4);
        let roles: Vec<String> = out
            .iter()
            .map(|m| {
                m.get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("A")
                    .to_string()
            })
            .collect();
        assert_eq!(roles, ["A", "c0", "c1", "c2", "c3", "A", "c4", "c5"]);
    }

    #[test]
    fn missing_and_unmatched_results_are_kept_without_panic() {
        let all = ids(5, "c");
        let mut msgs = vec![assistant(json!("x"), &all)];
        // c1 and c3 never answered; one stray id, one id-less result.
        msgs.push(result("c4"));
        msgs.push(result("stray"));
        msgs.push(json!({"role": "tool", "content": "no id"}));
        msgs.push(result("c0"));
        msgs.push(result("c2"));
        msgs.push(json!({"role": "user", "content": "after"}));
        let mut b = body(msgs);
        split_oversized_tool_calls(&mut b, 2);
        let out = b["messages"].as_array().unwrap();
        let tags: Vec<String> = out
            .iter()
            .map(|m| match m["role"].as_str().unwrap() {
                "tool" => m
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_string(),
                r => format!("{r}:{}", call_ids_or_empty(m).join(",")),
            })
            .collect();
        assert_eq!(
            tags,
            [
                "assistant:c0,c1",
                "c0",
                "assistant:c2,c3",
                "c2",
                "assistant:c4",
                "c4",
                "stray",
                "?",
                "user:"
            ]
        );
        // Nothing dropped: 5 tool messages in, 5 out.
        assert_eq!(out.iter().filter(|m| m["role"] == "tool").count(), 5);
    }

    fn call_ids_or_empty(m: &Value) -> Vec<String> {
        if m.get("tool_calls").is_some() {
            call_ids(m)
        } else {
            Vec::new()
        }
    }

    #[test]
    fn duplicate_ids_are_drained_first_in_first_out() {
        let calls = vec!["a".to_string(), "dup".into(), "b".into(), "dup".into()];
        let mut msgs = vec![assistant(json!("x"), &calls)];
        msgs.push(json!({"role": "tool", "tool_call_id": "dup", "content": "first"}));
        msgs.push(result("b"));
        msgs.push(json!({"role": "tool", "tool_call_id": "dup", "content": "second"}));
        msgs.push(result("a"));
        msgs.push(json!({"role": "tool", "tool_call_id": "dup", "content": "third"}));
        let mut b = body(msgs);
        split_oversized_tool_calls(&mut b, 2);
        let out = b["messages"].as_array().unwrap();
        let contents: Vec<&str> = out
            .iter()
            .map(|m| {
                if m["role"] == "tool" {
                    m["content"].as_str().unwrap()
                } else {
                    "A"
                }
            })
            .collect();
        assert_eq!(
            contents,
            ["A", "r-a", "first", "A", "r-b", "second", "third"]
        );
    }

    #[test]
    fn several_oversized_turns_are_split_independently() {
        let first = ids(5, "x");
        let second = ids(7, "y");
        let mut msgs = vec![json!({"role": "user", "content": "go"})];
        msgs.push(assistant(json!("one"), &first));
        msgs.extend(first.iter().map(|i| result(i)));
        msgs.push(assistant(json!("two"), &ids(2, "z")));
        msgs.extend(ids(2, "z").iter().map(|i| result(i)));
        msgs.push(assistant(json!("three"), &second));
        msgs.extend(second.iter().map(|i| result(i)));
        let mut b = body(msgs);
        split_oversized_tool_calls(&mut b, 3);
        let out = b["messages"].as_array().unwrap();
        assert_valid(out, 3);
        let sizes: Vec<usize> = out
            .iter()
            .filter_map(|m| m.get("tool_calls").and_then(Value::as_array))
            .map(Vec::len)
            .collect();
        assert_eq!(sizes, [3, 2, 2, 3, 3, 1]);
        let texts: Vec<&Value> = out
            .iter()
            .filter(|m| m["role"] == "assistant")
            .map(|m| &m["content"])
            .collect();
        assert_eq!(
            texts,
            [
                &json!("one"),
                &json!(""),
                &json!("two"),
                &json!("three"),
                &json!(""),
                &json!("")
            ]
        );
        assert_eq!(out.iter().filter(|m| m["role"] == "tool").count(), 14);
    }
}
