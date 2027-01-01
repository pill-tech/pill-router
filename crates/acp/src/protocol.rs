//! JSON-RPC 2.0 framing and the ACP (Agent Client Protocol) payloads pill-router uses.
//!
//! Session updates and agent→client requests are kept as raw [`Value`]s so
//! unknown `sessionUpdate` kinds and future fields survive the round trip.

use pill_router_core::SubscriptionProvider;
use pill_router_core::usage::MAX_TOKEN_COUNT;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fmt;

pub const JSONRPC: &str = "2.0";
/// ACP protocol version spoken by pill-router.
pub const PROTOCOL_VERSION: u64 = 1;

pub mod methods {
    pub const INITIALIZE: &str = "initialize";
    pub const AUTHENTICATE: &str = "authenticate";
    pub const SESSION_NEW: &str = "session/new";
    pub const SESSION_PROMPT: &str = "session/prompt";
    pub const SESSION_CANCEL: &str = "session/cancel";
    pub const SESSION_CLOSE: &str = "session/close";
    pub const SESSION_SET_MODEL: &str = "session/set_model";
    pub const SESSION_SET_MODE: &str = "session/set_mode";
    pub const SESSION_SET_CONFIG_OPTION: &str = "session/set_config_option";
    pub const SESSION_UPDATE: &str = "session/update";
    pub const REQUEST_PERMISSION: &str = "session/request_permission";
}

pub mod codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    /// The caller is not allowed to do this (model allowlist, rate limit, cap,
    /// or a headless session refusing an interactive request).
    pub const FORBIDDEN: i64 = -32001;
    /// No subscription account can serve the requested model.
    pub const NO_CAPACITY: i64 = -32002;
    /// The provider reported quota / usage-limit exhaustion.
    pub const QUOTA_EXHAUSTED: i64 = -32003;
    /// Unknown session id.
    pub const SESSION_NOT_FOUND: i64 = -32004;
    /// The provider wants the account verified (e.g. Google account
    /// verification for Antigravity) before it serves.
    pub const VALIDATION_REQUIRED: i64 = -32005;
    /// The account's sign-in was refused: it serves again once signed in.
    pub const SIGNIN_REQUIRED: i64 = -32006;
    /// The provider refused what the prompt asks for: every account would get
    /// the same answer, and so would a retry.
    pub const REQUEST_REFUSED: i64 = -32007;
}

/// The tokens one turn used, as the harness counted them: the `usage` of a
/// `session/prompt` result. `input_tokens` leaves the cache out, and
/// `output_tokens` holds every generated token, `thought_tokens` included.
///
/// ACP does not fix what the counts include, and a harness may count the
/// cache inside the input or reasoning beside the output. This meaning was
/// confirmed for Claude Code and Codex, by reading their adapters, for
/// Antigravity, from a real result with cached tokens (build 1.5.2), and for
/// Grok, by giving its CLI (1.0.122) replies of known counts. Add
/// another harness only once such a result of it has been read. The
/// `usage_update` a harness sends during a turn is how full the context is,
/// never the tokens used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub thought_tokens: u64,
}

impl TurnUsage {
    /// The usage in a `session/prompt` result of `provider`'s harness;
    /// `None` when it reports none, or only zeros, or when it is not known
    /// what that harness counts. A count that is missing, cannot be read or
    /// is above [`MAX_TOKEN_COUNT`] is 0, never a guess.
    pub fn of_result(provider: SubscriptionProvider, result: &Value) -> Option<Self> {
        match provider {
            SubscriptionProvider::ClaudeCode
            | SubscriptionProvider::Codex
            | SubscriptionProvider::Antigravity => {}
            SubscriptionProvider::Grok => return Self::of_grok_result(result),
            SubscriptionProvider::Muse => return None,
        }
        let usage = result.get("usage")?;
        let count = |key: &str| {
            usage
                .get(key)
                .and_then(Value::as_u64)
                .filter(|n| *n <= MAX_TOKEN_COUNT)
                .unwrap_or(0)
        };
        let read = Self {
            input_tokens: count("inputTokens"),
            output_tokens: count("outputTokens"),
            cache_read_tokens: count("cachedReadTokens"),
            cache_write_tokens: count("cachedWriteTokens"),
            thought_tokens: count("thoughtTokens"),
        };
        (read != Self::default()).then_some(read)
    }

    /// Grok's CLI puts its count in `_meta.usage`, with the cache inside the
    /// input and reasoning inside the output.
    fn of_grok_result(result: &Value) -> Option<Self> {
        let usage = result.pointer("/_meta/usage")?;
        let count = |key: &str| {
            usage
                .get(key)
                .and_then(Value::as_u64)
                .filter(|n| *n <= MAX_TOKEN_COUNT)
                .unwrap_or(0)
        };
        let cached = count("cachedReadTokens");
        let read = Self {
            input_tokens: count("inputTokens").saturating_sub(cached),
            output_tokens: count("outputTokens"),
            cache_read_tokens: cached,
            cache_write_tokens: 0,
            thought_tokens: count("reasoningTokens"),
        };
        (read != Self::default()).then_some(read)
    }
}

/// JSON-RPC id: number or string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Num(i64),
    Str(String),
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RequestId::Num(n) => write!(f, "{n}"),
            RequestId::Str(s) => f.write_str(s),
        }
    }
}

impl RequestId {
    pub fn to_value(&self) -> Value {
        match self {
            RequestId::Num(n) => json!(n),
            RequestId::Str(s) => json!(s),
        }
    }

    fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::Number(n) => n.as_i64().map(RequestId::Num),
            Value::String(s) => Some(RequestId::Str(s.clone())),
            _ => None,
        }
    }
}

/// JSON-RPC error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(
            codes::METHOD_NOT_FOUND,
            format!("method not found: {method}"),
        )
    }

    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self::new(codes::INVALID_PARAMS, msg)
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(codes::INTERNAL_ERROR, msg)
    }

    /// Does this structured error mean the account is out of capacity
    /// (quota / usage limit, or a transient rate limit)?
    pub fn is_quota(&self) -> bool {
        self.lock_kind().is_some()
    }

    /// How to lock the account for this structured harness error.
    ///
    /// Rate-limit phrasing (per-minute limits, "too many requests", overload)
    /// is checked *before* the broad quota phrases, so a transient 429 gets a
    /// short transient lock instead of an hour-long hard lock. The message is
    /// classified before `data`, which often carries a generic error type.
    pub fn lock_kind(&self) -> Option<LockKind> {
        if self.code == codes::QUOTA_EXHAUSTED {
            let kind = self
                .data
                .as_ref()
                .and_then(|d| d.get("lockKind"))
                .and_then(|k| serde_json::from_value(k.clone()).ok());
            return Some(kind.unwrap_or(LockKind::Hard));
        }
        if self.is_no_limit() {
            return None;
        }
        classify_limit_text(&self.message).or_else(|| {
            self.data
                .as_ref()
                .and_then(|d| classify_limit_text(&d.to_string()))
        })
    }

    /// [`RpcError::lock_kind`] with the client-controlled model names in
    /// `ids` masked out of the free text first (see [`mask_model_ids`]): a
    /// harness that echoes a client-chosen name such as `claude-quota` never
    /// turns that name into an account lock. The structured
    /// `QUOTA_EXHAUSTED` code stays authoritative.
    pub fn lock_kind_masking(&self, ids: &[&str]) -> Option<LockKind> {
        if self.code == codes::QUOTA_EXHAUSTED {
            return self.lock_kind();
        }
        if self.is_no_limit() {
            return None;
        }
        classify_limit_text_masking(&self.message, ids).or_else(|| {
            self.data
                .as_ref()
                .and_then(|d| classify_limit_text_masking(&d.to_string(), ids))
        })
    }

    /// Whether the error is marked with [`NO_LIMIT`].
    fn is_no_limit(&self) -> bool {
        let data = self.data.as_ref();
        data.and_then(|d| d.get(NO_LIMIT)) == Some(&Value::Bool(true))
    }

    /// Provider-reported reset time, if the error carries one.
    pub fn resets_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let d = self.data.as_ref()?;
        ["resetsAt", "resets_at", "resetAt", "reset_at"]
            .iter()
            .find_map(|k| d.get(*k))
            .and_then(crate::util::parse_time)
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

pub use pill_router_core::routing::LockKind;

/// Key of an [`RpcError`]'s `data` that is `true` when its text is known not
/// to report a limit, whatever words it holds.
pub const NO_LIMIT: &str = "noLimit";

/// Short-lived rate limiting (per-minute token / request caps, overload).
const RATE_PHRASES: &[&str] = &[
    "per minute",
    "tokens per min",
    "requests per min",
    "tpm",
    "rpm",
    "rate limit",
    "rate_limit",
    "ratelimit",
    "too many requests",
    "overloaded",
    "try again in",
    "slow down",
];

/// Usage limit / quota exhaustion (hours to days).
const QUOTA_PHRASES: &[&str] = &[
    "usage limit",
    "quota",
    "limit reached",
    "limit exceeded",
    "resource_exhausted",
    "resource exhausted",
    "hit your limit",
    "out of credits",
    "weekly limit",
    "daily limit",
];

/// Classify limit text: rate-limit phrasing first (transient), then quota (hard).
pub fn classify_limit_text(text: &str) -> Option<LockKind> {
    let t = text.to_ascii_lowercase();
    // A usage-limit message that merely mentions a rate-limit error type is
    // still a usage limit; check the explicit usage phrases first for that.
    let usage = [
        "usage limit",
        "hit your limit",
        "out of credits",
        "weekly limit",
    ]
    .iter()
    .any(|p| t.contains(p));
    if !usage && RATE_PHRASES.iter().any(|p| t.contains(p)) {
        return Some(LockKind::Transient);
    }
    QUOTA_PHRASES
        .iter()
        .any(|p| t.contains(p))
        .then_some(LockKind::Hard)
}

/// Shared with the HTTP data plane (see
/// [`pill_router_core::catalog::mask_model_ids`]).
pub use pill_router_core::catalog::mask_model_ids;

/// [`classify_limit_text`] after [`mask_model_ids`].
pub fn classify_limit_text_masking(text: &str, ids: &[&str]) -> Option<LockKind> {
    classify_limit_text(&mask_model_ids(text, ids))
}

/// Text that signals quota / usage-limit / rate-limit exhaustion.
pub fn is_quota_text(text: &str) -> bool {
    classify_limit_text(text).is_some()
}

/// A parsed JSON-RPC message.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Request {
        id: RequestId,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Response {
        id: RequestId,
        result: Result<Value, RpcError>,
    },
}

impl Message {
    pub fn request(id: RequestId, method: &str, params: Value) -> Self {
        Message::Request {
            id,
            method: method.to_string(),
            params,
        }
    }

    pub fn notification(method: &str, params: Value) -> Self {
        Message::Notification {
            method: method.to_string(),
            params,
        }
    }

    pub fn response(id: RequestId, result: Result<Value, RpcError>) -> Self {
        Message::Response { id, result }
    }

    pub fn parse_str(text: &str) -> Result<Self, RpcError> {
        let v: Value = serde_json::from_str(text)
            .map_err(|e| RpcError::new(codes::PARSE_ERROR, format!("parse error: {e}")))?;
        Self::from_value(v)
    }

    pub fn from_value(v: Value) -> Result<Self, RpcError> {
        let Value::Object(mut obj) = v else {
            return Err(RpcError::new(
                codes::INVALID_REQUEST,
                "message must be an object",
            ));
        };
        let id = obj.get("id").and_then(RequestId::from_value);
        if let Some(Value::String(method)) = obj.remove("method") {
            let params = obj.remove("params").unwrap_or(Value::Null);
            return Ok(match id {
                Some(id) => Message::Request { id, method, params },
                None => Message::Notification { method, params },
            });
        }
        let id = id.ok_or_else(|| RpcError::new(codes::INVALID_REQUEST, "missing id"))?;
        if let Some(err) = obj.remove("error") {
            let err: RpcError = serde_json::from_value(err).map_err(|e| {
                RpcError::new(codes::INVALID_REQUEST, format!("bad error object: {e}"))
            })?;
            return Ok(Message::Response {
                id,
                result: Err(err),
            });
        }
        Ok(Message::Response {
            id,
            result: Ok(obj.remove("result").unwrap_or(Value::Null)),
        })
    }

    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("jsonrpc".into(), json!(JSONRPC));
        match self {
            Message::Request { id, method, params } => {
                m.insert("id".into(), id.to_value());
                m.insert("method".into(), json!(method));
                if !params.is_null() {
                    m.insert("params".into(), params.clone());
                }
            }
            Message::Notification { method, params } => {
                m.insert("method".into(), json!(method));
                if !params.is_null() {
                    m.insert("params".into(), params.clone());
                }
            }
            Message::Response { id, result } => {
                m.insert("id".into(), id.to_value());
                match result {
                    Ok(v) => {
                        m.insert("result".into(), v.clone());
                    }
                    Err(e) => {
                        m.insert(
                            "error".into(),
                            serde_json::to_value(e).unwrap_or(Value::Null),
                        );
                    }
                }
            }
        }
        Value::Object(m)
    }

    /// One newline-terminated JSON line (ndjson framing).
    pub fn to_line(&self) -> String {
        let mut s = self.to_value().to_string();
        s.push('\n');
        s
    }
}

/// `session/update` kinds that are user-visible progress (commit points for failover).
pub fn is_visible_update(update: &Value) -> bool {
    matches!(
        update.get("sessionUpdate").and_then(Value::as_str),
        Some(
            "agent_message_chunk"
                | "agent_thought_chunk"
                | "tool_call"
                | "tool_call_update"
                | "plan"
                | "user_message_chunk"
        )
    )
}

/// First line of the banner Antigravity's ACP server sends, as a plain
/// `agent_message_chunk`, when its account hit its quota (instead of an
/// error frame or a JSON-RPC error).
const ANTIGRAVITY_QUOTA_TITLE: &str = "usage limit reached";
/// Phrase the body of that banner must contain.
const ANTIGRAVITY_QUOTA_BODY: &str = "you have reached your current quota";

/// Whether `text` is Antigravity's harness quota banner: its first non-empty
/// line is exactly "Usage Limit Reached" and it goes on to say "You have
/// reached your current quota". Matched case-insensitively but anchored on
/// both parts, so assistant prose about quotas or usage limits never matches.
///
/// `text` is one `agent_message_chunk`: captured Antigravity ACP server
/// traces send the whole banner (title, body and reset time) in a single
/// chunk, so chunks are not stitched together. A chunk holding only the title
/// does not match.
pub fn is_harness_quota_banner(text: &str) -> bool {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(first) = lines.next() else {
        return false;
    };
    first.eq_ignore_ascii_case(ANTIGRAVITY_QUOTA_TITLE)
        && lines.any(|l| l.to_ascii_lowercase().starts_with(ANTIGRAVITY_QUOTA_BODY))
}

/// If a `session/update` from a `provider` harness is a limit signal, return
/// its text: an explicit harness *error* frame that reads like a limit (any
/// provider), or, from an Antigravity harness only, its exact quota banner
/// (see [`is_harness_quota_banner`]; one chunk carries the whole banner).
///
/// Other assistant output (`agent_message_chunk`) is never inspected: the
/// model may legitimately talk about quotas or rate limits, and text inside an
/// answer must never lock an account. Error-frame text is a heuristic, so
/// callers apply at most a transient lock for it.
pub fn quota_signal(provider: SubscriptionProvider, update: &Value) -> Option<String> {
    quota_signal_masking(provider, update, &[])
}

/// [`quota_signal`] with the client-controlled model names in `ids` masked
/// out of an error frame's text before it is read as a limit (see
/// [`mask_model_ids`]).
pub fn quota_signal_masking(
    provider: SubscriptionProvider,
    update: &Value,
    ids: &[&str],
) -> Option<String> {
    let kind = update.get("sessionUpdate").and_then(Value::as_str)?;
    if kind == "agent_message_chunk" {
        return harness_quota_banner(provider, update);
    }
    if kind != "error" {
        return None;
    }
    let text = update
        .get("message")
        .or_else(|| update.get("error"))
        .map(|m| {
            m.as_str()
                .map(str::to_string)
                .unwrap_or_else(|| m.to_string())
        })
        .unwrap_or_default();
    classify_limit_text_masking(&text, ids)
        .is_some()
        .then_some(text)
}

/// The text of `update` when it is an `agent_message_chunk` holding the
/// Antigravity quota banner and `provider` is Antigravity.
pub fn harness_quota_banner(provider: SubscriptionProvider, update: &Value) -> Option<String> {
    if provider != SubscriptionProvider::Antigravity
        || update.get("sessionUpdate").and_then(Value::as_str) != Some("agent_message_chunk")
    {
        return None;
    }
    update
        .pointer("/content/text")
        .and_then(Value::as_str)
        .filter(|t| is_harness_quota_banner(t))
        .map(str::to_string)
}

/// First line of the banner Antigravity's ACP server sends, as a plain
/// `agent_message_chunk`, when Google wants the account verified before it
/// serves inference (instead of an error frame or a JSON-RPC error).
const ANTIGRAVITY_VALIDATION_TITLE: &str = "verify your account to continue.";
/// Start of the banner line carrying the verification link.
const ANTIGRAVITY_VALIDATION_LINK: &str = "verify your account:";
/// Host the verification link must point at.
const ANTIGRAVITY_VALIDATION_HOST: &str = "https://accounts.google.com/";

/// Fixed, safe description of Antigravity's verification banner. The banner
/// itself carries a one-time sign-in link (its query string holds a `plt=`
/// token): it is never stored, logged or shown to a client; this is.
pub const HARNESS_VALIDATION_SUMMARY: &str = "Google account verification required";

/// Whether `text` is Antigravity's account-verification banner: its first
/// non-empty line is exactly "Verify your account to continue." and a later
/// non-empty line starts with "Verify your account:" and holds a
/// `https://accounts.google.com/` link. Matched case-insensitively but
/// anchored on both parts, so assistant prose about verifying accounts never
/// matches. Like [`is_harness_quota_banner`], `text` is one whole
/// `agent_message_chunk`; chunks are not stitched together.
pub fn is_harness_validation_banner(text: &str) -> bool {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(first) = lines.next() else {
        return false;
    };
    first.eq_ignore_ascii_case(ANTIGRAVITY_VALIDATION_TITLE)
        && lines.any(|l| {
            let l = l.to_ascii_lowercase();
            l.starts_with(ANTIGRAVITY_VALIDATION_LINK) && l.contains(ANTIGRAVITY_VALIDATION_HOST)
        })
}

/// The text of `update` when it is an `agent_message_chunk` holding the
/// Antigravity account-verification banner and `provider` is Antigravity.
/// The text holds a sign-in token: callers keep it out of every record (see
/// [`HARNESS_VALIDATION_SUMMARY`]).
pub fn harness_validation_banner(provider: SubscriptionProvider, update: &Value) -> Option<String> {
    if provider != SubscriptionProvider::Antigravity
        || update.get("sessionUpdate").and_then(Value::as_str) != Some("agent_message_chunk")
    {
        return None;
    }
    update
        .pointer("/content/text")
        .and_then(Value::as_str)
        .filter(|t| is_harness_validation_banner(t))
        .map(str::to_string)
}

/// Start of the first line of the notice Antigravity's ACP server sends, as a
/// plain `agent_message_chunk`, when Google has disabled the account for a
/// Terms of Service violation (the turn then still ends normally).
const ANTIGRAVITY_TOS_BAN_TITLE: &str =
    "this service has been disabled in this account for violation of terms of service";
/// The appeal link the notice carries.
const ANTIGRAVITY_TOS_BAN_APPEAL: &str = "https://antigravity.google.com/appeal";
/// The error reason Google gives such an account.
const ANTIGRAVITY_TOS_BAN_REASON: &str = "tos_violation";

/// Fixed, safe description of Antigravity's Terms of Service ban notice,
/// stored and shown instead of the notice itself. Classified as
/// [`ProbeErrorClass::TosSuspended`](pill_router_core::account_health::ProbeErrorClass::TosSuspended).
pub const HARNESS_TOS_BAN_SUMMARY: &str = "Account disabled for a Terms of Service violation";

/// Whether `text` is Antigravity's Terms of Service ban notice: its first
/// non-empty line starts with "This service has been disabled in this
/// account for violation of Terms of Service", and the text holds the
/// `https://antigravity.google.com/appeal` link or a `TOS_VIOLATION` token.
/// Matched case-insensitively but anchored on both parts, so assistant prose
/// about terms of service never matches. Like [`is_harness_quota_banner`],
/// `text` is one whole `agent_message_chunk`; chunks are not stitched
/// together.
pub fn is_harness_tos_ban_banner(text: &str) -> bool {
    let Some(first) = text.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return false;
    };
    if !first
        .to_ascii_lowercase()
        .starts_with(ANTIGRAVITY_TOS_BAN_TITLE)
    {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains(ANTIGRAVITY_TOS_BAN_APPEAL) || has_word(&lower, ANTIGRAVITY_TOS_BAN_REASON)
}

/// Whether `word` occurs in `text` with no identifier character (ASCII
/// alphanumeric or `_`) on either side.
fn has_word(text: &str, word: &str) -> bool {
    let id = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(word)
        .any(|(i, w)| !text[..i].ends_with(id) && !text[i + w.len()..].starts_with(id))
}

/// The text of `update` when it is an `agent_message_chunk` holding the
/// Antigravity Terms of Service ban notice and `provider` is Antigravity.
/// Callers record [`HARNESS_TOS_BAN_SUMMARY`], never the notice.
pub fn harness_tos_ban_banner(provider: SubscriptionProvider, update: &Value) -> Option<String> {
    if provider != SubscriptionProvider::Antigravity
        || update.get("sessionUpdate").and_then(Value::as_str) != Some("agent_message_chunk")
    {
        return None;
    }
    update
        .pointer("/content/text")
        .and_then(Value::as_str)
        .filter(|t| is_harness_tos_ban_banner(t))
        .map(str::to_string)
}

// One-time sign-in tokens never reach a lock reason, log or stored error
// (also used by the usage study ledger, hence in core).
pub use pill_router_core::secret::redact_url_queries;

/// When a quota banner says the limit resets "in 3 days, 59 minutes" (or
/// "resets in 1 day, 2 hours, 5 minutes", "reset in 45 minutes", ...), the
/// moment that happens counted from `now`. Units are days, hours, minutes and
/// seconds (singular or plural, case-insensitive), separated by commas,
/// "and" or whitespace. `None` when no such phrase is found, the duration is
/// zero, or it is more than 366 days.
pub fn parse_harness_quota_reset(
    text: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let lower = text.to_ascii_lowercase();
    let rest = lower.match_indices("reset").find_map(|(i, _)| {
        let after = &lower[i + "reset".len()..];
        let after = after.strip_prefix('s').unwrap_or(after);
        let trimmed = after.trim_start();
        if trimmed.len() == after.len() {
            return None;
        }
        trimmed
            .strip_prefix("in")
            .filter(|r| r.starts_with(char::is_whitespace))
    })?;
    let mut words = rest
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty());
    let mut total: i64 = 0;
    while let Some(word) = words.next() {
        if word == "and" {
            continue;
        }
        let Ok(n) = word.parse::<u32>() else { break };
        let Some(raw_unit) = words.next() else { break };
        let unit = raw_unit.trim_end_matches(|c: char| !c.is_ascii_alphabetic());
        let secs: i64 = match unit {
            "day" | "days" => 86_400,
            "hour" | "hours" => 3_600,
            "minute" | "minutes" => 60,
            "second" | "seconds" => 1,
            _ => break,
        };
        total = total.checked_add(i64::from(n).checked_mul(secs)?)?;
        // A sentence ends the duration.
        if raw_unit.ends_with('.') {
            break;
        }
    }
    if total <= 0 {
        return None;
    }
    pill_router_core::times::time_from(now, chrono::TimeDelta::try_seconds(total)?)
}

/// Extract plain text from ACP content blocks (used for logging and the HTTP bridge).
pub fn content_text(blocks: &[Value]) -> String {
    blocks
        .iter()
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_usage_is_read_field_by_field() {
        const CLAUDE: SubscriptionProvider = SubscriptionProvider::ClaudeCode;
        let read = |usage: Value| TurnUsage::of_result(CLAUDE, &json!({"usage": usage}));
        assert_eq!(
            read(
                json!({"inputTokens": 1, "outputTokens": 2, "cachedReadTokens": 3,
                "cachedWriteTokens": 4, "thoughtTokens": 5, "totalTokens": 99})
            ),
            Some(TurnUsage {
                input_tokens: 1,
                output_tokens: 2,
                cache_read_tokens: 3,
                cache_write_tokens: 4,
                thought_tokens: 5,
            })
        );
        // What cannot be read is 0 and leaves the rest alone.
        for bad in [
            json!(null),
            json!(-1),
            json!("7"),
            json!(1.5),
            json!([7]),
            json!(MAX_TOKEN_COUNT + 1),
            json!(u64::MAX),
        ] {
            let used = read(json!({"inputTokens": bad, "outputTokens": MAX_TOKEN_COUNT}));
            let want = TurnUsage {
                output_tokens: MAX_TOKEN_COUNT,
                ..Default::default()
            };
            assert_eq!(used, Some(want), "{bad}");
        }
        for none in [json!(null), json!({}), json!([1]), json!("x"), json!(3)] {
            assert_eq!(read(none.clone()), None, "{none}");
        }
        assert_eq!(read(json!({"inputTokens": 0, "outputTokens": 0})), None);
        assert_eq!(TurnUsage::of_result(CLAUDE, &json!({})), None);
        assert_eq!(TurnUsage::of_result(CLAUDE, &Value::Null), None);
    }

    #[test]
    fn turn_usage_is_read_only_from_harnesses_whose_counts_are_known() {
        let result = json!({"usage": {"inputTokens": 10000, "outputTokens": 200,
            "cachedReadTokens": 8000, "thoughtTokens": 1500, "totalTokens": 11700}});
        let read: Vec<SubscriptionProvider> = SubscriptionProvider::ALL
            .into_iter()
            .filter(|p| TurnUsage::of_result(*p, &result).is_some())
            .collect();
        assert_eq!(
            read,
            [
                SubscriptionProvider::ClaudeCode,
                SubscriptionProvider::Codex,
                SubscriptionProvider::Antigravity
            ]
        );
    }

    /// The second turn of a real session on build 1.5.2. The total is the
    /// input, the cached tokens and the output, so the cache is not in the
    /// input and the thoughts are not beside the output.
    #[test]
    fn an_antigravity_result_is_read_as_it_stands() {
        let result = json!({"stopReason": "end_turn", "usage": {"inputTokens": 2241,
            "outputTokens": 120, "cachedReadTokens": 10414, "cachedWriteTokens": 0,
            "thoughtTokens": 116, "totalTokens": 12775}});
        assert_eq!(
            TurnUsage::of_result(SubscriptionProvider::Antigravity, &result),
            Some(TurnUsage {
                input_tokens: 2241,
                output_tokens: 120,
                cache_read_tokens: 10414,
                cache_write_tokens: 0,
                thought_tokens: 116,
            })
        );
    }

    #[test]
    fn roundtrip_all_kinds() {
        let msgs = [
            Message::request(
                RequestId::Num(1),
                "initialize",
                json!({"protocolVersion": 1}),
            ),
            Message::request(RequestId::Str("a".into()), "x", Value::Null),
            Message::notification("session/cancel", json!({"sessionId": "s"})),
            Message::response(RequestId::Num(2), Ok(json!({"ok": true}))),
            Message::response(RequestId::Str("b".into()), Err(RpcError::new(-1, "boom"))),
        ];
        for m in msgs {
            let back = Message::parse_str(&m.to_line()).unwrap();
            assert_eq!(back, m);
        }
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(
            Message::parse_str("{").unwrap_err().code,
            codes::PARSE_ERROR
        );
        assert_eq!(
            Message::parse_str("[1]").unwrap_err().code,
            codes::INVALID_REQUEST
        );
        assert_eq!(
            Message::parse_str("{\"result\":1}").unwrap_err().code,
            codes::INVALID_REQUEST
        );
    }

    #[test]
    fn echoed_client_model_names_are_masked_before_limit_matching() {
        let ids = ["bad-quota", "ghost-tpm-1", "claude-overloaded"];
        for msg in [
            "invalid model: bad-quota",
            "model `ghost-tpm-1` not found",
            "unknown model CLAUDE-OVERLOADED",
            "harness rejected model `bad-quota`: harness did not answer",
        ] {
            let e = RpcError::new(-32602, msg);
            assert!(e.is_quota(), "unmasked must still match: {msg}");
            assert_eq!(e.lock_kind_masking(&ids), None, "{msg}");
            let data = RpcError::new(-1, "failed").with_data(json!({"detail": msg}));
            assert_eq!(data.lock_kind_masking(&ids), None, "{msg}");
        }
        // A real limit next to an echoed name still counts, and the
        // structured code is never second-guessed.
        assert_eq!(
            RpcError::new(-1, "usage limit reached for bad-quota").lock_kind_masking(&ids),
            Some(LockKind::Hard)
        );
        assert_eq!(
            RpcError::new(-1, "429 tpm exceeded on ghost-tpm-1").lock_kind_masking(&ids),
            Some(LockKind::Transient)
        );
        assert_eq!(
            RpcError::new(codes::QUOTA_EXHAUSTED, "bad-quota").lock_kind_masking(&ids),
            Some(LockKind::Hard)
        );
        // Empty ids mask nothing.
        assert_eq!(
            classify_limit_text_masking("quota", &[""]),
            Some(LockKind::Hard)
        );
        // Error frames are masked the same way.
        let frame = json!({"sessionUpdate": "error", "message": "model bad-quota not found"});
        assert!(quota_signal(SubscriptionProvider::ClaudeCode, &frame).is_some());
        assert!(quota_signal_masking(SubscriptionProvider::ClaudeCode, &frame, &ids).is_none());
    }

    #[test]
    fn quota_detection() {
        assert!(RpcError::new(-32000, "Usage limit reached for this account").is_quota());
        assert!(RpcError::new(codes::QUOTA_EXHAUSTED, "x").is_quota());
        assert!(
            RpcError::new(-1, "x")
                .with_data(json!({"type": "rate_limit_error"}))
                .is_quota()
        );
        assert!(!RpcError::new(-32602, "bad params").is_quota());
        let e = RpcError::new(-1, "quota").with_data(json!({"resetsAt": "2030-01-01T00:00:00Z"}));
        assert!(e.resets_at().is_some());

        // Assistant text never counts as a limit signal.
        let chunk = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "You've hit your usage limit"}});
        for p in [
            SubscriptionProvider::ClaudeCode,
            SubscriptionProvider::Antigravity,
        ] {
            assert!(quota_signal(p, &chunk).is_none());
        }
        let err = json!({"sessionUpdate": "error", "message": "You've hit your usage limit"});
        assert!(quota_signal(SubscriptionProvider::ClaudeCode, &err).is_some());
        let ok = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hello"}});
        assert!(quota_signal(SubscriptionProvider::ClaudeCode, &ok).is_none());
        assert!(is_visible_update(&ok));
        assert!(!is_visible_update(
            &json!({"sessionUpdate": "available_commands_update"})
        ));
    }

    #[test]
    fn antigravity_quota_banner_is_a_quota_signal() {
        let banner = "Usage Limit Reached\n\nYou have reached your current quota for this period. Your limit will reset in 3 days, 59 minutes.";
        const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
        let chunk = |t: &str| json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": t}});
        assert_eq!(quota_signal(AG, &chunk(banner)).as_deref(), Some(banner));
        assert_eq!(
            harness_quota_banner(AG, &chunk(banner)).as_deref(),
            Some(banner)
        );
        assert!(quota_signal(AG, &chunk(&format!("\n  {}", banner.to_uppercase()))).is_some());

        // The banner is Antigravity's own: other harnesses never match it.
        for p in [
            SubscriptionProvider::ClaudeCode,
            SubscriptionProvider::Codex,
            SubscriptionProvider::Muse,
        ] {
            assert!(quota_signal(p, &chunk(banner)).is_none(), "{p}");
            assert!(harness_quota_banner(p, &chunk(banner)).is_none(), "{p}");
        }

        // Ordinary assistant prose about limits and quotas never matches.
        for prose in [
            "Usage limit reached? Here is how quotas work.",
            "You have reached your current quota for this period.",
            "Usage Limit Reached",
            "The banner says \"Usage Limit Reached\nYou have reached your current quota\".",
            "Here is an example:\nUsage Limit Reached\n\nYou have reached your current quota.",
            "Usage Limit Reached\n\nThis is a heading in my essay about API quotas.",
            "When you see usage limit reached, you have reached your current quota.",
        ] {
            assert!(quota_signal(AG, &chunk(prose)).is_none(), "{prose:?}");
        }
        // Only message chunks (and error frames) are inspected.
        let thought = json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": banner}});
        assert!(quota_signal(AG, &thought).is_none());
        let no_text = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "image"}});
        assert!(quota_signal(AG, &no_text).is_none());
    }

    #[test]
    fn banner_split_across_chunks_does_not_match() {
        // Live traces send the banner as one chunk; a title-only chunk (or
        // the body on its own) must never be taken for it.
        const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
        let chunk = |t: &str| json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": t}});
        for part in [
            "Usage Limit Reached",
            "Usage Limit Reached\n\n",
            "\n\nYou have reached your current quota for this period. Your limit will reset in 3 days, 59 minutes.",
        ] {
            assert!(quota_signal(AG, &chunk(part)).is_none(), "{part:?}");
        }
    }

    const VALIDATION_BANNER: &str = "Verify your account to continue.\n\nVerify your account: https://accounts.google.com/v3/signin/continue?plt=SECRETPLT123&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini";

    #[test]
    fn antigravity_validation_banner_is_detected() {
        const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
        let chunk = |t: &str| json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": t}});
        assert!(is_harness_validation_banner(VALIDATION_BANNER));
        assert_eq!(
            harness_validation_banner(AG, &chunk(VALIDATION_BANNER)).as_deref(),
            Some(VALIDATION_BANNER)
        );
        // Case and surrounding whitespace do not matter.
        for variant in [
            format!("\n  {}  \n", VALIDATION_BANNER.to_uppercase()),
            VALIDATION_BANNER.to_lowercase(),
            VALIDATION_BANNER.replace("\n\n", "\r\n   \r\n\t"),
        ] {
            assert!(
                harness_validation_banner(AG, &chunk(&variant)).is_some(),
                "{variant:?}"
            );
        }
        // It is not a quota banner, and a quota banner is not this.
        assert!(!is_harness_quota_banner(VALIDATION_BANNER));
        assert!(quota_signal(AG, &chunk(VALIDATION_BANNER)).is_none());
        assert!(!is_harness_validation_banner(
            "Usage Limit Reached\n\nYou have reached your current quota for this period."
        ));
    }

    #[test]
    fn validation_banner_is_antigravity_only() {
        let chunk = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": VALIDATION_BANNER}});
        for p in [
            SubscriptionProvider::ClaudeCode,
            SubscriptionProvider::Codex,
            SubscriptionProvider::Muse,
        ] {
            assert!(harness_validation_banner(p, &chunk).is_none(), "{p}");
        }
        // Only message chunks are inspected.
        const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
        for kind in ["agent_thought_chunk", "user_message_chunk", "error"] {
            let u = json!({"sessionUpdate": kind, "content": {"type": "text", "text": VALIDATION_BANNER}});
            assert!(harness_validation_banner(AG, &u).is_none(), "{kind}");
        }
        let no_text = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "image"}});
        assert!(harness_validation_banner(AG, &no_text).is_none());
    }

    #[test]
    fn prose_and_partial_validation_banners_do_not_match() {
        for text in [
            // Prose about verification.
            "To keep using the service, verify your account to continue.",
            "Verify your account to continue. Here is how Google's flow works.",
            "Here is the banner:\nVerify your account to continue.\n\nVerify your account: https://accounts.google.com/x",
            "Verify your account to continue.\n\nYou can verify your account at https://accounts.google.com/.",
            // Title only, link only, or a link elsewhere.
            "Verify your account to continue.",
            "Verify your account to continue.\n\n",
            "\n\nVerify your account: https://accounts.google.com/v3/signin/continue?plt=x",
            "Verify your account to continue.\n\nVerify your account: https://example.com/accounts.google.com",
            "Verify your account to continue.\n\nVerify your account: http://accounts.google.com/v3",
            "Verify your account to continue.\n\nVerify your account:",
            // The link line must come after the title, not before it.
            "Verify your account: https://accounts.google.com/x\nVerify your account to continue.",
            "",
        ] {
            assert!(!is_harness_validation_banner(text), "{text:?}");
        }
    }

    /// Antigravity's ban notice for an account Google disabled for a Terms
    /// of Service violation, word for word as the live account sent it (one
    /// `agent_message_chunk`).
    const TOS_BAN_BANNER: &str = "This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product.\n\nSubmit Appeal: https://antigravity.google.com/appeal";

    #[test]
    fn antigravity_tos_ban_banner_is_detected() {
        const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
        let chunk = |t: &str| json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": t}});
        assert!(is_harness_tos_ban_banner(TOS_BAN_BANNER));
        assert_eq!(
            harness_tos_ban_banner(AG, &chunk(TOS_BAN_BANNER)).as_deref(),
            Some(TOS_BAN_BANNER)
        );
        for variant in [
            // The bare appeal link, without the "Submit Appeal: " label.
            TOS_BAN_BANNER.replace("Submit Appeal: ", ""),
            // On one line, with no full stop after the title.
            "This service has been disabled in this account for violation of Terms of Service https://antigravity.google.com/appeal".to_string(),
            // Case and surrounding whitespace do not matter.
            format!("\n  {}  \n", TOS_BAN_BANNER.to_uppercase()),
            TOS_BAN_BANNER.replace("\n\n", "\r\n   \r\n\t"),
            // The error reason instead of the appeal link.
            "This service has been disabled in this account for violation of Terms of Service.\nReason: TOS_VIOLATION".to_string(),
            "This service has been disabled in this account for violation of Terms of Service. (tos_violation)".to_string(),
        ] {
            assert!(
                harness_tos_ban_banner(AG, &chunk(&variant)).is_some(),
                "{variant:?}"
            );
        }
        // Neither a quota nor a verification banner, and they are not this.
        assert!(!is_harness_quota_banner(TOS_BAN_BANNER));
        assert!(quota_signal(AG, &chunk(TOS_BAN_BANNER)).is_none());
        assert!(!is_harness_validation_banner(TOS_BAN_BANNER));
        assert!(!is_harness_tos_ban_banner(VALIDATION_BANNER));
        assert!(!is_harness_tos_ban_banner(
            "Usage Limit Reached\n\nYou have reached your current quota for this period."
        ));
    }

    #[test]
    fn tos_ban_summary_classifies_as_tos_suspended() {
        use pill_router_core::account_health::{ProbeErrorClass, classify_probe_error_for};
        for model in [None, Some("gemini-3-flash"), Some("claude-sonnet-4-6")] {
            assert_eq!(
                classify_probe_error_for(HARNESS_TOS_BAN_SUMMARY, model),
                ProbeErrorClass::TosSuspended,
                "{model:?}"
            );
        }
    }

    #[test]
    fn tos_ban_banner_is_antigravity_only() {
        let chunk = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": TOS_BAN_BANNER}});
        for p in [
            SubscriptionProvider::ClaudeCode,
            SubscriptionProvider::Codex,
            SubscriptionProvider::Muse,
        ] {
            assert!(harness_tos_ban_banner(p, &chunk).is_none(), "{p}");
        }
        // Only message chunks are inspected.
        const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
        for kind in ["agent_thought_chunk", "user_message_chunk", "error"] {
            let u =
                json!({"sessionUpdate": kind, "content": {"type": "text", "text": TOS_BAN_BANNER}});
            assert!(harness_tos_ban_banner(AG, &u).is_none(), "{kind}");
        }
        let no_text = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "image"}});
        assert!(harness_tos_ban_banner(AG, &no_text).is_none());
    }

    #[test]
    fn prose_and_partial_tos_ban_banners_do_not_match() {
        for text in [
            // Prose about terms of service.
            "Using this tool may violate the Terms of Service; see https://antigravity.google.com/appeal.",
            "Your account could be disabled for violation of Terms of Service (TOS_VIOLATION).",
            "Here is the notice:\nThis service has been disabled in this account for violation of Terms of Service. https://antigravity.google.com/appeal",
            "Google says: This service has been disabled in this account for violation of Terms of Service. https://antigravity.google.com/appeal",
            // The sentence without the link or the reason, or with neither
            // in a form that counts.
            "This service has been disabled in this account for violation of Terms of Service.",
            "This service has been disabled in this account for violation of Terms of Service.\n\n",
            "This service has been disabled in this account for violation of Terms of Service. Appeal at https://example.com/appeal",
            "This service has been disabled in this account for violation of Terms of Service. http://antigravity.google.com/appeal",
            "This service has been disabled in this account for violation of Terms of Service. NOT_A_TOS_VIOLATION_CODE",
            // Link or reason only, or the sentence cut short.
            "https://antigravity.google.com/appeal",
            "TOS_VIOLATION",
            "This service has been disabled in this account. https://antigravity.google.com/appeal",
            // Split across chunks: each part on its own.
            "\n\nhttps://antigravity.google.com/appeal",
            "",
        ] {
            assert!(!is_harness_tos_ban_banner(text), "{text:?}");
        }
    }

    #[test]
    fn url_queries_and_plt_tokens_are_redacted() {
        let r = redact_url_queries(VALIDATION_BANNER);
        assert!(!r.contains("SECRETPLT123"), "{r}");
        assert!(!r.contains("continue="), "{r}");
        assert!(
            r.contains("https://accounts.google.com/v3/signin/continue?[redacted]"),
            "{r}"
        );
        assert!(r.starts_with("Verify your account to continue."), "{r}");
        // Several links, mixed case scheme, fragments, quotes.
        let r = redact_url_queries(
            "see HTTPS://a.example/x?token=abc and \"http://b.example/#frag\" then https://c.example/plain.",
        );
        assert_eq!(
            r,
            "see HTTPS://a.example/x?[redacted] and \"http://b.example/?[redacted]\" then https://c.example/plain."
        );
        // A bare `plt=` value outside a link is masked too.
        assert_eq!(
            redact_url_queries("token PLT=abc123&next=1; plt=xyz"),
            "token PLT=[redacted]&next=1; plt=[redacted]"
        );
        assert_eq!(redact_url_queries("plt="), "plt=");
        assert_eq!(
            redact_url_queries("(plt=abc) [plt=def]"),
            "(plt=[redacted]) [plt=[redacted]]"
        );
        assert_eq!(redact_url_queries("nothing to hide"), "nothing to hide");
        // Links that are only scheme-like text are kept as they are.
        assert_eq!(
            redact_url_queries("httpx http:/x https:/y http://z?q"),
            "httpx http:/x https:/y http://z?[redacted]"
        );
        // Linear in the reason's size: many links of one scheme (no second
        // scheme to search for) stay fast.
        let many = "see http://h.example/p?plt=x ".repeat(20_000);
        let r = redact_url_queries(&many);
        assert!(!r.contains("plt=x"));
        assert_eq!(r.matches("?[redacted]").count(), 20_000);
        // Non-ASCII text around links survives intact.
        assert_eq!(
            redact_url_queries("ünïcode https://x.example/a?b=c ✓"),
            "ünïcode https://x.example/a?[redacted] ✓"
        );
    }

    #[test]
    fn quota_banner_reset_time_is_parsed() {
        use chrono::{TimeZone, Utc};
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap();
        let at = |t: &str| parse_harness_quota_reset(t, now).map(|r| (r - now).num_seconds());
        let d = 86_400;
        let h = 3_600;
        assert_eq!(
            at(
                "Usage Limit Reached\n\nYou have reached your current quota for this period. Your limit will reset in 3 days, 59 minutes."
            ),
            Some(3 * d + 59 * 60)
        );
        assert_eq!(
            at("Your limit resets in 1 day, 2 hours, 5 minutes"),
            Some(d + 2 * h + 5 * 60)
        );
        assert_eq!(at("It will reset in 45 minutes."), Some(45 * 60));
        assert_eq!(at("RESET IN 2 Hours"), Some(2 * h));
        assert_eq!(at("resets in 2 hours, 30 seconds"), Some(2 * h + 30));
        assert_eq!(at("resets in 1 hour and 1 second"), Some(h + 1));
        assert_eq!(
            at("reset in 10 minutes. Upgrade for 5 hours more"),
            Some(600)
        );
        for bad in [
            "",
            "Usage Limit Reached",
            "reset in soon",
            "reset in 0 minutes",
            "reset in -5 minutes",
            "reset in 5 fortnights",
            "reset in 5",
            "resetting in 5 minutes",
            "reset  5 minutes",
            "reset in 4294967295 days, 4294967295 days, 4294967295 days",
        ] {
            assert_eq!(at(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_quota_banner_reset_more_than_366_days_away_is_no_reset() {
        let now = chrono::Utc::now();
        let most = now + chrono::Duration::days(366);
        for (text, reset) in [
            ("reset in 366 days", Some(most)),
            ("reset in 366 days, 1 second", None),
            ("reset in 4294967295 days", None),
        ] {
            assert_eq!(parse_harness_quota_reset(text, now), reset, "{text}");
        }
    }

    #[test]
    fn rate_limits_are_transient_usage_limits_are_hard() {
        let rl = RpcError::new(-32000, "Rate limit reached: 40000 tokens per minute (TPM)");
        assert_eq!(rl.lock_kind(), Some(LockKind::Transient));
        let rl = RpcError::new(
            -32000,
            "429 Too Many Requests, quota of requests per minute",
        );
        assert_eq!(rl.lock_kind(), Some(LockKind::Transient));
        let usage = RpcError::new(-32000, "Usage limit reached for this account")
            .with_data(json!({"type": "rate_limit_error"}));
        assert_eq!(usage.lock_kind(), Some(LockKind::Hard));
        assert_eq!(
            RpcError::new(codes::QUOTA_EXHAUSTED, "x").lock_kind(),
            Some(LockKind::Hard)
        );
        assert_eq!(
            RpcError::new(-1, "monthly quota exceeded").lock_kind(),
            Some(LockKind::Hard)
        );
        assert_eq!(RpcError::new(-1, "bad params").lock_kind(), None);
    }
}
