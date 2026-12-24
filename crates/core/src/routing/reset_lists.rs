//! Accounts whose list of banked resets does not load.

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use std::collections::HashMap;

/// Since when each account's list of banked resets has not loaded, without a
/// break, as far as this process saw: a restart starts over.
#[derive(Debug, Default)]
pub struct ResetListBoard {
    since: Mutex<HashMap<String, DateTime<Utc>>>,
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

    /// The list loaded, or the account is gone.
    pub fn forget(&self, account_id: &str) {
        self.since.lock().remove(account_id);
    }
}
