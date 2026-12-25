//! Gemini native `generateContent` / `streamGenerateContent` (upstream only).

use serde_json::{Value, json};
use std::collections::HashMap;

use super::{Decoder, effort_is_none, norm_stop, thinking_budget};
use crate::canonical::{
    CanonicalRequest, ContentPart, ImageSource, Role, StreamEvent, Usage, classify_error_text,
};
use crate::sse::SseFrame;
use crate::thinking::GEMINI_SKIP_SIGNATURE;

/// Whether `upstream_model` takes `thinkingBudget: 0` as "do not think":
/// Gemini 2.5 Flash, which thinks unless told not to, and 2.5 Flash-Lite,
/// which does not think by default but may be configured to (the explicit 0
/// keeps it off either way). 2.5 Pro cannot turn thinking off at all.
fn thinking_off_needs_zero_budget(upstream_model: &str) -> bool {
    let lower = upstream_model.trim().to_ascii_lowercase();
    let id = lower.rsplit('/').next().unwrap_or_default();
    id.starts_with("gemini-2.5-flash") && !id.starts_with("gemini-2.5-flash-image")
}

/// `upstream_model` as one URL path segment: RFC 3986 unreserved bytes and
/// `:@+` pass through, everything else (`/ ? # % \`, whitespace, non-ASCII)
/// is percent-encoded, so a model id can never change the path, add a query
/// or drop the `:generateContent` verb.
pub fn encode_model_segment(upstream_model: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(upstream_model.len());
    for b in upstream_model.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b':' | b'@' | b'+')
        {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0f)]));
        }
    }
    out
}

/// Request path relative to the provider base URL.
pub fn path(upstream_model: &str, stream: bool) -> String {
    let model = encode_model_segment(upstream_model);
    if stream {
        format!("/v1beta/models/{model}:streamGenerateContent?alt=sse")
    } else {
        format!("/v1beta/models/{model}:generateContent")
    }
}

pub fn build_request(
    req: &CanonicalRequest,
    upstream_model: &str,
) -> Result<Value, super::BuildError> {
    // functionResponse needs the function name: recover it from earlier tool calls.
    let mut names: HashMap<&str, &str> = HashMap::new();
    for m in &req.messages {
        for p in &m.content {
            if let ContentPart::ToolUse { id, name, .. } = p {
                names.insert(id.as_str(), name.as_str());
            }
        }
    }
    let mut contents = Vec::new();
    // The parts of the user messages since the last model content sent
    // (a model turn with no Gemini part sends none), one list per message
    // ([`push_user_run`]).
    let mut run: Vec<Vec<Value>> = Vec::new();
    for m in &req.messages {
        let mut parts = Vec::new();
        for p in &m.content {
            match p {
                // An empty text part is not sent (whitespace is), so a
                // model turn holding only empty text adds no content and
                // ends no run, as on chat.
                ContentPart::Text { text } if text.is_empty() => {}
                ContentPart::Text { text } => parts.push(json!({"text": text})),
                ContentPart::Image { source } => match source {
                    ImageSource::Base64 { media_type, data } => {
                        parts.push(json!({"inlineData": {"mimeType": media_type, "data": data}}))
                    }
                    ImageSource::Url { url } => parts.push(json!({"fileData": {"fileUri": url}})),
                },
                ContentPart::Media { kind, source, .. } => {
                    parts.push(super::media_wire::gemini_part(*kind, source)?)
                }
                // Gemini thought parts are only replayed when they carry a signature.
                ContentPart::Thinking {
                    text,
                    signature: Some(sig),
                } => parts.push(json!({"text": text, "thought": true, "thoughtSignature": sig})),
                ContentPart::Thinking { .. } => {}
                ContentPart::ToolUse {
                    name,
                    input,
                    signature,
                    ..
                } => {
                    // Gemini 3 rejects replayed function calls without the
                    // `thoughtSignature` it attached to them. Calls with no
                    // signature for this family (another family produced them,
                    // or it was stripped) get Google's documented placeholder.
                    let sig = signature.as_deref().unwrap_or(GEMINI_SKIP_SIGNATURE);
                    parts.push(json!({
                        "functionCall": {"name": name, "args": input},
                        "thoughtSignature": sig
                    }))
                }
                ContentPart::ToolResult {
                    tool_use_id, content, ..
                } => parts.push(json!({"functionResponse": {
                    "name": names.get(tool_use_id.as_str()).copied().unwrap_or(tool_use_id.as_str()),
                    "response": {"content": content}
                }})),
            }
        }
        match m.role {
            Role::User => run.push(parts),
            // A model turn with no Gemini part (only unsigned thinking, say)
            // ends no run: the user messages around it stay one run, so the
            // `functionResponse` parts answering one model turn still go in
            // one content (G1).
            Role::Assistant if parts.is_empty() => {}
            Role::Assistant => {
                push_user_run(&mut contents, std::mem::take(&mut run));
                contents.push(json!({"role": "model", "parts": parts}));
            }
        }
    }
    push_user_run(&mut contents, run);
    let mut gen_cfg = serde_json::Map::new();
    if let Some(m) = req.max_tokens {
        gen_cfg.insert("maxOutputTokens".into(), json!(m));
    }
    if let Some(t) = req.temperature {
        gen_cfg.insert("temperature".into(), json!(t));
    }
    if let Some(b) = req.thinking.as_ref().and_then(thinking_budget) {
        gen_cfg.insert(
            "thinkingConfig".into(),
            json!({"thinkingBudget": b, "includeThoughts": true}),
        );
    } else if req
        .thinking
        .as_ref()
        .and_then(|t| t.get("effort"))
        .and_then(Value::as_str)
        .is_some_and(effort_is_none)
        && thinking_off_needs_zero_budget(upstream_model)
    {
        // 2.5 Flash thinks by default, so leaving the config out would not
        // turn thinking off; the explicit 0 is valid on Flash-Lite too.
        gen_cfg.insert("thinkingConfig".into(), json!({"thinkingBudget": 0}));
    }
    let mut out = json!({"contents": contents});
    if let Some(s) = &req.system {
        out["systemInstruction"] = json!({"parts": [{"text": s}]});
    }
    if !gen_cfg.is_empty() {
        out["generationConfig"] = Value::Object(gen_cfg);
    }
    // Gemini has no one-call-per-turn setting, so a client's
    // `parallel_tool_calls: false` ([`CanonicalRequest::parallel_tool_calls`])
    // is dropped here, as every `tool_choice` is (no `toolConfig` is sent).
    if !req.tools.is_empty() {
        out["tools"] = json!([{"functionDeclarations": req.tools.iter().map(|t| json!({
            "name": t.name, "description": t.description, "parameters": t.input_schema
        })).collect::<Vec<_>>()}]);
    }
    Ok(out)
}

/// Remove `generationConfig.maxOutputTokens` from a translated Gemini body,
/// and `generationConfig` itself when that leaves it empty. For routes with
/// `image_generation`: Gemini image models such as Nano Banana 3 can refuse
/// an output-token cap with a 400 (`/v1/images` never sends one). Nothing
/// else in the body changes.
pub fn drop_output_cap(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let Some(cfg) = obj
        .get_mut("generationConfig")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    cfg.remove("maxOutputTokens");
    if cfg.is_empty() {
        obj.remove("generationConfig");
    }
}

/// Push the `user` contents of `run`, the parts of the canonical user
/// messages since the last model content sent (one list per message),
/// onto `contents`. Gemini answers a model turn's N `functionCall` parts
/// with a content of exactly N `functionResponse` parts and nothing else:
/// a sibling part (a lifted tool-result image, text, media) breaks the
/// count, a 400 INVALID_ARGUMENT, and so do responses split over two
/// contents. So a run with any `functionResponse` becomes one `user`
/// content of all its `functionResponse` parts, in order (G1), then one
/// `user` content of every other part, in source order, when there is any
/// (G2). A run with none keeps one content per message (Gemini takes
/// consecutive same-role contents); an empty message adds none.
fn push_user_run(contents: &mut Vec<Value>, run: Vec<Vec<Value>>) {
    let is_response = |p: &Value| p.get("functionResponse").is_some();
    if !run.iter().flatten().any(is_response) {
        for parts in run.into_iter().filter(|p| !p.is_empty()) {
            contents.push(json!({"role": "user", "parts": parts}));
        }
        return;
    }
    let (responses, others): (Vec<Value>, Vec<Value>) =
        run.into_iter().flatten().partition(is_response);
    contents.push(json!({"role": "user", "parts": responses}));
    if !others.is_empty() {
        contents.push(json!({"role": "user", "parts": others}));
    }
}

fn usage_from(u: &Value) -> Usage {
    let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let cached = g("cachedContentTokenCount");
    let thoughts = g("thoughtsTokenCount");
    Usage {
        input_tokens: g("promptTokenCount").saturating_sub(cached),
        output_tokens: g("candidatesTokenCount").saturating_add(thoughts),
        reasoning_tokens: thoughts,
        cache_read_tokens: cached,
        cache_write_tokens: 0,
        ..Default::default()
    }
}

fn error_from(e: &Value) -> StreamEvent {
    let status = e.get("status").and_then(Value::as_str).unwrap_or("error");
    let message = e.get("message").and_then(Value::as_str).unwrap_or(status);
    StreamEvent::Error {
        kind: classify_error_text(status, message),
        message: format!("{status}: {message}"),
    }
}

#[derive(Default)]
pub struct GeminiDecoder {
    started: bool,
    calls: u64,
}

impl GeminiDecoder {
    fn chunk(&mut self, v: &Value) -> Vec<StreamEvent> {
        if let Some(e) = v.get("error") {
            return vec![error_from(e)];
        }
        let mut out = Vec::new();
        if !self.started {
            self.started = true;
            out.push(StreamEvent::MessageStart {
                id: v
                    .get("responseId")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                model: v
                    .get("modelVersion")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        }
        for cand in v
            .get("candidates")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .take(1)
        {
            for part in cand
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    if part.get("thought").and_then(Value::as_bool) == Some(true) {
                        out.push(StreamEvent::ThinkingDelta {
                            text: t.to_string(),
                        });
                    } else if !t.is_empty() {
                        out.push(StreamEvent::TextDelta {
                            text: t.to_string(),
                        });
                    }
                }
                if let Some(fc) = part.get("functionCall") {
                    self.calls += 1;
                    let id = fc
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("call_{}", self.calls));
                    out.push(StreamEvent::ToolCallStart {
                        id: id.clone(),
                        name: fc
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    });
                    out.push(StreamEvent::ToolCallDelta {
                        id,
                        arguments: fc
                            .get("args")
                            .cloned()
                            .unwrap_or_else(|| json!({}))
                            .to_string(),
                    });
                }
                // Interim "thought images" are drafts, not the answer.
                let thought = part.get("thought").and_then(Value::as_bool) == Some(true);
                if let Some(d) = part.get("inlineData").filter(|_| !thought) {
                    out.push(StreamEvent::ImageOutput {
                        media_type: d
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .unwrap_or("image/png")
                            .into(),
                        data: d
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .into(),
                    });
                }
                let sig = part.get("thoughtSignature").or_else(|| {
                    part.get("functionCall")
                        .and_then(|fc| fc.get("thoughtSignature"))
                });
                if let Some(sig) = sig.and_then(Value::as_str) {
                    out.push(StreamEvent::SignatureDelta {
                        signature: sig.to_string(),
                    });
                }
            }
            if let Some(r) = cand.get("finishReason").and_then(Value::as_str) {
                if let Some(u) = v.get("usageMetadata") {
                    out.push(StreamEvent::Usage {
                        usage: usage_from(u),
                    });
                }
                let reason = if self.calls > 0 && r == "STOP" {
                    "tool_use".to_string()
                } else {
                    norm_stop(r)
                };
                out.push(StreamEvent::Stop { reason });
                return out;
            }
        }
        if let Some(u) = v.get("usageMetadata") {
            out.push(StreamEvent::Usage {
                usage: usage_from(u),
            });
        }
        // A prompt blocked for policy has no candidates, only a block reason.
        let no_candidates = v
            .get("candidates")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty);
        let blocked = v
            .get("promptFeedback")
            .and_then(|f| f.get("blockReason"))
            .and_then(Value::as_str)
            .is_some_and(|r| !r.is_empty());
        if no_candidates && blocked {
            out.push(StreamEvent::Stop {
                reason: "refusal".into(),
            });
        }
        out
    }
}

impl Decoder for GeminiDecoder {
    fn frame(&mut self, f: &SseFrame) -> Vec<StreamEvent> {
        match serde_json::from_str::<Value>(&f.data) {
            Ok(v) => self.chunk(&v),
            Err(_) => Vec::new(),
        }
    }
}

pub fn decode_json(v: &Value) -> Vec<StreamEvent> {
    let mut d = GeminiDecoder::default();
    match v {
        Value::Array(items) => items.iter().flat_map(|i| d.chunk(i)).collect(),
        other => d.chunk(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::CanonMessage;

    #[test]
    fn path_percent_encodes_the_model_segment() {
        assert_eq!(
            path("gemini-2.5-pro", false),
            "/v1beta/models/gemini-2.5-pro:generateContent"
        );
        assert_eq!(
            path("gemini-x/../../v1beta/cachedContents?", false),
            "/v1beta/models/gemini-x%2F..%2F..%2Fv1beta%2FcachedContents%3F:generateContent"
        );
        assert_eq!(
            path("m?alt=json#f", true),
            "/v1beta/models/m%3Falt%3Djson%23f:streamGenerateContent?alt=sse"
        );
        assert_eq!(encode_model_segment("a%2Fb\\c d"), "a%252Fb%5Cc%20d");
        assert_eq!(encode_model_segment("m:v@1+x~y_z"), "m:v@1+x~y_z");
        assert_eq!(encode_model_segment("caf\u{e9}"), "caf%C3%A9");
    }

    #[test]
    fn absurd_token_counts_saturate() {
        let u = usage_from(&json!({
            "candidatesTokenCount": u64::MAX,
            "thoughtsTokenCount": 8,
        }));
        assert_eq!(u.output_tokens, u64::MAX);
        assert_eq!(u.reasoning_tokens, 8);
    }

    #[test]
    fn drop_output_cap_removes_only_the_cap() {
        let mut both = json!({"contents": [], "generationConfig": {
            "maxOutputTokens": 64, "temperature": 0.5,
            "thinkingConfig": {"thinkingBudget": 128, "includeThoughts": true}
        }});
        drop_output_cap(&mut both);
        assert_eq!(
            both,
            json!({"contents": [], "generationConfig": {
                "temperature": 0.5,
                "thinkingConfig": {"thinkingBudget": 128, "includeThoughts": true}
            }})
        );
        let mut only = json!({"contents": [], "generationConfig": {"maxOutputTokens": 64}});
        drop_output_cap(&mut only);
        assert_eq!(only, json!({"contents": []}));
        let mut none = json!({"contents": []});
        drop_output_cap(&mut none);
        assert_eq!(none, json!({"contents": []}));
        // The builder itself still sends the cap.
        let req = CanonicalRequest {
            max_tokens: Some(64),
            ..Default::default()
        };
        assert_eq!(
            build_request(&req, "m").unwrap()["generationConfig"]["maxOutputTokens"],
            64
        );
    }

    #[test]
    fn effort_none_sends_a_zero_budget_only_to_gemini_2_5_flash_and_flash_lite() {
        let req = |t: Value| CanonicalRequest {
            thinking: Some(t),
            ..Default::default()
        };
        let cfg = |r: &CanonicalRequest, m: &str| {
            build_request(r, m)
                .unwrap()
                .pointer("/generationConfig/thinkingConfig")
                .cloned()
        };
        let none = req(json!({"effort": "none"}));
        for m in [
            "gemini-2.5-flash",
            "gemini-2.5-flash-lite",
            "gemini-2.5-flash-preview-09-2025",
            "models/gemini-2.5-flash-lite",
            "google/Gemini-2.5-Flash",
        ] {
            assert_eq!(cfg(&none, m), Some(json!({"thinkingBudget": 0})), "{m}");
        }
        // 2.5 Pro cannot turn thinking off; others are left to their default.
        for m in [
            "gemini-2.5-pro",
            "gemini-2.5-flash-image",
            "gemini-3-flash",
            "glm-5",
        ] {
            assert_eq!(cfg(&none, m), None, "{m}");
        }
        // Any other effort keeps its budget, with thoughts included.
        assert_eq!(
            cfg(&req(json!({"effort": "low"})), "gemini-2.5-flash"),
            Some(json!({"thinkingBudget": 2_048, "includeThoughts": true}))
        );
        // No thinking asked for: no config at all.
        let plain = CanonicalRequest::default();
        assert_eq!(cfg(&plain, "gemini-2.5-flash"), None);
    }

    #[test]
    fn thought_images_are_skipped_and_answer_images_kept_in_order() {
        let v = json!({"candidates": [{"content": {"parts": [
            {"text": "planning layers", "thought": true},
            {"inlineData": {"mimeType": "image/png", "data": "RFJBRlQ="}, "thought": true},
            {"inlineData": {"mimeType": "image/svg+xml", "data": "PHN2Zz4="}},
            {"inlineData": {"mimeType": "image/png", "data": "UFJFVklFVw=="}, "thought": false}
        ]}, "finishReason": "STOP"}]});
        let evs = decode_json(&v);
        let images: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ImageOutput { media_type, data } => {
                    Some((media_type.as_str(), data.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            images,
            vec![("image/svg+xml", "PHN2Zz4="), ("image/png", "UFJFVklFVw==")]
        );
        assert!(evs.iter().any(
            |e| matches!(e, StreamEvent::ThinkingDelta { text } if text == "planning layers")
        ));
    }

    #[test]
    fn function_call_thought_signature_roundtrips() {
        let v = json!({"candidates": [{"content": {"parts": [
            {"functionCall": {"name": "f", "args": {"a": 1}}, "thoughtSignature": "sig-part"}
        ]}, "finishReason": "STOP"}]});
        let evs = decode_json(&v);
        let sig_after_call = evs.windows(3).any(|w| {
            matches!(&w[0], StreamEvent::ToolCallStart { name, .. } if name == "f")
                && matches!(&w[1], StreamEvent::ToolCallDelta { .. })
                && matches!(&w[2], StreamEvent::SignatureDelta { signature } if signature == "sig-part")
        });
        assert!(sig_after_call, "{evs:?}");

        // Nested placement is accepted too.
        let v = json!({"candidates": [{"content": {"parts": [
            {"functionCall": {"name": "g", "args": {}, "thoughtSignature": "sig-nested"}}
        ]}}]});
        assert!(decode_json(&v).iter().any(
            |e| matches!(e, StreamEvent::SignatureDelta { signature } if signature == "sig-nested")
        ));

        let req = CanonicalRequest {
            messages: vec![CanonMessage {
                role: Role::Assistant,
                content: vec![ContentPart::ToolUse {
                    id: "c1".into(),
                    name: "f".into(),
                    input: json!({"a": 1}),
                    signature: Some("sig-part".into()),
                }],
            }],
            ..Default::default()
        };
        let body = build_request(&req, "gemini-2.5-pro").unwrap();
        assert_eq!(
            body["contents"][0]["parts"][0]["thoughtSignature"],
            "sig-part"
        );
        assert_eq!(body["contents"][0]["parts"][0]["functionCall"]["name"], "f");
    }

    #[test]
    fn blocked_prompt_is_a_refusal_with_usage() {
        let v = json!({"promptFeedback": {"blockReason": "PROHIBITED_CONTENT"},
            "usageMetadata": {"promptTokenCount": 7}, "modelVersion": "g"});
        let evs = decode_json(&v);
        assert!(
            evs.iter().any(|e| matches!(e, StreamEvent::Usage { .. })),
            "{evs:?}"
        );
        assert_eq!(
            evs.last(),
            Some(&StreamEvent::Stop {
                reason: "refusal".into()
            })
        );
        assert!(evs.iter().any(StreamEvent::is_progress));
        // Streamed, with an explicit empty candidate list.
        let mut d = GeminiDecoder::default();
        let evs = d.chunk(&json!({"candidates": [],
            "promptFeedback": {"blockReason": "SAFETY"}}));
        assert!(evs.contains(&StreamEvent::Stop {
            reason: "refusal".into()
        }));
    }

    #[test]
    fn candidate_policy_finish_reasons_are_refusals() {
        for r in [
            "SAFETY",
            "PROHIBITED_CONTENT",
            "BLOCKLIST",
            "SPII",
            "RECITATION",
            "IMAGE_SAFETY",
            "IMAGE_PROHIBITED_CONTENT",
            "IMAGE_RECITATION",
        ] {
            let v = json!({"candidates": [{"content": {"parts": []}, "finishReason": r}]});
            assert!(
                decode_json(&v).contains(&StreamEvent::Stop {
                    reason: "refusal".into()
                }),
                "{r}"
            );
        }
    }

    #[test]
    fn feedback_without_a_block_reason_is_not_a_refusal() {
        let v = json!({"candidates": [{"content": {"parts": [{"text": "hi"}]},
            "finishReason": "STOP"}], "promptFeedback": {"safetyRatings": []}});
        assert!(
            !decode_json(&v)
                .iter()
                .any(|e| matches!(e, StreamEvent::Stop { reason } if reason == "refusal"))
        );
        let v = json!({"usageMetadata": {"promptTokenCount": 7}});
        assert!(
            !decode_json(&v)
                .iter()
                .any(|e| matches!(e, StreamEvent::Stop { .. }))
        );
    }
}
