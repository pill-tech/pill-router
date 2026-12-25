//! Live model discovery against mock upstreams: Codex and Claude Code model
//! lists over the accounts' OAuth tokens, opt-in API providers over their
//! own keys, failure semantics (never wipe), host lock and pruning.

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use chrono::Duration;
use parking_lot::Mutex;
use pill_router_acp::{
    CatalogSync, ListedModels, PollError, PollResult, PollerLoop, PollerRegistry, QuotaPoller,
    RefreshScope,
};
use pill_router_core::catalog::{DiscoveredEntry, DiscoveredSourceKind as Kind, SpeedTier};
use pill_router_core::config::AccountConfig;
use pill_router_core::routing::ModelPoolRouter;
use pill_router_core::{
    ConfigStore, Database, MasterKey, OAuthCredential, RouterConfig, SubscriptionProvider, Vault,
    system_clock,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Notify;

#[path = "../../test_log.rs"]
mod test_log;

const CODEX_TOKEN: &str = "codex-access-sentinel";
const CLAUDE_TOKEN: &str = "claude-access-sentinel";
const API_KEY: &str = "sk-sentinel-catalog-0001";

#[derive(Default)]
struct Seen {
    hits: Mutex<Vec<String>>,
    headers: Mutex<Vec<(String, String)>>,
    /// Lets one `/gated/v1/models` answer go.
    gate: Notify,
}

fn h(hm: &HeaderMap, k: &str) -> String {
    hm.get(k)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

async fn spawn(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// How long a test waits for something that takes a moment, on the slowest
/// machine.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(60);

async fn until(what: &str, done: impl Fn() -> bool) {
    let poll = async {
        while !done() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    if tokio::time::timeout(PATIENCE, poll).await.is_err() {
        panic!("never happened: {what}");
    }
}

/// Subscription backend: the Codex and Claude model lists.
async fn subscription_mock(seen: Arc<Seen>) -> String {
    let app = axum::Router::new()
        .route(
            "/backend-api/codex/models",
            get(
                |State(s): State<Arc<Seen>>,
                 Query(q): Query<HashMap<String, String>>,
                 hm: HeaderMap| async move {
                    s.hits.lock().push("codex".into());
                    s.headers
                        .lock()
                        .push(("codex-account".into(), h(&hm, "chatgpt-account-id")));
                    s.headers
                        .lock()
                        .push(("codex-auth".into(), h(&hm, "authorization")));
                    let version = q.get("client_version").cloned().unwrap_or_default();
                    s.headers
                        .lock()
                        .push(("codex-client-version".into(), version.clone()));
                    for k in ["user-agent", "openai-beta", "originator", "accept"] {
                        s.headers.lock().push((format!("codex-{k}"), h(&hm, k)));
                    }
                    if h(&hm, "authorization") != format!("Bearer {CODEX_TOKEN}")
                        || version.is_empty()
                    {
                        return (StatusCode::UNAUTHORIZED, Json(json!({})));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({"models": [
                            {"slug": "gpt-9-codex", "display_name": "GPT-9 Codex",
                             "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}, {"effort": "medium"}],
                             "default_reasoning_level": "medium",
                             "additional_speed_tiers": ["fast"],
                             "service_tiers": [{"id": "priority", "name": "Fast", "description": "1.5x speed"}],
                             "default_service_tier": "priority"},
                            {"slug": "gpt-hidden", "visibility": "hide"}
                        ]})),
                    )
                },
            ),
        )
        .route(
            "/v1/models",
            get(|State(s): State<Arc<Seen>>, hm: HeaderMap| async move {
                s.hits.lock().push("claude".into());
                s.headers
                    .lock()
                    .push(("anthropic-beta".into(), h(&hm, "anthropic-beta")));
                s.headers
                    .lock()
                    .push(("anthropic-version".into(), h(&hm, "anthropic-version")));
                s.headers
                    .lock()
                    .push(("claude-accept".into(), h(&hm, "accept")));
                if h(&hm, "authorization") != format!("Bearer {CLAUDE_TOKEN}") {
                    return (StatusCode::UNAUTHORIZED, Json(json!({})));
                }
                (
                    StatusCode::OK,
                    Json(json!({"data": [{"id": "claude-fable-9", "display_name": "Claude Fable 9"}], "has_more": false})),
                )
            }),
        )
        .with_state(seen);
    spawn(app).await
}

/// API providers: `/good/v1/models` lists models for the right key,
/// `/broken/v1/models` fails, `/quiet/v1/models` must never be asked.
async fn api_mock(seen: Arc<Seen>) -> String {
    let app = axum::Router::new()
        .route(
            "/good/v1/models",
            get(|State(s): State<Arc<Seen>>, hm: HeaderMap| async move {
                s.hits.lock().push("good".into());
                s.headers
                    .lock()
                    .push(("x-custom".into(), h(&hm, "x-custom")));
                if h(&hm, "authorization") != format!("Bearer {API_KEY}") {
                    return (StatusCode::UNAUTHORIZED, Json(json!({})));
                }
                (
                    StatusCode::OK,
                    Json(json!({"object": "list", "data": [
                        {"id": "llama-9", "object": "model"},
                        {"id": "llama-9-preview", "object": "model"}
                    ]})),
                )
            }),
        )
        .route(
            "/broken/v1/models",
            get(|State(s): State<Arc<Seen>>| async move {
                s.hits.lock().push("broken".into());
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": {"message": format!("bad key {API_KEY}")}})),
                )
            }),
        )
        .route(
            "/empty/v1/models",
            get(|State(s): State<Arc<Seen>>| async move {
                s.hits.lock().push("empty".into());
                Json(json!({"data": []}))
            }),
        )
        .route(
            "/quiet/v1/models",
            get(|State(s): State<Arc<Seen>>| async move {
                s.hits.lock().push("quiet".into());
                Json(json!({"data": [{"id": "never"}]}))
            }),
        )
        .with_state(seen);
    spawn(app).await
}

struct Env {
    db: Database,
    pool: Arc<ModelPoolRouter>,
    sync: Arc<CatalogSync>,
    cfg: ConfigStore,
    vault: Arc<Vault>,
}

fn env(sub: &str, api: &str) -> Env {
    env_with(sub, api, "", &[], &[])
}

/// [`env`] plus `extra` config, API keys for `keyed` providers and OAuth
/// credentials for `creds` accounts.
fn env_with(
    sub: &str,
    api: &str,
    extra: &str,
    keyed: &[&str],
    creds: &[(&str, SubscriptionProvider, &str)],
) -> Env {
    let mut toml = format!(
        r#"
        [pollers]
        enabled = false
        openai_base_url = "{sub}"
        anthropic_base_url = "{sub}"

        [[accounts]]
        id = "cx-1"
        provider = "codex"
        [[accounts]]
        id = "cc-1"
        provider = "claude_code"
        [[accounts]]
        id = "cx-nocred"
        provider = "codex"
        [[accounts]]
        id = "ag-1"
        provider = "antigravity"
        [[accounts]]
        id = "mu-1"
        provider = "muse"
        [[accounts]]
        id = "cc-off"
        provider = "claude_code"
        enabled = false

        [[api_providers]]
        id = "good"
        dialect = "openai_chat"
        base_url = "{api}/good/v1"
        headers = {{ "x-custom" = "on" }}
        [api_providers.discovery]
        enabled = true
        exclude = ["*-preview"]

        [[api_providers]]
        id = "broken"
        dialect = "openai_chat"
        base_url = "{api}/broken/v1"
        [api_providers.discovery]
        enabled = true

        [[api_providers]]
        id = "empty"
        dialect = "openai_chat"
        base_url = "{api}/empty/v1"
        [api_providers.discovery]
        enabled = true

        [[api_providers]]
        id = "nokey"
        dialect = "openai_chat"
        base_url = "{api}/good/v1"
        [api_providers.discovery]
        enabled = true

        [[api_providers]]
        id = "quiet"
        dialect = "openai_chat"
        base_url = "{api}/quiet/v1"
        "#
    );
    toml.push_str(extra);
    let cfg = RouterConfig::parse(&toml).unwrap();
    let config = ConfigStore::new(cfg, None).unwrap();
    let db = Database::open_in_memory().unwrap();
    let vault = Arc::new(Vault::new(MasterKey::generate()));
    let pool = Arc::new(ModelPoolRouter::new(system_clock()));
    for &(id, provider, token) in [
        ("cx-1", SubscriptionProvider::Codex, CODEX_TOKEN),
        ("cc-1", SubscriptionProvider::ClaudeCode, CLAUDE_TOKEN),
    ]
    .iter()
    .chain(creds)
    {
        db.upsert_account(id, provider, id, "active").unwrap();
        let cred = OAuthCredential {
            access_token: token.into(),
            account_ref: Some("acct-ref-sentinel".into()),
            ..Default::default()
        };
        db.set_account_credential(&vault, id, &cred.to_secret(), None)
            .unwrap();
    }
    for p in ["good", "broken", "empty", "quiet"].iter().chain(keyed) {
        db.add_api_provider_key(&vault, p, &API_KEY.into()).unwrap();
    }
    let poller = Arc::new(PollerLoop::new(
        config.clone(),
        pool.clone(),
        db.clone(),
        vault.clone(),
        PollerRegistry::new(),
    ));
    let sync = Arc::new(CatalogSync::new(
        config.clone(),
        db.clone(),
        pool.clone(),
        vault.clone(),
        poller,
    ));
    Env {
        db,
        pool,
        sync,
        cfg: config,
        vault,
    }
}

fn err_for<'a>(v: &'a Value, id: &str) -> Option<&'a Value> {
    v["errors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["source_id"] == id)
}

#[tokio::test]
async fn refresh_lists_every_source_and_never_wipes_on_failure() {
    let seen = Arc::new(Seen::default());
    let sub = subscription_mock(seen.clone()).await;
    let api = api_mock(seen.clone()).await;
    let e = env(&sub, &api);
    let cat = e.pool.catalog();
    let now = e.pool.now();

    // Earlier rows: `gpt-old` is no longer listed by cx-1; `broken` listed
    // `broken-9` before it started failing.
    cat.replace_discovery(
        &e.db,
        Kind::Subscription,
        "cx-1",
        vec![DiscoveredEntry::new("gpt-old")],
        now,
    )
    .unwrap();
    cat.replace_discovery(
        &e.db,
        Kind::ApiProvider,
        "broken",
        vec![DiscoveredEntry::new("broken-9")],
        now,
    )
    .unwrap();
    // A stale row of a source that is never asked gets pruned.
    cat.replace_discovery(
        &e.db,
        Kind::ApiProvider,
        "quiet",
        vec![DiscoveredEntry::new("ancient")],
        now - Duration::days(30),
    )
    .unwrap();

    let summary = e.sync.refresh(&RefreshScope::default()).await.unwrap();
    let v = serde_json::to_value(&summary).unwrap();
    let text = v.to_string();
    for secret in [CODEX_TOKEN, CLAUDE_TOKEN, API_KEY, "127.0.0.1"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    assert_eq!(v["enabled"], true);
    let refreshed: Vec<(String, String, u64)> = v["refreshed_sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["source_kind"].as_str().unwrap().to_string(),
                r["source_id"].as_str().unwrap().to_string(),
                r["models"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        refreshed,
        vec![
            ("subscription".into(), "cc-1".into(), 1),
            ("subscription".into(), "cx-1".into(), 1),
            ("api_provider".into(), "good".into(), 2),
        ]
    );
    assert_eq!(v["discovered_models"], 4);
    assert!(v["pruned"].as_u64().unwrap() >= 1, "{v}");
    assert!(v["last_refresh_at"].is_string());
    // Failures, each with a plain message and no secrets.
    assert!(
        err_for(&v, "broken").unwrap()["message"]
            .as_str()
            .unwrap()
            .contains("HTTP 500")
    );
    assert_eq!(
        err_for(&v, "empty").unwrap()["message"],
        "listed no usable models"
    );
    // No stored key: asked with its custom headers only, and the mock
    // refuses it.
    assert_eq!(
        err_for(&v, "nokey").unwrap()["message"],
        "credential was rejected"
    );
    assert_eq!(
        err_for(&v, "cx-nocred").unwrap()["message"],
        "account needs to sign in"
    );
    // Disabled accounts and providers without discovery are never asked.
    assert!(err_for(&v, "cc-off").is_none() && err_for(&v, "quiet").is_none());
    assert!(!seen.hits.lock().iter().any(|h| h == "quiet"));
    // ACP-only providers are passive.
    let passive: Vec<&str> = v["passive_sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["source_id"].as_str().unwrap())
        .collect();
    assert_eq!(passive, vec!["ag-1", "mu-1"]);

    // Headers: OAuth tokens and keys went to the right upstreams.
    let headers = seen.headers.lock().clone();
    assert!(headers.contains(&("codex-account".into(), "acct-ref-sentinel".into())));
    assert!(headers.contains(&("anthropic-beta".into(), "oauth-2025-04-20".into())));
    assert!(headers.contains(&("anthropic-version".into(), "2023-06-01".into())));
    assert!(headers.contains(&("claude-accept".into(), "application/json".into())));
    assert!(headers.contains(&("x-custom".into(), "on".into())));
    // The Codex list is asked as the current Codex CLI, so it shows every
    // model that CLI would.
    for (k, v) in [
        ("codex-client-version", "0.179.0"),
        ("codex-user-agent", "codex_cli_rs/0.179.0"),
        ("codex-openai-beta", "codex-1"),
        ("codex-originator", "codex_cli_rs"),
        ("codex-accept", "application/json"),
    ] {
        assert!(headers.contains(&(k.into(), v.into())), "{k}: {headers:?}");
    }

    // What routes now.
    let cfg = e.cfg.current();
    let rows = e.db.list_discovered_models().unwrap();
    let ids: Vec<String> = rows
        .iter()
        .map(|r| format!("{}:{}", r.source_id, r.model_id))
        .collect();
    assert!(ids.contains(&"cx-1:gpt-9-codex".to_string()), "{ids:?}");
    assert!(
        !ids.contains(&"cx-1:gpt-old".to_string()),
        "replaced: {ids:?}"
    );
    assert!(!ids.iter().any(|i| i.ends_with(":gpt-hidden")));
    assert!(
        ids.contains(&"broken:broken-9".to_string()),
        "kept on failure"
    );
    assert!(!ids.contains(&"quiet:ancient".to_string()), "pruned");
    let codex = rows.iter().find(|r| r.model_id == "gpt-9-codex").unwrap();
    assert_eq!(codex.efforts, vec!["low", "medium", "high"]);
    assert_eq!(codex.default_effort.as_deref(), Some("medium"));
    assert_eq!(codex.display_name.as_deref(), Some("GPT-9 Codex"));
    // Speed tiers survive storage with the upstream's own wire values.
    assert_eq!(
        codex.speeds,
        vec![
            SpeedTier::new("standard", "default"),
            SpeedTier::new("fast", "priority"),
        ]
    );
    assert_eq!(codex.default_speed.as_deref(), Some("fast"));
    assert!(e.pool.resolve_listed_route(&cfg, "gpt-9-codex").is_some());
    assert!(
        e.pool
            .resolve_listed_route(&cfg, "claude-fable-9")
            .is_some()
    );
    assert!(e.pool.resolve_listed_route(&cfg, "llama-9").is_some());
    // Stored, but filtered live by the provider's `exclude`.
    assert!(
        e.pool
            .resolve_listed_route(&cfg, "llama-9-preview")
            .is_none()
    );
    assert_eq!(e.sync.last_refresh_at(), summary.last_refresh_at);
}

#[tokio::test]
async fn codex_client_version_override_reaches_the_query_and_user_agent() {
    let seen = Arc::new(Seen::default());
    let sub = subscription_mock(seen.clone()).await;
    let api = api_mock(seen.clone()).await;
    let e = env(&sub, &api);
    e.cfg
        .update(|c| {
            c.pollers.codex_client_version = Some(" 0.180.1-beta.2 ".into());
            Ok(())
        })
        .unwrap();
    // A version that is not query- and header-safe never reaches the config.
    assert!(
        e.cfg
            .update(|c| {
                c.pollers.codex_client_version = Some("1&x=y".into());
                Ok(())
            })
            .is_err()
    );
    let codex = RefreshScope {
        source_kind: Some(Kind::Subscription),
        source_id: Some("cx-1".into()),
    };
    e.sync.refresh(&codex).await.unwrap();
    let headers = seen.headers.lock().clone();
    for (k, v) in [
        ("codex-client-version", "0.180.1-beta.2"),
        ("codex-user-agent", "codex_cli_rs/0.180.1-beta.2"),
        ("codex-account", "acct-ref-sentinel"),
    ] {
        assert!(headers.contains(&(k.into(), v.into())), "{k}: {headers:?}");
    }
    assert!(
        !headers
            .iter()
            .any(|(k, v)| k == "codex-client-version" && v == "0.179.0"),
        "{headers:?}"
    );
}

#[tokio::test]
async fn scoped_refresh_asks_one_source_and_rejects_unknown_ones() {
    let seen = Arc::new(Seen::default());
    let sub = subscription_mock(seen.clone()).await;
    let api = api_mock(seen.clone()).await;
    let e = env(&sub, &api);

    let one = RefreshScope {
        source_kind: Some(Kind::ApiProvider),
        source_id: Some("good".into()),
    };
    let s = e.sync.refresh(&one).await.unwrap();
    assert_eq!(s.refreshed_sources.len(), 1);
    assert!(s.errors.is_empty() && s.passive_sources.is_empty());
    assert_eq!(seen.hits.lock().clone(), vec!["good".to_string()]);

    let kind = RefreshScope {
        source_kind: Some(Kind::Subscription),
        source_id: None,
    };
    let s = e.sync.refresh(&kind).await.unwrap();
    assert_eq!(s.refreshed_sources.len(), 2, "{s:?}");
    assert!(s.errors.iter().all(|e| e.source_kind == Kind::Subscription));

    for bad in ["nope", "quiet"] {
        let scope = RefreshScope {
            source_kind: None,
            source_id: Some(bad.into()),
        };
        assert!(e.sync.refresh(&scope).await.is_err(), "{bad}");
    }
    // The wrong kind for an id is unknown too.
    let wrong = RefreshScope {
        source_kind: Some(Kind::ApiProvider),
        source_id: Some("cx-1".into()),
    };
    assert!(e.sync.refresh(&wrong).await.is_err());
}

#[tokio::test]
async fn catalog_switch_off_skips_the_pass() {
    let seen = Arc::new(Seen::default());
    let sub = subscription_mock(seen.clone()).await;
    let api = api_mock(seen.clone()).await;
    let e = env(&sub, &api);
    e.cfg
        .update(|c| {
            c.catalog.enabled = false;
            Ok(())
        })
        .unwrap();
    let s = e.sync.refresh(&RefreshScope::default()).await.unwrap();
    assert!(!s.enabled);
    assert!(s.refreshed_sources.is_empty() && s.errors.is_empty());
    assert!(seen.hits.lock().is_empty());
}

#[tokio::test]
async fn a_hanging_source_times_out_without_blocking_the_rest() {
    let seen = Arc::new(Seen::default());
    let api = api_mock(seen.clone()).await;
    // A server that accepts connections and never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hang = format!("http://{}", listener.local_addr().unwrap());
    let held = Arc::new(Mutex::new(Vec::new()));
    let hanging = held.clone();
    tokio::spawn(async move {
        loop {
            if let Ok((s, _)) = listener.accept().await {
                hanging.lock().push(s);
            }
        }
    });
    let e = env(&hang, &api);
    e.sync.set_source_timeout(PATIENCE);
    let started = tokio::time::Instant::now();
    let sync = e.sync.clone();
    let pass = tokio::spawn(async move { sync.refresh(&RefreshScope::default()).await });
    until("the others are listed while two hang", || {
        let rows = e.db.list_discovered_models().unwrap();
        held.lock().len() == 2 && rows.iter().any(|r| r.source_id == "good")
    })
    .await;
    assert!(!pass.is_finished());
    // Skip the rest of the wait. `broken`, `empty` and `nokey` may still be
    // asked. That is safe: their mock runs on this runtime, whose clock never
    // jumps while a reply is ready to be read, and nothing below is about them.
    tokio::time::pause();
    let pass = tokio::time::timeout(PATIENCE * 2, pass).await;
    let s = pass.expect("a source has no time limit").unwrap().unwrap();
    assert!(started.elapsed() < PATIENCE * 2, "one after the other");
    let msgs: Vec<_> = s
        .errors
        .iter()
        .filter(|e| e.source_id == "cx-1" || e.source_id == "cc-1")
        .map(|e| e.message.clone())
        .collect();
    assert_eq!(msgs.len(), 2, "{s:?}");
    assert!(msgs.iter().all(|m| m.contains("timed out")), "{msgs:?}");
    assert!(s.refreshed_sources.iter().any(|r| r.source_id == "good"));
}

/// Header pins, redirects and garbage lists: `/gem/v1beta/models`
/// (Gemini), `/anth/v1/models` (Anthropic), `/custom/v1/models` (custom
/// `Authorization` only), `/redirect/v1/models` (302 to `catch`),
/// `/garbage/v1/models` (only invalid ids).
async fn header_mock(seen: Arc<Seen>, catch: String) -> String {
    fn all(hm: &HeaderMap, k: &str) -> String {
        hm.get_all(k)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join("|")
    }
    let app = axum::Router::new()
        .route(
            "/gem/v1beta/models",
            get(
                |State(s): State<Arc<Seen>>,
                 axum::extract::RawQuery(q): axum::extract::RawQuery,
                 hm: HeaderMap| async move {
                    let mut seen = s.headers.lock();
                    seen.push(("gem-key".into(), all(&hm, "x-goog-api-key")));
                    seen.push(("gem-auth".into(), all(&hm, "authorization")));
                    seen.push(("gem-query".into(), q.unwrap_or_default()));
                    Json(json!({"models": [
                        {"name": "models/gemini-9-pro", "displayName": "Gemini 9 Pro",
                         "supportedGenerationMethods": ["generateContent"]}
                    ]}))
                },
            ),
        )
        .route(
            "/anth/v1/models",
            get(|State(s): State<Arc<Seen>>, hm: HeaderMap| async move {
                let mut seen = s.headers.lock();
                seen.push(("anth-key".into(), all(&hm, "x-api-key")));
                seen.push(("anth-version".into(), all(&hm, "anthropic-version")));
                seen.push(("anth-auth".into(), all(&hm, "authorization")));
                Json(json!({"data": [{"id": "claude-api-9", "display_name": "Claude API 9"}]}))
            }),
        )
        .route(
            "/custom/v1/models",
            get(|State(s): State<Arc<Seen>>, hm: HeaderMap| async move {
                let auth = all(&hm, "authorization");
                s.headers.lock().push(("custom-auth".into(), auth.clone()));
                if auth != "Token custom-sentinel" {
                    return (StatusCode::UNAUTHORIZED, Json(json!({})));
                }
                (StatusCode::OK, Json(json!({"data": [{"id": "custom-9"}]})))
            }),
        )
        .route(
            "/redirect/v1/models",
            get(move || {
                let to = format!("{catch}/catch/v1/models");
                async move { (StatusCode::FOUND, [(axum::http::header::LOCATION, to)]) }
            }),
        )
        .route(
            "/garbage/v1/models",
            get(|| async {
                Json(json!({"data": [{"id": "bad id"}, {"id": "../etc"}, {"id": ""}]}))
            }),
        )
        .with_state(seen);
    spawn(app).await
}

/// Where the redirect points: must never be reached.
async fn catch_mock(seen: Arc<Seen>) -> String {
    let app = axum::Router::new()
        .route(
            "/catch/v1/models",
            get(|State(s): State<Arc<Seen>>| async move {
                s.hits.lock().push("catch".into());
                Json(json!({"data": [{"id": "stolen"}]}))
            }),
        )
        .with_state(seen);
    spawn(app).await
}

#[tokio::test]
async fn api_lists_use_the_data_plane_headers_and_never_follow_redirects() {
    let seen = Arc::new(Seen::default());
    let sub = subscription_mock(seen.clone()).await;
    let api = api_mock(seen.clone()).await;
    let catch = catch_mock(seen.clone()).await;
    let hdr = header_mock(seen.clone(), catch).await;
    let extra = format!(
        r#"
        [[api_providers]]
        id = "gem"
        dialect = "gemini_native"
        base_url = "{hdr}/gem"
        [api_providers.discovery]
        enabled = true

        [[api_providers]]
        id = "anth"
        dialect = "anthropic_messages"
        base_url = "{hdr}/anth"
        headers = {{ "Anthropic-Version" = "2099-01-01" }}
        [api_providers.discovery]
        enabled = true

        [[api_providers]]
        id = "custom"
        dialect = "openai_chat"
        base_url = "{hdr}/custom/v1"
        headers = {{ "Authorization" = "Token custom-sentinel" }}
        [api_providers.discovery]
        enabled = true

        [[api_providers]]
        id = "custom-keyed"
        dialect = "openai_chat"
        base_url = "{hdr}/custom/v1"
        headers = {{ "authorization" = "Token custom-sentinel" }}
        [api_providers.discovery]
        enabled = true

        [[api_providers]]
        id = "redirect"
        dialect = "openai_chat"
        base_url = "{hdr}/redirect/v1"
        [api_providers.discovery]
        enabled = true

        [[api_providers]]
        id = "garbage"
        dialect = "openai_chat"
        base_url = "{hdr}/garbage/v1"
        [api_providers.discovery]
        enabled = true
        "#
    );
    let e = env_with(
        &sub,
        &api,
        &extra,
        &["gem", "anth", "custom-keyed", "redirect", "garbage"],
        &[],
    );
    let cat = e.pool.catalog();
    // `garbage` listed a real model before; an all-invalid answer keeps it.
    cat.replace_discovery(
        &e.db,
        Kind::ApiProvider,
        "garbage",
        vec![DiscoveredEntry::new("keep-9")],
        e.pool.now(),
    )
    .unwrap();

    let s = e.sync.refresh(&RefreshScope::default()).await.unwrap();
    let v = serde_json::to_value(&s).unwrap();
    for id in ["gem", "anth", "custom", "custom-keyed"] {
        assert!(
            s.refreshed_sources.iter().any(|r| r.source_id == id),
            "{id}: {v}"
        );
    }
    let headers = seen.headers.lock().clone();
    let got = |k: &str| -> Vec<String> {
        headers
            .iter()
            .filter(|(hk, _)| hk == k)
            .map(|(_, v)| v.clone())
            .collect()
    };
    // Gemini: the key only in `x-goog-api-key`, never in the query.
    assert_eq!(got("gem-key"), vec![API_KEY.to_string()]);
    assert_eq!(got("gem-auth"), vec![String::new()]);
    let q = &got("gem-query")[0];
    assert!(
        q.contains("pageSize=1000") && !q.contains(API_KEY) && !q.contains("key="),
        "{q}"
    );
    // Anthropic: `x-api-key`, and a pinned `anthropic-version` replaces the
    // default instead of riding along with it.
    assert_eq!(got("anth-key"), vec![API_KEY.to_string()]);
    assert_eq!(got("anth-version"), vec!["2099-01-01".to_string()]);
    assert_eq!(got("anth-auth"), vec![String::new()]);
    // A custom Authorization works with no stored key, and replaces the
    // key's bearer when there is one: exactly one header both times.
    assert_eq!(
        got("custom-auth"),
        vec!["Token custom-sentinel".to_string(); 2]
    );
    // A redirect is an error; its target is never asked.
    assert_eq!(
        err_for(&v, "redirect").unwrap()["message"],
        "upstream returned HTTP 302"
    );
    assert!(!seen.hits.lock().iter().any(|h| h == "catch"));
    // An all-invalid list is not a listing: earlier rows stay.
    assert_eq!(
        err_for(&v, "garbage").unwrap()["message"],
        "listed no usable models"
    );
    let rows = e.db.list_discovered_models().unwrap();
    assert!(
        rows.iter()
            .any(|r| r.source_id == "garbage" && r.model_id == "keep-9")
    );
    assert!(!rows.iter().any(|r| r.model_id == "stolen"));
    assert!(!v.to_string().contains(API_KEY));
}

#[tokio::test]
async fn a_rejected_oauth_token_is_a_plain_error_and_never_refreshed() {
    let seen = Arc::new(Seen::default());
    let sub = subscription_mock(seen.clone()).await;
    let api = api_mock(seen.clone()).await;
    let extra = r#"
        [[accounts]]
        id = "cx-bad"
        provider = "codex"
        "#;
    let e = env_with(
        &sub,
        &api,
        extra,
        &[],
        &[(
            "cx-bad",
            SubscriptionProvider::Codex,
            "codex-wrong-sentinel",
        )],
    );
    let before =
        e.db.account_credential_secret(&e.vault, "cx-bad")
            .unwrap()
            .unwrap();
    let scope = RefreshScope {
        source_kind: Some(Kind::Subscription),
        source_id: Some("cx-bad".into()),
    };
    let s = e.sync.refresh(&scope).await.unwrap();
    assert_eq!(s.errors.len(), 1, "{s:?}");
    assert_eq!(s.errors[0].message, "credential was rejected");
    // Asked once, with no retry on a refreshed token.
    let asked = seen
        .headers
        .lock()
        .iter()
        .filter(|(k, _)| k == "codex-auth")
        .count();
    assert_eq!(asked, 1);
    let after =
        e.db.account_credential_secret(&e.vault, "cx-bad")
            .unwrap()
            .unwrap();
    assert_eq!(before.expose(), after.expose(), "credential untouched");
}

#[tokio::test]
async fn passive_capture_never_erases_polled_efforts_and_polls_keep_passive_ids() {
    let seen = Arc::new(Seen::default());
    let sub = subscription_mock(seen.clone()).await;
    let api = api_mock(seen.clone()).await;
    let e = env(&sub, &api);
    let cat = e.pool.catalog();
    let codex = RefreshScope {
        source_kind: Some(Kind::Subscription),
        source_id: Some("cx-1".into()),
    };
    e.sync.refresh(&codex).await.unwrap();
    let want = (
        vec!["low".to_string(), "medium".into(), "high".into()],
        Some("medium".to_string()),
    );
    let cfg = e.cfg.current();
    assert_eq!(
        cat.discovered_efforts(&cfg, &["gpt-9-codex"], e.pool.now()),
        want
    );
    // The harness offers the model as `<model>/<effort>` ids (no default,
    // no name) plus an id the poll never lists.
    let offered = pill_router_acp::catalog_sync::parse_session_models(&json!({
        "sessionId": "s",
        "models": {"availableModels": [
            {"modelId": "gpt-9-codex/low"},
            {"modelId": "gpt-9-codex/high"},
            {"modelId": "gpt-9-codex-harness-only", "name": "Harness Only"}
        ]}
    }));
    cat.upsert_discovery(&e.db, Kind::Subscription, "cx-1", offered, e.pool.now())
        .unwrap();
    assert_eq!(
        cat.discovered_efforts(&cfg, &["gpt-9-codex"], e.pool.now()),
        want,
        "capture erased the polled default"
    );
    // The next poll does not list the harness-only id; it keeps routing.
    e.sync.refresh(&codex).await.unwrap();
    assert!(
        e.pool
            .resolve_listed_route(&cfg, "gpt-9-codex-harness-only")
            .is_some()
    );
    let polled =
        e.db.list_discovered_models()
            .unwrap()
            .into_iter()
            .find(|r| {
                r.model_id == "gpt-9-codex"
                    && r.origin == pill_router_core::catalog::DiscoveredOrigin::Poll
            })
            .unwrap();
    assert_eq!(polled.display_name.as_deref(), Some("GPT-9 Codex"));
    assert_eq!(polled.default_effort.as_deref(), Some("medium"));
}

#[test]
fn openai_lists_read_flat_effort_fields_after_the_reasoning_ones() {
    use pill_router_acp::catalog_sync::parse_openai_models;
    let o = parse_openai_models(&json!({"object": "list", "data": [
        // Flat fields, with junk, repeats and mixed case.
        {"id": "flat-1", "supported_efforts": ["MAX", "none", "high", "bad effort!", "low", "high", "xhigh"],
         "default_effort": "High"},
        {"id": "flat-2", "efforts": [{"effort": "medium"}, "low"], "default_effort": "turbo mode"},
        // The reasoning-named fields win over the flat ones.
        {"id": "both", "supported_reasoning_levels": ["low", "high"], "supported_efforts": ["max"],
         "default_reasoning_level": "low", "default_effort": "max"},
        {"id": "both-2", "reasoning_efforts": ["medium"], "efforts": ["max"],
         "default_reasoning_effort": "medium", "default_effort": "max"},
        // A default outside the list is dropped.
        {"id": "outside", "efforts": ["low", "high"], "default_effort": "max"},
        // Null fields fall through to the next key.
        {"id": "nulls", "supported_reasoning_levels": null, "supported_efforts": ["low"],
         "default_reasoning_level": null, "default_effort": "low"},
        {"id": "plain"}
    ]}));
    let get = |id: &str| o.iter().find(|e| e.model_id == id).unwrap().clone();
    assert_eq!(
        get("flat-1").efforts,
        vec!["none", "low", "high", "xhigh", "max"]
    );
    assert_eq!(get("flat-1").default_effort.as_deref(), Some("high"));
    assert_eq!(get("flat-2").efforts, vec!["low", "medium"]);
    assert_eq!(get("flat-2").default_effort, None);
    assert_eq!(get("both").efforts, vec!["low", "high"]);
    assert_eq!(get("both").default_effort.as_deref(), Some("low"));
    assert_eq!(get("both-2").efforts, vec!["medium"]);
    assert_eq!(get("both-2").default_effort.as_deref(), Some("medium"));
    assert_eq!(get("outside").efforts, vec!["low", "high"]);
    assert_eq!(get("outside").default_effort, None);
    assert_eq!(get("nulls").efforts, vec!["low"]);
    assert_eq!(get("nulls").default_effort.as_deref(), Some("low"));
    assert!(get("plain").efforts.is_empty());
    assert_eq!(get("plain").default_effort, None);
}

/// Model list preview upstream: `/or/v1/models` (an OpenRouter-style list,
/// unsorted, with repeats and blank ids), `/or2/v1/models` (another list),
/// `/gated/v1/models` (answers once [`Seen::gate`] opens), `/slow/v1/models`
/// (answers after 5s).
async fn preview_mock(seen: Arc<Seen>) -> String {
    let app = axum::Router::new()
        .route(
            "/or/v1/models",
            get(|State(s): State<Arc<Seen>>, hm: HeaderMap| async move {
                s.hits.lock().push("or".into());
                if h(&hm, "authorization") != format!("Bearer {API_KEY}") {
                    return (StatusCode::UNAUTHORIZED, Json(json!({})));
                }
                (
                    StatusCode::OK,
                    Json(json!({"data": [
                        {"id": "qwen/qwen-9-coder", "name": "Qwen 9 Coder"},
                        {"id": "deepseek/deepseek-v4.1-flash-1214", "name": "DeepSeek V4.1 Flash"},
                        {"id": "  anthropic/claude-opus-5.5  ", "name": "Claude Opus 5.5"},
                        {"id": "deepseek/deepseek-v4.1-flash-1214", "name": "Repeat"},
                        {"id": "   "},
                        {"id": "google/gemini-9-flash-image", "name": "google/gemini-9-flash-image"},
                        {"id": "openai/o9", "reasoning_efforts": ["high", "low"], "default_reasoning_effort": "low"}
                    ]})),
                )
            }),
        )
        .route(
            "/or2/v1/models",
            get(|State(s): State<Arc<Seen>>| async move {
                s.hits.lock().push("or2".into());
                Json(json!({"data": [{"id": "moved/model-1"}]}))
            }),
        )
        .route(
            "/many/v1/models",
            get(|State(s): State<Arc<Seen>>| async move {
                s.hits.lock().push("many".into());
                Json(json!({"data": [{"id": "only-model"}]}))
            }),
        )
        .route(
            "/gated/v1/models",
            get(|State(s): State<Arc<Seen>>| async move {
                s.hits.lock().push("gated".into());
                s.gate.notified().await;
                Json(json!({"data": [{"id": "gated-model"}]}))
            }),
        )
        .route(
            "/slow/v1/models",
            get(|State(s): State<Arc<Seen>>| async move {
                s.hits.lock().push("slow".into());
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Json(json!({"data": [{"id": "late"}]}))
            }),
        )
        .with_state(seen);
    spawn(app).await
}

fn preview_extra(preview: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "or"
        dialect = "openai_chat"
        base_url = "{preview}/or/v1"

        [[api_providers]]
        id = "slow"
        dialect = "openai_chat"
        base_url = "{preview}/slow/v1"
        "#
    )
}

fn hits_of(seen: &Seen, id: &str) -> usize {
    seen.hits.lock().iter().filter(|h| *h == id).count()
}

#[tokio::test]
async fn preview_lists_one_provider_with_discovery_and_catalog_off_and_records_nothing() {
    let seen = Arc::new(Seen::default());
    let sub = subscription_mock(seen.clone()).await;
    let api = api_mock(seen.clone()).await;
    let preview = preview_mock(seen.clone()).await;
    let e = env_with(&sub, &api, &preview_extra(&preview), &["or"], &[]);
    e.cfg
        .update(|c| {
            c.catalog.enabled = false;
            Ok(())
        })
        .unwrap();
    assert!(
        !e.cfg
            .current()
            .api_provider("or")
            .unwrap()
            .discovery
            .enabled
    );

    let p = e.sync.preview_api_models("or", false).await.unwrap();
    let ids: Vec<&str> = p.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "anthropic/claude-opus-5.5",
            "deepseek/deepseek-v4.1-flash-1214",
            "google/gemini-9-flash-image",
            "openai/o9",
            "qwen/qwen-9-coder",
        ],
        "trimmed, each id once, sorted"
    );
    assert_eq!(p.provider_id, "or");
    assert!(!p.cached && !p.truncated);
    let ds = &p.models[1];
    assert_eq!(
        ds.display_name.as_deref(),
        Some("DeepSeek V4.1 Flash"),
        "first wins"
    );
    assert!(p.models[2].image_generation);
    assert_eq!(
        p.models[2].display_name, None,
        "a name equal to the id is dropped"
    );
    assert_eq!(p.models[3].efforts, vec!["low", "high"]);
    assert_eq!(p.models[3].default_effort.as_deref(), Some("low"));
    let v = serde_json::to_value(&p).unwrap();
    assert!(v["models"][0].get("efforts").is_none(), "{v}");
    assert!(v.get("truncated").is_none(), "{v}");
    assert!(!v.to_string().contains(API_KEY));

    // Reused within the TTL; `refresh` asks again.
    let again = e.sync.preview_api_models("or", false).await.unwrap();
    assert!(again.cached);
    assert_eq!(again.models, p.models);
    assert_eq!(hits_of(&seen, "or"), 1);
    let fresh = e.sync.preview_api_models("or", true).await.unwrap();
    assert!(!fresh.cached);
    assert_eq!(hits_of(&seen, "or"), 2);

    // A provider whose discovery is off and that is never polled can be
    // previewed too, with its full list (discovery filters do not apply).
    let quiet = e.sync.preview_api_models("quiet", false).await.unwrap();
    assert_eq!(quiet.models[0].id, "never");
    let good = e.sync.preview_api_models("good", false).await.unwrap();
    let good_ids: Vec<&str> = good.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(good_ids, vec!["llama-9", "llama-9-preview"]);

    // Nothing reached the catalog, in memory or stored.
    assert_eq!(e.pool.catalog().discovered_model_count(), 0);
    assert!(e.db.list_discovered_models().unwrap().is_empty());
}

#[tokio::test]
async fn preview_cache_misses_after_an_edit_or_invalidation() {
    let seen = Arc::new(Seen::default());
    let sub = subscription_mock(seen.clone()).await;
    let api = api_mock(seen.clone()).await;
    let preview = preview_mock(seen.clone()).await;
    let e = env_with(&sub, &api, &preview_extra(&preview), &["or"], &[]);

    e.sync.preview_api_models("or", false).await.unwrap();
    assert!(e.sync.preview_api_models("or", false).await.unwrap().cached);
    e.sync.invalidate_api_preview("or");
    assert!(!e.sync.preview_api_models("or", false).await.unwrap().cached);
    assert_eq!(hits_of(&seen, "or"), 2);

    // A new base URL misses the cache even before any invalidation.
    let moved = format!("{preview}/or2/v1");
    e.cfg
        .update(|c| {
            c.api_providers
                .iter_mut()
                .find(|p| p.id == "or")
                .unwrap()
                .base_url = moved.clone();
            Ok(())
        })
        .unwrap();
    let p = e.sync.preview_api_models("or", false).await.unwrap();
    assert!(!p.cached);
    assert_eq!(p.models[0].id, "moved/model-1");
    assert_eq!(hits_of(&seen, "or2"), 1);
}

#[tokio::test]
async fn preview_errors_are_plain_redacted_and_never_cached() {
    let seen = Arc::new(Seen::default());
    let sub = subscription_mock(seen.clone()).await;
    let api = api_mock(seen.clone()).await;
    let preview = preview_mock(seen.clone()).await;
    let e = env_with(&sub, &api, &preview_extra(&preview), &["or", "slow"], &[]);

    assert_eq!(
        e.sync.preview_api_models("nope", false).await.unwrap_err(),
        pill_router_acp::PreviewError::UnknownProvider("nope".into())
    );

    // The upstream body echoes the key: only the status comes back.
    for _ in 0..2 {
        let err = e
            .sync
            .preview_api_models("broken", false)
            .await
            .unwrap_err();
        let pill_router_acp::PreviewError::Upstream(m) = err else {
            panic!("{err:?}")
        };
        assert_eq!(m, "upstream returned HTTP 500");
        assert!(!m.contains(API_KEY));
    }
    assert_eq!(hits_of(&seen, "broken"), 2, "a failure is never cached");

    // `nokey` lists `/good` with no key: the upstream rejects it.
    let err = e.sync.preview_api_models("nokey", false).await.unwrap_err();
    assert_eq!(
        err,
        pill_router_acp::PreviewError::Upstream("credential was rejected".into())
    );

    e.sync
        .set_source_timeout(std::time::Duration::from_millis(300));
    let started = std::time::Instant::now();
    let err = e.sync.preview_api_models("slow", false).await.unwrap_err();
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    assert!(err.to_string().contains("timed out"), "{err}");
}

#[tokio::test]
async fn preview_never_waits_for_a_running_pass() {
    let seen = Arc::new(Seen::default());
    let api = api_mock(seen.clone()).await;
    // Subscription sources that accept connections and answer nothing until
    // they are released: the pass holds its lock for as long.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hang = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (on_asked, on_release) = (asked.clone(), release.clone());
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            tokio::select! {
                Ok((s, _)) = listener.accept() => {
                    held.push(s);
                    on_asked.notify_one();
                }
                _ = on_release.notified() => break,
            }
        }
    });
    let e = env(&hang, &api);
    e.sync.set_source_timeout(PATIENCE);
    let sync = e.sync.clone();
    let pass = tokio::spawn(async move { sync.refresh(&RefreshScope::default()).await });
    tokio::time::timeout(PATIENCE, asked.notified())
        .await
        .expect("the pass never started");
    let preview = e.sync.preview_api_models("good", false);
    let p = tokio::time::timeout(PATIENCE / 2, preview)
        .await
        .expect("the preview waited for the pass")
        .unwrap();
    assert_eq!(p.models.len(), 2);
    assert!(!pass.is_finished(), "the pass is still running");
    release.notify_one();
    pass.await.unwrap().unwrap();
}

#[tokio::test]
async fn preview_cache_keeps_at_most_its_limit_and_drops_the_oldest() {
    let seen = Arc::new(Seen::default());
    let sub = subscription_mock(seen.clone()).await;
    let api = api_mock(seen.clone()).await;
    let preview = preview_mock(seen.clone()).await;
    let n = pill_router_acp::catalog_sync::PREVIEW_CACHE_MAX + 1;
    let extra: String = (0..n)
        .map(|i| {
            format!(
                "\n[[api_providers]]\nid = \"many-{i:03}\"\ndialect = \"openai_chat\"\nbase_url = \"{preview}/many/v1\"\n"
            )
        })
        .collect();
    let e = env_with(&sub, &api, &extra, &[], &[]);
    for i in 0..n {
        let p = e
            .sync
            .preview_api_models(&format!("many-{i:03}"), false)
            .await
            .unwrap();
        assert!(!p.cached);
    }
    assert_eq!(hits_of(&seen, "many"), n);
    // The newest is still kept; the oldest made room for it.
    let last = format!("many-{:03}", n - 1);
    assert!(
        e.sync
            .preview_api_models(&last, false)
            .await
            .unwrap()
            .cached
    );
    assert_eq!(hits_of(&seen, "many"), n);
    assert!(
        !e.sync
            .preview_api_models("many-000", false)
            .await
            .unwrap()
            .cached
    );
    assert_eq!(hits_of(&seen, "many"), n + 1);
}

#[tokio::test]
async fn a_list_asked_before_an_invalidation_is_never_stored() {
    let seen = Arc::new(Seen::default());
    let sub = subscription_mock(seen.clone()).await;
    let api = api_mock(seen.clone()).await;
    let preview = preview_mock(seen.clone()).await;
    let extra = format!(
        "\n[[api_providers]]\nid = \"gated\"\ndialect = \"openai_chat\"\nbase_url = \"{preview}/gated/v1\"\n"
    );
    let e = env_with(&sub, &api, &extra, &[], &[]);
    let sync = e.sync.clone();
    let asked = tokio::spawn(async move { sync.preview_api_models("gated", false).await });
    // The provider changes while its list is on the way.
    until("the provider is asked", || hits_of(&seen, "gated") > 0).await;
    assert_eq!(hits_of(&seen, "gated"), 1);
    e.sync.invalidate_api_preview("gated");
    seen.gate.notify_one();
    let first = asked.await.unwrap().unwrap();
    assert!(!first.cached);
    assert_eq!(
        first.models[0].id, "gated-model",
        "the caller still gets its answer"
    );
    // ...but it was not kept: the next ask goes upstream again, and that one is kept.
    seen.gate.notify_one();
    assert!(
        !e.sync
            .preview_api_models("gated", false)
            .await
            .unwrap()
            .cached
    );
    assert_eq!(hits_of(&seen, "gated"), 2);
    assert!(
        e.sync
            .preview_api_models("gated", false)
            .await
            .unwrap()
            .cached
    );
    assert_eq!(hits_of(&seen, "gated"), 2);
}

/// A Codex or Claude Code account's stored model list lifts its learned
/// exclusions ([`HARNESS_MODEL_EXCLUDED`]) of the models it lists, matched
/// by canonical name or by the route's harness model (an effort suffix on
/// either side still matches). Unlisted models, other locks and a source
/// that failed to list keep theirs.
#[tokio::test]
async fn a_subscription_http_listing_lifts_the_accounts_exclusions_of_listed_models() {
    use pill_router_core::routing::{
        HARNESS_MODEL_REJECTED, HarnessRejection, LockKind, account_model_key,
    };
    let seen = Arc::new(Seen::default());
    let sub = subscription_mock(seen.clone()).await;
    let api = api_mock(seen.clone()).await;
    let extra = r#"
        [[models]]
        model = "codex-high"
        [[models.tiers]]
        target = { kind = "subscription_pool", provider = "codex", harness_model = "gpt-9-codex/high" }

        [[models]]
        model = "claude-fable-9"
        [[models.tiers]]
        target = { kind = "subscription_pool", provider = "claude_code" }
    "#;
    let e = env_with(&sub, &api, extra, &[], &[]);
    let (for_, excluded) = HarnessRejection::Excluded.lock();
    let lock = |key: &str, reason: &str| {
        e.pool
            .observe_rejection(key, LockKind::Hard, Some(for_), None, reason)
    };
    let lifted = [
        // The route selects `gpt-9-codex/high`; Codex lists `gpt-9-codex`.
        account_model_key("cx-1", "codex-high"),
        // Claude Code lists the canonical name itself.
        account_model_key("cc-1", "claude-fable-9"),
    ];
    let kept = [
        // Not listed by the account.
        account_model_key("cx-1", "gpt-unlisted"),
        // Listed, but by another account.
        account_model_key("cc-1", "codex-high"),
        // No credential: its list failed, so it lists nothing.
        account_model_key("cx-nocred", "codex-high"),
    ];
    for key in lifted.iter().chain(&kept) {
        lock(key, excluded);
    }
    // A short rejection of a listed model is not an exclusion: kept.
    let short = account_model_key("cx-1", "gpt-9-codex");
    lock(&short, HARNESS_MODEL_REJECTED);

    let s = e.sync.refresh(&RefreshScope::default()).await.unwrap();
    assert!(
        s.refreshed_sources
            .iter()
            .any(|r| r.source_id == "cx-1" && r.models > 0)
            && s.refreshed_sources.iter().any(|r| r.source_id == "cc-1"),
        "{s:?}"
    );
    let held = |key: &str| e.pool.locks().get(key, e.pool.now()).is_some();
    for key in &lifted {
        assert!(!held(key), "{key}: exclusion not lifted");
    }
    for key in kept.iter().chain([&short]) {
        assert!(held(key), "{key}: lifted");
    }
}

/// Panics while it looks up the credential of `cx-1`, as long as it is told
/// to, and counts how often it was asked for that one.
#[derive(Default)]
struct PanickingRefresher {
    recovered: std::sync::atomic::AtomicBool,
    asked: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl pill_router_core::CredentialRefresher for PanickingRefresher {
    async fn fresh(&self, id: &str) -> pill_router_core::CoreResult<OAuthCredential> {
        use std::sync::atomic::Ordering::SeqCst;
        if id == "cx-1" {
            self.asked.fetch_add(1, SeqCst);
            assert!(self.recovered.load(SeqCst), "{}", test_log::PANIC_TEXT);
        }
        Err(pill_router_core::CoreError::Invalid("no refresh".into()))
    }
    async fn refresh_after_unauthorized(
        &self,
        id: &str,
        _: &str,
    ) -> pill_router_core::CoreResult<OAuthCredential> {
        self.fresh(id).await
    }
}

/// A catalog sync on `e` that asks `refresher` for credentials and lists
/// through `pollers`.
fn sync_with(
    e: &Env,
    refresher: Arc<PanickingRefresher>,
    pollers: PollerRegistry,
) -> Arc<CatalogSync> {
    let poller = Arc::new(PollerLoop::new(
        e.cfg.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        pollers,
    ));
    poller.set_refresher(refresher);
    Arc::new(CatalogSync::new(
        e.cfg.clone(),
        e.db.clone(),
        e.pool.clone(),
        e.vault.clone(),
        poller,
    ))
}

/// Panics when it lists `ag-1`. Any other account's probe is still running
/// then, and ends after it.
#[derive(Default)]
struct PanickingLister {
    panicked: Notify,
}

#[async_trait::async_trait]
impl QuotaPoller for PanickingLister {
    fn provider(&self) -> SubscriptionProvider {
        SubscriptionProvider::Antigravity
    }
    async fn poll(
        &self,
        _: &AccountConfig,
        _: Option<&OAuthCredential>,
    ) -> Result<PollResult, PollError> {
        Err(PollError::Other("not polled here".into()))
    }
    fn lists_models(&self) -> bool {
        true
    }
    async fn list_models(
        &self,
        account: &AccountConfig,
        _: Option<&OAuthCredential>,
        _: Option<pill_router_core::quota::AccountQuota>,
    ) -> Result<Option<ListedModels>, PollError> {
        /// Tells of the panic as it unwinds.
        struct Tells<'a>(&'a Notify);
        impl Drop for Tells<'_> {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }
        if account.id == "ag-1" {
            let _tells = Tells(&self.panicked);
            tokio::task::yield_now().await;
            panic!("{}", test_log::PANIC_TEXT);
        }
        self.panicked.notified().await;
        Ok(Some(ListedModels {
            fetched: Some(vec![DiscoveredEntry::new("gemini-9-flash")]),
            offered: Vec::new(),
        }))
    }
}

/// One list over HTTP and one probe panic: each is that source's failure, and
/// the rest of the pass is as ever.
#[tokio::test]
async fn a_listing_that_panics_fails_alone() {
    let log = test_log::TestLog::listen();
    let seen = Arc::new(Seen::default());
    let e = env_with(
        &subscription_mock(seen.clone()).await,
        &api_mock(seen).await,
        "\n[[accounts]]\nid = \"ag-2\"\nprovider = \"antigravity\"\n",
        &[],
        &[],
    );
    let mut pollers = PollerRegistry::new();
    let lister = Arc::new(PanickingLister::default());
    pollers.insert(SubscriptionProvider::Antigravity, lister);
    let sync = sync_with(&e, Arc::default(), pollers);
    let stale = e.pool.now() - Duration::days(30);
    let ancient = vec![DiscoveredEntry::new("ancient")];
    e.pool
        .catalog()
        .replace_discovery(&e.db, Kind::ApiProvider, "quiet", ancient, stale)
        .unwrap();

    let s = sync.refresh(&RefreshScope::default()).await.unwrap();
    let listed: Vec<&str> = s
        .refreshed_sources
        .iter()
        .map(|r| r.source_id.as_str())
        .collect();
    assert_eq!(listed, ["ag-2", "cc-1", "good"], "{s:?}");
    for id in ["ag-1", "cx-1"] {
        let e = s.errors.iter().find(|e| e.source_id == id).unwrap();
        assert_eq!(e.message, "the model listing ended unexpectedly");
    }
    assert_eq!(s.pruned, 1);
    assert!(sync.last_refresh_at().is_some());
    let mut stored: Vec<String> =
        e.db.list_discovered_models()
            .unwrap()
            .into_iter()
            .map(|r| r.source_id)
            .collect();
    stored.sort();
    stored.dedup();
    assert_eq!(stored, ["ag-2", "cc-1", "good"]);
    assert_eq!(
        (sync.probe_failures("ag-1"), sync.probe_failures("ag-2")),
        (1, 0)
    );

    // As after any failed probe: the next background pass tries it again,
    // the one after that waits.
    for _ in 0..2 {
        sync.refresh_background().await;
        assert_eq!(sync.probe_failures("ag-1"), 2);
    }
    let ended = log.lines("a model listing ended unexpectedly");
    assert_eq!(ended.len(), 5, "{ended:?}");
    assert_eq!(log.lines("hunter2"), [""; 0]);
    assert!(!format!("{s:?}").contains("hunter2"));
}

/// The background loop on paused time. What panics is the pass itself, as it
/// notes the first failed source.
#[tokio::test(start_paused = true)]
async fn the_loop_outlives_a_pass_that_panics() {
    use std::sync::atomic::Ordering::SeqCst;
    let log = test_log::TestLog::panicking_at("model list refresh failed");
    let e = env("http://127.0.0.1:9", "http://127.0.0.1:9");
    let refresher = Arc::new(PanickingRefresher::default());
    refresher.recovered.store(true, SeqCst);
    let sync = sync_with(&e, refresher.clone(), PollerRegistry::new());
    let every = std::time::Duration::from_secs(e.cfg.current().catalog.poll_interval_secs);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = sync.clone().spawn(stopped);
    let asked = || refresher.asked.load(SeqCst);

    // Not retried before the next pass.
    tokio::time::sleep(every / 2).await;
    assert_eq!(asked(), 1);
    tokio::time::sleep(every).await;
    assert_eq!(asked(), 2);
    let ended = log.lines("a model discovery pass ended unexpectedly");
    assert_eq!(ended.len(), 2, "{ended:?}");
    assert!(ended.iter().all(|l| l.contains("ERROR")), "{ended:?}");
    assert_eq!(log.lines("hunter2"), [""; 0]);
    assert!(sync.last_refresh_at().is_none());

    drop(log);
    tokio::time::sleep(every).await;
    assert_eq!(asked(), 3);
    assert!(sync.last_refresh_at().is_some());
    assert!(!task.is_finished());
    stop.send(true).unwrap();
    task.await.unwrap();
}
