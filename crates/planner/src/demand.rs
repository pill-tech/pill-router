//! Hourly demand forecast.
//!
//! Demand is API-equivalent USD per hour, split into streams by provider and
//! scope (Antigravity quota family, or a scoped weekly allowance such as a
//! single-model weekly share). The base rate blends the last 24h (60%) with the
//! last 7d (40%) and is shaped by the 7-day hour-of-day curve.

use chrono::{DateTime, Duration, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use pill_router_core::config::AccountConfig;
use pill_router_core::provider::{ModelFamily, SubscriptionProvider, antigravity_family};
use pill_router_core::quota::{AccountQuota, BucketKind};
use pill_router_core::usage::UsageRollup;

pub const WEIGHT_24H: f64 = 0.6;
pub const WEIGHT_7D: f64 = 0.4;
/// Distinct non-zero hours needed before an hour-of-day shape is trusted.
pub const MIN_SHAPE_HOURS: usize = 24;
pub const MAX_HORIZON_DAYS: u32 = 30;

/// A demand stream: provider plus optional scope (family or scoped allowance).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StreamKey {
    pub provider: SubscriptionProvider,
    pub scope: Option<String>,
}

impl StreamKey {
    pub fn base(provider: SubscriptionProvider) -> Self {
        Self {
            provider,
            scope: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamDemand {
    pub rate_24h: f64,
    pub rate_7d: f64,
    /// Blended mean USD/h.
    pub base_usd_per_hour: f64,
    /// Hour-of-day multipliers (UTC), mean 1.0.
    pub hour_shape: Vec<f64>,
}

impl StreamDemand {
    pub fn at(&self, t: DateTime<Utc>) -> f64 {
        self.base_usd_per_hour
            * self
                .hour_shape
                .get(t.hour() as usize)
                .copied()
                .unwrap_or(1.0)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DemandProfile {
    pub start: DateTime<Utc>,
    pub horizon_hours: i64,
    pub streams: BTreeMap<StreamKey, StreamDemand>,
}

pub fn clamp_horizon_days(days: u32) -> u32 {
    days.clamp(1, MAX_HORIZON_DAYS)
}

fn flat_shape() -> Vec<f64> {
    vec![1.0; 24]
}

/// Normalized hour-of-day multipliers from `(hour_start, usd)` points.
/// Flat when fewer than [`MIN_SHAPE_HOURS`] distinct non-zero hours exist.
pub fn hour_of_day_shape(points: &[(DateTime<Utc>, f64)]) -> Vec<f64> {
    let distinct: BTreeSet<DateTime<Utc>> = points
        .iter()
        .filter(|(_, v)| *v > 0.0)
        .map(|(t, _)| *t)
        .collect();
    if distinct.len() < MIN_SHAPE_HOURS {
        return flat_shape();
    }
    let mut totals = [0.0f64; 24];
    for (t, v) in points {
        totals[t.hour() as usize] += v.max(0.0);
    }
    let mean = totals.iter().sum::<f64>() / 24.0;
    if mean <= 0.0 {
        return flat_shape();
    }
    totals.iter().map(|v| v / mean).collect()
}

fn infer_provider(
    model: &str,
    available: &BTreeSet<SubscriptionProvider>,
) -> Option<SubscriptionProvider> {
    let candidates: &[SubscriptionProvider] = match ModelFamily::classify(model) {
        ModelFamily::Claude => &[
            SubscriptionProvider::ClaudeCode,
            SubscriptionProvider::Antigravity,
        ],
        ModelFamily::Openai => &[
            SubscriptionProvider::Codex,
            SubscriptionProvider::Antigravity,
        ],
        ModelFamily::Gemini => &[SubscriptionProvider::Antigravity],
        ModelFamily::Other => &[SubscriptionProvider::Muse],
    };
    candidates.iter().copied().find(|p| available.contains(p))
}

/// Classifies usage rows into demand streams.
pub struct StreamClassifier<'a> {
    accounts: BTreeMap<&'a str, SubscriptionProvider>,
    providers: BTreeSet<SubscriptionProvider>,
    scoped: BTreeMap<SubscriptionProvider, BTreeSet<String>>,
}

impl<'a> StreamClassifier<'a> {
    pub fn new(accounts: &'a [AccountConfig], quotas: &[AccountQuota]) -> Self {
        let mut scoped: BTreeMap<SubscriptionProvider, BTreeSet<String>> = BTreeMap::new();
        for q in quotas {
            for b in &q.buckets {
                if b.key.kind == BucketKind::ScopedWeekly {
                    if let Some(s) = &b.key.scope {
                        scoped
                            .entry(q.provider)
                            .or_default()
                            .insert(s.to_ascii_lowercase());
                    }
                }
            }
        }
        Self {
            accounts: accounts
                .iter()
                .map(|a| (a.id.as_str(), a.provider))
                .collect(),
            providers: accounts
                .iter()
                .filter(|a| a.enabled)
                .map(|a| a.provider)
                .collect(),
            scoped,
        }
    }

    pub fn classify(&self, model: &str, target: &str) -> Option<StreamKey> {
        let provider = match target.strip_prefix("acct:") {
            Some(id) => match self.accounts.get(id) {
                Some(p) => *p,
                None => infer_provider(model, &self.providers)?,
            },
            None => infer_provider(model, &self.providers)?,
        };
        Some(StreamKey {
            provider,
            scope: self.scope_for(provider, model),
        })
    }

    pub fn scope_for(&self, provider: SubscriptionProvider, model: &str) -> Option<String> {
        if provider == SubscriptionProvider::Antigravity {
            return Some(antigravity_family(model));
        }
        let m = model.to_ascii_lowercase();
        self.scoped
            .get(&provider)
            .and_then(|scopes| scopes.iter().find(|s| m.contains(s.as_str())).cloned())
    }
}

fn row_value(r: &UsageRollup) -> f64 {
    if r.api_equiv_usd > 0.0 {
        r.api_equiv_usd
    } else {
        r.actual_api_usd
    }
}

impl DemandProfile {
    /// Build the forecast from hourly rollups ending at `now`.
    pub fn build(
        now: DateTime<Utc>,
        usage: &[UsageRollup],
        accounts: &[AccountConfig],
        quotas: &[AccountQuota],
        horizon_days: u32,
    ) -> Self {
        let classifier = StreamClassifier::new(accounts, quotas);
        let since_24 = now - Duration::hours(24);
        let since_7d = now - Duration::hours(168);
        let mut sum24: BTreeMap<StreamKey, f64> = BTreeMap::new();
        let mut sum7: BTreeMap<StreamKey, f64> = BTreeMap::new();
        let mut points: BTreeMap<StreamKey, BTreeMap<DateTime<Utc>, f64>> = BTreeMap::new();
        let mut global: BTreeMap<DateTime<Utc>, f64> = BTreeMap::new();
        for r in usage {
            if r.hour < since_7d || r.hour > now {
                continue;
            }
            let Some(key) = classifier.classify(&r.model, &r.target) else {
                continue;
            };
            let v = row_value(r);
            *sum7.entry(key.clone()).or_default() += v;
            if r.hour >= since_24 {
                *sum24.entry(key.clone()).or_default() += v;
            }
            *points.entry(key).or_default().entry(r.hour).or_default() += v;
            *global.entry(r.hour).or_default() += v;
        }
        let global_points: Vec<(DateTime<Utc>, f64)> = global.into_iter().collect();
        let global_shape = hour_of_day_shape(&global_points);
        let mut streams = BTreeMap::new();
        for (key, total7) in &sum7 {
            let rate_7d = total7 / 168.0;
            let rate_24h = sum24.get(key).copied().unwrap_or(0.0) / 24.0;
            let pts: Vec<(DateTime<Utc>, f64)> = points
                .get(key)
                .map(|m| m.iter().map(|(t, v)| (*t, *v)).collect())
                .unwrap_or_default();
            let own = hour_of_day_shape(&pts);
            let hour_shape = if own.iter().all(|v| (*v - 1.0).abs() < 1e-12) {
                global_shape.clone()
            } else {
                own
            };
            streams.insert(
                key.clone(),
                StreamDemand {
                    rate_24h,
                    rate_7d,
                    base_usd_per_hour: WEIGHT_24H * rate_24h + WEIGHT_7D * rate_7d,
                    hour_shape,
                },
            );
        }
        Self {
            start: pill_router_core::usage::floor_hour(now),
            horizon_hours: clamp_horizon_days(horizon_days) as i64 * 24,
            streams,
        }
    }

    pub fn at(&self, key: &StreamKey, t: DateTime<Utc>) -> f64 {
        self.streams.get(key).map(|s| s.at(t)).unwrap_or(0.0)
    }

    pub fn providers(&self) -> BTreeSet<SubscriptionProvider> {
        self.streams.keys().map(|k| k.provider).collect()
    }

    /// Total forecast demand of a provider per hour of the horizon.
    pub fn provider_total(&self, provider: SubscriptionProvider, t: DateTime<Utc>) -> f64 {
        self.streams
            .iter()
            .filter(|(k, _)| k.provider == provider)
            .map(|(_, s)| s.at(t))
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-08T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn acct(id: &str, p: SubscriptionProvider) -> AccountConfig {
        AccountConfig {
            id: id.into(),
            provider: p,
            label: String::new(),
            enabled: true,
            http_oauth_enabled: false,
            plan_tier: "pro".into(),
            priority: 0,
            weight: 1,
        }
    }

    fn row(h_ago: i64, model: &str, target: &str, usd: f64) -> UsageRollup {
        UsageRollup {
            hour: now() - Duration::hours(h_ago),
            model: model.into(),
            target: target.into(),
            api_equiv_usd: usd,
            ..Default::default()
        }
    }

    #[test]
    fn blend_is_60_40() {
        let accounts = vec![acct("a", SubscriptionProvider::ClaudeCode)];
        // last 24h: $2/h every hour (48 total). Older 6 days: $1/h.
        let mut usage = Vec::new();
        for h in 1..=168 {
            usage.push(row(
                h,
                "claude-opus-5-5",
                "acct:a",
                if h <= 24 { 2.0 } else { 1.0 },
            ));
        }
        let p = DemandProfile::build(now(), &usage, &accounts, &[], 14);
        let s = &p.streams[&StreamKey::base(SubscriptionProvider::ClaudeCode)];
        assert!((s.rate_24h - 2.0).abs() < 1e-9);
        let r7 = (24.0 * 2.0 + 144.0 * 1.0) / 168.0;
        assert!((s.rate_7d - r7).abs() < 1e-9);
        assert!((s.base_usd_per_hour - (0.6 * 2.0 + 0.4 * r7)).abs() < 1e-9);
        assert_eq!(p.horizon_hours, 14 * 24);
        assert_eq!(
            DemandProfile::build(now(), &usage, &accounts, &[], 90).horizon_hours,
            30 * 24
        );
    }

    #[test]
    fn hour_of_day_shape_peaks_and_flat_fallback() {
        let accounts = vec![acct("a", SubscriptionProvider::Codex)];
        let mut usage = Vec::new();
        for h in 1..=168i64 {
            let t = now() - Duration::hours(h);
            // busy 9..17 UTC at $3/h, quiet hours $1/h
            let usd = if (9..17).contains(&t.hour()) {
                3.0
            } else {
                1.0
            };
            usage.push(row(h, "gpt-6-astra", "acct:a", usd));
        }
        let p = DemandProfile::build(now(), &usage, &accounts, &[], 14);
        let s = &p.streams[&StreamKey::base(SubscriptionProvider::Codex)];
        let mean: f64 = s.hour_shape.iter().sum::<f64>() / 24.0;
        assert!((mean - 1.0).abs() < 1e-9);
        assert!(s.hour_shape[10] > 1.5 && s.hour_shape[2] < 0.7);
        let peak = now() + Duration::hours(10);
        let quiet = now() + Duration::hours(2);
        assert!(
            p.at(&StreamKey::base(SubscriptionProvider::Codex), peak)
                > 2.0 * p.at(&StreamKey::base(SubscriptionProvider::Codex), quiet)
        );

        // only a handful of hours -> flat
        let sparse = vec![
            row(1, "gpt-6-astra", "acct:a", 5.0),
            row(2, "gpt-6-astra", "acct:a", 5.0),
        ];
        let p = DemandProfile::build(now(), &sparse, &accounts, &[], 14);
        assert!(
            p.streams[&StreamKey::base(SubscriptionProvider::Codex)]
                .hour_shape
                .iter()
                .all(|v| *v == 1.0)
        );
    }

    #[test]
    fn classification_by_target_family_and_scope() {
        use pill_router_core::quota::{BucketKey, QuotaBucket};
        let accounts = vec![
            acct("cc", SubscriptionProvider::ClaudeCode),
            acct("ag", SubscriptionProvider::Antigravity),
        ];
        let mut q = AccountQuota::new("cc", SubscriptionProvider::ClaudeCode, now());
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
            0.0,
            None,
        ));
        let c = StreamClassifier::new(&accounts, &[q]);
        assert_eq!(
            c.classify("claude-fable-5-2", "acct:cc")
                .unwrap()
                .scope
                .as_deref(),
            Some("fable")
        );
        assert_eq!(
            c.classify("claude-opus-5-5", "api:paid").unwrap(),
            StreamKey::base(SubscriptionProvider::ClaudeCode)
        );
        assert_eq!(
            c.classify("gemini-4-neon", "acct:ag").unwrap(),
            StreamKey {
                provider: SubscriptionProvider::Antigravity,
                scope: Some("gemini_argon".into())
            }
        );
        assert!(
            c.classify("gpt-6", "api:x").unwrap().provider == SubscriptionProvider::Antigravity
        );
    }
}
