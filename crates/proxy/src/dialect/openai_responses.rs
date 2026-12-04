//! OpenAI Responses API (also used by `/v1/responses/compact`).

use bytes::Bytes;
use serde_json::{Map, Value, json};
use std::collections::HashMap;

use super::{
    Assembled, Decoder, OutPart, Writer, flatten_text, new_id, norm_stop, now_unix,
    thinking_effort, tool_choice_from_openai, tool_choice_to_openai,
};
use crate::canonical::{
    CanonMessage, CanonTool, CanonicalRequest, ContentPart, ImageSource, Role, StreamEvent, Usage,
    classify_error_text,
};
use crate::sse::{SseFrame, frame};

const KNOWN: &[&str] = &[
    "model",
    "instructions",
    "input",
    "max_output_tokens",
    "temperature",
    "stream",
    "tools",
    "tool_choice",
    "reasoning",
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
    if let Some(i) = obj.get("instructions").and_then(Value::as_str) {
        system.push(i.to_string());
    }
    let mut messages: Vec<CanonMessage> = Vec::new();
    match obj.get("input") {
        Some(Value::String(s)) => push_part(
            &mut messages,
            Role::User,
            ContentPart::Text { text: s.clone() },
        ),
        Some(Value::Array(items)) => {
            for item in items {
                let ty = item
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("message");
                match ty {
                    "reasoning" => {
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
                        push_part(
                            &mut messages,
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
                        &mut messages,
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
                    "function_call_output" => push_part(
                        &mut messages,
                        Role::User,
                        ContentPart::ToolResult {
                            tool_use_id: item
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            content: flatten_text(item.get("output").unwrap_or(&Value::Null)),
                            is_error: false,
                        },
                    ),
                    "message" => {
                        let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
                        if role == "system" || role == "developer" {
                            system.push(flatten_text(item.get("content").unwrap_or(&Value::Null)));
                            continue;
                        }
                        let r = if role == "assistant" {
                            Role::Assistant
                        } else {
                            Role::User
                        };
                        match item.get("content") {
                            Some(Value::String(s)) => {
                                push_part(&mut messages, r, ContentPart::Text { text: s.clone() })
                            }
                            Some(Value::Array(parts)) => {
                                for p in parts {
                                    match p.get("type").and_then(Value::as_str) {
                                        Some("input_text") | Some("output_text") | Some("text") => {
                                            push_part(
                                                &mut messages,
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
                                        Some("input_image") => {
                                            let url = p
                                                .get("image_url")
                                                .and_then(|u| {
                                                    u.as_str().or_else(|| {
                                                        u.get("url").and_then(Value::as_str)
                                                    })
                                                })
                                                .unwrap_or_default();
                                            push_part(
                                                &mut messages,
                                                r,
                                                ContentPart::Image {
                                                    source: ImageSource::from_url(url),
                                                },
                                            )
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let tools = obj
        .get("tools")
        .and_then(Value::as_array)
        .map(|ts| {
            ts.iter()
                .filter(|t| t.get("type").and_then(Value::as_str) == Some("function"))
                .filter_map(|t| {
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
        max_tokens: obj.get("max_output_tokens").and_then(Value::as_u64),
        temperature: obj.get("temperature").and_then(Value::as_f64),
        stream: obj.get("stream").and_then(Value::as_bool).unwrap_or(false),
        tools,
        tool_choice: obj.get("tool_choice").map(tool_choice_from_openai),
        thinking: obj
            .get("reasoning")
            .and_then(|r| r.get("effort"))
            .and_then(Value::as_str)
            .map(|e| json!({"effort": e})),
        extra,
        origin: None,
    })
}

pub fn build_request(req: &CanonicalRequest, upstream_model: &str) -> Value {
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
    let mut out =
        json!({"model": upstream_model, "input": input, "stream": req.stream, "store": false});
    let o = out.as_object_mut().expect("object");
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
    if let Some(e) = req.thinking.as_ref().and_then(thinking_effort) {
        o.insert("reasoning".into(), json!({"effort": e, "summary": "auto"}));
        o.insert("include".into(), json!(["reasoning.encrypted_content"]));
    }
    out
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

fn item_events(item: &Value, out: &mut Vec<StreamEvent>) {
    match item.get("type").and_then(Value::as_str) {
        Some("message") => {
            for c in item
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(t) = c.get("text").and_then(Value::as_str) {
                    out.push(StreamEvent::TextDelta {
                        text: t.to_string(),
                    });
                }
            }
        }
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

#[derive(Default)]
pub struct ResponsesDecoder {
    calls: HashMap<String, String>,
    streamed_text: bool,
    streamed_reasoning: bool,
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
        let mut out = Vec::new();
        match ty.as_str() {
            "response.created" => {
                let r = v.get("response").unwrap_or(&Value::Null);
                out.push(StreamEvent::MessageStart {
                    id: r.get("id").and_then(Value::as_str).map(str::to_string),
                    model: r.get("model").and_then(Value::as_str).map(str::to_string),
                });
            }
            "response.output_text.delta" => {
                self.streamed_text = true;
                out.push(StreamEvent::TextDelta { text: s("delta") });
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.streamed_reasoning = true;
                out.push(StreamEvent::ThinkingDelta { text: s("delta") });
            }
            "response.output_item.added" => {
                let item = v.get("item").unwrap_or(&Value::Null);
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let call_id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if let Some(item_id) = item.get("id").and_then(Value::as_str) {
                        self.calls.insert(item_id.to_string(), call_id.clone());
                    }
                    out.push(StreamEvent::ToolCallStart {
                        id: call_id,
                        name: item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    });
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = s("item_id");
                out.push(StreamEvent::ToolCallDelta {
                    id: self.calls.get(&item_id).cloned().unwrap_or(item_id),
                    arguments: s("delta"),
                });
            }
            "response.output_item.done" => {
                let item = v.get("item").unwrap_or(&Value::Null);
                match item.get("type").and_then(Value::as_str) {
                    Some("reasoning") => {
                        if !self.streamed_reasoning {
                            item_events(item, &mut out);
                        } else if let Some(sig) =
                            item.get("encrypted_content").and_then(Value::as_str)
                        {
                            out.push(StreamEvent::SignatureDelta {
                                signature: sig.to_string(),
                            });
                        }
                        self.streamed_reasoning = false;
                    }
                    Some("message") if !self.streamed_text => item_events(item, &mut out),
                    Some("image_generation_call") => item_events(item, &mut out),
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" => completed_events(
                v.get("response").unwrap_or(&Value::Null),
                !self.calls.is_empty(),
                &mut out,
            ),
            "response.failed" => {
                let e = v
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .cloned()
                    .unwrap_or_else(|| json!({"code": "failed", "message": "response failed"}));
                out.push(error_from(&e));
            }
            "error" => out.push(error_from(v.get("error").unwrap_or(&v))),
            _ => {}
        }
        out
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
    completed_events(v, saw_tool, &mut out);
    out
}

fn usage_json(u: &Usage) -> Value {
    let input = u.input_tokens + u.cache_read_tokens + u.cache_write_tokens;
    json!({
        "input_tokens": input,
        "input_tokens_details": {"cached_tokens": u.cache_read_tokens},
        "output_tokens": u.output_tokens,
        "output_tokens_details": {"reasoning_tokens": u.reasoning_tokens},
        "total_tokens": input + u.output_tokens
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
        }
    }
    items
}

pub fn assemble(a: &Assembled, model: &str) -> Value {
    json!({
        "id": a.id.clone().unwrap_or_else(|| new_id("resp")),
        "object": "response",
        "created_at": now_unix(),
        "model": model,
        "status": if a.stop.as_deref() == Some("max_tokens") { "incomplete" } else { "completed" },
        "output": output_items(a),
        "usage": usage_json(&a.usage)
    })
}

#[derive(PartialEq, Clone, Copy)]
enum Open {
    Message,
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
    /// Text (message), summary (reasoning) or arguments (call) of the open item.
    open_text: String,
    /// `(call_id, name)` of the open function call.
    open_call: Option<(String, String)>,
    acc: Assembled,
    /// Forward `encrypted_content` only for OpenAI-produced reasoning.
    keep_signatures: bool,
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
            acc: Assembled::default(),
            keep_signatures: true,
        }
    }

    /// Writer for a response produced by `producer`.
    pub fn for_producer(model: &str, producer: pill_router_core::ModelFamily) -> Self {
        let mut w = Self::new(model);
        w.keep_signatures = producer.compatible_with(&pill_router_core::ModelFamily::Openai);
        w
    }

    /// The completed item for the open slot, with its accumulated content.
    fn done_item(&mut self, kind: Open, item_id: &str, signature: Option<&str>) -> Value {
        let text = std::mem::take(&mut self.open_text);
        let call = self.open_call.take();
        match kind {
            Open::Message => json!({"type": "message", "id": item_id, "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": text, "annotations": []}]}),
            Open::Reasoning => {
                let mut it = json!({"type": "reasoning", "id": item_id,
                    "summary": if text.is_empty() { json!([]) } else { json!([{"type": "summary_text", "text": text}]) }});
                if let Some(sig) = signature {
                    it["encrypted_content"] = json!(sig);
                }
                it
            }
            Open::Call => {
                let (call_id, name) = call.unwrap_or_default();
                json!({"type": "function_call", "id": item_id, "call_id": call_id,
                    "name": name, "arguments": text, "status": "completed"})
            }
        }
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
            out.push(self.ev("response.created", json!({"response": r})));
        }
    }

    fn close(&mut self, out: &mut Vec<Bytes>) {
        if let Some((kind, item_id)) = self.open.take() {
            let idx = self.output_index;
            if kind == Open::Call {
                let args = self.open_text.clone();
                out.push(self.ev(
                    "response.function_call_arguments.done",
                    json!({"item_id": item_id, "output_index": idx, "arguments": args}),
                ));
            }
            let item = self.done_item(kind, &item_id, None);
            out.push(self.ev(
                "response.output_item.done",
                json!({"output_index": idx, "item": item}),
            ));
            self.output_index += 1;
        }
    }

    fn ensure_open(&mut self, kind: Open, out: &mut Vec<Bytes>) -> String {
        if let Some((k, id)) = &self.open {
            if *k == kind {
                return id.clone();
            }
        }
        self.close(out);
        self.open_text.clear();
        self.open_call = None;
        let item_id = new_id(match kind {
            Open::Message => "msg",
            Open::Reasoning => "rs",
            Open::Call => "fc",
        });
        let idx = self.output_index;
        let item = match kind {
            Open::Message => {
                json!({"type": "message", "id": item_id, "role": "assistant", "status": "in_progress", "content": []})
            }
            Open::Reasoning => json!({"type": "reasoning", "id": item_id, "summary": []}),
            Open::Call => json!({"type": "function_call", "id": item_id}),
        };
        out.push(self.ev(
            "response.output_item.added",
            json!({"output_index": idx, "item": item}),
        ));
        self.open = Some((kind, item_id.clone()));
        item_id
    }
}

impl Writer for ResponsesWriter {
    fn write(&mut self, ev: &StreamEvent) -> Vec<Bytes> {
        if self.keep_signatures || !matches!(ev, StreamEvent::SignatureDelta { .. }) {
            self.acc.push(ev);
        }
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
                    json!({"item_id": item_id, "output_index": idx, "content_index": 0, "delta": text}),
                ));
            }
            StreamEvent::ThinkingDelta { text } => {
                self.ensure_started(&mut out);
                let item_id = self.ensure_open(Open::Reasoning, &mut out);
                self.open_text.push_str(text);
                let idx = self.output_index;
                out.push(self.ev(
                    "response.reasoning_summary_text.delta",
                    json!({"item_id": item_id, "output_index": idx, "summary_index": 0, "delta": text}),
                ));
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
                let item_id = self.ensure_open(Open::Reasoning, &mut out);
                let idx = self.output_index;
                self.open = None;
                let item = self.done_item(Open::Reasoning, &item_id, Some(signature));
                out.push(self.ev(
                    "response.output_item.done",
                    json!({"output_index": idx, "item": item}),
                ));
                self.output_index += 1;
            }
            StreamEvent::ToolCallStart { id, name } => {
                self.ensure_started(&mut out);
                self.close(&mut out);
                let item_id = new_id("fc");
                let idx = self.output_index;
                out.push(self.ev(
                    "response.output_item.added",
                    json!({"output_index": idx, "item": {"type": "function_call", "id": item_id,
                        "call_id": id, "name": name, "arguments": ""}}),
                ));
                self.open = Some((Open::Call, item_id));
                self.open_text.clear();
                self.open_call = Some((id.clone(), name.clone()));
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
                let idx = self.output_index;
                out.push(self.ev(
                    "response.output_item.done",
                    json!({"output_index": idx, "item": {"type": "image_generation_call", "id": new_id("ig"),
                        "status": "completed", "output_format": media_type.trim_start_matches("image/"), "result": data}}),
                ));
                self.output_index += 1;
            }
            StreamEvent::Usage { .. } | StreamEvent::Stop { .. } => {}
            StreamEvent::Error { message, .. } => {
                out.push(self.ev(
                    "error",
                    json!({"code": "upstream_error", "message": message}),
                ));
            }
        }
        out
    }

    fn finish(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.ensure_started(&mut out);
        self.close(&mut out);
        let mut full = assemble(&self.acc, &self.model);
        full["id"] = json!(self.id);
        out.push(self.ev("response.completed", json!({"response": full})));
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
