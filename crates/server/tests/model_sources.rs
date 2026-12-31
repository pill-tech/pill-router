//! Adding and removing models one at a time (`/api/model-sources/*`), the
//! models.dev lookup (`/api/model-directory`), removed names on every
//! surface, a route's name and context window, and the discovery switch,
//! end to end through the real server.

mod common;

use axum::http::{HeaderMap, StatusCode};
use common::*;
use parking_lot::Mutex;
use pill_router_core::Destination;
use pill_router_core::catalog::{DiscoveredEntry, DiscoveredSourceKind};
use serde_json::{Value, json};
use std::sync::Arc;

/// A provider's `/v1/models`: the status and list it answers now.
type Listing = Arc<Mutex<(StatusCode, Value)>>;

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// The harness with an API `or` listing `org/a` (with efforts),
/// `org/paint-image` and `gpt-shared`. Its chat answers with the model id it
/// was asked for.
async fn with_api() -> (Harness, Listing) {
    let listing: Listing = Arc::new(Mutex::new((
        StatusCode::OK,
        json!({"data": [
            {"id": "org/a", "name": "Org A", "efforts": ["high", "low"], "default_effort": "low"},
            {"id": "org/paint-image"},
            {"id": "gpt-shared"}
        ]}),
    )));
    let l = listing.clone();
    let list = move |hm: HeaderMap| {
        let l = l.clone();
        async move {
            assert_eq!(
                hm["authorization"],
                format!("Bearer {PROVIDER_SECRET}").as_str()
            );
            let (status, body) = l.lock().clone();
            (status, axum::Json(body))
        }
    };
    let chat = |axum::Json(body): axum::Json<Value>| async move {
        let message = json!({"role": "assistant", "content": body["model"]});
        axum::Json(json!({
            "id": "c-1", "object": "chat.completion", "model": body["model"],
            "choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        }))
    };
    let base = serve(
        axum::Router::new()
            .route("/v1/models", axum::routing::get(list))
            .route("/v1/chat/completions", axum::routing::post(chat)),
    )
    .await;
    let h = harness().await;
    let r = post(
        &h,
        "/api/providers",
        json!({"id": "or", "dialect": "openai_chat", "base_url": format!("{base}/v1"),
               "api_keys": [PROVIDER_SECRET]}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    (h, listing)
}

async fn post(h: &Harness, uri: &str, body: Value) -> Resp {
    send(&h.app, json_req("POST", uri, body, &[])).await
}

async fn act(h: &Harness, source: &str, verb: &str, body: Value) -> Resp {
    let r = post(h, &format!("/api/model-sources/{source}/{verb}"), body).await;
    assert_no_secrets(&r.text);
    r
}

/// The source's list, and each model as `(id, state)`.
async fn list(h: &Harness, source: &str) -> (Value, Vec<(String, String)>) {
    let r = send(
        &h.app,
        get(&format!("/api/model-sources/{source}/models"), &[]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.headers["cache-control"], "no-store");
    assert_no_secrets(&r.text);
    let s = |v: &Value| v.as_str().unwrap().to_string();
    let models = r.body["models"].as_array().unwrap();
    let states = models.iter().map(|m| (s(&m["id"]), s(&m["state"])));
    let states = states.collect();
    (r.body, states)
}

fn entry(body: &Value, id: &str) -> Value {
    let models = body["models"].as_array().unwrap();
    let m = models.iter().find(|m| m["id"] == id || m["model"] == id);
    m.cloned().unwrap_or(Value::Null)
}

fn discover(h: &Harness, kind: DiscoveredSourceKind, source: &str, ids: &[&str]) {
    let entries = ids.iter().map(|id| DiscoveredEntry::new(*id)).collect();
    let now = h.services.pool.now();
    h.services
        .pool
        .catalog()
        .replace_discovery(&h.services.db, kind, source, entries, now)
        .unwrap();
}

fn removed(h: &Harness) -> Vec<String> {
    let cfg = h.services.config.current();
    cfg.catalog.removed_models.iter().cloned().collect()
}

async fn chat(h: &Harness, model: &str) -> Resp {
    post(
        h,
        "/v1/chat/completions",
        json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await
}

/// The model id `or` was asked for when a client asked for `model`.
async fn asked_upstream(h: &Harness, model: &str) -> Value {
    let r = chat(h, model).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    r.body["choices"][0]["message"]["content"].clone()
}

/// Switch discovery of `or` on.
async fn discovery_on(h: &Harness) {
    let r = post(h, "/api/providers/or/discovery", json!({"enabled": true})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
}

/// Make `model`'s explicit route by hand.
async fn put_route(h: &Harness, model: &str, body: Value) {
    let r = json_req("PUT", &format!("/api/models/{model}"), body, &[]);
    let r = send(&h.app, r).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
}

/// Whether `model` shows on `/v1/models`, `/v1/capabilities`, `/api/models`.
async fn shown(h: &Harness, model: &str) -> [bool; 3] {
    let v1 = send(&h.app, get("/v1/models", &[])).await.body;
    let v1 = v1["data"].as_array().unwrap().clone();
    let caps = send(&h.app, get("/v1/capabilities", &[])).await.body;
    let api = send(&h.app, get("/api/models", &[])).await.body;
    [
        v1.iter().any(|m| m["id"] == model),
        !entry(&caps, model).is_null(),
        !entry(&api, model).is_null(),
    ]
}

const SUB: DiscoveredSourceKind = DiscoveredSourceKind::Subscription;
const API: DiscoveredSourceKind = DiscoveredSourceKind::ApiProvider;

#[tokio::test]
async fn a_removed_model_is_gone_everywhere_until_it_is_routed_again() {
    let h = harness().await;
    discover(&h, SUB, "cc-1", &["claude-new-9"]);
    assert_eq!(shown(&h, "claude-new-9").await, [true; 3]);
    let r = act(
        &h,
        "subscription/claude_code",
        "remove",
        json!({"model": "claude-new-9"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["model"]["state"], "available");
    assert_eq!(r.body["model"]["listed"], true);
    assert!(r.body.get("details").is_none(), "{}", r.text);
    assert_eq!(removed(&h), ["claude-new-9"]);

    // Neither discovery nor the built-in `claude-*` rule serves it.
    assert_eq!(shown(&h, "claude-new-9").await, [false; 3]);
    let r = chat(&h, "claude-new-9").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
    let r = send(&h.app, get("/api/models/claude-new-9", &[])).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
    // It lasts past a restart of the config.
    h.services.config.reload().unwrap();
    assert_eq!(removed(&h), ["claude-new-9"]);

    // The source still shows it, to add again.
    let (_, states) = list(&h, "subscription/claude_code").await;
    assert_eq!(
        states,
        [("claude-new-9".to_string(), "available".to_string())]
    );
    let r = act(
        &h,
        "subscription/claude_code",
        "add",
        json!({"model": "claude-new-9"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["model"]["state"], "added");
    assert_eq!(r.body["model"]["route"], "claude-new-9");
    assert!(removed(&h).is_empty());
    assert_eq!(shown(&h, "claude-new-9").await, [true; 3]);
    let cfg = h.services.config.current();
    assert!(cfg.models.iter().all(|m| m.model != "claude-new-9"));

    // Removed once more, a route made by hand clears it, over MCP as well.
    for by_mcp in [false, true] {
        let r = act(
            &h,
            "subscription/claude_code",
            "remove",
            json!({"model": "claude-new-9"}),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        let tiers = json!([{"target": {"kind": "subscription_pool", "provider": "claude_code"}}]);
        let r = if by_mcp {
            let args = json!({"model": "claude-new-9", "tiers": tiers});
            let call = json!({"name": "model_route_set", "arguments": args});
            mcp(&h.app, "tools/call", call, None).await
        } else {
            let body = json!({"tiers": tiers});
            send(
                &h.app,
                json_req("PUT", "/api/models/claude-new-9", body, &[]),
            )
            .await
        };
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert!(removed(&h).is_empty(), "mcp: {by_mcp}");
        let r = json_req("DELETE", "/api/models/claude-new-9", json!({}), &[]);
        assert_eq!(send(&h.app, r).await.status, StatusCode::OK);
        assert_eq!(shown(&h, "claude-new-9").await, [true; 3]);
    }
}

#[tokio::test]
async fn an_api_model_round_trips_with_its_details() {
    let (h, _) = with_api().await;
    let (body, states) = list(&h, "api_provider/or").await;
    assert_eq!(body["list"], json!({"status": "ok"}));
    assert_eq!(
        (&body["truncated"], &body["total"]),
        (&json!(false), &json!(3))
    );
    assert!(body["fetched_at"].is_string());
    assert!(states.iter().all(|(_, s)| s == "available"), "{states:?}");
    assert_eq!(
        entry(&body, "org/a"),
        json!({"id": "org/a", "display_name": "Org A", "image_generation": false,
               "efforts": ["low", "high"], "default_effort": "low",
               "listed": true, "state": "available"})
    );

    // With no details: what the provider's list says, as the portal's batch does.
    let r = act(&h, "api_provider/or", "add", json!({"model": "org/a"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["model"]["state"], "added");
    let route = h.services.config.current().route("org/a").unwrap().clone();
    assert_eq!(
        serde_json::to_value(&route).unwrap(),
        json!({"model": "org/a", "aliases": [], "image_generation": false,
               "efforts": ["low", "high"], "default_effort": "low",
               "tiers": [{"name": null, "strategy": "strict_priority",
                          "target": {"kind": "api_provider_pool", "providers": ["or"]}}]})
    );
    assert_eq!(
        h.services.db.list_model_routes().unwrap().last(),
        Some(&route)
    );
    let r = act(
        &h,
        "api_provider/or",
        "add",
        json!({"model": "org/paint-image"}),
    )
    .await;
    assert_eq!(r.body["model"]["image_generation"], true, "{}", r.text);

    // A model the list does not have, with everything said about it.
    let details = json!({"display_name": "My Model", "context_window": 200000,
        "input_modalities": ["text", "image"], "efforts": ["low", "max"],
        "default_effort": "max", "image_generation": false});
    let add = json!({"model": "org/custom", "details": details});
    let r = act(&h, "api_provider/or", "add", add.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let shown_as = json!({"id": "org/custom", "display_name": "My Model",
        "context_window": 200000, "input_modalities": ["text", "image"],
        "efforts": ["low", "max"], "default_effort": "max", "image_generation": false,
        "listed": false, "state": "added", "route": "org/custom"});
    assert_eq!(r.body["model"], shown_as);
    let (body, _) = list(&h, "api_provider/or").await;
    assert_eq!(entry(&body, "org/custom"), shown_as);
    let caps = send(&h.app, get("/v1/capabilities", &[])).await.body;
    let m = entry(&caps, "org/custom");
    assert_eq!(
        (&m["display_name"], &m["context_window"]),
        (&json!("My Model"), &json!(200000))
    );
    let before = h.services.config.current().route("org/custom").cloned();

    // Removed, it is forgotten whole; its details come back in the answer.
    let r = act(
        &h,
        "api_provider/or",
        "remove",
        json!({"model": "org/custom"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["details"], details);
    assert_eq!(r.body["model"]["state"], "available");
    assert_eq!(removed(&h), ["org/custom"], "listed or not");
    assert_eq!(shown(&h, "org/custom").await, [false; 3]);
    let stored = h.services.db.list_model_routes().unwrap();
    assert!(stored.iter().all(|r| r.model != "org/custom"));
    let again = json!({"model": "org/custom", "details": r.body["details"]});
    let r = act(&h, "api_provider/or", "add", again).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        h.services.config.current().route("org/custom").cloned(),
        before
    );
    assert!(removed(&h).is_empty());

    // Bad details change nothing.
    for bad in [
        json!({"display_name": "  "}),
        json!({"display_name": "x".repeat(129)}),
        json!({"display_name": "a\nb"}),
        json!({"context_window": 0}),
        json!({"context_window": 100_000_001}),
        json!({"efforts": ["Not OK"]}),
        json!({"input_modalities": ["smell"]}),
        json!({"input_modalities": ["text", "pdf", "text"]}),
        json!({"tiers": []}),
        json!("x"),
    ] {
        let add = json!({"model": "org/bad", "details": bad});
        let r = act(&h, "api_provider/or", "add", add).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}: {}", r.text);
    }
    for bad in [
        json!(""),
        json!(" a"),
        json!("a\nb"),
        json!("a".repeat(257)),
        json!(3),
    ] {
        for verb in ["add", "remove"] {
            let r = act(&h, "api_provider/or", verb, json!({"model": bad})).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}: {}", r.text);
        }
    }
    assert!(h.services.config.current().route("org/bad").is_none());
}

#[tokio::test]
async fn removing_a_paid_route_never_hands_the_name_to_a_subscription() {
    let (h, _) = with_api().await;
    discover(&h, SUB, "cc-1", &["gpt-shared"]);
    let (_, states) = list(&h, "api_provider/or").await;
    assert!(states.contains(&("gpt-shared".into(), "elsewhere".into())));
    let r = act(&h, "api_provider/or", "add", json!({"model": "gpt-shared"})).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);

    // Taken off the subscription, then added from the API: its own route.
    let sub = "subscription/claude_code";
    let r = act(&h, sub, "remove", json!({"model": "gpt-shared"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = act(&h, "api_provider/or", "add", json!({"model": "gpt-shared"})).await;
    assert_eq!(r.body["model"]["state"], "added", "{}", r.text);
    assert!(removed(&h).is_empty());
    assert!(h.services.config.current().route("gpt-shared").is_some());
    let (_, states) = list(&h, sub).await;
    assert_eq!(
        states,
        [("gpt-shared".to_string(), "elsewhere".to_string())]
    );

    // Removed again: the subscription still lists it, and does not get it.
    let r = act(
        &h,
        "api_provider/or",
        "remove",
        json!({"model": "gpt-shared"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["model"]["state"], "available");
    assert_eq!(removed(&h), ["gpt-shared"]);
    assert_eq!(shown(&h, "gpt-shared").await, [false; 3]);

    // The same for a route made by hand, its tier named.
    let tiers = json!([{"name": "first-pick",
        "target": {"kind": "api_provider_pool", "providers": ["or"]}}]);
    put_route(&h, "gpt-shared", json!({"tiers": tiers})).await;
    assert_eq!(asked_upstream(&h, "gpt-shared").await, "gpt-shared");
    let r = act(&h, sub, "remove", json!({"model": "gpt-shared"})).await;
    assert_eq!(r.body["error"]["state"], "elsewhere", "{}", r.text);
    let body = json!({"model": "gpt-shared"});
    let r = act(&h, "api_provider/or", "remove", body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(removed(&h), ["gpt-shared"]);
    assert_eq!(shown(&h, "gpt-shared").await, [false; 3]);
    let r = chat(&h, "gpt-shared").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
    let (_, states) = list(&h, sub).await;
    assert_eq!(
        states,
        [("gpt-shared".to_string(), "available".to_string())]
    );
}

#[tokio::test]
async fn an_api_route_with_a_named_tier_is_removed_and_added_again() {
    let (h, _) = with_api().await;
    // A wildcard would take the name.
    h.services
        .config
        .update(|c| {
            let tiers = json!([{"target": {"kind": "api_provider_pool", "providers": ["mock"]}}]);
            c.catalog.wildcards = vec![pill_router_core::config::WildcardRoute {
                pattern: "house-*".into(),
                image_generation: false,
                tiers: serde_json::from_value(tiers).unwrap(),
            }];
            Ok(())
        })
        .unwrap();
    let tiers = json!([{"name": "first-pick",
        "target": {"kind": "api_provider_pool", "providers": ["or"]}}]);
    put_route(
        &h,
        "house-1",
        json!({"tiers": tiers, "context_window": 9000}),
    )
    .await;
    assert_eq!(asked_upstream(&h, "house-1").await, "house-1");
    let (body, _) = list(&h, "api_provider/or").await;
    let m = entry(&body, "house-1");
    assert_eq!(
        (&m["state"], &m["listed"]),
        (&json!("added"), &json!(false))
    );
    let resolved = || {
        let cfg = h.services.config.current();
        h.services.pool.resolve_route(&cfg, "house-1")
    };
    let mut before = resolved().unwrap();
    let body = json!({"model": "house-1"});
    let r = act(&h, "api_provider/mock", "remove", body.clone()).await;
    assert_eq!(r.body["error"]["state"], "elsewhere", "{}", r.text);

    let r = act(&h, "api_provider/or", "remove", body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["model"]["state"], "available");
    assert_eq!(removed(&h), ["house-1"]);
    assert_eq!(shown(&h, "house-1").await, [false; 3]);
    assert!(resolved().is_none());
    let r2 = chat(&h, "house-1").await;
    assert_eq!(r2.status, StatusCode::NOT_FOUND, "{}", r2.text);

    let again = json!({"model": "house-1", "details": r.body["details"]});
    let r = act(&h, "api_provider/or", "add", again).await;
    assert_eq!(r.body["model"]["state"], "added", "{}", r.text);
    assert!(removed(&h).is_empty());
    assert_eq!(shown(&h, "house-1").await, [true; 3]);
    assert_eq!(asked_upstream(&h, "house-1").await, "house-1");
    // Nothing but the tier's name is lost; the default order is written out.
    let after = resolved().unwrap();
    let tier = &mut before.route.tiers[0];
    assert_eq!(tier.name.take().as_deref(), Some("first-pick"));
    tier.strategy = tier.strategy.resolve(None);
    assert_eq!(after, before);
}

#[tokio::test]
async fn a_subscription_route_that_repeats_discovery_is_removed_and_added_again() {
    let h = harness().await;
    h.services
        .config
        .update(|c| {
            let mock = pill_router_core::config::HarnessBinary {
                path: mock_bin(),
                args: vec![],
            };
            let claude = pill_router_core::SubscriptionProvider::ClaudeCode;
            c.harness.binaries.insert(claude, mock);
            Ok(())
        })
        .unwrap();
    const MODEL: &str = "claude-new-9";
    let sub = "subscription/claude_code";
    let body = json!({"model": MODEL});
    // A client's request gets an answer under the model's name. The mock
    // names the model its session was opened with, so this says nothing of
    // the one selected after that: the routes compared below do.
    let served = async || {
        let ask = json!({"model": MODEL,
            "messages": [{"role": "user", "content": "__echo_model__"}]});
        let r = post(&h, "/v1/chat/completions", ask).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        let said = &r.body["choices"][0]["message"]["content"];
        assert!(said.as_str().unwrap().contains(MODEL), "{}", r.text);
    };
    let resolved = || {
        let cfg = h.services.config.current();
        h.services.pool.resolve_route(&cfg, MODEL)
    };
    let tiers = json!([{"name": "first-pick", "target": {
        "kind": "subscription_pool", "provider": "claude_code", "harness_model": MODEL}}]);
    put_route(&h, MODEL, json!({"tiers": tiers})).await;
    // Nothing lists it yet, so an add could not bring it back.
    let r = act(&h, sub, "remove", body.clone()).await;
    assert_eq!(r.body["error"]["state"], "elsewhere", "{}", r.text);
    discover(&h, SUB, "cc-1", &[MODEL]);
    let (_, states) = list(&h, sub).await;
    assert_eq!(states, [(MODEL.to_string(), "added".to_string())]);
    served().await;
    let mut before = resolved().unwrap();
    for other in ["api_provider/mock", "subscription/antigravity"] {
        let r = act(&h, other, "remove", body.clone()).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
        assert_eq!(r.body["error"]["state"], "elsewhere", "{other}");
    }

    let r = act(&h, sub, "remove", body.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["model"]["state"], "available");
    assert!(r.body.get("details").is_none(), "{}", r.text);
    assert_eq!(removed(&h), [MODEL]);
    assert_eq!(shown(&h, MODEL).await, [false; 3]);
    let stored = h.services.db.list_model_routes().unwrap();
    assert!(stored.iter().all(|r| r.model != MODEL));
    // The built-in `claude-*` rule does not take it either.
    assert!(resolved().is_none());
    let r = chat(&h, MODEL).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);

    let r = act(&h, sub, "add", body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["model"]["state"], "added");
    assert!(removed(&h).is_empty());
    assert_eq!(shown(&h, MODEL).await, [true; 3]);
    let after = resolved().unwrap();
    assert_eq!(after.source.label(), "discovered");
    let name = before.route.tiers[0].name.take();
    assert_eq!(name.as_deref(), Some("first-pick"));
    assert_eq!(after.route, before.route);
    served().await;
}

/// `source` may not remove `model`: a 409 that says where it is, and changes
/// neither the config nor the stored routes.
async fn refuses_to_remove(h: &Harness, source: &str, model: &str) {
    let stored = || {
        let routes = h.services.db.list_model_routes().unwrap();
        routes.into_iter().map(|r| r.model).collect::<Vec<_>>()
    };
    let before = (h.services.config.current(), stored());
    let r = act(h, source, "remove", json!({"model": model})).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{source}: {}", r.text);
    assert_eq!(r.body["error"]["state"], "elsewhere", "{source}");
    assert_eq!(r.body["error"]["route"], model, "{source}");
    assert_eq!((h.services.config.current(), stored()), before, "{source}");
}

#[tokio::test]
async fn a_subscription_removes_only_a_route_its_enabled_accounts_can_bring_back() {
    const MODEL: &str = "claude-new-9";
    let claude = "subscription/claude_code";
    let route = |h: &Harness| {
        let cfg = h.services.config.current();
        h.services.pool.resolve_route(&cfg, MODEL).unwrap().route
    };

    // The account that lists it is off; another of the provider is on, so
    // discovery would still route it.
    let h = harness().await;
    discover(&h, SUB, "cc-1", &[MODEL]);
    let discovered = route(&h);
    let edit = |cc_1_on: bool| {
        let (h, discovered) = (&h, discovered.clone());
        let edit = move |c: &mut pill_router_core::RouterConfig| {
            c.accounts[0].enabled = cc_1_on;
            if c.account("cc-2").is_none() {
                let mut other = c.accounts[0].clone();
                other.id = "cc-2".into();
                other.enabled = true;
                c.accounts.push(other);
                c.models.push(discovered);
            }
            Ok(())
        };
        h.services.config.update(edit).unwrap();
    };
    edit(true);
    let (_, states) = list(&h, claude).await;
    assert_eq!(states, [(MODEL.to_string(), "added".to_string())]);
    edit(false);
    assert!(list(&h, claude).await.1.is_empty());
    refuses_to_remove(&h, claude, MODEL).await;

    // Claude Code owns the name by its built-in pattern alone; Antigravity
    // lists it.
    let h = harness().await;
    let antigravity = "subscription/antigravity";
    discover(&h, SUB, "ag-1", &[MODEL]);
    let both = route(&h);
    assert_eq!(both.tiers.len(), 2);
    h.services
        .config
        .update(|c| {
            c.models.push(both.clone());
            Ok(())
        })
        .unwrap();
    refuses_to_remove(&h, claude, MODEL).await;
    // The one that lists it takes it off and brings it back.
    let (_, states) = list(&h, antigravity).await;
    assert_eq!(states, [(MODEL.to_string(), "added".to_string())]);
    for verb in ["remove", "add"] {
        let r = act(&h, antigravity, verb, json!({"model": MODEL})).await;
        assert_eq!(r.status, StatusCode::OK, "{verb}: {}", r.text);
    }
    assert!(h.services.config.current().route(MODEL).is_none());
    assert_eq!(route(&h), both);
}

#[tokio::test]
async fn an_api_route_another_route_has_as_an_alias_is_not_removed() {
    let (h, _) = with_api().await;
    let tier = json!({"target": {"kind": "api_provider_pool", "providers": ["or"]}});
    let mut named = tier.clone();
    named["name"] = json!("first-pick");
    for tier in [&tier, &named] {
        put_route(&h, "house-1", json!({"tiers": [tier]})).await;
        put_route(&h, "other", json!({"tiers": [tier]})).await;
        let (body, _) = list(&h, "api_provider/or").await;
        assert_eq!(entry(&body, "house-1")["state"], "added", "{tier}");
        // `other` would serve the name once its own route was gone.
        let aliased = json!({"tiers": [tier], "aliases": ["house-1"]});
        put_route(&h, "other", aliased).await;
        refuses_to_remove(&h, "api_provider/or", "house-1").await;
        assert_eq!(asked_upstream(&h, "house-1").await, "house-1", "{tier}");
    }
}

#[tokio::test]
async fn an_api_route_another_route_is_mapped_to_is_not_removed() {
    let (h, _) = with_api().await;
    let or = "api_provider/or";
    let tier = json!({"target": {"kind": "api_provider_pool", "providers": ["or"]}});
    let mut named = tier.clone();
    named["name"] = json!("first-pick");
    for tier in [&tier, &named] {
        let plain = json!({"tiers": [tier], "display_name": "House"});
        put_route(&h, "house-1", plain).await;
        let mapped = json!({"tiers": [tier], "provider_upstream_models": {"or": "house-1"}});
        put_route(&h, "other", mapped).await;
        // An add would be refused after it: `other` has the id here.
        refuses_to_remove(&h, or, "house-1").await;
        // Without `other`, its mapping left behind blocks neither.
        let r = json_req("DELETE", "/api/models/other", json!({}), &[]);
        assert_eq!(send(&h.app, r).await.status, StatusCode::OK);
        let r = act(&h, or, "remove", json!({"model": "house-1"})).await;
        assert_eq!(r.status, StatusCode::OK, "{tier}: {}", r.text);
        let back = json!({"model": "house-1", "details": r.body["details"]});
        let r = act(&h, or, "add", back).await;
        assert_eq!(r.status, StatusCode::OK, "{tier}: {}", r.text);
        let cfg = h.services.config.current();
        let name = cfg.route("house-1").unwrap().display_name.as_deref();
        assert_eq!(name, Some("House"), "{tier}");
    }
}

#[tokio::test]
async fn an_api_with_discovery_on_needs_no_route_of_its_own() {
    let (h, _) = with_api().await;
    discovery_on(&h).await;
    discover(&h, API, "or", &["org/a"]);
    let body = json!({"model": "org/a"});
    let r = act(&h, "api_provider/or", "remove", body.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.body.get("details").is_none());
    assert_eq!(removed(&h), ["org/a"]);
    let r = act(&h, "api_provider/or", "add", body.clone()).await;
    assert_eq!(r.body["model"]["state"], "added", "{}", r.text);
    assert!(removed(&h).is_empty());
    assert!(h.services.config.current().route("org/a").is_none());

    // With something to say about it, it does.
    act(&h, "api_provider/or", "remove", body.clone()).await;
    let add = json!({"model": "org/a", "details": {"context_window": 9}});
    let r = act(&h, "api_provider/or", "add", add).await;
    assert_eq!(r.body["model"]["context_window"], 9, "{}", r.text);
    let r = act(&h, "api_provider/or", "remove", body).await;
    assert_eq!(
        r.body["details"],
        json!({"context_window": 9, "image_generation": false})
    );
    assert_eq!(removed(&h), ["org/a"], "discovery would list it again");
}

#[tokio::test]
async fn a_removed_model_stays_gone_when_a_later_pass_lists_it() {
    let (h, _) = with_api().await;
    discovery_on(&h).await;
    // No pass has run: the model gets a route of its own.
    let body = json!({"model": "org/a"});
    let r = act(&h, "api_provider/or", "add", body.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(h.services.config.current().route("org/a").is_some());
    let r = act(&h, "api_provider/or", "remove", body.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(removed(&h), ["org/a"]);

    let pass = json!({"source_kind": "api_provider", "source_id": "or"});
    let r = post(&h, "/api/models/refresh", pass).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(shown(&h, "org/paint-image").await, [true; 3], "it did list");
    assert_eq!(shown(&h, "org/a").await, [false; 3]);
    let r = chat(&h, "org/a").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);

    // Added again, discovery routes it.
    let r = act(&h, "api_provider/or", "add", body).await;
    assert_eq!(r.body["model"]["state"], "added", "{}", r.text);
    assert!(removed(&h).is_empty());
    assert_eq!(shown(&h, "org/a").await, [true; 3]);
    assert_eq!(asked_upstream(&h, "org/a").await, "org/a");
    assert!(h.services.config.current().route("org/a").is_none());
}

#[tokio::test]
async fn a_wildcard_never_takes_over_a_removed_api_model() {
    let (h, _) = with_api().await;
    h.services
        .config
        .update(|c| {
            let mut codex = c.accounts[0].clone();
            codex.id = "cx-1".into();
            codex.provider = pill_router_core::SubscriptionProvider::Codex;
            c.accounts.push(codex);
            Ok(())
        })
        .unwrap();
    let resolves = |model: &str| {
        let cfg = h.services.config.current();
        h.services.pool.resolve_route(&cfg, model).is_some()
    };
    let body = json!({"model": "gpt-house-1"});
    assert!(resolves("gpt-house-1"), "by `gpt-*`");
    for _ in 0..2 {
        let r = act(&h, "api_provider/or", "add", body.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert!(removed(&h).is_empty());
        assert_eq!(asked_upstream(&h, "gpt-house-1").await, "gpt-house-1");
        let r = act(&h, "api_provider/or", "remove", body.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(removed(&h), ["gpt-house-1"]);
        assert!(!resolves("gpt-house-1") && resolves("gpt-house-2"));
        let r = chat(&h, "gpt-house-1").await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
    }
}

#[tokio::test]
async fn a_full_list_of_removed_models_refuses_one_more() {
    use pill_router_core::config::MAX_REMOVED_MODELS;
    let (h, _) = with_api().await;
    let body = json!({"model": "org/a"});
    act(&h, "api_provider/or", "add", body.clone()).await;
    h.services
        .config
        .update(|c| {
            c.catalog.removed_models = (0..MAX_REMOVED_MODELS).map(|i| format!("m-{i}")).collect();
            Ok(())
        })
        .unwrap();
    let r = act(&h, "api_provider/or", "remove", body).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    assert!(h.services.config.current().route("org/a").is_some());
    assert_eq!(removed(&h).len(), MAX_REMOVED_MODELS);
}

#[tokio::test]
async fn a_mapping_on_a_discovered_route_is_kept_until_the_model_is_added() {
    let (h, _) = with_api().await;
    discovery_on(&h).await;
    discover(&h, API, "or", &["org/a"]);
    let edit = |f: fn(&mut pill_router_core::RouterConfig)| {
        let f = move |c: &mut pill_router_core::RouterConfig| {
            f(c);
            Ok(())
        };
        h.services.config.update(f).unwrap();
    };
    edit(|c| {
        let p = c.api_providers.iter_mut().find(|p| p.id == "or").unwrap();
        p.model_aliases.insert("org/a".into(), "org/b".into());
    });
    assert_eq!(asked_upstream(&h, "org/a").await, "org/b");
    // Edited by hand, as an explicit route with a mapping is.
    let (body, _) = list(&h, "api_provider/or").await;
    let m = entry(&body, "org/a");
    assert_eq!(
        (&m["state"], &m["route"]),
        (&json!("elsewhere"), &json!("org/a"))
    );
    let body = json!({"model": "org/a"});
    let before = h.services.config.current();
    for verb in ["add", "remove"] {
        let r = act(&h, "api_provider/or", verb, body.clone()).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
        assert_eq!(r.body["error"]["state"], "elsewhere");
        assert_eq!(r.body["error"]["route"], "org/a");
    }
    assert_eq!(*h.services.config.current(), *before);

    // Removed with the mapping left behind, then added: its own name again,
    // still with no route of its own.
    edit(|c| {
        c.catalog.removed_models.insert("org/a".into());
    });
    let r = act(&h, "api_provider/or", "add", body).await;
    assert_eq!(r.body["model"]["state"], "added", "{}", r.text);
    let cfg = h.services.config.current();
    assert!(cfg.api_provider("or").unwrap().model_aliases.is_empty());
    assert!(cfg.route("org/a").is_none());
    assert_eq!(asked_upstream(&h, "org/a").await, "org/a");
}

#[tokio::test]
async fn the_stored_copy_of_a_route_follows_the_config() {
    let (h, _) = with_api().await;
    let control = &h.services.control;
    let stored = || {
        let all = h.services.db.list_model_routes().unwrap();
        all.into_iter().find(|r| r.model == "org/a")
    };
    let body = json!({"model": "org/a"});
    act(&h, "api_provider/or", "add", body.clone()).await;
    let route = h.services.config.current().route("org/a").cloned();
    assert!(route.is_some());
    assert_eq!(stored(), route);

    // An add's copy that comes after a remove was made, and the reverse.
    let set = |r: Option<pill_router_core::routing::ModelRoute>| {
        let edit = |c: &mut pill_router_core::RouterConfig| {
            c.models.retain(|m| m.model != "org/a");
            c.models.extend(r);
            Ok(())
        };
        h.services.config.update(edit).unwrap();
    };
    set(None);
    control.sync_stored_route("org/a");
    assert_eq!(stored(), None);
    set(route.clone());
    control.sync_stored_route("org/a");
    assert_eq!(stored(), route);
    control.sync_stored_route("org/a");
    assert_eq!(stored(), route);
}

#[tokio::test]
async fn a_change_that_is_live_succeeds_when_its_stored_copy_fails() {
    let (h, _) = with_api().await;
    h.services
        .db
        .with(|c| c.execute_batch("DROP TABLE model_routes"))
        .unwrap();
    let has = |model: &str| h.services.config.current().route(model).is_some();
    let details = json!({"context_window": 7, "image_generation": false});
    let add = json!({"model": "org/z", "details": details});
    let r = act(&h, "api_provider/or", "add", add).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["model"]["state"], "added");
    assert!(has("org/z"));
    let r = act(&h, "api_provider/or", "remove", json!({"model": "org/z"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["details"], details);
    assert!(!has("org/z"));

    let tiers = json!([{"target": {"kind": "api_provider_pool", "providers": ["or"]}}]);
    let r = json_req("PUT", "/api/models/by-hand", json!({"tiers": tiers}), &[]);
    let r = send(&h.app, r).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(has("by-hand"));
    let r = json_req("DELETE", "/api/models/by-hand", json!({}), &[]);
    let r = send(&h.app, r).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(!has("by-hand"));
}

#[tokio::test]
async fn listed_says_the_same_after_a_write_as_on_the_list() {
    let (h, listing) = with_api().await;
    discovery_on(&h).await;
    discover(&h, API, "or", &["org/a"]);
    let good = listing.lock().clone();
    let body = json!({"model": "org/a"});
    for (answer, listed) in [
        (good.clone(), true),
        ((StatusCode::INTERNAL_SERVER_ERROR, json!({})), false),
        ((StatusCode::NOT_FOUND, json!({})), false),
        (good, true),
    ] {
        let status = answer.0;
        *listing.lock() = answer;
        let uri = "/api/model-sources/api_provider/or/models?refresh=1";
        let r = send(&h.app, get(uri, &[])).await;
        let m = entry(&r.body, "org/a");
        assert_eq!(
            (&m["state"], &m["listed"]),
            (&json!("added"), &json!(listed))
        );
        for verb in ["remove", "add"] {
            let r = act(&h, "api_provider/or", verb, body.clone()).await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.text);
            assert_eq!(r.body["model"]["listed"], listed, "{status} {verb}");
        }
    }
}

#[tokio::test]
async fn a_route_changed_since_the_page_loaded_is_left_alone() {
    let (h, _) = with_api().await;
    let body = json!({"model": "org/a"});
    let r = act(&h, "api_provider/or", "add", body.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let tier = |id: &str| json!({"target": {"kind": "api_provider_pool", "providers": [id]}});
    for edit in [
        json!({"tiers": [tier("or"), tier("mock")]}),
        json!({"tiers": [tier("or")], "aliases": ["nick"]}),
        json!({"tiers": [tier("or")], "speeds": ["standard"]}),
        json!({"tiers": [tier("or")], "speeds": null, "provider_upstream_models": {"or": "org/b"}}),
    ] {
        let r = json_req("PUT", "/api/models/org%2Fa", edit.clone(), &[]);
        assert_eq!(send(&h.app, r).await.status, StatusCode::OK, "{edit}");
        let before = h.services.config.current();
        for verb in ["remove", "add"] {
            let r = act(&h, "api_provider/or", verb, body.clone()).await;
            assert_eq!(r.status, StatusCode::CONFLICT, "{edit}: {}", r.text);
            let e = &r.body["error"];
            assert_eq!(e["type"], "conflict");
            assert_eq!(
                (&e["state"], &e["route"]),
                (&json!("elsewhere"), &json!("org/a"))
            );
        }
        assert_eq!(*h.services.config.current(), *before, "{edit}");
    }
    // The id the route sends upstream is taken by it as well.
    let r = act(&h, "api_provider/or", "add", json!({"model": "org/b"})).await;
    assert_eq!(r.body["error"]["route"], "org/a", "{}", r.text);
    // Its route gone, the mapping left behind blocks nothing, and a new
    // route of the name is asked for by that name.
    let r = json_req("DELETE", "/api/models/org%2Fa", json!({}), &[]);
    assert_eq!(send(&h.app, r).await.status, StatusCode::OK);
    let aliases = |h: &Harness| {
        let cfg = h.services.config.current();
        cfg.api_provider("or").unwrap().model_aliases.clone()
    };
    assert_eq!(aliases(&h).len(), 1);
    let (_, states) = list(&h, "api_provider/or").await;
    assert!(states.contains(&("org/a".into(), "available".into())));
    let r = act(&h, "api_provider/or", "remove", body.clone()).await;
    assert_eq!(r.body["error"]["state"], "available", "{}", r.text);
    assert!(r.body["error"].get("route").is_none());
    let r = act(&h, "api_provider/or", "add", body.clone()).await;
    assert_eq!(r.body["model"]["state"], "added", "{}", r.text);
    assert!(aliases(&h).is_empty());
    let r = act(&h, "api_provider/or", "add", body).await;
    assert_eq!(r.body["error"]["state"], "added", "{}", r.text);
}

#[tokio::test]
async fn a_list_that_cannot_be_read_still_shows_what_is_routed() {
    let (h, listing) = with_api().await;
    act(&h, "api_provider/or", "add", json!({"model": "org/a"})).await;
    let added = [("org/a".to_string(), "added".to_string())];
    for (status, want) in [
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"status": "failed", "message": "upstream returned HTTP 500"}),
        ),
        (
            StatusCode::UNAUTHORIZED,
            json!({"status": "failed", "message": "credential was rejected"}),
        ),
        (StatusCode::NOT_FOUND, json!({"status": "none"})),
        (StatusCode::METHOD_NOT_ALLOWED, json!({"status": "none"})),
    ] {
        *listing.lock() = (status, json!({"error": PROVIDER_SECRET}));
        let uri = "/api/model-sources/api_provider/or/models?refresh=1";
        let r = send(&h.app, get(uri, &[])).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_no_secrets(&r.text);
        assert_eq!(r.body["list"], want);
        let (body, states) = list(&h, "api_provider/or").await;
        assert_eq!(states, added, "{status}");
        assert_eq!(body["models"][0]["listed"], false);
        // Adding by hand still works.
        let r = act(&h, "api_provider/or", "add", json!({"model": "org/z"})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        let r = act(&h, "api_provider/or", "remove", json!({"model": "org/z"})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        // The model picker says what it always said.
        let r = send(&h.app, get("/api/providers/or/models", &[])).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.text);
    }
}

#[tokio::test]
async fn unknown_sources_and_what_a_subscription_refuses() {
    let h = harness().await;
    discover(&h, SUB, "cc-1", &["claude-new-9"]);
    for source in [
        "api_provider/ghost",
        "subscription/ghost",
        "subscription/claude",
        // Known, with no account.
        "subscription/codex",
        "other/mock",
    ] {
        let uri = format!("/api/model-sources/{source}/models");
        let r = send(&h.app, get(&uri, &[])).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{source}: {}", r.text);
        for verb in ["add", "remove"] {
            let r = act(&h, source, verb, json!({"model": "m"})).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "{source}: {}", r.text);
        }
    }
    let sub = "subscription/claude_code";
    let uri = format!("/api/model-sources/{sub}/models?refresh=1");
    let r = send(&h.app, get(&uri, &[])).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    for body in [
        json!({"model": "claude-unlisted"}),
        json!({"model": "claude-new-9", "details": {"context_window": 1}}),
        json!({"model": "claude-new-9", "details": {"display_name": null}}),
        json!({"model": "claude-new-9", "details": {}}),
        json!({"model": "claude-new-9", "details": "x"}),
    ] {
        let r = act(&h, sub, "add", body.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}: {}", r.text);
    }
    // `null` is none at all.
    let r = act(&h, sub, "remove", json!({"model": "claude-new-9"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let add = json!({"model": "claude-new-9", "details": null});
    let r = act(&h, sub, "add", add).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    // An explicit route discovery would not give is edited, not removed.
    let r = act(&h, sub, "remove", json!({"model": "claude-opus-5-5"})).await;
    assert_eq!(r.body["error"]["state"], "elsewhere", "{}", r.text);
    // A disabled account's list no longer counts.
    let off = json_req(
        "PATCH",
        "/api/accounts/cc-1",
        json!({"enabled": false}),
        &[],
    );
    assert_eq!(send(&h.app, off).await.status, StatusCode::OK);
    let r = send(
        &h.app,
        get(&format!("/api/model-sources/{sub}/models"), &[]),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
}

#[tokio::test]
async fn a_routes_name_context_and_inputs_keep_clear_and_are_checked() {
    let h = harness().await;
    let caps = send(&h.app, get("/v1/capabilities", &[])).await;
    for key in ["display_name", "context_window"] {
        assert!(!caps.text.contains(key), "unset: {}", caps.text);
    }
    let tiers = json!([{"target": {"kind": "api_provider_pool", "providers": ["mock"]}}]);
    let put = async |mut body: Value| {
        body["tiers"] = tiers.clone();
        send(&h.app, json_req("PUT", "/api/models/gpt-test", body, &[])).await
    };
    let set =
        json!({"display_name": " Test ", "context_window": 1000, "input_modalities": ["pdf"]});
    let r = put(set).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    for body in [json!({}), json!({"image_generation": false})] {
        let r = put(body).await;
        assert_eq!(r.body["display_name"], "Test", "{}", r.text);
        assert_eq!(r.body["context_window"], 1000);
        assert_eq!(r.body["input_modalities"], json!(["pdf"]));
    }
    for bad in [
        json!({"display_name": ""}),
        json!({"display_name": "é".repeat(129)}),
        json!({"context_window": 0}),
        json!({"context_window": -1}),
        json!({"input_modalities": ["smell"]}),
        json!({"input_modalities": ["pdf", "pdf"]}),
    ] {
        let r = put(bad.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}: {}", r.text);
    }
    let caps = send(&h.app, get("/v1/capabilities", &[])).await.body;
    let m = entry(&caps, "gpt-test");
    assert_eq!(m["display_name"], "Test");
    assert_eq!(m["context_window"], 1000);
    let clear = json!({"display_name": null, "context_window": null, "input_modalities": null});
    let r = put(clear).await;
    for key in ["display_name", "context_window", "input_modalities"] {
        assert!(r.body.get(key).is_none(), "{key}: {}", r.text);
    }

    // Where each route draws from, for the portal's filter.
    let models = send(&h.app, get("/api/models", &[])).await.body;
    let m = entry(&models, "claude-opus-5-5");
    assert_eq!(m["api_providers"], json!(["mock"]));
    assert_eq!(m["subscriptions"], json!(["claude_code"]));
}

#[tokio::test]
async fn the_discovery_switch_changes_nothing_else() {
    let h = harness().await;
    let discovery = json!({"enabled": false, "include": ["org/*"], "exclude": ["*-old"],
                           "models_path": "/list"});
    let cfg = h.services.config.current();
    let base = cfg.api_provider("mock").unwrap().base_url.clone();
    let body = json!({"dialect": "openai_chat", "base_url": base, "discovery": discovery});
    let r = json_req("PUT", "/api/providers/mock", body, &[]);
    assert_eq!(send(&h.app, r).await.status, StatusCode::OK);
    let mut want = h
        .services
        .config
        .current()
        .api_provider("mock")
        .unwrap()
        .clone();
    for on in [true, false] {
        let r = post(&h, "/api/providers/mock/discovery", json!({"enabled": on})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_no_secrets(&r.text);
        assert_eq!(r.body["discovery"]["enabled"], on);
        want.discovery.enabled = on;
        assert_eq!(
            h.services.config.current().api_provider("mock"),
            Some(&want)
        );
    }
    for (id, body, status) in [
        ("ghost", json!({"enabled": true}), StatusCode::NOT_FOUND),
        ("mock", json!({}), StatusCode::BAD_REQUEST),
        ("mock", json!({"enabled": "yes"}), StatusCode::BAD_REQUEST),
    ] {
        let r = post(&h, &format!("/api/providers/{id}/discovery"), body).await;
        assert_eq!(r.status, status, "{}", r.text);
    }
}

#[tokio::test]
async fn the_directory_finds_models_and_says_what_each_api_may_do() {
    let (h, _) = with_api().await;
    let cfg = h.services.config.current();
    let base = cfg.api_provider("or").unwrap().base_url.clone();
    let hits = Arc::new(Mutex::new(0));
    let n = hits.clone();
    let file = json!({
        "router": {"api": base.to_uppercase().replace("HTTP://", "https://") + "/", "models": {
            "org/a": {"name": "Org A", "canonical_model_id": "org/a"},
            "org/new": {"name": "Org New", "canonical_model_id": "org/new",
                        "limit": {"context": 5000}, "modalities": {"input": ["text", "pdf"]},
                        "reasoning_options": [{"type": "effort", "values": ["high", "low"]}]}
        }}
    });
    let site = serve(axum::Router::new().route(
        "/api.json",
        axum::routing::get(move || {
            *n.lock() += 1;
            std::future::ready(axum::Json(file.clone()))
        }),
    ))
    .await;
    h.services
        .control
        .model_directory
        .set_source(&format!("{site}/api.json"), Destination::Any);
    act(&h, "api_provider/or", "add", json!({"model": "org/a"})).await;
    assert_eq!(*hits.lock(), 0, "only a lookup asks");

    let find = async |query: &str| {
        let r = send(&h.app, get(&format!("/api/model-directory?{query}"), &[])).await;
        assert_eq!(r.headers["cache-control"], "no-store");
        assert_no_secrets(&r.text);
        r
    };
    let r = find("provider=or&q=org").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        (&r.body["status"], &r.body["exact"]),
        (&json!("ok"), &json!(true))
    );
    assert!(r.body["fetched_at"].is_string());
    assert_eq!(
        r.body["models"],
        json!([
            {"id": "org/a", "display_name": "Org A", "image_generation": false,
             "state": "added", "route": "org/a"},
            {"id": "org/new", "display_name": "Org New", "image_generation": false,
             "context_window": 5000, "input_modalities": ["text", "pdf"],
             "efforts": ["low", "high"], "state": "available"}
        ])
    );
    // Another API: canonical ids, not known to be its own.
    let r = find("provider=mock&id=org/new").await;
    assert_eq!(r.body["exact"], false, "{}", r.text);
    assert_eq!(r.body["models"][0]["id"], "org/new");
    assert_eq!(*hits.lock(), 1);

    for bad in [
        "provider=or",
        "provider=or&q=o",
        "provider=or&q=org&id=org/a",
        "provider=or&id=",
        "q=org",
    ] {
        assert_eq!(find(bad).await.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let r = find("provider=ghost&q=org").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);

    // Switched off, nothing is asked and nothing is found.
    let switch = |on: bool| {
        let off = move |c: &mut pill_router_core::RouterConfig| {
            c.catalog.models_dev = on;
            Ok(())
        };
        h.services.config.update(off).unwrap();
    };
    switch(false);
    let nothing = |status: &str| json!({"status": status, "exact": false, "models": []});
    assert_eq!(find("provider=or&q=org").await.body, nothing("off"));
    assert_eq!(*hits.lock(), 1);

    let h = harness().await;
    h.services
        .control
        .model_directory
        .set_source("http://127.0.0.1:9/api.json", Destination::Any);
    let r = send(&h.app, get("/api/model-directory?provider=mock&q=org", &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body, nothing("unreachable"));
}

#[tokio::test]
async fn every_new_endpoint_needs_the_admin_sign_in_and_the_csrf_check() {
    let h = harness().await;
    let posts = [
        "/api/model-sources/api_provider/mock/add",
        "/api/model-sources/api_provider/mock/remove",
        "/api/providers/mock/discovery",
    ];
    let gets = [
        "/api/model-sources/api_provider/mock/models",
        "/api/model-directory?provider=mock&q=org",
    ];
    // A page of another site, whatever it sends.
    let evil = [("origin", "https://evil.example")];
    let body = json!({"model": "m", "enabled": true});
    let foreign = posts
        .map(|uri| json_req("POST", uri, body.clone(), &evil))
        .into_iter()
        .chain(gets.map(|uri| get(uri, &evil)));
    for req in foreign {
        let uri = req.uri().clone();
        let r = send(&h.app, req).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{uri}: {}", r.text);
        assert_eq!(r.body["error"]["type"], "cross_origin_forbidden", "{uri}");
    }
    // A form post from another page.
    for uri in posts {
        let req = axum::http::Request::post(uri)
            .header("content-type", "text/plain")
            .body(axum::body::Body::from(r#"{"model":"m","enabled":true}"#))
            .unwrap();
        let r = send(&h.app, req).await;
        assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{uri}");
        // The guard's own words: a handler's refusal has no such error.
        assert_eq!(r.body["error"]["type"], "unsupported_media_type", "{uri}");
    }
    assert!(h.services.config.current().route("m").is_none());

    let hash = pill_router::auth::hash_password("correct horse battery").unwrap();
    h.services.db.set_portal_password_hash(Some(&hash)).unwrap();
    h.services
        .config
        .update(|c| {
            c.auth.portal = pill_router_core::config::PortalAuthMode::Password;
            Ok(())
        })
        .unwrap();
    for uri in posts {
        let r = post(&h, uri, json!({"model": "m", "enabled": true})).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{uri}: {}", r.text);
    }
    for uri in gets {
        let r = send(&h.app, get(uri, &[])).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{uri}: {}", r.text);
    }
}
