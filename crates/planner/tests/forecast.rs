//! Detailed forecast: horizons, legacy series shape, outcomes, swimlanes,
//! unlocks, waste risks, paid-API spill and filters.

use chrono::{DateTime, Duration, Utc};

use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{BankedGrant, ConsumeMode, GrantClears, GrantScope};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::usage::UsageRollup;
use pill_router_planner::*;

mod common;
use common::plan;

const CC: SubscriptionProvider = SubscriptionProvider::ClaudeCode;

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-07T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn account(id: &str, provider: SubscriptionProvider, tier: &str) -> AccountConfig {
    AccountConfig {
        id: id.into(),
        provider,
        label: format!("{id}-label"),
        enabled: true,
        http_oauth_enabled: false,
        plan_tier: tier.into(),
        priority: 0,
        weight: 1,
    }
}

fn quota(
    id: &str,
    provider: SubscriptionProvider,
    five: (f64, i64),
    week: (f64, i64),
) -> AccountQuota {
    let mut q = AccountQuota::new(id, provider, now());
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        five.0,
        Some(now() + Duration::hours(five.1)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        week.0,
        Some(now() + Duration::hours(week.1)),
    ));
    q
}

fn flat_usage(target: &str, model: &str, usd_per_hour: f64) -> Vec<UsageRollup> {
    (1..=168)
        .map(|h| UsageRollup {
            hour: now() - Duration::hours(h),
            model: model.into(),
            target: target.into(),
            requests: 1,
            api_equiv_usd: usd_per_hour,
            ..Default::default()
        })
        .collect()
}

fn grant(id: &str, acct: &str) -> BankedGrant {
    BankedGrant {
        id: id.into(),
        account_id: acct.into(),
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
    }
}

fn input(
    accounts: Vec<AccountConfig>,
    quotas: Vec<AccountQuota>,
    grants: Vec<BankedGrant>,
    usage: Vec<UsageRollup>,
) -> PlannerInput {
    let mut i = PlannerInput::new(now());
    i.accounts = accounts;
    i.quotas = quotas;
    i.grants = grants;
    i.usage = usage;
    i
}

fn detailed(i: &PlannerInput) -> DetailedForecast {
    build_detailed_forecast(i, &[], &ForecastOptions::default())
}

#[test]
fn exact_hour_horizons_and_clamping() {
    let base = input(
        vec![account("a", CC, "pro")],
        vec![quota("a", CC, (10.0, 3), (20.0, 100))],
        vec![],
        flat_usage("acct:a", "claude-sonnet-4-5", 0.5),
    );
    for (want, got) in [
        (Some(24), 24),
        (Some(48), 48),
        (Some(168), 168),
        (Some(336), 336),
        (Some(5000), 720),
        (Some(0), 1),
        (None, 14 * 24),
    ] {
        let mut i = base.clone();
        i.horizon_hours = want;
        let f = detailed(&i);
        assert_eq!(f.horizon_hours, got, "{want:?}");
        assert_eq!(f.series[&CC].len(), got);
        // The legacy planner sees the same horizon.
        assert_eq!(plan(&i).horizon_hours, got as i64);
    }
}

#[test]
fn legacy_series_fields_match_the_plain_plan() {
    let mut i = input(
        vec![account("a", CC, "pro")],
        vec![quota("a", CC, (0.0, 3), (100.0, 96))],
        vec![grant("g", "a")],
        flat_usage("acct:a", "claude-opus-5-5", 1.0),
    );
    i.horizon_hours = Some(168);
    let f = detailed(&i);
    let p = plan(&i);
    let legacy: Vec<&ForecastPoint> = p
        .forecast
        .points
        .iter()
        .filter(|x| x.provider == CC)
        .collect();
    let pts = &f.series[&CC];
    assert_eq!(legacy.len(), pts.len());
    for (l, n) in legacy.iter().zip(pts) {
        assert_eq!(l.t, n.t);
        assert_eq!(l.api_spill_usd_without, n.api_spill_usd_without);
        assert_eq!(l.api_spill_usd_with, n.api_spill_usd_with);
        // The weekly share left is read like usable (tier-weighted at the
        // start of the hour), so usable never tops it.
        assert!(n.usable_pct_without <= n.without_resets, "{n:?}");
        assert!(n.usable_pct_with <= n.with_resets, "{n:?}");
    }
    // Hour 0 reads the live week: spent.
    assert_eq!(pts[0].without_resets, 0.0);
    let v = serde_json::to_value(&pts[0]).unwrap();
    for k in [
        "t",
        "without_resets",
        "with_resets",
        "api_spill_usd_without",
        "api_spill_usd_with",
        "usable_pct_without",
        "usable_pct_with",
        "demand_usd",
        "served_usd_without",
        "served_usd_with",
        "unmet_usd_without",
        "unmet_usd_with",
        "outcome_without",
        "outcome_with",
        "ready_count_without",
        "ready_count_with",
        "waiting_5h_count_without",
        "waiting_5h_count_with",
        "spent_count_without",
        "spent_count_with",
    ] {
        assert!(v.get(k).is_some(), "missing {k}");
    }
    assert_eq!(f.runway, p.runway);
    assert_eq!(f.value, p.value);

    // The week is spent without resets; the grant redeems now with resets.
    assert_eq!(pts[0].outcome_without, HourOutcome::PaidApi);
    assert_eq!(pts[0].spent_count_without, 1);
    assert!(pts[1].usable_pct_with > 0.0, "{:?}", pts[1]);
    let lane = &f.swimlanes[0];
    let redeem = lane
        .events
        .iter()
        .find(|e| e.kind == ForecastEventKind::GrantRedeem)
        .expect("grant redemption event");
    assert_eq!(redeem.at, now());
    assert!(redeem.adds_pct > 90.0, "{redeem:?}");
    assert!(
        f.unlocks
            .iter()
            .any(|u| u.kind == ForecastEventKind::GrantRedeem)
    );
    assert!(f.paid_api.api_fallback_available);
    assert!(f.paid_api.total_spill_usd_without > f.paid_api.total_spill_usd_with);
    assert!(f.paid_api.saved_usd > 0.0);
    assert_eq!(f.paid_api.first_spill_at_without, Some(now()));
}

#[test]
fn outcome_rule() {
    assert_eq!(hour_outcome(0.0, 0.0, 0.0, 0.0, 0, 0), HourOutcome::Idle);
    assert_eq!(hour_outcome(1.0, 0.5, 0.5, 50.0, 3, 3), HourOutcome::Outage);
    assert_eq!(
        hour_outcome(1.0, 0.0, 0.5, 50.0, 3, 3),
        HourOutcome::PaidApi
    );
    assert_eq!(hour_outcome(1.0, 0.0, 0.0, 15.0, 3, 3), HourOutcome::Tight);
    assert_eq!(hour_outcome(1.0, 0.0, 0.0, 80.0, 3, 1), HourOutcome::Tight);
    assert_eq!(
        hour_outcome(1.0, 0.0, 0.0, 80.0, 1, 1),
        HourOutcome::Covered
    );
    assert_eq!(
        hour_outcome(1.0, 0.0, 0.0, 80.0, 3, 2),
        HourOutcome::Covered
    );
}

#[test]
fn no_paid_fallback_reads_as_outage() {
    let mut i = input(
        vec![account("a", CC, "pro")],
        vec![quota("a", CC, (0.0, 3), (100.0, 96))],
        vec![],
        flat_usage("acct:a", "claude-opus-5-5", 1.0),
    );
    i.api_fallback_available = false;
    i.horizon_hours = Some(24);
    let f = detailed(&i);
    let pts = &f.series[&CC];
    assert_eq!(pts[0].outcome_without, HourOutcome::Outage);
    assert!(pts[0].unmet_usd_without > 0.0);
    assert!(!f.paid_api.api_fallback_available);
    assert_eq!(f.paid_api.total_spill_usd_without, 0.0);
    assert_eq!(f.paid_api.first_spill_at_without, None);
}

#[test]
fn weekly_reset_with_unused_quota_is_a_waste_risk() {
    // A fresh week reading with no traffic: no demand at all, and the whole
    // weekly window expires unused at its reset.
    let mut i = input(
        vec![account("a", CC, "pro")],
        vec![quota("a", CC, (0.0, 3), (0.0, 24))],
        vec![],
        vec![],
    );
    i.horizon_hours = Some(48);
    let f = detailed(&i);
    let w = f.waste_risks.first().expect("waste risk");
    assert_eq!(w.account_id, "a");
    assert_eq!(w.resets_at, now() + Duration::hours(24));
    assert_eq!(w.predicted_unused_pct, 100.0);
    assert!((w.predicted_unused_usd - 120.0).abs() < 0.01, "{w:?}");
    assert!(!w.calibrated);
    let ev = f.swimlanes[0]
        .events
        .iter()
        .find(|e| e.kind == ForecastEventKind::Reset7d)
        .expect("weekly reset event");
    assert_eq!(ev.wasted_pct, 100.0);
    // Nothing was used, so the reset unlocks nothing.
    assert!(f.unlocks.is_empty(), "{:?}", f.unlocks);
    assert!(
        f.series[&CC]
            .iter()
            .all(|p| p.outcome_without == HourOutcome::Idle)
    );
    assert_eq!(f.swimlanes[0].segments.len(), 1);
    assert_eq!(f.swimlanes[0].segments[0].state, LaneState::Ready);

    // A used week reading with no recorded traffic is inferred as unmetered
    // demand: the reset restores what was used and the rest is at risk.
    let mut i = input(
        vec![account("a", CC, "pro")],
        vec![quota("a", CC, (0.0, 3), (10.0, 24))],
        vec![],
        vec![],
    );
    i.horizon_hours = Some(48);
    let f = detailed(&i);
    let w = f.waste_risks.first().expect("waste risk");
    assert!(
        w.predicted_unused_pct > 50.0 && w.predicted_unused_pct < 90.0,
        "{w:?}"
    );
    let reset = f
        .unlocks
        .iter()
        .find(|u| u.kind == ForecastEventKind::Reset7d)
        .expect("weekly reset unlock");
    assert!(reset.adds_account_pct > 10.0, "{reset:?}");
    assert_eq!(reset.adds_pool_pct, reset.adds_account_pct);
    // By the weekly reset the 5h window carries the hour since its own last
    // refill, which bounds what the week's refill makes usable.
    let restored = 100.0 - reset.wasted_pct;
    assert!(
        reset.adds_account_pct <= restored + 0.11 && reset.adds_account_pct >= restored - 2.0,
        "{reset:?}"
    );
    assert_eq!(reset.wasted_pct, w.predicted_unused_pct);
    let v = serde_json::to_value(reset).unwrap();
    assert_eq!(v["kind"], "reset_7d");

    // The same account excluded by account health serves nothing: none of
    // its resets is an unlock of the pool.
    i.health_excluded.insert("a".into());
    let f = detailed(&i);
    assert!(
        f.unlocks.iter().all(|u| u.account_id != "a"),
        "{:?}",
        f.unlocks
    );
    assert!(f.waste_risks.is_empty(), "{:?}", f.waste_risks);
}

#[test]
fn held_grant_lapsing_in_horizon_is_reported() {
    let mut g = grant("g", "a");
    g.expires_at = Some(now() + Duration::hours(30));
    let mut i = input(
        vec![account("a", CC, "pro")],
        vec![quota("a", CC, (50.0, 3), (60.0, 120))],
        vec![g],
        vec![],
    );
    i.policy.per_grant.insert("g".into(), ConsumeMode::Hold);
    i.horizon_hours = Some(48);
    let f = detailed(&i);
    let e = f.swimlanes[0]
        .events
        .iter()
        .find(|e| e.kind == ForecastEventKind::GrantExpire)
        .expect("expiry event");
    assert_eq!(e.at, now() + Duration::hours(30));
    assert!(e.wasted_usd > 0.0, "{e:?}");
}

#[test]
fn forty_accounts_two_weeks_stay_compact() {
    let accounts: Vec<AccountConfig> = (0..40)
        .map(|k| {
            account(
                &format!("a{k:02}"),
                CC,
                if k % 5 == 0 { "max_5x" } else { "pro" },
            )
        })
        .collect();
    let quotas: Vec<AccountQuota> = (0..40)
        .map(|k| {
            quota(
                &format!("a{k:02}"),
                CC,
                ((k * 7 % 100) as f64, 1 + k as i64 % 5),
                ((k * 13 % 90) as f64, 6 + 4 * k as i64),
            )
        })
        .collect();
    let mut i = input(
        accounts,
        quotas,
        vec![],
        flat_usage("acct:a00", "claude-sonnet-4-5", 40.0),
    );
    i.horizon_hours = Some(336);
    let f = detailed(&i);
    assert_eq!(f.swimlanes.len(), 40);
    let start = now();
    let end = now() + Duration::hours(336);
    let mut total = 0;
    let mut changed = false;
    for s in &f.swimlanes {
        assert!(!s.segments.is_empty());
        assert_eq!(s.segments[0].start_t, start, "{}", s.account_id);
        assert_eq!(s.segments.last().unwrap().end_t, end);
        for w in s.segments.windows(2) {
            assert_eq!(w[0].end_t, w[1].start_t);
            assert_ne!(w[0].state, w[1].state);
        }
        changed |= s.segments.len() > 1;
        total += s.segments.len();
    }
    assert!(changed, "demand never moved any account out of ready");
    // Run-length encoding: far fewer segments than account-hours.
    assert!(total * 4 < 40 * 336, "{total} segments");
    let bytes = serde_json::to_vec(&f.swimlanes).unwrap().len();
    assert!(bytes < 1_500_000, "{bytes} bytes");
    let pts = &f.series[&CC];
    assert_eq!(pts.len(), 336);
    assert!(pts.iter().any(|p| p.ready_count_without < 40));
    // Unlocks are chronological.
    assert!(f.unlocks.windows(2).all(|w| w[0].at <= w[1].at));
}

#[test]
fn provider_and_group_filters() {
    let ag = SubscriptionProvider::Antigravity;
    let mut agq = AccountQuota::new("g1", ag, now());
    for (fam, used) in [("claude_gpt", 90.0), ("gemini", 10.0)] {
        agq.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, fam),
            used,
            Some(now() + Duration::hours(2)),
        ));
        agq.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, fam),
            used,
            Some(now() + Duration::hours(100)),
        ));
    }
    let mut i = input(
        vec![account("a", CC, "pro"), account("g1", ag, "")],
        vec![quota("a", CC, (10.0, 3), (20.0, 100)), agq],
        vec![],
        // Heavy enough that Claude spills to paid API within the horizon.
        flat_usage("acct:a", "claude-sonnet-4-5", 40.0),
    );
    i.horizon_hours = Some(24);
    let all = detailed(&i);
    assert!(all.paid_api.total_spill_usd_without > 0.0);
    assert!(all.series.contains_key(&CC));
    assert!(all.series.contains_key(&ag));
    // The Antigravity account gets one swimlane per lane.
    let lanes: Vec<(SubscriptionProvider, Option<&str>)> = all
        .swimlanes
        .iter()
        .map(|s| (s.provider, s.group.as_deref()))
        .collect();
    assert_eq!(
        lanes,
        vec![(CC, None), (ag, Some("gemini")), (ag, Some("claude_gpt"))]
    );
    assert_eq!(
        all.lane_series.keys().collect::<Vec<_>>(),
        vec!["antigravity:claude_gpt", "antigravity:gemini"]
    );
    assert_eq!(
        all.lane_series["antigravity:gemini"][0].usable_pct_without,
        90.0
    );
    assert_eq!(
        all.lane_series["antigravity:claude_gpt"][0].usable_pct_without,
        10.0
    );

    let only_ag = build_detailed_forecast(
        &i,
        &[],
        &ForecastOptions {
            provider: Some(ag),
            ..Default::default()
        },
    );
    assert_eq!(only_ag.series.keys().collect::<Vec<_>>(), vec![&ag]);
    assert!(only_ag.swimlanes.iter().all(|s| s.provider == ag));
    assert!(only_ag.runway.iter().all(|r| r.provider == ag));
    assert!(only_ag.model_groups.iter().all(|g| g.provider == ag));
    // The account burned 90% of claude_gpt and 10% of gemini without a
    // recorded row: that observed burn is its demand, so claude_gpt (10%
    // left) weighs 0.9 and gemini (90% left) 0.1: 0.9 * 10 + 0.1 * 90.
    assert_eq!(only_ag.series[&ag][0].usable_pct_without, 18.0);

    let gemini = build_detailed_forecast(
        &i,
        &[],
        &ForecastOptions {
            provider: Some(ag),
            group: Some("Gemini".into()),
            ..Default::default()
        },
    );
    assert_eq!(gemini.group.as_deref(), Some("gemini"));
    assert_eq!(gemini.series[&ag][0].usable_pct_without, 90.0);
    assert_eq!(gemini.model_groups.len(), 1);
    assert_eq!(gemini.model_groups[0].group, "gemini");
    // The Claude account has no `gemini` lane: no swimlane, no usable share.
    let both = build_detailed_forecast(
        &i,
        &[ApiProviderSpend {
            id: "x".into(),
            name: "X".into(),
            daily_cap_usd: Some(5.0),
            ..Default::default()
        }],
        &ForecastOptions {
            group: Some("gemini".into()),
            ..Default::default()
        },
    );
    assert!(both.swimlanes.iter().all(|s| s.provider == ag));
    // No Claude account reports `gemini`: no bogus 0% Claude series.
    assert_eq!(both.series.keys().collect::<Vec<_>>(), vec![&ag]);
    assert_eq!(both.paid_api.providers.len(), 1);
    // Spill stays provider-wide under a group filter: Claude's spill is
    // still counted though no Claude account reports `gemini`.
    assert!(both.paid_api.total_spill_usd_without > 0.0);
    assert_eq!(
        both.paid_api.total_spill_usd_without,
        all.paid_api.total_spill_usd_without
    );
    // Naming the provider keeps its series even without the group.
    let named = build_detailed_forecast(
        &i,
        &[],
        &ForecastOptions {
            provider: Some(CC),
            group: Some("gemini".into()),
            ..Default::default()
        },
    );
    assert_eq!(named.series[&CC][0].usable_pct_without, 0.0);
}

fn reset_unlocks(f: &DetailedForecast, id: &str) -> Vec<ForecastUnlock> {
    f.unlocks
        .iter()
        .filter(|u| {
            u.account_id == id
                && matches!(
                    u.kind,
                    ForecastEventKind::Reset5h | ForecastEventKind::Reset7d
                )
        })
        .cloned()
        .collect()
}

#[test]
fn unlock_amounts_match_capacity_on_the_bug_case() {
    let mut i = input(
        vec![account("a", CC, "pro"), account("b", CC, "pro")],
        vec![
            // 5h fresh, week spent.
            quota("a", CC, (0.0, 4), (100.0, 72)),
            // 5h full, half the week left.
            quota("b", CC, (100.0, 2), (50.0, 100)),
        ],
        vec![],
        vec![],
    );
    i.horizon_hours = Some(24);
    let f = detailed(&i);
    let cap = compute_capacity(
        &i,
        &Calibration::default(),
        &[],
        &Default::default(),
        &Default::default(),
    );
    let next = cap.provider(CC).unwrap().next_unlock.clone().unwrap();
    assert_eq!(next.adds_account_pct, 50.0);
    assert_eq!(next.adds_pool_pct, 25.0);
    let u = &f.unlocks[0];
    assert_eq!(u.account_id, "b");
    assert_eq!(u.kind, ForecastEventKind::Reset5h);
    assert_eq!(u.at, next.at);
    // The 5h refill is bounded by the half week left, not the full window.
    assert_eq!(u.adds_account_pct, 50.0);
    assert_eq!(u.adds_pool_pct, next.adds_pool_pct);
}

#[test]
fn five_hour_refill_on_a_spent_week_unlocks_nothing() {
    let mut i = input(
        vec![account("a", CC, "pro")],
        vec![quota("a", CC, (30.0, 2), (100.0, 100))],
        vec![],
        vec![],
    );
    i.horizon_hours = Some(24);
    let f = detailed(&i);
    assert!(reset_unlocks(&f, "a").is_empty(), "{:?}", f.unlocks);
    assert!(
        f.swimlanes[0]
            .events
            .iter()
            .all(|e| e.kind != ForecastEventKind::Reset5h),
        "{:?}",
        f.swimlanes[0].events
    );
}

#[test]
fn inactive_account_emits_no_natural_reset_unlocks() {
    let mut q = quota("a", CC, (80.0, 2), (40.0, 10));
    q.needs_signin = true;
    let mut i = input(vec![account("a", CC, "pro")], vec![q], vec![], vec![]);
    i.horizon_hours = Some(24);
    let f = detailed(&i);
    assert!(reset_unlocks(&f, "a").is_empty(), "{:?}", f.unlocks);
    let lane = &f.swimlanes[0];
    assert!(lane.segments.iter().all(|s| s.state == LaneState::Inactive));
    assert!(
        lane.events.iter().all(|e| !matches!(
            e.kind,
            ForecastEventKind::Reset5h | ForecastEventKind::Reset7d
        )),
        "{:?}",
        lane.events
    );
    assert!(f.waste_risks.is_empty(), "{:?}", f.waste_risks);
}

#[test]
fn antigravity_grant_events_follow_each_swimlanes_lane() {
    let ag = SubscriptionProvider::Antigravity;
    let mut q = AccountQuota::new("g1", ag, now());
    for fam in ["gemini", "claude_gpt"] {
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, fam),
            60.0,
            Some(now() + Duration::hours(120)),
        ));
    }
    let mut g = grant("g", "g1");
    g.provider = ag;
    g.clears = vec![GrantClears::SevenDay];
    g.expires_at = Some(now() + Duration::hours(30));
    let mut i = input(vec![account("g1", ag, "")], vec![q], vec![g], vec![]);
    i.policy.per_grant.insert("g".into(), ConsumeMode::Hold);
    i.horizon_hours = Some(48);
    let f = detailed(&i);
    assert_eq!(f.swimlanes.len(), 2, "{:?}", f.swimlanes);
    for s in &f.swimlanes {
        let grant_events: Vec<_> = s
            .events
            .iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    ForecastEventKind::GrantExpire | ForecastEventKind::GrantRedeem
                )
            })
            .collect();
        assert!(!grant_events.is_empty(), "{s:?}");
        for e in grant_events {
            assert_eq!(e.group, s.group, "{e:?} in the {:?} swimlane", s.group);
        }
    }
}

#[test]
fn antigravity_auto_redeem_inside_the_horizon_follows_each_swimlanes_lane() {
    // Both lanes' weeks are spent for 96h under busy demand, so Auto redeems
    // the grant inside the horizon: each lane's swimlane lists the
    // redemption once, tagged with its own lane.
    let ag = SubscriptionProvider::Antigravity;
    let mut q = AccountQuota::new("g1", ag, now());
    for fam in ["gemini", "claude_gpt"] {
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, fam),
            100.0,
            Some(now() + Duration::hours(96)),
        ));
    }
    let mut g = grant("g", "g1");
    g.provider = ag;
    g.clears = vec![GrantClears::SevenDay];
    let mut usage = flat_usage("acct:g1", "gemini-3-flash", 5.0);
    usage.extend(flat_usage("acct:g1", "claude-opus-5-5", 5.0));
    let mut i = input(vec![account("g1", ag, "")], vec![q], vec![g], usage);
    i.policy.per_grant.insert("g".into(), ConsumeMode::Auto);
    i.horizon_hours = Some(48);
    let f = detailed(&i);
    assert_eq!(f.swimlanes.len(), 2, "{:?}", f.swimlanes);
    for s in &f.swimlanes {
        let redeems: Vec<_> = s
            .events
            .iter()
            .filter(|e| e.kind == ForecastEventKind::GrantRedeem)
            .collect();
        assert_eq!(redeems.len(), 1, "{s:?}");
        let e = redeems[0];
        assert!(e.at < now() + Duration::hours(48), "{e:?}");
        assert_eq!(e.group, s.group, "{e:?} in the {:?} swimlane", s.group);
        assert!(
            s.events
                .iter()
                .all(|e| e.kind != ForecastEventKind::GrantExpire),
            "{s:?}"
        );
    }
}

#[test]
fn antigravity_waste_risk_reads_the_account_share() {
    let ag = SubscriptionProvider::Antigravity;
    let mut q = AccountQuota::new("g1", ag, now());
    // About 8% of gemini's week expires at its reset: 4% of the account.
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
        92.0,
        Some(now() + Duration::hours(1)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilySevenDay, "claude_gpt"),
        10.0,
        Some(now() + Duration::hours(100)),
    ));
    let mut i = input(vec![account("g1", ag, "")], vec![q], vec![], vec![]);
    i.horizon_hours = Some(24);
    let f = detailed(&i);
    let ev = f.swimlanes[0]
        .events
        .iter()
        .find(|e| e.kind == ForecastEventKind::Reset7d)
        .expect("gemini weekly reset");
    // Antigravity (Gemini) is its own provider: the 8% expiring is 8% of
    // that lane's week, never halved over the idle Claude + GPT lane.
    assert_eq!(f.swimlanes[0].group.as_deref(), Some("gemini"));
    // (A little of it is still used in the hour before the reset.)
    assert!((7.0..=8.0).contains(&ev.wasted_pct), "{ev:?}");
    assert!(ev.wasted_pct > pill_router_planner::forecast::WASTE_RISK_PCT);
    assert_eq!(f.waste_risks.len(), 1, "{:?}", f.waste_risks);
    assert_eq!(f.waste_risks[0].group.as_deref(), Some("gemini"));
    assert_eq!(f.waste_risks[0].predicted_unused_pct, ev.wasted_pct);
}

#[test]
fn week_bound_five_hour_refill_unlocks_nothing() {
    // 60% of the 5h left but only 20% of the week: the 5h refill at +1h
    // leaves usable at the week's 20%, before and after.
    let mut i = input(
        vec![account("a", CC, "pro")],
        vec![quota("a", CC, (40.0, 1), (80.0, 100))],
        vec![],
        vec![],
    );
    i.horizon_hours = Some(24);
    let f = detailed(&i);
    assert!(reset_unlocks(&f, "a").is_empty(), "{:?}", f.unlocks);
    assert!(
        f.swimlanes[0]
            .events
            .iter()
            .all(|e| e.kind != ForecastEventKind::Reset5h),
        "{:?}",
        f.swimlanes[0].events
    );
}

#[test]
fn week_bound_accounts_in_a_busy_fleet_list_no_phantom_refills() {
    let accounts: Vec<AccountConfig> = (0..40)
        .map(|k| {
            account(
                &format!("a{k:02}"),
                CC,
                if k % 5 == 0 { "max_5x" } else { "pro" },
            )
        })
        .collect();
    let quotas: Vec<AccountQuota> = (0..40)
        .map(|k| {
            quota(
                &format!("a{k:02}"),
                CC,
                ((k * 7 % 100) as f64, 1 + k as i64 % 5),
                ((k * 13 % 90) as f64, 6 + 4 * k as i64),
            )
        })
        .collect();
    let mut i = input(
        accounts,
        quotas,
        vec![],
        flat_usage("acct:a00", "claude-sonnet-4-5", 40.0),
    );
    i.horizon_hours = Some(336);
    let f = detailed(&i);
    // a15/a20/a30: 5h left 95/60/90, week left 85/20/70, 5h resets at +1h.
    for id in ["a15", "a20", "a30"] {
        let early: Vec<_> = reset_unlocks(&f, id)
            .into_iter()
            .filter(|u| u.kind == ForecastEventKind::Reset5h && u.at == now() + Duration::hours(1))
            .collect();
        assert!(early.is_empty(), "{id}: {early:?}");
    }
}

#[test]
fn flagged_family_refill_matches_capacity_next_unlock() {
    let ag = SubscriptionProvider::Antigravity;
    let mut q = AccountQuota::new("ag", ag, now());
    let mut flagged = QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilyFiveHour, "claude_gpt"),
        100.0,
        Some(now() + Duration::hours(1)),
    );
    flagged.eligible = false;
    flagged.ineligible_reason = Some("PLAN_BLOCKED".into());
    q.upsert_bucket(flagged);
    for (kind, fam, used, h) in [
        (BucketKind::FamilySevenDay, "claude_gpt", 80.0, 120),
        (BucketKind::FamilyFiveHour, "gemini", 100.0, 3),
        (BucketKind::FamilySevenDay, "gemini", 60.0, 120),
    ] {
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(kind, fam),
            used,
            Some(now() + Duration::hours(h)),
        ));
    }
    let mut i = input(vec![account("ag", ag, "")], vec![q], vec![], vec![]);
    i.horizon_hours = Some(24);
    let f = detailed(&i);
    let cap = compute_capacity(
        &i,
        &Calibration::default(),
        &[],
        &Default::default(),
        &Default::default(),
    );
    // The Gemini lane: its 5h refill brings back its 40% weekly room.
    let next = cap.provider(ag).unwrap().next_unlock.clone().unwrap();
    assert_eq!(next.at, now() + Duration::hours(3));
    assert_eq!(next.adds_account_pct, 40.0);
    // The flagged family's refill at +1h makes nothing usable.
    assert!(
        f.unlocks.iter().all(|u| u.at != now() + Duration::hours(1)),
        "{:?}",
        f.unlocks
    );
    let u = &f.unlocks[0];
    assert_eq!(u.account_id, "ag");
    assert_eq!(u.kind, ForecastEventKind::Reset5h);
    assert_eq!(u.group.as_deref(), Some("gemini"));
    assert_eq!(u.at, next.at);
    assert_eq!(u.adds_account_pct, next.adds_account_pct);
    assert_eq!(u.adds_pool_pct, next.adds_pool_pct);
}

#[test]
fn scoped_weekly_refill_on_a_spent_general_week_unlocks_nothing() {
    let mut q = quota("a", CC, (0.0, 2), (100.0, 100));
    // A non-independent allowance: it also draws on the general week.
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "seven_day_opus"),
        60.0,
        Some(now() + Duration::hours(10)),
    ));
    let mut i = input(vec![account("a", CC, "pro")], vec![q], vec![], vec![]);
    i.horizon_hours = Some(24);
    let f = build_detailed_forecast(
        &i,
        &[],
        &ForecastOptions {
            group: Some("seven_day_opus".into()),
            ..Default::default()
        },
    );
    assert_eq!(f.swimlanes.len(), 1);
    let ev = f.swimlanes[0]
        .events
        .iter()
        .find(|e| e.kind == ForecastEventKind::Reset7d)
        .expect("scoped weekly reset");
    assert_eq!(ev.at, now() + Duration::hours(10));
    assert_eq!(ev.adds_pct, 0.0, "{ev:?}");
    assert!(reset_unlocks(&f, "a").is_empty(), "{:?}", f.unlocks);
}

#[test]
fn same_hour_week_bound_refill_pair_lists_only_the_weekly_gain() {
    // 5h 40% used and week 90% used, both refilling at +2h: before the
    // roll the week held usable at 10% or less, so the 5h refill frees
    // nothing and the weekly refill carries the whole gain: the 90% read
    // plus the unmetered demand inferred from it until the roll.
    let mut i = input(
        vec![account("a", CC, "pro")],
        vec![quota("a", CC, (40.0, 2), (90.0, 2))],
        vec![],
        vec![],
    );
    i.horizon_hours = Some(24);
    let f = detailed(&i);
    let at = now() + Duration::hours(2);
    let pair: Vec<_> = reset_unlocks(&f, "a")
        .into_iter()
        .filter(|u| u.at == at)
        .collect();
    assert_eq!(pair.len(), 1, "{pair:?}");
    assert_eq!(pair[0].kind, ForecastEventKind::Reset7d);
    let gain = pair[0].adds_account_pct;
    let restored = 100.0 - pair[0].wasted_pct;
    assert!(
        (90.0..=100.0).contains(&gain) && (gain - restored).abs() <= 0.11,
        "{pair:?}"
    );
    assert!(
        f.swimlanes[0]
            .events
            .iter()
            .all(|e| e.kind != ForecastEventKind::Reset5h || e.at != at),
        "{:?}",
        f.swimlanes[0].events
    );
}

#[test]
fn same_hour_refill_pairs_never_top_the_whole_account() {
    let accounts: Vec<AccountConfig> = (0..40)
        .map(|k| {
            account(
                &format!("a{k:02}"),
                CC,
                if k % 5 == 0 { "max_5x" } else { "pro" },
            )
        })
        .collect();
    let quotas: Vec<AccountQuota> = (0..40)
        .map(|k| {
            quota(
                &format!("a{k:02}"),
                CC,
                ((k * 7 % 100) as f64, 1 + k as i64 % 5),
                ((k * 13 % 90) as f64, 6 + 4 * k as i64),
            )
        })
        .collect();
    let mut i = input(
        accounts,
        quotas,
        vec![],
        flat_usage("acct:a00", "claude-sonnet-4-5", 40.0),
    );
    i.horizon_hours = Some(336);
    let f = detailed(&i);
    // a00's 5h (+1h, +6h, ...) and week (+6h) refill in the same hour.
    let a00: f64 = reset_unlocks(&f, "a00")
        .iter()
        .filter(|u| u.at == now() + Duration::hours(6))
        .map(|u| u.adds_account_pct)
        .sum();
    assert!(a00 <= 100.0, "a00 +6h adds {a00}");
    let mut per_hour: std::collections::BTreeMap<(String, DateTime<Utc>), f64> = Default::default();
    for u in f.unlocks.iter().filter(|u| {
        matches!(
            u.kind,
            ForecastEventKind::Reset5h | ForecastEventKind::Reset7d
        )
    }) {
        *per_hour.entry((u.account_id.clone(), u.at)).or_default() += u.adds_account_pct;
    }
    for ((id, at), sum) in per_hour {
        assert!(sum <= 100.0, "{id} at {at}: {sum}");
    }
}

#[test]
fn fable_give_back_redemption_adds_its_weekly_share_once() {
    // Claude Max at `seven_day = 100%` with its Fable lane (half the weekly
    // allowance) at 98%: the Fable reset restores 49% of the weekly limit,
    // not 98%, and busy demand uses all of it before the natural reset.
    let mut q = quota("a", CC, (0.0, 3), (100.0, 120));
    let mut fable = QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
        98.0,
        Some(now() + Duration::hours(120)),
    );
    fable.allowance_of_weekly = Some(0.5);
    q.upsert_bucket(fable);
    let mut g = grant("g", "a");
    g.scope = GrantScope::Scoped("fable".into());
    g.clears = vec![GrantClears::FiveHour, GrantClears::ScopedWeekly];
    g.gives_back_weekly = true;
    let mut usage = flat_usage("acct:a", "claude-opus-5-5", 10.0);
    usage.extend(flat_usage("acct:a", "claude-fable-5-2", 5.0));
    let i = input(vec![account("a", CC, "max_20x")], vec![q], vec![g], usage);
    let f = detailed(&i);
    let redeem = f.swimlanes[0]
        .events
        .iter()
        .find(|e| e.kind == ForecastEventKind::GrantRedeem)
        .expect("grant redemption event");
    assert_eq!(redeem.at, now());
    assert!((redeem.adds_pct - 49.0).abs() < 0.11, "{redeem:?}");
    assert!(redeem.wasted_pct < 0.11, "{redeem:?}");
}

#[test]
fn transient_locks_reach_the_capacity_snapshot_but_never_the_hourly_simulation() {
    use std::collections::BTreeMap;
    // A healthy Claude account with a Fable allowance.
    let mut q = quota("a", CC, (0.0, 3), (10.0, 100));
    let mut fable = QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
        10.0,
        Some(now() + Duration::hours(100)),
    );
    fable.allowance_of_weekly = Some(0.5);
    q.upsert_bucket(fable);
    let mut i = input(
        vec![account("a", CC, "max_20x")],
        vec![q],
        vec![],
        flat_usage("acct:a", "claude-opus-5-5", 1.0),
    );
    i.horizon_hours = Some(24);
    let ready = |f: &DetailedForecast| {
        let groups: Vec<_> = f.model_groups.iter().filter(|g| g.provider == CC).collect();
        assert_eq!(groups.len(), 1, "{:?}", f.model_groups);
        groups[0].ready_accounts
    };
    let locked_hours = |f: &DetailedForecast| -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
        f.swimlanes
            .iter()
            .find(|s| s.account_id == "a")
            .unwrap()
            .segments
            .iter()
            .filter(|s| s.state == LaneState::Locked)
            .map(|s| (s.start_t, s.end_t))
            .collect()
    };
    let free = build_detailed_forecast(&i, &[], &ForecastOptions::default());
    assert_eq!(ready(&free), 1);
    assert!(locked_hours(&free).is_empty());

    // A 30s overload lock (passed only as a real-time lock): the snapshot
    // holds the account back, the hourly simulation never does.
    let transient = ForecastOptions {
        active_locks: BTreeMap::from([("a".to_string(), now() + Duration::seconds(30))]),
        ..ForecastOptions::default()
    };
    let f = build_detailed_forecast(&i, &[], &transient);
    assert_eq!(ready(&f), 0);
    assert!(locked_hours(&f).is_empty(), "{:?}", f.swimlanes);
    assert_eq!(
        f.series[&CC][0].outcome_without,
        free.series[&CC][0].outcome_without
    );

    // A hard lock on the input reaches both.
    i.active_locks
        .insert("a".into(), now() + Duration::hours(2));
    let f = build_detailed_forecast(&i, &[], &transient);
    assert_eq!(ready(&f), 0);
    assert_eq!(
        locked_hours(&f),
        vec![(now(), now() + Duration::hours(2))],
        "{:?}",
        f.swimlanes
    );
}

// ---------------------------------------------------------------- what-if

/// One Claude account whose week is spent for the next 96h (so demand spills
/// onto paid API from hour 0), with a banked grant that clears it.
fn spent_week_input() -> PlannerInput {
    let mut i = input(
        vec![account("a", CC, "pro")],
        vec![quota("a", CC, (0.0, 3), (100.0, 96))],
        vec![grant("g", "a")],
        flat_usage("acct:a", "claude-opus-5-5", 1.0),
    );
    i.horizon_hours = Some(168);
    i
}

/// `quota` plus a half-week Fable allowance, so the account reports a model
/// group.
fn quota_with_fable(id: &str, five: (f64, i64), week: (f64, i64)) -> AccountQuota {
    let mut q = quota(id, CC, five, week);
    let mut fable = QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
        10.0,
        Some(now() + Duration::hours(100)),
    );
    fable.allowance_of_weekly = Some(0.5);
    q.upsert_bucket(fable);
    q
}

#[test]
fn an_inactive_what_if_is_the_plain_forecast_without_a_what_if_field() {
    let i = spent_week_input();
    let plain = detailed(&i);
    assert!(plain.what_if.is_none());
    let v = serde_json::to_value(&plain).unwrap();
    assert!(v.get("what_if").is_none(), "{}", v["what_if"]);
    // A multiplier of exactly 1 (or none) and no other what-if is the same
    // searched plan, byte for byte.
    for m in [None, Some(1.0)] {
        let opts = ForecastOptions {
            demand_multiplier: m,
            ..ForecastOptions::default()
        };
        assert!(!opts.what_if_active());
        assert_eq!(build_detailed_forecast(&i, &[], &opts), plain, "{m:?}");
    }
    assert_eq!(plain.runway, plan(&i).runway);
}

#[test]
fn demand_multiplier_scales_the_spill_and_reports_it_in_plain_english() {
    let i = spent_week_input();
    let live = detailed(&i);
    let quarter = build_detailed_forecast(
        &i,
        &[],
        &ForecastOptions {
            demand_multiplier: Some(0.25),
            ..ForecastOptions::default()
        },
    );
    let w = quarter.what_if.as_ref().expect("what_if");
    assert_eq!(w.demand_multiplier, 0.25);
    assert!(w.offline_accounts.is_empty());
    assert_eq!(w.preview_grant_id, None);
    // Measured against the live forecast without resets.
    assert!(
        (w.delta.paid_api_before_usd - live.paid_api.total_spill_usd_without).abs() < 0.02,
        "{w:?} vs {:?}",
        live.paid_api
    );
    assert!(
        w.delta.paid_api_after_usd < w.delta.paid_api_before_usd,
        "{w:?}"
    );
    assert!(w.delta.paid_api_delta_usd < 0.0, "{w:?}");
    assert!(
        (w.delta.paid_api_delta_usd - (w.delta.paid_api_after_usd - w.delta.paid_api_before_usd))
            .abs()
            < 0.011
    );
    assert!(w.delta.summary.contains("paid API"), "{}", w.delta.summary);
    assert!(w.delta.summary.contains("\u{2212}$"), "{}", w.delta.summary);
    // No reset is searched for or previewed: both scenarios are the same.
    assert_eq!(quarter.value, ValueBreakdown::default());
    assert_eq!(
        quarter.paid_api.total_spill_usd_without,
        quarter.paid_api.total_spill_usd_with
    );
    assert!(
        quarter
            .swimlanes
            .iter()
            .flat_map(|s| &s.events)
            .all(|e| e.kind != ForecastEventKind::GrantRedeem)
    );
    // Demand in the series is scaled.
    let d_live: f64 = live.series[&CC].iter().map(|p| p.demand_usd).sum();
    let d_quarter: f64 = quarter.series[&CC].iter().map(|p| p.demand_usd).sum();
    assert!(
        (d_quarter - d_live * 0.25).abs() < 0.5,
        "{d_live} {d_quarter}"
    );

    // Out-of-range or non-finite multipliers are clamped (or ignored) by the
    // planner; the surfaces refuse them before.
    let clamped = ForecastOptions {
        demand_multiplier: Some(100.0),
        ..ForecastOptions::default()
    };
    assert_eq!(clamped.effective_demand_multiplier(), MAX_DEMAND_MULTIPLIER);
    let nan = ForecastOptions {
        demand_multiplier: Some(f64::NAN),
        ..ForecastOptions::default()
    };
    assert_eq!(nan.effective_demand_multiplier(), 1.0);
    assert_eq!(
        ForecastOptions {
            demand_multiplier: Some(0.0),
            ..ForecastOptions::default()
        }
        .effective_demand_multiplier(),
        MIN_DEMAND_MULTIPLIER
    );
}

#[test]
fn subscription_only_providers_never_show_paid_api_in_a_what_if() {
    let mut i = spent_week_input();
    i.api_fallback_available = false;
    let f = build_detailed_forecast(
        &i,
        &[],
        &ForecastOptions {
            demand_multiplier: Some(2.0),
            ..ForecastOptions::default()
        },
    );
    let d = &f.what_if.as_ref().unwrap().delta;
    assert_eq!(d.paid_api_before_usd, 0.0);
    assert_eq!(d.paid_api_after_usd, 0.0);
    assert_eq!(d.paid_api_delta_usd, 0.0);
    assert!(!d.summary.contains("paid API"), "{}", d.summary);
    assert!(d.summary.contains("runway"), "{}", d.summary);
}

#[test]
fn an_offline_account_serves_nothing_in_the_what_if_only() {
    let mut i = input(
        vec![account("a", CC, "pro"), account("b", CC, "pro")],
        vec![
            quota_with_fable("a", (0.0, 3), (10.0, 100)),
            quota_with_fable("b", (0.0, 3), (10.0, 100)),
        ],
        vec![],
        flat_usage("acct:a", "claude-opus-5-5", 1.0),
    );
    i.horizon_hours = Some(48);
    let live = detailed(&i);
    let ready = |f: &DetailedForecast| -> usize {
        f.model_groups
            .iter()
            .filter(|g| g.provider == CC)
            .map(|g| g.ready_accounts)
            .sum()
    };
    let opts = ForecastOptions {
        offline_accounts: ["b".to_string()].into_iter().collect(),
        ..ForecastOptions::default()
    };
    assert!(opts.what_if_active());
    let f = build_detailed_forecast(&i, &[], &opts);
    let w = f.what_if.as_ref().unwrap();
    assert_eq!(w.offline_accounts, vec!["b".to_string()]);
    assert_eq!(w.demand_multiplier, 1.0);
    let b = f.swimlanes.iter().find(|s| s.account_id == "b").unwrap();
    assert!(
        b.segments.iter().all(|s| s.state == LaneState::Inactive),
        "{b:?}"
    );
    assert!(
        ready(&f) < ready(&live),
        "{} vs {}",
        ready(&f),
        ready(&live)
    );
    // The live forecast (and input) are untouched.
    let again = detailed(&i);
    assert_eq!(again, live);
    let b_live = live.swimlanes.iter().find(|s| s.account_id == "b").unwrap();
    assert!(b_live.segments.iter().any(|s| s.state == LaneState::Ready));
}

#[test]
fn previewing_a_grant_redeems_it_now_in_a_single_pass() {
    let i = spent_week_input();
    let f = build_detailed_forecast(
        &i,
        &[],
        &ForecastOptions {
            preview_grant_id: Some("g".into()),
            ..ForecastOptions::default()
        },
    );
    let w = f.what_if.as_ref().unwrap();
    assert_eq!(w.preview_grant_id.as_deref(), Some("g"));
    // Against the same world without the grant: it saves paid API.
    assert!(w.delta.paid_api_delta_usd < 0.0, "{w:?}");
    assert!(
        (w.delta.paid_api_before_usd - f.paid_api.total_spill_usd_without).abs() < 0.011,
        "{w:?} {:?}",
        f.paid_api
    );
    assert!(
        (w.delta.paid_api_after_usd - f.paid_api.total_spill_usd_with).abs() < 0.011,
        "{w:?} {:?}",
        f.paid_api
    );
    let redeem = f.swimlanes[0]
        .events
        .iter()
        .find(|e| e.kind == ForecastEventKind::GrantRedeem)
        .expect("previewed redemption");
    assert_eq!(redeem.at, now());
    assert!(f.value.avoided_api_fallback_usd > 0.0, "{:?}", f.value);
    // Runway with resets reads the previewed grant.
    let r = f.runway.iter().find(|r| r.provider == CC).unwrap();
    assert!(r.api_usd_saved > 0.0, "{r:?}");
}

#[test]
fn reset_preview_is_scoped_to_the_grants_provider() {
    let cx = SubscriptionProvider::Codex;
    let mut i = spent_week_input();
    i.accounts.push(account("x", cx, "plus"));
    i.quotas.push(quota("x", cx, (0.0, 3), (100.0, 96)));
    i.usage.extend(flat_usage("acct:x", "gpt-5", 1.0));
    let p = preview_reset_grant(&i, "g").expect("preview");
    assert!(p.dry_run);
    assert_eq!(p.grant_id, "g");
    assert_eq!(p.account_id, "a");
    assert_eq!(p.provider, CC);
    assert!(p.redeemable_now, "{p:?}");
    assert!(!p.on_hold);
    assert!(p.recovered_usd > 0.0, "{p:?}");
    assert!(p.paid_api_delta_usd < 0.0, "{p:?}");
    assert!(p.summary.starts_with("Using it now: "), "{}", p.summary);
    // Codex spill is not counted: only Claude Code's own.
    let f = detailed(&i);
    let cc_spill: f64 = f.series[&CC].iter().map(|h| h.api_spill_usd_without).sum();
    assert!(
        (p.paid_api_before_usd - cc_spill).abs() < 0.05,
        "{} vs {cc_spill}",
        p.paid_api_before_usd
    );
    assert!(preview_reset_grant(&i, "nope").is_none());
    let v = serde_json::to_value(&p).unwrap();
    for k in [
        "dry_run",
        "grant_id",
        "account_id",
        "provider",
        "label",
        "redeemable_now",
        "on_hold",
        "runway_before_hours",
        "runway_after_hours",
        "hours_gained",
        "paid_api_before_usd",
        "paid_api_after_usd",
        "paid_api_delta_usd",
        "recovered_usd",
        "weekly_giveback_usd",
        "forfeited_refill_usd",
        "summary",
    ] {
        assert!(v.get(k).is_some(), "missing {k}");
    }
}

#[test]
fn reset_preview_explains_why_a_grant_would_not_redeem() {
    use pill_router_core::grants::ConsumeMode;
    use pill_router_core::routing::RoutingPriority;
    // Held by policy: still previewed, flagged on hold.
    let mut i = spent_week_input();
    i.policy.per_grant.insert("g".into(), ConsumeMode::Hold);
    let p = preview_reset_grant(&i, "g").unwrap();
    assert!(p.on_hold);
    assert!(p.redeemable_now);
    assert!(p.summary.contains("on hold"), "{}", p.summary);

    // Resting account: a manual spend still redeems the reset, so the
    // preview says it would; nothing draws on the account, so the forecast
    // does not move.
    let mut i = spent_week_input();
    i.routing_priorities
        .insert("a".into(), RoutingPriority::Rest);
    let p = preview_reset_grant(&i, "g").unwrap();
    assert!(p.redeemable_now);
    assert!(p.recovered_usd > 0.0, "{p:?}");
    assert_eq!(p.paid_api_delta_usd, 0.0);
    assert_eq!(p.hours_gained, 0.0);
    assert_eq!(
        p.summary,
        "This account is set to rest: using this reset refills it, but nothing draws on it until it is back in rotation."
    );
    // The same recovery as on the account in rotation.
    let active = preview_reset_grant(&spent_week_input(), "g").unwrap();
    assert_eq!(p.recovered_usd, active.recovered_usd);

    // Resting and turned off: the turned-off wording, never "set to rest".
    let mut i = spent_week_input();
    i.routing_priorities
        .insert("a".into(), RoutingPriority::Rest);
    i.accounts[0].enabled = false;
    let p = preview_reset_grant(&i, "g").unwrap();
    assert!(p.redeemable_now);
    assert_eq!(p.hours_gained, 0.0);
    assert!(
        p.summary.starts_with(
            "This account is turned off or needs sign-in: using this reset refills it"
        ),
        "{}",
        p.summary
    );

    // Resting, but the reset needs the account at its limit and it is not:
    // the limit rule still applies.
    let mut i = spent_week_input();
    i.routing_priorities
        .insert("a".into(), RoutingPriority::Rest);
    i.quotas = vec![quota("a", CC, (10.0, 3), (20.0, 96))];
    i.grants[0].requires_limit = true;
    let p = preview_reset_grant(&i, "g").unwrap();
    assert!(!p.redeemable_now);
    assert_eq!(p.recovered_usd, 0.0);
    assert!(p.summary.contains("reaches its limit"), "{}", p.summary);

    // Resting and at its limit (on hold too): it would redeem.
    let mut i = spent_week_input();
    i.routing_priorities
        .insert("a".into(), RoutingPriority::Rest);
    i.grants[0].requires_limit = true;
    i.policy.per_grant.insert("g".into(), ConsumeMode::Hold);
    let p = preview_reset_grant(&i, "g").unwrap();
    assert!(p.redeemable_now && p.on_hold, "{p:?}");
    assert!(p.summary.contains("set to rest"), "{}", p.summary);
    assert!(p.summary.contains("on hold"), "{}", p.summary);

    // Needs the account at its limit, and it is not.
    let mut i = spent_week_input();
    i.quotas = vec![quota("a", CC, (10.0, 3), (20.0, 96))];
    i.grants[0].requires_limit = true;
    let p = preview_reset_grant(&i, "g").unwrap();
    assert!(!p.redeemable_now);
    assert!(p.summary.contains("reaches its limit"), "{}", p.summary);

    // Paused by the provider.
    let mut i = spent_week_input();
    i.grants[0].paused = true;
    let p = preview_reset_grant(&i, "g").unwrap();
    assert!(!p.redeemable_now);
    assert!(
        p.summary.contains("cannot be used right now"),
        "{}",
        p.summary
    );

    for s in [&p.summary] {
        for jargon in ["ACP", "SSE", "SQLite", "TOML", "PKCE", "LOCKED:", "acct:"] {
            assert!(!s.contains(jargon), "{jargon} in {s}");
        }
    }
}

#[test]
fn resting_accounts_serve_nothing_and_their_grants_wait() {
    use pill_router_core::routing::RoutingPriority;
    let mut i = input(
        vec![account("a", CC, "pro"), account("b", CC, "pro")],
        vec![
            quota_with_fable("a", (0.0, 3), (10.0, 100)),
            quota_with_fable("b", (0.0, 3), (10.0, 100)),
        ],
        vec![grant("g", "a")],
        flat_usage("acct:a", "claude-opus-5-5", 1.0),
    );
    i.horizon_hours = Some(48);
    i.routing_priorities
        .insert("a".into(), RoutingPriority::Rest);
    let p = plan(&i);
    let rec = p
        .recommendations
        .iter()
        .find(|r| r.grant_id == "g")
        .unwrap();
    assert_eq!(rec.action, RecommendationAction::Wait);
    assert_eq!(
        rec.reason,
        "This account is set to rest, so this grant waits."
    );
    assert!(p.routing_hints.iter().all(|h| h.account_id != "a"));
    let f = detailed(&i);
    let a = f.swimlanes.iter().find(|s| s.account_id == "a").unwrap();
    assert!(a.segments.iter().all(|s| s.state == LaneState::Inactive));
    let groups: Vec<_> = f.model_groups.iter().filter(|g| g.provider == CC).collect();
    assert_eq!(groups.iter().map(|g| g.ready_accounts).sum::<usize>(), 1);

    // A disabled resting account keeps the disabled reason.
    i.accounts[0].enabled = false;
    let rec = plan(&i)
        .recommendations
        .into_iter()
        .find(|r| r.grant_id == "g")
        .unwrap();
    assert_eq!(
        rec.reason,
        "The account is disabled or needs sign-in, so this grant waits."
    );
}

#[test]
fn a_what_if_counts_a_dry_hour_once_across_providers() {
    const CX: SubscriptionProvider = SubscriptionProvider::Codex;
    // A Claude and a Codex account with room to spare: no dry hour live.
    let mut usage = flat_usage("acct:a", "claude-opus-5-5", 0.2);
    usage.extend(flat_usage("acct:c", "gpt-6-astra", 0.2));
    let mut i = input(
        vec![account("a", CC, "pro"), account("c", CX, "pro")],
        vec![
            quota("a", CC, (0.0, 3), (10.0, 100)),
            quota("c", CX, (0.0, 3), (10.0, 100)),
        ],
        vec![],
        usage,
    );
    i.horizon_hours = Some(48);
    i.api_fallback_available = false;
    // Both offline: each provider is dry in the same hours.
    let what_if = |provider: Option<SubscriptionProvider>| {
        let opts = ForecastOptions {
            offline_accounts: ["a".to_string(), "c".to_string()].into_iter().collect(),
            provider,
            ..ForecastOptions::default()
        };
        build_detailed_forecast(&i, &[], &opts)
            .what_if
            .expect("what_if")
            .delta
    };
    let cc = what_if(Some(CC));
    let cx = what_if(Some(CX));
    assert!(cc.hours_gained < 0.0, "{cc:?}");
    assert!(cx.hours_gained < 0.0, "{cx:?}");
    let all = what_if(None);
    // Never more dry hours than the horizon has, so never the sum of both
    // providers' losses: an hour both are dry counts once.
    assert!(all.hours_gained >= -48.0, "{all:?}");
    assert!(
        all.hours_gained > cc.hours_gained + cx.hours_gained,
        "{all:?} vs {cc:?} + {cx:?}"
    );
    assert_eq!(all.hours_gained, cc.hours_gained.min(cx.hours_gained));
    assert_eq!(all.runway_after_hours, Some(0.0));
}

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;

/// Two Antigravity accounts: idle, full `claude_gpt`; `gemini` carries all
/// the work with its 5h window full (back in 2h / 3h) and 60% of its week left.
fn gemini_outage_input() -> PlannerInput {
    let mut accounts = Vec::new();
    let mut quotas = Vec::new();
    for (id, back) in [("g1", 2), ("g2", 3)] {
        let mut q = AccountQuota::new(id, AG, now());
        for (fam, five, week) in [("claude_gpt", 0.0, 0.0), ("gemini", 100.0, 40.0)] {
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, fam),
                five,
                Some(now() + Duration::hours(if fam == "gemini" { back } else { 4 })),
            ));
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilySevenDay, fam),
                week,
                Some(now() + Duration::hours(100)),
            ));
        }
        accounts.push(account(id, AG, "g1-ultra-tier"));
        quotas.push(q);
    }
    let mut usage = flat_usage("acct:g1", "gemini-4-neon", 2.0);
    usage.extend(flat_usage("acct:g2", "gemini-4-neon", 2.0));
    let mut i = input(accounts, quotas, vec![], usage);
    i.horizon_hours = Some(48);
    i
}

#[test]
fn a_gemini_outage_reads_as_nothing_usable_on_the_forecast_and_the_overview() {
    let i = gemini_outage_input();
    let f = build_detailed_forecast(
        &i,
        &[],
        &ForecastOptions {
            provider: Some(AG),
            ..Default::default()
        },
    );
    let pts = &f.series[&AG];
    // All demand is on gemini: claude_gpt's idle room is not usable now.
    assert_eq!(pts[0].usable_pct_without, 0.0, "{:?}", pts[0]);
    assert_eq!(pts[0].ready_count_without, 0);
    assert_eq!(pts[0].waiting_5h_count_without, 2);
    assert_eq!(pts[0].without_resets, 60.0);
    for p in pts {
        assert!(p.usable_pct_without <= p.without_resets, "{p:?}");
        assert!(p.usable_pct_with <= p.with_resets, "{p:?}");
    }

    // The overview's snapshot, from the same planner run, reads hour 0.
    let (world, calibration) = build_world(&i);
    // Flagship Gemini demand (`gemini_argon`) draws on the `gemini` window
    // these accounts report: the snapshot folds it there, as the forecast does.
    let shares = world.demand.family_shares();
    assert!((shares[&AG]["gemini_argon"] - 1.0).abs() < 1e-12);
    let snap = compute_capacity_with_demand(
        &i,
        &calibration,
        &f.runway,
        &Default::default(),
        &Default::default(),
        &Default::default(),
        &shares,
    );
    let cap = snap.provider(AG).unwrap();
    assert_eq!(cap.usable_now_pct, pts[0].usable_pct_without);
    assert_eq!(cap.week_left_pct, pts[0].without_resets);
    assert_eq!(cap.active_group.as_deref(), Some("gemini"));
    let unlock = cap.next_unlock.as_ref().unwrap();
    assert_eq!(unlock.account_id, "g1");
    assert_eq!(unlock.at, now() + Duration::hours(2));
}

#[test]
fn a_group_filter_reads_that_groups_demand_and_runway_alone() {
    let i = gemini_outage_input();
    let wide = build_detailed_forecast(
        &i,
        &[],
        &ForecastOptions {
            provider: Some(AG),
            ..Default::default()
        },
    );
    let rw = &wide.runway[0];
    assert!(rw.has_demand);
    assert_eq!(rw.runs_dry_at, Some(now()), "{rw:?}");

    let group = |g: &str| {
        build_detailed_forecast(
            &i,
            &[],
            &ForecastOptions {
                provider: Some(AG),
                group: Some(g.into()),
                ..Default::default()
            },
        )
    };
    // claude_gpt is full and carries no demand: it never runs dry.
    let claude = group("claude_gpt");
    let rw = &claude.runway[0];
    assert!(!rw.has_demand, "{rw:?}");
    assert_eq!(rw.runs_dry_at, None);
    assert_eq!(rw.runway_label(false), None);
    let pts = &claude.series[&AG];
    assert!(
        pts.iter()
            .all(|p| p.demand_usd == 0.0 && p.unmet_usd_without == 0.0)
    );
    assert!(pts.iter().all(|p| p.outcome_without == HourOutcome::Idle));
    assert_eq!(pts[0].usable_pct_without, 100.0);
    assert_eq!(pts[0].without_resets, 100.0);

    // gemini carries it all: its runway is the provider's.
    let gemini = group("gemini");
    assert_eq!(gemini.runway[0].runs_dry_at, Some(now()));
    assert_eq!(gemini.runway[0].days_runway, wide.runway[0].days_runway);
    let (g, w) = (&gemini.series[&AG], &wide.series[&AG]);
    for (a, b) in g.iter().zip(w) {
        assert!((a.demand_usd - b.demand_usd).abs() < 0.02, "{a:?} vs {b:?}");
    }
    assert!(g[0].demand_usd > 0.0);
    // Paid-API spill stays provider-wide.
    assert_eq!(
        claude.paid_api.total_spill_usd_without,
        wide.paid_api.total_spill_usd_without
    );
}

/// The overview's snapshot for `i`, from the same planner run's demand.
fn overview_cap(i: &PlannerInput, runway: &[RunwaySummary]) -> ProviderCapacity {
    let (world, calibration) = build_world(i);
    compute_capacity_with_demand(
        i,
        &calibration,
        runway,
        &Default::default(),
        &Default::default(),
        &Default::default(),
        &world.demand.family_shares(),
    )
    .provider(AG)
    .unwrap()
    .clone()
}

fn ag_only(i: &PlannerInput, group: Option<&str>) -> DetailedForecast {
    build_detailed_forecast(
        i,
        &[],
        &ForecastOptions {
            provider: Some(AG),
            group: group.map(str::to_string),
            ..Default::default()
        },
    )
}

#[test]
fn a_never_polled_turned_off_account_keeps_the_gemini_fold() {
    let mut i = gemini_outage_input();
    // Added but never polled and turned off: the simulator gives it default
    // families (gemini_argon among them), which must not switch the fold off.
    let mut off = account("g3", AG, "g1-ultra-tier");
    off.enabled = false;
    i.accounts.push(off);
    let f = ag_only(&i, None);
    let p0 = &f.series[&AG][0];
    assert_eq!(p0.usable_pct_without, 0.0, "{p0:?}");
    assert_eq!(p0.ready_count_without, 0);
    assert_eq!(p0.without_resets, 60.0);
    let cap = overview_cap(&i, &f.runway);
    assert_eq!(cap.usable_now_pct, p0.usable_pct_without);
    assert_eq!(cap.week_left_pct, p0.without_resets);
    assert_eq!(cap.counts.ready, p0.ready_count_without);
    assert_eq!(cap.active_group.as_deref(), Some("gemini"));
    // `?group=gemini` keeps the flagship demand it serves.
    let g = ag_only(&i, Some("gemini"));
    assert!(g.series[&AG][0].demand_usd > 0.0);
    assert!(g.runway[0].has_demand);
    assert_eq!(g.runway[0].runs_dry_at, Some(now()));
}

#[test]
fn a_mixed_fleet_reads_each_accounts_own_flagship_window() {
    // m reports its own flagship window (5h full, half its week left); n
    // reports only gemini (30% of its week left), which serves the same demand.
    let fam = |q: &mut AccountQuota, f: &str, five: f64, week: f64| {
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, f),
            five,
            Some(now() + Duration::hours(2)),
        ));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, f),
            week,
            Some(now() + Duration::hours(100)),
        ));
    };
    let mut m = AccountQuota::new("m", AG, now());
    fam(&mut m, "claude_gpt", 0.0, 0.0);
    fam(&mut m, "gemini", 0.0, 0.0);
    fam(&mut m, "gemini_argon", 100.0, 50.0);
    let mut n = AccountQuota::new("n", AG, now());
    fam(&mut n, "claude_gpt", 0.0, 0.0);
    fam(&mut n, "gemini", 0.0, 70.0);
    // Enough recorded flagship use to explain both windows ($680 against
    // $600 and $840 of used share): no observed burn on `gemini` itself.
    let mut usage = flat_usage("acct:m", "gemini-4-neon", 10.0);
    usage.extend(flat_usage("acct:n", "gemini-4-neon", 10.0));
    let mut i = input(
        vec![account("m", AG, "ultra"), account("n", AG, "ultra")],
        vec![m, n],
        vec![],
        usage,
    );
    i.horizon_hours = Some(24);
    let f = ag_only(&i, None);
    let p0 = &f.series[&AG][0];
    let (world, _) = build_world(&i);
    assert_eq!(
        world.demand.family_shares()[&AG].keys().collect::<Vec<_>>(),
        vec!["gemini_argon"]
    );
    // m reads gemini_argon (0 usable, 50 left), n reads gemini (30 / 30).
    assert_eq!(p0.usable_pct_without, 15.0, "{p0:?}");
    assert_eq!(p0.without_resets, 40.0);
    assert_eq!(
        (p0.ready_count_without, p0.waiting_5h_count_without),
        (1, 1)
    );
    let cap = overview_cap(&i, &f.runway);
    assert_eq!(cap.usable_now_pct, 15.0);
    assert_eq!(cap.week_left_pct, 40.0);
    assert_eq!((cap.counts.ready, cap.counts.waiting_5h), (1, 1));
    // The flagship stream is served by both groups' lanes across the fleet.
    for g in ["gemini", "gemini_argon"] {
        assert!(ag_only(&i, Some(g)).series[&AG][0].demand_usd > 0.0, "{g}");
    }
    assert_eq!(
        ag_only(&i, Some("claude_gpt")).series[&AG][0].demand_usd,
        0.0
    );
}

#[test]
fn a_group_what_if_compares_that_groups_demand_alone() {
    let i = gemini_outage_input();
    let what_if = |group: Option<&str>| {
        build_detailed_forecast(
            &i,
            &[],
            &ForecastOptions {
                provider: Some(AG),
                group: group.map(str::to_string),
                demand_multiplier: Some(2.0),
                ..Default::default()
            },
        )
        .what_if
        .expect("what-if")
        .delta
    };
    // Provider-wide, gemini runs dry from the first hour.
    let wide = what_if(None);
    assert!(wide.runway_before_hours.is_some(), "{wide:?}");
    // claude_gpt carries no demand: doubling it changes nothing.
    let idle = what_if(Some("claude_gpt"));
    assert_eq!(idle.runway_before_hours, None, "{idle:?}");
    assert_eq!(idle.runway_after_hours, None);
    assert_eq!(idle.hours_gained, 0.0);
    assert_eq!(idle.paid_api_delta_usd, 0.0);
    assert!(idle.summary.starts_with("Same runway"), "{}", idle.summary);
    // gemini carries it all: its delta is the provider's.
    assert_eq!(what_if(Some("gemini")), wide);
}

#[test]
fn a_group_reads_demand_filed_under_its_codename() {
    // a names the Opus weekly limit by its codename, b by its display name;
    // the classifier files Opus demand under the first (`omelette`).
    let scoped = |id: &str, scope: &str| {
        let mut q = quota(id, CC, (0.0, 3), (10.0, 100));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::ScopedWeekly, scope),
            10.0,
            Some(now() + Duration::hours(100)),
        ));
        q
    };
    let mut usage = flat_usage("acct:a", "claude-opus-5-5", 1.0);
    usage.extend(flat_usage("acct:b", "claude-opus-5-5", 1.0));
    let mut i = input(
        vec![account("a", CC, "max_5x"), account("b", CC, "max_5x")],
        vec![scoped("a", "omelette"), scoped("b", "opus")],
        vec![],
        usage,
    );
    i.horizon_hours = Some(24);
    let (world, _) = build_world(&i);
    assert!(
        world
            .demand
            .streams
            .keys()
            .any(|k| k.scope.as_deref() == Some("omelette"))
    );
    for g in ["omelette", "opus"] {
        let f = build_detailed_forecast(
            &i,
            &[],
            &ForecastOptions {
                provider: Some(CC),
                group: Some(g.into()),
                ..Default::default()
            },
        );
        assert!(
            f.series[&CC][0].demand_usd > 0.0,
            "{g}: {:?}",
            f.series[&CC][0]
        );
        assert!(f.runway[0].has_demand, "{g}");
    }
}

/// A full Antigravity account doing Claude work, and a Google Workspace
/// account with only a fresh weekly `gemini` window (no 5h window, no
/// `claude_gpt` family at all).
fn workspace_beside_ultra_input() -> PlannerInput {
    let mut full = AccountQuota::new("full", AG, now());
    for (kind, fam, used, h) in [
        (BucketKind::FamilyFiveHour, "claude_gpt", 20.0, 3),
        (BucketKind::FamilySevenDay, "claude_gpt", 30.0, 100),
        (BucketKind::FamilyFiveHour, "gemini", 0.0, 3),
        (BucketKind::FamilySevenDay, "gemini", 0.0, 100),
    ] {
        full.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(kind, fam),
            used,
            Some(now() + Duration::hours(h)),
        ));
    }
    let mut ws = AccountQuota::new("ws", AG, now());
    ws.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
        0.0,
        Some(now() + Duration::hours(100)),
    ));
    let mut i = input(
        vec![
            account("full", AG, "g1-ultra-tier"),
            account("ws", AG, "ws-gemini-teams-premium-tier"),
        ],
        vec![full, ws],
        vec![],
        flat_usage("acct:full", "claude-opus-5-5", 1.0),
    );
    i.horizon_hours = Some(24);
    i
}

#[test]
fn claude_demand_never_reads_a_workspace_accounts_gemini_week() {
    let i = workspace_beside_ultra_input();
    let f = build_detailed_forecast(
        &i,
        &[],
        &ForecastOptions {
            provider: Some(AG),
            ..Default::default()
        },
    );
    let pts = &f.series[&AG];
    for p in pts {
        assert!(p.usable_pct_without.is_finite(), "{p:?}");
        assert!(p.without_resets.is_finite(), "{p:?}");
    }
    // Only the full account's Claude + GPT room counts.
    assert!(pts[0].usable_pct_without < 100.0, "{:?}", pts[0]);
    assert!(pts[0].without_resets < 100.0, "{:?}", pts[0]);

    // Hour 0 reads what the overview's snapshot reads.
    let (world, calibration) = build_world(&i);
    let shares = world.demand.family_shares();
    let snap = compute_capacity_with_demand(
        &i,
        &calibration,
        &f.runway,
        &Default::default(),
        &Default::default(),
        &Default::default(),
        &shares,
    );
    // Each lane's hour 0 reads what that lane's snapshot reads.
    assert_lanes_match_the_snapshot(&f, &snap);
    let third = lane_cap(&snap, "claude_gpt");
    // Only the full account's Claude + GPT room: the Workspace account is
    // not in that lane at all.
    assert_eq!(third.counts.total, 1);
    assert_eq!(third.usable_now_pct, 70.0);
}

fn lane_cap<'a>(snap: &'a PoolCapacitySnapshot, lane: &str) -> &'a ProviderCapacity {
    snap.providers
        .iter()
        .find(|p| p.provider == AG && p.group.as_deref() == Some(lane))
        .unwrap_or_else(|| panic!("no {lane} lane"))
}

fn assert_lanes_match_the_snapshot(f: &DetailedForecast, snap: &PoolCapacitySnapshot) {
    for lane in ["gemini", "claude_gpt"] {
        let cap = lane_cap(snap, lane);
        let p0 = &f.lane_series[&format!("antigravity:{lane}")][0];
        assert_eq!(cap.usable_now_pct, p0.usable_pct_without, "{lane}: {p0:?}");
        assert_eq!(cap.week_left_pct, p0.without_resets, "{lane}: {p0:?}");
    }
}

#[test]
fn mixed_demand_never_lends_a_workspace_accounts_gemini_to_claude() {
    let mut i = workspace_beside_ultra_input();
    // Even Claude + GPT and Gemini work on the full account.
    i.usage
        .extend(flat_usage("acct:full", "gemini-4-flash", 1.0));
    let f = build_detailed_forecast(
        &i,
        &[],
        &ForecastOptions {
            provider: Some(AG),
            ..Default::default()
        },
    );
    let pts = &f.series[&AG];
    let (world, calibration) = build_world(&i);
    let shares = world.demand.family_shares();
    assert!(shares[&AG].len() >= 2, "{shares:?}");
    let snap = compute_capacity_with_demand(
        &i,
        &calibration,
        &f.runway,
        &Default::default(),
        &Default::default(),
        &Default::default(),
        &shares,
    );
    assert!(pts[0].usable_pct_without < 100.0, "{:?}", pts[0]);
    // Each lane's hour 0 reads what that lane's snapshot reads, and the
    // Workspace account's Gemini week never reaches the Claude + GPT lane.
    assert_lanes_match_the_snapshot(&f, &snap);
    assert_eq!(lane_cap(&snap, "claude_gpt").usable_now_pct, 70.0);
    assert_eq!(lane_cap(&snap, "claude_gpt").counts.total, 1);
}

/// A personal Ultra with Gemini spent and Claude + GPT full, beside an
/// unmetered Google Workspace plan (only its excluded third-party marker).
fn ultra_beside_unmetered_workspace() -> PlannerInput {
    let mut ultra = AccountQuota::new("ultra", AG, now());
    for (kind, fam, used, h) in [
        (BucketKind::FamilyFiveHour, "gemini", 0.0, 2),
        (BucketKind::FamilySevenDay, "gemini", 100.0, 30),
        (BucketKind::FamilyFiveHour, "claude_gpt", 0.0, 2),
        (BucketKind::FamilySevenDay, "claude_gpt", 0.0, 100),
    ] {
        ultra.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(kind, fam),
            used,
            Some(now() + Duration::hours(h)),
        ));
    }
    let mut ws = AccountQuota::new("ws", AG, now());
    ws.upsert_bucket(pill_router_core::quota::plan_not_included_marker(
        "claude_gpt",
    ));
    let mut usage = flat_usage("acct:ultra", "gemini-4-neon", 1.0);
    usage.extend(flat_usage("acct:ultra", "claude-opus-5-5", 1.0));
    let mut i = input(
        vec![
            account("ultra", AG, "g1-ultra-tier"),
            account("ws", AG, "ws-gemini-teams-premium-tier"),
        ],
        vec![ultra, ws],
        vec![],
        usage,
    );
    i.horizon_hours = Some(48);
    i
}

#[test]
fn antigravity_lanes_get_their_own_runway_series_and_swimlanes() {
    let i = ultra_beside_unmetered_workspace();
    let f = ag_only(&i, None);
    // Two runways, one per lane; never a made-up covered Gemini week from
    // the unmetered plan.
    let lanes: Vec<Option<&str>> = f.runway.iter().map(|r| r.group.as_deref()).collect();
    assert_eq!(lanes, vec![Some("gemini"), Some("claude_gpt")]);
    let gem = &f.runway[0];
    assert!(gem.has_demand);
    assert_eq!(gem.runs_dry_at, Some(now()), "{gem:?}");
    assert!(
        gem.reason.starts_with("Antigravity (Gemini)"),
        "{}",
        gem.reason
    );
    let third = &f.runway[1];
    assert!(third.has_demand);
    assert_eq!(third.runs_dry_at, None, "{third:?}");
    assert!(third.reason.starts_with("Antigravity (Third-party models)"));

    // Lane series: Gemini reads 0% usable, third-party 100%.
    let g = &f.lane_series["antigravity:gemini"];
    let t = &f.lane_series["antigravity:claude_gpt"];
    assert_eq!(g[0].usable_pct_without, 0.0, "{:?}", g[0]);
    assert_eq!(t[0].usable_pct_without, 100.0, "{:?}", t[0]);
    assert!(g[0].demand_usd > 0.0 && t[0].demand_usd > 0.0);

    // Swimlanes: the Ultra once per lane; the Workspace plan never under
    // third-party models (and has no Gemini window to chart).
    let lanes: Vec<(&str, Option<&str>)> = f
        .swimlanes
        .iter()
        .map(|s| (s.account_id.as_str(), s.group.as_deref()))
        .collect();
    assert!(lanes.contains(&("ultra", Some("gemini"))), "{lanes:?}");
    assert!(lanes.contains(&("ultra", Some("claude_gpt"))), "{lanes:?}");
    assert!(!lanes.contains(&("ws", Some("claude_gpt"))), "{lanes:?}");

    // A lane asked for: its runway alone, no Workspace swimlane under
    // third-party models.
    let only = ag_only(&i, Some("claude_gpt"));
    assert_eq!(only.runway.len(), 1);
    assert_eq!(only.runway[0].group.as_deref(), Some("claude_gpt"));
    assert!(only.lane_series.is_empty());
    assert!(only.swimlanes.iter().all(|s| s.account_id != "ws"));

    // The overview's lanes from the same runway.
    let (world, calibration) = build_world(&i);
    let snap = compute_capacity_with_demand(
        &i,
        &calibration,
        &f.runway,
        &Default::default(),
        &Default::default(),
        &Default::default(),
        &world.demand.family_shares(),
    );
    let gem_cap = snap
        .providers
        .iter()
        .find(|p| p.group.as_deref() == Some("gemini"))
        .unwrap();
    assert_eq!(gem_cap.usable_now_pct, 0.0);
    assert_eq!(gem_cap.unmetered_accounts, 1);
    assert_eq!(gem_cap.dry_at, Some(now()));
    let third_cap = snap
        .providers
        .iter()
        .find(|p| p.group.as_deref() == Some("claude_gpt"))
        .unwrap();
    assert_eq!(third_cap.usable_now_pct, 100.0);
    assert_eq!(third_cap.counts.total, 1);
}

// ------------------------------------------------- Grok: a week or a month

const GROK: SubscriptionProvider = SubscriptionProvider::Grok;

/// The forecast of one Grok account over 30 days, in light demand, from the
/// one window it reports: `used` percent, back in `reset_h` hours.
fn grok_forecast(kind: BucketKind, used: f64, reset_h: i64) -> DetailedForecast {
    let mut q = AccountQuota::new("g", GROK, now());
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(kind),
        used,
        Some(now() + Duration::hours(reset_h)),
    ));
    let mut i = input(
        vec![account("g", GROK, "SuperGrok")],
        vec![q],
        vec![],
        flat_usage("acct:g", "grok-4.7", 0.01),
    );
    i.horizon_hours = Some(720);
    detailed(&i)
}

fn refills(f: &DetailedForecast) -> Vec<(DateTime<Utc>, bool)> {
    let refill = |k| matches!(k, ForecastEventKind::Reset5h | ForecastEventKind::Reset7d);
    assert!(
        f.swimlanes[0].events.iter().all(|e| !matches!(
            e.kind,
            ForecastEventKind::Reset5h | ForecastEventKind::Exhaust5h
        )),
        "{:?}",
        f.swimlanes[0].events
    );
    let events = f.swimlanes[0].events.iter().filter(|e| refill(e.kind));
    events.map(|e| (e.at, e.monthly)).collect()
}

#[test]
fn a_spent_grok_month_is_out_until_its_own_date() {
    let days = 17;
    let f = grok_forecast(BucketKind::SpendCap, 100.0, days * 24);
    let back = now() + Duration::days(days);
    let lane = &f.swimlanes[0];
    assert!(lane.monthly);
    assert_eq!(refills(&f), [(back, true)]);
    let first = &lane.segments[0];
    assert_eq!(
        (first.state, first.start_t, first.end_t),
        (LaneState::WeekSpent, now(), back)
    );
    for p in &f.series[&GROK] {
        assert_eq!(p.usable_pct_with > 0.0, p.t >= back, "{p:?}");
    }
    // One thing comes back, and the portal can call it a month.
    let unlocks: Vec<_> = f.unlocks.iter().collect();
    assert_eq!(unlocks.len(), 1, "{unlocks:?}");
    assert_eq!((unlocks[0].at, unlocks[0].adds_account_pct), (back, 100.0));
    let v = serde_json::to_value(unlocks[0]).unwrap();
    assert_eq!(
        (&v["kind"], &v["monthly"]),
        (&"reset_7d".into(), &true.into())
    );
}

#[test]
fn a_half_used_grok_month_has_half_left() {
    let f = grok_forecast(BucketKind::SpendCap, 50.0, 17 * 24);
    let first = &f.swimlanes[0].segments[0];
    assert_eq!(first.state, LaneState::Ready);
    assert!((first.start_usable_pct - 50.0).abs() < 1.0, "{first:?}");
    assert_eq!(refills(&f), [(now() + Duration::days(17), true)]);
}

#[test]
fn a_grok_week_has_no_five_hour_window() {
    let f = grok_forecast(BucketKind::SevenDay, 40.0, 50);
    let lane = &f.swimlanes[0];
    assert!(!lane.monthly);
    let weeks = (0..4).map(|w| (now() + Duration::hours(50 + 168 * w), false));
    assert_eq!(refills(&f), weeks.collect::<Vec<_>>());
    assert!(
        lane.segments
            .iter()
            .all(|s| s.state != LaneState::Waiting5h)
    );
    // Nothing new is said of a weekly plan.
    let v = serde_json::to_value(lane).unwrap();
    assert!(v.get("monthly").is_none() && v["events"][0].get("monthly").is_none());
}
