//! Detailed multi-horizon forecast: the planner's do-nothing and smart-reset
//! simulations traced hour by hour into usable capacity, per-hour outcomes,
//! run-length-encoded account swimlanes, upcoming unlocks, weekly capacity
//! at risk of expiring unused, and paid-API spill.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use pill_router_core::grants::{EffectiveConsume, GrantClears};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::routing::RoutingPriority;

use crate::calibration::{
    Calibration, CalibrationSource, TierCalibration, WindowKind, nominal_tier_weight, tier_key,
};
use crate::capacity::{
    ModelGroupCapacity, compute_capacity_with_priorities, family_share, in_antigravity_lane,
    missing_demand_share,
};
use crate::demand::{FamilyShares, MAX_DEMAND_MULTIPLIER, MIN_DEMAND_MULTIPLIER, StreamKey};
use crate::optimizer::{
    Objective, PlanRun, build_world, enabled_and_signed_in, plan_run, runway, runway_summary,
    tier_calibration,
};
use crate::simulator::{
    ProviderSeries, SimAccount, SimResult, Window, WindowSel, World, recoverable,
};
use crate::types::{PlannerInput, RunwaySummary, ValueBreakdown};
use pill_router_core::quota::{
    ANTIGRAVITY_CLAUDE_GPT, ANTIGRAVITY_GEMINI, ANTIGRAVITY_GEMINI_ARGON, ANTIGRAVITY_LANES,
    BucketKind, antigravity_lane_of,
};

/// Demand at or below this (USD per hour) counts as idle.
const EPS_USD: f64 = 1e-6;
/// Pool usable share at or below this reads as tight.
pub const TIGHT_USABLE_PCT: f64 = 15.0;
/// A weekly reset with more than this share unused is a waste risk.
pub const WASTE_RISK_PCT: f64 = 5.0;
/// Resets that restore less than this share are not listed as unlocks.
pub const MIN_UNLOCK_PCT: f64 = 1.0;

fn r1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn r2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// A configured paid API provider with its caps and recent spend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ApiProviderSpend {
    pub id: String,
    pub name: String,
    pub daily_cap_usd: Option<f64>,
    pub monthly_cap_usd: Option<f64>,
    /// Rolling last 24 hours.
    pub spent_24h_usd: f64,
    /// Rolling last 30 days.
    pub spent_30d_usd: f64,
    /// Since UTC midnight (the window the daily cap is enforced on).
    pub spent_today_usd: f64,
    /// Since the 1st of the UTC month (the window the monthly cap is enforced on).
    pub spent_month_usd: f64,
}

/// Narrows a detailed forecast.
#[derive(Debug, Clone, Default)]
pub struct ForecastOptions {
    pub provider: Option<SubscriptionProvider>,
    /// A model group (scoped weekly allowance or Antigravity family): usable
    /// shares, counts and swimlanes read only that group's windows, and the
    /// hourly demand, spill, outcomes, runway and what-if delta read only
    /// the demand streams the group's lanes serve ([`group_streams`]). The
    /// paid-API summary stays provider-wide.
    pub group: Option<String>,
    /// Account-wide locks active now (account id -> end), hard and transient,
    /// for the real-time model-group capacity snapshot only. The hourly
    /// simulation uses [`PlannerInput::active_locks`] (hard locks) alone; the
    /// snapshot sees both, the later end winning for an account in both.
    pub active_locks: BTreeMap<String, DateTime<Utc>>,
    /// What-if: forecast demand scaled by this factor (kept within
    /// [`MIN_DEMAND_MULTIPLIER`]`..=`[`MAX_DEMAND_MULTIPLIER`]; `1.0` or
    /// `None` is no change).
    pub demand_multiplier: Option<f64>,
    /// What-if: accounts simulated as offline. Live state is never touched.
    pub offline_accounts: BTreeSet<String>,
    /// What-if: a banked grant simulated as redeemed now (hour 0).
    pub preview_grant_id: Option<String>,
}

impl ForecastOptions {
    /// Whether any what-if is asked for. Without one the forecast is the
    /// planner's own (searched) plan; with one it is a fast single pass.
    pub fn what_if_active(&self) -> bool {
        self.demand_multiplier
            .is_some_and(|m| (m - 1.0).abs() > 1e-9)
            || !self.offline_accounts.is_empty()
            || self.preview_grant_id.is_some()
    }

    /// The demand multiplier applied: finite and within bounds, else `1.0`.
    pub fn effective_demand_multiplier(&self) -> f64 {
        match self.demand_multiplier {
            Some(m) if m.is_finite() => m.clamp(MIN_DEMAND_MULTIPLIER, MAX_DEMAND_MULTIPLIER),
            _ => 1.0,
        }
    }
}

/// How a what-if changes the forecast, for the providers shown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WhatIfDelta {
    /// Hours until subscriptions first fail to cover demand before the
    /// change (`None`: never inside the horizon).
    pub runway_before_hours: Option<f64>,
    pub runway_after_hours: Option<f64>,
    /// Hours short of capacity before minus after (positive: the change
    /// buys hours).
    pub hours_gained: f64,
    /// Paid-API spill over the horizon (0 for subscription-only providers).
    pub paid_api_before_usd: f64,
    pub paid_api_after_usd: f64,
    /// After minus before: negative is money saved.
    pub paid_api_delta_usd: f64,
    /// Plain English, e.g. `"+2d 4h runway · −$38 paid API"`.
    pub summary: String,
}

/// The what-if a forecast was run with, and what it changes. Without a
/// previewed grant the change is measured against the live forecast; with
/// one, against the same what-if without the grant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForecastWhatIf {
    pub demand_multiplier: f64,
    pub offline_accounts: Vec<String>,
    pub preview_grant_id: Option<String>,
    pub delta: WhatIfDelta,
}

/// A dry run of redeeming one banked grant now: nothing is spent, stored or
/// sent upstream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResetPreview {
    pub dry_run: bool,
    pub grant_id: String,
    pub account_id: String,
    pub provider: SubscriptionProvider,
    pub label: String,
    /// The grant would be redeemed if spent now (hold aside).
    pub redeemable_now: bool,
    /// Held by the reset policy: a real spend is refused until it changes.
    pub on_hold: bool,
    pub runway_before_hours: Option<f64>,
    pub runway_after_hours: Option<f64>,
    pub hours_gained: f64,
    pub paid_api_before_usd: f64,
    pub paid_api_after_usd: f64,
    pub paid_api_delta_usd: f64,
    pub recovered_usd: f64,
    pub weekly_giveback_usd: f64,
    pub forfeited_refill_usd: f64,
    pub summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HourOutcome {
    Covered,
    Tight,
    PaidApi,
    Outage,
    Idle,
}

/// The outcome rule shared by both scenarios.
pub fn hour_outcome(
    demand_usd: f64,
    unmet_usd: f64,
    spill_usd: f64,
    usable_pct: f64,
    active: usize,
    ready: usize,
) -> HourOutcome {
    if demand_usd <= EPS_USD {
        HourOutcome::Idle
    } else if unmet_usd > EPS_USD {
        HourOutcome::Outage
    } else if spill_usd > EPS_USD {
        HourOutcome::PaidApi
    } else if usable_pct <= TIGHT_USABLE_PCT || (active > 1 && ready <= 1) {
        HourOutcome::Tight
    } else {
        HourOutcome::Covered
    }
}

/// One hour of one provider. The first five fields are the legacy shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HourPoint {
    pub t: DateTime<Utc>,
    pub without_resets: f64,
    pub with_resets: f64,
    pub api_spill_usd_without: f64,
    pub api_spill_usd_with: f64,
    pub usable_pct_without: f64,
    pub usable_pct_with: f64,
    pub demand_usd: f64,
    pub served_usd_without: f64,
    pub served_usd_with: f64,
    pub unmet_usd_without: f64,
    pub unmet_usd_with: f64,
    pub outcome_without: HourOutcome,
    pub outcome_with: HourOutcome,
    pub ready_count_without: usize,
    pub ready_count_with: usize,
    pub waiting_5h_count_without: usize,
    pub waiting_5h_count_with: usize,
    pub spent_count_without: usize,
    pub spent_count_with: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneState {
    Ready,
    #[serde(rename = "waiting_5h")]
    Waiting5h,
    WeekSpent,
    /// Needs sign-in (the simulator never routes to it).
    Inactive,
    /// Hard-locked until its lock ends: serves nothing, whatever its windows
    /// last read.
    Locked,
}

/// A run of hours in one state; `end_t` is exclusive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwimlaneSegment {
    pub start_t: DateTime<Utc>,
    pub end_t: DateTime<Utc>,
    pub state: LaneState,
    pub start_usable_pct: f64,
    pub end_usable_pct: f64,
    /// Weekly share left at the start of the segment's last hour.
    pub week_left_pct: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForecastEventKind {
    #[serde(rename = "reset_5h")]
    Reset5h,
    #[serde(rename = "reset_7d")]
    Reset7d,
    GrantRedeem,
    GrantExpire,
    #[serde(rename = "exhaust_5h")]
    Exhaust5h,
    #[serde(rename = "exhaust_7d")]
    Exhaust7d,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwimlaneEvent {
    pub at: DateTime<Utc>,
    pub kind: ForecastEventKind,
    /// The Antigravity family or scoped allowance, when not the account's
    /// general window.
    pub group: Option<String>,
    /// Account-level share the event makes usable again.
    pub adds_pct: f64,
    /// Account-level share that expires unused (weekly resets, unused grant
    /// capacity) or a redemption clears without demand using it.
    pub wasted_pct: f64,
    pub wasted_usd: f64,
    pub calibrated: bool,
    /// See [`AccountSwimlane::monthly`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub monthly: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountSwimlane {
    pub account_id: String,
    pub account_label: String,
    pub provider: SubscriptionProvider,
    pub tier_weight: f64,
    pub calibrated: bool,
    pub segments: Vec<SwimlaneSegment>,
    pub events: Vec<SwimlaneEvent>,
    /// The Antigravity lane this swimlane follows (`gemini` or
    /// `claude_gpt`): without a group asked for, an Antigravity account has
    /// one swimlane per lane it belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Its windows here are estimated (a Workspace Team seat).
    #[serde(default, skip_serializing_if = "is_false")]
    pub estimated: bool,
    /// The plan is metered by the month: its long window (`reset_7d`,
    /// `exhaust_7d`, `week_spent`, `week_left_pct`) is a month, not a week.
    #[serde(default, skip_serializing_if = "is_false")]
    pub monthly: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForecastUnlock {
    pub at: DateTime<Utc>,
    pub provider: SubscriptionProvider,
    pub account_id: String,
    pub account_label: String,
    pub kind: ForecastEventKind,
    pub group: Option<String>,
    pub adds_account_pct: f64,
    pub adds_pool_pct: f64,
    pub wasted_pct: f64,
    pub wasted_usd: f64,
    pub calibrated: bool,
    /// See [`AccountSwimlane::monthly`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub monthly: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WasteRisk {
    pub account_id: String,
    pub account_label: String,
    pub provider: SubscriptionProvider,
    pub group: Option<String>,
    pub resets_at: DateTime<Utc>,
    pub predicted_unused_pct: f64,
    pub predicted_unused_usd: f64,
    pub calibrated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PaidApiForecast {
    pub api_fallback_available: bool,
    pub first_spill_at_without: Option<DateTime<Utc>>,
    pub first_spill_at_with: Option<DateTime<Utc>>,
    pub total_spill_usd_without: f64,
    pub total_spill_usd_with: f64,
    pub saved_usd: f64,
    pub providers: Vec<ApiProviderSpend>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetailedForecast {
    pub generated_at: DateTime<Utc>,
    pub horizon_hours: usize,
    pub provider: Option<SubscriptionProvider>,
    pub group: Option<String>,
    pub runway: Vec<RunwaySummary>,
    pub value: ValueBreakdown,
    pub series: BTreeMap<SubscriptionProvider, Vec<HourPoint>>,
    /// Hourly series of each Antigravity lane (`antigravity:gemini`,
    /// `antigravity:claude_gpt`), read from that lane's demand and windows
    /// alone; only without a group asked for. `series` keeps Antigravity
    /// as one provider.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lane_series: BTreeMap<String, Vec<HourPoint>>,
    pub swimlanes: Vec<AccountSwimlane>,
    pub unlocks: Vec<ForecastUnlock>,
    pub waste_risks: Vec<WasteRisk>,
    pub paid_api: PaidApiForecast,
    pub model_groups: Vec<ModelGroupCapacity>,
    pub calibration: Vec<TierCalibration>,
    /// Present only when a what-if was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub what_if: Option<ForecastWhatIf>,
    /// Estimated Workspace Team quota backs some seat of this forecast.
    #[serde(default, skip_serializing_if = "is_false")]
    pub estimates_applied: bool,
}

/// `"2d 4h"`, `"5h"`, `"3d"` for a whole number of hours (sign dropped).
fn fmt_span(hours: f64) -> String {
    let h = hours.abs().round() as i64;
    match (h / 24, h % 24) {
        (0, r) => format!("{r}h"),
        (d, 0) => format!("{d}d"),
        (d, r) => format!("{d}d {r}h"),
    }
}

/// `"+2d 4h runway · −$38 paid API"`: the runway part always, the paid-API
/// part only when the providers have a paid fallback.
fn delta_summary(hours_gained: f64, paid_delta: f64, has_api: bool) -> String {
    let h = hours_gained.round();
    let mut parts = vec![if h >= 1.0 {
        format!("+{} runway", fmt_span(h))
    } else if h <= -1.0 {
        format!("\u{2212}{} runway", fmt_span(h))
    } else {
        "Same runway".to_string()
    }];
    if has_api {
        let d = paid_delta.round();
        parts.push(if d <= -1.0 {
            format!("\u{2212}${:.0} paid API", -d)
        } else if d >= 1.0 {
            format!("+${d:.0} paid API")
        } else {
            "same paid API".to_string()
        });
    }
    parts.join(" \u{b7} ")
}

/// Runway and paid-API figures of `before` and `after` over the providers
/// `keep` lets through (paid API only where it is a real fallback).
struct DeltaParts {
    runway_before: Option<usize>,
    runway_after: Option<usize>,
    dry_before: usize,
    dry_after: usize,
    paid_before: f64,
    paid_after: f64,
    has_api: bool,
}

fn delta_parts(
    world: &World,
    before: &SimResult,
    after: &SimResult,
    keep: impl Fn(SubscriptionProvider) -> bool,
) -> DeltaParts {
    let mut d = DeltaParts {
        runway_before: None,
        runway_after: None,
        dry_before: 0,
        dry_after: 0,
        paid_before: 0.0,
        paid_after: 0.0,
        has_api: false,
    };
    let first = |a: Option<usize>, b: Option<usize>| match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    };
    for (sim, before_side) in [(before, true), (after, false)] {
        for (p, s) in sim.providers.iter().filter(|(p, _)| keep(**p)) {
            let api = world.has_api_fallback(*p);
            d.has_api |= api;
            let spill = if api { s.spill_total() } else { 0.0 };
            if before_side {
                d.runway_before = first(d.runway_before, s.first_dry());
                d.paid_before += spill;
            } else {
                d.runway_after = first(d.runway_after, s.first_dry());
                d.paid_after += spill;
            }
        }
        // Dry hours count once per hour across the providers shown, as the
        // planner counts them everywhere else: two providers dry in the same
        // hour are one dry hour, never two.
        let dry = union_dry_hours(sim, &keep);
        if before_side {
            d.dry_before = dry;
        } else {
            d.dry_after = dry;
        }
    }
    d
}

/// Hours in which at least one provider `keep` admits is dry.
fn union_dry_hours(sim: &SimResult, keep: &impl Fn(SubscriptionProvider) -> bool) -> usize {
    (0..sim.hours)
        .filter(|&h| {
            sim.providers
                .iter()
                .any(|(p, s)| keep(*p) && s.dry.get(h).copied().unwrap_or(false))
        })
        .count()
}

impl DeltaParts {
    fn hours_gained(&self) -> f64 {
        self.dry_before as f64 - self.dry_after as f64
    }

    fn paid_delta(&self) -> f64 {
        if self.has_api {
            r2(self.paid_after) - r2(self.paid_before)
        } else {
            0.0
        }
    }

    fn into_delta(self) -> WhatIfDelta {
        let hours_gained = self.hours_gained();
        let paid_delta = r2(self.paid_delta());
        WhatIfDelta {
            runway_before_hours: self.runway_before.map(|h| h as f64),
            runway_after_hours: self.runway_after.map(|h| h as f64),
            hours_gained,
            paid_api_before_usd: if self.has_api {
                r2(self.paid_before)
            } else {
                0.0
            },
            paid_api_after_usd: if self.has_api {
                r2(self.paid_after)
            } else {
                0.0
            },
            paid_api_delta_usd: paid_delta,
            summary: delta_summary(hours_gained, paid_delta, self.has_api),
        }
    }
}

/// The simulations a detailed forecast reads.
struct Scenario<'a> {
    world: Cow<'a, World>,
    calibration: Cow<'a, Calibration>,
    /// Without resets (traced).
    baseline: Cow<'a, SimResult>,
    /// With the chosen (or previewed) resets (traced).
    best: SimResult,
    runway: Vec<RunwaySummary>,
    value: ValueBreakdown,
    tier_calibration: Vec<TierCalibration>,
    what_if: Option<ForecastWhatIf>,
}

/// The live plan, or with a what-if a single pass over a changed world: no
/// search, so a what-if answers fast. Demand is scaled, offline accounts
/// serve nothing, and a previewed grant is redeemed at hour 0.
fn scenario(input: &PlannerInput, opts: &ForecastOptions) -> Scenario<'static> {
    if !opts.what_if_active() {
        let run = plan_run(input);
        let best = run.world.simulate(&run.schedule, true);
        return Scenario {
            world: Cow::Owned(run.world),
            calibration: Cow::Owned(run.calibration),
            baseline: Cow::Owned(run.baseline),
            best,
            runway: run.plan.runway,
            value: run.plan.value,
            tier_calibration: run.plan.calibration,
            what_if: None,
        };
    }
    let keep = |p: SubscriptionProvider| opts.provider.is_none_or(|x| x == p);
    let (world_base, calibration) = build_world(input);
    let multiplier = opts.effective_demand_multiplier();
    let mut world = world_base.clone();
    world.demand.scale(multiplier);
    for a in &mut world.accounts {
        if opts.offline_accounts.contains(&a.id) {
            a.active = false;
        }
    }
    let empty = world.empty_schedule();
    let baseline = world.simulate(&empty, true);
    // Under a group the delta compares that group's demand alone.
    let gstreams = opts
        .group
        .as_deref()
        .map(|g| group_streams(&world, input, g));
    let (best, value, delta) = match &opts.preview_grant_id {
        Some(gid) => {
            let mut schedule = empty.clone();
            if let Some(gi) = world
                .grants
                .iter()
                .position(|g| g.grant.id == *gid && g.slot == 0)
            {
                schedule[gi] = Some(0);
            }
            let best = world.simulate(&schedule, true);
            let value = Objective::new(&world, &baseline, &input.config).score(&best);
            let delta = what_if_delta(&world, &baseline, &best, keep, gstreams.as_ref());
            (best, value, delta)
        }
        None => {
            let live =
                world_base.simulate_with(&world_base.empty_schedule(), false, gstreams.is_some());
            let delta = what_if_delta(&world, &live, &baseline, keep, gstreams.as_ref());
            (baseline.clone(), ValueBreakdown::default(), delta)
        }
    };
    let runway = runway(&world, input, &baseline, &best);
    Scenario {
        tier_calibration: tier_calibration(input, &calibration),
        world: Cow::Owned(world),
        calibration: Cow::Owned(calibration),
        baseline: Cow::Owned(baseline),
        best,
        runway,
        value,
        what_if: Some(ForecastWhatIf {
            demand_multiplier: multiplier,
            offline_accounts: opts.offline_accounts.iter().cloned().collect(),
            preview_grant_id: opts.preview_grant_id.clone(),
            delta,
        }),
    }
}

/// The live plan's scenario from an already computed `run` of `input`
/// (the same as [`scenario`] without a what-if, with no search run again).
fn scenario_from_run(run: &PlanRun) -> Scenario<'_> {
    Scenario {
        world: Cow::Borrowed(&run.world),
        calibration: Cow::Borrowed(&run.calibration),
        baseline: Cow::Borrowed(&run.baseline),
        best: run.world.simulate(&run.schedule, true),
        runway: run.plan.runway.clone(),
        value: run.plan.value,
        tier_calibration: run.plan.calibration.clone(),
        what_if: None,
    }
}

/// Dry run of redeeming `grant_id` now: one pass without it and one with it
/// at hour 0 (no search), scoped to the grant's provider. `None` when the
/// input holds no such grant. Nothing is spent or stored.
///
/// `redeemable_now` answers whether spending the grant now would redeem it,
/// as a manual spend does: a manual spend goes through on a resting, turned
/// off or signed-out account, so the redemption is judged with the account
/// counted as active (one more pass). The runway and paid-API figures stay
/// those of the real world, where such an account serves nothing: no change.
pub fn preview_reset_grant(input: &PlannerInput, grant_id: &str) -> Option<ResetPreview> {
    let grant = input.grants.iter().find(|g| g.id == grant_id)?;
    let (world, _) = build_world(input);
    let provider = grant.provider;
    let on_hold = input.policy.effective(provider, &grant.id) == EffectiveConsume::Hold;
    let empty = world.empty_schedule();
    let baseline = world.simulate(&empty, false);
    let gi = world
        .grants
        .iter()
        .position(|g| g.grant.id == grant.id && g.slot == 0);
    let account = gi.map(|gi| &world.accounts[world.grants[gi].account_index]);
    let inactive = account.is_some_and(|a| !a.active);
    let (after, event) = match gi {
        Some(gi) => {
            let mut at_now = empty.clone();
            at_now[gi] = Some(0);
            let after = world.simulate(&at_now, false);
            let event = if inactive {
                // The same redemption on the account counted as active.
                let mut probe = world.clone();
                let ai = probe.grants[gi].account_index;
                probe.accounts[ai].active = true;
                probe.accounts[ai].resting = false;
                probe.accounts[ai].plan_excluded = false;
                let probed = probe.simulate(&at_now, false);
                probed.events.into_iter().find(|e| e.grant_index == gi)
            } else {
                after.events.iter().find(|e| e.grant_index == gi).cloned()
            };
            (after, event)
        }
        None => (baseline.clone(), None),
    };
    let applied = event.as_ref().is_some_and(|e| e.applied);
    let parts = delta_parts(&world, &baseline, &after, |p| p == provider);
    let hours_gained = parts.hours_gained();
    let paid_delta = r2(parts.paid_delta());
    let hold_note = ". It is on hold, so it will not be used until its policy changes";
    let summary = match account {
        None => "This reset's account is not set up, so it cannot be used.".to_string(),
        Some(a) if applied && inactive => {
            let mut s = if a.resting && enabled_and_signed_in(input, &a.id) {
                "This account is set to rest: using this reset refills it, but nothing draws on it until it is back in rotation".to_string()
            } else if a.plan_excluded && enabled_and_signed_in(input, &a.id) {
                "This account's plan does not include the models in use: using this reset refills it, but nothing draws on it".to_string()
            } else {
                "This account is turned off or needs sign-in: using this reset refills it, but nothing draws on it until it is active again".to_string()
            };
            if on_hold {
                s.push_str(hold_note);
            }
            s.push('.');
            s
        }
        Some(_) if applied => {
            let mut s = format!(
                "Using it now: {}",
                delta_summary(hours_gained, paid_delta, parts.has_api)
            );
            if on_hold {
                s.push_str(hold_note);
            }
            s
        }
        Some(_) => {
            let note = event.as_ref().map(|e| e.note.as_str()).unwrap_or("");
            if note == "account not at limit yet" {
                "This reset only works once the account reaches its limit, and it has not yet."
                    .to_string()
            } else {
                "This reset cannot be used right now (paused, expired, cooling down or used up)."
                    .to_string()
            }
        }
    };
    let ev = |f: fn(&crate::simulator::RedemptionEvent) -> f64| {
        event
            .as_ref()
            .filter(|e| e.applied)
            .map(|e| r2(f(e)))
            .unwrap_or(0.0)
    };
    Some(ResetPreview {
        dry_run: true,
        grant_id: grant.id.clone(),
        account_id: grant.account_id.clone(),
        provider,
        label: grant.label.clone(),
        redeemable_now: applied,
        on_hold,
        runway_before_hours: parts.runway_before.map(|h| h as f64),
        runway_after_hours: parts.runway_after.map(|h| h as f64),
        hours_gained,
        paid_api_before_usd: if parts.has_api {
            r2(parts.paid_before)
        } else {
            0.0
        },
        paid_api_after_usd: if parts.has_api {
            r2(parts.paid_after)
        } else {
            0.0
        },
        paid_api_delta_usd: paid_delta,
        recovered_usd: ev(|e| e.recovered_usd),
        weekly_giveback_usd: ev(|e| e.weekly_giveback_usd),
        forfeited_refill_usd: ev(|e| e.forfeited_usd),
        summary,
    })
}

/// Per-account facts the trace reader needs.
struct AcctMeta {
    label: String,
    enabled: bool,
    weight: f64,
    calibrated: bool,
    /// Its lanes come from its own quota windows ([`quota_backed`]).
    backed: bool,
    /// It reports its own flagship Gemini (`gemini_argon`) window.
    argon: bool,
    /// An Antigravity account whose plan includes third-party models
    /// ([`in_antigravity_lane`]); always true on other providers.
    third_party: bool,
}

/// Whether a lane scope belongs to group `g`: the same name, or (for the
/// Gemini lane) the flagship `gemini_argon` under `gemini`.
fn group_matches(g: &str, scope: &str) -> bool {
    scope.eq_ignore_ascii_case(g)
        || (g.eq_ignore_ascii_case(ANTIGRAVITY_GEMINI)
            && scope.eq_ignore_ascii_case(ANTIGRAVITY_GEMINI_ARGON))
}

/// Whether account `a` (`m`) is left out of group `g`: an Antigravity
/// account whose plan has no third-party models, under that lane.
fn outside_group(a: &SimAccount, m: &AcctMeta, g: Option<&str>) -> bool {
    a.provider == SubscriptionProvider::Antigravity
        && !m.third_party
        && g.and_then(antigravity_lane_of) == Some(ANTIGRAVITY_CLAUDE_GPT)
}

/// Share left (0..=100) of a window, honoring ineligibility.
fn left(w: &Window) -> f64 {
    if w.cap_usd <= 0.0 {
        0.0
    } else {
        (100.0 * w.avail() / w.cap_usd).clamp(0.0, 100.0)
    }
}

/// One lane's `(lane index, short left, week left)`.
type LaneRead = (usize, Option<f64>, Option<f64>);

/// Lane `i` of `a` as `(i, short left, week left)`; a scoped allowance
/// drawing on the general lane is bounded by it.
fn lane_read(a: &SimAccount, i: usize) -> LaneRead {
    let l = &a.lanes[i];
    let mut short = l.five.as_ref().map(left);
    let mut week = l.week.as_ref().map(left);
    if l.draws_base
        && let Some(b) = a.base_lane().filter(|b| *b != i).map(|b| &a.lanes[b])
    {
        if let Some(bf) = b.five.as_ref() {
            short = Some(short.map_or(left(bf), |s| s.min(left(bf))));
        }
        if let Some(bw) = b.week.as_ref() {
            week = Some(week.map_or(left(bw), |w| w.min(left(bw))));
        }
    }
    (i, short, week)
}

/// Lanes of `a` read for `group`: the general lane (every family on
/// Antigravity) without a group, else the lane naming it. `None` when the
/// account has no such lane.
fn lane_reads(a: &SimAccount, group: Option<&str>) -> Option<Vec<LaneRead>> {
    let ag = a.provider == SubscriptionProvider::Antigravity;
    let base = a.base_lane();
    let read = |i: usize| lane_read(a, i);
    let picked: Vec<usize> = match group {
        None if ag => (0..a.lanes.len()).collect(),
        None => base.into_iter().collect(),
        Some(g) if ag => a
            .lanes
            .iter()
            .enumerate()
            .filter(|(_, l)| l.scope.as_deref().is_some_and(|s| group_matches(g, s)))
            .map(|(i, _)| i)
            .collect(),
        Some(g) => a
            .lanes
            .iter()
            .position(|l| {
                l.scope
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(g))
            })
            .into_iter()
            .collect(),
    };
    (!picked.is_empty()).then(|| picked.into_iter().map(read).collect())
}

/// The families a quota-backed Antigravity account's lanes name.
fn lane_families(a: &SimAccount) -> impl Iterator<Item = &str> + Clone {
    a.lanes.iter().filter_map(|l| l.scope.as_deref())
}

/// [`missing_demand_share`] of an Antigravity account's lanes.
fn lane_missing_share(a: &SimAccount, shares: &BTreeMap<String, f64>) -> f64 {
    if a.provider != SubscriptionProvider::Antigravity {
        return 0.0;
    }
    missing_demand_share(lane_families(a), shares)
}

/// Whether an Antigravity account's lanes all name families that carry none
/// of the provider's demand (`shares`) while it provably lacks a demanded
/// one: it serves none of that demand (the capacity snapshot's rule).
fn serves_no_demand(a: &SimAccount, shares: &BTreeMap<String, f64>, argon: bool) -> bool {
    a.provider == SubscriptionProvider::Antigravity
        && !a.lanes.is_empty()
        && a.lanes.iter().all(|l| {
            l.scope
                .as_deref()
                .is_some_and(|s| family_share(shares, s, argon) <= 0.0)
        })
        && lane_missing_share(a, shares) > 0.0
}

/// `(state, usable_pct, week_left_pct)` of an account at one traced hour.
///
/// Without a group, an Antigravity account reads every family; with
/// `shares` (its provider's demand split by family, and whether this account
/// reports its own flagship Gemini window) only the families that carry
/// demand count, each weighed by its share as the capacity snapshot weighs
/// it ([`family_share`]). Without such a family on the account, every family
/// counts the same.
fn account_read(
    a: &SimAccount,
    group: Option<&str>,
    shares: Option<(&BTreeMap<String, f64>, bool)>,
) -> Option<(LaneState, f64, f64)> {
    let mut reads: Vec<(LaneRead, f64)> = lane_reads(a, group)?
        .into_iter()
        .map(|r| (r, 1.0))
        .collect();
    let mut missing = 0.0;
    if let Some((shares, argon)) = shares.filter(|_| group.is_none()) {
        let share = |r: &LaneRead| {
            a.lanes[r.0]
                .scope
                .as_deref()
                .map(|s| family_share(shares, s, argon))
                .filter(|v| *v > 0.0)
        };
        if reads.iter().any(|(r, _)| share(r).is_some()) {
            reads = reads
                .into_iter()
                .filter_map(|(r, _)| share(&r).map(|w| (r, w)))
                .collect();
            // Demand on families it provably lacks is room it does not have.
            missing = lane_missing_share(a, shares);
        }
    }
    let n: f64 = reads.iter().map(|(_, w)| w).sum::<f64>() + missing;
    let usable_of = |r: &LaneRead| r.1.unwrap_or(100.0).min(r.2.unwrap_or(100.0));
    let usable = reads.iter().map(|(r, w)| w * usable_of(r)).sum::<f64>() / n;
    let week = reads
        .iter()
        .map(|(r, w)| w * r.2.unwrap_or(100.0))
        .sum::<f64>()
        / n;
    let reads: Vec<LaneRead> = reads.into_iter().map(|(r, _)| r).collect();
    if !a.active {
        return Some((LaneState::Inactive, 0.0, week));
    }
    if a.lock_until.is_some() {
        return Some((LaneState::Locked, 0.0, week));
    }
    let state = if reads.iter().all(|r| r.2.is_some_and(|w| w <= 0.0)) {
        LaneState::WeekSpent
    } else if reads.iter().any(|r| usable_of(r) > 0.0) {
        LaneState::Ready
    } else {
        LaneState::Waiting5h
    };
    let usable = if state == LaneState::Ready {
        usable
    } else {
        0.0
    };
    Some((state, usable, week))
}

/// Per-hour tallies for one provider in one scenario.
#[derive(Default, Clone, Copy)]
struct HourTally {
    weight: f64,
    usable_w: f64,
    week_w: f64,
    active: usize,
    ready: usize,
    waiting: usize,
    spent: usize,
}

/// One provider's tally at one traced hour: enabled accounts weighed by
/// plan tier, as the capacity snapshot pools them, so hour 0 reads what the
/// snapshot does and usable never exceeds the weekly share left.
fn tally(
    trace: &[SimAccount],
    meta: &[AcctMeta],
    p: SubscriptionProvider,
    group: Option<&str>,
    shares: Option<&BTreeMap<String, f64>>,
) -> HourTally {
    let mut t = HourTally::default();
    for (a, m) in trace.iter().zip(meta) {
        if a.provider != p || !m.enabled || outside_group(a, m, group) {
            continue;
        }
        // Only quota-backed lanes weigh by demand: an account not polled yet
        // carries the simulator's default families, not its own.
        let shares = shares.filter(|_| m.backed).map(|s| (s, m.argon));
        // Like the capacity snapshot: a polled account reporting none of the
        // demanded families (a weekly-only Workspace plan under `claude_gpt`
        // demand) serves none of it and stays out of the pool's figures.
        if group.is_none() && shares.is_some_and(|(s, argon)| serves_no_demand(a, s, argon)) {
            // Enabled and signed in, but nothing it can serve right now.
            if a.active {
                t.active += 1;
            }
            continue;
        }
        let Some((state, usable, week)) = account_read(a, group, shares) else {
            continue;
        };
        t.weight += m.weight;
        t.usable_w += m.weight * usable;
        t.week_w += m.weight * week;
        match state {
            LaneState::Inactive => {}
            // Enabled and signed in, but nothing it can serve right now.
            LaneState::Locked => t.active += 1,
            LaneState::Ready => {
                t.active += 1;
                t.ready += 1;
            }
            LaneState::Waiting5h => {
                t.active += 1;
                t.waiting += 1;
            }
            LaneState::WeekSpent => {
                t.active += 1;
                t.spent += 1;
            }
        }
    }
    t
}

impl HourTally {
    fn usable_pct(&self) -> f64 {
        if self.weight > 0.0 {
            self.usable_w / self.weight
        } else {
            0.0
        }
    }

    fn week_pct(&self) -> f64 {
        if self.weight > 0.0 {
            self.week_w / self.weight
        } else {
            0.0
        }
    }
}

/// The quota families `input` reports for account `id` (Antigravity family
/// windows), lowercase.
fn reported_families(input: &PlannerInput, id: &str) -> BTreeSet<String> {
    input
        .quotas
        .iter()
        .filter(|q| q.account_id == id)
        .flat_map(|q| q.buckets.iter())
        .filter(|b| {
            matches!(
                b.key.kind,
                BucketKind::FamilyFiveHour | BucketKind::FamilySevenDay
            )
        })
        .filter_map(|b| b.key.scope.as_deref().map(str::to_ascii_lowercase))
        .collect()
}

/// Whether `a`'s lanes come from its own quota windows: always on an
/// account-wide provider; on Antigravity only once it reports family
/// windows (until then the simulator gives it default families).
fn quota_backed(a: &SimAccount, input: &PlannerInput) -> bool {
    a.provider != SubscriptionProvider::Antigravity || !reported_families(input, &a.id).is_empty()
}

/// The demand streams of Antigravity lane `lane` (its families' streams).
pub(crate) fn antigravity_lane_streams(world: &World, lane: &str) -> BTreeSet<StreamKey> {
    world
        .demand
        .streams
        .keys()
        .filter(|k| {
            k.provider == SubscriptionProvider::Antigravity
                && k.scope.as_deref().and_then(antigravity_lane_of) == Some(lane)
        })
        .cloned()
        .collect()
}

/// The demand streams of group `g`: those a quota-backed account of their
/// provider serves from a lane named `g`, as the simulator routes them
/// ([`SimAccount::lane_for`]: codenames such as `omelette` / `opus`,
/// versions, flagship Gemini on `gemini` without a `gemini_argon` window).
/// A provider without such an account matches streams named `g`.
fn group_streams(world: &World, input: &PlannerInput, g: &str) -> BTreeSet<StreamKey> {
    let lane = ANTIGRAVITY_LANES
        .into_iter()
        .find(|l| l.eq_ignore_ascii_case(g));
    world
        .demand
        .streams
        .keys()
        .filter(|k| {
            // An Antigravity lane is its families' demand, whichever account
            // could serve it (an unmetered plan has no lane to route it to).
            if let Some(lane) = lane.filter(|_| k.provider == SubscriptionProvider::Antigravity) {
                return k.scope.as_deref().and_then(antigravity_lane_of) == Some(lane);
            }
            let backed: Vec<&SimAccount> = world
                .accounts
                .iter()
                .filter(|a| a.provider == k.provider && quota_backed(a, input))
                .collect();
            if backed.is_empty() {
                return k
                    .scope
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(g));
            }
            backed.iter().any(|a| {
                a.lane_for(&k.scope)
                    .and_then(|i| a.lanes[i].scope.as_deref())
                    .is_some_and(|s| {
                        if a.provider == SubscriptionProvider::Antigravity {
                            group_matches(g, s)
                        } else {
                            s.eq_ignore_ascii_case(g)
                        }
                    })
            })
        })
        .cloned()
        .collect()
}

/// `p`'s hourly demand, spill and dry hours in `r`, from `streams` alone (a
/// run that recorded its stream series).
pub(crate) fn group_series(
    r: &SimResult,
    p: SubscriptionProvider,
    streams: &BTreeSet<StreamKey>,
    hours: usize,
) -> ProviderSeries {
    let mut out = ProviderSeries {
        demand_usd: vec![0.0; hours],
        spill_usd: vec![0.0; hours],
        ..ProviderSeries::default()
    };
    for (key, s) in &r.stream_series {
        if key.provider != p || !streams.contains(key) {
            continue;
        }
        for (h, (d, sp)) in out
            .demand_usd
            .iter_mut()
            .zip(out.spill_usd.iter_mut())
            .enumerate()
        {
            *d += s.demand_usd.get(h).copied().unwrap_or(0.0);
            *sp += s.spill_usd.get(h).copied().unwrap_or(0.0);
        }
    }
    // As the simulator marks a provider-hour dry.
    out.dry = out
        .demand_usd
        .iter()
        .zip(&out.spill_usd)
        .map(|(d, s)| *d > 1e-9 && *s > (0.01 * d).max(1e-9))
        .collect();
    out
}

/// `r` with every provider's series read from `streams` alone (what the
/// what-if delta compares under a group).
fn group_scoped(r: &SimResult, streams: &BTreeSet<StreamKey>) -> SimResult {
    SimResult {
        start: r.start,
        hours: r.hours,
        api_fallback_usd: 0.0,
        unmet_usd: 0.0,
        dry_hours: 0,
        providers: r
            .providers
            .keys()
            .map(|p| (*p, group_series(r, *p, streams, r.hours)))
            .collect(),
        events: Vec::new(),
        trace: None,
        natural_resets: Vec::new(),
        stream_series: BTreeMap::new(),
    }
}

/// The what-if delta from `before` to `after`, read from `streams` alone
/// when a group is asked for.
fn what_if_delta(
    world: &World,
    before: &SimResult,
    after: &SimResult,
    keep: impl Fn(SubscriptionProvider) -> bool,
    streams: Option<&BTreeSet<StreamKey>>,
) -> WhatIfDelta {
    match streams {
        Some(s) => delta_parts(
            world,
            &group_scoped(before, s),
            &group_scoped(after, s),
            keep,
        ),
        None => delta_parts(world, before, after, keep),
    }
    .into_delta()
}

/// Build the detailed forecast for `input` (its `horizon_hours` decides the
/// horizon), with `api_providers` echoed into the paid-API summary.
pub fn build_detailed_forecast(
    input: &PlannerInput,
    api_providers: &[ApiProviderSpend],
    opts: &ForecastOptions,
) -> DetailedForecast {
    // The hourly simulation holds accounts back only for the input's hard
    // locks: `opts.active_locks` also carries seconds-long transient locks,
    // which must never read as a whole hour's outage.
    detailed_forecast_of(input, api_providers, opts, scenario(input, opts))
}

/// [`build_detailed_forecast`] from `run`, an already computed
/// [`plan_run`] of exactly `input`: the same forecast without searching
/// again. A what-if in `opts` changes the world, so it ignores `run` and
/// runs its own pass.
pub fn build_detailed_forecast_from_run(
    input: &PlannerInput,
    run: &PlanRun,
    api_providers: &[ApiProviderSpend],
    opts: &ForecastOptions,
) -> DetailedForecast {
    if opts.what_if_active() {
        return build_detailed_forecast(input, api_providers, opts);
    }
    detailed_forecast_of(input, api_providers, opts, scenario_from_run(run))
}

fn detailed_forecast_of(
    input: &PlannerInput,
    api_providers: &[ApiProviderSpend],
    opts: &ForecastOptions,
    sc: Scenario<'_>,
) -> DetailedForecast {
    let world: &World = &sc.world;
    let best: &SimResult = &sc.best;
    let baseline: &SimResult = &sc.baseline;
    let group = opts.group.as_deref().map(str::to_ascii_lowercase);
    let group = group.as_deref();
    let keep = |p: SubscriptionProvider| opts.provider.is_none_or(|x| x == p);

    let meta: Vec<AcctMeta> = world
        .accounts
        .iter()
        .map(|sa| {
            let cfg = input.accounts.iter().find(|a| a.id == sa.id);
            let (label, enabled, tier, provider) = match cfg {
                Some(a) => (
                    if a.label.trim().is_empty() {
                        a.id.clone()
                    } else {
                        a.label.clone()
                    },
                    a.enabled,
                    a.plan_tier.as_str(),
                    a.provider,
                ),
                None => (sa.id.clone(), false, "", sa.provider),
            };
            let families = reported_families(input, &sa.id);
            let third_party = sa.provider != SubscriptionProvider::Antigravity
                || cfg.is_some_and(|a| {
                    in_antigravity_lane(
                        a,
                        input.quotas.iter().find(|q| q.account_id == a.id),
                        ANTIGRAVITY_CLAUDE_GPT,
                    )
                });
            AcctMeta {
                backed: sa.provider != SubscriptionProvider::Antigravity || !families.is_empty(),
                argon: families.contains(ANTIGRAVITY_GEMINI_ARGON),
                third_party,
                label,
                enabled,
                weight: nominal_tier_weight(tier),
                calibrated: sc
                    .calibration
                    .capacity(&tier_key(provider, tier), WindowKind::SevenDay)
                    .source
                    == CalibrationSource::Measured,
            }
        })
        .collect();
    let empty: Vec<Vec<SimAccount>> = Vec::new();
    let base_trace = baseline.trace.as_ref().unwrap_or(&empty);
    let best_trace = best.trace.as_ref().unwrap_or(&empty);
    // Without a group, a multi-family provider's figures follow its demand,
    // each account's families weighed as they serve it ([`family_share`]).
    let family_demand: FamilyShares = world.demand.family_shares();
    let shares = |p: SubscriptionProvider| family_demand.get(&p);
    // With a group, demand, spill and runway are that group's streams alone.
    let gstreams = group.map(|g| group_streams(world, input, g));
    let scoped: BTreeMap<SubscriptionProvider, (ProviderSeries, ProviderSeries)> = match &gstreams {
        Some(gs) => baseline
            .providers
            .keys()
            .filter(|p| keep(**p))
            .map(|p| {
                (
                    *p,
                    (
                        group_series(baseline, *p, gs, world.hours),
                        group_series(best, *p, gs, world.hours),
                    ),
                )
            })
            .collect(),
        None => BTreeMap::new(),
    };

    // Hourly series per provider.
    let mut series: BTreeMap<SubscriptionProvider, Vec<HourPoint>> = BTreeMap::new();
    let mut first_spill: [Option<usize>; 2] = [None, None];
    let mut spill_total = [0.0f64; 2];
    // A group asked for without a provider charts only the providers with
    // an account reporting it (spill still counts provider-wide).
    let charted = |p: SubscriptionProvider| {
        group.is_none()
            || opts.provider.is_some()
            || world
                .accounts
                .iter()
                .zip(&meta)
                .any(|(a, m)| a.provider == p && m.enabled && lane_reads(a, group).is_some())
    };
    // One provider's (or lane's) hourly points from its do-nothing and
    // smart-reset series, its accounts read for group `g`.
    let hour_points = |p: SubscriptionProvider,
                       base: &ProviderSeries,
                       with: &ProviderSeries,
                       g: Option<&str>|
     -> Vec<HourPoint> {
        let has_api = world.has_api_fallback(p);
        let mut pts = Vec::with_capacity(world.hours);
        for h in 0..world.hours {
            let demand = base.demand_usd.get(h).copied().unwrap_or(0.0);
            let spill_wo = base.spill_usd.get(h).copied().unwrap_or(0.0);
            let spill_w = with.spill_usd.get(h).copied().unwrap_or(0.0);
            let (unmet_wo, unmet_w) = if has_api {
                (0.0, 0.0)
            } else {
                (spill_wo, spill_w)
            };
            let tw = base_trace
                .get(h)
                .map(|t| tally(t, &meta, p, g, shares(p)))
                .unwrap_or_default();
            let tb = best_trace
                .get(h)
                .map(|t| tally(t, &meta, p, g, shares(p)))
                .unwrap_or_default();
            pts.push(HourPoint {
                t: world.t(h),
                // Read like usable: the same accounts, weights and families.
                without_resets: r1(tw.week_pct()),
                with_resets: r1(tb.week_pct()),
                api_spill_usd_without: spill_wo,
                api_spill_usd_with: spill_w,
                usable_pct_without: r1(tw.usable_pct()),
                usable_pct_with: r1(tb.usable_pct()),
                demand_usd: r2(demand),
                served_usd_without: r2((demand - spill_wo).max(0.0)),
                served_usd_with: r2((demand - spill_w).max(0.0)),
                unmet_usd_without: r2(unmet_wo),
                unmet_usd_with: r2(unmet_w),
                outcome_without: hour_outcome(
                    demand,
                    unmet_wo,
                    spill_wo,
                    tw.usable_pct(),
                    tw.active,
                    tw.ready,
                ),
                outcome_with: hour_outcome(
                    demand,
                    unmet_w,
                    spill_w,
                    tb.usable_pct(),
                    tb.active,
                    tb.ready,
                ),
                ready_count_without: tw.ready,
                ready_count_with: tb.ready,
                waiting_5h_count_without: tw.waiting,
                waiting_5h_count_with: tb.waiting,
                spent_count_without: tw.spent,
                spent_count_with: tb.spent,
            });
        }
        pts
    };
    for (p, base) in &baseline.providers {
        if !keep(*p) {
            continue;
        }
        let with = best.providers.get(p).cloned().unwrap_or_default();
        let has_api = world.has_api_fallback(*p);
        if has_api {
            for h in 0..world.hours {
                let spill_wo = base.spill_usd.get(h).copied().unwrap_or(0.0);
                let spill_w = with.spill_usd.get(h).copied().unwrap_or(0.0);
                for (k, s) in [spill_wo, spill_w].into_iter().enumerate() {
                    spill_total[k] += s;
                    if s > EPS_USD {
                        first_spill[k] = Some(first_spill[k].map_or(h, |f| f.min(h)));
                    }
                }
            }
        }
        if !charted(*p) {
            continue;
        }
        // Paid-API spill above counts provider-wide; the chart reads the
        // group's own demand and spill when one is asked for.
        let (base, with) = match scoped.get(p) {
            Some((b, w)) => (b, w.clone()),
            None => (base, with),
        };
        series.insert(*p, hour_points(*p, base, &with, group));
    }
    // Without a group, each Antigravity lane also gets its own series.
    let mut lane_series: BTreeMap<String, Vec<HourPoint>> = BTreeMap::new();
    let ag = SubscriptionProvider::Antigravity;
    if group.is_none() && series.contains_key(&ag) {
        for lane in ANTIGRAVITY_LANES {
            if !sc
                .runway
                .iter()
                .any(|r| r.provider == ag && r.group.as_deref() == Some(lane))
            {
                continue;
            }
            let streams = antigravity_lane_streams(world, lane);
            let b = group_series(baseline, ag, &streams, world.hours);
            let w = group_series(best, ag, &streams, world.hours);
            lane_series.insert(
                format!("{}:{lane}", ag.as_str()),
                hour_points(ag, &b, &w, Some(lane)),
            );
        }
    }

    // Swimlanes (smart-reset scenario). Without a group, an Antigravity
    // account gets one per lane it belongs to (`tag`); otherwise one, read
    // for the group.
    let mut swimlanes = Vec::new();
    // Per swimlane: (account, lanes it follows).
    let mut swim_of: Vec<(usize, Vec<usize>)> = Vec::new();
    for (ai, sa) in world.accounts.iter().enumerate() {
        let m = &meta[ai];
        if !keep(sa.provider) || !m.enabled {
            continue;
        }
        let tags: Vec<Option<&str>> =
            if group.is_none() && sa.provider == SubscriptionProvider::Antigravity {
                ANTIGRAVITY_LANES
                    .into_iter()
                    .filter(|l| !outside_group(sa, m, Some(l)) && lane_reads(sa, Some(l)).is_some())
                    .map(Some)
                    .collect()
            } else if outside_group(sa, m, group) || lane_reads(sa, group).is_none() {
                Vec::new()
            } else {
                vec![None]
            };
        let monthly = sa.primary_weeks().any(Window::is_month);
        for tag in tags {
            let g = tag.or(group);
            let mut segments: Vec<SwimlaneSegment> = Vec::new();
            for (h, hour) in best_trace.iter().enumerate() {
                let Some((state, usable, week)) = account_read(&hour[ai], g, None) else {
                    continue;
                };
                let (t, end) = (world.t(h), world.t(h + 1));
                match segments.last_mut() {
                    Some(s) if s.state == state => {
                        s.end_t = end;
                        s.end_usable_pct = r1(usable);
                        s.week_left_pct = r1(week);
                    }
                    _ => segments.push(SwimlaneSegment {
                        start_t: t,
                        end_t: end,
                        state,
                        start_usable_pct: r1(usable),
                        end_usable_pct: r1(usable),
                        week_left_pct: r1(week),
                    }),
                }
            }
            let followed: Vec<usize> = lane_reads(sa, g)
                .map(|r| r.into_iter().map(|x| x.0).collect())
                .unwrap_or_default();
            swim_of.push((ai, followed));
            swimlanes.push(AccountSwimlane {
                account_id: sa.id.clone(),
                account_label: m.label.clone(),
                provider: sa.provider,
                tier_weight: m.weight,
                calibrated: m.calibrated,
                segments,
                events: Vec::new(),
                group: if sa.provider == SubscriptionProvider::Antigravity {
                    g.map(str::to_string)
                } else {
                    None
                },
                estimated: input.is_estimated(&sa.id) && reads_gemini_lane(g),
                monthly,
            });
        }
    }
    // The swimlanes of an account, and the one following one of its lanes.
    let swims_of = |ai: usize| -> Vec<usize> {
        swim_of
            .iter()
            .enumerate()
            .filter(|(_, (a, _))| *a == ai)
            .map(|(si, _)| si)
            .collect()
    };
    let swim_for_lane = |ai: usize, li: usize| -> Option<usize> {
        swim_of
            .iter()
            .position(|(a, lanes)| *a == ai && lanes.contains(&li))
    };
    let lane_group =
        |ai: usize, li: usize| -> Option<String> { world.accounts[ai].lanes[li].scope.clone() };

    // Weekly windows each account rolled in each hour, with what they held
    // just before: a 5h refill in the same hour is scored against the week
    // as it was, so a week-bound 5h adds 0 and the pair never tops 100%.
    let mut week_refills: BTreeMap<(usize, usize), Vec<(usize, f64)>> = BTreeMap::new();
    for r in best
        .natural_resets
        .iter()
        .filter(|r| r.sel == WindowSel::Week)
    {
        week_refills
            .entry((r.hour, r.account))
            .or_default()
            .push((r.lane, r.used_usd));
    }

    // Natural resets.
    let mut waste_risks = Vec::new();
    for r in &best.natural_resets {
        let Some(si) = swim_for_lane(r.account, r.lane) else {
            continue;
        };
        if r.cap_usd <= 0.0 {
            continue;
        }
        let n = swim_of[si].1.len() as f64;
        let used_pct = 100.0 * r.used_usd / r.cap_usd;
        let unused_usd = (r.cap_usd - r.used_usd).max(0.0);
        let unused_pct = 100.0 - used_pct;
        let at = world.t(r.hour);
        let weekly = r.sel == WindowSel::Week;
        let Some(post) = best_trace.get(r.hour).map(|h| &h[r.account]) else {
            continue;
        };
        // An account the router skips (needs sign-in) gains nothing.
        if !post.active {
            continue;
        }
        // What the refill makes usable: the lane's usable share right after
        // the roll minus the same lane with the refilled window put back as
        // it was. This honors the other window, eligibility and the general
        // lane a scoped allowance draws on, so a refill that frees nothing
        // (a week-bound 5h, a flagged family, a spent general week) adds 0.
        let usable = |a: &SimAccount| {
            let (_, s, w) = lane_read(a, r.lane);
            s.unwrap_or(100.0).min(w.unwrap_or(100.0))
        };
        // A weekly refill is scored against the hour as it ended; a 5h
        // refill against it with any same-hour weekly roll put back (the
        // weekly event already carries that gain).
        let mut base = post.clone();
        if !weekly {
            for &(lane, used) in week_refills
                .get(&(r.hour, r.account))
                .map_or(&[][..], Vec::as_slice)
            {
                if let Some(w) = base.lanes.get_mut(lane).and_then(|l| l.week.as_mut()) {
                    w.used_usd = used;
                }
            }
        }
        let mut pre = base.clone();
        let l = &mut pre.lanes[r.lane];
        let refilled = if weekly { &mut l.week } else { &mut l.five };
        if let Some(w) = refilled {
            w.used_usd = r.used_usd;
        }
        let adds_pct = (usable(&base) - usable(&pre)).max(0.0) / n;
        let m = &meta[r.account];
        if weekly && unused_pct / n > WASTE_RISK_PCT {
            waste_risks.push(WasteRisk {
                account_id: world.accounts[r.account].id.clone(),
                account_label: m.label.clone(),
                provider: world.accounts[r.account].provider,
                group: lane_group(r.account, r.lane),
                resets_at: at,
                predicted_unused_pct: r1(unused_pct / n),
                predicted_unused_usd: r2(unused_usd),
                calibrated: m.calibrated,
            });
        }
        if adds_pct < MIN_UNLOCK_PCT && !weekly {
            continue;
        }
        swimlanes[si].events.push(SwimlaneEvent {
            at,
            kind: if weekly {
                ForecastEventKind::Reset7d
            } else {
                ForecastEventKind::Reset5h
            },
            group: lane_group(r.account, r.lane),
            adds_pct: r1(adds_pct),
            wasted_pct: if weekly { r1(unused_pct / n) } else { 0.0 },
            wasted_usd: if weekly { r2(unused_usd) } else { 0.0 },
            calibrated: m.calibrated,
            monthly: false,
        });
    }

    // Planned redemptions.
    let mut applied_uses: BTreeMap<String, u32> = BTreeMap::new();
    for e in best.events.iter().filter(|e| e.applied) {
        let g = &world.grants[e.grant_index];
        *applied_uses.entry(g.grant.id.clone()).or_default() += 1;
        let ai = g.account_index;
        let swims = swims_of(ai);
        if swims.is_empty() {
            continue;
        }
        let sa = &world.accounts[ai];
        let cap = if g
            .grant
            .clears
            .iter()
            .any(|c| matches!(c, GrantClears::SevenDay | GrantClears::ScopedWeekly))
        {
            sa.cap_7d_usd
        } else {
            sa.cap_5h_usd
        };
        let pct = |usd: f64| {
            if cap > 0.0 {
                r1(100.0 * usd / cap)
            } else {
                0.0
            }
        };
        let wasted = (e.recovered_usd - e.usable_usd).max(0.0);
        for si in swims {
            // Tagged with the swimlane's lane, so an account with one
            // swimlane per Antigravity lane lists each once, in its lane.
            let group = swimlanes[si].group.clone();
            swimlanes[si].events.push(SwimlaneEvent {
                at: e.at,
                kind: ForecastEventKind::GrantRedeem,
                group,
                adds_pct: pct(e.recovered_usd).min(100.0),
                wasted_pct: pct(wasted).min(100.0),
                wasted_usd: r2(wasted),
                calibrated: meta[ai].calibrated,
                monthly: false,
            });
        }
    }
    // Grants lapsing inside the horizon with uses left.
    let end = world.t(world.hours);
    let mut seen = std::collections::BTreeSet::new();
    for g in &world.grants {
        if !seen.insert(g.grant.id.clone()) {
            continue;
        }
        let Some(exp) = g.grant.expires_at.filter(|e| *e > world.start && *e <= end) else {
            continue;
        };
        let used = applied_uses.get(&g.grant.id).copied().unwrap_or(0);
        if used >= g.grant.resets_left.max(1) {
            continue;
        }
        let ai = g.account_index;
        let swims = swims_of(ai);
        if swims.is_empty() {
            continue;
        }
        let h =
            ((exp - world.start).num_hours().max(0) as usize).min(world.hours.saturating_sub(1));
        let at_exp = best_trace
            .get(h)
            .map(|t| &t[ai])
            .unwrap_or(&world.accounts[ai]);
        let (wasted, _) = recoverable(at_exp, &g.grant);
        let cap = world.accounts[ai].cap_7d_usd;
        for si in swims {
            let group = swimlanes[si].group.clone();
            swimlanes[si].events.push(SwimlaneEvent {
                at: exp,
                kind: ForecastEventKind::GrantExpire,
                group,
                adds_pct: 0.0,
                wasted_pct: if cap > 0.0 {
                    r1((100.0 * wasted / cap).min(100.0))
                } else {
                    0.0
                },
                wasted_usd: r2(wasted),
                calibrated: meta[ai].calibrated,
                monthly: false,
            });
        }
    }
    // Windows running out.
    for (si, (ai, lanes)) in swim_of.iter().enumerate() {
        let ai = *ai;
        for (h0, pair) in best_trace.windows(2).enumerate() {
            let h = h0 + 1;
            let (prev, cur) = (&pair[0][ai], &pair[1][ai]);
            if !cur.active {
                continue;
            }
            for &li in lanes {
                for sel in [WindowSel::Five, WindowSel::Week] {
                    let get = |a: &SimAccount| match sel {
                        WindowSel::Five => a.lanes[li].five.as_ref().map(left),
                        WindowSel::Week => a.lanes[li].week.as_ref().map(left),
                    };
                    if let (Some(p), Some(c)) = (get(prev), get(cur))
                        && p > 0.0
                        && c <= 0.0
                    {
                        swimlanes[si].events.push(SwimlaneEvent {
                            at: world.t(h),
                            kind: match sel {
                                WindowSel::Five => ForecastEventKind::Exhaust5h,
                                WindowSel::Week => ForecastEventKind::Exhaust7d,
                            },
                            group: lane_group(ai, li),
                            adds_pct: 0.0,
                            wasted_pct: 0.0,
                            wasted_usd: 0.0,
                            calibrated: meta[ai].calibrated,
                            monthly: false,
                        });
                    }
                }
            }
        }
    }
    for s in &mut swimlanes {
        for e in &mut s.events {
            e.monthly = s.monthly;
        }
        s.events
            .sort_by(|a, b| a.at.cmp(&b.at).then(a.kind.cmp(&b.kind)));
    }

    // Unlocks across the pool.
    // Pools per provider and Antigravity lane.
    let mut pool_weight: BTreeMap<(SubscriptionProvider, Option<String>), f64> = BTreeMap::new();
    for s in &swimlanes {
        *pool_weight
            .entry((s.provider, s.group.clone()))
            .or_default() += s.tier_weight;
    }
    let mut unlocks: Vec<ForecastUnlock> = swimlanes
        .iter()
        .flat_map(|s| {
            let total = pool_weight
                .get(&(s.provider, s.group.clone()))
                .copied()
                .unwrap_or(0.0);
            s.events
                .iter()
                .filter(|e| {
                    matches!(
                        e.kind,
                        ForecastEventKind::Reset5h
                            | ForecastEventKind::Reset7d
                            | ForecastEventKind::GrantRedeem
                    ) && e.adds_pct >= MIN_UNLOCK_PCT
                })
                .map(move |e| ForecastUnlock {
                    at: e.at,
                    provider: s.provider,
                    account_id: s.account_id.clone(),
                    account_label: s.account_label.clone(),
                    kind: e.kind,
                    group: e.group.clone(),
                    adds_account_pct: e.adds_pct,
                    adds_pool_pct: if total > 0.0 {
                        r1(e.adds_pct * s.tier_weight / total)
                    } else {
                        0.0
                    },
                    wasted_pct: e.wasted_pct,
                    wasted_usd: e.wasted_usd,
                    calibrated: e.calibrated,
                    monthly: e.monthly,
                })
        })
        .collect();
    unlocks.sort_by(|a, b| {
        a.at.cmp(&b.at)
            .then(a.provider.cmp(&b.provider))
            .then(a.account_id.cmp(&b.account_id))
    });
    waste_risks.sort_by(|a, b| {
        a.resets_at
            .cmp(&b.resets_at)
            .then(a.account_id.cmp(&b.account_id))
    });

    let at_hour = |h: Option<usize>| h.map(|h| world.t(h));
    // Whether any provider shown falls back to paid API.
    let kept: Vec<SubscriptionProvider> = baseline
        .providers
        .keys()
        .copied()
        .filter(|p| keep(*p))
        .collect();
    let api_fallback_available = if kept.is_empty() {
        world.api_fallback_available
    } else {
        kept.iter().any(|p| world.has_api_fallback(*p))
    };
    let paid_api = PaidApiForecast {
        api_fallback_available,
        first_spill_at_without: at_hour(first_spill[0]),
        first_spill_at_with: at_hour(first_spill[1]),
        total_spill_usd_without: r2(spill_total[0]),
        total_spill_usd_with: r2(spill_total[1]),
        saved_usd: r2((spill_total[0] - spill_total[1]).max(0.0)),
        providers: api_providers.to_vec(),
    };

    // The real-time snapshot sees every lock, hard and transient, by its own
    // end: capacity puts in the end a hard one is expected to have.
    let mut snapshot_locks = input.active_locks.clone();
    for (id, until) in &opts.active_locks {
        let e = snapshot_locks.entry(id.clone()).or_insert(*until);
        *e = (*e).max(*until);
    }
    // Resting accounts (and, in a what-if, offline ones) serve nothing now.
    let mut priorities = input.routing_priorities.clone();
    for id in &opts.offline_accounts {
        priorities.insert(id.clone(), RoutingPriority::Rest);
    }
    let capacity = compute_capacity_with_priorities(
        input,
        &sc.calibration,
        &sc.runway,
        &snapshot_locks,
        &BTreeMap::new(),
        &priorities,
    );
    let model_groups = capacity
        .providers
        .into_iter()
        .filter(|p| keep(p.provider))
        .flat_map(|p| p.model_groups)
        .filter(|g| group.is_none_or(|x| g.group == x))
        .collect();
    let calibration = sc
        .tier_calibration
        .iter()
        .filter(|c| {
            opts.provider
                .is_none_or(|p| c.tier_key.starts_with(&format!("{}:", p.as_str())))
        })
        .cloned()
        .collect();
    // Antigravity's lane runways are already their lanes' own: under a
    // group naming a lane only that lane's stays; under any other group one
    // runway reads the group's demand.
    let req_lane = group.and_then(|g| {
        ANTIGRAVITY_LANES
            .into_iter()
            .find(|l| l.eq_ignore_ascii_case(g))
    });
    let mut runway: Vec<RunwaySummary> = Vec::new();
    let mut ag_scoped = false;
    for r in sc.runway.iter().filter(|r| keep(r.provider)) {
        let lane = r.group.as_deref().filter(|_| r.provider == ag);
        match (lane, group, req_lane) {
            (Some(_), None, _) => runway.push(r.clone()),
            (Some(l), Some(_), Some(req)) => {
                if l == req {
                    runway.push(r.clone());
                }
            }
            (Some(_), Some(_), None) => {
                if !ag_scoped {
                    ag_scoped = true;
                    runway.push(match scoped.get(&r.provider) {
                        Some((b, w)) => runway_summary(world, r.provider, b, w),
                        None => RunwaySummary {
                            group: None,
                            ..r.clone()
                        },
                    });
                }
            }
            (None, _, _) => runway.push(match scoped.get(&r.provider) {
                Some((b, w)) => runway_summary(world, r.provider, b, w),
                None => r.clone(),
            }),
        }
    }

    // A Gemini runway an estimated seat serves in rests on estimates.
    let estimated_active = crate::optimizer::estimated_seat_active(world, input);
    for r in runway
        .iter_mut()
        .filter(|r| r.provider == ag && reads_gemini_lane(r.group.as_deref().or(group)))
    {
        r.estimated = estimated_active;
    }

    DetailedForecast {
        generated_at: input.now,
        horizon_hours: world.hours,
        provider: opts.provider,
        group: group.map(str::to_string),
        runway,
        value: sc.value,
        series,
        lane_series,
        swimlanes,
        unlocks,
        waste_risks,
        paid_api,
        model_groups,
        calibration,
        what_if: sc.what_if,
        estimates_applied: input.estimates_applied(),
    }
}

/// Whether a read of Antigravity `group` (a lane, a family, or none: the
/// whole provider) covers the Gemini lane, where estimates live.
fn reads_gemini_lane(group: Option<&str>) -> bool {
    group.is_none_or(|g| antigravity_lane_of(g).unwrap_or(ANTIGRAVITY_GEMINI) == ANTIGRAVITY_GEMINI)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_dry_hours_are_a_per_hour_union_across_providers() {
        use crate::simulator::ProviderSeries;
        let start = DateTime::parse_from_rfc3339("2026-12-07T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut input = PlannerInput::new(start);
        input.horizon_hours = Some(168);
        let (world, _) = build_world(&input);
        let base = world.simulate(&world.empty_schedule(), false);
        let hours = base.hours;
        let dry_from = |from: usize| -> SimResult {
            let mut r = base.clone();
            r.providers.clear();
            for p in [
                SubscriptionProvider::ClaudeCode,
                SubscriptionProvider::Codex,
            ] {
                r.providers.insert(
                    p,
                    ProviderSeries {
                        dry: (0..hours).map(|h| h >= from).collect(),
                        ..ProviderSeries::default()
                    },
                );
            }
            r
        };
        // Both providers go dry 40 hours earlier (hour 100 -> hour 60): the
        // headline loses 40 hours, as the runway does, never 80.
        let d = delta_parts(&world, &dry_from(100), &dry_from(60), |_| true);
        assert_eq!(d.dry_before, hours - 100);
        assert_eq!(d.dry_after, hours - 60);
        assert_eq!(d.hours_gained(), -40.0);
        assert_eq!((d.runway_before, d.runway_after), (Some(100), Some(60)));
        // Hours where only one is dry still count.
        let mut split = dry_from(hours);
        split
            .providers
            .get_mut(&SubscriptionProvider::ClaudeCode)
            .unwrap()
            .dry = (0..hours).map(|h| (10..20).contains(&h)).collect();
        split
            .providers
            .get_mut(&SubscriptionProvider::Codex)
            .unwrap()
            .dry = (0..hours).map(|h| (15..25).contains(&h)).collect();
        assert_eq!(union_dry_hours(&split, &|_| true), 15);
        assert_eq!(
            union_dry_hours(&split, &|p| p == SubscriptionProvider::Codex),
            10
        );
    }

    #[test]
    fn what_if_summaries_read_as_plain_english() {
        assert_eq!(fmt_span(52.0), "2d 4h");
        assert_eq!(fmt_span(-5.0), "5h");
        assert_eq!(fmt_span(72.0), "3d");
        assert_eq!(
            delta_summary(52.0, -38.2, true),
            "+2d 4h runway \u{b7} \u{2212}$38 paid API"
        );
        assert_eq!(
            delta_summary(-5.0, 12.0, true),
            "\u{2212}5h runway \u{b7} +$12 paid API"
        );
        assert_eq!(
            delta_summary(0.2, 0.3, true),
            "Same runway \u{b7} same paid API"
        );
        assert_eq!(delta_summary(3.0, -50.0, false), "+3h runway");
    }

    #[test]
    fn what_if_is_active_only_when_something_changes() {
        let mut o = ForecastOptions::default();
        assert!(!o.what_if_active());
        o.demand_multiplier = Some(1.0);
        assert!(!o.what_if_active());
        o.demand_multiplier = Some(1.5);
        assert!(o.what_if_active());
        let o = ForecastOptions {
            preview_grant_id: Some("g".into()),
            ..ForecastOptions::default()
        };
        assert!(o.what_if_active());
    }
}
