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

#[derive(Debug, Default)]
pub struct QuotaLockTable {
    locks: RwLock<HashMap<String, QuotaLock>>,
}

impl QuotaLockTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install (or extend) a lock. A newer rejection always wins; an older one
    /// can never shorten an existing lock.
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
            Some(existing) => {
                let kind = if existing.kind == LockKind::Hard || kind == LockKind::Hard {
                    LockKind::Hard
                } else {
                    LockKind::Transient
                };
                existing.kind = kind;
                existing.rejected_at = existing.rejected_at.max(next.rejected_at);
                existing.until = existing.until.max(next.until);
                if next.rejected_at >= existing.rejected_at {
                    existing.reason = next.reason;
                }
            }
            None => {
                g.insert(target.to_string(), next);
            }
        }
    }

    /// Clear the lock only when the success was sent at or after the rejection.
    /// Returns `true` when a lock was cleared.
    pub fn observe_success(&self, target: &str, sent_at: DateTime<Utc>) -> bool {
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

    pub fn clear(&self, target: &str) {
        self.locks.write().remove(target);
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
    fn lock_expires() {
        let table = QuotaLockTable::new();
        table.observe_rejection("a", LockKind::Transient, t(0), t(3), "x");
        assert!(table.get("a", t(2)).is_some());
        assert!(table.get("a", t(3)).is_none());
    }
}
