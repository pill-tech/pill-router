//! When a Claude Code login ends.
//!
//! Anthropic ends a login 27 to 30 days after the browser sign-in, whatever
//! is renewed in between; only a new sign-in starts another. Its token answers
//! may say when. What is known is kept in the account meta (see
//! [`Database::record_login`](crate::storage::Database::record_login)) and
//! read as a range, the way Anthropic shows it.
//!
//! Accounts signed in on one day end together, so they are warned about
//! together: [`batches`].

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::times::MAX_SECS_FROM_NOW;

/// Account meta key: when the account was last signed in.
pub const META_SIGNED_IN: &str = "login_signed_in_at";
/// Account meta key: when that login ends, as the provider said.
pub const META_ENDS: &str = "login_ends_at";
/// Account meta key: when the end of that login was warned about.
pub const META_WARNED: &str = "login_end_warned_at";

/// A login may end this many days before the date the provider gives.
const RANGE_DAYS: i64 = 3;
/// How many days after the sign-in a login ends, at the soonest and at the
/// latest, when the provider gave no date.
const ESTIMATE_DAYS: (i64, i64) = (27, 30);
/// A login is about to end this many days before the soonest it may.
const SOON_DAYS: i64 = 7;
/// Logins whose soonest end is at most this many days after the first one's
/// are one batch.
const BATCH_DAYS: i64 = 4;

/// `at`, unless a login cannot end then: in the past, or more than 366 days
/// from `now`.
pub fn usable_end(at: DateTime<Utc>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let left = at - now;
    (left > Duration::zero() && left <= Duration::seconds(MAX_SECS_FROM_NOW)).then_some(at)
}

/// When a login ends: at some moment of this range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginEnds {
    pub earliest: DateTime<Utc>,
    pub latest: DateTime<Utc>,
    /// Counted from the sign-in, not from a date the provider gave.
    pub estimated: bool,
}

impl LoginEnds {
    /// Whether it is time to sign in again.
    pub fn soon(&self, now: DateTime<Utc>) -> bool {
        self.earliest - now <= Duration::days(SOON_DAYS)
    }

    /// The range that holds all of `all`, estimated if any of them is. `None`
    /// for none.
    pub fn spanning(all: impl IntoIterator<Item = LoginEnds>) -> Option<LoginEnds> {
        all.into_iter().reduce(|a, b| LoginEnds {
            earliest: a.earliest.min(b.earliest),
            latest: a.latest.max(b.latest),
            estimated: a.estimated || b.estimated,
        })
    }
}

/// What is stored about the login of a Claude Code account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredLogin {
    pub account_id: String,
    /// Stored as needing a sign-in, or without a credential.
    pub needs_signin: bool,
    pub created_at: DateTime<Utc>,
    /// The newest "is signed in and ready" in the activity log.
    pub ready_at: Option<DateTime<Utc>>,
    /// [`META_SIGNED_IN`], [`META_ENDS`] and [`META_WARNED`].
    pub signed_in_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
    pub warned_at: Option<DateTime<Utc>>,
    /// When a credential was last stored: a sign-in or a good renewal.
    pub stored_at: Option<DateTime<Utc>>,
}

impl StoredLogin {
    /// When the login began, as far as is known. A line in the log from before
    /// the account was added is about a removed one that had its id.
    fn began(&self) -> DateTime<Utc> {
        self.signed_in_at
            .or(self.ready_at.filter(|t| *t >= self.created_at))
            .unwrap_or(self.created_at)
    }

    /// When the login ends. `None` when it has ended already (the account
    /// needs a sign-in), and when a renewal after `latest` proved it wrong.
    pub fn ends(&self) -> Option<LoginEnds> {
        if self.needs_signin {
            return None;
        }
        let ends = match self.ends_at {
            Some(latest) => LoginEnds {
                earliest: latest - Duration::days(RANGE_DAYS),
                latest,
                estimated: false,
            },
            None => LoginEnds {
                earliest: self.began() + Duration::days(ESTIMATE_DAYS.0),
                latest: self.began() + Duration::days(ESTIMATE_DAYS.1),
                estimated: true,
            },
        };
        let disproved = self.stored_at.is_some_and(|t| t > ends.latest);
        (!disproved).then_some(ends)
    }

    /// Whether the end of this login, not of one before it, was warned about.
    pub fn warned(&self) -> bool {
        self.warned_at.is_some_and(|t| t >= self.began())
    }
}

/// The logins to warn about now, one batch per warning. The one that ends
/// first opens a batch once its end is [`LoginEnds::soon`], and takes in those
/// that end up to [`BATCH_DAYS`] later.
pub fn batches(
    mut logins: Vec<(String, LoginEnds)>,
    now: DateTime<Utc>,
) -> Vec<Vec<(String, LoginEnds)>> {
    logins.sort_by(|a, b| (a.1.earliest, &a.0).cmp(&(b.1.earliest, &b.0)));
    let mut out = Vec::new();
    while let Some((_, first)) = logins.first()
        && first.soon(now)
    {
        let until = first.earliest + Duration::days(BATCH_DAYS);
        let later = logins.split_off(logins.partition_point(|(_, e)| e.earliest <= until));
        out.push(std::mem::replace(&mut logins, later));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(n: i64) -> DateTime<Utc> {
        "2026-12-01T12:00:00Z".parse::<DateTime<Utc>>().unwrap() + Duration::days(n)
    }

    /// An account added on day 0 and renewed on day 20.
    fn login() -> StoredLogin {
        StoredLogin {
            account_id: "cc".into(),
            needs_signin: false,
            created_at: day(0),
            ready_at: None,
            signed_in_at: None,
            ends_at: None,
            warned_at: None,
            stored_at: Some(day(20)),
        }
    }

    fn range(earliest: i64, latest: i64, estimated: bool) -> Option<LoginEnds> {
        Some(LoginEnds {
            earliest: day(earliest),
            latest: day(latest),
            estimated,
        })
    }

    #[test]
    fn the_best_known_date_wins() {
        let mut l = login();
        assert_eq!(l.ends(), range(27, 30, true), "the day it was added");
        l.ready_at = Some(day(5));
        assert_eq!(l.ends(), range(32, 35, true), "the log");
        l.signed_in_at = Some(day(6));
        assert_eq!(l.ends(), range(33, 36, true), "the stored sign-in");
        l.ends_at = Some(day(34));
        assert_eq!(l.ends(), range(31, 34, false), "the provider's date");
    }

    #[test]
    fn a_log_line_of_a_removed_account_with_the_same_id_is_not_used() {
        let l = StoredLogin {
            ready_at: Some(day(-9)),
            ..login()
        };
        assert_eq!(l.ends(), range(27, 30, true));
    }

    #[test]
    fn a_login_that_ended_or_outlived_its_date_has_none() {
        let l = StoredLogin {
            needs_signin: true,
            ..login()
        };
        assert_eq!(l.ends(), None);
        for ends_at in [None, Some(day(30))] {
            let mut l = StoredLogin { ends_at, ..login() };
            l.stored_at = Some(day(30));
            assert!(l.ends().is_some(), "{ends_at:?}");
            l.stored_at = Some(day(30) + Duration::seconds(1));
            assert_eq!(l.ends(), None, "{ends_at:?}");
            l.stored_at = None;
            assert!(l.ends().is_some(), "{ends_at:?}");
        }
    }

    #[test]
    fn a_warning_counts_for_the_login_it_was_about() {
        let mut l = login();
        assert!(!l.warned());
        l.warned_at = Some(day(21));
        assert!(l.warned());
        // Another date for the same login changes nothing.
        l.ends_at = Some(day(28));
        assert!(l.warned());
        // Signed in again, here or by a build that only wrote the log.
        l.ready_at = Some(day(22));
        assert!(!l.warned());
        l.signed_in_at = Some(day(23));
        assert!(!l.warned());
    }

    #[test]
    fn a_usable_end_is_ahead_and_within_366_days() {
        let now = day(0);
        for (at, ok) in [
            (day(30), true),
            (now + Duration::seconds(1), true),
            (day(366), true),
            (day(366) + Duration::seconds(1), false),
            (now, false),
            (day(-1), false),
            (DateTime::<Utc>::MAX_UTC, false),
            (DateTime::<Utc>::MIN_UTC, false),
        ] {
            assert_eq!(usable_end(at, now), ok.then_some(at), "{at}");
        }
    }

    #[test]
    fn a_batch_opens_a_week_ahead_and_takes_in_four_days() {
        let at = |id: &str, d: i64| (id.to_string(), range(d, d + 3, true).unwrap());
        let ids = |now| {
            let all = vec![
                at("d", 12),
                at("b", 14),
                at("a", 10),
                at("c", 15),
                at("e", 10),
            ];
            batches(all, now)
                .into_iter()
                .map(|b| b.into_iter().map(|(id, _)| id).collect::<String>())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(day(3) - Duration::seconds(1)), [""; 0]);
        assert_eq!(ids(day(3)), ["aedb"]);
        assert_eq!(ids(day(8)), ["aedb", "c"]);
        assert!(batches(Vec::new(), day(0)).is_empty());
    }

    #[test]
    fn a_span_holds_every_range() {
        let all = [
            range(9, 12, false),
            range(8, 11, true),
            range(10, 13, false),
        ];
        assert_eq!(
            LoginEnds::spanning(all.into_iter().flatten()),
            range(8, 13, true)
        );
        assert_eq!(LoginEnds::spanning([]), None);
    }
}
