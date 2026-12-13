//! Shared proxy state.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use pill_router_core::routing::{ModelPoolRouter, PlannedTierKind, RoutePlan};
use pill_router_core::signatures::ThoughtSignatureStore;
use pill_router_core::usage::{ErrorEvent, ErrorProvenance, UsageLedger};
use pill_router_core::{ConfigStore, CredentialRefresher, Database, SharedClock, Vault};
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;

use crate::backend::SubscriptionBackend;
use crate::oauth::RateLimitApplier;
use crate::pool::ApiProviderPool;
use crate::prefetch::ImageFetcher;

/// Counts in-flight data-plane requests (including open streams) for graceful drain.
#[derive(Clone, Default)]
pub struct InFlight {
    inner: Arc<(AtomicUsize, Notify)>,
}

/// Held for the life of a request/stream.
pub struct RequestGuard {
    inner: Arc<(AtomicUsize, Notify)>,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        if self.inner.0.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.inner.1.notify_waiters();
        }
    }
}

impl InFlight {
    pub fn enter(&self) -> RequestGuard {
        self.inner.0.fetch_add(1, Ordering::SeqCst);
        RequestGuard {
            inner: self.inner.clone(),
        }
    }

    pub fn count(&self) -> usize {
        self.inner.0.load(Ordering::SeqCst)
    }

    /// Wait until no request is in flight or `timeout` elapses. Returns `true` when drained.
    pub async fn drain(&self, timeout: Duration) -> bool {
        let wait = async {
            loop {
                let notified = self.inner.1.notified();
                if self.count() == 0 {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(timeout, wait).await.is_ok()
    }
}

/// How long an account remembers, per model, that Anthropic refused its raw
/// HTTP OAuth transport with a terse 429 while its harness served the request.
pub const TERSE_OAUTH_MEMO_TTL_SECS: i64 = 900;
/// Most `(account, model)` pairs remembered at once.
pub const TERSE_OAUTH_MEMO_MAX: usize = 1024;

/// Short in-memory memory of `(account, model)` pairs whose HTTP OAuth call
/// just got a terse 429 that the harness then served. While an entry is
/// live, tool-less requests for that pair go straight to the harness instead
/// of repeating the refused HTTP call. Entries expire after
/// [`TERSE_OAUTH_MEMO_TTL_SECS`] and are never refreshed by a bypass, so HTTP
/// OAuth is probed again at least that often. An entry is cleared early only
/// by a tool-less request: the harness declining it, or HTTP OAuth serving
/// it. Requests with client tools never consult, record or clear an entry.
#[derive(Default)]
pub struct TerseOAuthMemo {
    entries: parking_lot::Mutex<HashMap<(String, String), DateTime<Utc>>>,
}

impl TerseOAuthMemo {
    /// Remember `(account, model)` until `now` + the TTL.
    pub fn record(&self, account: &str, model: &str, now: DateTime<Utc>) {
        let mut g = self.entries.lock();
        let key = (account.to_string(), model.to_string());
        if !g.contains_key(&key) && g.len() >= TERSE_OAUTH_MEMO_MAX {
            g.retain(|_, exp| *exp > now);
            if g.len() >= TERSE_OAUTH_MEMO_MAX {
                let oldest = g
                    .iter()
                    .min_by_key(|(_, exp)| **exp)
                    .map(|(k, _)| k.clone());
                if let Some(k) = oldest {
                    g.remove(&k);
                }
            }
        }
        g.insert(
            key,
            now + ChronoDuration::seconds(TERSE_OAUTH_MEMO_TTL_SECS),
        );
    }

    /// Whether `(account, model)` has a live entry at `now`; an expired one is dropped.
    pub fn is_active(&self, account: &str, model: &str, now: DateTime<Utc>) -> bool {
        let mut g = self.entries.lock();
        let key = (account.to_string(), model.to_string());
        match g.get(&key) {
            Some(exp) if *exp > now => true,
            Some(_) => {
                g.remove(&key);
                false
            }
            None => false,
        }
    }

    /// Forget `(account, model)`.
    pub fn evict(&self, account: &str, model: &str) {
        self.entries
            .lock()
            .remove(&(account.to_string(), model.to_string()));
    }

    /// Entries held, live or not yet pruned.
    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Everything the data plane needs. Construct with [`ProxyDeps`].
pub struct ProxyInner {
    pub config: ConfigStore,
    pub router: Arc<ModelPoolRouter>,
    pub db: Database,
    pub vault: Arc<Vault>,
    pub ledger: UsageLedger,
    pub signatures: Arc<ThoughtSignatureStore>,
    pub pool: Arc<ApiProviderPool>,
    pub backend: Option<Arc<dyn SubscriptionBackend>>,
    pub http: reqwest::Client,
    pub fetcher: ImageFetcher,
    pub rate_limits: RateLimitApplier,
    pub inflight: InFlight,
    pub clock: SharedClock,
    /// Pairs whose HTTP OAuth was just refused with a terse 429 (see [`TerseOAuthMemo`]).
    pub terse_oauth_memo: TerseOAuthMemo,
    /// Each session's last committed cacheable prefix (digests only).
    pub cache_prefixes: crate::diagnostics::CachePrefixTracker,
    /// Recent served replies' cache diagnostics, for message id lookups.
    pub cache_diag_ring: crate::cache_diag::CacheDiagRing,
    refresher: parking_lot::RwLock<Option<Arc<dyn CredentialRefresher>>>,
    subscription_gate: parking_lot::RwLock<Option<SubscriptionGate>>,
}

/// Returns a refusal message when subscription (harness) routes must not be
/// served to this data plane right now (e.g. unauthenticated on an exposed bind).
pub type SubscriptionGate = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// Cheaply clonable handle.
#[derive(Clone)]
pub struct ProxyState(Arc<ProxyInner>);

impl Deref for ProxyState {
    type Target = ProxyInner;
    fn deref(&self) -> &ProxyInner {
        &self.0
    }
}

/// Constructor inputs.
pub struct ProxyDeps {
    pub config: ConfigStore,
    pub router: Arc<ModelPoolRouter>,
    pub db: Database,
    pub vault: Arc<Vault>,
    pub clock: SharedClock,
    /// Defaults to a ledger over `db`.
    pub ledger: Option<UsageLedger>,
    /// Defaults to a 4096-entry store persisted in `db`.
    pub signatures: Option<Arc<ThoughtSignatureStore>>,
    pub backend: Option<Arc<dyn SubscriptionBackend>>,
    /// Defaults to [`crate::build_http_client`] with a 10s connect timeout.
    pub http: Option<reqwest::Client>,
    pub fetcher: Option<ImageFetcher>,
    /// Single-flight OAuth refresher for the opt-in HTTP OAuth executors.
    pub refresher: Option<Arc<dyn CredentialRefresher>>,
}

impl ProxyDeps {
    pub fn new(
        config: ConfigStore,
        router: Arc<ModelPoolRouter>,
        db: Database,
        vault: Arc<Vault>,
        clock: SharedClock,
    ) -> Self {
        Self {
            config,
            router,
            db,
            vault,
            clock,
            ledger: None,
            signatures: None,
            backend: None,
            http: None,
            fetcher: None,
            refresher: None,
        }
    }
}

impl ProxyState {
    pub fn new(d: ProxyDeps) -> Self {
        let ledger = d.ledger.unwrap_or_else(|| UsageLedger::new(d.db.clone()));
        let signatures = d
            .signatures
            .unwrap_or_else(|| Arc::new(ThoughtSignatureStore::new(4096, Some(d.db.clone()))));
        let http = d
            .http
            .unwrap_or_else(|| crate::build_http_client(Duration::from_secs(10)));
        let pool = Arc::new(ApiProviderPool::new(
            d.db.clone(),
            d.vault.clone(),
            d.clock.clone(),
        ));
        Self(Arc::new(ProxyInner {
            config: d.config,
            router: d.router,
            db: d.db,
            vault: d.vault,
            ledger,
            signatures,
            pool,
            backend: d.backend,
            http,
            fetcher: d.fetcher.unwrap_or_default(),
            rate_limits: RateLimitApplier::new(),
            inflight: InFlight::default(),
            clock: d.clock,
            terse_oauth_memo: TerseOAuthMemo::default(),
            cache_prefixes: Default::default(),
            cache_diag_ring: Default::default(),
            refresher: parking_lot::RwLock::new(d.refresher),
            subscription_gate: parking_lot::RwLock::new(None),
        }))
    }

    /// Wire (or replace) the OAuth credential refresher after construction.
    pub fn set_refresher(&self, refresher: Option<Arc<dyn CredentialRefresher>>) {
        *self.0.refresher.write() = refresher;
    }

    pub fn refresher(&self) -> Option<Arc<dyn CredentialRefresher>> {
        self.0.refresher.read().clone()
    }

    /// Refuse route plans with a subscription tier while `gate` says so.
    pub fn set_subscription_gate(&self, gate: SubscriptionGate) {
        *self.0.subscription_gate.write() = Some(gate);
    }

    /// Why subscription routes are refused right now, if they are.
    pub fn subscription_refusal(&self) -> Option<String> {
        let gate = self.0.subscription_gate.read().clone();
        gate.and_then(|g| g())
    }

    /// Refusal for a route plan that would run a subscription tier while the
    /// gate refuses them (exposed bind, `auth.api = none`, no opt-in). Records
    /// the local error event; callers answer 403 `permission_error`.
    pub fn plan_subscription_refusal(&self, plan: &RoutePlan) -> Option<String> {
        let has_subscription = plan
            .tiers
            .iter()
            .any(|t| matches!(t.kind, PlannedTierKind::Subscription { .. }));
        if !has_subscription {
            return None;
        }
        let msg = self.subscription_refusal()?;
        let ev = ErrorEvent {
            ts: self.clock.now(),
            provenance: ErrorProvenance::Local,
            model: Some(plan.model.clone()),
            target: None,
            status: Some(403),
            kind: "subscription_remote_refused".into(),
            message: msg.chars().take(2000).collect(),
        };
        if let Err(e) = self.ledger.record_error(&ev) {
            tracing::warn!(error = %e, "failed to record error event");
        }
        Some(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
    }

    #[test]
    fn terse_memo_expires_after_its_ttl_and_evicts() {
        let m = TerseOAuthMemo::default();
        assert!(!m.is_active("cc", "haiku", t0()));
        m.record("cc", "haiku", t0());
        assert!(m.is_active("cc", "haiku", t0()));
        let ttl = ChronoDuration::seconds(TERSE_OAUTH_MEMO_TTL_SECS);
        assert!(m.is_active("cc", "haiku", t0() + ttl - ChronoDuration::seconds(1)));
        // Per model and per account.
        assert!(!m.is_active("cc", "opus", t0()));
        assert!(!m.is_active("cc2", "haiku", t0()));
        // Expired entries are dropped on lookup.
        assert!(!m.is_active("cc", "haiku", t0() + ttl));
        assert!(m.is_empty());
        m.record("cc", "haiku", t0());
        m.evict("cc", "haiku");
        assert!(!m.is_active("cc", "haiku", t0()));
    }

    #[test]
    fn terse_memo_is_bounded_pruning_expired_then_oldest() {
        let m = TerseOAuthMemo::default();
        for i in 0..TERSE_OAUTH_MEMO_MAX {
            m.record(
                &format!("a{i}"),
                "m",
                t0() + ChronoDuration::milliseconds(i as i64),
            );
        }
        assert_eq!(m.len(), TERSE_OAUTH_MEMO_MAX);
        // Full, nothing expired: the oldest entry makes room.
        let later = t0() + ChronoDuration::milliseconds(TERSE_OAUTH_MEMO_MAX as i64);
        m.record("new", "m", later);
        assert_eq!(m.len(), TERSE_OAUTH_MEMO_MAX);
        assert!(!m.is_active("a0", "m", later));
        assert!(m.is_active("a1", "m", later));
        assert!(m.is_active("new", "m", later));
        // Re-recording a held pair never evicts another.
        m.record("a1", "m", later);
        assert_eq!(m.len(), TERSE_OAUTH_MEMO_MAX);
        // Full with expired entries: they are pruned first.
        let far = later + ChronoDuration::seconds(TERSE_OAUTH_MEMO_TTL_SECS * 2);
        m.record("fresh", "m", far);
        assert_eq!(m.len(), 1);
        assert!(m.is_active("fresh", "m", far));
    }
}
