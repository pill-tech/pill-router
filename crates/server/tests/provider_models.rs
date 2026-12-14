//! `GET /api/providers/{id}/models` (a provider's model list on demand, for
//! the portal's model picker) and `provider_upstream_models` on
//! `PUT /api/models/{model}` (route and upstream model names in one write),
//! end to end through the real server, slashed model ids included.

mod common;

use axum::http::{HeaderMap, StatusCode};
use common::*;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::sync::Arc;

/// An OpenRouter-style model list on `/v1/models` that wants the mock key;
/// counts its hits.
async fn models_upstream(hits: Arc<Mutex<usize>>) -> String {
    use axum::routing::get;
    let app = axum::Router::new().route(
        "/v1/models",
        get(move |hm: HeaderMap| {
            let hits = hits.clone();
            async move {
                *hits.lock() += 1;
                let auth = hm
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                if auth != format!("Bearer {PROVIDER_SECRET}") {
                    return (
                        StatusCode::UNAUTHORIZED,
                        axum::Json(json!({"error": format!("bad key {auth}")})),
                    );
                }
                (
                    StatusCode::OK,
                    axum::Json(json!({"data": [
                        {"id": "deepseek/deepseek-v4.1-flash-1214", "name": "DeepSeek V4.1 Flash"},
                        {"id": "anthropic/claude-opus-5.5", "name": "Claude Opus 5.5"},
                        {"id": "deepseek/deepseek-v4.1-flash-1214"}
                    ]})),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/v1")
}

async fn add_provider(h: &Harness, id: &str, base_url: &str) {
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/api/providers",
            json!({"id": id, "name": "OpenRouter", "dialect": "openai_chat",
                   "base_url": base_url, "api_keys": [PROVIDER_SECRET]}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
}

fn aliases(h: &Harness, id: &str) -> std::collections::BTreeMap<String, String> {
    h.services
        .config
        .current()
        .api_provider(id)
        .unwrap()
        .model_aliases
        .clone()
}

fn pool(ids: &[&str]) -> Value {
    json!([{"strategy": "strict_priority", "target": {"kind": "api_provider_pool", "providers": ids}}])
}

#[tokio::test]
async fn provider_models_lists_on_demand_with_cache_refresh_and_plain_errors() {
    let h = harness().await;
    let hits = Arc::new(Mutex::new(0));
    let base = models_upstream(hits.clone()).await;
    add_provider(&h, "openrouter", &base).await;
    assert!(
        !h.services
            .config
            .current()
            .api_provider("openrouter")
            .unwrap()
            .discovery
            .enabled,
        "discovery stays off"
    );

    let r = send(&h.app, get("/api/providers/openrouter/models", &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.headers.get("cache-control").unwrap().to_str().unwrap(),
        "no-store"
    );
    assert_eq!(r.body["provider_id"], "openrouter");
    assert_eq!(r.body["cached"], false);
    assert!(r.body["fetched_at"].is_string());
    let ids: Vec<&str> = r.body["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![
            "anthropic/claude-opus-5.5",
            "deepseek/deepseek-v4.1-flash-1214"
        ]
    );
    assert_eq!(r.body["models"][1]["display_name"], "DeepSeek V4.1 Flash");
    assert_eq!(r.body["models"][1]["image_generation"], false);
    assert_no_secrets(&r.text);

    let again = send(&h.app, get("/api/providers/openrouter/models", &[])).await;
    assert_eq!(again.body["cached"], true, "{}", again.text);
    assert_eq!(*hits.lock(), 1);
    for q in ["refresh=1", "refresh=true"] {
        let fresh = send(
            &h.app,
            get(&format!("/api/providers/openrouter/models?{q}"), &[]),
        )
        .await;
        assert_eq!(fresh.status, StatusCode::OK, "{}", fresh.text);
        assert_eq!(fresh.body["cached"], false, "{q}");
    }
    assert_eq!(*hits.lock(), 3);
    let bad = send(
        &h.app,
        get("/api/providers/openrouter/models?refresh=maybe", &[]),
    )
    .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{}", bad.text);

    // Saving the provider drops its cached list.
    let r = send(
        &h.app,
        json_req(
            "PUT",
            "/api/providers/openrouter",
            json!({"dialect": "openai_chat", "base_url": base, "headers": {"x-title": "portal"}}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let after = send(&h.app, get("/api/providers/openrouter/models", &[])).await;
    assert_eq!(after.body["cached"], false, "{}", after.text);
    assert_eq!(*hits.lock(), 4);
    // Nothing reached the catalog.
    assert!(h.services.db.list_discovered_models().unwrap().is_empty());

    // The same list over MCP.
    let m = mcp(
        &h.app,
        "tools/call",
        json!({"name": "api_provider_models", "arguments": {"id": "openrouter"}}),
        None,
    )
    .await;
    assert_eq!(m.body["result"]["isError"], false, "{}", m.text);

    let missing = send(&h.app, get("/api/providers/nope/models", &[])).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.text);
    assert_eq!(missing.body["error"]["type"], "not_found");

    // An upstream that cannot be reached is a plain 502.
    add_provider(&h, "down", "http://127.0.0.1:9/v1").await;
    let down = send(&h.app, get("/api/providers/down/models", &[])).await;
    assert_eq!(down.status, StatusCode::BAD_GATEWAY, "{}", down.text);
    assert_eq!(down.body["error"]["type"], "upstream_error");
    assert_eq!(
        down.body["error"]["message"],
        "could not list the models of `down`: could not connect"
    );
    assert_no_secrets(&down.text);

    // A rejected key says so without echoing the body (which holds the key).
    let r = send(
        &h.app,
        json_req(
            "PUT",
            "/api/providers/openrouter",
            json!({"dialect": "openai_chat", "base_url": base, "headers": {"authorization": "Bearer wrong-sentinel"}}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let rejected = send(&h.app, get("/api/providers/openrouter/models", &[])).await;
    assert_eq!(
        rejected.status,
        StatusCode::BAD_GATEWAY,
        "{}",
        rejected.text
    );
    assert!(
        rejected.text.contains("credential was rejected"),
        "{}",
        rejected.text
    );
    assert!(!rejected.text.contains("wrong-sentinel"));

    // Deleting the provider forgets it.
    let r = send(
        &h.app,
        json_req("DELETE", "/api/providers/openrouter", json!({}), &[]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let gone = send(&h.app, get("/api/providers/openrouter/models", &[])).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.text);
}

#[tokio::test]
async fn route_set_maps_upstream_models_in_the_same_write() {
    let h = harness().await;
    let hits = Arc::new(Mutex::new(0));
    let base = models_upstream(hits).await;
    add_provider(&h, "openrouter", &base).await;
    let put = |uri: &str, body: Value| json_req("PUT", uri, body, &[]);

    // A short client name for a slashed upstream id.
    let r = send(
        &h.app,
        put(
            "/api/models/deepseek-v4.1-flash",
            json!({"tiers": pool(&["openrouter"]), "aliases": ["ds-flash"],
                   "provider_upstream_models": {"openrouter": "  deepseek/deepseek-v4.1-flash-1214 "}}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["model"], "deepseek-v4.1-flash");
    assert_eq!(
        r.body["provider_upstream_models"],
        json!({"openrouter": "deepseek/deepseek-v4.1-flash-1214"})
    );
    assert_eq!(
        aliases(&h, "openrouter")
            .get("deepseek-v4.1-flash")
            .map(String::as_str),
        Some("deepseek/deepseek-v4.1-flash-1214")
    );
    let providers = send(&h.app, get("/api/providers", &[])).await;
    let or = providers.body["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "openrouter")
        .unwrap()
        .clone();
    assert_eq!(
        or["model_aliases"]["deepseek-v4.1-flash"],
        "deepseek/deepseek-v4.1-flash-1214"
    );

    // Left out: every provider keeps its mapping.
    let r = send(
        &h.app,
        put(
            "/api/models/deepseek-v4.1-flash",
            json!({"tiers": pool(&["openrouter", "mock"]), "aliases": []}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(
        r.body.get("provider_upstream_models").is_none(),
        "{}",
        r.text
    );
    assert!(aliases(&h, "openrouter").contains_key("deepseek-v4.1-flash"));

    // `null` removes it; so do a blank name and the route's own name.
    for clear in [json!(null), json!("  "), json!("deepseek-v4.1-flash")] {
        let r = send(
            &h.app,
            put(
                "/api/models/deepseek-v4.1-flash",
                json!({"tiers": pool(&["openrouter"]),
                       "provider_upstream_models": {"openrouter": "deepseek/deepseek-v4.1-flash-1214"}}),
            ),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        let r = send(
            &h.app,
            put(
                "/api/models/deepseek-v4.1-flash",
                json!({"tiers": pool(&["openrouter"]), "provider_upstream_models": {"openrouter": clear}}),
            ),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(
            r.body["provider_upstream_models"],
            json!({"openrouter": null})
        );
        assert!(
            !aliases(&h, "openrouter").contains_key("deepseek-v4.1-flash"),
            "{clear}"
        );
    }

    // A slashed route name (`%2F`) mapping to itself stores no self-alias.
    let slashed = "/api/models/deepseek%2Fdeepseek-v4.1-flash-1214";
    let r = send(
        &h.app,
        put(
            slashed,
            json!({"tiers": pool(&["openrouter"]),
                   "provider_upstream_models": {"openrouter": "deepseek/deepseek-v4.1-flash-1214"}}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["model"], "deepseek/deepseek-v4.1-flash-1214");
    assert!(!aliases(&h, "openrouter").contains_key("deepseek/deepseek-v4.1-flash-1214"));
    let got = send(&h.app, get(slashed, &[])).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    assert_eq!(got.body["model"], "deepseek/deepseek-v4.1-flash-1214");
    assert!(
        h.services
            .config
            .current()
            .route("deepseek/deepseek-v4.1-flash-1214")
            .is_some()
    );

    // An unknown provider fails the whole write: no route, no alias.
    let before = aliases(&h, "openrouter");
    let r = send(
        &h.app,
        put(
            "/api/models/never-created",
            json!({"tiers": pool(&["openrouter"]),
                   "provider_upstream_models": {"openrouter": "x/y", "ghost": "x/y"}}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert!(r.text.contains("ghost"), "{}", r.text);
    assert!(h.services.config.current().route("never-created").is_none());
    assert_eq!(aliases(&h, "openrouter"), before);

    // So does an upstream name with control characters.
    let r = send(
        &h.app,
        put(
            "/api/models/never-created",
            json!({"tiers": pool(&["openrouter"]), "provider_upstream_models": {"openrouter": "x\ny"}}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert!(h.services.config.current().route("never-created").is_none());

    // A Custom APIs tier needs at least one provider (unchanged contract).
    let r = send(
        &h.app,
        put("/api/models/empty-tier", json!({"tiers": pool(&[])})),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert!(r.text.contains("empty api provider tier"), "{}", r.text);
}
