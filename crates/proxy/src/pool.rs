//! Custom API provider pool: key rotation, circuit breakers, EWMA latency,
//! spend caps and load-balancing strategies.
//!
//! Spend caps, key rotation, latency and in-flight counts are provider-wide.
//! Circuit breakers (and their half-open probes) are kept per upstream model,
//! so one failing model never blocks its healthy siblings on the provider.

use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use parking_lot::Mutex;
use pill_router_core::catalog::glob_match;
use pill_router_core::config::ApiProviderConfig;
use pill_router_core::routing::{ModelRoute, RoutingStrategy, TierTarget, api_key};
use pill_router_core::{Database, Refusal, RouterConfig, SecretString, SharedClock, Vault};
use serde::Serialize;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakerState {
    Closed,
    Open,
    HalfOpen,
}

impl BreakerState {
    fn severity(self) -> u8 {
        match self {
            BreakerState::Closed => 0,
            BreakerState::HalfOpen => 1,
            BreakerState::Open => 2,
        }
    }
}

/// Shortest cooldown of a per-model credit breaker.
pub const CREDIT_EXHAUSTED_MIN_COOLDOWN_SECS: i64 = 5;
/// First cooldown of a per-model credit breaker when the upstream names none.
pub const CREDIT_EXHAUSTED_BASE_COOLDOWN_SECS: i64 = 60;
/// Longest cooldown of a per-model credit breaker, whatever the upstream asks.
pub const CREDIT_EXHAUSTED_MAX_COOLDOWN_SECS: i64 = 300;
/// How long a credit warning stays visible without a fresh one.
pub const CREDIT_WARNING_TTL_SECS: i64 = 6 * 3600;
/// Longest credit warning message kept, in characters.
pub const CREDIT_WARNING_MAX_CHARS: usize = 240;

/// Most breakers one provider keeps for models only a wildcard pattern
/// routes to it (client-chosen names). Over this, closed idle breakers go
/// first (oldest first), then the oldest open ones; a probe in flight is
/// never dropped.
pub const MAX_WILDCARD_BREAKERS: usize = 512;

/// Hard cap on breakers per provider, whatever routes them, enforced when a
/// failure creates one (same eviction order as [`MAX_WILDCARD_BREAKERS`]).
pub const MAX_BREAKERS_PER_PROVIDER: usize = 4096;

/// What an upstream said about its prepaid credit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditWarningKind {
    /// Credit is left, but too little for some requests (large ones fail).
    LowCredit,
    /// No usable credit is left for the model.
    Exhausted,
}

/// The latest credit problem an upstream reported for a provider.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CreditWarning {
    pub kind: CreditWarningKind,
    /// Upstream model the failing request was for.
    pub model: String,
    pub at: DateTime<Utc>,
    /// The upstream's message, sanitized (no control characters, no
    /// key-like strings) and at most [`CREDIT_WARNING_MAX_CHARS`] long.
    pub message: String,
    /// HTTP status the upstream answered with, when it was one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_status: Option<u16>,
}

/// A credit failure the pool knows about for one upstream model, for the
/// all-targets-failed answer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CreditSignal {
    pub kind: CreditWarningKind,
    pub upstream_status: Option<u16>,
    /// Time left on the model's credit breaker, when it is open.
    pub cooldown: Option<Duration>,
}

/// `word` without the characters around it that are no ASCII letter or
/// digit, as [`secret_like`] reads it.
fn trim_to_key_chars(word: &str) -> &str {
    word.trim_matches(|c: char| !c.is_ascii_alphanumeric())
}

/// Whether `word` looks like a credential: a known key prefix, or a long
/// unbroken run of key characters.
fn secret_like(word: &str) -> bool {
    let w = trim_to_key_chars(word);
    let lower = w.to_ascii_lowercase();
    let prefixed = [
        "sk-", "sk_", "pk-", "pk_", "rk-", "ak-", "key-", "ghp_", "gho_", "xox", "aiza",
    ]
    .iter()
    .any(|p| lower.starts_with(p) && w.len() > p.len() + 3);
    let long_run = w.len() >= 32
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '+' | '='))
        && w.chars().any(|c| c.is_ascii_digit())
        && w.chars().any(|c| c.is_ascii_alphabetic());
    prefixed || long_run
}

/// Make an upstream message safe to keep and show: as
/// [`redact_credentials`], cut to [`CREDIT_WARNING_MAX_CHARS`] characters on
/// a character boundary.
pub fn sanitize_credit_message(msg: &str) -> String {
    cut_credit_message(&redact_credentials(msg))
}

/// `msg` cut to [`CREDIT_WARNING_MAX_CHARS`] characters on a character
/// boundary, the last one an ellipsis when it was longer. Redact first: a
/// cut can split a credential or a name.
pub fn cut_credit_message(msg: &str) -> String {
    if msg.chars().count() <= CREDIT_WARNING_MAX_CHARS {
        return msg.to_string();
    }
    let mut out: String = msg.chars().take(CREDIT_WARNING_MAX_CHARS - 1).collect();
    out.push('…');
    out
}

/// An upstream message with control characters dropped, whitespace
/// collapsed and credentials redacted: the value after `Bearer`,
/// `Authorization:` or `Token:`, `key=`/`token=`/`secret=`-style pairs,
/// known key prefixes such as `sk-...`, and long key-like runs. Plain words
/// such as "token" or "basic" in a sentence stay as they are.
pub fn redact_credentials(msg: &str) -> String {
    redact_credentials_keeping(msg, |_| false, as_written)
}

/// `word` as written: [`redact_credentials`] judges every word whole.
fn as_written(word: &str) -> Cow<'_, str> {
    Cow::Borrowed(word)
}

/// [`redact_credentials`] with two exceptions its caller decides:
/// - a word `own` holds (the client's own text) is never redacted, though
///   it still starts a `Bearer`-style pair, and one standing where a pair's
///   value would leaves the value to the next word;
/// - [`secret_like`] judges each other word as `judged` gives it (with the
///   client's own text taken out), never longer than the word.
pub(crate) fn redact_credentials_keeping<O, J>(msg: &str, own: O, judged: J) -> String
where
    O: Fn(&str) -> bool,
    J: for<'w> Fn(&'w str) -> Cow<'w, str>,
{
    let mut words: Vec<String> = Vec::new();
    let mut redact_next = false;
    for word in msg.split(|c: char| c.is_whitespace() || c.is_control()) {
        if word.is_empty() {
            continue;
        }
        let lower = word.to_ascii_lowercase();
        if redact_next {
            // `Authorization: Bearer <secret>`: keep the scheme, redact after it.
            if matches!(lower.as_str(), "bearer" | "basic") || own(word) {
                words.push(word.to_string());
                continue;
            }
            redact_next = false;
            words.push("[redacted]".into());
            continue;
        }
        if matches!(
            lower.as_str(),
            "bearer" | "authorization:" | "token:" | "x-api-key:" | "api-key:"
        ) {
            redact_next = true;
            words.push(word.to_string());
            continue;
        }
        if own(word) {
            words.push(word.to_string());
            continue;
        }
        if let Some((k, v)) = word.split_once('=') {
            let k = k.to_ascii_lowercase();
            if !v.is_empty()
                && ["key", "token", "secret", "password", "authorization"]
                    .iter()
                    .any(|n| k.contains(n))
            {
                words.push(format!("{}=[redacted]", &word[..word.len() - v.len() - 1]));
                continue;
            }
        }
        if secret_like(&judged(word)) {
            words.push("[redacted]".into());
        } else {
            words.push(word.to_string());
        }
    }
    words.join(" ")
}

/// Whether a request failed because its provider is saved as public and its
/// address is not.
pub fn is_not_public(why: &str) -> bool {
    why == Refusal::NotPublic.to_string()
}

/// Circuit breaker of one upstream model on one provider. Only models that
/// have failed have an entry; a success removes it (back to closed).
#[derive(Debug, Clone)]
struct ModelBreaker {
    state: BreakerState,
    failures: u32,
    open_until: Option<DateTime<Utc>>,
    probe_in_flight: bool,
    /// Generation of the probe in flight: a stale admission never releases a
    /// newer probe.
    probe_gen: u64,
    /// Consecutive out-of-credit trips, counted apart from `failures` so
    /// transient strikes never lengthen the first credit cooldown.
    credit_failures: u32,
    /// How many of `failures` were requests refused as [`Refusal::NotPublic`],
    /// and whether one of those opened it (see
    /// [`ApiProviderPool::clear_not_public`]).
    not_public: u32,
    opened_by_not_public: bool,
    /// Last failure recorded (for eviction order when over a cap).
    touched_at: Option<DateTime<Utc>>,
}

impl Default for ModelBreaker {
    fn default() -> Self {
        Self {
            state: BreakerState::Closed,
            failures: 0,
            open_until: None,
            probe_in_flight: false,
            probe_gen: 0,
            credit_failures: 0,
            not_public: 0,
            opened_by_not_public: false,
            touched_at: None,
        }
    }
}

/// Drop breakers among those `evictable` until at most `cap` of them are
/// left: closed ones first, then open / half-open ones, oldest touched first
/// within each. A breaker whose probe is in flight is never dropped.
/// Returns how many went.
fn evict_breakers(
    breakers: &mut HashMap<String, ModelBreaker>,
    evictable: impl Fn(&str) -> bool,
    cap: usize,
) -> usize {
    let mut candidates: Vec<(u8, Option<DateTime<Utc>>, String)> = breakers
        .iter()
        .filter(|(m, _)| evictable(m.as_str()))
        .map(|(m, b)| {
            let class = match (b.probe_in_flight, b.state) {
                (true, _) => 2,
                (false, BreakerState::Closed) => 0,
                (false, _) => 1,
            };
            (class, b.touched_at, m.clone())
        })
        .collect();
    if candidates.len() <= cap {
        return 0;
    }
    let excess = candidates.len() - cap;
    candidates.sort();
    let mut n = 0;
    for (class, _, m) in candidates.into_iter().take(excess) {
        if class == 2 {
            break;
        }
        breakers.remove(&m);
        n += 1;
    }
    n
}

#[derive(Debug, Default)]
struct Runtime {
    /// Breakers by upstream model.
    breakers: HashMap<String, ModelBreaker>,
    ewma_ttft_ms: Option<f64>,
    in_flight: usize,
    key_cursor: usize,
    /// USD reserved by in-flight requests against the spend caps.
    reserved_usd: f64,
    /// Number of live reservations (resets float drift to exactly 0).
    reservations: usize,
    /// Provider-wide probe generation counter, so generations never repeat
    /// even after a model's breaker entry is removed and re-created.
    probe_seq: u64,
    /// Latest credit problem the upstream reported, per upstream model
    /// (each expires after [`CREDIT_WARNING_TTL_SECS`]).
    credit_warnings: HashMap<String, CreditWarning>,
}

impl Runtime {
    /// Live credit warnings, the expired ones forgotten.
    fn live_credit_warnings(&mut self, now: DateTime<Utc>) -> &HashMap<String, CreditWarning> {
        let ttl = Duration::seconds(CREDIT_WARNING_TTL_SECS);
        self.credit_warnings.retain(|_, w| now - w.at < ttl);
        &self.credit_warnings
    }

    /// The most severe live warning (out of credit before low credit, then
    /// the newest), as the provider's summary.
    fn worst_credit_warning(&mut self, now: DateTime<Utc>) -> Option<CreditWarning> {
        self.live_credit_warnings(now)
            .values()
            .max_by(|a, b| {
                (a.kind == CreditWarningKind::Exhausted)
                    .cmp(&(b.kind == CreditWarningKind::Exhausted))
                    .then(a.at.cmp(&b.at))
                    .then(b.model.cmp(&a.model))
            })
            .cloned()
    }
}

/// Why a provider was skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    Disabled,
    BreakerOpen,
    DailyCap,
    MonthlyCap,
    NoKeys,
}

impl SkipReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            SkipReason::Disabled => "DISABLED",
            SkipReason::BreakerOpen => "BREAKER_OPEN",
            SkipReason::DailyCap => "DAILY_SPEND_CAP",
            SkipReason::MonthlyCap => "MONTHLY_SPEND_CAP",
            SkipReason::NoKeys => "NO_KEYS",
        }
    }

    /// The reason [`as_str`](Self::as_str) names `code`, if any.
    pub fn from_code(code: &str) -> Option<SkipReason> {
        match code {
            "DISABLED" => Some(SkipReason::Disabled),
            "BREAKER_OPEN" => Some(SkipReason::BreakerOpen),
            "DAILY_SPEND_CAP" => Some(SkipReason::DailyCap),
            "MONTHLY_SPEND_CAP" => Some(SkipReason::MonthlyCap),
            "NO_KEYS" => Some(SkipReason::NoKeys),
            _ => None,
        }
    }
}

/// Breaker of one upstream model that has failed recently.
#[derive(Debug, Clone, Serialize)]
pub struct ModelBreakerHealth {
    pub model: String,
    pub breaker: BreakerState,
    pub open_until: Option<DateTime<Utc>>,
    pub consecutive_failures: u32,
    pub probe_in_flight: bool,
}

/// Health snapshot. Never contains key material.
///
/// `available` and `skip_reason` are provider-wide (disabled, spend caps);
/// `breaker`, `open_until` and `consecutive_failures` summarise the worst of
/// `model_breakers`.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderHealth {
    pub id: String,
    pub name: String,
    pub dialect: String,
    pub enabled: bool,
    pub breaker: BreakerState,
    pub open_until: Option<DateTime<Utc>>,
    pub consecutive_failures: u32,
    pub ewma_ttft_ms: Option<f64>,
    pub in_flight: usize,
    pub spend_today_usd: f64,
    pub spend_month_usd: f64,
    pub daily_cap_usd: Option<f64>,
    pub monthly_cap_usd: Option<f64>,
    pub key_count: usize,
    pub key_hints: Vec<String>,
    pub available: bool,
    pub skip_reason: Option<String>,
    pub model_breakers: Vec<ModelBreakerHealth>,
    /// The most severe live credit problem the upstream reported (see
    /// [`ApiProviderPool::credit_warnings`] for all of them). A low-credit
    /// warning leaves the provider `available`: smaller requests still go
    /// through.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit_warning: Option<CreditWarning>,
}

/// Decrements the provider's in-flight counter on drop.
pub struct InFlightGuard {
    id: String,
    inner: Arc<Mutex<HashMap<String, Runtime>>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Some(rt) = self.inner.lock().get_mut(&self.id) {
            rt.in_flight = rt.in_flight.saturating_sub(1);
        }
    }
}

/// Admission to send one request to a provider. Holds the half-open breaker
/// probe (if this request is the probe) and the spend-cap reservation. Dropping
/// it, on any path (verdict, client error, quota error, disconnect, panic),
/// releases an undecided probe slot and the reservation.
pub struct Admission {
    id: String,
    model: String,
    probe_gen: Option<u64>,
    reserved_usd: f64,
    counted: bool,
    inner: Arc<Mutex<HashMap<String, Runtime>>>,
    /// Set by [`ApiProviderPool::reserve_caller`].
    caller: Option<CallerReservation>,
}

/// Why [`ApiProviderPool::reserve_caller`] refuses a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerRefusal {
    /// Recorded spend alone has reached the key's cap.
    CapReached,
    /// Only the holds of the key's requests in flight stand in the way: they
    /// end with those requests.
    HeldInFlight,
    /// The key could not be looked up, which says nothing about its cap.
    LookupFailed,
}

/// Requests in flight and their estimated USD, per capped client API key.
type CallerHolds = Arc<Mutex<HashMap<String, (u32, f64)>>>;

/// One request's hold on its API key's monthly cap, released on drop.
struct CallerReservation {
    key_id: String,
    usd: f64,
    holds: CallerHolds,
}

impl Drop for CallerReservation {
    fn drop(&mut self) {
        let mut holds = self.holds.lock();
        if let Some((n, usd)) = holds.get_mut(&self.key_id) {
            *n = n.saturating_sub(1);
            *usd = (*usd - self.usd).max(0.0);
            if *n == 0 {
                holds.remove(&self.key_id);
            }
        }
    }
}

impl Admission {
    /// Whether this admission holds the half-open probe.
    pub fn is_probe(&self) -> bool {
        self.probe_gen.is_some()
    }

    pub fn reserved_usd(&self) -> f64 {
        self.reserved_usd
    }

    /// Free the half-open probe slot this admission holds, leaving the
    /// breaker half-open: the probe has shown progress, so the next request
    /// may probe too while this one's verdict (success closes the breaker,
    /// failure reopens it) is still pending. A no-op for a non-probe.
    pub fn release_probe(&mut self) {
        let Some(g) = self.probe_gen.take() else {
            return;
        };
        if let Some(b) = self
            .inner
            .lock()
            .get_mut(&self.id)
            .and_then(|rt| rt.breakers.get_mut(&self.model))
            && b.state == BreakerState::HalfOpen
            && b.probe_in_flight
            && b.probe_gen == g
        {
            b.probe_in_flight = false;
        }
    }
}

impl std::fmt::Debug for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Admission")
            .field("id", &self.id)
            .field("model", &self.model)
            .field("probe", &self.probe_gen.is_some())
            .field("reserved_usd", &self.reserved_usd)
            .finish()
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        if let Some(rt) = self.inner.lock().get_mut(&self.id) {
            if self.counted {
                rt.reservations = rt.reservations.saturating_sub(1);
                rt.reserved_usd = if rt.reservations == 0 {
                    0.0
                } else {
                    (rt.reserved_usd - self.reserved_usd).max(0.0)
                };
            }
            if let Some(g) = self.probe_gen
                && let Some(b) = rt.breakers.get_mut(&self.model)
                && b.state == BreakerState::HalfOpen
                && b.probe_in_flight
                && b.probe_gen == g
            {
                b.probe_in_flight = false;
            }
        }
    }
}

/// Cap check for an admission. `spent` already includes `pending` (other
/// in-flight reservations). A lone request is admitted while under the cap;
/// once other requests hold reservations, a new one must also fit its own
/// estimate, so concurrent requests cannot jointly overshoot the cap.
fn over_cap(spent: f64, pending: f64, estimate: f64, cap: f64) -> bool {
    spent >= cap || (pending > 0.0 && spent + estimate > cap)
}

pub struct ApiProviderPool {
    db: Database,
    vault: Arc<Vault>,
    clock: SharedClock,
    rt: Arc<Mutex<HashMap<String, Runtime>>>,
    callers: CallerHolds,
    wrr: Mutex<HashMap<String, i64>>,
}

pub fn start_of_day(t: DateTime<Utc>) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(t.year(), t.month(), t.day(), 0, 0, 0)
        .single()
        .unwrap_or(t)
}

pub fn start_of_month(t: DateTime<Utc>) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(t.year(), t.month(), 1, 0, 0, 0)
        .single()
        .unwrap_or(t)
}

impl ApiProviderPool {
    pub fn new(db: Database, vault: Arc<Vault>, clock: SharedClock) -> Self {
        Self {
            db,
            vault,
            clock,
            rt: Arc::new(Mutex::new(HashMap::new())),
            callers: CallerHolds::default(),
            wrr: Mutex::new(HashMap::new()),
        }
    }

    pub fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    pub fn spend_today(&self, id: &str) -> f64 {
        self.db
            .api_spend_since(&api_key(id), start_of_day(self.now()))
            .unwrap_or(0.0)
    }

    pub fn spend_month(&self, id: &str) -> f64 {
        self.db
            .api_spend_since(&api_key(id), start_of_month(self.now()))
            .unwrap_or(0.0)
    }

    /// Whether the provider may take a request for upstream `model` now.
    /// Moves an expired open breaker of that model to half-open and reserves
    /// its single probe (released when the returned [`Admission`] drops
    /// without a verdict).
    pub fn check_available(
        &self,
        p: &ApiProviderConfig,
        model: &str,
    ) -> Result<Admission, SkipReason> {
        self.admit(p, model, 0.0)
    }

    /// Atomically admit a request expected to cost about `estimate_usd`: the
    /// estimate is reserved against the daily and monthly caps together with
    /// every other in-flight reservation, so concurrent requests cannot all
    /// pass a nearly exhausted cap (see `over_cap`). The reservation is released when the
    /// [`Admission`] drops (by then the actual cost has been recorded).
    ///
    /// Spend caps are provider-wide; the breaker checked is the one of
    /// upstream `model` only, so a half-open probe on one model never blocks
    /// another model on the same provider.
    pub fn admit(
        &self,
        p: &ApiProviderConfig,
        model: &str,
        estimate_usd: f64,
    ) -> Result<Admission, SkipReason> {
        if !p.enabled {
            return Err(SkipReason::Disabled);
        }
        let estimate = if estimate_usd.is_finite() {
            estimate_usd.max(0.0)
        } else {
            0.0
        };
        let now = self.now();
        let mut g = self.rt.lock();
        let rt = g.entry(p.id.clone()).or_default();
        let pending = rt.reserved_usd;
        if let Some(cap) = p.daily_cap_usd {
            let spent = self.spend_today(&p.id) + pending;
            if over_cap(spent, pending, estimate, cap) {
                return Err(SkipReason::DailyCap);
            }
        }
        if let Some(cap) = p.monthly_cap_usd {
            let spent = self.spend_month(&p.id) + pending;
            if over_cap(spent, pending, estimate, cap) {
                return Err(SkipReason::MonthlyCap);
            }
        }
        let mut probe_gen = None;
        if let Some(b) = rt.breakers.get_mut(model) {
            let probe = match b.state {
                BreakerState::Closed => false,
                BreakerState::Open => {
                    // An open breaker without an end time never locks forever.
                    if b.open_until.is_none_or(|u| now >= u) {
                        b.state = BreakerState::HalfOpen;
                        b.open_until = None;
                        true
                    } else {
                        return Err(SkipReason::BreakerOpen);
                    }
                }
                BreakerState::HalfOpen => {
                    if b.probe_in_flight {
                        return Err(SkipReason::BreakerOpen);
                    }
                    true
                }
            };
            if probe {
                rt.probe_seq = rt.probe_seq.wrapping_add(1);
                b.probe_in_flight = true;
                b.probe_gen = rt.probe_seq;
                probe_gen = Some(rt.probe_seq);
            }
        }
        let counted = estimate > 0.0;
        if counted {
            rt.reserved_usd += estimate;
            rt.reservations += 1;
        }
        Ok(Admission {
            id: p.id.clone(),
            model: model.to_string(),
            probe_gen,
            reserved_usd: estimate,
            counted,
            inner: self.rt.clone(),
            caller: None,
        })
    }

    /// Hold the admitted request's estimate against its API key's monthly cap
    /// too, by the same rule (see `over_cap`). In place of any hold the
    /// admission already has on a key.
    pub fn reserve_caller(
        &self,
        admission: &mut Admission,
        key_id: &str,
    ) -> Result<(), CallerRefusal> {
        // Before the holds are locked: an earlier hold locks them as it goes.
        admission.caller = None;
        let estimate = admission.reserved_usd;
        if estimate <= 0.0 {
            return Ok(());
        }
        let now = self.now();
        // The key's cap and what it has spent; `None` without a cap.
        let capped = || match self.db.get_api_key(key_id) {
            Ok(key) => Ok(key.and_then(|k| Some((k.monthly_cap_usd?, k.spent_this_month(now))))),
            Err(e) => {
                tracing::warn!(error = %e, "failed to look up an API key for its monthly cap");
                Err(CallerRefusal::LookupFailed)
            }
        };
        // A key without a cap never waits for the holds of the others.
        if capped()?.is_none() {
            return Ok(());
        }
        // Locked before the spend is read (again): a request records what it
        // spent before its hold goes, so this sees one or the other, never
        // neither.
        let mut holds = self.callers.lock();
        let Some((cap, spent)) = capped()? else {
            return Ok(());
        };
        let pending = holds.get(key_id).map_or(0.0, |(_, usd)| *usd);
        if over_cap(spent + pending, pending, estimate, cap) {
            return Err(if spent >= cap {
                CallerRefusal::CapReached
            } else {
                CallerRefusal::HeldInFlight
            });
        }
        let hold = holds.entry(key_id.to_string()).or_default();
        hold.0 += 1;
        hold.1 += estimate;
        admission.caller = Some(CallerReservation {
            key_id: key_id.to_string(),
            usd: estimate,
            holds: self.callers.clone(),
        });
        Ok(())
    }

    /// USD currently reserved by in-flight requests.
    pub fn reserved_usd(&self, id: &str) -> f64 {
        self.rt
            .lock()
            .get(id)
            .map(|r| r.reserved_usd)
            .unwrap_or(0.0)
    }

    /// When a reached spend cap frees the provider again: the next UTC
    /// midnight for the daily cap, the 1st of next month (UTC) for the
    /// monthly one, as spend is counted per calendar day and month. When
    /// both caps are reached, the later of the two, whichever one `reason`
    /// names: the provider stays refused until both have rolled over.
    /// `None` for any other reason, or while recorded spend alone has not
    /// reached the named cap (the refusal then comes from in-flight
    /// reservations, which can settle within seconds).
    ///
    /// A $0 (or negative) cap counts as reached even with no spend, so this
    /// still returns a roll-over time for it, though no roll-over frees a
    /// paused provider.
    /// Callers must check for a pause first (`paused_by_cap` in the engine,
    /// before its `admit_retry_at` calls this) and report no time for it.
    pub fn cap_resets_at(
        &self,
        p: &ApiProviderConfig,
        reason: &SkipReason,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let day = p
            .daily_cap_usd
            .filter(|&cap| self.spend_today(&p.id) >= cap)
            .map(|_| start_of_day(now) + Duration::days(1));
        let month = p
            .monthly_cap_usd
            .filter(|&cap| self.spend_month(&p.id) >= cap)
            .map(|_| start_of_month(start_of_month(now) + Duration::days(32)));
        let named = match reason {
            SkipReason::DailyCap => day,
            SkipReason::MonthlyCap => month,
            _ => return None,
        };
        // `None` orders below any `Some`, so this is the later reached reset.
        named.and(day.max(month))
    }

    /// Non-mutating provider-wide availability: disabled and spend caps only,
    /// no model breaker (for health views).
    pub fn peek_provider_available(&self, p: &ApiProviderConfig) -> Result<(), SkipReason> {
        if !p.enabled {
            return Err(SkipReason::Disabled);
        }
        let reserved = self.reserved_usd(&p.id);
        if p.daily_cap_usd
            .is_some_and(|c| self.spend_today(&p.id) + reserved >= c)
        {
            return Err(SkipReason::DailyCap);
        }
        if p.monthly_cap_usd
            .is_some_and(|c| self.spend_month(&p.id) + reserved >= c)
        {
            return Err(SkipReason::MonthlyCap);
        }
        Ok(())
    }

    /// Non-mutating availability of upstream `model` on the provider:
    /// provider-wide checks plus that model's breaker. For route-test views,
    /// and for live routing to a provider that has no URL for the request's
    /// endpoint: it only declines the request, so nothing is admitted.
    pub fn peek_available(&self, p: &ApiProviderConfig, model: &str) -> Result<(), SkipReason> {
        self.peek_provider_available(p)?;
        let now = self.now();
        let g = self.rt.lock();
        if let Some(b) = g.get(&p.id).and_then(|rt| rt.breakers.get(model)) {
            match b.state {
                BreakerState::Open if b.open_until.is_some_and(|u| now < u) => {
                    return Err(SkipReason::BreakerOpen);
                }
                BreakerState::HalfOpen if b.probe_in_flight => {
                    return Err(SkipReason::BreakerOpen);
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// A request for upstream `model` succeeded: close (forget) that model's
    /// breaker and feed the provider's latency EWMA.
    /// An out-of-credit warning for that model is cleared too (a low-credit
    /// one stays: a small request going through says nothing of a top-up).
    pub fn record_success(&self, id: &str, model: &str, ttft_ms: Option<f64>) {
        let mut g = self.rt.lock();
        let rt = g.entry(id.to_string()).or_default();
        rt.breakers.remove(model);
        if rt
            .credit_warnings
            .get(model)
            .is_some_and(|w| w.kind == CreditWarningKind::Exhausted)
        {
            rt.credit_warnings.remove(model);
        }
        if let Some(ms) = ttft_ms {
            rt.ewma_ttft_ms = Some(match rt.ewma_ttft_ms {
                Some(e) => 0.8 * e + 0.2 * ms,
                None => ms,
            });
        }
    }

    /// Count a failure of upstream `model`. Opens that model's breaker at the
    /// threshold (or immediately when its half-open probe fails).
    pub fn record_failure(&self, p: &ApiProviderConfig, model: &str) {
        self.record_failed_send(p, model, "");
    }

    /// [`Self::record_failure`] of a request that failed because of `why`.
    pub fn record_failed_send(&self, p: &ApiProviderConfig, model: &str, why: &str) {
        let not_public = is_not_public(why);
        let now = self.now();
        let mut g = self.rt.lock();
        let rt = g.entry(p.id.clone()).or_default();
        if !rt.breakers.contains_key(model) {
            evict_breakers(&mut rt.breakers, |_| true, MAX_BREAKERS_PER_PROVIDER - 1);
        }
        let b = rt.breakers.entry(model.to_string()).or_default();
        b.failures = b.failures.saturating_add(1);
        b.not_public = b.not_public.saturating_add(u32::from(not_public));
        b.touched_at = Some(now);
        let threshold = p.breaker.failure_threshold.max(1);
        if b.state == BreakerState::HalfOpen || b.failures >= threshold {
            b.state = BreakerState::Open;
            b.opened_by_not_public = not_public;
            b.open_until = Some(now + Duration::seconds(p.breaker.cooldown_secs as i64));
            b.probe_in_flight = false;
        }
    }

    /// Open the breaker of upstream `model` (and only that model) after the
    /// upstream said it has no credit left for it. The cooldown is the
    /// upstream's retry hint clamped to `5..=300` seconds, else a stepped
    /// backoff of 60s, 120s, 240s, then 300s. Once it ends, `admit` lets a
    /// single half-open probe through; its success closes the breaker and
    /// clears the out-of-credit warning. Returns the cooldown.
    pub fn trip_credit_breaker(
        &self,
        p: &ApiProviderConfig,
        model: &str,
        retry_hint: Option<Duration>,
    ) -> Duration {
        let now = self.now();
        let mut g = self.rt.lock();
        let rt = g.entry(p.id.clone()).or_default();
        if !rt.breakers.contains_key(model) {
            evict_breakers(&mut rt.breakers, |_| true, MAX_BREAKERS_PER_PROVIDER - 1);
        }
        let b = rt.breakers.entry(model.to_string()).or_default();
        b.failures = b.failures.saturating_add(1);
        b.touched_at = Some(now);
        b.credit_failures = b.credit_failures.saturating_add(1);
        let secs = match retry_hint {
            Some(d) => d.num_seconds().clamp(
                CREDIT_EXHAUSTED_MIN_COOLDOWN_SECS,
                CREDIT_EXHAUSTED_MAX_COOLDOWN_SECS,
            ),
            None => {
                let step = b.credit_failures.saturating_sub(1).min(3);
                (CREDIT_EXHAUSTED_BASE_COOLDOWN_SECS << step)
                    .min(CREDIT_EXHAUSTED_MAX_COOLDOWN_SECS)
            }
        };
        let cooldown = Duration::seconds(secs);
        b.state = BreakerState::Open;
        b.opened_by_not_public = false;
        b.open_until = Some(now + cooldown);
        b.probe_in_flight = false;
        cooldown
    }

    /// Remember the latest credit problem of upstream `model` on provider
    /// `id`, replacing that model's earlier one; other models keep theirs.
    pub fn record_credit_warning(
        &self,
        id: &str,
        kind: CreditWarningKind,
        model: &str,
        message: &str,
        upstream_status: Option<u16>,
    ) {
        let now = self.now();
        let mut g = self.rt.lock();
        let rt = g.entry(id.to_string()).or_default();
        rt.live_credit_warnings(now);
        rt.credit_warnings.insert(
            model.to_string(),
            CreditWarning {
                kind,
                model: model.to_string(),
                at: now,
                message: sanitize_credit_message(message),
                upstream_status,
            },
        );
    }

    /// The most severe live credit warning of provider `id`, if any.
    pub fn credit_warning(&self, id: &str) -> Option<CreditWarning> {
        let now = self.now();
        self.rt
            .lock()
            .get_mut(id)
            .and_then(|rt| rt.worst_credit_warning(now))
    }

    /// Every live credit warning of provider `id`, one per upstream model,
    /// sorted by model.
    pub fn credit_warnings(&self, id: &str) -> Vec<CreditWarning> {
        let now = self.now();
        let mut out: Vec<CreditWarning> = self
            .rt
            .lock()
            .get_mut(id)
            .map(|rt| rt.live_credit_warnings(now).values().cloned().collect())
            .unwrap_or_default();
        out.sort_by(|a, b| a.model.cmp(&b.model));
        out
    }

    /// Forget provider `id`'s credit warnings and close its breakers (its
    /// keys changed or it was deleted, so the old verdicts no longer hold).
    /// A half-open probe still in flight keeps its breaker until it ends.
    pub fn clear_credit_state(&self, id: &str) {
        if let Some(rt) = self.rt.lock().get_mut(id) {
            rt.credit_warnings.clear();
            rt.breakers
                .retain(|_, b| b.state == BreakerState::HalfOpen && b.probe_in_flight);
        }
    }

    /// Take back what requests refused as [`Refusal::NotPublic`] did to
    /// provider `p`'s breakers: it may reach local addresses now. Other
    /// failures still count, and a breaker they had opened goes back to
    /// letting one request probe.
    pub fn clear_not_public(&self, p: &ApiProviderConfig) {
        let threshold = p.breaker.failure_threshold.max(1);
        let mut g = self.rt.lock();
        let Some(rt) = g.get_mut(&p.id) else {
            return;
        };
        for b in rt.breakers.values_mut() {
            b.failures = b.failures.saturating_sub(std::mem::take(&mut b.not_public));
            if std::mem::take(&mut b.opened_by_not_public) && b.state != BreakerState::Closed {
                b.open_until = None;
                b.state = if b.failures < threshold && b.credit_failures == 0 {
                    BreakerState::Closed
                } else {
                    BreakerState::HalfOpen
                };
            }
        }
    }

    /// An out-of-credit verdict on upstream `model` of provider `id` whose
    /// breaker is still open, with the time left on it: the request was
    /// skipped for lack of credit without an attempt of its own.
    pub fn credit_signal(&self, id: &str, model: &str) -> Option<CreditSignal> {
        let now = self.now();
        let mut g = self.rt.lock();
        let rt = g.get_mut(id)?;
        let w = rt.live_credit_warnings(now).get(model)?.clone();
        if w.kind != CreditWarningKind::Exhausted {
            return None;
        }
        let cooldown = rt
            .breakers
            .get(model)
            .filter(|b| b.state == BreakerState::Open)
            .and_then(|b| b.open_until)
            .filter(|u| *u > now)
            .map(|u| u - now)?;
        Some(CreditSignal {
            kind: w.kind,
            upstream_status: w.upstream_status,
            cooldown: Some(cooldown),
        })
    }

    /// Release a half-open probe of upstream `model` that ended without a
    /// verdict (e.g. client error).
    pub fn release_probe(&self, id: &str, model: &str) {
        if let Some(b) = self
            .rt
            .lock()
            .get_mut(id)
            .and_then(|rt| rt.breakers.get_mut(model))
        {
            b.probe_in_flight = false;
        }
    }

    /// When the open breaker of upstream `model` on the provider lets a
    /// request through again; `None` when it is not open with a known end
    /// still ahead (closed, half-open, or an open one already due).
    pub fn breaker_open_until(&self, id: &str, model: &str) -> Option<DateTime<Utc>> {
        let now = self.now();
        self.rt
            .lock()
            .get(id)
            .and_then(|r| r.breakers.get(model))
            .filter(|b| b.state == BreakerState::Open)
            .and_then(|b| b.open_until)
            .filter(|u| *u > now)
    }

    /// Stored breaker state of upstream `model` on the provider.
    pub fn breaker_state(&self, id: &str, model: &str) -> BreakerState {
        self.rt
            .lock()
            .get(id)
            .and_then(|r| r.breakers.get(model))
            .map(|b| b.state)
            .unwrap_or(BreakerState::Closed)
    }

    pub fn ewma(&self, id: &str) -> Option<f64> {
        self.rt.lock().get(id).and_then(|r| r.ewma_ttft_ms)
    }

    pub fn in_flight(&self, id: &str) -> usize {
        self.rt.lock().get(id).map(|r| r.in_flight).unwrap_or(0)
    }

    pub fn start(&self, id: &str) -> InFlightGuard {
        self.rt.lock().entry(id.to_string()).or_default().in_flight += 1;
        InFlightGuard {
            id: id.to_string(),
            inner: self.rt.clone(),
        }
    }

    /// Decrypted keys, rotated round-robin so consecutive requests start on different keys.
    pub fn keys(&self, id: &str) -> Vec<(String, SecretString)> {
        let mut keys = self
            .db
            .api_provider_key_secrets(&self.vault, id)
            .unwrap_or_default();
        if keys.len() > 1 {
            let mut g = self.rt.lock();
            let rt = g.entry(id.to_string()).or_default();
            let start = rt.key_cursor % keys.len();
            rt.key_cursor = rt.key_cursor.wrapping_add(1);
            keys.rotate_left(start);
        }
        keys
    }

    /// Order providers of one API tier by strategy.
    pub fn order(
        &self,
        providers: &[String],
        strategy: RoutingStrategy,
        cfg: &RouterConfig,
    ) -> Vec<String> {
        self.order_inner(providers, strategy, cfg, false)
    }

    /// Same ordering as [`ApiProviderPool::order`] without advancing the
    /// weighted round-robin cursor (for dry runs and dashboards).
    pub fn order_readonly(
        &self,
        providers: &[String],
        strategy: RoutingStrategy,
        cfg: &RouterConfig,
    ) -> Vec<String> {
        self.order_inner(providers, strategy, cfg, true)
    }

    fn order_inner(
        &self,
        providers: &[String],
        strategy: RoutingStrategy,
        cfg: &RouterConfig,
        readonly: bool,
    ) -> Vec<String> {
        let mut items: Vec<(usize, &ApiProviderConfig)> = providers
            .iter()
            .enumerate()
            .filter_map(|(i, id)| cfg.api_provider(id).map(|p| (i, p)))
            .collect();
        let by_priority = |a: &(usize, &ApiProviderConfig), b: &(usize, &ApiProviderConfig)| {
            a.1.priority.cmp(&b.1.priority).then(a.0.cmp(&b.0))
        };
        match strategy {
            RoutingStrategy::WeightedLb => {
                if items.is_empty() {
                    return Vec::new();
                }
                let weighted = items
                    .iter()
                    .map(|(_, p)| (p.id.clone(), p.weight))
                    .collect::<Vec<_>>();
                let pick = if readonly {
                    self.peek_wrr(&weighted)
                } else {
                    self.smooth_wrr(&weighted)
                };
                items.sort_by(|a, b| b.1.weight.cmp(&a.1.weight).then(a.0.cmp(&b.0)));
                if let Some(pos) = items.iter().position(|(_, p)| p.id == pick) {
                    let it = items.remove(pos);
                    items.insert(0, it);
                }
            }
            RoutingStrategy::LowestLatencyEwma => {
                // Unknown latency gets the mean of the known ones: neither
                // favoured as "0 ms" nor starved forever.
                let known: Vec<f64> = items.iter().filter_map(|(_, p)| self.ewma(&p.id)).collect();
                let neutral = if known.is_empty() {
                    0.0
                } else {
                    known.iter().sum::<f64>() / known.len() as f64
                };
                items.sort_by(|a, b| {
                    let ea = self.ewma(&a.1.id).unwrap_or(neutral);
                    let eb = self.ewma(&b.1.id).unwrap_or(neutral);
                    ea.partial_cmp(&eb)
                        .unwrap_or(Ordering::Equal)
                        .then(a.0.cmp(&b.0))
                })
            }
            RoutingStrategy::LowestCost => items.sort_by(|a, b| {
                a.1.pricing
                    .blended_per_mtok()
                    .partial_cmp(&b.1.pricing.blended_per_mtok())
                    .unwrap_or(Ordering::Equal)
                    .then(a.0.cmp(&b.0))
            }),
            RoutingStrategy::LeastActiveSessions => items.sort_by(|a, b| {
                self.in_flight(&a.1.id)
                    .cmp(&self.in_flight(&b.1.id))
                    .then_with(|| by_priority(a, b))
            }),
            _ => items.sort_by(by_priority),
        }
        items.into_iter().map(|(_, p)| p.id.clone()).collect()
    }

    fn peek_wrr(&self, items: &[(String, u32)]) -> String {
        let g = self.wrr.lock();
        let mut best: Option<(String, i64)> = None;
        for (id, w) in items {
            let cur = g.get(id).copied().unwrap_or(0) + *w as i64;
            if best.as_ref().is_none_or(|(_, b)| cur > *b) {
                best = Some((id.clone(), cur));
            }
        }
        best.map(|(id, _)| id).unwrap_or_default()
    }

    fn smooth_wrr(&self, items: &[(String, u32)]) -> String {
        let mut g = self.wrr.lock();
        let total: i64 = items.iter().map(|(_, w)| *w as i64).sum();
        let mut best: Option<(String, i64)> = None;
        for (id, w) in items {
            let cur = g.entry(id.clone()).or_insert(0);
            *cur += *w as i64;
            if best.as_ref().is_none_or(|(_, b)| *cur > *b) {
                best = Some((id.clone(), *cur));
            }
        }
        let chosen = best.map(|(id, _)| id).unwrap_or_default();
        if let Some(c) = g.get_mut(&chosen) {
            *c -= total;
        }
        chosen
    }

    /// Health of every provider, for the config's explicit routes (see
    /// [`ApiProviderPool::status_with`]).
    pub fn status(&self, cfg: &RouterConfig) -> Vec<ProviderHealth> {
        self.status_with(cfg, &[])
    }

    /// Health of every provider. `extra_routes` are routes beyond
    /// `cfg.models` (the catalog's discovered routes) whose breakers must be
    /// kept; models matching a configured wildcard pattern that names the
    /// provider are kept too.
    pub fn status_with(
        &self,
        cfg: &RouterConfig,
        extra_routes: &[ModelRoute],
    ) -> Vec<ProviderHealth> {
        let now = self.now();
        cfg.api_providers
            .iter()
            .map(|p| {
                let routed = routed_models(cfg, extra_routes, p);
                let wildcards = wildcard_patterns(cfg, p);
                let routed_or_wild =
                    |m: &str| routed.contains(m) || wildcards.iter().any(|w| glob_match(w, m));
                let (model_breakers, ewma, in_flight, credit_warning) = {
                    let mut g = self.rt.lock();
                    match g.get_mut(&p.id) {
                        Some(rt) => {
                            let warning = rt.worst_credit_warning(now);
                            // A breaker of a model no route sends to this
                            // provider any more (route deleted or alias
                            // re-pointed) can never close by success: forget
                            // it, unless its probe is still out.
                            rt.breakers
                                .retain(|m, b| routed_or_wild(m.as_str()) || b.probe_in_flight);
                            // Names only a wildcard routes are client-chosen:
                            // bound how many breakers they may hold (M7).
                            evict_breakers(
                                &mut rt.breakers,
                                |m| !routed.contains(m),
                                MAX_WILDCARD_BREAKERS,
                            );
                            let mut mb: Vec<ModelBreakerHealth> = rt
                                .breakers
                                .iter()
                                .filter(|(m, _)| routed_or_wild(m.as_str()))
                                .filter(|(_, b)| b.state != BreakerState::Closed || b.failures > 0)
                                .map(|(model, b)| live_breaker(model, b, now))
                                .collect();
                            mb.sort_by(|a, b| a.model.cmp(&b.model));
                            (mb, rt.ewma_ttft_ms, rt.in_flight, warning)
                        }
                        None => (Vec::new(), None, 0, None),
                    }
                };
                let breaker = model_breakers
                    .iter()
                    .map(|b| b.breaker)
                    .max_by_key(|s| s.severity())
                    .unwrap_or(BreakerState::Closed);
                let open_until = model_breakers
                    .iter()
                    .filter(|b| b.breaker == BreakerState::Open)
                    .filter_map(|b| b.open_until)
                    .min();
                let failures = model_breakers
                    .iter()
                    .map(|b| b.consecutive_failures)
                    .max()
                    .unwrap_or(0);
                let keys = self.db.list_api_provider_keys(&p.id).unwrap_or_default();
                let avail = self.peek_provider_available(p);
                ProviderHealth {
                    id: p.id.clone(),
                    name: p.name.clone(),
                    dialect: p.dialect.as_str().to_string(),
                    enabled: p.enabled,
                    breaker,
                    open_until,
                    consecutive_failures: failures,
                    ewma_ttft_ms: ewma,
                    in_flight,
                    spend_today_usd: self.spend_today(&p.id),
                    spend_month_usd: self.spend_month(&p.id),
                    daily_cap_usd: p.daily_cap_usd,
                    monthly_cap_usd: p.monthly_cap_usd,
                    key_count: keys.len(),
                    key_hints: keys.into_iter().map(|k| k.hint).collect(),
                    available: avail.is_ok(),
                    skip_reason: avail.err().map(|r| r.as_str().to_string()),
                    model_breakers,
                    credit_warning,
                }
            })
            .collect()
    }
}

/// Display state of one model breaker: an open breaker whose cooldown has
/// elapsed shows as half-open (ready to probe), not as a stale open.
fn live_breaker(model: &str, b: &ModelBreaker, now: DateTime<Utc>) -> ModelBreakerHealth {
    let (breaker, open_until, probe_in_flight) = match b.state {
        BreakerState::Open if b.open_until.is_none_or(|u| now >= u) => {
            (BreakerState::HalfOpen, None, false)
        }
        BreakerState::HalfOpen => (BreakerState::HalfOpen, None, b.probe_in_flight),
        state => (state, b.open_until, b.probe_in_flight),
    };
    ModelBreakerHealth {
        model: model.to_string(),
        breaker,
        open_until,
        consecutive_failures: b.failures,
        probe_in_flight,
    }
}

/// Upstream models that some route (explicit or in `extra`) currently sends
/// to provider `p`.
fn routed_models<'a>(
    cfg: &'a RouterConfig,
    extra: &'a [ModelRoute],
    p: &'a ApiProviderConfig,
) -> HashSet<&'a str> {
    cfg.models
        .iter()
        .chain(extra)
        .filter(|m| {
            m.tiers.iter().any(|t| {
                matches!(&t.target, TierTarget::ApiProviderPool { providers }
                    if providers.contains(&p.id))
            })
        })
        .map(|m| p.upstream_model(&m.model))
        .collect()
}

/// Configured wildcard patterns with an API tier naming provider `p`: the
/// models they route are only known at request time.
fn wildcard_patterns<'a>(cfg: &'a RouterConfig, p: &ApiProviderConfig) -> Vec<&'a str> {
    if !cfg.catalog.enabled {
        return Vec::new();
    }
    cfg.catalog
        .wildcards
        .iter()
        .filter(|w| {
            w.tiers.iter().any(|t| {
                matches!(&t.target, TierTarget::ApiProviderPool { providers }
                    if providers.contains(&p.id))
            })
        })
        .map(|w| w.pattern.as_str())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::{ManualClock, MasterKey};

    const ID: &str = "usdc";

    fn pool() -> (ApiProviderPool, ManualClock, ApiProviderConfig) {
        let clock = ManualClock::new(Utc::now());
        let pool = ApiProviderPool::new(
            Database::open_in_memory().unwrap(),
            Arc::new(Vault::new(MasterKey::generate())),
            Arc::new(clock.clone()),
        );
        let p: ApiProviderConfig = serde_json::from_value(serde_json::json!({
            "id": ID,
            "dialect": "anthropic_messages",
            "base_url": "http://127.0.0.1:9",
            "breaker": {"failure_threshold": 1, "cooldown_secs": 30},
        }))
        .unwrap();
        (pool, clock, p)
    }

    fn spend(pool: &ApiProviderPool, at: DateTime<Utc>, usd: f64) {
        pool.db
            .record_usage(&pill_router_core::usage::UsageRecord {
                ts: at,
                model: "m".into(),
                target: api_key(ID),
                requests: 1,
                api_equiv_usd: usd,
                actual_api_usd: usd,
                ..Default::default()
            })
            .unwrap();
    }

    fn key(pool: &ApiProviderPool, monthly_cap_usd: Option<f64>) -> String {
        let req = pill_router_core::storage::NewApiKey {
            name: "k".into(),
            monthly_cap_usd,
            ..Default::default()
        };
        pool.db.create_api_key(&req).unwrap().0.id
    }

    /// Runs `f` on its own thread, for what a lock might never let finish.
    fn in_time(what: &str, f: impl FnOnce() + Send + 'static) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            f();
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .unwrap_or_else(|e| panic!("{what}: {e}"));
    }

    #[test]
    fn an_admission_holds_its_key_once_however_often_it_reserves() {
        let (pool, _, p) = pool();
        let (first, second) = (key(&pool, Some(10.0)), key(&pool, Some(10.0)));
        let holds = pool.callers.clone();
        in_time("a second reservation", move || {
            let held = |id: &str| pool.callers.lock().get(id).copied();
            let mut admission = pool.admit(&p, "m", 4.0).unwrap();
            for _ in 0..3 {
                pool.reserve_caller(&mut admission, &first).unwrap();
                assert_eq!(held(&first), Some((1, 4.0)));
            }
            // For another key, the hold moves.
            pool.reserve_caller(&mut admission, &second).unwrap();
            assert_eq!((held(&first), held(&second)), (None, Some((1, 4.0))));
            drop(admission);
            assert_eq!(held(&second), None);
        });
        assert!(holds.lock().is_empty());
    }

    /// What a request spent before its hold went counts, even when it did
    /// both after this check began: the spend is read under the holds lock.
    #[test]
    fn a_key_is_checked_against_what_it_spent_while_waiting_for_the_holds() {
        let (pool, _, p) = pool();
        let capped = key(&pool, Some(10.0));
        let pool = Arc::new(pool);
        let mut ending = pool.admit(&p, "m", 4.0).unwrap();
        pool.reserve_caller(&mut ending, &capped).unwrap();

        let mut holds = pool.callers.lock();
        let (begun, begins) = std::sync::mpsc::channel();
        let check = std::thread::spawn({
            let (pool, p, capped) = (pool.clone(), p.clone(), capped.clone());
            move || {
                let mut admission = pool.admit(&p, "m", 4.0).unwrap();
                begun.send(()).unwrap();
                pool.reserve_caller(&mut admission, &capped)
            }
        });
        begins.recv().unwrap();
        // Time for the check to get to the lock. Too little could only let a
        // wrong check pass, never fail a right one.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!check.is_finished(), "a capped key waits for the holds");
        // The other request ends: what it cost is recorded, then its hold
        // goes.
        pool.db
            .add_api_key_spend(&capped, 10.0, pool.now())
            .unwrap();
        holds.remove(&capped);
        drop(holds);
        assert_eq!(check.join().unwrap(), Err(CallerRefusal::CapReached));
        drop(ending);
    }

    /// A key without a cap waits for no lock of the capped ones, and no key's
    /// check reads another's row.
    #[test]
    fn a_key_without_a_cap_is_let_through_past_the_holds() {
        let (pool, _, p) = pool();
        let (free, capped) = (key(&pool, None), key(&pool, Some(10.0)));
        let broken = key(&pool, None);
        pool.db
            .with(|c| {
                c.execute(
                    "UPDATE api_keys SET allowed_models = x'00' WHERE id = ?1",
                    [&broken],
                )
            })
            .unwrap();
        assert!(pool.db.list_api_keys().is_err(), "one row cannot be read");
        let holds = pool.callers.clone();
        let locked = holds.lock();
        let pool = Arc::new(pool);
        in_time("a key without a cap", {
            let (pool, p) = (pool.clone(), p.clone());
            move || {
                let mut admission = pool.admit(&p, "m", 4.0).unwrap();
                pool.reserve_caller(&mut admission, &free).unwrap();
                assert!(admission.caller.is_none());
            }
        });
        drop(locked);
        let mut admission = pool.admit(&p, "m", 4.0).unwrap();
        pool.reserve_caller(&mut admission, &capped).unwrap();
        assert!(admission.caller.is_some());
        assert_eq!(
            pool.reserve_caller(&mut admission, &broken),
            Err(CallerRefusal::LookupFailed)
        );
    }

    #[test]
    fn a_reached_cap_resets_at_the_next_calendar_boundary() {
        let (pool, clock, mut p) = pool();
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        // Late on New Year's Eve: both windows roll over at midnight.
        let now = at("2026-12-31T22:30:00Z");
        clock.set(now);
        spend(&pool, now, 5.0);
        p.daily_cap_usd = Some(5.0);
        p.monthly_cap_usd = Some(5.0);
        let next_year = Some(at("2027-01-01T00:00:00Z"));
        assert_eq!(
            pool.cap_resets_at(&p, &SkipReason::DailyCap, now),
            next_year
        );
        assert_eq!(
            pool.cap_resets_at(&p, &SkipReason::MonthlyCap, now),
            next_year
        );

        // Mid-month with both caps reached: midnight frees only the day, so
        // either reason waits for the 1st.
        let now = at("2027-02-14T10:00:00Z");
        clock.set(now);
        spend(&pool, now, 5.0);
        assert_eq!(
            pool.cap_resets_at(&p, &SkipReason::DailyCap, now),
            Some(at("2027-03-01T00:00:00Z"))
        );
        assert_eq!(
            pool.cap_resets_at(&p, &SkipReason::MonthlyCap, now),
            Some(at("2027-03-01T00:00:00Z"))
        );

        // A cap not reached by recorded spend (only in-flight reservations
        // could refuse), no cap at all, or any other reason: unknown.
        p.daily_cap_usd = Some(6.0);
        assert_eq!(pool.cap_resets_at(&p, &SkipReason::DailyCap, now), None);
        p.monthly_cap_usd = None;
        assert_eq!(pool.cap_resets_at(&p, &SkipReason::MonthlyCap, now), None);
        for r in [
            SkipReason::Disabled,
            SkipReason::BreakerOpen,
            SkipReason::NoKeys,
        ] {
            assert_eq!(pool.cap_resets_at(&p, &r, now), None, "{}", r.as_str());
        }
    }

    #[test]
    fn both_caps_reached_reset_at_the_later_boundary() {
        let (pool, clock, mut p) = pool();
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let now = at("2027-02-14T10:00:00Z");
        clock.set(now);
        p.daily_cap_usd = Some(5.0);
        p.monthly_cap_usd = Some(50.0);

        // Daily cap only: back at the next UTC midnight.
        spend(&pool, at("2027-02-03T09:00:00Z"), 40.0);
        spend(&pool, now, 5.0);
        assert_eq!(
            pool.cap_resets_at(&p, &SkipReason::DailyCap, now),
            Some(at("2027-02-15T00:00:00Z"))
        );
        assert_eq!(pool.cap_resets_at(&p, &SkipReason::MonthlyCap, now), None);

        // Both reached: midnight still leaves the monthly cap refusing, so
        // the daily skip names the 1st of next month too.
        spend(&pool, now, 5.0);
        for r in [SkipReason::DailyCap, SkipReason::MonthlyCap] {
            assert_eq!(
                pool.cap_resets_at(&p, &r, now),
                Some(at("2027-03-01T00:00:00Z")),
                "{}",
                r.as_str()
            );
        }
    }

    fn force_open_without_end(pool: &ApiProviderPool, id: &str, model: &str) {
        let mut g = pool.rt.lock();
        let b = g
            .entry(id.to_string())
            .or_default()
            .breakers
            .entry(model.to_string())
            .or_default();
        b.state = BreakerState::Open;
        b.open_until = None;
    }

    #[test]
    fn an_open_breaker_without_end_time_never_locks_forever() {
        let (pool, _, p) = pool();
        force_open_without_end(&pool, ID, "m");
        assert_eq!(pool.peek_available(&p, "m"), Ok(()));
        let probe = pool.admit(&p, "m", 0.0).expect("half-open probe admitted");
        assert!(probe.is_probe());
        assert_eq!(pool.breaker_state(ID, "m"), BreakerState::HalfOpen);
        let health = live_breaker(
            "m",
            &ModelBreaker {
                state: BreakerState::Open,
                open_until: None,
                ..Default::default()
            },
            pool.now(),
        );
        assert_eq!(health.breaker, BreakerState::HalfOpen);
    }

    #[test]
    fn breaker_open_until_reports_only_an_open_breaker_still_ahead() {
        let (pool, clock, p) = pool();
        assert_eq!(pool.breaker_open_until(ID, "m"), None, "no breaker");
        // Threshold 1, 30s cooldown: the first failure opens it.
        pool.record_failure(&p, "m");
        let until = pool.now() + Duration::seconds(30);
        assert_eq!(pool.breaker_open_until(ID, "m"), Some(until));
        assert_eq!(pool.breaker_open_until(ID, "other"), None, "per model");
        // Due: the next admission probes it, so no end time is reported.
        clock.advance(Duration::seconds(30));
        assert_eq!(pool.breaker_open_until(ID, "m"), None);
        let _probe = pool.admit(&p, "m", 0.0).expect("half-open probe");
        assert_eq!(pool.breaker_open_until(ID, "m"), None, "half-open");
        // An open breaker with no end time has none to report either.
        force_open_without_end(&pool, ID, "n");
        assert_eq!(pool.breaker_open_until(ID, "n"), None);
    }

    #[test]
    fn clearing_refusals_keeps_every_other_failure() {
        let (pool, clock, mut p) = pool();
        p.breaker.failure_threshold = 3;
        let refused = Refusal::NotPublic.to_string();
        let fail = |m: &str, whys: &[&str]| {
            for why in whys {
                pool.record_failed_send(&p, m, why);
            }
        };
        fail("refused", &[&refused, &refused, &refused]);
        fail("mixed", &["down", &refused, &refused]);
        fail("down", &["down", "down", "down"]);
        fail("late", &[&refused, &refused, "down"]);
        pool.trip_credit_breaker(&p, "credit", None);
        // A probe of an already open breaker, refused.
        fail("probed", &["down", "down", "down"]);
        clock.advance(Duration::seconds(p.breaker.cooldown_secs as i64));
        drop(pool.admit(&p, "probed", 0.0).unwrap());
        fail("probed", &[&refused]);
        assert_eq!(pool.breaker_state(ID, "probed"), BreakerState::Open);

        pool.clear_not_public(&p);
        for (m, want) in [
            ("refused", BreakerState::Closed),
            ("mixed", BreakerState::Closed),
            ("down", BreakerState::Open),
            ("late", BreakerState::Open),
            ("credit", BreakerState::Open),
            ("probed", BreakerState::HalfOpen),
        ] {
            assert_eq!(pool.breaker_state(ID, m), want, "{m}");
        }
        // `mixed` has one failure left of its three.
        fail("mixed", &["down"]);
        assert_eq!(pool.breaker_state(ID, "mixed"), BreakerState::Closed);
        fail("mixed", &["down"]);
        assert_eq!(pool.breaker_state(ID, "mixed"), BreakerState::Open);
        assert!(pool.admit(&p, "refused", 0.0).is_ok());
    }

    #[test]
    fn credit_breaker_clamps_hints_and_steps_its_backoff() {
        let (pool, _, p) = pool();
        let secs = |d: Duration| d.num_seconds();
        assert_eq!(
            secs(pool.trip_credit_breaker(&p, "m", Some(Duration::seconds(86_400)))),
            300
        );
        assert_eq!(
            secs(pool.trip_credit_breaker(&p, "m", Some(Duration::seconds(1)))),
            5
        );
        assert_eq!(
            secs(pool.trip_credit_breaker(&p, "m", Some(Duration::seconds(42)))),
            42
        );
        pool.record_success(ID, "m", None);
        let steps: Vec<i64> = (0..5)
            .map(|_| secs(pool.trip_credit_breaker(&p, "m", None)))
            .collect();
        assert_eq!(steps, vec![60, 120, 240, 300, 300]);
        // Only the failing model is open; its sibling is untouched.
        assert_eq!(pool.breaker_state(ID, "m"), BreakerState::Open);
        assert_eq!(pool.breaker_state(ID, "sibling"), BreakerState::Closed);
        assert!(pool.admit(&p, "sibling", 0.0).is_ok());
        assert_eq!(
            pool.admit(&p, "m", 0.0).unwrap_err(),
            SkipReason::BreakerOpen
        );
    }

    #[test]
    fn transient_strikes_never_lengthen_the_first_credit_cooldown() {
        let (pool, _, p) = pool();
        for _ in 0..3 {
            pool.record_failure(&p, "m");
        }
        assert_eq!(pool.trip_credit_breaker(&p, "m", None).num_seconds(), 60);
        assert_eq!(pool.trip_credit_breaker(&p, "m", None).num_seconds(), 120);
    }

    #[test]
    fn credit_breaker_recovers_through_a_single_probe() {
        let (pool, clock, p) = pool();
        pool.record_credit_warning(ID, CreditWarningKind::Exhausted, "m", "out", Some(402));
        let cd = pool.trip_credit_breaker(&p, "m", None);
        let sig = pool.credit_signal(ID, "m").expect("blocking");
        assert_eq!(sig.kind, CreditWarningKind::Exhausted);
        assert_eq!(sig.cooldown, Some(cd));
        clock.advance(cd);
        assert!(pool.credit_signal(ID, "m").is_none(), "cooldown over");
        let probe = pool.admit(&p, "m", 0.0).unwrap();
        assert!(probe.is_probe());
        assert_eq!(
            pool.admit(&p, "m", 0.0).unwrap_err(),
            SkipReason::BreakerOpen,
            "single-flight probe"
        );
        pool.record_success(ID, "m", None);
        drop(probe);
        assert_eq!(pool.breaker_state(ID, "m"), BreakerState::Closed);
        assert!(pool.credit_warning(ID).is_none());
    }

    #[test]
    fn two_exhausted_models_keep_their_own_warnings_and_recover_apart() {
        let (pool, clock, p) = pool();
        for (m, hint) in [("a", 30), ("b", 120)] {
            pool.record_credit_warning(ID, CreditWarningKind::Exhausted, m, "none", Some(402));
            pool.trip_credit_breaker(&p, m, Some(Duration::seconds(hint)));
        }
        let warnings = pool.credit_warnings(ID);
        assert_eq!(
            warnings
                .iter()
                .map(|w| w.model.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        let cd = |m: &str| pool.credit_signal(ID, m).and_then(|s| s.cooldown);
        assert_eq!(cd("a"), Some(Duration::seconds(30)));
        assert_eq!(cd("b"), Some(Duration::seconds(120)));

        clock.advance(Duration::seconds(31));
        assert!(cd("a").is_none());
        assert_eq!(cd("b"), Some(Duration::seconds(89)));
        let probe = pool.admit(&p, "a", 0.0).unwrap();
        pool.record_success(ID, "a", None);
        drop(probe);
        assert_eq!(pool.breaker_state(ID, "a"), BreakerState::Closed);
        assert_eq!(pool.breaker_state(ID, "b"), BreakerState::Open);
        let left: Vec<String> = pool
            .credit_warnings(ID)
            .into_iter()
            .map(|w| w.model)
            .collect();
        assert_eq!(left, vec!["b"]);
    }

    #[test]
    fn exhausted_clears_on_success_low_credit_on_ttl_or_key_change() {
        let (pool, clock, p) = pool();
        pool.record_credit_warning(ID, CreditWarningKind::Exhausted, "m", "none", None);
        pool.record_success(ID, "other", None);
        assert!(pool.credit_warning(ID).is_some(), "other model's success");
        pool.record_success(ID, "m", None);
        assert!(pool.credit_warning(ID).is_none());

        pool.record_credit_warning(ID, CreditWarningKind::LowCredit, "m", "low", Some(402));
        pool.record_success(ID, "m", None);
        let w = pool
            .credit_warning(ID)
            .expect("low credit survives success");
        assert_eq!(w.kind, CreditWarningKind::LowCredit);
        clock.advance(Duration::seconds(CREDIT_WARNING_TTL_SECS - 1));
        assert!(pool.credit_warning(ID).is_some());
        clock.advance(Duration::seconds(1));
        assert!(pool.credit_warning(ID).is_none(), "6h TTL");

        pool.record_credit_warning(ID, CreditWarningKind::LowCredit, "m", "low", None);
        pool.trip_credit_breaker(&p, "m", None);
        pool.clear_credit_state(ID);
        assert!(pool.credit_warning(ID).is_none());
        assert_eq!(pool.breaker_state(ID, "m"), BreakerState::Closed);
        // The credit backoff starts over after a key change.
        assert_eq!(pool.trip_credit_breaker(&p, "m", None).num_seconds(), 60);
    }

    #[test]
    fn the_summary_is_the_most_severe_warning() {
        let (pool, clock, _) = pool();
        pool.record_credit_warning(ID, CreditWarningKind::Exhausted, "a", "none", None);
        clock.advance(Duration::seconds(1));
        pool.record_credit_warning(ID, CreditWarningKind::LowCredit, "b", "low", None);
        let w = pool.credit_warning(ID).unwrap();
        assert_eq!(
            (w.kind, w.model.as_str()),
            (CreditWarningKind::Exhausted, "a")
        );
        assert_eq!(pool.credit_warnings(ID).len(), 2);
    }

    #[test]
    fn health_carries_the_warning_and_stays_available_on_low_credit() {
        let (pool, _, _) = pool();
        let cfg = RouterConfig::parse(
            r#"
            [[api_providers]]
            id = "usdc"
            dialect = "anthropic_messages"
            base_url = "http://127.0.0.1:9"
            "#,
        )
        .unwrap();
        pool.record_credit_warning(ID, CreditWarningKind::LowCredit, "m", "low", Some(402));
        let h = pool.status(&cfg).remove(0);
        assert!(h.available);
        let w = h.credit_warning.expect("warning in health");
        assert_eq!(w.kind, CreditWarningKind::LowCredit);
        let v = serde_json::to_value(&w).unwrap();
        assert_eq!(v["kind"], "low_credit");
        assert_eq!(v["upstream_status"], 402);
    }

    #[test]
    fn wildcard_breakers_are_capped_keeping_open_and_probing_ones() {
        // M7: names only a wildcard routes are client-chosen; their breakers
        // are bounded, closed idle ones going first (oldest first).
        let (pool, _clock, _) = pool();
        let cfg = RouterConfig::parse(&format!(
            r#"
            [[api_providers]]
            id = "{ID}"
            dialect = "openai_chat"
            base_url = "http://127.0.0.1:9/v1"

            [[models]]
            model = "routed-model"
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["{ID}"] }}

            [catalog]
            [[catalog.wildcards]]
            pattern = "*"
            [[catalog.wildcards.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["{ID}"] }}
            "#
        ))
        .unwrap();
        let t0 = pool.now();
        {
            let mut g = pool.rt.lock();
            let rt = g.entry(ID.to_string()).or_default();
            let mut put = |name: String, state: BreakerState, probe: bool, age: i64| {
                rt.breakers.insert(
                    name,
                    ModelBreaker {
                        state,
                        failures: 1,
                        open_until: (state == BreakerState::Open)
                            .then(|| t0 + Duration::seconds(600)),
                        probe_in_flight: probe,
                        touched_at: Some(t0 - Duration::seconds(age)),
                        ..ModelBreaker::default()
                    },
                );
            };
            for i in 0..600 {
                put(
                    format!("wild-closed-{i:03}"),
                    BreakerState::Closed,
                    false,
                    10_000 - i,
                );
            }
            for i in 0..20 {
                put(
                    format!("wild-open-{i:02}"),
                    BreakerState::Open,
                    false,
                    50_000,
                );
            }
            put("wild-probe".into(), BreakerState::HalfOpen, true, 90_000);
            put("routed-model".into(), BreakerState::Closed, false, 99_000);
        }
        let _ = pool.status_with(&cfg, &[]);
        let g = pool.rt.lock();
        let b = &g.get(ID).unwrap().breakers;
        let wild = b.keys().filter(|k| k.as_str() != "routed-model").count();
        assert_eq!(wild, MAX_WILDCARD_BREAKERS);
        assert!(
            b.contains_key("routed-model"),
            "routed breakers are never evicted"
        );
        assert!(
            b.contains_key("wild-probe"),
            "a probe in flight is never dropped"
        );
        assert!((0..20).all(|i| b.contains_key(&format!("wild-open-{i:02}"))));
        // 600 closed - (621 - 512) evicted = 491 kept: the newest ones.
        assert!(
            !b.contains_key("wild-closed-000"),
            "oldest closed goes first"
        );
        assert!(!b.contains_key("wild-closed-108"));
        assert!(b.contains_key("wild-closed-109"));
        assert!(b.contains_key("wild-closed-599"));
    }

    #[test]
    fn failures_never_grow_a_provider_past_the_hard_breaker_cap() {
        let (pool, _, p) = pool();
        let p = ApiProviderConfig {
            breaker: pill_router_core::config::BreakerConfig {
                failure_threshold: 100,
                cooldown_secs: 30,
            },
            ..p
        };
        for i in 0..(MAX_BREAKERS_PER_PROVIDER + 50) {
            pool.record_failure(&p, &format!("name-{i}"));
        }
        let g = pool.rt.lock();
        let n = g.get(ID).unwrap().breakers.len();
        assert_eq!(n, MAX_BREAKERS_PER_PROVIDER);
        assert!(
            g.get(ID)
                .unwrap()
                .breakers
                .contains_key(&format!("name-{}", MAX_BREAKERS_PER_PROVIDER + 49))
        );
    }

    #[test]
    fn credit_messages_are_sanitized() {
        let raw = "Insufficient\tcredit\u{0007}  for key sk-abcdef1234567890 Bearer abc.def api_key=xyz \
                   tok 0123456789abcdefABCDEF0123456789abcdef";
        let s = sanitize_credit_message(raw);
        assert!(!s.contains("sk-abc"), "{s}");
        assert!(!s.contains("abc.def"), "{s}");
        assert!(!s.contains("xyz"), "{s}");
        assert!(!s.contains("0123456789abcdef"), "{s}");
        assert!(!s.chars().any(char::is_control), "{s}");
        assert!(!s.contains("  "), "{s}");
        assert!(
            s.starts_with("Insufficient credit for key [redacted] Bearer [redacted]"),
            "{s}"
        );
        let s = sanitize_credit_message("Authorization: Bearer abc123def Token: xyz789 done");
        assert_eq!(s, "Authorization: Bearer [redacted] Token: [redacted] done");
        // Plain words stay readable.
        let plain = "Needs 1 more token for completion on the Basic plan credit";
        assert_eq!(sanitize_credit_message(plain), plain);
        let long = "é".repeat(1000);
        let cut = sanitize_credit_message(&long);
        assert_eq!(cut.chars().count(), CREDIT_WARNING_MAX_CHARS);
        let usdc = "Insufficient USDC credit for the request reservation: requires 1371669 micro-USDC, available 1151431";
        assert_eq!(sanitize_credit_message(usdc), usdc);
    }
}
