//! Shared proxy state.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use pill_router_core::config::{AccountConfig, ApiProviderConfig};
use pill_router_core::events::{
    ActivityEventKind, ActivitySeverity, NewActivityEvent, SpillThrottle, is_duplicate_hard_lock,
    summary_account_switch, summary_quota_lock, summary_repeated_failures, summary_signin_pause,
};
use pill_router_core::routing::{
    LockKind, ModelPoolRouter, PlannedTierKind, QuotaLock, RoutePlan,
    TRANSIENT_ESCALATION_THRESHOLD, account_key,
};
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
use crate::oauth::{RateLimitApplier, RateLimitOutcome, UnifiedRateLimit};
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

/// A lock on a subscription account's target to install (see
/// [`ProxyState::lock_account`]).
#[derive(Debug, Clone)]
pub struct AccountLock<'a> {
    /// The key to lock: the account's own (`acct:<id>`), or a narrower one
    /// such as its `(account, model)` pair, which is never reported.
    pub key: &'a str,
    pub account_id: &'a str,
    /// The model the failing request asked for (named in the event).
    pub model: &'a str,
    pub kind: LockKind,
    pub retry_after: Option<ChronoDuration>,
    pub until: Option<DateTime<Utc>>,
    pub reason: &'a str,
    /// When the failing request was sent (now when `None`): transient
    /// failures are counted by send time.
    pub sent_at: Option<DateTime<Utc>>,
    /// A sign-in refusal (the account is paused, not at its limit).
    pub auth: bool,
}

/// The last hard lock reported for an account key (see
/// [`ProxyState::lock_account`]).
#[derive(Debug, Clone, Copy, PartialEq)]
struct ReportedLock {
    until: DateTime<Utc>,
    auth: bool,
}

/// Whether the hard lock on `key` ending at `until` (`auth`: a sign-in
/// pause) is news after `prior` (the lock just before), and note it as the
/// key's reported lock in `reports`. News is no prior hard lock, a change
/// between a sign-in pause and a limit, or an end well past the last one
/// reported (see [`is_duplicate_hard_lock`]). The last report is only
/// trusted while it describes `prior` (another emitter may since have
/// installed a later lock it reported itself); otherwise `prior` stands in.
/// `quiet`: the same limit was already reported (say, from the rate-limit
/// headers of the reply whose status now stretches it), so only noted.
fn hard_lock_news(
    reports: &mut HashMap<String, ReportedLock>,
    key: &str,
    prior: Option<&QuotaLock>,
    until: DateTime<Utc>,
    auth: bool,
    quiet: bool,
) -> bool {
    let news = match prior.filter(|p| p.kind == LockKind::Hard) {
        None => true,
        Some(p) => {
            let last = reports
                .get(key)
                .copied()
                .filter(|r| is_duplicate_hard_lock(r.until, p.until))
                .unwrap_or(ReportedLock {
                    until: p.until,
                    auth,
                });
            last.auth != auth || !is_duplicate_hard_lock(last.until, until)
        }
    };
    reports.insert(key.to_string(), ReportedLock { until, auth });
    news && !quiet
}

/// How long a learned reasoning-effort clamp is applied before the upstream
/// is probed with the requested effort again.
pub const EFFORT_CLAMP_MEMO_TTL_SECS: i64 = 900;
/// Most `(provider, model, effort)` clamps remembered at once.
pub const EFFORT_CLAMP_MEMO_MAX: usize = 1024;

type EffortClampKey = (String, String, String);

#[derive(Default)]
struct EffortClampState {
    /// The [`ConfigStore::revision`] the entries were learned under.
    config_rev: u64,
    /// `(provider, upstream model, requested effort)` to `(clamped, expires)`.
    entries: HashMap<EffortClampKey, (&'static str, DateTime<Utc>)>,
}

impl EffortClampState {
    /// Move forward to `config_rev`, forgetting everything learned under an
    /// older configuration. Returns `false` for a stale (lower) revision:
    /// the caller then neither reads nor writes, and the newer entries and
    /// revision are kept as they are.
    fn sync(&mut self, config_rev: u64) -> bool {
        if config_rev > self.config_rev {
            self.entries.clear();
            self.config_rev = config_rev;
        }
        config_rev == self.config_rev
    }
}

fn effort_clamp_key(provider: &str, model: &str, requested: &str) -> EffortClampKey {
    (
        provider.to_string(),
        model.to_string(),
        requested.to_ascii_lowercase(),
    )
}

/// Short in-memory memory of reasoning efforts an API provider's model just
/// rejected, and the supported effort a retry then succeeded with. While an
/// entry is live, requests for that effort are sent at the clamped effort
/// straight away instead of repeating the rejected round trip. Entries
/// expire after [`EFFORT_CLAMP_MEMO_TTL_SECS`] and are never refreshed by a
/// hit, so the requested effort is probed again at least that often; any
/// configuration change clears them all.
#[derive(Default)]
pub struct EffortClampMemo {
    state: parking_lot::Mutex<EffortClampState>,
}

impl EffortClampMemo {
    /// The clamped effort for `requested` (any case) on `(provider, model)`
    /// at `now`, if a live entry holds one; an expired one is dropped. A
    /// `config_rev` older than the memo's never matches.
    pub fn get(
        &self,
        provider: &str,
        model: &str,
        requested: &str,
        now: DateTime<Utc>,
        config_rev: u64,
    ) -> Option<&'static str> {
        let mut g = self.state.lock();
        if !g.sync(config_rev) || g.entries.is_empty() {
            return None;
        }
        let key = effort_clamp_key(provider, model, requested);
        match g.entries.get(&key) {
            Some((clamped, exp)) if *exp > now => Some(*clamped),
            Some(_) => {
                g.entries.remove(&key);
                None
            }
            None => None,
        }
    }

    /// Remember that `requested` on `(provider, model)` is served at
    /// `clamped`, until `now` + the TTL. Returns whether this is newly
    /// learned: `false` when a live entry already holds the same clamp,
    /// which is then kept as is (its expiry included), and when
    /// `config_rev` is older than the memo's, which stores nothing.
    pub fn record(
        &self,
        provider: &str,
        model: &str,
        requested: &str,
        clamped: &'static str,
        now: DateTime<Utc>,
        config_rev: u64,
    ) -> bool {
        let mut g = self.state.lock();
        if !g.sync(config_rev) {
            return false;
        }
        let key = effort_clamp_key(provider, model, requested);
        match g.entries.get(&key) {
            Some((held, exp)) if *held == clamped && *exp > now => return false,
            Some(_) => {}
            None if g.entries.len() >= EFFORT_CLAMP_MEMO_MAX => {
                g.entries.retain(|_, (_, exp)| *exp > now);
                if g.entries.len() >= EFFORT_CLAMP_MEMO_MAX {
                    let oldest = g
                        .entries
                        .iter()
                        .min_by_key(|(_, (_, exp))| *exp)
                        .map(|(k, _)| k.clone());
                    if let Some(k) = oldest {
                        g.entries.remove(&k);
                    }
                }
            }
            None => {}
        }
        g.entries.insert(
            key,
            (
                clamped,
                now + ChronoDuration::seconds(EFFORT_CLAMP_MEMO_TTL_SECS),
            ),
        );
        true
    }

    /// Forget the clamp for `requested` (any case) on `(provider, model)`.
    pub fn evict(&self, provider: &str, model: &str, requested: &str) {
        let mut g = self.state.lock();
        if g.entries.is_empty() {
            return;
        }
        g.entries
            .remove(&effort_clamp_key(provider, model, requested));
    }

    /// Entries held, live or not yet pruned.
    pub fn len(&self) -> usize {
        self.state.lock().entries.len()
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
    /// Reasoning efforts an upstream rejected and the effort it then
    /// served (see [`EffortClampMemo`]).
    pub effort_clamp_memo: EffortClampMemo,
    /// Each session's last committed cacheable prefix (digests only).
    pub cache_prefixes: crate::diagnostics::CachePrefixTracker,
    /// Recent served replies' cache diagnostics, for message id lookups.
    pub cache_diag_ring: crate::cache_diag::CacheDiagRing,
    /// Serializes [`ProxyState::lock_account`]'s (and the HTTP OAuth
    /// rate-limit path's) read, lock and re-read, so concurrent failures on
    /// one account report its lock once; holds each account key's last
    /// reported hard lock.
    lock_reports: parking_lot::Mutex<HashMap<String, ReportedLock>>,
    /// Spells of account switches per `(model, from, to)`, so a run of
    /// failures that leave no lock logs one switch per spell.
    switch_spells: SpillThrottle,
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
            effort_clamp_memo: EffortClampMemo::default(),
            cache_prefixes: Default::default(),
            cache_diag_ring: Default::default(),
            lock_reports: parking_lot::Mutex::new(HashMap::new()),
            switch_spells: SpillThrottle::new(),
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

    /// An account's label (its id when blank) and provider, from config.
    fn account_name(&self, account_id: &str) -> (String, Option<String>) {
        let cfg = self.config.current();
        match cfg.account(account_id) {
            Some(a) if !a.label.trim().is_empty() => {
                (a.label.clone(), Some(a.provider.as_str().to_string()))
            }
            Some(a) => (
                account_id.to_string(),
                Some(a.provider.as_str().to_string()),
            ),
            None => (account_id.to_string(), None),
        }
    }

    /// Install a lock on `l.key` as [`ModelPoolRouter::observe_rejection_at`]
    /// does and, when it is the account's own key, record a `quota_lock`
    /// activity event if the lock is news: a hard lock not already reported
    /// (see [`hard_lock_news`]), or a run of transient failures just reaching
    /// [`TRANSIENT_ESCALATION_THRESHOLD`]. A narrower key (an
    /// `(account, model)` pair) is locked the same way and never reported.
    pub fn lock_account(&self, l: AccountLock<'_>) {
        self.lock_account_inner(l, false);
    }

    /// [`ProxyState::lock_account`] for a hard limit this reply already
    /// reported (its rate-limit headers locked the account): the lock is
    /// installed and noted as reported, never reported again.
    pub fn lock_account_already_reported(&self, l: AccountLock<'_>) {
        self.lock_account_inner(l, true);
    }

    fn lock_account_inner(&self, l: AccountLock<'_>, quiet: bool) {
        let key = l.key;
        if key != account_key(l.account_id) {
            self.router.observe_rejection_at(
                key,
                l.kind,
                l.retry_after,
                l.until,
                l.reason,
                l.sent_at,
            );
            return;
        }
        let auth = l.auth && l.kind == LockKind::Hard;
        let news = {
            let mut reports = self.lock_reports.lock();
            let now = self.router.now();
            let locks = self.router.locks();
            let prior = locks.get(key, now);
            let prior_streak = locks.transient_streak(key);
            self.router.observe_rejection_at(
                key,
                l.kind,
                l.retry_after,
                l.until,
                l.reason,
                l.sent_at,
            );
            match l.kind {
                LockKind::Hard => locks
                    .get(key, now)
                    .filter(|a| a.kind == LockKind::Hard)
                    .filter(|a| {
                        hard_lock_news(&mut reports, key, prior.as_ref(), a.until, auth, quiet)
                    })
                    .map(|a| Some(a.until)),
                LockKind::Transient => {
                    let streak = locks.transient_streak(key);
                    (prior_streak < TRANSIENT_ESCALATION_THRESHOLD
                        && streak >= TRANSIENT_ESCALATION_THRESHOLD)
                        .then_some(None)
                }
            }
        };
        if let Some(until) = news {
            self.record_quota_lock_event(l.account_id, l.model, l.kind, until, auth);
        }
    }

    /// Apply an HTTP OAuth reply's rate-limit headers to the quota graph (see
    /// [`RateLimitApplier::apply_detailed_for_model`]) under the same guard as
    /// [`ProxyState::lock_account`], and record the `quota_lock` event when a
    /// rejection locked the whole account and that lock is news.
    pub fn apply_oauth_rate_limits(
        &self,
        account: &AccountConfig,
        rl: &UnifiedRateLimit,
        sent_at: DateTime<Utc>,
        model: &str,
    ) -> RateLimitOutcome {
        let (out, news) = {
            let mut reports = self.lock_reports.lock();
            let out = self.rate_limits.apply_detailed_for_model(
                &self.router,
                account,
                rl,
                sent_at,
                Some(model),
            );
            let news = out.account_lock.as_ref().is_some_and(|l| {
                hard_lock_news(
                    &mut reports,
                    &account_key(&account.id),
                    l.prior.as_ref(),
                    l.until,
                    false,
                    false,
                )
            });
            (out, news)
        };
        if news {
            let until = out.account_lock.as_ref().map(|l| l.until);
            self.record_quota_lock_event(&account.id, model, LockKind::Hard, until, false);
        }
        out
    }

    /// Record the `quota_lock` event of an account lock that is news (see
    /// [`ProxyState::lock_account`]; the unified rate-limit path reports its
    /// own new hard locks through here).
    pub fn record_quota_lock_event(
        &self,
        account_id: &str,
        model: &str,
        kind: LockKind,
        until: Option<DateTime<Utc>>,
        auth: bool,
    ) {
        let now = self.router.now();
        let (label, provider) = self.account_name(account_id);
        let (summary, why) = match kind {
            LockKind::Transient => (
                summary_repeated_failures(&label, model),
                "repeated_failures",
            ),
            LockKind::Hard if auth => (summary_signin_pause(&label, model), "sign_in"),
            LockKind::Hard => (summary_quota_lock(&label, model, until, now), "limit"),
        };
        let mut ev = NewActivityEvent::new(
            ActivityEventKind::QuotaLock,
            ActivitySeverity::Warn,
            summary,
        )
        .at(now)
        .account(account_id)
        .model(model)
        .detail(serde_json::json!({ "why": why, "until": until }));
        if let Some(p) = provider {
            ev = ev.provider(p);
        }
        self.ledger.record_activity_event(ev);
    }

    /// Record that `model` moved from subscription account `from` to `to`
    /// within one request (or a session failing over), once it committed.
    ///
    /// Throttled per `(model, from, to)` spell (see [`SpillThrottle`]): a
    /// failure that leaves no lock (a credit error, an empty completion) can
    /// repeat on every request, and logs one switch per spell.
    pub fn record_account_switch(&self, model: &str, from: &str, to: &str) {
        if !self
            .switch_spells
            .observe_spell(&[model, from, to], self.router.now())
        {
            return;
        }
        let (from_label, _) = self.account_name(from);
        let (to_label, provider) = self.account_name(to);
        let mut ev = NewActivityEvent::new(
            ActivityEventKind::AccountSwitch,
            ActivitySeverity::Info,
            summary_account_switch(model, &from_label, &to_label),
        )
        .at(self.router.now())
        .account(to)
        .model(model)
        .detail(serde_json::json!({ "from_account_id": from, "to_account_id": to }));
        if let Some(p) = provider {
            ev = ev.provider(p);
        }
        self.ledger.record_activity_event(ev);
    }

    /// Record (throttled per spell) that paid API `p` served `model` because
    /// no subscription account could.
    pub fn record_paid_api_spill(&self, p: &ApiProviderConfig, model: &str) {
        self.ledger
            .record_paid_api_spill(&p.id, &p.name, model, self.router.now());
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

    #[test]
    fn effort_memo_expires_after_its_ttl_without_refresh_and_evicts() {
        let m = EffortClampMemo::default();
        assert_eq!(m.get("up", "m", "medium", t0(), 0), None);
        assert!(m.record("up", "m", "MEDIUM", "high", t0(), 0));
        // Lookups ignore case and are scoped per provider, model and effort.
        assert_eq!(m.get("up", "m", "medium", t0(), 0), Some("high"));
        assert_eq!(m.get("up", "m", "Medium", t0(), 0), Some("high"));
        assert_eq!(m.get("up2", "m", "medium", t0(), 0), None);
        assert_eq!(m.get("up", "m2", "medium", t0(), 0), None);
        assert_eq!(m.get("up", "m", "low", t0(), 0), None);
        // A hit never pushes the expiry out.
        let ttl = ChronoDuration::seconds(EFFORT_CLAMP_MEMO_TTL_SECS);
        let last = t0() + ttl - ChronoDuration::seconds(1);
        assert_eq!(m.get("up", "m", "medium", last, 0), Some("high"));
        assert_eq!(m.get("up", "m", "medium", t0() + ttl, 0), None);
        assert!(m.is_empty());
        m.record("up", "m", "medium", "high", t0(), 0);
        m.evict("up", "m", "MEDIUM");
        assert_eq!(m.get("up", "m", "medium", t0(), 0), None);
        assert!(m.is_empty());
    }

    #[test]
    fn effort_memo_record_reports_only_new_learning() {
        let m = EffortClampMemo::default();
        let ttl = ChronoDuration::seconds(EFFORT_CLAMP_MEMO_TTL_SECS);
        assert!(m.record("up", "m", "medium", "high", t0(), 0));
        // The same clamp while live: not new, and its expiry is kept.
        let later = t0() + ChronoDuration::seconds(60);
        assert!(!m.record("up", "m", "MEDIUM", "high", later, 0));
        assert_eq!(m.get("up", "m", "medium", t0() + ttl, 0), None);
        // After expiry it is learned again.
        assert!(m.record("up", "m", "medium", "high", t0() + ttl, 0));
        // A different clamp replaces the old one.
        assert!(m.record("up", "m", "medium", "low", t0() + ttl, 0));
        assert_eq!(m.get("up", "m", "medium", t0() + ttl, 0), Some("low"));
        // After an eviction.
        m.evict("up", "m", "medium");
        assert!(m.record("up", "m", "medium", "low", t0() + ttl, 0));
        // After a configuration change.
        assert!(m.record("up", "m", "medium", "low", t0() + ttl, 1));
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn effort_memo_is_cleared_by_a_config_change() {
        let m = EffortClampMemo::default();
        m.record("up", "m", "medium", "high", t0(), 3);
        m.record("up", "m", "xhigh", "high", t0(), 3);
        assert_eq!(m.get("up", "m", "medium", t0(), 3), Some("high"));
        assert_eq!(m.get("up", "m", "medium", t0(), 4), None);
        assert!(m.is_empty());
        // `record` clears too, keeping only what it learns.
        m.record("up", "m", "medium", "high", t0(), 4);
        m.record("up", "m", "xhigh", "high", t0(), 4);
        assert_eq!(m.len(), 2);
        m.record("up", "m", "minimal", "low", t0(), 5);
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("up", "m", "medium", t0(), 5), None);
        assert_eq!(m.get("up", "m", "minimal", t0(), 5), Some("low"));
    }

    #[test]
    fn effort_memo_ignores_a_stale_config_rev_and_keeps_newer_entries() {
        let m = EffortClampMemo::default();
        assert!(m.record("up", "m", "medium", "high", t0(), 7));
        // An older revision (a request that started before an edit) neither
        // reads nor writes, and never rolls the memo back.
        assert_eq!(m.get("up", "m", "medium", t0(), 6), None);
        assert!(!m.record("up", "m", "xhigh", "high", t0(), 6));
        assert!(!m.record("up", "m", "medium", "low", t0(), 0));
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("up", "m", "medium", t0(), 7), Some("high"));
        assert_eq!(m.get("up", "m", "xhigh", t0(), 7), None);
        // A newer revision still clears and moves forward.
        assert_eq!(m.get("up", "m", "medium", t0(), 8), None);
        assert!(m.is_empty());
        assert!(!m.record("up", "m", "medium", "high", t0(), 7));
        assert!(m.is_empty());
        assert!(m.record("up", "m", "medium", "high", t0(), 8));
        assert_eq!(m.get("up", "m", "medium", t0(), 8), Some("high"));
    }

    #[test]
    fn effort_memo_is_bounded_pruning_expired_then_oldest() {
        let m = EffortClampMemo::default();
        for i in 0..EFFORT_CLAMP_MEMO_MAX {
            m.record(
                &format!("p{i}"),
                "m",
                "medium",
                "high",
                t0() + ChronoDuration::milliseconds(i as i64),
                0,
            );
        }
        assert_eq!(m.len(), EFFORT_CLAMP_MEMO_MAX);
        // Full, nothing expired: the oldest entry makes room.
        let later = t0() + ChronoDuration::milliseconds(EFFORT_CLAMP_MEMO_MAX as i64);
        assert!(m.record("new", "m", "medium", "high", later, 0));
        assert_eq!(m.len(), EFFORT_CLAMP_MEMO_MAX);
        assert_eq!(m.get("p0", "m", "medium", later, 0), None);
        assert_eq!(m.get("p1", "m", "medium", later, 0), Some("high"));
        assert_eq!(m.get("new", "m", "medium", later, 0), Some("high"));
        // Re-recording a held key never evicts another, even with a new clamp.
        assert!(!m.record("p1", "m", "medium", "high", later, 0));
        assert!(m.record("p2", "m", "medium", "low", later, 0));
        assert_eq!(m.len(), EFFORT_CLAMP_MEMO_MAX);
        assert_eq!(m.get("p3", "m", "medium", later, 0), Some("high"));
        // Full with expired entries: they are pruned first.
        let far = later + ChronoDuration::seconds(EFFORT_CLAMP_MEMO_TTL_SECS * 2);
        assert!(m.record("fresh", "m", "medium", "high", far, 0));
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("fresh", "m", "medium", far, 0), Some("high"));
    }
}
