//! `GET /v1/models`, end to end through the real router: auth gate, browser
//! guard, model-restricted keys (including alias-only keys whose routes are
//! down), parity with `GET /v1/capabilities`, the exposed bind refusal, the
//! read-only guarantee, the zero-secrets / zero-ids guarantee, and the
//! operator view `GET /api/models` keeping its target ids.

mod common;

use axum::http::StatusCode;
use chrono::{Duration, Utc};
use common::{Resp, get, json_req, send};
use serde_json::{Value, json};

use pill_router::app::{Services, bootstrap, build_router};
use pill_router_acp::antigravity_project::META_PROJECT_ID;
use pill_router_acp::store_vault_credential;
use pill_router_core::config::ApiAuthMode;
use pill_router_core::routing::{LockKind, PlannedTierKind, RoutingStrategy, account_key, api_key};
use pill_router_core::storage::NewApiKey;
use pill_router_core::{ConfigStore, MasterKey, OAuthCredential, RouterConfig, system_clock};

const MODELS: &str = "/v1/models";
const CAPS: &str = "/v1/capabilities";

const CC: &str = "cc-sentinel-acct";
const AG1: &str = "ag-sentinel-one";
const AG2: &str = "ag-sentinel-two";
const PROV_A: &str = "prov-sentinel-a";
const PROV_B: &str = "prov-sentinel-b";

/// The neutral error of a route with no usable target.
const NO_TARGET: &str = "no target is currently available";

/// Strings that must never appear in a `GET /v1/models` body.
const SENTINELS: &[&str] = &[
    CC,
    AG1,
    AG2,
    PROV_A,
    PROV_B,
    "acct:",
    "api:",
    "selected",
    "owner-sentinel@example.invalid",
    "ag-label-sentinel@example.invalid",
    "base-url-sentinel.invalid",
    "hidden-header-sentinel",
    "x-auth-extra",
    "sk-provider-sentinel-0123456789",
    "sk-second-provider-sentinel",
    "client-secret-sentinel-77",
    "cfg-client-sentinel",
    "cc-access-sentinel",
    "cc-refresh-sentinel",
    "ag-access-sentinel",
    "ag-refresh-sentinel",
    "plan-tier-sentinel",
];

const ALL_IDS: [&str; 6] = [
    "gpt-test",
    "claude-opus-5-5",
    "claude-haiku-5",
    "gemini-4-neon",
    "gemini-4-hybrid",
    "image-model",
];

/// Routes with a subscription tier the exposed bind refusal blocks.
const SUBSCRIPTION_ROUTES: [&str; 5] = [
    "claude-opus-5-5",
    "claude-haiku-5",
    "gemini-4-neon",
    "gemini-4-hybrid",
    "image-model",
];

struct H {
    s: Services,
    app: axum::Router,
    _dir: tempfile::TempDir,
}

async fn harness() -> H {
    let dir = tempfile::tempdir().unwrap();
    let text = format!(
        r#"
[server]
data_dir = {data:?}

[pollers]
enabled = false
anthropic_base_url = "http://127.0.0.1:9"
openai_base_url = "http://127.0.0.1:9"
antigravity_quota_base_url = "http://127.0.0.1:9"

[signin.antigravity]
token_url = "http://127.0.0.1:9/token"
client_id = "cfg-client-sentinel"
client_secret = "client-secret-sentinel-77"

[[accounts]]
id = "{CC}"
provider = "claude_code"
label = "owner-sentinel@example.invalid"
plan_tier = "plan-tier-sentinel"
http_oauth_enabled = true

[[accounts]]
id = "{AG1}"
provider = "antigravity"
label = "ag-label-sentinel@example.invalid"

[[accounts]]
id = "{AG2}"
provider = "antigravity"

[[api_providers]]
id = "{PROV_A}"
name = "Sentinel A"
dialect = "openai_chat"
base_url = "http://base-url-sentinel.invalid/v1"
api_keys = ["sk-provider-sentinel-0123456789"]
headers = {{ "x-auth-extra" = "hidden-header-sentinel" }}
[api_providers.breaker]
failure_threshold = 1
cooldown_secs = 0

[[api_providers]]
id = "{PROV_B}"
dialect = "openai_chat"
base_url = "http://base-url-sentinel.invalid/v1"
api_keys = ["sk-second-provider-sentinel"]

[[models]]
model = "gpt-test"
[[models.tiers]]
strategy = "weighted_lb"
target = {{ kind = "api_provider_pool", providers = ["{PROV_A}", "{PROV_B}"] }}

[[models]]
model = "claude-opus-5-5"
aliases = ["opus-latest", "opus-5"]
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "claude_code" }}
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["{PROV_A}"] }}

[[models]]
model = "claude-haiku-5"
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "claude_code" }}

[[models]]
model = "gemini-4-neon"
aliases = ["neon"]
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "antigravity", accounts = ["{AG1}"] }}

[[models]]
model = "gemini-4-hybrid"
[[models.tiers]]
strategy = "weighted_lb"
target = {{ kind = "subscription_pool", provider = "antigravity" }}
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["{PROV_A}"] }}

[[models]]
model = "image-model"
image_generation = true
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "antigravity" }}
"#,
        data = dir.path().join("data").display().to_string(),
    );
    let path = dir.path().join("pill-router.toml");
    std::fs::write(&path, &text).unwrap();
    let cfg = RouterConfig::load(&path).unwrap();
    let store = ConfigStore::new(cfg, Some(path)).unwrap();
    let s = bootstrap(store, system_clock(), Some(MasterKey::generate())).unwrap();
    for (id, access, refresh) in [
        (CC, "cc-access-sentinel", "cc-refresh-sentinel"),
        (AG1, "ag-access-sentinel-1", "ag-refresh-sentinel-1"),
        (AG2, "ag-access-sentinel-2", "ag-refresh-sentinel-2"),
    ] {
        let cred = OAuthCredential {
            access_token: access.into(),
            refresh_token: Some(refresh.into()),
            expires_at: Some(Utc::now() + Duration::hours(1)),
            ..Default::default()
        };
        store_vault_credential(&s.db, &s.vault, id, &cred).unwrap();
    }
    // As a sign-in leaves them: each Antigravity account's Cloud Code project
    // is known (grants never go out without one).
    for id in [AG1, AG2] {
        s.db.set_account_meta(id, META_PROJECT_ID, "proj-test")
            .unwrap();
    }
    let app = build_router(&s);
    H { s, app, _dir: dir }
}

impl H {
    async fn models(&self, headers: &[(&str, &str)]) -> Resp {
        send(&self.app, get(MODELS, headers)).await
    }

    async fn models_ok(&self, headers: &[(&str, &str)]) -> Value {
        let r = self.models(headers).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.headers["cache-control"], "no-store");
        assert_no_secrets(&r.text);
        assert_key_sets(&r.body);
        r.body
    }

    async fn caps_ok(&self, headers: &[(&str, &str)]) -> Value {
        let r = send(&self.app, get(CAPS, headers)).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        r.body
    }

    fn set_api_auth(&self, mode: ApiAuthMode) {
        self.s
            .config
            .update(|c| {
                c.auth.api = mode;
                Ok(())
            })
            .unwrap();
    }

    /// A key allowed `models` (empty: every model).
    fn key(&self, models: &[&str]) -> String {
        let (_, key) = self
            .s
            .db
            .create_api_key(&NewApiKey {
                name: "k".into(),
                allowed_models: models.iter().map(|m| m.to_string()).collect(),
                ..Default::default()
            })
            .unwrap();
        format!("Bearer {}", key.expose())
    }

    fn lock(&self, key: &str) {
        self.s.pool.observe_rejection(
            key,
            LockKind::Hard,
            Some(Duration::hours(1)),
            None,
            "test-lock",
        );
    }
}

fn assert_no_secrets(text: &str) {
    for s in SENTINELS {
        assert!(!text.contains(s), "`{s}` leaked: {text}");
    }
}

/// Sorted keys of a JSON object.
fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

/// No field beyond the documented ones, at any level.
fn assert_key_sets(body: &Value) {
    assert_eq!(keys(body), ["data", "object"], "{body}");
    assert_eq!(body["object"], "list");
    for m in body["data"].as_array().unwrap() {
        assert_eq!(
            keys(m),
            [
                "aliases",
                "created",
                "health",
                "id",
                "image_generation",
                "object",
                "owned_by"
            ],
            "{m}"
        );
        assert_eq!(
            keys(&m["health"]),
            [
                "available",
                "available_at",
                "available_targets",
                "dry",
                "error",
                "tiers"
            ],
            "{m}"
        );
    }
}

/// The `available_at` of a dry route's `health`: an RFC 3339 UTC time in
/// whole seconds, between 55 and 65 minutes out (the test locks run an hour).
fn dry_at(health: &Value) -> String {
    let at = health["available_at"].as_str().expect("a dry route's time");
    assert!(at.ends_with('Z') && !at.contains('.'), "{at}");
    let t = chrono::DateTime::parse_from_rfc3339(at).unwrap();
    let left = t.with_timezone(&Utc) - Utc::now();
    assert!(
        left > Duration::minutes(55) && left <= Duration::minutes(65),
        "{at}"
    );
    at.to_string()
}

fn model<'a>(body: &'a Value, id: &str) -> &'a Value {
    body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == id)
        .unwrap_or_else(|| panic!("{id} missing: {body}"))
}

fn ids(body: &Value) -> Vec<String> {
    body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect()
}

/// `(id, aliases, image_generation, [available, dry, available_at])` of
/// every listed model, from either endpoint.
fn rows(body: &Value, list: &str) -> Vec<(Value, Value, Value, Value)> {
    body[list]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let live = if list == "data" { &m["health"] } else { m };
            (
                m["id"].clone(),
                m["aliases"].clone(),
                m["image_generation"].clone(),
                json!([live["available"], live["dry"], live["available_at"]]),
            )
        })
        .collect()
}

/// The account the router would try first for the hybrid route (its
/// Antigravity tier is `weighted_lb`, so this follows the router's own
/// round-robin cursor). `mutate` uses the request planner, which advances it.
fn hybrid_first_pick(h: &H, cfg: &RouterConfig, mutate: bool) -> String {
    let plan = if mutate {
        h.s.pool.plan(cfg, "gemini-4-hybrid", None)
    } else {
        h.s.pool.plan_readonly(cfg, "gemini-4-hybrid", None)
    }
    .unwrap();
    plan.tiers
        .iter()
        .find_map(|t| match &t.kind {
            PlannedTierKind::Subscription { candidates, .. } => candidates.first().map(|c| c.key()),
            PlannedTierKind::Api { .. } => None,
        })
        .unwrap()
}

#[tokio::test]
async fn open_data_plane_answers_with_no_store() {
    let h = harness().await;
    let r = h.models(&[]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.headers["cache-control"], "no-store");
    assert!(
        r.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    assert_no_secrets(&r.text);
    assert_key_sets(&r.body);
    let b = &r.body;
    assert_eq!(ids(b), ALL_IDS);
    assert_eq!(
        *model(b, "claude-opus-5-5"),
        json!({
            "id": "claude-opus-5-5",
            "object": "model",
            "created": 0,
            "owned_by": "pill-router",
            "aliases": ["opus-latest", "opus-5"],
            "image_generation": false,
            "health": {
                "available": true,
                "dry": false,
                "available_at": null,
                "available_targets": 2,
                "tiers": 2,
                "error": null
            }
        })
    );
    assert_eq!(
        model(b, "gpt-test")["health"],
        json!({"available": true, "dry": false, "available_at": null, "available_targets": 2, "tiers": 1, "error": null})
    );
    assert_eq!(model(b, "gemini-4-neon")["aliases"], json!(["neon"]));
    assert_eq!(
        model(b, "gemini-4-hybrid")["health"]["available_targets"],
        3
    );
    let img = model(b, "image-model");
    assert_eq!(img["image_generation"], true);
    assert_eq!(img["health"]["available"], true);
}

#[tokio::test]
async fn protected_data_plane_needs_a_valid_key_in_any_header() {
    let h = harness().await;
    h.set_api_auth(ApiAuthMode::ApiKeys);
    let (_, key) =
        h.s.db
            .create_api_key(&NewApiKey {
                name: "k".into(),
                ..Default::default()
            })
            .unwrap();
    let (_, expired) =
        h.s.db
            .create_api_key(&NewApiKey {
                name: "old".into(),
                expires_at: Some(Utc::now() - Duration::hours(1)),
                ..Default::default()
            })
            .unwrap();

    let missing = h.models(&[]).await;
    assert_eq!(missing.status, StatusCode::UNAUTHORIZED, "{}", missing.text);
    assert!(!missing.text.contains("gpt-test"), "{}", missing.text);
    let invalid = h
        .models(&[("authorization", "Bearer not-a-real-key")])
        .await;
    assert_eq!(invalid.status, StatusCode::UNAUTHORIZED, "{}", invalid.text);
    let bearer = format!("Bearer {}", expired.expose());
    let old = h.models(&[("authorization", &bearer)]).await;
    assert_eq!(old.status, StatusCode::UNAUTHORIZED, "{}", old.text);

    let bearer = format!("Bearer {}", key.expose());
    for hdr in [
        ("authorization", bearer.as_str()),
        ("x-api-key", key.expose()),
        ("x-goog-api-key", key.expose()),
    ] {
        let b = h.models_ok(&[hdr]).await;
        assert_eq!(ids(&b), ALL_IDS, "{}", hdr.0);
    }
}

#[tokio::test]
async fn browser_guard_covers_models() {
    let h = harness().await;
    // A foreign page calling the router from a browser.
    let r = h
        .models(&[
            ("host", "127.0.0.1:8317"),
            ("origin", "https://evil.example"),
        ])
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert!(r.headers.get("cache-control").is_none(), "{}", r.text);
    assert!(!r.text.contains("gpt-test"), "{}", r.text);
    // A rebound name.
    let r = h.models(&[("host", "evil.example:8317")]).await;
    assert_eq!(r.status, StatusCode::MISDIRECTED_REQUEST, "{}", r.text);
    assert!(!r.text.contains("gpt-test"), "{}", r.text);
    // Same origin is served.
    let b = h
        .models_ok(&[
            ("host", "127.0.0.1:8317"),
            ("origin", "http://127.0.0.1:8317"),
        ])
        .await;
    assert_eq!(ids(&b), ALL_IDS);
}

#[tokio::test]
async fn model_restricted_keys_see_only_their_models() {
    let h = harness().await;
    h.set_api_auth(ApiAuthMode::ApiKeys);

    let k = h.key(&["gpt-test"]);
    let b = h.models_ok(&[("authorization", &k)]).await;
    assert_eq!(ids(&b), ["gpt-test"]);

    // Canonical name allowed, aliases not: the aliases are filtered out.
    let k = h.key(&["claude-opus-5-5"]);
    let b = h.models_ok(&[("authorization", &k)]).await;
    assert_eq!(ids(&b), ["claude-opus-5-5"]);
    assert_eq!(model(&b, "claude-opus-5-5")["aliases"], json!([]));

    // Canonical plus one alias.
    let k = h.key(&["opus-5", "claude-opus-5-5"]);
    let b = h.models_ok(&[("authorization", &k)]).await;
    assert_eq!(ids(&b), ["claude-opus-5-5"]);
    assert_eq!(model(&b, "claude-opus-5-5")["aliases"], json!(["opus-5"]));

    // Several aliases, canonical not allowed: the first alias in config order
    // is the id, the canonical name never shows.
    let k = h.key(&["opus-5", "opus-latest"]);
    let r = h.models(&[("authorization", &k)]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(ids(&r.body), ["opus-latest"]);
    assert_eq!(model(&r.body, "opus-latest")["aliases"], json!(["opus-5"]));
    assert!(!r.text.contains("claude-opus-5-5"), "{}", r.text);

    // Only an alias, route available.
    let k_neon = h.key(&["neon"]);
    let r = h.models(&[("authorization", &k_neon)]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(ids(&r.body), ["neon"]);
    assert_eq!(
        *model(&r.body, "neon"),
        json!({
            "id": "neon",
            "object": "model",
            "created": 0,
            "owned_by": "pill-router",
            "aliases": [],
            "image_generation": false,
            "health": {"available": true, "dry": false, "available_at": null, "available_targets": 1, "tiers": 1, "error": null}
        })
    );
    assert!(!r.text.contains("gemini-4-neon"), "{}", r.text);
    assert!(!r.text.contains("gemini-4-hybrid"), "{}", r.text);

    // Image model alone.
    let k = h.key(&["image-model"]);
    let b = h.models_ok(&[("authorization", &k)]).await;
    assert_eq!(ids(&b), ["image-model"]);
    assert_eq!(model(&b, "image-model")["image_generation"], true);

    // Unknown names only: an empty list, not an error.
    let k = h.key(&["no-such-model"]);
    let b = h.models_ok(&[("authorization", &k)]).await;
    assert_eq!(b, json!({"object": "list", "data": []}));

    // An unrestricted key sees everything.
    let k = h.key(&[]);
    let b = h.models_ok(&[("authorization", &k)]).await;
    assert_eq!(ids(&b), ALL_IDS);
}

#[tokio::test]
async fn alias_only_key_on_a_route_with_no_capacity_never_learns_the_canonical_name() {
    let h = harness().await;
    h.set_api_auth(ApiAuthMode::ApiKeys);
    // The neon route draws only from ag-one; locking it leaves no capacity,
    // and the planner's own error names the canonical model.
    h.lock(&account_key(AG1));
    let cfg = h.s.config.current();
    let report = pill_router_proxy::route_test_summary(&h.s.proxy, &cfg, "neon");
    assert!(!report.ok);
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|e| e.contains("gemini-4-neon")),
        "{report:?}"
    );

    let k = h.key(&["neon"]);
    let r = h.models(&[("authorization", &k)]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.headers["cache-control"], "no-store");
    assert_no_secrets(&r.text);
    assert_key_sets(&r.body);
    assert_eq!(ids(&r.body), ["neon"]);
    // Locked for an hour: dry, back when the lock ends.
    let at = dry_at(&model(&r.body, "neon")["health"]);
    assert_eq!(
        model(&r.body, "neon")["health"],
        json!({"available": false, "dry": true, "available_at": at,
               "available_targets": 0, "tiers": 1, "error": NO_TARGET})
    );
    assert!(!r.text.contains("gemini-4-neon"), "{}", r.text);
    assert!(!r.text.contains("no capacity"), "{}", r.text);

    // Same for a multi-alias key on a fully locked route.
    h.lock(&account_key(CC));
    h.lock(&api_key(PROV_A));
    let k = h.key(&["opus-latest", "opus-5"]);
    let r = h.models(&[("authorization", &k)]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_no_secrets(&r.text);
    assert_eq!(ids(&r.body), ["opus-latest"]);
    let at = dry_at(&model(&r.body, "opus-latest")["health"]);
    assert_eq!(
        model(&r.body, "opus-latest")["health"],
        json!({"available": false, "dry": true, "available_at": at,
               "available_targets": 0, "tiers": 2, "error": NO_TARGET})
    );
    assert!(!r.text.contains("claude-opus-5-5"), "{}", r.text);
}

#[tokio::test]
async fn listing_matches_capabilities_for_every_caller() {
    let h = harness().await;
    // Some live state so availability differs across routes.
    h.lock(&account_key(AG1));
    let open_models = h.models_ok(&[]).await;
    let open_caps = h.caps_ok(&[]).await;
    assert_eq!(rows(&open_models, "data"), rows(&open_caps, "models"));
    assert_eq!(
        model(&open_models, "gemini-4-neon")["health"]["available"],
        false
    );

    h.set_api_auth(ApiAuthMode::ApiKeys);
    for allowed in [
        &[][..],
        &["gpt-test"][..],
        &["claude-opus-5-5"][..],
        &["opus-latest"][..],
        &["opus-5", "opus-latest"][..],
        &["neon"][..],
        &["gemini-4-neon", "neon", "image-model"][..],
        &["no-such-model"][..],
    ] {
        let k = h.key(allowed);
        let m = h.models_ok(&[("authorization", &k)]).await;
        let c = h.caps_ok(&[("authorization", &k)]).await;
        assert_eq!(rows(&m, "data"), rows(&c, "models"), "{allowed:?}");
    }
}

#[tokio::test]
async fn exposed_bind_refusal_is_reported_without_recording_errors() {
    let h = harness().await;
    let b = h.models_ok(&[]).await;
    for id in SUBSCRIPTION_ROUTES {
        assert_eq!(model(&b, id)["health"]["available"], true, "{id}");
    }

    h.s.auth.set_effective_bind("0.0.0.0:8317");
    let refusal = h.s.proxy.subscription_refusal().expect("refused");
    let errors_before = h.s.db.recent_errors(1000).unwrap().len();
    for _ in 0..3 {
        let b = h.models_ok(&[]).await;
        assert_eq!(ids(&b), ALL_IDS);
        for id in SUBSCRIPTION_ROUTES {
            let tiers = model(&b, id)["health"]["tiers"].clone();
            assert_eq!(
                model(&b, id)["health"],
                json!({"available": false, "dry": false, "available_at": null, "available_targets": 0, "tiers": tiers, "error": refusal}),
                "{id}"
            );
        }
        // API-only routes stay available.
        assert_eq!(
            model(&b, "gpt-test")["health"],
            json!({"available": true, "dry": false, "available_at": null, "available_targets": 2, "tiers": 1, "error": null})
        );
        // And the capabilities view agrees.
        let c = h.caps_ok(&[]).await;
        assert_eq!(rows(&b, "data"), rows(&c, "models"));
    }
    let errors = h.s.db.recent_errors(1000).unwrap();
    assert_eq!(errors.len(), errors_before, "{errors:?}");
    assert!(
        !errors
            .iter()
            .any(|e| e.kind == "subscription_remote_refused")
    );

    // Contrast: a real request is refused and recorded.
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/v1/chat/completions",
            json!({"model": "claude-haiku-5", "messages": [{"role": "user", "content": "hi"}]}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert!(
        h.s.db
            .recent_errors(1000)
            .unwrap()
            .iter()
            .any(|e| e.kind == "subscription_remote_refused")
    );
}

#[tokio::test]
async fn body_holds_no_secrets_or_target_identity() {
    let h = harness().await;
    // Every view: open, locked, protected with each key shape, exposed bind.
    h.models_ok(&[]).await;
    h.lock(&account_key(AG1));
    h.lock(&api_key(PROV_B));
    h.models_ok(&[]).await;
    h.set_api_auth(ApiAuthMode::ApiKeys);
    for models in [
        &[][..],
        &["gpt-test"][..],
        &["neon"][..],
        &["opus-latest", "opus-5"][..],
        &["gemini-4-hybrid"][..],
        &["no-such-model"][..],
    ] {
        let k = h.key(models);
        let r = h.models(&[("authorization", &k)]).await;
        assert_eq!(r.status, StatusCode::OK);
        assert_no_secrets(&r.text);
        assert_key_sets(&r.body);
        // The caller's own key is not echoed either.
        assert!(!r.text.contains(k.trim_start_matches("Bearer ")));
    }
    h.set_api_auth(ApiAuthMode::None);
    h.s.auth.set_effective_bind("0.0.0.0:8317");
    let b = h.models_ok(&[]).await;
    assert!(
        b["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["health"]["error"].is_string())
    );
    assert!(
        b["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["health"]["error"].is_null())
    );
}

#[tokio::test]
async fn repeated_calls_change_nothing() {
    let h = harness().await;
    let cfg = h.s.config.current();
    let p = &h.s.proxy;
    let prov_a = cfg.api_provider(PROV_A).unwrap().clone();
    let providers = vec![PROV_A.to_string(), PROV_B.to_string()];

    // A lease issued before the calls.
    let grant = send(
        &h.app,
        json_req("POST", "/v1/grants/antigravity", json!({}), &[]),
    )
    .await;
    assert_eq!(grant.status, StatusCode::OK, "{}", grant.text);
    let token = grant.body["access_token"].as_str().unwrap().to_string();
    let leased = grant.body["account_id"].as_str().unwrap().to_string();

    // An open breaker whose cooldown has passed: the next admission would
    // turn it half-open and reserve its probe.
    p.pool.record_failure(&prov_a, "gpt-test");
    assert_eq!(
        p.pool.breaker_state(PROV_A, "gpt-test"),
        pill_router_proxy::BreakerState::Open
    );
    // A bound session.
    let now = Utc::now();
    h.s.pool
        .affinity()
        .bind("gemini-4-hybrid", "sess-1", &account_key(AG2), now);
    let affinity_len = h.s.pool.affinity().len();
    let locks = h.s.pool.locks().snapshot(now).len();
    let order = p
        .pool
        .order_readonly(&providers, RoutingStrategy::WeightedLb, &cfg);
    let hybrid_pick = hybrid_first_pick(&h, &cfg, false);
    let errors = h.s.db.recent_errors(1000).unwrap().len();
    let usage = h.s.db.usage_since(now - Duration::days(400)).unwrap().len();
    let accounts: Vec<_> = [CC, AG1, AG2]
        .iter()
        .map(|id| h.s.db.get_account(id).unwrap().map(|a| a.status))
        .collect();

    let first = h.models_ok(&[]).await;
    for _ in 0..10 {
        let b = h.models_ok(&[]).await;
        assert_eq!(b, first);
    }

    assert_eq!(
        p.pool.breaker_state(PROV_A, "gpt-test"),
        pill_router_proxy::BreakerState::Open,
        "no half-open probe reserved"
    );
    assert_eq!(h.s.pool.affinity().len(), affinity_len);
    assert_eq!(
        h.s.pool
            .affinity()
            .peek("gemini-4-hybrid", "sess-1", Utc::now(), Duration::hours(1))
            .as_deref(),
        Some(account_key(AG2).as_str())
    );
    assert_eq!(h.s.pool.locks().snapshot(Utc::now()).len(), locks);
    assert_eq!(
        p.pool
            .order_readonly(&providers, RoutingStrategy::WeightedLb, &cfg),
        order,
        "API pool weighted round-robin cursor unchanged"
    );
    assert_eq!(
        hybrid_first_pick(&h, &cfg, false),
        hybrid_pick,
        "subscription round-robin cursor unchanged"
    );
    assert_eq!(h.s.db.recent_errors(1000).unwrap().len(), errors);
    assert_eq!(
        h.s.db.usage_since(now - Duration::days(400)).unwrap().len(),
        usage
    );
    let after: Vec<_> = [CC, AG1, AG2]
        .iter()
        .map(|id| h.s.db.get_account(id).unwrap().map(|a| a.status))
        .collect();
    assert_eq!(after, accounts);

    // The lease is still known: feedback naming it is accepted.
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/v1/grants/antigravity/feedback",
            json!({"account_id": leased, "outcome": "ok", "access_token": token}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);

    // The breaker still hands its probe to the next real request.
    let adm = p.pool.check_available(&prov_a, "gpt-test").unwrap();
    assert!(adm.is_probe());

    // The router cursor check above can fail: one request plan moves it.
    hybrid_first_pick(&h, &cfg, true);
    assert_ne!(hybrid_first_pick(&h, &cfg, false), hybrid_pick);
}

#[tokio::test]
async fn operator_view_keeps_target_ids() {
    let h = harness().await;
    // The data-plane listing hides them...
    let b = h.models_ok(&[]).await;
    assert!(model(&b, "gpt-test")["health"].get("selected").is_none());

    // ...while `GET /api/models` (and the MCP `models_list` tool behind it)
    // still names the first target for operators.
    let r = send(&h.app, get("/api/models", &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let health = |name: &str| {
        r.body["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["model"] == name)
            .unwrap_or_else(|| panic!("{name} missing: {}", r.text))["health"]
            .clone()
    };
    let gpt = health("gpt-test");
    assert_eq!(gpt["available"], true, "{gpt}");
    assert!(
        gpt["first"].as_str().is_some_and(|f| f.starts_with("api:")),
        "{gpt}"
    );
    let haiku = health("claude-haiku-5");
    assert_eq!(haiku["first"], account_key(CC), "{haiku}");
    let mcp_view = h.s.control.models_list().await.unwrap();
    assert_eq!(mcp_view, r.body);
}
