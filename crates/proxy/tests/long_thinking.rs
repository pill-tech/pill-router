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
    config_for("anthropic_messages", base, 1)
}

fn config_for(dialect: &str, base: &str, timeout_secs: u64) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "a"
        dialect = "{dialect}"
        base_url = "{base}"
        timeout_secs = {timeout_secs}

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

/// The frames a Responses client gets from an upstream of `dialect`, after
/// checking what holds however long the upstream was quiet: no comment once
/// the reply has started, `sequence_number` without a gap, one
/// `response.in_progress`, and keepalives that hold nothing else.
async fn responses_frames(dialect: &str, app: Router) -> Vec<Value> {
    let base = spawn(app).await;
    let h = Harness::new(&config_for(dialect, &base, 10));
    h.add_key("a", "sk-test-a-0000000001");
    let (status, _, body) = h
        .post(
            "/v1/responses",
            json!({"model": MODEL, "stream": true, "reasoning": {"effort": "high"},
                   "input": "think hard"}),
        )
        .await;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(status, 200, "{text}");
    assert!(!text.contains(": keepalive\n\n"), "{text}");
    let frames: Vec<Value> = frames(&body).into_iter().map(|(_, v)| v).collect();
    for (n, f) in frames.iter().enumerate() {
        assert_eq!(f["sequence_number"], n, "{f}");
        if f["type"] == "keepalive" {
            assert_eq!(*f, json!({"type": "keepalive", "sequence_number": n}));
        }
    }
    assert_eq!(count(&frames, "response.in_progress"), 1);
    assert_eq!(count(&frames, "response.completed"), 1);
    frames
}

fn count(frames: &[Value], ty: &str) -> usize {
    frames.iter().filter(|f| f["type"] == ty).count()
}

/// How long the quiet tests are quiet: past one 15 s keepalive interval.
const QUIET_BEATS: usize = 17;
const BEAT: Duration = Duration::from_secs(1);

/// Some Responses clients time out on events and never see a comment, so a
/// long silent think sends them one.
#[tokio::test]
async fn a_long_silent_think_sends_a_responses_client_events() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async { slow_think(QUIET_BEATS, BEAT, false) }),
    );
    let frames = responses_frames("anthropic_messages", app).await;
    assert_eq!(count(&frames, "keepalive"), 1, "{frames:?}");
    // Nothing is made up about the reasoning.
    for ty in [
        "response.reasoning_summary_part.added",
        "response.reasoning_summary_text.delta",
    ] {
        assert_eq!(count(&frames, ty), 0, "{frames:?}");
    }
    assert_eq!(count(&frames, "response.output_text.delta"), 1);
}

/// The same while the arguments of a second tool call arrive and are held
/// behind an unfinished first one.
#[tokio::test]
async fn a_long_hold_of_a_second_call_sends_a_responses_client_events() {
    let call = |index: u64, start: bool, args: &str| {
        let mut tc = json!({"index": index, "function": {"arguments": args}});
        if start {
            tc["id"] = json!(format!("call_{index}"));
            tc["function"]["name"] = json!("f");
        }
        json!({"id": "c", "choices": [{"index": 0, "delta": {"tool_calls": [tc]}}]})
    };
    let mut chunks = vec![
        (Duration::ZERO, call(0, true, "{\"x\":")),
        (Duration::ZERO, call(1, true, "{\"y\":\"")),
    ];
    chunks.extend((0..QUIET_BEATS).map(|_| (BEAT, call(1, false, "z"))));
    chunks.push((Duration::ZERO, call(1, false, "\"}")));
    chunks.push((Duration::ZERO, call(0, false, "1}")));
    chunks.push((
        Duration::ZERO,
        json!({"id": "c", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
    ));
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let chunks = chunks.clone();
            async move {
                let stream = futures::stream::unfold(chunks.into_iter(), |mut it| async move {
                    let (wait, chunk) = it.next()?;
                    tokio::time::sleep(wait).await;
                    let frame = Bytes::from(format!("data: {chunk}\n\n"));
                    Some((Ok::<Bytes, std::io::Error>(frame), it))
                });
                let mut r = Response::new(Body::from_stream(stream));
                r.headers_mut()
                    .insert("content-type", "text/event-stream".parse().unwrap());
                r
            }
        }),
    );
    let frames = responses_frames("openai_chat", app).await;
    assert_eq!(count(&frames, "keepalive"), 1, "{frames:?}");
    let args: Vec<&str> = frames
        .iter()
        .filter(|f| f["type"] == "response.output_item.done")
        .map(|f| f["item"]["arguments"].as_str().unwrap())
        .collect();
    let second = format!("{{\"y\":\"{}\"}}", "z".repeat(QUIET_BEATS));
    assert_eq!(args, ["{\"x\":1}", second.as_str()]);
}
