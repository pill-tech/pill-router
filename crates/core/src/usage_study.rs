//! Usage study ledger: quota history, grant leases and limit events.
//!
//! Two append-only SQLite tables (schema version 7) record what an account's
//! quota did over time and how its grant leases fared, so 5-hour and weekly
//! limits can be measured instead of guessed:
//!
//! - `quota_history`: one row per account, per poll, per window
//!   ([`QuotaSample`]), written only when a value changed or as an hourly
//!   heartbeat ([`QUOTA_HISTORY_HEARTBEAT_SECS`]).
//! - `lease_ledger`: one row per grant lease, feedback report, limit event
//!   and lock install / release ([`NewLedgerEntry`]).
//!
//! Rows carry account ids only. Free text (`reason`, `message`, lock
//! reasons) is scrubbed of credential-shaped values, email addresses, Cloud
//! Code project ids and URL query strings, then cut to [`LEDGER_TEXT_MAX`]
//! characters ([`sanitize_text`]). A lease is named by a one-way digest of
//! its access token ([`lease_id`]), never the token.
//!
//! Rows age out after [`USAGE_STUDY_RETENTION_DAYS`]; quota rows older than
//! [`QUOTA_HISTORY_COMPACT_AFTER_DAYS`] are thinned to the last reading per
//! window per hour, and both tables are capped in rows
//! (`Database::compact_usage_study`).
//!
//! The read side ([`build_usage_history`], [`build_study_summary`]) is pure:
//! it takes rows and returns the admin API's JSON shapes.

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

use crate::clock::SharedClock;
use crate::quota::QuotaBucket;
use crate::routing::{LockChange, LockKind, LockObserver};
use crate::secret::scrub_str;
use crate::storage::Database;
use crate::usage::UsageRollup;

/// Rows older than this are deleted.
pub const USAGE_STUDY_RETENTION_DAYS: i64 = 60;
/// Quota rows older than this keep only the last reading per window per hour.
pub const QUOTA_HISTORY_COMPACT_AFTER_DAYS: i64 = 14;
/// An unchanged window is written again once its last row is this old.
pub const QUOTA_HISTORY_HEARTBEAT_SECS: i64 = 3600;
/// Most `quota_history` rows kept (oldest deleted first).
pub const QUOTA_HISTORY_MAX_ROWS: usize = 1_500_000;
/// Most `lease_ledger` rows kept (oldest deleted first).
pub const LEASE_LEDGER_MAX_ROWS: usize = 750_000;
/// Longest free-text value kept (characters).
pub const LEDGER_TEXT_MAX: usize = 300;
/// Longest short field kept (model, node, token type, reset fields).
pub const LEDGER_FIELD_MAX: usize = 128;
/// Most per-model windows one poll records.
pub const MAX_SAMPLES_PER_POLL: usize = 64;
/// Longest range the read API accepts.
pub const MAX_RANGE_DAYS: i64 = 62;
/// Most time slots one history answer holds per series.
pub const MAX_HISTORY_SLOTS: i64 = 10_000;

/// Where a quota reading came from.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum QuotaSource {
    /// The provider's quota windows as the poller read them.
    #[default]
    Summary,
    /// One model's own window (Cloud Code `retrieveUserQuota`).
    PerModel,
    /// Windows a harness probe reported.
    Probe,
}

impl QuotaSource {
    pub const fn as_str(&self) -> &'static str {
        match self {
            QuotaSource::Summary => "summary",
            QuotaSource::PerModel => "per_model",
            QuotaSource::Probe => "probe",
        }
    }
}

/// One quota window reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct QuotaSample {
    pub source: QuotaSource,
    /// Bucket key (`family_five_hour:gemini`) or, for `per_model`, the model id.
    pub bucket: String,
    /// 0..=100.
    pub used_pct: Option<f64>,
    /// 0..=1, as the provider reported it (else derived from `used_pct`).
    pub remaining_fraction: Option<f64>,
    /// Absolute remaining amount, when the provider gives one.
    pub remaining_amount: Option<i64>,
    /// What `remaining_amount` counts (`REQUESTS`, ...), when given.
    pub token_type: Option<String>,
    pub resets_at: Option<DateTime<Utc>>,
    pub eligible: bool,
}

impl QuotaSample {
    /// A reading of a normalized quota bucket.
    pub fn from_bucket(b: &QuotaBucket, source: QuotaSource) -> Self {
        let used = b.used_pct.clamp(0.0, 100.0);
        Self {
            source,
            bucket: b.key.to_string(),
            used_pct: Some(used),
            remaining_fraction: Some((100.0 - used) / 100.0),
            remaining_amount: None,
            token_type: None,
            resets_at: b.resets_at,
            eligible: b.eligible,
        }
    }

    /// Whether `self` reads the same as `prior` (floats to 1e-6, resets to
    /// the second).
    pub fn same_reading(&self, prior: &QuotaSample) -> bool {
        let f = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (Some(a), Some(b)) => (a - b).abs() < 1e-6,
            (None, None) => true,
            _ => false,
        };
        f(self.used_pct, prior.used_pct)
            && f(self.remaining_fraction, prior.remaining_fraction)
            && self.remaining_amount == prior.remaining_amount
            && self.token_type == prior.token_type
            && self.resets_at.map(|t| t.timestamp()) == prior.resets_at.map(|t| t.timestamp())
            && self.eligible == prior.eligible
    }
}

/// A stored quota reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaHistoryRow {
    pub id: i64,
    pub ts: DateTime<Utc>,
    pub account_id: String,
    pub provider: String,
    pub plan_tier: Option<String>,
    #[serde(flatten)]
    pub sample: QuotaSample,
    /// Written only because the last row was an hour old.
    pub heartbeat: bool,
}

/// What a `lease_ledger` row records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerKind {
    Lease,
    Feedback,
    Limit,
    Lock,
    Unlock,
}

impl LedgerKind {
    pub const fn as_str(&self) -> &'static str {
        match self {
            LedgerKind::Lease => "lease",
            LedgerKind::Feedback => "feedback",
            LedgerKind::Limit => "limit",
            LedgerKind::Lock => "lock",
            LedgerKind::Unlock => "unlock",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "lease" => LedgerKind::Lease,
            "feedback" => LedgerKind::Feedback,
            "limit" => LedgerKind::Limit,
            "lock" => LedgerKind::Lock,
            "unlock" => LedgerKind::Unlock,
            _ => return None,
        })
    }
}

/// Who wrote a `lease_ledger` row.
pub const SOURCE_GRANT: &str = "grant";
pub const SOURCE_DATA_PLANE: &str = "data_plane";
pub const SOURCE_ROUTER: &str = "router";

/// Token usage a lessee reported (the grant feedback `usage` object).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TokenCounts {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub requests: u64,
}

impl TokenCounts {
    pub fn add(&mut self, o: &TokenCounts) {
        self.input = self.input.saturating_add(o.input);
        self.output = self.output.saturating_add(o.output);
        self.cache_read = self.cache_read.saturating_add(o.cache_read);
        self.cache_write = self.cache_write.saturating_add(o.cache_write);
        self.requests = self.requests.saturating_add(o.requests);
    }

    pub fn is_zero(&self) -> bool {
        *self == TokenCounts::default()
    }

    fn from_rollup(r: &UsageRollup) -> Self {
        Self {
            input: r.input_tokens,
            output: r.output_tokens,
            cache_read: r.cache_read_tokens,
            cache_write: r.cache_write_tokens,
            requests: r.requests,
        }
    }
}

/// A reported usage: each field is `None` when the report left it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReportedUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub requests: Option<u64>,
}

impl ReportedUsage {
    pub fn counts(&self) -> TokenCounts {
        TokenCounts {
            input: self.input.unwrap_or(0),
            output: self.output.unwrap_or(0),
            cache_read: self.cache_read.unwrap_or(0),
            cache_write: self.cache_write.unwrap_or(0),
            requests: self.requests.unwrap_or(0),
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == ReportedUsage::default()
    }
}

/// One `lease_ledger` row to write. Text fields are sanitized on insert.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewLedgerEntry {
    pub ts: DateTime<Utc>,
    pub kind: LedgerKind,
    /// [`SOURCE_GRANT`], [`SOURCE_DATA_PLANE`] or [`SOURCE_ROUTER`].
    pub source: String,
    pub account_id: String,
    pub lease_id: Option<String>,
    pub model: Option<String>,
    /// A digest of the caller's session ([`session_digest`]).
    pub session: Option<String>,
    pub node: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub outcome: Option<String>,
    pub retry_after_secs: Option<u64>,
    pub reason: Option<String>,
    pub quota_reset_delay: Option<String>,
    pub quota_reset_timestamp: Option<String>,
    pub message: Option<String>,
    pub lock_kind: Option<String>,
    pub lock_until: Option<DateTime<Utc>>,
    pub usage: Option<ReportedUsage>,
    pub interval_start: Option<DateTime<Utc>>,
    pub interval_end: Option<DateTime<Utc>>,
}

impl NewLedgerEntry {
    pub fn new(
        ts: DateTime<Utc>,
        kind: LedgerKind,
        source: &str,
        account_id: impl Into<String>,
    ) -> Self {
        Self {
            ts,
            kind,
            source: source.to_string(),
            account_id: account_id.into(),
            lease_id: None,
            model: None,
            session: None,
            node: None,
            expires_at: None,
            outcome: None,
            retry_after_secs: None,
            reason: None,
            quota_reset_delay: None,
            quota_reset_timestamp: None,
            message: None,
            lock_kind: None,
            lock_until: None,
            usage: None,
            interval_start: None,
            interval_end: None,
        }
    }
}

/// A stored `lease_ledger` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedgerRow {
    pub id: i64,
    #[serde(flatten)]
    pub entry: NewLedgerEntry,
}

/// A one-way, non-secret name for the lease of `access_token`: the first 24
/// hex digits of a domain-separated SHA-256. The same token always gives the
/// same id (so feedback after a restart still finds its lease); the token
/// cannot be recovered from it.
pub fn lease_id(access_token: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"pill-router/lease\0");
    h.update(access_token.as_bytes());
    hex::encode(h.finalize())[..24].to_string()
}

/// A one-way digest of a caller's session name (16 hex digits).
pub fn session_digest(session: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"pill-router/session\0");
    h.update(session.as_bytes());
    hex::encode(h.finalize())[..16].to_string()
}

/// Cut `s` to at most `max` characters.
pub fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Free text as the ledger keeps it: credential-shaped values, email
/// addresses, Cloud Code project ids (`projects/<id>`, `project: <id>`) and
/// URL query strings removed, whitespace collapsed, at most `max` characters.
/// `None` when nothing is left.
pub fn sanitize_text(s: &str, max: usize) -> Option<String> {
    let s = scrub_str(s);
    let mut out: Vec<String> = Vec::new();
    let mut redact_next = false;
    for word in s.split_whitespace() {
        if redact_next {
            redact_next = false;
            out.push("[project]".to_string());
            continue;
        }
        let lower = word.to_ascii_lowercase();
        let w = if word.contains('@') && word.contains('.') {
            "[email]".to_string()
        } else if let Some(i) = lower.find("projects/") {
            format!("{}projects/[project]", &word[..i])
        } else if matches!(
            lower.trim_end_matches([':', '=']),
            "project" | "project_id" | "projectid" | "cloudaicompanionproject"
        ) && (lower.ends_with(':') || lower.ends_with('='))
        {
            redact_next = true;
            word.to_string()
        } else if let Some((k, _)) = lower.split_once(['=', ':']).filter(|(k, v)| {
            matches!(
                k.trim_matches(['"', '\'', '{', ',']),
                "project" | "project_id" | "projectid" | "cloudaicompanionproject"
            ) && !v.is_empty()
        }) {
            format!("{}=[project]", &word[..k.len()])
        } else {
            word.to_string()
        };
        out.push(strip_query(&w));
    }
    let joined = out.join(" ");
    let cut = truncate_chars(joined.trim(), max);
    (!cut.is_empty()).then_some(cut)
}

/// A word with any URL's query string (`?...` up to the next `#` or the
/// end) removed: sign-in links carry one-time tokens there.
fn strip_query(word: &str) -> String {
    if !word.contains("://") {
        return word.to_string();
    }
    match word.find('?') {
        Some(i) => {
            let rest = &word[i..];
            let tail = rest.find('#').map_or("", |j| &rest[j..]);
            format!("{}{}", &word[..i], tail)
        }
        None => word.to_string(),
    }
}

/// The value of Google's `key` (`quotaResetDelay`, `quotaResetTimeStamp`)
/// when an error text quotes it (`"quotaResetDelay": "3600s"`,
/// `quotaResetDelay=3600s`), at most [`LEDGER_FIELD_MAX`] characters.
pub fn quoted_error_field(text: &str, key: &str) -> Option<String> {
    let i = text.find(key)?;
    let rest = text[i + key.len()..].trim_start_matches(['"', '\'', ' ']);
    let rest = rest.strip_prefix([':', '='])?.trim_start();
    let rest = rest.trim_start_matches(['"', '\'']);
    let v: String = rest
        .chars()
        .take_while(|c| !matches!(c, '"' | '\'' | ',' | '}' | ']' | ';') && !c.is_whitespace())
        .take(LEDGER_FIELD_MAX)
        .collect();
    (!v.is_empty()).then_some(v)
}

/// A short field (model, node, token type): trimmed, scrubbed, bounded.
pub fn sanitize_field(s: &str) -> Option<String> {
    sanitize_text(s, LEDGER_FIELD_MAX)
}

/// The fixed-width RFC 3339 form both tables store (sorts as text).
pub fn ts_text(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

pub fn parse_ts_text(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// Writes a `lock` / `unlock` ledger row for every lock change on a
/// subscription account (`acct:<id>` or `acct:<id>:<model>`); other targets
/// (custom API providers) are skipped, and so is the release of a lock that
/// had already run out. A failed write is logged, never raised.
pub struct LedgerLockRecorder {
    db: Database,
    clock: SharedClock,
}

impl LedgerLockRecorder {
    pub fn new(db: Database, clock: SharedClock) -> Self {
        Self { db, clock }
    }
}

impl LockObserver for LedgerLockRecorder {
    fn on_change(&self, change: LockChange<'_>) {
        let now = self.clock.now();
        let (kind, target, lock) = match change {
            LockChange::Installed { target, lock } => (LedgerKind::Lock, target, lock),
            LockChange::Cleared { target, lock } => (LedgerKind::Unlock, target, lock),
        };
        if kind == LedgerKind::Unlock && lock.until <= now {
            return;
        }
        let Some(rest) = target.strip_prefix("acct:") else {
            return;
        };
        // Account ids never hold a `:` (`validate_resource_id`).
        let (account, model) = match rest.split_once(':') {
            Some((a, m)) => (a, Some(m.to_string())),
            None => (rest, None),
        };
        let mut e = NewLedgerEntry::new(now, kind, SOURCE_ROUTER, account);
        e.model = model;
        e.lock_kind = Some(
            match lock.kind {
                LockKind::Hard => "hard",
                LockKind::Transient => "transient",
            }
            .to_string(),
        );
        e.lock_until = Some(lock.until);
        e.reason = Some(lock.reason.clone());
        if let Err(err) = self.db.insert_ledger_entry(&e) {
            tracing::debug!(account = %account, error = %err, "usage study: lock row not written");
        }
    }
}

// ------------------------------------------------------------------ read side

/// Time grain of a history answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Grain {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    Hour,
}

impl Grain {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "5m" => Some(Grain::FiveMinutes),
            "1h" => Some(Grain::Hour),
            _ => None,
        }
    }

    pub const fn secs(&self) -> i64 {
        match self {
            Grain::FiveMinutes => 300,
            Grain::Hour => 3600,
        }
    }

    /// Start of the slot holding `t`.
    pub fn floor(&self, t: DateTime<Utc>) -> DateTime<Utc> {
        let s = self.secs();
        let secs = t.timestamp().div_euclid(s) * s;
        DateTime::from_timestamp(secs, 0).unwrap_or(t)
    }
}

/// One point of a quota series: the last reading in its slot.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuotaPoint {
    pub t: DateTime<Utc>,
    pub used_pct: Option<f64>,
    pub remaining_fraction: Option<f64>,
    pub remaining_amount: Option<i64>,
    pub token_type: Option<String>,
    pub resets_at: Option<DateTime<Utc>>,
    pub eligible: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuotaSeries {
    pub source: QuotaSource,
    pub bucket: String,
    pub points: Vec<QuotaPoint>,
}

/// One slot of token usage: reported by grant lessees and served on the
/// data plane (hourly rollups, counted in the slot holding the hour's start).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TokenSlot {
    pub t: DateTime<Utc>,
    pub grant: TokenCounts,
    pub data_plane: TokenCounts,
    pub total: TokenCounts,
}

/// `GET /api/accounts/{id}/usage-history`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageHistory {
    pub account_id: String,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub grain: Grain,
    pub quota: Vec<QuotaSeries>,
    pub leases: Vec<LedgerRow>,
    pub feedback: Vec<LedgerRow>,
    /// `limit`, `lock` and `unlock` rows.
    pub limit_events: Vec<LedgerRow>,
    pub tokens: Vec<TokenSlot>,
    /// Data-plane tokens are kept per hour: at a 5-minute grain they sit in
    /// the slot that starts the hour.
    pub data_plane_resolution: &'static str,
}

/// Tokens of a grant feedback row and the time they count at (the report
/// interval's start, else the report).
fn grant_tokens(r: &LedgerRow) -> Option<(DateTime<Utc>, TokenCounts)> {
    let u = r.entry.usage?;
    (r.entry.kind == LedgerKind::Feedback && !u.is_empty())
        .then(|| (r.entry.interval_start.unwrap_or(r.entry.ts), u.counts()))
}

/// Data-plane rollups of `account_id` (`acct:<id>`) in `[from, to)`.
fn account_rollups<'a>(
    account_id: &str,
    rollups: &'a [UsageRollup],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> impl Iterator<Item = &'a UsageRollup> {
    let target = format!("acct:{account_id}");
    let from_hour = crate::usage::floor_hour(from);
    rollups
        .iter()
        .filter(move |r| r.target == target && r.hour >= from_hour && r.hour < to)
}

/// Build the usage history of one account from its rows in `[from, to)`.
pub fn build_usage_history(
    account_id: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    grain: Grain,
    quota: &[QuotaHistoryRow],
    ledger: &[LedgerRow],
    rollups: &[UsageRollup],
) -> UsageHistory {
    let mut series: BTreeMap<(QuotaSource, String), BTreeMap<DateTime<Utc>, QuotaPoint>> =
        BTreeMap::new();
    for r in quota
        .iter()
        .filter(|r| r.account_id == account_id && r.ts >= from && r.ts < to)
    {
        let slot = grain.floor(r.ts);
        let s = &r.sample;
        // Rows come in id order: a later one in the slot replaces it.
        series
            .entry((s.source, s.bucket.clone()))
            .or_default()
            .insert(
                slot,
                QuotaPoint {
                    t: slot,
                    used_pct: s.used_pct,
                    remaining_fraction: s.remaining_fraction,
                    remaining_amount: s.remaining_amount,
                    token_type: s.token_type.clone(),
                    resets_at: s.resets_at,
                    eligible: s.eligible,
                },
            );
    }
    let quota = series
        .into_iter()
        .map(|((source, bucket), pts)| QuotaSeries {
            source,
            bucket,
            points: pts.into_values().collect(),
        })
        .collect();

    let mine: Vec<&LedgerRow> = ledger
        .iter()
        .filter(|r| r.entry.account_id == account_id && r.entry.ts >= from && r.entry.ts < to)
        .collect();
    let pick = |kinds: &[LedgerKind]| -> Vec<LedgerRow> {
        mine.iter()
            .filter(|r| kinds.contains(&r.entry.kind))
            .map(|r| (*r).clone())
            .collect()
    };

    let mut slots: BTreeMap<DateTime<Utc>, (TokenCounts, TokenCounts)> = BTreeMap::new();
    for (t, c) in mine.iter().filter_map(|r| grant_tokens(r)) {
        slots.entry(grain.floor(t)).or_default().0.add(&c);
    }
    for r in account_rollups(account_id, rollups, from, to) {
        slots
            .entry(grain.floor(r.hour))
            .or_default()
            .1
            .add(&TokenCounts::from_rollup(r));
    }
    let tokens = slots
        .into_iter()
        .map(|(t, (grant, data_plane))| {
            let mut total = grant;
            total.add(&data_plane);
            TokenSlot {
                t,
                grant,
                data_plane,
                total,
            }
        })
        .collect();

    UsageHistory {
        account_id: account_id.to_string(),
        from,
        to,
        grain,
        quota,
        leases: pick(&[LedgerKind::Lease]),
        feedback: pick(&[LedgerKind::Feedback]),
        limit_events: pick(&[LedgerKind::Limit, LedgerKind::Lock, LedgerKind::Unlock]),
        tokens,
        data_plane_resolution: "1h",
    }
}

/// One limit episode: from the first limit event until the account served
/// again (see [`build_study_summary`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Recovery {
    pub limited_at: DateTime<Utc>,
    pub model: Option<String>,
    /// `None`: not recovered within the range.
    pub recovered_at: Option<DateTime<Utc>>,
    pub recovery_secs: Option<i64>,
    /// What showed the recovery: `unlock`, `feedback_ok` or `lease`.
    pub recovered_by: Option<&'static str>,
}

/// Hourly remaining fraction of one window (the last reading per hour).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RemainingSeries {
    pub source: QuotaSource,
    pub bucket: String,
    /// `[hour start, remaining fraction]`.
    pub points: Vec<(DateTime<Utc>, f64)>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StudyTokens {
    pub grant: TokenCounts,
    pub data_plane: TokenCounts,
    pub total: TokenCounts,
}

/// One account's UTC day.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StudyDay {
    pub date: NaiveDate,
    pub tokens: StudyTokens,
    pub requests: u64,
    pub leases: u32,
    pub limit_events: u32,
    /// Limit episodes that started this day.
    pub recoveries: Vec<Recovery>,
    /// For each episode that started this day after an earlier recovery:
    /// seconds from that recovery to this first limit.
    pub first_limit_after_recovery_secs: Vec<i64>,
    pub remaining_fraction: Vec<RemainingSeries>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountStudy {
    pub account_id: String,
    pub provider: Option<String>,
    pub plan_tier: Option<String>,
    pub days: Vec<StudyDay>,
}

/// `GET /api/usage-study/summary`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StudySummary {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub accounts: Vec<AccountStudy>,
}

/// Whether a recovery signal about `signal` speaks for an episode limited on
/// `limited` (the same model, or either names none).
fn same_scope(limited: Option<&str>, signal: Option<&str>) -> bool {
    match (limited, signal) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// Limit episodes of one account's ledger rows (in time order). An episode
/// starts at a `limit` row while none is open; further limits join it. It
/// ends at the first later sign the account serves that scope again: an
/// `unlock` of the account (or of the limited model), an `ok` feedback, or a
/// lease issued for it.
pub fn limit_episodes(rows: &[&LedgerRow]) -> Vec<Recovery> {
    let mut out: Vec<Recovery> = Vec::new();
    let mut open: Option<usize> = None;
    for r in rows {
        let e = &r.entry;
        match (e.kind, open) {
            (LedgerKind::Limit, None) => {
                out.push(Recovery {
                    limited_at: e.ts,
                    model: e.model.clone(),
                    recovered_at: None,
                    recovery_secs: None,
                    recovered_by: None,
                });
                open = Some(out.len() - 1);
            }
            (LedgerKind::Limit, Some(_)) => {}
            (kind, Some(i)) => {
                let by = match kind {
                    LedgerKind::Unlock => Some("unlock"),
                    LedgerKind::Feedback if e.outcome.as_deref() == Some("ok") => {
                        Some("feedback_ok")
                    }
                    LedgerKind::Lease => Some("lease"),
                    _ => None,
                };
                let ep = &mut out[i];
                if let Some(by) = by.filter(|_| {
                    e.ts > ep.limited_at && same_scope(ep.model.as_deref(), e.model.as_deref())
                }) {
                    ep.recovered_at = Some(e.ts);
                    ep.recovery_secs = Some((e.ts - ep.limited_at).num_seconds());
                    ep.recovered_by = Some(by);
                    open = None;
                }
            }
            (_, None) => {}
        }
    }
    out
}

/// Build the per-account daily rollup of `[from, to)`.
pub fn build_study_summary(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    quota: &[QuotaHistoryRow],
    ledger: &[LedgerRow],
    rollups: &[UsageRollup],
) -> StudySummary {
    let mut accounts: BTreeSet<String> = BTreeSet::new();
    accounts.extend(
        quota
            .iter()
            .filter(|r| r.ts >= from && r.ts < to)
            .map(|r| r.account_id.clone()),
    );
    accounts.extend(
        ledger
            .iter()
            .filter(|r| r.entry.ts >= from && r.entry.ts < to)
            .map(|r| r.entry.account_id.clone()),
    );
    let from_hour = crate::usage::floor_hour(from);
    accounts.extend(
        rollups
            .iter()
            .filter(|r| r.hour >= from_hour && r.hour < to)
            .filter_map(|r| r.target.strip_prefix("acct:").map(str::to_string)),
    );

    let out = accounts
        .into_iter()
        .map(|account_id| account_study(&account_id, from, to, quota, ledger, rollups))
        .collect();
    StudySummary {
        from,
        to,
        accounts: out,
    }
}

/// Per window (source, bucket): hour start -> remaining fraction.
type HourlyByWindow = BTreeMap<(QuotaSource, String), BTreeMap<DateTime<Utc>, f64>>;

fn account_study(
    account_id: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    quota: &[QuotaHistoryRow],
    ledger: &[LedgerRow],
    rollups: &[UsageRollup],
) -> AccountStudy {
    let q: Vec<&QuotaHistoryRow> = quota
        .iter()
        .filter(|r| r.account_id == account_id && r.ts >= from && r.ts < to)
        .collect();
    let mut l: Vec<&LedgerRow> = ledger
        .iter()
        .filter(|r| r.entry.account_id == account_id && r.entry.ts >= from && r.entry.ts < to)
        .collect();
    l.sort_by_key(|r| (r.entry.ts, r.id));

    let mut days: BTreeMap<NaiveDate, StudyDay> = BTreeMap::new();
    let day = |days: &mut BTreeMap<NaiveDate, StudyDay>, t: DateTime<Utc>| -> NaiveDate {
        let d = t.date_naive();
        days.entry(d).or_insert_with(|| StudyDay {
            date: d,
            tokens: StudyTokens {
                grant: TokenCounts::default(),
                data_plane: TokenCounts::default(),
                total: TokenCounts::default(),
            },
            requests: 0,
            leases: 0,
            limit_events: 0,
            recoveries: Vec::new(),
            first_limit_after_recovery_secs: Vec::new(),
            remaining_fraction: Vec::new(),
        });
        d
    };

    for r in &l {
        let d = day(&mut days, r.entry.ts);
        let sd = days.get_mut(&d).expect("day just inserted");
        match r.entry.kind {
            LedgerKind::Lease => sd.leases += 1,
            LedgerKind::Limit => sd.limit_events += 1,
            _ => {}
        }
        if let Some((t, c)) = grant_tokens(r) {
            let d = day(&mut days, t);
            days.get_mut(&d)
                .expect("day just inserted")
                .tokens
                .grant
                .add(&c);
        }
    }
    for r in account_rollups(account_id, rollups, from, to) {
        let d = day(&mut days, r.hour);
        days.get_mut(&d)
            .expect("day just inserted")
            .tokens
            .data_plane
            .add(&TokenCounts::from_rollup(r));
    }

    let episodes = limit_episodes(&l);
    let mut prev_recovered: Option<DateTime<Utc>> = None;
    for ep in episodes {
        let d = day(&mut days, ep.limited_at);
        let sd = days.get_mut(&d).expect("day just inserted");
        if let Some(rec) = prev_recovered {
            sd.first_limit_after_recovery_secs
                .push((ep.limited_at - rec).num_seconds());
        }
        prev_recovered = ep.recovered_at;
        sd.recoveries.push(ep);
    }

    // Hourly remaining fraction per window: the last reading of each hour.
    let mut traj: BTreeMap<NaiveDate, HourlyByWindow> = BTreeMap::new();
    for r in &q {
        let Some(f) = r.sample.remaining_fraction else {
            continue;
        };
        let hour = Grain::Hour.floor(r.ts);
        traj.entry(r.ts.date_naive())
            .or_default()
            .entry((r.sample.source, r.sample.bucket.clone()))
            .or_default()
            .insert(hour, f);
    }
    for (d, series) in traj {
        let t = DateTime::<Utc>::from_naive_utc_and_offset(
            d.and_hms_opt(0, 0, 0).expect("midnight"),
            Utc,
        );
        let d = day(&mut days, t);
        days.get_mut(&d)
            .expect("day just inserted")
            .remaining_fraction = series
            .into_iter()
            .map(|((source, bucket), pts)| RemainingSeries {
                source,
                bucket,
                points: pts.into_iter().collect(),
            })
            .collect();
    }

    for sd in days.values_mut() {
        let mut total = sd.tokens.grant;
        total.add(&sd.tokens.data_plane);
        sd.tokens.total = total;
        sd.requests = total.requests;
    }

    let latest = q.iter().max_by_key(|r| (r.ts, r.id));
    AccountStudy {
        account_id: account_id.to_string(),
        provider: latest.map(|r| r.provider.clone()),
        plan_tier: latest.and_then(|r| r.plan_tier.clone()),
        days: days.into_values().collect(),
    }
}

/// Parse a read API range: `from` / `to` as RFC 3339 or unix milliseconds;
/// `to` defaults to `now`, `from` to a day before `to`. Refused when `from`
/// is not before `to` or the range is longer than [`MAX_RANGE_DAYS`].
pub fn parse_range(
    from: Option<&str>,
    to: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(DateTime<Utc>, DateTime<Utc>), String> {
    let parse = |name: &str, v: &str| -> Result<DateTime<Utc>, String> {
        let v = v.trim();
        if let Ok(ms) = v.parse::<i64>() {
            return DateTime::from_timestamp_millis(ms)
                .ok_or_else(|| format!("`{name}` is out of range"));
        }
        parse_ts_text(v)
            .ok_or_else(|| format!("`{name}` must be an RFC 3339 time or unix milliseconds"))
    };
    let to = match to.filter(|s| !s.trim().is_empty()) {
        Some(v) => parse("to", v)?,
        None => now,
    };
    let from = match from.filter(|s| !s.trim().is_empty()) {
        Some(v) => parse("from", v)?,
        None => to - Duration::days(1),
    };
    if from >= to {
        return Err("`from` must be before `to`".into());
    }
    if to - from > Duration::days(MAX_RANGE_DAYS) {
        return Err(format!("the range may span at most {MAX_RANGE_DAYS} days"));
    }
    Ok((from, to))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::{BucketKey, BucketKind};

    fn t(s: &str) -> DateTime<Utc> {
        parse_ts_text(s).unwrap()
    }

    #[test]
    fn lease_ids_are_stable_one_way_and_distinct() {
        let a = lease_id("ya29.secret-token-a");
        assert_eq!(a, lease_id("ya29.secret-token-a"));
        assert_ne!(a, lease_id("ya29.secret-token-b"));
        assert_eq!(a.len(), 24);
        assert!(!a.contains("ya29"));
        assert_eq!(session_digest("s").len(), 16);
    }

    #[test]
    fn free_text_loses_secrets_emails_projects_and_queries() {
        let raw = "Usage Limit Reached for someone@example.com on projects/my-proj-123 \
                   project: other-proj-9 project_id=third-7 \
                   see https://accounts.example.com/verify?token=abc#frag Bearer ya29.a0AfB_secretsecretsecret";
        let s = sanitize_text(raw, LEDGER_TEXT_MAX).unwrap();
        for leaked in [
            "someone@example.com",
            "my-proj-123",
            "other-proj-9",
            "third-7",
            "token=abc",
            "ya29.a0AfB_secretsecretsecret",
        ] {
            assert!(!s.contains(leaked), "{leaked} leaked: {s}");
        }
        assert!(s.starts_with("Usage Limit Reached"), "{s}");
        assert!(
            s.contains("https://accounts.example.com/verify#frag"),
            "{s}"
        );
        let long = "x".repeat(1000);
        assert_eq!(sanitize_text(&long, 300).unwrap().chars().count(), 300);
        assert_eq!(sanitize_text("   ", 300), None);
    }

    #[test]
    fn reset_fields_are_read_from_error_text() {
        let json = r#"429 {"error":{"details":[{"metadata":{"quotaResetDelay":"3h12m5s","quotaResetTimeStamp":"2026-12-16T15:00:00Z"}}]}}"#;
        assert_eq!(
            quoted_error_field(json, "quotaResetDelay").as_deref(),
            Some("3h12m5s")
        );
        assert_eq!(
            quoted_error_field(json, "quotaResetTimeStamp").as_deref(),
            Some("2026-12-16T15:00:00Z")
        );
        assert_eq!(
            quoted_error_field("quotaResetDelay=90s, retry", "quotaResetDelay").as_deref(),
            Some("90s")
        );
        assert_eq!(
            quoted_error_field("Usage Limit Reached", "quotaResetDelay"),
            None
        );
        assert_eq!(
            quoted_error_field("quotaResetDelay is unknown", "quotaResetDelay"),
            None
        );
    }

    #[test]
    fn samples_compare_by_value() {
        let b = QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
            40.0,
            Some(t("2030-01-01T00:00:00Z")),
        );
        let s = QuotaSample::from_bucket(&b, QuotaSource::Summary);
        assert_eq!(s.bucket, "family_five_hour:gemini");
        assert!((s.remaining_fraction.unwrap() - 0.6).abs() < 1e-9);
        let mut moved = s.clone();
        assert!(moved.same_reading(&s));
        moved.used_pct = Some(41.0);
        assert!(!moved.same_reading(&s));
        let mut later = s.clone();
        later.resets_at = Some(t("2030-01-01T00:00:01Z"));
        assert!(!later.same_reading(&s));
    }

    #[test]
    fn ranges_parse_and_are_bounded() {
        let now = t("2026-12-16T12:00:00Z");
        let (f, to) = parse_range(None, None, now).unwrap();
        assert_eq!(to, now);
        assert_eq!(f, now - Duration::days(1));
        let (f, _) = parse_range(Some("1797379200000"), Some("2026-12-17T00:00:00Z"), now).unwrap();
        assert_eq!(f.timestamp_millis(), 1_797_379_200_000);
        assert!(
            parse_range(
                Some("2026-12-17T00:00:00Z"),
                Some("2026-12-16T00:00:00Z"),
                now
            )
            .is_err()
        );
        assert!(parse_range(Some("2026-01-01T00:00:00Z"), None, now).is_err());
        assert!(parse_range(Some("yesterday"), None, now).is_err());
    }

    #[test]
    fn grains_floor_to_their_slot() {
        let x = t("2026-12-16T12:34:56Z");
        assert_eq!(Grain::FiveMinutes.floor(x), t("2026-12-16T12:30:00Z"));
        assert_eq!(Grain::Hour.floor(x), t("2026-12-16T12:00:00Z"));
        assert_eq!(Grain::parse("5m"), Some(Grain::FiveMinutes));
        assert_eq!(Grain::parse("1d"), None);
    }

    #[test]
    fn lock_changes_become_ledger_rows_for_accounts_only() {
        use crate::clock::ManualClock;
        use crate::routing::QuotaLockTable;
        use std::sync::Arc;
        let db = Database::open_in_memory().unwrap();
        let now = t("2026-12-16T10:00:00Z");
        let clock = Arc::new(ManualClock::new(now));
        let table = QuotaLockTable::new();
        table.set_observer(Arc::new(LedgerLockRecorder::new(db.clone(), clock.clone())));
        table.observe_rejection(
            "acct:ws-1:gemini-4-carbon",
            LockKind::Hard,
            now,
            now + Duration::hours(5),
            "grant:quota_exhausted: Usage Limit Reached for a@b.co",
        );
        table.observe_rejection(
            "api:paid",
            LockKind::Transient,
            now,
            now + Duration::seconds(30),
            "429",
        );
        table.observe_rejection(
            "acct:ws-2",
            LockKind::Transient,
            now,
            now + Duration::seconds(30),
            "429",
        );
        table.clear_prefix("acct:ws-1:");
        // ws-2's lock ran out before it was cleared: no unlock row.
        clock.set(now + Duration::minutes(1));
        table.clear("acct:ws-2");
        let rows = db
            .ledger_entries(None, now - Duration::days(1), now + Duration::days(1))
            .unwrap();
        let got: Vec<(LedgerKind, &str, Option<&str>, Option<&str>)> = rows
            .iter()
            .map(|r| {
                (
                    r.entry.kind,
                    r.entry.account_id.as_str(),
                    r.entry.model.as_deref(),
                    r.entry.lock_kind.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (
                    LedgerKind::Lock,
                    "ws-1",
                    Some("gemini-4-carbon"),
                    Some("hard")
                ),
                (LedgerKind::Lock, "ws-2", None, Some("transient")),
                (
                    LedgerKind::Unlock,
                    "ws-1",
                    Some("gemini-4-carbon"),
                    Some("hard")
                ),
            ]
        );
        let reason = rows[0].entry.reason.as_deref().unwrap();
        assert!(reason.starts_with("grant:quota_exhausted"), "{reason}");
        assert!(!reason.contains("a@b.co"), "{reason}");
        assert_eq!(rows[0].entry.lock_until, Some(now + Duration::hours(5)));
    }
}
