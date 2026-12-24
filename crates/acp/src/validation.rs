//! Account verification seen live (`validation_required`).
//!
//! Antigravity's quota poll (`loadCodeAssist`) can say an account is fine
//! while Google refuses its first real inference until the account is
//! verified (the harness streams "Verify your account to continue."). Such a
//! verdict, seen on a live turn or reported by a grant lessee, is latched:
//! besides the pool's `validation_required` flag and the stored status, the
//! account gets [`META_VALIDATION_OBSERVED`] (when it was seen), and a poll
//! that reports no verification problem keeps the account flagged while the
//! latch is set (see [`crate::pollers::apply_poll_result_at`]). A flag a poll
//! raised itself is not latched and clears with the next poll that says so.
//!
//! The latch lifts on evidence the account works again or was dealt with: a
//! fresh sign-in, the operator re-enabling the account, a live turn on it
//! that was sent after the latch and succeeded, or `ok` grant feedback
//! arriving at least [`VALIDATION_LATCH_SETTLE_SECS`] after the latch (an
//! earlier `ok` may be about a token used before the challenge).

use chrono::{DateTime, Utc};
use pill_router_core::events::set_account_status_noting_signin;
use pill_router_core::routing::ModelPoolRouter;
use pill_router_core::{CoreResult, Database, SubscriptionProvider};

/// Account meta key: when a live turn or grant feedback last saw the account
/// need verification (RFC 3339).
pub const META_VALIDATION_OBSERVED: &str = "validation_observed_at";

/// How long after the latch `ok` grant feedback is still taken to be about a
/// token used before the challenge (and so does not lift it).
pub const VALIDATION_LATCH_SETTLE_SECS: i64 = 60;

/// Flag `account_id` `validation_required` as seen live at `now`: the pool's
/// quota flag, the latch, and the stored status with `reason` (a fixed or
/// redacted text, never a sign-in link). Returns the status it replaced.
pub fn latch_validation_required(
    pool: &ModelPoolRouter,
    db: &Database,
    account_id: &str,
    provider: SubscriptionProvider,
    reason: &str,
    now: DateTime<Utc>,
) -> CoreResult<String> {
    pool.quotas().update(account_id, provider, now, |q| {
        q.validation_required = true;
        q.updated_at = now;
    });
    let prior =
        set_account_status_noting_signin(db, account_id, "validation_required", Some(reason), now)?;
    db.set_account_meta(account_id, META_VALIDATION_OBSERVED, &now.to_rfc3339())?;
    Ok(prior)
}

/// When the latch on `account_id` was set, if it is. A value that does not
/// parse counts as set long ago (so any recovery lifts it).
pub fn validation_latched_at(db: &Database, account_id: &str) -> CoreResult<Option<DateTime<Utc>>> {
    Ok(db
        .account_meta(account_id, META_VALIDATION_OBSERVED)?
        .map(|v| {
            DateTime::parse_from_rfc3339(v.trim())
                .map(|t| t.with_timezone(&Utc))
                .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
        }))
}

/// Lift the latch on `account_id`: the latch itself, the pool's
/// `validation_required` flag (when `pool` is given) and a stored
/// `validation_required` status (back to `active`; any other status is left
/// to its own writer). Whether a latch was set.
pub fn clear_validation_latch(
    pool: Option<&ModelPoolRouter>,
    db: &Database,
    account_id: &str,
) -> CoreResult<bool> {
    if validation_latched_at(db, account_id)?.is_none() {
        return Ok(false);
    }
    db.delete_account_meta(account_id, META_VALIDATION_OBSERVED)?;
    if let Some(pool) = pool {
        pool.quotas().set_flags(account_id, None, Some(false));
    }
    if db
        .get_account(account_id)?
        .is_some_and(|a| a.status == "validation_required")
    {
        db.set_account_status(account_id, "active", None)?;
    }
    tracing::info!(account = account_id, "account verification latch lifted");
    Ok(true)
}

/// [`clear_validation_latch`] only when the latch was set at or before
/// `cutoff` (evidence from after the challenge). Whether it was lifted.
pub fn clear_validation_latch_set_by(
    pool: Option<&ModelPoolRouter>,
    db: &Database,
    account_id: &str,
    cutoff: DateTime<Utc>,
) -> CoreResult<bool> {
    match validation_latched_at(db, account_id)? {
        Some(at) if at <= cutoff => clear_validation_latch(pool, db, account_id),
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket};
    use pill_router_core::system_clock;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Sets the flag when dropped, so a panic ends the other thread too.
    struct Stop<'a>(&'a AtomicBool);

    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    /// A poll applied while the account is being flagged is kept.
    #[test]
    fn flagging_an_account_loses_no_poll() {
        let ag = SubscriptionProvider::Antigravity;
        let (pool, db) = (
            ModelPoolRouter::new(system_clock()),
            Database::open_in_memory().unwrap(),
        );
        db.upsert_account("a", ag, "", "active").unwrap();
        let done = AtomicBool::new(false);
        let lost = std::thread::scope(|s| {
            let stop = Stop(&done);
            let polls = s.spawn(|| {
                let (mut last, mut lost) = (0.0, 0);
                while !done.load(Ordering::Relaxed) {
                    pool.quotas().update("a", ag, Utc::now(), |q| {
                        let key = BucketKey::new(BucketKind::FiveHour);
                        let known = q.bucket(&key).map_or(0.0, |b| b.used_pct);
                        lost += usize::from(known != last);
                        last += 1.0;
                        q.upsert_bucket(QuotaBucket::new(key, last, None));
                    });
                }
                lost
            });
            for _ in 0..500 {
                latch_validation_required(&pool, &db, "a", ag, "verify", Utc::now()).unwrap();
            }
            drop(stop);
            polls.join().unwrap()
        });
        assert_eq!(lost, 0);
        assert!(pool.quotas().get("a").unwrap().validation_required);
    }
}
