//! Usage study read API (admin only, read only).
//!
//! - `GET /api/accounts/{id}/usage-history?from&to&grain=5m|1h`: one
//!   account's quota series, grant leases, feedback, limit / lock events and
//!   token usage per time slot.
//! - `GET /api/usage-study/summary?from&to`: a per-account daily rollup:
//!   tokens by type, requests, leases, limit events, each limit episode's
//!   time to recovery, the time from a recovery to the next first limit, and
//!   the hourly remaining-fraction trajectory of every window.
//!
//! `from` / `to` are RFC 3339 times or unix milliseconds (`to` defaults to
//! now, `from` to a day before `to`; at most 62 days, within the years 1970
//! to 9999). Rows are read a day at a time ([`read_chunked`]), so a long range
//! never holds the single database connection for long. See
//! [`pill_router_core::usage_study`] for what the rows mean.

use axum::extract::{Path, Query, State};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};

use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;

use pill_router_core::config::validate_resource_id;
use pill_router_core::usage::UsageRollup;
use pill_router_core::usage_study::{
    Grain, LedgerRow, MAX_HISTORY_SLOTS, QuotaHistoryRow, build_study_summary, build_usage_history,
    ledger_read_window, parse_range, thin_quota_rows,
};
use pill_router_core::{CoreResult, Database};
use pill_router_mcp::ControlError;

use crate::admin::{AdminState, err, ok};

#[derive(Debug, Default, Deserialize)]
pub struct HistoryQ {
    from: Option<String>,
    to: Option<String>,
    grain: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct SummaryQ {
    from: Option<String>,
    to: Option<String>,
}

/// Rows of `[from, to)` (of one account, or all), read a day at a time so
/// the single database connection is never held for a long read; quota rows
/// are thinned to `grain` as they come (the last reading per series per
/// slot), so a long range stays small in memory.
///
/// Ledger rows are read over `ledger_span` (at least `[from, to)`; the
/// summary passes [`ledger_read_window`] so limit episodes are seen whole).
fn read_chunked(
    db: &Database,
    account: Option<&str>,
    (from, to): (DateTime<Utc>, DateTime<Utc>),
    ledger_span: (DateTime<Utc>, DateTime<Utc>),
    grain: Grain,
) -> CoreResult<(Vec<QuotaHistoryRow>, Vec<LedgerRow>, Vec<UsageRollup>)> {
    let mut quota: Vec<QuotaHistoryRow> = Vec::new();
    let mut ledger: BTreeMap<i64, LedgerRow> = BTreeMap::new();
    let mut rollups: BTreeMap<(DateTime<Utc>, String, String), UsageRollup> = BTreeMap::new();
    let target = account.map(|a| format!("acct:{a}"));
    for (start, end) in day_chunks(from, to) {
        quota.extend(thin_quota_rows(
            db.quota_history(account, start, end)?,
            grain,
        ));
        for r in db.usage_between(start, end)? {
            if target.as_ref().is_none_or(|t| *t == r.target) {
                rollups.insert((r.hour, r.model.clone(), r.target.clone()), r);
            }
        }
    }
    let (lo, hi) = (ledger_span.0.min(from), ledger_span.1.max(to));
    for (start, end) in day_chunks(lo, hi) {
        // A row is read again when it happened in one chunk and counts in
        // another: kept once.
        for r in db.ledger_entries(account, start, end)? {
            ledger.insert(r.id, r);
        }
    }
    Ok((
        quota,
        ledger.into_values().collect(),
        rollups.into_values().collect(),
    ))
}

/// `[from, to)` cut into consecutive spans of at most a day.
fn day_chunks(from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let mut out = Vec::new();
    let mut start = from;
    while start < to {
        let end = (start + Duration::days(1)).min(to);
        out.push((start, end));
        start = end;
    }
    out
}

fn invalid(msg: impl Into<String>) -> Response {
    err(ControlError::Invalid(msg.into()))
}

/// A read task that did not finish (it panicked or was cancelled). The log
/// and the caller get a fixed message each: the [`tokio::task::JoinError`] can
/// quote the panic's text.
fn task_failed(_: tokio::task::JoinError) -> ControlError {
    tracing::error!("usage study read failed: it ended unexpectedly");
    ControlError::Internal("usage study read failed".into())
}

pub async fn usage_history(
    State(s): State<AdminState>,
    Path(id): Path<String>,
    Query(q): Query<HistoryQ>,
) -> Response {
    if validate_resource_id("account", &id).is_err() {
        return invalid("unknown account id");
    }
    let grain = match q.grain.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
        None => Grain::FiveMinutes,
        Some(g) => match Grain::parse(g) {
            Some(g) => g,
            None => return invalid("`grain` must be `5m` or `1h`"),
        },
    };
    let now = s.control.clock.now();
    let (from, to) = match parse_range(q.from.as_deref(), q.to.as_deref(), now) {
        Ok(r) => r,
        Err(m) => return invalid(m),
    };
    if (to - from).num_seconds() / grain.secs() > MAX_HISTORY_SLOTS {
        return invalid(format!(
            "too many {} slots: narrow the range or use `grain=1h`",
            if grain == Grain::Hour { "1h" } else { "5m" }
        ));
    }
    let db = s.control.db.clone();
    let built = tokio::task::spawn_blocking(move || {
        let (quota, ledger, rollups) = read_chunked(&db, Some(&id), (from, to), (from, to), grain)?;
        Ok::<_, pill_router_core::CoreError>(build_usage_history(
            &id, from, to, grain, &quota, &ledger, &rollups,
        ))
    })
    .await;
    match built {
        Ok(Ok(h)) => ok(serde_json::to_value(h).unwrap_or(Value::Null)),
        Ok(Err(e)) => err(ControlError::from(e)),
        Err(e) => err(task_failed(e)),
    }
}

pub async fn study_summary(State(s): State<AdminState>, Query(q): Query<SummaryQ>) -> Response {
    let now = s.control.clock.now();
    let (from, to) = match parse_range(q.from.as_deref(), q.to.as_deref(), now) {
        Ok(r) => r,
        Err(m) => return invalid(m),
    };
    let db = s.control.db.clone();
    let built = tokio::task::spawn_blocking(move || {
        let span = ledger_read_window(from, to, now);
        let (quota, ledger, rollups) = read_chunked(&db, None, (from, to), span, Grain::Hour)?;
        Ok::<_, pill_router_core::CoreError>(build_study_summary(
            from, to, &quota, &ledger, &rollups,
        ))
    })
    .await;
    match built {
        Ok(Ok(v)) => ok(serde_json::to_value(v).unwrap_or_else(|_| json!({}))),
        Ok(Err(e)) => err(ControlError::from(e)),
        Err(e) => err(task_failed(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_log::{PANIC_TEXT, TestLog};

    #[tokio::test]
    async fn a_panicked_read_answers_a_fixed_message() {
        let log = TestLog::listen();
        let read = tokio::task::spawn_blocking(|| -> CoreResult<()> { panic!("{PANIC_TEXT}") });
        let Err(e) = read.await else {
            panic!("a panicked read is an error");
        };
        let e = task_failed(e);
        assert!(
            matches!(&e, ControlError::Internal(m) if m == "usage study read failed"),
            "{e:?}"
        );
        assert_eq!(log.lines("usage study read failed").len(), 1);
        assert_eq!(log.lines("hunter2"), [""; 0]);
    }
}
