//! Service assembly, HTTP router and the `serve` entrypoint.

use anyhow::Context;
use axum::Router;
use axum::middleware::from_fn_with_state;
use axum::routing::get;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::watch;

use pill_router_acp::{
    AcpRouter, AnthropicRedeemer, CatalogSync, HarnessManager, OAuthRefresher, OpenAiRedeemer,
    PollerLoop, PostPollHook, SigninManager, SigninSettingsSource, backfill_emails_from_vault,
    backfill_plan_tiers_from_vault, http_router, sweep_ownerless_homes,
};
use pill_router_core::OutboundClient;
use pill_router_core::grants::{BankedGrant, GrantStateProbe};
use pill_router_core::panics::contain;
use pill_router_core::quota::AccountQuota;
use pill_router_core::routing::{
    AffinityTable, LockChange, LockKind, LockObserver, ModelPoolRouter, QuotaLock, account_key,
    account_model_key,
};
use pill_router_core::{
    AccountConfig, ConfigStore, CredentialRefresher, Database, MasterKey, RouterConfig,
    SharedClock, SubscriptionProvider, Vault,
};
use pill_router_mcp::{ControlPlane, McpServer};
use pill_router_planner::{
    AutoConsumeScheduler, PlannerInputSource, RedemptionExecutor, SharedCalibration,
};
use pill_router_proxy::{ProxyDeps, ProxyState};

use crate::acp_backend::AcpBackend;
use crate::admin::{self, AdminState};
use crate::auth::{AuthState, api_gate, mcp_gate, portal_gate};
use crate::guard;
use crate::lifecycle::{spawn_config_watcher, spawn_plan_change_watch};
use crate::ui;

/// Every long-lived service, wired together.
#[derive(Clone)]
pub struct Services {
    pub config: ConfigStore,
    pub db: Database,
    pub vault: Arc<Vault>,
    pub clock: SharedClock,
    pub pool: Arc<ModelPoolRouter>,
    pub proxy: ProxyState,
    pub harness: Arc<HarnessManager>,
    pub acp: Arc<AcpRouter>,
    pub poller: Arc<PollerLoop>,
    /// Live model discovery (background passes and manual refresh).
    pub catalog_sync: Arc<CatalogSync>,
    pub signin: Arc<SigninManager>,
    pub control: Arc<ControlPlane>,
    pub scheduler: Arc<AutoConsumeScheduler>,
    pub auth: AuthState,
    /// The shared upstream client (no redirects, no ambient proxy env), also
    /// used for the grant endpoint's Cloud Code project lookups.
    pub http: OutboundClient,
    /// The grant feedback's `invalid_argument` counts, kept in step with the
    /// lock table (clearing a pair's still-running lock, or a prefix over its
    /// account, forgets it).
    pub invalid_argument: Arc<parking_lot::Mutex<crate::grants::InvalidArgumentTracker>>,
}

/// Re-polls one account's grants (without the post-poll planner hook, which
/// would re-enter the scheduler) and reports the grant as the provider sees it
/// now. Lets the executor reconcile an ambiguous redemption without resending.
struct PollerGrantProbe {
    poller: Arc<PollerLoop>,
}

#[async_trait::async_trait]
impl GrantStateProbe for PollerGrantProbe {
    async fn current_grant(
        &self,
        account: &AccountConfig,
        grant_id: &str,
    ) -> pill_router_core::CoreResult<Option<BankedGrant>> {
        self.poller
            .refresh_grant(&account.id, grant_id)
            .await
            .map_err(|e| pill_router_core::CoreError::Invalid(e.to_string()))
    }
}

/// After each quota poll, re-plan and auto-consume (ON by default; the
/// scheduler re-checks the live policy before every redemption).
struct PlanAfterPoll {
    scheduler: Arc<AutoConsumeScheduler>,
    clock: SharedClock,
}

#[async_trait::async_trait]
impl PostPollHook for PlanAfterPoll {
    async fn after_poll(&self) {
        if let Err(e) = self.scheduler.run_once(self.clock.now()).await {
            tracing::warn!(error = %e, "planner pass after poll failed");
        }
    }
}

/// Wakes the reset check when a hard quota lock is installed: the pool the
/// account served may have just run out.
struct NudgeOnHardLock(std::sync::Weak<AutoConsumeScheduler>);

impl LockObserver for NudgeOnHardLock {
    fn on_change(&self, change: LockChange<'_>) {
        if let LockChange::Installed { lock, .. } = change
            && lock.kind == LockKind::Hard
            && let Some(s) = self.0.upgrade()
        {
            s.nudge();
        }
    }
}

/// Import bootstrap secrets from the config file into the vault and make sure
/// every configured account has a storage row.
fn seed_storage(cfg: &RouterConfig, db: &Database, vault: &Vault) -> anyhow::Result<()> {
    for p in &cfg.api_providers {
        db.upsert_api_provider_meta(&p.id, p.dialect.as_str(), &p.base_url)?;
        for key in &p.api_keys {
            db.add_api_provider_key(vault, &p.id, key)?;
        }
    }
    for a in &cfg.accounts {
        if db.get_account(&a.id)?.is_none() {
            db.upsert_account(&a.id, a.provider, &a.label, "pending")?;
        }
    }
    for m in &cfg.models {
        db.save_model_route(m)?;
    }
    Ok(())
}

/// Restore persisted quota buckets into the live graph so routing is informed
/// before the first poll completes. They keep the time they were read: an old
/// number is no fresh poll, so it neither lifts the hold after a reset nor
/// counts as a new reading. An account restored for its sign-in or
/// verification flag alone counts as never polled.
fn restore_quotas(
    cfg: &RouterConfig,
    db: &Database,
    pool: &ModelPoolRouter,
    clock: &SharedClock,
) -> anyhow::Result<()> {
    for a in &cfg.accounts {
        let buckets = db.load_buckets(&a.id)?;
        let rec = db.get_account(&a.id)?;
        let status = rec.as_ref().map(|r| r.status.as_str()).unwrap_or("pending");
        // Verification seen live is latched apart from the status, which an
        // account toggle may have rewritten since.
        let validation = status == "validation_required"
            || pill_router_acp::validation::validation_latched_at(db, &a.id)?.is_some();
        if buckets.is_empty() && status != "needs_signin" && !validation {
            continue;
        }
        let mut q = AccountQuota::restored(&a.id, a.provider, buckets, clock.now());
        q.needs_signin = status == "needs_signin";
        q.validation_required = validation;
        pool.quotas().upsert(q);
    }
    Ok(())
}

/// Restore sticky session bindings from before a restart (so live sessions keep
/// their warm prompt caches) and start recording changes for the flush loop.
/// A failure only costs warm caches, so it is logged, never fatal.
fn restore_affinity(
    cfg: &RouterConfig,
    db: &Database,
    pool: &ModelPoolRouter,
    clock: &SharedClock,
) {
    let ttl = chrono::Duration::seconds(cfg.affinity.session_ttl_secs as i64);
    match db.restore_session_affinity(pool.affinity(), clock.now(), ttl) {
        Ok(0) => {}
        Ok(n) => tracing::info!(restored = n, "restored sticky session bindings"),
        Err(e) => tracing::warn!(error = %e, "could not restore sticky session bindings"),
    }
    pool.affinity().enable_persistence();
}

/// Load discovered models from storage (pruning stale rows first) so they
/// route before the first catalog poll. Never written to the config file. A
/// failure only delays discovered routes until the next poll, so it is
/// logged, never fatal.
fn restore_catalog(cfg: &RouterConfig, db: &Database, pool: &ModelPoolRouter, clock: &SharedClock) {
    match pill_router_core::catalog::restore_catalog(cfg, db, pool.catalog(), clock.now()) {
        Ok(0) => {}
        Ok(n) => tracing::info!(restored = n, "restored discovered models"),
        Err(e) => tracing::warn!(error = %e, "could not restore discovered models"),
    }
}

/// Put back the hard locks (quota exhausted) the lease ledger says were still
/// running when the router stopped, each with its stored end and reason, so
/// a restart does not send every spent account upstream again to find out.
/// Only accounts still configured are restored, and never over a lock
/// already set. Transient locks and session caps are not restored. A failure
/// only costs those re-probes, so it is logged, never fatal.
fn restore_locks(cfg: &RouterConfig, db: &Database, pool: &ModelPoolRouter, clock: &SharedClock) {
    let now = clock.now();
    let stored = match db.running_hard_locks(now) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "could not restore hard locks");
            return;
        }
    };
    let mut restored = 0usize;
    for l in stored {
        if !cfg.accounts.iter().any(|a| a.id == l.account_id) {
            continue;
        }
        let target = match l.model.as_deref() {
            None => account_key(&l.account_id),
            // A model the ledger cleaned is no longer the key it locked.
            Some(m) if !m.is_empty() && !m.chars().any(|c| c.is_whitespace() || c == '[') => {
                account_model_key(&l.account_id, m)
            }
            Some(_) => continue,
        };
        let lock = QuotaLock {
            kind: LockKind::Hard,
            rejected_at: l.rejected_at.min(now),
            until: l.until,
            reason: l.reason,
        };
        if pool.locks().restore(&target, lock, now) {
            restored += 1;
        }
    }
    tracing::info!(restored, "restored hard locks");
}

/// Load operator routing priorities (use first, save for last, rest) so the
/// first request after a restart routes as configured. A failure leaves
/// every account at normal priority; it is logged, never fatal.
fn restore_priorities(db: &Database, pool: &ModelPoolRouter) {
    match pool.priorities().restore_from_db(db) {
        Ok(0) => {}
        Ok(n) => tracing::info!(accounts = n, "restored account routing priorities"),
        Err(e) => tracing::warn!(error = %e, "could not restore account routing priorities"),
    }
}

fn restore_org_refs(db: &Database, pool: &ModelPoolRouter) {
    match pool.orgs().restore_from_db(db) {
        Ok(0) => {}
        Ok(n) => tracing::info!(accounts = n, "restored account organizations"),
        Err(e) => tracing::warn!(error = %e, "could not restore account organizations"),
    }
}

/// Load the quota sizes the router measured before it restarted, so the
/// first plan reads the capacity the last one did. Accounts no longer
/// configured are left out. A failure starts without them; it is logged,
/// never fatal.
fn restore_calibration(
    cfg: &RouterConfig,
    db: &Database,
    calibration: &SharedCalibration,
    clock: &SharedClock,
) {
    let accounts = cfg.accounts.iter().map(|a| a.id.clone()).collect();
    match calibration.restore(db, &accounts, clock.now()) {
        Ok(0) => {}
        Ok(n) => tracing::info!(readings = n, "restored quota size readings"),
        Err(e) => tracing::warn!(error = %e, "could not restore the quota size readings"),
    }
}

/// Write pending sticky session binding changes to storage.
pub fn flush_affinity(db: &Database, pool: &ModelPoolRouter) {
    if let Err(e) = db.flush_session_affinity(pool.affinity()) {
        tracing::warn!(error = %e, "could not persist sticky session bindings");
    }
}

/// How often binding changes are written to storage.
pub const AFFINITY_FLUSH_SECS: u64 = 5;

/// How often (in minutes of the maintenance loop) the usage study tables
/// are compacted.
const USAGE_STUDY_COMPACT_EVERY_MINUTES: u64 = 60;

/// Age out, thin and cap the usage study tables; a failure is logged.
fn compact_usage_study(db: &Database, now: chrono::DateTime<chrono::Utc>) {
    match db.compact_usage_study(now) {
        Ok(c) if c.expired + c.thinned + c.capped > 0 => {
            tracing::info!(
                expired = c.expired,
                thinned = c.thinned,
                capped = c.capped,
                "usage study tables compacted"
            );
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "usage study compaction failed"),
    }
}

/// Open storage + vault and construct every service.
pub fn bootstrap(
    config: ConfigStore,
    clock: SharedClock,
    key: Option<MasterKey>,
) -> anyhow::Result<Services> {
    // No redirects, no ambient proxy env, no address the destination may not
    // reach: upstream calls go exactly where configured.
    let http = OutboundClient::new(Duration::from_secs(10));
    bootstrap_with(config, clock, key, http)
}

/// [`bootstrap`], sending upstream requests through `http`.
pub fn bootstrap_with(
    config: ConfigStore,
    clock: SharedClock,
    key: Option<MasterKey>,
    http: OutboundClient,
) -> anyhow::Result<Services> {
    let cfg = config.current();
    let data_dir = cfg.server.data_dir.clone();
    pill_router_core::layout::create_private_dir(&data_dir)
        .with_context(|| format!("creating {}", data_dir.display()))?;
    // Opening the DB prepares `<data_dir>/{private,homes}` (0700) and moves
    // legacy root-level vault files into `private/`.
    let db = Database::open(&data_dir)?;
    let layout = pill_router_core::layout::DataLayout::of(&data_dir);
    let key = match key {
        Some(k) => k,
        None => MasterKey::load_default(&layout.private, cfg.vault.use_keychain)?,
    };
    let vault = Arc::new(Vault::new(key));
    // Fail closed when the master key no longer matches this data directory.
    vault.verify_canary(&layout.private)?;
    seed_storage(&cfg, &db, &vault)?;

    let pool = Arc::new(ModelPoolRouter::new(clock.clone()));
    // Usage study: every lock install and early release on an account is
    // written to the lease ledger. The ledger steers routing in two places
    // only: account health (`[health]`, from its `lease` / `feedback` /
    // `limit` rows) and these router `lock` / `unlock` rows, which decide
    // which hard locks are put back at the next start (`restore_locks`).
    pool.locks().add_observer(Arc::new(
        pill_router_core::usage_study::LedgerLockRecorder::new(db.clone(), clock.clone()),
    ));
    // Grant feedback: a sign-in or removal that clears an account's locks
    // forgets its `invalid_argument` counts at once.
    let invalid_argument = crate::grants::InvalidArgumentTracker::shared();
    pool.locks()
        .add_observer(Arc::new(crate::grants::InvalidArgumentLockObserver::new(
            invalid_argument.clone(),
            clock.clone(),
        )));
    restore_quotas(&cfg, &db, &pool, &clock)?;
    restore_affinity(&cfg, &db, &pool, &clock);
    restore_catalog(&cfg, &db, &pool, &clock);
    restore_locks(&cfg, &db, &pool, &clock);
    restore_priorities(&db, &pool);
    restore_org_refs(&db, &pool);
    // Accounts the poller never reaches (disabled, needing sign-in, pollers
    // off) still list the plan their stored credential knows.
    let filled = backfill_plan_tiers_from_vault(&config, &db, &vault);
    if filled > 0 {
        tracing::info!(filled, "filled blank plan tiers from stored credentials");
    }
    // Emails the stored credentials already carry (no network call).
    let emails = backfill_emails_from_vault(&config, &db, &vault);
    if emails > 0 {
        tracing::info!(
            filled = emails,
            "filled account emails from stored credentials"
        );
    }

    let harness = Arc::new(
        HarnessManager::new(config.clone(), db.clone(), vault.clone(), data_dir.clone())
            .with_prompt_caps(pool.prompt_caps().clone())
            .with_cli_versions(pool.cli_versions().clone()),
    );
    let acp = AcpRouter::new(config.clone(), pool.clone(), db.clone(), harness.clone());
    let mut pollers = PollerLoop::default_pollers(&config, &data_dir, http.clone(), &db, &vault);
    PollerLoop::add_harness_pollers(&mut pollers, &harness);
    let poller = Arc::new(PollerLoop::new(
        config.clone(),
        pool.clone(),
        db.clone(),
        vault.clone(),
        pollers.clone(),
    ));
    // Stored ones are named as the config loads.
    for why in pill_router_acp::signin::env_token_url_problems(|k| std::env::var(k).ok()) {
        tracing::warn!("{why}; requests to it are refused");
    }
    // One single-flight token refresher shared by pollers, redeemers and the
    // opt-in HTTP OAuth executors; rotated tokens are persisted to the vault.
    let oauth_refresher = OAuthRefresher::new(
        config.clone(),
        db.clone(),
        vault.clone(),
        data_dir.clone(),
        http.clone(),
        // `[signin]` + environment, re-read on every use (hot reload safe).
        SigninSettingsSource::ConfigAndEnv,
    );
    // A live harness rotates its own token: no proactive refresh under it.
    let live = Arc::downgrade(&harness);
    oauth_refresher.set_live_probe(Arc::new(move |id: &str| {
        live.upgrade().is_some_and(|h| h.is_live(id))
    }));
    // A Grok CLI is the only one that renews its account's token: it is asked
    // to when a request is about to go to xAI with one that ends soon.
    let clis = Arc::downgrade(&harness);
    oauth_refresher.set_cli_renewal(Arc::new(move |id: String| {
        let harness = clis.upgrade();
        Box::pin(async move {
            let harness = harness
                .ok_or_else(|| pill_router_core::CoreError::Invalid("shutting down".into()))?;
            pill_router_acp::grok::renew_sign_in(&harness, &id).await
        })
    }));
    let refresher: Arc<dyn CredentialRefresher> = Arc::new(oauth_refresher);
    poller.set_refresher(refresher.clone());
    let signin = Arc::new(SigninManager::new(
        config.clone(),
        db.clone(),
        vault.clone(),
        pool.clone(),
        data_dir.clone(),
        http.clone(),
        SigninSettingsSource::ConfigAndEnv,
        pollers,
    ));

    let mut deps = ProxyDeps::new(
        config.clone(),
        pool.clone(),
        db.clone(),
        vault.clone(),
        clock.clone(),
    );
    deps.backend = Some(Arc::new(AcpBackend::new(acp.clone())));
    deps.http = Some(http.clone());
    deps.refresher = Some(refresher.clone());
    // Stopping the harnesses to exit marks the proxy too: what that cuts is
    // the router's own doing, never the upstream's.
    deps.shutdown = Some(harness.shutdown_flag().clone());
    let proxy = ProxyState::new(deps);
    // A token xAI refused directly: the ordinary check asks the account's CLI,
    // which then renews its sign-in or gives it up.
    let checks = Arc::downgrade(&poller);
    proxy.set_account_check(Arc::new(move |id: &str| {
        if let Some(poller) = checks.upgrade() {
            let id = id.to_string();
            tokio::spawn(async move {
                let _ = poller.account_health_check(&id).await;
            });
        }
    }));

    let executor = Arc::new(
        RedemptionExecutor::new(db.clone())
            .with_priorities(pool.priorities().clone())
            .with_health(pool.health().clone())
            .with_probe(Arc::new(PollerGrantProbe {
                poller: poller.clone(),
            }))
            .with_redeemer(
                SubscriptionProvider::ClaudeCode,
                Arc::new(
                    AnthropicRedeemer::new(http.clone(), config.clone(), db.clone(), vault.clone())
                        .with_refresher(refresher.clone())
                        .with_orgs(pool.orgs().clone()),
                ),
            )
            .with_redeemer(
                SubscriptionProvider::Codex,
                Arc::new(
                    OpenAiRedeemer::new(http.clone(), config.clone(), db.clone(), vault.clone())
                        .with_refresher(refresher.clone()),
                ),
            ),
    );

    let catalog_sync = Arc::new(
        CatalogSync::new(
            config.clone(),
            db.clone(),
            pool.clone(),
            vault.clone(),
            poller.clone(),
        )
        .with_http(http.clone()),
    );

    // Account health: restored into the routing board before any request,
    // re-evaluated on its own loop (`serve`), probed through the harness.
    let health = Arc::new(pill_router_acp::health::HealthMonitor::new(
        config.clone(),
        db.clone(),
        pool.clone(),
        Arc::new(pill_router_acp::health::HarnessProber {
            harness: harness.clone(),
        }),
    ));
    match health.restore() {
        Ok(n) if n > 0 => tracing::info!(accounts = n, "restored account health flags"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "could not restore account health"),
    }
    {
        let health = Arc::downgrade(&health);
        let catalog_sync = Arc::downgrade(&catalog_sync);
        signin.set_on_signed_in(Arc::new(
            move |id: &str, now: chrono::DateTime<chrono::Utc>| {
                if let Some(h) = health.upgrade()
                    && let Err(e) = h.start_epoch(id, now)
                {
                    tracing::warn!(account = %id, error = %e, "could not start a health epoch");
                }
                // A fresh sign-in: the next catalog pass probes the account
                // again rather than waiting out its failed-probe backoff.
                if let Some(s) = catalog_sync.upgrade() {
                    s.clear_probe_backoff(id);
                }
            },
        ));
    }

    // Before anything can plan: the scheduler and every view share it.
    let calibration = SharedCalibration::new(32);
    restore_calibration(&cfg, &db, &calibration, &clock);
    let control = Arc::new(ControlPlane {
        config: config.clone(),
        db: db.clone(),
        vault: vault.clone(),
        clock: clock.clone(),
        router: pool.clone(),
        ledger: proxy.ledger.clone(),
        proxy: proxy.clone(),
        executor: executor.clone(),
        signin: signin.clone(),
        poller: poller.clone(),
        catalog_sync: catalog_sync.clone(),
        model_directory: pill_router_acp::ModelDirectory::new(http.clone(), clock.clone()),
        harness: harness.clone(),
        data_dir,
        calibration: calibration.clone(),
        scheduler: std::sync::OnceLock::new(),
        priority_writes: std::sync::Mutex::new(()),
        stored_routes: std::sync::Mutex::new(()),
        health: health.clone(),
        estimates_cache: Default::default(),
        plan_cache: Default::default(),
    });
    control.plan_cache.set_owner(Arc::downgrade(&control));
    let source: Arc<dyn PlannerInputSource> = control.clone();
    let scheduler = Arc::new(AutoConsumeScheduler::with_calibration(
        source,
        executor,
        Some(pool.hints().clone()),
        calibration,
    ));
    let _ = control.scheduler.set(Arc::downgrade(&scheduler));
    // Banked resets are spent just in time: a hard quota lock may have just
    // emptied a pool, and a request turned away for lack of capacity says
    // one is out. Either wakes the reset check now, not at its next tick.
    pool.locks()
        .add_observer(Arc::new(NudgeOnHardLock(Arc::downgrade(&scheduler))));
    {
        let scheduler = Arc::downgrade(&scheduler);
        proxy.set_capacity_miss_hook(Arc::new(move || {
            if let Some(s) = scheduler.upgrade() {
                s.nudge();
            }
        }));
    }
    poller.set_hook(Arc::new(PlanAfterPoll {
        scheduler: scheduler.clone(),
        clock: clock.clone(),
    }));
    let auth = AuthState::new(config.clone(), db.clone(), vault.clone(), clock.clone())
        .context("reading the stored portal sign-outs")?;
    {
        let auth = auth.clone();
        proxy.set_subscription_gate(Arc::new(move || crate::guard::subscription_refusal(&auth)));
    }
    // Every ACP prompt (HTTP, WebSocket frame, stdio) is admitted per caller.
    acp.set_caller_policy(Arc::new(auth.clone()));

    Ok(Services {
        config,
        db,
        vault,
        clock,
        pool,
        proxy,
        harness,
        acp,
        poller,
        catalog_sync,
        signin,
        control,
        scheduler,
        auth,
        http,
        invalid_argument,
    })
}

/// Compose the full HTTP surface with the three independent auth gates.
pub fn build_router(s: &Services) -> Router {
    // The limit the data plane's 413 text and inline media cap read too.
    let max_body = s.proxy.body_limit;
    let feedback_log = crate::grants::FeedbackLog::shared();
    let grants = crate::grants::router(crate::grants::GrantState {
        config: s.config.clone(),
        db: s.db.clone(),
        vault: s.vault.clone(),
        pool: s.pool.clone(),
        harness: s.harness.clone(),
        auth: s.auth.clone(),
        leases: crate::grants::LeaseLedger::shared(),
        http: s.http.clone(),
        project_retry: crate::grants::ProjectRetry::shared(),
        invalid_argument: s.invalid_argument.clone(),
        feedback_log: feedback_log.clone(),
    });
    let data_plane = pill_router_proxy::router(s.proxy.clone())
        .merge(http_router(s.acp.clone()))
        .merge(grants)
        .layer(from_fn_with_state(s.auth.clone(), api_gate))
        .layer(axum::extract::DefaultBodyLimit::max(max_body))
        // Outside the gate and the body limits: feedback 4xx answers the
        // grants handler never saw are logged too.
        .layer(from_fn_with_state(
            crate::grants::FeedbackEdge {
                log: feedback_log,
                pool: s.pool.clone(),
            },
            crate::grants::feedback_edge_log,
        ));

    let mcp = McpServer::new(s.control.clone())
        .router()
        .layer(from_fn_with_state(s.auth.clone(), mcp_gate))
        .layer(axum::extract::DefaultBodyLimit::max(CONTROL_BODY_LIMIT));

    let admin_state = AdminState {
        control: s.control.clone(),
        auth: s.auth.clone(),
    };
    let portal = admin::protected_routes(admin_state.clone())
        .route("/api/{*rest}", get(api_not_found).post(api_not_found))
        .layer(from_fn_with_state(s.auth.clone(), portal_gate))
        .merge(admin::open_routes(admin_state))
        .layer(axum::extract::DefaultBodyLimit::max(CONTROL_BODY_LIMIT));

    let proxy = s.proxy.clone();
    let acp = s.acp.clone();
    Router::new()
        .route(
            "/healthz",
            get(move || {
                let inflight = proxy.inflight.count();
                // Unauthenticated: aggregate counts only, never account ids.
                let harness = acp.harness().metrics();
                let sessions_in_use = acp.total_sessions_in_use();
                async move {
                    axum::Json(json!({
                        "ok": true,
                        "in_flight": inflight,
                        "acp": {
                            "sessions_in_use": sessions_in_use,
                            "draining_count": harness.draining_count,
                            "unclosed_sessions": harness.unclosed_sessions,
                        },
                    }))
                }
            }),
        )
        .merge(data_plane)
        .merge(mcp)
        .merge(portal)
        .fallback(ui::static_handler)
        .layer(from_fn_with_state(s.auth.clone(), guard::browser_guard))
        .layer(tower_http::trace::TraceLayer::new_for_http().make_span_with(request_span))
}

/// The span `tower_http`'s own trace layer opens for a request (name, level,
/// target and fields alike), without the id of a sound file: while the API is
/// open, that id alone protects the clip.
pub fn request_span(req: &axum::extract::Request) -> tracing::Span {
    let path = pill_router_proxy::sound::FILES_PATH;
    let uri = if req.uri().path().starts_with(path) {
        format!("{path}[redacted]")
    } else {
        req.uri().to_string()
    };
    tracing::debug_span!(
        target: "tower_http::trace::make_span",
        "request",
        method = %req.method(),
        uri = %uri,
        version = ?req.version(),
    )
}

/// Body limit for `/api/*` and `/mcp` (control plane stays tight; the data
/// plane uses `server.max_body_bytes`).
pub const CONTROL_BODY_LIMIT: usize = 1024 * 1024;

async fn api_not_found() -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        axum::http::StatusCode::NOT_FOUND,
        axum::Json(json!({"error": {"type": "not_found", "message": "unknown admin endpoint"}})),
    )
        .into_response()
}

/// Resolve the config path: explicit flag, else `./pill-router.toml`. A
/// missing file starts from defaults (written on the first change).
pub fn load_config(path: Option<&Path>) -> anyhow::Result<ConfigStore> {
    let path: PathBuf = path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("pill-router.toml"));
    if path.exists() {
        Ok(ConfigStore::load(&path)?)
    } else {
        tracing::info!(path = %path.display(), "no config file yet; starting with defaults (written on first change)");
        Ok(ConfigStore::new(RouterConfig::default(), Some(path))?)
    }
}

/// Open the configured database the way `serve` does (private data dir,
/// legacy file migration, single-writer lock). Fails with a clear message
/// while a router is running on the same data directory.
pub fn open_database(config: &ConfigStore) -> anyhow::Result<Database> {
    let data_dir = config.current().server.data_dir.clone();
    pill_router_core::layout::create_private_dir(&data_dir)
        .with_context(|| format!("creating {}", data_dir.display()))?;
    match Database::open(&data_dir) {
        Ok(db) => Ok(db),
        Err(pill_router_core::CoreError::AlreadyRunning(lock)) => anyhow::bail!(
            "a pill-router is running on data dir {} (lock {lock}); stop it first, or change the password in the portal",
            data_dir.display()
        ),
        Err(e) => Err(e).with_context(|| format!("opening database in {}", data_dir.display())),
    }
}

/// Persisted thought signatures older than this are pruned.
pub const SIGNATURE_RETENTION_DAYS: i64 = 7;

/// `pill-router serve`. `inherited` is the listening socket this process
/// was handed, taken before the runtime started
/// ([`crate::handover::take_inherited_listener`]).
///
/// Started by a hot-swap upgrade (see [`crate::handover`]) it first checks
/// itself, waits for the old process to let go of the data directory,
/// bootstraps, and accepts on the socket it was handed only once the old
/// process commits.
pub async fn serve(
    config_path: Option<&Path>,
    bind_override: Option<String>,
    inherited: anyhow::Result<Option<std::net::TcpListener>>,
) -> anyhow::Result<()> {
    // Signal handlers first: a SIGUSR2 that arrives while starting must not
    // end the process (its default action).
    let mut signals = Signals::install()?;
    #[cfg(unix)]
    if let Some(incoming) = crate::handover::Incoming::from_env()? {
        return serve_handover(config_path, bind_override, inherited, incoming, signals).await;
    }
    let inherited = inherited?.map(crate::handover::into_tokio).transpose()?;
    let config = load_config(config_path)?;
    let prepared = prepare(config, bind_override, inherited, false).await?;
    let running = prepared.open();
    crate::handover::sd_notify("READY=1");
    running.run(&mut signals).await
}

/// [`serve`] in a process a hot-swap upgrade started. Until the old process
/// commits, this process accepts nothing, records nothing and tells systemd
/// nothing; it exits on an abort, a closed channel or SIGTERM.
#[cfg(unix)]
async fn serve_handover(
    config_path: Option<&Path>,
    bind_override: Option<String>,
    inherited: anyhow::Result<Option<std::net::TcpListener>>,
    mut incoming: crate::handover::Incoming,
    mut signals: Signals,
) -> anyhow::Result<()> {
    let old_pid = incoming.old_pid;
    let prepared = {
        let incoming = &mut incoming;
        let steps = async move {
            let listener = inherited?
                .map(crate::handover::into_tokio)
                .transpose()?
                .ok_or_else(|| {
                    anyhow::anyhow!("started for an upgrade without a listening socket")
                })?;
            let config = load_config(config_path)?;
            preflight(&config, bind_override.as_deref(), &listener).await?;
            incoming.ready_then_wait_released().await?;
            crate::handover::test_prepare_delay().await;
            crate::handover::test_prepare_gate().await?;
            let prepared = prepare(config, bind_override, Some(listener), true).await?;
            incoming.prepared_then_wait_commit().await?;
            Ok::<_, anyhow::Error>(prepared)
        };
        tokio::select! {
            r = steps => r,
            _ = signals.stopped() => Err(anyhow::anyhow!("stopped before the upgrade was committed")),
        }
    };
    let prepared = match prepared {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(old_pid, error = %format!("{e:#}"), "upgrade: this process gives up; the old one serves on");
            incoming.fail(&e).await;
            return Err(e);
        }
    };
    // Committed: the main PID is this process's now.
    let running = prepared.open();
    crate::handover::sd_notify("READY=1");
    tracing::info!(
        old_pid,
        new_pid = std::process::id(),
        "upgrade: this process serves now"
    );
    if let Err(e) = incoming.serving().await {
        tracing::warn!(error = %e, "upgrade: could not tell the old process");
    }
    running.run(&mut signals).await
}

/// Everything [`serve`] runs, once started.
struct Running {
    config: ConfigStore,
    services: Services,
    front: Front,
    background: Option<Background>,
    files: RecordedFiles,
    data_dir: PathBuf,
    /// Where `data_dir` led when it was opened, without links.
    #[cfg_attr(not(unix), allow(dead_code))]
    opened_dir: PathBuf,
    drain: Duration,
}

/// A started router that accepts nothing yet: storage, vault and services
/// open, the listening socket bound (or inherited).
struct Prepared {
    config: ConfigStore,
    services: Services,
    listener: tokio::net::TcpListener,
    /// The address the socket serves (what clients reach).
    served: String,
    data_dir: PathBuf,
    drain: Duration,
    /// The config as this process first read it.
    at_start: Arc<RouterConfig>,
}

/// Open everything up to the first accepted connection. In a process an
/// upgrade started, this runs after the old process released the data
/// directory, and `listener` is the socket it handed over.
async fn prepare(
    config: ConfigStore,
    bind_override: Option<String>,
    inherited: Option<tokio::net::TcpListener>,
    upgrading: bool,
) -> anyhow::Result<Prepared> {
    // Resolve the bootstrap password before touching the data dir, so a
    // conflicting or unreadable setting fails before anything is created.
    // Only the variables are inspected here; a password file is read later,
    // and only while no password is stored.
    let portal_spec = crate::portal_bootstrap::spec_from_env(|k| std::env::var_os(k))?;
    let at_start = config.current();
    let services = bootstrap_after_handover(&config, upgrading).await?;
    let cfg = config.current();
    let outcome = crate::portal_bootstrap::apply(&services.db, portal_spec)?;
    crate::portal_bootstrap::log_outcome(
        &outcome,
        cfg.auth.portal == pill_router_core::config::PortalAuthMode::Password,
        services.db.portal_password_hash().ok().flatten().is_some(),
    );
    let want = bind_override.unwrap_or_else(|| cfg.server.bind.clone());
    let listener = match inherited {
        Some(l) => l,
        None => bind_listener(&want)
            .await
            .with_context(|| format!("binding {want}"))?,
    };
    // The exposure guard follows the socket actually served (an inherited
    // one, or the resolved bind), never only what the config asks for.
    let served = match listener.local_addr() {
        Ok(a) => a.to_string(),
        Err(e) => {
            tracing::warn!(error = %e, "could not read the bound address; the exposure guard uses the configured bind");
            want
        }
    };
    services.auth.set_effective_bind(&served);
    for w in guard::exposure_warnings(&cfg, &served) {
        tracing::warn!("{w}");
    }
    Ok(Prepared {
        drain: Duration::from_secs(cfg.server.drain_timeout_secs),
        data_dir: cfg.server.data_dir.clone(),
        config,
        services,
        listener,
        served,
        at_start,
    })
}

impl Prepared {
    /// Start background work, accept, and record this process's PID and
    /// address.
    fn open(self) -> Running {
        let Prepared {
            config,
            services,
            listener,
            served,
            data_dir,
            drain,
            at_start,
        } = self;
        // A plan change lifts the account's learned model exclusions, also one
        // taken up while this process got ready, or by the watcher's first look.
        let pool = &services.pool;
        pool.lift_exclusions_for_plan_changes(&at_start, &config.current());
        spawn_plan_change_watch(&config, pool.clone());
        // Until the process exits, also while it only drains: a client still
        // connected to it is held to the rules as they are by then.
        spawn_config_watcher(config.clone(), Duration::from_secs(2));
        let background = Background::start(&services, &config);
        let mut front = Front::new(listener, build_router(&services));
        front.accept();
        let files = RecordedFiles::write(&data_dir, &served);
        crate::handover::sweep_stale_status_files(&data_dir);
        tracing::info!(addr = %served, pid = std::process::id(), portal = if ui::portal_built() { "embedded" } else { "fallback" }, "pill-router listening");
        Running {
            opened_dir: data_dir.canonicalize().unwrap_or_else(|_| data_dir.clone()),
            config,
            services,
            front,
            background: Some(background),
            files,
            data_dir,
            drain,
        }
    }
}

/// Checks a process an upgrade started runs before the old process lets
/// go of anything: the doctor's (config, data dir, vault key, harness
/// binaries; read only, beside the running router), the bind (a hot swap
/// keeps the socket, so a changed address needs a restart) and no pending
/// schema migration (never run while the old process still writes).
#[cfg(unix)]
async fn preflight(
    config: &ConfigStore,
    bind_override: Option<&str>,
    listener: &tokio::net::TcpListener,
) -> anyhow::Result<()> {
    // The old process still holds the lock of its own, so one that nobody
    // holds is another: also when that process is too old to compare them. It
    // comes before the doctor, which would create what is missing there.
    let data_dir = config.current().server.data_dir.clone();
    if matches!(crate::upgrade::lock_held(&data_dir), Ok(false)) {
        anyhow::bail!(
            "server.data_dir changed to {}, where no router is running; a hot swap keeps the data directory: restart the router's service instead",
            data_dir.display()
        );
    }
    let path = config.path().filter(|p| p.exists());
    let failed: Vec<String> = crate::doctor::run(path)
        .into_iter()
        .filter(|c| !c.ok)
        .map(|c| format!("{}: {}", c.name, c.detail))
        .collect();
    if !failed.is_empty() {
        anyhow::bail!("preflight failed: {}", failed.join("; "));
    }
    let cfg = config.current();
    let want = bind_override.unwrap_or(&cfg.server.bind);
    let served = listener
        .local_addr()
        .context("reading the inherited socket's address")?;
    if let Some(why) = crate::handover::bind_mismatch(want, served).await {
        anyhow::bail!("{why}");
    }
    let data_dir = cfg.server.data_dir.clone();
    let pending = Database::pending_migrations(&data_dir)
        .with_context(|| format!("reading the schema in {}", data_dir.display()))?;
    if !pending.is_empty() {
        let list: Vec<String> = pending.iter().map(|v| format!("v{v}")).collect();
        anyhow::bail!(
            "the new binary has {} pending database migration(s) ({}); a hot swap never migrates while the old process still writes: run `pill-router upgrade --hard`",
            pending.len(),
            list.join(", ")
        );
    }
    Ok(())
}

/// How long a process an upgrade started retries the data-dir lock the old
/// process just released.
const HANDOVER_LOCK_WAIT: Duration = Duration::from_secs(5);

/// Why no hot swap goes from the data directory `from` to another one, `to`:
/// the new process would serve without the sign-ins and without the record of
/// the resets used.
fn data_dir_changed(from: &Path, to: &Path) -> String {
    format!(
        "server.data_dir changed from {} to {}; a hot swap keeps the data directory, and `pill-router upgrade` looks for the router in the new one: restart the router's service instead (the new directory starts empty unless the data is moved there while the router is stopped)",
        from.display(),
        to.display()
    )
}

/// Whether both paths lead to the same directory, however they are written.
fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Take up what changed in the config since a process an upgrade started read
/// it: the old one still saved settings meanwhile, and opening storage by the
/// earlier config would bring an account or a provider key back that it
/// deleted. Fails, which ends the upgrade, when the file does not load any more
/// or names another data directory than the `checked` one.
fn take_up_changes(config: &ConfigStore, checked: &Path) -> anyhow::Result<()> {
    config
        .refresh()
        .context("the config changed during the upgrade and cannot be loaded")?;
    let now = &config.current().server.data_dir;
    if !same_dir(now, checked) {
        anyhow::bail!(data_dir_changed(checked, now));
    }
    Ok(())
}

/// [`bootstrap`], by the config as it is then ([`take_up_changes`]) and
/// retrying the data-dir lock for a moment after a handover.
async fn bootstrap_after_handover(
    config: &ConfigStore,
    upgrading: bool,
) -> anyhow::Result<Services> {
    let until = std::time::Instant::now() + HANDOVER_LOCK_WAIT;
    let checked = config.current().server.data_dir.clone();
    loop {
        if upgrading {
            take_up_changes(config, &checked)?;
        }
        match bootstrap(config.clone(), pill_router_core::system_clock(), None) {
            Ok(s) => return Ok(s),
            Err(e)
                if upgrading
                    && std::time::Instant::now() < until
                    && matches!(
                        e.downcast_ref::<pill_router_core::CoreError>(),
                        Some(pill_router_core::CoreError::AlreadyRunning(_))
                    ) =>
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// How a hot-swap attempt ended for this process.
#[cfg(unix)]
enum Swap {
    /// A new process serves; this one drained: exit.
    Done,
    /// This process serves on.
    ServeOn,
    /// A stop was asked for during the attempt: shut down.
    Stop,
    /// The new process died (by a signal or non-zero) while this one
    /// drained, with no stop under way: exit non-zero, so the service
    /// manager sees its main process fail and restarts the router.
    ChildDied(String),
}

/// The new process died while this one drains: log it and, under systemd,
/// make this process the main process again (confirmed with `BARRIER=1`,
/// bounded), so its non-zero exit is what systemd sees and restarts on.
#[cfg(unix)]
async fn take_main_pid_back(pid: u32, new_pid: u32, why: &str) {
    tracing::warn!(
        old_pid = pid,
        new_pid,
        status = why,
        "upgrade: the new process died while this one drained; exiting non-zero so the service manager restarts the router"
    );
    if std::env::var_os("NOTIFY_SOCKET").is_none_or(|v| v.is_empty()) {
        tracing::warn!(
            pid,
            "upgrade: no NOTIFY_SOCKET; the supervisor sees this process's exit only"
        );
        return;
    }
    match crate::handover::hand_main_pid(pid).await {
        Ok(()) => tracing::info!(pid, "upgrade: took the service's main process back"),
        Err(e) => {
            tracing::warn!(pid, error = %e, "upgrade: could not take the service's main process back")
        }
    }
}

impl Running {
    async fn run(mut self, signals: &mut Signals) -> anyhow::Result<()> {
        #[cfg(unix)]
        let supervisor = crate::handover::Supervisor::detect();
        #[cfg(unix)]
        let exec = crate::handover::ExecPlan::current();
        signals.set_data_dir(&self.data_dir);
        signals.set_stop_mark(self.services.harness.shutdown_flag());
        while let SignalEvent::Upgrade = signals.next().await {
            #[cfg(unix)]
            {
                // One request per `upgrade` command; one runs at a time.
                let mut pending = crate::handover::Request::take_pending(&self.data_dir);
                let request = (!pending.is_empty()).then(|| pending.remove(0));
                for r in &pending {
                    crate::handover::StatusWriter::new(&self.data_dir, Some(r))
                        .refuse("an upgrade is already running");
                }
                let swap = self
                    .hot_swap(request, supervisor, exec.as_ref(), signals)
                    .await;
                signals.upgrade_done();
                match swap {
                    Swap::Done => return Ok(()),
                    Swap::ServeOn => {}
                    Swap::Stop => break,
                    Swap::ChildDied(why) => {
                        anyhow::bail!(
                            "the new process died while this one drained ({why}); exiting so the service manager restarts the router"
                        )
                    }
                }
            }
        }
        tracing::info!("shutdown requested; draining in-flight streams");
        let stop_began = tokio::time::Instant::now();
        let exit_by = stop_exit_by(stop_began, self.drain);
        // From here on nothing this process may lose holds the exit up. A
        // sign-in token being saved still gets its whole wait (another 5 s
        // with the database locked), even past the budget: losing a rotated
        // one signs the account out.
        self.services.db.set_exit_deadline(exit_by.into_std());
        let saver = DrainSaver::start(
            &self.services.db,
            Some(self.services.pool.affinity().clone()),
            exit_by,
        );
        // The background work stops beside the drain, not after it.
        let mut background = self
            .background
            .take()
            .map(|bg| tokio::spawn(bg.stop(exit_by)));
        let front = std::mem::replace(&mut self.front, Front::closed());
        let conns = front.conns.clone();
        let end = front
            .drain(
                self.drain,
                true,
                std::future::pending(),
                self.drain,
                DrainDeadline::Stop,
                |_, _| None,
            )
            .await;
        if !end.all {
            warn_cut_short(&self.services, &conns, end.deadline);
        } else if let Some(bg) = background.take() {
            // Nobody waits for an answer: a pass in progress may finish
            // before its harness goes.
            let _ = bg.await;
        }
        self.services.harness.shutdown().await;
        // The answers to what that cut go out, inside the stop budget.
        self.finish_cut(&conns, |now| term_flush_until(stop_began, self.drain, now))
            .await;
        // Still going only when the drain was shorter than its grace.
        if let Some(bg) = background {
            let _ = bg.await;
        }
        saver.finish().await;
        flush_affinity(&self.services.db, &self.services.pool);
        self.services.db.finish_exit_writes();
        drop(self.files);
        Ok(())
    }

    /// The new process is the router now, or (`false`) no longer.
    #[cfg(unix)]
    fn set_handed_over(&self, handed_over: bool) {
        // From the commit on every response closes its connection, so clients
        // reconnect (to the new process) between requests, never mid-one. The
        // first to be set and the last to be taken back: a refusal under rules
        // this process cannot know must never keep its connection.
        if handed_over {
            self.front.set_phase(ConnPhase::Draining);
        }
        // The new process saves settings from here on.
        self.config.set_handed_over(handed_over);
        if !handed_over {
            self.front.set_phase(ConnPhase::Open);
        }
    }

    /// The last steps before the exit, once the harnesses are stopped: the
    /// answers to the requests that cut go out, then those still running (a
    /// direct HTTP upstream is never stopped) get their rows. `until` says
    /// when a step starting now must end.
    async fn finish_cut(
        &self,
        conns: &Arc<watch::Sender<usize>>,
        until: impl Fn(tokio::time::Instant) -> tokio::time::Instant,
    ) {
        flush_cut_answers(conns, until(tokio::time::Instant::now())).await;
        let proxy = &self.services.proxy;
        proxy
            .record_cut_requests(until(tokio::time::Instant::now()))
            .await;
    }

    /// After [`Self::finish_cut`], at an old process's exit from a swap: the
    /// requests still running record what they cost as the runtime drops
    /// them. With no stop, whose earlier deadline counts, they get as long
    /// together as the cut rows did: a database in use never holds the exit
    /// up for each of them.
    #[cfg(unix)]
    fn time_last_rows(&self) {
        let rows_by = std::time::Instant::now() + CUT_ANSWER_GRACE;
        self.services.db.set_exit_deadline(rows_by);
        self.services.db.finish_exit_writes();
    }

    /// Why a new process would not open the data directory this one has, by
    /// the config file as it is now. It only reads the file: to take the
    /// change up is for [`SwapHooks::release`], which looks for a new plan in
    /// it. `None` too when the file does not say: a new process that starts
    /// then refuses the config itself.
    #[cfg(unix)]
    fn data_dir_moved(&self) -> Option<String> {
        let (now, _) = crate::upgrade::read_data_dir(self.config.path()?).ok()?;
        let same = match now.canonicalize() {
            Ok(now) => now == self.opened_dir,
            Err(_) => false,
        };
        (!same).then(|| data_dir_changed(&self.data_dir, &now))
    }

    /// One hot-swap upgrade.
    #[cfg(unix)]
    async fn hot_swap(
        &mut self,
        request: Option<crate::handover::Request>,
        supervisor: crate::handover::Supervisor,
        exec: Result<&crate::handover::ExecPlan, &anyhow::Error>,
        signals: &mut Signals,
    ) -> Swap {
        use crate::handover::{self, Outcome, Phase, StatusWriter};
        let mut status = StatusWriter::new(&self.data_dir, request.as_ref());
        let timeout = request
            .as_ref()
            .map(|r| r.timeout())
            .unwrap_or(handover::DEFAULT_TIMEOUT);
        let pid = std::process::id();
        if let Some(why) = supervisor.refusal() {
            tracing::warn!(pid, "upgrade: refused: {why}");
            status.refuse(why);
            return Swap::ServeOn;
        }
        let plan = match exec {
            Ok(p) => p,
            Err(e) => {
                let why = format!("cannot tell which binary to start: {e:#}");
                tracing::warn!(pid, "upgrade: refused: {why}");
                status.refuse(&why);
                return Swap::ServeOn;
            }
        };
        if let Some(why) = self.data_dir_moved() {
            tracing::warn!(pid, "upgrade: refused: {why}");
            status.refuse(&why);
            return Swap::ServeOn;
        }
        let Some(listener) = self.front.listener.as_ref() else {
            status.refuse("the listener is closed");
            return Swap::ServeOn;
        };
        let spawned = match handover::spawn(plan, listener) {
            Ok(s) => s,
            Err(e) => {
                let why = format!("could not start {}: {e:#}", plan.program.display());
                tracing::warn!(pid, "upgrade: {why}");
                status.update(|s| {
                    s.phase = Some(Phase::Failed);
                    s.error = Some(why);
                });
                return Swap::ServeOn;
            }
        };
        let handover::Spawned {
            mut child,
            pid: new_pid,
            mut control,
        } = spawned;
        tracing::info!(old_pid = pid, new_pid, binary = %plan.program.display(), timeout_secs = timeout.as_secs(), "upgrade: started the new process");
        status.update(|s| {
            s.phase = Some(Phase::Spawned);
            s.new_pid = Some(new_pid);
            s.binary = Some(plan.program.display().to_string());
        });
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let outcome = {
            let mut hooks = SwapHooks { running: self };
            let swap = handover::coordinate(
                &mut control,
                &mut child,
                new_pid,
                &mut hooks,
                timeout,
                &mut status,
                &mut stop_rx,
            );
            tokio::pin!(swap);
            loop {
                tokio::select! {
                    out = &mut swap => break out,
                    // Further SIGUSR2s are answered (refused) by `Signals`;
                    // SIGTERM aborts before the commit, then shuts down.
                    ev = signals.interrupt() => {
                        if ev == Interrupt::Stop && !*stop_tx.borrow() {
                            tracing::info!(pid, new_pid, "upgrade: stop requested during the upgrade");
                            let _ = stop_tx.send(true);
                        }
                    }
                }
            }
        };
        let stopping = *stop_tx.borrow();
        match outcome {
            Outcome::Failed { stopping: true, .. } => Swap::Stop,
            Outcome::Failed { .. } => Swap::ServeOn,
            Outcome::Serving => {
                // Responses close their connections since the commit; idle
                // ones close at the drain deadline (at once on a stop).
                let drained_from = std::time::Instant::now();
                let front = std::mem::replace(&mut self.front, Front::closed());
                let conns = front.conns.clone();
                let stop_seen = std::sync::atomic::AtomicBool::new(false);
                let (db, stop_drain) = (self.services.db.clone(), self.drain);
                let saver = std::sync::OnceLock::new();
                // A stop bounds the last database writes too, from its own
                // arrival. The bindings went with the handover: the new
                // process has its own by now, never to be overwritten here.
                let bound_writes = |from: tokio::time::Instant| {
                    let exit_by = stop_exit_by(from, stop_drain);
                    db.set_exit_deadline(exit_by.into_std());
                    saver.get_or_init(|| DrainSaver::start(&db, None, exit_by));
                };
                let stop = async {
                    signals.stopped().await;
                    bound_writes(tokio::time::Instant::now());
                    stop_seen.store(true, std::sync::atomic::Ordering::SeqCst);
                };
                // The swap drain (read now, so a reload applies to the next
                // swap) gives slow replies in flight time to finish here; a
                // stop, already seen or arriving during it, leaves at most
                // the stop drain, so the unit still stops in time.
                let swap_drain =
                    Duration::from_secs(self.config.current().server.swap_drain_timeout_secs);
                let drain_began = tokio::time::Instant::now();
                if stopping {
                    bound_writes(drain_began);
                }
                let (timeout, deadline) = if stopping {
                    (self.drain, DrainDeadline::Stop)
                } else {
                    (swap_drain, DrainDeadline::Swap)
                };
                let inflight = self.services.proxy.inflight.clone();
                // A connection kept alive brings a last request here, however
                // late in the drain: it gets the swap drain from its start.
                let owed = |from: tokio::time::Instant, limit: tokio::time::Instant| {
                    if stopping {
                        return None;
                    }
                    let late = inflight.started_between(from.into_std(), limit.into_std())?;
                    Some(Owed {
                        requests: late.requests,
                        until: tokio::time::Instant::from_std(late.newest) + swap_drain,
                    })
                };
                let drain = front.drain(timeout, stopping, stop, self.drain, deadline, owed);
                tokio::pin!(drain);
                // The new process is still this one's child until this one
                // exits: systemd cannot see it die, so this process watches.
                // Limit: a second upgrade inside this drain makes the new
                // process a parent in turn. If it then dies abnormally during
                // its own drain, this process takes the main PID back from
                // the healthy grandchild and exits non-zero: the unit
                // restarts (a short outage, never a dead unit).
                // `watching` ends at the first answer of `wait()`; `reaped`
                // only when that answer was an exit status (the child is
                // gone), never on a failed wait.
                let mut watching = true;
                let mut reaped = false;
                let end = loop {
                    tokio::select! {
                        // The drain first: a stop that arrives with the
                        // child's exit is seen before that exit is judged.
                        biased;
                        end = &mut drain => break end,
                        status = child.wait(), if watching => {
                            watching = false;
                            match status {
                                Ok(status) => {
                                    reaped = true;
                                    let stop_now = stopping
                                        || stop_seen.load(std::sync::atomic::Ordering::SeqCst);
                                    if let Some(why) = handover::crashed_while_draining(&status, stop_now) {
                                        take_main_pid_back(pid, new_pid, &why).await;
                                        self.services.proxy.inflight.log_running();
                                        self.services.harness.shutdown().await;
                                        self.finish_cut(&conns, |now| now + CUT_ANSWER_GRACE).await;
                                        self.time_last_rows();
                                        return Swap::ChildDied(why);
                                    }
                                    tracing::info!(old_pid = pid, new_pid, %status, "upgrade: the new process exited while this one drains; draining on");
                                }
                                // Not seen exiting, so not reaped either: the
                                // drain goes on, and the child is left below.
                                Err(e) => {
                                    tracing::warn!(old_pid = pid, new_pid, error = %e, "upgrade: cannot watch the new process; draining on");
                                }
                            }
                        }
                    }
                };
                if !reaped {
                    // Not reaped (still running, or a failed wait): nothing
                    // watches the new process from here to this process's
                    // exit (harness shutdown takes up to seconds).
                    // Dropping tokio's `Child` would reap it, or queue it as
                    // an orphan the runtime reaps, so a death in that window
                    // would again be this process's to see, not systemd's.
                    // Forgotten, it is never waited on: a death stays a zombie,
                    // is re-parented to systemd when this process exits, and
                    // systemd reaps it and acts on its status.
                    std::mem::forget(child);
                }
                if !end.all {
                    warn_cut_short(&self.services, &conns, end.deadline);
                }
                self.services.harness.shutdown().await;
                // The answers to what that cut go out. With no stop, nothing
                // times this process (systemd's main PID is the new one);
                // after a stop, only inside the stop budget.
                self.finish_cut(&conns, |now| match (stopping, end.stop_at) {
                    (true, _) => term_flush_until(drain_began, self.drain, now),
                    (false, Some(at)) => term_flush_until(at, self.drain, now),
                    (false, None) => now + CUT_ANSWER_GRACE,
                })
                .await;
                // Only a stop leaves any rows.
                if let Some(saver) = saver.get() {
                    saver.finish().await;
                }
                self.time_last_rows();
                tracing::info!(
                    old_pid = pid,
                    new_pid,
                    ms = drained_from.elapsed().as_millis() as u64,
                    all_finished = end.all,
                    deadline = end.deadline.as_str(),
                    "upgrade: old drained"
                );
                handover::test_exit_delay().await;
                Swap::Done
            }
        }
    }
}

/// The old process's turns of a handover against the live services.
#[cfg(unix)]
struct SwapHooks<'a> {
    running: &'a mut Running,
}

#[cfg(unix)]
impl crate::handover::Handover for SwapHooks<'_> {
    fn check(&mut self) -> Result<(), String> {
        self.running.data_dir_moved().map_or(Ok(()), Err)
    }

    async fn release(&mut self) {
        let r = &mut *self.running;
        // The new process started with a plan edited just before the upgrade
        // and sees no change, so its lifts are made here, while they still
        // count. A file that does not load is the watcher's to log.
        let before = r.config.current();
        if matches!(r.config.refresh(), Ok(true)) {
            tracing::info!("config reloaded");
            let pool = &r.services.pool;
            pool.lift_exclusions_for_plan_changes(&before, &r.config.current());
        }
        // Background work first (a pass in progress finishes), while
        // connections are still accepted; then stop the accept loop only:
        // open connections keep being served as before.
        if let Some(bg) = r.background.take() {
            bg.stop(tokio::time::Instant::now() + BACKGROUND_STOP_GRACE)
                .await;
        }
        r.front.stop_accepting();
        let db = r.services.db.clone();
        let pool = r.services.pool.clone();
        let _ = tokio::task::spawn_blocking(move || {
            flush_affinity(&db, &pool);
            db.release_lock();
        })
        .await;
    }

    async fn commit(&mut self, new_pid: u32) -> Result<(), String> {
        // The main PID moves first, and in a systemd service only once
        // systemd confirmed it: otherwise the unit would stop with this
        // process, the new one included.
        if let Err(e) = crate::handover::hand_main_pid(new_pid).await {
            if crate::handover::in_systemd_service() {
                return Err(format!(
                    "systemd did not confirm process {new_pid} as the service's main process ({e})"
                ));
            }
            tracing::warn!(new_pid, error = %e, "upgrade: the notify socket did not confirm the new main process; going on (not a systemd service)");
        }
        self.running.set_handed_over(true);
        Ok(())
    }

    async fn resume(&mut self, committed: bool, stopping: bool) {
        let r = &mut *self.running;
        crate::handover::relock(&r.services.db).await;
        r.files.rewrite();
        if committed {
            r.set_handed_over(false);
        }
        if !stopping {
            // Accept again before taking the main PID back: that waits on
            // systemd (`BARRIER=1`, up to 5 s), and new connections would
            // queue meanwhile.
            r.background = Some(Background::start(&r.services, &r.config));
            r.front.accept();
        }
        if committed {
            let pid = std::process::id();
            if let Err(e) = crate::handover::hand_main_pid(pid).await {
                tracing::warn!(pid, error = %e, "upgrade: could not take the service's main process back");
            }
        }
    }
}

/// How long stopping the background work waits for a pass in progress
/// (a poll, a planner pass) before cutting it off.
const BACKGROUND_STOP_GRACE: Duration = Duration::from_secs(5);

/// Work `serve` runs beside the HTTP surface. A hot-swap upgrade stops it
/// before the new process takes over, and starts it again when the
/// upgrade fails.
struct Background {
    stop: watch::Sender<bool>,
    /// Stop between passes.
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Background {
    fn start(services: &Services, config: &ConfigStore) -> Background {
        let cfg = config.current();
        let (stop, stop_rx) = watch::channel(false);
        let mut tasks = Vec::new();
        // An account just reset is polled at once, not at the next interval.
        // First: it must be listening before a pass can tell of a reset.
        tasks.push(crate::recheck::spawn(
            services,
            crate::recheck::RECHECK_TRIES,
            stop_rx.clone(),
        ));
        if cfg.pollers.enabled {
            tasks.push(services.poller.clone().spawn(stop_rx.clone()));
        }
        // Model discovery: a first pass right away (in the background, never
        // delaying startup), then every `catalog.poll_interval_secs`. Each pass
        // checks `catalog.enabled`, so the switch applies without a restart.
        // Like quota polling, it never runs in the background while
        // `pollers.enabled = false` (a manual refresh still works).
        if cfg.pollers.enabled {
            tasks.push(services.catalog_sync.clone().spawn(stop_rx.clone()));
        }
        // The just-in-time reset check runs at least every minute (and on
        // every quota poll, hard lock and capacity miss).
        tasks.push(
            services.scheduler.clone().spawn_until(
                Duration::from_secs(
                    cfg.planner
                        .interval_secs
                        .clamp(30, pill_router_planner::JIT_CHECK_MAX_INTERVAL_SECS),
                ),
                stop_rx.clone(),
            ),
        );
        // Account health: evaluated every `[health] interval_secs`; automatic
        // probes follow `[health] probe`.
        tasks.push(services.control.health.clone().spawn(stop_rx.clone()));
        tasks.push(spawn_maintenance(services, config, stop_rx.clone()));
        tasks.push(spawn_affinity_flusher(services, stop_rx));
        Background { stop, tasks }
    }

    /// Stop, cutting off a pass still going after [`BACKGROUND_STOP_GRACE`],
    /// or at `by` when that is sooner.
    async fn stop(self, by: tokio::time::Instant) {
        let _ = self.stop.send(true);
        let deadline = by.min(tokio::time::Instant::now() + BACKGROUND_STOP_GRACE);
        for mut t in self.tasks {
            if tokio::time::timeout_at(deadline, &mut t).await.is_err() {
                t.abort();
                let _ = t.await;
            }
        }
    }
}

/// Wait `d`, or until `stop` turns true (`false` then).
async fn sleep_unless_stopped(d: Duration, stop: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(d) => true,
        r = stop.wait_for(|s| *s) => r.is_err(),
    }
}

/// Minute-by-minute upkeep: usage study compaction, the warning of logins
/// that end soon and the sweep of homes without an account (at start and
/// hourly), affinity, signature and idle-session pruning. A chore that panics is over until its next turn, and
/// the others run all the same.
fn spawn_maintenance(
    services: &Services,
    config: &ConfigStore,
    mut stop: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let pool = services.pool.clone();
    let acp = services.acp.clone();
    let config = config.clone();
    let signatures = services.proxy.signatures.clone();
    let db = services.db.clone();
    let data_dir = services.harness.data_dir().to_path_buf();
    tokio::spawn(async move {
        let mut minutes: u64 = 0;
        loop {
            // At start and hourly.
            if minutes.is_multiple_of(USAGE_STUDY_COMPACT_EVERY_MINUTES) {
                let (study, now) = (db.clone(), pool.now());
                blocking_chore("compacting the usage study", move || {
                    compact_usage_study(&study, now)
                })
                .await;
                let (logins, pool) = (db.clone(), pool.clone());
                let accounts = config.clone();
                blocking_chore("warning of logins that end soon", move || {
                    warn_of_login_ends(&logins, &accounts, &pool)
                })
                .await;
                // By the real time, as file times are.
                let (config, db, data_dir) = (config.clone(), db.clone(), data_dir.clone());
                let stop = stop.clone();
                blocking_chore("the sweep of homes without an account", move || {
                    let (now, stopped) = (SystemTime::now(), || *stop.borrow());
                    sweep_ownerless_homes(&config, &db, &data_dir, now, &stopped);
                })
                .await;
            }
            minutes = minutes.wrapping_add(1);
            if !sleep_unless_stopped(Duration::from_secs(60), &mut stop).await {
                return;
            }
            contain("pruning session affinity", async {
                let ttl =
                    chrono::Duration::seconds(config.current().affinity.session_ttl_secs as i64);
                pool.affinity().prune(pool.now(), ttl);
                if let Err(e) = db.prune_session_affinity(pool.now() - ttl) {
                    tracing::warn!(error = %e, "session affinity prune failed");
                }
            })
            .await;
            // Persisted thought signatures are only useful for live conversations.
            contain("pruning signatures", async {
                let kept = chrono::Duration::days(SIGNATURE_RETENTION_DAYS);
                if let Err(e) = signatures.prune_persisted(pool.now() - kept) {
                    tracing::warn!(error = %e, "signature prune failed");
                }
            })
            .await;
            contain("pruning idle sessions", async {
                acp.prune_idle(Duration::from_secs(
                    config.current().affinity.session_ttl_secs.max(60),
                ));
            })
            .await;
            // Harness processes with no open session past their idle TTL
            // are stopped (a fresh one starts with the next session).
            contain("stopping idle harnesses", async {
                let idle_ttl = config.current().acp.idle_harness_ttl_secs;
                if idle_ttl > 0 {
                    let stopped = acp
                        .harness()
                        .prune_idle_harnesses(Duration::from_secs(idle_ttl))
                        .await;
                    if stopped > 0 {
                        tracing::info!(stopped, "stopped idle harness processes");
                    }
                }
            })
            .await;
        }
    })
}

/// Warn, in the activity log, of Claude Code logins that end soon. An account
/// that is off, or needs a sign-in already, is left out.
fn warn_of_login_ends(db: &Database, config: &ConfigStore, pool: &ModelPoolRouter) {
    let needs_signin = |id: &str| pool.quotas().get(id).is_some_and(|q| q.needs_signin);
    let cfg = config.current();
    let labels = cfg
        .accounts
        .iter()
        .filter(|a| a.enabled && a.provider == SubscriptionProvider::ClaudeCode)
        .filter(|a| !needs_signin(&a.id))
        .map(|a| (a.id.clone(), a.label.clone()))
        .collect();
    if let Err(e) = db.warn_of_login_ends(pool.now(), &labels) {
        tracing::warn!(error = %e, "could not warn of logins that end soon");
    }
}

/// Run a chore of [`spawn_maintenance`] on the blocking pool, where a panic
/// ends only the chore. It is logged as [`contain`] logs one.
async fn blocking_chore(work: &'static str, chore: impl FnOnce() + Send + 'static) {
    let ended = tokio::task::spawn_blocking(chore).await;
    if ended.is_err_and(|e| e.is_panic()) {
        tracing::error!("{work} ended unexpectedly");
    }
}

/// Session affinity is written back every [`AFFINITY_FLUSH_SECS`], also after
/// a write that panicked.
fn spawn_affinity_flusher(
    services: &Services,
    mut stop: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let pool = services.pool.clone();
    let db = services.db.clone();
    tokio::spawn(async move {
        while sleep_unless_stopped(Duration::from_secs(AFFINITY_FLUSH_SECS), &mut stop).await {
            contain("saving session affinity", async {
                flush_affinity(&db, &pool)
            })
            .await;
        }
    })
}

/// How often a draining stop writes what its requests leave behind.
const DRAIN_SAVE_EVERY: Duration = Duration::from_secs(1);

/// While a stop drains, writes what would otherwise be in memory alone until
/// the drain is over (see [`Database::retry_exit_writes`]): the process may
/// be killed before that, as `docker stop` does after 10 s.
///
/// On a thread of its own, not the runtime's: a commit can hang on a bad
/// disk, and a runtime waits for its blocking tasks when it is dropped, but
/// the process exits past this thread.
struct DrainSaver {
    stop: std::sync::mpsc::Sender<()>,
    /// Closed once the thread is done.
    ended: watch::Receiver<()>,
    exit_by: tokio::time::Instant,
}

impl DrainSaver {
    /// Try now and every [`DRAIN_SAVE_EVERY`]; `bindings` too, if this
    /// process still owns them.
    fn start(
        db: &Database,
        bindings: Option<Arc<AffinityTable>>,
        exit_by: tokio::time::Instant,
    ) -> DrainSaver {
        let (stop, stopped) = std::sync::mpsc::channel();
        let (running, ended) = watch::channel(());
        let db = db.clone();
        let started = std::thread::Builder::new()
            .name("drain-saver".into())
            .spawn(move || {
                loop {
                    db.retry_exit_writes(bindings.as_deref());
                    let next = stopped.recv_timeout(DRAIN_SAVE_EVERY);
                    if next != Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                        break;
                    }
                }
                // Done once it holds the database no more.
                drop((db, bindings));
                drop(running);
            });
        if let Err(e) = started {
            tracing::warn!(error = %e, "usage, errors and session bindings are written only after the drain");
        }
        DrainSaver {
            stop,
            ended,
            exit_by,
        }
    }

    /// No more tries, and the one in progress is over: the last writes come
    /// next. Waits for that one's commit at most until the exit is due.
    async fn finish(&self) {
        let _ = self.stop.send(());
        let mut ended = self.ended.clone();
        let done = async { while ended.changed().await.is_ok() {} };
        // Even an idle thread takes a moment to end.
        let moment = tokio::time::Instant::now() + Duration::from_millis(250);
        if tokio::time::timeout_at(self.exit_by.max(moment), done)
            .await
            .is_err()
        {
            tracing::warn!(
                "the database is still writing; the last usage, errors and session bindings may be missing"
            );
        }
    }
}

/// What [`Signals::next`] saw.
enum SignalEvent {
    Shutdown,
    #[cfg_attr(not(unix), allow(dead_code))]
    Upgrade,
}

/// What [`Signals::interrupt`] saw.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum Interrupt {
    /// A SIGUSR2 refused because an upgrade runs (already answered).
    Ignored,
    /// SIGTERM or Ctrl-C.
    Stop,
}

/// The signals `serve` acts on: SIGTERM / Ctrl-C (shut down) and SIGUSR2
/// (hot-swap upgrade). SIGHUP stays the config reload.
struct Signals {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(unix)]
    int: tokio::signal::unix::Signal,
    /// Upgrade signals, one at a time: one that arrives while another runs
    /// is refused (logged, and answered to its `upgrade` command) and shows
    /// up on `ignored`.
    #[cfg(unix)]
    upgrades: tokio::sync::mpsc::Receiver<()>,
    #[cfg(unix)]
    ignored: tokio::sync::mpsc::Receiver<()>,
    #[cfg(unix)]
    busy: Arc<std::sync::atomic::AtomicBool>,
    /// Where refusals are answered, once known.
    #[cfg(unix)]
    data_dir: Arc<parking_lot::Mutex<Option<PathBuf>>>,
    #[cfg(unix)]
    task: tokio::task::JoinHandle<()>,
    /// Marks the services' shutdown flag "stopping" the moment a stop
    /// arrives, whatever this process is busy with (see [`Self::set_stop_mark`]).
    #[cfg(unix)]
    stop_mark: StopMark,
    #[cfg(unix)]
    stop_task: tokio::task::JoinHandle<()>,
}

/// The "stopping" mark (`pill_router_core::shutdown`) as the signal task
/// sees it: set on the first `SIGTERM` or `SIGINT`, by its own task, so a
/// stop is marked even while the serve loop is busy (a drain, an upgrade).
#[cfg(unix)]
#[derive(Clone, Default)]
struct StopMark {
    seen: Arc<std::sync::atomic::AtomicBool>,
    flag: Arc<std::sync::OnceLock<pill_router_core::shutdown::ShutdownFlag>>,
}

#[cfg(unix)]
impl StopMark {
    /// A stop arrived: mark the flag (once it is known).
    fn stop(&self) {
        use std::sync::atomic::Ordering;
        self.seen.store(true, Ordering::SeqCst);
        // Store, then load: the fence keeps `watch` from missing both sides.
        std::sync::atomic::fence(Ordering::SeqCst);
        if let Some(f) = self.flag.get() {
            f.mark_stopping();
        }
    }

    /// The flag to mark; marked at once if a stop came before it was known.
    fn watch(&self, flag: &pill_router_core::shutdown::ShutdownFlag) {
        use std::sync::atomic::Ordering;
        let _ = self.flag.set(flag.clone());
        // Store, then load: the fence keeps `stop` from missing both sides.
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.seen.load(Ordering::SeqCst)
            && let Some(f) = self.flag.get()
        {
            f.mark_stopping();
        }
    }

    /// Listen for stops on their own task (a second listener per signal:
    /// every listener of a signal is woken).
    fn spawn(&self) -> anyhow::Result<tokio::task::JoinHandle<()>> {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        let mut int = signal(SignalKind::interrupt())?;
        let mark = self.clone();
        Ok(tokio::spawn(async move {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
            mark.stop();
        }))
    }
}

impl Signals {
    fn install() -> anyhow::Result<Signals> {
        #[cfg(unix)]
        {
            use std::sync::atomic::{AtomicBool, Ordering};
            use tokio::signal::unix::{SignalKind, signal};
            let term = signal(SignalKind::terminate())?;
            let int = signal(SignalKind::interrupt())?;
            let mut usr2 = signal(SignalKind::user_defined2())?;
            let busy = Arc::new(AtomicBool::new(false));
            let data_dir: Arc<parking_lot::Mutex<Option<PathBuf>>> = Arc::default();
            let (tx, upgrades) = tokio::sync::mpsc::channel(1);
            let (ignored_tx, ignored) = tokio::sync::mpsc::channel(8);
            let task = {
                let busy = busy.clone();
                let data_dir = data_dir.clone();
                tokio::spawn(async move {
                    while usr2.recv().await.is_some() {
                        if busy.swap(true, Ordering::SeqCst) {
                            tracing::warn!("upgrade: one is already running; ignoring SIGUSR2");
                            let dir = data_dir.lock().clone();
                            if let Some(dir) = dir {
                                crate::handover::refuse_pending(&dir);
                            }
                            let _ = ignored_tx.try_send(());
                            continue;
                        }
                        if tx.send(()).await.is_err() {
                            return;
                        }
                    }
                })
            };
            let stop_mark = StopMark::default();
            let stop_task = stop_mark.spawn()?;
            Ok(Signals {
                term,
                int,
                upgrades,
                ignored,
                busy,
                data_dir,
                task,
                stop_mark,
                stop_task,
            })
        }
        #[cfg(not(unix))]
        Ok(Signals {})
    }

    /// The services' shutdown flag, marked "stopping" as soon as a stop
    /// arrives (or at once, if one already did).
    fn set_stop_mark(&self, flag: &pill_router_core::shutdown::ShutdownFlag) {
        #[cfg(unix)]
        self.stop_mark.watch(flag);
        #[cfg(not(unix))]
        let _ = flag;
    }

    fn set_data_dir(&self, dir: &Path) {
        #[cfg(unix)]
        {
            *self.data_dir.lock() = Some(dir.to_path_buf());
        }
        #[cfg(not(unix))]
        let _ = dir;
    }

    /// The next signal: SIGTERM or Ctrl-C (shut down), or an upgrade
    /// (SIGUSR2; call [`Self::upgrade_done`] once it is handled).
    async fn next(&mut self) -> SignalEvent {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.term.recv() => SignalEvent::Shutdown,
                _ = self.int.recv() => SignalEvent::Shutdown,
                Some(()) = self.upgrades.recv() => SignalEvent::Upgrade,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            SignalEvent::Shutdown
        }
    }

    /// SIGTERM or Ctrl-C.
    async fn stopped(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = self.term.recv() => {}
            _ = self.int.recv() => {}
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
    }

    /// What arrives while an upgrade runs: a refused SIGUSR2 or a stop.
    #[cfg(unix)]
    async fn interrupt(&mut self) -> Interrupt {
        tokio::select! {
            Some(()) = self.ignored.recv() => Interrupt::Ignored,
            _ = self.term.recv() => Interrupt::Stop,
            _ = self.int.recv() => Interrupt::Stop,
        }
    }

    #[cfg(unix)]
    fn upgrade_done(&self) {
        self.busy.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(unix)]
impl Drop for Signals {
    fn drop(&mut self) {
        self.task.abort();
        self.stop_task.abort();
    }
}

/// What every connection of a [`Front`] does with its next response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnPhase {
    /// Serve as usual (keep-alive).
    Open,
    /// A new process serves (or is about to): each response closes its
    /// HTTP/1 connection (`Connection: close`), HTTP/2 gets a GOAWAY. Idle
    /// connections are left alone: closing one could race a request the
    /// client is sending on it.
    Draining,
    /// Close idle connections now and every other one after its response
    /// (a shutdown, or the drain deadline).
    Closing,
}

/// The HTTP surface on one listening socket. Each [`Front::accept`] starts
/// an accept loop on the shared socket; [`Front::stop_accepting`] stops it
/// and nothing else (the socket stays open, so new connects wait in the
/// kernel queue; open connections are served as before). Connections are
/// counted, so a drain ends as soon as the last one closes.
struct Front {
    listener: Option<Arc<tokio::net::TcpListener>>,
    app: Router,
    accepting: Option<watch::Sender<bool>>,
    loops: Vec<tokio::task::JoinHandle<()>>,
    phase: watch::Sender<ConnPhase>,
    conns: Arc<watch::Sender<usize>>,
}

impl Front {
    fn new(listener: tokio::net::TcpListener, app: Router) -> Front {
        Front {
            listener: Some(Arc::new(listener)),
            ..Front::with_app(app)
        }
    }

    fn with_app(app: Router) -> Front {
        Front {
            listener: None,
            app,
            accepting: None,
            loops: Vec::new(),
            phase: watch::channel(ConnPhase::Open).0,
            conns: Arc::new(watch::channel(0).0),
        }
    }

    /// A front with no socket (what a handed-over process keeps).
    fn closed() -> Front {
        Front::with_app(Router::new())
    }

    fn set_phase(&self, phase: ConnPhase) {
        self.phase.send_replace(phase);
    }

    /// Start accepting (no-op while accepting or closed).
    fn accept(&mut self) {
        let Some(listener) = self.listener.clone() else {
            return;
        };
        if self.accepting.is_some() {
            return;
        }
        let (tx, mut stop) = watch::channel(false);
        let app = self.app.clone();
        let phase = self.phase.subscribe();
        let conns = self.conns.clone();
        self.loops.push(tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    biased;
                    _ = stop.wait_for(|s| *s) => return,
                    r = listener.accept() => r,
                };
                match accepted {
                    Ok((io, peer)) => {
                        serve_connection(io, peer, app.clone(), phase.clone(), conns.clone())
                    }
                    // As axum's own listener: a connection that failed
                    // before it was accepted is skipped; anything else is
                    // logged and retried after a pause (e.g. out of file
                    // descriptors).
                    Err(e) => match e.kind() {
                        std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset => {}
                        _ => {
                            tracing::error!(error = %e, "accept error");
                            tokio::select! {
                                _ = stop.wait_for(|s| *s) => return,
                                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                            }
                        }
                    },
                }
            }
        }));
        self.accepting = Some(tx);
    }

    /// Stop the accept loop. Open connections, busy or idle, are untouched.
    fn stop_accepting(&mut self) {
        if let Some(tx) = self.accepting.take() {
            let _ = tx.send(true);
        }
    }

    /// Stop accepting, close this process's copy of the socket and wait (up
    /// to `timeout`, labelled `deadline`) for the open connections to close.
    /// With `close_now` idle connections close at once; otherwise responses
    /// close their connections and idle ones close at the deadline, or once
    /// `stop` resolves. A `stop` also cuts what is left of the wait to
    /// `stop_cap` from then (labelled [`DrainDeadline::Stop`] when that is
    /// sooner).
    ///
    /// At the limit idle connections close, but the drain goes on while
    /// `owed` (asked with when the drain began and its limit) names requests
    /// it owes more time, never past twice `timeout` nor the stop's cap.
    async fn drain(
        mut self,
        timeout: Duration,
        close_now: bool,
        stop: impl std::future::Future<Output = ()>,
        stop_cap: Duration,
        deadline: DrainDeadline,
        owed: impl Fn(tokio::time::Instant, tokio::time::Instant) -> Option<Owed>,
    ) -> DrainEnd {
        self.stop_accepting();
        for l in self.loops.drain(..) {
            l.abort();
        }
        self.listener = None;
        let mut closing = close_now;
        self.set_phase(if closing {
            ConnPhase::Closing
        } else {
            ConnPhase::Draining
        });
        let mut conns = self.conns.subscribe();
        let mut end = DrainEnd {
            all: false,
            deadline,
            stop_at: None,
        };
        let began = tokio::time::Instant::now();
        let limit = began + timeout;
        // The latest this drain may end, and when it ends as things stand.
        let mut last = limit + timeout;
        let mut until = limit;
        let mut extended = false;
        tokio::pin!(stop);
        loop {
            // An extension ends with the last request it is for, which no
            // connection need tell.
            let wake = if extended {
                until.min(tokio::time::Instant::now() + OWED_CHECK)
            } else {
                until
            };
            tokio::select! {
                done = tokio::time::timeout_at(wake, conns.wait_for(|n| *n == 0)) => {
                    if done.is_ok() {
                        end.all = true;
                        return end;
                    }
                    let now = tokio::time::Instant::now();
                    let Some(owed) = owed(began, limit).filter(|o| o.until.min(last) > now) else {
                        break;
                    };
                    until = owed.until.min(last);
                    if end.stop_at.is_some() && until == last {
                        end.deadline = DrainDeadline::Stop;
                    }
                    if !extended {
                        extended = true;
                        closing = true;
                        self.set_phase(ConnPhase::Closing);
                        tracing::info!(
                            requests = owed.requests,
                            longest_secs = (until - now).as_secs(),
                            "waiting for requests that started during the swap drain"
                        );
                    }
                }
                _ = &mut stop, if end.stop_at.is_none() => {
                    let now = tokio::time::Instant::now();
                    end.stop_at = Some(now);
                    if !closing {
                        closing = true;
                        self.set_phase(ConnPhase::Closing);
                    }
                    last = last.min(now + stop_cap);
                    if last < until {
                        until = last;
                        end.deadline = DrainDeadline::Stop;
                    }
                }
            }
        }
        // The deadline: idle leftovers close now; a response still running
        // is cut off when the process exits.
        self.set_phase(ConnPhase::Closing);
        end.all = tokio::time::timeout(CLOSE_GRACE, conns.wait_for(|n| *n == 0))
            .await
            .is_ok();
        end
    }
}

/// What a [`Front::drain`] past its limit still waits for.
#[derive(Clone, Copy, Debug)]
struct Owed {
    requests: usize,
    /// When the last of them has had its time.
    until: tokio::time::Instant,
}

/// How often a drain past its limit looks at what it still owes.
const OWED_CHECK: Duration = Duration::from_millis(100);

/// Which deadline a drain ran to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DrainDeadline {
    /// The hot swap's (`server.swap_drain_timeout_secs`).
    Swap,
    /// A stop's (`server.drain_timeout_secs`).
    Stop,
}

impl DrainDeadline {
    fn as_str(self) -> &'static str {
        match self {
            DrainDeadline::Swap => "swap",
            DrainDeadline::Stop => "stop",
        }
    }
}

/// How a [`Front::drain`] ended.
#[derive(Debug)]
struct DrainEnd {
    /// Every connection closed in time.
    all: bool,
    /// The deadline that applied.
    deadline: DrainDeadline,
    /// When a stop arrived during the drain.
    stop_at: Option<tokio::time::Instant>,
}

/// How long idle connections get to close once told to.
const CLOSE_GRACE: Duration = Duration::from_secs(1);

/// How long the answers to requests the shutdown cut (a retryable `503`,
/// see `pill_router_core::shutdown`) get to reach their clients before the
/// process exits; then as long at most to record those still running, and
/// after a swap as long again for what they cost.
const CUT_ANSWER_GRACE: Duration = Duration::from_secs(1);

/// On a stop, how far past the drain timeout (counted from the stop) the
/// process may still spend flushing cut answers and writing its last rows.
/// With the default 30 s drain it is gone by 33 s, inside a 35 s
/// `TimeoutStopSec`.
const TERM_FLUSH_SLACK: Duration = Duration::from_secs(3);

/// A drain ran out of time: say so, and name what is still running.
fn warn_cut_short(services: &Services, conns: &watch::Sender<usize>, deadline: DrainDeadline) {
    let inflight = &services.proxy.inflight;
    tracing::warn!(
        in_flight = inflight.count(),
        connections = *conns.borrow(),
        deadline = deadline.as_str(),
        "drain timeout reached; closing remaining streams"
    );
    inflight.log_running();
}

/// Wait until every open connection closed, or `until`: the cut requests'
/// answers (each closing its connection) go out first.
async fn flush_cut_answers(conns: &Arc<watch::Sender<usize>>, until: tokio::time::Instant) {
    let mut open = conns.subscribe();
    let _ = tokio::time::timeout_at(until, open.wait_for(|n| *n == 0)).await;
}

/// When a stop's cut-answer flush (or the recording after it) ends:
/// [`CUT_ANSWER_GRACE`] from `now`, but never past `drain` +
/// [`TERM_FLUSH_SLACK`] after the stop began, so it only spends time left in
/// the stop budget and never adds to a stop already over it.
fn term_flush_until(
    stop_began: tokio::time::Instant,
    drain: Duration,
    now: tokio::time::Instant,
) -> tokio::time::Instant {
    (now + CUT_ANSWER_GRACE).min(stop_exit_by(stop_began, drain).max(now))
}

/// When a process stopped at `stop_began` must be gone.
fn stop_exit_by(stop_began: tokio::time::Instant, drain: Duration) -> tokio::time::Instant {
    stop_began + drain + TERM_FLUSH_SLACK
}

/// One open connection in [`Front::conns`].
struct ConnSlot(Arc<watch::Sender<usize>>);

impl ConnSlot {
    fn take(conns: Arc<watch::Sender<usize>>) -> ConnSlot {
        conns.send_modify(|n| *n += 1);
        ConnSlot(conns)
    }
}

impl Drop for ConnSlot {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n = n.saturating_sub(1));
    }
}

/// Serve one accepted connection (HTTP/1 or HTTP/2, upgrades included) on
/// its own task, following `phase`.
fn serve_connection(
    io: tokio::net::TcpStream,
    peer: std::net::SocketAddr,
    app: Router,
    mut phase: watch::Receiver<ConnPhase>,
    conns: Arc<watch::Sender<usize>>,
) {
    use axum::http::{HeaderValue, Version, header};
    use std::sync::atomic::{AtomicBool, Ordering};
    let slot = ConnSlot::take(conns);
    let h2 = Arc::new(AtomicBool::new(false));
    let goaway = Arc::new(tokio::sync::Notify::new());
    let service = {
        let (h2, goaway, phase) = (h2.clone(), goaway.clone(), phase.clone());
        hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
            req.extensions_mut()
                .insert(axum::extract::ConnectInfo(peer));
            let is_h2 = req.version() == Version::HTTP_2;
            if is_h2 {
                h2.store(true, Ordering::Relaxed);
            }
            let app = app.clone();
            let (goaway, phase) = (goaway.clone(), phase.clone());
            async move {
                let mut res = tower::ServiceExt::oneshot(app, req.map(axum::body::Body::new))
                    .await
                    .unwrap_or_else(|e| match e {});
                // An informational answer (a WebSocket's 101 Switching
                // Protocols) keeps its own `Connection` header.
                if *phase.borrow() != ConnPhase::Open && !res.status().is_informational() {
                    if is_h2 {
                        goaway.notify_one();
                    } else {
                        res.headers_mut()
                            .insert(header::CONNECTION, HeaderValue::from_static("close"));
                    }
                }
                Ok::<_, std::convert::Infallible>(res)
            }
        })
    };
    tokio::spawn(async move {
        let _slot = slot;
        let builder =
            hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
        let conn =
            builder.serve_connection_with_upgrades(hyper_util::rt::TokioIo::new(io), service);
        tokio::pin!(conn);
        let mut shut = false;
        let mut detached = false;
        loop {
            if !shut {
                let now = *phase.borrow_and_update();
                if now == ConnPhase::Closing
                    || (now == ConnPhase::Draining && h2.load(Ordering::Relaxed))
                {
                    conn.as_mut().graceful_shutdown();
                    shut = true;
                }
            }
            tokio::select! {
                r = conn.as_mut() => {
                    if let Err(e) = r {
                        tracing::trace!(error = %e, "connection ended with an error");
                    }
                    break;
                }
                changed = phase.changed(), if !shut && !detached => {
                    // The front is gone (the process is exiting).
                    if changed.is_err() {
                        detached = true;
                    }
                }
                _ = goaway.notified(), if !shut => {
                    conn.as_mut().graceful_shutdown();
                    shut = true;
                }
            }
        }
    });
}

/// Connections the listen socket may queue before they are accepted. The OS
/// caps it at its own limit (`net.core.somaxconn` on Linux); the standard
/// `TcpListener::bind` asks for only 128, which a burst of agent turns
/// opening connections at once can overflow (refused or stalled connects).
const LISTEN_BACKLOG: u32 = 1024;

/// Bind `bind` (`host:port`, IPv4, `[IPv6]:port` or a host name; port `0`
/// picks a free one) and listen with [`LISTEN_BACKLOG`]. Like
/// `TcpListener::bind`, each resolved address is tried in turn and the first
/// that binds wins.
pub async fn bind_listener(bind: &str) -> std::io::Result<tokio::net::TcpListener> {
    let mut last = None;
    for addr in tokio::net::lookup_host(bind).await? {
        match listen_on(addr) {
            Ok(l) => return Ok(l),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "could not resolve to any address",
        )
    }))
}

fn listen_on(addr: std::net::SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    let socket = if addr.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    // As the standard listener does: a restart can rebind at once while old
    // connections sit in TIME_WAIT.
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    socket.bind(addr)?;
    socket.listen(LISTEN_BACKLOG)
}

/// File name (under `<data_dir>/private`) holding the address `serve` is
/// bound to, read by `pill-router healthcheck`.
pub const LISTEN_ADDR_FILE: &str = "listen.addr";

/// Path of the listen-address file for `data_dir`.
pub fn listen_addr_path(data_dir: &Path) -> PathBuf {
    pill_router_core::layout::DataLayout::of(data_dir)
        .private
        .join(LISTEN_ADDR_FILE)
}

/// The files `serve` publishes for other commands: the bound address (for
/// `healthcheck`) and the PID (for `upgrade`). They are removed on a
/// graceful shutdown (best effort), and only by the process they name: after
/// a hot swap the new process has written its own.
struct RecordedFiles {
    pid_file: PathBuf,
    /// `(path, contents)`, the PID file last.
    files: Vec<(PathBuf, String)>,
}

impl RecordedFiles {
    fn write(data_dir: &Path, addr: &str) -> RecordedFiles {
        let pid_file = crate::handover::pid_path(data_dir);
        let recorded = RecordedFiles {
            files: vec![
                (listen_addr_path(data_dir), addr.to_string()),
                (pid_file.clone(), std::process::id().to_string()),
            ],
            pid_file,
        };
        recorded.rewrite();
        recorded
    }

    /// Write (again) what this process records: at start, and when it takes
    /// over again after a failed upgrade.
    fn rewrite(&self) {
        for (path, contents) in &self.files {
            if let Err(e) = pill_router_core::layout::write_private_file(path, contents.as_bytes())
            {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let otherwise = if *path == self.pid_file {
                    "`pill-router upgrade` cannot find this router"
                } else {
                    "healthcheck falls back to server.bind"
                };
                tracing::warn!(path = %path.display(), error = %e, "could not record {name}; {otherwise}");
            }
        }
    }

    /// Whether the PID file names this process.
    fn mine(&self) -> bool {
        std::fs::read_to_string(&self.pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            == Some(std::process::id())
    }
}

impl Drop for RecordedFiles {
    fn drop(&mut self) {
        if !self.mine() {
            return;
        }
        for (path, contents) in &self.files {
            let same = std::fs::read_to_string(path).is_ok_and(|s| s == *contents);
            if same {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_log::{PANIC_TEXT, TestLog};
    use pill_router_core::ManualClock;
    use pill_router_core::routing::{
        AffinityDecision, HARNESS_MODEL_EXCLUDED, HARNESS_MODEL_EXCLUDED_SECS, HarnessRejection,
        SessionKey, SessionKeySource,
    };

    const CFG: &str = r#"
        [[accounts]]
        id = "a"
        provider = "claude_code"
        [[accounts]]
        id = "b"
        provider = "claude_code"
        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        target = { kind = "subscription_pool", provider = "claude_code" }
    "#;

    /// A stop's cut-answer flush only spends time left in its budget.
    #[test]
    fn term_flush_never_runs_past_the_stop_budget() {
        let began = tokio::time::Instant::now();
        let drain = Duration::from_secs(30);
        let at = |ms: u64| began + Duration::from_millis(ms);
        // Early in the budget (the drain ended at once): the whole grace.
        assert_eq!(
            term_flush_until(began, drain, at(200)),
            at(200) + CUT_ANSWER_GRACE
        );
        // 31 s in (a full drain plus its close grace): still the whole grace.
        assert_eq!(term_flush_until(began, drain, at(31_000)), at(32_000));
        // 32.5 s in: only the 0.5 s left before 33 s.
        assert_eq!(term_flush_until(began, drain, at(32_500)), at(33_000));
        // Already past 33 s (a slow background or harness stop): no flush.
        assert_eq!(term_flush_until(began, drain, at(40_000)), at(40_000));
    }

    #[tokio::test]
    async fn flush_cut_answers_ends_once_connections_close_or_at_its_deadline() {
        let conns = Arc::new(watch::Sender::new(0usize));
        // Nothing open: at once.
        let t = std::time::Instant::now();
        flush_cut_answers(&conns, tokio::time::Instant::now() + Duration::from_secs(5)).await;
        assert!(t.elapsed() < Duration::from_secs(1));
        // One open until its answer went out.
        conns.send_replace(1);
        let closer = {
            let conns = conns.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                conns.send_replace(0);
            })
        };
        let t = std::time::Instant::now();
        flush_cut_answers(&conns, tokio::time::Instant::now() + Duration::from_secs(5)).await;
        assert!(t.elapsed() < Duration::from_secs(2));
        closer.await.unwrap();
        // One that stays open: the deadline.
        conns.send_replace(1);
        let t = std::time::Instant::now();
        flush_cut_answers(
            &conns,
            tokio::time::Instant::now() + Duration::from_millis(200),
        )
        .await;
        let waited = t.elapsed();
        assert!(waited >= Duration::from_millis(150) && waited < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn bind_listener_takes_ipv4_ephemeral_ports_and_accepts() {
        let l = bind_listener("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        assert!(addr.is_ipv4() && addr.ip().is_loopback());
        assert_ne!(addr.port(), 0);
        let (client, accepted) = tokio::join!(tokio::net::TcpStream::connect(addr), l.accept());
        let (_, peer) = accepted.unwrap();
        assert_eq!(peer, client.unwrap().local_addr().unwrap());
    }

    #[tokio::test]
    async fn bind_listener_takes_ipv6_and_host_names() {
        // IPv6 may be off in a sandbox: only assert when loopback v6 exists.
        if std::net::TcpListener::bind("[::1]:0").is_ok() {
            let addr = bind_listener("[::1]:0")
                .await
                .unwrap()
                .local_addr()
                .unwrap();
            assert!(addr.is_ipv6() && addr.ip().is_loopback());
            assert_ne!(addr.port(), 0);
        }
        let addr = bind_listener("localhost:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        assert!(addr.ip().is_loopback());
        assert_ne!(addr.port(), 0);
    }

    #[tokio::test]
    async fn bind_listener_rejects_bad_addresses_and_taken_ports() {
        for bad in ["", "127.0.0.1", "not an address", "127.0.0.1:99999"] {
            assert!(bind_listener(bad).await.is_err(), "{bad:?}");
        }
        let held = bind_listener("127.0.0.1:0").await.unwrap();
        let taken = held.local_addr().unwrap().to_string();
        let err = bind_listener(&taken).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse, "{err}");
    }

    /// Read from `conn` until `done` holds for what arrived.
    async fn read_until(conn: &mut tokio::net::TcpStream, done: impl Fn(&str) -> bool) -> String {
        use tokio::io::AsyncReadExt;
        let mut got = Vec::new();
        let mut buf = [0u8; 1024];
        while !done(&String::from_utf8_lossy(&got)) {
            let n = tokio::time::timeout(Duration::from_secs(5), conn.read(&mut buf))
                .await
                .expect("no answer")
                .unwrap();
            assert!(n > 0, "closed after {:?}", String::from_utf8_lossy(&got));
            got.extend_from_slice(&buf[..n]);
        }
        String::from_utf8_lossy(&got).to_string()
    }

    /// A front with one request still running at `/slow` (10 s), and the
    /// client task holding it.
    async fn busy_front() -> (Front, tokio::task::JoinHandle<()>) {
        use tokio::io::AsyncWriteExt;
        let app = Router::new().route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                "late"
            }),
        );
        let listener = bind_listener("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut front = Front::new(listener, app);
        front.accept();
        let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
        c.write_all(b"GET /slow HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let held = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let _ = tokio::io::AsyncReadExt::read(&mut c, &mut buf).await;
        });
        // The request is in: one open connection.
        let mut open = front.conns.subscribe();
        tokio::time::timeout(Duration::from_secs(5), open.wait_for(|n| *n == 1))
            .await
            .unwrap()
            .unwrap();
        (front, held)
    }

    #[tokio::test]
    async fn a_stop_cuts_a_long_swap_drain_to_the_stop_cap() {
        let (front, held) = busy_front().await;
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let stop = async move {
            let _ = rx.await;
        };
        let t = std::time::Instant::now();
        let drain = tokio::spawn(front.drain(
            Duration::from_secs(60),
            false,
            stop,
            Duration::from_millis(300),
            DrainDeadline::Swap,
            |_, _| None,
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        tx.send(()).unwrap();
        let end = drain.await.unwrap();
        let took = t.elapsed();
        assert!(!end.all);
        assert_eq!(end.deadline, DrainDeadline::Stop);
        assert!(end.stop_at.is_some());
        // 0.2 s, then the 0.3 s cap and the 1 s close grace: never the 60 s.
        assert!(took < Duration::from_secs(4), "{took:?}");
        held.abort();
    }

    #[tokio::test]
    async fn a_swap_drain_runs_to_its_own_deadline_without_a_stop() {
        let (front, held) = busy_front().await;
        let end = front
            .drain(
                Duration::from_millis(300),
                false,
                std::future::pending(),
                Duration::from_secs(30),
                DrainDeadline::Swap,
                |_, _| None,
            )
            .await;
        assert!(!end.all);
        assert_eq!(end.deadline, DrainDeadline::Swap);
        assert!(end.stop_at.is_none());
        held.abort();
    }

    /// A stop with less of the swap drain left than the stop cap leaves the
    /// swap deadline in place.
    #[tokio::test]
    async fn a_late_stop_keeps_the_sooner_swap_deadline() {
        let (front, held) = busy_front().await;
        let t = std::time::Instant::now();
        let end = front
            .drain(
                Duration::from_millis(400),
                false,
                async { tokio::time::sleep(Duration::from_millis(100)).await },
                Duration::from_secs(30),
                DrainDeadline::Swap,
                |_, _| None,
            )
            .await;
        assert_eq!(end.deadline, DrainDeadline::Swap);
        assert!(end.stop_at.is_some());
        assert!(t.elapsed() < Duration::from_secs(4));
        held.abort();
    }

    /// Drain [`busy_front`] with a 3 s limit on a paused clock, `owed` asked
    /// with the time since the drain began: the end, and when it came. Its
    /// 1 s close grace is in there: the one request outlasts everything.
    async fn drain_owing(
        stop: impl std::future::Future<Output = ()>,
        stop_cap: Duration,
        owed: impl Fn(Duration) -> Option<Duration>,
    ) -> (DrainEnd, Duration) {
        let (front, held) = busy_front().await;
        tokio::time::pause();
        let mut phase = front.phase.subscribe();
        let began = tokio::time::Instant::now();
        let limit = Duration::from_secs(3);
        // Nothing changes for idle connections: they close at the limit, or
        // at a stop before it, extension or not.
        let closing = tokio::spawn(async move {
            phase.wait_for(|p| *p == ConnPhase::Closing).await.unwrap();
            began.elapsed()
        });
        let end = front
            .drain(
                limit,
                false,
                stop,
                stop_cap,
                DrainDeadline::Swap,
                |from, to| {
                    assert_eq!(to - from, limit);
                    owed(from.elapsed()).map(|until| Owed {
                        requests: 1,
                        until: from + until,
                    })
                },
            )
            .await;
        let took = began.elapsed();
        let closed = closing.await.unwrap();
        assert!(closed <= limit + Duration::from_millis(5), "{closed:?}");
        held.abort();
        tokio::time::resume();
        (end, took)
    }

    /// About `secs` on the paused clock (whose timers tick by the ms).
    fn assert_about(took: Duration, secs: f64) {
        let off = (took.as_secs_f64() - secs).abs();
        assert!(off < 0.15, "{took:?}, not {secs} s");
    }

    #[tokio::test]
    async fn a_drain_waits_past_its_limit_for_what_it_owes_and_no_longer() {
        let long = Duration::from_secs(60);
        let never = std::future::pending::<()>;
        // A request with 1.5 s of its own time left at the limit.
        let (end, took) = drain_owing(never(), long, |_| Some(Duration::from_millis(4500))).await;
        assert!(!end.all);
        assert_eq!(end.deadline, DrainDeadline::Swap);
        assert_about(took, 4.5 + 1.0);
    }

    #[tokio::test]
    async fn an_extended_drain_never_passes_twice_its_limit() {
        let long = Duration::from_secs(60);
        let (end, took) = drain_owing(std::future::pending(), long, |_| Some(long)).await;
        assert_eq!(end.deadline, DrainDeadline::Swap);
        assert_about(took, 6.0 + 1.0);
    }

    /// The late request ends at 3.7 s; the older one never does.
    #[tokio::test]
    async fn an_extended_drain_ends_with_the_last_request_it_is_for() {
        let long = Duration::from_secs(60);
        let owed = |at| (at < Duration::from_millis(3700)).then_some(Duration::from_secs(5));
        let (_, took) = drain_owing(std::future::pending(), long, owed).await;
        assert_about(took, 3.75 + 1.0);
    }

    #[tokio::test]
    async fn a_stop_cuts_an_extended_drain_to_the_stop_cap() {
        let stop = tokio::time::sleep;
        let cap = Duration::from_millis(500);
        // During the extension.
        let at = Duration::from_millis(3500);
        let owed = |_| Some(Duration::from_secs(60));
        let (end, took) = drain_owing(async { stop(at).await }, cap, owed).await;
        assert_eq!(end.deadline, DrainDeadline::Stop);
        assert!(end.stop_at.is_some());
        assert_about(took, 4.0 + 1.0);
        // Before the limit: its cap, sooner than the limit, is final.
        let at = Duration::from_millis(1000);
        let (end, took) = drain_owing(async { stop(at).await }, cap, owed).await;
        assert_eq!(end.deadline, DrainDeadline::Stop);
        assert_about(took, 1.5 + 1.0);
        // Before the limit, its cap past it: the extension runs to the cap.
        let at = Duration::from_millis(2800);
        let (end, took) = drain_owing(async { stop(at).await }, cap, owed).await;
        assert_eq!(end.deadline, DrainDeadline::Stop);
        assert_about(took, 3.3 + 1.0);
    }

    /// While draining, every ordinary response closes its connection, but a
    /// WebSocket handshake on a connection the old process already holds
    /// still answers `101` with `Connection: upgrade` (a `close` there fails
    /// the client's handshake).
    #[tokio::test]
    async fn a_websocket_upgrade_on_a_held_connection_survives_the_drain() {
        use axum::extract::ws::WebSocketUpgrade;
        use tokio::io::AsyncWriteExt;
        let app = Router::new().route("/ok", get(|| async { "ok" })).route(
            "/ws",
            get(|ws: WebSocketUpgrade| async move { ws.on_upgrade(|_socket| async {}) }),
        );
        let listener = bind_listener("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut front = Front::new(listener, app);
        front.accept();
        // Two kept-alive connections, each with a request served.
        let mut ws = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut plain = tokio::net::TcpStream::connect(addr).await.unwrap();
        for c in [&mut ws, &mut plain] {
            c.write_all(b"GET /ok HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .await
                .unwrap();
            let r = read_until(c, |s| s.contains("\r\n\r\nok")).await;
            assert!(r.starts_with("HTTP/1.1 200"), "{r}");
            assert!(!r.to_ascii_lowercase().contains("connection: close"), "{r}");
        }
        front.set_phase(ConnPhase::Draining);

        ws.write_all(
            b"GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        )
        .await
        .unwrap();
        let head = read_until(&mut ws, |s| s.contains("\r\n\r\n")).await;
        let lower = head.to_ascii_lowercase();
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        assert!(lower.contains("connection: upgrade"), "{head}");
        assert!(!lower.contains("close"), "{head}");
        assert!(
            lower.contains("sec-websocket-accept: s3pplmbitxaq9kygzzhzrbk+xoo="),
            "{head}"
        );

        plain
            .write_all(b"GET /ok HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let r = read_until(&mut plain, |s| s.contains("\r\n\r\nok")).await;
        assert!(r.to_ascii_lowercase().contains("connection: close"), "{r}");
    }

    /// The provider behind one HTTP OAuth account: refresh tokens work once,
    /// token answers wait for `open`, and `/v1/messages` takes only a token
    /// it issued.
    struct Provider {
        exchanges: watch::Sender<usize>,
        open: watch::Sender<bool>,
        spent: parking_lot::Mutex<std::collections::HashSet<String>>,
        /// The `authorization` of each request `/v1/messages` served.
        served: parking_lot::Mutex<Vec<String>>,
    }

    impl Provider {
        async fn start() -> (String, Arc<Provider>) {
            use axum::http::{HeaderMap, StatusCode, header};
            use axum::response::IntoResponse;
            use axum::routing::post;
            let provider = Arc::new(Provider {
                exchanges: watch::Sender::new(0),
                open: watch::Sender::new(false),
                spent: Default::default(),
                served: Default::default(),
            });
            let (tokens, messages) = (provider.clone(), provider.clone());
            let app = Router::new()
                .route(
                    "/oauth/token",
                    post(
                        move |axum::Json(body): axum::Json<serde_json::Value>| async move {
                            let refresh = body["refresh_token"].as_str().unwrap().to_string();
                            let first_use = tokens.spent.lock().insert(refresh);
                            tokens.exchanges.send_modify(|n| *n += 1);
                            let mut open = tokens.open.subscribe();
                            open.wait_for(|o| *o).await.unwrap();
                            if !first_use {
                                let refused = axum::Json(json!({"error": "invalid_grant"}));
                                return (StatusCode::BAD_REQUEST, refused);
                            }
                            let issued = axum::Json(json!({
                                "access_token": "new-at",
                                "refresh_token": "new-rt",
                                "expires_in": 3600
                            }));
                            (StatusCode::OK, issued)
                        },
                    ),
                )
                .route(
                    "/v1/messages",
                    post(move |headers: HeaderMap| async move {
                        let auth = headers[header::AUTHORIZATION].to_str().unwrap();
                        if auth != "Bearer new-at" {
                            let refused = json!({"type": "error", "error": {
                                "type": "authentication_error", "message": "token expired"}});
                            return (StatusCode::UNAUTHORIZED, axum::Json(refused)).into_response();
                        }
                        messages.served.lock().push(auth.to_string());
                        let events = [
                            json!({"type": "message_start", "message": {"id": "msg_1",
                                "type": "message", "role": "assistant", "content": [],
                                "model": "claude-opus-5-5",
                                "usage": {"input_tokens": 3, "output_tokens": 1}}}),
                            json!({"type": "content_block_start", "index": 0,
                                "content_block": {"type": "text", "text": ""}}),
                            json!({"type": "content_block_delta", "index": 0,
                                "delta": {"type": "text_delta", "text": "pong"}}),
                            json!({"type": "content_block_stop", "index": 0}),
                            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                                "usage": {"output_tokens": 1}}),
                            json!({"type": "message_stop"}),
                        ];
                        let sse: String = events
                            .iter()
                            .map(|e| {
                                format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())
                            })
                            .collect();
                        ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
                    }),
                );
            let listener = bind_listener("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (base, provider)
        }
    }

    /// A rotated sign-in token saved as the process stops waits its turn for
    /// the database, though the exit deadline passed long ago.
    #[tokio::test]
    async fn a_token_saved_during_a_stop_waits_for_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = RouterConfig::parse(CFG).unwrap();
        cfg.server.data_dir = dir.path().join("data");
        let services = bootstrap(
            ConfigStore::new(cfg, None).unwrap(),
            pill_router_core::system_clock(),
            Some(MasterKey::generate()),
        )
        .unwrap();
        let cred = |token: &str| pill_router_core::OAuthCredential {
            access_token: token.into(),
            refresh_token: Some(token.into()),
            ..Default::default()
        };
        let (db, vault) = (services.db.clone(), services.vault.clone());
        pill_router_acp::store_vault_credential(&db, &vault, "a", &cred("old")).unwrap();
        let other = rusqlite::Connection::open(db.path().unwrap()).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        db.set_exit_deadline(std::time::Instant::now());
        // Another last write gives up at once, and changes nothing for it.
        flush_affinity(&db, &services.pool);
        db.finish_exit_writes();
        let began = std::time::Instant::now();
        let save = std::thread::spawn(move || {
            pill_router_acp::store_vault_credential(&db, &vault, "a", &cred("rotated"))
        });
        std::thread::sleep(Duration::from_secs(4));
        assert!(!save.is_finished(), "the save did not wait");
        other.execute_batch("ROLLBACK").unwrap();
        save.join().unwrap().unwrap();
        assert!(began.elapsed() >= Duration::from_secs(4));
        let provider = pill_router_core::SubscriptionProvider::ClaudeCode;
        let stored = pill_router_acp::credentials::load_vault_credential(
            &services.db,
            &services.vault,
            provider,
            "a",
        )
        .unwrap()
        .unwrap();
        assert_eq!(stored.access_token.expose(), "rotated");
    }

    /// A plan that changed before [`Prepared::open`] subscribed to anything:
    /// while the process got ready, or since (the watcher's first look).
    #[tokio::test]
    async fn a_plan_changed_before_the_router_opens_lifts_the_exclusions() {
        for while_preparing in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let data_dir = dir.path().join("data");
            let path = dir.path().join("c.toml");
            let text = |plan: &str| {
                format!(
                    "[server]\ndata_dir = {:?}\n[pollers]\nenabled = false\n\
                     [[accounts]]\nid = \"a\"\nprovider = \"antigravity\"\nplan_tier = \"{plan}\"\n",
                    data_dir.display().to_string()
                )
            };
            std::fs::write(&path, text("g1-pro-tier")).unwrap();
            let config = ConfigStore::load(&path).unwrap();
            let at_start = config.current();
            if while_preparing {
                std::fs::write(&path, text("g1-ultra-tier")).unwrap();
                take_up_changes(&config, &data_dir).unwrap();
            }
            let services = bootstrap(
                config.clone(),
                pill_router_core::system_clock(),
                Some(MasterKey::generate()),
            )
            .unwrap();
            let key = pill_router_core::routing::account_model_key("a", "m1");
            let pool = services.pool.clone();
            pool.observe_rejection(
                &key,
                LockKind::Hard,
                Some(chrono::Duration::hours(24)),
                None,
                HARNESS_MODEL_EXCLUDED,
            );
            if !while_preparing {
                std::fs::write(&path, text("g1-ultra-tier")).unwrap();
            }
            let listener = bind_listener("127.0.0.1:0").await.unwrap();
            let running = Prepared {
                served: listener.local_addr().unwrap().to_string(),
                config,
                services,
                listener,
                data_dir,
                drain: Duration::from_secs(1),
                at_start,
            }
            .open();
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while pool.locks().get(&key, pool.now()).is_some() {
                assert!(
                    std::time::Instant::now() < until,
                    "never lifted (while preparing: {while_preparing})"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            drop(running);
        }
    }

    /// What a harness of the old process of a hot swap wrote after the removal,
    /// a day later.
    #[tokio::test]
    async fn a_removed_accounts_home_written_again_goes_at_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let path = dir.path().join("c.toml");
        let text = format!(
            "[server]\ndata_dir = {:?}\n[pollers]\nenabled = false\n\
             [[accounts]]\nid = \"a\"\nprovider = \"codex\"\n\
             [[accounts]]\nid = \"b\"\nprovider = \"claude_code\"\n",
            data_dir.display().to_string()
        );
        std::fs::write(&path, text).unwrap();
        let config = ConfigStore::load(&path).unwrap();
        let services = bootstrap(
            config.clone(),
            pill_router_core::system_clock(),
            Some(MasterKey::generate()),
        )
        .unwrap();
        let day_old = std::time::SystemTime::now() - Duration::from_secs(25 * 3600);
        let write_home = |provider, id| {
            let home = pill_router_acp::account_home(&data_dir, provider, id);
            std::fs::create_dir_all(home.join("sub")).unwrap();
            std::fs::write(home.join("sub/token"), "t").unwrap();
            for part in ["sub/token", "sub", ""] {
                let part = std::fs::File::open(home.join(part)).unwrap();
                part.set_modified(day_old).unwrap();
            }
            home
        };
        let kept = write_home(SubscriptionProvider::ClaudeCode, "b");
        let removed = write_home(SubscriptionProvider::Codex, "a");
        let removal = json!({"account_id": "a"});
        services.control.account_remove(removal).await.unwrap();
        assert!(!removed.exists());
        write_home(SubscriptionProvider::Codex, "a");

        let listener = bind_listener("127.0.0.1:0").await.unwrap();
        let running = Prepared {
            served: listener.local_addr().unwrap().to_string(),
            at_start: config.current(),
            config,
            services,
            listener,
            data_dir: data_dir.clone(),
            drain: Duration::from_secs(1),
        }
        .open();
        let until = std::time::Instant::now() + Duration::from_secs(20);
        while removed.exists() {
            assert!(
                std::time::Instant::now() < until,
                "the removed account's home stays"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(kept.join("sub/token").exists());
        drop(running);
    }

    /// The new process of an upgrade started with the plan edited just before
    /// it and sees no change, so the old one lifts the exclusions as it lets
    /// go. A file that does not load changes nothing there.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_plan_edited_just_before_an_upgrade_lifts_the_exclusions() {
        use crate::handover::Handover;
        for loads in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let data_dir = dir.path().join("data");
            let path = dir.path().join("c.toml");
            let text = |plan: &str| {
                format!(
                    "[server]\ndata_dir = {:?}\n[pollers]\nenabled = false\n\
                     [[accounts]]\nid = \"a\"\nprovider = \"antigravity\"\nplan_tier = \"{plan}\"\n",
                    data_dir.display().to_string()
                )
            };
            std::fs::write(&path, text("g1-pro-tier")).unwrap();
            let config = ConfigStore::load(&path).unwrap();
            let services = bootstrap(
                config.clone(),
                pill_router_core::system_clock(),
                Some(MasterKey::generate()),
            )
            .unwrap();
            let (db, pool) = (services.db.clone(), services.pool.clone());
            let key = pill_router_core::routing::account_model_key("a", "m1");
            pool.observe_rejection(
                &key,
                LockKind::Hard,
                Some(chrono::Duration::hours(24)),
                None,
                HARNESS_MODEL_EXCLUDED,
            );
            let stored = || db.running_hard_locks(pool.now()).unwrap().len();
            assert_eq!(stored(), 1);
            let listener = bind_listener("127.0.0.1:0").await.unwrap();
            let mut running = Prepared {
                served: listener.local_addr().unwrap().to_string(),
                at_start: config.current(),
                config: config.clone(),
                services,
                listener,
                data_dir: data_dir.clone(),
                drain: Duration::from_secs(1),
            }
            .open();
            let edited = text("g1-ultra-tier");
            let edited = if loads { edited } else { format!("{edited}[") };
            std::fs::write(&path, edited).unwrap();
            // Keeps the plan-change watch out of it, which would lift them
            // while `release` waits, or after it.
            config.set_handed_over(true);
            SwapHooks {
                running: &mut running,
            }
            .release()
            .await;
            assert!(!db.holds_lock());
            assert_eq!(pool.locks().get(&key, pool.now()).is_none(), loads);
            assert_eq!(stored(), usize::from(!loads));
            let plan = config.current().account("a").unwrap().plan_tier.clone();
            assert_eq!(plan == "g1-ultra-tier", loads);
        }
    }

    /// A failed upgrade starts the background work again, with a new signal.
    #[tokio::test]
    async fn a_stop_ends_the_sweep_of_homes_until_the_work_starts_again() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RouterConfig::parse(&format!(
            "[server]\ndata_dir = {:?}\n[[accounts]]\nid = \"a\"\nprovider = \"muse\"\n",
            dir.path().display().to_string()
        ))
        .unwrap();
        let config = ConfigStore::new(cfg, None).unwrap();
        let services = bootstrap(
            config.clone(),
            pill_router_core::system_clock(),
            Some(MasterKey::generate()),
        )
        .unwrap();
        let home = dir.path().join("homes/muse/gone");
        std::fs::create_dir_all(&home).unwrap();
        let two_days_ago = SystemTime::now() - Duration::from_secs(48 * 3600);
        let file = std::fs::File::open(&home).unwrap();
        file.set_modified(two_days_ago).unwrap();

        let (_stop, stopped) = watch::channel(true);
        spawn_maintenance(&services, &config, stopped)
            .await
            .unwrap();
        assert!(home.exists());

        let (stop, running) = watch::channel(false);
        let task = spawn_maintenance(&services, &config, running);
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while home.exists() {
            assert!(std::time::Instant::now() < deadline, "it never swept");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stop.send(true).unwrap();
        task.await.unwrap();
    }

    /// At start, once, and only for accounts that are on and signed in.
    #[tokio::test]
    async fn the_maintenance_warns_of_logins_that_end_soon() {
        use pill_router_core::events::{ActivityQuery, ActivitySeverity};
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().display().to_string();
        let account = |id: &str, provider: &str, enabled: bool| {
            format!(
                "[[accounts]]\nid = \"{id}\"\nprovider = \"{provider}\"\nlabel = \"Claude {id}\"\nenabled = {enabled}\n"
            )
        };
        let cfg = RouterConfig::parse(&format!(
            "[server]\ndata_dir = {data_dir:?}\n{}{}{}{}",
            account("on", "claude_code", true),
            account("off", "claude_code", false),
            account("out", "claude_code", true),
            account("other", "codex", true),
        ))
        .unwrap();
        let config = ConfigStore::new(cfg, None).unwrap();
        let services = bootstrap(
            config.clone(),
            pill_router_core::system_clock(),
            Some(MasterKey::generate()),
        )
        .unwrap();
        let db = &services.db;
        let now = chrono::Utc::now();
        let cred = pill_router_core::OAuthCredential {
            access_token: "t".into(),
            ..Default::default()
        };
        for a in &config.current().accounts {
            db.ensure_account(&a.id, a.provider, "").unwrap();
            db.set_account_credential(&services.vault, &a.id, &cred.to_secret(), None)
                .unwrap();
            db.record_login(&a.id, now, Some(now + chrono::Duration::days(5)))
                .unwrap();
        }
        let mut q = AccountQuota::new("out", SubscriptionProvider::ClaudeCode, now);
        q.needs_signin = true;
        services.pool.quotas().upsert(q);

        for _ in 0..2 {
            let (_stop, stopped) = watch::channel(true);
            spawn_maintenance(&services, &config, stopped)
                .await
                .unwrap();
        }
        let page = db.query_activity_events(&ActivityQuery::default()).unwrap();
        let warnings: Vec<_> = page
            .events
            .iter()
            .filter(|e| e.severity == ActivitySeverity::Warn)
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let detail = warnings[0].detail.as_ref().unwrap();
        assert_eq!(detail["accounts"], json!(["on"]));
        assert_eq!(warnings[0].account_id.as_deref(), Some("on"));
        let summary = &warnings[0].summary;
        assert!(summary.starts_with("Claude on login ends "), "{summary}");
    }

    fn panic_fixture() -> (tempfile::TempDir, ConfigStore, Services) {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().display().to_string();
        let cfg = RouterConfig::parse(&format!("[server]\ndata_dir = {data_dir:?}\n")).unwrap();
        let config = ConfigStore::new(cfg, None).unwrap();
        let services = bootstrap(
            config.clone(),
            pill_router_core::system_clock(),
            Some(MasterKey::generate()),
        )
        .unwrap();
        // From now on nothing can be done with the stored session bindings.
        let db = &services.db;
        db.with(|c| c.execute("DROP TABLE session_affinity", []))
            .unwrap();
        (dir, config, services)
    }

    /// A chore that panics every minute keeps neither the loop nor the other
    /// chores from running.
    #[tokio::test(start_paused = true)]
    async fn the_maintenance_outlives_a_chore_that_panics() {
        let (_dir, config, services) = panic_fixture();
        let db = services.db.clone();
        let put_old_signature = || {
            db.put_signature("claude", "k", "s").unwrap();
            let old = "2020-01-01T00:00:00Z";
            db.with(|c| c.execute("UPDATE thought_signatures SET created_at = ?1", [old]))
                .unwrap();
        };
        let kept = || db.get_signature("claude", "k").unwrap().is_some();
        let log = TestLog::panicking_at("session affinity prune failed");
        let ended = || log.lines("pruning session affinity ended unexpectedly");
        let (stop, stopped) = watch::channel(false);
        let task = spawn_maintenance(&services, &config, stopped);

        for minute in 1..=2 {
            put_old_signature();
            tokio::time::sleep(Duration::from_secs(30)).await;
            assert_eq!(ended().len(), minute - 1, "no retry before its time");
            assert!(kept());
            tokio::time::sleep(Duration::from_secs(30)).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(ended().len(), minute, "{:?}", ended());
            assert!(!kept(), "the chore after it did not run");
        }
        assert_eq!(log.lines("hunter2"), [""; 0]);
        assert!(!task.is_finished());
        stop.send(true).unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_blocking_chore_that_panics_is_logged_without_its_text() {
        let log = TestLog::listen();
        blocking_chore("a chore", || panic!("{PANIC_TEXT}")).await;
        assert_eq!(log.lines("ERROR").len(), 1);
        assert_eq!(log.lines("a chore ended unexpectedly").len(), 1);
        assert_eq!(log.lines("hunter2"), [""; 0]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_affinity_flusher_outlives_a_write_that_panics() {
        let (_dir, _, services) = panic_fixture();
        let pool = &services.pool;
        pool.affinity().bind("m", "s", "acct:a", pool.now());
        let log = TestLog::panicking_at("could not persist sticky session bindings");
        let (stop, stopped) = watch::channel(false);
        let task = spawn_affinity_flusher(&services, stopped);
        for n in 0..3 {
            let ended = log.lines("saving session affinity ended unexpectedly");
            assert_eq!(ended.len(), n, "{ended:?}");
            tokio::time::sleep(Duration::from_secs(AFFINITY_FLUSH_SECS)).await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(log.lines("hunter2"), [""; 0]);
        assert!(!task.is_finished());
        stop.send(true).unwrap();
        task.await.unwrap();
    }

    /// A client that disconnects while its request refreshes the account's
    /// token drops that request, but not the refresh: the provider has spent
    /// the single-use refresh token, so its replacement is stored and the
    /// next request uses it.
    async fn disconnect_during_a_token_refresh(expires_in: i64) {
        use tokio::io::AsyncWriteExt;
        let (base, provider) = Provider::start().await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = RouterConfig::parse(&format!(
            r#"
            [server]
            data_dir = {data:?}
            [pollers]
            enabled = false
            anthropic_base_url = "{base}"
            [signin.claude_code]
            token_url = "{base}/oauth/token"
            [[accounts]]
            id = "a"
            provider = "claude_code"
            http_oauth_enabled = true
            [[models]]
            model = "claude-opus-5-5"
            [[models.tiers]]
            target = {{ kind = "subscription_pool", provider = "claude_code" }}
            "#,
            data = dir.path().join("data").display().to_string(),
        ))
        .unwrap();
        let services = bootstrap(
            ConfigStore::new(cfg, None).unwrap(),
            pill_router_core::system_clock(),
            Some(MasterKey::generate()),
        )
        .unwrap();
        let old = pill_router_core::OAuthCredential {
            access_token: "old-at".into(),
            refresh_token: Some("old-rt".into()),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::seconds(expires_in)),
            ..Default::default()
        };
        pill_router_acp::store_vault_credential(&services.db, &services.vault, "a", &old).unwrap();
        services.db.set_account_status("a", "active", None).unwrap();
        let listener = bind_listener("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut front = Front::new(listener, build_router(&services));
        front.accept();
        let body = json!({"model": "claude-opus-5-5", "max_tokens": 8, "stream": true,
            "messages": [{"role": "user", "content": "ping"}]});

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let text = body.to_string();
        let request = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
            text.len()
        );
        client.write_all(request.as_bytes()).await.unwrap();
        let wait = Duration::from_secs(30);
        let mut exchanges = provider.exchanges.subscribe();
        tokio::time::timeout(wait, exchanges.wait_for(|n| *n == 1))
            .await
            .expect("no refresh was sent")
            .unwrap();
        drop(client);
        // The connection's task ended, and the request it served with it.
        let mut conns = front.conns.subscribe();
        tokio::time::timeout(wait, conns.wait_for(|n| *n == 0))
            .await
            .expect("the request outlived its client")
            .unwrap();
        assert!(provider.served.lock().is_empty());

        provider.open.send_replace(true);
        let next = reqwest::Client::new()
            .post(format!("http://{addr}/v1/messages"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = next.status();
        let answer = next.text().await.unwrap();
        assert_eq!(*provider.exchanges.borrow(), 1, "{status} {answer}");
        assert!(status.is_success(), "{status} {answer}");
        assert!(answer.contains("pong"), "{answer}");
        assert_eq!(*provider.served.lock(), ["Bearer new-at"]);
        let stored = pill_router_acp::credentials::load_vault_credential(
            &services.db,
            &services.vault,
            SubscriptionProvider::ClaudeCode,
            "a",
        )
        .unwrap()
        .unwrap();
        assert_eq!(stored.access_token.expose(), "new-at");
        assert_eq!(stored.refresh_token.unwrap().expose(), "new-rt");
        let account = services.db.get_account("a").unwrap().unwrap();
        assert_eq!(account.status, "active");
    }

    /// An expiring token is refreshed before the request is sent.
    #[tokio::test]
    async fn a_client_that_disconnects_during_a_token_refresh_keeps_the_account() {
        disconnect_during_a_token_refresh(30).await;
    }

    /// A token the provider refuses (401) is refreshed after that.
    #[tokio::test]
    async fn a_client_that_disconnects_during_a_refresh_after_a_401_keeps_the_account() {
        disconnect_during_a_token_refresh(3600).await;
    }

    /// Linux only: more connections than the old 128 backlog all complete
    /// their handshake while nothing accepts them.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn bind_listener_queues_more_than_128_pending_connections() {
        const N: usize = 200;
        let somaxconn = std::fs::read_to_string("/proc/sys/net/core/somaxconn")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if somaxconn <= N {
            return;
        }
        let l = bind_listener("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let connects = (0..N).map(|_| {
            tokio::time::timeout(
                Duration::from_millis(2000),
                tokio::net::TcpStream::connect(addr),
            )
        });
        let results = futures::future::join_all(connects).await;
        let ok = results.iter().filter(|r| matches!(r, Ok(Ok(_)))).count();
        assert_eq!(ok, N);
    }

    fn sess(v: &str) -> SessionKey {
        SessionKey {
            value: v.into(),
            source: SessionKeySource::Header,
            field: "x-claude-code-session-id".into(),
        }
    }

    #[test]
    fn routing_priorities_restore_into_a_fresh_router() {
        use pill_router_core::routing::{RESTING, RoutingPriority};
        let cfg = RouterConfig::parse(CFG).unwrap();
        let db = Database::open_in_memory().unwrap();
        let clock: SharedClock = Arc::new(ManualClock::new(chrono::Utc::now()));
        db.set_account_routing_priority("a", RoutingPriority::Rest)
            .unwrap();
        db.set_account_routing_priority("b", RoutingPriority::UseFirst)
            .unwrap();
        let pool = ModelPoolRouter::new(clock);
        restore_priorities(&db, &pool);
        assert_eq!(pool.priorities().get("a"), RoutingPriority::Rest);
        assert_eq!(pool.priorities().get("b"), RoutingPriority::UseFirst);
        let plan = pool.plan(&cfg, "claude-opus-5-5", None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:b"]);
        assert!(
            plan.tiers[0]
                .skipped
                .iter()
                .any(|(k, why)| k == "acct:a" && why == RESTING)
        );
    }

    #[test]
    fn a_live_verification_latch_restores_whatever_the_stored_status() {
        use pill_router_acp::validation::META_VALIDATION_OBSERVED;
        use pill_router_core::SubscriptionProvider::ClaudeCode;
        let cfg = RouterConfig::parse(CFG).unwrap();
        let db = Database::open_in_memory().unwrap();
        let clock: SharedClock = Arc::new(ManualClock::new(chrono::Utc::now()));
        // `a` was latched, then its status was rewritten; `b` has a status
        // alone (no latch), as a poll leaves it.
        db.upsert_account("a", ClaudeCode, "a", "active").unwrap();
        db.set_account_status("a", "error", Some("poll timed out"))
            .unwrap();
        db.set_account_meta("a", META_VALIDATION_OBSERVED, &clock.now().to_rfc3339())
            .unwrap();
        db.upsert_account("b", ClaudeCode, "b", "active").unwrap();
        db.set_account_status("b", "validation_required", None)
            .unwrap();
        let pool = ModelPoolRouter::new(clock.clone());
        restore_quotas(&cfg, &db, &pool, &clock).unwrap();
        for id in ["a", "b"] {
            let q = pool.quotas().get(id).expect(id);
            assert!(q.validation_required && !q.needs_signin, "{id}: {q:?}");
        }
        // Neither is planned before its first poll.
        let chain = pool
            .plan(&cfg, "claude-opus-5-5", None)
            .map(|p| p.chain())
            .unwrap_or_default();
        assert!(chain.is_empty(), "{chain:?}");
    }

    /// Answers with what it holds, and fails without.
    struct OnePoll(parking_lot::Mutex<Option<pill_router_acp::PollResult>>);

    #[async_trait::async_trait]
    impl pill_router_acp::QuotaPoller for OnePoll {
        fn provider(&self) -> pill_router_core::SubscriptionProvider {
            pill_router_core::SubscriptionProvider::ClaudeCode
        }
        async fn poll(
            &self,
            _: &pill_router_core::config::AccountConfig,
            _: Option<&pill_router_core::OAuthCredential>,
        ) -> Result<pill_router_acp::PollResult, pill_router_acp::PollError> {
            let down = || pill_router_acp::PollError::Transport("upstream down".into());
            self.0.lock().clone().ok_or_else(down)
        }
    }

    #[tokio::test]
    async fn a_sign_in_block_outlives_a_failed_poll_and_a_restart() {
        use pill_router_acp::{PollResult, PollerLoop, PollerRegistry};
        use pill_router_core::MasterKey;
        for needs_signin in [true, false] {
            let cfg = RouterConfig::parse(CFG).unwrap();
            let db = Database::open_in_memory().unwrap();
            let clock: SharedClock = Arc::new(ManualClock::new(chrono::Utc::now()));
            let poller = Arc::new(OnePoll(parking_lot::Mutex::new(Some(PollResult {
                needs_signin,
                validation_required: !needs_signin,
                ..Default::default()
            }))));
            let mut pollers = PollerRegistry::new();
            pollers.insert(
                pill_router_core::SubscriptionProvider::ClaudeCode,
                poller.clone(),
            );
            let polls = PollerLoop::new(
                ConfigStore::new(cfg.clone(), None).unwrap(),
                Arc::new(ModelPoolRouter::new(clock.clone())),
                db.clone(),
                Arc::new(Vault::new(MasterKey::generate())),
                pollers,
            );
            polls.account_health_check("a").await.unwrap();
            *poller.0.lock() = None;
            let failed = polls.account_health_check("a").await.unwrap();
            assert_eq!(failed.status, "error");

            let pool = ModelPoolRouter::new(clock.clone());
            restore_quotas(&cfg, &db, &pool, &clock).unwrap();
            let q = pool.quotas().get("a").expect("restored");
            assert_eq!(
                (q.needs_signin, q.validation_required),
                (needs_signin, !needs_signin)
            );
            let plan = pool.plan(&cfg, "claude-opus-5-5", None).unwrap();
            assert_eq!(plan.chain(), vec!["acct:b"]);
        }
    }

    #[test]
    fn account_organizations_restore_into_a_fresh_router() {
        use pill_router_core::META_ORG_REF;
        let db = Database::open_in_memory().unwrap();
        let clock: SharedClock = Arc::new(ManualClock::new(chrono::Utc::now()));
        db.set_account_meta("a", META_ORG_REF, "org-team").unwrap();
        db.set_account_meta("b", META_ORG_REF, "org-solo").unwrap();
        let pool = ModelPoolRouter::new(clock);
        assert_eq!(pool.orgs().get("a"), None);
        restore_org_refs(&db, &pool);
        assert_eq!(pool.orgs().get("a").as_deref(), Some("org-team"));
        assert_eq!(pool.orgs().get("b").as_deref(), Some("org-solo"));
        assert_eq!(pool.orgs().len(), 2);
    }

    #[test]
    fn bindings_flush_and_restore_into_a_fresh_router() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let db = Database::open_in_memory().unwrap();
        let t0 = chrono::Utc::now();
        let manual = ManualClock::new(t0);
        let clock: SharedClock = Arc::new(manual.clone());

        let before = ModelPoolRouter::new(clock.clone());
        restore_affinity(&cfg, &db, &before, &clock);
        // `b` is not the natural first pick: only affinity keeps a session there.
        before.bind("claude-opus-5-5", &sess("warm-thread"), "acct:b");
        flush_affinity(&db, &before);
        manual.advance(chrono::Duration::hours(2));
        before.bind("claude-opus-5-5", &sess("fresh-thread"), "acct:b");
        flush_affinity(&db, &before);
        drop(before);

        let raw_in_db: i64 = db
            .with(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM session_affinity WHERE session_hash LIKE '%thread%' OR target LIKE '%thread%'",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert_eq!(raw_in_db, 0);

        let after = ModelPoolRouter::new(clock.clone());
        restore_affinity(&cfg, &db, &after, &clock);
        let p = after
            .plan(&cfg, "claude-opus-5-5", Some(&sess("fresh-thread")))
            .unwrap();
        assert_eq!(
            p.affinity,
            AffinityDecision::Hit {
                target: "acct:b".into()
            }
        );
        // The binding idle past the session TTL is not restored.
        assert_eq!(
            after
                .plan(&cfg, "claude-opus-5-5", Some(&sess("warm-thread")))
                .unwrap()
                .affinity,
            AffinityDecision::NewBinding
        );
        // Rows idle past the TTL are pruned from storage by age.
        flush_affinity(&db, &after);
        assert_eq!(
            db.prune_session_affinity(clock.now() - chrono::Duration::hours(1))
                .unwrap(),
            1
        );
    }

    const LOCK_CFG: &str = r#"
        [[accounts]]
        id = "a"
        provider = "claude_code"
        [[accounts]]
        id = "b"
        provider = "claude_code"
        [[accounts]]
        id = "c"
        provider = "claude_code"
        [[accounts]]
        id = "d"
        provider = "claude_code"
        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        target = { kind = "subscription_pool", provider = "claude_code" }
    "#;
    const OPUS: &str = "claude-opus-5-5";

    /// A router whose lock changes are written to `db`, as `bootstrap` wires it.
    fn recorded_router(db: &Database, clock: &SharedClock) -> ModelPoolRouter {
        let pool = ModelPoolRouter::new(clock.clone());
        pool.locks().add_observer(Arc::new(
            pill_router_core::usage_study::LedgerLockRecorder::new(db.clone(), clock.clone()),
        ));
        pool
    }

    fn sorted(mut v: Vec<(String, QuotaLock)>) -> Vec<(String, QuotaLock)> {
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// (target, kind) of each router `lock` / `unlock` row, oldest first.
    fn lock_rows(db: &Database, now: chrono::DateTime<chrono::Utc>) -> Vec<(String, &'static str)> {
        use pill_router_core::usage_study::LedgerKind;
        db.ledger_entries(
            None,
            now - chrono::Duration::days(1),
            now + chrono::Duration::days(1),
        )
        .unwrap()
        .into_iter()
        .filter_map(|r| {
            let kind = match r.entry.kind {
                LedgerKind::Lock => "lock",
                LedgerKind::Unlock => "unlock",
                _ => return None,
            };
            let target = match r.entry.model {
                Some(m) => account_model_key(&r.entry.account_id, &m),
                None => account_key(&r.entry.account_id),
            };
            Some((target, kind))
        })
        .collect()
    }

    /// Locks driven through the real table and ledger recorder come back
    /// after a restart exactly as they were when they are hard and still
    /// running; every way a lock is cleared writes an `unlock` row that keeps
    /// it from coming back, and transient locks never do.
    #[test]
    fn hard_locks_recorded_to_the_ledger_restore_into_a_fresh_router() {
        let cfg = RouterConfig::parse(LOCK_CFG).unwrap();
        let db = Database::open_in_memory().unwrap();
        // Whole seconds: the ledger keeps microseconds.
        let t0 = chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp(), 0).unwrap();
        let manual = ManualClock::new(t0);
        let clock: SharedClock = Arc::new(manual.clone());
        let minutes = chrono::Duration::minutes;
        let step = || {
            manual.advance(minutes(1));
            clock.now()
        };

        let before = recorded_router(&db, &clock);
        let locks = before.locks();
        // (a) Hard locks still running at the restart: a whole account
        // (extended once, so its newest row counts) and one model of another.
        locks.observe_rejection(
            &account_key("a"),
            LockKind::Hard,
            t0,
            t0 + chrono::Duration::days(6),
            "weekly spent",
        );
        let at = step();
        locks.observe_rejection(
            &account_key("a"),
            LockKind::Hard,
            at,
            t0 + chrono::Duration::days(7),
            "weekly spent again",
        );
        let at = step();
        locks.observe_rejection(
            &account_model_key("b", OPUS),
            LockKind::Hard,
            at,
            at + chrono::Duration::hours(3),
            "model spent",
        );
        // A learned model exclusion (a day long, through the router as the
        // lock sites install it) comes back too.
        let (excluded_for, excluded) = HarnessRejection::Excluded.lock();
        step();
        before.observe_rejection(
            &account_model_key("a", OPUS),
            LockKind::Hard,
            Some(excluded_for),
            None,
            excluded,
        );
        // (b) Hard locks cleared before the restart, one per clear path.
        let at = step();
        for key in [
            account_key("b"),
            account_key("c"),
            account_model_key("c", OPUS),
            account_key("d"),
        ] {
            locks.observe_rejection(&key, LockKind::Hard, at, at + minutes(50), "spent");
        }
        before.observe_rejection(
            &account_model_key("d", "gemini-x"),
            LockKind::Hard,
            Some(excluded_for),
            None,
            excluded,
        );
        let at = step();
        assert!(locks.observe_success(&account_key("b"), at));
        locks.clear(&account_key("c"));
        locks.clear_prefix(&format!("{}:", account_key("c")));
        assert!(before.clear_hard_lock(&account_key("d"), at));
        // A plan change lifts an exclusion.
        assert_eq!(before.lift_exclusions("d"), 1);
        // (c) A transient lock still running at the restart.
        locks.observe_rejection(
            &account_model_key("d", OPUS),
            LockKind::Transient,
            at,
            at + minutes(30),
            "busy",
        );

        // Every clear path wrote an `unlock` row.
        let rows = lock_rows(&db, t0);
        for key in [
            account_key("b"),
            account_key("c"),
            account_model_key("c", OPUS),
            account_key("d"),
            account_model_key("d", "gemini-x"),
        ] {
            assert!(
                rows.contains(&(key.clone(), "unlock")),
                "{key} cleared without an unlock row: {rows:?}"
            );
        }

        // Restart a few minutes later.
        manual.advance(minutes(3));
        let now = clock.now();
        let running = sorted(locks.snapshot(now));
        let hard: Vec<_> = running
            .iter()
            .filter(|(_, l)| l.kind == LockKind::Hard)
            .cloned()
            .collect();
        assert_eq!(
            hard.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            [
                account_key("a"),
                account_model_key("a", OPUS),
                account_model_key("b", OPUS)
            ]
        );
        assert!(
            running
                .iter()
                .any(|(k, l)| *k == account_model_key("d", OPUS) && l.kind == LockKind::Transient)
        );
        drop(before);

        let after = recorded_router(&db, &clock);
        let written = lock_rows(&db, t0).len();
        restore_locks(&cfg, &db, &after, &clock);
        // The same hard locks, with the same end, reason and start; the
        // cleared and transient ones stay off.
        assert_eq!(sorted(after.locks().snapshot(now)), hard);
        assert_eq!(
            after.locks().get(&account_key("a"), now).unwrap().reason,
            "weekly spent again"
        );
        let exclusion = after
            .locks()
            .get(&account_model_key("a", OPUS), now)
            .unwrap();
        assert_eq!(exclusion.reason, HARNESS_MODEL_EXCLUDED);
        assert_eq!(
            exclusion.until - exclusion.rejected_at,
            chrono::Duration::seconds(HARNESS_MODEL_EXCLUDED_SECS)
        );
        // Restoring wrote nothing.
        assert_eq!(lock_rows(&db, t0).len(), written);

        // A restored lock that heals writes its own `unlock`, so the next
        // restart leaves it off too.
        let at = step();
        assert!(after.locks().observe_success(&account_key("a"), at));
        assert_eq!(
            lock_rows(&db, t0).last(),
            Some(&(account_key("a"), "unlock"))
        );
        let again = recorded_router(&db, &clock);
        restore_locks(&cfg, &db, &again, &clock);
        assert_eq!(
            sorted(again.locks().snapshot(clock.now())),
            hard[1..].to_vec()
        );
    }

    /// A stored model holding spaces or a `[redacted]` mark is not a key the
    /// router locks and is skipped (the recorder writes no row for a model
    /// the ledger would clean: `lock_rows_skip_models_the_ledger_would_clean`);
    /// a row time ahead of the clock is restored as starting now, so a
    /// success sent from now on still heals it.
    #[test]
    fn restore_skips_cleaned_models_and_clamps_a_future_row_time() {
        use pill_router_core::usage_study::ts_text;
        let cfg = RouterConfig::parse(CFG).unwrap();
        let db = Database::open_in_memory().unwrap();
        let now = chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp(), 0).unwrap();
        let clock: SharedClock = Arc::new(ManualClock::new(now));
        let until = now + chrono::Duration::hours(1);
        let past = now - chrono::Duration::minutes(10);
        let future = now + chrono::Duration::minutes(10);
        for (ts, account, model) in [
            (past, "a", Some("claude opus")),
            (past, "a", Some("claude-[redacted]")),
            (past, "a", Some(OPUS)),
            (future, "b", None),
        ] {
            db.with(|c| {
                c.execute(
                    "INSERT INTO lease_ledger(ts, kind, source, account_id, model, lock_kind, lock_until, reason, attributed_at)
                     VALUES (?1, 'lock', 'router', ?2, ?3, 'hard', ?4, 'spent', ?1)",
                    (ts_text(ts), account, model, ts_text(until)),
                )
            })
            .unwrap();
        }
        let pool = ModelPoolRouter::new(clock.clone());
        restore_locks(&cfg, &db, &pool, &clock);
        let got = sorted(pool.locks().snapshot(now));
        let lock = |rejected_at| QuotaLock {
            kind: LockKind::Hard,
            rejected_at,
            until,
            reason: "spent".into(),
        };
        assert_eq!(
            got,
            [
                (account_model_key("a", OPUS), lock(past)),
                (account_key("b"), lock(now)),
            ]
        );
        // Not clamped, a success sent now would be older than the lock.
        assert!(pool.locks().observe_success(&account_key("b"), now));
    }
}
