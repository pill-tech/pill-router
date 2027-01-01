//! Anthropic Messages API.

use bytes::Bytes;
use serde_json::{Map, Value, json};
use std::collections::HashMap;

use super::{
    Assembled, Decoder, OutPart, Writer, budget_to_effort, effort_is_none, effort_to_budget,
    flatten_text, new_id, norm_stop, thinking_budget,
};
use crate::canonical::{
    CanonMessage, CanonTool, CanonicalRequest, ContentPart, ImageSource, Role, StreamEvent, Usage,
    classify_error_text,
};
use crate::sse::{SseFrame, frame};
use crate::thinking::anthropic_tool_turn_lacks_thinking;
use pill_router_core::ApiDialect;

/// Fields the parse maps to canonical ones; every other field travels in
/// `extra` back to a same-origin build only. `tools` and `tool_choice` are
/// not among them: they are parsed (every named tool into a
/// [`CanonTool`], the choice as sent), but the client's values travel
/// whole too, so a same-origin build sends them as passthrough would, but
/// for every tool's `defer_loading` ([`super::build_request`];
/// [`super::MediaShape::wire_tools`]).
const KNOWN: &[&str] = &[
    "model",
    "system",
    "messages",
    "max_tokens",
    "temperature",
    "stream",
    "thinking",
];

fn parse_block(b: &Value) -> Option<ContentPart> {
    let t = b.get("type").and_then(Value::as_str)?;
    Some(match t {
        "text" => ContentPart::Text {
            text: b
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        },
        // An image reads `data` for a `base64` source and `url` for any
        // other: when that payload is blank (or there is no `source`), the
        // scan marks it [`super::MediaShape::opaque`] (passthrough only).
        "image" => {
            let src = b.get("source")?;
            match src.get("type").and_then(Value::as_str) {
                Some("base64") => ContentPart::Image {
                    source: ImageSource::Base64 {
                        media_type: src
                            .get("media_type")
                            .and_then(Value::as_str)
                            .unwrap_or("image/png")
                            .into(),
                        data: src
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .into(),
                    },
                },
                _ => ContentPart::Image {
                    source: ImageSource::from_url(
                        src.get("url").and_then(Value::as_str).unwrap_or_default(),
                    ),
                },
            }
        }
        "thinking" => ContentPart::Thinking {
            text: b
                .get("thinking")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            signature: b
                .get("signature")
                .and_then(Value::as_str)
                .map(str::to_string),
        },
        "tool_use" => ContentPart::ToolUse {
            id: b
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            name: b
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            input: b.get("input").cloned().unwrap_or_else(|| json!({})),
            signature: None,
        },
        "document" => return super::media_wire::parse_anthropic_document(b),
        "tool_result" => ContentPart::ToolResult {
            tool_use_id: b
                .get("tool_use_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            content: flatten_text(b.get("content").unwrap_or(&Value::Null)),
            is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
        },
        _ => return None,
    })
}

/// A message's blocks, with the images of each `tool_result` lifted to
/// canonical user images (the tool result keeps its text, which may be
/// empty; the router adds no words): held in `held` until the run of tool
/// results ends and placed after it, in source order, before the next
/// part that is not a `tool_result` (with parallel calls, N images follow
/// N results, and that order is the only link from an image to its call).
/// So `[tool_result(image), tool_result, text]` is `[result, result,
/// image, text]`. A run may go on in the next user message, so the images
/// still held at the end are left in `held` for [`parse_request`] to
/// place.
///
/// A bare string, or a type-less block with a string `text`, is a text
/// part in place ([`super::untyped_text`]), and so is a server-side web
/// search block ([`super::is_web_search_block`]), as
/// [`render_server_block`] lays it out.
fn parse_blocks(blocks: &[Value], held: &mut Vec<ContentPart>) -> Vec<ContentPart> {
    let mut content = Vec::new();
    for b in blocks {
        let part = match super::untyped_text(b) {
            Some(text) => Some(ContentPart::Text { text: text.into() }),
            None if super::is_web_search_block(b) => Some(ContentPart::Text {
                text: render_server_block(b),
            }),
            None => parse_block(b),
        };
        match part {
            Some(p @ ContentPart::ToolResult { .. }) => {
                content.push(p);
                held.extend(tool_result_images(b));
            }
            Some(p) => {
                content.append(held);
                content.push(p);
            }
            None => {}
        }
    }
    content
}

/// Whether [`render_server_block`] leaves key `k` out, at any depth:
/// opaque provider state (every key starting with `encrypted_`, such as
/// `encrypted_content` and `encrypted_index`) and a cache breakpoint
/// (`cache_control`), none of them words a model reads.
fn is_unrendered_key(k: &str) -> bool {
    k.starts_with("encrypted_") || k == "cache_control"
}

/// The text a server-side web search block of a request's message content
/// ([`super::is_web_search_block`]) is translated to: `\n`, the compact
/// JSON of the block as the client sent it (key order kept) without any
/// [`is_unrendered_key`] key at any depth, then `\n`. Nothing else: no
/// label, marker or note, so the router puts none of its own words in
/// model context; every other key (the query, each result's `url`,
/// `title` and `page_age`, an error result's `error_code`) is carried as
/// sent. One function for both block types. The JSON is built from a
/// filtered copy, so a left-out value is never copied.
fn render_server_block(b: &Value) -> String {
    fn filtered(v: &Value) -> Value {
        match v {
            Value::Object(o) => Value::Object(
                o.iter()
                    .filter(|(k, _)| !is_unrendered_key(k))
                    .map(|(k, v)| (k.clone(), filtered(v)))
                    .collect(),
            ),
            Value::Array(a) => Value::Array(a.iter().map(filtered).collect()),
            v => v.clone(),
        }
    }
    format!(
        "\n{}\n",
        serde_json::to_string(&filtered(b)).unwrap_or_default()
    )
}

/// The `image` blocks of a `tool_result`'s `content` array, as canonical
/// images, in order. One with a `file` source has no canonical form (it
/// marks [`super::MediaShape::opaque`]: passthrough only) and is not
/// lifted. One whose payload is blank is lifted empty, but the scan marks
/// it `opaque` too, so it is never translated.
fn tool_result_images(b: &Value) -> impl Iterator<Item = ContentPart> + '_ {
    b.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|i| {
            i.get("type").and_then(Value::as_str) == Some("image")
                && i.get("source")
                    .and_then(|src| src.get("type"))
                    .and_then(Value::as_str)
                    != Some("file")
        })
        .filter_map(parse_block)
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
    let system = obj
        .get("system")
        .map(flatten_text)
        .filter(|s| !s.is_empty());
    // Pass 1: each message's role, its parts, and the images its own
    // `tool_result` blocks lift that no later part of it placed (parsed
    // with a holder of its own, [`parse_blocks`]).
    let mut parsed: Vec<(Role, Vec<ContentPart>, Vec<ContentPart>)> = Vec::new();
    for m in obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("missing `messages`")?
    {
        let role = match m.get("role").and_then(Value::as_str) {
            Some("assistant") => Role::Assistant,
            _ => Role::User,
        };
        let mut lifted = Vec::new();
        let content = match m.get("content") {
            Some(Value::String(s)) => vec![ContentPart::Text { text: s.clone() }],
            Some(Value::Array(blocks)) => parse_blocks(blocks, &mut lifted),
            _ => Vec::new(),
        };
        parsed.push((role, content, lifted));
    }
    // Images lifted from `tool_result` blocks, held across consecutive user
    // messages: a client may split one turn's run of tool results over
    // several (`[user: tool_result t1(image)] [user: tool_result t2]`),
    // and an image placed inside the run would put a non-tool block
    // between the results that answer one assistant turn, which Anthropic
    // and chat refuse. They are placed before the first part that is not a
    // `tool_result`, else at the end of the last user message before an
    // assistant message, else at the end. An assistant message whose every
    // part is thinking or blank text (or that has none) places none when
    // the next message adding a part that is not one (past further such
    // messages) is a user message that starts with a `tool_result`: most
    // writers drop that thinking, and the Anthropic writer drops blank
    // text in an assistant turn ([`build_request`]; chat and Gemini drop
    // empty text), which joins the results around it into one turn, so the
    // images wait for the end of that run, as the Responses parse holds
    // them past a `reasoning` item. Text in a user turn counts.
    let thinking_only = |role: Role, parts: &[ContentPart]| {
        parts.iter().all(|p| match p {
            ContentPart::Thinking { .. } => true,
            ContentPart::Text { text } => role == Role::Assistant && text.trim().is_empty(),
            _ => false,
        })
    };
    // Per message, whether the next message from it on that adds a part
    // that is not thinking is a user message starting with a
    // `tool_result` (one backward pass, so the lookahead stays linear).
    let mut run_goes_on = vec![false; parsed.len()];
    let mut next = false;
    for (i, (role, content, _)) in parsed.iter().enumerate().rev() {
        if !thinking_only(*role, content) {
            next = *role == Role::User
                && matches!(content.first(), Some(ContentPart::ToolResult { .. }));
        }
        run_goes_on[i] = next;
    }
    let mut messages: Vec<CanonMessage> = Vec::new();
    let mut held: Vec<ContentPart> = Vec::new();
    let flush = |messages: &mut Vec<CanonMessage>, held: &mut Vec<ContentPart>| {
        if let Some(last) = messages.last_mut() {
            last.content.append(held);
        }
    };
    for (i, (role, mut content, mut lifted)) in parsed.into_iter().enumerate() {
        match role {
            Role::Assistant => {
                let holds = thinking_only(role, &content) && run_goes_on.get(i + 1) == Some(&true);
                if !holds {
                    flush(&mut messages, &mut held);
                }
                // An assistant message holds no run a user message goes
                // on, and never the user images still held.
                content.append(&mut lifted);
            }
            Role::User => {
                // The held images go before this message's first part
                // that is not a `tool_result`, else stay held.
                if let Some(at) = content
                    .iter()
                    .position(|p| !matches!(p, ContentPart::ToolResult { .. }))
                {
                    content.splice(at..at, held.drain(..));
                }
                held.append(&mut lifted);
            }
        }
        messages.push(CanonMessage { role, content });
    }
    flush(&mut messages, &mut held);
    let tools = obj
        .get("tools")
        .and_then(Value::as_array)
        .map(|ts| {
            ts.iter()
                .filter_map(|t| {
                    Some(CanonTool {
                        name: t.get("name")?.as_str()?.to_string(),
                        description: t
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        input_schema: t
                            .get("input_schema")
                            .cloned()
                            .unwrap_or_else(|| json!({"type": "object"})),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let output_config = obj.get("output_config").and_then(Value::as_object);
    let effort = output_config
        .and_then(|oc| oc.get("effort"))
        .and_then(Value::as_str);
    let thinking = parse_thinking(obj.get("thinking").filter(|t| !t.is_null()), effort);
    let mut extra: Map<String, Value> = obj
        .iter()
        .filter(|(k, _)| !KNOWN.contains(&k.as_str()))
        .filter(|(k, _)| !(k.as_str() == "output_config" && output_config.is_some()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    // `effort` now lives in `thinking`; sibling keys (e.g. `format`) stay.
    if let Some(oc) = output_config {
        let rest: Map<String, Value> = oc
            .iter()
            .filter(|(k, _)| k.as_str() != "effort")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !rest.is_empty() {
            extra.insert("output_config".into(), Value::Object(rest));
        }
    }
    Ok(CanonicalRequest {
        model,
        system,
        messages,
        max_tokens: obj.get("max_tokens").and_then(Value::as_u64),
        temperature: obj.get("temperature").and_then(Value::as_f64),
        stream: obj.get("stream").and_then(Value::as_bool).unwrap_or(false),
        tools,
        tool_choice: obj.get("tool_choice").cloned(),
        // `disable_parallel_tool_use: true` asks for one call per turn.
        parallel_tool_calls: obj
            .get("tool_choice")
            .and_then(|c| c.get("disable_parallel_tool_use"))
            .and_then(Value::as_bool)
            .map(|disable| !disable),
        thinking,
        extra,
        origin: None,
    })
}

/// Neutral thinking config of an Anthropic request: `disabled` is off;
/// `adaptive` (or an `output_config.effort` alone) becomes `{adaptive, effort?,
/// display?}`; `enabled` (or a bare `budget_tokens`) becomes `{budget_tokens,
/// effort?}`, keeping an `output_config.effort` sent beside it. Without a
/// `budget_tokens` of its own, `enabled` takes its budget from that effort,
/// else 4,096.
fn parse_thinking(thinking: Option<&Value>, effort: Option<&str>) -> Option<Value> {
    let Some(t) = thinking else {
        return effort.map(|e| json!({"adaptive": true, "effort": e}));
    };
    match t.get("type").and_then(Value::as_str) {
        Some("disabled") => None,
        Some("adaptive") => {
            let mut a = json!({"adaptive": true});
            if let Some(e) = effort {
                a["effort"] = json!(e);
            }
            if let Some(d) = t.get("display").and_then(Value::as_str) {
                a["display"] = json!(d);
            }
            Some(a)
        }
        _ => {
            let mut b = Map::new();
            match t.get("budget_tokens").and_then(Value::as_u64) {
                Some(n) => {
                    b.insert("budget_tokens".into(), json!(n));
                }
                None if effort.is_none() => {
                    b.insert("budget_tokens".into(), json!(4096));
                }
                None => {}
            }
            if let Some(e) = effort {
                b.insert("effort".into(), json!(e));
            }
            Some(Value::Object(b))
        }
    }
}

fn image_block(src: &ImageSource) -> Value {
    match src {
        ImageSource::Base64 { media_type, data } => {
            json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}})
        }
        ImageSource::Url { url } => json!({"type": "image", "source": {"type": "url", "url": url}}),
    }
}

pub fn build_request(
    req: &CanonicalRequest,
    upstream_model: &str,
) -> Result<Value, super::BuildError> {
    let mut messages = Vec::new();
    for m in &req.messages {
        let mut blocks = Vec::new();
        for p in &m.content {
            match p {
                // An assistant turn sends no blank text block (Anthropic
                // rejects whitespace-only text too): one left with no
                // blocks adds no message. A user turn's blank text is
                // dropped below, only beside another block.
                ContentPart::Text { text } if m.role == Role::Assistant && text.trim().is_empty() => {}
                ContentPart::Text { text } => blocks.push(json!({"type": "text", "text": text})),
                ContentPart::Image { source } => blocks.push(image_block(source)),
                // An assistant turn holds no documents.
                ContentPart::Media { kind, .. } if m.role == Role::Assistant => {
                    return Err(super::BuildError::MediaUnmapped { kind: *kind });
                }
                ContentPart::Media { kind, source, filename } => blocks.push(
                    super::media_wire::anthropic_block(*kind, source, filename.as_deref())?,
                ),
                // Anthropic rejects unsigned thinking blocks in history.
                ContentPart::Thinking { text, signature: Some(sig) } => {
                    blocks.push(json!({"type": "thinking", "thinking": text, "signature": sig}))
                }
                ContentPart::Thinking { .. } => {}
                ContentPart::ToolUse { id, name, input, .. } => {
                    let input = if input.is_object() { input.clone() } else { json!({"value": input}) };
                    blocks.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}))
                }
                ContentPart::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => blocks.push(json!({
                    "type": "tool_result", "tool_use_id": tool_use_id, "content": content, "is_error": is_error
                })),
            }
        }
        // A user turn sends no blank text block beside another block. A
        // user turn of only blank text is sent unchanged, so Anthropic
        // returns its own error: dropping it could leave the request
        // ending on an assistant turn (a prefill).
        let blank_text = |b: &Value| {
            b["type"] == "text" && b["text"].as_str().is_some_and(|t| t.trim().is_empty())
        };
        if m.role == Role::User && blocks.iter().any(|b| !blank_text(b)) {
            blocks.retain(|b| !blank_text(b));
        }
        if blocks.is_empty() {
            continue;
        }
        let role = match m.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        messages.push(json!({"role": role, "content": blocks}));
    }
    // A final tool-calling turn whose leading thinking was stripped (foreign or
    // unsigned) or never existed would be rejected with thinking on. An
    // effort-only request sends no `thinking`, so it keeps its effort.
    let mode = thinking_mode(upstream_model);
    let thinks_by_default = matches!(
        mode,
        ThinkingMode::Adaptive {
            thinks_by_default: true,
            ..
        }
    );
    let thinking = match resolve_thinking(req.thinking.as_ref(), mode) {
        t @ (Thinking::Adaptive { .. } | Thinking::Budget(_))
            if anthropic_tool_turn_lacks_thinking(&messages) =>
        {
            match t {
                // A model that thinks anyway takes such a turn: its thinking
                // (effort, `display`) is sent as asked.
                Thinking::Adaptive { .. } if thinks_by_default => t,
                _ => Thinking::Off,
            }
        }
        t => t,
    };
    let (max_tokens, budget) = thinking_limits(req.max_tokens, &thinking, upstream_model);
    let (thinking, effort) = match thinking {
        Thinking::Off => (None, None),
        Thinking::EffortOnly(e) => (None, Some(e)),
        Thinking::Budget(_) => (
            budget.map(|b| json!({"type": "enabled", "budget_tokens": b})),
            None,
        ),
        Thinking::Adaptive { effort, display } => {
            let mut t = json!({"type": "adaptive"});
            if let Some(d) = display {
                t["display"] = json!(d);
            }
            (Some(t), effort)
        }
    };
    let mut out = json!({
        "model": upstream_model,
        "messages": messages,
        "max_tokens": max_tokens,
        "stream": req.stream,
    });
    let o = out.as_object_mut().expect("object");
    if let Some(s) = &req.system {
        o.insert("system".into(), json!(s));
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
                    .map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.input_schema}))
                    .collect(),
            ),
        );
    }
    if let Some(tc) = built_tool_choice(req) {
        o.insert("tool_choice".into(), tc);
    }
    if let Some(t) = thinking {
        o.insert("thinking".into(), t);
    }
    if let Some(e) = effort {
        // Keep the client's own `output_config` keys (e.g. `format`).
        let mut oc = req
            .extra
            .get("output_config")
            .filter(|_| req.origin == Some(ApiDialect::AnthropicMessages))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        oc.insert("effort".into(), json!(e));
        o.insert("output_config".into(), Value::Object(oc));
    }
    Ok(out)
}

/// The `tool_choice` an Anthropic build sends: the canonical choice, with
/// `disable_parallel_tool_use` set from
/// [`CanonicalRequest::parallel_tool_calls`] alone, never from a key the
/// choice itself carries (the parser copies an Anthropic client's choice
/// whole). For one tool call per turn
/// ([`CanonicalRequest::one_call_per_turn`]) the choice gains
/// `disable_parallel_tool_use: true`, and no choice becomes
/// `{"type": "auto", "disable_parallel_tool_use": true}`; but a `none`
/// choice is sent bare, as Anthropic's `none` takes no such key. Otherwise
/// any `disable_parallel_tool_use` is removed. A choice that is not an
/// object is sent as is.
fn built_tool_choice(req: &CanonicalRequest) -> Option<Value> {
    let one = req.one_call_per_turn();
    let mut tc = match &req.tool_choice {
        Some(tc) => tc.clone(),
        None if one => json!({"type": "auto"}),
        None => return None,
    };
    if let Some(o) = tc.as_object_mut() {
        o.shift_remove("disable_parallel_tool_use");
        if one && o.get("type").and_then(Value::as_str) != Some("none") {
            o.insert("disable_parallel_tool_use".into(), json!(true));
        }
    }
    Some(tc)
}

/// How a model takes extended thinking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThinkingMode {
    /// `thinking: {type: "adaptive"}` with `output_config.effort` (Claude 4.6
    /// and later). Older adaptive models reject the `xhigh` effort. Models
    /// that think by default (Claude 5.x, Fable, Mythos) still think when
    /// `thinking` is left out, so only a low effort turns thinking down.
    Adaptive {
        supports_xhigh: bool,
        thinks_by_default: bool,
    },
    /// `thinking: {type: "enabled", budget_tokens}` (Claude 3.7 to 4.5, and
    /// models that are not Claude).
    Budget,
    /// No extended thinking (Claude Instant, 2.x, 3.0 and 3.5).
    Unsupported,
}

/// What a request sends for thinking.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Thinking {
    Off,
    /// No `thinking`, only `output_config.effort`: the lowest a model that
    /// thinks by default can be turned down to.
    EffortOnly(&'static str),
    Budget(u64),
    /// `effort: None` leaves the effort to the model's default.
    Adaptive {
        effort: Option<&'static str>,
        display: Option<String>,
    },
}

/// The thinking mode of `upstream_model`.
pub(crate) fn thinking_mode(upstream_model: &str) -> ThinkingMode {
    let Some(m) = parse_claude_model(upstream_model) else {
        return ThinkingMode::Budget;
    };
    if m.family == Some("instant") {
        return ThinkingMode::Unsupported;
    }
    let adaptive = |supports_xhigh, thinks_by_default| ThinkingMode::Adaptive {
        supports_xhigh,
        thinks_by_default,
    };
    match m.version {
        // Unversioned Mythos is Mythos Preview; every Fable is adaptive.
        None if m.family == Some("mythos") => adaptive(false, true),
        None if m.family == Some("fable") => adaptive(true, true),
        None => ThinkingMode::Budget,
        Some((0..=2, _)) => ThinkingMode::Unsupported,
        Some((3, Some(7))) => ThinkingMode::Budget,
        Some((3, _)) => ThinkingMode::Unsupported,
        Some((4, Some(6))) => adaptive(false, false),
        Some((4, Some(7..))) => adaptive(true, false),
        Some((5.., _)) => adaptive(true, true),
        Some((4, _)) => ThinkingMode::Budget,
    }
}

/// The thinking to send for the neutral config `t` on a `mode` model.
fn resolve_thinking(t: Option<&Value>, mode: ThinkingMode) -> Thinking {
    let Some(t) = t else {
        return Thinking::Off;
    };
    match mode {
        ThinkingMode::Unsupported => Thinking::Off,
        ThinkingMode::Budget => thinking_budget(t).map_or(Thinking::Off, Thinking::Budget),
        ThinkingMode::Adaptive {
            supports_xhigh,
            thinks_by_default,
        } => {
            let display = t.get("display").and_then(Value::as_str).map(str::to_string);
            let effort = if let Some(e) = t.get("effort").and_then(Value::as_str) {
                if effort_is_none(e) {
                    // Leaving `thinking` out does not stop a model that
                    // thinks by default; the lowest effort is the closest.
                    return if thinks_by_default {
                        Thinking::EffortOnly("low")
                    } else {
                        Thinking::Off
                    };
                }
                match e.trim().to_ascii_lowercase().as_str() {
                    "minimal" | "low" => Some("low"),
                    "medium" => Some("medium"),
                    "high" => Some("high"),
                    "xhigh" if supports_xhigh => Some("xhigh"),
                    "xhigh" => Some("high"),
                    "max" => Some("max"),
                    _ => Some("medium"),
                }
            } else if let Some(b) = t.get("budget_tokens").and_then(Value::as_u64) {
                Some(match budget_to_effort(b) {
                    "minimal" => "low",
                    e => e,
                })
            } else if t.get("adaptive").and_then(Value::as_bool) == Some(true) {
                None
            } else {
                return Thinking::Off;
            };
            Thinking::Adaptive { effort, display }
        }
    }
}

/// Make a same-dialect (passthrough) Anthropic body's `thinking` one that a
/// model which thinks by default (Claude 5.x, Fable, Mythos) accepts,
/// changing only what that model rejects:
/// - `disabled` is removed where it is rejected: Opus / Sonnet 5.5 and
///   later, Fable and Mythos, and Opus 5 / Haiku 5.5 at `xhigh` or `max`
///   (Sonnet 5 takes it at any effort, Opus 5 and Haiku 5.5 at `high` or
///   lower);
/// - `between_tools` is removed except on Sonnet 5.5 at `high` or lower;
/// - `enabled` (a budget) becomes `adaptive` (except on Mythos Preview,
///   which takes it) with every other key kept
///   (`display`, `block_binding`), the budget becoming an
///   `output_config.effort` when the client sent none;
/// - `adaptive` loses any `budget_tokens`.
///
/// The effort is the client's `output_config.effort` (none: the model's
/// default, never above `high`). Any other type, and other models' bodies,
/// are left as is. Returns whether the body changed.
pub(crate) fn normalize_passthrough_thinking(body: &mut Value, upstream_model: &str) -> bool {
    if !matches!(
        thinking_mode(upstream_model),
        ThinkingMode::Adaptive {
            thinks_by_default: true,
            ..
        }
    ) {
        return false;
    }
    let Some(m) = parse_claude_model(upstream_model) else {
        return false;
    };
    let Some(o) = body.as_object_mut() else {
        return false;
    };
    let deep = o
        .get("output_config")
        .and_then(|c| c.get("effort"))
        .and_then(Value::as_str)
        .is_some_and(|e| matches!(e.trim().to_ascii_lowercase().as_str(), "xhigh" | "max"));
    let Some(t) = o.get_mut("thinking") else {
        return false;
    };
    let budget = t.get("budget_tokens").and_then(Value::as_u64);
    let ty = t.get("type").and_then(Value::as_str).map(str::to_string);
    match ty.as_deref() {
        Some("adaptive") => match t.as_object_mut() {
            Some(a) => a.shift_remove("budget_tokens").is_some(),
            None => false,
        },
        // Mythos Preview takes a budget as it is.
        Some("enabled") if !(m.family == Some("mythos") && m.version.is_none()) => {
            if let Some(a) = t.as_object_mut() {
                a.shift_remove("budget_tokens");
                a.insert("type".into(), json!("adaptive"));
            }
            let has_effort = o
                .get("output_config")
                .and_then(|c| c.get("effort"))
                .is_some();
            if !has_effort {
                let effort = match budget_to_effort(budget.unwrap_or(4_096)) {
                    "minimal" => "low",
                    e => e,
                };
                match o.get_mut("output_config").and_then(Value::as_object_mut) {
                    Some(oc) => {
                        oc.insert("effort".into(), json!(effort));
                    }
                    None => {
                        o.insert("output_config".into(), json!({"effort": effort}));
                    }
                }
            }
            true
        }
        Some("disabled") if rejects_disabled_thinking(&m, deep) => {
            o.shift_remove("thinking");
            true
        }
        Some("between_tools") if !accepts_between_tools(&m, deep) => {
            o.shift_remove("thinking");
            true
        }
        _ => false,
    }
}

/// Whether a model that thinks by default refuses `thinking: disabled` at
/// a `deep` (`xhigh` / `max`) effort or not.
fn rejects_disabled_thinking(m: &ClaudeModel, deep: bool) -> bool {
    match (m.family, m.version) {
        (Some("fable" | "mythos"), _) => true,
        (_, Some((6.., _))) => true,
        (Some("opus" | "sonnet"), Some((5, Some(minor)))) if minor >= 5 => true,
        (Some("sonnet"), Some((5, _))) => false,
        // Opus 5 and Haiku 5.5: only at the deepest efforts.
        _ => deep,
    }
}

/// Whether a model that thinks by default takes `thinking: between_tools`:
/// Sonnet 5.5 at `high` or lower only.
fn accepts_between_tools(m: &ClaudeModel, deep: bool) -> bool {
    m.family == Some("sonnet") && m.version == Some((5, Some(5))) && !deep
}

/// Default `max_tokens` for an adaptive-thinking request: the model default,
/// grown to fit the `xhigh` / `max` thinking it may do, up to the model's
/// output limit. Models with a 128K output limit (Claude 5 and later) give
/// `xhigh` 64K and `max` their whole limit, so the deepest efforts are not
/// cut short by a default sized for 64K-output models.
fn adaptive_default_max_tokens(effort: Option<&str>, upstream_model: &str) -> u64 {
    let (base, cap) = default_max_tokens_for_model(upstream_model);
    let limit = |m: u64| cap.map_or(m, |c| m.min(c));
    let wide = cap.is_some_and(|c| c >= 128_000);
    match effort {
        Some("xhigh") if wide => limit(base.max(64_000)),
        Some("max") if wide => limit(u64::MAX),
        Some(e @ ("xhigh" | "max")) => {
            limit(base.max(effort_to_budget(e).saturating_add(THINKING_OUTPUT_HEADROOM)))
        }
        _ => base,
    }
}

/// `max_tokens` the router picks for `upstream_model` when the client sets
/// none and no thinking is sent.
pub(crate) fn default_max_tokens(upstream_model: &str) -> u64 {
    output_limits(None, None, upstream_model).0
}

/// The `max_tokens` [`build_request`] picks for a request with this neutral
/// `thinking` that sets none, for cost estimates. Never below the one sent,
/// but above it for a tool turn that has to go without its thinking
/// ([`anthropic_tool_turn_lacks_thinking`]).
pub(crate) fn chosen_max_tokens(thinking: Option<&Value>, upstream_model: &str) -> u64 {
    let thinking = resolve_thinking(thinking, thinking_mode(upstream_model));
    thinking_limits(None, &thinking, upstream_model).0
}

/// `(max_tokens, thinking budget)` of a request that sends `thinking`: the
/// client's cap (`explicit`) as is, else a default with room for the thinking.
fn thinking_limits(
    explicit: Option<u64>,
    thinking: &Thinking,
    upstream_model: &str,
) -> (u64, Option<u64>) {
    let effort = match thinking {
        Thinking::Off => return output_limits(explicit, None, upstream_model),
        Thinking::Budget(b) => return output_limits(explicit, Some(*b), upstream_model),
        Thinking::EffortOnly(e) => Some(*e),
        Thinking::Adaptive { effort, .. } => *effort,
    };
    let default = || adaptive_default_max_tokens(effort, upstream_model);
    (explicit.unwrap_or_else(default), None)
}

/// Output room kept above the thinking budget when the client sets no cap.
const THINKING_OUTPUT_HEADROOM: u64 = 8_192;

/// Smallest thinking budget Anthropic accepts.
const MIN_THINKING_BUDGET: u64 = 1_024;

/// `(max_tokens, thinking budget)` for a budget-thinking Anthropic request. A
/// cap the client sent is kept as is, with its budget untouched. Without one,
/// the default follows the model and grows to fit the thinking budget, up to
/// the model's output limit; the budget is raised to Anthropic's minimum and,
/// if it would not fit below that limit, lowered, as Anthropic rejects
/// `budget_tokens >= max_tokens`. Translated requests always stream upstream,
/// so no non-streaming ceiling applies.
fn output_limits(
    explicit: Option<u64>,
    budget: Option<u64>,
    upstream_model: &str,
) -> (u64, Option<u64>) {
    if let Some(m) = explicit {
        return (m, budget);
    }
    let (base, cap) = default_max_tokens_for_model(upstream_model);
    let limit = |m: u64| cap.map_or(m, |c| m.min(c));
    let Some(b) = budget else {
        return (limit(base), None);
    };
    let b = b.max(MIN_THINKING_BUDGET);
    let max_tokens = limit(base.max(b.saturating_add(THINKING_OUTPUT_HEADROOM)));
    let b = if b >= max_tokens {
        max_tokens.saturating_sub(1_024)
    } else {
        b
    };
    (max_tokens, Some(b))
}

/// `(default max_tokens, output limit)` for a model with no cap from the
/// client. Models that are not Claude get a conservative default and no known
/// limit.
fn default_max_tokens_for_model(upstream_model: &str) -> (u64, Option<u64>) {
    const UNKNOWN: (u64, Option<u64>) = (8_192, None);
    const LEGACY: (u64, Option<u64>) = (4_096, Some(4_096));
    const CLAUDE_3_5: (u64, Option<u64>) = (8_192, Some(8_192));
    const OPUS_4_0: (u64, Option<u64>) = (32_000, Some(32_000));
    const MODERN: (u64, Option<u64>) = (32_000, Some(64_000));

    let Some(m) = parse_claude_model(upstream_model) else {
        return UNKNOWN;
    };
    if m.family == Some("instant") {
        return LEGACY;
    }
    match m.version {
        // Unversioned Mythos and Fable ids name current adaptive models.
        None if matches!(m.family, Some("mythos" | "fable")) => MODERN,
        None => UNKNOWN,
        Some((0..=2, _)) => LEGACY,
        Some((3, Some(5))) => CLAUDE_3_5,
        Some((3, Some(7))) => MODERN,
        Some((3, _)) => LEGACY,
        Some((4, None | Some(0) | Some(1))) if m.family == Some("opus") => OPUS_4_0,
        Some((5.., _)) => CLAUDE_5_OUTPUT,
        Some(_) => MODERN,
    }
}

/// `(default max_tokens, output limit)` of Claude 5 and later (Opus, Sonnet,
/// Haiku, Fable and versioned Mythos): the same default as Claude 4, with a
/// 128K output limit.
const CLAUDE_5_OUTPUT: (u64, Option<u64>) = (32_000, Some(128_000));

/// Claude model families the id parser knows.
const CLAUDE_FAMILIES: [&str; 6] = ["opus", "sonnet", "haiku", "instant", "fable", "mythos"];

/// Family and `(major, minor)` version of a Claude model id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClaudeModel {
    pub family: Option<&'static str>,
    pub version: Option<(u64, Option<u64>)>,
}

/// Parse a Claude model id: plain, namespaced (`anthropic/…`), Bedrock
/// (`us.anthropic.…`, `global.`, `eu.`, `apac.`, ARNs), Vertex (`…@date`,
/// `-v2@date`), OpenRouter (`:beta`, `:thinking`) and `[1m]` forms. 8-digit
/// dates are never read as a version. `None` for ids that are not Claude.
pub(crate) fn parse_claude_model(upstream_model: &str) -> Option<ClaudeModel> {
    let lower = upstream_model.trim().to_ascii_lowercase();
    let mut id = lower.rsplit('/').next().unwrap_or_default();
    if !id.starts_with("claude-") {
        let i = id.find(".claude-")?;
        id = &id[i + 1..];
    }
    let rest = &id["claude-".len()..];
    let rest = rest.split(['@', ':', '[']).next().unwrap_or_default();
    let tokens: Vec<&str> = rest.split('-').collect();

    // One or two digits: a version part, never an 8-digit date.
    let short_num = |t: &str| -> Option<u64> {
        if (1..=2).contains(&t.len()) && t.bytes().all(|c| c.is_ascii_digit()) {
            t.parse().ok()
        } else {
            None
        }
    };
    let mut family = None;
    let mut version: Option<(u64, Option<u64>)> = None;
    for (i, t) in tokens.iter().enumerate() {
        if let Some(f) = CLAUDE_FAMILIES.iter().find(|f| **f == *t) {
            family.get_or_insert(*f);
            continue;
        }
        if version.is_some() {
            continue;
        }
        // Old Bedrock ids spell the major as `v2`.
        let t = if i == 0 {
            t.strip_prefix('v').unwrap_or(t)
        } else {
            t
        };
        if let Some((maj, min)) = t.split_once('.') {
            if let (Some(maj), Some(min)) = (short_num(maj), short_num(min)) {
                version = Some((maj, Some(min)));
            }
        } else if let Some(maj) = short_num(t) {
            let min = tokens.get(i + 1).and_then(|n| short_num(n));
            version = Some((maj, min));
        }
    }
    Some(ClaudeModel { family, version })
}

fn usage_from(u: &Value) -> Usage {
    let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let split = u.get("cache_creation").filter(|c| c.is_object());
    let ttl = |k: &str| split.and_then(|c| c.get(k)).and_then(Value::as_u64);
    let cache_write_5m_tokens = ttl("ephemeral_5m_input_tokens");
    let cache_write_1h_tokens = ttl("ephemeral_1h_input_tokens");
    let split_total = cache_write_5m_tokens
        .unwrap_or(0)
        .saturating_add(cache_write_1h_tokens.unwrap_or(0));
    Usage {
        input_tokens: g("input_tokens"),
        output_tokens: g("output_tokens"),
        reasoning_tokens: 0,
        cache_read_tokens: g("cache_read_input_tokens"),
        cache_write_tokens: g("cache_creation_input_tokens").max(split_total),
        cache_write_5m_tokens,
        cache_write_1h_tokens,
    }
}

/// The Messages API `usage` object for `u`. `cache_creation` (the cache
/// write TTL split) is present only when the upstream reported one: it is
/// never made up from a total.
pub(crate) fn anthropic_usage_json(u: &Usage) -> Value {
    let mut v = json!({
        "input_tokens": u.input_tokens,
        "output_tokens": u.output_tokens,
        "cache_read_input_tokens": u.cache_read_tokens,
        "cache_creation_input_tokens": u.cache_write_tokens.max(u.cache_write_split_total()),
    });
    if u.has_cache_write_split() {
        v["cache_creation"] = json!({
            "ephemeral_5m_input_tokens": u.cache_write_5m_tokens.unwrap_or(0),
            "ephemeral_1h_input_tokens": u.cache_write_1h_tokens.unwrap_or(0),
        });
    }
    v
}

fn error_event(v: &Value) -> StreamEvent {
    let e = v.get("error").unwrap_or(v);
    let kind = e.get("type").and_then(Value::as_str).unwrap_or("error");
    let message = e.get("message").and_then(Value::as_str).unwrap_or(kind);
    StreamEvent::Error {
        kind: classify_error_text(kind, message),
        message: format!("{kind}: {message}"),
    }
}

fn has_value(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Bool(_) | Value::Number(_) => true,
    }
}

/// Whether a content block with no neutral form is still real output: a
/// `redacted_thinking` block with data, or an opaque block holding anything
/// beyond its `type`. Its content arrives later or not at all, so it shows up
/// as [`StreamEvent::Progress`].
fn opaque_block_is_output(b: &Value) -> bool {
    match b.get("type").and_then(Value::as_str) {
        Some("redacted_thinking") => b
            .get("data")
            .and_then(Value::as_str)
            .is_some_and(|d| !d.is_empty()),
        Some(t) if super::ANTHROPIC_OPAQUE_BLOCKS.contains(&t) => b
            .as_object()
            .is_some_and(|o| o.iter().any(|(k, v)| k != "type" && has_value(v))),
        _ => false,
    }
}

/// The non-empty `data` of a `redacted_thinking` block.
pub(super) fn redacted_data(b: &Value) -> Option<String> {
    let data = b.get("data").and_then(Value::as_str)?;
    (b.get("type").and_then(Value::as_str) == Some("redacted_thinking") && !data.is_empty())
        .then(|| data.to_string())
}

#[derive(Default)]
pub struct AnthropicDecoder {
    tools: HashMap<u64, String>,
    /// Indexes of open `thinking` and `redacted_thinking` blocks: anything
    /// streamed into one is the model still reasoning.
    thinking: std::collections::HashSet<u64>,
    /// See [`Decoder::take_redacted`].
    redacted: Vec<String>,
}

impl Decoder for AnthropicDecoder {
    fn take_redacted(&mut self) -> Vec<String> {
        std::mem::take(&mut self.redacted)
    }

    fn frame(&mut self, f: &SseFrame) -> Vec<StreamEvent> {
        let Ok(v) = serde_json::from_str::<Value>(&f.data) else {
            return Vec::new();
        };
        let ty = f
            .event
            .clone()
            .or_else(|| v.get("type").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        let mut out = Vec::new();
        match ty.as_str() {
            "message_start" => {
                let m = v.get("message").unwrap_or(&Value::Null);
                out.push(StreamEvent::MessageStart {
                    id: m.get("id").and_then(Value::as_str).map(str::to_string),
                    model: m.get("model").and_then(Value::as_str).map(str::to_string),
                });
                if let Some(u) = m.get("usage") {
                    out.push(StreamEvent::Usage {
                        usage: usage_from(u),
                    });
                }
            }
            "content_block_start" => {
                let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0);
                let b = v.get("content_block").unwrap_or(&Value::Null);
                match b.get("type").and_then(Value::as_str) {
                    Some("tool_use") => {
                        let id = b
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        self.tools.insert(idx, id.clone());
                        out.push(StreamEvent::ToolCallStart {
                            id,
                            name: b
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        });
                    }
                    Some("text") => {
                        let t = b.get("text").and_then(Value::as_str).unwrap_or_default();
                        if !t.is_empty() {
                            out.push(StreamEvent::TextDelta {
                                text: t.to_string(),
                            });
                        }
                    }
                    Some("thinking") => {
                        self.thinking.insert(idx);
                        let t = b
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if !t.is_empty() {
                            out.push(StreamEvent::ThinkingDelta {
                                text: t.to_string(),
                            });
                        }
                    }
                    Some("redacted_thinking") => {
                        self.thinking.insert(idx);
                        self.redacted.extend(redacted_data(b));
                        if opaque_block_is_output(b) {
                            out.push(StreamEvent::Progress);
                        }
                    }
                    _ if opaque_block_is_output(b) => out.push(StreamEvent::Progress),
                    _ => {}
                }
            }
            "content_block_delta" => {
                let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0);
                let d = v.get("delta").unwrap_or(&Value::Null);
                // Claude 5.6 streams its reasoning summary only once the
                // reasoning ends; meanwhile it sends an empty `thinking_delta`
                // about once a second (with `estimated_tokens` only under a
                // beta). Any delta into an open thinking or redacted thinking
                // block is the model working: real progress, so a long
                // think is never taken for a stall. It is a keepalive, not
                // output: the time to first output waits for real content.
                // (A signature is judged on its own below: only a non-empty
                // one is progress.)
                let signature = d.get("type").and_then(Value::as_str) == Some("signature_delta");
                if !signature
                    && (self.thinking.contains(&idx)
                        || d.get("estimated_tokens").is_some()
                        || v.get("estimated_tokens").is_some())
                {
                    out.push(StreamEvent::Keepalive);
                }
                let s = |k: &str| {
                    d.get(k)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                match d.get("type").and_then(Value::as_str) {
                    Some("text_delta") => out.push(StreamEvent::TextDelta { text: s("text") }),
                    Some("thinking_delta") => out.push(StreamEvent::ThinkingDelta {
                        text: s("thinking"),
                    }),
                    Some("signature_delta") => {
                        let signature = s("signature");
                        // With omitted thinking the signature is the only
                        // payload of real reasoning output.
                        if !signature.is_empty() {
                            out.push(StreamEvent::Progress);
                        }
                        out.push(StreamEvent::SignatureDelta { signature });
                    }
                    Some("input_json_delta") => out.push(StreamEvent::ToolCallDelta {
                        id: self.tools.get(&idx).cloned().unwrap_or_default(),
                        arguments: s("partial_json"),
                    }),
                    // Compaction content may stream after an empty start block.
                    Some("compaction_delta") if !s("content").is_empty() => {
                        out.push(StreamEvent::Progress)
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                if let Some(idx) = v.get("index").and_then(Value::as_u64) {
                    self.thinking.remove(&idx);
                }
            }
            "message_delta" => {
                if let Some(u) = v.get("usage") {
                    out.push(StreamEvent::Usage {
                        usage: usage_from(u),
                    });
                }
                if let Some(r) = v
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    out.push(StreamEvent::Stop {
                        reason: norm_stop(r),
                    });
                }
            }
            "error" => out.push(error_event(&v)),
            _ => {}
        }
        out
    }
}

pub fn decode_json(v: &Value) -> Vec<StreamEvent> {
    if v.get("type").and_then(Value::as_str) == Some("error") || v.get("error").is_some() {
        return vec![error_event(v)];
    }
    let mut out = vec![StreamEvent::MessageStart {
        id: v.get("id").and_then(Value::as_str).map(str::to_string),
        model: v.get("model").and_then(Value::as_str).map(str::to_string),
    }];
    for b in v
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match parse_block(b) {
            Some(ContentPart::Text { text }) => out.push(StreamEvent::TextDelta { text }),
            Some(ContentPart::Thinking { text, signature }) => {
                out.push(StreamEvent::ThinkingDelta { text });
                if let Some(s) = signature {
                    if !s.is_empty() {
                        out.push(StreamEvent::Progress);
                    }
                    out.push(StreamEvent::SignatureDelta { signature: s });
                }
            }
            Some(ContentPart::ToolUse {
                id, name, input, ..
            }) => {
                out.push(StreamEvent::ToolCallStart {
                    id: id.clone(),
                    name,
                });
                out.push(StreamEvent::ToolCallDelta {
                    id,
                    arguments: input.to_string(),
                });
            }
            _ if opaque_block_is_output(b) => out.push(StreamEvent::Progress),
            _ => {}
        }
    }
    if let Some(u) = v.get("usage") {
        out.push(StreamEvent::Usage {
            usage: usage_from(u),
        });
    }
    if let Some(r) = v.get("stop_reason").and_then(Value::as_str) {
        out.push(StreamEvent::Stop {
            reason: norm_stop(r),
        });
    }
    out
}

fn stop_out(r: &str) -> &str {
    match r {
        "end_turn"
        | "tool_use"
        | "max_tokens"
        | "stop_sequence"
        | "refusal"
        | "schema_enforcement_failed"
        | "model_context_window_exceeded" => r,
        _ => "end_turn",
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Block {
    Text,
    Thinking,
    Tool,
}

pub struct AnthropicWriter {
    model: String,
    started: bool,
    /// The `message_start` id sent to the client.
    id: Option<String>,
    open: Option<(Block, u64, Option<String>)>,
    next_index: u64,
    usage: Usage,
    stop: Option<String>,
    saw_tool: bool,
    /// Forward signatures to the client. Off when the producing model family is
    /// not Claude: a foreign signature echoed back to a Claude upstream breaks
    /// the conversation (the router re-injects it for the right family itself).
    keep_signatures: bool,
    /// The open thinking block has a signature: it takes further signature
    /// chunks and closes on the next event of any other kind.
    signed: bool,
}

impl AnthropicWriter {
    pub fn new(model: &str) -> Self {
        Self {
            model: model.to_string(),
            started: false,
            id: None,
            open: None,
            next_index: 0,
            usage: Usage::default(),
            stop: None,
            saw_tool: false,
            keep_signatures: true,
            signed: false,
        }
    }

    /// Writer for a response produced by `producer`.
    pub fn for_producer(model: &str, producer: pill_router_core::ModelFamily) -> Self {
        let mut w = Self::new(model);
        w.keep_signatures = producer.compatible_with(&pill_router_core::ModelFamily::Claude);
        w
    }

    fn ensure_started(&mut self, id: Option<&str>, out: &mut Vec<Bytes>) {
        if self.started {
            return;
        }
        self.started = true;
        let id = id.map(str::to_string).unwrap_or_else(|| new_id("msg"));
        let data = json!({
            "type": "message_start",
            "message": {
                "id": &id, "type": "message", "role": "assistant", "model": self.model,
                "content": [], "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": 0, "output_tokens": 0}
            }
        });
        out.push(frame(Some("message_start"), &data.to_string()));
        self.id = Some(id);
    }

    fn close(&mut self, out: &mut Vec<Bytes>) {
        self.signed = false;
        if let Some((_, idx, _)) = self.open.take() {
            out.push(frame(
                Some("content_block_stop"),
                &json!({"type": "content_block_stop", "index": idx}).to_string(),
            ));
        }
    }

    fn open_block(
        &mut self,
        kind: Block,
        block: Value,
        tool_id: Option<String>,
        out: &mut Vec<Bytes>,
    ) -> u64 {
        self.close(out);
        let idx = self.next_index;
        self.next_index += 1;
        out.push(frame(
            Some("content_block_start"),
            &json!({"type": "content_block_start", "index": idx, "content_block": block})
                .to_string(),
        ));
        self.open = Some((kind, idx, tool_id));
        idx
    }

    fn ensure_block(&mut self, kind: Block, out: &mut Vec<Bytes>) -> u64 {
        if let Some((k, idx, _)) = &self.open
            && *k == kind
        {
            return *idx;
        }
        let block = match kind {
            Block::Text => json!({"type": "text", "text": ""}),
            Block::Thinking => json!({"type": "thinking", "thinking": ""}),
            Block::Tool => json!({"type": "tool_use"}),
        };
        self.open_block(kind, block, None, out)
    }

    fn delta(idx: u64, delta: Value) -> Bytes {
        frame(
            Some("content_block_delta"),
            &json!({"type": "content_block_delta", "index": idx, "delta": delta}).to_string(),
        )
    }
}

impl Writer for AnthropicWriter {
    fn write(&mut self, ev: &StreamEvent) -> Vec<Bytes> {
        let mut out = Vec::new();
        // A signed thinking block ends at the first event that is not another
        // chunk of its signature (thinking after a signature is a new block).
        // `Progress` writes nothing and comes with every signature chunk;
        // `Keepalive` writes nothing either.
        if self.signed
            && !matches!(
                ev,
                StreamEvent::SignatureDelta { .. } | StreamEvent::Progress | StreamEvent::Keepalive
            )
        {
            self.close(&mut out);
        }
        match ev {
            StreamEvent::MessageStart { id, .. } => self.ensure_started(id.as_deref(), &mut out),
            StreamEvent::TextDelta { text } => {
                self.ensure_started(None, &mut out);
                let idx = self.ensure_block(Block::Text, &mut out);
                out.push(Self::delta(
                    idx,
                    json!({"type": "text_delta", "text": text}),
                ));
            }
            StreamEvent::ThinkingDelta { text } => {
                self.ensure_started(None, &mut out);
                let idx = self.ensure_block(Block::Thinking, &mut out);
                out.push(Self::delta(
                    idx,
                    json!({"type": "thinking_delta", "thinking": text}),
                ));
            }
            StreamEvent::SignatureDelta { signature } => {
                if !self.keep_signatures {
                    // Foreign-family signature: end the thinking block unsigned.
                    if matches!(self.open, Some((Block::Thinking, _, _))) {
                        self.close(&mut out);
                    }
                    return out;
                }
                self.ensure_started(None, &mut out);
                let idx = self.ensure_block(Block::Thinking, &mut out);
                out.push(Self::delta(
                    idx,
                    json!({"type": "signature_delta", "signature": signature}),
                ));
                // Kept open so a signature streamed in several chunks stays
                // on one block; the next other event (or `finish`) closes it.
                self.signed = true;
            }
            StreamEvent::ToolCallStart { id, name } => {
                self.ensure_started(None, &mut out);
                self.saw_tool = true;
                self.open_block(
                    Block::Tool,
                    json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
                    Some(id.clone()),
                    &mut out,
                );
            }
            StreamEvent::ToolCallDelta { id, arguments } => {
                if let Some((Block::Tool, idx, Some(open_id))) = &self.open
                    && open_id == id
                {
                    out.push(Self::delta(
                        *idx,
                        json!({"type": "input_json_delta", "partial_json": arguments}),
                    ));
                }
            }
            StreamEvent::ImageOutput { media_type, data } => {
                self.ensure_started(None, &mut out);
                let idx = self.ensure_block(Block::Text, &mut out);
                let md = format!("![image](data:{media_type};base64,{data})");
                out.push(Self::delta(idx, json!({"type": "text_delta", "text": md})));
            }
            // Anthropic has no refusal block: the text is the refusal.
            StreamEvent::RefusalDelta { text } => {
                self.ensure_started(None, &mut out);
                let idx = self.ensure_block(Block::Text, &mut out);
                out.push(Self::delta(
                    idx,
                    json!({"type": "text_delta", "text": text}),
                ));
            }
            StreamEvent::Usage { usage } => self.usage.merge(usage),
            StreamEvent::Stop { reason } => self.stop = Some(reason.clone()),
            // Opaque Responses items have no Messages form.
            StreamEvent::Progress | StreamEvent::Keepalive | StreamEvent::RawItem { .. } => {}
            StreamEvent::Error { kind, message } => {
                let ty = super::in_band_error_type(*kind, "api_error");
                out.push(frame(
                    Some("error"),
                    &json!({"type": "error", "error": {"type": ty, "message": message}})
                        .to_string(),
                ));
            }
        }
        out
    }

    fn emitted_message_id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    fn finish(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.ensure_started(None, &mut out);
        self.close(&mut out);
        let stop = self.stop.clone().unwrap_or_else(|| {
            if self.saw_tool {
                "tool_use".into()
            } else {
                "end_turn".into()
            }
        });
        out.push(frame(
            Some("message_delta"),
            &json!({
                "type": "message_delta",
                "delta": {"stop_reason": stop_out(&stop), "stop_sequence": null},
                "usage": anthropic_usage_json(&self.usage)
            })
            .to_string(),
        ));
        out.push(frame(
            Some("message_stop"),
            &json!({"type": "message_stop"}).to_string(),
        ));
        out
    }
}

pub fn assemble(a: &Assembled, model: &str) -> Value {
    let content: Vec<Value> = a
        .parts
        .iter()
        .filter_map(|p| match p {
            OutPart::Text(t) | OutPart::Refusal(t) => Some(json!({"type": "text", "text": t})),
            OutPart::Thinking { text, signature } => Some(
                json!({"type": "thinking", "thinking": text, "signature": signature.clone().unwrap_or_default()}),
            ),
            OutPart::ToolCall { id, name, arguments } => Some(
                json!({"type": "tool_use", "id": id, "name": name, "input": super::parse_args(arguments)}),
            ),
            OutPart::Image { media_type, data } => Some(
                json!({"type": "text", "text": format!("![image](data:{media_type};base64,{data})")}),
            ),
            // Opaque Responses items have no Messages form.
            OutPart::Raw(_) => None,
        })
        .collect();
    let stop = a.stop.clone().unwrap_or_else(|| {
        if a.has_tool_calls() {
            "tool_use".into()
        } else {
            "end_turn".into()
        }
    });
    json!({
        "id": a.id.clone().unwrap_or_else(|| new_id("msg")),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_out(&stop),
        "stop_sequence": null,
        "usage": anthropic_usage_json(&a.usage)
    })
}

#[cfg(test)]
mod writer_tests {
    use super::*;
    use pill_router_core::ModelFamily;

    fn out(w: &mut AnthropicWriter, evs: &[StreamEvent]) -> String {
        let mut s = String::new();
        for e in evs {
            for b in w.write(e) {
                s.push_str(&String::from_utf8_lossy(&b));
            }
        }
        for b in w.finish() {
            s.push_str(&String::from_utf8_lossy(&b));
        }
        s
    }

    #[test]
    fn gemini_signatures_never_reach_anthropic_clients() {
        let evs = [
            StreamEvent::ThinkingDelta { text: "t".into() },
            StreamEvent::SignatureDelta {
                signature: "gemini-sig".into(),
            },
            StreamEvent::TextDelta { text: "x".into() },
        ];
        let s = out(
            &mut AnthropicWriter::for_producer("m", ModelFamily::Gemini),
            &evs,
        );
        assert!(!s.contains("gemini-sig") && !s.contains("signature_delta"));
        assert!(s.contains("thinking_delta") && s.contains("text_delta"));
        let s = out(
            &mut AnthropicWriter::for_producer("m", ModelFamily::Claude),
            &evs,
        );
        assert!(s.contains("gemini-sig"));
    }

    /// The `data:` JSON payloads of a written stream, in order.
    fn data(s: &str) -> Vec<Value> {
        s.lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str(d).ok())
            .collect()
    }

    fn kinds(vs: &[Value]) -> Vec<String> {
        vs.iter()
            .map(|v| {
                let ty = v["type"].as_str().unwrap_or_default();
                match v["delta"]["type"].as_str() {
                    Some(d) if ty == "content_block_delta" => format!("{}:{d}", v["index"]),
                    _ if ty.starts_with("content_block") => format!("{ty}:{}", v["index"]),
                    _ => ty.to_string(),
                }
            })
            .collect()
    }

    fn sig(s: &str) -> StreamEvent {
        StreamEvent::SignatureDelta {
            signature: s.into(),
        }
    }

    #[test]
    fn a_multi_chunk_signature_stays_on_one_thinking_block() {
        let s = out(
            &mut AnthropicWriter::for_producer("m", ModelFamily::Claude),
            &[
                StreamEvent::ThinkingDelta { text: "".into() },
                sig("AAA"),
                sig("BBB"),
                sig("CCC"),
                StreamEvent::Usage {
                    usage: Usage::default(),
                },
                StreamEvent::Stop {
                    reason: "max_tokens".into(),
                },
            ],
        );
        let vs = data(&s);
        assert_eq!(
            kinds(&vs),
            [
                "message_start",
                "content_block_start:0",
                "0:thinking_delta",
                "0:signature_delta",
                "0:signature_delta",
                "0:signature_delta",
                "content_block_stop:0",
                "message_delta",
                "message_stop",
            ]
        );
        let joined: String = vs
            .iter()
            .filter_map(|v| v["delta"]["signature"].as_str())
            .collect();
        assert_eq!(joined, "AAABBBCCC");
        assert_eq!(vs[7]["delta"]["stop_reason"], "max_tokens");
    }

    #[test]
    fn a_signed_thinking_block_closes_on_the_next_other_event() {
        // Thinking after a signature is a new block; text and tools close it.
        let s = out(
            &mut AnthropicWriter::for_producer("m", ModelFamily::Claude),
            &[
                StreamEvent::ThinkingDelta { text: "a".into() },
                sig("s1"),
                StreamEvent::ThinkingDelta { text: "b".into() },
                sig("s2"),
                StreamEvent::TextDelta { text: "hi".into() },
                StreamEvent::ThinkingDelta { text: "c".into() },
                sig("s3"),
                StreamEvent::ToolCallStart {
                    id: "t1".into(),
                    name: "f".into(),
                },
            ],
        );
        assert_eq!(
            kinds(&data(&s)),
            [
                "message_start",
                "content_block_start:0",
                "0:thinking_delta",
                "0:signature_delta",
                "content_block_stop:0",
                "content_block_start:1",
                "1:thinking_delta",
                "1:signature_delta",
                "content_block_stop:1",
                "content_block_start:2",
                "2:text_delta",
                "content_block_stop:2",
                "content_block_start:3",
                "3:thinking_delta",
                "3:signature_delta",
                "content_block_stop:3",
                "content_block_start:4",
                "content_block_stop:4",
                "message_delta",
                "message_stop",
            ]
        );
    }

    #[test]
    fn omitted_thinking_round_trips_through_the_writer() {
        // An omitted-thinking upstream stream: an empty thinking block whose
        // only payload is a (large) signature, cut at max_tokens.
        let big = "S".repeat(140 * 1024);
        let evs = decode_stream(&[
            json!({"type": "message_start", "message": {"id": "msg_1", "model": "m", "usage": {"input_tokens": 3, "output_tokens": 1}}}),
            start(json!({"type": "thinking", "thinking": ""})),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": big}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}, "usage": {"output_tokens": 32000}}),
            json!({"type": "message_stop"}),
        ]);
        assert!(evs.iter().any(StreamEvent::is_progress));
        let s = out(
            &mut AnthropicWriter::for_producer("m", ModelFamily::Claude),
            &evs,
        );
        let vs = data(&s);
        assert_eq!(
            vs.iter()
                .filter(|v| v["type"] == "content_block_start")
                .count(),
            1
        );
        assert!(vs.iter().any(|v| v["delta"]["signature"] == big.as_str()));
        let md = vs.iter().find(|v| v["type"] == "message_delta").unwrap();
        assert_eq!(md["delta"]["stop_reason"], "max_tokens");
        assert_eq!(md["usage"]["output_tokens"], 32000);
    }

    fn decode_stream(frames: &[Value]) -> Vec<StreamEvent> {
        let mut d = AnthropicDecoder::default();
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

    fn start(b: Value) -> Value {
        json!({"type": "content_block_start", "index": 0, "content_block": b})
    }

    #[test]
    fn non_empty_signatures_decode_with_a_progress_marker() {
        let sig = |s: &str| {
            decode_stream(&[
                json!({"type": "message_start", "message": {"id": "m"}}),
                start(json!({"type": "thinking", "thinking": ""})),
                json!({"type": "content_block_delta", "index": 0,
                    "delta": {"type": "signature_delta", "signature": s}}),
            ])
        };
        let evs = sig("EqQBCkgIBRAB");
        let at = evs
            .iter()
            .position(|e| matches!(e, StreamEvent::SignatureDelta { .. }))
            .unwrap();
        assert_eq!(evs[at - 1], StreamEvent::Progress, "{evs:?}");
        assert!(!sig("").iter().any(StreamEvent::is_progress));
        // Non-streaming: a signed thinking block, signed or not.
        let json_evs = |s: Option<&str>| {
            let mut b = json!({"type": "thinking", "thinking": ""});
            if let Some(s) = s {
                b["signature"] = json!(s);
            }
            decode_json(&json!({"id": "m", "content": [b], "stop_reason": "max_tokens"}))
        };
        let evs = json_evs(Some("EqQBCkgIBRAB"));
        assert!(evs.iter().any(StreamEvent::is_progress), "{evs:?}");
        assert!(evs.contains(&sig_ev("EqQBCkgIBRAB")));
        for s in [Some(""), None] {
            assert!(!json_evs(s).iter().any(StreamEvent::is_progress), "{s:?}");
        }
    }

    fn sig_ev(s: &str) -> StreamEvent {
        StreamEvent::SignatureDelta {
            signature: s.into(),
        }
    }

    #[test]
    fn a_decoded_multi_chunk_signature_stays_on_one_block() {
        let evs = decode_stream(&[
            json!({"type": "message_start", "message": {"id": "m", "usage": {"input_tokens": 3}}}),
            start(json!({"type": "thinking", "thinking": ""})),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "AAA"}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "BBB"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"},
                "usage": {"output_tokens": 32000}}),
        ]);
        // Each chunk comes with its own progress marker; the empty thinking
        // delta (the model is reasoning) comes with a keepalive.
        assert_eq!(
            evs.iter()
                .filter(|e| matches!(e, StreamEvent::Progress))
                .count(),
            2
        );
        assert_eq!(
            evs.iter()
                .filter(|e| matches!(e, StreamEvent::Keepalive))
                .count(),
            1
        );
        let s = out(
            &mut AnthropicWriter::for_producer("m", ModelFamily::Claude),
            &evs,
        );
        let vs = data(&s);
        assert_eq!(
            kinds(&vs),
            [
                "message_start",
                "content_block_start:0",
                "0:thinking_delta",
                "0:signature_delta",
                "0:signature_delta",
                "content_block_stop:0",
                "message_delta",
                "message_stop",
            ]
        );
    }

    #[test]
    fn opaque_blocks_are_progress_when_they_hold_something() {
        let output = [
            json!({"type": "redacted_thinking", "data": "EmwKAhgBEgy"}),
            json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {}}),
            json!({"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1",
                "content": [{"type": "web_search_result", "url": "https://example.com"}]}),
            json!({"type": "mcp_tool_use", "id": "mcptoolu_1", "name": "f", "server_name": "s"}),
            json!({"type": "mcp_tool_result", "tool_use_id": "mcptoolu_1", "content": []}),
            json!({"type": "code_execution_tool_result", "tool_use_id": "t", "content": {}}),
            json!({"type": "bash_code_execution_tool_result", "tool_use_id": "t"}),
            json!({"type": "text_editor_code_execution_tool_result", "tool_use_id": "t"}),
            json!({"type": "compaction", "content": "summary"}),
            json!({"type": "web_fetch_tool_result", "tool_use_id": "srvtoolu_2",
                "content": {"type": "web_fetch_result", "url": "https://example.com"}}),
            json!({"type": "tool_search_tool_result", "tool_use_id": "srvtoolu_3",
                "content": {"type": "tool_search_tool_search_result", "tool_references": []}}),
        ];
        for b in output {
            assert_eq!(
                decode_stream(&[start(b.clone())]),
                vec![StreamEvent::Progress],
                "{b}"
            );
            let evs = decode_json(&json!({"id": "m", "content": [b.clone()],
                "stop_reason": "end_turn"}));
            assert!(evs.contains(&StreamEvent::Progress), "{b}: {evs:?}");
        }
    }

    #[test]
    fn empty_opaque_blocks_and_content_free_turns_are_not_progress() {
        for b in [
            json!({"type": "redacted_thinking", "data": ""}),
            json!({"type": "redacted_thinking"}),
            json!({"type": "compaction"}),
            json!({"type": "compaction", "content": ""}),
            json!({"type": "server_tool_use", "input": {}}),
            json!({"type": "some_future_block", "data": "x"}),
            json!({"type": "text", "text": ""}),
        ] {
            assert!(
                !decode_stream(&[start(b.clone())])
                    .iter()
                    .any(StreamEvent::is_progress),
                "{b}"
            );
            let evs = decode_json(&json!({"id": "m", "content": [b.clone()],
                "stop_reason": "end_turn", "usage": {"output_tokens": 0}}));
            assert!(!evs.iter().any(StreamEvent::is_progress), "{b}: {evs:?}");
        }
        let turn = decode_stream(&[
            json!({"type": "message_start", "message": {"id": "m", "usage": {"input_tokens": 3}}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 0}}),
            json!({"type": "message_stop"}),
        ]);
        assert!(!turn.iter().any(StreamEvent::is_progress), "{turn:?}");
    }

    #[test]
    fn compaction_deltas_with_content_are_progress() {
        let delta = |c: &str| {
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "compaction_delta", "content": c}})
        };
        assert_eq!(decode_stream(&[delta("sum")]), vec![StreamEvent::Progress]);
        assert!(decode_stream(&[delta("")]).is_empty());
    }

    /// Claude 5.6 thinks before any summary: meanwhile it sends an empty
    /// `thinking_delta` about once a second (`estimated_tokens` only under
    /// a beta). Any delta into an open thinking block is progress (a
    /// keepalive, not output); an empty one outside any is not.
    #[test]
    fn thinking_keepalives_are_progress() {
        let start = json!({"type": "message_start", "message": {"id": "m"}});
        let block = json!({"type": "content_block_start", "index": 0,
                           "content_block": {"type": "thinking", "thinking": ""}});
        let bare = json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": ""}});
        let evs = decode_stream(&[block.clone(), bare.clone()]);
        assert_eq!(
            evs,
            vec![
                StreamEvent::Keepalive,
                StreamEvent::ThinkingDelta { text: "".into() }
            ]
        );
        assert!(evs.iter().any(StreamEvent::is_progress), "{evs:?}");
        assert!(!evs.iter().any(StreamEvent::is_output), "{evs:?}");
        // With the beta's `estimated_tokens` (any value) too.
        for n in [0, 1200] {
            let counted = json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "", "estimated_tokens": n}});
            let evs = decode_stream(&[start.clone(), block.clone(), counted]);
            assert!(evs.contains(&StreamEvent::Keepalive), "{evs:?}");
            assert!(!evs.contains(&StreamEvent::Progress), "{evs:?}");
            assert!(!evs.iter().any(StreamEvent::is_output), "{evs:?}");
        }
        // Real thinking text into the open block is output.
        let said = json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "Let me see"}});
        let evs = decode_stream(&[block.clone(), said]);
        assert!(evs.iter().any(StreamEvent::is_output), "{evs:?}");
        // No open thinking block (never started, or stopped): no progress.
        let evs = decode_stream(&[start.clone(), bare.clone()]);
        assert!(!evs.iter().any(StreamEvent::is_progress), "{evs:?}");
        let stop = json!({"type": "content_block_stop", "index": 0});
        let evs = decode_stream(&[start.clone(), block.clone(), stop, bare]);
        assert!(!evs.iter().any(StreamEvent::is_progress), "{evs:?}");
        // A `redacted_thinking` block carrying `estimated_tokens` parses, and
        // what streams into it is progress.
        let redacted = json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "redacted_thinking", "data": "", "estimated_tokens": 40}});
        let into = json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "thinking_delta", "thinking": ""}});
        let evs = decode_stream(&[start.clone(), redacted.clone()]);
        assert!(!evs.iter().any(StreamEvent::is_progress), "{evs:?}");
        let evs = decode_stream(&[start.clone(), redacted, into]);
        assert!(evs.contains(&StreamEvent::Keepalive), "{evs:?}");
        // Redacted thinking with data is real output, still `Progress`.
        let evs = decode_stream(&[json!({"type": "content_block_start", "index": 2,
                "content_block": {"type": "redacted_thinking", "data": "EmwKAhgB"}})]);
        assert_eq!(evs, vec![StreamEvent::Progress]);
        // A non-empty signature into an open thinking block is still
        // `Progress` (real output), never a keepalive.
        let evs = decode_stream(&[
            block.clone(),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "EqQB"}}),
        ]);
        assert_eq!(evs, vec![StreamEvent::Progress, sig_ev("EqQB")]);
        // The rest of the stream decodes as before.
        let sig = json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "signature_delta", "signature": "s"}});
        let evs = decode_stream(&[start, sig]);
        assert!(evs.contains(&StreamEvent::SignatureDelta {
            signature: "s".into()
        }));
    }

    #[test]
    fn refusal_stop_is_progress_in_stream_and_json() {
        let evs = decode_stream(&[
            json!({"type": "message_start", "message": {"id": "m"}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "refusal"}}),
        ]);
        assert!(evs.iter().any(StreamEvent::is_progress), "{evs:?}");
        let evs = decode_json(&json!({"id": "m", "content": [], "stop_reason": "refusal"}));
        assert!(evs.iter().any(StreamEvent::is_progress), "{evs:?}");
    }
}

#[cfg(test)]
mod max_tokens_tests {
    use super::*;

    /// The builder, for requests with no media (never unmapped).
    fn build_request(req: &CanonicalRequest, upstream_model: &str) -> Value {
        super::build_request(req, upstream_model).expect("no media")
    }

    #[test]
    fn default_max_tokens_follow_the_model() {
        let legacy = (4_096, Some(4_096));
        let c35 = (8_192, Some(8_192));
        let opus40 = (32_000, Some(32_000));
        let modern = (32_000, Some(64_000));
        let claude5 = (32_000, Some(128_000));
        let unknown = (8_192, None);
        let cases = [
            ("claude-2", legacy),
            ("claude-2.1", legacy),
            ("claude-instant-1.2", legacy),
            ("anthropic.claude-v2:1", legacy),
            ("claude-3-opus-20240229", legacy),
            ("claude-3-sonnet-20240229", legacy),
            ("claude-3-haiku-20240307", legacy),
            ("claude-3-5-sonnet-20241022", c35),
            ("claude-3-5-haiku-latest", c35),
            ("claude-3.5-sonnet", c35),
            ("claude-3-7-sonnet-20250219", modern),
            ("claude-3.7-sonnet", modern),
            ("claude-opus-4", opus40),
            ("claude-opus-4-0", opus40),
            ("claude-opus-4-1", opus40),
            ("claude-opus-4-20250514", opus40),
            ("claude-opus-4-1-20250805", opus40),
            ("claude-4-opus", opus40),
            ("claude-4.1-opus", opus40),
            ("claude-opus-4@20250514", opus40),
            ("us.anthropic.claude-opus-4-20250514-v1:0", opus40),
            ("claude-sonnet-4-20250514", modern),
            ("claude-sonnet-4", modern),
            ("claude-haiku-4-5", modern),
            ("claude-opus-4-5", modern),
            ("claude-opus-4-6", modern),
            ("claude-opus-4-7", modern),
            ("claude-opus-5-5", claude5),
            ("claude-sonnet-5-5", claude5),
            ("claude-fable-5-1", claude5),
            ("claude-mythos-5", claude5),
            ("claude-opus-5-6", claude5),
            ("claude-sonnet-5-6", claude5),
            ("claude-opus-5", claude5),
            ("claude-sonnet-5", claude5),
            ("claude-haiku-5-5", claude5),
            ("claude-fable-5-2", claude5),
            ("anthropic/claude-opus-5.6", claude5),
            ("us.anthropic.claude-sonnet-5-6-v1:0", claude5),
            ("claude-opus-4-8", modern),
            ("claude-mythos-preview", modern),
            ("claude-fable", modern),
            ("anthropic/claude-opus-4-6", modern),
            ("  Claude-Opus-4-6[1m] ", modern),
            ("us.anthropic.claude-sonnet-4-5-20250929-v1:0", modern),
            ("glm-5", unknown),
            ("deepseek-chat", unknown),
            ("minimax-m2", unknown),
            ("claude-custom", unknown),
            ("", unknown),
        ];
        for (model, want) in cases {
            assert_eq!(default_max_tokens_for_model(model), want, "{model}");
        }
    }

    #[test]
    fn thinking_mode_follows_the_model() {
        use ThinkingMode::{Adaptive, Budget, Unsupported};
        // Claude 4.6: no `xhigh`, thinking off unless asked for.
        let c46 = Adaptive {
            supports_xhigh: false,
            thinks_by_default: false,
        };
        // Claude 4.7 / 4.8: `xhigh`, thinking off unless asked for.
        let c47 = Adaptive {
            supports_xhigh: true,
            thinks_by_default: false,
        };
        // Mythos Preview: no `xhigh`, always thinks.
        let preview = Adaptive {
            supports_xhigh: false,
            thinks_by_default: true,
        };
        // Claude 5.x, Fable, Mythos 5.x: `xhigh`, thinks by default.
        let adaptive = Adaptive {
            supports_xhigh: true,
            thinks_by_default: true,
        };
        let cases = [
            ("claude-opus-4-6", c46),
            ("claude-sonnet-4-6", c46),
            ("claude-opus-4-6[1m]", c46),
            ("anthropic/claude-sonnet-4.6", c46),
            ("claude-mythos-preview", preview),
            ("claude-opus-4-7", c47),
            ("claude-opus-4-8", c47),
            ("claude-opus-4-10", c47),
            ("claude-fable", adaptive),
            ("claude-fable-latest", adaptive),
            ("claude-opus-5", adaptive),
            ("claude-opus-5-5", adaptive),
            ("claude-sonnet-5-5", adaptive),
            ("claude-haiku-5-5", adaptive),
            ("claude-fable-5-1", adaptive),
            ("claude-mythos-5", adaptive),
            ("us.anthropic.claude-opus-5-5-v1:0", adaptive),
            ("global.anthropic.claude-sonnet-5-5-v1:0", adaptive),
            ("claude-opus-5-5@20261001", adaptive),
            ("anthropic/claude-opus-5-5:thinking", adaptive),
            ("claude-opus-4-5", Budget),
            ("claude-sonnet-4-5", Budget),
            ("claude-haiku-4-5-20251001", Budget),
            ("us.anthropic.claude-sonnet-4-5-20250929-v1:0", Budget),
            ("claude-sonnet-4-5@20250929", Budget),
            ("claude-3-7-sonnet-20250219", Budget),
            ("claude-sonnet-4-20250514", Budget),
            ("claude-opus-4", Budget),
            ("claude-opus-4-1", Budget),
            ("claude-4.1-opus", Budget),
            ("glm-5", Budget),
            ("deepseek-chat", Budget),
            ("claude-custom", Budget),
            ("claude-3-5-sonnet-20241022", Unsupported),
            ("claude-3.5-haiku", Unsupported),
            ("claude-3-opus-20240229", Unsupported),
            ("claude-3-haiku", Unsupported),
            ("claude-2.1", Unsupported),
            ("anthropic.claude-v2:1", Unsupported),
            ("claude-instant-1.2", Unsupported),
        ];
        for (model, want) in cases {
            assert_eq!(thinking_mode(model), want, "{model}");
        }
    }

    fn req(max_tokens: Option<u64>, thinking: Option<Value>) -> CanonicalRequest {
        CanonicalRequest {
            model: "m".into(),
            messages: vec![CanonMessage {
                role: Role::User,
                content: vec![ContentPart::Text { text: "q".into() }],
            }],
            max_tokens,
            thinking,
            stream: true,
            ..Default::default()
        }
    }

    fn effort(e: &str) -> Option<Value> {
        Some(json!({ "effort": e }))
    }

    fn limits(r: &CanonicalRequest, model: &str) -> (Value, Value) {
        let v = build_request(r, model);
        (
            v["max_tokens"].clone(),
            v["thinking"]["budget_tokens"].clone(),
        )
    }

    /// `(max_tokens, thinking, output_config)` of an adaptive-model request.
    fn adaptive(r: &CanonicalRequest, model: &str) -> (Value, Value, Value) {
        let v = build_request(r, model);
        assert!(
            v.pointer("/thinking/budget_tokens").is_none(),
            "{model}: {v}"
        );
        (
            v["max_tokens"].clone(),
            v.get("thinking").cloned().unwrap_or(Value::Null),
            v.get("output_config").cloned().unwrap_or(Value::Null),
        )
    }

    #[test]
    fn claude_5_defaults_grow_to_the_128k_output_limit() {
        for model in ["claude-opus-5-6", "claude-sonnet-5-6", "claude-opus-5-5"] {
            // `none` on a model that thinks anyway is the low effort.
            for (e, want_max, want_effort) in [
                ("none", 32_000, "low"),
                ("medium", 32_000, "medium"),
                ("xhigh", 64_000, "xhigh"),
                ("max", 128_000, "max"),
            ] {
                let v = build_request(&req(None, effort(e)), model);
                assert_eq!(v["max_tokens"], want_max, "{model} {e}: {v}");
                assert_eq!(v["output_config"]["effort"], want_effort, "{model} {e}");
                assert!(
                    v.pointer("/thinking/type").is_none_or(|t| t == "adaptive"),
                    "{model} {e}: {v}"
                );
            }
            // No thinking asked for: the base default.
            assert_eq!(build_request(&req(None, None), model)["max_tokens"], 32_000);
            // A client cap is kept, even above the limit.
            let v = build_request(&req(Some(200_000), effort("max")), model);
            assert_eq!(v["max_tokens"], 200_000, "{model}");
        }
        // Claude 4.8 stays on the 64K limit.
        assert_eq!(
            default_max_tokens_for_model("claude-opus-4-8"),
            (32_000, Some(64_000))
        );
        for (e, want) in [("medium", 32_000), ("xhigh", 40_192), ("max", 40_192)] {
            let v = build_request(&req(None, effort(e)), "claude-opus-4-8");
            assert_eq!(v["max_tokens"], want, "4.8 {e}");
        }
        // Budget-thinking math is unchanged.
        assert_eq!(
            limits(
                &req(None, Some(json!({"budget_tokens": 60_000}))),
                "claude-sonnet-4-5"
            ),
            (json!(64_000), json!(60_000))
        );
    }

    /// Claude 5.5 / 5.6 reject `thinking: disabled`, `between_tools` and
    /// `budget_tokens`: no translated request ever carries one, whatever
    /// the client asked for, and a tool turn that lost its thinking keeps
    /// the effort alone.
    #[test]
    fn always_thinking_models_never_get_disabled_thinking_or_a_budget() {
        let forbidden = |v: &Value| {
            let t = v.to_string();
            t.contains("disabled") || t.contains("budget_tokens") || t.contains("between_tools")
        };
        let asks = [
            None,
            effort("none"),
            effort("low"),
            effort("max"),
            Some(json!({"budget_tokens": 9_000})),
            Some(json!({"budget_tokens": 0})),
            Some(json!({"adaptive": true})),
            Some(json!({"budget_tokens": 9_000, "effort": "high"})),
        ];
        for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
            for t in &asks {
                let v = build_request(&req(None, t.clone()), model);
                assert!(!forbidden(&v), "{model} {t:?}: {v}");
                assert!(
                    v.get("thinking").is_none() || v["thinking"]["type"] == "adaptive",
                    "{model} {t:?}: {v}"
                );
            }
            // `none` is the lowest effort, never thinking turned off.
            let v = build_request(&req(None, effort("none")), model);
            assert!(v.get("thinking").is_none(), "{v}");
            assert_eq!(v["output_config"], json!({"effort": "low"}));
            // An Anthropic client's `disabled` sends no thinking at all.
            let mut r = super::super::parse_request(
                ApiDialect::AnthropicMessages,
                &json!({"model": model, "max_tokens": 100,
                        "thinking": {"type": "disabled"},
                        "messages": [{"role": "user", "content": "q"}]}),
            )
            .unwrap();
            r.origin = Some(ApiDialect::AnthropicMessages);
            let v = build_request(&r, model);
            assert!(
                !forbidden(&v) && v.get("thinking").is_none(),
                "{model}: {v}"
            );
            // A tool turn whose thinking was stripped: adaptive and its effort.
            for t in [effort("high"), Some(json!({"budget_tokens": 9_000}))] {
                let mut r = req(None, t.clone());
                r.messages.push(CanonMessage {
                    role: Role::Assistant,
                    content: vec![ContentPart::ToolUse {
                        id: "t1".into(),
                        name: "f".into(),
                        input: json!({}),
                        signature: None,
                    }],
                });
                r.messages.push(CanonMessage {
                    role: Role::User,
                    content: vec![ContentPart::ToolResult {
                        tool_use_id: "t1".into(),
                        content: "ok".into(),
                        is_error: false,
                    }],
                });
                let v = build_request(&r, model);
                assert_eq!(
                    v["thinking"],
                    json!({"type": "adaptive"}),
                    "{model} {t:?}: {v}"
                );
                assert!(
                    v["output_config"]["effort"].is_string(),
                    "{model} {t:?}: {v}"
                );
                assert!(!forbidden(&v), "{model} {t:?}: {v}");
            }
        }
    }

    #[test]
    fn passthrough_thinking_is_made_acceptable_to_always_thinking_models() {
        let run = |model: &str, body: Value| {
            let mut b = body;
            let changed = normalize_passthrough_thinking(&mut b, model);
            (changed, b)
        };
        let disabled = |effort: Option<&str>| {
            let mut b = json!({"thinking": {"type": "disabled"}});
            if let Some(e) = effort {
                b["output_config"] = json!({"effort": e});
            }
            b
        };
        // `disabled`: removed only where the model refuses it, the client's
        // effort kept.
        for (model, effort, removed) in [
            ("claude-opus-5-6", None, true),
            ("claude-sonnet-5-6", Some("low"), true),
            ("claude-opus-5-5", None, true),
            ("claude-sonnet-5-5", Some("low"), true),
            ("claude-fable-5-2", None, true),
            ("claude-mythos-5", None, true),
            ("claude-opus-5", Some("high"), false),
            ("claude-opus-5", None, false),
            ("claude-opus-5", Some("xhigh"), true),
            ("claude-opus-5", Some("max"), true),
            ("claude-haiku-5-5", Some("medium"), false),
            ("claude-haiku-5-5", Some("max"), true),
            ("claude-sonnet-5", Some("max"), false),
            ("claude-sonnet-5", None, false),
        ] {
            let (c, b) = run(model, disabled(effort));
            assert_eq!(c, removed, "{model} {effort:?}");
            assert_eq!(
                b.get("thinking").is_none(),
                removed,
                "{model} {effort:?}: {b}"
            );
            if let Some(e) = effort {
                assert_eq!(b["output_config"]["effort"], e, "{model}");
            }
        }
        // `between_tools`: Sonnet 5.5 at `high` or lower only.
        let between = |effort: &str| json!({"thinking": {"type": "between_tools"}, "output_config": {"effort": effort}});
        for (model, effort, kept) in [
            ("claude-sonnet-5-5", "high", true),
            ("claude-sonnet-5-5", "low", true),
            ("claude-sonnet-5-5", "max", false),
            ("claude-sonnet-5-6", "low", false),
            ("claude-opus-5-6", "low", false),
            ("claude-opus-5-5", "high", false),
        ] {
            let (c, b) = run(model, between(effort));
            assert_eq!(c, !kept, "{model} {effort}");
            assert_eq!(b.get("thinking").is_some(), kept, "{model} {effort}: {b}");
            assert_eq!(b["output_config"]["effort"], effort);
        }
        for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
            // A budget becomes adaptive thinking at the budget's effort,
            // keeping `display` and `block_binding`.
            let (c, b) = run(
                model,
                json!({"thinking": {"type": "enabled", "budget_tokens": 16_000,
                       "display": "summarized",
                       "block_binding": {"prefix_mismatch_behavior": "drop_block"}}}),
            );
            assert!(c);
            assert_eq!(
                b,
                json!({"thinking": {"type": "adaptive", "display": "summarized",
                        "block_binding": {"prefix_mismatch_behavior": "drop_block"}},
                       "output_config": {"effort": "high"}}),
                "{model}"
            );
            let (_, b) = run(
                model,
                json!({"thinking": {"type": "enabled", "budget_tokens": 1_024}}),
            );
            assert_eq!(b["output_config"], json!({"effort": "low"}));
            // ... keeping an effort (and other keys) the client sent.
            let (_, b) = run(
                model,
                json!({"thinking": {"type": "enabled", "budget_tokens": 16_000},
                       "output_config": {"effort": "max", "format": {"type": "json_schema"}}}),
            );
            assert_eq!(
                b,
                json!({"thinking": {"type": "adaptive"},
                       "output_config": {"effort": "max", "format": {"type": "json_schema"}}})
            );
            // An adaptive one loses a budget, nothing else.
            let (c, b) = run(
                model,
                json!({"thinking": {"type": "adaptive", "budget_tokens": 5_000,
                                    "display": "summarized"}}),
            );
            assert!(c);
            assert_eq!(
                b,
                json!({"thinking": {"type": "adaptive", "display": "summarized"}})
            );
            // Already fine, or a type the router does not know: untouched.
            for ok in [
                json!({"thinking": {"type": "adaptive", "display": "omitted"},
                       "output_config": {"effort": "high"}}),
                json!({"thinking": {"type": "adaptive", "display": "titles"}}),
                json!({"thinking": {"type": "future_type"}}),
                json!({"max_tokens": 5}),
            ] {
                assert_eq!(run(model, ok.clone()), (false, ok), "{model}");
            }
        }
        // Mythos Preview keeps a budget.
        let budget = json!({"thinking": {"type": "enabled", "budget_tokens": 9_000}});
        assert_eq!(
            run("claude-mythos-preview", budget.clone()),
            (false, budget)
        );
        // Models that may have thinking off keep the client's thinking.
        for model in ["claude-opus-4-6", "claude-sonnet-4-5", "glm-5"] {
            for t in [
                json!({"type": "disabled"}),
                json!({"type": "enabled", "budget_tokens": 9_000}),
                json!({"type": "between_tools"}),
            ] {
                let mut b = json!({"thinking": t.clone()});
                assert!(!normalize_passthrough_thinking(&mut b, model), "{model}");
                assert_eq!(b, json!({"thinking": t}));
            }
        }
    }

    #[test]
    fn explicit_max_tokens_is_kept_with_its_budget() {
        for stream in [true, false] {
            let mut r = req(Some(1_000), effort("xhigh"));
            r.stream = stream;
            assert_eq!(limits(&r, "claude-opus-4-1"), (json!(1_000), json!(32_000)));
            let mut r = req(Some(100_000), None);
            r.stream = stream;
            assert_eq!(build_request(&r, "claude-3-haiku")["max_tokens"], 100_000);
            assert!(
                build_request(&r, "claude-3-haiku")
                    .get("thinking")
                    .is_none()
            );
            // An explicit cap keeps the client's budget, even below the floor.
            let mut r = req(Some(8_000), effort("minimal"));
            r.stream = stream;
            assert_eq!(limits(&r, "claude-sonnet-4-5"), (json!(8_000), json!(512)));
            // Adaptive models keep an explicit cap too, at any effort.
            let mut r = req(Some(1_000), effort("max"));
            r.stream = stream;
            assert_eq!(adaptive(&r, "claude-opus-5-5").0, json!(1_000));
        }
    }

    #[test]
    fn omitted_max_tokens_fits_the_thinking_budget() {
        // Translated requests always stream upstream: no non-streaming
        // ceiling, whatever the client asked for.
        for stream in [true, false] {
            let mut none = req(None, None);
            none.stream = stream;
            assert_eq!(
                build_request(&none, "claude-opus-5-5")["max_tokens"],
                32_000
            );
            assert_eq!(
                build_request(&none, "claude-3-5-sonnet")["max_tokens"],
                8_192
            );
            assert_eq!(build_request(&none, "glm-5")["max_tokens"], 8_192);
            assert!(
                build_request(&none, "claude-opus-5-5")
                    .get("thinking")
                    .is_none()
            );

            let mut high = req(None, effort("high"));
            high.stream = stream;
            let mut xhigh = req(None, effort("xhigh"));
            xhigh.stream = stream;
            assert_eq!(
                limits(&high, "claude-sonnet-4-5"),
                (json!(32_000), json!(16_000))
            );
            assert_eq!(
                limits(&xhigh, "claude-sonnet-4-5"),
                (json!(40_192), json!(32_000))
            );
            assert_eq!(
                limits(&xhigh, "claude-opus-4-1"),
                (json!(32_000), json!(30_976))
            );
            assert_eq!(limits(&high, "glm-5"), (json!(24_192), json!(16_000)));
            let mut raw = req(None, Some(json!({"budget_tokens": 60_000})));
            raw.stream = stream;
            assert_eq!(
                limits(&raw, "claude-sonnet-4-5"),
                (json!(64_000), json!(60_000))
            );
        }
    }

    #[test]
    fn models_without_extended_thinking_get_no_thinking() {
        for model in [
            "claude-3-5-sonnet",
            "claude-3-haiku",
            "claude-2.1",
            "claude-instant-1.2",
        ] {
            for t in [
                effort("high"),
                Some(json!({"budget_tokens": 2_048})),
                Some(json!({"adaptive": true})),
            ] {
                let v = build_request(&req(None, t), model);
                assert!(v.get("thinking").is_none(), "{model}: {v}");
                assert!(v.get("output_config").is_none(), "{model}: {v}");
                let (base, _) = default_max_tokens_for_model(model);
                assert_eq!(v["max_tokens"], base, "{model}");
            }
            let v = build_request(&req(Some(1_234), effort("high")), model);
            assert_eq!(v["max_tokens"], 1_234, "{model}");
        }
    }

    #[test]
    fn adaptive_models_get_adaptive_thinking_and_an_effort() {
        let ty = json!({"type": "adaptive"});
        let cases = [
            ("minimal", "low"),
            ("low", "low"),
            ("medium", "medium"),
            ("high", "high"),
            ("xhigh", "xhigh"),
            ("max", "max"),
            ("bogus", "medium"),
            (" High ", "high"),
        ];
        for model in [
            "claude-opus-5-6",
            "claude-sonnet-5-6",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-opus-4-7",
            "claude-opus-4-8",
            "claude-fable-5-1",
        ] {
            // 128K-output models give `xhigh` 64K and `max` the whole limit.
            let claude5 = model.contains("-5-");
            for (from, to) in cases {
                let (m, t, oc) = adaptive(&req(None, effort(from)), model);
                assert_eq!(t, ty, "{model} {from}");
                assert_eq!(oc, json!({"effort": to}), "{model} {from}");
                let want = match to {
                    "xhigh" if claude5 => 64_000,
                    "max" if claude5 => 128_000,
                    "xhigh" | "max" => 40_192,
                    _ => 32_000,
                };
                assert_eq!(m, json!(want), "{model} {from}");
            }
        }
        // 4.6 and Mythos Preview reject `xhigh`: it becomes `high`.
        for model in [
            "claude-opus-4-6",
            "claude-sonnet-4-6",
            "claude-mythos-preview",
        ] {
            let (m, t, oc) = adaptive(&req(None, effort("xhigh")), model);
            assert_eq!(
                (m, t, oc),
                (json!(32_000), ty.clone(), json!({"effort": "high"})),
                "{model}"
            );
            let (m, _, oc) = adaptive(&req(None, effort("max")), model);
            assert_eq!(
                (m, oc),
                (json!(40_192), json!({"effort": "max"})),
                "{model}"
            );
        }
    }

    #[test]
    fn adaptive_models_map_budgets_and_honour_none() {
        // A legacy budget maps to an effort; `minimal` is not an Anthropic one.
        for (b, e) in [
            (0, "low"),
            (512, "low"),
            (4_096, "low"),
            (8_000, "medium"),
            (20_000, "high"),
        ] {
            let r = req(None, Some(json!({"budget_tokens": b})));
            let (m, t, oc) = adaptive(&r, "claude-opus-5-5");
            assert_eq!(
                (m, t, oc),
                (
                    json!(32_000),
                    json!({"type": "adaptive"}),
                    json!({"effort": e})
                ),
                "{b}"
            );
        }
        // Plain adaptive leaves the effort to the model.
        let r = req(None, Some(json!({"adaptive": true, "display": "omitted"})));
        let (m, t, oc) = adaptive(&r, "claude-opus-5-5");
        assert_eq!(
            (m, t, oc),
            (
                json!(32_000),
                json!({"type": "adaptive", "display": "omitted"}),
                Value::Null
            )
        );
        // `none` turns thinking off where leaving it out does ...
        for model in [
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-sonnet-4-5",
            "glm-5",
        ] {
            for e in ["none", "NONE", " none"] {
                let v = build_request(&req(None, effort(e)), model);
                assert!(v.get("thinking").is_none(), "{model} {e}: {v}");
                assert!(v.get("output_config").is_none(), "{model} {e}: {v}");
                assert_eq!(v["max_tokens"], default_max_tokens(model), "{model} {e}");
            }
        }
        // ... and turns it down to the lowest effort on models that think
        // by default, where leaving it out would think at their default.
        for model in [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-mythos-preview",
            "claude-fable",
        ] {
            for e in ["none", "NONE", " none"] {
                let v = build_request(&req(None, effort(e)), model);
                assert!(v.get("thinking").is_none(), "{model} {e}: {v}");
                assert_eq!(v["output_config"], json!({"effort": "low"}), "{model} {e}");
                assert_eq!(v["max_tokens"], 32_000, "{model} {e}");
            }
            // A client's cap is kept.
            let v = build_request(&req(Some(1_234), effort("none")), model);
            assert_eq!(v["max_tokens"], 1_234, "{model}");
        }
        // An Anthropic client's other `output_config` keys travel with it.
        let mut r = req(None, effort("none"));
        r.origin = Some(ApiDialect::AnthropicMessages);
        r.extra.insert(
            "output_config".into(),
            json!({"format": {"type": "json_schema"}}),
        );
        let v = build_request(&r, "claude-opus-5-5");
        assert!(v.get("thinking").is_none(), "{v}");
        assert_eq!(
            v["output_config"],
            json!({"effort": "low", "format": {"type": "json_schema"}})
        );
    }

    #[test]
    fn a_stripped_tool_turn_keeps_only_an_effort_where_the_model_thinks_anyway() {
        let mut r = req(None, effort("xhigh"));
        r.messages.push(CanonMessage {
            role: Role::Assistant,
            content: vec![ContentPart::ToolUse {
                id: "t1".into(),
                name: "f".into(),
                input: json!({}),
                signature: None,
            }],
        });
        r.messages.push(CanonMessage {
            role: Role::User,
            content: vec![ContentPart::ToolResult {
                tool_use_id: "t1".into(),
                content: "ok".into(),
                is_error: false,
            }],
        });
        // Claude 5.x thinks anyway: its thinking and `xhigh` stay, with the
        // room an `xhigh` default gets.
        let v = build_request(&r, "claude-opus-5-5");
        assert_eq!(v["thinking"], json!({"type": "adaptive"}), "{v}");
        assert_eq!(v["output_config"], json!({"effort": "xhigh"}), "{v}");
        assert_eq!(v["max_tokens"], 64_000);
        // ... and so does a `display` it asked for.
        let mut shown = r.clone();
        shown.thinking = Some(json!({"adaptive": true, "effort": "high", "display": "summarized"}));
        let v = build_request(&shown, "claude-opus-5-6");
        assert_eq!(
            v["thinking"],
            json!({"type": "adaptive", "display": "summarized"}),
            "{v}"
        );
        assert_eq!(v["output_config"], json!({"effort": "high"}), "{v}");
        // Budget and 4.6/4.7 adaptive models send neither.
        for model in ["claude-sonnet-4-5", "claude-opus-4-7", "claude-opus-4-6"] {
            let v = build_request(&r, model);
            assert!(v.get("thinking").is_none(), "{model}: {v}");
            assert!(v.get("output_config").is_none(), "{model}: {v}");
            assert_eq!(v["max_tokens"], 32_000, "{model}");
        }
        // Adaptive with no effort of its own stays as asked on 5.x.
        r.thinking = Some(json!({"adaptive": true}));
        let v = build_request(&r, "claude-opus-5-5");
        assert_eq!(v["thinking"], json!({"type": "adaptive"}), "{v}");
        assert!(v.get("output_config").is_none(), "{v}");
        // A client cap is kept.
        let mut capped = r.clone();
        capped.thinking = effort("max");
        capped.max_tokens = Some(5_000);
        let v = build_request(&capped, "claude-opus-5-5");
        assert_eq!(
            (&v["max_tokens"], &v["output_config"]),
            (&json!(5_000), &json!({"effort": "max"}))
        );
        // `none` sends no `thinking`, so on a model that thinks by default its
        // effort-only `low` survives the stripped turn.
        r.thinking = effort("none");
        let v = build_request(&r, "claude-opus-5-5");
        assert!(v.get("thinking").is_none(), "{v}");
        assert_eq!(v["output_config"], json!({"effort": "low"}), "{v}");
        assert_eq!(v["max_tokens"], 32_000);
        // A model that does not think by default still sends nothing.
        let v = build_request(&r, "claude-opus-4-7");
        assert!(v.get("thinking").is_none(), "{v}");
        assert!(v.get("output_config").is_none(), "{v}");
    }

    #[test]
    fn claude_5_keeps_low_effort_across_a_stripped_tool_turn() {
        // An unsigned (foreign) thinking block is stripped, leaving a tool
        // turn with no leading thinking.
        let mut r = req(None, effort("none"));
        r.messages.push(CanonMessage {
            role: Role::Assistant,
            content: vec![
                ContentPart::Thinking {
                    text: "hm".into(),
                    signature: None,
                },
                ContentPart::ToolUse {
                    id: "t1".into(),
                    name: "f".into(),
                    input: json!({}),
                    signature: None,
                },
            ],
        });
        r.messages.push(CanonMessage {
            role: Role::User,
            content: vec![ContentPart::ToolResult {
                tool_use_id: "t1".into(),
                content: "ok".into(),
                is_error: false,
            }],
        });
        for model in [
            "claude-opus-5-5",
            "claude-sonnet-5",
            "claude-fable",
            "claude-mythos",
        ] {
            let v = build_request(&r, model);
            assert_eq!(
                v["messages"][1]["content"][0]["type"], "tool_use",
                "{model}"
            );
            assert!(v.get("thinking").is_none(), "{model}: {v}");
            assert_eq!(v["output_config"]["effort"], "low", "{model}: {v}");
            assert_eq!(v["max_tokens"], 32_000, "{model}");
        }
        // An explicit effort on the same turn keeps its adaptive thinking
        // (the model thinks anyway) and its effort.
        for e in ["low", "medium", "high"] {
            r.thinking = effort(e);
            let v = build_request(&r, "claude-opus-5-5");
            assert_eq!(v["thinking"], json!({"type": "adaptive"}), "{e}: {v}");
            assert_eq!(v["output_config"], json!({"effort": e}), "{v}");
        }
    }

    #[test]
    fn anthropic_clients_keep_adaptive_thinking_and_output_config() {
        let parse = |body: Value| parse_request(&body).unwrap();
        let base = |extra: Value| {
            let mut b =
                json!({"model": "claude-opus-5-5", "messages": [{"role": "user", "content": "q"}]});
            for (k, v) in extra.as_object().unwrap() {
                b[k] = v.clone();
            }
            b
        };
        let r = parse(base(json!({
            "thinking": {"type": "adaptive", "display": "summarized"},
            "output_config": {"effort": "high", "format": {"type": "json_schema"}}
        })));
        assert_eq!(
            r.thinking,
            Some(json!({"adaptive": true, "effort": "high", "display": "summarized"}))
        );
        assert_eq!(
            r.extra.get("output_config"),
            Some(&json!({"format": {"type": "json_schema"}}))
        );

        let r = parse(base(json!({"thinking": {"type": "adaptive"}})));
        assert_eq!(r.thinking, Some(json!({"adaptive": true})));
        assert!(r.extra.get("output_config").is_none());

        let r = parse(base(json!({"output_config": {"effort": "low"}})));
        assert_eq!(r.thinking, Some(json!({"adaptive": true, "effort": "low"})));
        assert!(r.extra.get("output_config").is_none(), "{:?}", r.extra);

        let r = parse(base(json!({"thinking": {"type": "disabled"},
                                  "output_config": {"effort": "low"}})));
        assert_eq!(r.thinking, None);

        let r = parse(base(json!({"thinking": {"type": "enabled"}})));
        assert_eq!(r.thinking, Some(json!({"budget_tokens": 4096})));
        let r = parse(base(
            json!({"thinking": {"type": "enabled", "budget_tokens": 9000}}),
        ));
        assert_eq!(r.thinking, Some(json!({"budget_tokens": 9000})));

        // An effort beside `enabled` is kept, not dropped.
        let r = parse(base(
            json!({"thinking": {"type": "enabled", "budget_tokens": 9000},
                                  "output_config": {"effort": "high"}}),
        ));
        assert_eq!(
            r.thinking,
            Some(json!({"budget_tokens": 9000, "effort": "high"}))
        );
        assert!(r.extra.get("output_config").is_none(), "{:?}", r.extra);
        // The effort wins on an adaptive model; a budget model keeps the budget.
        let v = build_request(&r, "claude-opus-5-5");
        assert_eq!(v["thinking"], json!({"type": "adaptive"}));
        assert_eq!(v["output_config"], json!({"effort": "high"}));
        let v = build_request(&r, "claude-sonnet-4-5");
        assert_eq!(
            v["thinking"],
            json!({"type": "enabled", "budget_tokens": 9000})
        );
        // Without a budget of its own, `enabled` follows the effort.
        let r = parse(base(json!({"thinking": {"type": "enabled"},
                                  "output_config": {"effort": "low"}})));
        assert_eq!(r.thinking, Some(json!({"effort": "low"})));
        let v = build_request(&r, "claude-sonnet-4-5");
        assert_eq!(
            v["thinking"],
            json!({"type": "enabled", "budget_tokens": 2_048})
        );
        let v = build_request(&r, "claude-opus-5-5");
        assert_eq!(v["output_config"], json!({"effort": "low"}));

        // Back to Anthropic: the effort joins the client's other keys.
        let mut r = parse(base(json!({
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "max", "format": {"type": "json_schema"}}
        })));
        r.origin = Some(ApiDialect::AnthropicMessages);
        let v = super::super::build_request(ApiDialect::AnthropicMessages, &r, "claude-opus-5-5")
            .unwrap();
        assert_eq!(v["thinking"], json!({"type": "adaptive"}));
        assert_eq!(
            v["output_config"],
            json!({"effort": "max", "format": {"type": "json_schema"}})
        );
        assert_eq!(v["max_tokens"], 128_000);
        // Without an effort, `format` still travels on its own.
        let mut r = parse(base(json!({
            "output_config": {"format": {"type": "json_schema"}}
        })));
        r.origin = Some(ApiDialect::AnthropicMessages);
        assert_eq!(r.thinking, None);
        let v = super::super::build_request(ApiDialect::AnthropicMessages, &r, "claude-opus-5-5")
            .unwrap();
        assert_eq!(
            v["output_config"],
            json!({"format": {"type": "json_schema"}})
        );
        assert!(v.get("thinking").is_none());
        // To a budget model, adaptive becomes a 6,000-token budget.
        let mut r = parse(base(json!({"thinking": {"type": "adaptive"}})));
        r.origin = Some(ApiDialect::AnthropicMessages);
        let v = super::super::build_request(ApiDialect::AnthropicMessages, &r, "claude-sonnet-4-5")
            .unwrap();
        assert_eq!(
            v["thinking"],
            json!({"type": "enabled", "budget_tokens": 6_000})
        );
    }

    #[test]
    fn defaulted_budget_is_raised_to_anthropics_minimum() {
        let minimal = req(None, effort("minimal"));
        assert_eq!(limits(&minimal, "claude-sonnet-4-5").1, json!(1_024));
        assert_eq!(
            limits(&minimal, "claude-opus-4-1"),
            (json!(32_000), json!(1_024))
        );
        let raw = req(None, Some(json!({"budget_tokens": 100})));
        assert_eq!(limits(&raw, "glm-5").1, json!(1_024));
    }

    #[test]
    fn budget_always_stays_below_max_tokens_when_defaulted() {
        let models = [
            "claude-3-7-sonnet",
            "claude-opus-4-1",
            "claude-sonnet-4-5",
            "claude-haiku-4-5",
            "glm-5",
        ];
        for model in models {
            for effort in ["minimal", "low", "medium", "high", "xhigh", "max"] {
                let r = req(None, Some(json!({"effort": effort})));
                let v = build_request(&r, model);
                assert_eq!(v["thinking"]["type"], "enabled", "{model} {effort}");
                let (m, b) = (
                    v["max_tokens"].as_u64().unwrap(),
                    v["thinking"]["budget_tokens"].as_u64().unwrap(),
                );
                assert!(
                    (1_024..m).contains(&b),
                    "{model} {effort}: {b} not in 1024..{m}"
                );
            }
        }
    }

    #[test]
    fn default_max_tokens_has_no_thinking_room() {
        assert_eq!(default_max_tokens("claude-opus-5-5"), 32_000);
        assert_eq!(default_max_tokens("claude-opus-4-1"), 32_000);
        assert_eq!(default_max_tokens("claude-3-5-sonnet"), 8_192);
        assert_eq!(default_max_tokens("glm-5"), 8_192);
    }
}

#[cfg(test)]
mod cache_ttl_tests {
    use super::*;
    use pill_router_core::ModelFamily;

    fn usage_events(evs: &[StreamEvent]) -> Usage {
        let mut u = Usage::default();
        for e in evs {
            if let StreamEvent::Usage { usage } = e {
                u.merge(usage);
            }
        }
        u
    }

    #[test]
    fn usage_keeps_the_cache_write_ttl_split() {
        let u = usage_from(&json!({
            "input_tokens": 5,
            "output_tokens": 7,
            "cache_read_input_tokens": 100,
            "cache_creation_input_tokens": 300,
            "cache_creation": {"ephemeral_5m_input_tokens": 120, "ephemeral_1h_input_tokens": 180}
        }));
        assert_eq!(u.cache_write_tokens, 300);
        assert_eq!(u.cache_write_5m_tokens, Some(120));
        assert_eq!(u.cache_write_1h_tokens, Some(180));
        // A total below the split's sum is raised to it.
        let u = usage_from(&json!({
            "cache_creation_input_tokens": 10,
            "cache_creation": {"ephemeral_5m_input_tokens": 40, "ephemeral_1h_input_tokens": 60}
        }));
        assert_eq!(u.cache_write_tokens, 100);
        // No split upstream: none made up.
        let u = usage_from(&json!({"cache_creation_input_tokens": 50}));
        assert_eq!(u.cache_write_tokens, 50);
        assert_eq!(u.cache_write_5m_tokens, None);
        assert_eq!(u.cache_write_1h_tokens, None);
        assert!(
            !anthropic_usage_json(&u)
                .as_object()
                .unwrap()
                .contains_key("cache_creation")
        );
    }

    #[test]
    fn a_json_reply_decodes_the_split_and_merge_keeps_it() {
        let evs = decode_json(&json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
            "content": [{"type": "text", "text": "hi"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 3, "output_tokens": 2,
                      "cache_creation_input_tokens": 30,
                      "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 30}}
        }));
        let mut u = usage_events(&evs);
        assert_eq!(u.cache_write_1h_tokens, Some(30));
        // A later partial report without the split keeps it.
        u.merge(&Usage {
            output_tokens: 9,
            ..Default::default()
        });
        assert_eq!(u.cache_write_5m_tokens, Some(0));
        assert_eq!(u.cache_write_1h_tokens, Some(30));
        assert_eq!(u.cache_write_tokens, 30);
        assert_eq!(u.output_tokens, 9);
    }

    fn split_usage() -> Usage {
        Usage {
            input_tokens: 4,
            output_tokens: 6,
            cache_read_tokens: 11,
            cache_write_tokens: 25,
            cache_write_5m_tokens: Some(5),
            cache_write_1h_tokens: Some(20),
            ..Default::default()
        }
    }

    fn message_delta_usage(w: &mut AnthropicWriter, usage: Usage) -> Value {
        let mut s = String::new();
        for ev in [
            StreamEvent::TextDelta { text: "x".into() },
            StreamEvent::Usage { usage },
            StreamEvent::Stop {
                reason: "end_turn".into(),
            },
        ] {
            for b in w.write(&ev) {
                s.push_str(&String::from_utf8_lossy(&b));
            }
        }
        for b in w.finish() {
            s.push_str(&String::from_utf8_lossy(&b));
        }
        s.lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .find(|v| v["type"] == "message_delta")
            .expect("message_delta")["usage"]
            .clone()
    }

    #[test]
    fn the_stream_writer_reports_the_split_only_when_known() {
        let u = message_delta_usage(
            &mut AnthropicWriter::for_producer("m", ModelFamily::Claude),
            split_usage(),
        );
        assert_eq!(u["cache_creation_input_tokens"], 25);
        assert_eq!(u["cache_read_input_tokens"], 11);
        assert_eq!(u["cache_creation"]["ephemeral_5m_input_tokens"], 5);
        assert_eq!(u["cache_creation"]["ephemeral_1h_input_tokens"], 20);
        let u = message_delta_usage(
            &mut AnthropicWriter::for_producer("m", ModelFamily::Claude),
            Usage {
                cache_write_tokens: 25,
                ..Default::default()
            },
        );
        assert_eq!(u["cache_creation_input_tokens"], 25);
        assert!(u.get("cache_creation").is_none());
    }

    #[test]
    fn the_assembled_reply_reports_the_split_only_when_known() {
        let a = Assembled::from_events(&[
            StreamEvent::TextDelta { text: "x".into() },
            StreamEvent::Usage {
                usage: split_usage(),
            },
        ]);
        let v = assemble(&a, "m");
        assert_eq!(v["usage"]["cache_creation_input_tokens"], 25);
        assert_eq!(
            v["usage"]["cache_creation"]["ephemeral_1h_input_tokens"],
            20
        );
        let a = Assembled::from_events(&[StreamEvent::Usage {
            usage: Usage {
                cache_write_tokens: 7,
                ..Default::default()
            },
        }]);
        let v = assemble(&a, "m");
        assert_eq!(v["usage"]["cache_creation_input_tokens"], 7);
        assert!(v["usage"].get("cache_creation").is_none());
    }
}
