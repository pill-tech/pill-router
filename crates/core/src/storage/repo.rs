//! Typed repositories over the SQLite schema.
//!
//! Public records never carry plaintext secrets or ciphertext: credentials go
//! in through the [`Vault`] and only come back out through explicit
//! `*_secret` accessors used by executors.

use base64::Engine;
use chrono::{DateTime, Datelike, Utc};
use rand::RngCore;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

use super::Database;
use super::exit::ExitWrite;
use crate::caller::ClientFamily;
use crate::catalog::{DiscoveredModel, DiscoveredOrigin, DiscoveredSourceKind};
use crate::error::{CoreError, CoreResult};
use crate::events::{
    ACTIVITY_PRUNE_EVERY, ActivityEvent, ActivityEventKind, ActivityPage, ActivityQuery,
    ActivitySeverity, MAX_ACTIVITY_EVENTS, NewActivityEvent,
};
use crate::grants::BankedGrant;
use crate::provider::SubscriptionProvider;
use crate::quota::{BucketKey, QuotaBucket, newer_reading};
use crate::routing::SessionKeySource;
use crate::routing::{AffinityChange, AffinityTable, ModelRoute, RoutingPriority};
use crate::secret::{SecretString, redact_json, scrub_str};
use crate::usage::{
    ERROR_ROLLUP_MAX_HOURS, ERROR_ROLLUP_MAX_ROWS, ErrorEvent, ErrorProvenance, ErrorRollup,
    ErrorRollupRow, UsageRecord, UsageRollup, floor_hour,
};
use crate::vault::{SecretKind, Vault};

pub(super) fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339()
}

/// [`Database::prune_signatures`]. Served by an index: it runs every minute on
/// the one connection there is.
pub(super) const PRUNE_SIGNATURES: &str = "DELETE FROM thought_signatures WHERE created_at < ?1";

/// What a portal session check compares a token against.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PortalSessionState {
    /// Sessions of any other epoch are over.
    pub epoch: i64,
    /// Grows with every session signed out on its own.
    pub signed_out_rev: i64,
}

/// On whose behalf a portal password is stored
/// ([`Database::set_portal_password_by`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortalPasswordBy<'a> {
    /// No session is needed.
    Anyone,
    /// This session's, stored only if it was not ended, also by another
    /// process. The caller checks its expiry.
    Session { epoch: i64, id_hash: &'a str },
    /// A session is needed and there is none.
    Nobody,
}

fn read_portal_session_state(c: &rusqlite::Connection) -> rusqlite::Result<PortalSessionState> {
    Ok(c.query_row(
        "SELECT session_epoch, signed_out_rev FROM portal_auth WHERE id=1",
        [],
        |r| {
            Ok(PortalSessionState {
                epoch: r.get(0)?,
                signed_out_rev: r.get(1)?,
            })
        },
    )
    .optional()?
    .unwrap_or_default())
}

fn prune_signed_out(c: &rusqlite::Connection, now: DateTime<Utc>) -> rusqlite::Result<usize> {
    c.execute(
        "DELETE FROM portal_signed_out WHERE expires_at <= ?1",
        params![now.timestamp()],
    )
}

/// Store a portal password hash and end every session. Returns the new epoch.
fn store_portal_password(c: &rusqlite::Connection, hash: &str) -> rusqlite::Result<i64> {
    c.execute(
        "INSERT INTO portal_auth(id, password_hash, session_epoch, updated_at) VALUES (1, ?1, 1, ?2)
         ON CONFLICT(id) DO UPDATE SET password_hash=excluded.password_hash,
             session_epoch=session_epoch+1, updated_at=excluded.updated_at",
        params![hash, ts(Utc::now())],
    )?;
    forget_signed_out(c)
}

/// A new epoch ends every session, so none needs its own row. Returns the epoch.
fn forget_signed_out(c: &rusqlite::Connection) -> rusqlite::Result<i64> {
    c.execute("DELETE FROM portal_signed_out", [])?;
    Ok(read_portal_session_state(c)?.epoch)
}

pub(super) fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// Fixed-width UTC timestamp that sorts correctly as text.
pub(super) fn ts_sortable(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

pub(super) fn parse_opt(s: Option<String>) -> Option<DateTime<Utc>> {
    s.as_deref().and_then(parse_ts)
}

/// Upsert discovered rows inside `tx`, keyed by (kind, source, origin,
/// model): an existing row keeps its `first_seen_at`; every other column
/// takes the new values, except that with `keep_efforts` a row bringing no
/// efforts keeps the stored efforts and default, one bringing no speeds keeps
/// the stored speeds and default speed, and one bringing no context window
/// keeps the stored one (a writer that did not read them never clears them).
fn upsert_discovered_rows(
    tx: &rusqlite::Transaction<'_>,
    rows: &[DiscoveredModel],
    keep_efforts: bool,
) -> rusqlite::Result<()> {
    for m in rows {
        let efforts_json = if m.efforts.is_empty() {
            None
        } else {
            serde_json::to_string(&m.efforts).ok()
        };
        let speeds_json = if m.speeds.is_empty() {
            None
        } else {
            serde_json::to_string(&m.speeds).ok()
        };
        tx.execute(
            "INSERT INTO discovered_models(source_kind, source_id, model_id, display_name, image_generation, first_seen_at, last_seen_at, efforts_json, default_effort, origin, speeds_json, default_speed, context_window)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?12,?13,?14)
             ON CONFLICT(source_kind, source_id, origin, model_id) DO UPDATE SET
                display_name=excluded.display_name,
                image_generation=excluded.image_generation,
                last_seen_at=excluded.last_seen_at,
                efforts_json=CASE WHEN ?11 AND excluded.efforts_json IS NULL
                    THEN discovered_models.efforts_json ELSE excluded.efforts_json END,
                default_effort=CASE WHEN ?11 AND excluded.efforts_json IS NULL
                    THEN discovered_models.default_effort ELSE excluded.default_effort END,
                speeds_json=CASE WHEN ?11 AND excluded.speeds_json IS NULL
                    THEN discovered_models.speeds_json ELSE excluded.speeds_json END,
                default_speed=CASE WHEN ?11 AND excluded.speeds_json IS NULL
                    THEN discovered_models.default_speed ELSE excluded.default_speed END,
                context_window=CASE WHEN ?11 AND excluded.context_window IS NULL
                    THEN discovered_models.context_window ELSE excluded.context_window END",
            params![
                m.source_kind.as_str(),
                m.source_id,
                m.model_id,
                m.display_name,
                m.image_generation,
                ts_sortable(m.first_seen_at),
                ts_sortable(m.last_seen_at),
                efforts_json,
                m.default_effort,
                m.origin.as_str(),
                keep_efforts,
                speeds_json,
                m.default_speed,
                m.context_window.and_then(|w| i64::try_from(w).ok()),
            ],
        )?;
    }
    Ok(())
}

/// [`Database::insert_activity_event`] on `c`, which may be in a transaction.
pub(super) fn insert_activity(
    c: &rusqlite::Connection,
    ev: &NewActivityEvent,
) -> rusqlite::Result<i64> {
    let scrub = |s: &Option<String>| s.as_deref().map(scrub_str);
    let detail = ev.detail.as_ref().map(|d| {
        let mut d = d.clone();
        redact_json(&mut d);
        d.to_string()
    });
    c.execute(
        "INSERT INTO activity_events(ts, kind, severity, provider, account_id, model, target, summary, detail_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            ts_sortable(ev.ts),
            ev.kind.as_str(),
            ev.severity.as_str(),
            scrub(&ev.provider),
            scrub(&ev.account_id),
            scrub(&ev.model),
            scrub(&ev.target),
            scrub_str(&ev.summary),
            detail,
        ],
    )?;
    let id = c.last_insert_rowid();
    if id % ACTIVITY_PRUNE_EVERY == 0 {
        prune_activity(c, MAX_ACTIVITY_EVENTS)?;
    }
    Ok(id)
}

/// Delete all but the newest `keep` activity events (by id).
fn prune_activity(c: &rusqlite::Connection, keep: usize) -> rusqlite::Result<usize> {
    if keep == 0 {
        return c.execute("DELETE FROM activity_events", []);
    }
    c.execute(
        "DELETE FROM activity_events WHERE id < (SELECT id FROM activity_events ORDER BY id DESC LIMIT 1 OFFSET ?1)",
        params![(keep - 1) as i64],
    )
}

/// SHA-256 hex of a high-entropy token.
pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Generate a random URL-safe token with a prefix.
pub fn generate_token(prefix: &str) -> SecretString {
    let mut buf = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    SecretString::new(format!(
        "{prefix}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
    ))
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

// ---------------------------------------------------------------- session affinity

/// A persisted sticky session binding (the session only as its SHA-256 hex).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionAffinityRecord {
    pub model: String,
    pub session_hash: String,
    pub target: String,
    pub last_used: DateTime<Utc>,
}

// ---------------------------------------------------------------- accounts

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountRecord {
    pub id: String,
    pub provider: SubscriptionProvider,
    pub label: String,
    /// `pending`, `active`, `needs_signin`, `validation_required`, `error`, `disabled`.
    pub status: String,
    pub has_credential: bool,
    pub credential_expires_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub last_checked_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

// ---------------------------------------------------------------- api provider keys

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderKeyInfo {
    pub id: String,
    pub provider_id: String,
    pub hint: String,
    pub position: i64,
    pub created_at: DateTime<Utc>,
}

// ---------------------------------------------------------------- redemptions

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedemptionStatus {
    Pending,
    /// The provider call is in progress (or the process died mid-call).
    InFlight,
    Redeemed,
    Rejected,
    Ambiguous,
}

impl RedemptionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InFlight => "in_flight",
            Self::Redeemed => "redeemed",
            Self::Rejected => "rejected",
            Self::Ambiguous => "ambiguous",
        }
    }
    fn parse(s: &str) -> Self {
        match s {
            "redeemed" => Self::Redeemed,
            "rejected" => Self::Rejected,
            "ambiguous" => Self::Ambiguous,
            "in_flight" => Self::InFlight,
            _ => Self::Pending,
        }
    }
    /// Pending/in-flight/ambiguous redemptions must be retried with the same request id.
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Pending | Self::InFlight | Self::Ambiguous)
    }
}

/// Outcome of an atomic redemption claim.
#[derive(Debug, Clone, PartialEq)]
pub enum RedemptionClaim {
    /// A fresh pending row was inserted for this attempt.
    New(RedemptionRecord),
    /// An open row already existed for the grant: retry it with its request id.
    Open(RedemptionRecord),
    /// This scope was already confirmed redeemed: never send again.
    AlreadyRedeemed(RedemptionRecord),
}

impl RedemptionClaim {
    pub fn record(&self) -> &RedemptionRecord {
        match self {
            Self::New(r) | Self::Open(r) | Self::AlreadyRedeemed(r) => r,
        }
    }
}

/// Deterministic idempotency scope for a grant at a given remaining count.
pub fn redemption_scope(grant_id: &str, resets_left: u32) -> String {
    format!("rdm_{grant_id}_{resets_left}")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RedemptionRecord {
    pub request_id: String,
    pub grant_id: String,
    pub account_id: String,
    pub status: RedemptionStatus,
    pub detail: String,
    pub attempts: i64,
    pub trigger: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// How one attempt to redeem ended, and with it when that is recorded
/// ([`Database::end_redemption_attempt`]). A `redeemed` row is always final.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptEnd {
    /// It went through, whoever asked.
    Redeemed,
    /// The provider said no. That settles this attempt and those before it,
    /// not one started since: only while no other one was.
    TurnedDown,
    /// No clear answer: it may have gone through, so the row waits for one.
    /// Not when the row was turned down meanwhile and the grant is already
    /// tried under a new request id (a grant has one open row), or was
    /// redeemed under one (no later try would ever settle this row).
    Unclear,
    /// It changed nothing, which says nothing about any other attempt: only
    /// while the row is still this one's, `in_flight` with none started or
    /// ended since.
    ChangedNothing {
        /// An earlier one may have gone through: the row stays open for it.
        earlier_open: bool,
    },
}

impl AttemptEnd {
    pub fn status(self) -> RedemptionStatus {
        match self {
            Self::Redeemed => RedemptionStatus::Redeemed,
            Self::TurnedDown
            | Self::ChangedNothing {
                earlier_open: false,
            } => RedemptionStatus::Rejected,
            Self::Unclear | Self::ChangedNothing { earlier_open: true } => {
                RedemptionStatus::Ambiguous
            }
        }
    }
}

/// The columns [`redemption_row`] reads.
const REDEMPTION_COLUMNS: &str =
    "request_id, grant_id, account_id, status, detail, attempts, trigger, created_at, updated_at";

impl RedemptionRecord {
    /// The [`redemption_scope`] of its request id. `None` for an id that
    /// [`Database::claim_redemption`] did not make.
    fn scope(&self) -> Option<&str> {
        let prefix = format!("rdm_{}_", self.grant_id);
        let count = self.request_id.strip_prefix(&prefix)?;
        let digits = count.bytes().take_while(u8::is_ascii_digit).count();
        (digits > 0).then(|| &self.request_id[..prefix.len() + digits])
    }
}

/// The request id `grant_id` was redeemed under in `scope`
/// ([`redemption_scope`]), its first or a later one, if it was.
fn redeemed_in(
    t: &rusqlite::Transaction<'_>,
    grant_id: &str,
    scope: &str,
) -> rusqlite::Result<Option<String>> {
    let again = format!("{}\\_r%", escape_like(scope));
    t.query_row(
        "SELECT request_id FROM redemptions WHERE grant_id=?1 AND status='redeemed'
         AND (request_id=?2 OR request_id LIKE ?3 ESCAPE '\\')
         ORDER BY created_at DESC LIMIT 1",
        params![grant_id, scope, again],
        |r| r.get(0),
    )
    .optional()
}

/// The row `request_id`, read inside the transaction `t`.
fn redemption_in(
    t: &rusqlite::Transaction<'_>,
    request_id: &str,
) -> rusqlite::Result<Option<RedemptionRecord>> {
    let sql = format!("SELECT {REDEMPTION_COLUMNS} FROM redemptions WHERE request_id=?1");
    t.query_row(&sql, params![request_id], redemption_row)
        .optional()
}

fn redemption_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RedemptionRecord> {
    Ok(RedemptionRecord {
        request_id: r.get(0)?,
        grant_id: r.get(1)?,
        account_id: r.get(2)?,
        status: RedemptionStatus::parse(&r.get::<_, String>(3)?),
        detail: r.get(4)?,
        attempts: r.get(5)?,
        trigger: r.get(6)?,
        created_at: parse_ts(&r.get::<_, String>(7)?).unwrap_or_else(Utc::now),
        updated_at: parse_ts(&r.get::<_, String>(8)?).unwrap_or_else(Utc::now),
    })
}

// ---------------------------------------------------------------- api keys / mcp tokens

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiKeyRecord {
    pub id: String,
    pub name: String,
    pub key_hint: String,
    pub allowed_models: Vec<String>,
    pub rate_limit_rpm: Option<i64>,
    pub monthly_cap_usd: Option<f64>,
    pub spent_month: String,
    pub spent_usd: f64,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

impl ApiKeyRecord {
    pub fn allows_model(&self, model: &str) -> bool {
        self.allowed_models.is_empty() || self.allowed_models.iter().any(|m| m == model)
    }

    pub fn expired_at(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_some_and(|e| now >= e)
    }

    /// Spend for the current month (resets when the month rolls over).
    pub fn spent_this_month(&self, now: DateTime<Utc>) -> f64 {
        if self.spent_month == month_key(now) {
            self.spent_usd
        } else {
            0.0
        }
    }

    pub fn over_cap(&self, now: DateTime<Utc>) -> bool {
        self.monthly_cap_usd
            .is_some_and(|cap| self.spent_this_month(now) >= cap)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NewApiKey {
    pub name: String,
    #[serde(default)]
    pub allowed_models: Vec<String>,
    #[serde(default)]
    pub rate_limit_rpm: Option<i64>,
    #[serde(default)]
    pub monthly_cap_usd: Option<f64>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpScope {
    ReadOnly,
    Admin,
}

impl McpScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            McpScope::ReadOnly => "read_only",
            McpScope::Admin => "admin",
        }
    }
    pub fn parse(s: &str) -> CoreResult<Self> {
        match s {
            "read_only" => Ok(McpScope::ReadOnly),
            "admin" => Ok(McpScope::Admin),
            other => Err(CoreError::Invalid(format!("unknown mcp scope `{other}`"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpTokenRecord {
    pub id: String,
    pub name: String,
    pub token_hint: String,
    pub scope: McpScope,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// Raw `quota_buckets` row: key, used_pct, resets_at, allowance, independent,
/// eligible, reason, when the reading was requested (`updated_at`).
type BucketRow = (
    String,
    f64,
    Option<String>,
    Option<f64>,
    bool,
    bool,
    Option<String>,
    Option<String>,
);

pub(super) fn insert_error(c: &rusqlite::Connection, e: &ErrorEvent) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO error_events(ts, provenance, model, target, status, kind, message, client, session_source) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            ts(e.ts),
            e.provenance.as_str(),
            e.model,
            e.target,
            e.status.map(i64::from),
            e.kind,
            e.message,
            e.client.map(|f| f.as_str()),
            e.session_source.map(|s| s.as_str()),
        ],
    )?;
    Ok(())
}

/// Insert `events` in one transaction that takes the write lock up front.
fn write_errors(c: &mut rusqlite::Connection, events: &[ErrorEvent]) -> rusqlite::Result<()> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for e in events {
        insert_error(&tx, e)?;
    }
    tx.commit()
}

/// Add one request to its hour's rollup.
pub(super) fn add_usage(c: &rusqlite::Connection, rec: &UsageRecord) -> rusqlite::Result<()> {
    let hour = ts(rec.hour());
    c.execute(
        "INSERT INTO usage_rollups(hour, model, target, requests, input_tokens, output_tokens, reasoning_tokens,
           cache_read_tokens, cache_write_tokens, api_equiv_usd, actual_api_usd, bucket_delta_pct)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
         ON CONFLICT(hour, model, target) DO UPDATE SET
           requests=requests+excluded.requests,
           input_tokens=input_tokens+excluded.input_tokens,
           output_tokens=output_tokens+excluded.output_tokens,
           reasoning_tokens=reasoning_tokens+excluded.reasoning_tokens,
           cache_read_tokens=cache_read_tokens+excluded.cache_read_tokens,
           cache_write_tokens=cache_write_tokens+excluded.cache_write_tokens,
           api_equiv_usd=api_equiv_usd+excluded.api_equiv_usd,
           actual_api_usd=actual_api_usd+excluded.actual_api_usd,
           bucket_delta_pct=bucket_delta_pct+excluded.bucket_delta_pct",
        params![
            hour,
            rec.model,
            rec.target,
            rec.requests as i64,
            rec.input_tokens as i64,
            rec.output_tokens as i64,
            rec.reasoning_tokens as i64,
            rec.cache_read_tokens as i64,
            rec.cache_write_tokens as i64,
            rec.api_equiv_usd,
            rec.actual_api_usd,
            rec.bucket_delta_pct
        ],
    )?;
    Ok(())
}

/// Add spend to a key's monthly counter.
pub(super) fn add_spend(
    c: &rusqlite::Connection,
    key_id: &str,
    usd: f64,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE api_keys SET
           spent_usd = CASE WHEN spent_month=?2 THEN spent_usd + ?3 ELSE ?3 END,
           spent_month = ?2
         WHERE id=?1",
        params![key_id, month_key(now), usd],
    )?;
    Ok(())
}

/// Write the binding changes `table` collected, in one transaction. They are
/// taken and, on an error, put back while this holds the connection, so of
/// two flushes the later one never writes the older state of a binding.
pub(super) fn write_bindings(
    c: &mut rusqlite::Connection,
    table: &AffinityTable,
) -> rusqlite::Result<usize> {
    let changes = table.take_changes();
    let written = c.transaction().and_then(|tx| {
        apply_affinity(&tx, &changes)?;
        tx.commit()
    });
    if written.is_err() {
        table.requeue(&changes);
    }
    written.map(|()| changes.len())
}

fn apply_affinity(c: &rusqlite::Connection, changes: &[AffinityChange]) -> rusqlite::Result<()> {
    for ch in changes {
        match ch {
            AffinityChange::Upsert {
                model,
                session_hash,
                target,
                last_used,
            } => {
                c.execute(
                    "INSERT INTO session_affinity(model, session_hash, target, last_used_at) VALUES (?1,?2,?3,?4)
                     ON CONFLICT(model, session_hash) DO UPDATE SET target=excluded.target, last_used_at=excluded.last_used_at",
                    params![model, session_hash, target, ts_sortable(*last_used)],
                )?;
            }
            AffinityChange::Remove {
                model,
                session_hash,
            } => {
                c.execute(
                    "DELETE FROM session_affinity WHERE model=?1 AND session_hash=?2",
                    params![model, session_hash],
                )?;
            }
        }
    }
    Ok(())
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('_', "\\_")
        .replace('%', "\\%")
}

pub fn month_key(t: DateTime<Utc>) -> String {
    format!("{:04}-{:02}", t.year(), t.month())
}

impl Database {
    // ------------------------------------------------------------ accounts

    pub fn upsert_account(
        &self,
        id: &str,
        provider: SubscriptionProvider,
        label: &str,
        status: &str,
    ) -> CoreResult<()> {
        let now = ts(Utc::now());
        self.with(|c| {
            c.execute(
                "INSERT INTO accounts(id, provider, label, status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                 ON CONFLICT(id) DO UPDATE SET provider=excluded.provider, label=excluded.label,
                   status=excluded.status, updated_at=excluded.updated_at",
                params![id, provider.as_str(), label, status, now],
            )
        })?;
        Ok(())
    }

    /// Make sure `id` has a stored row, refreshing its provider and label but
    /// never its status (a new row starts `pending`).
    pub fn ensure_account(
        &self,
        id: &str,
        provider: SubscriptionProvider,
        label: &str,
    ) -> CoreResult<()> {
        let now = ts(Utc::now());
        self.with(|c| {
            c.execute(
                "INSERT INTO accounts(id, provider, label, status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'pending', ?4, ?4)
                 ON CONFLICT(id) DO UPDATE SET provider=excluded.provider, label=excluded.label,
                   updated_at=excluded.updated_at",
                params![id, provider.as_str(), label, now],
            )
        })?;
        Ok(())
    }

    /// Set an account's status and last error. Returns the status it had
    /// before, read under the same connection lock as the write, so two
    /// writers racing on one account never both see the old status.
    pub fn set_account_status(
        &self,
        id: &str,
        status: &str,
        last_error: Option<&str>,
    ) -> CoreResult<String> {
        self.swap_account_status(id, status, Some(last_error))
    }

    /// [`Database::set_account_status`], leaving the last error as it is.
    pub fn set_account_status_keeping_error(&self, id: &str, status: &str) -> CoreResult<String> {
        self.swap_account_status(id, status, None)
    }

    fn swap_account_status(
        &self,
        id: &str,
        status: &str,
        last_error: Option<Option<&str>>,
    ) -> CoreResult<String> {
        let now = ts(Utc::now());
        let prior = self.with(|c| {
            let prior: Option<String> = c
                .query_row(
                    "SELECT status FROM accounts WHERE id=?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?;
            if prior.is_some() {
                match last_error {
                    Some(err) => c.execute(
                        "UPDATE accounts SET status=?2, last_error=?3, last_checked_at=?4, updated_at=?4 WHERE id=?1",
                        params![id, status, err, now],
                    )?,
                    None => c.execute(
                        "UPDATE accounts SET status=?2, last_checked_at=?3, updated_at=?3 WHERE id=?1",
                        params![id, status, now],
                    )?,
                };
            }
            Ok(prior)
        })?;
        prior.ok_or_else(|| CoreError::NotFound(format!("account `{id}`")))
    }

    /// Note that a check of `id` failed with `error`: its status becomes
    /// `error`. A stored `needs_signin` or `validation_required` stays, with
    /// its last error: the failure says nothing about it, and after a restart
    /// only the stored status keeps the account out of routing.
    pub fn set_account_check_failed(&self, id: &str, error: &str) -> CoreResult<()> {
        let now = ts(Utc::now());
        // One statement: each CASE sees the row as it was.
        let n = self.with(|c| {
            c.execute(
                "UPDATE accounts SET
                   status = CASE WHEN status IN ('needs_signin', 'validation_required')
                     THEN status ELSE 'error' END,
                   last_error = CASE WHEN status IN ('needs_signin', 'validation_required')
                     THEN last_error ELSE ?2 END,
                   last_checked_at=?3, updated_at=?3 WHERE id=?1",
                params![id, error, now],
            )
        })?;
        if n == 0 {
            return Err(CoreError::NotFound(format!("account `{id}`")));
        }
        Ok(())
    }

    /// End the `needs_signin` of `id` that was stored for `reason`: back to
    /// `pending`, without an error, as after a sign-in. Any other status, and
    /// a block stored for another reason or for none, stays. Whether it ended
    /// one.
    pub fn lift_signin_block(&self, id: &str, reason: &str) -> CoreResult<bool> {
        let now = ts(Utc::now());
        let n = self.with(|c| {
            c.execute(
                "UPDATE accounts SET status='pending', last_error=NULL, updated_at=?3
                 WHERE id=?1 AND status='needs_signin' AND last_error=?2",
                params![id, reason, now],
            )
        })?;
        Ok(n > 0)
    }

    /// Rename an account's stored row, leaving its status, last error,
    /// credential and check time alone. Returns `false` when no row exists yet
    /// (the config entry is the source of truth for the label).
    pub fn set_account_label(&self, id: &str, label: &str) -> CoreResult<bool> {
        let now = ts(Utc::now());
        let n = self.with(|c| {
            c.execute(
                "UPDATE accounts SET label=?2, updated_at=?3 WHERE id=?1",
                params![id, label, now],
            )
        })?;
        Ok(n > 0)
    }

    pub fn set_account_credential(
        &self,
        vault: &Vault,
        id: &str,
        secret: &SecretString,
        expires_at: Option<DateTime<Utc>>,
    ) -> CoreResult<()> {
        let blob = vault.seal(id, SecretKind::AccountCredential, secret)?;
        let now = ts(Utc::now());
        let n = self.with(|c| {
            c.execute(
                "UPDATE accounts SET credential_ct=?2, credential_expires_at=?3, updated_at=?4 WHERE id=?1",
                params![id, blob, expires_at.map(ts), now],
            )
        })?;
        if n == 0 {
            return Err(CoreError::NotFound(format!("account `{id}`")));
        }
        Ok(())
    }

    /// Decrypt an account credential. For executors only; never return over APIs.
    pub fn account_credential_secret(
        &self,
        vault: &Vault,
        id: &str,
    ) -> CoreResult<Option<SecretString>> {
        let blob: Option<Vec<u8>> = self
            .with(|c| {
                c.query_row(
                    "SELECT credential_ct FROM accounts WHERE id=?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()
            })?
            .flatten();
        blob.map(|b| vault.open(id, SecretKind::AccountCredential, &b))
            .transpose()
    }

    fn map_account(r: &rusqlite::Row<'_>) -> rusqlite::Result<(AccountRecord, String)> {
        let provider: String = r.get(1)?;
        Ok((
            AccountRecord {
                id: r.get(0)?,
                provider: SubscriptionProvider::Codex,
                label: r.get(2)?,
                status: r.get(3)?,
                has_credential: r.get::<_, Option<Vec<u8>>>(4)?.is_some(),
                credential_expires_at: parse_opt(r.get(5)?),
                last_error: r.get(6)?,
                last_checked_at: parse_opt(r.get(7)?),
                created_at: parse_ts(&r.get::<_, String>(8)?).unwrap_or_else(Utc::now),
                updated_at: parse_ts(&r.get::<_, String>(9)?).unwrap_or_else(Utc::now),
            },
            provider,
        ))
    }

    const ACCOUNT_COLS: &'static str = "id, provider, label, status, credential_ct, credential_expires_at, last_error, last_checked_at, created_at, updated_at";

    pub fn get_account(&self, id: &str) -> CoreResult<Option<AccountRecord>> {
        let row = self.with(|c| {
            c.query_row(
                &format!("SELECT {} FROM accounts WHERE id=?1", Self::ACCOUNT_COLS),
                params![id],
                Self::map_account,
            )
            .optional()
        })?;
        row.map(|(mut rec, p)| {
            rec.provider = p.parse()?;
            Ok(rec)
        })
        .transpose()
    }

    pub fn list_accounts(&self) -> CoreResult<Vec<AccountRecord>> {
        let rows = self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {} FROM accounts ORDER BY id",
                Self::ACCOUNT_COLS
            ))?;
            let it = st.query_map([], Self::map_account)?;
            it.collect::<rusqlite::Result<Vec<_>>>()
        })?;
        rows.into_iter()
            .map(|(mut rec, p)| {
                rec.provider = p.parse()?;
                Ok(rec)
            })
            .collect()
    }

    /// Remove an account and wipe its vault entry, buckets, grants and
    /// routing priority.
    pub fn delete_account(&self, id: &str) -> CoreResult<bool> {
        let (removed, grants) = self.tx(|t| {
            t.execute("DELETE FROM quota_buckets WHERE account_id=?1", params![id])?;
            let grants = t.execute("DELETE FROM banked_grants WHERE account_id=?1", params![id])?;
            t.execute("DELETE FROM account_meta WHERE account_id=?1", params![id])?;
            t.execute(
                "DELETE FROM account_health WHERE account_id=?1",
                params![id],
            )?;
            t.execute(
                "DELETE FROM account_routing_priorities WHERE account_id=?1",
                params![id],
            )?;
            t.execute(
                "UPDATE accounts SET credential_ct=NULL WHERE id=?1",
                params![id],
            )?;
            Ok((
                t.execute("DELETE FROM accounts WHERE id=?1", params![id])? > 0,
                grants,
            ))
        })?;
        if grants > 0 {
            self.bump_grants_revision();
        }
        Ok(removed)
    }

    // ------------------------------------------------------------ account meta

    /// Store a non-secret per-account value (e.g. a provider organization id).
    pub fn set_account_meta(&self, account_id: &str, key: &str, value: &str) -> CoreResult<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO account_meta(account_id, meta_key, meta_value, updated_at) VALUES (?1,?2,?3,?4)
                 ON CONFLICT(account_id, meta_key) DO UPDATE SET meta_value=excluded.meta_value, updated_at=excluded.updated_at",
                params![account_id, key, value, ts(Utc::now())],
            )
        })?;
        Ok(())
    }

    /// Store `(account_id, value)` pairs under meta `key` in one transaction,
    /// only while this handle owns the data directory
    /// ([`Database::while_owner`]): after a hot swap handed it over, the
    /// draining process stores nothing, so it never overwrites what the new
    /// one stored. An account without a stored row (just removed) is left
    /// out. Returns the accounts stored.
    pub fn set_owned_account_meta(
        &self,
        key: &str,
        values: &[(String, String)],
    ) -> CoreResult<BTreeSet<String>> {
        let now = ts(Utc::now());
        self.while_owner(|| {
            self.tx_immediate(|t| {
                let mut st = t.prepare(
                    "INSERT INTO account_meta(account_id, meta_key, meta_value, updated_at)
                     SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM accounts WHERE id=?1)
                     ON CONFLICT(account_id, meta_key) DO UPDATE SET meta_value=excluded.meta_value, updated_at=excluded.updated_at",
                )?;
                let mut stored = BTreeSet::new();
                for (id, value) in values {
                    if st.execute(params![id, key, value, now])? > 0 {
                        stored.insert(id.clone());
                    }
                }
                Ok(stored)
            })
        })
        .unwrap_or_else(|| Ok(BTreeSet::new()))
    }

    pub fn account_meta(&self, account_id: &str, key: &str) -> CoreResult<Option<String>> {
        self.with(|c| {
            c.query_row(
                "SELECT meta_value FROM account_meta WHERE account_id=?1 AND meta_key=?2",
                params![account_id, key],
                |r| r.get(0),
            )
            .optional()
        })
    }

    /// Every `(account_id, value)` stored under meta `key`, by account id.
    pub fn list_account_meta_by_key(&self, key: &str) -> CoreResult<Vec<(String, String)>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT account_id, meta_value FROM account_meta WHERE meta_key=?1 ORDER BY account_id",
            )?;
            let it = st.query_map(params![key], |r| Ok((r.get(0)?, r.get(1)?)))?;
            it.collect()
        })
    }

    /// Remove one per-account value (a no-op when it is not set).
    pub fn delete_account_meta(&self, account_id: &str, key: &str) -> CoreResult<()> {
        self.with(|c| {
            c.execute(
                "DELETE FROM account_meta WHERE account_id=?1 AND meta_key=?2",
                params![account_id, key],
            )
        })?;
        Ok(())
    }

    // ------------------------------------------------------------ api providers

    pub fn upsert_api_provider_meta(
        &self,
        id: &str,
        dialect: &str,
        base_url: &str,
    ) -> CoreResult<()> {
        let now = ts(Utc::now());
        self.with(|c| {
            c.execute(
                "INSERT INTO api_providers(id, dialect, base_url, created_at, updated_at) VALUES (?1,?2,?3,?4,?4)
                 ON CONFLICT(id) DO UPDATE SET dialect=excluded.dialect, base_url=excluded.base_url, updated_at=excluded.updated_at",
                params![id, dialect, base_url, now],
            )
        })?;
        Ok(())
    }

    pub fn delete_api_provider(&self, id: &str) -> CoreResult<()> {
        self.tx(|t| {
            t.execute(
                "DELETE FROM api_provider_keys WHERE provider_id=?1",
                params![id],
            )?;
            t.execute("DELETE FROM api_providers WHERE id=?1", params![id])?;
            Ok(())
        })
    }

    /// Store a provider key (deduplicated by fingerprint). Returns display info only.
    pub fn add_api_provider_key(
        &self,
        vault: &Vault,
        provider_id: &str,
        key: &SecretString,
    ) -> CoreResult<ProviderKeyInfo> {
        if key.is_empty() {
            return Err(CoreError::Invalid("api key must not be empty".into()));
        }
        let fingerprint = hash_token(key.expose())[..16].to_string();
        if let Some(existing) = self
            .list_api_provider_keys(provider_id)?
            .into_iter()
            .find(|k| k.id.ends_with(&fingerprint))
        {
            return Ok(existing);
        }
        let id = format!("pk_{provider_id}_{fingerprint}");
        let blob = vault.seal(&id, SecretKind::ApiProviderKey, key)?;
        let hint = key.hint();
        let now = Utc::now();
        let position: i64 = self.with(|c| {
            c.query_row(
                "SELECT COALESCE(MAX(position)+1, 0) FROM api_provider_keys WHERE provider_id=?1",
                params![provider_id],
                |r| r.get(0),
            )
        })?;
        self.with(|c| {
            c.execute(
                "INSERT INTO api_provider_keys(id, provider_id, key_ct, key_hint, fingerprint, position, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![id, provider_id, blob, hint, fingerprint, position, ts(now)],
            )
        })?;
        Ok(ProviderKeyInfo {
            id,
            provider_id: provider_id.to_string(),
            hint,
            position,
            created_at: now,
        })
    }

    pub fn list_api_provider_keys(&self, provider_id: &str) -> CoreResult<Vec<ProviderKeyInfo>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT id, provider_id, key_hint, position, created_at FROM api_provider_keys
                 WHERE provider_id=?1 ORDER BY position",
            )?;
            let it = st.query_map(params![provider_id], |r| {
                Ok(ProviderKeyInfo {
                    id: r.get(0)?,
                    provider_id: r.get(1)?,
                    hint: r.get(2)?,
                    position: r.get(3)?,
                    created_at: parse_ts(&r.get::<_, String>(4)?).unwrap_or_else(Utc::now),
                })
            })?;
            it.collect()
        })
    }

    /// Decrypt every key of a provider, in position order. Executors only.
    pub fn api_provider_key_secrets(
        &self,
        vault: &Vault,
        provider_id: &str,
    ) -> CoreResult<Vec<(String, SecretString)>> {
        let rows: Vec<(String, Vec<u8>)> = self.with(|c| {
            let mut st = c.prepare(
                "SELECT id, key_ct FROM api_provider_keys WHERE provider_id=?1 ORDER BY position",
            )?;
            let it = st.query_map(params![provider_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            it.collect()
        })?;
        rows.into_iter()
            .map(|(id, blob)| {
                let s = vault.open(&id, SecretKind::ApiProviderKey, &blob)?;
                Ok((id, s))
            })
            .collect()
    }

    pub fn delete_api_provider_key(&self, key_id: &str) -> CoreResult<bool> {
        Ok(self
            .with(|c| c.execute("DELETE FROM api_provider_keys WHERE id=?1", params![key_id]))?
            > 0)
    }

    // ------------------------------------------------------------ model routes

    pub fn save_model_route(&self, route: &ModelRoute) -> CoreResult<()> {
        let json = serde_json::to_string(route)?;
        self.with(|c| {
            c.execute(
                "INSERT INTO model_routes(model, route_json, updated_at) VALUES (?1,?2,?3)
                 ON CONFLICT(model) DO UPDATE SET route_json=excluded.route_json, updated_at=excluded.updated_at",
                params![route.model, json, ts(Utc::now())],
            )
        })?;
        Ok(())
    }

    pub fn delete_model_route(&self, model: &str) -> CoreResult<bool> {
        Ok(
            self.with(|c| c.execute("DELETE FROM model_routes WHERE model=?1", params![model]))?
                > 0,
        )
    }

    pub fn list_model_routes(&self) -> CoreResult<Vec<ModelRoute>> {
        let rows: Vec<String> = self.with(|c| {
            let mut st = c.prepare("SELECT route_json FROM model_routes ORDER BY model")?;
            let it = st.query_map([], |r| r.get(0))?;
            it.collect()
        })?;
        rows.iter().map(|j| Ok(serde_json::from_str(j)?)).collect()
    }

    // ------------------------------------------------------------ quota buckets

    /// [`Self::save_poll_buckets`] for the newest poll there was, as of now.
    pub fn save_buckets(
        &self,
        account_id: &str,
        buckets: &[QuotaBucket],
        read_at: DateTime<Utc>,
    ) -> CoreResult<()> {
        self.save_poll_buckets(account_id, buckets, read_at, Utc::now(), true)
    }

    /// Replace the account's stored windows with `buckets`, read by a poll
    /// sent at `read_at`: when its answer was applied would make old numbers
    /// look newer than a banked reset. A window that poll kept from storage
    /// ([`QuotaBucket::stored_at`]) keeps the time it was read.
    ///
    /// A stored window read later stays as it is, unless that time lies after
    /// `now` (the clock was set back). A poll older than one stored before
    /// (or than one applied before: `newest` false) only updates windows
    /// still stored: it neither adds nor drops any, as in
    /// [`crate::quota::AccountQuota::take_poll`].
    ///
    /// Stores nothing once the data directory was handed to a new process
    /// ([`Database::while_owner`]): a poll the old one still had in flight
    /// never replaces what the new one read.
    pub fn save_poll_buckets(
        &self,
        account_id: &str,
        buckets: &[QuotaBucket],
        read_at: DateTime<Utc>,
        now: DateTime<Utc>,
        newest: bool,
    ) -> CoreResult<()> {
        self.while_owner(|| self.tx(|t| {
            let stored: std::collections::HashMap<String, Option<DateTime<Utc>>> = t
                .prepare("SELECT bucket_key, updated_at FROM quota_buckets WHERE account_id=?1")?
                .query_map(params![account_id], |r| Ok((r.get(0)?, parse_opt(r.get(1)?))))?
                .collect::<rusqlite::Result<_>>()?;
            let newest = newest && !stored.values().any(|t| newer_reading(*t, read_at, now));
            let mut read = Vec::new();
            for b in buckets {
                let at = b.stored_at.map_or(read_at, |t| t.min(read_at));
                read.push((b.key.to_string(), at, b));
            }
            let kept = |key: &str, at| stored.get(key).is_some_and(|t| newer_reading(*t, at, now));
            for key in stored.keys().filter(|_| newest) {
                if !read.iter().any(|(k, at, _)| k == key && kept(k, *at)) {
                    t.execute(
                        "DELETE FROM quota_buckets WHERE account_id=?1 AND bucket_key=?2",
                        params![account_id, key],
                    )?;
                }
            }
            for (key, at, b) in &read {
                if kept(key, *at) || !newest && !stored.contains_key(key) {
                    continue;
                }
                t.execute(
                    "INSERT OR REPLACE INTO quota_buckets(account_id, bucket_key, used_pct, resets_at, allowance_of_weekly,
                       independent, eligible, ineligible_reason, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![
                        account_id,
                        key,
                        b.used_pct,
                        b.resets_at.map(ts),
                        b.allowance_of_weekly,
                        b.independent,
                        b.eligible,
                        b.ineligible_reason,
                        ts(*at)
                    ],
                )?;
            }
            Ok(())
        }))
        .unwrap_or(Ok(()))
    }

    /// The account's stored windows, each with the time it was read
    /// ([`QuotaBucket::stored_at`]; an unreadable time counts as long ago).
    pub fn load_buckets(&self, account_id: &str) -> CoreResult<Vec<QuotaBucket>> {
        let rows: Vec<BucketRow> = self.with(|c| {
            let mut st = c.prepare(
                "SELECT bucket_key, used_pct, resets_at, allowance_of_weekly, independent, eligible, ineligible_reason, updated_at
                 FROM quota_buckets WHERE account_id=?1 ORDER BY bucket_key",
            )?;
            let it = st.query_map(params![account_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
            })?;
            it.collect()
        })?;
        rows.into_iter()
            .map(|(k, used, resets, allow, indep, elig, reason, read_at)| {
                Ok(QuotaBucket {
                    key: k.parse::<BucketKey>()?,
                    used_pct: used,
                    resets_at: parse_opt(resets),
                    allowance_of_weekly: allow,
                    independent: indep,
                    eligible: elig,
                    ineligible_reason: reason,
                    // Estimates never enter the quota graph, so never storage.
                    estimated: false,
                    // Only polls are stored, never the router's guesses.
                    reset_guessed: false,
                    stored_at: Some(parse_opt(read_at).unwrap_or(DateTime::UNIX_EPOCH)),
                    requested_at: None,
                })
            })
            .collect()
    }

    // ------------------------------------------------------------ banked grants

    /// Replace the full grant set reported for an account. A set that
    /// differs from the stored one bumps [`Database::grants_revision`].
    pub fn save_grants(&self, account_id: &str, grants: &[BankedGrant]) -> CoreResult<()> {
        let now = ts(Utc::now());
        let encoded: Vec<(String, String, String)> = grants
            .iter()
            .map(|g| {
                Ok((
                    g.id.clone(),
                    g.provider.as_str().to_string(),
                    serde_json::to_string(g)?,
                ))
            })
            .collect::<CoreResult<_>>()?;
        // What the rows will hold (a repeated id: its last entry wins, as
        // with INSERT OR REPLACE).
        let next: std::collections::BTreeMap<&str, (&str, &str)> = encoded
            .iter()
            .map(|(id, p, j)| (id.as_str(), (p.as_str(), j.as_str())))
            .collect();
        let changed = self.tx(|t| {
            let before: std::collections::BTreeMap<String, (String, String)> = {
                let mut st = t.prepare(
                    "SELECT id, provider, grant_json FROM banked_grants WHERE account_id=?1",
                )?;
                st.query_map(params![account_id], |r| {
                    Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?)))
                })?
                .collect::<rusqlite::Result<_>>()?
            };
            t.execute("DELETE FROM banked_grants WHERE account_id=?1", params![account_id])?;
            for (id, provider, json) in &encoded {
                t.execute(
                    "INSERT OR REPLACE INTO banked_grants(id, account_id, provider, grant_json, updated_at) VALUES (?1,?2,?3,?4,?5)",
                    params![id, account_id, provider, json, now],
                )?;
            }
            Ok(before.len() != next.len()
                || before.iter().any(|(id, (p, j))| {
                    next.get(id.as_str()) != Some(&(p.as_str(), j.as_str()))
                }))
        })?;
        if changed {
            self.bump_grants_revision();
        }
        Ok(())
    }

    pub fn list_grants(&self) -> CoreResult<Vec<BankedGrant>> {
        let rows: Vec<String> = self.with(|c| {
            let mut st =
                c.prepare("SELECT grant_json FROM banked_grants ORDER BY account_id, id")?;
            let it = st.query_map([], |r| r.get(0))?;
            it.collect()
        })?;
        rows.iter().map(|j| Ok(serde_json::from_str(j)?)).collect()
    }

    /// The stored grants that can still be used: without those already
    /// confirmed redeemed at the count they are listed with, by the rule of
    /// [`Self::claim_redemption`], which never sends one again. They stay
    /// stored until a poll no longer lists them, so also while a list does
    /// not load.
    pub fn list_unused_grants(&self) -> CoreResult<Vec<BankedGrant>> {
        let mut grants = self.list_grants()?;
        let redeemed: Vec<(String, String)> = self.with(|c| {
            let mut st = c.prepare(
                "SELECT grant_id, request_id FROM redemptions WHERE status='redeemed'
                 AND grant_id IN (SELECT id FROM banked_grants)",
            )?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
        })?;
        grants.retain(|g| {
            let scope = redemption_scope(&g.id, g.resets_left);
            let again = format!("{scope}_r");
            !redeemed
                .iter()
                .any(|(grant, id)| *grant == g.id && (*id == scope || id.starts_with(&again)))
        });
        Ok(grants)
    }

    /// The ids of the grants stored for `account_id` that have not expired at
    /// `now`, also of one that cannot be read.
    pub fn unexpired_grant_ids(
        &self,
        account_id: &str,
        now: DateTime<Utc>,
    ) -> CoreResult<Vec<String>> {
        let rows: Vec<(String, String)> = self.with(|c| {
            let mut st =
                c.prepare("SELECT id, grant_json FROM banked_grants WHERE account_id=?1")?;
            st.query_map(params![account_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })?;
        let expired = |json: &str| {
            let grant = serde_json::from_str::<BankedGrant>(json).ok();
            grant.and_then(|g| g.expires_at).is_some_and(|e| e <= now)
        };
        let live = rows.into_iter().filter(|(_, json)| !expired(json));
        Ok(live.map(|(id, _)| id).collect())
    }

    /// How many grants are stored for `account_id`.
    pub fn count_grants(&self, account_id: &str) -> CoreResult<usize> {
        self.with(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM banked_grants WHERE account_id=?1",
                params![account_id],
                |r| r.get::<_, i64>(0),
            )
        })
        .map(|n| n as usize)
    }

    pub fn get_grant(&self, id: &str) -> CoreResult<Option<BankedGrant>> {
        let row: Option<String> = self.with(|c| {
            c.query_row(
                "SELECT grant_json FROM banked_grants WHERE id=?1",
                params![id],
                |r| r.get(0),
            )
            .optional()
        })?;
        row.map(|j| Ok(serde_json::from_str(&j)?)).transpose()
    }

    // ------------------------------------------------------------ usage rollups

    pub fn record_usage(&self, rec: &UsageRecord) -> CoreResult<()> {
        if let Some(until) = self.exit_wait() {
            self.write_exiting(ExitWrite::Usage(rec.clone()), until);
            return Ok(());
        }
        self.with(|c| add_usage(c, rec))
    }

    pub fn usage_since(&self, since: DateTime<Utc>) -> CoreResult<Vec<UsageRollup>> {
        let since_hour = ts(crate::usage::floor_hour(since));
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT hour, model, target, requests, input_tokens, output_tokens, reasoning_tokens,
                   cache_read_tokens, cache_write_tokens, api_equiv_usd, actual_api_usd, bucket_delta_pct
                 FROM usage_rollups WHERE hour >= ?1 ORDER BY hour, model, target",
            )?;
            let it = st.query_map(params![since_hour], |r| {
                Ok(UsageRollup {
                    hour: parse_ts(&r.get::<_, String>(0)?).unwrap_or_else(Utc::now),
                    model: r.get(1)?,
                    target: r.get(2)?,
                    requests: r.get::<_, i64>(3)? as u64,
                    input_tokens: r.get::<_, i64>(4)? as u64,
                    output_tokens: r.get::<_, i64>(5)? as u64,
                    reasoning_tokens: r.get::<_, i64>(6)? as u64,
                    cache_read_tokens: r.get::<_, i64>(7)? as u64,
                    cache_write_tokens: r.get::<_, i64>(8)? as u64,
                    api_equiv_usd: r.get(9)?,
                    actual_api_usd: r.get(10)?,
                    bucket_delta_pct: r.get(11)?,
                })
            })?;
            it.collect()
        })
    }

    /// Paid API spend for a target since `since` (spend-cap enforcement).
    pub fn api_spend_since(&self, target: &str, since: DateTime<Utc>) -> CoreResult<f64> {
        let since_hour = ts(crate::usage::floor_hour(since));
        self.with(|c| {
            c.query_row(
                "SELECT COALESCE(SUM(actual_api_usd), 0) FROM usage_rollups WHERE target=?1 AND hour >= ?2",
                params![target, since_hour],
                |r| r.get(0),
            )
        })
    }

    // ------------------------------------------------------------ thought signatures

    pub fn put_signature(&self, family: &str, key: &str, signature: &str) -> CoreResult<()> {
        self.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO thought_signatures(family, sig_key, signature, created_at) VALUES (?1,?2,?3,?4)",
                params![family, key, signature, ts(Utc::now())],
            )
        })?;
        Ok(())
    }

    pub fn get_signature(&self, family: &str, key: &str) -> CoreResult<Option<String>> {
        self.with(|c| {
            c.query_row(
                "SELECT signature FROM thought_signatures WHERE family=?1 AND sig_key=?2",
                params![family, key],
                |r| r.get(0),
            )
            .optional()
        })
    }

    pub fn delete_signature(&self, family: &str, key: &str) -> CoreResult<()> {
        self.with(|c| {
            c.execute(
                "DELETE FROM thought_signatures WHERE family=?1 AND sig_key=?2",
                params![family, key],
            )
        })?;
        Ok(())
    }

    /// Every persisted `(family, signature)` captured for `key` across the
    /// given families: one statement (one connection lock), resolved through
    /// the `(family, sig_key)` primary key.
    pub fn signatures_for_key(
        &self,
        families: &[&str],
        key: &str,
    ) -> CoreResult<Vec<(String, String)>> {
        if families.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = (0..families.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT family, signature FROM thought_signatures WHERE sig_key=?1 AND family IN ({placeholders})"
        );
        self.with(|c| {
            let mut stmt = c.prepare_cached(&sql)?;
            let args = std::iter::once(key).chain(families.iter().copied());
            let rows = stmt.query_map(rusqlite::params_from_iter(args), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            let out: rusqlite::Result<Vec<_>> = rows.collect();
            out
        })
    }

    pub fn prune_signatures(&self, older_than: DateTime<Utc>) -> CoreResult<usize> {
        self.with(|c| c.execute(PRUNE_SIGNATURES, params![ts(older_than)]))
    }

    // ------------------------------------------------------------ session affinity

    /// Insert or refresh one hashed session binding.
    pub fn upsert_session_affinity(
        &self,
        model: &str,
        session_hash: &str,
        target: &str,
        last_used: DateTime<Utc>,
    ) -> CoreResult<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO session_affinity(model, session_hash, target, last_used_at) VALUES (?1,?2,?3,?4)
                 ON CONFLICT(model, session_hash) DO UPDATE SET target=excluded.target, last_used_at=excluded.last_used_at",
                params![model, session_hash, target, ts_sortable(last_used)],
            )
        })?;
        Ok(())
    }

    pub fn delete_session_affinity(&self, model: &str, session_hash: &str) -> CoreResult<bool> {
        Ok(self.with(|c| {
            c.execute(
                "DELETE FROM session_affinity WHERE model=?1 AND session_hash=?2",
                params![model, session_hash],
            )
        })? > 0)
    }

    /// Bindings used at or after `since`.
    pub fn load_session_affinity(
        &self,
        since: DateTime<Utc>,
    ) -> CoreResult<Vec<SessionAffinityRecord>> {
        let rows: Vec<(String, String, String, String)> = self.with(|c| {
            let mut st = c.prepare(
                "SELECT model, session_hash, target, last_used_at FROM session_affinity
                 WHERE last_used_at >= ?1 ORDER BY last_used_at",
            )?;
            let rows = st.query_map(params![ts_sortable(since)], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
            rows.collect()
        })?;
        Ok(rows
            .into_iter()
            .filter_map(|(model, session_hash, target, at)| {
                Some(SessionAffinityRecord {
                    model,
                    session_hash,
                    target,
                    last_used: parse_ts(&at)?,
                })
            })
            .collect())
    }

    /// Load bindings used within `ttl` of `now` into `table`. Returns how many.
    pub fn restore_session_affinity(
        &self,
        table: &AffinityTable,
        now: DateTime<Utc>,
        ttl: chrono::Duration,
    ) -> CoreResult<usize> {
        let rows = self.load_session_affinity(now - ttl)?;
        for r in &rows {
            table.restore(&r.model, &r.session_hash, &r.target, r.last_used);
        }
        Ok(rows.len())
    }

    /// Write the binding changes `table` collected since the last flush.
    /// Returns how many were written. On error the changes go back into the
    /// table, so the next flush retries them (no upsert or removal is lost).
    pub fn flush_session_affinity(&self, table: &AffinityTable) -> CoreResult<usize> {
        if !table.has_changes() {
            return Ok(0);
        }
        Ok(match self.exit_wait() {
            Some(until) => self.write_by(until, |c| write_bindings(c, table)),
            None => write_bindings(&mut self.conn.lock(), table),
        }?)
    }

    /// Delete bindings last used before `older_than`.
    pub fn prune_session_affinity(&self, older_than: DateTime<Utc>) -> CoreResult<usize> {
        self.with(|c| {
            c.execute(
                "DELETE FROM session_affinity WHERE last_used_at < ?1",
                params![ts_sortable(older_than)],
            )
        })
    }

    // ------------------------------------------------------------ discovered models

    /// Insert or refresh discovered rows in one transaction. An existing row
    /// keeps its `first_seen_at`; every other column takes the new values.
    pub fn upsert_discovered_models(&self, rows: &[DiscoveredModel]) -> CoreResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.tx(|tx| upsert_discovered_rows(tx, rows, false))
    }

    /// Like [`Self::upsert_discovered_models`], except that a row bringing
    /// no efforts keeps the stored efforts and default: for passive rows,
    /// whose writers (a quota poll's probe, a routed `session/new`) read
    /// the efforts of the session's current model only.
    pub fn upsert_discovered_models_keeping_efforts(
        &self,
        rows: &[DiscoveredModel],
    ) -> CoreResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.tx(|tx| upsert_discovered_rows(tx, rows, true))
    }

    /// Replace the poll rows of one source with `rows` (poll rows of that
    /// source; others are ignored), in one transaction: `rows` are upserted
    /// (keeping `first_seen_at`) and the source's other poll rows deleted.
    /// The source's passive rows and other sources' rows are untouched.
    pub fn replace_discovered_source(
        &self,
        kind: DiscoveredSourceKind,
        source_id: &str,
        rows: &[DiscoveredModel],
    ) -> CoreResult<()> {
        self.tx_immediate(|tx| {
            let poll = DiscoveredOrigin::Poll.as_str();
            let own: Vec<DiscoveredModel> = rows
                .iter()
                .filter(|m| {
                    m.source_kind == kind
                        && m.source_id == source_id
                        && m.origin == DiscoveredOrigin::Poll
                })
                .cloned()
                .collect();
            let keep: BTreeSet<&str> = own.iter().map(|m| m.model_id.as_str()).collect();
            let existing: Vec<String> = {
                let mut st = tx.prepare(
                    "SELECT model_id FROM discovered_models WHERE source_kind=?1 AND source_id=?2 AND origin=?3",
                )?;
                let ids = st.query_map(params![kind.as_str(), source_id, poll], |r| r.get(0))?;
                ids.collect::<rusqlite::Result<_>>()?
            };
            for id in existing.iter().filter(|id| !keep.contains(id.as_str())) {
                tx.execute(
                    "DELETE FROM discovered_models WHERE source_kind=?1 AND source_id=?2 AND origin=?3 AND model_id=?4",
                    params![kind.as_str(), source_id, poll, id],
                )?;
            }
            upsert_discovered_rows(tx, &own, false)
        })
    }

    /// Every discovered row, by model, source, then origin. Rows with an
    /// unknown source kind or origin, or an unreadable timestamp, are
    /// skipped; missing or unreadable effort or speed data reads as none.
    pub fn list_discovered_models(&self) -> CoreResult<Vec<DiscoveredModel>> {
        struct Row {
            kind: String,
            source_id: String,
            model_id: String,
            display_name: Option<String>,
            image: bool,
            first: String,
            last: String,
            efforts_json: Option<String>,
            default_effort: Option<String>,
            origin: String,
            speeds_json: Option<String>,
            default_speed: Option<String>,
            context_window: Option<i64>,
        }
        let rows: Vec<Row> = self.with(|c| {
            let mut st = c.prepare(
                "SELECT source_kind, source_id, model_id, display_name, image_generation, first_seen_at, last_seen_at, efforts_json, default_effort, origin, speeds_json, default_speed, context_window
                 FROM discovered_models ORDER BY model_id, source_kind, source_id, origin",
            )?;
            let rows = st.query_map([], |r| {
                Ok(Row {
                    kind: r.get(0)?,
                    source_id: r.get(1)?,
                    model_id: r.get(2)?,
                    display_name: r.get(3)?,
                    image: r.get(4)?,
                    first: r.get(5)?,
                    last: r.get(6)?,
                    efforts_json: r.get(7)?,
                    default_effort: r.get(8)?,
                    origin: r.get(9)?,
                    speeds_json: r.get(10)?,
                    default_speed: r.get(11)?,
                    context_window: r.get(12)?,
                })
            })?;
            rows.collect()
        })?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let raw: Vec<String> = r
                    .efforts_json
                    .as_deref()
                    .and_then(|j| serde_json::from_str(j).ok())
                    .unwrap_or_default();
                let (efforts, default_effort) =
                    crate::catalog::normalize_effort_pair(raw, r.default_effort.as_deref());
                let raw_speeds: Vec<crate::catalog::SpeedTier> = r
                    .speeds_json
                    .as_deref()
                    .and_then(|j| serde_json::from_str(j).ok())
                    .unwrap_or_default();
                let (speeds, default_speed) =
                    crate::catalog::normalize_speed_pair(raw_speeds, r.default_speed.as_deref());
                Some(DiscoveredModel {
                    source_kind: DiscoveredSourceKind::parse(&r.kind)?,
                    source_id: r.source_id,
                    origin: DiscoveredOrigin::parse(&r.origin)?,
                    model_id: r.model_id,
                    display_name: r.display_name,
                    image_generation: r.image,
                    efforts,
                    default_effort,
                    speeds,
                    default_speed,
                    context_window: r.context_window.and_then(|w| u64::try_from(w).ok()),
                    first_seen_at: parse_ts(&r.first)?,
                    last_seen_at: parse_ts(&r.last)?,
                })
            })
            .collect())
    }

    /// Delete rows last seen before `cutoff`. Returns how many.
    pub fn prune_discovered_models(&self, cutoff: DateTime<Utc>) -> CoreResult<usize> {
        self.with(|c| {
            c.execute(
                "DELETE FROM discovered_models WHERE last_seen_at < ?1",
                params![ts_sortable(cutoff)],
            )
        })
    }

    /// Delete the `origin` rows of `kind` named by `(source id, model id)`,
    /// in one transaction. Returns how many rows.
    pub fn delete_discovered_rows(
        &self,
        kind: DiscoveredSourceKind,
        origin: DiscoveredOrigin,
        rows: &[(String, String)],
    ) -> CoreResult<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        self.tx(|tx| {
            let mut n = 0;
            for (source_id, model_id) in rows {
                n += tx.execute(
                    "DELETE FROM discovered_models WHERE source_kind=?1 AND source_id=?2 AND origin=?3 AND model_id=?4",
                    params![kind.as_str(), source_id, origin.as_str(), model_id],
                )?;
            }
            Ok(n)
        })
    }

    /// Delete everything one source listed (poll and passive rows).
    /// Returns how many rows.
    pub fn delete_discovered_source(
        &self,
        kind: DiscoveredSourceKind,
        source_id: &str,
    ) -> CoreResult<usize> {
        self.with(|c| {
            c.execute(
                "DELETE FROM discovered_models WHERE source_kind=?1 AND source_id=?2",
                params![kind.as_str(), source_id],
            )
        })
    }

    // ------------------------------------------------------------ redemptions

    /// Find the open (pending/in-flight/ambiguous) redemption for a grant, if any.
    pub fn open_redemption_for_grant(
        &self,
        grant_id: &str,
    ) -> CoreResult<Option<RedemptionRecord>> {
        Ok(self
            .list_redemptions_where(
                "grant_id=?1 AND status IN ('pending','in_flight','ambiguous')",
                grant_id,
                1,
            )?
            .into_iter()
            .next())
    }

    pub fn get_redemption(&self, request_id: &str) -> CoreResult<Option<RedemptionRecord>> {
        Ok(self
            .list_redemptions_where("request_id=?1", request_id, 1)?
            .into_iter()
            .next())
    }

    /// Persist a pending redemption *before* calling the provider.
    ///
    /// Prefer [`Database::claim_redemption`], which also enforces the
    /// one-open-row-per-grant and never-resend-a-redeemed-scope invariants
    /// atomically.
    pub fn insert_redemption(
        &self,
        request_id: &str,
        grant_id: &str,
        account_id: &str,
        trigger: &str,
    ) -> CoreResult<RedemptionRecord> {
        let now = ts(Utc::now());
        self.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO redemptions(request_id, grant_id, account_id, status, trigger, created_at, updated_at)
                 VALUES (?1,?2,?3,'pending',?4,?5,?5)",
                params![request_id, grant_id, account_id, trigger, now],
            )
        })?;
        self.get_redemption(request_id)?
            .ok_or_else(|| CoreError::NotFound(format!("redemption {request_id}")))
    }

    /// Atomically claim a redemption attempt for `grant_id` at `resets_left`.
    ///
    /// In one transaction:
    /// 1. a redeemed row in the scope `rdm_{grant}_{resets_left}` wins
    ///    (`AlreadyRedeemed`, nothing is sent again);
    /// 2. an existing open row for the grant is reused (`Open`);
    /// 3. otherwise a pending row is inserted with the deterministic request id
    ///    `rdm_{grant}_{resets_left}` (suffixed `_r{n}` after `n` rejected
    ///    attempts in that scope, so a rejected id is never replayed).
    ///
    /// The partial unique index on open rows makes a racing second insert fail
    /// instead of creating a duplicate.
    pub fn claim_redemption(
        &self,
        grant_id: &str,
        resets_left: u32,
        account_id: &str,
        trigger: &str,
    ) -> CoreResult<RedemptionClaim> {
        let scope = redemption_scope(grant_id, resets_left);
        let like = format!("{}\\_r%", escape_like(&scope));
        let now = ts(Utc::now());
        let (kind, request_id) = self.tx_immediate(|t| {
            if let Some(id) = redeemed_in(t, grant_id, &scope)? {
                return Ok((2u8, id));
            }
            let open: Option<String> = t
                .query_row(
                    "SELECT request_id FROM redemptions WHERE grant_id=?1
                     AND status IN ('pending','in_flight','ambiguous') LIMIT 1",
                    params![grant_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = open {
                return Ok((1u8, id));
            }
            let rejected: i64 = t.query_row(
                "SELECT COUNT(*) FROM redemptions WHERE grant_id=?1
                 AND (request_id=?2 OR request_id LIKE ?3 ESCAPE '\\')",
                params![grant_id, scope, like],
                |r| r.get(0),
            )?;
            let request_id = if rejected == 0 {
                scope.clone()
            } else {
                format!("{scope}_r{rejected}")
            };
            t.execute(
                "INSERT INTO redemptions(request_id, grant_id, account_id, status, trigger, created_at, updated_at)
                 VALUES (?1,?2,?3,'pending',?4,?5,?5)",
                params![request_id, grant_id, account_id, trigger, now],
            )?;
            Ok((0u8, request_id))
        })?;
        let rec = self
            .get_redemption(&request_id)?
            .ok_or_else(|| CoreError::NotFound(format!("redemption {request_id}")))?;
        Ok(match kind {
            0 => RedemptionClaim::New(rec),
            1 => RedemptionClaim::Open(rec),
            _ => RedemptionClaim::AlreadyRedeemed(rec),
        })
    }

    /// Mark a redemption `in_flight`, one more attempt, right before the
    /// provider is called. Returns the row as it was just before, read in the
    /// same transaction: another process may have used it since it was
    /// claimed. `None`, and nothing changed, when it is not open any more: a
    /// settled request id is never sent again.
    pub fn start_redemption_attempt(
        &self,
        request_id: &str,
    ) -> CoreResult<Option<RedemptionRecord>> {
        let before = self.tx_immediate(|t| {
            let before = redemption_in(t, request_id)?.filter(|r| r.status.is_open());
            if before.is_some() {
                t.execute(
                    "UPDATE redemptions SET status='in_flight', detail='', attempts=attempts+1, updated_at=?2
                     WHERE request_id=?1",
                    params![request_id, ts(Utc::now())],
                )?;
            }
            Ok(before)
        })?;
        if before.is_some() {
            self.bump_grants_revision();
        }
        Ok(before)
    }

    /// Record how the attempt numbered `attempt` ended, as far as it still
    /// has a say: another process may have started or ended one under the same
    /// request id since ([`AttemptEnd`]). Returns whether it was recorded;
    /// else the row is as it was.
    pub fn end_redemption_attempt(
        &self,
        request_id: &str,
        attempt: i64,
        end: AttemptEnd,
        detail: &str,
    ) -> CoreResult<bool> {
        let recorded = self.tx_immediate(|t| {
            let Some(row) = redemption_in(t, request_id)? else {
                return Ok(false);
            };
            let newest = row.attempts == attempt;
            let counts = match end {
                _ if row.status == RedemptionStatus::Redeemed => false,
                AttemptEnd::Redeemed => true,
                AttemptEnd::TurnedDown => newest,
                AttemptEnd::Unclear if row.status == RedemptionStatus::Rejected => {
                    let tried_again: bool = t.query_row(
                        "SELECT EXISTS(SELECT 1 FROM redemptions WHERE grant_id=?1
                         AND status IN ('pending','in_flight','ambiguous'))",
                        params![row.grant_id],
                        |r| r.get(0),
                    )?;
                    let used = match row.scope() {
                        Some(scope) => redeemed_in(t, &row.grant_id, scope)?.is_some(),
                        None => false,
                    };
                    !tried_again && !used
                }
                AttemptEnd::Unclear => true,
                AttemptEnd::ChangedNothing { .. } => {
                    newest && row.status == RedemptionStatus::InFlight
                }
            };
            if counts {
                t.execute(
                    "UPDATE redemptions SET status=?2, detail=?3, updated_at=?4 WHERE request_id=?1",
                    params![request_id, end.status().as_str(), detail, ts(Utc::now())],
                )?;
            }
            Ok(counts)
        })?;
        if recorded {
            self.bump_grants_revision();
        }
        Ok(recorded)
    }

    /// Update a redemption's status. A `redeemed` row is final and is never
    /// overwritten. Returns whether a row changed.
    pub fn update_redemption(
        &self,
        request_id: &str,
        status: RedemptionStatus,
        detail: &str,
    ) -> CoreResult<bool> {
        let bump = if status == RedemptionStatus::InFlight {
            1
        } else {
            0
        };
        let n = self.with(|c| {
            c.execute(
                "UPDATE redemptions SET status=?2, detail=?3, attempts=attempts+?5, updated_at=?4
                 WHERE request_id=?1 AND status != 'redeemed'",
                params![request_id, status.as_str(), detail, ts(Utc::now()), bump],
            )
        })?;
        // A spend tried or done moves the account's quota and grants.
        if n > 0 {
            self.bump_grants_revision();
        }
        Ok(n > 0)
    }

    pub fn list_redemptions(&self, limit: usize) -> CoreResult<Vec<RedemptionRecord>> {
        self.list_redemptions_where("1=1 OR ?1=''", "", limit)
    }

    fn list_redemptions_where(
        &self,
        clause: &str,
        arg: &str,
        limit: usize,
    ) -> CoreResult<Vec<RedemptionRecord>> {
        let sql = format!(
            "SELECT {REDEMPTION_COLUMNS} FROM redemptions
             WHERE {clause} ORDER BY created_at DESC LIMIT {limit}"
        );
        self.with(|c| {
            let mut st = c.prepare(&sql)?;
            let it = st.query_map(params![arg], redemption_row)?;
            it.collect()
        })
    }

    // ------------------------------------------------------------ data-plane api keys

    /// Create a data-plane key. The plaintext is returned exactly once.
    pub fn create_api_key(&self, req: &NewApiKey) -> CoreResult<(ApiKeyRecord, SecretString)> {
        let token = generate_token("pr-");
        let id = new_id("key");
        let now = Utc::now();
        let rec = ApiKeyRecord {
            id: id.clone(),
            name: req.name.clone(),
            key_hint: token.hint(),
            allowed_models: req.allowed_models.clone(),
            rate_limit_rpm: req.rate_limit_rpm,
            monthly_cap_usd: req.monthly_cap_usd,
            spent_month: month_key(now),
            spent_usd: 0.0,
            expires_at: req.expires_at,
            created_at: now,
        };
        self.with(|c| {
            c.execute(
                "INSERT INTO api_keys(id, name, key_hash, key_hint, allowed_models, rate_limit_rpm, monthly_cap_usd,
                   spent_month, spent_usd, expires_at, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,0,?9,?10)",
                params![
                    id,
                    rec.name,
                    hash_token(token.expose()),
                    rec.key_hint,
                    serde_json::to_string(&rec.allowed_models).unwrap_or_else(|_| "[]".into()),
                    rec.rate_limit_rpm,
                    rec.monthly_cap_usd,
                    rec.spent_month,
                    rec.expires_at.map(ts),
                    ts(now)
                ],
            )
        })?;
        Ok((rec, token))
    }

    fn map_api_key(r: &rusqlite::Row<'_>) -> rusqlite::Result<ApiKeyRecord> {
        let models: String = r.get(3)?;
        Ok(ApiKeyRecord {
            id: r.get(0)?,
            name: r.get(1)?,
            key_hint: r.get(2)?,
            allowed_models: serde_json::from_str(&models).unwrap_or_default(),
            rate_limit_rpm: r.get(4)?,
            monthly_cap_usd: r.get(5)?,
            spent_month: r.get(6)?,
            spent_usd: r.get(7)?,
            expires_at: parse_opt(r.get(8)?),
            created_at: parse_ts(&r.get::<_, String>(9)?).unwrap_or_else(Utc::now),
        })
    }

    const API_KEY_COLS: &'static str = "id, name, key_hint, allowed_models, rate_limit_rpm, monthly_cap_usd, spent_month, spent_usd, expires_at, created_at";

    pub fn verify_api_key(&self, presented: &str) -> CoreResult<Option<ApiKeyRecord>> {
        let h = hash_token(presented);
        self.with(|c| {
            c.query_row(
                &format!(
                    "SELECT {} FROM api_keys WHERE key_hash=?1",
                    Self::API_KEY_COLS
                ),
                params![h],
                Self::map_api_key,
            )
            .optional()
        })
    }

    pub fn get_api_key(&self, id: &str) -> CoreResult<Option<ApiKeyRecord>> {
        self.with(|c| {
            c.query_row(
                &format!("SELECT {} FROM api_keys WHERE id=?1", Self::API_KEY_COLS),
                params![id],
                Self::map_api_key,
            )
            .optional()
        })
    }

    pub fn list_api_keys(&self) -> CoreResult<Vec<ApiKeyRecord>> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {} FROM api_keys ORDER BY created_at",
                Self::API_KEY_COLS
            ))?;
            let it = st.query_map([], Self::map_api_key)?;
            it.collect()
        })
    }

    pub fn delete_api_key(&self, id: &str) -> CoreResult<bool> {
        Ok(self.with(|c| c.execute("DELETE FROM api_keys WHERE id=?1", params![id]))? > 0)
    }

    /// Add spend to a key's monthly counter (rolls over at month boundaries).
    pub fn add_api_key_spend(&self, id: &str, usd: f64, now: DateTime<Utc>) -> CoreResult<()> {
        if let Some(until) = self.exit_wait() {
            let row = ExitWrite::Spend {
                key_id: id.to_string(),
                usd,
                at: now,
            };
            self.write_exiting(row, until);
            return Ok(());
        }
        self.with(|c| add_spend(c, id, usd, now))
    }

    // ------------------------------------------------------------ mcp tokens

    pub fn create_mcp_token(
        &self,
        name: &str,
        scope: McpScope,
        expires_at: Option<DateTime<Utc>>,
    ) -> CoreResult<(McpTokenRecord, SecretString)> {
        let token = generate_token("prm-");
        let now = Utc::now();
        let rec = McpTokenRecord {
            id: new_id("mcp"),
            name: name.to_string(),
            token_hint: token.hint(),
            scope,
            expires_at,
            created_at: now,
        };
        self.with(|c| {
            c.execute(
                "INSERT INTO mcp_tokens(id, name, token_hash, token_hint, scope, expires_at, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![
                    rec.id,
                    rec.name,
                    hash_token(token.expose()),
                    rec.token_hint,
                    scope.as_str(),
                    expires_at.map(ts),
                    ts(now)
                ],
            )
        })?;
        Ok((rec, token))
    }

    fn map_mcp(r: &rusqlite::Row<'_>) -> rusqlite::Result<(McpTokenRecord, String)> {
        Ok((
            McpTokenRecord {
                id: r.get(0)?,
                name: r.get(1)?,
                token_hint: r.get(2)?,
                scope: McpScope::ReadOnly,
                expires_at: parse_opt(r.get(4)?),
                created_at: parse_ts(&r.get::<_, String>(5)?).unwrap_or_else(Utc::now),
            },
            r.get(3)?,
        ))
    }

    pub fn verify_mcp_token(&self, presented: &str) -> CoreResult<Option<McpTokenRecord>> {
        let h = hash_token(presented);
        let row = self.with(|c| {
            c.query_row(
                "SELECT id, name, token_hint, scope, expires_at, created_at FROM mcp_tokens WHERE token_hash=?1",
                params![h],
                Self::map_mcp,
            )
            .optional()
        })?;
        row.map(|(mut rec, scope)| {
            rec.scope = McpScope::parse(&scope)?;
            Ok(rec)
        })
        .transpose()
    }

    pub fn list_mcp_tokens(&self) -> CoreResult<Vec<McpTokenRecord>> {
        let rows = self.with(|c| {
            let mut st = c.prepare(
                "SELECT id, name, token_hint, scope, expires_at, created_at FROM mcp_tokens ORDER BY created_at",
            )?;
            let it = st.query_map([], Self::map_mcp)?;
            it.collect::<rusqlite::Result<Vec<_>>>()
        })?;
        rows.into_iter()
            .map(|(mut rec, scope)| {
                rec.scope = McpScope::parse(&scope)?;
                Ok(rec)
            })
            .collect()
    }

    pub fn delete_mcp_token(&self, id: &str) -> CoreResult<bool> {
        Ok(self.with(|c| c.execute("DELETE FROM mcp_tokens WHERE id=?1", params![id]))? > 0)
    }

    // ------------------------------------------------------------ portal auth

    pub fn set_portal_password_hash(&self, hash: Option<&str>) -> CoreResult<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO portal_auth(id, password_hash, updated_at) VALUES (1, ?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET password_hash=excluded.password_hash, updated_at=excluded.updated_at",
                params![hash, ts(Utc::now())],
            )
        })?;
        Ok(())
    }

    pub fn portal_password_hash(&self) -> CoreResult<Option<String>> {
        Ok(self
            .with(|c| {
                c.query_row(
                    "SELECT password_hash FROM portal_auth WHERE id=1",
                    [],
                    |r| r.get(0),
                )
                .optional()
            })?
            .flatten())
    }

    /// Current portal session epoch (embedded in every session token).
    pub fn portal_session_epoch(&self) -> CoreResult<i64> {
        Ok(self.portal_session_state()?.epoch)
    }

    /// The epoch and sign-out counter every session check compares, in one
    /// single-row read.
    pub fn portal_session_state(&self) -> CoreResult<PortalSessionState> {
        self.with(read_portal_session_state)
    }

    /// Invalidate every outstanding portal session. Returns the new epoch.
    pub fn bump_portal_session_epoch(&self) -> CoreResult<i64> {
        self.tx_immediate(|t| {
            t.execute(
                "INSERT INTO portal_auth(id, session_epoch, updated_at) VALUES (1, 1, ?1)
                 ON CONFLICT(id) DO UPDATE SET session_epoch=session_epoch+1, updated_at=excluded.updated_at",
                params![ts(Utc::now())],
            )?;
            forget_signed_out(t)
        })
    }

    /// Store a new portal password hash and bump the session epoch in one
    /// transaction (so a crash can never leave the new password with the old
    /// sessions still valid). Returns the new epoch.
    pub fn set_portal_password_and_bump_epoch(&self, hash: &str) -> CoreResult<i64> {
        self.tx_immediate(|t| store_portal_password(t, hash))
    }

    /// [`Self::set_portal_password_and_bump_epoch`] if `by` allows it:
    /// `None`, and nothing is stored, if not. `by` is asked once the write
    /// lock is held, so nothing it goes by is older than the wait for another
    /// process; it must not use this database.
    pub fn set_portal_password_by<'a>(
        &self,
        hash: &str,
        by: impl FnOnce() -> PortalPasswordBy<'a>,
    ) -> CoreResult<Option<i64>> {
        self.tx_immediate(|t| {
            let allowed = match by() {
                PortalPasswordBy::Anyone => true,
                PortalPasswordBy::Nobody => false,
                PortalPasswordBy::Session { epoch, id_hash } => {
                    let signed_out: bool = t.query_row(
                        "SELECT EXISTS(SELECT 1 FROM portal_signed_out WHERE id_hash=?1)",
                        params![id_hash],
                        |r| r.get(0),
                    )?;
                    !signed_out && read_portal_session_state(t)?.epoch == epoch
                }
            };
            if !allowed {
                return Ok(None);
            }
            store_portal_password(t, hash).map(Some)
        })
    }

    /// Record one portal session as signed out until it expires, and prune
    /// the rows expired at `now`. `id_hash` is a digest of the session's id.
    /// Returns the sign-out counter afterwards (unchanged when the session
    /// was already recorded).
    pub fn sign_out_portal_session(
        &self,
        id_hash: &str,
        expires_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> CoreResult<i64> {
        self.tx_immediate(|t| {
            prune_signed_out(t, now)?;
            let added = t.execute(
                "INSERT INTO portal_signed_out(id_hash, expires_at) VALUES (?1, ?2)
                 ON CONFLICT(id_hash) DO NOTHING",
                params![id_hash, expires_at.timestamp()],
            )?;
            if added > 0 {
                t.execute(
                    "INSERT INTO portal_auth(id, signed_out_rev, updated_at) VALUES (1, 1, ?1)
                     ON CONFLICT(id) DO UPDATE SET signed_out_rev=signed_out_rev+1",
                    params![ts(Utc::now())],
                )?;
            }
            Ok(read_portal_session_state(t)?.signed_out_rev)
        })
    }

    /// Drop the signed-out sessions that expired by `now`.
    pub fn prune_portal_signed_out(&self, now: DateTime<Utc>) -> CoreResult<usize> {
        self.with(|c| prune_signed_out(c, now))
    }

    /// Every recorded signed-out session (`id_hash`, expiry in Unix
    /// seconds) and the sign-out counter they were read at.
    pub fn portal_signed_out(&self) -> CoreResult<(Vec<(String, i64)>, i64)> {
        self.tx(|t| {
            let rev = read_portal_session_state(t)?.signed_out_rev;
            let mut st = t.prepare("SELECT id_hash, expires_at FROM portal_signed_out")?;
            let rows = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok((rows, rev))
        })
    }

    /// Signing secret for portal session cookies (created on first use, sealed in the vault).
    pub fn portal_session_secret(&self, vault: &Vault) -> CoreResult<SecretString> {
        let existing: Option<Vec<u8>> = self
            .with(|c| {
                c.query_row(
                    "SELECT session_secret_ct FROM portal_auth WHERE id=1",
                    [],
                    |r| r.get(0),
                )
                .optional()
            })?
            .flatten();
        if let Some(blob) = existing {
            return vault.open("portal", SecretKind::PortalSessionSecret, &blob);
        }
        let secret = generate_token("");
        let blob = vault.seal("portal", SecretKind::PortalSessionSecret, &secret)?;
        self.with(|c| {
            c.execute(
                "INSERT INTO portal_auth(id, session_secret_ct, updated_at) VALUES (1, ?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET session_secret_ct=excluded.session_secret_ct, updated_at=excluded.updated_at",
                params![blob, ts(Utc::now())],
            )
        })?;
        Ok(secret)
    }

    // ------------------------------------------------------------ reset policies (audit mirror)

    pub fn set_reset_policy(&self, scope: &str, mode: &str) -> CoreResult<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO reset_policies(scope, mode, updated_at) VALUES (?1,?2,?3)
                 ON CONFLICT(scope) DO UPDATE SET mode=excluded.mode, updated_at=excluded.updated_at",
                params![scope, mode, ts(Utc::now())],
            )
        })?;
        Ok(())
    }

    pub fn list_reset_policies(&self) -> CoreResult<Vec<(String, String)>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT scope, mode FROM reset_policies ORDER BY scope")?;
            let it = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            it.collect()
        })
    }

    // ------------------------------------------------------------ routing priorities

    /// Store an account's routing priority; `Normal` deletes its row.
    pub fn set_account_routing_priority(
        &self,
        account_id: &str,
        priority: RoutingPriority,
    ) -> CoreResult<()> {
        self.with(|c| {
            if priority == RoutingPriority::Normal {
                c.execute(
                    "DELETE FROM account_routing_priorities WHERE account_id=?1",
                    params![account_id],
                )
            } else {
                c.execute(
                    "INSERT INTO account_routing_priorities(account_id, priority, updated_at) VALUES (?1,?2,?3)
                     ON CONFLICT(account_id) DO UPDATE SET priority=excluded.priority, updated_at=excluded.updated_at",
                    params![account_id, priority.as_str(), ts_sortable(Utc::now())],
                )
            }
        })?;
        Ok(())
    }

    pub fn delete_account_routing_priority(&self, account_id: &str) -> CoreResult<bool> {
        Ok(self.with(|c| {
            c.execute(
                "DELETE FROM account_routing_priorities WHERE account_id=?1",
                params![account_id],
            )
        })? > 0)
    }

    /// Every stored (non-`Normal`) routing priority. Rows with a value this
    /// build does not know are skipped.
    pub fn list_account_routing_priorities(&self) -> CoreResult<Vec<(String, RoutingPriority)>> {
        let rows: Vec<(String, String)> = self.with(|c| {
            let mut st = c.prepare(
                "SELECT account_id, priority FROM account_routing_priorities ORDER BY account_id",
            )?;
            let it = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            it.collect()
        })?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, p)| match RoutingPriority::parse(&p) {
                Some(p) => Some((id, p)),
                None => {
                    tracing::warn!(account = %id, priority = %p, "unknown routing priority ignored");
                    None
                }
            })
            .collect())
    }

    // ------------------------------------------------------------ activity events

    /// Insert one activity event, scrubbing credential-shaped text out of
    /// every text column first, and keep only the newest
    /// [`MAX_ACTIVITY_EVENTS`] rows (checked every [`ACTIVITY_PRUNE_EVERY`]
    /// inserts). Returns the new row's id.
    pub fn insert_activity_event(&self, ev: &NewActivityEvent) -> CoreResult<i64> {
        self.with(|c| insert_activity(c, ev))
    }

    /// Delete all but the newest `keep` activity events. Returns how many went.
    pub fn prune_activity_events(&self, keep: usize) -> CoreResult<usize> {
        self.with(|c| prune_activity(c, keep))
    }

    pub fn count_activity_events(&self) -> CoreResult<usize> {
        self.with(|c| {
            c.query_row("SELECT COUNT(*) FROM activity_events", [], |r| {
                r.get::<_, i64>(0)
            })
        })
        .map(|n| n.max(0) as usize)
    }

    /// One page of events, newest first.
    pub fn query_activity_events(&self, q: &ActivityQuery) -> CoreResult<ActivityPage> {
        use rusqlite::types::Value as Sql;
        let limit = q.limit.clamp(1, 1000);
        let mut sql = String::from(
            "SELECT id, ts, kind, severity, provider, account_id, model, target, summary, detail_json
             FROM activity_events WHERE 1=1",
        );
        let mut args: Vec<Sql> = Vec::new();
        if let Some(k) = q.kind {
            sql.push_str(" AND kind = ?");
            args.push(Sql::Text(k.as_str().to_string()));
        }
        if let Some(a) = &q.account_id {
            sql.push_str(" AND account_id = ?");
            args.push(Sql::Text(a.clone()));
        }
        if let Some(p) = &q.provider {
            sql.push_str(" AND provider = ?");
            args.push(Sql::Text(p.clone()));
        }
        if let Some(t) = q.since {
            sql.push_str(" AND ts >= ?");
            args.push(Sql::Text(ts_sortable(t)));
        }
        if let Some(b) = q.before_id {
            sql.push_str(" AND id < ?");
            args.push(Sql::Integer(b));
        }
        sql.push_str(&format!(" ORDER BY id DESC LIMIT {}", limit + 1));
        type Row = (
            i64,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            Option<String>,
        );
        let rows: Vec<Row> = self.with(|c| {
            let mut st = c.prepare(&sql)?;
            let it = st.query_map(rusqlite::params_from_iter(args.iter()), |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                ))
            })?;
            it.collect()
        })?;
        let has_more = rows.len() > limit;
        let rows: Vec<Row> = rows.into_iter().take(limit).collect();
        // The cursor is the last row read, parsed or not: rows this build
        // cannot read (an unknown kind after a downgrade) are skipped once,
        // never re-read or turned into a dead end.
        let last_row_id = rows.last().map(|r| r.0);
        let events: Vec<ActivityEvent> = rows
            .into_iter()
            .filter_map(
                |(id, ts, kind, severity, provider, account_id, model, target, summary, detail)| {
                    Some(ActivityEvent {
                        id,
                        ts: parse_ts(&ts)?,
                        kind: ActivityEventKind::parse(&kind)?,
                        severity: ActivitySeverity::parse(&severity)
                            .unwrap_or(ActivitySeverity::Info),
                        provider,
                        account_id,
                        model,
                        target,
                        summary,
                        detail: detail.and_then(|d| serde_json::from_str(&d).ok()),
                    })
                },
            )
            .collect();
        let next_before_id = if has_more { last_row_id } else { None };
        Ok(ActivityPage {
            events,
            has_more,
            next_before_id,
        })
    }

    // ------------------------------------------------------------ error events

    pub fn record_error(&self, e: &ErrorEvent) -> CoreResult<()> {
        if let Some(until) = self.exit_wait() {
            self.write_exiting(ExitWrite::Error(e.clone()), until);
            return Ok(());
        }
        self.with(|c| insert_error(c, e))
    }

    /// Record `events`, all or none, waiting only until `until` for this
    /// process's connection and for another writer: an exiting process must
    /// not wait the usual busy timeout. Other writes keep theirs.
    pub fn record_errors_by(
        &self,
        events: &[ErrorEvent],
        until: std::time::Instant,
    ) -> CoreResult<()> {
        Ok(self.write_by(until, |c| write_errors(c, events))?)
    }

    pub fn recent_errors(&self, limit: usize) -> CoreResult<Vec<ErrorEvent>> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT ts, provenance, model, target, status, kind, message, client, session_source FROM error_events ORDER BY id DESC LIMIT {limit}"
            ))?;
            let it = st.query_map([], |r| {
                Ok(ErrorEvent {
                    ts: parse_ts(&r.get::<_, String>(0)?).unwrap_or_else(Utc::now),
                    provenance: ErrorProvenance::parse(&r.get::<_, String>(1)?),
                    model: r.get(2)?,
                    target: r.get(3)?,
                    status: r.get::<_, Option<i64>>(4)?.map(|s| s as u16),
                    kind: r.get(5)?,
                    message: r.get(6)?,
                    client: r
                        .get::<_, Option<String>>(7)?
                        .as_deref()
                        .map(ClientFamily::parse),
                    session_source: r
                        .get::<_, Option<String>>(8)?
                        .as_deref()
                        .and_then(SessionKeySource::parse),
                })
            })?;
            it.collect()
        })
    }

    /// Failures per UTC hour and `{client, model, kind}` over the `hours`
    /// hours ending with the current one (clamped to
    /// 1..=[`ERROR_ROLLUP_MAX_HOURS`]), at most [`ERROR_ROLLUP_MAX_ROWS`]
    /// groups. Past the cap the oldest hours go first, and `since` moves up
    /// to the oldest hour counted in full.
    pub fn error_rollup(&self, now: DateTime<Utc>, hours: u32) -> CoreResult<ErrorRollup> {
        let hours = hours.clamp(1, ERROR_ROLLUP_MAX_HOURS);
        let since = floor_hour(now) - chrono::Duration::hours(i64::from(hours) - 1);
        // `ts` is RFC 3339 UTC whose fraction is optional: an hour's rows all
        // sort at or after its `HH:00:00+00:00` (`.` and `+` follow the
        // seconds), and its first 13 characters name the hour.
        let (rows, cut_hour) = self.with(|c| {
            let mut st = c.prepare(
                "SELECT substr(ts, 1, 13) AS hour, client, model, kind, COUNT(*) AS n
                 FROM error_events WHERE ts >= ?1
                 GROUP BY hour, client, model, kind
                 ORDER BY hour DESC, n DESC, client, model, kind
                 LIMIT ?2",
            )?;
            let it = st.query_map(
                params![ts(since), (ERROR_ROLLUP_MAX_ROWS + 1) as i64],
                |r| {
                    let hour: String = r.get(0)?;
                    Ok(ErrorRollupRow {
                        hour: parse_ts(&format!("{hour}:00:00+00:00")).unwrap_or(since),
                        client: r
                            .get::<_, Option<String>>(1)?
                            .as_deref()
                            .map(ClientFamily::parse),
                        model: r.get(2)?,
                        kind: r.get(3)?,
                        count: r.get::<_, i64>(4)?.max(0) as u64,
                    })
                },
            )?;
            let mut rows: Vec<ErrorRollupRow> = it.collect::<rusqlite::Result<_>>()?;
            // Newest hour first, so the cut takes the oldest hours, and the
            // hour of the first row cut is partial at best.
            let cut_hour = rows.get(ERROR_ROLLUP_MAX_ROWS).map(|r| r.hour);
            rows.truncate(ERROR_ROLLUP_MAX_ROWS);
            Ok((rows, cut_hour))
        })?;
        Ok(ErrorRollup {
            hours,
            since: cut_hour.map_or(since, |h| h + chrono::Duration::hours(1)),
            rows,
            truncated: cut_hour.is_some(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grants::{GrantClears, GrantScope};
    use crate::quota::BucketKind;
    use crate::vault::MasterKey;

    fn setup() -> (Database, Vault) {
        (
            Database::open_in_memory().unwrap(),
            Vault::new(MasterKey::generate()),
        )
    }

    #[test]
    fn a_redemption_attempt_ends_as_far_as_it_has_a_say() {
        use AttemptEnd::{ChangedNothing, TurnedDown, Unclear};
        use RedemptionStatus::*;
        const NOTHING: AttemptEnd = ChangedNothing {
            earlier_open: false,
        };
        let (db, _) = setup();
        let id = "rdm_g_1";
        let start = || db.start_redemption_attempt(id).unwrap();
        let end = |attempt, end| db.end_redemption_attempt(id, attempt, end, "x").unwrap();
        let row = || db.get_redemption(id).unwrap().unwrap();
        assert_eq!(start(), None);
        assert!(!end(1, AttemptEnd::Redeemed), "no such row");
        db.claim_redemption("g", 1, "a", "auto").unwrap();
        assert!(!end(0, NOTHING), "not started");

        // Each start hands back the row as it was right before.
        let was = row();
        assert_eq!(start(), Some(was));
        let was = row();
        assert_eq!((was.status, was.attempts), (InFlight, 1));
        assert_eq!(start(), Some(was));

        // Two are out: only the later one settles the row.
        let was = row();
        assert!(!end(1, NOTHING) && !end(1, TurnedDown));
        assert_eq!(row(), was);
        // The first one's unclear answer counts; the second one's "no" is
        // about both.
        assert!(end(1, Unclear));
        assert_eq!((row().status, row().attempts), (Ambiguous, 2));
        assert!(!end(2, NOTHING), "the row is the first one's by now");
        assert!(end(2, TurnedDown));
        assert_eq!((row().status, row().detail.as_str()), (Rejected, "x"));

        // Settled: never started again. A late unclear answer still counts
        // until the grant is tried under a new id.
        let was = row();
        assert_eq!(start(), None);
        assert_eq!(row(), was);
        assert!(end(1, Unclear) && end(2, TurnedDown));
        db.claim_redemption("g", 1, "a", "auto").unwrap();
        let was = row();
        assert_eq!(start(), None);
        assert!(!end(1, Unclear));
        assert_eq!(row(), was);
        // Nor once it was redeemed under that one: no try could settle it.
        db.update_redemption("rdm_g_1_r1", Redeemed, "ok").unwrap();
        assert_eq!(db.open_redemption_for_grant("g").unwrap(), None);
        assert!(!end(1, Unclear));
        assert_eq!(row(), was);

        // Whoever asked, it went through; and that is final.
        assert!(end(1, AttemptEnd::Redeemed));
        let done = row();
        assert_eq!(done.status, Redeemed);
        assert_eq!(start(), None);
        for e in [AttemptEnd::Redeemed, TurnedDown, Unclear, NOTHING] {
            assert!(!end(2, e), "{e:?}");
        }
        assert_eq!(row(), done);
    }

    #[test]
    fn a_failed_check_leaves_a_sign_in_block_and_its_reason() {
        const LONG_AGO: &str = "2020-01-01T00:00:00+00:00";
        let (db, _) = setup();
        for (status, after) in [
            ("needs_signin", ("needs_signin", Some("why"))),
            ("validation_required", ("validation_required", Some("why"))),
            ("active", ("error", Some("down"))),
            ("pending", ("error", Some("down"))),
            ("disabled", ("error", Some("down"))),
            ("error", ("error", Some("down"))),
        ] {
            db.upsert_account("a", SubscriptionProvider::Codex, "Work", status)
                .unwrap();
            db.set_account_status("a", status, Some("why")).unwrap();
            db.with(|c| {
                c.execute(
                    "UPDATE accounts SET last_checked_at=?1, updated_at=?1",
                    params![LONG_AGO],
                )
            })
            .unwrap();
            db.set_account_check_failed("a", "down").unwrap();
            let a = db.get_account("a").unwrap().unwrap();
            assert_eq!((a.status.as_str(), a.last_error.as_deref()), after);
            let long_ago = parse_ts(LONG_AGO).unwrap();
            assert!(a.last_checked_at.unwrap() > long_ago, "{status}");
            assert!(a.updated_at > long_ago, "{status}");
        }
        // A block without a reason gets none.
        db.set_account_status("a", "needs_signin", None).unwrap();
        db.set_account_check_failed("a", "down").unwrap();
        assert_eq!(db.get_account("a").unwrap().unwrap().last_error, None);
        assert!(db.set_account_check_failed("nobody", "down").is_err());
    }

    #[test]
    fn a_grant_redeemed_at_its_count_is_not_unused() {
        let (db, _) = setup();
        let grant = |id: &str, resets_left| BankedGrant {
            id: id.into(),
            account_id: "a".into(),
            provider: SubscriptionProvider::Codex,
            label: String::new(),
            scope: GrantScope::AllModels,
            clears: vec![GrantClears::SevenDay],
            gives_back_weekly: false,
            restarts_week: true,
            requires_limit: false,
            starts_at: None,
            expires_at: None,
            cooldown_until: None,
            usable_now: true,
            paused: false,
            unavailable_reason: None,
            resets_left,
        };
        db.save_grants(
            "a",
            &[
                grant("a:again", 1),
                grant("a:many", 1),
                grant("a:many2", 12),
                grant("a:no", 1),
                grant("a:open", 1),
                grant("a:used", 1),
            ],
        )
        .unwrap();
        let settle = |id: &str, n, status| {
            let r = db.claim_redemption(id, n, "a", "auto").unwrap();
            let id = r.record().request_id.clone();
            db.update_redemption(&id, status, "").unwrap();
        };
        use RedemptionStatus::*;
        settle("a:used", 1, Redeemed);
        settle("a:no", 1, Rejected);
        settle("a:open", 1, Ambiguous);
        // Turned down once, then used under the next id.
        settle("a:again", 1, Rejected);
        settle("a:again", 1, Redeemed);
        // One of two used; the count of another starts with the same digit.
        settle("a:many", 2, Redeemed);
        settle("a:many2", 1, Redeemed);
        let left = db.list_unused_grants().unwrap();
        let left: Vec<_> = left.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(left, ["a:many", "a:many2", "a:no", "a:open"]);
        assert_eq!(db.list_grants().unwrap().len(), 6, "all stay stored");
    }

    #[test]
    fn account_credentials_are_sealed_and_not_exposed() {
        let (db, v) = setup();
        db.upsert_account("a1", SubscriptionProvider::ClaudeCode, "work", "pending")
            .unwrap();
        db.set_account_credential(&v, "a1", &"refresh-token-xyz".into(), None)
            .unwrap();
        let rec = db.get_account("a1").unwrap().unwrap();
        assert!(rec.has_credential);
        let json = serde_json::to_string(&rec).unwrap();
        assert!(!json.contains("refresh-token-xyz"));
        // the raw column is ciphertext
        let raw: Vec<u8> = db
            .with(|c| {
                c.query_row(
                    "SELECT credential_ct FROM accounts WHERE id='a1'",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("refresh-token"));
        assert_eq!(
            db.account_credential_secret(&v, "a1")
                .unwrap()
                .unwrap()
                .expose(),
            "refresh-token-xyz"
        );
        assert!(db.delete_account("a1").unwrap());
        assert!(db.account_credential_secret(&v, "a1").unwrap().is_none());
    }

    #[test]
    fn provider_keys_dedupe_and_decrypt() {
        let (db, v) = setup();
        let k1 = db
            .add_api_provider_key(&v, "p", &"sk-aaaaaaaaaaaa1111".into())
            .unwrap();
        let k1b = db
            .add_api_provider_key(&v, "p", &"sk-aaaaaaaaaaaa1111".into())
            .unwrap();
        assert_eq!(k1.id, k1b.id);
        db.add_api_provider_key(&v, "p", &"sk-bbbbbbbbbbbb2222".into())
            .unwrap();
        let infos = db.list_api_provider_keys("p").unwrap();
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].hint, "••••1111");
        let secrets = db.api_provider_key_secrets(&v, "p").unwrap();
        assert_eq!(secrets[1].1.expose(), "sk-bbbbbbbbbbbb2222");
    }

    #[test]
    fn redemption_ledger_is_idempotent() {
        let (db, _) = setup();
        let r1 = db.insert_redemption("req-1", "g1", "a1", "auto").unwrap();
        let r2 = db.insert_redemption("req-1", "g1", "a1", "auto").unwrap();
        assert_eq!(r1.created_at, r2.created_at);
        assert_eq!(
            db.open_redemption_for_grant("g1")
                .unwrap()
                .unwrap()
                .request_id,
            "req-1"
        );
        db.update_redemption("req-1", RedemptionStatus::InFlight, "")
            .unwrap();
        db.update_redemption("req-1", RedemptionStatus::Ambiguous, "timeout")
            .unwrap();
        assert_eq!(
            db.open_redemption_for_grant("g1")
                .unwrap()
                .unwrap()
                .attempts,
            1
        );
        assert!(
            db.update_redemption("req-1", RedemptionStatus::Redeemed, "ok")
                .unwrap()
        );
        // A redeemed row is final.
        assert!(
            !db.update_redemption("req-1", RedemptionStatus::Rejected, "late")
                .unwrap()
        );
        assert_eq!(
            db.get_redemption("req-1").unwrap().unwrap().status,
            RedemptionStatus::Redeemed
        );
        assert!(db.open_redemption_for_grant("g1").unwrap().is_none());
        assert_eq!(db.list_redemptions(10).unwrap().len(), 1);
    }

    #[test]
    fn claim_is_deterministic_single_open_and_never_resends_redeemed() {
        let (db, _) = setup();
        let c1 = db.claim_redemption("g1", 2, "a1", "auto").unwrap();
        assert!(matches!(c1, RedemptionClaim::New(_)));
        assert_eq!(c1.record().request_id, "rdm_g1_2");
        // A second claim reuses the open row.
        let c2 = db.claim_redemption("g1", 2, "a1", "manual").unwrap();
        assert!(matches!(c2, RedemptionClaim::Open(_)));
        assert_eq!(c2.record().request_id, "rdm_g1_2");
        // The partial unique index refuses a second open row for the grant.
        assert!(db.insert_redemption("other", "g1", "a1", "x").is_err());
        // Rejected -> next attempt gets a fresh deterministic id.
        db.update_redemption("rdm_g1_2", RedemptionStatus::Rejected, "not_limited")
            .unwrap();
        let c3 = db.claim_redemption("g1", 2, "a1", "auto").unwrap();
        assert_eq!(c3.record().request_id, "rdm_g1_2_r1");
        db.update_redemption("rdm_g1_2_r1", RedemptionStatus::Redeemed, "reset")
            .unwrap();
        let c4 = db.claim_redemption("g1", 2, "a1", "auto").unwrap();
        assert!(matches!(c4, RedemptionClaim::AlreadyRedeemed(_)));
        // Scope `rdm_g1_2` must not be confused with `rdm_g1_20`.
        let c5 = db.claim_redemption("g1", 20, "a1", "auto").unwrap();
        assert!(matches!(c5, RedemptionClaim::New(_)));
        assert_eq!(c5.record().request_id, "rdm_g1_20");
    }

    #[test]
    fn concurrent_claims_produce_one_open_row() {
        let (db, _) = setup();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let db = db.clone();
                std::thread::spawn(move || db.claim_redemption("gx", 1, "a1", "auto").unwrap())
            })
            .collect();
        let claims: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let new = claims
            .iter()
            .filter(|c| matches!(c, RedemptionClaim::New(_)))
            .count();
        assert_eq!(new, 1);
        assert!(claims.iter().all(|c| c.record().request_id == "rdm_gx_1"));
        assert_eq!(db.list_redemptions(10).unwrap().len(), 1);
    }

    #[test]
    fn portal_epoch_and_account_meta() {
        let (db, _) = setup();
        assert_eq!(db.portal_session_epoch().unwrap(), 0);
        assert_eq!(db.bump_portal_session_epoch().unwrap(), 1);
        assert_eq!(db.bump_portal_session_epoch().unwrap(), 2);
        assert_eq!(db.portal_session_epoch().unwrap(), 2);
        db.set_account_meta("a1", "org", "o-1").unwrap();
        db.set_account_meta("a1", "org", "o-2").unwrap();
        assert_eq!(
            db.account_meta("a1", "org").unwrap().as_deref(),
            Some("o-2")
        );
        assert_eq!(db.account_meta("a1", "nope").unwrap(), None);
        db.set_account_meta("a2", "org", "o-3").unwrap();
        db.set_account_meta("a2", "other", "x").unwrap();
        assert_eq!(
            db.list_account_meta_by_key("org").unwrap(),
            vec![
                ("a1".to_string(), "o-2".to_string()),
                ("a2".to_string(), "o-3".to_string())
            ]
        );
        assert!(db.list_account_meta_by_key("nope").unwrap().is_empty());
    }

    #[test]
    fn api_keys_and_mcp_tokens_hash_only() {
        let (db, _) = setup();
        let (rec, plain) = db
            .create_api_key(&NewApiKey {
                name: "ci".into(),
                allowed_models: vec!["m1".into()],
                monthly_cap_usd: Some(1.0),
                ..Default::default()
            })
            .unwrap();
        assert!(plain.expose().starts_with("pr-"));
        let found = db.verify_api_key(plain.expose()).unwrap().unwrap();
        assert_eq!(found.id, rec.id);
        assert!(found.allows_model("m1") && !found.allows_model("m2"));
        assert!(db.verify_api_key("pr-wrong").unwrap().is_none());
        let now = Utc::now();
        db.add_api_key_spend(&rec.id, 1.5, now).unwrap();
        assert!(
            db.verify_api_key(plain.expose())
                .unwrap()
                .unwrap()
                .over_cap(now)
        );
        let dump = serde_json::to_string(&db.list_api_keys().unwrap()).unwrap();
        assert!(!dump.contains(plain.expose()));

        let (t, tok) = db.create_mcp_token("agent", McpScope::Admin, None).unwrap();
        assert_eq!(
            db.verify_mcp_token(tok.expose()).unwrap().unwrap().scope,
            McpScope::Admin
        );
        assert!(db.delete_mcp_token(&t.id).unwrap());
        assert!(db.verify_mcp_token(tok.expose()).unwrap().is_none());
    }

    #[test]
    fn buckets_grants_usage_errors_roundtrip() {
        let (db, v) = setup();
        let mut b = QuotaBucket::new(
            BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
            42.0,
            Some(Utc::now()),
        );
        b.allowance_of_weekly = Some(0.3);
        let read_at = Utc::now() - chrono::Duration::hours(1);
        db.save_buckets("a", &[b.clone()], read_at).unwrap();
        let back = db.load_buckets("a").unwrap();
        assert_eq!(back[0].key, b.key);
        assert_eq!(back[0].allowance_of_weekly, Some(0.3));
        assert_eq!(back[0].stored_at, Some(read_at));
        // A later poll that kept the stored window saves it with its own
        // time, beside one it read.
        let week_at = |used| QuotaBucket::new(BucketKey::new(BucketKind::SevenDay), used, None);
        let week = week_at(5.0);
        let later = Utc::now();
        db.save_buckets("a", &[back[0].clone(), week], later)
            .unwrap();
        let times: Vec<_> = db
            .load_buckets("a")
            .unwrap()
            .into_iter()
            .map(|b| (b.key.kind, b.stored_at.unwrap()))
            .collect();
        assert_eq!(
            times,
            [
                (BucketKind::ScopedWeekly, read_at),
                (BucketKind::SevenDay, later)
            ]
        );
        // One sent between the two changes only what was read before it, and
        // so does one that is not the newest applied.
        let five = QuotaBucket::new(BucketKey::new(BucketKind::FiveHour), 7.0, None);
        let mut newer = [back[0].clone(), week_at(50.0), five];
        newer[0].stored_at = None;
        newer[0].used_pct = 43.0;
        let between = later - chrono::Duration::minutes(5);
        db.save_buckets("a", &newer, between).unwrap();
        let stored = || {
            let of = |b: QuotaBucket| (b.key.kind, b.used_pct);
            let all = db.load_buckets("a").unwrap();
            all.into_iter().map(of).collect::<Vec<_>>()
        };
        let kept = [
            (BucketKind::ScopedWeekly, 43.0),
            (BucketKind::SevenDay, 5.0),
        ];
        assert_eq!(stored(), kept);
        let now = Utc::now();
        db.save_poll_buckets("a", &newer[2..], now, now, false)
            .unwrap();
        assert_eq!(stored(), kept);
        // Stored times later than now, before the clock was set back.
        let back = read_at - chrono::Duration::minutes(5);
        db.save_poll_buckets("a", &[week_at(1.0)], back, back, true)
            .unwrap();
        assert_eq!(stored(), [(BucketKind::SevenDay, 1.0)]);

        let g = BankedGrant {
            id: "g1".into(),
            account_id: "a".into(),
            provider: SubscriptionProvider::Codex,
            label: "credit".into(),
            scope: GrantScope::AllModels,
            clears: vec![GrantClears::SevenDay],
            gives_back_weekly: false,
            restarts_week: true,
            requires_limit: true,
            starts_at: None,
            expires_at: None,
            cooldown_until: None,
            usable_now: true,
            paused: false,
            unavailable_reason: None,
            resets_left: 1,
        };
        db.save_grants("a", std::slice::from_ref(&g)).unwrap();
        assert_eq!(db.get_grant("g1").unwrap().unwrap(), g);

        // One that expires at `now` has expired, as for its use.
        let now = Utc::now();
        let second = chrono::Duration::seconds(1);
        for (expires_at, live) in [
            (None, true),
            (Some(now + second), true),
            (Some(now), false),
            (Some(now - second), false),
        ] {
            let e = BankedGrant {
                id: "e".into(),
                expires_at,
                ..g.clone()
            };
            assert_eq!(e.redeemable_at(now), live);
            db.save_grants("exp", &[e]).unwrap();
            let ids = db.unexpired_grant_ids("exp", now).unwrap();
            assert_eq!(ids.len(), usize::from(live), "{expires_at:?}");
        }
        db.save_grants("exp", &[]).unwrap();

        // The grants revision moves only when the stored set changes, and on
        // a redemption that moves on, never on the same set saved again.
        let rev = db.grants_revision();
        db.save_grants("a", std::slice::from_ref(&g)).unwrap();
        assert_eq!(db.grants_revision(), rev, "same set again");
        let mut g2 = g.clone();
        g2.resets_left = 2;
        db.save_grants("a", std::slice::from_ref(&g2)).unwrap();
        assert_eq!(db.grants_revision(), rev + 1, "a grant changed");
        db.save_grants("a", &[g2.clone(), g2.clone()]).unwrap();
        assert_eq!(db.grants_revision(), rev + 1, "a repeated id is one row");
        db.save_grants("b", &[]).unwrap();
        assert_eq!(
            db.grants_revision(),
            rev + 1,
            "nothing stored, nothing saved"
        );
        db.save_grants("a", &[]).unwrap();
        assert_eq!(db.grants_revision(), rev + 2, "a grant gone");
        db.save_grants("a", std::slice::from_ref(&g)).unwrap();
        assert_eq!(db.grants_revision(), rev + 3, "a grant added");
        let r = db.insert_redemption("rq", "g1", "a", "auto").unwrap();
        assert_eq!(db.grants_revision(), rev + 3, "a pending row moves nothing");
        assert!(
            db.update_redemption(&r.request_id, RedemptionStatus::Redeemed, "ok")
                .unwrap()
        );
        assert_eq!(db.grants_revision(), rev + 4, "a redemption done");
        assert!(
            !db.update_redemption(&r.request_id, RedemptionStatus::Rejected, "late")
                .unwrap()
        );
        assert_eq!(db.grants_revision(), rev + 4, "a final row stays");
        assert_eq!(db.clone().grants_revision(), rev + 4, "clones share it");

        let now = Utc::now();
        let rec = UsageRecord {
            ts: now,
            model: "m".into(),
            target: "api:p".into(),
            requests: 1,
            input_tokens: 100,
            output_tokens: 10,
            reasoning_tokens: 0,
            cache_read_tokens: 300,
            cache_write_tokens: 0,
            api_equiv_usd: 0.0,
            actual_api_usd: 0.25,
            bucket_delta_pct: 0.0,
        };
        db.record_usage(&rec).unwrap();
        db.record_usage(&rec).unwrap();
        let rows = db.usage_since(now - chrono::Duration::hours(1)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].requests, 2);
        assert_eq!(rows[0].cache_read_tokens, 600);
        assert!(
            (db.api_spend_since("api:p", now - chrono::Duration::days(1))
                .unwrap()
                - 0.5)
                .abs()
                < 1e-9
        );

        db.record_error(&ErrorEvent {
            ts: now,
            provenance: ErrorProvenance::Upstream,
            model: Some("m".into()),
            target: Some("api:p".into()),
            status: Some(529),
            kind: "overloaded".into(),
            message: "busy".into(),
            client: None,
            session_source: None,
        })
        .unwrap();
        assert_eq!(db.recent_errors(5).unwrap()[0].status, Some(529));

        db.set_portal_password_hash(Some("$argon2id$x")).unwrap();
        assert_eq!(
            db.portal_password_hash().unwrap().as_deref(),
            Some("$argon2id$x")
        );
        let s1 = db.portal_session_secret(&v).unwrap();
        let s2 = db.portal_session_secret(&v).unwrap();
        assert_eq!(s1.expose(), s2.expose());
        assert_eq!(
            db.portal_password_hash().unwrap().as_deref(),
            Some("$argon2id$x")
        );
    }

    #[test]
    fn error_rollup_groups_by_hour_client_model_and_kind() {
        use crate::caller::ErrorCaller;
        let (db, _) = setup();
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        let now = at("2026-12-19T10:30:00Z");
        let codex = ErrorCaller {
            client: ClientFamily::CodexCli,
            session_source: Some(SessionKeySource::Body),
        };
        let row = |t: &str, model: &str, kind: &str, caller: Option<ErrorCaller>| {
            let e = ErrorEvent {
                ts: at(t),
                provenance: ErrorProvenance::Local,
                model: Some(model.into()),
                target: None,
                status: Some(503),
                kind: kind.into(),
                message: "m".into(),
                client: None,
                session_source: None,
            };
            db.record_error(&caller.map_or(e.clone(), |c| e.with_caller(c)))
                .unwrap();
        };
        // Outside a 2-hour window (before 09:00).
        row(
            "2026-12-19T08:59:59.999Z",
            "gpt-9",
            "no_capacity",
            Some(codex),
        );
        // 09:00, exactly on the boundary (no fraction), and later in the hour.
        row("2026-12-19T09:00:00Z", "gpt-9", "no_capacity", Some(codex));
        row(
            "2026-12-19T09:45:00.5Z",
            "gpt-9",
            "no_capacity",
            Some(codex),
        );
        row("2026-12-19T09:50:00Z", "gpt-9", "no_capacity", None);
        // 10:00.
        for _ in 0..3 {
            row(
                "2026-12-19T10:05:00.123456Z",
                "opus-9",
                "empty_completion",
                Some(ErrorCaller::NONE),
            );
        }
        row("2026-12-19T10:10:00Z", "gpt-9", "no_capacity", Some(codex));

        let r = db.error_rollup(now, 2).unwrap();
        assert_eq!(r.hours, 2);
        assert_eq!(r.since, at("2026-12-19T09:00:00Z"));
        assert!(!r.truncated);
        let got: Vec<_> = r
            .rows
            .iter()
            .map(|x| {
                (
                    x.hour.to_rfc3339(),
                    x.client.map(|c| c.as_str()),
                    x.model.clone().unwrap(),
                    x.kind.as_str(),
                    x.count,
                )
            })
            .collect();
        let h9 = "2026-12-19T09:00:00+00:00".to_string();
        let h10 = "2026-12-19T10:00:00+00:00".to_string();
        assert_eq!(
            got,
            vec![
                (
                    h10.clone(),
                    Some("unknown"),
                    "opus-9".into(),
                    "empty_completion",
                    3
                ),
                (h10, Some("codex-cli"), "gpt-9".into(), "no_capacity", 1),
                (
                    h9.clone(),
                    Some("codex-cli"),
                    "gpt-9".into(),
                    "no_capacity",
                    2
                ),
                (h9, None, "gpt-9".into(), "no_capacity", 1),
            ]
        );
        // The JSON shape the API returns.
        let v = serde_json::to_value(&r.rows[0]).unwrap();
        assert_eq!(v["hour"], "2026-12-19T10:00:00Z");
        assert_eq!(v["client"], "unknown");
        assert_eq!(v["count"], 3);

        // Clamped window; one hour sees only the current hour.
        assert_eq!(db.error_rollup(now, 0).unwrap().rows.len(), 2);
        assert_eq!(
            db.error_rollup(now, 10_000).unwrap().hours,
            ERROR_ROLLUP_MAX_HOURS
        );
        assert_eq!(db.error_rollup(now, 10_000).unwrap().rows.len(), 5);
    }

    #[test]
    fn error_rollup_caps_its_groups() {
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        let now = at("2026-12-19T10:30:00Z");
        // `(ts, model, copies)`, one group per model.
        let rollup = |groups: &[(String, String, usize)], hours: u32| {
            let (db, _) = setup();
            db.tx(|tx| {
                for (t, model, n) in groups {
                    for _ in 0..*n {
                        tx.execute(
                            "INSERT INTO error_events(ts, provenance, model, kind, message, client) VALUES (?1,'local',?2,'unknown_model','m','other')",
                            params![ts(at(t)), model],
                        )?;
                    }
                }
                Ok(())
            })
            .unwrap();
            db.error_rollup(now, hours).unwrap()
        };
        let groups = |t: &str, prefix: &str, n: usize, copies: usize| {
            (0..n)
                .map(|i| (t.to_string(), format!("{prefix}-{i}"), copies))
                .collect::<Vec<_>>()
        };
        let h9 = at("2026-12-19T09:00:00Z");
        let h10 = at("2026-12-19T10:00:00Z");

        // Under the cap: `since` is the window's start.
        let r = rollup(&groups("2026-12-19T09:10:00Z", "a", 3, 1), 3);
        assert!(!r.truncated);
        assert_eq!(r.since, at("2026-12-19T08:00:00Z"));

        // The cut falls inside 09:00: the current hour is whole, 09:00 keeps
        // only its busiest group, and 08:00 is gone.
        let mut g = groups("2026-12-19T10:05:00Z", "now", ERROR_ROLLUP_MAX_ROWS - 1, 1);
        g.push(("2026-12-19T09:05:00Z".into(), "busy".into(), 3));
        g.extend(groups("2026-12-19T09:06:00Z", "quiet", 2, 1));
        g.extend(groups("2026-12-19T08:06:00Z", "old", 2, 5));
        let r = rollup(&g, 3);
        assert!(r.truncated);
        assert_eq!(r.rows.len(), ERROR_ROLLUP_MAX_ROWS);
        assert_eq!(r.since, h10);
        assert_eq!(
            r.rows.iter().filter(|x| x.hour == h10).count(),
            ERROR_ROLLUP_MAX_ROWS - 1
        );
        let last = r.rows.last().unwrap();
        assert_eq!((last.hour, last.model.as_deref()), (h9, Some("busy")));
        assert!(r.rows.iter().all(|x| x.hour >= h9));

        // The cut falls on an hour's edge: every returned hour is whole.
        let mut g = groups("2026-12-19T10:05:00Z", "now", ERROR_ROLLUP_MAX_ROWS, 1);
        g.extend(groups("2026-12-19T09:05:00Z", "old", 1, 1));
        let r = rollup(&g, 3);
        assert!(r.truncated);
        assert_eq!(r.since, h10);
        assert!(r.rows.iter().all(|x| x.hour == h10));

        // Even the current hour was cut: no hour is whole.
        let r = rollup(
            &groups("2026-12-19T10:05:00Z", "now", ERROR_ROLLUP_MAX_ROWS + 5, 1),
            1,
        );
        assert!(r.truncated);
        assert_eq!(r.rows.len(), ERROR_ROLLUP_MAX_ROWS);
        assert_eq!(r.since, at("2026-12-19T11:00:00Z"));
    }

    #[test]
    fn signed_out_sessions_are_counted_pruned_and_cleared() {
        let (db, _) = setup();
        let now = Utc::now();
        let hour = chrono::Duration::hours(1);
        let ids = |db: &Database| {
            let (mut rows, _) = db.portal_signed_out().unwrap();
            rows.sort();
            rows.into_iter().map(|(id, _)| id).collect::<Vec<_>>()
        };
        assert_eq!(db.sign_out_portal_session("a", now + hour, now).unwrap(), 1);
        assert_eq!(
            db.sign_out_portal_session("b", now + hour * 3, now)
                .unwrap(),
            2
        );
        // The same session again adds nothing.
        assert_eq!(db.sign_out_portal_session("a", now + hour, now).unwrap(), 2);
        assert_eq!(ids(&db), ["a", "b"]);
        assert_eq!(db.portal_session_state().unwrap().signed_out_rev, 2);

        // An insert prunes what expired; so does a prune on its own.
        let later = now + hour * 2;
        assert_eq!(
            db.sign_out_portal_session("c", later + hour * 3, later)
                .unwrap(),
            3
        );
        assert_eq!(ids(&db), ["b", "c"]);
        assert_eq!(db.prune_portal_signed_out(now + hour * 4).unwrap(), 1);
        assert_eq!(ids(&db), ["c"]);

        // A new epoch needs no rows, whichever way it came.
        assert_eq!(db.bump_portal_session_epoch().unwrap(), 1);
        assert!(ids(&db).is_empty());
        db.sign_out_portal_session("d", now + hour, now).unwrap();
        assert_eq!(db.set_portal_password_and_bump_epoch("h").unwrap(), 2);
        assert!(ids(&db).is_empty());
        // The counter never goes back.
        assert_eq!(db.portal_session_state().unwrap().signed_out_rev, 4);
    }

    #[test]
    fn set_portal_password_and_bump_epoch_is_one_step() {
        let (db, _) = setup();
        assert_eq!(
            db.set_portal_password_and_bump_epoch("$argon2id$a")
                .unwrap(),
            1
        );
        assert_eq!(
            db.portal_password_hash().unwrap().as_deref(),
            Some("$argon2id$a")
        );
        assert_eq!(
            db.set_portal_password_and_bump_epoch("$argon2id$b")
                .unwrap(),
            2
        );
        assert_eq!(
            db.portal_password_hash().unwrap().as_deref(),
            Some("$argon2id$b")
        );
        assert_eq!(db.portal_session_epoch().unwrap(), 2);
    }

    #[test]
    fn a_password_for_a_session_is_stored_only_while_that_session_lives() {
        let (db, _) = setup();
        let now = Utc::now();
        let hour = chrono::Duration::hours(1);
        let set = |hash, epoch, id_hash| {
            db.set_portal_password_by(hash, || PortalPasswordBy::Session { epoch, id_hash })
                .unwrap()
        };
        assert_eq!(set("a", 0, "one"), Some(1));
        db.sign_out_portal_session("one", now + hour, now).unwrap();
        for (epoch, id) in [(0, "two"), (2, "two"), (1, "one")] {
            assert_eq!(set("b", epoch, id), None);
        }
        let nobody = db.set_portal_password_by("b", || PortalPasswordBy::Nobody);
        assert_eq!(nobody.unwrap(), None);
        assert_eq!(db.portal_password_hash().unwrap().as_deref(), Some("a"));
        assert_eq!(db.portal_session_epoch().unwrap(), 1);
        assert_eq!(db.portal_signed_out().unwrap().0.len(), 1);
        assert_eq!(set("b", 1, "two"), Some(2));
        assert_eq!(db.portal_password_hash().unwrap().as_deref(), Some("b"));
        assert!(db.portal_signed_out().unwrap().0.is_empty());
        let anyone = db.set_portal_password_by("c", || PortalPasswordBy::Anyone);
        assert_eq!(anyone.unwrap(), Some(3));
    }

    /// Another process ends the session after the change began and before it
    /// gets the write lock.
    #[test]
    fn a_password_for_a_session_waits_for_another_process_ending_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static WAITING: AtomicBool = AtomicBool::new(false);
        for end in [
            "UPDATE portal_auth SET session_epoch=session_epoch+1",
            "INSERT INTO portal_signed_out(id_hash, expires_at) VALUES ('one', 9999999999)",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(dir.path()).unwrap();
            assert_eq!(db.set_portal_password_and_bump_epoch("a").unwrap(), 1);
            db.release_lock();
            let other = Database::open(dir.path()).unwrap();
            // SQLite calls this when it finds the write lock taken.
            WAITING.store(false, Ordering::SeqCst);
            db.with(|c| {
                c.busy_handler(Some(|_| {
                    WAITING.store(true, Ordering::SeqCst);
                    std::thread::yield_now();
                    true
                }))
            })
            .unwrap();
            let change = other
                .tx_immediate(|t| {
                    t.execute(end, [])?;
                    let db = db.clone();
                    let change = std::thread::spawn(move || {
                        let by = PortalPasswordBy::Session {
                            epoch: 1,
                            id_hash: "one",
                        };
                        db.set_portal_password_by("b", || by).unwrap()
                    });
                    while !WAITING.load(Ordering::SeqCst) && !change.is_finished() {
                        std::thread::yield_now();
                    }
                    Ok(change)
                })
                .unwrap();
            assert_eq!(change.join().unwrap(), None, "{end}");
            assert_eq!(db.portal_password_hash().unwrap().as_deref(), Some("a"));
        }
    }

    #[test]
    fn session_affinity_survives_restart_hashed_and_pruned() {
        use crate::routing::session_hash;
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let ttl = chrono::Duration::hours(1);
        let raw_warm = "user_abc_account_x_session_9f1c-warm";
        let raw_old = "thread-old-77";
        {
            let db = Database::open(dir.path()).unwrap();
            let table = AffinityTable::new();
            table.enable_persistence();
            table.bind("claude-opus-5-5", raw_warm, "acct:a", now);
            table.bind(
                "claude-opus-5-5",
                raw_old,
                "acct:b",
                now - chrono::Duration::hours(2),
            );
            table.bind("claude-opus-5-5", "gone", "acct:c", now);
            table.unbind("claude-opus-5-5", "gone");
            assert_eq!(db.flush_session_affinity(&table).unwrap(), 3);
            assert_eq!(db.flush_session_affinity(&table).unwrap(), 0);
            let dump: Vec<String> = db
                .with(|c| {
                    let mut st = c.prepare(
                        "SELECT model || '|' || session_hash || '|' || target || '|' || last_used_at FROM session_affinity",
                    )?;
                    let rows = st.query_map([], |r| r.get(0))?;
                    rows.collect()
                })
                .unwrap();
            assert_eq!(dump.len(), 2);
            for row in &dump {
                assert!(!row.contains(raw_warm) && !row.contains(raw_old), "{row}");
                assert!(!row.contains("9f1c-warm"), "{row}");
            }
            assert!(dump.iter().any(|r| r.contains(&session_hash(raw_warm))));
        }
        let db = Database::open(dir.path()).unwrap();
        let table = AffinityTable::new();
        assert_eq!(db.restore_session_affinity(&table, now, ttl).unwrap(), 1);
        assert_eq!(
            table.peek("claude-opus-5-5", raw_warm, now, ttl).as_deref(),
            Some("acct:a")
        );
        assert!(table.peek("claude-opus-5-5", raw_old, now, ttl).is_none());
        assert!(table.peek("claude-opus-5-5", "gone", now, ttl).is_none());
        assert_eq!(db.prune_session_affinity(now - ttl).unwrap(), 1);
        assert_eq!(
            db.load_session_affinity(now - chrono::Duration::days(1))
                .unwrap()
                .len(),
            1
        );
        // upsert + delete round trip
        db.upsert_session_affinity("m", "h", "acct:z", now).unwrap();
        db.upsert_session_affinity("m", "h", "acct:y", now).unwrap();
        let rows = db.load_session_affinity(now - ttl).unwrap();
        assert_eq!(
            rows.iter().find(|r| r.session_hash == "h").unwrap().target,
            "acct:y"
        );
        assert!(db.delete_session_affinity("m", "h").unwrap());
        assert!(!db.delete_session_affinity("m", "h").unwrap());
    }

    #[test]
    fn discovered_replace_keeps_first_seen_drops_unlisted_and_round_trips_efforts() {
        use DiscoveredSourceKind::{ApiProvider, Subscription};
        let db = Database::open_in_memory().unwrap();
        let t0 = Utc::now() - chrono::Duration::hours(1);
        let t1 = Utc::now();
        let row = |kind, src: &str, model: &str, at, efforts: &[&str], def: Option<&str>| {
            DiscoveredModel {
                source_kind: kind,
                source_id: src.into(),
                origin: Default::default(),
                model_id: model.into(),
                display_name: None,
                image_generation: false,
                efforts: efforts.iter().map(|e| e.to_string()).collect(),
                default_effort: def.map(str::to_string),
                speeds: Vec::new(),
                default_speed: None,
                context_window: None,
                first_seen_at: at,
                last_seen_at: at,
            }
        };
        db.upsert_discovered_models(&[
            row(Subscription, "cx", "keep", t0, &[], None),
            row(Subscription, "cx", "gone", t0, &[], None),
            row(ApiProvider, "cx", "other-kind", t0, &[], None),
            row(Subscription, "cc", "other-source", t0, &[], None),
        ])
        .unwrap();
        db.replace_discovered_source(
            Subscription,
            "cx",
            &[
                row(
                    Subscription,
                    "cx",
                    "keep",
                    t1,
                    &["low", "high"],
                    Some("high"),
                ),
                row(Subscription, "cx", "new", t1, &[], None),
                // Another source's row in the batch is ignored.
                row(Subscription, "zz", "stray", t1, &[], None),
            ],
        )
        .unwrap();
        let rows = db.list_discovered_models().unwrap();
        let ids: Vec<_> = rows
            .iter()
            .map(|r| format!("{}:{}:{}", r.source_kind.as_str(), r.source_id, r.model_id))
            .collect();
        assert_eq!(
            ids,
            vec![
                "subscription:cx:keep",
                "subscription:cx:new",
                "api_provider:cx:other-kind",
                "subscription:cc:other-source",
            ]
        );
        let keep = rows.iter().find(|r| r.model_id == "keep").unwrap();
        assert_eq!(keep.efforts, vec!["low", "high"]);
        assert_eq!(keep.default_effort.as_deref(), Some("high"));
        assert_eq!(
            keep.first_seen_at.timestamp(),
            t0.timestamp(),
            "first_seen kept"
        );
        assert_eq!(keep.last_seen_at.timestamp(), t1.timestamp());
        // An empty listing empties the source.
        db.replace_discovered_source(Subscription, "cx", &[])
            .unwrap();
        assert_eq!(db.list_discovered_models().unwrap().len(), 2);
    }

    #[test]
    fn discovered_poll_and_passive_rows_of_one_source_never_overwrite_each_other() {
        use DiscoveredSourceKind::Subscription;
        let db = Database::open_in_memory().unwrap();
        let t0 = Utc::now();
        let row = |origin, model: &str, efforts: &[&str], def: Option<&str>| DiscoveredModel {
            source_kind: Subscription,
            source_id: "cx".into(),
            origin,
            model_id: model.into(),
            display_name: None,
            image_generation: false,
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
            default_effort: def.map(str::to_string),
            speeds: Vec::new(),
            default_speed: None,
            context_window: None,
            first_seen_at: t0,
            last_seen_at: t0,
        };
        db.replace_discovered_source(
            Subscription,
            "cx",
            &[row(
                DiscoveredOrigin::Poll,
                "gpt-9",
                &["low", "medium", "high"],
                Some("medium"),
            )],
        )
        .unwrap();
        // A passive capture of the same model and a passive-only model.
        db.upsert_discovered_models(&[
            row(DiscoveredOrigin::Passive, "gpt-9", &["low", "high"], None),
            row(DiscoveredOrigin::Passive, "alias-only", &[], None),
        ])
        .unwrap();
        // A later poll that lists only gpt-9 keeps the passive rows.
        db.replace_discovered_source(
            Subscription,
            "cx",
            &[
                row(
                    DiscoveredOrigin::Poll,
                    "gpt-9",
                    &["low", "medium", "high"],
                    Some("medium"),
                ),
                // A passive row handed to a replace is ignored.
                row(DiscoveredOrigin::Passive, "stray", &[], None),
            ],
        )
        .unwrap();
        let rows = db.list_discovered_models().unwrap();
        let keys: Vec<_> = rows
            .iter()
            .map(|r| format!("{}:{}", r.model_id, r.origin.as_str()))
            .collect();
        assert_eq!(
            keys,
            vec!["alias-only:passive", "gpt-9:passive", "gpt-9:poll"]
        );
        let poll = rows
            .iter()
            .find(|r| r.model_id == "gpt-9" && r.origin == DiscoveredOrigin::Poll)
            .unwrap();
        assert_eq!(poll.default_effort.as_deref(), Some("medium"));
        assert_eq!(poll.efforts, vec!["low", "medium", "high"]);
        // An empty poll clears poll rows only; deleting the source clears all.
        db.replace_discovered_source(Subscription, "cx", &[])
            .unwrap();
        assert_eq!(db.list_discovered_models().unwrap().len(), 2);
        assert_eq!(db.delete_discovered_source(Subscription, "cx").unwrap(), 2);
        assert!(db.list_discovered_models().unwrap().is_empty());
    }

    #[test]
    fn discovered_models_upsert_keeps_first_seen_prunes_and_deletes_by_source() {
        let db = Database::open_in_memory().unwrap();
        let t0 = Utc::now();
        let row = |kind, src: &str, model: &str, at| DiscoveredModel {
            source_kind: kind,
            source_id: src.into(),
            origin: Default::default(),
            model_id: model.into(),
            display_name: Some(format!("{model} name")),
            image_generation: false,
            efforts: Vec::new(),
            default_effort: None,
            speeds: Vec::new(),
            default_speed: None,
            context_window: None,
            first_seen_at: at,
            last_seen_at: at,
        };
        use DiscoveredSourceKind::{ApiProvider, Subscription};
        db.upsert_discovered_models(&[
            row(ApiProvider, "p1", "m1", t0),
            row(ApiProvider, "p1", "m2", t0 - chrono::Duration::days(3)),
            row(Subscription, "acct", "m1", t0),
        ])
        .unwrap();
        let later = t0 + chrono::Duration::hours(1);
        let mut again = row(ApiProvider, "p1", "m1", later);
        again.image_generation = true;
        again.display_name = None;
        db.upsert_discovered_models(&[again]).unwrap();
        let rows = db.list_discovered_models().unwrap();
        assert_eq!(rows.len(), 3);
        let m1 = rows
            .iter()
            .find(|r| r.model_id == "m1" && r.source_kind == ApiProvider)
            .unwrap();
        assert_eq!(m1.first_seen_at.timestamp_micros(), t0.timestamp_micros());
        assert_eq!(m1.last_seen_at.timestamp_micros(), later.timestamp_micros());
        assert!(m1.image_generation);
        assert!(m1.display_name.is_none());
        assert_eq!(
            db.prune_discovered_models(t0 - chrono::Duration::days(1))
                .unwrap(),
            1
        );
        assert_eq!(db.delete_discovered_source(ApiProvider, "p1").unwrap(), 1);
        let rows = db.list_discovered_models().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source_kind, Subscription);
        db.upsert_discovered_models(&[]).unwrap();
    }

    #[test]
    fn a_passive_refresh_without_efforts_keeps_the_stored_ones() {
        let db = Database::open_in_memory().unwrap();
        let t0 = Utc::now();
        let row = |efforts: &[&str], def: Option<&str>, at| DiscoveredModel {
            source_kind: DiscoveredSourceKind::Subscription,
            source_id: "ag1".into(),
            origin: DiscoveredOrigin::Passive,
            model_id: "gemini-4-helium".into(),
            display_name: None,
            image_generation: false,
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
            default_effort: def.map(str::to_string),
            speeds: Vec::new(),
            default_speed: None,
            context_window: None,
            first_seen_at: at,
            last_seen_at: at,
        };
        db.upsert_discovered_models_keeping_efforts(&[row(
            &["low", "medium", "high"],
            Some("medium"),
            t0,
        )])
        .unwrap();
        let later = t0 + chrono::Duration::minutes(5);
        db.upsert_discovered_models_keeping_efforts(&[row(&[], None, later)])
            .unwrap();
        let got = &db.list_discovered_models().unwrap()[0];
        assert_eq!(got.efforts, ["low", "medium", "high"]);
        assert_eq!(got.default_effort.as_deref(), Some("medium"));
        assert_eq!(
            got.last_seen_at.timestamp_micros(),
            later.timestamp_micros()
        );
        // Efforts it did read replace the stored ones, default and all.
        db.upsert_discovered_models_keeping_efforts(&[row(&["high"], None, later)])
            .unwrap();
        let got = &db.list_discovered_models().unwrap()[0];
        assert_eq!(got.efforts, ["high"]);
        assert_eq!(got.default_effort, None);
        // The plain upsert still takes the row as it is.
        db.upsert_discovered_models(&[row(&[], None, later)])
            .unwrap();
        assert!(db.list_discovered_models().unwrap()[0].efforts.is_empty());
    }

    #[test]
    fn a_refresh_without_speeds_keeps_them_only_when_keeping_efforts() {
        use crate::catalog::SpeedTier;
        let db = Database::open_in_memory().unwrap();
        let t0 = Utc::now();
        let row = |speeds: Vec<SpeedTier>, def: Option<&str>, at| DiscoveredModel {
            source_kind: DiscoveredSourceKind::Subscription,
            source_id: "cx1".into(),
            origin: DiscoveredOrigin::Passive,
            model_id: "gpt-9".into(),
            display_name: None,
            image_generation: false,
            efforts: Vec::new(),
            default_effort: None,
            speeds,
            default_speed: def.map(str::to_string),
            context_window: None,
            first_seen_at: at,
            last_seen_at: at,
        };
        let stored = vec![
            SpeedTier::new("standard", "default"),
            SpeedTier::new("fast", "priority"),
        ];
        db.upsert_discovered_models(&[row(stored.clone(), Some("fast"), t0)])
            .unwrap();
        let later = t0 + chrono::Duration::minutes(5);
        // A writer that read no speeds keeps the stored ones and default.
        db.upsert_discovered_models_keeping_efforts(&[row(Vec::new(), None, later)])
            .unwrap();
        let got = &db.list_discovered_models().unwrap()[0];
        assert_eq!(got.speeds, stored);
        assert_eq!(got.default_speed.as_deref(), Some("fast"));
        assert_eq!(
            got.last_seen_at.timestamp_micros(),
            later.timestamp_micros()
        );
        // The plain upsert takes the row as it is: speeds and default cleared.
        db.upsert_discovered_models(&[row(Vec::new(), None, later)])
            .unwrap();
        let got = &db.list_discovered_models().unwrap()[0];
        assert!(got.speeds.is_empty());
        assert_eq!(got.default_speed, None);
    }

    #[test]
    fn failed_affinity_flush_keeps_its_changes_for_the_next_one() {
        use crate::routing::session_hash;
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let table = AffinityTable::new();
        table.enable_persistence();
        table.bind("m", "keep", "acct:a", now);
        table.bind("m", "drop", "acct:a", now);
        db.flush_session_affinity(&table).unwrap();
        table.unbind("m", "drop");
        table.bind("m", "keep", "acct:b", now + chrono::Duration::seconds(1));
        // storage briefly unavailable
        db.with(|c| c.execute_batch("ALTER TABLE session_affinity RENAME TO sa_away"))
            .unwrap();
        assert!(db.flush_session_affinity(&table).is_err());
        db.with(|c| c.execute_batch("ALTER TABLE sa_away RENAME TO session_affinity"))
            .unwrap();
        // the next flush writes both the move and the removal
        assert_eq!(db.flush_session_affinity(&table).unwrap(), 2);
        let rows = db
            .load_session_affinity(now - chrono::Duration::hours(1))
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_hash, session_hash("keep"));
        assert_eq!(rows[0].target, "acct:b");
    }

    #[test]
    fn routing_priorities_persist_sparse_and_go_with_the_account() {
        let (db, _) = setup();
        db.upsert_account("a", SubscriptionProvider::ClaudeCode, "A", "active")
            .unwrap();
        db.set_account_routing_priority("a", RoutingPriority::Rest)
            .unwrap();
        db.set_account_routing_priority("b", RoutingPriority::UseFirst)
            .unwrap();
        db.set_account_routing_priority("c", RoutingPriority::SaveForLast)
            .unwrap();
        // Normal is the absence of a row.
        db.set_account_routing_priority("c", RoutingPriority::Normal)
            .unwrap();
        assert_eq!(
            db.list_account_routing_priorities().unwrap(),
            vec![
                ("a".to_string(), RoutingPriority::Rest),
                ("b".to_string(), RoutingPriority::UseFirst)
            ]
        );
        db.set_account_routing_priority("b", RoutingPriority::SaveForLast)
            .unwrap();
        assert!(db.delete_account("a").unwrap());
        assert_eq!(
            db.list_account_routing_priorities().unwrap(),
            vec![("b".to_string(), RoutingPriority::SaveForLast)]
        );
        assert!(db.delete_account_routing_priority("b").unwrap());
        assert!(!db.delete_account_routing_priority("b").unwrap());
        // A value this build does not know is skipped, not fatal.
        db.with(|c| {
            c.execute(
                "INSERT INTO account_routing_priorities(account_id, priority, updated_at) VALUES ('z','turbo','x')",
                [],
            )
        })
        .unwrap();
        assert!(db.list_account_routing_priorities().unwrap().is_empty());
    }

    fn ev(kind: ActivityEventKind, summary: &str) -> NewActivityEvent {
        NewActivityEvent::new(kind, ActivitySeverity::Info, summary)
    }

    #[test]
    fn activity_events_are_scrubbed_before_they_are_written() {
        let (db, _) = setup();
        let secret = "sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLXZhbHVl";
        let id = db
            .insert_activity_event(
                &ev(
                    ActivityEventKind::QuotaLock,
                    &format!("limit hit with {secret}"),
                )
                .account("a")
                .model("model Bearer abcdefghijklmnop123")
                .target("api:x refresh_token=rt-1234567890abcdef")
                .detail(serde_json::json!({
                    "access_token": "plain-access",
                    "grant_id": "g-1",
                    "note": jwt,
                })),
            )
            .unwrap();
        assert!(id > 0);
        let raw: String = db
            .with(|c| {
                c.query_row(
                    "SELECT summary || '|' || model || '|' || target || '|' || detail_json FROM activity_events",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        for bad in [
            secret,
            jwt,
            "abcdefghijklmnop123",
            "rt-1234567890abcdef",
            "plain-access",
        ] {
            assert!(!raw.contains(bad), "{bad} stored: {raw}");
        }
        assert!(raw.contains("g-1"), "{raw}");
        let page = db.query_activity_events(&ActivityQuery::default()).unwrap();
        assert_eq!(page.events.len(), 1);
        let e = &page.events[0];
        assert_eq!(e.kind, ActivityEventKind::QuotaLock);
        assert_eq!(e.account_id.as_deref(), Some("a"));
        assert_eq!(e.detail.as_ref().unwrap()["grant_id"], "g-1");
        assert_eq!(e.detail.as_ref().unwrap()["access_token"], crate::REDACTED);
    }

    #[test]
    fn activity_events_keep_only_the_newest_rows() {
        let (db, _) = setup();
        let n = MAX_ACTIVITY_EVENTS + 150;
        db.tx(|t| {
            for i in 0..n {
                t.execute(
                    "INSERT INTO activity_events(ts, kind, severity, summary) VALUES (?1,'account_control','info',?2)",
                    params![ts_sortable(Utc::now()), format!("e{i}")],
                )?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(db.count_activity_events().unwrap(), n);
        // The next insert lands on id 5151; the one after the next multiple
        // of 100 (5200) prunes back to the cap.
        for i in 0..49 {
            db.insert_activity_event(&ev(ActivityEventKind::AccountControl, &format!("x{i}")))
                .unwrap();
        }
        assert_eq!(db.count_activity_events().unwrap(), n + 49);
        let id = db
            .insert_activity_event(&ev(ActivityEventKind::AccountControl, "the 5200th"))
            .unwrap();
        assert_eq!(id % ACTIVITY_PRUNE_EVERY, 0);
        assert_eq!(db.count_activity_events().unwrap(), MAX_ACTIVITY_EVENTS);
        let newest = db
            .query_activity_events(&ActivityQuery {
                limit: 1,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(newest.events[0].summary, "the 5200th");
        assert_eq!(
            db.prune_activity_events(10).unwrap(),
            MAX_ACTIVITY_EVENTS - 10
        );
        assert_eq!(db.count_activity_events().unwrap(), 10);
    }

    #[test]
    fn activity_events_filter_and_page_newest_first() {
        let (db, _) = setup();
        let t0 = DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        for i in 0..7i64 {
            let kind = if i % 2 == 0 {
                ActivityEventKind::AccountSwitch
            } else {
                ActivityEventKind::SigninAlert
            };
            let account = if i < 4 { "a" } else { "b" };
            db.insert_activity_event(
                &ev(kind, &format!("e{i}"))
                    .account(account)
                    .provider("claude_code")
                    .at(t0 + chrono::Duration::minutes(i)),
            )
            .unwrap();
        }
        let q = |q: ActivityQuery| db.query_activity_events(&q).unwrap();
        let p1 = q(ActivityQuery {
            limit: 3,
            ..Default::default()
        });
        let names = |p: &ActivityPage| {
            p.events
                .iter()
                .map(|e| e.summary.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&p1), vec!["e6", "e5", "e4"]);
        assert!(p1.has_more);
        let p2 = q(ActivityQuery {
            limit: 3,
            before_id: p1.next_before_id,
            ..Default::default()
        });
        assert_eq!(names(&p2), vec!["e3", "e2", "e1"]);
        let p3 = q(ActivityQuery {
            limit: 3,
            before_id: p2.next_before_id,
            ..Default::default()
        });
        assert_eq!(names(&p3), vec!["e0"]);
        assert!(!p3.has_more);
        assert_eq!(p3.next_before_id, None);
        let switches = q(ActivityQuery {
            kind: Some(ActivityEventKind::AccountSwitch),
            ..Default::default()
        });
        assert_eq!(names(&switches), vec!["e6", "e4", "e2", "e0"]);
        let b = q(ActivityQuery {
            account_id: Some("b".into()),
            ..Default::default()
        });
        assert_eq!(names(&b), vec!["e6", "e5", "e4"]);
        let since = q(ActivityQuery {
            since: Some(t0 + chrono::Duration::minutes(5)),
            ..Default::default()
        });
        assert_eq!(names(&since), vec!["e6", "e5"]);
        let none = q(ActivityQuery {
            provider: Some("codex".into()),
            ..Default::default()
        });
        assert!(none.events.is_empty());
        assert!(!none.has_more);
    }

    #[test]
    fn activity_paging_steps_over_rows_it_cannot_read() {
        let db = Database::open_in_memory().unwrap();
        // ids 1..=6; `later_kind` stands for a kind a newer build wrote.
        for (i, kind) in [
            "account_switch",
            "later_kind",
            "later_kind",
            "later_kind",
            "account_switch",
            "later_kind",
        ]
        .into_iter()
        .enumerate()
        {
            db.with(|c| {
                c.execute(
                    "INSERT INTO activity_events(ts, kind, severity, summary) VALUES ('2026-12-01T00:00:00.000000Z', ?1, 'info', ?2)",
                    params![kind, format!("e{}", i + 1)],
                )
            })
            .unwrap();
        }
        let q = |before_id| {
            db.query_activity_events(&ActivityQuery {
                limit: 2,
                before_id,
                ..Default::default()
            })
            .unwrap()
        };
        let names = |p: &ActivityPage| {
            p.events
                .iter()
                .map(|e| e.summary.clone())
                .collect::<Vec<_>>()
        };
        // Rows 6, 5: the tail row parses, the cursor is the last row read.
        let p1 = q(None);
        assert_eq!(names(&p1), vec!["e5"]);
        assert_eq!(p1.next_before_id, Some(5));
        // Rows 4, 3: nothing readable, yet the page still leads on.
        let p2 = q(p1.next_before_id);
        assert!(p2.events.is_empty());
        assert!(p2.has_more);
        assert_eq!(p2.next_before_id, Some(3));
        // Rows 2, 1: the last page.
        let p3 = q(p2.next_before_id);
        assert_eq!(names(&p3), vec!["e1"]);
        assert!(!p3.has_more);
        assert_eq!(p3.next_before_id, None);
    }
}
