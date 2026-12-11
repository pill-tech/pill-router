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
        for s in samples {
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

    /// Record a sample unless it duplicates the latest one for that
    /// account/window/family (utilization moved less than one point).
    pub fn push(&mut self, s: CalibrationSample) {
        if s.full_window_usd().is_none() {
            return;
        }
        let q = self
            .samples
            .entry((s.account_id.clone(), s.kind, s.scope.clone()))
            .or_default();
        if let Some(last) = q.back() {
            if (last.utilization_frac - s.utilization_frac).abs() < 0.01 {
                return;
            }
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
}
