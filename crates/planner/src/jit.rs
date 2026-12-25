//! Just-in-time banked-reset redemption (owner policy, December 2026).
//!
//! A reset is spent only once a pool runs out: no account can serve it, or
//! what it has left lasts less than `jit_lead_minutes` at the current burn
//! rate. Never early because a grant is about to expire, because accounts
//! sit at their limit, or because of demand forecast hours or days out: a
//! grant that is never needed lapses unused.
//!
//! Each trigger spends exactly one grant, on the blocked account whose
//! blocking limit refills on its own **last** (so the reset buys the most
//! time, and a week restart gives up the least of its natural refill).
//! Accounts blocked by a weekly (or scoped weekly) limit go before those
//! blocked only by their 5h window, and an account that refills on its own
//! within `jit_min_refill_minutes` is never reset: the pool waits for it.
//!
//! A pool is one demand stream: the provider's general demand for
//! all-model grants, a scoped family (e.g. Fable) for grants scoped to it,
//! an Antigravity lane for that lane's grants.
//!
//! The same rules drive the live executor (hour 0 of a plan) and the
//! simulation behind the forecast, so the forecast shows what will happen.
//! What the executor sends now counts only on what it sends before that in
//! the same pass ([`JitRedemption::due`]), never on a reset that is only
//! suggested, waits, or comes later: those are planned after it.

use chrono::{DateTime, Duration, Utc};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use pill_router_core::grants::{EffectiveConsume, GrantScope, ResetPolicyConfig};
use pill_router_core::provider::SubscriptionProvider;

use crate::demand::StreamKey;
use crate::simulator::{
    DRY_FRAC, LIMIT_FRAC, SimAccount, Window, WindowSel, World, apply_redemption, clear_targets,
};
use crate::types::Refusal;

/// After a redemption, the next one in a pool its account serves waits
/// until every quota window of that account was read by a request sent after
/// it ended and shows room and the account is not hard locked. One that was
/// read and still reads full or locked, or that needs a new sign-in, holds
/// the next one back for this many seconds.
pub const RECHECK_FLOOR_SECS: i64 = 120;

/// After an attempt the provider gave no clear answer to (it may have gone
/// through), and after a confirmed one while its account was not read since,
/// the pools its account serves wait for a reading at most this many seconds.
pub const UNCLEAR_HOLD_MAX_SECS: i64 = 15 * 60;

/// After an unclear answer, a reading that still shows a full window counts
/// only when it was asked for this many seconds after the attempt ended: the
/// provider may report the old numbers for a moment. Then it ends the wait:
/// either the reset did not go through, or it does not clear that window (a
/// spend cap, a model's own week).
pub const FULL_READING_WAIT_SECS: i64 = 45;

/// A lock longer than this counts as a weekly block (J4): a 5h window
/// would have lifted it sooner.
pub const WEEKLY_LOCK_HOURS: i64 = 5;

/// A redemption must give the pool at least this much serving capacity
/// (USD) on its account to count as lifting the block.
pub const MIN_LIFT_USD: f64 = 0.5;

/// A reset on a weekly-blocked account must give back at least this share
/// of the account's weekly capacity: one that restores a sliver (a nearly
/// empty model lane handing back a few percent) would be gone again within
/// the hour, and the grant is worth more on another account later. The
/// floor gives way only when a pool has fully run out and no candidate
/// clears it: a sliver then beats nothing.
pub const MIN_LIFT_WEEK_SHARE: f64 = 0.08;

/// A grant the provider refused (or gave no clear answer for) is left out
/// of every pick for this long, so the next candidate in its pool goes.
pub const REFUSED_COOLDOWN_MINUTES: i64 = 30;

/// What the just-in-time policy needs beyond the world.
#[derive(Debug, Clone)]
pub struct JitPolicy {
    /// A pool that runs out within this many minutes counts as out.
    pub lead_minutes: f64,
    /// Never reset an account whose block lifts on its own within this.
    pub min_refill: Duration,
    /// Each grant slot's effective mode (`world.grants` order). Held
    /// grants are never spent; auto grants go before suggest-only ones.
    pub modes: Vec<EffectiveConsume>,
    /// Grant slots left out of every pick (`world.grants` order): the
    /// provider refused an attempt on the grant, or gave no clear answer,
    /// within the last [`REFUSED_COOLDOWN_MINUTES`].
    pub refused: Vec<Option<Refusal>>,
    /// Pools that get no reset right now, though they may be out: an account
    /// they wait for was just reset, or their provider's endpoint is cooling
    /// down.
    pub held: BTreeSet<StreamKey>,
}

impl JitPolicy {
    pub fn new(world: &World, policy: &ResetPolicyConfig) -> Self {
        Self::with_refused(world, policy, &BTreeMap::new())
    }

    /// [`Self::new`], leaving out the grants in `refused` (by grant id).
    pub fn with_refused(
        world: &World,
        policy: &ResetPolicyConfig,
        refused: &BTreeMap<String, Refusal>,
    ) -> Self {
        Self {
            lead_minutes: f64::from(policy.jit_lead_minutes),
            min_refill: Duration::minutes(i64::from(policy.jit_min_refill_minutes)),
            modes: world
                .grants
                .iter()
                .map(|g| policy.effective(g.grant.provider, &g.grant.id))
                .collect(),
            refused: world
                .grants
                .iter()
                .map(|g| refused.get(&g.grant.id).copied())
                .collect(),
            held: BTreeSet::new(),
        }
    }
}

/// One redemption the policy made in a simulation.
#[derive(Debug, Clone, PartialEq)]
pub struct JitRedemption {
    pub grant_index: usize,
    pub hour: usize,
    /// The pool that ran out.
    pub pool: StreamKey,
    /// The account was blocked by a weekly limit (else its 5h window).
    pub weekly: bool,
    /// When the account's block would have lifted on its own.
    pub refills_at: DateTime<Utc>,
    /// Minutes the pool had left at the pick (0 when out), at its demand
    /// that hour; `None` without demand.
    pub minutes_left: Option<f64>,
    /// At hour 0: the pool is out now, or within the lead time, so the
    /// executor spends it now. A later pick in hour 0 is spent once it is
    /// (`out_now` false: the pool runs out later in the hour).
    pub out_now: bool,
    /// The executor sends it in this pass: the automatic pick of a pool that
    /// is out now and not held, judged by the accounts as they are and only
    /// the `due` ones before it. At most one per pool.
    pub due: bool,
    /// At hour 0: an automatic pick that does not go unless a suggested reset
    /// before it on its account is used, which only a person can do. Without
    /// that one it would not help, or only under the [`MIN_LIFT_WEEK_SHARE`]
    /// floor while another reset clears it ([`floor_keeps_back`]).
    pub needs_suggested: bool,
    /// At hour 0: an automatic pick that in the same way does not go unless an
    /// automatic one before it on its account went.
    pub needs_automatic: bool,
    /// At hour 0: minutes until the pool has run dry, for an automatic pick
    /// under the floor without the suggested resets. No other clears it, so it
    /// goes then, not within the lead time.
    pub dry_in: Option<f64>,
    /// Position among this hour's redemptions (0 first).
    pub order: usize,
}

/// A pool's serving capacity and burn rate at one hour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PoolState {
    /// USD the pool's accounts can still serve.
    pub avail_usd: f64,
    /// USD of demand per hour.
    pub burn_usd_per_hour: f64,
}

impl PoolState {
    /// No account can serve.
    pub fn out(&self) -> bool {
        self.avail_usd <= 1e-9
    }

    /// Minutes the pool lasts at its burn rate (`None` without demand).
    pub fn minutes_left(&self) -> Option<f64> {
        (self.burn_usd_per_hour > 1e-12).then_some(60.0 * self.avail_usd / self.burn_usd_per_hour)
    }

    /// Out now, or projected to run out within `lead_minutes` (J1).
    pub fn out_within(&self, lead_minutes: f64) -> bool {
        self.out() || self.minutes_left().is_some_and(|m| m <= lead_minutes)
    }
}

/// The windows that bound what `acct` serves on lane `li`: the lane's own,
/// and its base lane's when it draws on it.
fn bounding_windows(acct: &SimAccount, li: usize) -> Vec<(bool, &Window)> {
    let mut out = Vec::new();
    let mut push = |l: usize| {
        let lane = &acct.lanes[l];
        if let Some(w) = &lane.five {
            out.push((false, w));
        }
        if let Some(w) = &lane.week {
            out.push((true, w));
        }
    };
    push(li);
    if acct.lanes[li].draws_base
        && let Some(b) = acct.base_lane().filter(|b| *b != li)
    {
        push(b);
    }
    out
}

/// What `acct` can serve on lane `li` right now: nothing while it is
/// inactive, locked, or any window that bounds the lane is at its limit
/// ([`DRY_FRAC`]).
pub fn serving_usd(acct: &SimAccount, li: usize) -> f64 {
    if !acct.active || acct.lock_until.is_some() {
        return 0.0;
    }
    let windows = bounding_windows(acct, li);
    if windows
        .iter()
        .any(|(_, w)| w.eligible && w.used_frac() >= DRY_FRAC)
    {
        return 0.0;
    }
    acct.lane_avail(li)
}

/// Weekly room `acct` has for lane `li`: the least left in any weekly
/// window that bounds it. None while it is locked: a locked account's
/// reading is stale, and it serves nothing until the lock ends.
fn week_room(acct: &SimAccount, li: usize) -> f64 {
    if acct.lock_until.is_some() {
        return 0.0;
    }
    bounding_windows(acct, li)
        .into_iter()
        .filter(|(is_week, _)| *is_week)
        .map(|(_, w)| w.avail())
        .fold(f64::INFINITY, f64::min)
        .min(f64::MAX)
}

/// Pool `key`'s accounts with the lane each serves it from.
pub fn pool_lanes(accounts: &[SimAccount], key: &StreamKey) -> Vec<(usize, usize)> {
    accounts
        .iter()
        .enumerate()
        .filter(|(_, a)| a.provider == key.provider)
        .filter_map(|(i, a)| a.lane_for(&key.scope).map(|li| (i, li)))
        .collect()
}

/// Pool `key` at `t` with `accounts` as they stand.
pub fn pool_state(
    world: &World,
    accounts: &[SimAccount],
    lanes: &[(usize, usize)],
    key: &StreamKey,
    t: DateTime<Utc>,
) -> PoolState {
    PoolState {
        avail_usd: lanes
            .iter()
            .map(|&(i, li)| serving_usd(&accounts[i], li))
            .sum(),
        burn_usd_per_hour: world.demand.at(key, t),
    }
}

/// Why an account cannot serve a pool, and until when.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Block {
    /// A weekly (or scoped weekly) limit, or a lock past a 5h window.
    pub weekly: bool,
    /// When every limit holding it back has lifted on its own.
    pub refills_at: DateTime<Utc>,
}

/// The block on `acct` serving lane `li` at `t`: locked, or a bounding
/// window at its limit ([`LIMIT_FRAC`]). `None` when it is not blocked.
pub fn block(acct: &SimAccount, li: usize, t: DateTime<Utc>) -> Option<Block> {
    let mut weekly = false;
    let mut refills_at: Option<DateTime<Utc>> = None;
    let mut later = |at: DateTime<Utc>| {
        refills_at = Some(refills_at.map_or(at, |r| r.max(at)));
    };
    if let Some(until) = acct.lock_until.filter(|u| *u > t) {
        weekly |= until - t > Duration::hours(WEEKLY_LOCK_HOURS);
        later(until);
    }
    for (is_week, w) in bounding_windows(acct, li) {
        if w.eligible && w.used_frac() >= LIMIT_FRAC {
            weekly |= is_week;
            later(w.resets_at);
        }
    }
    refills_at.map(|refills_at| Block { weekly, refills_at })
}

/// A grant slot that would lift a block in a pool that ran out.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub grant_index: usize,
    pub auto: bool,
    /// An all-model grant serving a scoped pool (e.g. a full Claude reset
    /// for Fable): it goes after the pool's own scoped grants.
    pub borrowed: bool,
    pub block: Block,
    /// Serving capacity the redemption gives the pool on its account.
    pub lift_usd: f64,
    /// It gives back less than [`MIN_LIFT_WEEK_SHARE`] of the account's
    /// week: picked only when the pool is fully out and nothing clears it.
    pub under_floor: bool,
}

/// Why a grant slot is not a candidate in a pool.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Skip {
    /// Held by the reset policy.
    Held,
    /// Already spent in this run (or a later use before the one before it).
    Spent,
    /// The provider does not let it be used now; `until` when known.
    NotUsableNow { until: Option<DateTime<Utc>> },
    /// It cannot be used before this time.
    StartsLater(DateTime<Utc>),
    /// Its account is disabled, resting, broken or needs sign-in.
    Inactive,
    /// It does not serve this pool.
    NotInPool,
    /// The provider refused it, or gave no clear answer, recently.
    Refused(Refusal),
    /// Its account is not blocked in this pool: it still serves.
    NotBlocked,
    /// Its account's block lifts on its own at this time, within
    /// `jit_min_refill_minutes`: the pool waits for it.
    RefillsSoon(DateTime<Utc>),
    /// The provider allows it only once the account is at its limit.
    NeedsLimit,
    /// It would not let the account serve the pool again.
    TooLittle,
}

/// J3/J4 order: auto grants (the executor spends only those) before
/// suggestions, weekly blocks before 5h-only ones (J4, the owner's rule),
/// within each a pool's own grants before all-model ones borrowed from the
/// whole provider, the latest natural refill first, then the most capacity
/// given back, then account and grant id.
pub fn candidate_order(world: &World, a: &Candidate, b: &Candidate) -> Ordering {
    let id = |c: &Candidate| {
        let g = &world.grants[c.grant_index];
        (&world.accounts[g.account_index].id, &g.grant.id, g.slot)
    };
    b.auto
        .cmp(&a.auto)
        .then(b.block.weekly.cmp(&a.block.weekly))
        .then(a.borrowed.cmp(&b.borrowed))
        .then(b.block.refills_at.cmp(&a.block.refills_at))
        .then(b.lift_usd.total_cmp(&a.lift_usd))
        .then_with(|| id(a).cmp(&id(b)))
}

/// How grant slot `gi` belongs to pool `key` (lane `li` on its account):
/// `Some(false)` as one of the pool's own grants, `Some(true)` as an
/// all-model grant borrowed by a scoped pool, `None` not at all.
///
/// - An all-model grant serves its provider's general demand. It also
///   serves a scoped pool whose weekly limit it clears on the account (a
///   full Claude reset lifts a spent Fable week), after the pool's own
///   scoped grants. On Antigravity the pools are its lanes, and an
///   all-model grant serves each lane it clears as its own.
/// - A scoped grant serves a pool whose weekly limit it clears, and the
///   general demand too when it hands its model's use back to the base
///   week.
fn pool_membership(world: &World, gi: usize, key: &StreamKey, li: usize) -> Option<bool> {
    let g = &world.grants[gi];
    if g.grant.provider != key.provider {
        return None;
    }
    let acct = &world.accounts[g.account_index];
    let clears_lane = |week_only: bool| {
        clear_targets(acct, &g.grant)
            .iter()
            .any(|(l, sel)| *l == li && (!week_only || *sel == WindowSel::Week))
    };
    let antigravity = key.provider == SubscriptionProvider::Antigravity;
    match (&g.grant.scope, &key.scope) {
        (GrantScope::AllModels, None) => Some(false),
        (GrantScope::AllModels, Some(_)) if antigravity => clears_lane(false).then_some(false),
        (GrantScope::AllModels, Some(_)) => clears_lane(true).then_some(true),
        (GrantScope::Scoped(_), Some(_)) => clears_lane(true).then_some(false),
        (GrantScope::Scoped(_), None) => g.grant.gives_back_weekly.then_some(false),
    }
}

/// Grant slot `gi` as a candidate in pool `key` at hour `h` (`t`), with
/// `accounts` as they stand; `used` holds the hour each slot was spent.
/// Otherwise why it is not one.
#[allow(clippy::too_many_arguments)]
pub fn assess(
    world: &World,
    policy: &JitPolicy,
    accounts: &[SimAccount],
    key: &StreamKey,
    gi: usize,
    h: usize,
    t: DateTime<Utc>,
    used: &[Option<usize>],
) -> Result<Candidate, Skip> {
    let g = &world.grants[gi];
    let mode = policy.modes.get(gi).copied().ok_or(Skip::Held)?;
    if mode == EffectiveConsume::Hold {
        return Err(Skip::Held);
    }
    if used[gi].is_some() {
        return Err(Skip::Spent);
    }
    // A later use only after the one before it, in an earlier hour.
    if g.slot > 0 && !(gi > 0 && used[gi - 1].is_some_and(|p| p < h)) {
        return Err(Skip::Spent);
    }
    if !g.grant.redeemable_at(t) {
        if let Some(s) = g.grant.starts_at.filter(|s| t < *s) {
            return Err(Skip::StartsLater(s));
        }
        return Err(Skip::NotUsableNow {
            until: g.grant.cooldown_until.filter(|c| t < *c),
        });
    }
    if h == 0 && !g.grant.usable_now {
        return Err(Skip::NotUsableNow { until: None });
    }
    let acct = &accounts[g.account_index];
    if !acct.active {
        return Err(Skip::Inactive);
    }
    let li = acct.lane_for(&key.scope).ok_or(Skip::NotInPool)?;
    let borrowed = pool_membership(world, gi, key, li).ok_or(Skip::NotInPool)?;
    if let Some(r) = policy.refused.get(gi).copied().flatten() {
        return Err(Skip::Refused(r));
    }
    let block = block(acct, li, t).ok_or(Skip::NotBlocked)?;
    if block.refills_at - t <= policy.min_refill {
        return Err(Skip::RefillsSoon(block.refills_at));
    }
    let mut after = acct.clone();
    if !apply_redemption(&mut after, &g.grant, t, h == 0).applied {
        return Err(if g.grant.requires_limit {
            Skip::NeedsLimit
        } else {
            Skip::NotUsableNow { until: None }
        });
    }
    // It must let the account serve the pool now, and give back enough: a
    // weekly block is judged by the weekly room it restores (a 5h window
    // caps what it serves this hour, not what it is worth), a 5h block by
    // what the account can serve again.
    if serving_usd(&after, li) < MIN_LIFT_USD {
        return Err(Skip::TooLittle);
    }
    let lift_usd = if block.weekly {
        week_room(&after, li) - week_room(acct, li)
    } else {
        serving_usd(&after, li) - serving_usd(acct, li)
    };
    if lift_usd < MIN_LIFT_USD {
        return Err(Skip::TooLittle);
    }
    let under_floor = block.weekly && lift_usd < MIN_LIFT_WEEK_SHARE * acct.cap_7d_usd;
    Ok(Candidate {
        grant_index: gi,
        auto: mode == EffectiveConsume::Auto,
        borrowed,
        block,
        lift_usd,
        under_floor,
    })
}

/// The grant slot the policy spends next in pool `key` at hour `h`, if
/// any (see the module docs). `pool_out`: no account in the pool can
/// serve. The [`MIN_LIFT_WEEK_SHARE`] floor holds while any candidate
/// clears it, and always while the pool still serves (the lead time);
/// once the pool is fully out and none clears it, the best one under it
/// goes.
#[allow(clippy::too_many_arguments)]
pub fn pick(
    world: &World,
    policy: &JitPolicy,
    accounts: &[SimAccount],
    key: &StreamKey,
    h: usize,
    t: DateTime<Utc>,
    used: &[Option<usize>],
    pool_out: bool,
) -> Option<Candidate> {
    let candidates: Vec<Candidate> = (0..world.grants.len())
        .filter_map(|gi| assess(world, policy, accounts, key, gi, h, t, used).ok())
        .collect();
    let floor_holds = !pool_out || candidates.iter().any(|c| !c.under_floor);
    candidates
        .into_iter()
        .filter(|c| !(floor_holds && c.under_floor))
        .min_by(|a, b| candidate_order(world, a, b))
}

/// Whether the [`MIN_LIFT_WEEK_SHARE`] floor keeps grant slot `gi`, which is
/// under it, back in pool `key` even once the pool is fully out: another
/// candidate clears it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn floor_keeps_back(
    world: &World,
    policy: &JitPolicy,
    accounts: &[SimAccount],
    key: &StreamKey,
    gi: usize,
    h: usize,
    t: DateTime<Utc>,
    used: &[Option<usize>],
) -> bool {
    (0..world.grants.len()).any(|o| {
        o != gi && assess(world, policy, accounts, key, o, h, t, used).is_ok_and(|c| !c.under_floor)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pool_is_out_within_the_lead_time() {
        let p = |avail: f64, burn: f64| PoolState {
            avail_usd: avail,
            burn_usd_per_hour: burn,
        };
        assert!(p(0.0, 0.0).out_within(10.0), "nothing can serve");
        assert!(p(1.0, 60.0).out_within(10.0), "1 minute left");
        assert!(p(8.0, 60.0).out_within(10.0), "8 minutes left");
        assert!(!p(11.0, 60.0).out_within(10.0), "11 minutes left");
        assert!(!p(120.0, 60.0).out_within(10.0), "2 hours left");
        assert!(!p(5.0, 0.0).out_within(10.0), "no demand");
        assert_eq!(p(30.0, 60.0).minutes_left(), Some(30.0));
        assert_eq!(p(30.0, 0.0).minutes_left(), None);
    }
}
