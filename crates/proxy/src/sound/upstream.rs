//! The one upstream call Sound makes: an MCP `tools/call` to the ChatGPT
//! plugin endpoint, with one of the [`UpstreamTool`]s.
//!
//! That endpoint also serves the account owner's own connectors (mail, code
//! hosting, settings), so the tool is an enum: no caller text can name one.
//!
//! Replies carry signed links and upstream ids: nothing here has `Debug` or
//! logs a body.

use axum::http::{HeaderMap, header};
use futures::StreamExt;
use pill_router_core::Destination;
use pill_router_core::{AccountConfig, OAuthCredential, RouterConfig, SubscriptionProvider};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::ErrorCode;
use crate::engine::retry_hint;
use crate::oauth::{CodexClientHeaders, codex_turn_identity_headers, http_oauth_allowed};
use crate::sse::SseParser;
use crate::state::ProxyState;

const PATH: &str = "/backend-api/ps/mcp";
const PROTOCOL_VERSION: &str = "2025-06-18";
const REQUEST_ID: u64 = 1;
/// Largest reply read (the stock voice list is about 175 KB).
const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;

/// Every upstream tool the router ever calls.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum UpstreamTool {
    GenerateAudio,
    ExtendAudio,
    GetAudioResult,
    ListVoices,
}

impl UpstreamTool {
    fn name(self) -> &'static str {
        match self {
            Self::GenerateAudio => "sound.generate_audio",
            Self::ExtendAudio => "sound.extend_audio",
            Self::GetAudioResult => "sound.get_audio_result",
            Self::ListVoices => "sound.list_voices",
        }
    }
}

/// What one call came to.
pub(super) enum Answer {
    Reply(ToolReply),
    /// The request never left: no connection, or nothing to sign it with.
    NotSent,
    /// Turned away before it was taken on (401, 403, 429).
    Refused {
        status: u16,
        retry_after: Option<chrono::Duration>,
    },
    /// The account has no Sound at all (404, or JSON-RPC unknown method).
    Unsupported {
        status: u16,
    },
    /// Refused as malformed (another 4xx, a redirect or a JSON-RPC error).
    Rejected {
        status: u16,
    },
    /// Sent, with no clear answer: it may have been carried out.
    Unclear {
        status: Option<u16>,
    },
}

/// Call `tool` on `acct`. Sends at most one request.
#[allow(clippy::too_many_arguments)]
pub(super) async fn call(
    state: &ProxyState,
    cfg: &RouterConfig,
    acct: &AccountConfig,
    cred: &OAuthCredential,
    client: &CodexClientHeaders,
    tool: UpstreamTool,
    arguments: &Value,
    deadline: Instant,
) -> Answer {
    if acct.provider != SubscriptionProvider::Codex
        || http_oauth_allowed(acct).is_err()
        || Instant::now() >= deadline
    {
        return Answer::NotSent;
    }
    let built = cfg.pollers.openai_base().ok().and_then(|base| {
        let url = format!("{base}{PATH}");
        state.http.post(Destination::Account, url).ok()
    });
    let Some(rb) = built else {
        return Answer::NotSent;
    };
    let body = json!({
        "jsonrpc": "2.0",
        "id": REQUEST_ID,
        "method": "tools/call",
        "params": {"name": tool.name(), "arguments": arguments},
    });
    let mut rb = rb
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", PROTOCOL_VERSION)
        .header("x-openai-product-sku", "codex")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", cred.access_token.expose()),
        );
    if let Some(id) = &cred.account_ref {
        rb = rb.header("chatgpt-account-id", id);
    }
    for (k, v) in codex_turn_identity_headers(client, &cfg.pollers) {
        rb = rb.header(k, v);
    }
    let sent = tokio::time::timeout_at(deadline, rb.body(body.to_string()).send()).await;
    let resp = match sent {
        Err(_) => return Answer::Unclear { status: None },
        Ok(Err(e)) if e.is_connect() || e.is_builder() => return Answer::NotSent,
        Ok(Err(_)) => return Answer::Unclear { status: None },
        Ok(Ok(r)) => r,
    };
    let status = resp.status().as_u16();
    match status {
        200..=299 => match tokio::time::timeout_at(deadline, read_message(resp)).await {
            Ok(Some(m)) => read_answer(&m, status),
            _ => Answer::Unclear {
                status: Some(status),
            },
        },
        401 | 403 | 429 => Answer::Refused {
            status,
            retry_after: retry_hint(resp.headers(), ""),
        },
        // Statuses that do not rule out that the request was taken on.
        408 | 409 | 425 => Answer::Unclear {
            status: Some(status),
        },
        404 => Answer::Unsupported { status },
        300..=499 => Answer::Rejected { status },
        _ => Answer::Unclear {
            status: Some(status),
        },
    }
}

/// The JSON-RPC answer to our request in a reply: the matching SSE event, or
/// the JSON body. `None` when there is none, or the reply broke off.
async fn read_message(resp: reqwest::Response) -> Option<Value> {
    let sse = is_event_stream(resp.headers());
    let mut body = resp.bytes_stream();
    let mut parser = SseParser::new();
    let mut whole = Vec::new();
    let mut read = 0usize;
    let ours = |data: &str| {
        serde_json::from_str::<Value>(data)
            .ok()
            .filter(is_our_answer)
    };
    while let Some(chunk) = body.next().await {
        let chunk = chunk.ok()?;
        read += chunk.len();
        if read > MAX_REPLY_BYTES {
            return None;
        }
        if !sse {
            whole.extend_from_slice(&chunk);
            continue;
        }
        if let Some(m) = parser.push(&chunk).iter().find_map(|f| ours(&f.data)) {
            return Some(m);
        }
    }
    if sse {
        parser.finish().and_then(|f| ours(&f.data))
    } else {
        ours(std::str::from_utf8(&whole).ok()?)
    }
}

fn is_event_stream(h: &HeaderMap) -> bool {
    h.get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.trim_start()
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
        })
}

/// Progress and log notifications share the stream and carry no answer.
fn is_our_answer(m: &Value) -> bool {
    if m.get("error").is_some_and(Value::is_object) {
        // A request refused before its id was read is answered with none.
        return m
            .get("id")
            .is_none_or(|id| id.is_null() || *id == REQUEST_ID);
    }
    m.get("result").is_some_and(Value::is_object) && m.get("id") == Some(&json!(REQUEST_ID))
}

fn read_answer(m: &Value, status: u16) -> Answer {
    if let Some(e) = m.get("error") {
        // Unknown method, parse error, invalid request, invalid params: the
        // tool never ran. Any other code leaves that open.
        return match e.get("code").and_then(Value::as_i64) {
            Some(-32601) => Answer::Unsupported { status },
            Some(-32700 | -32602..=-32600) => Answer::Rejected { status },
            _ => Answer::Unclear {
                status: Some(status),
            },
        };
    }
    Answer::Reply(ToolReply::read(&m["result"]))
}

/// A tool's reply, reduced to what the router uses.
pub(super) struct ToolReply {
    /// Why the tool failed (`isError`).
    pub error: Option<ErrorCode>,
    /// The render's state word, lowercase, when the reply gives one.
    pub status: Option<String>,
    /// The upstream task id.
    pub task_id: Option<String>,
    pub wav: Option<Wav>,
    pub structured: Value,
}

pub(super) struct Wav {
    /// Signed link: a credential until it expires.
    pub url: Option<String>,
    pub size: Option<u64>,
}

impl ToolReply {
    fn read(result: &Value) -> Self {
        let blocks = result
            .get("content")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let texts: Vec<&str> = blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect();
        let structured = result.get("structuredContent").cloned().unwrap_or_default();
        let failed = result["isError"] == true;
        Self {
            error: failed.then(|| error_code(&structured, &texts)),
            status: structured["status"]
                .as_str()
                .or_else(|| texts.iter().find_map(|t| labelled(t, "status:")))
                .map(|s| s.trim().to_ascii_lowercase()),
            task_id: structured["task_id"]
                .as_str()
                .filter(|id| valid_task_id(id))
                .or_else(|| {
                    // Notices come first, the task id last.
                    texts
                        .iter()
                        .rev()
                        .filter_map(|t| labelled(t, "task id:"))
                        .find(|id| valid_task_id(id))
                })
                .map(str::to_string),
            wav: blocks.iter().find_map(read_wav),
            structured,
        }
    }

    /// The render is neither finished nor failed as far as upstream says.
    pub fn is_open(&self) -> bool {
        matches!(
            self.status.as_deref(),
            Some("pending" | "running" | "queued" | "unknown" | "unconfirmed")
        )
    }

    /// Upstream says the render is over without a clip.
    pub fn says_failed(&self) -> bool {
        matches!(
            self.status.as_deref(),
            Some("failed" | "error" | "cancelled" | "canceled" | "expired")
        )
    }
}

/// The value after `label` (lowercase, with its colon) on the line of `text`
/// that starts with it.
fn labelled<'a>(text: &'a str, label: &str) -> Option<&'a str> {
    text.lines().find_map(|l| {
        let l = l.trim();
        let head = l.get(..label.len())?;
        head.eq_ignore_ascii_case(label)
            .then(|| l[label.len()..].trim())
    })
}

fn valid_task_id(id: &str) -> bool {
    ["audiogen_", "ag_"]
        .iter()
        .find_map(|p| id.strip_prefix(p))
        .is_some_and(|r| {
            (1..=128).contains(&r.len())
                && r.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
}

fn read_wav(b: &Value) -> Option<Wav> {
    if b["type"] != "resource_link" {
        return None;
    }
    let wav = b["mimeType"].as_str().is_some_and(is_wav_type)
        || b["name"]
            .as_str()
            .is_some_and(|n| n.to_ascii_lowercase().ends_with(".wav"));
    wav.then(|| Wav {
        url: b["_meta"]["openai/downloadUrl"]
            .as_str()
            .map(str::to_string),
        size: b["size"].as_u64(),
    })
}

fn is_wav_type(mime: &str) -> bool {
    let base = mime.split(';').next().unwrap_or_default().trim();
    ["audio/wav", "audio/x-wav", "audio/wave", "audio/vnd.wave"]
        .iter()
        .any(|w| base.eq_ignore_ascii_case(w))
}

/// The router's own code for a tool error. The narrower `error.code` wins.
/// The two refusals never seen live are looked for in the text of a reply
/// that has no code at all.
fn error_code(structured: &Value, texts: &[&str]) -> ErrorCode {
    let narrow = structured["error"]["code"].as_str().unwrap_or_default();
    let broad = structured["error_code"].as_str().unwrap_or_default();
    for code in [narrow, broad] {
        let c = code.to_ascii_lowercase();
        if c.contains("moderation") || c.contains("content_policy") {
            return ErrorCode::Blocked;
        }
        if c.contains("resource_exhausted") || c.contains("rate_limit") || c.contains("quota") {
            return ErrorCode::Limited;
        }
        if c.contains("voice") {
            return ErrorCode::VoiceUnavailable;
        }
        match c.as_str() {
            "invalid_argument" => return ErrorCode::InvalidArgument,
            "not_found" => return ErrorCode::NotFound,
            _ => {}
        }
    }
    if !(narrow.is_empty() && broad.is_empty()) {
        return ErrorCode::UnknownOutcome;
    }
    let said = |token: &str| texts.iter().any(|t| t.to_ascii_lowercase().contains(token));
    if said("moderation_blocked") {
        ErrorCode::Blocked
    } else if said("resource_exhausted") {
        ErrorCode::Limited
    } else {
        ErrorCode::UnknownOutcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(structured: Value, text: &str) -> ErrorCode {
        let r = ToolReply::read(&json!({
            "isError": true,
            "structuredContent": structured,
            "content": [{"type": "text", "text": text}],
        }));
        r.error.unwrap()
    }

    #[test]
    fn tool_errors_map_to_router_codes() {
        use ErrorCode::*;
        for (structured, text, want) in [
            (
                json!({"error_code": "INVALID_ARGUMENT"}),
                "",
                InvalidArgument,
            ),
            (json!({"error_code": "NOT_FOUND"}), "", NotFound),
            (
                json!({"error_code": "UNKNOWN", "error": {"code": "voice_required"}}),
                "",
                VoiceUnavailable,
            ),
            (
                json!({"error_code": "UNKNOWN", "error": {"code": "moderation_blocked"}}),
                "",
                Blocked,
            ),
            (json!({"error_code": "RESOURCE_EXHAUSTED"}), "", Limited),
            (Value::Null, "failed: moderation_blocked", Blocked),
            (Value::Null, "resource_exhausted, wait", Limited),
            (json!({"error_code": "UNKNOWN"}), "boom", UnknownOutcome),
            // With a code, words in the text decide nothing.
            (
                json!({"error_code": "UNKNOWN"}),
                "not moderation_blocked",
                UnknownOutcome,
            ),
            (Value::Null, "", UnknownOutcome),
        ] {
            assert!(
                code(structured.clone(), text) == want,
                "{structured} {text}"
            );
        }
    }

    #[test]
    fn the_task_id_is_the_last_labelled_one() {
        let id = "audiogen_0123456789abcdef0123456789abcdef";
        let read = |texts: &[&str]| {
            let blocks: Vec<Value> = texts
                .iter()
                .map(|t| json!({"type": "text", "text": t}))
                .collect();
            ToolReply::read(&json!({"content": blocks})).task_id
        };
        let line = format!("Task ID: {id}");
        assert_eq!(read(&["A notice.", &line]).as_deref(), Some(id));
        assert_eq!(read(&["Task ID: ag_x-1"]).as_deref(), Some("ag_x-1"));
        for bad in ["Task ID: other_1", "Task ID:", "Task ID: ag_a b", "none é"] {
            assert_eq!(read(&[bad]), None, "{bad}");
        }
    }

    #[test]
    fn only_a_wav_link_is_the_clip() {
        let link = |mime: &str, name: &str| {
            read_wav(&json!({"type": "resource_link", "mimeType": mime, "name": name})).is_some()
        };
        assert!(link("audio/wav", "x") && link("Audio/X-WAV; rate=48000", "x"));
        assert!(link("application/octet-stream", "clip.WAV"));
        for (mime, name) in [
            ("audio/mpeg", "clip.mp3"),
            ("audio/wavpack", "clip.wv"),
            ("application/octet-stream", "state.dat"),
        ] {
            assert!(!link(mime, name), "{mime} {name}");
        }
    }

    #[test]
    fn only_json_rpc_answers_to_our_request_count() {
        assert!(is_our_answer(&json!({"id": 1, "result": {}})));
        assert!(is_our_answer(&json!({"id": 1, "error": {}})));
        assert!(is_our_answer(&json!({"id": null, "error": {}})));
        for other in [
            json!({"method": "notifications/progress", "params": {}}),
            json!({"id": 2, "result": {}}),
            json!({"result": {}}),
            json!({"id": 1}),
        ] {
            assert!(!is_our_answer(&other), "{other}");
        }
    }
}
