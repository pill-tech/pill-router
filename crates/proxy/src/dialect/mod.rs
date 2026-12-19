//! Wire dialects: request parsing/serialization, upstream stream decoders,
//! client stream writers and non-stream assemblers.

pub mod anthropic;
pub mod gemini;
pub mod openai_chat;
pub mod openai_responses;

use bytes::Bytes;
use pill_router_core::ApiDialect;
use serde_json::{Value, json};

use crate::canonical::{CanonicalRequest, ErrorKind, StreamEvent, Usage};
use crate::sse::SseFrame;

/// Decodes upstream SSE frames into neutral events.
pub trait Decoder: Send {
    fn frame(&mut self, frame: &SseFrame) -> Vec<StreamEvent>;
}

/// Encodes neutral events into a client-dialect SSE stream.
pub trait Writer: Send {
    fn write(&mut self, ev: &StreamEvent) -> Vec<Bytes>;
    fn finish(&mut self) -> Vec<Bytes>;
    /// The message id this writer has put on the wire (its own minted one or
    /// the upstream's it forwarded), once it has emitted one.
    fn emitted_message_id(&self) -> Option<&str> {
        None
    }
}

pub fn decoder_for(dialect: ApiDialect) -> Box<dyn Decoder> {
    match dialect {
        ApiDialect::AnthropicMessages => Box::new(anthropic::AnthropicDecoder::default()),
        ApiDialect::OpenaiChat => Box::new(openai_chat::ChatDecoder::default()),
        ApiDialect::OpenaiResponses => Box::new(openai_responses::ResponsesDecoder::default()),
        ApiDialect::GeminiNative => Box::new(gemini::GeminiDecoder::default()),
    }
}

/// Decode a complete (non-stream) JSON body.
pub fn decode_json(dialect: ApiDialect, body: &Value) -> Vec<StreamEvent> {
    match dialect {
        ApiDialect::AnthropicMessages => anthropic::decode_json(body),
        ApiDialect::OpenaiChat => openai_chat::decode_json(body),
        ApiDialect::OpenaiResponses => openai_responses::decode_json(body),
        ApiDialect::GeminiNative => gemini::decode_json(body),
    }
}

/// Writer for a client dialect (Gemini is never a client dialect here; it falls back to chat).
pub fn writer_for(client: ApiDialect, model: &str) -> Box<dyn Writer> {
    match client {
        ApiDialect::AnthropicMessages => Box::new(anthropic::AnthropicWriter::new(model)),
        ApiDialect::OpenaiResponses => Box::new(openai_responses::ResponsesWriter::new(model)),
        ApiDialect::OpenaiChat | ApiDialect::GeminiNative => {
            Box::new(openai_chat::ChatWriter::new(model))
        }
    }
}

/// Writer for a client dialect that forwards reasoning signatures only when the
/// producing model family matches the client's own family (foreign signatures
/// are stripped; the router keeps them server-side and re-injects them for the
/// right family).
pub fn writer_for_producer(
    client: ApiDialect,
    model: &str,
    producer: pill_router_core::ModelFamily,
) -> Box<dyn Writer> {
    match client {
        ApiDialect::AnthropicMessages => {
            Box::new(anthropic::AnthropicWriter::for_producer(model, producer))
        }
        ApiDialect::OpenaiResponses => Box::new(openai_responses::ResponsesWriter::for_producer(
            model, producer,
        )),
        ApiDialect::OpenaiChat | ApiDialect::GeminiNative => {
            Box::new(openai_chat::ChatWriter::new(model))
        }
    }
}

/// Whether signatures produced by `producer` may be shown to a `client`-dialect client.
pub fn client_keeps_signatures(
    client: ApiDialect,
    producer: pill_router_core::ModelFamily,
) -> bool {
    crate::thinking::dialect_family(client).compatible_with(&producer)
}

/// Parse a client request body.
pub fn parse_request(client: ApiDialect, body: &Value) -> Result<CanonicalRequest, String> {
    let mut req = match client {
        ApiDialect::AnthropicMessages => anthropic::parse_request(body)?,
        ApiDialect::OpenaiChat => openai_chat::parse_request(body)?,
        ApiDialect::OpenaiResponses => openai_responses::parse_request(body)?,
        ApiDialect::GeminiNative => return Err("gemini_native is not a client dialect".into()),
    };
    req.origin = Some(client);
    Ok(req)
}

/// Serialize a request for an upstream dialect with the given upstream model id.
pub fn build_request(upstream: ApiDialect, req: &CanonicalRequest, upstream_model: &str) -> Value {
    let mut v = match upstream {
        ApiDialect::AnthropicMessages => anthropic::build_request(req, upstream_model),
        ApiDialect::OpenaiChat => openai_chat::build_request(req, upstream_model),
        ApiDialect::OpenaiResponses => openai_responses::build_request(req, upstream_model),
        ApiDialect::GeminiNative => gemini::build_request(req, upstream_model),
    };
    // Unknown fields only travel back to the dialect they came from.
    if req.origin == Some(upstream)
        && let Some(obj) = v.as_object_mut()
    {
        for (k, val) in &req.extra {
            obj.entry(k.clone()).or_insert_with(|| val.clone());
        }
    }
    v
}

/// Assemble a non-stream client response.
pub fn assemble(client: ApiDialect, model: &str, events: &[StreamEvent]) -> Value {
    assemble_parts(client, model, &Assembled::from_events(events))
}

/// Assemble, stripping signatures the client must not see (see [`writer_for_producer`]).
pub fn assemble_for_producer(
    client: ApiDialect,
    model: &str,
    events: &[StreamEvent],
    producer: pill_router_core::ModelFamily,
) -> Value {
    assemble_parts(
        client,
        model,
        &assembled_for_producer(client, events, producer),
    )
}

/// Reduce events, dropping signatures `client` must not receive.
pub fn assembled_for_producer(
    client: ApiDialect,
    events: &[StreamEvent],
    producer: pill_router_core::ModelFamily,
) -> Assembled {
    let keep = client_keeps_signatures(client, producer);
    let mut a = Assembled::default();
    for ev in events {
        if keep || !matches!(ev, StreamEvent::SignatureDelta { .. }) {
            a.push(ev);
        }
    }
    a
}

/// Render an already-reduced response for `client`.
pub fn assemble_parts(client: ApiDialect, model: &str, a: &Assembled) -> Value {
    match client {
        ApiDialect::AnthropicMessages => anthropic::assemble(a, model),
        ApiDialect::OpenaiResponses => openai_responses::assemble(a, model),
        ApiDialect::OpenaiChat | ApiDialect::GeminiNative => openai_chat::assemble(a, model),
    }
}

/// Client-dialect error body.
pub fn error_body(client: ApiDialect, kind: &str, message: &str) -> Value {
    match client {
        ApiDialect::AnthropicMessages => {
            json!({"type": "error", "error": {"type": kind, "message": message}})
        }
        _ => json!({"error": {"message": message, "type": kind, "code": kind}}),
    }
}

/// The error type a stream writer puts on an in-band upstream error of
/// `kind`: `invalid_request_error` for a request the upstream refused as
/// such (it fails the same on a retry), else the writer's own `default`.
pub(crate) fn in_band_error_type(kind: ErrorKind, default: &'static str) -> &'static str {
    match kind {
        ErrorKind::Invalid => "invalid_request_error",
        _ => default,
    }
}

/// A client-dialect SSE error event, for a stream that fails after the
/// response was committed (no `message_start` or sequence number of its own).
pub fn sse_error_frame(client: ApiDialect, message: &str) -> Bytes {
    let (event, data) = match client {
        ApiDialect::AnthropicMessages => (
            Some("error"),
            json!({"type": "error", "error": {"type": "api_error", "message": message}}),
        ),
        ApiDialect::OpenaiChat => (
            None,
            json!({"error": {"message": message, "type": "upstream_error"}}),
        ),
        ApiDialect::OpenaiResponses => (
            Some("error"),
            json!({"type": "error", "code": "upstream_error", "message": message}),
        ),
        ApiDialect::GeminiNative => (
            None,
            json!({"error": {"code": 503, "message": message, "status": "UNAVAILABLE"}}),
        ),
    };
    let mut out = String::new();
    if let Some(e) = event {
        out.push_str("event: ");
        out.push_str(e);
        out.push('\n');
    }
    out.push_str("data: ");
    out.push_str(&data.to_string());
    out.push_str("\n\n");
    Bytes::from(out)
}

/// One assembled output part.
#[derive(Debug, Clone, PartialEq)]
pub enum OutPart {
    Text(String),
    Thinking {
        text: String,
        signature: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    Image {
        media_type: String,
        data: String,
    },
    /// Refusal text (coalesced from adjacent refusal deltas).
    Refusal(String),
    /// An opaque Responses output item, kept verbatim.
    Raw(Value),
}

/// Reduction of a full event sequence.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Assembled {
    pub id: Option<String>,
    pub model: Option<String>,
    pub parts: Vec<OutPart>,
    pub usage: Usage,
    pub stop: Option<String>,
    pub error: Option<(crate::canonical::ErrorKind, String)>,
}

impl Assembled {
    pub fn from_events(events: &[StreamEvent]) -> Self {
        let mut a = Assembled::default();
        for ev in events {
            a.push(ev);
        }
        a
    }

    pub fn push(&mut self, ev: &StreamEvent) {
        match ev {
            StreamEvent::MessageStart { id, model } => {
                if self.id.is_none() {
                    self.id = id.clone();
                }
                if self.model.is_none() {
                    self.model = model.clone();
                }
            }
            StreamEvent::TextDelta { text } => match self.parts.last_mut() {
                Some(OutPart::Text(t)) => t.push_str(text),
                _ => self.parts.push(OutPart::Text(text.clone())),
            },
            StreamEvent::ThinkingDelta { text } => match self.parts.last_mut() {
                Some(OutPart::Thinking {
                    text: t,
                    signature: None,
                }) => t.push_str(text),
                _ => self.parts.push(OutPart::Thinking {
                    text: text.clone(),
                    signature: None,
                }),
            },
            StreamEvent::SignatureDelta { signature } => {
                let slot = self.parts.iter_mut().rev().find_map(|p| match p {
                    OutPart::Thinking {
                        signature: s @ None,
                        ..
                    } => Some(s),
                    _ => None,
                });
                match slot {
                    Some(s) => *s = Some(signature.clone()),
                    None => self.parts.push(OutPart::Thinking {
                        text: String::new(),
                        signature: Some(signature.clone()),
                    }),
                }
            }
            StreamEvent::ToolCallStart { id, name } => self.parts.push(OutPart::ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: String::new(),
            }),
            StreamEvent::ToolCallDelta { id, arguments } => {
                if let Some(OutPart::ToolCall { arguments: a, .. }) = self
                    .parts
                    .iter_mut()
                    .rev()
                    .find(|p| matches!(p, OutPart::ToolCall { id: i, .. } if i == id))
                {
                    a.push_str(arguments);
                }
            }
            StreamEvent::ImageOutput { media_type, data } => self.parts.push(OutPart::Image {
                media_type: media_type.clone(),
                data: data.clone(),
            }),
            StreamEvent::RefusalDelta { text } => match self.parts.last_mut() {
                Some(OutPart::Refusal(r)) => r.push_str(text),
                _ => self.parts.push(OutPart::Refusal(text.clone())),
            },
            StreamEvent::RawItem { item } => self.parts.push(OutPart::Raw(item.clone())),
            StreamEvent::Usage { usage } => self.usage.merge(usage),
            StreamEvent::Stop { reason } => self.stop = Some(reason.clone()),
            StreamEvent::Error { kind, message } => self.error = Some((*kind, message.clone())),
            StreamEvent::Progress => {}
        }
    }

    pub fn has_tool_calls(&self) -> bool {
        self.parts
            .iter()
            .any(|p| matches!(p, OutPart::ToolCall { .. }))
    }

    pub fn has_output(&self) -> bool {
        self.parts.iter().any(|p| match p {
            OutPart::Text(t) => !t.is_empty(),
            OutPart::Thinking { text, .. } => !text.is_empty(),
            OutPart::Refusal(r) => !r.is_empty(),
            _ => true,
        })
    }
}

/// Canonical stop reasons: `end_turn`, `tool_use`, `max_tokens`, `stop_sequence`, `refusal`.
pub fn norm_stop(reason: &str) -> String {
    match reason {
        "stop" | "STOP" | "end_turn" | "completed" => "end_turn",
        "length" | "max_tokens" | "MAX_TOKENS" | "max_output_tokens" => "max_tokens",
        "tool_calls" | "function_call" | "tool_use" => "tool_use",
        "stop_sequence" => "stop_sequence",
        // Gemini blocks a candidate for policy under several reasons.
        "content_filter"
        | "SAFETY"
        | "refusal"
        | "PROHIBITED_CONTENT"
        | "BLOCKLIST"
        | "SPII"
        | "RECITATION"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT"
        | "IMAGE_RECITATION" => "refusal",
        other => other,
    }
    .to_string()
}

pub(crate) fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

pub(crate) fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Text content of a tool result value (string or array of text blocks).
pub(crate) fn flatten_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|i| {
                i.get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| i.as_str().map(str::to_string))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Normalize a thinking config into `{effort?, budget_tokens?}`.
pub(crate) fn effort_to_budget(effort: &str) -> u64 {
    match effort {
        "minimal" => 512,
        "low" => 2048,
        "high" => 16_000,
        "xhigh" | "max" => 32_000,
        _ => 6_000,
    }
}

pub(crate) fn budget_to_effort(budget: u64) -> &'static str {
    match budget {
        0..=1024 => "minimal",
        1025..=4096 => "low",
        4097..=12_000 => "medium",
        _ => "high",
    }
}

/// Whether an effort turns thinking off (`"none"`, any case or padding).
pub(crate) fn effort_is_none(effort: &str) -> bool {
    effort.trim().eq_ignore_ascii_case("none")
}

/// Whether a neutral thinking config only asks for adaptive thinking, with
/// no effort or budget of its own.
fn adaptive_only(t: &Value) -> bool {
    t.get("adaptive").and_then(Value::as_bool) == Some(true)
        && t.get("effort").is_none()
        && t.get("budget_tokens").is_none()
}

/// OpenAI reasoning effort. `"none"` is passed on as is: OpenAI takes it as
/// "no reasoning", which dropping the field would not mean.
pub(crate) fn thinking_effort(t: &Value) -> Option<String> {
    if let Some(e) = t.get("effort").and_then(Value::as_str) {
        return Some(e.to_string());
    }
    if let Some(b) = t.get("budget_tokens").and_then(Value::as_u64) {
        return Some(budget_to_effort(b).to_string());
    }
    adaptive_only(t).then(|| "medium".to_string())
}

/// Thinking token budget (Anthropic budget mode, Gemini). `effort: "none"`
/// means no thinking.
pub(crate) fn thinking_budget(t: &Value) -> Option<u64> {
    if let Some(b) = t.get("budget_tokens").and_then(Value::as_u64) {
        return Some(b);
    }
    if let Some(e) = t.get("effort").and_then(Value::as_str) {
        return (!effort_is_none(e)).then(|| effort_to_budget(e));
    }
    adaptive_only(t).then_some(6_000)
}

/// Canonical tool_choice is Anthropic-shaped: `{type: auto|any|tool|none, name?}`.
pub(crate) fn tool_choice_from_openai(v: &Value) -> Value {
    match v {
        Value::String(s) => match s.as_str() {
            "required" => json!({"type": "any"}),
            "none" => json!({"type": "none"}),
            _ => json!({"type": "auto"}),
        },
        Value::Object(o) => {
            let name = o
                .get("function")
                .and_then(|f| f.get("name"))
                .or_else(|| o.get("name"))
                .and_then(Value::as_str);
            match name {
                Some(n) => json!({"type": "tool", "name": n}),
                None => json!({"type": "auto"}),
            }
        }
        _ => json!({"type": "auto"}),
    }
}

pub(crate) fn tool_choice_to_openai(v: &Value, responses: bool) -> Value {
    match v.get("type").and_then(Value::as_str) {
        Some("any") => json!("required"),
        Some("none") => json!("none"),
        Some("tool") => {
            let name = v.get("name").and_then(Value::as_str).unwrap_or_default();
            if responses {
                json!({"type": "function", "name": name})
            } else {
                json!({"type": "function", "function": {"name": name}})
            }
        }
        _ => json!("auto"),
    }
}

/// Parse a JSON string of tool arguments; keep raw text if it is not JSON.
pub(crate) fn parse_args(s: &str) -> Value {
    if s.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_none_turns_budget_thinking_off_but_reaches_openai() {
        for e in ["none", " NONE ", "None"] {
            assert_eq!(thinking_budget(&json!({"effort": e})), None, "{e:?}");
        }
        // OpenAI reads `none` as "no reasoning": it is passed on.
        assert_eq!(
            thinking_effort(&json!({"effort": "none"})).as_deref(),
            Some("none")
        );
        let req = CanonicalRequest {
            thinking: Some(json!({"effort": "none"})),
            ..Default::default()
        };
        let body = gemini::build_request(&req, "gemini-2.5-pro");
        assert!(
            body.pointer("/generationConfig/thinkingConfig").is_none(),
            "{body}"
        );
        assert_eq!(thinking_budget(&json!({"effort": "high"})), Some(16_000));
        assert_eq!(thinking_budget(&json!({"effort": "minimal"})), Some(512));
        assert_eq!(thinking_budget(&json!({})), None);
        assert_eq!(thinking_effort(&json!({})), None);
    }

    #[test]
    fn a_data_url_without_a_media_type_reaches_every_upstream_typed() {
        use base64::Engine;
        let png =
            base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR");
        let chat = |url: String| {
            json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "text", "text": "what is this"},
                {"type": "image_url", "image_url": {"url": url}}
            ]}]})
        };
        let responses = |url: String| {
            json!({"model": "m", "input": [{"role": "user", "content": [
                {"type": "input_text", "text": "what is this"},
                {"type": "input_image", "image_url": url}
            ]}]})
        };
        let anthropic = |url: String| {
            json!({"model": "m", "max_tokens": 10, "messages": [{"role": "user", "content": [
                {"type": "text", "text": "what is this"},
                {"type": "image", "source": {"type": "url", "url": url}}
            ]}]})
        };
        let clients: [(ApiDialect, &dyn Fn(String) -> Value); 3] = [
            (ApiDialect::OpenaiChat, &chat),
            (ApiDialect::OpenaiResponses, &responses),
            (ApiDialect::AnthropicMessages, &anthropic),
        ];
        for (client, body) in clients {
            let req = parse_request(client, &body(format!("data:;base64,{png}"))).unwrap();
            assert_eq!(req.check_image_urls(), Ok(()), "{client:?}");

            let a = build_request(ApiDialect::AnthropicMessages, &req, "claude-opus-5-5");
            let img = &a["messages"][0]["content"][1];
            assert_eq!(img["type"], "image", "{client:?}: {a}");
            assert_eq!(img["source"]["media_type"], "image/png", "{client:?}: {a}");
            assert_eq!(img["source"]["data"], png.as_str(), "{client:?}");

            let g = build_request(ApiDialect::GeminiNative, &req, "gemini-2.5-pro");
            let part = &g["contents"][0]["parts"][1]["inlineData"];
            assert_eq!(part["mimeType"], "image/png", "{client:?}: {g}");

            let o = build_request(ApiDialect::OpenaiChat, &req, "gpt-5");
            let url = o["messages"][0]["content"][1]["image_url"]["url"]
                .as_str()
                .unwrap_or_default();
            assert!(url.starts_with("data:image/png;base64,"), "{client:?}: {o}");

            // Bytes of no known image type are a clear client error, never an
            // empty type upstream.
            let req = parse_request(client, &body("data:;base64,AAAA".into())).unwrap();
            assert!(req.check_image_urls().is_err(), "{client:?}");
        }
    }

    #[test]
    fn every_data_url_left_as_a_url_is_refused_even_with_no_comma() {
        use crate::canonical::{ContentPart, ImageSource};
        let chat = |url: String| {
            json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": url}}
            ]}]})
        };
        let responses = |url: String| {
            json!({"model": "m", "input": [{"role": "user", "content": [
                {"type": "input_image", "image_url": url}
            ]}]})
        };
        let anthropic = |url: String| {
            json!({"model": "m", "max_tokens": 10, "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "url", "url": url}}
            ]}]})
        };
        let clients: [(ApiDialect, &dyn Fn(String) -> Value); 3] = [
            (ApiDialect::OpenaiChat, &chat),
            (ApiDialect::OpenaiResponses, &responses),
            (ApiDialect::AnthropicMessages, &anthropic),
        ];
        for (client, body) in clients {
            for url in [
                "data:image/png;base64",
                "  DATA:image/png;base64  ",
                "Data:",
                "data:image/png,not-base64",
            ] {
                let req = parse_request(client, &body(url.into())).unwrap();
                assert!(
                    matches!(
                        req.messages[0].content[0],
                        ContentPart::Image {
                            source: ImageSource::Url { .. }
                        }
                    ),
                    "{client:?} {url:?}"
                );
                assert!(req.check_image_urls().is_err(), "{client:?} {url:?}");
            }
            let req = parse_request(client, &body("data:image/png;base64".into())).unwrap();
            assert_eq!(
                req.check_image_urls(),
                Err("image data URL has no data".into()),
                "{client:?}"
            );
            // A real remote URL is still left to the prefetch.
            let req =
                parse_request(client, &body("https://example.com/data:x.png".into())).unwrap();
            assert_eq!(req.check_image_urls(), Ok(()), "{client:?}");
        }
    }

    #[test]
    fn adaptive_thinking_has_a_neutral_default_in_every_dialect() {
        let bare = json!({"adaptive": true});
        assert_eq!(thinking_budget(&bare), Some(6_000));
        assert_eq!(thinking_effort(&bare).as_deref(), Some("medium"));
        let low = json!({"adaptive": true, "effort": "low"});
        assert_eq!(thinking_budget(&low), Some(2_048));
        assert_eq!(thinking_effort(&low).as_deref(), Some("low"));
        let off = json!({"adaptive": false});
        assert_eq!(thinking_budget(&off), None);
        assert_eq!(thinking_effort(&off), None);
    }

    #[test]
    fn assembled_reduces_events() {
        let evs = vec![
            StreamEvent::MessageStart {
                id: Some("m1".into()),
                model: Some("x".into()),
            },
            StreamEvent::ThinkingDelta { text: "hm".into() },
            StreamEvent::SignatureDelta {
                signature: "sig".into(),
            },
            StreamEvent::TextDelta { text: "he".into() },
            StreamEvent::TextDelta { text: "llo".into() },
            StreamEvent::ToolCallStart {
                id: "t1".into(),
                name: "f".into(),
            },
            StreamEvent::ToolCallDelta {
                id: "t1".into(),
                arguments: "{\"a\":1}".into(),
            },
            StreamEvent::Stop {
                reason: "tool_use".into(),
            },
        ];
        let a = Assembled::from_events(&evs);
        assert_eq!(a.parts.len(), 3);
        assert_eq!(
            a.parts[0],
            OutPart::Thinking {
                text: "hm".into(),
                signature: Some("sig".into())
            }
        );
        assert_eq!(a.parts[1], OutPart::Text("hello".into()));
        assert!(a.has_tool_calls());
    }

    #[test]
    fn assembled_keeps_refusals_and_raw_items() {
        let item = json!({"type": "custom_tool_call", "id": "ctc_1", "input": "ls"});
        let a = Assembled::from_events(&[
            StreamEvent::RefusalDelta {
                text: "I can't ".into(),
            },
            StreamEvent::RefusalDelta {
                text: "help.".into(),
            },
            StreamEvent::RawItem { item: item.clone() },
            StreamEvent::Progress,
        ]);
        assert_eq!(
            a.parts,
            vec![OutPart::Refusal("I can't help.".into()), OutPart::Raw(item)]
        );
        assert!(a.has_output());
        assert!(
            !Assembled::from_events(&[StreamEvent::RefusalDelta { text: "".into() }]).has_output()
        );
    }

    #[test]
    fn in_band_errors_name_an_invalid_request_and_keep_the_rest() {
        assert_eq!(
            in_band_error_type(ErrorKind::Invalid, "api_error"),
            "invalid_request_error"
        );
        for kind in [
            ErrorKind::Other,
            ErrorKind::Transient,
            ErrorKind::QuotaExhausted,
            ErrorKind::Auth,
            ErrorKind::CreditReservation,
            ErrorKind::CreditExhausted,
        ] {
            assert_eq!(in_band_error_type(kind, "upstream_error"), "upstream_error");
        }
    }

    #[test]
    fn sse_error_frames_are_dialect_native() {
        let parse = |b: Bytes| {
            let mut p = crate::sse::SseParser::new();
            let frames = p.push(&b);
            assert_eq!(frames.len(), 1, "{b:?}");
            assert!(p.finish().is_none());
            let f = frames.into_iter().next().unwrap();
            (f.event, serde_json::from_str::<Value>(&f.data).unwrap())
        };
        let (e, v) = parse(sse_error_frame(ApiDialect::AnthropicMessages, "cut"));
        assert_eq!(e.as_deref(), Some("error"));
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "api_error");
        assert_eq!(v["error"]["message"], "cut");
        let (e, v) = parse(sse_error_frame(ApiDialect::OpenaiChat, "cut"));
        assert_eq!(e, None);
        assert_eq!(v["error"]["type"], "upstream_error");
        assert_eq!(v["error"]["message"], "cut");
        let (e, v) = parse(sse_error_frame(ApiDialect::OpenaiResponses, "cut"));
        assert_eq!(e.as_deref(), Some("error"));
        assert_eq!(v["type"], "error");
        assert_eq!(v["code"], "upstream_error");
        assert!(v.get("sequence_number").is_none());
        let (e, v) = parse(sse_error_frame(ApiDialect::GeminiNative, "cut"));
        assert_eq!(e, None);
        assert_eq!(v["error"]["status"], "UNAVAILABLE");
        assert_eq!(v["error"]["code"], 503);
        assert_eq!(v["error"]["message"], "cut");
    }

    #[test]
    fn gemini_policy_reasons_are_refusals() {
        for r in [
            "content_filter",
            "SAFETY",
            "refusal",
            "PROHIBITED_CONTENT",
            "BLOCKLIST",
            "SPII",
            "RECITATION",
            "IMAGE_SAFETY",
            "IMAGE_PROHIBITED_CONTENT",
            "IMAGE_RECITATION",
        ] {
            assert_eq!(norm_stop(r), "refusal", "{r}");
        }
        assert_eq!(norm_stop("STOP"), "end_turn");
        assert_eq!(norm_stop("MAX_TOKENS"), "max_tokens");
    }

    fn content_free_refusal() -> Vec<StreamEvent> {
        vec![
            StreamEvent::MessageStart {
                id: Some("m1".into()),
                model: None,
            },
            StreamEvent::Usage {
                usage: Usage {
                    input_tokens: 9,
                    ..Default::default()
                },
            },
            StreamEvent::Stop {
                reason: "refusal".into(),
            },
        ]
    }

    #[test]
    fn content_free_refusal_assembles_for_every_client() {
        let evs = content_free_refusal();
        let a = assemble(ApiDialect::AnthropicMessages, "m", &evs);
        assert_eq!(a["stop_reason"], "refusal");
        assert_eq!(a["content"], json!([]));
        let c = assemble(ApiDialect::OpenaiChat, "m", &evs);
        assert_eq!(c["choices"][0]["finish_reason"], "content_filter");
        let r = assemble(ApiDialect::OpenaiResponses, "m", &evs);
        assert_eq!(r["status"], "incomplete");
        assert_eq!(r["incomplete_details"]["reason"], "content_filter");
    }

    #[test]
    fn content_free_refusal_streams_for_every_client() {
        let evs = content_free_refusal();
        let stream = |client: ApiDialect| {
            let mut w = writer_for_producer(client, "m", pill_router_core::ModelFamily::Claude);
            let mut s = String::new();
            for e in &evs {
                for b in w.write(e) {
                    s.push_str(&String::from_utf8_lossy(&b));
                }
            }
            for b in w.finish() {
                s.push_str(&String::from_utf8_lossy(&b));
            }
            crate::sse::SseParser::new()
                .push(s.as_bytes())
                .into_iter()
                .filter_map(|f| serde_json::from_str::<Value>(&f.data).ok())
                .collect::<Vec<Value>>()
        };
        let a = stream(ApiDialect::AnthropicMessages);
        assert!(
            a.iter()
                .any(|f| f["type"] == "message_delta" && f["delta"]["stop_reason"] == "refusal"),
            "{a:?}"
        );
        let c = stream(ApiDialect::OpenaiChat);
        assert!(
            c.iter()
                .any(|f| f["choices"][0]["finish_reason"] == "content_filter"),
            "{c:?}"
        );
        let r = stream(ApiDialect::OpenaiResponses);
        assert!(
            !r.iter().any(|f| f["type"] == "response.completed"),
            "{r:?}"
        );
        let done = r
            .iter()
            .find(|f| f["type"] == "response.incomplete")
            .expect("final response event");
        assert_eq!(done["response"]["status"], "incomplete");
        assert_eq!(
            done["response"]["incomplete_details"]["reason"],
            "content_filter"
        );
    }

    #[test]
    fn end_turn_responses_shape_is_unchanged() {
        let ok = assemble(
            ApiDialect::OpenaiResponses,
            "m",
            &[StreamEvent::Stop {
                reason: "end_turn".into(),
            }],
        );
        assert_eq!(ok["status"], "completed");
        assert!(ok.get("incomplete_details").is_none(), "{ok}");
    }
}
