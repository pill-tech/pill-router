//! Horizon beam-search banked-reset optimizer.
//!
//! Each grant can be redeemed at one of a few candidate hours (or never). The
//! search walks grants in expiry order, keeps the best `beam_width` partial
//! schedules, and scores each by simulating the whole horizon:
//!
//! ```text
//! NetValue = avoided_shortfall_usd
//!          + recovered_working_hours * value_per_hour_usd
//!          - forfeited_natural_refill_usd
//!          - unused_grant_opportunity_cost
//! ```
//!
//! The avoided shortfall is the paid-API spill saved plus the unmet demand
//! served, each provider judged by whether its own routes fall back to a paid
//! API tier. Working hours only carry a value for providers without such a
//! fallback: with one, the work keeps going and its only cost is the spill,
//! already counted in `avoided_api_fallback_usd`. A spent banked grant is
//! credited only with the capacity demand actually uses before the cleared
//! windows next refill, so clearing a window that would have refilled for
//! free counts as waste. A grant sized by the weekly capacity it clears is
//! netted only against the use of cleared weekly windows: a 5h window it also
//! clears refills every few hours anyway.
//!
//! Candidate hours encode the three triggers: shortfall rescue (weekly window
//! dry, or a 5h dip whose next-24h spill exceeds the per-day paid-API
//! threshold, so plain 5h blips never qualify), expiry harvest (highest
//! *usable* recoverable capacity before the grant lapses, preferring later
//! hours on ties), and redemptions that are worth nothing are pruned.
//!
//! Multi-use grants (`resets_left > 1`) contribute one slot per use, and
//! candidate hours are recomputed against each partial schedule's own
//! simulation, so a second use (or another grant) can chain onto the next
//! shortfall that only appears after the first redemption.
//!
//! The beam ranks partial schedules by the same terms discounted by the hour
//! they happen (see `SEARCH_DISCOUNT_HALF_LIFE_HOURS`), so a live outage is
//! rescued now rather than a grant held for a bigger recovery days later.
//! Reported values stay undiscounted, and so does the final pruning of
//! redemptions worth (almost) nothing, with one exception below.
//!
//! A grant that rescues a provider that is dry right now, with positive
//! undiscounted value, is never deferred to a later hour in the hope of a
//! bigger fill: the live pool is rescued first, and later grants still chain
//! onto later shortfalls.
//!
//! A week restart under demand its account cannot carry for a whole week
//! only moves the account's refills earlier: the horizon holds as many
//! refills either way, so its undiscounted value sees only the refill given
//! up. When the beam's own discounted ranking still picks it right now, as
//! a live rescue on an account out for longer than a 5h window, the final
//! pruning keeps it. It is never forced over a later hour the beam ranks
//! higher.
//!
//! Auto grants are searched first; suggest-only grants are then searched on
//! top of the fixed auto schedule, so a suggestion can never displace a grant
//! that would actually be spent.

use chrono::{DateTime, Duration, Utc};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::Instant;

use pill_router_core::config::PlannerConfig;
use pill_router_core::grants::{EffectiveConsume, GrantScope, ResetPolicyConfig};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{
    ANTIGRAVITY_CLAUDE_GPT, ANTIGRAVITY_GEMINI, ANTIGRAVITY_LANES, BucketKind,
    scoped_weekly_codename_family,
};
use pill_router_core::routing::{RoutingHint, RoutingHintKind};

use crate::calibration::{
    Calibration, CalibrationSample, WindowKind, active_segment_readings, derive_samples,
    repeats_in_active_segment, tier_key,
};
use crate::capacity::in_antigravity_lane;
use crate::demand::{DemandProfile, quota_observed_rates_with_history};
use crate::forecast::{antigravity_lane_streams, group_series};
use crate::model_locks::{model_lockouts, plan_excluded_accounts, with_model_lockouts};
use crate::simulator::{
    DRY_FRAC, ProviderSeries, RedemptionEvent, Schedule, SimAccount, SimResult, Window, WindowSel,
    World, attach_grants, build_accounts_with_locks_and_priorities, clear_targets,
    giveback_five_usd, giveback_weekly_usd, recoverable, recoverable_for_targets,
};
use crate::types::*;

/// Weight on recoverable capacity for grants that lapse inside the horizon.
pub const HARVEST_WEIGHT: f64 = 0.5;
/// Option value kept by not spending a non-expiring grant (fraction of its size).
pub const OPTION_FRACTION: f64 = 0.05;
pub const MAX_RESCUE_CANDIDATES: usize = 6;
pub const MAX_HARVEST_CANDIDATES: usize = 3;
/// A redemption must add at least this much undiscounted net value to be
/// kept, except a live week restart the beam ranks first (this much
/// discounted value).
pub const MIN_GAIN_USD: f64 = 0.5;
/// Share of a non-expiring grant's capacity that is wasted (cleared while
/// unused) counted as opportunity cost: that grant could instead have rescued
/// a fully drained window later. A redemption breaks even once demand uses
/// about `w / (1 + w)` (13%) of the grant's size, the same share on every
/// tier: nearly empty lanes and resets due to refill anyway are still kept,
/// while a meaningful rescue on a big account is not turned down.
pub const NONEXPIRING_WASTE_WEIGHT: f64 = 0.15;
/// Recovered capacity only counts as harvestable up to the provider's
/// forecast demand over this many following hours.
pub const HARVEST_DEMAND_WINDOW_HOURS: usize = 168;
/// Spill horizon used to judge a 5h dip against the per-day threshold.
pub const DIP_SPILL_WINDOW_HOURS: usize = 24;
/// `requires_limit` grants expiring within this window get a reach-limit hint.
pub const REACH_LIMIT_WINDOW_HOURS: i64 = 72;
/// An account is "freshly reset" when more than this share of its week is ahead.
pub const FRESH_RESET_AHEAD: f64 = 0.75;
/// A grant that lapses inside the horizon can be a live rescue when its
/// account is locked for longer than this (a 5h window): a lock that ends
/// sooner is a brief dip the expiry harvest outlasts. The live-rescue tests
/// still apply (see `live_rescue` and `keeps_live_restart`).
pub const LIVE_RESCUE_LONG_LOCK_HOURS: i64 = 5;
/// The beam search ranks partial schedules by a discounted (net present)
/// value: a dollar of shortfall avoided, or of grant wasted, this many hours
/// out weighs half as much as one now. Rescuing a live outage then beats
/// waiting days for a slightly bigger recovery. Reported values stay
/// undiscounted.
pub const SEARCH_DISCOUNT_HALF_LIFE_HOURS: f64 = 36.0;

/// Milliseconds since `t` (debug timings).
fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn search_discount(h: usize) -> f64 {
    0.5_f64.powf(h as f64 / SEARCH_DISCOUNT_HALF_LIFE_HOURS)
}

/// Mean of the search discount over `span` hours starting at hour `start`.
fn spread_discount(start: usize, span: f64) -> f64 {
    let k = std::f64::consts::LN_2 / SEARCH_DISCOUNT_HALF_LIFE_HOURS;
    let x = k * span.max(0.0);
    let mean = if x < 1e-9 { 1.0 } else { -(-x).exp_m1() / x };
    search_discount(start) * mean
}

pub fn provider_name(p: SubscriptionProvider) -> &'static str {
    match p {
        SubscriptionProvider::ClaudeCode => "Claude Code",
        SubscriptionProvider::Codex => "Codex",
        SubscriptionProvider::Antigravity => "Antigravity",
        SubscriptionProvider::Muse => "Muse",
    }
}

fn fmt_t(t: DateTime<Utc>) -> String {
    t.format("%a %d %b %H:%M UTC").to_string()
}

fn fmt_hours(h: f64) -> String {
    if h >= 48.0 {
        format!("{:.1} days", h / 24.0)
    } else {
        format!("{h:.0}h")
    }
}

/// Scores schedules against the do-nothing baseline.
pub struct Objective<'a> {
    pub world: &'a World,
    pub baseline: &'a SimResult,
    pub config: &'a PlannerConfig,
    pub expiring: Vec<bool>,
    pub best_recoverable: Vec<f64>,
    pub grant_value: Vec<f64>,
    /// Whether each grant slot is sized by the weekly capacity it clears
    /// (else by its 5h windows).
    pub grant_sized_weekly: Vec<bool>,
    /// `clear_targets` of each grant slot on its account. Lane names and
    /// shapes never change during a simulation, so they hold at every hour.
    pub grant_targets: Vec<Vec<(usize, WindowSel)>>,
    /// [`search_discount`] of every hour of the horizon.
    discount: Vec<f64>,
    /// The baseline's [`World::no_fallback_dry_flags`] and their count.
    baseline_no_fallback_dry: Vec<bool>,
    baseline_no_fallback_dry_hours: usize,
}

impl<'a> Objective<'a> {
    pub fn new(world: &'a World, baseline: &'a SimResult, config: &'a PlannerConfig) -> Self {
        let end = world.t(world.hours);
        let trace = baseline.trace.as_ref();
        let mut expiring = Vec::new();
        let mut best_recoverable = Vec::new();
        let mut grant_value = Vec::new();
        let mut grant_sized_weekly = Vec::new();
        let mut grant_targets = Vec::new();
        for g in &world.grants {
            expiring.push(g.grant.expires_at.is_some_and(|e| e <= end));
            let acct = &world.accounts[g.account_index];
            let targets = clear_targets(acct, &g.grant);
            // A grant's size is the weekly capacity it clears: a 5h window it
            // also clears refills every few hours anyway, so counting it on
            // top would charge a weekly reset for a 5h window that already
            // rolled over. Only a 5h-only grant is sized by its 5h windows.
            let sized_by = if targets.iter().any(|(_, s)| *s == WindowSel::Week) {
                WindowSel::Week
            } else {
                WindowSel::Five
            };
            grant_sized_weekly.push(sized_by == WindowSel::Week);
            grant_value.push(
                targets
                    .iter()
                    .filter(|(_, sel)| *sel == sized_by)
                    .filter_map(|(l, sel)| match sel {
                        WindowSel::Five => acct.lanes[*l].five.as_ref(),
                        WindowSel::Week => acct.lanes[*l].week.as_ref(),
                    })
                    .map(|w| w.cap_usd)
                    .sum(),
            );
            let mut best: f64 = 0.0;
            if let Some(tr) = trace {
                let series = baseline.providers.get(&acct.provider);
                for (h, state) in tr.iter().enumerate() {
                    let state = &state[g.account_index];
                    if let Some(rec) = usable_recoverable(world, g, state, h, &targets) {
                        best = best.max(harvestable(rec, series, h));
                    }
                }
            }
            best_recoverable.push(best);
            grant_targets.push(targets);
        }
        let baseline_no_fallback_dry = world.no_fallback_dry_flags(&baseline.providers);
        Self {
            world,
            baseline,
            config,
            expiring,
            best_recoverable,
            grant_value,
            grant_sized_weekly,
            grant_targets,
            discount: (0..world.hours).map(search_discount).collect(),
            baseline_no_fallback_dry_hours: baseline_no_fallback_dry.iter().filter(|d| **d).count(),
            baseline_no_fallback_dry,
        }
    }

    /// [`search_discount`] of hour `h`, from the table when inside the horizon.
    fn discount_at(&self, h: usize) -> f64 {
        self.discount
            .get(h)
            .copied()
            .unwrap_or_else(|| search_discount(h))
    }

    /// [`Objective::evaluate`] for ranking only: the simulation leaves out
    /// what scoring never reads ([`World::simulate_search`]), so the value
    /// is the same.
    pub(crate) fn evaluate_search(&self, schedule: &Schedule) -> (ValueBreakdown, SimResult) {
        let sim = self.world.simulate_search(schedule);
        let v = self.score(&sim);
        (v, sim)
    }

    /// Value of `hours` of recovered working time on providers without a
    /// paid fallback (see [`World::no_fallback_dry_hours`]). With a fallback
    /// the work never stops, so the spill cost alone is what a reset saves.
    pub fn hours_value(&self, hours: f64) -> f64 {
        hours * self.config.value_per_hour_usd
    }

    /// Usable capacity grant slot `gi`'s redemption `e` is netted against:
    /// only cleared weekly windows for a weekly-sized grant, so a 5h window
    /// that refills on its own never shrinks the waste of a weekly reset.
    pub fn usable_for_grant(&self, gi: usize, e: &RedemptionEvent) -> f64 {
        if self.grant_sized_weekly[gi] {
            e.weekly_usable_usd
        } else {
            e.usable_usd
        }
    }

    /// Opportunity cost of grant slot `gi` (non-expiring) redeemed as `e`.
    fn nonexpiring_waste(&self, gi: usize, e: &RedemptionEvent) -> f64 {
        self.option_cost(gi).max(
            NONEXPIRING_WASTE_WEIGHT
                * (self.grant_value[gi] - self.usable_for_grant(gi, e)).max(0.0),
        )
    }

    fn option_cost(&self, gi: usize) -> f64 {
        OPTION_FRACTION * self.grant_value[gi]
            / self.world.grants[gi].grant.resets_left.max(1) as f64
    }

    pub fn evaluate(&self, schedule: &Schedule) -> (ValueBreakdown, SimResult) {
        let sim = self.world.simulate(schedule, false);
        let v = self.score(&sim);
        (v, sim)
    }

    pub fn score(&self, sim: &SimResult) -> ValueBreakdown {
        let avoided = self.baseline.api_fallback_usd - sim.api_fallback_usd;
        // Without a paid fallback the shortfall is unmet work: what a reset
        // serves still counts, at its API-equivalent value, so the grant's
        // own size (in the same units) cannot drown it out.
        let avoided_shortfall = avoided + (self.baseline.unmet_usd - sim.unmet_usd);
        let hours = self.baseline.dry_hours as f64 - sim.dry_hours as f64;
        let lost_hours = self.baseline_no_fallback_dry_hours as f64
            - self.world.no_fallback_dry_hours(&sim.providers) as f64;
        let forfeited = sim
            .events
            .iter()
            .filter(|e| e.applied)
            .map(|e| e.forfeited_usd)
            .sum::<f64>();
        let applied_events = first_applied(sim, self.world.grants.len());
        let mut opp = 0.0;
        for (gi, applied) in applied_events.into_iter().enumerate() {
            opp += match (applied, self.expiring[gi]) {
                (Some(e), true) => {
                    HARVEST_WEIGHT * (self.best_recoverable[gi] - e.recovered_usd).max(0.0)
                }
                (Some(e), false) => self.nonexpiring_waste(gi, e),
                (None, true) => HARVEST_WEIGHT * self.best_recoverable[gi],
                (None, false) => 0.0,
            };
        }
        let hours_value = self.hours_value(lost_hours);
        ValueBreakdown {
            avoided_api_fallback_usd: avoided,
            recovered_working_hours: hours,
            recovered_hours_value_usd: hours_value,
            forfeited_natural_refill_usd: forfeited,
            unused_grant_opportunity_cost: opp,
            net_value_usd: avoided_shortfall + hours_value - forfeited - opp,
        }
    }

    /// Discounted value the beam search ranks schedules by (see
    /// [`SEARCH_DISCOUNT_HALF_LIFE_HOURS`]): shortfall avoided and working
    /// hours recovered count by the hour they happen, refills forfeited by
    /// the hour they are given up. A non-expiring grant's waste is weighed
    /// like the use it is netted against: discounted over the hours its
    /// usable capacity serves forecast demand from the redemption on, so a
    /// slow rescue that is worth it undiscounted still is, while the same
    /// rescue sooner ranks higher. An expiring grant's harvest cost stays
    /// undiscounted, so a lapsing grant is still harvested at its best hour
    /// before expiry, never early.
    pub fn search_score(&self, sim: &SimResult) -> f64 {
        let hours = self.world.hours;
        let mut v = 0.0;
        for (p, base) in &self.baseline.providers {
            let Some(with) = sim.providers.get(p) else {
                continue;
            };
            for h in 0..hours {
                let b = base.spill_usd.get(h).copied().unwrap_or(0.0);
                let w = with.spill_usd.get(h).copied().unwrap_or(0.0);
                v += (b - w) * self.discount_at(h);
            }
        }
        let b = &self.baseline_no_fallback_dry;
        let w = self.world.no_fallback_dry_flags(&sim.providers);
        for (h, (b, w)) in b.iter().zip(&w).enumerate() {
            let diff = f64::from(u8::from(*b)) - f64::from(u8::from(*w));
            v += self.hours_value(diff) * self.discount_at(h);
        }
        for e in sim.events.iter().filter(|e| e.applied) {
            v -= e.forfeited_usd * self.discount_at(e.hour);
        }
        let applied_events = first_applied(sim, self.world.grants.len());
        for (gi, applied) in applied_events.into_iter().enumerate() {
            v -= match (applied, self.expiring[gi]) {
                (Some(e), true) => {
                    HARVEST_WEIGHT * (self.best_recoverable[gi] - e.recovered_usd).max(0.0)
                }
                (Some(e), false) => self.waste_discount(gi, e) * self.nonexpiring_waste(gi, e),
                (None, true) => HARVEST_WEIGHT * self.best_recoverable[gi],
                (None, false) => 0.0,
            };
        }
        v
    }

    /// Discount on grant slot `gi`'s waste for redemption `e`: the mean
    /// discount over the hours its usable capacity
    /// ([`Self::usable_for_grant`]) lasts at the provider's mean forecast
    /// demand from `e.hour` (just `e.hour`'s when nothing is used).
    fn waste_discount(&self, gi: usize, e: &RedemptionEvent) -> f64 {
        let provider = self.world.accounts[self.world.grants[gi].account_index].provider;
        let left = self.world.hours.saturating_sub(e.hour);
        let rate = self
            .baseline
            .providers
            .get(&provider)
            .filter(|_| left > 0)
            .map_or(0.0, |s| {
                s.demand_usd.iter().skip(e.hour).take(left).sum::<f64>() / left as f64
            });
        let span = if rate > 1e-9 {
            (self.usable_for_grant(gi, e).max(0.0) / rate).min(left as f64)
        } else {
            0.0
        };
        spread_discount(e.hour, span)
    }
}

/// Per grant slot, the first applied redemption event of `sim` (as
/// `events.iter().find(..)` would return it).
fn first_applied(sim: &SimResult, slots: usize) -> Vec<Option<&RedemptionEvent>> {
    let mut out = vec![None; slots];
    for e in sim.events.iter().filter(|e| e.applied) {
        if let Some(slot @ None) = out.get_mut(e.grant_index) {
            *slot = Some(e);
        }
    }
    out
}

/// Recovered capacity that forecast demand can actually use: capped at the
/// provider's demand over the following week.
fn harvestable(rec: f64, series: Option<&crate::simulator::ProviderSeries>, h: usize) -> f64 {
    let demand: f64 = series
        .map(|s| {
            s.demand_usd
                .iter()
                .skip(h)
                .take(HARVEST_DEMAND_WINDOW_HOURS)
                .sum()
        })
        .unwrap_or(0.0);
    rec.min(demand)
}

/// Recoverable USD if grant `g` could be redeemed at hour `h` in `state`,
/// given its `clear_targets` on that account.
fn usable_recoverable(
    world: &World,
    g: &crate::simulator::SimGrant,
    state: &crate::simulator::SimAccount,
    h: usize,
    targets: &[(usize, WindowSel)],
) -> Option<f64> {
    let t = world.t(h);
    if !state.active || !g.grant.redeemable_at(t) || (h == 0 && !g.grant.usable_now) {
        return None;
    }
    let (rec, at_limit) = recoverable_for_targets(state, targets);
    if g.grant.requires_limit && !at_limit {
        return None;
    }
    Some(rec)
}

/// Which windows a grant would lift are drained on `acct`.
struct DryWindows {
    week_dry: bool,
    five_dry: bool,
}

/// Whether the weekly and 5h windows `grant` clears on `acct` (its
/// `targets`) are drained, at [`DRY_FRAC`].
fn dry_windows(
    acct: &crate::simulator::SimAccount,
    grant: &pill_router_core::grants::BankedGrant,
    targets: &[(usize, WindowSel)],
) -> DryWindows {
    let frac = |sel: WindowSel| {
        targets
            .iter()
            .filter(|(_, s)| *s == sel)
            .filter_map(|(l, s)| match s {
                WindowSel::Five => acct.lanes[*l].five.as_ref(),
                WindowSel::Week => acct.lanes[*l].week.as_ref(),
            })
            .map(|w| w.used_frac())
            .fold(0.0f64, f64::max)
    };
    // A grant that hands its scoped use back to the base lane also lifts a
    // drained base week (or 5h window), even while the scoped lane it clears
    // is not full itself.
    let base_frac = |sel: WindowSel| {
        acct.base_lane()
            .and_then(|b| match sel {
                WindowSel::Five => acct.lanes[b].five.as_ref(),
                WindowSel::Week => acct.lanes[b].week.as_ref(),
            })
            .map_or(0.0, |w| w.used_frac())
    };
    let base_week_dry = giveback_weekly_usd(acct, grant, targets) >= MIN_GAIN_USD
        && base_frac(WindowSel::Week) >= DRY_FRAC;
    let base_five_dry = giveback_five_usd(acct, grant, targets) >= MIN_GAIN_USD
        && base_frac(WindowSel::Five) >= DRY_FRAC;
    DryWindows {
        week_dry: frac(WindowSel::Week) >= DRY_FRAC || base_week_dry,
        five_dry: frac(WindowSel::Five) >= DRY_FRAC || base_five_dry,
    }
}

/// Candidate redemption hours for grant slot `gi` from a traced simulation
/// (the do-nothing baseline, or a partial schedule's own simulation).
pub fn candidate_hours(
    world: &World,
    baseline: &SimResult,
    obj: &Objective<'_>,
    gi: usize,
    config: &PlannerConfig,
) -> Vec<usize> {
    let Some(trace) = baseline.trace.as_ref() else {
        return Vec::new();
    };
    let ai = world.grants[gi].account_index;
    let states: Vec<&SimAccount> = trace.iter().map(|state| &state[ai]).collect();
    candidate_hours_from(world, baseline, &states, obj, gi, config)
}

/// [`candidate_hours`] from `states`, grant slot `gi`'s account at the
/// start of every hour of `baseline` (its trace for that account).
fn candidate_hours_from(
    world: &World,
    baseline: &SimResult,
    states: &[&SimAccount],
    obj: &Objective<'_>,
    gi: usize,
    config: &PlannerConfig,
) -> Vec<usize> {
    let g = &world.grants[gi];
    let provider = world.accounts[g.account_index].provider;
    let series = baseline.providers.get(&provider);
    let min_harvest = MIN_GAIN_USD.max(0.02 * obj.grant_value[gi]);
    let mut rescue = Vec::new();
    let mut harvest: Vec<(usize, f64)> = Vec::new();
    let targets = &obj.grant_targets[gi];
    let mut prev = false;
    let mut prev_pool_dry = false;
    for (h, acct) in states.iter().copied().enumerate() {
        let pool_dry = series.is_some_and(|s| s.dry.get(h).copied().unwrap_or(false));
        let rec = usable_recoverable(world, g, acct, h, targets).filter(|r| *r >= MIN_GAIN_USD);
        let Some(rec) = rec else {
            prev = false;
            prev_pool_dry = pool_dry;
            continue;
        };
        let DryWindows { week_dry, five_dry } = dry_windows(acct, &g.grant, targets);
        // 5h blips only count when they spill more onto paid API than tolerated:
        // the spill over the next day is compared with the per-day threshold.
        let dip_spill: f64 = series
            .map(|s| {
                s.spill_usd
                    .iter()
                    .skip(h)
                    .take(DIP_SPILL_WINDOW_HOURS)
                    .sum()
            })
            .unwrap_or(0.0);
        // A hard-locked account serves nothing until its lock ends, whatever
        // its last reading says: while the pool is dry it needs rescuing like
        // a drained one, when the spill is real (over the tolerated paid-API
        // spend, or work that stops for want of a fallback).
        let locked_dry = acct.lock_until.is_some() && pool_dry && !g.grant.requires_limit;
        let rescue_now = week_dry
            || (five_dry && dip_spill > config.fallback_threshold_usd)
            || (locked_dry
                && (dip_spill > config.fallback_threshold_usd
                    || !world.has_api_fallback(provider)));
        // The first hour the account needs rescuing, and every hour the
        // provider's pool runs dry again while it still does: an account
        // that stays drained can chain onto a shortfall that only appears
        // once another grant's recovery runs out.
        let edge = !prev || (pool_dry && !prev_pool_dry);
        if rescue_now && edge && rescue.len() < MAX_RESCUE_CANDIDATES {
            rescue.push(h);
        }
        prev = rescue_now;
        prev_pool_dry = pool_dry;
        if obj.expiring[gi] {
            let useful = harvestable(rec, series, h);
            if useful >= min_harvest {
                harvest.push((h, useful));
            }
        }
    }
    // Highest usable recovery first; ties go to the LATER hour (closest to
    // expiry), so an idle grant is never harvested days early.
    harvest.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.0.cmp(&a.0))
    });
    let mut out: BTreeSet<usize> = rescue.into_iter().collect();
    out.extend(
        harvest
            .into_iter()
            .take(MAX_HARVEST_CANDIDATES)
            .map(|(h, _)| h),
    );
    out.into_iter().collect()
}

#[derive(Debug, Clone)]
struct Node {
    schedule: Schedule,
    value: ValueBreakdown,
    /// [`Objective::search_score`], the beam's ranking.
    search: f64,
    /// Total capacity the schedule's redemptions recover.
    recovered: f64,
}

impl Node {
    fn new(obj: &Objective<'_>, schedule: Schedule) -> Self {
        let (value, sim) = obj.evaluate_search(&schedule);
        Self::from_eval(obj, schedule, value, &sim)
    }

    /// A node from an evaluation already run for `schedule`.
    fn from_eval(
        obj: &Objective<'_>,
        schedule: Schedule,
        value: ValueBreakdown,
        sim: &SimResult,
    ) -> Self {
        Self {
            schedule,
            value,
            search: obj.search_score(sim),
            recovered: sim
                .events
                .iter()
                .filter(|e| e.applied)
                .map(|e| e.recovered_usd)
                .sum(),
        }
    }
}

/// Beam ranking: higher discounted value first (equal within 1e-6, compared
/// on a fixed grid so the order stays total), then fewer redemptions, then
/// more capacity recovered, then schedule order.
fn rank(a: &Node, b: &Node) -> std::cmp::Ordering {
    let q = |x: f64| (x * 1e6).round();
    q(b.search)
        .total_cmp(&q(a.search))
        .then(scheduled_count(&a.schedule).cmp(&scheduled_count(&b.schedule)))
        .then(b.recovered.total_cmp(&a.recovered))
        .then(a.schedule.cmp(&b.schedule))
}

fn scheduled_count(s: &Schedule) -> usize {
    s.iter().filter(|x| x.is_some()).count()
}

/// Index of the previous slot of the same grant, if `gi` is a later use.
fn prev_slot(world: &World, gi: usize) -> Option<usize> {
    (world.grants[gi].slot > 0 && gi > 0).then(|| gi - 1)
}

/// Clear slot `gi` and every later slot of the same grant.
fn clear_from(world: &World, s: &mut Schedule, gi: usize) {
    let id = &world.grants[gi].grant.id;
    let mut i = gi;
    while i < s.len()
        && world.grants[i].grant.id == *id
        && world.grants[i].slot >= world.grants[gi].slot
    {
        s[i] = None;
        i += 1;
    }
}

/// What [`live_rescue`] found for one grant slot at hour 0.
enum LiveRescue {
    /// Not judged: hour 0 is no live rescue for this slot.
    NotApplicable,
    /// A live rescue: the slot is redeemed now and never deferred.
    Rescue(Node),
    /// Hour 0 was simulated but is no live rescue: the node stays an
    /// ordinary hour-0 candidate, so it is never simulated twice.
    Declined(Node),
}

/// Spill (paid API, or unmet work without a fallback) on `provider` in hour
/// `hour` of `sim`.
fn spill_at(sim: &SimResult, provider: SubscriptionProvider, hour: usize) -> f64 {
    sim.providers
        .get(&provider)
        .and_then(|p| p.spill_usd.get(hour))
        .copied()
        .unwrap_or(0.0)
}

/// Whether the account behind grant slot `gi` (as `state`) is out for longer
/// than a 5h window right now: the weekly window the grant clears is
/// drained, or a lock the grant lifts runs past
/// [`LIVE_RESCUE_LONG_LOCK_HOURS`].
fn out_past_five_hours(
    world: &World,
    obj: &Objective<'_>,
    gi: usize,
    state: &crate::simulator::SimAccount,
) -> bool {
    let g = &world.grants[gi];
    let week_dry = dry_windows(state, &g.grant, &obj.grant_targets[gi]).week_dry;
    let long_lock = !g.grant.requires_limit
        && state
            .lock_until
            .is_some_and(|u| u > world.start + Duration::hours(LIVE_RESCUE_LONG_LOCK_HOURS));
    week_dry || long_lock
}

/// The tests every live rescue of grant slot `gi` passes before it is
/// simulated, read from `sim` (without the slot redeemed; `state0` is the
/// slot's account at hour 0 in it): its
/// provider is dry right now with a real shortfall (no paid fallback, or a
/// next-day spill over the tolerated paid-API spend), the grant can be
/// redeemed now and recovers at least [`MIN_GAIN_USD`], and a grant that
/// lapses inside the horizon has its account out past a 5h window
/// ([`out_past_five_hours`]). Returns whether the account is out past a 5h
/// window, or `None` when hour 0 is no live rescue for the slot.
fn live_rescue_eligibility(
    world: &World,
    obj: &Objective<'_>,
    sim: &SimResult,
    state0: Option<&SimAccount>,
    gi: usize,
    config: &PlannerConfig,
) -> Option<bool> {
    let g = &world.grants[gi];
    let provider = world.accounts[g.account_index].provider;
    let series = sim.providers.get(&provider)?;
    if series.dry.first() != Some(&true) {
        return None;
    }
    let day0_spill: f64 = series.spill_usd.iter().take(DIP_SPILL_WINDOW_HOURS).sum();
    if world.has_api_fallback(provider) && day0_spill <= config.fallback_threshold_usd {
        return None;
    }
    let state = state0?;
    let out_long = out_past_five_hours(world, obj, gi, state);
    if obj.expiring[gi] && !out_long {
        return None;
    }
    match usable_recoverable(world, g, state, 0, &obj.grant_targets[gi]) {
        Some(rec) if rec >= MIN_GAIN_USD => Some(out_long),
        _ => None,
    }
}

/// Grant slot `gi` redeemed now on top of `node` (simulated as `sim`), when
/// that is a live rescue: it passes [`live_rescue_eligibility`], and
/// redeeming now cuts this hour's spill and adds at least [`MIN_GAIN_USD`]
/// of undiscounted net value. Such a grant is never deferred to a later hour
/// chasing a bigger fill while the pool stays starved.
///
/// A grant that lapses inside the horizon gets its own rescue and harvest
/// candidates, so it is judged for a live rescue only when its account is
/// out for longer than a 5h window right now: its week is drained, or a lock
/// that the grant lifts runs past [`LIVE_RESCUE_LONG_LOCK_HOURS`]. A brief 5h
/// dip with weekly room left keeps the expiry harvest, which spends the
/// grant once the week drains instead.
///
/// Only undiscounted value forces a rescue here. A week restart that only
/// moves refills earlier stays an ordinary hour-0 candidate: the beam ranks
/// it against every later hour on the discounted value, and
/// [`keeps_live_restart`] keeps it through the final pruning only when it
/// wins that ranking.
fn live_rescue(
    world: &World,
    obj: &Objective<'_>,
    node: &Node,
    sim: &SimResult,
    state0: Option<&SimAccount>,
    gi: usize,
    config: &PlannerConfig,
) -> LiveRescue {
    if live_rescue_eligibility(world, obj, sim, state0, gi, config).is_none() {
        return LiveRescue::NotApplicable;
    }
    let g = &world.grants[gi];
    let provider = world.accounts[g.account_index].provider;
    let mut s0 = node.schedule.clone();
    s0[gi] = Some(0);
    let (v0, sim0) = obj.evaluate_search(&s0);
    let rescues_now = spill_at(&sim0, provider, 0) < spill_at(sim, provider, 0) - 1e-9;
    let worth_it = v0.net_value_usd - node.value.net_value_usd >= MIN_GAIN_USD;
    let n0 = Node::from_eval(obj, s0, v0, &sim0);
    if rescues_now && worth_it {
        LiveRescue::Rescue(n0)
    } else {
        LiveRescue::Declined(n0)
    }
}

/// Whether the final pruning keeps grant slot `gi` of `best` although
/// dropping it (`without`) loses less than [`MIN_GAIN_USD`] of undiscounted
/// value: the beam ranked a week restart at hour 0 first, and it is a live
/// rescue. Under demand its account cannot carry for a week, a restart only
/// moves refills earlier, so the undiscounted value sees only the refill
/// given up. Judged afresh from the two schedules, so it holds whatever
/// path the beam took: the slot passes [`live_rescue_eligibility`] on an
/// account out past a 5h window against `without`, adds at least
/// [`MIN_GAIN_USD`] of discounted value ([`Objective::search_score`], which
/// charges the whole forfeited refill now), and cuts this hour's spill.
fn keeps_live_restart(
    world: &World,
    obj: &Objective<'_>,
    best: &Node,
    without: &Node,
    gi: usize,
    config: &PlannerConfig,
) -> bool {
    if best.schedule[gi] != Some(0)
        || !world.grants[gi].grant.restarts_week
        || best.search - without.search < MIN_GAIN_USD
    {
        return false;
    }
    let ai = world.grants[gi].account_index;
    let (sim_without, states) = world.simulate_account_trace(&without.schedule, ai);
    if live_rescue_eligibility(world, obj, &sim_without, states.first(), gi, config) != Some(true) {
        return false;
    }
    let provider = world.accounts[ai].provider;
    let sim_with = world.simulate_search(&best.schedule);
    spill_at(&sim_with, provider, 0) < spill_at(&sim_without, provider, 0) - 1e-9
}

/// Bounded beam search over the `searchable` slots, starting from `initial`
/// (other slots stay as in `initial`). Candidate hours for each slot are the
/// static `candidates` plus those found in the partial schedule's own
/// simulation (chaining). A live rescue ([`live_rescue`]) is redeemed now and
/// never deferred. Finally searched redemptions that add less than
/// [`MIN_GAIN_USD`] of undiscounted value are dropped one at a time, each
/// time the one whose removal leaves the best-ranked schedule, so the grant
/// order never decides which survives. A week restart the beam ranked first
/// as a live rescue is kept ([`keeps_live_restart`]). Returns the best
/// schedule and its value.
pub fn beam_search(
    world: &World,
    obj: &Objective<'_>,
    candidates: &[Vec<usize>],
    searchable: &[bool],
    width: usize,
    initial: Option<Schedule>,
    config: &PlannerConfig,
) -> (Schedule, ValueBreakdown) {
    let width = width.max(1);
    let start = initial.unwrap_or_else(|| world.empty_schedule());
    let mut beam = vec![Node::new(obj, start)];
    // Grants lapsing inside the horizon first, soonest expiry first; then
    // the ones most worth spending right now (what they recover, net of the
    // capacity they would waste), so the most valuable scoped lanes enter
    // the beam before lesser ones can crowd them out. A weekly-sized grant
    // is judged on its weekly windows alone: a full 5h window refills soon
    // anyway and must not rank a nearly empty Fable lane ahead of a full one.
    let immediate: Vec<f64> = world
        .grants
        .iter()
        .enumerate()
        .map(|(gi, g)| {
            let targets: Vec<(usize, WindowSel)> = obj.grant_targets[gi]
                .iter()
                .copied()
                .filter(|(_, sel)| !obj.grant_sized_weekly[gi] || *sel == WindowSel::Week)
                .collect();
            let rec = recoverable_for_targets(&world.accounts[g.account_index], &targets).0;
            if obj.expiring[gi] {
                rec
            } else {
                rec - NONEXPIRING_WASTE_WEIGHT * (obj.grant_value[gi] - rec).max(0.0)
            }
        })
        .collect();
    let mut order: Vec<usize> = (0..world.grants.len())
        .filter(|gi| searchable[*gi])
        .collect();
    let expiry = |gi: usize| {
        obj.expiring[gi]
            .then_some(world.grants[gi].grant.expires_at)
            .flatten()
            .unwrap_or(DateTime::<Utc>::MAX_UTC)
    };
    order.sort_by(|a, b| {
        obj.expiring[*b]
            .cmp(&obj.expiring[*a])
            .then(expiry(*a).cmp(&expiry(*b)))
            .then(immediate[*b].total_cmp(&immediate[*a]))
            .then(a.cmp(b))
    });
    for gi in order.iter().copied() {
        // Each node's own simulation decides its children (no child is
        // simulated yet); then every child is simulated, in parallel, and
        // the next beam is assembled in the order a node-by-node walk gives.
        let expansions = par_map(&beam, |node| {
            expand(world, obj, candidates, node, gi, config)
        });
        let children: Vec<(usize, usize)> = expansions
            .iter()
            .enumerate()
            .flat_map(|(ni, e)| {
                e.hours
                    .iter()
                    .filter(move |h| !(**h == 0 && e.at_zero.is_some()))
                    .map(move |h| (ni, *h))
            })
            .collect();
        let mut evaluated = par_map(&children, |(ni, h)| {
            let mut s = beam[*ni].schedule.clone();
            s[gi] = Some(*h);
            Node::new(obj, s)
        })
        .into_iter();
        let mut next: Vec<Node> = Vec::with_capacity(beam.len() + children.len());
        for (node, e) in beam.iter().zip(expansions) {
            next.push(node.clone());
            match e.outcome {
                Expansion::Skip => continue,
                Expansion::Rescue(rescue) => {
                    next.push(rescue);
                    continue;
                }
                Expansion::Search => {}
            }
            let mut at_zero = e.at_zero;
            for h in e.hours {
                if h == 0
                    && let Some(n0) = at_zero.take()
                {
                    next.push(n0);
                    continue;
                }
                next.push(evaluated.next().expect("one child per searched hour"));
            }
        }
        next.sort_by(rank);
        next.dedup_by(|a, b| a.schedule == b.schedule);
        next.truncate(width);
        beam = next;
    }
    let best = prune_worthless(world, obj, searchable, beam.swap_remove(0), config);
    (best.schedule, best.value)
}

/// What one beam node does for grant slot `gi`.
enum Expansion {
    /// A later use whose earlier one is not scheduled: no children.
    Skip,
    /// A live rescue at hour 0: the only child.
    Rescue(Node),
    /// Children at `hours`.
    Search,
}

/// One beam node's children for grant slot `gi`, not yet simulated: the
/// candidate hours (static ones plus those its own simulation finds, at or
/// after `min_hour`) and an hour-0 child already simulated by the live
/// rescue test.
struct NodeExpansion {
    outcome: Expansion,
    hours: Vec<usize>,
    at_zero: Option<Node>,
}

fn expand(
    world: &World,
    obj: &Objective<'_>,
    candidates: &[Vec<usize>],
    node: &Node,
    gi: usize,
    config: &PlannerConfig,
) -> NodeExpansion {
    let skip = NodeExpansion {
        outcome: Expansion::Skip,
        hours: Vec::new(),
        at_zero: None,
    };
    let min_hour = match prev_slot(world, gi) {
        Some(p) => match node.schedule[p] {
            Some(h) => h + 1,
            // A later use needs the earlier one scheduled first.
            None => return skip,
        },
        None => 0,
    };
    let (sim, states) =
        world.simulate_account_trace(&node.schedule, world.grants[gi].account_index);
    let mut at_zero = None;
    if min_hour == 0 {
        match live_rescue(world, obj, node, &sim, states.first(), gi, config) {
            LiveRescue::Rescue(rescue) => {
                return NodeExpansion {
                    outcome: Expansion::Rescue(rescue),
                    ..skip
                };
            }
            LiveRescue::Declined(n0) => at_zero = Some(n0),
            LiveRescue::NotApplicable => {}
        }
    }
    let states: Vec<&SimAccount> = states.iter().collect();
    let mut hours: BTreeSet<usize> = candidates[gi].iter().copied().collect();
    hours.extend(candidate_hours_from(world, &sim, &states, obj, gi, config));
    let hours: Vec<usize> = hours.into_iter().filter(|h| *h >= min_hour).collect();
    // An hour-0 child the live rescue test simulated stands in for hour 0;
    // without hour 0 among the candidates it is dropped.
    let at_zero = at_zero.filter(|_| hours.first() == Some(&0));
    NodeExpansion {
        outcome: Expansion::Search,
        hours,
        at_zero,
    }
}

/// Most threads one search spreads its simulations over by default.
pub const DEFAULT_MAX_SEARCH_THREADS: usize = 8;

/// Threads one search uses by default: [`DEFAULT_MAX_SEARCH_THREADS`], or
/// the CPUs available if fewer (read once).
pub fn default_search_threads() -> usize {
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS.get_or_init(|| {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(DEFAULT_MAX_SEARCH_THREADS)
    })
}

thread_local! {
    /// This thread's own search thread count ([`with_search_threads`]).
    static SEARCH_THREADS: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Runs `f` with the searches it starts on this thread spread over exactly
/// `n` threads (at least one), outside the shared [`ThreadBudget`]. Other
/// threads keep their own count. The plan is the same whatever the count.
pub fn with_search_threads<R>(n: usize, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SEARCH_THREADS.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(SEARCH_THREADS.with(|c| c.replace(Some(n.max(1)))));
    f()
}

/// Threads a search started on this thread asks for.
fn search_threads() -> usize {
    SEARCH_THREADS
        .with(Cell::get)
        .unwrap_or_else(default_search_threads)
}

/// The helper threads every search of the process shares, so passes
/// running side by side (views, forecasts, the scheduler) never take more
/// than the host spares: `max(1, CPUs - 2)`. A search runs on its own
/// thread plus the helpers it gets, sequentially when it gets none.
struct ThreadBudget {
    left: AtomicUsize,
}

impl ThreadBudget {
    fn new(helpers: usize) -> Self {
        Self {
            left: AtomicUsize::new(helpers),
        }
    }

    /// Up to `want` helpers, given back when the lease drops.
    fn take(&self, want: usize) -> Lease<'_> {
        let mut got = 0;
        if want > 0 {
            // A CAS loop rather than `fetch_update`, which newer toolchains
            // deprecate in favor of `try_update` (newer than our MSRV).
            let mut left = self.left.load(AtomicOrdering::Acquire);
            loop {
                let g = want.min(left);
                match self.left.compare_exchange_weak(
                    left,
                    left - g,
                    AtomicOrdering::AcqRel,
                    AtomicOrdering::Acquire,
                ) {
                    Ok(_) => {
                        got = g;
                        break;
                    }
                    Err(cur) => left = cur,
                }
            }
        }
        Lease { budget: self, got }
    }

    #[cfg(test)]
    fn left(&self) -> usize {
        self.left.load(AtomicOrdering::Acquire)
    }
}

/// Helper threads taken from a [`ThreadBudget`].
struct Lease<'a> {
    budget: &'a ThreadBudget,
    got: usize,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if self.got > 0 {
            self.budget.left.fetch_add(self.got, AtomicOrdering::AcqRel);
        }
    }
}

/// The process's [`ThreadBudget`].
fn search_budget() -> &'static ThreadBudget {
    static BUDGET: OnceLock<ThreadBudget> = OnceLock::new();
    BUDGET.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        ThreadBudget::new(cpus.saturating_sub(2).max(1))
    })
}

/// `items.iter().map(f).collect()`, spread over up to [`search_threads`]
/// threads: this one plus helpers from the process's [`ThreadBudget`] (or
/// exactly the count [`with_search_threads`] set). Results keep the items'
/// order, so callers see exactly the sequential result.
fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    par_map_in(search_budget(), items, f)
}

fn par_map_in<T: Sync, R: Send>(
    budget: &ThreadBudget,
    items: &[T],
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let want = search_threads().min(items.len()).saturating_sub(1);
    match SEARCH_THREADS.with(Cell::get) {
        Some(_) => par_map_on(items, want, f),
        None => {
            let lease = budget.take(want);
            par_map_on(items, lease.got, f)
        }
    }
}

/// [`par_map`] on this thread and `helpers` scoped threads.
fn par_map_on<T: Sync, R: Send>(items: &[T], helpers: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    if helpers == 0 {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let work = || {
        let mut mine = Vec::new();
        loop {
            let i = next.fetch_add(1, AtomicOrdering::Relaxed);
            let Some(item) = items.get(i) else {
                break;
            };
            mine.push((i, f(item)));
        }
        mine
    };
    let parts: Vec<Vec<(usize, R)>> = std::thread::scope(|scope| {
        let spawned: Vec<_> = (0..helpers).map(|_| scope.spawn(work)).collect();
        let mut parts = vec![work()];
        for h in spawned {
            match h.join() {
                Ok(p) => parts.push(p),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        parts
    });
    let mut out: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    for (i, r) in parts.into_iter().flatten() {
        out[i] = Some(r);
    }
    out.into_iter()
        .map(|r| r.expect("every item mapped once"))
        .collect()
}

/// The final pruning of [`beam_search`]: drops every `searchable` slot of
/// `best` that adds less than [`MIN_GAIN_USD`] of undiscounted value, the
/// value that is reported, unless it is a week restart the beam ranked
/// first as a live rescue ([`keeps_live_restart`]). One removal at a time:
/// the one that leaves the best-ranked schedule ([`rank`]), then every slot
/// is judged again, since two restarts can each look redundant beside the
/// other and grant order must never decide which survives. Dropping a use
/// also drops the grant's later uses.
fn prune_worthless(
    world: &World,
    obj: &Objective<'_>,
    searchable: &[bool],
    mut best: Node,
    config: &PlannerConfig,
) -> Node {
    loop {
        let mut best_drop: Option<Node> = None;
        let slots: Vec<usize> = searchable
            .iter()
            .enumerate()
            .take(best.schedule.len())
            .filter(|(gi, search)| **search && best.schedule[*gi].is_some())
            .map(|(gi, _)| gi)
            .collect();
        let dropped = par_map(&slots, |gi| {
            let mut s = best.schedule.clone();
            clear_from(world, &mut s, *gi);
            Node::new(obj, s)
        });
        for (gi, n) in slots.into_iter().zip(dropped) {
            if best.value.net_value_usd - n.value.net_value_usd < MIN_GAIN_USD
                && !keeps_live_restart(world, obj, &best, &n, gi, config)
                && best_drop.as_ref().is_none_or(|d| rank(&n, d).is_lt())
            {
                best_drop = Some(n);
            }
        }
        match best_drop {
            Some(n) => best = n,
            None => break,
        }
    }
    best
}

/// Calibrate, forecast demand and build the simulation world for `input`.
pub fn build_world(input: &PlannerInput) -> (World, Calibration) {
    let now = input.now;
    let mut samples = input.calibration_samples.clone();
    for a in &input.accounts {
        if let Some(q) = input.quotas.iter().find(|q| q.account_id == a.id) {
            for s in derive_samples(a, q, &input.usage, now) {
                // The same observation passed in as history must not count
                // twice. Only the active segment of its window can repeat
                // it: a snapshot that drops below the latest reading starts
                // a new segment, and one after a drop repeats nothing before.
                let mut pool: Vec<&CalibrationSample> = samples
                    .iter()
                    .filter(|x| {
                        x.account_id == s.account_id && x.kind == s.kind && x.scope == s.scope
                    })
                    .collect();
                pool.push(&s);
                let active = active_segment_readings(&pool);
                let dup = samples
                    .iter()
                    .any(|x| repeats_in_active_segment(&active, x, &s));
                if !dup {
                    samples.push(s);
                }
            }
        }
    }
    let calibration = Calibration::from_samples(&samples);
    let mut demand = DemandProfile::build(
        now,
        &input.usage,
        &input.accounts,
        &input.quotas,
        input.config.horizon_days,
    );
    // Earlier readings (not this snapshot's) tell how much of the window's
    // recent rise the router recorded.
    demand.add_observed_quota_burn(&quota_observed_rates_with_history(
        &input.accounts,
        &input.quotas,
        &input.usage,
        &calibration,
        &input.calibration_samples,
        now,
    ));
    let hours = input.effective_horizon_hours();
    demand.horizon_hours = hours as i64;
    // An account locked on every model its provider is asked for serves
    // none of that demand: held back like an account-wide lock until the
    // first of those locks ends, or for good when its plan excludes them all
    // (a reset cannot add a model to a plan, so none is redeemed there).
    let lockouts = model_lockouts(input);
    let mut accounts = build_accounts_with_locks_and_priorities(
        &input.accounts,
        &input.quotas,
        &calibration,
        now,
        &with_model_lockouts(&input.active_locks, &lockouts),
        &input.routing_priorities,
    );
    apply_estimated_windows(&mut accounts, input, now);
    let excluded = plan_excluded_accounts(&lockouts);
    for a in accounts.iter_mut().filter(|a| excluded.contains(&a.id)) {
        a.active = false;
        a.plan_excluded = true;
    }
    // A broken account health excludes serves nothing, like a resting one:
    // no demand, no grant redeemed, and none of its resets counts as an
    // unlock of the pool.
    for a in accounts
        .iter_mut()
        .filter(|a| input.health_excluded.contains(&a.id))
    {
        a.active = false;
    }
    let grants = attach_grants(&accounts, &input.grants);
    let world = World {
        start: now,
        hours,
        accounts,
        grants,
        demand,
        api_fallback_available: input.api_fallback_available,
        api_fallback_by_provider: input.api_fallback_by_provider.clone(),
        dry_spill_threshold_usd: input.config.fallback_threshold_usd.max(0.0),
    };
    (world, calibration)
}

/// Estimated Workspace Team seats ([`PlannerInput::apply_team_estimates`])
/// serve their Gemini lane from the estimated windows: the short window
/// lasts the estimate's `short_window_hours`, and the seat's USD caps are
/// its share of the pool's priced budgets when priced (else calibration's).
fn apply_estimated_windows(accounts: &mut [SimAccount], input: &PlannerInput, now: DateTime<Utc>) {
    let Some(est) = input.estimates.as_ref() else {
        return;
    };
    let short = est.short_window_hours.max(1);
    for a in accounts.iter_mut().filter(|a| est.applied.contains(&a.id)) {
        let (c5, c7) = input.estimated_caps(&a.id);
        if let Some(c) = c5 {
            a.cap_5h_usd = c;
        }
        if let Some(c) = c7 {
            a.cap_7d_usd = c;
        }
        let (cap5, cap7) = (a.cap_5h_usd, a.cap_7d_usd);
        let Some(q) = input.quotas.iter().find(|q| q.account_id == a.id) else {
            continue;
        };
        for lane in &mut a.lanes {
            let Some(scope) = lane.scope.as_deref() else {
                continue;
            };
            let find = |kind: BucketKind| {
                q.buckets.iter().find(|b| {
                    b.estimated && b.key.kind == kind && b.key.scope.as_deref() == Some(scope)
                })
            };
            let five =
                find(BucketKind::FamilyFiveHour).map(|b| Window::from_bucket(b, cap5, now, short));
            let week =
                find(BucketKind::FamilySevenDay).map(|b| Window::from_bucket(b, cap7, now, 168));
            if five.is_some() {
                lane.five = five;
            }
            if week.is_some() {
                lane.week = week;
            }
        }
    }
}

/// Whether an estimated Workspace Team seat is active (serving) in `world`.
pub(crate) fn estimated_seat_active(world: &World, input: &PlannerInput) -> bool {
    input.estimates.as_ref().is_some_and(|e| {
        world
            .accounts
            .iter()
            .any(|a| a.active && e.applied.contains(&a.id))
    })
}

/// What-if scoring: value of redeeming the given `(grant_id, hour offset)` pairs.
pub fn evaluate_schedule(input: &PlannerInput, redemptions: &[(&str, usize)]) -> ValueBreakdown {
    let (world, _) = build_world(input);
    let baseline = world.simulate(&world.empty_schedule(), true);
    let obj = Objective::new(&world, &baseline, &input.config);
    let mut s = world.empty_schedule();
    for (id, h) in redemptions {
        if let Some(gi) = world.grants.iter().position(|g| g.grant.id == *id) {
            s[gi] = Some((*h).min(world.hours.saturating_sub(1)));
        }
    }
    obj.evaluate(&s).0
}

/// Run the full planner.
pub fn plan(input: &PlannerInput) -> ResetPlan {
    plan_run(input).plan
}

/// A planner run with the simulations behind it, for callers that trace the
/// chosen schedule (the detailed forecast).
pub struct PlanRun {
    pub plan: ResetPlan,
    pub world: World,
    pub calibration: Calibration,
    /// Do-nothing simulation (traced).
    pub baseline: SimResult,
    /// The chosen redemption schedule (`world.grants` order).
    pub schedule: Schedule,
}

/// [`plan`], keeping the world, baseline and chosen schedule.
pub fn plan_run(input: &PlannerInput) -> PlanRun {
    // Wall time per phase, for debug logs only: nothing below reads it.
    let started = Instant::now();
    let now = input.now;
    let (world, calibration) = build_world(input);
    let world_ms = ms(started);
    let hours = world.hours;
    let t = Instant::now();
    let baseline = world.simulate(&world.empty_schedule(), true);
    let obj = Objective::new(&world, &baseline, &input.config);
    let baseline_ms = ms(t);
    let t = Instant::now();
    // 4. search
    let modes: Vec<EffectiveConsume> = world
        .grants
        .iter()
        .map(|g| input.policy.effective(g.grant.provider, &g.grant.id))
        .collect();
    let candidates: Vec<Vec<usize>> = (0..world.grants.len())
        .map(|gi| candidate_hours(&world, &baseline, &obj, gi, &input.config))
        .collect();
    // Auto grants first, then suggestions on top of the fixed auto schedule:
    // a suggest-only grant can never crowd out one that will really be spent.
    let auto: Vec<bool> = modes.iter().map(|m| *m == EffectiveConsume::Auto).collect();
    let suggest: Vec<bool> = modes
        .iter()
        .map(|m| *m == EffectiveConsume::SuggestOnly)
        .collect();
    let candidates_ms = ms(t);
    let t = Instant::now();
    let (auto_best, _) = beam_search(
        &world,
        &obj,
        &candidates,
        &auto,
        input.config.beam_width,
        None,
        &input.config,
    );
    let beam_auto_ms = ms(t);
    let t = Instant::now();
    let (best, value) = beam_search(
        &world,
        &obj,
        &candidates,
        &suggest,
        input.config.beam_width,
        Some(auto_best),
        &input.config,
    );
    let beam_suggest_ms = ms(t);
    let t = Instant::now();
    let (_, best_sim) = obj.evaluate(&best);

    // 5. outputs
    let recommendations = recommendations(
        input,
        &world,
        &obj,
        &baseline,
        &best,
        &best_sim,
        &candidates,
    );
    let routing_hints = routing_hints(input, &world, &baseline, &best, &modes);
    // Antigravity's lane runways read the chosen schedule's stream series.
    let streamed = (best_sim.stream_series.is_empty() && has_antigravity_demand(&world))
        .then(|| world.simulate_with(&best, false, true));
    let runway = runway(
        &world,
        input,
        &baseline,
        streamed.as_ref().unwrap_or(&best_sim),
    );
    let forecast = forecast(&world, &baseline, &best_sim);
    let calibration_out = tier_calibration(input, &calibration);
    let summary = summary(&runway, &recommendations, &value);
    tracing::debug!(
        target: "pill_router::timing",
        phase = "plan_run",
        hours,
        accounts = world.accounts.len(),
        grants = world.grants.len(),
        threads = search_threads(),
        build_world_ms = world_ms,
        baseline_ms,
        candidates_ms,
        beam_auto_ms,
        beam_suggest_ms,
        outputs_ms = ms(t),
        total_ms = ms(started),
        "planner run"
    );
    let plan = ResetPlan {
        generated_at: now,
        horizon_hours: hours as i64,
        recommendations,
        routing_hints,
        runway,
        forecast,
        value,
        calibration: calibration_out,
        summary,
    };
    PlanRun {
        plan,
        world,
        calibration,
        baseline,
        schedule: best,
    }
}

/// Calibration of every plan tier `input` has accounts on (5h, then 7d).
pub(crate) fn tier_calibration(
    input: &PlannerInput,
    calibration: &Calibration,
) -> Vec<crate::calibration::TierCalibration> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for a in &input.accounts {
        let key = tier_key(a.provider, &a.plan_tier);
        if seen.insert(key.clone()) {
            for kind in [WindowKind::FiveHour, WindowKind::SevenDay] {
                out.push(calibration.capacity(&key, kind));
            }
        }
    }
    out
}

/// Whether account `id` is enabled and signed in (as configured and last
/// polled): what is left holding back an inactive simulated account that is
/// set to rest.
pub(crate) fn enabled_and_signed_in(input: &PlannerInput, id: &str) -> bool {
    input.accounts.iter().any(|a| a.id == id && a.enabled)
        && input
            .quotas
            .iter()
            .find(|q| q.account_id == id)
            .is_none_or(|q| !q.needs_signin && !q.validation_required)
}

#[allow(clippy::too_many_arguments)]
fn recommendations(
    input: &PlannerInput,
    world: &World,
    obj: &Objective<'_>,
    baseline: &SimResult,
    best: &Schedule,
    best_sim: &SimResult,
    candidates: &[Vec<usize>],
) -> Vec<GrantRecommendation> {
    let now = input.now;
    let best_value = obj.score(best_sim);
    let mut out = Vec::new();
    for g in &input.grants {
        let mode = input.policy.effective(g.provider, &g.id);
        let mut rec = GrantRecommendation {
            grant_id: g.id.clone(),
            account_id: g.account_id.clone(),
            provider: g.provider,
            label: g.label.clone(),
            action: RecommendationAction::Wait,
            effective_mode: mode,
            scheduled_at: None,
            expires_at: g.expires_at,
            hours_gained: 0.0,
            api_usd_saved: 0.0,
            forfeited_refill_usd: 0.0,
            net_value_usd: 0.0,
            trigger: RecommendationTrigger::None,
            reason: String::new(),
            later_uses: Vec::new(),
        };
        let Some(gi) = world.grants.iter().position(|sg| sg.grant.id == g.id) else {
            rec.reason = format!(
                "Account `{}` is not configured; this grant cannot be planned.",
                g.account_id
            );
            out.push(rec);
            continue;
        };
        let acct = &world.accounts[world.grants[gi].account_index];
        if mode == EffectiveConsume::Hold {
            rec.action = RecommendationAction::Hold;
            rec.reason = "Held by your reset policy, so it will not be spent.".into();
            out.push(rec);
            continue;
        }
        if !acct.active {
            rec.reason = if acct.resting && enabled_and_signed_in(input, &acct.id) {
                "This account is set to rest, so this grant waits.".into()
            } else if acct.plan_excluded && enabled_and_signed_in(input, &acct.id) {
                "This account's plan does not include the models in use, so this grant waits."
                    .into()
            } else {
                "The account is disabled or needs sign-in, so this grant waits.".into()
            };
            out.push(rec);
            continue;
        }
        let horizon_end = world.t(world.hours);
        if let Some(why) = unavailable_reason(g, now, horizon_end) {
            rec.reason = why;
            out.push(rec);
            continue;
        }
        match best[gi] {
            Some(h) => {
                let mut without = best.clone();
                clear_from(world, &mut without, gi);
                rec.later_uses = (gi + 1..world.grants.len())
                    .take_while(|i| world.grants[*i].grant.id == g.id)
                    .filter_map(|i| best[i].map(|h| world.t(h)))
                    .collect();
                let (v_without, sim_without) = obj.evaluate(&without);
                let event = best_sim.events.iter().find(|e| e.grant_index == gi);
                let recovered = event.map(|e| e.recovered_usd).unwrap_or(0.0);
                let forfeited = event.map(|e| e.forfeited_usd).unwrap_or(0.0);
                let given_back = event.map(|e| e.weekly_giveback_usd).unwrap_or(0.0);
                let hours = best_value.recovered_working_hours - v_without.recovered_working_hours;
                let saved =
                    best_value.avoided_api_fallback_usd - v_without.avoided_api_fallback_usd;
                // What the redemption avoids in the simulation: paid API on
                // providers with a fallback, unmet demand on the rest.
                let avoided_shortfall = saved + (sim_without.unmet_usd - best_sim.unmet_usd);
                let sim_gain = avoided_shortfall
                    + (best_value.recovered_hours_value_usd - v_without.recovered_hours_value_usd);
                // A week restart spent now as a live rescue (the same tests
                // as `keeps_live_restart`) is a rescue even when the horizon
                // ends up serving no more work: under demand the account
                // cannot carry for a week it only moves refills earlier.
                // Any other redemption keeps the plain classification.
                let rescues_now = h == 0
                    && g.restarts_week
                    && spill_at(best_sim, acct.provider, 0)
                        < spill_at(&sim_without, acct.provider, 0) - 1e-9
                    && {
                        let (sim, states) =
                            world.simulate_account_trace(&without, world.grants[gi].account_index);
                        live_rescue_eligibility(world, obj, &sim, states.first(), gi, &input.config)
                            == Some(true)
                    };
                let trigger = if sim_gain > MIN_GAIN_USD * 0.5 || rescues_now || !obj.expiring[gi] {
                    RecommendationTrigger::ShortfallRescue
                } else {
                    RecommendationTrigger::ExpiryHarvest
                };
                let at = world.t(h);
                rec.scheduled_at = Some(at);
                rec.hours_gained = hours;
                rec.api_usd_saved = saved;
                rec.forfeited_refill_usd = forfeited;
                rec.net_value_usd = best_value.net_value_usd - v_without.net_value_usd;
                rec.trigger = trigger;
                rec.action = match (h, trigger) {
                    (0, RecommendationTrigger::ExpiryHarvest) => RecommendationAction::Harvest,
                    (0, _) => RecommendationAction::SpendNow,
                    _ => RecommendationAction::ScheduleAt(at),
                };
                let when = if h == 0 {
                    "now".to_string()
                } else {
                    format!("at {}", fmt_t(at))
                };
                rec.reason = match trigger {
                    RecommendationTrigger::ExpiryHarvest => format!(
                        "Expires {} before capacity runs short; redeeming {when} harvests about ${recovered:.0} of capacity instead of letting it lapse.",
                        g.expires_at.map(fmt_t).unwrap_or_else(|| "soon".into())
                    ),
                    _ => {
                        let mut s = match (&g.scope, g.gives_back_weekly) {
                            (GrantScope::Scoped(scope), true)
                                if given_back > 0.0 && acct.cap_7d_usd > 0.0 =>
                            {
                                // The weekly share and its dollars name the same
                                // capacity: a 5h window cleared alongside is
                                // never added to the weekly figure.
                                let pct = (100.0 * given_back / acct.cap_7d_usd).round() as u32;
                                format!(
                                    "{} account `{}` runs out of weekly capacity; redeeming {when} clears {} usage and restores ~{pct}% of the weekly limit (~${given_back:.0})",
                                    provider_name(g.provider),
                                    g.account_id,
                                    scope_display_name(scope)
                                )
                            }
                            _ => format!(
                                "{} account `{}` runs out of weekly capacity; redeeming {when} recovers about ${recovered:.0}",
                                provider_name(g.provider),
                                g.account_id
                            ),
                        };
                        if hours > 0.0 {
                            s.push_str(&format!(", adds {} of runway", fmt_hours(hours)));
                        }
                        if saved > 0.0 {
                            s.push_str(&format!(" and avoids ${saved:.2} of paid API"));
                        }
                        if forfeited > 0.0 {
                            s.push_str(&format!(
                                " (moves the weekly reset, giving up ~${forfeited:.0} of the natural refill)"
                            ));
                        }
                        s.push('.');
                        s
                    }
                };
            }
            None => {
                rec.reason = wait_reason(input, world, obj, baseline, gi, &candidates[gi]);
            }
        }
        if !rec.later_uses.is_empty() {
            let when: Vec<String> = rec.later_uses.iter().map(|t| fmt_t(*t)).collect();
            rec.reason.push_str(&format!(
                " Its next use is planned for {}.",
                when.join(", ")
            ));
        }
        if mode == EffectiveConsume::SuggestOnly && rec.action != RecommendationAction::Wait {
            rec.reason
                .push_str(" Auto-consume is off for this grant, so it is only a suggestion.");
        }
        out.push(rec);
    }
    out
}

/// Display names of known scopes. Mirrors `SCOPE_NAMES` in
/// `web/src/lib/format.ts`: change both together.
const SCOPE_NAMES: &[(&str, &str)] = &[
    ("fable", "Fable"),
    ("omelette", "Opus"),
    ("claude_gpt", "Third-party models"),
    ("gemini_argon", "Gemini Argon"),
    ("gemini", "Gemini"),
];

/// A scoped grant's model as people name it, never by codename: `fable`
/// reads `Fable`, `omelette` reads `Opus`, `claude_omelette` reads
/// `Claude Opus` and `claude_fable_5.2` reads `Claude Fable 5.2`.
fn scope_display_name(scope: &str) -> String {
    let scope = scope.trim();
    if let Some((_, name)) = SCOPE_NAMES
        .iter()
        .find(|(s, _)| s.eq_ignore_ascii_case(scope))
    {
        return (*name).to_string();
    }
    scope
        .split(['_', '-', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            // A codename word reads as the family it caps.
            let w = match scoped_weekly_codename_family(w) {
                Some(family) if w.chars().all(|c| c.is_ascii_alphabetic()) => family,
                _ => w,
            };
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().chain(c).collect::<String>(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn unavailable_reason(
    g: &pill_router_core::grants::BankedGrant,
    now: DateTime<Utc>,
    horizon_end: DateTime<Utc>,
) -> Option<String> {
    if g.paused {
        return Some("Paused by the provider.".into());
    }
    if g.resets_left == 0 {
        return Some("No resets left on this grant.".into());
    }
    if let Some(r) = &g.unavailable_reason {
        return Some(format!("Unavailable: {r}."));
    }
    if g.expires_at.is_some_and(|e| e <= now) {
        return Some("Already expired.".into());
    }
    if let Some(s) = g.starts_at.filter(|s| *s >= horizon_end) {
        return Some(format!("Not usable until {}.", fmt_t(s)));
    }
    None
}

fn wait_reason(
    input: &PlannerInput,
    world: &World,
    obj: &Objective<'_>,
    baseline: &SimResult,
    gi: usize,
    candidates: &[usize],
) -> String {
    let g = &world.grants[gi].grant;
    let acct = &world.accounts[world.grants[gi].account_index];
    let series = baseline.providers.get(&acct.provider);
    if g.requires_limit && obj.best_recoverable[gi] <= 0.0 {
        return "Needs the account at its limit first, and the forecast never gets it there."
            .into();
    }
    if g.restarts_week
        && !candidates.is_empty()
        && let Some(reset) = acct.week_reset()
    {
        let hours = (reset - input.now).num_minutes() as f64 / 60.0;
        return format!(
            "Redeeming now would restart the week and give up the natural refill due in {}; waiting is worth more.",
            fmt_hours(hours.max(0.0))
        );
    }
    match series.and_then(|s| s.first_dry()) {
        Some(0) => {
            "Capacity is out now, but redeeming would not recover enough; keeping it in reserve."
                .into()
        }
        Some(h) => format!(
            "Capacity holds for {} and redeeming would not recover enough; keeping it in reserve.",
            fmt_hours(h as f64)
        ),
        None => format!(
            "{} covers forecast demand for the full {}-day horizon; keeping this grant in reserve.",
            provider_name(acct.provider),
            world.hours / 24
        ),
    }
}

fn routing_hints(
    input: &PlannerInput,
    world: &World,
    baseline: &SimResult,
    best: &Schedule,
    modes: &[EffectiveConsume],
) -> Vec<RoutingHint> {
    let now = input.now;
    let ttl = Duration::seconds((input.config.interval_secs as i64 * 2).max(3600));
    let Some(state) = baseline.trace.as_ref().and_then(|t| t.first()) else {
        return Vec::new();
    };
    let mut hints = Vec::new();
    for (gi, sg) in world.grants.iter().enumerate() {
        if modes[gi] == EffectiveConsume::Hold || sg.slot > 0 {
            continue;
        }
        let g = &sg.grant;
        let acct = &state[sg.account_index];
        if !acct.active || g.paused || g.resets_left == 0 || g.unavailable_reason.is_some() {
            continue;
        }
        if g.restarts_week
            && (g.redeemable_at(now) || g.redeemable_at(now + Duration::hours(24)))
            && let Some(reset) = acct.week_reset()
        {
            let ahead = (reset - now).num_minutes() as f64 / (168.0 * 60.0);
            if ahead > FRESH_RESET_AHEAD {
                hints.push(RoutingHint {
                        account_id: acct.id.clone(),
                        kind: RoutingHintKind::DrainForRestartCredit,
                        weight: 1.0,
                        expires_at: now + ttl,
                        reason: format!(
                            "`{}` just reset and holds a week-restart credit: draining it first means the credit is redeemed at its limit and buys back a full week.",
                            acct.id
                        ),
                    });
            }
        }
        if g.requires_limit {
            let (_, at_limit) = recoverable(acct, g);
            let expiring_soon = g
                .expires_at
                .is_some_and(|e| e > now && e - now <= Duration::hours(REACH_LIMIT_WINDOW_HOURS));
            let planned_later = best[gi].is_some_and(|h| h > 0);
            if !at_limit && (expiring_soon || planned_later) && g.expires_at.is_none_or(|e| e > now)
            {
                hints.push(RoutingHint {
                    account_id: acct.id.clone(),
                    kind: RoutingHintKind::ReachLimitForExpiringGrant,
                    weight: 2.0,
                    expires_at: now + ttl,
                    reason: format!(
                        "A grant on `{}` only redeems at the limit and expires {}; concentrating traffic there gets it eligible in time.",
                        acct.id,
                        g.expires_at.map(fmt_t).unwrap_or_else(|| "soon".into())
                    ),
                });
            }
        }
    }
    hints
}

/// Runway of every provider; Antigravity gets one per lane
/// ([`ANTIGRAVITY_LANES`]), each read from that lane's demand alone (both
/// runs must have recorded their stream series). The third-party lane is
/// left out when no account belongs to it and nothing asks for it.
pub(crate) fn runway(
    world: &World,
    input: &PlannerInput,
    baseline: &SimResult,
    best: &SimResult,
) -> Vec<RunwaySummary> {
    let mut out = Vec::new();
    for (p, base) in &baseline.providers {
        if *p == SubscriptionProvider::Antigravity {
            for lane in ANTIGRAVITY_LANES {
                let streams = antigravity_lane_streams(world, lane);
                let b = group_series(baseline, *p, &streams, world.hours);
                let w = group_series(best, *p, &streams, world.hours);
                let members = input.accounts.iter().any(|a| {
                    in_antigravity_lane(a, input.quotas.iter().find(|q| q.account_id == a.id), lane)
                });
                let demand = b.demand_usd.iter().any(|d| *d > 0.0);
                if lane != ANTIGRAVITY_GEMINI && !members && !demand {
                    continue;
                }
                let mut r =
                    runway_summary_named(world, *p, &lane_display_name(*p, Some(lane)), &b, &w);
                r.group = Some(lane.to_string());
                r.estimated = lane == ANTIGRAVITY_GEMINI && estimated_seat_active(world, input);
                out.push(r);
            }
            continue;
        }
        let with = best.providers.get(p).cloned().unwrap_or_default();
        out.push(runway_summary(world, *p, base, &with));
    }
    out
}

/// A provider's display name, or an Antigravity lane's:
/// `Antigravity (Gemini)`, `Antigravity (Third-party models)`.
pub fn lane_display_name(p: SubscriptionProvider, group: Option<&str>) -> String {
    let name = provider_name(p);
    match group.filter(|_| p == SubscriptionProvider::Antigravity) {
        Some(g) if g.eq_ignore_ascii_case(ANTIGRAVITY_GEMINI) => format!("{name} (Gemini)"),
        Some(g) if g.eq_ignore_ascii_case(ANTIGRAVITY_CLAUDE_GPT) => {
            format!("{name} (Third-party models)")
        }
        _ => name.to_string(),
    }
}

/// Whether any Antigravity demand stream exists in `world` (the lane
/// runways then need the smart-reset run's stream series).
pub(crate) fn has_antigravity_demand(world: &World) -> bool {
    world
        .demand
        .streams
        .keys()
        .any(|k| k.provider == SubscriptionProvider::Antigravity)
}

/// The runway of provider `p` read from its do-nothing series (`base`) and
/// its smart-reset series (`with`).
pub(crate) fn runway_summary(
    world: &World,
    p: SubscriptionProvider,
    base: &ProviderSeries,
    with: &ProviderSeries,
) -> RunwaySummary {
    runway_summary_named(world, p, provider_name(p), base, with)
}

/// [`runway_summary`] with `name` in its reason.
fn runway_summary_named(
    world: &World,
    p: SubscriptionProvider,
    name: &str,
    base: &ProviderSeries,
    with: &ProviderSeries,
) -> RunwaySummary {
    let horizon_days = world.hours as f64 / 24.0;
    let b = base.first_dry();
    let w = with.first_dry();
    let days = |h: Option<usize>| h.map(|h| h as f64 / 24.0).unwrap_or(horizon_days);
    let at = |h: Option<usize>| h.map(|h| world.t(h));
    let hours_gained = base.dry_hours() as f64 - with.dry_hours() as f64;
    let api_saved = if world.has_api_fallback(p) {
        base.spill_total() - with.spill_total()
    } else {
        0.0
    };
    let total_demand: f64 = base.demand_usd.iter().sum();
    let has_demand = total_demand > 0.0;
    let reason = if !has_demand {
        format!("{name}: no recent demand recorded.")
    } else {
        match (b, w) {
            (None, _) => {
                format!("{name} covers forecast demand for the full {horizon_days:.0}-day horizon.")
            }
            (Some(bh), Some(wh)) if wh > bh => format!(
                "{name} runs dry in {} ({}); smart resets push that to {}.",
                runway_days_label(bh as f64 / 24.0),
                fmt_t(world.t(bh)),
                runway_days_label(wh as f64 / 24.0)
            ),
            (Some(bh), None) => format!(
                "{name} runs dry in {} ({}); smart resets cover the full {horizon_days:.0}-day horizon.",
                runway_days_label(bh as f64 / 24.0),
                fmt_t(world.t(bh))
            ),
            (Some(bh), _) => format!(
                "{name} runs dry in {} ({}).",
                runway_days_label(bh as f64 / 24.0),
                fmt_t(world.t(bh))
            ),
        }
    };
    RunwaySummary {
        provider: p,
        days_runway: days(b),
        runs_dry_at: at(b),
        days_runway_with_resets: days(w),
        runs_dry_at_with_resets: at(w),
        hours_gained,
        api_usd_saved: api_saved,
        reason,
        has_demand,
        horizon_days,
        group: None,
        estimated: false,
    }
}

/// Headline parts for a runway list: `"3.8 days Claude Code"` for providers
/// that run dry (soonest first), `"14+ days Codex"` for those covering the
/// horizon, and one `"No recent usage: …"` for the rest. A runway resting on
/// estimated quota ends in `est.` (`"6.2 days Antigravity (Gemini) est."`).
pub fn runway_parts(runway: &[RunwaySummary], with_resets: bool) -> Vec<String> {
    let mut sorted: Vec<&RunwaySummary> = runway.iter().collect();
    sorted.sort_by(|a, b| {
        let (sa, da) = a.lead_order(with_resets);
        let (sb, db) = b.lead_order(with_resets);
        sa.cmp(&sb)
            .then(da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal))
    });
    let mut parts = Vec::new();
    let mut idle = Vec::new();
    for r in sorted {
        match r.runway_label(with_resets) {
            Some(label) => parts.push(format!(
                "{label} {}{}",
                lane_display_name(r.provider, r.group.as_deref()),
                if r.estimated { " est." } else { "" }
            )),
            None => idle.push(lane_display_name(r.provider, r.group.as_deref())),
        }
    }
    if !idle.is_empty() {
        parts.push(format!("No recent usage: {}", idle.join(", ")));
    }
    parts
}

fn forecast(world: &World, baseline: &SimResult, best: &SimResult) -> Forecast {
    let mut points = Vec::new();
    for (p, base) in &baseline.providers {
        let with = best.providers.get(p);
        for h in 0..world.hours {
            points.push(ForecastPoint {
                t: world.t(h),
                provider: *p,
                remaining_pct_without: base.remaining_pct.get(h).copied().unwrap_or(0.0),
                remaining_pct_with: with
                    .and_then(|s| s.remaining_pct.get(h))
                    .copied()
                    .unwrap_or(0.0),
                api_spill_usd_without: base.spill_usd.get(h).copied().unwrap_or(0.0),
                api_spill_usd_with: with
                    .and_then(|s| s.spill_usd.get(h))
                    .copied()
                    .unwrap_or(0.0),
            });
        }
    }
    Forecast { points }
}

fn summary(
    runway: &[RunwaySummary],
    recs: &[GrantRecommendation],
    value: &ValueBreakdown,
) -> String {
    let mut parts = runway_parts(runway, true);
    if parts.is_empty() {
        parts.push("No subscription accounts".into());
    }
    let mut s = parts.join(" · ");
    let now = recs
        .iter()
        .filter(|r| {
            matches!(
                r.action,
                RecommendationAction::SpendNow | RecommendationAction::Harvest
            )
        })
        .count();
    let later = recs
        .iter()
        .filter(|r| matches!(r.action, RecommendationAction::ScheduleAt(_)))
        .count();
    if now + later == 0 {
        s.push_str(". No resets needed right now.");
    } else {
        s.push_str(&format!(". {now} reset(s) to spend now, {later} scheduled"));
        let saved = value.avoided_api_fallback_usd.max(0.0);
        let hours = value.recovered_working_hours.max(0.0);
        if saved > 0.0 {
            s.push_str(&format!(", saving ${saved:.2} of paid API"));
        }
        if hours > 0.0 {
            s.push_str(&format!(" and {} of runway", fmt_hours(hours)));
        }
        s.push('.');
    }
    s
}

/// Convenience used by schedulers: is the plan's recommendation due and auto-spendable?
pub fn auto_due(rec: &GrantRecommendation, now: DateTime<Utc>) -> bool {
    rec.effective_mode == EffectiveConsume::Auto && rec.due_at(now)
}

/// Effective mode shortcut re-exported for callers holding only a policy.
pub fn effective_mode(
    policy: &ResetPolicyConfig,
    provider: SubscriptionProvider,
    grant_id: &str,
) -> EffectiveConsume {
    policy.effective(provider, grant_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_budget_lends_what_it_has_and_takes_it_back() {
        let b = ThreadBudget::new(3);
        let first = b.take(2);
        assert_eq!(first.got, 2);
        let second = b.take(5);
        assert_eq!(second.got, 1, "only what is left");
        assert_eq!(b.take(4).got, 0, "spent: none");
        assert_eq!(b.take(0).got, 0);
        drop(first);
        assert_eq!(b.left(), 2);
        drop(second);
        assert_eq!(b.left(), 3);
    }

    #[test]
    fn par_map_keeps_the_order_on_any_thread_count() {
        let items: Vec<u64> = (0..257).collect();
        let f = |x: &u64| x * x + 1;
        let want: Vec<u64> = items.iter().map(f).collect();
        for helpers in [0, 1, 3, 7, 300] {
            assert_eq!(par_map_on(&items, helpers, f), want, "{helpers} helpers");
        }
        // A spent budget: the search runs on the calling thread alone,
        // with the same output.
        let spent = ThreadBudget::new(0);
        let me = std::thread::current().id();
        let ids = par_map_in(&spent, &items, |_| std::thread::current().id());
        assert!(ids.iter().all(|id| *id == me), "sequential when spent");
        assert_eq!(par_map_in(&spent, &items, f), want);
        // A budget with room lends helpers and gets them all back.
        let room = ThreadBudget::new(2);
        assert_eq!(par_map_in(&room, &items, f), want);
        assert_eq!(room.left(), 2);
    }

    #[test]
    fn a_search_thread_count_is_the_calling_threads_own() {
        let outer = search_threads();
        assert_eq!(outer, default_search_threads());
        with_search_threads(1, || {
            assert_eq!(search_threads(), 1);
            // Taken as given: no budget is asked, so none is spent.
            let spent = ThreadBudget::new(0);
            let me = std::thread::current().id();
            let ids = par_map_in(&spent, &[1, 2, 3], |_| std::thread::current().id());
            assert!(ids.iter().all(|id| *id == me));
            with_search_threads(4, || {
                assert_eq!(search_threads(), 4);
                let ids = par_map_in(&spent, &[0u8; 64], |_| std::thread::current().id());
                assert_eq!(ids.len(), 64);
            });
            assert_eq!(search_threads(), 1, "restored after the inner call");
            std::thread::spawn(|| assert_eq!(search_threads(), default_search_threads()))
                .join()
                .unwrap();
        });
        assert_eq!(search_threads(), outer);
        assert_eq!(with_search_threads(0, search_threads), 1, "at least one");
    }
    use pill_router_core::config::AccountConfig;
    use pill_router_core::grants::{BankedGrant, GrantClears};
    use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
    use pill_router_core::usage::UsageRollup;

    const CODEX: SubscriptionProvider = SubscriptionProvider::Codex;

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-07T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    /// A Full reset on Codex account `acct`: it restarts the week, and lapses
    /// in 10 days when `lapsing`.
    fn full_reset(id: &str, acct: &str, lapsing: bool) -> BankedGrant {
        BankedGrant {
            id: id.into(),
            account_id: acct.into(),
            provider: CODEX,
            label: "Full reset".into(),
            scope: GrantScope::AllModels,
            clears: vec![GrantClears::FiveHour, GrantClears::SevenDay],
            gives_back_weekly: false,
            restarts_week: true,
            requires_limit: false,
            starts_at: None,
            expires_at: lapsing.then(|| t0() + Duration::days(10)),
            cooldown_until: None,
            usable_now: true,
            paused: false,
            unavailable_reason: None,
            resets_left: 1,
        }
    }

    /// A window reading: used %, and the hours until it resets.
    type Reading = (f64, i64);

    /// Pro Codex accounts, each `(id, 5h reading, 7d reading)`, holding
    /// `grants`, under `usd_per_hour` of demand and no paid fallback.
    fn codex_input(
        accounts: &[(&str, Reading, Reading)],
        grants: Vec<BankedGrant>,
        usd_per_hour: f64,
    ) -> PlannerInput {
        let mut i = PlannerInput::new(t0());
        for (id, five, week) in accounts {
            i.accounts.push(AccountConfig {
                id: (*id).into(),
                provider: CODEX,
                label: String::new(),
                enabled: true,
                http_oauth_enabled: false,
                plan_tier: "pro".into(),
                priority: 0,
                weight: 1,
            });
            let mut q = AccountQuota::new(*id, CODEX, t0());
            for (kind, (used, h)) in [(BucketKind::FiveHour, five), (BucketKind::SevenDay, week)] {
                q.upsert_bucket(QuotaBucket::new(
                    BucketKey::new(kind),
                    *used,
                    Some(t0() + Duration::hours(*h)),
                ));
            }
            i.quotas.push(q);
        }
        i.grants = grants;
        i.usage = (1..=168)
            .map(|h| UsageRollup {
                hour: t0() - Duration::hours(h),
                model: "gpt-6.1-terra".into(),
                target: format!("acct:{}", accounts[0].0),
                requests: 1,
                api_equiv_usd: usd_per_hour,
                ..Default::default()
            })
            .collect();
        i.api_fallback_by_provider.insert(CODEX, false);
        i
    }

    fn slot(world: &World, id: &str) -> usize {
        world.grants.iter().position(|g| g.grant.id == id).unwrap()
    }

    #[test]
    fn pruning_keeps_the_better_of_two_redundant_restarts_in_either_order() {
        // Both spent Pro weeks restarted now, under $9/h: either restart
        // alone already serves this hour, so each looks redundant beside the
        // other. Spending the lapsing one loses nothing it would keep; the
        // other is worth more held. Whichever comes first, the lapsing one
        // survives.
        let lapse = full_reset("lapse", "pro-1", true);
        let keep = full_reset("keep", "pro-2", false);
        for grants in [
            vec![lapse.clone(), keep.clone()],
            vec![keep.clone(), lapse.clone()],
        ] {
            let i = codex_input(
                &[
                    ("pro-1", (0.0, 3), (100.0, 83)),
                    ("pro-2", (0.0, 3), (100.0, 83)),
                ],
                grants,
                9.0,
            );
            let (world, _) = build_world(&i);
            let baseline = world.simulate(&world.empty_schedule(), true);
            let obj = Objective::new(&world, &baseline, &i.config);
            let (l, k) = (slot(&world, "lapse"), slot(&world, "keep"));
            let mut both = world.empty_schedule();
            both[l] = Some(0);
            both[k] = Some(0);
            let best = Node::new(&obj, both);
            // Each removal on its own is a drop the pruning may take.
            for gi in [l, k] {
                let mut s = best.schedule.clone();
                s[gi] = None;
                let n = Node::new(&obj, s);
                assert!(
                    best.value.net_value_usd - n.value.net_value_usd < MIN_GAIN_USD
                        && !keeps_live_restart(&world, &obj, &best, &n, gi, &i.config),
                    "slot {gi}: {:?} vs {:?}",
                    best.value,
                    n.value
                );
            }
            let searchable = vec![true; world.grants.len()];
            let kept = prune_worthless(&world, &obj, &searchable, best, &i.config);
            assert_eq!(
                kept.schedule[l],
                Some(0),
                "order {l}/{k}: {:?}",
                kept.schedule
            );
            assert_eq!(kept.schedule[k], None, "order {l}/{k}: {:?}", kept.schedule);
        }
    }

    #[test]
    fn pruning_drops_a_restart_on_a_brief_five_hour_dip() {
        // A non-expiring Full reset on an account whose 5h window is full for
        // a few hours with 70% of its week left: the pool is dry right now,
        // but the account is not out past a 5h window, so a restart now is
        // no live rescue, even where it ranks well on the discounted value.
        let mut judged = 0;
        for dip_h in [1, 2, 3, 4] {
            for usd_per_hour in [3.0, 6.0, 9.0, 12.0] {
                let i = codex_input(
                    &[("pro", (100.0, dip_h), (30.0, 150))],
                    vec![full_reset("g", "pro", false)],
                    usd_per_hour,
                );
                let (world, _) = build_world(&i);
                let baseline = world.simulate(&world.empty_schedule(), true);
                let obj = Objective::new(&world, &baseline, &i.config);
                let best = Node::new(&obj, vec![Some(0)]);
                let without = Node::new(&obj, vec![None]);
                // Only cases the discounted rule would keep, were the outage
                // not checked, say anything about the check.
                let restart_ranks_well = best.search - without.search >= MIN_GAIN_USD
                    && best.value.net_value_usd - without.value.net_value_usd < MIN_GAIN_USD
                    && live_rescue_eligibility(
                        &world,
                        &obj,
                        &baseline,
                        baseline.trace.as_ref().and_then(|t| t[0].first()),
                        0,
                        &i.config,
                    ) == Some(false)
                    && spill_at(&world.simulate(&vec![Some(0)], false), CODEX, 0)
                        < spill_at(&baseline, CODEX, 0) - 1e-9;
                if !restart_ranks_well {
                    continue;
                }
                judged += 1;
                let case = format!("{dip_h}h dip, ${usd_per_hour}/h");
                assert!(
                    !keeps_live_restart(&world, &obj, &best, &without, 0, &i.config),
                    "{case}"
                );
                let kept = prune_worthless(&world, &obj, &[true], best, &i.config);
                assert_eq!(kept.schedule, vec![None], "{case}");
            }
        }
        assert!(
            judged > 0,
            "no dip case ranks a restart now well enough to judge"
        );
    }

    #[test]
    fn scope_display_names_never_show_codenames() {
        for (scope, want) in [
            ("fable", "Fable"),
            ("FABLE", "Fable"),
            ("omelette", "Opus"),
            ("Omelette", "Opus"),
            ("claude_gpt", "Third-party models"),
            ("gemini_argon", "Gemini Argon"),
            ("gemini", "Gemini"),
            ("claude_omelette", "Claude Opus"),
            ("claude_fable_5.2", "Claude Fable 5.2"),
        ] {
            assert_eq!(scope_display_name(scope), want, "{scope:?}");
        }
    }
}
