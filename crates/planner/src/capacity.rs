//! Truthful effective capacity: what every account can serve *now*, what is
//! trapped behind a full window, and when the next capacity unlocks.
//!
//! An account's usable share is bounded by its own tightest window (a full
//! 5h window blocks it whatever its weekly window holds), and pool shares
//! weight each account by its plan tier, so a 5h-full account with weekly
//! room and a weekly-spent account with a fresh 5h window add up to zero
//! usable capacity, never to an average of two half-full windows.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use pill_router_core::config::AccountConfig;
use pill_router_core::provider::{ModelFamily, SubscriptionProvider};
use pill_router_core::quota::{
    ANTIGRAVITY_GEMINI, ANTIGRAVITY_GEMINI_ARGON, AccountQuota, BucketKind, QuotaBucket,
    antigravity_family_missing,
};
use pill_router_core::routing::RoutingPriority;

use crate::calibration::{
    Calibration, CalibrationSource, WindowKind, nominal_tier_weight, tier_key,
};
use crate::demand::FamilyShares;
use crate::model_locks::{model_lockouts, plan_excluded_accounts, with_model_lockouts};
use crate::types::{PlannerInput, RunwaySummary};

/// An account counts as low when it is ready with at most this much usable.
pub const LOW_USABLE_PCT: f64 = 5.0;

/// Share of a multi-family provider's demand one family must hold to be
/// named the provider's [`ProviderCapacity::active_group`].
pub const ACTIVE_GROUP_SHARE: f64 = 0.95;

/// Canonical account state, in precedence order (the first that holds wins).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    Disabled,
    NeedsSignin,
    Locked,
    WeekSpent,
    GroupSpent,
    #[serde(rename = "waiting_5h")]
    Waiting5h,
    Ready,
}

impl AccountState {
    pub const fn as_str(&self) -> &'static str {
        match self {
            AccountState::Disabled => "disabled",
            AccountState::NeedsSignin => "needs_signin",
            AccountState::Locked => "locked",
            AccountState::WeekSpent => "week_spent",
            AccountState::GroupSpent => "group_spent",
            AccountState::Waiting5h => "waiting_5h",
            AccountState::Ready => "ready",
        }
    }

    /// Plain-English reason an account in this state is not serving.
    pub const fn plain_reason(&self) -> &'static str {
        match self {
            AccountState::Disabled => "Disabled",
            AccountState::NeedsSignin => "Needs sign-in",
            AccountState::Locked => "Temporarily locked",
            AccountState::WeekSpent => "Weekly cap spent",
            AccountState::GroupSpent => "Model group spent",
            AccountState::Waiting5h => "5h window full",
            AccountState::Ready => "Ready",
        }
    }
}

/// A scoped weekly allowance (one model family's share of the week).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScopedCapCapacity {
    pub scope: String,
    pub left_pct: f64,
    pub resets_at: Option<DateTime<Utc>>,
    pub independent: bool,
    pub eligible: bool,
    pub ineligible_reason: Option<String>,
}

/// One Antigravity quota family.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FamilyCapacity {
    pub family: String,
    pub short_left_pct: Option<f64>,
    pub short_resets_at: Option<DateTime<Utc>>,
    pub week_left_pct: Option<f64>,
    pub week_resets_at: Option<DateTime<Utc>>,
    pub usable_now_pct: f64,
    pub trapped_week_pct: f64,
    pub eligible: bool,
    pub ineligible_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountCapacity {
    pub account_id: String,
    pub label: String,
    pub provider: SubscriptionProvider,
    pub plan_tier: String,
    pub enabled: bool,
    pub tier_weight: f64,
    /// The tier's weekly capacity was measured on real traffic.
    pub calibrated: bool,
    pub calibration_source: CalibrationSource,
    /// Any live quota window is known for this account.
    pub quota_known: bool,
    pub state: AccountState,
    pub low: bool,
    /// The window bounding `usable_now_pct` (`five_hour`, `seven_day`,
    /// `family_five_hour:gemini`, `lock`, ...).
    pub binding: Option<String>,
    pub short_left_pct: Option<f64>,
    pub short_resets_at: Option<DateTime<Utc>>,
    pub week_left_pct: Option<f64>,
    pub week_resets_at: Option<DateTime<Utc>>,
    pub usable_now_pct: f64,
    pub trapped_week_pct: f64,
    pub unlock_at: Option<DateTime<Utc>>,
    pub unlock_adds_pct: f64,
    /// Position in the router's current order (0 = next to serve).
    pub route_rank: Option<usize>,
    /// The operator's routing priority. A resting account (not disabled,
    /// needing sign-in or locked) serves nothing: its weekly room counts as
    /// trapped and it is counted under [`StateCounts::resting`].
    #[serde(default)]
    pub routing_priority: RoutingPriority,
    pub scoped_caps: Vec<ScopedCapCapacity>,
    pub families: Vec<FamilyCapacity>,
    pub exhausted_scopes: Vec<String>,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StateCounts {
    pub total: usize,
    pub enabled: usize,
    pub ready: usize,
    pub low: usize,
    pub waiting_5h: usize,
    pub week_spent: usize,
    pub group_spent: usize,
    pub locked: usize,
    pub needs_signin: usize,
    pub disabled: usize,
    /// Accounts set to rest by their operator (and not disabled, needing
    /// sign-in or locked), counted here instead of under their quota state.
    #[serde(default)]
    pub resting: usize,
}

/// Whether `a` is resting: set to rest and not held back by a gate
/// (disabled, needing sign-in, locked), which wins over the priority.
fn is_resting(routing_priority: RoutingPriority, state: AccountState) -> bool {
    routing_priority.is_rest()
        && !matches!(
            state,
            AccountState::Disabled | AccountState::NeedsSignin | AccountState::Locked
        )
}

impl StateCounts {
    fn add(&mut self, a: &AccountCapacity) {
        self.total += 1;
        if a.enabled {
            self.enabled += 1;
        }
        if a.low {
            self.low += 1;
        }
        if is_resting(a.routing_priority, a.state) {
            self.resting += 1;
            return;
        }
        match a.state {
            AccountState::Disabled => self.disabled += 1,
            AccountState::NeedsSignin => self.needs_signin += 1,
            AccountState::Locked => self.locked += 1,
            AccountState::WeekSpent => self.week_spent += 1,
            AccountState::GroupSpent => self.group_spent += 1,
            AccountState::Waiting5h => self.waiting_5h += 1,
            AccountState::Ready => self.ready += 1,
        }
    }
}

/// The soonest moment a provider pool gains usable capacity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NextUnlock {
    pub at: DateTime<Utc>,
    pub account_id: String,
    pub account_label: String,
    /// The state the account leaves (`waiting_5h`, `week_spent`, `locked`).
    pub kind: AccountState,
    pub adds_account_pct: f64,
    pub adds_pool_pct: f64,
}

/// A model group: one scoped weekly allowance or one Antigravity family.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelGroupCapacity {
    pub provider: SubscriptionProvider,
    pub group: String,
    /// Enabled accounts reporting this group.
    pub accounts: usize,
    pub ready_accounts: usize,
    pub exhausted_accounts: usize,
    /// Tier-weighted share usable now across the accounts reporting it.
    pub usable_now_pct: f64,
    pub week_left_pct: f64,
    pub next_reset_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderCapacity {
    pub provider: SubscriptionProvider,
    pub total_weight: f64,
    pub usable_now_pct: f64,
    pub week_left_pct: f64,
    pub trapped_week_pct: f64,
    pub counts: StateCounts,
    pub next_unlock: Option<NextUnlock>,
    pub calibrated: bool,
    pub calibration_source: CalibrationSource,
    pub dry_at: Option<DateTime<Utc>>,
    pub dry_at_with_resets: Option<DateTime<Utc>>,
    pub days_runway: Option<f64>,
    pub days_runway_with_resets: Option<f64>,
    pub has_demand: bool,
    pub model_groups: Vec<ModelGroupCapacity>,
    /// On a multi-family provider (Antigravity), the one family holding at
    /// least [`ACTIVE_GROUP_SHARE`] of its forecast demand, when there is
    /// one. The provider's usable, weekly and unlock figures already follow
    /// that demand; this names the group they are about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_group: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolCapacitySnapshot {
    pub generated_at: DateTime<Utc>,
    pub providers: Vec<ProviderCapacity>,
    pub accounts: Vec<AccountCapacity>,
}

impl PoolCapacitySnapshot {
    pub fn provider(&self, p: SubscriptionProvider) -> Option<&ProviderCapacity> {
        self.providers.iter().find(|x| x.provider == p)
    }

    pub fn account(&self, id: &str) -> Option<&AccountCapacity> {
        self.accounts.iter().find(|a| a.account_id == id)
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn future(t: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    t.filter(|t| *t > now)
}

fn source_rank(s: CalibrationSource) -> u8 {
    match s {
        CalibrationSource::Measured => 2,
        CalibrationSource::Borrowed => 1,
        CalibrationSource::Nominal => 0,
    }
}

/// `(left_pct, resets_at)` of a bucket at `now`; an expired reset counts as a
/// fresh window (100% left, no pending reset).
fn read_bucket(b: &QuotaBucket, now: DateTime<Utc>) -> (f64, Option<DateTime<Utc>>) {
    (b.remaining_at(now), future(b.resets_at, now))
}

/// Status flags that keep an account from serving, before quota is read.
struct Gate {
    enabled: bool,
    needs_signin: bool,
    lock_until: Option<DateTime<Utc>>,
    /// Its plan includes none of the models its provider is asked for:
    /// locked with no end in sight.
    plan_excluded: bool,
}

struct Evaluated {
    state: AccountState,
    binding: Option<String>,
    short_left: Option<f64>,
    short_resets: Option<DateTime<Utc>>,
    week_left: Option<f64>,
    week_resets: Option<DateTime<Utc>>,
    usable: f64,
    trapped: f64,
    unlock_at: Option<DateTime<Utc>>,
    unlock_adds: f64,
    scoped_caps: Vec<ScopedCapCapacity>,
    families: Vec<FamilyCapacity>,
    exhausted_scopes: Vec<String>,
}

fn gate_state(gate: &Gate) -> Option<AccountState> {
    if !gate.enabled {
        Some(AccountState::Disabled)
    } else if gate.needs_signin {
        Some(AccountState::NeedsSignin)
    } else if gate.lock_until.is_some() || gate.plan_excluded {
        Some(AccountState::Locked)
    } else {
        None
    }
}

/// Whether any live quota window is known for the account. An unpolled
/// account is still routable, but it contributes nothing usable or trapped
/// to capacity: no share is ever shown above an empty quota strip.
fn quota_known(q: Option<&AccountQuota>) -> bool {
    q.is_some_and(|q| !q.buckets.is_empty())
}

fn evaluate_standard(q: Option<&AccountQuota>, gate: &Gate, now: DateTime<Utc>) -> Evaluated {
    let known = quota_known(q);
    let find = |kind: BucketKind| {
        q.and_then(|q| {
            q.buckets
                .iter()
                .find(|b| b.key.kind == kind && b.key.scope.is_none())
        })
    };
    let five = find(BucketKind::FiveHour);
    let week = find(BucketKind::SevenDay);
    // A workspace spend cap (Codex): the router refuses the account once it
    // is exhausted, whatever its windows hold.
    let spend = find(BucketKind::SpendCap);
    let (short_left, short_resets) = match five.map(|b| read_bucket(b, now)) {
        Some((l, r)) => (Some(l), r),
        None => (None, None),
    };
    let (week_left, week_resets) = match week.map(|b| read_bucket(b, now)) {
        Some((l, r)) => (Some(l), r),
        None => (None, None),
    };
    let (spend_left, spend_resets) = match spend.map(|b| read_bucket(b, now)) {
        Some((l, r)) => (Some(l), r),
        None => (None, None),
    };
    let mut scoped_caps = Vec::new();
    let mut exhausted_scopes = Vec::new();
    if let Some(q) = q {
        for b in q
            .buckets
            .iter()
            .filter(|b| b.key.kind == BucketKind::ScopedWeekly)
        {
            let scope = b.key.scope.clone().unwrap_or_default();
            let (left, resets) = read_bucket(b, now);
            let exhausted = b.exhausted_at(now);
            let eligible = b.eligible && !exhausted;
            let ineligible_reason = if !b.eligible {
                Some(
                    b.ineligible_reason
                        .clone()
                        .unwrap_or_else(|| "INELIGIBLE".into()),
                )
            } else if exhausted {
                Some("EXHAUSTED".into())
            } else {
                None
            };
            if !eligible {
                exhausted_scopes.push(scope.clone());
            }
            scoped_caps.push(ScopedCapCapacity {
                scope,
                left_pct: left,
                resets_at: resets,
                independent: b.independent,
                eligible,
                ineligible_reason,
            });
        }
    }
    let s = short_left.unwrap_or(100.0);
    let w = week_left.unwrap_or(100.0);
    let sp = spend_left.unwrap_or(100.0);
    let open = if known {
        s.min(w).min(sp).clamp(0.0, 100.0)
    } else {
        0.0
    };
    // A general window the provider marked ineligible blocks every model
    // while weekly room remains.
    let general_blocked = [five, week, spend]
        .into_iter()
        .flatten()
        .any(|b| !b.eligible);
    let mut binding = match (short_left, week_left) {
        (None, None) => None,
        (Some(_), None) => Some(BucketKind::FiveHour.as_str().to_string()),
        (None, Some(_)) => Some(BucketKind::SevenDay.as_str().to_string()),
        (Some(s), Some(w)) if s < w => Some(BucketKind::FiveHour.as_str().to_string()),
        _ => Some(BucketKind::SevenDay.as_str().to_string()),
    };
    if spend_left.is_some_and(|sp| binding.is_none() || sp < s.min(w)) {
        binding = Some(BucketKind::SpendCap.as_str().to_string());
    }
    let mut e = Evaluated {
        state: AccountState::Ready,
        binding,
        short_left,
        short_resets,
        week_left,
        week_resets,
        usable: open,
        trapped: week_left.map(|w| (w - open).max(0.0)).unwrap_or(0.0),
        unlock_at: None,
        unlock_adds: 0.0,
        scoped_caps,
        families: Vec::new(),
        exhausted_scopes,
    };
    if let Some(state) = gate_state(gate) {
        e.state = state;
        e.usable = 0.0;
        e.trapped = if gate.enabled {
            week_left.unwrap_or(0.0)
        } else {
            0.0
        };
        if state == AccountState::Locked && gate.plan_excluded {
            // Nothing it serves comes back on its own: no unlock to wait for.
            e.binding = Some("plan".into());
        } else if state == AccountState::Locked {
            e.binding = Some("lock".into());
            e.unlock_at = gate.lock_until;
            e.unlock_adds = open;
        } else {
            e.binding = None;
        }
        return e;
    }
    let spend_spent = spend_left.is_some_and(|sp| sp <= 0.0);
    // A window's share left at `t`: full again once its reset has passed.
    let left_at = |left: Option<f64>, resets: Option<DateTime<Utc>>, t: DateTime<Utc>| -> f64 {
        if resets.is_some_and(|r| r <= t) {
            100.0
        } else {
            left.unwrap_or(100.0)
        }
    };
    // Every spent window must refill before the router takes the account
    // again: it unlocks at the latest of their resets (unknown when any of
    // them has none), with what every window holds at that moment.
    let windows = [
        (short_left, short_resets),
        (week_left, week_resets),
        (spend_left, spend_resets),
    ];
    let unlock = |e: &mut Evaluated| {
        let at = windows
            .iter()
            .filter(|(l, _)| l.is_some_and(|l| l <= 0.0))
            .map(|(_, r)| *r)
            .collect::<Option<Vec<_>>>()
            .and_then(|r| r.into_iter().max());
        e.unlock_at = at;
        e.unlock_adds = at.map_or(0.0, |t| {
            windows
                .iter()
                .map(|(l, r)| left_at(*l, *r, t))
                .fold(100.0, f64::min)
        });
    };
    if week_left.is_some_and(|w| w <= 0.0) {
        e.state = AccountState::WeekSpent;
        e.usable = 0.0;
        e.trapped = 0.0;
        if spend_spent {
            e.binding = Some(BucketKind::SevenDay.as_str().to_string());
        }
        unlock(&mut e);
    } else if spend_spent {
        e.state = AccountState::GroupSpent;
        e.usable = 0.0;
        e.trapped = week_left.unwrap_or(0.0);
        e.binding = Some(BucketKind::SpendCap.as_str().to_string());
        unlock(&mut e);
    } else if general_blocked {
        e.state = AccountState::GroupSpent;
        e.usable = 0.0;
        e.trapped = week_left.unwrap_or(0.0);
    } else if short_left.is_some_and(|s| s <= 0.0) {
        e.state = AccountState::Waiting5h;
        e.usable = 0.0;
        e.trapped = week_left.unwrap_or(0.0);
        unlock(&mut e);
    }
    e
}

fn evaluate_antigravity(q: Option<&AccountQuota>, gate: &Gate, now: DateTime<Utc>) -> Evaluated {
    let known = quota_known(q);
    let mut names: BTreeSet<String> = BTreeSet::new();
    if let Some(q) = q {
        for b in &q.buckets {
            if matches!(
                b.key.kind,
                BucketKind::FamilyFiveHour | BucketKind::FamilySevenDay
            ) {
                if let Some(s) = &b.key.scope {
                    names.insert(s.clone());
                }
            }
        }
    }
    let mut families = Vec::new();
    let mut exhausted_scopes = Vec::new();
    // (family usable, bucket key bounding it)
    let mut tightest: Option<(f64, String)> = None;
    for name in &names {
        let find = |kind: BucketKind| {
            q.and_then(|q| {
                q.buckets
                    .iter()
                    .find(|b| b.key.kind == kind && b.key.scope.as_deref() == Some(name.as_str()))
            })
        };
        let five = find(BucketKind::FamilyFiveHour);
        let week = find(BucketKind::FamilySevenDay);
        let (short_left, short_resets) = match five.map(|b| read_bucket(b, now)) {
            Some((l, r)) => (Some(l), r),
            None => (None, None),
        };
        let (week_left, week_resets) = match week.map(|b| read_bucket(b, now)) {
            Some((l, r)) => (Some(l), r),
            None => (None, None),
        };
        let flagged = [five, week].into_iter().flatten().find(|b| !b.eligible);
        let open = short_left
            .unwrap_or(100.0)
            .min(week_left.unwrap_or(100.0))
            .clamp(0.0, 100.0);
        let eligible = flagged.is_none() && open > 0.0;
        let ineligible_reason = match flagged {
            Some(b) => Some(
                b.ineligible_reason
                    .clone()
                    .unwrap_or_else(|| "INELIGIBLE".into()),
            ),
            None if week_left.is_some_and(|w| w <= 0.0) => Some("EXHAUSTED:week".into()),
            None if open <= 0.0 => Some("EXHAUSTED:5h".into()),
            None => None,
        };
        let usable = if flagged.is_some() { 0.0 } else { open };
        if !eligible {
            exhausted_scopes.push(name.clone());
        }
        let bound = if short_left.unwrap_or(100.0) < week_left.unwrap_or(100.0) {
            BucketKind::FamilyFiveHour
        } else {
            BucketKind::FamilySevenDay
        };
        if tightest.as_ref().is_none_or(|(u, _)| usable < *u) {
            tightest = Some((usable, format!("{}:{name}", bound.as_str())));
        }
        families.push(FamilyCapacity {
            family: name.clone(),
            short_left_pct: short_left,
            short_resets_at: short_resets,
            week_left_pct: week_left,
            week_resets_at: week_resets,
            usable_now_pct: usable,
            trapped_week_pct: week_left.map(|w| (w - usable).max(0.0)).unwrap_or(0.0),
            eligible,
            ineligible_reason,
        });
    }
    let n = families.len() as f64;
    let mean = |f: &dyn Fn(&FamilyCapacity) -> Option<f64>| -> Option<f64> {
        let v: Vec<f64> = families.iter().filter_map(f).collect();
        (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
    };
    let short_left = mean(&|f| f.short_left_pct);
    let week_left = mean(&|f| f.week_left_pct);
    let (usable, trapped) = if families.is_empty() {
        // Nothing polled yet: routable, like `AccountQuota::eligibility`,
        // but nothing is shown usable before a window is known.
        if known { (100.0, 0.0) } else { (0.0, 0.0) }
    } else {
        (
            families.iter().map(|f| f.usable_now_pct).sum::<f64>() / n,
            families.iter().map(|f| f.trapped_week_pct).sum::<f64>() / n,
        )
    };
    let short_resets = families.iter().filter_map(|f| f.short_resets_at).min();
    let week_resets = families.iter().filter_map(|f| f.week_resets_at).min();
    let mut e = Evaluated {
        state: AccountState::Ready,
        binding: tightest.map(|(_, k)| k),
        short_left,
        short_resets,
        week_left,
        week_resets,
        usable,
        trapped,
        unlock_at: None,
        unlock_adds: 0.0,
        scoped_caps: Vec::new(),
        families,
        exhausted_scopes,
    };
    let fams = &e.families;
    if let Some(state) = gate_state(gate) {
        let open = e.usable;
        e.state = state;
        e.usable = 0.0;
        e.trapped = if gate.enabled {
            week_left.unwrap_or(0.0)
        } else {
            0.0
        };
        if state == AccountState::Locked && gate.plan_excluded {
            // Nothing it serves comes back on its own: no unlock to wait for.
            e.binding = Some("plan".into());
        } else if state == AccountState::Locked {
            e.binding = Some("lock".into());
            e.unlock_at = gate.lock_until;
            e.unlock_adds = open;
        } else {
            e.binding = None;
        }
        return e;
    }
    if fams.is_empty() {
        return e;
    }
    let week_room = |f: &FamilyCapacity| f.week_left_pct.is_none_or(|w| w > 0.0);
    // Blocked by the provider (not merely out of quota).
    let flagged = |f: &FamilyCapacity| {
        f.ineligible_reason
            .as_deref()
            .is_some_and(|r| !r.starts_with("EXHAUSTED"))
    };
    if fams.iter().all(|f| !week_room(f)) {
        e.state = AccountState::WeekSpent;
        // The first weekly refill of a family the provider still serves:
        // a flagged family stays blocked after its week rolls over.
        let first = fams
            .iter()
            .filter(|f| !flagged(f))
            .filter_map(|f| f.week_resets_at)
            .min();
        e.unlock_at = first;
        // Only the unflagged families whose week refills by then come back,
        // each with what its 5h window holds at that moment.
        e.unlock_adds = first.map_or(0.0, |t| {
            fams.iter()
                .filter(|f| !flagged(f) && f.week_resets_at.is_some_and(|r| r <= t))
                .map(|f| {
                    if f.short_resets_at.is_some_and(|r| r <= t) {
                        100.0
                    } else {
                        f.short_left_pct.unwrap_or(100.0).clamp(0.0, 100.0)
                    }
                })
                .sum::<f64>()
                / n
        });
    } else if fams.iter().all(|f| flagged(f) || !week_room(f))
        && fams.iter().any(|f| flagged(f) && week_room(f))
    {
        e.state = AccountState::GroupSpent;
    } else if fams.iter().all(|f| f.usable_now_pct <= 0.0) {
        e.state = AccountState::Waiting5h;
        // The family whose 5h window refills first, with weekly room left.
        if let Some(f) = fams
            .iter()
            .filter(|f| !flagged(f) && week_room(f) && f.short_resets_at.is_some())
            .min_by_key(|f| f.short_resets_at)
        {
            e.unlock_at = f.short_resets_at;
            e.unlock_adds = f.week_left_pct.unwrap_or(100.0) / n;
        }
    }
    e
}

/// Truthful per-account and per-provider capacity at `input.now`.
///
/// `active_locks` maps account ids to the end of an account-wide lock (only
/// locks still active at `now` count); `route_ranks` maps account ids to
/// their position in the router's current order.
pub fn compute_capacity(
    input: &PlannerInput,
    calibration: &Calibration,
    runway: &[RunwaySummary],
    active_locks: &BTreeMap<String, DateTime<Utc>>,
    route_ranks: &BTreeMap<String, usize>,
) -> PoolCapacitySnapshot {
    compute_capacity_with_priorities(
        input,
        calibration,
        runway,
        active_locks,
        route_ranks,
        &BTreeMap::new(),
    )
}

/// [`compute_capacity`] with the operator's routing priorities (account id
/// to priority; absent = normal). A resting account that is not disabled,
/// needing sign-in or locked serves nothing now: its weekly room is trapped,
/// it is never low and never the next unlock.
pub fn compute_capacity_with_priorities(
    input: &PlannerInput,
    calibration: &Calibration,
    runway: &[RunwaySummary],
    active_locks: &BTreeMap<String, DateTime<Utc>>,
    route_ranks: &BTreeMap<String, usize>,
    priorities: &BTreeMap<String, RoutingPriority>,
) -> PoolCapacitySnapshot {
    compute_capacity_with_demand(
        input,
        calibration,
        runway,
        active_locks,
        route_ranks,
        priorities,
        &FamilyShares::new(),
    )
}

/// [`compute_capacity_with_priorities`] with each provider's demand split by
/// family ([`crate::DemandProfile::family_shares`], from the same planner
/// run). A multi-family provider (Antigravity) with positive family demand
/// weighs each account's families by their share of that demand, so a
/// spent family that carries all the work is never averaged with an idle
/// full one, and its next unlock is the next one of a demanded family.
/// Without family demand every family weighs the same. Per-account figures
/// and model groups are unchanged.
pub fn compute_capacity_with_demand(
    input: &PlannerInput,
    calibration: &Calibration,
    runway: &[RunwaySummary],
    active_locks: &BTreeMap<String, DateTime<Utc>>,
    route_ranks: &BTreeMap<String, usize>,
    priorities: &BTreeMap<String, RoutingPriority>,
    family_demand: &FamilyShares,
) -> PoolCapacitySnapshot {
    let now = input.now;
    // An account locked on every model its provider is asked for serves
    // none of it: locked until the first of those locks ends, or for good
    // when its plan excludes them all.
    let lockouts = model_lockouts(input);
    let locks = with_model_lockouts(active_locks, &lockouts);
    let excluded = plan_excluded_accounts(&lockouts);
    let accounts: Vec<AccountCapacity> = input
        .accounts
        .iter()
        .map(|a| {
            let priority = priorities.get(&a.id).copied().unwrap_or_default();
            let gate = Gate {
                enabled: a.enabled,
                needs_signin: input
                    .quotas
                    .iter()
                    .find(|q| q.account_id == a.id)
                    .is_some_and(|q| q.needs_signin || q.validation_required),
                lock_until: locks.get(&a.id).copied().filter(|u| *u > now),
                plan_excluded: excluded.contains(&a.id),
            };
            account_capacity(a, input, calibration, gate, route_ranks, priority)
        })
        .collect();
    let mut providers_seen: Vec<SubscriptionProvider> = Vec::new();
    for p in SubscriptionProvider::ALL {
        if accounts.iter().any(|a| a.provider == p) || runway.iter().any(|r| r.provider == p) {
            providers_seen.push(p);
        }
    }
    let providers = providers_seen
        .into_iter()
        .map(|p| provider_capacity(p, &accounts, runway, now, family_demand.get(&p)))
        .collect();
    PoolCapacitySnapshot {
        generated_at: now,
        providers,
        accounts,
    }
}

fn account_capacity(
    a: &AccountConfig,
    input: &PlannerInput,
    calibration: &Calibration,
    gate: Gate,
    route_ranks: &BTreeMap<String, usize>,
    routing_priority: RoutingPriority,
) -> AccountCapacity {
    let now = input.now;
    let q = input.quotas.iter().find(|q| q.account_id == a.id);
    let mut e = if a.provider == SubscriptionProvider::Antigravity {
        evaluate_antigravity(q, &gate, now)
    } else {
        evaluate_standard(q, &gate, now)
    };
    let resting = is_resting(routing_priority, e.state);
    if resting {
        e.usable = 0.0;
        e.trapped = e.week_left.unwrap_or(0.0);
        e.binding = Some("rest".into());
        e.unlock_at = None;
        e.unlock_adds = 0.0;
    }
    let source = calibration
        .capacity(&tier_key(a.provider, &a.plan_tier), WindowKind::SevenDay)
        .source;
    let quota_known = quota_known(q);
    let usable = round1(e.usable.clamp(0.0, 100.0));
    let low = !resting
        && e.state == AccountState::Ready
        && quota_known
        && usable > 0.0
        && usable <= LOW_USABLE_PCT;
    AccountCapacity {
        account_id: a.id.clone(),
        label: if a.label.trim().is_empty() {
            a.id.clone()
        } else {
            a.label.clone()
        },
        provider: a.provider,
        plan_tier: a.plan_tier.trim().to_string(),
        enabled: a.enabled,
        tier_weight: nominal_tier_weight(&a.plan_tier),
        calibrated: source == CalibrationSource::Measured,
        calibration_source: source,
        quota_known,
        state: e.state,
        low,
        binding: e.binding,
        short_left_pct: e.short_left.map(round1),
        short_resets_at: e.short_resets,
        week_left_pct: e.week_left.map(round1),
        week_resets_at: e.week_resets,
        usable_now_pct: usable,
        trapped_week_pct: round1(e.trapped.clamp(0.0, 100.0)),
        unlock_at: future(e.unlock_at, now),
        unlock_adds_pct: if future(e.unlock_at, now).is_some() {
            round1(e.unlock_adds.clamp(0.0, 100.0))
        } else {
            0.0
        },
        route_rank: route_ranks.get(&a.id).copied(),
        routing_priority,
        scoped_caps: e.scoped_caps,
        families: e.families,
        exhausted_scopes: e.exhausted_scopes,
        updated_at: q.map(|q| q.updated_at),
    }
}

/// Whether an account's reported quota families include its own flagship
/// Gemini (`gemini_argon`) window.
pub(crate) fn reports_flagship_gemini<'a>(mut families: impl Iterator<Item = &'a str>) -> bool {
    families.any(|f| f.eq_ignore_ascii_case(ANTIGRAVITY_GEMINI_ARGON))
}

/// The share of a provider's demand (`shares`: lowercase scope to share)
/// that family `family` of one account carries: its own, plus flagship
/// Gemini's (`gemini_argon`) on `gemini` when that account reports no
/// `gemini_argon` window (`reports_argon`), as the router and the simulator
/// serve it, account by account. The one matching rule capacity and the
/// forecast share.
pub(crate) fn family_share(
    shares: &BTreeMap<String, f64>,
    family: &str,
    reports_argon: bool,
) -> f64 {
    let get = |k: &str| {
        shares
            .get(k)
            .copied()
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0)
    };
    let family = family.to_ascii_lowercase();
    let folded = if !reports_argon && family == ANTIGRAVITY_GEMINI {
        get(ANTIGRAVITY_GEMINI_ARGON)
    } else {
        0.0
    };
    get(&family) + folded
}

/// Whether `a` is a polled account that reports none of the demanded
/// families (`shares`) and provably lacks one: it serves none of that demand.
fn serves_no_demand(a: &AccountCapacity, shares: &BTreeMap<String, f64>) -> bool {
    !a.families.is_empty()
        && demanded_families(a, shares).is_empty()
        && account_missing_share(a, shares) > 0.0
}

/// The family carrying the most demand (at least [`ACTIVE_GROUP_SHARE`];
/// ties go to the first name), with flagship Gemini (`gemini_argon`) folded
/// onto `gemini` unless an enabled account reports its own `gemini_argon`
/// window: the group a fleet none of whose accounts reports it is asked for.
/// Demand for models of no known family names none.
fn demand_group(enabled: &[&AccountCapacity], shares: &BTreeMap<String, f64>) -> Option<String> {
    let argon = enabled
        .iter()
        .any(|a| reports_flagship_gemini(a.families.iter().map(|f| f.family.as_str())));
    let mut folded: BTreeMap<String, f64> = BTreeMap::new();
    for (k, v) in shares.iter().filter(|(_, v)| v.is_finite() && **v > 0.0) {
        let k = k.to_ascii_lowercase();
        // Models of no known family have no group to name.
        if k == ModelFamily::Other.as_str() {
            continue;
        }
        let k = if !argon && k == ANTIGRAVITY_GEMINI_ARGON {
            ANTIGRAVITY_GEMINI.to_string()
        } else {
            k
        };
        *folded.entry(k).or_default() += *v;
    }
    folded
        .into_iter()
        .filter(|(_, v)| *v >= ACTIVE_GROUP_SHARE)
        .max_by(|(ka, va), (kb, vb)| {
            va.partial_cmp(vb)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(kb.cmp(ka))
        })
        .map(|(k, _)| k)
}

/// `a`'s reported families that carry demand, each with its share.
fn demanded_families<'a>(
    a: &'a AccountCapacity,
    shares: &BTreeMap<String, f64>,
) -> Vec<(&'a FamilyCapacity, f64)> {
    let argon = reports_flagship_gemini(a.families.iter().map(|f| f.family.as_str()));
    a.families
        .iter()
        .map(|f| (f, family_share(shares, &f.family, argon)))
        .filter(|(_, s)| *s > 0.0)
        .collect()
}

/// The share of the provider's demand (`shares`) that falls on families a
/// polled Antigravity account whose windows name `reported` provably lacks
/// ([`antigravity_family_missing`]): room it does not have, never lent from
/// its other families. 0 for an unpolled account, and for Gemini demand on
/// an account that reports no Gemini window at all (Google hid the group).
/// The one rule capacity and the forecast share.
pub(crate) fn missing_demand_share<'a>(
    reported: impl IntoIterator<Item = &'a str> + Clone,
    shares: &BTreeMap<String, f64>,
) -> f64 {
    shares
        .iter()
        .filter(|(_, v)| v.is_finite() && **v > 0.0)
        .filter(|(k, _)| antigravity_family_missing(reported.clone(), k))
        .map(|(_, v)| *v)
        .sum()
}

/// [`missing_demand_share`] of an account's reported families.
fn account_missing_share(a: &AccountCapacity, shares: &BTreeMap<String, f64>) -> f64 {
    if a.provider != SubscriptionProvider::Antigravity {
        return 0.0;
    }
    missing_demand_share(a.families.iter().map(|f| f.family.as_str()), shares)
}

/// A family the provider holds back (not merely out of quota).
fn family_flagged(f: &FamilyCapacity) -> bool {
    f.ineligible_reason
        .as_deref()
        .is_some_and(|r| !r.starts_with("EXHAUSTED"))
}

/// `(usable now, week left)` of `a` with its families weighed by their share
/// of the provider's demand (`shares`), over the families it reports that
/// carry demand plus those it provably lacks ([`missing_demand_share`]),
/// which count as no room: a Workspace account with a full Gemini week reads
/// 50% under even Claude + GPT and Gemini demand, never 100%. A family
/// without a weekly window has its week open. `None` when no demanded family
/// is reported or provably missing.
fn demand_read(a: &AccountCapacity, shares: &BTreeMap<String, f64>) -> Option<(f64, f64)> {
    let serving = a.state == AccountState::Ready && !is_resting(a.routing_priority, a.state);
    let (mut w, mut usable, mut week) = (0.0, 0.0, 0.0);
    for (f, s) in demanded_families(a, shares) {
        w += s;
        if serving {
            usable += s * f.usable_now_pct;
        }
        week += s * f.week_left_pct.unwrap_or(100.0).clamp(0.0, 100.0);
    }
    if w <= 0.0 {
        return None;
    }
    let w = w + account_missing_share(a, shares);
    Some((usable / w, week / w))
}

/// The state `a` is in for its provider's demand (`shares`): ready when a
/// demanded family is usable, week spent when every demanded family's week
/// is, group spent when the rest are held back by the provider with weekly
/// room, else waiting on a 5h window. A polled account reporting none of the
/// demanded families and provably lacking one (a Google Workspace plan with
/// only a weekly `gemini` window, under `claude_gpt` demand) has no quota for
/// that demand: its group is spent, never ready. `None` when its own state
/// stands: it is disabled, needs sign-in, is locked or resting, reports no
/// family yet, or reports none of the demanded families without provably
/// lacking them (a summary that hid Gemini, under Gemini demand).
fn demand_state(a: &AccountCapacity, shares: &BTreeMap<String, f64>) -> Option<AccountState> {
    if is_resting(a.routing_priority, a.state)
        || matches!(
            a.state,
            AccountState::Disabled | AccountState::NeedsSignin | AccountState::Locked
        )
    {
        return None;
    }
    let fams = demanded_families(a, shares);
    if fams.is_empty() {
        return (account_missing_share(a, shares) > 0.0).then_some(AccountState::GroupSpent);
    }
    let week_room = |f: &FamilyCapacity| f.week_left_pct.is_none_or(|w| w > 0.0);
    Some(if fams.iter().all(|(f, _)| !week_room(f)) {
        AccountState::WeekSpent
    } else if fams.iter().all(|(f, _)| family_flagged(f) || !week_room(f))
        && fams.iter().any(|(f, _)| family_flagged(f) && week_room(f))
    {
        AccountState::GroupSpent
    } else if fams.iter().any(|(f, _)| f.usable_now_pct > 0.0) {
        AccountState::Ready
    } else {
        AccountState::Waiting5h
    })
}

/// The next moment `a` gains capacity for a demanded family: `(at, share of
/// the account it adds, state it leaves)`. A family weighs by its share of
/// demand; a flagged family stays blocked. A locked account unlocks no
/// earlier than its lock ends.
fn demand_unlock(
    a: &AccountCapacity,
    shares: &BTreeMap<String, f64>,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, f64, AccountState)> {
    if is_resting(a.routing_priority, a.state)
        || matches!(a.state, AccountState::Disabled | AccountState::NeedsSignin)
    {
        return None;
    }
    let lock = match a.state {
        AccountState::Locked => Some(a.unlock_at?),
        _ => None,
    };
    let demanded = demanded_families(a, shares);
    let w: f64 = demanded.iter().map(|(_, s)| s).sum();
    if w <= 0.0 {
        return None;
    }
    let mut events: Vec<(DateTime<Utc>, f64, AccountState)> = Vec::new();
    for (f, s) in demanded {
        if family_flagged(f) {
            continue;
        }
        let week_room = f.week_left_pct.is_none_or(|w| w > 0.0);
        let refill = if f.usable_now_pct > 0.0 {
            None
        } else if !week_room {
            // Its week refills, with what its 5h window holds by then.
            f.week_resets_at.map(|t| {
                let short = if f.short_resets_at.is_some_and(|r| r <= t) {
                    100.0
                } else {
                    f.short_left_pct.unwrap_or(100.0)
                };
                (t, short, AccountState::WeekSpent)
            })
        } else {
            f.short_resets_at
                .map(|t| (t, f.week_left_pct.unwrap_or(100.0), AccountState::Waiting5h))
        };
        let event = match (lock, refill) {
            (Some(until), Some((t, v, _))) => Some((t.max(until), v, AccountState::Locked)),
            (Some(until), None) => Some((until, f.usable_now_pct, AccountState::Locked)),
            (None, r) => r,
        };
        if let Some((t, v, k)) = event {
            let v = v.clamp(0.0, 100.0);
            if t > now && v > 0.0 {
                events.push((t, s / w * v, k));
            }
        }
    }
    let first = events.iter().map(|e| e.0).min()?;
    let adds: f64 = events.iter().filter(|e| e.0 <= first).map(|e| e.1).sum();
    let kind = if a.state == AccountState::Ready {
        events.iter().find(|e| e.0 == first).map(|e| e.2)?
    } else {
        a.state
    };
    Some((first, adds, kind))
}

fn provider_capacity(
    p: SubscriptionProvider,
    accounts: &[AccountCapacity],
    runway: &[RunwaySummary],
    now: DateTime<Utc>,
    family_demand: Option<&BTreeMap<String, f64>>,
) -> ProviderCapacity {
    let mine: Vec<&AccountCapacity> = accounts.iter().filter(|a| a.provider == p).collect();
    let enabled: Vec<&AccountCapacity> = mine.iter().copied().filter(|a| a.enabled).collect();
    // Family demand counts only on a provider whose accounts report families.
    let shares = family_demand.filter(|s| {
        s.values().any(|v| v.is_finite() && *v > 0.0)
            && enabled.iter().any(|a| !a.families.is_empty())
    });
    // With family demand, an account's ready / waiting / spent count follows
    // the families that carry it, as the usable and weekly figures do.
    let mut counts = StateCounts::default();
    for a in &mine {
        match shares
            .filter(|_| a.enabled)
            .and_then(|s| demand_state(a, s))
        {
            Some(state) if state != a.state => {
                let mut d = (*a).clone();
                d.state = state;
                d.low = d.low && state == AccountState::Ready;
                counts.add(&d);
            }
            _ => counts.add(a),
        }
    }
    let read = |a: &AccountCapacity| -> (f64, f64) {
        shares.and_then(|s| demand_read(a, s)).unwrap_or((
            a.usable_now_pct,
            a.week_left_pct.unwrap_or(a.usable_now_pct),
        ))
    };
    let total_weight: f64 = enabled.iter().map(|a| a.tier_weight).sum();
    // Under family demand, a polled account reporting none of the demanded
    // families and provably lacking one cannot serve it: it stays out of the
    // pool's usable and weekly figures instead of lending them its other
    // families' quota.
    let in_pool = |a: &AccountCapacity| match shares {
        Some(s) => !serves_no_demand(a, s),
        None => true,
    };
    let pool: Vec<&AccountCapacity> = enabled.iter().copied().filter(|a| in_pool(a)).collect();
    let pool_weight: f64 = pool.iter().map(|a| a.tier_weight).sum();
    let (usable, week) = if pool_weight > 0.0 {
        let (u, w) = pool.iter().fold((0.0, 0.0), |(u, w), a| {
            let (au, aw) = read(a);
            (u + a.tier_weight * au, w + a.tier_weight * aw)
        });
        (u / pool_weight, w / pool_weight)
    } else {
        (0.0, 0.0)
    };
    let unlock_of = |a: &AccountCapacity| -> Option<(DateTime<Utc>, f64, AccountState)> {
        match shares {
            Some(s) if !a.families.is_empty() => demand_unlock(a, s, now),
            _ => (a.unlock_adds_pct > 0.0)
                .then_some(a.unlock_at)
                .flatten()
                .map(|t| (t, a.unlock_adds_pct, a.state)),
        }
    };
    let next_unlock = enabled
        .iter()
        .filter_map(|a| unlock_of(a).filter(|(t, _, _)| *t > now).map(|u| (u, *a)))
        .min_by(|((ta, ..), a), ((tb, ..), b)| ta.cmp(tb).then(a.account_id.cmp(&b.account_id)))
        .map(|((at, adds, kind), a)| NextUnlock {
            at,
            account_id: a.account_id.clone(),
            account_label: a.label.clone(),
            kind,
            adds_account_pct: round1(adds),
            adds_pool_pct: if pool_weight > 0.0 {
                round1(adds * a.tier_weight / pool_weight)
            } else {
                0.0
            },
        });
    // A family an enabled account reports is named with the share it
    // carries there (flagship Gemini folded onto `gemini` as served). When
    // none reports a demanded family (a Workspace-only fleet under leftover
    // Claude + GPT demand), the demand itself names it.
    let active_group = shares.and_then(|s| {
        enabled
            .iter()
            .flat_map(|a| demanded_families(a, s))
            .filter(|(_, v)| *v >= ACTIVE_GROUP_SHARE)
            .max_by(|(fa, va), (fb, vb)| {
                va.partial_cmp(vb)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(fb.family.cmp(&fa.family))
            })
            .map(|(f, _)| f.family.to_ascii_lowercase())
            .or_else(|| {
                (p == SubscriptionProvider::Antigravity)
                    .then(|| demand_group(&enabled, s))
                    .flatten()
            })
    });
    let calibration_source = enabled
        .iter()
        .map(|a| a.calibration_source)
        .max_by_key(|s| source_rank(*s))
        .unwrap_or(CalibrationSource::Nominal);
    let r = runway.iter().find(|r| r.provider == p);
    ProviderCapacity {
        provider: p,
        total_weight,
        usable_now_pct: round1(usable),
        week_left_pct: round1(week),
        trapped_week_pct: round1((week - usable).max(0.0)),
        counts,
        next_unlock,
        calibrated: calibration_source == CalibrationSource::Measured,
        calibration_source,
        dry_at: r.and_then(|r| r.runs_dry_at),
        dry_at_with_resets: r.and_then(|r| r.runs_dry_at_with_resets),
        days_runway: r.map(|r| r.days_runway),
        days_runway_with_resets: r.map(|r| r.days_runway_with_resets),
        has_demand: r.is_some_and(|r| r.has_demand),
        model_groups: model_groups(p, &enabled),
        active_group,
    }
}

fn model_groups(p: SubscriptionProvider, enabled: &[&AccountCapacity]) -> Vec<ModelGroupCapacity> {
    // group -> [(weight, usable, week_left, ready, exhausted, resets)]
    type Row = (f64, f64, f64, bool, bool, Option<DateTime<Utc>>);
    let mut groups: BTreeMap<String, Vec<Row>> = BTreeMap::new();
    for a in enabled {
        let serving =
            matches!(a.state, AccountState::Ready) && !is_resting(a.routing_priority, a.state);
        for c in &a.scoped_caps {
            let usable = if serving && c.eligible {
                a.usable_now_pct.min(c.left_pct)
            } else {
                0.0
            };
            groups
                .entry(c.scope.to_ascii_lowercase())
                .or_default()
                .push((
                    a.tier_weight,
                    usable,
                    c.left_pct,
                    usable > 0.0,
                    !c.eligible,
                    c.resets_at,
                ));
        }
        for f in &a.families {
            let usable = if serving { f.usable_now_pct } else { 0.0 };
            groups
                .entry(f.family.to_ascii_lowercase())
                .or_default()
                .push((
                    a.tier_weight,
                    usable,
                    f.week_left_pct.unwrap_or(usable),
                    usable > 0.0,
                    !f.eligible,
                    f.short_resets_at.into_iter().chain(f.week_resets_at).min(),
                ));
        }
    }
    groups
        .into_iter()
        .map(|(group, rows)| {
            let w: f64 = rows.iter().map(|r| r.0).sum();
            let avg = |f: fn(&Row) -> f64| {
                if w > 0.0 {
                    round1(rows.iter().map(|r| r.0 * f(r)).sum::<f64>() / w)
                } else {
                    0.0
                }
            };
            ModelGroupCapacity {
                provider: p,
                accounts: rows.len(),
                ready_accounts: rows.iter().filter(|r| r.3).count(),
                exhausted_accounts: rows.iter().filter(|r| r.4).count(),
                usable_now_pct: avg(|r| r.1),
                week_left_pct: avg(|r| r.2),
                next_reset_at: rows.iter().filter_map(|r| r.5).min(),
                group,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};
    use pill_router_core::quota::BucketKey;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 2, 12, 0, 0).unwrap()
    }

    fn acct(id: &str, provider: SubscriptionProvider, tier: &str) -> AccountConfig {
        AccountConfig {
            id: id.into(),
            provider,
            label: format!("{id} label"),
            enabled: true,
            http_oauth_enabled: false,
            plan_tier: tier.into(),
            priority: 0,
            weight: 1,
        }
    }

    fn bucket(
        kind: BucketKind,
        scope: Option<&str>,
        used: f64,
        reset_in_h: Option<i64>,
    ) -> QuotaBucket {
        let key = match scope {
            Some(s) => BucketKey::scoped(kind, s),
            None => BucketKey::new(kind),
        };
        QuotaBucket::new(key, used, reset_in_h.map(|h| t0() + Duration::hours(h)))
    }

    fn quota(id: &str, provider: SubscriptionProvider, buckets: Vec<QuotaBucket>) -> AccountQuota {
        let mut q = AccountQuota::new(id, provider, t0());
        q.buckets = buckets;
        q
    }

    fn std_quota(
        id: &str,
        used5: f64,
        r5: Option<i64>,
        used7: f64,
        r7: Option<i64>,
    ) -> AccountQuota {
        quota(
            id,
            SubscriptionProvider::ClaudeCode,
            vec![
                bucket(BucketKind::FiveHour, None, used5, r5),
                bucket(BucketKind::SevenDay, None, used7, r7),
            ],
        )
    }

    fn run(input: &PlannerInput) -> PoolCapacitySnapshot {
        compute_capacity(
            input,
            &Calibration::default(),
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
    }

    fn input(accounts: Vec<AccountConfig>, quotas: Vec<AccountQuota>) -> PlannerInput {
        let mut i = PlannerInput::new(t0());
        i.accounts = accounts;
        i.quotas = quotas;
        i
    }

    #[test]
    fn bug_case_tightest_window_and_trapped_week() {
        let cc = SubscriptionProvider::ClaudeCode;
        let i = input(
            vec![acct("a", cc, "pro"), acct("b", cc, "pro")],
            vec![
                // 5h fresh, week spent (resets in 3 days).
                std_quota("a", 0.0, Some(4), 100.0, Some(72)),
                // 5h full (resets in 2h), half the week left.
                std_quota("b", 100.0, Some(2), 50.0, Some(100)),
            ],
        );
        let snap = run(&i);
        let p = snap.provider(cc).unwrap();
        assert_eq!(p.usable_now_pct, 0.0);
        assert_eq!(p.week_left_pct, 25.0);
        assert_eq!(p.trapped_week_pct, 25.0);
        assert_eq!(p.counts.ready, 0);
        assert_eq!(p.counts.waiting_5h, 1);
        assert_eq!(p.counts.week_spent, 1);
        let next = p.next_unlock.as_ref().unwrap();
        assert_eq!(next.account_id, "b");
        assert_eq!(next.kind, AccountState::Waiting5h);
        assert_eq!(next.at, t0() + Duration::hours(2));
        assert_eq!(next.adds_account_pct, 50.0);
        assert_eq!(next.adds_pool_pct, 25.0);
        let a = snap.account("a").unwrap();
        assert_eq!(a.state, AccountState::WeekSpent);
        assert_eq!(a.unlock_at, Some(t0() + Duration::hours(72)));
        assert_eq!(a.unlock_adds_pct, 100.0);
        let b = snap.account("b").unwrap();
        assert_eq!(b.usable_now_pct, 0.0);
        assert_eq!(b.trapped_week_pct, 50.0);
        assert_eq!(b.binding.as_deref(), Some("five_hour"));
    }

    #[test]
    fn tier_weighting_max_20x_vs_pro() {
        let cc = SubscriptionProvider::ClaudeCode;
        let i = input(
            vec![acct("big", cc, "max_20x"), acct("small", cc, "pro")],
            vec![
                std_quota("big", 0.0, Some(3), 0.0, Some(100)),
                std_quota("small", 100.0, Some(3), 0.0, Some(100)),
            ],
        );
        let p = run(&i).providers[0].clone();
        assert_eq!(p.total_weight, 21.0);
        // 20 * 100 / 21
        assert_eq!(p.usable_now_pct, round1(2000.0 / 21.0));
        assert_eq!(p.week_left_pct, 100.0);
        let next = p.next_unlock.unwrap();
        assert_eq!(next.account_id, "small");
        assert_eq!(next.adds_pool_pct, round1(100.0 / 21.0));
    }

    #[test]
    fn expired_reset_counts_as_fresh() {
        let cc = SubscriptionProvider::ClaudeCode;
        let i = input(
            vec![acct("a", cc, "pro")],
            vec![std_quota("a", 100.0, Some(-1), 80.0, Some(0))],
        );
        let snap = run(&i);
        let a = snap.account("a").unwrap();
        assert_eq!(a.state, AccountState::Ready);
        assert_eq!(a.short_left_pct, Some(100.0));
        assert_eq!(a.week_left_pct, Some(100.0));
        assert_eq!(a.short_resets_at, None);
        assert_eq!(a.week_resets_at, None);
        assert_eq!(a.usable_now_pct, 100.0);
    }

    #[test]
    fn states_follow_precedence_order() {
        let cc = SubscriptionProvider::ClaudeCode;
        let mut disabled = acct("disabled", cc, "pro");
        disabled.enabled = false;
        let mut signin_q = std_quota("signin", 0.0, Some(3), 0.0, Some(10));
        signin_q.needs_signin = true;
        let mut valid_q = std_quota("validation", 0.0, Some(3), 0.0, Some(10));
        valid_q.validation_required = true;
        // Locked and also week spent: the lock wins.
        let locked_q = std_quota("locked", 100.0, Some(3), 100.0, Some(10));
        let mut group_q = std_quota("group", 0.0, Some(3), 40.0, Some(10));
        group_q.buckets[1].eligible = false;
        group_q.buckets[1].ineligible_reason = Some("PLAN_BLOCKED".into());
        let i = input(
            vec![
                disabled,
                acct("signin", cc, "pro"),
                acct("validation", cc, "pro"),
                acct("locked", cc, "pro"),
                acct("spent", cc, "pro"),
                acct("group", cc, "pro"),
                acct("waiting", cc, "pro"),
                acct("ready", cc, "pro"),
            ],
            vec![
                // Disabled beats a needs-sign-in flag.
                {
                    let mut q = std_quota("disabled", 0.0, None, 0.0, None);
                    q.needs_signin = true;
                    q
                },
                signin_q,
                valid_q,
                locked_q,
                // Week spent beats a full 5h window.
                std_quota("spent", 100.0, Some(1), 100.0, Some(10)),
                group_q,
                std_quota("waiting", 100.0, Some(1), 30.0, Some(10)),
                std_quota("ready", 20.0, Some(1), 30.0, Some(10)),
            ],
        );
        let mut locks = BTreeMap::new();
        locks.insert("locked".to_string(), t0() + Duration::minutes(30));
        // An expired lock is ignored.
        locks.insert("ready".to_string(), t0() - Duration::minutes(1));
        let snap = compute_capacity(&i, &Calibration::default(), &[], &locks, &BTreeMap::new());
        let state = |id: &str| snap.account(id).unwrap().state;
        assert_eq!(state("disabled"), AccountState::Disabled);
        assert_eq!(state("signin"), AccountState::NeedsSignin);
        assert_eq!(state("validation"), AccountState::NeedsSignin);
        assert_eq!(state("locked"), AccountState::Locked);
        assert_eq!(state("spent"), AccountState::WeekSpent);
        assert_eq!(state("group"), AccountState::GroupSpent);
        assert_eq!(state("waiting"), AccountState::Waiting5h);
        assert_eq!(state("ready"), AccountState::Ready);
        let locked = snap.account("locked").unwrap();
        assert_eq!(locked.unlock_at, Some(t0() + Duration::minutes(30)));
        assert_eq!(locked.usable_now_pct, 0.0);
        assert_eq!(locked.binding.as_deref(), Some("lock"));
        let d = snap.account("disabled").unwrap();
        assert_eq!(d.trapped_week_pct, 0.0);
        let s = snap.account("signin").unwrap();
        assert_eq!(s.usable_now_pct, 0.0);
        assert_eq!(s.trapped_week_pct, 100.0);
        let c = snap.providers[0].counts;
        assert_eq!(c.total, 8);
        assert_eq!(c.enabled, 7);
        assert_eq!(
            (
                c.disabled,
                c.needs_signin,
                c.locked,
                c.week_spent,
                c.group_spent,
                c.waiting_5h,
                c.ready
            ),
            (1, 2, 1, 1, 1, 1, 1)
        );
        // Ordering of the enum is the precedence order.
        let mut all = [
            AccountState::Ready,
            AccountState::Waiting5h,
            AccountState::GroupSpent,
            AccountState::WeekSpent,
            AccountState::Locked,
            AccountState::NeedsSignin,
            AccountState::Disabled,
        ];
        all.sort();
        assert_eq!(all[0], AccountState::Disabled);
        assert_eq!(all[6], AccountState::Ready);
        assert_eq!(
            serde_json::to_value(AccountState::Waiting5h).unwrap(),
            "waiting_5h"
        );
    }

    #[test]
    fn low_is_one_to_five_percent_usable() {
        let cc = SubscriptionProvider::ClaudeCode;
        let cases = [(99.0, true), (95.0, true), (94.9, false), (100.0, false)];
        for (used5, low) in cases {
            let i = input(
                vec![acct("a", cc, "pro")],
                vec![std_quota("a", used5, Some(2), 10.0, Some(50))],
            );
            let a = run(&i).accounts[0].clone();
            assert_eq!(a.low, low, "used5={used5}");
        }
        // Unpolled accounts are routable but never flagged low.
        let i = input(vec![acct("a", cc, "pro")], vec![]);
        let a = run(&i).accounts[0].clone();
        assert!(!a.quota_known);
        assert_eq!(a.state, AccountState::Ready);
        assert_eq!(a.usable_now_pct, 0.0);
        assert!(!a.low);
    }

    #[test]
    fn antigravity_families_average_and_wait() {
        let ag = SubscriptionProvider::Antigravity;
        let fam = |f: &str, u5: f64, r5: i64, u7: f64| {
            vec![
                bucket(BucketKind::FamilyFiveHour, Some(f), u5, Some(r5)),
                bucket(BucketKind::FamilySevenDay, Some(f), u7, Some(120)),
            ]
        };
        let mut b = fam("claude_gpt", 100.0, 3, 60.0);
        b.extend(fam("gemini", 100.0, 1, 20.0));
        let i = input(vec![acct("ag", ag, "")], vec![quota("ag", ag, b)]);
        let snap = run(&i);
        let a = snap.account("ag").unwrap();
        assert_eq!(a.state, AccountState::Waiting5h);
        assert_eq!(a.families.len(), 2);
        assert_eq!(a.usable_now_pct, 0.0);
        assert_eq!(a.week_left_pct, Some(60.0));
        assert_eq!(a.trapped_week_pct, 60.0);
        // gemini refills first and adds its 80% weekly room over two families.
        assert_eq!(a.unlock_at, Some(t0() + Duration::hours(1)));
        assert_eq!(a.unlock_adds_pct, 40.0);
        assert_eq!(a.exhausted_scopes.len(), 2);
        let p = snap.provider(ag).unwrap();
        assert_eq!(p.model_groups.len(), 2);

        // One spent family keeps the account ready.
        let mut b = fam("claude_gpt", 0.0, 3, 100.0);
        b.extend(fam("gemini", 10.0, 1, 50.0));
        let i = input(vec![acct("ag", ag, "")], vec![quota("ag", ag, b)]);
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.state, AccountState::Ready);
        assert_eq!(a.exhausted_scopes, vec!["claude_gpt".to_string()]);
        assert_eq!(a.usable_now_pct, 25.0);
        assert_eq!(a.binding.as_deref(), Some("family_seven_day:claude_gpt"));

        // Every family's week spent.
        let mut b = fam("claude_gpt", 0.0, 3, 100.0);
        b.extend(fam("gemini", 0.0, 1, 100.0));
        let i = input(vec![acct("ag", ag, "")], vec![quota("ag", ag, b)]);
        assert_eq!(run(&i).accounts[0].state, AccountState::WeekSpent);

        // Every family flagged ineligible with weekly room: group spent.
        let mut b = fam("claude_gpt", 0.0, 3, 10.0);
        b.extend(fam("gemini", 0.0, 1, 10.0));
        for x in &mut b {
            x.eligible = false;
        }
        let i = input(vec![acct("ag", ag, "")], vec![quota("ag", ag, b)]);
        assert_eq!(run(&i).accounts[0].state, AccountState::GroupSpent);
    }

    #[test]
    fn claude_scoped_weekly_caps() {
        let cc = SubscriptionProvider::ClaudeCode;
        let mut q = std_quota("a", 10.0, Some(2), 30.0, Some(90));
        let mut opus = bucket(BucketKind::ScopedWeekly, Some("opus"), 100.0, Some(40));
        opus.allowance_of_weekly = Some(0.5);
        q.buckets.push(opus);
        q.buckets.push(bucket(
            BucketKind::ScopedWeekly,
            Some("fable"),
            25.0,
            Some(40),
        ));
        let i = input(vec![acct("a", cc, "max_5x")], vec![q]);
        let snap = run(&i);
        let a = snap.account("a").unwrap();
        assert_eq!(a.state, AccountState::Ready);
        assert_eq!(a.scoped_caps.len(), 2);
        assert_eq!(a.exhausted_scopes, vec!["opus".to_string()]);
        let opus = a.scoped_caps.iter().find(|c| c.scope == "opus").unwrap();
        assert!(!opus.eligible);
        assert_eq!(opus.ineligible_reason.as_deref(), Some("EXHAUSTED"));
        let fable = a.scoped_caps.iter().find(|c| c.scope == "fable").unwrap();
        assert_eq!(fable.left_pct, 75.0);
        assert!(fable.eligible);
        let groups = &snap.providers[0].model_groups;
        let g = groups.iter().find(|g| g.group == "opus").unwrap();
        assert_eq!(g.exhausted_accounts, 1);
        assert_eq!(g.usable_now_pct, 0.0);
        let g = groups.iter().find(|g| g.group == "fable").unwrap();
        assert_eq!(g.usable_now_pct, 70.0);
    }

    #[test]
    fn calibrated_only_when_measured() {
        let cc = SubscriptionProvider::ClaudeCode;
        let i = input(vec![acct("a", cc, "pro")], vec![]);
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.calibration_source, CalibrationSource::Nominal);
        assert!(!a.calibrated);
        // Measured samples for the tier make it calibrated.
        let samples: Vec<crate::calibration::CalibrationSample> = (0..6)
            .map(|k| crate::calibration::CalibrationSample {
                account_id: "a".into(),
                tier_key: tier_key(cc, "pro"),
                kind: WindowKind::SevenDay,
                scope: None,
                spent_usd: 50.0 + k as f64 * 10.0,
                utilization_frac: 0.25 + k as f64 * 0.05,
                observed_at: t0() - Duration::hours(10 - k),
                window_opened: None,
            })
            .collect();
        let cal = Calibration::from_samples(&samples);
        let snap = compute_capacity(&i, &cal, &[], &BTreeMap::new(), &BTreeMap::new());
        let a = &snap.accounts[0];
        assert_eq!(a.calibration_source, CalibrationSource::Measured);
        assert!(a.calibrated);
        assert!(snap.providers[0].calibrated);
        // Another tier borrows the measured ratio: never reported as calibrated.
        let other = input(vec![acct("b", cc, "max_5x")], vec![]);
        let snap = compute_capacity(&other, &cal, &[], &BTreeMap::new(), &BTreeMap::new());
        assert_eq!(
            snap.accounts[0].calibration_source,
            CalibrationSource::Borrowed
        );
        assert!(!snap.accounts[0].calibrated);
    }

    #[test]
    fn route_ranks_and_runway_carry_through() {
        let cc = SubscriptionProvider::ClaudeCode;
        let i = input(vec![acct("a", cc, "pro")], vec![]);
        let mut ranks = BTreeMap::new();
        ranks.insert("a".to_string(), 0usize);
        let runway = vec![RunwaySummary {
            provider: cc,
            days_runway: 2.5,
            runs_dry_at: Some(t0() + Duration::hours(60)),
            days_runway_with_resets: 4.0,
            runs_dry_at_with_resets: None,
            hours_gained: 0.0,
            api_usd_saved: 0.0,
            reason: String::new(),
            has_demand: true,
            horizon_days: 14.0,
        }];
        let snap = compute_capacity(
            &i,
            &Calibration::default(),
            &runway,
            &BTreeMap::new(),
            &ranks,
        );
        assert_eq!(snap.accounts[0].route_rank, Some(0));
        let p = &snap.providers[0];
        assert_eq!(p.days_runway, Some(2.5));
        assert!(p.has_demand);
        assert_eq!(p.dry_at, Some(t0() + Duration::hours(60)));
    }

    #[test]
    fn several_spent_windows_unlock_at_the_latest_reset() {
        let cx = SubscriptionProvider::Codex;
        let codex = |buckets: Vec<QuotaBucket>| quota("cx", cx, buckets);
        let snap = |buckets: Vec<QuotaBucket>| {
            run(&input(vec![acct("cx", cx, "plus")], vec![codex(buckets)]))
        };

        // A spent cap resetting before a full 5h window: the account comes
        // back at the 5h reset, bounded by the week, not at the cap's.
        let s = snap(vec![
            bucket(BucketKind::FiveHour, None, 100.0, Some(5)),
            bucket(BucketKind::SevenDay, None, 40.0, Some(100)),
            bucket(BucketKind::SpendCap, None, 100.0, Some(2)),
        ]);
        let a = s.accounts[0].clone();
        assert_eq!(a.state, AccountState::GroupSpent);
        assert_eq!(a.unlock_at, Some(t0() + Duration::hours(5)));
        assert_eq!(a.unlock_adds_pct, 60.0);
        let next = s.provider(cx).unwrap().next_unlock.clone().unwrap();
        assert_eq!(next.at, t0() + Duration::hours(5));
        assert_eq!(next.adds_account_pct, 60.0);

        // Week and cap spent, the cap with no known reset: no unlock time.
        let s = snap(vec![
            bucket(BucketKind::FiveHour, None, 20.0, Some(2)),
            bucket(BucketKind::SevenDay, None, 100.0, Some(30)),
            bucket(BucketKind::SpendCap, None, 100.0, None),
        ]);
        let a = s.accounts[0].clone();
        assert_eq!(a.state, AccountState::WeekSpent);
        assert_eq!(a.unlock_at, None);
        assert_eq!(a.unlock_adds_pct, 0.0);
        assert!(s.provider(cx).unwrap().next_unlock.is_none());

        // Week and cap spent, the cap resetting later: its reset unlocks,
        // with whatever the 5h window holds by then.
        let s = snap(vec![
            bucket(BucketKind::FiveHour, None, 20.0, None),
            bucket(BucketKind::SevenDay, None, 100.0, Some(30)),
            bucket(BucketKind::SpendCap, None, 100.0, Some(50)),
        ]);
        let a = s.accounts[0].clone();
        assert_eq!(a.state, AccountState::WeekSpent);
        assert_eq!(a.unlock_at, Some(t0() + Duration::hours(50)));
        assert_eq!(a.unlock_adds_pct, 80.0);

        // 5h and week both spent, the 5h resetting after the week.
        let cc = SubscriptionProvider::ClaudeCode;
        let i = input(
            vec![acct("a", cc, "pro")],
            vec![std_quota("a", 100.0, Some(4), 100.0, Some(2))],
        );
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.state, AccountState::WeekSpent);
        assert_eq!(a.unlock_at, Some(t0() + Duration::hours(4)));
        assert_eq!(a.unlock_adds_pct, 100.0);
    }

    #[test]
    fn exhausted_spend_cap_blocks_with_weekly_room() {
        let cx = SubscriptionProvider::Codex;
        let spend =
            |used: f64, reset_h: i64| bucket(BucketKind::SpendCap, None, used, Some(reset_h));
        let codex = |buckets: Vec<QuotaBucket>| quota("cx", cx, buckets);
        let five = || bucket(BucketKind::FiveHour, None, 20.0, Some(2));
        let week = |used: f64| bucket(BucketKind::SevenDay, None, used, Some(100));

        // Spend cap spent, 60% of the week left: nothing usable until the
        // cap resets, and the week's room is trapped behind it.
        let i = input(
            vec![acct("cx", cx, "plus")],
            vec![codex(vec![five(), week(40.0), spend(100.0, 30)])],
        );
        let snap = run(&i);
        let a = snap.account("cx").unwrap();
        assert_eq!(a.state, AccountState::GroupSpent);
        assert_eq!(a.usable_now_pct, 0.0);
        assert_eq!(a.binding.as_deref(), Some("spend_cap"));
        assert_eq!(a.week_left_pct, Some(60.0));
        assert_eq!(a.trapped_week_pct, 60.0);
        assert_eq!(a.unlock_at, Some(t0() + Duration::hours(30)));
        // The 5h window refills first, so the week bounds the unlock.
        assert_eq!(a.unlock_adds_pct, 60.0);
        let next = snap.provider(cx).unwrap().next_unlock.clone().unwrap();
        assert_eq!(next.at, t0() + Duration::hours(30));
        assert_eq!(next.kind, AccountState::GroupSpent);
        assert_eq!(next.adds_account_pct, 60.0);
        assert_eq!(next.adds_pool_pct, 60.0);

        // A partly used cap bounds usable when it is the tightest window.
        let i = input(
            vec![acct("cx", cx, "plus")],
            vec![codex(vec![five(), week(40.0), spend(70.0, 30)])],
        );
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.state, AccountState::Ready);
        assert_eq!(a.usable_now_pct, 30.0);
        assert_eq!(a.binding.as_deref(), Some("spend_cap"));
        assert_eq!(a.trapped_week_pct, 30.0);

        // Week and cap both spent: week spent, unlocked by the later reset.
        let i = input(
            vec![acct("cx", cx, "plus")],
            vec![codex(vec![five(), week(100.0), spend(100.0, 30)])],
        );
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.state, AccountState::WeekSpent);
        assert_eq!(a.unlock_at, Some(t0() + Duration::hours(100)));

        // A cap flagged ineligible without being spent: blocked, no unlock.
        let mut flagged = spend(10.0, 30);
        flagged.eligible = false;
        let i = input(
            vec![acct("cx", cx, "plus")],
            vec![codex(vec![five(), week(40.0), flagged])],
        );
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.state, AccountState::GroupSpent);
        assert_eq!(a.unlock_at, None);
        assert_eq!(a.trapped_week_pct, 60.0);
    }

    #[test]
    fn antigravity_week_spent_unlock_counts_resetting_families() {
        let ag = SubscriptionProvider::Antigravity;
        let b = vec![
            bucket(
                BucketKind::FamilySevenDay,
                Some("claude_gpt"),
                100.0,
                Some(50),
            ),
            bucket(BucketKind::FamilySevenDay, Some("gemini"), 100.0, Some(120)),
        ];
        let i = input(vec![acct("ag", ag, "")], vec![quota("ag", ag, b)]);
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.state, AccountState::WeekSpent);
        assert_eq!(a.unlock_at, Some(t0() + Duration::hours(50)));
        // One family of two comes back at the first weekly reset.
        assert_eq!(a.unlock_adds_pct, 50.0);

        // Both reset together: the whole account comes back.
        let b = vec![
            bucket(
                BucketKind::FamilySevenDay,
                Some("claude_gpt"),
                100.0,
                Some(50),
            ),
            bucket(BucketKind::FamilySevenDay, Some("gemini"), 100.0, Some(50)),
        ];
        let i = input(vec![acct("ag", ag, "")], vec![quota("ag", ag, b)]);
        assert_eq!(run(&i).accounts[0].unlock_adds_pct, 100.0);
    }

    #[test]
    fn antigravity_flagged_family_is_never_the_next_unlock() {
        let ag = SubscriptionProvider::Antigravity;
        let mut flagged = bucket(
            BucketKind::FamilyFiveHour,
            Some("claude_gpt"),
            100.0,
            Some(1),
        );
        flagged.eligible = false;
        flagged.ineligible_reason = Some("PLAN_BLOCKED".into());
        let b = vec![
            flagged,
            bucket(
                BucketKind::FamilySevenDay,
                Some("claude_gpt"),
                80.0,
                Some(120),
            ),
            bucket(BucketKind::FamilyFiveHour, Some("gemini"), 100.0, Some(3)),
            bucket(BucketKind::FamilySevenDay, Some("gemini"), 60.0, Some(120)),
        ];
        let i = input(vec![acct("ag", ag, "")], vec![quota("ag", ag, b)]);
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.state, AccountState::Waiting5h);
        assert_eq!(a.unlock_at, Some(t0() + Duration::hours(3)));
        assert_eq!(a.unlock_adds_pct, 20.0);
    }

    fn week_spent_family(name: &str, reset_in_h: i64, flag: Option<&str>) -> QuotaBucket {
        let mut b = bucket(
            BucketKind::FamilySevenDay,
            Some(name),
            100.0,
            Some(reset_in_h),
        );
        if let Some(reason) = flag {
            b.eligible = false;
            b.ineligible_reason = Some(reason.into());
        }
        b
    }

    #[test]
    fn antigravity_week_spent_unlock_skips_flagged_families() {
        let ag = SubscriptionProvider::Antigravity;
        // The flagged family's week refills first but it stays blocked.
        let b = vec![
            week_spent_family("claude_gpt", 50, Some("VALIDATION_REQUIRED")),
            week_spent_family("gemini", 120, None),
        ];
        let i = input(vec![acct("ag", ag, "")], vec![quota("ag", ag, b)]);
        let snap = run(&i);
        let a = snap.account("ag").unwrap();
        assert_eq!(a.state, AccountState::WeekSpent);
        assert_eq!(a.unlock_at, Some(t0() + Duration::hours(120)));
        assert_eq!(a.unlock_adds_pct, 50.0);
        let next = snap.provider(ag).unwrap().next_unlock.clone().unwrap();
        assert_eq!(next.at, t0() + Duration::hours(120));
        assert_eq!(next.adds_account_pct, 50.0);

        // Every family flagged: nothing comes back on its own.
        let b = vec![
            week_spent_family("claude_gpt", 50, Some("VALIDATION_REQUIRED")),
            week_spent_family("gemini", 120, Some("PLAN_BLOCKED")),
        ];
        let i = input(vec![acct("ag", ag, "")], vec![quota("ag", ag, b)]);
        let snap = run(&i);
        let a = snap.account("ag").unwrap();
        assert_eq!(a.state, AccountState::WeekSpent);
        assert_eq!(a.unlock_at, None);
        assert_eq!(a.unlock_adds_pct, 0.0);
        assert!(snap.provider(ag).unwrap().next_unlock.is_none());
    }

    #[test]
    fn antigravity_week_spent_unlock_bounded_by_5h_window() {
        let ag = SubscriptionProvider::Antigravity;
        // gemini's week refills at +50h but its 5h window stays 70% spent
        // until +60h: it comes back with 30%, over two families.
        let b = vec![
            week_spent_family("claude_gpt", 120, None),
            week_spent_family("gemini", 50, None),
            bucket(BucketKind::FamilyFiveHour, Some("gemini"), 70.0, Some(60)),
        ];
        let i = input(vec![acct("ag", ag, "")], vec![quota("ag", ag, b)]);
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.state, AccountState::WeekSpent);
        assert_eq!(a.unlock_at, Some(t0() + Duration::hours(50)));
        assert_eq!(a.unlock_adds_pct, 15.0);

        // A 5h window refilling by the weekly reset does not bound it.
        let b = vec![
            week_spent_family("claude_gpt", 120, None),
            week_spent_family("gemini", 50, None),
            bucket(BucketKind::FamilyFiveHour, Some("gemini"), 70.0, Some(2)),
        ];
        let i = input(vec![acct("ag", ag, "")], vec![quota("ag", ag, b)]);
        assert_eq!(run(&i).accounts[0].unlock_adds_pct, 50.0);
    }

    #[test]
    fn no_weekly_window_traps_nothing() {
        let cc = SubscriptionProvider::ClaudeCode;
        let q = quota(
            "a",
            cc,
            vec![bucket(BucketKind::FiveHour, None, 100.0, Some(2))],
        );
        let i = input(vec![acct("a", cc, "pro")], vec![q]);
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.state, AccountState::Waiting5h);
        assert_eq!(a.week_left_pct, None);
        assert_eq!(a.trapped_week_pct, 0.0);

        let mut five = bucket(BucketKind::FiveHour, None, 10.0, Some(2));
        five.eligible = false;
        let i = input(vec![acct("a", cc, "pro")], vec![quota("a", cc, vec![five])]);
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.state, AccountState::GroupSpent);
        assert_eq!(a.trapped_week_pct, 0.0);
    }

    #[test]
    fn low_never_pairs_with_zero_usable() {
        let cc = SubscriptionProvider::ClaudeCode;
        let i = input(
            vec![acct("a", cc, "pro")],
            vec![std_quota("a", 99.96, Some(2), 10.0, Some(50))],
        );
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.usable_now_pct, 0.0);
        assert!(!a.low);
    }

    #[test]
    fn non_finite_tier_weights_keep_pool_shares_finite() {
        let cc = SubscriptionProvider::ClaudeCode;
        let i = input(
            vec![acct("a", cc, "inf"), acct("b", cc, "nan")],
            vec![
                std_quota("a", 10.0, Some(2), 10.0, Some(50)),
                std_quota("b", 30.0, Some(2), 10.0, Some(50)),
            ],
        );
        let p = run(&i).providers[0].clone();
        assert_eq!(p.total_weight, 2.0);
        assert_eq!(p.usable_now_pct, 80.0);
        assert!(p.week_left_pct.is_finite());
    }

    #[test]
    fn unknown_quota_contributes_nothing_usable_or_trapped() {
        let cc = SubscriptionProvider::ClaudeCode;
        let ag = SubscriptionProvider::Antigravity;
        let mut locked = acct("locked", cc, "pro");
        locked.label = "locked".into();
        let i = input(
            vec![
                acct("fresh", cc, "pro"),
                acct("polled", cc, "pro"),
                acct("empty", cc, "pro"),
                locked,
                acct("ag", ag, ""),
            ],
            vec![
                std_quota("polled", 20.0, Some(2), 40.0, Some(50)),
                // A quota record without windows is still unknown.
                quota("empty", cc, vec![]),
            ],
        );
        let mut locks = BTreeMap::new();
        locks.insert("locked".to_string(), t0() + Duration::minutes(30));
        let snap = compute_capacity(&i, &Calibration::default(), &[], &locks, &BTreeMap::new());
        for id in ["fresh", "empty", "ag"] {
            let a = snap.account(id).unwrap();
            assert!(!a.quota_known, "{id}");
            assert_eq!(a.state, AccountState::Ready, "{id}");
            assert_eq!(a.usable_now_pct, 0.0, "{id}");
            assert_eq!(a.trapped_week_pct, 0.0, "{id}");
            assert_eq!(a.binding, None, "{id}");
            assert_eq!(a.unlock_at, None, "{id}");
            assert_eq!(a.unlock_adds_pct, 0.0, "{id}");
            assert!(!a.low, "{id}");
        }
        // A gate on an unknown account adds nothing at unlock either.
        let l = snap.account("locked").unwrap();
        assert_eq!(l.state, AccountState::Locked);
        assert_eq!(l.usable_now_pct, 0.0);
        assert_eq!(l.trapped_week_pct, 0.0);
        assert_eq!(l.unlock_adds_pct, 0.0);
        // The pool counts unpolled accounts at zero, never at 100%.
        let p = snap.provider(cc).unwrap();
        assert_eq!(p.total_weight, 4.0);
        // Only `polled` holds anything: 60 usable of 4 equal weights.
        assert_eq!(p.usable_now_pct, 15.0);
        assert_eq!(p.week_left_pct, 15.0);
        assert!(p.next_unlock.is_none());
        let p = snap.provider(ag).unwrap();
        assert_eq!(p.usable_now_pct, 0.0);
        assert_eq!(p.week_left_pct, 0.0);
    }

    #[test]
    fn resting_accounts_serve_nothing_and_count_as_resting() {
        let cc = SubscriptionProvider::ClaudeCode;
        let ag = SubscriptionProvider::Antigravity;
        let mut off = acct("off", cc, "pro");
        off.enabled = false;
        let mut signin_q = std_quota("signin", 0.0, Some(3), 0.0, Some(10));
        signin_q.needs_signin = true;
        let mut opus = bucket(BucketKind::ScopedWeekly, Some("opus"), 10.0, Some(40));
        opus.allowance_of_weekly = Some(0.5);
        let mut rest_q = std_quota("rest", 10.0, Some(2), 40.0, Some(90));
        rest_q.buckets.push(opus);
        let i = input(
            vec![
                acct("rest", cc, "pro"),
                acct("waiting", cc, "pro"),
                acct("ready", cc, "pro"),
                off,
                acct("signin", cc, "pro"),
                acct("locked", cc, "pro"),
                acct("ag", ag, ""),
            ],
            vec![
                rest_q,
                std_quota("waiting", 100.0, Some(2), 30.0, Some(90)),
                std_quota("ready", 98.0, Some(2), 30.0, Some(90)),
                signin_q,
                std_quota("locked", 0.0, Some(2), 0.0, Some(90)),
                quota(
                    "ag",
                    ag,
                    vec![
                        bucket(BucketKind::FamilyFiveHour, Some("gemini"), 10.0, Some(3)),
                        bucket(BucketKind::FamilySevenDay, Some("gemini"), 50.0, Some(90)),
                    ],
                ),
            ],
        );
        let mut locks = BTreeMap::new();
        locks.insert("locked".to_string(), t0() + Duration::minutes(30));
        let mut prio = BTreeMap::new();
        for id in ["rest", "waiting", "ready", "off", "signin", "locked", "ag"] {
            prio.insert(id.to_string(), RoutingPriority::Rest);
        }
        let snap = compute_capacity_with_priorities(
            &i,
            &Calibration::default(),
            &[],
            &locks,
            &BTreeMap::new(),
            &prio,
        );
        let r = snap.account("rest").unwrap();
        assert_eq!(r.routing_priority, RoutingPriority::Rest);
        // The quota state is kept; nothing is usable and the week is trapped.
        assert_eq!(r.state, AccountState::Ready);
        assert_eq!(r.usable_now_pct, 0.0);
        assert_eq!(r.trapped_week_pct, 60.0);
        assert_eq!(r.binding.as_deref(), Some("rest"));
        assert!(!r.low);
        // A full 5h window on a resting account never makes it the next unlock.
        let w = snap.account("waiting").unwrap();
        assert_eq!(w.state, AccountState::Waiting5h);
        assert_eq!(w.unlock_at, None);
        assert_eq!(w.unlock_adds_pct, 0.0);
        assert_eq!(w.binding.as_deref(), Some("rest"));
        // Would be low at 2% usable; resting accounts never are.
        assert!(!snap.account("ready").unwrap().low);
        // Gates win over rest.
        assert_eq!(snap.account("off").unwrap().state, AccountState::Disabled);
        assert_eq!(snap.account("off").unwrap().binding, None);
        assert_eq!(
            snap.account("signin").unwrap().state,
            AccountState::NeedsSignin
        );
        let l = snap.account("locked").unwrap();
        assert_eq!(l.state, AccountState::Locked);
        assert_eq!(l.binding.as_deref(), Some("lock"));
        assert!(l.unlock_at.is_some());
        let a = snap.account("ag").unwrap();
        assert_eq!(a.usable_now_pct, 0.0);
        assert_eq!(a.trapped_week_pct, 50.0);
        assert_eq!(a.binding.as_deref(), Some("rest"));

        let p = snap.provider(cc).unwrap();
        assert_eq!(p.counts.resting, 3);
        assert_eq!(p.counts.ready, 0);
        assert_eq!(p.counts.waiting_5h, 0);
        assert_eq!(p.counts.disabled, 1);
        assert_eq!(p.counts.needs_signin, 1);
        assert_eq!(p.counts.locked, 1);
        assert_eq!(p.counts.low, 0);
        assert_eq!(p.usable_now_pct, 0.0);
        assert_eq!(
            p.next_unlock.as_ref().map(|n| n.account_id.as_str()),
            Some("locked")
        );
        // A resting account's model groups show nothing usable.
        let g = p.model_groups.iter().find(|g| g.group == "opus").unwrap();
        assert_eq!(g.usable_now_pct, 0.0);
        assert_eq!(g.ready_accounts, 0);
        assert_eq!(snap.provider(ag).unwrap().counts.resting, 1);

        // Without priorities nothing changes, and the field defaults.
        let plain = run(&i);
        let r = plain.account("rest").unwrap();
        assert_eq!(r.routing_priority, RoutingPriority::Normal);
        assert_eq!(r.usable_now_pct, 60.0);
        assert_eq!(plain.provider(cc).unwrap().counts.resting, 0);
        // Older payloads without the new fields still deserialize.
        let mut v = serde_json::to_value(r).unwrap();
        v.as_object_mut().unwrap().remove("routing_priority");
        let back: AccountCapacity = serde_json::from_value(v).unwrap();
        assert_eq!(back.routing_priority, RoutingPriority::Normal);
        let mut c = serde_json::to_value(StateCounts::default()).unwrap();
        c.as_object_mut().unwrap().remove("resting");
        assert_eq!(
            serde_json::from_value::<StateCounts>(c).unwrap(),
            StateCounts::default()
        );
    }

    fn run_with_demand(input: &PlannerInput, shares: &FamilyShares) -> PoolCapacitySnapshot {
        compute_capacity_with_demand(
            input,
            &Calibration::default(),
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            shares,
        )
    }

    /// Three Ultra accounts with idle, full `claude_gpt` and a nearly spent
    /// `gemini` that carries the work: A waits on gemini's 5h window, B has
    /// 11% of gemini left, C's gemini week is spent while its unrelated
    /// claude_gpt 5h window refills first.
    fn gemini_heavy_pool() -> PlannerInput {
        let ag = SubscriptionProvider::Antigravity;
        let fam = |f: &str, u5: f64, r5: i64, u7: f64, r7: i64| {
            vec![
                bucket(BucketKind::FamilyFiveHour, Some(f), u5, Some(r5)),
                bucket(BucketKind::FamilySevenDay, Some(f), u7, Some(r7)),
            ]
        };
        let mut a = fam("claude_gpt", 0.0, 5, 0.0, 120);
        a.extend(fam("gemini", 100.0, 2, 89.0, 100));
        let mut b = fam("claude_gpt", 0.0, 5, 0.0, 120);
        b.extend(fam("gemini", 0.0, 5, 89.0, 100));
        let mut c = fam("claude_gpt", 100.0, 1, 50.0, 120);
        c.extend(fam("gemini", 0.0, 5, 100.0, 50));
        input(
            vec![
                acct("a", ag, "g1-ultra-tier"),
                acct("b", ag, "g1-ultra-tier"),
                acct("c", ag, "g1-ultra-tier"),
            ],
            vec![quota("a", ag, a), quota("b", ag, b), quota("c", ag, c)],
        )
    }

    #[test]
    fn multi_family_capacity_follows_family_demand() {
        let ag = SubscriptionProvider::Antigravity;
        let i = gemini_heavy_pool();

        // Without family demand every family weighs the same.
        let plain = run(&i);
        let p = plain.provider(ag).unwrap();
        assert_eq!(p.total_weight, 30.0);
        assert_eq!(p.usable_now_pct, 35.2);
        assert_eq!(p.active_group, None);
        let u = p.next_unlock.as_ref().unwrap();
        assert_eq!(
            (u.account_id.as_str(), u.at),
            ("c", t0() + Duration::hours(1))
        );
        assert_eq!(
            run_with_demand(&i, &FamilyShares::new()).providers,
            plain.providers
        );

        // All demand on gemini: only gemini counts.
        let shares = FamilyShares::from([(ag, BTreeMap::from([("gemini".to_string(), 1.0)]))]);
        let snap = run_with_demand(&i, &shares);
        let p = snap.provider(ag).unwrap();
        assert_eq!(p.usable_now_pct, 3.7);
        assert_eq!(p.week_left_pct, 7.3);
        assert_eq!(p.trapped_week_pct, 3.7);
        assert!(p.usable_now_pct <= p.week_left_pct);
        assert_eq!(p.active_group.as_deref(), Some("gemini"));
        // Counts follow gemini: A waits on its 5h window, C's week is spent.
        assert_eq!(
            (p.counts.ready, p.counts.waiting_5h, p.counts.week_spent),
            (1, 1, 1)
        );
        let pc = plain.provider(ag).unwrap().counts;
        assert_eq!((pc.ready, pc.waiting_5h, pc.week_spent), (2, 1, 0));
        assert_eq!((p.counts.total, p.counts.enabled), (pc.total, pc.enabled));
        // The next gemini unlock (A's 5h window), never C's claude_gpt one.
        let u = p.next_unlock.as_ref().unwrap();
        assert_eq!(u.account_id, "a");
        assert_eq!(u.at, t0() + Duration::hours(2));
        assert_eq!(u.kind, AccountState::Waiting5h);
        assert_eq!(u.adds_account_pct, 11.0);
        assert_eq!(u.adds_pool_pct, 3.7);
        // Per-account figures and every model group stay as they were.
        assert_eq!(snap.accounts, plain.accounts);
        assert_eq!(p.model_groups, plain.provider(ag).unwrap().model_groups);
        assert_eq!(p.model_groups.len(), 2);
        let json = serde_json::to_value(p).unwrap();
        assert_eq!(json["active_group"], "gemini");
        assert!(
            serde_json::to_value(plain.provider(ag).unwrap()).unwrap()["active_group"].is_null()
        );

        // Split demand: weighed by share, no single active group.
        let split = FamilyShares::from([(
            ag,
            BTreeMap::from([("gemini".to_string(), 0.5), ("claude_gpt".to_string(), 0.5)]),
        )]);
        let p = run_with_demand(&i, &split).providers[0].clone();
        assert_eq!(p.active_group, None);
        assert!(p.usable_now_pct <= p.week_left_pct);
        // A: (100 + 0) / 2, B: (100 + 11) / 2, C: nothing ready.
        assert_eq!(p.usable_now_pct, 35.2);

        // Demand on a provider without families changes nothing.
        let cc = SubscriptionProvider::ClaudeCode;
        let ci = input(
            vec![acct("x", cc, "max_5x")],
            vec![std_quota("x", 20.0, Some(2), 40.0, Some(90))],
        );
        let other = FamilyShares::from([(cc, BTreeMap::from([("fable".to_string(), 1.0)]))]);
        assert_eq!(run_with_demand(&ci, &other), run(&ci));
    }

    #[test]
    fn a_gemini_outage_reads_as_nothing_usable_and_unlocks_on_gemini() {
        let ag = SubscriptionProvider::Antigravity;
        let fam = |f: &str, u5: f64, r5: i64, u7: f64| {
            vec![
                bucket(BucketKind::FamilyFiveHour, Some(f), u5, Some(r5)),
                bucket(BucketKind::FamilySevenDay, Some(f), u7, Some(120)),
            ]
        };
        // Every account: claude_gpt idle and full, gemini's 5h window full.
        let mut accounts = Vec::new();
        let mut quotas = Vec::new();
        for (id, r5) in [("a", 3), ("b", 4)] {
            let mut b = fam("claude_gpt", 0.0, 5, 0.0);
            b.extend(fam("gemini", 100.0, r5, 40.0));
            accounts.push(acct(id, ag, "ultra"));
            quotas.push(quota(id, ag, b));
        }
        let i = input(accounts, quotas);
        let shares = FamilyShares::from([(ag, BTreeMap::from([("gemini".to_string(), 1.0)]))]);
        let p = run_with_demand(&i, &shares).providers[0].clone();
        assert_eq!(p.usable_now_pct, 0.0);
        assert_eq!(p.week_left_pct, 60.0);
        assert_eq!((p.counts.ready, p.counts.waiting_5h), (0, 2));
        let u = p.next_unlock.unwrap();
        assert_eq!(
            (u.account_id.as_str(), u.at),
            ("a", t0() + Duration::hours(3))
        );
        assert_eq!(u.adds_account_pct, 60.0);
        assert_eq!(u.adds_pool_pct, 30.0);
        // Equal weights would call half of it usable now.
        assert_eq!(run(&i).providers[0].usable_now_pct, 50.0);
    }

    #[test]
    fn flagship_gemini_demand_folds_onto_the_reported_gemini_family() {
        let ag = SubscriptionProvider::Antigravity;
        let i = gemini_heavy_pool();
        let one = |k: &str| FamilyShares::from([(ag, BTreeMap::from([(k.to_string(), 1.0)]))]);
        // The accounts report no `gemini_argon` window: its demand is gemini's.
        let argon = run_with_demand(&i, &one("gemini_argon"));
        assert_eq!(argon, run_with_demand(&i, &one("gemini")));
        assert_eq!(argon.providers[0].active_group.as_deref(), Some("gemini"));
        assert_eq!(argon.providers[0].usable_now_pct, 3.7);
        assert_eq!(
            family_share(
                &BTreeMap::from([("gemini_argon".into(), 0.5), ("gemini".into(), 0.5)]),
                "gemini",
                false
            ),
            1.0
        );
        // An account with its own flagship window keeps the demand apart.
        let argon = BTreeMap::from([("gemini_argon".to_string(), 1.0)]);
        assert_eq!(family_share(&argon, "gemini", true), 0.0);
        assert_eq!(family_share(&argon, "GEMINI_ARGON", true), 1.0);
    }

    /// A Google Workspace Antigravity account: one weekly `gemini` window,
    /// no 5h window and no `claude_gpt` family at all.
    fn workspace_quota(id: &str, used7: f64) -> AccountQuota {
        let week = bucket(BucketKind::FamilySevenDay, Some("gemini"), used7, Some(72));
        quota(id, SubscriptionProvider::Antigravity, vec![week])
    }

    #[test]
    fn a_weekly_only_workspace_account_reads_its_week_alone() {
        let ag = SubscriptionProvider::Antigravity;
        let i = input(
            vec![acct("ws", ag, "ultra")],
            vec![workspace_quota("ws", 40.0)],
        );
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.state, AccountState::Ready);
        assert_eq!(a.binding.as_deref(), Some("family_seven_day:gemini"));
        assert_eq!(a.short_left_pct, None);
        assert_eq!(a.short_resets_at, None);
        assert_eq!(a.week_left_pct, Some(60.0));
        assert_eq!(a.usable_now_pct, 60.0);
        assert_eq!(a.trapped_week_pct, 0.0);
        assert_eq!(a.families.len(), 1);
        let f = &a.families[0];
        assert_eq!(f.family, "gemini");
        assert_eq!(f.short_left_pct, None);
        assert_eq!(f.week_left_pct, Some(60.0));
        assert_eq!(f.usable_now_pct, 60.0);
        assert_eq!(f.trapped_week_pct, 0.0);
        assert!(f.eligible);

        // A spent week is week spent, never a wait on a 5h window it lacks,
        // and comes back in full at its reset.
        let i = input(
            vec![acct("ws", ag, "ultra")],
            vec![workspace_quota("ws", 100.0)],
        );
        let a = run(&i).accounts[0].clone();
        assert_eq!(a.state, AccountState::WeekSpent);
        assert_eq!(a.short_left_pct, None);
        assert_eq!(a.week_left_pct, Some(0.0));
        assert_eq!(a.usable_now_pct, 0.0);
        assert_eq!(a.trapped_week_pct, 0.0);
        assert_eq!(a.unlock_at, Some(t0() + Duration::hours(72)));
        assert_eq!(a.unlock_adds_pct, 100.0);
        assert_eq!(a.exhausted_scopes, vec!["gemini".to_string()]);
    }

    #[test]
    fn mixed_demand_counts_a_missing_family_as_no_room() {
        let ag = SubscriptionProvider::Antigravity;
        let fam = |f: &str, u7: f64| {
            vec![
                bucket(BucketKind::FamilyFiveHour, Some(f), 0.0, Some(2)),
                bucket(BucketKind::FamilySevenDay, Some(f), u7, Some(100)),
            ]
        };
        // U: claude_gpt 10% left, gemini 50% left. W: Workspace, gemini full.
        let mut u = fam("claude_gpt", 90.0);
        u.extend(fam("gemini", 50.0));
        let i = input(
            vec![acct("u", ag, "ultra"), acct("w", ag, "ultra")],
            vec![quota("u", ag, u), workspace_quota("w", 0.0)],
        );
        let half = FamilyShares::from([(
            ag,
            BTreeMap::from([("claude_gpt".to_string(), 0.5), ("gemini".to_string(), 0.5)]),
        )]);
        // U reads 30, W reads 50 (its Gemini half only): 40, not 65.
        let p = run_with_demand(&i, &half).providers[0].clone();
        assert_eq!(p.usable_now_pct, 40.0);
        assert_eq!(p.week_left_pct, 40.0);
        assert_eq!(p.counts.ready, 2);
    }

    #[test]
    fn a_summary_without_gemini_is_never_spent_for_gemini_demand() {
        let ag = SubscriptionProvider::Antigravity;
        // D reports claude_gpt only (Google hid its Gemini group).
        let d = vec![
            bucket(BucketKind::FamilyFiveHour, Some("claude_gpt"), 0.0, Some(2)),
            bucket(
                BucketKind::FamilySevenDay,
                Some("claude_gpt"),
                20.0,
                Some(100),
            ),
        ];
        let i = input(vec![acct("d", ag, "ultra")], vec![quota("d", ag, d)]);
        let gem = FamilyShares::from([(ag, BTreeMap::from([("gemini".to_string(), 1.0)]))]);
        let p = run_with_demand(&i, &gem).providers[0].clone();
        assert_eq!(p.counts.group_spent, 0);
        assert_eq!(p.counts.ready, 1);
        assert!(p.usable_now_pct > 0.0, "{p:?}");
        // Under even demand its unknown Gemini is not counted as missing.
        let half = FamilyShares::from([(
            ag,
            BTreeMap::from([("claude_gpt".to_string(), 0.5), ("gemini".to_string(), 0.5)]),
        )]);
        let p = run_with_demand(&i, &half).providers[0].clone();
        assert_eq!(p.usable_now_pct, 80.0);
        assert_eq!(p.week_left_pct, 80.0);
    }

    #[test]
    fn claude_gpt_demand_never_counts_a_workspace_accounts_gemini() {
        let ag = SubscriptionProvider::Antigravity;
        let fam = |f: &str, u5: f64, u7: f64| {
            vec![
                bucket(BucketKind::FamilyFiveHour, Some(f), u5, Some(2)),
                bucket(BucketKind::FamilySevenDay, Some(f), u7, Some(100)),
            ]
        };
        // U reports both families; W is a Workspace plan, gemini week only.
        let mut u = fam("claude_gpt", 0.0, 80.0);
        u.extend(fam("gemini", 0.0, 0.0));
        let i = input(
            vec![acct("u", ag, "ultra"), acct("w", ag, "ultra")],
            vec![quota("u", ag, u), workspace_quota("w", 10.0)],
        );
        let one = |k: &str| FamilyShares::from([(ag, BTreeMap::from([(k.to_string(), 1.0)]))]);

        // Only U's claude_gpt counts; W serves none of it.
        let p = run_with_demand(&i, &one("claude_gpt")).providers[0].clone();
        assert_eq!(p.usable_now_pct, 20.0);
        assert_eq!(p.week_left_pct, 20.0);
        assert_eq!(p.trapped_week_pct, 0.0);
        assert_eq!((p.counts.ready, p.counts.group_spent), (1, 1));
        assert_eq!(p.counts.total, 2);
        assert_eq!(p.active_group.as_deref(), Some("claude_gpt"));

        // Gemini demand: both serve it (U 100 / 100, W 90 / 90).
        let p = run_with_demand(&i, &one("gemini")).providers[0].clone();
        assert_eq!(p.usable_now_pct, 95.0);
        assert_eq!(p.week_left_pct, 95.0);
        assert_eq!((p.counts.ready, p.counts.group_spent), (2, 0));

        // Workspace accounts alone have nothing for claude_gpt.
        let i = input(
            vec![acct("w", ag, "ultra")],
            vec![workspace_quota("w", 10.0)],
        );
        let p = run_with_demand(&i, &one("claude_gpt")).providers[0].clone();
        assert_eq!(p.usable_now_pct, 0.0);
        assert_eq!(p.week_left_pct, 0.0);
        assert_eq!(p.trapped_week_pct, 0.0);
        assert_eq!((p.counts.ready, p.counts.group_spent), (0, 1));
        assert_eq!(p.next_unlock, None);
        // The heading still names the family asked for.
        assert_eq!(p.active_group.as_deref(), Some("claude_gpt"));
        // Its own figures still read its Gemini week.
        let a = run_with_demand(&i, &one("claude_gpt")).accounts[0].clone();
        assert_eq!(a.state, AccountState::Ready);
        assert_eq!(a.usable_now_pct, 90.0);
    }

    #[test]
    fn a_mixed_fleet_folds_flagship_gemini_account_by_account() {
        let ag = SubscriptionProvider::Antigravity;
        let fam = |f: &str, u5: f64, u7: f64| {
            vec![
                bucket(BucketKind::FamilyFiveHour, Some(f), u5, Some(2)),
                bucket(BucketKind::FamilySevenDay, Some(f), u7, Some(100)),
            ]
        };
        // M has its own flagship window (its 5h window is full); N reports
        // only `gemini`, which serves its flagship demand.
        let mut m = fam("claude_gpt", 0.0, 0.0);
        m.extend(fam("gemini", 0.0, 0.0));
        m.extend(fam("gemini_argon", 100.0, 50.0));
        let mut n = fam("claude_gpt", 0.0, 0.0);
        n.extend(fam("gemini", 0.0, 70.0));
        let i = input(
            vec![acct("m", ag, "ultra"), acct("n", ag, "ultra"), {
                // Never polled and turned off: reports nothing, counts nothing.
                let mut off = acct("off", ag, "ultra");
                off.enabled = false;
                off
            }],
            vec![quota("m", ag, m), quota("n", ag, n)],
        );
        let shares =
            FamilyShares::from([(ag, BTreeMap::from([("gemini_argon".to_string(), 1.0)]))]);
        let p = run_with_demand(&i, &shares).providers[0].clone();
        // M reads gemini_argon (0 usable, 50 left), N reads gemini (30 / 30).
        assert_eq!(p.usable_now_pct, 15.0);
        assert_eq!(p.week_left_pct, 40.0);
        assert_eq!(
            (p.counts.ready, p.counts.waiting_5h, p.counts.disabled),
            (1, 1, 1)
        );
        assert_eq!(p.active_group.as_deref(), Some("gemini"));
        let u = p.next_unlock.unwrap();
        assert_eq!(
            (u.account_id.as_str(), u.at),
            ("m", t0() + Duration::hours(2))
        );

        // Demand for models of no known family names no group.
        let other = FamilyShares::from([(ag, BTreeMap::from([("other".to_string(), 1.0)]))]);
        assert_eq!(run_with_demand(&i, &other).providers[0].active_group, None);
    }
}
