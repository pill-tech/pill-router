//! Shared proxy state.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use pill_router_core::ErrorCaller;
use pill_router_core::OutboundClient;
use pill_router_core::config::{AccountConfig, ApiProviderConfig};
use pill_router_core::events::{
    ActivityEventKind, ActivitySeverity, NewActivityEvent, SpillThrottle, is_duplicate_hard_lock,
    summary_account_switch, summary_quota_lock, summary_repeated_failures, summary_signin_pause,
};
use pill_router_core::routing::{
    LockKind, ModelPoolRouter, PlannedTierKind, QuotaLock, RoutePlan,
    TRANSIENT_ESCALATION_THRESHOLD, account_key,
};
use pill_router_core::shutdown::ShutdownFlag;
use pill_router_core::signatures::ThoughtSignatureStore;
use pill_router_core::usage::{ErrorEvent, ErrorProvenance, UsageLedger};
use pill_router_core::{ConfigStore, CredentialRefresher, Database, SharedClock, Vault};
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use crate::backend::SubscriptionBackend;
use crate::inflight::InFlight;
use crate::oauth::{RateLimitApplier, RateLimitOutcome, UnifiedRateLimit};
use crate::pool::ApiProviderPool;
use crate::prefetch::ImageFetcher;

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
    /// failures are counted by send time, and a limit the account's quota has
    /// since moved past locks nothing.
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
/// Most `(provider, model)` learned effort ladders remembered at once.
pub const EFFORT_LADDER_MEMO_MAX: usize = 512;

type EffortClampKey = (String, String, String);
type EffortLadderKey = (String, String);

#[derive(Default)]
struct EffortClampState {
    /// The [`ConfigStore::revision`] the entries were learned under.
    config_rev: u64,
    /// `(provider, upstream model, requested effort)` to `(clamped, expires)`.
    entries: HashMap<EffortClampKey, (&'static str, DateTime<Utc>)>,
    /// `(provider, upstream model)` to the efforts its last verified clamp
    /// named as supported, in canonical order, and when that expires.
    ladders: HashMap<EffortLadderKey, (Vec<&'static str>, DateTime<Utc>)>,
}

impl EffortClampState {
    /// Move forward to `config_rev`, forgetting everything learned under an
    /// older configuration. Returns `false` for a stale (lower) revision:
    /// the caller then neither reads nor writes, and the newer entries and
    /// revision are kept as they are.
    fn sync(&mut self, config_rev: u64) -> bool {
        if config_rev > self.config_rev {
            self.entries.clear();
            self.ladders.clear();
            self.config_rev = config_rev;
        }
        config_rev == self.config_rev
    }

    /// Store `ladder` for `key` until `expires`, making room first when the
    /// map is full and `key` is new.
    fn put_ladder(
        &mut self,
        key: EffortLadderKey,
        ladder: Vec<&'static str>,
        expires: DateTime<Utc>,
        now: DateTime<Utc>,
    ) {
        if !self.ladders.contains_key(&key) {
            make_room(&mut self.ladders, EFFORT_LADDER_MEMO_MAX, now);
        }
        self.ladders.insert(key, (ladder, expires));
    }
}

/// With `map` at `max`, drop expired entries, then (still full) the one
/// expiring first.
fn make_room<K: Clone + Eq + std::hash::Hash, V>(
    map: &mut HashMap<K, (V, DateTime<Utc>)>,
    max: usize,
    now: DateTime<Utc>,
) {
    if map.len() < max {
        return;
    }
    map.retain(|_, (_, exp)| *exp > now);
    if map.len() >= max {
        let oldest = map
            .iter()
            .min_by_key(|(_, (_, exp))| *exp)
            .map(|(k, _)| k.clone());
        if let Some(k) = oldest {
            map.remove(&k);
        }
    }
}

fn effort_clamp_key(provider: &str, model: &str, requested: &str) -> EffortClampKey {
    (
        provider.to_string(),
        model.to_string(),
        requested.to_ascii_lowercase(),
    )
}

fn effort_ladder_key(provider: &str, model: &str) -> EffortLadderKey {
    (provider.to_string(), model.to_string())
}

/// `supported` (any case) in
/// [`CANONICAL_EFFORTS`](pill_router_core::catalog::CANONICAL_EFFORTS)
/// order, without duplicates or unknown names. `none` is kept: the upstream
/// accepts it, even though a clamp never picks it.
fn canonical_ladder(supported: &[&str]) -> Vec<&'static str> {
    pill_router_core::catalog::CANONICAL_EFFORTS
        .iter()
        .copied()
        .filter(|c| supported.iter().any(|s| s.trim().eq_ignore_ascii_case(c)))
        .collect()
}

/// Short in-memory memory of reasoning efforts an API provider's model just
/// rejected, and the supported effort a retry then succeeded with. While an
/// entry is live, requests for that effort are sent at the clamped effort
/// straight away instead of repeating the rejected round trip. Entries
/// expire after [`EFFORT_CLAMP_MEMO_TTL_SECS`] and are never refreshed by a
/// hit, so the requested effort is probed again at least that often; any
/// configuration change clears them all.
///
/// Alongside, each `(provider, model)` keeps the effort ladder its last
/// verified clamp named as supported, with the same lifetime, for
/// `GET /v1/capabilities` to report.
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
    /// `clamped`, and that the model supports `supported` (when it names
    /// any known effort), until `now` + the TTL. Returns whether this is
    /// newly learned: `false` when a live entry already holds the same
    /// clamp, which is then kept as is (its expiry included; a missing
    /// ladder is filled in with that expiry), and when `config_rev` is
    /// older than the memo's, which stores nothing.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        provider: &str,
        model: &str,
        requested: &str,
        clamped: &'static str,
        supported: &[&str],
        now: DateTime<Utc>,
        config_rev: u64,
    ) -> bool {
        let mut g = self.state.lock();
        if !g.sync(config_rev) {
            return false;
        }
        let ladder = canonical_ladder(supported);
        let key = effort_clamp_key(provider, model, requested);
        match g.entries.get(&key) {
            Some((held, exp)) if *held == clamped && *exp > now => {
                let exp = *exp;
                let lkey = effort_ladder_key(provider, model);
                let ladder_live = g.ladders.get(&lkey).is_some_and(|(_, e)| *e > now);
                if !ladder.is_empty() && !ladder_live {
                    g.put_ladder(lkey, ladder, exp, now);
                }
                return false;
            }
            Some(_) => {}
            None => make_room(&mut g.entries, EFFORT_CLAMP_MEMO_MAX, now),
        }
        let expires = now + ChronoDuration::seconds(EFFORT_CLAMP_MEMO_TTL_SECS);
        g.entries.insert(key, (clamped, expires));
        if !ladder.is_empty() {
            g.put_ladder(effort_ladder_key(provider, model), ladder, expires, now);
        }
        true
    }

    /// The live learned effort ladder of `(provider, model)` at `now`, in
    /// canonical order. Never changes the memo: a `config_rev` other than
    /// the memo's (a reload no request has caught up with yet, or a stale
    /// reader) reads nothing.
    pub fn supported_efforts(
        &self,
        provider: &str,
        model: &str,
        now: DateTime<Utc>,
        config_rev: u64,
    ) -> Option<Vec<&'static str>> {
        let g = self.state.lock();
        if config_rev != g.config_rev || g.ladders.is_empty() {
            return None;
        }
        g.ladders
            .get(&effort_ladder_key(provider, model))
            .filter(|(_, exp)| *exp > now)
            .map(|(ladder, _)| ladder.clone())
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

    /// Forget the learned effort ladder of `(provider, model)`.
    pub fn evict_ladder(&self, provider: &str, model: &str) {
        let mut g = self.state.lock();
        if g.ladders.is_empty() {
            return;
        }
        g.ladders.remove(&effort_ladder_key(provider, model));
    }

    /// `(provider, model)` just served `effort` (any case) unclamped: any
    /// clamp for it is stale, and so is a learned ladder that lacks it. A
    /// ladder that already lists `effort` is kept.
    pub fn note_accepted(&self, provider: &str, model: &str, effort: &str) {
        let mut g = self.state.lock();
        if g.entries.is_empty() && g.ladders.is_empty() {
            return;
        }
        let lower = effort.trim().to_ascii_lowercase();
        g.entries.remove(&effort_clamp_key(provider, model, &lower));
        let lkey = effort_ladder_key(provider, model);
        if g.ladders
            .get(&lkey)
            .is_some_and(|(ladder, _)| !ladder.contains(&lower.as_str()))
        {
            g.ladders.remove(&lkey);
        }
    }

    /// Clamp entries held, live or not yet pruned (ladders not counted).
    pub fn len(&self) -> usize {
        self.state.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Learned ladders held, live or not yet pruned.
    pub fn ladders_len(&self) -> usize {
        self.state.lock().ladders.len()
    }
}

/// How long a Codex turn-state token stays bound to the account that issued it.
pub const TURN_STATE_MEMO_TTL_SECS: i64 = 30 * 60;
/// Most turn-state tokens remembered at once (the oldest is evicted first).
pub const TURN_STATE_MEMO_MAX: usize = 4096;

/// Which Codex HTTP OAuth account issued each `x-codex-turn-state` token the
/// router handed to a client, so a client's echo is forwarded only to that
/// account (a token is an upstream shard hint for that account alone).
///
/// Only SHA-256 digests of tokens are held, in memory: never persisted,
/// logged, or written to SQLite or a ledger. An entry expires
/// [`TURN_STATE_MEMO_TTL_SECS`] after its last use (recorded, or looked up
/// live), so a long turn that keeps echoing its token keeps it; past
/// [`TURN_STATE_MEMO_MAX`] the least recently used goes.
///
/// A second one, with its own bounds ([`TurnStateMemo::with_bounds`]), holds
/// which Grok account issued each piece of encrypted reasoning over the direct
/// connection, which is sent back to that account alone.
pub struct TurnStateMemo {
    /// Token digest -> (issuing account id, when it was last used).
    entries: parking_lot::Mutex<HashMap<String, (String, DateTime<Utc>)>>,
    ttl_secs: i64,
    max: usize,
}

impl Default for TurnStateMemo {
    fn default() -> Self {
        Self::with_bounds(TURN_STATE_MEMO_TTL_SECS, TURN_STATE_MEMO_MAX)
    }
}

impl TurnStateMemo {
    /// A memo that keeps an entry `ttl_secs` after its last use, and `max` of
    /// them.
    pub fn with_bounds(ttl_secs: i64, max: usize) -> Self {
        Self {
            entries: Default::default(),
            ttl_secs,
            max,
        }
    }

    /// Remember that `account` issued `token` at `now`.
    pub fn record(&self, token: &str, account: &str, now: DateTime<Utc>) {
        let key = pill_router_core::storage::hash_token(token);
        let mut g = self.entries.lock();
        if !g.contains_key(&key) && g.len() >= self.max {
            let cutoff = now - ChronoDuration::seconds(self.ttl_secs);
            g.retain(|_, (_, at)| *at > cutoff);
            if g.len() >= self.max
                && let Some(k) = g
                    .iter()
                    .min_by_key(|(_, (_, at))| *at)
                    .map(|(k, _)| k.clone())
            {
                g.remove(&k);
            }
        }
        g.insert(key, (account.to_string(), now));
    }

    /// The account that issued `token`, if it is remembered and live at
    /// `now`. A live hit counts as a use: its TTL starts again at `now`
    /// (sliding). An expired entry is dropped.
    pub fn issuer(&self, token: &str, now: DateTime<Utc>) -> Option<String> {
        let key = pill_router_core::storage::hash_token(token);
        let mut g = self.entries.lock();
        match g.get_mut(&key) {
            Some((acct, at)) if now - *at < ChronoDuration::seconds(self.ttl_secs) => {
                *at = (*at).max(now);
                Some(acct.clone())
            }
            Some(_) => {
                g.remove(&key);
                None
            }
            None => None,
        }
    }

    /// Whether `token` was issued by `account` and is still live at `now`.
    pub fn issued_by(&self, token: &str, account: &str, now: DateTime<Utc>) -> bool {
        self.issuer(token, now).as_deref() == Some(account)
    }

    /// `account` was removed: what it issued is nobody's from here, and stays
    /// known as issued, so it goes neither to a later account of that id nor
    /// to anyone else.
    pub fn disown(&self, account: &str) {
        for (by, _) in self.entries.lock().values_mut() {
            if by == account {
                by.clear();
            }
        }
    }

    /// Tokens remembered (live or not yet swept).
    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    /// Whether nothing is remembered.
    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }
}

/// How long after its last use a direct Grok account is remembered as the one
/// that issued a piece of encrypted reasoning.
pub const REASONING_ISSUER_TTL_SECS: i64 = 24 * 3600;
/// Most pieces of encrypted reasoning remembered at once.
pub const REASONING_ISSUER_MAX: usize = 16 * 1024;

/// How long after an account check the next refused token may start another
/// (see [`ProxyState::check_refused_account`]).
pub const REFUSED_ACCOUNT_CHECK_SECS: i64 = 600;

/// Everything the data plane needs. Construct with [`ProxyDeps`].
pub struct ProxyInner {
    pub config: ConfigStore,
    /// The data plane's request body limit: `server.max_body_bytes` as the
    /// config read when the state was built. It is what the data plane's
    /// `DefaultBodyLimit` enforces (fixed until a restart, whatever a reload
    /// sets), and the one source for the 413 text and the inline media cap
    /// ([`crate::media::inline_max_bytes`]).
    pub body_limit: usize,
    pub router: Arc<ModelPoolRouter>,
    pub db: Database,
    pub vault: Arc<Vault>,
    pub ledger: UsageLedger,
    pub signatures: Arc<ThoughtSignatureStore>,
    pub pool: Arc<ApiProviderPool>,
    pub backend: Option<Arc<dyn SubscriptionBackend>>,
    pub http: OutboundClient,
    pub fetcher: ImageFetcher,
    pub rate_limits: RateLimitApplier,
    pub inflight: InFlight,
    pub clock: SharedClock,
    /// Set once the router tears down in-flight upstream work to exit (see
    /// [`ShutdownFlag`]): failures are then its own, never the upstream's.
    pub shutdown: ShutdownFlag,
    /// Pairs whose HTTP OAuth was just refused with a terse 429 (see [`TerseOAuthMemo`]).
    pub terse_oauth_memo: TerseOAuthMemo,
    /// Which Codex account issued each turn-state token (see [`TurnStateMemo`]).
    pub turn_state_memo: TurnStateMemo,
    /// Which directly connected Grok account issued each piece of encrypted
    /// reasoning (digests only, in memory).
    pub reasoning_issuer: TurnStateMemo,
    /// Reasoning efforts an upstream rejected and the effort it then
    /// served (see [`EffortClampMemo`]).
    pub effort_clamp_memo: EffortClampMemo,
    /// Each session's last committed cacheable prefix (digests only).
    pub cache_prefixes: crate::diagnostics::CachePrefixTracker,
    /// Recent served replies' cache diagnostics, for message id lookups.
    pub cache_diag_ring: crate::cache_diag::CacheDiagRing,
    /// Sound renders and the stock voice list (in memory only).
    pub sound: crate::sound::Sound,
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
    capacity_miss: parking_lot::RwLock<Option<CapacityMissHook>>,
    account_check: parking_lot::RwLock<Option<AccountCheck>>,
    /// When each account was last checked for a refused token.
    refused_checks: parking_lot::Mutex<HashMap<String, DateTime<Utc>>>,
}

/// Starts one ordinary check of an account (by id), as the quota poller does
/// it. Must return at once: the check goes on by itself.
pub type AccountCheck = Arc<dyn Fn(&str) + Send + Sync>;

/// Returns a refusal message when subscription (harness) routes must not be
/// served to this data plane right now (e.g. unauthenticated on an exposed bind).
pub type SubscriptionGate = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// Told every time a request is turned away because no target has capacity
/// (`no_capacity`): a pool may have run out. Must return quickly.
pub type CapacityMissHook = Arc<dyn Fn() + Send + Sync>;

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
    /// Defaults to a client with a 10s connect timeout.
    pub http: Option<OutboundClient>,
    pub fetcher: Option<ImageFetcher>,
    /// Single-flight OAuth refresher for the opt-in HTTP OAuth executors.
    pub refresher: Option<Arc<dyn CredentialRefresher>>,
    /// The shutdown mark shared with whatever stops in-flight upstream work
    /// (the harness manager). Defaults to a mark of its own.
    pub shutdown: Option<ShutdownFlag>,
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
            shutdown: None,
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
            .unwrap_or_else(|| OutboundClient::new(Duration::from_secs(10)));
        let pool = Arc::new(ApiProviderPool::new(
            d.db.clone(),
            d.vault.clone(),
            d.clock.clone(),
        ));
        let body_limit = d.config.current().server.max_body_bytes;
        Self(Arc::new(ProxyInner {
            body_limit,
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
            shutdown: d.shutdown.unwrap_or_default(),
            terse_oauth_memo: TerseOAuthMemo::default(),
            turn_state_memo: TurnStateMemo::default(),
            reasoning_issuer: TurnStateMemo::with_bounds(
                REASONING_ISSUER_TTL_SECS,
                REASONING_ISSUER_MAX,
            ),
            effort_clamp_memo: EffortClampMemo::default(),
            cache_prefixes: Default::default(),
            cache_diag_ring: Default::default(),
            sound: Default::default(),
            lock_reports: parking_lot::Mutex::new(HashMap::new()),
            switch_spells: SpillThrottle::new(),
            refresher: parking_lot::RwLock::new(d.refresher),
            subscription_gate: parking_lot::RwLock::new(None),
            capacity_miss: parking_lot::RwLock::new(None),
            account_check: parking_lot::RwLock::new(None),
            refused_checks: Default::default(),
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

    /// Call `hook` whenever a request is turned away for lack of capacity.
    pub fn set_capacity_miss_hook(&self, hook: CapacityMissHook) {
        *self.0.capacity_miss.write() = Some(hook);
    }

    /// Start `check` for an account whose own CLI has to look at a token the
    /// provider refused.
    pub fn set_account_check(&self, check: AccountCheck) {
        *self.0.account_check.write() = Some(check);
    }

    /// The provider refused the token of `account_id`, and its CLI has no
    /// other: have the account checked, at most once in
    /// [`REFUSED_ACCOUNT_CHECK_SECS`]. The check is what makes the CLI renew
    /// its sign-in or give it up, and what then flags the account or not.
    pub(crate) fn check_refused_account(&self, account_id: &str) {
        let Some(check) = self.0.account_check.read().clone() else {
            return;
        };
        let now = self.router.now();
        {
            let mut last = self.0.refused_checks.lock();
            let wait = ChronoDuration::seconds(REFUSED_ACCOUNT_CHECK_SECS);
            last.retain(|_, at| now - *at < wait);
            if last.contains_key(account_id) {
                return;
            }
            last.insert(account_id.to_string(), now);
        }
        check(account_id);
    }

    /// Drop what the direct connection of `account_id` left in memory, once the
    /// account is removed: a later one under its id starts clean.
    pub fn forget_account(&self, account_id: &str) {
        self.reasoning_issuer.disown(account_id);
        self.0.refused_checks.lock().remove(account_id);
        if let Some(r) = self.refresher() {
            r.forget(account_id);
        }
    }

    /// A request was turned away for lack of capacity: tell the hook.
    pub(crate) fn capacity_miss(&self) {
        let hook = self.0.capacity_miss.read().clone();
        if let Some(h) = hook {
            h();
        }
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
    ///
    /// A limit on the account itself, hit by a request sent before every
    /// general window was last read, installs nothing while they all show
    /// room ([`pill_router_core::quota::AccountQuota::shows_room_since`]):
    /// a reset may have come in between.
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
        // A reply its headers already locked was counted against the
        // account's health then: install the lock, never count it twice.
        let observe = |k: &str| {
            if quiet {
                self.router.observe_rejection_uncounted_at(
                    k,
                    l.kind,
                    l.retry_after,
                    l.until,
                    l.reason,
                    l.sent_at,
                );
            } else {
                self.router.observe_rejection_at(
                    k,
                    l.kind,
                    l.retry_after,
                    l.until,
                    l.reason,
                    l.sent_at,
                );
            }
        };
        if key != account_key(l.account_id) {
            observe(key);
            return;
        }
        if !quiet && l.kind == LockKind::Hard && !l.auth && self.moved_past(l.account_id, l.sent_at)
        {
            tracing::info!(
                account = %l.account_id,
                model = %l.model,
                "a request sent before the account's quota was last read hit a limit; it shows room, so the account is not paused"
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
            observe(key);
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

    /// Whether a limit hit by a request sent at `sent_at`, naming no window,
    /// is out of date for `account_id`.
    fn moved_past(&self, account_id: &str, sent_at: Option<DateTime<Utc>>) -> bool {
        let quota = self.router.quotas().get(account_id);
        sent_at
            .zip(quota)
            .is_some_and(|(sent, q)| q.shows_room_since(&[], sent, self.router.now()))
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
    pub fn plan_subscription_refusal(
        &self,
        plan: &RoutePlan,
        caller: ErrorCaller,
    ) -> Option<String> {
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
            client: None,
            session_source: None,
        }
        .with_caller(caller);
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
    fn turn_state_memo_binds_a_token_to_its_issuer_with_ttl_and_bound() {
        let m = TurnStateMemo::default();
        assert!(!m.issued_by("tok-a", "a", t0()));
        m.record("tok-a", "a", t0());
        assert!(m.issued_by("tok-a", "a", t0()));
        assert!(!m.issued_by("tok-a", "b", t0()));
        assert!(!m.issued_by("tok-b", "a", t0()));
        // Of a removed account: known, and nobody's.
        let removed = TurnStateMemo::default();
        removed.record("tok-a", "a", t0());
        removed.record("tok-b", "b", t0());
        removed.disown("a");
        assert!(!removed.issued_by("tok-a", "a", t0()));
        assert!(removed.issuer("tok-a", t0()).is_some());
        assert!(removed.issued_by("tok-b", "b", t0()));
        // Only the digest is held, never the token.
        assert!(!m.entries.lock().contains_key("tok-a"));
        let ttl = ChronoDuration::seconds(TURN_STATE_MEMO_TTL_SECS);
        // Idle for the whole TTL: expired and dropped.
        assert!(!m.issued_by("tok-a", "a", t0() + ttl));
        assert!(m.is_empty());
        // Sliding: an echo every 10 minutes keeps it live well past 30.
        m.record("tok-s", "a", t0());
        let ten = ChronoDuration::minutes(10);
        for i in 1..=9 {
            assert!(m.issued_by("tok-s", "a", t0() + ten * i), "echo {i}");
        }
        let last = t0() + ten * 9;
        assert!(m.issued_by("tok-s", "a", last + ttl - ChronoDuration::seconds(1)));
        let last = last + ttl - ChronoDuration::seconds(1);
        // A lookup for the wrong account still counts as live, never as its issuer.
        assert!(!m.issued_by("tok-s", "b", last));
        assert!(!m.issued_by("tok-s", "a", last + ttl + ChronoDuration::seconds(1)));
        assert!(m.is_empty());
        for i in 0..TURN_STATE_MEMO_MAX {
            m.record(
                &format!("t{i}"),
                "a",
                t0() + ChronoDuration::milliseconds(i as i64),
            );
        }
        let later = t0() + ChronoDuration::milliseconds(TURN_STATE_MEMO_MAX as i64);
        m.record("newest", "b", later);
        assert_eq!(m.len(), TURN_STATE_MEMO_MAX);
        assert!(!m.issued_by("t0", "a", later));
        assert!(m.issued_by("t1", "a", later));
        assert!(m.issued_by("newest", "b", later));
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
        assert!(m.record("up", "m", "MEDIUM", "high", &[], t0(), 0));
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
        m.record("up", "m", "medium", "high", &[], t0(), 0);
        m.evict("up", "m", "MEDIUM");
        assert_eq!(m.get("up", "m", "medium", t0(), 0), None);
        assert!(m.is_empty());
    }

    #[test]
    fn effort_memo_record_reports_only_new_learning() {
        let m = EffortClampMemo::default();
        let ttl = ChronoDuration::seconds(EFFORT_CLAMP_MEMO_TTL_SECS);
        assert!(m.record("up", "m", "medium", "high", &[], t0(), 0));
        // The same clamp while live: not new, and its expiry is kept.
        let later = t0() + ChronoDuration::seconds(60);
        assert!(!m.record("up", "m", "MEDIUM", "high", &[], later, 0));
        assert_eq!(m.get("up", "m", "medium", t0() + ttl, 0), None);
        // After expiry it is learned again.
        assert!(m.record("up", "m", "medium", "high", &[], t0() + ttl, 0));
        // A different clamp replaces the old one.
        assert!(m.record("up", "m", "medium", "low", &[], t0() + ttl, 0));
        assert_eq!(m.get("up", "m", "medium", t0() + ttl, 0), Some("low"));
        // After an eviction.
        m.evict("up", "m", "medium");
        assert!(m.record("up", "m", "medium", "low", &[], t0() + ttl, 0));
        // After a configuration change.
        assert!(m.record("up", "m", "medium", "low", &[], t0() + ttl, 1));
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn effort_memo_is_cleared_by_a_config_change() {
        let m = EffortClampMemo::default();
        m.record("up", "m", "medium", "high", &[], t0(), 3);
        m.record("up", "m", "xhigh", "high", &[], t0(), 3);
        assert_eq!(m.get("up", "m", "medium", t0(), 3), Some("high"));
        assert_eq!(m.get("up", "m", "medium", t0(), 4), None);
        assert!(m.is_empty());
        // `record` clears too, keeping only what it learns.
        m.record("up", "m", "medium", "high", &[], t0(), 4);
        m.record("up", "m", "xhigh", "high", &[], t0(), 4);
        assert_eq!(m.len(), 2);
        m.record("up", "m", "minimal", "low", &[], t0(), 5);
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("up", "m", "medium", t0(), 5), None);
        assert_eq!(m.get("up", "m", "minimal", t0(), 5), Some("low"));
    }

    #[test]
    fn effort_memo_ignores_a_stale_config_rev_and_keeps_newer_entries() {
        let m = EffortClampMemo::default();
        assert!(m.record("up", "m", "medium", "high", &[], t0(), 7));
        // An older revision (a request that started before an edit) neither
        // reads nor writes, and never rolls the memo back.
        assert_eq!(m.get("up", "m", "medium", t0(), 6), None);
        assert!(!m.record("up", "m", "xhigh", "high", &[], t0(), 6));
        assert!(!m.record("up", "m", "medium", "low", &[], t0(), 0));
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("up", "m", "medium", t0(), 7), Some("high"));
        assert_eq!(m.get("up", "m", "xhigh", t0(), 7), None);
        // A newer revision still clears and moves forward.
        assert_eq!(m.get("up", "m", "medium", t0(), 8), None);
        assert!(m.is_empty());
        assert!(!m.record("up", "m", "medium", "high", &[], t0(), 7));
        assert!(m.is_empty());
        assert!(m.record("up", "m", "medium", "high", &[], t0(), 8));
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
                &[],
                t0() + ChronoDuration::milliseconds(i as i64),
                0,
            );
        }
        assert_eq!(m.len(), EFFORT_CLAMP_MEMO_MAX);
        // Full, nothing expired: the oldest entry makes room.
        let later = t0() + ChronoDuration::milliseconds(EFFORT_CLAMP_MEMO_MAX as i64);
        assert!(m.record("new", "m", "medium", "high", &[], later, 0));
        assert_eq!(m.len(), EFFORT_CLAMP_MEMO_MAX);
        assert_eq!(m.get("p0", "m", "medium", later, 0), None);
        assert_eq!(m.get("p1", "m", "medium", later, 0), Some("high"));
        assert_eq!(m.get("new", "m", "medium", later, 0), Some("high"));
        // Re-recording a held key never evicts another, even with a new clamp.
        assert!(!m.record("p1", "m", "medium", "high", &[], later, 0));
        assert!(m.record("p2", "m", "medium", "low", &[], later, 0));
        assert_eq!(m.len(), EFFORT_CLAMP_MEMO_MAX);
        assert_eq!(m.get("p3", "m", "medium", later, 0), Some("high"));
        // Full with expired entries: they are pruned first.
        let far = later + ChronoDuration::seconds(EFFORT_CLAMP_MEMO_TTL_SECS * 2);
        assert!(m.record("fresh", "m", "medium", "high", &[], far, 0));
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("fresh", "m", "medium", far, 0), Some("high"));
    }

    const LADDER: [&str; 5] = ["none", "low", "high", "xhigh", "max"];

    #[test]
    fn effort_ladder_is_canonical_deduped_and_keeps_none() {
        let m = EffortClampMemo::default();
        assert_eq!(m.supported_efforts("up", "m", t0(), 0), None);
        let raw = [
            "MAX", "high", "none", "low", "xhigh", "turbo", "low", " High ",
        ];
        assert!(m.record("up", "m", "medium", "high", &raw, t0(), 0));
        assert_eq!(
            m.supported_efforts("up", "m", t0(), 0),
            Some(LADDER.to_vec())
        );
        // Per provider and model.
        assert_eq!(m.supported_efforts("up2", "m", t0(), 0), None);
        assert_eq!(m.supported_efforts("up", "m2", t0(), 0), None);
        // Nothing known in the list: no ladder, the clamp is still learned.
        assert!(m.record("up", "m2", "medium", "high", &["turbo"], t0(), 0));
        assert_eq!(m.supported_efforts("up", "m2", t0(), 0), None);
        assert_eq!(m.get("up", "m2", "medium", t0(), 0), Some("high"));
        assert_eq!(m.ladders_len(), 1);
    }

    #[test]
    fn effort_ladder_expires_with_its_clamp_and_reads_never_mutate() {
        let m = EffortClampMemo::default();
        let ttl = ChronoDuration::seconds(EFFORT_CLAMP_MEMO_TTL_SECS);
        m.record("up", "m", "medium", "high", &LADDER, t0(), 3);
        let last = t0() + ttl - ChronoDuration::seconds(1);
        assert_eq!(
            m.supported_efforts("up", "m", last, 3),
            Some(LADDER.to_vec())
        );
        assert_eq!(m.supported_efforts("up", "m", t0() + ttl, 3), None);
        // A read of an expired ladder does not drop it.
        assert_eq!(m.ladders_len(), 1);
        // A newer revision (a reload no request has seen yet) reads nothing
        // and clears nothing; neither does a stale one.
        assert_eq!(m.supported_efforts("up", "m", t0(), 4), None);
        assert_eq!(m.supported_efforts("up", "m", t0(), 2), None);
        assert_eq!(m.ladders_len(), 1);
        assert_eq!(
            m.supported_efforts("up", "m", t0(), 3),
            Some(LADDER.to_vec())
        );
        // Once a request syncs to the new revision, the ladder is gone.
        assert_eq!(m.get("up", "m", "medium", t0(), 4), None);
        assert_eq!(m.ladders_len(), 0);
        assert_eq!(m.supported_efforts("up", "m", t0(), 4), None);
        // `record` clears too, and a stale revision stores nothing.
        m.record("up", "m", "medium", "high", &LADDER, t0(), 5);
        assert!(!m.record("up", "m2", "medium", "high", &LADDER, t0(), 4));
        assert_eq!(m.ladders_len(), 1);
        assert_eq!(m.supported_efforts("up", "m2", t0(), 5), None);
        m.record("up", "m3", "medium", "high", &LADDER, t0(), 6);
        assert_eq!(m.ladders_len(), 1);
        assert_eq!(m.supported_efforts("up", "m", t0(), 6), None);
        assert_eq!(
            m.supported_efforts("up", "m3", t0(), 6),
            Some(LADDER.to_vec())
        );
    }

    #[test]
    fn effort_ladder_concurrent_hits_never_refresh_it() {
        let m = EffortClampMemo::default();
        let ttl = ChronoDuration::seconds(EFFORT_CLAMP_MEMO_TTL_SECS);
        let later = t0() + ChronoDuration::seconds(60);
        assert!(m.record("up", "m", "medium", "high", &LADDER, t0(), 0));
        // The same clamp again while live: not new, nothing extended.
        assert!(!m.record("up", "m", "medium", "high", &["low", "high"], later, 0));
        assert_eq!(
            m.supported_efforts("up", "m", later, 0),
            Some(LADDER.to_vec())
        );
        assert_eq!(m.supported_efforts("up", "m", t0() + ttl, 0), None);
        // A clamp learned without a ladder gets one filled in, expiring
        // with the clamp rather than later.
        assert!(m.record("up", "m2", "medium", "high", &[], t0(), 0));
        assert_eq!(m.supported_efforts("up", "m2", t0(), 0), None);
        assert!(!m.record("up", "m2", "medium", "high", &LADDER, later, 0));
        assert_eq!(
            m.supported_efforts("up", "m2", later, 0),
            Some(LADDER.to_vec())
        );
        assert_eq!(m.supported_efforts("up", "m2", t0() + ttl, 0), None);
        // A changed clamp replaces the ladder with a fresh expiry.
        assert!(m.record("up", "m", "medium", "low", &["low", "max"], later, 0));
        assert_eq!(
            m.supported_efforts("up", "m", t0() + ttl, 0),
            Some(vec!["low", "max"])
        );
        // An empty list leaves a held ladder alone.
        assert!(m.record("up", "m", "minimal", "low", &[], later, 0));
        assert_eq!(
            m.supported_efforts("up", "m", later, 0),
            Some(vec!["low", "max"])
        );
    }

    #[test]
    fn effort_ladder_note_accepted_keeps_listed_efforts_and_evicts_otherwise() {
        let m = EffortClampMemo::default();
        m.record("up", "m", "medium", "high", &LADDER, t0(), 0);
        m.record("up", "m", "minimal", "low", &LADDER, t0(), 0);
        // An effort the ladder lists, served as is: the ladder holds.
        m.note_accepted("up", "m", "HIGH");
        assert_eq!(
            m.supported_efforts("up", "m", t0(), 0),
            Some(LADDER.to_vec())
        );
        assert_eq!(m.len(), 2);
        // Other models are untouched.
        m.note_accepted("up", "m2", "medium");
        assert_eq!(
            m.supported_efforts("up", "m", t0(), 0),
            Some(LADDER.to_vec())
        );
        // An effort outside it, served as is: the ladder and its clamp are stale.
        m.note_accepted("up", "m", "Medium");
        assert_eq!(m.supported_efforts("up", "m", t0(), 0), None);
        assert_eq!(m.get("up", "m", "medium", t0(), 0), None);
        assert_eq!(m.get("up", "m", "minimal", t0(), 0), Some("low"));
        assert_eq!(m.ladders_len(), 0);
    }

    #[test]
    fn effort_ladder_evicts_on_its_own() {
        let m = EffortClampMemo::default();
        m.evict_ladder("up", "m");
        m.record("up", "m", "medium", "high", &LADDER, t0(), 0);
        m.record("up", "m2", "medium", "high", &LADDER, t0(), 0);
        m.evict_ladder("up", "m");
        assert_eq!(m.supported_efforts("up", "m", t0(), 0), None);
        assert_eq!(
            m.supported_efforts("up", "m2", t0(), 0),
            Some(LADDER.to_vec())
        );
        // The clamp itself stays.
        assert_eq!(m.get("up", "m", "medium", t0(), 0), Some("high"));
        // And a clamp eviction leaves the ladder.
        m.evict("up", "m2", "medium");
        assert_eq!(
            m.supported_efforts("up", "m2", t0(), 0),
            Some(LADDER.to_vec())
        );
    }

    #[test]
    fn effort_ladders_are_bounded_pruning_expired_then_oldest() {
        let m = EffortClampMemo::default();
        for i in 0..EFFORT_LADDER_MEMO_MAX {
            m.record(
                &format!("p{i}"),
                "m",
                "medium",
                "high",
                &LADDER,
                t0() + ChronoDuration::milliseconds(i as i64),
                0,
            );
        }
        assert_eq!(m.ladders_len(), EFFORT_LADDER_MEMO_MAX);
        let later = t0() + ChronoDuration::milliseconds(EFFORT_LADDER_MEMO_MAX as i64);
        assert!(m.record("new", "m", "medium", "high", &LADDER, later, 0));
        assert_eq!(m.ladders_len(), EFFORT_LADDER_MEMO_MAX);
        assert_eq!(m.supported_efforts("p0", "m", later, 0), None);
        // Its clamp is bounded separately and still held.
        assert_eq!(m.get("p0", "m", "medium", later, 0), Some("high"));
        assert!(m.supported_efforts("p1", "m", later, 0).is_some());
        assert!(m.supported_efforts("new", "m", later, 0).is_some());
        // Updating a held ladder never evicts another.
        assert!(m.record("p1", "m", "medium", "low", &["low"], later, 0));
        assert_eq!(m.ladders_len(), EFFORT_LADDER_MEMO_MAX);
        assert!(m.supported_efforts("p2", "m", later, 0).is_some());
        // Full with expired ladders: they are pruned first.
        let far = later + ChronoDuration::seconds(EFFORT_CLAMP_MEMO_TTL_SECS * 2);
        assert!(m.record("fresh", "m", "medium", "high", &LADDER, far, 0));
        assert_eq!(m.ladders_len(), 1);
        assert_eq!(
            m.supported_efforts("fresh", "m", far, 0),
            Some(LADDER.to_vec())
        );
    }
}
