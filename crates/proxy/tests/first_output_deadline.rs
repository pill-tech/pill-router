//! The request-wide first-output deadline (`server.first_output_deadline_secs`):
//! it cuts every attempt's first-progress wait, stops failover once it passes
//! and answers the router's own retryable `504`; it never touches a reply
//! already committed, and `0` restores the per-attempt budgets alone.

mod common;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use common::*;
use futures::StreamExt;
use pill_router_core::routing::api_model_key;
use pill_router_core::usage::{ErrorEvent, ErrorProvenance};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const MODEL: &str = "claude-opus-5-5";

const MESSAGE_START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":3}}}\n\n";
const PING: &str = "event: ping\ndata: {\"type\":\"ping\"}\n\n";

/// 200 SSE headers, `message_start` and `ping`, then never another byte.
fn hangs_after_start() -> Response {
    let first = format!("{MESSAGE_START}{PING}");
    let s = futures::stream::once(async move { Ok::<Bytes, std::io::Error>(Bytes::from(first)) })
        .chain(futures::stream::pending());
    let mut r = Response::new(Body::from_stream(s));
    r.headers_mut()
        .insert("content-type", "text/event-stream".parse().unwrap());
    r
}

/// An upstream whose every `/v1/messages` reply hangs after `message_start`.
async fn hanging_upstream(rec: Recorder) -> String {
    spawn(Router::new().route(
        "/v1/messages",
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                hangs_after_start()
            }
        }),
    ))
    .await
}

/// One API provider tier per `(id, base_url, timeout_secs)`, in order, under
/// `deadline` seconds of request-wide first-output deadline.
fn config(deadline: u64, providers: &[(&str, &str, Option<u64>)]) -> String {
    let mut s = format!("[server]\nfirst_output_deadline_secs = {deadline}\n");
    for (id, base, timeout) in providers {
        s.push_str(&format!(
            "[[api_providers]]\nid = \"{id}\"\ndialect = \"anthropic_messages\"\nbase_url = \"{base}\"\n"
        ));
        if let Some(t) = timeout {
            s.push_str(&format!("timeout_secs = {t}\n"));
        }
    }
    s.push_str(&format!("[[models]]\nmodel = \"{MODEL}\"\n"));
    for (id, _, _) in providers {
        s.push_str(&format!(
            "[[models.tiers]]\ntarget = {{ kind = \"api_provider_pool\", providers = [\"{id}\"] }}\n"
        ));
    }
    s
}

fn messages(stream: bool) -> Value {
    json!({"model": MODEL, "max_tokens": 8, "stream": stream,
        "messages": [{"role": "user", "content": "x"}]})
}

fn rows(h: &Harness, kind: &str) -> Vec<ErrorEvent> {
    h.db.recent_errors(100)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == kind)
        .collect()
}

fn deadline_message(secs: u64) -> String {
    format!("no output for `{MODEL}` within {secs}s; retry")
}

/// The deadline's 504: retryable, no `Retry-After`, no `x-should-retry`.
fn assert_deadline_headers(headers: &HeaderMap) {
    assert!(headers.get("retry-after").is_none(), "{headers:?}");
    assert!(headers.get("retry-after-ms").is_none(), "{headers:?}");
    assert!(headers.get("x-should-retry").is_none(), "{headers:?}");
    assert!(
        headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/json")),
        "{headers:?}"
    );
}

async fn post_bounded(
    h: &Harness,
    path: &str,
    body: Value,
) -> (StatusCode, HeaderMap, Value, Duration) {
    let started = Instant::now();
    let (status, headers, bytes) =
        tokio::time::timeout(Duration::from_secs(30), h.post(path, body))
            .await
            .expect("the request deadline must end the request");
    let v: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, headers, v, started.elapsed())
}

/// T2: an upstream that sends headers, `message_start` and `ping`, then
/// hangs, under a 2 s deadline and its own 600 s budget: each client
/// dialect gets the router's 504 well inside 5 s, with one
/// `first_output_timeout` ledger row per request and no lock, strike or
/// error row on the target (it only waited 2 s).
#[tokio::test]
async fn hang_after_message_start_answers_504_at_the_deadline_in_each_dialect() {
    let rec = Recorder::default();
    let base = hanging_upstream(rec.clone()).await;
    let h = Harness::new(&config(2, &[("slow", &base, None)]));

    // Anthropic Messages, streaming.
    let (status, headers, v, took) = post_bounded(&h, "/v1/messages", messages(true)).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{v}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert!(took >= Duration::from_millis(1900), "{took:?}");
    assert_deadline_headers(&headers);
    assert_eq!(
        v,
        json!({"type": "error", "error": {"type": "timeout_error", "message": deadline_message(2)}})
    );
    let r = rows(&h, "first_output_timeout");
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0].status, Some(504));
    assert_eq!(r[0].provenance, ErrorProvenance::Upstream);
    assert_eq!(r[0].model.as_deref(), Some(MODEL));
    assert!(r[0].message.contains("timed out"), "{:?}", r[0]);

    // A 2 s wait is no fault of the target's: no lock and no error row of
    // its own, so the next request reaches it again.
    let now = h.router.now();
    assert!(
        h.router
            .locks()
            .get(&api_model_key("slow", MODEL), now)
            .is_none()
    );
    assert!(h.router.locks().get("api:slow", now).is_none());
    let all = h.db.recent_errors(100).unwrap();
    assert!(
        all.iter().all(|e| e.target.as_deref() != Some("api:slow")),
        "{all:?}"
    );

    // OpenAI Chat Completions, streaming.
    let chat = json!({"model": MODEL, "stream": true, "max_tokens": 8,
        "messages": [{"role": "user", "content": "x"}]});
    let (status, headers, v, took) = post_bounded(&h, "/v1/chat/completions", chat).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{v}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_deadline_headers(&headers);
    assert_eq!(
        v,
        json!({"error": {"message": deadline_message(2), "type": "timeout_error", "code": "timeout_error"}})
    );

    // OpenAI Responses, streaming.
    let responses = json!({"model": MODEL, "stream": true, "input": "x"});
    let (status, headers, v, took) = post_bounded(&h, "/v1/responses", responses).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{v}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_deadline_headers(&headers);
    assert_eq!(
        v,
        json!({"error": {"message": deadline_message(2), "type": "timeout_error", "code": "timeout_error"}})
    );

    assert_eq!(rec.count(), 3, "each request reached the unlocked target");
    assert_eq!(rows(&h, "first_output_timeout").len(), 3);
    // No account, provider or upstream text in any client answer.
    for leak in ["slow", "api:", "timed out", "127.0.0.1"] {
        assert!(!v.to_string().contains(leak), "{leak} in {v}");
    }
}

/// T3: a first target that hangs past its own 1 s budget fails over inside
/// a 5 s deadline, and the second target serves.
#[tokio::test]
async fn failover_inside_the_deadline_is_served_by_the_next_target() {
    let base_a = hanging_upstream(Recorder::default()).await;
    let rb = Recorder::default();
    let base_b = spawn(Router::new().route(
        "/v1/messages",
        post({
            let r = rb.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                sse(anthropic_text_sse("rescued"))
            }
        }),
    ))
    .await;
    let h = Harness::new(&config(
        5,
        &[("slow", &base_a, Some(1)), ("good", &base_b, None)],
    ));
    let started = Instant::now();
    let (status, _, body) = tokio::time::timeout(
        Duration::from_secs(30),
        h.post("/v1/messages", messages(true)),
    )
    .await
    .unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(String::from_utf8_lossy(&body).contains("rescued"));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(rb.count(), 1);
    assert!(rows(&h, "first_output_timeout").is_empty());
    // The first target's own timeout (not clamped) still counts against it.
    let now = h.router.now();
    assert!(
        h.router
            .locks()
            .get(&api_model_key("slow", MODEL), now)
            .is_some()
    );
}

/// T4: with the deadline off (`0`), the same hang ends in today's
/// every-target-failed 503 once the per-attempt budget runs out; with a
/// deadline that never passes, every target failing first keeps that same
/// answer.
#[tokio::test]
async fn deadline_off_or_not_reached_keeps_the_every_target_failed_503() {
    for deadline in [0, 30] {
        let rec = Recorder::default();
        let base = hanging_upstream(rec.clone()).await;
        let h = Harness::new(&config(deadline, &[("slow", &base, Some(1))]));
        let (status, _, v, took) = post_bounded(&h, "/v1/messages", messages(true)).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "deadline {deadline}: {v}"
        );
        assert_eq!(v["error"]["type"], "overloaded_error", "{v}");
        assert!(took < Duration::from_secs(10), "{took:?}");
        assert_eq!(
            rows(&h, "all_targets_failed").len(),
            1,
            "deadline {deadline}"
        );
        assert!(
            rows(&h, "first_output_timeout").is_empty(),
            "deadline {deadline}"
        );
        let now = h.router.now();
        assert!(
            h.router
                .locks()
                .get(&api_model_key("slow", MODEL), now)
                .is_some()
        );
        assert_eq!(rec.count(), 1);
    }
}

/// T5: a stream that commits before the deadline and keeps going past it
/// ends as a full, clean 200.
#[tokio::test]
async fn a_committed_stream_outlives_the_deadline() {
    let first = format!(
        "{MESSAGE_START}\
event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"early \"}}}}\n\n"
    );
    let rest = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"late\"}}\n\n\
event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let base = spawn(Router::new().route(
        "/v1/messages",
        post(move || {
            let first = first.clone();
            async move {
                let s = futures::stream::once(async move {
                    Ok::<Bytes, std::io::Error>(Bytes::from(first))
                })
                .chain(futures::stream::once(async move {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    Ok::<Bytes, std::io::Error>(Bytes::from(rest))
                }));
                let mut r = Response::new(Body::from_stream(s));
                r.headers_mut()
                    .insert("content-type", "text/event-stream".parse().unwrap());
                r
            }
        }),
    ))
    .await;
    let h = Harness::new(&config(2, &[("p", &base, None)]));
    let started = Instant::now();
    let (status, _, body) = tokio::time::timeout(
        Duration::from_secs(30),
        h.post("/v1/messages", messages(true)),
    )
    .await
    .unwrap();
    assert_eq!(status, 200);
    assert!(started.elapsed() >= Duration::from_secs(3));
    let f = frames(&body);
    let text: String = f
        .iter()
        .filter_map(|(_, d)| d["delta"]["text"].as_str())
        .collect();
    assert_eq!(text, "early late");
    assert!(
        f.iter().any(|(e, _)| e.as_deref() == Some("message_stop")),
        "{f:?}"
    );
    assert!(
        !f.iter().any(|(e, _)| e.as_deref() == Some("error")),
        "{f:?}"
    );
    assert!(rows(&h, "first_output_timeout").is_empty());
    assert!(h.db.recent_errors(10).unwrap().is_empty());
}

/// T7: a non-streaming request to an upstream that never answers gets the
/// deadline's 504 as JSON.
#[tokio::test]
async fn non_streaming_request_to_a_silent_upstream_gets_a_504_json() {
    let base =
        spawn(Router::new().route("/v1/messages", post(std::future::pending::<Response>))).await;
    let h = Harness::new(&config(2, &[("silent", &base, None)]));
    let (status, headers, v, took) = post_bounded(&h, "/v1/messages", messages(false)).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{v}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_deadline_headers(&headers);
    assert_eq!(v["type"], "error", "{v}");
    assert_eq!(v["error"]["type"], "timeout_error", "{v}");
    assert_eq!(v["error"]["message"], deadline_message(2));
    let r = rows(&h, "first_output_timeout");
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0].status, Some(504));
}

/// Stop: once the deadline passes on the first target, the remaining
/// targets are never tried.
#[tokio::test]
async fn the_deadline_stops_failover_before_the_remaining_targets() {
    let base_a = hanging_upstream(Recorder::default()).await;
    let rb = Recorder::default();
    let base_b = spawn(Router::new().route(
        "/v1/messages",
        post({
            let r = rb.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                sse(anthropic_text_sse("late"))
            }
        }),
    ))
    .await;
    let h = Harness::new(&config(
        2,
        &[("slow", &base_a, None), ("good", &base_b, None)],
    ));
    let (status, _, v, took) = post_bounded(&h, "/v1/messages", messages(true)).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{v}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(rb.count(), 0, "no target is tried after the deadline");
}
