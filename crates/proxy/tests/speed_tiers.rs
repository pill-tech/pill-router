//! Speed tiers on the data plane: a requested speed reaches each upstream in
//! its own field (OpenAI `service_tier`, Anthropic `speed` plus the fast mode
//! beta, a Codex account's own catalog tier), a requested standard is sent
//! only to OpenAI API providers (as `default`), a 400 about the tier or a
//! 429 to it is retried once at standard on the same target (without the
//! router's fast mode beta), and every reply to a request that asked for a
//! speed says which one it ran at (`x-pill-router-speed`, plus
//! `speed_downgraded` when it ran slower).

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use common::*;
use pill_router_core::catalog::{
    DiscoveredModel, DiscoveredSourceKind, SPEED_WIRE_DEFAULT, SpeedTier,
};
use pill_router_core::{CoreResult, CredentialRefresher, OAuthCredential, SubscriptionProvider};
use pill_router_proxy::BreakerState;
use pill_router_proxy::speed::{ANTHROPIC_FAST_MODE_BETA, HEADER_SPEED, SPEED_DOWNGRADED};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

const GPT: &str = "gpt-x";
const CLAUDE: &str = "claude-opus-5-5";
const CODEX: &str = "gpt-6-sol";
/// An Anthropic API model with no fast mode (not in the built-in list).
const SLOW_CLAUDE: &str = "claude-haiku-5";
/// The same, with fast mode allowed by the route's explicit speeds.
const LISTED_CLAUDE: &str = "claude-sonnet-5";
/// A fast mode model served by a Claude Code HTTP OAuth seat.
const SEAT_CLAUDE: &str = "claude-fable-5-2";
/// An OpenAI chat model on a provider enforcing `service_tier`.
const ENFORCED: &str = "gpt-enforced";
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

/// What the mock does to a body that carries a speed: a `speed` field, or a
/// `service_tier` other than `default`.
#[derive(Clone, Copy)]
#[repr(u8)]
enum Mode {
    Serve = 0,
    /// A 400 naming the field.
    Reject = 1,
    /// A 429 (with Anthropic unified headers that would mark the account
    /// exhausted).
    Limit = 2,
    /// A 429 to every body, speed or not.
    LimitAll = 3,
}

/// One mock for every upstream (`mode` decides how speeds fare). While
/// `unauth_once` is set, the next request gets a 401 and clears it.
struct Mock {
    base: String,
    chat: Recorder,
    messages: Recorder,
    codex: Recorder,
    mode: Arc<AtomicU8>,
    unauth_once: Arc<AtomicBool>,
}

impl Mock {
    fn set(&self, mode: Mode) {
        self.mode.store(mode as u8, Ordering::SeqCst);
    }
}

fn speed_400(field: &str) -> Value {
    json!({"error": {
        "message": format!("Unsupported value for {field} on this model."),
        "type": "invalid_request_error"
    }})
}

fn limited_429() -> axum::response::Response {
    let reset = (chrono::Utc::now() + chrono::Duration::hours(3)).timestamp();
    let mut r = json_resp(
        429,
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": "rate limited"}}),
    );
    for (k, v) in [
        ("anthropic-ratelimit-unified-status", "rejected".to_string()),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "five_hour".to_string(),
        ),
        ("anthropic-ratelimit-unified-reset", reset.to_string()),
        ("anthropic-ratelimit-unified-5h-utilization", "1.0".into()),
        ("retry-after", "120".into()),
    ] {
        r.headers_mut().insert(k, v.parse().unwrap());
    }
    r
}

/// The speed field a body carries, if any (`service_tier: default` is
/// standard, so none).
fn speed_field(v: &Value) -> Option<&'static str> {
    if v.get("speed").is_some() {
        return Some("speed");
    }
    v.get("service_tier")
        .is_some_and(|t| t != "default")
        .then_some("service_tier")
}

async fn mock() -> Mock {
    let (chat, messages, codex) = (
        Recorder::default(),
        Recorder::default(),
        Recorder::default(),
    );
    let mode = Arc::new(AtomicU8::new(Mode::Serve as u8));
    let unauth_once = Arc::new(AtomicBool::new(false));
    let route = |rec: Recorder, reply: fn() -> axum::response::Response| {
        let mode = mode.clone();
        let unauth_once = unauth_once.clone();
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            let mode = mode.clone();
            let unauth_once = unauth_once.clone();
            async move {
                rec.record(&h, &b);
                if unauth_once.swap(false, Ordering::SeqCst) {
                    return json_resp(
                        401,
                        json!({"type": "error", "error": {"type": "authentication_error", "message": "token expired"}}),
                    );
                }
                let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
                let field = speed_field(&v);
                match (mode.load(Ordering::SeqCst), field) {
                    (1, Some(f)) => json_resp(400, speed_400(f)),
                    (2, Some(_)) | (3, _) => limited_429(),
                    _ => reply(),
                }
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
        mode,
        unauth_once,
    }
}

/// Hands out a rotated token after a 401.
#[derive(Default)]
struct Rotating {
    forced: AtomicUsize,
}

#[async_trait]
impl CredentialRefresher for Rotating {
    async fn fresh(&self, _account_id: &str) -> CoreResult<OAuthCredential> {
        Ok(OAuthCredential {
            access_token: "at-oauth-test-0002".into(),
            ..Default::default()
        })
    }
    async fn refresh_after_unauthorized(
        &self,
        _account_id: &str,
        _rejected: &str,
    ) -> CoreResult<OAuthCredential> {
        self.forced.fetch_add(1, Ordering::SeqCst);
        Ok(OAuthCredential {
            access_token: "at-oauth-test-0003".into(),
            ..Default::default()
        })
    }
}

fn harness(m: &Mock) -> Harness {
    let base = &m.base;
    let toml = format!(
        r#"
        [pollers]
        openai_base_url = "{base}"
        anthropic_base_url = "{base}"
        [[accounts]]
        id = "cx"
        provider = "codex"
        http_oauth_enabled = true
        [[accounts]]
        id = "cc"
        provider = "claude_code"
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
        [api_providers.breaker]
        failure_threshold = 1
        cooldown_secs = 30
        [[api_providers]]
        id = "oe"
        dialect = "openai_chat"
        base_url = "{base}/v1"
        [api_providers.transforms]
        enforce_service_tier = "priority"
        [[api_providers]]
        id = "od"
        dialect = "openai_chat"
        base_url = "{base}/v1"
        [api_providers.transforms]
        enforce_service_tier = "default"
        [[models]]
        model = "{ENFORCED}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oe"] }}
        [[models]]
        model = "{ENFORCED}-default"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["od"] }}
        [[models]]
        model = "{SLOW_CLAUDE}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["an"] }}
        [[models]]
        model = "{LISTED_CLAUDE}"
        speeds = ["standard", "fast"]
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["an"] }}
        [[models]]
        model = "{SEAT_CLAUDE}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code", accounts = ["cc"] }}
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
    h.add_key("oe", "sk-test-key-0003");
    h.add_key("od", "sk-test-key-0004");
    h.db.upsert_account("cx", SubscriptionProvider::Codex, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-oauth-test-0001".into(),
        account_ref: Some("org-123".into()),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "cx", &cred.to_secret(), None)
        .unwrap();
    h.db.upsert_account("cc", SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    let seat = OAuthCredential {
        access_token: "at-oauth-test-0002".into(),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "cc", &seat.to_secret(), None)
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
        // A requested standard reaches an OpenAI API provider as `default`
        // (never the project's own tier).
        ("default", Some("default"), "standard"),
        ("standard", Some("default"), "standard"),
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
    m.set(Mode::Reject);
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
    assert!(
        h.router
            .locks()
            .get(&format!("api:oa:{GPT}"), now)
            .is_none()
    );

    // A requested standard (sent as `default`) is never downgraded.
    let before = m.chat.count();
    let (st, hd, _) = h
        .post("/v1/chat/completions", chat_req(GPT, Some("default")))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(m.chat.count(), before + 1);
    assert_eq!(m.chat.last_body()["service_tier"], "default");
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

    // Flex has no Anthropic value: standard, and no beta added. Standard is
    // faster than flex, so it is no downgrade.
    let (st, hd, _) = h
        .post("/v1/chat/completions", chat_req(CLAUDE, Some("flex")))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(m.messages.last_body().get("speed").is_none());
    assert!(m.messages.last_headers().get("anthropic-beta").is_none());
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_ne!(header(&hd, REASON), Some(SPEED_DOWNGRADED));

    // Refused: one retry without `speed`, and without the beta the router
    // added (the client's own betas stay).
    m.set(Mode::Reject);
    let before = m.messages.count();
    let (st, hd, _) = h
        .post_with(
            "/v1/chat/completions",
            chat_req(CLAUDE, Some("fast")),
            &[("anthropic-beta", "context-1m-2025-08-07")],
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(m.messages.count(), before + 2);
    let heads = m.messages.headers.lock().clone();
    assert_eq!(
        header(&heads[before], "anthropic-beta"),
        Some(format!("context-1m-2025-08-07,{ANTHROPIC_FAST_MODE_BETA}").as_str())
    );
    assert_eq!(
        header(&heads[before + 1], "anthropic-beta"),
        Some("context-1m-2025-08-07")
    );
    assert!(m.messages.last_body().get("speed").is_none());
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));
    // With no betas of the client's, the retry carries none.
    let before = m.messages.count();
    let (st, _, _) = h
        .post("/v1/chat/completions", chat_req(CLAUDE, Some("fast")))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(m.messages.count(), before + 2);
    assert!(m.messages.last_headers().get("anthropic-beta").is_none());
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
    m.set(Mode::Reject);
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
    // Served as asked: the speed header alone, never a cache reason.
    let (st, hd, _) = h
        .post_with(
            "/v1/chat/completions",
            chat_req(GPT, Some("priority")),
            &[("x-pill-private", "1")],
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(header(&hd, HEADER_SPEED), Some("fast"));
    let router_headers: Vec<_> = hd
        .keys()
        .map(|k| k.as_str())
        .filter(|k| k.starts_with("x-pill-router-"))
        .collect();
    assert_eq!(router_headers, [HEADER_SPEED], "{hd:?}");
    // The same request, not private, names its cache reason.
    let (_, hd, _) = h
        .post("/v1/chat/completions", chat_req(GPT, Some("priority")))
        .await;
    assert!(hd.get(REASON).is_some_and(|r| r != SPEED_DOWNGRADED));
}

fn messages_req(model: &str, speed: Option<&str>, stream: bool) -> Value {
    let mut v = json!({
        "model": model, "max_tokens": 5, "stream": stream,
        "messages": [{"role": "user", "content": "hi"}]
    });
    if let Some(s) = speed {
        v["speed"] = json!(s);
    }
    v
}

fn beta_of(h: &HeaderMap) -> String {
    header(h, "anthropic-beta").unwrap_or_default().to_string()
}

fn fast_betas(h: &HeaderMap) -> usize {
    beta_of(h)
        .split(',')
        .filter(|t| t.trim() == ANTHROPIC_FAST_MODE_BETA)
        .count()
}

#[tokio::test]
async fn a_downgrade_on_a_stream_reports_both_headers() {
    let m = mock().await;
    let h = harness(&m);
    m.set(Mode::Reject);
    // A passthrough stream (Anthropic client, Anthropic upstream), then a
    // translated one (OpenAI chat client, Anthropic upstream).
    let mut chat = chat_req(CLAUDE, Some("priority"));
    chat["stream"] = json!(true);
    for (path, req) in [
        ("/v1/messages", messages_req(CLAUDE, Some("fast"), true)),
        ("/v1/chat/completions", chat),
    ] {
        let before = m.messages.count();
        let (st, hd, body) = h.post(path, req).await;
        assert_eq!(
            st,
            StatusCode::OK,
            "{path}: {}",
            String::from_utf8_lossy(&body)
        );
        assert!(
            header(&hd, "content-type").is_some_and(|c| c.starts_with("text/event-stream")),
            "{path}: {hd:?}"
        );
        assert!(String::from_utf8_lossy(&body).contains("ok"), "{path}");
        assert_eq!(m.messages.count(), before + 2, "{path}");
        let bodies = m.messages.bodies.lock().clone();
        assert_eq!(bodies[before]["speed"], "fast", "{path}");
        assert!(bodies[before + 1].get("speed").is_none(), "{path}");
        assert_eq!(header(&hd, HEADER_SPEED), Some("standard"), "{path}");
        assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED), "{path}");
    }
}

#[tokio::test]
async fn mapped_fast_mode_reaches_only_anthropic_models_that_have_it() {
    let m = mock().await;
    let h = harness(&m);
    // No fast mode on this model, none listed by the route: standard, with
    // no field and no beta, said so up front (one call).
    let before = m.messages.count();
    let (st, hd, body) = h
        .post(
            "/v1/chat/completions",
            chat_req(SLOW_CLAUDE, Some("priority")),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(m.messages.count(), before + 1);
    assert!(m.messages.last_body().get("speed").is_none());
    assert!(m.messages.last_headers().get("anthropic-beta").is_none());
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));

    // The route's explicit speeds list fast: sent.
    let (st, hd, _) = h
        .post(
            "/v1/chat/completions",
            chat_req(LISTED_CLAUDE, Some("priority")),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(m.messages.last_body()["speed"], "fast");
    assert_eq!(fast_betas(&m.messages.last_headers()), 1);
    assert_eq!(header(&hd, HEADER_SPEED), Some("fast"));

    // An Anthropic client's own speed goes through as sent.
    let (st, hd, _) = h
        .post(
            "/v1/messages",
            messages_req(SLOW_CLAUDE, Some("fast"), false),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(m.messages.last_body()["speed"], "fast");
    assert_eq!(header(&hd, HEADER_SPEED), Some("fast"));
}

#[tokio::test]
async fn an_enforced_tier_wins_and_is_never_retried_away() {
    let m = mock().await;
    let h = harness(&m);
    // Enforced `priority` over a requested flex: sent as enforced, reported
    // as fast, and faster is no downgrade.
    let (st, hd, body) = h
        .post("/v1/chat/completions", chat_req(ENFORCED, Some("flex")))
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(m.chat.last_body()["service_tier"], "priority");
    assert_eq!(header(&hd, HEADER_SPEED), Some("fast"));
    assert_ne!(header(&hd, REASON), Some(SPEED_DOWNGRADED));

    // Enforced `default` over a requested fast: slower, so it says so.
    let (st, hd, _) = h
        .post(
            "/v1/chat/completions",
            chat_req(&format!("{ENFORCED}-default"), Some("priority")),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(m.chat.last_body()["service_tier"], "default");
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));

    // A 400 about the enforced tier is the client's answer: one call.
    m.set(Mode::Reject);
    let before = m.chat.count();
    let (st, hd, _) = h
        .post("/v1/chat/completions", chat_req(ENFORCED, Some("flex")))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(m.chat.count(), before + 1);
    assert!(
        hd.get(HEADER_SPEED).is_none(),
        "an error reply ran at no speed"
    );
}

#[tokio::test]
async fn a_rate_limited_speed_is_retried_once_at_standard_without_locking() {
    let m = mock().await;
    let h = harness(&m);
    m.set(Mode::Limit);
    let (st, hd, body) = h
        .post("/v1/chat/completions", chat_req(GPT, Some("priority")))
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let bodies = m.chat.bodies.lock().clone();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["service_tier"], "priority");
    // The downgrade removes the field (not `default`).
    assert!(bodies[1].get("service_tier").is_none());
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));
    let now = h.router.now();
    assert_eq!(h.state.pool.breaker_state("oa", GPT), BreakerState::Closed);
    assert!(
        h.router
            .locks()
            .get(&format!("api:oa:{GPT}"), now)
            .is_none()
    );

    // Anthropic: the retry drops `speed` and the beta the router added.
    let (st, hd, _) = h
        .post("/v1/chat/completions", chat_req(CLAUDE, Some("priority")))
        .await;
    assert_eq!(st, StatusCode::OK);
    let heads = m.messages.headers.lock().clone();
    assert_eq!(heads.len(), 2);
    assert_eq!(fast_betas(&heads[0]), 1);
    assert!(heads[1].get("anthropic-beta").is_none());
    assert!(m.messages.last_body().get("speed").is_none());
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));
    assert_eq!(
        h.state.pool.breaker_state("an", CLAUDE),
        BreakerState::Closed
    );
    assert!(
        h.router
            .locks()
            .get(&format!("api:an:{CLAUDE}"), now)
            .is_none()
    );

    // Standard is limited too: one retry, then the usual rejection.
    m.set(Mode::LimitAll);
    let before = m.chat.count();
    let (st, hd, _) = h
        .post("/v1/chat/completions", chat_req(GPT, Some("priority")))
        .await;
    assert_ne!(st, StatusCode::OK);
    assert_eq!(m.chat.count(), before + 2);
    assert!(hd.get(HEADER_SPEED).is_none());
    let now = h.router.now();
    assert!(
        h.state.pool.breaker_state("oa", GPT) == BreakerState::Open
            || h.router
                .locks()
                .get(&format!("api:oa:{GPT}"), now)
                .is_some(),
        "the standard 429 is rejected as usual"
    );
}

#[tokio::test]
async fn a_claude_code_seat_gets_fast_mode_once_across_a_sign_in_and_a_downgrade() {
    let m = mock().await;
    let h = harness(&m);
    let refresher = Arc::new(Rotating::default());
    h.state.set_refresher(Some(refresher.clone()));
    // An OpenAI chat client's priority on a fast mode model.
    let (st, hd, body) = h
        .post(
            "/v1/chat/completions",
            chat_req(SEAT_CLAUDE, Some("priority")),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let up = m.messages.last_headers();
    assert_eq!(m.messages.last_body()["speed"], "fast");
    assert!(header(&up, "authorization").is_some_and(|a| a.contains("at-oauth-test")));
    assert!(beta_of(&up).contains("oauth-2025-04-20"), "{up:?}");
    assert_eq!(fast_betas(&up), 1, "{up:?}");
    assert_eq!(header(&hd, HEADER_SPEED), Some("fast"));

    // The client's own fast mode beta, then a 401: the re-sign-in keeps the
    // beta, still once.
    m.unauth_once.store(true, Ordering::SeqCst);
    let before = m.messages.count();
    let (st, hd, body) = h
        .post_with(
            "/v1/messages",
            messages_req(SEAT_CLAUDE, Some("fast"), false),
            &[("anthropic-beta", ANTHROPIC_FAST_MODE_BETA)],
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(refresher.forced.load(Ordering::SeqCst), 1);
    assert_eq!(m.messages.count(), before + 2);
    let heads = m.messages.headers.lock().clone();
    assert_eq!(
        header(&heads[before + 1], "authorization"),
        Some("Bearer at-oauth-test-0003")
    );
    for hd in &heads[before..] {
        assert_eq!(fast_betas(hd), 1, "{hd:?}");
    }
    assert_eq!(m.messages.last_body()["speed"], "fast");
    assert_eq!(header(&hd, HEADER_SPEED), Some("fast"));

    // Refused: the retry drops `speed` and the router's beta, keeps the
    // seat's own.
    m.set(Mode::Reject);
    let before = m.messages.count();
    let (st, hd, _) = h
        .post(
            "/v1/chat/completions",
            chat_req(SEAT_CLAUDE, Some("priority")),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(m.messages.count(), before + 2);
    let last = m.messages.last_headers();
    assert!(m.messages.last_body().get("speed").is_none());
    assert_eq!(fast_betas(&last), 0, "{last:?}");
    assert!(beta_of(&last).contains("oauth-2025-04-20"), "{last:?}");
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));

    // A fast mode 429 whose unified headers would exhaust the seat: retried
    // at standard, and the seat stays usable for standard traffic.
    m.set(Mode::Limit);
    let before = m.messages.count();
    let (st, hd, body) = h
        .post(
            "/v1/chat/completions",
            chat_req(SEAT_CLAUDE, Some("priority")),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(m.messages.count(), before + 2);
    assert!(m.messages.last_body().get("speed").is_none());
    assert_eq!(fast_betas(&m.messages.last_headers()), 0);
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));
    let now = h.router.now();
    assert!(h.router.locks().get("acct:cc", now).is_none());
    assert!(
        h.router
            .quotas()
            .get("cc")
            .is_none_or(|q| q.eligibility(SEAT_CLAUDE, now).eligible)
    );
    // And it serves standard right away.
    m.set(Mode::Serve);
    let (st, _, _) = h
        .post("/v1/chat/completions", chat_req(SEAT_CLAUDE, None))
        .await;
    assert_eq!(st, StatusCode::OK);
}
