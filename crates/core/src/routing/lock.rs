//! Monotonic 429 lock guard.
//!
//! Every upstream request records `sent_at`. A rejection installs a lock stamped
//! with `rejected_at`. A later success may only clear the lock if the successful
//! request was *sent after* the rejection: an older in-flight `200` that was sent
//! before the 429 proves nothing about current capacity.

use chrono::{DateTime, Duration, Utc};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockKind {
    /// Brief overload / rate limit with a short retry-after. Worth waiting on for a warm cache.
    Transient,
    /// Quota exhausted. Fail over immediately.
    Hard,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaLock {
    pub kind: LockKind,
    pub rejected_at: DateTime<Utc>,
    pub until: DateTime<Utc>,
    pub reason: String,
}

impl QuotaLock {
    pub fn active_at(&self, now: DateTime<Utc>) -> bool {
        now < self.until
    }

    pub fn remaining(&self, now: DateTime<Utc>) -> Duration {
        (self.until - now).max(Duration::zero())
    }
}

/// Consecutive transient failures on one target without a success in between.
pub const TRANSIENT_ESCALATION_THRESHOLD: u32 = 3;
/// A transient streak restarts when the previous failure is older than this.
pub const TRANSIENT_STREAK_WINDOW_SECS: i64 = 120;
/// Lock length once a streak reaches the threshold: longer than any sticky
/// wait budget, so pinned sessions fail over instead of stalling.
pub const TRANSIENT_ESCALATED_LOCK_SECS: i64 = 30;

#[derive(Debug, Clone, Copy)]
struct TransientStreak {
    count: u32,
    last_at: DateTime<Utc>,
}

#[derive(Debug, Default)]
pub struct QuotaLockTable {
    locks: RwLock<HashMap<String, QuotaLock>>,
    streaks: RwLock<HashMap<String, TransientStreak>>,
}

impl QuotaLockTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install (or extend) a lock. A newer rejection never shortens a lock, and
    /// neither can an older one. A lock that has already expired
    /// when the rejection happened is replaced, not merged, so an old hard
    /// lock never turns a later transient one hard. The reason follows the
    /// rejection that sets how long the lock lasts (or that makes it hard), so
    /// a shorter overlapping failure keeps an escalated lock's reason.
    pub fn observe_rejection(
        &self,
        target: &str,
        kind: LockKind,
        rejected_at: DateTime<Utc>,
        until: DateTime<Utc>,
        reason: impl Into<String>,
    ) {
        let mut g = self.locks.write();
        let next = QuotaLock {
            kind,
            rejected_at,
            until,
            reason: reason.into(),
        };
        match g.get_mut(target) {
            Some(existing) if existing.active_at(next.rejected_at) => {
                let takes_reason = next.until >= existing.until
                    || (next.kind == LockKind::Hard && existing.kind != LockKind::Hard);
                if next.kind == LockKind::Hard {
                    existing.kind = LockKind::Hard;
                }
                existing.rejected_at = existing.rejected_at.max(next.rejected_at);
                existing.until = existing.until.max(next.until);
                if takes_reason {
                    existing.reason = next.reason;
                }
            }
            _ => {
                g.insert(target.to_string(), next);
            }
        }
    }

    /// Count one transient failure and return `(streak, counted)`: the streak
    /// length, and whether this failure added to it.
    ///
    /// `sent_at` is when the failing request was sent, `observed_at` when its
    /// failure arrived. Like successes (see the module docs), failures are
    /// judged by send time: a failure only adds to the streak when its request
    /// was sent after the last counted failure was observed. Requests that were
    /// already in flight together when one incident hit (or that all woke at
    /// the same lock expiry) count once, so a single blip can never escalate.
    /// An overlapping failure leaves the streak, and its `last_at`, untouched,
    /// so a slow straggler cannot hide a genuine retry that follows it. A
    /// failure more than [`TRANSIENT_STREAK_WINDOW_SECS`] after the last
    /// counted one starts a new streak.
    pub fn record_transient(
        &self,
        target: &str,
        sent_at: DateTime<Utc>,
        observed_at: DateTime<Utc>,
    ) -> (u32, bool) {
        let mut g = self.streaks.write();
        let window = Duration::seconds(TRANSIENT_STREAK_WINDOW_SECS);
        let s = g.entry(target.to_string()).or_insert(TransientStreak {
            count: 0,
            last_at: observed_at,
        });
        if s.count > 0 && observed_at - s.last_at > window {
            s.count = 0;
        }
        let counted = s.count == 0 || sent_at > s.last_at;
        if counted {
            s.count += 1;
            s.last_at = if s.count == 1 {
                observed_at
            } else {
                s.last_at.max(observed_at)
            };
        }
        (s.count, counted)
    }

    /// The current transient streak on `target` (0 when none).
    pub fn transient_streak(&self, target: &str) -> u32 {
        self.streaks.read().get(target).map_or(0, |s| s.count)
    }

    /// Clear the lock only when the success was sent at or after the rejection.
    /// Returns `true` when a lock was cleared. The same rule resets the
    /// transient streak.
    pub fn observe_success(&self, target: &str, sent_at: DateTime<Utc>) -> bool {
        {
            let mut s = self.streaks.write();
            if s.get(target).is_some_and(|st| st.last_at <= sent_at) {
                s.remove(target);
            }
        }
        let mut g = self.locks.write();
        match g.get(target) {
            Some(lock) if lock.rejected_at > sent_at => false,
            Some(_) => {
                g.remove(target);
                true
            }
            None => false,
        }
    }

    /// Clear `target`'s lock only when it is a hard lock installed at or
    /// before `sent_at`. Transient locks and the transient streak are left
    /// alone: a quota snapshot that is not a rejection says the account has
    /// quota again, not that a transient failure has passed. Returns `true`
    /// when a lock was cleared.
    pub fn clear_hard_lock(&self, target: &str, sent_at: DateTime<Utc>) -> bool {
        let mut g = self.locks.write();
        match g.get(target) {
            Some(lock) if lock.kind == LockKind::Hard && lock.rejected_at <= sent_at => {
                g.remove(target);
                true
            }
            _ => false,
        }
    }

    pub fn get(&self, target: &str, now: DateTime<Utc>) -> Option<QuotaLock> {
        self.locks
            .read()
            .get(target)
            .filter(|l| l.active_at(now))
            .cloned()
    }

    pub fn snapshot(&self, now: DateTime<Utc>) -> Vec<(String, QuotaLock)> {
        self.locks
            .read()
            .iter()
            .filter(|(_, l)| l.active_at(now))
            .map(|(k, l)| (k.clone(), l.clone()))
            .collect()
    }

    /// Active locks whose key starts with `prefix`, such as one account's
    /// per-model locks (`acct:{id}:`), sorted by key.
    pub fn snapshot_prefix(&self, prefix: &str, now: DateTime<Utc>) -> Vec<(String, QuotaLock)> {
        let mut out: Vec<(String, QuotaLock)> = self
            .locks
            .read()
            .iter()
            .filter(|(k, l)| k.starts_with(prefix) && l.active_at(now))
            .map(|(k, l)| (k.clone(), l.clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    pub fn clear(&self, target: &str) {
        self.locks.write().remove(target);
        self.streaks.write().remove(target);
    }

    /// Clear every lock and streak whose key starts with `prefix`, such as
    /// all of one account's per-model locks (`acct:{id}:`).
    pub fn clear_prefix(&self, prefix: &str) {
        self.locks.write().retain(|k, _| !k.starts_with(prefix));
        self.streaks.write().retain(|k, _| !k.starts_with(prefix));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + s, 0).unwrap()
    }

    #[test]
    fn stale_success_cannot_clear_fresher_lock() {
        let table = QuotaLockTable::new();
        // request A sent at t=0, request B sent at t=5 gets 429 at t=6
        table.observe_rejection("acct", LockKind::Hard, t(6), t(3600), "429");
        // A's 200 arrives late; it was sent before the rejection
        assert!(!table.observe_success("acct", t(0)));
        assert!(table.get("acct", t(10)).is_some());
        // a request sent after the rejection succeeding does clear it
        assert!(table.observe_success("acct", t(7)));
        assert!(table.get("acct", t(10)).is_none());
    }

    #[test]
    fn equal_timestamp_clears() {
        let table = QuotaLockTable::new();
        table.observe_rejection("a", LockKind::Transient, t(5), t(10), "x");
        assert!(table.observe_success("a", t(5)));
    }

    #[test]
    fn older_rejection_never_shortens_lock() {
        let table = QuotaLockTable::new();
        table.observe_rejection("a", LockKind::Hard, t(10), t(1000), "fresh");
        table.observe_rejection("a", LockKind::Transient, t(2), t(20), "old");
        let l = table.get("a", t(30)).unwrap();
        assert_eq!(l.until, t(1000));
        assert_eq!(l.kind, LockKind::Hard);
        assert_eq!(l.rejected_at, t(10));
        assert_eq!(l.reason, "fresh");
        // still guarded against a success sent at t=5
        assert!(!table.observe_success("a", t(5)));
    }

    #[test]
    fn a_rejection_after_an_expired_lock_replaces_it() {
        let table = QuotaLockTable::new();
        table.observe_rejection("a", LockKind::Hard, t(0), t(60), "quota");
        assert!(table.get("a", t(61)).is_none());
        // the expired hard lock must not make the new transient one hard
        table.observe_rejection("a", LockKind::Transient, t(100), t(105), "529");
        let l = table.get("a", t(101)).unwrap();
        assert_eq!(l.kind, LockKind::Transient);
        assert_eq!(l.reason, "529");
        assert_eq!(l.rejected_at, t(100));
        assert_eq!(l.until, t(105));
        assert!(!table.clear_hard_lock("a", t(102)));
        assert!(table.get("a", t(103)).is_some());
    }

    #[test]
    fn a_shorter_overlapping_rejection_keeps_the_reason_a_hard_one_takes_it() {
        let table = QuotaLockTable::new();
        table.observe_rejection("a", LockKind::Transient, t(0), t(30), "escalated");
        // a later failure with a shorter lock extends nothing, keeps the reason
        table.observe_rejection("a", LockKind::Transient, t(10), t(15), "straggler");
        let l = table.get("a", t(11)).unwrap();
        assert_eq!((l.until, l.reason.as_str()), (t(30), "escalated"));
        assert_eq!(l.rejected_at, t(10));
        // a hard rejection always names the lock, even when shorter
        table.observe_rejection("a", LockKind::Hard, t(12), t(20), "quota");
        let l = table.get("a", t(13)).unwrap();
        assert_eq!(
            (l.kind, l.until, l.reason.as_str()),
            (LockKind::Hard, t(30), "quota")
        );
    }

    #[test]
    fn lock_expires() {
        let table = QuotaLockTable::new();
        table.observe_rejection("a", LockKind::Transient, t(0), t(3), "x");
        assert!(table.get("a", t(2)).is_some());
        assert!(table.get("a", t(3)).is_none());
    }

    #[test]
    fn transient_streak_counts_resets_on_success_and_after_quiet_window() {
        let table = QuotaLockTable::new();
        // sequential: each request sent after the previous failure arrived
        assert_eq!(table.record_transient("a", t(0), t(0)), (1, true));
        assert_eq!(table.record_transient("a", t(5), t(5)), (2, true));
        // a success sent before the latest failure proves nothing
        table.observe_success("a", t(3));
        assert_eq!(table.transient_streak("a"), 2);
        assert_eq!(table.record_transient("a", t(10), t(10)), (3, true));
        // a success sent after it resets the streak
        table.observe_success("a", t(11));
        assert_eq!(table.transient_streak("a"), 0);
        assert_eq!(table.record_transient("a", t(20), t(20)), (1, true));
        // a failure long after the previous one starts over
        let late = t(21 + TRANSIENT_STREAK_WINDOW_SECS);
        assert_eq!(table.record_transient("a", late, late), (1, true));
        // streaks are per target
        assert_eq!(table.record_transient("b", t(0), t(0)), (1, true));
    }

    #[test]
    fn concurrent_failures_of_one_incident_count_once() {
        let table = QuotaLockTable::new();
        // three requests sent together all fail in the same blip
        assert_eq!(table.record_transient("a", t(0), t(1)), (1, true));
        assert_eq!(table.record_transient("a", t(0), t(1)), (1, false));
        assert_eq!(table.record_transient("a", t(0), t(2)), (1, false));
        // waiters woken by the same lock expiry, all sent before the last
        // counted failure arrived, still count once
        assert_eq!(table.record_transient("a", t(1), t(6)), (1, false));
        // a retry sent after that failure counts
        assert_eq!(table.record_transient("a", t(7), t(8)), (2, true));
        assert_eq!(table.record_transient("a", t(9), t(10)), (3, true));
    }

    #[test]
    fn a_late_straggler_cannot_hide_the_next_retry() {
        let table = QuotaLockTable::new();
        // wave 1: sent t0, fails at t1
        assert_eq!(table.record_transient("a", t(0), t(1)), (1, true));
        // wave 2: retry sent t2, fails at t3
        assert_eq!(table.record_transient("a", t(2), t(3)), (2, true));
        // a slow request from wave 1 (sent t0) only fails at t9: not counted,
        // and it must not move `last_at` forward
        assert_eq!(table.record_transient("a", t(0), t(9)), (2, false));
        // wave 3: retry sent t4 (after wave 2's failure, before the
        // straggler's) fails at t10 and still counts
        assert_eq!(table.record_transient("a", t(4), t(10)), (3, true));
    }

    #[test]
    fn a_straggler_after_escalation_is_reported_as_not_counted() {
        let table = QuotaLockTable::new();
        for i in 0..TRANSIENT_ESCALATION_THRESHOLD as i64 {
            let (streak, counted) = table.record_transient("a", t(i * 10), t(i * 10 + 1));
            assert!(counted);
            assert_eq!(streak, i as u32 + 1);
        }
        // a request sent before the last counted failure arrived, failing late
        assert_eq!(
            table.record_transient("a", t(15), t(40)),
            (TRANSIENT_ESCALATION_THRESHOLD, false)
        );
        assert_eq!(table.transient_streak("a"), TRANSIENT_ESCALATION_THRESHOLD);
    }

    #[test]
    fn clear_hard_lock_leaves_transient_locks_and_streaks() {
        let table = QuotaLockTable::new();
        // a hard lock is cleared only by a snapshot sent at or after it
        table.observe_rejection("h", LockKind::Hard, t(10), t(3600), "quota");
        assert!(!table.clear_hard_lock("h", t(9)));
        assert!(table.get("h", t(11)).is_some());
        assert!(table.clear_hard_lock("h", t(10)));
        assert!(table.get("h", t(11)).is_none());
        assert!(!table.clear_hard_lock("h", t(12)));
        // a transient lock and its streak survive
        table.observe_rejection("x", LockKind::Transient, t(20), t(25), "529");
        table.record_transient("x", t(19), t(20));
        assert!(!table.clear_hard_lock("x", t(30)));
        let l = table.get("x", t(21)).unwrap();
        assert_eq!(l.kind, LockKind::Transient);
        assert_eq!(l.until, t(25));
        assert_eq!(table.transient_streak("x"), 1);
        // a missing lock clears nothing
        assert!(!table.clear_hard_lock("none", t(30)));
    }

    #[test]
    fn clear_prefix_clears_only_matching_keys() {
        let table = QuotaLockTable::new();
        for k in [
            "acct:a",
            "acct:a:m1",
            "acct:a:m2",
            "acct:ab:m1",
            "acct:b:m1",
        ] {
            table.observe_rejection(k, LockKind::Hard, t(0), t(3600), "x");
        }
        table.record_transient("acct:a:m1", t(0), t(0));
        table.record_transient("acct:b:m1", t(0), t(0));
        table.clear_prefix("acct:a:");
        assert!(table.get("acct:a:m1", t(1)).is_none());
        assert!(table.get("acct:a:m2", t(1)).is_none());
        assert_eq!(table.transient_streak("acct:a:m1"), 0);
        // The account key itself and other accounts are untouched.
        assert!(table.get("acct:a", t(1)).is_some());
        assert!(table.get("acct:ab:m1", t(1)).is_some());
        assert!(table.get("acct:b:m1", t(1)).is_some());
        assert_eq!(table.transient_streak("acct:b:m1"), 1);
    }

    #[test]
    fn snapshot_prefix_lists_active_matching_locks_in_key_order() {
        let table = QuotaLockTable::new();
        table.observe_rejection("acct:a:m2", LockKind::Hard, t(0), t(3600), "plan");
        table.observe_rejection("acct:a:m1", LockKind::Transient, t(0), t(30), "529");
        table.observe_rejection("acct:a:m3", LockKind::Hard, t(0), t(5), "short");
        table.observe_rejection("acct:a", LockKind::Hard, t(0), t(3600), "quota");
        table.observe_rejection("acct:ab:m1", LockKind::Hard, t(0), t(3600), "x");
        table.observe_rejection("acct:b:m1", LockKind::Hard, t(0), t(3600), "x");
        let keys = |now| {
            table
                .snapshot_prefix("acct:a:", now)
                .into_iter()
                .map(|(k, _)| k)
                .collect::<Vec<_>>()
        };
        // `acct:a:` never matches `acct:ab:m1` nor the account key itself.
        assert_eq!(keys(t(1)), ["acct:a:m1", "acct:a:m2", "acct:a:m3"]);
        // Expired locks drop out.
        assert_eq!(keys(t(10)), ["acct:a:m1", "acct:a:m2"]);
        assert_eq!(keys(t(30)), ["acct:a:m2"]);
        let l = &table.snapshot_prefix("acct:a:", t(30))[0].1;
        assert_eq!((l.kind, l.reason.as_str()), (LockKind::Hard, "plan"));
        // Cleared locks drop out too.
        table.clear_prefix("acct:a:");
        assert!(keys(t(1)).is_empty());
        assert_eq!(table.snapshot_prefix("acct:ab:", t(1)).len(), 1);
    }
}
