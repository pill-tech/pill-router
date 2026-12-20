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
use std::sync::Arc;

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

/// A change to a lock, as a [`LockObserver`] sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LockChange<'a> {
    /// A lock was installed, or an active one changed (longer, harder, or a
    /// new reason). `lock` is the lock as it now stands.
    Installed {
        target: &'a str,
        lock: &'a QuotaLock,
    },
    /// A lock was removed from the table. `lock` is the lock removed: usually
    /// still running, but a clear can also remove one that has run out and
    /// was still kept (observers holding a clock can tell).
    Cleared {
        target: &'a str,
        lock: &'a QuotaLock,
    },
    /// Every lock and streak whose key starts with `prefix` was just dropped
    /// ([`QuotaLockTable::clear_prefix`]). Sent once per call, after the
    /// [`LockChange::Cleared`] of each lock it removed, and also when it
    /// removed none: state kept beside the table under those keys (such as
    /// counters of a lock not installed yet) can be dropped with them.
    PrefixCleared { prefix: &'a str },
}

/// Told about every lock install, every removal of a lock from the table,
/// and every prefix clear ([`LockChange`]); never about a lock simply
/// running out. Called after the table's own locks are released, so it may
/// read the table; it must not block for long.
pub trait LockObserver: Send + Sync {
    fn on_change(&self, change: LockChange<'_>);
}

/// The table's observers, told in the order they were added.
#[derive(Default)]
struct Observers(RwLock<Vec<Arc<dyn LockObserver>>>);

impl Observers {
    /// A copy of the list, so no observer runs under the list's lock (an
    /// observer may then add another without deadlocking).
    fn current(&self) -> Vec<Arc<dyn LockObserver>> {
        self.0.read().clone()
    }
}

impl std::fmt::Debug for Observers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} LockObserver(s)", self.0.read().len())
    }
}

#[derive(Debug, Default)]
pub struct QuotaLockTable {
    locks: RwLock<HashMap<String, QuotaLock>>,
    streaks: RwLock<HashMap<String, TransientStreak>>,
    observers: Observers,
}

impl QuotaLockTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Report every later lock change to `observer` too, after the
    /// observers added before it. Each change reaches every observer in that
    /// order, always with the table's own locks released.
    pub fn add_observer(&self, observer: Arc<dyn LockObserver>) {
        self.observers.0.write().push(observer);
    }

    /// Tell every observer each of `changes`, in order: one change reaches
    /// all observers (in the order they were added) before the next.
    fn notify(&self, changes: &[LockChange<'_>]) {
        if changes.is_empty() {
            return;
        }
        let observers = self.observers.current();
        for c in changes {
            for o in &observers {
                o.on_change(*c);
            }
        }
    }

    fn notify_installed(&self, target: &str, lock: &QuotaLock) {
        self.notify(&[LockChange::Installed { target, lock }]);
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
        let changed = match g.get_mut(target) {
            Some(existing) if existing.active_at(next.rejected_at) => {
                let before = (existing.kind, existing.until, existing.reason.clone());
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
                (before != (existing.kind, existing.until, existing.reason.clone()))
                    .then(|| existing.clone())
            }
            _ => {
                g.insert(target.to_string(), next.clone());
                Some(next)
            }
        };
        drop(g);
        if let Some(lock) = changed {
            self.notify_installed(target, &lock);
        }
    }

    /// Put back a lock read from storage after a restart, exactly as given:
    /// observers are not told (the lock was recorded when it was first
    /// installed). A lock already running on `target` at `now` is kept as it
    /// is, so a restore never extends, shortens or replaces one; a `lock`
    /// that has run out by `now` is dropped. Returns whether it was put back.
    pub fn restore(&self, target: &str, lock: QuotaLock, now: DateTime<Utc>) -> bool {
        if !lock.active_at(now) {
            return false;
        }
        let mut g = self.locks.write();
        if g.get(target).is_some_and(|l| l.active_at(now)) {
            return false;
        }
        g.insert(target.to_string(), lock);
        true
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
        let removed = match g.get(target) {
            Some(lock) if lock.rejected_at > sent_at => None,
            Some(_) => g.remove(target),
            None => None,
        };
        drop(g);
        self.cleared_one(target, removed)
    }

    /// Report `removed` (a lock just taken off `target`); returns whether a
    /// lock was removed at all. The observer judges whether it had already
    /// run out (it holds the clock).
    fn cleared_one(&self, target: &str, removed: Option<QuotaLock>) -> bool {
        let Some(lock) = removed else {
            return false;
        };
        self.notify(&[LockChange::Cleared {
            target,
            lock: &lock,
        }]);
        true
    }

    /// Clear `target`'s lock only when it is a hard lock installed at or
    /// before `sent_at`. Transient locks and the transient streak are left
    /// alone: a quota snapshot that is not a rejection says the account has
    /// quota again, not that a transient failure has passed. Returns `true`
    /// when a lock was cleared.
    pub fn clear_hard_lock(&self, target: &str, sent_at: DateTime<Utc>) -> bool {
        let mut g = self.locks.write();
        let removed = match g.get(target) {
            Some(lock) if lock.kind == LockKind::Hard && lock.rejected_at <= sent_at => {
                g.remove(target)
            }
            _ => None,
        };
        drop(g);
        self.cleared_one(target, removed)
    }

    /// Clear `target`'s lock only while `may_clear` says it may go, judged
    /// under the table's write lock (so a lock replaced since the caller
    /// read it is judged as it now stands). The transient streak is left
    /// alone. Returns `true` when a lock was cleared.
    pub fn clear_if(&self, target: &str, may_clear: impl FnOnce(&QuotaLock) -> bool) -> bool {
        let mut g = self.locks.write();
        let removed = match g.get(target) {
            Some(lock) if may_clear(lock) => g.remove(target),
            _ => None,
        };
        drop(g);
        self.cleared_one(target, removed)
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
        let removed = self.locks.write().remove(target);
        self.streaks.write().remove(target);
        self.cleared_one(target, removed);
    }

    /// Clear every lock and streak whose key starts with `prefix`, such as
    /// all of one account's per-model locks (`acct:{id}:`). Observers see a
    /// [`LockChange::Cleared`] per lock removed, then one
    /// [`LockChange::PrefixCleared`]. Returns the keys of the locks removed,
    /// sorted.
    pub fn clear_prefix(&self, prefix: &str) -> Vec<String> {
        let mut removed = Vec::new();
        self.locks.write().retain(|k, l| {
            let keep = !k.starts_with(prefix);
            if !keep {
                removed.push((k.clone(), l.clone()));
            }
            keep
        });
        self.streaks.write().retain(|k, _| !k.starts_with(prefix));
        removed.sort_by(|a, b| a.0.cmp(&b.0));
        let mut changes: Vec<LockChange<'_>> = removed
            .iter()
            .map(|(target, lock)| LockChange::Cleared { target, lock })
            .collect();
        changes.push(LockChange::PrefixCleared { prefix });
        self.notify(&changes);
        drop(changes);
        removed.into_iter().map(|(k, _)| k).collect()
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
    fn clear_if_removes_only_a_lock_the_check_accepts_and_reports_it() {
        let table = QuotaLockTable::new();
        let seen = Arc::new(Seen::default());
        table.add_observer(seen.clone());
        table.observe_rejection("k", LockKind::Hard, t(0), t(100), "excluded");
        assert!(!table.clear_if("k", |l| l.reason == "other"));
        assert!(!table.clear_if("missing", |_| true));
        assert!(table.get("k", t(1)).is_some());
        assert!(table.clear_if("k", |l| l.reason == "excluded"));
        assert!(table.get("k", t(1)).is_none());
        assert_eq!(
            seen.0.lock().last().map(String::as_str),
            Some("-k excluded")
        );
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

    #[derive(Default)]
    struct Seen(parking_lot::Mutex<Vec<String>>);

    impl LockObserver for Seen {
        fn on_change(&self, change: LockChange<'_>) {
            let line = match change {
                LockChange::Installed { target, lock } => {
                    format!("+{target} {:?} {}", lock.kind, lock.reason)
                }
                LockChange::Cleared { target, lock } => format!("-{target} {}", lock.reason),
                LockChange::PrefixCleared { prefix } => format!("-{prefix}*"),
            };
            self.0.lock().push(line);
        }
    }

    #[test]
    fn the_observer_sees_installs_changes_and_releases_once_each() {
        let table = QuotaLockTable::new();
        let seen = Arc::new(Seen::default());
        table.add_observer(seen.clone());
        table.observe_rejection("acct:a", LockKind::Transient, t(0), t(30), "429");
        // The same lock again changes nothing: not reported.
        table.observe_rejection("acct:a", LockKind::Transient, t(1), t(30), "429");
        // Harder: reported.
        table.observe_rejection("acct:a", LockKind::Hard, t(2), t(3600), "quota");
        // A success sent before the rejection clears nothing.
        assert!(!table.observe_success("acct:a", t(1)));
        assert!(table.observe_success("acct:a", t(5)));
        table.observe_rejection("acct:a:m", LockKind::Hard, t(0), t(60), "plan");
        table.observe_rejection("acct:a:n", LockKind::Hard, t(0), t(60), "plan");
        table.clear_prefix("acct:a:");
        table.observe_rejection("acct:b", LockKind::Hard, t(0), t(60), "q");
        assert!(table.clear_hard_lock("acct:b", t(1)));
        // Clearing what is not there reports nothing.
        table.clear("acct:b");
        assert_eq!(
            *seen.0.lock(),
            [
                "+acct:a Transient 429",
                "+acct:a Hard quota",
                "-acct:a quota",
                "+acct:a:m Hard plan",
                "+acct:a:n Hard plan",
                "-acct:a:m plan",
                "-acct:a:n plan",
                "-acct:a:*",
                "+acct:b Hard q",
                "-acct:b q",
            ]
        );
    }

    /// Logs every change it sees under its name into a shared journal.
    struct Named(&'static str, Arc<parking_lot::Mutex<Vec<String>>>);

    impl LockObserver for Named {
        fn on_change(&self, change: LockChange<'_>) {
            let what = match change {
                LockChange::Installed { target, .. } => format!("+{target}"),
                LockChange::Cleared { target, .. } => format!("-{target}"),
                LockChange::PrefixCleared { prefix } => format!("-{prefix}*"),
            };
            self.1.lock().push(format!("{} {what}", self.0));
        }
    }

    #[test]
    fn every_observer_sees_every_change_in_the_order_they_were_added() {
        let table = QuotaLockTable::new();
        let journal = Arc::new(parking_lot::Mutex::new(Vec::new()));
        table.add_observer(Arc::new(Named("one", journal.clone())));
        table.add_observer(Arc::new(Named("two", journal.clone())));
        table.observe_rejection("acct:a:m", LockKind::Transient, t(0), t(30), "x");
        table.observe_rejection("acct:a:n", LockKind::Hard, t(0), t(60), "y");
        table.clear("acct:a:m");
        table.clear_prefix("acct:a:");
        // A prefix clear that removes nothing is still reported once.
        table.clear_prefix("acct:z:");
        assert_eq!(
            *journal.lock(),
            [
                "one +acct:a:m",
                "two +acct:a:m",
                "one +acct:a:n",
                "two +acct:a:n",
                "one -acct:a:m",
                "two -acct:a:m",
                "one -acct:a:n",
                "two -acct:a:n",
                "one -acct:a:*",
                "two -acct:a:*",
                "one -acct:z:*",
                "two -acct:z:*",
            ]
        );
    }

    /// Reads the table (locks and streaks) from inside `on_change`, as the
    /// contract allows.
    struct Reader(Arc<QuotaLockTable>, parking_lot::Mutex<usize>);

    impl LockObserver for Reader {
        fn on_change(&self, _: LockChange<'_>) {
            let _ = self.0.snapshot(t(0));
            let _ = self.0.transient_streak("acct:a:m");
            *self.1.lock() += 1;
        }
    }

    #[test]
    fn observers_run_with_the_tables_locks_released() {
        let table = Arc::new(QuotaLockTable::new());
        let reader = Arc::new(Reader(table.clone(), parking_lot::Mutex::new(0)));
        table.add_observer(reader.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        // On its own thread, so a change sent under the table's (not
        // reentrant) locks fails the test instead of hanging it.
        let worker = table.clone();
        std::thread::spawn(move || {
            worker.record_transient("acct:a:m", t(0), t(0));
            worker.observe_rejection("acct:a:m", LockKind::Transient, t(0), t(30), "x");
            worker.observe_rejection("acct:a:m", LockKind::Hard, t(1), t(60), "y");
            worker.observe_success("acct:a:m", t(5));
            worker.observe_rejection("acct:a:m", LockKind::Hard, t(6), t(60), "z");
            worker.clear_hard_lock("acct:a:m", t(7));
            worker.observe_rejection("acct:a:m", LockKind::Hard, t(8), t(60), "w");
            worker.clear("acct:a:m");
            worker.observe_rejection("acct:a:m", LockKind::Hard, t(9), t(60), "v");
            worker.clear_prefix("acct:a:");
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(30))
            .expect("an observer ran under the table's locks: deadlock");
        // 5 installs (one per lock and one change), 4 removals, 1 prefix.
        assert_eq!(*reader.1.lock(), 10);
    }

    #[test]
    fn restore_puts_back_a_running_lock_silently_and_never_replaces_one() {
        struct Count(parking_lot::Mutex<u32>);
        impl LockObserver for Count {
            fn on_change(&self, _: LockChange<'_>) {
                *self.0.lock() += 1;
            }
        }
        let table = QuotaLockTable::new();
        let seen = Arc::new(Count(parking_lot::Mutex::new(0)));
        table.add_observer(seen.clone());
        let lock = |until: i64, reason: &str| QuotaLock {
            kind: LockKind::Hard,
            rejected_at: t(0),
            until: t(until),
            reason: reason.into(),
        };
        assert!(table.restore("a", lock(3600, "stored"), t(10)));
        assert_eq!(table.get("a", t(10)), Some(lock(3600, "stored")));
        // Already ended: not put back.
        assert!(!table.restore("b", lock(5, "ended"), t(10)));
        assert!(table.get("b", t(10)).is_none());
        // A running lock is kept as it is, longer or shorter.
        table.observe_rejection("c", LockKind::Hard, t(8), t(600), "live");
        assert!(!table.restore("c", lock(7200, "stored"), t(10)));
        assert_eq!(table.get("c", t(10)).unwrap().until, t(600));
        // An ended lock still kept in the table is replaced.
        table.observe_rejection("d", LockKind::Transient, t(1), t(5), "old");
        assert!(table.restore("d", lock(900, "stored"), t(10)));
        assert_eq!(table.get("d", t(10)).unwrap().reason, "stored");
        // Only the two live installs reached the observer.
        assert_eq!(*seen.0.lock(), 2);
        // A restored lock heals like any other.
        assert!(table.observe_success("a", t(20)));
    }
}
