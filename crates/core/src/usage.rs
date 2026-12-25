//! Internal per-model burn ledger, cache-hit telemetry and error provenance.

use chrono::{DateTime, Duration, DurationRound, Utc};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::caller::{ClientFamily, ErrorCaller};
use crate::error::CoreResult;
use crate::events::{
    ActivityEventKind, ActivitySeverity, NewActivityEvent, SpillThrottle, summary_paid_api_spill,
};
use crate::routing::SessionKeySource;
use crate::storage::Database;

pub fn floor_hour(t: DateTime<Utc>) -> DateTime<Utc> {
    t.duration_trunc(Duration::hours(1)).unwrap_or(t)
}

/// `cache_read / (input + cache_read + cache_write)`; 0 when there is no input.
pub fn cache_hit_rate(input: u64, cache_read: u64, cache_write: u64) -> f64 {
    let denom = input + cache_read + cache_write;
    if denom == 0 {
        0.0
    } else {
        cache_read as f64 / denom as f64
    }
}

/// Most tokens one count of one request may be, far above any real one. A
/// larger count is the upstream's mistake, and could overflow the sums made
/// of it: it is read as 0, never a guess.
pub const MAX_TOKEN_COUNT: u64 = 1_000_000_000;

/// What one token count of one request is worth keeping, and pricing: itself,
/// or 0 above [`MAX_TOKEN_COUNT`]. Not for sums over several requests (hourly
/// rows, grant reports), which can truly pass the limit.
pub const fn plausible_count(n: u64) -> u64 {
    if n <= MAX_TOKEN_COUNT { n } else { 0 }
}

/// One completed request's exact usage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UsageRecord {
    pub ts: DateTime<Utc>,
    pub model: String,
    /// `acct:<id>` or `api:<id>`.
    pub target: String,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Value at list API prices (subscription value harvested).
    pub api_equiv_usd: f64,
    /// Money actually paid to a custom API provider.
    pub actual_api_usd: f64,
    /// Estimated quota bucket movement attributed to this request.
    pub bucket_delta_pct: f64,
}

impl UsageRecord {
    pub fn hour(&self) -> DateTime<Utc> {
        floor_hour(self.ts)
    }

    /// The record with each token count held to [`plausible_count`].
    fn with_plausible_counts(&self) -> Self {
        Self {
            input_tokens: plausible_count(self.input_tokens),
            output_tokens: plausible_count(self.output_tokens),
            reasoning_tokens: plausible_count(self.reasoning_tokens),
            cache_read_tokens: plausible_count(self.cache_read_tokens),
            cache_write_tokens: plausible_count(self.cache_write_tokens),
            ..self.clone()
        }
    }

    /// The names of the token counts [`Self::with_plausible_counts`] drops.
    fn implausible_counts(&self) -> Vec<&'static str> {
        [
            ("input", self.input_tokens),
            ("output", self.output_tokens),
            ("reasoning", self.reasoning_tokens),
            ("cache_read", self.cache_read_tokens),
            ("cache_write", self.cache_write_tokens),
        ]
        .into_iter()
        .filter(|(_, n)| plausible_count(*n) != *n)
        .map(|(name, _)| name)
        .collect()
    }
}

/// An hourly rollup row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UsageRollup {
    pub hour: DateTime<Utc>,
    pub model: String,
    pub target: String,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub api_equiv_usd: f64,
    pub actual_api_usd: f64,
    pub bucket_delta_pct: f64,
}

/// Aggregated counters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UsageTotals {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub api_equiv_usd: f64,
    pub actual_api_usd: f64,
}

impl UsageTotals {
    pub fn add_record(&mut self, r: &UsageRecord) {
        self.requests += r.requests;
        self.input_tokens += r.input_tokens;
        self.output_tokens += r.output_tokens;
        self.reasoning_tokens += r.reasoning_tokens;
        self.cache_read_tokens += r.cache_read_tokens;
        self.cache_write_tokens += r.cache_write_tokens;
        self.api_equiv_usd += r.api_equiv_usd;
        self.actual_api_usd += r.actual_api_usd;
    }

    pub fn add_rollup(&mut self, r: &UsageRollup) {
        self.requests += r.requests;
        self.input_tokens += r.input_tokens;
        self.output_tokens += r.output_tokens;
        self.reasoning_tokens += r.reasoning_tokens;
        self.cache_read_tokens += r.cache_read_tokens;
        self.cache_write_tokens += r.cache_write_tokens;
        self.api_equiv_usd += r.api_equiv_usd;
        self.actual_api_usd += r.actual_api_usd;
    }

    pub fn cache_hit_rate(&self) -> f64 {
        cache_hit_rate(
            self.input_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
        )
    }
}

/// Live in-memory metrics since process start.
#[derive(Debug, Default)]
pub struct LiveMetrics {
    overall: RwLock<UsageTotals>,
    by_model: RwLock<BTreeMap<String, UsageTotals>>,
    by_target: RwLock<BTreeMap<String, UsageTotals>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MetricsSnapshot {
    pub overall: UsageTotals,
    pub overall_cache_hit_rate: f64,
    pub by_model: BTreeMap<String, UsageTotals>,
    pub by_target: BTreeMap<String, UsageTotals>,
}

impl LiveMetrics {
    pub fn record(&self, r: &UsageRecord) {
        self.overall.write().add_record(r);
        self.by_model
            .write()
            .entry(r.model.clone())
            .or_default()
            .add_record(r);
        self.by_target
            .write()
            .entry(r.target.clone())
            .or_default()
            .add_record(r);
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let overall = self.overall.read().clone();
        MetricsSnapshot {
            overall_cache_hit_rate: overall.cache_hit_rate(),
            overall,
            by_model: self.by_model.read().clone(),
            by_target: self.by_target.read().clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorProvenance {
    /// The upstream provider returned the failure.
    Upstream,
    /// pill-router itself failed (routing, config, parsing, network before upstream).
    Local,
}

impl ErrorProvenance {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Upstream => "upstream",
            Self::Local => "local",
        }
    }
    pub fn parse(s: &str) -> Self {
        if s == "upstream" {
            Self::Upstream
        } else {
            Self::Local
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorEvent {
    pub ts: DateTime<Utc>,
    pub provenance: ErrorProvenance,
    pub model: Option<String>,
    pub target: Option<String>,
    pub status: Option<u16>,
    pub kind: String,
    pub message: String,
    /// The failed request's client family (schema v9): `unknown` with no
    /// request in scope; `None` on rows written before v9.
    #[serde(default)]
    pub client: Option<ClientFamily>,
    /// Where the failed request's session key came from; `None` with no
    /// session key, no request, or before v9. Never the key itself.
    #[serde(default)]
    pub session_source: Option<SessionKeySource>,
}

impl ErrorEvent {
    /// Set the caller columns from `c`.
    pub fn with_caller(mut self, c: ErrorCaller) -> Self {
        self.client = Some(c.client);
        self.session_source = c.session_source;
        self
    }
}

/// Longest window, in hours, of the error rollup.
pub const ERROR_ROLLUP_MAX_HOURS: u32 = 168;

/// Most groups one error rollup returns (`model` is client-chosen text, so
/// the window alone does not bound it).
pub const ERROR_ROLLUP_MAX_ROWS: usize = 2000;

/// Failures of one `{client, model, kind}` in one UTC hour.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorRollupRow {
    /// Start of the UTC hour.
    pub hour: DateTime<Utc>,
    /// `None`: rows written before schema v9.
    pub client: Option<ClientFamily>,
    pub model: Option<String>,
    pub kind: String,
    pub count: u64,
}

/// Hourly failure counts, newest hour first, busiest group first within it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorRollup {
    pub hours: u32,
    /// Start of the oldest hour counted in full: the window's start, or,
    /// when `truncated`, the hour after the one the cut fell in (that
    /// hour's rows, if any, are its busiest groups only; the next hour when
    /// even the current one was cut).
    pub since: DateTime<Utc>,
    pub rows: Vec<ErrorRollupRow>,
    /// More than [`ERROR_ROLLUP_MAX_ROWS`] groups: the oldest hours were cut
    /// (see `since`).
    pub truncated: bool,
}

/// Writes usage to SQLite rollups and live metrics together, and records
/// activity events.
#[derive(Clone)]
pub struct UsageLedger {
    db: Database,
    live: std::sync::Arc<LiveMetrics>,
    spill: std::sync::Arc<SpillThrottle>,
}

impl UsageLedger {
    pub fn new(db: Database) -> Self {
        Self {
            db,
            live: std::sync::Arc::new(LiveMetrics::default()),
            spill: std::sync::Arc::new(SpillThrottle::new()),
        }
    }

    /// Record an activity event (scrubbed on write). Never fails the caller:
    /// a storage error is logged and the event dropped.
    pub fn record_activity_event(&self, ev: NewActivityEvent) -> Option<i64> {
        crate::events::record(&self.db, ev)
    }

    /// A request for `model` went to paid API `provider_id` because no
    /// subscription account could serve it. Reported once per spell (see
    /// [`SpillThrottle`]); returns whether an event was recorded.
    pub fn record_paid_api_spill(
        &self,
        provider_id: &str,
        provider_label: &str,
        model: &str,
        now: DateTime<Utc>,
    ) -> bool {
        if !self.spill.observe(provider_id, model, now) {
            return false;
        }
        let label = if provider_label.trim().is_empty() {
            provider_id
        } else {
            provider_label
        };
        self.record_activity_event(
            NewActivityEvent::new(
                ActivityEventKind::PaidApiSpill,
                ActivitySeverity::Warn,
                summary_paid_api_spill(model, label),
            )
            .at(now)
            .model(model)
            .target(crate::routing::api_key(provider_id))
            .detail(serde_json::json!({ "api_provider": provider_id })),
        )
        .is_some()
    }

    /// Adds `r` to both. Token counts come from upstream replies, so each is
    /// held to [`plausible_count`] here, with one warning when any is dropped:
    /// spend caps do not see its cost. Requests and money are kept as sent, so
    /// the caller prices plausible counts only.
    pub fn record(&self, r: &UsageRecord) -> CoreResult<()> {
        let dropped = r.implausible_counts();
        if !dropped.is_empty() {
            tracing::warn!(
                target = %r.target,
                model = %r.model,
                dropped = %dropped.join(","),
                "implausible token counts in a reply: recorded as 0 and not priced"
            );
        }
        let r = r.with_plausible_counts();
        self.live.record(&r);
        self.db.record_usage(&r)
    }

    pub fn record_error(&self, e: &ErrorEvent) -> CoreResult<()> {
        self.db.record_error(e)
    }

    /// [`Database::record_errors_by`].
    pub fn record_errors_by(
        &self,
        events: &[ErrorEvent],
        until: std::time::Instant,
    ) -> CoreResult<()> {
        self.db.record_errors_by(events, until)
    }

    pub fn live(&self) -> &LiveMetrics {
        &self.live
    }

    pub fn db(&self) -> &Database {
        &self.db
    }

    /// Totals per model since `since`, from the persisted rollups.
    pub fn per_model_since(
        &self,
        since: DateTime<Utc>,
    ) -> CoreResult<BTreeMap<String, UsageTotals>> {
        let mut out: BTreeMap<String, UsageTotals> = BTreeMap::new();
        for r in self.db.usage_since(since)? {
            out.entry(r.model.clone()).or_default().add_rollup(&r);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_rate_formula() {
        assert_eq!(cache_hit_rate(0, 0, 0), 0.0);
        assert!((cache_hit_rate(100, 870, 30) - 0.87).abs() < 1e-9);
    }

    #[test]
    fn ledger_records_live_and_persisted() {
        let ledger = UsageLedger::new(Database::open_in_memory().unwrap());
        let r = UsageRecord {
            ts: Utc::now(),
            model: "m".into(),
            target: "acct:a".into(),
            requests: 1,
            input_tokens: 10,
            cache_read_tokens: 90,
            ..Default::default()
        };
        ledger.record(&r).unwrap();
        let snap = ledger.live().snapshot();
        assert!((snap.overall_cache_hit_rate - 0.9).abs() < 1e-9);
        let per = ledger
            .per_model_since(Utc::now() - Duration::hours(2))
            .unwrap();
        assert_eq!(per["m"].requests, 1);
    }

    /// A count over the limit is 0 in the row and in the live metrics; the
    /// other counts, the request and its money are kept.
    #[test]
    fn a_token_count_over_the_limit_is_recorded_as_zero() {
        let too_many = [u64::MAX, i64::MAX as u64 + 1, MAX_TOKEN_COUNT + 1];
        for field in 0..5 {
            for bad in too_many {
                let what = format!("field {field}: {bad}");
                let mut sent = [1, 2, 3, 4, 5].map(|n| MAX_TOKEN_COUNT - 5 + n);
                let mut want = sent;
                (sent[field], want[field]) = (bad, 0);
                let ledger = UsageLedger::new(Database::open_in_memory().unwrap());
                let ts = Utc::now();
                ledger
                    .record(&UsageRecord {
                        ts,
                        model: "m".into(),
                        target: "api:a".into(),
                        requests: 1,
                        input_tokens: sent[0],
                        output_tokens: sent[1],
                        reasoning_tokens: sent[2],
                        cache_read_tokens: sent[3],
                        cache_write_tokens: sent[4],
                        api_equiv_usd: 3.0,
                        actual_api_usd: 2.0,
                        bucket_delta_pct: 1.0,
                    })
                    .unwrap();
                let rows = ledger.db().usage_since(ts).unwrap();
                assert_eq!(rows.len(), 1, "{what}");
                assert_eq!(rows[0].bucket_delta_pct, 1.0, "{what}");
                let mut stored = UsageTotals::default();
                stored.add_rollup(&rows[0]);
                let live = ledger.live();
                for (name, t) in [
                    ("row", &stored),
                    ("overall", &*live.overall.read()),
                    ("model", &live.by_model.read()["m"]),
                    ("target", &live.by_target.read()["api:a"]),
                ] {
                    let got = [
                        t.input_tokens,
                        t.output_tokens,
                        t.reasoning_tokens,
                        t.cache_read_tokens,
                        t.cache_write_tokens,
                    ];
                    assert_eq!(got, want, "{what}, {name}");
                    assert_eq!(t.requests, 1, "{what}, {name}");
                    assert_eq!((t.api_equiv_usd, t.actual_api_usd), (3.0, 2.0), "{what}");
                }
            }
        }
    }

    /// Two counts that fit a database integer but whose sum does not leave
    /// the hour's row readable.
    #[test]
    fn huge_token_counts_in_one_hour_leave_the_row_readable() {
        let ledger = UsageLedger::new(Database::open_in_memory().unwrap());
        let ts = Utc::now();
        let r = UsageRecord {
            ts,
            model: "m".into(),
            target: "api:a".into(),
            requests: 1,
            input_tokens: 9_000_000_000_000_000_000,
            output_tokens: 7,
            ..Default::default()
        };
        ledger.record(&r).unwrap();
        ledger.record(&r).unwrap();
        let since = ledger.db().usage_since(ts);
        let between = ledger.db().usage_between(ts, ts + Duration::hours(1));
        for (what, rows) in [("since", since), ("between", between)] {
            let rows = rows.unwrap_or_else(|e| panic!("usage_{what}: {e}"));
            assert_eq!(rows.len(), 1, "{what}");
            let r = &rows[0];
            assert_eq!((r.requests, r.input_tokens, r.output_tokens), (2, 0, 14));
        }
    }

    #[test]
    fn paid_api_spill_is_recorded_once_per_spell() {
        let ledger = UsageLedger::new(Database::open_in_memory().unwrap());
        let t0 = Utc::now();
        assert!(ledger.record_paid_api_spill("mock", "Mock", "m", t0));
        assert!(!ledger.record_paid_api_spill("mock", "Mock", "m", t0 + Duration::seconds(30)));
        assert!(ledger.record_paid_api_spill("mock", "", "other", t0 + Duration::seconds(30)));
        let page = ledger
            .db()
            .query_activity_events(&crate::events::ActivityQuery::default())
            .unwrap();
        assert_eq!(page.events.len(), 2);
        let e = &page.events[1];
        assert_eq!(e.kind, ActivityEventKind::PaidApiSpill);
        assert_eq!(e.severity, ActivitySeverity::Warn);
        assert_eq!(e.target.as_deref(), Some("api:mock"));
        assert_eq!(e.model.as_deref(), Some("m"));
        assert!(e.summary.contains("Mock"), "{}", e.summary);
        // A blank label falls back to the provider id.
        assert!(page.events[0].summary.contains("mock"));
        // Clones share the throttle.
        let clone = ledger.clone();
        assert!(!clone.record_paid_api_spill("mock", "Mock", "m", t0 + Duration::seconds(60)));
    }
}
