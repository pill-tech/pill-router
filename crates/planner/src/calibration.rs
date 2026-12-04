//! Capacity calibration: API-equivalent USD per full 5h / 7d window per plan tier.
//!
//! A sample is "this account spent `spent_usd` of API-equivalent value since its
//! window opened, and the provider reports the window `utilization_frac` full".
//! `spent / utilization_frac` estimates the value of a full window. Per tier we
//! take the median of per-account medians over accounts with at least two
//! samples. Uncalibrated tiers borrow the median `$ / nominal weight` ratio of
//! calibrated tiers; with nothing calibrated we fall back to absolute defaults.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

use pill_router_core::config::AccountConfig;
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKind};
use pill_router_core::usage::UsageRollup;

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
}

/// Absolute fallback when no tier is calibrated (USD per nominal weight unit).
pub const DEFAULT_USD_PER_WEIGHT_7D: f64 = 120.0;
pub const DEFAULT_USD_PER_WEIGHT_5H: f64 = 12.0;
/// Utilization below this is too noisy to calibrate from.
pub const MIN_SAMPLE_UTILIZATION: f64 = 0.05;
/// Samples needed per account before it contributes.
pub const MIN_SAMPLES_PER_ACCOUNT: usize = 2;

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
    pub spent_usd: f64,
    pub utilization_frac: f64,
    pub observed_at: DateTime<Utc>,
}

impl CalibrationSample {
    /// Estimated USD value of a full window, if the sample is usable.
    pub fn full_window_usd(&self) -> Option<f64> {
        (self.utilization_frac >= MIN_SAMPLE_UTILIZATION
            && self.utilization_frac <= 1.5
            && self.spent_usd > 0.0
            && self.spent_usd.is_finite())
        .then(|| self.spent_usd / self.utilization_frac)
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
        // (tier, kind) -> account -> estimates
        let mut grouped: BTreeMap<(String, WindowKind), BTreeMap<String, Vec<f64>>> =
            BTreeMap::new();
        for s in samples {
            if let Some(v) = s.full_window_usd() {
                grouped
                    .entry((s.tier_key.clone(), s.kind))
                    .or_default()
                    .entry(s.account_id.clone())
                    .or_default()
                    .push(v);
            }
        }
        let mut measured = BTreeMap::new();
        for (key, per_account) in grouped {
            let mut account_medians: Vec<f64> = per_account
                .into_values()
                .filter(|v| v.len() >= MIN_SAMPLES_PER_ACCOUNT)
                .filter_map(|mut v| median(&mut v))
                .collect();
            let n = account_medians.len();
            if let Some(m) = median(&mut account_medians) {
                measured.insert(key, (m, n));
            }
        }
        let mut ratio = BTreeMap::new();
        for kind in [WindowKind::FiveHour, WindowKind::SevenDay] {
            let mut ratios: Vec<f64> = measured
                .iter()
                .filter(|((_, k), _)| *k == kind)
                .map(|((t, _), (v, _))| v / nominal_tier_weight(tier_of_key(t)))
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
/// API-equivalent burn since the window opened (`resets_at - window length`).
pub fn derive_samples(
    account: &AccountConfig,
    quota: &AccountQuota,
    usage: &[UsageRollup],
    now: DateTime<Utc>,
) -> Vec<CalibrationSample> {
    let target = format!("acct:{}", account.id);
    let mut out = Vec::new();
    for (bucket_kind, kind) in [
        (BucketKind::FiveHour, WindowKind::FiveHour),
        (BucketKind::SevenDay, WindowKind::SevenDay),
    ] {
        let Some(b) = quota
            .buckets
            .iter()
            .find(|b| b.key.kind == bucket_kind && b.key.scope.is_none())
        else {
            continue;
        };
        let Some(resets_at) = b.resets_at.filter(|r| *r > now) else {
            continue;
        };
        let opened = resets_at - Duration::hours(kind.hours());
        // Rollups are hourly; include the hour containing the window open.
        let opened_hour = pill_router_core::usage::floor_hour(opened);
        let spent: f64 = usage
            .iter()
            .filter(|r| r.target == target && r.hour >= opened_hour && r.hour <= now)
            .map(|r| r.api_equiv_usd)
            .sum();
        out.push(CalibrationSample {
            account_id: account.id.clone(),
            tier_key: tier_key(account.provider, &account.plan_tier),
            kind,
            spent_usd: spent,
            utilization_frac: b.used_pct / 100.0,
            observed_at: now,
        });
    }
    out
}

/// Bounded in-memory sample history kept across planner runs.
#[derive(Debug, Clone, Default)]
pub struct CalibrationHistory {
    samples: BTreeMap<(String, WindowKind), VecDeque<CalibrationSample>>,
    per_key_limit: usize,
}

impl CalibrationHistory {
    pub fn new(per_key_limit: usize) -> Self {
        Self {
            samples: BTreeMap::new(),
            per_key_limit: per_key_limit.max(2),
        }
    }

    /// Record a sample unless it duplicates the latest one for that account/window
    /// (same window, utilization moved less than one point).
    pub fn push(&mut self, s: CalibrationSample) {
        if s.full_window_usd().is_none() {
            return;
        }
        let q = self
            .samples
            .entry((s.account_id.clone(), s.kind))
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
}
