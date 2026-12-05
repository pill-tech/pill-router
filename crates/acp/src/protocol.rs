//! JSON-RPC 2.0 framing and the ACP (Agent Client Protocol) payloads pill-router uses.
//!
//! Session updates and agent→client requests are kept as raw [`Value`]s so
//! unknown `sessionUpdate` kinds and future fields survive the round trip.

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
        classify_limit_text(&self.message).or_else(|| {
            self.data
                .as_ref()
                .and_then(|d| classify_limit_text(&d.to_string()))
        })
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
pub fn is_harness_quota_banner(text: &str) -> bool {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(first) = lines.next() else {
        return false;
    };
    first.eq_ignore_ascii_case(ANTIGRAVITY_QUOTA_TITLE)
        && lines.any(|l| l.to_ascii_lowercase().starts_with(ANTIGRAVITY_QUOTA_BODY))
}

/// If a `session/update` is a harness limit signal, return its text: an
/// explicit harness *error* frame that reads like a limit, or Antigravity's
/// exact quota banner (see [`is_harness_quota_banner`]).
///
/// Other assistant output (`agent_message_chunk`) is never inspected: the
/// model may legitimately talk about quotas or rate limits, and text inside an
/// answer must never lock an account. Error-frame text is a heuristic, so
/// callers apply at most a transient lock for it.
pub fn quota_signal(update: &Value) -> Option<String> {
    let kind = update.get("sessionUpdate").and_then(Value::as_str)?;
    if kind == "agent_message_chunk" {
        return update
            .pointer("/content/text")
            .and_then(Value::as_str)
            .filter(|t| is_harness_quota_banner(t))
            .map(str::to_string);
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
    is_quota_text(&text).then_some(text)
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
        assert!(quota_signal(&chunk).is_none());
        let err = json!({"sessionUpdate": "error", "message": "You've hit your usage limit"});
        assert!(quota_signal(&err).is_some());
        let ok = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hello"}});
        assert!(quota_signal(&ok).is_none());
        assert!(quota_signal(&ok).is_none());
        assert!(is_visible_update(&ok));
        assert!(!is_visible_update(
            &json!({"sessionUpdate": "available_commands_update"})
        ));
    }

    #[test]
    fn antigravity_quota_banner_is_a_quota_signal() {
        let banner = "Usage Limit Reached\n\nYou have reached your current quota for this period. Your limit will reset in 3 days, 59 minutes.";
        let chunk = |t: &str| json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": t}});
        assert_eq!(quota_signal(&chunk(banner)).as_deref(), Some(banner));
        assert!(quota_signal(&chunk(&format!("\n  {}", banner.to_uppercase()))).is_some());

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
            assert!(quota_signal(&chunk(prose)).is_none(), "{prose:?}");
        }
        // Only message chunks (and error frames) are inspected.
        let thought = json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": banner}});
        assert!(quota_signal(&thought).is_none());
        let no_text = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "image"}});
        assert!(quota_signal(&no_text).is_none());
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
