//! Claude 5.6 streams its reasoning summary only once the reasoning ends;
//! until then it sends an empty `thinking_delta` about once a second (with
//! `estimated_tokens` only under an opt-in beta). A think longer than the
//! target's first-progress wait
//! must still be served: the keepalives are progress (the reply commits on
//! the first one) and keep the idle timer from firing.

mod common;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::post;
use common::*;
use serde_json::{Value, json};
use std::time::Duration;

const MODEL: &str = "claude-opus-5-6";

/// Frames of a 5.6 reply that thinks silently for `keepalives` beats of
/// `beat` each, then signs its thinking and answers `ok`.
fn slow_think(keepalives: usize, beat: Duration, counted: bool) -> Response {
    let ev = |v: Value| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap());
    let mut frames: Vec<(Duration, String)> = vec![
        (
            Duration::ZERO,
            ev(
                json!({"type": "message_start", "message": {"id": "msg_1", "model": MODEL,
                "usage": {"input_tokens": 3}}}),
            ),
        ),
        (
            Duration::ZERO,
            ev(json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": ""}})),
        ),
    ];
    for i in 0..keepalives {
        let mut delta = json!({"type": "thinking_delta", "thinking": ""});
        if counted {
            delta["estimated_tokens"] = json!(100 * (i + 1));
        }
        frames.push((
            beat,
            ev(json!({"type": "content_block_delta", "index": 0, "delta": delta})),
        ));
    }
    for v in [
        json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "signature_delta", "signature": "sig-long"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "text_delta", "text": "ok"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
            "usage": {"output_tokens": 9}}),
        json!({"type": "message_stop"}),
    ] {
        frames.push((Duration::ZERO, ev(v)));
    }
    let stream = futures::stream::unfold(frames.into_iter(), |mut it| async move {
        let (wait, frame) = it.next()?;
        tokio::time::sleep(wait).await;
        Some((Ok::<Bytes, std::io::Error>(Bytes::from(frame)), it))
    });
    let mut r = Response::new(Body::from_stream(stream));
    r.headers_mut()
        .insert("content-type", "text/event-stream".parse().unwrap());
    r
}

/// `counted`: keepalives carry the beta's `estimated_tokens`; else bare,
/// as 5.6 sends them by default.
fn upstream(rec: Recorder, counted: bool) -> Router {
    Router::new().route(
        "/v1/messages",
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                // 2.4 s of silent thinking against a 1 s first-progress and
                // idle wait.
                slow_think(8, Duration::from_millis(300), counted)
            }
        }),
    )
}

fn config(base: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "a"
        dialect = "anthropic_messages"
        base_url = "{base}"
        timeout_secs = 1

        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["a"] }}
        "#
    )
}

#[tokio::test]
async fn a_long_silent_think_is_served_on_a_translated_stream() {
    for counted in [false, true] {
        long_think_on_chat(counted).await;
    }
}

async fn long_think_on_chat(counted: bool) {
    let rec = Recorder::default();
    let base = spawn(upstream(rec.clone(), counted)).await;
    let h = Harness::new(&config(&base));
    let (status, _, body) = h
        .post(
            "/v1/chat/completions",
            json!({"model": MODEL, "stream": true, "reasoning_effort": "xhigh",
                   "messages": [{"role": "user", "content": "think hard"}]}),
        )
        .await;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(status, 200, "{text}");
    assert_eq!(rec.count(), 1, "never retried or failed over");
    assert!(text.contains("\"content\":\"ok\""), "{text}");
    // No broken frames: every data line is whole JSON or `[DONE]`.
    for line in text.lines().filter_map(|l| l.strip_prefix("data: ")) {
        assert!(
            line == "[DONE]" || serde_json::from_str::<Value>(line).is_ok(),
            "{line}"
        );
    }
    assert!(
        h.db.recent_errors(10).unwrap().is_empty(),
        "{:?}",
        h.db.recent_errors(10).unwrap()
    );
}

#[tokio::test]
async fn a_long_silent_think_is_served_on_passthrough_with_its_keepalives() {
    let rec = Recorder::default();
    let base = spawn(upstream(rec.clone(), false)).await;
    let h = Harness::new(&config(&base));
    let (status, _, body) = h
        .post(
            "/v1/messages",
            json!({"model": MODEL, "max_tokens": 64000, "stream": true,
                   "thinking": {"type": "adaptive"}, "output_config": {"effort": "xhigh"},
                   "messages": [{"role": "user", "content": "think hard"}]}),
        )
        .await;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(status, 200, "{text}");
    assert_eq!(rec.count(), 1);
    // The upstream keepalives reach the client as sent.
    assert_eq!(
        text.matches("\"thinking_delta\",\"thinking\":\"\"").count(),
        8,
        "{text}"
    );
    assert!(
        text.contains("sig-long") && text.contains("\"ok\""),
        "{text}"
    );
}
