//! Planner inputs and plain-English outputs.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use pill_router_core::config::{AccountConfig, PlannerConfig};
use pill_router_core::grants::{BankedGrant, EffectiveConsume, ResetPolicyConfig};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::AccountQuota;
use pill_router_core::routing::{RoutingHint, RoutingPriority};
use pill_router_core::usage::UsageRollup;

use crate::calibration::{CalibrationSample, TierCalibration};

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
    /// its lock ends, whatever its last quota reading. Transient overload
    /// locks (seconds long) never belong here.
    pub active_locks: BTreeMap<String, DateTime<Utc>>,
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
    /// Accounts account health excludes (broken, enforced). The simulation
    /// treats them as inactive, like resting accounts (no demand, no grant
    /// redeemed, none of their resets an unlock), and capacity counts them
    /// on their own (`excluded`).
    pub health_excluded: BTreeSet<String>,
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

/// Longest simulated horizon, in hours (30 days).
pub const MAX_HORIZON_HOURS: usize = 720;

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
            active_model_locks: BTreeMap::new(),
            horizon_hours: None,
            routing_priorities: BTreeMap::new(),
            health_excluded: BTreeSet::new(),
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
