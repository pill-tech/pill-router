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

/// `/api/errors` names each failure's client family; `rollup_hours` adds
/// the hourly `{client, model, kind}` counts, and without it the response
/// keeps its earlier shape.
#[tokio::test]
async fn errors_api_names_the_client_and_rolls_up_by_hour() {
    let h = harness().await;
    for _ in 0..2 {
        let r = send(
            &h.app,
            json_req(
                "POST",
                "/v1/chat/completions",
                json!({"model": "no-such-model", "messages": [{"role": "user", "content": "ping"}]}),
                &[("user-agent", "codex_cli_rs/0.179.0 (Linux; x86_64) xterm")],
            ),
        )
        .await;
        assert_eq!(r.status, 404, "{}", r.text);
    }

    let plain = send(&h.app, get("/api/errors", &[])).await;
    assert_eq!(plain.status, 200, "{}", plain.text);
    assert!(plain.body.get("rollup").is_none(), "{}", plain.text);
    let e = &plain.body["errors"][0];
    assert_eq!(e["kind"], "unknown_model", "{}", plain.text);
    assert_eq!(e["client"], "codex-cli");
    assert!(e["session_source"].is_null());
    assert!(!plain.text.contains("codex_cli_rs"), "{}", plain.text);

    let r = send(&h.app, get("/api/errors?rollup_hours=24", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let rollup = &r.body["rollup"];
    assert_eq!(rollup["hours"], 24);
    assert_eq!(rollup["truncated"], false);
    assert!(
        rollup["since"].as_str().unwrap().ends_with(":00:00Z"),
        "{}",
        r.text
    );
    // The two 404s may straddle a UTC hour: sum the group over its hours.
    let rows: Vec<_> = rollup["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| {
            x["kind"] == "unknown_model"
                && x["client"] == "codex-cli"
                && x["model"] == "no-such-model"
        })
        .collect();
    assert!(!rows.is_empty(), "{}", r.text);
    let total: u64 = rows.iter().map(|x| x["count"].as_u64().unwrap()).sum();
    assert_eq!(total, 2, "{}", r.text);
    for row in &rows {
        assert!(
            row["hour"].as_str().unwrap().ends_with(":00:00Z"),
            "{}",
            r.text
        );
        let mut keys: Vec<_> = row.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["client", "count", "hour", "kind", "model"]);
    }

    // Integers in range, as text, work; every bad value is a JSON 400.
    let r = send(&h.app, get("/api/errors?limit=1&rollup_hours=1", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["errors"].as_array().unwrap().len(), 1, "{}", r.text);
    assert_eq!(r.body["rollup"]["hours"], 1, "{}", r.text);
    for q in [
        "rollup_hours=0",
        "rollup_hours=169",
        "rollup_hours=x",
        "rollup_hours=-1",
        "limit=x",
        "limit=-1",
    ] {
        let r = send(&h.app, get(&format!("/api/errors?{q}"), &[])).await;
        assert_eq!(r.status, 400, "{q}: {}", r.text);
        assert_eq!(
            r.body["error"]["type"], "invalid_request",
            "{q}: {}",
            r.text
        );
        assert!(r.body["error"]["message"].is_string(), "{q}: {}", r.text);
    }
}

#[tokio::test]
async fn admin_api_parity_and_no_secret_leakage() {
    let h = harness().await;
    let mut all = String::new();
    for path in [
        "/api/overview",
        "/api/quotas",
        "/api/forecast?days=7",
        "/api/forecast?horizon_hours=48",
        "/api/route/preview?model=claude-opus-5-5",
        "/api/usage/series",
        "/api/usage/series?group=model&hours=720",
        "/api/resets",
        "/api/models",
        "/api/models/gpt-test",
        "/api/accounts",
        "/api/providers",
        "/api/usage",
        "/api/errors",
        "/api/errors?rollup_hours=24",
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
            "jit_lead_minutes": 10,
            "jit_min_refill_minutes": 60,
        }),
        "{}",
        r.text
    );
}

#[tokio::test]
async fn account_health_get_explains_post_with_405() {
    let h = harness().await;
    let r = send(&h.app, get("/api/accounts/cc-1/health", &[])).await;
    assert_eq!(r.status, 405, "{}", r.text);
    assert_eq!(r.headers.get("allow").unwrap(), "POST");
    assert_eq!(r.body["error"]["type"], "method_not_allowed");
    assert!(
        r.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("use POST /api/accounts/{id}/health")
    );
}

#[tokio::test]
async fn signin_providers_report_readiness_and_follow_live_config() {
    let h = harness().await;
    let r = send(&h.app, get("/api/accounts/signin/providers", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let providers = r.body["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 5);
    let find = |body: &serde_json::Value, p: &str| {
        body["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["provider"] == p)
            .cloned()
            .unwrap()
    };
    let cc = find(&r.body, "claude_code");
    assert_eq!(cc["kind"], "oauth_url");
    assert_eq!(cc["ready"], true);
    assert_eq!(cc["config_section"], "signin.claude_code");
    assert_eq!(cc["env_vars"][0], "PILL_ROUTER_CLAUDE_CODE_OAUTH_CLIENT_ID");
    let ag = find(&r.body, "antigravity");
    assert_eq!(ag["ready"], false);
    assert_eq!(
        ag["missing"],
        json!([
            "PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_ID",
            "PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_SECRET"
        ])
    );
    let muse = find(&r.body, "muse");
    assert_eq!(muse["kind"], "device_code");
    assert_eq!(muse["ready"], true);
    let grok = find(&r.body, "grok");
    assert_eq!(grok["kind"], "device_code");
    assert_eq!(grok["ready"], true);

    // A Google client added to the live config makes Antigravity ready
    // without a restart, and its secret never leaves the config file.
    h.services
        .config
        .update(|c| {
            c.signin.antigravity = Some(pill_router_core::config::SigninProviderConfig {
                client_id: Some("ag-client-id".into()),
                client_secret: Some("ag-client-secret-value".into()),
                ..Default::default()
            });
            Ok(())
        })
        .unwrap();
    let r = send(&h.app, get("/api/accounts/signin/providers", &[])).await;
    let ag = find(&r.body, "antigravity");
    assert_eq!(ag["ready"], true, "{}", r.text);
    assert_eq!(ag["missing"], json!([]));
    assert!(!r.text.contains("ag-client-secret-value"));
    let start = send(
        &h.app,
        json_req(
            "POST",
            "/api/accounts/signin/start",
            json!({"provider": "antigravity", "label": "x"}),
            &[],
        ),
    )
    .await;
    assert_eq!(start.status, 200, "{}", start.text);
    let url = start.body["auth_url"].as_str().unwrap();
    assert!(url.contains("client_id=ag-client-id"));
    assert!(!start.text.contains("ag-client-secret-value"));
    let on_disk = std::fs::read_to_string(h.services.config.path().unwrap()).unwrap();
    assert!(on_disk.contains("ag-client-secret-value"));

    let mcp_list = mcp(
        &h.app,
        "tools/call",
        json!({"name": "accounts_signin_providers", "arguments": {}}),
        None,
    )
    .await;
    assert!(mcp_list.text.contains("antigravity"), "{}", mcp_list.text);
    assert!(!mcp_list.text.contains("ag-client-secret-value"));
}

#[tokio::test]
async fn one_failing_model_leaves_its_provider_and_sibling_models_available() {
    let h = harness().await;
    // a second model served by the same provider
    h.services
        .config
        .update(|c| {
            let mut m = c
                .models
                .iter()
                .find(|m| m.model == "gpt-test")
                .unwrap()
                .clone();
            m.model = "gpt-other".into();
            m.aliases.clear();
            c.models.push(m);
            Ok(())
        })
        .unwrap();
    let cfg = h.services.config.current();
    let p = cfg.api_provider("mock").unwrap();
    for _ in 0..p.breaker.failure_threshold.max(1) {
        h.services.proxy.pool.record_failure(p, "gpt-test");
    }

    // GET /api/models and the MCP `models_list` tool share one view
    let api = send(&h.app, get("/api/models", &[])).await;
    assert_eq!(api.status, 200, "{}", api.text);
    let mcp_view = h.services.control.models_list().await.unwrap();
    for v in [&api.body, &mcp_view] {
        let health = |name: &str| {
            v["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["model"] == name)
                .unwrap()["health"]
                .clone()
        };
        let failing = health("gpt-test");
        assert_eq!(failing["available"], false, "{failing}");
        assert_eq!(failing["targets"], 0, "{failing}");
        assert!(failing["reason"].is_string(), "{failing}");
        let sibling = health("gpt-other");
        assert_eq!(sibling["available"], true, "{sibling}");
        assert_eq!(sibling["targets"], 1, "{sibling}");
        assert_eq!(sibling["first"], "api:mock", "{sibling}");
    }

    // GET /v1/models agrees
    let models = send(&h.app, get("/v1/models", &[])).await;
    let avail = |name: &str| {
        models.body["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == name)
            .unwrap()["health"]["available"]
            .clone()
    };
    assert_eq!(avail("gpt-test"), false);
    assert_eq!(avail("gpt-other"), true);

    // the provider stays available and lists the degraded model
    let providers = send(&h.app, get("/api/providers", &[])).await;
    let mock = providers.body["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "mock")
        .unwrap()["health"]
        .clone();
    assert_eq!(mock["available"], true, "{mock}");
    assert!(mock["skip_reason"].is_null(), "{mock}");
    assert_eq!(mock["breaker"], "open", "{mock}");
    assert_eq!(mock["model_breakers"][0]["model"], "gpt-test", "{mock}");
    assert_eq!(mock["model_breakers"][0]["breaker"], "open", "{mock}");
    assert_eq!(
        mock["model_breakers"].as_array().map(Vec::len),
        Some(1),
        "{mock}"
    );

    // and the sibling really serves through it
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/v1/chat/completions",
            json!({"model": "gpt-other", "messages": [{"role": "user", "content": "ping"}]}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
}
