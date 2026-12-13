//! Detailed forecast: horizons, legacy series shape, outcomes, swimlanes,
//! unlocks, waste risks, paid-API spill and filters.

use chrono::{DateTime, Duration, Utc};

use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{BankedGrant, ConsumeMode, GrantClears, GrantScope};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::usage::UsageRollup;
use pill_router_planner::*;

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
        assert_eq!(l.remaining_pct_without, n.without_resets);
        assert_eq!(l.remaining_pct_with, n.with_resets);
        assert_eq!(l.api_spill_usd_without, n.api_spill_usd_without);
        assert_eq!(l.api_spill_usd_with, n.api_spill_usd_with);
    }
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
    assert_eq!(all.swimlanes.len(), 2);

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
    // Both families averaged: (10 + 90) / 2 usable.
    assert_eq!(only_ag.series[&ag][0].usable_pct_without, 50.0);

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
    assert!(
        ev.wasted_pct <= pill_router_planner::forecast::WASTE_RISK_PCT,
        "{ev:?}"
    );
    assert!(f.waste_risks.is_empty(), "{:?}", f.waste_risks);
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
    let next = cap.provider(ag).unwrap().next_unlock.clone().unwrap();
    assert_eq!(next.at, now() + Duration::hours(3));
    assert_eq!(next.adds_account_pct, 20.0);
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
