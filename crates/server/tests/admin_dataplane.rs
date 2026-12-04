//! End-to-end: data plane through the full server stack, and Admin API parity
//! with the MCP control plane.

mod common;

use common::*;
use serde_json::json;

#[tokio::test]
async fn chat_completion_through_api_provider_records_usage() {
    let h = harness().await;
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/v1/chat/completions",
            json!({"model": "gpt-test", "messages": [{"role": "user", "content": "ping"}]}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["choices"][0]["message"]["content"], "pong");

    let usage = send(&h.app, get("/api/usage?hours=1", &[])).await;
    assert_eq!(usage.status, 200);
    assert_eq!(
        usage.body["by_model"]["gpt-test"]["requests"], 1,
        "{}",
        usage.text
    );
    assert!(usage.body["overall"]["paid_api_usd"].as_f64().unwrap() > 0.0);
    assert_no_secrets(&usage.text);

    let models = send(&h.app, get("/v1/models", &[])).await;
    assert!(models.text.contains("gpt-test") && models.text.contains("claude-opus-5-5"));
}

#[tokio::test]
async fn admin_api_parity_and_no_secret_leakage() {
    let h = harness().await;
    let mut all = String::new();
    for path in [
        "/api/overview",
        "/api/quotas",
        "/api/forecast?days=7",
        "/api/resets",
        "/api/models",
        "/api/models/gpt-test",
        "/api/accounts",
        "/api/providers",
        "/api/usage",
        "/api/errors",
        "/api/auth/status",
        "/api/auth/settings",
        "/api/auth/keys",
        "/api/auth/mcp-tokens",
    ] {
        let r = send(&h.app, get(path, &[])).await;
        assert_eq!(r.status, 200, "{path}: {}", r.text);
        all += &r.text;
    }
    let rt = send(
        &h.app,
        json_req(
            "POST",
            "/api/route/test",
            json!({"model": "claude-opus-5-5"}),
            &[],
        ),
    )
    .await;
    assert_eq!(rt.status, 200, "{}", rt.text);
    all += &rt.text;
    assert_no_secrets(&all);

    // compliance through the Admin API too
    let r = send(
        &h.app,
        json_req(
            "PATCH",
            "/api/accounts/ag-1",
            json!({"http_oauth_enabled": true}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, 422, "{}", r.text);

    let r = send(
        &h.app,
        json_req(
            "POST",
            "/api/resets/policy",
            json!({"auto_consume_enabled": false}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(
        !h.services
            .config
            .current()
            .reset_policy
            .auto_consume_enabled
    );

    let r = send(
        &h.app,
        json_req(
            "POST",
            "/api/accounts/signin/start",
            json!({"provider": "codex", "label": "work"}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(r.body["flow_id"].is_string());

    assert_eq!(send(&h.app, get("/api/nope", &[])).await.status, 404);
}

#[tokio::test]
async fn delete_model_route_removes_it_and_then_404s() {
    let h = harness().await;
    let del = || json_req("DELETE", "/api/models/gpt-test", json!({}), &[]);
    let r = send(&h.app, del()).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body, json!({"deleted": true, "model": "gpt-test"}));

    assert_eq!(
        send(&h.app, get("/api/models/gpt-test", &[])).await.status,
        404
    );
    let list = send(&h.app, get("/api/models", &[])).await;
    assert_eq!(list.status, 200);
    let models = list.body["models"].as_array().unwrap();
    assert!(
        models.iter().all(|m| m["model"] != "gpt-test"),
        "{}",
        list.text
    );
    assert!(models.iter().any(|m| m["model"] == "claude-opus-5-5"));
    assert!(h.services.config.current().route("gpt-test").is_none());
    assert!(
        h.services
            .db
            .list_model_routes()
            .unwrap()
            .iter()
            .all(|m| m.model != "gpt-test")
    );
    // Persisted to the config file, not just the live copy.
    let path = h.services.config.path().unwrap();
    let on_disk = pill_router_core::RouterConfig::load(path).unwrap();
    assert!(on_disk.route("gpt-test").is_none());

    let r = send(&h.app, del()).await;
    assert_eq!(r.status, 404, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "not_found");
}

#[tokio::test]
async fn provider_put_with_null_caps_clears_them() {
    let h = harness().await;
    let put = |body| json_req("PUT", "/api/providers/mock", body, &[]);
    let base = h
        .services
        .config
        .current()
        .api_provider("mock")
        .unwrap()
        .base_url
        .clone();
    let caps = |h: &Harness| {
        let cfg = h.services.config.current();
        let p = cfg.api_provider("mock").unwrap();
        (p.daily_cap_usd, p.monthly_cap_usd)
    };

    let r = send(
        &h.app,
        put(json!({"dialect": "openai_chat", "base_url": base, "daily_cap_usd": 5.0, "monthly_cap_usd": 50.0})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(caps(&h), (Some(5.0), Some(50.0)));

    // Omitted caps are kept.
    let r = send(
        &h.app,
        put(json!({"dialect": "openai_chat", "base_url": base})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(caps(&h), (Some(5.0), Some(50.0)));

    // JSON null clears them.
    let r = send(
        &h.app,
        put(json!({"dialect": "openai_chat", "base_url": base, "daily_cap_usd": null, "monthly_cap_usd": null})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(caps(&h), (None, None));
    assert!(r.body["daily_cap_usd"].is_null() && r.body["monthly_cap_usd"].is_null());
}

#[tokio::test]
async fn signin_start_for_an_existing_account_is_validated() {
    let h = harness().await;
    let start = |body| json_req("POST", "/api/accounts/signin/start", body, &[]);
    let r = send(
        &h.app,
        start(json!({"provider": "codex", "account_id": "nope"})),
    )
    .await;
    assert_eq!(r.status, 404, "{}", r.text);
    let r = send(
        &h.app,
        start(json!({"provider": "codex", "account_id": "cc-1"})),
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.text);
    assert!(r.text.contains("belongs to"), "{}", r.text);
}

#[tokio::test]
async fn second_instance_on_same_data_dir_is_refused() {
    let h = harness().await;
    let cfg = h.services.config.clone();
    let err = pill_router::app::bootstrap(cfg, pill_router_core::system_clock(), None)
        .err()
        .expect("second bootstrap must fail");
    assert!(
        err.to_string()
            .contains("already holds the data directory lock"),
        "{err}"
    );
}

#[tokio::test]
async fn portal_or_fallback_ui_served_with_spa_routes() {
    let h = harness().await;
    let r = send(&h.app, get("/", &[])).await;
    assert_eq!(r.status, 200);
    assert!(r.text.contains("pill-router"));
    let spa = send(&h.app, get("/accounts/settings", &[])).await;
    assert_eq!(spa.status, 200);
    assert_eq!(
        send(&h.app, get("/assets/missing.js", &[])).await.status,
        404
    );
}

/// When `web/dist` is built (CI builds it before the Rust job), the embedded
/// portal must serve its index, brand assets and every client route.
#[tokio::test]
async fn built_portal_serves_assets_and_client_routes() {
    let dist = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/dist");
    if !dist.join("index.html").is_file() {
        assert!(!pill_router::ui::portal_built());
        return;
    }
    assert!(pill_router::ui::portal_built());
    let h = harness().await;
    let index = send(&h.app, get("/", &[])).await;
    assert_eq!(index.status, 200);
    assert!(index.text.contains("<div id=\"root\""), "{}", index.text);
    for (path, mime) in [
        ("/brand/pill-router-lockup-on-dark.svg", "image/svg+xml"),
        ("/favicon.svg", "image/svg+xml"),
    ] {
        let r = send(&h.app, get(path, &[])).await;
        assert_eq!(r.status, 200, "{path}");
        assert_eq!(r.headers["content-type"], mime, "{path}");
    }
    for route in [
        "/accounts",
        "/models",
        "/resets",
        "/providers",
        "/access",
        "/logs",
    ] {
        let r = send(&h.app, get(route, &[])).await;
        assert_eq!(r.status, 200, "{route}");
        assert_eq!(r.text, index.text, "{route} must fall back to index.html");
    }
}

#[tokio::test]
async fn resets_returns_the_stored_policy() {
    let h = harness().await;
    let r = send(&h.app, get("/api/resets", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["policy"]["auto_consume_enabled"], true, "{}", r.text);
    assert_eq!(r.body["policy"]["per_provider"], json!({}), "{}", r.text);
    assert_eq!(r.body["policy"]["per_grant"], json!({}), "{}", r.text);

    // The portal posts one change per call; PUT is accepted too.
    for (method, body) in [
        ("POST", json!({"auto_consume_enabled": false})),
        ("PUT", json!({"provider": "claude_code", "mode": "hold"})),
        (
            "POST",
            json!({"grant_id": "g-cc1-weekly", "mode": "suggest_only"}),
        ),
    ] {
        let r = send(&h.app, json_req(method, "/api/resets/policy", body, &[])).await;
        assert_eq!(r.status, 200, "{}", r.text);
    }

    let r = send(&h.app, get("/api/resets", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["auto_consume_enabled"], false, "{}", r.text);
    assert_eq!(
        r.body["policy"],
        json!({
            "auto_consume_enabled": false,
            "per_provider": {"claude_code": "hold"},
            "per_grant": {"g-cc1-weekly": "suggest_only"},
        }),
        "{}",
        r.text
    );
}
