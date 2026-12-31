//! Live model discovery: asks providers which models they serve and records
//! the answers in the model catalog (`pill_router_core::catalog`).
//!
//! Sources over HTTP, each with its own bounded timeout, at most
//! [`SYNC_CONCURRENCY`] at a time:
//!
//! - **Codex** accounts: `GET {pollers.openai_base_url}/backend-api/codex/models`
//!   with the account's OAuth token, asked as the Codex CLI of
//!   [`codex_client_version`] (the list hides models newer than the client;
//!   efforts from `supported_reasoning_levels` and `default_reasoning_level`;
//!   speed tiers from `service_tiers`, `additional_speed_tiers` and
//!   `default_service_tier`; entries with `visibility: "hide"` skipped).
//! - **Claude Code** accounts: `GET {pollers.anthropic_base_url}/v1/models`
//!   with the account's OAuth token.
//! - **API providers** with `discovery.enabled = true` only: the provider's
//!   model list (dialect default path, or `discovery.models_path`) with the
//!   same headers its completions use (dialect auth from its first stored
//!   key, if any, then its custom `headers`). The list URL must keep the
//!   scheme, host and port of `base_url`, checked before any key is
//!   attached.
//!
//! **Antigravity** accounts are never asked over HTTP (ACP-only). Side by
//! side with the HTTP sources, each under its own lock (a refresh with no
//! Antigravity account in scope never waits on a probe), they are probed
//! through the account's poller ([`crate::pollers::QuotaPoller::list_models`]),
//! as many at a time as the poller loop has probe slots, each probe taking a
//! slot first, within [`ACP_SOURCE_TIMEOUT`] (slot wait included). Catalog
//! probes and quota polls share those slots first come first served: a
//! quota poll may queue behind catalog probes, but its budget starts only
//! once it holds a slot, so the wait never times it out. A probe sends `initialize`
//! and `session/new` and, when the session advertises a separate effort
//! option, switches the model option to each other offered model to read
//! its effort options; never a prompt. Its two lists are stored apart: the
//! server's `fetchAvailableModels` list replaces the account's poll rows
//! (only when it gave one); the offered models are added or refreshed as
//! passive rows. Each source's answer is stored as soon as it arrives,
//! inside its kind's lock, so a slow probe never delays an HTTP list. A
//! background pass probes an account again only once a probe of it has
//! listed models within [`ACP_BACKGROUND_PROBE_EVERY`] (or half of
//! `catalog.stale_ttl_secs`, when that is shorter, so rows never go stale
//! between probes); a probe that failed is retried on the next pass, and
//! each further failure in a row doubles the wait (two pass intervals, then
//! four, ...) up to that same cadence. A manual
//! refresh always probes. Without an Antigravity poller or server,
//! the accounts stay passive.
//!
//! **Grok** accounts are listed in that same pass, through the harness that
//! serves them: its CLI's own list of the account's models, without a session.
//!
//! **Muse** accounts are never asked over HTTP either: their models arrive
//! passively, from the models a harness offers in `session/new`.
//!
//! Models also arrive from a quota poll's probe (its
//! `fetchAvailableModels` list as poll rows, its offered models as passive
//! rows) and from every routed `session/new` (passive). A refresh reports
//! the sources it could not list actively under `passive_sources`.
//!
//! Requests go out on this service's own client, which never follows a
//! redirect and ignores proxy environment variables, so a credential only
//! ever reaches the host it was meant for.
//!
//! A source that fails (transport error, timeout, HTTP error, a rejected
//! credential, bad JSON, no credential, a list with no usable id, a panic) keeps
//! every row it listed before; the error is logged and returned without
//! secrets. A model list that rejects a credential (401/403) never triggers
//! a token refresh: the quota poller owns the refresh rules. A good answer
//! replaces the source's poll rows (persisted first); rows a harness
//! offered passively stay. Every pass prunes rows older than
//! `catalog.stale_ttl_secs`. Discovered models never reach the config file.
//!
//! **Model list preview** ([`CatalogSync::preview_api_models`]): one API
//! provider's model list, asked on demand for the portal's model picker. It
//! goes through the same host-locked, no-redirect, no-proxy request as
//! discovery, works whether or not discovery or the catalog is on, never
//! records anything in the catalog and never waits for a running pass.
//! Answers are kept in memory for [`PREVIEW_TTL`] (at most
//! [`PREVIEW_CACHE_MAX`] providers), keyed by the provider id and its
//! dialect, base URL and list path, and dropped when the provider changes.

use chrono::{DateTime, Utc};
use futures::StreamExt;
use parking_lot::Mutex;
use pill_router_core::catalog::{
    DiscoveredEntry, DiscoveredSourceKind, SPEED_WIRE_DEFAULT, SpeedTier, normalize_effort_pair,
    normalize_speed_pair, stale_cutoff,
};
use pill_router_core::config::{
    ANTHROPIC_API_VERSION, AccountConfig, ApiProviderConfig, PollerConfig, api_auth_headers,
};
use pill_router_core::netguard::{Destination, OutboundClient, Refusal};
use pill_router_core::panics::contain;
use pill_router_core::routing::ModelPoolRouter;
use pill_router_core::{
    ApiDialect, ConfigStore, Database, OAuthCredential, RouterConfig, SubscriptionProvider, Vault,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use url::Url;

use crate::pollers::{
    ANTHROPIC_OAUTH_BETA, ANTIGRAVITY_PROBE_CONCURRENCY, ListedModels, PollError, PollerLoop,
    anthropic_user_agent,
};
use crate::removal::unless_removed;
use crate::util::first;

/// Sources polled at once.
pub const SYNC_CONCURRENCY: usize = 4;
/// Budget of one source's request (credential refresh included).
pub const SYNC_SOURCE_TIMEOUT: Duration = Duration::from_secs(15);
/// Budget of one ACP-only source's listing: a probe may wait for one of the
/// poller's probe slots before its own timeout starts.
pub const ACP_SOURCE_TIMEOUT: Duration = Duration::from_secs(300);
/// Least wait before a background pass probes the same ACP-only account
/// again after a probe that listed its models (a manual refresh always
/// probes). Capped at half of `catalog.stale_ttl_secs`.
pub const ACP_BACKGROUND_PROBE_EVERY: Duration = Duration::from_secs(3600);
/// Largest model-list body read.
pub const MAX_LIST_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Codex CLI version reported to the Codex model list by default. The list
/// only returns models whose minimum client version is at most this one.
pub const CODEX_CLIENT_VERSION: &str = "0.179.0";
/// Least wait between background passes, whatever the config says.
pub const MIN_POLL_INTERVAL: Duration = Duration::from_secs(30);
/// Connect timeout of the discovery client.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a model list preview is reused.
pub const PREVIEW_TTL: Duration = Duration::from_secs(300);
/// Providers whose model list preview is kept at once.
pub const PREVIEW_CACHE_MAX: usize = 64;
/// Most models one preview returns (the rest are left out, `truncated`).
pub const PREVIEW_MAX_MODELS: usize = 5000;

/// What a refresh covers: every source (`None`s), one kind, or one source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefreshScope {
    pub source_kind: Option<DiscoveredSourceKind>,
    pub source_id: Option<String>,
}

impl RefreshScope {
    fn wants(&self, kind: DiscoveredSourceKind, id: &str) -> bool {
        self.source_kind.is_none_or(|k| k == kind)
            && self.source_id.as_deref().is_none_or(|s| s == id)
    }
}

/// One source a refresh listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefreshedSource {
    pub source_kind: DiscoveredSourceKind,
    pub source_id: String,
    pub models: usize,
}

/// One source a refresh could not list (no secrets in `message`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefreshError {
    pub source_kind: DiscoveredSourceKind,
    pub source_id: String,
    pub message: String,
}

/// A source whose models only arrive passively (ACP-only providers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PassiveSource {
    pub source_kind: DiscoveredSourceKind,
    pub source_id: String,
    pub provider: SubscriptionProvider,
}

/// Result of a refresh pass (redacted: ids and counts only).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RefreshSummary {
    pub enabled: bool,
    pub refreshed_sources: Vec<RefreshedSource>,
    /// Model rows recorded by this pass.
    pub discovered_models: usize,
    /// Stale rows pruned by this pass.
    pub pruned: usize,
    pub last_refresh_at: Option<DateTime<Utc>>,
    pub errors: Vec<RefreshError>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub passive_sources: Vec<PassiveSource>,
}

/// A refresh named a source that does not exist or never lists models.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RefreshScopeError {
    #[error("unknown model source `{0}`")]
    UnknownSource(String),
    #[error("api provider `{0}` does not have discovery enabled")]
    DiscoveryDisabled(String),
}

/// One model of a provider's model list preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreviewModel {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub image_generation: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
}

/// One API provider's model list, as its upstream lists it now (or as it
/// did at `fetched_at`, when `cached`). Ids and names only, no secrets.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProviderModelsPreview {
    pub provider_id: String,
    /// Sorted by id, each id once.
    pub models: Vec<PreviewModel>,
    pub cached: bool,
    pub fetched_at: DateTime<Utc>,
    /// The list held more than [`PREVIEW_MAX_MODELS`] models.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// How many models the list held before the cap.
    #[serde(skip)]
    pub total: usize,
}

/// A model list preview that could not be made (no secrets in the words).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PreviewError {
    #[error("unknown api provider `{0}`")]
    UnknownProvider(String),
    /// The provider has no model list (a 404 or 405 on the list path).
    #[error("{0}")]
    NoList(String),
    #[error("{0}")]
    Upstream(String),
}

struct PreviewEntry {
    fingerprint: String,
    preview: ProviderModelsPreview,
}

#[derive(Default)]
struct PreviewCache {
    entries: HashMap<String, PreviewEntry>,
    /// Providers whose list could not be read when last asked for, by
    /// fingerprint.
    failed: HashMap<String, String>,
    /// Bumped by every invalidation, so a list asked before a provider
    /// changed is never stored after the change.
    generation: u64,
}

/// What a cached preview depends on: a provider edit that changes any of
/// it misses the cache even before the explicit invalidation lands.
fn preview_fingerprint(p: &ApiProviderConfig) -> String {
    format!(
        "{}\n{}\n{}",
        p.dialect.as_str(),
        p.base_url.trim(),
        p.discovery
            .models_path
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
    )
}

/// Trimmed, non-empty ids, each once (first wins), sorted by id and capped,
/// and how many there were before the cap.
fn preview_models(listed: Vec<DiscoveredEntry>) -> (Vec<PreviewModel>, usize) {
    let mut by_id: std::collections::BTreeMap<String, PreviewModel> =
        std::collections::BTreeMap::new();
    for e in listed {
        let id = e.model_id.trim();
        if id.is_empty() || by_id.contains_key(id) {
            continue;
        }
        by_id.insert(
            id.to_string(),
            PreviewModel {
                id: id.to_string(),
                display_name: e
                    .display_name
                    .map(|n| n.trim().to_string())
                    .filter(|n| !n.is_empty() && n != id),
                image_generation: e.image_generation,
                efforts: e.efforts,
                default_effort: e.default_effort,
            },
        );
    }
    let total = by_id.len();
    (
        by_id.into_values().take(PREVIEW_MAX_MODELS).collect(),
        total,
    )
}

/// A source listed over HTTP in one pass.
#[derive(Debug, Clone)]
enum Source {
    Account(AccountConfig),
    Api(Box<ApiProviderConfig>),
}

impl Source {
    fn kind(&self) -> DiscoveredSourceKind {
        match self {
            Source::Account(_) => DiscoveredSourceKind::Subscription,
            Source::Api(_) => DiscoveredSourceKind::ApiProvider,
        }
    }

    fn id(&self) -> &str {
        match self {
            Source::Account(a) => &a.id,
            Source::Api(p) => &p.id,
        }
    }
}

/// What probing one ACP-only account gave: its lists, or `None` when it can
/// only be learned passively (nothing to probe it with here).
type AcpListed = Result<Option<ListedModels>, String>;

/// One listed source's stored outcome: how many models it listed, or why
/// not, in plain words.
type Stored = Result<usize, String>;

/// Plain words for an ACP-only account whose probe did not answer in time.
const ACP_TIMED_OUT: &str = "the Antigravity server did not answer in time";
/// Plain words for any other failed ACP-only listing (the details are logged).
const ACP_FAILED: &str = "could not ask the Antigravity server for its models";
/// What is said of a source whose listing panicked: never the panic's own
/// text, which can quote a provider's reply.
const LISTING_PANICKED: &str = "the model listing ended unexpectedly";

/// List and store one source, `run`. A panic is that source's failure alone:
/// the others of the pass go on.
async fn guarded<T>(run: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    contain("a model listing", run)
        .await
        .unwrap_or_else(|| Err(LISTING_PANICKED.to_string()))
}

/// The catalog sync service (see the module docs).
pub struct CatalogSync {
    config: ConfigStore,
    db: Database,
    pool: Arc<ModelPoolRouter>,
    vault: Arc<Vault>,
    http: OutboundClient,
    poller: Arc<PollerLoop>,
    last_refresh: Mutex<Option<DateTime<Utc>>>,
    /// One HTTP listing at a time (background and manual alike).
    http_pass: tokio::sync::Mutex<()>,
    /// One ACP listing at a time, apart from the HTTP one: a refresh with
    /// no ACP-only source never waits on a probe.
    acp_pass: tokio::sync::Mutex<()>,
    /// When a probe of each ACP-only account last listed its models
    /// (background passes skip it for [`acp_probe_every`]).
    acp_probed: Mutex<HashMap<String, Instant>>,
    /// Per ACP-only account whose probes keep failing: when the pass of the
    /// last failure started, and how many failed in a row (background
    /// passes skip it for [`acp_retry_after`]). A listing clears it, as do a
    /// sign-in and a re-enable ([`Self::clear_probe_backoff`]).
    acp_failed: Mutex<HashMap<String, (Instant, u32)>>,
    source_timeout: Mutex<Duration>,
    acp_source_timeout: Mutex<Duration>,
    preview_cache: Mutex<PreviewCache>,
}

impl CatalogSync {
    /// The service, with a guarded client of its own ([`OutboundClient`]).
    pub fn new(
        config: ConfigStore,
        db: Database,
        pool: Arc<ModelPoolRouter>,
        vault: Arc<Vault>,
        poller: Arc<PollerLoop>,
    ) -> Self {
        Self {
            config,
            db,
            pool,
            vault,
            http: OutboundClient::new(CONNECT_TIMEOUT),
            poller,
            last_refresh: Mutex::new(None),
            http_pass: tokio::sync::Mutex::new(()),
            acp_pass: tokio::sync::Mutex::new(()),
            acp_probed: Mutex::new(HashMap::new()),
            acp_failed: Mutex::new(HashMap::new()),
            source_timeout: Mutex::new(SYNC_SOURCE_TIMEOUT),
            acp_source_timeout: Mutex::new(ACP_SOURCE_TIMEOUT),
            preview_cache: Mutex::new(PreviewCache::default()),
        }
    }

    /// List models through `http` instead (one that looks names up elsewhere).
    pub fn with_http(mut self, http: OutboundClient) -> Self {
        self.http = http;
        self
    }

    /// Per-source budget (tests shorten it).
    pub fn set_source_timeout(&self, t: Duration) {
        *self.source_timeout.lock() = t;
    }

    /// Per-source budget of ACP-only sources (tests shorten it).
    pub fn set_acp_source_timeout(&self, t: Duration) {
        *self.acp_source_timeout.lock() = t;
    }

    /// Forget the failed probes of ACP-only account `id`, so the next
    /// background pass may probe it again at once (not waiting out the
    /// backoff). Called when the account is signed in or re-enabled.
    pub fn clear_probe_backoff(&self, id: &str) {
        self.acp_failed.lock().remove(id);
    }

    /// Whether background passes are backing off ACP-only account `id`
    /// after failed probes: how many failed in a row (tests check it).
    pub fn probe_failures(&self, id: &str) -> u32 {
        self.acp_failed.lock().get(id).map_or(0, |(_, n)| *n)
    }

    /// When the last pass finished.
    pub fn last_refresh_at(&self) -> Option<DateTime<Utc>> {
        *self.last_refresh.lock()
    }

    /// Check a scope names a real source before running it.
    fn check_scope(cfg: &RouterConfig, scope: &RefreshScope) -> Result<(), RefreshScopeError> {
        let Some(id) = scope.source_id.as_deref() else {
            return Ok(());
        };
        let account = cfg.account(id).filter(|_| {
            scope
                .source_kind
                .is_none_or(|k| k == DiscoveredSourceKind::Subscription)
        });
        let provider = cfg.api_provider(id).filter(|_| {
            scope
                .source_kind
                .is_none_or(|k| k == DiscoveredSourceKind::ApiProvider)
        });
        match (account, provider) {
            (None, None) => Err(RefreshScopeError::UnknownSource(id.to_string())),
            (None, Some(p)) if !p.discovery.enabled => {
                Err(RefreshScopeError::DiscoveryDisabled(id.to_string()))
            }
            _ => Ok(()),
        }
    }

    /// Ask every source in `scope` for its models now and record the
    /// answers. Waits for a listing of the same kind (HTTP, or ACP probes)
    /// already running to finish first. Every ACP-only account in scope is
    /// probed, however recently.
    pub async fn refresh(&self, scope: &RefreshScope) -> Result<RefreshSummary, RefreshScopeError> {
        let cfg = self.config.current();
        Self::check_scope(&cfg, scope)?;
        Ok(self.run_pass(&cfg, scope, false).await)
    }

    /// A background pass over every source (what [`Self::spawn`] runs): like
    /// [`Self::refresh`], except that ACP-only accounts a probe listed
    /// within the background probe cadence ([`ACP_BACKGROUND_PROBE_EVERY`],
    /// or half of `catalog.stale_ttl_secs`), or whose probes keep failing
    /// (backing off up to that cadence), are skipped.
    pub async fn refresh_background(&self) -> RefreshSummary {
        let cfg = self.config.current();
        self.run_pass(&cfg, &RefreshScope::default(), true).await
    }

    /// One pass over `scope`. `background`: ACP-only accounts a probe listed
    /// within [`acp_probe_every`], or backing off after failed probes
    /// ([`acp_retry_after`]), are skipped (left out of the summary).
    async fn run_pass(
        &self,
        cfg: &RouterConfig,
        scope: &RefreshScope,
        background: bool,
    ) -> RefreshSummary {
        let mut summary = RefreshSummary {
            enabled: cfg.catalog.enabled,
            refreshed_sources: Vec::new(),
            discovered_models: 0,
            pruned: 0,
            last_refresh_at: self.last_refresh_at(),
            errors: Vec::new(),
            passive_sources: Vec::new(),
        };
        if !cfg.catalog.enabled {
            return summary;
        }
        let mut sources = Vec::new();
        let mut acp_accounts = Vec::new();
        for a in cfg.accounts.iter().filter(|a| a.enabled) {
            if !scope.wants(DiscoveredSourceKind::Subscription, &a.id) {
                continue;
            }
            match a.provider {
                SubscriptionProvider::Codex | SubscriptionProvider::ClaudeCode => {
                    sources.push(Source::Account(a.clone()))
                }
                SubscriptionProvider::Antigravity | SubscriptionProvider::Grok => {
                    acp_accounts.push(a.clone())
                }
                SubscriptionProvider::Muse => summary.passive_sources.push(PassiveSource {
                    source_kind: DiscoveredSourceKind::Subscription,
                    source_id: a.id.clone(),
                    provider: a.provider,
                }),
            }
        }
        for p in cfg
            .api_providers
            .iter()
            .filter(|p| p.enabled && p.discovery.enabled)
        {
            if scope.wants(DiscoveredSourceKind::ApiProvider, &p.id) {
                sources.push(Source::Api(Box::new(p.clone())));
            }
        }

        // HTTP sources and ACP probes run side by side, each under its own
        // lock and at its own width, and each source is stored as soon as it
        // answers: slow probes never hold back a list.
        let (http_results, acp_results) = futures::join!(
            self.list_http_sources(cfg, sources),
            self.list_acp_accounts(cfg, acp_accounts, background),
        );

        for (kind, id, outcome) in http_results {
            record_outcome(&mut summary, kind, &id, outcome);
        }
        let kind = DiscoveredSourceKind::Subscription;
        for (a, outcome) in acp_results {
            match outcome {
                Some(outcome) => record_outcome(&mut summary, kind, &a.id, outcome),
                None => summary.passive_sources.push(PassiveSource {
                    source_kind: kind,
                    source_id: a.id.clone(),
                    provider: a.provider,
                }),
            }
        }
        let now = self.pool.now();
        summary
            .refreshed_sources
            .sort_by(|a, b| (a.source_kind, &a.source_id).cmp(&(b.source_kind, &b.source_id)));
        summary
            .errors
            .sort_by(|a, b| (a.source_kind, &a.source_id).cmp(&(b.source_kind, &b.source_id)));
        summary
            .passive_sources
            .sort_by(|a, b| (a.source_kind, &a.source_id).cmp(&(b.source_kind, &b.source_id)));

        let cutoff = stale_cutoff(cfg, now);
        match self.pool.catalog().prune_stored(&self.db, cutoff) {
            Ok(n) => summary.pruned = n,
            Err(e) => tracing::warn!(error = %e, "could not prune stale discovered models"),
        }

        *self.last_refresh.lock() = Some(now);
        summary.last_refresh_at = Some(now);
        summary
    }

    /// List every HTTP source, [`SYNC_CONCURRENCY`] at a time, each within
    /// the per-source budget, under the HTTP lock (not taken when there is
    /// nothing to list), storing each list as it arrives (still under the
    /// lock, so a later pass never overwrites it with an older list).
    async fn list_http_sources(
        &self,
        cfg: &RouterConfig,
        sources: Vec<Source>,
    ) -> Vec<(DiscoveredSourceKind, String, Stored)> {
        if sources.is_empty() {
            return Vec::new();
        }
        let _pass = self.http_pass.lock().await;
        let timeout = *self.source_timeout.lock();
        futures::stream::iter(sources)
            .map(|src| async move {
                // Taken before the list is asked for: an exclusion the
                // account earns while it is answering is newer evidence.
                let asked_at = self.pool.now();
                let outcome = guarded(async {
                    let listed = match tokio::time::timeout(timeout, self.list(cfg, &src)).await {
                        Ok(r) => r,
                        Err(_) => Err(format!("timed out after {}s", timeout.as_secs())),
                    };
                    listed.and_then(|models| self.store_http(&src, models, asked_at))
                })
                .await;
                (src.kind(), src.id().to_string(), outcome)
            })
            .buffer_unordered(SYNC_CONCURRENCY)
            .collect()
            .await
    }

    /// Store one HTTP source's list: it replaces the source's poll rows.
    /// Invalid ids are dropped before anything is replaced: a list with no
    /// usable id (empty, or all garbage) keeps every row. A subscription
    /// account's stored list (Codex, Claude Code) lifts its learned
    /// exclusions of the models it lists, installed at or before `asked_at`
    /// ([`ModelPoolRouter::lift_listed_exclusions`]). Nothing is stored for an
    /// account removed while it was asked.
    fn store_http(
        &self,
        src: &Source,
        models: Vec<DiscoveredEntry>,
        asked_at: DateTime<Utc>,
    ) -> Stored {
        match src {
            Source::Account(a) => self.unless_removed(a, || self.store_list(src, models, asked_at)),
            Source::Api(_) => self.store_list(src, models, asked_at),
        }
    }

    /// `store`, unless `a` has left the config.
    fn unless_removed(&self, a: &AccountConfig, store: impl FnOnce() -> Stored) -> Stored {
        unless_removed(&self.config, &a.id, |_| store())
            .unwrap_or_else(|| Err("the account was removed".to_string()))
    }

    /// [`Self::store_http`], whoever the list is for.
    fn store_list(
        &self,
        src: &Source,
        models: Vec<DiscoveredEntry>,
        asked_at: DateTime<Utc>,
    ) -> Stored {
        let now = self.pool.now();
        let listed: Vec<String> = match src {
            Source::Account(_) => models
                .iter()
                .map(|e| e.model_id.clone())
                .filter(|id| pill_router_core::catalog::discovered_model_id_ok(id))
                .collect(),
            Source::Api(_) => Vec::new(),
        };
        match self
            .pool
            .catalog()
            .replace_discovery(&self.db, src.kind(), src.id(), models, now)
        {
            Ok(0) => Err("listed no usable models".to_string()),
            Ok(n) => {
                if let Source::Account(a) = src {
                    let cfg = self.config.current();
                    self.pool.lift_listed_exclusions(
                        &cfg,
                        &a.id,
                        listed.iter().map(String::as_str),
                        asked_at,
                    );
                }
                Ok(n)
            }
            Err(e) => {
                tracing::warn!(source = %src.id(), error = %e, "could not store discovered models");
                Err("could not store the model list".to_string())
            }
        }
    }

    /// Probe every ACP-only account, as many at a time as the poller has
    /// probe slots, each within [`ACP_SOURCE_TIMEOUT`] (its wait for a slot
    /// included), under the ACP lock (not taken when there is nothing to
    /// probe), storing each account's lists as its probe ends. A
    /// `background` pass skips accounts a probe listed within
    /// [`acp_probe_every`]; an account is only stamped once its probe
    /// listed something, so a failed or timed-out probe is retried on the
    /// next pass. Failures in a row back off ([`acp_retry_after`], counted
    /// from the start of the failing pass); manual refreshes probe anyway
    /// and count too. `None`: the account stays passive.
    async fn list_acp_accounts(
        &self,
        cfg: &RouterConfig,
        accounts: Vec<AccountConfig>,
        background: bool,
    ) -> Vec<(AccountConfig, Option<Stored>)> {
        if accounts.is_empty() {
            return Vec::new();
        }
        let _pass = self.acp_pass.lock().await;
        let started = Instant::now();
        let accounts: Vec<AccountConfig> = if background {
            let every = acp_probe_every(cfg);
            let probed = self.acp_probed.lock();
            let failed = self.acp_failed.lock();
            accounts
                .into_iter()
                .filter(|a| {
                    probed
                        .get(&a.id)
                        .is_none_or(|at| started.duration_since(*at) >= every)
                        && failed.get(&a.id).is_none_or(|(at, n)| {
                            started.duration_since(*at) >= acp_retry_after(cfg, *n)
                        })
                })
                .collect()
        } else {
            accounts
        };
        let timeout = *self.acp_source_timeout.lock();
        futures::stream::iter(accounts)
            .map(|a| async move {
                // A model exclusion this listing lifts must be older than it.
                let asked_at = self.pool.now();
                let outcome = guarded(async {
                    let listed: AcpListed =
                        match tokio::time::timeout(timeout, self.list_acp_account(&a)).await {
                            Ok(r) => r,
                            Err(_) => Err(ACP_TIMED_OUT.to_string()),
                        };
                    let Some(listed) = listed? else {
                        return Ok(None);
                    };
                    let now = self.pool.now();
                    self.unless_removed(&a, || self.store_listed(&a, listed, now, asked_at))
                        .map(Some)
                })
                .await
                .transpose();
                match &outcome {
                    Some(Ok(_)) => {
                        self.acp_probed.lock().insert(a.id.clone(), Instant::now());
                        self.acp_failed.lock().remove(&a.id);
                    }
                    Some(Err(_)) => {
                        let mut failed = self.acp_failed.lock();
                        let n = failed.get(&a.id).map_or(0, |(_, n)| *n);
                        failed.insert(a.id.clone(), (started, n.saturating_add(1)));
                    }
                    None => {}
                }
                (a, outcome)
            })
            .buffer_unordered(ANTIGRAVITY_PROBE_CONCURRENCY)
            .collect()
            .await
    }

    /// Store what a probe listed for `a`: the server's own list replaces the
    /// account's poll rows (only when it gave one); the offered models the
    /// provider's passive filter keeps
    /// ([`pill_router_core::catalog::passive_model_id_ok`]) are added or
    /// refreshed as passive rows, never removing anything. The
    /// number of distinct usable ids it listed. Once stored, the account's
    /// learned exclusions of listed models that predate `asked_at` (when
    /// the probe started) are lifted.
    fn store_listed(
        &self,
        a: &AccountConfig,
        listed: ListedModels,
        now: DateTime<Utc>,
        asked_at: DateTime<Utc>,
    ) -> Stored {
        let catalog = self.pool.catalog();
        let kind = DiscoveredSourceKind::Subscription;
        let ids: std::collections::BTreeSet<String> = listed
            .fetched
            .iter()
            .flatten()
            .chain(listed.offered.iter())
            .map(|e| e.model_id.clone())
            .filter(|id| pill_router_core::catalog::discovered_model_id_ok(id))
            .collect();
        let stored = |r: pill_router_core::CoreResult<usize>| {
            r.map_err(|e| {
                tracing::warn!(source = %a.id, error = %e, "could not store discovered models");
                "could not store the model list".to_string()
            })
        };
        if let Some(fetched) = listed.fetched.filter(|f| !f.is_empty()) {
            stored(catalog.replace_discovery(&self.db, kind, &a.id, fetched, now))?;
        }
        let offered: Vec<DiscoveredEntry> = listed
            .offered
            .into_iter()
            .filter(|e| pill_router_core::catalog::passive_model_id_ok(a.provider, &e.model_id))
            .collect();
        if !offered.is_empty() {
            stored(catalog.upsert_discovery(&self.db, kind, &a.id, offered, now))?;
        }
        if ids.is_empty() {
            return Err("listed no usable models".to_string());
        }
        let cfg = self.config.current();
        self.pool
            .lift_listed_exclusions(&cfg, &a.id, ids.iter().map(String::as_str), asked_at);
        Ok(ids.len())
    }

    /// One HTTP source's model list.
    async fn list(&self, cfg: &RouterConfig, src: &Source) -> Result<Vec<DiscoveredEntry>, String> {
        match src {
            Source::Account(a) => self.list_account(cfg, a).await,
            Source::Api(p) => self.list_api(p).await.map_err(FetchError::into_message),
        }
    }

    /// One ACP-only account's lists, through its poller's ACP probe
    /// ([`PollerLoop::list_account_models`]), in plain words on failure
    /// (the details are logged). `Ok(None)`: nothing can probe it here, so
    /// its models stay passive.
    async fn list_acp_account(&self, a: &AccountConfig) -> AcpListed {
        use crate::pollers::{MODELS_NEED_SIGNIN, MODELS_NONE_LISTED, MODELS_SESSION_REFUSED};
        self.poller.list_account_models(a).await.map_err(|e| {
            tracing::info!(account = %a.id, provider = %a.provider, error = %e, "model probe failed");
            match e {
                PollError::Other(m)
                    if [
                        MODELS_NEED_SIGNIN,
                        MODELS_NONE_LISTED,
                        MODELS_SESSION_REFUSED,
                    ]
                    .contains(&m.as_str()) =>
                {
                    m
                }
                PollError::Transport(_) => ACP_TIMED_OUT.to_string(),
                _ => ACP_FAILED.to_string(),
            }
        })
    }

    /// One account's model list. A 401/403 is a plain error: refreshing
    /// (rotating) the OAuth token here could race a live harness and sign
    /// the account out, so token refresh stays with the quota poller's
    /// rules (`account_credential` refreshes only a token near expiry).
    async fn list_account(
        &self,
        cfg: &RouterConfig,
        a: &AccountConfig,
    ) -> Result<Vec<DiscoveredEntry>, String> {
        // ACP-only providers never get an HTTP model list (checked before
        // any credential is read).
        let parse: fn(&Value) -> Vec<DiscoveredEntry> = match a.provider {
            SubscriptionProvider::Codex => parse_codex_models,
            SubscriptionProvider::ClaudeCode => parse_anthropic_models,
            SubscriptionProvider::Antigravity
            | SubscriptionProvider::Muse
            | SubscriptionProvider::Grok => {
                return Err("models arrive passively for this provider".to_string());
            }
        };
        let cred = self
            .poller
            .account_credential(a)
            .await
            .map_err(|_| "could not read the account credential".to_string())?
            .ok_or_else(|| "account needs to sign in".to_string())?;
        let v = self
            .fetch_account(cfg, a, &cred)
            .await
            .map_err(FetchError::into_message)?;
        Ok(parse(&v))
    }

    async fn fetch_account(
        &self,
        cfg: &RouterConfig,
        a: &AccountConfig,
        cred: &OAuthCredential,
    ) -> Result<Value, FetchError> {
        let rb = match a.provider {
            SubscriptionProvider::Codex => {
                let base = cfg.pollers.openai_base().map_err(FetchError::other)?;
                let version = codex_client_version(&cfg.pollers);
                let mut rb = self
                    .http
                    .get(
                        Destination::Account,
                        format!("{base}/backend-api/codex/models"),
                    )
                    .map_err(FetchError::other)?
                    .query(&[("client_version", version.as_str())])
                    .bearer_auth(cred.access_token.expose())
                    .header("user-agent", format!("codex_cli_rs/{version}"))
                    .header("openai-beta", "codex-1")
                    .header("originator", "codex_cli_rs")
                    .header("accept", "application/json");
                if let Some(acct) = &cred.account_ref {
                    rb = rb.header("chatgpt-account-id", acct);
                }
                rb
            }
            SubscriptionProvider::ClaudeCode => {
                let base = cfg.pollers.anthropic_base().map_err(FetchError::other)?;
                self.http
                    .get(Destination::Account, format!("{base}/v1/models"))
                    .map_err(FetchError::other)?
                    .query(&[("limit", "1000")])
                    .bearer_auth(cred.access_token.expose())
                    .header("anthropic-version", ANTHROPIC_API_VERSION)
                    .header("anthropic-beta", ANTHROPIC_OAUTH_BETA)
                    .header("user-agent", anthropic_user_agent(&cfg.pollers))
                    .header("accept", "application/json")
            }
            // ACP-only: never sent anywhere over HTTP.
            SubscriptionProvider::Antigravity
            | SubscriptionProvider::Muse
            | SubscriptionProvider::Grok => {
                return Err(FetchError::Other(
                    "models arrive passively for this provider".to_string(),
                ));
            }
        };
        send_json(rb).await
    }

    /// One API provider's model list, sent with exactly the headers its
    /// completions use ([`api_auth_headers`]): dialect auth from the first
    /// stored key when there is one (a provider may authenticate with a
    /// custom header instead), custom headers replacing same-named ones.
    async fn list_api(&self, p: &ApiProviderConfig) -> Result<Vec<DiscoveredEntry>, FetchError> {
        let target = discovery_url(p).map_err(FetchError::Other)?;
        // Refused here, before the key is read, when it can be.
        let mut rb = self
            .http
            .get(p.destination(), target)
            .map_err(FetchError::other)?;
        // `target` passed the host lock in `discovery_url`; only now is a
        // key read.
        let keys = self
            .db
            .api_provider_key_secrets(&self.vault, &p.id)
            .map_err(|_| FetchError::Other("could not read the provider key".to_string()))?;
        let key = keys.first().map(|(_, k)| k.expose());
        for (k, v) in api_auth_headers(p, key, None) {
            rb = rb.header(k, v);
        }
        if p.dialect == ApiDialect::GeminiNative {
            rb = rb.query(&[("pageSize", "1000")]);
        }
        let v = send_json(rb).await?;
        Ok(match p.dialect {
            ApiDialect::OpenaiChat | ApiDialect::OpenaiResponses => parse_openai_models(&v),
            ApiDialect::AnthropicMessages => parse_anthropic_models(&v),
            ApiDialect::GeminiNative => parse_gemini_models(&v),
        })
    }

    /// One API provider's model list, asked now (or reused from the last
    /// [`PREVIEW_TTL`] unless `refresh`), for picking a model by hand. See
    /// the module docs: same request as discovery, whether or not discovery
    /// or the catalog is on; nothing is recorded and no pass is waited for.
    pub async fn preview_api_models(
        &self,
        provider_id: &str,
        refresh: bool,
    ) -> Result<ProviderModelsPreview, PreviewError> {
        let cfg = self.config.current();
        let p = cfg
            .api_provider(provider_id)
            .ok_or_else(|| PreviewError::UnknownProvider(provider_id.to_string()))?;
        let fingerprint = preview_fingerprint(p);
        let now = self.pool.now();
        let ttl = chrono::Duration::from_std(PREVIEW_TTL).unwrap_or(chrono::Duration::zero());
        let generation = {
            let mut cache = self.preview_cache.lock();
            if !refresh && let Some(e) = cache.entries.get(&p.id) {
                let age = now - e.preview.fetched_at;
                if e.fingerprint == fingerprint && age >= chrono::Duration::zero() && age < ttl {
                    let mut hit = e.preview.clone();
                    hit.cached = true;
                    return Ok(hit);
                }
            }
            cache.entries.remove(&p.id);
            cache.generation
        };
        let timeout = *self.source_timeout.lock();
        let listed = match tokio::time::timeout(timeout, self.list_api(p)).await {
            Ok(r) => r,
            Err(_) => Err(FetchError::Other(format!(
                "timed out after {}s",
                timeout.as_secs()
            ))),
        }
        .map_err(|e| {
            let no_list = matches!(e, FetchError::NoList(_));
            let message = e.into_message();
            tracing::info!(provider = %p.id, error = %message, "model list preview failed");
            let mut cache = self.preview_cache.lock();
            if cache.generation == generation {
                cache.failed.insert(p.id.clone(), fingerprint.clone());
            }
            if no_list {
                PreviewError::NoList(message)
            } else {
                PreviewError::Upstream(message)
            }
        })?;
        let (models, total) = preview_models(listed);
        let preview = ProviderModelsPreview {
            provider_id: p.id.clone(),
            cached: false,
            fetched_at: now,
            truncated: total > models.len(),
            models,
            total,
        };
        let mut cache = self.preview_cache.lock();
        if cache.generation == generation {
            if cache.entries.len() >= PREVIEW_CACHE_MAX && !cache.entries.contains_key(&p.id) {
                let oldest = cache
                    .entries
                    .iter()
                    .min_by_key(|(_, e)| e.preview.fetched_at)
                    .map(|(k, _)| k.clone());
                if let Some(k) = oldest {
                    cache.entries.remove(&k);
                }
            }
            cache.failed.remove(&p.id);
            cache.entries.insert(
                p.id.clone(),
                PreviewEntry {
                    fingerprint,
                    preview: preview.clone(),
                },
            );
        }
        Ok(preview)
    }

    /// `model` as `provider_id`'s last list preview had it, however old,
    /// without asking the provider: `Some(None)` when that list lacked it or
    /// could not be read, `None` when none was asked for.
    pub fn held_api_model(&self, provider_id: &str, model: &str) -> Option<Option<PreviewModel>> {
        let cfg = self.config.current();
        let p = cfg.api_provider(provider_id)?;
        let fingerprint = preview_fingerprint(p);
        let cache = self.preview_cache.lock();
        let Some(e) = cache.entries.get(&p.id) else {
            return (cache.failed.get(&p.id) == Some(&fingerprint)).then_some(None);
        };
        (e.fingerprint == fingerprint).then(|| {
            let models = &e.preview.models;
            let at = models.binary_search_by(|m| m.id.as_str().cmp(model)).ok();
            at.map(|i| models[i].clone())
        })
    }

    /// Forget the model list preview of `provider_id` (after it was edited
    /// or deleted). A preview being asked right now is not stored either.
    pub fn invalidate_api_preview(&self, provider_id: &str) {
        let mut cache = self.preview_cache.lock();
        cache.entries.remove(provider_id);
        cache.failed.remove(provider_id);
        cache.generation = cache.generation.wrapping_add(1);
    }

    /// Sync at startup (without blocking it) and then every
    /// `catalog.poll_interval_secs`, until `shutdown` flips to `true`.
    /// A pass runs only while `catalog.enabled`. One that panics is over, and
    /// the next one comes at its usual time.
    pub fn spawn(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let cfg = self.config.current();
                if cfg.catalog.enabled {
                    contain("a model discovery pass", self.refresh_background()).await;
                }
                let wait =
                    Duration::from_secs(cfg.catalog.poll_interval_secs).max(MIN_POLL_INTERVAL);
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        })
    }
}

/// How long a background pass leaves an ACP-only account a probe listed:
/// [`ACP_BACKGROUND_PROBE_EVERY`], or half of `catalog.stale_ttl_secs` when
/// that is shorter (its rows must never go stale between probes), and never
/// under [`MIN_POLL_INTERVAL`].
fn acp_probe_every(cfg: &RouterConfig) -> Duration {
    ACP_BACKGROUND_PROBE_EVERY
        .min(Duration::from_secs(cfg.catalog.stale_ttl_secs / 2))
        .max(MIN_POLL_INTERVAL)
}

/// How long a background pass leaves an ACP-only account after `failures`
/// probes of it failed in a row, counted from the start of the pass that
/// failed last: nothing after the first (the next pass retries it), then
/// the pass interval doubled per further failure (two intervals, four,
/// ...), never past [`acp_probe_every`].
fn acp_retry_after(cfg: &RouterConfig, failures: u32) -> Duration {
    if failures <= 1 {
        return Duration::ZERO;
    }
    let interval = Duration::from_secs(cfg.catalog.poll_interval_secs).max(MIN_POLL_INTERVAL);
    let doublings = failures.saturating_sub(1).min(16);
    interval
        .saturating_mul(1u32 << doublings)
        .min(acp_probe_every(cfg))
}

/// Add one source's outcome to `summary` (logging a failure).
fn record_outcome(
    summary: &mut RefreshSummary,
    kind: DiscoveredSourceKind,
    id: &str,
    outcome: Result<usize, String>,
) {
    match outcome {
        Ok(n) => {
            summary.discovered_models += n;
            summary.refreshed_sources.push(RefreshedSource {
                source_kind: kind,
                source_id: id.to_string(),
                models: n,
            });
        }
        Err(message) => {
            tracing::info!(
                source_kind = kind.as_str(),
                source = %id,
                error = %message,
                "model list refresh failed; keeping earlier rows"
            );
            summary.errors.push(RefreshError {
                source_kind: kind,
                source_id: id.to_string(),
                message,
            });
        }
    }
}

enum FetchError {
    Unauthorized,
    /// The status of an endpoint that is not there (404 or 405).
    NoList(u16),
    Other(String),
}

impl FetchError {
    fn other(e: impl std::fmt::Display) -> Self {
        FetchError::Other(e.to_string())
    }

    fn into_message(self) -> String {
        match self {
            FetchError::Unauthorized => "credential was rejected".to_string(),
            FetchError::NoList(status) => format!("upstream returned HTTP {status}"),
            FetchError::Other(m) => m,
        }
    }
}

/// Send `rb` and read a JSON body of at most [`MAX_LIST_BODY_BYTES`].
/// Errors carry the status only, never the body (which may echo a key).
async fn send_json(rb: reqwest::RequestBuilder) -> Result<Value, FetchError> {
    let mut resp = rb
        .send()
        .await
        .map_err(|e| FetchError::Other(transport_message(&e)))?;
    let status = resp.status();
    if matches!(status.as_u16(), 401 | 403) {
        return Err(FetchError::Unauthorized);
    }
    if matches!(status.as_u16(), 404 | 405) {
        return Err(FetchError::NoList(status.as_u16()));
    }
    if !status.is_success() {
        return Err(FetchError::Other(format!(
            "upstream returned HTTP {}",
            status.as_u16()
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| FetchError::Other(transport_message(&e)))?
    {
        if body.len() + chunk.len() > MAX_LIST_BODY_BYTES {
            return Err(FetchError::Other("model list is too large".to_string()));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body)
        .map_err(|_| FetchError::Other("model list is not valid JSON".into()))
}

/// The Codex CLI version reported to the Codex model list:
/// `pollers.codex_client_version` (trimmed) when set and not blank, else
/// [`CODEX_CLIENT_VERSION`]. The config validates it as query- and
/// header-safe.
pub fn codex_client_version(cfg: &PollerConfig) -> String {
    cfg.codex_client_version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(CODEX_CLIENT_VERSION)
        .to_string()
}

/// A transport failure in words, without the URL (which is configured and
/// may be private) or anything else from the request.
fn transport_message(e: &reqwest::Error) -> String {
    if let Some(why) = Refusal::find(e) {
        why.to_string()
    } else if e.is_timeout() {
        "request timed out".into()
    } else if e.is_connect() {
        "could not connect".into()
    } else if e.is_body() || e.is_decode() {
        "could not read the response".into()
    } else {
        "request failed".into()
    }
}

/// Whether the last path segment of `path` is an API version (`v1`,
/// `v1beta`, `v2alpha1`).
fn ends_with_version(path: &str) -> bool {
    let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let Some(rest) = last.strip_prefix('v') else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && rest[digits..].bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The default model-list path of a dialect, relative to `base_url`'s path.
pub fn default_models_path(dialect: ApiDialect, base_path: &str) -> &'static str {
    let versioned = ends_with_version(base_path);
    match (dialect, versioned) {
        (_, true) => "/models",
        (ApiDialect::GeminiNative, false) => "/v1beta/models",
        (_, false) => "/v1/models",
    }
}

/// The URL of `p`'s model list: `base_url` with `discovery.models_path` (or
/// the dialect default) appended to its path, no query or fragment.
///
/// **Host lock:** the result must keep `base_url`'s scheme, host and port,
/// because the provider's key goes with the request. Anything else is
/// refused before a key is read.
pub fn discovery_url(p: &ApiProviderConfig) -> Result<Url, String> {
    let base =
        Url::parse(p.base_url.trim()).map_err(|_| "base_url is not a valid URL".to_string())?;
    if !matches!(base.scheme(), "http" | "https") || base.host_str().is_none() {
        return Err("base_url must be an http(s) URL with a host".to_string());
    }
    let rel = match p.discovery.models_path.as_deref().map(str::trim) {
        Some(path) if !path.is_empty() => path.to_string(),
        _ => default_models_path(p.dialect, base.path()).to_string(),
    };
    if rel.contains("://")
        || rel.starts_with("//")
        || rel.contains(['\\', '?', '#', '@', '%'])
        || rel.split('/').any(|seg| seg == ".." || seg == ".")
        || rel.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("discovery.models_path must be a plain path on the provider's host".into());
    }
    let mut target = base.clone();
    target.set_query(None);
    target.set_fragment(None);
    let joined = format!(
        "{}/{}",
        base.path().trim_end_matches('/'),
        rel.trim_start_matches('/')
    );
    target.set_path(&joined);
    if target.scheme() != base.scheme()
        || target.host_str() != base.host_str()
        || target.port_or_known_default() != base.port_or_known_default()
        || !target.username().is_empty()
        || target.password().is_some()
    {
        return Err("model list URL must stay on the provider's host".to_string());
    }
    Ok(target)
}

/// Items of a model list: `key[]` (each of `keys` tried in order), else a
/// top-level array.
fn items<'a>(v: &'a Value, keys: &[&str]) -> Vec<&'a Value> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_array))
        .or_else(|| v.as_array())
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

fn str_of(v: &Value, keys: &[&str]) -> Option<String> {
    first(v, keys)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Effort names from a list of strings or `{effort | level | value | id}`
/// objects.
fn efforts_of(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| match e {
            Value::String(s) => Some(s.clone()),
            Value::Object(_) => str_of(e, &["effort", "level", "value", "id", "name"]),
            _ => None,
        })
        .collect()
}

/// Whether a model id names an image model (`imagen`, `banana`, `-image`).
pub fn looks_like_image_model(id: &str) -> bool {
    let l = id.to_ascii_lowercase();
    ["imagen", "banana", "-image"].iter().any(|x| l.contains(x))
}

fn entry(
    id: String,
    display_name: Option<String>,
    image_generation: bool,
    efforts: Vec<String>,
    default_effort: Option<String>,
) -> DiscoveredEntry {
    let (efforts, default_effort) = normalize_effort_pair(efforts, default_effort.as_deref());
    DiscoveredEntry {
        model_id: id,
        display_name,
        image_generation,
        efforts,
        default_effort,
        speeds: Vec::new(),
        default_speed: None,
        context_window: None,
    }
}

/// The canonical speed a Codex service tier id means, as the Codex CLI
/// maps them (`ServiceTier::from_request_value`): `priority` (or `fast`)
/// is fast and `flex` is flex; a listed `default` means standard. A
/// canonical speed name stands for itself.
fn codex_speed_of(id: &str) -> Option<&'static str> {
    match id {
        "priority" | "fast" => Some("fast"),
        "flex" => Some("flex"),
        "default" | "standard" => Some("standard"),
        "ultrafast" => Some("ultrafast"),
        _ => None,
    }
}

/// Most distinct unknown speed tokens logged (past it, none are).
const MAX_LOGGED_UNKNOWN_SPEEDS: usize = 64;

/// Unknown speed tokens already logged, so each is logged once.
static LOGGED_UNKNOWN_SPEEDS: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Log an unknown speed token the first time it is seen (a token that is
/// not a short `[a-z0-9_-]` name is logged as `<unreadable>`, never
/// verbatim). Returns whether this call logged it.
fn note_unknown_speed(token: &str) -> bool {
    let shown = if pill_router_core::catalog::effort_token_ok(token) {
        token
    } else {
        "<unreadable>"
    };
    let mut seen = LOGGED_UNKNOWN_SPEEDS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if seen.contains(shown) || seen.len() >= MAX_LOGGED_UNKNOWN_SPEEDS {
        return false;
    }
    seen.insert(shown.to_string());
    tracing::warn!(
        token = shown,
        "codex model list names an unknown speed tier; ignored"
    );
    true
}

/// A Codex model's speed tiers and default speed, from `service_tiers[]`
/// (`{id}`: the id is the wire value), the deprecated
/// `additional_speed_tiers[]` (names: `fast` is sent as `priority`;
/// `ultrafast` only counts from `service_tiers`) and
/// `default_service_tier`. Any listed tier also means `standard` is offered
/// (stored with the [`SPEED_WIRE_DEFAULT`] sentinel, never sent: a standard
/// request omits `service_tier`), and with no catalog default the model
/// runs at `standard`. Nothing listed: no speeds and no default (unknown). Unknown
/// tokens are dropped and logged once.
fn codex_speeds(m: &Value) -> (Vec<SpeedTier>, Option<String>) {
    let mut tiers: Vec<SpeedTier> = Vec::new();
    for t in m
        .get("service_tiers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(id) = (match t {
            Value::String(s) => Some(s.trim().to_ascii_lowercase()),
            Value::Object(_) => str_of(t, &["id"]).map(|s| s.to_ascii_lowercase()),
            _ => None,
        }) else {
            continue;
        };
        match codex_speed_of(&id) {
            Some(speed) => tiers.push(SpeedTier::new(speed, id)),
            None => {
                note_unknown_speed(&id);
            }
        }
    }
    for name in m
        .get("additional_speed_tiers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let name = name.trim().to_ascii_lowercase();
        match name.as_str() {
            "fast" => tiers.push(SpeedTier::new("fast", "priority")),
            "flex" => tiers.push(SpeedTier::new("flex", "flex")),
            // Codex lists `ultrafast` in both fields, and only sends a tier
            // `service_tiers` lists (`ModelInfo::supports_service_tier`):
            // that entry decides, so the deprecated name adds nothing.
            "ultrafast" => {}
            _ => {
                note_unknown_speed(&name);
            }
        }
    }
    if tiers.is_empty() {
        return (Vec::new(), None);
    }
    tiers.push(SpeedTier::new("standard", SPEED_WIRE_DEFAULT));
    let default_speed = match str_of(m, &["default_service_tier"]) {
        Some(d) => {
            let d = d.to_ascii_lowercase();
            match codex_speed_of(&d) {
                Some(speed) => Some(speed.to_string()),
                None => {
                    note_unknown_speed(&d);
                    None
                }
            }
        }
        None => Some("standard".to_string()),
    };
    normalize_speed_pair(tiers, default_speed.as_deref())
}

/// Parse the Codex model list (`models[]` or `data[]`): `slug` / `id`,
/// `display_name`, `supported_reasoning_levels` -> efforts,
/// `default_reasoning_level` -> default effort, and speed tiers (see
/// [`codex_speeds`]). Entries marked `visibility: "hide"` are not
/// selectable and are skipped.
pub fn parse_codex_models(v: &Value) -> Vec<DiscoveredEntry> {
    items(v, &["models", "data"])
        .into_iter()
        .filter(|m| {
            first(m, &["visibility"])
                .and_then(Value::as_str)
                .is_none_or(|vis| !vis.eq_ignore_ascii_case("hide"))
        })
        .filter_map(|m| {
            let id = str_of(m, &["slug", "id", "model"])?;
            let (speeds, default_speed) = codex_speeds(m);
            Some(DiscoveredEntry {
                speeds,
                default_speed,
                ..entry(
                    id,
                    str_of(m, &["display_name", "displayName", "name"]),
                    false,
                    efforts_of(first(
                        m,
                        &[
                            "supported_reasoning_levels",
                            "supported_reasoning_efforts",
                            "reasoning_efforts",
                        ],
                    )),
                    str_of(m, &["default_reasoning_level", "default_reasoning_effort"]),
                )
            })
        })
        .collect()
}

/// Parse an Anthropic model list (`data[]`: `id`, `display_name`).
pub fn parse_anthropic_models(v: &Value) -> Vec<DiscoveredEntry> {
    items(v, &["data", "models"])
        .into_iter()
        .filter_map(|m| {
            let id = str_of(m, &["id"])?;
            Some(entry(
                id,
                str_of(m, &["display_name", "displayName", "name"]),
                false,
                Vec::new(),
                None,
            ))
        })
        .collect()
}

/// Parse an OpenAI-style model list (`data[]` or a top-level array): `id`,
/// `name` / `display_name`, optional efforts (`supported_reasoning_levels`,
/// `reasoning_efforts`, `supported_reasoning_efforts`, then the flat
/// `supported_efforts` / `efforts`) and default (`default_reasoning_level`,
/// `default_reasoning_effort`, then `default_effort`).
pub fn parse_openai_models(v: &Value) -> Vec<DiscoveredEntry> {
    items(v, &["data", "models"])
        .into_iter()
        .filter_map(|m| {
            let id = match m {
                Value::String(s) => s.trim().to_string(),
                _ => str_of(m, &["id"])?,
            };
            if id.is_empty() {
                return None;
            }
            let image = looks_like_image_model(&id);
            Some(entry(
                id,
                str_of(m, &["name", "display_name", "displayName"]),
                image,
                efforts_of(first(
                    m,
                    &[
                        "supported_reasoning_levels",
                        "reasoning_efforts",
                        "supported_reasoning_efforts",
                        "supported_efforts",
                        "efforts",
                    ],
                )),
                str_of(
                    m,
                    &[
                        "default_reasoning_level",
                        "default_reasoning_effort",
                        "default_effort",
                    ],
                ),
            ))
        })
        .collect()
}

/// Parse a Gemini model list (`models[]`): `name` without its `models/`
/// prefix, `displayName`. Models that neither generate content nor images
/// (embeddings, for one) are skipped; image models are marked from
/// `supportedGenerationMethods` or the name.
pub fn parse_gemini_models(v: &Value) -> Vec<DiscoveredEntry> {
    items(v, &["models"])
        .into_iter()
        .filter_map(|m| {
            let name = str_of(m, &["name", "id"])?;
            let id = name.strip_prefix("models/").unwrap_or(&name).to_string();
            let methods: Vec<&str> = m
                .get("supportedGenerationMethods")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let image_method = methods
                .iter()
                .any(|x| matches!(*x, "predict" | "generateImages"));
            let generates = methods.is_empty()
                || image_method
                || methods
                    .iter()
                    .any(|x| matches!(*x, "generateContent" | "streamGenerateContent"));
            if !generates {
                return None;
            }
            let image = image_method || looks_like_image_model(&id);
            Some(entry(
                id,
                str_of(m, &["displayName", "display_name"]),
                image,
                Vec::new(),
                None,
            ))
        })
        .collect()
}

/// Models a harness offered in an ACP `session/new` result: the ids of
/// `models.availableModels[]` (`modelId`, `name`) and of the values of a
/// `configOptions` entry with `category == "model"` (or `id == "model"`).
/// An id of the form `<model>/<effort>` (one entry per effort) folds into
/// `<model>` with that effort. The placeholder id `default` is skipped.
pub fn parse_session_models(created: &Value) -> Vec<DiscoveredEntry> {
    let mut raw: Vec<(String, Option<String>)> = Vec::new();
    for m in created
        .pointer("/models/availableModels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(id) = str_of(m, &["modelId", "id"]) {
            raw.push((id, str_of(m, &["name", "displayName"])));
        }
    }
    let opts = created
        .get("configOptions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for o in opts.filter(|o| {
        o.get("category").and_then(Value::as_str) == Some("model")
            || (o.get("category").is_none() && o.get("id").and_then(Value::as_str) == Some("model"))
    }) {
        for opt in o
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let nested = opt.get("options").and_then(Value::as_array);
            for v in nested.into_iter().flatten().chain(std::iter::once(opt)) {
                if let Some(id) = str_of(v, &["value"]) {
                    raw.push((id, str_of(v, &["name"])));
                }
            }
        }
    }
    let mut out: Vec<DiscoveredEntry> = Vec::new();
    for (id, name) in raw {
        let (model, effort) = match id.rsplit_once('/') {
            Some((m, e))
                if !m.is_empty()
                    && pill_router_core::catalog::CANONICAL_EFFORTS
                        .contains(&e.to_ascii_lowercase().as_str()) =>
            {
                (m.to_string(), Some(e.to_ascii_lowercase()))
            }
            _ => (id, None),
        };
        if model.eq_ignore_ascii_case("default") {
            continue;
        }
        match out.iter_mut().find(|e| e.model_id == model) {
            Some(e) => {
                if let Some(eff) = effort
                    && !e.efforts.contains(&eff)
                {
                    e.efforts.push(eff);
                }
            }
            None => out.push(DiscoveredEntry {
                display_name: if effort.is_none() { name } else { None },
                image_generation: looks_like_image_model(&model),
                efforts: effort.into_iter().collect(),
                model_id: model,
                default_effort: None,
                speeds: Vec::new(),
                default_speed: None,
                context_window: None,
            }),
        }
    }
    for e in &mut out {
        let (efforts, default_effort) = normalize_effort_pair(std::mem::take(&mut e.efforts), None);
        e.efforts = efforts;
        e.default_effort = default_effort;
    }
    // A separate effort option (Antigravity's `thinking_level`) describes
    // the session's current model only: never any other offered model.
    if let (Some(current), Some((efforts, default_effort))) = (
        crate::probe::current_model(created),
        thought_level_efforts(created),
    ) && let Some(e) = out
        .iter_mut()
        .find(|e| e.model_id == current && e.efforts.is_empty())
    {
        e.efforts = efforts;
        e.default_effort = default_effort;
    }
    out
}

/// The efforts a `session/new` or `session/set_config_option` answer
/// advertises in a separate `thought_level` option (agy's
/// `thinking_level`) for the session's current model: its values,
/// normalized, and its current value as the default. `None` without one.
pub fn thought_level_efforts(v: &Value) -> Option<(Vec<String>, Option<String>)> {
    let opt = crate::router::config_option(v, "thought_level")?;
    let values = crate::router::config_option_values(opt)
        .into_iter()
        .map(str::to_string);
    let current = opt.get("currentValue").and_then(Value::as_str);
    Some(normalize_effort_pair(values, current))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn provider(dialect: &str, base: &str, path: Option<&str>) -> ApiProviderConfig {
        let text = format!(
            "id = \"p\"\ndialect = \"{dialect}\"\nbase_url = \"{base}\"\n[discovery]\nenabled = true\n{}",
            path.map(|p| format!("models_path = \"{p}\"\n"))
                .unwrap_or_default()
        );
        toml::from_str(&text).unwrap()
    }

    /// The background probe cadence: an hour by default, half of
    /// `catalog.stale_ttl_secs` when that is shorter, never under the
    /// 30 s floor.
    #[test]
    fn acp_probe_every_defaults_caps_and_floors() {
        let mut cfg = RouterConfig::default();
        assert_eq!(cfg.catalog.stale_ttl_secs, 86_400);
        assert_eq!(acp_probe_every(&cfg), Duration::from_secs(3600));
        cfg.catalog.stale_ttl_secs = 7200;
        assert_eq!(acp_probe_every(&cfg), Duration::from_secs(3600));
        cfg.catalog.stale_ttl_secs = 1800;
        assert_eq!(acp_probe_every(&cfg), Duration::from_secs(900));
        cfg.catalog.stale_ttl_secs = 61;
        assert_eq!(acp_probe_every(&cfg), Duration::from_secs(30));
        cfg.catalog.stale_ttl_secs = 1;
        assert_eq!(acp_probe_every(&cfg), MIN_POLL_INTERVAL);
    }

    /// Failed probes back off: the first failure is retried on the next
    /// pass, then the pass interval doubles per failure in a row, capped at
    /// the background probe cadence.
    #[test]
    fn acp_retry_after_doubles_from_the_pass_interval_up_to_the_cadence() {
        let mut cfg = RouterConfig::default();
        assert_eq!(cfg.catalog.poll_interval_secs, 900);
        let secs = |cfg: &RouterConfig, n| acp_retry_after(cfg, n).as_secs();
        assert_eq!(secs(&cfg, 0), 0);
        assert_eq!(secs(&cfg, 1), 0);
        assert_eq!(secs(&cfg, 2), 1800);
        assert_eq!(secs(&cfg, 3), 3600);
        assert_eq!(secs(&cfg, 4), 3600);
        assert_eq!(secs(&cfg, u32::MAX), 3600);
        // A short pass interval doubles from the 30 s floor.
        cfg.catalog.poll_interval_secs = 1;
        assert_eq!(secs(&cfg, 2), 60);
        assert_eq!(secs(&cfg, 3), 120);
        assert_eq!(secs(&cfg, 8), 3600);
        // A pass interval past the cadence: retried on the next pass, then
        // never left longer than the cadence.
        cfg.catalog.poll_interval_secs = 7200;
        assert_eq!(secs(&cfg, 1), 0);
        assert_eq!(secs(&cfg, 2), 3600);
    }

    #[test]
    fn codex_client_version_defaults_and_overrides() {
        let mut cfg = PollerConfig::default();
        assert_eq!(CODEX_CLIENT_VERSION, "0.179.0");
        assert_eq!(codex_client_version(&cfg), CODEX_CLIENT_VERSION);
        cfg.codex_client_version = Some("  ".into());
        assert_eq!(codex_client_version(&cfg), CODEX_CLIENT_VERSION);
        cfg.codex_client_version = Some(" 0.180.0 ".into());
        assert_eq!(codex_client_version(&cfg), "0.180.0");
    }

    #[test]
    fn discovery_urls_follow_the_dialect_defaults() {
        for (dialect, base, want) in [
            (
                "openai_chat",
                "https://api.example.invalid/v1",
                "https://api.example.invalid/v1/models",
            ),
            (
                "openai_chat",
                "https://api.example.invalid/v1/",
                "https://api.example.invalid/v1/models",
            ),
            (
                "openai_chat",
                "https://api.example.invalid",
                "https://api.example.invalid/v1/models",
            ),
            (
                "openai_responses",
                "https://x.example.invalid/api/v4",
                "https://x.example.invalid/api/v4/models",
            ),
            (
                "openai_chat",
                "https://x.example.invalid/openai",
                "https://x.example.invalid/openai/v1/models",
            ),
            (
                "anthropic_messages",
                "https://a.example.invalid",
                "https://a.example.invalid/v1/models",
            ),
            (
                "anthropic_messages",
                "https://a.example.invalid/v1",
                "https://a.example.invalid/v1/models",
            ),
            (
                "gemini_native",
                "https://g.example.invalid",
                "https://g.example.invalid/v1beta/models",
            ),
            (
                "gemini_native",
                "https://g.example.invalid/v1beta",
                "https://g.example.invalid/v1beta/models",
            ),
            (
                "openai_chat",
                "http://127.0.0.1:8080/v1?x=1",
                "http://127.0.0.1:8080/v1/models",
            ),
        ] {
            let u = discovery_url(&provider(dialect, base, None)).unwrap();
            assert_eq!(u.as_str(), want, "{dialect} {base}");
        }
        let u = discovery_url(&provider(
            "openai_chat",
            "https://h.example.invalid/v1",
            Some("/catalog/list"),
        ))
        .unwrap();
        assert_eq!(u.as_str(), "https://h.example.invalid/v1/catalog/list");
        let u = discovery_url(&provider(
            "openai_chat",
            "https://h.example.invalid/v1",
            Some("models"),
        ))
        .unwrap();
        assert_eq!(u.as_str(), "https://h.example.invalid/v1/models");
    }

    #[test]
    fn discovery_urls_never_leave_the_provider_host() {
        for bad in [
            "//evil.example.invalid/models",
            "https://evil.example.invalid/models",
            "/../../models",
            "/a/../../b",
            "/models?x=1",
            "/models#frag",
            "/@evil.example.invalid",
            "/%2e%2e/models",
            "/a\\b",
            "/a b",
        ] {
            let p = provider("openai_chat", "https://h.example.invalid/v1", Some(bad));
            assert!(discovery_url(&p).is_err(), "{bad:?} must be refused");
        }
        let creds = provider("openai_chat", "https://u:pw@h.example.invalid/v1", None);
        assert!(discovery_url(&creds).is_err(), "userinfo never rides along");
        let ftp = provider("openai_chat", "ftp://h.example.invalid/v1", None);
        assert!(discovery_url(&ftp).is_err());
    }

    #[test]
    fn codex_models_parse_efforts_and_skip_hidden_entries() {
        let v = json!({"models": [
            {"slug": "gpt-9-codex", "display_name": "GPT-9 Codex",
             "supported_reasoning_levels": [{"effort": "High"}, {"effort": "low"}, {"effort": "medium"}, {"effort": "xhigh"}],
             "default_reasoning_level": "Medium", "visibility": "list"},
            {"slug": "gpt-9-mini", "supported_reasoning_levels": ["minimal", "low", "low", "bad effort!"],
             "default_reasoning_level": "ultra"},
            {"slug": "internal-thing", "visibility": "hide"},
            {"display_name": "no id"}
        ]});
        let m = parse_codex_models(&v);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].model_id, "gpt-9-codex");
        assert_eq!(m[0].display_name.as_deref(), Some("GPT-9 Codex"));
        assert_eq!(m[0].efforts, vec!["low", "medium", "high", "xhigh"]);
        assert_eq!(m[0].default_effort.as_deref(), Some("medium"));
        assert_eq!(m[1].efforts, vec!["minimal", "low"]);
        assert_eq!(
            m[1].default_effort, None,
            "a default outside the efforts is dropped"
        );
        // `data[]` works too.
        let d = parse_codex_models(&json!({"data": [{"id": "o9"}]}));
        assert_eq!(d[0].model_id, "o9");
    }

    /// Four models from the catalog the Codex CLI 0.179.0 bundles
    /// (`codex-rs/models-manager/models.json` in openai/codex, Apache-2.0),
    /// the same `ModelInfo` shape `/backend-api/codex/models` returns, cut
    /// to the fields discovery reads. No account data.
    const CODEX_0_179_MODELS: &str = include_str!("../tests/fixtures/codex_models_0.179.0.json");

    #[test]
    fn codex_0_179_catalog_parses_speed_tiers_and_persistent() {
        let v: Value = serde_json::from_str(CODEX_0_179_MODELS).unwrap();
        let m = parse_codex_models(&v);
        let ids: Vec<&str> = m.iter().map(|e| e.model_id.as_str()).collect();
        assert_eq!(
            ids,
            ["gpt-6.3-astra", "gpt-6-sol", "gpt-5.5"],
            "hidden entries skipped"
        );
        let fast_tiers = vec![
            SpeedTier::new("standard", "default"),
            SpeedTier::new("fast", "priority"),
        ];
        // `persistent` comes through from `supported_reasoning_levels`.
        assert_eq!(
            m[0].efforts,
            [
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent"
            ]
        );
        assert_eq!(m[0].default_effort.as_deref(), Some("low"));
        assert_eq!(m[0].speeds, fast_tiers);
        assert_eq!(
            m[0].default_speed.as_deref(),
            Some("standard"),
            "no catalog default: the model runs at standard"
        );
        // `default_service_tier: "priority"`: the model runs fast unless
        // asked otherwise.
        assert_eq!(m[1].speeds, fast_tiers);
        assert_eq!(m[1].default_speed.as_deref(), Some("fast"));
        assert!(!m[1].efforts.contains(&"persistent".to_string()));
        assert_eq!(m[2].efforts, ["low", "medium", "high", "xhigh"]);
        assert_eq!(m[2].speeds, fast_tiers);
    }

    #[test]
    fn codex_models_listing_no_tiers_have_unknown_speeds() {
        let m = parse_codex_models(&json!({"models": [
            {"slug": "gpt-9-plain", "supported_reasoning_levels": [{"effort": "low"}]},
            {"slug": "gpt-9-empty", "service_tiers": [], "additional_speed_tiers": [],
             "default_service_tier": "priority"},
            {"slug": "gpt-9-null", "service_tiers": null, "additional_speed_tiers": null}
        ]}));
        assert_eq!(m.len(), 3);
        for e in &m {
            assert!(
                e.speeds.is_empty(),
                "{}: unknown, never standard only",
                e.model_id
            );
            assert_eq!(e.default_speed, None, "{}", e.model_id);
        }
    }

    #[test]
    fn codex_ultrafast_comes_from_service_tiers_never_the_deprecated_field() {
        // As Codex lists it (gpt-6-astra): both fields name ultrafast.
        let m = parse_codex_models(&json!({"models": [
            {"slug": "gpt-9-uf", "additional_speed_tiers": ["fast", "ultrafast"],
             "service_tiers": [{"id": "priority"}, {"id": "ultrafast"}]},
            // Only the deprecated field: Codex would never send it.
            {"slug": "gpt-9-uf-legacy", "additional_speed_tiers": ["fast", "ultrafast"]}
        ]}));
        let t = SpeedTier::new;
        assert_eq!(
            m[0].speeds,
            [
                t("standard", "default"),
                t("fast", "priority"),
                t("ultrafast", "ultrafast")
            ]
        );
        assert_eq!(
            m[1].speeds,
            [t("standard", "default"), t("fast", "priority")]
        );
        // Known, so never logged as an unknown tier.
        assert!(note_unknown_speed("ultrafast"));
    }

    #[test]
    fn codex_speed_tiers_map_both_fields_and_drop_unknown_tokens() {
        let m = parse_codex_models(&json!({"models": [
            // Only the deprecated field: `fast` is sent as `priority`.
            {"slug": "gpt-9-legacy", "additional_speed_tiers": ["fast"]},
            // A tier id is the wire value as given; `default` is standard.
            {"slug": "gpt-9-ids", "service_tiers": [{"id": "Flex"}, {"id": "fast"}, "priority"],
             "default_service_tier": "default"},
            // Unknown tokens are dropped, not an error; the rest stay.
            {"slug": "gpt-9-odd", "service_tiers": [{"id": "s1-test-warp"}, {"id": "flex"}, {"name": "no id"}, 7],
             "additional_speed_tiers": ["s1-test-hyper", "fast"],
             "default_service_tier": "s1-test-turbo"},
            // Only unknown tokens: still unknown, never standard only.
            {"slug": "gpt-9-only-odd", "service_tiers": [{"id": "s1-test-warp"}],
             "additional_speed_tiers": ["Bad Token!"]}
        ]}));
        let t = SpeedTier::new;
        assert_eq!(m.len(), 4);
        assert_eq!(
            m[0].speeds,
            [t("standard", "default"), t("fast", "priority")]
        );
        assert_eq!(m[0].default_speed.as_deref(), Some("standard"));
        assert_eq!(
            m[1].speeds,
            [
                t("flex", "flex"),
                t("standard", "default"),
                t("fast", "fast")
            ],
            "the first tier of a speed keeps its wire value"
        );
        assert_eq!(m[1].default_speed.as_deref(), Some("standard"));
        assert_eq!(
            m[2].speeds,
            [
                t("flex", "flex"),
                t("standard", "default"),
                t("fast", "priority")
            ]
        );
        assert_eq!(m[2].default_speed, None, "an unknown default is dropped");
        assert!(m[3].speeds.is_empty());
        assert_eq!(m[3].default_speed, None);
        // Each unknown token was logged by the parse and is not logged again.
        for tok in ["s1-test-warp", "s1-test-hyper", "s1-test-turbo"] {
            assert!(!note_unknown_speed(tok), "{tok} logged once");
        }
        assert!(
            !note_unknown_speed("Another Bad Token"),
            "unreadable tokens share one entry"
        );
        assert!(note_unknown_speed("s1-test-fresh"));
        assert!(!note_unknown_speed("s1-test-fresh"));
    }

    #[test]
    fn anthropic_openai_and_gemini_lists_parse() {
        let a = parse_anthropic_models(&json!({"data": [
            {"id": "claude-fable-9", "display_name": "Claude Fable 9", "type": "model"}
        ], "has_more": false}));
        assert_eq!(a[0].model_id, "claude-fable-9");
        assert_eq!(a[0].display_name.as_deref(), Some("Claude Fable 9"));

        let o = parse_openai_models(&json!({"object": "list", "data": [
            {"id": "llama-9", "object": "model"},
            {"id": "reasoner-2", "reasoning_efforts": ["high", "low"], "default_reasoning_effort": "low"},
            {"id": "flux-image-1"}
        ]}));
        assert_eq!(o.len(), 3);
        assert_eq!(o[1].efforts, vec!["low", "high"]);
        assert_eq!(o[1].default_effort.as_deref(), Some("low"));
        assert!(o[2].image_generation);
        let bare = parse_openai_models(&json!([{"id": "m1"}, "m2"]));
        assert_eq!(bare.len(), 2);

        let g = parse_gemini_models(&json!({"models": [
            {"name": "models/gemini-9-pro", "displayName": "Gemini 9 Pro",
             "supportedGenerationMethods": ["generateContent", "countTokens"]},
            {"name": "models/text-embedding-9", "supportedGenerationMethods": ["embedContent"]},
            {"name": "models/imagen-9", "supportedGenerationMethods": ["predict"]}
        ]}));
        assert_eq!(g.len(), 2, "embedding-only models are skipped");
        assert_eq!(g[0].model_id, "gemini-9-pro");
        assert_eq!(g[0].display_name.as_deref(), Some("Gemini 9 Pro"));
        assert!(!g[0].image_generation);
        assert_eq!(g[1].model_id, "imagen-9");
        assert!(g[1].image_generation);
    }

    #[test]
    fn session_new_models_fold_effort_suffixes_and_skip_default() {
        let created = json!({
            "sessionId": "s",
            "models": {"currentModelId": "default", "availableModels": [
                {"modelId": "default", "name": "Default"},
                {"modelId": "muse-9", "name": "Muse 9"},
                {"modelId": "gpt-9-codex/low"},
                {"modelId": "gpt-9-codex/high"}
            ]},
            "configOptions": [
                {"id": "model", "category": "model", "currentValue": "muse-9", "options": [
                    {"value": "muse-9", "name": "Muse 9"},
                    {"group": "more", "options": [{"value": "muse-9-mini", "name": "Muse 9 Mini"}]}
                ]},
                {"id": "mode", "category": "mode", "options": [{"value": "plan"}]}
            ]
        });
        let m = parse_session_models(&created);
        let ids: Vec<_> = m.iter().map(|e| e.model_id.as_str()).collect();
        assert_eq!(ids, vec!["muse-9", "gpt-9-codex", "muse-9-mini"]);
        assert_eq!(m[0].display_name.as_deref(), Some("Muse 9"));
        assert_eq!(m[1].efforts, vec!["low", "high"]);
        assert!(m[2].efforts.is_empty());
        assert!(parse_session_models(&json!({"sessionId": "s"})).is_empty());
    }

    /// A model option left on `default` (or blank) falls back to ACP's
    /// `models.currentModelId`: the separate effort option still lands on
    /// the session's real current model.
    #[test]
    fn a_default_model_option_falls_back_to_the_current_model_id() {
        let created = |current: &str| {
            json!({"sessionId": "s",
            "models": {"currentModelId": "gemini-4-neon", "availableModels": [
                {"modelId": "gemini-4-neon"}, {"modelId": "gemini-4-helium"}
            ]},
            "configOptions": [
                {"id": "model", "category": "model", "currentValue": current, "options": [
                    {"value": "default"}, {"value": "gemini-4-neon"}, {"value": "gemini-4-helium"}
                ]},
                {"id": "thinking_level", "category": "thought_level", "currentValue": "high",
                 "options": [{"value": "low"}, {"value": "high"}]}
            ]})
        };
        for current in ["default", "  ", "DEFAULT"] {
            let c = created(current);
            assert_eq!(
                crate::probe::current_model(&c).as_deref(),
                Some("gemini-4-neon"),
                "{current:?}"
            );
            let m = parse_session_models(&c);
            let get = |id: &str| m.iter().find(|e| e.model_id == id).unwrap();
            assert_eq!(
                get("gemini-4-neon").efforts,
                vec!["low", "high"],
                "{current:?}"
            );
            assert!(get("gemini-4-helium").efforts.is_empty(), "{current:?}");
        }
        // A named option still wins over `models.currentModelId`.
        let c = created("gemini-4-helium");
        assert_eq!(
            crate::probe::current_model(&c).as_deref(),
            Some("gemini-4-helium")
        );
    }

    #[test]
    fn a_separate_effort_option_describes_the_current_model_only() {
        // agy's shape: bare ids, the effort in a `thinking_level` option.
        let created = json!({"sessionId": "s", "configOptions": [
            {"id": "model", "category": "model", "currentValue": "gemini-4-neon", "options": [
                {"value": "gemini-4-neon"}, {"value": "gemini-4-helium"}
            ]},
            {"id": "thinking_level", "category": "thought_level", "currentValue": "HIGH",
             "options": [{"value": "low"}, {"value": "HIGH"}, {"value": "bad effort!"}]}
        ]});
        let m = parse_session_models(&created);
        let get = |id: &str| m.iter().find(|e| e.model_id == id).unwrap();
        assert_eq!(get("gemini-4-neon").efforts, vec!["low", "high"]);
        assert_eq!(get("gemini-4-neon").default_effort.as_deref(), Some("high"));
        // Never copied to another offered model.
        assert!(get("gemini-4-helium").efforts.is_empty());
        assert_eq!(
            crate::probe::current_model(&created).as_deref(),
            Some("gemini-4-neon")
        );
        // No current model named: nobody gets the efforts.
        let mut unnamed = created.clone();
        unnamed["configOptions"][0]
            .as_object_mut()
            .unwrap()
            .remove("currentValue");
        assert!(
            parse_session_models(&unnamed)
                .iter()
                .all(|e| e.efforts.is_empty())
        );
    }

    #[test]
    fn preview_models_cap_at_the_limit_and_say_so() {
        let many = |n: usize| -> Vec<DiscoveredEntry> {
            (0..n)
                .map(|i| entry(format!("m-{i:05}"), None, false, Vec::new(), None))
                .collect()
        };
        let (models, total) = preview_models(many(PREVIEW_MAX_MODELS));
        assert_eq!(models.len(), PREVIEW_MAX_MODELS);
        assert_eq!(total, models.len(), "exactly the limit is not truncated");

        let mut listed = many(PREVIEW_MAX_MODELS + 1);
        listed.reverse();
        let (models, total) = preview_models(listed);
        assert_eq!(models.len(), PREVIEW_MAX_MODELS);
        assert_eq!(total, PREVIEW_MAX_MODELS + 1);
        assert_eq!(models[0].id, "m-00000", "sorted before the cut");
        assert_eq!(
            models.last().unwrap().id,
            format!("m-{:05}", PREVIEW_MAX_MODELS - 1)
        );

        // Repeats and blank ids never count toward the limit.
        let mut padded = many(PREVIEW_MAX_MODELS);
        padded.extend(many(10));
        padded.push(entry("  ".into(), None, false, Vec::new(), None));
        let (models, total) = preview_models(padded);
        assert_eq!(models.len(), PREVIEW_MAX_MODELS);
        assert_eq!(total, PREVIEW_MAX_MODELS);
    }

    #[test]
    fn scope_matching() {
        let all = RefreshScope::default();
        assert!(all.wants(DiscoveredSourceKind::Subscription, "a"));
        let one = RefreshScope {
            source_kind: Some(DiscoveredSourceKind::ApiProvider),
            source_id: Some("p".into()),
        };
        assert!(one.wants(DiscoveredSourceKind::ApiProvider, "p"));
        assert!(!one.wants(DiscoveredSourceKind::ApiProvider, "q"));
        assert!(!one.wants(DiscoveredSourceKind::Subscription, "p"));
    }
}
