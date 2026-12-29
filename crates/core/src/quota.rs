//! Quota Bucket Graph: per-account live buckets and the `(account, model) -> buckets` resolver.

use chrono::{DateTime, Duration, Utc};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use crate::error::CoreError;
use crate::provider::{ModelFamily, SubscriptionProvider, antigravity_family};

/// Reason code used when the provider demands account re-validation.
pub const VALIDATION_REQUIRED: &str = "VALIDATION_REQUIRED";
pub const NEEDS_SIGNIN: &str = "NEEDS_SIGNIN";
pub const DISABLED: &str = "DISABLED";
/// A quota rejection naming no model scope stays account-wide when one of the
/// account's general windows (`five_hour`, `seven_day`) is at or above this
/// share used; below it, a model drawing on a scoped weekly bucket only
/// exhausts that bucket.
///
/// # Threshold ladder (intentional, do not unify)
///
/// Three general-window thresholds decide between pausing one model family
/// and locking the whole account. They step down on purpose:
///
/// 1. **100%**: a *rejected* unified-header snapshot is inferred as scoped
///    only while no general window is full (`RateLimitApplier` in the proxy's
///    `oauth.rs`, which passes `100.0` to `infer_scoped_weekly_rejection`).
///    The headers are fresh, so only a full window proves an account-wide
///    limit.
/// 2. **99%** (this constant): a quota error *without* rejected headers (a
///    plain `429` or a harness quota error) is inferred as scoped only below
///    99%. There is less evidence, so a nearly full account is locked.
/// 3. **98%** ([`POLL_CLEAR_MAX_GENERAL_PCT`]): an active poll clears a stale
///    account-wide hard lock only when every general window is below 98%. The
///    reset planner judges a lock by the same number after a banked reset the
///    provider gave no clear answer to.
///
/// The gap between rungs 2 and 3 is hysteresis: an account locked with a
/// general window at 99% or more stays locked until a poll shows it below
/// 98%, so a lock that the next request would reinstall is never cleared and
/// the account cannot flap between locked and unlocked.
pub const SCOPED_FALLBACK_GENERAL_FULL_PCT: f64 = 99.0;
/// A fresh active poll clears a stale account-wide quota lock only while
/// every headroom window it reports (the [`GENERAL_WINDOWS`], plus
/// Antigravity's per-family windows) is below this share used (well clear of
/// 100%, so the lock cannot flap on an account that is nearly out).
///
/// Third rung of the threshold ladder on
/// [`SCOPED_FALLBACK_GENERAL_FULL_PCT`].
pub const POLL_CLEAR_MAX_GENERAL_PCT: f64 = 98.0;
/// The windows every request on an account draws on, whatever its model.
pub const GENERAL_WINDOWS: &[BucketKind] = &[
    BucketKind::FiveHour,
    BucketKind::SevenDay,
    BucketKind::SpendCap,
];
/// Antigravity's flagship Gemini quota family.
pub const ANTIGRAVITY_GEMINI_ARGON: &str = "gemini_argon";
/// Antigravity's general Gemini quota family (the `gemini_argon` fallback).
pub const ANTIGRAVITY_GEMINI: &str = "gemini";
/// Antigravity's third-party (Claude + GPT) quota family.
pub const ANTIGRAVITY_CLAUDE_GPT: &str = "claude_gpt";
/// Reason code of a quota family the account's plan does not include at all
/// (a Google Workspace plan's third-party models, billed pay-as-you-go): the
/// account never serves it. Never a sign-in or validation problem.
pub const PLAN_NOT_INCLUDED: &str = "PLAN_NOT_INCLUDED";

/// The two Antigravity lanes the planner and the portal show as separate
/// providers: Gemini (`gemini`, `gemini_argon`) and third-party models
/// (`claude_gpt`).
pub const ANTIGRAVITY_LANES: [&str; 2] = [ANTIGRAVITY_GEMINI, ANTIGRAVITY_CLAUDE_GPT];

/// The Antigravity lane ([`ANTIGRAVITY_LANES`]) a quota family belongs to:
/// `gemini` / `gemini_argon` to `gemini`, `claude_gpt` (or any Claude / GPT
/// family name) to `claude_gpt`. `None` for anything else.
pub fn antigravity_lane_of(family: &str) -> Option<&'static str> {
    let f = family.trim().to_ascii_lowercase();
    if f == ANTIGRAVITY_GEMINI || f == ANTIGRAVITY_GEMINI_ARGON || f.starts_with("gemini") {
        Some(ANTIGRAVITY_GEMINI)
    } else if f == ANTIGRAVITY_CLAUDE_GPT || f.contains("claude") || f.contains("gpt") {
        Some(ANTIGRAVITY_CLAUDE_GPT)
    } else {
        None
    }
}

/// Whether a bucket scope names a Gemini quota family (`gemini`, or the
/// flagship `gemini_argon`).
pub fn is_gemini_family(scope: Option<&str>) -> bool {
    matches!(scope, Some(ANTIGRAVITY_GEMINI | ANTIGRAVITY_GEMINI_ARGON))
}

/// Whether `tier` is a Google Workspace Antigravity plan (`ws-*`, e.g.
/// `ws-gemini-teams-premium-tier`): Gemini without reported quota, and no
/// third-party models in its base quota.
pub fn is_workspace_plan_tier(tier: &str) -> bool {
    tier.trim()
        .to_ascii_lowercase()
        .replace('-', "_")
        .starts_with("ws_")
}

/// Whether `b` is a [`PLAN_NOT_INCLUDED`] marker: a family the plan excludes.
pub fn is_plan_not_included(b: &QuotaBucket) -> bool {
    !b.eligible && b.ineligible_reason.as_deref() == Some(PLAN_NOT_INCLUDED)
}

/// The marker for a family the plan excludes (see [`PLAN_NOT_INCLUDED`]): a
/// weekly window for `family`, fully used with no reset, ineligible.
pub fn plan_not_included_marker(family: &str) -> QuotaBucket {
    let mut b = QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilySevenDay, family),
        100.0,
        None,
    );
    b.eligible = false;
    b.ineligible_reason = Some(PLAN_NOT_INCLUDED.to_string());
    b
}

/// The quota routing reads for `account`, from its polled quota `q`. A
/// Google Workspace Antigravity plan ([`is_workspace_plan_tier`]) has no
/// third-party models in its base quota: while no poll has reported that
/// family (a new account, or one not polled since a restart), its
/// [`PLAN_NOT_INCLUDED`] marker stands in, so Claude and GPT are refused
/// before the first poll as after it (never billed pay-as-you-go). Every
/// other account's quota is returned as it is.
pub fn with_plan_exclusions(
    account: &crate::config::AccountConfig,
    q: Option<AccountQuota>,
    now: DateTime<Utc>,
) -> Option<AccountQuota> {
    let workspace = account.provider == SubscriptionProvider::Antigravity
        && is_workspace_plan_tier(&account.plan_tier);
    let reported = q.as_ref().is_some_and(|q| {
        q.buckets
            .iter()
            .any(|b| b.key.scope.as_deref() == Some(ANTIGRAVITY_CLAUDE_GPT))
    });
    if !workspace || reported {
        return q;
    }
    let mut q = q.unwrap_or_else(|| AccountQuota::new(&account.id, account.provider, now));
    q.upsert_bucket(plan_not_included_marker(ANTIGRAVITY_CLAUDE_GPT));
    Some(q)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum BucketKind {
    FiveHour,
    SevenDay,
    ScopedWeekly,
    FamilyFiveHour,
    FamilySevenDay,
    SpendCap,
}

impl BucketKind {
    pub const fn as_str(&self) -> &'static str {
        match self {
            BucketKind::FiveHour => "five_hour",
            BucketKind::SevenDay => "seven_day",
            BucketKind::ScopedWeekly => "scoped_weekly",
            BucketKind::FamilyFiveHour => "family_five_hour",
            BucketKind::FamilySevenDay => "family_seven_day",
            BucketKind::SpendCap => "spend_cap",
        }
    }

    /// Nominal window length in hours (spend caps are monthly).
    pub const fn window_hours(&self) -> i64 {
        match self {
            BucketKind::FiveHour | BucketKind::FamilyFiveHour => 5,
            BucketKind::SevenDay | BucketKind::ScopedWeekly | BucketKind::FamilySevenDay => 168,
            BucketKind::SpendCap => 720,
        }
    }

    pub const fn is_short_window(&self) -> bool {
        matches!(self, BucketKind::FiveHour | BucketKind::FamilyFiveHour)
    }

    pub const fn is_weekly(&self) -> bool {
        matches!(
            self,
            BucketKind::SevenDay | BucketKind::ScopedWeekly | BucketKind::FamilySevenDay
        )
    }

    /// An Antigravity per-family window (`family_five_hour`, `family_seven_day`).
    pub const fn is_family(&self) -> bool {
        matches!(
            self,
            BucketKind::FamilyFiveHour | BucketKind::FamilySevenDay
        )
    }
}

/// Longest usage window (seconds) filed as the short (5h) window: one day.
///
/// The short window is 5h today; a day leaves room for it to be retuned
/// (e.g. 8h) without mistaking a multi-day window for it. Anything longer is
/// filed as the weekly (7d) window.
pub const USAGE_SHORT_WINDOW_MAX_SECS: f64 = 24.0 * 3600.0;

/// One window of a two-window usage report: the Codex `x-codex-primary-*` /
/// `x-codex-secondary-*` response headers, or the `wham/usage` poll's
/// `primary_window` / `secondary_window`. Both are filed by
/// [`file_usage_windows`], so requests and polls fill the same buckets.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageWindow {
    /// Percent used, 0-100 (not clamped).
    pub used_pct: f64,
    pub resets_at: Option<DateTime<Utc>>,
    /// Window length in seconds, when reported.
    pub length_secs: Option<f64>,
}

impl UsageWindow {
    /// The bucket this window's length files it under ([`classify_usage_window`]).
    pub fn kind(&self) -> Option<BucketKind> {
        classify_usage_window(self.length_secs)
    }

    /// A zeroed window with no usable length: upstream's "no data" placeholder.
    /// Codex's own client drops these (`has_data`).
    pub fn is_placeholder(&self) -> bool {
        self.used_pct == 0.0 && self.kind().is_none()
    }
}

/// Files a usage window by its length: unknown, zero or negative is
/// unclassified (`None`); up to [`USAGE_SHORT_WINDOW_MAX_SECS`] is the 5h
/// window; anything longer is the 7d window.
pub fn classify_usage_window(length_secs: Option<f64>) -> Option<BucketKind> {
    match length_secs {
        Some(s) if s.is_finite() && s > 0.0 => Some(if s <= USAGE_SHORT_WINDOW_MAX_SECS {
            BucketKind::FiveHour
        } else {
            BucketKind::SevenDay
        }),
        _ => None,
    }
}

/// Whether `a` is more constraining than `b` when both land in one slot:
/// higher use, then later reset. A full tie keeps `b`.
pub fn usage_window_more_constraining(a: &UsageWindow, b: &UsageWindow) -> bool {
    a.used_pct
        .total_cmp(&b.used_pct)
        .then_with(|| a.resets_at.cmp(&b.resets_at))
        .is_gt()
}

/// The 5h and 7d windows of a two-window usage report.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FiledUsageWindows {
    pub five_hour: Option<UsageWindow>,
    pub seven_day: Option<UsageWindow>,
    /// When both windows map to one slot: that slot and the window dropped
    /// from it (the less constraining one).
    pub dropped: Option<(BucketKind, UsageWindow)>,
}

/// Files the `primary` and `secondary` windows of a usage report into the 5h
/// and 7d slots by length, not by position: upstream can report the weekly
/// window as `primary`.
///
/// - Placeholders ([`UsageWindow::is_placeholder`]) are skipped.
/// - Each window is classified by [`classify_usage_window`]. An unclassified
///   window takes the slot a classified one leaves free; position
///   (`primary` = 5h, `secondary` = 7d) decides only when neither is
///   classified.
/// - When both windows classify into one slot, the more constraining one
///   ([`usage_window_more_constraining`]) is kept whole and the other is
///   reported in [`FiledUsageWindows::dropped`].
pub fn file_usage_windows(
    primary: Option<UsageWindow>,
    secondary: Option<UsageWindow>,
) -> FiledUsageWindows {
    let primary = primary.filter(|w| !w.is_placeholder());
    let secondary = secondary.filter(|w| !w.is_placeholder());
    let other = |k: BucketKind| match k {
        BucketKind::FiveHour => BucketKind::SevenDay,
        _ => BucketKind::FiveHour,
    };
    let (pk, sk) = match (
        primary.as_ref().and_then(UsageWindow::kind),
        secondary.as_ref().and_then(UsageWindow::kind),
    ) {
        (Some(p), Some(s)) => (p, s),
        (Some(p), None) => (p, other(p)),
        (None, Some(s)) => (other(s), s),
        (None, None) => (BucketKind::FiveHour, BucketKind::SevenDay),
    };
    let mut out = FiledUsageWindows::default();
    for (kind, w) in [(pk, primary), (sk, secondary)] {
        let Some(w) = w else { continue };
        let slot = match kind {
            BucketKind::FiveHour => &mut out.five_hour,
            _ => &mut out.seven_day,
        };
        match slot {
            None => *slot = Some(w),
            Some(held) => {
                let dropped = if usage_window_more_constraining(&w, held) {
                    std::mem::replace(held, w)
                } else {
                    w
                };
                out.dropped = Some((kind, dropped));
            }
        }
    }
    out
}

/// `kind` or `kind:scope` (e.g. `scoped_weekly:fable`, `family_five_hour:gemini`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BucketKey {
    pub kind: BucketKind,
    pub scope: Option<String>,
}

impl BucketKey {
    pub fn new(kind: BucketKind) -> Self {
        Self { kind, scope: None }
    }
    pub fn scoped(kind: BucketKind, scope: impl Into<String>) -> Self {
        Self {
            kind,
            scope: Some(scope.into()),
        }
    }

    /// Whether `other` names the same window: a scope counts in any casing.
    pub fn same_window(&self, other: &Self) -> bool {
        let scope = |k: &Self| k.scope.as_deref().map(str::to_ascii_lowercase);
        self.kind == other.kind && scope(self) == scope(other)
    }
}

impl fmt::Display for BucketKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.scope {
            Some(s) => write!(f, "{}:{}", self.kind.as_str(), s),
            None => f.write_str(self.kind.as_str()),
        }
    }
}

impl FromStr for BucketKey {
    type Err = CoreError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (k, scope) = match s.split_once(':') {
            Some((k, sc)) => (k, Some(sc.to_string())),
            None => (s, None),
        };
        let kind = match k {
            "five_hour" => BucketKind::FiveHour,
            "seven_day" => BucketKind::SevenDay,
            "scoped_weekly" => BucketKind::ScopedWeekly,
            "family_five_hour" => BucketKind::FamilyFiveHour,
            "family_seven_day" => BucketKind::FamilySevenDay,
            "spend_cap" => BucketKind::SpendCap,
            other => return Err(CoreError::Invalid(format!("unknown bucket kind `{other}`"))),
        };
        Ok(Self { kind, scope })
    }
}

impl Serialize for BucketKey {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for BucketKey {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// One live quota window on an account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaBucket {
    pub key: BucketKey,
    /// 0..=100.
    pub used_pct: f64,
    pub resets_at: Option<DateTime<Utc>>,
    /// For scoped weekly buckets: share of the all-model weekly allowance (0..1).
    #[serde(default)]
    pub allowance_of_weekly: Option<f64>,
    /// Scoped bucket that does not also draw down the all-model weekly bucket.
    #[serde(default)]
    pub independent: bool,
    #[serde(default = "default_true")]
    pub eligible: bool,
    #[serde(default)]
    pub ineligible_reason: Option<String>,
    /// An estimate, never a measurement: a display-only window the planner
    /// derives for a plan that reports no quota
    /// ([`crate::team_estimate`]). It never enters the live quota graph,
    /// and nothing that learns from quota readings reads it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub estimated: bool,
    /// `resets_at` is the router's own guess, not the provider's: a refusal
    /// named no reset, so the window was marked spent until the router tries
    /// again ([`QuotaGraph::mark_model_exhausted`],
    /// [`QuotaGraph::mark_scoped_weekly_exhausted`]). True exactly while
    /// `resets_at` holds the guess: whatever writes a provider's reset there
    /// clears it. Live state only, never serialized or stored.
    #[serde(skip)]
    pub reset_guessed: bool,
    /// When the window was read, for one loaded from storage
    /// ([`crate::Database::load_buckets`]: a restart, or a poll that kept a
    /// stored window it could not read). `None` once this process has read
    /// the window itself, as of the account's [`AccountQuota::updated_at`]:
    /// whatever writes a new reading here clears it
    /// ([`Self::mark_read`]). The rest of the account may be newer, so an old
    /// number is judged by this time alone. Live state only, never
    /// serialized.
    #[serde(skip)]
    pub stored_at: Option<DateTime<Utc>>,
    /// When the request that read the window was sent, for one this process
    /// read itself (`None`: unknown, or see [`Self::stored_at`]). The number
    /// is at least this old, however late the answer was applied. Only the
    /// hold after a banked reset reads it ([`AccountQuota::read_after`]).
    /// Live state only, never serialized.
    #[serde(skip)]
    pub requested_at: Option<DateTime<Utc>>,
}

fn default_true() -> bool {
    true
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl QuotaBucket {
    pub fn new(key: BucketKey, used_pct: f64, resets_at: Option<DateTime<Utc>>) -> Self {
        Self {
            key,
            used_pct,
            resets_at,
            allowance_of_weekly: None,
            independent: false,
            eligible: true,
            ineligible_reason: None,
            estimated: false,
            reset_guessed: false,
            stored_at: None,
            requested_at: None,
        }
    }

    /// This process just read the window, by a request sent at `sent_at`.
    pub fn mark_read(&mut self, sent_at: DateTime<Utc>) {
        self.stored_at = None;
        self.requested_at = Some(sent_at);
    }

    /// When the request that read the window was sent, here or by the process
    /// that stored it (`None`: unknown).
    pub fn read_at(&self) -> Option<DateTime<Utc>> {
        self.stored_at.or(self.requested_at)
    }

    /// Mark the window spent after a refusal at `now`, of a request sent at
    /// `sent_at`, that named the reset `named`, if any. A future reset
    /// already here is only ever moved later; with neither, `guess` (the
    /// router's own) stands in and is flagged [`Self::reset_guessed`]. Past
    /// timestamps are ignored.
    fn mark_spent(
        &mut self,
        now: DateTime<Utc>,
        sent_at: DateTime<Utc>,
        named: Option<DateTime<Utc>>,
        guess: Option<DateTime<Utc>>,
    ) {
        let future = |t: Option<DateTime<Utc>>| t.filter(|r| *r > now);
        self.used_pct = 100.0;
        self.mark_read(sent_at.min(now));
        (self.resets_at, self.reset_guessed) = match (future(self.resets_at), future(named)) {
            (Some(known), Some(named)) if known > named => (Some(known), self.reset_guessed),
            (_, Some(named)) => (Some(named), false),
            (Some(known), None) => (Some(known), self.reset_guessed),
            (None, None) => {
                let guess = future(guess);
                (guess, guess.is_some())
            }
        };
    }

    /// Usage as of `now`: a window whose reset has passed counts as fresh.
    pub fn used_at(&self, now: DateTime<Utc>) -> f64 {
        match self.resets_at {
            Some(r) if r <= now => 0.0,
            _ => self.used_pct.clamp(0.0, 100.0),
        }
    }

    pub fn remaining_at(&self, now: DateTime<Utc>) -> f64 {
        100.0 - self.used_at(now)
    }

    pub fn exhausted_at(&self, now: DateTime<Utc>) -> bool {
        self.used_at(now) >= 100.0
    }
}

/// Everything known about one account's quota.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountQuota {
    pub account_id: String,
    pub provider: SubscriptionProvider,
    pub buckets: Vec<QuotaBucket>,
    #[serde(default)]
    pub validation_required: bool,
    #[serde(default)]
    pub needs_signin: bool,
    pub updated_at: DateTime<Utc>,
    /// The router has no reading of this account at all, not even a stored
    /// one: it was restored for its sign-in or verification flag alone
    /// ([`Self::restored`]), and `updated_at` says nothing. Cleared by
    /// [`Self::mark_polled`]. Live state only, never serialized.
    #[serde(skip)]
    pub never_polled: bool,
    /// When the newest poll applied here was sent ([`Self::take_poll`]), or
    /// the newest one storage knew. Live state only, never serialized.
    #[serde(skip)]
    pub polled_from: Option<DateTime<Utc>>,
}

/// Whether a reading sent for at `known` is newer than one sent for at
/// `sent_at`. A time later than `now` (the clock was set back since) or
/// unknown counts as old: it must never keep new readings out.
pub(crate) fn newer_reading(
    known: Option<DateTime<Utc>>,
    sent_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> bool {
    known.is_some_and(|t| t > sent_at && t <= now)
}

impl AccountQuota {
    pub fn new(
        account_id: impl Into<String>,
        provider: SubscriptionProvider,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            account_id: account_id.into(),
            provider,
            buckets: Vec::new(),
            validation_required: false,
            needs_signin: false,
            updated_at: now,
            never_polled: false,
            polled_from: None,
        }
    }

    /// The quota a new process starts from: `buckets` as an earlier one
    /// stored them ([`QuotaBucket::stored_at`]), as of the latest time one of
    /// them was read, never later than `now`. Without a stored reading the
    /// account counts as never polled.
    pub fn restored(
        account_id: impl Into<String>,
        provider: SubscriptionProvider,
        mut buckets: Vec<QuotaBucket>,
        now: DateTime<Utc>,
    ) -> Self {
        for b in &mut buckets {
            b.stored_at = b.stored_at.map(|t| t.min(now));
        }
        let read_at = buckets
            .iter()
            .filter_map(|b| b.stored_at)
            .max()
            .filter(|t| *t > DateTime::UNIX_EPOCH);
        Self {
            buckets,
            never_polled: read_at.is_none(),
            polled_from: read_at,
            ..Self::new(account_id, provider, read_at.unwrap_or(now))
        }
    }

    /// The account was heard from at `now`: a poll answered, or a response
    /// or refusal told a window.
    pub fn mark_polled(&mut self, now: DateTime<Utc>) {
        self.updated_at = now;
        self.never_polled = false;
    }

    /// When the account was last heard from (`None`: never).
    pub fn polled_at(&self) -> Option<DateTime<Utc>> {
        (!self.never_polled).then_some(self.updated_at)
    }

    /// Whether the account's quota was read after `t`: it has at least one
    /// window, and every window it has was asked for after `t`
    /// ([`QuotaBucket::requested_at`], or [`QuotaBucket::stored_at`] for one
    /// loaded from storage). When the answer was applied says nothing, and
    /// neither does anything else heard about the account (a sign-in flag, a
    /// response that names no window or only some). A window whose time is
    /// unknown was not read after `t`.
    pub fn read_after(&self, t: DateTime<Utc>) -> bool {
        !self.buckets.is_empty()
            && self
                .buckets
                .iter()
                .all(|b| b.read_at().is_some_and(|at| at > t))
    }

    /// Whether what a request sent at `sent_at` says about window `key` is
    /// out of date by `now`: the window was read by a request sent later, or
    /// a poll sent later no longer reported it.
    pub fn knows_newer(&self, key: &BucketKey, sent_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        let known = match self.buckets.iter().find(|b| b.key.same_window(key)) {
            Some(b) => b.read_at(),
            None => self.polled_from,
        };
        newer_reading(known, sent_at, now)
    }

    /// Take in the `windows` of a poll sent at `sent_at` that answered by
    /// `now`. They replace the account's, but never a window read by a
    /// request sent later. A poll older than the newest one applied only
    /// updates windows still here: it neither adds nor drops any. A window
    /// the poll kept from storage counts from its own time. Returns whether
    /// no newer poll was applied before.
    pub fn take_poll(
        &mut self,
        windows: Vec<QuotaBucket>,
        sent_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> bool {
        let newest = !newer_reading(self.polled_from, sent_at, now);
        let mut next = Vec::with_capacity(windows.len());
        for mut w in windows {
            if w.stored_at.is_none() {
                w.mark_read(sent_at);
            }
            let read_at = w.read_at().map_or(sent_at, |t| t.min(sent_at));
            match self.buckets.iter().position(|b| b.key.same_window(&w.key)) {
                Some(i) => {
                    let here = self.buckets.remove(i);
                    let keep = newer_reading(here.read_at(), read_at, now);
                    next.push(if keep { here } else { w });
                }
                None if newest => next.push(w),
                None => {}
            }
        }
        self.buckets
            .retain(|b| !newest || newer_reading(b.read_at(), sent_at, now));
        next.append(&mut self.buckets);
        self.buckets = next;
        if newest {
            self.polled_from = Some(sent_at);
        }
        newest
    }

    /// Whether a refusal of a request sent at `sent_at` is out of date by
    /// `now`: every window it may be about was read by a request sent later,
    /// and shows room (below [`SCOPED_FALLBACK_GENERAL_FULL_PCT`]). `refused`:
    /// the general windows it names; empty when it names none, which means
    /// all of them.
    pub fn shows_room_since(
        &self,
        refused: &[BucketKind],
        sent_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> bool {
        let kinds = if refused.is_empty() {
            GENERAL_WINDOWS
        } else {
            refused
        };
        let mut windows = self
            .buckets
            .iter()
            .filter(|b| kinds.contains(&b.key.kind))
            .peekable();
        windows.peek().is_some()
            && windows.all(|b| {
                newer_reading(b.read_at(), sent_at, now)
                    && b.eligible
                    && b.used_at(now) < SCOPED_FALLBACK_GENERAL_FULL_PCT
            })
    }

    pub fn bucket(&self, key: &BucketKey) -> Option<&QuotaBucket> {
        self.buckets.iter().find(|b| &b.key == key)
    }

    pub fn bucket_mut(&mut self, key: &BucketKey) -> Option<&mut QuotaBucket> {
        self.buckets.iter_mut().find(|b| &b.key == key)
    }

    pub fn upsert_bucket(&mut self, bucket: QuotaBucket) {
        match self.bucket_mut(&bucket.key) {
            Some(b) => *b = bucket,
            None => self.buckets.push(bucket),
        }
    }

    /// Resolve which buckets serving `model` on this account draws from.
    pub fn buckets_for(&self, model: &str) -> Vec<BucketKey> {
        resolve_buckets(self.provider, model, &self.buckets)
    }

    /// The Antigravity quota family `model` would draw from when this
    /// account has been polled yet provably has no quota for it
    /// ([`antigravity_family_missing`]): a Google Workspace plan reporting
    /// only a weekly `gemini` window has no `claude_gpt` quota, so it cannot
    /// serve Claude or GPT models without paying per use. `None` for other
    /// providers, for unpolled accounts (no family window yet), for models of
    /// no known family, for models the account meters, and for Gemini models
    /// on an account that reports no Gemini window at all (a quota summary
    /// that hid the Gemini group says nothing about it).
    pub fn missing_family(&self, model: &str) -> Option<String> {
        if self.provider != SubscriptionProvider::Antigravity || !self.buckets_for(model).is_empty()
        {
            return None;
        }
        let raw = antigravity_family(model);
        if raw == ModelFamily::Other.as_str()
            || !antigravity_family_missing(self.reported_families(), &raw)
        {
            return None;
        }
        Some(antigravity_resolved_family(model, &self.buckets))
    }

    /// The Antigravity families this account reports a window for.
    pub fn reported_families(&self) -> impl Iterator<Item = &str> + Clone {
        self.buckets
            .iter()
            .filter(|b| b.key.kind.is_family())
            .filter_map(|b| b.key.scope.as_deref())
    }

    /// Eligibility of this account for `model` at `now`.
    pub fn eligibility(&self, model: &str, now: DateTime<Utc>) -> Eligibility {
        let keys = self.buckets_for(model);
        let mut e = Eligibility {
            eligible: true,
            reason: None,
            remaining_pct: 100.0,
            five_hour_reset: None,
            seven_day_reset: None,
            family_reset: None,
            exhausted_short_window_only: false,
            short_window_remaining_pct: None,
            eligible_again_at: None,
            buckets: keys.clone(),
        };
        if self.needs_signin {
            e.eligible = false;
            e.reason = Some(NEEDS_SIGNIN.to_string());
        } else if self.validation_required {
            e.eligible = false;
            e.reason = Some(VALIDATION_REQUIRED.to_string());
        }
        let mut short_exhausted = false;
        let mut long_exhausted = false;
        // When every exhausted bucket is fresh again (the latest of their
        // resets), and whether that time is unknown (an exhausted bucket with
        // no reset ahead) or never comes (a cause no clock lifts).
        let mut again: Option<DateTime<Utc>> = None;
        let mut again_unknown = false;
        let mut never = self.needs_signin || self.validation_required;
        for key in &keys {
            let Some(b) = self.bucket(key) else { continue };
            never |= !b.eligible;
            if !b.eligible && e.eligible {
                e.eligible = false;
                e.reason = Some(
                    b.ineligible_reason
                        .clone()
                        .unwrap_or_else(|| format!("INELIGIBLE:{key}")),
                );
            }
            e.remaining_pct = e.remaining_pct.min(b.remaining_at(now));
            // Only a live short window counts: one whose reset has passed is
            // fresh again, and weekly windows never say anything about 5h
            // headroom.
            if key.kind.is_short_window() && b.resets_at.is_none_or(|r| r > now) {
                let r = b.remaining_at(now);
                e.short_window_remaining_pct =
                    Some(e.short_window_remaining_pct.map_or(r, |cur| cur.min(r)));
            }
            if b.exhausted_at(now) {
                if key.kind.is_short_window() {
                    short_exhausted = true;
                } else {
                    long_exhausted = true;
                }
                match b.resets_at.filter(|r| *r > now) {
                    Some(r) => again = Some(again.map_or(r, |a| a.max(r))),
                    None => again_unknown = true,
                }
                if e.eligible {
                    e.eligible = false;
                    e.reason = Some(format!("EXHAUSTED:{key}"));
                }
            }
            let reset = b.resets_at.filter(|r| *r > now);
            match key.kind {
                BucketKind::FiveHour => e.five_hour_reset = min_opt(e.five_hour_reset, reset),
                BucketKind::SevenDay => e.seven_day_reset = min_opt(e.seven_day_reset, reset),
                BucketKind::FamilyFiveHour
                | BucketKind::FamilySevenDay
                | BucketKind::ScopedWeekly => e.family_reset = min_opt(e.family_reset, reset),
                BucketKind::SpendCap => {}
            }
        }
        e.exhausted_short_window_only = short_exhausted && !long_exhausted;
        // No window serves the model on an account that reports others: it
        // has no quota for it at all (see `missing_family`).
        let missing = if keys.is_empty() {
            self.missing_family(model)
        } else {
            None
        };
        if let Some(fam) = missing {
            never = true;
            e.remaining_pct = 0.0;
            if e.eligible {
                e.eligible = false;
                e.reason = Some(format!("INELIGIBLE:{fam}"));
            }
        }
        if !e.eligible && !never && !again_unknown {
            e.eligible_again_at = again;
        }
        e
    }
}

fn min_opt(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

/// Result of an eligibility check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Eligibility {
    pub eligible: bool,
    pub reason: Option<String>,
    /// Minimum remaining percentage across the buckets the model draws from.
    pub remaining_pct: f64,
    pub five_hour_reset: Option<DateTime<Utc>>,
    pub seven_day_reset: Option<DateTime<Utc>>,
    pub family_reset: Option<DateTime<Utc>>,
    /// Only a 5h window is exhausted (weekly capacity remains).
    pub exhausted_short_window_only: bool,
    /// Minimum remaining percentage across the live (not yet reset) short
    /// windows (`five_hour`, `family_five_hour`) the model draws from;
    /// `None` when it draws from none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_window_remaining_pct: Option<f64>,
    /// When an account out only on exhausted quota can serve the model
    /// again: the latest reset among the buckets exhausted at `now`. `None`
    /// while it is eligible, when an exhausted bucket has no reset ahead
    /// (unknown), or when something no reset lifts keeps it out too
    /// (sign-in, validation, an ineligible bucket or a missing family).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eligible_again_at: Option<DateTime<Utc>>,
    pub buckets: Vec<BucketKey>,
}

/// Whether a polled Antigravity account whose windows name the families
/// `reported` provably has no quota for `family`. The one rule the router,
/// the grant broker, the capacity snapshot and the forecast share:
///
/// - nothing is missing on an account that reports no family yet (unpolled);
/// - a reported family is never missing, and flagship Gemini
///   (`gemini_argon`) draws on a reported `gemini` window;
/// - a Gemini family (`gemini`, `gemini_argon`) is never missing on an
///   account that reports no Gemini window at all: Google hides the Gemini
///   group from some quota summaries, which proves nothing about it;
/// - any other family the account does not report is missing (a Workspace
///   plan with only a `gemini` window has no `claude_gpt` quota).
pub fn antigravity_family_missing<'a>(
    reported: impl IntoIterator<Item = &'a str>,
    family: &str,
) -> bool {
    // A model of no known family is never judged by family windows.
    if family.eq_ignore_ascii_case(ModelFamily::Other.as_str()) {
        return false;
    }
    let is_gemini = |f: &str| {
        f.eq_ignore_ascii_case(ANTIGRAVITY_GEMINI)
            || f.eq_ignore_ascii_case(ANTIGRAVITY_GEMINI_ARGON)
    };
    let mut any = false;
    let mut gemini_seen = false;
    for r in reported {
        any = true;
        gemini_seen |= is_gemini(r);
        if r.eq_ignore_ascii_case(family)
            || (family.eq_ignore_ascii_case(ANTIGRAVITY_GEMINI_ARGON)
                && r.eq_ignore_ascii_case(ANTIGRAVITY_GEMINI))
        {
            return false;
        }
    }
    any && (gemini_seen || !is_gemini(family))
}

/// The Antigravity quota family serving `model` draws from on an account
/// reporting `available`: [`antigravity_family`], except that Google currently
/// meters every Gemini model in one `gemini` group, so an account that reports
/// no `gemini_argon` window draws flagship Gemini models from `gemini` instead.
pub fn antigravity_resolved_family(model: &str, available: &[QuotaBucket]) -> String {
    let fam = antigravity_family(model);
    if fam == ANTIGRAVITY_GEMINI_ARGON
        && !available.iter().any(|b| {
            b.key.kind.is_family() && b.key.scope.as_deref() == Some(ANTIGRAVITY_GEMINI_ARGON)
        })
    {
        return ANTIGRAVITY_GEMINI.to_string();
    }
    fam
}

/// `(provider, model, available buckets) -> buckets drawn`.
pub fn resolve_buckets(
    provider: SubscriptionProvider,
    model: &str,
    available: &[QuotaBucket],
) -> Vec<BucketKey> {
    let has = |k: &BucketKey| available.iter().any(|b| &b.key == k);
    let mut out = Vec::new();
    let mut push = |k: BucketKey| {
        if has(&k) && !out.contains(&k) {
            out.push(k);
        }
    };
    match provider {
        SubscriptionProvider::Antigravity => {
            let fam = antigravity_resolved_family(model, available);
            push(BucketKey::scoped(BucketKind::FamilyFiveHour, fam.clone()));
            push(BucketKey::scoped(BucketKind::FamilySevenDay, fam));
        }
        _ => {
            push(BucketKey::new(BucketKind::FiveHour));
            push(BucketKey::new(BucketKind::SevenDay));
            push(BucketKey::new(BucketKind::SpendCap));
        }
    }
    // Scoped weekly allowances (e.g. a per-model weekly share) match by token.
    for b in available {
        if b.key.kind == BucketKind::ScopedWeekly
            && let Some(scope) = &b.key.scope
            && scoped_weekly_matches_model(scope, model)
        {
            push(b.key.clone());
        }
    }
    out
}

/// Codenames some scoped weekly windows go by, with the model family each
/// one caps (`seven_day_omelette` is the Opus weekly limit). The portal keeps
/// its own copy for display names (`SCOPE_NAMES` and `SCOPE_CODENAMES` in
/// `web/src/lib/format.ts`): change both together.
const SCOPED_WEEKLY_CODENAMES: &[(&str, &str)] = &[("omelette", "opus")];

/// Vendor words that name no model family on their own.
const VENDOR_TOKENS: &[&str] = &["claude", "anthropic"];

/// `seven_day_*` suffixes that name a window other than a model allowance
/// (`cowork` caps a product surface, not a model family). Shared by the
/// Anthropic usage poller and the proxy's rejection-claim parser.
pub const NON_MODEL_SCOPE_SUFFIXES: &[&str] = &["oauth_apps", "overage_included", "cowork"];

/// Whether `scope` is one of [`NON_MODEL_SCOPE_SUFFIXES`], in any casing.
pub fn is_non_model_scope_suffix(scope: &str) -> bool {
    NON_MODEL_SCOPE_SUFFIXES
        .iter()
        .any(|n| n.eq_ignore_ascii_case(scope))
}

/// The model family a codenamed scope caps (`omelette` -> `opus`), matched
/// case-insensitively against each of the scope's tokens.
pub fn scoped_weekly_codename_family(scope: &str) -> Option<&'static str> {
    scope_tokens(scope).iter().find_map(|t| codename_family(t))
}

fn codename_family(token: &str) -> Option<&'static str> {
    SCOPED_WEEKLY_CODENAMES
        .iter()
        .find(|(code, _)| *code == token)
        .map(|(_, fam)| *fam)
}

/// Lowercase ASCII alphanumeric tokens of `s`, split on every other character
/// and on letter/digit boundaries (`claude_fable_5.2` and `claude-fable-5-2`
/// both give `claude fable 5 2`; `opus4` gives `opus 4`).
fn scope_tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    for_each_scope_token(s, |token, _, _| out.push(token));
    out
}

/// Calls `f(token, start, end)` for each token of `s` (see `scope_tokens`),
/// in order, with the `start..end` byte range it was read from.
fn for_each_scope_token(s: &str, mut f: impl FnMut(String, usize, usize)) {
    let mut cur = String::new();
    let mut start = 0;
    let mut cur_digit = false;
    for (i, c) in s.char_indices() {
        if !c.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                f(std::mem::take(&mut cur), start, i);
            }
            continue;
        }
        let digit = c.is_ascii_digit();
        if !cur.is_empty() && digit != cur_digit {
            f(std::mem::take(&mut cur), start, i);
        }
        if cur.is_empty() {
            start = i;
        }
        cur_digit = digit;
        cur.push(c.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        f(cur, start, s.len());
    }
}

/// One token of `scope_tokens`, with the byte range it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SpannedToken {
    token: String,
    start: usize,
    end: usize,
}

impl SpannedToken {
    /// Tokens are all letters or all digits (see `scope_tokens`).
    fn is_digits(&self) -> bool {
        self.token
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_digit)
    }
}

/// `scope_tokens` of `s`, each with its `start..end` byte range in `s`.
fn scope_tokens_with_spans(s: &str) -> Vec<SpannedToken> {
    let mut out = Vec::new();
    for_each_scope_token(s, |token, start, end| {
        out.push(SpannedToken { token, start, end })
    });
    out
}

/// The model id inside `model`: its last non-empty `/`-delimited segment
/// (dropping provider prefixes, ARNs and Vertex AI paths with their region
/// and account digits), cut at the first `[`, `@` or `:` modifier (`[1m]`,
/// `@20261201`, `:thinking`, `:0`), without a trailing Bedrock/Vertex
/// revision (`-v1`, `_v2`) when a model name precedes it. A revision right
/// after a vendor word is the model's own version and is kept
/// (`anthropic.claude-v2:1` gives `anthropic.claude-v2`).
fn model_base(model: &str) -> &str {
    let seg = model.split('/').rev().find(|s| !s.is_empty()).unwrap_or("");
    let seg = &seg[..seg.find(['[', '@', ':']).unwrap_or(seg.len())];
    strip_revision(seg)
}

/// `seg` without a trailing `-v<N>` / `_v<N>` revision, unless only vendor
/// words come before it.
fn strip_revision(seg: &str) -> &str {
    let b = seg.as_bytes();
    let digits_start = b
        .iter()
        .rposition(|c| !c.is_ascii_digit())
        .map_or(0, |i| i + 1);
    if digits_start == b.len() || digits_start < 2 {
        return seg;
    }
    let (sep, v) = (b[digits_start - 2], b[digits_start - 1]);
    if !matches!(sep, b'-' | b'_') || !matches!(v, b'v' | b'V') {
        return seg;
    }
    // Both bytes are ASCII, so this is a char boundary.
    let prefix = &seg[..digits_start - 2];
    let named = scope_tokens(prefix)
        .iter()
        .any(|t| !VENDOR_TOKENS.contains(&t.as_str()));
    if named { prefix } else { seg }
}

/// Whether `t` is an 8-digit `YYYYMMDD` date stamp.
fn is_date_token(t: &str) -> bool {
    if t.len() != 8 || !t.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let n = |r: std::ops::Range<usize>| t[r].parse::<u32>().unwrap_or(0);
    (1900..=2999).contains(&n(0..4)) && (1..=12).contains(&n(4..6)) && (1..=31).contains(&n(6..8))
}

/// Tokens of `s` (see `scope_tokens`) with each codename read as its family
/// (`omelette` -> `opus`).
fn family_tokens(s: &str) -> Vec<String> {
    scope_tokens(s)
        .into_iter()
        .map(|t| codename_family(&t).map_or(t, str::to_string))
        .collect()
}

/// `family_tokens` of `s`, each with its byte range in `s`.
fn family_tokens_with_spans(s: &str) -> Vec<SpannedToken> {
    scope_tokens_with_spans(s)
        .into_iter()
        .map(|mut t| {
            if let Some(fam) = codename_family(&t.token) {
                t.token = fam.to_string();
            }
            t
        })
        .collect()
}

/// Whether `tok` of `src` is followed by a context-size unit (`k` or `m`,
/// any case) that ends its word, as `1` is in `1m`, `200K`, `(1M)` and
/// `1m_context`, and `5` in `1.5m`. A unit glued to more letters or digits
/// is a model or variant word, not a size (`4.6mini`, `4.6max`, `1m2`).
fn ends_context_unit(src: &str, tok: &SpannedToken) -> bool {
    let rest = src.as_bytes().get(tok.end..).unwrap_or_default();
    matches!(rest.first(), Some(b'k' | b'K' | b'm' | b'M'))
        && !rest.get(1).is_some_and(u8::is_ascii_alphanumeric)
}

/// Whether `tok` of `src` starts a context size: it ends one (see
/// `ends_context_unit`), or a decimal one (`1.5m`, `2.5M`).
fn starts_context_size(src: &str, tok: &SpannedToken) -> bool {
    if ends_context_unit(src, tok) {
        return true;
    }
    let rest = src.as_bytes().get(tok.end..).unwrap_or_default();
    let Some(frac) = rest.strip_prefix(b".") else {
        return false;
    };
    let n = frac.iter().take_while(|b| b.is_ascii_digit()).count();
    n > 0
        && matches!(frac.get(n), Some(b'k' | b'K' | b'm' | b'M'))
        && !frac.get(n + 1).is_some_and(u8::is_ascii_alphanumeric)
}

/// Whether tokens `a` and `b` of `src` are joined by exactly one version
/// delimiter, as `5` and `2` are in `5.2`, `5-2` and `5_2`. A `-` or `_`
/// never joins a version to a context size after it (see
/// `starts_context_size`), so `4.6_1m` and `4-6-1m` are version `4.6` then
/// size `1m`, not version `4.6.1`; a `.` always joins, keeping `1.5m` whole.
fn joined(src: &str, a: &SpannedToken, b: &SpannedToken) -> bool {
    match src.get(a.end..b.start) {
        Some(".") => true,
        Some("-" | "_") => !starts_context_size(src, b),
        _ => false,
    }
}

/// Whether `have[k]` and `have[k + 1]` are joined by exactly one version
/// delimiter in `src` (see `joined`).
fn version_joined(src: &str, have: &[SpannedToken], k: usize) -> bool {
    joined(src, &have[k], &have[k + 1])
}

/// Whether every version in `want` (the tokens of `want_src`) is written as
/// a version in `have` (the tokens of `src`), not pieced together from stray
/// digits.
///
/// A version in `want` is a run of its digit tokens joined by single
/// `.`/`-`/`_` delimiters in `want_src` (`5 2` in `fable_5.2`, see `joined`),
/// so separate numbers stay separate versions (`4.6` and `1` in
/// `opus_4.6_(1m)`), a context size stays apart from the version before it
/// (`4.6` and `1` in `opus_4.6_1m` and `opus-4-6-1m`), and so do digits a
/// dropped token stood between. Each must appear in `have` in
/// order, its digits joined by single `.`/`-`/`_` delimiters (`5.2`, `5-2`),
/// not continuing an earlier version (`1.5.2` is not `5.2`), and, when
/// `want` has words, right after one of them (`Fable 5.2`, `Fable v5.2`,
/// `Opus4.6`) or right before one, past any patch digits (`3.5 Sonnet`,
/// `3.5.1 Sonnet`, `1M`). A context size is an exact quantity, so it never
/// matches a longer decimal (`1m` is not `1.5M`), while a version still
/// matches its minors and patches. A `want` with no digits always passes:
/// `contains_all` alone decides it.
fn version_runs_match(
    want: &[SpannedToken],
    want_src: &str,
    have: &[SpannedToken],
    src: &str,
) -> bool {
    let words: Vec<&str> = want
        .iter()
        .filter(|t| !t.is_digits())
        .map(|t| t.token.as_str())
        .collect();
    let is_word = |k: usize| words.contains(&have[k].token.as_str());
    let mut runs: Vec<&[SpannedToken]> = Vec::new();
    let mut i = 0;
    while i < want.len() {
        if !want[i].is_digits() {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < want.len() && want[i].is_digits() && joined(want_src, &want[i - 1], &want[i]) {
            i += 1;
        }
        runs.push(&want[start..i]);
    }
    runs.iter().all(|run| {
        let is_context_run = run.last().is_some_and(|t| ends_context_unit(want_src, t));
        (0..have.len().saturating_sub(run.len() - 1)).any(|i| {
            let end = i + run.len();
            let in_order = have[i..end]
                .iter()
                .zip(run.iter())
                .all(|(h, w)| h.token == w.token);
            if !in_order || !(i..end - 1).all(|k| version_joined(src, have, k)) {
                return false;
            }
            if i > 0 && have[i - 1].is_digits() && version_joined(src, have, i - 1) {
                return false;
            }
            if is_context_run
                && end < have.len()
                && have[end].is_digits()
                && version_joined(src, have, end - 1)
            {
                return false;
            }
            if words.is_empty() {
                return true;
            }
            let after_word =
                (i > 0 && is_word(i - 1)) || (i > 1 && have[i - 1].token == "v" && is_word(i - 2));
            let mut after = end;
            while after < have.len()
                && have[after].is_digits()
                && version_joined(src, have, after - 1)
            {
                after += 1;
            }
            after_word || (after < have.len() && is_word(after))
        })
    })
}

/// The tokens a scope needs to find (see `family_tokens`), without its date
/// stamps (`YYYYMMDD`) unless it is only a date. `None` for an empty scope or
/// one naming only a vendor (`claude`), which match nothing.
fn wanted_tokens(scope: &str) -> Option<Vec<String>> {
    let mut want = family_tokens(scope);
    if want.iter().any(|t| !is_date_token(t)) {
        want.retain(|t| !is_date_token(t));
    }
    if want.iter().all(|t| VENDOR_TOKENS.contains(&t.as_str())) {
        return None;
    }
    Some(want)
}

/// Whether every token of `want` appears in `have` at least as often.
fn contains_all(mut have: Vec<String>, want: &[String]) -> bool {
    want.iter().all(|t| match have.iter().position(|h| h == t) {
        Some(i) => {
            have.swap_remove(i);
            true
        }
        None => false,
    })
}

/// `wanted_tokens` of `scope`, each with its byte range in `scope`, without
/// vendor words (`claude`). `None` as for `wanted_tokens`.
fn wanted_tokens_with_spans(scope: &str) -> Option<Vec<SpannedToken>> {
    let is_vendor = |t: &SpannedToken| VENDOR_TOKENS.contains(&t.token.as_str());
    let mut want = family_tokens_with_spans(scope);
    if want.iter().any(|t| !is_date_token(&t.token)) {
        want.retain(|t| !is_date_token(&t.token));
    }
    if want.iter().all(is_vendor) {
        return None;
    }
    want.retain(|t| !is_vendor(t));
    Some(want)
}

/// `contains_all` over spanned tokens.
fn contains_all_spanned(have: &[SpannedToken], want: &[SpannedToken]) -> bool {
    let mut have: Vec<&str> = have.iter().map(|t| t.token.as_str()).collect();
    want.iter()
        .all(|w| match have.iter().position(|h| *h == w.token) {
            Some(i) => {
                have.swap_remove(i);
                true
            }
            None => false,
        })
}

/// Whether a scoped weekly bucket's `scope` covers `model`.
///
/// Both are split into lowercase alphanumeric tokens (see `scope_tokens`), a
/// codename scope token is read as its family (`omelette` -> `opus`), and
/// date stamps (`YYYYMMDD`) are dropped from the scope. The scope matches
/// when every one of its tokens appears in the model's tokens at least as
/// often: `Fable`, `claude_fable_5.2` and `Claude Fable 5.2` all match
/// `claude-fable-5-2`, while `claude_5.5_opus` does not match
/// `claude-opus-5-1` and `fable` does not match `unaffable`. An empty scope,
/// or one naming only a vendor (`claude`), matches no model.
///
/// Both sides are first reduced to their model id (see `model_base`): only
/// the last `/` segment counts, without its `[1m]`, `@20261201`, `:thinking`
/// or `:0` modifier and without a Bedrock/Vertex `-v1` revision, so region,
/// account, modifier and revision digits never stand in for a version the
/// model does not have (`claude_opus_5.1` does not match
/// `claude-opus-5-5[1m]`, `claude_opus_4.1` does not match
/// `anthropic.claude-opus-4-20250514-v1:0`). A scope written as a model id
/// (`claude-opus-4-6[1m]`) matches that model, and a modifier-only scope
/// (`[1m]`) matches nothing.
pub fn scoped_weekly_matches_model(scope: &str, model: &str) -> bool {
    let Some(want) = wanted_tokens(model_base(scope)) else {
        return false;
    };
    contains_all(scope_tokens(model_base(model)), &want)
}

/// Whether free text (a banked grant's id or label) names the scoped weekly
/// bucket `scope`.
///
/// Tokens are compared as in [`scoped_weekly_matches_model`], and the scope
/// is reduced to its model id the same way (see `model_base`), so
/// `claude-opus-4-6[1m]` matches `Opus 4.6 reset` and a modifier-only scope
/// (`[1m]`) matches nothing. The differences: codenames are read as their
/// family on both sides (scope `omelette` matches `An Opus reset`, and scope
/// `opus` matches `omelette-reset`), vendor words are not required
/// (`claude_fable_5.2` matches `Fable 5.2 reset`), and the text is tokenized
/// whole, without `model_base`, since `:`, `@`, `[` and `/` there are
/// punctuation, not model modifiers (`Reset: Opus weekly`). Whole tokens
/// only: `fable` does not match `unaffable`, nor `omelette` match
/// `An octopus reset`.
///
/// A scope's version digits must also appear in the text as a version: in
/// order, joined by single `.`/`-`/`_` delimiters and next to one of the
/// scope's words (`Fable 5.2`, `Fable v5.2`, `3.5 Sonnet`), so stray digits
/// elsewhere in the text never complete it (`claude_fable_5.2` does not
/// match `Fable 5.1 reset (2 left)`, `Fable 2.5 reset` or `Fable 1.5.2
/// reset`, nor `claude_opus_4.6` match `Opus 4 (6 left)`).
pub fn scoped_weekly_matches_text(scope: &str, text: &str) -> bool {
    let scope = model_base(scope);
    let Some(want) = wanted_tokens_with_spans(scope) else {
        return false;
    };
    let have = family_tokens_with_spans(text);
    contains_all_spanned(&have, &want) && version_runs_match(&want, scope, &have, text)
}

/// Whether a scoped weekly lane named `lane_scope` covers a grant (or
/// demand) scoped to `target_scope`.
///
/// Both are reduced to their model id (see `model_base`), codenames are read
/// as their family on both sides and vendor words are not required, so a
/// broad lane covers any scope naming its family (`omelette` covers `opus`,
/// `claude_opus_4.6` and `anthropic/claude-opus-4-6[1m]`; `opus` covers
/// `omelette`). A versioned lane needs the same version, or a minor/patch of
/// it, written as a version (see `scoped_weekly_matches_text`):
/// `claude_fable_5.2` covers `claude-fable-5-2`, `Fable 5.2` and
/// `claude_fable_5.2.1`, but not `fable`, `claude_fable_5.1` or
/// `claude_fable_2.5`, and `claude_fable_5` covers `claude_fable_5.2`. A
/// context size is kept apart from the version before it and matched
/// exactly: `claude_opus_4.6_1m` covers `Claude Opus 4.6 1M` and
/// `claude-opus-4-6-1m`, but not `Claude Opus 4.6 1.5M`, and
/// `claude_opus_4.6.1` does not cover it. An empty, modifier-only (`[1m]`)
/// or vendor-only (`claude`) scope on either side matches nothing.
pub fn scoped_weekly_matches_scope(lane_scope: &str, target_scope: &str) -> bool {
    let target = model_base(target_scope);
    if wanted_tokens(target).is_none() {
        return false;
    }
    let lane = model_base(lane_scope);
    let Some(want) = wanted_tokens_with_spans(lane) else {
        return false;
    };
    let have = family_tokens_with_spans(target);
    contains_all_spanned(&have, &want) && version_runs_match(&want, lane, &have, target)
}

/// Thread-safe in-memory view of every account's quota.
#[derive(Debug, Default)]
pub struct QuotaGraph {
    inner: RwLock<BTreeMap<String, AccountQuota>>,
}

impl QuotaGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert(&self, q: AccountQuota) {
        self.inner.write().insert(q.account_id.clone(), q);
    }

    pub fn get(&self, account_id: &str) -> Option<AccountQuota> {
        self.inner.read().get(account_id).cloned()
    }

    /// Change the account's quota in place (a new one, as of `now`, when the
    /// graph does not know it), so nothing applied meanwhile is lost.
    pub fn update<R>(
        &self,
        account_id: &str,
        provider: SubscriptionProvider,
        now: DateTime<Utc>,
        f: impl FnOnce(&mut AccountQuota) -> R,
    ) -> R {
        let mut g = self.inner.write();
        f(g.entry(account_id.to_string())
            .or_insert_with(|| AccountQuota::new(account_id, provider, now)))
    }

    pub fn remove(&self, account_id: &str) {
        self.inner.write().remove(account_id);
    }

    pub fn snapshot(&self) -> Vec<AccountQuota> {
        self.inner.read().values().cloned().collect()
    }

    /// Apply an estimated usage delta to the buckets a model draws from.
    pub fn apply_delta(&self, account_id: &str, model: &str, delta_pct: f64) {
        let mut g = self.inner.write();
        if let Some(q) = g.get_mut(account_id) {
            for key in q.buckets_for(model) {
                if let Some(b) = q.bucket_mut(&key) {
                    b.used_pct = (b.used_pct + delta_pct).clamp(0.0, 100.0);
                }
            }
        }
    }

    /// Mark a bucket exhausted until `resets_at` (e.g. from a provider 429).
    /// When that was asked for is not known here, so it never counts as a
    /// reading after a banked reset.
    pub fn mark_exhausted(
        &self,
        account_id: &str,
        key: &BucketKey,
        resets_at: Option<DateTime<Utc>>,
    ) {
        let mut g = self.inner.write();
        if let Some(q) = g.get_mut(account_id) {
            match q.bucket_mut(key) {
                Some(b) => {
                    b.used_pct = 100.0;
                    b.stored_at = None;
                    b.requested_at = None;
                    if resets_at.is_some() {
                        b.resets_at = resets_at;
                        b.reset_guessed = false;
                    }
                }
                None => q
                    .buckets
                    .push(QuotaBucket::new(key.clone(), 100.0, resets_at)),
            }
        }
    }

    /// Mark the window serving `model` on `account_id` exhausted right away
    /// (e.g. on a hard quota rejection), ahead of the next poll.
    ///
    /// A reset (`resets_at`, else `fallback_until`) more than 6h out picks the
    /// weekly window, otherwise the 5h one, falling back to the other window
    /// and then to any bucket the model draws from. A future reset already on
    /// the bucket is never moved earlier: `resets_at` may only extend it, and
    /// without a future reset the bucket takes `resets_at`, else
    /// `fallback_until`. `resets_at` is a reset the provider named;
    /// `fallback_until` is the router's own guess and is flagged as one
    /// ([`QuotaBucket::reset_guessed`]). Past timestamps are ignored. Accounts
    /// the graph has not polled (or with no bucket for `model`) are left alone.
    pub fn mark_model_exhausted(
        &self,
        account_id: &str,
        model: &str,
        now: DateTime<Utc>,
        resets_at: Option<DateTime<Utc>>,
        fallback_until: Option<DateTime<Utc>>,
    ) -> Option<BucketKey> {
        let resets_at = resets_at.filter(|r| *r > now);
        let fallback_until = fallback_until.filter(|r| *r > now);
        let mut g = self.inner.write();
        let q = g.get_mut(account_id)?;
        let keys = q.buckets_for(model);
        let wants_weekly = resets_at
            .or(fallback_until)
            .is_some_and(|r| r - now > Duration::hours(6));
        let primary = |k: &BucketKey, weekly: bool| {
            if weekly {
                matches!(k.kind, BucketKind::SevenDay | BucketKind::FamilySevenDay)
            } else {
                matches!(k.kind, BucketKind::FiveHour | BucketKind::FamilyFiveHour)
            }
        };
        let chosen = keys
            .iter()
            .find(|k| primary(k, wants_weekly))
            .or_else(|| keys.iter().find(|k| primary(k, !wants_weekly)))
            .or_else(|| keys.first())?
            .clone();
        q.bucket_mut(&chosen)?
            .mark_spent(now, now, resets_at, fallback_until);
        q.mark_polled(now);
        Some(chosen)
    }

    pub fn set_flags(
        &self,
        account_id: &str,
        needs_signin: Option<bool>,
        validation_required: Option<bool>,
    ) {
        let mut g = self.inner.write();
        if let Some(q) = g.get_mut(account_id) {
            if let Some(v) = needs_signin {
                q.needs_signin = v;
            }
            if let Some(v) = validation_required {
                q.validation_required = v;
            }
        }
    }

    /// The scope of a scoped weekly bucket `model` draws on at `account_id`,
    /// when the account's general windows (`five_hour`, `seven_day`) are each
    /// below `general_full_pct` as of `now`. A general window at or above it
    /// (or an account the graph does not know) gives `None`: a quota
    /// rejection then may be account-wide.
    pub fn scoped_weekly_for_model(
        &self,
        account_id: &str,
        model: &str,
        now: DateTime<Utc>,
        general_full_pct: f64,
    ) -> Option<String> {
        let g = self.inner.read();
        let q = g.get(account_id)?;
        if !general_windows_below(q, now, general_full_pct) {
            return None;
        }
        q.buckets_for(model)
            .into_iter()
            .filter(|k| k.kind == BucketKind::ScopedWeekly)
            .find_map(|k| k.scope)
    }

    /// The account's only scoped weekly bucket's scope, when the account's
    /// general windows are each below `general_full_pct` as of `now` and it
    /// has exactly one scoped weekly bucket.
    pub fn sole_scoped_weekly(
        &self,
        account_id: &str,
        now: DateTime<Utc>,
        general_full_pct: f64,
    ) -> Option<String> {
        let g = self.inner.read();
        let q = g.get(account_id)?;
        if !general_windows_below(q, now, general_full_pct) {
            return None;
        }
        let mut scoped = q
            .buckets
            .iter()
            .filter(|b| b.key.kind == BucketKind::ScopedWeekly)
            .filter_map(|b| b.key.scope.clone());
        match (scoped.next(), scoped.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        }
    }

    /// Mark the `scope` scoped weekly bucket of `account_id` exhausted (the
    /// account is added when the graph does not know it), leaving every other
    /// bucket alone. The scope is matched case-insensitively, so `fable`
    /// updates an existing `Fable` bucket instead of adding a second one.
    ///
    /// A known future reset is kept unless `named_reset` is later; with
    /// neither, the scope is retried in an hour, a guess flagged as one
    /// ([`QuotaBucket::reset_guessed`]). Past timestamps are ignored.
    pub fn mark_scoped_weekly_exhausted(
        &self,
        account_id: &str,
        provider: SubscriptionProvider,
        scope: &str,
        now: DateTime<Utc>,
        named_reset: Option<DateTime<Utc>>,
    ) {
        self.mark_scoped_weekly_refused(account_id, provider, scope, now, now, named_reset);
    }

    /// [`Self::mark_scoped_weekly_exhausted`] for a refusal seen at `now` of
    /// a request sent at `sent_at`. The bucket stays as it is when a request
    /// sent later read it ([`AccountQuota::knows_newer`]).
    pub fn mark_scoped_weekly_refused(
        &self,
        account_id: &str,
        provider: SubscriptionProvider,
        scope: &str,
        now: DateTime<Utc>,
        sent_at: DateTime<Utc>,
        named_reset: Option<DateTime<Utc>>,
    ) {
        let mut g = self.inner.write();
        let q = g
            .entry(account_id.to_string())
            .or_insert_with(|| AccountQuota::new(account_id, provider, now));
        q.mark_polled(now);
        let k = BucketKey::scoped(BucketKind::ScopedWeekly, scope.to_string());
        if q.knows_newer(&k, sent_at, now) {
            return;
        }
        // An existing bucket for the scope in any casing is updated in place.
        let existing = q.buckets.iter().position(|b| b.key.same_window(&k));
        let i = existing.unwrap_or_else(|| {
            q.buckets.push(QuotaBucket::new(k, 0.0, None));
            q.buckets.len() - 1
        });
        q.buckets[i].mark_spent(now, sent_at, named_reset, Some(now + Duration::hours(1)));
    }
}

/// Whether every general window (`five_hour`, `seven_day`) on `q` is below
/// `full_pct` as of `now` (a window whose reset has passed counts as fresh).
fn general_windows_below(q: &AccountQuota, now: DateTime<Utc>, full_pct: f64) -> bool {
    q.buckets
        .iter()
        .filter(|b| matches!(b.key.kind, BucketKind::FiveHour | BucketKind::SevenDay))
        .all(|b| b.used_at(now) < full_pct)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    /// Each window restored from storage stays an old reading until that
    /// window itself is read again, whatever else touches the account.
    #[test]
    fn a_restored_window_is_old_until_it_is_read_again() {
        let t = now();
        let mins = |m: i64| t + Duration::minutes(m);
        let cc = SubscriptionProvider::ClaudeCode;
        let stored = |key: BucketKey, at| {
            let mut b = QuotaBucket::new(key, 40.0, Some(mins(120)));
            b.stored_at = Some(at);
            b
        };
        let five = BucketKey::new(BucketKind::FiveHour);
        let fable = BucketKey::scoped(BucketKind::ScopedWeekly, "fable");
        let q = AccountQuota::restored(
            "a",
            cc,
            vec![
                stored(five.clone(), mins(-9)),
                stored(fable.clone(), mins(-5)),
            ],
            t,
        );
        assert_eq!(q.polled_at(), Some(mins(-5)));
        assert!(q.read_after(mins(-10)));
        assert!(!q.read_after(mins(-9)) && !q.read_after(mins(-5)));

        let g = QuotaGraph::new();
        g.upsert(q);
        let old = |key: &BucketKey| {
            let q = g.get("a").unwrap();
            q.bucket(key).unwrap().stored_at.is_some()
        };
        g.set_flags("a", Some(true), None);
        assert!(old(&five) && old(&fable));
        g.mark_scoped_weekly_exhausted("a", cc, "fable", t, None);
        assert!(old(&five) && !old(&fable));
        assert!(!g.get("a").unwrap().read_after(mins(-9)));
        g.mark_model_exhausted("a", "claude-opus-5-5", t, Some(mins(60)), None);
        assert!(!old(&five));
        assert!(g.get("a").unwrap().read_after(mins(-1)));

        // A time ahead of the clock counts as now, an unreadable one as none.
        let ahead = AccountQuota::restored("a", cc, vec![stored(five.clone(), mins(9))], t);
        assert_eq!(ahead.polled_at(), Some(t));
        for buckets in [vec![], vec![stored(five, DateTime::UNIX_EPOCH)]] {
            let mut q = AccountQuota::restored("a", cc, buckets, t);
            assert_eq!(q.polled_at(), None);
            assert!(!q.read_after(DateTime::UNIX_EPOCH));
            q.updated_at = t;
            assert_eq!(q.polled_at(), None, "a flag is no poll");
            let windows = q.buckets.len();
            q.mark_polled(t);
            assert_eq!(q.polled_at(), Some(t));
            assert!(!q.read_after(mins(-1)), "{windows} windows, none read");
        }
    }

    /// The account was read after a moment only once every window it has was
    /// asked for after it.
    #[test]
    fn an_account_is_read_after_a_moment_once_every_window_was_asked_for_later() {
        let t = now();
        let mins = |m: i64| t + Duration::minutes(m);
        let cc = SubscriptionProvider::ClaudeCode;
        let window = |kind| QuotaBucket::new(BucketKey::new(kind), 100.0, Some(mins(120)));
        let mut q = AccountQuota::new("a", cc, mins(9));
        assert!(!q.read_after(t), "no window");
        q.buckets = vec![window(BucketKind::FiveHour), window(BucketKind::SevenDay)];
        assert!(!q.read_after(t), "nobody knows when");
        q.buckets[0].mark_read(mins(1));
        q.buckets[1].mark_read(t);
        assert!(!q.read_after(t), "one is not later");
        q.buckets[1].mark_read(mins(1));
        assert!(q.read_after(t) && !q.read_after(mins(1)));

        // A refusal seen later answers a request sent before.
        let g = QuotaGraph::new();
        g.upsert(q);
        g.mark_scoped_weekly_refused("a", cc, "fable", mins(5), t, None);
        assert!(!g.get("a").unwrap().read_after(t));
        g.mark_scoped_weekly_refused("a", cc, "fable", mins(5), mins(2), None);
        assert!(g.get("a").unwrap().read_after(t));
        g.mark_exhausted("a", &BucketKey::new(BucketKind::FiveHour), None);
        assert!(!g.get("a").unwrap().read_after(t));
    }

    /// Per window, the reading asked for last stays, whatever comes later.
    #[test]
    fn a_poll_never_replaces_a_window_read_by_a_later_request() {
        let t = now();
        let mins = |m: i64| t + Duration::minutes(m);
        let cc = SubscriptionProvider::ClaudeCode;
        let window = |key: &BucketKey, used| QuotaBucket::new(key.clone(), used, None);
        let five = BucketKey::new(BucketKind::FiveHour);
        let week = BucketKey::new(BucketKind::SevenDay);
        let fable = BucketKey::scoped(BucketKind::ScopedWeekly, "Fable");
        let shows = |q: &AccountQuota| {
            let of = |b: &QuotaBucket| (b.key.to_string(), b.used_pct);
            q.buckets.iter().map(of).collect::<Vec<_>>()
        };
        let row = |k: &BucketKey, used: f64| (k.to_string(), used);
        let mut q = AccountQuota::new("a", cc, t);
        assert!(q.take_poll(
            vec![window(&five, 1.0), window(&week, 2.0)],
            mins(10),
            mins(30)
        ));
        // A response sent for at 20 min read the 5h window alone, a refusal
        // the Fable one, in another casing.
        let mut b = window(&five, 30.0);
        b.mark_read(mins(20));
        q.upsert_bucket(b);
        let mut b = window(&BucketKey::scoped(BucketKind::ScopedWeekly, "fable"), 100.0);
        b.mark_read(mins(20));
        q.upsert_bucket(b);
        // A poll sent at 15 min: only the week is news.
        let poll = vec![
            window(&five, 11.0),
            window(&week, 12.0),
            window(&fable, 13.0),
        ];
        assert!(q.take_poll(poll.clone(), mins(15), mins(30)));
        let lower = ("scoped_weekly:fable".to_string(), 100.0);
        assert_eq!(shows(&q), [row(&five, 30.0), row(&week, 12.0), lower]);
        // One sent before it neither adds, drops nor updates anything.
        assert!(!q.take_poll(vec![window(&week, 90.0)], mins(12), mins(30)));
        assert_eq!(shows(&q).len(), 3);
        assert_eq!(q.bucket(&week).unwrap().used_pct, 12.0);
        // A later one replaces them all; the 5h window it no longer reports
        // is gone, also for an answer from before it.
        let poll = vec![window(&week, 21.0), window(&fable, 22.0)];
        assert!(q.take_poll(poll, mins(25), mins(30)));
        assert_eq!(shows(&q), [row(&week, 21.0), row(&fable, 22.0)]);
        assert!(q.knows_newer(&five, mins(24), mins(30)));
        assert!(!q.knows_newer(&five, mins(26), mins(30)));
        // The clock was set back to 5 min: nothing here counts as newer.
        assert!(!q.knows_newer(&week, mins(4), mins(5)));
        assert!(q.take_poll(vec![window(&week, 3.0)], mins(4), mins(5)));
        assert_eq!(shows(&q), [row(&week, 3.0)]);
    }

    #[test]
    fn a_refusal_is_out_of_date_once_its_windows_show_room() {
        let t = now();
        let mins = |m: i64| t + Duration::minutes(m);
        let quota = |five: f64, week: f64| {
            let mut q = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, t);
            for (kind, used) in [(BucketKind::FiveHour, five), (BucketKind::SevenDay, week)] {
                let mut b = QuotaBucket::new(BucketKey::new(kind), used, None);
                b.mark_read(mins(10));
                q.upsert_bucket(b);
            }
            q
        };
        let week = [BucketKind::SevenDay];
        let q = quota(99.0, 98.9);
        assert!(q.shows_room_since(&week, mins(9), mins(20)));
        assert!(!q.shows_room_since(&week, mins(10), mins(20)), "sent after");
        assert!(
            !q.shows_room_since(&week, mins(1), mins(5)),
            "clock set back"
        );
        assert!(!q.shows_room_since(&[], mins(9), mins(20)), "5h is full");
        assert!(quota(5.0, 5.0).shows_room_since(&[], mins(9), mins(20)));
        let unread = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, t);
        assert!(!unread.shows_room_since(&[], mins(9), mins(20)));
    }

    #[test]
    fn scoped_weekly_helpers_respect_general_windows() {
        let t = now();
        let g = QuotaGraph::new();
        let mut q = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, t);
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            66.0,
            Some(t + Duration::days(3)),
        ));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
            40.0,
            Some(t + Duration::days(5)),
        ));
        g.upsert(q);
        let pct = SCOPED_FALLBACK_GENERAL_FULL_PCT;
        assert_eq!(
            g.scoped_weekly_for_model("a", "claude-fable-5-2", t, pct)
                .as_deref(),
            Some("fable")
        );
        assert_eq!(
            g.scoped_weekly_for_model("a", "claude-opus-5-5", t, pct),
            None
        );
        assert_eq!(
            g.scoped_weekly_for_model("zz", "claude-fable-5-2", t, pct),
            None
        );
        assert_eq!(g.sole_scoped_weekly("a", t, pct).as_deref(), Some("fable"));

        // An earlier named reset keeps the known later one; the rest is untouched.
        g.mark_scoped_weekly_exhausted(
            "a",
            SubscriptionProvider::ClaudeCode,
            "fable",
            t,
            Some(t + Duration::days(1)),
        );
        let q = g.get("a").unwrap();
        let fable = q
            .bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "fable"))
            .unwrap();
        assert_eq!(fable.used_pct, 100.0);
        assert_eq!(fable.resets_at, Some(t + Duration::days(5)));
        assert_eq!(
            q.bucket(&BucketKey::new(BucketKind::SevenDay))
                .unwrap()
                .used_pct,
            66.0
        );

        // A general window at the threshold keeps a rejection account-wide;
        // one whose reset has passed counts as fresh.
        g.mark_exhausted("a", &BucketKey::new(BucketKind::SevenDay), None);
        assert_eq!(
            g.scoped_weekly_for_model("a", "claude-fable-5-2", t, pct),
            None
        );
        assert_eq!(g.sole_scoped_weekly("a", t, pct), None);
        let later = t + Duration::days(4);
        assert_eq!(
            g.scoped_weekly_for_model("a", "claude-fable-5-2", later, pct)
                .as_deref(),
            Some("fable")
        );

        // An unknown account gets the bucket (with the default hour).
        g.mark_scoped_weekly_exhausted("n", SubscriptionProvider::ClaudeCode, "opus", t, None);
        let n = g.get("n").unwrap();
        let opus = n
            .bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "opus"))
            .unwrap();
        assert_eq!(opus.used_pct, 100.0);
        assert_eq!(opus.resets_at, Some(t + Duration::hours(1)));
    }

    #[test]
    fn scoped_weekly_scope_matching() {
        let fable = "claude-fable-5-2";
        let opus = "claude-opus-5-5";
        for (scope, model, want) in [
            // Mixed case.
            ("fable", fable, true),
            ("Fable", fable, true),
            ("FABLE", "anthropic/claude-fable-5-2", true),
            ("fable", "claude-fable-5-2-20261201", true),
            ("fable", opus, false),
            ("fable", "unaffable", false),
            // Display names from `limits[]`.
            ("claude_fable_5.2", fable, true),
            ("claude_fable_5.2", "claude-fable-5-2-20261201", true),
            ("Fable 5.2", fable, true),
            ("Claude Fable 5.2", fable, true),
            ("claude_fable_5.2", "claude-fable-5-1", false),
            ("claude_fable_5.2", "claude-opus-5-2", false),
            ("claude_5.5_opus", opus, true),
            ("Claude Opus 5.5", opus, true),
            ("claude_5.5_opus", "claude-opus-5-1", false),
            ("claude_opus_5.5", "claude-opus-5-1", false),
            ("opus4", "claude-opus-4", true),
            // Model modifiers on the last segment never count.
            ("claude_opus_5.1", "claude-opus-5-5[1m]", false),
            ("claude_opus_5.5", "claude-opus-5-5[1m]", true),
            ("claude_opus_5.5", "anthropic/claude-opus-5-5[1m]", true),
            ("claude_opus_5.5", "claude-opus-5-5:thinking", true),
            ("claude_opus_5.5", "claude-opus-5-5@20261201", true),
            ("claude_opus_5.1", "claude-opus-5-5:v1", false),
            // Dated scopes.
            ("claude-fable-5-2-20261201", fable, true),
            ("claude-fable-5-2-20261201", "claude-fable-5-1", false),
            // Codenames.
            ("omelette", opus, true),
            ("Omelette", opus, true),
            ("omelette", "claude-sonnet-5-5", false),
            ("omelette", fable, false),
            ("omelette", "claude-haiku-5-5", false),
            // Extra scope words and versions must all be present.
            ("fable_preview", fable, false),
            ("5.2", "claude-fable-5-20", false),
            // Degenerate scopes.
            ("", fable, false),
            ("   ", fable, false),
            ("---", fable, false),
            ("claude", fable, false),
            ("Anthropic", fable, false),
            ("claude anthropic", "anthropic/claude-fable-5-2", false),
            ("fable", "", false),
            ("fable", "---", false),
            // Bedrock/Vertex revisions, ARNs and paths add no version digits.
            (
                "claude_opus_4.1",
                "anthropic.claude-opus-4-20250514-v1:0",
                false,
            ),
            (
                "claude_opus_4",
                "anthropic.claude-opus-4-20250514-v1:0",
                true,
            ),
            ("omelette", "anthropic.claude-opus-4-20250514-v1:0", true),
            ("claude_opus_4.1", BEDROCK_OPUS_4, false),
            ("claude_opus_4", BEDROCK_OPUS_4, true),
            ("claude_opus_4.5", BEDROCK_OPUS_4_5, true),
            ("claude_opus_4.1", BEDROCK_OPUS_4_5, false),
            ("claude_opus_4.1", VERTEX_OPUS_4, false),
            ("claude_opus_4.5", VERTEX_OPUS_4, false),
            ("claude_opus_4", VERTEX_OPUS_4, true),
            ("claude_sonnet_3.2", "claude-3-5-sonnet-v2@20241022", false),
            ("claude_sonnet_3.5", "claude-3-5-sonnet-v2@20241022", true),
            ("claude_opus_4.1", "claude-opus-4-6-v1", false),
            ("claude_opus_4.6", "claude-opus-4-6-v1", true),
            ("claude_opus_4.6", "claude-opus-4-6_V1", true),
            // A version right after the vendor word is the model's own.
            ("claude_2", "anthropic.claude-v2:1", true),
            ("claude_2", "claude-v2", true),
            // Scopes written as model ids match like the model.
            ("claude-opus-4-6[1m]", "claude-opus-4-6[1m]", true),
            ("claude-opus-4-6[1m]", "claude-opus-4-6", true),
            (
                "anthropic/claude-opus-4-6:thinking",
                "claude-opus-4-6",
                true,
            ),
            (
                "anthropic.claude-opus-4-20250514-v1:0",
                "anthropic.claude-opus-4-20250514-v1:0",
                true,
            ),
            ("claude-opus-4-6[1m]", "claude-opus-4-5", false),
            ("[1m]", "claude-opus-5-1", false),
            ("claude_opus_5.5", "anthropic/claude-opus-5-5/", true),
            ("claude_opus_5.5", "//", false),
            ("claude_opus_5.5", "claude-opus-5-5-v", true),
            ("opus", "claude-ópus-5-v1", false),
        ] {
            assert_eq!(
                scoped_weekly_matches_model(scope, model),
                want,
                "{scope:?} vs {model:?}"
            );
        }
        assert_eq!(scoped_weekly_codename_family("Omelette"), Some("opus"));
        assert_eq!(scoped_weekly_codename_family("fable"), None);
    }

    const BEDROCK_OPUS_4: &str = "arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-opus-4-20250514-v1:0";
    const BEDROCK_OPUS_4_5: &str = "arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-opus-4-5-20251101-v1:0";
    const VERTEX_OPUS_4: &str =
        "projects/proj-1/locations/us-east5/publishers/anthropic/models/claude-opus-4@20250514";

    #[test]
    fn model_base_keeps_only_the_model_id() {
        for (model, want) in [
            ("claude-opus-5-5", "claude-opus-5-5"),
            ("anthropic/claude-opus-5-5[1m]", "claude-opus-5-5"),
            ("anthropic/claude-opus-5-5/", "claude-opus-5-5"),
            (
                "anthropic.claude-opus-4-20250514-v1:0",
                "anthropic.claude-opus-4-20250514",
            ),
            (BEDROCK_OPUS_4, "us.anthropic.claude-opus-4-20250514"),
            (VERTEX_OPUS_4, "claude-opus-4"),
            ("claude-3-5-sonnet-v2@20241022", "claude-3-5-sonnet"),
            ("anthropic.claude-v2:1", "anthropic.claude-v2"),
            ("claude_v2", "claude_v2"),
            ("v2", "v2"),
            ("-v2", "-v2"),
            ("claude-opus-v", "claude-opus-v"),
            ("[1m]", ""),
            ("", ""),
            ("/", ""),
            ("ópus-v1", "ópus"),
            ("ánthropic.claude-v1", "ánthropic.claude"),
            ("anthropic.claude-v1", "anthropic.claude-v1"),
            ("ópus-4-v1", "ópus-4"),
        ] {
            assert_eq!(model_base(model), want, "{model:?}");
        }
    }

    #[test]
    fn scoped_weekly_text_matching() {
        for (scope, text, want) in [
            // Codenames, read as their family on both sides.
            ("omelette", "An Opus reset", true),
            ("omelette", "omelette-reset", true),
            ("opus", "omelette-reset", true),
            ("Omelette", "OPUS weekly reset", true),
            ("omelette", "An octopus reset", false),
            ("omelette", "A Fable reset", false),
            // Mixed case.
            ("Fable", "a fable reset", true),
            ("fable", "A FABLE reset", true),
            // Display names, with or without the vendor word.
            ("claude_fable_5.2", "Fable 5.2 reset", true),
            ("claude_fable_5.2", "launch-fable-5-2", true),
            ("claude_fable_5.2", "Claude Fable 5.2 reset", true),
            ("claude_fable_5.2", "Fable 5.1 reset", false),
            ("claude_fable_5.2", "Fable reset", false),
            ("claude-fable-5-2-20261201", "Fable 5.2 reset", true),
            // Punctuation in free text is not a model modifier.
            ("omelette", "Reset: Opus weekly", true),
            ("opus", "launch:opus", true),
            ("fable", "[Fable] reset", true),
            ("fable", "reset@fable", true),
            ("fable", "promo/fable", true),
            // Whole tokens only.
            ("fable", "unaffable", false),
            ("fable", "fables reset", false),
            // Degenerate scopes.
            ("", "Fable reset", false),
            ("   ", "Fable reset", false),
            ("claude", "Claude reset", false),
            ("claude anthropic", "Claude anthropic reset", false),
            ("fable", "", false),
            // Scopes are reduced to their model id, as for models.
            ("claude-opus-4-6[1m]", "Opus 4.6 reset", true),
            ("anthropic/claude-opus-4-6:thinking", "Opus 4.6 reset", true),
            ("claude-opus-4-6[1m]", "Opus 4.5 reset", false),
            ("[1m]", "Opus 1m reset", false),
            // Version digits must be written as a version next to the
            // scope's words: stray digits never complete one.
            ("claude_fable_5.2", "Fable 5.1 reset (2 left)", false),
            ("claude_fable_5.2", "Fable 2.5 reset", false),
            ("claude_fable_5.2", "Fable 5.1.2 reset", false),
            ("claude_fable_5.2", "Fable 1.5.2 reset", false),
            ("claude_fable_5.2", "2 Fable 5.1 resets", false),
            ("claude_fable_5.2", "Fable 5.2 reset (1 left)", true),
            ("claude_fable_5.2", "Fable v5.2 reset", true),
            ("claude_fable_5.2", "2 5.2 Fable resets", true),
            ("claude_sonnet_3.5", "Claude 3.5 Sonnet reset", true),
            ("claude_sonnet_3.5", "Claude 3.5.1 Sonnet reset", true),
            ("claude_sonnet_3.5", "Claude 1.3.5 Sonnet reset", false),
            ("claude_opus_4", "Opus reset (4 left)", false),
            ("claude_opus_4.6", "Opus 4 (6 left)", false),
            ("claude_opus_4.6", "Fable 4.6 and Opus 4.5 reset", false),
            ("claude_opus_4.6", "Omelette 4.6 reset", true),
            ("claude_5.5_opus", "Opus 5 reset (5 left)", false),
            ("claude_5.5_opus", "Opus 5.5 reset", true),
            // Separate numbers in a scope are separate versions.
            ("claude_opus_4.6_(1m)", "Claude Opus 4.6 (1M) reset", true),
            ("claude_opus_4.6_(1m)", "Claude Opus 4.5 (1M) reset", false),
            // A context size after a `_` is a separate, exact number.
            ("claude_opus_4.6_1m", "Claude Opus 4.6 1M reset", true),
            ("claude_opus_4.6_1m", "Claude Opus 4.6 (1M) reset", true),
            (
                "claude_opus_4.6_1m",
                "Claude Opus 4.6 (1M context) reset",
                true,
            ),
            (
                "claude_sonnet_4.5_200k",
                "Claude Sonnet 4.5 200K reset",
                true,
            ),
            ("claude_opus_4.6_1.5m", "Claude Opus 4.6 1.5M reset", true),
            (
                "claude_opus_4.6_1m",
                "Claude Opus 4.5 1M reset (6 left)",
                false,
            ),
            ("claude_opus_4.6_1m", "Claude Opus 4.6 200K reset", false),
            ("claude_opus_4.6_1m", "Claude Opus 4.6 1.5M reset", false),
            ("claude_opus_4.6.1", "Claude Opus 4.6 1M reset", false),
            // Documented tradeoff: a one-digit version right after its word.
            ("claude_opus_4", "Opus (4 left)", true),
            ("claude_opus_4.6", "Opus4.6 reset", true),
            ("claude_opus_4.6", "Opus (4.6) reset", true),
        ] {
            assert_eq!(
                scoped_weekly_matches_text(scope, text),
                want,
                "{scope:?} vs {text:?}"
            );
        }
    }

    #[test]
    fn spanned_tokens_match_plain_tokens() {
        for s in [
            "claude_fable_5.2",
            "Claude Fable v5.2 reset (1 left)",
            "opus4",
            "ópus-4-v1",
            "",
            "  --  ",
            "Omelette 4.6",
        ] {
            let spanned = scope_tokens_with_spans(s);
            let plain: Vec<String> = spanned.iter().map(|t| t.token.clone()).collect();
            assert_eq!(plain, scope_tokens(s), "{s:?}");
            for t in &spanned {
                assert_eq!(s[t.start..t.end].to_ascii_lowercase(), t.token, "{s:?}");
            }
            let fam: Vec<String> = family_tokens_with_spans(s)
                .into_iter()
                .map(|t| t.token)
                .collect();
            assert_eq!(fam, family_tokens(s), "{s:?}");
        }
    }

    #[test]
    fn scoped_weekly_scope_to_scope_matching() {
        for (lane, target, want) in [
            // Codenames, read as their family on both sides, in any case.
            ("omelette", "opus", true),
            ("opus", "omelette", true),
            ("Omelette", "OPUS", true),
            ("OPUS", "Omelette", true),
            // A broad lane covers versioned and qualified scopes of its family.
            ("omelette", "claude_opus_4.6", true),
            ("omelette", "anthropic/claude-opus-4-6[1m]", true),
            ("omelette", "claude-opus-4-6-20260501", true),
            ("opus", "claude_opus_4.6", true),
            // A versioned lane matches the same version however it is written.
            ("claude_fable_5.2", "claude-fable-5-2", true),
            ("claude_fable_5.2", "Fable 5.2", true),
            ("claude_fable_5.2", "fable_5.2", true),
            ("claude_opus_4.6", "claude_omelette_4.6", true),
            ("claude_sonnet_3.5", "claude-3-5-sonnet-v2@20241022", true),
            ("claude_5.5_opus", "claude-opus-5-5", true),
            // It never over-matches an unversioned or other-version scope.
            ("claude_opus_4.6", "opus", false),
            ("claude_opus_4.6", "omelette", false),
            ("claude_fable_5.2", "fable", false),
            ("claude_fable_5.2", "claude_fable_5.1", false),
            ("claude_fable_5.2", "claude_fable_2.5", false),
            ("claude_opus_4.5", "claude_opus_5.4", false),
            ("claude_opus_4.1", "claude-opus-4-6[1m]", false),
            (
                "claude_opus_4.1",
                "anthropic.claude-opus-4-20250514-v1:0",
                false,
            ),
            // Whole tokens only.
            ("fable", "unaffable", false),
            ("omelette", "octopus", false),
            ("opus", "fable", false),
            // Separate numbers in a scope stay separate versions, so a scope
            // with a context size still matches itself.
            ("claude_opus_4.6_(1m)", "claude_opus_4.6_(1m)", true),
            ("claude_opus_4.6_(1m)", "Claude Opus 4.6 (1M)", true),
            ("claude_opus_4.6_(1m)", "claude_opus_4.5_(1m)", false),
            // Lane names from `limits[]` display names join words with `_`,
            // so a context size follows the version with only a `_`; it is
            // still a separate number, matched exactly.
            ("claude_opus_4.6_1m", "claude_opus_4.6_1m", true),
            ("claude_opus_4.6_1m", "Claude Opus 4.6 1M", true),
            ("claude_opus_4.6_1m", "Claude Opus 4.6 (1M)", true),
            ("claude_opus_4.6_1m", "claude_opus_4.6_(1m)", true),
            ("claude_opus_4.6_(1m)", "claude_opus_4.6_1m", true),
            ("claude_opus_4.6_1m", "claude-opus-4-6-1m", true),
            ("claude-opus-4-6-1m", "claude_opus_4.6_1m", true),
            ("claude_opus_4_6_1m", "Claude Opus 4.6 1M", true),
            ("claude_sonnet_4.5_200k", "Claude Sonnet 4.5 200K", true),
            ("claude_sonnet_4.5_200k", "claude_sonnet_4.5_(200k)", true),
            (
                "claude_opus_4.6_1m_context",
                "Claude Opus 4.6 (1M context)",
                true,
            ),
            ("claude_opus_4.6_1.5m", "Claude Opus 4.6 1.5M", true),
            ("claude_opus_4.6", "claude_opus_4.6_1m", true),
            // A unit glued to a word is not a context size.
            ("claude_sonnet_3.5", "Claude 3.5Sonnet", true),
            ("claude_opus_4.6_mini", "claude_opus_4_6mini", true),
            ("claude_opus_4.6_1m", "claude_opus_4.5_1m", false),
            ("claude_opus_4.6_1m", "claude_opus_4.6_2m", false),
            ("claude_opus_4.6_1m", "claude_opus_4.6", false),
            ("claude_opus_4.6_1m", "Claude Opus 4.6 1.5M", false),
            ("claude_opus_4.6_(1m)", "Claude Opus 4.6 (1.5M)", false),
            ("claude_opus_4.6_1.5m", "Claude Opus 4.6 1M", false),
            ("claude_opus_4.6.1", "claude_opus_4.6_1m", false),
            (
                "Claude Opus 4.6 (1M context)",
                "Claude Opus 4.6 (1M context)",
                true,
            ),
            // A minor or patch of the lane's version.
            ("claude_fable_5", "claude_fable_5.2", true),
            ("claude_fable_5.2", "claude_fable_5.2.1", true),
        ] {
            assert_eq!(
                scoped_weekly_matches_scope(lane, target),
                want,
                "{lane:?} vs {target:?}"
            );
        }
        // Degenerate scopes match nothing, on either side.
        for bad in ["", "   ", "[1m]", "claude", "anthropic"] {
            for good in ["omelette", "opus", "claude_fable_5.2", "fable"] {
                assert!(
                    !scoped_weekly_matches_scope(bad, good),
                    "{bad:?} vs {good:?}"
                );
                assert!(
                    !scoped_weekly_matches_scope(good, bad),
                    "{good:?} vs {bad:?}"
                );
            }
        }
    }

    #[test]
    fn non_model_scope_suffixes() {
        for s in [
            "oauth_apps",
            "overage_included",
            "cowork",
            "OAuth_Apps",
            "Overage_Included",
            "CoWork",
        ] {
            assert!(is_non_model_scope_suffix(s), "{s:?}");
        }
        for s in ["scoped", "opus", "omelette", "fable", "", "cowork_extra"] {
            assert!(!is_non_model_scope_suffix(s), "{s:?}");
        }
    }

    #[test]
    fn resolver_matches_display_name_mixed_case_and_codename_scopes() {
        let t = now();
        let g = QuotaGraph::new();
        let mut q = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, t);
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            40.0,
            Some(t + Duration::days(3)),
        ));
        for scope in ["claude_fable_5.2", "Sonnet", "omelette"] {
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::scoped(BucketKind::ScopedWeekly, scope),
                10.0,
                Some(t + Duration::days(5)),
            ));
        }
        let scoped = |model: &str| -> Vec<String> {
            resolve_buckets(SubscriptionProvider::ClaudeCode, model, &q.buckets)
                .into_iter()
                .filter(|k| k.kind == BucketKind::ScopedWeekly)
                .filter_map(|k| k.scope)
                .collect()
        };
        assert_eq!(scoped("claude-fable-5-2"), vec!["claude_fable_5.2"]);
        assert!(scoped("claude-fable-5-1").is_empty());
        assert_eq!(scoped("claude-sonnet-5-5"), vec!["Sonnet"]);
        assert_eq!(scoped("claude-opus-5-5"), vec!["omelette"]);
        assert!(scoped("claude-haiku-5-5").is_empty());
        g.upsert(q);
        let pct = SCOPED_FALLBACK_GENERAL_FULL_PCT;
        for (model, scope) in [
            ("claude-fable-5-2", "claude_fable_5.2"),
            ("claude-sonnet-5-5", "Sonnet"),
            ("claude-opus-5-5", "omelette"),
        ] {
            assert_eq!(
                g.scoped_weekly_for_model("a", model, t, pct).as_deref(),
                Some(scope),
                "{model}"
            );
        }
    }

    #[test]
    fn scoped_weekly_exhaustion_updates_any_casing_in_place() {
        let t = now();
        let g = QuotaGraph::new();
        let mut q = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, t);
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::ScopedWeekly, "Fable"),
            30.0,
            Some(t + Duration::days(5)),
        ));
        g.upsert(q);
        g.mark_scoped_weekly_exhausted("a", SubscriptionProvider::ClaudeCode, "fable", t, None);
        let q = g.get("a").unwrap();
        let scoped: Vec<&QuotaBucket> = q
            .buckets
            .iter()
            .filter(|b| b.key.kind == BucketKind::ScopedWeekly)
            .collect();
        assert_eq!(scoped.len(), 1, "no duplicate bucket: {scoped:?}");
        assert_eq!(scoped[0].key.scope.as_deref(), Some("Fable"));
        assert_eq!(scoped[0].used_pct, 100.0);
        assert_eq!(scoped[0].resets_at, Some(t + Duration::days(5)));
        assert!(!q.eligibility("claude-fable-5-2", t).eligible);
        assert!(q.eligibility("claude-opus-5-5", t).eligible);
    }

    #[test]
    fn bucket_key_roundtrip() {
        for s in [
            "five_hour",
            "scoped_weekly:fable",
            "family_seven_day:gemini_argon",
        ] {
            let k: BucketKey = s.parse().unwrap();
            assert_eq!(k.to_string(), s);
            let j = serde_json::to_string(&k).unwrap();
            assert_eq!(serde_json::from_str::<BucketKey>(&j).unwrap(), k);
        }
    }

    #[test]
    fn claude_resolver_includes_scoped_weekly() {
        let mut q = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, now());
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            10.0,
            None,
        ));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            20.0,
            None,
        ));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
            50.0,
            None,
        ));
        let keys = q.buckets_for("claude-fable-5-2");
        assert_eq!(keys.len(), 3);
        assert_eq!(q.buckets_for("claude-opus-5-5").len(), 2);
    }

    #[test]
    fn eligible_again_at_is_the_latest_reset_of_the_exhausted_buckets() {
        let t = now();
        let five = BucketKey::new(BucketKind::FiveHour);
        let week = BucketKey::new(BucketKind::SevenDay);
        let mut q = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, t);
        // Eligible: nothing to wait for.
        q.upsert_bucket(QuotaBucket::new(
            five.clone(),
            40.0,
            Some(t + Duration::hours(1)),
        ));
        q.upsert_bucket(QuotaBucket::new(
            week.clone(),
            40.0,
            Some(t + Duration::days(2)),
        ));
        let e = q.eligibility("claude-opus-5-5", t);
        assert!(e.eligible);
        assert_eq!(e.eligible_again_at, None);
        // One exhausted bucket: its reset.
        q.upsert_bucket(QuotaBucket::new(
            five.clone(),
            100.0,
            Some(t + Duration::hours(1)),
        ));
        let e = q.eligibility("claude-opus-5-5", t);
        assert!(!e.eligible);
        assert_eq!(e.eligible_again_at, Some(t + Duration::hours(1)));
        // Two exhausted buckets: the later reset, whichever names the reason.
        q.upsert_bucket(QuotaBucket::new(
            week.clone(),
            100.0,
            Some(t + Duration::days(2)),
        ));
        let e = q.eligibility("claude-opus-5-5", t);
        assert!(e.reason.as_deref().unwrap().starts_with("EXHAUSTED:"));
        assert_eq!(e.eligible_again_at, Some(t + Duration::days(2)));
        // An exhausted bucket with no reset ahead: unknown.
        q.upsert_bucket(QuotaBucket::new(week.clone(), 100.0, None));
        let e = q.eligibility("claude-opus-5-5", t);
        assert!(!e.eligible);
        assert_eq!(e.eligible_again_at, None);
        // A reset already passed counts as fresh, not as exhausted.
        q.upsert_bucket(QuotaBucket::new(
            week.clone(),
            100.0,
            Some(t - Duration::minutes(1)),
        ));
        let e = q.eligibility("claude-opus-5-5", t);
        assert_eq!(e.eligible_again_at, Some(t + Duration::hours(1)));
        // Ineligible (no reset lifts it), even alongside an exhausted bucket.
        let mut off = QuotaBucket::new(week.clone(), 0.0, Some(t + Duration::days(2)));
        off.eligible = false;
        off.ineligible_reason = Some(PLAN_NOT_INCLUDED.to_string());
        q.upsert_bucket(off);
        let e = q.eligibility("claude-opus-5-5", t);
        assert!(!e.eligible);
        assert_eq!(e.eligible_again_at, None);
        // Needing sign-in is never lifted by a reset either.
        let mut q = AccountQuota::new("b", SubscriptionProvider::ClaudeCode, t);
        q.upsert_bucket(QuotaBucket::new(five, 100.0, Some(t + Duration::hours(1))));
        q.needs_signin = true;
        let e = q.eligibility("claude-opus-5-5", t);
        assert!(!e.eligible);
        assert_eq!(e.eligible_again_at, None);
    }

    #[test]
    fn short_window_remaining_reads_only_live_short_windows() {
        let t = now();
        let mut q = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, t);
        // No short window at all: unknown, even with a nearly spent week.
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            95.0,
            Some(t + Duration::days(2)),
        ));
        let e = q.eligibility("claude-opus-5-5", t);
        assert_eq!(e.remaining_pct, 5.0);
        assert_eq!(e.short_window_remaining_pct, None);
        // A live 5h window counts; the low weekly one does not.
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            40.0,
            Some(t + Duration::hours(2)),
        ));
        let e = q.eligibility("claude-opus-5-5", t);
        assert_eq!(e.short_window_remaining_pct, Some(60.0));
        assert_eq!(e.remaining_pct, 5.0);
        // Once the 5h window has reset it no longer reports headroom.
        let later = t + Duration::hours(3);
        assert_eq!(
            q.eligibility("claude-opus-5-5", later)
                .short_window_remaining_pct,
            None
        );
        // A 5h window with no known reset still counts.
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            90.0,
            None,
        ));
        let e = q.eligibility("claude-opus-5-5", later);
        assert!((e.short_window_remaining_pct.unwrap() - 10.0).abs() < 1e-9);
        // Unknown stays off the wire.
        let mut e = q.eligibility("claude-opus-5-5", t);
        e.short_window_remaining_pct = None;
        let json = serde_json::to_value(&e).unwrap();
        assert!(json.get("short_window_remaining_pct").is_none());
        assert_eq!(serde_json::from_value::<Eligibility>(json).unwrap(), e);

        // Antigravity: the family short window the model draws from.
        let mut ag = AccountQuota::new("ag", SubscriptionProvider::Antigravity, t);
        ag.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, "claude_gpt"),
            70.0,
            Some(t + Duration::hours(1)),
        ));
        ag.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "claude_gpt"),
            99.0,
            Some(t + Duration::days(1)),
        ));
        let e = ag.eligibility("claude-opus-5-5", t);
        assert!((e.short_window_remaining_pct.unwrap() - 30.0).abs() < 1e-9);
    }

    #[test]
    fn antigravity_family_resolution_and_validation_required() {
        let mut q = AccountQuota::new("ag", SubscriptionProvider::Antigravity, now());
        for fam in ["claude_gpt", "gemini_argon", "gemini"] {
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, fam),
                0.0,
                None,
            ));
        }
        assert_eq!(
            q.buckets_for("claude-opus-5-5"),
            vec![BucketKey::scoped(BucketKind::FamilyFiveHour, "claude_gpt")]
        );
        let mut b = QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini_argon"),
            0.0,
            None,
        );
        b.eligible = false;
        b.ineligible_reason = Some(VALIDATION_REQUIRED.into());
        q.upsert_bucket(b);
        let e = q.eligibility("gemini-4-neon", now());
        assert!(!e.eligible);
        assert_eq!(e.reason.as_deref(), Some(VALIDATION_REQUIRED));
        assert!(q.eligibility("claude-opus-5-5", now()).eligible);
    }

    #[test]
    fn antigravity_gemini_argon_falls_back_to_gemini() {
        let mut q = AccountQuota::new("ag", SubscriptionProvider::Antigravity, now());
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
            100.0,
            Some(now() + Duration::days(3)),
        ));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
            100.0,
            Some(now() + Duration::days(3)),
        ));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "claude_gpt"),
            0.0,
            None,
        ));
        // gemini-4-neon maps to `gemini_argon`, which this account does not report.
        assert_eq!(
            q.buckets_for("gemini-4-neon-high"),
            vec![
                BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
                BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
            ]
        );
        let e = q.eligibility("gemini-4-neon-high", now());
        assert!(!e.eligible, "an exhausted weekly gemini bucket blocks neon");
        assert!(!e.exhausted_short_window_only);
        assert!(q.eligibility("claude-opus-5-5", now()).eligible);

        // With its own windows, `gemini_argon` keeps them (no fallback).
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "gemini_argon"),
            10.0,
            None,
        ));
        assert_eq!(
            q.buckets_for("gemini-4-neon-high"),
            vec![BucketKey::scoped(
                BucketKind::FamilySevenDay,
                "gemini_argon"
            )]
        );
        // Other providers never fall back.
        assert!(
            resolve_buckets(
                SubscriptionProvider::Codex,
                "gemini-4-neon",
                &[QuotaBucket::new(
                    BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
                    0.0,
                    None
                )]
            )
            .is_empty()
        );
    }

    /// An unmetered Workspace account (Gemini with no reported quota, third-
    /// party models not in its plan) refuses Claude and GPT for the plan and
    /// keeps serving Gemini.
    #[test]
    fn plan_not_included_refuses_claude_gpt_and_keeps_gemini() {
        let mut q = AccountQuota::new("ws", SubscriptionProvider::Antigravity, now());
        q.upsert_bucket(plan_not_included_marker(ANTIGRAVITY_CLAUDE_GPT));
        assert!(is_plan_not_included(&q.buckets[0]));
        for model in ["claude-opus-5-5", "gpt-6"] {
            let e = q.eligibility(model, now());
            assert!(!e.eligible, "{model}");
            assert_eq!(e.reason.as_deref(), Some(PLAN_NOT_INCLUDED), "{model}");
        }
        for model in [
            "gemini-4-neon-high",
            "gemini-4-carbon",
            "gemini-4-hydrogen-high",
        ] {
            let e = q.eligibility(model, now());
            assert!(e.eligible, "{model}: {:?}", e.reason);
            assert!(q.missing_family(model).is_none(), "{model}");
        }
        assert!(is_workspace_plan_tier("ws-gemini-teams-premium-tier"));
        assert!(is_workspace_plan_tier("WS_gemini_teams_standard"));
        assert!(!is_workspace_plan_tier("g1-ultra-tier"));
        assert_eq!(antigravity_lane_of("gemini_argon"), Some("gemini"));
        assert_eq!(antigravity_lane_of("claude_gpt"), Some("claude_gpt"));
        assert_eq!(antigravity_lane_of("other"), None);
    }

    /// A Google Workspace Antigravity account reports only a weekly
    /// `gemini` window: no `claude_gpt` family at all.
    fn workspace_ag(used: f64) -> AccountQuota {
        let mut q = AccountQuota::new("ws", SubscriptionProvider::Antigravity, now());
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
            used,
            Some(now() + Duration::days(4)),
        ));
        q
    }

    #[test]
    fn a_workspace_plan_excludes_third_party_models_before_its_first_poll() {
        let now = Utc::now();
        let account = |tier: &str| crate::config::AccountConfig {
            id: "g".into(),
            provider: SubscriptionProvider::Antigravity,
            label: String::new(),
            enabled: true,
            http_oauth_enabled: false,
            plan_tier: tier.into(),
            priority: 0,
            weight: 1,
        };
        let ws = account("ws-gemini-teams-premium-tier");
        let q = with_plan_exclusions(&ws, None, now).expect("a stand-in quota");
        assert_eq!(q.buckets.len(), 1);
        assert!(is_plan_not_included(&q.buckets[0]));
        for model in ["claude-opus-5-5", "gpt-6"] {
            let e = q.eligibility(model, now);
            assert!(!e.eligible, "{model}");
            assert_eq!(e.reason.as_deref(), Some(PLAN_NOT_INCLUDED), "{model}");
        }
        assert!(q.eligibility("gemini-4-neon-high", now).eligible);

        // A poll that reported the family wins; one that did not gets the marker.
        let mut polled = AccountQuota::new("g", SubscriptionProvider::Antigravity, now);
        polled.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
            20.0,
            None,
        ));
        let q = with_plan_exclusions(&ws, Some(polled.clone()), now).unwrap();
        assert_eq!(q.buckets.len(), 2);
        assert!(!q.eligibility("claude-opus-5-5", now).eligible);
        let mut reported = polled.clone();
        reported.upsert_bucket(plan_not_included_marker(ANTIGRAVITY_CLAUDE_GPT));
        assert_eq!(
            with_plan_exclusions(&ws, Some(reported.clone()), now),
            Some(reported)
        );

        // Any other plan, or no quota at all for one, is left as it is.
        let ultra = account("g1-ultra-tier");
        assert_eq!(with_plan_exclusions(&ultra, None, now), None);
        assert_eq!(
            with_plan_exclusions(&ultra, Some(polled.clone()), now),
            Some(polled)
        );
    }

    #[test]
    fn antigravity_missing_family_is_ineligible() {
        let q = workspace_ag(25.0);
        for model in ["claude-opus-5-5", "gpt-6"] {
            assert!(q.buckets_for(model).is_empty());
            let e = q.eligibility(model, now());
            assert!(!e.eligible, "{model}");
            assert_eq!(e.reason.as_deref(), Some("INELIGIBLE:claude_gpt"));
            assert_eq!(e.remaining_pct, 0.0);
            assert_eq!(e.short_window_remaining_pct, None);
            assert!(!e.exhausted_short_window_only);
            assert!(e.buckets.is_empty());
            assert_eq!(q.missing_family(model).as_deref(), Some("claude_gpt"));
        }
        // Gemini models draw from the weekly window alone, flagship ones via
        // the `gemini_argon` -> `gemini` fallback.
        for model in ["gemini-4-flash", "gemini-4-neon-high"] {
            let e = q.eligibility(model, now());
            assert!(e.eligible, "{model}");
            assert_eq!(e.remaining_pct, 75.0);
            assert_eq!(e.short_window_remaining_pct, None);
            assert_eq!(
                e.buckets,
                vec![BucketKey::scoped(BucketKind::FamilySevenDay, "gemini")]
            );
            assert_eq!(q.missing_family(model), None);
        }
        // An exhausted week is exhaustion, not a missing family.
        let spent = workspace_ag(100.0);
        let e = spent.eligibility("gemini-4-flash", now());
        assert!(!e.eligible);
        assert_eq!(
            e.reason.as_deref(),
            Some("EXHAUSTED:family_seven_day:gemini")
        );
        assert!(!e.exhausted_short_window_only);
        assert_eq!(
            spent
                .eligibility("claude-opus-5-5", now())
                .reason
                .as_deref(),
            Some("INELIGIBLE:claude_gpt")
        );

        // An account reporting only a flagship Gemini window has no plain
        // Gemini quota; the reason names the family it lacks.
        let mut argon = AccountQuota::new("ar", SubscriptionProvider::Antigravity, now());
        argon.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini_argon"),
            10.0,
            None,
        ));
        let e = argon.eligibility("gemini-4-flash", now());
        assert!(!e.eligible);
        assert_eq!(e.reason.as_deref(), Some("INELIGIBLE:gemini"));
        assert!(argon.eligibility("gemini-4-neon-high", now()).eligible);
    }

    #[test]
    fn a_summary_without_gemini_never_makes_gemini_ineligible() {
        // Google hid the Gemini group and the probe could not fill it: the
        // account reports `claude_gpt` only, which says nothing about Gemini.
        let mut q = AccountQuota::new("ag", SubscriptionProvider::Antigravity, now());
        for kind in [BucketKind::FamilyFiveHour, BucketKind::FamilySevenDay] {
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::scoped(kind, "claude_gpt"),
                10.0,
                Some(now() + Duration::days(2)),
            ));
        }
        for model in ["gemini-4-flash", "gemini-4-neon-high"] {
            let e = q.eligibility(model, now());
            assert!(e.eligible, "{model}: {e:?}");
            assert_eq!(e.remaining_pct, 100.0, "{model}");
            assert_eq!(q.missing_family(model), None, "{model}");
        }
        assert!(q.eligibility("claude-opus-5-5", now()).eligible);
    }

    #[test]
    fn family_missing_rule() {
        let none: [&str; 0] = [];
        assert!(!antigravity_family_missing(none, "claude_gpt"));
        assert!(!antigravity_family_missing(none, "gemini"));
        let ws = ["gemini"];
        assert!(antigravity_family_missing(ws, "claude_gpt"));
        assert!(!antigravity_family_missing(ws, "gemini"));
        assert!(!antigravity_family_missing(ws, "gemini_argon"));
        assert!(!antigravity_family_missing(ws, "GEMINI"));
        let degraded = ["claude_gpt"];
        assert!(!antigravity_family_missing(degraded, "gemini"));
        assert!(!antigravity_family_missing(degraded, "gemini_argon"));
        assert!(!antigravity_family_missing(degraded, "claude_gpt"));
        assert!(antigravity_family_missing(degraded, "imagen"));
        assert!(!antigravity_family_missing(degraded, "other"));
        // Only a flagship window: plain Gemini is provably missing.
        let argon = ["gemini_argon", "claude_gpt"];
        assert!(antigravity_family_missing(argon, "gemini"));
        assert!(!antigravity_family_missing(argon, "gemini_argon"));
    }

    #[test]
    fn antigravity_missing_family_keeps_unpolled_and_other_accounts_routable() {
        // Unpolled: no family window yet.
        let q = AccountQuota::new("ag", SubscriptionProvider::Antigravity, now());
        let e = q.eligibility("claude-opus-5-5", now());
        assert!(e.eligible);
        assert_eq!(e.remaining_pct, 100.0);
        assert_eq!(q.missing_family("claude-opus-5-5"), None);
        // A model of no known family is not judged by family windows.
        let ws = workspace_ag(25.0);
        assert!(ws.eligibility("mystery-model", now()).eligible);
        assert_eq!(ws.missing_family("mystery-model"), None);
        // Other providers never apply the rule.
        let mut cx = AccountQuota::new("cx", SubscriptionProvider::Codex, now());
        cx.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
            0.0,
            None,
        ));
        assert!(cx.eligibility("gpt-6", now()).eligible);
        assert_eq!(cx.missing_family("gpt-6"), None);
        // A sign-in demand keeps its own reason.
        let mut signin = workspace_ag(25.0);
        signin.needs_signin = true;
        let e = signin.eligibility("claude-opus-5-5", now());
        assert!(!e.eligible);
        assert_eq!(e.reason.as_deref(), Some(NEEDS_SIGNIN));
        assert_eq!(e.remaining_pct, 0.0);
    }

    #[test]
    fn exhausted_window_resets_after_resets_at() {
        let mut q = AccountQuota::new("a", SubscriptionProvider::Codex, now());
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            100.0,
            Some(now() + Duration::hours(1)),
        ));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            40.0,
            None,
        ));
        let e = q.eligibility("gpt-6", now());
        assert!(!e.eligible);
        assert!(e.exhausted_short_window_only);
        assert!(q.eligibility("gpt-6", now() + Duration::hours(2)).eligible);
    }

    fn ag_graph(buckets: &[(BucketKind, &str, f64, Option<DateTime<Utc>>)]) -> QuotaGraph {
        let mut q = AccountQuota::new("ag", SubscriptionProvider::Antigravity, now());
        for (kind, fam, used, reset) in buckets {
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::scoped(*kind, *fam),
                *used,
                *reset,
            ));
        }
        let g = QuotaGraph::new();
        g.upsert(q);
        g
    }

    fn bucket(g: &QuotaGraph, kind: BucketKind, fam: &str) -> QuotaBucket {
        g.get("ag")
            .unwrap()
            .bucket(&BucketKey::scoped(kind, fam))
            .cloned()
            .unwrap()
    }

    fn full_ag_graph() -> QuotaGraph {
        ag_graph(&[
            (BucketKind::FamilyFiveHour, "gemini", 40.0, None),
            (BucketKind::FamilySevenDay, "gemini", 30.0, None),
            (BucketKind::FamilyFiveHour, "claude_gpt", 10.0, None),
            (BucketKind::FamilySevenDay, "claude_gpt", 5.0, None),
        ])
    }

    #[test]
    fn mark_model_exhausted_short_reset_picks_five_hour() {
        let g = full_ag_graph();
        let later = now() + Duration::minutes(45);
        let key = g.mark_model_exhausted("ag", "gemini-4-neon", now(), Some(later), None);
        assert_eq!(
            key,
            Some(BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"))
        );
        let b = bucket(&g, BucketKind::FamilyFiveHour, "gemini");
        assert_eq!(b.used_pct, 100.0);
        assert_eq!(b.resets_at, Some(later));
        assert!(b.exhausted_at(now()));
        assert_eq!(
            bucket(&g, BucketKind::FamilySevenDay, "gemini").used_pct,
            30.0
        );
        assert_eq!(
            bucket(&g, BucketKind::FamilyFiveHour, "claude_gpt").used_pct,
            10.0
        );
        assert_eq!(
            bucket(&g, BucketKind::FamilySevenDay, "claude_gpt").used_pct,
            5.0
        );
        assert!(
            !g.get("ag")
                .unwrap()
                .eligibility("gemini-4-neon", now())
                .eligible
        );
        assert!(
            g.get("ag")
                .unwrap()
                .eligibility("claude-opus-5-5", now())
                .eligible
        );
    }

    #[test]
    fn mark_model_exhausted_long_reset_picks_weekly() {
        let g = full_ag_graph();
        let later = now() + Duration::days(3);
        let key = g.mark_model_exhausted("ag", "gemini-4-neon", now(), Some(later), None);
        assert_eq!(
            key,
            Some(BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"))
        );
        let b = bucket(&g, BucketKind::FamilySevenDay, "gemini");
        assert_eq!(b.used_pct, 100.0);
        assert_eq!(b.resets_at, Some(later));
        assert_eq!(
            bucket(&g, BucketKind::FamilyFiveHour, "gemini").used_pct,
            40.0
        );
    }

    #[test]
    fn mark_model_exhausted_falls_back_to_the_only_window() {
        let g = ag_graph(&[(BucketKind::FamilyFiveHour, "gemini", 20.0, None)]);
        let later = now() + Duration::days(2);
        assert_eq!(
            g.mark_model_exhausted("ag", "gemini-4-neon", now(), Some(later), None),
            Some(BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"))
        );
        assert_eq!(
            bucket(&g, BucketKind::FamilyFiveHour, "gemini").used_pct,
            100.0
        );

        let g = ag_graph(&[(BucketKind::FamilySevenDay, "gemini", 20.0, None)]);
        let soon = now() + Duration::minutes(30);
        assert_eq!(
            g.mark_model_exhausted("ag", "gemini-4-neon", now(), Some(soon), None),
            Some(BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"))
        );
        let b = bucket(&g, BucketKind::FamilySevenDay, "gemini");
        assert_eq!(b.used_pct, 100.0);
        assert_eq!(b.resets_at, Some(soon));

        // Only a scoped bucket: the first one the model draws from.
        let mut q = AccountQuota::new("c", SubscriptionProvider::ClaudeCode, now());
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
            10.0,
            None,
        ));
        let g = QuotaGraph::new();
        g.upsert(q);
        assert_eq!(
            g.mark_model_exhausted("c", "claude-fable-5-2", now(), Some(soon), None),
            Some(BucketKey::scoped(BucketKind::ScopedWeekly, "fable"))
        );
    }

    #[test]
    fn mark_model_exhausted_without_reset_keeps_future_reset_or_uses_fallback() {
        let own = now() + Duration::hours(2);
        let fallback = now() + Duration::hours(1);
        let g = ag_graph(&[
            (BucketKind::FamilyFiveHour, "gemini", 40.0, Some(own)),
            (BucketKind::FamilySevenDay, "gemini", 30.0, None),
        ]);
        g.mark_model_exhausted("ag", "gemini-4-neon", now(), None, Some(fallback));
        let b = bucket(&g, BucketKind::FamilyFiveHour, "gemini");
        assert_eq!(b.used_pct, 100.0);
        assert_eq!(b.resets_at, Some(own), "future reset is kept");

        let g = ag_graph(&[(BucketKind::FamilyFiveHour, "gemini", 40.0, None)]);
        g.mark_model_exhausted("ag", "gemini-4-neon", now(), None, Some(fallback));
        assert_eq!(
            bucket(&g, BucketKind::FamilyFiveHour, "gemini").resets_at,
            Some(fallback)
        );

        let stale = now() - Duration::minutes(5);
        let g = ag_graph(&[(BucketKind::FamilyFiveHour, "gemini", 40.0, Some(stale))]);
        g.mark_model_exhausted("ag", "gemini-4-neon", now(), None, Some(fallback));
        let b = bucket(&g, BucketKind::FamilyFiveHour, "gemini");
        assert_eq!(b.resets_at, Some(fallback));
        assert!(b.exhausted_at(now()));
    }

    #[test]
    fn mark_model_exhausted_ignores_unpolled_accounts() {
        let g = QuotaGraph::new();
        let later = Some(now() + Duration::hours(1));
        assert_eq!(
            g.mark_model_exhausted("missing", "gemini-4-neon", now(), later, later),
            None
        );
        assert!(g.get("missing").is_none());

        g.upsert(AccountQuota::new(
            "empty",
            SubscriptionProvider::Antigravity,
            now(),
        ));
        assert_eq!(
            g.mark_model_exhausted("empty", "gemini-4-neon", now(), later, later),
            None
        );
        assert!(g.get("empty").unwrap().buckets.is_empty());
    }

    #[test]
    fn mark_model_exhausted_ignores_past_resets() {
        let g = ag_graph(&[(BucketKind::FamilyFiveHour, "gemini", 40.0, None)]);
        let past = now() - Duration::minutes(1);
        assert!(
            g.mark_model_exhausted("ag", "gemini-4-neon", now(), Some(past), Some(past))
                .is_some()
        );
        let b = bucket(&g, BucketKind::FamilyFiveHour, "gemini");
        assert_eq!(b.used_pct, 100.0);
        assert_eq!(b.resets_at, None, "a past reset is never written");
        assert!(b.exhausted_at(now()));
    }

    #[test]
    fn mark_model_exhausted_never_moves_a_future_reset_earlier() {
        let own = now() + Duration::hours(2);
        let g = ag_graph(&[(BucketKind::FamilyFiveHour, "gemini", 100.0, Some(own))]);
        let sooner = now() + Duration::minutes(30);
        g.mark_model_exhausted("ag", "gemini-4-neon", now(), Some(sooner), Some(sooner));
        let b = bucket(&g, BucketKind::FamilyFiveHour, "gemini");
        assert_eq!(b.resets_at, Some(own), "a shorter reset never wins");
        assert!(b.exhausted_at(now() + Duration::hours(1)));

        let later = now() + Duration::hours(3);
        g.mark_model_exhausted("ag", "gemini-4-neon", now(), Some(later), None);
        assert_eq!(
            bucket(&g, BucketKind::FamilyFiveHour, "gemini").resets_at,
            Some(later),
            "a later reset extends it"
        );
    }

    #[test]
    fn mark_model_exhausted_long_fallback_picks_weekly() {
        let g = full_ag_graph();
        let fallback = now() + Duration::days(2);
        assert_eq!(
            g.mark_model_exhausted("ag", "gemini-4-neon", now(), None, Some(fallback)),
            Some(BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"))
        );
        let week = bucket(&g, BucketKind::FamilySevenDay, "gemini");
        assert_eq!(week.used_pct, 100.0);
        assert_eq!(week.resets_at, Some(fallback));
        assert_eq!(
            bucket(&g, BucketKind::FamilyFiveHour, "gemini").used_pct,
            40.0
        );
    }

    #[test]
    fn a_reset_is_flagged_as_guessed_exactly_while_it_is_the_routers_own() {
        let five = |g: &QuotaGraph| {
            let b = bucket(g, BucketKind::FamilyFiveHour, "gemini");
            (b.resets_at, b.reset_guessed)
        };
        let mins = |m: i64| Some(now() + Duration::minutes(m));
        let mark = |g: &QuotaGraph, named, fallback| {
            g.mark_model_exhausted("ag", "gemini-4-neon", now(), named, fallback)
                .unwrap();
        };
        let idle = || ag_graph(&[(BucketKind::FamilyFiveHour, "gemini", 0.0, None)]);

        // No reset known or named: the fallback, flagged; kept by another
        // refusal that names none, or an earlier reset than the guess.
        let g = idle();
        mark(&g, None, mins(60));
        assert_eq!(five(&g), (mins(60), true));
        mark(&g, None, mins(90));
        assert_eq!(five(&g), (mins(60), true));
        mark(&g, mins(30), mins(30));
        assert_eq!(five(&g), (mins(60), true), "the later guess is kept");
        // A later named reset replaces the guess, and stays the provider's.
        mark(&g, mins(120), mins(120));
        assert_eq!(five(&g), (mins(120), false));
        mark(&g, None, mins(180));
        assert_eq!(five(&g), (mins(120), false));

        // A named reset equal to the guess is the provider's.
        let g = idle();
        mark(&g, None, mins(60));
        mark(&g, mins(60), mins(60));
        assert_eq!(five(&g), (mins(60), false));

        // Named at once, or already dated by a poll: never a guess.
        let g = idle();
        mark(&g, mins(45), mins(45));
        assert_eq!(five(&g), (mins(45), false));
        let g = ag_graph(&[(BucketKind::FamilyFiveHour, "gemini", 40.0, mins(45))]);
        mark(&g, None, mins(60));
        assert_eq!(five(&g), (mins(45), false));

        // Nothing to write: no reset, so no guess either.
        let g = idle();
        mark(&g, None, None);
        assert_eq!(five(&g), (None, false));

        // Marking a bucket until a reset replaces a guess; without one the
        // guess stays.
        let g = idle();
        mark(&g, None, mins(60));
        let key = BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini");
        g.mark_exhausted("ag", &key, None);
        assert_eq!(five(&g), (mins(60), true));
        g.mark_exhausted("ag", &key, mins(20));
        assert_eq!(five(&g), (mins(20), false));

        // Once a guess has passed, the next refusal decides again.
        let g = idle();
        mark(&g, None, mins(60));
        let later = now() + Duration::hours(2);
        g.mark_model_exhausted("ag", "gemini-4-neon", later, mins(150), mins(180));
        assert_eq!(five(&g), (mins(150), false));
    }

    #[test]
    fn a_scoped_weekly_default_is_flagged_as_guessed() {
        let g = QuotaGraph::new();
        let mark = |named| {
            g.mark_scoped_weekly_exhausted(
                "c",
                SubscriptionProvider::ClaudeCode,
                "fable",
                now(),
                named,
            );
            let b = g.get("c").unwrap().buckets[0].clone();
            (b.resets_at, b.reset_guessed)
        };
        let hour = Some(now() + Duration::hours(1));
        let days = Some(now() + Duration::days(2));
        assert_eq!(mark(None), (hour, true));
        assert_eq!(mark(Some(now() + Duration::minutes(5))), (hour, true));
        assert_eq!(mark(days), (days, false));
        assert_eq!(mark(None), (days, false));
    }

    #[test]
    fn a_guessed_reset_never_leaves_the_live_graph() {
        let mut b = QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
            100.0,
            Some(now()),
        );
        let plain = serde_json::to_value(&b).unwrap();
        b.reset_guessed = true;
        let guessed = serde_json::to_value(&b).unwrap();
        assert_eq!(guessed, plain);
        assert!(!guessed.to_string().contains("guess"), "{guessed}");
        let back: QuotaBucket = serde_json::from_value(guessed).unwrap();
        assert!(!back.reset_guessed);
    }

    fn uw(used: f64, reset_s: i64, length_min: Option<f64>) -> Option<UsageWindow> {
        Some(UsageWindow {
            used_pct: used,
            resets_at: Some(now() + Duration::seconds(reset_s)),
            length_secs: length_min.map(|m| m * 60.0),
        })
    }

    #[test]
    fn usage_windows_classify_by_length_with_no_in_between_band() {
        let c = |m: f64| classify_usage_window(Some(m * 60.0));
        assert_eq!(classify_usage_window(None), None);
        assert_eq!(c(0.0), None);
        assert_eq!(c(-5.0), None);
        assert_eq!(classify_usage_window(Some(f64::NAN)), None);
        assert_eq!(c(300.0), Some(BucketKind::FiveHour));
        assert_eq!(c(480.0), Some(BucketKind::FiveHour));
        assert_eq!(c(1440.0), Some(BucketKind::FiveHour));
        assert_eq!(c(1441.0), Some(BucketKind::SevenDay));
        assert_eq!(c(2880.0), Some(BucketKind::SevenDay));
        assert_eq!(c(10080.0), Some(BucketKind::SevenDay));
    }

    #[test]
    fn usage_windows_file_by_length_in_either_order() {
        let f = file_usage_windows(uw(12.0, 600, Some(300.0)), uw(40.0, 9, Some(10080.0)));
        assert_eq!(f.five_hour, uw(12.0, 600, Some(300.0)));
        assert_eq!(f.seven_day, uw(40.0, 9, Some(10080.0)));
        assert_eq!(f.dropped, None);
        let f = file_usage_windows(uw(37.0, 9, Some(10080.0)), uw(5.0, 60, Some(300.0)));
        assert_eq!(f.five_hour, uw(5.0, 60, Some(300.0)));
        assert_eq!(f.seven_day, uw(37.0, 9, Some(10080.0)));
        assert_eq!(f.dropped, None);
    }

    #[test]
    fn usage_window_placeholders_are_skipped() {
        // Live shape: weekly as primary, a zeroed 0-minute secondary.
        for secondary in [uw(0.0, 0, Some(0.0)), uw(0.0, 0, None)] {
            let f = file_usage_windows(uw(37.0, 9, Some(10080.0)), secondary);
            assert_eq!(f.seven_day, uw(37.0, 9, Some(10080.0)));
            assert_eq!(f.five_hour, None);
            assert_eq!(f.dropped, None);
        }
        // A zeroed window with a real length is data, not a placeholder.
        let f = file_usage_windows(uw(37.0, 9, Some(10080.0)), uw(0.0, 0, Some(300.0)));
        assert_eq!(f.five_hour, uw(0.0, 0, Some(300.0)));
        // Used but unlabeled is data too.
        let f = file_usage_windows(uw(37.0, 9, Some(10080.0)), uw(3.0, 0, Some(0.0)));
        assert_eq!(f.five_hour, uw(3.0, 0, Some(0.0)));
    }

    #[test]
    fn usage_window_without_a_length_takes_the_free_slot() {
        // Labeled weekly first, unlabeled second: the unlabeled one is the 5h.
        let f = file_usage_windows(uw(37.0, 9, Some(10080.0)), uw(5.0, 60, None));
        assert_eq!(f.seven_day, uw(37.0, 9, Some(10080.0)));
        assert_eq!(f.five_hour, uw(5.0, 60, None));
        assert_eq!(f.dropped, None);
        // Unlabeled first, labeled 5h second: the unlabeled one is the 7d.
        let f = file_usage_windows(uw(37.0, 9, None), uw(5.0, 60, Some(300.0)));
        assert_eq!(f.seven_day, uw(37.0, 9, None));
        assert_eq!(f.five_hour, uw(5.0, 60, Some(300.0)));
        assert_eq!(f.dropped, None);
        // Neither labeled: position.
        let f = file_usage_windows(uw(37.0, 9, None), uw(5.0, 60, Some(0.0)));
        assert_eq!(f.five_hour, uw(37.0, 9, None));
        assert_eq!(f.seven_day, uw(5.0, 60, Some(0.0)));
        // A lone unlabeled window keeps its position.
        let f = file_usage_windows(None, uw(5.0, 60, None));
        assert_eq!(f.seven_day, uw(5.0, 60, None));
        assert_eq!(f.five_hour, None);
    }

    #[test]
    fn usage_window_collisions_keep_the_whole_more_constraining_window() {
        let f = file_usage_windows(uw(20.0, 1000, Some(10080.0)), uw(70.0, 2000, Some(2880.0)));
        assert_eq!(f.seven_day, uw(70.0, 2000, Some(2880.0)));
        assert_eq!(f.five_hour, None);
        assert_eq!(
            f.dropped,
            Some((BucketKind::SevenDay, uw(20.0, 1000, Some(10080.0)).unwrap()))
        );
        // Tie on use: the later reset wins, its fields unmixed.
        let f = file_usage_windows(uw(50.0, 5000, Some(300.0)), uw(50.0, 100, Some(480.0)));
        assert_eq!(f.five_hour, uw(50.0, 5000, Some(300.0)));
        let f = file_usage_windows(uw(50.0, 100, Some(300.0)), uw(50.0, 5000, Some(480.0)));
        assert_eq!(f.five_hour, uw(50.0, 5000, Some(480.0)));
        assert_eq!(
            f.dropped,
            Some((BucketKind::FiveHour, uw(50.0, 100, Some(300.0)).unwrap()))
        );
    }
}
