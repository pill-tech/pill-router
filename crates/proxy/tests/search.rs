//! `POST /v1/alpha/search` (Codex standalone web search) through API
//! providers: URL, untouched JSON passthrough, alias rewrite, failover and
//! skipping providers that cannot serve it.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use serde_json::{Value, json};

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
