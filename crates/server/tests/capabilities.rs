//! `GET /v1/capabilities`, end to end through the real router: auth gate,
//! browser guard, grant broker semantics, model-restricted keys, the exposed
//! bind refusal, the read-only guarantee and the zero-secrets guarantee.

mod common;

use axum::http::StatusCode;
use chrono::{Duration, Utc};
use common::{Resp, get, json_req, mock_bin, send};
use serde_json::{Value, json};

use pill_router::app::{Services, bootstrap, build_router};
use pill_router_acp::antigravity_project::META_PROJECT_ID;
use pill_router_acp::store_vault_credential;
use pill_router_core::config::ApiAuthMode;
use pill_router_core::quota::AccountQuota;
use pill_router_core::routing::{LockKind, PlannedTierKind, RoutingStrategy, account_key};
use pill_router_core::storage::NewApiKey;
use pill_router_core::{
    ConfigStore, MasterKey, OAuthCredential, RouterConfig, SubscriptionProvider, system_clock,
};

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
const CAPS: &str = "/v1/capabilities";

const CC: &str = "cc-sentinel-acct";
const AG1: &str = "ag-sentinel-one";
const AG2: &str = "ag-sentinel-two";
const PROV_A: &str = "prov-sentinel-a";
const PROV_B: &str = "prov-sentinel-b";

/// Strings that must never appear in a capabilities body.
const SENTINELS: &[&str] = &[
    CC,
    AG1,
    AG2,
    PROV_A,
    PROV_B,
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
aliases = ["opus-latest"]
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
    async fn caps(&self, headers: &[(&str, &str)]) -> Resp {
        send(&self.app, get(CAPS, headers)).await
    }

    async fn caps_ok(&self, headers: &[(&str, &str)]) -> Value {
        let r = self.caps(headers).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.headers["cache-control"], "no-store");
        assert_no_secrets(&r.text);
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

    fn lock(&self, id: &str, reason: &str) {
        self.s.pool.observe_rejection(
            &account_key(id),
            LockKind::Hard,
            Some(Duration::hours(1)),
            None,
            reason,
        );
    }
}

fn assert_no_secrets(text: &str) {
    for s in SENTINELS {
        assert!(!text.contains(s), "`{s}` leaked: {text}");
    }
}

fn model<'a>(body: &'a Value, id: &str) -> &'a Value {
    body["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == id)
        .unwrap_or_else(|| panic!("{id} missing: {body}"))
}

fn ids(body: &Value) -> Vec<String> {
    body["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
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

/// Sorted keys of a JSON object.
fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

fn broker_off() -> Value {
    json!({"available": false, "active_accounts": 0, "models": []})
}

#[tokio::test]
async fn open_data_plane_answers_with_no_store() {
    let h = harness().await;
    let r = h.caps(&[]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.headers["cache-control"], "no-store");
    assert!(
        r.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    let b = &r.body;
    assert_eq!(b["service"], "pill-router");
    assert_eq!(b["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(b["auth"], json!({"data_plane_protected": false}));
    assert_eq!(
        b["wires"],
        json!(["anthropic", "openai_responses", "openai_chat"])
    );
    assert_eq!(
        ids(b),
        [
            "gpt-test",
            "claude-opus-5-5",
            "claude-haiku-5",
            "gemini-4-neon",
            "gemini-4-hybrid",
            "image-model"
        ]
    );
    assert_eq!(
        b["grant_brokers"]["antigravity"],
        json!({"available": true, "active_accounts": 2, "models": ["gemini-4-neon", "gemini-4-hybrid"]})
    );
    assert_eq!(
        *model(b, "claude-opus-5-5"),
        json!({
            "id": "claude-opus-5-5",
            "aliases": ["opus-latest"],
            "image_generation": false,
            "available": true,
            "dry": false,
            "available_at": null,
            "http_tools_supported": true,
            "wires": ["anthropic", "openai_chat"],
            "recommended_harnesses": ["claude-code", "opencode", "pi"],
            // A fast mode model on a Claude Code HTTP OAuth seat; the
            // OpenAI chat API tier says nothing either way.
            "speeds": ["standard", "fast"],
            "default_speed": "standard",
            // No account lists efforts: the built-in Claude 5.5 ladder.
            "efforts": ["low", "medium", "high", "xhigh", "max"],
            "default_effort": "medium",
            "input": {
                "modalities": ["text", "image"],
                "limits": {"inline_max_bytes": 50331648},
                "tiers": [
                    {"kind": "subscription", "provider": "claude_code",
                     "modalities": ["text", "image"], "source": "static"},
                    {"kind": "api", "provider": "api:openai_chat", "dialect": "openai_chat",
                     "modalities": ["text", "image"], "source": "static"}
                ]
            },
            "tier_kinds": ["subscription", "api"]
        })
    );
    let gpt = model(b, "gpt-test");
    // Chat providers only: its family gives it the Responses wire, but no
    // target takes Muse's tools.
    assert_eq!(gpt["wires"], json!(["openai_responses", "openai_chat"]));
    assert_eq!(
        gpt["recommended_harnesses"],
        json!(["codex", "opencode", "pi"])
    );
    let neon = model(b, "gemini-4-neon");
    assert_eq!(neon["aliases"], json!(["neon"]));
    assert_eq!(neon["http_tools_supported"], false);
    assert_eq!(neon["wires"], json!(["antigravity_grant"]));
    assert_eq!(neon["recommended_harnesses"], json!(["antigravity"]));
    let hybrid = model(b, "gemini-4-hybrid");
    assert_eq!(hybrid["http_tools_supported"], true);
    assert_eq!(hybrid["wires"], json!(["openai_chat", "antigravity_grant"]));
    assert_eq!(
        hybrid["recommended_harnesses"],
        json!(["antigravity", "opencode", "pi"])
    );
    let img = model(b, "image-model");
    assert_eq!(img["image_generation"], true);
    assert_eq!(img["http_tools_supported"], false);
    assert_eq!(img["wires"], json!([]));
    assert_eq!(img["recommended_harnesses"], json!([]));
    assert!(img.get("input").is_none(), "{img}");
    assert_eq!(img["tier_kinds"], json!(["subscription"]));
    assert_no_secrets(&r.text);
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

    let missing = h.caps(&[]).await;
    assert_eq!(missing.status, StatusCode::UNAUTHORIZED, "{}", missing.text);
    let invalid = h.caps(&[("authorization", "Bearer not-a-real-key")]).await;
    assert_eq!(invalid.status, StatusCode::UNAUTHORIZED, "{}", invalid.text);
    let bearer = format!("Bearer {}", expired.expose());
    let old = h.caps(&[("authorization", &bearer)]).await;
    assert_eq!(old.status, StatusCode::UNAUTHORIZED, "{}", old.text);
    // Health stays open.
    assert_eq!(
        send(&h.app, get("/healthz", &[])).await.status,
        StatusCode::OK
    );

    let bearer = format!("Bearer {}", key.expose());
    for hdr in [
        ("authorization", bearer.as_str()),
        ("x-api-key", key.expose()),
        ("x-goog-api-key", key.expose()),
    ] {
        let b = h.caps_ok(&[hdr]).await;
        assert_eq!(b["auth"]["data_plane_protected"], true, "{}", hdr.0);
        assert_eq!(ids(&b).len(), 6);
    }
}

#[tokio::test]
async fn grant_broker_counts_usable_antigravity_accounts() {
    let h = harness().await;
    // Quota exhausted / rate limited accounts still count; live availability
    // of a route served only by the locked account turns false.
    h.lock(AG1, "grant:quota_exhausted");
    let b = h.caps_ok(&[]).await;
    assert_eq!(
        b["grant_brokers"]["antigravity"],
        json!({"available": true, "active_accounts": 2, "models": ["gemini-4-neon", "gemini-4-hybrid"]})
    );
    assert_eq!(model(&b, "gemini-4-neon")["available"], false);
    assert_eq!(model(&b, "gemini-4-hybrid")["available"], true);
    h.lock(AG2, "grant:rate_limited");
    let b = h.caps_ok(&[]).await;
    assert_eq!(b["grant_brokers"]["antigravity"]["active_accounts"], 2);
    assert_eq!(b["grant_brokers"]["antigravity"]["available"], true);

    // A stored `needs_signin` status takes ag-one out; the neon route (scoped
    // to it) loses its grant wire.
    let h = harness().await;
    h.s.db
        .set_account_status(AG1, "needs_signin", None)
        .unwrap();
    let b = h.caps_ok(&[]).await;
    assert_eq!(
        b["grant_brokers"]["antigravity"],
        json!({"available": true, "active_accounts": 1, "models": ["gemini-4-hybrid"]})
    );
    assert_eq!(model(&b, "gemini-4-neon")["wires"], json!([]));
    assert_eq!(
        model(&b, "gemini-4-neon")["recommended_harnesses"],
        json!([])
    );
    // `disabled` takes ag-two out too.
    h.s.db.set_account_status(AG2, "disabled", None).unwrap();
    let b = h.caps_ok(&[]).await;
    assert_eq!(b["grant_brokers"]["antigravity"], broker_off());

    // Quota flags: needs sign-in, validation required.
    let h = harness().await;
    for id in [AG1, AG2] {
        h.s.pool
            .quotas()
            .upsert(AccountQuota::new(id, AG, Utc::now()));
    }
    h.s.pool.quotas().set_flags(AG1, Some(true), None);
    let b = h.caps_ok(&[]).await;
    assert_eq!(b["grant_brokers"]["antigravity"]["active_accounts"], 1);
    h.s.pool.quotas().set_flags(AG2, None, Some(true));
    let b = h.caps_ok(&[]).await;
    assert_eq!(b["grant_brokers"]["antigravity"], broker_off());

    // A disabled account in the config.
    let h = harness().await;
    h.s.config
        .update(|c| {
            c.accounts.iter_mut().find(|a| a.id == AG2).unwrap().enabled = false;
            Ok(())
        })
        .unwrap();
    let b = h.caps_ok(&[]).await;
    assert_eq!(b["grant_brokers"]["antigravity"]["active_accounts"], 1);
}

#[tokio::test]
async fn model_restricted_keys_see_only_their_models() {
    let h = harness().await;
    h.set_api_auth(ApiAuthMode::ApiKeys);

    // A non-Antigravity model: nothing else, no grant broker.
    let k = h.key(&["gpt-test"]);
    let b = h.caps_ok(&[("authorization", &k)]).await;
    assert_eq!(ids(&b), ["gpt-test"]);
    assert_eq!(b["grant_brokers"]["antigravity"], broker_off());

    // Canonical name allowed, alias not: the alias is filtered out.
    let k = h.key(&["claude-opus-5-5"]);
    let b = h.caps_ok(&[("authorization", &k)]).await;
    assert_eq!(ids(&b), ["claude-opus-5-5"]);
    assert_eq!(model(&b, "claude-opus-5-5")["aliases"], json!([]));
    assert_eq!(b["grant_brokers"]["antigravity"], broker_off());

    // An Antigravity route scoped to ag-one: one account.
    let k = h.key(&["gemini-4-neon"]);
    let b = h.caps_ok(&[("authorization", &k)]).await;
    assert_eq!(ids(&b), ["gemini-4-neon"]);
    assert_eq!(model(&b, "gemini-4-neon")["aliases"], json!([]));
    assert_eq!(
        b["grant_brokers"]["antigravity"],
        json!({"available": true, "active_accounts": 1, "models": ["gemini-4-neon"]})
    );

    // The unscoped Antigravity route: both accounts.
    let k = h.key(&["gemini-4-hybrid"]);
    let b = h.caps_ok(&[("authorization", &k)]).await;
    assert_eq!(
        b["grant_brokers"]["antigravity"],
        json!({"available": true, "active_accounts": 2, "models": ["gemini-4-hybrid"]})
    );

    // An image model alone: no grant broker, and the grant endpoint agrees
    // (a leased token would work for every Antigravity chat model).
    let k = h.key(&["image-model"]);
    let b = h.caps_ok(&[("authorization", &k)]).await;
    assert_eq!(ids(&b), ["image-model"]);
    assert_eq!(b["grant_brokers"]["antigravity"], broker_off());
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/v1/grants/antigravity",
            json!({"model": "image-model"}),
            &[("authorization", &k)],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "model_not_allowed");

    // Only an alias: it stands in as the id; the canonical name never shows.
    let k = h.key(&["neon"]);
    let r = h.caps(&[("authorization", &k)]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(ids(&r.body), ["neon"]);
    assert_eq!(model(&r.body, "neon")["aliases"], json!([]));
    assert_eq!(
        r.body["grant_brokers"]["antigravity"],
        json!({"available": true, "active_accounts": 1, "models": ["neon"]})
    );
    assert!(!r.text.contains("gemini-4-neon"), "{}", r.text);
    assert!(!r.text.contains("gemini-4-hybrid"), "{}", r.text);

    // An unrestricted key sees everything.
    let k = h.key(&[]);
    let b = h.caps_ok(&[("authorization", &k)]).await;
    assert_eq!(ids(&b).len(), 6);
    assert_eq!(b["grant_brokers"]["antigravity"]["active_accounts"], 2);
}

#[tokio::test]
async fn exposed_bind_refusal_is_reported_without_recording_errors() {
    let h = harness().await;
    // Before: the Claude-only route speaks HTTP through its OAuth account.
    let b = h.caps_ok(&[]).await;
    assert_eq!(model(&b, "claude-haiku-5")["http_tools_supported"], true);

    h.s.auth.set_effective_bind("0.0.0.0:8317");
    assert!(h.s.proxy.subscription_refusal().is_some());
    let errors_before = h.s.db.recent_errors(1000).unwrap().len();
    for _ in 0..3 {
        let b = h.caps_ok(&[]).await;
        assert_eq!(b["grant_brokers"]["antigravity"], broker_off());
        // Subscription-backed routes are refused.
        for id in [
            "claude-opus-5-5",
            "claude-haiku-5",
            "gemini-4-neon",
            "gemini-4-hybrid",
        ] {
            assert_eq!(model(&b, id)["available"], false, "{id}");
        }
        let haiku = model(&b, "claude-haiku-5");
        assert_eq!(haiku["http_tools_supported"], false);
        assert_eq!(haiku["wires"], json!([]));
        // The API tier still speaks HTTP.
        let opus = model(&b, "claude-opus-5-5");
        assert_eq!(opus["http_tools_supported"], true);
        assert_eq!(opus["wires"], json!(["anthropic", "openai_chat"]));
        let hybrid = model(&b, "gemini-4-hybrid");
        assert_eq!(hybrid["wires"], json!(["openai_chat"]));
        assert_eq!(hybrid["recommended_harnesses"], json!(["opencode", "pi"]));
        // API-only routes stay available.
        assert_eq!(model(&b, "gpt-test")["available"], true);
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

    let first = h.caps_ok(&[]).await;
    for _ in 0..10 {
        let b = h.caps_ok(&[]).await;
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
        "weighted round-robin cursor unchanged"
    );
    assert_eq!(
        hybrid_first_pick(&h, &cfg, false),
        hybrid_pick,
        "router round-robin cursor unchanged"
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
async fn browser_guard_covers_capabilities() {
    let h = harness().await;
    // A foreign page calling the router from a browser.
    let r = h
        .caps(&[
            ("host", "127.0.0.1:8317"),
            ("origin", "https://evil.example"),
        ])
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert!(r.headers.get("cache-control").is_none(), "{}", r.text);
    assert!(!r.text.contains("gpt-test"), "{}", r.text);
    // A rebound name.
    let r = h.caps(&[("host", "evil.example:8317")]).await;
    assert_eq!(r.status, StatusCode::MISDIRECTED_REQUEST, "{}", r.text);
    assert!(!r.text.contains("gpt-test"), "{}", r.text);
    // Same origin is served.
    let b = h
        .caps_ok(&[
            ("host", "127.0.0.1:8317"),
            ("origin", "http://127.0.0.1:8317"),
        ])
        .await;
    assert_eq!(ids(&b).len(), 6);
}

#[tokio::test]
async fn body_holds_no_secrets_or_account_identity() {
    let h = harness().await;
    // Every view: open, protected with each key shape, exposed bind.
    let r = h.caps(&[]).await;
    assert_no_secrets(&r.text);
    h.set_api_auth(ApiAuthMode::ApiKeys);
    for models in [
        &[][..],
        &["gpt-test"][..],
        &["neon"][..],
        &["gemini-4-hybrid"][..],
    ] {
        let k = h.key(models);
        let r = h.caps(&[("authorization", &k)]).await;
        assert_eq!(r.status, StatusCode::OK);
        assert_no_secrets(&r.text);
        // The caller's own key is not echoed either.
        assert!(!r.text.contains(k.trim_start_matches("Bearer ")));
    }
    h.set_api_auth(ApiAuthMode::None);
    h.s.auth.set_effective_bind("0.0.0.0:8317");
    let r = h.caps(&[]).await;
    assert_no_secrets(&r.text);
    // No field beyond the documented ones, at any level.
    assert_eq!(
        keys(&r.body),
        [
            "auth",
            "grant_brokers",
            "grant_feedback_usage",
            "models",
            "service",
            "version",
            "wires"
        ]
    );
    assert_eq!(keys(&r.body["auth"]), ["data_plane_protected"]);
    assert_eq!(r.body["grant_feedback_usage"], 1);
    assert_eq!(keys(&r.body["grant_brokers"]), ["antigravity"]);
    assert_eq!(
        keys(&r.body["grant_brokers"]["antigravity"]),
        ["active_accounts", "available", "models"]
    );
    for m in r.body["models"].as_array().unwrap() {
        // Image generation routes take no chat input: no `input` block.
        let mut want = vec![
            "aliases",
            "available",
            "available_at",
            "dry",
            "http_tools_supported",
            "id",
            "image_generation",
        ];
        if m["image_generation"] == false {
            want.push("input");
        }
        want.extend(["recommended_harnesses", "tier_kinds", "wires"]);
        // A known Claude model lists its built-in effort ladder and default.
        if m.get("efforts").is_some() {
            want.extend(["default_effort", "efforts"]);
            want.sort();
        }
        assert_eq!(keys(m), want);
        // Kinds only: never a provider or account name.
        for k in m["tier_kinds"].as_array().unwrap() {
            assert!(k == "subscription" || k == "api", "{m}");
        }
        if let Some(input) = m.get("input") {
            assert_eq!(keys(input), ["limits", "modalities", "tiers"]);
            assert_eq!(keys(&input["limits"]), ["inline_max_bytes"]);
            for t in input["tiers"].as_array().unwrap() {
                let mut tk = keys(t);
                tk.retain(|k| k != "dialect" && k != "advertised");
                assert_eq!(tk, ["kind", "modalities", "provider", "source"]);
            }
        }
    }
}

/// A Gemini model released after this code (`gemini-4-helium`) reaches
/// `/v1/capabilities` after one catalog pass, with no config edit: the pass
/// lists each Antigravity account through its ACP probe (`initialize`,
/// `session/new` and model switches, never a prompt), so the model carries
/// the grant wire, its effort
/// ladder, and a place in the grant broker's model list.
#[tokio::test]
async fn a_new_antigravity_model_reaches_capabilities_after_one_catalog_pass() {
    let h = harness().await;
    let dir = h._dir.path();
    let log = dir.join("ag-debug.log");
    std::fs::write(
        &log,
        "CCPA fetchAvailableModels raw response: {\"models\": {\
         \"gemini-4-neon\": {\"quotaInfo\": {\"remainingFraction\": 0.5}},\
         \"gemini-4-helium\": {\"displayName\": \"Gemini 4 Helium\", \"quotaInfo\": {\"remainingFraction\": 1}}}}\n",
    )
    .unwrap();
    // agy 1.5.2's `session/new` shape: bare ids in the model option, the
    // effort in a separate `thinking_level` option for the current model.
    // Switching the model option to Helium answers Helium's own efforts.
    let agy = |current: &str, efforts: &[&str], effort: &str| {
        json!([
            {"id": "model", "category": "model", "type": "select", "currentValue": current,
             "options": [{"value": "gemini-4-neon"}, {"value": "gemini-4-helium"}]},
            {"id": "thinking_level", "category": "thought_level", "type": "select",
             "currentValue": effort,
             "options": efforts.iter().map(|e| json!({"value": e})).collect::<Vec<_>>()}
        ])
    };
    let opts = dir.join("ag-config-options.json");
    std::fs::write(
        &opts,
        agy("gemini-4-neon", &["low", "high"], "high").to_string(),
    )
    .unwrap();
    let by_model = dir.join("ag-config-options-by-model.json");
    std::fs::write(
        &by_model,
        json!({"gemini-4-helium": agy("gemini-4-helium", &["low", "medium", "high"], "medium")})
            .to_string(),
    )
    .unwrap();
    h.s.config
        .update(|c| {
            c.harness.binaries.insert(
                AG,
                pill_router_core::config::HarnessBinary {
                    path: mock_bin(),
                    args: vec![
                        "--mock-ag-debug".into(),
                        log.display().to_string(),
                        "--mock-config-options".into(),
                        opts.display().to_string(),
                        "--mock-config-options-by-model".into(),
                        by_model.display().to_string(),
                    ],
                },
            );
            Ok(())
        })
        .unwrap();

    // Not listed before the pass.
    let b = h.caps_ok(&[]).await;
    assert!(!ids(&b).contains(&"gemini-4-helium".to_string()), "{b}");

    let s =
        h.s.catalog_sync
            .refresh(&pill_router_acp::RefreshScope::default())
            .await
            .unwrap();
    for id in [AG1, AG2] {
        assert!(
            s.refreshed_sources.iter().any(|r| r.source_id == id),
            "{id}: {s:?}"
        );
        assert!(
            !s.passive_sources.iter().any(|p| p.source_id == id),
            "{s:?}"
        );
    }

    let b = h.caps_ok(&[]).await;
    let helium = model(&b, "gemini-4-helium");
    assert_eq!(helium["available"], true, "{helium}");
    assert_eq!(helium["wires"], json!(["antigravity_grant"]));
    assert_eq!(helium["recommended_harnesses"], json!(["antigravity"]));
    assert_eq!(helium["efforts"], json!(["low", "medium", "high"]));
    assert_eq!(helium["default_effort"], "medium");
    let broker = b["grant_brokers"]["antigravity"]["models"]
        .as_array()
        .unwrap();
    assert!(broker.contains(&json!("gemini-4-helium")), "{b}");
    // The explicit neon route still wins over the discovered one.
    assert_eq!(ids(&b).iter().filter(|m| *m == "gemini-4-neon").count(), 1);
}

/// Claude Code's `session/new` offers its picker's short aliases next to
/// full ids: after a capture, neither `/v1/capabilities` nor `/v1/models`
/// lists a bare alias, while a new full `claude-*` id it offered is listed.
#[tokio::test]
async fn a_claude_code_capture_lists_no_picker_alias() {
    let h = harness().await;
    let cfg = h.s.config.current();
    let account = cfg.account(CC).unwrap().clone();
    let aliases = ["fable", "haiku", "opus", "sonnet", "opus[1m]", "opusplan"];
    let options: Vec<Value> = ["default", "claude-sonnet-9-9"]
        .iter()
        .chain(aliases.iter())
        .map(|v| json!({"value": v, "name": v}))
        .collect();
    h.s.acp.capture_session_models(
        &account,
        &json!({"sessionId": "s1", "configOptions": [
            {"id": "model", "name": "Model", "category": "model", "type": "select",
             "currentValue": "default", "options": options}
        ]}),
        h.s.pool.now(),
    );
    let caps = ids(&h.caps_ok(&[]).await);
    let r = send(&h.app, get("/v1/models", &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let models: Vec<String> = r.body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect();
    for (what, listed) in [("capabilities", &caps), ("models", &models)] {
        assert!(
            listed.contains(&"claude-sonnet-9-9".to_string()),
            "{what}: {listed:?}"
        );
        for a in aliases {
            assert!(
                !listed.iter().any(|m| m == a),
                "{what} lists {a}: {listed:?}"
            );
        }
    }
}
