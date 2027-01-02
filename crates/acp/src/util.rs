//! Small shared helpers: lenient time parsing and private file/dir creation.

use chrono::{DateTime, Duration, TimeZone, Utc};
use pill_router_core::login_end::usable_end;
use pill_router_core::times::{
    MAX_SECS_FROM_NOW, nearest_plausible_time, plausible_time, time_from,
};
use serde_json::Value;
use std::path::Path;

/// Parse a timestamp from RFC 3339 text, unix seconds or unix milliseconds.
/// `None` outside the years 1970 to 9999.
pub fn parse_time(v: &Value) -> Option<DateTime<Utc>> {
    read_time(v).and_then(plausible_time)
}

/// [`parse_time`] for a date that keeps something closed: one outside the
/// years 1970 to 9999 is moved to the nearer end of them, not dropped.
pub fn parse_time_to_limit(v: &Value) -> Option<DateTime<Utc>> {
    read_time(v).map(nearest_plausible_time)
}

/// The time `v` names, however far off. A number past chrono's range is the
/// last time it has.
pub(crate) fn read_time(v: &Value) -> Option<DateTime<Utc>> {
    match v {
        Value::String(s) => read_time_str(s),
        Value::Number(n) => {
            let f = n.as_f64()?;
            unix_to_time(f)
        }
        _ => None,
    }
}

fn read_time_str(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d.with_timezone(&Utc));
    }
    if let Ok(f) = s.parse::<f64>() {
        return unix_to_time(f);
    }
    None
}

/// The start of the year 2000 in unix milliseconds.
const MILLIS_OF_2000: f64 = 946_684_800_000.0;

fn unix_to_time(f: f64) -> Option<DateTime<Utc>> {
    if !f.is_finite() || f <= 0.0 {
        return None;
    }
    // Milliseconds only if they give the year 2000 or later: as seconds such a
    // number is far past the year 9999.
    let secs = if f >= MILLIS_OF_2000 { f / 1000.0 } else { f };
    let t = Utc.timestamp_opt(secs as i64, 0).single();
    Some(t.unwrap_or(DateTime::<Utc>::MAX_UTC))
}

/// The time `secs` seconds after `now`. `None` when `secs` is not a finite
/// number or more than 366 days, either way: it usually comes from a
/// provider's reply, and no token or quota window lasts that long.
pub fn secs_from(now: DateTime<Utc>, secs: f64) -> Option<DateTime<Utc>> {
    if !secs.is_finite() {
        return None;
    }
    // Not rounded before it is compared: a part of a second over is over.
    if secs.abs() > MAX_SECS_FROM_NOW as f64 {
        return None;
    }
    time_from(now, Duration::try_seconds(secs as i64)?)
}

/// When a Claude Code login ends, from the seconds left (a token answer's
/// `refresh_token_expires_in`). `None` for anything a login cannot last.
pub(crate) fn login_end_in(v: Option<&Value>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    usable_end(secs_from(now, num(v)?)?, now)
}

/// [`login_end_in`] from a date (`refreshTokenExpiresAt` in the harness's file).
pub(crate) fn login_end_at(v: Option<&Value>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    usable_end(parse_time(v?)?, now)
}

/// Read a number field that may be a JSON number or numeric string.
pub fn num(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().trim_end_matches('%').parse().ok(),
        _ => None,
    }
}

/// First present key among `keys`.
pub fn first<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|k| obj.get(*k).filter(|v| !v.is_null()))
}

/// Create `dir` (and parents) with owner-only permissions on the leaf.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Write `bytes` to `path` with owner-only (0600) permissions, atomically,
/// making its directory private too.
pub fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    pill_router_core::layout::write_private_file(path, bytes).map_err(|e| match e {
        pill_router_core::CoreError::Io(e) => e,
        e => std::io::Error::other(e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn times() {
        let a = parse_time(&json!("2030-01-01T00:00:00Z")).unwrap();
        let b = parse_time(&json!(1_893_456_000)).unwrap();
        let c = parse_time(&json!(1_893_456_000_000u64)).unwrap();
        assert_eq!(a, b);
        assert_eq!(b, c);
        assert!(parse_time(&json!(null)).is_none());
        assert_eq!(num(Some(&json!("42%"))), Some(42.0));
    }

    #[test]
    fn seconds_from_now_are_none_out_of_range() {
        let now = Utc::now();
        assert_eq!(secs_from(now, 90.9), Some(now + Duration::seconds(90)));
        assert_eq!(secs_from(now, -90.0), Some(now - Duration::seconds(90)));
        assert_eq!(secs_from(now, 0.0), Some(now));
        // `try_seconds` takes this one; only the sum is out of range.
        let most = (i64::MAX / 1000 - 1) as f64;
        assert!(Duration::try_seconds(most as i64).is_some());
        for secs in [
            most,
            -most,
            1e30,
            -1e30,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
        ] {
            assert_eq!(secs_from(now, secs), None, "{secs}");
        }
    }

    #[test]
    fn seconds_more_than_366_days_away_are_none() {
        let now = Utc::now();
        let most = 366.0 * 86_400.0;
        for secs in [most, -most] {
            let at = now + Duration::seconds(secs as i64);
            assert_eq!(secs_from(now, secs), Some(at), "{secs}");
        }
        for secs in [most + 0.5, most + 1.0, -most - 0.5, -most - 1.0, 1.8e12] {
            assert_eq!(secs_from(now, secs), None, "{secs}");
        }
    }

    #[test]
    fn a_login_end_that_cannot_be_is_none() {
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let in_30_days = Some(now + Duration::days(30));
        let secs = 30 * 86_400;
        for v in [json!(secs), json!(secs.to_string())] {
            assert_eq!(login_end_in(Some(&v), now), in_30_days, "{v}");
        }
        let ms = (now + Duration::days(30)).timestamp_millis();
        assert_eq!(login_end_at(Some(&json!(ms)), now), in_30_days);
        let bad = [
            json!(null),
            json!(0),
            json!(-1),
            json!(-1e30),
            json!(1e30),
            json!(u64::MAX),
            json!("soon"),
            json!("NaN"),
            json!(""),
            json!(true),
            json!([secs]),
            json!({ "in": secs }),
        ];
        for v in &bad {
            assert_eq!(login_end_in(Some(v), now), None, "{v}");
            assert_eq!(login_end_at(Some(v), now), None, "{v}");
        }
        assert_eq!(login_end_in(Some(&json!(366 * 86_400 + 1)), now), None);
        for past_or_far in [now, now - Duration::days(1), now + Duration::days(367)] {
            let v = json!(past_or_far.timestamp_millis());
            assert_eq!(login_end_at(Some(&v), now), None, "{v}");
        }
        assert_eq!(login_end_in(None, now), None);
        assert_eq!(login_end_at(None, now), None);
    }

    #[test]
    fn times_outside_1970_to_9999_are_none() {
        let utc = |y, mo, d, h, mi, s| Utc.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap();
        let first = utc(1970, 1, 1, 0, 0, 0);
        let last = utc(9999, 12, 31, 23, 59, 59);
        for (v, at) in [
            // Seconds, up to the last one of 9999.
            (json!(1), first + Duration::seconds(1)),
            (json!(10_000_000_000u64), utc(2286, 11, 20, 17, 46, 40)),
            (json!(10_000_000_001u64), utc(2286, 11, 20, 17, 46, 41)),
            (json!(253_402_300_799u64), last),
            (json!("253402300799"), last),
            // From the year 2000 in milliseconds on, a number is milliseconds.
            (json!(946_684_800_000u64), utc(2000, 1, 1, 0, 0, 0)),
            (json!("946684800000"), utc(2000, 1, 1, 0, 0, 0)),
            (json!(1_798_156_800u64), utc(2026, 12, 25, 0, 0, 0)),
            (json!(1_798_156_800_000u64), utc(2026, 12, 25, 0, 0, 0)),
            (json!(253_402_300_799_999u64), last),
            (json!("253402300799999"), last),
            (json!("1970-01-01T00:00:00Z"), first),
            (json!("1969-12-31T23:00:00-01:00"), first),
            (json!("9999-12-31T23:59:59Z"), last),
        ] {
            assert_eq!(parse_time(&v), Some(at), "{v}");
            assert_eq!(parse_time_to_limit(&v), Some(at), "{v}");
        }
        for (v, limit) in [
            // Still seconds, and past 9999.
            (json!(253_402_300_800u64), last),
            (json!("253402300800"), last),
            (json!(946_684_799_999u64), last),
            (json!(253_402_300_800_000u64), last),
            (json!("253402300800000"), last),
            (json!(1.8e15), last),
            // Past chrono's range.
            (json!(1e30), last),
            (json!("1e30"), last),
            (json!(f64::MAX), last),
            (json!("9999-12-31T23:59:59-00:01"), last),
            (json!("1969-12-31T23:59:59Z"), first),
            (json!("1970-01-01T00:00:00+00:01"), first),
            (json!("0001-01-01T00:00:00Z"), first),
        ] {
            assert_eq!(parse_time(&v), None, "{v}");
            assert_eq!(parse_time_to_limit(&v), Some(limit), "{v}");
        }
        // No date at all.
        for v in [
            json!(0),
            json!(-1),
            json!(-1e30),
            json!("-1"),
            json!("1e400"),
            json!("NaN"),
            json!("soon"),
            json!(""),
            json!(null),
            json!(true),
        ] {
            assert_eq!(parse_time(&v), None, "{v}");
            assert_eq!(parse_time_to_limit(&v), None, "{v}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn private_files() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a/b/c.json");
        write_private_file(&p, b"{}").unwrap();
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(p.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        // Nothing else is left next to it.
        assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_beside_the_file_is_not_written_through() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let d = tempfile::tempdir().unwrap();
        let other = d.path().join("other");
        std::fs::write(&other, b"kept").unwrap();
        let p = d.path().join("home/token.json");
        create_private_dir(p.parent().unwrap()).unwrap();
        symlink(&other, p.with_extension("tmp-write")).unwrap();
        write_private_file(&p, b"new").unwrap();
        assert_eq!(std::fs::read(&other).unwrap(), b"kept");
        assert_eq!(std::fs::read(&p).unwrap(), b"new");
        let meta = std::fs::symlink_metadata(&p).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }
}
