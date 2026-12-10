//! Failures after commit: a stream cut short (no stop event), a body error or
//! an in-band error event mid-stream reaches the client as a dialect-native
//! error (never a clean stop), and penalizes the target like a rejection
//! before commit (error event, lock, breaker strike, sticky unbind). A client
//! that hangs up mid-stream is no verdict on the target.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request};
use axum::response::Response;
use axum::routing::post;
use chrono::{Duration, Utc};
use common::*;
use futures::StreamExt;
use http_body_util::BodyExt;
use pill_router_core::routing::{LockKind, TRANSIENT_ESCALATED_LOCK_SECS};
use pill_router_core::{AccountConfig, ManualClock};
use pill_router_proxy::{
    BreakerState, CanonicalRequest, CanonicalStream, ErrorKind, ExecContext, ExecError,
    StreamEvent, SubscriptionBackend,
};
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

const OPUS: &str = "claude-opus-5-5";
const GPT: &str = "gpt-6-astra";
const SESSION: &str = "sess-mid-stream";
const TRUNCATED: &str = "upstream stream ended before completion";

/// How a scripted upstream body ends after its frames.
#[derive(Clone, Copy)]
enum End {
    /// Clean EOF (no terminal event in the frames: a truncated stream).
    Eof,
    /// A transport error mid-body.
    Error,
    /// Never another byte.
    Stall,
}

fn body_of(frames: String, end: End) -> Response {
    let head =
        futures::stream::once(async move { Ok::<Bytes, std::io::Error>(Bytes::from(frames)) });
    let s = match end {
        End::Eof => head.boxed(),
        End::Error => head
            .chain(futures::stream::once(async {
                // Let the frames reach the client first: an error polled
                // right behind them aborts the connection before they flush.
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                Err(std::io::Error::other("connection reset mid-body"))
            }))
            .boxed(),
        End::Stall => head.chain(futures::stream::pending()).boxed(),
    };
    let mut r = Response::new(Body::from_stream(s));
    r.headers_mut()
        .insert("content-type", "text/event-stream".parse().unwrap());
    r
}

/// An upstream answering `path` with `frames` and then ending as `end`.
async fn scripted(path: &str, rec: Recorder, frames: String, end: End) -> String {
    spawn(Router::new().route(
        path,
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            let frames = frames.clone();
            async move {
                rec.record(&h, &b);
                body_of(frames, end)
            }
        }),
    ))
    .await
}

/// Anthropic frames up to one text delta: no `message_delta`/`message_stop`.
fn anthropic_partial() -> String {
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"claude-opus-5-5\",\"usage\":{\"input_tokens\":3}}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"half\"}}\n\n"
        .to_string()
}

/// OpenAI chat frames with one content delta: no `finish_reason`, no `[DONE]`.
fn chat_partial(model: &str) -> String {
    format!(
        "data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"{model}\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"half\"}}}}]}}\n\n"
    )
}

/// OpenAI Responses frames with one text delta: no `response.completed`.
fn responses_partial() -> String {
    format!(
        "event: response.created\ndata: {}\n\nevent: response.output_text.delta\ndata: {}\n\n",
        json!({"type": "response.created", "sequence_number": 0,
            "response": {"id": "resp_1", "model": GPT, "output": []}}),
        json!({"type": "response.output_text.delta", "sequence_number": 1,
            "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "half"}),
    )
}

/// Two API tiers for `model`: `a` (the broken one) first, then `b`.
fn two_tiers(dialect: &str, model: &str, a: &str, b: &str, breaker: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "a"
        dialect = "{dialect}"
        base_url = "{a}"
        timeout_secs = 30
        {breaker}
        [[api_providers]]
        id = "b"
        dialect = "{dialect}"
        base_url = "{b}"
        [[models]]
        model = "{model}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["a"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["b"] }}
        "#
    )
}

fn bound(h: &Harness, model: &str) -> Option<String> {
    h.router
        .affinity()
        .peek(model, SESSION, h.router.now(), Duration::hours(1))
}

fn has_error(h: &Harness, target: &str, kind: &str) -> bool {
    h.db.recent_errors(50)
        .unwrap()
        .iter()
        .any(|e| e.target.as_deref() == Some(target) && e.kind == kind)
}

fn transient_lock(h: &Harness, key: &str) -> bool {
    h.router
        .locks()
        .get(key, h.router.now())
        .is_some_and(|l| l.kind == LockKind::Transient)
}

fn text(body: &[u8]) -> String {
    String::from_utf8_lossy(body).into_owned()
}

/// Assert `body` carries no clean completion in any client dialect.
fn assert_no_clean_stop(body: &str) {
    for marker in [
        "message_stop",
        "[DONE]",
        "response.completed",
        "\"finish_reason\":\"stop\"",
        "end_turn",
    ] {
        assert!(!body.contains(marker), "unexpected {marker} in {body}");
    }
}

/// The broken target `a` was penalized, its session binding dropped, and the
/// session's next turn is served by `b` (and bound there).
async fn assert_penalized_then_fails_over(
    h: &Harness,
    path: &str,
    req: Value,
    model: &str,
    upstream_model: &str,
    kind: &str,
    rb: &Recorder,
) {
    assert!(has_error(h, "api:a", kind), "{:?}", h.db.recent_errors(10));
    assert!(transient_lock(h, &format!("api:a:{upstream_model}")));
    assert_eq!(
        h.router
            .locks()
            .transient_streak(&format!("api:a:{upstream_model}")),
        1
    );
    assert_eq!(
        bound(h, model),
        None,
        "sticky binding to the failing target"
    );
    let before = rb.count();
    let (s, _, body) = h.post_with(path, req, &[("x-session-id", SESSION)]).await;
    assert_eq!(s, 200, "{}", text(&body));
    assert_eq!(rb.count(), before + 1);
    assert_eq!(bound(h, model).as_deref(), Some("api:b"));
}

#[tokio::test]
async fn passthrough_premature_eof_emits_error_penalizes_and_unbinds() {
    struct Case {
        dialect: &'static str,
        path: &'static str,
        upstream_path: &'static str,
        model: &'static str,
        partial: String,
        good: String,
        suffix: &'static str,
    }
    let cases = [
        Case {
            dialect: "anthropic_messages",
            path: "/v1/messages",
            upstream_path: "/v1/messages",
            model: OPUS,
            partial: anthropic_partial(),
            good: anthropic_text_sse("whole"),
            suffix: "",
        },
        Case {
            dialect: "openai_chat",
            path: "/v1/chat/completions",
            upstream_path: "/v1/chat/completions",
            model: GPT,
            partial: chat_partial(GPT),
            good: format!(
                "{}data: {}\n\ndata: [DONE]\n\n",
                chat_partial(GPT),
                json!({"id": "c1", "object": "chat.completion.chunk", "model": GPT,
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
            ),
            suffix: "/v1",
        },
        Case {
            dialect: "openai_responses",
            path: "/v1/responses",
            upstream_path: "/v1/responses",
            model: GPT,
            partial: responses_partial(),
            good: format!(
                "{}event: response.completed\ndata: {}\n\n",
                responses_partial(),
                json!({"type": "response.completed", "sequence_number": 2,
                    "response": {"id": "resp_1", "model": GPT, "status": "completed", "output": []}})
            ),
            suffix: "/v1",
        },
    ];
    for c in cases {
        let (ra, rb) = (Recorder::default(), Recorder::default());
        let a = scripted(c.upstream_path, ra.clone(), c.partial.clone(), End::Eof).await;
        let b = scripted(c.upstream_path, rb.clone(), c.good.clone(), End::Eof).await;
        let h = Harness::new(&two_tiers(
            c.dialect,
            c.model,
            &format!("{a}{}", c.suffix),
            &format!("{b}{}", c.suffix),
            "",
        ));
        let req = match c.path {
            "/v1/messages" => json!({"model": c.model, "max_tokens": 8, "stream": true,
                "messages": [{"role": "user", "content": "x"}]}),
            "/v1/chat/completions" => json!({"model": c.model, "stream": true,
                "messages": [{"role": "user", "content": "x"}]}),
            _ => json!({"model": c.model, "stream": true, "input": "x"}),
        };
        let (s, _, body) = h
            .post_with(c.path, req.clone(), &[("x-session-id", SESSION)])
            .await;
        assert_eq!(s, 200, "{}: {}", c.dialect, text(&body));
        assert_eq!(ra.count(), 1);
        assert_eq!(rb.count(), 0);
        let body = text(&body);
        assert!(body.contains("half"), "{}: {body}", c.dialect);
        assert!(body.contains(TRUNCATED), "{}: {body}", c.dialect);
        assert_no_clean_stop(&body);
        // The appended error is a well-formed, dialect-native SSE frame.
        let fr = frames(body.as_bytes());
        let (event, last) = fr.last().unwrap();
        match c.dialect {
            "anthropic_messages" => {
                assert_eq!(event.as_deref(), Some("error"));
                assert_eq!(last["error"]["message"], TRUNCATED);
            }
            "openai_chat" => assert_eq!(last["error"]["message"], TRUNCATED),
            _ => {
                assert_eq!(event.as_deref(), Some("error"));
                assert_eq!(last["message"], TRUNCATED);
            }
        }
        assert_penalized_then_fails_over(
            &h,
            c.path,
            req,
            c.model,
            c.model,
            "truncated_stream",
            &rb,
        )
        .await;
    }
}

#[tokio::test]
async fn passthrough_cut_mid_frame_gets_a_separated_error_frame() {
    let ra = Recorder::default();
    // The body ends inside a frame (no blank line after the last data line).
    let mut partial = anthropic_partial();
    partial.push_str("event: content_block_delta\ndata: {\"type\":\"content_block_delta\"");
    let a = scripted("/v1/messages", ra.clone(), partial, End::Eof).await;
    let h = Harness::new(&two_tiers(
        "anthropic_messages",
        OPUS,
        &a,
        "http://127.0.0.1:9",
        "",
    ));
    let (s, _, body) = h
        .post(
            "/v1/messages",
            json!({"model": OPUS, "max_tokens": 8, "stream": true,
                "messages": [{"role": "user", "content": "x"}]}),
        )
        .await;
    assert_eq!(s, 200);
    let body = text(&body);
    assert!(
        body.ends_with(&format!(
            "\"type\":\"content_block_delta\"\n\nevent: error\ndata: {}\n\n",
            json!({"type": "error", "error": {"type": "api_error", "message": TRUNCATED}})
        )),
        "{body}"
    );
    let (event, last) = frames(body.as_bytes()).pop().unwrap();
    assert_eq!(event.as_deref(), Some("error"));
    assert_eq!(last["error"]["message"], TRUNCATED);
}

#[tokio::test]
async fn translated_stream_premature_eof_never_finishes_cleanly() {
    // Anthropic client <- OpenAI chat upstream, cut after one delta.
    let (ra, rb) = (Recorder::default(), Recorder::default());
    let a = scripted(
        "/v1/chat/completions",
        ra.clone(),
        chat_partial(OPUS),
        End::Eof,
    )
    .await;
    let b = scripted(
        "/v1/chat/completions",
        rb.clone(),
        format!(
            "{}data: {}\n\ndata: [DONE]\n\n",
            chat_partial(OPUS),
            json!({"id": "c1", "object": "chat.completion.chunk", "model": OPUS,
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
        ),
        End::Eof,
    )
    .await;
    let h = Harness::new(&two_tiers(
        "openai_chat",
        OPUS,
        &format!("{a}/v1"),
        &format!("{b}/v1"),
        "",
    ));
    let req = json!({"model": OPUS, "max_tokens": 8, "stream": true,
        "messages": [{"role": "user", "content": "x"}]});
    let (s, _, body) = h
        .post_with("/v1/messages", req.clone(), &[("x-session-id", SESSION)])
        .await;
    assert_eq!(s, 200);
    let body = text(&body);
    assert!(body.contains("half"), "{body}");
    assert_no_clean_stop(&body);
    let (event, last) = frames(body.as_bytes()).pop().unwrap();
    assert_eq!(event.as_deref(), Some("error"));
    assert_eq!(last["error"]["message"], TRUNCATED);
    assert_penalized_then_fails_over(&h, "/v1/messages", req, OPUS, OPUS, "truncated_stream", &rb)
        .await;
}

#[tokio::test]
async fn translated_stream_body_error_ends_with_error_only() {
    // Anthropic client <- OpenAI chat upstream whose body breaks mid-stream.
    let (ra, rb) = (Recorder::default(), Recorder::default());
    let a = scripted(
        "/v1/chat/completions",
        ra.clone(),
        chat_partial(OPUS),
        End::Error,
    )
    .await;
    let b = scripted(
        "/v1/chat/completions",
        rb.clone(),
        format!(
            "{}data: {}\n\ndata: [DONE]\n\n",
            chat_partial(OPUS),
            json!({"id": "c1", "object": "chat.completion.chunk", "model": OPUS,
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
        ),
        End::Eof,
    )
    .await;
    let h = Harness::new(&two_tiers(
        "openai_chat",
        OPUS,
        &format!("{a}/v1"),
        &format!("{b}/v1"),
        "",
    ));
    let req = json!({"model": OPUS, "max_tokens": 8, "stream": true,
        "messages": [{"role": "user", "content": "x"}]});
    let (s, _, body) = h
        .post_with("/v1/messages", req.clone(), &[("x-session-id", SESSION)])
        .await;
    assert_eq!(s, 200);
    let body = text(&body);
    assert!(body.contains("half"), "{body}");
    assert_no_clean_stop(&body);
    let (event, last) = frames(body.as_bytes()).pop().unwrap();
    assert_eq!(event.as_deref(), Some("error"));
    assert!(
        last["error"]["message"]
            .as_str()
            .unwrap()
            .contains("upstream stream error"),
        "{last}"
    );
    assert_penalized_then_fails_over(&h, "/v1/messages", req, OPUS, OPUS, "mid_stream_error", &rb)
        .await;
}

#[tokio::test]
async fn passthrough_body_error_appends_error_frame_and_penalizes() {
    let ra = Recorder::default();
    let a = scripted("/v1/messages", ra.clone(), anthropic_partial(), End::Error).await;
    let h = Harness::new(&two_tiers(
        "anthropic_messages",
        OPUS,
        &a,
        "http://127.0.0.1:9",
        "",
    ));
    let req = Request::post("/v1/messages")
        .header("content-type", "application/json")
        .header("x-session-id", SESSION)
        .body(Body::from(
            json!({"model": OPUS, "max_tokens": 8, "stream": true,
                "messages": [{"role": "user", "content": "x"}]})
            .to_string(),
        ))
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    // Read frame by frame: the body ends with an error frame, then aborts.
    let mut body = resp.into_body();
    let mut seen = Vec::new();
    let mut aborted = false;
    while let Some(f) = body.frame().await {
        match f {
            Ok(f) => {
                if let Ok(d) = f.into_data() {
                    seen.extend_from_slice(&d);
                }
            }
            Err(_) => {
                aborted = true;
                break;
            }
        }
    }
    assert!(aborted, "a broken upstream body aborts the client body");
    let seen = text(&seen);
    assert!(seen.contains("half"), "{seen}");
    let (event, last) = frames(seen.as_bytes()).pop().unwrap();
    assert_eq!(event.as_deref(), Some("error"));
    assert!(
        last["error"]["message"]
            .as_str()
            .unwrap()
            .contains("upstream stream error")
    );
    assert!(has_error(&h, "api:a", "mid_stream_error"));
    assert!(transient_lock(&h, "api:a:claude-opus-5-5"));
    assert_eq!(bound(&h, OPUS), None);
}

#[tokio::test]
async fn non_stream_truncation_penalizes_and_fails_over_next_turn() {
    // Chat client (non-stream) <- Anthropic upstream: drained and assembled.
    let (ra, rb) = (Recorder::default(), Recorder::default());
    let a = scripted("/v1/messages", ra.clone(), anthropic_partial(), End::Eof).await;
    let b = scripted(
        "/v1/messages",
        rb.clone(),
        anthropic_text_sse("whole"),
        End::Eof,
    )
    .await;
    let h = Harness::new(&two_tiers("anthropic_messages", OPUS, &a, &b, ""));
    let req = json!({"model": OPUS, "max_tokens": 8, "stream": false,
        "messages": [{"role": "user", "content": "x"}]});
    let (s, _, body) = h
        .post_with(
            "/v1/chat/completions",
            req.clone(),
            &[("x-session-id", SESSION)],
        )
        .await;
    assert_eq!(s, 502, "{}", text(&body));
    assert!(text(&body).contains(TRUNCATED));
    assert_eq!(ra.count(), 1);
    assert_penalized_then_fails_over(
        &h,
        "/v1/chat/completions",
        req,
        OPUS,
        OPUS,
        "truncated_stream",
        &rb,
    )
    .await;
}

#[tokio::test]
async fn repeated_mid_stream_truncations_escalate_and_open_the_breaker() {
    let clock = ManualClock::new(Utc::now());
    let (ra, rb) = (Recorder::default(), Recorder::default());
    let a = scripted("/v1/messages", ra.clone(), anthropic_partial(), End::Eof).await;
    let b = scripted(
        "/v1/messages",
        rb.clone(),
        anthropic_text_sse("whole"),
        End::Eof,
    )
    .await;
    let h = Harness::with(
        &two_tiers(
            "anthropic_messages",
            OPUS,
            &a,
            &b,
            "[api_providers.breaker]\nfailure_threshold = 3\ncooldown_secs = 60",
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    let req = json!({"model": OPUS, "max_tokens": 8, "stream": true,
        "messages": [{"role": "user", "content": "x"}]});
    let key = "api:a:claude-opus-5-5";
    for n in 1..=3u32 {
        let (s, _, body) = h.post("/v1/messages", req.clone()).await;
        assert_eq!(s, 200);
        assert!(text(&body).contains(TRUNCATED));
        assert_eq!(ra.count(), n as usize);
        // Each committed-then-truncated attempt is a strike, never a success.
        assert_eq!(h.router.locks().transient_streak(key), n);
        // Let the short transient lock lapse so the next request retries `a`.
        clock.advance(Duration::seconds(6));
    }
    assert_eq!(h.state.pool.breaker_state("a", OPUS), BreakerState::Open);
    let (s, _, body) = h.post("/v1/messages", req.clone()).await;
    assert_eq!(s, 200);
    assert!(text(&body).contains("whole"));
    assert_eq!(ra.count(), 3, "the broken provider is skipped");
    assert_eq!(rb.count(), 1);
}

#[tokio::test]
async fn clean_streams_still_clear_the_streak_and_close_the_breaker() {
    let clock = ManualClock::new(Utc::now());
    let ra = Recorder::default();
    let a = scripted(
        "/v1/messages",
        ra.clone(),
        anthropic_text_sse("whole"),
        End::Eof,
    )
    .await;
    let h = Harness::with(
        &two_tiers(
            "anthropic_messages",
            OPUS,
            &a,
            "http://127.0.0.1:9",
            "[api_providers.breaker]\nfailure_threshold = 3\ncooldown_secs = 60",
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    let cfg = h.state.config.current();
    let p = cfg.api_provider("a").unwrap();
    let key = "api:a:claude-opus-5-5";
    h.state.pool.record_failure(p, OPUS);
    h.router.observe_rejection_at(
        key,
        LockKind::Transient,
        Some(Duration::seconds(1)),
        None,
        "blip",
        None,
    );
    clock.advance(Duration::seconds(2));
    let (s, _, body) = h
        .post(
            "/v1/messages",
            json!({"model": OPUS, "max_tokens": 8, "stream": true,
                "messages": [{"role": "user", "content": "x"}]}),
        )
        .await;
    assert_eq!(s, 200);
    assert!(text(&body).contains("message_stop"));
    assert_eq!(h.router.locks().transient_streak(key), 0);
    assert_eq!(h.state.pool.breaker_state("a", OPUS), BreakerState::Closed);
    assert!(h.db.recent_errors(10).unwrap().is_empty());
}

#[tokio::test]
async fn client_disconnect_mid_stream_is_no_verdict_on_the_target() {
    let ra = Recorder::default();
    let a = scripted("/v1/messages", ra.clone(), anthropic_partial(), End::Stall).await;
    let h = Harness::new(&two_tiers(
        "anthropic_messages",
        OPUS,
        &a,
        "http://127.0.0.1:9",
        "[api_providers.breaker]\nfailure_threshold = 1\ncooldown_secs = 60",
    ));
    let req = Request::post("/v1/messages")
        .header("content-type", "application/json")
        .header("x-session-id", SESSION)
        .body(Body::from(
            json!({"model": OPUS, "max_tokens": 8, "stream": true,
                "messages": [{"role": "user", "content": "x"}]})
            .to_string(),
        ))
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let mut body = resp.into_body();
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), body.frame())
        .await
        .expect("first frame")
        .unwrap()
        .unwrap();
    assert!(first.is_data());
    // The client hangs up while the upstream is still streaming.
    drop(body);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(h.db.recent_errors(10).unwrap().is_empty());
    assert!(
        h.router
            .locks()
            .get("api:a:claude-opus-5-5", h.router.now())
            .is_none()
    );
    assert_eq!(
        h.router.locks().transient_streak("api:a:claude-opus-5-5"),
        0
    );
    assert_eq!(h.state.pool.breaker_state("a", OPUS), BreakerState::Closed);
    assert_eq!(bound(&h, OPUS).as_deref(), Some("api:a"));
    assert_eq!(h.state.pool.in_flight("a"), 0);
}

/// Harness backend scripted per account: `acct-1` misbehaves as `mode` says,
/// any other account answers cleanly.
struct Scripted {
    mode: Misbehave,
}

#[derive(Clone, Copy)]
enum Misbehave {
    /// One delta, then the stream ends without a stop event.
    Truncate,
    /// One delta, then an in-band transient error.
    InBandError,
}

#[async_trait]
impl SubscriptionBackend for Scripted {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        let start = Ok(StreamEvent::MessageStart {
            id: None,
            model: None,
        });
        let delta = |t: &str| Ok(StreamEvent::TextDelta { text: t.into() });
        let evs: Vec<Result<StreamEvent, ExecError>> = match (account.id.as_str(), self.mode) {
            ("acct-1", Misbehave::Truncate) => vec![start, delta("half")],
            ("acct-1", Misbehave::InBandError) => vec![
                start,
                delta("half"),
                Ok(StreamEvent::Error {
                    kind: ErrorKind::Transient,
                    message: "harness overloaded mid-stream".into(),
                }),
                // Anything after the error is never sent to the client.
                delta("after"),
                Ok(StreamEvent::Stop {
                    reason: "end_turn".into(),
                }),
            ],
            _ => vec![
                start,
                delta("whole"),
                Ok(StreamEvent::Stop {
                    reason: "end_turn".into(),
                }),
            ],
        };
        Ok(futures::stream::iter(evs).boxed())
    }
}

fn harness_backend(mode: Misbehave, clock: Option<ManualClock>) -> Harness {
    let toml = r#"
        [[accounts]]
        id = "acct-1"
        provider = "claude_code"
        [[accounts]]
        id = "acct-2"
        provider = "claude_code"
        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "claude_code" }
    "#;
    Harness::with(
        toml,
        HarnessOpts {
            backend: Some(Arc::new(Scripted { mode })),
            clock: clock.map(|c| Arc::new(c) as pill_router_core::SharedClock),
        },
    )
}

fn chat_req(stream: bool) -> Value {
    json!({"model": OPUS, "stream": stream, "messages": [{"role": "user", "content": "hi"}]})
}

#[tokio::test]
async fn harness_events_truncation_and_in_band_error_penalize_and_unbind() {
    for mode in [Misbehave::Truncate, Misbehave::InBandError] {
        let h = harness_backend(mode, None);
        let (s, _, body) = h
            .post_with(
                "/v1/chat/completions",
                chat_req(true),
                &[("x-session-id", SESSION)],
            )
            .await;
        assert_eq!(s, 200);
        let body = text(&body);
        assert!(body.contains("half"), "{body}");
        assert!(!body.contains("after"), "{body}");
        assert_no_clean_stop(&body);
        let (_, last) = frames(body.as_bytes()).pop().unwrap();
        let (kind, msg) = match mode {
            Misbehave::Truncate => ("truncated_stream", TRUNCATED),
            Misbehave::InBandError => ("mid_stream_error", "harness overloaded mid-stream"),
        };
        assert_eq!(last["error"]["message"], msg, "{body}");
        assert!(has_error(&h, "acct:acct-1", kind));
        assert!(transient_lock(&h, "acct:acct-1"));
        assert_eq!(bound(&h, OPUS), None);
        // The next turn of the session moves to the healthy account.
        let (s, _, body) = h
            .post_with(
                "/v1/chat/completions",
                chat_req(true),
                &[("x-session-id", SESSION)],
            )
            .await;
        assert_eq!(s, 200);
        assert!(text(&body).contains("whole"));
        assert!(text(&body).contains("[DONE]"));
        assert_eq!(bound(&h, OPUS).as_deref(), Some("acct:acct-2"));
    }
}

#[tokio::test]
async fn harness_events_truncation_non_stream_is_a_502() {
    let h = harness_backend(Misbehave::Truncate, None);
    let (s, _, body) = h.post("/v1/chat/completions", chat_req(false)).await;
    assert_eq!(s, 502, "{}", text(&body));
    assert!(text(&body).contains(TRUNCATED));
    assert!(has_error(&h, "acct:acct-1", "truncated_stream"));
    assert!(transient_lock(&h, "acct:acct-1"));
}

#[tokio::test]
async fn repeated_harness_truncations_escalate_the_account_streak() {
    let clock = ManualClock::new(Utc::now());
    let h = harness_backend(Misbehave::Truncate, Some(clock.clone()));
    for n in 1..=3u32 {
        let (s, _, body) = h.post("/v1/chat/completions", chat_req(true)).await;
        assert_eq!(s, 200);
        assert!(text(&body).contains(TRUNCATED));
        assert_eq!(h.router.locks().transient_streak("acct:acct-1"), n);
        if n < 3 {
            clock.advance(Duration::seconds(6));
        }
    }
    let now = h.router.now();
    let lock = h.router.locks().get("acct:acct-1", now).unwrap();
    assert_eq!(lock.kind, LockKind::Transient);
    assert!(lock.until >= now + Duration::seconds(TRANSIENT_ESCALATED_LOCK_SECS));
}
