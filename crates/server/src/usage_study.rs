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
//! now, `from` to a day before `to`; at most 62 days). See
//! [`pill_router_core::usage_study`] for what the rows mean.

use axum::extract::{Path, Query, State};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};

use pill_router_core::config::validate_resource_id;
use pill_router_core::usage::UsageRollup;
use pill_router_core::usage_study::{
    Grain, MAX_HISTORY_SLOTS, build_study_summary, build_usage_history, parse_range,
};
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

fn invalid(msg: impl Into<String>) -> Response {
    err(ControlError::Invalid(msg.into()))
}

fn internal(e: impl std::fmt::Display) -> Response {
    err(ControlError::Internal(format!("usage study: {e}")))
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
        let quota = db.quota_history(Some(&id), from, to)?;
        let ledger = db.ledger_entries(Some(&id), from, to)?;
        let rollups: Vec<UsageRollup> = db.usage_since(from)?;
        Ok::<_, pill_router_core::CoreError>(build_usage_history(
            &id, from, to, grain, &quota, &ledger, &rollups,
        ))
    })
    .await;
    match built {
        Ok(Ok(h)) => ok(serde_json::to_value(h).unwrap_or(Value::Null)),
        Ok(Err(e)) => err(ControlError::from(e)),
        Err(e) => internal(e),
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
        let quota = db.quota_history(None, from, to)?;
        let ledger = db.ledger_entries(None, from, to)?;
        let rollups: Vec<UsageRollup> = db.usage_since(from)?;
        Ok::<_, pill_router_core::CoreError>(build_study_summary(
            from, to, &quota, &ledger, &rollups,
        ))
    })
    .await;
    match built {
        Ok(Ok(v)) => ok(serde_json::to_value(v).unwrap_or_else(|_| json!({}))),
        Ok(Err(e)) => err(ControlError::from(e)),
        Err(e) => internal(e),
    }
}
