//! Estimated Workspace Team quota in the planner: capacity, learners,
//! simulator lanes and runway flags.

use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;

use pill_router_core::config::AccountConfig;
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{
    AccountQuota, BucketKey, BucketKind, QuotaBucket, plan_not_included_marker,
};
use pill_router_core::team_estimate::{SeatEstimate, TeamEstimates};
use pill_router_core::usage::UsageRollup;
use pill_router_planner::calibration::derive_samples;
use pill_router_planner::*;

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
const WS_TIER: &str = "ws-gemini-teams-premium-tier";

fn now() -> DateTime<Utc> {
    "2026-12-21T12:00:00Z".parse().unwrap()
}

fn account(id: &str, tier: &str) -> AccountConfig {
    AccountConfig {
        id: id.into(),
        provider: AG,
        label: format!("{id}-label"),
        enabled: true,
        http_oauth_enabled: false,
        plan_tier: tier.into(),
        priority: 0,
        weight: 1,
    }
}

fn bucket(kind: BucketKind, family: &str, used: f64, reset_h: i64) -> QuotaBucket {
    QuotaBucket::new(
        BucketKey::scoped(kind, family),
        used,
        Some(now() + Duration::hours(reset_h)),
    )
}

fn estimated(kind: BucketKind, used: f64, reset_h: i64) -> QuotaBucket {
    let mut b = bucket(kind, "gemini", used, reset_h);
    b.estimated = true;
    b
}

fn quota(id: &str, buckets: Vec<QuotaBucket>) -> AccountQuota {
    let mut q = AccountQuota::new(id, AG, now());
    q.buckets = buckets;
    q
}

/// Gemini demand on the Ultra account for the past week, $1 an hour.
fn gemini_usage(target: &str) -> Vec<UsageRollup> {
    (1..=168)
        .map(|h| UsageRollup {
            hour: now() - Duration::hours(h),
            model: "gemini-3-flash".into(),
            target: target.into(),
            requests: 1,
            input_tokens: 100_000,
            output_tokens: 0,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            api_equiv_usd: 1.0,
            actual_api_usd: 0.0,
            bucket_delta_pct: 0.0,
        })
        .collect()
}

/// A spent Ultra account and two unmetered Workspace Team seats.
fn fleet() -> PlannerInput {
    let mut i = PlannerInput::new(now());
    i.accounts = vec![
        account("ultra", "g1-ultra-tier"),
        account("ws-1", WS_TIER),
        account("ws-2", WS_TIER),
    ];
    i.quotas = vec![
        quota(
            "ultra",
            vec![
                bucket(BucketKind::FamilyFiveHour, "gemini", 0.0, 2),
                bucket(BucketKind::FamilySevenDay, "gemini", 100.0, 30),
            ],
        ),
        quota("ws-1", vec![plan_not_included_marker("claude_gpt")]),
        quota("ws-2", vec![plan_not_included_marker("claude_gpt")]),
    ];
    i.usage = gemini_usage("acct:ultra");
    i
}

/// The pool at 40% of its short window and 20% of its week, both seats
/// with `caps` (USD) and a `short_h`-hour short window.
fn estimates(caps: Option<(f64, f64)>, short_h: i64) -> TeamEstimates {
    let buckets = vec![
        estimated(BucketKind::FamilyFiveHour, 40.0, 3),
        estimated(BucketKind::FamilySevenDay, 20.0, 100),
    ];
    let mut e = TeamEstimates {
        generated_at: Some(now()),
        short_window_hours: short_h,
        ..TeamEstimates::default()
    };
    for id in ["ws-1", "ws-2"] {
        e.seats.insert(
            id.into(),
            SeatEstimate {
                domain: "example.com".into(),
                buckets: buckets.clone(),
                cap_5h_usd: caps.map(|c| c.0),
                cap_7d_usd: caps.map(|c| c.1),
            },
        );
    }
    e.grant_rollups = vec![UsageRollup {
        target: "acct:ws-1".into(),
        ..gemini_usage("acct:ws-1")[0].clone()
    }];
    e
}

fn capacity(i: &PlannerInput) -> PoolCapacitySnapshot {
    compute_capacity(
        i,
        &Calibration::default(),
        &[],
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
}

fn gemini_lane(s: &PoolCapacitySnapshot) -> &ProviderCapacity {
    s.providers
        .iter()
        .find(|p| p.provider == AG && p.group.as_deref() == Some("gemini"))
        .unwrap()
}

#[test]
fn estimated_seats_show_figures_without_counting_as_known() {
    // Without estimates: unmetered, nothing shown.
    let off = capacity(&fleet());
    let lane = gemini_lane(&off);
    assert_eq!(lane.unmetered_accounts, 2);
    assert_eq!(lane.estimated_accounts, 0);
    assert!(!lane.quota_estimated);
    assert_eq!(lane.usable_now_pct, 0.0);
    let text = serde_json::to_string(&off).unwrap();
    assert!(!text.contains("estimate"), "{text}");

    let mut i = fleet();
    i.apply_team_estimates(estimates(None, 5));
    assert!(i.estimates_applied());
    let on = capacity(&i);
    let ws = on.account("ws-1").unwrap();
    assert!(!ws.quota_known, "an estimate is never a measurement");
    assert!(ws.quota_estimated);
    assert_eq!(ws.state, AccountState::Ready);
    assert_eq!(ws.usable_now_pct, 60.0);
    assert_eq!(ws.short_left_pct, Some(60.0));
    assert_eq!(ws.week_left_pct, Some(80.0));
    assert_eq!(ws.binding.as_deref(), Some("family_five_hour:gemini"));
    let lane = gemini_lane(&on);
    assert_eq!(lane.unmetered_accounts, 0);
    assert_eq!(lane.estimated_accounts, 2);
    assert!(lane.quota_estimated);
    assert!(lane.quota_known, "the Ultra account is measured");
    // Ultra 0% (weight 10) plus two seats at 60% (2.5 each).
    assert_eq!(lane.usable_now_pct, 20.0);
    assert_eq!(on.estimates.as_ref().map(Vec::len), Some(0));

    // An all-estimated lane: figures, quota_known false.
    let mut i = fleet();
    i.accounts.retain(|a| a.id != "ultra");
    i.quotas.retain(|q| q.account_id != "ultra");
    i.apply_team_estimates(estimates(None, 5));
    let lane = gemini_lane(&capacity(&i)).clone();
    assert!(!lane.quota_known);
    assert!(lane.quota_estimated);
    assert_eq!(lane.usable_now_pct, 60.0);
    assert_eq!(lane.week_left_pct, 80.0);
}

#[test]
fn a_real_gemini_window_wins_over_the_estimate() {
    let mut i = fleet();
    i.quotas[1]
        .buckets
        .push(bucket(BucketKind::FamilySevenDay, "gemini", 70.0, 50));
    i.apply_team_estimates(estimates(None, 5));
    let est = i.estimates.as_ref().unwrap();
    assert!(!est.applied.contains("ws-1"));
    assert!(est.applied.contains("ws-2"));
    let ws1 = i.quotas.iter().find(|q| q.account_id == "ws-1").unwrap();
    assert!(ws1.buckets.iter().all(|b| !b.estimated));
    // Its leased traffic is not added either.
    assert!(!i.usage.iter().any(|r| r.target == "acct:ws-1"));
    let snap = capacity(&i);
    let a = snap.account("ws-1").unwrap();
    assert!(a.quota_known);
    assert!(!a.quota_estimated);
    assert_eq!(a.week_left_pct, Some(30.0));
    assert!(snap.account("ws-2").unwrap().quota_estimated);
}

#[test]
fn applied_seats_get_their_leased_traffic_and_a_quota_entry() {
    let mut i = fleet();
    // ws-2 was never polled.
    i.quotas.retain(|q| q.account_id != "ws-2");
    let before = i.usage.len();
    i.apply_team_estimates(estimates(None, 5));
    assert_eq!(i.usage.len(), before + 1);
    assert!(i.usage.iter().any(|r| r.target == "acct:ws-1"));
    let q = i.quotas.iter().find(|q| q.account_id == "ws-2").unwrap();
    assert_eq!(q.buckets.len(), 2);
    assert!(q.buckets.iter().all(|b| b.estimated));
}

#[test]
fn learners_never_read_an_estimated_window() {
    let a = account("ws-1", WS_TIER);
    let usage = gemini_usage("acct:ws-1");
    let real = quota(
        "ws-1",
        vec![
            bucket(BucketKind::FamilyFiveHour, "gemini", 40.0, 3),
            bucket(BucketKind::FamilySevenDay, "gemini", 20.0, 100),
        ],
    );
    let est = quota(
        "ws-1",
        vec![
            estimated(BucketKind::FamilyFiveHour, 40.0, 3),
            estimated(BucketKind::FamilySevenDay, 20.0, 100),
        ],
    );
    assert!(!derive_samples(&a, &real, &usage, &[], now()).is_empty());
    assert!(derive_samples(&a, &est, &usage, &[], now()).is_empty());

    let accounts = vec![a];
    let cal = Calibration::default();
    let rates = |q: &AccountQuota| {
        quota_observed_rates(&accounts, std::slice::from_ref(q), &[], &cal, now())
    };
    assert!(!rates(&real).is_empty(), "an unexplained real rise is burn");
    assert!(rates(&est).is_empty());
}

#[test]
fn simulator_serves_the_gemini_lane_from_estimates() {
    // Without estimates a polled unmetered seat has no Gemini lane.
    let (world, _) = build_world(&fleet());
    let ws = world.accounts.iter().find(|a| a.id == "ws-1").unwrap();
    assert!(
        !ws.lanes
            .iter()
            .any(|l| l.scope.as_deref() == Some("gemini"))
    );

    let mut i = fleet();
    i.apply_team_estimates(estimates(Some((2.0, 10.0)), 3));
    let (world, _) = build_world(&i);
    let ws = world.accounts.iter().find(|a| a.id == "ws-1").unwrap();
    assert!(ws.active);
    assert_eq!(ws.cap_5h_usd, 2.0);
    assert_eq!(ws.cap_7d_usd, 10.0);
    let lane = ws
        .lanes
        .iter()
        .position(|l| l.scope.as_deref() == Some("gemini"))
        .expect("a Gemini lane");
    let five = ws.lanes[lane].five.as_ref().unwrap();
    let week = ws.lanes[lane].week.as_ref().unwrap();
    assert_eq!(five.period_hours, 3, "the estimate's short window");
    assert_eq!(five.cap_usd, 2.0);
    assert!((five.used_usd - 0.8).abs() < 1e-9);
    assert_eq!(week.period_hours, 168);
    assert_eq!(week.cap_usd, 10.0);
    assert!((week.used_usd - 2.0).abs() < 1e-9);
    assert!((ws.lane_avail(lane) - 1.2).abs() < 1e-9);

    // Unpriced: calibration's capacity stays.
    let mut i = fleet();
    i.apply_team_estimates(estimates(None, 5));
    let (world, _) = build_world(&i);
    let base = build_world(&fleet()).0;
    let ws = world.accounts.iter().find(|a| a.id == "ws-1").unwrap();
    let before = base.accounts.iter().find(|a| a.id == "ws-1").unwrap();
    assert_eq!(ws.cap_7d_usd, before.cap_7d_usd);
    let five = ws
        .lanes
        .iter()
        .find(|l| l.scope.as_deref() == Some("gemini"))
        .and_then(|l| l.five.as_ref())
        .unwrap();
    assert_eq!(five.period_hours, 5);
}

/// A priced seat's caps are its share of the budgets, whatever its plan's
/// default size; an unpriced one has that size: a week a quarter of an
/// Ultra's, and a 5h window a quarter of the week.
#[test]
fn a_priced_seat_keeps_its_own_caps_and_an_unpriced_one_takes_the_plans_size() {
    let caps = |priced: Option<(f64, f64)>| {
        let mut i = fleet();
        i.apply_team_estimates(estimates(priced, 5));
        let (world, _) = build_world(&i);
        let of = |id: &str| {
            let a = world.accounts.iter().find(|a| a.id == id).unwrap();
            let lane = a
                .lanes
                .iter()
                .find(|l| l.scope.as_deref() == Some("gemini"))
                .unwrap();
            let window = |w: &Option<simulator::Window>| w.as_ref().unwrap().cap_usd;
            assert_eq!(window(&lane.five), a.cap_5h_usd);
            assert_eq!(window(&lane.week), a.cap_7d_usd);
            (a.cap_5h_usd, a.cap_7d_usd)
        };
        assert_eq!(of("ws-1"), of("ws-2"));
        (of("ws-1"), of("ultra"))
    };
    let (seat, ultra) = caps(Some((2.0, 10.0)));
    assert_eq!(seat, (2.0, 10.0));
    assert_eq!(ultra, (300.0, 1200.0));
    let (seat, ultra) = caps(None);
    assert_eq!(seat, (75.0, 300.0));
    assert_eq!(ultra, (300.0, 1200.0));
}

#[test]
fn runways_and_swimlanes_flag_estimates() {
    let off = plan_run(&fleet());
    assert!(off.plan.runway.iter().all(|r| !r.estimated));
    let f = build_detailed_forecast(&fleet(), &[], &ForecastOptions::default());
    assert!(!f.estimates_applied);
    let text = serde_json::to_string(&f).unwrap();
    assert!(!text.contains("estimate"), "{text}");

    let mut i = fleet();
    i.apply_team_estimates(estimates(Some((2.0, 10.0)), 5));
    let on = plan_run(&i);
    let gem = on
        .plan
        .runway
        .iter()
        .find(|r| r.provider == AG && r.group.as_deref() == Some("gemini"))
        .unwrap();
    assert!(gem.estimated);
    let f = build_detailed_forecast(&i, &[], &ForecastOptions::default());
    assert!(f.estimates_applied);
    assert!(
        f.runway
            .iter()
            .filter(|r| r.provider == AG)
            .any(|r| r.estimated)
    );
    let ws = f
        .swimlanes
        .iter()
        .find(|s| s.account_id == "ws-1" && s.group.as_deref() == Some("gemini"))
        .expect("an estimated seat's swimlane");
    assert!(ws.estimated);
    let ultra = f
        .swimlanes
        .iter()
        .find(|s| s.account_id == "ultra")
        .unwrap();
    assert!(!ultra.estimated);

    // An inactive estimated seat rests nothing on estimates.
    let mut i = fleet();
    for a in &mut i.accounts {
        if a.id.starts_with("ws-") {
            a.enabled = false;
        }
    }
    i.apply_team_estimates(estimates(None, 5));
    assert!(plan_run(&i).plan.runway.iter().all(|r| !r.estimated));
}

#[test]
fn model_groups_and_the_next_unlock_flag_estimates() {
    // Without estimates nothing is flagged.
    let off = capacity(&fleet());
    let lane = gemini_lane(&off);
    assert!(lane.model_groups.iter().all(|g| !g.estimated));
    assert!(lane.next_unlock.as_ref().is_none_or(|u| !u.estimated));

    // Both seats' estimated short windows are spent and reset in 3 hours:
    // the lane's next unlock is an estimated seat's, before Ultra's week.
    let mut i = fleet();
    let mut est = estimates(None, 5);
    for s in est.seats.values_mut() {
        s.buckets = vec![
            estimated(BucketKind::FamilyFiveHour, 100.0, 3),
            estimated(BucketKind::FamilySevenDay, 20.0, 100),
        ];
    }
    i.apply_team_estimates(est);
    let on = capacity(&i);
    let ws = on.account("ws-1").unwrap();
    let gemini = ws.families.iter().find(|f| f.family == "gemini").unwrap();
    assert!(gemini.estimated);
    assert!(
        ws.families
            .iter()
            .filter(|f| f.family != "gemini")
            .all(|f| !f.estimated)
    );
    let ultra = on.account("ultra").unwrap();
    assert!(ultra.families.iter().all(|f| !f.estimated));
    let lane = gemini_lane(&on);
    let unlock = lane.next_unlock.as_ref().expect("an unlock");
    assert!(unlock.account_id.starts_with("ws-"), "{unlock:?}");
    assert!(unlock.estimated);
    let group = lane
        .model_groups
        .iter()
        .find(|g| g.group == "gemini")
        .expect("the Gemini group");
    assert!(group.estimated, "{group:?}");
    assert!(
        lane.model_groups
            .iter()
            .filter(|g| g.group != "gemini")
            .all(|g| !g.estimated)
    );
    let text = serde_json::to_string(&off).unwrap();
    assert!(!text.contains("estimated"), "skipped when false: {text}");
}

#[test]
fn headline_parts_mark_an_estimated_runway() {
    let off = plan_run(&fleet());
    assert!(
        runway_parts(&off.plan.runway, false)
            .iter()
            .all(|p| !p.contains("est."))
    );
    assert!(!off.plan.summary.contains("est."), "{}", off.plan.summary);

    let mut i = fleet();
    i.apply_team_estimates(estimates(Some((2.0, 10.0)), 5));
    let on = plan_run(&i);
    let parts = runway_parts(&on.plan.runway, false);
    let gem = parts
        .iter()
        .find(|p| p.contains("Antigravity (Gemini)"))
        .expect("a Gemini runway part");
    assert!(gem.ends_with("Antigravity (Gemini) est."), "{parts:?}");
    assert!(
        parts
            .iter()
            .filter(|p| !p.contains("(Gemini)"))
            .all(|p| !p.contains("est.")),
        "{parts:?}"
    );
    assert!(
        on.plan.summary.contains("(Gemini) est."),
        "{}",
        on.plan.summary
    );
}
