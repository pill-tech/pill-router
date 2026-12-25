//! Accounts whose banked resets the provider does not list.

use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use std::collections::HashMap;

/// Since when each account's list of banked resets has not loaded, without a
/// break, and when resets dropped for want of a list were last logged, as far
/// as this process saw: a restart starts over.
#[derive(Debug, Default)]
pub struct ResetListBoard {
    since: Mutex<HashMap<String, DateTime<Utc>>>,
    drop_logged: Mutex<HashMap<String, DateTime<Utc>>>,
}

impl ResetListBoard {
    /// Note that the list did not load at `now`. Returns when that began.
    pub fn failed(&self, account_id: &str, now: DateTime<Utc>) -> DateTime<Utc> {
        let mut since = self.since.lock();
        let began = since.entry(account_id.to_string()).or_insert(now);
        // The clock may have been set back since.
        *began = now.min(*began);
        *began
    }

    /// The provider answered, with a list or without: nothing is kept.
    pub fn loaded(&self, account_id: &str) {
        self.since.lock().remove(account_id);
    }

    /// Whether to log that the account's resets were dropped because an answer
    /// had no list: at most once an hour. Notes `now` when it is.
    pub fn drop_log_due(&self, account_id: &str, now: DateTime<Utc>) -> bool {
        let mut logged = self.drop_logged.lock();
        // One from later than now: the clock was set back since.
        let recent = |at: &DateTime<Utc>| *at <= now && now - *at < Duration::hours(1);
        if logged.get(account_id).is_some_and(recent) {
            return false;
        }
        logged.insert(account_id.to_string(), now);
        true
    }

    /// The account is gone.
    pub fn forget(&self, account_id: &str) {
        self.since.lock().remove(account_id);
        self.drop_logged.lock().remove(account_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drop_is_logged_once_an_hour_per_account() {
        let b = ResetListBoard::default();
        let now = Utc::now();
        assert!(b.drop_log_due("a", now));
        assert!(b.drop_log_due("b", now));
        // A list in between does not make it news again.
        b.loaded("a");
        assert!(!b.drop_log_due("a", now + Duration::minutes(59)));
        assert!(b.drop_log_due("a", now + Duration::hours(1)));
        // The clock was set back.
        assert!(b.drop_log_due("a", now));
        assert!(!b.drop_log_due("a", now));
        // Removed, and added again under the same id.
        b.forget("a");
        assert!(b.drop_log_due("a", now));
    }
}
