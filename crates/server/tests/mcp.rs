//! Hosted MCP: JSON-RPC lifecycle, every control tool, scope enforcement and
//! the zero-secret-leakage invariant.

mod common;

use common::*;
use pill_router_core::config::McpAuthMode;
use pill_router_core::storage::{McpScope, NewApiKey};
use serde_json::{Value, json};

fn tool_payload(r: &Resp) -> (bool, Value) {
    let result = &r.body["result"];
    (
        result["isError"].as_bool().unwrap_or(false),
        result["structuredContent"].clone(),
    )
}

#[tokio::test]
async fn lifecycle_initialize_list_ping() {
    let h = harness().await;
    let init = mcp(
        &h.app,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}),
        None,
    )
    .await;
    assert_eq!(init.status, 200);
    assert_eq!(init.body["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init.body["result"]["serverInfo"]["name"], "pill-router");
    assert!(init.headers.get("mcp-session-id").is_some());

    // initialized notification -> 202, no body
    let n = send(
        &h.app,
        json_req(
            "POST",
            "/mcp",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            &[],
        ),
    )
    .await;
    assert_eq!(n.status, 202);

    let list = mcp(&h.app, "tools/list", json!({}), None).await;
    let names: Vec<String> = list.body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    for want in [
        "accounts_list",
        "accounts_signin_providers",
        "account_signin_start",
        "account_signin_complete",
        "account_health_check",
        "account_probe",
        "account_toggle",
        "account_remove",
        "account_model_lock_clear",
        "quotas_summary",
        "quotas_forecast",
        "resets_plan",
        "reset_spend",
        "reset_policy_set",
        "models_list",
        "models_catalog_refresh",
        "model_route_get",
        "model_route_set",
        "model_route_delete",
        "api_provider_list",
        "api_provider_upsert",
        "api_provider_delete",
        "api_provider_models",
        "route_test",
        "route_preview",
        "usage_series",
        "usage_stats",
        "errors_recent",
        "events_recent",
        "diagnostics_cache_recent",
    ] {
        assert!(names.iter().any(|n| n == want), "missing tool {want}");
    }
    assert_eq!(names.len(), 30);
    for t in list.body["result"]["tools"].as_array().unwrap() {
        assert_eq!(t["inputSchema"]["type"], "object");
    }

    let ping = mcp(&h.app, "ping", json!({}), None).await;
    assert_eq!(ping.body["result"], json!({}));

    let unknown = mcp(&h.app, "nope/method", json!({}), None).await;
    assert_eq!(unknown.body["error"]["code"], -32601);

    // batch
    let batch = send(
        &h.app,
        json_req(
            "POST",
            "/mcp",
            json!([
                {"jsonrpc": "2.0", "id": 1, "method": "ping"},
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}
            ]),
            &[],
        ),
    )
    .await;
    assert_eq!(batch.body.as_array().unwrap().len(), 2);

    let bad = send(
        &h.app,
        axum::http::Request::post("/mcp")
            .header("content-type", "application/json")
            .body(axum::body::Body::from("{not json"))
            .unwrap(),
    )
    .await;
    assert_eq!(bad.body["error"]["code"], -32700);
}

#[tokio::test]
async fn every_control_tool_works_and_never_leaks_secrets() {
    let h = harness().await;
    let mut transcript = String::new();
    let call = |name: &'static str, args: Value| {
        let app = h.app.clone();
        async move {
            let r = mcp(
                &app,
                "tools/call",
                json!({"name": name, "arguments": args}),
                None,
            )
            .await;
            assert_eq!(r.status, 200, "{name}: {}", r.text);
            assert!(
                r.body.get("error").is_none(),
                "{name} protocol error: {}",
                r.text
            );
            (r.text.clone(), tool_payload(&r))
        }
    };

    let (t, (err, v)) = call("accounts_list", json!({})).await;
    transcript += &t;
    assert!(!err);
    let accts = v["accounts"].as_array().unwrap();
    assert_eq!(accts.len(), 2);
    let cc = accts.iter().find(|a| a["id"] == "cc-1").unwrap();
    assert_eq!(cc["http_oauth_supported"], true);
    let ag = accts.iter().find(|a| a["id"] == "ag-1").unwrap();
    assert_eq!(ag["http_oauth_supported"], false);
    assert_eq!(ag["needs_signin"], true);

    // Antigravity needs an operator-configured Google OAuth client: clear tool error.
    let (t, (err, _)) = call(
        "account_signin_start",
        json!({"provider": "antigravity", "label": "second"}),
    )
    .await;
    transcript += &t;
    assert!(err, "{t}");
    // Claude Code ships its public PKCE client.
    let (t, (err, v)) = call(
        "account_signin_start",
        json!({"provider": "claude_code", "label": "second"}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert!(
        v["auth_url"]
            .as_str()
            .unwrap()
            .starts_with("https://claude.com/cai/oauth/authorize")
    );
    let (t, (err, v)) = call(
        "account_signin_start",
        json!({"provider": "codex", "label": "second"}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert!(v["auth_url"].as_str().unwrap().starts_with("https://"));
    assert!(v["auth_url"].as_str().unwrap().contains("code_challenge="));
    assert!(!t.contains("code_verifier"));

    let (t, (err, _)) = call(
        "account_signin_complete",
        json!({"flow_id": "missing", "input": "abc"}),
    )
    .await;
    transcript += &t;
    assert!(err, "unknown flow must be a tool error");

    let (t, (err, v)) = call("account_health_check", json!({"account_id": "ag-1"})).await;
    transcript += &t;
    assert!(!err, "{t}");
    assert_eq!(v["accounts"][0]["account_id"], "ag-1");

    // compliance: Antigravity / Muse can never enable HTTP OAuth
    let (t, (err, v)) = call(
        "account_toggle",
        json!({"account_id": "ag-1", "http_oauth_enabled": true}),
    )
    .await;
    transcript += &t;
    assert!(err);
    assert_eq!(v["error"], "compliance_violation");
    assert!(
        !h.services
            .config
            .current()
            .account("ag-1")
            .unwrap()
            .http_oauth_enabled
    );
    let (t, (err, v)) = call(
        "account_toggle",
        json!({"account_id": "cc-1", "http_oauth_enabled": true}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert_eq!(v["http_oauth_enabled"], true);

    for (name, args) in [
        ("quotas_summary", json!({})),
        ("quotas_forecast", json!({"days": 7})),
        ("resets_plan", json!({})),
        ("models_list", json!({})),
        ("model_route_get", json!({"model": "gpt-test"})),
        ("api_provider_list", json!({})),
        (
            "route_test",
            json!({"model": "claude-opus-5-5", "session": "s-1"}),
        ),
        ("usage_stats", json!({"hours": 24})),
        ("errors_recent", json!({"limit": 10})),
        ("events_recent", json!({"limit": 10})),
        ("diagnostics_cache_recent", json!({"limit": 10})),
        ("route_preview", json!({"model": "claude-opus-5-5"})),
        ("usage_series", json!({"hours": 24, "group": "provider"})),
        ("quotas_forecast", json!({"horizon_hours": 48})),
    ] {
        let (t, (err, v)) = call(name, args).await;
        transcript += &t;
        assert!(!err, "{name}: {t}");
        assert!(v.is_object(), "{name}");
    }

    // MCP passes JSON integers; the admin API's text values share the check.
    let (t, (err, v)) = call("errors_recent", json!({"limit": 5, "rollup_hours": 24})).await;
    assert!(!err, "{t}");
    assert_eq!(v["rollup"]["hours"], 24, "{t}");
    for bad in [json!(0), json!(-1), json!(169), json!("x")] {
        let (t, (err, _)) = call("errors_recent", json!({"rollup_hours": bad})).await;
        assert!(err, "{bad}: {t}");
    }
    let (t, (err, _)) = call("errors_recent", json!({"limit": -1})).await;
    assert!(err, "{t}");

    let (t, (_, v)) = call("quotas_summary", json!({})).await;
    assert!(v["headline"].is_string(), "{t}");
    let (t, (_, v)) = call("route_test", json!({"model": "claude-opus-5-5"})).await;
    assert!(
        v["chain"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "acct:cc-1"),
        "{t}"
    );

    let (t, (err, v)) = call("reset_policy_set", json!({"auto_consume_enabled": false})).await;
    transcript += &t;
    assert!(!err);
    assert_eq!(v["policy"]["auto_consume_enabled"], false);
    let (t, (err, v)) = call(
        "reset_policy_set",
        json!({"grant_id": "g-1", "mode": "hold"}),
    )
    .await;
    transcript += &t;
    assert!(!err);
    assert_eq!(v["policy"]["per_grant"]["g-1"], "hold");

    let (t, (err, _)) = call("reset_spend", json!({"grant_id": "does-not-exist"})).await;
    transcript += &t;
    assert!(err);

    let (t, (err, v)) = call(
        "model_route_set",
        json!({"model": "fast", "aliases": ["f"], "tiers": [
            {"strategy": "soonest_7d_reset", "target": {"kind": "subscription_pool", "provider": "claude_code"}},
            {"strategy": "lowest_cost", "target": {"kind": "api_provider_pool", "providers": ["mock"]}}
        ]}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert_eq!(v["tiers"].as_array().unwrap().len(), 2);
    assert!(h.services.config.current().route("f").is_some());

    // Effort overrides survive a save that leaves their keys out (the
    // portal's route editor sends only tiers, aliases and image flag);
    // explicit `null` / `[]` clears them.
    let tiers = json!([
        {"strategy": "soonest_7d_reset", "target": {"kind": "subscription_pool", "provider": "claude_code"}}
    ]);
    let (t, (err, v)) = call(
        "model_route_set",
        json!({"model": "fast", "aliases": ["f"], "tiers": tiers,
               "efforts": ["low", "high"], "default_effort": "high"}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert_eq!(v["efforts"], json!(["low", "high"]));
    let (t, (err, v)) = call(
        "model_route_set",
        json!({"model": "fast", "aliases": ["f"], "tiers": tiers, "image_generation": false}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert_eq!(v["efforts"], json!(["low", "high"]), "{v}");
    assert_eq!(v["default_effort"], "high", "{v}");
    let kept = h.services.config.current().route("fast").unwrap().clone();
    assert_eq!(kept.efforts, vec!["low", "high"]);
    assert_eq!(kept.default_effort.as_deref(), Some("high"));
    // A new effort list without the old default drops the default.
    let (t, (err, v)) = call(
        "model_route_set",
        json!({"model": "fast", "aliases": ["f"], "tiers": tiers, "efforts": ["low"]}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert_eq!(v["efforts"], json!(["low"]));
    assert!(v.get("default_effort").is_none(), "{v}");
    // Explicit null / [] clear.
    let (t, (err, v)) = call(
        "model_route_set",
        json!({"model": "fast", "aliases": ["f"], "tiers": tiers,
               "efforts": [], "default_effort": null}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert!(v.get("efforts").is_none(), "{v}");
    assert!(v.get("default_effort").is_none(), "{v}");
    let cleared = h.services.config.current().route("fast").unwrap().clone();
    assert!(cleared.efforts.is_empty() && cleared.default_effort.is_none());

    // Speed overrides work the same way: absent keeps, a new list drops a
    // stale default, `null` / `[]` clears; non-canonical names are refused.
    let (t, (err, v)) = call(
        "model_route_set",
        json!({"model": "fast", "aliases": ["f"], "tiers": tiers,
               "speeds": ["standard", "fast"], "default_speed": "fast"}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert_eq!(v["speeds"], json!(["standard", "fast"]));
    assert_eq!(v["default_speed"], "fast");
    let (t, (err, v)) = call(
        "model_route_set",
        json!({"model": "fast", "aliases": ["f"], "tiers": tiers, "image_generation": false}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert_eq!(v["speeds"], json!(["standard", "fast"]), "{v}");
    assert_eq!(v["default_speed"], "fast", "{v}");
    let kept = h.services.config.current().route("fast").unwrap().clone();
    assert_eq!(kept.speeds, vec!["standard", "fast"]);
    assert_eq!(kept.default_speed.as_deref(), Some("fast"));
    let (t, (err, v)) = call(
        "model_route_set",
        json!({"model": "fast", "aliases": ["f"], "tiers": tiers, "speeds": ["standard"]}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert_eq!(v["speeds"], json!(["standard"]));
    assert!(v.get("default_speed").is_none(), "{v}");
    let (t, (err, _)) = call(
        "model_route_set",
        json!({"model": "fast", "aliases": ["f"], "tiers": tiers, "speeds": ["priority"]}),
    )
    .await;
    transcript += &t;
    assert!(err, "{t}");
    let (t, (err, v)) = call(
        "model_route_set",
        json!({"model": "fast", "aliases": ["f"], "tiers": tiers,
               "speeds": null, "default_speed": null}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert!(v.get("speeds").is_none(), "{v}");
    assert!(v.get("default_speed").is_none(), "{v}");
    let cleared = h.services.config.current().route("fast").unwrap().clone();
    assert!(cleared.speeds.is_empty() && cleared.default_speed.is_none());
    // `[]` clears a list (and the default it held) the same way.
    let (t, (err, v)) = call(
        "model_route_set",
        json!({"model": "fast", "aliases": ["f"], "tiers": tiers,
               "speeds": ["standard", "fast"], "default_speed": "fast"}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert_eq!(v["speeds"], json!(["standard", "fast"]));
    let (t, (err, v)) = call(
        "model_route_set",
        json!({"model": "fast", "aliases": ["f"], "tiers": tiers, "speeds": []}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert!(v.get("speeds").is_none(), "{v}");
    assert!(v.get("default_speed").is_none(), "{v}");
    let cleared = h.services.config.current().route("fast").unwrap().clone();
    assert!(cleared.speeds.is_empty() && cleared.default_speed.is_none());

    let (t, (err, v)) = call(
        "api_provider_upsert",
        json!({"id": "second", "dialect": "anthropic_messages", "base_url": "https://example.invalid",
               "api_keys": ["sk-second-secret-key-999999"], "monthly_cap_usd": 5.0}),
    )
    .await;
    transcript += &t;
    assert!(!err, "{t}");
    assert_eq!(v["keys"].as_array().unwrap().len(), 1);
    assert!(!t.contains("sk-second-secret-key-999999"));

    let (t, (err, v)) = call("api_provider_delete", json!({"id": "second"})).await;
    transcript += &t;
    assert!(!err);
    assert_eq!(v["deleted"], "second");

    // Per-model locks of the removed account go with it; others stay.
    let now = h.services.pool.now();
    for key in ["acct:ag-1:gemini-3-pro", "acct:cc-1:gemini-3-pro"] {
        h.services.pool.locks().observe_rejection(
            key,
            pill_router_core::routing::LockKind::Hard,
            now,
            now + chrono::Duration::hours(1),
            "model not on plan",
        );
    }
    // Its organization goes too; other accounts keep theirs.
    h.services.pool.orgs().set("ag-1", "org-removed");
    h.services.pool.orgs().set("cc-1", "org-kept");
    let (t, (err, _)) = call("account_remove", json!({"account_id": "ag-1"})).await;
    transcript += &t;
    assert!(!err, "{t}");
    assert!(h.services.config.current().account("ag-1").is_none());
    assert_eq!(h.services.pool.orgs().get("ag-1"), None);
    assert_eq!(
        h.services.pool.orgs().get("cc-1").as_deref(),
        Some("org-kept")
    );
    let locks = h.services.pool.locks();
    assert!(locks.get("acct:ag-1:gemini-3-pro", now).is_none());
    assert!(locks.get("acct:cc-1:gemini-3-pro", now).is_some());

    // The invariant: nothing any tool returned contains a stored secret.
    assert_no_secrets(&transcript);
    assert!(!transcript.contains("sk-second-secret-key-999999"));
    // The api provider list shows hints only, and sensitive headers redacted.
    let (t, _) = call("api_provider_list", json!({})).await;
    assert!(t.contains("[REDACTED]"));
    assert_no_secrets(&t);
}

#[tokio::test]
async fn read_only_vs_admin_scopes() {
    let h = harness().await;
    let (_, ro) = h
        .services
        .db
        .create_mcp_token("reader", McpScope::ReadOnly, None)
        .unwrap();
    let (_, admin) = h
        .services
        .db
        .create_mcp_token("operator", McpScope::Admin, None)
        .unwrap();
    h.services
        .config
        .update(|c| {
            c.auth.mcp = McpAuthMode::BearerTokens;
            Ok(())
        })
        .unwrap();

    let none = mcp(&h.app, "ping", json!({}), None).await;
    assert_eq!(none.status, 401);
    assert!(none.headers.get("www-authenticate").is_some());
    let bad = mcp(&h.app, "ping", json!({}), Some("prm-wrong")).await;
    assert_eq!(bad.status, 401);

    // read-only: sees read tools only, may call them, admin tools are forbidden
    let list = mcp(&h.app, "tools/list", json!({}), Some(ro.expose())).await;
    let names: Vec<&str> = list.body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"quotas_summary"));
    assert!(names.contains(&"events_recent"));
    assert!(names.contains(&"diagnostics_cache_recent"));
    assert!(!names.contains(&"account_remove"));
    assert!(!names.contains(&"reset_spend"));
    assert!(!names.contains(&"account_model_lock_clear"));
    assert!(
        !names.contains(&"api_provider_models"),
        "asking a provider with its key is admin-only"
    );
    let ok = mcp(
        &h.app,
        "tools/call",
        json!({"name": "models_list", "arguments": {}}),
        Some(ro.expose()),
    )
    .await;
    assert_eq!(ok.body["result"]["isError"], false);
    for admin_tool in [
        "account_remove",
        "account_toggle",
        "account_model_lock_clear",
        "reset_policy_set",
        "api_provider_upsert",
        "model_route_set",
        "model_route_delete",
    ] {
        let denied = mcp(
            &h.app,
            "tools/call",
            json!({"name": admin_tool, "arguments": {"account_id": "cc-1"}}),
            Some(ro.expose()),
        )
        .await;
        assert_eq!(
            denied.body["error"]["code"], -32003,
            "{admin_tool}: {}",
            denied.text
        );
    }
    assert!(h.services.config.current().account("cc-1").is_some());

    // admin: full catalog and admin tools work
    let list = mcp(&h.app, "tools/list", json!({}), Some(admin.expose())).await;
    assert_eq!(list.body["result"]["tools"].as_array().unwrap().len(), 30);
    let toggled = mcp(
        &h.app,
        "tools/call",
        json!({"name": "account_toggle", "arguments": {"account_id": "cc-1", "enabled": false}}),
        Some(admin.expose()),
    )
    .await;
    assert_eq!(toggled.body["result"]["isError"], false, "{}", toggled.text);
    assert!(!h.services.config.current().account("cc-1").unwrap().enabled);

    // data-plane keys are accepted as read-only only when explicitly allowed
    let (_, key) = h
        .services
        .db
        .create_api_key(&NewApiKey {
            name: "ci".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        mcp(&h.app, "ping", json!({}), Some(key.expose()))
            .await
            .status,
        401
    );
    h.services
        .config
        .update(|c| {
            c.auth.mcp_accept_api_keys = true;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        mcp(&h.app, "ping", json!({}), Some(key.expose()))
            .await
            .status,
        200
    );
    let denied = mcp(
        &h.app,
        "tools/call",
        json!({"name": "account_remove", "arguments": {"account_id": "cc-1"}}),
        Some(key.expose()),
    )
    .await;
    assert_eq!(denied.body["error"]["code"], -32003);
    let models = mcp(
        &h.app,
        "tools/call",
        json!({"name": "models_list", "arguments": {}}),
        Some(key.expose()),
    )
    .await;
    assert_eq!(models.status, 200, "{}", models.text);
    assert_eq!(models.body["result"]["isError"], false, "{}", models.text);

    // A model-restricted key never reaches the control plane: its read tools
    // would reveal models and routes outside the key's allowlist.
    let (_, narrow) = h
        .services
        .db
        .create_api_key(&NewApiKey {
            name: "narrow".into(),
            allowed_models: vec!["public-alias".into()],
            ..Default::default()
        })
        .unwrap();
    for (method, params) in [
        ("ping", json!({})),
        (
            "tools/call",
            json!({"name": "models_list", "arguments": {}}),
        ),
    ] {
        let r = mcp(&h.app, method, params, Some(narrow.expose())).await;
        assert_eq!(r.status, 401, "{method}: {}", r.text);
        assert!(!r.text.contains("claude-opus-5-5"), "{method}: {}", r.text);
    }
}

#[tokio::test]
async fn stdio_bridge_round_trips_against_a_live_server() {
    let h = harness().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = h.app.clone();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let input = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "models_list", "arguments": {}}}),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n")
        + "\nnot-json\n";
    let mut out = Vec::new();
    let bridge = pill_router_mcp::StdioBridge::new(&format!("http://{addr}"), None);
    bridge.run(input.as_bytes(), &mut out).await.unwrap();
    let lines: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // initialize, tools/call, parse error (the notification yields nothing)
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[0]["result"]["serverInfo"]["name"], "pill-router");
    assert!(lines[1]["result"]["structuredContent"]["models"].is_array());
    assert_eq!(lines[2]["error"]["code"], -32700);
}

#[tokio::test]
async fn a_batch_over_the_limit_is_refused_whole() {
    let h = harness().await;
    let enabled = || {
        let cfg = h.services.config.current();
        cfg.accounts
            .iter()
            .find(|a| a.id == "cc-1")
            .unwrap()
            .enabled
    };
    assert!(enabled());
    // The first message would switch the account off.
    let batch = |len: usize| {
        let mut items = vec![json!({
            "jsonrpc": "2.0", "id": 0, "method": "tools/call",
            "params": {"name": "account_toggle",
                       "arguments": {"account_id": "cc-1", "enabled": false}}
        })];
        items.extend((1..len).map(|id| json!({"jsonrpc": "2.0", "id": id, "method": "ping"})));
        json_req("POST", "/mcp", Value::Array(items), &[])
    };
    let r = send(&h.app, batch(17)).await;
    assert!(r.body.is_object(), "one answer, not a batch: {}", r.text);
    assert_eq!(r.body["error"]["code"], -32600, "{}", r.text);
    assert_eq!(r.body["id"], Value::Null);
    assert!(enabled(), "a message of the refused batch ran");

    let r = send(&h.app, batch(16)).await;
    let answers = r.body.as_array().unwrap();
    assert_eq!(answers.len(), 16);
    assert!(
        answers.iter().all(|a| a["result"].is_object()),
        "{}",
        r.text
    );
    assert!(!enabled(), "{}", r.text);
}
