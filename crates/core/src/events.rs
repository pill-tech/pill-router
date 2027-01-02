//! The plain-English activity event log: what the router did on its own
//! (switched accounts, paused one at its limit, used a banked reset, spilled
//! to a paid API) and what an operator changed.
//!
//! Every event is written through [`Database::insert_activity_event`], which
//! scrubs credential-shaped text out of `summary`, `target`, `model` and
//! `detail` before the row is stored, and keeps only the newest
//! [`MAX_ACTIVITY_EVENTS`] rows. Summaries are built here, in plain words:
//! no raw upstream payloads, internal jargon or lock codes.

use chrono::{DateTime, Datelike, Duration, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

use crate::login_end::LoginEnds;
use crate::routing::RoutingPriority;
use crate::storage::Database;

/// Rows kept in `activity_events` (older ones are pruned).
pub const MAX_ACTIVITY_EVENTS: usize = 5000;

/// Retention is enforced every this many inserts.
pub const ACTIVITY_PRUNE_EVERY: i64 = 100;

/// Spills to one paid API for one model closer together than this are one
/// spell, reported once.
pub const PAID_API_SPILL_SPELL_SECS: i64 = 300;

/// A spell of paid-API spill that keeps going is reported again once it has
/// lasted this long since it was last reported.
pub const PAID_API_SPILL_MAX_SPELL_SECS: i64 = 3600;

/// A hard lock whose end lands at most this long after an already-reported
/// one is the same limit, reported once. Relative resets ("in 3 days") and
/// the no-reset fallback are built from a fresh clock read per hit, so
/// concurrent hits differ by moments, not by a real change.
pub const HARD_LOCK_DEDUP_SLACK_SECS: i64 = 300;

/// Whether a hard lock ending at `new_until` repeats one already reported
/// as ending at `prior_until` (within [`HARD_LOCK_DEDUP_SLACK_SECS`]).
pub fn is_duplicate_hard_lock(prior_until: DateTime<Utc>, new_until: DateTime<Utc>) -> bool {
    prior_until
        .checked_add_signed(Duration::seconds(HARD_LOCK_DEDUP_SLACK_SECS))
        .is_none_or(|limit| new_until <= limit)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityEventKind {
    /// A request or session moved to another account.
    AccountSwitch,
    /// An account was paused at its limit (or after repeated failures).
    QuotaLock,
    /// A banked reset was used (confirmed, refused or unclear).
    ResetRedeemed,
    /// No subscription account could serve, so a paid API did.
    PaidApiSpill,
    /// An account needs signing in again, or finished signing in, or logins
    /// end soon.
    SigninAlert,
    /// An operator changed an account (priority, on/off).
    AccountControl,
    /// An account's health changed (broken, suspect, unverified, healthy).
    AccountHealth,
}

impl ActivityEventKind {
    pub const ALL: [ActivityEventKind; 7] = [
        ActivityEventKind::AccountSwitch,
        ActivityEventKind::QuotaLock,
        ActivityEventKind::ResetRedeemed,
        ActivityEventKind::PaidApiSpill,
        ActivityEventKind::SigninAlert,
        ActivityEventKind::AccountControl,
        ActivityEventKind::AccountHealth,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            ActivityEventKind::AccountSwitch => "account_switch",
            ActivityEventKind::QuotaLock => "quota_lock",
            ActivityEventKind::ResetRedeemed => "reset_redeemed",
            ActivityEventKind::PaidApiSpill => "paid_api_spill",
            ActivityEventKind::SigninAlert => "signin_alert",
            ActivityEventKind::AccountControl => "account_control",
            ActivityEventKind::AccountHealth => "account_health",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s.trim())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivitySeverity {
    Info,
    Warn,
    Error,
}

impl ActivitySeverity {
    pub const fn as_str(&self) -> &'static str {
        match self {
            ActivitySeverity::Info => "info",
            ActivitySeverity::Warn => "warn",
            ActivitySeverity::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "info" => Some(ActivitySeverity::Info),
            "warn" => Some(ActivitySeverity::Warn),
            "error" => Some(ActivitySeverity::Error),
            _ => None,
        }
    }
}

/// One stored event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub id: i64,
    pub ts: DateTime<Utc>,
    pub kind: ActivityEventKind,
    pub severity: ActivitySeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

/// An event to record (the id is assigned on insert).
#[derive(Debug, Clone, PartialEq)]
pub struct NewActivityEvent {
    pub ts: DateTime<Utc>,
    pub kind: ActivityEventKind,
    pub severity: ActivitySeverity,
    pub provider: Option<String>,
    pub account_id: Option<String>,
    pub model: Option<String>,
    pub target: Option<String>,
    pub summary: String,
    pub detail: Option<Value>,
}

impl NewActivityEvent {
    pub fn new(
        kind: ActivityEventKind,
        severity: ActivitySeverity,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            ts: Utc::now(),
            kind,
            severity,
            provider: None,
            account_id: None,
            model: None,
            target: None,
            summary: summary.into(),
            detail: None,
        }
    }

    pub fn at(mut self, ts: DateTime<Utc>) -> Self {
        self.ts = ts;
        self
    }

    pub fn provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    /// The account, and its `acct:<id>` target unless one is set already.
    pub fn account(mut self, account_id: impl Into<String>) -> Self {
        let id = account_id.into();
        if self.target.is_none() {
            self.target = Some(crate::routing::account_key(&id));
        }
        self.account_id = Some(id);
        self
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn target(mut self, target: impl Into<String>) -> Self {
        self.target = Some(target.into());
        self
    }

    pub fn detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }
}

/// Filters for reading events back, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityQuery {
    pub limit: usize,
    pub kind: Option<ActivityEventKind>,
    pub account_id: Option<String>,
    pub provider: Option<String>,
    /// Only events at or after this time.
    pub since: Option<DateTime<Utc>>,
    /// Only events older than this id (the previous page's `next_before_id`).
    pub before_id: Option<i64>,
}

impl Default for ActivityQuery {
    fn default() -> Self {
        Self {
            limit: 50,
            kind: None,
            account_id: None,
            provider: None,
            since: None,
            before_id: None,
        }
    }
}

/// One page of events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActivityPage {
    pub events: Vec<ActivityEvent>,
    pub has_more: bool,
    /// Pass as `before_id` for the next (older) page; `None` on the last one.
    pub next_before_id: Option<i64>,
}

/// Record `ev`, never failing the caller: a storage error is logged and the
/// event dropped. Returns the new row's id.
pub fn record(db: &Database, ev: NewActivityEvent) -> Option<i64> {
    match db.insert_activity_event(&ev) {
        Ok(id) => Some(id),
        Err(e) => {
            tracing::warn!(kind = ev.kind.as_str(), error = %e, "could not record activity event");
            None
        }
    }
}

/// A `signin_alert` (warn) when `account_id` moved from `prior` into
/// `needs_signin` or `validation_required`. Staying there is not news, nor is
/// any other status. Call it with the status a write replaced (as
/// [`Database::set_account_status`] returns it), so each change into a
/// sign-in block is reported once, whichever writer made it. The account's
/// label and provider come from its stored row.
pub fn note_signin_transition(
    db: &Database,
    account_id: &str,
    prior: Option<&str>,
    status: &str,
    now: DateTime<Utc>,
) -> Option<i64> {
    let validation = match status {
        "needs_signin" => false,
        "validation_required" => true,
        _ => return None,
    };
    if prior == Some(status) {
        return None;
    }
    let row = db.get_account(account_id).ok().flatten();
    let label = row
        .as_ref()
        .map(|r| r.label.trim())
        .filter(|l| !l.is_empty())
        .unwrap_or(account_id);
    let mut ev = NewActivityEvent::new(
        ActivityEventKind::SigninAlert,
        ActivitySeverity::Warn,
        summary_signin_needed(label, validation),
    )
    .at(now)
    .account(account_id)
    .detail(serde_json::json!({
        "status": status,
        "previous_status": prior,
    }));
    if let Some(r) = &row {
        ev = ev.provider(r.provider.as_str());
    }
    record(db, ev)
}

/// [`Database::set_account_status`] followed by [`note_signin_transition`]
/// for the status it replaced. Returns that prior status.
pub fn set_account_status_noting_signin(
    db: &Database,
    account_id: &str,
    status: &str,
    last_error: Option<&str>,
    now: DateTime<Utc>,
) -> crate::error::CoreResult<String> {
    let prior = db.set_account_status(account_id, status, last_error)?;
    note_signin_transition(db, account_id, Some(&prior), status, now);
    Ok(prior)
}

/// Per-`(provider_id, model)` spells of paid-API spill: the first spill of a
/// spell is reported, later ones within [`PAID_API_SPILL_SPELL_SECS`] of the
/// previous spill are not, until the spell has run for
/// [`PAID_API_SPILL_MAX_SPELL_SECS`] since it was last reported (then it is
/// reported again, so hours of continuous spill never read as one line).
/// [`SpillThrottle::observe_spell`] keys the same spells on any parts (the
/// proxy's account switches use `(model, from, to)`).
#[derive(Debug, Default)]
pub struct SpillThrottle {
    last: Mutex<HashMap<SpellKey, SpellTimes>>,
}

/// The parts a spell is keyed on, such as `(provider_id, model)`.
type SpellKey = Vec<String>;
/// `(last reported, last spill)` of a spell.
type SpellTimes = (DateTime<Utc>, DateTime<Utc>);

impl SpillThrottle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Note a spill at `now`; whether it starts a new spell (and should be
    /// reported).
    pub fn observe(&self, provider_id: &str, model: &str, now: DateTime<Utc>) -> bool {
        self.observe_spell(&[provider_id, model], now)
    }

    /// Note an occurrence keyed on `parts` at `now`; whether it starts a new
    /// spell (and should be reported).
    pub fn observe_spell(&self, parts: &[&str], now: DateTime<Utc>) -> bool {
        let mut g = self.last.lock();
        let key: SpellKey = parts.iter().map(|p| p.to_string()).collect();
        let prior = g.get(&key).copied();
        let report = prior.is_none_or(|(reported, last)| {
            now - last >= Duration::seconds(PAID_API_SPILL_SPELL_SECS)
                || now < last
                || now - reported >= Duration::seconds(PAID_API_SPILL_MAX_SPELL_SECS)
        });
        let reported = match prior {
            Some((reported, _)) if !report => reported,
            _ => now,
        };
        g.insert(key, (reported, now));
        // Spells that ended long ago are forgotten.
        let horizon = now - Duration::seconds(PAID_API_SPILL_SPELL_SECS * 12);
        g.retain(|_, (_, last)| *last >= horizon);
        report
    }
}

// ---------------------------------------------------------------- summaries

/// A name for a sentence: as given, without surrounding whitespace.
fn trimmed(s: &str) -> String {
    s.trim().to_string()
}

/// `t` for a sentence read at `now`: the time of day when it is today,
/// with the date otherwise (and the year when it is another year).
fn when(t: DateTime<Utc>, now: DateTime<Utc>) -> String {
    use chrono::Datelike;
    if t.date_naive() == now.date_naive() {
        t.format("%H:%M UTC").to_string()
    } else if t.year() == now.year() {
        t.format("%b %-d %H:%M UTC").to_string()
    } else {
        t.format("%b %-d %Y %H:%M UTC").to_string()
    }
}

/// "Switched claude-opus-5-5 from Work to Personal"
pub fn summary_account_switch(model: &str, from_label: &str, to_label: &str) -> String {
    format!(
        "Switched {} from {} to {}",
        trimmed(model),
        trimmed(from_label),
        trimmed(to_label)
    )
}

/// An account paused at its limit for `model`, until `until` when known
/// (worded for a reader at `now`).
pub fn summary_quota_lock(
    label: &str,
    model: &str,
    until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> String {
    match until {
        Some(t) => format!(
            "{} reached its limit for {}; paused until {}",
            trimmed(label),
            trimmed(model),
            when(t, now)
        ),
        None => format!(
            "{} reached its limit for {}; paused for now",
            trimmed(label),
            trimmed(model)
        ),
    }
}

/// An account paused after failing several times in a row.
pub fn summary_repeated_failures(label: &str, model: &str) -> String {
    format!(
        "{} kept failing for {}; paused for a few minutes",
        trimmed(label),
        trimmed(model)
    )
}

/// One model paused on an account until `until` after it kept failing there
/// (worded for a reader at `now`). Not a quota statement: the account keeps
/// serving its other models.
pub fn summary_model_paused(
    label: &str,
    model: &str,
    until: DateTime<Utc>,
    now: DateTime<Utc>,
) -> String {
    format!(
        "{} kept failing for {}; paused until {}",
        trimmed(label),
        trimmed(model),
        when(until, now)
    )
}

/// An account paused for a few minutes after the provider refused its
/// sign-in for `model`.
pub fn summary_signin_pause(label: &str, model: &str) -> String {
    format!(
        "{} was refused sign-in for {}; paused for a few minutes",
        trimmed(label),
        trimmed(model)
    )
}

/// An account paused until `until` because it needs sign-in for `model`
/// (worded for a reader at `now`).
pub fn summary_signin_lock(
    label: &str,
    model: &str,
    until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> String {
    match until {
        Some(t) => format!(
            "{} needs sign-in for {}; paused until {}",
            trimmed(label),
            trimmed(model),
            when(t, now)
        ),
        None => format!(
            "{} needs sign-in for {}; paused for now",
            trimmed(label),
            trimmed(model)
        ),
    }
}

/// How a banked reset attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetOutcome {
    Confirmed,
    Rejected,
    Ambiguous,
    /// It was not sent, or not taken for want of a valid sign-in, and no
    /// earlier try may have gone through.
    NotSent {
        /// The account needs to be signed in again.
        sign_in_needed: bool,
    },
}

impl ResetOutcome {
    pub const fn as_str(&self) -> &'static str {
        match self {
            ResetOutcome::Confirmed => "confirmed",
            ResetOutcome::Rejected => "rejected",
            ResetOutcome::Ambiguous => "ambiguous",
            ResetOutcome::NotSent { .. } => "not_sent",
        }
    }

    pub const fn severity(&self) -> ActivitySeverity {
        match self {
            ResetOutcome::Confirmed => ActivitySeverity::Info,
            ResetOutcome::Rejected => ActivitySeverity::Error,
            ResetOutcome::Ambiguous | ResetOutcome::NotSent { .. } => ActivitySeverity::Warn,
        }
    }
}

/// A banked reset on `label`, used automatically or by hand.
pub fn summary_reset_redeemed(label: &str, outcome: ResetOutcome, automatic: bool) -> String {
    let how = if automatic { " automatically" } else { "" };
    match outcome {
        ResetOutcome::Confirmed => format!("Used a banked reset on {}{how}", trimmed(label)),
        ResetOutcome::Rejected => {
            format!(
                "A banked reset on {} was turned down by the provider",
                trimmed(label)
            )
        }
        ResetOutcome::Ambiguous => format!(
            "A banked reset on {} may not have gone through; it will be checked again",
            trimmed(label)
        ),
        ResetOutcome::NotSent {
            sign_in_needed: false,
        } => format!(
            "A banked reset on {} could not be sent, so nothing was used",
            trimmed(label)
        ),
        ResetOutcome::NotSent {
            sign_in_needed: true,
        } => format!(
            "A banked reset on {} could not be sent because the account needs to be signed in again; nothing was used",
            trimmed(label)
        ),
    }
}

/// No subscription account could serve `model`, so `provider_label` did.
pub fn summary_paid_api_spill(model: &str, provider_label: &str) -> String {
    format!(
        "No subscription account could serve {}, so paid API {} took over",
        trimmed(model),
        trimmed(provider_label)
    )
}

/// An account that needs signing in again (`validation`: the provider asks
/// for the account to be verified instead).
pub fn summary_signin_needed(label: &str, validation: bool) -> String {
    if validation {
        format!(
            "{} needs to be verified with its provider before it can serve again",
            trimmed(label)
        )
    } else {
        format!("{} needs to be signed in again", trimmed(label))
    }
}

/// An account finished signing in.
pub fn summary_signed_in(label: &str) -> String {
    format!("{} is signed in and ready", trimmed(label))
}

/// The login of a Claude Code account ends soon.
pub fn summary_login_ends(label: &str, ends: &LoginEnds) -> String {
    format!("{} login ends {}", trimmed(label), login_days(ends))
}

/// The logins of `count` Claude Code accounts, more than one, end soon.
pub fn summary_logins_end(count: usize, ends: &LoginEnds) -> String {
    format!("{count} Claude logins end {}", login_days(ends))
}

/// `9–12 Jan (estimated)`.
fn login_days(ends: &LoginEnds) -> String {
    let (from, to) = (ends.earliest, ends.latest);
    let days = if from.date_naive() == to.date_naive() {
        to.format("%-d %b").to_string()
    } else if (from.year(), from.month()) == (to.year(), to.month()) {
        format!("{}–{}", from.day(), to.format("%-d %b"))
    } else {
        format!("{} – {}", from.format("%-d %b"), to.format("%-d %b"))
    };
    let estimated = if ends.estimated { " (estimated)" } else { "" };
    format!("{days}{estimated}")
}

/// An operator changed an account's routing priority.
pub fn summary_priority_changed(label: &str, priority: RoutingPriority) -> String {
    match priority {
        RoutingPriority::Rest => format!("{} is resting and takes no requests", trimmed(label)),
        p => format!("{} set to {}", trimmed(label), p.plain_label()),
    }
}

/// An operator cleared the lock on one model of an account, so the router
/// tries that pair again.
pub fn summary_model_lock_cleared(label: &str, model: &str) -> String {
    format!("{} can try {} again", trimmed(label), model.trim())
}

/// An operator turned an account on or off.
pub fn summary_enabled_changed(label: &str, enabled: bool) -> String {
    if enabled {
        format!("{} turned on", trimmed(label))
    } else {
        format!("{} turned off", trimmed(label))
    }
}

/// Summary of an account health change: `Work: broken (Never served)`,
/// `Work: healthy again`.
pub fn summary_account_health(
    label: &str,
    state: crate::account_health::HealthState,
    reason: Option<crate::account_health::HealthReason>,
) -> String {
    use crate::account_health::HealthState;
    match (state, reason) {
        (HealthState::Healthy, _) => format!("{label}: healthy again"),
        (HealthState::Unverified, _) => format!("{label}: unverified until it serves"),
        (s, Some(r)) => format!("{label}: {} ({})", s.as_str(), r.plain_label()),
        (s, None) => format!("{label}: {}", s.as_str()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(secs: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + Duration::seconds(secs)
    }

    #[test]
    fn a_login_summary_names_its_days() {
        let say = |count, from: &str, to: &str, estimated| {
            let at = |d: &str| format!("{d}T12:00:00Z").parse().unwrap();
            let ends = LoginEnds {
                earliest: at(from),
                latest: at(to),
                estimated,
            };
            match count {
                1 => summary_login_ends(" Claude Max #4 ", &ends),
                _ => summary_logins_end(count, &ends),
            }
        };
        for (got, want) in [
            (
                say(29, "2027-01-09", "2027-01-14", true),
                "29 Claude logins end 9–14 Jan (estimated)",
            ),
            (
                say(1, "2027-01-09", "2027-01-12", true),
                "Claude Max #4 login ends 9–12 Jan (estimated)",
            ),
            (
                say(1, "2027-01-30", "2027-02-02", false),
                "Claude Max #4 login ends 30 Jan – 2 Feb",
            ),
            (
                say(2, "2026-12-30", "2027-01-02", false),
                "2 Claude logins end 30 Dec – 2 Jan",
            ),
            (
                say(2, "2027-01-09", "2027-01-09", false),
                "2 Claude logins end 9 Jan",
            ),
        ] {
            assert_eq!(got, want);
        }
    }

    #[test]
    fn hard_lock_dedup_allows_slack_and_flags_later_resets() {
        let prior = t(3600);
        assert!(is_duplicate_hard_lock(prior, prior));
        assert!(is_duplicate_hard_lock(prior, t(0)));
        assert!(is_duplicate_hard_lock(prior, t(3601)));
        assert!(is_duplicate_hard_lock(
            prior,
            prior + Duration::seconds(HARD_LOCK_DEDUP_SLACK_SECS)
        ));
        assert!(!is_duplicate_hard_lock(
            prior,
            prior + Duration::seconds(HARD_LOCK_DEDUP_SLACK_SECS + 1)
        ));
        assert!(!is_duplicate_hard_lock(prior, t(3600 + 86_400)));
    }

    #[test]
    fn hard_lock_dedup_does_not_overflow_at_the_end_of_time() {
        let max = DateTime::<Utc>::MAX_UTC;
        // The slack cannot be added past the end of time: any lock is the
        // same one, and nothing panics.
        assert!(is_duplicate_hard_lock(max, max));
        assert!(is_duplicate_hard_lock(max, t(0)));
        let near = max - Duration::seconds(HARD_LOCK_DEDUP_SLACK_SECS / 2);
        assert!(is_duplicate_hard_lock(near, max));
        assert!(!is_duplicate_hard_lock(t(0), max));
    }

    #[test]
    fn kinds_and_severities_round_trip() {
        for k in ActivityEventKind::ALL {
            let json = serde_json::to_string(&k).unwrap();
            assert_eq!(json, format!("\"{}\"", k.as_str()));
            assert_eq!(ActivityEventKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(ActivityEventKind::parse("nope"), None);
        for s in [
            ActivitySeverity::Info,
            ActivitySeverity::Warn,
            ActivitySeverity::Error,
        ] {
            assert_eq!(ActivitySeverity::parse(s.as_str()), Some(s));
        }
        assert_eq!(ActivitySeverity::parse("fatal"), None);
    }

    #[test]
    fn spill_spells_are_reported_once() {
        let th = SpillThrottle::new();
        assert!(th.observe("api", "m", t(0)));
        // Continuous spill: one spell.
        assert!(!th.observe("api", "m", t(60)));
        assert!(!th.observe("api", "m", t(340)));
        // Another model or provider is its own spell.
        assert!(th.observe("api", "other", t(340)));
        assert!(th.observe("api2", "m", t(340)));
        // A quiet gap of at least the spell length starts a new one.
        assert!(th.observe("api", "m", t(340 + PAID_API_SPILL_SPELL_SECS)));
        assert!(!th.observe("api", "m", t(341 + PAID_API_SPILL_SPELL_SECS)));
    }

    #[test]
    fn a_long_spill_spell_is_reported_again_every_hour() {
        let th = SpillThrottle::new();
        assert!(th.observe("api", "m", t(0)));
        // Spills every minute, never a quiet gap: re-reported once an hour.
        let mut reported = vec![];
        for minute in 1..=150 {
            if th.observe("api", "m", t(minute * 60)) {
                reported.push(minute);
            }
        }
        assert_eq!(reported, vec![60, 120]);
        // A quiet gap still starts a fresh spell (and a fresh hour).
        let resumed = 150 * 60 + PAID_API_SPILL_SPELL_SECS;
        assert!(th.observe("api", "m", t(resumed)));
        let again: Vec<i64> = (1..=60)
            .filter(|m| th.observe("api", "m", t(resumed + m * 60)))
            .collect();
        assert_eq!(again, vec![PAID_API_SPILL_MAX_SPELL_SECS / 60]);
    }

    #[test]
    fn signin_transitions_are_noted_once_per_change_by_any_writer() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_account("a1", crate::SubscriptionProvider::Codex, "Work", "active")
            .unwrap();
        let alerts = |db: &Database| {
            db.query_activity_events(&ActivityQuery {
                kind: Some(ActivityEventKind::SigninAlert),
                ..Default::default()
            })
            .unwrap()
            .events
        };
        // Two writers in a row (e.g. a rejected refresh, then the poll that
        // made it): only the first one changed anything.
        let prior =
            set_account_status_noting_signin(&db, "a1", "needs_signin", Some("x"), t(0)).unwrap();
        assert_eq!(prior, "active");
        let prior =
            set_account_status_noting_signin(&db, "a1", "needs_signin", Some("y"), t(1)).unwrap();
        assert_eq!(prior, "needs_signin");
        let a = alerts(&db);
        assert_eq!(a.len(), 1, "{a:?}");
        assert_eq!(a[0].severity, ActivitySeverity::Warn);
        assert_eq!(a[0].summary, "Work needs to be signed in again");
        assert_eq!(a[0].provider.as_deref(), Some("codex"));
        assert_eq!(a[0].detail.as_ref().unwrap()["previous_status"], "active");
        // Other statuses are not sign-in news; validation is.
        set_account_status_noting_signin(&db, "a1", "error", None, t(2)).unwrap();
        set_account_status_noting_signin(&db, "a1", "validation_required", None, t(3)).unwrap();
        assert_eq!(alerts(&db).len(), 2);
        // An unknown account is an error, and no alert.
        assert!(set_account_status_noting_signin(&db, "zz", "needs_signin", None, t(4)).is_err());
        assert_eq!(alerts(&db).len(), 2);
    }

    #[test]
    fn summaries_are_plain_english() {
        let not_sent = |sign_in_needed| ResetOutcome::NotSent { sign_in_needed };
        let all = [
            summary_account_switch("claude-opus-5-5", "Work", "Personal"),
            summary_quota_lock("Work", "claude-opus-5-5", Some(t(3600)), t(0)),
            summary_quota_lock("Work", "claude-opus-5-5", None, t(0)),
            summary_repeated_failures("Work", "gpt-5"),
            summary_model_paused("Work", "gemini-4-neon-high", t(1200), t(0)),
            summary_signin_pause("Work", "gpt-5"),
            summary_reset_redeemed("Work", ResetOutcome::Confirmed, true),
            summary_reset_redeemed("Work", ResetOutcome::Rejected, false),
            summary_reset_redeemed("Work", ResetOutcome::Ambiguous, false),
            summary_reset_redeemed("Work", not_sent(false), false),
            summary_reset_redeemed("Work", not_sent(true), false),
            summary_paid_api_spill("claude-opus-5-5", "Mock"),
            summary_signin_needed("Work", false),
            summary_signin_needed("Work", true),
            summary_signed_in("Work"),
            summary_priority_changed("Work", RoutingPriority::SaveForLast),
            summary_priority_changed("Work", RoutingPriority::Rest),
            summary_enabled_changed("Work", false),
        ];
        for s in &all {
            for jargon in [
                "ACP", "SSE", "SQLite", "TOML", "PKCE", "LOCKED:", "Hard", "{", "acct:",
            ] {
                assert!(!s.contains(jargon), "{jargon} in {s}");
            }
        }
        assert_eq!(
            summary_quota_lock("Work", "m", Some(t(3600)), t(0)),
            "Work reached its limit for m; paused until 01:00 UTC"
        );
        assert_eq!(
            summary_quota_lock("Work", "m", Some(t(86_400 * 3 + 600)), t(0)),
            "Work reached its limit for m; paused until Dec 4 00:10 UTC"
        );
        assert_eq!(
            summary_quota_lock("Work", "m", Some(t(86_400 * 40)), t(0)),
            "Work reached its limit for m; paused until Jan 10 2027 00:00 UTC"
        );
        assert_eq!(
            summary_model_paused("Work", "m", t(75 * 60 + 300), t(0)),
            "Work kept failing for m; paused until 01:20 UTC"
        );
        assert_eq!(
            summary_model_paused("Work", "m", t(86_400 + 3600), t(0)),
            "Work kept failing for m; paused until Dec 2 01:00 UTC"
        );
        for quota in ["limit", "quota", "few minutes"] {
            let s = summary_model_paused("Work", "m", t(1200), t(0));
            assert!(!s.contains(quota), "{quota} in {s}");
        }
        assert_eq!(
            summary_reset_redeemed("Work", ResetOutcome::Confirmed, true),
            "Used a banked reset on Work automatically"
        );
        assert_eq!(
            summary_priority_changed("Work", RoutingPriority::UseFirst),
            "Work set to Use first"
        );
    }

    #[test]
    fn builder_sets_account_target() {
        let e = NewActivityEvent::new(
            ActivityEventKind::AccountControl,
            ActivitySeverity::Info,
            "x",
        )
        .account("a1");
        assert_eq!(e.target.as_deref(), Some("acct:a1"));
        let e = NewActivityEvent::new(ActivityEventKind::PaidApiSpill, ActivitySeverity::Warn, "x")
            .target("api:p")
            .account("a1");
        assert_eq!(e.target.as_deref(), Some("api:p"));
    }
}
