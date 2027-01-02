//! When a Claude Code login ends.
//!
//! Anthropic ends a login 27 to 30 days after the browser sign-in, whatever
//! is renewed in between; only a new sign-in starts another. Its token answers
//! may say when. What is known is kept in the account meta (see
//! [`Database::record_login`](crate::storage::Database::record_login)) and
//! read as a range, the way Anthropic shows it.
//!
//! Not every sign-in is seen as it happens: another build, or the harness
//! itself, may do it. The activity log ([`StoredLogin::take_in_log`]) or the
//! renewals after it ([`StoredLogin::report`]) then tell of it.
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
/// Account meta key: the end a renewal last reported, which counts only once
/// another one confirms it.
pub const META_REPORTED: &str = "login_reported_end_at";
/// Account meta key: when [`META_REPORTED`] was first reported.
pub const META_REPORTED_SINCE: &str = "login_reported_since";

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
/// Two renewals report the same end when they are at most this far apart.
const SAME_END: Duration = Duration::minutes(10);
/// A second report confirms the first when it comes this long after it: an end
/// that is always the same time ahead has moved by then.
const CONFIRMS_AFTER: Duration = Duration::hours(1);
/// A confirmed end this much later than the known one is another login's.
const ANOTHER_LOGIN: Duration = Duration::days(1);
/// How far apart two notes of one moment may be: a sign-in and its line in the
/// log, which follows the first probe, or the clocks of two processes. What is
/// noted further ahead of now is from a clock that was wrong.
pub(crate) const SLACK: Duration = Duration::hours(1);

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

/// The end of a login that renewals reported, not confirmed by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportedEnd {
    pub ends: DateTime<Utc>,
    /// When it was first reported.
    pub since: DateTime<Utc>,
}

/// What is stored about the login of a Claude Code account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredLogin {
    pub account_id: String,
    /// Stored as needing a sign-in, or without a credential.
    pub needs_signin: bool,
    pub created_at: DateTime<Utc>,
    /// [`META_SIGNED_IN`], [`META_ENDS`] and [`META_WARNED`].
    pub signed_in_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
    pub warned_at: Option<DateTime<Utc>>,
    /// [`META_REPORTED`] and [`META_REPORTED_SINCE`].
    pub reported: Option<ReportedEnd>,
    /// When a credential was last stored: a sign-in or a good renewal.
    pub stored_at: Option<DateTime<Utc>>,
}

impl StoredLogin {
    /// The newest "is signed in and ready" in the activity log is from
    /// `ready_at`. Where that is a sign-in this build did not store, it began
    /// the login, and what is stored is about the one before it. Returns
    /// whether it is.
    ///
    /// A line from before the account was added is about a removed one that
    /// had its id.
    pub fn take_in_log(&mut self, ready_at: DateTime<Utc>) -> bool {
        let unseen =
            ready_at >= self.created_at && self.signed_in_at.is_none_or(|t| ready_at - t > SLACK);
        if unseen {
            self.signed_in_at = Some(ready_at);
            self.ends_at = None;
            self.warned_at = None;
            self.reported = None;
        }
        unseen
    }

    /// A renewal said, `at`, that the login ends at `ends`. That may be the
    /// real end or always the same time ahead, so it counts only when an
    /// earlier renewal said the same.
    pub fn report(&mut self, ends: DateTime<Utc>, at: DateTime<Utc>) {
        let same = |r: &ReportedEnd| (ends - r.ends).abs() <= SAME_END && r.since <= at;
        let Some(first) = self.reported.filter(same) else {
            self.reported = Some(ReportedEnd { ends, since: at });
            return;
        };
        if at - first.since < CONFIRMS_AFTER {
            return;
        }
        if ends - self.known_ends().latest > ANOTHER_LOGIN {
            // A sign-in was missed. It was not before this, and not ahead.
            let soonest = ends - Duration::days(ESTIMATE_DAYS.1);
            self.signed_in_at = Some(soonest.min(at).max(self.began()));
            self.ends_at = Some(ends);
            self.warned_at = None;
        } else if self.ends_at.is_none_or(|known| ends < known) {
            self.ends_at = Some(ends);
        }
    }

    /// When the login began, as far as is known.
    fn began(&self) -> DateTime<Utc> {
        self.signed_in_at.unwrap_or(self.created_at)
    }

    /// The stored end, else the estimate.
    fn known_ends(&self) -> LoginEnds {
        match self.ends_at {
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
        }
    }

    /// When the login ends. `None` when it has ended already (the account
    /// needs a sign-in), and when a renewal after `latest` proved it wrong.
    pub fn ends(&self) -> Option<LoginEnds> {
        let ends = self.known_ends();
        let disproved = self.stored_at.is_some_and(|t| t > ends.latest);
        (!self.needs_signin && !disproved).then_some(ends)
    }

    /// Whether the end of this login, not of one before it, was warned about.
    /// A mark well ahead of `now` is from a clock that was wrong.
    pub fn warned(&self, now: DateTime<Utc>) -> bool {
        self.warned_at
            .is_some_and(|t| t >= self.began() && t - now <= SLACK)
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
            signed_in_at: None,
            ends_at: None,
            warned_at: None,
            reported: None,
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
        assert!(l.take_in_log(day(5)));
        assert_eq!(l.ends(), range(32, 35, true), "the sign-in");
        l.ends_at = Some(day(34));
        assert_eq!(l.ends(), range(31, 34, false), "the provider's date");
    }

    #[test]
    fn a_log_line_of_a_removed_account_with_the_same_id_is_not_used() {
        let mut l = login();
        assert!(!l.take_in_log(day(-9)));
        assert_eq!(l, login());
    }

    /// A sign-in by a build that only writes the log, with and without what
    /// this one stored about the login before it.
    #[test]
    fn a_sign_in_only_the_log_knows_replaces_what_is_stored() {
        let reported = Some(ReportedEnd {
            ends: day(30),
            since: day(19),
        });
        for signed_in_at in [None, Some(day(1))] {
            for ends_at in [None, Some(day(28))] {
                let case = format!("{signed_in_at:?} {ends_at:?}");
                let mut l = StoredLogin {
                    signed_in_at,
                    ends_at,
                    warned_at: Some(day(21)),
                    reported,
                    ..login()
                };
                assert!(l.warned(day(22)), "{case}");
                assert!(l.take_in_log(day(22)), "{case}");
                assert_eq!(l.ends(), range(49, 52, true), "{case}");
                assert!(!l.warned(day(22)), "{case}");
                assert_eq!(l.reported, None, "{case}");
                assert!(!l.take_in_log(day(22)), "{case}: once");
            }
        }
    }

    /// The router's own sign-in writes its line once the first probe is done.
    #[test]
    fn the_line_of_a_stored_sign_in_changes_nothing() {
        let stored = StoredLogin {
            signed_in_at: Some(day(2)),
            ends_at: Some(day(31)),
            warned_at: Some(day(24)),
            ..login()
        };
        for (after, unseen) in [(0, false), (5, false), (60, false), (61, true)] {
            let mut l = stored.clone();
            assert_eq!(l.take_in_log(day(2) + Duration::minutes(after)), unseen);
            assert_eq!(l == stored, !unseen, "{after}");
        }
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
        let now = day(21);
        let mut l = login();
        assert!(!l.warned(now));
        l.warned_at = Some(now);
        assert!(l.warned(now));
        // Another date for the same login changes nothing.
        l.ends_at = Some(day(28));
        assert!(l.warned(now));
        assert_eq!(l.ends(), range(25, 28, false));
        // Signed in again, by a build that only wrote the log, or here.
        let mut logged = l.clone();
        assert!(logged.take_in_log(day(22)));
        assert!(!logged.warned(day(22)));
        assert_eq!(logged.ends(), range(49, 52, true));
        l.signed_in_at = Some(day(23));
        assert!(!l.warned(day(23)));
    }

    #[test]
    fn a_mark_from_a_clock_far_ahead_is_no_warning() {
        let mut l = login();
        for (minutes, warned) in [(0, true), (1, true), (60, true), (61, false)] {
            l.warned_at = Some(day(21) + Duration::minutes(minutes));
            assert_eq!(l.warned(day(21)), warned, "{minutes}");
        }
    }

    /// Reports `(minutes from day 0, end)` to a login that began on day 0.
    fn after_reports(l: &StoredLogin, reports: &[(i64, DateTime<Utc>)]) -> StoredLogin {
        let mut l = l.clone();
        for (at, ends) in reports {
            l.report(*ends, day(0) + Duration::minutes(*at));
        }
        l
    }

    #[test]
    fn a_reported_end_counts_once_it_is_confirmed() {
        let end = day(29);
        let near = |minutes| end + Duration::minutes(minutes);
        let confirmed = |reports: &[_]| after_reports(&login(), reports).ends_at;
        assert_eq!(confirmed(&[(0, end)]), None);
        assert_eq!(confirmed(&[(0, end), (59, end)]), None, "too soon");
        assert_eq!(confirmed(&[(0, end), (60, end)]), Some(end));
        // Counted from the first report, not from the last.
        assert_eq!(confirmed(&[(0, end), (59, end), (61, end)]), Some(end));
        for (minutes, ok) in [(10, true), (-10, true), (11, false), (-11, false)] {
            let second = near(minutes);
            let got = confirmed(&[(0, end), (60, second)]);
            assert_eq!(got, ok.then_some(second), "{minutes}");
        }
        // Another end starts over, and may be confirmed in its turn.
        let other = day(25);
        assert_eq!(confirmed(&[(0, end), (60, other), (90, end)]), None);
        assert_eq!(
            confirmed(&[(0, end), (60, other), (120, other)]),
            Some(other)
        );
        // First reported by a clock that was ahead.
        assert_eq!(confirmed(&[(900, end), (0, end), (60, end)]), Some(end));
        // Nothing else changes, and the estimate stands until then.
        let l = after_reports(&login(), &[(0, end)]);
        assert_eq!(l.ends(), range(27, 30, true));
        let l = after_reports(&login(), &[(0, end), (60, end)]);
        assert_eq!(l.ends(), range(26, 29, false));
        assert_eq!(l.signed_in_at, None);
    }

    /// Always 30 days ahead says nothing of this login.
    #[test]
    fn an_end_that_moves_with_the_clock_is_never_confirmed() {
        for steps in [&[480][..], &[5], &[5, 480], &[59, 1], &[61], &[3, 3, 60]] {
            let (mut at, mut reports) = (0, Vec::new());
            for step in steps.iter().cycle().take(200) {
                reports.push((at, day(30) + Duration::minutes(at)));
                at += step;
            }
            for ends_at in [None, Some(day(29))] {
                let before = StoredLogin { ends_at, ..login() };
                let after = after_reports(&before, &reports);
                assert_eq!(after.ends(), before.ends(), "{steps:?}");
                assert_eq!(after.signed_in_at, None, "{steps:?}");
            }
        }
    }

    #[test]
    fn a_confirmed_end_is_this_logins_or_tells_of_a_missed_sign_in() {
        let twice = |l: &StoredLogin, end| after_reports(l, &[(14_400, end), (14_460, end)]);
        // Of this login: the earlier end is kept.
        for (stored, says, want) in [
            (None, 20, 20),
            (None, 31, 31),
            (Some(28), 20, 20),
            (Some(28), 29, 28),
        ] {
            let l = StoredLogin {
                ends_at: stored.map(day),
                warned_at: Some(day(9)),
                ..login()
            };
            let l = twice(&l, day(says));
            assert_eq!(l.ends_at, Some(day(want)), "{stored:?} {says}");
            assert_eq!(l.signed_in_at, None, "{stored:?} {says}");
            assert!(l.warned(day(10)), "{stored:?} {says}");
        }
        // Of one that began later: on day 9, or after what is known, or, for
        // an end further ahead than 30 days, by now.
        let now = day(10) + Duration::hours(1);
        for (signed_in, stored, says, began) in [
            (None, None, 39, day(9)),
            (Some(1), None, 39, day(9)),
            (Some(1), Some(28), 39, day(9)),
            (Some(5), Some(28), 34, day(5)),
            (None, None, 90, now),
        ] {
            let case = format!("{signed_in:?} {stored:?} {says}");
            let l = StoredLogin {
                signed_in_at: signed_in.map(day),
                ends_at: stored.map(day),
                warned_at: Some(day(8)),
                ..login()
            };
            let l = twice(&l, day(says));
            assert_eq!(l.ends(), range(says - 3, says, false), "{case}");
            assert_eq!(l.signed_in_at, Some(began), "{case}");
            assert!(!l.warned(now), "{case}");
            // And only once.
            let mut again = l.clone();
            again.warned_at = Some(now);
            again.report(day(says), day(11));
            assert!(again.warned(day(11)), "{case}");
        }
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
