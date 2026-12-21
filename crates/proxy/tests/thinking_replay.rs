//! Replayed thinking on Claude 5.5 / 5.6. A thinking block goes back to the
//! upstream as the client sent it, whichever account or model it came from
//! (the API drops a block it cannot use, with no error), empty-text blocks
//! included. An upstream `400` that refuses replayed thinking because the
//! conversation before it changed ("bound to a different conversation") is
//! recovered once on the same target: first with
//! `thinking.block_binding.prefix_mismatch_behavior: "drop_block"` and its
//! beta, else, if that is refused too, with every thinking block removed.
//! The reply says so in `x-pill-router-route-switch-reason`, and the ledger
//! records `thinking_replay_rejected`.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use pill_router_core::{OAuthCredential, SubscriptionProvider};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const BOUND_400: &str = "messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation.";
const BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
const SWITCH_REASON: &str = "x-pill-router-route-switch-reason";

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

/// A follow-up turn from an Anthropic client: the earlier thinking (text
/// `text`, signed `sig`; empty text is how omitted thinking comes back), a
/// tool call and its result, with adaptive thinking at `high`.
fn follow_up(model: &str, text: &str, sig: &str) -> Value {
    json!({
        "model": model,
        "max_tokens": 1000,
        "stream": true,
        "thinking": {"type": "adaptive", "display": "omitted"},
        "output_config": {"effort": "high"},
        "messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": text, "signature": sig},
                {"type": "redacted_thinking", "data": "opaque"},
                {"type": "tool_use", "id": "tu_1", "name": "run", "input": {"cmd": "ls"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu_1", "content": "a.txt"}
            ]}
        ]
    })
}

fn assistant_blocks(body: &Value) -> Vec<String> {
    body["messages"][1]["content"]
        .as_array()
        .map(|c| {
            c.iter()
                .map(|b| b["type"].as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default()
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

fn drop_block(body: &Value) -> bool {
    body["thinking"]["block_binding"] == json!({"prefix_mismatch_behavior": "drop_block"})
}

fn beta(h: &HeaderMap) -> String {
    h.get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

fn mock(
    rec: Recorder,
    reply: impl Fn(&Value, &HeaderMap) -> axum::response::Response + Clone + Send + Sync + 'static,
) -> Router {
    Router::new().route(
        "/v1/messages",
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            let reply = reply.clone();
            async move {
                rec.record(&h, &b);
                let body: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
                reply(&body, &h)
            }
        }),
    )
}

fn error_400(message: &str) -> axum::response::Response {
    json_resp(
        400,
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": message}}),
    )
}

/// Refuses thinking unless the body asks for `drop_block` with its beta.
fn binding_upstream(body: &Value, h: &HeaderMap) -> axum::response::Response {
    if !has_thinking_block(body) || (drop_block(body) && beta(h).contains(BINDING_BETA)) {
        sse(anthropic_text_sse("ok"))
    } else {
        error_400(BOUND_400)
    }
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
async fn thinking_from_another_account_goes_back_as_sent() {
    for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
        // `a` answers the first turn with signed thinking, then fails, so
        // the follow-up fails over to `b`.
        let rec_a = Recorder::default();
        let rec_b = Recorder::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let m = model.to_string();
        let base_a = spawn(mock(rec_a.clone(), move |_, _| {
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
        let base_b = spawn(mock(rec_b.clone(), |_, _| sse(anthropic_text_sse("ok")))).await;
        let h = Harness::new(&two_tier_config(model, &base_a, &base_b));
        let (status, _, _) = h
            .post(
                "/v1/chat/completions",
                json!({"model": model, "stream": true,
                       "messages": [{"role": "user", "content": "q"}]}),
            )
            .await;
        assert_eq!(status, 200, "{model}");

        let (status, _, _) = h
            .post("/v1/messages", follow_up(model, "plan", "sig-a"))
            .await;
        assert_eq!(status, 200, "{model}");
        assert_eq!(rec_b.count(), 1, "{model}");
        let to_b = rec_b.last_body();
        assert_eq!(
            assistant_blocks(&to_b),
            ["thinking", "redacted_thinking", "tool_use"],
            "{model}: {to_b}"
        );
        assert_eq!(to_b["messages"][1]["content"][0]["signature"], "sig-a");
        assert_eq!(
            to_b["thinking"],
            json!({"type": "adaptive", "display": "omitted"})
        );
        assert!(replay_rows(&h).is_empty(), "{model}");
    }
}

#[tokio::test]
async fn empty_text_thinking_is_replayed_as_sent() {
    for model in ["claude-opus-5-6", "claude-sonnet-5-6", "claude-opus-5-5"] {
        let rec = Recorder::default();
        let base = spawn(mock(rec.clone(), |_, _| sse(anthropic_text_sse("ok")))).await;
        let h = Harness::new(&one_provider_config(model, &base));
        let (status, _, _) = h
            .post("/v1/messages", follow_up(model, "", "sig-omitted"))
            .await;
        assert_eq!(status, 200, "{model}");
        let sent = rec.last_body();
        assert_eq!(
            assistant_blocks(&sent),
            ["thinking", "redacted_thinking", "tool_use"],
            "{model}: {sent}"
        );
        assert_eq!(sent["messages"][1]["content"][0]["thinking"], "");
        assert_eq!(
            sent["messages"][1]["content"][0]["signature"],
            "sig-omitted"
        );
    }
}

#[tokio::test]
async fn a_refused_replay_is_recovered_once_with_drop_block() {
    for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
        let rec = Recorder::default();
        let base = spawn(mock(rec.clone(), binding_upstream)).await;
        let h = Harness::new(&one_provider_config(model, &base));
        let (status, headers, body) = h
            .post_with(
                "/v1/messages",
                follow_up(model, "plan", "sig-a"),
                &[("anthropic-beta", "client-beta-2026-01-01")],
            )
            .await;
        assert_eq!(status, 200, "{model}: {}", String::from_utf8_lossy(&body));
        assert_eq!(
            headers[SWITCH_REASON], "thinking_replay_rejected",
            "{model}"
        );
        let bodies = rec.bodies.lock().clone();
        let sent_headers = rec.headers.lock().clone();
        assert_eq!(bodies.len(), 2, "{model}");
        assert!(!drop_block(&bodies[0]));
        assert!(!beta(&sent_headers[0]).contains(BINDING_BETA));
        // The retry keeps every block and the client's settings, adds
        // drop_block, and its beta beside the client's.
        assert!(drop_block(&bodies[1]), "{}", bodies[1]);
        assert_eq!(bodies[1]["thinking"]["display"], "omitted");
        assert_eq!(bodies[1]["output_config"]["effort"], "high");
        assert_eq!(
            assistant_blocks(&bodies[1]),
            ["thinking", "redacted_thinking", "tool_use"]
        );
        let b = beta(&sent_headers[1]);
        assert!(
            b.contains(BINDING_BETA) && b.contains("client-beta-2026-01-01"),
            "{b}"
        );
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
async fn a_refused_drop_block_falls_back_to_removing_thinking_once() {
    let rec = Recorder::default();
    // Refuses replayed thinking, and the binding beta too.
    let base = spawn(mock(rec.clone(), |body, h| {
        if beta(h).contains(BINDING_BETA) {
            error_400("anthropic-beta: unknown beta thinking-binding-controls-2026-08-01")
        } else if has_thinking_block(body) {
            error_400(BOUND_400)
        } else {
            sse(anthropic_text_sse("ok"))
        }
    }))
    .await;
    let h = Harness::new(&one_provider_config("claude-opus-5-6", &base));
    let (status, headers, _) = h
        .post(
            "/v1/messages",
            follow_up("claude-opus-5-6", "plan", "sig-a"),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(headers[SWITCH_REASON], "thinking_replay_rejected");
    let bodies = rec.bodies.lock().clone();
    let sent_headers = rec.headers.lock().clone();
    assert_eq!(bodies.len(), 3);
    assert!(drop_block(&bodies[1]));
    // The last resort: no blocks, no binding, no beta, never `disabled`;
    // a model that thinks by default keeps its thinking settings.
    let last = &bodies[2];
    assert!(!has_thinking_block(last), "{last}");
    assert!(!drop_block(last));
    assert!(!beta(&sent_headers[2]).contains(BINDING_BETA));
    assert_eq!(
        last["thinking"],
        json!({"type": "adaptive", "display": "omitted"})
    );
    assert_eq!(last["output_config"]["effort"], "high");
    assert!(!last.to_string().contains("disabled"));
    assert_eq!(replay_rows(&h).len(), 1);
}

#[tokio::test]
async fn the_strip_keeps_the_binding_beta_a_client_sent_itself() {
    let rec = Recorder::default();
    let calls = Arc::new(AtomicUsize::new(0));
    // The thinking refused, then the drop_block resend refused for something
    // else, then the strip served.
    let base = spawn(mock(rec.clone(), move |_, _| {
        match calls.fetch_add(1, Ordering::SeqCst) {
            0 => error_400(BOUND_400),
            1 => error_400("tools.0: something else"),
            _ => sse(anthropic_text_sse("ok")),
        }
    }))
    .await;
    let h = Harness::new(&one_provider_config("claude-opus-5-6", &base));
    let client_betas = format!("client-beta-2026-01-01,{BINDING_BETA}");
    let (status, _, _) = h
        .post_with(
            "/v1/messages",
            follow_up("claude-opus-5-6", "plan", "sig-a"),
            &[("anthropic-beta", client_betas.as_str())],
        )
        .await;
    assert_eq!(status, 200);
    let bodies = rec.bodies.lock().clone();
    let sent_headers = rec.headers.lock().clone();
    assert_eq!(bodies.len(), 3);
    assert!(drop_block(&bodies[1]));
    assert!(!has_thinking_block(&bodies[2]) && !drop_block(&bodies[2]));
    for h in &sent_headers {
        let b = beta(h);
        assert_eq!(b.matches(BINDING_BETA).count(), 1, "{b}");
        assert!(b.contains("client-beta-2026-01-01"), "{b}");
    }
}

#[tokio::test]
async fn the_recovery_is_bounded() {
    let rec = Recorder::default();
    let base = spawn(mock(rec.clone(), |_, _| error_400(BOUND_400))).await;
    let h = Harness::new(&one_provider_config("claude-opus-5-6", &base));
    let (status, _, _) = h
        .post(
            "/v1/messages",
            follow_up("claude-opus-5-6", "plan", "sig-a"),
        )
        .await;
    assert_ne!(status, 200);
    // The request, the drop_block retry, the strip retry: no more.
    assert_eq!(rec.count(), 3);
    assert_eq!(replay_rows(&h).len(), 1);
}

#[tokio::test]
async fn other_400s_and_a_clients_own_binding_get_no_recovery() {
    let rec = Recorder::default();
    let base = spawn(mock(rec.clone(), |_, _| error_400("max_tokens: too large"))).await;
    let h = Harness::new(&one_provider_config("claude-opus-5-6", &base));
    let (status, _, _) = h
        .post(
            "/v1/messages",
            follow_up("claude-opus-5-6", "plan", "sig-a"),
        )
        .await;
    assert_ne!(status, 200);
    assert_eq!(rec.count(), 1);
    assert!(replay_rows(&h).is_empty());

    // A client that set its own block_binding gets the refusal it asked for,
    // its binding untouched.
    let rec = Recorder::default();
    let base = spawn(mock(rec.clone(), |_, _| error_400(BOUND_400))).await;
    let h = Harness::new(&one_provider_config("claude-opus-5-6", &base));
    let mut req = follow_up("claude-opus-5-6", "plan", "sig-a");
    req["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior": "error"});
    let (status, _, _) = h.post("/v1/messages", req).await;
    assert_ne!(status, 200);
    assert_eq!(rec.count(), 1);
    assert_eq!(
        rec.last_body()["thinking"]["block_binding"],
        json!({"prefix_mismatch_behavior": "error"})
    );
}

#[tokio::test]
async fn a_claude_code_seat_recovers_a_refused_replay_with_drop_block() {
    let rec = Recorder::default();
    let base = spawn(mock(rec.clone(), binding_upstream)).await;
    let toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{base}"
        [[accounts]]
        id = "cc"
        provider = "claude_code"
        http_oauth_enabled = true
        [[models]]
        model = "claude-opus-5-6"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        "#
    );
    let h = Harness::new(&toml);
    h.db.upsert_account("cc", SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-oauth-test-0001".into(),
        account_ref: Some("org-123".into()),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "cc", &cred.to_secret(), None)
        .unwrap();
    let (status, headers, body) = h
        .post(
            "/v1/messages",
            follow_up("claude-opus-5-6", "plan", "sig-a"),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(headers[SWITCH_REASON], "thinking_replay_rejected");
    let bodies = rec.bodies.lock().clone();
    let sent_headers = rec.headers.lock().clone();
    assert_eq!(bodies.len(), 2);
    assert!(drop_block(&bodies[1]));
    assert_eq!(
        assistant_blocks(&bodies[1]),
        ["thinking", "redacted_thinking", "tool_use"]
    );
    // The seat's own OAuth beta stays beside the binding one.
    let b = beta(&sent_headers[1]);
    assert!(
        b.contains(BINDING_BETA) && b.contains("oauth-2025-04-20"),
        "{b}"
    );
    let rows = replay_rows(&h);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].target.as_deref(), Some("acct:cc"));
}
