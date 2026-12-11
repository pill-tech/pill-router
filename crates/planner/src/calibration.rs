//! Capacity calibration: API-equivalent USD per full 5h / 7d window per plan tier.
//!
//! A sample is "this account spent `spent_usd` of API-equivalent value since its
//! window opened, and the provider reports the window `utilization_frac` full".
//! `spent / utilization_frac` estimates the value of a full window. Per tier we
//! take the median of per-account medians over accounts with at least two
//! samples. Uncalibrated tiers borrow the median `$ / nominal weight` ratio of
//! calibrated account-wide tiers; with nothing calibrated we fall back to
//! absolute defaults.
//!
//! Per-family windows (Antigravity) count per account and family, and never
//! feed the borrowed ratio. A sample that values a full window at a tiny share
//! of its plan's default size is rejected: a stray recorded prompt on a window
//! used mostly outside the router must not collapse the tier's capacity.
//!
//! Readings from the same window are incremental: once a reading is kept, a
//! later one at higher utilization counts only if the router recorded enough
//! new value since then to pass the same floor for the extra share. Use that
//! the router never sees (direct token leases) raises utilization with no new
//! recorded value, and must not drag the tier's capacity down.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use pill_router_core::config::AccountConfig;
use pill_router_core::pricing::rollup_value_usd;
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKind, QuotaBucket, resolve_buckets};
use pill_router_core::usage::{UsageRollup, floor_hour};

/// Window kind being calibrated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    FiveHour,
    SevenDay,
}

impl WindowKind {
    pub fn hours(&self) -> i64 {
        match self {
            WindowKind::FiveHour => 5,
            WindowKind::SevenDay => 168,
        }
    }

    /// The window a quota bucket measures (`None` for scoped allowances and spend caps).
    pub fn of_bucket(kind: BucketKind) -> Option<Self> {
        match kind {
            BucketKind::FiveHour | BucketKind::FamilyFiveHour => Some(WindowKind::FiveHour),
            BucketKind::SevenDay | BucketKind::FamilySevenDay => Some(WindowKind::SevenDay),
            BucketKind::ScopedWeekly | BucketKind::SpendCap => None,
        }
    }
}

/// Absolute fallback when no tier is calibrated (USD per nominal weight unit).
pub const DEFAULT_USD_PER_WEIGHT_7D: f64 = 120.0;
pub const DEFAULT_USD_PER_WEIGHT_5H: f64 = 12.0;
/// Utilization below this is too noisy to calibrate from.
pub const MIN_SAMPLE_UTILIZATION: f64 = 0.05;
/// Samples needed per account (and family) before it contributes.
pub const MIN_SAMPLES_PER_ACCOUNT: usize = 2;
/// A sample valuing a full window below this share of the tier's default
/// window value is implausible (usage mostly outside the router) and ignored.
pub const MIN_CALIBRATION_NOMINAL_SHARE: f64 = 0.05;
/// A bucket whose reset is further away than its window length plus this
/// carries a longer window's reset and is not read as that window.
pub const RESET_HORIZON_TOLERANCE_HOURS: f64 = 0.25;
/// Shortest window age used to read a 5h window's burn rate.
pub const MIN_OBSERVED_ELAPSED_HOURS_5H: f64 = 1.0;
/// Shortest window age used to read a weekly window's burn rate, so a burst
/// right after a weekly reset is not projected over the whole week.
pub const MIN_OBSERVED_ELAPSED_HOURS_7D: f64 = 6.0;
/// Two readings whose windows opened within this many seconds of each other
/// read the same window (providers jitter `resets_at` between polls).
pub const SAME_WINDOW_TOLERANCE_SECS: i64 = 1800;

/// Whether two window open times name the same window
/// ([`SAME_WINDOW_TOLERANCE_SECS`]).
pub fn same_window(a: DateTime<Utc>, b: DateTime<Utc>) -> bool {
    (a - b).num_seconds().abs() <= SAME_WINDOW_TOLERANCE_SECS
}

/// Default (uncalibrated) USD value of one full window for a tier.
pub fn nominal_window_usd(tier_key: &str, kind: WindowKind) -> f64 {
    nominal_tier_weight(tier_of_key(tier_key))
        * match kind {
            WindowKind::FiveHour => DEFAULT_USD_PER_WEIGHT_5H,
            WindowKind::SevenDay => DEFAULT_USD_PER_WEIGHT_7D,
        }
}

/// A quota window as read from one snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ActiveWindow {
    pub kind: WindowKind,
    /// When the window opened (`resets_at - window length`).
    pub opened: DateTime<Utc>,
    /// When the snapshot was taken.
    pub at: DateTime<Utc>,
    /// Share used at `at`, 0..=1.
    pub used_frac: f64,
}

/// The window `bucket` measured in a snapshot taken at `snapshot` (read at
/// `now`; a snapshot from the future counts as taken `now`). `None` when the
/// bucket is ineligible, is not a 5h / 7d window, has no reset after the
/// snapshot, resets further away than one window (plus
/// [`RESET_HORIZON_TOLERANCE_HOURS`]), or the snapshot is older than one
/// window.
pub fn active_window(
    bucket: &QuotaBucket,
    snapshot: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<ActiveWindow> {
    if !bucket.eligible {
        return None;
    }
    let kind = WindowKind::of_bucket(bucket.key.kind)?;
    let at = snapshot.min(now);
    let period = Duration::hours(kind.hours());
    if now - at > period {
        return None;
    }
    let resets_at = bucket.resets_at.filter(|r| *r > at)?;
    let left_h = (resets_at - at).num_seconds() as f64 / 3600.0;
    if left_h > kind.hours() as f64 + RESET_HORIZON_TOLERANCE_HOURS {
        return None;
    }
    let used = bucket.used_pct / 100.0;
    Some(ActiveWindow {
        kind,
        opened: resets_at - period,
        at,
        used_frac: if used.is_finite() {
            used.clamp(0.0, 1.0)
        } else {
            0.0
        },
    })
}

impl ActiveWindow {
    /// Window age at the snapshot, at least the kind's minimum and at most
    /// the window length.
    pub fn elapsed_hours(&self) -> f64 {
        let min = match self.kind {
            WindowKind::FiveHour => MIN_OBSERVED_ELAPSED_HOURS_5H,
            WindowKind::SevenDay => MIN_OBSERVED_ELAPSED_HOURS_7D,
        };
        let age = (self.at - self.opened).num_seconds() as f64 / 3600.0;
        age.clamp(min, self.kind.hours() as f64)
    }

    /// API-equivalent value the router recorded for `account` in this window
    /// on `bucket`: rows from the hour the window opened up to the snapshot,
    /// whose model draws from `bucket` ([`resolve_buckets`], the router's own
    /// mapping).
    pub fn recorded_usd(
        &self,
        account: &AccountConfig,
        quota: &AccountQuota,
        bucket: &QuotaBucket,
        usage: &[UsageRollup],
    ) -> f64 {
        let target = format!("acct:{}", account.id);
        let opened_hour = floor_hour(self.opened);
        usage
            .iter()
            .filter(|r| r.target == target && r.hour >= opened_hour && r.hour <= self.at)
            .filter(|r| {
                resolve_buckets(account.provider, &r.model, &quota.buckets).contains(&bucket.key)
            })
            .map(rollup_value_usd)
            .sum()
    }
}

/// Nominal relative size of a plan tier (pro / plus = 1).
pub fn nominal_tier_weight(tier: &str) -> f64 {
    let t = tier.trim().to_ascii_lowercase().replace('-', "_");
    match t.as_str() {
        "free" => 0.2,
        "" | "pro" | "plus" | "standard" | "individual" => 1.0,
        "team" => 1.5,
        "business" | "enterprise" => 2.0,
        "max_5x" | "max5x" | "max" => 5.0,
        "max_20x" | "max20x" => 20.0,
        "ultra" => 10.0,
        other => {
            // `<n>x` style tiers, e.g. "10x".
            other
                .trim_end_matches('x')
                .rsplit('_')
                .next()
                .and_then(|n| n.parse::<f64>().ok())
                .filter(|n| *n > 0.0)
                .unwrap_or(1.0)
        }
    }
}

/// Calibration key: tiers are provider specific ("pro" differs across vendors).
pub fn tier_key(provider: SubscriptionProvider, tier: &str) -> String {
    let t = if tier.trim().is_empty() {
        "default"
    } else {
        tier.trim()
    };
    format!("{}:{}", provider.as_str(), t.to_ascii_lowercase())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibrationSample {
    pub account_id: String,
    pub tier_key: String,
    pub kind: WindowKind,
    /// Quota family the sample was read from (Antigravity), `None` for the
    /// account-wide window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub spent_usd: f64,
    pub utilization_frac: f64,
    pub observed_at: DateTime<Utc>,
    /// When the window the reading was taken in opened; `None` for readings
    /// recorded before windows were tracked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_opened: Option<DateTime<Utc>>,
}

impl CalibrationSample {
    /// Estimated USD value of a full window, if the sample is usable: enough
    /// utilization to read, and not implausibly small for the tier
    /// ([`MIN_CALIBRATION_NOMINAL_SHARE`]).
    pub fn full_window_usd(&self) -> Option<f64> {
        (self.utilization_frac >= MIN_SAMPLE_UTILIZATION
            && self.utilization_frac <= 1.5
            && self.spent_usd > 0.0
            && self.spent_usd.is_finite())
        .then(|| self.spent_usd / self.utilization_frac)
        .filter(|v| {
            *v >= MIN_CALIBRATION_NOMINAL_SHARE * nominal_window_usd(&self.tier_key, self.kind)
        })
    }

    /// Whether both readings name a known window and it is the same one.
    pub fn in_same_window(&self, other: &CalibrationSample) -> bool {
        matches!(
            (self.window_opened, other.window_opened),
            (Some(a), Some(b)) if same_window(a, b)
        )
    }

    /// Whether `other` repeats this reading: same account, window kind and
    /// family, utilization within one point, and not from a different window
    /// (readings without a known window compare on utilization alone).
    pub fn same_observation(&self, other: &CalibrationSample) -> bool {
        let different_window = matches!(
            (self.window_opened, other.window_opened),
            (Some(a), Some(b)) if !same_window(a, b)
        );
        self.account_id == other.account_id
            && self.kind == other.kind
            && self.scope == other.scope
            && (self.utilization_frac - other.utilization_frac).abs() < 0.01
            && !different_window
    }

    /// Whether this reading, later in the same window than `prev` (the last
    /// kept reading) at higher utilization, is explained by value the router
    /// recorded since `prev`: the new value must pass the calibration floor
    /// ([`MIN_CALIBRATION_NOMINAL_SHARE`]) for the extra share used.
    /// Readings at or below `prev`'s utilization are not judged here.
    pub fn incremental_spend_ok(&self, prev: &CalibrationSample) -> bool {
        let delta_util = self.utilization_frac - prev.utilization_frac;
        if delta_util.is_nan() || delta_util <= 0.0 {
            return true;
        }
        let delta_spent = (self.spent_usd - prev.spent_usd).max(0.0);
        delta_spent > 0.0
            && delta_spent
                >= delta_util
                    * MIN_CALIBRATION_NOMINAL_SHARE
                    * nominal_window_usd(&self.tier_key, self.kind)
    }

    /// Whether this reading counts after `prev`, the last kept reading of its
    /// account, window kind and family: it does not repeat `prev`
    /// ([`Self::same_observation`]) and, in the same window, any rise is
    /// explained by value recorded since ([`Self::incremental_spend_ok`]).
    /// The one rule [`CalibrationHistory::push`] and calibration both use.
    pub fn counts_after(&self, prev: &CalibrationSample) -> bool {
        !prev.same_observation(self)
            && (!prev.in_same_window(self) || self.incremental_spend_ok(prev))
    }
}

/// How a tier's capacity was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationSource {
    Measured,
    Borrowed,
    Nominal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TierCalibration {
    pub tier_key: String,
    pub kind: WindowKind,
    pub usd_per_window: f64,
    pub source: CalibrationSource,
    pub accounts: usize,
}

/// Calibrated capacities keyed by `(tier_key, kind)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Calibration {
    measured: BTreeMap<(String, WindowKind), (f64, usize)>,
    ratio: BTreeMap<WindowKind, f64>,
}

pub fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = values.len();
    Some(if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    })
}

fn tier_of_key(key: &str) -> &str {
    key.split_once(':').map(|(_, t)| t).unwrap_or(key)
}

impl Calibration {
    pub fn from_samples(samples: &[CalibrationSample]) -> Self {
        // (tier, kind) -> (account, family) -> estimates
        type Groups = BTreeMap<(String, Option<String>), Vec<f64>>;
        let mut grouped: BTreeMap<(String, WindowKind), Groups> = BTreeMap::new();
        for s in kept_samples(samples) {
            if let Some(v) = s.full_window_usd() {
                grouped
                    .entry((s.tier_key.clone(), s.kind))
                    .or_default()
                    .entry((s.account_id.clone(), s.scope.clone()))
                    .or_default()
                    .push(v);
            }
        }
        let mut measured = BTreeMap::new();
        // Account-wide measurements only: per-family windows are a different
        // unit and must not set the ratio other providers borrow.
        let mut account_wide: BTreeMap<(String, WindowKind), f64> = BTreeMap::new();
        for (key, groups) in grouped {
            let mut medians = Vec::new();
            let mut unscoped = Vec::new();
            let mut accounts = BTreeSet::new();
            for ((account, scope), mut v) in groups {
                if v.len() < MIN_SAMPLES_PER_ACCOUNT {
                    continue;
                }
                let Some(m) = median(&mut v) else {
                    continue;
                };
                accounts.insert(account);
                if scope.is_none() {
                    unscoped.push(m);
                }
                medians.push(m);
            }
            if let Some(m) = median(&mut medians) {
                measured.insert(key.clone(), (m, accounts.len()));
            }
            if let Some(m) = median(&mut unscoped) {
                account_wide.insert(key, m);
            }
        }
        let mut ratio = BTreeMap::new();
        for kind in [WindowKind::FiveHour, WindowKind::SevenDay] {
            let mut ratios: Vec<f64> = account_wide
                .iter()
                .filter(|((_, k), _)| *k == kind)
                .map(|((t, _), v)| v / nominal_tier_weight(tier_of_key(t)))
                .collect();
            if let Some(r) = median(&mut ratios) {
                ratio.insert(kind, r);
            }
        }
        Self { measured, ratio }
    }

    /// USD value of one full window for this tier.
    pub fn capacity(&self, tier_key: &str, kind: WindowKind) -> TierCalibration {
        if let Some((v, n)) = self.measured.get(&(tier_key.to_string(), kind)) {
            return TierCalibration {
                tier_key: tier_key.to_string(),
                kind,
                usd_per_window: *v,
                source: CalibrationSource::Measured,
                accounts: *n,
            };
        }
        let weight = nominal_tier_weight(tier_of_key(tier_key));
        match self.ratio.get(&kind) {
            Some(r) => TierCalibration {
                tier_key: tier_key.to_string(),
                kind,
                usd_per_window: r * weight,
                source: CalibrationSource::Borrowed,
                accounts: 0,
            },
            None => TierCalibration {
                tier_key: tier_key.to_string(),
                kind,
                usd_per_window: weight
                    * match kind {
                        WindowKind::FiveHour => DEFAULT_USD_PER_WEIGHT_5H,
                        WindowKind::SevenDay => DEFAULT_USD_PER_WEIGHT_7D,
                    },
                source: CalibrationSource::Nominal,
                accounts: 0,
            },
        }
    }

    pub fn account_capacity(&self, account: &AccountConfig, kind: WindowKind) -> f64 {
        self.capacity(&tier_key(account.provider, &account.plan_tier), kind)
            .usd_per_window
    }
}

/// The readings calibration may use. Readings without a known window are all
/// kept (older behavior). Readings with one are grouped per account, window
/// kind, family and window, walked in the order they were taken
/// (`(observed_at, utilization_frac)`), and kept by the rule
/// [`CalibrationHistory::push`] uses: each must
/// [`CalibrationSample::counts_after`] the last kept one. A repeat is
/// dropped, a rise counts only with enough value recorded since, and a drop
/// (a redemption that keeps the window's clock) is kept without discarding
/// the readings before it.
fn kept_samples(samples: &[CalibrationSample]) -> Vec<&CalibrationSample> {
    type Lane = (String, String, WindowKind, Option<String>);
    let mut out = Vec::new();
    let mut lanes: BTreeMap<Lane, Vec<&CalibrationSample>> = BTreeMap::new();
    for s in samples {
        if s.window_opened.is_none() {
            out.push(s);
        } else if s.full_window_usd().is_some() {
            lanes
                .entry((
                    s.tier_key.clone(),
                    s.account_id.clone(),
                    s.kind,
                    s.scope.clone(),
                ))
                .or_default()
                .push(s);
        }
    }
    for (_, mut lane) in lanes {
        lane.sort_by_key(|s| s.window_opened);
        // Split into windows: a reading opens a new window when it is not
        // within the tolerance of the first reading of the current one.
        let mut windows: Vec<Vec<&CalibrationSample>> = Vec::new();
        for s in lane {
            match windows.last_mut() {
                Some(w) if w[0].in_same_window(s) => w.push(s),
                _ => windows.push(vec![s]),
            }
        }
        for mut w in windows {
            w.sort_by(|a, b| {
                a.observed_at.cmp(&b.observed_at).then(
                    a.utilization_frac
                        .partial_cmp(&b.utilization_frac)
                        .unwrap_or(std::cmp::Ordering::Equal),
                )
            });
            let mut prev: Option<&CalibrationSample> = None;
            for s in w {
                if prev.is_none_or(|p| s.counts_after(p)) {
                    out.push(s);
                    prev = Some(s);
                }
            }
        }
    }
    out
}

/// Derive one sample per window kind from an account's live quota and its
/// API-equivalent burn since the window opened (`resets_at - window length`),
/// both as of the quota snapshot ([`active_window`]).
///
/// Accounts with per-family windows (Antigravity) give one sample per family
/// and window, counting the rows whose model draws from that family's bucket
/// ([`resolve_buckets`]). Rows recorded without a value are valued at
/// reference prices from their tokens.
pub fn derive_samples(
    account: &AccountConfig,
    quota: &AccountQuota,
    usage: &[UsageRollup],
    now: DateTime<Utc>,
) -> Vec<CalibrationSample> {
    let mut out = Vec::new();
    for (bucket_kind, family_kind, kind) in [
        (
            BucketKind::FiveHour,
            BucketKind::FamilyFiveHour,
            WindowKind::FiveHour,
        ),
        (
            BucketKind::SevenDay,
            BucketKind::FamilySevenDay,
            WindowKind::SevenDay,
        ),
    ] {
        let mut buckets: Vec<_> = quota
            .buckets
            .iter()
            .filter(|b| b.key.kind == bucket_kind && b.key.scope.is_none())
            .take(1)
            .collect();
        if buckets.is_empty() {
            buckets = quota
                .buckets
                .iter()
                .filter(|b| b.key.kind == family_kind && b.key.scope.is_some())
                .collect();
        }
        for b in buckets {
            let Some(w) = active_window(b, quota.updated_at, now) else {
                continue;
            };
            out.push(CalibrationSample {
                account_id: account.id.clone(),
                tier_key: tier_key(account.provider, &account.plan_tier),
                kind,
                scope: b.key.scope.clone(),
                spent_usd: w.recorded_usd(account, quota, b, usage),
                utilization_frac: b.used_pct / 100.0,
                observed_at: now,
                window_opened: Some(w.opened),
            });
        }
    }
    out
}

/// Bounded in-memory sample history kept across planner runs.
#[derive(Debug, Clone, Default)]
pub struct CalibrationHistory {
    samples: BTreeMap<(String, WindowKind, Option<String>), VecDeque<CalibrationSample>>,
    per_key_limit: usize,
}

impl CalibrationHistory {
    pub fn new(per_key_limit: usize) -> Self {
        Self {
            samples: BTreeMap::new(),
            per_key_limit: per_key_limit.max(2),
        }
    }

    /// Record a sample unless it does not count after the latest one for
    /// that account/window/family ([`CalibrationSample::counts_after`]): it
    /// repeats it, or rises in the same window without the router recording
    /// enough new value since.
    /// A rejected rise leaves the latest sample in place, so a reading that
    /// briefly ran ahead of recorded value counts once the value catches up.
    pub fn push(&mut self, s: CalibrationSample) {
        if s.full_window_usd().is_none() {
            return;
        }
        let q = self
            .samples
            .entry((s.account_id.clone(), s.kind, s.scope.clone()))
            .or_default();
        if q.back().is_some_and(|last| !s.counts_after(last)) {
            return;
        }
        q.push_back(s);
        while q.len() > self.per_key_limit {
            q.pop_front();
        }
    }

    pub fn all(&self) -> Vec<CalibrationSample> {
        self.samples
            .values()
            .flat_map(|q| q.iter().cloned())
            .collect()
    }

    pub fn calibration(&self) -> Calibration {
        Calibration::from_samples(&self.all())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::quota::{BucketKey, QuotaBucket};

    fn s(acct: &str, tier: &str, kind: WindowKind, spent: f64, util: f64) -> CalibrationSample {
        CalibrationSample {
            account_id: acct.into(),
            tier_key: tier.into(),
            kind,
            scope: None,
            spent_usd: spent,
            utilization_frac: util,
            observed_at: Utc::now(),
            window_opened: None,
        }
    }

    #[test]
    fn median_of_account_medians_requires_two_samples() {
        let t = "claude_code:max_20x";
        let samples = vec![
            // acct a: 1000, 1200 -> median 1100
            s("a", t, WindowKind::SevenDay, 500.0, 0.5),
            s("a", t, WindowKind::SevenDay, 600.0, 0.5),
            // acct b: 2000, 2000, 1800 -> 2000
            s("b", t, WindowKind::SevenDay, 200.0, 0.1),
            s("b", t, WindowKind::SevenDay, 1000.0, 0.5),
            s("b", t, WindowKind::SevenDay, 900.0, 0.5),
            // acct c: one sample only -> ignored
            s("c", t, WindowKind::SevenDay, 9000.0, 0.5),
            // noisy sample ignored
            s("a", t, WindowKind::SevenDay, 1.0, 0.01),
        ];
        let cal = Calibration::from_samples(&samples);
        let c = cal.capacity(t, WindowKind::SevenDay);
        assert_eq!(c.source, CalibrationSource::Measured);
        assert_eq!(c.accounts, 2);
        assert!(
            (c.usd_per_window - 1550.0).abs() < 1e-9,
            "{}",
            c.usd_per_window
        );
    }

    #[test]
    fn uncalibrated_tier_borrows_ratio() {
        let samples = vec![
            s(
                "a",
                "claude_code:max_20x",
                WindowKind::SevenDay,
                1000.0,
                0.5,
            ),
            s(
                "a",
                "claude_code:max_20x",
                WindowKind::SevenDay,
                1000.0,
                0.5,
            ),
        ];
        let cal = Calibration::from_samples(&samples);
        // 2000 / weight 20 = 100 per weight unit; max_5x -> 500
        let c = cal.capacity("claude_code:max_5x", WindowKind::SevenDay);
        assert_eq!(c.source, CalibrationSource::Borrowed);
        assert!((c.usd_per_window - 500.0).abs() < 1e-9);
        // 5h has nothing calibrated -> nominal default
        let n = cal.capacity("claude_code:pro", WindowKind::FiveHour);
        assert_eq!(n.source, CalibrationSource::Nominal);
        assert!((n.usd_per_window - DEFAULT_USD_PER_WEIGHT_5H).abs() < 1e-9);
    }

    #[test]
    fn tier_weights() {
        assert_eq!(nominal_tier_weight("max_20x"), 20.0);
        assert_eq!(nominal_tier_weight("Max-5x"), 5.0);
        assert_eq!(nominal_tier_weight("10x"), 10.0);
        assert_eq!(nominal_tier_weight("mystery"), 1.0);
    }

    #[test]
    fn derive_samples_from_quota_and_rollups() {
        let now = DateTime::parse_from_rfc3339("2026-12-04T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let acct = AccountConfig {
            id: "a".into(),
            provider: SubscriptionProvider::ClaudeCode,
            label: String::new(),
            enabled: true,
            http_oauth_enabled: false,
            plan_tier: "max_5x".into(),
            priority: 0,
            weight: 1,
        };
        let mut q = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, now);
        // 7d window opened 2 days ago
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            25.0,
            Some(now + Duration::days(5)),
        ));
        let mk = |h: i64, usd: f64, target: &str| UsageRollup {
            hour: now - Duration::hours(h),
            model: "m".into(),
            target: target.into(),
            api_equiv_usd: usd,
            ..Default::default()
        };
        let usage = vec![
            mk(1, 40.0, "acct:a"),
            mk(30, 60.0, "acct:a"),
            mk(100, 999.0, "acct:a"),
            mk(2, 7.0, "acct:b"),
        ];
        let samples = derive_samples(&acct, &q, &usage, now);
        assert_eq!(samples.len(), 1);
        assert!((samples[0].spent_usd - 100.0).abs() < 1e-9);
        assert!((samples[0].full_window_usd().unwrap() - 400.0).abs() < 1e-9);
        let mut hist = CalibrationHistory::new(8);
        hist.push(samples[0].clone());
        hist.push(samples[0].clone()); // duplicate ignored
        assert_eq!(hist.all().len(), 1);
    }
    #[test]
    fn family_windows_give_per_family_samples_from_token_rows() {
        let now = DateTime::parse_from_rfc3339("2026-12-04T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let acct = AccountConfig {
            id: "ag".into(),
            provider: SubscriptionProvider::Antigravity,
            label: String::new(),
            enabled: true,
            http_oauth_enabled: false,
            plan_tier: "pro".into(),
            priority: 0,
            weight: 1,
        };
        let mut q = AccountQuota::new("ag", SubscriptionProvider::Antigravity, now);
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "claude_gpt"),
            20.0,
            Some(now + Duration::days(5)),
        ));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
            50.0,
            Some(now + Duration::hours(3)),
        ));
        // Token-only rows (no recorded value), one per family.
        let mk = |h: i64, model: &str| UsageRollup {
            hour: now - Duration::hours(h),
            model: model.into(),
            target: "acct:ag".into(),
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            ..Default::default()
        };
        let usage = vec![mk(1, "claude-sonnet-5-5"), mk(1, "gemini-4-flash")];
        let samples = derive_samples(&acct, &q, &usage, now);
        assert_eq!(samples.len(), 2);
        let week = samples
            .iter()
            .find(|s| s.kind == WindowKind::SevenDay)
            .unwrap();
        assert_eq!(week.scope.as_deref(), Some("claude_gpt"));
        assert!((week.spent_usd - rollup_value_usd(&usage[0])).abs() < 1e-9);
        assert!(week.full_window_usd().unwrap() > 0.0);
        let five = samples
            .iter()
            .find(|s| s.kind == WindowKind::FiveHour)
            .unwrap();
        assert_eq!(five.scope.as_deref(), Some("gemini"));
        assert!((five.spent_usd - rollup_value_usd(&usage[1])).abs() < 1e-9);

        // Families are kept apart in the history.
        let mut hist = CalibrationHistory::new(8);
        let mut other = week.clone();
        other.scope = Some("gemini_argon".into());
        hist.push(week.clone());
        hist.push(other);
        assert_eq!(hist.all().len(), 2);
    }
    #[test]
    fn families_count_separately_and_never_set_the_borrowed_ratio() {
        let t = "antigravity:pro";
        let fam = |acct: &str, scope: &str, spent: f64| CalibrationSample {
            scope: Some(scope.into()),
            ..s(acct, t, WindowKind::SevenDay, spent, 0.5)
        };
        // One snapshot, two families: one reading each, so not measured.
        let one = vec![fam("ag", "claude_gpt", 40.0), fam("ag", "gemini", 30.0)];
        let cal = Calibration::from_samples(&one);
        assert_eq!(
            cal.capacity(t, WindowKind::SevenDay).source,
            CalibrationSource::Nominal
        );

        // Two readings per family: measured, from one account.
        let mut two = one.clone();
        two.push(fam("ag", "claude_gpt", 44.0));
        two.push(fam("ag", "gemini", 32.0));
        let cal = Calibration::from_samples(&two);
        let c = cal.capacity(t, WindowKind::SevenDay);
        assert_eq!(c.source, CalibrationSource::Measured);
        assert_eq!(c.accounts, 1);
        // Family windows do not set what other providers borrow.
        let codex = cal.capacity("codex:pro", WindowKind::SevenDay);
        assert_eq!(codex.source, CalibrationSource::Nominal);
        assert!((codex.usd_per_window - DEFAULT_USD_PER_WEIGHT_7D).abs() < 1e-9);

        // An account-wide measured tier still lends its ratio.
        two.push(s(
            "cc",
            "claude_code:max_5x",
            WindowKind::SevenDay,
            400.0,
            0.5,
        ));
        two.push(s(
            "cc",
            "claude_code:max_5x",
            WindowKind::SevenDay,
            400.0,
            0.5,
        ));
        let cal = Calibration::from_samples(&two);
        let codex = cal.capacity("codex:pro", WindowKind::SevenDay);
        assert_eq!(codex.source, CalibrationSource::Borrowed);
        assert!((codex.usd_per_window - 800.0 / 5.0).abs() < 1e-9);
    }

    #[test]
    fn implausibly_small_samples_are_ignored() {
        // $1 of recorded use for a 50%-used pro week is under 5% of $120.
        let tiny = s("a", "claude_code:pro", WindowKind::SevenDay, 1.0, 0.5);
        assert_eq!(tiny.full_window_usd(), None);
        let ok = s("a", "claude_code:pro", WindowKind::SevenDay, 4.0, 0.5);
        assert_eq!(ok.full_window_usd(), Some(8.0));
        let mut hist = CalibrationHistory::new(8);
        hist.push(tiny);
        assert!(hist.all().is_empty());
    }

    fn opened() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-05T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    /// A pro weekly reading taken in the window that opened at `opened`.
    fn w(spent: f64, util: f64, opened: DateTime<Utc>) -> CalibrationSample {
        CalibrationSample {
            window_opened: Some(opened),
            observed_at: opened + Duration::minutes((util * 10_000.0) as i64),
            ..s("a", "claude_code:pro", WindowKind::SevenDay, spent, util)
        }
    }

    /// 32 readings from 5% to 50% used with the same $3.50 recorded.
    fn flat(opened: DateTime<Utc>) -> Vec<CalibrationSample> {
        (0..32)
            .map(|i| w(3.50, 0.05 + i as f64 * 0.45 / 31.0, opened))
            .collect()
    }

    #[test]
    fn readings_from_different_windows_are_never_the_same_observation() {
        let t = opened();
        assert!(same_window(
            t,
            t + Duration::seconds(SAME_WINDOW_TOLERANCE_SECS)
        ));
        assert!(!same_window(
            t,
            t - Duration::seconds(SAME_WINDOW_TOLERANCE_SECS + 1)
        ));
        let a = w(36.0, 0.30, t);
        // Same utilization, window jittered by ten minutes: a repeat.
        assert!(a.same_observation(&w(36.0, 0.305, t + Duration::minutes(10))));
        // Same utilization a week later: a new window, not a repeat.
        assert!(!a.same_observation(&w(36.0, 0.30, t + Duration::days(7))));
        // Without a known window, utilization alone decides (older readings).
        let legacy = s("a", "claude_code:pro", WindowKind::SevenDay, 36.0, 0.30);
        assert!(a.same_observation(&legacy));
        assert!(legacy.same_observation(&a));
    }

    #[test]
    fn history_keeps_only_rises_the_router_recorded() {
        let t = opened();
        // Lease-driven rise from 5% to 50% with nothing more recorded.
        let mut hist = CalibrationHistory::new(32);
        for r in flat(t) {
            hist.push(r);
        }
        assert_eq!(hist.all().len(), 1, "{:?}", hist.all());
        assert_eq!(hist.all()[0].utilization_frac, 0.05);
        let c = hist
            .calibration()
            .capacity("claude_code:pro", WindowKind::SevenDay);
        assert_eq!(c.source, CalibrationSource::Nominal);
        assert_eq!(c.usd_per_window, 120.0);

        // A reading briefly ahead of recorded value is skipped, and the next
        // one is judged against the last kept reading, so it heals.
        let mut hist = CalibrationHistory::new(32);
        hist.push(w(24.0, 0.20, t));
        hist.push(w(24.0, 0.22, t));
        assert_eq!(hist.all().len(), 1);
        hist.push(w(30.0, 0.25, t));
        let kept: Vec<f64> = hist.all().iter().map(|r| r.utilization_frac).collect();
        assert_eq!(kept, vec![0.20, 0.25]);
        let c = hist
            .calibration()
            .capacity("claude_code:pro", WindowKind::SevenDay);
        assert_eq!(c.source, CalibrationSource::Measured);
        assert!(
            (c.usd_per_window - 120.0).abs() < 1e-9,
            "{}",
            c.usd_per_window
        );

        // The next window starts fresh: the same utilization and value is a
        // new reading, with no rise to judge against the old window.
        let next = t + Duration::days(7);
        hist.push(w(30.0, 0.25, next));
        assert_eq!(hist.all().len(), 3);
        assert_eq!(hist.all()[2].window_opened, Some(next));
    }

    #[test]
    fn calibration_applies_the_same_window_guard() {
        let t = opened();
        // 32 flat readings, in any order: only the first counts.
        let mut readings = flat(t);
        readings.reverse();
        let c =
            Calibration::from_samples(&readings).capacity("claude_code:pro", WindowKind::SevenDay);
        assert_eq!(c.source, CalibrationSource::Nominal);
        assert_eq!(c.usd_per_window, 120.0);

        // The same readings without a known window keep the older behavior,
        // which is what dragged capacity toward ~$11.
        let legacy: Vec<_> = readings
            .iter()
            .cloned()
            .map(|r| CalibrationSample {
                window_opened: None,
                ..r
            })
            .collect();
        let c =
            Calibration::from_samples(&legacy).capacity("claude_code:pro", WindowKind::SevenDay);
        assert_eq!(c.source, CalibrationSource::Measured);
        assert!(c.usd_per_window < 20.0, "{}", c.usd_per_window);

        // Proportional value (true size $100) is measured as is; a repeat at
        // the same utilization is dropped without dividing by zero.
        let metered = vec![
            w(80.0, 0.80, t),
            w(50.0, 0.50, t),
            w(50.0, 0.50, t),
            w(30.0, 0.30, t),
            w(10.0, 0.10, t),
        ];
        let c =
            Calibration::from_samples(&metered).capacity("claude_code:pro", WindowKind::SevenDay);
        assert_eq!(c.source, CalibrationSource::Measured);
        assert!(
            (c.usd_per_window - 100.0).abs() < 1e-9,
            "{}",
            c.usd_per_window
        );
        assert_eq!(kept_samples(&metered).len(), 4);

        // Each window is judged on its own: two windows with one flat
        // reading each are two readings.
        let two = vec![w(36.0, 0.30, t), w(36.0, 0.30, t + Duration::days(7))];
        let c = Calibration::from_samples(&two).capacity("claude_code:pro", WindowKind::SevenDay);
        assert_eq!(c.source, CalibrationSource::Measured);
        assert!(
            (c.usd_per_window - 120.0).abs() < 1e-9,
            "{}",
            c.usd_per_window
        );
    }

    #[test]
    fn a_drop_inside_a_window_keeps_the_readings_before_it() {
        let t = opened();
        // True size $100, then a redemption that keeps the window's clock:
        // use falls to 5% while recorded value keeps counting from the open.
        let at = |spent: f64, util: f64, hours: i64| CalibrationSample {
            observed_at: t + Duration::hours(hours),
            ..w(spent, util, t)
        };
        let readings = vec![
            at(10.0, 0.10, 10),
            at(30.0, 0.30, 20),
            at(50.0, 0.50, 30),
            at(80.0, 0.80, 40),
            at(85.0, 0.05, 50),
            at(90.0, 0.10, 60),
        ];
        let utils = |kept: Vec<&CalibrationSample>| -> Vec<f64> {
            kept.iter().map(|r| r.utilization_frac).collect()
        };
        assert_eq!(
            utils(kept_samples(&readings)),
            vec![0.10, 0.30, 0.50, 0.80, 0.05, 0.10]
        );
        let measured = |samples: &[CalibrationSample]| {
            Calibration::from_samples(samples).capacity("claude_code:pro", WindowKind::SevenDay)
        };
        let c = measured(&readings);
        assert_eq!(c.source, CalibrationSource::Measured);
        assert!(
            (c.usd_per_window - 100.0).abs() < 1e-9,
            "{}",
            c.usd_per_window
        );
        // Handed over in any order, the readings are walked as taken.
        let mut shuffled = readings.clone();
        shuffled.reverse();
        shuffled.swap(1, 4);
        assert!((measured(&shuffled).usd_per_window - 100.0).abs() < 1e-9);

        // History keeps the same readings in arrival order.
        let mut hist = CalibrationHistory::new(32);
        for r in readings.iter().cloned() {
            hist.push(r);
        }
        assert_eq!(hist.all(), readings);
        assert!(
            (hist
                .calibration()
                .capacity("claude_code:pro", WindowKind::SevenDay)
                .usd_per_window
                - 100.0)
                .abs()
                < 1e-9
        );

        // 32 flat readings taken at the same instant still keep only one.
        let same_instant: Vec<_> = flat(t)
            .into_iter()
            .rev()
            .map(|r| CalibrationSample {
                observed_at: t,
                ..r
            })
            .collect();
        assert_eq!(kept_samples(&same_instant).len(), 1);
        let c = measured(&same_instant);
        assert_eq!(c.source, CalibrationSource::Nominal);
        assert_eq!(c.usd_per_window, 120.0);
    }

    #[test]
    fn older_json_without_a_window_still_parses() {
        let r = w(36.0, 0.30, opened());
        let mut v = serde_json::to_value(&r).unwrap();
        assert!(v.get("window_opened").is_some());
        v.as_object_mut().unwrap().remove("window_opened");
        let back: CalibrationSample = serde_json::from_value(v).unwrap();
        assert_eq!(back.window_opened, None);
        let legacy = serde_json::to_value(&back).unwrap();
        assert!(legacy.get("window_opened").is_none());
    }
}
