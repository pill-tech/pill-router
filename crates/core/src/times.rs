//! Which times read from outside (a provider's reply, a harness's file, an
//! API caller) can be meant. A number that is absurd but fits in chrono's
//! range is no time: past the year 9999 it is written as `+33714-...`, which
//! neither [`DateTime::parse_from_rfc3339`] nor a browser reads back and which
//! sorts before `2026` as text, and as a token's expiry it outranks every
//! real one.

use chrono::{DateTime, Datelike, Duration, Utc};

/// The furthest a time given as a number of seconds from now may be from it,
/// either way.
pub const MAX_SECS_FROM_NOW: i64 = 366 * 24 * 3600;

/// `t`, unless it is outside the years 1970 to 9999 (UTC).
pub fn plausible_time(t: DateTime<Utc>) -> Option<DateTime<Utc>> {
    (1970..=9999).contains(&t.year()).then_some(t)
}

/// The time `by` after `now`. `None` when that is more than
/// [`MAX_SECS_FROM_NOW`] away, either way.
pub fn time_from(now: DateTime<Utc>, by: Duration) -> Option<DateTime<Utc>> {
    if by.abs() > Duration::seconds(MAX_SECS_FROM_NOW) {
        return None;
    }
    now.checked_add_signed(by)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_outside_1970_to_9999_are_none() {
        let first = DateTime::UNIX_EPOCH;
        let last = DateTime::from_timestamp(253_402_300_799, 999_999_999).unwrap();
        for t in [first, last] {
            assert_eq!(plausible_time(t), Some(t));
        }
        let ns = Duration::nanoseconds(1);
        for t in [
            first - ns,
            last + ns,
            DateTime::<Utc>::MIN_UTC,
            DateTime::<Utc>::MAX_UTC,
        ] {
            assert_eq!(plausible_time(t), None, "{t}");
        }
    }

    #[test]
    fn times_more_than_366_days_from_now_are_none() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let most = Duration::days(366);
        for by in [most, -most, Duration::zero()] {
            assert_eq!(time_from(now, by), Some(now + by));
        }
        let ns = Duration::nanoseconds(1);
        for by in [most + ns, -most - ns, Duration::MAX, Duration::MIN] {
            assert_eq!(time_from(now, by), None, "{by}");
        }
    }
}
