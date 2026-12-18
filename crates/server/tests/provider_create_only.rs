//! `POST /api/providers` adds only: a saved ID is a 409 `conflict` and nothing
//! changes (config, keys, credit state). `PUT /api/providers/{id}` and the MCP
//! tool `api_provider_upsert` still add or update.

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};

const OTHER_KEY: &str = "sk-other-provider-key-abcdef987654";
const OTHER_URL: &str = "https://elsewhere.invalid/v9";

fn config_text(h: &Harness) -> String {
    std::fs::read_to_string(h._dir.path().join("pill-router.toml")).unwrap()
}

async fn providers(h: &Harness) -> Vec<Value> {
    let r = send(&h.app, get("/api/providers", &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    r.body["providers"].as_array().unwrap().clone()
}

async fn provider(h: &Harness, id: &str) -> Value {
    providers(h)
        .await
        .into_iter()
        .find(|p| p["id"] == id)
        .unwrap_or_else(|| panic!("{id} missing"))
}

/// The fields a POST would have changed, plus the saved keys.
fn saved_shape(p: &Value) -> Value {
    json!({
        "name": p["name"],
        "dialect": p["dialect"],
        "base_url": p["base_url"],
        "model_aliases": p["model_aliases"],
        "discovery": p["discovery"],
        "monthly_cap_usd": p["monthly_cap_usd"],
        "keys": p["keys"],
    })
}

fn fresh_body(id: &str) -> Value {
    json!({"id": id, "name": "Fresh", "dialect": "openai_chat",
           "base_url": "https://fresh.invalid/v1", "api_keys": [PROVIDER_SECRET],
           "model_aliases": {"small": "fresh-small"}})
}

fn takeover_body(id: &str) -> Value {
    json!({"id": id, "name": "Takeover", "dialect": "anthropic_messages",
           "base_url": OTHER_URL, "api_keys": [OTHER_KEY],
           "model_aliases": {"big": "other-big"},
           "discovery": {"enabled": true},
           "monthly_cap_usd": 99.0})
}

#[tokio::test]
async fn post_adds_only_and_a_saved_id_is_a_409_that_changes_nothing() {
    let h = harness().await;

    // A fresh ID adds.
    let r = send(
        &h.app,
        json_req("POST", "/api/providers", fresh_body("fresh"), &[]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["keys"].as_array().unwrap().len(), 1);

    for id in ["fresh", "mock"] {
        let before = saved_shape(&provider(&h, id).await);
        let cfg_before = config_text(&h);
        let live_before = h.services.config.current();
        let live_before = live_before.api_provider(id).unwrap().clone();

        let r = send(
            &h.app,
            json_req("POST", "/api/providers", takeover_body(id), &[]),
        )
        .await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{id}: {}", r.text);
        assert_eq!(r.body["error"]["type"], "conflict", "{}", r.text);
        assert_eq!(
            r.body["error"]["message"],
            format!("api provider `{id}` already exists; change it with PUT /api/providers/{id}")
        );
        assert!(!r.text.contains(OTHER_KEY), "{}", r.text);
        assert!(!r.text.contains(OTHER_URL), "{}", r.text);
        assert!(!r.text.contains("elsewhere"), "{}", r.text);
        assert_no_secrets(&r.text);

        // Unchanged: the view (fields and key hints), the live config and
        // the file on disk.
        assert_eq!(saved_shape(&provider(&h, id).await), before, "{id}");
        assert_eq!(before["keys"].as_array().unwrap().len(), 1, "{id}");
        assert_eq!(config_text(&h), cfg_before, "{id}: config file changed");
        let live_after = h.services.config.current();
        let live_after = live_after.api_provider(id).unwrap();
        assert_eq!(live_after.base_url, live_before.base_url);
        assert_eq!(live_after.name, live_before.name);
        assert_eq!(live_after.dialect, live_before.dialect);
        assert_eq!(live_after.model_aliases, live_before.model_aliases);
        assert_eq!(live_after.monthly_cap_usd, live_before.monthly_cap_usd);
        assert_eq!(live_after.discovery.enabled, live_before.discovery.enabled);
        // The new key never reached the vault.
        let secrets = h
            .services
            .db
            .api_provider_key_secrets(&h.services.vault, id)
            .unwrap();
        assert!(
            secrets.iter().all(|(_, s)| s.expose() != OTHER_KEY),
            "{id}: conflicting key was stored"
        );
    }
    assert_eq!(providers(&h).await.len(), 2);
}

#[tokio::test]
async fn put_and_mcp_upsert_still_update_a_saved_id() {
    let h = harness().await;
    let r = send(
        &h.app,
        json_req("POST", "/api/providers", fresh_body("fresh"), &[]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);

    // PUT updates (and adds the key).
    let r = send(
        &h.app,
        json_req(
            "PUT",
            "/api/providers/fresh",
            json!({"name": "Renamed", "dialect": "openai_chat",
                   "base_url": "https://put.invalid/v1", "api_keys": [OTHER_KEY]}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let p = provider(&h, "fresh").await;
    assert_eq!(p["name"], "Renamed");
    assert_eq!(p["base_url"], "https://put.invalid/v1");
    assert_eq!(p["keys"].as_array().unwrap().len(), 2);

    // The MCP tool still upserts a saved ID.
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "api_provider_upsert", "arguments": {
            "id": "fresh", "name": "Via tool", "dialect": "openai_chat",
            "base_url": "https://tool.invalid/v1"}}),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.body.get("error").is_none(), "{}", r.text);
    assert_ne!(r.body["result"]["isError"], json!(true), "{}", r.text);
    let p = provider(&h, "fresh").await;
    assert_eq!(p["name"], "Via tool");
    assert_eq!(p["base_url"], "https://tool.invalid/v1");
    assert_no_secrets(&r.text);
}

#[tokio::test]
async fn two_posts_of_one_new_id_at_once_add_it_once() {
    let h = harness().await;
    let (a, b) = tokio::join!(
        send(
            &h.app,
            json_req("POST", "/api/providers", fresh_body("racy"), &[])
        ),
        send(
            &h.app,
            json_req(
                "POST",
                "/api/providers",
                json!({"id": "racy", "name": "Second", "dialect": "openai_chat",
                       "base_url": "https://second.invalid/v1", "api_keys": [OTHER_KEY]}),
                &[]
            )
        ),
    );
    let mut statuses = [a.status, b.status];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::OK, StatusCode::CONFLICT],
        "{} / {}",
        a.text,
        b.text
    );
    let winner = if a.status == StatusCode::OK { &a } else { &b };
    let p = provider(&h, "racy").await;
    assert_eq!(p["base_url"], winner.body["base_url"]);
    assert_eq!(p["keys"].as_array().unwrap().len(), 1);
    assert_eq!(
        providers(&h)
            .await
            .iter()
            .filter(|p| p["id"] == "racy")
            .count(),
        1
    );
}

#[tokio::test]
async fn an_empty_key_is_refused_before_anything_is_saved_so_a_retry_adds() {
    let h = harness().await;
    let cfg_before = config_text(&h);
    let mut body = fresh_body("retry");
    body["api_keys"] = json!([""]);

    let r = send(&h.app, json_req("POST", "/api/providers", body, &[])).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "invalid_request", "{}", r.text);
    assert_eq!(
        r.body["error"]["message"], "api key must not be empty",
        "{}",
        r.text
    );
    assert!(
        providers(&h).await.iter().all(|p| p["id"] != "retry"),
        "the refused API was listed"
    );
    assert_eq!(config_text(&h), cfg_before, "config file changed");
    assert!(h.services.config.current().api_provider("retry").is_none());

    // The same ID with a real key now adds (no 409).
    let r = send(
        &h.app,
        json_req("POST", "/api/providers", fresh_body("retry"), &[]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        provider(&h, "retry").await["keys"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
