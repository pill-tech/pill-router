//! Multi-account hourly simulator.
//!
//! Every account is modelled as one or more *lanes* (the base all-model lane,
//! scoped weekly allowances, or Antigravity quota families). A lane has a 5h
//! and/or 7d window measured in API-equivalent USD. Each simulated hour:
//! 1. windows whose reset time passed refill (natural resets),
//! 2. grant redemptions scheduled for that hour are applied,
//! 3. each demand stream is routed across eligible lanes (soonest weekly reset
//!    first, the router's default) and anything left spills to the paid API
//!    fallback (or is unmet when no fallback exists).

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{BankedGrant, GrantClears, GrantScope};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{
    ANTIGRAVITY_GEMINI, ANTIGRAVITY_GEMINI_ARGON, AccountQuota, BucketKind, QuotaBucket,
    scoped_weekly_matches_scope,
};

use crate::calibration::{Calibration, WindowKind};
use crate::demand::{DemandProfile, StreamKey};

/// A window counts as "at limit" for `requires_limit` grants at this utilization.
pub const LIMIT_FRAC: f64 = 0.95;
/// A window counts as dry at this utilization.
pub const DRY_FRAC: f64 = 0.99;
pub const ANTIGRAVITY_DEFAULT_FAMILIES: [&str; 3] = ["claude_gpt", "gemini_argon", "gemini"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub cap_usd: f64,
    pub used_usd: f64,
    pub resets_at: DateTime<Utc>,
    pub period_hours: i64,
    pub eligible: bool,
}

impl Window {
    pub fn fresh(cap_usd: f64, now: DateTime<Utc>, period_hours: i64) -> Self {
        Self {
            cap_usd,
            used_usd: 0.0,
            resets_at: now + Duration::hours(period_hours),
            period_hours,
            eligible: true,
        }
    }

    pub fn from_bucket(
        b: &QuotaBucket,
        cap_usd: f64,
        now: DateTime<Utc>,
        period_hours: i64,
    ) -> Self {
        Self {
            cap_usd,
            used_usd: b.used_at(now) / 100.0 * cap_usd,
            resets_at: b
                .resets_at
                .filter(|r| *r > now)
                .unwrap_or(now + Duration::hours(period_hours)),
            period_hours,
            eligible: b.eligible,
        }
    }

    /// Natural resets up to `t`.
    pub fn roll(&mut self, t: DateTime<Utc>) {
        if self.period_hours <= 0 {
            return;
        }
        while t >= self.resets_at {
            self.used_usd = 0.0;
            self.resets_at += Duration::hours(self.period_hours);
        }
    }

    pub fn avail(&self) -> f64 {
        if self.eligible {
            (self.cap_usd - self.used_usd).max(0.0)
        } else {
            0.0
        }
    }

    pub fn used_frac(&self) -> f64 {
        if self.cap_usd <= 0.0 {
            1.0
        } else {
            (self.used_usd / self.cap_usd).clamp(0.0, 1.0)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lane {
    /// `None` = base all-model lane; otherwise scoped allowance or quota family.
    pub scope: Option<String>,
    pub five: Option<Window>,
    pub week: Option<Window>,
    /// Consumption also draws down the base lane (non-independent scoped allowance).
    pub draws_base: bool,
}

impl Lane {
    fn own_avail(&self) -> f64 {
        let mut a = f64::INFINITY;
        if let Some(w) = &self.five {
            a = a.min(w.avail());
        }
        if let Some(w) = &self.week {
            a = a.min(w.avail());
        }
        if a.is_infinite() { 0.0 } else { a }
    }

    fn consume(&mut self, x: f64) {
        if let Some(w) = &mut self.five {
            w.used_usd += x;
        }
        if let Some(w) = &mut self.week {
            w.used_usd += x;
        }
    }

    fn roll(&mut self, t: DateTime<Utc>) {
        if let Some(w) = &mut self.five {
            w.roll(t);
        }
        if let Some(w) = &mut self.week {
            w.roll(t);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimAccount {
    pub id: String,
    pub provider: SubscriptionProvider,
    pub active: bool,
    pub cap_7d_usd: f64,
    pub cap_5h_usd: f64,
    pub lanes: Vec<Lane>,
}

impl SimAccount {
    pub fn base_lane(&self) -> Option<usize> {
        self.lanes.iter().position(|l| l.scope.is_none())
    }

    fn lane_for(&self, scope: &Option<String>) -> Option<usize> {
        let exact = self.lanes.iter().position(|l| match (&l.scope, scope) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            (None, None) => true,
            _ => false,
        });
        match exact {
            Some(i) => Some(i),
            // Accounts in one fleet can name the same model's lane
            // differently (`seven_day_omelette` on one, `seven_day_opus` on
            // another) while demand is classified under one name: a lane
            // that covers the demand's scope serves it before the base lane.
            None if self.provider != SubscriptionProvider::Antigravity => scope
                .as_deref()
                .and_then(|s| {
                    self.lanes.iter().position(|l| {
                        l.scope
                            .as_deref()
                            .is_some_and(|ls| scoped_weekly_matches_scope(ls, s))
                    })
                })
                .or_else(|| self.base_lane()),
            // Google meters every Gemini model in one `gemini` group today: an
            // account without a `gemini_argon` lane serves that demand from `gemini`.
            None if scope
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(ANTIGRAVITY_GEMINI_ARGON)) =>
            {
                self.lane_for(&Some(ANTIGRAVITY_GEMINI.to_string()))
            }
            None => None,
        }
    }

    pub fn lane_avail(&self, idx: usize) -> f64 {
        if !self.active {
            return 0.0;
        }
        let lane = &self.lanes[idx];
        let mut a = lane.own_avail();
        if lane.draws_base {
            if let Some(b) = self.base_lane().filter(|b| *b != idx) {
                a = a.min(self.lanes[b].own_avail());
            }
        }
        a
    }

    fn consume(&mut self, idx: usize, x: f64) {
        self.lanes[idx].consume(x);
        if self.lanes[idx].draws_base {
            if let Some(b) = self.base_lane().filter(|b| *b != idx) {
                self.lanes[b].consume(x);
            }
        }
    }

    /// Weekly windows that represent this account's primary capacity.
    pub fn primary_weeks(&self) -> impl Iterator<Item = &Window> {
        let ag = self.provider == SubscriptionProvider::Antigravity;
        self.lanes
            .iter()
            .filter(move |l| ag || l.scope.is_none())
            .filter_map(|l| l.week.as_ref())
    }

    /// Soonest weekly reset across primary lanes.
    pub fn week_reset(&self) -> Option<DateTime<Utc>> {
        self.primary_weeks().map(|w| w.resets_at).min()
    }
}

/// Which window of which lane a grant clears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowSel {
    Five,
    Week,
}

/// Windows a grant would clear on `acct`.
///
/// A scoped grant clears the lane it names exactly (in any case) and every
/// lane whose scope covers the grant's (see `scoped_weekly_matches_scope`):
/// the `omelette` lane for an `opus`, `claude_opus_4.6` or
/// `anthropic/claude-opus-4-6[1m]` grant, and an `opus` lane for an
/// `omelette` one, while a versioned lane (`claude_fable_5.2`) clears only
/// for a grant of that same version, never for a bare `fable`.
/// Antigravity families match by exact scope only, keeping each family's
/// boundary. Antigravity does not emit banked grants today; if it ever does,
/// a `gemini_argon` grant needs the same fallback to the `gemini` lane that
/// `SimAccount::lane_for` applies to demand (Google meters every Gemini
/// model in one `gemini` group).
pub fn clear_targets(acct: &SimAccount, grant: &BankedGrant) -> Vec<(usize, WindowSel)> {
    let ag = acct.provider == SubscriptionProvider::Antigravity;
    let mut out = Vec::new();
    for (i, lane) in acct.lanes.iter().enumerate() {
        let matches_scope = match &grant.scope {
            GrantScope::AllModels => true,
            GrantScope::Scoped(s) => lane.scope.as_deref().is_some_and(|ls| {
                ls.eq_ignore_ascii_case(s) || (!ag && scoped_weekly_matches_scope(ls, s))
            }),
        };
        let scoped_grant = matches!(grant.scope, GrantScope::Scoped(_));
        if !matches_scope {
            // A Claude Code model-scoped grant that clears the 5h window (e.g.
            // a model-launch reset) clears the one shared (unscoped) 5h
            // window, never another lane's weekly one. Only Claude Code has
            // that shape: Antigravity families each have their own 5h window,
            // and Codex / Muse scoped grants are not known to touch it. A
            // full shared 5h window then also satisfies `requires_limit`,
            // since it is a limit the grant clears.
            if scoped_grant
                && acct.provider == SubscriptionProvider::ClaudeCode
                && lane.scope.is_none()
                && lane.five.is_some()
                && grant.clears(GrantClears::FiveHour)
            {
                out.push((i, WindowSel::Five));
            }
            continue;
        }
        let primary = lane.scope.is_none() || ag;
        if lane.five.is_some() && grant.clears(GrantClears::FiveHour) && (primary || scoped_grant) {
            out.push((i, WindowSel::Five));
        }
        if lane.week.is_some() {
            let clears_week = if primary {
                grant.clears(GrantClears::SevenDay)
                    || (scoped_grant && grant.clears(GrantClears::ScopedWeekly))
            } else if scoped_grant {
                // The grant names this lane's model.
                grant.clears(GrantClears::ScopedWeekly) || grant.clears(GrantClears::SevenDay)
            } else {
                // An all-models grant clears every model's weekly window only
                // when it is a true full reset (it clears the base week too).
                // One that clears a scoped weekly window but not the base one
                // belongs to a single model its scope could not be inferred
                // for: crediting it with every model's week would over-value
                // it and could spend it early.
                grant.clears(GrantClears::ScopedWeekly) && grant.clears(GrantClears::SevenDay)
            };
            if clears_week {
                out.push((i, WindowSel::Week));
            }
        }
    }
    out
}

fn window(acct: &SimAccount, lane: usize, sel: WindowSel) -> Option<&Window> {
    match sel {
        WindowSel::Five => acct.lanes[lane].five.as_ref(),
        WindowSel::Week => acct.lanes[lane].week.as_ref(),
    }
}

/// USD a redemption would clear right now, and whether `requires_limit` is met.
pub fn recoverable(acct: &SimAccount, grant: &BankedGrant) -> (f64, bool) {
    recoverable_for_targets(acct, grant, &clear_targets(acct, grant))
}

/// `recoverable` for the windows `targets` (`clear_targets(acct, grant)`,
/// which only depends on the account's lane names and shapes, so a caller
/// can work it out once and reuse it across hours).
///
/// Counts exactly what `apply_redemption` would recover: each window's used
/// capacity, plus, for a `gives_back_weekly` grant, each cleared scoped week
/// that draws on the base week handed back to it, never more in total than
/// the base week still has used (nothing once the grant clears the base week
/// itself, and a give-back shared across two lanes covering one model is
/// counted once).
pub(crate) fn recoverable_for_targets(
    acct: &SimAccount,
    grant: &BankedGrant,
    targets: &[(usize, WindowSel)],
) -> (f64, bool) {
    let base = acct.base_lane();
    let mut base_used = base
        .and_then(|b| acct.lanes[b].week.as_ref())
        .map_or(0.0, |w| w.used_usd);
    let mut usd = 0.0;
    let mut at_limit = false;
    for &(lane, sel) in targets {
        let Some(w) = window(acct, lane, sel) else {
            continue;
        };
        at_limit |= w.used_frac() >= LIMIT_FRAC;
        if sel == WindowSel::Week && Some(lane) == base {
            usd += base_used.min(w.cap_usd);
            base_used = 0.0;
            continue;
        }
        let cleared = w.used_usd.min(w.cap_usd);
        usd += cleared;
        if sel == WindowSel::Week && grant.gives_back_weekly && acct.lanes[lane].draws_base {
            // scoped consumption handed back to the base weekly window
            let back = cleared.min(base_used);
            base_used -= back;
            usd += back;
        }
    }
    (usd, at_limit)
}

/// Outcome of applying one redemption.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RedemptionEvent {
    pub grant_index: usize,
    pub hour: usize,
    pub at: DateTime<Utc>,
    pub applied: bool,
    pub recovered_usd: f64,
    /// Part of `recovered_usd` that simulated demand actually consumes before
    /// each cleared window next refills (or the horizon ends), beyond the
    /// headroom the window already had. Capacity that would have refilled for
    /// free at the natural reset is not counted.
    #[serde(default)]
    pub usable_usd: f64,
    /// OpenAI semantics: share of the upcoming natural weekly refill pushed out.
    pub forfeited_usd: f64,
    pub note: String,
}

/// A window cleared by a redemption, followed until it next refills.
struct ClearedWindow {
    event: usize,
    account: usize,
    lane: usize,
    sel: WindowSel,
    /// `used_usd` right after the redemption.
    used_after: f64,
    /// Headroom the window had before the redemption.
    headroom: f64,
    /// Capacity the redemption cleared.
    cleared: f64,
}

impl ClearedWindow {
    /// Cleared capacity that demand consumed, given the window's `used_usd`
    /// when it refills, is cleared again, or the horizon ends.
    fn usable(&self, used_now: f64) -> f64 {
        ((used_now - self.used_after) - self.headroom).clamp(0.0, self.cleared)
    }
}

/// `(lane, sel, used_usd)` of every window on `acct`.
fn window_usage(acct: &SimAccount) -> Vec<(usize, WindowSel, f64)> {
    let mut out = Vec::new();
    for (i, l) in acct.lanes.iter().enumerate() {
        if let Some(w) = &l.five {
            out.push((i, WindowSel::Five, w.used_usd));
        }
        if let Some(w) = &l.week {
            out.push((i, WindowSel::Week, w.used_usd));
        }
    }
    out
}

/// Apply `grant` to `acct` at `t`. Returns the event (not applied when the
/// provider would refuse: not redeemable or `requires_limit` unmet).
pub fn apply_redemption(
    acct: &mut SimAccount,
    grant: &BankedGrant,
    t: DateTime<Utc>,
    first_hour: bool,
) -> (bool, f64, f64, String) {
    if !acct.active {
        return (false, 0.0, 0.0, "account inactive".into());
    }
    if !grant.redeemable_at(t) || (first_hour && !grant.usable_now) {
        return (false, 0.0, 0.0, "grant not redeemable at this time".into());
    }
    let targets = clear_targets(acct, grant);
    let (_, at_limit) = recoverable_for_targets(acct, grant, &targets);
    if grant.requires_limit && !at_limit {
        return (false, 0.0, 0.0, "account not at limit yet".into());
    }
    let base = acct.base_lane();
    let mut recovered = 0.0;
    let mut forfeited = 0.0;
    for (lane, sel) in targets {
        let draws_base = acct.lanes[lane].draws_base;
        let w = match sel {
            WindowSel::Five => acct.lanes[lane].five.as_mut(),
            WindowSel::Week => acct.lanes[lane].week.as_mut(),
        };
        let Some(w) = w else { continue };
        let cleared = w.used_usd.min(w.cap_usd);
        recovered += cleared;
        w.used_usd = 0.0;
        if sel == WindowSel::Week && grant.restarts_week {
            let week = Duration::hours(w.period_hours.max(1));
            let ahead = (w.resets_at - t).num_minutes().max(0) as f64 / week.num_minutes() as f64;
            forfeited += w.cap_usd * (1.0 - ahead.clamp(0.0, 1.0));
            w.resets_at = t + week;
        }
        if sel == WindowSel::Week && grant.gives_back_weekly && draws_base {
            if let Some(b) = base.filter(|b| *b != lane) {
                if let Some(bw) = acct.lanes[b].week.as_mut() {
                    let back = cleared.min(bw.used_usd);
                    bw.used_usd -= back;
                    recovered += back;
                }
            }
        }
    }
    (true, recovered, forfeited, String::new())
}

/// Per-provider hourly series.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ProviderSeries {
    pub demand_usd: Vec<f64>,
    pub spill_usd: Vec<f64>,
    /// Pooled remaining weekly capacity (0..=100).
    pub remaining_pct: Vec<f64>,
    pub dry: Vec<bool>,
}

impl ProviderSeries {
    pub fn first_dry(&self) -> Option<usize> {
        self.dry.iter().position(|d| *d)
    }
    pub fn dry_hours(&self) -> usize {
        self.dry.iter().filter(|d| **d).count()
    }
    pub fn spill_total(&self) -> f64 {
        self.spill_usd.iter().sum()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimResult {
    pub start: DateTime<Utc>,
    pub hours: usize,
    pub api_fallback_usd: f64,
    pub unmet_usd: f64,
    pub dry_hours: usize,
    pub providers: BTreeMap<SubscriptionProvider, ProviderSeries>,
    pub events: Vec<RedemptionEvent>,
    /// Account state at the start of every hour (after natural resets), when traced.
    #[serde(skip)]
    pub trace: Option<Vec<Vec<SimAccount>>>,
    /// Natural window refills seen during the run, when traced, with how much
    /// of each window was used right before it refilled.
    #[serde(skip)]
    pub natural_resets: Vec<NaturalReset>,
}

/// One natural window refill inside a traced simulation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NaturalReset {
    /// Hour offset at whose start the window refilled.
    pub hour: usize,
    pub account: usize,
    pub lane: usize,
    pub sel: WindowSel,
    /// `used_usd` (capped at `cap_usd`) just before the refill.
    pub used_usd: f64,
    pub cap_usd: f64,
}

impl SimResult {
    pub fn shortfall_usd(&self) -> f64 {
        self.api_fallback_usd + self.unmet_usd
    }
    pub fn forfeited_usd(&self) -> f64 {
        self.events.iter().map(|e| e.forfeited_usd).sum()
    }
}

/// Most uses of one multi-use grant the optimizer plans within a horizon.
pub const MAX_SLOTS_PER_GRANT: u32 = 3;

/// One planned *use* of a grant attached to a simulated account. A grant with
/// `resets_left = n` contributes `min(n, MAX_SLOTS_PER_GRANT)` slots, in order;
/// slot `k + 1` may only be scheduled strictly after slot `k`.
#[derive(Debug, Clone, PartialEq)]
pub struct SimGrant {
    pub grant: BankedGrant,
    pub account_index: usize,
    /// 0-based use index within the grant.
    pub slot: u32,
}

/// Simulation world: accounts, grants and demand.
#[derive(Debug, Clone)]
pub struct World {
    pub start: DateTime<Utc>,
    pub hours: usize,
    pub accounts: Vec<SimAccount>,
    pub grants: Vec<SimGrant>,
    pub demand: DemandProfile,
    pub api_fallback_available: bool,
    /// With a paid-API fallback, a provider-day whose total spill stays at or
    /// below this (USD) does not count as lost working hours: the work kept
    /// going on the fallback for less than the tolerated cost.
    pub dry_spill_threshold_usd: f64,
}

/// `schedule[i]` = hour offset at which grant slot `i` is redeemed, if any.
pub type Schedule = Vec<Option<usize>>;

impl World {
    pub fn t(&self, hour: usize) -> DateTime<Utc> {
        self.start + Duration::hours(hour as i64)
    }

    pub fn empty_schedule(&self) -> Schedule {
        vec![None; self.grants.len()]
    }

    /// Hours in which some provider was dry *and* the loss is real: either no
    /// paid fallback exists, or that provider's spill over the day (24h block
    /// from the simulation start) exceeds `dry_spill_threshold_usd`.
    fn counted_dry_hours(
        &self,
        providers: &BTreeMap<SubscriptionProvider, ProviderSeries>,
    ) -> usize {
        (0..self.hours)
            .filter(|h| {
                providers.values().any(|s| {
                    if !s.dry.get(*h).copied().unwrap_or(false) {
                        return false;
                    }
                    if !self.api_fallback_available {
                        return true;
                    }
                    let day = h / 24;
                    let day_spill: f64 = s.spill_usd.iter().skip(day * 24).take(24).sum();
                    day_spill > self.dry_spill_threshold_usd
                })
            })
            .count()
    }

    pub fn simulate(&self, schedule: &Schedule, trace: bool) -> SimResult {
        let mut accounts = self.accounts.clone();
        let mut by_hour: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (gi, h) in schedule.iter().enumerate() {
            if let Some(h) = h {
                by_hour.entry(*h).or_default().push(gi);
            }
        }
        let mut providers: BTreeMap<SubscriptionProvider, ProviderSeries> = BTreeMap::new();
        for p in accounts
            .iter()
            .map(|a| a.provider)
            .chain(self.demand.providers())
        {
            providers.entry(p).or_default();
        }
        let mut res = SimResult {
            start: self.start,
            hours: self.hours,
            api_fallback_usd: 0.0,
            unmet_usd: 0.0,
            dry_hours: 0,
            providers: BTreeMap::new(),
            events: Vec::new(),
            trace: trace.then(Vec::new),
            natural_resets: Vec::new(),
        };
        let mut cleared: Vec<ClearedWindow> = Vec::new();
        // Lane names never change during a simulation (redemptions, use and
        // rolls only move window numbers), so each stream's lane on each
        // account is worked out once, not every hour, and only on accounts
        // of the stream's provider: `serve_with_lanes` never reads the rest.
        let lane_table: Vec<Vec<Option<usize>>> = self
            .demand
            .streams
            .keys()
            .map(|key| {
                accounts
                    .iter()
                    .map(|a| {
                        (a.provider == key.provider)
                            .then(|| a.lane_for(&key.scope))
                            .flatten()
                    })
                    .collect()
            })
            .collect();
        for h in 0..self.hours {
            let t = self.t(h);
            // A cleared window that refills now has had all the use it gets.
            cleared.retain(|c| match window(&accounts[c.account], c.lane, c.sel) {
                Some(w) if w.period_hours > 0 && t >= w.resets_at => {
                    res.events[c.event].usable_usd += c.usable(w.used_usd);
                    false
                }
                _ => true,
            });
            if trace {
                for (ai, a) in accounts.iter().enumerate() {
                    for (li, l) in a.lanes.iter().enumerate() {
                        for (sel, w) in [(WindowSel::Five, &l.five), (WindowSel::Week, &l.week)] {
                            if let Some(w) = w
                                .as_ref()
                                .filter(|w| w.period_hours > 0 && t >= w.resets_at)
                            {
                                res.natural_resets.push(NaturalReset {
                                    hour: h,
                                    account: ai,
                                    lane: li,
                                    sel,
                                    used_usd: w.used_usd.min(w.cap_usd).max(0.0),
                                    cap_usd: w.cap_usd,
                                });
                            }
                        }
                    }
                }
            }
            for a in &mut accounts {
                for l in &mut a.lanes {
                    l.roll(t);
                }
            }
            if let Some(tr) = &mut res.trace {
                tr.push(accounts.clone());
            }
            if let Some(gis) = by_hour.get(&h) {
                for gi in gis {
                    let g = &self.grants[*gi];
                    let ai = g.account_index;
                    let before = window_usage(&accounts[ai]);
                    let (applied, rec, forf, note) =
                        apply_redemption(&mut accounts[ai], &g.grant, t, h == 0);
                    let event = res.events.len();
                    res.events.push(RedemptionEvent {
                        grant_index: *gi,
                        hour: h,
                        at: t,
                        applied,
                        recovered_usd: rec,
                        usable_usd: 0.0,
                        forfeited_usd: forf,
                        note,
                    });
                    for (lane, sel, used_before) in before {
                        let Some(w) = window(&accounts[ai], lane, sel) else {
                            continue;
                        };
                        let freed = used_before.min(w.cap_usd) - w.used_usd.min(w.cap_usd);
                        if freed <= 1e-12 {
                            continue;
                        }
                        // Cleared again before it refilled: close the earlier tracking.
                        cleared.retain(|c| {
                            if c.account == ai && c.lane == lane && c.sel == sel {
                                res.events[c.event].usable_usd += c.usable(used_before);
                                false
                            } else {
                                true
                            }
                        });
                        cleared.push(ClearedWindow {
                            event,
                            account: ai,
                            lane,
                            sel,
                            used_after: w.used_usd,
                            headroom: (w.cap_usd - used_before).max(0.0),
                            cleared: freed,
                        });
                    }
                }
            }
            let mut demand_by_p: BTreeMap<SubscriptionProvider, f64> = BTreeMap::new();
            let mut spill_by_p: BTreeMap<SubscriptionProvider, f64> = BTreeMap::new();
            for (key, lanes) in self.demand.streams.keys().zip(&lane_table) {
                let d = self.demand.at(key, t);
                *demand_by_p.entry(key.provider).or_default() += d;
                let spill = serve_with_lanes(&mut accounts, key, d, lanes);
                *spill_by_p.entry(key.provider).or_default() += spill;
            }
            for (p, series) in providers.iter_mut() {
                let d = demand_by_p.get(p).copied().unwrap_or(0.0);
                let s = spill_by_p.get(p).copied().unwrap_or(0.0);
                let (cap, avail) = accounts
                    .iter()
                    .filter(|a| a.provider == *p && a.active)
                    .flat_map(|a| a.primary_weeks())
                    .fold((0.0, 0.0), |(c, v), w| (c + w.cap_usd, v + w.avail()));
                let dry = d > 1e-9 && s > (0.01 * d).max(1e-9);
                series.demand_usd.push(d);
                series.spill_usd.push(s);
                series
                    .remaining_pct
                    .push(if cap > 0.0 { 100.0 * avail / cap } else { 0.0 });
                series.dry.push(dry);
                if self.api_fallback_available {
                    res.api_fallback_usd += s;
                } else {
                    res.unmet_usd += s;
                }
            }
        }
        // The horizon ends: only use seen inside it counts.
        for c in cleared {
            if let Some(w) = window(&accounts[c.account], c.lane, c.sel) {
                res.events[c.event].usable_usd += c.usable(w.used_usd);
            }
        }
        res.dry_hours = self.counted_dry_hours(&providers);
        res.providers = providers;
        res
    }
}

/// Route one hour of demand for `key`; returns the spilled USD.
#[cfg(test)]
fn serve(accounts: &mut [SimAccount], key: &StreamKey, demand: f64) -> f64 {
    let lanes: Vec<Option<usize>> = accounts.iter().map(|a| a.lane_for(&key.scope)).collect();
    serve_with_lanes(accounts, key, demand, &lanes)
}

/// `serve` with `lane_of[i]` = `accounts[i].lane_for(&key.scope)`, worked
/// out beforehand. Only entries of accounts on `key`'s provider are read, so
/// the rest may be `None`.
fn serve_with_lanes(
    accounts: &mut [SimAccount],
    key: &StreamKey,
    demand: f64,
    lane_of: &[Option<usize>],
) -> f64 {
    if demand <= 0.0 {
        return 0.0;
    }
    let mut lanes: Vec<(usize, usize, DateTime<Utc>, f64)> = accounts
        .iter()
        .enumerate()
        .filter(|(_, a)| a.provider == key.provider && a.active)
        .filter_map(|(i, a)| {
            let li = lane_of[i]?;
            let avail = a.lane_avail(li);
            let lane = &a.lanes[li];
            let reset = lane
                .week
                .as_ref()
                .or(lane.five.as_ref())
                .map(|w| w.resets_at)
                .unwrap_or(DateTime::<Utc>::MAX_UTC);
            (avail > 0.0).then_some((i, li, reset, avail))
        })
        .collect();
    // Soonest weekly reset first (drain capacity that expires soonest), then most headroom.
    lanes.sort_by(|a, b| {
        a.2.cmp(&b.2)
            .then(b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal))
            .then(a.0.cmp(&b.0))
    });
    let mut remaining = demand;
    for (ai, li, _, _) in lanes {
        if remaining <= 0.0 {
            break;
        }
        let take = accounts[ai].lane_avail(li).min(remaining);
        if take > 0.0 {
            accounts[ai].consume(li, take);
            remaining -= take;
        }
    }
    remaining.max(0.0)
}

/// Build simulated accounts from config, live quota and calibration.
pub fn build_accounts(
    accounts: &[AccountConfig],
    quotas: &[AccountQuota],
    calibration: &Calibration,
    now: DateTime<Utc>,
) -> Vec<SimAccount> {
    accounts
        .iter()
        .map(|a| {
            let q = quotas.iter().find(|q| q.account_id == a.id);
            let cap7 = calibration.account_capacity(a, WindowKind::SevenDay);
            let cap5 = calibration.account_capacity(a, WindowKind::FiveHour);
            let active = a.enabled && q.is_none_or(|q| !q.needs_signin && !q.validation_required);
            let find = |kind: BucketKind, scope: Option<&str>| {
                q.and_then(|q| {
                    q.buckets
                        .iter()
                        .find(|b| b.key.kind == kind && b.key.scope.as_deref() == scope)
                })
            };
            let win = |b: Option<&QuotaBucket>, cap: f64, period: i64| match b {
                Some(b) => Window::from_bucket(b, cap, now, period),
                None => Window::fresh(cap, now, period),
            };
            let mut lanes = Vec::new();
            if a.provider == SubscriptionProvider::Antigravity {
                let mut families: Vec<String> = q
                    .map(|q| {
                        q.buckets
                            .iter()
                            .filter(|b| {
                                matches!(
                                    b.key.kind,
                                    BucketKind::FamilyFiveHour | BucketKind::FamilySevenDay
                                )
                            })
                            .filter_map(|b| b.key.scope.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                families.sort();
                families.dedup();
                if families.is_empty() {
                    families = ANTIGRAVITY_DEFAULT_FAMILIES
                        .iter()
                        .map(|s| s.to_string())
                        .collect();
                }
                for f in families {
                    lanes.push(Lane {
                        five: Some(win(find(BucketKind::FamilyFiveHour, Some(&f)), cap5, 5)),
                        week: Some(win(find(BucketKind::FamilySevenDay, Some(&f)), cap7, 168)),
                        scope: Some(f),
                        draws_base: false,
                    });
                }
            } else {
                lanes.push(Lane {
                    scope: None,
                    five: Some(win(find(BucketKind::FiveHour, None), cap5, 5)),
                    week: Some(win(find(BucketKind::SevenDay, None), cap7, 168)),
                    draws_base: false,
                });
                if let Some(q) = q {
                    for b in q
                        .buckets
                        .iter()
                        .filter(|b| b.key.kind == BucketKind::ScopedWeekly)
                    {
                        let cap = b.allowance_of_weekly.unwrap_or(1.0).clamp(0.0, 1.0) * cap7;
                        lanes.push(Lane {
                            scope: b.key.scope.clone(),
                            five: None,
                            week: Some(Window::from_bucket(b, cap, now, 168)),
                            draws_base: !b.independent,
                        });
                    }
                }
            }
            SimAccount {
                id: a.id.clone(),
                provider: a.provider,
                active,
                cap_7d_usd: cap7,
                cap_5h_usd: cap5,
                lanes,
            }
        })
        .collect()
}

/// Attach grants to simulated accounts (grants for unknown accounts are
/// dropped). Multi-use grants expand into consecutive slots.
pub fn attach_grants(accounts: &[SimAccount], grants: &[BankedGrant]) -> Vec<SimGrant> {
    let mut out = Vec::new();
    for g in grants {
        let Some(i) = accounts.iter().position(|a| a.id == g.account_id) else {
            continue;
        };
        for slot in 0..g.resets_left.clamp(1, MAX_SLOTS_PER_GRANT) {
            out.push(SimGrant {
                grant: g.clone(),
                account_index: i,
                slot,
            });
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::demand::StreamDemand;

    pub fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-07T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    pub fn flat_demand(streams: &[(StreamKey, f64)], hours: i64) -> DemandProfile {
        DemandProfile {
            start: t0(),
            horizon_hours: hours,
            streams: streams
                .iter()
                .map(|(k, r)| {
                    (
                        k.clone(),
                        StreamDemand {
                            rate_24h: *r,
                            rate_7d: *r,
                            base_usd_per_hour: *r,
                            hour_shape: vec![1.0; 24],
                            observed_usd_per_hour: 0.0,
                        },
                    )
                })
                .collect(),
        }
    }

    pub fn account(
        id: &str,
        provider: SubscriptionProvider,
        cap7: f64,
        used7: f64,
        reset7_h: i64,
    ) -> SimAccount {
        SimAccount {
            id: id.into(),
            provider,
            active: true,
            cap_7d_usd: cap7,
            cap_5h_usd: cap7,
            lanes: vec![Lane {
                scope: None,
                five: None,
                week: Some(Window {
                    cap_usd: cap7,
                    used_usd: used7,
                    resets_at: t0() + Duration::hours(reset7_h),
                    period_hours: 168,
                    eligible: true,
                }),
                draws_base: false,
            }],
        }
    }

    #[test]
    fn natural_reset_refills_and_spill_goes_to_api() {
        let p = SubscriptionProvider::ClaudeCode;
        let world = World {
            start: t0(),
            hours: 48,
            accounts: vec![account("a", p, 100.0, 90.0, 24)],
            grants: vec![],
            demand: flat_demand(&[(StreamKey::base(p), 2.0)], 48),
            api_fallback_available: true,
            dry_spill_threshold_usd: 0.0,
        };
        let r = world.simulate(&world.empty_schedule(), true);
        let s = &r.providers[&p];
        // 10 USD of headroom lasts 5 hours, then spill until the reset at hour 24
        assert_eq!(s.first_dry(), Some(5));
        assert_eq!(s.dry_hours(), 19);
        assert!((r.api_fallback_usd - 38.0).abs() < 1e-6);
        assert!(!s.dry[24], "natural reset refills the window");
        assert!(s.remaining_pct[24] > 95.0);
        assert_eq!(r.trace.as_ref().unwrap().len(), 48);

        let mut world2 = world.clone();
        world2.api_fallback_available = false;
        let r2 = world2.simulate(&world2.empty_schedule(), false);
        assert_eq!(r2.api_fallback_usd, 0.0);
        assert!((r2.unmet_usd - 38.0).abs() < 1e-6);
    }

    #[test]
    fn routing_drains_soonest_reset_first_and_five_hour_limits() {
        let p = SubscriptionProvider::Codex;
        let mut a = account("a", p, 100.0, 0.0, 100);
        let b = account("b", p, 100.0, 0.0, 10);
        a.lanes[0].five = Some(Window {
            cap_usd: 1.0,
            used_usd: 0.0,
            resets_at: t0() + Duration::hours(5),
            period_hours: 5,
            eligible: true,
        });
        let world = World {
            start: t0(),
            hours: 3,
            accounts: vec![a, b],
            grants: vec![],
            demand: flat_demand(&[(StreamKey::base(p), 3.0)], 3),
            api_fallback_available: true,
            dry_spill_threshold_usd: 0.0,
        };
        let r = world.simulate(&world.empty_schedule(), true);
        let tr = r.trace.unwrap();
        // after hour 0, b (resets sooner) took all 3
        assert_eq!(tr[1][1].lanes[0].week.as_ref().unwrap().used_usd, 3.0);
        assert_eq!(tr[1][0].lanes[0].week.as_ref().unwrap().used_usd, 0.0);
        assert_eq!(r.api_fallback_usd, 0.0);
    }

    #[test]
    fn anthropic_keeps_clock_openai_restarts_week() {
        let mk = |restarts: bool| BankedGrant {
            id: "g".into(),
            account_id: "a".into(),
            provider: if restarts {
                SubscriptionProvider::Codex
            } else {
                SubscriptionProvider::ClaudeCode
            },
            label: String::new(),
            scope: GrantScope::AllModels,
            clears: vec![GrantClears::SevenDay],
            gives_back_weekly: false,
            restarts_week: restarts,
            requires_limit: false,
            starts_at: None,
            expires_at: None,
            cooldown_until: None,
            usable_now: true,
            paused: false,
            unavailable_reason: None,
            resets_left: 1,
        };
        let now = t0();
        let mut acct = account("a", SubscriptionProvider::ClaudeCode, 100.0, 100.0, 24);
        let (ok, rec, forf, _) = apply_redemption(&mut acct, &mk(false), now, true);
        assert!(ok && rec == 100.0 && forf == 0.0);
        assert_eq!(
            acct.lanes[0].week.as_ref().unwrap().resets_at,
            now + Duration::hours(24)
        );

        let mut acct = account("a", SubscriptionProvider::Codex, 100.0, 100.0, 24);
        let (ok, rec, forf, _) = apply_redemption(&mut acct, &mk(true), now, true);
        assert!(ok && rec == 100.0);
        assert!((forf - 100.0 * (1.0 - 24.0 / 168.0)).abs() < 1e-6);
        assert_eq!(
            acct.lanes[0].week.as_ref().unwrap().resets_at,
            now + Duration::hours(168)
        );
    }

    #[test]
    fn usable_recovery_excludes_capacity_that_refills_anyway() {
        let p = SubscriptionProvider::ClaudeCode;
        let mut acct = account("a", p, 120.0, 84.0, 40);
        acct.lanes[0].five = Some(Window {
            cap_usd: 12.0,
            used_usd: 12.0,
            resets_at: t0() + Duration::hours(4),
            period_hours: 5,
            eligible: true,
        });
        let g = BankedGrant {
            id: "g".into(),
            account_id: "a".into(),
            provider: p,
            label: String::new(),
            scope: GrantScope::AllModels,
            clears: vec![GrantClears::FiveHour, GrantClears::SevenDay],
            gives_back_weekly: false,
            restarts_week: false,
            requires_limit: false,
            starts_at: None,
            expires_at: None,
            cooldown_until: None,
            usable_now: true,
            paused: false,
            unavailable_reason: None,
            resets_left: 1,
        };
        let mut world = World {
            start: t0(),
            hours: 72,
            accounts: vec![acct.clone()],
            grants: attach_grants(&[acct], &[g]),
            demand: flat_demand(&[(StreamKey::base(p), 0.6)], 72),
            api_fallback_available: true,
            dry_spill_threshold_usd: 1.0,
        };
        let e = world.simulate(&vec![Some(0)], false).events[0].clone();
        assert!((e.recovered_usd - 96.0).abs() < 1e-9, "{e:?}");
        // 4h of the 5h window at $0.6/h; the week's $36 headroom covers the
        // $24 used before its reset, so none of the cleared $84 is used.
        assert!((e.usable_usd - 2.4).abs() < 1e-9, "{e:?}");

        // Weekly drained: what demand uses before the reset counts, capped by
        // the cleared amount.
        world.accounts[0].lanes[0].week.as_mut().unwrap().used_usd = 120.0;
        let e = world.simulate(&vec![Some(0)], false).events[0].clone();
        assert!((e.usable_usd - (2.4 + 24.0)).abs() < 1e-9, "{e:?}");
    }

    #[test]
    fn requires_limit_and_scoped_give_back() {
        let p = SubscriptionProvider::ClaudeCode;
        let mut acct = account("a", p, 100.0, 50.0, 100);
        acct.lanes.push(Lane {
            scope: Some("fable".into()),
            five: None,
            week: Some(Window {
                cap_usd: 30.0,
                used_usd: 30.0,
                resets_at: t0() + Duration::hours(100),
                period_hours: 168,
                eligible: true,
            }),
            draws_base: true,
        });
        let mut g = BankedGrant {
            id: "s".into(),
            account_id: "a".into(),
            provider: p,
            label: String::new(),
            scope: GrantScope::Scoped("fable".into()),
            clears: vec![GrantClears::ScopedWeekly],
            gives_back_weekly: true,
            restarts_week: false,
            requires_limit: true,
            starts_at: None,
            expires_at: None,
            cooldown_until: None,
            usable_now: true,
            paused: false,
            unavailable_reason: None,
            resets_left: 1,
        };
        let (rec, at_limit) = recoverable(&acct, &g);
        assert!(at_limit);
        assert_eq!(rec, 60.0);
        let (ok, rec, _, _) = apply_redemption(&mut acct, &g, t0(), true);
        assert!(ok);
        assert_eq!(rec, 60.0);
        assert_eq!(acct.lanes[1].week.as_ref().unwrap().used_usd, 0.0);
        assert_eq!(acct.lanes[0].week.as_ref().unwrap().used_usd, 20.0);
        // now not at limit: a second requires_limit redemption is refused
        g.id = "s2".into();
        let (ok, ..) = apply_redemption(&mut acct, &g, t0(), true);
        assert!(!ok);
    }

    #[test]
    fn scoped_launch_grant_clears_shared_five_hour_and_only_its_model_week() {
        let p = SubscriptionProvider::ClaudeCode;
        let mut acct = account("a", p, 100.0, 50.0, 100);
        let win = |used: f64, period_hours: i64| Window {
            cap_usd: 30.0,
            used_usd: used,
            resets_at: t0() + Duration::hours(4),
            period_hours,
            eligible: true,
        };
        acct.lanes[0].five = Some(win(10.0, 5));
        for scope in ["opus", "fable"] {
            acct.lanes.push(Lane {
                scope: Some(scope.into()),
                five: None,
                week: Some(win(20.0, 168)),
                draws_base: true,
            });
        }
        let g = BankedGrant {
            id: "a:launch-2610-fable".into(),
            account_id: "a".into(),
            provider: p,
            label: "New model launch: one Fable reset".into(),
            scope: GrantScope::Scoped("fable".into()),
            clears: vec![GrantClears::FiveHour, GrantClears::ScopedWeekly],
            gives_back_weekly: true,
            restarts_week: false,
            requires_limit: false,
            starts_at: None,
            expires_at: None,
            cooldown_until: None,
            usable_now: true,
            paused: false,
            unavailable_reason: None,
            resets_left: 1,
        };
        assert_eq!(
            clear_targets(&acct, &g),
            vec![(0, WindowSel::Five), (2, WindowSel::Week)]
        );
        // 5h (10) + fable week (20) + fable share handed back to the base week (20).
        assert_eq!(recoverable(&acct, &g).0, 50.0);

        // Antigravity families keep their own 5h windows: no shared lane.
        let mut ag = acct.clone();
        ag.provider = SubscriptionProvider::Antigravity;
        assert!(!clear_targets(&ag, &g).contains(&(0, WindowSel::Five)));
    }

    #[test]
    fn antigravity_gemini_argon_demand_falls_back_to_the_gemini_lane() {
        let mut acct = account("ag", SubscriptionProvider::Antigravity, 100.0, 0.0, 100);
        acct.lanes.clear();
        for scope in ["claude_gpt", "gemini"] {
            acct.lanes.push(Lane {
                scope: Some(scope.into()),
                five: None,
                week: Some(Window::fresh(50.0, t0(), 168)),
                draws_base: false,
            });
        }
        assert_eq!(acct.lane_for(&Some("gemini_argon".into())), Some(1));
        assert_eq!(acct.lane_for(&Some("GEMINI_ARGON".into())), Some(1));
        assert_eq!(acct.lane_for(&Some("gemini".into())), Some(1));
        assert_eq!(acct.lane_for(&Some("other".into())), None);
        assert_eq!(acct.lane_for(&None), None);
        acct.lanes.push(Lane {
            scope: Some("gemini_argon".into()),
            five: None,
            week: Some(Window::fresh(50.0, t0(), 168)),
            draws_base: false,
        });
        assert_eq!(
            acct.lane_for(&Some("gemini_argon".into())),
            Some(2),
            "an exact lane wins"
        );
        // Only Antigravity falls back between families.
        let codex = account("cx", SubscriptionProvider::Codex, 100.0, 0.0, 100);
        assert_eq!(codex.lane_for(&Some("gemini_argon".into())), Some(0));
    }

    /// A Claude-shaped account: shared 5h + base week, plus `opus` and
    /// `fable` scoped weekly lanes that draw on the base week.
    fn scoped_lanes_account(p: SubscriptionProvider) -> SimAccount {
        let mut acct = account("a", p, 100.0, 50.0, 100);
        let win = |used: f64, period_hours: i64| Window {
            cap_usd: 30.0,
            used_usd: used,
            resets_at: t0() + Duration::hours(4),
            period_hours,
            eligible: true,
        };
        acct.lanes[0].five = Some(win(10.0, 5));
        for scope in ["opus", "fable"] {
            acct.lanes.push(Lane {
                scope: Some(scope.into()),
                five: None,
                week: Some(win(20.0, 168)),
                draws_base: true,
            });
        }
        acct
    }

    fn grant_of(
        p: SubscriptionProvider,
        scope: GrantScope,
        clears: Vec<GrantClears>,
    ) -> BankedGrant {
        BankedGrant {
            id: "a:g".into(),
            account_id: "a".into(),
            provider: p,
            label: "reset".into(),
            scope,
            clears,
            gives_back_weekly: false,
            restarts_week: false,
            requires_limit: true,
            starts_at: None,
            expires_at: None,
            cooldown_until: None,
            usable_now: true,
            paused: false,
            unavailable_reason: None,
            resets_left: 1,
        }
    }

    #[test]
    fn claude_scoped_grant_at_the_shared_five_hour_limit_meets_requires_limit() {
        let p = SubscriptionProvider::ClaudeCode;
        let mut acct = scoped_lanes_account(p);
        let g = grant_of(
            p,
            GrantScope::Scoped("fable".into()),
            vec![GrantClears::FiveHour, GrantClears::ScopedWeekly],
        );
        assert_eq!(
            clear_targets(&acct, &g),
            vec![(0, WindowSel::Five), (2, WindowSel::Week)]
        );
        assert!(!recoverable(&acct, &g).1, "nothing it clears is full yet");
        // The shared 5h window it clears is full: that is a limit it lifts.
        acct.lanes[0].five.as_mut().unwrap().used_usd = 30.0;
        assert!(recoverable(&acct, &g).1);
        // So is its own model's week.
        acct.lanes[0].five.as_mut().unwrap().used_usd = 10.0;
        acct.lanes[2].week.as_mut().unwrap().used_usd = 30.0;
        assert!(recoverable(&acct, &g).1);
        // Another model's full week is not.
        acct.lanes[2].week.as_mut().unwrap().used_usd = 20.0;
        acct.lanes[1].week.as_mut().unwrap().used_usd = 30.0;
        assert!(!recoverable(&acct, &g).1);
    }

    #[test]
    fn codex_and_muse_scoped_grants_leave_the_shared_five_hour_alone() {
        for p in [SubscriptionProvider::Codex, SubscriptionProvider::Muse] {
            let acct = scoped_lanes_account(p);
            let g = grant_of(
                p,
                GrantScope::Scoped("fable".into()),
                vec![GrantClears::FiveHour, GrantClears::ScopedWeekly],
            );
            let t = clear_targets(&acct, &g);
            assert!(!t.contains(&(0, WindowSel::Five)), "{p:?}: {t:?}");
            assert!(t.contains(&(2, WindowSel::Week)), "{p:?}: {t:?}");
        }
    }

    #[test]
    fn ambiguous_all_models_grant_does_not_claim_every_scoped_week() {
        let p = SubscriptionProvider::ClaudeCode;
        let acct = scoped_lanes_account(p);
        // Clears 5h and a scoped weekly window but not the base week: a
        // single-model grant whose model could not be inferred.
        let g = grant_of(
            p,
            GrantScope::AllModels,
            vec![GrantClears::FiveHour, GrantClears::ScopedWeekly],
        );
        assert_eq!(clear_targets(&acct, &g), vec![(0, WindowSel::Five)]);
        assert_eq!(recoverable(&acct, &g).0, 10.0, "only the shared 5h counts");

        // A true full reset still clears every window.
        let full = grant_of(
            p,
            GrantScope::AllModels,
            vec![
                GrantClears::FiveHour,
                GrantClears::SevenDay,
                GrantClears::ScopedWeekly,
            ],
        );
        assert_eq!(
            clear_targets(&acct, &full),
            vec![
                (0, WindowSel::Five),
                (0, WindowSel::Week),
                (1, WindowSel::Week),
                (2, WindowSel::Week)
            ]
        );
    }

    /// A Claude Code account: shared 5h (10 of 30 used) + base week (50 of
    /// 100 used), plus one scoped weekly lane per `scopes` entry (20 of 30
    /// used) drawing on the base week.
    fn claude_account_with_lanes(scopes: &[&str]) -> SimAccount {
        let mut acct = account("a", SubscriptionProvider::ClaudeCode, 100.0, 50.0, 100);
        let win = |used: f64, period_hours: i64| Window {
            cap_usd: 30.0,
            used_usd: used,
            resets_at: t0() + Duration::hours(100),
            period_hours,
            eligible: true,
        };
        acct.lanes[0].five = Some(win(10.0, 5));
        for scope in scopes {
            acct.lanes.push(Lane {
                scope: Some((*scope).into()),
                five: None,
                week: Some(win(20.0, 168)),
                draws_base: true,
            });
        }
        acct
    }

    fn scoped(s: &str) -> GrantScope {
        GrantScope::Scoped(s.into())
    }

    #[test]
    fn explicit_opus_grants_clear_the_omelette_lane_and_back() {
        let p = SubscriptionProvider::ClaudeCode;
        let clears = vec![GrantClears::FiveHour, GrantClears::ScopedWeekly];
        let omelette = claude_account_with_lanes(&["omelette"]);
        for s in [
            "opus",
            "OPUS",
            "omelette",
            "claude_opus_4.6",
            "anthropic/claude-opus-4-6[1m]",
        ] {
            let g = grant_of(p, scoped(s), clears.clone());
            assert_eq!(
                clear_targets(&omelette, &g),
                vec![(0, WindowSel::Five), (1, WindowSel::Week)],
                "{s:?}"
            );
        }
        // Only the scoped week when the grant leaves the 5h window alone.
        let g = grant_of(p, scoped("opus"), vec![GrantClears::ScopedWeekly]);
        assert_eq!(clear_targets(&omelette, &g), vec![(1, WindowSel::Week)]);

        let opus = claude_account_with_lanes(&["opus"]);
        let g = grant_of(p, scoped("omelette"), clears.clone());
        assert_eq!(
            clear_targets(&opus, &g),
            vec![(0, WindowSel::Five), (1, WindowSel::Week)]
        );
    }

    #[test]
    fn explicit_opus_grant_redeems_on_an_omelette_lane_account() {
        let p = SubscriptionProvider::ClaudeCode;
        let mut acct = account("a", p, 100.0, 50.0, 100);
        acct.lanes.push(Lane {
            scope: Some("omelette".into()),
            five: None,
            week: Some(Window {
                cap_usd: 30.0,
                used_usd: 30.0,
                resets_at: t0() + Duration::hours(100),
                period_hours: 168,
                eligible: true,
            }),
            draws_base: true,
        });
        for s in ["opus", "claude_opus_4.6"] {
            let mut g = grant_of(p, scoped(s), vec![GrantClears::ScopedWeekly]);
            g.gives_back_weekly = true;
            // The full omelette week is the limit it lifts; its 30 are also
            // handed back to the base week.
            assert_eq!(recoverable(&acct, &g), (60.0, true), "{s:?}");
            let mut a = acct.clone();
            let (ok, rec, _, note) = apply_redemption(&mut a, &g, t0(), true);
            assert!(ok, "{s:?}: {note}");
            assert_eq!(rec, 60.0, "{s:?}");
            assert_eq!(a.lanes[1].week.as_ref().unwrap().used_usd, 0.0, "{s:?}");
            assert_eq!(a.lanes[0].week.as_ref().unwrap().used_usd, 20.0, "{s:?}");

            // Opus demand, classified under either name, runs dry on the
            // full omelette lane until the grant is redeemed.
            for demand_scope in ["omelette", "opus"] {
                let key = StreamKey {
                    provider: p,
                    scope: Some(demand_scope.into()),
                };
                let world = World {
                    start: t0(),
                    hours: 24,
                    accounts: vec![acct.clone()],
                    grants: attach_grants(std::slice::from_ref(&acct), &[g.clone()]),
                    demand: flat_demand(&[(key, 1.0)], 24),
                    api_fallback_available: true,
                    dry_spill_threshold_usd: 0.0,
                };
                let idle = world.simulate(&world.empty_schedule(), false);
                assert!(
                    (idle.api_fallback_usd - 24.0).abs() < 1e-9,
                    "{s:?}/{demand_scope:?}: {idle:?}"
                );
                let r = world.simulate(&vec![Some(0)], false);
                assert!(r.events[0].applied, "{s:?}/{demand_scope:?}: {r:?}");
                assert_eq!(r.events[0].recovered_usd, 60.0, "{s:?}/{demand_scope:?}");
                assert_eq!(r.api_fallback_usd, 0.0, "{s:?}/{demand_scope:?}: {r:?}");
                assert!(
                    r.events[0].usable_usd > 0.0,
                    "{s:?}/{demand_scope:?}: {r:?}"
                );
            }
        }
    }

    #[test]
    fn versioned_lanes_clear_only_for_their_own_version() {
        let p = SubscriptionProvider::ClaudeCode;
        let acct = claude_account_with_lanes(&["claude_fable_5.1", "claude_fable_5.2", "omelette"]);
        let targets = |s: &str| {
            let g = grant_of(
                p,
                scoped(s),
                vec![GrantClears::FiveHour, GrantClears::ScopedWeekly],
            );
            clear_targets(&acct, &g)
        };
        let five = (0, WindowSel::Five);
        assert_eq!(
            targets("claude-fable-5-2"),
            vec![five, (2, WindowSel::Week)]
        );
        assert_eq!(targets("Fable 5.2"), vec![five, (2, WindowSel::Week)]);
        assert_eq!(
            targets("claude_fable_5.1"),
            vec![five, (1, WindowSel::Week)]
        );
        // An unversioned grant clears no versioned lane.
        assert_eq!(targets("fable"), vec![five]);
        assert_eq!(targets("opus"), vec![five, (3, WindowSel::Week)]);
        assert_eq!(targets("claude_fable_2.5"), vec![five]);
        // Degenerate scopes clear no scoped weekly lane.
        for s in ["", "claude", "[1m]"] {
            assert_eq!(targets(s), vec![five], "{s:?}");
        }
    }

    #[test]
    fn a_grant_naming_a_lane_exactly_always_clears_it() {
        let p = SubscriptionProvider::ClaudeCode;
        let names = ["claude_opus_4.6_(1m)", "fable 5 2", "Opus 4.6 1M"];
        let acct = claude_account_with_lanes(&names);
        for (i, name) in names.iter().enumerate() {
            for s in [name.to_string(), name.to_uppercase()] {
                let g = grant_of(
                    p,
                    scoped(&s),
                    vec![GrantClears::FiveHour, GrantClears::ScopedWeekly],
                );
                let t = clear_targets(&acct, &g);
                assert!(t.contains(&(0, WindowSel::Five)), "{s:?}: {t:?}");
                assert!(t.contains(&(i + 1, WindowSel::Week)), "{s:?}: {t:?}");
                assert!(recoverable(&acct, &g).0 >= 30.0, "{s:?}");
            }
        }
        // The context-size lane is not cleared by another version's grant.
        let g = grant_of(
            p,
            scoped("claude_opus_4.5_(1m)"),
            vec![GrantClears::ScopedWeekly],
        );
        assert!(!clear_targets(&acct, &g).contains(&(1, WindowSel::Week)));
    }

    #[test]
    fn give_back_is_capped_at_the_base_week_and_matches_apply_redemption() {
        let p = SubscriptionProvider::ClaudeCode;
        // Two lanes cover one Opus grant; the base week has only 25 used.
        let mut acct = claude_account_with_lanes(&["omelette", "opus"]);
        acct.lanes[0].week.as_mut().unwrap().used_usd = 25.0;
        let mut g = grant_of(p, scoped("opus"), vec![GrantClears::ScopedWeekly]);
        g.gives_back_weekly = true;
        g.requires_limit = false;
        assert_eq!(
            clear_targets(&acct, &g),
            vec![(1, WindowSel::Week), (2, WindowSel::Week)]
        );
        // 20 + 20 cleared, but only 25 can be handed back to the base week.
        assert_eq!(recoverable(&acct, &g).0, 65.0);
        let mut a = acct.clone();
        let (ok, rec, _, note) = apply_redemption(&mut a, &g, t0(), true);
        assert!(ok, "{note}");
        assert_eq!(rec, 65.0);
        assert_eq!(a.lanes[0].week.as_ref().unwrap().used_usd, 0.0);

        // A grant that also clears the base week hands nothing back on top.
        let mut full = grant_of(
            p,
            GrantScope::AllModels,
            vec![
                GrantClears::FiveHour,
                GrantClears::SevenDay,
                GrantClears::ScopedWeekly,
            ],
        );
        full.gives_back_weekly = true;
        full.requires_limit = false;
        // 5h 10 + base week 25 + two scoped weeks of 20.
        assert_eq!(recoverable(&acct, &full).0, 75.0);
        let mut a = acct.clone();
        let (ok, rec, _, note) = apply_redemption(&mut a, &full, t0(), true);
        assert!(ok, "{note}");
        assert_eq!(rec, 75.0);

        // One covering lane with plenty of base-week use: the full give-back.
        let mut one = claude_account_with_lanes(&["omelette"]);
        one.lanes[0].week.as_mut().unwrap().used_usd = 50.0;
        assert_eq!(recoverable(&one, &g).0, 40.0);
        let (_, rec, _, _) = apply_redemption(&mut one, &g, t0(), true);
        assert_eq!(rec, 40.0);
    }

    #[test]
    fn antigravity_grants_keep_exact_family_boundaries() {
        let p = SubscriptionProvider::Antigravity;
        let mut acct = account("a", p, 100.0, 0.0, 100);
        acct.lanes.clear();
        for scope in ["gemini", "claude_gpt"] {
            acct.lanes.push(Lane {
                scope: Some(scope.into()),
                five: None,
                week: Some(Window {
                    cap_usd: 50.0,
                    used_usd: 50.0,
                    resets_at: t0() + Duration::hours(100),
                    period_hours: 168,
                    eligible: true,
                }),
                draws_base: false,
            });
        }
        let clears = vec![GrantClears::SevenDay, GrantClears::ScopedWeekly];
        let g = grant_of(p, scoped("gemini_argon"), clears.clone());
        assert!(clear_targets(&acct, &g).is_empty());
        assert_eq!(recoverable(&acct, &g), (0.0, false));
        let g = grant_of(p, scoped("GEMINI"), clears);
        assert_eq!(clear_targets(&acct, &g), vec![(0, WindowSel::Week)]);
    }

    #[test]
    fn lane_for_matches_codenames_and_canonical_scopes() {
        let omelette = claude_account_with_lanes(&["omelette"]);
        assert_eq!(omelette.lane_for(&Some("opus".into())), Some(1));
        assert_eq!(omelette.lane_for(&Some("claude_opus_4.6".into())), Some(1));
        assert_eq!(omelette.lane_for(&Some("fable".into())), Some(0));
        assert_eq!(omelette.lane_for(&None), Some(0));

        let opus = claude_account_with_lanes(&["opus"]);
        assert_eq!(opus.lane_for(&Some("omelette".into())), Some(1));

        // An exact lane wins over one that only covers the scope.
        let both = claude_account_with_lanes(&["omelette", "opus"]);
        assert_eq!(both.lane_for(&Some("opus".into())), Some(2));
        assert_eq!(both.lane_for(&Some("OMELETTE".into())), Some(1));

        // A versioned lane serves only its own version.
        let fable = claude_account_with_lanes(&["claude_fable_5.2"]);
        assert_eq!(fable.lane_for(&Some("claude-fable-5-2".into())), Some(1));
        assert_eq!(fable.lane_for(&Some("claude_fable_5.1".into())), Some(0));
        assert_eq!(fable.lane_for(&Some("fable".into())), Some(0));

        // A mixed fleet: demand classified as `omelette` reaches the `opus`
        // lane of an account that names it that way.
        let key = StreamKey {
            provider: SubscriptionProvider::ClaudeCode,
            scope: Some("omelette".into()),
        };
        let mut a = claude_account_with_lanes(&["omelette"]);
        a.lanes[1].week.as_mut().unwrap().used_usd = 30.0;
        let b = claude_account_with_lanes(&["opus"]);
        let mut accounts = vec![a, b];
        assert_eq!(serve(&mut accounts, &key, 5.0), 0.0);
        assert_eq!(accounts[1].lanes[1].week.as_ref().unwrap().used_usd, 25.0);
        assert_eq!(accounts[1].lanes[0].week.as_ref().unwrap().used_usd, 55.0);
    }

    #[test]
    fn context_size_lanes_match_their_own_version_and_size() {
        // `limits[]` display names become `_`-joined lanes, so the context
        // size follows the version with only a `_`.
        let acct = claude_account_with_lanes(&["claude_opus_4.6_1m"]);
        for s in [
            "claude_opus_4.6_1m",
            "Claude Opus 4.6 1M",
            "claude_opus_4.6_(1m)",
            "claude-opus-4-6-1m",
        ] {
            assert_eq!(acct.lane_for(&Some(s.into())), Some(1), "{s:?}");
        }
        for s in [
            "claude_opus_4.5_1m",
            "claude_opus_4.6_2m",
            "claude_opus_4.6.1",
            "Claude Opus 4.6 1.5M",
        ] {
            assert_eq!(acct.lane_for(&Some(s.into())), Some(0), "{s:?}");
        }

        let p = SubscriptionProvider::ClaudeCode;
        let clears = vec![GrantClears::FiveHour, GrantClears::ScopedWeekly];
        for s in ["Claude Opus 4.6 1M", "claude_opus_4.6_(1m)"] {
            let g = grant_of(p, scoped(s), clears.clone());
            assert_eq!(
                clear_targets(&acct, &g),
                vec![(0, WindowSel::Five), (1, WindowSel::Week)],
                "{s:?}"
            );
        }
        for s in ["claude_opus_4.5_1m", "claude_opus_4.6_2m"] {
            let g = grant_of(p, scoped(s), clears.clone());
            // A Claude Code scoped grant still clears the shared 5h window,
            // but not a lane of another version or size.
            assert_eq!(
                clear_targets(&acct, &g),
                vec![(0, WindowSel::Five)],
                "{s:?}"
            );
        }
    }

    #[test]
    fn multi_provider_simulation_serves_each_stream_from_its_own_provider() {
        let cc = SubscriptionProvider::ClaudeCode;
        let cx = SubscriptionProvider::Codex;
        let opus_key = StreamKey {
            provider: cc,
            scope: Some("Claude Opus 4.6 1M".into()),
        };
        let world = World {
            start: t0(),
            hours: 3,
            accounts: vec![
                account("x", cx, 100.0, 0.0, 100),
                claude_account_with_lanes(&["claude_opus_4.6_1m"]),
            ],
            grants: vec![],
            demand: flat_demand(&[(opus_key, 1.0), (StreamKey::base(cx), 2.0)], 3),
            api_fallback_available: true,
            dry_spill_threshold_usd: 0.0,
        };
        let r = world.simulate(&world.empty_schedule(), true);
        assert_eq!(r.api_fallback_usd, 0.0);
        // State at the start of hour 2, after two hours served.
        let at2 = &r.trace.unwrap()[2];
        // The Codex account served only Codex demand (2 per hour).
        assert_eq!(at2[0].lanes[0].week.as_ref().unwrap().used_usd, 4.0);
        // The Opus 4.6 1M demand drew on its lane (20 used + 2) and the base
        // week it draws on (50 used + 2).
        assert_eq!(at2[1].lanes[1].week.as_ref().unwrap().used_usd, 22.0);
        assert_eq!(at2[1].lanes[0].week.as_ref().unwrap().used_usd, 52.0);
    }
}
