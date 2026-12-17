//! Account health: flag accounts that look fine to the router but never (or
//! no longer) serve.
//!
//! An account can be enabled, polled and on a paid plan, and still fail
//! every grant lease within seconds (a Workspace seat whose tenant has no
//! quota, a suspended account). Quota polls do not see this, so health is
//! judged from what leases and requests actually did:
//!
//! - [`HealthReason::NeverServed`]: since sign-in, re-enable or the last
//!   passing probe (the account's *epoch*), at least
//!   [`HealthConfig::never_served_failures`] failed attempts and no success.
//! - [`HealthReason::PersistentFailure`]: no success in the last
//!   [`HealthConfig::persistent_failure_hours`] while the account was tried
//!   at least [`HealthConfig::persistent_failure_min_attempts`] times.
//! - [`HealthReason::TenantDrain`]: every enabled Workspace account (`ws-*`
//!   plan) of one domain is limited or failing with no success for
//!   [`HealthConfig::tenant_drain_hours`], while accounts of the same plan on
//!   another domain serve. Each account and the domain are flagged.
//! - [`HealthReason::Signin`] / [`HealthReason::Auth`]: the existing sign-in
//!   and verification states, mirrored.
//! - [`HealthReason::ProbeFailed`]: the isolated validation probe failed
//!   ([`ProbeErrorClass`]).
//!
//! A success is a grant lease no failure followed within
//! [`HealthConfig::success_quiet_secs`], an `ok` (or token-carrying `usage`)
//! report about a lease, or a data-plane turn that succeeded. Any success
//! returns the account to [`HealthState::Healthy`].
//!
//! States: `healthy`, `unverified` (signed in or re-enabled, no success or
//! passing probe yet), `suspect` (de-prioritised) and `broken` (excluded from
//! grants and routing while [`HealthConfig::enforce`] is on). `broken` is
//! sticky: only a success, a passing probe, a fresh sign-in or re-enable
//! clears it, never evidence ageing out.
//!
//! Rows carry account ids, reason codes, counts and a Workspace domain, never
//! a token or an email address; probe error text is scrubbed and capped at
//! [`PROBE_ERROR_MAX`] characters.

use chrono::{DateTime, Duration, NaiveDate, Utc};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::{CoreError, CoreResult};
use crate::usage_study::{LedgerKind, LedgerRow, SOURCE_DATA_PLANE, sanitize_text};

/// Longest probe error text kept (characters).
pub const PROBE_ERROR_MAX: usize = 300;
/// Data-plane outcomes kept in memory per account.
pub const MAX_LIVE_OUTCOMES: usize = 256;
/// How far back an account without an epoch is judged.
pub const HEALTH_LOOKBACK_DAYS: i64 = 14;
/// Most ledger rows one account's evaluation reads (the newest).
pub const HEALTH_MAX_LEDGER_ROWS: usize = 5000;

/// How an account is doing.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum HealthState {
    #[default]
    Healthy,
    /// Signed in or re-enabled; no success or passing probe yet.
    Unverified,
    /// Probably broken: used only when no healthy account can serve.
    Suspect,
    /// Excluded from grants and routing (when enforced).
    Broken,
}

impl HealthState {
    pub const ALL: [HealthState; 4] = [
        HealthState::Healthy,
        HealthState::Unverified,
        HealthState::Suspect,
        HealthState::Broken,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            HealthState::Healthy => "healthy",
            HealthState::Unverified => "unverified",
            HealthState::Suspect => "suspect",
            HealthState::Broken => "broken",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|h| h.as_str() == s.trim())
    }

    /// Routing rank: `0` (healthy, first) to `3` (broken, never when
    /// enforced).
    pub const fn rank(&self) -> u8 {
        match self {
            HealthState::Healthy => 0,
            HealthState::Unverified => 1,
            HealthState::Suspect => 2,
            HealthState::Broken => 3,
        }
    }

    /// Whether the account needs the operator's attention.
    pub const fn needs_attention(&self) -> bool {
        matches!(self, HealthState::Suspect | HealthState::Broken)
    }
}

/// Why an account is not healthy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum HealthReason {
    NeverServed,
    PersistentFailure,
    TenantDrain,
    Auth,
    Signin,
    ProbeFailed,
}

impl HealthReason {
    pub const ALL: [HealthReason; 6] = [
        HealthReason::NeverServed,
        HealthReason::PersistentFailure,
        HealthReason::TenantDrain,
        HealthReason::Auth,
        HealthReason::Signin,
        HealthReason::ProbeFailed,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            HealthReason::NeverServed => "NEVER_SERVED",
            HealthReason::PersistentFailure => "PERSISTENT_FAILURE",
            HealthReason::TenantDrain => "TENANT_DRAIN",
            HealthReason::Auth => "AUTH",
            HealthReason::Signin => "SIGNIN",
            HealthReason::ProbeFailed => "PROBE_FAILED",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == s.trim())
    }

    /// Plain label for people (portal, activity log).
    pub const fn plain_label(&self) -> &'static str {
        match self {
            HealthReason::NeverServed => "Never served",
            HealthReason::PersistentFailure => "Stopped serving",
            HealthReason::TenantDrain => "Whole domain out",
            HealthReason::Auth => "Needs verification",
            HealthReason::Signin => "Needs sign-in",
            HealthReason::ProbeFailed => "Test turn failed",
        }
    }
}

/// What kind of error a failed probe hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeErrorClass {
    /// `QUOTA_EXHAUSTED`, rate or usage limits.
    Quota,
    /// Credential rejected, sign-in or verification needed.
    Auth,
    /// Permission denied (not a quota or sign-in problem).
    Permission,
    /// Account suspended or disabled for a terms-of-service reason.
    TosSuspended,
    /// The model is not available to this account or plan.
    ModelDisabled,
    Unknown,
}

impl ProbeErrorClass {
    pub const ALL: [ProbeErrorClass; 6] = [
        ProbeErrorClass::Quota,
        ProbeErrorClass::Auth,
        ProbeErrorClass::Permission,
        ProbeErrorClass::TosSuspended,
        ProbeErrorClass::ModelDisabled,
        ProbeErrorClass::Unknown,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            ProbeErrorClass::Quota => "quota",
            ProbeErrorClass::Auth => "auth",
            ProbeErrorClass::Permission => "permission",
            ProbeErrorClass::TosSuspended => "tos_suspended",
            ProbeErrorClass::ModelDisabled => "model_disabled",
            ProbeErrorClass::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == s.trim())
    }
}

/// Classify a probe's error text. Checked most specific first: a ToS
/// suspension often also says "permission denied", and a disabled model
/// "not available".
pub fn classify_probe_error(text: &str) -> ProbeErrorClass {
    let t = text.to_ascii_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| t.contains(w));
    if any(&[
        "terms of service",
        "tos violation",
        "violat",
        "suspended",
        "account disabled",
        "account has been disabled",
        "has been disabled",
        "banned",
    ]) {
        ProbeErrorClass::TosSuspended
    } else if any(&[
        "quota_exhausted",
        "quota exhausted",
        "resource_exhausted",
        "resource exhausted",
        "exhausted your capacity",
        "exceeded your current quota",
        "quota exceeded",
        "usage limit",
        "rate limit",
        "rate_limit",
        "too many requests",
        "429",
        "out of quota",
        "limit reached",
        "reached your limit",
    ]) {
        ProbeErrorClass::Quota
    } else if any(&[
        "unauthenticated",
        "unauthorized",
        "invalid_grant",
        "invalid credentials",
        "needs sign-in",
        "needs signin",
        "sign in again",
        "sign-in",
        "re-authenticate",
        "token expired",
        "token has been expired or revoked",
        "verify your account",
        "verification required",
        "401",
    ]) {
        ProbeErrorClass::Auth
    } else if any(&[
        "model not found",
        "model_not_found",
        "unknown model",
        "model is not available",
        "not available for your plan",
        "not supported for this account",
        "model disabled",
        "model is disabled",
        "not enabled for",
        "does not have access to model",
        "unsupported model",
    ]) {
        ProbeErrorClass::ModelDisabled
    } else if any(&["permission_denied", "permission denied", "forbidden", "403"]) {
        ProbeErrorClass::Permission
    } else {
        ProbeErrorClass::Unknown
    }
}

/// Probe error text as stored and returned: scrubbed of credentials,
/// emails, project ids and link queries, at most [`PROBE_ERROR_MAX`]
/// characters.
pub fn scrub_probe_error(text: &str) -> Option<String> {
    sanitize_text(text, PROBE_ERROR_MAX)
}

/// What one probe found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeResult {
    pub at: DateTime<Utc>,
    pub ok: bool,
    pub error_class: Option<ProbeErrorClass>,
    /// Scrubbed, at most [`PROBE_ERROR_MAX`] characters.
    pub error: Option<String>,
    pub latency_ms: u64,
    /// The model the probe asked for, when it chose one.
    #[serde(default)]
    pub model: Option<String>,
    /// `auto` (after sign-in or re-enable), `recheck` (a broken account's
    /// backoff) or `manual` (the operator asked).
    #[serde(default)]
    pub trigger: Option<String>,
}

impl ProbeResult {
    pub fn passed(at: DateTime<Utc>, latency_ms: u64, model: Option<String>) -> Self {
        Self {
            at,
            ok: true,
            error_class: None,
            error: None,
            latency_ms,
            model,
            trigger: None,
        }
    }

    /// A failed probe: `raw` is classified, then scrubbed and capped.
    pub fn failed(at: DateTime<Utc>, raw: &str, latency_ms: u64, model: Option<String>) -> Self {
        Self {
            at,
            ok: false,
            error_class: Some(classify_probe_error(raw)),
            error: scrub_probe_error(raw),
            latency_ms,
            model,
            trigger: None,
        }
    }
}

/// `[health]`: detection thresholds, enforcement and the validation probe.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HealthConfig {
    /// Act on health: exclude `broken` accounts, rank `suspect` and
    /// `unverified` ones last. `false` only flags.
    pub enforce: bool,
    /// Seconds between evaluations.
    pub interval_secs: u64,
    /// Failed attempts since the epoch, with no success, that make an
    /// account `NEVER_SERVED`.
    pub never_served_failures: u32,
    /// A lease no failure follows within this long counts as a success.
    pub success_quiet_secs: i64,
    /// `PERSISTENT_FAILURE` window.
    pub persistent_failure_hours: i64,
    /// Attempts inside that window it takes.
    pub persistent_failure_min_attempts: u32,
    /// `TENANT_DRAIN`: hours with no success on any account of the domain.
    pub tenant_drain_hours: i64,
    /// Run validation probes automatically (after sign-in or re-enable, and
    /// to re-check broken accounts). The on-demand probe always works.
    pub probe: bool,
    /// Automatic probes per account per UTC day.
    pub probe_daily_cap: u32,
    /// Backoff between re-probes of a broken account, in hours; the last
    /// step repeats.
    pub probe_backoff_hours: Vec<i64>,
    /// Seconds one probe may take.
    pub probe_timeout_secs: u64,
    /// Model each provider's probe asks for (`antigravity = "..."`); unset
    /// uses the cheapest routed model the account serves, else the
    /// harness's own default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub probe_models: BTreeMap<String, String>,
}

impl Default for HealthConfig {
    fn default() -> Self {
        Self {
            enforce: true,
            interval_secs: 60,
            never_served_failures: 10,
            success_quiet_secs: 120,
            persistent_failure_hours: 12,
            persistent_failure_min_attempts: 20,
            tenant_drain_hours: 6,
            probe: true,
            probe_daily_cap: 4,
            probe_backoff_hours: vec![5, 10, 24],
            probe_timeout_secs: 90,
            probe_models: BTreeMap::new(),
        }
    }
}

impl HealthConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> CoreResult<()> {
        let bad = |m: &str| Err(CoreError::Config(format!("[health] {m}")));
        if self.interval_secs == 0 {
            return bad("interval_secs must be > 0");
        }
        if self.never_served_failures == 0 {
            return bad("never_served_failures must be > 0");
        }
        if self.success_quiet_secs <= 0 {
            return bad("success_quiet_secs must be > 0");
        }
        if self.persistent_failure_hours <= 0 || self.persistent_failure_min_attempts == 0 {
            return bad("persistent_failure_hours and persistent_failure_min_attempts must be > 0");
        }
        if self.tenant_drain_hours <= 0 {
            return bad("tenant_drain_hours must be > 0");
        }
        if self.probe_backoff_hours.is_empty() || self.probe_backoff_hours.iter().any(|h| *h <= 0) {
            return bad("probe_backoff_hours must list at least one positive number of hours");
        }
        if self.probe_timeout_secs == 0 {
            return bad("probe_timeout_secs must be > 0");
        }
        Ok(())
    }

    /// The wait before re-probe number `step` (0-based) of a broken account.
    pub fn backoff(&self, step: u32) -> Duration {
        let i = (step as usize).min(self.probe_backoff_hours.len().saturating_sub(1));
        Duration::hours(self.probe_backoff_hours.get(i).copied().unwrap_or(24))
    }
}

/// Where an attempt was seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptSource {
    Lease,
    DataPlane,
}

/// One try at serving: a grant lease or a data-plane turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub at: DateTime<Utc>,
    pub ok: bool,
    pub source: AttemptSource,
}

/// Feedback outcomes that mean the lease failed.
fn is_failure_outcome(o: &str) -> bool {
    matches!(
        o,
        "rate_limited" | "quota_exhausted" | "unauthorized" | "validation_required"
    )
}

/// A `usage` report that carries tokens: the lease served.
fn usage_served(r: &LedgerRow) -> bool {
    r.entry.outcome.as_deref() == Some("usage")
        && r.entry
            .usage
            .is_some_and(|u| u.output.unwrap_or(0) > 0 || u.requests.unwrap_or(0) > 0)
}

/// Whether a row about `(lease, model)` speaks for a lease `(id, model)`:
/// the same lease id when both name one, else the same model (or either
/// names none).
fn same_lease(lease: (Option<&str>, Option<&str>), row: (Option<&str>, Option<&str>)) -> bool {
    match (lease.0, row.0) {
        (Some(a), Some(b)) => a == b,
        _ => match (lease.1, row.1) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        },
    }
}

/// Attempts in one account's ledger rows (sorted by time, then id):
///
/// - each `lease` is a failure when a `limit` row, or failure feedback
///   (`rate_limited`, `quota_exhausted`, `unauthorized`,
///   `validation_required`), about it arrives within `quiet` after it; a
///   success when an `ok` (or token-carrying `usage`) report names it, or
///   when `quiet` has passed with no failure; pending (left out) before
///   that;
/// - a data-plane `limit` row is a failed data-plane attempt.
///
/// `invalid_argument` is a request problem, not an account one: it never
/// fails a lease.
pub fn attempts_from_ledger(
    rows: &[&LedgerRow],
    quiet: Duration,
    now: DateTime<Utc>,
) -> Vec<Attempt> {
    let mut out = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        let e = &r.entry;
        match e.kind {
            LedgerKind::Lease => {
                let me = (e.lease_id.as_deref(), e.model.as_deref());
                let mut failed = false;
                let mut served = false;
                for later in rows[i + 1..].iter() {
                    let l = &later.entry;
                    // Later rows are never after `now`: past the quiet
                    // period the lease has already counted as served.
                    if l.ts - e.ts > quiet {
                        break;
                    }
                    if !same_lease(me, (l.lease_id.as_deref(), l.model.as_deref())) {
                        continue;
                    }
                    match l.kind {
                        LedgerKind::Limit if l.source != SOURCE_DATA_PLANE => failed = true,
                        LedgerKind::Feedback => {
                            let o = l.outcome.as_deref().unwrap_or("");
                            if is_failure_outcome(o) {
                                failed = true;
                            } else if (o == "ok" || usage_served(later))
                                && e.lease_id.is_some()
                                && l.lease_id == e.lease_id
                            {
                                served = true;
                            }
                        }
                        _ => {}
                    }
                    if failed || served {
                        break;
                    }
                }
                let ok = if failed {
                    Some(false)
                } else if served || now - e.ts >= quiet {
                    Some(true)
                } else {
                    None
                };
                if let Some(ok) = ok {
                    out.push(Attempt {
                        at: e.ts,
                        ok,
                        source: AttemptSource::Lease,
                    });
                }
            }
            LedgerKind::Limit if e.source == SOURCE_DATA_PLANE => {
                out.push(Attempt {
                    at: e.ts,
                    ok: false,
                    source: AttemptSource::DataPlane,
                });
            }
            _ => {}
        }
    }
    out
}

/// One account's stored health.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthRecord {
    pub account_id: String,
    pub state: HealthState,
    pub reason: Option<HealthReason>,
    /// When the current state (and reason) began.
    pub since: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Evidence before this is ignored: the last sign-in, re-enable or
    /// passing probe (`None`: judged over [`HEALTH_LOOKBACK_DAYS`]).
    pub epoch_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    /// Whether the account was enabled at the last evaluation (a change to
    /// enabled starts a new epoch).
    pub enabled: bool,
    /// The Workspace domain at the last evaluation (never an email).
    pub domain: Option<String>,
    /// Counts behind the verdict ([`Evidence`]).
    pub evidence: Option<EvidenceCounts>,
    pub last_probe: Option<ProbeResult>,
    /// When the next automatic probe is due (`None`: none planned).
    pub probe_due_at: Option<DateTime<Utc>>,
    /// Re-probes of a broken account so far (backoff step).
    pub probe_step: u32,
    /// UTC day and count of automatic probes that day.
    pub probe_day: Option<NaiveDate>,
    pub probe_day_count: u32,
    /// The `(state, reason)` last written to the activity log, and when.
    pub reported: Option<(HealthState, Option<HealthReason>)>,
    pub reported_at: Option<DateTime<Utc>>,
}

impl HealthRecord {
    /// A record for an account seen for the first time: healthy, judged on
    /// its history (an account that never failed stays as it was).
    pub fn new(account_id: &str, now: DateTime<Utc>) -> Self {
        Self {
            account_id: account_id.to_string(),
            state: HealthState::Healthy,
            reason: None,
            since: now,
            updated_at: now,
            epoch_at: None,
            last_success_at: None,
            enabled: true,
            domain: None,
            evidence: None,
            last_probe: None,
            probe_due_at: None,
            probe_step: 0,
            probe_day: None,
            probe_day_count: 0,
            reported: None,
            reported_at: None,
        }
    }

    /// Start a new epoch at `now` (sign-in or re-enable): `unverified`,
    /// with a probe due straight away.
    pub fn start_epoch(&mut self, now: DateTime<Utc>) {
        self.epoch_at = Some(now);
        self.set_state(HealthState::Unverified, None, now);
        self.probe_due_at = Some(now);
        self.probe_step = 0;
    }

    /// Move to `(state, reason)`; `since` changes only when either does.
    pub fn set_state(
        &mut self,
        state: HealthState,
        reason: Option<HealthReason>,
        now: DateTime<Utc>,
    ) {
        if self.state != state || self.reason != reason {
            self.state = state;
            self.reason = reason;
            self.since = now;
        }
        self.updated_at = now;
    }

    /// Whether an automatic probe may run at `now` under `cap` per day.
    pub fn probe_allowed(&self, now: DateTime<Utc>, cap: u32) -> bool {
        self.probe_day != Some(now.date_naive()) || self.probe_day_count < cap
    }

    /// Count an automatic probe at `now` towards the daily cap.
    pub fn count_probe(&mut self, now: DateTime<Utc>) {
        let d = now.date_naive();
        if self.probe_day == Some(d) {
            self.probe_day_count = self.probe_day_count.saturating_add(1);
        } else {
            self.probe_day = Some(d);
            self.probe_day_count = 1;
        }
    }
}

/// The counts a verdict was drawn from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EvidenceCounts {
    /// Since the epoch.
    pub failed: u32,
    pub succeeded: u32,
    /// Inside the `PERSISTENT_FAILURE` window (after the epoch).
    pub window_attempts: u32,
    pub window_succeeded: u32,
}

/// What one account's evaluation sees.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Evidence {
    /// Lease and data-plane attempts, any order.
    pub attempts: Vec<Attempt>,
    /// The credential was rejected (needs sign-in).
    pub needs_signin: bool,
    /// Google wants the account verified.
    pub validation_required: bool,
    /// Currently limited: a hard lock, or no eligible window.
    pub limited: bool,
}

/// What [`evaluate_account`] decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    pub state: HealthState,
    pub reason: Option<HealthReason>,
    pub counts: EvidenceCounts,
    /// The newest success seen (to store).
    pub last_success_at: Option<DateTime<Utc>>,
    /// No success for the tenant-drain window while being tried or limited
    /// (an input to [`tenant_drain`]).
    pub failing: bool,
    /// A success in the tenant-drain window.
    pub serving: bool,
}

/// Judge one account from `ev`, given its stored record. Pure.
///
/// Order: sign-in and verification blocks first; then any success after the
/// current state began returns it to `healthy` (an `unverified` account
/// with a success since its epoch, too); then `NEVER_SERVED`, then
/// `PERSISTENT_FAILURE`. A `broken` or `suspect` account with no new success
/// keeps its state and reason (evidence ageing out never heals it); an
/// `unverified` one stays so until a success or a passing probe.
pub fn evaluate_account(
    rec: &HealthRecord,
    ev: &Evidence,
    cfg: &HealthConfig,
    now: DateTime<Utc>,
) -> Verdict {
    let epoch = rec
        .epoch_at
        .unwrap_or(now - Duration::days(HEALTH_LOOKBACK_DAYS));
    let window = (now - Duration::hours(cfg.persistent_failure_hours)).max(epoch);
    let drain_from = now - Duration::hours(cfg.tenant_drain_hours);
    let mut counts = EvidenceCounts::default();
    let mut newest_ok = rec.last_success_at;
    let mut drain_attempts = 0u32;
    for a in &ev.attempts {
        if a.ok {
            newest_ok = newest_ok.max(Some(a.at));
        }
        if a.at >= epoch {
            if a.ok {
                counts.succeeded += 1;
            } else {
                counts.failed += 1;
            }
        }
        if a.at >= window {
            counts.window_attempts += 1;
            if a.ok {
                counts.window_succeeded += 1;
            }
        }
        if a.at >= drain_from && !a.ok {
            drain_attempts += 1;
        }
    }
    // A success stored earlier (data plane, or a lease read before) counts
    // where it falls.
    if let Some(t) = rec.last_success_at {
        if t >= epoch && counts.succeeded == 0 {
            counts.succeeded = 1;
        }
        if t >= window && counts.window_succeeded == 0 {
            counts.window_succeeded = 1;
        }
    }
    let serving = newest_ok.is_some_and(|t| t >= drain_from);
    let failing = !serving && (ev.limited || drain_attempts > 0);
    let verdict = |state, reason| Verdict {
        state,
        reason,
        counts,
        last_success_at: newest_ok,
        failing,
        serving,
    };

    if ev.needs_signin {
        return verdict(HealthState::Broken, Some(HealthReason::Signin));
    }
    if ev.validation_required {
        return verdict(HealthState::Broken, Some(HealthReason::Auth));
    }
    // A block that has cleared: judge afresh from the evidence below.
    let mirrored = matches!(rec.reason, Some(HealthReason::Signin | HealthReason::Auth));
    // Any real success after the current state began heals it.
    let healed = newest_ok.is_some_and(|t| t >= rec.since && t >= epoch);
    if healed && rec.state != HealthState::Healthy {
        return verdict(HealthState::Healthy, None);
    }
    if counts.succeeded == 0 && counts.failed >= cfg.never_served_failures {
        return verdict(HealthState::Broken, Some(HealthReason::NeverServed));
    }
    if counts.window_succeeded == 0 && counts.window_attempts >= cfg.persistent_failure_min_attempts
    {
        return verdict(HealthState::Broken, Some(HealthReason::PersistentFailure));
    }
    match rec.state {
        // Sticky until a success or a passing probe.
        HealthState::Broken | HealthState::Suspect if !mirrored => verdict(rec.state, rec.reason),
        HealthState::Unverified if counts.succeeded == 0 => verdict(HealthState::Unverified, None),
        // A cleared sign-in block with no success yet since the epoch.
        _ if mirrored && rec.epoch_at.is_some() && counts.succeeded == 0 => {
            verdict(HealthState::Unverified, None)
        }
        _ => verdict(HealthState::Healthy, None),
    }
}

/// One account's input to [`tenant_drain`].
#[derive(Debug, Clone, PartialEq)]
pub struct DrainMember {
    pub account_id: String,
    pub domain: String,
    pub plan_tier: String,
    pub failing: bool,
    pub serving: bool,
}

/// A Workspace domain whose every enabled account is drained.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DrainedDomain {
    pub domain: String,
    pub plan_tier: String,
    pub accounts: Vec<String>,
}

/// Domains that are drained: every member is failing (no success for the
/// window while tried or limited), and some account of the same plan on
/// another domain is serving. Pure.
pub fn tenant_drain(members: &[DrainMember]) -> Vec<DrainedDomain> {
    let mut by_domain: BTreeMap<(&str, &str), Vec<&DrainMember>> = BTreeMap::new();
    for m in members {
        by_domain
            .entry((m.plan_tier.as_str(), m.domain.as_str()))
            .or_default()
            .push(m);
    }
    let mut out = Vec::new();
    for ((plan, domain), ms) in &by_domain {
        if ms.is_empty() || !ms.iter().all(|m| m.failing) {
            continue;
        }
        let others_serve = members
            .iter()
            .any(|m| m.plan_tier == *plan && m.domain != *domain && m.serving);
        if others_serve {
            out.push(DrainedDomain {
                domain: domain.to_string(),
                plan_tier: plan.to_string(),
                accounts: ms.iter().map(|m| m.account_id.clone()).collect(),
            });
        }
    }
    out
}

/// What a probe result does to a record (shared by every trigger).
///
/// - Passed: `healthy`, a new epoch (earlier failures no longer count) and
///   the backoff reset.
/// - Failed on an account already `broken`: the state and reason stay; the
///   next re-probe moves one backoff step on.
/// - Failed otherwise: `broken PROBE_FAILED` for an auth, permission or
///   ToS error, or a quota error on an account with no success since its
///   epoch (the seat that never served); else `suspect PROBE_FAILED`.
pub fn apply_probe(rec: &mut HealthRecord, p: &ProbeResult, cfg: &HealthConfig) {
    let now = p.at;
    rec.last_probe = Some(p.clone());
    rec.updated_at = now;
    if p.ok {
        rec.epoch_at = Some(now);
        rec.set_state(HealthState::Healthy, None, now);
        rec.probe_due_at = None;
        rec.probe_step = 0;
        return;
    }
    if rec.state == HealthState::Broken {
        rec.probe_step = rec.probe_step.saturating_add(1);
        rec.probe_due_at = Some(now + cfg.backoff(rec.probe_step));
        return;
    }
    let never_served = rec
        .last_success_at
        .is_none_or(|t| rec.epoch_at.is_some_and(|e| t < e));
    let broken = match p.error_class.unwrap_or(ProbeErrorClass::Unknown) {
        ProbeErrorClass::Auth | ProbeErrorClass::Permission | ProbeErrorClass::TosSuspended => true,
        ProbeErrorClass::Quota => never_served,
        ProbeErrorClass::ModelDisabled | ProbeErrorClass::Unknown => false,
    };
    if broken {
        rec.set_state(HealthState::Broken, Some(HealthReason::ProbeFailed), now);
        rec.probe_step = 0;
        rec.probe_due_at = Some(now + cfg.backoff(0));
    } else {
        rec.set_state(HealthState::Suspect, Some(HealthReason::ProbeFailed), now);
        rec.probe_due_at = None;
    }
}

/// The live health of every account, read on the routing hot path, and the
/// data-plane outcomes seen since start (fed back into evaluations).
#[derive(Debug)]
pub struct HealthBoard {
    states: RwLock<HashMap<String, (HealthState, Option<HealthReason>)>>,
    enforce: AtomicBool,
    outcomes: RwLock<HashMap<String, VecDeque<Attempt>>>,
}

impl Default for HealthBoard {
    fn default() -> Self {
        Self {
            states: RwLock::new(HashMap::new()),
            enforce: AtomicBool::new(true),
            outcomes: RwLock::new(HashMap::new()),
        }
    }
}

impl HealthBoard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self, account_id: &str) -> HealthState {
        self.states
            .read()
            .get(account_id)
            .map(|s| s.0)
            .unwrap_or_default()
    }

    pub fn get(&self, account_id: &str) -> (HealthState, Option<HealthReason>) {
        self.states
            .read()
            .get(account_id)
            .copied()
            .unwrap_or_default()
    }

    /// Set an account's state; `healthy` removes the entry.
    pub fn set(&self, account_id: &str, state: HealthState, reason: Option<HealthReason>) {
        let mut g = self.states.write();
        if state == HealthState::Healthy {
            g.remove(account_id);
        } else {
            g.insert(account_id.to_string(), (state, reason));
        }
    }

    pub fn remove(&self, account_id: &str) {
        self.states.write().remove(account_id);
        self.outcomes.write().remove(account_id);
    }

    pub fn enforce(&self) -> bool {
        self.enforce.load(Ordering::Relaxed)
    }

    pub fn set_enforce(&self, on: bool) {
        self.enforce.store(on, Ordering::Relaxed);
    }

    /// Whether routing must skip the account (`broken`, enforced).
    pub fn excluded(&self, account_id: &str) -> Option<HealthReason> {
        if !self.enforce() {
            return None;
        }
        match self.get(account_id) {
            (HealthState::Broken, r) => Some(r.unwrap_or(HealthReason::NeverServed)),
            _ => None,
        }
    }

    /// Routing rank of the account (`0` when not enforced).
    pub fn rank(&self, account_id: &str) -> u8 {
        if self.enforce() {
            self.state(account_id).rank()
        } else {
            0
        }
    }

    fn push(&self, account_id: &str, a: Attempt) {
        let mut g = self.outcomes.write();
        let q = g.entry(account_id.to_string()).or_default();
        q.push_back(a);
        while q.len() > MAX_LIVE_OUTCOMES {
            q.pop_front();
        }
    }

    /// A data-plane turn on the account succeeded (sent at `at`). A
    /// suspect, unverified or broken account is routable again at once; the
    /// next evaluation stores it.
    pub fn note_success(&self, account_id: &str, at: DateTime<Utc>) {
        self.push(
            account_id,
            Attempt {
                at,
                ok: true,
                source: AttemptSource::DataPlane,
            },
        );
        if self.states.read().contains_key(account_id) {
            self.states.write().remove(account_id);
        }
    }

    /// A data-plane turn on the account was refused for the account itself
    /// (a hard limit or a rejected credential).
    pub fn note_failure(&self, account_id: &str, at: DateTime<Utc>) {
        self.push(
            account_id,
            Attempt {
                at,
                ok: false,
                source: AttemptSource::DataPlane,
            },
        );
    }

    /// The data-plane outcomes of the account kept in memory.
    pub fn outcomes(&self, account_id: &str) -> Vec<Attempt> {
        self.outcomes
            .read()
            .get(account_id)
            .map(|q| q.iter().copied().collect())
            .unwrap_or_default()
    }
}

/// The account id of an account-wide routing key (`acct:<id>`, never
/// `acct:<id>:<model>`).
pub fn account_of_key(key: &str) -> Option<&str> {
    key.strip_prefix("acct:").filter(|id| !id.contains(':'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage_study::{NewLedgerEntry, ReportedUsage, SOURCE_GRANT};

    fn t(secs: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-16T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + Duration::seconds(secs)
    }

    fn row(id: i64, e: NewLedgerEntry) -> LedgerRow {
        LedgerRow { id, entry: e }
    }

    fn lease(id: i64, at: i64, lease: &str) -> LedgerRow {
        let mut e = NewLedgerEntry::new(t(at), LedgerKind::Lease, SOURCE_GRANT, "a");
        e.lease_id = Some(lease.into());
        e.model = Some("m".into());
        row(id, e)
    }

    fn feedback(id: i64, at: i64, lease: Option<&str>, outcome: &str) -> LedgerRow {
        let mut e = NewLedgerEntry::new(t(at), LedgerKind::Feedback, SOURCE_GRANT, "a");
        e.lease_id = lease.map(str::to_string);
        e.model = Some("m".into());
        e.outcome = Some(outcome.into());
        row(id, e)
    }

    fn limit(id: i64, at: i64, source: &str) -> LedgerRow {
        let mut e = NewLedgerEntry::new(t(at), LedgerKind::Limit, source, "a");
        e.model = Some("m".into());
        row(id, e)
    }

    fn attempts(rows: &[LedgerRow], now: i64) -> Vec<Attempt> {
        let refs: Vec<&LedgerRow> = rows.iter().collect();
        attempts_from_ledger(&refs, Duration::seconds(120), t(now))
    }

    #[test]
    fn wire_names_round_trip() {
        for s in HealthState::ALL {
            assert_eq!(HealthState::parse(s.as_str()), Some(s));
            assert_eq!(
                serde_json::to_string(&s).unwrap(),
                format!("\"{}\"", s.as_str())
            );
        }
        for r in HealthReason::ALL {
            assert_eq!(HealthReason::parse(r.as_str()), Some(r));
            assert_eq!(
                serde_json::to_string(&r).unwrap(),
                format!("\"{}\"", r.as_str())
            );
        }
        for c in ProbeErrorClass::ALL {
            assert_eq!(ProbeErrorClass::parse(c.as_str()), Some(c));
            assert_eq!(
                serde_json::to_string(&c).unwrap(),
                format!("\"{}\"", c.as_str())
            );
        }
        assert_eq!(HealthState::parse("nope"), None);
    }

    #[test]
    fn probe_errors_are_classified() {
        use ProbeErrorClass::*;
        let cases = [
            ("429 RESOURCE_EXHAUSTED: QUOTA_EXHAUSTED for model", Quota),
            ("You have exhausted your capacity on this model.", Quota),
            (
                "401 UNAUTHENTICATED: token has been expired or revoked",
                Auth,
            ),
            ("Verify your account to continue.", Auth),
            ("403 PERMISSION_DENIED: caller lacks permission", Permission),
            (
                "This account has been suspended for violating the Terms of Service",
                TosSuspended,
            ),
            (
                "403 PERMISSION_DENIED: account disabled: terms of service violation",
                TosSuspended,
            ),
            ("model not found: gemini-x", ModelDisabled),
            ("This model is not available for your plan", ModelDisabled),
            ("connection reset by peer", Unknown),
        ];
        for (text, want) in cases {
            assert_eq!(classify_probe_error(text), want, "{text}");
        }
    }

    #[test]
    fn probe_error_text_is_scrubbed_and_capped() {
        let raw = format!(
            "QUOTA_EXHAUSTED for user@example.com with token ya29.{} at https://x.example/a?code=secret {}",
            "a".repeat(80),
            "z".repeat(600)
        );
        let p = ProbeResult::failed(t(0), &raw, 12, None);
        let e = p.error.unwrap();
        assert!(e.chars().count() <= PROBE_ERROR_MAX);
        assert!(!e.contains("user@example.com"));
        assert!(!e.contains("ya29."));
        assert!(!e.contains("code=secret"));
        assert_eq!(p.error_class, Some(ProbeErrorClass::Quota));
    }

    #[test]
    fn leases_fail_on_feedback_or_limits_inside_the_quiet_period() {
        let rows = vec![
            lease(1, 0, "l1"),
            feedback(2, 5, Some("l1"), "quota_exhausted"),
            lease(3, 1000, "l2"),
            limit(4, 1003, SOURCE_GRANT),
            // Served: no failure inside 120 s.
            lease(5, 2000, "l3"),
            feedback(6, 2300, Some("l3"), "quota_exhausted"),
            // An `ok` naming it marks a lease served at once.
            lease(7, 3000, "l4"),
            feedback(8, 3010, Some("l4"), "ok"),
            // `invalid_argument` never fails a lease.
            lease(9, 4000, "l6"),
            feedback(10, 4001, Some("l6"), "invalid_argument"),
            // A data-plane limit is a failed data-plane attempt.
            limit(11, 4100, SOURCE_DATA_PLANE),
            // Pending: too young, no report.
            lease(12, 4150, "l5"),
        ];
        let a = attempts(&rows, 4200);
        let got: Vec<(i64, bool, AttemptSource)> = a
            .iter()
            .map(|a| ((a.at - t(0)).num_seconds(), a.ok, a.source))
            .collect();
        use AttemptSource::*;
        assert_eq!(
            got,
            vec![
                (0, false, Lease),
                (1000, false, Lease),
                (2000, true, Lease),
                (3000, true, Lease),
                (4000, true, Lease),
                (4100, false, DataPlane),
            ]
        );
    }

    #[test]
    fn a_report_about_another_lease_never_fails_this_one() {
        let rows = vec![
            lease(1, 0, "l1"),
            lease(2, 1, "l2"),
            feedback(3, 5, Some("l2"), "quota_exhausted"),
        ];
        let a = attempts(&rows, 500);
        assert_eq!(
            a.iter().map(|a| a.ok).collect::<Vec<_>>(),
            vec![true, false]
        );
    }

    #[test]
    fn a_usage_report_with_tokens_marks_its_lease_served() {
        let mut fb = feedback(2, 10, Some("l1"), "usage");
        fb.entry.usage = Some(ReportedUsage {
            output: Some(5),
            ..Default::default()
        });
        let a = attempts(&[lease(1, 0, "l1"), fb], 30);
        assert_eq!(a.len(), 1);
        assert!(a[0].ok);
    }

    fn ev(attempts: Vec<Attempt>) -> Evidence {
        Evidence {
            attempts,
            ..Default::default()
        }
    }

    fn fails(from: i64, n: i64, step: i64) -> Vec<Attempt> {
        (0..n)
            .map(|i| Attempt {
                at: t(from + i * step),
                ok: false,
                source: AttemptSource::Lease,
            })
            .collect()
    }

    fn ok_at(at: i64) -> Attempt {
        Attempt {
            at: t(at),
            ok: true,
            source: AttemptSource::Lease,
        }
    }

    #[test]
    fn never_served_needs_the_threshold_and_no_success() {
        let cfg = HealthConfig::default();
        let mut rec = HealthRecord::new("a", t(0));
        rec.start_epoch(t(0));
        let v = evaluate_account(&rec, &ev(fails(10, 9, 10)), &cfg, t(200));
        assert_eq!((v.state, v.reason), (HealthState::Unverified, None));
        let v = evaluate_account(&rec, &ev(fails(10, 10, 10)), &cfg, t(200));
        assert_eq!(
            (v.state, v.reason),
            (HealthState::Broken, Some(HealthReason::NeverServed))
        );
        assert_eq!(v.counts.failed, 10);
        // One success since the epoch: never NEVER_SERVED.
        let mut a = fails(10, 30, 10);
        a.push(ok_at(5));
        let v = evaluate_account(&rec, &ev(a), &cfg, t(400));
        assert_eq!(v.state, HealthState::Healthy);
    }

    #[test]
    fn failures_before_the_epoch_do_not_count() {
        let cfg = HealthConfig::default();
        let mut rec = HealthRecord::new("a", t(0));
        rec.start_epoch(t(1000));
        let v = evaluate_account(&rec, &ev(fails(0, 50, 10)), &cfg, t(1100));
        assert_eq!(v.state, HealthState::Unverified);
    }

    #[test]
    fn persistent_failure_after_an_earlier_success() {
        let cfg = HealthConfig::default();
        let mut rec = HealthRecord::new("a", t(0));
        // Served once, more than 12 hours before the failures below.
        rec.last_success_at = Some(t(-13 * 3600));
        // 19 failures in the window: not yet.
        let v = evaluate_account(&rec, &ev(fails(3600, 19, 600)), &cfg, t(4 * 3600 + 3600));
        assert_eq!(v.state, HealthState::Healthy);
        let v = evaluate_account(&rec, &ev(fails(3600, 20, 600)), &cfg, t(5 * 3600));
        assert_eq!(
            (v.state, v.reason),
            (HealthState::Broken, Some(HealthReason::PersistentFailure))
        );
        // A success inside the window: healthy.
        let mut a = fails(3600, 30, 600);
        a.push(ok_at(4 * 3600));
        let v = evaluate_account(&rec, &ev(a), &cfg, t(8 * 3600));
        assert_eq!(v.state, HealthState::Healthy);
    }

    #[test]
    fn broken_is_sticky_until_a_success() {
        let cfg = HealthConfig::default();
        let mut rec = HealthRecord::new("a", t(0));
        rec.set_state(HealthState::Broken, Some(HealthReason::NeverServed), t(100));
        // Evidence aged out: still broken.
        let v = evaluate_account(&rec, &ev(vec![]), &cfg, t(100 * 3600));
        assert_eq!(
            (v.state, v.reason),
            (HealthState::Broken, Some(HealthReason::NeverServed))
        );
        // A success before it broke changes nothing.
        let v = evaluate_account(&rec, &ev(vec![ok_at(50)]), &cfg, t(200));
        assert_eq!(v.state, HealthState::Broken);
        // The first success after: healthy, reason cleared.
        let v = evaluate_account(&rec, &ev(vec![ok_at(150)]), &cfg, t(200));
        assert_eq!((v.state, v.reason), (HealthState::Healthy, None));
        assert_eq!(v.last_success_at, Some(t(150)));
    }

    #[test]
    fn signin_and_verification_blocks_are_mirrored_and_cleared() {
        let cfg = HealthConfig::default();
        let rec = HealthRecord::new("a", t(0));
        let mut e = ev(vec![]);
        e.needs_signin = true;
        let v = evaluate_account(&rec, &e, &cfg, t(10));
        assert_eq!(
            (v.state, v.reason),
            (HealthState::Broken, Some(HealthReason::Signin))
        );
        e.needs_signin = false;
        e.validation_required = true;
        let v = evaluate_account(&rec, &e, &cfg, t(10));
        assert_eq!(
            (v.state, v.reason),
            (HealthState::Broken, Some(HealthReason::Auth))
        );
        // Cleared: healthy again (a legacy account with no epoch).
        let mut r2 = rec.clone();
        r2.set_state(HealthState::Broken, Some(HealthReason::Signin), t(10));
        let v = evaluate_account(&r2, &ev(vec![]), &cfg, t(20));
        assert_eq!(v.state, HealthState::Healthy);
    }

    #[test]
    fn tenant_drain_needs_a_serving_domain_of_the_same_plan() {
        let m = |id: &str, domain: &str, plan: &str, failing: bool, serving: bool| DrainMember {
            account_id: id.into(),
            domain: domain.into(),
            plan_tier: plan.into(),
            failing,
            serving,
        };
        let ws = "ws-teams";
        let members = vec![
            m("p1", "drained.example", ws, true, false),
            m("p2", "drained.example", ws, true, false),
            m("j1", "other.example", ws, false, true),
            // Another plan's drained domain: nobody of its plan serves.
            m("x1", "lonely.example", "ws-other", true, false),
        ];
        let d = tenant_drain(&members);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].domain, "drained.example");
        assert_eq!(d[0].accounts, vec!["p1".to_string(), "p2".to_string()]);
        // One member still fine: not drained.
        let mut m2 = members.clone();
        m2[1].failing = false;
        assert!(tenant_drain(&m2).is_empty());
    }

    #[test]
    fn probes_heal_flag_and_back_off() {
        let cfg = HealthConfig::default();
        let mut rec = HealthRecord::new("a", t(0));
        rec.start_epoch(t(0));
        // A quota error on a seat that never served: broken.
        apply_probe(
            &mut rec,
            &ProbeResult::failed(t(10), "QUOTA_EXHAUSTED", 5, None),
            &cfg,
        );
        assert_eq!(
            (rec.state, rec.reason),
            (HealthState::Broken, Some(HealthReason::ProbeFailed))
        );
        assert_eq!(rec.probe_due_at, Some(t(10) + Duration::hours(5)));
        // Re-probes back off 5h -> 10h -> daily.
        apply_probe(
            &mut rec,
            &ProbeResult::failed(t(20), "QUOTA_EXHAUSTED", 5, None),
            &cfg,
        );
        assert_eq!(rec.probe_due_at, Some(t(20) + Duration::hours(10)));
        apply_probe(
            &mut rec,
            &ProbeResult::failed(t(30), "QUOTA_EXHAUSTED", 5, None),
            &cfg,
        );
        assert_eq!(rec.probe_due_at, Some(t(30) + Duration::hours(24)));
        apply_probe(
            &mut rec,
            &ProbeResult::failed(t(40), "QUOTA_EXHAUSTED", 5, None),
            &cfg,
        );
        assert_eq!(rec.probe_due_at, Some(t(40) + Duration::hours(24)));
        // A pass heals, starts a new epoch and resets the backoff.
        apply_probe(&mut rec, &ProbeResult::passed(t(50), 900, None), &cfg);
        assert_eq!((rec.state, rec.reason), (HealthState::Healthy, None));
        assert_eq!(rec.epoch_at, Some(t(50)));
        assert_eq!((rec.probe_step, rec.probe_due_at), (0, None));
        // A quota error on an account that served since: only suspect.
        rec.last_success_at = Some(t(60));
        apply_probe(
            &mut rec,
            &ProbeResult::failed(t(70), "429 rate limit", 5, None),
            &cfg,
        );
        assert_eq!(
            (rec.state, rec.reason),
            (HealthState::Suspect, Some(HealthReason::ProbeFailed))
        );
        // An auth error is always broken.
        let mut r2 = HealthRecord::new("b", t(0));
        r2.last_success_at = Some(t(1));
        apply_probe(
            &mut r2,
            &ProbeResult::failed(t(5), "401 UNAUTHENTICATED", 5, None),
            &cfg,
        );
        assert_eq!(r2.state, HealthState::Broken);
    }

    #[test]
    fn the_daily_probe_cap_resets_each_utc_day() {
        let mut rec = HealthRecord::new("a", t(0));
        for _ in 0..4 {
            assert!(rec.probe_allowed(t(3600), 4));
            rec.count_probe(t(3600));
        }
        assert!(!rec.probe_allowed(t(7200), 4));
        assert!(rec.probe_allowed(t(86_400 + 1), 4));
        rec.count_probe(t(86_400 + 1));
        assert_eq!(rec.probe_day_count, 1);
    }

    #[test]
    fn the_board_excludes_ranks_and_heals_on_success() {
        let b = HealthBoard::new();
        b.set("a", HealthState::Broken, Some(HealthReason::NeverServed));
        b.set("s", HealthState::Suspect, Some(HealthReason::ProbeFailed));
        b.set("u", HealthState::Unverified, None);
        assert_eq!(b.excluded("a"), Some(HealthReason::NeverServed));
        assert_eq!((b.rank("h"), b.rank("u"), b.rank("s")), (0, 1, 2));
        b.set_enforce(false);
        assert_eq!(b.excluded("a"), None);
        assert_eq!(b.rank("s"), 0);
        b.set_enforce(true);
        b.note_success("a", t(5));
        assert_eq!(b.excluded("a"), None);
        assert_eq!(b.outcomes("a").len(), 1);
        for i in 0..(MAX_LIVE_OUTCOMES as i64 + 10) {
            b.note_failure("z", t(i));
        }
        assert_eq!(b.outcomes("z").len(), MAX_LIVE_OUTCOMES);
        assert_eq!(account_of_key("acct:a"), Some("a"));
        assert_eq!(account_of_key("acct:a:model"), None);
        assert_eq!(account_of_key("api:a"), None);
    }

    #[test]
    fn config_defaults_and_validation() {
        let c = HealthConfig::default();
        assert!(c.enforce && c.probe);
        assert_eq!(
            (
                c.never_served_failures,
                c.persistent_failure_hours,
                c.persistent_failure_min_attempts
            ),
            (10, 12, 20)
        );
        assert_eq!((c.tenant_drain_hours, c.probe_daily_cap), (6, 4));
        c.validate().unwrap();
        let mut bad = c.clone();
        bad.probe_backoff_hours.clear();
        assert!(bad.validate().is_err());
        assert_eq!(c.backoff(0), Duration::hours(5));
        assert_eq!(c.backoff(1), Duration::hours(10));
        assert_eq!(c.backoff(7), Duration::hours(24));
    }
}
