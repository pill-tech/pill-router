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
//! - [`HealthReason::TenantDrain`]: a whole Workspace domain (`ws-*` plans) is
//!   out. Either every enabled account of it is limited or failing with no
//!   success for [`HealthConfig::tenant_drain_hours`], while accounts of the
//!   same plan on another domain serve ([`tenant_drain`]); or enough of its
//!   accounts were refused while their own quota windows showed room, and
//!   none recorded use since ([`domain_cutoff`]). Each account and the domain
//!   are flagged, and held until the domain serves or a test turn passes.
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
use crate::quota::{AccountQuota, BucketKey, QuotaBucket, is_gemini_family};
use crate::routing::GRANT_QUOTA_SETTLE_SECS;
use crate::usage_study::{
    LedgerKind, LedgerRow, QuotaHistoryRow, QuotaSource, SOURCE_GRANT, sanitize_text,
    sanitize_text_known,
};

/// Longest probe error text kept (characters).
pub const PROBE_ERROR_MAX: usize = 300;

/// [`ProbeResult::trigger`] of a probe the operator asked for.
pub const PROBE_TRIGGER_MANUAL: &str = "manual";
/// Data-plane outcomes kept in memory per account.
pub const MAX_LIVE_OUTCOMES: usize = 256;
/// How far back an evaluation reads ledger rows at most.
pub const HEALTH_LOOKBACK_DAYS: i64 = 14;
/// Most ledger rows one account's evaluation reads (the newest).
pub const HEALTH_MAX_LEDGER_ROWS: usize = 5000;

/// A Gemini window used less than this (percent) still had room: a quota
/// refusal then was not about the account's own window.
pub const ROOM_MAX_USED_PCT: f64 = 90.0;
/// How far before a refusal the last quota reading may lie. Unchanged windows
/// are written once an hour, so an older one says nothing about that moment.
pub const ROOM_LOOKBACK_HOURS: i64 = 3;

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

/// Whether `t` holds the status code `code` as a number of its own (not
/// inside a longer run of digits: `429` but not `14290`).
fn has_code(t: &str, code: &str) -> bool {
    t.match_indices(code).any(|(i, m)| {
        let before = t[..i].chars().next_back();
        let after = t[i + m.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_digit()) && !after.is_some_and(|c| c.is_ascii_digit())
    })
}

/// Whether `c` can be part of a model id (`claude-x`, `a/b.c_d`).
fn is_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/')
}

/// Whether `t` (lowercase) names `model` (lowercase) as an id of its own:
/// not inside a longer id (`claude-x` but not `claude-x-2` or `a/claude-x`).
fn names_model(t: &str, model: &str) -> bool {
    t.match_indices(model).any(|(i, m)| {
        let before = t[..i].chars().next_back();
        let after = t[i + m.len()..].chars().next();
        !before.is_some_and(is_id_char) && !after.is_some_and(is_id_char)
    })
}

/// Whether `t` (lowercase) says the probed `model` does not exist, in one
/// of the narrow harness wordings that name it: "model `x` not found" (any
/// quoting or none), "model x does not exist", or an API `not_found_error`
/// naming it. Never a broad "model" + "not found" match: a lost session or
/// a missing file says nothing about the model.
fn model_missing(t: &str, model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    if m.is_empty() {
        return false;
    }
    let said = ["", "'", "`", "\""].iter().any(|q| {
        let named = format!("model {q}{m}{q}");
        t.match_indices(&named).any(|(i, n)| {
            let rest = &t[i + n.len()..];
            let bounded = !rest.starts_with(is_id_char);
            let rest = rest.trim_start_matches([' ', ':', ',']);
            bounded && (rest.starts_with("not found") || rest.starts_with("does not exist"))
        })
    });
    said || (t.contains("not_found_error") && names_model(t, &m))
}

/// Classify a probe's error text. Checked most specific first: a disabled
/// model before an account suspension ("model X has been disabled" is not a
/// terms-of-service matter), a suspension before a plain permission error.
/// Bare status codes count only as numbers of their own. See
/// [`classify_probe_error_for`] for a probe whose model is known.
pub fn classify_probe_error(text: &str) -> ProbeErrorClass {
    classify_probe_error_for(text, None)
}

/// [`classify_probe_error`] for a probe that ran `model` (when known): a
/// harness saying that very model does not exist ("model `x` not found",
/// "model x does not exist", an API `not_found_error` naming it) is
/// `model_disabled` too.
pub fn classify_probe_error_for(text: &str, model: Option<&str>) -> ProbeErrorClass {
    let t = text.to_ascii_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| t.contains(w));
    let model_words = model.is_some_and(|m| model_missing(&t, m))
        || any(&[
            "model not found",
            "model_not_found",
            "unknown model",
            "model is not available",
            "not available for your plan",
            // Antigravity: "Model 'x' is not available for the current
            // authentication method." (also covers a shortened "auth").
            "not available for the current auth",
            "not supported for this account",
            "model disabled",
            "model is disabled",
            "not enabled for",
            "does not have access to model",
            "unsupported model",
        ])
        || (t.contains("model") && t.contains("disabled") && !t.contains("account"));
    if model_words {
        ProbeErrorClass::ModelDisabled
    } else if any(&[
        "terms of service",
        "tos violation",
        "policy violation",
        "suspended",
        "account disabled",
        "account has been disabled",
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
        "out of quota",
        "limit reached",
        "reached your limit",
    ]) || has_code(&t, "429")
    {
        ProbeErrorClass::Quota
    } else if any(&[
        "unauthenticated",
        "unauthorized",
        "invalid_grant",
        "invalid credentials",
        "needs sign-in",
        "needs signin",
        "sign in again",
        "re-authenticate",
        "token expired",
        "token has been expired or revoked",
        "verify your account",
        "verification required",
    ]) || has_code(&t, "401")
    {
        ProbeErrorClass::Auth
    } else if any(&["permission_denied", "permission denied", "forbidden"]) || has_code(&t, "403") {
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

/// [`scrub_probe_error`] that also removes each value in `known` (the
/// account's own Cloud Code project id), as the lease ledger does.
pub fn scrub_probe_error_known(text: &str, known: &[&str]) -> Option<String> {
    sanitize_text_known(text, PROBE_ERROR_MAX, known)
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
    /// The model the probe ran (or tried last, when none answered), when it
    /// chose one.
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

    /// A failed probe: `raw` is classified (against `model`, see
    /// [`classify_probe_error_for`]), then scrubbed and capped.
    pub fn failed(at: DateTime<Utc>, raw: &str, latency_ms: u64, model: Option<String>) -> Self {
        let probed = model.clone();
        Self::failed_on(at, raw, latency_ms, model, probed.as_deref())
    }

    /// [`Self::failed`], classified against `probed`: the model the failing
    /// step ran on, which may be known when none was selected (`model`
    /// `None`: the harness default the session named).
    pub fn failed_on(
        at: DateTime<Utc>,
        raw: &str,
        latency_ms: u64,
        model: Option<String>,
        probed: Option<&str>,
    ) -> Self {
        Self {
            at,
            ok: false,
            error_class: Some(classify_probe_error_for(raw, probed)),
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
    /// `TENANT_DRAIN`: hours with no success on any account of the domain, or
    /// (a domain cut off while its windows show room) the hours in which its
    /// accounts were refused.
    pub tenant_drain_hours: i64,
    /// `TENANT_DRAIN`: enabled Workspace seats a domain needs at least.
    pub tenant_drain_min_seats: u32,
    /// `TENANT_DRAIN`: failed attempts each seat needs inside the window
    /// (a seat already broken on its own evidence counts as failing).
    pub tenant_drain_min_failures: u32,
    /// Run validation probes automatically (after sign-in or re-enable, and
    /// to re-check broken and suspect accounts). The on-demand probe always
    /// works.
    pub probe: bool,
    /// Providers probed automatically (`antigravity`, `claude_code`,
    /// `codex`, `muse`). A test turn elsewhere spends real quota, so by
    /// default only Antigravity is; every provider can be probed on demand.
    pub auto_probe_providers: Vec<String>,
    /// Automatic probes per account per UTC day.
    pub probe_daily_cap: u32,
    /// Backoff between re-probes of a broken account, in hours; the last
    /// step repeats. A domain that is out is tested as one, with one account
    /// at a time, always at the first step.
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
            tenant_drain_min_seats: 2,
            tenant_drain_min_failures: 3,
            probe: true,
            auto_probe_providers: vec!["antigravity".to_string()],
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
        if self.tenant_drain_min_seats < 2 || self.tenant_drain_min_failures == 0 {
            return bad("tenant_drain_min_seats must be >= 2 and tenant_drain_min_failures > 0");
        }
        if let Some(p) = self.auto_probe_providers.iter().find(|p| {
            !crate::provider::SubscriptionProvider::ALL
                .iter()
                .any(|k| k.as_str() == p.trim())
        }) {
            return bad(&format!("auto_probe_providers: unknown provider `{p}`"));
        }
        if self.probe_backoff_hours.is_empty() || self.probe_backoff_hours.iter().any(|h| *h <= 0) {
            return bad("probe_backoff_hours must list at least one positive number of hours");
        }
        if self.probe_timeout_secs == 0 {
            return bad("probe_timeout_secs must be > 0");
        }
        Ok(())
    }

    /// Whether accounts of `provider` are probed automatically.
    pub fn auto_probes(&self, provider: crate::provider::SubscriptionProvider) -> bool {
        self.auto_probe_providers
            .iter()
            .any(|p| p.trim() == provider.as_str())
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
///   that.
///
/// Data-plane `limit` rows are left out: data-plane outcomes come from the
/// router itself ([`HealthBoard::note_failure`] / [`HealthBoard::note_success`]),
/// so each refusal counts once.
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
        if e.kind == LedgerKind::Lease {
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
                    LedgerKind::Limit if l.source == SOURCE_GRANT => failed = true,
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
    }
    out
}

/// When the account last recorded use in `rows`: a `usage` report with
/// tokens, or an `ok` report, at the time its tokens count
/// ([`crate::usage_study::NewLedgerEntry::attributed_at`], never after the
/// report itself). A quiet lease is no recorded use: it may have served
/// nothing.
pub fn recorded_use(rows: &[LedgerRow]) -> Option<DateTime<Utc>> {
    rows.iter()
        .map(|r| &r.entry)
        .filter(|e| e.kind == LedgerKind::Feedback)
        .filter(|e| match e.outcome.as_deref() {
            Some("ok") => true,
            Some("usage") => e.usage.is_some_and(|u| u.counts().total_tokens() > 0),
            _ => false,
        })
        .map(|e| e.attributed_at().min(e.ts))
        .max()
}

/// The account's newest quota refusal in `rows`: a grant `limit` row or a
/// `quota_exhausted` report.
pub fn newest_quota_refusal(rows: &[LedgerRow]) -> Option<DateTime<Utc>> {
    rows.iter()
        .map(|r| &r.entry)
        .filter(|e| match e.kind {
            LedgerKind::Limit => e.source == SOURCE_GRANT,
            LedgerKind::Feedback => e.outcome.as_deref() == Some("quota_exhausted"),
            _ => false,
        })
        .map(|e| e.ts)
        .max()
}

/// Whether `key` is one of Antigravity's Gemini windows.
fn is_gemini_window(key: &BucketKey) -> bool {
    key.kind.is_family() && is_gemini_family(key.scope.as_deref())
}

fn gemini_windows(q: &AccountQuota) -> impl Iterator<Item = &QuotaBucket> {
    q.buckets
        .iter()
        .filter(|b| !b.estimated && is_gemini_window(&b.key))
}

/// Whether the account is out on its own quota at `now`: a Gemini window a
/// poll read is ineligible or has no room ([`ROOM_MAX_USED_PCT`]). A window
/// only a refusal marked spent does not count: that is the router's reading
/// of the refusal, not the provider's of the window.
pub fn out_on_own_window(q: &AccountQuota, now: DateTime<Utc>) -> bool {
    gemini_windows(q)
        .filter(|b| b.stored_at.is_some() || b.requested_at == q.polled_from)
        .any(|b| !b.eligible || b.used_at(now) >= ROOM_MAX_USED_PCT)
}

/// Whether the account still had room when it was refused at `refused_at`,
/// judged from its Gemini windows as they were then: every reading from the
/// last one at or before the refusal (`history`, in id order, from
/// [`ROOM_LOOKBACK_HOURS`] before it) through the newest poll (`q`, as of
/// `now`) must be eligible and under [`ROOM_MAX_USED_PCT`].
///
/// `None`: no poll sent at least [`GRANT_QUOTA_SETTLE_SECS`] after the refusal
/// (the summary can lag a fresh, genuine exhaustion) has read those windows
/// yet, so it cannot be judged. Ask again then, and keep the answer: hours
/// later an ordinary spent window reads empty too. Room is not proven
/// (`Some(false)`) when any window has no reading from before, or may have
/// refilled between that reading and the poll, whatever it read: its reset
/// passed, or the poll was sent a full window length or more after it.
///
/// `history` is read only when the windows as polled leave the answer open.
pub fn refused_with_room(
    q: &AccountQuota,
    refused_at: DateTime<Utc>,
    now: DateTime<Utc>,
    history: impl FnOnce() -> CoreResult<Vec<QuotaHistoryRow>>,
) -> CoreResult<Option<bool>> {
    let settled = refused_at + Duration::seconds(GRANT_QUOTA_SETTLE_SECS);
    let Some(polled) = q.polled_from.filter(|p| *p >= settled) else {
        return Ok(None);
    };
    let windows: Vec<&QuotaBucket> = gemini_windows(q).collect();
    // A window kept from an earlier poll, or marked by a later refusal, was
    // not read by this one.
    if windows.is_empty() || windows.iter().any(|b| b.read_at() != Some(polled)) {
        return Ok(None);
    }
    if !windows
        .iter()
        .all(|b| b.eligible && b.used_pct < ROOM_MAX_USED_PCT)
    {
        return Ok(Some(false));
    }
    let mut before: BTreeMap<BucketKey, QuotaHistoryRow> = BTreeMap::new();
    for r in history()? {
        let key = r.sample.bucket.parse::<BucketKey>().ok();
        let Some(key) = key.filter(|k| {
            is_gemini_window(k) && r.sample.source != QuotaSource::PerModel && r.ts <= now
        }) else {
            continue;
        };
        if r.ts <= refused_at {
            before.insert(key, r);
        } else if !has_room(&r) {
            return Ok(Some(false));
        }
    }
    let may_have_refilled = |key: &BucketKey, r: &QuotaHistoryRow| {
        polled - r.ts >= Duration::hours(key.kind.window_hours())
            || r.sample.resets_at.is_some_and(|t| t > r.ts && t <= now)
    };
    Ok(Some(
        windows.iter().all(|b| before.contains_key(&b.key))
            && before
                .iter()
                .all(|(key, r)| has_room(r) && !may_have_refilled(key, r)),
    ))
}

fn has_room(r: &QuotaHistoryRow) -> bool {
    r.sample.eligible && r.sample.used_pct.is_some_and(|u| u < ROOM_MAX_USED_PCT)
}

/// An account's newest quota refusal, once judged ([`refused_with_room`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgedRefusal {
    pub at: DateTime<Utc>,
    pub with_room: bool,
}

/// What one account knows about its Workspace domain being out. Stored with
/// the evidence, so a restart neither forgets a held domain nor tests it
/// again early. Not part of the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DomainEvidence {
    /// The newest recorded use known ([`recorded_use`], a data-plane success
    /// or a passing probe).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_use_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<JudgedRefusal>,
    /// The account's domain is held since then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_since: Option<DateTime<Utc>>,
    /// [`DomainHold::rests_on`] of that hold (`None` on a record from before
    /// it was kept).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rests_on: Option<DateTime<Utc>>,
    /// When the account was last picked for its domain's test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tested_at: Option<DateTime<Utc>>,
}

impl DomainEvidence {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Note the hold on the account's domain, or that there is none.
    pub fn set_hold(&mut self, hold: Option<DomainHold>) {
        self.held_since = hold.map(|h| h.since);
        self.rests_on = hold.map(|h| h.rests_on);
    }
}

/// The times of a hold on a Workspace domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct DomainHold {
    /// When the domain was flagged: its tests are scheduled from here.
    pub since: DateTime<Utc>,
    /// The time its evidence rests on: use recorded at or after this, had it
    /// been known then, would have kept the domain from being flagged, so it
    /// ends the hold however late it is reported. Earlier use does not end it
    /// (see [`domain_cutoff`] for the one case where it would have mattered).
    pub rests_on: DateTime<Utc>,
}

/// The hold on the Workspace domain `domain`, if there is one, as the stored
/// records of its enabled accounts say (those of `seats` that were on it and
/// enabled). Every reader decides it here.
///
/// A hold noted on any of them counts. An account that is `TENANT_DRAIN`
/// without one (flagged before holds were kept, or while no domain was held)
/// speaks for its domain only while no other account of it is known to be
/// usable (`healthy` or `suspect`): else it is a leftover, re-checked on its
/// own.
pub fn domain_hold<'a>(
    domain: &str,
    seats: impl IntoIterator<Item = &'a HealthRecord>,
) -> Option<DomainHold> {
    let mut noted: Option<DomainHold> = None;
    let mut flagged: Option<DateTime<Utc>> = None;
    let mut usable = false;
    for r in seats {
        if !r.enabled || r.domain.as_deref() != Some(domain) {
            continue;
        }
        if let Some(since) = r.drain.held_since {
            let hold = DomainHold {
                since,
                rests_on: r.drain.rests_on.unwrap_or(since),
            };
            noted = Some(noted.map_or(hold, |n| n.min(hold)));
        } else if r.drain_flagged() {
            flagged = Some(flagged.map_or(r.since, |t| t.min(r.since)));
        } else if !r.blocked() {
            usable |= matches!(r.state, HealthState::Healthy | HealthState::Suspect);
        }
    }
    noted.or_else(|| {
        flagged.filter(|_| !usable).map(|since| DomainHold {
            since,
            rests_on: since,
        })
    })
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
    /// Evidence before this is ignored: when the account was first seen,
    /// or its last sign-in, re-enable or passing probe. Never earlier than
    /// the first evaluation: older history is not backfilled (`None` only
    /// on rows written before epochs existed, read as "now").
    pub epoch_at: Option<DateTime<Utc>>,
    /// The newest real success known (a served lease, a data-plane turn
    /// that succeeded or a passing probe), kept across restarts.
    pub last_success_at: Option<DateTime<Utc>>,
    /// Whether the account was enabled at the last evaluation (a change to
    /// enabled starts a new epoch).
    pub enabled: bool,
    /// The Workspace domain at the last evaluation (never an email).
    pub domain: Option<String>,
    /// Counts behind the verdict ([`Evidence`]).
    pub evidence: Option<EvidenceCounts>,
    /// What the account knows about its Workspace domain being out.
    #[serde(default)]
    pub drain: DomainEvidence,
    pub last_probe: Option<ProbeResult>,
    /// When the next automatic probe is due (`None`: none planned).
    pub probe_due_at: Option<DateTime<Utc>>,
    /// Automatic re-probes so far (backoff step).
    pub probe_step: u32,
    /// Failed probes in a row that said nothing about the account itself
    /// (a timeout, a harness error, a quota error on an account that has
    /// served). A `model_disabled` result is not one: it leaves the count
    /// as it is.
    #[serde(default)]
    pub probe_misses: u32,
    /// UTC day and count of automatic probes that day.
    pub probe_day: Option<NaiveDate>,
    pub probe_day_count: u32,
    /// The `(state, reason)` last written to the activity log, and when.
    pub reported: Option<(HealthState, Option<HealthReason>)>,
    pub reported_at: Option<DateTime<Utc>>,
}

impl HealthRecord {
    /// A record for an account seen for the first time at `now`: healthy,
    /// with its epoch at `now` (no history before the first evaluation is
    /// judged).
    pub fn new(account_id: &str, now: DateTime<Utc>) -> Self {
        Self {
            account_id: account_id.to_string(),
            state: HealthState::Healthy,
            reason: None,
            since: now,
            updated_at: now,
            epoch_at: Some(now),
            last_success_at: None,
            enabled: true,
            domain: None,
            evidence: None,
            drain: DomainEvidence::default(),
            last_probe: None,
            probe_due_at: None,
            probe_step: 0,
            probe_misses: 0,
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
        self.probe_misses = 0;
    }

    /// Release a broken account that is not probed automatically, at its
    /// re-check time: `suspect` (routable, ranked last) with its reason
    /// kept and a new epoch, so only what happens next counts. One real
    /// success heals it; a new refusal makes it broken again, one backoff
    /// step further on.
    pub fn release(&mut self, now: DateTime<Utc>) {
        self.epoch_at = Some(now);
        let reason = self.reason;
        self.set_state(HealthState::Suspect, reason, now);
        self.probe_due_at = None;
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

    /// Whether the account has any real success on record.
    pub fn has_served(&self) -> bool {
        self.last_success_at.is_some()
    }

    /// Note recorded use at `at` (the newest is kept).
    pub fn note_use(&mut self, at: Option<DateTime<Utc>>) {
        self.drain.last_use_at = self.drain.last_use_at.max(at);
    }

    /// Whether the account is out with its domain (`broken`,
    /// `TENANT_DRAIN`).
    pub fn drain_flagged(&self) -> bool {
        (self.state, self.reason) == (HealthState::Broken, Some(HealthReason::TenantDrain))
    }

    /// Whether the account is blocked on sign-in or verification.
    pub fn blocked(&self) -> bool {
        matches!(self.reason, Some(HealthReason::Signin | HealthReason::Auth))
    }

    /// Whether the account is broken by a test turn that failed for the
    /// account itself (sign-in, permission, terms of service): that outlasts
    /// its domain's hold, so it keeps its own reason.
    pub fn failed_on_its_own(&self) -> bool {
        (self.state, self.reason) == (HealthState::Broken, Some(HealthReason::ProbeFailed))
            && self
                .last_probe
                .as_ref()
                .and_then(|p| p.error_class)
                .is_some_and(own_failure)
    }

    /// The domain serves again: `healthy`, with a new epoch at `now`.
    pub fn release_with_domain(&mut self, now: DateTime<Utc>) {
        self.epoch_at = Some(now);
        self.set_state(HealthState::Healthy, None, now);
        self.probe_due_at = None;
        self.probe_step = 0;
        self.probe_misses = 0;
        self.drain.set_hold(None);
    }
}

/// A probe failure that is the account's own matter, whatever its domain does.
const fn own_failure(class: ProbeErrorClass) -> bool {
    matches!(
        class,
        ProbeErrorClass::Auth | ProbeErrorClass::Permission | ProbeErrorClass::TosSuspended
    )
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
}

/// What [`evaluate_account`] decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    pub state: HealthState,
    pub reason: Option<HealthReason>,
    pub counts: EvidenceCounts,
    /// The newest success seen (to store).
    pub last_success_at: Option<DateTime<Utc>>,
    /// At least `tenant_drain_min_failures` failed attempts since the later
    /// of the epoch and the drain window's start, and no success in the
    /// window (an input to [`tenant_drain`]).
    pub failing: bool,
    /// A success in the tenant-drain window.
    pub serving: bool,
}

/// Judge one account from `ev`, given its stored record. Pure.
///
/// Only evidence since the epoch counts (first evaluation, sign-in,
/// re-enable or passing probe). Order: sign-in and verification blocks
/// first; then any success after the current state began returns it to
/// `healthy`; then `NEVER_SERVED` (only for an account with no success on
/// record at all: a limit on an account that has served is never that),
/// then `PERSISTENT_FAILURE`. A `broken` or `suspect` account with no new
/// success keeps its state and reason (evidence ageing out never heals
/// it); an `unverified` one stays so until a success or a passing probe.
pub fn evaluate_account(
    rec: &HealthRecord,
    ev: &Evidence,
    cfg: &HealthConfig,
    now: DateTime<Utc>,
) -> Verdict {
    let epoch = rec.epoch_at.unwrap_or(now);
    let window = (now - Duration::hours(cfg.persistent_failure_hours)).max(epoch);
    let drain_window = now - Duration::hours(cfg.tenant_drain_hours);
    let drain_from = drain_window.max(epoch);
    let mut counts = EvidenceCounts::default();
    let mut newest_ok = rec.last_success_at;
    let mut drain_failures = 0u32;
    // Failures since the current state began (a suspect account refused
    // again goes back to broken).
    let mut failed_since_state = 0u32;
    for a in &ev.attempts {
        if a.ok {
            newest_ok = newest_ok.max(Some(a.at));
        }
        if a.at < epoch {
            continue;
        }
        if a.ok {
            counts.succeeded += 1;
        } else {
            counts.failed += 1;
        }
        if a.at >= window {
            counts.window_attempts += 1;
            if a.ok {
                counts.window_succeeded += 1;
            }
        }
        if a.at >= drain_from && !a.ok {
            drain_failures += 1;
        }
        if a.at >= rec.since && !a.ok {
            failed_since_state += 1;
        }
    }
    // A success stored earlier counts where it falls.
    if let Some(t) = rec.last_success_at {
        if t >= epoch && counts.succeeded == 0 {
            counts.succeeded = 1;
        }
        if t >= window && counts.window_succeeded == 0 {
            counts.window_succeeded = 1;
        }
    }
    let served_ever = newest_ok.is_some();
    let serving = newest_ok.is_some_and(|t| t >= drain_window);
    let failing = !serving && drain_failures >= cfg.tenant_drain_min_failures;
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
    // A suspect account (released from broken to be tried again, or flagged
    // by a probe) that is refused again is broken again.
    if rec.state == HealthState::Suspect && !mirrored && failed_since_state > 0 {
        return verdict(
            HealthState::Broken,
            Some(rec.reason.unwrap_or(HealthReason::PersistentFailure)),
        );
    }
    if !served_ever && counts.failed >= cfg.never_served_failures {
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
        _ if mirrored && counts.succeeded == 0 => verdict(HealthState::Unverified, None),
        _ => verdict(HealthState::Healthy, None),
    }
}

/// Whether a broken account counts as failing for [`tenant_drain`]: it is
/// excluded, so it is no longer tried. A sign-in or verification block is
/// the account's own matter and never does.
pub fn broken_counts_as_failing(state: HealthState, reason: Option<HealthReason>) -> bool {
    state == HealthState::Broken
        && !matches!(
            reason,
            Some(HealthReason::Signin | HealthReason::Auth) | None
        )
}

/// One account's input to [`tenant_drain`].
#[derive(Debug, Clone, PartialEq)]
pub struct DrainMember {
    pub account_id: String,
    /// Lower-cased Workspace domain.
    pub domain: String,
    /// Lower-cased plan tier.
    pub plan_tier: String,
    pub failing: bool,
    pub serving: bool,
}

/// A Workspace domain whose every enabled account is drained.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DrainedDomain {
    pub domain: String,
    /// The plans its seats are on, joined with `, `.
    pub plan_tier: String,
    pub accounts: Vec<String>,
}

/// Domains that are drained: the whole domain is one unit, and it is
/// drained when it has at least `min_seats` enabled seats, every one of
/// them failing, while some account on another domain, on a plan one of
/// its seats shares, is serving. Pure.
pub fn tenant_drain(members: &[DrainMember], min_seats: u32) -> Vec<DrainedDomain> {
    let mut by_domain: BTreeMap<&str, Vec<&DrainMember>> = BTreeMap::new();
    for m in members {
        by_domain.entry(m.domain.as_str()).or_default().push(m);
    }
    let mut out = Vec::new();
    for (domain, ms) in &by_domain {
        if ms.len() < min_seats as usize || !ms.iter().all(|m| m.failing) {
            continue;
        }
        let plans: std::collections::BTreeSet<&str> =
            ms.iter().map(|m| m.plan_tier.as_str()).collect();
        let others_serve = members
            .iter()
            .any(|m| m.domain != *domain && m.serving && plans.contains(m.plan_tier.as_str()));
        if others_serve {
            out.push(DrainedDomain {
                domain: domain.to_string(),
                plan_tier: plans.into_iter().collect::<Vec<_>>().join(", "),
                accounts: ms.iter().map(|m| m.account_id.clone()).collect(),
            });
        }
    }
    out
}

/// One Workspace account's input to [`domain_cutoff`] (enabled, not blocked
/// on sign-in or verification).
#[derive(Debug, Clone, PartialEq)]
pub struct CutoffSeat {
    pub account_id: String,
    /// Lower-cased Workspace domain.
    pub domain: String,
    /// Lower-cased plan tier.
    pub plan_tier: String,
    /// Out on its own window ([`out_on_own_window`]).
    pub spent: bool,
    /// Its newest quota refusal, when it had room ([`refused_with_room`]).
    pub refused_with_room_at: Option<DateTime<Utc>>,
}

/// When an Antigravity account last recorded use.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountUse {
    /// Lower-cased Workspace domain, if any.
    pub domain: Option<String>,
    /// On a Workspace (`ws-*`) plan.
    pub workspace: bool,
    pub at: DateTime<Utc>,
}

/// When a Workspace account of `domain` last recorded use.
fn domain_last_use(uses: &[AccountUse], domain: &str) -> Option<DateTime<Utc>> {
    uses.iter()
        .filter(|u| u.workspace && u.domain.as_deref() == Some(domain))
        .map(|u| u.at)
        .max()
}

/// The time a [`tenant_drain`] verdict on `domain` rests on
/// ([`DomainHold::rests_on`]): the start of the window in which none of its
/// accounts had a success (`from`), as a success there makes its account one
/// that serves. Use already known then did not prevent the verdict (a lease
/// that was refused after it reported tokens is a failure all the same), so
/// it is always later than that.
pub fn tenant_drain_rests_on(
    uses: &[AccountUse],
    domain: &str,
    from: DateTime<Utc>,
) -> DateTime<Utc> {
    domain_last_use(uses, domain).map_or(from, |known| from.max(known + Duration::nanoseconds(1)))
}

/// Domains the provider cut off although their accounts have quota left: the
/// domain has at least `min_seats` seats; since `from` and since any of its
/// Workspace accounts last recorded use, at least two of them, and at least
/// half of those not out on their own window, were refused with room; and
/// some account outside the domain, on any plan, recorded use since the
/// earliest of those refusals (else the provider itself may be down). Pure.
///
/// Each comes with the time its evidence rests on
/// ([`DomainHold::rests_on`]): the newest refusal without which too few would
/// be left. Use drops every refusal up to it, so use at or after that one
/// would have prevented the verdict. Use before it leaves enough refusals, but
/// drops the earliest ones: had nobody outside the domain recorded use since
/// the earliest that remains, it would have prevented the verdict too. The
/// time does not cover that case.
pub fn domain_cutoff(
    seats: &[CutoffSeat],
    uses: &[AccountUse],
    min_seats: u32,
    from: DateTime<Utc>,
) -> Vec<(DrainedDomain, DateTime<Utc>)> {
    let mut by_domain: BTreeMap<&str, Vec<&CutoffSeat>> = BTreeMap::new();
    for s in seats {
        by_domain.entry(s.domain.as_str()).or_default().push(s);
    }
    let mut out = Vec::new();
    for (domain, ss) in by_domain {
        if ss.len() < min_seats as usize {
            continue;
        }
        let inside = |u: &&AccountUse| u.domain.as_deref() == Some(domain);
        let last_use = domain_last_use(uses, domain);
        let mut refused: Vec<DateTime<Utc>> = ss
            .iter()
            .filter_map(|s| s.refused_with_room_at)
            .filter(|t| *t >= from && last_use.is_none_or(|u| *t > u))
            .collect();
        let need = ss.iter().filter(|s| !s.spent).count().div_ceil(2).max(2);
        refused.sort_unstable_by(|a, b| b.cmp(a));
        let (Some(first), Some(rests_on)) = (refused.last(), refused.get(need - 1)) else {
            continue;
        };
        if uses.iter().any(|u| !inside(&u) && u.at >= *first) {
            let plans: std::collections::BTreeSet<&str> =
                ss.iter().map(|s| s.plan_tier.as_str()).collect();
            let found = DrainedDomain {
                domain: domain.to_string(),
                plan_tier: plans.into_iter().collect::<Vec<_>>().join(", "),
                accounts: ss.iter().map(|s| s.account_id.clone()).collect(),
            };
            out.push((found, *rests_on));
        }
    }
    out
}

/// When a domain held since `since` is tested next: one first backoff step
/// after the hold began or its last test (`last_test`), never growing. When
/// none of the accounts that can take the test (`testable`) may run another
/// one that UTC day, the next day.
pub fn next_domain_test(
    since: DateTime<Utc>,
    last_test: Option<DateTime<Utc>>,
    testable: &[&HealthRecord],
    cfg: &HealthConfig,
    now: DateTime<Utc>,
) -> DateTime<Utc> {
    let due = last_test.map_or(since, |t| t.max(since)) + cfg.backoff(0);
    let at = due.max(now);
    let capped = cfg.probe_daily_cap > 0
        && !testable.is_empty()
        && testable
            .iter()
            .all(|r| !r.probe_allowed(at, cfg.probe_daily_cap));
    if capped {
        (at.date_naive() + Duration::days(1))
            .and_time(chrono::NaiveTime::MIN)
            .and_utc()
    } else {
        due
    }
}

/// [`apply_probe`] for a failed test of an account whose domain is held: the
/// hold and its schedule (`next_test`) stay. A failure that is the account's
/// own (sign-in, permission, terms of service) marks it `PROBE_FAILED`, so
/// the domain's release does not free it.
pub fn apply_failed_domain_test(
    rec: &mut HealthRecord,
    p: &ProbeResult,
    cfg: &HealthConfig,
    next_test: DateTime<Utc>,
) {
    apply_probe(rec, p, cfg);
    if rec.reason == Some(HealthReason::TenantDrain) && p.error_class.is_some_and(own_failure) {
        rec.set_state(HealthState::Broken, Some(HealthReason::ProbeFailed), p.at);
    }
    rec.probe_step = 0;
    rec.probe_due_at = Some(next_test);
}

/// What a probe result does to a record (shared by every trigger).
///
/// - Passed: `healthy`, a success at `p.at`, a new epoch (earlier failures
///   no longer count) and the backoff reset.
/// - Failed with an auth, permission or terms-of-service error, or a quota
///   error on an account with no success on record (the seat that never
///   served): `broken PROBE_FAILED` (an account already broken keeps its
///   reason and moves one backoff step on).
/// - Failed as `model_disabled` (a model the harness would not run for
///   this account, e.g. "not available for the current authentication
///   method"): a miss of the probe's model choice, never evidence about the
///   account. The result is recorded; the state, the miss count and the
///   backoff step stay; a broken, suspect or unverified account is probed
///   again at its current step (a manual probe keeps an earlier due time).
/// - Any other failure (a timeout, a harness error, a quota error on an
///   account that has served) says nothing about the account either: the
///   result is recorded, the state stays, and a broken, suspect or
///   unverified account is probed again at the next backoff step (a
///   manual probe keeps an earlier due time).
pub fn apply_probe(rec: &mut HealthRecord, p: &ProbeResult, cfg: &HealthConfig) {
    let now = p.at;
    rec.last_probe = Some(p.clone());
    rec.updated_at = now;
    if p.ok {
        rec.epoch_at = Some(now);
        rec.last_success_at = rec.last_success_at.max(Some(now));
        rec.note_use(Some(now));
        rec.set_state(HealthState::Healthy, None, now);
        rec.probe_due_at = None;
        rec.probe_step = 0;
        rec.probe_misses = 0;
        return;
    }
    let class = p.error_class.unwrap_or(ProbeErrorClass::Unknown);
    if class == ProbeErrorClass::ModelDisabled {
        // A model the account cannot run (e.g. "not available for the
        // current authentication method") is a miss of the probe's model
        // choice, not evidence about the account: the state, the miss
        // count and the backoff step stay; a flagged or unverified account
        // is simply asked again at its current step. A manual probe never
        // pushes back an automatic one already due sooner.
        let next = now + cfg.backoff(rec.probe_step);
        rec.probe_due_at = match rec.state {
            HealthState::Healthy => None,
            _ if p.trigger.as_deref() == Some(PROBE_TRIGGER_MANUAL) => {
                Some(rec.probe_due_at.map_or(next, |due| due.min(next)))
            }
            _ => Some(next),
        };
        return;
    }
    let decisive = match class {
        ProbeErrorClass::Auth | ProbeErrorClass::Permission | ProbeErrorClass::TosSuspended => true,
        ProbeErrorClass::Quota => !rec.has_served(),
        ProbeErrorClass::ModelDisabled | ProbeErrorClass::Unknown => false,
    };
    // One step further on the backoff for an account already flagged.
    let next_step = |rec: &mut HealthRecord| {
        rec.probe_step = rec.probe_step.saturating_add(1);
        rec.probe_due_at = Some(now + cfg.backoff(rec.probe_step));
    };
    if decisive {
        rec.probe_misses = 0;
        if rec.state == HealthState::Broken {
            next_step(rec);
        } else {
            rec.set_state(HealthState::Broken, Some(HealthReason::ProbeFailed), now);
            rec.probe_step = 0;
            rec.probe_due_at = Some(now + cfg.backoff(0));
        }
        return;
    }
    rec.probe_misses = rec.probe_misses.saturating_add(1);
    let due = rec.probe_due_at;
    match rec.state {
        HealthState::Broken | HealthState::Suspect => next_step(rec),
        HealthState::Unverified => {
            rec.probe_due_at = Some(now + cfg.backoff(rec.probe_step));
            rec.probe_step = rec.probe_step.saturating_add(1);
        }
        HealthState::Healthy => rec.probe_due_at = None,
    }
    // As for `model_disabled`: a manual probe that decided nothing never
    // pushes back an automatic one already due sooner.
    if p.trigger.as_deref() == Some(PROBE_TRIGGER_MANUAL)
        && let (Some(due), Some(next)) = (due, rec.probe_due_at)
    {
        rec.probe_due_at = Some(due.min(next));
    }
}

/// The live health of every account, read on the routing hot path, and the
/// data-plane outcomes seen since start (fed back into evaluations).
#[derive(Debug)]
pub struct HealthBoard {
    states: RwLock<HashMap<String, (HealthState, Option<HealthReason>)>>,
    enforce: AtomicBool,
    outcomes: RwLock<HashMap<String, VecDeque<Attempt>>>,
    /// How many times each account was healed live (a data-plane success or
    /// a served grant): an evaluation that read its evidence before a heal
    /// leaves that account for the next pass.
    heals: RwLock<HashMap<String, u64>>,
}

impl Default for HealthBoard {
    fn default() -> Self {
        Self {
            states: RwLock::new(HashMap::new()),
            enforce: AtomicBool::new(true),
            outcomes: RwLock::new(HashMap::new()),
            heals: RwLock::new(HashMap::new()),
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
        self.bump_heal(account_id);
    }

    fn bump_heal(&self, account_id: &str) {
        if self.states.read().contains_key(account_id) {
            self.states.write().remove(account_id);
        }
        *self
            .heals
            .write()
            .entry(account_id.to_string())
            .or_default() += 1;
    }

    /// How many live heals the account has had (see [`HealthBoard::heal`]).
    pub fn heal_count(&self, account_id: &str) -> u64 {
        self.heals.read().get(account_id).copied().unwrap_or(0)
    }

    /// The account just served through a grant (its `ok` report is in the
    /// lease ledger, where the next evaluation reads it): routable again at
    /// once, without counting the success a second time.
    pub fn heal(&self, account_id: &str) {
        self.bump_heal(account_id);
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
    use crate::usage_study::{NewLedgerEntry, ReportedUsage, SOURCE_DATA_PLANE, SOURCE_GRANT};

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
            (
                "Model gemini-x has been disabled by your administrator",
                ModelDisabled,
            ),
            ("upstream error id 14290", Unknown),
            ("request 4013 failed", Unknown),
            ("This model is not available for your plan", ModelDisabled),
            (
                "Model 'gemini-3.8-flash-high' is not available for the current authentication method.",
                ModelDisabled,
            ),
            (
                "model x is not available for the current auth",
                ModelDisabled,
            ),
            ("connection reset by peer", Unknown),
        ];
        for (text, want) in cases {
            assert_eq!(classify_probe_error(text), want, "{text}");
        }
    }

    #[test]
    fn a_harness_saying_the_probed_model_does_not_exist_is_model_disabled() {
        use ProbeErrorClass::*;
        let cases: &[(&str, &str, ProbeErrorClass)] = &[
            // The mock harness's `ghost-` turn error, and other quotings.
            ("model `ghost-x` not found", "ghost-x", ModelDisabled),
            ("Model 'claude-x' not found", "claude-x", ModelDisabled),
            ("model \"claude-x\" not found", "CLAUDE-X", ModelDisabled),
            ("model claude-x not found", "claude-x", ModelDisabled),
            (
                "The model `gpt-x` does not exist or you do not have access to it.",
                "gpt-x",
                ModelDisabled,
            ),
            (
                r#"404 {"type":"error","error":{"type":"not_found_error","message":"model: claude-x"}}"#,
                "claude-x",
                ModelDisabled,
            ),
            // Only the probed model, never another one or a longer id.
            ("model `ghost-y` not found", "ghost-x", Unknown),
            ("model `ghost-x-2` not found", "ghost-x", Unknown),
            ("model `a/ghost-x` not found", "ghost-x", Unknown),
            (
                r#"{"type":"not_found_error","message":"model: claude-x-2"}"#,
                "claude-x",
                Unknown,
            ),
            // Never a broad "model" + "not found" match.
            ("model x: session not found", "x", Unknown),
            ("session not found for model x", "x", Unknown),
            (
                r#"{"type":"not_found_error","message":"file"}"#,
                "x",
                Unknown,
            ),
            // A decisive class still wins when the probed model is not named.
            ("401 UNAUTHENTICATED", "x", Auth),
            // Checked most specific first: naming the probed model as missing
            // outranks a decisive class in the same text.
            (
                "401 UNAUTHENTICATED: model `x` not found",
                "x",
                ModelDisabled,
            ),
        ];
        for (text, model, want) in cases {
            assert_eq!(
                classify_probe_error_for(text, Some(model)),
                *want,
                "{text} / {model}"
            );
            let p = ProbeResult::failed(t(0), text, 1, Some((*model).into()));
            assert_eq!(p.error_class, Some(*want), "{text} / {model}");
        }
        // With no model known, the narrow wordings say nothing.
        assert_eq!(classify_probe_error("model `ghost-x` not found"), Unknown);
        assert_eq!(
            classify_probe_error_for("model `ghost-x` not found", None),
            Unknown
        );
        let p = ProbeResult::failed(t(0), "model `ghost-x` not found", 1, None);
        assert_eq!(p.error_class, Some(Unknown));
        // The harness default's name classifies it with no model selected.
        let p = ProbeResult::failed_on(t(0), "model `ghost-x` not found", 1, None, Some("ghost-x"));
        assert_eq!((p.error_class, p.model), (Some(ModelDisabled), None));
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
            // A data-plane limit is counted by the router itself, never
            // from the ledger (so never twice).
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
        assert_eq!(v.state, HealthState::Unverified);
        // One that has served goes straight back to healthy.
        r2.last_success_at = Some(t(5));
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
            m("b1", "other.example", ws, false, true),
            // Another plan's drained domain: nobody of its plan serves.
            m("x1", "lonely.example", "ws-other", true, false),
        ];
        let d = tenant_drain(&members, 2);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].domain, "drained.example");
        assert_eq!(d[0].accounts, vec!["p1".to_string(), "p2".to_string()]);
        // One member still fine: not drained.
        let mut m2 = members.clone();
        m2[1].failing = false;
        assert!(tenant_drain(&m2, 2).is_empty());
        // A single-seat domain is never "the whole domain out".
        let lone = vec![
            m("s1", "single.example", ws, true, false),
            m("o1", "other.example", ws, false, true),
        ];
        assert!(tenant_drain(&lone, 2).is_empty());
    }

    fn use_at(domain: &str, s: i64) -> AccountUse {
        AccountUse {
            domain: Some(domain.into()),
            workspace: true,
            at: t(s),
        }
    }

    #[test]
    fn a_cut_off_domain_rests_on_the_refusal_too_few_are_left_without() {
        let seat = |i: usize, refused: Option<i64>| CutoffSeat {
            account_id: format!("ws-{i}"),
            domain: "example.com".into(),
            plan_tier: "ws-teams".into(),
            spent: false,
            refused_with_room_at: refused.map(t),
        };
        // Five seats need three; four were refused, in any order.
        let seats: Vec<CutoffSeat> = [Some(300), Some(100), Some(400), Some(200), None]
            .into_iter()
            .enumerate()
            .map(|(i, r)| seat(i, r))
            .collect();
        let found = |known: Option<i64>| {
            let mut uses = vec![use_at("other.example", 450)];
            uses.extend(known.map(|s| use_at("example.com", s)));
            domain_cutoff(&seats, &uses, 2, t(0))
        };
        let (d, rests_on) = found(None).pop().unwrap();
        assert_eq!((d.domain.as_str(), rests_on), ("example.com", t(200)));
        // Exactly the use from then on would have prevented it.
        for (known, flagged) in [(99, true), (100, true), (199, true), (200, false)] {
            assert_eq!(!found(Some(known)).is_empty(), flagged, "{known}");
        }
    }

    #[test]
    fn a_drained_domain_rests_on_its_window_and_never_on_known_use() {
        let other = use_at("other.example", 900);
        let on = |uses: &[AccountUse]| tenant_drain_rests_on(uses, "example.com", t(100));
        assert_eq!(on(std::slice::from_ref(&other)), t(100));
        assert_eq!(on(&[other.clone(), use_at("example.com", 50)]), t(100));
        let known = on(&[other, use_at("example.com", 500)]);
        assert!(known > t(500) && known < t(501));
    }

    #[test]
    fn a_hold_nobody_noted_needs_a_domain_without_a_usable_account() {
        use HealthReason::{ProbeFailed, Signin, TenantDrain};
        use HealthState::{Broken, Healthy, Suspect, Unverified};
        let rec = |s: i64, state, reason| {
            let mut r = HealthRecord::new("a", t(0));
            r.domain = Some("example.com".into());
            r.set_state(state, reason, t(s));
            r
        };
        let hold = |recs: &[HealthRecord]| domain_hold("example.com", recs);
        let at = |since, rests_on| {
            Some(DomainHold {
                since: t(since),
                rests_on: t(rests_on),
            })
        };
        let old = rec(20, Broken, Some(TenantDrain));
        assert_eq!(hold(&[]), None);
        assert_eq!(hold(&[old.clone(), rec(10, Healthy, None)]), None);
        let suspect = rec(10, Suspect, Some(TenantDrain));
        assert_eq!(hold(&[old.clone(), suspect]), None);
        // The others are out too, or not known to work.
        let out = [
            old.clone(),
            rec(10, Broken, Some(TenantDrain)),
            rec(5, Broken, Some(Signin)),
            rec(5, Broken, Some(ProbeFailed)),
            rec(5, Unverified, None),
        ];
        assert_eq!(hold(&out), at(10, 10));
        // A usable account that is off, or of another domain, says nothing.
        let mut off = rec(10, Healthy, None);
        off.enabled = false;
        let mut elsewhere = rec(10, Healthy, None);
        elsewhere.domain = Some("other.example".into());
        assert_eq!(hold(&[old.clone(), off, elsewhere]), at(20, 20));
        // One that was noted counts whatever the others do.
        let mut noted = rec(30, Broken, Some(TenantDrain));
        noted.drain.set_hold(at(30, 25));
        let healthy = rec(10, Healthy, None);
        assert_eq!(hold(&[old, noted.clone(), healthy]), at(30, 25));
        // Noted before the evidence time was: the hold's own start.
        noted.drain.rests_on = None;
        assert_eq!(hold(&[noted]), at(30, 30));
    }

    /// The two Gemini windows, each last read before the refusal at 1000 s as
    /// `(seconds, used, resets at)`, polled at `polled`.
    fn judged(
        before: [Option<(i64, f64, Option<i64>)>; 2],
        polled: i64,
        live: f64,
    ) -> (Option<bool>, bool) {
        use crate::quota::BucketKind::{FamilyFiveHour, FamilySevenDay};
        let keys = [FamilyFiveHour, FamilySevenDay].map(|k| BucketKey::scoped(k, "gemini"));
        let provider = crate::provider::SubscriptionProvider::Antigravity;
        let mut q = AccountQuota::new("a", provider, t(polled));
        let windows = keys.clone().map(|k| QuotaBucket::new(k, live, None));
        q.take_poll(windows.to_vec(), t(polled), t(polled));
        let rows = keys.into_iter().zip(before).enumerate();
        let rows = rows.filter_map(|(i, (key, r))| {
            let (s, used, resets) = r?;
            let b = QuotaBucket::new(key, used, resets.map(t));
            Some(QuotaHistoryRow {
                id: i as i64,
                ts: t(s),
                account_id: "a".into(),
                provider: "antigravity".into(),
                plan_tier: None,
                sample: crate::usage_study::QuotaSample::from_bucket(&b, QuotaSource::Summary),
                heartbeat: false,
            })
        });
        let mut read = false;
        let room = refused_with_room(&q, t(1000), t(polled), || {
            read = true;
            Ok(rows.collect())
        });
        (room.unwrap(), read)
    }

    #[test]
    fn room_is_proven_for_every_window_or_not_at_all() {
        const H: i64 = 3600;
        let r = |s, used| Some((s, used, None));
        let ok = [r(900, 0.0), r(900, 30.0)];
        assert_eq!(judged(ok, 1200, 0.0), (Some(true), true));
        // No reading of one window from before.
        assert_eq!(judged([None, ok[1]], 1200, 0.0).0, Some(false));
        assert_eq!(judged([ok[0], None], 1200, 0.0).0, Some(false));
        // The 5 h window may have refilled by the poll; the week has not.
        assert_eq!(judged(ok, 900 + 5 * H - 1, 0.0).0, Some(true));
        assert_eq!(judged(ok, 900 + 5 * H, 0.0).0, Some(false));
        // It did, by its own reset time, though it read 0%.
        let resets = |s| [Some((900, 0.0, Some(s))), ok[1]];
        assert_eq!(judged(resets(1100), 1200, 0.0).0, Some(false));
        assert_eq!(judged(resets(1300), 1200, 0.0).0, Some(true));
        // A poll sent within a minute does not judge yet, nor is the history
        // read for one that leaves nothing open.
        assert_eq!(judged(ok, 1059, 0.0), (None, false));
        assert_eq!(judged(ok, 1059, 100.0), (None, false));
        assert_eq!(judged(ok, 1060, 0.0), (Some(true), true));
        assert_eq!(judged(ok, 1060, 100.0), (Some(false), false));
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
        assert_eq!(rec.last_success_at, Some(t(50)));
        // A quota error on an account that has served says nothing about
        // it: recorded, state unchanged.
        apply_probe(
            &mut rec,
            &ProbeResult::failed(t(70), "429 rate limit", 5, None),
            &cfg,
        );
        assert_eq!((rec.state, rec.reason), (HealthState::Healthy, None));
        assert_eq!(rec.last_probe.as_ref().map(|p| p.ok), Some(false));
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
    fn inconclusive_probes_never_condemn_on_their_own() {
        let cfg = HealthConfig::default();
        // Timeouts on a new account: still unverified, re-probed at 5 h,
        // then 10 h.
        let mut rec = HealthRecord::new("a", t(0));
        rec.start_epoch(t(0));
        let timeout = || ProbeResult::failed(t(10), "probe timed out after 90s", 90_000, None);
        assert_eq!(timeout().error_class, Some(ProbeErrorClass::Unknown));
        apply_probe(&mut rec, &timeout(), &cfg);
        assert_eq!((rec.state, rec.reason), (HealthState::Unverified, None));
        assert_eq!(rec.probe_due_at, Some(t(10) + Duration::hours(5)));
        apply_probe(&mut rec, &timeout(), &cfg);
        assert_eq!((rec.state, rec.reason), (HealthState::Unverified, None));
        assert_eq!(rec.probe_due_at, Some(t(10) + Duration::hours(10)));
        // A pass heals.
        apply_probe(&mut rec, &ProbeResult::passed(t(20), 500, None), &cfg);
        assert_eq!(rec.state, HealthState::Healthy);
        // A quota error on a served account: recorded, nothing changes.
        apply_probe(
            &mut rec,
            &ProbeResult::failed(t(30), "429 rate limit", 5, None),
            &cfg,
        );
        assert_eq!((rec.state, rec.reason), (HealthState::Healthy, None));
        assert_eq!(rec.probe_due_at, None);
        // A model the harness would not run says nothing about the
        // account: recorded, nothing changes.
        for text in [
            "model not found: x",
            "Model 'gemini-3.8-flash-high' is not available for the current authentication method.",
        ] {
            apply_probe(&mut rec, &ProbeResult::failed(t(40), text, 5, None), &cfg);
            assert_eq!(
                rec.last_probe.as_ref().unwrap().error_class,
                Some(ProbeErrorClass::ModelDisabled)
            );
            assert_eq!((rec.state, rec.reason), (HealthState::Healthy, None));
            assert_eq!(rec.probe_due_at, None);
        }
        // Nor does it flag an account not yet verified.
        let mut u = HealthRecord::new("u", t(0));
        u.set_state(HealthState::Unverified, None, t(0));
        apply_probe(
            &mut u,
            &ProbeResult::failed(t(40), "model not found: x", 5, None),
            &cfg,
        );
        assert_eq!((u.state, u.reason), (HealthState::Unverified, None));
        // Flag it for real for the backoff checks below.
        apply_probe(
            &mut rec,
            &ProbeResult::failed(t(40), "403 PERMISSION_DENIED", 5, None),
            &cfg,
        );
        assert_eq!(
            (rec.state, rec.reason),
            (HealthState::Broken, Some(HealthReason::ProbeFailed))
        );
        assert_eq!(rec.probe_due_at, Some(t(40) + Duration::hours(5)));
        // An inconclusive re-check of a flagged account moves one step on:
        // 5 h -> 10 h -> daily, never repeating the first step.
        let mut b = HealthRecord::new("b", t(0));
        b.set_state(HealthState::Broken, Some(HealthReason::NeverServed), t(0));
        b.probe_due_at = Some(t(0) + Duration::hours(5));
        let mut gaps = Vec::new();
        for i in 1..=3 {
            let at = t(i * 100_000);
            apply_probe(
                &mut b,
                &ProbeResult::failed(at, "probe timed out", 5, None),
                &cfg,
            );
            gaps.push((b.probe_due_at.unwrap() - at).num_hours());
        }
        assert_eq!(gaps, vec![10, 24, 24]);
        assert_eq!(b.state, HealthState::Broken);
    }

    #[test]
    fn a_model_disabled_probe_is_no_evidence_in_any_state() {
        let cfg = HealthConfig::default();
        let noauth = |at: DateTime<Utc>, trigger: &str| {
            let mut p = ProbeResult::failed(
                at,
                "Model 'x' is not available for the current authentication method.",
                5,
                Some("x".into()),
            );
            p.trigger = Some(trigger.into());
            p
        };
        // Broken or suspect: state, reason, step and misses stay; asked
        // again at the current step.
        for (state, reason) in [
            (HealthState::Broken, Some(HealthReason::ProbeFailed)),
            (HealthState::Suspect, Some(HealthReason::NeverServed)),
        ] {
            let mut rec = HealthRecord::new("a", t(0));
            rec.set_state(state, reason, t(0));
            rec.probe_step = 2;
            rec.probe_misses = 1;
            rec.probe_due_at = Some(t(50));
            let p = noauth(t(100), "recheck");
            assert_eq!(p.error_class, Some(ProbeErrorClass::ModelDisabled));
            apply_probe(&mut rec, &p, &cfg);
            assert_eq!((rec.state, rec.reason), (state, reason));
            assert_eq!((rec.probe_step, rec.probe_misses), (2, 1));
            assert_eq!(rec.probe_due_at, Some(t(100) + cfg.backoff(2)));
            assert_eq!(rec.last_probe.as_ref(), Some(&p));
        }
        // Healthy: nothing planned.
        let mut h = HealthRecord::new("h", t(0));
        h.set_state(HealthState::Healthy, None, t(0));
        apply_probe(&mut h, &noauth(t(100), PROBE_TRIGGER_MANUAL), &cfg);
        assert_eq!(
            (h.state, h.reason, h.probe_due_at),
            (HealthState::Healthy, None, None)
        );
        assert_eq!((h.probe_step, h.probe_misses), (0, 0));
        // A manual probe never pushes back an automatic one due sooner...
        let mut u = HealthRecord::new("u", t(0));
        u.start_epoch(t(0));
        u.probe_due_at = Some(t(10));
        apply_probe(&mut u, &noauth(t(5), PROBE_TRIGGER_MANUAL), &cfg);
        assert_eq!(u.state, HealthState::Unverified);
        assert_eq!(u.probe_due_at, Some(t(10)));
        // ...but plans one when none is, or brings a later one forward.
        u.probe_due_at = None;
        apply_probe(&mut u, &noauth(t(5), PROBE_TRIGGER_MANUAL), &cfg);
        assert_eq!(u.probe_due_at, Some(t(5) + cfg.backoff(u.probe_step)));
        u.probe_due_at = Some(t(5) + Duration::days(3));
        apply_probe(&mut u, &noauth(t(5), PROBE_TRIGGER_MANUAL), &cfg);
        assert_eq!(u.probe_due_at, Some(t(5) + cfg.backoff(u.probe_step)));
        // An automatic one plans the current step's re-check as before.
        u.probe_due_at = Some(t(10));
        apply_probe(&mut u, &noauth(t(5), "auto"), &cfg);
        assert_eq!(u.probe_due_at, Some(t(5) + cfg.backoff(u.probe_step)));
    }

    #[test]
    fn a_manual_probe_that_decides_nothing_never_pushes_back_a_due_one() {
        let cfg = HealthConfig::default();
        let manual = |at: DateTime<Utc>, text: &str| {
            let mut p = ProbeResult::failed(at, text, 5, None);
            p.trigger = Some(PROBE_TRIGGER_MANUAL.into());
            p
        };
        // A timeout, a harness error, or a quota error on an account that
        // has served: in every flagged or unverified state, an automatic
        // re-check already due sooner stays where it is.
        for text in [
            "probe timed out after 90s",
            "internal failure",
            "429 rate limit",
        ] {
            for (state, reason) in [
                (HealthState::Broken, Some(HealthReason::ProbeFailed)),
                (HealthState::Suspect, Some(HealthReason::NeverServed)),
                (HealthState::Unverified, None),
            ] {
                let mut rec = HealthRecord::new("a", t(0));
                rec.last_success_at = Some(t(1));
                rec.set_state(state, reason, t(0));
                rec.probe_step = 1;
                rec.probe_due_at = Some(t(10));
                let p = manual(t(5), text);
                assert!(
                    matches!(
                        p.error_class,
                        Some(ProbeErrorClass::Unknown | ProbeErrorClass::Quota)
                    ),
                    "{text}"
                );
                apply_probe(&mut rec, &p, &cfg);
                assert_eq!((rec.state, rec.reason), (state, reason), "{text}");
                assert_eq!(rec.probe_due_at, Some(t(10)), "{text} {state:?}");
                assert_eq!(rec.probe_misses, 1, "{text}");
                // The step still moves on, as for an automatic one.
                assert_eq!(rec.probe_step, 2, "{text} {state:?}");
            }
        }
        // A later due time is brought forward; none due plans the next.
        let mut b = HealthRecord::new("b", t(0));
        b.set_state(HealthState::Broken, Some(HealthReason::ProbeFailed), t(0));
        b.probe_due_at = Some(t(5) + Duration::days(3));
        apply_probe(&mut b, &manual(t(5), "internal failure"), &cfg);
        assert_eq!(b.probe_due_at, Some(t(5) + cfg.backoff(1)));
        b.probe_due_at = None;
        apply_probe(&mut b, &manual(t(5), "internal failure"), &cfg);
        assert_eq!(b.probe_due_at, Some(t(5) + cfg.backoff(2)));
        // An automatic one plans the next step as before, due or not.
        b.probe_due_at = Some(t(10));
        let mut auto = ProbeResult::failed(t(5), "internal failure", 5, None);
        auto.trigger = Some("auto".into());
        apply_probe(&mut b, &auto, &cfg);
        assert_eq!(b.probe_due_at, Some(t(5) + cfg.backoff(3)));
        // Healthy: still nothing planned.
        let mut h = HealthRecord::new("h", t(0));
        h.set_state(HealthState::Healthy, None, t(0));
        apply_probe(&mut h, &manual(t(5), "probe timed out after 90s"), &cfg);
        assert_eq!((h.state, h.probe_due_at), (HealthState::Healthy, None));
        // A decisive one still plans its own re-check.
        let mut d = HealthRecord::new("d", t(0));
        d.start_epoch(t(0));
        d.probe_due_at = Some(t(10));
        apply_probe(&mut d, &manual(t(5), "401 UNAUTHENTICATED"), &cfg);
        assert_eq!(d.state, HealthState::Broken);
        assert_eq!(d.probe_due_at, Some(t(5) + cfg.backoff(0)));
    }

    #[test]
    fn a_released_account_is_broken_again_by_one_new_refusal() {
        let cfg = HealthConfig::default();
        let mut rec = HealthRecord::new("a", t(0));
        rec.set_state(HealthState::Broken, Some(HealthReason::NeverServed), t(0));
        rec.release(t(1000));
        assert_eq!(
            (rec.state, rec.reason),
            (HealthState::Suspect, Some(HealthReason::NeverServed))
        );
        // The failures that broke it no longer count: still suspect.
        let v = evaluate_account(&rec, &ev(fails(0, 30, 10)), &cfg, t(1100));
        assert_eq!(v.state, HealthState::Suspect);
        // One new refusal: broken again, same reason.
        let mut a = fails(0, 30, 10);
        a.extend(fails(1050, 1, 1));
        let v = evaluate_account(&rec, &ev(a), &cfg, t(1100));
        assert_eq!(
            (v.state, v.reason),
            (HealthState::Broken, Some(HealthReason::NeverServed))
        );
        // One real success: healthy.
        let v = evaluate_account(&rec, &ev(vec![ok_at(1060)]), &cfg, t(1100));
        assert_eq!((v.state, v.reason), (HealthState::Healthy, None));
    }

    #[test]
    fn a_limit_on_an_account_that_has_served_is_never_never_served() {
        let cfg = HealthConfig::default();
        let mut rec = HealthRecord::new("a", t(0));
        rec.last_success_at = Some(t(-3600));
        let v = evaluate_account(&rec, &ev(fails(10, 15, 60)), &cfg, t(2000));
        assert_eq!(v.state, HealthState::Healthy);
        // History before the first evaluation is never judged.
        let fresh = HealthRecord::new("b", t(10_000));
        let v = evaluate_account(&fresh, &ev(fails(0, 50, 60)), &cfg, t(10_001));
        assert_eq!(v.state, HealthState::Healthy);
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
        assert_eq!(
            (c.tenant_drain_min_seats, c.tenant_drain_min_failures),
            (2, 3)
        );
        assert!(c.auto_probes(crate::provider::SubscriptionProvider::Antigravity));
        assert!(!c.auto_probes(crate::provider::SubscriptionProvider::ClaudeCode));
        let mut odd = c.clone();
        odd.auto_probe_providers = vec!["nope".into()];
        assert!(odd.validate().is_err());
        c.validate().unwrap();
        let mut bad = c.clone();
        bad.probe_backoff_hours.clear();
        assert!(bad.validate().is_err());
        assert_eq!(c.backoff(0), Duration::hours(5));
        assert_eq!(c.backoff(1), Duration::hours(10));
        assert_eq!(c.backoff(7), Duration::hours(24));
    }
}
