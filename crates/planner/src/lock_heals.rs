//! When an Antigravity seat's account-wide quota lock is expected to end.
//!
//! Google refuses a seat for up to a week at a time, and the router lifts such
//! a lock itself on the first clean poll that shows headroom in every window
//! ([`pill_router_core::routing::PollHeal`]). A seat that was full when it was
//! refused is therefore back once its full windows refresh, often days before
//! the lock's end. One refused with room left has no refresh that would change
//! what a poll shows, so its lock is expected to run to its end.
//!
//! [`PlannerInput::active_locks`] keeps the locks' own ends: only the
//! simulated world and capacity read the expected ones.

use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;

use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::routing::{has_heal_headroom, heal_windows};

use crate::types::PlannerInput;

/// How much longer a seat past its expected end is taken to stay locked: the
/// poll that lifts the lock has yet to come in. An account locked now always
/// reads locked now.
const OVERDUE_HEAL_HOURS: i64 = 1;

/// `locks` (account id -> end) with the expected end in place of the lock's
/// own for every seat in [`PlannerInput::lock_heals`], never a later one. A
/// lock that outlasts the account's hard one ([`PlannerInput::active_locks`])
/// is another lock and keeps its end.
pub fn expected_lock_ends(
    input: &PlannerInput,
    locks: &BTreeMap<String, DateTime<Utc>>,
) -> BTreeMap<String, DateTime<Utc>> {
    let mut out = locks.clone();
    for (id, earliest) in &input.lock_heals {
        let (Some(end), Some(hard)) = (out.get_mut(id), input.active_locks.get(id)) else {
            continue;
        };
        if *end <= *hard
            && let Some(at) = expected_heal(input, id, *earliest)
        {
            *end = at.min(*end);
        }
    }
    out
}

/// When a poll is expected to lift the lock of account `id`: once every
/// window that keeps a poll from doing so has refreshed, and no sooner than
/// `earliest`. `None` when nothing says so: it is no Antigravity account, its
/// quota is unknown or it needs sign-in, no window is full (it was refused
/// for something its windows do not show), or a full one has no reset from
/// the provider.
fn expected_heal(input: &PlannerInput, id: &str, earliest: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let now = input.now;
    let account = input.accounts.iter().find(|a| a.id == id)?;
    if account.provider != SubscriptionProvider::Antigravity {
        return None;
    }
    let quota = input.quotas.iter().find(|q| q.account_id == id)?;
    if quota.needs_signin || quota.validation_required {
        return None;
    }
    let refreshed = heal_windows(&quota.buckets)
        .into_iter()
        .filter(|b| !has_heal_headroom(b))
        .map(|b| b.resets_at.filter(|_| !b.reset_guessed))
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .max()?;
    let at = refreshed.max(earliest);
    Some(if at > now {
        at
    } else {
        now + Duration::hours(OVERDUE_HEAL_HOURS)
    })
}
