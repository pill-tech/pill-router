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

/// The last second of the year 9999.
const LAST_SECOND: DateTime<Utc> = DateTime::from_timestamp(253_402_300_799, 0).unwrap();

/// `t`, unless it is outside the years 1970 to 9999 (UTC).
///
/// For a time that is as good as unknown when it is absurd: a quota window's
/// reset, a token's expiry. Not for one that keeps something closed, such as a
/// banked reset's start, cooldown or expiry: without the date it would open.
/// [`nearest_plausible_time`] keeps that closed.
pub fn plausible_time(t: DateTime<Utc>) -> Option<DateTime<Utc>> {
    (1970..=9999).contains(&t.year()).then_some(t)
}

/// `t`, or the nearer end of the years 1970 to 9999 (UTC) when it is outside
/// them: long past stays past, far off stays far off, and it reads back.
pub fn nearest_plausible_time(t: DateTime<Utc>) -> DateTime<Utc> {
    plausible_time(t).unwrap_or(if t < DateTime::UNIX_EPOCH {
        DateTime::UNIX_EPOCH
    } else {
        LAST_SECOND
    })
}

/// The time `by` after `now`. `None` when that is more than
/// [`MAX_SECS_FROM_NOW`] away, either way.
pub fn time_from(now: DateTime<Utc>, by: Duration) -> Option<DateTime<Utc>> {
    if by.abs() > Duration::seconds(MAX_SECS_FROM_NOW) {
        return None;
    }
    now.checked_add_signed(by)
}

/// When a quota banner says the limit resets "in 3 days, 59 minutes" (or
/// "resets in 1 day, 2 hours, 5 minutes", "reset in 45 minutes", ...), the
/// moment that happens counted from `now`. Units are days, hours, minutes and
/// seconds (singular or plural, case-insensitive), separated by commas,
/// "and" or whitespace. `None` when no such phrase is found, the duration is
/// zero, or it is more than 366 days.
pub fn reset_in_text(text: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let lower = text.to_ascii_lowercase();
    let rest = lower.match_indices("reset").find_map(|(i, _)| {
        let after = &lower[i + "reset".len()..];
        let after = after.strip_prefix('s').unwrap_or(after);
        let trimmed = after.trim_start();
        if trimmed.len() == after.len() {
            return None;
        }
        trimmed
            .strip_prefix("in")
            .filter(|r| r.starts_with(char::is_whitespace))
    })?;
    let mut words = rest
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty());
    let mut total: i64 = 0;
    while let Some(word) = words.next() {
        if word == "and" {
            continue;
        }
        let Ok(n) = word.parse::<u32>() else { break };
        let Some(raw_unit) = words.next() else { break };
        let unit = raw_unit.trim_end_matches(|c: char| !c.is_ascii_alphabetic());
        let secs: i64 = match unit {
            "day" | "days" => 86_400,
            "hour" | "hours" => 3_600,
            "minute" | "minutes" => 60,
            "second" | "seconds" => 1,
            _ => break,
        };
        total = total.checked_add(i64::from(n).checked_mul(secs)?)?;
        // A sentence ends the duration.
        if raw_unit.ends_with('.') {
            break;
        }
    }
    if total <= 0 {
        return None;
    }
    time_from(now, Duration::try_seconds(total)?)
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
            assert_eq!(nearest_plausible_time(t), t);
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
        for (t, nearest) in [
            (first - ns, "1970-01-01T00:00:00+00:00"),
            (DateTime::<Utc>::MIN_UTC, "1970-01-01T00:00:00+00:00"),
            (last + ns, "9999-12-31T23:59:59+00:00"),
            (DateTime::<Utc>::MAX_UTC, "9999-12-31T23:59:59+00:00"),
        ] {
            assert_eq!(nearest_plausible_time(t).to_rfc3339(), nearest, "{t}");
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
