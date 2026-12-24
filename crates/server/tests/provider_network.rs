//! The `network` mark of an API provider, end to end: set by every save from
//! the provider's current addresses, and held to on completions and model
//! lists alike.

mod common;

use axum::http::{HeaderMap, StatusCode};
use common::*;
use pill_router_core::ConfigStore;
use pill_router_core::config::ProviderNetwork;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const OWN_NETWORK: &str = "points to your own network. Save the provider again to allow it.";

/// A provider on this machine that answers completions and lists one model;
/// counts every request. Returns its port.
async fn provider(hits: Arc<AtomicUsize>) -> u16 {
    use axum::routing::{get, post};
    let hit = move |reply: Value| {
        let hits = hits.clone();
        move |h: HeaderMap| async move {
            assert!(h.contains_key("authorization"));
            hits.fetch_add(1, Ordering::SeqCst);
            axum::Json(reply)
        }
    };
    let chat = json!({"id": "c", "object": "chat.completion", "model": "m",
        "choices": [{"index": 0, "finish_reason": "stop",
                     "message": {"role": "assistant", "content": "pong"}}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}});
    let app = axum::Router::new()
        .route("/v1/chat/completions", post(hit(chat)))
        .route("/v1/models", get(hit(json!({"data": [{"id": "m"}]}))));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    port
}

async fn save(h: &Harness, id: &str, base_url: &str) -> Resp {
    let body = json!({"dialect": "openai_chat", "base_url": base_url});
    let uri = format!("/api/providers/{id}");
    send(&h.app, json_req("PUT", &uri, body, &[])).await
}

fn mark(h: &Harness, id: &str) -> Option<ProviderNetwork> {
    let cfg = h.services.config.current();
    cfg.api_provider(id).unwrap().network
}

async fn chat(h: &Harness, model: &str) -> Resp {
    let body = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
    send(&h.app, json_req("POST", "/v1/chat/completions", body, &[])).await
}

#[tokio::test]
async fn every_save_marks_the_provider_by_its_current_addresses() {
    let names = Arc::new(Names::default());
    let h = harness_with(names.clone()).await;
    for (url, ips, want) in [
        ("http://localhost:11434/v1", &[][..], "local"),
        ("http://127.0.0.1:11434/v1", &[], "local"),
        ("http://192.168.1.10/v1", &[], "local"),
        ("http://100.64.0.1/v1", &[], "local"),
        ("https://8.8.8.8/v1", &[], "public"),
        ("https://api.example.test/v1", &["8.8.8.8"], "public"),
        (
            "https://api.example.test/v1",
            &["8.8.8.8", "10.0.0.5"],
            "local",
        ),
        // The lookup fails.
        ("https://api.example.test/v1", &[], "public"),
    ] {
        names.set(ips);
        let r = save(&h, "p", url).await;
        assert_eq!(r.status, StatusCode::OK, "{url}: {}", r.text);
        assert_eq!(r.body["network"], want, "{url} {ips:?}");
        let list = send(&h.app, get("/api/providers", &[])).await;
        let listed = list.body["providers"].as_array().unwrap();
        let p = listed.iter().find(|p| p["id"] == "p").unwrap();
        assert_eq!(p["network"], want, "{url} {ips:?}");
    }

    // The caller has no say in it, on either way in.
    let args = json!({"id": "p", "dialect": "openai_chat", "network": "local",
                      "base_url": "https://8.8.8.8/v1"});
    let r = send(
        &h.app,
        json_req("PUT", "/api/providers/p", args.clone(), &[]),
    )
    .await;
    assert_eq!(r.body["network"], "public", "{}", r.text);
    let call = json!({"name": "api_provider_upsert", "arguments": args});
    let r = mcp(&h.app, "tools/call", call, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(mark(&h, "p"), Some(ProviderNetwork::Public));
}

#[tokio::test]
async fn an_address_no_request_may_go_to_is_not_saved() {
    let h = harness().await;
    for (url, why) in [
        ("https://", "not a valid http(s) URL"),
        (
            "https://user:hunter2@api.example.test/v1",
            "user name or password",
        ),
        ("http://169.254.169.254/latest", "never allowed"),
        ("http://2852039166/latest", "never allowed"),
        ("http://[::ffff:168.63.129.16]/v1", "never allowed"),
    ] {
        for id in ["fresh", "mock"] {
            let r = save(&h, id, url).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{url}: {}", r.text);
            assert!(
                r.text.contains("base_url") && r.text.contains(why),
                "{url}: {}",
                r.text
            );
            assert!(!r.text.contains("hunter2"), "{}", r.text);
        }
    }
    assert!(h.services.config.current().api_provider("fresh").is_none());
}

#[tokio::test]
async fn a_public_provider_that_turns_local_is_refused_until_saved_again() {
    let names = Arc::new(Names::default());
    let h = harness_with(names.clone()).await;
    let hits = Arc::new(AtomicUsize::new(0));
    let port = provider(hits.clone()).await;
    let url = format!("http://api.example.test:{port}/v1");
    names.set(&["8.8.8.8"]);
    let body = json!({"id": "moved", "dialect": "openai_chat", "base_url": url,
                      "api_keys": [PROVIDER_SECRET], "discovery": {"enabled": true}});
    let r = send(&h.app, json_req("POST", "/api/providers", body, &[])).await;
    assert_eq!(r.body["network"], "public", "{}", r.text);
    // `both` falls over to the harness's own `mock` provider.
    h.services
        .config
        .update(|c| {
            let route = |c: &mut pill_router_core::RouterConfig, providers: &[&str]| {
                let mut m = c.models[0].clone();
                m.model = if providers.len() == 1 {
                    "alone".into()
                } else {
                    "both".into()
                };
                let tier = m.tiers[0].clone();
                m.tiers = providers
                    .iter()
                    .map(|p| {
                        let mut t = tier.clone();
                        t.target = pill_router_core::routing::TierTarget::ApiProviderPool {
                            providers: vec![p.to_string()],
                        };
                        t
                    })
                    .collect();
                c.models.push(m);
            };
            route(c, &["moved"]);
            route(c, &["moved", "mock"]);
            Ok(())
        })
        .unwrap();

    names.set(&["127.0.0.1"]);
    // Completions: the next provider answers, and none is an error.
    let r = chat(&h, "both").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = chat(&h, "alone").await;
    assert_ne!(r.status, StatusCode::OK, "{}", r.text);
    // The model list, on demand and in a discovery pass.
    let r = send(&h.app, get("/api/providers/moved/models", &[])).await;
    assert!(r.text.contains(OWN_NETWORK), "{}", r.text);
    let call = json!({"name": "models_catalog_refresh", "arguments": {"source_id": "moved"}});
    let r = mcp(&h.app, "tools/call", call, None).await;
    assert!(r.text.contains(OWN_NETWORK), "{}", r.text);
    assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing was sent");

    // Saving it again is how it is allowed.
    let r = save(&h, "moved", &url).await;
    assert_eq!(r.body["network"], "local", "{}", r.text);
    let r = send(&h.app, get("/api/providers/moved/models", &[])).await;
    assert_eq!(r.body["models"][0]["id"], "m", "{}", r.text);
    // A failed connection may have locked its model for a moment.
    h.services.pool.locks().clear_prefix("api:moved");
    let r = chat(&h, "alone").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_unmarked_provider_is_served_and_stays_unmarked() {
    let h = harness().await;
    assert_eq!(mark(&h, "mock"), None);
    let r = chat(&h, "gpt-test").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    // An edit of something else, then the start of another router.
    h.services
        .config
        .update(|c| {
            c.pollers.interval_secs += 1;
            Ok(())
        })
        .unwrap();
    let again = ConfigStore::load(&h._dir.path().join("pill-router.toml")).unwrap();
    let cfg = again.current();
    assert_eq!(cfg.api_provider("mock").unwrap().network, None);
    let r = send(&h.app, get("/api/providers", &[])).await;
    assert!(r.body["providers"][0]["network"].is_null(), "{}", r.text);
}
