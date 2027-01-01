//! Thinking-block signature sanitizing (outbound) and capture (inbound).
//!
//! Signatures are tagged with the family of the model that *produced* them (the
//! upstream actually called, refined by the model the upstream reports), never
//! with the client's dialect. A signature only travels to a target of the same
//! family: on translated requests, on same-dialect passthrough bodies, and on
//! the way back to clients (see [`crate::dialect::writer_for_producer`]).

use pill_router_core::signatures::{SignatureNamespace, ThoughtSignatureStore, signature_key};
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
        ModelFamily::Grok => Some("grok"),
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

/// Family whose signatures a reply from `producer`, read from the `upstream`
/// wire, is written with for `client`. Grok has no wire of its own: on the
/// client's own wire its signatures are that wire's, so the client gets them
/// and can send them back (the router tells them from the wire's native
/// family by what it recorded). Anywhere else they are foreign.
pub fn reply_family(
    producer: ModelFamily,
    upstream: Option<ApiDialect>,
    client: ApiDialect,
) -> ModelFamily {
    if producer == ModelFamily::Grok && upstream == Some(client) {
        dialect_family(client)
    } else {
        producer
    }
}

/// Whether `blob` looks like OpenAI's `encrypted_content`: a Fernet token,
/// whose version byte and timestamp always encode to this prefix. xAI's
/// blobs have no such header.
fn is_openai_blob(blob: &str) -> bool {
    blob.starts_with("gAAA")
}

/// Hash under which the store records which family produced `blob`, an opaque
/// reasoning value (a thinking signature, an `encrypted_content` or the
/// `data` of a `redacted_thinking` block), whatever its text: omitted
/// thinking and most of xAI's reasoning items have none to key one by.
fn blob_key(blob: &str) -> String {
    signature_key(&format!("blob\u{0}{blob}"))
}

/// Which family produced `blob`, as recorded when it did
/// ([`SignatureCapture::record_blob`]). It settles every question about the
/// blob, on every wire: clients move these values from one API's field to
/// another's, so neither the field nor the text says who wrote it.
fn recorded_family(
    store: &ThoughtSignatureStore,
    ns: SignatureNamespace,
    blob: &str,
) -> Option<ModelFamily> {
    if blob.is_empty() {
        return None;
    }
    store.blob_family(ns, &blob_key(blob))
}

/// Which family `sig` was captured for with the thinking `text`. Nothing is
/// stored for an empty text, so it is never looked up.
fn text_family(
    store: &ThoughtSignatureStore,
    ns: SignatureNamespace,
    text: &str,
    sig: &str,
) -> Option<ModelFamily> {
    if text.is_empty() {
        return None;
    }
    store.producing_family(ns, &signature_key(text), sig)
}

/// Which family produced the `encrypted_content` a Responses client sent
/// with the reasoning `text`: by its record, else by its text, else by its
/// format. `None` when nothing tells: a blob that is not OpenAI's and that
/// this router has no record of.
fn blob_family(
    store: &ThoughtSignatureStore,
    ns: SignatureNamespace,
    text: &str,
    blob: &str,
) -> Option<ModelFamily> {
    if let Some(f) = recorded_family(store, ns, blob) {
        return Some(f);
    }
    let openai = is_openai_blob(blob);
    match text_family(store, ns, text, blob) {
        // Grok's were stored as OpenAI's before it was a family of its own.
        Some(ModelFamily::Openai) if !openai => None,
        Some(f) => Some(f),
        None => openai.then_some(ModelFamily::Openai),
    }
}

/// Whether an `encrypted_content` of unknown origin may go to
/// `upstream_model` of the `target` family. It is not OpenAI's
/// ([`is_openai_blob`]): it goes to Grok, and to a model that is OpenAI's by
/// its wire alone, but never to a GPT model. `responses_wire`: the target
/// takes the client's own Responses body, so one whose id names no family
/// gets it whatever family its replies report.
fn unknown_blob_replayable(
    target: ModelFamily,
    upstream_model: &str,
    responses_wire: bool,
) -> bool {
    let named = ModelFamily::classify(upstream_model);
    match target {
        ModelFamily::Grok => true,
        ModelFamily::Openai => named != ModelFamily::Openai,
        _ => responses_wire && named == ModelFamily::Other,
    }
}

/// The signature to give the thinking `text` of a client that sent none of
/// its own: the last one the `target` family produced for this exact text.
/// For an OpenAI target only if it is OpenAI's as far as anything tells: a
/// Grok one may have been stored as such (see [`blob_family`]).
fn stored_signature(
    store: &ThoughtSignatureStore,
    ns: SignatureNamespace,
    text: &str,
    target: ModelFamily,
    upstream_model: &str,
) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let sig = lookup_family(store, ns, target, &signature_key(text))?;
    let ok = target != ModelFamily::Openai
        || match blob_family(store, ns, text, &sig) {
            Some(f) => replayable(f, target),
            None => unknown_blob_replayable(target, upstream_model, false),
        };
    ok.then_some(sig)
}

/// Prepare thinking blocks and tool calls for a `target`-family upstream:
/// - a signature the client sent whose producer is on record (or shows in
///   its format, for a Responses client's) stays as it is for that family
///   and is stripped for any other: never swapped for another turn's;
/// - else a signature stored for this exact thinking text (or tool call) and
///   the target family is injected ([`stored_signature`]);
/// - else the client's own is only kept when its dialect's family matches
///   the target (never Claude -> Gemini or the reverse); a Responses
///   client's by [`unknown_blob_replayable`];
/// - everything else is stripped (the dialect serializer then drops unsigned
///   blocks where the upstream requires signatures).
pub fn sanitize_signatures(
    req: &mut CanonicalRequest,
    target: ModelFamily,
    upstream_model: &str,
    ns: SignatureNamespace,
    store: &ThoughtSignatureStore,
) -> usize {
    let origin = req.origin.map(dialect_family).unwrap_or(ModelFamily::Other);
    let responses = req.origin == Some(ApiDialect::OpenaiResponses);
    let mut injected = 0;
    for m in &mut req.messages {
        for p in &mut m.content {
            match p {
                ContentPart::Thinking { text, signature } => {
                    let sent = signature.as_deref().unwrap_or_default();
                    let recorded = recorded_family(store, ns, sent);
                    // The family its text names is not final: the row that
                    // says so is the one looked up below, and may be a Grok
                    // blob stored as OpenAI's.
                    let by_text = match recorded {
                        Some(_) => None,
                        None => text_family(store, ns, text, sent),
                    };
                    let by_format = responses && by_text.is_none() && is_openai_blob(sent);
                    let known = recorded.or(by_format.then_some(ModelFamily::Openai));
                    if let Some(f) = known {
                        if !replayable(f, target) {
                            *signature = None;
                        }
                        continue;
                    }
                    if let Some(sig) = stored_signature(store, ns, text, target, upstream_model) {
                        if sent != sig {
                            injected += 1;
                        }
                        *signature = Some(sig);
                        continue;
                    }
                    let keep = if responses {
                        match blob_family(store, ns, text, sent) {
                            Some(f) => replayable(f, target),
                            None => unknown_blob_replayable(target, upstream_model, false),
                        }
                    } else {
                        by_text.is_none() && replayable(origin, target)
                    };
                    if !keep {
                        *signature = None;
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
///   Claude). One on record as another family's goes with its block; for any
///   other a stored target-family signature is injected when available, and
///   blocks left unsigned are removed (Anthropic rejects unsigned thinking).
///   `redacted_thinking` blocks only go to the family on record as their
///   producer, and to Claude when there is no record.
///   If that leaves the final tool-calling assistant turn without a leading
///   thinking block, extended thinking is turned off for the request (see
///   [`anthropic_tool_turn_lacks_thinking`]), except on an `upstream_model`
///   that thinks by default (Claude 5.x, Fable, Mythos): it thinks anyway,
///   so its `thinking` (with `display` and `block_binding`) stays as sent.
/// - OpenAI Responses `reasoning` items with foreign `encrypted_content` are
///   removed (see [`blob_family`] and [`unknown_blob_replayable`]).
///
/// `sealed`: whether a signature, `data` or `encrypted_content` was sealed for
/// another account. Such a one is never kept nor put back, whatever its
/// family: its thinking block counts as unsigned, and a block or item that is
/// nothing without it goes.
pub fn sanitize_passthrough_json(
    body: &mut Value,
    dialect: ApiDialect,
    target: ModelFamily,
    upstream_model: &str,
    ns: SignatureNamespace,
    store: &ThoughtSignatureStore,
    sealed: impl Fn(&str) -> bool,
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
                        let current = b
                            .get("signature")
                            .and_then(Value::as_str)
                            .filter(|s| !sealed(s))
                            .unwrap_or_default();
                        if let Some(f) = recorded_family(store, ns, current) {
                            return replayable(f, target);
                        }
                        if !current.is_empty() {
                            let producer = text_family(store, ns, &text, current);
                            if replayable(producer.unwrap_or(native), target) {
                                return true;
                            }
                        }
                        let stored = stored_signature(store, ns, &text, target, upstream_model);
                        match stored.filter(|s| !sealed(s)) {
                            Some(sig) => {
                                b["signature"] = Value::String(sig);
                                edits += 1;
                                true
                            }
                            None => false,
                        }
                    }
                    Some("redacted_thinking") => {
                        let data = b.get("data").and_then(Value::as_str).unwrap_or_default();
                        if sealed(data) {
                            return false;
                        }
                        match recorded_family(store, ns, data) {
                            Some(f) => replayable(f, target),
                            None => target == ModelFamily::Claude,
                        }
                    }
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
                && !thinks_by_default(upstream_model)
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
                let Some(sig) = it
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return true;
                };
                if sealed(sig) {
                    return false;
                }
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
                match blob_family(store, ns, &text, sig) {
                    Some(f) => replayable(f, target),
                    None => unknown_blob_replayable(target, upstream_model, true),
                }
            });
            changed += before - items.len();
        }
        ApiDialect::OpenaiChat | ApiDialect::GeminiNative => {}
    }
    changed
}

/// Drop the signatures `sealed` names (see [`sanitize_passthrough_json`]) from
/// a request in neutral form: the thinking stays unsigned, as another family's
/// does. How many went.
pub fn drop_sealed_signatures(req: &mut CanonicalRequest, sealed: impl Fn(&str) -> bool) -> usize {
    let mut dropped = 0;
    for part in req.messages.iter_mut().flat_map(|m| &mut m.content) {
        if let ContentPart::Thinking { signature, .. } = part
            && signature.as_deref().is_some_and(&sealed)
        {
            *signature = None;
            dropped += 1;
        }
    }
    dropped
}

/// Whether `upstream_model` thinks even when `thinking` is left out (Claude
/// 5.x, Fable, Mythos).
fn thinks_by_default(upstream_model: &str) -> bool {
    use crate::dialect::anthropic::{ThinkingMode, thinking_mode};
    matches!(
        thinking_mode(upstream_model),
        ThinkingMode::Adaptive {
            thinks_by_default: true,
            ..
        }
    )
}

/// Error-ledger kind (and route-switch reason) of an upstream `400` that
/// refused replayed thinking because the conversation before it changed,
/// recovered with one retry.
pub const THINKING_REPLAY_REJECTED: &str = "thinking_replay_rejected";

/// The Anthropic beta that enables `thinking.block_binding`.
pub const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

/// Whether an upstream error text is Anthropic's prefix-check refusal of a
/// replayed thinking block: "Invalid `signature` in `thinking` block. The
/// block is bound to a different conversation." (the history before the
/// block is not the one it was written after).
pub fn rejects_replayed_thinking(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    (t.contains("thinking") || t.contains("signature"))
        && ["bound to a different", "different conversation"]
            .iter()
            .any(|p| t.contains(p))
}

/// The Anthropic body for the first retry after
/// [`rejects_replayed_thinking`]: `thinking.block_binding` set to
/// `{prefix_mismatch_behavior: "drop_block"}`, so the API drops the blocks
/// whose prefix no longer matches and keeps the rest (sent with
/// [`THINKING_BINDING_BETA`]). A body without `thinking` gets
/// `{type: "adaptive"}` for it only on a model that thinks by default.
/// `None` for other dialects, a `disabled`, `between_tools` or non-object
/// `thinking`, a client that set its own `block_binding` (its choice
/// stands), or a model that would have to start thinking for it.
pub fn drop_block_retry_body(
    body: &Value,
    dialect: ApiDialect,
    upstream_model: &str,
) -> Option<Value> {
    if dialect != ApiDialect::AnthropicMessages {
        return None;
    }
    let mut out = body.clone();
    let o = out.as_object_mut()?;
    match o.get_mut("thinking") {
        Some(t) => {
            let t = t.as_object_mut()?;
            // `block_binding` beside `disabled` or `between_tools` is a 400
            // on every model.
            if matches!(
                t.get("type").and_then(Value::as_str),
                Some("disabled" | "between_tools")
            ) || t.contains_key("block_binding")
            {
                return None;
            }
            t.insert(
                "block_binding".into(),
                serde_json::json!({"prefix_mismatch_behavior": "drop_block"}),
            );
        }
        None if thinks_by_default(upstream_model) => {
            o.insert(
                "thinking".into(),
                serde_json::json!({"type": "adaptive",
                    "block_binding": {"prefix_mismatch_behavior": "drop_block"}}),
            );
        }
        None => return None,
    }
    Some(out)
}

/// The Anthropic body for the last-resort retry after
/// [`rejects_replayed_thinking`] (when the `drop_block` retry was refused):
/// every `thinking` and `redacted_thinking` block removed, and an assistant
/// turn left empty dropped. The request's `thinking` is removed too when
/// the final tool-calling turn is then left without one, except on a model
/// that thinks by default; never set to `disabled`. `None` for other
/// dialects or a body with no such block.
pub fn strip_replayed_thinking(
    body: &Value,
    dialect: ApiDialect,
    upstream_model: &str,
) -> Option<Value> {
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
        && !thinks_by_default(upstream_model)
        && let Some(o) = out.as_object_mut()
    {
        o.remove("thinking");
    }
    Some(out)
}

/// The one recovery an attempt gets after an upstream `400` that refuses
/// replayed thinking ([`rejects_replayed_thinking`]): first a resend with
/// `drop_block` ([`drop_block_retry_body`], with [`THINKING_BINDING_BETA`]);
/// if that resend is refused with a `400` too, one last resend of the body
/// as it is then (any other retry's changes kept) without `block_binding`
/// and with every thinking block removed ([`strip_replayed_thinking`];
/// the beta goes too, unless the client sent it).
/// Bodies a `drop_block` resend cannot be made from go straight to the
/// strip; a body whose `thinking` has the client's own `block_binding` gets
/// no recovery (the refusal is what it asked for).
#[derive(Debug, Clone, Default)]
pub enum ReplayRetry {
    #[default]
    Ready,
    /// The `drop_block` resend is out.
    DropBlockSent,
    Done,
}

/// A resend [`ReplayRetry::next`] asks for.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayResend {
    pub body: Value,
    /// Send it with [`THINKING_BINDING_BETA`] (else without it, unless the
    /// client sent that beta itself).
    pub binding_beta: bool,
    /// The first resend for this refusal (record it once).
    pub first: bool,
}

impl ReplayRetry {
    /// A recovery that never runs (web search bodies go as sent).
    pub fn off() -> Self {
        Self::Done
    }

    /// Whether the body now out carries `block_binding` (its beta must stay
    /// on any header rebuilt meanwhile).
    pub fn binding_beta(&self) -> bool {
        matches!(self, Self::DropBlockSent)
    }

    /// The resend after an upstream answer of `status` and `text` to
    /// `current`, if any.
    pub fn next(
        &mut self,
        current: &Value,
        status: Option<u16>,
        text: &str,
        dialect: ApiDialect,
        upstream_model: &str,
    ) -> Option<ReplayResend> {
        if status != Some(400) {
            return None;
        }
        match std::mem::replace(self, Self::Done) {
            // A client that chose its own `block_binding` keeps its choice:
            // the refusal is its answer.
            Self::Ready if client_binding(current) => None,
            Self::Ready if rejects_replayed_thinking(text) => {
                if let Some(body) = drop_block_retry_body(current, dialect, upstream_model) {
                    *self = Self::DropBlockSent;
                    return Some(ReplayResend {
                        body,
                        binding_beta: true,
                        first: true,
                    });
                }
                strip_replayed_thinking(current, dialect, upstream_model).map(|body| ReplayResend {
                    body,
                    binding_beta: false,
                    first: true,
                })
            }
            Self::Ready => {
                *self = Self::Ready;
                None
            }
            Self::DropBlockSent => {
                let mut unbound = current.clone();
                if let Some(t) = unbound.get_mut("thinking").and_then(Value::as_object_mut) {
                    t.shift_remove("block_binding");
                }
                strip_replayed_thinking(&unbound, dialect, upstream_model).map(|body| {
                    ReplayResend {
                        body,
                        binding_beta: false,
                        first: false,
                    }
                })
            }
            Self::Done => None,
        }
    }
}

/// Whether an Anthropic body's `thinking` carries the client's own
/// `block_binding`.
fn client_binding(body: &Value) -> bool {
    body.get("thinking")
        .and_then(|t| t.get("block_binding"))
        .is_some()
}

/// Whether `betas` (a comma-separated `anthropic-beta` value) holds `beta`.
pub fn has_beta(betas: Option<&str>, beta: &str) -> bool {
    betas.is_some_and(|b| b.split(',').any(|t| t.trim().eq_ignore_ascii_case(beta)))
}

/// Whether the `anthropic-beta` header of `headers` holds `beta`.
pub fn header_has_beta(headers: &[(String, String)], beta: &str) -> bool {
    headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("anthropic-beta") && has_beta(Some(v), beta))
}

/// `betas` without `beta`; `None` when nothing is left.
pub fn without_beta(betas: Option<&str>, beta: &str) -> Option<String> {
    let kept: Vec<&str> = betas?
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case(beta))
        .collect();
    (!kept.is_empty()).then(|| kept.join(","))
}

/// Remove `beta` from the `anthropic-beta` header of `headers` (and the
/// header when nothing is left).
pub fn remove_beta_header(headers: &mut Vec<(String, String)>, beta: &str) {
    headers.retain_mut(|(k, v)| {
        if !k.eq_ignore_ascii_case("anthropic-beta") {
            return true;
        }
        match without_beta(Some(v), beta) {
            Some(rest) => {
                *v = rest;
                true
            }
            None => false,
        }
    });
}

/// `betas` (a comma-separated `anthropic-beta` value) with `beta` added once.
pub fn with_beta(betas: Option<&str>, beta: &str) -> String {
    match betas.map(str::trim).filter(|b| !b.is_empty()) {
        Some(b) if b.split(',').any(|t| t.trim().eq_ignore_ascii_case(beta)) => b.to_string(),
        Some(b) => format!("{b},{beta}"),
        None => beta.to_string(),
    }
}

/// Add `beta` to the `anthropic-beta` header of `headers` (adding the header
/// when missing).
pub fn add_beta_header(headers: &mut Vec<(String, String)>, beta: &str) {
    match headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
    {
        Some((_, v)) => *v = with_beta(Some(v), beta),
        None => headers.push(("anthropic-beta".into(), beta.to_string())),
    }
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
    thinking: String,
    tool: Option<(String, String, String)>,
    last: Last,
    /// A signature right after a tool call is the call's own (see
    /// [`Self::on_wire`]).
    signs_tools: bool,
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
            thinking: String::new(),
            tool: None,
            last: Last::None,
            signs_tools: true,
            captured: 0,
        }
    }

    /// The `upstream` wire the reply is read from. Only Gemini's signs its
    /// tool calls; on any other a signature after a call is that of a
    /// reasoning item with no text.
    pub fn on_wire(mut self, upstream: Option<ApiDialect>) -> Self {
        self.signs_tools = !matches!(
            upstream,
            Some(
                ApiDialect::AnthropicMessages
                    | ApiDialect::OpenaiChat
                    | ApiDialect::OpenaiResponses
            )
        );
        self
    }

    pub fn family(&self) -> ModelFamily {
        self.family
    }

    /// Record that this family produced `blob` (see [`recorded_family`]).
    /// Only a hash of it is stored.
    pub fn record_blob(&self, blob: &str, ns: SignatureNamespace, store: &ThoughtSignatureStore) {
        if blob.is_empty() {
            return;
        }
        if let Err(e) = store.record_blob(ns, self.family, &blob_key(blob)) {
            tracing::warn!(error = %e, "recording a reasoning blob's family failed");
        }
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
                let after_tool = self.last == Last::Tool;
                let key = if after_tool && self.signs_tools {
                    self.tool
                        .take()
                        .map(|(id, name, args)| tool_signature_key(&id, &name, &args))
                } else {
                    self.record_blob(signature, ns, store);
                    // Text from before the call is not this signature's.
                    let text = std::mem::take(&mut self.thinking);
                    (!after_tool && !text.is_empty()).then(|| signature_key(&text))
                };
                self.last = Last::None;
                if let Some(key) = key
                    && store
                        .capture_family(ns, self.family, &key, signature)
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
        sanitize_signatures(&mut r, ModelFamily::Gemini, "gemini-4-neon", ns, &store);
        assert!(matches!(
            &r.messages[0].content[0],
            ContentPart::ToolUse { signature: Some(s), .. } if s == "fc-sig"
        ));
        let mut r = mk();
        sanitize_signatures(&mut r, ModelFamily::Claude, "claude-opus-5-5", ns, &store);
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
        sanitize_signatures(&mut r, ModelFamily::Claude, "claude-opus-5-5", ns, &store);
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
            "claude-sonnet-4-5",
            ns,
            &store,
            |_| false,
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
            "claude-sonnet-4-5",
            ns,
            &store,
            |_| false,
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
            "claude-sonnet-4-5",
            ns,
            &store,
            |_| false,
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
            sanitize_signatures(&mut r, ModelFamily::Claude, "claude-opus-5-5", ns, &store);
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
                "claude-sonnet-4-5",
                ns,
                &store,
                |_| false,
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
                "claude-sonnet-4-5",
                ns,
                &store,
                |_| false,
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
        sanitize_signatures(&mut r, ModelFamily::Claude, "claude-opus-5-5", ns, &store);
        let body =
            crate::dialect::build_request(ApiDialect::AnthropicMessages, &r, "claude-opus-5-5")
                .unwrap();
        // Claude 5.5 thinks anyway: its adaptive thinking stays, at the
        // budget's effort (4,096 → `low`).
        assert_eq!(body["thinking"], json!({"type": "adaptive"}), "{body}");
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
        sanitize_signatures(&mut r, ModelFamily::Claude, "claude-opus-5-5", ns, &store);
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
        sanitize_signatures(&mut r, ModelFamily::Gemini, "gemini-4-neon", ns, &store);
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
            "claude-sonnet-4-5",
            ns,
            &store,
            |_| false,
        );
        assert!(body.get("thinking").is_none(), "{body}");
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");

        // Unknown (client-native) Claude signature: kept, thinking stays on.
        let mut body = mk("native-c-sig");
        sanitize_passthrough_json(
            &mut body,
            ApiDialect::AnthropicMessages,
            ModelFamily::Claude,
            "claude-sonnet-4-5",
            ns,
            &store,
            |_| false,
        );
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["messages"][1]["content"][0]["type"], "thinking");
    }

    /// An Anthropic follow-up turn replaying `blocks` before a tool call.
    fn replay_body(blocks: Value) -> Value {
        let mut content = blocks.as_array().cloned().unwrap_or_default();
        content.push(json!({"type": "tool_use", "id": "t1", "name": "f", "input": {}}));
        json!({
            "thinking": {"type": "adaptive", "display": "omitted"},
            "output_config": {"effort": "high"},
            "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": content},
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

    /// Omitted thinking (`display: "omitted"`, the 5.5 / 5.6 default) comes
    /// back as a signed block with empty text, and `display: "updates"`
    /// turns mix such blocks with text ones: all go back as sent, whatever
    /// target or model produced them.
    #[test]
    fn empty_text_and_updates_style_thinking_go_back_as_sent() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Captured;
        let blocks = json!([
            {"type": "thinking", "thinking": "", "signature": "sig-empty"},
            {"type": "thinking", "thinking": "Reading the files.", "signature": "sig-update"},
            {"type": "redacted_thinking", "data": "opaque"},
            {"type": "text", "text": "Looking."}
        ]);
        for model in ["claude-opus-5-6", "claude-sonnet-5-6", "claude-opus-5-5"] {
            let mut body = replay_body(blocks.clone());
            let before = body.clone();
            let n = sanitize_passthrough_json(
                &mut body,
                ApiDialect::AnthropicMessages,
                ModelFamily::Claude,
                model,
                ns,
                &store,
                |_| false,
            );
            assert_eq!(n, 0, "{model}");
            assert_eq!(body, before, "{model}");
        }
        // Translated: the signatures stay, so the builder sends the blocks.
        let mut r = CanonicalRequest {
            messages: vec![
                CanonMessage {
                    role: Role::User,
                    content: vec![ContentPart::Text { text: "q".into() }],
                },
                CanonMessage {
                    role: Role::Assistant,
                    content: vec![
                        ContentPart::Thinking {
                            text: String::new(),
                            signature: Some("sig-empty".into()),
                        },
                        ContentPart::Thinking {
                            text: "Reading the files.".into(),
                            signature: Some("sig-update".into()),
                        },
                        ContentPart::Text {
                            text: "Looking.".into(),
                        },
                    ],
                },
            ],
            origin: Some(ApiDialect::AnthropicMessages),
            ..Default::default()
        };
        sanitize_signatures(&mut r, ModelFamily::Claude, "claude-opus-5-5", ns, &store);
        let sigs: Vec<Option<String>> = r.messages[1]
            .content
            .iter()
            .filter_map(|p| match p {
                ContentPart::Thinking { signature, .. } => Some(signature.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            sigs,
            [
                Some("sig-empty".to_string()),
                Some("sig-update".to_string())
            ]
        );
        let built =
            crate::dialect::build_request(ApiDialect::AnthropicMessages, &r, "claude-opus-5-6")
                .unwrap();
        let content = built["messages"][1]["content"].as_array().unwrap().clone();
        assert_eq!(
            content[0],
            json!({"type": "thinking", "thinking": "", "signature": "sig-empty"})
        );
        assert_eq!(content[1]["signature"], "sig-update");
    }

    /// A tool turn whose thinking was stripped (foreign family) turns
    /// thinking off only on models that may have it off; a model that
    /// thinks by default keeps its `thinking` (`display`, `block_binding`).
    #[test]
    fn a_tool_turn_without_thinking_keeps_thinking_on_always_thinking_models() {
        let store = ThoughtSignatureStore::new(64, None);
        let ns = SignatureNamespace::Captured;
        store
            .capture_family(ns, ModelFamily::Gemini, &signature_key("g"), "g-sig")
            .unwrap();
        let mk = || {
            let mut b = replay_body(json!([
                {"type": "thinking", "thinking": "g", "signature": "g-sig"}
            ]));
            b["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior": "drop_block"});
            b
        };
        for model in ["claude-opus-5-6", "claude-sonnet-5-6", "claude-fable-5-2"] {
            let mut body = mk();
            sanitize_passthrough_json(
                &mut body,
                ApiDialect::AnthropicMessages,
                ModelFamily::Claude,
                model,
                ns,
                &store,
                |_| false,
            );
            assert_eq!(block_types(&body), ["tool_use"], "{model}");
            assert_eq!(
                body["thinking"],
                json!({"type": "adaptive", "display": "omitted",
                       "block_binding": {"prefix_mismatch_behavior": "drop_block"}}),
                "{model}"
            );
        }
        let mut body = mk();
        sanitize_passthrough_json(
            &mut body,
            ApiDialect::AnthropicMessages,
            ModelFamily::Claude,
            "claude-opus-4-6",
            ns,
            &store,
            |_| false,
        );
        assert!(body.get("thinking").is_none(), "{body}");
        assert_eq!(body["output_config"]["effort"], "high");
    }

    #[test]
    fn refused_replays_are_recognised() {
        assert!(rejects_replayed_thinking(
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation."}}"#
        ));
        assert!(!rejects_replayed_thinking("max_tokens: too large"));
        assert!(!rejects_replayed_thinking(
            "Invalid `signature` in `thinking` block"
        ));
        assert!(!rejects_replayed_thinking(
            "a different conversation entirely"
        ));
    }

    #[test]
    fn drop_block_and_strip_bodies() {
        let a = ApiDialect::AnthropicMessages;
        let body = replay_body(json!([
            {"type": "thinking", "thinking": "", "signature": "s"},
            {"type": "redacted_thinking", "data": "x"}
        ]));
        // drop_block: the client's thinking with the binding added.
        let d = drop_block_retry_body(&body, a, "claude-opus-5-6").unwrap();
        assert_eq!(
            d["thinking"],
            json!({"type": "adaptive", "display": "omitted",
                   "block_binding": {"prefix_mismatch_behavior": "drop_block"}})
        );
        assert_eq!(d["messages"], body["messages"]);
        // No `thinking`: added as adaptive only for a model that thinks anyway.
        let mut bare = body.clone();
        bare.as_object_mut().unwrap().remove("thinking");
        let d = drop_block_retry_body(&bare, a, "claude-sonnet-5-6").unwrap();
        assert_eq!(d["thinking"]["type"], "adaptive");
        assert!(drop_block_retry_body(&bare, a, "claude-opus-4-6").is_none());
        // `disabled`, a client binding, other wires: none.
        let mut off = body.clone();
        off["thinking"] = json!({"type": "disabled"});
        assert!(drop_block_retry_body(&off, a, "claude-sonnet-5").is_none());
        let mut between = body.clone();
        between["thinking"] = json!({"type": "between_tools"});
        assert!(drop_block_retry_body(&between, a, "claude-sonnet-5-5").is_none());
        let mut own = body.clone();
        own["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior": "error"});
        assert!(drop_block_retry_body(&own, a, "claude-opus-5-6").is_none());
        assert!(drop_block_retry_body(&body, ApiDialect::OpenaiChat, "claude-opus-5-6").is_none());

        // Strip: every block gone; a model that thinks by default keeps its
        // thinking settings, another loses `thinking` (never `disabled`).
        let st = strip_replayed_thinking(&body, a, "claude-opus-5-6").unwrap();
        assert_eq!(block_types(&st), ["tool_use"]);
        assert_eq!(st["thinking"], body["thinking"]);
        let st = strip_replayed_thinking(&body, a, "claude-opus-4-6").unwrap();
        assert!(st.get("thinking").is_none());
        assert_eq!(st["output_config"]["effort"], "high");
        assert!(!st.to_string().contains("disabled"));
        assert!(strip_replayed_thinking(&st, a, "claude-opus-4-6").is_none());
        assert!(strip_replayed_thinking(&body, ApiDialect::OpenaiChat, "m").is_none());
        // A thinking-only assistant turn goes entirely.
        let only = json!({"messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [{"type": "thinking", "thinking": "x", "signature": "s"}]},
            {"role": "user", "content": "go on"}
        ]});
        let st = strip_replayed_thinking(&only, a, "claude-opus-5-6").unwrap();
        assert_eq!(st["messages"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn the_replay_recovery_runs_drop_block_then_strip_once() {
        let a = ApiDialect::AnthropicMessages;
        let m = "claude-opus-5-6";
        let body = replay_body(json!([
            {"type": "thinking", "thinking": "", "signature": "s"}
        ]));
        const BOUND: &str = "Invalid `signature` in `thinking` block. The block is bound to a different conversation.";
        // Not a 400, or another 400: nothing, and still ready.
        let mut r = ReplayRetry::default();
        assert!(r.next(&body, Some(500), BOUND, a, m).is_none());
        assert!(
            r.next(&body, Some(400), "max_tokens: too large", a, m)
                .is_none()
        );
        assert!(r.next(&body, None, BOUND, a, m).is_none());
        // The refusal: drop_block with its beta.
        let first = r.next(&body, Some(400), BOUND, a, m).unwrap();
        assert!(first.binding_beta && first.first);
        assert!(r.binding_beta());
        assert_eq!(
            first.body["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            "drop_block"
        );
        // That refused too (any 400): the strip, from the original body.
        let second = r
            .next(&first.body, Some(400), "unknown beta", a, m)
            .unwrap();
        assert!(!second.binding_beta && !second.first);
        assert!(!r.binding_beta());
        assert_eq!(block_types(&second.body), ["tool_use"]);
        assert!(second.body["thinking"].get("block_binding").is_none());
        // Then nothing more.
        assert!(r.next(&second.body, Some(400), BOUND, a, m).is_none());
        // Without a drop_block body (thinking `disabled`): straight to the strip.
        let mut off = body.clone();
        off["thinking"] = json!({"type": "disabled"});
        let mut r = ReplayRetry::default();
        let only = r
            .next(&off, Some(400), BOUND, a, "claude-sonnet-5")
            .unwrap();
        assert!(!only.binding_beta && only.first);
        assert!(
            r.next(&only.body, Some(400), BOUND, a, "claude-sonnet-5")
                .is_none()
        );
        // A client's own binding: no recovery; `off()`: none ever.
        let mut own = body.clone();
        own["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior": "error"});
        assert!(
            ReplayRetry::default()
                .next(&own, Some(400), BOUND, a, m)
                .is_none()
        );
        assert!(
            ReplayRetry::off()
                .next(&body, Some(400), BOUND, a, m)
                .is_none()
        );
    }

    #[test]
    fn betas_are_added_once_and_removed_cleanly() {
        let b = THINKING_BINDING_BETA;
        assert!(has_beta(Some(&format!("x-1, {b}")), b));
        assert!(!has_beta(Some("x-1"), b) && !has_beta(None, b));
        assert!(header_has_beta(&[("anthropic-beta".into(), b.into())], b));
        assert!(!header_has_beta(&[("x-other".into(), b.into())], b));
        assert_eq!(with_beta(None, b), b);
        assert_eq!(with_beta(Some(" "), b), b);
        assert_eq!(with_beta(Some("x-1"), b), format!("x-1,{b}"));
        assert_eq!(
            with_beta(Some(&format!("x-1, {b}")), b),
            format!("x-1, {b}")
        );
        assert_eq!(
            without_beta(Some(&format!("x-1,{b}")), b).as_deref(),
            Some("x-1")
        );
        assert_eq!(without_beta(Some(b), b), None);
        assert_eq!(without_beta(None, b), None);
        let mut h = vec![("Anthropic-Beta".to_string(), "oauth-2025-04-20".to_string())];
        add_beta_header(&mut h, b);
        add_beta_header(&mut h, b);
        assert_eq!(
            h,
            [(
                "Anthropic-Beta".to_string(),
                format!("oauth-2025-04-20,{b}")
            )]
        );
        remove_beta_header(&mut h, b);
        assert_eq!(
            h,
            [("Anthropic-Beta".to_string(), "oauth-2025-04-20".to_string())]
        );
        let mut h = Vec::new();
        add_beta_header(&mut h, b);
        remove_beta_header(&mut h, b);
        assert!(h.is_empty());
    }
}
