//! Anthropic Messages API.

use bytes::Bytes;
use serde_json::{Map, Value, json};
use std::collections::HashMap;

use super::{
    Assembled, Decoder, OutPart, Writer, flatten_text, new_id, norm_stop, thinking_budget,
};
use crate::canonical::{
    CanonMessage, CanonTool, CanonicalRequest, ContentPart, ImageSource, Role, StreamEvent, Usage,
    classify_error_text,
};
use crate::sse::{SseFrame, frame};
use crate::thinking::anthropic_tool_turn_lacks_thinking;

const KNOWN: &[&str] = &[
    "model",
    "system",
    "messages",
    "max_tokens",
    "temperature",
    "stream",
    "tools",
    "tool_choice",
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
    let mut messages = Vec::new();
    for m in obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("missing `messages`")?
    {
        let role = match m.get("role").and_then(Value::as_str) {
            Some("assistant") => Role::Assistant,
            _ => Role::User,
        };
        let content = match m.get("content") {
            Some(Value::String(s)) => vec![ContentPart::Text { text: s.clone() }],
            Some(Value::Array(blocks)) => blocks.iter().filter_map(parse_block).collect(),
            _ => Vec::new(),
        };
        messages.push(CanonMessage { role, content });
    }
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
    let thinking = obj.get("thinking").and_then(|t| {
        if t.get("type").and_then(Value::as_str) == Some("disabled") {
            None
        } else {
            Some(json!({"budget_tokens": t.get("budget_tokens").and_then(Value::as_u64).unwrap_or(4096)}))
        }
    });
    let extra: Map<String, Value> = obj
        .iter()
        .filter(|(k, _)| !KNOWN.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Ok(CanonicalRequest {
        model,
        system,
        messages,
        max_tokens: obj.get("max_tokens").and_then(Value::as_u64),
        temperature: obj.get("temperature").and_then(Value::as_f64),
        stream: obj.get("stream").and_then(Value::as_bool).unwrap_or(false),
        tools,
        tool_choice: obj.get("tool_choice").cloned(),
        thinking,
        extra,
        origin: None,
    })
}

fn image_block(src: &ImageSource) -> Value {
    match src {
        ImageSource::Base64 { media_type, data } => {
            json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}})
        }
        ImageSource::Url { url } => json!({"type": "image", "source": {"type": "url", "url": url}}),
    }
}

pub fn build_request(req: &CanonicalRequest, upstream_model: &str) -> Value {
    let mut messages = Vec::new();
    for m in &req.messages {
        let mut blocks = Vec::new();
        for p in &m.content {
            match p {
                ContentPart::Text { text } => blocks.push(json!({"type": "text", "text": text})),
                ContentPart::Image { source } => blocks.push(image_block(source)),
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
        if blocks.is_empty() {
            continue;
        }
        let role = match m.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        messages.push(json!({"role": role, "content": blocks}));
    }
    let mut out = json!({
        "model": upstream_model,
        "messages": messages,
        "max_tokens": req.max_tokens.unwrap_or(8192),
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
    if let Some(tc) = &req.tool_choice {
        o.insert("tool_choice".into(), tc.clone());
    }
    // A final tool-calling turn whose leading thinking was stripped (foreign or
    // unsigned) or never existed would be rejected with thinking on.
    let thinking = req
        .thinking
        .as_ref()
        .filter(|_| !anthropic_tool_turn_lacks_thinking(&messages));
    if let Some(t) = thinking {
        if let Some(b) = thinking_budget(t) {
            o.insert(
                "thinking".into(),
                json!({"type": "enabled", "budget_tokens": b}),
            );
        }
    }
    out
}

fn usage_from(u: &Value) -> Usage {
    let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    Usage {
        input_tokens: g("input_tokens"),
        output_tokens: g("output_tokens"),
        reasoning_tokens: 0,
        cache_read_tokens: g("cache_read_input_tokens"),
        cache_write_tokens: g("cache_creation_input_tokens"),
    }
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

/// Server-side, MCP, code execution and compaction blocks: real model output
/// with no neutral form. Passthrough forwards them as they are.
const OPAQUE_BLOCKS: [&str; 10] = [
    "server_tool_use",
    "web_search_tool_result",
    "web_fetch_tool_result",
    "tool_search_tool_result",
    "mcp_tool_use",
    "mcp_tool_result",
    "code_execution_tool_result",
    "bash_code_execution_tool_result",
    "text_editor_code_execution_tool_result",
    "compaction",
];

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
        Some(t) if OPAQUE_BLOCKS.contains(&t) => b
            .as_object()
            .is_some_and(|o| o.iter().any(|(k, v)| k != "type" && has_value(v))),
        _ => false,
    }
}

#[derive(Default)]
pub struct AnthropicDecoder {
    tools: HashMap<u64, String>,
}

impl Decoder for AnthropicDecoder {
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
                    _ if opaque_block_is_output(b) => out.push(StreamEvent::Progress),
                    _ => {}
                }
            }
            "content_block_delta" => {
                let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0);
                let d = v.get("delta").unwrap_or(&Value::Null);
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
                    Some("signature_delta") => out.push(StreamEvent::SignatureDelta {
                        signature: s("signature"),
                    }),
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
        "end_turn" | "tool_use" | "max_tokens" | "stop_sequence" | "refusal" => r,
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
    open: Option<(Block, u64, Option<String>)>,
    next_index: u64,
    usage: Usage,
    stop: Option<String>,
    saw_tool: bool,
    /// Forward signatures to the client. Off when the producing model family is
    /// not Claude: a foreign signature echoed back to a Claude upstream breaks
    /// the conversation (the router re-injects it for the right family itself).
    keep_signatures: bool,
}

impl AnthropicWriter {
    pub fn new(model: &str) -> Self {
        Self {
            model: model.to_string(),
            started: false,
            open: None,
            next_index: 0,
            usage: Usage::default(),
            stop: None,
            saw_tool: false,
            keep_signatures: true,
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
                "id": id, "type": "message", "role": "assistant", "model": self.model,
                "content": [], "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": 0, "output_tokens": 0}
            }
        });
        out.push(frame(Some("message_start"), &data.to_string()));
    }

    fn close(&mut self, out: &mut Vec<Bytes>) {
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
        if let Some((k, idx, _)) = &self.open {
            if *k == kind {
                return *idx;
            }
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
                self.close(&mut out);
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
                if let Some((Block::Tool, idx, Some(open_id))) = &self.open {
                    if open_id == id {
                        out.push(Self::delta(
                            *idx,
                            json!({"type": "input_json_delta", "partial_json": arguments}),
                        ));
                    }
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
            StreamEvent::Progress | StreamEvent::RawItem { .. } => {}
            StreamEvent::Error { message, .. } => {
                out.push(frame(
                    Some("error"),
                    &json!({"type": "error", "error": {"type": "api_error", "message": message}})
                        .to_string(),
                ));
            }
        }
        out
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
                "usage": {
                    "input_tokens": self.usage.input_tokens,
                    "output_tokens": self.usage.output_tokens,
                    "cache_read_input_tokens": self.usage.cache_read_tokens,
                    "cache_creation_input_tokens": self.usage.cache_write_tokens
                }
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
        "usage": {
            "input_tokens": a.usage.input_tokens,
            "output_tokens": a.usage.output_tokens,
            "cache_read_input_tokens": a.usage.cache_read_tokens,
            "cache_creation_input_tokens": a.usage.cache_write_tokens
        }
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
