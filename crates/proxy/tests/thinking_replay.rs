//! Claude 5.5 and later bind a thinking block to the account and model that
//! wrote it. A captured block is replayed only to that same target and model
//! (another target gets the conversation without it, and its effort, never
//! `thinking: disabled`); an upstream `400` that still refuses replayed
//! thinking as another conversation's is retried once on the same target
//! without it, and recorded as `thinking_replay_rejected`.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use pill_router_core::ModelFamily;
use pill_router_core::signatures::{SignatureNamespace, SignatureOrigin, signature_key};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const BOUND_400: &str = "messages.1.content.0: thinking block is bound to a different conversation and cannot be used here";

/// A reply with thinking `plan` signed `sig-a`, then text.
fn thinking_sse(model: &str) -> String {
    format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_a\",\"model\":\"{model}\",\"usage\":{{\"input_tokens\":3}}}}}}\n\n\
event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"thinking\",\"thinking\":\"\"}}}}\n\n\
event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"thinking_delta\",\"thinking\":\"plan\"}}}}\n\n\
event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"signature_delta\",\"signature\":\"sig-a\"}}}}\n\n\
event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":1,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{{\"type\":\"text_delta\",\"text\":\"ok\"}}}}\n\n\
event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":1}}\n\n\
event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":5}}}}\n\n\
event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    )
}

/// A follow-up turn from an Anthropic client: the earlier thinking (signed
/// `sig`), a tool call and its result, with adaptive thinking at `high`.
fn follow_up(model: &str, sig: &str) -> Value {
    json!({
        "model": model,
        "max_tokens": 1000,
        "stream": true,
        "thinking": {"type": "adaptive"},
        "output_config": {"effort": "high"},
        "messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "plan", "signature": sig},
                {"type": "tool_use", "id": "tu_1", "name": "run", "input": {"cmd": "ls"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu_1", "content": "a.txt"}
            ]}
        ]
    })
}

fn has_thinking_block(body: &Value) -> bool {
    body["messages"].as_array().into_iter().flatten().any(|m| {
        m["content"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|b| matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
    })
}

/// The body thinking was stripped from: no blocks, no `thinking` (the tool
/// turn lost its thinking), never `disabled`, and the client's effort kept.
fn assert_stripped_effort_only(body: &Value) {
    assert!(!has_thinking_block(body), "{body}");
    assert!(body.get("thinking").is_none(), "{body}");
    assert_eq!(body["output_config"]["effort"], "high", "{body}");
    let text = body.to_string();
    assert!(
        !text.contains("disabled") && !text.contains("budget_tokens"),
        "{text}"
    );
}

fn mock(
    rec: Recorder,
    reply: impl Fn(&Value) -> axum::response::Response + Clone + Send + Sync + 'static,
) -> Router {
    Router::new().route(
        "/v1/messages",
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            let reply = reply.clone();
            async move {
                rec.record(&h, &b);
                let body: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
                reply(&body)
            }
        }),
    )
}

fn bound_400() -> axum::response::Response {
    json_resp(
        400,
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": BOUND_400}}),
    )
}

fn two_tier_config(model: &str, a: &str, b: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "a"
        dialect = "anthropic_messages"
        base_url = "{a}"

        [[api_providers]]
        id = "b"
        dialect = "anthropic_messages"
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

fn one_provider_config(model: &str, a: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "a"
        dialect = "anthropic_messages"
        base_url = "{a}"

        [[models]]
        model = "{model}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["a"] }}
        "#
    )
}

fn replay_rows(h: &Harness) -> Vec<pill_router_core::usage::ErrorEvent> {
    h.db.recent_errors(50)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "thinking_replay_rejected")
        .collect()
}

#[tokio::test]
async fn captured_thinking_goes_back_only_to_the_target_that_wrote_it() {
    for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
        // `a` answers the first turn with signed thinking, then fails, so
        // the follow-up fails over to `b`.
        let rec_a = Recorder::default();
        let rec_b = Recorder::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let m = model.to_string();
        let base_a = spawn(mock(rec_a.clone(), move |_| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                sse(thinking_sse(&m))
            } else {
                json_resp(
                    500,
                    json!({"type": "error", "error": {"type": "api_error", "message": "boom"}}),
                )
            }
        }))
        .await;
        let base_b = spawn(mock(rec_b.clone(), |_| sse(anthropic_text_sse("ok")))).await;
        let h = Harness::new(&two_tier_config(model, &base_a, &base_b));

        let (status, _, _) = h
            .post(
                "/v1/chat/completions",
                json!({"model": model, "stream": true,
                       "messages": [{"role": "user", "content": "q"}]}),
            )
            .await;
        assert_eq!(status, 200, "{model}");
        let ns = SignatureNamespace::Captured;
        assert_eq!(
            h.state
                .signatures
                .origin(ns, &signature_key("plan"), "sig-a"),
            Some(SignatureOrigin {
                target: "api:a".into(),
                model: model.into(),
            }),
            "{model}"
        );

        let (status, _, _) = h.post("/v1/messages", follow_up(model, "sig-a")).await;
        assert_eq!(status, 200, "{model}");
        // `a` (the target that wrote it) was sent the block as is.
        let to_a = rec_a.bodies.lock()[1].clone();
        assert!(has_thinking_block(&to_a), "{model}: {to_a}");
        assert_eq!(to_a["messages"][1]["content"][0]["signature"], "sig-a");
        assert_eq!(to_a["thinking"], json!({"type": "adaptive"}));
        // `b` (another account) gets it stripped, effort only.
        assert_eq!(rec_b.count(), 1, "{model}");
        assert_stripped_effort_only(&rec_b.last_body());
        assert!(replay_rows(&h).is_empty(), "{model}");
    }
}

#[tokio::test]
async fn thinking_from_another_model_is_stripped_before_sending() {
    let rec = Recorder::default();
    let base = spawn(mock(rec.clone(), |_| sse(anthropic_text_sse("ok")))).await;
    let h = Harness::new(&one_provider_config("claude-opus-5-6", &base));
    let ns = SignatureNamespace::Captured;
    // Captured on this provider, but from Sonnet 5.6.
    h.state
        .signatures
        .capture_from(
            ns,
            ModelFamily::Claude,
            &signature_key("plan"),
            "sig-a",
            Some(&SignatureOrigin {
                target: "api:a".into(),
                model: "claude-sonnet-5-6".into(),
            }),
        )
        .unwrap();
    let (status, _, _) = h
        .post("/v1/messages", follow_up("claude-opus-5-6", "sig-a"))
        .await;
    assert_eq!(status, 200);
    assert_eq!(rec.count(), 1);
    assert_stripped_effort_only(&rec.last_body());
}

#[tokio::test]
async fn a_bound_thinking_400_is_retried_once_on_the_same_target_without_thinking() {
    for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
        let rec = Recorder::default();
        // Refuses any replayed thinking, serves the rest.
        let base = spawn(mock(rec.clone(), |body| {
            if has_thinking_block(body) {
                bound_400()
            } else {
                sse(anthropic_text_sse("ok"))
            }
        }))
        .await;
        let h = Harness::new(&one_provider_config(model, &base));
        // Captured here, so it is sent; the upstream still refuses it.
        h.state
            .signatures
            .capture_from(
                SignatureNamespace::Captured,
                ModelFamily::Claude,
                &signature_key("plan"),
                "sig-a",
                Some(&SignatureOrigin {
                    target: "api:a".into(),
                    model: model.into(),
                }),
            )
            .unwrap();
        let (status, _, body) = h.post("/v1/messages", follow_up(model, "sig-a")).await;
        assert_eq!(status, 200, "{model}: {}", String::from_utf8_lossy(&body));
        let bodies = rec.bodies.lock().clone();
        assert_eq!(bodies.len(), 2, "{model}");
        assert!(has_thinking_block(&bodies[0]), "{model}");
        assert_stripped_effort_only(&bodies[1]);
        let rows = replay_rows(&h);
        assert_eq!(rows.len(), 1, "{model}");
        assert_eq!(rows[0].status, Some(400));
        assert_eq!(rows[0].target.as_deref(), Some("api:a"));
        assert!(!rows[0].message.contains("sig-a"), "{}", rows[0].message);
        // Not a target failure: nothing locked.
        assert!(h.router.locks().get("api:a", h.router.now()).is_none());
    }
}

#[tokio::test]
async fn the_thinking_retry_happens_once() {
    let rec = Recorder::default();
    let base = spawn(mock(rec.clone(), |_| bound_400())).await;
    let h = Harness::new(&one_provider_config("claude-opus-5-6", &base));
    h.state
        .signatures
        .capture_from(
            SignatureNamespace::Captured,
            ModelFamily::Claude,
            &signature_key("plan"),
            "sig-a",
            Some(&SignatureOrigin {
                target: "api:a".into(),
                model: "claude-opus-5-6".into(),
            }),
        )
        .unwrap();
    let (status, _, _) = h
        .post("/v1/messages", follow_up("claude-opus-5-6", "sig-a"))
        .await;
    assert_ne!(status, 200);
    assert_eq!(rec.count(), 2);
    assert_eq!(replay_rows(&h).len(), 1);
}

#[tokio::test]
async fn other_400s_are_not_retried_without_thinking() {
    let rec = Recorder::default();
    let base = spawn(mock(rec.clone(), |_| {
        json_resp(
            400,
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "max_tokens: too large"}}),
        )
    }))
    .await;
    let h = Harness::new(&one_provider_config("claude-opus-5-6", &base));
    h.state
        .signatures
        .capture_from(
            SignatureNamespace::Captured,
            ModelFamily::Claude,
            &signature_key("plan"),
            "sig-a",
            Some(&SignatureOrigin {
                target: "api:a".into(),
                model: "claude-opus-5-6".into(),
            }),
        )
        .unwrap();
    let (status, _, _) = h
        .post("/v1/messages", follow_up("claude-opus-5-6", "sig-a"))
        .await;
    assert_ne!(status, 200);
    assert_eq!(rec.count(), 1);
    assert!(replay_rows(&h).is_empty());
}
