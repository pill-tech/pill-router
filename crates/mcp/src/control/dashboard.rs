//! Dashboard reads: truthful pool capacity, route preview, "next up" per
//! model, usage time series and the detailed multi-horizon forecast.
//!
//! Everything here is read-only: route previews use read-only planning
//! (`route_test`), and nothing binds sessions, reserves breaker probes or
//! spends grants.

use chrono::{DateTime, Duration, DurationRound, Utc};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use pill_router_core::SubscriptionProvider;
use pill_router_core::config::{AccountConfig, RouterConfig};
use pill_router_core::provider::antigravity_family;
use pill_router_core::quota::{
    ANTIGRAVITY_CLAUDE_GPT, ANTIGRAVITY_GEMINI, AccountQuota, PLAN_NOT_INCLUDED,
    antigravity_lane_of, is_workspace_plan_tier, with_plan_exclusions,
};
use pill_router_core::routing::{
    HarnessRejection, LockKind, PlannedTierKind, RetryAt, TierTarget, account_key,
    earliest_poll_heal,
};
use pill_router_core::usage::{UsageRollup, UsageTotals, floor_hour};
use pill_router_planner::{
    AccountCapacity, AccountState, ApiProviderSpend, Calibration, FamilyShares, ForecastOptions,
    ModelLock, PlannerInput, PoolCapacitySnapshot, RunwaySummary, build_detailed_forecast,
    build_detailed_forecast_from_run, clamp_horizon_days, compute_capacity_with_demand,
    provider_name,
};

use pill_router_proxy::SkipReason;
use pill_router_proxy::canonical::is_plan_exclusion_reason;
use pill_router_proxy::engine::{admit_retry_at, skipped_retry_at};

use super::{ControlError, ControlPlane, PlanKey, arg, opt_arg};

/// Lead models listed in `next_up`.
pub const NEXT_UP_MODELS: usize = 6;
/// Alternates listed by a route preview after the next target.
pub const PREVIEW_ALTERNATES: usize = 3;
/// Series keys charted on their own; the rest fold into `other`.
pub const SERIES_TOP_KEYS: usize = 8;
/// Usage windows up to this many hours use hourly buckets, longer ones daily.
pub const HOURLY_SERIES_MAX_HOURS: i64 = 168;

/// A route preview skip of an API provider deliberately paused by a spend
/// cap of $0 (the portal's Paused tag): skipped for its spend cap, or still
/// under a router lock from before the pause. Either way it is not waiting
/// for spend to roll off or a lock to end, so it has no reset time. A
/// disabled provider is skipped as `DISABLED` before either, so Disabled
/// wins.
fn preview_paused(cfg: &RouterConfig, kind: &str, id: &str, code: &str) -> bool {
    let held =
        matches!(code, "DAILY_SPEND_CAP" | "MONTHLY_SPEND_CAP") || code.starts_with("LOCKED");
    kind == "api"
        && held
        && cfg
            .api_providers
            .iter()
            .find(|p| p.id == id)
            .is_some_and(|p| p.daily_cap_usd == Some(0.0) || p.monthly_cap_usd == Some(0.0))
}

/// Plain-English reason for a router or API-pool skip code.
pub fn plain_skip_reason(code: &str) -> &'static str {
    let upper = code.to_ascii_uppercase();
    let rest = upper.split_once(':').map(|(_, r)| r).unwrap_or("");
    match upper.split(':').next().unwrap_or("") {
        "DISABLED" => "Disabled",
        "RESTING" => "Resting",
        "NEEDS_SIGNIN" | "VALIDATION_REQUIRED" => "Needs sign-in",
        "LOCKED" => "Temporarily locked",
        "BREAKER_OPEN" => "Circuit open",
        "DAILY_SPEND_CAP" | "MONTHLY_SPEND_CAP" => "Spend cap reached",
        "NO_KEYS" => "No API key",
        "MODEL_UNSUPPORTED" | "PLAN_NOT_INCLUDED" => "Model not on this plan",
        "UNKNOWN" => "Not configured",
        "EXHAUSTED" => {
            if rest.starts_with("FIVE_HOUR") || rest.starts_with("FAMILY_FIVE_HOUR") {
                "5h window full"
            } else if rest.starts_with("SEVEN_DAY") || rest.starts_with("FAMILY_SEVEN_DAY") {
                "Weekly cap spent"
            } else if rest.starts_with("SCOPED_WEEKLY") {
                "Model weekly cap spent"
            } else if rest.starts_with("SPEND_CAP") {
                "Spend cap reached"
            } else {
                "Out of quota"
            }
        }
        // A plan without the model's family at all (a Workspace plan
        // without Claude + GPT), as the portal words it.
        "INELIGIBLE" if rest == "CLAUDE_GPT" => "Not eligible (Third-party models)",
        "INELIGIBLE" if rest == "GEMINI" || rest == "GEMINI_ARGON" => "Not eligible (Gemini)",
        _ if upper.starts_with("INELIGIBLE") => "Not available right now",
        _ => "Unavailable",
    }
}

/// [`plain_skip_reason`] of `account` (`None`: an API provider). Grok meters
/// some plans by the month, kept in the window other providers have for a
/// spend cap.
fn account_skip_reason(account: Option<&AccountConfig>, code: &str) -> &'static str {
    let grok = account.is_some_and(|a| a.provider == SubscriptionProvider::Grok);
    if grok && code.eq_ignore_ascii_case("EXHAUSTED:spend_cap") {
        "Monthly cap spent"
    } else {
        plain_skip_reason(code)
    }
}

/// `(kind, id)` of a target key (`acct:<id>` or `api:<id>`).
fn split_target(key: &str) -> (&'static str, &str) {
    if let Some(id) = key.strip_prefix("acct:") {
        ("subscription", id)
    } else if let Some(id) = key.strip_prefix("api:") {
        ("api", id)
    } else {
        ("other", key)
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn floor_day(t: DateTime<Utc>) -> DateTime<Utc> {
    t.duration_trunc(Duration::days(1)).unwrap_or(t)
}

fn api_name(cfg: &RouterConfig, id: &str) -> String {
    cfg.api_providers
        .iter()
        .find(|p| p.id == id)
        .map(|p| {
            if p.name.trim().is_empty() {
                p.id.clone()
            } else {
                p.name.clone()
            }
        })
        .unwrap_or_else(|| id.to_string())
}

fn account_label(cfg: &RouterConfig, id: &str) -> String {
    cfg.account(id)
        .map(|a| {
            if a.label.trim().is_empty() {
                a.id.clone()
            } else {
                a.label.clone()
            }
        })
        .unwrap_or_else(|| id.to_string())
}

fn totals_json(t: &UsageTotals) -> Value {
    json!({
        "requests": t.requests,
        "input_tokens": t.input_tokens,
        "output_tokens": t.output_tokens,
        "reasoning_tokens": t.reasoning_tokens,
        "cache_read_tokens": t.cache_read_tokens,
        "cache_write_tokens": t.cache_write_tokens,
        "api_equiv_usd": round2(t.api_equiv_usd),
        "actual_api_usd": round2(t.actual_api_usd),
        "saved_vs_api_usd": round2((t.api_equiv_usd - t.actual_api_usd).max(0.0)),
        "cache_hit_rate": t.cache_hit_rate(),
    })
}

/// Whether a model lock `reason` keeps the account off the model until its
/// plan or sign-in changes: a plan refusal ([`is_plan_exclusion_reason`]) or
/// a learned model exclusion ([`HarnessRejection::Excluded`]). A short
/// harness rejection or a limit is not one.
pub(crate) fn is_model_exclusion_lock(reason: &str) -> bool {
    is_plan_exclusion_reason(reason)
        || HarnessRejection::of_reason(reason) == Some(HarnessRejection::Excluded)
}

impl ControlPlane {
    /// Account-wide locks active now (account id -> end), without those of
    /// the accounts in `excluded` ([`PlannerInput::health_excluded`]):
    /// capacity shows these as excluded (their own count), not locked.
    pub(crate) fn active_account_locks(
        &self,
        excluded: &BTreeSet<String>,
    ) -> BTreeMap<String, DateTime<Utc>> {
        let cfg = self.config.current();
        let now = self.clock.now();
        cfg.accounts
            .iter()
            .filter(|a| !excluded.contains(&a.id))
            .filter_map(|a| {
                self.router
                    .locks()
                    .get(&account_key(&a.id), now)
                    .filter(|l| l.until > now)
                    .map(|l| (a.id.clone(), l.until))
            })
            .collect()
    }

    /// Hard (quota-exhausted) account-wide locks active now (account id ->
    /// end): what the planner's hourly simulation holds accounts back for.
    /// Transient overload locks last seconds, so they stay out of it.
    pub fn hard_account_locks(&self) -> BTreeMap<String, DateTime<Utc>> {
        self.hard_locks_and_heals(&[]).0
    }

    /// [`Self::hard_account_locks`], and for each Antigravity account among
    /// them whose lock the router lifts on a clean poll, as `quotas` reads it,
    /// the earliest time it can ([`PlannerInput::lock_heals`]).
    ///
    /// A broken account health excludes (enforced) is hard locked until its
    /// next re-check: the forecast and auto-consume never count it as
    /// available, so no poll brings it back sooner either.
    pub(crate) fn hard_locks_and_heals(
        &self,
        quotas: &[AccountQuota],
    ) -> (
        BTreeMap<String, DateTime<Utc>>,
        BTreeMap<String, DateTime<Utc>>,
    ) {
        let cfg = self.config.current();
        let now = self.clock.now();
        let (mut locks, mut heals) = (BTreeMap::new(), BTreeMap::new());
        for a in &cfg.accounts {
            let Some(lock) = self
                .router
                .locks()
                .get(&account_key(&a.id), now)
                .filter(|l| l.kind == LockKind::Hard && l.until > now)
            else {
                continue;
            };
            locks.insert(a.id.clone(), lock.until);
            if a.provider != SubscriptionProvider::Antigravity {
                continue;
            }
            // Read with the plan's exclusions, which every poll of the
            // account carries whether or not the last reading did.
            let quota = quotas.iter().find(|q| q.account_id == a.id).cloned();
            if let Some(q) = with_plan_exclusions(a, quota, now)
                && let Some(at) = earliest_poll_heal(a.provider, &lock, &q.buckets)
            {
                heals.insert(a.id.clone(), at);
            }
        }
        for (id, until) in self.health.excluded_until(now) {
            if let Some(at) = heals.get_mut(&id) {
                *at = (*at).max(until);
            }
            let e = locks.entry(id).or_insert(until);
            *e = (*e).max(until);
        }
        (locks, heals)
    }

    /// Hard locks on single models active now (account id -> canonical model
    /// -> lock), for the planner: an account locked on every model its
    /// provider is asked for serves none of that demand. A lock from a plan
    /// that does not include the model, or a learned model exclusion (the
    /// harness said this account cannot use it as signed in), is marked as
    /// such ([`is_model_exclusion_lock`]): neither ends on its own, so the
    /// planner never waits it out like an ordinary lock.
    pub(crate) fn hard_model_locks(&self) -> BTreeMap<String, BTreeMap<String, ModelLock>> {
        let cfg = self.config.current();
        let now = self.clock.now();
        cfg.accounts
            .iter()
            .filter_map(|a| {
                let prefix = format!("{}:", account_key(&a.id));
                let locks: BTreeMap<String, ModelLock> = self
                    .router
                    .locks()
                    .snapshot_prefix(&prefix, now)
                    .into_iter()
                    .filter(|(_, l)| l.kind == LockKind::Hard && l.until > now)
                    .filter_map(|(key, l)| {
                        let model = key.strip_prefix(&prefix)?.to_string();
                        (!model.is_empty()).then(|| {
                            let lock = ModelLock {
                                until: l.until,
                                plan_excluded: is_model_exclusion_lock(&l.reason),
                            };
                            (model, lock)
                        })
                    })
                    .collect();
                (!locks.is_empty()).then(|| (a.id.clone(), locks))
            })
            .collect()
    }

    /// `input` with the vault's sign-in state folded into the quota flags,
    /// so an account without a credential reads as needing sign-in.
    fn fold_signin(&self, input: &mut PlannerInput) -> Result<(), ControlError> {
        for a in &input.accounts {
            let rec = self.db.get_account(&a.id)?;
            let needs_signin = rec
                .as_ref()
                .is_none_or(|r| !r.has_credential || r.status == "needs_signin");
            let validation = rec
                .as_ref()
                .is_some_and(|r| r.status == "validation_required");
            if !needs_signin && !validation {
                continue;
            }
            match input.quotas.iter_mut().find(|q| q.account_id == a.id) {
                Some(q) => {
                    q.needs_signin |= needs_signin;
                    q.validation_required |= validation;
                }
                None => {
                    let mut q = AccountQuota::new(&a.id, a.provider, input.now);
                    q.needs_signin = needs_signin;
                    q.validation_required = validation;
                    input.quotas.push(q);
                }
            }
        }
        Ok(())
    }

    /// The shared pass's `input` with live readings over it, for the
    /// capacity snapshot and what reads it: quota readings, hard locks,
    /// routing priorities, account health and the clock as of now. An
    /// estimated Workspace Team seat keeps the pass's quota (its estimated
    /// windows). The plan's runway, calibration and demand stay the pass's.
    pub(crate) fn live_input(&self, input: &PlannerInput) -> PlannerInput {
        let mut live = input.clone();
        live.now = self.clock.now();
        for q in self.router.quotas().snapshot() {
            if live.is_estimated(&q.account_id) {
                continue;
            }
            match live
                .quotas
                .iter_mut()
                .find(|x| x.account_id == q.account_id)
            {
                Some(x) => *x = q,
                None => live.quotas.push(q),
            }
        }
        (live.active_locks, live.lock_heals) = self.hard_locks_and_heals(&live.quotas);
        live.active_model_locks = self.hard_model_locks();
        live.routing_priorities = self.router.priorities().snapshot();
        live.health_excluded = self.excluded_accounts(live.now);
        live
    }

    /// Each account's position in the router's current order for the first
    /// lead model whose route has a subscription tier for its provider. The
    /// router may still try one of `excluded`, which has no place in it.
    fn route_ranks(
        &self,
        cfg: &RouterConfig,
        lead: &[String],
        excluded: &BTreeSet<String>,
    ) -> BTreeMap<String, usize> {
        let mut ranks = BTreeMap::new();
        let mut done: Vec<SubscriptionProvider> = Vec::new();
        let mut wanted: Vec<SubscriptionProvider> = Vec::new();
        for a in &cfg.accounts {
            if !wanted.contains(&a.provider) {
                wanted.push(a.provider);
            }
        }
        let effective = self.router.effective_models(cfg);
        let mut seen: HashSet<&str> = HashSet::new();
        let models = lead
            .iter()
            .map(String::as_str)
            .chain(effective.iter().map(|r| r.route.model.as_str()))
            .filter(|m| seen.insert(*m));
        for model in models {
            if wanted.iter().all(|p| done.contains(p)) {
                break;
            }
            let Ok(plan) = self.router.plan_readonly(cfg, model, None) else {
                continue;
            };
            for t in &plan.tiers {
                if let PlannedTierKind::Subscription {
                    provider,
                    candidates,
                } = &t.kind
                {
                    if done.contains(provider) {
                        continue;
                    }
                    done.push(*provider);
                    let serving = candidates
                        .iter()
                        .filter(|c| !excluded.contains(&c.account_id));
                    for (i, c) in serving.enumerate() {
                        ranks.entry(c.account_id.clone()).or_insert(i);
                    }
                }
            }
        }
        ranks
    }

    /// Truthful capacity snapshot for `input` (as planned: `calibration`,
    /// `runway` and `family_demand` come from the same planner run).
    pub(crate) fn capacity_snapshot(
        &self,
        input: &PlannerInput,
        calibration: &Calibration,
        runway: &[RunwaySummary],
        family_demand: &FamilyShares,
        lead: &[String],
    ) -> Result<PoolCapacitySnapshot, ControlError> {
        let mut folded = input.clone();
        self.fold_signin(&mut folded)?;
        let cfg = self.config.current();
        let mut snap = compute_capacity_with_demand(
            &folded,
            calibration,
            runway,
            &self.active_account_locks(&input.health_excluded),
            &self.route_ranks(&cfg, lead, &input.health_excluded),
            &self.router.priorities().snapshot(),
            family_demand,
        );
        // A quota folded in only for its sign-in flags was never polled, nor
        // one holding nothing but estimated windows.
        for a in &mut snap.accounts {
            let polled = input.quotas.iter().any(|q| {
                q.account_id == a.account_id
                    && !(input.is_estimated(&q.account_id) && q.buckets.iter().all(|b| b.estimated))
            });
            if !polled {
                a.updated_at = None;
            }
        }
        Ok(snap)
    }

    /// The canonical name `model` routes under now (explicit, discovered or
    /// wildcard), if it routes at all.
    fn canonical_model(&self, cfg: &RouterConfig, model: &str) -> Option<String> {
        self.router.resolve_route(cfg, model).map(|r| r.route.model)
    }

    /// Canonical models in dashboard order: most requested in the last 24h,
    /// then effective order (explicit in config order, then discovered).
    /// Wildcard-routed models requested in the last 24h follow the listed
    /// ones they tie with.
    pub(crate) fn lead_models(&self, usage_24h: &[UsageRollup]) -> Vec<String> {
        let cfg = self.config.current();
        let mut requests: HashMap<String, u64> = HashMap::new();
        for r in usage_24h {
            let canonical = self
                .canonical_model(&cfg, &r.model)
                .unwrap_or_else(|| r.model.clone());
            *requests.entry(canonical).or_default() += r.requests;
        }
        let mut names: Vec<String> = self
            .router
            .effective_models(&cfg)
            .into_iter()
            .map(|r| r.route.model)
            .collect();
        // Wildcard (or since-dropped) names still routing, by name.
        let mut extra: Vec<&String> = requests
            .keys()
            .filter(|m| !names.contains(m) && self.router.resolve_route(&cfg, m).is_some())
            .collect();
        extra.sort();
        names.extend(extra.into_iter().cloned());
        let mut models: Vec<(usize, String, u64)> = names
            .into_iter()
            .enumerate()
            .map(|(i, m)| {
                let n = requests.get(&m).copied().unwrap_or(0);
                (i, m, n)
            })
            .collect();
        models.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
        models.into_iter().map(|(_, m, _)| m).collect()
    }

    /// One target of a route preview.
    fn target_view(&self, cfg: &RouterConfig, key: &str, capacity: &PoolCapacitySnapshot) -> Value {
        let (kind, id) = split_target(key);
        match kind {
            "subscription" => {
                let a = capacity.account(id);
                let mut v = json!({
                    "target": key,
                    "kind": kind,
                    "account_id": id,
                    "label": account_label(cfg, id),
                    "provider": cfg.account(id).map(|a| a.provider),
                    "state": a.map(|a| a.state),
                    "usable_now_pct": a.map(|a| a.usable_now_pct),
                    "week_left_pct": a.and_then(|a| a.week_left_pct),
                    "low": a.is_some_and(|a| a.low),
                });
                // Figures read from estimated windows say so (only then).
                if a.is_some_and(|a| a.quota_estimated) {
                    v["quota_estimated"] = json!(true);
                }
                v
            }
            _ => json!({
                "target": key,
                "kind": kind,
                "provider_id": id,
                "label": api_name(cfg, id),
            }),
        }
    }

    /// When the router would next admit a target it skipped: the router
    /// plan's own time (`skipped_retry`), so a lock on only this model, or
    /// several exhausted windows, read as the plan reads them, raised for a
    /// locked API to the end of an open breaker on its upstream model by the
    /// engine's own [`skipped_retry_at`], as the router's `Retry-After` is.
    /// `None` when the router knows no time (never, or unknown) or that time
    /// has passed.
    fn router_skip_resets_at(
        &self,
        cfg: &RouterConfig,
        report: &pill_router_proxy::RouteTestReport,
        key: &str,
    ) -> Option<DateTime<Utc>> {
        let at = report.skipped_retry.iter().find(|(k, _)| k == key)?.1;
        match skipped_retry_at(&self.proxy, cfg, &report.model, key, at) {
            RetryAt::At(t) if t > self.clock.now() => Some(t),
            _ => None,
        }
    }

    /// When the pool would next admit an API provider it skipped for an
    /// open breaker on the route's upstream model or a reached spend cap:
    /// the engine's own [`admit_retry_at`], the time behind the router's
    /// `Retry-After`. `None` when that time is unknown, never or has passed.
    fn pool_skip_resets_at(
        &self,
        cfg: &RouterConfig,
        model: &str,
        id: &str,
        code: &str,
    ) -> Option<DateTime<Utc>> {
        let reason = match code {
            "BREAKER_OPEN" => SkipReason::BreakerOpen,
            "DAILY_SPEND_CAP" => SkipReason::DailyCap,
            "MONTHLY_SPEND_CAP" => SkipReason::MonthlyCap,
            _ => return None,
        };
        let p = cfg.api_provider(id)?;
        match admit_retry_at(&self.proxy, p, p.upstream_model(model), &reason) {
            RetryAt::At(t) if t > self.clock.now() => Some(t),
            _ => None,
        }
    }

    /// Route preview built from a read-only route test plus live capacity.
    fn preview_value(
        &self,
        cfg: &RouterConfig,
        model: &str,
        session: Option<&str>,
        capacity: &PoolCapacitySnapshot,
        report: pill_router_proxy::RouteTestReport,
    ) -> Value {
        let mut skipped: Vec<Value> = Vec::new();
        let mut listed: HashSet<String> = HashSet::new();
        let mut push_skip = |key: String, code: &str, resets_at: Option<DateTime<Utc>>| {
            // A target skipped in more than one tier is listed once.
            if !listed.insert(key.clone()) {
                return;
            }
            let (kind, id) = split_target(&key);
            let paused = preview_paused(cfg, kind, id, code);
            let account = cfg.account(id).filter(|_| kind == "subscription");
            let label = if kind == "subscription" {
                account_label(cfg, id)
            } else {
                api_name(cfg, id)
            };
            skipped.push(json!({
                "target": key,
                "kind": kind,
                "id": id,
                "label": label,
                "reason": code,
                "plain_reason": if paused { "Paused" } else { account_skip_reason(account, code) },
                "resets_at": if paused { None } else { resets_at },
            }));
        };
        for (key, code) in &report.skipped {
            let resets_at = self.router_skip_resets_at(cfg, &report, key);
            push_skip(key.clone(), code, resets_at);
        }
        for tier in &report.api_tiers {
            for (id, code) in &tier.pool_skipped {
                let resets_at = self.pool_skip_resets_at(cfg, &report.model, id, code);
                push_skip(pill_router_core::routing::api_key(id), code, resets_at);
            }
        }
        let next = report
            .chain
            .first()
            .map(|k| self.target_view(cfg, k, capacity));
        let alternates: Vec<Value> = report
            .chain
            .iter()
            .skip(1)
            .take(PREVIEW_ALTERNATES)
            .map(|k| self.target_view(cfg, k, capacity))
            .collect();
        json!({
            "model": model,
            "resolved": report.model,
            "session": session,
            "ok": report.ok,
            "error": report.error,
            "next": next,
            "alternates": alternates,
            "fallback_count": report.chain.len().saturating_sub(1),
            "skipped": skipped,
        })
    }

    /// `route_preview`: which target serves `model` next, the alternates
    /// behind it, and why every other target is skipped, in plain English.
    pub async fn route_preview(&self, args: Value) -> Result<Value, ControlError> {
        let model: String = arg(&args, "model")?;
        let session: Option<String> = opt_arg(&args, "session")?;
        let cfg = self.config.current();
        if self.router.resolve_route(&cfg, &model).is_none() {
            return Err(ControlError::NotFound(format!("model `{model}`")));
        }
        // Calibration only: the preview needs no runway, so no planner pass.
        let input = self.calibrated_input(None)?;
        let (world, calibration) = pill_router_planner::build_world(&input);
        let usage = self
            .db
            .usage_since(self.clock.now() - Duration::hours(24))?;
        let lead = self.lead_models(&usage);
        let capacity = self.capacity_snapshot(
            &input,
            &calibration,
            &[],
            &world.demand.family_shares(),
            &lead,
        )?;
        let report = pill_router_proxy::route_test(&self.proxy, &model, session.as_deref()).await;
        Ok(self.preview_value(&cfg, &model, session.as_deref(), &capacity, report))
    }

    /// `next_up`: for up to [`NEXT_UP_MODELS`] lead models, the target that
    /// serves next and how many stand behind it.
    pub(crate) fn next_up(
        &self,
        lead: &[String],
        capacity: &PoolCapacitySnapshot,
        usage_24h: &[UsageRollup],
    ) -> Vec<Value> {
        let cfg = self.config.current();
        let mut requests: HashMap<String, u64> = HashMap::new();
        for r in usage_24h {
            if let Some(m) = self.canonical_model(&cfg, &r.model) {
                *requests.entry(m).or_default() += r.requests;
            }
        }
        lead.iter()
            .take(NEXT_UP_MODELS)
            .map(|model| {
                let report = pill_router_proxy::route_test_summary(&self.proxy, &cfg, model);
                let mut v = self.preview_value(&cfg, model, None, capacity, report);
                v["requests_24h"] = json!(requests.get(model).copied().unwrap_or(0));
                v
            })
            .collect()
    }

    /// Truthful per-model pooled capacity: members of the model's
    /// subscription tiers weighted by plan tier, each counting the share the
    /// model can draw now (0 when skipped).
    pub(crate) fn model_capacity(
        &self,
        cfg: &RouterConfig,
        model: &str,
        capacity: &PoolCapacitySnapshot,
    ) -> Value {
        let route = self.router.resolve_route(cfg, model).map(|r| r.route);
        let mut candidates: Vec<RouteMember<'_>> = Vec::new();
        if let Some(r) = &route {
            for t in &r.tiers {
                if let TierTarget::SubscriptionPool {
                    provider,
                    accounts,
                    harness_model,
                } = &t.target
                {
                    let lane = (*provider == SubscriptionProvider::Antigravity)
                        .then(|| antigravity_model_lane(harness_model.as_deref().unwrap_or(model)))
                        .flatten();
                    for a in capacity.accounts.iter().filter(|a| {
                        a.provider == *provider
                            && a.enabled
                            && (accounts.is_empty() || accounts.contains(&a.account_id))
                    }) {
                        if !candidates.iter().any(|(m, _)| m.account_id == a.account_id) {
                            candidates.push((a, lane));
                        }
                    }
                }
            }
        }
        let members = lane_members(&candidates);
        let mut remaining: HashMap<String, f64> = HashMap::new();
        let mut next: Option<String> = None;
        if let Ok(plan) = self.router.plan_readonly(cfg, model, None) {
            for t in &plan.tiers {
                if let PlannedTierKind::Subscription { candidates, .. } = &t.kind {
                    for c in candidates
                        .iter()
                        .filter(|c| !capacity.excludes(&c.account_id))
                    {
                        if next.is_none() {
                            next = Some(c.account_id.clone());
                        }
                        remaining
                            .entry(c.account_id.clone())
                            .or_insert(c.remaining_pct);
                    }
                }
            }
        }
        let share = pooled_share(&members, &remaining);
        let ready = members
            .iter()
            .filter(|(a, _)| {
                remaining.contains_key(&a.account_id) && a.state == AccountState::Ready
            })
            .count();
        // A resting or excluded account keeps its quota state, but it is not
        // waiting to come back: the end of its window does not bring it back.
        let waiting = members
            .iter()
            .filter(|(a, _)| {
                a.state == AccountState::Waiting5h && !a.routing_priority.is_rest() && !a.excluded
            })
            .count();
        let mut out = json!({
            "pooled_remaining_pct": (share.pooled * 10.0).round() / 10.0,
            "unmetered_accounts": share.unmetered,
            "quota_known": share.quota_known,
            "ready_accounts": ready,
            "waiting_accounts": waiting,
            "next_account_id": next,
            "next_account_label": next.as_deref().map(|id| account_label(cfg, id)),
        });
        // Only with estimated members, so a fleet without estimates reads
        // exactly as before.
        if share.estimated > 0 {
            out["quota_estimated"] = json!(true);
            out["estimated_accounts"] = json!(share.estimated);
        }
        out
    }

    /// `usage_series`: zero-filled hourly (up to 7 days) or daily buckets,
    /// grouped by target, model or provider (top 8 plus `other`).
    pub async fn usage_series(&self, args: Value) -> Result<Value, ControlError> {
        let hours: i64 = opt_arg::<i64>(&args, "hours")?.unwrap_or(168).clamp(1, 720);
        let group: String = opt_arg(&args, "group")?.unwrap_or_else(|| "target".into());
        if !matches!(group.as_str(), "target" | "model" | "provider") {
            return Err(ControlError::Invalid(format!(
                "argument `group`: expected `target`, `model` or `provider`, got `{group}`"
            )));
        }
        let cfg = self.config.current();
        let now = self.clock.now();
        let hourly = hours <= HOURLY_SERIES_MAX_HOURS;
        let (start, step, count) = if hourly {
            (
                floor_hour(now) - Duration::hours(hours - 1),
                Duration::hours(1),
                hours as usize,
            )
        } else {
            let days = (hours + 23) / 24;
            (
                floor_day(now) - Duration::days(days - 1),
                Duration::days(1),
                days as usize,
            )
        };
        let rows: Vec<UsageRollup> = self
            .db
            .usage_since(start)?
            .into_iter()
            .filter(|r| r.hour >= start && r.hour <= now)
            .collect();
        let key_of = |r: &UsageRollup| -> String {
            match group.as_str() {
                "model" => r.model.clone(),
                "provider" => match split_target(&r.target) {
                    ("subscription", id) => cfg
                        .account(id)
                        .map(|a| a.provider.as_str().to_string())
                        .unwrap_or_else(|| "unknown".into()),
                    ("api", _) => r.target.clone(),
                    _ => "unknown".into(),
                },
                _ => r.target.clone(),
            }
        };
        let label_of = |key: &str| -> String {
            if key == "other" {
                return "Other".into();
            }
            match group.as_str() {
                "model" => key.to_string(),
                "provider" if !key.starts_with("api:") => {
                    match serde_json::from_value::<SubscriptionProvider>(json!(key)) {
                        Ok(p) => provider_name(p).to_string(),
                        Err(_) => key.to_string(),
                    }
                }
                _ => match split_target(key) {
                    ("subscription", id) => account_label(&cfg, id),
                    ("api", id) => api_name(&cfg, id),
                    _ => key.to_string(),
                },
            }
        };
        // Rank keys over the whole window.
        let mut by_key: BTreeMap<String, UsageTotals> = BTreeMap::new();
        let mut overall = UsageTotals::default();
        for r in &rows {
            by_key.entry(key_of(r)).or_default().add_rollup(r);
            overall.add_rollup(r);
        }
        let mut ranked: Vec<(&String, &UsageTotals)> = by_key.iter().collect();
        ranked.sort_by(|a, b| {
            b.1.api_equiv_usd
                .partial_cmp(&a.1.api_equiv_usd)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(b.1.requests.cmp(&a.1.requests))
                .then(a.0.cmp(b.0))
        });
        let top: Vec<String> = ranked
            .iter()
            .take(SERIES_TOP_KEYS)
            .map(|(k, _)| (*k).clone())
            .collect();
        let has_other = ranked.len() > SERIES_TOP_KEYS;
        let mut keys = top.clone();
        if has_other {
            keys.push("other".into());
        }
        let bucket_of = |key: String| {
            if top.contains(&key) {
                key
            } else {
                "other".into()
            }
        };
        // Zero-filled buckets.
        let mut buckets: Vec<(UsageTotals, BTreeMap<String, UsageTotals>)> =
            vec![(UsageTotals::default(), BTreeMap::new()); count];
        for r in &rows {
            let idx = if hourly {
                (floor_hour(r.hour) - start).num_hours()
            } else {
                (floor_day(r.hour) - start).num_days()
            };
            let Some(b) = usize::try_from(idx).ok().and_then(|i| buckets.get_mut(i)) else {
                continue;
            };
            b.0.add_rollup(r);
            b.1.entry(bucket_of(key_of(r))).or_default().add_rollup(r);
        }
        let points: Vec<Value> = buckets
            .iter()
            .enumerate()
            .map(|(i, (t, per))| {
                let mut values = Map::new();
                for k in &keys {
                    let v = per.get(k).cloned().unwrap_or_default();
                    values.insert(
                        k.clone(),
                        json!({
                            "requests": v.requests,
                            "api_equiv_usd": round2(v.api_equiv_usd),
                            "actual_api_usd": round2(v.actual_api_usd),
                        }),
                    );
                }
                json!({
                    "t": start + step * i as i32,
                    "requests": t.requests,
                    "api_equiv_usd": round2(t.api_equiv_usd),
                    "actual_api_usd": round2(t.actual_api_usd),
                    "cache_hit_rate": t.cache_hit_rate(),
                    "values": values,
                })
            })
            .collect();
        let series_keys: Vec<Value> = keys
            .iter()
            .map(|k| {
                let t = if k == "other" {
                    let mut o = UsageTotals::default();
                    for (key, v) in &by_key {
                        if !top.contains(key) {
                            o.requests += v.requests;
                            o.api_equiv_usd += v.api_equiv_usd;
                            o.actual_api_usd += v.actual_api_usd;
                        }
                    }
                    o
                } else {
                    by_key.get(k).cloned().unwrap_or_default()
                };
                json!({
                    "key": k,
                    "label": label_of(k),
                    "requests": t.requests,
                    "api_equiv_usd": round2(t.api_equiv_usd),
                    "actual_api_usd": round2(t.actual_api_usd),
                })
            })
            .collect();
        Ok(json!({
            "hours": hours,
            "bucket_kind": if hourly { "hour" } else { "day" },
            "group": group,
            "start_at": start,
            "end_at": start + step * count as i32,
            "totals": totals_json(&overall),
            "series_keys": series_keys,
            "points": points,
        }))
    }

    /// Paid API providers with caps and spend, for the forecast: rolling
    /// 24h / 30d totals from `usage` (the planner input's last 30 days),
    /// plus the UTC day and month the caps are enforced on.
    pub(crate) fn api_provider_spend(
        &self,
        usage: &[UsageRollup],
        now: DateTime<Utc>,
    ) -> Vec<ApiProviderSpend> {
        let cfg = self.config.current();
        let day_ago = floor_hour(now - Duration::hours(24));
        let month_ago = floor_hour(now - Duration::days(30));
        cfg.api_providers
            .iter()
            .map(|p| {
                let key = pill_router_core::routing::api_key(&p.id);
                let (mut d, mut m) = (0.0, 0.0);
                for r in usage
                    .iter()
                    .filter(|r| r.target == key && r.hour >= month_ago)
                {
                    m += r.actual_api_usd;
                    if r.hour >= day_ago {
                        d += r.actual_api_usd;
                    }
                }
                ApiProviderSpend {
                    id: p.id.clone(),
                    name: api_name(&cfg, &p.id),
                    daily_cap_usd: p.daily_cap_usd,
                    monthly_cap_usd: p.monthly_cap_usd,
                    spent_24h_usd: round2(d),
                    spent_30d_usd: round2(m),
                    spent_today_usd: round2(self.proxy.pool.spend_today(&p.id)),
                    spent_month_usd: round2(self.proxy.pool.spend_month(&p.id)),
                }
            })
            .collect()
    }

    /// Detailed forecast for `quotas_forecast`. `what_if` carries the
    /// already validated what-if fields (demand multiplier, offline
    /// accounts, previewed grant); the rest of `ForecastOptions` is set here.
    ///
    /// Without a what-if the live plan is the shared pass
    /// ([`ControlPlane::cached_plan`]); a what-if runs its own pass on a
    /// fresh input.
    pub(crate) async fn detailed_forecast(
        &self,
        horizon_hours: Option<usize>,
        days: Option<u32>,
        provider: Option<SubscriptionProvider>,
        group: Option<String>,
        what_if: ForecastOptions,
    ) -> Result<Value, ControlError> {
        let mut opts = ForecastOptions {
            provider,
            group: group.filter(|g| !g.trim().is_empty()),
            ..what_if
        };
        let horizon = |input_days: u32| match horizon_hours {
            Some(h) => h.clamp(1, pill_router_planner::MAX_HORIZON_HOURS),
            None => input_days as usize * 24,
        };
        let f = if opts.what_if_active() {
            let mut input = self.view_input(days)?;
            input.horizon_hours = Some(horizon(input.config.horizon_days));
            opts.active_locks = self.active_account_locks(&input.health_excluded);
            let spend = self.api_provider_spend(&input.usage, input.now);
            build_detailed_forecast(&input, &spend, &opts)
        } else {
            // `planner_input` clamps a `days` override the same way.
            let configured = self.config.current().planner.horizon_days;
            let hours = horizon(clamp_horizon_days(days.unwrap_or(configured)));
            // The planner plans `hours` whatever `days` says (an explicit
            // horizon overrides it), so `days` stays out of the key: every
            // spelling of one horizon shares a pass, and the configured
            // horizon is the overview's pass.
            let explicit = PlanKey {
                view: true,
                days: None,
                horizon_hours: Some(hours),
            };
            let cached = if hours == clamp_horizon_days(configured) as usize * 24 {
                let view = self.cached_plan(PlanKey::VIEW).await?;
                // `horizon_days` may have changed since it was read above:
                // an explicit horizon is always honored.
                if view.run.world.hours == hours {
                    view
                } else {
                    self.cached_plan(explicit).await?
                }
            } else {
                self.cached_plan(explicit).await?
            };
            let t = std::time::Instant::now();
            let input = &cached.input;
            opts.active_locks = self.active_account_locks(&input.health_excluded);
            let spend = self.api_provider_spend(&input.usage, input.now);
            let f = build_detailed_forecast_from_run(input, &cached.run, &spend, &opts);
            tracing::debug!(
                target: "pill_router::timing",
                phase = "forecast",
                ms = super::planning::ms(t),
                "forecast built from the shared pass"
            );
            f
        };
        Ok(serde_json::to_value(f)?)
    }
}

/// A model's route member, with the Antigravity lane (`gemini`,
/// `claude_gpt`) of the model its tier serves: `None` for other providers
/// and for a model of no known family.
type RouteMember<'a> = (&'a AccountCapacity, Option<&'static str>);

/// The Antigravity lane `model` draws from.
fn antigravity_model_lane(model: &str) -> Option<&'static str> {
    antigravity_lane_of(&antigravity_family(model))
}

/// Whether Antigravity account `a`'s plan excludes third-party models: a
/// Workspace plan, or a summary marking that family [`PLAN_NOT_INCLUDED`].
fn excludes_third_party(a: &AccountCapacity) -> bool {
    is_workspace_plan_tier(&a.plan_tier)
        || a.families.iter().any(|f| {
            f.ineligible_reason.as_deref() == Some(PLAN_NOT_INCLUDED)
                && antigravity_lane_of(&f.family) == Some(ANTIGRAVITY_CLAUDE_GPT)
        })
}

/// `candidates` as the capacity lanes count them: on a third-party model an
/// account whose plan excludes third-party models is not a member at all
/// (it can never serve it without paying per use).
fn lane_members<'a>(candidates: &[RouteMember<'a>]) -> Vec<RouteMember<'a>> {
    candidates
        .iter()
        .copied()
        .filter(|(a, lane)| !(*lane == Some(ANTIGRAVITY_CLAUDE_GPT) && excludes_third_party(a)))
        .collect()
}

/// A model's pooled figures (see [`pooled_share`]).
#[derive(Debug, Clone, Copy, PartialEq)]
struct PoolShare {
    /// Tier-weighted share the metered members can draw now.
    pooled: f64,
    /// Members serving a Gemini model unmetered: polled, signed in, with no
    /// quota window, as `capacity.providers[].unmetered_accounts` counts them.
    unmetered: usize,
    /// False only when every member was left out of `pooled`.
    quota_known: bool,
    /// Members whose share is estimated (Workspace Team seats with
    /// estimated windows), counted in `pooled` at their estimated share.
    estimated: usize,
}

/// The tier-weighted share `members` can draw now (`remaining`, each
/// candidate's router share; only a ready account the router would pick
/// counts). An Antigravity account with no quota known (an unmetered
/// Workspace plan, or one not polled yet) has no share to pool, so it is
/// left out: it neither inflates a spent pool nor dilutes a full one, as in
/// the capacity lanes.
fn pooled_share(members: &[RouteMember<'_>], remaining: &HashMap<String, f64>) -> PoolShare {
    let left_out = |a: &AccountCapacity| {
        a.provider == SubscriptionProvider::Antigravity && !a.quota_known && !a.quota_estimated
    };
    let metered: Vec<&AccountCapacity> = members
        .iter()
        .map(|(a, _)| *a)
        .filter(|a| !left_out(a))
        .collect();
    let unmetered = members
        .iter()
        .filter(|(a, lane)| {
            *lane == Some(ANTIGRAVITY_GEMINI)
                && left_out(a)
                && a.updated_at.is_some()
                && a.state != AccountState::NeedsSignin
        })
        .count();
    let estimated = metered.iter().filter(|a| a.quota_estimated).count();
    // Known means measured: an all-estimated pool says so with `estimated`.
    let quota_known = members.is_empty() || metered.iter().any(|a| !a.quota_estimated);
    let weight: f64 = metered.iter().map(|a| a.tier_weight).sum();
    if weight <= 0.0 {
        return PoolShare {
            pooled: 0.0,
            unmetered,
            quota_known,
            estimated,
        };
    }
    let pooled = metered
        .iter()
        .map(|a| {
            // The router reads no quota for an estimated seat: its share is
            // the estimate's.
            let usable = match remaining.get(&a.account_id) {
                Some(_) if a.state == AccountState::Ready && a.quota_estimated => a.usable_now_pct,
                Some(r) if a.state == AccountState::Ready => *r,
                _ => 0.0,
            };
            a.tier_weight * usable.clamp(0.0, 100.0)
        })
        .sum::<f64>()
        / weight;
    PoolShare {
        pooled,
        unmetered,
        quota_known,
        estimated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_planner::FamilyCapacity;

    #[test]
    fn model_exclusion_locks_are_plan_exclusions_for_the_planner() {
        use pill_router_core::routing::{HARNESS_MODEL_EXCLUDED, HARNESS_MODEL_REJECTED};
        use pill_router_proxy::canonical::{
            MODEL_NOT_IN_ACCESSIBLE_CATALOG, plan_exclusion_reason,
        };
        assert!(is_model_exclusion_lock(HARNESS_MODEL_EXCLUDED));
        assert!(is_model_exclusion_lock(&plan_exclusion_reason(
            MODEL_NOT_IN_ACCESSIBLE_CATALOG
        )));
        // A short harness rejection, a limit or a missing model still ends.
        for other in [
            HARNESS_MODEL_REJECTED,
            "EXHAUSTED:seven_day",
            "upstream does not serve this model (model_not_found)",
            "",
        ] {
            assert!(!is_model_exclusion_lock(other), "{other}");
        }
    }

    fn member(id: &str, provider: &str, quota_known: bool, state: &str) -> AccountCapacity {
        serde_json::from_value(json!({
            "account_id": id, "label": id, "provider": provider, "plan_tier": "",
            "enabled": true, "tier_weight": 1.0, "calibrated": false,
            "calibration_source": "nominal", "quota_known": quota_known,
            "state": state, "low": false, "usable_now_pct": 0.0,
            "trapped_week_pct": 0.0, "unlock_adds_pct": 0.0,
            "scoped_caps": [], "families": [], "exhausted_scopes": []
        }))
        .unwrap()
    }

    fn polled() -> Option<DateTime<Utc>> {
        Some("2026-12-16T08:00:00Z".parse().unwrap())
    }

    /// A polled, ready, unmetered Workspace account (`ws-*`), with the
    /// third-party marker its summary carries.
    fn workspace(id: &str) -> AccountCapacity {
        let mut a = member(id, "antigravity", false, "ready");
        a.plan_tier = "ws-gemini-teams-premium-tier".into();
        a.updated_at = polled();
        a.families = vec![excluded_family("claude_gpt")];
        a
    }

    fn excluded_family(family: &str) -> FamilyCapacity {
        serde_json::from_value(json!({
            "family": family, "usable_now_pct": 0.0, "trapped_week_pct": 0.0,
            "eligible": false, "ineligible_reason": PLAN_NOT_INCLUDED
        }))
        .unwrap()
    }

    fn on_lane<'a>(accounts: &'a [AccountCapacity], lane: &'static str) -> Vec<RouteMember<'a>> {
        lane_members(&accounts.iter().map(|a| (a, Some(lane))).collect::<Vec<_>>())
    }

    #[test]
    fn model_lanes_follow_the_antigravity_family() {
        assert_eq!(
            antigravity_model_lane("claude-opus-5-5"),
            Some(ANTIGRAVITY_CLAUDE_GPT)
        );
        assert_eq!(
            antigravity_model_lane("gpt-6-astra"),
            Some(ANTIGRAVITY_CLAUDE_GPT)
        );
        assert_eq!(
            antigravity_model_lane("gemini-4-neon"),
            Some(ANTIGRAVITY_GEMINI)
        );
        assert_eq!(antigravity_model_lane("llama-4"), None);
    }

    #[test]
    fn pooled_share_leaves_unmetered_antigravity_accounts_out() {
        // Ten spent Ultra accounts and five unmetered Workspace accounts on a
        // Gemini model: the router gives the Workspace ones 100%.
        let mut accounts = Vec::new();
        let mut remaining = HashMap::new();
        for i in 0..10 {
            accounts.push(member(
                &format!("ultra-{i}"),
                "antigravity",
                true,
                "week_spent",
            ));
        }
        for i in 0..5 {
            let id = format!("ws-{i}");
            remaining.insert(id.clone(), 100.0);
            accounts.push(workspace(&id));
        }
        let share = pooled_share(&on_lane(&accounts, ANTIGRAVITY_GEMINI), &remaining);
        assert_eq!(
            share.pooled, 0.0,
            "never the 33.3% an unmetered plan made up"
        );
        assert_eq!(share.unmetered, 5);
        assert!(share.quota_known);

        // A full metered account is not diluted by them either.
        remaining.insert("ultra-0".into(), 100.0);
        accounts[0] = member("ultra-0", "antigravity", true, "ready");
        let share = pooled_share(&on_lane(&accounts, ANTIGRAVITY_GEMINI), &remaining);
        assert!((share.pooled - 10.0).abs() < 1e-9, "{share:?}");

        // Other providers pool as before, quota known or not.
        let cc = [member("cc", "claude_code", false, "ready")];
        let remaining = HashMap::from([("cc".to_string(), 70.0)]);
        let members: Vec<RouteMember<'_>> = cc.iter().map(|a| (a, None)).collect();
        assert_eq!(
            pooled_share(&members, &remaining),
            PoolShare {
                pooled: 70.0,
                unmetered: 0,
                quota_known: true,
                estimated: 0
            }
        );
    }

    #[test]
    fn pooled_share_counts_estimated_members_at_their_estimate() {
        // Two spent Ultra accounts and two estimated Team seats at 60%: the
        // seats pool at their estimate, never the router's made-up 100%.
        let mut accounts = vec![
            member("ultra-0", "antigravity", true, "week_spent"),
            member("ultra-1", "antigravity", true, "week_spent"),
        ];
        let mut remaining = HashMap::new();
        for i in 0..2 {
            let id = format!("ws-{i}");
            remaining.insert(id.clone(), 100.0);
            let mut a = workspace(&id);
            a.quota_estimated = true;
            a.usable_now_pct = 60.0;
            accounts.push(a);
        }
        let share = pooled_share(&on_lane(&accounts, ANTIGRAVITY_GEMINI), &remaining);
        assert!((share.pooled - 30.0).abs() < 1e-9, "{share:?}");
        assert_eq!(share.unmetered, 0);
        assert_eq!(share.estimated, 2);
        assert!(share.quota_known, "the Ultra accounts are measured");
        // Estimated alone: figures, but nothing measured.
        let share = pooled_share(&on_lane(&accounts[2..], ANTIGRAVITY_GEMINI), &remaining);
        assert!((share.pooled - 60.0).abs() < 1e-9, "{share:?}");
        assert!(!share.quota_known);
        assert_eq!(share.estimated, 2);
    }

    #[test]
    fn third_party_model_drops_plan_excluded_members() {
        // Today's fleet: 10 Ultra (3 full, 7 spent) and 5 accounts whose plan
        // excludes third-party models (4 `ws-*`, 1 marked by its summary).
        let mut accounts = Vec::new();
        let mut remaining = HashMap::new();
        for i in 0..10 {
            let id = format!("ultra-{i}");
            if i < 3 {
                remaining.insert(id.clone(), 100.0);
                accounts.push(member(&id, "antigravity", true, "ready"));
            } else {
                accounts.push(member(&id, "antigravity", true, "week_spent"));
            }
        }
        for i in 0..4 {
            accounts.push(workspace(&format!("ws-{i}")));
        }
        let mut marked = workspace("marked");
        marked.plan_tier = "g1-pro-tier".into();
        accounts.push(marked);

        let claude = on_lane(&accounts, ANTIGRAVITY_CLAUDE_GPT);
        assert_eq!(claude.len(), 10, "only the Ultra accounts serve Claude");
        let share = pooled_share(&claude, &remaining);
        assert_eq!(share.unmetered, 0, "no unmetered capacity behind Claude");
        assert!(share.quota_known);
        // The pooled figure is what it was: the excluded accounts were
        // never in its weight.
        assert!((share.pooled - 30.0).abs() < 1e-9, "{share:?}");

        // The same fleet on Gemini keeps all 15, five of them unmetered.
        let gemini = on_lane(&accounts, ANTIGRAVITY_GEMINI);
        assert_eq!(gemini.len(), 15);
        let share = pooled_share(&gemini, &remaining);
        assert_eq!(share.unmetered, 5);
        assert!((share.pooled - 30.0).abs() < 1e-9, "{share:?}");
    }

    #[test]
    fn third_party_model_on_an_all_workspace_route_is_known_empty() {
        let accounts: Vec<AccountCapacity> =
            (0..5).map(|i| workspace(&format!("ws-{i}"))).collect();
        let remaining = HashMap::new();
        let share = pooled_share(&on_lane(&accounts, ANTIGRAVITY_CLAUDE_GPT), &remaining);
        assert_eq!(
            share,
            PoolShare {
                pooled: 0.0,
                unmetered: 0,
                quota_known: true,
                estimated: 0
            },
            "no capacity is a known reading, not a missing one"
        );
    }

    #[test]
    fn only_polled_signed_in_gemini_members_count_as_unmetered() {
        let mut never = workspace("never");
        never.updated_at = None;
        let mut signin = workspace("signin");
        signin.state = AccountState::NeedsSignin;
        let accounts = [workspace("polled"), never, signin];
        let remaining = HashMap::new();
        let share = pooled_share(&on_lane(&accounts, ANTIGRAVITY_GEMINI), &remaining);
        assert_eq!(share.unmetered, 1, "{share:?}");
        // Every member was left out of the pooled figure.
        assert!(!share.quota_known);

        // A route of never-polled accounts has no unmetered one, and no
        // reading either.
        let mut never = member("new", "antigravity", false, "ready");
        never.plan_tier = "g1-ultra-tier".into();
        let accounts = [never];
        for lane in [ANTIGRAVITY_GEMINI, ANTIGRAVITY_CLAUDE_GPT] {
            let members = on_lane(&accounts, lane);
            assert_eq!(
                members.len(),
                1,
                "{lane}: a plan not known to exclude it stays"
            );
            let share = pooled_share(&members, &remaining);
            assert_eq!(share.unmetered, 0, "{lane}");
            assert!(!share.quota_known, "{lane}");
        }

        // A model of no known family counts none as unmetered.
        let accounts = [workspace("ws")];
        let members: Vec<RouteMember<'_>> = accounts.iter().map(|a| (a, None)).collect();
        assert_eq!(pooled_share(&members, &remaining).unmetered, 0);
    }

    #[test]
    fn plain_reasons_cover_router_and_pool_codes() {
        for (code, want) in [
            ("EXHAUSTED:five_hour", "5h window full"),
            ("EXHAUSTED:family_five_hour:gemini", "5h window full"),
            ("EXHAUSTED:seven_day", "Weekly cap spent"),
            ("EXHAUSTED:family_seven_day:claude_gpt", "Weekly cap spent"),
            ("EXHAUSTED:scoped_weekly:opus", "Model weekly cap spent"),
            ("EXHAUSTED:spend_cap", "Spend cap reached"),
            ("NEEDS_SIGNIN", "Needs sign-in"),
            ("VALIDATION_REQUIRED", "Needs sign-in"),
            ("LOCKED:Hard:usage limit", "Temporarily locked"),
            ("LOCKED:Transient:overloaded", "Temporarily locked"),
            ("DISABLED", "Disabled"),
            ("RESTING", "Resting"),
            ("BREAKER_OPEN", "Circuit open"),
            ("DAILY_SPEND_CAP", "Spend cap reached"),
            ("MONTHLY_SPEND_CAP", "Spend cap reached"),
            ("NO_KEYS", "No API key"),
            ("MODEL_UNSUPPORTED:not on plan", "Model not on this plan"),
            ("INELIGIBLE:five_hour", "Not available right now"),
            ("INELIGIBLE:claude_gpt", "Not eligible (Third-party models)"),
            ("PLAN_NOT_INCLUDED", "Model not on this plan"),
            ("INELIGIBLE:gemini", "Not eligible (Gemini)"),
            ("INELIGIBLE:gemini_argon", "Not eligible (Gemini)"),
            ("PLAN_BLOCKED", "Unavailable"),
        ] {
            assert_eq!(plain_skip_reason(code), want, "{code}");
        }
    }

    #[test]
    fn a_spent_grok_month_is_not_called_a_spend_cap() {
        let account = |provider: &str| -> AccountConfig {
            serde_json::from_value(json!({"id": "a", "provider": provider})).unwrap()
        };
        let (grok, codex) = (account("grok"), account("codex"));
        let code = "EXHAUSTED:spend_cap";
        assert_eq!(account_skip_reason(Some(&grok), code), "Monthly cap spent");
        assert_eq!(account_skip_reason(Some(&codex), code), "Spend cap reached");
        assert_eq!(
            account_skip_reason(None, "MONTHLY_SPEND_CAP"),
            "Spend cap reached"
        );
        for other in ["EXHAUSTED:seven_day", "RESTING"] {
            assert_eq!(
                account_skip_reason(Some(&grok), other),
                plain_skip_reason(other)
            );
        }
    }

    #[test]
    fn a_zero_cap_api_reads_paused_under_its_cap_or_a_lock_and_disabled_wins() {
        let provider = |id: &str, daily: Option<f64>, monthly: Option<f64>| {
            serde_json::from_value(json!({
                "id": id, "dialect": "openai_chat", "base_url": "http://127.0.0.1:9",
                "daily_cap_usd": daily, "monthly_cap_usd": monthly,
            }))
            .unwrap()
        };
        let cfg = RouterConfig {
            api_providers: vec![
                provider("zero-day", Some(0.0), None),
                provider("zero-month", Some(5.0), Some(0.0)),
                provider("five", Some(5.0), Some(50.0)),
                provider("uncapped", None, None),
            ],
            ..Default::default()
        };
        for (kind, id, code, want) in [
            // A $0 cap: paused whichever cap tripped...
            ("api", "zero-day", "DAILY_SPEND_CAP", true),
            ("api", "zero-month", "DAILY_SPEND_CAP", true),
            ("api", "zero-month", "MONTHLY_SPEND_CAP", true),
            // ...and still paused under a lock from before the pause.
            ("api", "zero-day", "LOCKED:Hard:usage limit", true),
            ("api", "zero-month", "LOCKED:Transient:overloaded", true),
            // Disabled wins over the pause.
            ("api", "zero-day", "DISABLED", false),
            ("api", "zero-month", "DISABLED", false),
            // Other reasons, non-zero caps, unknown ids and accounts are not
            // paused.
            ("api", "zero-day", "BREAKER_OPEN", false),
            ("api", "zero-day", "UNKNOWN", false),
            ("api", "five", "DAILY_SPEND_CAP", false),
            ("api", "five", "LOCKED:Hard:usage limit", false),
            ("api", "uncapped", "LOCKED:Transient:overloaded", false),
            ("api", "gone", "DAILY_SPEND_CAP", false),
            ("subscription", "zero-day", "LOCKED:Hard:usage limit", false),
        ] {
            assert_eq!(
                preview_paused(&cfg, kind, id, code),
                want,
                "{kind}:{id} {code}"
            );
        }
    }

    #[test]
    fn target_keys_split() {
        assert_eq!(split_target("acct:cc-1"), ("subscription", "cc-1"));
        assert_eq!(split_target("api:mock"), ("api", "mock"));
        assert_eq!(split_target("x"), ("other", "x"));
    }
}
