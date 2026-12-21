//! `POST /v1/alpha/search` (Codex standalone web search) through API
//! providers: URL, untouched JSON passthrough, alias rewrite, failover and
//! skipping providers that cannot serve it.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use chrono::{Duration, Utc};
use common::*;
use pill_router_core::ManualClock;
use pill_router_core::routing::{AffinityDecision, LockKind, SessionKey, SessionKeySource};
use serde_json::{Value, json};
use std::sync::Arc;

/// A Codex 0.179 `web.run` search request, as Codex sends it.
fn search_req(model: &str) -> Value {
    json!({
        "id": "search-session",
        "model": model,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "find this"}]
        }],
        "commands": {
            "search_query": [{"q": "rust 2024 edition", "recency": 7}],
            "open": [{"ref_id": "https://example.com", "lineno": 12}]
        },
        "settings": {
            "search_context_size": "low",
            "allowed_callers": ["direct"],
            "external_web_access": true
        },
        "max_output_tokens": 2500
    })
}

/// The raw reply, with every optional field and an unknown one.
const REPLY: &str = r#"{"output":"search result","encrypted_output":"ciphertext","results":[{"type":"text_result","ref_id":"turn0search0","url":"https://example.com/result","future_field":{"preserved":true}}]}"#;

/// A `/v1/alpha/search` upstream answering `status` and `body`.
async fn search_upstream(status: u16, body: &'static str) -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/alpha/search",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    let mut r = chunked(vec![body.to_string()], Some("application/json"));
                    *r.status_mut() = axum::http::StatusCode::from_u16(status).unwrap();
                    r
                }
            }
        }),
    );
    (spawn(app).await, rec)
}

/// An upstream that records any POST (so a test can assert it was never called).
async fn any_upstream() -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().fallback({
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                json_resp(500, json!({"error": {"message": "must not be called"}}))
            }
        }
    });
    (spawn(app).await, rec)
}

#[tokio::test]
async fn search_passes_json_through_with_only_the_model_rewritten() {
    let (base, rec) = search_upstream(200, REPLY).await;
    // An alias resolves to the route, the provider maps the route to its own
    // model name, and the provider's Responses transforms are not applied.
    let toml = format!(
        r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{base}/v1"
        model_aliases = {{ "gpt-6-astra" = "upstream-astra" }}
        [api_providers.transforms]
        strip_thinking_fields = true
        enforce_service_tier = "priority"
        drop_fields = ["commands", "input"]
        inline_remote_images = true
        [[models]]
        model = "gpt-6-astra"
        aliases = ["astra"]
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("oa", "sk-test-search-000001");
    let req = search_req("astra");
    let (status, headers, body) = h.post("/v1/alpha/search", req.clone()).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(headers["content-type"], "application/json");
    // Byte for byte: `encrypted_output`, `results` and unknown fields intact.
    assert_eq!(body.as_ref(), REPLY.as_bytes());

    assert_eq!(rec.count(), 1);
    let mut expected = req;
    expected["model"] = json!("upstream-astra");
    assert_eq!(rec.last_body(), expected);
    assert_eq!(
        rec.last_headers()["authorization"],
        "Bearer sk-test-search-000001"
    );

    // The call is in the ledger (no tokens: search reports none).
    let usage =
        h.db.usage_since(chrono::Utc::now() - chrono::Duration::hours(1))
            .unwrap();
    assert_eq!(usage.len(), 1, "{usage:?}");
    assert_eq!(usage[0].model, "gpt-6-astra");
    assert_eq!(usage[0].target, "api:oa");
    assert_eq!(usage[0].requests, 1);
    assert_eq!(usage[0].input_tokens, 0);
}

#[tokio::test]
async fn search_ignores_a_client_stream_flag() {
    let (base, rec) = search_upstream(200, REPLY).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{base}/v1"
        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    );
    let h = Harness::new(&toml);
    let mut req = search_req("gpt-6-astra");
    req["stream"] = json!(true);
    let (status, headers, body) = h.post("/v1/alpha/search", req.clone()).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(body.as_ref(), REPLY.as_bytes());
    assert_eq!(rec.last_body(), req);
}

#[tokio::test]
async fn search_fails_over_on_429_and_5xx() {
    let (b429, r429) = search_upstream(
        429,
        r#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#,
    )
    .await;
    let (b503, r503) = search_upstream(
        503,
        r#"{"error":{"message":"overloaded","type":"server_error"}}"#,
    )
    .await;
    let (bok, rok) = search_upstream(200, REPLY).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "a"
        dialect = "openai_responses"
        base_url = "{b429}/v1"
        [[api_providers]]
        id = "b"
        dialect = "openai_responses"
        base_url = "{b503}/v1"
        [[api_providers]]
        id = "c"
        dialect = "openai_responses"
        base_url = "{bok}/v1"
        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["a", "b", "c"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (status, _, body) = h.post("/v1/alpha/search", search_req("gpt-6-astra")).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(body.as_ref(), REPLY.as_bytes());
    assert_eq!((r429.count(), r503.count(), rok.count()), (1, 1, 1));
}

#[tokio::test]
async fn search_error_object_in_a_2xx_body_fails_over() {
    let (bad, rbad) = search_upstream(
        200,
        r#"{"error":{"code":"server_is_overloaded","message":"capacity"}}"#,
    )
    .await;
    let (good, rgood) = search_upstream(200, REPLY).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "bad"
        dialect = "openai_responses"
        base_url = "{bad}/v1"
        [[api_providers]]
        id = "good"
        dialect = "openai_responses"
        base_url = "{good}/v1"
        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["bad", "good"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (status, _, body) = h.post("/v1/alpha/search", search_req("gpt-6-astra")).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(body.as_ref(), REPLY.as_bytes());
    assert_eq!((rbad.count(), rgood.count()), (1, 1));
}

#[tokio::test]
async fn search_skips_providers_of_other_dialects() {
    let (an, ran) = any_upstream().await;
    let (chat, rchat) = any_upstream().await;
    let (ok, rok) = search_upstream(200, REPLY).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{an}"
        [[api_providers]]
        id = "chat"
        dialect = "openai_chat"
        base_url = "{chat}/v1"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{ok}/v1"
        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["an", "chat"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (status, _, body) = h.post("/v1/alpha/search", search_req("gpt-6-astra")).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(body.as_ref(), REPLY.as_bytes());
    assert_eq!((ran.count(), rchat.count(), rok.count()), (0, 0, 1));
}

/// A provider that cannot serve web search and that the pool refuses (its
/// breaker open) would only decline it once admitted: no retry time. Beside
/// a Responses provider with no search endpoint (a 404, never retryable),
/// nothing on the route may serve it later, so the answer is the 502
/// refusal with no `Retry-After`, never a retryable 503.
#[tokio::test]
async fn search_refused_everywhere_beside_a_breaker_open_other_dialect_is_a_502() {
    let (oa, roa) = search_upstream(404, r#"{"detail":"Not Found"}"#).await;
    let (an, ran) = any_upstream().await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{oa}/v1"
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{an}"
        [api_providers.breaker]
        failure_threshold = 1
        cooldown_secs = 20
        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "api_provider_pool", providers = ["oa", "an"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("oa", "sk-test-search-000041");
    h.add_key("an", "sk-test-search-000042");
    let cfg = h.state.config.current();
    h.state
        .pool
        .record_failure(cfg.api_provider("an").unwrap(), "gpt-6-astra");
    assert!(
        h.state
            .pool
            .breaker_open_until("an", "gpt-6-astra")
            .is_some(),
        "the breaker is open"
    );

    let (status, headers, body) = h.post("/v1/alpha/search", search_req("gpt-6-astra")).await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 502, "{text}");
    assert_eq!(headers["x-should-retry"], "false", "{text}");
    assert!(headers.get("retry-after").is_none(), "{headers:?}");
    assert!(headers.get("retry-after-ms").is_none(), "{headers:?}");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["type"], "api_error", "{text}");
    // `oa` was tried; `an` was refused at admission, never called.
    assert_eq!((roa.count(), ran.count()), (1, 0));
    let detail =
        h.db.recent_errors(100)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == "search_failed")
            .expect("a search_failed row");
    assert_eq!(detail.status, Some(502), "{detail:?}");
    // Tried last, so its refusal is the detail: the request reached the
    // pool's admission check.
    assert!(
        detail
            .message
            .ends_with("provider `an` skipped: BREAKER_OPEN"),
        "{detail:?}"
    );
}

/// A session's sticky lead that cannot take web search (a Codex account
/// without HTTP OAuth) and stays locked past the wait budget is no retry
/// time either: once its lock ends it would only decline the search. The
/// lead is locked 1s within a 1.5s budget, so the plan waits on it, but the
/// router's clock stands still and the lock outlasts the wait. Beside it, a
/// Responses provider with no search endpoint (a 404, never retryable)
/// leaves nothing that may serve the search later: the 502 refusal with no
/// `Retry-After`, never a retryable 503 whose `Retry-After` is the lead's
/// lock end.
#[tokio::test]
async fn search_beside_a_sticky_non_responses_lead_locked_past_the_wait_is_a_502() {
    let (oa, roa) = search_upstream(404, r#"{"detail":"Not Found"}"#).await;
    let toml = format!(
        r#"
        [affinity]
        short_lock_wait_ms = 1500
        [[accounts]]
        id = "cx"
        provider = "codex"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{oa}/v1"
        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "codex" }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    );
    let noon = Utc::now().date_naive().and_hms_opt(12, 0, 0).unwrap();
    let clock = ManualClock::new(noon.and_utc());
    let h = Harness::with(
        &toml,
        HarnessOpts {
            clock: Some(Arc::new(clock)),
            backend: None,
        },
    );
    h.add_key("oa", "sk-test-search-000043");
    let session = SessionKey {
        value: "pinned-search".into(),
        source: SessionKeySource::Header,
        field: "x-claude-code-session-id".into(),
    };
    h.router.bind("gpt-6-astra", &session, "acct:cx");
    h.router.observe_rejection(
        "acct:cx",
        LockKind::Transient,
        Some(Duration::seconds(1)),
        None,
        "429",
    );
    let plan = h
        .router
        .plan_readonly(&h.state.config.current(), "gpt-6-astra", Some(&session))
        .unwrap();
    assert!(
        matches!(&plan.affinity, AffinityDecision::WaitThenUse { target, .. } if target == "acct:cx"),
        "{:?}",
        plan.affinity
    );

    let started = std::time::Instant::now();
    let (status, headers, body) = h
        .post_with(
            "/v1/alpha/search",
            search_req("gpt-6-astra"),
            &[("x-claude-code-session-id", "pinned-search")],
        )
        .await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 502, "{text}");
    // The wait arm ran: it slept out its 1s on the lead's lock.
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(900),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(headers["x-should-retry"], "false", "{text}");
    assert!(headers.get("retry-after").is_none(), "{headers:?}");
    assert!(headers.get("retry-after-ms").is_none(), "{headers:?}");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["type"], "api_error", "{text}");
    // `cx` was never attempted (still locked after the wait slept out its
    // 1s); `oa` was tried once.
    assert_eq!(roa.count(), 1);
    let detail =
        h.db.recent_errors(100)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == "search_failed")
            .expect("a search_failed row");
    assert_eq!(detail.status, Some(502), "{detail:?}");
}

/// Every search-capable target locked past the router's 300 s retry hint
/// (half an hour) at plan time: a web search keeps today's 503 (no
/// `x-should-retry`, no time in its message), unlike a chat endpoint on
/// the same dry pool, which says not to retry and names when.
#[tokio::test]
async fn a_dry_search_pool_at_plan_time_keeps_todays_503() {
    let (oa, roa) = any_upstream().await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{oa}/v1"
        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    );
    let clock = ManualClock::new(Utc::now());
    let h = Harness::with(
        &toml,
        HarnessOpts {
            clock: Some(Arc::new(clock)),
            backend: None,
        },
    );
    h.add_key("oa", "sk-test-search-000044");
    h.router.observe_rejection(
        "api:oa:gpt-6-astra",
        LockKind::Hard,
        Some(Duration::minutes(30)),
        None,
        "quota",
    );

    let (status, headers, body) = h.post("/v1/alpha/search", search_req("gpt-6-astra")).await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 503, "{text}");
    assert!(headers.get("x-should-retry").is_none(), "{headers:?}");
    assert_eq!(headers["x-pill-router-error"], "no_capacity", "{headers:?}");
    // Past the cap: no hint either, as before.
    assert!(headers.get("retry-after").is_none(), "{headers:?}");
    assert!(headers.get("retry-after-ms").is_none(), "{headers:?}");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["type"], "overloaded_error", "{text}");
    assert_eq!(
        v["error"]["message"],
        "no capacity for `gpt-6-astra`: every tier is exhausted or ineligible",
        "{text}"
    );

    // The same dry pool on a chat endpoint fails fast.
    let (status, headers, body) = h
        .post(
            "/v1/responses",
            json!({"model": "gpt-6-astra", "input": "hi"}),
        )
        .await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 503, "{text}");
    assert_eq!(headers["x-should-retry"], "false", "{text}");
    assert_eq!(headers["x-pill-router-error"], "no_capacity", "{text}");
    assert!(
        text.contains("no capacity for `gpt-6-astra` until "),
        "{text}"
    );
    assert_eq!(roa.count(), 0);
}

#[tokio::test]
async fn search_on_a_route_that_cannot_serve_it_is_a_400() {
    let (an, ran) = any_upstream().await;
    let (chat, rchat) = any_upstream().await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{an}"
        [[api_providers]]
        id = "chat"
        dialect = "openai_chat"
        base_url = "{chat}/v1"
        [[models]]
        model = "canonical-route"
        aliases = ["public-alias"]
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["an", "chat"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (status, _, body) = h.post("/v1/alpha/search", search_req("public-alias")).await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 400, "{text}");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["type"], "invalid_request_error", "{text}");
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(msg.starts_with("web search is not supported"), "{msg}");
    // The client's name for the model, never the canonical route.
    assert!(msg.contains("public-alias"), "{msg}");
    assert!(!text.contains("canonical-route"), "{text}");
    assert_eq!((ran.count(), rchat.count()), (0, 0));
}

#[tokio::test]
async fn search_rejects_bad_bodies_in_the_openai_error_shape() {
    let (base, rec) = search_upstream(200, REPLY).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{base}/v1"
        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (status, _, body) = h
        .post("/v1/alpha/search", json!({"id": "s", "commands": {}}))
        .await;
    assert_eq!(status, 400);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["message"], "missing `model`");
    let (status, _, body) = h
        .post("/v1/alpha/search", search_req("no-such-model"))
        .await;
    assert!(status.is_client_error(), "{status}");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert!(v["error"]["message"].is_string(), "{v}");
    assert_eq!(rec.count(), 0);
}
