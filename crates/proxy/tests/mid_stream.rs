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

/// Requests the usage ledger counted for `target`.
fn requests_by(h: &Harness, target: &str) -> u64 {
    h.db.usage_since(Utc::now() - Duration::hours(1))
        .unwrap()
        .iter()
        .filter(|r| r.target == target)
        .map(|r| r.requests)
        .sum()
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

fn messages_req(stream: bool) -> Value {
    json!({"model": OPUS, "max_tokens": 8, "stream": stream,
        "messages": [{"role": "user", "content": "x"}]})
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
        .body(Body::from(messages_req(true).to_string()))
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    // The body ends cleanly right after the error event: an abort behind it
    // would keep a real client from ever seeing the frame.
    let seen = resp
        .into_body()
        .collect()
        .await
        .expect("the body ends cleanly")
        .to_bytes();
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
    assert_no_clean_stop(&seen);
    assert!(has_error(&h, "api:a", "mid_stream_error"));
    assert!(transient_lock(&h, "api:a:claude-opus-5-5"));
    assert_eq!(bound(&h, OPUS), None);
}

/// Over a real HTTP/1.1 socket (through hyper), the dialect-native error
/// event of a broken passthrough stream reaches the client.
#[tokio::test]
async fn passthrough_body_error_frame_reaches_a_real_socket_client() {
    let ra = Recorder::default();
    let a = scripted("/v1/messages", ra.clone(), anthropic_partial(), End::Error).await;
    let h = Harness::new(&two_tiers(
        "anthropic_messages",
        OPUS,
        &a,
        "http://127.0.0.1:9",
        "",
    ));
    let base = spawn(h.app.clone()).await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/messages"))
        .header("x-session-id", SESSION)
        .json(&messages_req(true))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let mut stream = resp.bytes_stream();
    let mut seen = Vec::new();
    while let Some(chunk) = stream.next().await {
        seen.extend_from_slice(&chunk.expect("the socket body ends cleanly"));
    }
    let seen = text(&seen);
    assert!(seen.contains("half"), "{seen}");
    let (event, last) = frames(seen.as_bytes()).pop().unwrap();
    assert_eq!(event.as_deref(), Some("error"), "{seen}");
    assert_eq!(last["type"], "error");
    assert_eq!(last["error"]["type"], "api_error");
    assert!(
        last["error"]["message"]
            .as_str()
            .unwrap()
            .contains("upstream stream error")
    );
    assert!(has_error(&h, "api:a", "mid_stream_error"));
}

/// A transport error after the reply's stop event (a dropped final chunk, a
/// reset after the last event) is no failure: the reply completes, the target
/// is credited and the session stays bound.
#[tokio::test]
async fn a_transport_error_after_the_stop_event_completes_cleanly() {
    // Passthrough: Anthropic <- Anthropic.
    let ra = Recorder::default();
    let a = scripted(
        "/v1/messages",
        ra.clone(),
        anthropic_text_sse("whole"),
        End::Error,
    )
    .await;
    let h = Harness::new(&two_tiers(
        "anthropic_messages",
        OPUS,
        &a,
        "http://127.0.0.1:9",
        "",
    ));
    let (s, _, body) = h
        .post_with(
            "/v1/messages",
            messages_req(true),
            &[("x-session-id", SESSION)],
        )
        .await;
    assert_eq!(s, 200);
    let body = text(&body);
    assert!(body.contains("message_stop"), "{body}");
    assert!(!body.contains("event: error"), "{body}");
    assert!(h.db.recent_errors(10).unwrap().is_empty());
    assert!(!transient_lock(&h, "api:a:claude-opus-5-5"));
    assert_eq!(bound(&h, OPUS).as_deref(), Some("api:a"));

    // Translate (stream): Anthropic client <- OpenAI chat upstream.
    let finished = format!(
        "{}data: {}\n\n",
        chat_partial(OPUS),
        json!({"id": "c1", "object": "chat.completion.chunk", "model": OPUS,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
    );
    let ra = Recorder::default();
    let a = scripted(
        "/v1/chat/completions",
        ra.clone(),
        finished.clone(),
        End::Error,
    )
    .await;
    let h = Harness::new(&two_tiers(
        "openai_chat",
        OPUS,
        &format!("{a}/v1"),
        "http://127.0.0.1:9/v1",
        "",
    ));
    let (s, _, body) = h
        .post_with(
            "/v1/messages",
            messages_req(true),
            &[("x-session-id", SESSION)],
        )
        .await;
    assert_eq!(s, 200);
    let body = text(&body);
    assert!(body.contains("half"), "{body}");
    // `writer.finish()` ran: a clean Anthropic completion, no error event.
    assert!(body.contains("message_stop"), "{body}");
    assert!(!body.contains("event: error"), "{body}");
    assert!(h.db.recent_errors(10).unwrap().is_empty());
    assert!(!transient_lock(&h, "api:a:claude-opus-5-5"));
    assert_eq!(bound(&h, OPUS).as_deref(), Some("api:a"));

    // Translate (non-stream): chat client <- Anthropic upstream, drained.
    let ra = Recorder::default();
    let a = scripted(
        "/v1/messages",
        ra.clone(),
        anthropic_text_sse("whole"),
        End::Error,
    )
    .await;
    let h = Harness::new(&two_tiers(
        "anthropic_messages",
        OPUS,
        &a,
        "http://127.0.0.1:9",
        "",
    ));
    let (s, _, body) = h
        .post_with(
            "/v1/chat/completions",
            json!({"model": OPUS, "stream": false, "messages": [{"role": "user", "content": "x"}]}),
            &[("x-session-id", SESSION)],
        )
        .await;
    assert_eq!(s, 200, "{}", text(&body));
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "whole");
    assert!(h.db.recent_errors(10).unwrap().is_empty());
    assert_eq!(bound(&h, OPUS).as_deref(), Some("api:a"));
}

/// A half-open probe frees its slot once it commits, so other requests can
/// probe during a long stream; the stream's verdict still decides the
/// breaker (failure reopens it, a clean end closes it).
#[tokio::test]
async fn a_committed_probe_frees_its_slot_and_its_verdict_decides_the_breaker() {
    let breaker = "[api_providers.breaker]\nfailure_threshold = 1\ncooldown_secs = 10";
    let open_then_cool = |h: &Harness, clock: &ManualClock| {
        let cfg = h.state.config.current();
        h.state
            .pool
            .record_failure(cfg.api_provider("a").unwrap(), OPUS);
        assert_eq!(h.state.pool.breaker_state("a", OPUS), BreakerState::Open);
        clock.advance(Duration::seconds(11));
    };

    // Still streaming: the breaker is half-open with its probe slot free.
    let clock = ManualClock::new(Utc::now());
    let a = scripted(
        "/v1/messages",
        Recorder::default(),
        anthropic_partial(),
        End::Stall,
    )
    .await;
    let h = Harness::with(
        &two_tiers(
            "anthropic_messages",
            OPUS,
            &a,
            "http://127.0.0.1:9",
            breaker,
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    open_then_cool(&h, &clock);
    let req = Request::post("/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(messages_req(true).to_string()))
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
    assert_eq!(
        h.state.pool.breaker_state("a", OPUS),
        BreakerState::HalfOpen
    );
    let cfg = h.state.config.current();
    let next = h
        .state
        .pool
        .check_available(cfg.api_provider("a").unwrap(), OPUS)
        .expect("the probe slot is free while the committed probe streams");
    assert!(next.is_probe());
    drop(next);
    drop(body);

    // Cut short after commit: the half-open breaker reopens at once.
    let clock = ManualClock::new(Utc::now());
    let a = scripted(
        "/v1/messages",
        Recorder::default(),
        anthropic_partial(),
        End::Eof,
    )
    .await;
    let h = Harness::with(
        &two_tiers(
            "anthropic_messages",
            OPUS,
            &a,
            "http://127.0.0.1:9",
            breaker,
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    open_then_cool(&h, &clock);
    let (s, _, body) = h.post("/v1/messages", messages_req(true)).await;
    assert_eq!(s, 200);
    assert!(text(&body).contains(TRUNCATED));
    assert_eq!(h.state.pool.breaker_state("a", OPUS), BreakerState::Open);

    // A clean end closes it.
    let clock = ManualClock::new(Utc::now());
    let a = scripted(
        "/v1/messages",
        Recorder::default(),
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
            breaker,
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    open_then_cool(&h, &clock);
    let (s, _, body) = h.post("/v1/messages", messages_req(true)).await;
    assert_eq!(s, 200);
    assert!(text(&body).contains("message_stop"));
    assert_eq!(h.state.pool.breaker_state("a", OPUS), BreakerState::Closed);
}

/// A non-streaming client never saw a byte of the truncated reply, so the
/// request itself fails over to `b`, and `a` is penalized as before.
#[tokio::test]
async fn non_stream_truncation_penalizes_and_fails_over_at_once() {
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
    assert_eq!(s, 200, "{}", text(&body));
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "whole");
    assert!(!text(&body).contains("half"), "{}", text(&body));
    assert_eq!((ra.count(), rb.count()), (1, 1));
    assert_eq!(bound(&h, OPUS).as_deref(), Some("api:b"));
    let key = format!("api:a:{OPUS}");
    assert!(has_error(&h, "api:a", "truncated_stream"));
    assert!(transient_lock(&h, &key));
    assert_eq!(h.router.locks().transient_streak(&key), 1);
    // The failed attempt is no served request: its tokens are kept, but only
    // `b` counts the request.
    assert_eq!(requests_by(&h, "api:a"), 0);
    assert_eq!(requests_by(&h, "api:b"), 1);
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
/// any other account answers cleanly (unless the mode says otherwise). Every
/// call's account is logged in `calls`.
struct Scripted {
    mode: Misbehave,
    calls: Arc<std::sync::Mutex<Vec<String>>>,
}

#[derive(Clone, Copy)]
enum Misbehave {
    /// One delta, then the stream ends without a stop event.
    Truncate,
    /// One delta, then an in-band transient error.
    InBandError,
    /// One delta, then a typed quota error resetting at this time.
    QuotaMidStream(chrono::DateTime<Utc>),
    /// One delta, then a typed rate limit lifting at this time.
    RateLimitMidStream(chrono::DateTime<Utc>),
    /// One delta, then a typed rate limit with no known retry time.
    RateLimitNoRetry,
    /// Every account: one delta, then a typed rate limit with no retry time.
    RateLimitEverywhere,
    /// One delta, then an in-band invalid-request error.
    InvalidMidStream,
}

#[async_trait]
impl SubscriptionBackend for Scripted {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.calls.lock().unwrap().push(account.id.clone());
        let start = Ok(StreamEvent::MessageStart {
            id: None,
            model: None,
        });
        let delta = |t: &str| Ok(StreamEvent::TextDelta { text: t.into() });
        let evs: Vec<Result<StreamEvent, ExecError>> = match (account.id.as_str(), self.mode) {
            ("acct-1", Misbehave::Truncate) => vec![start, delta("half")],
            ("acct-1", Misbehave::RateLimitNoRetry) | (_, Misbehave::RateLimitEverywhere) => vec![
                start,
                delta("You've hit your limit"),
                Err(ExecError::RateLimited { retry_at: None }),
            ],
            ("acct-1", Misbehave::InvalidMidStream) => vec![
                start,
                delta("half"),
                Ok(StreamEvent::Error {
                    kind: ErrorKind::Invalid,
                    message: "prompt is too long".into(),
                }),
            ],
            ("acct-1", Misbehave::QuotaMidStream(at)) => vec![
                start,
                delta("half"),
                Err(ExecError::QuotaExhausted { reset_at: Some(at) }),
            ],
            ("acct-1", Misbehave::RateLimitMidStream(at)) => vec![
                start,
                delta("half"),
                Err(ExecError::RateLimited { retry_at: Some(at) }),
            ],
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
    harness_backend_logged(mode, clock).0
}

/// [`harness_backend`], with the log of accounts the harness was called for.
fn harness_backend_logged(
    mode: Misbehave,
    clock: Option<ManualClock>,
) -> (Harness, Arc<std::sync::Mutex<Vec<String>>>) {
    let calls: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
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
    let h = Harness::with(
        toml,
        HarnessOpts {
            backend: Some(Arc::new(Scripted {
                mode,
                calls: calls.clone(),
            })),
            clock: clock.map(|c| Arc::new(c) as pill_router_core::SharedClock),
        },
    );
    (h, calls)
}

fn calls_of(calls: &Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
    calls.lock().unwrap().clone()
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
            _ => unreachable!(),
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

/// The body of a non-streaming chat reply.
fn chat_content(body: &[u8]) -> String {
    let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| panic!("{}", text(body)));
    v["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn harness_events_truncation_non_stream_fails_over_at_once() {
    let (h, calls) = harness_backend_logged(Misbehave::Truncate, None);
    let (s, _, body) = h
        .post_with(
            "/v1/chat/completions",
            chat_req(false),
            &[("x-session-id", SESSION)],
        )
        .await;
    assert_eq!(s, 200, "{}", text(&body));
    assert_eq!(chat_content(&body), "whole");
    assert_eq!(calls_of(&calls), ["acct-1", "acct-2"]);
    assert!(has_error(&h, "acct:acct-1", "truncated_stream"));
    assert!(transient_lock(&h, "acct:acct-1"));
    assert_eq!(bound(&h, OPUS).as_deref(), Some("acct:acct-2"));
    assert_eq!(requests_by(&h, "acct:acct-1"), 0);
    assert_eq!(requests_by(&h, "acct:acct-2"), 1);
}

/// The live failure: a harness that streamed some text, then failed its
/// turn with a rate limit. A non-streaming client never saw that text, so
/// the request moves to the next account instead of answering a 502.
#[tokio::test]
async fn harness_rate_limit_after_text_non_stream_fails_over_at_once() {
    let (h, calls) = harness_backend_logged(Misbehave::RateLimitNoRetry, None);
    let (s, _, body) = h
        .post_with(
            "/v1/chat/completions",
            chat_req(false),
            &[("x-session-id", SESSION)],
        )
        .await;
    let out = text(&body);
    assert_eq!(s, 200, "{out}");
    assert_eq!(chat_content(&body), "whole");
    assert!(!out.contains("hit your limit"), "{out}");
    assert_eq!(calls_of(&calls), ["acct-1", "acct-2"]);
    assert!(has_error(&h, "acct:acct-1", "mid_stream_error"));
    let errors = h.db.recent_errors(10).unwrap();
    assert!(
        errors.iter().all(|e| !e.message.contains("None")),
        "{errors:?}"
    );
    assert!(transient_lock(&h, "acct:acct-1"));
    assert_eq!(bound(&h, OPUS).as_deref(), Some("acct:acct-2"));
}

#[tokio::test]
async fn harness_invalid_error_after_text_non_stream_is_answered_not_failed_over() {
    let (h, calls) = harness_backend_logged(Misbehave::InvalidMidStream, None);
    let (s, _, body) = h.post("/v1/chat/completions", chat_req(false)).await;
    let out = text(&body);
    assert_eq!(s, 400, "{out}");
    assert!(out.contains("prompt is too long"), "{out}");
    assert_eq!(calls_of(&calls), ["acct-1"]);
    assert!(
        h.router
            .locks()
            .get("acct:acct-1", h.router.now())
            .is_none(),
        "an invalid request is not the account's fault"
    );
}

#[tokio::test]
async fn harness_rate_limits_after_text_on_every_account_end_in_all_targets_failed() {
    let (h, calls) = harness_backend_logged(Misbehave::RateLimitEverywhere, None);
    let (s, _, body) = h.post("/v1/chat/completions", chat_req(false)).await;
    let out = text(&body);
    assert_eq!(s, 503, "{out}");
    assert!(out.contains("every target failed"), "{out}");
    assert!(out.contains("rate limited"), "{out}");
    assert!(!out.contains("None"), "{out}");
    assert!(!out.contains("hit your limit"), "{out}");
    assert_eq!(calls_of(&calls), ["acct-1", "acct-2"]);
    assert!(transient_lock(&h, "acct:acct-1"));
    assert!(transient_lock(&h, "acct:acct-2"));
}

/// A streaming client already has the text: the rate limit ends its stream
/// with an error frame, never a replay on another account.
#[tokio::test]
async fn harness_rate_limit_after_text_streaming_ends_with_an_error_frame() {
    let (h, calls) = harness_backend_logged(Misbehave::RateLimitNoRetry, None);
    let (s, _, body) = h.post("/v1/chat/completions", chat_req(true)).await;
    assert_eq!(s, 200);
    let body = text(&body);
    assert!(body.contains("hit your limit"), "{body}");
    assert!(!body.contains("whole"), "{body}");
    assert_no_clean_stop(&body);
    let (_, last) = frames(body.as_bytes()).pop().unwrap();
    assert_eq!(last["error"]["message"], "rate limited", "{body}");
    assert_eq!(calls_of(&calls), ["acct-1"]);
    assert!(has_error(&h, "acct:acct-1", "mid_stream_error"));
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

#[tokio::test]
async fn typed_harness_errors_mid_stream_lock_until_their_reset_and_unbind() {
    let t0 = Utc::now();
    let reset = t0 + Duration::hours(2);
    let retry = t0 + Duration::seconds(90);
    for stream in [true, false] {
        for mode in [
            Misbehave::QuotaMidStream(reset),
            Misbehave::RateLimitMidStream(retry),
        ] {
            let clock = ManualClock::new(t0);
            let h = harness_backend(mode, Some(clock));
            let (s, _, body) = h
                .post_with(
                    "/v1/chat/completions",
                    chat_req(stream),
                    &[("x-session-id", SESSION)],
                )
                .await;
            let body = text(&body);
            let lock = h.router.locks().get("acct:acct-1", t0).unwrap();
            match mode {
                Misbehave::QuotaMidStream(at) => {
                    assert_eq!(lock.kind, LockKind::Hard, "{body}");
                    assert_eq!(lock.until, at);
                }
                Misbehave::RateLimitMidStream(at) => {
                    assert_eq!(lock.kind, LockKind::Transient, "{body}");
                    assert_eq!(lock.until, at);
                }
                _ => unreachable!(),
            }
            if stream {
                assert_eq!(s, 200);
                assert!(body.contains("half"), "{body}");
                assert_no_clean_stop(&body);
                let (_, last) = frames(body.as_bytes()).pop().unwrap();
                assert!(last.get("error").is_some(), "{body}");
            } else {
                // Nothing reached a non-streaming client: it fails over.
                assert_eq!(s, 200, "{body}");
                assert!(body.contains("whole"), "{body}");
                assert!(!body.contains("half"), "{body}");
            }
            assert!(has_error(&h, "acct:acct-1", "mid_stream_error"));
            let want = (!stream).then_some("acct:acct-2");
            assert_eq!(bound(&h, OPUS).as_deref(), want, "sticky binding dropped");
        }
    }
}

#[tokio::test]
async fn mid_stream_credit_error_leaves_no_lock_and_unbinds() {
    for msg in [
        "insufficient credits: available 0",
        "insufficient credits: available 100, requires 500",
    ] {
        let frames_str = format!(
            "{}event: error\ndata: {}\n\n",
            anthropic_partial(),
            json!({"type": "error", "error": {"type": "billing_error", "message": msg}})
        );
        let ra = Recorder::default();
        let a = scripted("/v1/messages", ra.clone(), frames_str, End::Eof).await;
        let h = Harness::new(&two_tiers(
            "anthropic_messages",
            OPUS,
            &a,
            "http://127.0.0.1:9",
            "",
        ));
        let (s, _, body) = h
            .post_with(
                "/v1/messages",
                messages_req(true),
                &[("x-session-id", SESSION)],
            )
            .await;
        assert_eq!(s, 200, "{msg}: {}", text(&body));
        let body = text(&body);
        assert!(body.contains("half"), "{msg}: {body}");
        assert_no_clean_stop(&body);
        assert!(has_error(&h, "api:a", "mid_stream_error"), "{msg}");
        assert!(
            h.router.locks().get("api:a", h.router.now()).is_none(),
            "{msg}: provider must stay unlocked"
        );
        assert!(
            h.router
                .locks()
                .get(&format!("api:a:{OPUS}"), h.router.now())
                .is_none(),
            "{msg}: model must stay unlocked"
        );
        assert_eq!(
            h.state.pool.breaker_state("a", OPUS),
            BreakerState::Closed,
            "{msg}: breaker must stay closed"
        );
        assert_eq!(bound(&h, OPUS), None, "{msg}: sticky binding dropped");
    }
}

/// Seed `acct-1` with general windows at `general_pct` used and a
/// `scoped_weekly:opus` allowance whose reset comes before `reset`.
fn seed_scoped_opus(h: &Harness, general_pct: f64) {
    use pill_router_core::SubscriptionProvider;
    use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
    let now = h.router.now();
    let mut q = AccountQuota::new("acct-1", SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        general_pct.min(40.0),
        Some(now + Duration::hours(3)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        general_pct,
        Some(now + Duration::days(4)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "opus"),
        60.0,
        Some(now + Duration::minutes(30)),
    ));
    h.router.quotas().upsert(q);
}

fn opus_scoped_pct(h: &Harness) -> (f64, Option<chrono::DateTime<Utc>>) {
    use pill_router_core::quota::{BucketKey, BucketKind};
    let q = h.router.quotas().get("acct-1").unwrap();
    let b = q
        .bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "opus"))
        .unwrap();
    (b.used_pct, b.resets_at)
}

#[tokio::test]
async fn mid_stream_harness_quota_for_a_scoped_model_pauses_only_that_family() {
    let t0 = Utc::now();
    let reset = t0 + Duration::hours(2);
    let h = harness_backend(Misbehave::QuotaMidStream(reset), Some(ManualClock::new(t0)));
    seed_scoped_opus(&h, 66.0);
    let (s, _, body) = h
        .post_with(
            "/v1/chat/completions",
            chat_req(true),
            &[("x-session-id", SESSION)],
        )
        .await;
    let body = text(&body);
    assert_eq!(s, 200);
    assert!(body.contains("half"), "{body}");
    assert_no_clean_stop(&body);
    assert!(
        h.router.locks().get("acct:acct-1", t0).is_none(),
        "a scoped quota error must not lock the whole account"
    );
    assert_eq!(opus_scoped_pct(&h), (100.0, Some(reset)));
    assert!(has_error(&h, "acct:acct-1", "mid_stream_error"));
    assert_eq!(bound(&h, OPUS), None, "sticky binding dropped");
}

#[tokio::test]
async fn mid_stream_harness_quota_with_a_nearly_full_general_window_locks_the_account() {
    let t0 = Utc::now();
    let reset = t0 + Duration::hours(2);
    let h = harness_backend(Misbehave::QuotaMidStream(reset), Some(ManualClock::new(t0)));
    seed_scoped_opus(&h, 99.0);
    let (s, _, body) = h
        .post_with(
            "/v1/chat/completions",
            chat_req(true),
            &[("x-session-id", SESSION)],
        )
        .await;
    let body = text(&body);
    assert_eq!(s, 200);
    assert_no_clean_stop(&body);
    let lock = h.router.locks().get("acct:acct-1", t0).unwrap();
    assert_eq!(lock.kind, LockKind::Hard, "{body}");
    assert_eq!(lock.until, reset);
    assert_eq!(
        opus_scoped_pct(&h).0,
        60.0,
        "the scoped bucket is untouched"
    );
    assert_eq!(bound(&h, OPUS), None, "sticky binding dropped");
}
