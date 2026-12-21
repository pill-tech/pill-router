//! Thinking-block signature sanitizing (outbound) and capture (inbound).
//!
//! Signatures are tagged with the family of the model that *produced* them (the
//! upstream actually called, refined by the model the upstream reports), never
//! with the client's dialect. A signature only travels to a target of the same
//! family: on translated requests, on same-dialect passthrough bodies, and on
//! the way back to clients (see [`crate::dialect::writer_for_producer`]).
//!
//! Claude 5.5 and later also bind a thinking block to the account and model
//! that wrote it: replayed anywhere else it is rejected ("bound to a
//! different conversation"). For those targets ([`replay_binding`]) a block
//! goes back only when its capture recorded that same target and model (see
//! [`SignatureOrigin`]); anything else is stripped.

use pill_router_core::signatures::{
    SignatureNamespace, SignatureOrigin, ThoughtSignatureStore, signature_key,
};
use pill_router_core::{ApiDialect, ModelFamily, SubscriptionProvider};
use serde_json::Value;

use crate::canonical::{CanonicalRequest, ContentPart, StreamEvent};

/// Family whose signatures a dialect naturally carries.
pub fn dialect_family(d: ApiDialect) -> ModelFamily {
    match d {
        ApiDialect::AnthropicMessages => ModelFamily::Claude,
        ApiDialect::OpenaiChat | ApiDialect::OpenaiResponses => ModelFamily::Openai,
        ApiDialect::GeminiNative => ModelFamily::Gemini,
    }
}

/// Family of the model that will produce (or did produce) a response:
/// the upstream model id when it is recognizable, else the upstream wire
/// dialect, else the subscription provider.
pub fn producing_family(
    upstream_model: &str,
    upstream_dialect: Option<ApiDialect>,
    provider: Option<SubscriptionProvider>,
) -> ModelFamily {
    let f = ModelFamily::classify(upstream_model);
    if f != ModelFamily::Other {
        return f;
    }
    if let Some(d) = upstream_dialect {
        return dialect_family(d);
    }
    match provider {
        Some(SubscriptionProvider::ClaudeCode) => ModelFamily::Claude,
        Some(SubscriptionProvider::Codex) => ModelFamily::Openai,
        _ => ModelFamily::Other,
    }
}

/// A model id that classifies into `f` (store lookups are keyed by family).
fn family_probe_model(f: ModelFamily) -> Option<&'static str> {
    match f {
        ModelFamily::Claude => Some("claude"),
        ModelFamily::Gemini => Some("gemini"),
        ModelFamily::Openai => Some("gpt"),
        ModelFamily::Other => None,
    }
}

fn lookup_family(
    store: &ThoughtSignatureStore,
    ns: SignatureNamespace,
    family: ModelFamily,
    key: &str,
) -> Option<String> {
    let m = family_probe_model(family)?;
    store.lookup(ns, m, key).ok().flatten()
}

/// [`lookup_family`], with the stored signature's origin.
fn lookup_family_from(
    store: &ThoughtSignatureStore,
    ns: SignatureNamespace,
    family: ModelFamily,
    key: &str,
) -> Option<(String, Option<SignatureOrigin>)> {
    let m = family_probe_model(family)?;
    store.lookup_with_origin(ns, m, key).ok().flatten()
}

/// Store key for a signature bound to a tool call (Gemini `functionCall`).
pub fn tool_signature_key(id: &str, name: &str, arguments: &str) -> String {
    // Normalize the argument JSON so re-serialized client copies match.
    let args = serde_json::from_str::<Value>(arguments)
        .map(|v| v.to_string())
        .unwrap_or_else(|_| arguments.to_string());
    signature_key(&format!("tool\u{0}{id}\u{0}{name}\u{0}{args}"))
}

/// Placeholder `thoughtSignature` Google documents for replaying a Gemini
/// `functionCall` that has no signature from this model (for example a call
/// another model family produced). Gemini 3 rejects unsigned function calls.
pub const GEMINI_SKIP_SIGNATURE: &str = "skip_thought_signature_validator";

/// Whether an Anthropic `messages` array would be rejected with thinking on:
/// with extended thinking enabled, a final assistant turn that calls tools must
/// start with a (signed) `thinking` or `redacted_thinking` block. Stripping a
/// foreign or unsigned thinking block, or a turn another family produced
/// without thinking, leaves it without one.
pub fn anthropic_tool_turn_lacks_thinking(messages: &[Value]) -> bool {
    let Some(last) = messages
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
    else {
        return false;
    };
    let Some(blocks) = last.get("content").and_then(Value::as_array) else {
        return false;
    };
    let kind = |b: &Value| b.get("type").and_then(Value::as_str).map(str::to_string);
    let has_tool_use = blocks
        .iter()
        .any(|b| kind(b).as_deref() == Some("tool_use"));
    let starts_with_thinking = blocks
        .first()
        .and_then(kind)
        .is_some_and(|k| k == "thinking" || k == "redacted_thinking");
    has_tool_use && !starts_with_thinking
}

/// Whether a signature produced by `producer` may be replayed to `target`.
fn replayable(producer: ModelFamily, target: ModelFamily) -> bool {
    producer.compatible_with(&target)
}

/// The origin a thinking block must have been captured from to be replayed
/// to `upstream_model` on router target `target_key`: `Some` for Claude 5.5
/// and later, which reject thinking another account or model wrote; `None`
/// for targets that only check the family.
pub fn replay_binding(target_key: &str, upstream_model: &str) -> Option<SignatureOrigin> {
    let m = crate::dialect::anthropic::parse_claude_model(upstream_model)?;
    m.family?;
    let binds = match m.version? {
        (5, Some(minor)) => minor >= 5,
        (major, _) => major >= 6,
    };
    binds.then(|| SignatureOrigin {
        target: target_key.to_string(),
        model: upstream_model.to_string(),
    })
}

/// Whether two upstream model ids name the same model: the same Claude
/// family and version (so a dated or namespaced id matches its plain one),
/// else the same id.
fn same_model(a: &str, b: &str) -> bool {
    use crate::dialect::anthropic::parse_claude_model;
    match (parse_claude_model(a), parse_claude_model(b)) {
        (Some(x), Some(y)) if x.family.is_some() && x.version.is_some() => x == y,
        _ => a.trim().eq_ignore_ascii_case(b.trim()),
    }
}

/// Whether a block captured from `origin` may go to a target bound to
/// `bound` (any block may when the target is not bound).
fn origin_allows(origin: Option<&SignatureOrigin>, bound: Option<&SignatureOrigin>) -> bool {
    match bound {
        None => true,
        Some(b) => origin.is_some_and(|o| o.target == b.target && same_model(&o.model, &b.model)),
    }
}

/// Prepare thinking blocks and tool calls for a `target`-family upstream:
/// - a signature stored for this exact thinking text (or tool call) and the
///   target family wins;
/// - a client-supplied signature is only kept when its producing family (as
///   recorded at capture, else the client's dialect family) matches the target
///   (never Claude -> Gemini or the reverse);
/// - for a `bound` target (see [`replay_binding`]) a thinking signature,
///   stored or client-supplied, is only kept when it was captured from that
///   target and model;
/// - everything else is stripped (the dialect serializer then drops unsigned
///   blocks where the upstream requires signatures).
pub fn sanitize_signatures(
    req: &mut CanonicalRequest,
    target: ModelFamily,
    bound: Option<&SignatureOrigin>,
    ns: SignatureNamespace,
    store: &ThoughtSignatureStore,
) -> usize {
    let origin = req.origin.map(dialect_family).unwrap_or(ModelFamily::Other);
    let mut injected = 0;
    for m in &mut req.messages {
        for p in &mut m.content {
            match p {
                ContentPart::Thinking { text, signature } => {
                    let key = signature_key(text);
                    match lookup_family_from(store, ns, target, &key)
                        .filter(|(_, o)| origin_allows(o.as_ref(), bound))
                    {
                        Some((sig, _)) => {
                            if signature.as_deref() != Some(sig.as_str()) {
                                injected += 1;
                            }
                            *signature = Some(sig);
                        }
                        None => {
                            if let Some(sig) = signature.as_deref() {
                                let producer =
                                    store.producing_family(ns, &key, sig).unwrap_or(origin);
                                let bound_ok = bound.is_none()
                                    || origin_allows(store.origin(ns, &key, sig).as_ref(), bound);
                                if !replayable(producer, target) || !bound_ok {
                                    *signature = None;
                                }
                            }
                        }
                    }
                }
                ContentPart::ToolUse {
                    id,
                    name,
                    input,
                    signature,
                } => {
                    let key = tool_signature_key(id, name, &input.to_string());
                    *signature = match lookup_family(store, ns, target, &key) {
                        Some(sig) => {
                            injected += 1;
                            Some(sig)
                        }
                        None => signature.take().filter(|sig| {
                            store
                                .producing_family(ns, &key, sig)
                                .is_some_and(|f| replayable(f, target))
                        }),
                    };
                }
                _ => {}
            }
        }
    }
    injected
}

/// Sanitize a same-dialect passthrough body in place before it is forwarded to
/// a `target`-family upstream. Returns how many blocks were changed.
///
/// - Anthropic `thinking` blocks keep their signature only when it was produced
///   by the target family (or is an unknown client signature and the target is
///   Claude); a stored target-family signature is injected when available;
///   blocks left unsigned are removed (Anthropic rejects unsigned thinking).
///   `redacted_thinking` blocks only go to Claude targets.
///   For a `bound` target (see [`replay_binding`]) a `thinking` block is
///   kept, or given a stored signature, only when that signature was
///   captured from the same target and model; `redacted_thinking` carries
///   no capture to check, so it is removed.
///   If that leaves the final tool-calling assistant turn without a leading
///   thinking block, the request's `thinking` is removed (see
///   [`anthropic_tool_turn_lacks_thinking`]): never set to `disabled`, and
///   an `output_config.effort` stays, so a model that thinks by default
///   keeps its effort.
/// - OpenAI Responses `reasoning` items with foreign `encrypted_content` are
///   removed.
pub fn sanitize_passthrough_json(
    body: &mut Value,
    dialect: ApiDialect,
    target: ModelFamily,
    bound: Option<&SignatureOrigin>,
    ns: SignatureNamespace,
    store: &ThoughtSignatureStore,
) -> usize {
    let native = dialect_family(dialect);
    let mut changed = 0;
    match dialect {
        ApiDialect::AnthropicMessages => {
            let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) else {
                return 0;
            };
            for m in msgs.iter_mut() {
                let Some(blocks) = m.get_mut("content").and_then(Value::as_array_mut) else {
                    continue;
                };
                let before = blocks.len();
                let mut edits = 0;
                blocks.retain_mut(|b| match b.get("type").and_then(Value::as_str) {
                    Some("thinking") => {
                        let text = b
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let key = signature_key(&text);
                        let current = b
                            .get("signature")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let keep = current.as_deref().is_some_and(|sig| {
                            let producer = store.producing_family(ns, &key, sig).unwrap_or(native);
                            replayable(producer, target)
                                && (bound.is_none()
                                    || origin_allows(store.origin(ns, &key, sig).as_ref(), bound))
                        });
                        if keep {
                            return true;
                        }
                        match lookup_family_from(store, ns, target, &key)
                            .filter(|(_, o)| origin_allows(o.as_ref(), bound))
                        {
                            Some((sig, _)) => {
                                b["signature"] = Value::String(sig);
                                edits += 1;
                                true
                            }
                            None => false,
                        }
                    }
                    Some("redacted_thinking") => target == ModelFamily::Claude && bound.is_none(),
                    _ => true,
                });
                changed += edits + (before - blocks.len());
            }
            let lacks_thinking = anthropic_tool_turn_lacks_thinking(msgs);
            let thinking_on = body
                .get("thinking")
                .is_some_and(|t| t.get("type").and_then(Value::as_str) != Some("disabled"));
            if thinking_on
                && lacks_thinking
                && let Some(o) = body.as_object_mut()
            {
                o.remove("thinking");
                changed += 1;
            }
        }
        ApiDialect::OpenaiResponses => {
            let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
                return 0;
            };
            let before = items.len();
            items.retain(|it| {
                if it.get("type").and_then(Value::as_str) != Some("reasoning") {
                    return true;
                }
                let Some(sig) = it.get("encrypted_content").and_then(Value::as_str) else {
                    return true;
                };
                let text: String = it
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|s| {
                        s.iter()
                            .filter_map(|x| x.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default();
                let producer = store
                    .producing_family(ns, &signature_key(&text), sig)
                    .unwrap_or(native);
                replayable(producer, target)
            });
            changed += before - items.len();
        }
        ApiDialect::OpenaiChat | ApiDialect::GeminiNative => {}
    }
    changed
}

/// Error-ledger kind of an upstream `400` that refused replayed thinking as
/// another conversation's or account's, retried once without it.
pub const THINKING_REPLAY_REJECTED: &str = "thinking_replay_rejected";

/// Whether an upstream error text says a replayed thinking block (or its
/// signature) belongs to a different conversation, account or model, as
/// Claude 5.5+ answer thinking captured elsewhere.
pub fn rejects_replayed_thinking(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    (t.contains("thinking") || t.contains("signature"))
        && [
            "bound to a different",
            "different conversation",
            "different account",
            "different organization",
            "different model",
        ]
        .iter()
        .any(|p| t.contains(p))
}

/// The Anthropic body to resend once after [`rejects_replayed_thinking`]:
/// every `thinking` and `redacted_thinking` block removed, and the request's
/// `thinking` removed too when the final tool-calling turn is then left
/// without one (see [`anthropic_tool_turn_lacks_thinking`]); never set to
/// `disabled`, and `output_config.effort` stays. `None` for other dialects
/// or a body with no such block.
pub fn strip_replayed_thinking(body: &Value, dialect: ApiDialect) -> Option<Value> {
    if dialect != ApiDialect::AnthropicMessages {
        return None;
    }
    let mut out = body.clone();
    let msgs = out.get_mut("messages")?.as_array_mut()?;
    let mut removed = 0;
    for m in msgs.iter_mut() {
        let Some(blocks) = m.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let before = blocks.len();
        blocks.retain(|b| {
            !matches!(
                b.get("type").and_then(Value::as_str),
                Some("thinking" | "redacted_thinking")
            )
        });
        removed += before - blocks.len();
    }
    if removed == 0 {
        return None;
    }
    // A turn left with no content at all is dropped: Anthropic rejects empty content.
    msgs.retain(|m| {
        m.get("content")
            .and_then(Value::as_array)
            .is_none_or(|c| !c.is_empty())
    });
    let lacks = anthropic_tool_turn_lacks_thinking(msgs);
    let thinking_on = out
        .get("thinking")
        .is_some_and(|t| t.get("type").and_then(Value::as_str) != Some("disabled"));
    if lacks
        && thinking_on
        && let Some(o) = out.as_object_mut()
    {
        o.remove("thinking");
    }
    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Last {
    None,
    Thinking,
    Tool,
}

/// Tracks streamed thinking text and tool calls and captures signatures (tagged
/// with the producing family) as they complete.
#[derive(Debug)]
pub struct SignatureCapture {
    family: ModelFamily,
    /// The target and model this response comes from, recorded with each
    /// capture (see [`replay_binding`]).
    origin: Option<SignatureOrigin>,
    thinking: String,
    tool: Option<(String, String, String)>,
    last: Last,
    pub captured: usize,
}

impl Default for SignatureCapture {
    fn default() -> Self {
        Self::new(ModelFamily::Other)
    }
}

impl SignatureCapture {
    /// `family`: the producing family expected for this response. A model the
    /// upstream reports in its first event refines it.
    pub fn new(family: ModelFamily) -> Self {
        Self {
            family,
            origin: None,
            thinking: String::new(),
            tool: None,
            last: Last::None,
            captured: 0,
        }
    }

    /// Record `origin` (the target and upstream model answering) with every
    /// capture.
    pub fn with_origin(mut self, origin: SignatureOrigin) -> Self {
        self.origin = Some(origin);
        self
    }

    pub fn family(&self) -> ModelFamily {
        self.family
    }

    pub fn observe(
        &mut self,
        ev: &StreamEvent,
        ns: SignatureNamespace,
        store: &ThoughtSignatureStore,
    ) {
        match ev {
            StreamEvent::MessageStart { model: Some(m), .. } => {
                let f = ModelFamily::classify(m);
                if f != ModelFamily::Other {
                    self.family = f;
                }
            }
            StreamEvent::ThinkingDelta { text } => {
                self.thinking.push_str(text);
                self.last = Last::Thinking;
            }
            StreamEvent::ToolCallStart { id, name } => {
                self.tool = Some((id.clone(), name.clone(), String::new()));
                self.last = Last::Tool;
            }
            StreamEvent::ToolCallDelta { id, arguments } => {
                if let Some((tid, _, args)) = &mut self.tool
                    && tid == id
                {
                    args.push_str(arguments);
                }
            }
            StreamEvent::SignatureDelta { signature } => {
                let key = if self.last == Last::Tool {
                    self.tool
                        .take()
                        .map(|(id, name, args)| tool_signature_key(&id, &name, &args))
                } else if !self.thinking.is_empty() {
                    let k = signature_key(&self.thinking);
                    self.thinking.clear();
                    Some(k)
                } else {
                    None
                };
                self.last = Last::None;
                if let Some(key) = key
                    && store
                        .capture_from(ns, self.family, &key, signature, self.origin.as_ref())
                        .unwrap_or(false)
                {
                    self.captured += 1;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::{CanonMessage, Role};
    use serde_json::json;

    fn ev_thinking(t: &str) -> StreamEvent {
        StreamEvent::ThinkingDelta { text: t.into() }
    }
    fn ev_sig(s: &str) -> StreamEvent {
        StreamEvent::SignatureDelta {
            signature: s.into(),
        }
    }

    #[test]
    fn capture_uses_producing_family_not_client_dialect() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Private;
        // A Gemini model served through an Anthropic-dialect client.
        let mut c = SignatureCapture::new(producing_family(
            "gemini-4-neon",
            Some(ApiDialect::GeminiNative),
            None,
        ));
        c.observe(&ev_thinking("plan"), ns, &store);
        c.observe(&ev_sig("g-sig"), ns, &store);
        let k = signature_key("plan");
        assert_eq!(
            store.producing_family(ns, &k, "g-sig"),
            Some(ModelFamily::Gemini)
        );
        assert_eq!(store.lookup(ns, "claude-x", &k).unwrap(), None);
    }

    #[test]
    fn reported_model_refines_family() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Private;
        let mut c = SignatureCapture::new(producing_family(
            "custom-alias",
            Some(ApiDialect::AnthropicMessages),
            None,
        ));
        assert_eq!(c.family(), ModelFamily::Claude);
        c.observe(
            &StreamEvent::MessageStart {
                id: None,
                model: Some("gemini-3-flash".into()),
            },
            ns,
            &store,
        );
        assert_eq!(c.family(), ModelFamily::Gemini);
    }

    #[test]
    fn tool_call_signature_captured_and_injected_for_gemini_only() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Captured;
        let mut c = SignatureCapture::new(ModelFamily::Gemini);
        c.observe(&ev_thinking("unsigned thought"), ns, &store);
        c.observe(
            &StreamEvent::ToolCallStart {
                id: "call_1".into(),
                name: "f".into(),
            },
            ns,
            &store,
        );
        c.observe(
            &StreamEvent::ToolCallDelta {
                id: "call_1".into(),
                arguments: "{\"a\":1}".into(),
            },
            ns,
            &store,
        );
        c.observe(&ev_sig("fc-sig"), ns, &store);
        let mk = || CanonicalRequest {
            messages: vec![CanonMessage {
                role: Role::Assistant,
                content: vec![ContentPart::ToolUse {
                    id: "call_1".into(),
                    name: "f".into(),
                    input: json!({"a": 1}),
                    signature: None,
                }],
            }],
            origin: Some(ApiDialect::OpenaiChat),
            ..Default::default()
        };
        let mut r = mk();
        sanitize_signatures(&mut r, ModelFamily::Gemini, None, ns, &store);
        assert!(matches!(
            &r.messages[0].content[0],
            ContentPart::ToolUse { signature: Some(s), .. } if s == "fc-sig"
        ));
        let mut r = mk();
        sanitize_signatures(&mut r, ModelFamily::Claude, None, ns, &store);
        assert!(matches!(
            &r.messages[0].content[0],
            ContentPart::ToolUse {
                signature: None,
                ..
            }
        ));
    }

    #[test]
    fn translated_request_drops_known_foreign_signature() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Captured;
        let k = signature_key("t");
        store
            .capture_family(ns, ModelFamily::Gemini, &k, "g-sig")
            .unwrap();
        // The client (Anthropic dialect) echoes the Gemini signature back.
        let mut r = CanonicalRequest {
            messages: vec![CanonMessage {
                role: Role::Assistant,
                content: vec![ContentPart::Thinking {
                    text: "t".into(),
                    signature: Some("g-sig".into()),
                }],
            }],
            origin: Some(ApiDialect::AnthropicMessages),
            ..Default::default()
        };
        sanitize_signatures(&mut r, ModelFamily::Claude, None, ns, &store);
        assert!(matches!(
            &r.messages[0].content[0],
            ContentPart::Thinking {
                signature: None,
                ..
            }
        ));
    }

    #[test]
    fn passthrough_anthropic_body_strips_foreign_and_unsigned_thinking() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Captured;
        store
            .capture_family(ns, ModelFamily::Gemini, &signature_key("g"), "g-sig")
            .unwrap();
        store
            .capture_family(ns, ModelFamily::Claude, &signature_key("c"), "c-sig")
            .unwrap();
        store
            .capture_family(ns, ModelFamily::Claude, &signature_key("u"), "stored-c")
            .unwrap();
        let mut body = json!({"model": "claude-opus-5-5", "messages": [
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "g", "signature": "g-sig"},
                {"type": "thinking", "thinking": "c", "signature": "c-sig"},
                {"type": "thinking", "thinking": "u", "signature": ""},
                {"type": "thinking", "thinking": "lost"},
                {"type": "redacted_thinking", "data": "x"},
                {"type": "text", "text": "hi"}
            ]}
        ]});
        let n = sanitize_passthrough_json(
            &mut body,
            ApiDialect::AnthropicMessages,
            ModelFamily::Claude,
            None,
            ns,
            &store,
        );
        let blocks = body["messages"][0]["content"].as_array().unwrap();
        let kinds: Vec<_> = blocks
            .iter()
            .map(|b| {
                (
                    b["type"].as_str().unwrap().to_string(),
                    b.get("signature")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                )
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("thinking".into(), "c-sig".into()),
                ("thinking".into(), "stored-c".into()),
                ("redacted_thinking".into(), "".into()),
                ("text".into(), "".into()),
            ]
        );
        assert_eq!(n, 3);

        // Same body to a Gemini-family target behind an Anthropic-dialect API:
        // unknown Claude-native signatures and redacted thinking are dropped.
        let mut body = json!({"messages": [{"role": "assistant", "content": [
            {"type": "thinking", "thinking": "zz", "signature": "client-sig"},
            {"type": "redacted_thinking", "data": "x"},
            {"type": "text", "text": "hi"}
        ]}]});
        sanitize_passthrough_json(
            &mut body,
            ApiDialect::AnthropicMessages,
            ModelFamily::Gemini,
            None,
            ns,
            &store,
        );
        assert_eq!(body["messages"][0]["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn passthrough_responses_body_drops_foreign_reasoning() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Captured;
        store
            .capture_family(ns, ModelFamily::Claude, &signature_key("r"), "c-sig")
            .unwrap();
        let mut body = json!({"input": [
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "r"}], "encrypted_content": "c-sig"},
            {"type": "reasoning", "summary": [], "encrypted_content": "openai-blob"},
            {"type": "message", "role": "user", "content": "hi"}
        ]});
        let n = sanitize_passthrough_json(
            &mut body,
            ApiDialect::OpenaiResponses,
            ModelFamily::Openai,
            None,
            ns,
            &store,
        );
        assert_eq!(n, 1);
        assert_eq!(body["input"].as_array().unwrap().len(), 2);
        assert_eq!(body["input"][0]["encrypted_content"], "openai-blob");
    }

    /// A store whose captured entries survive only in SQLite: capacity-1 LRU
    /// with every entry evicted, or a fresh store over the same database.
    fn evicted_and_restarted_stores(
        captures: &[(ModelFamily, &str, &str)],
    ) -> [ThoughtSignatureStore; 2] {
        let db = pill_router_core::storage::Database::open_in_memory().unwrap();
        let ns = SignatureNamespace::Captured;
        let evicted = ThoughtSignatureStore::new(1, Some(db.clone()));
        for (family, text, sig) in captures {
            evicted
                .capture_family(ns, *family, &signature_key(text), sig)
                .unwrap();
        }
        evicted
            .capture_family(ns, ModelFamily::Claude, "evictor", "e-sig")
            .unwrap();
        let restarted = ThoughtSignatureStore::new(64, Some(db));
        [evicted, restarted]
    }

    #[test]
    fn foreign_signatures_stripped_after_eviction_and_restart() {
        let ns = SignatureNamespace::Captured;
        for store in evicted_and_restarted_stores(&[
            (ModelFamily::Gemini, "t", "g-sig"),
            (ModelFamily::Claude, "r", "c-sig"),
        ]) {
            // Translated: a Gemini signature echoed on an Anthropic request to Claude.
            let mut r = CanonicalRequest {
                messages: vec![CanonMessage {
                    role: Role::Assistant,
                    content: vec![ContentPart::Thinking {
                        text: "t".into(),
                        signature: Some("g-sig".into()),
                    }],
                }],
                origin: Some(ApiDialect::AnthropicMessages),
                ..Default::default()
            };
            sanitize_signatures(&mut r, ModelFamily::Claude, None, ns, &store);
            assert!(matches!(
                &r.messages[0].content[0],
                ContentPart::Thinking {
                    signature: None,
                    ..
                }
            ));

            // Passthrough Anthropic: the Gemini-signed thinking block is dropped.
            let mut body = json!({"messages": [{"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t", "signature": "g-sig"},
                {"type": "text", "text": "hi"}
            ]}]});
            let n = sanitize_passthrough_json(
                &mut body,
                ApiDialect::AnthropicMessages,
                ModelFamily::Claude,
                None,
                ns,
                &store,
            );
            assert_eq!(n, 1);
            let blocks = body["messages"][0]["content"].as_array().unwrap();
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0]["type"], "text");

            // Passthrough Responses: Claude-produced reasoning to an OpenAI target.
            let mut body = json!({"input": [
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "r"}], "encrypted_content": "c-sig"},
                {"type": "message", "role": "user", "content": "hi"}
            ]});
            let n = sanitize_passthrough_json(
                &mut body,
                ApiDialect::OpenaiResponses,
                ModelFamily::Openai,
                None,
                ns,
                &store,
            );
            assert_eq!(n, 1);
            assert_eq!(body["input"].as_array().unwrap().len(), 1);
            assert_eq!(body["input"][0]["type"], "message");
        }
    }

    /// A Gemini-produced tool-calling turn (foreign thinking, unsigned call)
    /// followed by its tool result, as the client replays it.
    fn cross_family_tool_turn(thinking: Option<Value>) -> CanonicalRequest {
        CanonicalRequest {
            messages: vec![
                CanonMessage {
                    role: Role::User,
                    content: vec![ContentPart::Text { text: "q".into() }],
                },
                CanonMessage {
                    role: Role::Assistant,
                    content: vec![
                        ContentPart::Thinking {
                            text: "gemini plan".into(),
                            signature: Some("g-sig".into()),
                        },
                        ContentPart::ToolUse {
                            id: "call_1".into(),
                            name: "f".into(),
                            input: json!({"a": 1}),
                            signature: Some("g-fc-sig".into()),
                        },
                    ],
                },
                CanonMessage {
                    role: Role::User,
                    content: vec![ContentPart::ToolResult {
                        tool_use_id: "call_1".into(),
                        content: "ok".into(),
                        is_error: false,
                    }],
                },
            ],
            thinking,
            origin: Some(ApiDialect::AnthropicMessages),
            ..Default::default()
        }
    }

    #[test]
    fn claude_target_disables_thinking_when_tool_turn_lost_its_thinking() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Captured;
        store
            .capture_family(
                ns,
                ModelFamily::Gemini,
                &signature_key("gemini plan"),
                "g-sig",
            )
            .unwrap();
        let mut r = cross_family_tool_turn(Some(json!({"budget_tokens": 4096})));
        sanitize_signatures(&mut r, ModelFamily::Claude, None, ns, &store);
        let body =
            crate::dialect::build_request(ApiDialect::AnthropicMessages, &r, "claude-opus-5-5")
                .unwrap();
        assert!(body.get("thinking").is_none(), "{body}");
        // Claude 5.5 thinks anyway: only the effort (4,096 → `low`) is kept.
        assert_eq!(body["output_config"], json!({"effort": "low"}), "{body}");
        let budget =
            crate::dialect::build_request(ApiDialect::AnthropicMessages, &r, "claude-sonnet-4-5")
                .unwrap();
        assert!(budget.get("thinking").is_none(), "{budget}");
        assert!(budget.get("output_config").is_none(), "{budget}");
        let turn = &body["messages"][1]["content"];
        assert_eq!(turn[0]["type"], "tool_use");
        assert!(!body.to_string().contains("g-sig"));

        // A Claude-signed leading thinking block keeps thinking on.
        store
            .capture_family(
                ns,
                ModelFamily::Claude,
                &signature_key("gemini plan"),
                "c-sig",
            )
            .unwrap();
        let mut r = cross_family_tool_turn(Some(json!({"budget_tokens": 4096})));
        sanitize_signatures(&mut r, ModelFamily::Claude, None, ns, &store);
        // Claude 5.5 takes adaptive thinking with an effort ...
        let body =
            crate::dialect::build_request(ApiDialect::AnthropicMessages, &r, "claude-opus-5-5")
                .unwrap();
        assert_eq!(body["thinking"], json!({"type": "adaptive"}), "{body}");
        assert_eq!(body["output_config"]["effort"], "low", "{body}");
        assert_eq!(body["messages"][1]["content"][0]["signature"], "c-sig");
        // ... and Claude 4.5 a thinking budget.
        let body =
            crate::dialect::build_request(ApiDialect::AnthropicMessages, &r, "claude-sonnet-4-5")
                .unwrap();
        assert_eq!(body["thinking"]["type"], "enabled", "{body}");
        assert_eq!(body["thinking"]["budget_tokens"], 4096, "{body}");
        assert!(body.get("output_config").is_none(), "{body}");
        assert_eq!(body["messages"][1]["content"][0]["signature"], "c-sig");
    }

    #[test]
    fn gemini_target_gets_placeholder_for_foreign_function_call_signature() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Captured;
        let key = tool_signature_key("call_1", "f", &json!({"a": 1}).to_string());
        store
            .capture_family(ns, ModelFamily::Claude, &key, "g-fc-sig")
            .unwrap();
        let mut r = cross_family_tool_turn(None);
        sanitize_signatures(&mut r, ModelFamily::Gemini, None, ns, &store);
        let body =
            crate::dialect::build_request(ApiDialect::GeminiNative, &r, "gemini-4-neon").unwrap();
        let parts = &body["contents"][1]["parts"];
        let call = parts
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p.get("functionCall").is_some())
            .unwrap();
        assert_eq!(call["functionCall"]["name"], "f");
        assert_eq!(call["thoughtSignature"], GEMINI_SKIP_SIGNATURE);
        assert!(!body.to_string().contains("g-fc-sig"));
    }

    #[test]
    fn passthrough_anthropic_drops_thinking_config_for_stripped_tool_turn() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Captured;
        store
            .capture_family(ns, ModelFamily::Gemini, &signature_key("g"), "g-sig")
            .unwrap();
        let mk = |sig: &str| {
            json!({"model": "claude-opus-5-5",
            "thinking": {"type": "enabled", "budget_tokens": 2048},
            "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "g", "signature": sig},
                    {"type": "tool_use", "id": "t1", "name": "f", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}
                ]}
            ]})
        };
        let mut body = mk("g-sig");
        sanitize_passthrough_json(
            &mut body,
            ApiDialect::AnthropicMessages,
            ModelFamily::Claude,
            None,
            ns,
            &store,
        );
        assert!(body.get("thinking").is_none(), "{body}");
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");

        // Unknown (client-native) Claude signature: kept, thinking stays on.
        let mut body = mk("native-c-sig");
        sanitize_passthrough_json(
            &mut body,
            ApiDialect::AnthropicMessages,
            ModelFamily::Claude,
            None,
            ns,
            &store,
        );
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["messages"][1]["content"][0]["type"], "thinking");
    }

    fn origin(target: &str, model: &str) -> SignatureOrigin {
        SignatureOrigin {
            target: target.into(),
            model: model.into(),
        }
    }

    /// An Anthropic follow-up turn replaying thinking `plan` signed `sig`
    /// (and a redacted block) before a tool call.
    fn replay_body(sig: &str) -> Value {
        json!({
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "high"},
            "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "plan", "signature": sig},
                    {"type": "redacted_thinking", "data": "opaque"},
                    {"type": "tool_use", "id": "t1", "name": "f", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}
                ]}
            ]
        })
    }

    fn block_types(body: &Value) -> Vec<String> {
        body["messages"][1]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn claude_5_5_and_later_bind_thinking_to_target_and_model() {
        for (model, binds) in [
            ("claude-opus-5-6", true),
            ("claude-sonnet-5-6", true),
            ("claude-opus-5-5", true),
            ("claude-sonnet-5-5", true),
            ("claude-haiku-5-5", true),
            ("anthropic/claude-opus-5.6", true),
            ("claude-opus-6", true),
            ("claude-opus-5", false),
            ("claude-sonnet-5", false),
            ("claude-fable-5-2", false),
            ("claude-opus-4-8", false),
            ("claude-mythos-preview", false),
            ("gemini-4-neon", false),
        ] {
            assert_eq!(
                replay_binding("acct:a", model),
                binds.then(|| origin("acct:a", model)),
                "{model}"
            );
        }
        assert!(same_model("claude-opus-5-6", "claude-opus-5-6-20261201"));
        assert!(same_model("claude-opus-5-6", "anthropic/claude-opus-5.6"));
        assert!(!same_model("claude-opus-5-6", "claude-sonnet-5-6"));
        assert!(!same_model("claude-opus-5-6", "claude-opus-5-5"));
        assert!(same_model("custom-x", "Custom-X"));
    }

    #[test]
    fn passthrough_replays_thinking_only_to_its_own_target_and_model() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Captured;
        let wrote = origin("acct:a", "claude-opus-5-6");
        store
            .capture_from(
                ns,
                ModelFamily::Claude,
                &signature_key("plan"),
                "sig-a",
                Some(&wrote),
            )
            .unwrap();
        let run = |target: &str, model: &str| {
            let mut body = replay_body("sig-a");
            let bound = replay_binding(target, model);
            sanitize_passthrough_json(
                &mut body,
                ApiDialect::AnthropicMessages,
                ModelFamily::Claude,
                bound.as_ref(),
                ns,
                &store,
            );
            body
        };
        // Same account and model (a dated id names the same model): kept.
        for model in ["claude-opus-5-6", "claude-opus-5-6-20261201"] {
            let body = run("acct:a", model);
            assert_eq!(block_types(&body), ["thinking", "tool_use"], "{model}");
            assert_eq!(body["messages"][1]["content"][0]["signature"], "sig-a");
            assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        }
        // Another account, or another model: stripped, effort only.
        for (target, model) in [
            ("acct:b", "claude-opus-5-6"),
            ("api:p", "claude-opus-5-6"),
            ("acct:a", "claude-sonnet-5-6"),
            ("acct:a", "claude-opus-5-5"),
        ] {
            let body = run(target, model);
            assert_eq!(block_types(&body), ["tool_use"], "{target} {model}");
            assert!(body.get("thinking").is_none(), "{target} {model}: {body}");
            assert_eq!(body["output_config"]["effort"], "high");
            assert!(!body.to_string().contains("disabled"));
        }
        // A signature never captured (or captured without an origin) is
        // stripped for a bound target.
        store
            .capture_family(ns, ModelFamily::Claude, &signature_key("old"), "sig-old")
            .unwrap();
        for sig in ["sig-unknown"] {
            let mut body = replay_body(sig);
            body["messages"][1]["content"][0]["thinking"] = json!("unseen");
            let bound = replay_binding("acct:a", "claude-opus-5-6");
            sanitize_passthrough_json(
                &mut body,
                ApiDialect::AnthropicMessages,
                ModelFamily::Claude,
                bound.as_ref(),
                ns,
                &store,
            );
            assert_eq!(block_types(&body), ["tool_use"], "{sig}");
        }
        let mut body = replay_body("sig-old");
        body["messages"][1]["content"][0]["thinking"] = json!("old");
        sanitize_passthrough_json(
            &mut body,
            ApiDialect::AnthropicMessages,
            ModelFamily::Claude,
            replay_binding("acct:a", "claude-opus-5-6").as_ref(),
            ns,
            &store,
        );
        assert_eq!(block_types(&body), ["tool_use"]);
        // A target that does not bind keeps the family rule: kept.
        let body = run("acct:b", "claude-opus-4-8");
        assert_eq!(
            block_types(&body),
            ["thinking", "redacted_thinking", "tool_use"]
        );
    }

    #[test]
    fn passthrough_injects_a_stored_signature_only_from_the_same_target() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Captured;
        store
            .capture_from(
                ns,
                ModelFamily::Claude,
                &signature_key("plan"),
                "sig-a",
                Some(&origin("acct:a", "claude-sonnet-5-6")),
            )
            .unwrap();
        // The client lost the signature.
        let run = |target: &str| {
            let mut body = replay_body("");
            sanitize_passthrough_json(
                &mut body,
                ApiDialect::AnthropicMessages,
                ModelFamily::Claude,
                replay_binding(target, "claude-sonnet-5-6").as_ref(),
                ns,
                &store,
            );
            body
        };
        let body = run("acct:a");
        assert_eq!(body["messages"][1]["content"][0]["signature"], "sig-a");
        let body = run("acct:b");
        assert_eq!(block_types(&body), ["tool_use"]);
    }

    #[test]
    fn translated_requests_replay_thinking_only_to_its_own_target_and_model() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Captured;
        store
            .capture_from(
                ns,
                ModelFamily::Claude,
                &signature_key("plan"),
                "sig-a",
                Some(&origin("acct:a", "claude-opus-5-6")),
            )
            .unwrap();
        let mk = |sig: Option<&str>| CanonicalRequest {
            messages: vec![CanonMessage {
                role: Role::Assistant,
                content: vec![ContentPart::Thinking {
                    text: "plan".into(),
                    signature: sig.map(str::to_string),
                }],
            }],
            origin: Some(ApiDialect::AnthropicMessages),
            ..Default::default()
        };
        let sig_of = |r: &CanonicalRequest| match &r.messages[0].content[0] {
            ContentPart::Thinking { signature, .. } => signature.clone(),
            _ => unreachable!(),
        };
        for (target, model, sig, want) in [
            ("acct:a", "claude-opus-5-6", Some("sig-a"), Some("sig-a")),
            // A lost signature is injected from the same target only.
            ("acct:a", "claude-opus-5-6", None, Some("sig-a")),
            ("acct:b", "claude-opus-5-6", Some("sig-a"), None),
            ("acct:b", "claude-opus-5-6", None, None),
            ("acct:a", "claude-sonnet-5-6", Some("sig-a"), None),
            // Not a binding target: the family rule alone.
            ("acct:b", "claude-opus-4-8", Some("sig-a"), Some("sig-a")),
        ] {
            let mut r = mk(sig);
            let bound = replay_binding(target, model);
            sanitize_signatures(&mut r, ModelFamily::Claude, bound.as_ref(), ns, &store);
            assert_eq!(sig_of(&r).as_deref(), want, "{target} {model} {sig:?}");
        }
    }

    #[test]
    fn capture_records_the_answering_target_and_model() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Captured;
        let mut c = SignatureCapture::new(ModelFamily::Claude)
            .with_origin(origin("api:p", "claude-sonnet-5-6"));
        c.observe(&ev_thinking("idea"), ns, &store);
        c.observe(&ev_sig("s-1"), ns, &store);
        assert_eq!(
            store.origin(ns, &signature_key("idea"), "s-1"),
            Some(origin("api:p", "claude-sonnet-5-6"))
        );
    }

    #[test]
    fn bound_thinking_errors_are_recognised_and_stripped_effort_only() {
        assert!(rejects_replayed_thinking(
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: thinking block is bound to a different conversation"}}"#
        ));
        assert!(rejects_replayed_thinking(
            "Invalid `signature` in `thinking` block: issued for a different account"
        ));
        assert!(!rejects_replayed_thinking("max_tokens: too large"));
        assert!(!rejects_replayed_thinking(
            "a different conversation entirely"
        ));

        let body = replay_body("sig-a");
        let out = strip_replayed_thinking(&body, ApiDialect::AnthropicMessages).unwrap();
        assert_eq!(block_types(&out), ["tool_use"]);
        assert!(out.get("thinking").is_none(), "{out}");
        assert_eq!(out["output_config"]["effort"], "high");
        assert!(!out.to_string().contains("disabled"));
        // Nothing to strip, or another wire: no retry.
        assert!(strip_replayed_thinking(&out, ApiDialect::AnthropicMessages).is_none());
        assert!(strip_replayed_thinking(&body, ApiDialect::OpenaiChat).is_none());
        // A thinking-only assistant turn goes entirely.
        let only = json!({"messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [{"type": "thinking", "thinking": "x", "signature": "s"}]},
            {"role": "user", "content": "go on"}
        ]});
        let out = strip_replayed_thinking(&only, ApiDialect::AnthropicMessages).unwrap();
        assert_eq!(out["messages"].as_array().unwrap().len(), 2);
    }
}
