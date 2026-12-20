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
            json!({"provider": "claude_code", "label": "  Fresh  "}),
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
    // The label was trimmed before the flow started.
    assert_eq!(listed(&h, id).await["label"], "Fresh");
    assert_eq!(id, "cc-fresh");
    assert!(!done.text.contains("at-signin-test"));
    // A new Claude Code account starts on HTTP OAuth, persisted explicitly.
    assert_eq!(done.body["account"]["http_oauth_enabled"], true);
    assert_eq!(listed(&h, id).await["http_oauth_enabled"], true);
    assert!(
        h.services
            .config
            .current()
            .account(id)
            .unwrap()
            .http_oauth_enabled
    );
}

/// Starts and completes a new Claude Code sign-in through the HTTP API.
async fn add_via_signin(h: &Harness, start_body: Value) -> Value {
    let start = send(&h.app, signin_start(start_body)).await;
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
    done.body["account"].clone()
}

#[tokio::test]
async fn signin_start_http_oauth_choice_is_kept_and_checked() {
    let h = harness().await;
    with_mock(&h).await;
    // An explicit `false` keeps a new Claude Code account ACP-only, `true`
    // and the default put it on HTTP OAuth.
    for (label, body, want) in [
        (
            "Opt out",
            json!({"provider": "claude_code", "label": "Opt out", "http_oauth_enabled": false}),
            false,
        ),
        (
            "Opt in",
            json!({"provider": "claude_code", "label": "Opt in", "http_oauth_enabled": true}),
            true,
        ),
        (
            "Plain",
            json!({"provider": "claude_code", "label": "Plain"}),
            true,
        ),
    ] {
        let acct = add_via_signin(&h, body).await;
        assert_eq!(acct["http_oauth_enabled"], want, "{label}");
        let id = acct["id"].as_str().unwrap();
        assert_eq!(listed(&h, id).await["http_oauth_enabled"], want, "{label}");
    }
    // The opt-out is written to the config file explicitly, so a reload keeps it.
    let reloaded = pill_router_core::config::RouterConfig::parse(&config_file(&h)).unwrap();
    assert!(!reloaded.account("cc-opt-out").unwrap().http_oauth_enabled);
    assert!(reloaded.account("cc-plain").unwrap().http_oauth_enabled);

    let pending = h.services.signin.pending().await;
    // ACP-only providers can never start on HTTP OAuth.
    for provider in ["antigravity", "muse"] {
        let r = send(
            &h.app,
            signin_start(json!({"provider": provider, "label": "x", "http_oauth_enabled": true})),
        )
        .await;
        assert_eq!(r.status, 422, "{provider}: {}", r.text);
        assert!(r.text.contains("compliance_violation"), "{}", r.text);
    }
    // A re-sign keeps the account's own setting; choosing one is refused.
    let before = h.services.config.current().account("cc-1").unwrap().clone();
    let r = send(
        &h.app,
        signin_start(
            json!({"provider": "claude_code", "account_id": "cc-1", "http_oauth_enabled": true}),
        ),
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.text);
    assert!(r.text.contains("http_oauth_enabled"), "{}", r.text);
    assert_eq!(
        h.services.signin.pending().await,
        pending,
        "no flow started"
    );
    assert_eq!(
        h.services.config.current().account("cc-1").unwrap(),
        &before
    );
    // A wrong type is a plain bad request.
    let r = send(
        &h.app,
        signin_start(json!({"provider": "claude_code", "label": "y", "http_oauth_enabled": "yes"})),
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.text);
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

/// Re-enabling an Antigravity account clears its failed catalog-probe
/// backoff: the next background catalog pass probes it again rather than
/// waiting out the backoff (up to the hourly cadence).
#[tokio::test]
async fn re_enabling_an_account_clears_its_catalog_probe_backoff() {
    let h = harness().await;
    let s = &h.services;
    // A probe server on PATH; ag-1 has no credential, so each probe fails
    // ("account needs to sign in") without starting it.
    s.config
        .update(|c| {
            c.harness.binaries.insert(
                pill_router_core::SubscriptionProvider::Antigravity,
                pill_router_core::config::HarnessBinary {
                    path: mock_bin(),
                    args: vec![],
                },
            );
            Ok(())
        })
        .unwrap();
    let probed = |r: &pill_router_acp::RefreshSummary| {
        r.errors.iter().any(|e| e.source_id == "ag-1")
            || r.refreshed_sources.iter().any(|e| e.source_id == "ag-1")
    };
    for _ in 0..2 {
        let r = s.catalog_sync.refresh_background().await;
        assert!(probed(&r), "{r:?}");
    }
    assert_eq!(s.catalog_sync.probe_failures("ag-1"), 2);
    let r = s.catalog_sync.refresh_background().await;
    assert!(!probed(&r), "{r:?}");
    // Renaming, or enabling an account already enabled, keeps the backoff.
    for body in [json!({"label": "Gem"}), json!({"enabled": true})] {
        let r = send(&h.app, patch("ag-1", body.clone())).await;
        assert_eq!(r.status, 200, "{body}: {}", r.text);
        assert_eq!(s.catalog_sync.probe_failures("ag-1"), 2, "{body}");
    }
    // Off and on again: cleared, and the next background pass probes it.
    let r = send(&h.app, patch("ag-1", json!({"enabled": false}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(s.catalog_sync.probe_failures("ag-1"), 2);
    let r = send(&h.app, patch("ag-1", json!({"enabled": true}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(s.catalog_sync.probe_failures("ag-1"), 0);
    let r = s.catalog_sync.refresh_background().await;
    assert!(probed(&r), "{r:?}");
}

#[tokio::test]
async fn re_enabling_an_account_lifts_a_live_verification_latch() {
    use pill_router_acp::pollers::{PollResult, apply_poll_result};
    use pill_router_acp::validation::{latch_validation_required, validation_latched_at};
    let h = harness().await;
    let s = &h.services;
    s.db.upsert_account(
        "ag-1",
        pill_router_core::SubscriptionProvider::Antigravity,
        "ag-1",
        "active",
    )
    .unwrap();
    latch_validation_required(
        &s.pool,
        &s.db,
        "ag-1",
        pill_router_core::SubscriptionProvider::Antigravity,
        "Google account verification required",
        chrono::Utc::now(),
    )
    .unwrap();
    // Renaming, or enabling an account already enabled, is not a recovery.
    for body in [json!({"label": "Gem"}), json!({"enabled": true})] {
        let r = send(&h.app, patch("ag-1", body.clone())).await;
        assert_eq!(r.status, 200, "{body}: {}", r.text);
        assert!(
            validation_latched_at(&s.db, "ag-1").unwrap().is_some(),
            "{body}"
        );
        // Nor does it rewrite the stored status or its reason.
        let row = s.db.get_account("ag-1").unwrap().unwrap();
        assert_eq!(row.status, "validation_required", "{body}");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Google account verification required"),
            "{body}"
        );
    }
    let acct = s.config.current().account("ag-1").unwrap().clone();
    assert_eq!(
        apply_poll_result(&s.pool, &s.db, &acct, &PollResult::default()).unwrap(),
        "validation_required"
    );
    // Turning it off and on again is the operator's explicit clear.
    let r = send(&h.app, patch("ag-1", json!({"enabled": false}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(validation_latched_at(&s.db, "ag-1").unwrap().is_some());
    let r = send(&h.app, patch("ag-1", json!({"enabled": true}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(validation_latched_at(&s.db, "ag-1").unwrap().is_none());
    assert!(
        s.pool
            .quotas()
            .get("ag-1")
            .is_none_or(|q| !q.validation_required)
    );
    let acct = s.config.current().account("ag-1").unwrap().clone();
    assert_eq!(
        apply_poll_result(&s.pool, &s.db, &acct, &PollResult::default()).unwrap(),
        "active"
    );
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

fn add_account(h: &Harness, id: &str, provider: &str, label: &str) {
    let a: pill_router_core::AccountConfig =
        serde_json::from_value(json!({"id": id, "provider": provider, "label": label})).unwrap();
    h.services
        .config
        .update(|c| {
            c.accounts.push(a);
            Ok(())
        })
        .unwrap();
}

fn label_of(h: &Harness, id: &str) -> String {
    h.services
        .config
        .current()
        .account(id)
        .unwrap()
        .label
        .clone()
}

#[tokio::test]
async fn rename_rejects_a_label_another_account_of_the_provider_uses() {
    let h = harness().await;
    add_account(&h, "cc-2", "claude_code", "Second");
    h.services
        .db
        .upsert_account(
            "cc-2",
            pill_router_core::SubscriptionProvider::ClaudeCode,
            "Second",
            "active",
        )
        .unwrap();
    let db_label = |id: &str| h.services.db.get_account(id).unwrap().unwrap().label;
    let before = db_label("cc-1");

    // Trimmed and case-insensitive, and the whole patch is refused.
    for taken in ["Second", "  second ", "SECOND"] {
        let r = send(
            &h.app,
            patch("cc-1", json!({"label": taken, "enabled": false})),
        )
        .await;
        assert_eq!(r.status, 409, "{taken}: {}", r.text);
        assert!(r.text.contains("cc-2"), "{}", r.text);
        assert!(r.text.contains("claude_code"), "{}", r.text);
    }
    assert_eq!(label_of(&h, "cc-1"), "primary");
    assert!(h.services.config.current().account("cc-1").unwrap().enabled);
    assert_eq!(db_label("cc-1"), before);
    assert_eq!(listed(&h, "cc-1").await["label"], "primary");

    // An account may change the case of its own label.
    let r = send(&h.app, patch("cc-1", json!({"label": "PRIMARY"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(label_of(&h, "cc-1"), "PRIMARY");

    // Another provider's account may share the label (ag-1 is "family").
    let r = send(&h.app, patch("cc-1", json!({"label": "Family"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(label_of(&h, "cc-1"), "Family");
    assert_eq!(label_of(&h, "ag-1"), "family");

    // The freed label can be taken by the other account.
    let r = send(&h.app, patch("cc-2", json!({"label": "primary"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(label_of(&h, "cc-2"), "primary");

    // MCP gives the same conflict as a tool error.
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "account_toggle", "arguments": {"account_id": "cc-2", "label": "family"}}),
        None,
    )
    .await;
    assert_eq!(r.body["result"]["isError"], true, "{}", r.text);
    assert_eq!(r.body["result"]["structuredContent"]["error"], "conflict");
    assert_eq!(label_of(&h, "cc-2"), "primary");
}

#[tokio::test]
async fn rename_keeps_credential_grants_quota_and_routing() {
    let h = harness().await;
    let s = &h.services;
    // An explicit pool naming the account, a banked grant and a quota row.
    s.config
        .update(|c| {
            let route: pill_router_core::routing::ModelRoute = serde_json::from_value(json!({
                "model": "claude-pinned",
                "tiers": [{"target": {"kind": "subscription_pool", "provider": "claude_code", "accounts": ["cc-1"]}}]
            }))
            .unwrap();
            c.models.push(route);
            Ok(())
        })
        .unwrap();
    let grant: pill_router_core::grants::BankedGrant = serde_json::from_value(json!({
        "id": "g-1", "account_id": "cc-1", "provider": "claude_code", "label": "Weekly reset",
        "scope": {"type": "all_models"}, "clears": ["seven_day"]
    }))
    .unwrap();
    s.db.save_grants("cc-1", &[grant]).unwrap();
    let cred_before =
        s.db.account_credential_secret(&s.vault, "cc-1")
            .unwrap()
            .unwrap();
    let routes_before = serde_json::to_value(&s.config.current().models).unwrap();
    let grants_before = serde_json::to_value(s.db.list_grants().unwrap()).unwrap();

    let r = send(&h.app, patch("cc-1", json!({"label": "Renamed"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["id"], "cc-1", "the id never changes");
    assert_eq!(r.body["plan_tier"], "max_20x");
    assert_eq!(r.body["grants"][0]["id"], "g-1");

    let cred_after =
        s.db.account_credential_secret(&s.vault, "cc-1")
            .unwrap()
            .unwrap();
    assert_eq!(cred_before.expose(), cred_after.expose());
    assert_eq!(
        serde_json::to_value(&s.config.current().models).unwrap(),
        routes_before
    );
    assert_eq!(
        serde_json::to_value(s.db.list_grants().unwrap()).unwrap(),
        grants_before
    );
    let a = s.config.current().account("cc-1").unwrap().clone();
    assert_eq!(a.plan_tier, "max_20x");
    assert!(a.enabled);
    assert!(!r.text.contains(OAUTH_ACCESS));
}

#[tokio::test]
async fn listed_plan_tiers_are_trimmed() {
    let h = harness().await;
    h.services
        .config
        .update(|c| {
            c.accounts
                .iter_mut()
                .find(|a| a.id == "cc-1")
                .unwrap()
                .plan_tier = "  max_5x \t".into();
            Ok(())
        })
        .unwrap();
    assert_eq!(listed(&h, "cc-1").await["plan_tier"], "max_5x");
    assert_eq!(listed(&h, "ag-1").await["plan_tier"], "");
}

#[tokio::test]
async fn bootstrap_fills_blank_plans_from_stored_credentials() {
    use pill_router::app::bootstrap;
    use pill_router_core::{ConfigStore, MasterKey, OAuthCredential, RouterConfig, system_clock};

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let path = dir.path().join("pill-router.toml");
    std::fs::write(
        &path,
        format!(
            r#"
[server]
data_dir = {data:?}

[pollers]
enabled = false

[[accounts]]
id = "cc-off"
provider = "claude_code"
label = "Off"
enabled = false

[[accounts]]
id = "cx-1"
provider = "codex"
label = "Codex"
plan_tier = "plus"
"#,
            data = data.display().to_string()
        ),
    )
    .unwrap();
    // Credentials stored by an earlier run, before this start.
    {
        std::fs::create_dir_all(&data).unwrap();
        let db = pill_router_core::Database::open(&data).unwrap();
        let vault = pill_router_core::Vault::new(MasterKey::from_bytes([7; 32]));
        for (id, provider, plan) in [
            (
                "cc-off",
                pill_router_core::SubscriptionProvider::ClaudeCode,
                "max_5x",
            ),
            ("cx-1", pill_router_core::SubscriptionProvider::Codex, "pro"),
        ] {
            db.upsert_account(id, provider, id, "active").unwrap();
            let cred = OAuthCredential {
                access_token: format!("at-{id}").into(),
                plan_tier: Some(plan.into()),
                ..Default::default()
            };
            db.set_account_credential(&vault, id, &cred.to_secret(), None)
                .unwrap();
        }
    }
    assert!(!std::fs::read_to_string(&path).unwrap().contains("max_5x"));
    // Pollers are off and cc-off is disabled: only startup can fill it in.
    let s = bootstrap(
        ConfigStore::new(RouterConfig::load(&path).unwrap(), Some(path.clone())).unwrap(),
        system_clock(),
        Some(MasterKey::from_bytes([7; 32])),
    )
    .unwrap();
    let cfg = s.config.current();
    assert_eq!(cfg.account("cc-off").unwrap().plan_tier, "max_5x");
    assert_eq!(
        cfg.account("cx-1").unwrap().plan_tier,
        "plus",
        "known plans stay"
    );
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("plan_tier = \"max_5x\"")
    );
    let app = pill_router::app::build_router(&s);
    let r = send(&app, get("/api/accounts", &[])).await;
    let off = r.body["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "cc-off")
        .unwrap()
        .clone();
    assert_eq!(off["plan_tier"], "max_5x");
    assert_eq!(off["enabled"], false);
}

fn signin_start(body: Value) -> axum::http::Request<axum::body::Body> {
    json_req("POST", "/api/accounts/signin/start", body, &[])
}

#[tokio::test]
async fn signin_start_refuses_a_new_account_label_the_provider_already_uses() {
    let h = harness().await;
    let pending = h.services.signin.pending().await;
    // cc-1 is "primary": trimmed and case-insensitive, refused before any flow.
    for taken in ["primary", "  PRIMARY ", "Primary"] {
        let r = send(
            &h.app,
            signin_start(json!({"provider": "claude_code", "label": taken})),
        )
        .await;
        assert_eq!(r.status, 409, "{taken}: {}", r.text);
        assert!(
            r.text.contains("cc-1") && r.text.contains("claude_code"),
            "{}",
            r.text
        );
    }
    // The rename rules apply to a new account's label.
    for (bad, why) in [
        (json!("two\nlines"), "control"),
        (json!("x".repeat(129)), "longer"),
    ] {
        let r = send(
            &h.app,
            signin_start(json!({"provider": "claude_code", "label": bad})),
        )
        .await;
        assert_eq!(r.status, 400, "{}", r.text);
        assert!(r.text.contains(why), "{}", r.text);
    }
    assert_eq!(
        h.services.signin.pending().await,
        pending,
        "no flow started"
    );

    // Another provider may use it, and a blank label still falls back to the id.
    for body in [
        json!({"provider": "codex", "label": "Primary"}),
        json!({"provider": "claude_code", "label": "   "}),
        json!({"provider": "claude_code"}),
    ] {
        let r = send(&h.app, signin_start(body.clone())).await;
        assert_eq!(r.status, 200, "{body}: {}", r.text);
        assert!(r.body["flow_id"].is_string());
    }

    // A re-sign keeps the account's own label: a blank or even a taken label
    // is not checked.
    add_account(&h, "cc-2", "claude_code", "Second");
    for label in ["", "  ", "second", "primary"] {
        let r = send(
            &h.app,
            signin_start(json!({"provider": "claude_code", "account_id": "cc-1", "label": label})),
        )
        .await;
        assert_eq!(r.status, 200, "{label:?}: {}", r.text);
    }

    // MCP gives the same conflict as a tool error.
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "account_signin_start", "arguments": {"provider": "claude_code", "label": "SECOND"}}),
        None,
    )
    .await;
    assert_eq!(r.body["result"]["isError"], true, "{}", r.text);
    assert_eq!(r.body["result"]["structuredContent"]["error"], "conflict");
    assert!(r.text.contains("cc-2"), "{}", r.text);
}

#[tokio::test]
async fn resending_the_own_label_is_not_refused_by_an_older_duplicate() {
    let h = harness().await;
    // A duplicate pair from before labels had to be unique.
    add_account(&h, "cc-dup", "claude_code", "Primary");

    // Re-sending its own label (any case) with another change applies both.
    let r = send(
        &h.app,
        patch("cc-1", json!({"label": "primary", "enabled": false})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["enabled"], false);
    let r = send(&h.app, patch("cc-1", json!({"label": " PRIMARY "}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(label_of(&h, "cc-1"), "PRIMARY");
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "account_toggle", "arguments": {"account_id": "cc-dup", "label": "Primary", "enabled": false}}),
        None,
    )
    .await;
    assert_eq!(r.body["result"]["isError"], false, "{}", r.text);

    // Moving away and back is a real rename, and the duplicate still blocks it.
    let r = send(&h.app, patch("cc-1", json!({"label": "Elsewhere"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = send(&h.app, patch("cc-1", json!({"label": "primary"}))).await;
    assert_eq!(r.status, 409, "{}", r.text);
    assert!(r.text.contains("cc-dup"), "{}", r.text);
    assert_eq!(label_of(&h, "cc-1"), "Elsewhere");
}

#[tokio::test]
async fn health_check_keeps_the_configured_plan_when_the_profile_fails() {
    let h = harness().await;
    let tier = with_mock(&h).await;
    *tier.lock() = None; // profile 500, usage 200
    // The credential only knows Claude Code's coarse "max".
    let cred = pill_router_core::OAuthCredential {
        access_token: "at-coarse".into(),
        refresh_token: Some("rt-coarse".into()),
        plan_tier: Some("max".into()),
        ..Default::default()
    };
    h.services
        .db
        .set_account_credential(&h.services.vault, "cc-1", &cred.to_secret(), None)
        .unwrap();
    let rev = h.services.config.revision();
    let r = send(
        &h.app,
        json_req("POST", "/api/accounts/cc-1/health", json!({}), &[]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["accounts"][0]["status"], "active");
    assert!(r.body["accounts"][0]["plan_tier"].is_null(), "{}", r.text);
    assert_eq!(listed(&h, "cc-1").await["plan_tier"], "max_20x");
    assert_eq!(h.services.config.revision(), rev, "no config write");
    assert!(config_file(&h).contains("plan_tier = \"max_20x\""));
}

#[tokio::test]
async fn listed_accounts_show_their_own_per_model_locks() {
    use chrono::Duration;
    use pill_router_core::routing::{LockKind, account_key, account_model_key};
    let h = harness().await;
    // `cc-1b` shares the `cc-1` prefix: its locks must never show on `cc-1`.
    add_account(&h, "cc-1b", "claude_code", "Prefix twin");
    let locks = h.services.pool.locks();
    let now = h.services.pool.now();
    let plan = "plan does not include this model (model_not_supported)";
    locks.observe_rejection(
        &account_model_key("cc-1", "claude-opus-5-5"),
        LockKind::Hard,
        now,
        now + Duration::hours(1),
        plan,
    );
    locks.observe_rejection(
        &account_model_key("cc-1", "claude-fable-5-1"),
        LockKind::Transient,
        now,
        now + Duration::minutes(5),
        "529",
    );
    // Already expired: never listed.
    locks.observe_rejection(
        &account_model_key("cc-1", "claude-haiku-5-5"),
        LockKind::Hard,
        now - Duration::hours(2),
        now - Duration::hours(1),
        "old",
    );
    locks.observe_rejection(
        &account_model_key("cc-1b", "claude-opus-5-5"),
        LockKind::Hard,
        now,
        now + Duration::hours(1),
        "twin",
    );
    // The account-wide lock stays under `lock`, not `model_locks`.
    locks.observe_rejection(
        &account_key("cc-1"),
        LockKind::Transient,
        now,
        now + Duration::minutes(1),
        "busy",
    );

    let a = listed(&h, "cc-1").await;
    assert_eq!(a["lock"]["reason"], "busy");
    let ml = a["model_locks"].as_array().unwrap();
    let models: Vec<&str> = ml.iter().map(|l| l["model"].as_str().unwrap()).collect();
    assert_eq!(models, ["claude-fable-5-1", "claude-opus-5-5"]);
    assert_eq!(ml[1]["kind"], "hard");
    assert_eq!(ml[1]["reason"], plan);
    assert!(ml[1]["rejected_at"].is_string() && ml[1]["until"].is_string());
    assert_eq!(ml[0]["kind"], "transient");

    let twin = listed(&h, "cc-1b").await;
    let tl = twin["model_locks"].as_array().unwrap();
    assert_eq!(tl.len(), 1);
    assert_eq!(
        (&tl[0]["model"], &tl[0]["reason"]),
        (&json!("claude-opus-5-5"), &json!("twin"))
    );
    assert_eq!(listed(&h, "ag-1").await["model_locks"], json!([]));

    // MCP `accounts_list` carries the same view.
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "accounts_list", "arguments": {}}),
        None,
    )
    .await;
    let via_mcp = r.body["result"]["structuredContent"]["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "cc-1")
        .cloned()
        .unwrap();
    assert_eq!(via_mcp["model_locks"], a["model_locks"]);

    // Cleared locks drop out; the twin's stays.
    locks.clear(&account_model_key("cc-1", "claude-opus-5-5"));
    locks.clear(&account_model_key("cc-1", "claude-fable-5-1"));
    assert_eq!(listed(&h, "cc-1").await["model_locks"], json!([]));
    assert_eq!(
        listed(&h, "cc-1b").await["model_locks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

fn clear_model_lock(id: &str, body: Value) -> axum::http::Request<axum::body::Body> {
    json_req(
        "POST",
        &format!("/api/accounts/{id}/model-locks/clear"),
        body,
        &[],
    )
}

fn locked_models(account: &Value) -> Vec<String> {
    account["model_locks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["model"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn clearing_a_model_lock_lifts_only_that_pair_and_logs_once() {
    use chrono::Duration;
    use pill_router_core::events::{ActivityEventKind, ActivityQuery};
    use pill_router_core::routing::{
        HARNESS_MODEL_EXCLUDED, LockKind, account_key, account_model_key,
    };
    let h = harness().await;
    add_account(&h, "cc-1b", "claude_code", "Prefix twin");
    let locks = h.services.pool.locks();
    let now = h.services.pool.now();
    let plan = "plan does not include this model (model_not_supported)";
    let hard = |key: &str, reason: &str| {
        locks.observe_rejection(key, LockKind::Hard, now, now + Duration::hours(24), reason);
    };
    hard(
        &account_model_key("cc-1", "model-x"),
        HARNESS_MODEL_EXCLUDED,
    );
    hard(&account_model_key("cc-1", "model-y"), plan);
    hard(
        &account_model_key("cc-1b", "model-x"),
        HARNESS_MODEL_EXCLUDED,
    );
    hard(&account_key("cc-1"), "EXHAUSTED:seven_day");
    locks.observe_rejection(
        &account_model_key("cc-1", "model-t"),
        LockKind::Transient,
        now,
        now + Duration::minutes(5),
        "529",
    );
    let catalog = h.services.pool.catalog();
    catalog.record_negative("model-x", now, 300);
    let control_events = || {
        h.services
            .db
            .query_activity_events(&ActivityQuery {
                kind: Some(ActivityEventKind::AccountControl),
                ..Default::default()
            })
            .unwrap()
            .events
    };

    // The learned exclusion on (cc-1, model-x) goes; nothing else does.
    let r = send(
        &h.app,
        clear_model_lock("cc-1", json!({"model": " model-x "})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["cleared"], true);
    assert_eq!(r.body["model"], "model-x");
    assert_eq!(locked_models(&r.body["account"]), ["model-t", "model-y"]);
    assert_eq!(r.body["account"]["lock"]["reason"], "EXHAUSTED:seven_day");
    assert_eq!(locked_models(&listed(&h, "cc-1b").await), ["model-x"]);
    assert!(!catalog.is_negative("model-x", now));
    let ev = control_events();
    assert_eq!(ev.len(), 1);
    assert_eq!(
        ev[0].summary,
        format!("{} can try model-x again", label_of(&h, "cc-1"))
    );
    assert_eq!(ev[0].account_id.as_deref(), Some("cc-1"));
    let detail = ev[0].detail.as_ref().unwrap();
    assert_eq!(detail["change"], "model_lock_cleared");
    assert_eq!(detail["model"], "model-x");
    assert_eq!(detail["reason"], HARNESS_MODEL_EXCLUDED);

    // Nothing left on the pair: a no-op, no event. A transient lock is
    // never cleared by hand.
    for model in ["model-x", "model-t", "never-locked"] {
        let r = send(&h.app, clear_model_lock("cc-1", json!({"model": model}))).await;
        assert_eq!(r.status, 200, "{model}: {}", r.text);
        assert_eq!(r.body["cleared"], false, "{model}");
    }
    assert_eq!(control_events().len(), 1);
    assert_eq!(
        locked_models(&listed(&h, "cc-1").await),
        ["model-t", "model-y"]
    );

    // Refusals change nothing.
    let r = send(
        &h.app,
        clear_model_lock("nope", json!({"model": "model-y"})),
    )
    .await;
    assert_eq!(r.status, 404, "{}", r.text);
    for body in [
        json!({}),
        json!({"model": "  "}),
        json!({"model": "a\u{7}b"}),
    ] {
        let r = send(&h.app, clear_model_lock("cc-1", body.clone())).await;
        assert_eq!(r.status, 400, "{body}: {}", r.text);
    }
    let long = "m".repeat(257);
    let r = send(&h.app, clear_model_lock("cc-1", json!({"model": long}))).await;
    assert_eq!(r.status, 400, "{}", r.text);
    assert_eq!(
        locked_models(&listed(&h, "cc-1").await),
        ["model-t", "model-y"]
    );

    // MCP `account_model_lock_clear` does the same.
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "account_model_lock_clear",
               "arguments": {"account_id": "cc-1", "model": "model-y"}}),
        None,
    )
    .await;
    assert_eq!(r.body["result"]["isError"], false, "{}", r.text);
    let out = &r.body["result"]["structuredContent"];
    assert_eq!(out["cleared"], true);
    assert_eq!(locked_models(&out["account"]), ["model-t"]);
    assert_eq!(control_events().len(), 2);
    assert!(
        h.services
            .pool
            .locks()
            .get(&account_key("cc-1"), now)
            .is_some()
    );
}

#[tokio::test]
async fn clearing_an_ended_model_lock_clears_nothing() {
    use chrono::Duration;
    use pill_router_core::events::{ActivityEventKind, ActivityQuery};
    use pill_router_core::routing::{HARNESS_MODEL_EXCLUDED, LockKind, account_model_key};
    let h = harness().await;
    let locks = h.services.pool.locks();
    let now = h.services.pool.now();
    // A hard lock whose `until` has passed: nothing sweeps it, so it is
    // still in the table, but it no longer refuses the pair.
    let key = account_model_key("cc-1", "model-x");
    locks.observe_rejection(
        &key,
        LockKind::Hard,
        now - Duration::hours(25),
        now - Duration::hours(1),
        HARNESS_MODEL_EXCLUDED,
    );
    assert!(locks.get(&key, now).is_none());
    let catalog = h.services.pool.catalog();
    catalog.record_negative("model-x", now, 300);

    let r = send(
        &h.app,
        clear_model_lock("cc-1", json!({"model": "model-x"})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["cleared"], false);
    assert_eq!(locked_models(&r.body["account"]), Vec::<String>::new());
    // No false event, and the cached miss stays.
    let events = h
        .services
        .db
        .query_activity_events(&ActivityQuery {
            kind: Some(ActivityEventKind::AccountControl),
            ..Default::default()
        })
        .unwrap()
        .events;
    assert_eq!(events.len(), 0);
    assert!(catalog.is_negative("model-x", now));
}

#[tokio::test]
async fn listed_accounts_show_email_and_pending_plan_but_the_data_plane_never_does() {
    use pill_router_acp::account_identity::{
        META_EMAIL, META_WORKSPACE_DOMAIN, mark_workspace_tier_pending,
    };
    let h = harness().await;
    let db = &h.services.db;
    db.set_account_meta("ag-1", META_EMAIL, "person@workspace.example.invalid")
        .unwrap();
    db.set_account_meta("ag-1", META_WORKSPACE_DOMAIN, "workspace.example.invalid")
        .unwrap();
    mark_workspace_tier_pending(db, "ag-1", chrono::Utc::now()).unwrap();

    let ag = listed(&h, "ag-1").await;
    assert_eq!(ag["email"], "person@workspace.example.invalid");
    assert_eq!(ag["plan_tier_pending"], true);
    assert!(ag.get("workspace_domain").is_none(), "{ag}");
    let cc = listed(&h, "cc-1").await;
    assert_eq!(cc["email"], Value::Null);
    assert_eq!(cc["plan_tier_pending"], false);

    // A paid plan ends the pending read, whatever the mark says.
    h.services
        .config
        .update(|c| {
            c.accounts
                .iter_mut()
                .find(|a| a.id == "ag-1")
                .unwrap()
                .plan_tier = "ws-gemini-teams-premium-tier".into();
            Ok(())
        })
        .unwrap();
    assert_eq!(listed(&h, "ag-1").await["plan_tier_pending"], false);

    // Never on the data plane.
    for path in ["/v1/models", "/v1/capabilities"] {
        let r = send(&h.app, get(path, &[])).await;
        assert!(!r.text.contains("example.invalid"), "{path}: {}", r.text);
        for (k, v) in &r.headers {
            let v = v.to_str().unwrap_or("");
            assert!(!v.contains("example.invalid"), "{path}: {k}: {v}");
        }
    }
}

#[tokio::test]
async fn listed_antigravity_accounts_show_stored_plan_details() {
    use pill_router_acp::pollers::META_PLAN_DETAILS;
    let h = harness().await;
    let db = &h.services.db;
    assert_eq!(listed(&h, "ag-1").await["plan_details"], Value::Null);
    db.set_account_meta(
        "ag-1",
        META_PLAN_DETAILS,
        &json!({
            "workspace_user": true,
            "quota_override": {"label": "Managed by your admin", "description": "Your admin sets Gemini usage."},
            "credits": [{"credit_type": "GOOGLE_ONE_AI", "amount": 300.0}]
        })
        .to_string(),
    )
    .unwrap();
    let ag = listed(&h, "ag-1").await;
    assert_eq!(
        ag["plan_details"]["quota_override"]["label"],
        "Managed by your admin"
    );
    assert_eq!(ag["plan_details"]["credits"][0]["amount"], 300.0);
    // Empty or unreadable details read as none; other providers never carry them.
    db.set_account_meta("ag-1", META_PLAN_DETAILS, "{}")
        .unwrap();
    assert_eq!(listed(&h, "ag-1").await["plan_details"], Value::Null);
    db.set_account_meta("ag-1", META_PLAN_DETAILS, "not json")
        .unwrap();
    assert_eq!(listed(&h, "ag-1").await["plan_details"], Value::Null);
    db.set_account_meta("cc-1", META_PLAN_DETAILS, r#"{"workspace_user":true}"#)
        .unwrap();
    assert_eq!(listed(&h, "cc-1").await["plan_details"], Value::Null);
}
