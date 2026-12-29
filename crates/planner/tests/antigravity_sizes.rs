//! Antigravity window sizes in the planner: a Workspace Team Premium seat is
//! a quarter of an Ultra account, and a full 5h window a quarter of the week.

use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;

use pill_router_core::config::AccountConfig;
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::usage::UsageRollup;
use pill_router_planner::demand::StreamDemand;
use pill_router_planner::*;

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
const ULTRA: &str = "g1-ultra-tier";
const TEAM: &str = "ws-gemini-teams-premium-tier";

fn now() -> DateTime<Utc> {
    "2026-12-21T12:00:00Z".parse().unwrap()
}

/// Account `id` on `tier`, with `five` and `week` percent of its Gemini
/// windows used; they reset in `five_h` and `week_h` hours.
fn add(i: &mut PlannerInput, id: &str, tier: &str, five: (f64, i64), week: (f64, i64)) {
    i.accounts.push(AccountConfig {
        id: id.into(),
        provider: AG,
        label: id.into(),
        enabled: true,
        http_oauth_enabled: false,
        plan_tier: tier.into(),
        priority: 0,
        weight: 1,
    });
    let mut q = AccountQuota::new(id, AG, now());
    for (kind, (used, reset_h)) in [
        (BucketKind::FamilyFiveHour, five),
        (BucketKind::FamilySevenDay, week),
    ] {
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(kind, "gemini"),
            used,
            Some(now() + Duration::hours(reset_h)),
        ));
    }
    i.quotas.push(q);
}

fn gemini() -> StreamKey {
    StreamKey {
        provider: AG,
        scope: Some("gemini".into()),
    }
}

/// Two readings that measure a Claude Code tier's windows, so Antigravity
/// borrows both ratios (5h: 40 per weight unit, week: 100).
fn claude_readings() -> Vec<CalibrationSample> {
    [(WindowKind::FiveHour, 100.0), (WindowKind::SevenDay, 250.0)]
        .into_iter()
        .flat_map(|(kind, spent_usd)| {
            let one = CalibrationSample {
                account_id: "cc".into(),
                tier_key: "claude_code:max_5x".into(),
                kind,
                scope: None,
                spent_usd,
                utilization_frac: 0.5,
                observed_at: now() - Duration::hours(1),
                window_opened: None,
            };
            [one.clone(), one]
        })
        .collect()
}

#[test]
fn four_team_premium_seats_weigh_as_much_as_one_ultra() {
    let mut i = PlannerInput::new(now());
    add(&mut i, "ultra", ULTRA, (0.0, 2), (0.0, 100));
    for id in ["s1", "s2", "s3", "s4"] {
        add(&mut i, id, TEAM, (100.0, 2), (100.0, 100));
    }
    let none = BTreeMap::new();
    let snap = compute_capacity(&i, &Calibration::default(), &[], &none, &BTreeMap::new());
    let lane = snap
        .providers
        .iter()
        .find(|p| p.provider == AG && p.group.as_deref() == Some("gemini"))
        .unwrap();
    assert_eq!(lane.usable_now_pct, 50.0);
    assert_eq!(lane.week_left_pct, 50.0);
}

/// One hour of demand that fills the 5h window takes 25% off the week, at
/// nominal and at borrowed sizes, and the rest of the demand is not served.
#[test]
fn draining_a_full_five_hour_window_takes_a_quarter_of_the_week() {
    for (samples, source) in [
        (vec![], CalibrationSource::Nominal),
        (claude_readings(), CalibrationSource::Borrowed),
    ] {
        for tier in [ULTRA, TEAM] {
            let mut i = PlannerInput::new(now());
            i.calibration_samples = samples.clone();
            i.horizon_hours = Some(24);
            add(&mut i, "a", tier, (0.0, 4), (0.0, 100));
            let (mut world, cal) = build_world(&i);
            let key = format!("antigravity:{tier}");
            assert_eq!(cal.capacity(&key, WindowKind::FiveHour).source, source);
            let a = &world.accounts[0];
            assert_eq!(a.cap_5h_usd, a.cap_7d_usd / 4.0, "{tier} {source:?}");

            // Twice what the 5h window holds, every hour.
            let rate = 2.0 * a.cap_5h_usd;
            let demand = StreamDemand {
                rate_24h: rate,
                rate_7d: rate,
                base_usd_per_hour: rate,
                hour_shape: vec![1.0; 24],
                observed_usd_per_hour: 0.0,
                own_shape: false,
            };
            world.demand.streams = BTreeMap::from([(gemini(), demand)]);
            let trace = world.simulate(&world.empty_schedule(), true).trace.unwrap();
            let used = |h: usize| {
                let lane = &trace[h][0].lanes[0];
                let frac = |w: &Option<simulator::Window>| w.as_ref().unwrap().used_frac();
                (frac(&lane.five), frac(&lane.week))
            };
            assert_eq!(used(0), (0.0, 0.0));
            let (five, week) = used(1);
            assert!((five - 1.0).abs() < 1e-9, "{tier} {source:?}: {five}");
            assert!((week - 0.25).abs() < 1e-9, "{tier} {source:?}: {week}");
            // Four 5h windows empty the week: the one open now and the ones
            // from hours 4, 9 and 14.
            assert!((used(14).1 - 0.75).abs() < 1e-9);
            assert!((used(15).1 - 1.0).abs() < 1e-9);
        }
    }
}

/// The same Gemini load on a Team seat and on an Ultra account.
#[test]
fn moving_a_load_from_a_team_seat_to_ultra_burns_a_quarter_of_the_share() {
    // Recorded demand of $10 an hour, all day.
    let run = |tier: &str| {
        let mut i = PlannerInput::new(now());
        add(&mut i, "a", tier, (0.0, 5), (0.0, 168));
        i.usage = (1..=168)
            .map(|h| UsageRollup {
                hour: now() - Duration::hours(h),
                model: "gemini-3-flash".into(),
                target: "acct:a".into(),
                requests: 1,
                api_equiv_usd: 10.0,
                ..Default::default()
            })
            .collect();
        plan_run(&i)
    };
    let (team, ultra) = (run(TEAM), run(ULTRA));
    let burn = |run: &PlanRun| {
        let week = |h: usize| {
            let lane = &run.baseline.trace.as_ref().unwrap()[h][0].lanes[0];
            lane.week.as_ref().unwrap().used_frac()
        };
        (week(20) - week(0)) / 20.0
    };
    assert!((burn(&team) - 10.0 / 300.0).abs() < 1e-9, "{}", burn(&team));
    assert!((burn(&team) / burn(&ultra) - 4.0).abs() < 1e-9);
    let runway = |run: &PlanRun| {
        let mut lanes = run.plan.runway.iter();
        let r = lanes.find(|r| r.group.as_deref() == Some("gemini"));
        (r.unwrap().runs_dry_at.unwrap() - now()).num_hours()
    };
    // $300 and $1,200 weeks at $10 an hour.
    assert_eq!((runway(&team), runway(&ultra)), (30, 120));
}

/// A load only the quota windows show: a Team seat whose week went to 20% in
/// 10 hours burns 2% an hour, which is 0.5% of an Ultra week.
#[test]
fn a_leased_load_read_from_a_team_seat_is_a_quarter_of_the_share_on_ultra() {
    let cal = Calibration::default();
    let rate = |tier: &str, used: f64| {
        let mut i = PlannerInput::new(now());
        add(&mut i, "a", tier, (0.0, 2), (used, 158));
        quota_observed_rates(&i.accounts, &i.quotas, &[], &cal, now())[&gemini()]
    };
    let team = rate(TEAM, 20.0);
    assert!((team - 6.0).abs() < 1e-9, "{team}");
    let week = |tier: &str| {
        cal.capacity(&format!("antigravity:{tier}"), WindowKind::SevenDay)
            .usd_per_window
    };
    assert!((team / week(TEAM) - 0.02).abs() < 1e-9);
    assert!((team / week(ULTRA) - 0.005).abs() < 1e-9);
    // The same dollars: 5% of an Ultra week in the same 10 hours.
    assert!((rate(ULTRA, 5.0) - team).abs() < 1e-9);
}
