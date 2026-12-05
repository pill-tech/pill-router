//! Account metadata over the Admin API and MCP: plan tiers the pollers read
//! are persisted, and labels can be renamed without touching account state.

mod common;

use axum::Json;
use axum::routing::{get as route_get, post};
use common::*;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::sync::Arc;

/// Mock Anthropic OAuth endpoints. `tier` is the profile's rate-limit tier;
/// `None` makes the profile endpoint fail.
async fn mock_anthropic(tier: Arc<Mutex<Option<String>>>) -> String {
    let app = axum::Router::new()
        .route(
            "/oauth/token",
            post(|| async {
                Json(json!({
                    "access_token": "at-signin-test",
                    "refresh_token": "rt-signin-test",
                    "expires_in": 3600
                }))
            }),
        )
        .route(
            "/api/oauth/usage",
            route_get(|| async {
                Json(json!({
                    "five_hour": {"utilization": 5, "resets_at": "2030-01-01T05:00:00Z"},
                    "seven_day": {"utilization": 20, "resets_at": "2030-01-07T00:00:00Z"}
                }))
            }),
        )
        .route(
            "/api/oauth/profile",
            route_get(move || {
                let tier = tier.lock().clone();
                async move {
                    match tier {
                        Some(t) => (
                            axum::http::StatusCode::OK,
                            Json(json!({"organization": {"rate_limit_tier": t}})),
                        ),
                        None => (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"error": "unavailable"})),
                        ),
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn with_mock(h: &Harness) -> Arc<Mutex<Option<String>>> {
    let tier = Arc::new(Mutex::new(Some("default_claude_max_5x".to_string())));
    let base = mock_anthropic(tier.clone()).await;
    h.services
        .config
        .update(|c| {
            c.pollers.anthropic_base_url = base.clone();
            c.signin.claude_code = Some(pill_router_core::config::SigninProviderConfig {
                token_url: Some(format!("{base}/oauth/token")),
                ..Default::default()
            });
            Ok(())
        })
        .unwrap();
    tier
}

async fn listed(h: &Harness, id: &str) -> Value {
    let r = send(&h.app, get("/api/accounts", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    r.body["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("{id} not listed: {}", r.text))
}

fn config_file(h: &Harness) -> String {
    std::fs::read_to_string(h.services.config.path().unwrap()).unwrap()
}

fn patch(id: &str, body: Value) -> axum::http::Request<axum::body::Body> {
    json_req("PATCH", &format!("/api/accounts/{id}"), body, &[])
}

#[tokio::test]
async fn health_check_persists_the_polled_plan_and_keeps_it_on_a_blank_poll() {
    let h = harness().await;
    let tier = with_mock(&h).await;
    h.services
        .config
        .update(|c| {
            c.accounts
                .iter_mut()
                .find(|a| a.id == "cc-1")
                .unwrap()
                .plan_tier = String::new();
            Ok(())
        })
        .unwrap();
    assert_eq!(listed(&h, "cc-1").await["plan_tier"], "");

    let r = send(
        &h.app,
        json_req("POST", "/api/accounts/cc-1/health", json!({}), &[]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["accounts"][0]["plan_tier"], "max_5x");
    assert_eq!(listed(&h, "cc-1").await["plan_tier"], "max_5x");
    assert!(config_file(&h).contains("plan_tier = \"max_5x\""));

    // The profile endpoint fails: the known plan stays.
    *tier.lock() = None;
    let r = send(
        &h.app,
        json_req("POST", "/api/accounts/cc-1/health", json!({}), &[]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["accounts"][0]["status"], "active");
    assert!(r.body["accounts"][0]["plan_tier"].is_null());
    assert_eq!(listed(&h, "cc-1").await["plan_tier"], "max_5x");
}

#[tokio::test]
async fn signin_complete_returns_and_lists_the_polled_plan() {
    let h = harness().await;
    let tier = with_mock(&h).await;
    *tier.lock() = Some("default_claude_max_20x".into());
    let start = send(
        &h.app,
        json_req(
            "POST",
            "/api/accounts/signin/start",
            json!({"provider": "claude_code", "label": "Fresh"}),
            &[],
        ),
    )
    .await;
    assert_eq!(start.status, 200, "{}", start.text);
    let auth_url = start.body["auth_url"].as_str().unwrap();
    let state = auth_url
        .split(['?', '&'])
        .find_map(|kv| kv.strip_prefix("state="))
        .unwrap();
    let done = send(
        &h.app,
        json_req(
            "POST",
            "/api/accounts/signin/complete",
            json!({"flow_id": start.body["flow_id"], "input": format!("code1#{state}")}),
            &[],
        ),
    )
    .await;
    assert_eq!(done.status, 200, "{}", done.text);
    assert_eq!(done.body["result"]["plan_tier"], "max_20x");
    assert_eq!(done.body["account"]["plan_tier"], "max_20x");
    let id = done.body["result"]["account_id"].as_str().unwrap();
    assert_eq!(listed(&h, id).await["plan_tier"], "max_20x");
    assert!(!done.text.contains("at-signin-test"));
}

#[tokio::test]
async fn rename_keeps_status_and_persists_everywhere() {
    let h = harness().await;
    let db = &h.services.db;
    db.set_account_status("cc-1", "needs_signin", Some("credential rejected"))
        .unwrap();
    let before = db.get_account("cc-1").unwrap().unwrap();

    let r = send(&h.app, patch("cc-1", json!({"label": "  Work Claude  "}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["label"], "Work Claude");
    assert_eq!(r.body["status"], "needs_signin");
    assert_eq!(r.body["enabled"], true);

    let rec = db.get_account("cc-1").unwrap().unwrap();
    assert_eq!(rec.label, "Work Claude");
    assert_eq!(rec.status, "needs_signin");
    assert_eq!(rec.last_error.as_deref(), Some("credential rejected"));
    assert_eq!(rec.last_checked_at, before.last_checked_at);
    assert!(rec.has_credential);
    assert_eq!(
        h.services.config.current().account("cc-1").unwrap().label,
        "Work Claude"
    );
    assert!(config_file(&h).contains("label = \"Work Claude\""));
    let l = listed(&h, "cc-1").await;
    assert_eq!(l["label"], "Work Claude");
    assert_eq!(l["status"], "needs_signin");

    // A disabled account stays disabled when renamed.
    let r = send(&h.app, patch("ag-1", json!({"enabled": false}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = send(&h.app, patch("ag-1", json!({"label": "Family"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["enabled"], false);
    let l = listed(&h, "ag-1").await;
    assert_eq!(l["label"], "Family");
    assert_eq!(l["enabled"], false);
}

#[tokio::test]
async fn rename_combined_with_enabled_applies_both() {
    let h = harness().await;
    let r = send(
        &h.app,
        patch("cc-1", json!({"label": "Spare", "enabled": false})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["label"], "Spare");
    assert_eq!(r.body["enabled"], false);
    let a = h.services.config.current().account("cc-1").unwrap().clone();
    assert_eq!(a.label, "Spare");
    assert!(!a.enabled);

    // A rejected field rejects the whole patch: the label is not applied.
    let db_label = h.services.db.get_account("ag-1").unwrap().map(|r| r.label);
    let r = send(
        &h.app,
        patch(
            "ag-1",
            json!({"label": "Other", "http_oauth_enabled": true}),
        ),
    )
    .await;
    assert_eq!(r.status, 422, "{}", r.text);
    assert_eq!(
        h.services.config.current().account("ag-1").unwrap().label,
        "family"
    );
    assert_eq!(
        h.services.db.get_account("ag-1").unwrap().map(|r| r.label),
        db_label
    );
}

#[tokio::test]
async fn rename_validation_errors() {
    let h = harness().await;
    for (body, status) in [
        (json!({"label": ""}), 400),
        (json!({"label": "   "}), 400),
        (json!({"label": "two\nlines"}), 400),
        (json!({"label": "cr\rhere"}), 400),
        (json!({"label": "nul\u{0}"}), 400),
        (json!({"label": "x".repeat(129)}), 400),
        (json!({"label": 7}), 400),
        (json!({}), 400),
    ] {
        let r = send(&h.app, patch("cc-1", body.clone())).await;
        assert_eq!(r.status, status, "{body}: {}", r.text);
    }
    let r = send(&h.app, patch("cc-1", json!({}))).await;
    assert!(r.text.contains("label"), "{}", r.text);
    let r = send(&h.app, patch("nope", json!({"label": "Ghost"}))).await;
    assert_eq!(r.status, 404, "{}", r.text);
    // 128 characters is the limit, not over it.
    let r = send(&h.app, patch("cc-1", json!({"label": "y".repeat(128)}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(
        h.services.config.current().account("ag-1").unwrap().label,
        "family"
    );
}

#[tokio::test]
async fn mcp_account_toggle_renames() {
    let h = harness().await;
    let list = mcp(&h.app, "tools/list", json!({}), None).await;
    let tool = list.body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "account_toggle")
        .unwrap()
        .clone();
    assert_eq!(tool["inputSchema"]["properties"]["label"]["type"], "string");

    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "account_toggle", "arguments": {"account_id": "cc-1", "label": "Renamed"}}),
        None,
    )
    .await;
    assert_eq!(r.body["result"]["isError"], false, "{}", r.text);
    assert_eq!(r.body["result"]["structuredContent"]["label"], "Renamed");
    let listed = mcp(
        &h.app,
        "tools/call",
        json!({"name": "accounts_list", "arguments": {}}),
        None,
    )
    .await;
    let accounts = listed.body["result"]["structuredContent"]["accounts"]
        .as_array()
        .unwrap();
    assert!(
        accounts
            .iter()
            .any(|a| a["id"] == "cc-1" && a["label"] == "Renamed")
    );

    let bad = mcp(
        &h.app,
        "tools/call",
        json!({"name": "account_toggle", "arguments": {"account_id": "cc-1", "label": " "}}),
        None,
    )
    .await;
    assert_eq!(bad.body["result"]["isError"], true, "{}", bad.text);
}
