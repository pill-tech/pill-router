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
use crate::secret::{redact_url_queries, scrub_str};
use crate::storage::Database;
use crate::times::plausible_time;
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
    /// the second). The reset of an unused window (0% used) is ignored: an
    /// unstarted window's reset floats with every read.
    pub fn same_reading(&self, prior: &QuotaSample) -> bool {
        let f = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (Some(a), Some(b)) => (a - b).abs() < 1e-6,
            (None, None) => true,
            _ => false,
        };
        let unused = |s: &QuotaSample| s.used_pct.is_some_and(|u| u.abs() < 1e-9);
        f(self.used_pct, prior.used_pct)
            && f(self.remaining_fraction, prior.remaining_fraction)
            && self.remaining_amount == prior.remaining_amount
            && self.token_type == prior.token_type
            && ((unused(self) && unused(prior))
                || self.resets_at.map(|t| t.timestamp()) == prior.resets_at.map(|t| t.timestamp()))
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

/// Token counts, in the router's data-plane convention (SPEC.md §1):
/// `input` is fresh (non-cached) prompt tokens, `cache_read` / `cache_write`
/// are cache traffic, `output` is every generated token with `reasoning`
/// already inside it, `requests` is upstream model calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TokenCounts {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Part of `output`: never added to [`TokenCounts::total_tokens`].
    pub reasoning: u64,
    pub requests: u64,
}

impl TokenCounts {
    pub fn add(&mut self, o: &TokenCounts) {
        self.input = self.input.saturating_add(o.input);
        self.output = self.output.saturating_add(o.output);
        self.cache_read = self.cache_read.saturating_add(o.cache_read);
        self.cache_write = self.cache_write.saturating_add(o.cache_write);
        self.reasoning = self.reasoning.saturating_add(o.reasoning);
        self.requests = self.requests.saturating_add(o.requests);
    }

    pub fn is_zero(&self) -> bool {
        *self == TokenCounts::default()
    }

    /// `input + cache_read + cache_write + output` (`reasoning` is part of
    /// `output`).
    pub fn total_tokens(&self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .saturating_add(self.output)
    }

    /// A data-plane rollup. Its `output_tokens` already include reasoning
    /// (every dialect folds thinking into output), as §1 asks of reports.
    pub fn from_rollup(r: &UsageRollup) -> Self {
        Self {
            input: r.input_tokens,
            output: r.output_tokens,
            cache_read: r.cache_read_tokens,
            cache_write: r.cache_write_tokens,
            reasoning: r.reasoning_tokens,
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
    pub reasoning: Option<u64>,
    pub requests: Option<u64>,
}

impl ReportedUsage {
    pub fn counts(&self) -> TokenCounts {
        TokenCounts {
            input: self.input.unwrap_or(0),
            output: self.output.unwrap_or(0),
            cache_read: self.cache_read.unwrap_or(0),
            cache_write: self.cache_write.unwrap_or(0),
            reasoning: self.reasoning.unwrap_or(0),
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
    /// Id of the API key that leased or reported (not secret).
    #[serde(default)]
    pub api_key_id: Option<String>,
    /// The reporter's idempotency key: a repeat for the account is dropped.
    #[serde(default)]
    pub report_id: Option<String>,
    /// Feedback only: whether the reported token named a lease this router
    /// still knew (`None`: no token was sent).
    #[serde(default)]
    pub lease_known: Option<bool>,
}

impl NewLedgerEntry {
    /// When the row's tokens count: the interval start, else the row time.
    pub fn attributed_at(&self) -> DateTime<Utc> {
        self.interval_start.unwrap_or(self.ts)
    }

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
            api_key_id: None,
            report_id: None,
            lease_known: None,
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

/// Keys whose value names a Cloud Code project.
const PROJECT_KEYS: [&str; 6] = [
    "project",
    "project_id",
    "projectid",
    "project_number",
    "projectnumber",
    "cloudaicompanionproject",
];

/// Whether `word` (quotes, brackets and trailing `:` / `=` aside) is a
/// project key.
fn is_project_key(word: &str) -> bool {
    let k = word
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '{' | '(' | '[' | ',' | '`'))
        .trim_end_matches([':', '='])
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`'))
        .to_ascii_lowercase();
    PROJECT_KEYS.contains(&k.as_str())
}

/// Whether `word` looks like an id: it holds a digit, or a `-` / `_`
/// between letters (`my-proj-123`, `12345`), never a plain English word.
fn looks_like_id(word: &str) -> bool {
    let w = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    !w.is_empty() && (w.chars().any(|c| c.is_ascii_digit()) || w.contains('-') || w.contains('_'))
}

/// Free text as the ledger keeps it, `None` when nothing is left:
/// credential-shaped values ([`scrub_str`]), URL query strings and
/// fragments and bare `plt=` values ([`redact_url_queries`]), every value in
/// `known` (the account's own project id), email addresses, Cloud Code
/// project ids in any of the shapes Google writes them (`projects/<id>`,
/// `project: <id>`, `"project": "<id>"`, `project_number:<n>`,
/// `in project <n>`), and any run of ten or more digits are removed;
/// whitespace is collapsed and at most `max` characters are kept.
pub fn sanitize_text_known(s: &str, max: usize, known: &[&str]) -> Option<String> {
    let mut s = redact_url_queries(&scrub_str(s));
    for k in known.iter().map(|k| k.trim()).filter(|k| k.len() >= 3) {
        s = s.replace(k, "[project]");
    }
    let mut out: Vec<String> = Vec::new();
    let mut after_key = false;
    for word in s.split_whitespace() {
        if std::mem::take(&mut after_key) && looks_like_id(word) {
            out.push("[project]".to_string());
            continue;
        }
        let lower = word.to_ascii_lowercase();
        let w = if word.contains('@') && word.contains('.') {
            "[email]".to_string()
        } else if let Some(i) = lower.find("projects/") {
            format!("{}projects/[project]", &word[..i])
        } else if is_project_key(word) {
            // `project:`, `"project":`, `project` (the id follows).
            after_key = true;
            word.to_string()
        } else if let Some((k, v)) = word.split_once(['=', ':'])
            && is_project_key(k)
            && !v
                .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                .is_empty()
        {
            format!("{k}=[project]")
        } else {
            redact_google_tokens(word)
        };
        out.push(w);
    }
    let joined = mask_long_digit_runs(&out.join(" "));
    let cut = truncate_chars(joined.trim(), max);
    (!cut.is_empty()).then_some(cut)
}

/// Shortest digit run [`mask_long_digit_runs`] replaces.
const LONG_DIGIT_RUN: usize = 10;

/// Every run of [`LONG_DIGIT_RUN`] or more ASCII digits, anywhere (inside a
/// word too: `consumer:681255809395`, `ts=1797460000000`), as `[number]`.
fn mask_long_digit_runs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.len() >= LONG_DIGIT_RUN {
            out.push_str("[number]");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in s.chars() {
        if c.is_ascii_digit() {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// Characters a bare Google credential is made of.
fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '+' | '=')
}

/// `word` with bare Google credentials replaced by `[credential]`: OAuth
/// access tokens (`ya29.…`), refresh tokens (`1//…`) and API keys
/// (`AIza…`), from where they start to the end of the token.
fn redact_google_tokens(word: &str) -> String {
    let starts = |i: usize| {
        let rest = &word[i..];
        let boundary = i == 0 || !word[..i].ends_with(|c: char| c.is_ascii_alphanumeric());
        boundary
            && ((rest.starts_with("ya29.") && rest.len() > 5)
                || (rest.starts_with("1//") && rest.len() > 3)
                || (rest.starts_with("AIza") && rest.len() >= 20))
    };
    let mut out = String::with_capacity(word.len());
    let mut i = 0;
    while i < word.len() {
        if starts(i) {
            out.push_str("[credential]");
            let end = word[i..]
                .find(|c: char| !token_char(c))
                .map_or(word.len(), |e| i + e);
            i = end;
            continue;
        }
        let c = word[i..].chars().next().expect("in bounds");
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// [`sanitize_text_known`] with no known values.
pub fn sanitize_text(s: &str, max: usize) -> Option<String> {
    sanitize_text_known(s, max, &[])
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

/// A grant report's interval may end at most this far ahead of the
/// router's clock, so a `feedback` row's tokens can count
/// ([`NewLedgerEntry::attributed_at`]) up to this long after it was written.
pub const INTERVAL_FUTURE_SKEW_SECS: i64 = 300;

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
/// had already run out. A per-model change whose model the ledger would
/// clean on the way in ([`sanitize_field`]: padded, empty, over-long or
/// scrubbed) is skipped too: its row would name another key, or the whole
/// account, and be restored as that at the next start. A failed write is
/// logged, never raised.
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
            // Its removed locks each came as a `Cleared` already.
            LockChange::PrefixCleared { .. } => return,
        };
        if kind == LedgerKind::Unlock && lock.until <= now {
            return;
        }
        let Some(rest) = target.strip_prefix("acct:") else {
            return;
        };
        // Account ids never hold a `:` (`validate_resource_id`).
        let (account, model) = match rest.split_once(':') {
            Some((a, m)) => {
                if sanitize_field(m).as_deref() != Some(m) {
                    tracing::debug!(
                        account = %a,
                        "usage study: lock row not written, its model would be cleaned"
                    );
                    return;
                }
                (a, Some(m.to_string()))
            }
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

    pub const fn as_str(&self) -> &'static str {
        match self {
            Grain::FiveMinutes => "5m",
            Grain::Hour => "1h",
        }
    }

    /// Start of the slot holding `t`.
    pub fn floor(&self, t: DateTime<Utc>) -> DateTime<Utc> {
        let s = self.secs();
        let secs = t.timestamp().div_euclid(s) * s;
        DateTime::from_timestamp(secs, 0).unwrap_or(t)
    }
}

/// A quota series key: (account, source, bucket, token type).
type SeriesKey = (String, QuotaSource, String, Option<String>);

/// Only the last reading of each quota series in each `grain` slot, in id
/// order: what the read API shows, so a long range can be read a chunk at a
/// time and kept small.
pub fn thin_quota_rows(rows: Vec<QuotaHistoryRow>, grain: Grain) -> Vec<QuotaHistoryRow> {
    let mut last: BTreeMap<(SeriesKey, DateTime<Utc>), QuotaHistoryRow> = BTreeMap::new();
    for r in rows {
        let key = (
            (
                r.account_id.clone(),
                r.sample.source,
                r.sample.bucket.clone(),
                r.sample.token_type.clone(),
            ),
            grain.floor(r.ts),
        );
        if last.get(&key).is_none_or(|prior| prior.id < r.id) {
            last.insert(key, r);
        }
    }
    let mut out: Vec<QuotaHistoryRow> = last.into_values().collect();
    out.sort_by_key(|r| r.id);
    out
}

/// One point of a quota series: the last reading in its slot.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuotaPoint {
    pub t: DateTime<Utc>,
    pub used_pct: Option<f64>,
    pub remaining_fraction: Option<f64>,
    pub remaining_amount: Option<i64>,
    pub resets_at: Option<DateTime<Utc>>,
    pub eligible: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuotaSeries {
    pub source: QuotaSource,
    pub bucket: String,
    /// What `remaining_amount` counts (`per_model` windows only).
    pub token_type: Option<String>,
    pub points: Vec<QuotaPoint>,
}

/// One slot of token usage: reported by grant lessees (counted at their
/// interval start) and served on the data plane (hourly rollups, counted in
/// the slot holding the hour's start).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TokenSlot {
    pub t: DateTime<Utc>,
    pub grant: TokenCounts,
    pub data_plane: TokenCounts,
    pub total: TokenCounts,
    /// `total.input + total.cache_read + total.cache_write + total.output`.
    pub total_tokens: u64,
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

/// Tokens of a feedback row: when they count ([`NewLedgerEntry::
/// attributed_at`]) and how many.
pub fn grant_tokens(r: &LedgerRow) -> Option<(DateTime<Utc>, TokenCounts)> {
    let u = r.entry.usage?;
    (r.entry.kind == LedgerKind::Feedback && !u.is_empty())
        .then(|| (r.entry.attributed_at(), u.counts()))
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

fn in_range(t: DateTime<Utc>, from: DateTime<Utc>, to: DateTime<Utc>) -> bool {
    t >= from && t < to
}

/// Build the usage history of one account in `[from, to)`. Quota readings
/// and ledger events count by when they happened; reported tokens by their
/// interval start.
pub fn build_usage_history(
    account_id: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    grain: Grain,
    quota: &[QuotaHistoryRow],
    ledger: &[LedgerRow],
    rollups: &[UsageRollup],
) -> UsageHistory {
    type Points = BTreeMap<DateTime<Utc>, QuotaPoint>;
    let mut series: BTreeMap<(QuotaSource, String, Option<String>), Points> = BTreeMap::new();
    for r in quota
        .iter()
        .filter(|r| r.account_id == account_id && in_range(r.ts, from, to))
    {
        let slot = grain.floor(r.ts);
        let s = &r.sample;
        // Rows come in id order: a later one in the slot replaces it.
        series
            .entry((s.source, s.bucket.clone(), s.token_type.clone()))
            .or_default()
            .insert(
                slot,
                QuotaPoint {
                    t: slot,
                    used_pct: s.used_pct,
                    remaining_fraction: s.remaining_fraction,
                    remaining_amount: s.remaining_amount,
                    resets_at: s.resets_at,
                    eligible: s.eligible,
                },
            );
    }
    let quota = series
        .into_iter()
        .map(|((source, bucket, token_type), pts)| QuotaSeries {
            source,
            bucket,
            token_type,
            points: pts.into_values().collect(),
        })
        .collect();

    let mine: Vec<&LedgerRow> = ledger
        .iter()
        .filter(|r| r.entry.account_id == account_id)
        .collect();
    let pick = |kinds: &[LedgerKind]| -> Vec<LedgerRow> {
        mine.iter()
            .filter(|r| kinds.contains(&r.entry.kind) && in_range(r.entry.ts, from, to))
            .map(|r| (*r).clone())
            .collect()
    };

    let mut slots: BTreeMap<DateTime<Utc>, (TokenCounts, TokenCounts)> = BTreeMap::new();
    for (t, c) in mine.iter().filter_map(|r| grant_tokens(r)) {
        if in_range(t, from, to) {
            slots.entry(grain.floor(t)).or_default().0.add(&c);
        }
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
                total_tokens: total.total_tokens(),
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

/// A lease counts as a recovery only when no limit of the same scope follows
/// it within this long (the study's "ok lease" rule): the re-lease when a
/// lock simply runs out on a still-spent window fails within seconds.
pub const RECOVERY_QUIET_SECS: i64 = 120;
/// How far before a summary's range the ledger is read, so an episode
/// opened before it, and the recovery before its first limit, are seen.
pub const EPISODE_LOOKBACK_HOURS: i64 = 24;
/// How far after a summary's range the ledger is read (never past now), so
/// an episode that crosses the range's end still finds its recovery and a
/// lease near the end its 120 s quiet period.
pub const EPISODE_LOOKAHEAD_HOURS: i64 = 24;

/// The span of ledger rows a summary of `[from, to)` reads:
/// [`EPISODE_LOOKBACK_HOURS`] before `from` to [`EPISODE_LOOKAHEAD_HOURS`]
/// after `to`, but not past `now` (nor before `to`).
pub fn ledger_read_window(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    now: DateTime<Utc>,
) -> (DateTime<Utc>, DateTime<Utc>) {
    let ahead = (to + Duration::hours(EPISODE_LOOKAHEAD_HOURS)).min(now.max(to));
    (from - Duration::hours(EPISODE_LOOKBACK_HOURS), ahead)
}
/// Lock rows written this long before a limit row still belong to it (the
/// grant broker installs its lock just before it records the limit).
const LOCK_LEAD_SECS: i64 = 5;

/// One limit episode of one scope (a model on the account, or the whole
/// account when the limit named none).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Recovery {
    pub model: Option<String>,
    pub limited_at: DateTime<Utc>,
    /// Limit reports that joined the episode (the first included).
    pub limits: u32,
    /// When the episode's first hard lock ended (released early, else ran
    /// out; extensions while it was on count as the same lock). `None`: no
    /// hard lock was recorded.
    pub lock_released_at: Option<DateTime<Utc>>,
    pub lock_secs: Option<i64>,
    /// Hard locks installed again after that first one ended, before the
    /// recovery (each re-lease that failed again).
    pub relocks: u32,
    /// When the account demonstrably served the scope again (`None`: not
    /// within the range).
    pub recovered_at: Option<DateTime<Utc>>,
    pub recovery_secs: Option<i64>,
    /// `lease` (a lease no limit followed within [`RECOVERY_QUIET_SECS`]) or
    /// `feedback_ok` (an `ok` about a lease, or interval, that began after
    /// the limit).
    pub recovered_by: Option<&'static str>,
}

/// Whether a row about `signal` speaks for an episode of `scope` (the same
/// model, or either names none).
fn same_scope(scope: Option<&str>, signal: Option<&str>) -> bool {
    match (scope, signal) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// Limit episodes of one account's ledger rows (sorted by time, then id),
/// per scope.
///
/// - A `limit` row opens an episode for its model (or the whole account)
///   unless one is open for exactly that scope, which it joins.
/// - The episode ends at the first true recovery of its scope: a `lease`
///   that no limit of the scope follows within [`RECOVERY_QUIET_SECS`], or
///   an `ok` feedback about a lease issued (or an interval begun) after the
///   limit. A lock running out, a re-lease that fails again, a transient
///   unlock, `usage` reports and every other outcome (`invalid_argument`
///   included) never end an episode.
/// - The first hard lock's end is reported apart (`lock_released_at`): its
///   first hard `unlock`, else when it ran out (extensions while it was on
///   included); later locks count as `relocks`.
/// - An `ok` or lease that names no model speaks for its lease's model.
///
/// Rows outside the reported range should be passed too (see
/// [`ledger_read_window`]): an episode is seen whole only with the rows
/// around it.
pub fn limit_episodes(rows: &[&LedgerRow]) -> Vec<Recovery> {
    let issued: BTreeMap<&str, DateTime<Utc>> = rows
        .iter()
        .filter(|r| r.entry.kind == LedgerKind::Lease)
        .filter_map(|r| Some((r.entry.lease_id.as_deref()?, r.entry.ts)))
        .collect();
    let lease_models: BTreeMap<&str, &str> = rows
        .iter()
        .filter(|r| r.entry.kind == LedgerKind::Lease)
        .filter_map(|r| Some((r.entry.lease_id.as_deref()?, r.entry.model.as_deref()?)))
        .collect();
    let limits: Vec<(DateTime<Utc>, Option<&str>)> = rows
        .iter()
        .filter(|r| r.entry.kind == LedgerKind::Limit)
        .map(|r| (r.entry.ts, r.entry.model.as_deref()))
        .collect();
    let quiet = Duration::seconds(RECOVERY_QUIET_SECS);
    let mut out: Vec<Recovery> = Vec::new();
    let mut open: BTreeMap<Option<String>, usize> = BTreeMap::new();
    for r in rows {
        let e = &r.entry;
        // A report naming no model speaks for its lease's model.
        let model = e.model.as_deref().or_else(|| {
            e.lease_id
                .as_deref()
                .and_then(|l| lease_models.get(l).copied())
        });
        match e.kind {
            LedgerKind::Limit => {
                if let Some(&i) = open.get(&e.model) {
                    out[i].limits += 1;
                } else {
                    out.push(Recovery {
                        model: e.model.clone(),
                        limited_at: e.ts,
                        limits: 1,
                        lock_released_at: None,
                        lock_secs: None,
                        relocks: 0,
                        recovered_at: None,
                        recovery_secs: None,
                        recovered_by: None,
                    });
                    open.insert(e.model.clone(), out.len() - 1);
                }
                continue;
            }
            LedgerKind::Lease => {}
            LedgerKind::Feedback if e.outcome.as_deref() == Some("ok") => {}
            _ => continue,
        }
        let began = match e.kind {
            LedgerKind::Lease => Some(e.ts),
            _ => e
                .interval_start
                .or_else(|| e.lease_id.as_deref().and_then(|l| issued.get(l).copied())),
        };
        let Some(began) = began else {
            continue;
        };
        let closed: Vec<Option<String>> = open
            .iter()
            .filter(|(scope, i)| {
                let ep = &out[**i];
                same_scope(scope.as_deref(), model)
                    && began > ep.limited_at
                    && (e.kind != LedgerKind::Lease
                        || !limits
                            .iter()
                            .any(|(t, m)| *t > e.ts && *t - e.ts <= quiet && same_scope(model, *m)))
            })
            .map(|(scope, _)| scope.clone())
            .collect();
        for scope in closed {
            if let Some(i) = open.remove(&scope) {
                let ep = &mut out[i];
                ep.recovered_at = Some(e.ts);
                ep.recovery_secs = Some((e.ts - ep.limited_at).num_seconds());
                ep.recovered_by = Some(if e.kind == LedgerKind::Lease {
                    "lease"
                } else {
                    "feedback_ok"
                });
            }
        }
    }
    let lead = Duration::seconds(LOCK_LEAD_SECS);
    for ep in &mut out {
        let owned_scope = ep.model.clone();
        let scope = owned_scope.as_deref();
        let hard_rows = |kind: LedgerKind| {
            rows.iter().filter(move |r| {
                r.entry.kind == kind
                    && r.entry.lock_kind.as_deref() == Some("hard")
                    && same_scope(scope, r.entry.model.as_deref())
            })
        };
        let end = ep.recovered_at;
        let during = |t: DateTime<Utc>| end.is_none_or(|r| t <= r);
        // The episode's first hard lock: installed with the limit (or
        // just before it), extended while it was still on, ended by the
        // first hard unlock or by running out.
        let limited_at = ep.limited_at;
        let mut first_end: Option<DateTime<Utc>> = None;
        let mut current: Option<DateTime<Utc>> = None;
        let mut relocks = 0u32;
        for r in hard_rows(LedgerKind::Lock)
            .filter(|r| r.entry.ts >= limited_at - lead && during(r.entry.ts))
        {
            let Some(until) = r.entry.lock_until else {
                continue;
            };
            current = match current {
                // Installed while the lock was on: the same lock, extended.
                Some(c) if r.entry.ts < c => Some(c.max(until)),
                Some(_) => {
                    relocks += 1;
                    Some(until)
                }
                None => Some(until),
            };
            if relocks == 0 {
                first_end = current;
            }
        }
        let unlocked = hard_rows(LedgerKind::Unlock)
            .map(|r| r.entry.ts)
            // Between the limit and the recovery, never after it.
            .filter(|t| *t >= limited_at && during(*t) && first_end.is_none_or(|e| *t < e))
            .min();
        ep.lock_released_at = unlocked.or(first_end);
        ep.lock_secs = ep
            .lock_released_at
            .map(|t| (t - ep.limited_at).num_seconds());
        ep.relocks = relocks;
    }
    out.sort_by_key(|ep| ep.limited_at);
    out
}

/// Hourly remaining fraction of one window (the last reading per hour).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RemainingSeries {
    pub source: QuotaSource,
    pub bucket: String,
    pub token_type: Option<String>,
    /// `[hour start, remaining fraction]`.
    pub points: Vec<(DateTime<Utc>, f64)>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StudyTokens {
    pub grant: TokenCounts,
    pub data_plane: TokenCounts,
    pub total: TokenCounts,
    /// `total.input + total.cache_read + total.cache_write + total.output`
    /// (reasoning is inside output, never added again).
    pub total_tokens: u64,
}

/// One account's UTC day.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StudyDay {
    pub date: NaiveDate,
    pub tokens: StudyTokens,
    /// Grant and data-plane tokens per model (`unknown`: a report that
    /// named no model, of a lease that named none either).
    pub tokens_by_model: BTreeMap<String, TokenCounts>,
    pub requests: u64,
    pub leases: u32,
    /// Limit episodes that began this day: one per limit, however many
    /// `limit` rows (or reports) it collected (see [`Recovery::limits`]).
    pub limit_events: u32,
    /// Limit episodes that started this day.
    pub recoveries: Vec<Recovery>,
    /// For each episode that started this day after an earlier recovery of
    /// the same scope: seconds from that recovery to this first limit.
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

/// Build the per-account daily rollup of `[from, to)`. `quota` may be
/// thinned to an hourly grain first ([`thin_quota_rows`]). Events count on
/// the day they happened; reported tokens on the day of their interval
/// start.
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
            .filter(|r| in_range(r.ts, from, to))
            .map(|r| r.account_id.clone()),
    );
    accounts.extend(
        ledger
            .iter()
            .filter(|r| {
                in_range(r.entry.ts, from, to) || in_range(r.entry.attributed_at(), from, to)
            })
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

/// Per window (source, bucket, token type): hour start -> remaining fraction.
type HourlyByWindow = BTreeMap<(QuotaSource, String, Option<String>), BTreeMap<DateTime<Utc>, f64>>;

fn empty_day(d: NaiveDate) -> StudyDay {
    StudyDay {
        date: d,
        tokens: StudyTokens {
            grant: TokenCounts::default(),
            data_plane: TokenCounts::default(),
            total: TokenCounts::default(),
            total_tokens: 0,
        },
        tokens_by_model: BTreeMap::new(),
        requests: 0,
        leases: 0,
        limit_events: 0,
        recoveries: Vec::new(),
        first_limit_after_recovery_secs: Vec::new(),
        remaining_fraction: Vec::new(),
    }
}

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
        .filter(|r| r.account_id == account_id && in_range(r.ts, from, to))
        .collect();
    let mut mine: Vec<&LedgerRow> = ledger
        .iter()
        .filter(|r| r.entry.account_id == account_id)
        .collect();
    mine.sort_by_key(|r| (r.entry.ts, r.id));
    let events: Vec<&LedgerRow> = mine
        .iter()
        .copied()
        .filter(|r| in_range(r.entry.ts, from, to))
        .collect();
    let lease_model: BTreeMap<&str, &str> = mine
        .iter()
        .filter(|r| r.entry.kind == LedgerKind::Lease)
        .filter_map(|r| Some((r.entry.lease_id.as_deref()?, r.entry.model.as_deref()?)))
        .collect();

    let mut days: BTreeMap<NaiveDate, StudyDay> = BTreeMap::new();
    fn day(days: &mut BTreeMap<NaiveDate, StudyDay>, t: DateTime<Utc>) -> &mut StudyDay {
        let d = t.date_naive();
        days.entry(d).or_insert_with(|| empty_day(d))
    }

    // Limit rows are counted per episode below: a seat that keeps
    // reporting one limit writes several rows for it.
    for r in events.iter().filter(|r| r.entry.kind == LedgerKind::Lease) {
        day(&mut days, r.entry.ts).leases += 1;
    }
    for r in &mine {
        let Some((t, c)) = grant_tokens(r).filter(|(t, _)| in_range(*t, from, to)) else {
            continue;
        };
        let model = r
            .entry
            .model
            .as_deref()
            .or_else(|| {
                r.entry
                    .lease_id
                    .as_deref()
                    .and_then(|l| lease_model.get(l).copied())
            })
            .unwrap_or("unknown")
            .to_string();
        let sd = day(&mut days, t);
        sd.tokens.grant.add(&c);
        sd.tokens_by_model.entry(model).or_default().add(&c);
    }
    for r in account_rollups(account_id, rollups, from, to) {
        let c = TokenCounts::from_rollup(r);
        let sd = day(&mut days, r.hour);
        sd.tokens.data_plane.add(&c);
        sd.tokens_by_model
            .entry(r.model.clone())
            .or_default()
            .add(&c);
    }

    // Episodes are built from every row passed (the reader adds a margin
    // around the range) and reported when they began inside it.
    let mut prev_recovered: BTreeMap<Option<String>, DateTime<Utc>> = BTreeMap::new();
    for ep in limit_episodes(&mine) {
        let recovered_before = prev_recovered.get(&ep.model).copied();
        match ep.recovered_at {
            Some(t) => {
                prev_recovered.insert(ep.model.clone(), t);
            }
            None => {
                prev_recovered.remove(&ep.model);
            }
        }
        if !in_range(ep.limited_at, from, to) {
            continue;
        }
        let sd = day(&mut days, ep.limited_at);
        sd.limit_events += 1;
        if let Some(rec) = recovered_before {
            sd.first_limit_after_recovery_secs
                .push((ep.limited_at - rec).num_seconds());
        }
        sd.recoveries.push(ep);
    }

    // Hourly remaining fraction per window: the last reading of each hour.
    let mut traj: BTreeMap<NaiveDate, HourlyByWindow> = BTreeMap::new();
    for r in &q {
        let Some(f) = r.sample.remaining_fraction else {
            continue;
        };
        traj.entry(r.ts.date_naive())
            .or_default()
            .entry((
                r.sample.source,
                r.sample.bucket.clone(),
                r.sample.token_type.clone(),
            ))
            .or_default()
            .insert(Grain::Hour.floor(r.ts), f);
    }
    for (d, series) in traj {
        days.entry(d)
            .or_insert_with(|| empty_day(d))
            .remaining_fraction = series
            .into_iter()
            .map(|((source, bucket, token_type), pts)| RemainingSeries {
                source,
                bucket,
                token_type,
                points: pts.into_iter().collect(),
            })
            .collect();
    }

    for sd in days.values_mut() {
        let mut total = sd.tokens.grant;
        total.add(&sd.tokens.data_plane);
        sd.tokens.total = total;
        sd.tokens.total_tokens = total.total_tokens();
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
/// `to` defaults to `now`, `from` to a day before `to`. Refused when one is
/// outside the years 1970 to 9999, `from` is not before `to` or the range is
/// longer than [`MAX_RANGE_DAYS`].
pub fn parse_range(
    from: Option<&str>,
    to: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(DateTime<Utc>, DateTime<Utc>), String> {
    let parse = |name: &str, v: &str| -> Result<DateTime<Utc>, String> {
        let v = v.trim();
        let t = match v.parse::<i64>() {
            Ok(ms) => DateTime::from_timestamp_millis(ms),
            Err(_) => Some(parse_ts_text(v).ok_or_else(|| {
                format!("`{name}` must be an RFC 3339 time or unix milliseconds")
            })?),
        };
        t.and_then(plausible_time)
            .ok_or_else(|| format!("`{name}` is out of range"))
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
            s.contains("https://accounts.example.com/verify?[redacted]"),
            "{s}"
        );
        assert!(!s.contains("frag"), "{s}");
        let long = "x".repeat(1000);
        assert_eq!(sanitize_text(&long, 300).unwrap().chars().count(), 300);
        assert_eq!(sanitize_text("   ", 300), None);
    }

    #[test]
    fn every_project_id_shape_is_scrubbed() {
        let cases = [
            (r#"{"error": {"project": "my-proj-123"}}"#, "my-proj-123"),
            (r#"{"project":"my-proj-456"}"#, "my-proj-456"),
            (
                "Quota exceeded for quota metric 'Requests' of service \
                 'cloudcode-pa.googleapis.com' for consumer 'project_number:123456789'.",
                "123456789",
            ),
            ("denied in project 987654321 today", "987654321"),
            ("project_number: 555444333", "555444333"),
            ("cloudaicompanionProject=quiet-fox-42", "quiet-fox-42"),
            ("projectId: 'gen-lang-77'", "gen-lang-77"),
            (
                "resource projects/2468013579/locations/global",
                "2468013579",
            ),
            ("consumer 112233445566 is out of quota", "112233445566"),
            ("for consumer:681255809395.", "681255809395"),
            ("ts=1797460000000&x=1", "1797460000000"),
            (r#""quotaResetTimeStamp":1797460000"#, "1797460000"),
            (
                "token ya29.a0AfB_byC-secret.part leaked",
                "ya29.a0AfB_byC-secret.part",
            ),
            ("(ya29.short)", "ya29.short"),
            (
                "refresh=1//0gAbCdEf-secret_refresh",
                "1//0gAbCdEf-secret_refresh",
            ),
            (
                "key AIzaSyA-1234567890abcdefghij in url",
                "AIzaSyA-1234567890abcdefghij",
            ),
            ("plt=secret-value-1 left", "secret-value-1"),
        ];
        for (raw, id) in cases {
            let s = sanitize_text(raw, LEDGER_TEXT_MAX).unwrap();
            assert!(!s.contains(id), "{id} leaked from {raw:?}: {s}");
        }
        // The account's own project id is removed wherever it appears.
        let s = sanitize_text_known(
            "bad request for acct-proj-x9 (acct-proj-x9)",
            300,
            &["acct-proj-x9"],
        )
        .unwrap();
        assert!(!s.contains("acct-proj-x9"), "{s}");
        // Short numbers and ordinary words are kept.
        assert_eq!(
            sanitize_text("retry in 123456789 ms; 1/2 done; ya29 alone", 300).as_deref(),
            Some("retry in 123456789 ms; 1/2 done; ya29 alone")
        );
        // Plain prose about a project and short numbers stay readable.
        assert_eq!(
            sanitize_text("the project is over its limit; retry in 300 s", 300).as_deref(),
            Some("the project is over its limit; retry in 300 s")
        );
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
    fn a_range_outside_1970_to_9999_is_refused() {
        let now = t("2026-12-16T12:00:00Z");
        let first = DateTime::UNIX_EPOCH;
        let last = t("9999-12-31T23:59:59.999Z");
        let day = Duration::days(1);
        assert_eq!(
            parse_range(None, Some("0"), now),
            Ok((first - day, first)),
            "only the default start is before 1970"
        );
        assert_eq!(
            parse_range(None, Some("253402300799999"), now),
            Ok((last - day, last))
        );
        assert_eq!(
            parse_range(Some("0"), Some("1970-01-02T00:00:00Z"), now),
            Ok((first, first + day))
        );
        for v in [
            "-1",
            "253402300800000",
            "-9223372036854775808",
            "1969-12-31T23:59:59Z",
            "0000-01-01T00:00:00Z",
            "9999-12-31T23:59:59-00:01",
        ] {
            assert_eq!(
                parse_range(None, Some(v), now),
                Err("`to` is out of range".into()),
                "{v}"
            );
            assert_eq!(
                parse_range(Some(v), None, now),
                Err("`from` is out of range".into()),
                "{v}"
            );
        }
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
        table.add_observer(Arc::new(LedgerLockRecorder::new(db.clone(), clock.clone())));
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

    /// A per-model lock whose model the ledger would clean (trimmed, emptied,
    /// cut or scrubbed) writes no row: stored, it would name another key or
    /// the whole account, and be restored as that at the next start.
    #[test]
    fn lock_rows_skip_models_the_ledger_would_clean() {
        use crate::clock::ManualClock;
        use crate::routing::QuotaLockTable;
        use std::sync::Arc;
        let db = Database::open_in_memory().unwrap();
        let now = t("2026-12-16T10:00:00Z");
        let clock = Arc::new(ManualClock::new(now));
        let table = QuotaLockTable::new();
        table.add_observer(Arc::new(LedgerLockRecorder::new(db.clone(), clock.clone())));
        let long = "m".repeat(LEDGER_FIELD_MAX + 1);
        let cleaned = [
            String::new(),
            " claude-opus-5-5".to_string(),
            "claude-opus-5-5 ".to_string(),
            long,
            "model-12345678901".to_string(),
        ];
        let until = now + Duration::hours(1);
        for m in &cleaned {
            let target = format!("acct:a:{m}");
            table.observe_rejection(&target, LockKind::Hard, now, until, "spent");
            table.clear(&target);
        }
        let rows = db
            .ledger_entries(None, now - Duration::days(1), now + Duration::days(1))
            .unwrap();
        assert!(rows.is_empty(), "{rows:?}");
        // A clean model id, and the account itself, are still written.
        table.observe_rejection(
            "acct:a:claude-opus-5-5",
            LockKind::Hard,
            now,
            until,
            "spent",
        );
        table.observe_rejection("acct:a", LockKind::Hard, now, until, "spent");
        let rows = db
            .ledger_entries(None, now - Duration::days(1), now + Duration::days(1))
            .unwrap();
        let got: Vec<Option<&str>> = rows.iter().map(|r| r.entry.model.as_deref()).collect();
        assert_eq!(got, [Some("claude-opus-5-5"), None]);
    }
}
