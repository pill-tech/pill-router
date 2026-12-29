//! When a clean quota poll lifts an account-wide quota lock.
//!
//! The poller applies this rule to every poll; the planner's forecast expects
//! it, so a seat whose full window refreshes inside its lock is not counted
//! out to the lock's end. Both read it from here.

use chrono::{DateTime, Duration, Utc};

use super::lock::{LockKind, QuotaLock};
use crate::provider::SubscriptionProvider;
use crate::quota::{
    BucketKind, POLL_CLEAR_MAX_GENERAL_PCT, QuotaBucket, is_gemini_family, is_plan_not_included,
};

/// Locks whose reason starts with this were installed by the grant broker.
/// Most belong to the grant lifecycle (sign-in, token, project setup, a
/// rate limit), not to a quota window, so a clean quota poll never
/// clears them. The one exception is [`LOCK_REASON_GRANT_QUOTA_EXHAUSTED`].
const GRANT_LOCK_REASON_PREFIX: &str = "grant:";

/// Lock reason the grant broker installs (as an account-wide hard lock) for
/// `quota_exhausted` feedback, optionally followed by `": <detail>"`. It is
/// the only `grant:` lock a clean quota poll may clear: the poll is the
/// authoritative word on the account's quota, and the feedback may have been
/// misattributed or outlived an early reset.
pub const LOCK_REASON_GRANT_QUOTA_EXHAUSTED: &str = "grant:quota_exhausted";

/// How long after a [`LOCK_REASON_GRANT_QUOTA_EXHAUSTED`] lock's latest
/// rejection (its `rejected_at`: each new rejection merged into the lock
/// moves it forward and restarts the wait) a poll must have been sent before
/// it may clear the lock. The quota summary can lag a fresh, genuine
/// exhaustion by a few seconds; the next regular poll still heals a stale
/// lock. A poll that carries a plan exclusion waits the longer
/// [`PLAN_EXCLUDED_HEAL_WAIT_SECS`] instead.
pub const GRANT_QUOTA_SETTLE_SECS: i64 = 60;

/// How long after an account-wide quota lock's latest rejection (its
/// `rejected_at`) a poll carrying a plan exclusion
/// ([`is_plan_not_included`], a Google Workspace plan's third-party models)
/// must have been sent before it may clear the lock, whatever the quota
/// lock's reason: one 5h window. The Gemini windows Google reports for such
/// a plan are not proven to match the limit its requests hit, so an account
/// refused while its windows still show headroom would otherwise be freed
/// and refused again on every poll. This caps it at one heal per account per
/// 5h; requests already under way together when it is freed may each still
/// be refused.
pub const PLAN_EXCLUDED_HEAL_WAIT_SECS: i64 = 5 * 60 * 60;

/// Whether `reason` is a [`LOCK_REASON_GRANT_QUOTA_EXHAUSTED`] lock reason:
/// exactly the reason, or the reason followed by `": <detail>"`.
pub fn is_grant_quota_exhausted_lock(reason: &str) -> bool {
    reason
        .strip_prefix(LOCK_REASON_GRANT_QUOTA_EXHAUSTED)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

/// What a clean quota poll must meet to lift one account-wide lock, besides
/// headroom in every one of its [`heal_windows`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollHeal {
    /// How long after the lock's latest rejection the poll must be sent.
    pub wait: Duration,
    /// The account's plan excludes a quota family.
    pub plan_excludes: bool,
    /// A Gemini week nobody has started is no proof that the limit lifted.
    pub needs_started_gemini: bool,
}

impl PollHeal {
    /// The rule for `lock` on an account of `provider` whose quota reads
    /// `buckets`, or `None` when no poll lifts it: only a hard quota lock
    /// heals from one, and of the grant broker's locks only
    /// [`LOCK_REASON_GRANT_QUOTA_EXHAUSTED`].
    pub fn of(
        provider: SubscriptionProvider,
        lock: &QuotaLock,
        buckets: &[QuotaBucket],
    ) -> Option<Self> {
        let grant_quota = is_grant_quota_exhausted_lock(&lock.reason);
        if lock.kind != LockKind::Hard
            || (!grant_quota && lock.reason.starts_with(GRANT_LOCK_REASON_PREFIX))
        {
            return None;
        }
        let plan_excludes = buckets.iter().any(is_plan_not_included);
        let wait_secs = if plan_excludes {
            PLAN_EXCLUDED_HEAL_WAIT_SECS
        } else if grant_quota {
            GRANT_QUOTA_SETTLE_SECS
        } else {
            0
        };
        Some(Self {
            wait: Duration::seconds(wait_secs),
            plan_excludes,
            needs_started_gemini: provider == SubscriptionProvider::Antigravity
                && (grant_quota || plan_excludes),
        })
    }
}

/// The windows of `buckets` a poll must show headroom in to lift a lock: the
/// general windows and Antigravity's per-family ones, as measured. A family
/// the plan excludes is no window (its marker is always full and says nothing
/// about the limit the request hit), and an estimate is no measurement.
pub fn heal_windows(buckets: &[QuotaBucket]) -> Vec<&QuotaBucket> {
    buckets
        .iter()
        .filter(|b| !is_plan_not_included(b) && !b.estimated)
        .filter(|b| {
            matches!(
                b.key.kind,
                BucketKind::FiveHour
                    | BucketKind::SevenDay
                    | BucketKind::SpendCap
                    | BucketKind::FamilyFiveHour
                    | BucketKind::FamilySevenDay
            )
        })
        .collect()
}

/// Whether window `b`, read as it is, lets a poll lift a lock: eligible and
/// below [`POLL_CLEAR_MAX_GENERAL_PCT`].
pub fn has_heal_headroom(b: &QuotaBucket) -> bool {
    b.eligible && b.used_pct < POLL_CLEAR_MAX_GENERAL_PCT
}

/// Whether `windows` can vouch for an account of `provider`: an Antigravity
/// poll without a Gemini family window cannot vouch for Gemini, which most of
/// its locks are for.
pub fn covers_gemini(provider: SubscriptionProvider, windows: &[&QuotaBucket]) -> bool {
    provider != SubscriptionProvider::Antigravity
        || windows
            .iter()
            .any(|b| is_gemini_family(b.key.scope.as_deref()))
}

/// The Gemini windows of `windows` when each is a weekly window whose family
/// has no 5h window; `None` when one is not, or there is none.
pub fn weekly_only_gemini<'a>(windows: &[&'a QuotaBucket]) -> Option<Vec<&'a QuotaBucket>> {
    let gemini: Vec<&QuotaBucket> = windows
        .iter()
        .copied()
        .filter(|b| is_gemini_family(b.key.scope.as_deref()))
        .collect();
    let weekly_only = gemini.iter().all(|b| {
        b.key.kind == BucketKind::FamilySevenDay
            && !windows
                .iter()
                .any(|o| o.key.kind == BucketKind::FamilyFiveHour && o.key.scope == b.key.scope)
    });
    (!gemini.is_empty() && weekly_only).then_some(gemini)
}

/// The earliest a poll of the account can lift `lock`, were every window of
/// `buckets` to show headroom by then. `None` when no poll is expected to:
/// the lock is not one a poll lifts ([`PollHeal::of`]), no measured window
/// vouches for Gemini, or the Gemini windows are weekly only where a week
/// nobody has started proves nothing, which is what they show once they
/// refresh.
pub fn earliest_poll_heal(
    provider: SubscriptionProvider,
    lock: &QuotaLock,
    buckets: &[QuotaBucket],
) -> Option<DateTime<Utc>> {
    let heal = PollHeal::of(provider, lock, buckets)?;
    let windows = heal_windows(buckets);
    let vouched = covers_gemini(provider, &windows)
        && !(heal.needs_started_gemini && weekly_only_gemini(&windows).is_some());
    vouched.then(|| lock.rejected_at + heal.wait)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::{BucketKey, plan_not_included_marker};

    const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;

    fn t0() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    fn lock(kind: LockKind, reason: &str) -> QuotaLock {
        QuotaLock {
            kind,
            rejected_at: t0(),
            until: t0() + Duration::days(7),
            reason: reason.into(),
        }
    }

    fn family(kind: BucketKind, scope: &str, used: f64) -> QuotaBucket {
        QuotaBucket::new(BucketKey::scoped(kind, scope), used, None)
    }

    fn both_windows() -> Vec<QuotaBucket> {
        vec![
            family(BucketKind::FamilyFiveHour, "gemini", 0.0),
            family(BucketKind::FamilySevenDay, "gemini", 100.0),
        ]
    }

    #[test]
    fn each_lock_heals_after_its_own_wait_or_never() {
        let hard = |r: &str| lock(LockKind::Hard, r);
        let excluded = || {
            let mut b = both_windows();
            b.push(plan_not_included_marker("claude_gpt"));
            b
        };
        for (lock, buckets, want) in [
            (hard("EXHAUSTED"), both_windows(), Some(0)),
            (
                hard("grant:quota_exhausted: x"),
                both_windows(),
                Some(GRANT_QUOTA_SETTLE_SECS),
            ),
            (
                hard("EXHAUSTED"),
                excluded(),
                Some(PLAN_EXCLUDED_HEAL_WAIT_SECS),
            ),
            (
                hard("grant:quota_exhausted"),
                excluded(),
                Some(PLAN_EXCLUDED_HEAL_WAIT_SECS),
            ),
            (hard("grant:needs_signin"), both_windows(), None),
            (
                hard("grant:needs_signin: no Cloud Code project"),
                both_windows(),
                None,
            ),
            (hard("grant:token_unavailable"), both_windows(), None),
            (lock_transient(), both_windows(), None),
        ] {
            assert_eq!(
                earliest_poll_heal(AG, &lock, &buckets),
                want.map(|s| t0() + Duration::seconds(s)),
                "{lock:?}"
            );
        }
    }

    fn lock_transient() -> QuotaLock {
        lock(LockKind::Transient, "529")
    }

    #[test]
    fn windows_that_cannot_vouch_for_gemini_heal_nothing() {
        let week = || vec![family(BucketKind::FamilySevenDay, "gemini", 100.0)];
        let plain = lock(LockKind::Hard, "EXHAUSTED");
        let grant = lock(LockKind::Hard, "grant:quota_exhausted");
        // Weekly only: a plain lock heals, a grant quota lock or a plan
        // exclusion does not.
        assert!(earliest_poll_heal(AG, &plain, &week()).is_some());
        assert_eq!(earliest_poll_heal(AG, &grant, &week()), None);
        let mut excluded = week();
        excluded.push(plan_not_included_marker("claude_gpt"));
        assert_eq!(earliest_poll_heal(AG, &plain, &excluded), None);
        // One Gemini family with a 5h window is enough.
        let mut mixed = week();
        mixed.push(family(BucketKind::FamilyFiveHour, "gemini_argon", 0.0));
        assert!(earliest_poll_heal(AG, &grant, &mixed).is_some());
        // No measured Gemini window at all.
        let third = vec![family(BucketKind::FamilySevenDay, "claude_gpt", 100.0)];
        assert_eq!(earliest_poll_heal(AG, &plain, &third), None);
        let mut estimated = both_windows();
        estimated.iter_mut().for_each(|b| b.estimated = true);
        assert_eq!(earliest_poll_heal(AG, &plain, &estimated), None);
        assert_eq!(earliest_poll_heal(AG, &plain, &[]), None);
    }
}
