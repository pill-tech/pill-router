//! Protocol-neutral request and stream model used for dialect translation.

use pill_router_core::ApiDialect;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum ImageSource {
    Url { url: String },
    Base64 { media_type: String, data: String },
}

impl ImageSource {
    /// `data:` URLs decode into an inline source without any fetch.
    pub fn from_url(url: &str) -> ImageSource {
        if let Some(rest) = url.strip_prefix("data:") {
            if let Some((meta, data)) = rest.split_once(',') {
                if let Some(media_type) = meta.strip_suffix(";base64") {
                    return ImageSource::Base64 {
                        media_type: media_type.to_string(),
                        data: data.to_string(),
                    };
                }
            }
        }
        ImageSource::Url {
            url: url.to_string(),
        }
    }

    pub fn as_data_url(&self) -> String {
        match self {
            ImageSource::Url { url } => url.clone(),
            ImageSource::Base64 { media_type, data } => format!("data:{media_type};base64,{data}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum ContentPart {
    Text {
        text: String,
    },
    Image {
        source: ImageSource,
    },
    Thinking {
        text: String,
        signature: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
        /// Producer signature bound to this call (Gemini `thoughtSignature`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonMessage {
    pub role: Role,
    pub content: Vec<ContentPart>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonTool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Value,
}

/// A request in neutral form.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CanonicalRequest {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<CanonMessage>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub stream: bool,
    pub tools: Vec<CanonTool>,
    pub tool_choice: Option<Value>,
    /// Reasoning/thinking configuration in the client's original shape.
    pub thinking: Option<Value>,
    /// Unknown top-level fields, forwarded only to the same dialect they came from.
    pub extra: Map<String, Value>,
    /// Dialect the client spoke (decides where `extra` and signatures may go).
    pub origin: Option<ApiDialect>,
}

impl CanonicalRequest {
    /// Concatenated user-visible text, used when a target only takes a prompt.
    pub fn prompt_text(&self) -> String {
        let mut out = String::new();
        if let Some(s) = &self.system {
            out.push_str(s);
            out.push_str("\n\n");
        }
        for m in &self.messages {
            for p in &m.content {
                if let ContentPart::Text { text } = p {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(text);
                }
            }
        }
        out
    }

    /// Mutable iterator over every image part.
    pub fn images_mut(&mut self) -> impl Iterator<Item = &mut ImageSource> {
        self.messages.iter_mut().flat_map(|m| {
            m.content.iter_mut().filter_map(|p| match p {
                ContentPart::Image { source } => Some(source),
                _ => None,
            })
        })
    }
}

/// Token usage. `input_tokens` excludes cache reads/writes in every dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

impl Usage {
    /// Merge a (possibly partial, cumulative) report: field-wise max.
    pub fn merge(&mut self, other: &Usage) {
        self.input_tokens = self.input_tokens.max(other.input_tokens);
        self.output_tokens = self.output_tokens.max(other.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.max(other.reasoning_tokens);
        self.cache_read_tokens = self.cache_read_tokens.max(other.cache_read_tokens);
        self.cache_write_tokens = self.cache_write_tokens.max(other.cache_write_tokens);
    }
}

/// How an upstream failure should be treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Overload / capacity / brief rate limit. Retry elsewhere, lock briefly.
    Transient,
    /// Quota exhausted. Lock hard and fail over.
    QuotaExhausted,
    /// Credentials rejected.
    Auth,
    /// The request itself is bad; failing over will not help.
    Invalid,
    /// Anything else.
    Other,
}

/// Neutral stream event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum StreamEvent {
    MessageStart {
        id: Option<String>,
        model: Option<String>,
    },
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    SignatureDelta {
        signature: String,
    },
    ToolCallStart {
        id: String,
        name: String,
    },
    ToolCallDelta {
        id: String,
        arguments: String,
    },
    ImageOutput {
        media_type: String,
        data: String,
    },
    Usage {
        usage: Usage,
    },
    Stop {
        reason: String,
    },
    Error {
        kind: ErrorKind,
        message: String,
    },
    /// A finished Responses output item with no neutral equivalent
    /// (`custom_tool_call`, `local_shell_call`, `web_search_call`, `mcp_call`,
    /// ...), carried verbatim. A Responses client gets it back as is; other
    /// dialects have no slot for it and drop it.
    RawItem {
        item: Value,
    },
    /// Refusal text from the model (a Responses `refusal` content part).
    RefusalDelta {
        text: String,
    },
    /// An early sign of real upstream output whose content arrives later or
    /// has no neutral form (an opaque item being added, custom tool input
    /// deltas, encrypted-only reasoning, ...). It counts as progress in every
    /// mode, passthrough and translate alike, so the pre-commit peek commits
    /// the stream. Writers and `Assembled::push` drop it.
    Progress,
}

impl StreamEvent {
    /// Real user-visible progress: commits a stream to the client.
    pub fn is_progress(&self) -> bool {
        match self {
            StreamEvent::TextDelta { text } => !text.is_empty(),
            StreamEvent::ThinkingDelta { text } => !text.is_empty(),
            StreamEvent::RefusalDelta { text } => !text.is_empty(),
            StreamEvent::ToolCallStart { .. }
            | StreamEvent::ToolCallDelta { .. }
            | StreamEvent::ImageOutput { .. }
            | StreamEvent::RawItem { .. }
            | StreamEvent::Progress => true,
            _ => false,
        }
    }
}

/// Short-window (per-minute / burst) rate limiting: transient, never a hard lock.
fn is_short_window_rate_limit(s: &str) -> bool {
    [
        "per minute",
        "per_minute",
        "per min",
        "perminute",
        "tokens per min",
        "requests per min",
        "(tpm)",
        "(rpm)",
        " tpm",
        " rpm",
        "tpm:",
        "rpm:",
        "too many requests",
        "rate_limit",
        "rate limit",
        "ratelimit",
        "requests_per_minute",
        "tokens_per_minute",
        "slow down",
    ]
    .iter()
    .any(|k| s.contains(k))
}

/// Explicit account/billing exhaustion markers: always a hard quota error.
fn is_explicit_quota_exhaustion(s: &str) -> bool {
    [
        "insufficient_quota",
        "usage_limit_reached",
        "usage_limit",
        "usage limit",
        "exceeded your current quota",
        "billing",
        "credit balance",
        "per day",
        "per_day",
        "perday",
        "daily limit",
        "weekly limit",
    ]
    .iter()
    .any(|k| s.contains(k))
}

/// Classify a free-form upstream error into an [`ErrorKind`].
///
/// Per-minute (TPM/RPM) rate limiting is checked *before* the broad
/// `quota` / `limit reached` substrings, so a transient 429 never becomes a
/// one-hour hard lock. Explicit exhaustion markers (`insufficient_quota`,
/// `usage_limit_reached`, daily/weekly limits) always win.
pub fn classify_error_text(kind_hint: &str, message: &str) -> ErrorKind {
    let s = format!("{kind_hint} {message}").to_ascii_lowercase();
    if is_explicit_quota_exhaustion(&s) {
        return ErrorKind::QuotaExhausted;
    }
    if is_short_window_rate_limit(&s) {
        return ErrorKind::Transient;
    }
    if s.contains("quota") || s.contains("limit reached") {
        return ErrorKind::QuotaExhausted;
    }
    if s.contains("overload")
        || s.contains("capacity")
        || s.contains("unavailable")
        || s.contains("resource_exhausted")
        || s.contains("timeout")
        || s.contains("timed out")
        || s.contains("server_error")
        || s.contains("internal")
    {
        return ErrorKind::Transient;
    }
    if s.contains("authentication") || s.contains("unauthorized") || s.contains("permission") {
        return ErrorKind::Auth;
    }
    if s.contains("invalid_request")
        || s.contains("invalid argument")
        || s.contains("invalid_argument")
        || s.contains("context_length_exceeded")
    {
        return ErrorKind::Invalid;
    }
    ErrorKind::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_url_parses() {
        let s = ImageSource::from_url("data:image/png;base64,AAAA");
        assert_eq!(
            s,
            ImageSource::Base64 {
                media_type: "image/png".into(),
                data: "AAAA".into()
            }
        );
        assert_eq!(s.as_data_url(), "data:image/png;base64,AAAA");
        assert!(matches!(
            ImageSource::from_url("https://x/y.png"),
            ImageSource::Url { .. }
        ));
    }

    #[test]
    fn classifier() {
        assert_eq!(
            classify_error_text("overloaded_error", "Overloaded"),
            ErrorKind::Transient
        );
        assert_eq!(
            classify_error_text("", "insufficient_quota"),
            ErrorKind::QuotaExhausted
        );
        assert_eq!(
            classify_error_text("invalid_request_error", "bad"),
            ErrorKind::Invalid
        );
        // Codex reports an oversized prompt in-stream with this code.
        assert_eq!(
            classify_error_text(
                "context_length_exceeded",
                "Your input exceeds the context window of this model."
            ),
            ErrorKind::Invalid
        );
    }

    #[test]
    fn raw_items_and_refusals_are_progress() {
        assert!(
            StreamEvent::RawItem {
                item: serde_json::json!({"type": "custom_tool_call"})
            }
            .is_progress()
        );
        assert!(StreamEvent::RefusalDelta { text: "No.".into() }.is_progress());
        assert!(!StreamEvent::RefusalDelta { text: "".into() }.is_progress());
    }

    #[test]
    fn per_minute_rate_limits_are_transient_not_hard() {
        for (k, m) in [
            (
                "rate_limit_exceeded",
                "Rate limit reached for gpt-x in organization org-1 on tokens per min (TPM): Limit 30000",
            ),
            (
                "rate_limit_error",
                "This request would exceed your organization's rate limit of 50,000 input tokens per minute",
            ),
            (
                "RESOURCE_EXHAUSTED",
                "Quota exceeded for metric: generate_content_requests_per_minute",
            ),
            ("", "Too Many Requests"),
        ] {
            assert_eq!(classify_error_text(k, m), ErrorKind::Transient, "{m}");
        }
        for (k, m) in [
            ("insufficient_quota", "You exceeded your current quota"),
            ("usage_limit_reached", "The usage limit has been reached"),
            (
                "RESOURCE_EXHAUSTED",
                "Quota exceeded for metric: generate_content_requests_per_day",
            ),
            ("", "monthly quota exhausted"),
            ("", "5-hour limit reached"),
        ] {
            assert_eq!(classify_error_text(k, m), ErrorKind::QuotaExhausted, "{m}");
        }
    }
}
