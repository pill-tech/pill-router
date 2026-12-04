//! The model pool router: turns `(model, session)` into an ordered failover plan.

use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;

use super::hints::HintBoard;
use super::lock::{LockKind, QuotaLockTable};
use super::session::{AffinityTable, SessionKey};
use super::{RoutingStrategy, TierTarget};
use crate::clock::SharedClock;
use crate::config::{AccountConfig, RouterConfig};
use crate::provider::SubscriptionProvider;
use crate::quota::{DISABLED, Eligibility, QuotaGraph};

/// Lock/affinity key for a subscription account.
pub fn account_key(id: &str) -> String {
    format!("acct:{id}")
}

/// Lock/affinity key for a custom API provider.
pub fn api_key(id: &str) -> String {
    format!("api:{id}")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub account_id: String,
    pub provider: SubscriptionProvider,
    /// Wait this long before using the candidate (short transient lock on a sticky account).
    pub wait_ms: Option<u64>,
    pub remaining_pct: f64,
    pub hint_weight: f64,
    pub reason: String,
}

impl Candidate {
    pub fn key(&self) -> String {
        account_key(&self.account_id)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum PlannedTierKind {
    Subscription {
        provider: SubscriptionProvider,
        candidates: Vec<Candidate>,
    },
    /// Ordering inside API pools is decided by the proxy's provider pool
    /// (breakers, spend caps, EWMA latency, cost).
    Api { providers: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedTier {
    /// Index of the tier in the model route (`None` for the leading affinity tier).
    pub tier_index: Option<usize>,
    pub strategy: RoutingStrategy,
    #[serde(flatten)]
    pub kind: PlannedTierKind,
    /// Targets excluded from this tier and why.
    pub skipped: Vec<(String, String)>,
}

impl PlannedTier {
    pub fn is_empty(&self) -> bool {
        match &self.kind {
            PlannedTierKind::Subscription { candidates, .. } => candidates.is_empty(),
            PlannedTierKind::Api { providers } => providers.is_empty(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "decision")]
pub enum AffinityDecision {
    /// No session signal.
    None,
    /// Session seen for the first time; it will be bound to whatever serves it.
    NewBinding,
    /// Sticky target is healthy and leads the plan.
    Hit { target: String },
    /// Sticky target is briefly locked: wait to keep its warm prompt cache.
    WaitThenUse { target: String, wait_ms: u64 },
    /// Sticky target cannot serve (hard quota, ineligible, long lock): fail over.
    Failover { from: String, reason: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutePlan {
    pub model: String,
    pub session: Option<String>,
    pub affinity: AffinityDecision,
    pub tiers: Vec<PlannedTier>,
    /// Stamp to pass back to `observe_success` for the monotonic lock guard.
    pub sent_at: DateTime<Utc>,
}

impl RoutePlan {
    /// Flattened failover chain of target keys, in order.
    pub fn chain(&self) -> Vec<String> {
        let mut out = Vec::new();
        for t in &self.tiers {
            match &t.kind {
                PlannedTierKind::Subscription { candidates, .. } => {
                    out.extend(candidates.iter().map(Candidate::key))
                }
                PlannedTierKind::Api { providers } => {
                    out.extend(providers.iter().map(|p| api_key(p)))
                }
            }
        }
        out
    }
}

#[derive(Debug, Error, Clone, PartialEq, Serialize, Deserialize)]
pub enum RouteError {
    #[error("unknown model `{0}`")]
    UnknownModel(String),
    #[error("no capacity for `{model}`: every tier is exhausted or ineligible")]
    NoCapacity {
        model: String,
        skipped: Vec<(String, String)>,
    },
}

/// Decrements the active-session counter when dropped.
pub struct SessionGuard {
    key: String,
    active: Arc<Mutex<HashMap<String, usize>>>,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut g = self.active.lock();
        if let Some(n) = g.get_mut(&self.key) {
            *n = n.saturating_sub(1);
        }
    }
}

struct Scored {
    cand: Candidate,
    elig: Eligibility,
    priority: i32,
    weight: u32,
    order: usize,
}

pub struct ModelPoolRouter {
    quotas: Arc<QuotaGraph>,
    locks: Arc<QuotaLockTable>,
    affinity: Arc<AffinityTable>,
    hints: Arc<HintBoard>,
    clock: SharedClock,
    active: Arc<Mutex<HashMap<String, usize>>>,
    latency_ms: Mutex<HashMap<String, f64>>,
    wrr: Mutex<HashMap<(String, usize), HashMap<String, i64>>>,
}

impl ModelPoolRouter {
    pub fn new(clock: SharedClock) -> Self {
        Self {
            quotas: Arc::new(QuotaGraph::new()),
            locks: Arc::new(QuotaLockTable::new()),
            affinity: Arc::new(AffinityTable::new()),
            hints: Arc::new(HintBoard::new()),
            clock,
            active: Arc::new(Mutex::new(HashMap::new())),
            latency_ms: Mutex::new(HashMap::new()),
            wrr: Mutex::new(HashMap::new()),
        }
    }

    pub fn quotas(&self) -> &Arc<QuotaGraph> {
        &self.quotas
    }
    pub fn locks(&self) -> &Arc<QuotaLockTable> {
        &self.locks
    }
    pub fn affinity(&self) -> &Arc<AffinityTable> {
        &self.affinity
    }
    pub fn hints(&self) -> &Arc<HintBoard> {
        &self.hints
    }
    pub fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    pub fn active_sessions(&self, key: &str) -> usize {
        self.active.lock().get(key).copied().unwrap_or(0)
    }

    /// Count an in-flight session on `key` until the guard drops.
    pub fn session_started(&self, key: &str) -> SessionGuard {
        *self.active.lock().entry(key.to_string()).or_insert(0) += 1;
        SessionGuard {
            key: key.to_string(),
            active: self.active.clone(),
        }
    }

    /// Feed a time-to-first-token sample (EWMA, alpha 0.2).
    pub fn record_latency(&self, key: &str, ttft_ms: f64) {
        let mut g = self.latency_ms.lock();
        let e = g.entry(key.to_string()).or_insert(ttft_ms);
        *e = 0.8 * *e + 0.2 * ttft_ms;
    }

    pub fn latency(&self, key: &str) -> Option<f64> {
        self.latency_ms.lock().get(key).copied()
    }

    pub fn bind(&self, model: &str, session: &SessionKey, target_key: &str) {
        self.affinity
            .bind(model, &session.value, target_key, self.clock.now());
    }

    /// Successful response for a request stamped `sent_at`.
    pub fn observe_success(&self, target_key: &str, sent_at: DateTime<Utc>) -> bool {
        self.locks.observe_success(target_key, sent_at)
    }

    /// Upstream rejection. `until` defaults to 30s (transient) or 1h (hard).
    pub fn observe_rejection(
        &self,
        target_key: &str,
        kind: LockKind,
        retry_after: Option<Duration>,
        until: Option<DateTime<Utc>>,
        reason: &str,
    ) {
        let now = self.clock.now();
        let until = until
            .or(retry_after.map(|d| now + d))
            .unwrap_or_else(|| match kind {
                LockKind::Transient => now + Duration::seconds(30),
                LockKind::Hard => now + Duration::hours(1),
            });
        self.locks
            .observe_rejection(target_key, kind, now, until, reason);
    }

    /// Build the failover plan for `model`.
    pub fn plan(
        &self,
        cfg: &RouterConfig,
        model: &str,
        session: Option<&SessionKey>,
    ) -> Result<RoutePlan, RouteError> {
        self.plan_inner(cfg, model, session, false)
    }

    /// Dry-run planning for observability (`route_test`, `models_list`,
    /// `quotas_summary`): never advances weighted round-robin cursors and never
    /// mutates or unbinds session affinity.
    pub fn plan_readonly(
        &self,
        cfg: &RouterConfig,
        model: &str,
        session: Option<&SessionKey>,
    ) -> Result<RoutePlan, RouteError> {
        self.plan_inner(cfg, model, session, true)
    }

    fn plan_inner(
        &self,
        cfg: &RouterConfig,
        model: &str,
        session: Option<&SessionKey>,
        readonly: bool,
    ) -> Result<RoutePlan, RouteError> {
        let route = cfg
            .route(model)
            .ok_or_else(|| RouteError::UnknownModel(model.to_string()))?;
        let canonical = route.model.clone();
        let now = self.clock.now();
        let mut tiers = Vec::with_capacity(route.tiers.len() + 1);
        // Transient-locked sticky candidates we may wait on.
        let mut transient: HashMap<String, (Candidate, u64)> = HashMap::new();
        // Why each sticky-able target was excluded.
        let mut excluded: HashMap<String, String> = HashMap::new();

        for (idx, tier) in route.tiers.iter().enumerate() {
            match &tier.target {
                TierTarget::SubscriptionPool {
                    provider, accounts, ..
                } => {
                    let members: Vec<&AccountConfig> = if accounts.is_empty() {
                        cfg.accounts
                            .iter()
                            .filter(|a| a.provider == *provider)
                            .collect()
                    } else {
                        accounts.iter().filter_map(|id| cfg.account(id)).collect()
                    };
                    let strategy = tier.strategy.resolve(Some(*provider));
                    let mut skipped = Vec::new();
                    let mut scored = Vec::new();
                    for (order, acct) in members.into_iter().enumerate() {
                        let key = account_key(&acct.id);
                        if !acct.enabled {
                            skipped.push((key.clone(), DISABLED.to_string()));
                            excluded.insert(key, DISABLED.to_string());
                            continue;
                        }
                        let elig = match self.quotas.get(&acct.id) {
                            Some(q) => q.eligibility(&canonical, now),
                            None => Eligibility {
                                eligible: true,
                                reason: None,
                                remaining_pct: 100.0,
                                five_hour_reset: None,
                                seven_day_reset: None,
                                family_reset: None,
                                exhausted_short_window_only: false,
                                buckets: Vec::new(),
                            },
                        };
                        if !elig.eligible {
                            let r = elig.reason.clone().unwrap_or_else(|| "INELIGIBLE".into());
                            skipped.push((key.clone(), r.clone()));
                            excluded.insert(key, r);
                            continue;
                        }
                        let hint_weight = self.hints.weight_for(&acct.id, now);
                        let cand = Candidate {
                            account_id: acct.id.clone(),
                            provider: *provider,
                            wait_ms: None,
                            remaining_pct: elig.remaining_pct,
                            hint_weight,
                            reason: String::new(),
                        };
                        if let Some(lock) = self.locks.get(&key, now) {
                            let r = format!("LOCKED:{:?}:{}", lock.kind, lock.reason);
                            if lock.kind == LockKind::Transient {
                                let wait = lock.remaining(now).num_milliseconds().max(0) as u64;
                                transient.insert(key.clone(), (cand, wait));
                            }
                            skipped.push((key.clone(), r.clone()));
                            excluded.insert(key, r);
                            continue;
                        }
                        scored.push(Scored {
                            cand,
                            elig,
                            priority: acct.priority,
                            weight: acct.weight,
                            order,
                        });
                    }
                    let candidates = self.order(&canonical, idx, strategy, scored, readonly);
                    tiers.push(PlannedTier {
                        tier_index: Some(idx),
                        strategy,
                        kind: PlannedTierKind::Subscription {
                            provider: *provider,
                            candidates,
                        },
                        skipped,
                    });
                }
                TierTarget::ApiProviderPool { providers } => {
                    let strategy = tier.strategy.resolve(None);
                    let mut skipped = Vec::new();
                    let mut ok = Vec::new();
                    for id in providers {
                        let key = api_key(id);
                        match cfg.api_provider(id) {
                            Some(p) if !p.enabled => {
                                skipped.push((key.clone(), DISABLED.into()));
                                excluded.insert(key, DISABLED.into());
                            }
                            Some(_) => {
                                if let Some(lock) = self.locks.get(&key, now) {
                                    let r = format!("LOCKED:{:?}:{}", lock.kind, lock.reason);
                                    skipped.push((key.clone(), r.clone()));
                                    excluded.insert(key, r);
                                } else {
                                    ok.push(id.clone());
                                }
                            }
                            None => skipped.push((key, "UNKNOWN".into())),
                        }
                    }
                    tiers.push(PlannedTier {
                        tier_index: Some(idx),
                        strategy,
                        kind: PlannedTierKind::Api { providers: ok },
                        skipped,
                    });
                }
            }
        }

        let mut affinity = AffinityDecision::None;
        if let Some(sess) = session {
            let ttl = Duration::seconds(cfg.affinity.session_ttl_secs as i64);
            let bound = if readonly {
                self.affinity.peek(&canonical, &sess.value, now, ttl)
            } else {
                self.affinity.get(&canonical, &sess.value, now, ttl)
            };
            match bound {
                None => affinity = AffinityDecision::NewBinding,
                Some(target) => {
                    affinity = self.apply_affinity(
                        &canonical,
                        &sess.value,
                        &target,
                        &mut tiers,
                        &transient,
                        &excluded,
                        cfg.affinity.short_lock_wait_ms,
                        readonly,
                    );
                }
            }
        }

        if tiers.iter().all(PlannedTier::is_empty) {
            let skipped = tiers.iter().flat_map(|t| t.skipped.clone()).collect();
            return Err(RouteError::NoCapacity {
                model: canonical,
                skipped,
            });
        }

        Ok(RoutePlan {
            model: canonical,
            session: session.map(|s| s.value.clone()),
            affinity,
            tiers,
            sent_at: now,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_affinity(
        &self,
        model: &str,
        session: &str,
        target: &str,
        tiers: &mut Vec<PlannedTier>,
        transient: &HashMap<String, (Candidate, u64)>,
        excluded: &HashMap<String, String>,
        short_lock_wait_ms: u64,
        readonly: bool,
    ) -> AffinityDecision {
        // Healthy sticky target: pull it out of its tier and lead with it.
        for t in tiers.iter_mut() {
            match &mut t.kind {
                PlannedTierKind::Subscription {
                    provider,
                    candidates,
                } => {
                    if let Some(pos) = candidates.iter().position(|c| c.key() == target) {
                        let mut c = candidates.remove(pos);
                        c.reason = format!("session affinity ({})", c.reason);
                        let lead = PlannedTier {
                            tier_index: None,
                            strategy: t.strategy,
                            kind: PlannedTierKind::Subscription {
                                provider: *provider,
                                candidates: vec![c],
                            },
                            skipped: Vec::new(),
                        };
                        tiers.insert(0, lead);
                        return AffinityDecision::Hit {
                            target: target.to_string(),
                        };
                    }
                }
                PlannedTierKind::Api { providers } => {
                    if let Some(pos) = providers.iter().position(|p| api_key(p) == target) {
                        let p = providers.remove(pos);
                        let lead = PlannedTier {
                            tier_index: None,
                            strategy: t.strategy,
                            kind: PlannedTierKind::Api { providers: vec![p] },
                            skipped: Vec::new(),
                        };
                        tiers.insert(0, lead);
                        return AffinityDecision::Hit {
                            target: target.to_string(),
                        };
                    }
                }
            }
        }
        // Briefly locked sticky account: wait to preserve the warm prompt cache.
        if let Some((cand, wait)) = transient.get(target) {
            if *wait <= short_lock_wait_ms {
                let mut c = cand.clone();
                c.wait_ms = Some(*wait);
                c.reason =
                    "session affinity: short transient lock, waiting to keep prompt cache".into();
                let provider = c.provider;
                tiers.insert(
                    0,
                    PlannedTier {
                        tier_index: None,
                        strategy: RoutingStrategy::StrictPriority,
                        kind: PlannedTierKind::Subscription {
                            provider,
                            candidates: vec![c],
                        },
                        skipped: Vec::new(),
                    },
                );
                return AffinityDecision::WaitThenUse {
                    target: target.to_string(),
                    wait_ms: *wait,
                };
            }
        }
        let reason = excluded
            .get(target)
            .cloned()
            .unwrap_or_else(|| "target no longer in route".to_string());
        if !readonly {
            self.affinity.unbind(model, session);
        }
        AffinityDecision::Failover {
            from: target.to_string(),
            reason,
        }
    }

    fn order(
        &self,
        model: &str,
        tier_idx: usize,
        strategy: RoutingStrategy,
        mut v: Vec<Scored>,
        readonly: bool,
    ) -> Vec<Candidate> {
        fn opt_asc(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> Ordering {
            match (a, b) {
                (Some(x), Some(y)) => x.cmp(&y),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            }
        }
        let rem_desc = |a: &Scored, b: &Scored| {
            b.elig
                .remaining_pct
                .partial_cmp(&a.elig.remaining_pct)
                .unwrap_or(Ordering::Equal)
        };
        let reason = match strategy {
            RoutingStrategy::Soonest7dReset => {
                v.sort_by(|a, b| {
                    opt_asc(a.elig.seven_day_reset, b.elig.seven_day_reset)
                        .then_with(|| rem_desc(a, b))
                        .then(a.order.cmp(&b.order))
                });
                "soonest 7d reset"
            }
            RoutingStrategy::Soonest5hReset => {
                v.sort_by(|a, b| {
                    opt_asc(a.elig.five_hour_reset, b.elig.five_hour_reset)
                        .then_with(|| rem_desc(a, b))
                        .then(a.order.cmp(&b.order))
                });
                "soonest 5h reset"
            }
            RoutingStrategy::FamilySoonestReset => {
                v.sort_by(|a, b| {
                    opt_asc(
                        a.elig.family_reset.or(a.elig.seven_day_reset),
                        b.elig.family_reset.or(b.elig.seven_day_reset),
                    )
                    .then_with(|| rem_desc(a, b))
                    .then(a.order.cmp(&b.order))
                });
                "soonest family reset"
            }
            RoutingStrategy::MostRemaining => {
                v.sort_by(|a, b| rem_desc(a, b).then(a.order.cmp(&b.order)));
                "most remaining"
            }
            RoutingStrategy::LeastActiveSessions => {
                v.sort_by(|a, b| {
                    self.active_sessions(&a.cand.key())
                        .cmp(&self.active_sessions(&b.cand.key()))
                        .then_with(|| rem_desc(a, b))
                        .then(a.order.cmp(&b.order))
                });
                "least active sessions"
            }
            RoutingStrategy::StrictPriority
            | RoutingStrategy::OptimalDefault
            | RoutingStrategy::LowestCost => {
                v.sort_by(|a, b| a.priority.cmp(&b.priority).then(a.order.cmp(&b.order)));
                "priority order"
            }
            RoutingStrategy::LowestLatencyEwma => {
                v.sort_by(|a, b| {
                    let la = self.latency(&a.cand.key()).unwrap_or(0.0);
                    let lb = self.latency(&b.cand.key()).unwrap_or(0.0);
                    la.partial_cmp(&lb)
                        .unwrap_or(Ordering::Equal)
                        .then(a.order.cmp(&b.order))
                });
                "lowest EWMA latency"
            }
            RoutingStrategy::WeightedLb => {
                if !v.is_empty() {
                    let items = v
                        .iter()
                        .map(|s| (s.cand.key(), s.weight))
                        .collect::<Vec<_>>();
                    let pick = if readonly {
                        self.peek_wrr(model, tier_idx, &items)
                    } else {
                        self.smooth_wrr(model, tier_idx, &items)
                    };
                    v.sort_by(|a, b| b.weight.cmp(&a.weight).then(a.order.cmp(&b.order)));
                    if let Some(pos) = v.iter().position(|s| s.cand.key() == pick) {
                        let s = v.remove(pos);
                        v.insert(0, s);
                    }
                }
                "weighted round robin"
            }
        };
        // Planner hints are soft: they reorder among eligible accounts only.
        v.sort_by(|a, b| {
            b.cand
                .hint_weight
                .partial_cmp(&a.cand.hint_weight)
                .unwrap_or(Ordering::Equal)
        });
        v.into_iter()
            .map(|s| {
                let mut c = s.cand;
                c.reason = if c.hint_weight > 0.0 {
                    format!("{reason}; planner hint")
                } else {
                    reason.to_string()
                };
                c
            })
            .collect()
    }

    /// The key `smooth_wrr` would pick next, without advancing the cursor.
    fn peek_wrr(&self, model: &str, tier_idx: usize, items: &[(String, u32)]) -> String {
        let g = self.wrr.lock();
        let state = g.get(&(model.to_string(), tier_idx));
        let mut best: Option<(&String, i64)> = None;
        for (k, w) in items {
            let cur = state.and_then(|s| s.get(k)).copied().unwrap_or(0) + *w as i64;
            if best.is_none_or(|(_, b)| cur > b) {
                best = Some((k, cur));
            }
        }
        best.map(|(k, _)| k.clone()).unwrap_or_default()
    }

    /// Nginx-style smooth weighted round robin. Returns the chosen key.
    fn smooth_wrr(&self, model: &str, tier_idx: usize, items: &[(String, u32)]) -> String {
        let mut g = self.wrr.lock();
        let state = g.entry((model.to_string(), tier_idx)).or_default();
        state.retain(|k, _| items.iter().any(|(ik, _)| ik == k));
        let total: i64 = items.iter().map(|(_, w)| *w as i64).sum();
        let mut best: Option<(&String, i64)> = None;
        for (k, w) in items {
            let cur = state.entry(k.clone()).or_insert(0);
            *cur += *w as i64;
            if best.is_none_or(|(_, b)| *cur > b) {
                best = Some((k, *cur));
            }
        }
        let chosen = best.map(|(k, _)| k.clone()).unwrap_or_default();
        if let Some(c) = state.get_mut(&chosen) {
            *c -= total;
        }
        chosen
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;
    use crate::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
    use crate::routing::session::SessionKeySource;
    use crate::routing::{RoutingHint, RoutingHintKind};

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn cfg() -> RouterConfig {
        RouterConfig::parse(
            r#"
            [[accounts]]
            id = "a"
            provider = "claude_code"
            [[accounts]]
            id = "b"
            provider = "claude_code"
            [[accounts]]
            id = "c"
            provider = "claude_code"
            weight = 3

            [[api_providers]]
            id = "api"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"

            [[models]]
            model = "claude-opus-5-5"
            aliases = ["opus"]
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code" }
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["api"] }
            "#,
        )
        .unwrap()
    }

    fn router() -> (ModelPoolRouter, ManualClock) {
        let clock = ManualClock::new(t0());
        let r = ModelPoolRouter::new(Arc::new(clock.clone()));
        for (id, used7, reset7_h) in [("a", 50.0, 100), ("b", 20.0, 10), ("c", 90.0, 50)] {
            let mut q = AccountQuota::new(id, SubscriptionProvider::ClaudeCode, t0());
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::new(BucketKind::FiveHour),
                10.0,
                Some(t0() + Duration::hours(3)),
            ));
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::new(BucketKind::SevenDay),
                used7,
                Some(t0() + Duration::hours(reset7_h)),
            ));
            r.quotas().upsert(q);
        }
        (r, clock)
    }

    fn sess(v: &str) -> SessionKey {
        SessionKey {
            value: v.into(),
            source: SessionKeySource::Header,
            field: "x-session-id".into(),
        }
    }

    #[test]
    fn soonest_7d_default_ordering_and_api_fallback() {
        let (r, _) = router();
        let plan = r.plan(&cfg(), "opus", None).unwrap();
        assert_eq!(plan.model, "claude-opus-5-5");
        assert_eq!(plan.chain(), vec!["acct:b", "acct:c", "acct:a", "api:api"]);
    }

    #[test]
    fn five_hour_exhaustion_spills_to_next_account() {
        let (r, _) = router();
        let mut q = r.quotas().get("b").unwrap();
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            100.0,
            Some(t0() + Duration::hours(2)),
        ));
        r.quotas().upsert(q);
        let plan = r.plan(&cfg(), "claude-opus-5-5", None).unwrap();
        assert_eq!(plan.chain()[0], "acct:c");
        assert!(
            plan.tiers[0]
                .skipped
                .iter()
                .any(|(k, why)| k == "acct:b" && why.starts_with("EXHAUSTED"))
        );
    }

    #[test]
    fn sticky_session_hit_leads_plan() {
        let (r, _) = router();
        let c = cfg();
        let s = sess("s1");
        r.bind("claude-opus-5-5", &s, "acct:a");
        let plan = r.plan(&c, "claude-opus-5-5", Some(&s)).unwrap();
        assert_eq!(
            plan.affinity,
            AffinityDecision::Hit {
                target: "acct:a".into()
            }
        );
        assert_eq!(plan.chain(), vec!["acct:a", "acct:b", "acct:c", "api:api"]);
    }

    #[test]
    fn short_transient_lock_waits_but_hard_lock_fails_over() {
        let (r, clock) = router();
        let c = cfg();
        let s = sess("s1");
        r.bind("claude-opus-5-5", &s, "acct:a");
        r.observe_rejection(
            "acct:a",
            LockKind::Transient,
            Some(Duration::seconds(3)),
            None,
            "overloaded",
        );
        let plan = r.plan(&c, "claude-opus-5-5", Some(&s)).unwrap();
        assert_eq!(
            plan.affinity,
            AffinityDecision::WaitThenUse {
                target: "acct:a".into(),
                wait_ms: 3000
            }
        );
        assert_eq!(plan.chain()[0], "acct:a");

        // a long transient lock exceeds the 8s wait budget: fail over
        clock.advance(Duration::seconds(1));
        r.observe_rejection(
            "acct:a",
            LockKind::Transient,
            Some(Duration::seconds(60)),
            None,
            "slow",
        );
        let plan = r.plan(&c, "claude-opus-5-5", Some(&s)).unwrap();
        assert!(matches!(plan.affinity, AffinityDecision::Failover { .. }));

        // hard quota lock: immediate failover, binding dropped
        r.bind("claude-opus-5-5", &s, "acct:b");
        r.observe_rejection("acct:b", LockKind::Hard, None, None, "429 quota");
        let plan = r.plan(&c, "claude-opus-5-5", Some(&s)).unwrap();
        assert!(
            matches!(plan.affinity, AffinityDecision::Failover { ref from, .. } if from == "acct:b")
        );
        assert!(!plan.chain().contains(&"acct:b".to_string()));
        assert!(
            r.affinity()
                .get("claude-opus-5-5", "s1", r.now(), Duration::hours(1))
                .is_none()
        );
    }

    #[test]
    fn monotonic_guard_through_router() {
        let (r, clock) = router();
        let c = cfg();
        let early = r.plan(&c, "claude-opus-5-5", None).unwrap();
        clock.advance(Duration::seconds(5));
        r.observe_rejection("acct:b", LockKind::Hard, None, None, "429");
        assert!(!r.observe_success("acct:b", early.sent_at));
        assert!(
            !r.plan(&c, "claude-opus-5-5", None)
                .unwrap()
                .chain()
                .contains(&"acct:b".to_string())
        );
        clock.advance(Duration::seconds(5));
        let later = r.now();
        assert!(r.observe_success("acct:b", later));
    }

    #[test]
    fn hints_boost_eligible_accounts() {
        let (r, _) = router();
        r.hints().publish(vec![RoutingHint {
            account_id: "a".into(),
            kind: RoutingHintKind::DrainForRestartCredit,
            weight: 1.0,
            expires_at: t0() + Duration::hours(1),
            reason: "drain".into(),
        }]);
        let plan = r.plan(&cfg(), "claude-opus-5-5", None).unwrap();
        assert_eq!(plan.chain()[0], "acct:a");
    }

    #[test]
    fn weighted_lb_and_least_active_and_most_remaining() {
        let (r, _) = router();
        let mut c = cfg();
        c.models[0].tiers[0].strategy = RoutingStrategy::WeightedLb;
        let mut firsts = HashMap::new();
        for _ in 0..50 {
            let p = r.plan(&c, "claude-opus-5-5", None).unwrap();
            *firsts.entry(p.chain()[0].clone()).or_insert(0) += 1;
        }
        assert_eq!(firsts["acct:c"], 30);
        assert_eq!(firsts["acct:a"], 10);

        c.models[0].tiers[0].strategy = RoutingStrategy::LeastActiveSessions;
        let _g1 = r.session_started("acct:a");
        let _g2 = r.session_started("acct:b");
        assert_eq!(
            r.plan(&c, "claude-opus-5-5", None).unwrap().chain()[0],
            "acct:c"
        );
        drop(_g2);
        assert_eq!(r.active_sessions("acct:b"), 0);

        c.models[0].tiers[0].strategy = RoutingStrategy::MostRemaining;
        assert_eq!(
            r.plan(&c, "claude-opus-5-5", None).unwrap().chain()[0],
            "acct:b"
        );
    }

    #[test]
    fn readonly_plan_never_advances_wrr_or_unbinds() {
        let (r, _) = router();
        let mut c = cfg();
        c.models[0].tiers[0].strategy = RoutingStrategy::WeightedLb;
        let first = r
            .plan_readonly(&c, "claude-opus-5-5", None)
            .unwrap()
            .chain()[0]
            .clone();
        for _ in 0..20 {
            assert_eq!(
                r.plan_readonly(&c, "claude-opus-5-5", None)
                    .unwrap()
                    .chain()[0],
                first
            );
        }
        // The live plan picks exactly what the dry run predicted.
        assert_eq!(
            r.plan(&c, "claude-opus-5-5", None).unwrap().chain()[0],
            first
        );

        // A hard-locked sticky target is reported as failover but stays bound.
        let s = sess("ro");
        r.bind("claude-opus-5-5", &s, "acct:b");
        r.observe_rejection("acct:b", LockKind::Hard, None, None, "429 quota");
        let p = r.plan_readonly(&c, "claude-opus-5-5", Some(&s)).unwrap();
        assert!(matches!(p.affinity, AffinityDecision::Failover { .. }));
        assert_eq!(
            r.affinity()
                .get("claude-opus-5-5", "ro", r.now(), Duration::hours(1))
                .as_deref(),
            Some("acct:b")
        );
    }

    #[test]
    fn no_capacity_and_unknown_model() {
        let (r, _) = router();
        assert!(matches!(
            r.plan(&cfg(), "nope", None),
            Err(RouteError::UnknownModel(_))
        ));
        for k in ["acct:a", "acct:b", "acct:c", "api:api"] {
            r.observe_rejection(k, LockKind::Hard, None, None, "x");
        }
        assert!(matches!(
            r.plan(&cfg(), "claude-opus-5-5", None),
            Err(RouteError::NoCapacity { .. })
        ));
    }
}
