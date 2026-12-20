//! Media-aware routing (W1): a request carrying non-image media (PDF, audio,
//! video, files) reaches only targets verified to take it (config, deny by
//! default) that get it intact from the client's wire (same-dialect
//! passthrough). Every other target is skipped as `media_unsupported` with
//! no lock, breaker, error row, health or affinity effect; when every
//! candidate is skipped so, the client gets a 400
//! `unsupported_input_modality`. Never a silent drop. Too much inline media
//! (or too large a body) is a dialect-shaped JSON 413 `input_too_large`.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use chrono::{Duration, Utc};
use common::*;
use futures::StreamExt;
use parking_lot::Mutex;
use pill_router_core::routing::LockKind;
use pill_router_core::usage::ErrorEvent;
use pill_router_core::{AccountConfig, ManualClock};
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ExecContext, ExecError, StreamEvent, SubscriptionBackend,
};
use serde_json::{Value, json};
use std::sync::Arc;

const MODEL: &str = "claude-media-5";
const SESSION_HEADER: &str = "x-claude-code-session-id";
/// A tiny base64 "PDF" (its bytes are never looked at in W1).
const PDF_B64: &str = "JVBERi0xLjQKJcfsj6IKMSAwIG9iago8PD4+CmVuZG9iagp0cmFpbGVyCjw8Pj4KJSVFT0YK";

/// A harness backend that answers every turn with text and counts calls.
#[derive(Default)]
struct Harnesses {
    calls: Mutex<Vec<String>>,
    /// The parts of each request it got, for "never dropped" checks.
    requests: Mutex<Vec<CanonicalRequest>>,
}

impl Harnesses {
    fn calls(&self, account: &str) -> usize {
        self.calls.lock().iter().filter(|a| *a == account).count()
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
        self.calls.lock().push(account.id.clone());
        self.requests.lock().push(req.clone());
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

fn anthropic_reply() -> Value {
    json!({
        "id": "msg_ok", "type": "message", "role": "assistant", "model": MODEL,
        "content": [{"type": "text", "text": "api"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 3, "output_tokens": 2}
    })
}

/// A mock Anthropic `/v1/messages`: JSON, or SSE whatever the client asked
/// when `always_sse`.
async fn anthropic_mock(always_sse: bool) -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    if always_sse {
                        sse(anthropic_text_sse("api"))
                    } else {
                        json_resp(200, anthropic_reply())
                    }
                }
            }
        }),
    );
    (spawn(app).await, rec)
}

/// A mock OpenAI Chat `/chat/completions`.
async fn chat_mock() -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/chat/completions",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    json_resp(
                        200,
                        json!({
                            "id": "c1", "object": "chat.completion", "model": MODEL,
                            "choices": [{"index": 0, "finish_reason": "stop",
                                "message": {"role": "assistant", "content": "chat"}}],
                            "usage": {"prompt_tokens": 3, "completion_tokens": 2}
                        }),
                    )
                }
            }
        }),
    );
    (spawn(app).await, rec)
}

struct Env {
    h: Harness,
    clock: ManualClock,
    backend: Arc<Harnesses>,
}

/// One ACP-only Claude Code account `acp` in a first tier, then the API
/// providers `apis` (`(id, dialect, base_url, extra TOML)`) in a second,
/// for [`MODEL`] with the route-wide `input_modalities` line `route_line`.
fn env(route_line: &str, apis: &[(&str, &str, &str, &str)], server: &str) -> Env {
    let mut toml = format!("{server}\n[[accounts]]\nid = \"acp\"\nprovider = \"claude_code\"\n");
    for (id, dialect, url, extra) in apis {
        toml.push_str(&format!(
            "\n[[api_providers]]\nid = \"{id}\"\ndialect = \"{dialect}\"\nbase_url = \"{url}\"\n{extra}\n"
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
            clock: Some(Arc::new(clock.clone())),
            backend: Some(backend.clone()),
        },
    );
    Env { h, clock, backend }
}

const PDF_ROUTE: &str = r#"input_modalities = ["text", "image", "pdf"]"#;

fn pdf_message() -> Value {
    json!({
        "model": MODEL,
        "max_tokens": 64,
        "messages": [{"role": "user", "content": [
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": PDF_B64}},
            {"type": "text", "text": "summarize"}
        ]}]
    })
}

fn text_message() -> Value {
    json!({"model": MODEL, "max_tokens": 64,
           "messages": [{"role": "user", "content": "hi"}]})
}

fn errors(h: &Harness) -> Vec<ErrorEvent> {
    let mut rows = h.db.recent_errors(100).unwrap();
    rows.reverse();
    rows
}

fn body_json(b: &Bytes) -> Value {
    serde_json::from_slice(b).unwrap_or(Value::Null)
}

fn assert_unsupported_modality(st: StatusCode, body: &Value, modality: &str) {
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
    assert_eq!(
        body["error"]["code"], "unsupported_input_modality",
        "{body}"
    );
    assert_eq!(
        body["error"]["message"],
        format!("model {MODEL} cannot take {modality} input on this route"),
        "{body}"
    );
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

#[tokio::test]
async fn a_pdf_passes_through_verbatim_to_a_verified_anthropic_api() {
    let (url, rec) = anthropic_mock(false).await;
    let e = env(PDF_ROUTE, &[("anth", "anthropic_messages", &url, "")], "");
    let sent = pdf_message();
    let (st, _, b) = e.h.post("/v1/messages", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(body_json(&b)["content"][0]["text"], "api");
    // The harness never saw it: it would have dropped the document.
    assert_eq!(e.backend.calls("acp"), 0);
    assert_eq!(rec.count(), 1);
    assert_eq!(
        rec.last_body()["messages"],
        sent["messages"],
        "forwarded verbatim"
    );
    assert_no_side_effects(&e);
    assert!(errors(&e.h).is_empty(), "{:?}", errors(&e.h));
}

#[tokio::test]
async fn the_same_pdf_never_reaches_a_chat_target_and_is_never_dropped() {
    let (chat_url, chat) = chat_mock().await;
    let (anth_url, anth) = anthropic_mock(false).await;
    // The chat provider comes first: a translation would drop the PDF.
    let e = env(
        PDF_ROUTE,
        &[
            ("chat", "openai_chat", &chat_url, ""),
            ("anth", "anthropic_messages", &anth_url, ""),
        ],
        "",
    );
    let (st, _, b) = e.h.post("/v1/messages", pdf_message()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(chat.count(), 0, "skipped, never sent a translated body");
    assert_eq!(anth.count(), 1);
    assert_no_side_effects(&e);

    // With only the chat provider left, nothing can take it: a 400.
    let e = env(PDF_ROUTE, &[("chat", "openai_chat", &chat_url, "")], "");
    let (st, _, b) = e.h.post("/v1/messages", pdf_message()).await;
    let body = body_json(&b);
    assert_unsupported_modality(st, &body, "pdf");
    assert_eq!(chat.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
    // One local row for the 400 itself, naming no target.
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, "unsupported_input_modality");
    assert_eq!(rows[0].status, Some(400));
}

#[tokio::test]
async fn every_candidate_skipped_for_media_is_a_400_on_every_wire() {
    let (url, rec) = anthropic_mock(false).await;
    // Verified nowhere (no input_modalities): deny by default, even on the
    // passthrough target.
    let e = env("", &[("anth", "anthropic_messages", &url, "")], "");
    let (st, _, b) = e.h.post("/v1/messages", pdf_message()).await;
    let body = body_json(&b);
    assert_unsupported_modality(st, &body, "pdf");
    assert_eq!(body["type"], "error", "Anthropic error envelope: {body}");
    assert_eq!(rec.count(), 0);

    // Chat audio and Responses video on the same route.
    let audio = json!({"model": MODEL, "messages": [{"role": "user", "content": [
        {"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}
    ]}]});
    let (st, _, b) = e.h.post("/v1/chat/completions", audio).await;
    assert_unsupported_modality(st, &body_json(&b), "audio");
    let file = json!({"model": MODEL, "input": [{"role": "user", "content": [
        {"type": "input_file", "filename": "clip.mp4", "file_url": "https://example.invalid/clip.mp4"}
    ]}]});
    let (st, _, b) = e.h.post("/v1/responses", file).await;
    assert_unsupported_modality(st, &body_json(&b), "video");
    assert_eq!(rec.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
    assert_no_side_effects(&e);
}

#[tokio::test]
async fn images_keep_their_legacy_behaviour_unless_the_config_leaves_them_out() {
    let image = json!({"model": MODEL, "max_tokens": 16, "messages": [{"role": "user", "content": [
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}},
        {"type": "text", "text": "what is this"}
    ]}]});
    // No config: images reach the harness as before.
    let e = env("", &[], "");
    let (st, _, b) = e.h.post("/v1/messages", image.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(e.backend.calls("acp"), 1);

    // A route listing modalities without `image` refuses them.
    let e = env(r#"input_modalities = ["text"]"#, &[], "");
    let (st, _, b) = e.h.post("/v1/messages", image).await;
    assert_unsupported_modality(st, &body_json(&b), "image");
    assert_eq!(e.backend.calls("acp"), 0);
    // Text still serves.
    let (st, _, _) = e.h.post("/v1/messages", text_message()).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn warm_affinity_never_overrides_a_media_skip_and_the_binding_stays() {
    let (url, rec) = anthropic_mock(false).await;
    let e = env(PDF_ROUTE, &[("anth", "anthropic_messages", &url, "")], "");
    let session = [(SESSION_HEADER, "sess-media-1")];
    // A text turn binds the session to the harness account.
    let (st, _, _) =
        e.h.post_with("/v1/messages", text_message(), &session)
            .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e.backend.calls("acp"), 1);
    // The PDF turn skips the warm sticky account (no wait, no lock) and is
    // served by the API provider.
    let (st, _, b) = e.h.post_with("/v1/messages", pdf_message(), &session).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(
        e.backend.calls("acp"),
        1,
        "the sticky harness never saw the PDF"
    );
    assert_eq!(rec.count(), 1);
    assert_no_side_effects(&e);
    // The binding stayed: the next text turn is back on the harness.
    let (st, _, _) =
        e.h.post_with("/v1/messages", text_message(), &session)
            .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e.backend.calls("acp"), 2);
    assert_eq!(rec.count(), 1);
}

#[tokio::test]
async fn a_same_dialect_provider_that_rewrites_the_body_is_skipped() {
    // `inline_remote_images` re-encodes the request through translation,
    // which would drop the PDF.
    let (url, rec) = anthropic_mock(false).await;
    let e = env(
        PDF_ROUTE,
        &[(
            "anth",
            "anthropic_messages",
            &url,
            "transforms = { inline_remote_images = true }",
        )],
        "",
    );
    let (st, _, b) = e.h.post("/v1/messages", pdf_message()).await;
    assert_unsupported_modality(st, &body_json(&b), "pdf");
    assert_eq!(rec.count(), 0);
    assert_no_side_effects(&e);
}

#[tokio::test]
async fn a_response_side_translation_still_forwards_the_media_verbatim() {
    // A non-streaming client and an upstream that streams anyway: the
    // reply is translated (assembled), the request body was not.
    let (url, rec) = anthropic_mock(true).await;
    let e = env(PDF_ROUTE, &[("anth", "anthropic_messages", &url, "")], "");
    let sent = pdf_message();
    let (st, _, b) = e.h.post("/v1/messages", sent.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(body_json(&b)["content"][0]["text"], "api");
    assert_eq!(rec.count(), 1);
    assert_eq!(rec.last_body()["messages"], sent["messages"]);
}

fn hint_secs(h: &HeaderMap) -> Option<u64> {
    h.get(header::RETRY_AFTER)
        .map(|v| v.to_str().unwrap().parse().unwrap())
}

fn lock(e: &Env, key: &str, secs: i64) {
    let now = e.h.router.now();
    e.h.router.locks().observe_rejection(
        key,
        LockKind::Transient,
        now,
        now + Duration::seconds(secs),
        "test lock",
    );
}

#[tokio::test]
async fn retry_after_never_counts_media_skipped_targets() {
    let (url, rec) = anthropic_mock(false).await;
    let e = env(PDF_ROUTE, &[("anth", "anthropic_messages", &url, "")], "");
    // The harness account frees up in 5s, the API provider in 30s.
    lock(&e, "acct:acp", 5);
    lock(&e, "api:anth", 30);
    let (st, hd, b) = e.h.post("/v1/messages", text_message()).await;
    assert_eq!(
        st,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        String::from_utf8_lossy(&b)
    );
    assert_eq!(hint_secs(&hd), Some(5), "text: the earliest target");
    let (st, hd, b) = e.h.post("/v1/messages", pdf_message()).await;
    assert_eq!(
        st,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        String::from_utf8_lossy(&b)
    );
    assert_eq!(
        hint_secs(&hd),
        Some(30),
        "PDF: only the target that can take it"
    );
    assert_eq!(rec.count(), 0);

    // The harness account back in service: it is skipped for the PDF, and
    // the answer is still the API provider's time, not a 400.
    e.clock.advance(Duration::seconds(6));
    let (st, hd, b) = e.h.post("/v1/messages", pdf_message()).await;
    assert_eq!(
        st,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        String::from_utf8_lossy(&b)
    );
    assert_eq!(hint_secs(&hd), Some(24));
    assert_eq!(e.backend.calls("acp"), 0);

    // Once the provider is back, it serves.
    e.clock.advance(Duration::seconds(25));
    let (st, _, _) = e.h.post("/v1/messages", pdf_message()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rec.count(), 1);
}

#[tokio::test]
async fn a_plan_with_only_media_incapable_targets_is_a_400_not_a_503() {
    let e = env(PDF_ROUTE, &[], "");
    lock(&e, "acct:acp", 30);
    let (st, _, b) = e.h.post("/v1/messages", pdf_message()).await;
    assert_unsupported_modality(st, &body_json(&b), "pdf");
}

#[tokio::test]
async fn too_much_inline_media_is_a_413_naming_the_limit() {
    let (url, rec) = anthropic_mock(false).await;
    let e = env(PDF_ROUTE, &[("anth", "anthropic_messages", &url, "")], "");
    // A reload lowered the body limit: the data plane keeps the one it
    // started with, the inline cap follows the live config (3 KiB here).
    e.h.state
        .config
        .update(|c| {
            c.server.max_body_bytes = 4096;
            Ok(())
        })
        .unwrap();
    let big = "A".repeat(8 * 1024);
    let mut sent = pdf_message();
    sent["messages"][0]["content"][0]["source"]["data"] = json!(big);
    let (st, _, b) = e.h.post("/v1/messages", sent).await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "request_too_large");
    assert_eq!(body["error"]["code"], "input_too_large");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("MiB limit"),
        "{body}"
    );
    assert_eq!(rec.count(), 0);
    assert_eq!(e.backend.calls("acp"), 0);
}

#[tokio::test]
async fn the_body_limit_answers_the_same_json_413_per_dialect() {
    let e = env("", &[], "[server]\nmax_body_bytes = 2048\n");
    let pad = "x".repeat(4096);
    let msg = json!({"model": MODEL, "max_tokens": 8,
                     "messages": [{"role": "user", "content": pad}]});
    let (st, hd, b) = e.h.post("/v1/messages", msg).await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert!(
        hd.get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["code"], "input_too_large");
    let chat = json!({"model": MODEL, "messages": [{"role": "user", "content": pad}]});
    let (st, _, b) = e.h.post("/v1/chat/completions", chat).await;
    let body = body_json(&b);
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "input_too_large");
    assert!(
        body["error"]["message"].as_str().unwrap().contains("MiB"),
        "{body}"
    );
    assert_eq!(e.backend.calls("acp"), 0);
}
