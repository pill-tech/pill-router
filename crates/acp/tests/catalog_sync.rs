//! Live model discovery against mock upstreams: Codex and Claude Code model
//! lists over the accounts' OAuth tokens, opt-in API providers over their
//! own keys, failure semantics (never wipe), host lock and pruning.

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use chrono::Duration;
use parking_lot::Mutex;
use pill_router_acp::{CatalogSync, PollerLoop, PollerRegistry, RefreshScope};
use pill_router_core::catalog::{DiscoveredEntry, DiscoveredSourceKind as Kind};
use pill_router_core::routing::ModelPoolRouter;
use pill_router_core::{
    ConfigStore, Database, MasterKey, OAuthCredential, RouterConfig, SubscriptionProvider, Vault,
    system_clock,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

const CODEX_TOKEN: &str = "codex-access-sentinel";
const CLAUDE_TOKEN: &str = "claude-access-sentinel";
const API_KEY: &str = "sk-sentinel-catalog-0001";

#[derive(Default)]
struct Seen {
    hits: Mutex<Vec<String>>,
    headers: Mutex<Vec<(String, String)>>,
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
                    if h(&hm, "authorization") != format!("Bearer {CODEX_TOKEN}")
                        || q.get("client_version").map(String::as_str) != Some("0.1.0")
                    {
                        return (StatusCode::UNAUTHORIZED, Json(json!({})));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({"models": [
                            {"slug": "gpt-9-codex", "display_name": "GPT-9 Codex",
                             "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}, {"effort": "medium"}],
                             "default_reasoning_level": "medium"},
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
}

fn env(sub: &str, api: &str) -> Env {
    let toml = format!(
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
    let cfg = RouterConfig::parse(&toml).unwrap();
    let config = ConfigStore::new(cfg, None).unwrap();
    let db = Database::open_in_memory().unwrap();
    let vault = Arc::new(Vault::new(MasterKey::generate()));
    let pool = Arc::new(ModelPoolRouter::new(system_clock()));
    for (id, provider, token) in [
        ("cx-1", SubscriptionProvider::Codex, CODEX_TOKEN),
        ("cc-1", SubscriptionProvider::ClaudeCode, CLAUDE_TOKEN),
    ] {
        db.upsert_account(id, provider, id, "active").unwrap();
        let cred = OAuthCredential {
            access_token: token.into(),
            account_ref: Some("acct-ref-sentinel".into()),
            ..Default::default()
        };
        db.set_account_credential(&vault, id, &cred.to_secret(), None)
            .unwrap();
    }
    for p in ["good", "broken", "empty", "quiet"] {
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
        vault,
        reqwest::Client::new(),
        poller,
    ));
    Env {
        db,
        pool,
        sync,
        cfg: config,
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
    assert_eq!(err_for(&v, "empty").unwrap()["message"], "listed no models");
    assert_eq!(
        err_for(&v, "nokey").unwrap()["message"],
        "provider has no API key"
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
    assert!(headers.contains(&("x-custom".into(), "on".into())));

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
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            if let Ok((s, _)) = listener.accept().await {
                held.push(s);
            }
        }
    });
    let e = env(&hang, &api);
    e.sync
        .set_source_timeout(std::time::Duration::from_millis(500));
    let started = std::time::Instant::now();
    let s = e.sync.refresh(&RefreshScope::default()).await.unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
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
