//! OpenAI Chat Completions API.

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
    "messages",
    "max_tokens",
    "max_completion_tokens",
    "temperature",
    "stream",
    "stream_options",
    "tools",
    "tool_choice",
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
    for m in obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("missing `messages`")?
    {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        match role {
            "system" | "developer" => {
                system.push(flatten_text(m.get("content").unwrap_or(&Value::Null)))
            }
            "tool" => push_part(
                &mut messages,
                Role::User,
                ContentPart::ToolResult {
                    tool_use_id: m
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    content: flatten_text(m.get("content").unwrap_or(&Value::Null)),
                    is_error: false,
                },
            ),
            _ => {
                let r = if role == "assistant" {
                    Role::Assistant
                } else {
                    Role::User
                };
                let mut parts = Vec::new();
                if let Some(rc) = m
                    .get("reasoning_content")
                    .or_else(|| m.get("reasoning"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    parts.push(ContentPart::Thinking {
                        text: rc.to_string(),
                        signature: None,
                    });
                }
                match m.get("content") {
                    Some(Value::String(s)) if !s.is_empty() => {
                        parts.push(ContentPart::Text { text: s.clone() })
                    }
                    Some(Value::Array(items)) => {
                        for it in items {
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
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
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
                for p in parts {
                    push_part(&mut messages, r, p);
                }
            }
        }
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
        thinking: obj
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(|e| json!({"effort": e})),
        extra,
        origin: None,
    })
}

pub fn build_request(req: &CanonicalRequest, upstream_model: &str) -> Value {
    let mut messages = Vec::new();
    if let Some(s) = &req.system {
        messages.push(json!({"role": "system", "content": s}));
    }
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
                        ContentPart::ToolResult {
                            tool_use_id, content, ..
                        } => messages.push(json!({"role": "tool", "tool_call_id": tool_use_id, "content": content})),
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    let content = if parts.len() == 1 && parts[0]["type"] == "text" {
                        parts[0]["text"].clone()
                    } else {
                        Value::Array(parts)
                    };
                    messages.push(json!({"role": "user", "content": content}));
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
                        _ => {}
                    }
                }
                let mut msg = json!({"role": "assistant", "content": text});
                if !calls.is_empty() {
                    msg["tool_calls"] = Value::Array(calls);
                }
                messages.push(msg);
            }
        }
    }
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
    if let Some(e) = req.thinking.as_ref().and_then(thinking_effort) {
        o.insert("reasoning_effort".into(), json!(e));
    }
    out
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

#[derive(Default)]
pub struct ChatDecoder {
    started: bool,
    /// A `finish_reason` (or `[DONE]`) has ended the reply.
    stopped: bool,
    tools: HashMap<u64, String>,
}

impl Decoder for ChatDecoder {
    fn frame(&mut self, f: &SseFrame) -> Vec<StreamEvent> {
        if f.data.trim() == "[DONE]" {
            // Some OpenAI-compatible upstreams never send a `finish_reason`:
            // `[DONE]` still ends the reply (never a second stop).
            if self.started && !self.stopped {
                self.stopped = true;
                let reason = if self.tools.is_empty() {
                    "end_turn"
                } else {
                    "tool_use"
                };
                return vec![StreamEvent::Stop {
                    reason: reason.into(),
                }];
            }
            return Vec::new();
        }
        let Ok(v) = serde_json::from_str::<Value>(&f.data) else {
            return Vec::new();
        };
        if v.get("error").is_some() {
            return vec![error_event(&v)];
        }
        let mut out = Vec::new();
        if !self.started {
            self.started = true;
            out.push(StreamEvent::MessageStart {
                id: v.get("id").and_then(Value::as_str).map(str::to_string),
                model: v.get("model").and_then(Value::as_str).map(str::to_string),
            });
        }
        for choice in v
            .get("choices")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let d = choice.get("delta").unwrap_or(&Value::Null);
            if let Some(r) = d
                .get("reasoning_content")
                .or_else(|| d.get("reasoning"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                out.push(StreamEvent::ThinkingDelta {
                    text: r.to_string(),
                });
            }
            if let Some(t) = d
                .get("content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                out.push(StreamEvent::TextDelta {
                    text: t.to_string(),
                });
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
                    self.tools.insert(idx, id.to_string());
                    out.push(StreamEvent::ToolCallStart {
                        id: id.to_string(),
                        name: f
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    });
                }
                if let Some(a) = f
                    .get("arguments")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    out.push(StreamEvent::ToolCallDelta {
                        id: self.tools.get(&idx).cloned().unwrap_or_default(),
                        arguments: a.to_string(),
                    });
                }
            }
            for img in d
                .get("images")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                out.extend(image_event(img));
            }
            if let Some(r) = choice.get("finish_reason").and_then(Value::as_str) {
                self.stopped = true;
                out.push(StreamEvent::Stop {
                    reason: norm_stop(r),
                });
            }
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            out.push(StreamEvent::Usage {
                usage: usage_from(u),
            });
        }
        out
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
        if let Some(r) = m
            .get("reasoning_content")
            .or_else(|| m.get("reasoning"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            out.push(StreamEvent::ThinkingDelta {
                text: r.to_string(),
            });
        }
        if let Some(t) = m
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            out.push(StreamEvent::TextDelta {
                text: t.to_string(),
            });
        }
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
        _ if saw_tool => "tool_calls",
        _ => "stop",
    }
}

fn usage_json(u: &Usage) -> Value {
    let prompt = u.input_tokens + u.cache_read_tokens + u.cache_write_tokens;
    json!({
        "prompt_tokens": prompt,
        "completion_tokens": u.output_tokens,
        "total_tokens": prompt + u.output_tokens,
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
        }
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
            // Opaque Responses items have no Chat Completions form.
            StreamEvent::Progress | StreamEvent::RawItem { .. } => {}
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
            StreamEvent::Error { message, .. } => {
                out.push(frame(
                    None,
                    &json!({"error": {"message": message, "type": "upstream_error"}}).to_string(),
                ));
            }
        }
        out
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
