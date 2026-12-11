//! Quota Bucket Graph: per-account live buckets and the `(account, model) -> buckets` resolver.

use chrono::{DateTime, Duration, Utc};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use crate::error::CoreError;
use crate::provider::{SubscriptionProvider, antigravity_family};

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
/// 3. **98%**: an active poll clears a stale account-wide hard lock only when
///    every general window is below 98% (`POLL_CLEAR_MAX_GENERAL_PCT` in the
///    acp crate's `pollers/poll_loop.rs`).
///
/// The gap between rungs 2 and 3 is hysteresis: an account locked with a
/// general window at 99% or more stays locked until a poll shows it below
/// 98%, so a lock that the next request would reinstall is never cleared and
/// the account cannot flap between locked and unlocked.
pub const SCOPED_FALLBACK_GENERAL_FULL_PCT: f64 = 99.0;
/// Antigravity's flagship Gemini quota family.
pub const ANTIGRAVITY_GEMINI_ARGON: &str = "gemini_argon";
/// Antigravity's general Gemini quota family (the `gemini_argon` fallback).
pub const ANTIGRAVITY_GEMINI: &str = "gemini";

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
}

fn default_true() -> bool {
    true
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
        }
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
        }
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
        for key in &keys {
            let Some(b) = self.bucket(key) else { continue };
            if !b.eligible && e.eligible {
                e.eligible = false;
                e.reason = Some(
                    b.ineligible_reason
                        .clone()
                        .unwrap_or_else(|| format!("INELIGIBLE:{key}")),
                );
            }
            e.remaining_pct = e.remaining_pct.min(b.remaining_at(now));
            if b.exhausted_at(now) {
                if key.kind.is_short_window() {
                    short_exhausted = true;
                } else {
                    long_exhausted = true;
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
    pub buckets: Vec<BucketKey>,
}

/// `(provider, model, available buckets) -> buckets drawn`.
pub fn resolve_buckets(
    provider: SubscriptionProvider,
    model: &str,
    available: &[QuotaBucket],
) -> Vec<BucketKey> {
    let has = |k: &BucketKey| available.iter().any(|b| &b.key == k);
    let model_l = model.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut push = |k: BucketKey| {
        if has(&k) && !out.contains(&k) {
            out.push(k);
        }
    };
    match provider {
        SubscriptionProvider::Antigravity => {
            let mut fam = antigravity_family(model);
            // Google currently meters every Gemini model in one `gemini` group;
            // an account that reports no `gemini_argon` window draws flagship
            // Gemini models from `gemini` instead.
            if fam == ANTIGRAVITY_GEMINI_ARGON
                && !available.iter().any(|b| {
                    matches!(
                        b.key.kind,
                        BucketKind::FamilyFiveHour | BucketKind::FamilySevenDay
                    ) && b.key.scope.as_deref() == Some(ANTIGRAVITY_GEMINI_ARGON)
                })
            {
                fam = ANTIGRAVITY_GEMINI.to_string();
            }
            push(BucketKey::scoped(BucketKind::FamilyFiveHour, fam.clone()));
            push(BucketKey::scoped(BucketKind::FamilySevenDay, fam));
        }
        _ => {
            push(BucketKey::new(BucketKind::FiveHour));
            push(BucketKey::new(BucketKind::SevenDay));
            push(BucketKey::new(BucketKind::SpendCap));
        }
    }
    // Scoped weekly allowances (e.g. a per-model weekly share) match by substring.
    for b in available {
        if b.key.kind == BucketKind::ScopedWeekly {
            if let Some(scope) = &b.key.scope {
                if model_l.contains(&scope.to_ascii_lowercase()) {
                    push(b.key.clone());
                }
            }
        }
    }
    out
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
                    if resets_at.is_some() {
                        b.resets_at = resets_at;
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
    /// `fallback_until`. Past timestamps are ignored. Accounts the graph has
    /// not polled (or with no bucket for `model`) are left alone.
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
        let b = q.bucket_mut(&chosen)?;
        b.used_pct = 100.0;
        let existing_future = b.resets_at.filter(|r| *r > now);
        b.resets_at = match (existing_future, resets_at) {
            (Some(existing), Some(r)) => Some(existing.max(r)),
            (Some(existing), None) => Some(existing),
            (None, r) => r.or(fallback_until),
        };
        q.updated_at = now;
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
    /// bucket alone.
    ///
    /// A known future reset is kept unless `named_reset` is later; with
    /// neither, the scope is retried in an hour. Past timestamps are ignored.
    pub fn mark_scoped_weekly_exhausted(
        &self,
        account_id: &str,
        provider: SubscriptionProvider,
        scope: &str,
        now: DateTime<Utc>,
        named_reset: Option<DateTime<Utc>>,
    ) {
        let mut g = self.inner.write();
        let q = g
            .entry(account_id.to_string())
            .or_insert_with(|| AccountQuota::new(account_id, provider, now));
        let k = BucketKey::scoped(BucketKind::ScopedWeekly, scope.to_string());
        let named = named_reset.filter(|r| *r > now);
        if q.bucket(&k).is_none() {
            q.buckets.push(QuotaBucket::new(k.clone(), 0.0, None));
        }
        let Some(b) = q.bucket_mut(&k) else {
            return;
        };
        b.used_pct = 100.0;
        let known = b.resets_at.filter(|r| *r > now);
        b.resets_at = match (known, named) {
            (Some(x), Some(y)) => Some(x.max(y)),
            (x, y) => x.or(y).or(Some(now + Duration::hours(1))),
        };
        q.updated_at = now;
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
}
