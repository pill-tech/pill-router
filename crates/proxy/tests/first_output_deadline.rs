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

/// `status` headers and the start of a JSON error body at once, then never
/// another byte: the router reads the body until its (clamped) deadline.
fn stalled_error(status: u16, first: &'static str) -> Response {
    let s = futures::stream::once(async move { Ok::<Bytes, std::io::Error>(Bytes::from(first)) })
        .chain(futures::stream::pending());
    let mut r = Response::new(Body::from_stream(s));
    *r.status_mut() = StatusCode::from_u16(status).unwrap();
    r.headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    r
}

/// P2-1: a media host that answers each part, slowly (2 s a part, well
/// inside the 15 s per-part timeout), for a target that takes images only
/// inline. The 504 comes at the 2 s deadline, not after all three parts
/// (6 s); the target is never sent anything and keeps no lock or row.
#[tokio::test]
async fn a_slow_media_prefetch_is_cut_at_the_deadline() {
    let fetched = Recorder::default();
    let mut img = Router::new();
    for n in 1..=3 {
        let f = fetched.clone();
        img = img.route(
            &format!("/{n}.png"),
            axum::routing::get(move || {
                let f = f.clone();
                async move {
                    f.record(&HeaderMap::new(), &Bytes::new());
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    ([("content-type", "image/png")], vec![1u8, 2, 3])
                }
            }),
        );
    }
    let img_base = spawn(img).await;
    let rec = Recorder::default();
    let base = spawn(Router::new().route(
        "/v1/messages",
        post({
            let r = rec.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                sse(anthropic_text_sse("seen"))
            }
        }),
    ))
    .await;
    let toml = config(2, &[("p", &base, None)]).replace(
        "[[models]]",
        "[api_providers.transforms]\ninline_remote_images = true\n[[models]]",
    );
    let h = Harness::new(&toml);
    let image = |n: u8| json!({"type": "image", "source": {"type": "url", "url": format!("{img_base}/{n}.png")}});
    let body = json!({"model": MODEL, "max_tokens": 8, "stream": true,
    "messages": [{"role": "user", "content": [
        {"type": "text", "text": "x"}, image(1), image(2), image(3)
    ]}]});
    let (status, headers, v, took) = post_bounded(&h, "/v1/messages", body).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{v}");
    assert!(took >= Duration::from_millis(1900), "{took:?}");
    assert!(took < Duration::from_millis(3500), "{took:?}");
    assert_deadline_headers(&headers);
    assert_eq!(v["error"]["message"], deadline_message(2), "{v}");
    assert!(fetched.count() < 3, "the last part is never fetched");
    assert_eq!(rec.count(), 0, "nothing is sent past the deadline");
    let r = rows(&h, "first_output_timeout");
    assert_eq!(r.len(), 1, "{r:?}");
    assert!(r[0].message.contains("fetching remote media"), "{:?}", r[0]);
    // Neither the client's 400 nor the target's fault: no other row, no lock.
    let all = h.db.recent_errors(100).unwrap();
    assert_eq!(all.len(), 1, "{all:?}");
    let now = h.router.now();
    assert!(
        h.router
            .locks()
            .get(&api_model_key("p", MODEL), now)
            .is_none()
    );
    assert!(h.router.locks().get("api:p", now).is_none());
}

/// The same for the images of a Responses body, which are inlined where they
/// are.
#[tokio::test]
async fn a_slow_image_in_a_responses_body_is_cut_at_the_deadline() {
    let fetched = Recorder::default();
    let image = axum::routing::get({
        let f = fetched.clone();
        move || async move {
            f.record(&HeaderMap::new(), &Bytes::new());
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
    });
    let img_base = spawn(Router::new().route("/1.png", image)).await;
    let rec = Recorder::default();
    let base = hanging_upstream(rec.clone()).await;
    let toml = config(2, &[("p", &base, None)])
        .replace("anthropic_messages", "openai_responses")
        .replace(
            "[[models]]",
            "[api_providers.transforms]\ninline_remote_images = true\n[[models]]",
        );
    let h = Harness::new(&toml);
    // An item only a passed-through body keeps.
    let body = json!({"model": MODEL, "input": [
        {"type": "compaction", "encrypted_content": "zzz"},
        {"role": "user", "content": [
            {"type": "input_image", "image_url": format!("{img_base}/1.png")}]}]});
    let (status, headers, v, took) = post_bounded(&h, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{v}");
    assert!(took < Duration::from_millis(3500), "{took:?}");
    assert_deadline_headers(&headers);
    assert_eq!((fetched.count(), rec.count()), (1, 0));
    let all = h.db.recent_errors(100).unwrap();
    assert_eq!(all.len(), 1, "{all:?}");
    assert!(all[0].message.contains("fetching remote media"), "{all:?}");
    assert!(h.router.locks().snapshot(h.router.now()).is_empty());
}

/// P2-2: a key's 401 whose body runs to the 2 s deadline is handled after
/// it; the next key's send is never made (one upstream hit in all), and the
/// client gets the 504. Its row carries the next key's guarded send (the
/// headers timeout), so the loop did reach that key rather than stop at
/// the 401.
#[tokio::test]
async fn no_next_key_is_sent_once_the_deadline_has_passed() {
    let rec = Recorder::default();
    let base = spawn(Router::new().route(
        "/v1/messages",
        post({
            let r = rec.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                stalled_error(
                    401,
                    r#"{"type":"error","error":{"type":"authentication_error","message":"invalid key"}}"#,
                )
            }
        }),
    ))
    .await;
    let h = Harness::new(&config(2, &[("p", &base, None)]));
    h.add_key("p", "sk-first-key-0001");
    h.add_key("p", "sk-second-key-0002");
    let (status, _, v, took) = post_bounded(&h, "/v1/messages", messages(true)).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{v}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    // Give a send that slipped out a moment to land before counting.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rec.count(), 1, "the second key is never sent");
    let r = rows(&h, "first_output_timeout");
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(
        r[0].message, "timed out waiting for upstream response headers",
        "{:?}",
        r[0]
    );
}

/// M1: a 503 whose headers came in time but whose body ran to the 2 s
/// deadline is the target's own answer, not the deadline's: it is
/// penalized (lock and error row) even though the wait was clamped and
/// under 60 s.
#[tokio::test]
async fn a_503_handled_after_the_deadline_is_still_penalized() {
    let base = spawn(Router::new().route(
        "/v1/messages",
        post(|| async {
            stalled_error(
                503,
                r#"{"type":"error","error":{"type":"overloaded_error","message":"overloaded"}}"#,
            )
        }),
    ))
    .await;
    let h = Harness::new(&config(2, &[("p", &base, None)]));
    let (status, _, v, took) = post_bounded(&h, "/v1/messages", messages(true)).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{v}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    let now = h.router.now();
    assert!(
        h.router
            .locks()
            .get(&api_model_key("p", MODEL), now)
            .is_some(),
        "a 503 locks its target as always"
    );
    let all = h.db.recent_errors(100).unwrap();
    assert!(
        all.iter()
            .any(|e| e.target.as_deref() == Some("api:p") && e.status == Some(503)),
        "{all:?}"
    );
}

/// M3-i: a non-streaming chat request translated from an Anthropic stream
/// commits before the deadline and finishes after it: the drained reply is
/// served in full, never the 504.
#[tokio::test]
async fn a_committed_non_stream_drain_outlives_the_deadline() {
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
    let chat = json!({"model": MODEL, "stream": false, "max_tokens": 8,
        "messages": [{"role": "user", "content": "x"}]});
    let (status, _, v, took) = post_bounded(&h, "/v1/chat/completions", chat).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(took >= Duration::from_secs(3), "{took:?}");
    assert_eq!(v["choices"][0]["message"]["content"], "early late", "{v}");
    assert!(rows(&h, "first_output_timeout").is_empty());
    assert!(h.db.recent_errors(10).unwrap().is_empty());
}

/// M4: a deadline too large to represent is off, never a panic.
#[tokio::test]
async fn a_huge_deadline_is_off_not_a_panic() {
    let base = spawn(Router::new().route(
        "/v1/messages",
        post(|| async { sse(anthropic_text_sse("fine")) }),
    ))
    .await;
    let h = Harness::new(&config(i64::MAX as u64, &[("p", &base, None)]));
    let (status, _, body) = tokio::time::timeout(
        Duration::from_secs(30),
        h.post("/v1/messages", messages(true)),
    )
    .await
    .unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(String::from_utf8_lossy(&body).contains("fine"));
}

/// A harness backend that counts its turns and answers each with text.
#[derive(Clone, Default)]
struct CountingHarness {
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl pill_router_proxy::SubscriptionBackend for CountingHarness {
    async fn execute(
        &self,
        _account: &pill_router_core::AccountConfig,
        _req: &pill_router_proxy::CanonicalRequest,
        _ctx: &pill_router_proxy::ExecContext,
    ) -> Result<pill_router_proxy::CanonicalStream, pill_router_proxy::ExecError> {
        use pill_router_proxy::StreamEvent;
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let evs: Vec<Result<StreamEvent, pill_router_proxy::ExecError>> = vec![
            Ok(StreamEvent::MessageStart {
                id: None,
                model: None,
            }),
            Ok(StreamEvent::TextDelta {
                text: "via acp".into(),
            }),
            Ok(StreamEvent::Stop {
                reason: "end_turn".into(),
            }),
        ];
        Ok(futures::stream::iter(evs).boxed())
    }
}

/// m3: Anthropic's terse OAuth 429 whose body runs to the 2 s deadline is
/// handled after it. The harness is not tried, no
/// `oauth_terse_429_fallback` row is written and the healthy account is not
/// locked; the client gets the deadline's 504 with the 429 as its detail.
#[tokio::test]
async fn a_terse_429_after_the_deadline_takes_no_harness_fallback_and_no_lock() {
    use pill_router_core::{OAuthCredential, SubscriptionProvider};
    let rec = Recorder::default();
    let base = spawn(Router::new().route(
        "/v1/messages",
        post({
            let r = rec.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                stalled_error(
                    429,
                    r#"{"type":"error","error":{"type":"rate_limit_error","message":"Error"}}"#,
                )
            }
        }),
    ))
    .await;
    let toml = format!(
        r#"
        [server]
        first_output_deadline_secs = 2
        [pollers]
        anthropic_base_url = "{base}"
        [[accounts]]
        id = "a"
        provider = "claude_code"
        http_oauth_enabled = true
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        "#
    );
    let backend = CountingHarness::default();
    let h = Harness::with(
        &toml,
        HarnessOpts {
            backend: Some(std::sync::Arc::new(backend.clone())),
            ..Default::default()
        },
    );
    h.db.upsert_account("a", SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-deadline-acct-a-0001".into(),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "a", &cred.to_secret(), None)
        .unwrap();

    let (status, headers, v, took) = post_bounded(&h, "/v1/messages", messages(true)).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{v}");
    assert!(took >= Duration::from_millis(1900), "{took:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_deadline_headers(&headers);
    assert_eq!(v["error"]["message"], deadline_message(2), "{v}");
    assert_eq!(rec.count(), 1, "one HTTP OAuth send");
    assert_eq!(
        backend.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no harness turn after the deadline"
    );
    assert!(rows(&h, "oauth_terse_429_fallback").is_empty());
    let all = h.db.recent_errors(100).unwrap();
    assert_eq!(all.len(), 1, "only the deadline's row: {all:?}");
    assert_eq!(all[0].kind, "first_output_timeout", "{all:?}");
    assert!(all[0].message.contains("rate_limit_error"), "{:?}", all[0]);
    let now = h.router.now();
    for key in ["acct:a".to_owned(), format!("acct:a:{MODEL}")] {
        assert!(h.router.locks().get(&key, now).is_none(), "{key} locked");
    }
    assert!(
        !h.state
            .terse_oauth_memo
            .is_active("a", MODEL, h.router.now()),
        "no harness serve, so no memo"
    );
}
