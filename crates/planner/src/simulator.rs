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
use std::collections::{BTreeMap, BTreeSet};

use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{BankedGrant, GrantClears, GrantScope};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{
    ANTIGRAVITY_CLAUDE_GPT, ANTIGRAVITY_GEMINI, ANTIGRAVITY_GEMINI_ARGON, AccountQuota, BucketKind,
    QuotaBucket, is_workspace_plan_tier, scoped_weekly_matches_scope,
};
use pill_router_core::routing::RoutingPriority;

use crate::calibration::{Calibration, WindowKind};
use crate::demand::{DemandProfile, StreamKey};
use crate::jit::{self, JitPolicy, JitRedemption};

/// A window counts as "at limit" for `requires_limit` grants at this utilization.
pub const LIMIT_FRAC: f64 = 0.95;
/// A window counts as dry at this utilization.
pub const DRY_FRAC: f64 = 0.99;
/// A plan metered by the month (Grok) refills every 30 days.
pub const MONTH_HOURS: i64 = 30 * 24;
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

    /// Whether this long window is a month, not a week.
    pub fn is_month(&self) -> bool {
        self.period_hours == MONTH_HOURS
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
    /// The long window: a week, or a month on a plan metered by the month
    /// ([`Window::is_month`]).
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
    /// End of an account-wide lock: the router sends it nothing until then,
    /// whatever its windows read. Redeeming a reset that recovers capacity
    /// lifts it.
    #[serde(default)]
    pub lock_until: Option<DateTime<Utc>>,
    /// Set to rest by its operator: inactive (serves nothing, never
    /// redeems), told apart from disabled or needing sign-in for reasons.
    #[serde(default)]
    pub resting: bool,
    /// Its plan includes none of the models its provider is asked for:
    /// inactive (serves nothing, never redeems), told apart from disabled or
    /// needing sign-in for reasons.
    #[serde(default)]
    pub plan_excluded: bool,
}

impl SimAccount {
    pub fn base_lane(&self) -> Option<usize> {
        self.lanes.iter().position(|l| l.scope.is_none())
    }

    pub(crate) fn lane_for(&self, scope: &Option<String>) -> Option<usize> {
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
        if lane.draws_base
            && let Some(b) = self.base_lane().filter(|b| *b != idx)
        {
            a = a.min(self.lanes[b].own_avail());
        }
        a
    }

    #[cfg(test)]
    fn consume(&mut self, idx: usize, x: f64) {
        self.lanes[idx].consume(x);
        if self.lanes[idx].draws_base
            && let Some(b) = self.base_lane().filter(|b| *b != idx)
        {
            self.lanes[b].consume(x);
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
            // and Codex / Muse / Grok scoped grants are not known to touch it. A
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
    recoverable_for_targets(acct, &clear_targets(acct, grant))
}

/// `recoverable` for the windows `targets` (`clear_targets(acct, grant)`,
/// which only depends on the account's lane names and shapes, so a caller
/// can work it out once and reuse it across hours).
///
/// Counts exactly what `apply_redemption` recovers: each cleared window's
/// used capacity. A `gives_back_weekly` grant also hands its cleared scoped
/// use back to the base week (and 5h) window, but that is the same capacity
/// seen from the other lane (one scoped request draws on both), so it is
/// never counted a second time: see [`giveback_weekly_usd`].
pub(crate) fn recoverable_for_targets(
    acct: &SimAccount,
    targets: &[(usize, WindowSel)],
) -> (f64, bool) {
    let mut usd = 0.0;
    let mut at_limit = false;
    for &(lane, sel) in targets {
        let Some(w) = window(acct, lane, sel) else {
            continue;
        };
        at_limit |= w.used_frac() >= LIMIT_FRAC;
        usd += w.used_usd.min(w.cap_usd).max(0.0);
    }
    (usd, at_limit)
}

/// Scoped weekly use a `gives_back_weekly` grant clears from lanes that draw
/// on the base lane: what it hands back to the base lane's windows.
fn giveback_scoped_week_usd(
    acct: &SimAccount,
    grant: &BankedGrant,
    targets: &[(usize, WindowSel)],
    base_sel: WindowSel,
) -> f64 {
    if !grant.gives_back_weekly {
        return 0.0;
    }
    let Some(base) = acct.base_lane() else {
        return 0.0;
    };
    // A grant that clears the base week (or the base window itself) hands
    // nothing back to it.
    if targets.contains(&(base, WindowSel::Week)) || targets.contains(&(base, base_sel)) {
        return 0.0;
    }
    let Some(base_used) = window(acct, base, base_sel).map(|w| w.used_usd.max(0.0)) else {
        return 0.0;
    };
    let cleared: f64 = targets
        .iter()
        .filter(|(l, s)| *s == WindowSel::Week && *l != base && acct.lanes[*l].draws_base)
        .filter_map(|(l, _)| acct.lanes[*l].week.as_ref())
        .map(|w| w.used_usd.min(w.cap_usd).max(0.0))
        .sum();
    cleared.min(base_used)
}

/// Base weekly capacity a `gives_back_weekly` grant hands back by clearing
/// scoped weeks that draw on it (capped at the base week's use). Zero when
/// the grant clears the base week itself.
pub fn giveback_weekly_usd(
    acct: &SimAccount,
    grant: &BankedGrant,
    targets: &[(usize, WindowSel)],
) -> f64 {
    giveback_scoped_week_usd(acct, grant, targets, WindowSel::Week)
}

/// Shared 5h capacity a `gives_back_weekly` grant claws back from the base
/// lane's 5h window by clearing scoped weeks that draw on it (capped at the
/// 5h window's use). Zero when the grant clears that 5h window or the base
/// week itself.
pub fn giveback_five_usd(
    acct: &SimAccount,
    grant: &BankedGrant,
    targets: &[(usize, WindowSel)],
) -> f64 {
    giveback_scoped_week_usd(acct, grant, targets, WindowSel::Five)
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
    /// Base weekly capacity handed back by a `gives_back_weekly` grant (the
    /// cleared scoped use, seen from the base week). Already part of
    /// `recovered_usd`, never on top of it.
    #[serde(default)]
    pub weekly_giveback_usd: f64,
    /// Part of `usable_usd` used from cleared weekly windows only (a 5h
    /// window cleared alongside refills every few hours on its own). What a
    /// weekly-sized grant is netted against.
    #[serde(default)]
    pub weekly_usable_usd: f64,
    /// OpenAI semantics: share of the upcoming natural weekly refill pushed out.
    pub forfeited_usd: f64,
    pub note: String,
}

/// What applying one redemption did to an account.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RedemptionOutcome {
    pub applied: bool,
    pub recovered_usd: f64,
    pub forfeited_usd: f64,
    /// See [`RedemptionEvent::weekly_giveback_usd`].
    pub weekly_giveback_usd: f64,
    pub note: String,
}

impl RedemptionOutcome {
    fn refused(note: &str) -> Self {
        Self {
            note: note.into(),
            ..Self::default()
        }
    }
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
    /// Give-back group this window belongs to, and whether it is the base
    /// week (else a scoped week that draws on it).
    group: Option<(usize, bool)>,
}

impl ClearedWindow {
    /// Cleared capacity that demand consumed, given the window's `used_usd`
    /// when it refills, is cleared again, or the horizon ends.
    fn usable(&self, used_now: f64) -> f64 {
        ((used_now - self.used_after) - self.headroom).clamp(0.0, self.cleared)
    }
}

/// The base week a `gives_back_weekly` redemption handed back to and the
/// scoped weeks it cleared that draw on it. One scoped request draws on both,
/// so their use is the same capacity seen twice: the group credits the larger
/// of the two sides, capped at the scoped capacity cleared.
struct GiveBackGroup {
    event: usize,
    base_usable: f64,
    scoped_usable: f64,
    cap: f64,
    credited: f64,
}

/// Record the use `c` saw (its window now at `used_now`) on its event.
fn close_cleared(
    c: &ClearedWindow,
    used_now: f64,
    events: &mut [RedemptionEvent],
    groups: &mut [GiveBackGroup],
) {
    let usable = c.usable(used_now);
    let weekly = c.sel == WindowSel::Week;
    match c.group {
        None => {
            events[c.event].usable_usd += usable;
            if weekly {
                events[c.event].weekly_usable_usd += usable;
            }
        }
        Some((gi, is_base)) => {
            let g = &mut groups[gi];
            if is_base {
                g.base_usable += usable;
            } else {
                g.scoped_usable += usable;
            }
            let total = g.base_usable.max(g.scoped_usable).min(g.cap);
            let add = (total - g.credited).max(0.0);
            g.credited += add;
            events[g.event].usable_usd += add;
            if weekly {
                events[g.event].weekly_usable_usd += add;
            }
        }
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

/// Apply `grant` to `acct` at `t` (not applied when the provider would
/// refuse: not redeemable or `requires_limit` unmet).
///
/// A `gives_back_weekly` grant that clears a scoped week drawing on the base
/// lane also takes that use off the base week and, unless it clears the
/// shared 5h window itself, off the base 5h window: the provider refunds the
/// scoped model's share of both. That refund is the cleared scoped capacity
/// seen from the base lane, so `recovered_usd` counts it once.
pub fn apply_redemption(
    acct: &mut SimAccount,
    grant: &BankedGrant,
    t: DateTime<Utc>,
    first_hour: bool,
) -> RedemptionOutcome {
    if !acct.active {
        return RedemptionOutcome::refused("account inactive");
    }
    if !grant.redeemable_at(t) || (first_hour && !grant.usable_now) {
        return RedemptionOutcome::refused("grant not redeemable at this time");
    }
    let targets = clear_targets(acct, grant);
    let (_, at_limit) = recoverable_for_targets(acct, &targets);
    if grant.requires_limit && !at_limit {
        return RedemptionOutcome::refused("account not at limit yet");
    }
    let base = acct.base_lane();
    let give_back_week =
        grant.gives_back_weekly && base.is_some_and(|b| !targets.contains(&(b, WindowSel::Week)));
    let give_back_five =
        give_back_week && base.is_some_and(|b| !targets.contains(&(b, WindowSel::Five)));
    // A locked account's reading is stale: the lock says some window is
    // out, so a base window a give-back reaches is taken as full first (once)
    // and only gets what the grant hands back, never the headroom its last
    // reading showed.
    let locked = acct.lock_until.is_some();
    let (mut clamp_week, mut clamp_five) = (locked, locked);
    let mut out = RedemptionOutcome {
        applied: true,
        ..RedemptionOutcome::default()
    };
    for &(lane, sel) in &targets {
        let draws_base = acct.lanes[lane].draws_base;
        let w = match sel {
            WindowSel::Five => acct.lanes[lane].five.as_mut(),
            WindowSel::Week => acct.lanes[lane].week.as_mut(),
        };
        let Some(w) = w else { continue };
        let cleared = w.used_usd.min(w.cap_usd).max(0.0);
        out.recovered_usd += cleared;
        w.used_usd = 0.0;
        if sel == WindowSel::Week && grant.restarts_week {
            let week = Duration::hours(w.period_hours.max(1));
            let ahead = (w.resets_at - t).num_minutes().max(0) as f64 / week.num_minutes() as f64;
            out.forfeited_usd += w.cap_usd * (1.0 - ahead.clamp(0.0, 1.0));
            w.resets_at = t + week;
        }
        if sel != WindowSel::Week || !draws_base {
            continue;
        }
        let Some(b) = base.filter(|b| *b != lane) else {
            continue;
        };
        if give_back_week && let Some(bw) = acct.lanes[b].week.as_mut() {
            if std::mem::take(&mut clamp_week) {
                bw.used_usd = bw.used_usd.max(bw.cap_usd);
            }
            let back = cleared.min(bw.used_usd.max(0.0));
            bw.used_usd -= back;
            out.weekly_giveback_usd += back;
        }
        // An upper bound: the whole cleared scoped share comes off the shared
        // 5h window (capped at its use) when `clears` leaves that window out.
        // The live Anthropic Fable grant clears `five_hour` itself, so this
        // only shapes grants that do not.
        if give_back_five && let Some(bf) = acct.lanes[b].five.as_mut() {
            if std::mem::take(&mut clamp_five) {
                bf.used_usd = bf.used_usd.max(bf.cap_usd);
            }
            bf.used_usd -= cleared.min(bf.used_usd.max(0.0));
        }
    }
    // A reset that recovers capacity on the base lane (cleared, or handed
    // back to it) lifts the account's rate-limit lock. A scoped grant that
    // never touches the base lane leaves an account-wide lock in place.
    let touches_base = base.is_none()
        || targets.iter().any(|&(l, _)| Some(l) == base)
        || out.weekly_giveback_usd > 0.0;
    if out.recovered_usd > 0.0 && touches_base {
        acct.lock_until = None;
    }
    out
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
    /// Per demand stream, when traced (or asked for): hourly demand and
    /// spill (USD).
    #[serde(skip)]
    pub stream_series: BTreeMap<StreamKey, StreamSeries>,
}

/// One demand stream's hourly demand and spill (USD) in a traced simulation.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StreamSeries {
    pub demand_usd: Vec<f64>,
    pub spill_usd: Vec<f64>,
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
    /// Default for providers missing from `api_fallback_by_provider`.
    pub api_fallback_available: bool,
    /// Per provider: whether its spill lands on a paid API tier (else it is
    /// unmet work).
    pub api_fallback_by_provider: BTreeMap<SubscriptionProvider, bool>,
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

    /// Whether `provider`'s spill lands on a paid API tier.
    pub fn has_api_fallback(&self, provider: SubscriptionProvider) -> bool {
        self.api_fallback_by_provider
            .get(&provider)
            .copied()
            .unwrap_or(self.api_fallback_available)
    }

    /// Per hour, whether some provider without a paid fallback is dry: work
    /// that really stops.
    pub fn no_fallback_dry_flags(
        &self,
        providers: &BTreeMap<SubscriptionProvider, ProviderSeries>,
    ) -> Vec<bool> {
        (0..self.hours)
            .map(|h| {
                providers.iter().any(|(p, s)| {
                    !self.has_api_fallback(*p) && s.dry.get(h).copied().unwrap_or(false)
                })
            })
            .collect()
    }

    /// Count of [`Self::no_fallback_dry_flags`].
    pub fn no_fallback_dry_hours(
        &self,
        providers: &BTreeMap<SubscriptionProvider, ProviderSeries>,
    ) -> usize {
        self.no_fallback_dry_flags(providers)
            .into_iter()
            .filter(|d| *d)
            .count()
    }

    /// Hours in which some provider was dry *and* the loss is real: either no
    /// paid fallback exists, or that provider's spill over the day (24h block
    /// from the simulation start) exceeds `dry_spill_threshold_usd`.
    fn counted_dry_hours(
        &self,
        providers: &BTreeMap<SubscriptionProvider, ProviderSeries>,
    ) -> usize {
        self.counted_dry_flags(providers)
            .into_iter()
            .filter(|d| *d)
            .count()
    }

    /// Per hour, whether it is one of [`Self::counted_dry_hours`].
    pub(crate) fn counted_dry_flags(
        &self,
        providers: &BTreeMap<SubscriptionProvider, ProviderSeries>,
    ) -> Vec<bool> {
        // Each provider's spill per 24h block, summed once (in hour order,
        // as per hour).
        let days = self.hours.div_ceil(24);
        let day_spill: Vec<Vec<f64>> = providers
            .values()
            .map(|s| {
                (0..days)
                    .map(|day| s.spill_usd.iter().skip(day * 24).take(24).sum())
                    .collect()
            })
            .collect();
        let fallback: Vec<bool> = providers
            .keys()
            .map(|p| self.has_api_fallback(*p))
            .collect();
        (0..self.hours)
            .map(|h| {
                providers.values().enumerate().any(|(pi, s)| {
                    if !s.dry.get(h).copied().unwrap_or(false) {
                        return false;
                    }
                    if !fallback[pi] {
                        return true;
                    }
                    day_spill[pi][h / 24] > self.dry_spill_threshold_usd
                })
            })
            .collect()
    }

    pub fn simulate(&self, schedule: &Schedule, trace: bool) -> SimResult {
        self.simulate_with(schedule, trace, trace)
    }

    /// [`World::simulate`], recording each demand stream's hourly demand and
    /// spill ([`SimResult::stream_series`]) when `streams` is set, traced or
    /// not.
    pub(crate) fn simulate_with(
        &self,
        schedule: &Schedule,
        trace: bool,
        streams: bool,
    ) -> SimResult {
        self.simulate_mode(
            schedule,
            SimMode {
                full_trace: trace,
                account_trace: None,
                streams,
                remaining: true,
                jit: None,
            },
        )
        .0
    }

    /// The just-in-time policy run over the horizon from the live state: at
    /// every hour a pool runs out, it redeems one grant at a time (see
    /// [`crate::jit`]) until the pool can serve the hour again. Returns the
    /// simulation (traced when `trace`) and the redemptions it made.
    pub fn simulate_jit(&self, policy: &JitPolicy, trace: bool) -> (SimResult, Vec<JitRedemption>) {
        let (res, _, jit) = self.simulate_core(
            &self.empty_schedule(),
            SimMode {
                full_trace: trace,
                account_trace: None,
                streams: trace,
                remaining: true,
                jit: Some(policy),
            },
        );
        (res, jit)
    }

    fn simulate_mode(&self, schedule: &Schedule, mode: SimMode) -> (SimResult, Vec<SimAccount>) {
        let (res, account_trace, _) = self.simulate_core(schedule, mode);
        (res, account_trace)
    }

    fn simulate_core(
        &self,
        schedule: &Schedule,
        mode: SimMode,
    ) -> (SimResult, Vec<SimAccount>, Vec<JitRedemption>) {
        let trace = mode.full_trace;
        let mut jit_used: Vec<Option<usize>> = vec![None; self.grants.len()];
        let mut jit_out: Vec<JitRedemption> = Vec::new();
        let streams = mode.streams;
        let mut account_trace = Vec::new();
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
            stream_series: BTreeMap::new(),
        };
        let mut cleared: Vec<ClearedWindow> = Vec::new();
        let mut groups: Vec<GiveBackGroup> = Vec::new();
        // Lane names never change during a simulation (redemptions, use and
        // rolls only move window numbers), so each stream's lane on each
        // account of its provider is worked out once, not every hour, and so
        // is each account's base lane.
        let stream_lanes: Vec<Vec<(usize, usize)>> = self
            .demand
            .streams
            .keys()
            .map(|key| {
                accounts
                    .iter()
                    .enumerate()
                    .filter(|(_, a)| a.provider == key.provider)
                    .filter_map(|(i, a)| a.lane_for(&key.scope).map(|li| (i, li)))
                    .collect()
            })
            .collect();
        let base_of: Vec<Option<usize>> = accounts.iter().map(SimAccount::base_lane).collect();
        // Providers in `providers` order; each stream's index into them.
        let provider_order: Vec<SubscriptionProvider> = providers.keys().copied().collect();
        let stream_provider: Vec<usize> = self
            .demand
            .streams
            .keys()
            .map(|k| {
                provider_order
                    .iter()
                    .position(|p| *p == k.provider)
                    .unwrap_or(0)
            })
            .collect();
        let fallback: Vec<bool> = provider_order
            .iter()
            .map(|p| self.has_api_fallback(*p))
            .collect();
        let mut serve_buf: Vec<ServeLane> = Vec::new();
        let mut demand_by_p = vec![0.0f64; provider_order.len()];
        let mut spill_by_p = vec![0.0f64; provider_order.len()];
        for h in 0..self.hours {
            let t = self.t(h);
            // Locks that ended by now no longer hold their account back.
            for a in &mut accounts {
                if a.lock_until.is_some_and(|u| t >= u) {
                    a.lock_until = None;
                }
            }
            // A cleared window that refills now has had all the use it gets.
            cleared.retain(|c| match window(&accounts[c.account], c.lane, c.sel) {
                Some(w) if w.period_hours > 0 && t >= w.resets_at => {
                    close_cleared(c, w.used_usd, &mut res.events, &mut groups);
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
            if let Some(ai) = mode.account_trace {
                account_trace.push(accounts[ai].clone());
            }
            if let Some(gis) = by_hour.get(&h) {
                for gi in gis {
                    redeem_and_track(
                        &self.grants[*gi],
                        *gi,
                        h,
                        t,
                        &mut accounts,
                        &mut res.events,
                        &mut cleared,
                        &mut groups,
                    );
                }
            }
            if let Some(jit) = mode.jit {
                self.jit_hour(
                    jit,
                    h,
                    t,
                    &stream_lanes,
                    &mut accounts,
                    &mut res.events,
                    &mut cleared,
                    &mut groups,
                    &mut jit_used,
                    &mut jit_out,
                );
            }
            demand_by_p.fill(0.0);
            spill_by_p.fill(0.0);
            for (si, ((key, stream), lanes)) in
                self.demand.streams.iter().zip(&stream_lanes).enumerate()
            {
                let d = stream.at(t);
                let pi = stream_provider[si];
                demand_by_p[pi] += d;
                let spill = serve_fast(&mut accounts, lanes, &base_of, d, &mut serve_buf);
                spill_by_p[pi] += spill;
                if streams {
                    let s = res.stream_series.entry(key.clone()).or_default();
                    s.demand_usd.push(d);
                    s.spill_usd.push(spill);
                }
            }
            for (pi, (p, series)) in providers.iter_mut().enumerate() {
                let d = demand_by_p[pi];
                let s = spill_by_p[pi];
                let dry = d > 1e-9 && s > (0.01 * d).max(1e-9);
                series.demand_usd.push(d);
                series.spill_usd.push(s);
                if mode.remaining {
                    let (cap, avail) = accounts
                        .iter()
                        .filter(|a| a.provider == *p && a.active)
                        .flat_map(|a| a.primary_weeks())
                        .fold((0.0, 0.0), |(c, v), w| (c + w.cap_usd, v + w.avail()));
                    series
                        .remaining_pct
                        .push(if cap > 0.0 { 100.0 * avail / cap } else { 0.0 });
                }
                series.dry.push(dry);
                if fallback[pi] {
                    res.api_fallback_usd += s;
                } else {
                    res.unmet_usd += s;
                }
            }
        }
        // The horizon ends: only use seen inside it counts.
        for c in &cleared {
            if let Some(w) = window(&accounts[c.account], c.lane, c.sel) {
                close_cleared(c, w.used_usd, &mut res.events, &mut groups);
            }
        }
        res.dry_hours = self.counted_dry_hours(&providers);
        res.providers = providers;
        (res, account_trace, jit_out)
    }

    /// What the executor would send right now if no pool were held, with the
    /// accounts as they are at `start`.
    pub(crate) fn due_without_holds(
        &self,
        policy: &JitPolicy,
        start: &[SimAccount],
    ) -> Vec<JitRedemption> {
        let policy = JitPolicy {
            held: BTreeSet::new(),
            ..policy.clone()
        };
        let pools = self.demand.streams.keys();
        let lanes: Vec<_> = pools.map(|key| jit::pool_lanes(start, key)).collect();
        let mut out = Vec::new();
        self.jit_hour(
            &policy,
            0,
            self.t(0),
            &lanes,
            &mut start.to_vec(),
            &mut Vec::new(),
            &mut Vec::new(),
            &mut Vec::new(),
            &mut vec![None; self.grants.len()],
            &mut out,
        );
        out.retain(|r| r.due);
        out
    }

    /// Hour `h` (`t`) of a just-in-time run: every pool (demand stream, in
    /// order) that cannot serve the hour gets one grant at a time, picked by
    /// [`jit::pick`], until it can or no grant is left that would help.
    ///
    /// Hour 0 first takes what the executor sends right now
    /// ([`JitRedemption::due`]): one round over the pools that are out (or
    /// within the lead time) and not held, each judged by the accounts as
    /// they are plus only the resets of this round before it. A best pick that
    /// is only suggested takes nothing: nobody knows whether it is ever used.
    #[allow(clippy::too_many_arguments)]
    fn jit_hour(
        &self,
        policy: &JitPolicy,
        h: usize,
        t: DateTime<Utc>,
        stream_lanes: &[Vec<(usize, usize)>],
        accounts: &mut [SimAccount],
        events: &mut Vec<RedemptionEvent>,
        cleared: &mut Vec<ClearedWindow>,
        groups: &mut Vec<GiveBackGroup>,
        used: &mut [Option<usize>],
        out: &mut Vec<JitRedemption>,
    ) {
        let mut order = 0;
        let rounds: &[bool] = if h == 0 { &[true, false] } else { &[false] };
        // What an automatic pick of hour 0 counts on: the accounts, and the
        // grants spent, without any reset of this hour (`before`), and without
        // the suggested ones (`unasked`).
        let copy = |accounts: &[SimAccount], used: &[Option<usize>]| match h {
            0 => (accounts.to_vec(), used.to_vec()),
            _ => (Vec::new(), Vec::new()),
        };
        let before = copy(accounts, used);
        let mut unasked = copy(accounts, used);
        for &due in rounds {
            for (key, lanes) in self.demand.streams.keys().zip(stream_lanes) {
                if self
                    .demand
                    .streams
                    .get(key)
                    .is_none_or(|s| s.base_usd_per_hour <= 0.0)
                    || (due && policy.held.contains(key))
                {
                    continue;
                }
                let most = if due { 1 } else { self.grants.len() };
                for _ in 0..most {
                    let pool = jit::pool_state(self, accounts, lanes, key, t);
                    // Hour 0 is the executor's own check; later hours act once
                    // the pool cannot cover the hour's demand.
                    let out_now = pool.out_within(policy.lead_minutes);
                    let short = pool.out() || pool.avail_usd < pool.burn_usd_per_hour;
                    if !(out_now || short && !due) {
                        break;
                    }
                    let Some(c) = jit::pick(self, policy, accounts, key, h, t, used, pool.out())
                    else {
                        break;
                    };
                    if due && !c.auto {
                        break;
                    }
                    let gi = c.grant_index;
                    let g = &self.grants[gi];
                    let (mut needs_suggested, mut needs_automatic) = (false, false);
                    let mut dry_in = None;
                    if h == 0 && c.auto {
                        // Whether it goes by itself with the accounts so, and
                        // then whether under the floor.
                        let alone = |(accounts, used): &(Vec<SimAccount>, Vec<Option<usize>>)| {
                            let a =
                                jit::assess(self, policy, accounts, key, gi, h, t, used).ok()?;
                            let kept_back = a.under_floor
                                && !c.under_floor
                                && jit::floor_keeps_back(
                                    self, policy, accounts, key, gi, h, t, used,
                                );
                            (!kept_back).then_some(a.under_floor)
                        };
                        let without_suggested = alone(&unasked);
                        needs_suggested = without_suggested.is_none();
                        needs_automatic = !needs_suggested && alone(&before).is_none();
                        if without_suggested == Some(true) {
                            let pool = jit::pool_state(self, &unasked.0, lanes, key, t);
                            dry_in = pool.minutes_left().filter(|_| !pool.out());
                        }
                        if !needs_suggested {
                            let account = &mut unasked.0[g.account_index];
                            apply_redemption(account, &g.grant, t, true);
                            unasked.1[gi] = Some(h);
                        }
                    }
                    if !redeem_and_track(g, gi, h, t, accounts, events, cleared, groups) {
                        break;
                    }
                    used[gi] = Some(h);
                    out.push(JitRedemption {
                        grant_index: gi,
                        hour: h,
                        pool: key.clone(),
                        weekly: c.block.weekly,
                        refills_at: c.block.refills_at,
                        minutes_left: pool.minutes_left(),
                        out_now: h == 0 && out_now,
                        due,
                        needs_suggested,
                        needs_automatic,
                        dry_in,
                        order,
                    });
                    order += 1;
                }
            }
        }
    }
}

/// Apply grant slot `gi` (`g`) to its account at hour `h` (`t`), record
/// the redemption in `events`, and follow every window it cleared until it
/// next refills (`cleared`, `groups`). Returns whether it was applied.
#[allow(clippy::too_many_arguments)]
fn redeem_and_track(
    g: &SimGrant,
    gi: usize,
    h: usize,
    t: DateTime<Utc>,
    accounts: &mut [SimAccount],
    events: &mut Vec<RedemptionEvent>,
    cleared: &mut Vec<ClearedWindow>,
    groups: &mut Vec<GiveBackGroup>,
) -> bool {
    let ai = g.account_index;
    let before = window_usage(&accounts[ai]);
    let targets = clear_targets(&accounts[ai], &g.grant);
    let base = accounts[ai].base_lane();
    let out = apply_redemption(&mut accounts[ai], &g.grant, t, h == 0);
    let event = events.len();
    events.push(RedemptionEvent {
        grant_index: gi,
        hour: h,
        at: t,
        applied: out.applied,
        recovered_usd: out.recovered_usd,
        usable_usd: 0.0,
        weekly_giveback_usd: out.weekly_giveback_usd,
        weekly_usable_usd: 0.0,
        forfeited_usd: out.forfeited_usd,
        note: out.note,
    });
    // A give-back pairs the base week with the scoped weeks
    // it was handed back from; a base 5h window it clawed
    // back without clearing is the same capacity again and
    // is not followed.
    let give_back = (out.weekly_giveback_usd > 1e-12).then(|| {
        groups.push(GiveBackGroup {
            event,
            base_usable: 0.0,
            scoped_usable: 0.0,
            cap: 0.0,
            credited: 0.0,
        });
        groups.len() - 1
    });
    let clawed_five = g.grant.gives_back_weekly
        && base.is_some_and(|b| {
            !targets.contains(&(b, WindowSel::Five)) && !targets.contains(&(b, WindowSel::Week))
        });
    for (lane, sel, used_before) in before {
        let Some(w) = window(&accounts[ai], lane, sel) else {
            continue;
        };
        let is_base = Some(lane) == base;
        // The base week a give-back handed capacity to frees
        // exactly what was handed back. Its headroom is what
        // it has beyond that: none when a locked account's
        // stale reading was clamped to full first.
        let given_back_week = is_base && sel == WindowSel::Week && give_back.is_some();
        let (freed, headroom) = if given_back_week {
            let back = out.weekly_giveback_usd;
            (
                (w.used_usd + back).min(w.cap_usd) - w.used_usd.min(w.cap_usd),
                (w.cap_usd - (w.used_usd + back)).max(0.0),
            )
        } else {
            (
                used_before.min(w.cap_usd) - w.used_usd.min(w.cap_usd),
                (w.cap_usd - used_before).max(0.0),
            )
        };
        if freed <= 1e-12 {
            continue;
        }
        let group = give_back.and_then(|gid| {
            if sel != WindowSel::Week {
                return None;
            }
            if is_base {
                Some((gid, true))
            } else if accounts[ai].lanes[lane].draws_base && targets.contains(&(lane, sel)) {
                groups[gid].cap += freed;
                Some((gid, false))
            } else {
                None
            }
        });
        // Cleared again before it refilled: close the earlier tracking.
        cleared.retain(|c| {
            if c.account == ai && c.lane == lane && c.sel == sel {
                close_cleared(c, used_before, events, groups);
                false
            } else {
                true
            }
        });
        if clawed_five && is_base && sel == WindowSel::Five {
            continue;
        }
        cleared.push(ClearedWindow {
            event,
            account: ai,
            lane,
            sel,
            used_after: w.used_usd,
            headroom,
            cleared: freed,
            group,
        });
    }
    out.applied
}

/// What a simulation records beyond what scoring reads, and whether the
/// just-in-time policy redeems grants as pools run out.
#[derive(Debug, Clone, Copy)]
struct SimMode<'a> {
    /// Every account's state each hour, and natural refills.
    full_trace: bool,
    /// One account's state each hour (returned beside the result).
    account_trace: Option<usize>,
    /// Per-stream hourly demand and spill.
    streams: bool,
    /// Pooled remaining weekly capacity per provider and hour.
    remaining: bool,
    /// Redeem grants by the just-in-time policy as pools run out.
    jit: Option<&'a JitPolicy>,
}

/// A lane able to serve a stream this hour: account, lane, the reset it
/// drains toward, available USD.
type ServeLane = (usize, usize, DateTime<Utc>, f64);

/// Lanes picked one at a time before the rest is sorted: most hours the
/// first lane or two cover the demand.
const SERVE_PICKS: usize = 4;

/// [`SimAccount::lane_avail`] with the account's base lane known.
fn lane_avail_at(a: &SimAccount, idx: usize, base: Option<usize>) -> f64 {
    if !a.active {
        return 0.0;
    }
    let lane = &a.lanes[idx];
    let mut v = lane.own_avail();
    if lane.draws_base
        && let Some(b) = base.filter(|b| *b != idx)
    {
        v = v.min(a.lanes[b].own_avail());
    }
    v
}

/// [`SimAccount::consume`] with the account's base lane known.
fn consume_at(a: &mut SimAccount, idx: usize, base: Option<usize>, x: f64) {
    a.lanes[idx].consume(x);
    if a.lanes[idx].draws_base
        && let Some(b) = base.filter(|b| *b != idx)
    {
        a.lanes[b].consume(x);
    }
}

/// The drain order of [`serve_with_lanes`]: soonest weekly reset first,
/// then most headroom, then account order. Total: every lane has headroom
/// (never NaN) and accounts differ.
fn serve_order(a: &ServeLane, b: &ServeLane) -> std::cmp::Ordering {
    a.2.cmp(&b.2)
        .then(b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal))
        .then(a.0.cmp(&b.0))
}

/// [`serve_with_lanes`] over `lanes` (the stream's `(account, lane)` pairs
/// on its provider, in account order), with each account's base lane in
/// `base_of`: the same lanes drain in the same order by the same amounts.
/// The first [`SERVE_PICKS`] lanes are picked by a scan (the order is total,
/// and one lane's use never changes another account's headroom), the rest
/// sorted only when demand reaches past them.
fn serve_fast(
    accounts: &mut [SimAccount],
    lanes: &[(usize, usize)],
    base_of: &[Option<usize>],
    demand: f64,
    buf: &mut Vec<ServeLane>,
) -> f64 {
    if demand <= 0.0 {
        return 0.0;
    }
    buf.clear();
    for &(i, li) in lanes {
        let a = &accounts[i];
        if !a.active || a.lock_until.is_some() {
            continue;
        }
        let avail = lane_avail_at(a, li, base_of[i]);
        let lane = &a.lanes[li];
        let reset = lane
            .week
            .as_ref()
            .or(lane.five.as_ref())
            .map(|w| w.resets_at)
            .unwrap_or(DateTime::<Utc>::MAX_UTC);
        if avail > 0.0 {
            buf.push((i, li, reset, avail));
        }
    }
    let mut remaining = demand;
    let mut next = 0;
    while next < buf.len() {
        if remaining <= 0.0 {
            break;
        }
        if next < SERVE_PICKS {
            let mut k = next;
            for j in next + 1..buf.len() {
                if serve_order(&buf[j], &buf[k]).is_lt() {
                    k = j;
                }
            }
            buf.swap(next, k);
        } else if next == SERVE_PICKS {
            buf[next..].sort_by(serve_order);
        }
        let (ai, li, _, _) = buf[next];
        let take = lane_avail_at(&accounts[ai], li, base_of[ai]).min(remaining);
        if take > 0.0 {
            consume_at(&mut accounts[ai], li, base_of[ai], take);
            remaining -= take;
        }
        next += 1;
    }
    remaining.max(0.0)
}

/// Route one hour of demand for `key`; returns the spilled USD.
#[cfg(test)]
fn serve(accounts: &mut [SimAccount], key: &StreamKey, demand: f64) -> f64 {
    let lanes: Vec<Option<usize>> = accounts.iter().map(|a| a.lane_for(&key.scope)).collect();
    serve_with_lanes(accounts, key, demand, &lanes)
}

/// `serve` with `lane_of[i]` = `accounts[i].lane_for(&key.scope)`, worked
/// out beforehand. Only entries of accounts on `key`'s provider are read, so
/// the rest may be `None`. The reference [`serve_fast`] is checked against.
#[cfg(test)]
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
        .filter(|(_, a)| a.provider == key.provider && a.active && a.lock_until.is_none())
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
    build_accounts_with_locks(accounts, quotas, calibration, now, &BTreeMap::new())
}

/// [`build_accounts`] with the account-wide locks active at `now`
/// (account id -> end); a lock that already ended is ignored.
pub fn build_accounts_with_locks(
    accounts: &[AccountConfig],
    quotas: &[AccountQuota],
    calibration: &Calibration,
    now: DateTime<Utc>,
    active_locks: &BTreeMap<String, DateTime<Utc>>,
) -> Vec<SimAccount> {
    build_accounts_with_locks_and_priorities(
        accounts,
        quotas,
        calibration,
        now,
        active_locks,
        &BTreeMap::new(),
    )
}

/// [`build_accounts_with_locks`] with the operator's routing priorities
/// (account id -> priority; absent = normal): a resting account is
/// inactive, so it serves no demand and no grant is redeemed on it.
pub fn build_accounts_with_locks_and_priorities(
    accounts: &[AccountConfig],
    quotas: &[AccountQuota],
    calibration: &Calibration,
    now: DateTime<Utc>,
    active_locks: &BTreeMap<String, DateTime<Utc>>,
    priorities: &BTreeMap<String, RoutingPriority>,
) -> Vec<SimAccount> {
    accounts
        .iter()
        .map(|a| {
            let q = quotas.iter().find(|q| q.account_id == a.id);
            let cap7 = calibration.account_capacity(a, WindowKind::SevenDay);
            let cap5 = calibration.account_capacity(a, WindowKind::FiveHour);
            let resting = priorities.get(&a.id).is_some_and(|p| p.is_rest());
            let active = a.enabled
                && !resting
                && q.is_none_or(|q| !q.needs_signin && !q.validation_required);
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
                // A polled account models exactly the windows it reports: a
                // Google Workspace plan reporting only a weekly `gemini`
                // window gets no 5h window and no `claude_gpt` lane, so it
                // never serves demand it has no quota for. An account never
                // polled assumes every family with both windows fresh.
                //
                // A polled unmetered Workspace plan reports only its
                // excluded `claude_gpt` family: it gets that lane alone,
                // never serving, and no Gemini lane (nothing to forecast
                // from, so never a made-up fresh week). An unpolled
                // Workspace plan never gets a `claude_gpt` lane.
                let polled_families = !families.is_empty();
                if !polled_families {
                    let workspace = is_workspace_plan_tier(&a.plan_tier);
                    families = ANTIGRAVITY_DEFAULT_FAMILIES
                        .iter()
                        .filter(|f| !(workspace && **f == ANTIGRAVITY_CLAUDE_GPT))
                        .map(|s| s.to_string())
                        .collect();
                }
                for f in families {
                    let five = find(BucketKind::FamilyFiveHour, Some(&f));
                    let week = find(BucketKind::FamilySevenDay, Some(&f));
                    let (five, week) = if polled_families {
                        (
                            five.map(|b| Window::from_bucket(b, cap5, now, 5)),
                            week.map(|b| Window::from_bucket(b, cap7, now, 168)),
                        )
                    } else {
                        (Some(win(five, cap5, 5)), Some(win(week, cap7, 168)))
                    };
                    lanes.push(Lane {
                        five,
                        week,
                        scope: Some(f),
                        draws_base: false,
                    });
                }
            } else if a.provider == SubscriptionProvider::Grok {
                // Metered by the week or by the month, never by 5 hours. A
                // polled account models the one window it reports; with none
                // it can read, it has no lane (nothing to forecast from, so
                // never a made-up fresh week). One never polled assumes a
                // fresh week.
                let week = match (
                    find(BucketKind::SevenDay, None),
                    find(BucketKind::SpendCap, None),
                ) {
                    (Some(b), _) => Some(Window::from_bucket(b, cap7, now, 168)),
                    (None, Some(b)) => {
                        let cap = cap7 * MONTH_HOURS as f64 / 168.0;
                        Some(Window::from_bucket(b, cap, now, MONTH_HOURS))
                    }
                    (None, None) if q.is_some_and(|q| q.polled_at().is_some()) => None,
                    (None, None) => Some(Window::fresh(cap7, now, 168)),
                };
                if week.is_some() {
                    lanes.push(Lane {
                        scope: None,
                        five: None,
                        week,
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
                lock_until: active_locks.get(&a.id).copied().filter(|u| *u > now),
                resting,
                plan_excluded: false,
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
    use pill_router_core::quota::BucketKey;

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
                            own_shape: false,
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
            lock_until: None,
            resting: false,
            plan_excluded: false,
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
            api_fallback_by_provider: BTreeMap::new(),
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
            api_fallback_by_provider: BTreeMap::new(),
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
        let out = apply_redemption(&mut acct, &mk(false), now, true);
        assert!(out.applied && out.recovered_usd == 100.0 && out.forfeited_usd == 0.0);
        assert_eq!(
            acct.lanes[0].week.as_ref().unwrap().resets_at,
            now + Duration::hours(24)
        );

        let mut acct = account("a", SubscriptionProvider::Codex, 100.0, 100.0, 24);
        let out = apply_redemption(&mut acct, &mk(true), now, true);
        assert!(out.applied && out.recovered_usd == 100.0);
        assert!((out.forfeited_usd - 100.0 * (1.0 - 24.0 / 168.0)).abs() < 1e-6);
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
            api_fallback_by_provider: BTreeMap::new(),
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
        // The 30 of fable use, handed back to the base week, is one 30 of
        // capacity: a fable request drew on both lanes at once.
        assert_eq!(rec, 30.0);
        let out = apply_redemption(&mut acct, &g, t0(), true);
        assert!(out.applied);
        assert_eq!(out.recovered_usd, 30.0);
        assert_eq!(out.weekly_giveback_usd, 30.0);
        assert_eq!(acct.lanes[1].week.as_ref().unwrap().used_usd, 0.0);
        assert_eq!(acct.lanes[0].week.as_ref().unwrap().used_usd, 20.0);
        // now not at limit: a second requires_limit redemption is refused
        g.id = "s2".into();
        assert!(!apply_redemption(&mut acct, &g, t0(), true).applied);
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
        // 5h (10) + fable week (20); the fable share handed back to the base
        // week is that same 20, never counted on top.
        assert_eq!(recoverable(&acct, &g).0, 30.0);
        let mut a = acct.clone();
        let out = apply_redemption(&mut a, &g, t0(), true);
        assert!(out.applied, "{}", out.note);
        assert_eq!(out.recovered_usd, 30.0);
        assert_eq!(out.weekly_giveback_usd, 20.0);
        assert_eq!(a.lanes[0].week.as_ref().unwrap().used_usd, 30.0);
        assert_eq!(a.lanes[0].five.as_ref().unwrap().used_usd, 0.0);
        assert_eq!(a.lanes[2].week.as_ref().unwrap().used_usd, 0.0);
        assert_eq!(
            a.lanes[1].week.as_ref().unwrap().used_usd,
            20.0,
            "opus kept"
        );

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

    fn ag_config(id: &str) -> AccountConfig {
        AccountConfig {
            id: id.into(),
            provider: SubscriptionProvider::Antigravity,
            label: String::new(),
            enabled: true,
            http_oauth_enabled: false,
            plan_tier: "pro".into(),
            priority: 0,
            weight: 1,
        }
    }

    /// A Google Workspace Antigravity account: one weekly `gemini` window,
    /// no 5h window and no `claude_gpt` family at all.
    fn workspace_quota(id: &str, used: f64) -> AccountQuota {
        let mut q = AccountQuota::new(id, SubscriptionProvider::Antigravity, t0());
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
            used,
            Some(t0() + Duration::hours(72)),
        ));
        q
    }

    #[test]
    fn polled_antigravity_accounts_model_only_the_windows_they_report() {
        let cal = Calibration::default();
        let built = build_accounts(
            &[ag_config("ws"), ag_config("new")],
            &[workspace_quota("ws", 40.0)],
            &cal,
            t0(),
        );
        let ws = &built[0];
        assert_eq!(ws.lanes.len(), 1, "no fabricated family");
        let lane = &ws.lanes[0];
        assert_eq!(lane.scope.as_deref(), Some("gemini"));
        assert!(lane.five.is_none(), "no fabricated 5h window");
        let week = lane.week.as_ref().unwrap();
        assert!((week.used_frac() - 0.4).abs() < 1e-9);
        assert_eq!(week.resets_at, t0() + Duration::hours(72));
        assert_eq!(week.period_hours, 168);
        assert_eq!(ws.lane_for(&Some("claude_gpt".into())), None);
        assert_eq!(ws.lane_for(&Some("gemini".into())), Some(0));
        assert_eq!(ws.lane_for(&Some("gemini_argon".into())), Some(0));
        assert_eq!(ws.week_reset(), Some(t0() + Duration::hours(72)));
        // A never-polled account still assumes every family, both windows fresh.
        let fresh = &built[1];
        assert_eq!(fresh.lanes.len(), ANTIGRAVITY_DEFAULT_FAMILIES.len());
        for l in &fresh.lanes {
            assert!(l.five.is_some() && l.week.is_some());
        }
        assert!(fresh.lane_for(&Some("claude_gpt".into())).is_some());
    }

    #[test]
    fn unmetered_workspace_accounts_get_no_made_up_gemini_lane() {
        let cal = Calibration::default();
        let mut polled = AccountQuota::new("ws", SubscriptionProvider::Antigravity, t0());
        polled.upsert_bucket(pill_router_core::quota::plan_not_included_marker(
            "claude_gpt",
        ));
        let mut ws_unpolled = ag_config("ws-new");
        ws_unpolled.plan_tier = "ws-gemini-teams-premium-tier".into();
        let built = build_accounts(&[ag_config("ws"), ws_unpolled], &[polled], &cal, t0());
        // Polled and unmetered: only the excluded third-party lane, which
        // never serves; no fresh Gemini week to forecast from.
        let ws = &built[0];
        assert_eq!(ws.lanes.len(), 1);
        assert_eq!(ws.lanes[0].scope.as_deref(), Some("claude_gpt"));
        assert_eq!(ws.lanes[0].week.as_ref().unwrap().avail(), 0.0);
        assert_eq!(ws.lane_for(&Some("gemini".into())), None);
        // Never polled on a Workspace plan: no third-party lane at all.
        let fresh = &built[1];
        assert!(
            fresh
                .lanes
                .iter()
                .all(|l| l.scope.as_deref() != Some("claude_gpt"))
        );
        assert!(fresh.lane_for(&Some("gemini".into())).is_some());
    }

    #[test]
    fn a_weekly_only_gemini_account_serves_gemini_and_never_claude_gpt() {
        let ag = SubscriptionProvider::Antigravity;
        let accounts = build_accounts(
            &[ag_config("ws")],
            &[workspace_quota("ws", 40.0)],
            &Calibration::default(),
            t0(),
        );
        let gemini = StreamKey {
            provider: ag,
            scope: Some("gemini".into()),
        };
        let claude = StreamKey {
            provider: ag,
            scope: Some("claude_gpt".into()),
        };
        let world = World {
            start: t0(),
            hours: 3,
            accounts,
            grants: vec![],
            demand: flat_demand(&[(gemini, 1.0), (claude, 2.0)], 3),
            api_fallback_available: true,
            api_fallback_by_provider: BTreeMap::new(),
            dry_spill_threshold_usd: 0.0,
        };
        let r = world.simulate(&world.empty_schedule(), true);
        // Every `claude_gpt` dollar spills; Gemini is served from the week.
        assert!(
            (r.api_fallback_usd - 6.0).abs() < 1e-6,
            "{}",
            r.api_fallback_usd
        );
        let s = &r.providers[&ag];
        assert!(s.remaining_pct.iter().all(|p| p.is_finite()));
        let at2 = &r.trace.unwrap()[2][0];
        assert!(at2.lanes[0].five.is_none());
        let week = at2.lanes[0].week.as_ref().unwrap();
        let cap = week.cap_usd;
        assert!((week.used_usd - (0.4 * cap + 2.0)).abs() < 1e-6);
    }

    /// The account of `provider` built from these windows (kind, percent used,
    /// hours to its reset), `None` if it was never polled, and the capacity of
    /// its week.
    fn built(
        provider: SubscriptionProvider,
        buckets: Option<Vec<(BucketKind, f64, i64)>>,
    ) -> (Vec<SimAccount>, f64) {
        let a = AccountConfig {
            provider,
            plan_tier: String::new(),
            ..ag_config("a")
        };
        let cal = Calibration::default();
        let cap7 = cal.account_capacity(&a, WindowKind::SevenDay);
        let quota = buckets.map(|buckets| {
            let mut q = AccountQuota::new("a", provider, t0());
            for (kind, used, reset_h) in buckets {
                let reset = Some(t0() + Duration::hours(reset_h));
                q.upsert_bucket(QuotaBucket::new(BucketKey::new(kind), used, reset));
            }
            q
        });
        let quotas: Vec<AccountQuota> = quota.into_iter().collect();
        (build_accounts(&[a], &quotas, &cal, t0()), cap7)
    }

    #[test]
    fn a_grok_account_has_only_the_window_it_reports() {
        let grok = SubscriptionProvider::Grok;
        let lane = |buckets: Option<Vec<(BucketKind, f64, i64)>>| {
            let (accounts, cap7) = built(grok, buckets);
            assert!(accounts[0].lanes.iter().all(|l| l.five.is_none()));
            (accounts[0].lanes.first().and_then(|l| l.week.clone()), cap7)
        };
        let (week, cap7) = lane(Some(vec![(BucketKind::SevenDay, 25.0, 50)]));
        let week = week.unwrap();
        assert!(!week.is_month());
        assert_eq!((week.cap_usd, week.period_hours), (cap7, 168));
        assert_eq!(week.resets_at, t0() + Duration::hours(50));

        let (month, _) = lane(Some(vec![(BucketKind::SpendCap, 50.0, 17 * 24)]));
        let month = month.unwrap();
        assert!(month.is_month());
        assert!((month.cap_usd - cap7 * 30.0 / 7.0).abs() < 1e-6);
        assert!((month.used_frac() - 0.5).abs() < 1e-9);
        assert_eq!(month.resets_at, t0() + Duration::days(17));
        assert_eq!(month.period_hours, 30 * 24);

        // Polled, with nothing readable: nothing is made up.
        assert_eq!(lane(Some(vec![])).0, None);
        // Never polled: a fresh week, as for everyone.
        assert_eq!(lane(None).0, Some(Window::fresh(cap7, t0(), 168)));
    }

    /// Codex's own spend cap is no quota window: its account is as without.
    #[test]
    fn a_codex_spend_cap_changes_nothing() {
        let windows = vec![
            (BucketKind::FiveHour, 10.0, 3),
            (BucketKind::SevenDay, 20.0, 90),
        ];
        let mut capped = windows.clone();
        capped.push((BucketKind::SpendCap, 100.0, 400));
        let codex = SubscriptionProvider::Codex;
        assert_eq!(built(codex, Some(windows)).0, built(codex, Some(capped)).0);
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
        for p in [
            SubscriptionProvider::Codex,
            SubscriptionProvider::Muse,
            SubscriptionProvider::Grok,
        ] {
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
            // handed back to the base week (the same 30, counted once).
            assert_eq!(recoverable(&acct, &g), (30.0, true), "{s:?}");
            let mut a = acct.clone();
            let out = apply_redemption(&mut a, &g, t0(), true);
            assert!(out.applied, "{s:?}: {}", out.note);
            assert_eq!(out.recovered_usd, 30.0, "{s:?}");
            assert_eq!(out.weekly_giveback_usd, 30.0, "{s:?}");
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
                    api_fallback_by_provider: BTreeMap::new(),
                    dry_spill_threshold_usd: 0.0,
                };
                let idle = world.simulate(&world.empty_schedule(), false);
                assert!(
                    (idle.api_fallback_usd - 24.0).abs() < 1e-9,
                    "{s:?}/{demand_scope:?}: {idle:?}"
                );
                let r = world.simulate(&vec![Some(0)], false);
                assert!(r.events[0].applied, "{s:?}/{demand_scope:?}: {r:?}");
                assert_eq!(r.events[0].recovered_usd, 30.0, "{s:?}/{demand_scope:?}");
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
        // 20 + 20 cleared; only 25 of it can be handed back to the base week,
        // and that hand-back is never counted on top.
        assert_eq!(recoverable(&acct, &g).0, 40.0);
        assert_eq!(
            giveback_weekly_usd(&acct, &g, &clear_targets(&acct, &g)),
            25.0
        );
        let mut a = acct.clone();
        let out = apply_redemption(&mut a, &g, t0(), true);
        assert!(out.applied, "{}", out.note);
        assert_eq!(out.recovered_usd, 40.0);
        assert_eq!(out.weekly_giveback_usd, 25.0);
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
        assert_eq!(
            giveback_weekly_usd(&acct, &full, &clear_targets(&acct, &full)),
            0.0
        );
        let mut a = acct.clone();
        let out = apply_redemption(&mut a, &full, t0(), true);
        assert!(out.applied, "{}", out.note);
        assert_eq!(out.recovered_usd, 75.0);
        assert_eq!(out.weekly_giveback_usd, 0.0);

        // One covering lane with plenty of base-week use: the full give-back.
        let mut one = claude_account_with_lanes(&["omelette"]);
        one.lanes[0].week.as_mut().unwrap().used_usd = 50.0;
        assert_eq!(recoverable(&one, &g).0, 20.0);
        let out = apply_redemption(&mut one, &g, t0(), true);
        assert_eq!(out.recovered_usd, 20.0);
        assert_eq!(out.weekly_giveback_usd, 20.0);
        assert_eq!(one.lanes[0].week.as_ref().unwrap().used_usd, 30.0);
        // Without the 5h window in `clears`, the fable share comes off the
        // shared 5h window too.
        assert_eq!(one.lanes[0].five.as_ref().unwrap().used_usd, 0.0);
    }

    /// The live case: a Claude Max account at `seven_day = 100%` whose
    /// `fable` lane (half the weekly allowance) is at 98%, with 40 of the
    /// shared 5h window used. Every window resets in 100h.
    fn exhausted_fable_account() -> (SimAccount, BankedGrant) {
        let p = SubscriptionProvider::ClaudeCode;
        let mut acct = account("a", p, 1000.0, 1000.0, 100);
        acct.lanes[0].five = Some(Window {
            cap_usd: 100.0,
            used_usd: 40.0,
            resets_at: t0() + Duration::hours(3),
            period_hours: 5,
            eligible: true,
        });
        acct.lanes.push(Lane {
            scope: Some("fable".into()),
            five: None,
            week: Some(Window {
                cap_usd: 500.0,
                used_usd: 490.0,
                resets_at: t0() + Duration::hours(100),
                period_hours: 168,
                eligible: true,
            }),
            draws_base: true,
        });
        let mut g = grant_of(p, scoped("fable"), vec![GrantClears::ScopedWeekly]);
        g.gives_back_weekly = true;
        g.requires_limit = false;
        (acct, g)
    }

    #[test]
    fn fable_give_back_restores_its_weekly_share_once_and_claws_back_five_hour() {
        let (acct, g) = exhausted_fable_account();
        let targets = clear_targets(&acct, &g);
        assert_eq!(targets, vec![(1, WindowSel::Week)]);
        assert_eq!(recoverable(&acct, &g), (490.0, true));
        assert_eq!(giveback_weekly_usd(&acct, &g, &targets), 490.0);
        assert_eq!(giveback_five_usd(&acct, &g, &targets), 40.0);

        let mut a = acct.clone();
        let out = apply_redemption(&mut a, &g, t0(), true);
        assert!(out.applied, "{}", out.note);
        // 49% of the weekly limit, counted once.
        assert_eq!(out.recovered_usd, 490.0);
        assert_eq!(out.weekly_giveback_usd, 490.0);
        assert_eq!(a.lanes[0].week.as_ref().unwrap().used_usd, 510.0);
        assert_eq!(a.lanes[1].week.as_ref().unwrap().used_usd, 0.0);
        // `clears` leaves the 5h window out, yet the fable share of it is
        // refunded as well.
        assert_eq!(a.lanes[0].five.as_ref().unwrap().used_usd, 0.0);

        // A grant that clears the shared 5h window itself counts that window
        // as recovered capacity, and still hands the fable week back once.
        let mut g5 = g.clone();
        g5.clears = vec![GrantClears::FiveHour, GrantClears::ScopedWeekly];
        let t5 = clear_targets(&acct, &g5);
        assert_eq!(t5, vec![(0, WindowSel::Five), (1, WindowSel::Week)]);
        assert_eq!(giveback_five_usd(&acct, &g5, &t5), 0.0);
        assert_eq!(recoverable(&acct, &g5).0, 530.0);
        let mut a = acct.clone();
        let out = apply_redemption(&mut a, &g5, t0(), true);
        assert_eq!(out.recovered_usd, 530.0);
        assert_eq!(out.weekly_giveback_usd, 490.0);
        assert_eq!(a.lanes[0].week.as_ref().unwrap().used_usd, 510.0);
        assert_eq!(a.lanes[0].five.as_ref().unwrap().used_usd, 0.0);

        // A grant that says it gives nothing back leaves the base lane alone.
        let mut keep = g.clone();
        keep.gives_back_weekly = false;
        assert_eq!(giveback_weekly_usd(&acct, &keep, &targets), 0.0);
        let mut a = acct.clone();
        let out = apply_redemption(&mut a, &keep, t0(), true);
        assert_eq!(out.recovered_usd, 490.0);
        assert_eq!(out.weekly_giveback_usd, 0.0);
        assert_eq!(a.lanes[0].week.as_ref().unwrap().used_usd, 1000.0);
        assert_eq!(a.lanes[0].five.as_ref().unwrap().used_usd, 40.0);
    }

    #[test]
    fn give_back_usable_counts_shared_fable_use_once() {
        let (acct, g) = exhausted_fable_account();
        let p = SubscriptionProvider::ClaudeCode;
        let fable = StreamKey {
            provider: p,
            scope: Some("fable".into()),
        };
        let world = World {
            start: t0(),
            hours: 120,
            accounts: vec![acct.clone()],
            grants: attach_grants(std::slice::from_ref(&acct), &[g]),
            demand: flat_demand(&[(StreamKey::base(p), 2.0), (fable, 3.0)], 120),
            api_fallback_available: false,
            api_fallback_by_provider: BTreeMap::new(),
            dry_spill_threshold_usd: 0.0,
        };
        let idle = world.simulate(&world.empty_schedule(), false);
        let r = world.simulate(&vec![Some(0)], false);
        let e = &r.events[0];
        assert!(e.applied, "{e:?}");
        assert_eq!(e.recovered_usd, 490.0);
        assert_eq!(e.weekly_giveback_usd, 490.0);
        // 98h of $5/h (2 general + 3 fable) fill the 490 handed back before
        // the reset at hour 100. The 294 of fable use also shows on the fable
        // lane, but it is the same capacity: counted once.
        assert!((e.usable_usd - 490.0).abs() < 1e-6, "{e:?}");
        assert!(e.usable_usd <= e.recovered_usd + 1e-9, "{e:?}");
        assert!((idle.unmet_usd - r.unmet_usd - 490.0).abs() < 1e-6);
    }

    #[test]
    fn give_back_usable_is_credited_as_each_paired_window_closes() {
        // The fable week refills at hour 30, the base week only at hour 100:
        // the pair closes in two steps, and each step credits only what the
        // larger side adds, never the sum.
        let (mut acct, g) = exhausted_fable_account();
        acct.lanes[1].week.as_mut().unwrap().resets_at = t0() + Duration::hours(30);
        let p = SubscriptionProvider::ClaudeCode;
        let fable = StreamKey {
            provider: p,
            scope: Some("fable".into()),
        };
        let usable_after = |hours: usize| {
            let world = World {
                start: t0(),
                hours,
                accounts: vec![acct.clone()],
                grants: attach_grants(std::slice::from_ref(&acct), std::slice::from_ref(&g)),
                demand: flat_demand(&[(fable.clone(), 5.0)], hours as i64),
                api_fallback_available: false,
                api_fallback_by_provider: BTreeMap::new(),
                dry_spill_threshold_usd: 0.0,
            };
            let e = world.simulate(&vec![Some(0)], false).events[0].clone();
            assert!(e.applied, "{e:?}");
            assert_eq!(e.recovered_usd, 490.0);
            assert!(e.usable_usd <= e.recovered_usd + 1e-9, "{e:?}");
            e.usable_usd
        };
        // Horizon ends before the fable refill: 150 used on both lanes; the
        // fable lane had 10 of headroom, the base week none.
        assert!((usable_after(30) - 150.0).abs() < 1e-9);
        // The fable week closes at hour 30 with 140 beyond its headroom; by
        // hour 40 the base week (still open) has 200 used: credited 200.
        assert!((usable_after(40) - 200.0).abs() < 1e-9);
        // By hour 60 the base week has 300 used: 300 in all, not 140 + 300.
        assert!((usable_after(60) - 300.0).abs() < 1e-9);
        // The base week refills at hour 100 with all 490 used by hour 98.
        assert!((usable_after(120) - 490.0).abs() < 1e-9);
    }

    #[test]
    fn weekly_usable_leaves_out_the_cleared_five_hour_window() {
        // The Fable grant also clears the shared 5h window (full, back in
        // 3h): use of that window counts as usable, but never as weekly use.
        let (mut acct, mut g) = exhausted_fable_account();
        acct.lanes[0].five.as_mut().unwrap().used_usd = 100.0;
        g.clears = vec![GrantClears::FiveHour, GrantClears::ScopedWeekly];
        let p = SubscriptionProvider::ClaudeCode;
        let world = World {
            start: t0(),
            hours: 120,
            accounts: vec![acct.clone()],
            grants: attach_grants(std::slice::from_ref(&acct), &[g]),
            demand: flat_demand(&[(StreamKey::base(p), 5.0)], 120),
            api_fallback_available: false,
            api_fallback_by_provider: BTreeMap::new(),
            dry_spill_threshold_usd: 0.0,
        };
        let e = world.simulate(&vec![Some(0)], false).events[0].clone();
        assert!(e.applied, "{e:?}");
        assert_eq!(e.recovered_usd, 590.0);
        // 490 handed back to the week, all used by hour 98; the 5h window
        // adds the 15 used before it refills at hour 3.
        assert!((e.weekly_usable_usd - 490.0).abs() < 1e-6, "{e:?}");
        assert!((e.usable_usd - 505.0).abs() < 1e-6, "{e:?}");
    }

    #[test]
    fn a_locked_account_serves_nothing_until_its_lock_ends_or_a_reset_lifts_it() {
        let p = SubscriptionProvider::ClaudeCode;
        let mut acct = account("a", p, 100.0, 20.0, 100);
        acct.lock_until = Some(t0() + Duration::hours(3));
        let mut g = grant_of(p, GrantScope::AllModels, vec![GrantClears::SevenDay]);
        g.requires_limit = false;
        let mut world = World {
            start: t0(),
            hours: 6,
            accounts: vec![acct.clone()],
            grants: attach_grants(std::slice::from_ref(&acct), &[g]),
            demand: flat_demand(&[(StreamKey::base(p), 1.0)], 6),
            api_fallback_available: true,
            api_fallback_by_provider: BTreeMap::new(),
            dry_spill_threshold_usd: 0.0,
        };
        let idle = world.simulate(&world.empty_schedule(), true);
        let s = &idle.providers[&p];
        assert_eq!(s.dry, vec![true, true, true, false, false, false]);
        assert!((idle.api_fallback_usd - 3.0).abs() < 1e-9, "{idle:?}");
        let tr = idle.trace.unwrap();
        assert!(tr[2][0].lock_until.is_some());
        assert!(tr[3][0].lock_until.is_none());
        // A reset that recovers capacity lifts the lock at once.
        let r = world.simulate(&vec![Some(1)], false);
        assert_eq!(
            r.providers[&p].dry,
            vec![true, false, false, false, false, false]
        );
        // Per provider: without a fallback for this provider, the same
        // spill is unmet work even though the default says otherwise.
        world.api_fallback_by_provider.insert(p, false);
        let idle = world.simulate(&world.empty_schedule(), false);
        assert_eq!(idle.api_fallback_usd, 0.0);
        assert!((idle.unmet_usd - 3.0).abs() < 1e-9, "{idle:?}");
        assert_eq!(world.no_fallback_dry_hours(&idle.providers), 3);
        world.api_fallback_by_provider.insert(p, true);
        let idle = world.simulate(&world.empty_schedule(), false);
        assert_eq!(world.no_fallback_dry_hours(&idle.providers), 0);
    }

    #[test]
    fn a_locked_account_gets_only_what_its_grant_hands_back() {
        // Locked (out of quota) while its last reading still shows 20% of
        // the week and 60% of the 5h window left. The Fable lane holds 30.
        let (mut acct, g) = exhausted_fable_account();
        acct.lanes[0].week.as_mut().unwrap().used_usd = 800.0;
        acct.lanes[1].week.as_mut().unwrap().used_usd = 30.0;
        let unlocked = acct.clone();
        acct.lock_until = Some(t0() + Duration::hours(100));

        let mut a = acct.clone();
        let out = apply_redemption(&mut a, &g, t0(), true);
        assert!(out.applied, "{}", out.note);
        assert_eq!(out.recovered_usd, 30.0);
        assert_eq!(out.weekly_giveback_usd, 30.0);
        // The stale headroom is gone: the base windows keep only the 30
        // handed back, and the lock lifts.
        assert_eq!(a.lanes[0].week.as_ref().unwrap().used_usd, 970.0);
        assert_eq!(a.lanes[0].five.as_ref().unwrap().used_usd, 70.0);
        assert_eq!(a.lock_until, None);
        // Unlocked, the same reading is trusted as before.
        let mut u = unlocked.clone();
        apply_redemption(&mut u, &g, t0(), true);
        assert_eq!(u.lanes[0].week.as_ref().unwrap().used_usd, 770.0);
        assert_eq!(u.lanes[0].five.as_ref().unwrap().used_usd, 10.0);

        // The base week a locked give-back handed 30 to tracks those 30,
        // all used by base demand before the account runs dry again.
        let p = SubscriptionProvider::ClaudeCode;
        let world = World {
            start: t0(),
            hours: 24,
            accounts: vec![acct.clone()],
            grants: attach_grants(std::slice::from_ref(&acct), std::slice::from_ref(&g)),
            demand: flat_demand(&[(StreamKey::base(p), 10.0)], 24),
            api_fallback_available: false,
            api_fallback_by_provider: BTreeMap::new(),
            dry_spill_threshold_usd: 0.0,
        };
        let r = world.simulate(&vec![Some(0)], false);
        let e = &r.events[0];
        assert!(e.applied, "{e:?}");
        assert!((e.weekly_usable_usd - 30.0).abs() < 1e-6, "{e:?}");
        assert!((e.usable_usd - 30.0).abs() < 1e-6, "{e:?}");
        assert!(e.weekly_usable_usd <= e.weekly_giveback_usd + 1e-9, "{e:?}");
        assert!((r.unmet_usd - (240.0 - 30.0)).abs() < 1e-6, "{r:?}");
    }

    #[test]
    fn a_grant_that_never_reaches_the_base_lane_leaves_the_lock() {
        // An independent scoped lane: clearing it hands nothing back to the
        // base lane, so an account-wide lock stays.
        let (mut acct, g) = exhausted_fable_account();
        acct.lanes[1].draws_base = false;
        acct.lock_until = Some(t0() + Duration::hours(100));
        let out = apply_redemption(&mut acct, &g, t0(), true);
        assert!(out.applied && out.recovered_usd > 0.0, "{out:?}");
        assert_eq!(out.weekly_giveback_usd, 0.0);
        assert_eq!(acct.lock_until, Some(t0() + Duration::hours(100)));
        assert_eq!(acct.lanes[0].week.as_ref().unwrap().used_usd, 1000.0);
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
    fn serve_fast_drains_exactly_as_the_sorted_reference() {
        // A deterministic spread of fleets: equal resets and equal headroom
        // (ties), drained, inactive and locked accounts, scoped lanes that
        // draw the base lane, and demand from a sliver to more than the
        // whole pool (past the picked lanes into the sorted rest).
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..400 {
            let mut accounts = Vec::new();
            for i in 0..(1 + rnd(24)) {
                let mut a = claude_account_with_lanes(&["fable"]);
                a.id = format!("a{i}");
                for l in &mut a.lanes {
                    for w in [&mut l.five, &mut l.week].into_iter().flatten() {
                        w.cap_usd = [30.0, 60.0, 0.0][rnd(3) as usize];
                        w.used_usd = (rnd(8) * 5) as f64;
                        w.resets_at = t0() + Duration::hours(rnd(4) as i64);
                    }
                }
                a.lanes[1].draws_base = rnd(2) == 0;
                a.active = rnd(9) != 0;
                if rnd(9) == 0 {
                    a.lock_until = Some(t0() + Duration::hours(3));
                }
                accounts.push(a);
            }
            let scope = [None, Some("fable".to_string())][rnd(2) as usize].clone();
            let key = StreamKey {
                provider: SubscriptionProvider::ClaudeCode,
                scope,
            };
            let demand = [0.0, 0.5, 7.0, 45.0, 400.0, 5000.0][rnd(6) as usize];
            let lane_of: Vec<Option<usize>> =
                accounts.iter().map(|a| a.lane_for(&key.scope)).collect();
            let lanes: Vec<(usize, usize)> = lane_of
                .iter()
                .enumerate()
                .filter_map(|(i, l)| l.map(|l| (i, l)))
                .collect();
            let base_of: Vec<Option<usize>> = accounts.iter().map(SimAccount::base_lane).collect();
            let mut want = accounts.clone();
            let spill_want = serve_with_lanes(&mut want, &key, demand, &lane_of);
            let mut got = accounts.clone();
            let spill_got = serve_fast(&mut got, &lanes, &base_of, demand, &mut Vec::new());
            assert_eq!(spill_got.to_bits(), spill_want.to_bits(), "round {round}");
            assert_eq!(got, want, "round {round}");
        }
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
            api_fallback_by_provider: BTreeMap::new(),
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
