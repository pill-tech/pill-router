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

use chrono::{DateTime, Duration, Utc};
use std::cmp::Ordering;

use pill_router_core::grants::{EffectiveConsume, GrantScope, ResetPolicyConfig};
use pill_router_core::provider::SubscriptionProvider;

use crate::demand::StreamKey;
use crate::simulator::{
    DRY_FRAC, LIMIT_FRAC, SimAccount, Window, WindowSel, World, apply_redemption, clear_targets,
};

/// After an automatic redemption, the next one waits until that account's
/// quota was polled again, or this many seconds passed.
pub const RECHECK_FLOOR_SECS: i64 = 120;

/// A lock longer than this counts as a weekly block (J4): a 5h window
/// would have lifted it sooner.
pub const WEEKLY_LOCK_HOURS: i64 = 5;

/// A redemption must give the pool at least this much serving capacity
/// (USD) on its account to count as lifting the block.
pub const MIN_LIFT_USD: f64 = 0.5;

/// A reset on a weekly-blocked account must give back at least this share
/// of the account's weekly capacity: one that restores a sliver (a nearly
/// empty model lane handing back a few percent) would be gone again within
/// the hour, and the grant is worth more on another account later.
pub const MIN_LIFT_WEEK_SHARE: f64 = 0.08;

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
}

impl JitPolicy {
    pub fn new(world: &World, policy: &ResetPolicyConfig) -> Self {
        Self {
            lead_minutes: f64::from(policy.jit_lead_minutes),
            min_refill: Duration::minutes(i64::from(policy.jit_min_refill_minutes)),
            modes: world
                .grants
                .iter()
                .map(|g| policy.effective(g.grant.provider, &g.grant.id))
                .collect(),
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
        (self.burn_usd_per_hour > 1e-12).then(|| 60.0 * self.avail_usd / self.burn_usd_per_hour)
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
    pub block: Block,
    /// Serving capacity the redemption gives the pool on its account.
    pub lift_usd: f64,
}

/// J3/J4 order: auto grants (the executor spends only those) before
/// suggestions, weekly blocks before 5h-only ones, the latest natural
/// refill first, then the most capacity given back, then account and
/// grant id.
pub fn candidate_order(world: &World, a: &Candidate, b: &Candidate) -> Ordering {
    let id = |c: &Candidate| {
        let g = &world.grants[c.grant_index];
        (&world.accounts[g.account_index].id, &g.grant.id, g.slot)
    };
    b.auto
        .cmp(&a.auto)
        .then(b.block.weekly.cmp(&a.block.weekly))
        .then(b.block.refills_at.cmp(&a.block.refills_at))
        .then(b.lift_usd.total_cmp(&a.lift_usd))
        .then_with(|| id(a).cmp(&id(b)))
}

/// Whether grant slot `gi` belongs to pool `key`: an all-model grant to
/// its provider's general demand (or, on Antigravity, to every lane it
/// clears), a scoped grant to a pool whose lane it clears on its account,
/// and to the general demand too when it gives its use back to the base
/// week.
fn in_pool(world: &World, gi: usize, key: &StreamKey, li: usize) -> bool {
    let g = &world.grants[gi];
    if g.grant.provider != key.provider {
        return false;
    }
    let acct = &world.accounts[g.account_index];
    let clears_lane = |week_only: bool| {
        clear_targets(acct, &g.grant)
            .iter()
            .any(|(l, sel)| *l == li && (!week_only || *sel == WindowSel::Week))
    };
    match (&g.grant.scope, &key.scope) {
        (GrantScope::AllModels, None) => true,
        // Antigravity pools are its lanes: an all-model grant serves each
        // lane it clears.
        (GrantScope::AllModels, Some(_)) => {
            key.provider == SubscriptionProvider::Antigravity && clears_lane(false)
        }
        (GrantScope::Scoped(_), Some(_)) => clears_lane(true),
        // A scoped grant that hands its model's use back to the base week
        // lifts a drained base week too.
        (GrantScope::Scoped(_), None) => g.grant.gives_back_weekly,
    }
}

/// Grant slot `gi` as a candidate in pool `key` at hour `h` (`t`), with
/// `accounts` as they stand; `used` holds the hour each slot was spent.
#[allow(clippy::too_many_arguments)]
fn candidate(
    world: &World,
    policy: &JitPolicy,
    accounts: &[SimAccount],
    key: &StreamKey,
    gi: usize,
    h: usize,
    t: DateTime<Utc>,
    used: &[Option<usize>],
) -> Option<Candidate> {
    let g = &world.grants[gi];
    let mode = policy.modes.get(gi).copied()?;
    if mode == EffectiveConsume::Hold || used[gi].is_some() {
        return None;
    }
    // A later use only after the one before it, in an earlier hour.
    if g.slot > 0 && !(gi > 0 && used[gi - 1].is_some_and(|p| p < h)) {
        return None;
    }
    if !g.grant.redeemable_at(t) || (h == 0 && !g.grant.usable_now) {
        return None;
    }
    let acct = &accounts[g.account_index];
    if !acct.active {
        return None;
    }
    let li = acct.lane_for(&key.scope)?;
    if !in_pool(world, gi, key, li) {
        return None;
    }
    let block = block(acct, li, t)?;
    if block.refills_at - t <= policy.min_refill {
        return None;
    }
    let mut after = acct.clone();
    if !apply_redemption(&mut after, &g.grant, t, h == 0).applied {
        return None;
    }
    // It must let the account serve the pool now, and give back enough: a
    // weekly block is judged by the weekly room it restores (a 5h window
    // caps what it serves this hour, not what it is worth), a 5h block by
    // what the account can serve again.
    if serving_usd(&after, li) < MIN_LIFT_USD {
        return None;
    }
    let lift_usd = if block.weekly {
        week_room(&after, li) - week_room(acct, li)
    } else {
        serving_usd(&after, li) - serving_usd(acct, li)
    };
    let floor = if block.weekly {
        MIN_LIFT_USD.max(MIN_LIFT_WEEK_SHARE * acct.cap_7d_usd)
    } else {
        MIN_LIFT_USD
    };
    (lift_usd >= floor).then_some(Candidate {
        grant_index: gi,
        auto: mode == EffectiveConsume::Auto,
        block,
        lift_usd,
    })
}

/// The grant slot the policy spends next in pool `key` at hour `h`, if
/// any (see the module docs).
#[allow(clippy::too_many_arguments)]
pub fn pick(
    world: &World,
    policy: &JitPolicy,
    accounts: &[SimAccount],
    key: &StreamKey,
    h: usize,
    t: DateTime<Utc>,
    used: &[Option<usize>],
) -> Option<Candidate> {
    (0..world.grants.len())
        .filter_map(|gi| candidate(world, policy, accounts, key, gi, h, t, used))
        .min_by(|a, b| candidate_order(world, a, b))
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
