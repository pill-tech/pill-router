//! Media translation (W2): PDF, audio, video and file parts survive a wire
//! change (chat ↔ responses ↔ anthropic → gemini) and reach an ACP harness
//! as blobs its advertised capabilities allow. A part a target's wire
//! cannot hold skips the target (`media_unsupported`, no lock or error row
//! naming it); a client file id goes only to an API provider that opted in
//! (`file_ids`); nested tool-result media stay passthrough-only. Remote
//! media are fetched once per request and the URL never leaks.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use chrono::Utc;
use common::*;
use futures::StreamExt;
use parking_lot::Mutex;
use pill_router_core::modality::PromptCaps;
use pill_router_core::usage::{ErrorEvent, ErrorProvenance};
use pill_router_core::{AccountConfig, ManualClock, OAuthCredential, SubscriptionProvider};
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ContentPart, ExecContext, ExecError, MediaKind, MediaSource,
    StreamEvent, SubscriptionBackend,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const MODEL: &str = "claude-media-5";
const SESSION_HEADER: &str = "x-claude-code-session-id";
const PDF_B64: &str = "JVBERi0xLjQKJcfsj6IKMSAwIG9iago8PD4+CmVuZG9iagp0cmFpbGVyCjw8Pj4KJSVFT0YK";
const WAV_B64: &str = "UklGRiQAAABXQVZFZm10IBAAAAABAAEAQB8AAEAfAAABAAgAZGF0YQAAAAA=";
const MP4_B64: &str = "AAAAGGZ0eXBpc29tAAACAGlzb21pc28y";

/// A harness backend that answers every turn with text and keeps what it got.
/// With `decline_media`, a turn holding a media part is a media skip (a
/// harness that started and advertised no capability for it).
#[derive(Default)]
struct Harnesses {
    requests: Mutex<Vec<(String, CanonicalRequest)>>,
    decline_media: AtomicBool,
}

impl Harnesses {
    fn calls(&self, account: &str) -> usize {
        self.requests
            .lock()
            .iter()
            .filter(|(a, _)| a == account)
            .count()
    }
}

#[async_trait]
impl SubscriptionBackend for Harnesses {
    async fn execute(
        &self,
        account: &AccountConfig,
        req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.requests.lock().push((account.id.clone(), req.clone()));
        if self.decline_media.load(Ordering::SeqCst) {
            let kind = req
                .messages
                .iter()
                .flat_map(|m| &m.content)
                .find_map(|p| match p {
                    ContentPart::Media { kind, .. } => Some(*kind),
                    _ => None,
                });
            if let Some(kind) = kind {
                return Err(ExecError::MediaUnsupported(kind.as_str().into()));
            }
        }
        Ok(futures::stream::iter(vec![
            Ok(StreamEvent::MessageStart {
                id: None,
                model: None,
            }),
            Ok(StreamEvent::TextDelta {
                text: "harness".into(),
            }),
            Ok(StreamEvent::Stop {
                reason: "end_turn".into(),
            }),
        ])
        .boxed())
    }
}

/// A mock upstream answering any POST with `reply` (status 200), or with a
/// retryable 500 for its first `fail_first` requests.
async fn mock(reply: Value, fail_first: usize) -> (String, Recorder) {
    let rec = Recorder::default();
    let seen = Arc::new(AtomicUsize::new(0));
    let app = Router::new().fallback(post({
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| {
            let (rec, reply, seen) = (rec.clone(), reply.clone(), seen.clone());
            async move {
                rec.record(&h, &b);
                if seen.fetch_add(1, Ordering::SeqCst) < fail_first {
                    json_resp(
                        500,
                        json!({"error": {"message": "boom", "type": "server_error"}}),
                    )
                } else {
                    json_resp(200, reply)
                }
            }
        }
    }));
    (spawn(app).await, rec)
}

/// A mock upstream answering any POST with the SSE `body` (status 200).
async fn mock_sse(body: String) -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().fallback(post({
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| {
            let (rec, body) = (rec.clone(), body.clone());
            async move {
                rec.record(&h, &b);
                sse(body)
            }
        }
    }));
    (spawn(app).await, rec)
}

fn anthropic_reply() -> Value {
    json!({
        "id": "msg_ok", "type": "message", "role": "assistant", "model": MODEL,
        "content": [{"type": "text", "text": "api"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 3, "output_tokens": 2}
    })
}

fn chat_reply() -> Value {
    json!({
        "id": "c1", "object": "chat.completion", "model": MODEL,
        "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": "chat"}}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2}
    })
}

fn responses_reply() -> Value {
    json!({
        "id": "resp_ok", "object": "response", "status": "completed",
        "output": [{"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "responses"}]}],
        "usage": {"input_tokens": 3, "output_tokens": 2}
    })
}

fn gemini_reply() -> Value {
    json!({
        "candidates": [{"content": {"role": "model", "parts": [{"text": "gemini"}]},
            "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2}
    })
}

struct Env {
    h: Harness,
    backend: Arc<Harnesses>,
}

/// An ACP-only Claude Code account `acp` in a first tier (unless
/// `no_harness`), then the API providers `apis` (`(id, dialect, base_url,
/// extra TOML)`) in a second, for [`MODEL`] with the route line
/// `route_line`; `extra` is more top-level TOML.
fn env(route_line: &str, apis: &[(&str, &str, &str, &str)], extra: &str) -> Env {
    let mut toml = format!("{extra}\n[[accounts]]\nid = \"acp\"\nprovider = \"claude_code\"\n");
    for (id, dialect, url, more) in apis {
        toml.push_str(&format!(
            "\n[[api_providers]]\nid = \"{id}\"\ndialect = \"{dialect}\"\nbase_url = \"{url}\"\n{more}\n"
        ));
    }
    let ids: Vec<String> = apis.iter().map(|(id, ..)| format!("\"{id}\"")).collect();
    toml.push_str(&format!(
        r#"
[[models]]
model = "{MODEL}"
{route_line}
[[models.tiers]]
strategy = "strict_priority"
target = {{ kind = "subscription_pool", provider = "claude_code" }}
"#
    ));
    if !ids.is_empty() {
        toml.push_str(&format!(
            "[[models.tiers]]\nstrategy = \"strict_priority\"\ntarget = {{ kind = \"api_provider_pool\", providers = [{}] }}\n",
            ids.join(", ")
        ));
    }
    let clock = ManualClock::new(Utc::now());
    let backend = Arc::new(Harnesses::default());
    let h = Harness::with(
        &toml,
        HarnessOpts {
            clock: Some(Arc::new(clock)),
            backend: Some(backend.clone()),
        },
    );
    Env { h, backend }
}

const ALL_ROUTE: &str = r#"input_modalities = ["text", "image", "pdf", "audio", "video", "file"]"#;

fn errors(h: &Harness) -> Vec<ErrorEvent> {
    let mut rows = h.db.recent_errors(100).unwrap();
    rows.reverse();
    rows
}

fn body_json(b: &Bytes) -> Value {
    serde_json::from_slice(b).unwrap_or(Value::Null)
}

/// No lock on any target and no error row naming one.
fn assert_no_side_effects(e: &Env) {
    let now = e.h.router.now();
    assert!(
        e.h.router.locks().snapshot(now).is_empty(),
        "{:?}",
        e.h.router.locks().snapshot(now)
    );
    let named: Vec<_> = errors(&e.h)
        .into_iter()
        .filter(|r| r.target.is_some())
        .collect();
    assert!(named.is_empty(), "{named:?}");
}

fn assert_unsupported(st: StatusCode, body: &Value, what: &str) {
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["error"]["code"], "unsupported_input_modality",
        "{body}"
    );
    assert_eq!(
        body["error"]["message"],
        format!("model {MODEL} cannot take {what} on this route"),
        "{body}"
    );
}

/// The 400 when only a switched-off target could take `what`: its own code,
/// the exact message, and not to retry.
fn assert_switched_off(st: StatusCode, hd: &HeaderMap, body: &Value, what: &str) {
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
    assert_eq!(body["error"]["code"], "input_modality_disabled", "{body}");
    assert_eq!(
        body["error"]["message"],
        format!(
            "model {MODEL} has no target switched on that can take {what}: one that can is \
             disabled or paused by a $0 spend cap"
        ),
        "{body}"
    );
    assert_eq!(hd["x-should-retry"], "false", "{hd:?}");
    assert!(hd.get("retry-after").is_none(), "{hd:?}");
    assert!(hd.get("retry-after-ms").is_none(), "{hd:?}");
}

/// The one local ledger row of that 400, naming no target.
fn assert_switched_off_row(r: &ErrorEvent, what: &str) {
    assert_eq!(r.kind, "input_modality_disabled", "{r:?}");
    assert_eq!(r.provenance, ErrorProvenance::Local, "{r:?}");
    assert_eq!(r.status, Some(400), "{r:?}");
    assert_eq!(r.target, None, "{r:?}");
    assert_eq!(
        r.message,
        format!(
            "no target of this route that is switched on can take {what}: one that can is \
             disabled or paused by a $0 spend cap"
        ),
        "{r:?}"
    );
}

#[tokio::test]
async fn a_chat_pdf_reaches_an_anthropic_api_as_a_document() {
    let (url, rec) = mock(anthropic_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("anth", "anthropic_messages", &url, "")], "");
    let sent = json!({"model": MODEL, "messages": [{"role": "user", "content": [
        {"type": "file", "file": {"file_data": format!("data:application/pdf;base64,{PDF_B64}"), "filename": "r.pdf"}},
        {"type": "text", "text": "summarize"}
    ]}]});
    let (st, _, b) = e.h.post("/v1/chat/completions", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(rec.count(), 1);
    let content = &rec.last_body()["messages"][0]["content"];
    assert_eq!(
        content[0],
        json!({"type": "document", "title": "r.pdf", "source": {
            "type": "base64", "media_type": "application/pdf", "data": PDF_B64}})
    );
    assert_eq!(content[1]["text"], "summarize");
    // The harness has no `acp_input_modalities`: skipped, never sent it.
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
}

#[tokio::test]
async fn responses_audio_reaches_gemini_as_inline_data() {
    let (url, rec) = mock(gemini_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("gem", "gemini_native", &url, "")], "");
    let sent = json!({"model": MODEL, "input": [{"role": "user", "content": [
        {"type": "input_audio", "input_audio": {"data": WAV_B64, "format": "wav"}},
        {"type": "input_text", "text": "transcribe"}
    ]}]});
    let (st, _, b) = e.h.post("/v1/responses", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(rec.count(), 1);
    let parts = &rec.last_body()["contents"][0]["parts"];
    assert_eq!(
        parts[0],
        json!({"inlineData": {"mimeType": "audio/wav", "data": WAV_B64}})
    );
    assert_no_side_effects(&e);
}

fn codex_sse() -> String {
    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\",\"status\":\"in_progress\",\"output\":[]}}\n\n\
event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m1\",\"role\":\"assistant\",\"content\":[]}}\n\n\
event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"m1\",\"delta\":\"codex\"}\n\n\
event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m1\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"codex\"}]}}\n\n\
event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1,\"total_tokens\":4}}}\n\n"
        .to_string()
}

#[tokio::test]
async fn an_anthropic_pdf_reaches_codex_http_oauth_as_an_input_file_when_verified() {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/backend-api/codex/responses",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    sse(codex_sse())
                }
            }
        }),
    );
    let base = spawn(app).await;
    let toml = format!(
        r#"
[pollers]
openai_base_url = "{base}"

[subscriptions.codex.input_modalities]
"*" = ["image", "pdf"]

[[accounts]]
id = "cx"
provider = "codex"
http_oauth_enabled = true

[[models]]
model = "{MODEL}"
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "codex" }}
"#
    );
    let h = Harness::new(&toml);
    h.db.upsert_account("cx", SubscriptionProvider::Codex, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-media-test-0001".into(),
        account_ref: Some("org-1".into()),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "cx", &cred.to_secret(), None)
        .unwrap();
    let sent = json!({"model": MODEL, "max_tokens": 64, "messages": [{"role": "user", "content": [
        {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": PDF_B64}},
        {"type": "text", "text": "summarize"}
    ]}]});
    let (st, _, b) = h.post("/v1/messages", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(rec.count(), 1);
    let input = rec.last_body()["input"].clone();
    let file = &input[0]["content"][0];
    assert_eq!(file["type"], "input_file", "{input}");
    assert_eq!(
        file["file_data"],
        format!("data:application/pdf;base64,{PDF_B64}")
    );
}

#[tokio::test]
async fn video_on_an_anthropic_only_route_is_a_400_never_a_drop() {
    let (url, rec) = mock(anthropic_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("anth", "anthropic_messages", &url, "")], "");
    let sent = json!({"model": MODEL, "messages": [{"role": "user", "content": [
        {"type": "video_url", "video_url": {"url": format!("data:video/mp4;base64,{MP4_B64}")}},
        {"type": "text", "text": "describe"}
    ]}]});
    let (st, _, b) = e.h.post("/v1/chat/completions", sent).await;
    assert_unsupported(st, &body_json(&b), "video input");
    assert_eq!(rec.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
}

#[tokio::test]
async fn an_unmapped_part_on_a_planned_target_is_a_skip_not_a_400() {
    // Ogg audio: chat's `input_audio` takes wav/mp3 only, so the planned
    // chat target's build is unmapped and the next target (Gemini) serves.
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (gem_url, gem) = mock(gemini_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("gem", "gemini_native", &gem_url, ""),
        ],
        "",
    );
    let sent = json!({"model": MODEL, "max_tokens": 64, "messages": [{"role": "user", "content": [
        {"type": "document", "source": {"type": "base64", "media_type": "audio/ogg", "data": "T2dnUwACAAAAAAAA"}},
        {"type": "text", "text": "transcribe"}
    ]}]});
    let (st, _, b) = e.h.post("/v1/messages", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(chat.count(), 0, "skipped before any request");
    assert_eq!(gem.count(), 1);
    assert_eq!(
        gem.last_body()["contents"][0]["parts"][0]["inlineData"]["mimeType"],
        "audio/ogg"
    );
    assert_no_side_effects(&e);
    assert!(
        errors(&e.h).iter().all(|r| r.kind != "request_build"),
        "{:?}",
        errors(&e.h)
    );
}

#[tokio::test]
async fn file_ids_reach_only_an_opted_in_provider_of_their_family() {
    let (plain_url, plain) = mock(responses_reply(), 0).await;
    let (pinned_url, pinned) = mock(chat_reply(), 0).await;
    let sent = json!({"model": MODEL, "input": [{"role": "user", "content": [
        {"type": "input_file", "file_id": "file-abc123"},
        {"type": "input_text", "text": "read it"}
    ]}]});
    // Not opted in, even on the client's own wire: a 400 naming file references.
    let e = env(
        ALL_ROUTE,
        &[("plain", "openai_responses", &plain_url, "")],
        "",
    );
    let (st, _, b) = e.h.post("/v1/responses", sent.clone()).await;
    assert_unsupported(st, &body_json(&b), "file references");
    assert_eq!(plain.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
    // An opted-in chat provider (same family) gets the id, translated.
    let e = env(
        ALL_ROUTE,
        &[
            ("plain", "openai_responses", &plain_url, ""),
            ("pinned", "openai_chat", &pinned_url, "file_ids = true"),
        ],
        "",
    );
    let (st, _, b) = e.h.post("/v1/responses", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(plain.count(), 0);
    assert_eq!(pinned.count(), 1);
    assert_eq!(
        pinned.last_body()["messages"][0]["content"][0],
        json!({"type": "file", "file": {"file_id": "file-abc123"}})
    );
    assert_no_side_effects(&e);
}

#[tokio::test]
async fn nested_media_skip_a_translation_and_reach_a_passthrough_target() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("anth", "anthropic_messages", &anth_url, ""),
        ],
        "",
    );
    let sent = json!({"model": MODEL, "max_tokens": 64, "messages": [
        {"role": "user", "content": "fetch the report"},
        {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "get", "input": {}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": PDF_B64}}
        ]}]}
    ]});
    let (st, _, b) = e.h.post("/v1/messages", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(
        chat.count(),
        0,
        "a translation would keep the tool result's text only"
    );
    assert_eq!(anth.count(), 1);
    assert_eq!(anth.last_body()["messages"], sent["messages"], "verbatim");
    assert_no_side_effects(&e);
}

/// Review 1 P1-1: the chat and Responses parsers keep only the text of a
/// `system` / `developer` message, so media there are nested: a
/// translation target is skipped (no silent drop), and with no
/// passthrough target the client gets the 400.
#[tokio::test]
async fn system_and_developer_media_never_reach_a_translation() {
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("anth", "anthropic_messages", &anth_url, ""),
            ("resp", "openai_responses", &resp_url, ""),
        ],
        "",
    );
    let du = format!("data:application/pdf;base64,{PDF_B64}");
    for role in ["system", "developer"] {
        let sent = json!({"model": MODEL, "input": [
            {"role": role, "content": [{"type": "input_file", "file_data": du, "filename": "policy.pdf"}]},
            {"role": "user", "content": "summarize"}
        ]});
        let (st, _, b) = e.h.post("/v1/responses", sent.clone()).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert_eq!(resp.last_body()["input"], sent["input"], "verbatim");
    }
    assert_eq!(anth.count(), 0, "a translation would keep the text only");
    assert_eq!(resp.count(), 2);
    // Chat: no chat target, so nothing may take the system PDF.
    for role in ["system", "developer"] {
        let sent = json!({"model": MODEL, "messages": [
            {"role": role, "content": [{"type": "file", "file": {"file_data": du, "filename": "policy.pdf"}}]},
            {"role": "user", "content": "summarize"}
        ]});
        let (st, _, b) = e.h.post("/v1/chat/completions", sent).await;
        assert_unsupported(st, &body_json(&b), "pdf input");
    }
    assert_eq!(anth.count() + resp.count(), 2);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
}

const ACP_PDF_AUDIO: &str = r#"
[subscriptions.claude_code.acp_input_modalities]
"*" = ["image", "pdf", "audio"]
"#;

#[tokio::test]
async fn a_harness_gets_media_its_caps_allow_and_is_skipped_otherwise() {
    let (url, rec) = mock(anthropic_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[("anth", "anthropic_messages", &url, "")],
        ACP_PDF_AUDIO,
    );
    e.h.router.prompt_caps().set(
        "acp",
        PromptCaps {
            image: true,
            audio: true,
            embedded_context: false,
        },
    );
    // Audio: the harness advertised `audio`, so it serves.
    let audio = json!({"model": MODEL, "messages": [{"role": "user", "content": [
        {"type": "input_audio", "input_audio": {"data": WAV_B64, "format": "wav"}},
        {"type": "text", "text": "transcribe"}
    ]}]});
    let (st, _, b) = e.h.post("/v1/chat/completions", audio).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(e.backend.calls("acp"), 1);
    let got = e.backend.requests.lock()[0].1.clone();
    assert!(
        got.messages[0].content.iter().any(|p| matches!(
            p,
            ContentPart::Media { kind: MediaKind::Audio, source: MediaSource::Base64 { data, .. }, .. }
                if data == WAV_B64
        )),
        "{got:?}"
    );
    assert_eq!(rec.count(), 0);
    // A PDF needs `embeddedContext`, which it did not advertise: a media
    // skip (no lock, no row) and the API provider serves.
    let pdf = json!({"model": MODEL, "max_tokens": 64, "messages": [{"role": "user", "content": [
        {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": PDF_B64}},
        {"type": "text", "text": "summarize"}
    ]}]});
    let (st, _, b) = e.h.post("/v1/messages", pdf).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(e.backend.calls("acp"), 1, "never sent the PDF");
    assert_eq!(rec.count(), 1);
    assert_no_side_effects(&e);
}

/// A harness whose caps are unknown (not started yet) is not skipped for
/// media: the backend starts it and builds the prompt from what it
/// advertises, and its media skip (no lock) passes the request on.
#[tokio::test]
async fn a_harness_with_unknown_caps_gets_the_media_for_its_backend_to_decide() {
    let pdf = json!({"model": MODEL, "max_tokens": 64, "messages": [{"role": "user", "content": [
        {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": PDF_B64}}
    ]}]});
    for decline in [false, true] {
        let (url, rec) = mock(anthropic_reply(), 0).await;
        let e = env(
            ALL_ROUTE,
            &[("anth", "anthropic_messages", &url, "")],
            ACP_PDF_AUDIO,
        );
        e.backend.decline_media.store(decline, Ordering::SeqCst);
        let (st, _, b) = e.h.post("/v1/messages", pdf.clone()).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert_eq!(e.backend.calls("acp"), 1, "decline={decline}");
        let got = e.backend.requests.lock()[0].1.clone();
        assert!(
            got.messages[0].content.iter().any(|p| matches!(
                p,
                ContentPart::Media { kind: MediaKind::Pdf, source: MediaSource::Base64 { data, .. }, .. }
                    if data == PDF_B64
            )),
            "{got:?}"
        );
        // Served by the harness, else (its media skip) by the API provider.
        assert_eq!(rec.count(), usize::from(decline), "decline={decline}");
        assert_no_side_effects(&e);
    }
}

fn switch_reason(h: &HeaderMap) -> &str {
    h.get("x-pill-router-route-switch-reason")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

#[tokio::test]
async fn a_warm_sticky_target_passed_over_for_a_file_id_pin_is_a_media_failover() {
    let (plain_url, plain) = mock(anthropic_reply(), 0).await;
    let (pinned_url, pinned) = mock(anthropic_reply(), 0).await;
    // No harness tier here: two Anthropic providers, the first not opted in.
    let e = env(
        ALL_ROUTE,
        &[
            ("plain", "anthropic_messages", &plain_url, ""),
            (
                "pinned",
                "anthropic_messages",
                &pinned_url,
                "file_ids = true",
            ),
        ],
        "",
    );
    let session = [(SESSION_HEADER, "sess-pin-1")];
    // Bind the session to the harness with a text turn.
    let text =
        json!({"model": MODEL, "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]});
    let (st, _, _) = e.h.post_with("/v1/messages", text, &session).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e.backend.calls("acp"), 1);
    let doc = json!({"model": MODEL, "max_tokens": 16, "messages": [{"role": "user", "content": [
        {"type": "document", "source": {"type": "file", "file_id": "file_011"}},
        {"type": "text", "text": "read"}
    ]}]});
    let (st, hd, b) = e.h.post_with("/v1/messages", doc.clone(), &session).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(switch_reason(&hd), "failover_media_unsupported");
    assert_eq!(plain.count(), 0);
    assert_eq!(pinned.count(), 1);
    assert_eq!(pinned.last_body()["messages"], doc["messages"], "verbatim");
    assert_eq!(e.backend.calls("acp"), 1);
    assert_no_side_effects(&e);
}

/// A file server counting GETs: `/doc.pdf` (a PDF), `/big.pdf` (4000
/// bytes of PDF), `/page.pdf` (HTML), `/big.png` (4000 bytes of PNG),
/// anything else 404.
async fn file_server() -> (String, Arc<AtomicUsize>) {
    let gets = Arc::new(AtomicUsize::new(0));
    let count = |gets: &Arc<AtomicUsize>| {
        let g = gets.clone();
        move || {
            g.fetch_add(1, Ordering::SeqCst);
        }
    };
    let pdf = {
        let c = count(&gets);
        move || {
            c();
            async {
                (
                    [("content-type", "application/pdf")],
                    b"%PDF-1.4 fetched".to_vec(),
                )
            }
        }
    };
    let big = {
        let c = count(&gets);
        move || {
            c();
            let mut body = b"%PDF-1.4".to_vec();
            body.resize(4000, b'x');
            async move { ([("content-type", "application/pdf")], body) }
        }
    };
    let html = {
        let c = count(&gets);
        move || {
            c();
            async {
                (
                    [("content-type", "application/pdf")],
                    b"<html>login</html>".to_vec(),
                )
            }
        }
    };
    let big_png = {
        let c = count(&gets);
        move || {
            c();
            let mut body = b"\x89PNG\r\n\x1a\n".to_vec();
            body.resize(4000, 0);
            async move { ([("content-type", "image/png")], body) }
        }
    };
    let app = Router::new()
        .route("/doc.pdf", get(pdf))
        .route("/big.pdf", get(big))
        .route("/page.pdf", get(html))
        .route("/big.png", get(big_png));
    (spawn(app).await, gets)
}

fn responses_pdf_url(url: &str) -> Value {
    json!({"model": MODEL, "input": [{"role": "user", "content": [
        {"type": "input_file", "file_url": url},
        {"type": "input_text", "text": "summarize"}
    ]}]})
}

#[tokio::test]
async fn remote_media_are_fetched_once_across_failover_attempts() {
    use base64::Engine;
    let (files, gets) = file_server().await;
    // Two chat providers (chat takes PDFs inline only): the first fails.
    let (bad_url, bad) = mock(chat_reply(), 1).await;
    let (good_url, good) = mock(chat_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("bad", "openai_chat", &bad_url, ""),
            ("good", "openai_chat", &good_url, ""),
        ],
        "",
    );
    let (st, _, b) =
        e.h.post(
            "/v1/responses",
            responses_pdf_url(&format!("{files}/doc.pdf")),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert!(bad.count() >= 1);
    assert_eq!(
        bad.count() + good.count(),
        2,
        "one failed attempt, one served"
    );
    assert_eq!(
        gets.load(Ordering::SeqCst),
        1,
        "fetched once for both attempts"
    );
    let want = format!(
        "data:application/pdf;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4 fetched")
    );
    for rec in [&bad, &good].into_iter().filter(|r| r.count() > 0) {
        assert_eq!(
            rec.last_body()["messages"][0]["content"][0]["file"]["file_data"],
            want
        );
    }
}

/// Remote media for a harness with unknown caps are fetched before the
/// backend runs (it takes media inline only) and reach it as `Base64`; on
/// its media skip the API provider gets the same fetched bytes in its own
/// wire's form (a chat data URL), with no second fetch.
#[tokio::test]
async fn remote_media_for_a_harness_with_unknown_caps_are_fetched_once() {
    use base64::Engine;
    let fetched = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4 fetched");
    for decline in [false, true] {
        let (files, gets) = file_server().await;
        let (url, rec) = mock(chat_reply(), 0).await;
        let e = env(
            ALL_ROUTE,
            &[("chat", "openai_chat", &url, "")],
            ACP_PDF_AUDIO,
        );
        e.backend.decline_media.store(decline, Ordering::SeqCst);
        let (st, _, b) =
            e.h.post(
                "/v1/responses",
                responses_pdf_url(&format!("{files}/doc.pdf")),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert_eq!(gets.load(Ordering::SeqCst), 1, "decline={decline}");
        assert_eq!(e.backend.calls("acp"), 1, "decline={decline}");
        let got = e.backend.requests.lock()[0].1.clone();
        assert!(
            got.messages[0].content.iter().any(|p| matches!(
                p,
                ContentPart::Media { kind: MediaKind::Pdf, source: MediaSource::Base64 { data, .. }, .. }
                    if *data == fetched
            )),
            "{got:?}"
        );
        assert_eq!(rec.count(), usize::from(decline), "decline={decline}");
        if decline {
            assert_eq!(
                rec.last_body()["messages"][0]["content"][0]["file"]["file_data"],
                format!("data:application/pdf;base64,{fetched}")
            );
        }
        assert_no_side_effects(&e);
    }
}

#[tokio::test]
async fn a_presigned_media_url_never_leaks_and_a_mismatch_is_refused() {
    let (cap, _guard) = LogCapture::start();
    tracing::info!("log capture probe");
    log::info!("log crate probe");
    let (files, _) = file_server().await;
    let (url, rec) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &url, "")], "");
    let secret = "X-Amz-Signature=0123456789abcdef";
    for path in ["missing.pdf", "page.pdf"] {
        let link = format!("{files}/private/{path}?X-Amz-Credential=AKIDEXAMPLE&{secret}");
        let (st, _, b) = e.h.post("/v1/responses", responses_pdf_url(&link)).await;
        let text = String::from_utf8_lossy(&b).to_string();
        assert_eq!(st, StatusCode::BAD_REQUEST, "{text}");
        assert!(text.contains("media prefetch failed"), "{text}");
        for leak in [secret, "AKIDEXAMPLE", "private", path] {
            assert!(!text.contains(leak), "{leak} in {text}");
            for row in errors(&e.h) {
                assert!(!row.message.contains(leak), "{leak} in {row:?}");
            }
        }
    }
    // HTML under a PDF header is never a PDF.
    let (_, _, b) =
        e.h.post(
            "/v1/responses",
            responses_pdf_url(&format!("{files}/page.pdf")),
        )
        .await;
    assert!(String::from_utf8_lossy(&b).contains("is not pdf"));
    assert_eq!(rec.count(), 0);
    // No log line (any level) carries the URL's secret, credential or path.
    let logs = cap.text();
    assert!(logs.contains("log capture probe"), "the capture works");
    assert!(
        logs.contains("log crate probe"),
        "the capture sees `log` records"
    );
    for leak in [
        "X-Amz-Signature",
        "0123456789abcdef",
        "AKIDEXAMPLE",
        "/private/",
        "missing.pdf",
        "page.pdf",
    ] {
        assert!(!logs.contains(leak), "{leak} logged:\n{logs}");
    }
}

/// An images-only prefetch (Gemini takes images inline only) is held to
/// the inline cap too.
#[tokio::test]
async fn fetched_images_over_the_inline_cap_are_a_413() {
    let (files, gets) = file_server().await;
    let (url, rec) = mock(gemini_reply(), 0).await;
    // The harness is not verified for images here (route list: text);
    // Gemini is, by its own table.
    let e = env(
        r#"input_modalities = ["text", "pdf"]"#,
        &[(
            "gem",
            "gemini_native",
            &url,
            r#"input_modalities = { "*" = ["text", "image"] }"#,
        )],
        "[server]\nmax_body_bytes = 4096\n",
    );
    let sent = json!({"model": MODEL, "input": [{"role": "user", "content": [
        {"type": "input_image", "image_url": format!("{files}/big.png")},
        {"type": "input_text", "text": "describe"}
    ]}]});
    let (st, _, b) = e.h.post("/v1/responses", sent).await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(body["error"]["code"], "input_too_large", "{body}");
    assert_eq!(gets.load(Ordering::SeqCst), 1);
    assert_eq!(rec.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
}

#[tokio::test]
async fn fetched_media_over_the_inline_cap_are_a_413() {
    let (files, _) = file_server().await;
    let (url, rec) = mock(chat_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[("chat", "openai_chat", &url, "")],
        "[server]\nmax_body_bytes = 4096\n",
    );
    let (st, _, b) =
        e.h.post(
            "/v1/responses",
            responses_pdf_url(&format!("{files}/big.pdf")),
        )
        .await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(body["error"]["code"], "input_too_large", "{body}");
    assert_eq!(rec.count(), 0);
}

/// A Responses request with a stored prompt (`prompt`, here with an
/// `input_file` variable) on a route with no Responses target: the chat
/// provider and the harness are skipped, and the client gets the 400. The
/// template is never dropped.
#[tokio::test]
async fn a_stored_prompt_on_a_chat_only_route_is_a_400_never_a_drop() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    for vars in [
        json!({"who": "reader"}),
        json!({"doc": {"type": "input_file", "filename": "a.pdf",
            "file_data": format!("data:application/pdf;base64,{PDF_B64}")}}),
    ] {
        let sent = json!({"model": MODEL, "input": "summarize",
            "prompt": {"id": "pmpt_abc", "variables": vars}});
        let (st, _, b) = e.h.post("/v1/responses", sent).await;
        assert_unsupported(st, &body_json(&b), "a stored prompt");
    }
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
    // One local row per 400, naming no target and the stored prompt.
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 2, "{rows:?}");
    for r in &rows {
        assert_eq!(r.kind, "unsupported_input_modality", "{r:?}");
        assert_eq!(r.status, Some(400), "{r:?}");
        assert_eq!(r.target, None, "{r:?}");
        assert_eq!(
            r.message, "no target of this route can take a stored prompt",
            "{r:?}"
        );
    }
}

/// A stored prompt with no media whose only keeper, a Responses API provider,
/// is switched off (disabled, or paused by a $0 cap) is the
/// `input_modality_disabled` 400 naming the stored prompt; locked for now, a
/// 503 naming it. Never "media": the client sent none.
#[tokio::test]
async fn a_stored_prompt_whose_keeper_is_out_of_service_names_the_template() {
    let sent = json!({"model": MODEL, "input": "summarize",
        "prompt": {"id": "pmpt_abc", "variables": {"who": "reader"}}});
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    for more in ["enabled = false", "daily_cap_usd = 0.0"] {
        let e = env(
            ALL_ROUTE,
            &[
                ("chat", "openai_chat", &chat_url, ""),
                ("resp", "openai_responses", &resp_url, more),
            ],
            "",
        );
        let (st, hd, b) = e.h.post("/v1/responses", sent.clone()).await;
        assert_switched_off(st, &hd, &body_json(&b), "a stored prompt");
        assert_eq!(e.backend.calls("acp"), 0, "{more}");
        assert_no_side_effects(&e);
        let rows = errors(&e.h);
        assert_eq!(rows.len(), 1, "{more}: {rows:?}");
        assert_switched_off_row(&rows[0], "a stored prompt");
    }
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("resp", "openai_responses", &resp_url, ""),
        ],
        "",
    );
    let now = e.h.router.now();
    e.h.router.locks().observe_rejection(
        "api:resp",
        pill_router_core::routing::LockKind::Transient,
        now,
        now + chrono::Duration::seconds(30),
        "test lock",
    );
    let (st, _, b) = e.h.post("/v1/responses", sent).await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let msg = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        msg.starts_with(&format!(
            "no capacity for `{MODEL}` with this request's stored prompt:"
        )),
        "{body}"
    );
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, "no_capacity");
    assert_eq!(
        rows[0].message,
        "every target that can take this request's stored prompt is temporarily unavailable"
    );
    assert_eq!(e.backend.calls("acp"), 0);
    assert_eq!(chat.count(), 0);
    assert_eq!(resp.count(), 0);
}

/// `"prompt": null` is no stored prompt: the request is translated as
/// usual (the null dropped), never refused.
#[tokio::test]
async fn a_null_prompt_is_no_template() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    // A PDF the harness is not verified for, so the chat provider serves.
    let sent = json!({"model": MODEL, "prompt": null, "input": [{"role": "user", "content": [
        {"type": "input_file", "filename": "a.pdf",
            "file_data": format!("data:application/pdf;base64,{PDF_B64}")},
        {"type": "input_text", "text": "summarize"}
    ]}]});
    let (st, _, b) = e.h.post("/v1/responses", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(chat.count(), 1);
    assert!(chat.last_body().get("prompt").is_none());
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
    assert!(errors(&e.h).is_empty(), "{:?}", errors(&e.h));
}

/// A file id in a stored prompt's variable is pinned like any other
/// (ruling W2-R4): a Responses provider that did not opt in is skipped
/// (the 400 names the file references); one that did gets it whole.
#[tokio::test]
async fn a_file_id_in_a_prompt_variable_reaches_an_opted_in_provider_only() {
    let sent = json!({"model": MODEL, "input": "summarize", "prompt": {"id": "pmpt_abc",
        "variables": {"doc": {"type": "input_file", "file_id": "file-abc"}}}});
    for opted_in in [false, true] {
        let (resp_url, resp) = mock(responses_reply(), 0).await;
        let more = if opted_in { "file_ids = true" } else { "" };
        let e = env(
            ALL_ROUTE,
            &[("resp", "openai_responses", &resp_url, more)],
            "",
        );
        let (st, _, b) = e.h.post("/v1/responses", sent.clone()).await;
        if opted_in {
            assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
            assert_eq!(resp.count(), 1);
            assert_eq!(resp.last_body()["prompt"], sent["prompt"]);
        } else {
            assert_unsupported(st, &body_json(&b), "file references");
            assert_eq!(resp.count(), 0);
        }
        assert_eq!(e.backend.calls("acp"), 0, "{opted_in}");
        assert_no_side_effects(&e);
    }
}

/// With a Responses target behind the chat one, the chat target is skipped
/// and the Responses target gets the template whole, through same-dialect
/// passthrough and through a Responses-to-Responses rebuild alike.
#[tokio::test]
async fn a_stored_prompt_skips_other_wires_and_reaches_a_responses_target() {
    let sent = json!({"model": MODEL, "input": "summarize",
        "prompt": {"id": "pmpt_abc", "version": "3", "variables": {"who": "reader"}}});
    for more in [
        "",
        "[api_providers.transforms]\ninline_remote_images = true",
    ] {
        let (chat_url, chat) = mock(chat_reply(), 0).await;
        let (resp_url, resp) = mock(responses_reply(), 0).await;
        let e = env(
            ALL_ROUTE,
            &[
                ("chat", "openai_chat", &chat_url, ""),
                ("resp", "openai_responses", &resp_url, more),
            ],
            "",
        );
        let (st, _, b) = e.h.post("/v1/responses", sent.clone()).await;
        assert_eq!(
            st,
            StatusCode::OK,
            "{more}: {}",
            String::from_utf8_lossy(&b)
        );
        assert_eq!(chat.count(), 0, "{more}");
        assert_eq!(e.backend.calls("acp"), 0, "{more}");
        assert_eq!(resp.count(), 1, "{more}");
        assert_eq!(resp.last_body()["prompt"], sent["prompt"], "{more}");
        assert_no_side_effects(&e);
        // A remote image in a variable has no canonical form (prefetch
        // never sees it): passthrough only, never a rebuild that would
        // send it un-inlined.
        let image = json!({"model": MODEL, "input": "describe", "prompt": {"id": "pmpt_abc",
            "variables": {"pic": {"type": "input_image",
                "image_url": "https://example.com/a.png"}}}});
        let (st, _, b) = e.h.post("/v1/responses", image.clone()).await;
        let body = String::from_utf8_lossy(&b);
        if more.is_empty() {
            assert_eq!(st, StatusCode::OK, "{body}");
            assert_eq!(resp.count(), 2);
            assert_eq!(resp.last_body()["prompt"], image["prompt"]);
        } else {
            assert_eq!(st, StatusCode::BAD_REQUEST, "{more}: {body}");
            assert_eq!(resp.count(), 1, "{more}");
        }
        assert_eq!(chat.count(), 0, "{more}");
        assert_eq!(e.backend.calls("acp"), 0, "{more}");
        assert_no_side_effects(&e);
    }
}

/// The Responses conversation-state fields, each as a client may send it.
fn state_refs() -> [(&'static str, Value); 3] {
    [
        ("previous_response_id", json!("resp_prev")),
        ("conversation", json!("conv_abc")),
        ("conversation", json!({"id": "conv_abc"})),
    ]
}

/// A Responses request input: text, plus a PDF when `pdf`.
fn responses_input(pdf: bool) -> Value {
    let mut content = vec![json!({"type": "input_text", "text": "and then?"})];
    if pdf {
        content.insert(
            0,
            json!({"type": "input_file", "filename": "a.pdf",
                "file_data": format!("data:application/pdf;base64,{PDF_B64}")}),
        );
    }
    json!([{"role": "user", "content": content}])
}

/// Responses conversation state (`previous_response_id`, `conversation`)
/// on a route with no Responses target, text only or with a PDF: the chat
/// provider and the harness are skipped and the client gets the 400 naming
/// the state. The upstream never answers without the earlier turns.
#[tokio::test]
async fn conversation_state_on_a_chat_only_route_is_a_400_never_a_drop() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    let mut sent_count = 0;
    for (field, value) in state_refs() {
        for pdf in [false, true] {
            let mut sent = json!({"model": MODEL, "input": responses_input(pdf)});
            sent[field] = value.clone();
            let (st, _, b) = e.h.post("/v1/responses", sent).await;
            assert_unsupported(st, &body_json(&b), "conversation state");
            sent_count += 1;
        }
    }
    // With a stored prompt as well, the 400 names both.
    let sent = json!({"model": MODEL, "input": "summarize",
        "previous_response_id": "resp_prev", "prompt": {"id": "pmpt_abc"}});
    let (st, _, b) = e.h.post("/v1/responses", sent).await;
    assert_unsupported(st, &body_json(&b), "a stored prompt and conversation state");
    sent_count += 1;
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
    // One local row per 400, naming no target and the state.
    let rows = errors(&e.h);
    assert_eq!(rows.len(), sent_count, "{rows:?}");
    for (i, r) in rows.iter().enumerate() {
        assert_eq!(r.kind, "unsupported_input_modality", "{r:?}");
        assert_eq!(r.status, Some(400), "{r:?}");
        assert_eq!(r.target, None, "{r:?}");
        let what = if i + 1 == sent_count {
            "a stored prompt and conversation state"
        } else {
            "conversation state"
        };
        assert_eq!(
            r.message,
            format!("no target of this route can take {what}"),
            "{r:?}"
        );
    }
}

/// The streaming twin: `stream: true` changes nothing before commit. The
/// client gets the same JSON 400 naming the state, and no upstream call.
#[tokio::test]
async fn streamed_conversation_state_on_a_chat_only_route_is_a_400_never_a_drop() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    for (field, value) in state_refs() {
        for pdf in [false, true] {
            let mut sent = json!({"model": MODEL, "stream": true, "input": responses_input(pdf)});
            sent[field] = value.clone();
            let (st, _, b) = e.h.post("/v1/responses", sent).await;
            assert_unsupported(st, &body_json(&b), "conversation state");
        }
    }
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
    assert_eq!(errors(&e.h).len(), 6);
}

/// Conversation state whose only keeper is switched off (disabled, or
/// paused by a $0 cap) is the `input_modality_disabled` 400 naming the
/// state; locked for now, a 503 naming it. Never "media": the client sent none.
#[tokio::test]
async fn conversation_state_whose_keeper_is_out_of_service_names_the_state() {
    let sent = json!({"model": MODEL, "input": responses_input(false),
        "previous_response_id": "resp_prev"});
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    for more in ["enabled = false", "daily_cap_usd = 0.0"] {
        let e = env(
            ALL_ROUTE,
            &[
                ("chat", "openai_chat", &chat_url, ""),
                ("resp", "openai_responses", &resp_url, more),
            ],
            "",
        );
        let (st, hd, b) = e.h.post("/v1/responses", sent.clone()).await;
        assert_switched_off(st, &hd, &body_json(&b), "conversation state");
        assert_eq!(e.backend.calls("acp"), 0, "{more}");
        assert_no_side_effects(&e);
        let rows = errors(&e.h);
        assert_eq!(rows.len(), 1, "{more}: {rows:?}");
        assert_switched_off_row(&rows[0], "conversation state");
    }
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("resp", "openai_responses", &resp_url, ""),
        ],
        "",
    );
    let now = e.h.router.now();
    e.h.router.locks().observe_rejection(
        "api:resp",
        pill_router_core::routing::LockKind::Transient,
        now,
        now + chrono::Duration::seconds(30),
        "test lock",
    );
    let (st, _, b) = e.h.post("/v1/responses", sent).await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let msg = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        msg.starts_with(&format!(
            "no capacity for `{MODEL}` with this request's conversation state:"
        )),
        "{body}"
    );
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, "no_capacity");
    assert_eq!(
        rows[0].message,
        "every target that can take this request's conversation state is temporarily unavailable"
    );
    assert_eq!(e.backend.calls("acp"), 0);
    assert_eq!(chat.count(), 0);
    assert_eq!(resp.count(), 0);
}

/// A PDF with a Responses-only field (conversation state, or a stored prompt)
/// whose only keeper is switched off: the chat provider takes the PDF but
/// would drop the field, so the `input_modality_disabled` 400 names the field,
/// never `pdf input` (which a client would "fix" by dropping the PDF, only to
/// be refused again).
#[tokio::test]
async fn media_with_a_pinned_field_whose_keeper_is_out_names_the_field() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let mut state = json!({"model": MODEL, "input": responses_input(true)});
    state["previous_response_id"] = json!("resp_prev");
    let prompt = json!({"model": MODEL, "input": responses_input(true),
        "prompt": {"id": "pmpt_abc", "variables": {"who": "reader"}}});
    for more in ["enabled = false", "daily_cap_usd = 0.0"] {
        let e = env(
            ALL_ROUTE,
            &[
                ("chat", "openai_chat", &chat_url, ""),
                ("resp", "openai_responses", &resp_url, more),
            ],
            "",
        );
        for (sent, what) in [
            (state.clone(), "conversation state"),
            (prompt.clone(), "a stored prompt"),
        ] {
            let (st, hd, b) = e.h.post("/v1/responses", sent).await;
            assert_switched_off(st, &hd, &body_json(&b), what);
        }
        assert_eq!(e.backend.calls("acp"), 0, "{more}");
        assert_no_side_effects(&e);
        let rows = errors(&e.h);
        assert_eq!(rows.len(), 2, "{more}: {rows:?}");
        for (r, what) in rows.iter().zip(["conversation state", "a stored prompt"]) {
            assert_switched_off_row(r, what);
        }
    }
    assert_eq!(chat.count(), 0);
    assert_eq!(resp.count(), 0);
}

/// A null `previous_response_id` or `conversation` refers to nothing: the
/// request is translated as usual (the null dropped), never refused.
#[tokio::test]
async fn null_conversation_state_is_none() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    for field in ["previous_response_id", "conversation"] {
        let mut sent = json!({"model": MODEL, "input": responses_input(true)});
        sent[field] = Value::Null;
        let (st, _, b) = e.h.post("/v1/responses", sent).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert!(chat.last_body().get(field).is_none(), "{field}");
    }
    assert_eq!(chat.count(), 2);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
    assert!(errors(&e.h).is_empty(), "{:?}", errors(&e.h));
}

/// With a Responses target behind the chat one, the harness and the chat
/// target are skipped and the Responses target gets the state field as
/// sent (and the PDF), through same-dialect passthrough and through a
/// Responses-to-Responses rebuild alike.
#[tokio::test]
async fn conversation_state_skips_other_wires_and_reaches_a_responses_target() {
    for more in [
        "",
        "[api_providers.transforms]\ninline_remote_images = true",
    ] {
        let (chat_url, chat) = mock(chat_reply(), 0).await;
        let (resp_url, resp) = mock(responses_reply(), 0).await;
        let e = env(
            ALL_ROUTE,
            &[
                ("chat", "openai_chat", &chat_url, ""),
                ("resp", "openai_responses", &resp_url, more),
            ],
            "",
        );
        let mut served = 0;
        for (field, value) in state_refs() {
            for pdf in [false, true] {
                let mut sent = json!({"model": MODEL, "input": responses_input(pdf)});
                sent[field] = value.clone();
                let (st, _, b) = e.h.post("/v1/responses", sent.clone()).await;
                let at = format!("{more} {field} pdf={pdf}");
                assert_eq!(st, StatusCode::OK, "{at}: {}", String::from_utf8_lossy(&b));
                served += 1;
                assert_eq!(resp.count(), served, "{at}");
                let up = resp.last_body();
                assert_eq!(up[field], sent[field], "{at}");
                assert_eq!(up.to_string().contains(PDF_B64), pdf, "{at}");
            }
        }
        assert_eq!(chat.count(), 0, "{more}");
        assert_eq!(e.backend.calls("acp"), 0, "{more}");
        assert_no_side_effects(&e);
        assert!(errors(&e.h).is_empty(), "{more}: {:?}", errors(&e.h));
    }
}

/// The streaming twin of
/// `conversation_state_skips_other_wires_and_reaches_a_responses_target`:
/// the Responses target gets the state field as sent and the client gets
/// its stream, through passthrough and a rebuild alike.
#[tokio::test]
async fn streamed_conversation_state_skips_other_wires_and_reaches_a_responses_target() {
    for more in [
        "",
        "[api_providers.transforms]\ninline_remote_images = true",
    ] {
        let (chat_url, chat) = mock(chat_reply(), 0).await;
        let (resp_url, resp) = mock_sse(codex_sse()).await;
        let e = env(
            ALL_ROUTE,
            &[
                ("chat", "openai_chat", &chat_url, ""),
                ("resp", "openai_responses", &resp_url, more),
            ],
            "",
        );
        let mut served = 0;
        for (field, value) in state_refs() {
            for pdf in [false, true] {
                let mut sent =
                    json!({"model": MODEL, "stream": true, "input": responses_input(pdf)});
                sent[field] = value.clone();
                let (st, _, b) = e.h.post("/v1/responses", sent.clone()).await;
                let at = format!("{more} {field} pdf={pdf}");
                assert_eq!(st, StatusCode::OK, "{at}: {}", String::from_utf8_lossy(&b));
                let fs = frames(&b);
                assert!(
                    fs.iter().any(|(_, v)| v["type"] == "response.completed"),
                    "{at}: {fs:?}"
                );
                served += 1;
                assert_eq!(resp.count(), served, "{at}");
                let up = resp.last_body();
                assert_eq!(up[field], sent[field], "{at}");
                assert_eq!(up["stream"], json!(true), "{at}");
                assert_eq!(up.to_string().contains(PDF_B64), pdf, "{at}");
            }
        }
        assert_eq!(chat.count(), 0, "{more}");
        assert_eq!(e.backend.calls("acp"), 0, "{more}");
        assert_no_side_effects(&e);
    }
}

/// Responses → Responses failover: the first Responses target fails once,
/// the second serves, and both got the state field as sent. The chat
/// provider and the harness, which would drop it, are never called.
#[tokio::test]
async fn conversation_state_fails_over_from_one_responses_target_to_another() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (bad_url, bad) = mock(responses_reply(), 1).await;
    let (good_url, good) = mock(responses_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("bad", "openai_responses", &bad_url, ""),
            ("good", "openai_responses", &good_url, ""),
        ],
        "",
    );
    let sent = json!({"model": MODEL, "input": responses_input(true),
        "previous_response_id": "resp_prev"});
    let (st, _, b) = e.h.post("/v1/responses", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(bad.count(), 1);
    assert_eq!(good.count(), 1);
    for rec in [&bad, &good] {
        assert_eq!(rec.last_body()["previous_response_id"], "resp_prev");
        assert!(rec.last_body().to_string().contains(PDF_B64));
    }
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
}

/// A Responses-to-Responses rebuild (`inline_remote_images`) sends the
/// client's `store` as passthrough would: `true` stays `true` (the next
/// turn's `previous_response_id` finds this response), `false` stays
/// `false`, and none stays none (the upstream's default). The state field
/// is intact.
#[tokio::test]
async fn a_responses_rebuild_keeps_the_clients_store() {
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[(
            "resp",
            "openai_responses",
            &resp_url,
            "[api_providers.transforms]\ninline_remote_images = true",
        )],
        "",
    );
    for store in [Some(true), Some(false), None] {
        let mut sent = json!({"model": MODEL, "input": responses_input(true),
            "previous_response_id": "resp_prev"});
        if let Some(s) = store {
            sent["store"] = json!(s);
        }
        let (st, _, b) = e.h.post("/v1/responses", sent).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        let up = resp.last_body();
        assert_eq!(up.get("store").and_then(Value::as_bool), store, "{up}");
        assert_eq!(up["previous_response_id"], "resp_prev", "{up}");
        assert!(up.to_string().contains(PDF_B64), "{up}");
    }
    assert_eq!(resp.count(), 3);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
}

/// Input items that point at stored state, each as a client may send it:
/// an `item_reference`, the type-less `{id}` item, an
/// `image_generation_call` by `id` (no `result`).
fn state_items() -> [Value; 3] {
    [
        json!({"type": "item_reference", "id": "msg_prev"}),
        json!({"id": "msg_prev"}),
        json!({"type": "image_generation_call", "id": "ig_prev"}),
    ]
}

/// `input`: a stored-state item, then a user turn (with a PDF when `pdf`).
fn input_with_item(item: &Value, pdf: bool) -> Value {
    let mut input = responses_input(pdf);
    input.as_array_mut().unwrap().insert(0, item.clone());
    input
}

/// A stored-state input item ([`state_items`]) has no canonical form:
/// only a Responses provider in byte passthrough keeps it. One whose
/// rewrite rebuilds the body (`inline_remote_images`, first in the tier)
/// is skipped with no call; the passthrough one gets the item as sent.
#[tokio::test]
async fn stored_state_items_reach_a_passthrough_responses_provider_only() {
    let (inline_url, inline) = mock(responses_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            (
                "inline",
                "openai_responses",
                &inline_url,
                "[api_providers.transforms]\ninline_remote_images = true",
            ),
            ("resp", "openai_responses", &resp_url, ""),
        ],
        "",
    );
    let mut served = 0;
    for item in state_items() {
        for pdf in [false, true] {
            let sent = json!({"model": MODEL, "input": input_with_item(&item, pdf)});
            let (st, _, b) = e.h.post("/v1/responses", sent.clone()).await;
            let at = format!("{item} pdf={pdf}");
            assert_eq!(st, StatusCode::OK, "{at}: {}", String::from_utf8_lossy(&b));
            served += 1;
            assert_eq!(resp.count(), served, "{at}");
            assert_eq!(resp.last_body()["input"], sent["input"], "{at}");
        }
    }
    assert_eq!(inline.count(), 0);
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
}

/// A stored-state input item on a route with no passthrough Responses
/// provider (chat only, or only a rebuilding Responses provider) is a 400
/// naming conversation state, with no upstream call: never sent without
/// the item.
#[tokio::test]
async fn stored_state_items_without_a_passthrough_keeper_are_a_400() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (inline_url, inline) = mock(responses_reply(), 0).await;
    for with_inline in [false, true] {
        let mut apis = vec![("chat", "openai_chat", chat_url.as_str(), "")];
        if with_inline {
            apis.push((
                "inline",
                "openai_responses",
                inline_url.as_str(),
                "[api_providers.transforms]\ninline_remote_images = true",
            ));
        }
        let e = env(ALL_ROUTE, &apis, "");
        let mut sent_count = 0;
        for item in state_items() {
            for pdf in [false, true] {
                let sent = json!({"model": MODEL, "input": input_with_item(&item, pdf)});
                let (st, _, b) = e.h.post("/v1/responses", sent).await;
                assert_unsupported(st, &body_json(&b), "conversation state");
                sent_count += 1;
            }
        }
        assert_eq!(e.backend.calls("acp"), 0);
        assert_no_side_effects(&e);
        let rows = errors(&e.h);
        assert_eq!(rows.len(), sent_count, "{rows:?}");
        for r in &rows {
            assert_eq!(
                r.message, "no target of this route can take conversation state",
                "{r:?}"
            );
        }
    }
    assert_eq!(chat.count(), 0);
    assert_eq!(inline.count(), 0);
}

/// Codex HTTP OAuth speaks Responses but stores nothing (the router sends
/// it `store: false`), so a `previous_response_id` or `conversation` could
/// only fail there or be ignored: the account is skipped like any target
/// that would lose the state. A Responses API provider behind it serves;
/// with none, the client gets the 400.
#[tokio::test]
async fn conversation_state_never_reaches_codex_http_oauth() {
    let codex = Recorder::default();
    let app = Router::new().route(
        "/backend-api/codex/responses",
        post({
            let codex = codex.clone();
            move |h: HeaderMap, b: Bytes| {
                let codex = codex.clone();
                async move {
                    codex.record(&h, &b);
                    sse(codex_sse())
                }
            }
        }),
    );
    let base = spawn(app).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    for with_api in [true, false] {
        let api = if with_api {
            format!(
                "\n[[api_providers]]\nid = \"resp\"\ndialect = \"openai_responses\"\nbase_url = \"{resp_url}\"\n"
            )
        } else {
            String::new()
        };
        let api_tier = if with_api {
            "[[models.tiers]]\ntarget = { kind = \"api_provider_pool\", providers = [\"resp\"] }\n"
        } else {
            ""
        };
        let toml = format!(
            r#"
[pollers]
openai_base_url = "{base}"

[subscriptions.codex.input_modalities]
"*" = ["image", "pdf"]

[[accounts]]
id = "cx"
provider = "codex"
http_oauth_enabled = true
{api}
[[models]]
model = "{MODEL}"
{ALL_ROUTE}
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "codex" }}
{api_tier}"#
        );
        let h = Harness::new(&toml);
        h.db.upsert_account("cx", SubscriptionProvider::Codex, "", "active")
            .unwrap();
        let cred = OAuthCredential {
            access_token: "at-media-test-0001".into(),
            account_ref: Some("org-1".into()),
            ..Default::default()
        };
        h.db.set_account_credential(&h.vault, "cx", &cred.to_secret(), None)
            .unwrap();
        // The account serves the same request without state.
        let plain = json!({"model": MODEL, "input": responses_input(true)});
        let (st, _, b) = h.post("/v1/responses", plain).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        let codex_before = codex.count();
        assert_eq!(codex_before, if with_api { 1 } else { 2 });
        let resp_before = resp.count();
        for (field, value) in state_refs() {
            let mut sent = json!({"model": MODEL, "input": responses_input(true)});
            sent[field] = value.clone();
            let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
            let body = body_json(&b);
            if with_api {
                assert_eq!(st, StatusCode::OK, "{field}: {body}");
                assert_eq!(resp.last_body()[field], sent[field], "{field}");
            } else {
                assert_unsupported(st, &body, "conversation state");
            }
        }
        // So is a stored-state input item: Codex passes the body through,
        // but has nothing stored for it to point at.
        for item in state_items() {
            let sent = json!({"model": MODEL, "input": input_with_item(&item, true)});
            let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
            let body = body_json(&b);
            if with_api {
                assert_eq!(st, StatusCode::OK, "{item}: {body}");
                assert_eq!(resp.last_body()["input"], sent["input"], "{item}");
            } else {
                assert_unsupported(st, &body, "conversation state");
            }
        }
        assert_eq!(codex.count(), codex_before, "with_api={with_api}");
        let served = if with_api { 6 } else { 0 };
        assert_eq!(resp.count(), resp_before + served, "with_api={with_api}");
    }
}

/// A stored prompt with a PDF whose only keeper, a Responses API provider
/// that takes both, is locked for now: the chat provider and the harness
/// would drop the template, so the client gets a retryable 503 naming the
/// media and the stored prompt, and the `no_capacity` row names them too.
/// So does conversation state with a PDF.
#[tokio::test]
async fn media_and_a_stored_prompt_whose_keeper_is_locked_are_a_503() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("resp", "openai_responses", &resp_url, ""),
        ],
        "",
    );
    let now = e.h.router.now();
    e.h.router.locks().observe_rejection(
        "api:resp",
        pill_router_core::routing::LockKind::Transient,
        now,
        now + chrono::Duration::seconds(30),
        "test lock",
    );
    let mut prompt = json!({"model": MODEL, "input": responses_input(true),
        "prompt": {"id": "pmpt_abc", "variables": {"who": "reader"}}});
    let mut state = json!({"model": MODEL, "input": responses_input(true)});
    state["previous_response_id"] = json!("resp_prev");
    for (sent, what) in [
        (prompt.take(), "media and stored prompt"),
        (state.take(), "media and conversation state"),
    ] {
        let (st, _, b) = e.h.post("/v1/responses", sent).await;
        let body = body_json(&b);
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["error"]["type"], "overloaded_error", "{body}");
        let msg = body["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains(what), "{what}: {body}");
        assert_eq!(
            msg,
            format!(
                "no capacity for `{MODEL}` with this request's {what}: every target that can \
                 take it is exhausted or locked for now"
            ),
            "{body}"
        );
    }
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 2, "{rows:?}");
    for (r, what) in rows
        .iter()
        .zip(["media and stored prompt", "media and conversation state"])
    {
        assert_eq!(r.kind, "no_capacity", "{r:?}");
        assert_eq!(r.status, Some(503), "{r:?}");
        assert!(r.message.contains(what), "{what}: {r:?}");
        assert_eq!(
            r.message,
            format!("every target that can take this request's {what} is temporarily unavailable"),
            "{r:?}"
        );
    }
    assert_eq!(e.backend.calls("acp"), 0);
    assert_eq!(chat.count(), 0);
    assert_eq!(resp.count(), 0);
}

/// The same media 503 when the only keeper stays locked past the router's
/// 300 s retry hint (half an hour): the pool is dry, so the 503 says
/// `x-should-retry: false`, sends no `Retry-After`, and names when the lock
/// ends (RFC 3339 UTC, rounded up to the second), never the provider or
/// the lock's reason. The ledger row is unchanged.
#[tokio::test]
async fn media_whose_keeper_is_locked_past_the_cap_is_a_dry_503() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("resp", "openai_responses", &resp_url, ""),
        ],
        "",
    );
    let now = e.h.router.now();
    let end = now + chrono::Duration::minutes(30) + chrono::Duration::milliseconds(250);
    e.h.router.locks().observe_rejection(
        "api:resp",
        pill_router_core::routing::LockKind::Transient,
        now,
        end,
        "test lock",
    );
    let at =
        chrono::SubsecRound::trunc_subsecs(end + chrono::Duration::nanoseconds(999_999_999), 0)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let sent = json!({"model": MODEL, "input": responses_input(true),
        "prompt": {"id": "pmpt_abc", "variables": {"who": "reader"}}});
    let (st, hd, b) = e.h.post("/v1/responses", sent).await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(hd["x-should-retry"], "false", "{body}");
    assert!(hd.get("retry-after").is_none(), "{hd:?}");
    assert!(hd.get("retry-after-ms").is_none(), "{hd:?}");
    assert_eq!(body["error"]["type"], "overloaded_error", "{body}");
    assert_eq!(
        body["error"]["message"],
        format!(
            "no capacity for `{MODEL}` with this request's media and stored prompt until {at}: \
             every target that can take it is exhausted or locked for now"
        ),
        "{body}"
    );
    let text = body.to_string();
    for private in ["api:", "resp\"", "test lock"] {
        assert!(!text.contains(private), "leaked `{private}`: {text}");
    }
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, "no_capacity", "{rows:?}");
    assert_eq!(rows[0].status, Some(503), "{rows:?}");
    assert_eq!((chat.count(), resp.count()), (0, 0));
}

/// The dry media 503 on `/v1/messages`: a PDF inside a tool result only the
/// Anthropic passthrough provider takes (a chat translation would keep the
/// tool result's text only), locked for half an hour. An Anthropic client
/// gets `api_error` (Claude Code stops on it when told not to retry), with
/// `x-should-retry: false`, no hint, and the time the lock ends.
#[tokio::test]
async fn an_anthropic_client_gets_api_error_from_a_dry_media_503() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("anth", "anthropic_messages", &anth_url, ""),
        ],
        "",
    );
    let now = e.h.router.now();
    let end = now + chrono::Duration::minutes(30) + chrono::Duration::milliseconds(250);
    e.h.router.locks().observe_rejection(
        "api:anth",
        pill_router_core::routing::LockKind::Transient,
        now,
        end,
        "test lock",
    );
    let at =
        chrono::SubsecRound::trunc_subsecs(end + chrono::Duration::nanoseconds(999_999_999), 0)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let sent = json!({"model": MODEL, "max_tokens": 64, "messages": [
        {"role": "user", "content": "fetch the report"},
        {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "get", "input": {}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": PDF_B64}}
        ]}]}
    ]});
    let (st, hd, b) = e.h.post("/v1/messages", sent).await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(hd["x-should-retry"], "false", "{body}");
    assert!(hd.get("retry-after").is_none(), "{hd:?}");
    assert!(hd.get("retry-after-ms").is_none(), "{hd:?}");
    assert_eq!(body["type"], "error", "{body}");
    assert_eq!(body["error"]["type"], "api_error", "{body}");
    assert_eq!(
        body["error"]["message"],
        format!(
            "no capacity for `{MODEL}` with this request's media until {at}: every target \
             that can take it is exhausted or locked for now"
        ),
        "{body}"
    );
    let text = body.to_string();
    for private in ["api:", "anth\"", "test lock"] {
        assert!(!text.contains(private), "leaked `{private}`: {text}");
    }
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, "no_capacity", "{rows:?}");
    assert_eq!((chat.count(), anth.count()), (0, 0));
    assert_eq!(e.backend.calls("acp"), 0);
}

/// A reasoning item by `id` with no `encrypted_content`, as the router
/// itself emits one for reasoning from a non-OpenAI producer: a summary,
/// no encrypted content.
fn router_reasoning() -> Value {
    json!({"type": "reasoning", "id": "rs_prev",
        "summary": [{"type": "summary_text", "text": "Deep thought."}]})
}

/// A route of [`MODEL`] whose one tier is the API providers `apis`
/// (`(id, dialect, base_url, extra TOML)`), in order, with no harness.
fn api_route(apis: &[(&str, &str, &str, &str)]) -> Harness {
    let mut toml = String::new();
    for (id, dialect, url, more) in apis {
        toml.push_str(&format!(
            "\n[[api_providers]]\nid = \"{id}\"\ndialect = \"{dialect}\"\nbase_url = \"{url}\"\n{more}\n"
        ));
    }
    let ids: Vec<String> = apis.iter().map(|(id, ..)| format!("\"{id}\"")).collect();
    toml.push_str(&format!(
        "\n[[models]]\nmodel = \"{MODEL}\"\n{ALL_ROUTE}\n[[models.tiers]]\nstrategy = \"strict_priority\"\ntarget = {{ kind = \"api_provider_pool\", providers = [{}] }}\n",
        ids.join(", ")
    ));
    Harness::new(&toml)
}

/// A reasoning item by `id` (no encrypted content) is no conversation
/// state: an ACP harness (text only: it is verified for nothing more) and
/// a chat provider (text only or with a PDF) take it, as thinking whose
/// signature is restored by its text, else dropped as unsigned reasoning,
/// exactly as before the state rule.
#[tokio::test]
async fn reasoning_by_id_reaches_a_harness_and_a_chat_provider() {
    let e = env(ALL_ROUTE, &[], "");
    let sent = json!({"model": MODEL,
        "input": input_with_item(&router_reasoning(), false)});
    let (st, _, b) = e.h.post("/v1/responses", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(e.backend.calls("acp"), 1);
    assert_no_side_effects(&e);
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let h = api_route(&[("chat", "openai_chat", &chat_url, "")]);
    for (n, pdf) in [false, true].into_iter().enumerate() {
        let sent = json!({"model": MODEL,
            "input": input_with_item(&router_reasoning(), pdf)});
        let (st, _, b) = h.post("/v1/responses", sent).await;
        assert_eq!(
            st,
            StatusCode::OK,
            "pdf={pdf}: {}",
            String::from_utf8_lossy(&b)
        );
        assert_eq!(chat.count(), n + 1, "pdf={pdf}");
        let up = chat.last_body().to_string();
        assert!(!up.contains("rs_prev"), "{up}");
        assert_eq!(up.contains(PDF_B64), pdf, "{up}");
    }
}

/// A reasoning item by `id` on a passthrough Responses provider: sent
/// verbatim, its `id` intact.
#[tokio::test]
async fn reasoning_by_id_passes_through_a_responses_provider_verbatim() {
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let h = api_route(&[("resp", "openai_responses", &resp_url, "")]);
    for pdf in [false, true] {
        let sent = json!({"model": MODEL,
            "input": input_with_item(&router_reasoning(), pdf)});
        let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
        assert_eq!(
            st,
            StatusCode::OK,
            "pdf={pdf}: {}",
            String::from_utf8_lossy(&b)
        );
        let up = resp.last_body();
        assert_eq!(up["input"], sent["input"], "pdf={pdf}");
        assert_eq!(up["input"][0]["id"], "rs_prev", "pdf={pdf}");
    }
    assert_eq!(resp.count(), 2);
}

/// A route with Codex HTTP OAuth first, then (one tier) a rebuilding
/// Responses provider (`inline_remote_images`) and, with `anth`, an
/// Anthropic provider at `anth_url`. The Codex account is signed in.
async fn codex_inline_route(codex_base: &str, inline_url: &str, anth_url: Option<&str>) -> Harness {
    codex_route(codex_base, Some(inline_url), anth_url).await
}

/// [`codex_inline_route`], with the rebuilding Responses provider only
/// when `inline_url` is given; with neither it nor `anth_url`, a route of
/// Codex HTTP OAuth alone.
async fn codex_route(
    codex_base: &str,
    inline_url: Option<&str>,
    anth_url: Option<&str>,
) -> Harness {
    let anth = anth_url.map_or(String::new(), |u| {
        format!(
            "\n[[api_providers]]\nid = \"anth\"\ndialect = \"anthropic_messages\"\nbase_url = \"{u}\"\n"
        )
    });
    let inline = inline_url.map_or(String::new(), |u| {
        format!(
            "\n[[api_providers]]\nid = \"inline\"\ndialect = \"openai_responses\"\nbase_url = \"{u}\"\n[api_providers.transforms]\ninline_remote_images = true\n"
        )
    });
    let providers = [
        inline_url.map(|_| "\"inline\""),
        anth_url.map(|_| "\"anth\""),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(", ");
    let api_tier = if providers.is_empty() {
        String::new()
    } else {
        format!(
            "[[models.tiers]]\nstrategy = \"strict_priority\"\n\
             target = {{ kind = \"api_provider_pool\", providers = [{providers}] }}\n"
        )
    };
    let toml = format!(
        r#"
[pollers]
openai_base_url = "{codex_base}"

[subscriptions.codex.input_modalities]
"*" = ["image", "pdf"]

[[accounts]]
id = "cx"
provider = "codex"
http_oauth_enabled = true
{inline}{anth}
[[models]]
model = "{MODEL}"
{ALL_ROUTE}
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "codex" }}
{api_tier}"#
    );
    let h = Harness::new(&toml);
    h.db.upsert_account("cx", SubscriptionProvider::Codex, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-media-test-0002".into(),
        account_ref: Some("org-1".into()),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "cx", &cred.to_secret(), None)
        .unwrap();
    h
}

/// A mock Codex HTTP OAuth upstream answering with [`codex_sse`].
async fn codex_mock() -> (String, Recorder) {
    let codex = Recorder::default();
    let app = Router::new().route(
        "/backend-api/codex/responses",
        post({
            let codex = codex.clone();
            move |h: HeaderMap, b: Bytes| {
                let codex = codex.clone();
                async move {
                    codex.record(&h, &b);
                    sse(codex_sse())
                }
            }
        }),
    );
    (spawn(app).await, codex)
}

/// A reasoning item by `id` on a route whose first targets are Codex
/// HTTP OAuth and a rebuilding Responses provider, then an Anthropic
/// provider: both would send it on without the reasoning it points at,
/// so both are skipped (no call) and the Anthropic provider serves, text
/// only or with a PDF. Without it, Codex serves the same request.
#[tokio::test]
async fn reasoning_by_id_skips_codex_oauth_and_a_responses_rebuild() {
    let (codex_base, codex) = codex_mock().await;
    let (inline_url, inline) = mock(responses_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = codex_inline_route(&codex_base, &inline_url, Some(&anth_url)).await;
    let plain = json!({"model": MODEL, "input": responses_input(true)});
    let (st, _, b) = h.post("/v1/responses", plain).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(codex.count(), 1);
    for (n, pdf) in [false, true].into_iter().enumerate() {
        let sent = json!({"model": MODEL,
            "input": input_with_item(&router_reasoning(), pdf)});
        let (st, _, b) = h.post("/v1/responses", sent).await;
        assert_eq!(
            st,
            StatusCode::OK,
            "pdf={pdf}: {}",
            String::from_utf8_lossy(&b)
        );
        assert_eq!(anth.count(), n + 1, "pdf={pdf}");
        let up = anth.last_body().to_string();
        assert!(!up.contains("rs_prev"), "{up}");
        assert_eq!(up.contains(PDF_B64), pdf, "{up}");
    }
    assert_eq!(codex.count(), 1);
    assert_eq!(inline.count(), 0);
}

/// A reasoning item by `id` on a route of only Codex HTTP OAuth and a
/// rebuilding Responses provider: no target can take it, so a 400 naming
/// conversation state, with no upstream call.
#[tokio::test]
async fn reasoning_by_id_with_no_target_to_take_it_is_a_400() {
    let (codex_base, codex) = codex_mock().await;
    let (inline_url, inline) = mock(responses_reply(), 0).await;
    let h = codex_inline_route(&codex_base, &inline_url, None).await;
    for pdf in [false, true] {
        let sent = json!({"model": MODEL,
            "input": input_with_item(&router_reasoning(), pdf)});
        let (st, _, b) = h.post("/v1/responses", sent).await;
        assert_unsupported(st, &body_json(&b), "conversation state");
    }
    assert_eq!(codex.count(), 0);
    assert_eq!(inline.count(), 0);
    let rows = errors(&h);
    assert_eq!(rows.len(), 2, "{rows:?}");
    for r in &rows {
        assert_eq!(r.kind, "unsupported_input_modality", "{r:?}");
        assert_eq!(r.target, None, "{r:?}");
        assert_eq!(
            r.message, "no target of this route can take conversation state",
            "{r:?}"
        );
    }
}

// ------------------------------------------------------------ rebuild fidelity

/// A same-origin Responses rebuild (`inline_remote_images`) sends the
/// client's `reasoning` whole and its `include` first, as passthrough
/// would; before, only `reasoning.effort` survived and the builder's
/// `include` replaced the client's.
#[tokio::test]
async fn a_responses_rebuild_keeps_the_clients_include_and_reasoning() {
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let h = api_route(&[(
        "resp",
        "openai_responses",
        &resp_url,
        "[api_providers.transforms]\ninline_remote_images = true",
    )]);
    let sent = json!({"model": MODEL, "input": responses_input(true),
        "include": ["file_search_call.results"],
        "reasoning": {"effort": "high", "summary": "detailed"}});
    let (st, _, b) = h.post("/v1/responses", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let up = resp.last_body();
    assert_eq!(
        up["reasoning"],
        json!({"effort": "high", "summary": "detailed"}),
        "{up}"
    );
    assert_eq!(
        up["include"],
        json!(["file_search_call.results", "reasoning.encrypted_content"]),
        "{up}"
    );
    assert!(up.to_string().contains(PDF_B64), "{up}");
    assert_eq!(resp.count(), 1);
}

/// A Codex CLI history turn: an apply_patch `custom_tool_call` and its
/// output, then a user turn (with a PDF when `pdf`).
fn custom_tool_input(pdf: bool) -> Value {
    let mut input = responses_input(pdf);
    let items = input.as_array_mut().unwrap();
    items.insert(
        0,
        json!({"type": "custom_tool_call", "call_id": "ctc_1", "name": "apply_patch",
            "input": "*** Begin Patch\n*** End Patch"}),
    );
    items.insert(
        1,
        json!({"type": "custom_tool_call_output", "call_id": "ctc_1", "output": "Done!"}),
    );
    input
}

/// Input items with no canonical form on a route with no passthrough
/// Responses target (a harness and a chat provider): a 400 naming them,
/// streamed or not, with no upstream call. Never sent without them.
#[tokio::test]
async fn uncanonical_items_on_a_chat_only_route_are_a_400_never_a_drop() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    for stream in [false, true] {
        for pdf in [false, true] {
            let sent = json!({"model": MODEL, "stream": stream, "input": custom_tool_input(pdf)});
            let (st, _, b) = e.h.post("/v1/responses", sent).await;
            assert_unsupported(st, &body_json(&b), "Responses-only input items");
        }
    }
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 4, "{rows:?}");
    for r in &rows {
        assert_eq!(r.kind, "unsupported_input_modality", "{r:?}");
        assert_eq!(r.target, None, "{r:?}");
        assert_eq!(
            r.message, "no target of this route can take Responses-only input items",
            "{r:?}"
        );
    }
}

/// The same items on a route with a rebuilding Responses provider first,
/// then a passthrough one: the rebuild is skipped with no call, and the
/// passthrough provider gets the items verbatim.
#[tokio::test]
async fn uncanonical_items_reach_a_passthrough_responses_provider_verbatim() {
    let (inline_url, inline) = mock(responses_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            (
                "inline",
                "openai_responses",
                &inline_url,
                "[api_providers.transforms]\ninline_remote_images = true",
            ),
            ("resp", "openai_responses", &resp_url, ""),
        ],
        "",
    );
    for (n, pdf) in [false, true].into_iter().enumerate() {
        let sent = json!({"model": MODEL, "input": custom_tool_input(pdf)});
        let (st, _, b) = e.h.post("/v1/responses", sent.clone()).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert_eq!(resp.count(), n + 1);
        assert_eq!(resp.last_body()["input"], sent["input"], "pdf={pdf}");
    }
    assert_eq!(inline.count(), 0);
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
}

/// Input items with no canonical form whose only keeper is locked for now:
/// a 503 that calls them media (as an opaque part).
#[tokio::test]
async fn uncanonical_items_whose_keeper_is_locked_are_a_media_503() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("resp", "openai_responses", &resp_url, ""),
        ],
        "",
    );
    let now = e.h.router.now();
    e.h.router.locks().observe_rejection(
        "api:resp",
        pill_router_core::routing::LockKind::Transient,
        now,
        now + chrono::Duration::seconds(30),
        "test lock",
    );
    let sent = json!({"model": MODEL, "input": custom_tool_input(false)});
    let (st, _, b) = e.h.post("/v1/responses", sent).await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        body["error"]["message"],
        format!(
            "no capacity for `{MODEL}` with this request's media: every target that can \
             take it is exhausted or locked for now"
        ),
        "{body}"
    );
    assert_eq!(chat.count(), 0);
    assert_eq!(resp.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
}

/// The router's own image output, resent: an `image_generation_call` with
/// its `result`.
fn router_image_turn() -> Value {
    json!([
        {"role": "user", "content": [{"type": "input_text", "text": "draw a cat"}]},
        {"type": "image_generation_call", "id": "ig_1", "status": "completed",
         "output_format": "png", "result": "iVBORw0KGgoAAAANSUhEUgAAAAE="},
        {"role": "user", "content": [{"type": "input_text", "text": "make it blue"}]}
    ])
}

/// A replayed router image turn is image media: an Anthropic route gets
/// the image as user input (a text-only provider before it is skipped,
/// never sent the turn without it); a Gemini route gets it as inline data;
/// a rebuilding Responses provider gets an `input_image` in a user
/// message. On a text-only route alone: a 400 naming image input.
#[tokio::test]
async fn a_replayed_router_image_is_user_image_input() {
    let text_only = "[api_providers.input_modalities]\n\"*\" = [\"text\"]";
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[
        ("textonly", "openai_chat", &chat_url, text_only),
        ("anth", "anthropic_messages", &anth_url, ""),
    ]);
    let sent = json!({"model": MODEL, "max_output_tokens": 64, "input": router_image_turn()});
    let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(chat.count(), 0);
    let up = anth.last_body();
    let msgs = up["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1, "{up}");
    assert_eq!(msgs[0]["role"], "user", "{up}");
    let blocks = &msgs[0]["content"];
    assert_eq!(blocks[1]["type"], "image", "{up}");
    assert_eq!(blocks[1]["source"]["media_type"], "image/png", "{up}");
    assert_eq!(
        blocks[1]["source"]["data"], "iVBORw0KGgoAAAANSUhEUgAAAAE=",
        "{up}"
    );

    let (gem_url, gem) = mock(gemini_reply(), 0).await;
    let h = api_route(&[("gem", "gemini_native", &gem_url, "")]);
    let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let up = gem.last_body();
    assert_eq!(up["contents"][0]["role"], "user", "{up}");
    assert!(
        up.to_string().contains("iVBORw0KGgoAAAANSUhEUgAAAAE="),
        "{up}"
    );

    let (inline_url, inline) = mock(responses_reply(), 0).await;
    let h = api_route(&[(
        "inline",
        "openai_responses",
        &inline_url,
        "[api_providers.transforms]\ninline_remote_images = true",
    )]);
    let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let up = inline.last_body();
    let user = up["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["role"] == "user" && i.to_string().contains("input_image"))
        .cloned()
        .unwrap_or_else(|| panic!("no user input_image: {up}"));
    assert!(
        user.to_string()
            .contains("data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAE="),
        "{up}"
    );

    let h = api_route(&[("textonly", "openai_chat", &chat_url, text_only)]);
    let (st, _, b) = h.post("/v1/responses", sent).await;
    assert_unsupported(st, &body_json(&b), "image input");
    assert_eq!(chat.count(), 0);
}

/// A replayed router image after parallel tool calls, with a reasoning item
/// between their outputs: Anthropic drops the reasoning (another family's,
/// or unsigned), and the server merges the user messages around it, so the
/// image must come after both results. Before, it sat between them and the
/// request was refused (`tool_result` blocks first).
#[tokio::test]
async fn a_replayed_router_image_waits_past_reasoning_between_tool_outputs() {
    for encrypted in [None, Some("gAAA")] {
        let (anth_url, anth) = mock(anthropic_reply(), 0).await;
        let h = api_route(&[("anth", "anthropic_messages", &anth_url, "")]);
        let mut reasoning = json!({"type": "reasoning", "summary": []});
        if let Some(e) = encrypted {
            reasoning["encrypted_content"] = json!(e);
        }
        let fc = |id: &str| json!({"type": "function_call", "call_id": id, "name": "f", "arguments": "{}"});
        let fco = |id: &str| json!({"type": "function_call_output", "call_id": id, "output": "ok"});
        let sent = json!({"model": MODEL, "max_output_tokens": 64, "input": [
            {"role": "user", "content": [{"type": "input_text", "text": "q"}]},
            fc("c1"), fc("c2"),
            {"type": "image_generation_call", "id": "ig_1", "status": "completed",
             "output_format": "png", "result": "iVBORw0KGgoAAAANSUhEUgAAAAE="},
            fco("c1"), reasoning, fco("c2")
        ]});
        let (st, _, b) = h.post("/v1/responses", sent).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        let up = anth.last_body();
        let msgs = up["messages"].as_array().unwrap();
        // The server's merge of consecutive same-role messages.
        let mut merged: Vec<(Value, Vec<Value>)> = Vec::new();
        for m in msgs {
            let blocks = m["content"].as_array().cloned().unwrap_or_default();
            match merged.last_mut() {
                Some((role, b)) if *role == m["role"] => b.extend(blocks),
                _ => merged.push((m["role"].clone(), blocks)),
            }
        }
        let types = |b: &[Value]| -> Vec<String> {
            b.iter()
                .map(|x| match x["type"].as_str() {
                    Some("tool_use") => format!("tu {}", x["id"].as_str().unwrap()),
                    Some("tool_result") => format!("tr {}", x["tool_use_id"].as_str().unwrap()),
                    t => t.unwrap_or_default().to_string(),
                })
                .collect()
        };
        let got: Vec<(Value, Vec<String>)> =
            merged.iter().map(|(r, b)| (r.clone(), types(b))).collect();
        assert_eq!(
            got,
            [
                (json!("user"), vec!["text".to_string()]),
                (json!("assistant"), vec!["tu c1".into(), "tu c2".into()]),
                (
                    json!("user"),
                    vec!["tr c1".into(), "tr c2".into(), "image".into()]
                ),
            ],
            "{up}"
        );
    }
}

/// A reasoning-only replay on a route whose one provider is switched off
/// (disabled, or paused by a $0 cap): the reasoning item is not what stops
/// it (Anthropic takes it), so the answer is the one a text-only request
/// gets, never a media 400. Fails without the guard in `media_gap`.
#[tokio::test]
async fn reasoning_only_on_a_disabled_route_answers_as_text() {
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    for off in ["enabled = false", "daily_cap_usd = 0.0"] {
        let h = api_route(&[("anth", "anthropic_messages", &anth_url, off)]);
        let plain = json!({"model": MODEL, "input": responses_input(false)});
        let (plain_st, _, plain_b) = h.post("/v1/responses", plain).await;
        let sent = json!({"model": MODEL, "input": input_with_item(&router_reasoning(), false)});
        let (st, _, b) = h.post("/v1/responses", sent).await;
        let (plain_body, body) = (body_json(&plain_b), body_json(&b));
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{off}: {body}");
        assert_eq!(st, plain_st, "{off}: {body} vs {plain_body}");
        assert_eq!(body["error"], plain_body["error"], "{off}");
        let rows = errors(&h);
        assert_eq!(rows.len(), 2, "{off}: {rows:?}");
        assert_eq!(rows[0].kind, rows[1].kind, "{off}: {rows:?}");
        assert_eq!(rows[0].message, rows[1].message, "{off}: {rows:?}");
    }
    assert_eq!(anth.count(), 0);
}

/// A reasoning-only replay on `[Codex HTTP OAuth, Anthropic locked]`:
/// Codex refuses the item and Anthropic, which takes it, is locked for
/// now, so a 503 naming conversation state.
#[tokio::test]
async fn reasoning_only_whose_taker_is_locked_is_a_conversation_state_503() {
    let (codex_base, codex) = codex_mock().await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = codex_route(&codex_base, None, Some(&anth_url)).await;
    let now = h.router.now();
    h.router.locks().observe_rejection(
        "api:anth",
        pill_router_core::routing::LockKind::Transient,
        now,
        now + chrono::Duration::seconds(30),
        "test lock",
    );
    let sent = json!({"model": MODEL, "input": input_with_item(&router_reasoning(), false)});
    let (st, _, b) = h.post("/v1/responses", sent).await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        body["error"]["message"],
        format!(
            "no capacity for `{MODEL}` with this request's conversation state: every target \
             that can take it is exhausted or locked for now"
        ),
        "{body}"
    );
    let rows = errors(&h);
    let row = rows.iter().find(|r| r.kind == "no_capacity").expect("row");
    assert_eq!(
        row.message,
        "every target that can take this request's conversation state is temporarily unavailable"
    );
    assert_eq!(codex.count(), 0);
    assert_eq!(anth.count(), 0);
}

/// A PDF with a reasoning item by `id` on a route whose passthrough
/// Responses provider takes both (M1): locked, the 503 says `media`, not
/// conversation state; disabled, the `input_modality_disabled` 400 names
/// `pdf input`. No target refuses the reasoning item, so it is never what
/// is named.
#[tokio::test]
async fn reasoning_by_id_no_target_refuses_is_never_named() {
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let sent = json!({"model": MODEL, "input": input_with_item(&router_reasoning(), true)});
    let e = env(
        ALL_ROUTE,
        &[("resp", "openai_responses", &resp_url, "")],
        "",
    );
    let now = e.h.router.now();
    e.h.router.locks().observe_rejection(
        "api:resp",
        pill_router_core::routing::LockKind::Transient,
        now,
        now + chrono::Duration::seconds(30),
        "test lock",
    );
    let (st, _, b) = e.h.post("/v1/responses", sent.clone()).await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        body["error"]["message"],
        format!(
            "no capacity for `{MODEL}` with this request's media: every target that can \
             take it is exhausted or locked for now"
        ),
        "{body}"
    );
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0].message,
        "every target that can take this request's media is temporarily unavailable"
    );

    let e = env(
        ALL_ROUTE,
        &[("resp", "openai_responses", &resp_url, "enabled = false")],
        "",
    );
    let (st, hd, b) = e.h.post("/v1/responses", sent).await;
    assert_switched_off(st, &hd, &body_json(&b), "pdf input");
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_switched_off_row(&rows[0], "pdf input");
    assert_eq!(resp.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
}

/// Codex CLI's history after it switches to a model with no image input:
/// the generated image blanked (`result: ""`), its `ig_` id kept.
fn blanked_image_turn() -> Value {
    json!([
        {"role": "user", "content": [{"type": "input_text", "text": "draw a cat"}]},
        {"type": "image_generation_call", "id": "ig_1", "status": "completed", "result": ""},
        {"role": "user", "content": [{"type": "input_text", "text": "now describe it"}]}
    ])
}

/// A blanked generated image (`result: ""` with its `id`) is not stored
/// state: a route of Codex HTTP OAuth alone serves it, the item as sent.
/// Before, it counted as conversation state and Codex was refused (400).
#[tokio::test]
async fn a_blanked_generated_image_reaches_codex_oauth_verbatim() {
    let (codex_base, codex) = codex_mock().await;
    let h = codex_route(&codex_base, None, None).await;
    let sent = json!({"model": MODEL, "input": blanked_image_turn()});
    let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(codex.count(), 1);
    assert_eq!(codex.last_body()["input"], sent["input"]);
}

/// The same blanked image on a route with no passthrough Responses target
/// (a harness and a chat provider): it has no canonical form, so a 400
/// naming Responses-only input items with no upstream call, never a drop.
#[tokio::test]
async fn a_blanked_generated_image_on_a_chat_only_route_is_a_400() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    let sent = json!({"model": MODEL, "input": blanked_image_turn()});
    let (st, _, b) = e.h.post("/v1/responses", sent).await;
    assert_unsupported(st, &body_json(&b), "Responses-only input items");
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
}

// -------------------------------------------- refusals, unknown parts, images

/// A Responses client resends the router's refusal turn on an Anthropic
/// route: the refusal reaches the upstream as the assistant's text, as
/// sent. Before, the parse dropped it with no mark.
#[tokio::test]
async fn a_resent_refusal_reaches_an_anthropic_route_as_assistant_text() {
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[("anth", "anthropic_messages", &anth_url, "")]);
    let sent = json!({"model": MODEL, "max_output_tokens": 64, "input": [
        {"role": "user", "content": [{"type": "input_text", "text": "q"}]},
        {"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
         "content": [{"type": "refusal", "refusal": "No."}]},
        {"role": "user", "content": [{"type": "input_text", "text": "why"}]}]});
    let (st, _, b) = h.post("/v1/responses", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(anth.count(), 1);
    let up = anth.last_body();
    let msgs = up["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3, "{up}");
    assert_eq!(msgs[1]["role"], "assistant", "{up}");
    assert_eq!(
        msgs[1]["content"],
        json!([{"type": "text", "text": "No."}]),
        "{up}"
    );
}

/// A resent generated image between a tool call and its output, with the
/// assistant's message in between: on an Anthropic route the user turn
/// after `tool_use c1` starts with `tool_result c1`, then the image.
/// Before, the image flushed at the message, between the call and its
/// result.
#[tokio::test]
async fn a_held_image_follows_the_tool_results_on_an_anthropic_route() {
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[("anth", "anthropic_messages", &anth_url, "")]);
    let sent = json!({"model": MODEL, "max_output_tokens": 64, "input": [
        {"role": "user", "content": [{"type": "input_text", "text": "q"}]},
        {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
        {"type": "image_generation_call", "id": "ig_1", "status": "completed",
         "result": "iVBORw0KGgoAAAANSUhEUgAAAAE="},
        {"type": "message", "role": "assistant",
         "content": [{"type": "output_text", "text": "done"}]},
        {"type": "function_call_output", "call_id": "c1", "output": "ok"}]});
    let (st, _, b) = h.post("/v1/responses", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(anth.count(), 1);
    let up = anth.last_body();
    let msgs = up["messages"].as_array().unwrap();
    let at = msgs
        .iter()
        .position(|m| {
            m["content"]
                .as_array()
                .is_some_and(|c| c.iter().any(|b| b["type"] == "tool_use" && b["id"] == "c1"))
        })
        .expect("a tool_use c1");
    let next = &msgs[at + 1];
    assert_eq!(next["role"], "user", "{up}");
    assert_eq!(next["content"][0]["type"], "tool_result", "{up}");
    assert_eq!(next["content"][0]["tool_use_id"], "c1", "{up}");
    assert_eq!(next["content"][1]["type"], "image", "{up}");
}

/// A message content part with no canonical form on a route with no
/// passthrough Responses target (a harness and a chat provider): a 400
/// naming Responses-only input items with no upstream call, never a drop.
#[tokio::test]
async fn an_unknown_content_part_on_a_chat_only_route_is_a_400() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    for stream in [false, true] {
        let sent = json!({"model": MODEL, "stream": stream, "input": [
            {"role": "user", "content": [
                {"type": "input_text", "text": "q"},
                {"type": "future_part", "data": 1}]}]});
        let (st, _, b) = e.h.post("/v1/responses", sent).await;
        assert_unsupported(st, &body_json(&b), "Responses-only input items");
    }
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
}

// ------------------------------------- system images, unknown tool output parts

/// The Responses parser keeps only the text of a `system` / `developer`
/// message, so an image there reaches a passthrough Responses target only:
/// a translation target is skipped, and with no passthrough target the
/// client gets the 400 naming the image. Before, a translation dropped the
/// image with no mark.
#[tokio::test]
async fn a_responses_system_image_never_reaches_a_translation() {
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("anth", "anthropic_messages", &anth_url, ""),
            ("resp", "openai_responses", &resp_url, ""),
        ],
        "",
    );
    let image = json!({"type": "input_image",
        "image_url": "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAE="});
    let turn = |role: &str| {
        json!([
            {"role": role, "content": [{"type": "input_text", "text": "be brief"}, image]},
            {"role": "user", "content": "describe"}
        ])
    };
    for role in ["system", "developer"] {
        let sent = json!({"model": MODEL, "input": turn(role)});
        let (st, _, b) = e.h.post("/v1/responses", sent.clone()).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert_eq!(resp.last_body()["input"], sent["input"], "verbatim");
    }
    assert_eq!(anth.count(), 0, "a translation would keep the text only");
    assert_eq!(resp.count(), 2);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);

    // No passthrough target (a harness and a chat provider): the 400.
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    for role in ["system", "developer"] {
        let sent = json!({"model": MODEL, "input": turn(role)});
        let (st, _, b) = e.h.post("/v1/responses", sent).await;
        assert_unsupported(st, &body_json(&b), "image input");
    }
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
}

/// A `function_call_output` whose `output` array holds a part with no
/// canonical form: a passthrough Responses target gets it verbatim, and a
/// route with none answers the 400 naming Responses-only input items with
/// no upstream call. Before, a translation dropped the part with no mark.
#[tokio::test]
async fn an_unknown_tool_output_part_never_reaches_a_translation() {
    let turn = json!([
        {"role": "user", "content": "q"},
        {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "c1", "output": [
            {"type": "input_text", "text": "ok"},
            {"type": "some_future_part", "data": 1}]}
    ]);
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[
        ("anth", "anthropic_messages", &anth_url, ""),
        ("resp", "openai_responses", &resp_url, ""),
    ]);
    let sent = json!({"model": MODEL, "max_output_tokens": 64, "input": turn});
    let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(anth.count(), 0);
    assert_eq!(resp.count(), 1);
    assert_eq!(resp.last_body()["input"], sent["input"], "verbatim");

    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    for stream in [false, true] {
        let sent = json!({"model": MODEL, "stream": stream, "input": turn});
        let (st, _, b) = e.h.post("/v1/responses", sent).await;
        assert_unsupported(st, &body_json(&b), "Responses-only input items");
    }
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
}

// ------------------------------------------------- Responses tool definitions

/// Codex CLI's request: its tools are `custom` ones, which have no
/// canonical form.
fn codex_tools_request(input: Value) -> Value {
    json!({
        "model": MODEL,
        "instructions": "You are a coding agent.",
        "input": input,
        "tools": [
            {"type": "custom", "name": "exec", "description": "Run a shell command."},
            {"type": "custom", "name": "apply_patch", "description": "Apply a patch."}
        ],
        "tool_choice": "auto",
        "parallel_tool_calls": false
    })
}

/// (e1) Tool definitions with no canonical form on a route with no target
/// on the Responses wire (a harness and a chat provider): a 400 naming
/// them, streamed or not, with no upstream call. Never served without its
/// tools (the parse keeps none of them).
#[tokio::test]
async fn uncanonical_tools_on_a_chat_only_route_are_a_400_never_a_drop() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    for stream in [false, true] {
        let mut sent = codex_tools_request(responses_input(false));
        sent["stream"] = json!(stream);
        let (st, _, b) = e.h.post("/v1/responses", sent).await;
        assert_unsupported(st, &body_json(&b), "Responses-only tools");
    }
    // An `allowed_tools` choice over function tools alone: the same.
    let sent = json!({"model": MODEL, "input": responses_input(false),
        "tools": [{"type": "function", "name": "f", "parameters": {"type": "object"}}],
        "tool_choice": {"type": "allowed_tools", "mode": "auto",
            "tools": [{"type": "function", "name": "f"}]}});
    let (st, _, b) = e.h.post("/v1/responses", sent).await;
    assert_unsupported(st, &body_json(&b), "Responses-only tools");
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 3, "{rows:?}");
    for r in &rows {
        assert_eq!(r.kind, "unsupported_input_modality", "{r:?}");
        assert_eq!(r.target, None, "{r:?}");
        assert_eq!(
            r.message, "no target of this route can take Responses-only tools",
            "{r:?}"
        );
    }
}

/// (e2) On a route of an Anthropic provider, then a Responses one: the
/// Anthropic provider is skipped (`media_unsupported`: no call, no lock)
/// and the Responses provider gets the client's `tools` and `tool_choice`
/// verbatim.
#[tokio::test]
async fn uncanonical_tools_skip_a_translation_and_reach_a_responses_provider() {
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let h = api_route(&[
        ("anth", "anthropic_messages", &anth_url, ""),
        ("resp", "openai_responses", &resp_url, ""),
    ]);
    let sent = codex_tools_request(responses_input(true));
    let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(anth.count(), 0);
    assert_eq!(resp.count(), 1);
    let up = resp.last_body();
    assert_eq!(up["tools"], sent["tools"], "{up}");
    assert_eq!(up["tool_choice"], sent["tool_choice"], "{up}");
    let now = h.router.now();
    assert!(h.router.locks().snapshot(now).is_empty());
    let named: Vec<_> = errors(&h)
        .into_iter()
        .filter(|r| r.target.is_some())
        .collect();
    assert!(named.is_empty(), "{named:?}");
}

/// (e3) A Responses provider whose rewrite rebuilds the body
/// (`inline_remote_images`) takes them: its upstream body has the remote
/// image inlined and the client's `tools` (a function tool's `strict`, a
/// `custom` and a hosted tool) and `tool_choice` verbatim.
#[tokio::test]
async fn a_responses_rebuild_inlines_images_and_keeps_the_clients_tools() {
    let (files, gets) = file_server().await;
    let (inline_url, inline) = mock(responses_reply(), 0).await;
    let h = api_route(&[(
        "inline",
        "openai_responses",
        &inline_url,
        "[api_providers.transforms]\ninline_remote_images = true",
    )]);
    let tools = json!([
        {"type": "function", "name": "f", "strict": true,
         "parameters": {"type": "object", "properties": {}, "additionalProperties": false}},
        {"type": "custom", "name": "apply_patch", "description": "Apply a patch."},
        {"type": "web_search"}
    ]);
    let choice = json!({"type": "allowed_tools", "mode": "auto",
        "tools": [{"type": "custom", "name": "apply_patch"}]});
    let sent = json!({"model": MODEL, "tools": tools, "tool_choice": choice,
        "input": [{"role": "user", "content": [
            {"type": "input_image", "image_url": format!("{files}/big.png")},
            {"type": "input_text", "text": "describe"}]}]});
    let (st, _, b) = h.post("/v1/responses", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(gets.load(Ordering::SeqCst), 1);
    assert_eq!(inline.count(), 1);
    let up = inline.last_body();
    let image = up["input"][0]["content"][0]["image_url"]
        .as_str()
        .unwrap_or_default();
    assert!(image.starts_with("data:image/png;base64,"), "{up}");
    assert_eq!(up["tools"], tools, "{up}");
    assert_eq!(up["tool_choice"], choice, "{up}");
}

/// (e4) Input items and tool definitions with no canonical form on a
/// route with no Responses target: one 400 naming both.
#[tokio::test]
async fn uncanonical_items_and_tools_on_a_chat_only_route_name_both() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    let sent = codex_tools_request(custom_tool_input(false));
    let (st, _, b) = e.h.post("/v1/responses", sent).await;
    assert_unsupported(st, &body_json(&b), "Responses-only input items and tools");
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
}

/// (e5) An ACP harness first on the route: skipped (no call, no lock), never
/// run as a plain prompt with no tools; the Responses provider after it
/// serves the request with its tools.
#[tokio::test]
async fn uncanonical_tools_skip_a_harness() {
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[("resp", "openai_responses", &resp_url, "")],
        "",
    );
    let sent = codex_tools_request(responses_input(false));
    let (st, _, b) = e.h.post("/v1/responses", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(e.backend.calls("acp"), 0);
    assert_eq!(resp.count(), 1);
    assert_eq!(resp.last_body()["tools"], sent["tools"]);
    assert_no_side_effects(&e);
    // Without them, the harness serves the same request (it is first).
    let mut plain = sent;
    plain.as_object_mut().unwrap().remove("tools");
    let (st, _, b) = e.h.post("/v1/responses", plain).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(e.backend.calls("acp"), 1);
}

/// Tool definitions with no canonical form whose only taker on the client's
/// wire is switched off (a Responses provider disabled, or paused by a $0
/// cap): the `input_modality_disabled` 400 names the tools, never an empty
/// kind list (`media input`), and the row says the same.
#[tokio::test]
async fn uncanonical_tools_whose_taker_is_out_of_service_name_the_tools() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    for more in ["enabled = false", "daily_cap_usd = 0.0"] {
        let e = env(
            ALL_ROUTE,
            &[
                ("chat", "openai_chat", &chat_url, ""),
                ("resp", "openai_responses", &resp_url, more),
            ],
            "",
        );
        let sent = codex_tools_request(responses_input(false));
        let (st, hd, b) = e.h.post("/v1/responses", sent).await;
        assert_switched_off(st, &hd, &body_json(&b), "Responses-only tools");
        assert_eq!(e.backend.calls("acp"), 0, "{more}");
        assert_no_side_effects(&e);
        let rows = errors(&e.h);
        assert_eq!(rows.len(), 1, "{more}: {rows:?}");
        assert_switched_off_row(&rows[0], "Responses-only tools");
    }
    assert_eq!(chat.count(), 0);
    assert_eq!(resp.count(), 0);
}

/// What else the `input_modality_disabled` 400 names: what the
/// `unsupported_input_modality` one would for the same request. A disabled
/// Responses provider that could take the whole request takes its file ids
/// and its tools too, so those are never what is named.
#[tokio::test]
async fn a_switched_off_taker_is_named_by_the_same_nouns() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let off = (
        "resp",
        "openai_responses",
        resp_url.as_str(),
        "enabled = false\nfile_ids = true",
    );
    let with_chat = [("chat", "openai_chat", chat_url.as_str(), ""), off];
    let file_id = json!([{"role": "user", "content": [
        {"type": "input_file", "filename": "a.pdf", "file_id": "file-abc"},
        {"type": "input_text", "text": "summarize"}]}]);
    let several = json!([{"role": "user", "content": [
        {"type": "input_file", "filename": "a.pdf",
         "file_data": format!("data:application/pdf;base64,{PDF_B64}")},
        {"type": "input_audio", "input_audio": {"data": WAV_B64, "format": "wav"}},
        {"type": "input_file", "filename": "clip.mp4",
         "file_data": format!("data:video/mp4;base64,{MP4_B64}")}]}]);
    let items = "Responses-only input items";
    for (apis, sent, told, row) in [
        (
            &with_chat[..],
            json!({"model": MODEL, "input": custom_tool_input(false)}),
            items,
            items,
        ),
        (
            &with_chat[..],
            codex_tools_request(custom_tool_input(false)),
            items,
            items,
        ),
        (
            &with_chat[..],
            json!({"model": MODEL, "input": file_id}),
            "pdf input",
            "pdf input",
        ),
        // Of several kinds the client is told one; the row names them all.
        (
            &with_chat[1..],
            json!({"model": MODEL, "input": several}),
            "pdf input",
            "pdf, audio, video input",
        ),
    ] {
        let e = env(ALL_ROUTE, apis, "");
        let (st, hd, b) = e.h.post("/v1/responses", sent).await;
        assert_switched_off(st, &hd, &body_json(&b), told);
        let rows = errors(&e.h);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_switched_off_row(&rows[0], row);
        assert_eq!(e.backend.calls("acp"), 0);
        assert_no_side_effects(&e);
    }
    assert_eq!(chat.count(), 0);
    assert_eq!(resp.count(), 0);
}

/// A compaction body (`/v1/responses/compact`, scanned like a turn) with
/// Codex CLI's `custom` tools on a route with no target on the Responses
/// wire: the media 400 naming the tools, before any decline or upstream
/// call.
#[tokio::test]
async fn compaction_with_uncanonical_tools_off_the_responses_wire_is_a_400() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    let sent = codex_tools_request(responses_input(false));
    let (st, _, b) = e.h.post("/v1/responses/compact", sent).await;
    assert_unsupported(st, &body_json(&b), "Responses-only tools");
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, "unsupported_input_modality", "{rows:?}");
}

/// Tool definitions with no canonical form whose only taker on the
/// client's wire is locked for now: a 503 that calls them media, with the
/// locked target's time as its `Retry-After`.
#[tokio::test]
async fn uncanonical_tools_whose_taker_is_locked_are_a_media_503() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("resp", "openai_responses", &resp_url, ""),
        ],
        "",
    );
    let now = e.h.router.now();
    e.h.router.locks().observe_rejection(
        "api:resp",
        pill_router_core::routing::LockKind::Transient,
        now,
        now + chrono::Duration::seconds(30),
        "test lock",
    );
    let sent = codex_tools_request(responses_input(false));
    let (st, hd, b) = e.h.post("/v1/responses", sent).await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        body["error"]["message"],
        format!(
            "no capacity for `{MODEL}` with this request's media: every target that can \
             take it is exhausted or locked for now"
        ),
        "{body}"
    );
    let secs: u64 = hd
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("no Retry-After: {hd:?}"));
    assert!((1..=30).contains(&secs), "{secs}");
    assert_eq!(chat.count(), 0);
    assert_eq!(resp.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
}

// ------------------- N3: tool-result images lifted, system images, unknown
// flattened parts

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAE=";

fn png_url() -> String {
    format!("data:image/png;base64,{PNG}")
}

const INLINE: &str = "transforms = { inline_remote_images = true }";

/// T1 (A6): a Responses API provider with `inline_remote_images` rebuilds
/// the body (no passthrough), so a `function_call_output`'s image reaches
/// it as a user `input_image` message right after the tool outputs, the
/// output keeping its text. Before, the rebuild dropped the image with no
/// mark.
#[tokio::test]
async fn a_responses_rebuild_sends_a_tool_output_image_after_the_outputs() {
    let (url, rec) = mock(responses_reply(), 0).await;
    let h = api_route(&[("inline", "openai_responses", &url, INLINE)]);
    let sent = json!({"model": MODEL, "input": [
        {"role": "user", "content": "look"},
        {"type": "function_call", "call_id": "c1", "name": "view_image", "arguments": "{}"},
        {"type": "function_call", "call_id": "c2", "name": "f", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "c1", "output": [
            {"type": "input_text", "text": "seen"},
            {"type": "input_image", "image_url": png_url()}]},
        {"type": "function_call_output", "call_id": "c2", "output": "ok"}]});
    let (st, _, b) = h.post("/v1/responses", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(rec.count(), 1);
    let up = rec.last_body();
    let input = up["input"].as_array().unwrap();
    let n = input.len();
    assert_eq!(
        input[n - 3],
        json!({"type": "function_call_output", "call_id": "c1", "output": "seen"}),
        "{up}"
    );
    assert_eq!(
        input[n - 2],
        json!({"type": "function_call_output", "call_id": "c2", "output": "ok"}),
        "{up}"
    );
    assert_eq!(
        input[n - 1],
        json!({"type": "message", "role": "user", "content": [
            {"type": "input_image", "image_url": png_url()}]}),
        "{up}"
    );
}

/// T3 (A6): an Anthropic API provider with `inline_remote_images` rebuilds
/// the body, so `[tool_result(image), tool_result, text]` reaches it as
/// `[tool_result, tool_result, image, text]`. Before, the rebuild dropped
/// the image with no mark.
#[tokio::test]
async fn an_anthropic_rebuild_sends_a_tool_result_image_after_the_results() {
    let (url, rec) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[("inline", "anthropic_messages", &url, INLINE)]);
    let image = json!({"type": "image",
        "source": {"type": "base64", "media_type": "image/png", "data": PNG}});
    let sent = json!({"model": MODEL, "max_tokens": 64, "messages": [
        {"role": "user", "content": "look"},
        {"role": "assistant", "content": [
            {"type": "tool_use", "id": "t1", "name": "view", "input": {}},
            {"type": "tool_use", "id": "t2", "name": "f", "input": {}}]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1",
             "content": [image, {"type": "text", "text": "seen"}]},
            {"type": "tool_result", "tool_use_id": "t2", "content": "ok"},
            {"type": "text", "text": "next"}]}]});
    let (st, _, b) = h.post("/v1/messages", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(rec.count(), 1);
    let up = rec.last_body();
    let last = up["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        last["content"],
        json!([
            {"type": "tool_result", "tool_use_id": "t1", "content": "seen", "is_error": false},
            {"type": "tool_result", "tool_use_id": "t2", "content": "ok", "is_error": false},
            image,
            {"type": "text", "text": "next"}]),
        "{up}"
    );
}

/// P2-2 (A6): the same rebuild with the run of tool results split over
/// two user messages: the image is held across them, so the user blocks
/// after the calls are `[tool_result, tool_result, image]`. Before, the
/// image went between the results, which the upstream refuses.
#[tokio::test]
async fn an_anthropic_rebuild_holds_a_tool_result_image_across_split_user_messages() {
    let (url, rec) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[("inline", "anthropic_messages", &url, INLINE)]);
    let image = json!({"type": "image",
        "source": {"type": "base64", "media_type": "image/png", "data": PNG}});
    let sent = json!({"model": MODEL, "max_tokens": 64, "messages": [
        {"role": "user", "content": "look"},
        {"role": "assistant", "content": [
            {"type": "tool_use", "id": "t1", "name": "view", "input": {}},
            {"type": "tool_use", "id": "t2", "name": "f", "input": {}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1",
            "content": [image, {"type": "text", "text": "seen"}]}]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t2", "content": "ok"}]}]});
    let (st, _, b) = h.post("/v1/messages", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(rec.count(), 1);
    let up = rec.last_body();
    let msgs = up["messages"].as_array().unwrap();
    assert_eq!(msgs[1]["role"], "assistant", "{up}");
    let blocks: Vec<Value> = msgs[2..]
        .iter()
        .flat_map(|m| {
            assert_eq!(m["role"], "user", "{up}");
            m["content"].as_array().unwrap().clone()
        })
        .collect();
    assert_eq!(
        blocks,
        [
            json!({"type": "tool_result", "tool_use_id": "t1", "content": "seen", "is_error": false}),
            json!({"type": "tool_result", "tool_use_id": "t2", "content": "ok", "is_error": false}),
            image
        ],
        "{up}"
    );
}

/// Minor 2 (A6): a chat API provider with `inline_remote_images` rebuilds
/// the body too, so a `tool` message's image reaches it as a `user`
/// message right after the `tool` messages, each keeping its text. Before,
/// the rebuild dropped the image with no mark.
#[tokio::test]
async fn a_chat_rebuild_sends_a_tool_image_after_the_tool_messages() {
    let (url, rec) = mock(chat_reply(), 0).await;
    let h = api_route(&[("inline", "openai_chat", &url, INLINE)]);
    let sent = json!({"model": MODEL, "messages": [
        {"role": "user", "content": "look"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "t1", "type": "function", "function": {"name": "view", "arguments": "{}"}},
            {"id": "t2", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "t1", "content": [
            {"type": "text", "text": "seen"},
            {"type": "image_url", "image_url": {"url": png_url()}}]},
        {"role": "tool", "tool_call_id": "t2", "content": "ok"}]});
    let (st, _, b) = h.post("/v1/chat/completions", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(rec.count(), 1);
    let up = rec.last_body();
    let msgs = up["messages"].as_array().unwrap();
    let n = msgs.len();
    assert_eq!(msgs[n - 4]["role"], "assistant", "{up}");
    assert_eq!(
        msgs[n - 3],
        json!({"role": "tool", "tool_call_id": "t1", "content": "seen"}),
        "{up}"
    );
    assert_eq!(
        msgs[n - 2],
        json!({"role": "tool", "tool_call_id": "t2", "content": "ok"}),
        "{up}"
    );
    assert_eq!(
        msgs[n - 1],
        json!({"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": png_url()}}]}),
        "{up}"
    );
}

/// T2 at the engine: a chat `tool` message's image reaches an Anthropic
/// provider as an `image` block after the `tool_result`.
#[tokio::test]
async fn a_chat_tool_image_reaches_an_anthropic_provider() {
    let (url, rec) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[("anth", "anthropic_messages", &url, "")]);
    let sent = json!({"model": MODEL, "messages": [
        {"role": "user", "content": "look"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "t1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "t1", "content": [
            {"type": "image_url", "image_url": {"url": png_url()}}]}]});
    let (st, _, b) = h.post("/v1/chat/completions", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let up = rec.last_body();
    let last = up["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["content"][0]["type"], "tool_result", "{up}");
    assert_eq!(last["content"][1]["type"], "image", "{up}");
    assert_eq!(last["content"][1]["source"]["data"], PNG, "{up}");
}

/// T4 (R2): a chat `system` / `developer` image and an Anthropic `system`
/// image reach a same-dialect passthrough target verbatim; a translation
/// target is skipped, and a route with none answers the 400 naming image
/// input, with no upstream call. Before, a translation dropped the image
/// with no mark.
#[tokio::test]
async fn chat_and_anthropic_system_images_never_reach_a_translation() {
    let image_url = json!({"type": "image_url", "image_url": {"url": png_url()}});
    let chat_body = |role: &str| {
        json!({"model": MODEL, "messages": [
            {"role": role, "content": [{"type": "text", "text": "be brief"}, image_url]},
            {"role": "user", "content": "describe"}]})
    };
    let anth_body = json!({"model": MODEL, "max_tokens": 64, "system": [
        {"type": "text", "text": "be brief"},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}],
        "messages": [{"role": "user", "content": "describe"}]});

    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    // Translation targets first: each is skipped for the passthrough one.
    let e = env(
        ALL_ROUTE,
        &[
            ("anth", "anthropic_messages", &anth_url, ""),
            ("chat", "openai_chat", &chat_url, ""),
        ],
        "",
    );
    for role in ["system", "developer"] {
        let sent = chat_body(role);
        let (st, _, b) = e.h.post("/v1/chat/completions", sent.clone()).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert_eq!(chat.last_body()["messages"], sent["messages"], "verbatim");
    }
    assert_eq!((anth.count(), chat.count()), (0, 2));
    let e2 = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("anth", "anthropic_messages", &anth_url, ""),
        ],
        "",
    );
    let (st, _, b) = e2.h.post("/v1/messages", anth_body.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(anth.last_body()["system"], anth_body["system"], "verbatim");
    assert_eq!((anth.count(), chat.count()), (1, 2));
    for e in [&e, &e2] {
        assert_eq!(e.backend.calls("acp"), 0);
        assert_no_side_effects(e);
    }

    // No passthrough target: the 400 naming the image.
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[("anth", "anthropic_messages", &anth_url, "")],
        "",
    );
    for role in ["system", "developer"] {
        let (st, _, b) = e.h.post("/v1/chat/completions", chat_body(role)).await;
        assert_unsupported(st, &body_json(&b), "image input");
    }
    let e2 = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    let (st, _, b) = e2.h.post("/v1/messages", anth_body).await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["error"]["code"], "unsupported_input_modality",
        "{body}"
    );
    assert_eq!(
        body["error"]["message"],
        format!("model {MODEL} cannot take image input on this route"),
        "{body}"
    );
    assert_eq!(anth.count() + chat.count(), 0);
    for e in [&e, &e2] {
        assert_eq!(e.backend.calls("acp"), 0);
        assert_no_side_effects(e);
    }
}

/// T5 (R3): a part with no canonical form in content a parser flattens to
/// text reaches a same-dialect passthrough target verbatim, and a route
/// with none answers the 400 naming it by the client's wire: `Chat-only
/// content parts` (a `refusal` in a `tool` message), `Anthropic-only
/// content parts` (a `search_result` in a `tool_result`, an unknown block
/// in the `system`). Before, a translation dropped it with no mark.
#[tokio::test]
async fn unknown_flattened_parts_are_named_by_the_clients_wire() {
    let chat_body = json!({"model": MODEL, "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "t1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "t1", "content": [
            {"type": "text", "text": "a"}, {"type": "refusal", "refusal": "no"}]}]});
    let search = json!({"model": MODEL, "max_tokens": 64, "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "f", "input": {}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [
            {"type": "search_result", "source": "https://x", "title": "t",
             "content": [{"type": "text", "text": "found"}]}]}]}]});
    let system = json!({"model": MODEL, "max_tokens": 64,
        "system": [{"type": "text", "text": "a"}, {"type": "future_block", "x": 1}],
        "messages": [{"role": "user", "content": "q"}]});

    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[
        ("anth", "anthropic_messages", &anth_url, ""),
        ("chat", "openai_chat", &chat_url, ""),
    ]);
    let (st, _, b) = h.post("/v1/chat/completions", chat_body.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(
        chat.last_body()["messages"],
        chat_body["messages"],
        "verbatim"
    );
    assert_eq!((anth.count(), chat.count()), (0, 1));
    let h = api_route(&[
        ("chat", "openai_chat", &chat_url, ""),
        ("anth", "anthropic_messages", &anth_url, ""),
    ]);
    for sent in [&search, &system] {
        let (st, _, b) = h.post("/v1/messages", sent.clone()).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        let up = anth.last_body();
        assert_eq!(up["messages"], sent["messages"], "verbatim");
        assert_eq!(up["system"], sent["system"], "verbatim");
    }
    assert_eq!((anth.count(), chat.count()), (2, 1));

    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[("anth", "anthropic_messages", &anth_url, "")],
        "",
    );
    for stream in [false, true] {
        let mut sent = chat_body.clone();
        sent["stream"] = json!(stream);
        let (st, _, b) = e.h.post("/v1/chat/completions", sent).await;
        assert_unsupported(st, &body_json(&b), "Chat-only content parts");
    }
    let e2 = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    for sent in [&search, &system] {
        let (st, _, b) = e2.h.post("/v1/messages", sent.clone()).await;
        let body = body_json(&b);
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"]["message"],
            format!("model {MODEL} cannot take Anthropic-only content parts on this route"),
            "{body}"
        );
    }
    assert_eq!(anth.count() + chat.count(), 0);
    for e in [&e, &e2] {
        assert_eq!(e.backend.calls("acp"), 0);
        assert_no_side_effects(e);
    }
    let rows = errors(&e2.h);
    assert!(
        rows.iter()
            .any(|r| r.message == "no target of this route can take Anthropic-only content parts"),
        "{rows:?}"
    );
}

/// T7: a Codex `view_image` turn (an `input_image` in a
/// `function_call_output`) whose Codex HTTP OAuth account fails fails over
/// to an Anthropic API provider, and the upstream body holds the image,
/// right after the tool result. Before, the failover dropped the image
/// with no mark.
#[tokio::test]
async fn a_codex_view_image_turn_fails_over_to_an_anthropic_provider_with_its_image() {
    let codex = Recorder::default();
    let app = Router::new().route(
        "/backend-api/codex/responses",
        post({
            let codex = codex.clone();
            move |h: HeaderMap, b: Bytes| {
                let codex = codex.clone();
                async move {
                    codex.record(&h, &b);
                    json_resp(
                        500,
                        json!({"error": {"message": "boom", "type": "server_error"}}),
                    )
                }
            }
        }),
    );
    let codex_base = spawn(app).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = codex_route(&codex_base, None, Some(&anth_url)).await;
    let sent = json!({"model": MODEL, "stream": false, "store": false,
        "instructions": "You are a coding agent.",
        "input": [
            {"type": "message", "role": "user",
             "content": [{"type": "input_text", "text": "what is in shot.png?"}]},
            {"type": "function_call", "call_id": "call_1", "name": "view_image",
             "arguments": "{\"path\":\"shot.png\"}"},
            {"type": "function_call_output", "call_id": "call_1", "output": [
                {"type": "input_image", "image_url": png_url()}]}]});
    let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert!(codex.count() >= 1, "Codex is tried first");
    // Codex got the body as sent (passthrough): the image in its output.
    assert_eq!(codex.last_body()["input"], sent["input"]);
    assert_eq!(anth.count(), 1);
    let up = anth.last_body();
    let msgs = up["messages"].as_array().unwrap();
    let last = msgs.last().unwrap();
    assert_eq!(last["role"], "user", "{up}");
    assert_eq!(last["content"][0]["type"], "tool_result", "{up}");
    assert_eq!(last["content"][0]["tool_use_id"], "call_1", "{up}");
    assert_eq!(
        last["content"][1],
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}),
        "{up}"
    );
}

// ------------- N3 follow-up: message-level parts (M1, M2), redacted_thinking (M3)

/// A Claude Code session whose history holds server-side web search
/// blocks (`server_tool_use`, `web_search_tool_result`) in an assistant
/// turn: translated, each as its own JSON in a text part (W1-W3).
fn claude_code_web_search_history() -> Value {
    json!({"model": MODEL, "max_tokens": 64, "messages": [
        {"role": "user", "content": "what is new in rust?"},
        {"role": "assistant", "content": [
            {"type": "text", "text": "Searching."},
            {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search",
             "input": {"query": "rust release"}},
            {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": [
                {"type": "web_search_result", "url": "https://example.com/r", "title": "Rust",
                 "encrypted_content": "EqgfCioIARgBIiQ3", "page_age": null}]},
            {"type": "text", "text": "Rust shipped."}]},
        {"role": "user", "content": "thanks, more?"}]})
}

/// The text a translation carries for each web search block of
/// [`claude_code_web_search_history`]: `\n`, the block's compact JSON
/// without `encrypted_content`, `\n`.
const RENDERED_SEARCH: [&str; 2] = [
    "\n{\"type\":\"server_tool_use\",\"id\":\"srvtoolu_1\",\"name\":\"web_search\",\
     \"input\":{\"query\":\"rust release\"}}\n",
    "\n{\"type\":\"web_search_tool_result\",\"tool_use_id\":\"srvtoolu_1\",\"content\":[\
     {\"type\":\"web_search_result\",\"url\":\"https://example.com/r\",\"title\":\"Rust\",\
     \"page_age\":null}]}\n",
];

/// A Claude Code session whose history holds a server-side web fetch:
/// Anthropic-only content parts (M2), passthrough only.
fn claude_code_web_fetch_history() -> Value {
    json!({"model": MODEL, "max_tokens": 64, "messages": [
        {"role": "user", "content": "read example.com"},
        {"role": "assistant", "content": [
            {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_fetch",
             "input": {"url": "https://example.com/"}},
            {"type": "web_fetch_tool_result", "tool_use_id": "srvtoolu_1", "content": {
                "type": "web_fetch_result", "url": "https://example.com/",
                "content": {"type": "document", "source": {
                    "type": "text", "media_type": "text/plain", "data": "page"}}}},
            {"type": "text", "text": "Read."}]},
        {"role": "user", "content": "thanks, more?"}]})
}

/// The text of the `assistant` entries of a chat `messages` or Responses
/// `input` array (a string `content`, or each part's `text`), joined.
fn assistant_text(list: &Value) -> String {
    let mut out = String::new();
    for m in list.as_array().unwrap() {
        if m["role"] != "assistant" {
            continue;
        }
        match &m["content"] {
            Value::String(t) => out.push_str(t),
            Value::Array(parts) => parts
                .iter()
                .filter_map(|p| p["text"].as_str())
                .for_each(|t| out.push_str(t)),
            _ => {}
        }
    }
    out
}

/// A chat body whose user content holds a part with no canonical form
/// (M1).
fn chat_unknown_user_part() -> Value {
    json!({"model": MODEL, "messages": [
        {"role": "user", "content": [
            {"type": "text", "text": "q"},
            {"type": "future_part", "data": "x"}]}]})
}

/// U3 (M1, M2) and X4, X6 (W1-W3): a Claude Code-style body with web
/// search history (`server_tool_use`, `web_search_tool_result`) is served
/// by a route with one chat target, whose assistant text holds each block
/// as its own JSON, and a passthrough Anthropic target gets the blocks
/// verbatim; an Anthropic rebuild (`inline_remote_images`) alone serves
/// it with text blocks in place. A chat body with an unknown user part
/// (M1), and a Claude Code body with web fetch history (M2), reach a
/// same-dialect passthrough target verbatim, past a translation target
/// listed first; a route with none answers the 400 naming them by the
/// client's wire, with an error row and no upstream call. Before, the web
/// search body got that 400 on the chat route.
#[tokio::test]
async fn message_level_parts_with_no_canonical_form_reach_passthrough_only() {
    let search_body = claude_code_web_search_history();
    let anth_body = claude_code_web_fetch_history();
    let chat_body = chat_unknown_user_part();

    // X4: one chat target serves web search history, as text.
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let h = api_route(&[("chat", "openai_chat", &chat_url, "")]);
    let (st, _, b) = h.post("/v1/messages", search_body.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(chat.count(), 1);
    let up = chat.last_body();
    let text = assistant_text(&up["messages"]);
    for r in RENDERED_SEARCH {
        assert!(text.contains(r), "{up}");
    }
    assert!(!up.to_string().contains("encrypted_content"), "{up}");
    // X4: a passthrough Anthropic target gets the blocks verbatim.
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[
        ("anth", "anthropic_messages", &anth_url, ""),
        ("chat", "openai_chat", &chat_url, ""),
    ]);
    let (st, _, b) = h.post("/v1/messages", search_body.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(
        anth.last_body()["messages"],
        search_body["messages"],
        "verbatim"
    );
    assert_eq!((chat.count(), anth.count()), (1, 1));
    // X6: an Anthropic rebuild alone sends text blocks in place.
    let (inline_url, inline) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[("inline", "anthropic_messages", &inline_url, INLINE)]);
    let (st, _, b) = h.post("/v1/messages", search_body.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let up = inline.last_body();
    let blocks = up["messages"][1]["content"].as_array().unwrap().clone();
    assert_eq!(
        blocks,
        [
            json!({"type": "text", "text": "Searching."}),
            json!({"type": "text", "text": RENDERED_SEARCH[0]}),
            json!({"type": "text", "text": RENDERED_SEARCH[1]}),
            json!({"type": "text", "text": "Rust shipped."}),
        ],
        "{up}"
    );

    // M2 web fetch and M1: a passthrough target, past a translation.
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[
        ("chat", "openai_chat", &chat_url, ""),
        ("resp", "openai_responses", &resp_url, ""),
        ("anth", "anthropic_messages", &anth_url, ""),
    ]);
    let (st, _, b) = h.post("/v1/messages", anth_body.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(
        anth.last_body()["messages"],
        anth_body["messages"],
        "verbatim"
    );
    assert_eq!((chat.count(), resp.count(), anth.count()), (0, 0, 1));
    let h = api_route(&[
        ("anth", "anthropic_messages", &anth_url, ""),
        ("resp", "openai_responses", &resp_url, ""),
        ("chat", "openai_chat", &chat_url, ""),
    ]);
    let (st, _, b) = h.post("/v1/chat/completions", chat_body.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(
        chat.last_body()["messages"],
        chat_body["messages"],
        "verbatim"
    );
    assert_eq!((chat.count(), resp.count(), anth.count()), (1, 0, 1));

    // No passthrough target (translations, a rebuild, a harness): the 400.
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("inline", "anthropic_messages", &anth_url, INLINE),
        ],
        "",
    );
    for stream in [false, true] {
        let mut sent = anth_body.clone();
        sent["stream"] = json!(stream);
        let (st, _, b) = e.h.post("/v1/messages", sent).await;
        assert_unsupported(st, &body_json(&b), "Anthropic-only content parts");
    }
    let (anth_url2, anth2) = mock(anthropic_reply(), 0).await;
    let e2 = env(
        ALL_ROUTE,
        &[
            ("anth", "anthropic_messages", &anth_url2, ""),
            ("inline-chat", "openai_chat", &chat_url, INLINE),
        ],
        "",
    );
    let (st, _, b) = e2.h.post("/v1/chat/completions", chat_body).await;
    assert_unsupported(st, &body_json(&b), "Chat-only content parts");
    assert_eq!(anth.count() + chat.count() + anth2.count(), 0);
    for e in [&e, &e2] {
        assert_eq!(e.backend.calls("acp"), 0);
        assert_no_side_effects(e);
    }
    assert!(
        errors(&e.h)
            .iter()
            .any(|r| r.message == "no target of this route can take Anthropic-only content parts"),
        "{:?}",
        errors(&e.h)
    );
    assert!(
        errors(&e2.h)
            .iter()
            .any(|r| r.message == "no target of this route can take Chat-only content parts"),
        "{:?}",
        errors(&e2.h)
    );
}

/// A paused server-tool loop: the last message is the assistant turn
/// holding the web search blocks, as a client resends it after
/// `stop_reason: pause_turn`.
fn paused_server_search() -> Value {
    json!({"model": MODEL, "max_tokens": 64, "messages": [
        {"role": "user", "content": "what is new in rust?"},
        {"role": "assistant", "content": [
            {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search",
             "input": {"query": "rust release"}},
            {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": [
                {"type": "web_search_result", "url": "https://example.com/r", "title": "Rust",
                 "encrypted_content": "EqgfCioIARgBIiQ3", "page_age": null}]}]}]})
}

/// X7, X8 (P2-1): a paused server-search turn is passthrough only, since
/// only the API that issued the loop can resume it. On `[anth-inline
/// (inline_remote_images), anth]` it reaches the passthrough provider
/// verbatim and the rebuild is never sent a body; on a chat-only route it
/// gets the 400 `Anthropic-only content parts` with no upstream call.
/// (X9, the same blocks before a later user turn still translating, is
/// X4 and X5 above.) Before, the rebuild and the chat target served it.
#[tokio::test]
async fn a_paused_server_search_turn_reaches_passthrough_only() {
    let sent = paused_server_search();
    // X7.
    let (inline_url, inline) = mock(anthropic_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[
        ("anth-inline", "anthropic_messages", &inline_url, INLINE),
        ("anth", "anthropic_messages", &anth_url, ""),
    ]);
    let (st, _, b) = h.post("/v1/messages", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!((inline.count(), anth.count()), (0, 1));
    assert_eq!(anth.last_body()["messages"], sent["messages"], "verbatim");
    // X8.
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let h = api_route(&[("chat", "openai_chat", &chat_url, "")]);
    for stream in [false, true] {
        let mut body = sent.clone();
        body["stream"] = json!(stream);
        let (st, _, b) = h.post("/v1/messages", body).await;
        assert_unsupported(st, &body_json(&b), "Anthropic-only content parts");
    }
    assert_eq!(chat.count(), 0);
    assert!(
        errors(&h)
            .iter()
            .any(|r| r.message == "no target of this route can take Anthropic-only content parts"),
        "{:?}",
        errors(&h)
    );
}

/// An assistant turn holding a `redacted_thinking` block with `data`
/// (M3), then a user turn.
fn redacted_thinking_turn(data: Option<&str>) -> Value {
    let mut block = json!({"type": "redacted_thinking"});
    if let Some(d) = data {
        block["data"] = json!(d);
    }
    json!({"model": MODEL, "max_tokens": 64, "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": [block, {"type": "text", "text": "a"}]},
        {"role": "user", "content": "more"}]})
}

const REDACTED: &str = "EmwKAhgBEgyRedactedData";

/// U4 (M3): a non-empty `redacted_thinking` is pinned like a reasoning
/// item by `id`. An Anthropic API provider that rebuilds the body
/// (`inline_remote_images`), warm for the session, is passed over
/// (`failover_media_unsupported`), and a passthrough Anthropic provider
/// gets the block verbatim; a chat provider is served (it drops the block
/// as foreign reasoning). With the rebuild alone, the 400 names
/// conversation state; an empty or missing `data` is not pinned. Before,
/// the rebuild served the turn without the reasoning.
#[tokio::test]
async fn redacted_thinking_skips_an_anthropic_rebuild_only() {
    let (inline_url, inline) = mock(anthropic_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[
        ("inline", "anthropic_messages", &inline_url, INLINE),
        ("anth", "anthropic_messages", &anth_url, ""),
    ]);
    let session = [(SESSION_HEADER, "sess-redacted-1")];
    let text =
        json!({"model": MODEL, "max_tokens": 16, "messages": [{"role": "user", "content": "q"}]});
    let (st, _, _) = h.post_with("/v1/messages", text, &session).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(inline.count(), 1);
    let sent = redacted_thinking_turn(Some(REDACTED));
    let (st, hd, b) = h.post_with("/v1/messages", sent.clone(), &session).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(switch_reason(&hd), "failover_media_unsupported");
    assert_eq!((inline.count(), anth.count()), (1, 1));
    assert_eq!(anth.last_body()["messages"], sent["messages"], "verbatim");

    // A chat provider takes it (and drops it as foreign reasoning).
    let (inline_url, inline) = mock(anthropic_reply(), 0).await;
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let h = api_route(&[
        ("inline", "anthropic_messages", &inline_url, INLINE),
        ("chat", "openai_chat", &chat_url, ""),
    ]);
    let (st, _, b) = h.post("/v1/messages", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!((inline.count(), chat.count()), (0, 1));
    assert!(!chat.last_body().to_string().contains(REDACTED));

    // The rebuild alone: the 400 names conversation state, no call.
    let (inline_url, inline) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[("inline", "anthropic_messages", &inline_url, INLINE)]);
    let (st, _, b) = h.post("/v1/messages", sent).await;
    assert_unsupported(st, &body_json(&b), "conversation state");
    assert_eq!(inline.count(), 0);
    let rows = errors(&h);
    assert!(
        rows.iter()
            .any(|r| r.message == "no target of this route can take conversation state"),
        "{rows:?}"
    );
    // An empty or missing `data` carries nothing: the rebuild serves it.
    for data in [Some(""), None] {
        let (st, _, b) = h.post("/v1/messages", redacted_thinking_turn(data)).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    }
    assert_eq!(inline.count(), 2);
}

/// A route whose first tier is a Claude Code HTTP OAuth account that
/// answers 5xx, then a strict-priority pool of API providers `apis`
/// (`(id, dialect, base_url)`).
fn claude_code_then(cc_url: &str, apis: &[(&str, &str, &str)]) -> Harness {
    let mut providers = String::new();
    for (id, dialect, url) in apis {
        providers.push_str(&format!(
            "[[api_providers]]\nid = \"{id}\"\ndialect = \"{dialect}\"\nbase_url = \"{url}\"\n\n"
        ));
    }
    let ids: Vec<String> = apis.iter().map(|(id, _, _)| format!("\"{id}\"")).collect();
    let toml = format!(
        r#"
[pollers]
anthropic_base_url = "{cc_url}"

[[accounts]]
id = "cc"
provider = "claude_code"
http_oauth_enabled = true

{providers}
[[models]]
model = "{MODEL}"
{ALL_ROUTE}
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "claude_code" }}
[[models.tiers]]
strategy = "strict_priority"
target = {{ kind = "api_provider_pool", providers = [{}] }}
"#,
        ids.join(", ")
    );
    let h = Harness::new(&toml);
    h.db.upsert_account("cc", SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-media-test-0003".into(),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "cc", &cred.to_secret(), None)
        .unwrap();
    h
}

/// X5 (W3) and U5 (M2): an Anthropic client whose history holds server
/// web search fails over from a Claude Code HTTP OAuth account answering
/// 5xx to a Responses API provider, whose upstream `input` holds each
/// block as its own JSON in the assistant text (no `encrypted_content`);
/// one whose history holds web fetch fails over past a chat and a
/// Responses provider listed first to a passthrough Anthropic API
/// provider, which gets the blocks verbatim. Before, the web search body
/// skipped the Responses provider too.
#[tokio::test]
async fn claude_code_server_tool_history_fails_over_by_block_kind() {
    // X5: web search, to a Responses API target.
    let (cc_url, cc) = mock(anthropic_reply(), usize::MAX).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = claude_code_then(
        &cc_url,
        &[
            ("resp", "openai_responses", &resp_url),
            ("anth", "anthropic_messages", &anth_url),
        ],
    );
    let sent = claude_code_web_search_history();
    let (st, _, b) = h.post("/v1/messages", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert!(cc.count() >= 1, "Claude Code is tried first");
    assert_eq!(cc.last_body()["messages"], sent["messages"], "verbatim");
    assert_eq!((resp.count(), anth.count()), (1, 0));
    let up = resp.last_body();
    let text = assistant_text(&up["input"]);
    for r in RENDERED_SEARCH {
        assert!(text.contains(r), "{up}");
    }
    assert!(!up.to_string().contains("encrypted_content"), "{up}");

    // M2: web fetch, past chat and Responses, to a passthrough Anthropic.
    let (cc_url, cc) = mock(anthropic_reply(), usize::MAX).await;
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = claude_code_then(
        &cc_url,
        &[
            ("chat", "openai_chat", &chat_url),
            ("resp", "openai_responses", &resp_url),
            ("anth", "anthropic_messages", &anth_url),
        ],
    );
    let sent = claude_code_web_fetch_history();
    let (st, _, b) = h.post("/v1/messages", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert!(cc.count() >= 1, "Claude Code is tried first");
    assert_eq!((chat.count(), resp.count(), anth.count()), (0, 0, 1));
    let up = anth.last_body();
    assert_eq!(up["messages"], sent["messages"], "verbatim");
    assert_eq!(
        up["messages"][1]["content"][1]["type"],
        "web_fetch_tool_result"
    );
}

// ------------------------------------------- Anthropic tool definitions (A1-A7)

/// The tools of a Claude Code WebSearch sub-request: Anthropic's server
/// web search tool, which no other wire can run, beside a custom tool.
fn anthropic_typed_tools() -> Value {
    json!([
        {"name": "Bash", "description": "Run a command.",
         "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}},
         "cache_control": {"type": "ephemeral"}, "strict": true},
        {"type": "web_search_20250305", "name": "web_search", "max_uses": 8,
         "allowed_domains": ["example.com"]}
    ])
}

/// An Anthropic body declaring [`anthropic_typed_tools`] and a forced
/// choice.
fn anthropic_typed_tools_request(stream: bool) -> Value {
    json!({"model": MODEL, "max_tokens": 64, "stream": stream,
        "messages": [{"role": "user", "content": "what is new in rust?"}],
        "tools": anthropic_typed_tools(),
        "tool_choice": {"type": "any", "disable_parallel_tool_use": true}})
}

/// T3: a body declaring `web_search_20250305` beside a custom tool, on a
/// route of chat, Responses, Gemini, an Anthropic rebuild
/// (`inline_remote_images`) and a passthrough Anthropic provider: the
/// translations are skipped (no call), and the rebuild serves it with the
/// client's `tools` and `tool_choice` byte for byte. Before, the chat
/// provider served it with `web_search` re-declared as a plain function.
#[tokio::test]
async fn anthropic_typed_tools_skip_translations_and_reach_an_anthropic_rebuild() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let (gem_url, gem) = mock(gemini_reply(), 0).await;
    let (inline_url, inline) = mock(anthropic_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[
        ("chat", "openai_chat", &chat_url, ""),
        ("resp", "openai_responses", &resp_url, ""),
        ("gem", "gemini_native", &gem_url, ""),
        ("inline", "anthropic_messages", &inline_url, INLINE),
        ("anth", "anthropic_messages", &anth_url, ""),
    ]);
    let sent = anthropic_typed_tools_request(false);
    let (st, _, b) = h.post("/v1/messages", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(
        (chat.count(), resp.count(), gem.count()),
        (0, 0, 0),
        "no translation"
    );
    assert_eq!((inline.count(), anth.count()), (1, 0));
    let up = inline.last_body();
    for key in ["tools", "tool_choice"] {
        assert_eq!(
            serde_json::to_string(&up[key]).unwrap(),
            serde_json::to_string(&sent[key]).unwrap(),
            "{key} byte for byte: {up}"
        );
    }
    let now = h.router.now();
    assert!(h.router.locks().snapshot(now).is_empty());
    let named: Vec<_> = errors(&h)
        .into_iter()
        .filter(|r| r.target.is_some())
        .collect();
    assert!(named.is_empty(), "{named:?}");
}

/// T3: the same body on a chat-only route (behind a Claude Code ACP
/// harness) and on a route of a Claude Code ACP harness alone: the 400
/// names `Anthropic-only tools`, streamed or not, with an error row and no
/// upstream call. Never served with the server tool as a plain function,
/// nor run by the harness without it.
#[tokio::test]
async fn anthropic_typed_tools_off_the_anthropic_wire_are_a_400() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    for apis in [vec![("chat", "openai_chat", chat_url.as_str(), "")], vec![]] {
        let e = env(ALL_ROUTE, &apis, "");
        for stream in [false, true] {
            let (st, _, b) =
                e.h.post("/v1/messages", anthropic_typed_tools_request(stream))
                    .await;
            assert_unsupported(st, &body_json(&b), "Anthropic-only tools");
        }
        // The WebSearch sub-request's own shape: the server tool alone.
        let sub = json!({"model": MODEL, "max_tokens": 64,
            "messages": [{"role": "user", "content": "Perform a web search for: rust"}],
            "tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 8}]});
        let (st, _, b) = e.h.post("/v1/messages", sub).await;
        assert_unsupported(st, &body_json(&b), "Anthropic-only tools");
        assert_eq!(e.backend.calls("acp"), 0, "{apis:?}");
        assert_no_side_effects(&e);
        let rows = errors(&e.h);
        assert_eq!(rows.len(), 3, "{rows:?}");
        for r in &rows {
            assert_eq!(r.kind, "unsupported_input_modality", "{r:?}");
            assert_eq!(r.target, None, "{r:?}");
            assert_eq!(
                r.message, "no target of this route can take Anthropic-only tools",
                "{r:?}"
            );
        }
    }
    assert_eq!(chat.count(), 0);
}

/// T3 (A2): a declared `mcp_servers` (the MCP connector) is Anthropic wire
/// only too: a chat-only route answers the 400, and a passthrough
/// Anthropic provider after a chat one gets it as sent.
#[tokio::test]
async fn anthropic_mcp_servers_reach_the_anthropic_wire_only() {
    let servers = json!([{"type": "url", "url": "https://example.com/mcp", "name": "ex"}]);
    let sent = json!({"model": MODEL, "max_tokens": 64, "mcp_servers": servers,
        "messages": [{"role": "user", "content": "q"}]});
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let h = api_route(&[("chat", "openai_chat", &chat_url, "")]);
    let (st, _, b) = h.post("/v1/messages", sent.clone()).await;
    assert_unsupported(st, &body_json(&b), "Anthropic-only tools");
    assert_eq!(chat.count(), 0);
    let (inline_url, inline) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[
        ("chat", "openai_chat", &chat_url, ""),
        ("inline", "anthropic_messages", &inline_url, INLINE),
    ]);
    let (st, _, b) = h.post("/v1/messages", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!((chat.count(), inline.count()), (0, 1));
    assert_eq!(inline.last_body()["mcp_servers"], servers);
}

/// T4: a Claude Code HTTP OAuth account answering 5xx on a body that
/// declares `web_search_20250305` and holds web search history fails over
/// past the Responses provider listed first (which could take the history,
/// X5, but not the tool) to a passthrough Anthropic provider, verbatim.
#[tokio::test]
async fn claude_code_typed_tools_fail_over_to_the_anthropic_wire_only() {
    let (cc_url, cc) = mock(anthropic_reply(), usize::MAX).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = claude_code_then(
        &cc_url,
        &[
            ("resp", "openai_responses", &resp_url),
            ("anth", "anthropic_messages", &anth_url),
        ],
    );
    let mut sent = claude_code_web_search_history();
    sent["tools"] = anthropic_typed_tools();
    let (st, _, b) = h.post("/v1/messages", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert!(cc.count() >= 1, "Claude Code is tried first");
    assert_eq!(cc.last_body()["tools"], sent["tools"], "verbatim");
    assert_eq!((resp.count(), anth.count()), (0, 1));
    let up = anth.last_body();
    assert_eq!(up["messages"], sent["messages"], "verbatim");
    assert_eq!(up["tools"], sent["tools"], "verbatim");
}

/// T6: Anthropic-only content parts (web fetch history) and tool
/// definitions (`web_search_20250305`) on a route with no target on the
/// Anthropic wire: one 400 naming both, by the client's wire.
#[tokio::test]
async fn anthropic_items_and_tools_off_the_anthropic_wire_name_both() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let h = api_route(&[
        ("chat", "openai_chat", &chat_url, ""),
        ("resp", "openai_responses", &resp_url, ""),
    ]);
    let mut sent = claude_code_web_fetch_history();
    sent["tools"] = anthropic_typed_tools();
    for stream in [false, true] {
        sent["stream"] = json!(stream);
        let (st, _, b) = h.post("/v1/messages", sent.clone()).await;
        assert_unsupported(st, &body_json(&b), "Anthropic-only content parts and tools");
    }
    assert_eq!((chat.count(), resp.count()), (0, 0));
    // An Anthropic rebuild takes the tools but not the content: only the
    // content is named.
    let (inline_url, inline) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[
        ("chat", "openai_chat", &chat_url, ""),
        ("inline", "anthropic_messages", &inline_url, INLINE),
    ]);
    let (st, _, b) = h.post("/v1/messages", sent).await;
    assert_unsupported(st, &body_json(&b), "Anthropic-only content parts");
    assert_eq!((chat.count(), inline.count()), (0, 0));
}

/// A same-origin Anthropic rebuild (`inline_remote_images`) and client-side
/// tool search: a deferred tool (`defer_loading: true`) loads only when a
/// `tool_reference` naming it is in history, and the rebuild flattens the
/// `ToolSearch` `tool_result` to its text, which drops that reference. So
/// the rebuild sends the tool declared up front, each tool's own
/// `defer_loading` removed and every other key as sent; a passthrough
/// Anthropic provider gets the body verbatim, reference and
/// `defer_loading` included. Before, the rebuild sent `defer_loading:
/// true` with no reference to load it, so the discovered tool never
/// loaded.
#[tokio::test]
async fn an_anthropic_rebuild_declares_deferred_tools_up_front() {
    let deferred = json!({"name": "mcp__ex__fetch", "description": "Fetch a page.",
        "input_schema": {"type": "object", "properties": {"url": {"type": "string"}}},
        "defer_loading": true});
    let sent = json!({"model": MODEL, "max_tokens": 64,
        "messages": [
            {"role": "user", "content": "fetch example.com"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_1", "name": "ToolSearch",
                 "input": {"query": "fetch"}}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                    {"type": "tool_reference", "tool_name": "mcp__ex__fetch"}]}]}],
        "tools": [
            // `cache_control` goes on a tool that is not deferred:
            // Anthropic refuses the pair on one tool.
            {"name": "ToolSearch", "description": "Search for tools.",
             "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}},
             "cache_control": {"type": "ephemeral"}},
            deferred],
        "tool_choice": {"type": "auto"}});
    let (inline_url, inline) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[("inline", "anthropic_messages", &inline_url, INLINE)]);
    let (st, _, b) = h.post("/v1/messages", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(inline.count(), 1);
    let up = inline.last_body();
    // The rebuilt history holds no reference to load the tool by ...
    assert!(
        !up["messages"].to_string().contains("tool_reference"),
        "{up}"
    );
    // ... so the tool is declared, not deferred, its other keys as sent.
    let mut expected = sent["tools"].clone();
    expected[1].as_object_mut().unwrap().remove("defer_loading");
    assert_eq!(up["tools"], expected, "{up}");
    assert_eq!(up["tools"][1]["name"], "mcp__ex__fetch", "{up}");
    assert!(up["tools"][1].get("defer_loading").is_none(), "{up}");
    assert_eq!(up["tool_choice"], sent["tool_choice"], "{up}");

    // Passthrough: verbatim, the reference and `defer_loading` kept.
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[("anth", "anthropic_messages", &anth_url, "")]);
    let (st, _, b) = h.post("/v1/messages", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let up = anth.last_body();
    assert_eq!(up["tools"], sent["tools"], "{up}");
    assert_eq!(up["messages"], sent["messages"], "{up}");
}

/// A6 for an Anthropic client: tool definitions with no canonical form
/// (`web_search_20250305`) whose only taker on the Anthropic wire (a
/// passthrough Anthropic provider) is locked for now: a 503 that calls
/// them media, with the locked target's time as its `Retry-After`. The
/// chat provider and the Claude Code ACP harness are never tried.
#[tokio::test]
async fn anthropic_typed_tools_whose_taker_is_locked_are_a_media_503() {
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("anth", "anthropic_messages", &anth_url, ""),
        ],
        "",
    );
    let now = e.h.router.now();
    e.h.router.locks().observe_rejection(
        "api:anth",
        pill_router_core::routing::LockKind::Transient,
        now,
        now + chrono::Duration::seconds(30),
        "test lock",
    );
    for stream in [false, true] {
        let (st, hd, b) =
            e.h.post("/v1/messages", anthropic_typed_tools_request(stream))
                .await;
        let body = body_json(&b);
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(
            body["error"]["message"],
            format!(
                "no capacity for `{MODEL}` with this request's media: every target that can \
                 take it is exhausted or locked for now"
            ),
            "{body}"
        );
        let secs: u64 = hd
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("no Retry-After: {hd:?}"));
        assert!((1..=30).contains(&secs), "{secs}");
    }
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 2, "{rows:?}");
    for r in &rows {
        assert_eq!(
            r.message, "every target that can take this request's media is temporarily unavailable",
            "{r:?}"
        );
    }
    assert_eq!((chat.count(), anth.count()), (0, 0));
    assert_eq!(e.backend.calls("acp"), 0);
}

/// An Anthropic user turn holding a `container_upload` by file id.
fn container_upload_turn() -> Value {
    json!({"model": MODEL, "max_tokens": 64, "messages": [{"role": "user", "content": [
        {"type": "text", "text": "run the script"},
        {"type": "container_upload", "file_id": "file_011CNha8iCJcU1wXNR6q4V8w"}]}]})
}

/// F6 (W2-R4): a message-level `container_upload` with a string `file_id`
/// is pinned like any file id. On `[anth (no file_ids), anth-ids
/// (file_ids = true)]`, both passthrough, it reaches the second verbatim;
/// with the first alone (and the ACP harness) the 400 names the file
/// references, with no upstream call. Before, the passthrough provider
/// that never opted in to file ids got it.
#[tokio::test]
async fn a_container_upload_file_id_reaches_an_opted_in_provider_only() {
    let sent = container_upload_turn();
    let (plain_url, plain) = mock(anthropic_reply(), 0).await;
    let (ids_url, ids) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[
        ("anth", "anthropic_messages", &plain_url, ""),
        (
            "anth-ids",
            "anthropic_messages",
            &ids_url,
            "file_ids = true",
        ),
    ]);
    let (st, _, b) = h.post("/v1/messages", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!((plain.count(), ids.count()), (0, 1));
    assert_eq!(ids.last_body()["messages"], sent["messages"], "verbatim");

    let (plain_url, plain) = mock(anthropic_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[("anth", "anthropic_messages", &plain_url, "")],
        "",
    );
    for stream in [false, true] {
        let mut body = sent.clone();
        body["stream"] = json!(stream);
        let (st, _, b) = e.h.post("/v1/messages", body).await;
        assert_unsupported(st, &body_json(&b), "file references");
    }
    assert_eq!(plain.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
}

/// A chat body whose history holds a message of string role `role` off
/// the canonical list (legacy `function`, an unknown role).
fn chat_unknown_role(role: &str) -> Value {
    json!({"model": MODEL, "messages": [
        {"role": "user", "content": "what is 6 times 7?"},
        {"role": role, "name": "calc", "content": "42"},
        {"role": "user", "content": "thanks"}]})
}

/// F7: a chat message with a string role other than `system`,
/// `developer`, `user`, `assistant` or `tool` is passthrough only (`Chat-only
/// content parts`): a route of translations (an Anthropic provider and
/// the ACP harness) gets the 400 with no upstream call, and a passthrough
/// chat provider behind an Anthropic one gets the body verbatim. Before,
/// the translations served it, reading the message as the user's.
#[tokio::test]
async fn a_chat_message_with_an_unknown_role_reaches_passthrough_only() {
    for role in ["function", "critic"] {
        let sent = chat_unknown_role(role);
        let (anth_url, anth) = mock(anthropic_reply(), 0).await;
        let e = env(
            ALL_ROUTE,
            &[("anth", "anthropic_messages", &anth_url, "")],
            "",
        );
        for stream in [false, true] {
            let mut body = sent.clone();
            body["stream"] = json!(stream);
            let (st, _, b) = e.h.post("/v1/chat/completions", body).await;
            assert_unsupported(st, &body_json(&b), "Chat-only content parts");
        }
        assert_eq!(anth.count(), 0, "{role}");
        assert_eq!(e.backend.calls("acp"), 0, "{role}");
        assert_no_side_effects(&e);

        let (anth_url, anth) = mock(anthropic_reply(), 0).await;
        let (chat_url, chat) = mock(chat_reply(), 0).await;
        let h = api_route(&[
            ("anth", "anthropic_messages", &anth_url, ""),
            ("chat", "openai_chat", &chat_url, ""),
        ]);
        let (st, _, b) = h.post("/v1/chat/completions", sent.clone()).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert_eq!((anth.count(), chat.count()), (0, 1), "{role}");
        assert_eq!(chat.last_body()["messages"], sent["messages"], "verbatim");
    }
}

/// A Responses history whose `developer` message item carries its words
/// in a `text` of its own, with no `content`.
fn responses_message_with_own_text() -> Value {
    json!({"model": MODEL, "input": [
        {"role": "developer", "text": "Answer in French."},
        {"role": "user", "content": "hi"},
        {"type": "message", "role": "user", "text": "and briefly"}]})
}

/// Step 4 (P2): a Responses `input` message item with a non-blank `text`
/// of its own is passthrough only (`Responses-only input items`): a route
/// of translations (a chat provider and the ACP harness) gets the 400,
/// streamed or not, with no upstream call, and a passthrough Responses
/// provider behind a chat one gets the input verbatim. Before, the parse
/// read `content` only, so a translation was served with a blank system
/// and without "and briefly".
#[tokio::test]
async fn a_responses_message_item_with_its_own_text_reaches_passthrough_only() {
    let sent = responses_message_with_own_text();
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let e = env(ALL_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    for stream in [false, true] {
        let mut body = sent.clone();
        body["stream"] = json!(stream);
        let (st, _, b) = e.h.post("/v1/responses", body).await;
        assert_unsupported(st, &body_json(&b), "Responses-only input items");
    }
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);

    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let h = api_route(&[
        ("chat", "openai_chat", &chat_url, ""),
        ("resp", "openai_responses", &resp_url, ""),
    ]);
    let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!((chat.count(), resp.count()), (0, 1));
    assert_eq!(resp.last_body()["input"], sent["input"], "verbatim");
}

// ------------------------------------------------------ Chat tool definitions

/// Chat tools with no canonical form: a function tool with `strict`, a
/// `custom` grammar tool, and an `allowed_tools` choice over both.
fn chat_custom_tools() -> (Value, Value) {
    let tools = json!([
        {"type": "function", "function": {"name": "f", "strict": true,
         "parameters": {"type": "object", "properties": {}, "additionalProperties": false}}},
        {"type": "custom", "custom": {"name": "apply_patch", "description": "Apply a patch.",
         "format": {"type": "grammar", "grammar": {"syntax": "lark", "definition": "start: /.+/"}}}}
    ]);
    let choice = json!({"type": "allowed_tools", "allowed_tools": {"mode": "auto",
        "tools": [{"type": "custom", "custom": {"name": "apply_patch"}}]}});
    (tools, choice)
}

/// (c1) A chat request with a `custom` tool on a route of an Anthropic
/// provider, then a Responses one, then a chat one: both translations are
/// skipped (`media_unsupported`: no call, no lock, no row) and the chat
/// provider gets the body by passthrough, its `tools` and `tool_choice`
/// byte for byte. Before, the Anthropic provider served it with the
/// function tool alone (the parse drops the `custom` one).
#[tokio::test]
async fn chat_custom_tools_skip_translations_and_reach_a_chat_provider() {
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let h = api_route(&[
        ("anth", "anthropic_messages", &anth_url, ""),
        ("resp", "openai_responses", &resp_url, ""),
        ("chat", "openai_chat", &chat_url, ""),
    ]);
    let (tools, choice) = chat_custom_tools();
    let sent = json!({"model": MODEL, "tools": tools, "tool_choice": choice,
        "messages": [{"role": "user", "content": "patch it"}]});
    let (st, _, b) = h.post("/v1/chat/completions", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!((anth.count(), resp.count(), chat.count()), (0, 0, 1));
    let up = chat.last_body();
    assert_eq!(
        serde_json::to_string(&up["tools"]).unwrap(),
        serde_json::to_string(&tools).unwrap(),
        "{up}"
    );
    assert_eq!(up["tool_choice"], choice, "{up}");
    let now = h.router.now();
    assert!(h.router.locks().snapshot(now).is_empty());
    let named: Vec<_> = errors(&h)
        .into_iter()
        .filter(|r| r.target.is_some())
        .collect();
    assert!(named.is_empty(), "{named:?}");
}

/// (c2) A chat provider whose rewrite rebuilds the body
/// (`inline_remote_images`) takes them too, past an Anthropic provider
/// listed first: its upstream body has the remote image inlined and the
/// client's `tools` (a function's `strict`, a `custom` tool) and
/// `tool_choice` byte for byte, and its `web_search_options` as sent.
/// Before, the Anthropic provider served it; alone, the rebuild sent the
/// builder's function tool only and the choice widened to `auto`.
#[tokio::test]
async fn a_chat_rebuild_inlines_images_and_keeps_the_clients_tools() {
    let (files, gets) = file_server().await;
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let (inline_url, inline) = mock(chat_reply(), 0).await;
    let h = api_route(&[
        ("anth", "anthropic_messages", &anth_url, ""),
        ("inline", "openai_chat", &inline_url, INLINE),
    ]);
    let (tools, choice) = chat_custom_tools();
    let sent = json!({"model": MODEL, "tools": tools, "tool_choice": choice,
        "web_search_options": {"search_context_size": "low"},
        "messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": format!("{files}/big.png")}},
            {"type": "text", "text": "describe"}]}]});
    let (st, _, b) = h.post("/v1/chat/completions", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(anth.count(), 0);
    assert_eq!(inline.count(), 1);
    assert_eq!(gets.load(Ordering::SeqCst), 1);
    let up = inline.last_body();
    let image = up["messages"][0]["content"][0]["image_url"]["url"]
        .as_str()
        .unwrap_or_default();
    assert!(image.starts_with("data:image/png;base64,"), "{up}");
    assert_eq!(
        serde_json::to_string(&up["tools"]).unwrap(),
        serde_json::to_string(&tools).unwrap(),
        "{up}"
    );
    assert_eq!(up["tool_choice"], choice, "{up}");
    assert_eq!(up["web_search_options"], sent["web_search_options"], "{up}");
}

/// (c3) Chat tool definitions with no canonical form on a route with no
/// target on the chat wire (a Claude Code ACP harness, an Anthropic and a
/// Responses provider): a 400 naming `Chat-only tools`, streamed or not,
/// for each trigger (a `custom` tool, an `allowed_tools` choice over
/// function tools, the legacy `functions` and `function_call`, a
/// `web_search_options`), with an error row and no upstream call. With a
/// content part with no canonical form too, one noun names both. Before,
/// each was served with the tools dropped.
#[tokio::test]
async fn chat_custom_tools_off_the_chat_wire_are_a_400() {
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let e = env(
        ALL_ROUTE,
        &[
            ("anth", "anthropic_messages", &anth_url, ""),
            ("resp", "openai_responses", &resp_url, ""),
        ],
        "",
    );
    let (tools, choice) = chat_custom_tools();
    let msgs = json!([{"role": "user", "content": "q"}]);
    let func = json!([{"type": "function", "function": {"name": "f"}}]);
    let mut bodies = vec![];
    for stream in [false, true] {
        bodies.push(json!({"model": MODEL, "stream": stream, "messages": msgs,
            "tools": tools, "tool_choice": choice}));
    }
    bodies.extend([
        json!({"model": MODEL, "messages": msgs, "tools": func,
            "tool_choice": {"type": "allowed_tools", "allowed_tools": {"mode": "required",
                "tools": [{"type": "function", "function": {"name": "f"}}]}}}),
        json!({"model": MODEL, "messages": msgs,
            "functions": [{"name": "f", "parameters": {"type": "object"}}]}),
        json!({"model": MODEL, "messages": msgs, "function_call": {"name": "f"}}),
        json!({"model": MODEL, "messages": msgs, "web_search_options": {}}),
    ]);
    let n = bodies.len();
    for sent in bodies {
        let (st, _, b) = e.h.post("/v1/chat/completions", sent).await;
        assert_unsupported(st, &body_json(&b), "Chat-only tools");
    }
    // Both marks: one noun.
    let mut both = chat_unknown_user_part();
    both["tools"] = tools;
    let (st, _, b) = e.h.post("/v1/chat/completions", both).await;
    assert_unsupported(st, &body_json(&b), "Chat-only content parts and tools");
    assert_eq!((anth.count(), resp.count()), (0, 0));
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
    let rows = errors(&e.h);
    assert_eq!(rows.len(), n + 1, "{rows:?}");
    for r in &rows[..n] {
        assert_eq!(r.kind, "unsupported_input_modality", "{r:?}");
        assert_eq!(r.target, None, "{r:?}");
        assert_eq!(
            r.message, "no target of this route can take Chat-only tools",
            "{r:?}"
        );
    }
}

/// (c4) Regression: a chat request with canonical function tools and a
/// named function choice still translates (here past no chat target):
/// the Anthropic provider gets them as client tools and a `tool` choice,
/// the Responses provider as function tools and a function choice.
#[tokio::test]
async fn chat_function_tools_still_translate() {
    let sent = json!({"model": MODEL, "messages": [{"role": "user", "content": "q"}],
        "tools": [{"type": "function", "function": {"name": "f", "description": "d",
            "parameters": {"type": "object", "properties": {"x": {"type": "string"}}}}},
            {"function": {"name": "g"}}],
        "tool_choice": {"type": "function", "function": {"name": "f"}},
        "functions": [], "function_call": "auto"});
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[("anth", "anthropic_messages", &anth_url, "")]);
    let (st, _, b) = h.post("/v1/chat/completions", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let up = anth.last_body();
    let tools = up["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2, "{up}");
    assert_eq!(tools[0]["name"], "f", "{up}");
    assert_eq!(tools[0]["description"], "d", "{up}");
    assert_eq!(
        tools[0]["input_schema"],
        json!({"type": "object", "properties": {"x": {"type": "string"}}}),
        "{up}"
    );
    assert_eq!(tools[1]["name"], "g", "{up}");
    assert!(tools.iter().all(|t| t.get("type").is_none()), "{up}");
    assert_eq!(
        up["tool_choice"],
        json!({"type": "tool", "name": "f"}),
        "{up}"
    );
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let h = api_route(&[("resp", "openai_responses", &resp_url, "")]);
    let (st, _, b) = h.post("/v1/chat/completions", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let up = resp.last_body();
    let names: Vec<_> = up["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["type"].clone(), t["name"].clone()))
        .collect();
    assert_eq!(
        names,
        [
            (json!("function"), json!("f")),
            (json!("function"), json!("g"))
        ],
        "{up}"
    );
    assert_eq!(
        up["tool_choice"],
        json!({"type": "function", "name": "f"}),
        "{up}"
    );
}

// ------------------------------------------------- One tool call per turn

/// An Anthropic client asking for one tool call per turn
/// (`tool_choice.disable_parallel_tool_use: true`) on a route of a
/// Responses provider: the translated body carries
/// `parallel_tool_calls: false` beside the forced tool. Before, the flag
/// was dropped, so the model could call several tools at once.
#[tokio::test]
async fn anthropic_one_call_per_turn_reaches_a_responses_provider() {
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let h = api_route(&[("resp", "openai_responses", &resp_url, "")]);
    let sent = json!({"model": MODEL, "max_tokens": 64,
        "messages": [{"role": "user", "content": "q"}],
        "tools": [{"name": "f", "description": "d", "input_schema": {"type": "object"}}],
        "tool_choice": {"type": "tool", "name": "f", "disable_parallel_tool_use": true}});
    let (st, _, b) = h.post("/v1/messages", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(resp.count(), 1);
    let up = resp.last_body();
    assert_eq!(up["parallel_tool_calls"], json!(false), "{up}");
    assert_eq!(
        up["tool_choice"],
        json!({"type": "function", "name": "f"}),
        "{up}"
    );
}

/// A chat client sending `parallel_tool_calls: false` on a route of an
/// Anthropic provider: the translated `tool_choice` carries
/// `disable_parallel_tool_use: true` (an `auto` one, as the client sent no
/// choice). Before, the setting sat in `extra` and never crossed.
#[tokio::test]
async fn chat_one_call_per_turn_reaches_an_anthropic_provider() {
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[("anth", "anthropic_messages", &anth_url, "")]);
    let sent = json!({"model": MODEL,
        "messages": [{"role": "user", "content": "q"}],
        "tools": [{"type": "function", "function": {"name": "f", "description": "d",
            "parameters": {"type": "object"}}}],
        "parallel_tool_calls": false});
    let (st, _, b) = h.post("/v1/chat/completions", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(anth.count(), 1);
    let up = anth.last_body();
    assert_eq!(
        up["tool_choice"],
        json!({"type": "auto", "disable_parallel_tool_use": true}),
        "{up}"
    );
    assert!(up.get("parallel_tool_calls").is_none(), "{up}");
}

// ------------------------------------------------- Default-deny siblings

/// G1: a Responses message item whose `role` is a string off the list
/// (`tool`) is passthrough only: a route with only a chat target answers
/// 400 `Responses-only input items` with no upstream call, streamed or
/// not, and a passthrough Responses provider behind the chat one gets the
/// input verbatim. Before, the chat target was served the item as the
/// user's.
#[tokio::test]
async fn a_responses_message_with_an_off_list_role_reaches_passthrough_only() {
    let sent = json!({"model": MODEL, "input": [
        {"role": "user", "content": "q"},
        {"type": "message", "role": "tool", "content": "hi"}]});
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let h = api_route(&[("chat", "openai_chat", &chat_url, "")]);
    for stream in [false, true] {
        let mut body = sent.clone();
        body["stream"] = json!(stream);
        let (st, _, b) = h.post("/v1/responses", body).await;
        assert_unsupported(st, &body_json(&b), "Responses-only input items");
    }
    assert_eq!(chat.count(), 0);

    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let (resp_url, resp) = mock(responses_reply(), 0).await;
    let h = api_route(&[
        ("chat", "openai_chat", &chat_url, ""),
        ("resp", "openai_responses", &resp_url, ""),
    ]);
    let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!((chat.count(), resp.count()), (0, 1));
    assert_eq!(resp.last_body()["input"], sent["input"], "verbatim");
}

/// G1: an Anthropic message whose `role` is a string off the list
/// (`system`) is passthrough only: a route with only a chat target answers
/// 400 `Anthropic-only content parts` with no upstream call.
#[tokio::test]
async fn an_anthropic_message_with_an_off_list_role_reaches_passthrough_only() {
    let sent = json!({"model": MODEL, "max_tokens": 64, "messages": [
        {"role": "system", "content": "Answer in French."},
        {"role": "user", "content": "q"}]});
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let h = api_route(&[("chat", "openai_chat", &chat_url, "")]);
    for stream in [false, true] {
        let mut body = sent.clone();
        body["stream"] = json!(stream);
        let (st, _, b) = h.post("/v1/messages", body).await;
        assert_unsupported(st, &body_json(&b), "Anthropic-only content parts");
    }
    assert_eq!(chat.count(), 0);
}

/// G2: a chat message with a non-blank `text` of its own is passthrough
/// only: a route with only an Anthropic target answers 400 `Chat-only
/// content parts` with no upstream call. Before, the words were lost.
#[tokio::test]
async fn a_chat_message_with_its_own_text_reaches_passthrough_only() {
    let sent = json!({"model": MODEL, "messages": [
        {"role": "user", "content": "q"},
        {"role": "user", "text": "and briefly"}]});
    let (anth_url, anth) = mock(anthropic_reply(), 0).await;
    let h = api_route(&[("anth", "anthropic_messages", &anth_url, "")]);
    for stream in [false, true] {
        let mut body = sent.clone();
        body["stream"] = json!(stream);
        let (st, _, b) = h.post("/v1/chat/completions", body).await;
        assert_unsupported(st, &body_json(&b), "Chat-only content parts");
    }
    assert_eq!(anth.count(), 0);
}

/// N1: a Responses function `tool_choice` holding both `name` (`f`, what
/// the Responses wire forces) and `function.name` (`g`, what the parser
/// reads first) is Responses wire only: a route with only a chat target
/// answers 400 `Responses-only tools` with no upstream call. Before, the
/// chat target was sent a choice forcing `g`.
#[tokio::test]
async fn a_responses_tool_choice_with_both_names_is_a_400_off_the_wire() {
    let sent = json!({"model": MODEL, "input": "q",
        "tools": [
            {"type": "function", "name": "f", "parameters": {"type": "object"}},
            {"type": "function", "name": "g", "parameters": {"type": "object"}}],
        "tool_choice": {"type": "function", "name": "f", "function": {"name": "g"}}});
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let h = api_route(&[("chat", "openai_chat", &chat_url, "")]);
    let (st, _, b) = h.post("/v1/responses", sent).await;
    assert_unsupported(st, &body_json(&b), "Responses-only tools");
    assert_eq!(chat.count(), 0);
}

/// G6: a type-less part and a bare string in a Responses user message's
/// `content` reach a chat target as text, both words, in order. Before,
/// the parser dropped them.
#[tokio::test]
async fn responses_typeless_text_parts_reach_a_chat_target() {
    let sent = json!({"model": MODEL, "input": [
        {"role": "user", "content": [{"text": "hi"}, "there"]}]});
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let h = api_route(&[("chat", "openai_chat", &chat_url, "")]);
    let (st, _, b) = h.post("/v1/responses", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let up = chat.last_body();
    let user = up["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "user")
        .cloned()
        .unwrap_or_else(|| panic!("no user message: {up}"));
    let words: Vec<&str> = user["content"]
        .as_array()
        .unwrap_or_else(|| panic!("{up}"))
        .iter()
        .filter_map(|p| p["text"].as_str())
        .collect();
    assert_eq!(words, ["hi", "there"], "{up}");
}

/// G8: a bare top-level `input_image` item reaches a chat target's
/// `image_url`, in place. Before, the parser dropped it, so a target
/// picked for its image support was served without the image.
#[tokio::test]
async fn a_bare_input_image_item_reaches_a_chat_target() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAE=";
    let sent = json!({"model": MODEL, "input": [
        {"type": "input_text", "text": "what is this?"},
        {"type": "input_image", "image_url": format!("data:image/png;base64,{png}")}]});
    let (chat_url, chat) = mock(chat_reply(), 0).await;
    let h = api_route(&[("chat", "openai_chat", &chat_url, "")]);
    let (st, _, b) = h.post("/v1/responses", sent).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let up = chat.last_body();
    let content = &up["messages"][0]["content"];
    assert_eq!(up["messages"][0]["role"], "user", "{up}");
    assert_eq!(content[0]["text"], "what is this?", "{up}");
    assert_eq!(content[1]["type"], "image_url", "{up}");
    assert_eq!(
        content[1]["image_url"]["url"],
        format!("data:image/png;base64,{png}"),
        "{up}"
    );
}
