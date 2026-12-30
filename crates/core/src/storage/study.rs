//! Usage study storage: `quota_history` and `lease_ledger` (schema v7).
//! See [`crate::usage_study`] for what the rows mean.

use chrono::{DateTime, Duration, Utc};
use rusqlite::{OptionalExtension, Row, params};

use super::Database;
use super::migrations::{USAGE_STUDY_DOWN, USAGE_STUDY_VERSION};
use crate::error::CoreResult;
use crate::usage::{UsageRollup, floor_hour};
use crate::usage_study::{
    INTERVAL_FUTURE_SKEW_SECS, LEASE_LEDGER_MAX_ROWS, LEDGER_FIELD_MAX, LEDGER_TEXT_MAX,
    LedgerKind, LedgerRow, MAX_SAMPLES_PER_POLL, NewLedgerEntry, QUOTA_HISTORY_COMPACT_AFTER_DAYS,
    QUOTA_HISTORY_HEARTBEAT_SECS, QUOTA_HISTORY_MAX_ROWS, QuotaHistoryRow, QuotaSample,
    QuotaSource, ReportedUsage, SOURCE_GRANT, SOURCE_ROUTER, USAGE_STUDY_RETENTION_DAYS,
    parse_ts_text, sanitize_field, sanitize_text_known, truncate_chars, ts_text,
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

/// A hard lock the ledger says was still running ([`Database::running_hard_locks`]).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredHardLock {
    pub account_id: String,
    /// The locked model, or `None` for the whole account.
    pub model: Option<String>,
    /// When the lock row was written.
    pub rejected_at: DateTime<Utc>,
    pub until: DateTime<Utc>,
    /// As the ledger keeps it (scrubbed, at most [`LEDGER_TEXT_MAX`] chars).
    pub reason: String,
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
     cache_write_tokens, reasoning_tokens, requests, interval_start, interval_end, \
     attributed_at, api_key_id, report_id, lease_known";

/// The rows of [`Database::quota_history`]: `?1` / `?2` from / to and, for one
/// account, `?3` the account. Its own statement, as SQLite would otherwise
/// scan the whole time range of every account; the index is named, so that it
/// never prefers to walk the table in id order.
fn quota_history_sql(one_account: bool) -> String {
    let (index, account) = if one_account {
        (
            "INDEXED BY idx_quota_history_account_ts",
            "account_id = ?3 AND",
        )
    } else {
        ("", "")
    };
    format!(
        "SELECT {QUOTA_COLS} FROM quota_history {index}
         WHERE {account} ts >= ?1 AND ts < ?2 ORDER BY id"
    )
}

/// One account's rows of [`Database::team_estimate_ledger`]: `?1` the
/// account, `?2` / `?3` / `?4` locks from / use from / to, `?5` the router's
/// source.
fn team_ledger_sql() -> String {
    format!(
        "SELECT {LEDGER_COLS} FROM lease_ledger
         WHERE account_id = ?1 AND ts >= ?2 AND ts < ?4
           AND ((kind IN ('lock','unlock') AND source = ?5)
             OR (kind = 'feedback' AND (ts >= ?3 OR attributed_at >= ?3)))"
    )
}

/// Account meta key of an account's Cloud Code project (written by the
/// Antigravity poller and grant broker); its value is scrubbed from every
/// ledger text.
const META_PROJECT_ID: &str = "project_id";

/// How long a `limit` row without a known lock end counts as open.
pub const LIMIT_OPEN_DEFAULT_SECS: i64 = 3600;

fn ledger_row(r: &Row<'_>) -> rusqlite::Result<LedgerRow> {
    let usage = ReportedUsage {
        input: u64_col(r.get(18)?),
        output: u64_col(r.get(19)?),
        cache_read: u64_col(r.get(20)?),
        cache_write: u64_col(r.get(21)?),
        reasoning: u64_col(r.get(22)?),
        requests: u64_col(r.get(23)?),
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
            interval_start: opt_ts(r.get(24)?),
            interval_end: opt_ts(r.get(25)?),
            api_key_id: r.get(27)?,
            report_id: r.get(28)?,
            lease_known: r.get::<_, Option<i64>>(29)?.map(|v| v != 0),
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
        self.tx_immediate(|tx| {
            let mut written = 0;
            let mut last = tx.prepare_cached(&format!(
                "SELECT {QUOTA_COLS} FROM quota_history
                 WHERE account_id=?1 AND source=?2 AND bucket=?3 AND token_type IS ?4
                 ORDER BY id DESC LIMIT 1"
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
                    .query_row(
                        params![account_id, s.source.as_str(), bucket, token_type],
                        quota_row,
                    )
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
    /// (see [`sanitize_text_known`]; the account's stored Cloud Code project
    /// id is removed by value too). Returns the row id, or `None` when the
    /// row repeats a `report_id` already recorded for the account (nothing
    /// is written).
    pub fn insert_ledger_entry(&self, e: &NewLedgerEntry) -> CoreResult<Option<i64>> {
        let u = e.usage.unwrap_or_default();
        self.with(|c| {
            let project: Option<String> = c
                .query_row(
                    "SELECT meta_value FROM account_meta WHERE account_id=?1 AND meta_key=?2",
                    params![e.account_id, META_PROJECT_ID],
                    |r| r.get(0),
                )
                .optional()?;
            let known: Vec<&str> = project.as_deref().into_iter().collect();
            let field = |v: &Option<String>| {
                v.as_deref()
                    .and_then(|s| sanitize_text_known(s, LEDGER_FIELD_MAX, &known))
            };
            let text = |v: &Option<String>| {
                v.as_deref()
                    .and_then(|s| sanitize_text_known(s, LEDGER_TEXT_MAX, &known))
            };
            let n = c.execute(
                &format!(
                    "INSERT OR IGNORE INTO lease_ledger({}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29)",
                    LEDGER_COLS.trim_start_matches("id, ")
                ),
                params![
                    ts_text(e.ts),
                    e.kind.as_str(),
                    e.source,
                    e.account_id,
                    // Our own digests: kept exactly (never scrubbed).
                    e.lease_id.as_deref().map(|v| truncate_chars(v, 64)),
                    field(&e.model),
                    e.session.as_deref().map(|v| truncate_chars(v, 64)),
                    field(&e.node),
                    e.expires_at.map(ts_text),
                    field(&e.outcome),
                    i64_of(e.retry_after_secs),
                    text(&e.reason),
                    field(&e.quota_reset_delay),
                    field(&e.quota_reset_timestamp),
                    text(&e.message),
                    field(&e.lock_kind),
                    e.lock_until.map(ts_text),
                    i64_of(u.input),
                    i64_of(u.output),
                    i64_of(u.cache_read),
                    i64_of(u.cache_write),
                    i64_of(u.reasoning),
                    i64_of(u.requests),
                    e.interval_start.map(ts_text),
                    e.interval_end.map(ts_text),
                    ts_text(e.attributed_at()),
                    // A non-secret id: kept exactly (the free-text cleaner
                    // would mask a run of digits inside it).
                    e.api_key_id.as_deref().map(|v| truncate_chars(v, 64)),
                    e.report_id.as_deref().map(|r| truncate_chars(r, 64)),
                    e.lease_known.map(i64::from),
                ],
            )?;
            Ok((n > 0).then(|| c.last_insert_rowid()))
        })
    }

    /// Whether a grant lease named `lease_id` ([`crate::usage_study::lease_id`])
    /// of `account_id` went out to `api_key_id` (exactly; `None` is the open
    /// data plane) at or after `since`, on a token expiring after
    /// `expires_after`.
    pub fn lease_on_record(
        &self,
        account_id: &str,
        lease_id: &str,
        api_key_id: Option<&str>,
        since: DateTime<Utc>,
        expires_after: DateTime<Utc>,
    ) -> CoreResult<bool> {
        // Both times are fixed-width RFC 3339 UTC: they compare as text.
        self.with(|c| {
            c.query_row(
                "SELECT EXISTS(
                   SELECT 1 FROM lease_ledger
                   WHERE account_id=?1 AND ts >= ?2 AND kind='lease' AND source=?3
                     AND lease_id=?4 AND api_key_id IS ?5 AND expires_at > ?6)",
                params![
                    account_id,
                    ts_text(since),
                    SOURCE_GRANT,
                    lease_id,
                    api_key_id,
                    ts_text(expires_after),
                ],
                |r| r.get(0),
            )
        })
    }

    /// Whether a limit of `account_id` for `model` (exactly; `None` is the
    /// whole account) is still open at `now`: its latest `limit` row's
    /// `lock_until` is ahead, or, without one, the row is under
    /// [`LIMIT_OPEN_DEFAULT_SECS`] old. Writers also require the router's
    /// hard lock to still hold, so a lock healed early (a poll found room)
    /// lets the next limit be recorded as a new one.
    pub fn limit_open(
        &self,
        account_id: &str,
        model: Option<&str>,
        now: DateTime<Utc>,
    ) -> CoreResult<bool> {
        // Rows store the cleaned model name: compare against the same.
        let model = model.and_then(sanitize_field);
        let row: Option<(String, Option<String>)> = self.with(|c| {
            c.query_row(
                "SELECT ts, lock_until FROM lease_ledger
                 WHERE account_id=?1 AND kind='limit' AND model IS ?2
                 ORDER BY id DESC LIMIT 1",
                params![account_id, model],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
        })?;
        Ok(row.is_some_and(|(ts, until)| match opt_ts(until) {
            Some(u) => u > now,
            None => parse_ts_text(&ts)
                .is_some_and(|t| now - t < Duration::seconds(LIMIT_OPEN_DEFAULT_SECS)),
        }))
    }

    /// The router's hard locks still running at `now`, as the ledger last
    /// recorded them: for each account (or account and model), its newest
    /// router `lock` / `unlock` row, kept only when it is a `hard` lock whose
    /// `lock_until` is after `now`. A newer unlock, a newer transient lock or
    /// a row whose times do not parse means no lock. Ordered by row id.
    pub fn running_hard_locks(&self, now: DateTime<Utc>) -> CoreResult<Vec<StoredHardLock>> {
        let rows: Vec<Option<StoredHardLock>> = self.with(|c| {
            // `lock_until` is fixed-width RFC 3339 UTC: it compares as text
            // (and is parsed again below).
            let mut st = c.prepare(
                "SELECT l.ts, l.account_id, l.model, l.lock_until, l.reason
                 FROM lease_ledger l
                 WHERE l.kind = 'lock' AND l.source = ?1 AND l.lock_kind = 'hard'
                   AND l.lock_until > ?2
                   AND NOT EXISTS (
                     SELECT 1 FROM lease_ledger n
                     WHERE n.account_id = l.account_id AND n.model IS l.model
                       AND n.kind IN ('lock','unlock') AND n.source = ?1
                       AND n.id > l.id)
                 ORDER BY l.id",
            )?;
            let it = st.query_map(params![SOURCE_ROUTER, ts_text(now)], |r| {
                let rejected_at = parse_ts_text(&r.get::<_, String>(0)?);
                let until = parse_ts_text(&r.get::<_, String>(3)?).filter(|u| *u > now);
                let (Some(rejected_at), Some(until)) = (rejected_at, until) else {
                    return Ok(None);
                };
                Ok(Some(StoredHardLock {
                    account_id: r.get(1)?,
                    model: r.get(2)?,
                    rejected_at,
                    until,
                    reason: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                }))
            })?;
            it.collect()
        })?;
        Ok(rows.into_iter().flatten().collect())
    }

    /// The newest usage hour with requests for `target` (`acct:<id>`) at or
    /// after `from`'s hour (account health seeds a first-seen account's last
    /// success with it).
    pub fn newest_usage_hour(
        &self,
        target: &str,
        from: DateTime<Utc>,
    ) -> CoreResult<Option<DateTime<Utc>>> {
        self.newest_hour(
            "SELECT MAX(hour) FROM usage_rollups WHERE target = ?1 AND hour >= ?2 AND requests > 0",
            target,
            from,
        )
    }

    /// [`Self::newest_usage_hour`], but only of hours with output tokens: a
    /// native turn that failed before any output leaves a row too, with its
    /// request, estimated input tokens and their value.
    pub fn newest_output_hour(
        &self,
        target: &str,
        from: DateTime<Utc>,
    ) -> CoreResult<Option<DateTime<Utc>>> {
        self.newest_hour(
            "SELECT MAX(hour) FROM usage_rollups WHERE target = ?1 AND hour >= ?2 AND output_tokens > 0",
            target,
            from,
        )
    }

    /// The hour `sql` finds for `target` (`?1`) at or after `from`'s (`?2`).
    fn newest_hour(
        &self,
        sql: &str,
        target: &str,
        from: DateTime<Utc>,
    ) -> CoreResult<Option<DateTime<Utc>>> {
        let lo = floor_hour(from).to_rfc3339();
        let hour: Option<String> =
            self.with(|c| c.query_row(sql, params![target, lo], |r| r.get(0)))?;
        Ok(hour.as_deref().and_then(parse_ts_text))
    }

    /// Data-plane usage rollups with an hour in `[floor_hour(from), to)`.
    pub fn usage_between(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> CoreResult<Vec<UsageRollup>> {
        // `usage_rollups.hour` is plain RFC 3339 of a whole UTC hour.
        let lo = floor_hour(from).to_rfc3339();
        let hi = to.to_rfc3339();
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT hour, model, target, requests, input_tokens, output_tokens, reasoning_tokens,
                   cache_read_tokens, cache_write_tokens, api_equiv_usd, actual_api_usd, bucket_delta_pct
                 FROM usage_rollups WHERE hour >= ?1 AND hour < ?2 ORDER BY hour, model, target",
            )?;
            let it = st.query_map(params![lo, hi], |r| {
                Ok(UsageRollup {
                    hour: parse_ts_text(&r.get::<_, String>(0)?).unwrap_or(DateTime::UNIX_EPOCH),
                    model: r.get(1)?,
                    target: r.get(2)?,
                    requests: r.get::<_, i64>(3)?.max(0) as u64,
                    input_tokens: r.get::<_, i64>(4)?.max(0) as u64,
                    output_tokens: r.get::<_, i64>(5)?.max(0) as u64,
                    reasoning_tokens: r.get::<_, i64>(6)?.max(0) as u64,
                    cache_read_tokens: r.get::<_, i64>(7)?.max(0) as u64,
                    cache_write_tokens: r.get::<_, i64>(8)?.max(0) as u64,
                    api_equiv_usd: r.get(9)?,
                    actual_api_usd: r.get(10)?,
                    bucket_delta_pct: r.get(11)?,
                })
            })?;
            it.collect()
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
            let mut st = c.prepare_cached(&quota_history_sql(account_id.is_some()))?;
            let (from, to) = (ts_text(from), ts_text(to));
            let rows = match account_id {
                Some(id) => st.query_map(params![from, to, id], quota_row)?,
                None => st.query_map(params![from, to], quota_row)?,
            };
            rows.collect()
        })
    }

    /// Ledger rows that happened, or whose tokens count ([`NewLedgerEntry::
    /// attributed_at`]), in `[from, to)` (of one account, or all), in id
    /// order.
    pub fn ledger_entries(
        &self,
        account_id: Option<&str>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> CoreResult<Vec<LedgerRow>> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {LEDGER_COLS} FROM lease_ledger
                 WHERE ((ts >= ?1 AND ts < ?2) OR (attributed_at >= ?1 AND attributed_at < ?2))
                   AND (?3 IS NULL OR account_id = ?3) ORDER BY id"
            ))?;
            let rows = st.query_map(params![ts_text(from), ts_text(to), account_id], ledger_row)?;
            rows.collect()
        })
    }

    /// The ledger rows estimated Workspace Team quota reads, of `account_ids`
    /// only, in id order: the router's `lock` / `unlock` rows written in
    /// `[locks_from, to)`, and `feedback` rows written in `[locks_from, to)`
    /// that happened, or whose tokens count ([`NewLedgerEntry::
    /// attributed_at`]), at or after `use_from`. Each account is one range
    /// of `idx_lease_ledger_account_ts`: other accounts' rows are never
    /// visited, and rows of other kinds are skipped without being decoded.
    ///
    /// Only rows written at or after `locks_from` are read, while a row's
    /// tokens can count up to [`INTERVAL_FUTURE_SKEW_SECS`] after it was
    /// written. So `locks_from` must be at least that long before
    /// `use_from`, or use written just before `locks_from` and counting
    /// after `use_from` would be missed (the estimates read 7 days of use
    /// and [`crate::team_estimate::ledger_since`], about 20 days, of locks).
    pub fn team_estimate_ledger(
        &self,
        account_ids: &[&str],
        locks_from: DateTime<Utc>,
        use_from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> CoreResult<Vec<LedgerRow>> {
        debug_assert!(
            locks_from <= use_from - Duration::seconds(INTERVAL_FUTURE_SKEW_SECS),
            "locks_from must reach far enough back for the use read"
        );
        if account_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut rows: Vec<LedgerRow> = self.with(|c| {
            let mut st = c.prepare_cached(&team_ledger_sql())?;
            let (locks_from, use_from, to) = (ts_text(locks_from), ts_text(use_from), ts_text(to));
            let mut out = Vec::new();
            for id in account_ids {
                let rows = st.query_map(
                    params![id, locks_from, use_from, to, SOURCE_ROUTER],
                    ledger_row,
                )?;
                for r in rows {
                    out.push(r?);
                }
            }
            Ok(out)
        })?;
        rows.sort_by_key(|r| r.id);
        rows.dedup_by_key(|r| r.id);
        Ok(rows)
    }

    /// One account's `lease`, `feedback` and `limit` rows in `[from, to]`:
    /// the newest `limit` of them, oldest first (account health).
    pub fn ledger_health_rows(
        &self,
        account_id: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        limit: usize,
    ) -> CoreResult<Vec<LedgerRow>> {
        let mut rows: Vec<LedgerRow> = self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {LEDGER_COLS} FROM lease_ledger
                 WHERE account_id = ?1 AND ts >= ?2 AND ts <= ?3
                   AND kind IN ('lease','feedback','limit')
                 ORDER BY ts DESC, id DESC LIMIT ?4"
            ))?;
            let rows = st.query_map(
                params![account_id, ts_text(from), ts_text(to), limit as i64],
                ledger_row,
            )?;
            rows.collect()
        })?;
        rows.reverse();
        Ok(rows)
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
                   GROUP BY account_id, source, bucket, token_type, substr(ts, 1, 13))",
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
    /// row). The next [`Database::open`] re-creates them empty. The `lease`
    /// rows also prove leases ([`Database::lease_on_record`]): without them,
    /// feedback on a lease the running router did not hand out is refused,
    /// except `usage`.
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

    #[test]
    fn the_newest_output_hour_skips_hours_without_output() {
        let db = Database::open_in_memory().unwrap();
        let turn = |at: &str, model: &str, target: &str, output_tokens| {
            db.record_usage(&UsageRecord {
                ts: t(at),
                model: model.into(),
                target: target.into(),
                requests: 1,
                input_tokens: 40,
                output_tokens,
                api_equiv_usd: 0.1,
                ..Default::default()
            })
            .unwrap();
        };
        let from = t("2026-12-16T08:30:00Z");
        let newest = |target: &str| {
            let output = db.newest_output_hour(target, from).unwrap();
            (db.newest_usage_hour(target, from).unwrap(), output)
        };
        let hour = |h: &str| Some(t(&format!("2026-12-16T{h}:00:00Z")));
        assert_eq!(newest("acct:ws-1"), (None, None));
        // Output from before `from`'s hour is not looked at.
        turn("2026-12-16T07:59:00Z", "gemini-4-neon", "acct:ws-1", 9);
        assert_eq!(newest("acct:ws-1"), (None, None));
        // An older hour with output, a newer one of requests without any.
        turn("2026-12-16T09:10:00Z", "gemini-4-neon", "acct:ws-1", 7);
        turn("2026-12-16T11:20:00Z", "gemini-4-neon", "acct:ws-1", 0);
        assert_eq!(newest("acct:ws-1"), (hour("11"), hour("09")));
        // Two models in one hour, one of them with output.
        turn("2026-12-16T10:05:00Z", "gemini-4-neon", "acct:ws-1", 0);
        turn("2026-12-16T10:40:00Z", "gemini-4-carbon", "acct:ws-1", 3);
        assert_eq!(newest("acct:ws-1"), (hour("11"), hour("10")));
        // Another account's output is its own.
        turn("2026-12-16T12:00:00Z", "gemini-4-neon", "acct:ws-2", 5);
        assert_eq!(newest("acct:ws-1"), (hour("11"), hour("10")));
        assert_eq!(newest("acct:ws-2"), (hour("12"), hour("12")));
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
    fn a_lease_on_record_matches_token_account_key_and_expiry() {
        let db = Database::open_in_memory().unwrap();
        let at = t("2026-12-16T10:00:00Z");
        let hour = Duration::hours(1);
        let lease = |tok: &str, key: Option<&str>| {
            let mut e = NewLedgerEntry::new(at, LedgerKind::Lease, SOURCE_GRANT, "ws-1");
            e.lease_id = Some(lease_id(tok));
            e.api_key_id = key.map(Into::into);
            e.expires_at = Some(at + hour);
            e
        };
        db.insert_ledger_entry(&lease("tok", Some("key_a")))
            .unwrap();
        db.insert_ledger_entry(&lease("tok-open", None)).unwrap();
        // A report naming a token is no lease of it.
        let mut reported = feedback(at, "usage", None);
        reported.lease_id = Some(lease_id("reported"));
        reported.expires_at = Some(at + hour);
        db.insert_ledger_entry(&reported).unwrap();

        let on = |acct: &str, tok: &str, key: Option<&str>, since, expires_after| {
            db.lease_on_record(acct, &lease_id(tok), key, since, expires_after)
                .unwrap()
        };
        assert!(on("ws-1", "tok", Some("key_a"), at, at));
        assert!(on("ws-1", "tok-open", None, at, at));
        // Another token, account or key, and no key against a key's lease.
        assert!(!on("ws-1", "other", Some("key_a"), at, at));
        assert!(!on("ws-2", "tok", Some("key_a"), at, at));
        assert!(!on("ws-1", "tok", Some("key_b"), at, at));
        assert!(!on("ws-1", "tok", None, at, at));
        assert!(!on("ws-1", "tok-open", Some("key_a"), at, at));
        assert!(!on("ws-1", "reported", None, at, at));
        // Past its expiry, or leased before the period asked about.
        assert!(!on("ws-1", "tok", Some("key_a"), at, at + hour));
        assert!(!on("ws-1", "tok", Some("key_a"), at + hour, at));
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
                reasoning: Some(7),
                requests: Some(2),
            }),
        );
        db.ensure_account("ws-1", crate::SubscriptionProvider::Antigravity, "ws")
            .unwrap();
        db.set_account_meta("ws-1", "project_id", "quiet-fox-zz9")
            .unwrap();
        e.reason = Some("RESOURCE_EXHAUSTED for a@b.co projects/p-123 (quiet-fox-zz9)".into());
        e.report_id = Some("rep-1".into());
        // A real key id shape whose hex holds a 10+ digit run.
        e.api_key_id = Some("key_8f3a0123456789b4c1d2e3".into());
        e.lease_known = Some(false);
        e.quota_reset_delay = Some("3600s".into());
        e.quota_reset_timestamp = Some("2026-12-16T15:00:00Z".into());
        e.message = Some("y".repeat(1000));
        e.retry_after_secs = Some(60);
        e.interval_start = Some(at - Duration::minutes(5));
        e.interval_end = Some(at);
        assert!(db.insert_ledger_entry(&e).unwrap().is_some());
        // A repeated report id for the account is dropped; another
        // account may use the same id.
        assert_eq!(db.insert_ledger_entry(&e).unwrap(), None);
        let mut other = e.clone();
        other.account_id = "ws-2".into();
        assert!(db.insert_ledger_entry(&other).unwrap().is_some());
        let got = db
            .ledger_entries(Some("ws-1"), at, at + Duration::seconds(1))
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].entry.report_id.as_deref(), Some("rep-1"));
        assert_eq!(
            got[0].entry.api_key_id.as_deref(),
            Some("key_8f3a0123456789b4c1d2e3")
        );
        assert_eq!(got[0].entry.lease_known, Some(false));
        assert_eq!(got[0].entry.lease_id, e.lease_id);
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
            !reason.contains("a@b.co")
                && !reason.contains("p-123")
                && !reason.contains("quiet-fox-zz9"),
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
        let v7: i64 = db
            .with(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM schema_migrations WHERE version = ?1",
                    params![USAGE_STUDY_VERSION],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert_eq!(v7, 0);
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

    /// A fixture day of one Workspace seat (ws-1), every time UTC:
    /// - 09:00 lease; 10:00 `ok` report with usage (the Gemini worked
    ///   example: 1000 prompt, 800 cached, 150 + 50 thinking).
    /// - 11:00 limit (grant) with the broker's hard lock until 16:00; 12:00
    ///   a data-plane limit joins it; a `usage` report at 13:00 and an `ok`
    ///   about an older lease change nothing.
    /// - 16:00 the lock runs out; the 16:00:30 re-lease is limited again at
    ///   16:01 (no recovery); the 17:00 lease is the true recovery.
    /// - 18:00 a new limit, not recovered.
    /// - 23:59-00:04 a usage interval reported at 00:04 the next day counts
    ///   on this day.
    #[test]
    fn summary_rolls_up_a_fixture_day() {
        let db = Database::open_in_memory().unwrap();
        let day = t("2026-12-16T00:00:00Z");
        let h = |n: i64| day + Duration::hours(n);
        let ws = "ws-1";
        let carbon = Some("gemini-4-carbon".to_string());
        let ins = |e: &NewLedgerEntry| db.insert_ledger_entry(e).unwrap();
        let lease = |at: DateTime<Utc>, tok: &str| {
            let mut e = NewLedgerEntry::new(at, LedgerKind::Lease, SOURCE_GRANT, ws);
            e.lease_id = Some(lease_id(tok));
            e.model = carbon.clone();
            e.expires_at = Some(at + Duration::hours(1));
            e
        };
        let limit = |at: DateTime<Utc>, source: &str| {
            let mut e = NewLedgerEntry::new(at, LedgerKind::Limit, source, ws);
            e.model = carbon.clone();
            e
        };
        let gemini_call = ReportedUsage {
            input: Some(200),
            output: Some(200),
            cache_read: Some(800),
            cache_write: Some(0),
            reasoning: Some(50),
            requests: Some(1),
        };
        ins(&lease(h(9), "tok"));
        ins(&feedback(h(10), "ok", Some(gemini_call)));
        let mut lock = NewLedgerEntry::new(
            h(11) - Duration::seconds(1),
            LedgerKind::Lock,
            SOURCE_ROUTER,
            ws,
        );
        lock.lock_kind = Some("hard".into());
        lock.lock_until = Some(h(16));
        ins(&lock);
        ins(&limit(h(11), SOURCE_GRANT));
        ins(&limit(h(12), SOURCE_DATA_PLANE));
        // Record-only usage and an `ok` about the 09:00 lease: no recovery.
        ins(&feedback(h(13), "usage", Some(gemini_call)));
        ins(&feedback(h(14), "ok", None));
        // A transient unlock is no recovery either.
        let mut unlock = NewLedgerEntry::new(h(15), LedgerKind::Unlock, SOURCE_ROUTER, ws);
        unlock.lock_kind = Some("transient".into());
        ins(&unlock);
        ins(&lease(h(16) + Duration::seconds(30), "tok-2"));
        ins(&limit(h(16) + Duration::seconds(60), SOURCE_GRANT));
        // The broker's fresh 1 h lock for that re-limit.
        let mut relock = NewLedgerEntry::new(
            h(16) + Duration::seconds(59),
            LedgerKind::Lock,
            SOURCE_ROUTER,
            ws,
        );
        relock.lock_kind = Some("hard".into());
        relock.lock_until = Some(h(17) + Duration::seconds(60));
        ins(&relock);
        ins(&lease(h(17), "tok-3"));
        ins(&limit(h(18), SOURCE_GRANT));
        // A report sent after midnight for an interval that began before.
        let mut late = feedback(h(24) + Duration::minutes(4), "usage", Some(gemini_call));
        late.interval_start = Some(h(23) + Duration::minutes(59));
        late.interval_end = Some(h(24) + Duration::minutes(4));
        ins(&late);
        // Another account's rows stay out of ws-1's day.
        ins(&NewLedgerEntry::new(
            h(11),
            LedgerKind::Limit,
            SOURCE_GRANT,
            "ultra-1",
        ));
        for (n, used) in [(8, 0.0), (10, 40.0), (11, 100.0), (17, 0.0)] {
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
            reasoning_tokens: 10,
            cache_read_tokens: 100,
            cache_write_tokens: 0,
            ..Default::default()
        })
        .unwrap();
        let summary = |from: DateTime<Utc>, to: DateTime<Utc>| {
            let q = db.quota_history(None, from, to).unwrap();
            let l = db.ledger_entries(None, from, to).unwrap();
            let u: Vec<UsageRollup> = db.usage_between(from, to).unwrap();
            (build_study_summary(from, to, &q, &l, &u), q, l, u)
        };
        let (from, to) = (day, day + Duration::days(1));
        let (s, q, l, u) = summary(from, to);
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
        assert_eq!(d.leases, 3);
        // Four `limit` rows, two limits (11:00 joined by 12:00 and 16:01;
        // 18:00).
        assert_eq!(d.limit_events, 2);
        // Three Gemini calls reported (10:00, 13:00, the 23:59 interval)
        // plus the data plane; nothing is counted twice.
        assert_eq!(d.tokens.grant.input, 600);
        assert_eq!(d.tokens.grant.cache_read, 2400);
        assert_eq!(d.tokens.grant.output, 600);
        assert_eq!(d.tokens.grant.reasoning, 150);
        assert_eq!(d.tokens.grant.requests, 3);
        assert_eq!(d.tokens.grant.total_tokens(), 3600);
        assert_eq!(d.tokens.data_plane.input, 500);
        assert_eq!(d.tokens.data_plane.reasoning, 10);
        assert_eq!(d.tokens.total.input, 1100);
        assert_eq!(d.tokens.total_tokens, 3600 + 650);
        assert_eq!(d.requests, 6);
        assert_eq!(d.tokens_by_model["gemini-4-carbon"].total_tokens(), 4250);
        // Episode 1: 11:00, joined at 12:00 and 16:01; the lock ran out at
        // 16:00; the 16:00:30 re-lease failed; 17:00 recovered.
        assert_eq!(d.recoveries.len(), 2);
        let first = &d.recoveries[0];
        assert_eq!(first.model, carbon);
        assert_eq!(first.limited_at, h(11));
        assert_eq!(first.limits, 3);
        // The first lock's end, not the re-lock's: the gap to the true
        // recovery stays visible.
        assert_eq!(first.lock_released_at, Some(h(16)));
        assert_eq!(first.lock_secs, Some(5 * 3600));
        assert_eq!(first.relocks, 1);
        assert_eq!(first.recovered_at, Some(h(17)));
        assert_eq!(first.recovery_secs, Some(6 * 3600));
        assert_eq!(first.recovered_by, Some("lease"));
        assert_eq!(d.recoveries[1].limited_at, h(18));
        assert_eq!(d.recoveries[1].recovered_at, None);
        // From the 17:00 recovery to the 18:00 limit.
        assert_eq!(d.first_limit_after_recovery_secs, [3600]);
        assert_eq!(d.remaining_fraction.len(), 1);
        let pts: Vec<f64> = d.remaining_fraction[0].points.iter().map(|p| p.1).collect();
        assert_eq!(pts, [1.0, 0.6, 0.0, 1.0]);

        // The next day holds no tokens of the 23:59 interval.
        let (next, ..) = summary(to, to + Duration::days(1));
        let ws_next = next.accounts.iter().find(|a| a.account_id == ws);
        assert!(
            ws_next.is_none_or(|a| a.days.iter().all(|d| d.tokens.grant.is_zero())),
            "{ws_next:?}"
        );

        // The history of the same day at an hourly grain.
        let hist = build_usage_history(ws, from, to, Grain::Hour, &q, &l, &u);
        assert_eq!(hist.leases.len(), 3);
        // The 00:04 report happened the next day: not among this day's
        // events, though its tokens count here.
        assert_eq!(hist.feedback.len(), 3);
        assert_eq!(hist.limit_events.len(), 7);
        assert_eq!(hist.quota.len(), 1);
        assert_eq!(hist.quota[0].points.len(), 4);
        let tok: Vec<(i64, u64, u64)> = hist
            .tokens
            .iter()
            .map(|s| ((s.t - day).num_hours(), s.grant.input, s.data_plane.input))
            .collect();
        assert_eq!(tok, [(10, 200, 0), (13, 200, 500), (23, 200, 0)]);
    }

    /// An episode that begins at 22:00 and recovers at 03:00 the next day:
    /// the first day reports it whole (read with a margin), the second day
    /// does not repeat it but measures its next limit from that recovery.
    /// An `ok` naming no model speaks for its lease's model only.
    #[test]
    fn episodes_crossing_midnight_are_seen_whole_and_reported_once() {
        let db = Database::open_in_memory().unwrap();
        let d1 = t("2026-12-16T00:00:00Z");
        let h = |n: i64| d1 + Duration::hours(n);
        let ws = "ws-1";
        let ins = |e: &NewLedgerEntry| db.insert_ledger_entry(e).unwrap();
        let with_model = |mut e: NewLedgerEntry, m: &str| {
            e.model = Some(m.into());
            e
        };
        ins(&with_model(
            NewLedgerEntry::new(h(22), LedgerKind::Limit, SOURCE_GRANT, ws),
            "gemini-4-carbon",
        ));
        // Another model's limit stays open: the carbon `ok` below must not
        // close it.
        ins(&with_model(
            NewLedgerEntry::new(h(22), LedgerKind::Limit, SOURCE_GRANT, ws),
            "gemini-4-neon",
        ));
        let mut lease = NewLedgerEntry::new(h(27), LedgerKind::Lease, SOURCE_GRANT, ws);
        lease.lease_id = Some(lease_id("tok-x"));
        lease.model = Some("gemini-4-carbon".into());
        ins(&lease);
        let mut ok = NewLedgerEntry::new(
            h(27) + Duration::minutes(10),
            LedgerKind::Feedback,
            SOURCE_GRANT,
            ws,
        );
        ok.outcome = Some("ok".into());
        ok.lease_id = Some(lease_id("tok-x"));
        ins(&ok);
        ins(&with_model(
            NewLedgerEntry::new(h(34), LedgerKind::Limit, SOURCE_GRANT, ws),
            "gemini-4-carbon",
        ));
        let now = h(48);
        let summary = |from: DateTime<Utc>, to: DateTime<Utc>| {
            let (lo, hi) = crate::usage_study::ledger_read_window(from, to, now);
            let l = db.ledger_entries(None, lo, hi).unwrap();
            build_study_summary(from, to, &[], &l, &[])
        };
        let day1 = summary(d1, h(24));
        let eps = &day1.accounts[0].days[0].recoveries;
        assert_eq!(eps.len(), 2);
        let carbon = eps
            .iter()
            .find(|e| e.model.as_deref() == Some("gemini-4-carbon"))
            .unwrap();
        assert_eq!(carbon.recovered_at, Some(h(27)));
        assert_eq!(carbon.recovery_secs, Some(5 * 3600));
        let neon = eps
            .iter()
            .find(|e| e.model.as_deref() == Some("gemini-4-neon"))
            .unwrap();
        assert_eq!(neon.recovered_at, None);
        let day2 = summary(h(24), h(48));
        let d = &day2.accounts[0].days;
        let recs: Vec<_> = d.iter().flat_map(|d| d.recoveries.iter()).collect();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].limited_at, h(34));
        let gaps: Vec<i64> = d
            .iter()
            .flat_map(|d| d.first_limit_after_recovery_secs.iter().copied())
            .collect();
        assert_eq!(gaps, [7 * 3600]);
        // The read window never reaches past now.
        let (lo, hi) = crate::usage_study::ledger_read_window(h(24), h(48), h(30));
        assert_eq!((lo, hi), (h(0), h(48)));
        let (_, hi) = crate::usage_study::ledger_read_window(d1, h(24), h(30));
        assert_eq!(hi, h(30));
    }

    /// A dead seat keeps reporting one limit: a new `limit` row each time
    /// the last one's lock ends, all joining one unrecovered episode. The
    /// day counts one limit. An unlock after the recovery is never the
    /// episode's lock release; one between the limit and the recovery is.
    #[test]
    fn repeated_limit_rows_count_once_and_late_unlocks_are_ignored() {
        let db = Database::open_in_memory().unwrap();
        let day = t("2026-12-16T00:00:00Z");
        let h = |n: i64| day + Duration::hours(n);
        let ins = |e: &NewLedgerEntry| db.insert_ledger_entry(e).unwrap();
        let ev = |at, kind, account: &str| NewLedgerEntry::new(at, kind, SOURCE_GRANT, account);
        // Dead seat: limits at 01:00, 02:00, 03:00, never recovered.
        for n in 1..=3 {
            ins(&ev(h(n), LedgerKind::Limit, "dead"));
        }
        // Another seat: limited at 05:00 with no lock row, recovered by a
        // lease at 07:00; a hard unlock at 08:00 is after the recovery.
        ins(&ev(h(5), LedgerKind::Limit, "live"));
        ins(&ev(h(7), LedgerKind::Lease, "live"));
        let mut late = NewLedgerEntry::new(h(8), LedgerKind::Unlock, SOURCE_ROUTER, "live");
        late.lock_kind = Some("hard".into());
        ins(&late);
        // A third seat: a hard unlock at 10:30 between its 10:00 limit and
        // its 12:00 recovery.
        ins(&ev(h(10), LedgerKind::Limit, "third"));
        let mut early = NewLedgerEntry::new(
            h(10) + Duration::minutes(30),
            LedgerKind::Unlock,
            SOURCE_ROUTER,
            "third",
        );
        early.lock_kind = Some("hard".into());
        ins(&early);
        ins(&ev(h(12), LedgerKind::Lease, "third"));
        let (from, to) = (day, day + Duration::days(1));
        let l = db.ledger_entries(None, from, to).unwrap();
        let s = build_study_summary(from, to, &[], &l, &[]);
        let acct = |id: &str| &s.accounts.iter().find(|a| a.account_id == id).unwrap().days[0];
        let dead = acct("dead");
        assert_eq!(dead.limit_events, 1);
        assert_eq!(dead.recoveries.len(), 1);
        assert_eq!(dead.recoveries[0].limits, 3);
        assert_eq!(dead.recoveries[0].recovered_at, None);
        let live = &acct("live").recoveries[0];
        assert_eq!(live.recovered_at, Some(h(7)));
        assert_eq!(live.lock_released_at, None);
        assert_eq!(live.lock_secs, None);
        let third = &acct("third").recoveries[0];
        assert_eq!(third.lock_released_at, Some(h(10) + Duration::minutes(30)));
        assert_eq!(third.lock_secs, Some(1800));
        assert_eq!(third.recovered_at, Some(h(12)));
    }

    #[test]
    fn limits_are_open_per_account_and_model_until_their_lock_ends() {
        let db = Database::open_in_memory().unwrap();
        let now = t("2026-12-16T12:00:00Z");
        let limit = |model: Option<&str>, until: Option<DateTime<Utc>>, at: DateTime<Utc>| {
            let mut e = NewLedgerEntry::new(at, LedgerKind::Limit, SOURCE_GRANT, "ws-1");
            e.model = model.map(str::to_string);
            e.lock_until = until;
            db.insert_ledger_entry(&e).unwrap();
        };
        assert!(!db.limit_open("ws-1", Some("m1"), now).unwrap());
        limit(Some("m1"), Some(now + Duration::hours(1)), now);
        assert!(db.limit_open("ws-1", Some("m1"), now).unwrap());
        // Another model, the whole account and another account are apart.
        assert!(!db.limit_open("ws-1", Some("m2"), now).unwrap());
        assert!(!db.limit_open("ws-1", None, now).unwrap());
        assert!(!db.limit_open("ws-2", Some("m1"), now).unwrap());
        // Closed once the lock ends.
        assert!(
            !db.limit_open("ws-1", Some("m1"), now + Duration::hours(2))
                .unwrap()
        );
        // The stored model is the cleaned one; a lookup is cleaned too.
        limit(
            Some("gemini  4\tcarbon"),
            Some(now + Duration::hours(1)),
            now,
        );
        assert!(db.limit_open("ws-1", Some("gemini 4 carbon"), now).unwrap());
        assert!(
            db.limit_open("ws-1", Some(" gemini 4  carbon "), now)
                .unwrap()
        );
        // No known end: open for an hour.
        limit(None, None, now);
        assert!(
            db.limit_open("ws-1", None, now + Duration::minutes(59))
                .unwrap()
        );
        assert!(
            !db.limit_open("ws-1", None, now + Duration::minutes(61))
                .unwrap()
        );
    }

    #[test]
    fn compaction_keeps_token_types_apart() {
        let db = Database::open_in_memory().unwrap();
        let now = t("2026-12-16T12:00:00Z");
        let old = now - Duration::days(20);
        let s = |tt: &str, used: f64| QuotaSample {
            source: QuotaSource::PerModel,
            bucket: "gemini-4-carbon".into(),
            used_pct: Some(used),
            remaining_fraction: Some(1.0 - used / 100.0),
            remaining_amount: None,
            token_type: Some(tt.into()),
            resets_at: None,
            eligible: true,
        };
        for i in 0..3 {
            let at = old + Duration::minutes(i * 10);
            db.record_quota_samples(
                "a",
                "antigravity",
                None,
                &[s("REQUESTS", 10.0 + i as f64), s("TOKENS", 50.0 + i as f64)],
                at,
            )
            .unwrap();
        }
        let c = db.compact_usage_study(now).unwrap();
        assert_eq!(c.thinned, 4);
        let mut kept: Vec<(Option<String>, Option<f64>)> = rows(&db)
            .into_iter()
            .map(|r| (r.sample.token_type, r.sample.used_pct))
            .collect();
        kept.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            kept,
            [
                (Some("REQUESTS".into()), Some(12.0)),
                (Some("TOKENS".into()), Some(52.0))
            ]
        );
    }

    #[test]
    fn one_accounts_quota_history_is_read_by_its_own_index() {
        let db = Database::open_in_memory().unwrap();
        let t0 = t("2026-12-16T10:00:00Z");
        // Written out of time order too: rows come in id order.
        for (i, mins) in [0, 30, 10, 50, 20, 40].into_iter().enumerate() {
            for (n, id) in ["a", "b", "c"].into_iter().enumerate() {
                let used = (10 * n + i) as f64 + 1.0;
                let at = t0 + Duration::minutes(mins);
                db.record_quota_samples(id, "antigravity", None, &[gemini(used)], at)
                    .unwrap();
            }
        }
        let (from, to) = (t0 + Duration::minutes(10), t0 + Duration::minutes(50));
        let all = db.quota_history(None, from, to).unwrap();
        assert_eq!(all.len(), 12);
        assert!(all.windows(2).all(|w| w[0].id < w[1].id));
        for id in ["a", "b", "c", "none"] {
            let theirs: Vec<_> = all.iter().filter(|r| r.account_id == id).cloned().collect();
            assert_eq!(db.quota_history(Some(id), from, to).unwrap(), theirs);
        }
        let plan: Vec<String> = db
            .with(|c| {
                let sql = format!("EXPLAIN QUERY PLAN {}", quota_history_sql(true));
                let mut st = c.prepare(&sql)?;
                let rows = st.query_map(params![ts_text(from), ts_text(to), "a"], |r| {
                    r.get::<_, String>(3)
                })?;
                rows.collect()
            })
            .unwrap();
        let by_account = "idx_quota_history_account_ts (account_id=? AND ts>? AND ts<?)";
        assert!(plan.iter().any(|d| d.contains(by_account)), "{plan:?}");
    }

    #[test]
    fn hourly_thinning_keeps_the_last_reading_per_series() {
        let db = Database::open_in_memory().unwrap();
        let t0 = t("2026-12-16T10:00:00Z");
        for i in 0..6 {
            db.record_quota_samples(
                "a",
                "antigravity",
                None,
                &[gemini(10.0 + i as f64)],
                t0 + Duration::minutes(i * 10),
            )
            .unwrap();
        }
        let rows = db.quota_history(None, t0, t0 + Duration::hours(2)).unwrap();
        assert_eq!(rows.len(), 6);
        let thin = crate::usage_study::thin_quota_rows(rows, Grain::Hour);
        assert_eq!(thin.len(), 1);
        assert_eq!(thin[0].sample.used_pct, Some(15.0));
    }

    #[test]
    fn an_unused_windows_floating_reset_writes_no_row() {
        let db = Database::open_in_memory().unwrap();
        let t0 = t("2026-12-16T10:00:00Z");
        let unstarted = |at: DateTime<Utc>| {
            QuotaSample::from_bucket(
                &QuotaBucket::new(
                    BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
                    0.0,
                    Some(at + Duration::days(7)),
                ),
                QuotaSource::Summary,
            )
        };
        for m in 0..5 {
            let at = t0 + Duration::minutes(m);
            db.record_quota_samples("a", "antigravity", None, &[unstarted(at)], at)
                .unwrap();
        }
        assert_eq!(rows(&db).len(), 1);
    }

    #[test]
    fn per_model_series_are_told_apart_by_token_type() {
        let db = Database::open_in_memory().unwrap();
        let t0 = t("2026-12-16T10:00:00Z");
        let s = |tt: &str| QuotaSample {
            source: QuotaSource::PerModel,
            bucket: "gemini-4-carbon".into(),
            used_pct: Some(10.0),
            remaining_fraction: Some(0.9),
            remaining_amount: Some(9),
            token_type: Some(tt.into()),
            resets_at: None,
            eligible: true,
        };
        let both = [s("REQUESTS"), s("TOKENS")];
        assert_eq!(
            db.record_quota_samples("a", "antigravity", None, &both, t0)
                .unwrap(),
            2
        );
        assert_eq!(
            db.record_quota_samples("a", "antigravity", None, &both, t0 + Duration::minutes(1))
                .unwrap(),
            0
        );
    }

    #[test]
    fn running_hard_locks_are_each_targets_newest_router_lock_row() {
        let db = Database::open_in_memory().unwrap();
        let now = t("2026-12-19T18:50:00Z");
        let lock = |at: DateTime<Utc>, acct: &str, model: Option<&str>, kind: &str, until| {
            let mut e = NewLedgerEntry::new(at, LedgerKind::Lock, SOURCE_ROUTER, acct);
            e.model = model.map(Into::into);
            e.lock_kind = Some(kind.into());
            e.lock_until = Some(until);
            e.reason = Some(format!("grant:quota_exhausted {acct}"));
            e
        };
        let unlock = |at, acct: &str, until| {
            let mut e = lock(at, acct, None, "hard", until);
            e.kind = LedgerKind::Unlock;
            e
        };
        let before = now - Duration::minutes(30);
        let weekly = t("2026-12-26T00:00:00Z");
        let hour = now + Duration::minutes(28);
        let rows = [
            // Still running: a weekly and a 1h account lock, a model lock.
            lock(before, "acct-weekly", None, "hard", weekly),
            lock(before, "acct-hour", None, "hard", hour),
            lock(before, "acct-model", Some("gemini-4-neon"), "hard", hour),
            // Ran out before the restart.
            lock(
                before,
                "acct-ended",
                None,
                "hard",
                now - Duration::minutes(1),
            ),
            // Released early.
            lock(before, "acct-released", None, "hard", weekly),
            unlock(before + Duration::minutes(5), "acct-released", weekly),
            // Transient locks are never restored.
            lock(before, "acct-busy", None, "transient", hour),
            // A newer row of the same target decides: the hard lock ran out
            // and a transient one followed it.
            lock(
                before - Duration::hours(2),
                "acct-later",
                None,
                "hard",
                weekly,
            ),
            lock(before, "acct-later", None, "transient", hour),
            // Extended: the newest row's end counts.
            lock(before, "acct-extended", None, "hard", hour),
            lock(
                before + Duration::minutes(1),
                "acct-extended",
                None,
                "hard",
                weekly,
            ),
        ];
        for e in &rows {
            db.insert_ledger_entry(e).unwrap();
        }
        // Rows the router did not write, or whose times do not parse.
        let mut other = lock(before, "acct-grant", None, "hard", weekly);
        other.source = SOURCE_GRANT.into();
        db.insert_ledger_entry(&other).unwrap();
        db.with(|c| {
            c.execute(
                "INSERT INTO lease_ledger(ts, kind, source, account_id, lock_kind, lock_until, attributed_at)
                 VALUES ('2026-12-19T18:20:00Z', 'lock', 'router', 'acct-bad-until', 'hard', 'tomorrow', '2026-12-19T18:20:00Z'),
                        ('not a time', 'lock', 'router', 'acct-bad-ts', 'hard', '2026-12-26T00:00:00.000000Z', 'x')",
                [],
            )
        })
        .unwrap();
        let got = db.running_hard_locks(now).unwrap();
        let keys: Vec<(&str, Option<&str>, DateTime<Utc>)> = got
            .iter()
            .map(|l| (l.account_id.as_str(), l.model.as_deref(), l.until))
            .collect();
        assert_eq!(
            keys,
            [
                ("acct-weekly", None, weekly),
                ("acct-hour", None, hour),
                ("acct-model", Some("gemini-4-neon"), hour),
                ("acct-extended", None, weekly),
            ]
        );
        assert_eq!(got[0].rejected_at, before);
        assert_eq!(got[0].reason, "grant:quota_exhausted acct-weekly");
        // Once they have all run out, nothing is left.
        assert!(
            db.running_hard_locks(weekly + Duration::seconds(1))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn team_estimate_ledger_reads_only_pool_seats_and_kinds() {
        let db = Database::open_in_memory().unwrap();
        let now = t("2026-12-21T12:00:00Z");
        let locks_from = now - Duration::days(20);
        let use_from = now - Duration::days(7);
        let to = now + Duration::seconds(1);
        let ins = |e: &NewLedgerEntry| db.insert_ledger_entry(e).unwrap().unwrap();
        let lock = |at: DateTime<Utc>, acct: &str, kind: LedgerKind, source: &str| {
            let mut e = NewLedgerEntry::new(at, kind, source, acct);
            e.lock_kind = Some("hard".into());
            e.lock_until = Some(at + Duration::days(7));
            e
        };
        let fb = |at: DateTime<Utc>, acct: &str| {
            let mut e = NewLedgerEntry::new(at, LedgerKind::Feedback, SOURCE_GRANT, acct);
            e.model = Some("gemini-4-carbon".into());
            e.usage = Some(ReportedUsage {
                input: Some(10),
                requests: Some(1),
                ..ReportedUsage::default()
            });
            e
        };
        let mut want = Vec::new();
        // Kept: the seats' router lock rows back to `locks_from`...
        want.push(ins(&lock(
            locks_from,
            "ws-1",
            LedgerKind::Lock,
            SOURCE_ROUTER,
        )));
        want.push(ins(&lock(
            now - Duration::days(10),
            "ws-2",
            LedgerKind::Unlock,
            SOURCE_ROUTER,
        )));
        // ...and their feedback of the last week, by when it happened or
        // when its tokens count.
        want.push(ins(&fb(use_from, "ws-1")));
        let mut late = fb(use_from + Duration::minutes(2), "ws-2");
        late.interval_start = Some(use_from + Duration::minutes(1));
        want.push(ins(&late));
        // Written before `use_from`, its tokens count after: only its
        // `attributed_at` keeps it.
        let mut ahead = fb(use_from - Duration::seconds(60), "ws-1");
        ahead.interval_start = Some(use_from + Duration::seconds(60));
        want.push(ins(&ahead));
        want.push(ins(&fb(now, "ws-2")));
        // Left out: before the windows, at or after `to`, other kinds,
        // another source's lock rows and other accounts.
        ins(&lock(
            locks_from - Duration::seconds(1),
            "ws-1",
            LedgerKind::Lock,
            SOURCE_ROUTER,
        ));
        ins(&fb(use_from - Duration::seconds(1), "ws-1"));
        ins(&fb(to, "ws-1"));
        ins(&lock(now, "ws-1", LedgerKind::Lock, SOURCE_GRANT));
        ins(&NewLedgerEntry::new(
            now,
            LedgerKind::Lease,
            SOURCE_GRANT,
            "ws-1",
        ));
        ins(&NewLedgerEntry::new(
            now,
            LedgerKind::Limit,
            SOURCE_GRANT,
            "ws-2",
        ));
        ins(&fb(now, "ultra-1"));
        ins(&lock(now, "ultra-1", LedgerKind::Lock, SOURCE_ROUTER));

        // Duplicate ids read once; rows come in id order.
        let got = db
            .team_estimate_ledger(&["ws-2", "ws-1", "ws-2"], locks_from, use_from, to)
            .unwrap();
        let ids: Vec<i64> = got.iter().map(|r| r.id).collect();
        assert_eq!(ids, want);
        assert_eq!(got[3].entry.interval_start, late.interval_start);
        assert!(
            db.team_estimate_ledger(&[], locks_from, use_from, to)
                .unwrap()
                .is_empty()
        );
        // Same rows as the full read, filtered the way the estimates did.
        let seats = ["ws-1", "ws-2"];
        let full: Vec<i64> = db
            .ledger_entries(None, locks_from, to)
            .unwrap()
            .into_iter()
            .filter(|r| {
                let e = &r.entry;
                seats.contains(&e.account_id.as_str())
                    && ((matches!(e.kind, LedgerKind::Lock | LedgerKind::Unlock)
                        && e.source == SOURCE_ROUTER)
                        || (e.kind == LedgerKind::Feedback
                            && (e.ts >= use_from || e.attributed_at() >= use_from)))
            })
            .map(|r| r.id)
            .collect();
        assert_eq!(full, want);

        // Each account is a range of the (account, ts) index.
        let plan: Vec<String> = db
            .with(|c| {
                let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {}", team_ledger_sql()))?;
                let rows = st.query_map(
                    params![
                        "ws-1",
                        ts_text(locks_from),
                        ts_text(use_from),
                        ts_text(to),
                        SOURCE_ROUTER
                    ],
                    |r| r.get::<_, String>(3),
                )?;
                rows.collect()
            })
            .unwrap();
        assert!(
            plan.iter()
                .any(|d| d.contains("idx_lease_ledger_account_ts")),
            "{plan:?}"
        );
    }
}
