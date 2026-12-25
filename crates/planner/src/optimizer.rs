//! Banked-reset planner: the owner's just-in-time redemption policy run
//! over the horizon (see [`crate::jit`]).
//!
//! A reset is spent only once a pool runs out (or will within
//! `jit_lead_minutes`), one at a time, on the blocked account whose limit
//! refills on its own last, weekly-blocked accounts before 5h-only ones,
//! never one that refills within `jit_min_refill_minutes`. Nothing is spent
//! early because a grant is about to expire, because accounts sit at their
//! limit, or because of demand forecast hours or days out: a grant that is
//! never needed lapses unused, at no cost.
//!
//! [`plan_run`] simulates the policy hour by hour from the live state, so
//! the recommendations, runway and forecast show what the executor will
//! do; the executor spends the plan's [`ResetPlan::due_now`], the
//! policy's pick right now in each pool that ran out, and nothing else.
//!
//! Each redemption is reported against the do-nothing baseline:
//!
//! ```text
//! NetValue = avoided_shortfall_usd
//!          + recovered_working_hours * value_per_hour_usd
//!          - forfeited_natural_refill_usd
//! ```
//!
//! The avoided shortfall is the paid-API spill saved plus the unmet demand
//! served, each provider judged by whether its own routes fall back to a paid
//! API tier. Working hours only carry a value for providers without such a
//! fallback: with one, the work keeps going and its only cost is the spill.

use chrono::{DateTime, Duration, Utc};
use std::collections::{BTreeMap, BTreeSet};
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
use crate::demand::{DemandProfile, StreamKey, quota_observed_rates_with_history};
use crate::forecast::{antigravity_lane_streams, group_series};
use crate::jit::{self, JitPolicy, JitRedemption, Skip};
use crate::model_locks::{model_lockouts, plan_excluded_accounts, with_model_lockouts};
use crate::simulator::{
    ProviderSeries, Schedule, SimAccount, SimResult, Window, World, apply_redemption,
    attach_grants, build_accounts_with_locks_and_priorities, recoverable,
};
use crate::types::*;

/// An account is "freshly reset" when more than this share of its week is ahead.
pub const FRESH_RESET_AHEAD: f64 = 0.75;

/// Milliseconds since `t` (debug timings).
fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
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

/// How long until `t`, from `now`, in plain words (`"6.0 days"`, `"20h"`).
fn fmt_until(now: DateTime<Utc>, t: DateTime<Utc>) -> String {
    fmt_hours(((t - now).num_minutes() as f64 / 60.0).max(0.0))
}

/// A pool's name as people say it: `Claude Code`, `Claude Code (Fable)`,
/// `Antigravity (Gemini)`.
fn pool_name(key: &StreamKey) -> String {
    match (key.provider, key.scope.as_deref()) {
        (_, None) => provider_name(key.provider).to_string(),
        (SubscriptionProvider::Antigravity, Some(s)) => lane_display_name(key.provider, Some(s)),
        (p, Some(s)) => format!("{} ({})", provider_name(p), scope_display_name(s)),
    }
}

/// The pool a grant is spent for: its provider's general demand for an
/// all-model grant, its scope's for a scoped one.
fn grant_pool(g: &pill_router_core::grants::BankedGrant) -> StreamKey {
    StreamKey {
        provider: g.provider,
        scope: match &g.scope {
            GrantScope::AllModels => None,
            GrantScope::Scoped(s) => Some(s.clone()),
        },
    }
}

/// Scores schedules against the do-nothing baseline.
///
/// A grant left unspent costs nothing: under the just-in-time policy a
/// grant that is never needed lapses, so
/// [`ValueBreakdown::unused_grant_opportunity_cost`] is always zero.
pub struct Objective<'a> {
    pub world: &'a World,
    pub baseline: &'a SimResult,
    pub config: &'a PlannerConfig,
    baseline_no_fallback_dry_hours: usize,
}

impl<'a> Objective<'a> {
    pub fn new(world: &'a World, baseline: &'a SimResult, config: &'a PlannerConfig) -> Self {
        Self {
            world,
            baseline,
            config,
            baseline_no_fallback_dry_hours: world.no_fallback_dry_hours(&baseline.providers),
        }
    }

    /// Value of `hours` of recovered working time on providers without a
    /// paid fallback (see [`World::no_fallback_dry_hours`]). With a fallback
    /// the work never stops, so the spill cost alone is what a reset saves.
    pub fn hours_value(&self, hours: f64) -> f64 {
        hours * self.config.value_per_hour_usd
    }

    pub fn evaluate(&self, schedule: &Schedule) -> (ValueBreakdown, SimResult) {
        let sim = self.world.simulate(schedule, false);
        let v = self.score(&sim);
        (v, sim)
    }

    pub fn score(&self, sim: &SimResult) -> ValueBreakdown {
        let avoided = self.baseline.api_fallback_usd - sim.api_fallback_usd;
        // Without a paid fallback the shortfall is unmet work: what a reset
        // serves still counts, at its API-equivalent value.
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
        let hours_value = self.hours_value(lost_hours);
        ValueBreakdown {
            avoided_api_fallback_usd: avoided,
            recovered_working_hours: hours,
            recovered_hours_value_usd: hours_value,
            forfeited_natural_refill_usd: forfeited,
            unused_grant_opportunity_cost: 0.0,
            net_value_usd: avoided_shortfall + hours_value - forfeited,
        }
    }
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

/// Calibrate, forecast demand and build the simulation world for `input`.
pub fn build_world(input: &PlannerInput) -> (World, Calibration) {
    let now = input.now;
    let mut samples = input.calibration_samples.clone();
    for a in &input.accounts {
        if let Some(q) = input.quotas.iter().find(|q| q.account_id == a.id) {
            for s in derive_samples(a, q, &input.usage, &input.calibration_samples, now) {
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
    /// The just-in-time policy's redemptions (`world.grants` order).
    pub schedule: Schedule,
    /// Every redemption the policy made, in the order it made them.
    pub redemptions: Vec<JitRedemption>,
}

/// [`plan`], keeping the world, baseline and the policy's schedule.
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
    let mut policy = JitPolicy::with_refused(&world, &input.policy, &input.refused_grants);
    let pools = world.demand.streams.keys();
    policy.held = pools
        .filter(|k| pool_hold(input, &world, k).is_some())
        .cloned()
        .collect();
    let (best_sim, redemptions) = world.simulate_jit(&policy, false);
    let mut schedule = world.empty_schedule();
    for r in &redemptions {
        schedule[r.grant_index] = Some(r.hour);
    }
    let jit_ms = ms(t);
    let t = Instant::now();
    let value = obj.score(&best_sim);
    let recommendations = recommendations(
        input,
        &world,
        &obj,
        &baseline,
        &schedule,
        &best_sim,
        &redemptions,
        &policy,
    );
    let routing_hints = routing_hints(input, &world, &baseline, &schedule, &policy.modes);
    // Antigravity's lane runways read the schedule's stream series.
    let streamed = (best_sim.stream_series.is_empty() && has_antigravity_demand(&world))
        .then(|| world.simulate_with(&schedule, false, true));
    let runway = runway(
        &world,
        input,
        &baseline,
        streamed.as_ref().unwrap_or(&best_sim),
    );
    let forecast = forecast(&world, &baseline, &best_sim);
    let calibration_out = tier_calibration(input, &calibration);
    let summary = summary(&runway, &recommendations, &value);
    let due_now = due_now(&world, &redemptions);
    tracing::debug!(
        target: "pill_router::timing",
        phase = "plan_run",
        hours,
        accounts = world.accounts.len(),
        grants = world.grants.len(),
        build_world_ms = world_ms,
        baseline_ms,
        jit_ms,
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
        due_now,
    };
    PlanRun {
        plan,
        world,
        calibration,
        baseline,
        schedule,
        redemptions,
    }
}

/// The grants the executor spends right now ([`JitRedemption::due`]), in the
/// order it sends them. One per pool per trigger: the next in that pool waits
/// until the pool is looked at again once this one is confirmed. A pool that
/// an account in `awaiting_recheck` serves gets none yet: that account's last
/// reset may already have refilled it. Pools on other accounts (another
/// provider) are never held up.
fn due_now(world: &World, redemptions: &[JitRedemption]) -> Vec<DuePick> {
    redemptions
        .iter()
        .filter(|r| r.due)
        .map(|r| {
            let g = &world.grants[r.grant_index];
            DuePick {
                pool: pool_id(&r.pool),
                grant_id: g.grant.id.clone(),
                account_id: world.accounts[g.account_index].id.clone(),
            }
        })
        .collect()
}

/// Why a pool that ran out gets no pick right now.
#[derive(Debug, Clone, PartialEq)]
enum PoolHold {
    /// The provider's redeem endpoint is cooling down until then.
    Cooling(DateTime<Utc>),
    /// This account's last reset waits for a reading of its quota asked for
    /// after it: it may already have refilled the pool.
    Recheck(String, RecheckHold),
}

impl PoolHold {
    /// When it ends at the latest.
    fn until(&self) -> DateTime<Utc> {
        match self {
            Self::Cooling(until) => *until,
            Self::Recheck(_, h) => h.until,
        }
    }
}

/// The enabled accounts of `input` that pool `key` draws on and whose last
/// reset awaits its re-check ([`PlannerInput::awaiting_recheck`]): the pool
/// waits for every one of them. Which pools an account serves is as in
/// `world` (any of them: a full reset also clears its scoped weeks); one it
/// does not have counts for every pool of its provider. A disabled account
/// serves nothing, so its reset cannot have refilled the pool, and nobody
/// polls it: it holds none while it is disabled. An account out for any other
/// reason is still read.
fn holding<'a>(
    input: &'a PlannerInput,
    world: &'a World,
    key: &'a StreamKey,
) -> impl Iterator<Item = (&'a str, RecheckHold)> {
    let serves = |id: &str| {
        let known = world.accounts.iter().find(|a| a.id == id);
        known.is_none_or(|a| a.lane_for(&key.scope).is_some())
    };
    input
        .accounts
        .iter()
        .filter(|a| a.enabled && a.provider == key.provider)
        .filter_map(|a| Some((a.id.as_str(), *input.awaiting_recheck.get(&a.id)?)))
        .filter(move |(id, _)| serves(id))
}

/// What holds pool `key` back right now, if anything: its provider's
/// redeem endpoint cooling down, or an account it waits for ([`holding`]).
fn pool_hold(input: &PlannerInput, world: &World, key: &StreamKey) -> Option<PoolHold> {
    if let Some(until) = input.redeem_cooldowns.get(&key.provider) {
        return Some(PoolHold::Cooling(*until));
    }
    // Name the account the pool waits for longest.
    holding(input, world, key)
        .max_by(|(a, x), (b, y)| x.until.cmp(&y.until).then_with(|| b.cmp(a)))
        .map(|(a, h)| PoolHold::Recheck(a.to_string(), h))
}

/// Whether the pool of `due`, a pick of `run`, has to wait after all
/// ([`holding`]) by `live`: the input read again while the pass runs, since
/// an account may have been enabled, added or reset meanwhile. The resets the
/// pass itself sent are not in it: the plan counted on them.
pub(crate) fn held_since(run: &PlanRun, due: &DuePick, live: &PlannerInput) -> bool {
    let pools = || run.redemptions.iter().map(|r| &r.pool);
    let Some(key) = pools().find(|k| pool_id(k) == due.pool) else {
        return true;
    };
    holding(live, &run.world, key).next().is_some()
}

/// A pool's stable id: `claude_code`, `claude_code:fable`.
fn pool_id(key: &StreamKey) -> String {
    match &key.scope {
        None => key.provider.as_str().to_string(),
        Some(s) => format!("{}:{s}", key.provider.as_str()),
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

/// The redemption that comes first in its pool at hour 0 among those the
/// pool needs now: the one a trigger spends, a suggestion, or an automatic one
/// that has to wait for another. One that needs a suggested reset is passed
/// over: it does not go by itself. So is one that `lapses` first.
fn first_in_pool_now(
    redemptions: &[JitRedemption],
    r: &JitRedemption,
    lapses: impl Fn(&JitRedemption) -> bool,
) -> bool {
    r.hour == 0
        && r.out_now
        && !redemptions
            .iter()
            .filter(|o| o.hour == 0 && o.out_now && !o.needs_suggested)
            .any(|o| o.pool == r.pool && o.order < r.order && !lapses(o))
}

/// What holds pool `key`, when the automatic grant slot `gi` lapses before that
/// ends at the latest, and when it lapses.
fn lapses_held(
    input: &PlannerInput,
    world: &World,
    policy: &JitPolicy,
    key: &StreamKey,
    gi: usize,
) -> Option<(PoolHold, DateTime<Utc>)> {
    if policy.modes[gi] != EffectiveConsume::Auto || !policy.held.contains(key) {
        return None;
    }
    let hold = pool_hold(input, world, key)?;
    let lapses = world.grants[gi].grant.expires_at?;
    (lapses <= hold.until()).then_some((hold, lapses))
}

/// When each of `redemptions` (in the order they were made) goes, as far as
/// the plan can tell. None goes before an earlier automatic one of its pool,
/// nor before one on its account that it counts on.
fn planned_times(
    input: &PlannerInput,
    world: &World,
    redemptions: &[JitRedemption],
    policy: &JitPolicy,
) -> Vec<DateTime<Utc>> {
    let now = input.now;
    let minutes = |m: f64| now + Duration::minutes(m as i64);
    let recheck = Duration::seconds(jit::RECHECK_FLOOR_SECS);
    let lapses =
        |r: &JitRedemption| lapses_held(input, world, policy, &r.pool, r.grant_index).is_some();
    // The latest automatic one so far that goes by itself.
    let mut in_pool: BTreeMap<&StreamKey, DateTime<Utc>> = BTreeMap::new();
    let mut on_account: BTreeMap<usize, DateTime<Utc>> = BTreeMap::new();
    let mut out = Vec::with_capacity(redemptions.len());
    for r in redemptions {
        let account = world.grants[r.grant_index].account_index;
        let auto = policy.modes[r.grant_index] == EffectiveConsume::Auto;
        let hold = pool_hold(input, world, &r.pool).map(|h| h.until());
        let own = match (r.hour, r.dry_in, r.minutes_left) {
            // Under the floor it goes once the pool has run dry, and nothing
            // holds it.
            (0, Some(m), _) => minutes(m.ceil()).max(hold.unwrap_or(now)),
            // Now, or once what holds the pool ends.
            (0, _, _) if r.out_now => hold.unwrap_or(now),
            // Else once the pool is within the lead time of running out: in
            // hour 0 from the minutes it has left, later at the hour it runs
            // out.
            (0, _, Some(m)) => minutes((m - policy.lead_minutes).max(0.0).round()),
            _ => world.t(r.hour),
        };
        let counts_on = on_account.get(&account).filter(|_| r.needs_automatic);
        let before = in_pool.get(&r.pool).max(counts_on);
        let at = match before {
            _ if r.due && hold.is_none() => now,
            // Then that one's account is read, or two minutes pass.
            Some(before) if r.hour == 0 => own.max(*before + recheck),
            Some(before) => own.max(*before),
            // An automatic pick of a pool that is out waits for something, as
            // it is not due. So does a second suggestion.
            None if r.hour == 0
                && r.out_now
                && r.dry_in.is_none()
                && !(first_in_pool_now(redemptions, r, lapses) && (hold.is_some() || !auto)) =>
            {
                own + recheck
            }
            None => own,
        };
        if lapses(r) {
            // The one after it goes in its place, once the hold ends.
            let from = hold.unwrap_or(now) - recheck;
            let latest = in_pool.entry(&r.pool).or_insert(from);
            *latest = from.max(*latest);
        } else if auto && !r.needs_suggested {
            let latest = in_pool.entry(&r.pool).or_insert(at);
            *latest = at.max(*latest);
            if r.hour == 0 {
                let latest = on_account.entry(account).or_insert(at);
                *latest = at.max(*latest);
            }
        }
        out.push(at);
    }
    out
}

/// Why a reset that may go once `hold` ends waits. Nothing more is sure: the
/// pool may not be out any more by then, or another reset goes first.
fn may_go_after(hold: &PoolHold, pool: &str) -> String {
    match hold {
        PoolHold::Cooling(until) => format!(
            "Waiting: {pool} ran out, but the reset service is unavailable until {}; this reset may go then, if {pool} is still out.",
            fmt_t(*until)
        ),
        PoolHold::Recheck(other, h) if h.running => format!(
            "Waiting: {pool} ran out, but a reset on `{other}` {}; this reset may go once that is done and `{other}` was checked again, if {pool} is still out.",
            under_way(h)
        ),
        PoolHold::Recheck(other, h) if h.unclear => format!(
            "Waiting: {pool} ran out, but the provider gave no clear answer about the reset on `{other}`; this reset may go after `{other}`'s next quota check (by {} at the latest), if {pool} is still out.",
            fmt_t(h.until)
        ),
        PoolHold::Recheck(other, _) => format!(
            "Waiting: {pool} ran out, but `{other}` was just reset and waits to be checked again; this reset may go then, if {pool} is still out."
        ),
    }
}

/// Why pool `pool` gets no reset while `hold` lasts, up to what comes after.
fn waits_for(hold: &PoolHold, pool: &str) -> String {
    let why = match hold {
        PoolHold::Cooling(until) => {
            format!("the reset service is unavailable until {}", fmt_t(*until))
        }
        PoolHold::Recheck(other, h) if h.running => {
            format!("a reset on `{other}` {}", under_way(h))
        }
        PoolHold::Recheck(other, h) if h.unclear => {
            format!("the provider gave no clear answer about the reset on `{other}`")
        }
        PoolHold::Recheck(other, _) => {
            format!("`{other}` was just reset and waits to be checked again")
        }
    };
    format!("Waiting: {pool} ran out, but {why}")
}

/// Why the reset that goes first once pool `pool` was checked again, but lapses
/// at `lapses`, before `hold` ends at the latest, waits. The check is often
/// long before both.
fn goes_before(hold: &PoolHold, pool: &str, lapses: DateTime<Utc>) -> String {
    format!(
        "{}; this reset goes only if that is done before it lapses, at {}, and {pool} is still out.",
        waits_for(hold, pool),
        fmt_t(lapses)
    )
}

/// Why any other reset that lapses at `lapses`, before `hold` ends at the
/// latest, is not planned.
fn lapses_before(hold: &PoolHold, pool: &str, lapses: DateTime<Utc>) -> String {
    let lapses = fmt_t(lapses);
    match hold {
        PoolHold::Cooling(until) => format!(
            "Not used: the reset service is unavailable until {}, and this reset lapses before that, at {lapses}.",
            fmt_t(*until)
        ),
        PoolHold::Recheck(_, h) => format!(
            "{} (by {} at the latest); this reset may lapse before that, at {lapses}.",
            waits_for(hold, pool),
            fmt_t(h.until)
        ),
    }
}

/// What goes in the held pools once nothing holds them.
struct AfterHold {
    /// The policy by then: what lapsed is out.
    policy: JitPolicy,
    /// Its picks, by the accounts as they are now, at most one per pool.
    picks: Vec<JitRedemption>,
    /// The picks if the holds end before anything lapses, when that differs.
    early: Vec<JitRedemption>,
}

impl AfterHold {
    fn new(
        input: &PlannerInput,
        world: &World,
        policy: &JitPolicy,
        start: Option<&Vec<SimAccount>>,
    ) -> Self {
        let as_now = policy;
        let mut policy = policy.clone();
        // The first hold to end of each provider's pools.
        let mut ends: BTreeMap<SubscriptionProvider, DateTime<Utc>> = BTreeMap::new();
        for key in &policy.held {
            if let Some(hold) = pool_hold(input, world, key) {
                let end = ends.entry(key.provider).or_insert(hold.until());
                *end = hold.until().min(*end);
            }
        }
        for (mode, g) in policy.modes.iter_mut().zip(&world.grants) {
            let end = ends.get(&g.grant.provider);
            if g.grant
                .expires_at
                .is_some_and(|e| end.is_some_and(|end| e <= *end))
            {
                *mode = EffectiveConsume::Hold;
            }
        }
        let picks = |policy: &JitPolicy| match start {
            Some(start) if !policy.held.is_empty() => world.due_without_holds(policy, start),
            _ => Vec::new(),
        };
        let early = match policy.modes == as_now.modes {
            true => Vec::new(),
            false => picks(as_now),
        };
        Self {
            picks: picks(&policy),
            policy,
            early,
        }
    }
}

/// How a reset that is `running` reads: one known from the ledger alone may as
/// well have been cut off.
fn under_way(h: &RecheckHold) -> &'static str {
    if h.from_ledger {
        "may still be under way"
    } else {
        "is under way"
    }
}

#[allow(clippy::too_many_arguments)]
fn recommendations(
    input: &PlannerInput,
    world: &World,
    obj: &Objective<'_>,
    baseline: &SimResult,
    best: &Schedule,
    best_sim: &SimResult,
    redemptions: &[JitRedemption],
    policy: &JitPolicy,
) -> Vec<GrantRecommendation> {
    let now = input.now;
    let best_value = obj.score(best_sim);
    let times = planned_times(input, world, redemptions, policy);
    let start = baseline.trace.as_deref().and_then(|tr| tr.first());
    let next = AfterHold::new(input, world, policy, start);
    let next_times = planned_times(input, world, &next.picks, policy);
    let lapses = |r: &JitRedemption| lapses_held(input, world, policy, &r.pool, r.grant_index);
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
        let Some(gi) = world
            .grants
            .iter()
            .position(|sg| sg.grant.id == g.id && sg.slot == 0)
        else {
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
        let used = redemptions.iter().position(|r| r.grant_index == gi);
        let used = used.map(|k| (redemptions[k].hour, &redemptions[k], times[k]));
        // It goes once its pool is no longer held, but the plan, which counts
        // on suggested resets, has it later or not at all.
        let after_hold = next
            .picks
            .iter()
            .zip(&next_times)
            .filter(|_| used.is_none_or(|(h, r, _)| h > 0 || !r.out_now || r.needs_suggested))
            .find(|(n, _)| n.grant_index == gi && policy.held.contains(&n.pool))
            .filter(|(n, _)| lapses(n).is_none())
            .and_then(|(n, at)| {
                let hold = pool_hold(input, world, &n.pool)?;
                Some((*at, may_go_after(&hold, &pool_name(&n.pool))))
            });
        // It goes first if the hold ends before it lapses. A cooldown never
        // ends early, and one that is due in another pool goes now.
        let due = used.is_some_and(|(_, r, _)| r.due);
        let early = next.early.iter().find(|n| n.grant_index == gi && !due);
        let after_hold = early
            .and_then(|n| Some((n, lapses(n)?)))
            .filter(|(_, (hold, _))| matches!(hold, PoolHold::Recheck(..)))
            .map(|(n, (hold, at))| (at, goes_before(&hold, &pool_name(&n.pool), at)))
            .or(after_hold);
        // The plan has it now, or while the endpoint cools down, but it lapses.
        let lapsed = used
            .filter(|(_, r, _)| !r.needs_suggested && after_hold.is_none())
            .and_then(|(_, r, _)| Some((r, lapses(r)?)))
            .filter(|(r, (hold, _))| r.out_now || matches!(hold, PoolHold::Cooling(_)));
        if let Some((r, (hold, at))) = lapsed {
            rec.reason = lapses_before(&hold, &pool_name(&r.pool), at);
            out.push(rec);
            continue;
        }
        match (used, after_hold) {
            (used, Some((at, why))) if used.is_none_or(|(_, r, _)| r.needs_suggested) => {
                rec.action = RecommendationAction::ScheduleAt(at);
                rec.scheduled_at = Some(at);
                rec.trigger = RecommendationTrigger::ShortfallRescue;
                rec.reason = why;
            }
            (Some((_, r, _)), _) if r.needs_suggested => {
                rec.reason = format!(
                    "Not used: it helps only after the suggested reset on `{}`.",
                    acct.id
                );
            }
            (Some((h, r, at)), after_hold) => {
                let mut without = best.clone();
                clear_from(world, &mut without, gi);
                rec.later_uses = (gi + 1..world.grants.len())
                    .take_while(|i| world.grants[*i].grant.id == g.id)
                    .filter_map(|i| best[i].map(|h| world.t(h)))
                    .collect();
                let (v_without, sim_without) = obj.evaluate(&without);
                let event = best_sim
                    .events
                    .iter()
                    .find(|e| e.grant_index == gi && e.applied);
                let forfeited = event.map(|e| e.forfeited_usd).unwrap_or(0.0);
                let saved =
                    best_value.avoided_api_fallback_usd - v_without.avoided_api_fallback_usd;
                rec.hours_gained =
                    best_value.recovered_working_hours - v_without.recovered_working_hours;
                rec.api_usd_saved = saved;
                rec.forfeited_refill_usd = forfeited;
                rec.net_value_usd = best_value.net_value_usd - v_without.net_value_usd;
                rec.trigger = RecommendationTrigger::ShortfallRescue;
                let pool = pool_name(&r.pool);
                let refills = fmt_until(world.t(h), r.refills_at);
                let limit = if r.weekly { "" } else { "5h " };
                let first = first_in_pool_now(redemptions, r, |o| lapses(o).is_some());
                let hold = first.then(|| pool_hold(input, world, &r.pool)).flatten();
                // Under the floor it waits for the pool to run dry, if that is
                // later.
                let hold = hold.filter(|h| r.dry_in.is_none() || at <= h.until());
                let scheduled = |why| (RecommendationAction::ScheduleAt(at), at, why);
                let (action, at, mut reason) = if let Some((at, why)) = after_hold {
                    (RecommendationAction::ScheduleAt(at), at, why)
                } else if let Some(hold) = hold {
                    // The pool is out and this is its pick, but nothing is
                    // tried until the hold lifts.
                    let why = match hold {
                        PoolHold::Recheck(other, h) if h.running && other == acct.id => format!(
                            "Waiting: {pool} ran out and a reset on `{other}` {}; once it is done, `{other}` is checked again.",
                            under_way(&h)
                        ),
                        PoolHold::Recheck(other, h) if h.running => format!(
                            "Next: {pool} ran out, but a reset on `{other}` {}; if {pool} is still out once it is done and `{other}` was checked again, this account goes ({limit}limit refills in {refills}).",
                            under_way(&h)
                        ),
                        PoolHold::Recheck(other, h) if h.unclear => format!(
                            "Next: {pool} ran out, but the provider gave no clear answer about the reset on `{other}`; this waits for `{other}`'s next quota check (by {} at the latest). If {pool} is still out then, this account goes ({limit}limit refills in {refills}).",
                            fmt_t(h.until)
                        ),
                        PoolHold::Recheck(other, _) => format!(
                            "Next: {pool} ran out, but `{other}` was just reset and waits to be checked again; if {pool} is still out then, this account goes ({limit}limit refills in {refills})."
                        ),
                        PoolHold::Cooling(until) => format!(
                            "Waiting: {pool} ran out, but {}'s reset service is unavailable until {}; this account goes first then ({limit}limit refills in {refills}).",
                            provider_name(r.pool.provider),
                            fmt_t(until)
                        ),
                    };
                    scheduled(why)
                } else if r.due || first && mode != EffectiveConsume::Auto {
                    (
                        RecommendationAction::SpendNow,
                        now,
                        if r.weekly {
                            format!(
                                "Used now: {pool} ran out; this account refills last ({refills})."
                            )
                        } else {
                            format!(
                                "Used now: {pool} ran out and no weekly-limited account has a usable reset; this account's 5h limit refills last ({refills})."
                            )
                        },
                    )
                } else if h == 0
                    && r.out_now
                    && r.dry_in
                        .is_none_or(|_| !first && policy.held.contains(&r.pool))
                {
                    scheduled(format!(
                        "Next in line: used once the reset before it is confirmed, if {pool} is still out; this account's {limit}limit refills in {refills}."
                    ))
                } else {
                    scheduled(format!(
                        "Waits until {pool} runs out (forecast {}), then resets this account: its {limit}limit refills last ({refills} later).",
                        fmt_t(at)
                    ))
                };
                let given_back = event.map(|e| e.weekly_giveback_usd).unwrap_or(0.0);
                if given_back > 0.0 && acct.cap_7d_usd > 0.0 {
                    // The weekly share and its dollars name the same
                    // capacity: a 5h window cleared alongside is never added.
                    let pct = (100.0 * given_back / acct.cap_7d_usd).round() as u32;
                    reason.push_str(&format!(
                        " It hands back ~{pct}% of the weekly limit (~${given_back:.0})."
                    ));
                }
                if forfeited > 0.0 {
                    reason.push_str(&format!(
                        " Restarting its week gives up ~${forfeited:.0} of the natural refill."
                    ));
                }
                let avoided_shortfall = saved + (sim_without.unmet_usd - best_sim.unmet_usd);
                if saved > 0.005 && avoided_shortfall > 0.0 {
                    reason.push_str(&format!(" Avoids ${saved:.2} of paid API."));
                }
                rec.action = action;
                rec.scheduled_at = Some(at);
                rec.reason = reason;
            }
            (None, _) => {
                rec.reason = wait_reason(
                    input,
                    world,
                    baseline,
                    best_sim,
                    gi,
                    policy,
                    redemptions,
                    &next,
                );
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

/// Why grant slot `gi` is not used in the plan, in plain words.
#[allow(clippy::too_many_arguments)]
fn wait_reason(
    input: &PlannerInput,
    world: &World,
    baseline: &SimResult,
    best_sim: &SimResult,
    gi: usize,
    policy: &JitPolicy,
    redemptions: &[JitRedemption],
    next: &AfterHold,
) -> String {
    let g = &world.grants[gi].grant;
    let ai = world.grants[gi].account_index;
    let acct = &world.accounts[ai];
    let trace = baseline.trace.as_deref();
    if g.requires_limit
        && trace.is_some_and(|tr| {
            !tr.iter()
                .any(|state| recoverable(&state[ai], g).1 && state[ai].active)
        })
    {
        return "Needs the account at its limit first, and the forecast never gets it there."
            .into();
    }
    let key = grant_pool(g);
    let pool = pool_name(&key);
    let lapses = g
        .expires_at
        .filter(|e| *e <= world.t(world.hours))
        .map(|e| format!(" If it is never needed it lapses unused {}.", fmt_t(e)))
        .unwrap_or_default();
    // A pool this grant serves is out right now (or within the lead time),
    // yet it is not spent: say why, in the policy's own terms. Its own pool
    // first, then the others it can serve: the general demand for a scoped
    // grant that hands its use back to the week, scoped pools for an
    // all-model grant.
    if let Some(start) = trace.and_then(|tr| tr.first()) {
        let mut keys = vec![key.clone()];
        keys.extend(
            world
                .demand
                .streams
                .keys()
                .filter(|k| k.provider == g.provider && **k != key)
                .filter(|k| match (&g.scope, &k.scope) {
                    (GrantScope::AllModels, Some(_)) => true,
                    (GrantScope::Scoped(_), None) => g.gives_back_weekly,
                    _ => false,
                })
                .cloned(),
        );
        for key in &keys {
            if let Some(why) =
                out_now_reason(input, world, policy, start, key, gi, redemptions, next)
            {
                return why;
            }
        }
    }
    let runs_out = best_sim
        .providers
        .get(&acct.provider)
        .is_some_and(|s| s.first_dry().is_some());
    if !runs_out {
        return format!(
            "Waits until {pool} runs out, then resets the account that refills last. {pool} covers forecast demand for the full {}-day horizon.{lapses}",
            world.hours / 24
        );
    }
    format!(
        "Waits until {pool} runs out, then resets the account that refills last; the forecast does not need this one.{lapses}"
    )
}

/// Why grant slot `gi` is not spent now in pool `key`, when that pool is
/// out (or within the lead time) at the start (`start`, at `now`).
#[allow(clippy::too_many_arguments)]
fn out_now_reason(
    input: &PlannerInput,
    world: &World,
    policy: &JitPolicy,
    start: &[SimAccount],
    key: &StreamKey,
    gi: usize,
    redemptions: &[JitRedemption],
    next: &AfterHold,
) -> Option<String> {
    let now = input.now;
    let acct = &start[world.grants[gi].account_index];
    acct.lane_for(&key.scope)?;
    let lanes = jit::pool_lanes(start, key);
    if !jit::pool_state(world, start, &lanes, key, now).out_within(policy.lead_minutes) {
        return None;
    }
    let pool = pool_name(key);
    // The pool's first pick: one that goes by itself, or
    // one that counts on a suggested reset, which nobody may ever use.
    let first_on = |needs_suggested: bool| {
        redemptions
            .iter()
            .filter(|r| r.hour == 0 && r.pool == *key && r.out_now)
            .filter(|r| r.needs_suggested == needs_suggested)
            .min_by_key(|r| r.order)
    };
    let account = |r: &JitRedemption| &world.accounts[world.grants[r.grant_index].account_index].id;
    let covering = first_on(false);
    let covered = covering.map(account);
    let used = vec![None; world.grants.len()];
    let auto = |gi: usize| policy.modes[gi] == EffectiveConsume::Auto;
    let taken = redemptions
        .iter()
        .filter(|r| r.hour == 0 && r.pool == *key && r.out_now && !r.needs_suggested)
        .filter(|r| lapses_held(input, world, policy, key, r.grant_index).is_none())
        .any(|r| auto(r.grant_index));
    if auto(gi)
        && !taken
        && let Some(why) = goes_later(input, world, policy, start, key, gi, redemptions, next)
    {
        return Some(why);
    }
    let too_little = || {
        format!(
            "Not used: {pool} is out, but resetting `{}` would give back too little to be worth a reset.",
            acct.id
        )
    };
    match jit::assess(world, policy, start, key, gi, 0, now, &used) {
        Err(Skip::RefillsSoon(at)) => Some(format!(
            "Not used: `{}` refills on its own at {}.",
            acct.id,
            fmt_t(at)
        )),
        Err(Skip::NotUsableNow { until: Some(at) }) => Some(format!(
            "Not used: {pool} is out, but this reset cannot be used until {}.",
            fmt_t(at)
        )),
        Err(Skip::NotUsableNow { until: None }) => Some(format!(
            "Not used: {pool} is out, but the provider does not let this reset be used right now."
        )),
        Err(Skip::StartsLater(at)) => Some(format!(
            "Not used: {pool} is out, but this reset only starts {}.",
            fmt_t(at)
        )),
        Err(Skip::NeedsLimit) => Some(format!(
            "Not used: {pool} is out, but the provider allows this reset only once `{}` is at its limit.",
            acct.id
        )),
        Err(Skip::Refused(Refusal::Rejected)) => Some(format!(
            "Not used: the provider turned this reset down in the last {} minutes, so it is left out for now.",
            jit::REFUSED_COOLDOWN_MINUTES
        )),
        Err(Skip::Refused(Refusal::NotSent)) => Some(format!(
            "Not used: this reset could not be sent to the provider in the last {} minutes, so it is left out for now.",
            jit::REFUSED_COOLDOWN_MINUTES
        )),
        Err(Skip::Refused(Refusal::SignInNeeded)) => Some(format!(
            "Not used: this reset could not be sent in the last {} minutes because `{}` needed a new sign-in, so it is left out for now.",
            jit::REFUSED_COOLDOWN_MINUTES,
            acct.id
        )),
        Err(Skip::Refused(Refusal::Unclear)) => Some(format!(
            "Not used again yet: the provider gave no clear answer when this reset was tried, so this waits for `{}`'s quota to show whether it went through.",
            acct.id
        )),
        Err(Skip::TooLittle) => Some(too_little()),
        Ok(c) if c.under_floor && covered.is_none() => Some(too_little()),
        Ok(_) if covered.is_none() => first_on(true).map(account).map(|other| {
            let mut sent = start.to_vec();
            for r in redemptions.iter().filter(|r| r.due) {
                let g = &world.grants[r.grant_index];
                apply_redemption(&mut sent[g.account_index], &g.grant, now, true);
            }
            let alone = jit::assess(world, policy, &sent, key, gi, 0, now, &used);
            if !alone.is_ok_and(|c| !c.under_floor) {
                // Only one on its own account can change that.
                return format!("Not needed now: another reset on `{}` is used now.", acct.id);
            }
            let suggested = policy.modes[gi] == EffectiveConsume::SuggestOnly;
            let which = if suggested && *other == acct.id { "other " } else { "" };
            format!(
                "Not used: the plan counts on the {which}suggested reset on `{other}` first. Without it, this reset would help {pool} by itself."
            )
        }),
        Ok(_) | Err(Skip::NotBlocked) => covered.map(|other| {
            // Unless that one lapses first.
            let lapses = covering.and_then(|r| lapses_held(input, world, policy, key, r.grant_index));
            if let Some((hold, _)) = lapses {
                return format!("{}.", waits_for(&hold, &pool));
            }
            if *other == acct.id {
                format!("Not needed now: another reset on `{other}` covers {pool}.")
            } else {
                format!("Not needed now: the reset on `{other}` covers {pool}.")
            }
        }),
        Err(Skip::Held | Skip::Spent | Skip::Inactive | Skip::NotInPool) => None,
    }
}

/// Why the automatic grant slot `gi`, which the plan does not use since it
/// counts on suggested resets, may still go in pool `key` without them: once
/// nothing holds the pool, or once it has run dry. `None` when it would not.
#[allow(clippy::too_many_arguments)]
fn goes_later(
    input: &PlannerInput,
    world: &World,
    policy: &JitPolicy,
    start: &[SimAccount],
    key: &StreamKey,
    gi: usize,
    redemptions: &[JitRedemption],
    next: &AfterHold,
) -> Option<String> {
    let now = input.now;
    let mut accounts = start.to_vec();
    let mut used = vec![None; world.grants.len()];
    for r in redemptions.iter().filter(|r| r.due) {
        let g = &world.grants[r.grant_index];
        apply_redemption(&mut accounts[g.account_index], &g.grant, now, true);
        used[r.grant_index] = Some(0);
    }
    let lanes = jit::pool_lanes(&accounts, key);
    let pool = jit::pool_state(world, &accounts, &lanes, key, now);
    let c = jit::assess(world, policy, &accounts, key, gi, 0, now, &used).ok()?;
    if !pool.out_within(policy.lead_minutes)
        || c.under_floor && jit::floor_keeps_back(world, policy, &accounts, key, gi, 0, now, &used)
    {
        return None;
    }
    let name = pool_name(key);
    let hold = pool_hold(input, world, key);
    if let Some((hold, lapses)) = lapses_held(input, world, policy, key, gi) {
        return Some(lapses_before(&hold, &name, lapses));
    }
    // The resets that go first once nothing holds the pool any more.
    let first = next.picks.iter().filter(|n| {
        let until = pool_hold(input, world, &n.pool).map(|h| h.until());
        until.is_some_and(|u| hold.as_ref().is_some_and(|h| u <= h.until()))
    });
    for n in first.filter(|n| n.grant_index != gi) {
        let hold = hold.as_ref()?;
        let g = &world.grants[n.grant_index];
        apply_redemption(&mut accounts[g.account_index], &g.grant, now, true);
        used[n.grant_index] = Some(0);
        let pool = jit::pool_state(world, &accounts, &lanes, key, now);
        let covers = !pool.out_within(policy.lead_minutes);
        let policy = &next.policy;
        let c = jit::assess(world, policy, &accounts, key, gi, 0, now, &used);
        let kept_back = |under_floor| {
            under_floor && jit::floor_keeps_back(world, policy, &accounts, key, gi, 0, now, &used)
        };
        if covers || c.map_or(true, |c| kept_back(c.under_floor)) {
            // Another one goes first if the check comes before that one lapses.
            let sure = matches!(hold, PoolHold::Cooling(_))
                || next.early.is_empty()
                || next.early.iter().any(|e| e.grant_index == n.grant_index);
            if !sure {
                return Some(format!("{}.", waits_for(hold, &name)));
            }
            let on = &world.accounts[g.account_index].id;
            let which = match world.grants[gi].account_index == g.account_index {
                true => "another",
                false => "the",
            };
            return Some(format!(
                "{}; if {} is still out after that, {which} reset on `{on}` goes first{}.",
                waits_for(hold, &name),
                pool_name(&n.pool),
                match covers {
                    true if n.pool == *key => " and covers it".into(),
                    true => format!(" and covers {name}"),
                    false => String::new(),
                }
            ));
        }
    }
    let dry = pool
        .minutes_left()
        .filter(|_| c.under_floor && !pool.out())
        .map(|left| now + Duration::minutes(left.ceil() as i64));
    match (hold, dry) {
        (Some(hold), dry) if dry.is_none_or(|d| d <= hold.until()) => {
            Some(may_go_after(&hold, &name))
        }
        (_, dry) => Some(format!(
            "Waits until {name} runs out (forecast {}): it gives back too little to go before that.",
            fmt_t(dry?)
        )),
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
        // A `requires_limit` grant the just-in-time plan spends later (its
        // pool runs out then): steer traffic there so it is at its limit in
        // time. Expiry alone never triggers it: a grant never needed lapses.
        if g.requires_limit
            && let Some(h) = best[gi].filter(|h| *h > 0)
            && !recoverable(acct, g).1
            && g.expires_at.is_none_or(|e| e > now)
        {
            hints.push(RoutingHint {
                account_id: acct.id.clone(),
                kind: RoutingHintKind::ReachLimitForExpiringGrant,
                weight: 2.0,
                expires_at: now + ttl,
                reason: format!(
                    "A reset on `{}` only works at the limit, and the forecast needs it {}; concentrating traffic there gets it ready in time.",
                    acct.id,
                    fmt_t(world.t(h))
                ),
            });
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
