//! Planner inputs and plain-English outputs.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use pill_router_core::config::{AccountConfig, PlannerConfig};
use pill_router_core::grants::{BankedGrant, EffectiveConsume, ResetPolicyConfig};
use pill_router_core::provider::{ModelFamily, SubscriptionProvider};
use pill_router_core::quota::{
    ANTIGRAVITY_GEMINI, AccountQuota, BucketKind, antigravity_lane_of, is_plan_not_included,
};
use pill_router_core::routing::{RoutingHint, RoutingPriority};
use pill_router_core::team_estimate::TeamEstimates;
use pill_router_core::usage::UsageRollup;

use crate::calibration::{CalibrationSample, TierCalibration};
use crate::demand::StreamClassifier;

/// Everything the planner needs. `plan()` never reads the wall clock.
#[derive(Debug, Clone)]
pub struct PlannerInput {
    pub now: DateTime<Utc>,
    pub accounts: Vec<AccountConfig>,
    pub quotas: Vec<AccountQuota>,
    pub grants: Vec<BankedGrant>,
    /// Hourly rollups covering at least the last 7 days.
    pub usage: Vec<UsageRollup>,
    pub policy: ResetPolicyConfig,
    pub config: PlannerConfig,
    /// Historical calibration samples (current-window samples are derived automatically).
    pub calibration_samples: Vec<CalibrationSample>,
    /// Whether demand subscriptions cannot serve spills onto a paid API tier.
    /// The default for providers missing from `api_fallback_by_provider`.
    pub api_fallback_available: bool,
    /// Per provider: whether its routes fall back to a paid API tier once
    /// its subscriptions run out. Providers missing here use
    /// `api_fallback_available`.
    pub api_fallback_by_provider: BTreeMap<SubscriptionProvider, bool>,
    /// Hard (quota-exhausted) account-wide locks active now (account id ->
    /// end). A locked account serves nothing in the hourly simulation until
    /// its lock ends (or is expected to, see `lock_heals`), whatever its last
    /// quota reading. Transient overload locks (seconds long) never belong
    /// here.
    pub active_locks: BTreeMap<String, DateTime<Utc>>,
    /// Antigravity seats whose lock in `active_locks` the router lifts
    /// itself on a clean quota poll (account id -> the earliest time it can).
    /// The simulation and capacity expect such a lock to end once the seat's
    /// full windows have refreshed
    /// ([`crate::lock_heals::expected_lock_ends`]); `active_locks` keeps its
    /// own end, which is what holds after a reset are judged by.
    pub lock_heals: BTreeMap<String, DateTime<Utc>>,
    /// Hard locks on single models active now (account id -> canonical
    /// model -> lock). An account locked on every model its provider is
    /// asked for serves that provider's demand no sooner than those locks
    /// end, and never while its plan excludes them all; one that can still
    /// serve a demanded model is left as it is.
    pub active_model_locks: BTreeMap<String, BTreeMap<String, ModelLock>>,
    /// Exact simulated horizon in hours (clamped to `1..=720`). `None` uses
    /// `config.horizon_days * 24`.
    pub horizon_hours: Option<usize>,
    /// The operator's routing priorities (account id -> priority; absent =
    /// normal). A resting account serves nothing in the simulation, gets no
    /// grant schedule and no routing hint.
    pub routing_priorities: BTreeMap<String, RoutingPriority>,
    /// Accounts account health excludes (broken, enforced), and Grok accounts
    /// whose direct connection to xAI cannot be used (a sign-in file the
    /// router cannot use, a CLI version xAI refuses). The simulation
    /// treats them as inactive, like resting accounts (no demand, no grant
    /// redeemed, none of their resets an unlock), and capacity counts them
    /// on their own (`excluded`).
    pub health_excluded: BTreeSet<String>,
    /// Estimated Workspace Team quota ([`PlannerInput::apply_team_estimates`]):
    /// set only on the inputs of view paths (overview, forecast, reset
    /// preview), never on the one auto-consume and routing hints plan from.
    pub estimates: Option<TeamEstimates>,
    /// Grants left out of every just-in-time pick (grant id -> how): the
    /// provider refused an attempt on them, or gave no clear answer, within
    /// the last [`crate::jit::REFUSED_COOLDOWN_MINUTES`]. The next candidate
    /// in the pool goes instead.
    pub refused_grants: BTreeMap<String, Refusal>,
    /// Accounts with a reset (automatic or manual) not yet confirmed by a
    /// fresh reading of its quota (account id -> the hold). A pool any of
    /// them serves gets no new pick until then; other pools are not held up.
    /// A disabled account serves none: it is listed, but holds nobody up
    /// until it is enabled again.
    pub awaiting_recheck: BTreeMap<String, RecheckHold>,
    /// Providers whose redeem endpoint is being skipped until this time (it
    /// answered "not available"): their pools get no pick until then.
    pub redeem_cooldowns: BTreeMap<SubscriptionProvider, DateTime<Utc>>,
}

/// A reset on an account that waits until every quota window the account has
/// was read again, by requests sent after the reset ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecheckHold {
    /// The hold ends by then even without such a reading.
    pub until: DateTime<Utc>,
    /// The provider gave no clear answer, or the router stopped before it
    /// came: the reset may have gone through.
    pub unclear: bool,
    /// The reset may still be under way (then also `unclear`: there is no
    /// answer yet).
    pub running: bool,
    /// Known from the ledger alone: this process did not see the reset end,
    /// so one still `running` may as well have been cut off.
    pub from_ledger: bool,
}

/// How the last try on a grant left out of picks ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// It turned the reset down.
    Rejected,
    /// It gave no clear answer: the reset may have gone through.
    Unclear,
    /// It never judged the reset: the try could not be sent. Left out just
    /// like a `Rejected` one; only what a plan says differs.
    NotSent,
    /// [`Self::NotSent`], because the account needed to be signed in again.
    /// Signing in does not end it sooner.
    SignInNeeded,
}

/// A hard lock on one (account, model) pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLock {
    /// When the lock ends.
    pub until: DateTime<Utc>,
    /// The account's plan does not include the model: the lock is re-armed
    /// on every try, so the account never serves it inside the horizon.
    pub plan_excluded: bool,
}

/// Longest simulated horizon, in hours ([`crate::demand::MAX_HORIZON_DAYS`]).
pub const MAX_HORIZON_HOURS: usize = crate::demand::MAX_HORIZON_DAYS as usize * 24;

impl PlannerInput {
    /// The horizon this input simulates, in hours.
    pub fn effective_horizon_hours(&self) -> usize {
        match self.horizon_hours {
            Some(h) => h.clamp(1, MAX_HORIZON_HOURS),
            None => crate::demand::clamp_horizon_days(self.config.horizon_days) as usize * 24,
        }
    }
}

impl PlannerInput {
    pub fn new(now: DateTime<Utc>) -> Self {
        Self {
            now,
            accounts: Vec::new(),
            quotas: Vec::new(),
            grants: Vec::new(),
            usage: Vec::new(),
            policy: ResetPolicyConfig::default(),
            config: PlannerConfig::default(),
            calibration_samples: Vec::new(),
            api_fallback_available: true,
            api_fallback_by_provider: BTreeMap::new(),
            active_locks: BTreeMap::new(),
            lock_heals: BTreeMap::new(),
            active_model_locks: BTreeMap::new(),
            horizon_hours: None,
            routing_priorities: BTreeMap::new(),
            health_excluded: BTreeSet::new(),
            estimates: None,
            refused_grants: BTreeMap::new(),
            awaiting_recheck: BTreeMap::new(),
            redeem_cooldowns: BTreeMap::new(),
        }
    }

    /// Take the tokens and the value out of Antigravity's usage rows, and
    /// keep the rows with their models and requests. Direct token leases are
    /// never recorded, so the recorded value is an unknown, changing share of
    /// what the accounts use: calibrated from it, a window would look far
    /// smaller than it is, and demand would miss the rest. Without it the
    /// lanes are read from their quota windows alone.
    ///
    /// Covers every row of a configured Antigravity account. Of an account no
    /// longer configured it covers the rows demand would count as
    /// Antigravity's ([`StreamClassifier`]: Claude rows while no Claude Code
    /// account is enabled, GPT rows while no Codex one is) and the Gemini rows
    /// always. API rows and those of other configured accounts stay as they
    /// are.
    pub fn leave_out_antigravity_value(&mut self) {
        let demand = StreamClassifier::new(&self.accounts, &[]);
        for r in &mut self.usage {
            if !r.target.starts_with("acct:") {
                continue;
            }
            let antigravity = match demand.provider_of(&r.model, &r.target) {
                Some(p) => p == SubscriptionProvider::Antigravity,
                // A removed account's, with no Antigravity account enabled.
                None => ModelFamily::classify(&r.model) == ModelFamily::Gemini,
            };
            if antigravity {
                r.input_tokens = 0;
                r.output_tokens = 0;
                r.reasoning_tokens = 0;
                r.cache_read_tokens = 0;
                r.cache_write_tokens = 0;
                r.api_equiv_usd = 0.0;
                r.actual_api_usd = 0.0;
            }
        }
    }

    /// Apply estimated Workspace Team quota for display and forecasting:
    /// each estimated seat's `estimated` Gemini windows are added to its
    /// quota (a seat reporting any real Gemini window keeps it and gets no
    /// estimate), and the seats' grant-reported tokens join `usage` as
    /// hourly rollups so the Gemini lane's demand includes leased traffic
    /// (their data-plane rows carry no value here, see
    /// [`Self::leave_out_antigravity_value`]; that use counts in the
    /// estimated windows alone). The applied seats are listed in
    /// `estimates.applied`.
    ///
    /// Never call this on an input that routing, locks, health or
    /// auto-consume read.
    pub fn apply_team_estimates(&mut self, mut est: TeamEstimates) {
        est.applied.clear();
        for (id, seat) in &est.seats {
            let Some(provider) = self
                .accounts
                .iter()
                .find(|a| a.id == *id)
                .map(|a| a.provider)
            else {
                continue;
            };
            if seat.buckets.is_empty() {
                continue;
            }
            let i = match self.quotas.iter().position(|q| q.account_id == *id) {
                Some(i) => i,
                None => {
                    self.quotas
                        .push(AccountQuota::new(id.clone(), provider, self.now));
                    self.quotas.len() - 1
                }
            };
            let q = &mut self.quotas[i];
            let real_gemini = q.buckets.iter().any(|b| {
                !b.estimated
                    && !is_plan_not_included(b)
                    && matches!(
                        b.key.kind,
                        BucketKind::FamilyFiveHour | BucketKind::FamilySevenDay
                    )
                    && b.key
                        .scope
                        .as_deref()
                        .is_some_and(|s| antigravity_lane_of(s) == Some(ANTIGRAVITY_GEMINI))
            });
            if real_gemini {
                continue;
            }
            for b in &seat.buckets {
                if q.bucket(&b.key).is_none() {
                    q.buckets.push(b.clone());
                }
            }
            est.applied.insert(id.clone());
        }
        // Only the applied seats' leased traffic: a seat keeping its real
        // windows is measured, and its grants are someone else's question.
        self.usage.extend(
            est.grant_rollups
                .iter()
                .filter(|r| {
                    r.target
                        .strip_prefix("acct:")
                        .is_some_and(|id| est.applied.contains(id))
                })
                .cloned(),
        );
        self.estimates = Some(est);
    }

    /// Whether estimated windows back some seat of this input.
    pub fn estimates_applied(&self) -> bool {
        self.estimates.as_ref().is_some_and(|e| e.any_applied())
    }

    /// Whether account `id`'s Gemini windows are estimated here.
    pub fn is_estimated(&self, id: &str) -> bool {
        self.estimates
            .as_ref()
            .is_some_and(|e| e.applied.contains(id))
    }

    /// The `(cap_5h_usd, cap_7d_usd)` estimated for account `id`, if any.
    pub fn estimated_caps(&self, id: &str) -> (Option<f64>, Option<f64>) {
        match self.estimates.as_ref() {
            Some(e) if e.applied.contains(id) => e
                .seats
                .get(id)
                .map(|s| (s.cap_5h_usd, s.cap_7d_usd))
                .unwrap_or_default(),
            _ => (None, None),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "at")]
pub enum RecommendationAction {
    /// Keep the grant for later.
    Wait,
    /// Redeem now to rescue a shortfall.
    SpendNow,
    /// Redeem at a later time.
    ScheduleAt(DateTime<Utc>),
    /// Redeem now so an expiring grant is not wasted.
    Harvest,
    /// A policy override holds the grant.
    Hold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecommendationTrigger {
    ShortfallRescue,
    ExpiryHarvest,
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GrantRecommendation {
    pub grant_id: String,
    pub account_id: String,
    pub provider: SubscriptionProvider,
    pub label: String,
    pub action: RecommendationAction,
    pub effective_mode: EffectiveConsume,
    pub scheduled_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub hours_gained: f64,
    pub api_usd_saved: f64,
    pub forfeited_refill_usd: f64,
    pub net_value_usd: f64,
    pub trigger: RecommendationTrigger,
    /// Plain-English reasoning.
    pub reason: String,
    /// Further planned uses of a multi-use grant (after `scheduled_at`).
    #[serde(default)]
    pub later_uses: Vec<DateTime<Utc>>,
}

impl GrantRecommendation {
    /// Due for execution at `now` (spend-now, harvest, or a past scheduled time).
    pub fn due_at(&self, now: DateTime<Utc>) -> bool {
        match self.action {
            RecommendationAction::SpendNow | RecommendationAction::Harvest => true,
            RecommendationAction::ScheduleAt(t) => t <= now,
            RecommendationAction::Wait | RecommendationAction::Hold => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunwaySummary {
    pub provider: SubscriptionProvider,
    /// Days until subscriptions first fail to cover demand. Equals
    /// `horizon_days` when they never do inside the horizon (`runs_dry_at` is
    /// `None`) or when there is no demand (`has_demand` is false); check those
    /// two fields before reading this as a countdown.
    pub days_runway: f64,
    pub runs_dry_at: Option<DateTime<Utc>>,
    pub days_runway_with_resets: f64,
    pub runs_dry_at_with_resets: Option<DateTime<Utc>>,
    pub hours_gained: f64,
    pub api_usd_saved: f64,
    pub reason: String,
    /// Any demand is forecast for this provider inside the horizon.
    #[serde(default)]
    pub has_demand: bool,
    /// Length of the simulated horizon, in days.
    #[serde(default)]
    pub horizon_days: f64,
    /// The Antigravity lane this runway is about (`gemini` or `claude_gpt`,
    /// see [`pill_router_core::quota::ANTIGRAVITY_LANES`]): Antigravity
    /// gets one runway per lane, read from that lane's demand alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// An estimated Workspace Team seat serves in this lane: the runway
    /// rests partly on estimated quota.
    #[serde(default, skip_serializing_if = "is_false")]
    pub estimated: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// How a provider's runway reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RunwayState {
    /// Runs dry inside the horizon.
    Depletes,
    /// Covers demand for the whole horizon.
    CoversHorizon,
    /// No demand to cover.
    NoDemand,
}

/// A depleting runway in plain words: `"< 1h"` / `"5h"` / `"22h"` under a
/// day, `"3.8 days"` from one day on. A sub-day runway that rounds to 24
/// hours reads `"1.0 days"`.
pub fn runway_days_label(days: f64) -> String {
    if days >= 1.0 {
        return format!("{days:.1} days");
    }
    let hours = (days.max(0.0) * 24.0).round() as i64;
    match hours {
        0 => "< 1h".to_string(),
        1..=23 => format!("{hours}h"),
        _ => "1.0 days".to_string(),
    }
}

impl RunwaySummary {
    pub fn state(&self, with_resets: bool) -> RunwayState {
        let dry = if with_resets {
            self.runs_dry_at_with_resets
        } else {
            self.runs_dry_at
        };
        match (self.has_demand, dry) {
            (false, _) => RunwayState::NoDemand,
            (true, Some(_)) => RunwayState::Depletes,
            (true, None) => RunwayState::CoversHorizon,
        }
    }

    /// `"5h"` / `"3.8 days"` when it runs dry (see [`runway_days_label`]),
    /// `"14+ days"` when it covers the horizon, `None` without demand.
    pub fn runway_label(&self, with_resets: bool) -> Option<String> {
        let days = if with_resets {
            self.days_runway_with_resets
        } else {
            self.days_runway
        };
        match self.state(with_resets) {
            RunwayState::Depletes => Some(runway_days_label(days)),
            RunwayState::CoversHorizon => Some(format!("{:.0}+ days", self.horizon_days)),
            RunwayState::NoDemand => None,
        }
    }

    /// Sort key: depleting providers first (soonest first), then
    /// horizon-covered, then those without demand.
    pub fn lead_order(&self, with_resets: bool) -> (RunwayState, f64) {
        let days = if with_resets {
            self.days_runway_with_resets
        } else {
            self.days_runway
        };
        (self.state(with_resets), days)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForecastPoint {
    pub t: DateTime<Utc>,
    pub provider: SubscriptionProvider,
    pub remaining_pct_without: f64,
    pub remaining_pct_with: f64,
    pub api_spill_usd_without: f64,
    pub api_spill_usd_with: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Forecast {
    pub points: Vec<ForecastPoint>,
}

/// Objective terms of a schedule relative to doing nothing.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct ValueBreakdown {
    pub avoided_api_fallback_usd: f64,
    pub recovered_working_hours: f64,
    pub recovered_hours_value_usd: f64,
    pub forfeited_natural_refill_usd: f64,
    pub unused_grant_opportunity_cost: f64,
    pub net_value_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResetPlan {
    pub generated_at: DateTime<Utc>,
    pub horizon_hours: i64,
    pub recommendations: Vec<GrantRecommendation>,
    pub routing_hints: Vec<RoutingHint>,
    pub runway: Vec<RunwaySummary>,
    pub forecast: Forecast,
    pub value: ValueBreakdown,
    pub calibration: Vec<TierCalibration>,
    pub summary: String,
    /// The grants the executor spends right now under the just-in-time
    /// policy: at most one per pool that ran out (or will within the lead
    /// time), its first pick. The next in that pool waits for a fresh look.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub due_now: Vec<DuePick>,
}

impl ResetPlan {
    /// The grant ids in [`Self::due_now`], in pool order.
    pub fn due_now_grant_ids(&self) -> Vec<&str> {
        self.due_now.iter().map(|d| d.grant_id.as_str()).collect()
    }
}

/// A grant due now in one pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuePick {
    /// The pool that ran out: `claude_code`, `claude_code:fable`, ...
    pub pool: String,
    pub grant_id: String,
    pub account_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn depleting(days: f64) -> RunwaySummary {
        RunwaySummary {
            provider: SubscriptionProvider::Antigravity,
            days_runway: days,
            runs_dry_at: Some(Utc::now()),
            days_runway_with_resets: days,
            runs_dry_at_with_resets: Some(Utc::now()),
            hours_gained: 0.0,
            api_usd_saved: 0.0,
            reason: String::new(),
            has_demand: true,
            horizon_days: 14.0,
            group: None,
            estimated: false,
        }
    }

    #[test]
    fn only_antigravity_rows_lose_their_tokens_and_value() {
        let account = |id: &str, provider: &str| -> AccountConfig {
            serde_json::from_value(serde_json::json!({"id": id, "provider": provider, "label": id}))
                .unwrap()
        };
        let row = |target: &str, model: &str| UsageRollup {
            model: model.into(),
            target: target.into(),
            requests: 3,
            input_tokens: 1,
            output_tokens: 2,
            reasoning_tokens: 3,
            cache_read_tokens: 4,
            cache_write_tokens: 5,
            api_equiv_usd: 6.0,
            actual_api_usd: 7.0,
            bucket_delta_pct: 8.0,
            ..Default::default()
        };
        let mut i = PlannerInput::new(Utc::now());
        i.accounts = vec![
            account("ag", "antigravity"),
            account("cc", "claude_code"),
            account("cx", "codex"),
        ];
        let cases = [
            ("acct:ag", "gemini-4-neon", true),
            ("acct:ag", "claude-opus-5-5", true),
            ("acct:ag", "some-model", true),
            ("acct:removed", "gemini-4-neon", true),
            ("acct:removed", "claude-opus-5-5", false),
            ("acct:cc", "claude-opus-5-5", false),
            ("acct:cx", "gpt-6-astra", false),
            ("api:ag", "gemini-4-neon", false),
        ];
        i.usage = cases.iter().map(|(t, m, _)| row(t, m)).collect();
        i.leave_out_antigravity_value();
        assert_eq!(i.usage.len(), cases.len());
        for (r, (target, model, emptied)) in i.usage.iter().zip(cases) {
            let kept = row(target, model);
            let want = if emptied {
                UsageRollup {
                    model: kept.model,
                    target: kept.target,
                    requests: kept.requests,
                    bucket_delta_pct: kept.bucket_delta_pct,
                    ..Default::default()
                }
            } else {
                kept
            };
            assert_eq!(*r, want);
        }
    }

    /// A removed account's rows are emptied exactly when demand would count
    /// them as Antigravity's, and its Gemini rows always.
    #[test]
    fn a_removed_accounts_rows_are_emptied_when_they_would_be_antigravity_demand() {
        let (ag, cc, cx) = (("antigravity", true), "claude_code", "codex");
        let (claude, gpt, gemini) = ("claude-opus-5-5", "gpt-6-astra", "gemini-4-neon");
        for (accounts, model, emptied) in [
            (vec![ag], claude, true),
            (vec![ag, (cc, false)], claude, true),
            (vec![ag, (cc, true)], claude, false),
            (vec![ag, (cx, true)], claude, true),
            (vec![ag], gpt, true),
            (vec![ag, (cx, false)], gpt, true),
            (vec![ag, (cx, true)], gpt, false),
            (vec![ag, (cc, true)], gpt, true),
            // No Antigravity account that could take the demand.
            (vec![("antigravity", false)], claude, false),
            (vec![("antigravity", false)], gemini, true),
            (vec![(cc, true)], gemini, true),
        ] {
            let mut i = PlannerInput::new(Utc::now());
            i.accounts = accounts
                .iter()
                .map(|(provider, enabled)| {
                    serde_json::from_value(serde_json::json!({
                        "id": provider, "provider": provider, "label": "", "enabled": enabled,
                    }))
                    .unwrap()
                })
                .collect();
            i.usage = ["acct:removed", "api:removed"]
                .map(|target| UsageRollup {
                    model: model.into(),
                    target: target.into(),
                    input_tokens: 1,
                    api_equiv_usd: 6.0,
                    ..Default::default()
                })
                .to_vec();
            i.leave_out_antigravity_value();
            let left = |n: usize| (i.usage[n].input_tokens, i.usage[n].api_equiv_usd);
            let want = if emptied { (0, 0.0) } else { (1, 6.0) };
            assert_eq!(left(0), want, "{model} with {accounts:?}");
            assert_eq!(left(1), (1, 6.0), "an API row, {model} with {accounts:?}");
        }
    }

    #[test]
    fn sub_day_runways_read_in_hours() {
        assert_eq!(runway_days_label(0.0), "< 1h");
        assert_eq!(runway_days_label(-0.5), "< 1h");
        assert_eq!(runway_days_label(0.01), "< 1h");
        assert_eq!(runway_days_label(3.0 / 24.0), "3h");
        assert_eq!(runway_days_label(5.0 / 24.0), "5h");
        assert_eq!(runway_days_label(22.0 / 24.0), "22h");
        // Rounds up to a whole day: reads as days, never "24h".
        assert_eq!(runway_days_label(23.8 / 24.0), "1.0 days");
        assert_eq!(runway_days_label(1.0), "1.0 days");
        assert_eq!(runway_days_label(3.8), "3.8 days");
    }

    #[test]
    fn runway_label_uses_hours_under_a_day() {
        assert_eq!(depleting(0.125).runway_label(false).as_deref(), Some("3h"));
        assert_eq!(depleting(0.0).runway_label(true).as_deref(), Some("< 1h"));
        assert_eq!(
            depleting(3.8).runway_label(false).as_deref(),
            Some("3.8 days")
        );
    }
}
