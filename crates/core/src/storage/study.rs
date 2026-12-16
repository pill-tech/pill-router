//! Usage study storage: `quota_history` and `lease_ledger` (schema v7).
//! See [`crate::usage_study`] for what the rows mean.

use chrono::{DateTime, Duration, Utc};
use rusqlite::{OptionalExtension, Row, params};

use super::Database;
use super::migrations::{USAGE_STUDY_DOWN, USAGE_STUDY_VERSION};
use crate::error::CoreResult;
use crate::usage_study::{
    LEASE_LEDGER_MAX_ROWS, LEDGER_FIELD_MAX, LEDGER_TEXT_MAX, LedgerKind, LedgerRow,
    MAX_SAMPLES_PER_POLL, NewLedgerEntry, QUOTA_HISTORY_COMPACT_AFTER_DAYS,
    QUOTA_HISTORY_HEARTBEAT_SECS, QUOTA_HISTORY_MAX_ROWS, QuotaHistoryRow, QuotaSample,
    QuotaSource, ReportedUsage, USAGE_STUDY_RETENTION_DAYS, parse_ts_text, sanitize_field,
    sanitize_text, ts_text,
};

/// What one compaction pass removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StudyCompaction {
    /// Rows past the retention window (both tables).
    pub expired: usize,
    /// Old quota rows thinned to one per window per hour.
    pub thinned: usize,
    /// Oldest rows over a table's row cap.
    pub capped: usize,
}

fn source_of(s: &str) -> QuotaSource {
    match s {
        "per_model" => QuotaSource::PerModel,
        "probe" => QuotaSource::Probe,
        _ => QuotaSource::Summary,
    }
}

fn opt_ts(v: Option<String>) -> Option<DateTime<Utc>> {
    v.as_deref().and_then(parse_ts_text)
}

fn u64_col(v: Option<i64>) -> Option<u64> {
    v.and_then(|n| u64::try_from(n).ok())
}

fn i64_of(v: Option<u64>) -> Option<i64> {
    v.map(|n| i64::try_from(n).unwrap_or(i64::MAX))
}

const QUOTA_COLS: &str = "id, ts, account_id, provider, plan_tier, source, bucket, used_pct, \
     remaining_fraction, remaining_amount, token_type, resets_at, eligible, heartbeat";

fn quota_row(r: &Row<'_>) -> rusqlite::Result<QuotaHistoryRow> {
    Ok(QuotaHistoryRow {
        id: r.get(0)?,
        ts: parse_ts_text(&r.get::<_, String>(1)?).unwrap_or(DateTime::UNIX_EPOCH),
        account_id: r.get(2)?,
        provider: r.get(3)?,
        plan_tier: r.get(4)?,
        sample: QuotaSample {
            source: source_of(&r.get::<_, String>(5)?),
            bucket: r.get(6)?,
            used_pct: r.get(7)?,
            remaining_fraction: r.get(8)?,
            remaining_amount: r.get(9)?,
            token_type: r.get(10)?,
            resets_at: opt_ts(r.get(11)?),
            eligible: r.get::<_, i64>(12)? != 0,
        },
        heartbeat: r.get::<_, i64>(13)? != 0,
    })
}

const LEDGER_COLS: &str = "id, ts, kind, source, account_id, lease_id, model, session, node, \
     expires_at, outcome, retry_after_secs, reason, quota_reset_delay, quota_reset_timestamp, \
     message, lock_kind, lock_until, input_tokens, output_tokens, cache_read_tokens, \
     cache_write_tokens, requests, interval_start, interval_end";

fn ledger_row(r: &Row<'_>) -> rusqlite::Result<LedgerRow> {
    let usage = ReportedUsage {
        input: u64_col(r.get(18)?),
        output: u64_col(r.get(19)?),
        cache_read: u64_col(r.get(20)?),
        cache_write: u64_col(r.get(21)?),
        requests: u64_col(r.get(22)?),
    };
    Ok(LedgerRow {
        id: r.get(0)?,
        entry: NewLedgerEntry {
            ts: parse_ts_text(&r.get::<_, String>(1)?).unwrap_or(DateTime::UNIX_EPOCH),
            kind: LedgerKind::parse(&r.get::<_, String>(2)?).unwrap_or(LedgerKind::Feedback),
            source: r.get(3)?,
            account_id: r.get(4)?,
            lease_id: r.get(5)?,
            model: r.get(6)?,
            session: r.get(7)?,
            node: r.get(8)?,
            expires_at: opt_ts(r.get(9)?),
            outcome: r.get(10)?,
            retry_after_secs: u64_col(r.get(11)?),
            reason: r.get(12)?,
            quota_reset_delay: r.get(13)?,
            quota_reset_timestamp: r.get(14)?,
            message: r.get(15)?,
            lock_kind: r.get(16)?,
            lock_until: opt_ts(r.get(17)?),
            usage: (!usage.is_empty()).then_some(usage),
            interval_start: opt_ts(r.get(23)?),
            interval_end: opt_ts(r.get(24)?),
        },
    })
}

impl Database {
    /// Record one poll's quota readings of `account_id`: each sample is
    /// written only when it differs from its window's last row, or when that
    /// row is at least [`QUOTA_HISTORY_HEARTBEAT_SECS`] old (a heartbeat).
    /// At most [`MAX_SAMPLES_PER_POLL`] samples are considered. Returns how
    /// many rows were written.
    pub fn record_quota_samples(
        &self,
        account_id: &str,
        provider: &str,
        plan_tier: Option<&str>,
        samples: &[QuotaSample],
        now: DateTime<Utc>,
    ) -> CoreResult<usize> {
        let plan_tier = plan_tier.and_then(sanitize_field);
        let heartbeat_after = Duration::seconds(QUOTA_HISTORY_HEARTBEAT_SECS);
        self.tx(|tx| {
            let mut written = 0;
            let mut last = tx.prepare_cached(&format!(
                "SELECT {QUOTA_COLS} FROM quota_history
                 WHERE account_id=?1 AND source=?2 AND bucket=?3 ORDER BY id DESC LIMIT 1"
            ))?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO quota_history(ts, account_id, provider, plan_tier, source, bucket,
                   used_pct, remaining_fraction, remaining_amount, token_type, resets_at, eligible, heartbeat)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            )?;
            for s in samples.iter().take(MAX_SAMPLES_PER_POLL) {
                let Some(bucket) = sanitize_field(&s.bucket) else {
                    continue;
                };
                let token_type = s.token_type.as_deref().and_then(sanitize_field);
                let sample = QuotaSample {
                    bucket: bucket.clone(),
                    token_type: token_type.clone(),
                    ..s.clone()
                };
                let prior = last
                    .query_row(params![account_id, s.source.as_str(), bucket], quota_row)
                    .optional()?;
                let heartbeat = match &prior {
                    Some(p) if p.sample.same_reading(&sample) && p.plan_tier == plan_tier => {
                        if now - p.ts < heartbeat_after {
                            continue;
                        }
                        true
                    }
                    _ => false,
                };
                insert.execute(params![
                    ts_text(now),
                    account_id,
                    provider,
                    plan_tier,
                    s.source.as_str(),
                    bucket,
                    sample.used_pct,
                    sample.remaining_fraction,
                    sample.remaining_amount,
                    token_type,
                    sample.resets_at.map(ts_text),
                    sample.eligible as i64,
                    heartbeat as i64,
                ])?;
                written += 1;
            }
            Ok(written)
        })
    }

    /// Append one `lease_ledger` row, sanitizing every text field first
    /// (see [`sanitize_text`]). Returns the row id.
    pub fn insert_ledger_entry(&self, e: &NewLedgerEntry) -> CoreResult<i64> {
        let field = |v: &Option<String>| v.as_deref().and_then(sanitize_field);
        let text =
            |v: &Option<String>| v.as_deref().and_then(|s| sanitize_text(s, LEDGER_TEXT_MAX));
        let u = e.usage.unwrap_or_default();
        self.with(|c| {
            c.execute(
                &format!(
                    "INSERT INTO lease_ledger({}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)",
                    LEDGER_COLS.trim_start_matches("id, ")
                ),
                params![
                    ts_text(e.ts),
                    e.kind.as_str(),
                    e.source,
                    e.account_id,
                    field(&e.lease_id),
                    field(&e.model),
                    field(&e.session),
                    field(&e.node),
                    e.expires_at.map(ts_text),
                    field(&e.outcome),
                    i64_of(e.retry_after_secs),
                    text(&e.reason),
                    e.quota_reset_delay.as_deref().and_then(|s| sanitize_text(s, LEDGER_FIELD_MAX)),
                    e.quota_reset_timestamp.as_deref().and_then(|s| sanitize_text(s, LEDGER_FIELD_MAX)),
                    text(&e.message),
                    field(&e.lock_kind),
                    e.lock_until.map(ts_text),
                    i64_of(u.input),
                    i64_of(u.output),
                    i64_of(u.cache_read),
                    i64_of(u.cache_write),
                    i64_of(u.requests),
                    e.interval_start.map(ts_text),
                    e.interval_end.map(ts_text),
                ],
            )?;
            Ok(c.last_insert_rowid())
        })
    }

    /// Quota rows in `[from, to)` (of one account, or all), in id order.
    pub fn quota_history(
        &self,
        account_id: Option<&str>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> CoreResult<Vec<QuotaHistoryRow>> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {QUOTA_COLS} FROM quota_history
                 WHERE ts >= ?1 AND ts < ?2 AND (?3 IS NULL OR account_id = ?3) ORDER BY id"
            ))?;
            let rows = st.query_map(params![ts_text(from), ts_text(to), account_id], quota_row)?;
            rows.collect()
        })
    }

    /// Ledger rows in `[from, to)` (of one account, or all), in id order.
    pub fn ledger_entries(
        &self,
        account_id: Option<&str>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> CoreResult<Vec<LedgerRow>> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {LEDGER_COLS} FROM lease_ledger
                 WHERE ts >= ?1 AND ts < ?2 AND (?3 IS NULL OR account_id = ?3) ORDER BY id"
            ))?;
            let rows = st.query_map(params![ts_text(from), ts_text(to), account_id], ledger_row)?;
            rows.collect()
        })
    }

    /// Compact both tables as of `now`: delete rows older than
    /// [`USAGE_STUDY_RETENTION_DAYS`], keep only the last quota reading per
    /// window per hour for rows older than
    /// [`QUOTA_HISTORY_COMPACT_AFTER_DAYS`], then delete the oldest rows over
    /// [`QUOTA_HISTORY_MAX_ROWS`] / [`LEASE_LEDGER_MAX_ROWS`].
    pub fn compact_usage_study(&self, now: DateTime<Utc>) -> CoreResult<StudyCompaction> {
        self.compact_usage_study_capped(now, QUOTA_HISTORY_MAX_ROWS, LEASE_LEDGER_MAX_ROWS)
    }

    /// [`Database::compact_usage_study`] with explicit row caps.
    pub fn compact_usage_study_capped(
        &self,
        now: DateTime<Utc>,
        max_quota_rows: usize,
        max_ledger_rows: usize,
    ) -> CoreResult<StudyCompaction> {
        let expire = ts_text(now - Duration::days(USAGE_STUDY_RETENTION_DAYS));
        let thin = ts_text(now - Duration::days(QUOTA_HISTORY_COMPACT_AFTER_DAYS));
        self.tx(|tx| {
            let mut out = StudyCompaction::default();
            out.expired +=
                tx.execute("DELETE FROM quota_history WHERE ts < ?1", params![expire])?;
            out.expired += tx.execute("DELETE FROM lease_ledger WHERE ts < ?1", params![expire])?;
            // `ts` is fixed width: its first 13 characters name the hour.
            out.thinned += tx.execute(
                "DELETE FROM quota_history WHERE ts < ?1 AND id NOT IN (
                   SELECT MAX(id) FROM quota_history WHERE ts < ?1
                   GROUP BY account_id, source, bucket, substr(ts, 1, 13))",
                params![thin],
            )?;
            for (table, cap) in [
                ("quota_history", max_quota_rows),
                ("lease_ledger", max_ledger_rows),
            ] {
                out.capped += tx.execute(
                    &format!(
                        "DELETE FROM {table} WHERE id <= (
                           SELECT id FROM {table} ORDER BY id DESC LIMIT 1 OFFSET ?1)"
                    ),
                    params![cap as i64],
                )?;
            }
            Ok(out)
        })
    }

    /// Undo the usage study migration (drop both tables and their version
    /// row). The next [`Database::open`] re-creates them empty.
    pub fn revert_usage_study(&self) -> CoreResult<()> {
        self.with(|c| c.execute_batch(USAGE_STUDY_DOWN))
    }

    /// Re-apply pending migrations (after [`Database::revert_usage_study`]).
    pub fn migrate_pending(&self) -> CoreResult<()> {
        self.with(super::migrations::migrate)
    }

    /// Whether the usage study tables exist.
    pub fn has_usage_study(&self) -> CoreResult<bool> {
        self.with(|c| {
            let v: i64 = c.query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE version = ?1",
                params![USAGE_STUDY_VERSION],
                |r| r.get(0),
            )?;
            Ok(v > 0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::{BucketKey, BucketKind, QuotaBucket};
    use crate::usage::{UsageRecord, UsageRollup};
    use crate::usage_study::{
        Grain, LedgerKind, NewLedgerEntry, ReportedUsage, SOURCE_DATA_PLANE, SOURCE_GRANT,
        SOURCE_ROUTER, build_study_summary, build_usage_history, lease_id,
    };

    fn t(s: &str) -> DateTime<Utc> {
        parse_ts_text(s).unwrap()
    }

    fn gemini(used: f64) -> QuotaSample {
        QuotaSample::from_bucket(
            &QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
                used,
                Some(t("2026-12-16T15:00:00Z")),
            ),
            QuotaSource::Summary,
        )
    }

    fn rows(db: &Database) -> Vec<QuotaHistoryRow> {
        db.quota_history(None, t("2000-01-01T00:00:00Z"), t("2100-01-01T00:00:00Z"))
            .unwrap()
    }

    #[test]
    fn quota_rows_are_written_on_change_and_as_an_hourly_heartbeat() {
        let db = Database::open_in_memory().unwrap();
        let t0 = t("2026-12-16T10:00:00Z");
        let plan = Some("ws-gemini-teams-premium-tier");
        let rec = |s: QuotaSample, at| {
            db.record_quota_samples("ws-1", "antigravity", plan, &[s], at)
                .unwrap()
        };
        assert_eq!(rec(gemini(10.0), t0), 1);
        // Unchanged within the hour: nothing.
        assert_eq!(rec(gemini(10.0), t0 + Duration::minutes(2)), 0);
        assert_eq!(rec(gemini(10.0), t0 + Duration::minutes(59)), 0);
        // Changed: written at once.
        assert_eq!(rec(gemini(25.0), t0 + Duration::minutes(61)), 1);
        // Unchanged for an hour after the change: a heartbeat.
        assert_eq!(rec(gemini(25.0), t0 + Duration::minutes(120)), 0);
        assert_eq!(rec(gemini(25.0), t0 + Duration::minutes(121)), 1);
        let r = rows(&db);
        assert_eq!(r.len(), 3);
        assert_eq!(
            r.iter().map(|r| r.heartbeat).collect::<Vec<_>>(),
            [false, false, true]
        );
        assert_eq!(r[1].sample.used_pct, Some(25.0));
        assert_eq!(r[0].plan_tier.as_deref(), plan);
        // Every window is its own series.
        let per_model = QuotaSample {
            source: QuotaSource::PerModel,
            bucket: "gemini-4-carbon".into(),
            used_pct: Some(40.0),
            remaining_fraction: Some(0.6),
            remaining_amount: Some(1200),
            token_type: Some("REQUESTS".into()),
            resets_at: Some(t("2026-12-23T00:00:00Z")),
            eligible: true,
        };
        assert_eq!(
            db.record_quota_samples(
                "ws-1",
                "antigravity",
                plan,
                &[gemini(25.0), per_model.clone()],
                t0 + Duration::minutes(122)
            )
            .unwrap(),
            1
        );
        let last = rows(&db).pop().unwrap();
        assert_eq!(last.sample, per_model);
        // Other accounts have their own series.
        assert_eq!(
            db.record_quota_samples(
                "ultra-1",
                "antigravity",
                Some("g1-ultra-tier"),
                &[gemini(25.0)],
                t0 + Duration::minutes(123)
            )
            .unwrap(),
            1
        );
    }

    fn feedback(at: DateTime<Utc>, outcome: &str, usage: Option<ReportedUsage>) -> NewLedgerEntry {
        let mut e = NewLedgerEntry::new(at, LedgerKind::Feedback, SOURCE_GRANT, "ws-1");
        e.outcome = Some(outcome.into());
        e.usage = usage;
        e.lease_id = Some(lease_id("tok"));
        e.model = Some("gemini-4-carbon".into());
        e
    }

    #[test]
    fn ledger_rows_round_trip_and_are_sanitized() {
        let db = Database::open_in_memory().unwrap();
        let at = t("2026-12-16T10:00:00Z");
        let mut e = feedback(
            at,
            "quota_exhausted",
            Some(ReportedUsage {
                input: Some(100),
                output: Some(20),
                cache_read: None,
                cache_write: Some(5),
                requests: Some(2),
            }),
        );
        e.reason = Some("RESOURCE_EXHAUSTED for a@b.co projects/p-123".into());
        e.quota_reset_delay = Some("3600s".into());
        e.quota_reset_timestamp = Some("2026-12-16T15:00:00Z".into());
        e.message = Some("y".repeat(1000));
        e.retry_after_secs = Some(60);
        e.interval_start = Some(at - Duration::minutes(5));
        e.interval_end = Some(at);
        db.insert_ledger_entry(&e).unwrap();
        let got = db
            .ledger_entries(Some("ws-1"), at, at + Duration::seconds(1))
            .unwrap();
        assert_eq!(got.len(), 1);
        let g = &got[0].entry;
        assert_eq!(g.kind, LedgerKind::Feedback);
        assert_eq!(g.usage, e.usage);
        assert_eq!(g.retry_after_secs, Some(60));
        assert_eq!(g.quota_reset_delay.as_deref(), Some("3600s"));
        assert_eq!(
            g.quota_reset_timestamp.as_deref(),
            Some("2026-12-16T15:00:00Z")
        );
        assert_eq!(g.message.as_ref().unwrap().chars().count(), LEDGER_TEXT_MAX);
        let reason = g.reason.as_deref().unwrap();
        assert!(reason.starts_with("RESOURCE_EXHAUSTED"), "{reason}");
        assert!(
            !reason.contains("a@b.co") && !reason.contains("p-123"),
            "{reason}"
        );
        assert_eq!(g.interval_start, e.interval_start);
        // Other accounts are filtered out.
        assert!(
            db.ledger_entries(Some("other"), at, at + Duration::seconds(1))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn retention_compaction_and_caps() {
        let db = Database::open_in_memory().unwrap();
        let now = t("2026-12-16T12:00:00Z");
        // 70 days ago: expired.
        db.record_quota_samples(
            "a",
            "antigravity",
            None,
            &[gemini(1.0)],
            now - Duration::days(70),
        )
        .unwrap();
        db.insert_ledger_entry(&feedback(now - Duration::days(70), "ok", None))
            .unwrap();
        // 20 days ago: six changes within one hour thin to the last one.
        let old = now - Duration::days(20);
        for i in 0..6 {
            db.record_quota_samples(
                "a",
                "antigravity",
                None,
                &[gemini(10.0 + i as f64)],
                old + Duration::minutes(i * 5),
            )
            .unwrap();
        }
        // Yesterday: kept in full.
        for i in 0..3 {
            db.record_quota_samples(
                "a",
                "antigravity",
                None,
                &[gemini(50.0 + i as f64)],
                now - Duration::days(1) + Duration::minutes(i),
            )
            .unwrap();
        }
        db.insert_ledger_entry(&feedback(now - Duration::days(1), "ok", None))
            .unwrap();
        let c = db.compact_usage_study(now).unwrap();
        assert_eq!(c.expired, 2);
        assert_eq!(c.thinned, 5);
        assert_eq!(c.capped, 0);
        let r = rows(&db);
        assert_eq!(r.len(), 4);
        assert_eq!(r[0].sample.used_pct, Some(15.0));
        // Caps keep the newest rows.
        let c = db.compact_usage_study_capped(now, 2, 0).unwrap();
        assert_eq!(c.capped, 3);
        let r = rows(&db);
        assert_eq!(
            r.iter()
                .map(|r| r.sample.used_pct.unwrap())
                .collect::<Vec<_>>(),
            [51.0, 52.0]
        );
        assert!(
            db.ledger_entries(None, now - Duration::days(90), now)
                .unwrap()
                .is_empty()
        );
        // Compacting again is a no-op.
        assert_eq!(
            db.compact_usage_study(now).unwrap(),
            StudyCompaction::default()
        );
    }

    #[test]
    fn the_migration_reverts_cleanly_and_reapplies() {
        let db = Database::open_in_memory().unwrap();
        db.record_quota_samples("a", "antigravity", None, &[gemini(1.0)], Utc::now())
            .unwrap();
        assert!(db.has_usage_study().unwrap());
        db.revert_usage_study().unwrap();
        assert!(!db.has_usage_study().unwrap());
        assert_eq!(db.schema_version().unwrap(), USAGE_STUDY_VERSION - 1);
        let tables: i64 = db
            .with(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('quota_history','lease_ledger')",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert_eq!(tables, 0);
        db.migrate_pending().unwrap();
        assert!(db.has_usage_study().unwrap());
        assert!(rows(&db).is_empty());
    }

    /// A fixture day: two leases, usage reported by feedback, a limit at
    /// 11:00 recovered by an unlock at 16:00, a second limit at 18:00 not
    /// recovered, data-plane usage, and a falling Gemini window.
    #[test]
    fn summary_rolls_up_a_fixture_day() {
        let db = Database::open_in_memory().unwrap();
        let day = t("2026-12-16T00:00:00Z");
        let h = |n: i64| day + Duration::hours(n);
        let ws = "ws-1";
        let mut lease = NewLedgerEntry::new(h(9), LedgerKind::Lease, SOURCE_GRANT, ws);
        lease.lease_id = Some(lease_id("tok-1"));
        lease.model = Some("gemini-4-carbon".into());
        lease.expires_at = Some(h(10));
        db.insert_ledger_entry(&lease).unwrap();
        let usage = |i, o, cr, cw, r| ReportedUsage {
            input: Some(i),
            output: Some(o),
            cache_read: Some(cr),
            cache_write: Some(cw),
            requests: Some(r),
        };
        db.insert_ledger_entry(&feedback(h(10), "ok", Some(usage(1000, 200, 3000, 50, 4))))
            .unwrap();
        let mut limit = NewLedgerEntry::new(h(11), LedgerKind::Limit, SOURCE_GRANT, ws);
        limit.model = Some("gemini-4-carbon".into());
        db.insert_ledger_entry(&limit).unwrap();
        // A second limit inside the episode joins it.
        let mut dp = NewLedgerEntry::new(h(12), LedgerKind::Limit, SOURCE_DATA_PLANE, ws);
        dp.model = Some("gemini-4-carbon".into());
        db.insert_ledger_entry(&dp).unwrap();
        let mut lock = NewLedgerEntry::new(h(11), LedgerKind::Lock, SOURCE_ROUTER, ws);
        lock.lock_kind = Some("hard".into());
        lock.lock_until = Some(h(16));
        db.insert_ledger_entry(&lock).unwrap();
        db.insert_ledger_entry(&NewLedgerEntry::new(
            h(16),
            LedgerKind::Unlock,
            SOURCE_ROUTER,
            ws,
        ))
        .unwrap();
        let mut lease2 = lease.clone();
        lease2.ts = h(17);
        db.insert_ledger_entry(&lease2).unwrap();
        db.insert_ledger_entry(&feedback(
            h(17) + Duration::minutes(30),
            "quota_exhausted",
            Some(usage(10, 1, 0, 0, 1)),
        ))
        .unwrap();
        let mut limit2 = limit.clone();
        limit2.ts = h(18);
        db.insert_ledger_entry(&limit2).unwrap();
        // Another account's rows stay out of ws-1's day.
        db.insert_ledger_entry(&NewLedgerEntry::new(
            h(11),
            LedgerKind::Limit,
            SOURCE_GRANT,
            "ultra-1",
        ))
        .unwrap();
        for (n, used) in [(8, 0.0), (10, 40.0), (11, 100.0), (16, 0.0)] {
            db.record_quota_samples(ws, "antigravity", Some("ws-tier"), &[gemini(used)], h(n))
                .unwrap();
        }
        db.record_usage(&UsageRecord {
            ts: h(13) + Duration::minutes(5),
            model: "gemini-4-carbon".into(),
            target: format!("acct:{ws}"),
            requests: 3,
            input_tokens: 500,
            output_tokens: 50,
            cache_read_tokens: 100,
            cache_write_tokens: 0,
            ..Default::default()
        })
        .unwrap();
        let (from, to) = (day, day + Duration::days(1));
        let q = db.quota_history(None, from, to).unwrap();
        let l = db.ledger_entries(None, from, to).unwrap();
        let u: Vec<UsageRollup> = db.usage_since(from).unwrap();
        let s = build_study_summary(from, to, &q, &l, &u);
        assert_eq!(
            s.accounts
                .iter()
                .map(|a| a.account_id.as_str())
                .collect::<Vec<_>>(),
            ["ultra-1", "ws-1"]
        );
        let a = &s.accounts[1];
        assert_eq!(a.plan_tier.as_deref(), Some("ws-tier"));
        assert_eq!(a.days.len(), 1);
        let d = &a.days[0];
        assert_eq!(d.date.to_string(), "2026-12-16");
        assert_eq!(d.leases, 2);
        assert_eq!(d.limit_events, 3);
        assert_eq!(d.tokens.grant.input, 1010);
        assert_eq!(d.tokens.grant.requests, 5);
        assert_eq!(d.tokens.data_plane.input, 500);
        assert_eq!(d.tokens.data_plane.requests, 3);
        assert_eq!(d.tokens.total.input, 1510);
        assert_eq!(d.tokens.total.cache_read, 3100);
        assert_eq!(d.requests, 8);
        assert_eq!(d.recoveries.len(), 2);
        let first = &d.recoveries[0];
        assert_eq!(first.limited_at, h(11));
        assert_eq!(first.recovered_at, Some(h(16)));
        assert_eq!(first.recovery_secs, Some(5 * 3600));
        assert_eq!(first.recovered_by, Some("unlock"));
        assert_eq!(d.recoveries[1].recovered_at, None);
        // From the 16:00 recovery to the 18:00 limit.
        assert_eq!(d.first_limit_after_recovery_secs, [2 * 3600]);
        assert_eq!(d.remaining_fraction.len(), 1);
        let pts: Vec<f64> = d.remaining_fraction[0].points.iter().map(|p| p.1).collect();
        assert_eq!(pts, [1.0, 0.6, 0.0, 1.0]);

        // The history of the same day at an hourly grain.
        let hist = build_usage_history(ws, from, to, Grain::Hour, &q, &l, &u);
        assert_eq!(hist.leases.len(), 2);
        assert_eq!(hist.feedback.len(), 2);
        assert_eq!(hist.limit_events.len(), 5);
        assert_eq!(hist.quota.len(), 1);
        assert_eq!(hist.quota[0].points.len(), 4);
        let tok: Vec<(i64, u64, u64)> = hist
            .tokens
            .iter()
            .map(|s| ((s.t - day).num_hours(), s.grant.input, s.data_plane.input))
            .collect();
        assert_eq!(tok, [(10, 1000, 0), (13, 0, 500), (17, 10, 0)]);
    }
}
