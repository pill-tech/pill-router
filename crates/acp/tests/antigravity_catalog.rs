//! Live model discovery of Antigravity accounts through the catalog's ACP
//! probe, against the mock harness: the server's list and the offered
//! models stored apart, each model's own efforts (agy's `thinking_level`
//! shape), probe slots shared with the quota poller, the HTTP and ACP
//! listings apart (each stored as it arrives), the hourly background
//! cadence, slow model switches, Workspace seats, and passive writes that
//! keep the efforts a catalog probe read. Kept in its own test
//! binary: these tests start many delayed probe servers, which must not
//! share a process with the timing-sensitive tests of `antigravity_renew`.

mod common;

use common::{CLOSED_PORT_URL, Env, env_with, mock_bin};
use pill_router_acp::antigravity_project::META_PROJECT_ID;
use pill_router_acp::{AntigravityPoller, QuotaPoller, store_vault_credential};
use pill_router_core::config::HarnessBinary;
use pill_router_core::{OAuthCredential, RouterConfig, SubscriptionProvider};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;

/// Antigravity accounts `ids` served by the mock harness, each with its
/// Cloud Code project known (as a sign-in leaves it). Token renewal would
/// go to a closed port: every test stores tokens that are not expiring.
fn ag_env(ids: &[&str]) -> Env {
    let accounts: String = ids
        .iter()
        .map(|id| format!("[[accounts]]\nid = \"{id}\"\nprovider = \"antigravity\"\n"))
        .collect();
    let mut cfg = RouterConfig::parse(&format!(
        r#"
        {accounts}
        [signin.antigravity]
        token_url = "{CLOSED_PORT_URL}/token"
        client_id = "cfg-id"
        client_secret = "cfg-secret"
        "#
    ))
    .unwrap();
    cfg.harness.binaries.insert(
        AG,
        HarnessBinary {
            path: mock_bin(),
            args: vec![],
        },
    );
    let e = env_with(cfg);
    for id in ids {
        e.db.upsert_account(id, AG, id, "active").unwrap();
        e.db.set_account_meta(id, META_PROJECT_ID, &format!("p-{id}"))
            .unwrap();
    }
    e
}

/// A valid (not expiring) token for `id`.
fn store(e: &Env, id: &str) {
    let cred = OAuthCredential {
        access_token: "valid-at".into(),
        refresh_token: Some(format!("rt-{id}").into()),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..Default::default()
    };
    store_vault_credential(&e.db, &e.vault, id, &cred).unwrap();
}

/// Point the Antigravity binary at the mock server with `extra` probe flags,
/// logging `log` on `session/new`.
fn use_probe_log(e: &Env, log: &str, extra: &[String]) {
    let path = e.data_dir().join("ag-debug.log");
    std::fs::write(&path, log).unwrap();
    let mut args = vec!["--mock-ag-debug".to_string(), path.display().to_string()];
    args.extend_from_slice(extra);
    e.config
        .update(|c| {
            c.harness.binaries.insert(
                AG,
                HarnessBinary {
                    path: mock_bin(),
                    args,
                },
            );
            Ok(())
        })
        .unwrap();
}

const QUOTA_LOG: &str = "loadCodeAssist response: {'currentTier': {'id': 'free-tier'}}\n\
     CCPA fetchAvailableModels raw response: {\"models\": {\"gemini-4-flash\": {\"quotaInfo\": {\"remainingFraction\": 0.5}}}}\n";

/// The ACP probe timeout of tests that hold probes at `session/new`: past
/// any wait of theirs (`wait_until` gives up after 60 s, the mock's hold
/// after 120 s), so a held probe ends only when the test releases it, never
/// on the production timeout (45 s from spawn) however slow its start.
const HELD_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// The poller loop the server builds (the standard pollers), its
/// Antigravity poller with [`HELD_PROBE_TIMEOUT`].
fn poll_loop(e: &Env) -> pill_router_acp::PollerLoop {
    use pill_router_acp::PollerLoop;
    let mut pollers = PollerLoop::default_pollers(
        &e.config,
        &e.data_dir(),
        reqwest::Client::new(),
        &e.db,
        &e.vault,
    );
    let ag = AntigravityPoller::new(e.config.clone(), e.data_dir())
        .with_token_renewal(e.db.clone(), e.vault.clone(), reqwest::Client::new())
        .with_probe_timeout(HELD_PROBE_TIMEOUT);
    pollers.insert(AG, Arc::new(ag) as Arc<dyn QuotaPoller>);
    PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        pollers,
    )
}

/// A probe log listing a Gemini model released after this code
/// (`gemini-4-helium`) next to a known one.
const HELIUM_LOG: &str = "loadCodeAssist response: {'currentTier': {'id': 'g1-ultra-tier'}}\n\
     CCPA fetchAvailableModels raw response: {\"models\": {\
     \"gemini-4-neon\": {\"quotaInfo\": {\"remainingFraction\": 0.5}},\
     \"gemini-4-helium\": {\"displayName\": \"Gemini 4 Helium\", \"quotaInfo\": {\"remainingFraction\": 1}}}}\n";

/// agy 1.5.2's `session/new` shape (see `tests/probe.rs` `advertise_agy`):
/// bare ids in the model option, the effort in a separate `thinking_level`
/// option describing the current model. Helium is offered next to Neon
/// (current) and Carbon.
fn agy_config_options(current: &str, efforts: &[&str], effort: &str) -> Value {
    let effort_opts: Vec<Value> = efforts
        .iter()
        .map(|e| json!({"value": e, "name": e}))
        .collect();
    json!([
        {
            "id": "model", "category": "model", "type": "select",
            "currentValue": current,
            "options": [
                {"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
                {"value": "gemini-4-helium", "name": "Gemini 4 Helium"},
                {"value": "gemini-4-carbon", "name": "Gemini 4 Carbon"},
            ],
        },
        {
            "id": "thinking_level", "category": "thought_level", "type": "select",
            "currentValue": effort,
            "options": effort_opts,
        },
    ])
}

/// Point the Antigravity binary at the mock server: `log` on `session/new`
/// (its debug stderr), agy's `session/new` options, per-model answers to a
/// model switch (Helium: low/medium/high at medium; Carbon: no effort
/// option), every method logged to the returned file, plus `extra` flags.
fn use_agy_probe(e: &Env, log: &str, extra: &[&str]) -> PathBuf {
    let dir = e.data_dir();
    let opts = dir.join("ag-config-options.json");
    std::fs::write(
        &opts,
        agy_config_options("gemini-4-neon", &["low", "high"], "high").to_string(),
    )
    .unwrap();
    let by_model = dir.join("ag-config-options-by-model.json");
    let carbon_only = json!([{
        "id": "model", "category": "model", "type": "select",
        "currentValue": "gemini-4-carbon",
        "options": [{"value": "gemini-4-carbon"}],
    }]);
    std::fs::write(
        &by_model,
        json!({
            "gemini-4-helium": agy_config_options("gemini-4-helium", &["low", "medium", "high"], "medium"),
            "gemini-4-carbon": carbon_only,
        })
        .to_string(),
    )
    .unwrap();
    let methods = dir.join("ag-probe-methods.log");
    let _ = std::fs::remove_file(&methods);
    let mut args: Vec<String> = vec![
        "--mock-config-options".into(),
        opts.display().to_string(),
        "--mock-config-options-by-model".into(),
        by_model.display().to_string(),
        "--mock-methods-log".into(),
        methods.display().to_string(),
    ];
    args.extend(extra.iter().map(|a| a.to_string()));
    use_probe_log(e, log, &args);
    methods
}

fn methods_of(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// How many times `method` reached the mock servers logging to `path`.
fn count_of(path: &std::path::Path, method: &str) -> usize {
    methods_of(path).iter().filter(|m| *m == method).count()
}

/// The `--mock-ag-hold` file of `e`: probes hold `session/new` until it
/// exists.
fn hold_file(e: &Env) -> PathBuf {
    e.data_dir().join("ag-hold")
}

/// Wait until `ready` holds, checking every 20 ms. The deadline only ends a
/// test whose signal never comes: no assertion depends on how long it took.
async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "never saw {what} within 60 s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A poller loop holding `poller` for Antigravity.
fn loop_with(e: &Env, poller: AntigravityPoller) -> Arc<pill_router_acp::PollerLoop> {
    let mut reg = pill_router_acp::PollerRegistry::new();
    reg.insert(AG, Arc::new(poller) as Arc<dyn QuotaPoller>);
    Arc::new(pill_router_acp::PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        reg,
    ))
}

/// A catalog sync over `lp`.
fn catalog_sync_on(e: &Env, lp: Arc<pill_router_acp::PollerLoop>) -> pill_router_acp::CatalogSync {
    pill_router_acp::CatalogSync::new(
        e.config.clone(),
        e.db.clone(),
        e.pool.clone(),
        e.vault.clone(),
        lp,
    )
}

/// A catalog sync whose poller loop holds `poller` for Antigravity.
fn catalog_sync_with(e: &Env, poller: AntigravityPoller) -> pill_router_acp::CatalogSync {
    catalog_sync_on(e, loop_with(e, poller))
}

fn probe_only_poller(e: &Env) -> AntigravityPoller {
    AntigravityPoller::new(e.config.clone(), e.data_dir())
        .with_token_renewal(e.db.clone(), e.vault.clone(), reqwest::Client::new())
        .with_quota_endpoints(vec![])
}

/// The rows the catalog holds for `source`, as `(origin, model)` pairs.
fn rows_of(e: &Env, source: &str) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = e
        .pool
        .catalog()
        .discovered()
        .into_iter()
        .filter(|r| r.source_id == source)
        .map(|r| (r.origin.as_str().to_string(), r.model_id))
        .collect();
    v.sort();
    v
}

fn efforts_of(e: &Env, model: &str) -> (Vec<String>, Option<String>) {
    let cfg = e.config.current();
    e.pool
        .catalog()
        .discovered_efforts(&cfg, &[model], e.pool.now())
}

/// `(efforts, Some(default))` as owned strings.
fn owned(v: &[&str], d: &str) -> (Vec<String>, Option<String>) {
    (v.iter().map(|s| s.to_string()).collect(), Some(d.into()))
}

/// An OpenAI-style API provider `api1` with discovery on, served by a mock
/// whose first model list names `api-m1` and every later one `api-m2`.
async fn add_api_provider(e: &Env) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(move || {
            let calls = calls.clone();
            async move {
                let id = if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    "api-m1"
                } else {
                    "api-m2"
                };
                axum::Json(json!({"object": "list", "data": [{"id": id, "object": "model"}]}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let parsed = RouterConfig::parse(&format!(
        r#"
        [[api_providers]]
        id = "api1"
        dialect = "openai_chat"
        base_url = "http://{addr}/v1"
        [api_providers.discovery]
        enabled = true
        "#
    ))
    .unwrap();
    e.config
        .update(|c| {
            c.api_providers.extend(parsed.api_providers.clone());
            Ok(())
        })
        .unwrap();
    e.db.add_api_provider_key(&e.vault, "api1", &"sk-test-api1".into())
        .unwrap();
}

/// A model Google starts serving reaches the catalog within one catalog
/// pass, through the account's ACP probe: no session ran on the account and
/// no quota poll listed it. The server's list becomes poll rows, the
/// offered models passive rows; each offered model's efforts are the ones
/// the server advertised for it (read by switching the session's model, no
/// prompt), never another model's.
#[tokio::test]
async fn a_catalog_pass_lists_a_new_antigravity_model_through_the_acp_probe() {
    let e = ag_env(&["ag1"]);
    store(&e, "ag1");
    let methods = use_agy_probe(&e, HELIUM_LOG, &[]);
    let sync = catalog_sync_with(&e, probe_only_poller(&e));

    let s = sync
        .refresh(&pill_router_acp::RefreshScope::default())
        .await
        .unwrap();
    assert!(s.errors.is_empty(), "{s:?}");
    assert!(s.passive_sources.is_empty(), "{s:?}");
    assert_eq!(s.refreshed_sources.len(), 1, "{s:?}");
    assert_eq!(s.refreshed_sources[0].source_id, "ag1");
    assert_eq!(s.refreshed_sources[0].models, 3);

    assert_eq!(
        rows_of(&e, "ag1"),
        [
            ("passive", "gemini-4-carbon"),
            ("passive", "gemini-4-helium"),
            ("passive", "gemini-4-neon"),
            ("poll", "gemini-4-helium"),
            ("poll", "gemini-4-neon"),
        ]
        .map(|(o, m)| (o.to_string(), m.to_string()))
    );
    let helium = e
        .pool
        .catalog()
        .discovered()
        .into_iter()
        .find(|r| r.model_id == "gemini-4-helium" && r.origin.as_str() == "poll")
        .unwrap();
    assert_eq!(helium.display_name.as_deref(), Some("Gemini 4 Helium"));
    // Each model's own effort options; Carbon advertised none.
    assert_eq!(
        efforts_of(&e, "gemini-4-helium"),
        owned(&["low", "medium", "high"], "medium")
    );
    assert_eq!(
        efforts_of(&e, "gemini-4-neon"),
        owned(&["low", "high"], "high")
    );
    assert_eq!(efforts_of(&e, "gemini-4-carbon"), (Vec::new(), None));
    // Listed for routing, with no config edit.
    let cfg = e.config.current();
    assert!(
        e.pool
            .catalog()
            .effective_models(&cfg, e.pool.now())
            .iter()
            .any(|r| r.route.model == "gemini-4-helium")
    );
    // Exactly these requests, never a prompt.
    assert_eq!(
        methods_of(&methods),
        [
            "initialize",
            "session/new",
            "session/set_config_option",
            "session/set_config_option"
        ]
    );
}

/// A probe whose server logged no model list keeps the account's earlier
/// poll rows and only adds what `session/new` offered, as passive rows.
#[tokio::test]
async fn a_probe_without_the_servers_list_keeps_the_poll_rows() {
    let e = ag_env(&["ag1"]);
    store(&e, "ag1");
    e.pool
        .catalog()
        .replace_discovery(
            &e.db,
            pill_router_core::catalog::DiscoveredSourceKind::Subscription,
            "ag1",
            vec![pill_router_core::catalog::DiscoveredEntry::new(
                "gemini-4-argon",
            )],
            e.pool.now(),
        )
        .unwrap();
    use_agy_probe(&e, "no model list logged\n", &[]);
    let s = catalog_sync_with(&e, probe_only_poller(&e))
        .refresh(&pill_router_acp::RefreshScope::default())
        .await
        .unwrap();
    assert!(s.errors.is_empty(), "{s:?}");
    assert_eq!(s.refreshed_sources[0].models, 3, "{s:?}");
    assert_eq!(
        rows_of(&e, "ag1"),
        [
            ("passive", "gemini-4-carbon"),
            ("passive", "gemini-4-helium"),
            ("passive", "gemini-4-neon"),
            ("poll", "gemini-4-argon"),
        ]
        .map(|(o, m)| (o.to_string(), m.to_string()))
    );
}

/// No Antigravity server installed: the account stays a passive source. A
/// probe that cannot sign in is an error, in plain words, that keeps the
/// earlier rows.
#[tokio::test]
async fn a_catalog_pass_without_a_server_stays_passive_and_a_failed_probe_keeps_rows() {
    let e = ag_env(&["ag1"]);
    store(&e, "ag1");
    e.config
        .update(|c| {
            c.harness.binaries.insert(
                AG,
                HarnessBinary {
                    path: e_missing_bin(),
                    args: vec![],
                },
            );
            Ok(())
        })
        .unwrap();
    let s = catalog_sync_with(&e, probe_only_poller(&e))
        .refresh(&pill_router_acp::RefreshScope::default())
        .await
        .unwrap();
    assert!(
        s.refreshed_sources.is_empty() && s.errors.is_empty(),
        "{s:?}"
    );
    assert_eq!(s.passive_sources.len(), 1, "{s:?}");
    assert_eq!(s.passive_sources[0].source_id, "ag1");

    // Earlier rows survive a probe whose server wants a browser login.
    e.pool
        .catalog()
        .replace_discovery(
            &e.db,
            pill_router_core::catalog::DiscoveredSourceKind::Subscription,
            "ag1",
            vec![pill_router_core::catalog::DiscoveredEntry::new(
                "gemini-4-neon",
            )],
            e.pool.now(),
        )
        .unwrap();
    use_probe_log(&e, "Launching browser login flow\n", &[]);
    let sync = catalog_sync_with(&e, probe_only_poller(&e));
    sync.set_acp_source_timeout(std::time::Duration::from_secs(20));
    let s = sync
        .refresh(&pill_router_acp::RefreshScope::default())
        .await
        .unwrap();
    assert!(s.refreshed_sources.is_empty(), "{s:?}");
    assert_eq!(s.errors.len(), 1, "{s:?}");
    assert_eq!(s.errors[0].source_id, "ag1");
    assert_eq!(s.errors[0].message, "account needs to sign in");
    assert_eq!(
        rows_of(&e, "ag1"),
        vec![("poll".to_string(), "gemini-4-neon".to_string())]
    );

    // A probe that does not answer in time: plain words, no internals.
    use_probe_log(
        &e,
        HELIUM_LOG,
        &["--mock-ag-delay-ms".into(), "3000".into()],
    );
    let sync = catalog_sync_with(&e, probe_only_poller(&e));
    sync.set_acp_source_timeout(std::time::Duration::from_millis(500));
    let s = sync
        .refresh(&pill_router_acp::RefreshScope::default())
        .await
        .unwrap();
    assert_eq!(
        s.errors[0].message,
        "the Antigravity server did not answer in time"
    );
}

fn e_missing_bin() -> String {
    "/nonexistent/pill-router-test/agy_acp_server".into()
}

/// Catalog probes take the poller loop's probe slots like quota polls do,
/// so a catalog pass running next to a quota pass never makes a quota poll
/// wait out its budget behind catalog probes: catalog probes held at
/// `session/new` keep both slots for longer than a quota poll's whole
/// budget, and once released every quota poll still answers within it.
/// The held probes end only on the test's release ([`HELD_PROBE_TIMEOUT`]),
/// and the hold is a lower bound: slowness only makes the queue longer.
#[tokio::test]
async fn a_catalog_pass_next_to_a_quota_pass_never_times_a_quota_poll_out() {
    let ids: Vec<String> = (0..4).map(|i| format!("c{i}")).collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let e = ag_env(&refs);
    for id in &refs {
        store(&e, id);
    }
    let hold = hold_file(&e);
    let hold_arg = hold.display().to_string();
    let methods = use_agy_probe(&e, QUOTA_LOG, &["--mock-ag-hold", &hold_arg]);
    let lp = Arc::new(poll_loop(&e));
    lp.set_poll_timeout(std::time::Duration::from_millis(100));
    // Ample for one probe that is not held; shorter than the hold below.
    let budget = std::time::Duration::from_secs(10);
    lp.set_antigravity_poll_timeout(budget);
    let sync = catalog_sync_on(&e, lp.clone());

    // The catalog pass first, until its probes hold both slots.
    let all = pill_router_acp::RefreshScope::default();
    let catalog = sync.refresh(&all);
    tokio::pin!(catalog);
    tokio::select! {
        s = &mut catalog => panic!("the catalog pass ended with its probes held: {s:?}"),
        () = wait_until("two held catalog probes", || count_of(&methods, "session/new") >= 2) => {}
    }
    // Then the quota pass, queued behind them for longer than its budget.
    let release = async {
        tokio::time::sleep(budget + std::time::Duration::from_millis(500)).await;
        std::fs::write(&hold, "").unwrap();
    };
    let (health, s, ()) = tokio::join!(lp.poll_accounts(None, false), &mut catalog, release);
    let s = s.unwrap();
    assert_eq!(health.len(), 4);
    for h in &health {
        assert_eq!(h.status, "active", "{}: {:?}", h.account_id, h.error);
    }
    assert!(s.errors.is_empty(), "{s:?}");
    assert_eq!(s.refreshed_sources.len(), 4, "{s:?}");
}

/// A full pass stores each HTTP list as it arrives, without waiting for the
/// probes; a refresh with no Antigravity account in scope never waits on a
/// running probe, and the full pass never overwrites it with its older
/// list; a background pass probes an account at most once per hour after
/// a probe listed it, a manual refresh always.
#[tokio::test]
async fn probes_never_hold_other_refreshes_and_background_passes_probe_hourly() {
    let e = ag_env(&["ag1"]);
    store(&e, "ag1");
    add_api_provider(&e).await;
    // The probe holds `session/new` until the hold file is written below.
    let hold = hold_file(&e);
    let hold_arg = hold.display().to_string();
    let methods = use_agy_probe(&e, HELIUM_LOG, &["--mock-ag-hold", &hold_arg]);
    let sync = Arc::new(catalog_sync_with(
        &e,
        probe_only_poller(&e).with_probe_timeout(HELD_PROBE_TIMEOUT),
    ));

    let full = {
        let sync = sync.clone();
        tokio::spawn(async move { sync.refresh_background().await })
    };
    // The probe is held, and the full pass's API list is stored without
    // waiting for it.
    wait_until("the held probe", || count_of(&methods, "session/new") == 1).await;
    wait_until("the full pass's API list", || {
        rows_of(&e, "api1") == [("poll".to_string(), "api-m1".to_string())]
    })
    .await;
    assert!(!full.is_finished(), "the probe should still be running");
    // Then ask for the API providers only: it ends while the probe is held.
    let scoped = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        sync.refresh(&pill_router_acp::RefreshScope {
            source_kind: Some(pill_router_core::catalog::DiscoveredSourceKind::ApiProvider),
            source_id: None,
        }),
    )
    .await
    .expect("a scope without probes waited on the held probe")
    .unwrap();
    assert!(scoped.errors.is_empty(), "{scoped:?}");
    assert_eq!(scoped.refreshed_sources.len(), 1, "{scoped:?}");
    assert_eq!(scoped.refreshed_sources[0].source_id, "api1");
    assert!(!full.is_finished(), "the probe should still be running");
    std::fs::write(&hold, "").unwrap();
    let s = full.await.unwrap();
    assert!(s.errors.is_empty(), "{s:?}");
    assert_eq!(s.refreshed_sources.len(), 2, "{s:?}");
    // The scoped refresh's newer list stands.
    assert_eq!(
        rows_of(&e, "api1"),
        vec![("poll".to_string(), "api-m2".to_string())]
    );
    let spawned = || {
        methods_of(&methods)
            .iter()
            .filter(|m| *m == "initialize")
            .count()
    };
    assert_eq!(spawned(), 1);

    // A second background pass within the hour skips the account (and
    // lists the API provider again).
    let s = sync.refresh_background().await;
    assert!(s.errors.is_empty(), "{s:?}");
    assert!(
        s.refreshed_sources.iter().all(|r| r.source_id == "api1"),
        "{s:?}"
    );
    assert_eq!(spawned(), 1);
    // A manual refresh always probes.
    let s = sync
        .refresh(&pill_router_acp::RefreshScope::default())
        .await
        .unwrap();
    assert!(
        s.refreshed_sources.iter().any(|r| r.source_id == "ag1"),
        "{s:?}"
    );
    assert_eq!(spawned(), 2);
}

/// A background probe that failed (timed out included) does not count as
/// the hour's probe: the next background pass probes the account again.
#[tokio::test]
async fn a_failed_probe_is_retried_on_the_next_background_pass() {
    let e = ag_env(&["ag1"]);
    store(&e, "ag1");
    // The probe server starts and logs `initialize` well within the 3 s
    // budget, then holds `session/new` past it.
    let methods = use_agy_probe(&e, HELIUM_LOG, &["--mock-ag-delay-ms", "10000"]);
    let sync = catalog_sync_with(&e, probe_only_poller(&e));
    sync.set_acp_source_timeout(std::time::Duration::from_secs(3));
    let s = sync.refresh_background().await;
    assert_eq!(s.errors.len(), 1, "{s:?}");
    let spawned = || {
        methods_of(&methods)
            .iter()
            .filter(|m| *m == "initialize")
            .count()
    };
    assert_eq!(spawned(), 1);
    // A prompt server now (the methods log starts over).
    use_agy_probe(&e, HELIUM_LOG, &[]);
    sync.set_acp_source_timeout(std::time::Duration::from_secs(20));
    let s = sync.refresh_background().await;
    assert!(s.errors.is_empty(), "{s:?}");
    assert_eq!(s.refreshed_sources.len(), 1, "{s:?}");
    assert_eq!(spawned(), 1);
    // Listed now: the next background pass leaves it for the hour.
    let s = sync.refresh_background().await;
    assert!(s.refreshed_sources.is_empty(), "{s:?}");
    assert_eq!(spawned(), 1);
}

/// Probes that keep failing back off: the first failure is retried on the
/// next background pass, a second one in a row leaves the account out of
/// the passes for two pass intervals; a manual refresh always probes, and
/// once it lists the account, background passes leave it for the hour.
#[tokio::test]
async fn failing_probes_back_off_and_a_manual_refresh_always_probes() {
    let e = ag_env(&["ag1"]);
    store(&e, "ag1");
    use_probe_log(&e, "Launching browser login flow\n", &[]);
    let sync = catalog_sync_with(&e, probe_only_poller(&e));
    sync.set_acp_source_timeout(std::time::Duration::from_secs(20));
    let probed = |s: &pill_router_acp::RefreshSummary| {
        s.errors.iter().any(|r| r.source_id == "ag1")
            || s.refreshed_sources.iter().any(|r| r.source_id == "ag1")
    };
    // First failure, then retried on the next pass: a second failure.
    for _ in 0..2 {
        let s = sync.refresh_background().await;
        assert_eq!(s.errors.len(), 1, "{s:?}");
        assert_eq!(s.errors[0].message, "account needs to sign in");
    }
    // Two in a row: the next pass leaves it alone.
    let s = sync.refresh_background().await;
    assert!(!probed(&s), "{s:?}");
    // A manual refresh probes anyway (and fails again).
    let all = pill_router_acp::RefreshScope::default();
    let s = sync.refresh(&all).await.unwrap();
    assert_eq!(s.errors.len(), 1, "{s:?}");
    assert_eq!(sync.probe_failures("ag1"), 3);
    let s = sync.refresh_background().await;
    assert!(!probed(&s), "{s:?}");
    // Signed in again: a manual refresh lists it, which clears the backoff,
    // and the background pass then leaves it for the hour, as after any
    // listing.
    let methods = use_agy_probe(&e, HELIUM_LOG, &[]);
    let s = sync.refresh(&all).await.unwrap();
    assert!(s.errors.is_empty(), "{s:?}");
    assert_eq!(s.refreshed_sources.len(), 1, "{s:?}");
    assert_eq!(sync.probe_failures("ag1"), 0);
    let s = sync.refresh_background().await;
    assert!(!probed(&s), "{s:?}");
    assert_eq!(
        methods_of(&methods)
            .iter()
            .filter(|m| *m == "initialize")
            .count(),
        1
    );
}

/// A sign-in or re-enable clears the failed-probe backoff
/// ([`pill_router_acp::CatalogSync::clear_probe_backoff`]): after two
/// failures in a row the background passes leave the account alone, and
/// once cleared the next background pass probes it again.
#[tokio::test]
async fn clearing_the_probe_backoff_lets_the_next_background_pass_probe() {
    let e = ag_env(&["ag1", "ag2"]);
    store(&e, "ag1");
    store(&e, "ag2");
    use_probe_log(&e, "Launching browser login flow\n", &[]);
    let sync = catalog_sync_with(&e, probe_only_poller(&e));
    sync.set_acp_source_timeout(std::time::Duration::from_secs(20));
    let probed = |s: &pill_router_acp::RefreshSummary, id: &str| {
        s.errors.iter().any(|r| r.source_id == id)
            || s.refreshed_sources.iter().any(|r| r.source_id == id)
    };
    for _ in 0..2 {
        let s = sync.refresh_background().await;
        assert!(probed(&s, "ag1") && probed(&s, "ag2"), "{s:?}");
    }
    assert_eq!(sync.probe_failures("ag1"), 2);
    let s = sync.refresh_background().await;
    assert!(!probed(&s, "ag1") && !probed(&s, "ag2"), "{s:?}");
    // Cleared for ag1 only (an unknown id is a no-op).
    sync.clear_probe_backoff("ag1");
    sync.clear_probe_backoff("nope");
    assert_eq!(sync.probe_failures("ag1"), 0);
    assert_eq!(sync.probe_failures("ag2"), 2);
    let s = sync.refresh_background().await;
    assert!(probed(&s, "ag1"), "{s:?}");
    assert!(!probed(&s, "ag2"), "{s:?}");
    assert_eq!(s.errors[0].message, "account needs to sign in");
    // Failing again starts a new count: retried once more before backing off.
    assert_eq!(sync.probe_failures("ag1"), 1);
    let s = sync.refresh_background().await;
    assert!(probed(&s, "ag1"), "{s:?}");
    assert_eq!(sync.probe_failures("ag1"), 2);
}

/// Model switches that answer slowly end at the switch budget: the probe
/// still returns (no timeout), its lists are stored, and the efforts of the
/// switches that answered are kept.
#[tokio::test]
async fn slow_model_switches_stop_at_the_budget_and_keep_what_was_read() {
    let e = ag_env(&["ag1"]);
    store(&e, "ag1");
    let methods = use_agy_probe(&e, HELIUM_LOG, &["--mock-switch-delay-ms", "4000"]);
    // 10 s probe budget: switching stops at 7.5 s. Helium's switch answers
    // 4 s after `session/new` (which leaves `session/new` 3.5 s to answer);
    // Carbon's would answer 8 s after it.
    let poller = probe_only_poller(&e).with_probe_timeout(std::time::Duration::from_secs(10));
    let s = catalog_sync_with(&e, poller)
        .refresh(&pill_router_acp::RefreshScope::default())
        .await
        .unwrap();
    assert!(s.errors.is_empty(), "{s:?}");
    assert_eq!(s.refreshed_sources.len(), 1, "{s:?}");
    assert_eq!(
        rows_of(&e, "ag1"),
        [
            ("passive", "gemini-4-carbon"),
            ("passive", "gemini-4-helium"),
            ("passive", "gemini-4-neon"),
            ("poll", "gemini-4-helium"),
            ("poll", "gemini-4-neon"),
        ]
        .map(|(o, m)| (o.to_string(), m.to_string()))
    );
    assert_eq!(
        efforts_of(&e, "gemini-4-helium"),
        owned(&["low", "medium", "high"], "medium")
    );
    assert_eq!(
        efforts_of(&e, "gemini-4-neon"),
        owned(&["low", "high"], "high")
    );
    // Carbon's switch was sent and given up on.
    assert_eq!(
        methods_of(&methods),
        [
            "initialize",
            "session/new",
            "session/set_config_option",
            "session/set_config_option"
        ]
    );
}

/// On a Workspace seat, or a seat whose polled quota marks Claude/GPT not
/// included in its plan, the probe only switches to Gemini models: never to
/// a model its plan excludes, though they stay listed as offered.
#[tokio::test]
async fn a_workspace_seat_probe_only_switches_to_gemini_models() {
    let e = ag_env(&["ag1"]);
    store(&e, "ag1");
    let methods = use_agy_probe(&e, HELIUM_LOG, &[]);
    let mut opts = agy_config_options("gemini-4-neon", &["low", "high"], "high");
    opts[0]["options"]
        .as_array_mut()
        .unwrap()
        .push(json!({"value": "claude-9-sonnet", "name": "Claude 9 Sonnet"}));
    std::fs::write(
        e.data_dir().join("ag-config-options.json"),
        opts.to_string(),
    )
    .unwrap();
    let switches = || {
        methods_of(&methods)
            .iter()
            .filter(|m| *m == "session/set_config_option")
            .count()
    };
    let refresh = || async {
        catalog_sync_with(&e, probe_only_poller(&e))
            .refresh(&pill_router_acp::RefreshScope::default())
            .await
            .unwrap()
    };
    // Any other plan switches to every other offered model.
    let s = refresh().await;
    assert!(s.errors.is_empty(), "{s:?}");
    assert_eq!(switches(), 3);

    // Not a Workspace seat, but its polled quota marks Claude/GPT not
    // included: Gemini only too.
    let mut q = pill_router_core::quota::AccountQuota::new("ag1", AG, chrono::Utc::now());
    q.upsert_bucket(pill_router_core::quota::plan_not_included_marker(
        pill_router_core::quota::ANTIGRAVITY_CLAUDE_GPT,
    ));
    e.pool.quotas().upsert(q);
    let _ = std::fs::remove_file(&methods);
    let s = refresh().await;
    assert!(s.errors.is_empty(), "{s:?}");
    assert_eq!(switches(), 2);

    e.config
        .update(|c| {
            c.accounts[0].plan_tier = "ws-test-tier".into();
            Ok(())
        })
        .unwrap();
    let _ = std::fs::remove_file(&methods);
    let s = refresh().await;
    assert!(s.errors.is_empty(), "{s:?}");
    assert_eq!(switches(), 2);
    assert!(rows_of(&e, "ag1").contains(&("passive".to_string(), "claude-9-sonnet".to_string())));
    assert_eq!(
        efforts_of(&e, "gemini-4-helium"),
        owned(&["low", "medium", "high"], "medium")
    );

    // The health probe takes its candidates from these same rows: on the
    // Workspace seat, Gemini only, although its list offers a Claude model.
    let monitor = pill_router_acp::health::HealthMonitor::new(
        e.config.clone(),
        e.db.clone(),
        e.pool.clone(),
        Arc::new(pill_router_acp::health::HarnessProber {
            harness: e.harness.clone(),
        }),
    );
    let acct = e.config.current().accounts[0].clone();
    let own = monitor.catalogue(&acct);
    assert!(own.iter().any(|m| m == "gemini-4-helium"), "{own:?}");
    assert!(own.iter().all(|m| m.contains("gemini")), "{own:?}");
    match monitor.probe_model(&acct).unwrap() {
        pill_router_acp::ProbeModels::Candidates(c) => {
            assert!(c.iter().any(|m| m == "gemini-4-helium"), "{c:?}");
            assert!(c.iter().all(|m| m.contains("gemini")), "{c:?}");
        }
        other => panic!("{other:?}"),
    }
}

/// A quota poll's probe (no model switches) and every routed `session/new`
/// read the efforts of the session's current model only: refreshing the
/// passive rows never clears the efforts a catalog probe read for the other
/// offered models, in memory or in storage.
#[tokio::test]
async fn a_quota_poll_after_a_catalog_pass_keeps_each_models_efforts() {
    let e = ag_env(&["ag1"]);
    store(&e, "ag1");
    e.config
        .update(|c| {
            c.pollers.antigravity_quota_summary = false;
            Ok(())
        })
        .unwrap();
    let methods = use_agy_probe(&e, HELIUM_LOG, &[]);
    let lp = loop_with(&e, probe_only_poller(&e));
    let sync = catalog_sync_on(&e, lp.clone());
    let s = sync
        .refresh(&pill_router_acp::RefreshScope::default())
        .await
        .unwrap();
    assert!(s.errors.is_empty(), "{s:?}");
    let helium = owned(&["low", "medium", "high"], "medium");
    assert_eq!(efforts_of(&e, "gemini-4-helium"), helium);
    let passive_seen = |model: &str| {
        e.pool
            .catalog()
            .discovered()
            .into_iter()
            .find(|r| r.model_id == model && r.origin.as_str() == "passive")
            .unwrap()
            .last_seen_at
    };
    let seen_before = passive_seen("gemini-4-helium");
    let before = methods_of(&methods).len();

    let health = lp.poll_accounts(None, false).await;
    assert_eq!(health.len(), 1);
    assert_eq!(health[0].status, "active", "{:?}", health[0].error);
    // The poll probed with no switch and refreshed the passive rows.
    assert_eq!(
        methods_of(&methods)[before..].to_vec(),
        ["initialize", "session/new"]
    );
    assert!(passive_seen("gemini-4-helium") > seen_before);
    assert_eq!(efforts_of(&e, "gemini-4-helium"), helium);
    assert_eq!(
        efforts_of(&e, "gemini-4-neon"),
        owned(&["low", "high"], "high")
    );
    // Storage agrees (what a restart restores).
    let stored = e.db.list_discovered_models().unwrap();
    let row = stored
        .iter()
        .find(|r| r.model_id == "gemini-4-helium" && r.origin.as_str() == "passive")
        .unwrap();
    assert_eq!(row.efforts, ["low", "medium", "high"]);
    assert_eq!(row.default_effort.as_deref(), Some("medium"));
}
