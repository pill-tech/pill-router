//! Capacity calibration: API-equivalent USD per full 5h / 7d window per plan tier.
//!
//! A sample is "this account spent `spent_usd` of API-equivalent value since its
//! window opened, and the provider reports the window `utilization_frac` full".
//! `spent / utilization_frac` estimates the value of a full window. Per tier we
//! take the median of per-account medians over accounts with at least two
//! samples. Uncalibrated tiers borrow the median `$ / nominal weight` ratio of
//! calibrated account-wide tiers; with nothing calibrated we fall back to
//! absolute defaults. An Antigravity 5h window is always worth a fixed share
//! of its tier's week ([`ANTIGRAVITY_5H_SHARE_OF_WEEK`]).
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
//!
//! A redemption that keeps the window's clock drops utilization inside one
//! window while recorded value keeps counting from the open. The drop starts
//! a new segment ([`CalibrationSample::drops_below`]); readings after it are
//! valued against it (value and utilization added since), and the drop itself
//! gives no estimate.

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
/// What a full Antigravity 5h window is worth, as a share of the tier's full
/// week. Measured from the quota windows alone: emptying one 5h window takes
/// a quarter of the week, on Team and Ultra plans alike. Measured on Gemini
/// windows only: Ultra's third-party lane uses the same share, unmeasured.
pub const ANTIGRAVITY_5H_SHARE_OF_WEEK: f64 = 0.25;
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
/// Two readings of one window whose utilization differs by less than this
/// repeat one observation.
pub(crate) const SAME_OBSERVATION_TOLERANCE: f64 = 0.01;
/// A fall in utilization inside one window of at least this much is a
/// same-window drop (a redemption that keeps the window's clock) and starts a
/// new segment. Smaller dips are poll jitter (two writers set `used_pct`).
pub(crate) const MIN_SEGMENT_DROP_UTIL: f64 = MIN_SAMPLE_UTILIZATION;

/// Whether utilization falling from `prev_u` to `cur_u` inside one window is
/// a same-window drop ([`MIN_SEGMENT_DROP_UTIL`], with slack so an exact
/// five-point fall counts). The one drop rule calibration, metering and
/// history dedup share.
pub(crate) fn is_segment_drop(prev_u: f64, cur_u: f64) -> bool {
    prev_u.is_finite() && cur_u.is_finite() && prev_u - cur_u >= MIN_SEGMENT_DROP_UTIL - 1e-9
}

/// Whether two window open times name the same window
/// ([`SAME_WINDOW_TOLERANCE_SECS`]).
pub fn same_window(a: DateTime<Utc>, b: DateTime<Utc>) -> bool {
    (a - b).num_seconds().abs() <= SAME_WINDOW_TOLERANCE_SECS
}

/// Default (uncalibrated) USD value of one full window for a tier.
pub fn nominal_window_usd(tier_key: &str, kind: WindowKind) -> f64 {
    let weight = nominal_tier_weight(tier_of_key(tier_key));
    match kind {
        WindowKind::SevenDay => weight * DEFAULT_USD_PER_WEIGHT_7D,
        WindowKind::FiveHour if is_antigravity_key(tier_key) => {
            weight * DEFAULT_USD_PER_WEIGHT_7D * ANTIGRAVITY_5H_SHARE_OF_WEEK
        }
        WindowKind::FiveHour => weight * DEFAULT_USD_PER_WEIGHT_5H,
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

/// [`active_window`] of `bucket`, one of `quota`'s windows, as of when it
/// was read: the account's last poll, or the stored time of a window this
/// process has not read itself ([`QuotaBucket::stored_at`]). A stored window
/// counts only until its reset: the router may have been down past it, and
/// nothing says what the window after it holds.
pub(crate) fn quota_window(
    quota: &AccountQuota,
    bucket: &QuotaBucket,
    now: DateTime<Utc>,
) -> Option<ActiveWindow> {
    let read_at = match bucket.stored_at {
        Some(_) if bucket.resets_at.is_none_or(|r| r <= now) => return None,
        Some(at) => at,
        None => quota.updated_at,
    };
    active_window(bucket, read_at, now)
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
        // Antigravity reports its no-cost tier as `free-tier`.
        "free" | "free_tier" => 0.2,
        "" | "pro" | "plus" | "standard" | "individual" => 1.0,
        // Google AI Pro and Google Workspace Gemini Team Standard.
        "g1_pro_tier" | "g1_pro" | "ws_gemini_teams_standard_tier" | "ws_gemini_teams_standard" => {
            1.0
        }
        "team" => 1.5,
        "business" | "enterprise" => 2.0,
        "max_5x" | "max5x" | "max" | "promax" | "pro_max" => 5.0,
        "max_20x" | "max20x" => 20.0,
        // Google AI Ultra, as Antigravity reports it (`g1-ultra-tier`).
        "ultra" | "g1_ultra_tier" | "g1_ultra" | "ai_ultra" => 10.0,
        // Google Workspace Gemini Team Premium: measured at about a quarter
        // of an Ultra account, in the 5h and the weekly window alike. Team
        // Standard (above) was never measured and keeps the Pro-level 1.0.
        "ws_gemini_teams_premium_tier" | "ws_gemini_teams_premium" => 2.5,
        other => {
            // `<n>x` style tiers, e.g. "10x".
            other
                .trim_end_matches('x')
                .rsplit('_')
                .next()
                .and_then(|n| n.parse::<f64>().ok())
                // `inf` / `nan` parse as floats but weigh nothing sensible.
                .filter(|n| n.is_finite() && *n > 0.0)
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
        .then_some(self.spent_usd / self.utilization_frac)
        .filter(|v| {
            *v >= MIN_CALIBRATION_NOMINAL_SHARE * nominal_window_usd(&self.tier_key, self.kind)
        })
    }

    /// Whether both readings are of one account, window kind and family.
    pub fn same_lane(&self, other: &CalibrationSample) -> bool {
        self.account_id == other.account_id && self.kind == other.kind && self.scope == other.scope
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
            && (self.utilization_frac - other.utilization_frac).abs() < SAME_OBSERVATION_TOLERANCE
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

    /// Whether this reading, taken after `prev` in the same window, is a
    /// same-window drop that starts a new segment: at least
    /// [`MIN_SEGMENT_DROP_UTIL`] below `prev` ([`is_segment_drop`]). A smaller
    /// dip stays in its segment.
    pub fn drops_below(&self, prev: &CalibrationSample) -> bool {
        is_segment_drop(prev.utilization_frac, self.utilization_frac)
    }

    /// Whether this reading can anchor a segment: finite and non-negative,
    /// even below [`MIN_SAMPLE_UTILIZATION`] (a redemption back to 0%).
    fn can_anchor(&self) -> bool {
        self.utilization_frac.is_finite()
            && self.utilization_frac >= 0.0
            && self.spent_usd.is_finite()
            && self.spent_usd >= 0.0
    }

    /// Estimated USD value of a full window from the value and utilization
    /// added since `anchor`, the drop that opened this reading's segment.
    /// `None` when the rise is under [`MIN_SAMPLE_UTILIZATION`] or values a
    /// full window below the calibration floor
    /// ([`MIN_CALIBRATION_NOMINAL_SHARE`]).
    fn segment_window_usd(&self, anchor: &CalibrationSample) -> Option<f64> {
        let eff_u = self.utilization_frac - anchor.utilization_frac;
        let eff_spent = self.spent_usd - anchor.spent_usd;
        // Tolerance so an exact five-point rise counts.
        (eff_u.is_finite()
            && eff_u >= MIN_SAMPLE_UTILIZATION - 1e-9
            && eff_spent.is_finite()
            && eff_spent > 0.0
            && eff_spent
                >= eff_u
                    * MIN_CALIBRATION_NOMINAL_SHARE
                    * nominal_window_usd(&self.tier_key, self.kind))
        .then_some(eff_spent / eff_u)
    }
}

/// Chronological order of readings: `(observed_at, utilization_frac)`.
pub(crate) fn observation_order(
    a: &CalibrationSample,
    b: &CalibrationSample,
) -> std::cmp::Ordering {
    a.observed_at.cmp(&b.observed_at).then(
        a.utilization_frac
            .partial_cmp(&b.utilization_frac)
            .unwrap_or(std::cmp::Ordering::Equal),
    )
}

/// Where the active (latest) segment starts in `window`: chronologically
/// ordered readings of one account, window kind, family and window. A
/// reading that [`CalibrationSample::drops_below`] the one before it starts
/// a segment; with no drop the whole window is one segment (`0`).
pub(crate) fn active_segment_start(window: &[&CalibrationSample]) -> usize {
    window
        .windows(2)
        .rposition(|p| p[1].drops_below(p[0]))
        .map_or(0, |i| i + 1)
}

/// Split one lane's readings into windows, each in chronological order: a
/// reading opens a new window when it is not within the tolerance of the
/// first reading of the current one.
fn split_windows(mut lane: Vec<&CalibrationSample>) -> Vec<Vec<&CalibrationSample>> {
    lane.sort_by_key(|s| s.window_opened);
    let mut windows: Vec<Vec<&CalibrationSample>> = Vec::new();
    for s in lane {
        match windows.last_mut() {
            Some(w) if w[0].in_same_window(s) => w.push(s),
            _ => windows.push(vec![s]),
        }
    }
    for w in &mut windows {
        w.sort_by(|a, b| observation_order(a, b));
    }
    windows
}

/// The readings of `pool` in the active (latest) segment of their account,
/// window kind, family and window ([`active_segment_start`]). Readings
/// without a known window are left out.
pub(crate) fn active_segment_readings<'a>(
    pool: &[&'a CalibrationSample],
) -> Vec<&'a CalibrationSample> {
    type Lane = (String, WindowKind, Option<String>);
    let mut lanes: BTreeMap<Lane, Vec<&CalibrationSample>> = BTreeMap::new();
    for s in pool.iter().copied().filter(|s| s.window_opened.is_some()) {
        lanes
            .entry((s.account_id.clone(), s.kind, s.scope.clone()))
            .or_default()
            .push(s);
    }
    let mut out = Vec::new();
    for lane in lanes.into_values() {
        for w in split_windows(lane) {
            let start = active_segment_start(&w);
            out.extend_from_slice(&w[start..]);
        }
    }
    out
}

/// Whether `a` and `b` repeat one observation
/// ([`CalibrationSample::same_observation`]) within the active segment of
/// their window: both must be in `active` ([`active_segment_readings`]), so
/// a reading after a same-window drop that revisits a pre-drop utilization
/// is not a repeat of it. Readings without a known window compare on
/// utilization alone.
pub(crate) fn repeats_in_active_segment(
    active: &[&CalibrationSample],
    a: &CalibrationSample,
    b: &CalibrationSample,
) -> bool {
    a.same_observation(b)
        && (a.window_opened.is_none()
            || b.window_opened.is_none()
            || (active.contains(&a) && active.contains(&b)))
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

/// Whether `key` ([`tier_key`]) names an Antigravity tier.
pub(crate) fn is_antigravity_key(key: &str) -> bool {
    key.split_once(':')
        .is_some_and(|(p, _)| p == SubscriptionProvider::Antigravity.as_str())
}

impl Calibration {
    pub fn from_samples(samples: &[CalibrationSample]) -> Self {
        // (tier, kind) -> (account, family) -> estimates
        type Groups = BTreeMap<(String, Option<String>), Vec<f64>>;
        let mut grouped: BTreeMap<(String, WindowKind), Groups> = BTreeMap::new();
        for Kept {
            sample: s,
            estimate,
        } in kept_samples(samples)
        {
            if let Some(v) = estimate {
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
        // unit and must not set the ratio other providers borrow. Nor does
        // any Antigravity reading, however it is scoped.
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
                if scope.is_none() && !is_antigravity_key(&key.0) {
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

    /// USD value of one full window for this tier. An Antigravity 5h window
    /// is [`ANTIGRAVITY_5H_SHARE_OF_WEEK`] of the tier's week, wherever that
    /// week's value came from, and reports the week's source.
    pub fn capacity(&self, tier_key: &str, kind: WindowKind) -> TierCalibration {
        if kind == WindowKind::FiveHour && is_antigravity_key(tier_key) {
            let week = self.capacity(tier_key, WindowKind::SevenDay);
            return TierCalibration {
                kind,
                usd_per_window: week.usd_per_window * ANTIGRAVITY_5H_SHARE_OF_WEEK,
                ..week
            };
        }
        if let Some((v, n)) = self.measured.get(&(tier_key.to_string(), kind)) {
            return TierCalibration {
                tier_key: tier_key.to_string(),
                kind,
                usd_per_window: *v,
                source: CalibrationSource::Measured,
                accounts: *n,
            };
        }
        match self.ratio.get(&kind) {
            Some(r) => TierCalibration {
                tier_key: tier_key.to_string(),
                kind,
                usd_per_window: r * nominal_tier_weight(tier_of_key(tier_key)),
                source: CalibrationSource::Borrowed,
                accounts: 0,
            },
            None => TierCalibration {
                tier_key: tier_key.to_string(),
                kind,
                usd_per_window: nominal_window_usd(tier_key, kind),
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

/// A reading calibration keeps, with the full-window value it estimates
/// (`None` for a same-window drop, which only anchors its segment).
struct Kept<'a> {
    sample: &'a CalibrationSample,
    estimate: Option<f64>,
}

/// The readings calibration may use. Readings without a known window are all
/// kept (older behavior) and estimate [`CalibrationSample::full_window_usd`].
/// Readings with one are grouped per tier, account, window kind and family
/// (a plan change starts a new lane on purpose: readings priced at different
/// tiers never judge each other), split into windows, walked in the order
/// they were taken (`(observed_at, utilization_frac)`), and kept by the rule
/// [`CalibrationHistory::push`] uses: each must
/// [`CalibrationSample::counts_after`] the last kept one. A repeat is
/// dropped, and a rise counts only with enough value recorded since.
///
/// A drop ([`CalibrationSample::drops_below`] the last kept reading: a
/// redemption that keeps the window's clock) is kept without discarding the
/// readings before it, even below [`MIN_SAMPLE_UTILIZATION`], and starts a
/// segment: it estimates nothing itself (its value mixes both segments), and
/// later readings estimate from the value and utilization added since it.
fn kept_samples(samples: &[CalibrationSample]) -> Vec<Kept<'_>> {
    type Lane = (String, String, WindowKind, Option<String>);
    let mut out = Vec::new();
    let mut lanes: BTreeMap<Lane, Vec<&CalibrationSample>> = BTreeMap::new();
    for s in samples {
        if s.window_opened.is_none() {
            out.push(Kept {
                sample: s,
                estimate: s.full_window_usd(),
            });
        } else if s.full_window_usd().is_some() || s.can_anchor() {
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
    for lane in lanes.into_values() {
        for w in split_windows(lane) {
            let mut prev: Option<&CalibrationSample> = None;
            let mut anchor: Option<&CalibrationSample> = None;
            for s in w {
                if prev.is_some_and(|p| s.drops_below(p)) {
                    out.push(Kept {
                        sample: s,
                        estimate: None,
                    });
                    prev = Some(s);
                    anchor = Some(s);
                    continue;
                }
                let Some(full) = s.full_window_usd() else {
                    continue;
                };
                if prev.is_some_and(|p| !s.counts_after(p)) {
                    continue;
                }
                out.push(Kept {
                    sample: s,
                    estimate: match anchor {
                        None => Some(full),
                        Some(a) => s.segment_window_usd(a),
                    },
                });
                prev = Some(s);
            }
        }
    }
    out
}

/// One reading of an account's quota as it stands.
pub(crate) struct CurrentReading {
    pub sample: CalibrationSample,
    /// Read by an earlier process, or kept from storage by a poll that could
    /// not read it ([`QuotaBucket::stored_at`]).
    pub stored: bool,
}

/// The samples of an account's quota that count beside `recorded`, the
/// readings taken before: every window this process read, and a window still
/// as loaded from storage only while nothing is recorded for it. Live quota
/// runs ahead of what polls store, so after a reading the stored number may
/// be the older one, and would look like a reset.
pub fn derive_samples(
    account: &AccountConfig,
    quota: &AccountQuota,
    usage: &[UsageRollup],
    recorded: &[CalibrationSample],
    now: DateTime<Utc>,
) -> Vec<CalibrationSample> {
    current_readings(account, quota, usage, now)
        .into_iter()
        .filter(|r| !r.stored || !recorded.iter().any(|x| x.same_lane(&r.sample)))
        .map(|r| r.sample)
        .collect()
}

/// Read one sample per window kind from an account's live quota and its
/// API-equivalent burn since the window opened (`resets_at - window length`),
/// both as of when the window was read ([`quota_window`]).
///
/// Accounts with per-family windows (Antigravity) give one sample per family
/// and window, counting the rows whose model draws from that family's bucket
/// ([`resolve_buckets`]). Rows recorded without a value are valued at
/// reference prices from their tokens.
pub(crate) fn current_readings(
    account: &AccountConfig,
    quota: &AccountQuota,
    usage: &[UsageRollup],
    now: DateTime<Utc>,
) -> Vec<CurrentReading> {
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
        // An estimated window is never a reading: nothing learns from it.
        let mut buckets: Vec<_> = quota
            .buckets
            .iter()
            .filter(|b| !b.estimated)
            .filter(|b| b.key.kind == bucket_kind && b.key.scope.is_none())
            .take(1)
            .collect();
        if buckets.is_empty() {
            buckets = quota
                .buckets
                .iter()
                .filter(|b| !b.estimated)
                .filter(|b| b.key.kind == family_kind && b.key.scope.is_some())
                .collect();
        }
        for b in buckets {
            let Some(w) = quota_window(quota, b, now) else {
                continue;
            };
            let stored = b.stored_at.is_some();
            out.push(CurrentReading {
                sample: CalibrationSample {
                    account_id: account.id.clone(),
                    tier_key: tier_key(account.provider, &account.plan_tier),
                    kind,
                    scope: b.key.scope.clone(),
                    spent_usd: w.recorded_usd(account, quota, b, usage),
                    utilization_frac: b.used_pct / 100.0,
                    observed_at: if stored { w.at } else { now },
                    window_opened: Some(w.opened),
                },
                stored,
            });
        }
    }
    out
}

/// Whether `q[j]` must outlive older readings so a same-window drop stays
/// recognisable: it is the reading just before a drop still in `q` (a drop
/// first in its window would read as no drop), or a drop whose window still
/// has a later reading (or is the latest), which later readings are valued
/// from.
fn anchors_segment(q: &VecDeque<CalibrationSample>, j: usize) -> bool {
    let before_drop =
        j + 1 < q.len() && q[j].in_same_window(&q[j + 1]) && q[j + 1].drops_below(&q[j]);
    let live_drop = j >= 1
        && q[j - 1].in_same_window(&q[j])
        && q[j].drops_below(&q[j - 1])
        && (q.back().is_some_and(|b| q[j].in_same_window(b))
            || (j + 1..q.len()).any(|k| q[j].in_same_window(&q[k])));
    before_drop || live_drop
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
    /// A same-window drop ([`CalibrationSample::drops_below`] the latest) is
    /// recorded even below [`MIN_SAMPLE_UTILIZATION`] (a redemption back to
    /// 0%), as the anchor later readings of its segment are valued against;
    /// a low reading that is not such a drop (an idle fresh window) is not.
    /// Past the per-key limit the oldest reading goes, except a drop still
    /// in use and the reading just before it ([`anchors_segment`]).
    /// Returns whether the sample was recorded.
    pub fn push(&mut self, s: CalibrationSample) -> bool {
        let key = (s.account_id.clone(), s.kind, s.scope.clone());
        let last = self.samples.get(&key).and_then(|q| q.back());
        let anchors = s.can_anchor()
            && last.is_some_and(|last| last.in_same_window(&s) && s.drops_below(last));
        if s.full_window_usd().is_none() && !anchors {
            return false;
        }
        if last.is_some_and(|last| !s.counts_after(last)) {
            return false;
        }
        let q = self.samples.entry(key).or_default();
        q.push_back(s);
        while q.len() > self.per_key_limit {
            // Oldest reading that no segment needs; the oldest of all only
            // when every slot is needed.
            let i = (0..q.len()).find(|&j| !anchors_segment(q, j)).unwrap_or(0);
            q.remove(i);
        }
        true
    }

    /// Whether a sample of `s`'s account, window kind and family is recorded.
    pub(crate) fn has_lane(&self, s: &CalibrationSample) -> bool {
        self.samples
            .get(&(s.account_id.clone(), s.kind, s.scope.clone()))
            .is_some_and(|q| !q.is_empty())
    }

    /// The recorded samples of `account_id`, each window kind and family in
    /// the order they were recorded.
    pub fn of_account(&self, account_id: &str) -> Vec<CalibrationSample> {
        self.samples
            .iter()
            .filter(|((id, _, _), _)| id == account_id)
            .flat_map(|(_, q)| q.iter().cloned())
            .collect()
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
    fn google_ai_ultra_tier_scales_borrowed_nominal_and_floor_values_tenfold() {
        let ultra = "antigravity:g1-ultra-tier";
        let pro = "antigravity:g1-pro-tier";
        // Nothing measured: the nominal window is 10x a base-weight tier's.
        let none = Calibration::default();
        let n = none.capacity(ultra, WindowKind::SevenDay);
        assert_eq!(n.source, CalibrationSource::Nominal);
        assert!((n.usd_per_window - 10.0 * DEFAULT_USD_PER_WEIGHT_7D).abs() < 1e-9);
        let n5 = none.capacity(ultra, WindowKind::FiveHour);
        assert_eq!(n5.usd_per_window, 0.25 * n.usd_per_window);

        // An account-wide measurement elsewhere: Ultra borrows 10x the ratio.
        let samples = vec![
            s("a", "claude_code:max_5x", WindowKind::SevenDay, 250.0, 0.5),
            s("a", "claude_code:max_5x", WindowKind::SevenDay, 250.0, 0.5),
        ];
        let cal = Calibration::from_samples(&samples);
        // 500 / weight 5 = 100 per weight unit.
        let u = cal.capacity(ultra, WindowKind::SevenDay);
        assert_eq!(u.source, CalibrationSource::Borrowed);
        assert!((u.usd_per_window - 1000.0).abs() < 1e-9);
        let p = cal.capacity(pro, WindowKind::SevenDay);
        assert!((u.usd_per_window / p.usd_per_window - 10.0).abs() < 1e-9);

        // The sample floor scales too: 5% of $1,200 a week, of $300 per 5h.
        let floor7 =
            MIN_CALIBRATION_NOMINAL_SHARE * nominal_window_usd(ultra, WindowKind::SevenDay);
        let floor5 =
            MIN_CALIBRATION_NOMINAL_SHARE * nominal_window_usd(ultra, WindowKind::FiveHour);
        assert!((floor7 - 60.0).abs() < 1e-9 && (floor5 - 15.0).abs() < 1e-9);
        let read = |kind, spent| s("g", ultra, kind, spent, 0.1).full_window_usd();
        assert_eq!(read(WindowKind::SevenDay, 5.9), None);
        assert!((read(WindowKind::SevenDay, 6.1).unwrap() - 61.0).abs() < 1e-9);
        assert_eq!(read(WindowKind::FiveHour, 1.49), None);
        assert!((read(WindowKind::FiveHour, 1.51).unwrap() - 15.1).abs() < 1e-9);
        // A value a base-weight tier keeps is below the Ultra floor.
        assert!(
            s("g", pro, WindowKind::SevenDay, 0.7, 0.1)
                .full_window_usd()
                .is_some()
        );
        assert_eq!(read(WindowKind::SevenDay, 0.7), None);

        // Ultra's own measurements win over the borrowed value, once each
        // family window has two readings above the floor.
        let fam = |spent: f64| CalibrationSample {
            scope: Some("gemini".into()),
            ..s("g", ultra, WindowKind::SevenDay, spent, 0.5)
        };
        let mut with_ultra = samples.clone();
        with_ultra.extend([fam(400.0), fam(400.0)]);
        let m = Calibration::from_samples(&with_ultra).capacity(ultra, WindowKind::SevenDay);
        assert_eq!(m.source, CalibrationSource::Measured);
        assert!((m.usd_per_window - 800.0).abs() < 1e-9);
        // Family readings never set the ratio other tiers borrow.
        let p2 = Calibration::from_samples(&with_ultra).capacity(pro, WindowKind::SevenDay);
        assert!((p2.usd_per_window - 100.0).abs() < 1e-9);
    }

    #[test]
    fn workspace_team_premium_weighs_a_quarter_of_ultra_and_standard_like_pro() {
        let premium = "antigravity:ws-gemini-teams-premium-tier";
        let standard = "antigravity:ws-gemini-teams-standard-tier";
        let free = "antigravity:free-tier";
        // Nominal: Team Premium is 2.5x a base tier, Team Standard 1x, free 0.2x.
        let none = Calibration::default();
        for (tier, w) in [(premium, 2.5), (standard, 1.0), (free, 0.2)] {
            let n = none.capacity(tier, WindowKind::SevenDay);
            assert_eq!(n.source, CalibrationSource::Nominal, "{tier}");
            assert!(
                (n.usd_per_window - w * DEFAULT_USD_PER_WEIGHT_7D).abs() < 1e-9,
                "{tier}"
            );
            assert!(
                (nominal_window_usd(tier, WindowKind::SevenDay) - w * DEFAULT_USD_PER_WEIGHT_7D)
                    .abs()
                    < 1e-9,
                "{tier}"
            );
            assert!(
                (nominal_window_usd(tier, WindowKind::FiveHour)
                    - 0.25 * w * DEFAULT_USD_PER_WEIGHT_7D)
                    .abs()
                    < 1e-9,
                "{tier}"
            );
        }
        let ultra = none.capacity("antigravity:g1-ultra-tier", WindowKind::SevenDay);
        let seat = none.capacity(premium, WindowKind::SevenDay);
        assert_eq!(ultra.usd_per_window, 4.0 * seat.usd_per_window);

        // Borrowed: 500 / weight 5 = 100 per weight unit.
        let samples = vec![
            s("a", "claude_code:max_5x", WindowKind::SevenDay, 250.0, 0.5),
            s("a", "claude_code:max_5x", WindowKind::SevenDay, 250.0, 0.5),
        ];
        let cal = Calibration::from_samples(&samples);
        let p = cal.capacity(premium, WindowKind::SevenDay);
        assert_eq!(p.source, CalibrationSource::Borrowed);
        assert!((p.usd_per_window - 250.0).abs() < 1e-9);
        let st = cal.capacity(standard, WindowKind::SevenDay);
        assert_eq!(st.source, CalibrationSource::Borrowed);
        assert!((st.usd_per_window - 100.0).abs() < 1e-9);
        assert!((p.usd_per_window / st.usd_per_window - 2.5).abs() < 1e-9);

        // The sample floor scales with the weight: 5% of the nominal window.
        let floor =
            |tier| MIN_CALIBRATION_NOMINAL_SHARE * nominal_window_usd(tier, WindowKind::SevenDay);
        assert!((floor(premium) - 15.0).abs() < 1e-9);
        assert!((floor(standard) - 6.0).abs() < 1e-9);
        let read = |tier, spent| s("g", tier, WindowKind::SevenDay, spent, 0.1).full_window_usd();
        assert_eq!(read(premium, 1.49), None);
        assert!((read(premium, 1.51).unwrap() - 15.1).abs() < 1e-9);
        assert_eq!(read(standard, 0.59), None);
        assert!((read(standard, 0.61).unwrap() - 6.1).abs() < 1e-9);
    }

    /// The 5h window of an Antigravity tier is exactly a quarter of its week
    /// and names the week's source, nominal, borrowed or measured, even with
    /// 5h readings of its own or a 5h ratio to borrow. Other tiers keep
    /// theirs.
    #[test]
    fn an_antigravity_five_hour_window_is_a_quarter_of_its_week() {
        let (five, week) = (WindowKind::FiveHour, WindowKind::SevenDay);
        let tiers = [
            "antigravity:g1-ultra-tier",
            "antigravity:ws-gemini-teams-premium-tier",
            "antigravity:ws-gemini-teams-standard-tier",
            "antigravity:default",
        ];
        let check = |cal: &Calibration, tier: &str, source| {
            let (f, w) = (cal.capacity(tier, five), cal.capacity(tier, week));
            assert_eq!((f.kind, w.kind), (five, week));
            assert_eq!(f.usd_per_window, w.usd_per_window / 4.0, "{tier}");
            assert_eq!((f.source, w.source), (source, source), "{tier}");
            assert_eq!(f.accounts, w.accounts, "{tier}");
            assert_eq!(
                nominal_window_usd(tier, five),
                nominal_window_usd(tier, week) / 4.0,
                "{tier}"
            );
        };
        let twice = |s: CalibrationSample| [s.clone(), s];
        let max = "claude_code:max_5x";
        let lent = [
            twice(s("a", max, five, 40.0, 0.5)),
            twice(s("a", max, week, 250.0, 0.5)),
        ]
        .concat();
        for tier in tiers {
            check(&Calibration::default(), tier, CalibrationSource::Nominal);
            let cal = Calibration::from_samples(&lent);
            check(&cal, tier, CalibrationSource::Borrowed);
            // Only a 5h ratio to borrow: the week is nominal, so is the 5h.
            let cal = Calibration::from_samples(&lent[..2]);
            check(&cal, tier, CalibrationSource::Nominal);
            let own = |kind, spent| CalibrationSample {
                scope: Some("gemini".into()),
                ..s("g", tier, kind, spent, 0.5)
            };
            let mut measured = lent.clone();
            measured.extend(twice(own(five, 300.0)));
            measured.extend(twice(own(week, 700.0)));
            let cal = Calibration::from_samples(&measured);
            check(&cal, tier, CalibrationSource::Measured);
            assert!((cal.capacity(tier, week).usd_per_window - 1400.0).abs() < 1e-9);
        }
        // A tier of another provider keeps its 5h default and ratio.
        for tier in ["claude_code:pro", "codex:pro", "muse:standard"] {
            let n = Calibration::default().capacity(tier, five);
            assert_eq!(n.usd_per_window, DEFAULT_USD_PER_WEIGHT_5H);
            assert_eq!(nominal_window_usd(tier, five), DEFAULT_USD_PER_WEIGHT_5H);
            let b = Calibration::from_samples(&lent).capacity(tier, five);
            assert_eq!(b.source, CalibrationSource::Borrowed);
            assert!((b.usd_per_window - 16.0).abs() < 1e-9);
        }
    }

    /// Whatever Antigravity readings a history holds, with a family or
    /// account-wide, the sizes of the other tiers are the same without them:
    /// measured, borrowed and nominal.
    #[test]
    fn antigravity_readings_never_move_another_tiers_size() {
        let antigravity: Vec<CalibrationSample> = [
            "antigravity:g1-ultra-tier",
            "antigravity:ws-gemini-teams-premium-tier",
        ]
        .into_iter()
        .flat_map(|t| [(t, None), (t, Some("gemini".to_string()))])
        .flat_map(|(t, scope)| {
            [WindowKind::FiveHour, WindowKind::SevenDay]
                .into_iter()
                .flat_map(move |kind| {
                    let one = CalibrationSample {
                        scope: scope.clone(),
                        ..s("g", t, kind, 900.0, 0.5)
                    };
                    [one.clone(), one]
                })
        })
        .collect();
        let max = "claude_code:max_20x";
        let week = s("a", max, WindowKind::SevenDay, 1000.0, 0.5);
        let five = s("a", max, WindowKind::FiveHour, 90.0, 0.5);
        let histories = [
            vec![],
            vec![week.clone(), week.clone()],
            vec![week.clone(), week, five.clone(), five],
        ];
        for own in histories {
            let mut with = own.clone();
            with.extend(antigravity.clone());
            let (own, with) = (
                Calibration::from_samples(&own),
                Calibration::from_samples(&with),
            );
            for tier in [max, "claude_code:pro", "codex:pro", "codex:plus"] {
                for kind in [WindowKind::FiveHour, WindowKind::SevenDay] {
                    assert_eq!(with.capacity(tier, kind), own.capacity(tier, kind));
                }
            }
        }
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
        assert_eq!(nominal_tier_weight("promax"), 5.0);
        assert_eq!(nominal_tier_weight("Pro-Max"), 5.0);
        assert_eq!(nominal_tier_weight("pro_max"), 5.0);
        assert_eq!(nominal_tier_weight("ultra"), 10.0);
        assert_eq!(nominal_tier_weight("g1-ultra-tier"), 10.0);
        assert_eq!(nominal_tier_weight("g1_ultra_tier"), 10.0);
        assert_eq!(nominal_tier_weight("g1-ultra"), 10.0);
        assert_eq!(nominal_tier_weight("AI-Ultra"), 10.0);
        assert_eq!(nominal_tier_weight("g1-pro-tier"), 1.0);
        assert_eq!(nominal_tier_weight("g1-pro"), 1.0);
        assert_eq!(nominal_tier_weight("ws-gemini-teams-premium-tier"), 2.5);
        assert_eq!(nominal_tier_weight("WS_GEMINI_TEAMS_PREMIUM"), 2.5);
        assert_eq!(nominal_tier_weight("ws-gemini-teams-standard-tier"), 1.0);
        assert_eq!(nominal_tier_weight("ws_gemini_teams_standard"), 1.0);
        assert_eq!(nominal_tier_weight("free-tier"), 0.2);
        assert_eq!(nominal_tier_weight("Free"), 0.2);
        // Unknown named tiers stay at the base weight.
        assert_eq!(nominal_tier_weight("10x"), 10.0);
        assert_eq!(nominal_tier_weight("mystery"), 1.0);
        // Non-finite numbers never become weights.
        for t in ["inf", "infinity", "nan", "inf_x", "1e400x"] {
            assert_eq!(nominal_tier_weight(t), 1.0, "{t}");
        }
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
        let samples = derive_samples(&acct, &q, &usage, &[], now);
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
        let samples = derive_samples(&acct, &q, &usage, &[], now);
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
        let utils = |kept: Vec<Kept>| -> Vec<f64> {
            kept.iter().map(|k| k.sample.utilization_frac).collect()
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

    /// A pro weekly reading taken `hours` after `opened()`.
    fn at(spent: f64, util: f64, hours: i64) -> CalibrationSample {
        CalibrationSample {
            observed_at: opened() + Duration::hours(hours),
            ..w(spent, util, opened())
        }
    }

    fn weekly_pro(samples: &[CalibrationSample]) -> TierCalibration {
        Calibration::from_samples(samples).capacity("claude_code:pro", WindowKind::SevenDay)
    }

    fn assert_measured(samples: &[CalibrationSample], want: f64) {
        let c = weekly_pro(samples);
        assert_eq!(c.source, CalibrationSource::Measured, "{samples:?}");
        assert!(
            (c.usd_per_window - want).abs() < 1e-6,
            "{} != {want}",
            c.usd_per_window
        );
    }

    /// Review N1: true size $100, a redemption at 80% drops use to 5% while
    /// recorded value keeps counting from the open. More readings after the
    /// drop than before it must not move capacity off $100 (dividing the
    /// window's whole value by post-drop use read about $463.8).
    #[test]
    fn readings_after_a_drop_are_valued_from_the_drop() {
        let pre = [
            at(10.0, 0.10, 10),
            at(30.0, 0.30, 20),
            at(50.0, 0.50, 30),
            at(80.0, 0.80, 40),
        ];
        let drop = at(85.0, 0.05, 50);
        let post = [
            at(95.0, 0.15, 60),
            at(115.0, 0.35, 70),
            at(135.0, 0.55, 80),
            at(155.0, 0.75, 90),
            at(175.0, 0.95, 100),
        ];
        let mut readings: Vec<_> = pre.to_vec();
        readings.push(drop.clone());
        readings.extend(post.iter().cloned());
        assert_measured(&readings, 100.0);

        // Every reading is kept; the drop estimates nothing itself.
        let kept = kept_samples(&readings);
        assert_eq!(kept.len(), 10);
        let estimates: Vec<Option<f64>> = kept.iter().map(|k| k.estimate).collect();
        assert_eq!(estimates[4], None);
        assert!(
            estimates.iter().flatten().all(|v| (v - 100.0).abs() < 1e-6),
            "{estimates:?}"
        );

        // Handed over in any order, the same.
        let mut shuffled = readings.clone();
        shuffled.reverse();
        shuffled.swap(0, 7);
        shuffled.swap(2, 5);
        assert_measured(&shuffled, 100.0);

        // Recorded one by one, the history keeps them all and agrees.
        let mut hist = CalibrationHistory::new(32);
        for r in readings.iter().cloned() {
            hist.push(r);
        }
        assert_eq!(hist.all(), readings);
        assert_measured(&hist.all(), 100.0);

        // One reading before the drop and four after: still $100.
        let mut few = vec![pre[3].clone(), drop];
        few.extend(post[..4].iter().cloned());
        assert_measured(&few, 100.0);
    }

    /// $10 used before the redemption and $5 after it are both in the drop
    /// reading's value: later readings are valued from the drop, exactly.
    #[test]
    fn value_recorded_around_the_redemption_stays_with_the_drop() {
        let readings = vec![
            at(80.0, 0.80, 40),
            at(95.0, 0.05, 50),
            at(115.0, 0.25, 60),
            at(140.0, 0.50, 70),
        ];
        let kept = kept_samples(&readings);
        let estimates: Vec<Option<f64>> = kept.iter().map(|k| k.estimate).collect();
        assert_eq!(estimates.len(), 4);
        assert_eq!(estimates[1], None);
        for v in [estimates[0], estimates[2], estimates[3]] {
            assert!((v.unwrap() - 100.0).abs() < 1e-9, "{estimates:?}");
        }
        assert_measured(&readings, 100.0);
    }

    /// A redemption back to 0% is recorded as the drop the next readings are
    /// valued from; an idle 0% reading on a fresh window is not a drop.
    #[test]
    fn a_drop_to_zero_anchors_its_segment_but_an_idle_window_does_not() {
        let mut hist = CalibrationHistory::new(32);
        hist.push(at(80.0, 0.80, 40));
        let zero = at(80.0, 0.0, 50);
        assert_eq!(zero.full_window_usd(), None);
        hist.push(zero.clone());
        assert_eq!(hist.all().len(), 2);
        // A repeat of the drop is still a repeat.
        hist.push(at(80.0, 0.005, 51));
        assert_eq!(hist.all().len(), 2);
        hist.push(at(105.0, 0.25, 60));
        assert_eq!(hist.all().len(), 3);
        assert_measured(&hist.all(), 100.0);
        assert_measured(
            &[at(105.0, 0.25, 60), zero.clone(), at(80.0, 0.80, 40)],
            100.0,
        );

        // Fresh window, idle at 0% with $2 recorded: never recorded, never
        // kept, and never the anchor of what follows.
        let mut fresh = CalibrationHistory::new(32);
        fresh.push(at(2.0, 0.0, 1));
        assert!(fresh.all().is_empty());
        // Nor after a reading from the window before.
        let mut fresh = CalibrationHistory::new(32);
        fresh.push(w(80.0, 0.80, opened() - Duration::days(7)));
        fresh.push(at(2.0, 0.0, 1));
        assert_eq!(fresh.all().len(), 1);
        let idle = vec![at(2.0, 0.0, 1), at(12.0, 0.10, 2), at(24.0, 0.20, 3)];
        let kept: Vec<f64> = kept_samples(&idle)
            .iter()
            .map(|k| k.sample.utilization_frac)
            .collect();
        assert_eq!(kept, vec![0.10, 0.20]);
        assert_measured(&idle, 120.0);
        // A low reading that rises from a lower one is no drop either.
        let low = vec![at(1.0, 0.01, 1), at(2.0, 0.03, 2)];
        assert!(kept_samples(&low).is_empty());
    }

    /// Two redemptions in one window: each drop starts a new segment, and
    /// readings in each are valued from its own drop.
    #[test]
    fn two_drops_in_one_window_start_two_segments() {
        let readings = vec![
            at(10.0, 0.10, 10),
            at(50.0, 0.50, 20),
            at(55.0, 0.05, 30),
            at(75.0, 0.25, 40),
            at(95.0, 0.45, 50),
            at(100.0, 0.10, 60),
            at(120.0, 0.30, 70),
            at(150.0, 0.60, 80),
        ];
        assert_measured(&readings, 100.0);
        let mut shuffled = readings.clone();
        shuffled.reverse();
        shuffled.swap(1, 6);
        assert_measured(&shuffled, 100.0);
        let sorted: Vec<&CalibrationSample> = readings.iter().collect();
        assert_eq!(active_segment_start(&sorted), 5);
        assert_eq!(active_segment_start(&sorted[..5]), 2);
        assert_eq!(active_segment_start(&sorted[..2]), 0);
        assert_eq!(active_segment_start(&[]), 0);
        let estimates: Vec<Option<f64>> =
            kept_samples(&readings).iter().map(|k| k.estimate).collect();
        assert_eq!(estimates.iter().filter(|e| e.is_none()).count(), 2);

        // A dip under five points is not a drop; five points is.
        assert!(!at(50.0, 0.495, 21).drops_below(&readings[1]));
        assert!(!at(50.0, 0.46, 21).drops_below(&readings[1]));
        assert!(at(50.0, 0.45, 21).drops_below(&readings[1]));
        assert!(is_segment_drop(0.15, 0.10));
        assert!(!is_segment_drop(f64::NAN, 0.0));
    }

    /// A post-drop reading that revisits a pre-drop utilization repeats
    /// only readings in the active segment.
    #[test]
    fn repeats_count_only_inside_the_active_segment() {
        let pre = at(30.0, 0.30, 20);
        let top = at(80.0, 0.80, 40);
        let drop = at(85.0, 0.05, 50);
        let post = at(110.0, 0.30, 70);
        let again = at(110.0, 0.302, 71);
        let pool = [&pre, &top, &drop, &post, &again];
        let active = active_segment_readings(&pool);
        assert_eq!(active, vec![&drop, &post, &again]);
        assert!(pre.same_observation(&post));
        assert!(!repeats_in_active_segment(&active, &pre, &post));
        assert!(repeats_in_active_segment(&active, &post, &again));
        // Without a known window, utilization alone decides.
        let legacy = CalibrationSample {
            window_opened: None,
            ..pre.clone()
        };
        assert!(repeats_in_active_segment(&active, &legacy, &post));
    }

    /// Review N1: a dip under five points (two writers of `used_pct`) is
    /// jitter and stays in its segment; five points or more is a drop.
    #[test]
    fn a_dip_under_five_points_does_not_start_a_segment() {
        let estimates = |readings: &[CalibrationSample]| -> Vec<Option<f64>> {
            kept_samples(readings).iter().map(|k| k.estimate).collect()
        };
        // 50% -> 48%: kept, valued from the window open, and 60% after it is
        // valued from the open too (not from the dip: that would read $83).
        let dip = vec![
            at(10.0, 0.10, 1),
            at(50.0, 0.50, 2),
            at(50.0, 0.48, 3),
            at(60.0, 0.60, 4),
        ];
        let got = estimates(&dip);
        assert_eq!(got.len(), 4);
        assert!(got.iter().all(|e| e.is_some()), "{got:?}");
        assert!((got[2].unwrap() - 50.0 / 0.48).abs() < 1e-9);
        assert!((got[3].unwrap() - 100.0).abs() < 1e-9);
        let sorted: Vec<&CalibrationSample> = dip.iter().collect();
        assert_eq!(active_segment_start(&sorted), 0);
        // 50% -> 46% is still a dip.
        assert!(!at(50.0, 0.46, 3).drops_below(&dip[1]));
        // 50% -> 45% starts a segment: 60% is valued from it.
        let drop = vec![
            at(10.0, 0.10, 1),
            at(50.0, 0.50, 2),
            at(50.0, 0.45, 3),
            at(60.0, 0.60, 4),
        ];
        let got = estimates(&drop);
        assert_eq!(got[2], None);
        assert!((got[3].unwrap() - 10.0 / 0.15).abs() < 1e-9, "{got:?}");
        let sorted: Vec<&CalibrationSample> = drop.iter().collect();
        assert_eq!(active_segment_start(&sorted), 2);
        // The history records the dip the same way.
        let mut hist = CalibrationHistory::new(8);
        for r in dip.iter().cloned() {
            hist.push(r);
        }
        assert_eq!(hist.all(), dip);
    }

    /// Review P2-1: an older window holding a drop rolls out as a new window
    /// fills the history. The drop goes before the reading before it, so it
    /// is never left first in its window (valued from the open at $1,700).
    #[test]
    fn eviction_never_leaves_a_drop_first_in_its_window() {
        let old = opened() - Duration::days(7);
        let at_old = |spent: f64, util: f64, hours: i64| CalibrationSample {
            observed_at: old + Duration::hours(hours),
            ..w(spent, util, old)
        };
        let pre_old = at_old(80.0, 0.80, 40);
        let drop_old = at_old(85.0, 0.05, 50);
        let post_old = at_old(105.0, 0.25, 60);
        let mut hist = CalibrationHistory::new(32);
        for r in [pre_old.clone(), drop_old.clone(), post_old.clone()] {
            hist.push(r);
        }
        for i in 0..32 {
            let u = 0.05 + 0.02 * i as f64;
            hist.push(at(100.0 * u, u, 1 + i));
            let all = hist.all();
            assert!(all.len() <= 32);
            // A drop never outlives the reading before it.
            if all.contains(&drop_old) {
                assert!(all.contains(&pre_old), "push {i}: {all:?}");
            }
            // Nothing is ever valued off $100.
            let kept = kept_samples(&all);
            assert!(
                kept.iter()
                    .filter_map(|k| k.estimate)
                    .all(|v| (v - 100.0).abs() < 1e-6),
                "push {i}: {:?}",
                kept.iter().map(|k| k.estimate).collect::<Vec<_>>()
            );
            let c = weekly_pro(&all);
            assert!(c.usd_per_window <= 100.0 + 1e-6, "push {i}: {c:?}");
        }
        // The old window rolled out in order: post, then drop, then pre.
        let all = hist.all();
        assert_eq!(all.len(), 32);
        assert!(all.iter().all(|r| r.window_opened == Some(opened())));
        assert_measured(&all, 100.0);
    }

    /// Every slot protected (a drop after every reading): the history still
    /// keeps no more than its limit, dropping the oldest.
    #[test]
    fn eviction_with_every_slot_protected_keeps_the_limit() {
        let mut hist = CalibrationHistory::new(5);
        let mut pushed = Vec::new();
        for i in 0..6 {
            let n = (i / 2) as f64;
            let r = if i % 2 == 0 {
                at(80.0 + 85.0 * n, 0.80, 10 * i)
            } else {
                at(85.0 + 85.0 * n, 0.05, 10 * i)
            };
            pushed.push(r.clone());
            hist.push(r);
            assert!(hist.all().len() <= 5, "push {i}");
        }
        // All six were recorded; the oldest (a reading before a drop) went.
        assert_eq!(hist.all(), pushed[1..].to_vec());
        // A rise after the last drop: the old lone drop at the front is no
        // longer protected and goes first.
        hist.push(at(85.0 + 85.0 * 2.0 + 75.0, 0.80, 60));
        assert_eq!(hist.all().len(), 5);
        assert_eq!(hist.all()[0], pushed[2]);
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
