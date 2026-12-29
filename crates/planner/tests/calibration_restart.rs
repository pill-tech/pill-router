//! Calibration samples survive a restart: the scheduler saves them, a new
//! process loads them before it plans, and the plan reads the same sizes.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use std::collections::BTreeSet;
use std::sync::Arc;

use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{
    BankedGrant, GrantClears, GrantRedeemer, GrantScope, RedeemOutcome,
};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::storage::Database;
use pill_router_core::usage::UsageRollup;
use pill_router_planner::*;

const CC: SubscriptionProvider = SubscriptionProvider::ClaudeCode;
const TIER: &str = "claude_code:pro";
/// Demand, all on `busy`: more than a nominal pro window holds ($12 / 5h,
/// $120 / 7d), less than the measured ones do.
const USD_PER_HOUR: f64 = 10.0;

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-07T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn account(id: &str) -> AccountConfig {
    AccountConfig {
        id: id.into(),
        provider: CC,
        label: String::new(),
        enabled: true,
        http_oauth_enabled: false,
        plan_tier: "pro".into(),
        priority: 0,
        weight: 1,
    }
}

fn quota(
    id: &str,
    at: DateTime<Utc>,
    windows: [(BucketKind, f64, DateTime<Utc>); 2],
) -> AccountQuota {
    let mut q = AccountQuota::new(id, CC, at);
    for (kind, used, resets) in windows {
        q.upsert_bucket(QuotaBucket::new(BucketKey::new(kind), used, Some(resets)));
    }
    q
}

/// `busy` has used [`USD_PER_HOUR`] for two weeks; its week opened `age`
/// hours before `at`, and its 5h windows follow each other from there.
/// `five` and `week` are the true sizes of its windows.
fn input_at(at: DateTime<Utc>, age: i64, five: f64, week: f64) -> PlannerInput {
    let mut i = PlannerInput::new(at);
    i.accounts = vec![account("busy")];
    i.quotas = vec![quota(
        "busy",
        at,
        [
            (
                BucketKind::FiveHour,
                100.0 * USD_PER_HOUR * (age % 5) as f64 / five,
                at + Duration::hours(5 - age % 5),
            ),
            (
                BucketKind::SevenDay,
                100.0 * USD_PER_HOUR * age as f64 / week,
                at + Duration::hours(168 - age),
            ),
        ],
    )];
    i.usage = (1..=14 * 24)
        .map(|h| UsageRollup {
            hour: at - Duration::hours(h),
            model: "claude-opus-5-5".into(),
            target: "acct:busy".into(),
            requests: 1,
            api_equiv_usd: USD_PER_HOUR,
            ..Default::default()
        })
        .collect();
    i
}

/// Hands the scheduler whatever input the test set last.
struct Live(Mutex<PlannerInput>);

#[async_trait]
impl PlannerInputSource for Live {
    async fn planner_input(&self, _: DateTime<Utc>) -> pill_router_core::CoreResult<PlannerInput> {
        Ok(self.0.lock().clone())
    }
}

#[derive(Default)]
struct CountingRedeemer(Mutex<usize>);

#[async_trait]
impl GrantRedeemer for CountingRedeemer {
    async fn redeem(&self, _: &AccountConfig, _: &BankedGrant, _: &str) -> RedeemOutcome {
        *self.0.lock() += 1;
        RedeemOutcome::Redeemed {
            detail: "ok".into(),
        }
    }
}

/// One router process on `db`.
struct Process {
    source: Arc<Live>,
    redeemer: Arc<CountingRedeemer>,
    scheduler: AutoConsumeScheduler,
}

impl Process {
    /// Start with `calibration` as is (empty: a process that loads nothing).
    fn with(db: &Database, calibration: SharedCalibration) -> Self {
        let source = Arc::new(Live(Mutex::new(PlannerInput::new(now()))));
        let redeemer = Arc::new(CountingRedeemer::default());
        let executor =
            Arc::new(RedemptionExecutor::new(db.clone()).with_redeemer(CC, redeemer.clone()));
        let scheduler =
            AutoConsumeScheduler::with_calibration(source.clone(), executor, None, calibration);
        Self {
            source,
            redeemer,
            scheduler,
        }
    }

    /// Start the way the router does: load what the last process saved.
    fn restarted(db: &Database, at: DateTime<Utc>) -> Self {
        let calibration = SharedCalibration::new(32);
        calibration
            .restore(db, &ids(&["busy", "spent"]), at)
            .unwrap();
        Self::with(db, calibration)
    }

    async fn pass(&self, input: PlannerInput) -> SchedulerRun {
        let at = input.now;
        *self.source.0.lock() = input;
        self.scheduler.run_once(at).await.unwrap()
    }

    fn samples(&self) -> Vec<CalibrationSample> {
        self.scheduler.calibration().samples()
    }
}

fn ids(of: &[&str]) -> BTreeSet<String> {
    of.iter().map(|s| s.to_string()).collect()
}

fn database() -> Database {
    let db = Database::open_in_memory().unwrap();
    for id in ["busy", "spent"] {
        db.upsert_account(id, CC, "", "active").unwrap();
    }
    db
}

/// Rows written on this connection so far.
fn writes(db: &Database) -> i64 {
    db.with(|c| c.query_row("SELECT total_changes()", [], |r| r.get(0)))
        .unwrap()
}

fn size(plan: &ResetPlan, kind: WindowKind) -> TierCalibration {
    size_of(plan, TIER, kind)
}

fn size_of(plan: &ResetPlan, tier: &str, kind: WindowKind) -> TierCalibration {
    plan.calibration
        .iter()
        .find(|c| c.tier_key == tier && c.kind == kind)
        .unwrap()
        .clone()
}

fn assert_same_sizes(a: &ResetPlan, b: &ResetPlan) {
    for kind in [WindowKind::FiveHour, WindowKind::SevenDay] {
        let (a, b) = (size(a, kind), size(b, kind));
        assert_eq!((a.source, a.accounts), (b.source, b.accounts), "{kind:?}");
        assert!(
            (a.usd_per_window - b.usd_per_window).abs() < 1e-6,
            "{a:?} {b:?}"
        );
    }
}

#[tokio::test]
async fn a_restart_keeps_measured_sizes_and_the_runway() {
    let (five, week) = (80.0, 2500.0);
    let db = database();
    let old = Process::with(&db, SharedCalibration::new(32));
    let mut before = None;
    for age in [83, 84, 93, 94, 103] {
        let at = now() - Duration::hours(103 - age);
        before = Some(old.pass(input_at(at, age, five, week)).await.plan);
    }
    let before = before.unwrap();
    for (kind, usd) in [(WindowKind::FiveHour, five), (WindowKind::SevenDay, week)] {
        let s = size(&before, kind);
        assert_eq!(s.source, CalibrationSource::Measured);
        assert!((s.usd_per_window - usd).abs() < 1e-6, "{s:?}");
    }
    assert_eq!(before.runway[0].runs_dry_at, None, "{:?}", before.runway);

    let same_reading = || input_at(now(), 103, five, week);
    let restarted = Process::restarted(&db, now());
    let after = restarted.pass(same_reading()).await.plan;
    assert_same_sizes(&before, &after);
    assert_eq!(before.runway, after.runway);
    // The same reading again is no new sample.
    assert_eq!(restarted.samples().len(), old.samples().len());

    // What shipped before: nothing loaded, built-in sizes, a false shortage.
    let empty = Process::with(&database(), SharedCalibration::new(32));
    let wrong = empty.pass(same_reading()).await.plan;
    assert_eq!(
        size(&wrong, WindowKind::FiveHour).source,
        CalibrationSource::Nominal
    );
    assert!(wrong.runway[0].days_runway < 1.0, "{:?}", wrong.runway);
}

/// True window sizes for [`a_pool_near_its_limit`]: $6 of the 5h window is
/// left, about 18 minutes of the pool's burn. At the built-in size it is
/// $1.57, under the 10 minutes that spend a reset.
const NEAR_FIVE: f64 = 46.0;
const NEAR_WEEK: f64 = 1500.0;

/// `busy` has minutes left in its 5h window at the built-in size, but not at
/// the measured one; `spent` waits 10h for its week and has a reset banked.
fn a_pool_near_its_limit() -> PlannerInput {
    let mut i = input_at(now(), 104, NEAR_FIVE, NEAR_WEEK);
    i.accounts.push(account("spent"));
    i.quotas.push(quota(
        "spent",
        now(),
        [
            (BucketKind::FiveHour, 0.0, now() + Duration::hours(3)),
            (BucketKind::SevenDay, 100.0, now() + Duration::hours(10)),
        ],
    ));
    i.grants = vec![BankedGrant {
        id: "g".into(),
        account_id: "spent".into(),
        provider: CC,
        label: "reset".into(),
        scope: GrantScope::AllModels,
        clears: vec![GrantClears::FiveHour, GrantClears::SevenDay],
        gives_back_weekly: false,
        restarts_week: false,
        requires_limit: false,
        starts_at: None,
        expires_at: None,
        cooldown_until: None,
        usable_now: true,
        paused: false,
        unavailable_reason: None,
        resets_left: 1,
    }];
    i
}

#[tokio::test]
async fn the_first_pass_after_a_restart_spends_no_reset_on_a_false_shortage() {
    let db = database();
    let old = Process::with(&db, SharedCalibration::new(32));
    for age in [83, 84, 93, 94] {
        let at = now() - Duration::hours(104 - age);
        old.pass(input_at(at, age, NEAR_FIVE, NEAR_WEEK)).await;
    }
    let run = old.pass(a_pool_near_its_limit()).await;
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);

    let restarted = Process::restarted(&db, now());
    let run = restarted.pass(a_pool_near_its_limit()).await;
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    assert_eq!(*restarted.redeemer.0.lock(), 0);

    // Without the saved sizes that pass spends the reset.
    let empty = Process::with(&database(), SharedCalibration::new(32));
    let run = empty.pass(a_pool_near_its_limit()).await;
    assert_eq!(run.redemptions.len(), 1);
    assert_eq!(*empty.redeemer.0.lock(), 1);
}

#[tokio::test]
async fn one_reading_repeated_after_a_restart_is_not_measured() {
    let db = database();
    let old = Process::with(&db, SharedCalibration::new(32));
    old.pass(input_at(now(), 103, 80.0, 2500.0)).await;
    assert_eq!(old.samples().len(), 2, "one per window");

    let restarted = Process::restarted(&db, now());
    assert_eq!(restarted.samples().len(), 2);
    let mut again = input_at(now(), 103, 80.0, 2500.0);
    again.now += Duration::minutes(1);
    let plan = restarted.pass(again).await.plan;
    assert_eq!(restarted.samples().len(), 2);
    for kind in [WindowKind::FiveHour, WindowKind::SevenDay] {
        assert_ne!(size(&plan, kind).source, CalibrationSource::Measured);
    }
}

fn reading(hours_after_open: i64, used: f64, spent: f64) -> CalibrationSample {
    let opened = now() - Duration::hours(100);
    CalibrationSample {
        account_id: "busy".into(),
        tier_key: TIER.into(),
        kind: WindowKind::SevenDay,
        scope: None,
        spent_usd: spent,
        utilization_frac: used,
        observed_at: opened + Duration::hours(hours_after_open),
        window_opened: Some(opened),
    }
}

fn restored(db: &Database) -> SharedCalibration {
    let cal = SharedCalibration::new(32);
    cal.restore(db, &ids(&["busy", "spent"]), now()).unwrap();
    cal
}

#[test]
fn a_same_window_drop_and_its_anchor_survive_a_restart() {
    let db = database();
    let cal = SharedCalibration::new(32);
    // A $100 week; a reset that keeps the clock drops it from 80% to 0%.
    cal.record([
        reading(10, 0.1, 10.0),
        reading(40, 0.8, 80.0),
        reading(50, 0.0, 80.0),
        reading(60, 0.1, 90.0),
        reading(70, 0.2, 100.0),
    ]);
    assert_eq!(cal.save(&db, &ids(&["busy"])).unwrap(), 1);
    let back = restored(&db).samples();
    assert_eq!(back, cal.samples());
    assert_eq!(back.len(), 5);
    let c = Calibration::from_samples(&back).capacity(TIER, WindowKind::SevenDay);
    assert!((c.usd_per_window - 100.0).abs() < 1e-6, "{c:?}");
}

/// A full history (old readings evicted, drops and jitter in it) reads the
/// same sizes after the round trip. Whole percents, as providers report.
#[test]
fn a_full_history_reads_the_same_after_the_round_trip() {
    let mut seed = 7u64;
    let mut roll = move |n: u64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    for round in 0..200 {
        let db = database();
        let cal = SharedCalibration::new(6);
        for window in 0..3i64 {
            let opened = now() - Duration::hours(168 * (3 - window));
            let (mut used, mut spent) = (0u64, 0u64);
            for step in 0..12i64 {
                match roll(6) {
                    0 => used = 0,
                    1 => used = used.saturating_sub(3),
                    _ => {
                        let rise = roll(12).min(100 - used);
                        used += rise;
                        spent += rise * (1 + roll(3));
                    }
                }
                cal.record([CalibrationSample {
                    observed_at: opened + Duration::hours(step * 12),
                    window_opened: Some(opened),
                    ..reading(0, used as f64 / 100.0, spent as f64)
                }]);
            }
        }
        cal.save(&db, &ids(&["busy"])).unwrap();
        let read = |c: &SharedCalibration| {
            Calibration::from_samples(&c.samples()).capacity(TIER, WindowKind::SevenDay)
        };
        let back = SharedCalibration::new(6);
        back.restore(&db, &ids(&["busy"]), now()).unwrap();
        let (a, b) = (read(&cal), read(&back));
        assert_eq!((a.source, a.accounts), (b.source, b.accounts), "{round}");
        assert!(
            (a.usd_per_window - b.usd_per_window).abs() < 1e-6,
            "{round}: {a:?} {b:?}"
        );
    }
}

#[test]
fn unusable_saved_samples_are_left_out() {
    let db = database();
    let put = |id: &str, samples: &[CalibrationSample]| {
        let json = serde_json::to_string(samples).unwrap();
        db.set_account_meta(id, META_CALIBRATION_SAMPLES, &json)
            .unwrap();
    };
    let of = |id: &str, s: CalibrationSample| CalibrationSample {
        account_id: id.into(),
        ..s
    };
    // An account no longer configured, and another's sample in a list.
    put("removed", &[of("removed", reading(10, 0.1, 10.0))]);
    put("busy", &[of("removed", reading(10, 0.1, 10.0))]);
    assert!(restored(&db).samples().is_empty());

    // Malformed text empties that account alone.
    for bad in ["", "{", "[{\"account_id\":\"busy\"}]", "null"] {
        db.set_account_meta("busy", META_CALIBRATION_SAMPLES, bad)
            .unwrap();
        put("spent", &[of("spent", reading(10, 0.1, 10.0))]);
        let samples = restored(&db).samples();
        assert_eq!(samples.len(), 1, "{bad}");
        assert_eq!(samples[0].account_id, "spent");
    }
    put("spent", &[]);

    // Too old, and dated in the future.
    let window = |days_ago: i64, s: CalibrationSample| {
        let opened = now() - Duration::days(days_ago);
        CalibrationSample {
            observed_at: opened + (s.observed_at - s.window_opened.unwrap()),
            window_opened: Some(opened),
            ..s
        }
    };
    let fresh = window(6, reading(20, 0.2, 20.0));
    put(
        "busy",
        &[
            window(40, reading(20, 0.1, 10.0)),
            fresh.clone(),
            window(6, reading(6 * 24 + 1, 0.4, 40.0)),
        ],
    );
    assert_eq!(restored(&db).samples(), vec![fresh.clone()]);

    // A window whose pre-drop reading is too old goes whole: its later
    // readings would be valued as if the drop never happened.
    put(
        "busy",
        &[
            window(33, reading(24, 0.8, 80.0)),
            window(33, reading(100, 0.1, 82.0)),
            window(33, reading(120, 0.2, 92.0)),
            fresh.clone(),
        ],
    );
    assert_eq!(restored(&db).samples(), vec![fresh]);
}

#[tokio::test]
async fn only_a_pass_with_new_readings_writes() {
    let db = database();
    let p = Process::with(&db, SharedCalibration::new(32));
    let input = || input_at(now(), 103, 80.0, 2500.0);
    *p.source.0.lock() = input();

    // The view paths: a preview, and an input built for a view.
    let start = writes(&db);
    p.scheduler.preview(now()).await.unwrap();
    p.scheduler.calibration().augment(&mut input(), now());
    assert_eq!(p.samples().len(), 2);
    assert_eq!(writes(&db), start);

    // The next pass saves what a view recorded; one with nothing new, not.
    p.pass(input()).await;
    let saved = writes(&db);
    assert_eq!(saved, start + 1, "one row for the one account");
    p.pass(input()).await;
    assert_eq!(writes(&db), saved);

    // Nor does loading, or the first pass after it.
    let restarted = Process::restarted(&db, now());
    restarted.pass(input()).await;
    assert_eq!(writes(&db), saved);
}

#[tokio::test]
async fn a_failed_save_blocks_neither_the_pass_nor_the_reset_and_is_retried() {
    let db = database();
    let p = Process::with(&db, SharedCalibration::new(32));
    let rename = |from: &str, to: &str| {
        db.with(|c| c.execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}")))
            .unwrap();
    };
    rename("account_meta", "elsewhere");
    let run = p.pass(a_pool_near_its_limit()).await;
    assert_eq!(run.redemptions.len(), 1);
    rename("elsewhere", "account_meta");
    assert!(restored(&db).samples().is_empty());
    // Nothing new to record, but the last save is still due.
    p.pass(a_pool_near_its_limit()).await;
    assert_eq!(restored(&db).samples().len(), p.samples().len());
    assert!(!p.samples().is_empty());
}

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
const AG_TIER: &str = "antigravity:pro";

/// Hours before [`now`] the weekly windows of [`weekly`] opened.
const WEEK_AGE: i64 = 103;

/// A reading of `id`'s weekly window, `hours` after it opened.
fn weekly(id: &str, tier: &str, hours: i64, used: f64, spent: f64) -> CalibrationSample {
    let opened = now() - Duration::hours(WEEK_AGE);
    CalibrationSample {
        account_id: id.into(),
        tier_key: tier.into(),
        kind: WindowKind::SevenDay,
        scope: (tier == AG_TIER).then(|| "gemini".into()),
        spent_usd: spent,
        utilization_frac: used,
        observed_at: opened + Duration::hours(hours),
        window_opened: Some(opened),
    }
}

/// `busy` (Claude Code) and `ag` (Antigravity), whose Gemini week, the one of
/// [`weekly`], is `used` percent full. As in the router, the
/// recorded value of `ag` is left out.
fn with_antigravity(used: f64) -> PlannerInput {
    let mut i = input_at(now(), WEEK_AGE, 80.0, 2500.0);
    i.accounts.push(AccountConfig {
        provider: AG,
        ..account("ag")
    });
    let mut q = AccountQuota::new("ag", AG, now());
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
        used,
        Some(now() + Duration::hours(168 - WEEK_AGE)),
    ));
    i.quotas.push(q);
    i.usage.push(UsageRollup {
        hour: now() - Duration::hours(1),
        model: "gemini-4-flash".into(),
        target: "acct:ag".into(),
        requests: 1,
        api_equiv_usd: 1.0,
        ..Default::default()
    });
    i.leave_out_antigravity_value();
    i
}

/// An earlier version saved readings that make the Antigravity week $10, far
/// below its $120 default. No new reading could replace them, so they are
/// not loaded, and a drop since the last one is no reading either.
#[tokio::test]
async fn antigravity_readings_of_an_earlier_version_are_left_out() {
    for other_measured in [true, false] {
        let db = database();
        db.upsert_account("ag", AG, "", "active").unwrap();
        let all = ids(&["busy", "ag"]);
        let earlier = SharedCalibration::new(32);
        earlier.record([
            weekly("ag", AG_TIER, 40, 0.3, 3.0),
            weekly("ag", AG_TIER, 80, 0.8, 8.0),
        ]);
        let busy = [
            weekly("busy", TIER, 25, 0.1, 250.0),
            weekly("busy", TIER, 50, 0.2, 500.0),
        ];
        if other_measured {
            earlier.record(busy.clone());
        }
        let was = Calibration::from_samples(&earlier.samples());
        let was = was.capacity(AG_TIER, WindowKind::SevenDay);
        assert_eq!(was.source, CalibrationSource::Measured);
        assert!((was.usd_per_window - 10.0).abs() < 1e-6, "{was:?}");
        earlier.save(&db, &all).unwrap();
        let stored = db.account_meta("ag", META_CALIBRATION_SAMPLES).unwrap();
        assert!(stored.is_some());

        let cal = SharedCalibration::new(32);
        let loaded = cal.restore(&db, &all, now()).unwrap();
        let (source, usd) = if other_measured {
            assert_eq!(cal.samples(), busy);
            (CalibrationSource::Borrowed, 2500.0)
        } else {
            assert_eq!(loaded, 0);
            (CalibrationSource::Nominal, 120.0)
        };

        // At 80% as saved, then down to 10% in the same window.
        let process = Process::with(&db, cal);
        for used in [80.0, 10.0] {
            let plan = process.pass(with_antigravity(used)).await.plan;
            for (kind, usd) in [
                (WindowKind::SevenDay, usd),
                (WindowKind::FiveHour, usd / 4.0),
            ] {
                let size = size_of(&plan, AG_TIER, kind);
                assert_eq!(size.source, source, "{size:?}");
                assert!((size.usd_per_window - usd).abs() < 1e-6, "{size:?}");
            }
            if other_measured {
                let week = size(&plan, WindowKind::SevenDay);
                assert_eq!(week.source, CalibrationSource::Measured);
                assert!((week.usd_per_window - 2500.0).abs() < 1e-6, "{week:?}");
            }
            let samples = process.samples();
            assert!(samples.iter().all(|s| s.account_id != "ag"), "{samples:?}");
        }
        // The stored list is neither rewritten nor deleted.
        let after = db.account_meta("ag", META_CALIBRATION_SAMPLES).unwrap();
        assert_eq!(after, stored);
    }
}

/// The reading's own provider decides, not the account's present one, and a
/// left-out Antigravity reading takes no other provider's reading with it.
#[test]
fn a_saved_reading_is_told_by_its_own_provider() {
    let db = database();
    let claude = [reading(40, 0.4, 40.0), reading(50, 0.5, 50.0)];
    let mut saved = vec![CalibrationSample {
        tier_key: AG_TIER.into(),
        ..reading(30, 0.3, 3.0)
    }];
    saved.extend(claude.clone());
    let json = serde_json::to_string(&saved).unwrap();
    db.set_account_meta("busy", META_CALIBRATION_SAMPLES, &json)
        .unwrap();
    assert_eq!(restored(&db).samples(), claude);
}
