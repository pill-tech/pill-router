//! Custom API provider pool: key rotation, circuit breakers, EWMA latency,
//! spend caps and load-balancing strategies.

use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use parking_lot::Mutex;
use pill_router_core::config::ApiProviderConfig;
use pill_router_core::routing::{RoutingStrategy, api_key};
use pill_router_core::{Database, RouterConfig, SecretString, SharedClock, Vault};
use serde::Serialize;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakerState {
    Closed,
    Open,
    HalfOpen,
}

#[derive(Debug, Clone)]
struct Breaker {
    state: BreakerState,
    failures: u32,
    open_until: Option<DateTime<Utc>>,
    probe_in_flight: bool,
}

impl Default for Breaker {
    fn default() -> Self {
        Self {
            state: BreakerState::Closed,
            failures: 0,
            open_until: None,
            probe_in_flight: false,
        }
    }
}

#[derive(Debug, Default)]
struct Runtime {
    breaker: Breaker,
    ewma_ttft_ms: Option<f64>,
    in_flight: usize,
    key_cursor: usize,
    /// USD reserved by in-flight requests against the spend caps.
    reserved_usd: f64,
    /// Number of live reservations (resets float drift to exactly 0).
    reservations: usize,
    /// Probe generation: a stale admission never releases a newer probe.
    probe_gen: u64,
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
}

/// Health snapshot. Never contains key material.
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
    probe_gen: Option<u64>,
    reserved_usd: f64,
    counted: bool,
    inner: Arc<Mutex<HashMap<String, Runtime>>>,
}

impl Admission {
    /// Whether this admission holds the half-open probe.
    pub fn is_probe(&self) -> bool {
        self.probe_gen.is_some()
    }

    pub fn reserved_usd(&self) -> f64 {
        self.reserved_usd
    }
}

impl std::fmt::Debug for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Admission")
            .field("id", &self.id)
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
            if let Some(g) = self.probe_gen {
                if rt.breaker.state == BreakerState::HalfOpen
                    && rt.breaker.probe_in_flight
                    && rt.probe_gen == g
                {
                    rt.breaker.probe_in_flight = false;
                }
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

    /// Whether the provider may take a request now. Moves an expired open
    /// breaker to half-open and reserves its single probe (released when the
    /// returned [`Admission`] drops without a verdict).
    pub fn check_available(&self, p: &ApiProviderConfig) -> Result<Admission, SkipReason> {
        self.admit(p, 0.0)
    }

    /// Atomically admit a request expected to cost about `estimate_usd`: the
    /// estimate is reserved against the daily and monthly caps together with
    /// every other in-flight reservation, so concurrent requests cannot all
    /// pass a nearly exhausted cap (see `over_cap`). The reservation is released when the
    /// [`Admission`] drops (by then the actual cost has been recorded).
    pub fn admit(&self, p: &ApiProviderConfig, estimate_usd: f64) -> Result<Admission, SkipReason> {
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
        let probe = match rt.breaker.state {
            BreakerState::Closed => false,
            BreakerState::Open => {
                if rt.breaker.open_until.is_some_and(|u| now >= u) {
                    rt.breaker.state = BreakerState::HalfOpen;
                    true
                } else {
                    return Err(SkipReason::BreakerOpen);
                }
            }
            BreakerState::HalfOpen => {
                if rt.breaker.probe_in_flight {
                    return Err(SkipReason::BreakerOpen);
                }
                true
            }
        };
        let probe_gen = if probe {
            rt.breaker.probe_in_flight = true;
            rt.probe_gen = rt.probe_gen.wrapping_add(1);
            Some(rt.probe_gen)
        } else {
            None
        };
        let counted = estimate > 0.0;
        if counted {
            rt.reserved_usd += estimate;
            rt.reservations += 1;
        }
        Ok(Admission {
            id: p.id.clone(),
            probe_gen,
            reserved_usd: estimate,
            counted,
            inner: self.rt.clone(),
        })
    }

    /// USD currently reserved by in-flight requests.
    pub fn reserved_usd(&self, id: &str) -> f64 {
        self.rt
            .lock()
            .get(id)
            .map(|r| r.reserved_usd)
            .unwrap_or(0.0)
    }

    /// Non-mutating availability (for health/route-test views).
    pub fn peek_available(&self, p: &ApiProviderConfig) -> Result<(), SkipReason> {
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
        let now = self.now();
        let g = self.rt.lock();
        if let Some(rt) = g.get(&p.id) {
            match rt.breaker.state {
                BreakerState::Open if rt.breaker.open_until.is_none_or(|u| now < u) => {
                    return Err(SkipReason::BreakerOpen);
                }
                BreakerState::HalfOpen if rt.breaker.probe_in_flight => {
                    return Err(SkipReason::BreakerOpen);
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn record_success(&self, id: &str, ttft_ms: Option<f64>) {
        let mut g = self.rt.lock();
        let rt = g.entry(id.to_string()).or_default();
        rt.breaker = Breaker::default();
        if let Some(ms) = ttft_ms {
            rt.ewma_ttft_ms = Some(match rt.ewma_ttft_ms {
                Some(e) => 0.8 * e + 0.2 * ms,
                None => ms,
            });
        }
    }

    /// Count a failure. Opens the breaker at the threshold (or immediately when a half-open probe fails).
    pub fn record_failure(&self, p: &ApiProviderConfig) {
        let now = self.now();
        let mut g = self.rt.lock();
        let rt = g.entry(p.id.clone()).or_default();
        rt.breaker.failures += 1;
        let threshold = p.breaker.failure_threshold.max(1);
        if rt.breaker.state == BreakerState::HalfOpen || rt.breaker.failures >= threshold {
            rt.breaker.state = BreakerState::Open;
            rt.breaker.open_until = Some(now + Duration::seconds(p.breaker.cooldown_secs as i64));
            rt.breaker.probe_in_flight = false;
        }
    }

    /// Release a half-open probe that ended without a verdict (e.g. client error).
    pub fn release_probe(&self, id: &str) {
        if let Some(rt) = self.rt.lock().get_mut(id) {
            rt.breaker.probe_in_flight = false;
        }
    }

    pub fn breaker_state(&self, id: &str) -> BreakerState {
        self.rt
            .lock()
            .get(id)
            .map(|r| r.breaker.state)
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

    pub fn status(&self, cfg: &RouterConfig) -> Vec<ProviderHealth> {
        cfg.api_providers
            .iter()
            .map(|p| {
                let (breaker, open_until, failures, ewma, in_flight) = {
                    let g = self.rt.lock();
                    match g.get(&p.id) {
                        Some(rt) => (
                            rt.breaker.state,
                            rt.breaker.open_until,
                            rt.breaker.failures,
                            rt.ewma_ttft_ms,
                            rt.in_flight,
                        ),
                        None => (BreakerState::Closed, None, 0, None, 0),
                    }
                };
                let keys = self.db.list_api_provider_keys(&p.id).unwrap_or_default();
                let avail = self.peek_available(p);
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
                }
            })
            .collect()
    }
}
