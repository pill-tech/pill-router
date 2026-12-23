//! The quota sizes the router measured survive a hot swap: the new process
//! has them before anything plans, no view writes them, and the draining old
//! process never overwrites them. The stored quota it starts from is no new
//! reading.

mod common;

use chrono::{DateTime, Duration, Utc};
use std::path::Path;

use common::{get, send};
use pill_router::app::{Services, bootstrap, build_router};
use pill_router_acp::pollers::{PollResult, apply_poll_result};
use pill_router_acp::validation::latch_validation_required;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::usage::UsageRecord;
use pill_router_core::{ConfigStore, MasterKey, RouterConfig, SubscriptionProvider, system_clock};
use pill_router_planner::{
    Calibration, CalibrationSample, CalibrationSource, META_CALIBRATION_SAMPLES, ResetPlan,
    WindowKind, build_world,
};
use pill_router_proxy::oauth::{RateLimitApplier, UnifiedRateLimit, WindowStatus};

fn start(dir: &Path) -> Services {
    let text = format!(
        r#"
[server]
data_dir = {data:?}

[pollers]
enabled = false

[[accounts]]
id = "cc-1"
provider = "claude_code"
plan_tier = "max_5x"

[[models]]
model = "claude-opus-5-5"
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "claude_code" }}
"#,
        data = dir.join("data").display().to_string(),
    );
    let store = ConfigStore::new(RouterConfig::parse(&text).unwrap(), None).unwrap();
    bootstrap(store, system_clock(), Some(MasterKey::from_bytes([7; 32]))).unwrap()
}

fn spend(s: &Services, opened: DateTime<Utc>, usd: f64) {
    s.db.record_usage(&UsageRecord {
        ts: opened + Duration::hours(1),
        model: "claude-opus-5-5".into(),
        target: "acct:cc-1".into(),
        requests: 1,
        input_tokens: 0,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        api_equiv_usd: usd,
        actual_api_usd: 0.0,
        bucket_delta_pct: 0.0,
    })
    .unwrap();
}

/// A poll that reads the 5h window `used` percent full, after `usd` more was
/// recorded.
fn poll(s: &Services, opened: DateTime<Utc>, used: f64, usd: f64) {
    let now = Utc::now();
    spend(s, opened, usd);
    let mut q = AccountQuota::new("cc-1", SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        used,
        Some(opened + Duration::hours(5)),
    ));
    s.pool.quotas().upsert(q);
}

fn saved(s: &Services) -> Option<Vec<CalibrationSample>> {
    s.db.account_meta("cc-1", META_CALIBRATION_SAMPLES)
        .unwrap()
        .map(|json| serde_json::from_str(&json).unwrap())
}

fn used(samples: &[CalibrationSample]) -> Vec<i64> {
    samples
        .iter()
        .map(|s| (s.utilization_frac * 100.0).round() as i64)
        .collect()
}

#[tokio::test]
async fn measured_sizes_survive_a_hot_swap_and_the_old_process_never_overwrites_them() {
    let dir = tempfile::tempdir().unwrap();
    let opened = Utc::now() - Duration::hours(3);
    let old = start(dir.path());

    // Views record the reading in memory and write nothing.
    poll(&old, opened, 20.0, 60.0);
    let app = build_router(&old);
    for path in [
        "/api/overview",
        "/api/quotas",
        "/api/forecast",
        "/api/resets",
    ] {
        let r = send(&app, get(path, &[])).await;
        assert_eq!(r.status, 200, "{path}: {}", r.text);
    }
    old.control.calibrated_input(None).unwrap();
    assert_eq!(used(&old.control.calibration.samples()), [20]);
    assert_eq!(saved(&old), None);

    // The scheduler's passes save.
    old.scheduler.run_once(Utc::now()).await.unwrap();
    assert_eq!(used(&saved(&old).unwrap()), [20]);
    poll(&old, opened, 40.0, 60.0);
    old.scheduler.run_once(Utc::now()).await.unwrap();
    assert_eq!(used(&saved(&old).unwrap()), [20, 40]);

    // A hot swap: the old process lets the data directory go and drains.
    old.db.release_lock();
    let new = start(dir.path());
    assert_eq!(
        used(&new.control.calibration.samples()),
        [20, 40],
        "loaded before anything planned"
    );
    poll(&new, opened, 60.0, 60.0);
    new.scheduler.run_once(Utc::now()).await.unwrap();
    assert_eq!(used(&saved(&new).unwrap()), [20, 40, 60]);

    // A pass in the draining process (a poll asked for over a connection it
    // still serves) reads something else, and saves nothing.
    poll(&old, opened, 50.0, 0.0);
    old.scheduler.run_once(Utc::now()).await.unwrap();
    assert_eq!(used(&old.control.calibration.samples()), [20, 40, 50]);
    assert_eq!(used(&saved(&new).unwrap()), [20, 40, 60]);
}

/// Dollars per percent: both windows hold $300.
const USD_PER_PCT: f64 = 3.0;
const TIER: &str = "claude_code:max_5x";
const LANES: [WindowKind; 2] = [WindowKind::FiveHour, WindowKind::SevenDay];

/// A router whose account uses its 5h and 7d windows in step.
struct Live {
    s: Services,
    five_opened: DateTime<Utc>,
    week_opened: DateTime<Utc>,
    spent_pct: f64,
}

impl Live {
    fn new(dir: &Path) -> Self {
        let now = Utc::now();
        Self {
            s: start(dir),
            five_opened: now - Duration::hours(3),
            week_opened: now - Duration::hours(72),
            spent_pct: 0.0,
        }
    }

    fn restarted(self, dir: &Path) -> Self {
        self.s.db.release_lock();
        Self {
            s: start(dir),
            ..self
        }
    }

    fn five_resets(&self) -> DateTime<Utc> {
        self.five_opened + Duration::hours(5)
    }

    fn week_resets(&self) -> DateTime<Utc> {
        self.week_opened + Duration::hours(168)
    }

    fn buckets(&self, used: f64) -> Vec<QuotaBucket> {
        let window = |kind, resets| QuotaBucket::new(BucketKey::new(kind), used, Some(resets));
        vec![
            window(BucketKind::FiveHour, self.five_resets()),
            window(BucketKind::SevenDay, self.week_resets()),
        ]
    }

    /// Record the use up to `used` percent.
    fn use_to(&mut self, used: f64) {
        spend(
            &self.s,
            self.five_opened,
            (used - self.spent_pct).max(0.0) * USD_PER_PCT,
        );
        self.spent_pct = self.spent_pct.max(used);
    }

    /// A real poll reads both windows at `used`: live and stored.
    fn poll(&mut self, used: f64) {
        self.use_to(used);
        let cfg = self.s.config.current();
        let r = PollResult {
            buckets: self.buckets(used),
            ..Default::default()
        };
        apply_poll_result(&self.s.pool, &self.s.db, cfg.account("cc-1").unwrap(), &r).unwrap();
    }

    /// A response's headers read the 5h window (and the week) at `used`:
    /// live only.
    fn headers(&mut self, used: f64, week: bool) {
        self.use_to(used);
        let window = |reset| WindowStatus {
            utilization: used / 100.0,
            reset: Some(reset),
        };
        let rl = UnifiedRateLimit {
            status: Some("allowed".into()),
            five_hour: Some(window(self.five_resets())),
            seven_day: week.then(|| window(self.week_resets())),
            ..Default::default()
        };
        let cfg = self.s.config.current();
        let account = cfg.account("cc-1").unwrap();
        assert!(RateLimitApplier::new().apply(&self.s.pool, account, &rl, Utc::now()));
    }

    async fn pass(&self) -> ResetPlan {
        self.s.scheduler.run_once(Utc::now()).await.unwrap().plan
    }

    /// The readings recorded for a window, in whole percent.
    fn read(&self, kind: WindowKind) -> Vec<i64> {
        let mut samples = self.s.control.calibration.samples();
        samples.retain(|x| x.kind == kind);
        used(&samples)
    }

    fn sizes(&self) -> Vec<(CalibrationSource, f64)> {
        let c = Calibration::from_samples(&self.s.control.calibration.samples());
        LANES
            .map(|k| c.capacity(TIER, k))
            .map(|c| (c.source, c.usd_per_window))
            .to_vec()
    }
}

fn planned_sizes(plan: &ResetPlan) -> Vec<(CalibrationSource, f64)> {
    LANES
        .map(|k| {
            let c = plan
                .calibration
                .iter()
                .find(|c| c.tier_key == TIER && c.kind == k)
                .unwrap();
            (c.source, c.usd_per_window)
        })
        .to_vec()
}

fn assert_300(sizes: &[(CalibrationSource, f64)], when: &str) {
    for (source, usd) in sizes {
        assert_eq!(*source, CalibrationSource::Measured, "{when}: {sizes:?}");
        assert!((usd - 300.0).abs() < 1e-6, "{when}: {sizes:?}");
    }
}

/// Polls stored 40%; a response then said 46%, and a pass saved that.
async fn live_ahead_of_storage(dir: &Path) -> Live {
    let mut r = Live::new(dir);
    for used in [20.0, 40.0] {
        r.poll(used);
        r.pass().await;
    }
    r.headers(46.0, true);
    r.pass().await;
    for k in LANES {
        assert_eq!(r.read(k), [20, 40, 46]);
    }
    r
}

/// The rest of the window after the first poll: no drop, true sizes.
async fn goes_on_as_before(mut r: Live, when: &str) {
    for used in [46.0, 52.0, 60.0, 70.0, 80.0] {
        r.poll(used);
        let plan = r.pass().await;
        assert_300(&planned_sizes(&plan), when);
        assert_300(&r.sizes(), when);
    }
    for k in LANES {
        assert_eq!(r.read(k), [20, 40, 46, 52, 60, 70, 80], "{when} {k:?}");
    }
}

#[tokio::test]
async fn a_stored_reading_older_than_the_last_one_is_no_reset() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let never_restarted = live_ahead_of_storage(a.path()).await;
    goes_on_as_before(never_restarted, "no restart").await;

    let r = live_ahead_of_storage(b.path()).await.restarted(b.path());
    let q = r.s.pool.quotas().get("cc-1").unwrap();
    assert!(
        q.buckets.iter().all(|b| b.used_pct == 40.0),
        "stored: {q:?}"
    );
    let plan = r.pass().await;
    assert_300(&planned_sizes(&plan), "first pass");
    // A view reads it no differently.
    r.s.control.calibrated_input(None).unwrap();
    for k in LANES {
        assert_eq!(r.read(k), [20, 40, 46], "{k:?}");
    }
    goes_on_as_before(r, "restart").await;
}

/// The account changes, its windows do not: they are still stored ones.
#[tokio::test]
async fn a_flag_before_the_first_poll_makes_no_reading_of_the_stored_windows() {
    let dir = tempfile::tempdir().unwrap();
    let r = live_ahead_of_storage(dir.path())
        .await
        .restarted(dir.path());
    let cc = SubscriptionProvider::ClaudeCode;
    latch_validation_required(&r.s.pool, &r.s.db, "cc-1", cc, "verify", Utc::now()).unwrap();
    r.pass().await;
    let cfg = r.s.config.current();
    let passive = PollResult {
        passive: true,
        ..Default::default()
    };
    apply_poll_result(&r.s.pool, &r.s.db, cfg.account("cc-1").unwrap(), &passive).unwrap();
    r.pass().await;
    for k in LANES {
        assert_eq!(r.read(k), [20, 40, 46], "{k:?}");
    }
    goes_on_as_before(r, "flag first").await;
}

#[tokio::test]
async fn headers_with_the_5h_window_alone_leave_the_week_a_stored_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = live_ahead_of_storage(dir.path())
        .await
        .restarted(dir.path());
    r.headers(52.0, false);
    r.pass().await;
    assert_eq!(r.read(WindowKind::FiveHour), [20, 40, 46, 52]);
    assert_eq!(r.read(WindowKind::SevenDay), [20, 40, 46]);
    assert_300(&r.sizes(), "5h headers");
    r.poll(60.0);
    r.pass().await;
    assert_eq!(r.read(WindowKind::SevenDay), [20, 40, 46, 60]);
    assert_300(&r.sizes(), "after the poll");
}

#[tokio::test]
async fn a_real_reset_after_the_restart_is_still_a_drop() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = live_ahead_of_storage(dir.path())
        .await
        .restarted(dir.path());
    r.pass().await;
    r.poll(2.0);
    r.pass().await;
    for k in LANES {
        assert_eq!(r.read(k), [20, 40, 46, 2], "{k:?}");
    }
    // Use after it is valued from the drop.
    spend(&r.s, r.five_opened, 10.0 * USD_PER_PCT);
    r.poll(12.0);
    r.pass().await;
    for k in LANES {
        assert_eq!(r.read(k), [20, 40, 46, 2, 12], "{k:?}");
    }
    assert_300(&r.sizes(), "after the reset");
}

/// Nothing saved (the version before saved nothing): the stored reading is
/// the first one, as of when it was read, and the next poll measures.
#[tokio::test]
async fn without_saved_readings_the_first_poll_measures() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = Live::new(dir.path());
    r.poll(40.0);
    assert!(
        r.s.db
            .account_meta("cc-1", META_CALIBRATION_SAMPLES)
            .unwrap()
            .is_none()
    );
    let mut r = r.restarted(dir.path());
    let read_at = r.s.pool.quotas().get("cc-1").unwrap().updated_at;
    for _ in 0..2 {
        r.pass().await;
        for k in LANES {
            assert_eq!(r.read(k), [40], "{k:?}");
        }
    }
    let samples = r.s.control.calibration.samples();
    assert!(
        samples.iter().all(|x| x.observed_at == read_at),
        "{samples:?}"
    );
    r.poll(42.0);
    let plan = r.pass().await;
    assert_300(&planned_sizes(&plan), "first poll");
}

/// The router was down past the reset of the stored 5h window: it is not
/// read as open, so it gives no sample, no demand and no shortage.
#[tokio::test]
async fn a_window_that_reset_while_the_router_was_down_says_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let old = start(dir.path());
    let read_at = Utc::now() - Duration::hours(4);
    let reset = Utc::now() - Duration::hours(1);
    let five = QuotaBucket::new(BucketKey::new(BucketKind::FiveHour), 90.0, Some(reset));
    old.db.save_buckets("cc-1", &[five], read_at).unwrap();
    old.db.release_lock();

    let new = start(dir.path());
    let plan = new.scheduler.run_once(Utc::now()).await.unwrap().plan;
    assert_eq!(new.control.calibration.samples(), []);
    let (world, _) = build_world(&new.control.calibrated_input(None).unwrap());
    assert!(world.demand.streams.is_empty(), "{:?}", world.demand);
    assert!(
        plan.runway.iter().all(|r| r.runs_dry_at.is_none()),
        "{:?}",
        plan.runway
    );
}
