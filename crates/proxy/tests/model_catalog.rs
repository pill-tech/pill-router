//! The dynamic model catalog on the data plane: day-0 wildcard routes, the
//! negative cache, discovered routes, listings and restricted keys.

mod common;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use chrono::Utc;
use common::*;
use pill_router_core::catalog::{DiscoveredModel, DiscoveredSourceKind};
use pill_router_core::{CallerIdentity, OAuthCredential, SubscriptionProvider};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const ACCT: &str = "cx-a";
const TOKEN: &str = "at-catalog-test";

fn codex_text_sse(text: &str) -> String {
    format!(
        "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_codex\",\"status\":\"in_progress\",\"output\":[]}}}}\n\n\
event: response.output_item.added\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[]}}}}\n\n\
event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"{text}\"}}\n\n\
event: response.output_item.done\ndata: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text}\"}}]}}}}\n\n\
event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_codex\",\"status\":\"completed\",\"output\":[],\"usage\":{{\"input_tokens\":5,\"output_tokens\":2,\"total_tokens\":7}}}}}}\n\n"
    )
}

/// Mock Codex subscription backend: per-model canned failures, else success.
#[derive(Clone, Default)]
struct Codex {
    replies: Arc<Mutex<HashMap<String, (u16, Value)>>>,
    hits: Arc<Mutex<Vec<String>>>,
}

impl Codex {
    fn fail(&self, model: &str, status: u16, body: Value) {
        self.replies
            .lock()
            .unwrap()
            .insert(model.into(), (status, body));
    }

    fn hits_for(&self, model: &str) -> usize {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|m| *m == model)
            .count()
    }

    fn answer(&self, b: &Bytes) -> Response {
        let v: Value = serde_json::from_slice(b).unwrap();
        let model = v["model"].as_str().unwrap_or_default().to_string();
        self.hits.lock().unwrap().push(model.clone());
        if let Some((status, body)) = self.replies.lock().unwrap().get(&model) {
            return json_resp(*status, body.clone());
        }
        sse(codex_text_sse(&format!("served {model}")))
    }

    async fn spawn(&self) -> String {
        let up = self.clone();
        spawn(Router::new().route(
            "/backend-api/codex/responses",
            post(move |b: Bytes| {
                let up = up.clone();
                async move { up.answer(&b) }
            }),
        ))
        .await
    }
}

/// An OpenAI Responses API provider that records the models it is asked for.
async fn api_mock() -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/responses",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    json_resp(
                        200,
                        json!({
                            "id": "resp_api",
                            "object": "response",
                            "status": "completed",
                            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "via api"}]}],
                            "usage": {"input_tokens": 3, "output_tokens": 2}
                        }),
                    )
                }
            }
        }),
    );
    (spawn(app).await, rec)
}

/// One Codex HTTP OAuth account, an opt-in discovering API provider
/// `paid-sentinel`, a non-discovering `quiet-sentinel` and one explicit route.
fn harness(codex: &str, api: &str) -> Harness {
    let toml = format!(
        r#"
        [pollers]
        openai_base_url = "{codex}"

        [[accounts]]
        id = "{ACCT}"
        provider = "codex"
        http_oauth_enabled = true
        label = "label-sentinel@example.invalid"

        [[api_providers]]
        id = "paid-sentinel"
        dialect = "openai_responses"
        base_url = "{api}/v1"
        [api_providers.discovery]
        enabled = true
        exclude = ["*-preview"]

        [[api_providers]]
        id = "quiet-sentinel"
        dialect = "openai_responses"
        base_url = "{api}/v1"

        [[models]]
        model = "gpt-explicit"
        aliases = ["explicit-alias"]
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "codex" }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("paid-sentinel", "sk-sentinel-000000001");
    h.add_key("quiet-sentinel", "sk-sentinel-000000002");
    h.db.upsert_account(ACCT, SubscriptionProvider::Codex, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: TOKEN.into(),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, ACCT, &cred.to_secret(), None)
        .unwrap();
    h
}

fn discovered(kind: DiscoveredSourceKind, source: &str, model: &str) -> DiscoveredModel {
    DiscoveredModel {
        source_kind: kind,
        source_id: source.into(),
        origin: Default::default(),
        model_id: model.into(),
        display_name: None,
        image_generation: false,
        efforts: Vec::new(),
        default_effort: None,
        speeds: Vec::new(),
        default_speed: None,
        context_window: None,
        first_seen_at: Utc::now(),
        last_seen_at: Utc::now(),
    }
}

async fn ask(h: &Harness, model: &str) -> (u16, String) {
    let (st, _, body) = h
        .post(
            "/v1/responses",
            json!({
                "model": model,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "stream": false
            }),
        )
        .await;
    (st.as_u16(), String::from_utf8_lossy(&body).to_string())
}

async fn get_as(h: &Harness, path: &str, caller: Option<CallerIdentity>) -> (u16, Value, String) {
    let mut app = h.app.clone();
    if let Some(c) = caller {
        app = app.layer(axum::Extension(c));
    }
    let (st, _, body) = send(app, Request::get(path).body(Body::empty()).unwrap()).await;
    let text = String::from_utf8_lossy(&body).to_string();
    (
        st.as_u16(),
        serde_json::from_slice(&body).unwrap_or(Value::Null),
        text,
    )
}

fn restricted(models: &[&str]) -> CallerIdentity {
    CallerIdentity {
        api_key_id: Some("key-1".into()),
        allowed_models: models.iter().map(|m| m.to_string()).collect(),
        private: false,
    }
}

fn ids(v: &Value, field: &str) -> Vec<String> {
    v[field]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn unconfigured_codex_model_routes_day_zero_with_its_own_name() {
    let up = Codex::default();
    let (api, api_rec) = api_mock().await;
    let h = harness(&up.spawn().await, &api);
    let (st, body) = ask(&h, "gpt-7.1-codex").await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("served gpt-7.1-codex"), "{body}");
    assert_eq!(up.hits_for("gpt-7.1-codex"), 1);
    // A wildcard never spills to a paid API provider.
    assert_eq!(api_rec.count(), 0);
    let plan = h
        .router
        .plan_readonly(&h.state.config.current(), "gpt-7.1-codex", None)
        .unwrap();
    assert!(plan.source.is_wildcard());
    // Nothing the built-in rules do not cover.
    let (st, body) = ask(&h, "llama-unknown").await;
    assert_eq!(st, 404, "{body}");
}

#[tokio::test]
async fn definitive_model_not_found_is_cached_and_fails_fast() {
    let up = Codex::default();
    let (api, _) = api_mock().await;
    let h = harness(&up.spawn().await, &api);
    up.fail(
        "gpt-typo",
        404,
        json!({"error": {"code": "model_not_found", "message": "The model `gpt-typo` does not exist"}}),
    );
    let (st, body) = ask(&h, "gpt-typo").await;
    assert_eq!(st, 404, "{body}");
    assert_eq!(up.hits_for("gpt-typo"), 1);
    assert!(h.router.catalog().is_negative("gpt-typo", h.router.now()));

    // The repeat fails fast without reaching the upstream.
    let (st, body) = ask(&h, "gpt-typo").await;
    assert_eq!(st, 404, "{body}");
    assert!(body.contains("unknown model"), "{body}");
    assert_eq!(up.hits_for("gpt-typo"), 1);
    // The account is not locked: other models keep flowing.
    let (st, body) = ask(&h, "gpt-other").await;
    assert_eq!(st, 200, "{body}");

    // Discovery evicts the entry and the model routes again.
    h.router.catalog().upsert_models([discovered(
        DiscoveredSourceKind::Subscription,
        ACCT,
        "gpt-typo",
    )]);
    assert!(!h.router.catalog().is_negative("gpt-typo", h.router.now()));
    up.replies.lock().unwrap().clear();
    let (st, body) = ask(&h, "gpt-typo").await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(up.hits_for("gpt-typo"), 2);
}

#[tokio::test]
async fn refusals_and_other_failures_never_poison_the_negative_cache() {
    let cases: Vec<(&str, u16, Value)> = vec![
        // Plan refusal: the model exists, this plan may not use it.
        (
            "gpt-plan",
            400,
            json!({"detail": "The 'gpt-plan' model is not supported when using Codex with a ChatGPT account.",
                   "error": {"code": "model_not_found", "subreason": "model_not_in_accessible_catalog"}}),
        ),
        (
            "gpt-limited",
            429,
            json!({"error": {"code": "model_not_found"}}),
        ),
        (
            "gpt-broken",
            500,
            json!({"error": {"code": "model_not_found"}}),
        ),
        (
            "gpt-badgate",
            502,
            json!({"error": {"code": "model_not_found"}}),
        ),
        (
            "gpt-auth",
            401,
            json!({"error": {"code": "model_not_found"}}),
        ),
        (
            "gpt-denied",
            403,
            json!({"error": {"code": "model_not_found"}}),
        ),
        (
            "gpt-invalid",
            400,
            json!({"error": {"code": "context_length_exceeded"}}),
        ),
    ];
    for (model, status, body) in cases {
        let up = Codex::default();
        let (api, _) = api_mock().await;
        let h = harness(&up.spawn().await, &api);
        up.fail(model, status, body);
        let (st, text) = ask(&h, model).await;
        assert_ne!(st, 200, "{model}: {text}");
        assert_eq!(up.hits_for(model), 1, "{model}");
        assert!(
            !h.router.catalog().is_negative(model, h.router.now()),
            "{model} ({status}) poisoned the negative cache"
        );
        assert_eq!(h.router.catalog().negative_len(), 0, "{model}");
    }
}

#[tokio::test]
async fn model_not_found_about_another_model_never_poisons_the_cache() {
    for body in [
        // A tool's model, flagged by `param`.
        json!({"error": {"code": "model_not_found", "param": "tools[0].model",
                         "message": "The model `gpt-wild` does not exist"}}),
        // Another model, named in the message.
        json!({"error": {"code": "model_not_found", "message": "The model `gpt-fallback-x` does not exist"}}),
        json!({"error": {"type": "not_found_error", "message": "model: gpt-wild-mini"}}),
    ] {
        let up = Codex::default();
        let (api, _) = api_mock().await;
        let h = harness(&up.spawn().await, &api);
        up.fail("gpt-wild", 404, body.clone());
        let (st, text) = ask(&h, "gpt-wild").await;
        assert_ne!(st, 200, "{body}: {text}");
        assert!(
            !h.router.catalog().is_negative("gpt-wild", h.router.now()),
            "{body} poisoned the negative cache"
        );
        // The repeat still reaches the upstream.
        let _ = ask(&h, "gpt-wild").await;
        assert_eq!(up.hits_for("gpt-wild"), 2, "{body}");
    }
}

#[tokio::test]
async fn explicit_routes_never_touch_the_negative_cache() {
    let up = Codex::default();
    let (api, _) = api_mock().await;
    let h = harness(&up.spawn().await, &api);
    up.fail(
        "gpt-explicit",
        404,
        json!({"error": {"code": "model_not_found"}}),
    );
    let (st, _) = ask(&h, "gpt-explicit").await;
    assert_eq!(st, 404);
    assert_eq!(h.router.catalog().negative_len(), 0);
    let (_, _) = ask(&h, "gpt-explicit").await;
    assert_eq!(up.hits_for("gpt-explicit"), 2);
}

#[tokio::test]
async fn discovered_api_models_route_and_subscription_discovery_wins() {
    let up = Codex::default();
    let (api, api_rec) = api_mock().await;
    let h = harness(&up.spawn().await, &api);
    let cat = h.router.catalog();
    cat.upsert_models([
        discovered(
            DiscoveredSourceKind::ApiProvider,
            "paid-sentinel",
            "llama-9",
        ),
        discovered(
            DiscoveredSourceKind::ApiProvider,
            "quiet-sentinel",
            "mistral-x",
        ),
        discovered(
            DiscoveredSourceKind::ApiProvider,
            "paid-sentinel",
            "llama-9-preview",
        ),
    ]);
    let (st, body) = ask(&h, "llama-9").await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(api_rec.count(), 1);
    assert_eq!(api_rec.last_body()["model"], "llama-9");
    // Not opted in, or excluded: unknown.
    assert_eq!(ask(&h, "mistral-x").await.0, 404);
    assert_eq!(ask(&h, "llama-9-preview").await.0, 404);
    assert_eq!(api_rec.count(), 1);

    // A model the subscription account also lists goes to the account only.
    cat.upsert_models([
        discovered(
            DiscoveredSourceKind::ApiProvider,
            "paid-sentinel",
            "gpt-both",
        ),
        discovered(DiscoveredSourceKind::Subscription, ACCT, "gpt-both"),
    ]);
    up.fail("gpt-both", 503, json!({"error": {"message": "overloaded"}}));
    let (st, body) = ask(&h, "gpt-both").await;
    assert_ne!(st, 200, "{body}");
    assert_eq!(up.hits_for("gpt-both"), 1);
    assert_eq!(
        api_rec.count(),
        1,
        "paid API attached behind a subscription model"
    );
}

#[tokio::test]
async fn listings_show_explicit_and_discovered_never_wildcards_or_ids() {
    let up = Codex::default();
    let (api, _) = api_mock().await;
    let h = harness(&up.spawn().await, &api);
    h.router.catalog().upsert_models([
        discovered(
            DiscoveredSourceKind::ApiProvider,
            "paid-sentinel",
            "llama-9",
        ),
        discovered(DiscoveredSourceKind::Subscription, ACCT, "gpt-found"),
        // Shadowed by the explicit alias: never listed twice.
        discovered(
            DiscoveredSourceKind::ApiProvider,
            "paid-sentinel",
            "explicit-alias",
        ),
    ]);
    // A wildcard model that has served traffic is still not listed.
    assert_eq!(ask(&h, "gpt-wild").await.0, 200);

    let (st, models, text) = get_as(&h, "/v1/models", None).await;
    assert_eq!(st, 200, "{text}");
    assert_eq!(
        ids(&models, "data"),
        vec!["gpt-explicit", "gpt-found", "llama-9"]
    );
    let (st, caps, caps_text) = get_as(&h, "/v1/capabilities", None).await;
    assert_eq!(st, 200, "{caps_text}");
    assert_eq!(ids(&caps, "models"), ids(&models, "data"));
    // `input.tiers` names API tiers by wire (`api:openai_chat`), never by
    // provider id: only those fixed names may carry the prefix.
    let caps_scrubbed = [
        "\"api:anthropic\"",
        "\"api:openai_responses\"",
        "\"api:openai_chat\"",
        "\"api:gemini\"",
    ]
    .iter()
    .fold(caps_text.clone(), |t, w| t.replace(w, "\"\""));
    for body in [&text, &caps_scrubbed] {
        for s in [
            "gpt-wild",
            "gpt-*",
            "cx-a",
            "paid-sentinel",
            "quiet-sentinel",
            "label-sentinel",
            "sk-sentinel",
            "discovered",
            "wildcard",
            "acct:",
            "api:",
        ] {
            assert!(!body.contains(s), "`{s}` leaked: {body}");
        }
    }

    // A restricted key sees exactly what it may use.
    let caller = restricted(&["llama-9", "gpt-wild"]);
    let (_, models, _) = get_as(&h, "/v1/models", Some(caller.clone())).await;
    assert_eq!(ids(&models, "data"), vec!["llama-9"]);
    let (_, caps, _) = get_as(&h, "/v1/capabilities", Some(caller)).await;
    assert_eq!(ids(&caps, "models"), vec!["llama-9"]);
}

#[tokio::test]
async fn restricted_keys_cannot_reach_discovered_or_wildcard_models() {
    let up = Codex::default();
    let (api, api_rec) = api_mock().await;
    let h = harness(&up.spawn().await, &api);
    h.router.catalog().upsert_models([discovered(
        DiscoveredSourceKind::ApiProvider,
        "paid-sentinel",
        "llama-9",
    )]);
    let app = h
        .app
        .clone()
        .layer(axum::Extension(restricted(&["gpt-explicit"])));
    for (path, model) in [
        ("/v1/responses", "llama-9"),
        ("/v1/responses", "gpt-7-wild"),
        ("/v1/images/generations", "llama-9"),
        ("/v1/images/generations", "gpt-7-wild"),
    ] {
        let body = if path.contains("images") {
            json!({"model": model, "prompt": "a cat"})
        } else {
            json!({"model": model, "input": "hi", "stream": false})
        };
        let req = Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let (st, _, text) = send(app.clone(), req).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{path} {model}: {text:?}");
    }
    assert_eq!(api_rec.count(), 0);
    assert_eq!(up.hits_for("gpt-7-wild"), 0);
}

#[tokio::test]
async fn images_resolve_through_the_catalog() {
    let up = Codex::default();
    let (api, _) = api_mock().await;
    let h = harness(&up.spawn().await, &api);
    // A chat wildcard is not an image model.
    let (st, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": "gpt-7-wild", "prompt": "a cat"}),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body:?}");
    assert!(String::from_utf8_lossy(&body).contains("not an image generation model"));
    let (st, _, _) = h
        .post(
            "/v1/images/generations",
            json!({"model": "nothing-like-this", "prompt": "a cat"}),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn route_test_reports_the_route_source() {
    let up = Codex::default();
    let (api, _) = api_mock().await;
    let h = harness(&up.spawn().await, &api);
    let r = pill_router_proxy::route_test(&h.state, "gpt-7-wild", None).await;
    assert!(r.ok, "{r:?}");
    assert!(r.source.as_ref().is_some_and(|s| s.is_wildcard()));
    let r = pill_router_proxy::route_test(&h.state, "gpt-explicit", None).await;
    assert_eq!(serde_json::to_value(&r.source).unwrap()["kind"], "explicit");
    let r = pill_router_proxy::route_test(&h.state, "nope-model", None).await;
    assert!(!r.ok && r.source.is_none());
}

/// One API provider behind a custom `gpt-*` wildcard, answering every
/// request with `reply`.
async fn wildcard_api_harness(reply: fn() -> Response) -> (Harness, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/responses",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    reply()
                }
            }
        }),
    );
    let api = spawn(app).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "wild-api"
        dialect = "openai_responses"
        base_url = "{api}/v1"

        [catalog]
        [[catalog.wildcards]]
        pattern = "gpt-*"
        [[catalog.wildcards.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["wild-api"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("wild-api", "sk-sentinel-000000003");
    (h, rec)
}

fn assert_no_hard_lock(h: &Harness, what: &str) {
    let locks = h.router.locks().snapshot(Utc::now());
    for (key, lock) in &locks {
        assert!(
            !(key.starts_with("api:") || key.starts_with("acct:"))
                || lock.kind != pill_router_core::routing::LockKind::Hard,
            "{what}: hard lock on {key}: {lock:?}"
        );
    }
}

/// m-b: an API target reached through a `gpt-*` wildcard echoes the
/// client-chosen `gpt-quota` in an in-stream error and in a 429 body. Read
/// unmasked, both say "quota" and would hard-lock the provider for an hour;
/// masked, neither does.
#[tokio::test]
async fn echoed_wildcard_name_in_stream_errors_and_429s_never_hard_locks() {
    // In-stream error (HTTP 200, then an `error` event).
    let (h, rec) = wildcard_api_harness(|| {
        sse(
            "event: error\ndata: {\"type\":\"error\",\"code\":\"server_error\",\"message\":\"upstream could not serve gpt-quota\"}\n\n",
        )
    })
    .await;
    let (st, body) = ask(&h, "gpt-quota").await;
    assert_ne!(st, 200, "{body}");
    assert_eq!(rec.count(), 1, "the wildcard reached the API provider");
    assert_no_hard_lock(&h, "in-stream error");

    // 429 whose body echoes the name.
    let (h, rec) = wildcard_api_harness(|| {
        json_resp(
            429,
            json!({"error": {"message": "Too many requests for gpt-quota, slow down", "type": "requests"}}),
        )
    })
    .await;
    let (st, body) = ask(&h, "gpt-quota").await;
    assert_ne!(st, 200, "{body}");
    assert!(rec.count() >= 1);
    assert_no_hard_lock(&h, "429 body");

    // Control: a genuine quota error is still a hard lock.
    let (h, _) = wildcard_api_harness(|| {
        json_resp(
            429,
            json!({"error": {"message": "You exceeded your current quota", "type": "insufficient_quota", "code": "insufficient_quota"}}),
        )
    })
    .await;
    let _ = ask(&h, "gpt-quota").await;
    let locks = h.router.locks().snapshot(Utc::now());
    assert!(
        locks
            .iter()
            .any(|(k, l)| k.starts_with("api:")
                && l.kind == pill_router_core::routing::LockKind::Hard),
        "a real quota error still locks: {locks:?}"
    );
}
