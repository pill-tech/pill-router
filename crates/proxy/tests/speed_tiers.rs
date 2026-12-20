//! Speed tiers on the data plane: a requested speed reaches each upstream in
//! its own field (OpenAI `service_tier`, Anthropic `speed` plus the fast mode
//! beta, a Codex account's own catalog tier), standard is never sent, a 400
//! about the tier is retried once at standard on the same target, and every
//! reply to a request that asked for a speed says which one it ran at
//! (`x-pill-router-speed`, plus `speed_downgraded` when it differs).

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use common::*;
use pill_router_core::catalog::{
    DiscoveredModel, DiscoveredSourceKind, SPEED_WIRE_DEFAULT, SpeedTier,
};
use pill_router_core::{OAuthCredential, SubscriptionProvider};
use pill_router_proxy::BreakerState;
use pill_router_proxy::speed::{ANTHROPIC_FAST_MODE_BETA, HEADER_SPEED, SPEED_DOWNGRADED};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const GPT: &str = "gpt-x";
const CLAUDE: &str = "claude-opus-5-5";
const CODEX: &str = "gpt-6-sol";
const REASON: &str = "x-pill-router-route-switch-reason";

fn completion() -> Value {
    json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "created": 1,
        "model": GPT,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
    })
}

fn codex_sse() -> String {
    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_cx\",\"model\":\"gpt-6-sol\",\"status\":\"in_progress\",\"output\":[]}}\n\n\
event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[]}}\n\n\
event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"ok\"}\n\n\
event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}}\n\n\
event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_cx\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1,\"total_tokens\":4}}}\n\n"
        .to_string()
}

/// One mock for every upstream. While `reject` is set, a body carrying a
/// speed field (`service_tier` or `speed`) gets a 400 naming it.
struct Mock {
    base: String,
    chat: Recorder,
    messages: Recorder,
    codex: Recorder,
    reject: Arc<AtomicBool>,
}

fn speed_400(field: &str) -> Value {
    json!({"error": {
        "message": format!("Unsupported value for {field} on this model."),
        "type": "invalid_request_error"
    }})
}

async fn mock() -> Mock {
    let (chat, messages, codex) = (
        Recorder::default(),
        Recorder::default(),
        Recorder::default(),
    );
    let reject = Arc::new(AtomicBool::new(false));
    let route = |rec: Recorder, reply: fn() -> axum::response::Response| {
        let reject = reject.clone();
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            let reject = reject.clone();
            async move {
                rec.record(&h, &b);
                let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
                if reject.load(Ordering::SeqCst) {
                    for field in ["service_tier", "speed"] {
                        if v.get(field).is_some() {
                            return json_resp(400, speed_400(field));
                        }
                    }
                }
                reply()
            }
        })
    };
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            route(chat.clone(), || json_resp(200, completion())),
        )
        .route(
            "/v1/messages",
            route(messages.clone(), || sse(anthropic_text_sse("ok"))),
        )
        .route(
            "/backend-api/codex/responses",
            route(codex.clone(), || sse(codex_sse())),
        );
    Mock {
        base: spawn(app).await,
        chat,
        messages,
        codex,
        reject,
    }
}

fn harness(m: &Mock) -> Harness {
    let base = &m.base;
    let toml = format!(
        r#"
        [pollers]
        openai_base_url = "{base}"
        [[accounts]]
        id = "cx"
        provider = "codex"
        http_oauth_enabled = true
        [[api_providers]]
        id = "oa"
        dialect = "openai_chat"
        base_url = "{base}/v1"
        [api_providers.breaker]
        failure_threshold = 1
        cooldown_secs = 30
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{base}"
        [[models]]
        model = "{GPT}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        [[models]]
        model = "{CLAUDE}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["an"] }}
        [[models]]
        model = "{CODEX}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "codex", accounts = ["cx"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("oa", "sk-test-key-0001");
    h.add_key("an", "sk-test-key-0002");
    h.db.upsert_account("cx", SubscriptionProvider::Codex, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-oauth-test-0001".into(),
        account_ref: Some("org-123".into()),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "cx", &cred.to_secret(), None)
        .unwrap();
    // The Codex account lists standard and fast (as `priority`) only.
    let now = h.router.now();
    h.router.catalog().upsert_models([DiscoveredModel {
        source_kind: DiscoveredSourceKind::Subscription,
        source_id: "cx".into(),
        origin: Default::default(),
        model_id: CODEX.into(),
        display_name: None,
        image_generation: false,
        efforts: Vec::new(),
        default_effort: None,
        speeds: vec![
            SpeedTier::new("standard", SPEED_WIRE_DEFAULT),
            SpeedTier::new("fast", "priority"),
        ],
        default_speed: Some("fast".into()),
        first_seen_at: now,
        last_seen_at: now,
    }]);
    h
}

fn chat_req(model: &str, tier: Option<&str>) -> Value {
    let mut v = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
    if let Some(t) = tier {
        v["service_tier"] = json!(t);
    }
    v
}

fn header<'h>(h: &'h HeaderMap, name: &str) -> Option<&'h str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

#[tokio::test]
async fn openai_service_tier_maps_and_reports_the_speed_used() {
    let m = mock().await;
    let h = harness(&m);
    for (asked, sent, used) in [
        ("priority", Some("priority"), "fast"),
        ("fast", Some("priority"), "fast"),
        ("flex", Some("flex"), "flex"),
        // Standard is never sent: the field is left out.
        ("default", None, "standard"),
        ("standard", None, "standard"),
    ] {
        let (st, hd, body) = h
            .post("/v1/chat/completions", chat_req(GPT, Some(asked)))
            .await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let up = m.chat.last_body();
        assert_eq!(up["service_tier"].as_str(), sent, "{asked}: {up}");
        assert_eq!(header(&hd, HEADER_SPEED), Some(used), "{asked}");
        assert_ne!(header(&hd, REASON), Some(SPEED_DOWNGRADED), "{asked}");
    }
    // Ultrafast has no OpenAI value: it runs at standard, said so up front.
    let before = m.chat.count();
    let (st, hd, _) = h
        .post("/v1/chat/completions", chat_req(GPT, Some("ultrafast")))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(m.chat.count(), before + 1);
    assert!(m.chat.last_body().get("service_tier").is_none());
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));
}

#[tokio::test]
async fn no_speed_requested_changes_nothing() {
    let m = mock().await;
    let h = harness(&m);
    let (st, hd, _) = h.post("/v1/chat/completions", chat_req(GPT, None)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(m.chat.last_body().get("service_tier").is_none());
    assert!(hd.get(HEADER_SPEED).is_none());
    // A value that names no speed goes through as the client sent it.
    let (st, hd, _) = h
        .post("/v1/chat/completions", chat_req(GPT, Some("auto")))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(m.chat.last_body()["service_tier"], "auto");
    assert!(hd.get(HEADER_SPEED).is_none());
}

#[tokio::test]
async fn a_rejected_tier_is_retried_once_at_standard_without_poisoning() {
    let m = mock().await;
    let h = harness(&m);
    m.reject.store(true, Ordering::SeqCst);
    let (st, hd, body) = h
        .post("/v1/chat/completions", chat_req(GPT, Some("priority")))
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let bodies = m.chat.bodies.lock().clone();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["service_tier"], "priority");
    assert!(bodies[1].get("service_tier").is_none());
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));
    // One failure would open this breaker: the refused tier counted as none.
    assert_eq!(h.state.pool.breaker_state("oa", GPT), BreakerState::Closed);
    let now = h.router.now();
    assert!(h.router.locks().get("api:oa", now).is_none());

    // A requested standard sends no tier, so there is nothing to retry.
    let before = m.chat.count();
    let (st, hd, _) = h
        .post("/v1/chat/completions", chat_req(GPT, Some("default")))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(m.chat.count(), before + 1);
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_ne!(header(&hd, REASON), Some(SPEED_DOWNGRADED));
}

#[tokio::test]
async fn anthropic_gets_speed_and_the_fast_mode_beta_across_formats() {
    let m = mock().await;
    let h = harness(&m);
    // An OpenAI chat client's priority tier, on an Anthropic upstream.
    let (st, hd, body) = h
        .post("/v1/chat/completions", chat_req(CLAUDE, Some("priority")))
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let up = m.messages.last_body();
    assert_eq!(up["speed"], "fast", "{up}");
    assert!(up.get("service_tier").is_none(), "{up}");
    let beta = header(&m.messages.last_headers(), "anthropic-beta")
        .unwrap_or_default()
        .to_string();
    assert!(beta.contains(ANTHROPIC_FAST_MODE_BETA), "{beta}");
    assert_eq!(header(&hd, HEADER_SPEED), Some("fast"));

    // The client's own betas are kept, the fast mode one added once.
    let req = json!({
        "model": CLAUDE, "max_tokens": 5, "speed": "fast",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let (st, hd, _) = h
        .post_with(
            "/v1/messages",
            req,
            &[("anthropic-beta", "context-1m-2025-08-07")],
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let beta = header(&m.messages.last_headers(), "anthropic-beta")
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        beta,
        format!("context-1m-2025-08-07,{ANTHROPIC_FAST_MODE_BETA}")
    );
    assert_eq!(m.messages.last_body()["speed"], "fast");
    assert_eq!(header(&hd, HEADER_SPEED), Some("fast"));

    // Flex has no Anthropic value: standard, and no beta added.
    let (st, hd, _) = h
        .post("/v1/chat/completions", chat_req(CLAUDE, Some("flex")))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(m.messages.last_body().get("speed").is_none());
    assert!(m.messages.last_headers().get("anthropic-beta").is_none());
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));

    // Refused: one retry without `speed`.
    m.reject.store(true, Ordering::SeqCst);
    let before = m.messages.count();
    let (st, hd, _) = h
        .post("/v1/chat/completions", chat_req(CLAUDE, Some("fast")))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(m.messages.count(), before + 2);
    assert!(m.messages.last_body().get("speed").is_none());
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));
}

#[tokio::test]
async fn an_anthropic_client_speed_reaches_an_openai_upstream() {
    let m = mock().await;
    let h = harness(&m);
    let req = json!({
        "model": GPT, "max_tokens": 5, "speed": "fast",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let (st, hd, body) = h.post("/v1/messages", req).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let up = m.chat.last_body();
    assert_eq!(up["service_tier"], "priority", "{up}");
    assert!(up.get("speed").is_none(), "{up}");
    assert_eq!(header(&hd, HEADER_SPEED), Some("fast"));
}

#[tokio::test]
async fn codex_sends_its_catalog_tier_and_omits_standard() {
    let m = mock().await;
    let h = harness(&m);
    let req =
        |tier: &str| json!({"model": CODEX, "input": "hi", "stream": false, "service_tier": tier});
    let (st, hd, body) = h.post("/v1/responses", req("fast")).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(m.codex.last_body()["service_tier"], "priority");
    assert_eq!(header(&hd, HEADER_SPEED), Some("fast"));

    // Standard (its catalog wire is the `default` sentinel) is never sent.
    let (st, hd, _) = h.post("/v1/responses", req("standard")).await;
    assert_eq!(st, StatusCode::OK);
    assert!(m.codex.last_body().get("service_tier").is_none());
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_ne!(header(&hd, REASON), Some(SPEED_DOWNGRADED));

    // Ultrafast is not in this account's list: standard, said so.
    let (st, hd, _) = h.post("/v1/responses", req("ultrafast")).await;
    assert_eq!(st, StatusCode::OK);
    assert!(m.codex.last_body().get("service_tier").is_none());
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));

    // Refused: one retry on the same account without the tier.
    m.reject.store(true, Ordering::SeqCst);
    let before = m.codex.count();
    let (st, hd, body) = h.post("/v1/responses", req("fast")).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(m.codex.count(), before + 2);
    assert!(m.codex.last_body().get("service_tier").is_none());
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));
    let now = h.router.now();
    assert!(h.router.locks().get("acct:cx", now).is_none());
}

#[tokio::test]
async fn a_private_reply_still_says_its_speed() {
    let m = mock().await;
    let h = harness(&m);
    let (st, hd, _) = h
        .post_with(
            "/v1/chat/completions",
            chat_req(GPT, Some("ultrafast")),
            &[("x-pill-private", "1")],
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));
    assert!(hd.get("x-pill-router-cache-cohort").is_none());
    assert!(hd.get("x-pill-router-transport").is_none());
}
