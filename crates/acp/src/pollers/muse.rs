//! Muse usage poller: runs the official CLI's `usage` command inside the
//! account's isolated home (no raw HTTP; Muse is ACP/CLI-only).
//!
//! JSON (`usage --json`) shapes accepted:
//! - `{"five_hour": {"used_percent", "resets_at" | "resets_in_seconds"}, "seven_day": {...}, "plan": "..."}`
//! - `{"windows": [{"window": "5h" | "7d", ...}]}`
//!
//! Text fallback lines look like `5h: 23% used, resets 2030-01-01T05:00:00Z`
//! or `Weekly: 40% used (resets in 3d 4h)`.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use pill_router_core::config::AccountConfig;
use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket};
use pill_router_core::times::{plausible_time, time_from};
use pill_router_core::{ConfigStore, Database, OAuthCredential, SubscriptionProvider};
use serde_json::Value;
use std::num::IntErrorKind;
use std::path::PathBuf;
use std::process::Stdio;

use super::{PollError, PollResult, QuotaPoller, removed_during_poll};
use crate::harness::account_home;
use crate::removal::{HomeWork, unless_removed};
use crate::util::{first, num, parse_time, secs_from};

fn kind_of(name: &str) -> Option<BucketKind> {
    let n = name.to_ascii_lowercase();
    if n.contains("5h") || n.contains("five") || n.contains("session") {
        Some(BucketKind::FiveHour)
    } else if n.contains("7d") || n.contains("week") || n.contains("seven") {
        Some(BucketKind::SevenDay)
    } else {
        None
    }
}

fn json_window(w: &Value, kind: BucketKind, now: DateTime<Utc>) -> Option<QuotaBucket> {
    let used = num(first(
        w,
        &["used_percent", "used_pct", "utilization", "percent_used"],
    ))
    .or_else(|| num(first(w, &["remaining_percent"])).map(|r| 100.0 - r))?;
    let resets = first(w, &["resets_at", "reset_at"])
        .and_then(parse_time)
        .or_else(|| {
            num(first(w, &["resets_in_seconds", "reset_after_seconds"]))
                .and_then(|s| secs_from(now, s))
        });
    Some(QuotaBucket::new(
        BucketKey::new(kind),
        used.clamp(0.0, 100.0),
        resets,
    ))
}

/// Parse `muse usage --json` output.
pub fn parse_muse_usage_json(v: &Value, now: DateTime<Utc>) -> PollResult {
    let mut r = PollResult::default();
    for (k, kind) in [
        ("five_hour", BucketKind::FiveHour),
        ("seven_day", BucketKind::SevenDay),
    ] {
        if let Some(b) = v.get(k).and_then(|w| json_window(w, kind, now)) {
            r.buckets.push(b);
        }
    }
    if let Some(Value::Array(ws)) = v.get("windows") {
        for w in ws {
            let Some(kind) = first(w, &["window", "name", "period"])
                .and_then(Value::as_str)
                .and_then(kind_of)
            else {
                continue;
            };
            if r.buckets.iter().any(|b| b.key.kind == kind) {
                continue;
            }
            if let Some(b) = json_window(w, kind, now) {
                r.buckets.push(b);
            }
        }
    }
    r.plan_tier = first(v, &["plan", "plan_tier", "tier"])
        .and_then(Value::as_str)
        .map(str::to_string);
    r
}

/// "3d 4h 5m" / "2h" / "45m". `None` also when a part or the sum is out of
/// range: the rest alone would name a wrong time.
fn parse_relative(s: &str) -> Option<Duration> {
    let mut total = Duration::zero();
    let mut found = false;
    for tok in s.split(|c: char| c.is_whitespace() || c == ',' || c == ')') {
        let tok = tok.trim();
        if tok.len() < 2 {
            continue;
        }
        // By character: the last one may take several bytes ("·").
        let Some((last, _)) = tok.char_indices().next_back() else {
            continue;
        };
        let (n, unit) = tok.split_at(last);
        let of = match unit {
            "d" => Duration::try_days,
            "h" => Duration::try_hours,
            "m" => Duration::try_minutes,
            "s" => Duration::try_seconds,
            _ => continue,
        };
        let n = match n.parse::<i64>() {
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    IntErrorKind::PosOverflow | IntErrorKind::NegOverflow
                ) =>
            {
                return None;
            }
            Err(_) => continue,
        };
        total = total.checked_add(&of(n)?)?;
        found = true;
    }
    found.then_some(total)
}

/// Parse plain-text `muse usage` output.
pub fn parse_muse_usage_text(text: &str, now: DateTime<Utc>) -> PollResult {
    let mut r = PollResult::default();
    for line in text.lines() {
        let Some((label, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(kind) = kind_of(label) else { continue };
        if r.buckets.iter().any(|b| b.key.kind == kind) {
            continue;
        }
        let Some(pct_pos) = rest.find('%') else {
            continue;
        };
        let digits: String = rest[..pct_pos]
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let Ok(mut used) = digits.parse::<f64>() else {
            continue;
        };
        if rest[pct_pos..].to_ascii_lowercase().contains("left")
            || rest[pct_pos..].to_ascii_lowercase().contains("remaining")
        {
            used = 100.0 - used;
        }
        let lower = rest.to_ascii_lowercase();
        let resets = if let Some(i) = lower.find("resets in") {
            parse_relative(&rest[i + "resets in".len()..]).and_then(|d| time_from(now, d))
        } else {
            rest.split_whitespace()
                .map(|t| t.trim_matches(|c| c == '(' || c == ')' || c == ','))
                .find_map(|t| {
                    DateTime::parse_from_rfc3339(t)
                        .ok()
                        .and_then(|d| plausible_time(d.with_timezone(&Utc)))
                })
        };
        r.buckets.push(QuotaBucket::new(
            BucketKey::new(kind),
            used.clamp(0.0, 100.0),
            resets,
        ));
    }
    r
}

pub struct MusePoller {
    config: ConfigStore,
    db: Database,
    data_dir: PathBuf,
    timeout: std::time::Duration,
}

impl MusePoller {
    pub fn new(config: ConfigStore, db: Database, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            config,
            db,
            data_dir: data_dir.into(),
            timeout: std::time::Duration::from_secs(30),
        }
    }

    async fn run(
        &self,
        home: &std::path::Path,
        args: &[&str],
    ) -> Result<(bool, String, String), PollError> {
        let bin = self
            .config
            .current()
            .harness
            .binary_for(SubscriptionProvider::Muse);
        let mut cmd = crate::harness::provider_command(SubscriptionProvider::Muse, &bin.path, home)
            .map_err(|e| PollError::Other(e.to_string()))?;
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = crate::process::output_within(&mut cmd, self.timeout)
            .await
            .map_err(|_| PollError::Transport("muse usage timed out".into()))?
            .map_err(|e| PollError::Other(format!("cannot run `{}`: {e}", bin.path)))?;
        Ok((
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        ))
    }
}

fn signin_text(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    [
        "not logged in",
        "login required",
        "sign in",
        "unauthorized",
        "logged out",
    ]
    .iter()
    .any(|p| l.contains(p))
}

#[async_trait]
impl QuotaPoller for MusePoller {
    fn provider(&self) -> SubscriptionProvider {
        SubscriptionProvider::Muse
    }

    async fn poll(
        &self,
        account: &AccountConfig,
        _credential: Option<&OAuthCredential>,
    ) -> Result<PollResult, PollError> {
        let home = account_home(&self.data_dir, SubscriptionProvider::Muse, &account.id);
        // Dropped with the poll, which does not wait for what it may delete:
        // the other accounts' polls run on the same task.
        let (_work, made) = unless_removed(&self.config, &account.id, |_| {
            let work = HomeWork::new(&self.config, &self.db, &self.data_dir, &account.id);
            (work, crate::util::create_private_dir(&home))
        })
        .ok_or_else(|| PollError::Other(removed_during_poll(&account.id)))?;
        made.map_err(|e| PollError::Other(e.to_string()))?;
        let now = Utc::now();
        let (ok, stdout, stderr) = self.run(&home, &["usage", "--json"]).await?;
        if !ok {
            if signin_text(&stdout) || signin_text(&stderr) {
                return Ok(PollResult::signin_required());
            }
        } else if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
            return Ok(parse_muse_usage_json(&v, now));
        }
        let (ok, stdout, stderr) = self.run(&home, &["usage"]).await?;
        if !ok {
            if signin_text(&stdout) || signin_text(&stderr) {
                return Ok(PollResult::signin_required());
            }
            return Err(PollError::Other(format!(
                "muse usage failed: {}",
                stderr.lines().next().unwrap_or("unknown error")
            )));
        }
        let r = parse_muse_usage_text(&stdout, now);
        if r.buckets.is_empty() {
            return Err(PollError::Parse("muse usage output had no windows".into()));
        }
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_shapes() {
        let now = Utc::now();
        let r = parse_muse_usage_json(
            &json!({"five_hour": {"used_percent": 20, "resets_in_seconds": 3600}, "seven_day": {"remaining_percent": 70}, "plan": "plus"}),
            now,
        );
        assert_eq!(r.buckets.len(), 2);
        assert_eq!(r.buckets[1].used_pct, 30.0);
        assert_eq!(r.plan_tier.as_deref(), Some("plus"));
        let r = parse_muse_usage_json(
            &json!({"windows": [{"window": "weekly", "used_percent": 5}]}),
            now,
        );
        assert_eq!(r.buckets[0].key.kind, BucketKind::SevenDay);
    }

    #[test]
    fn text_shapes() {
        let now = Utc::now();
        let r = parse_muse_usage_text(
            "Usage\n5h: 23% used, resets 2030-01-01T05:00:00Z\nWeekly: 40% used (resets in 3d 4h)\nOther: nonsense\n",
            now,
        );
        assert_eq!(r.buckets.len(), 2);
        assert_eq!(r.buckets[0].used_pct, 23.0);
        assert!(r.buckets[0].resets_at.is_some());
        let d = r.buckets[1].resets_at.unwrap() - now;
        assert_eq!(d.num_hours(), 76);
        let r = parse_muse_usage_text("Session: 90% left", now);
        assert_eq!(r.buckets[0].used_pct, 10.0);
    }

    #[test]
    fn json_reset_out_of_range_keeps_the_usage_without_a_reset() {
        let now = Utc::now();
        // The last two pass `try_seconds`; only their sum with `now` is out
        // of range.
        let most = i64::MAX / 1000 - 1;
        assert!(Duration::try_seconds(most).is_some());
        for secs in [json!(1e30), json!(-1e30), json!(most), json!(-most)] {
            for key in ["resets_in_seconds", "reset_after_seconds"] {
                let r = parse_muse_usage_json(
                    &json!({"five_hour": {"used_percent": 20, key: secs}, "seven_day": {"used_percent": 30, "resets_in_seconds": 60}}),
                    now,
                );
                assert_eq!(r.buckets.len(), 2, "{key} {secs}");
                assert_eq!(r.buckets[0].used_pct, 20.0, "{key} {secs}");
                assert_eq!(r.buckets[0].resets_at, None, "{key} {secs}");
                assert_eq!(
                    r.buckets[1].resets_at,
                    Some(now + Duration::seconds(60)),
                    "{key} {secs}"
                );
            }
        }
    }

    #[test]
    fn text_reset_skips_words_ending_in_a_multi_byte_character() {
        let now = Utc::now();
        for (text, resets) in [
            ("3d 4h · Mon", Some(now + Duration::hours(76))),
            ("3д 4h", Some(now + Duration::hours(4))),
            ("3д", None),
        ] {
            let r = parse_muse_usage_text(&format!("Weekly: 40% used (resets in {text})"), now);
            assert_eq!(r.buckets.len(), 1, "{text}");
            assert_eq!(r.buckets[0].used_pct, 40.0, "{text}");
            assert_eq!(r.buckets[0].resets_at, resets, "{text}");
        }
    }

    #[test]
    fn text_reset_out_of_range_keeps_the_usage_without_a_reset() {
        let now = Utc::now();
        let max = i64::MAX;
        // The most milliseconds a duration holds, in seconds.
        let most = max / 1000;
        for text in [
            format!("{max}d"),
            format!("{max}h"),
            format!("{max}m"),
            format!("{max}s"),
            format!("-{max}d"),
            // Each part fits, their sum does not.
            format!("{most}s {most}s"),
            // The duration fits, the time it leads to does not.
            format!("{most}s"),
            // Too long for an `i64`: not read as "4h".
            format!("{max}0d 4h"),
        ] {
            let r = parse_muse_usage_text(
                &format!("5h: 23% used (resets in {text})\nWeekly: 40% used (resets in 3d 4h)"),
                now,
            );
            assert_eq!(r.buckets.len(), 2, "{text}");
            assert_eq!(r.buckets[0].used_pct, 23.0, "{text}");
            assert_eq!(r.buckets[0].resets_at, None, "{text}");
            assert_eq!(
                r.buckets[1].resets_at,
                Some(now + Duration::hours(76)),
                "{text}"
            );
        }
    }

    #[test]
    fn a_reset_years_away_keeps_the_usage_without_a_reset() {
        let now = Utc::now();
        for (key, v) in [
            ("resets_in_seconds", json!(1.8e12)),
            ("reset_after_seconds", json!(366 * 86400 + 1)),
            ("resets_at", json!(1.8e15)),
        ] {
            let r = parse_muse_usage_json(&json!({"five_hour": {"used_percent": 20, key: v}}), now);
            assert_eq!(r.buckets.len(), 1, "{key} {v}");
            assert_eq!(r.buckets[0].used_pct, 20.0, "{key} {v}");
            assert_eq!(r.buckets[0].resets_at, None, "{key} {v}");
        }
        for (text, resets) in [
            ("in 366d", Some(now + Duration::days(366))),
            ("in 366d 1s", None),
            ("in -366d -1s", None),
            ("in 1800000000000s", None),
            ("1969-12-31T23:59:59Z", None),
            ("9999-12-31T23:59:59-00:01", None),
        ] {
            let r = parse_muse_usage_text(&format!("5h: 23% used (resets {text})"), now);
            assert_eq!(r.buckets.len(), 1, "{text}");
            assert_eq!(r.buckets[0].used_pct, 23.0, "{text}");
            assert_eq!(r.buckets[0].resets_at, resets, "{text}");
        }
    }
}
