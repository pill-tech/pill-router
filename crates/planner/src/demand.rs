//! Hourly demand forecast.
//!
//! Demand is API-equivalent USD per hour, split into streams by provider and
//! scope (Antigravity quota family, or a scoped weekly allowance such as a
//! single-model weekly share). The base rate blends the last 24h (60%) with the
//! last 7d (40%) and is shaped by the 7-day hour-of-day curve.
//!
//! Rows recorded without an API-equivalent value are valued from their tokens
//! at reference prices. Use that never passes through the router (direct token
//! leases) still shows in the live quota: when the value recorded in an
//! account's active window explains less than [`MIN_EXPLAINED_SHARE`] of what
//! the window's used share is worth, or values a full window below the tier's
//! calibration floor, the unexplained part is added as a steady burn
//! ([`quota_observed_rates`], [`DemandProfile::add_observed_quota_burn`]).
//! With earlier readings of the same window, the rise since the latest one at
//! least [`MIN_RECENT_METERING_DELTA_UTIL`] lower must be explained the same
//! way ([`quota_observed_rates_with_history`]): value recorded early in a
//! window cannot hide a later rise the router never saw.

use chrono::{DateTime, Duration, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use pill_router_core::config::AccountConfig;
use pill_router_core::pricing::rollup_value_usd;
use pill_router_core::provider::{ModelFamily, SubscriptionProvider, antigravity_family};
use pill_router_core::quota::{AccountQuota, BucketKind, QuotaBucket, scoped_weekly_matches_model};
use pill_router_core::usage::UsageRollup;

use crate::calibration::{
    Calibration, CalibrationSample, MIN_CALIBRATION_NOMINAL_SHARE, MIN_OBSERVED_ELAPSED_HOURS_5H,
    MIN_OBSERVED_ELAPSED_HOURS_7D, WindowKind, active_segment_start, active_window,
    is_segment_drop, nominal_window_usd, observation_order, quota_window, same_window, tier_key,
};

pub const WEIGHT_24H: f64 = 0.6;
pub const WEIGHT_7D: f64 = 0.4;
/// Distinct non-zero hours needed before an hour-of-day shape is trusted.
pub const MIN_SHAPE_HOURS: usize = 24;
/// Longest planning horizon, in days: the one clamp every caller uses.
pub const MAX_HORIZON_DAYS: u32 = 30;
/// Recorded value explaining at least this share of what a window's used
/// share is worth means the router meters that account; below it, the
/// unexplained part is usage the router never saw (direct token leases, or
/// only small estimated rows such as interactive prompts).
pub const MIN_EXPLAINED_SHARE: f64 = 0.10;
/// Smallest rise in a window's used share, since an earlier reading of the
/// same window, that is checked for recorded value on its own (smaller rises
/// are within the providers' whole-percent rounding).
pub const MIN_RECENT_METERING_DELTA_UTIL: f64 = 0.05;
/// Smallest what-if demand multiplier (a quarter of the forecast).
pub const MIN_DEMAND_MULTIPLIER: f64 = 0.25;
/// Largest what-if demand multiplier (four times the forecast).
pub const MAX_DEMAND_MULTIPLIER: f64 = 4.0;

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
    /// Part of `base_usd_per_hour` added from live quota windows for usage
    /// the router did not record (0 when none).
    #[serde(default)]
    pub observed_usd_per_hour: f64,
    /// `hour_shape` was read from this stream's own recorded hours (at least
    /// [`MIN_SHAPE_HOURS`] distinct non-zero ones). False when it is flat or
    /// borrowed from every stream's shape.
    #[serde(default)]
    pub own_shape: bool,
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

/// Per provider, each scope's (lowercase) share of its scoped demand.
pub type FamilyShares = BTreeMap<SubscriptionProvider, BTreeMap<String, f64>>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DemandProfile {
    pub start: DateTime<Utc>,
    pub horizon_hours: i64,
    pub streams: BTreeMap<StreamKey, StreamDemand>,
}

/// `days` clamped to `1..=`[`MAX_HORIZON_DAYS`].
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
        ModelFamily::Grok => &[SubscriptionProvider::Grok],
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
                if b.key.kind == BucketKind::ScopedWeekly
                    && let Some(s) = &b.key.scope
                {
                    scoped
                        .entry(q.provider)
                        .or_default()
                        .insert(s.to_ascii_lowercase());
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

    /// The provider whose demand a row counts as: its account's, else (an
    /// API target or an account no longer configured) the one inferred from
    /// the model among the enabled accounts' providers.
    pub(crate) fn provider_of(&self, model: &str, target: &str) -> Option<SubscriptionProvider> {
        target
            .strip_prefix("acct:")
            .and_then(|id| self.accounts.get(id).copied())
            .or_else(|| infer_provider(model, &self.providers))
    }

    pub fn classify(&self, model: &str, target: &str) -> Option<StreamKey> {
        let provider = self.provider_of(model, target)?;
        Some(StreamKey {
            provider,
            scope: self.scope_for(provider, model),
        })
    }

    pub fn scope_for(&self, provider: SubscriptionProvider, model: &str) -> Option<String> {
        if provider == SubscriptionProvider::Antigravity {
            return Some(antigravity_family(model));
        }
        self.scoped.get(&provider).and_then(|scopes| {
            scopes
                .iter()
                .find(|s| scoped_weekly_matches_model(s, model))
                .cloned()
        })
    }
}

/// Steady USD/h implied by one active quota window read at `at`: the share
/// used so far over the window's age, times the value of a full window. The
/// age is at least 1h for a 5h window and 6h for a weekly one. `None` when
/// [`active_window`] does not read it as an active window (not a 5h / 7d
/// window, ineligible, no reset after `at`, or a reset further away than one
/// window).
pub fn observed_burn_usd_per_hour(
    bucket: &QuotaBucket,
    window_usd: f64,
    at: DateTime<Utc>,
) -> Option<f64> {
    let w = active_window(bucket, at, at)?;
    if !window_usd.is_finite() || window_usd <= 0.0 {
        return Some(0.0);
    }
    Some(w.used_frac * window_usd / w.elapsed_hours())
}

/// Steady USD/h burned by usage the router did not record, per stream, over
/// enabled, signed-in accounts.
///
/// For each account lane the active window ([`active_window`], read at the
/// quota snapshot) is worth `used share × calibrated window value`. The
/// router meters the account, and nothing is added, only when the value
/// recorded for that bucket since the window opened passes both checks:
///
/// - it explains at least [`MIN_EXPLAINED_SHARE`] of that worth (turning a
///   metered account's quota share into dollars would only restate the
///   capacity estimate), and
/// - it values a full window at least at the calibration floor
///   ([`MIN_CALIBRATION_NOMINAL_SHARE`] of the tier's default window value).
///   Without this, a tier calibrated just above the floor from small early
///   readings would let a dollar of recorded use hide a window used mostly
///   outside the router.
///
/// Otherwise the lane's unexplained part counts, with its burn time (the
/// window's age). Lanes pool per stream and window kind: the router drains a
/// pool's accounts one after another, so their windows open staggered, and
/// summing each account's own rate would count one steady burn once per
/// account. A pool burns its unexplained total over its longest burn time,
/// and never slower than its fastest lane on its own (an old, barely used
/// window must not dilute a busy one).
///
/// Per-family windows (Antigravity) feed that family's stream; account-wide
/// windows feed the provider's base stream. The weekly window is preferred;
/// the 5h window is used only without one.
///
/// Same as [`quota_observed_rates_with_history`] without earlier readings.
pub fn quota_observed_rates(
    accounts: &[AccountConfig],
    quotas: &[AccountQuota],
    usage: &[UsageRollup],
    calibration: &Calibration,
    now: DateTime<Utc>,
) -> BTreeMap<StreamKey, f64> {
    quota_observed_rates_with_history(accounts, quotas, usage, calibration, &[], now)
}

/// [`quota_observed_rates`], with `history`: earlier readings (not the
/// current snapshot's). When one of them was taken in the same window at
/// least [`MIN_RECENT_METERING_DELTA_UTIL`] below the current used share (the
/// highest such, then the latest), the rise since it must pass the same two
/// checks on the value recorded since it; otherwise the lane is not metered
/// and its unexplained part is added as usual.
///
/// After a same-window drop ([`CalibrationSample::drops_below`], a
/// redemption that keeps the window's clock), only the active segment
/// counts: used share, recorded value and burn time run from the drop, and
/// the earlier reading is picked from that segment alone. Such re-anchored
/// segments pool apart from whole windows (their burn time is shorter and
/// their use before the drop is left out). A snapshot that itself drops below
/// the latest reading adds nothing.
pub fn quota_observed_rates_with_history(
    accounts: &[AccountConfig],
    quotas: &[AccountQuota],
    usage: &[UsageRollup],
    calibration: &Calibration,
    history: &[CalibrationSample],
    now: DateTime<Utc>,
) -> BTreeMap<StreamKey, f64> {
    // Per stream, window kind and whether the lane was re-anchored after a
    // same-window drop: unexplained USD, the longest burn time and the
    // fastest single lane's rate. The router drains a pool's accounts one
    // after another, so their windows open staggered over the pool's
    // observation span. Summing each account's own rate would count the same
    // steady burn once per account (a harmonic series); the pool's total over
    // its longest span conserves it, floored at its fastest lane.
    let mut pools: BTreeMap<(StreamKey, WindowKind, bool), (f64, f64, f64)> = BTreeMap::new();
    for a in accounts.iter().filter(|a| a.enabled) {
        let Some(q) = quotas.iter().find(|q| q.account_id == a.id) else {
            continue;
        };
        if q.needs_signin || q.validation_required {
            continue;
        }
        // An estimated window is never a reading: its rise says nothing
        // about what the router recorded.
        let families: BTreeSet<String> = q
            .buckets
            .iter()
            .filter(|b| !b.estimated)
            .filter(|b| {
                matches!(
                    b.key.kind,
                    BucketKind::FamilyFiveHour | BucketKind::FamilySevenDay
                )
            })
            .filter_map(|b| b.key.scope.clone())
            .collect();
        let lanes: Vec<(Option<String>, BucketKind, BucketKind)> = if families.is_empty() {
            vec![(None, BucketKind::SevenDay, BucketKind::FiveHour)]
        } else {
            families
                .into_iter()
                .map(|f| {
                    (
                        Some(f),
                        BucketKind::FamilySevenDay,
                        BucketKind::FamilyFiveHour,
                    )
                })
                .collect()
        };
        let cap7 = calibration.account_capacity(a, WindowKind::SevenDay);
        let cap5 = calibration.account_capacity(a, WindowKind::FiveHour);
        for (scope, week, five) in lanes {
            let pick = |kind: BucketKind| {
                q.buckets
                    .iter()
                    .filter(|b| !b.estimated && b.key.kind == kind && b.key.scope == scope)
                    .find_map(|b| quota_window(q, b, now).map(|w| (b, w)))
            };
            let (bucket, w, cap) = match pick(week) {
                Some((b, w)) => (b, w, cap7),
                None => match pick(five) {
                    Some((b, w)) => (b, w, cap5),
                    None => continue,
                },
            };
            let implied = w.used_frac * cap;
            if !implied.is_finite() || implied <= 0.0 {
                continue;
            }
            let recorded = w.recorded_usd(a, q, bucket, usage);
            let nominal_floor = MIN_CALIBRATION_NOMINAL_SHARE
                * nominal_window_usd(&tier_key(a.provider, &a.plan_tier), w.kind);
            let explains = |recorded: f64, used: f64, implied: f64| {
                recorded >= MIN_EXPLAINED_SHARE * implied && recorded >= used * nominal_floor
            };
            // Tolerance so an exact five-point rise counts (`0.15 - 0.10` is
            // `0.04999...` in floating point).
            let min_rise = MIN_RECENT_METERING_DELTA_UTIL - 1e-9;
            // This lane's earlier readings of the same window, as taken, cut
            // to the active segment: a same-window drop (a redemption that
            // keeps the window's clock) starts a new one, and value recorded
            // before it explains nothing after it. A window still as loaded
            // from storage is judged as of when it was read: what was read
            // later (live quota runs ahead of storage) did not precede it.
            let mut lane: Vec<&CalibrationSample> = history
                .iter()
                .filter(|s| {
                    s.account_id == a.id
                        && s.kind == w.kind
                        && s.scope == scope
                        && (bucket.stored_at.is_none() || s.observed_at <= w.at)
                        && s.window_opened.is_some_and(|o| same_window(o, w.opened))
                        && s.spent_usd.is_finite()
                        && s.spent_usd >= 0.0
                        && s.utilization_frac.is_finite()
                        && s.utilization_frac >= 0.0
                })
                .collect();
            lane.sort_by(|x, y| observation_order(x, y));
            let start = active_segment_start(&lane);
            let segment = &lane[start..];
            // The snapshot itself drops below the latest reading: a new
            // segment with nothing used in it yet.
            if segment
                .last()
                .is_some_and(|l| is_segment_drop(l.utilization_frac, w.used_frac))
            {
                continue;
            }
            let anchor = (start > 0).then(|| lane[start]);
            // Used share, recorded value and worth within the active segment.
            let (seg_used, seg_recorded, seg_implied, elapsed) = match anchor {
                None => (w.used_frac, recorded, implied, w.elapsed_hours()),
                Some(a) => {
                    let used = (w.used_frac - a.utilization_frac).max(0.0);
                    let implied = used * cap;
                    if !implied.is_finite() || implied <= 0.0 {
                        continue;
                    }
                    let min_elapsed = match w.kind {
                        WindowKind::FiveHour => MIN_OBSERVED_ELAPSED_HOURS_5H,
                        WindowKind::SevenDay => MIN_OBSERVED_ELAPSED_HOURS_7D,
                    };
                    let since = (w.at - a.observed_at).num_seconds().max(0) as f64 / 3600.0;
                    (
                        used,
                        (recorded - a.spent_usd).max(0.0),
                        implied,
                        since.max(min_elapsed).min(w.elapsed_hours()),
                    )
                }
            };
            let prev = segment
                .iter()
                .filter(|s| w.used_frac - s.utilization_frac >= min_rise)
                .max_by(|x, y| {
                    x.utilization_frac
                        .partial_cmp(&y.utilization_frac)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then(x.observed_at.cmp(&y.observed_at))
                });
            let recent = prev.is_none_or(|p| {
                let delta_used = w.used_frac - p.utilization_frac;
                explains(
                    (recorded - p.spent_usd).max(0.0),
                    delta_used,
                    delta_used * cap,
                )
            });
            if explains(seg_recorded, seg_used, seg_implied) && recent {
                continue;
            }
            let unexplained = (seg_implied - seg_recorded).max(0.0);
            if unexplained > 0.0 && unexplained.is_finite() && elapsed > 0.0 {
                let pool = pools
                    .entry((
                        StreamKey {
                            provider: a.provider,
                            scope,
                        },
                        w.kind,
                        anchor.is_some(),
                    ))
                    .or_insert((0.0, 0.0, 0.0));
                pool.0 += unexplained;
                pool.1 = pool.1.max(elapsed);
                pool.2 = pool.2.max(unexplained / elapsed);
            }
        }
    }
    let mut out: BTreeMap<StreamKey, f64> = BTreeMap::new();
    for ((key, ..), (unexplained, span, fastest)) in pools {
        let rate = (unexplained / span).max(fastest);
        if rate.is_finite() && rate > 0.0 {
            *out.entry(key).or_default() += rate;
        }
    }
    out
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
            let v = rollup_value_usd(r);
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
            let own_shape = !own.iter().all(|v| (*v - 1.0).abs() < 1e-12);
            let hour_shape = if own_shape { own } else { global_shape.clone() };
            streams.insert(
                key.clone(),
                StreamDemand {
                    rate_24h,
                    rate_7d,
                    base_usd_per_hour: WEIGHT_24H * rate_24h + WEIGHT_7D * rate_7d,
                    hour_shape,
                    observed_usd_per_hour: 0.0,
                    own_shape,
                },
            );
        }
        Self {
            start: pill_router_core::usage::floor_hour(now),
            horizon_hours: clamp_horizon_days(horizon_days) as i64 * 24,
            streams,
        }
    }

    /// Add the burn of usage the router did not record (`observed`, from
    /// [`quota_observed_rates`]) to each stream. It is only the part recorded
    /// rows do not explain, so it adds to, never replaces, the recorded
    /// demand. The burn is steady (flat over the day): streams created here
    /// are flat, and a stream without its own recorded shape (one borrowed
    /// from every stream's, often another provider's peak) is blended toward
    /// flat by weight, `(base × shape[h] + rate) / (base + rate)`. A stream
    /// with its own recorded shape keeps it.
    pub fn add_observed_quota_burn(&mut self, observed: &BTreeMap<StreamKey, f64>) {
        for (key, rate) in observed {
            if !rate.is_finite() || *rate <= 0.0 {
                continue;
            }
            let stream = self
                .streams
                .entry(key.clone())
                .or_insert_with(|| StreamDemand {
                    rate_24h: 0.0,
                    rate_7d: 0.0,
                    base_usd_per_hour: 0.0,
                    hour_shape: flat_shape(),
                    observed_usd_per_hour: 0.0,
                    own_shape: false,
                });
            if !stream.own_shape {
                let old = stream.base_usd_per_hour.max(0.0);
                let total = old + rate;
                stream.hour_shape = if stream.hour_shape.len() == 24 && total > 0.0 {
                    stream
                        .hour_shape
                        .iter()
                        .map(|v| (old * v + rate) / total)
                        .collect()
                } else {
                    flat_shape()
                };
            }
            stream.observed_usd_per_hour += rate;
            stream.base_usd_per_hour += rate;
        }
    }

    pub fn at(&self, key: &StreamKey, t: DateTime<Utc>) -> f64 {
        self.streams.get(key).map(|s| s.at(t)).unwrap_or(0.0)
    }

    /// Scale every stream's demand by `factor` (what-if: "50% more work").
    /// The hour-of-day shape is kept. A factor of exactly 1 changes nothing.
    pub fn scale(&mut self, factor: f64) {
        if factor == 1.0 {
            return;
        }
        for s in self.streams.values_mut() {
            s.rate_24h *= factor;
            s.rate_7d *= factor;
            s.base_usd_per_hour *= factor;
            s.observed_usd_per_hour *= factor;
        }
    }

    pub fn providers(&self) -> BTreeSet<SubscriptionProvider> {
        self.streams.keys().map(|k| k.provider).collect()
    }

    /// Each provider's forecast demand split by scope (Antigravity quota
    /// family, scoped allowance): scope to its share of the provider's scoped
    /// demand, summing to 1. Providers without positive scoped demand are
    /// left out.
    pub fn family_shares(&self) -> FamilyShares {
        let mut totals: FamilyShares = BTreeMap::new();
        for (k, s) in &self.streams {
            let Some(scope) = &k.scope else { continue };
            let v = s.base_usd_per_hour;
            if v.is_finite() && v > 0.0 {
                *totals
                    .entry(k.provider)
                    .or_default()
                    .entry(scope.to_ascii_lowercase())
                    .or_default() += v;
            }
        }
        for shares in totals.values_mut() {
            let sum: f64 = shares.values().sum();
            for v in shares.values_mut() {
                *v /= sum;
            }
        }
        totals.retain(|_, s| !s.is_empty());
        totals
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
    fn scale_multiplies_rates_and_keeps_the_shape() {
        let key = StreamKey::base(SubscriptionProvider::ClaudeCode);
        let mut d = DemandProfile {
            start: now(),
            horizon_hours: 24,
            streams: BTreeMap::from([(
                key.clone(),
                StreamDemand {
                    rate_24h: 2.0,
                    rate_7d: 1.0,
                    base_usd_per_hour: 1.6,
                    hour_shape: vec![1.0; 24],
                    observed_usd_per_hour: 0.4,
                    own_shape: false,
                },
            )]),
        };
        let before = d.clone();
        d.scale(1.0);
        assert_eq!(d, before);
        d.scale(1.5);
        let s = &d.streams[&key];
        assert!((s.rate_24h - 3.0).abs() < 1e-12);
        assert!((s.rate_7d - 1.5).abs() < 1e-12);
        assert!((s.base_usd_per_hour - 2.4).abs() < 1e-12);
        assert!((s.observed_usd_per_hour - 0.6).abs() < 1e-12);
        assert_eq!(s.hour_shape, before.streams[&key].hour_shape);
        assert!((d.at(&key, now()) - 2.4).abs() < 1e-12);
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

    /// Grok traffic on an API key counts as a Grok subscription's demand where
    /// there is one, and as nobody's otherwise; a model of no known family
    /// still counts as Muse's.
    #[test]
    fn grok_api_usage_is_demand_on_a_grok_subscription_alone() {
        let accounts = [acct("mu", SubscriptionProvider::Muse)];
        let c = StreamClassifier::new(&accounts, &[]);
        assert_eq!(c.classify("grok-4.7", "api:xai"), None);
        assert_eq!(c.classify("x-ai/grok-5-beta", "api:xai"), None);
        let both = [
            acct("mu", SubscriptionProvider::Muse),
            acct("gk", SubscriptionProvider::Grok),
        ];
        let with_grok = StreamClassifier::new(&both, &[]);
        for model in ["grok-4.7", "x-ai/grok-5-beta"] {
            let stream = with_grok.classify(model, "api:xai").unwrap();
            assert_eq!(stream.provider, SubscriptionProvider::Grok, "{model}");
        }
        assert_eq!(
            c.classify("muse-1", "api:x").unwrap().provider,
            SubscriptionProvider::Muse
        );
    }

    #[test]
    fn scope_for_matches_codename_display_name_and_whole_tokens() {
        use pill_router_core::quota::{BucketKey, QuotaBucket};
        let cc = SubscriptionProvider::ClaudeCode;
        let accounts = vec![acct("cc", cc)];
        let accounts = accounts.as_slice();
        let classifier = move |scope: &str| {
            let mut q = AccountQuota::new("cc", cc, now());
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::scoped(BucketKind::ScopedWeekly, scope),
                0.0,
                None,
            ));
            StreamClassifier::new(accounts, &[q])
        };
        let c = classifier("omelette");
        assert_eq!(
            c.scope_for(cc, "claude-opus-5-5").as_deref(),
            Some("omelette")
        );
        assert_eq!(c.scope_for(cc, "claude-sonnet-5-5"), None);
        let c = classifier("claude_fable_5.2");
        assert_eq!(
            c.scope_for(cc, "claude-fable-5-2").as_deref(),
            Some("claude_fable_5.2")
        );
        assert_eq!(c.scope_for(cc, "claude-fable-5-1"), None);
        let c = classifier("fable");
        assert_eq!(c.scope_for(cc, "unaffable"), None);
        assert_eq!(
            c.scope_for(cc, "claude-fable-5-2").as_deref(),
            Some("fable")
        );
    }

    #[test]
    fn unvalued_token_rows_count_as_demand() {
        let accounts = vec![acct("a", SubscriptionProvider::ClaudeCode)];
        // Rows from releases that recorded tokens but no value.
        let usage: Vec<UsageRollup> = (1..=24)
            .map(|h| UsageRollup {
                hour: now() - Duration::hours(h),
                model: "claude-opus-5-5".into(),
                target: "acct:a".into(),
                requests: 10,
                input_tokens: 100_000,
                output_tokens: 20_000,
                cache_read_tokens: 1_000_000,
                ..Default::default()
            })
            .collect();
        let p = DemandProfile::build(now(), &usage, &accounts, &[], 14);
        let s = &p.streams[&StreamKey::base(SubscriptionProvider::ClaudeCode)];
        let per_hour = rollup_value_usd(&usage[0]);
        assert!(per_hour > 0.0);
        assert!((s.rate_24h - per_hour).abs() < 1e-9, "{}", s.rate_24h);
        assert!(s.base_usd_per_hour > 0.0);
    }

    fn bucket(kind: BucketKind, scope: Option<&str>, used: f64, resets_in_h: f64) -> QuotaBucket {
        use pill_router_core::quota::BucketKey;
        let key = match scope {
            Some(s) => BucketKey::scoped(kind, s),
            None => BucketKey::new(kind),
        };
        QuotaBucket::new(
            key,
            used,
            Some(now() + Duration::seconds((resets_in_h * 3600.0) as i64)),
        )
    }

    #[test]
    fn observed_burn_is_used_share_over_window_age() {
        // 30% used halfway through a 7d window of $1000: 0.3 / 84h * 1000.
        let b = bucket(BucketKind::SevenDay, None, 30.0, 84.0);
        let r = observed_burn_usd_per_hour(&b, 1000.0, now()).unwrap();
        assert!((r - 300.0 / 84.0).abs() < 1e-9, "{r}");
        // A window that opened a minute ago is read as at least an hour old.
        let fresh = bucket(
            BucketKind::FamilyFiveHour,
            Some("gemini"),
            2.0,
            5.0 - 1.0 / 60.0,
        );
        let r = observed_burn_usd_per_hour(&fresh, 100.0, now()).unwrap();
        assert!((r - 2.0).abs() < 1e-9, "{r}");
        // Nothing used, a past reset, or a non-window bucket: no burn.
        let unused = bucket(BucketKind::FamilySevenDay, Some("gemini"), 0.0, 10.0);
        assert_eq!(observed_burn_usd_per_hour(&unused, 100.0, now()), Some(0.0));
        let past = bucket(BucketKind::SevenDay, None, 50.0, -1.0);
        assert_eq!(observed_burn_usd_per_hour(&past, 100.0, now()), None);
        let scoped = bucket(BucketKind::ScopedWeekly, Some("fable"), 50.0, 10.0);
        assert_eq!(observed_burn_usd_per_hour(&scoped, 100.0, now()), None);
    }

    #[test]
    fn grant_leased_antigravity_gets_demand_from_family_quota() {
        let accounts = vec![
            acct("ag1", SubscriptionProvider::Antigravity),
            acct("ag2", SubscriptionProvider::Antigravity),
        ];
        let mut quotas = Vec::new();
        for id in ["ag1", "ag2"] {
            let mut q = AccountQuota::new(id, SubscriptionProvider::Antigravity, now());
            q.upsert_bucket(bucket(
                BucketKind::FamilySevenDay,
                Some("claude_gpt"),
                30.0,
                84.0,
            ));
            q.upsert_bucket(bucket(
                BucketKind::FamilyFiveHour,
                Some("claude_gpt"),
                90.0,
                1.0,
            ));
            q.upsert_bucket(bucket(
                BucketKind::FamilyFiveHour,
                Some("gemini"),
                10.0,
                4.0,
            ));
            quotas.push(q);
        }
        let cal = Calibration::default();
        let observed = quota_observed_rates(&accounts, &quotas, &[], &cal, now());
        let cap7 = cal.account_capacity(&accounts[0], WindowKind::SevenDay);
        let cap5 = cal.account_capacity(&accounts[0], WindowKind::FiveHour);
        let claude = StreamKey {
            provider: SubscriptionProvider::Antigravity,
            scope: Some("claude_gpt".into()),
        };
        let gemini = StreamKey {
            provider: SubscriptionProvider::Antigravity,
            scope: Some("gemini".into()),
        };
        // The weekly window wins over the 5h one; both accounts add up.
        assert!((observed[&claude] - 2.0 * 0.3 / 84.0 * cap7).abs() < 1e-9);
        // No weekly window for gemini: the 5h one (1h old) is used.
        assert!((observed[&gemini] - 2.0 * 0.1 / 1.0 * cap5).abs() < 1e-9);

        // No proxied rollups at all: demand still appears.
        let mut p = DemandProfile::build(now(), &[], &accounts, &quotas, 14);
        assert!(p.streams.is_empty());
        p.add_observed_quota_burn(&observed);
        assert!((p.streams[&claude].base_usd_per_hour - observed[&claude]).abs() < 1e-9);
        assert!(p.provider_total(SubscriptionProvider::Antigravity, now()) > 0.0);

        // Disabled or signed-out accounts do not count.
        let mut off = accounts.clone();
        off[0].enabled = false;
        quotas[1].needs_signin = true;
        assert!(quota_observed_rates(&off, &quotas, &[], &cal, now()).is_empty());
    }

    #[test]
    fn only_unrecorded_accounts_add_quota_burn() {
        let accounts = vec![
            acct("proxied", SubscriptionProvider::ClaudeCode),
            acct("leased", SubscriptionProvider::ClaudeCode),
        ];
        let quotas: Vec<AccountQuota> = ["proxied", "leased"]
            .iter()
            .map(|id| {
                let mut q = AccountQuota::new(*id, SubscriptionProvider::ClaudeCode, now());
                q.upsert_bucket(bucket(BucketKind::SevenDay, None, 40.0, 84.0));
                q
            })
            .collect();
        // Only `proxied` went through the router in this window (and one row
        // from before the window opened for `leased` does not count).
        let usage = vec![
            row(2, "claude-opus-5-5", "acct:proxied", 24.0),
            row(100, "claude-opus-5-5", "acct:leased", 5.0),
        ];
        let cal = Calibration::default();
        let observed = quota_observed_rates(&accounts, &quotas, &usage, &cal, now());
        let base = StreamKey::base(SubscriptionProvider::ClaudeCode);
        let cap7 = cal.account_capacity(&accounts[1], WindowKind::SevenDay);
        assert_eq!(observed.len(), 1);
        assert!((observed[&base] - 0.4 / 84.0 * cap7).abs() < 1e-9);

        // The burn adds to the recorded demand; scoped streams are untouched.
        let mut p = DemandProfile::build(now(), &usage, &accounts, &quotas, 14);
        let recorded = p.streams[&base].base_usd_per_hour;
        p.add_observed_quota_burn(&observed);
        let s = &p.streams[&base];
        assert!((s.base_usd_per_hour - (recorded + observed[&base])).abs() < 1e-9);
        assert!((s.observed_usd_per_hour - observed[&base]).abs() < 1e-12);

        // Every account metered in its window (recorded value explains at
        // least 10% of what its used share is worth): nothing is added.
        let both = vec![
            row(2, "claude-opus-5-5", "acct:proxied", 24.0),
            row(3, "claude-opus-5-5", "acct:leased", 0.11 * 0.4 * cap7),
        ];
        assert!(quota_observed_rates(&accounts, &quotas, &both, &cal, now()).is_empty());
    }

    /// A stored window is judged as of when it was read: a reset read live
    /// after that (never stored) does not start its segment. Nor does a
    /// stored window whose reset passed since count at all.
    #[test]
    fn a_window_loaded_from_storage_is_judged_as_of_when_it_was_read() {
        let accounts = vec![acct("a", SubscriptionProvider::ClaudeCode)];
        let cal = Calibration::default();
        let cap7 = cal.account_capacity(&accounts[0], WindowKind::SevenDay);
        let base = StreamKey::base(SubscriptionProvider::ClaudeCode);
        let read_at = now() - Duration::minutes(10);
        let resets = read_at + Duration::hours(84);
        let quota = |resets| {
            let mut b = QuotaBucket::new(
                pill_router_core::quota::BucketKey::new(BucketKind::SevenDay),
                80.0,
                Some(resets),
            );
            b.stored_at = Some(read_at);
            // The account itself changed since.
            let mut q = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, now());
            q.upsert_bucket(b);
            q
        };
        let q = quota(resets);
        // All of it recorded, so the router meters the account.
        let usage = vec![row(20, "claude-opus-5-5", "acct:a", 0.8 * cap7)];
        let reading = |mins: i64, used: f64| CalibrationSample {
            account_id: "a".into(),
            tier_key: tier_key(SubscriptionProvider::ClaudeCode, &accounts[0].plan_tier),
            kind: WindowKind::SevenDay,
            scope: None,
            spent_usd: 0.8 * cap7,
            utilization_frac: used,
            observed_at: read_at + Duration::minutes(mins),
            window_opened: Some(resets - Duration::hours(168)),
        };
        let rates = |q: &AccountQuota, usage: &[UsageRollup], history: &[CalibrationSample]| {
            let q = std::slice::from_ref(q);
            quota_observed_rates_with_history(&accounts, q, usage, &cal, history, now())
        };
        let history = [reading(-5, 0.79), reading(5, 0.0)];
        assert!(rates(&q, &usage, &history).is_empty());

        // Unrecorded use burns over the window's age at the reading.
        let want = 0.8 * cap7 / 84.0;
        let got = rates(&q, &[], &[]);
        assert!((got[&base] - want).abs() < 1e-9, "{got:?} {want}");
        let reset_since = quota(now() - Duration::minutes(1));
        assert!(rates(&reset_since, &[], &[]).is_empty());
    }

    fn ag_quota(id: &str, buckets: Vec<QuotaBucket>) -> AccountQuota {
        let mut q = AccountQuota::new(id, SubscriptionProvider::Antigravity, now());
        for b in buckets {
            q.upsert_bucket(b);
        }
        q
    }

    #[test]
    fn a_stray_recorded_row_does_not_hide_quota_burn() {
        use crate::calibration::{CalibrationSource, derive_samples};
        let accounts = vec![acct("ag", SubscriptionProvider::Antigravity)];
        // Weekly `claude_gpt` window 80% used, 84h old, all through direct leases.
        let q = ag_quota(
            "ag",
            vec![bucket(
                BucketKind::FamilySevenDay,
                Some("claude_gpt"),
                80.0,
                84.0,
            )],
        );
        let cal = Calibration::default();
        let cap7 = cal.account_capacity(&accounts[0], WindowKind::SevenDay);
        let key = StreamKey {
            provider: SubscriptionProvider::Antigravity,
            scope: Some("claude_gpt".into()),
        };
        // One small interactive prompt 10h ago (~$0.035).
        let stray = vec![row(10, "claude-opus-5-5", "acct:ag", 0.035)];
        let observed =
            quota_observed_rates(&accounts, std::slice::from_ref(&q), &stray, &cal, now());
        let want = (0.8 * cap7 - 0.035) / 84.0;
        assert!((observed[&key] - want).abs() < 1e-9, "{observed:?}");

        // Rows explaining at least 10% of the window: the router meters it.
        let metered = vec![row(10, "claude-opus-5-5", "acct:ag", 0.12 * 0.8 * cap7)];
        assert!(
            quota_observed_rates(&accounts, std::slice::from_ref(&q), &metered, &cal, now())
                .is_empty()
        );

        // The stray row cannot calibrate the tier down to cents per week.
        let mut later = q.clone();
        later.upsert_bucket(bucket(
            BucketKind::FamilySevenDay,
            Some("claude_gpt"),
            85.0,
            84.0,
        ));
        let mut samples = derive_samples(&accounts[0], &q, &stray, &[], now());
        samples.extend(derive_samples(&accounts[0], &later, &stray, &[], now()));
        assert_eq!(samples.len(), 2);
        assert!(samples.iter().all(|s| s.full_window_usd().is_none()));
        let cal = Calibration::from_samples(&samples);
        let c = cal.capacity(&samples[0].tier_key, WindowKind::SevenDay);
        assert_eq!(c.source, CalibrationSource::Nominal);
        assert!((c.usd_per_window - cap7).abs() < 1e-9);
    }

    #[test]
    fn flagship_gemini_rows_count_against_the_shared_gemini_window() {
        use crate::calibration::derive_samples;
        let accounts = vec![acct("ag", SubscriptionProvider::Antigravity)];
        // Google reports one `gemini` group; `gemini-4-neon` draws from it.
        let q = ag_quota(
            "ag",
            vec![bucket(
                BucketKind::FamilySevenDay,
                Some("gemini"),
                50.0,
                84.0,
            )],
        );
        let usage = vec![row(5, "gemini-4-neon", "acct:ag", 30.0)];
        let cal = Calibration::default();
        // Recorded neon use explains the window: no extra burn on top of it.
        assert!(
            quota_observed_rates(&accounts, std::slice::from_ref(&q), &usage, &cal, now())
                .is_empty()
        );
        // And it is the spend the `gemini` sample is calibrated from.
        let samples = derive_samples(&accounts[0], &q, &usage, &[], now());
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].scope.as_deref(), Some("gemini"));
        assert!((samples[0].spent_usd - 30.0).abs() < 1e-9);
    }

    #[test]
    fn a_reset_further_away_than_the_window_is_not_read_as_that_window() {
        use crate::calibration::derive_samples;
        let accounts = vec![acct("ag", SubscriptionProvider::Antigravity)];
        // A 5h family bucket carrying the weekly limit's reset, 100h away.
        let b = bucket(BucketKind::FamilyFiveHour, Some("gemini"), 100.0, 100.0);
        assert_eq!(observed_burn_usd_per_hour(&b, 12.0, now()), None);
        let q = ag_quota("ag", vec![b]);
        let cal = Calibration::default();
        assert!(
            quota_observed_rates(&accounts, std::slice::from_ref(&q), &[], &cal, now()).is_empty()
        );
        assert!(derive_samples(&accounts[0], &q, &[], &[], now()).is_empty());
        // Within the 15-minute tolerance it still counts.
        let edge = bucket(BucketKind::FamilyFiveHour, Some("gemini"), 50.0, 5.2);
        assert!(observed_burn_usd_per_hour(&edge, 12.0, now()).is_some());
    }

    #[test]
    fn window_age_is_read_at_the_snapshot_and_stale_snapshots_are_skipped() {
        let accounts = vec![acct("a", SubscriptionProvider::ClaudeCode)];
        let cal = Calibration::default();
        let cap7 = cal.account_capacity(&accounts[0], WindowKind::SevenDay);
        let base = StreamKey::base(SubscriptionProvider::ClaudeCode);
        // Read 24h ago, when the window was 84h old and 42% used.
        let taken = now() - Duration::hours(24);
        let mut q = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, taken);
        q.upsert_bucket(QuotaBucket::new(
            pill_router_core::quota::BucketKey::new(BucketKind::SevenDay),
            42.0,
            Some(taken + Duration::hours(84)),
        ));
        let observed = quota_observed_rates(&accounts, std::slice::from_ref(&q), &[], &cal, now());
        assert!(
            (observed[&base] - 0.42 * cap7 / 84.0).abs() < 1e-9,
            "{observed:?}"
        );
        // A snapshot older than the window says nothing about it now. Its
        // reset was 84h ahead when taken, so only the staleness check (not the
        // reset-distance check) can reject it.
        let stale_at = now() - Duration::hours(200);
        let mut stale = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, stale_at);
        stale.upsert_bucket(QuotaBucket::new(
            pill_router_core::quota::BucketKey::new(BucketKind::SevenDay),
            42.0,
            Some(stale_at + Duration::hours(84)),
        ));
        assert!(active_window(&stale.buckets[0], stale_at, stale_at).is_some());
        assert!(active_window(&stale.buckets[0], stale_at, now()).is_none());
        assert!(quota_observed_rates(&accounts, &[stale], &[], &cal, now()).is_empty());
    }

    #[test]
    fn ineligible_windows_add_no_burn() {
        let accounts = vec![acct("ag", SubscriptionProvider::Antigravity)];
        let mut b = bucket(BucketKind::FamilySevenDay, Some("claude_gpt"), 70.0, 84.0);
        b.eligible = false;
        let q = ag_quota("ag", vec![b]);
        let cal = Calibration::default();
        assert!(quota_observed_rates(&accounts, &[q], &[], &cal, now()).is_empty());
    }

    #[test]
    fn minimum_window_age_is_6h_weekly_and_1h_for_5h() {
        // Weekly window opened 1h ago: read as 6h old.
        let week = bucket(BucketKind::SevenDay, None, 6.0, 167.0);
        let r = observed_burn_usd_per_hour(&week, 120.0, now()).unwrap();
        assert!((r - 0.06 * 120.0 / 6.0).abs() < 1e-9, "{r}");
        // 5h window opened 30 minutes ago: read as 1h old.
        let five = bucket(BucketKind::FiveHour, None, 10.0, 4.5);
        let r = observed_burn_usd_per_hour(&five, 12.0, now()).unwrap();
        assert!((r - 0.1 * 12.0).abs() < 1e-9, "{r}");
    }

    fn gemini_week(id: &str, used_pct: f64, age_h: f64) -> AccountQuota {
        ag_quota(
            id,
            vec![bucket(
                BucketKind::FamilySevenDay,
                Some("gemini"),
                used_pct,
                168.0 - age_h,
            )],
        )
    }

    fn gemini_key() -> StreamKey {
        StreamKey {
            provider: SubscriptionProvider::Antigravity,
            scope: Some("gemini".into()),
        }
    }

    #[test]
    fn staggered_sequential_drain_conserves_the_pool_burn() {
        // The router drains a pool one account after another: windows open
        // staggered over 118h, each used to ~84.5%.
        let ages = [20.0, 34.0, 39.0, 43.0, 64.0, 74.0, 79.0, 118.0];
        let ids: Vec<String> = (0..ages.len()).map(|i| format!("ag{i}")).collect();
        let accounts: Vec<AccountConfig> = ids
            .iter()
            .map(|id| acct(id, SubscriptionProvider::Antigravity))
            .collect();
        let quotas: Vec<AccountQuota> = ids
            .iter()
            .zip(ages)
            .map(|(id, age)| gemini_week(id, 84.475, age))
            .collect();
        let cal = Calibration::default();
        let cap7 = cal.account_capacity(&accounts[0], WindowKind::SevenDay);
        let observed = quota_observed_rates(&accounts, &quotas, &[], &cal, now());
        let rate = observed[&gemini_key()];
        // The conserved fleet rate: every account's unexplained USD over the
        // pool's longest span.
        let conserved = ages.len() as f64 * 0.84475 * cap7 / 118.0;
        assert!((rate - conserved).abs() < 1e-9, "{rate} vs {conserved}");
        // Summing each account's own rate would inflate it ~2.4x.
        let naive: f64 = ages.iter().map(|age| 0.84475 * cap7 / age).sum();
        assert!(naive / rate > 2.0, "{naive} / {rate}");
    }

    #[test]
    fn parallel_open_and_single_account_burn_are_unchanged() {
        let accounts = vec![
            acct("a", SubscriptionProvider::Antigravity),
            acct("b", SubscriptionProvider::Antigravity),
            acct("c", SubscriptionProvider::Antigravity),
        ];
        let used = [30.0, 50.0, 10.0];
        let quotas: Vec<AccountQuota> = ["a", "b", "c"]
            .iter()
            .zip(used)
            .map(|(id, u)| gemini_week(id, u, 84.0))
            .collect();
        let cal = Calibration::default();
        let cap7 = cal.account_capacity(&accounts[0], WindowKind::SevenDay);
        // Windows opened together: the pool rate is the sum of each account's.
        let each: f64 = used.iter().map(|u| u / 100.0 * cap7 / 84.0).sum();
        let observed = quota_observed_rates(&accounts, &quotas, &[], &cal, now());
        assert!((observed[&gemini_key()] - each).abs() < 1e-9);
        // One account: its own rate.
        let one = quota_observed_rates(&accounts[..1], &quotas[..1], &[], &cal, now());
        assert!((one[&gemini_key()] - 0.3 * cap7 / 84.0).abs() < 1e-9);
        // A 5h-only account burns in its own window kind, added on top.
        let mut q5 = AccountQuota::new("d", SubscriptionProvider::Antigravity, now());
        q5.upsert_bucket(bucket(
            BucketKind::FamilyFiveHour,
            Some("gemini"),
            20.0,
            3.0,
        ));
        let mut acc = accounts.clone();
        acc.push(acct("d", SubscriptionProvider::Antigravity));
        let mut qs = quotas.clone();
        qs.push(q5);
        let cap5 = cal.account_capacity(&acc[3], WindowKind::FiveHour);
        let mixed = quota_observed_rates(&acc, &qs, &[], &cal, now());
        assert!((mixed[&gemini_key()] - (each + 0.2 * cap5 / 2.0)).abs() < 1e-9);
    }

    #[test]
    fn observed_burn_does_not_inherit_another_providers_peak() {
        let accounts = vec![
            acct("cc", SubscriptionProvider::ClaudeCode),
            acct("ag", SubscriptionProvider::Antigravity),
        ];
        let mut usage = Vec::new();
        for h in 1..=168i64 {
            let t = now() - Duration::hours(h);
            // Claude Code: a strong evening peak.
            let usd = if (17..23).contains(&t.hour()) {
                8.0
            } else {
                1.0
            };
            usage.push(row(h, "claude-opus-5-5", "acct:cc", usd));
        }
        // Antigravity: a handful of recorded hours, too few for its own shape.
        for h in 1..=3 {
            usage.push(row(h, "gemini-4-neon", "acct:ag", 0.5));
        }
        let mut p = DemandProfile::build(now(), &usage, &accounts, &[], 14);
        let cc = StreamKey::base(SubscriptionProvider::ClaudeCode);
        let ag = StreamClassifier::new(&accounts, &[])
            .classify("gemini-4-neon", "acct:ag")
            .unwrap();
        assert!(p.streams[&cc].own_shape);
        assert!(!p.streams[&ag].own_shape);
        let borrowed = p.streams[&ag].hour_shape.clone();
        assert!(
            borrowed[19] > 1.5,
            "borrows every stream's peak: {borrowed:?}"
        );
        let cc_shape = p.streams[&cc].hour_shape.clone();
        let old_base = p.streams[&ag].base_usd_per_hour;

        let rate = 50.0 * old_base;
        let observed = BTreeMap::from([(ag.clone(), rate), (cc.clone(), 1.0)]);
        p.add_observed_quota_burn(&observed);
        let s = &p.streams[&ag];
        let mean = s.hour_shape.iter().sum::<f64>() / 24.0;
        assert!((mean - 1.0).abs() < 1e-9, "{mean}");
        // Blended by weight toward flat: the steady burn dominates.
        for (h, v) in s.hour_shape.iter().enumerate() {
            let want = (old_base * borrowed[h] + rate) / (old_base + rate);
            assert!((v - want).abs() < 1e-12, "hour {h}: {v} vs {want}");
            assert!((v - 1.0).abs() < 0.2, "hour {h}: {v}");
        }
        // The peak hour no longer multiplies the observed burn.
        let peak = now() + Duration::hours(19);
        assert!(p.at(&ag, peak) < 1.1 * s.base_usd_per_hour);
        // A stream with its own recorded shape keeps it.
        assert_eq!(p.streams[&cc].hour_shape, cc_shape);
        // A stream created by the burn alone is flat.
        let mut fresh = DemandProfile::build(now(), &[], &accounts, &[], 14);
        fresh.add_observed_quota_burn(&BTreeMap::from([(ag.clone(), 2.0)]));
        assert!(fresh.streams[&ag].hour_shape.iter().all(|v| *v == 1.0));
    }

    #[test]
    fn an_old_barely_used_window_never_dilutes_a_busy_one() {
        let accounts = vec![
            acct("busy", SubscriptionProvider::Antigravity),
            acct("old", SubscriptionProvider::Antigravity),
        ];
        // busy: 50% in a window opened 10h ago; old: 1% over 160h.
        let quotas = vec![
            gemini_week("busy", 50.0, 10.0),
            gemini_week("old", 1.0, 160.0),
        ];
        let cal = Calibration::default();
        let cap7 = cal.account_capacity(&accounts[0], WindowKind::SevenDay);
        let rate = quota_observed_rates(&accounts, &quotas, &[], &cal, now())[&gemini_key()];
        // The pool burns at least as fast as its busiest lane alone.
        assert!((rate - 0.05 * cap7).abs() < 1e-9, "{rate}");
        assert!(rate > 10.0 * 0.51 * cap7 / 160.0);
    }

    #[test]
    fn a_re_anchored_segment_pools_apart_from_whole_windows() {
        let accounts = vec![
            acct("redeemed", SubscriptionProvider::Antigravity),
            acct("whole", SubscriptionProvider::Antigravity),
        ];
        // redeemed: its window opened 100h ago, dropped to 0% by a redemption
        // 10h ago and is back at 30%. whole: 10% over 100h.
        let quotas = vec![
            gemini_week("redeemed", 30.0, 100.0),
            gemini_week("whole", 10.0, 100.0),
        ];
        let reading = |util: f64, h_ago: i64| CalibrationSample {
            account_id: "redeemed".into(),
            tier_key: "antigravity:pro".into(),
            kind: WindowKind::SevenDay,
            scope: Some("gemini".into()),
            spent_usd: 0.0,
            utilization_frac: util,
            observed_at: now() - Duration::hours(h_ago),
            window_opened: Some(now() - Duration::hours(100)),
        };
        let history = vec![reading(0.6, 20), reading(0.0, 10)];
        let cal = Calibration::default();
        let cap7 = cal.account_capacity(&accounts[0], WindowKind::SevenDay);
        let rate =
            quota_observed_rates_with_history(&accounts, &quotas, &[], &cal, &history, now())
                [&gemini_key()];
        // 30% over the 10h since the drop, plus 10% over 100h.
        let want = 0.3 * cap7 / 10.0 + 0.1 * cap7 / 100.0;
        assert!((rate - want).abs() < 1e-9, "{rate} vs {want}");
        assert!(rate > 5.0 * 0.4 * cap7 / 100.0);
    }
}
