//! An Antigravity seat's simulated lock ends when a clean poll is expected to
//! lift it, as the router does: once every full window has refreshed. The
//! forecast's hours and capacity's `unlock_at` say the same.

use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;

use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{BankedGrant, GrantClears, GrantScope};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{
    AccountQuota, BucketKey, BucketKind, QuotaBucket, plan_not_included_marker,
};
use pill_router_core::routing::{LockKind, QuotaLock, RoutingHint, earliest_poll_heal};
use pill_router_core::team_estimate::{SeatEstimate, TeamEstimates};
use pill_router_core::usage::UsageRollup;
use pill_router_planner::*;

mod common;

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
const CC: SubscriptionProvider = SubscriptionProvider::ClaudeCode;
const CODEX: SubscriptionProvider = SubscriptionProvider::Codex;
const FIVE: BucketKind = BucketKind::FamilyFiveHour;
const WEEK: BucketKind = BucketKind::FamilySevenDay;
/// A refusal's reason, and the grant broker's.
const REFUSED: &str = "EXHAUSTED";
const GRANT: &str = "grant:quota_exhausted: will reset in 7 days";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-07T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn h(hours: i64) -> DateTime<Utc> {
    now() + Duration::hours(hours)
}

fn account(id: &str, provider: SubscriptionProvider) -> AccountConfig {
    AccountConfig {
        id: id.into(),
        provider,
        label: String::new(),
        enabled: true,
        http_oauth_enabled: false,
        plan_tier: "pro".into(),
        priority: 0,
        weight: 1,
    }
}

fn usage(target: &str, model: &str, usd_per_hour: f64) -> Vec<UsageRollup> {
    (1..=168)
        .map(|n| UsageRollup {
            hour: h(-n),
            model: model.into(),
            target: target.into(),
            requests: 1,
            api_equiv_usd: usd_per_hour,
            ..Default::default()
        })
        .collect()
}

/// A Gemini window: `used` percent, refreshing in `resets` hours.
fn gemini(kind: BucketKind, used: f64, resets: i64) -> QuotaBucket {
    QuotaBucket::new(BucketKey::scoped(kind, "gemini"), used, Some(h(resets)))
}

/// One Gemini seat, last refused `refused` hours from now (so mostly
/// negative) for `reason`, locked for `locked` more hours, reading `buckets`,
/// with light Gemini demand that it alone could serve.
fn seat(refused: i64, locked: i64, reason: &str, buckets: Vec<QuotaBucket>) -> PlannerInput {
    let mut i = PlannerInput::new(now());
    i.accounts = vec![account("ag", AG)];
    let mut q = AccountQuota::new("ag", AG, now());
    q.buckets = buckets;
    let lock = QuotaLock {
        kind: LockKind::Hard,
        rejected_at: h(refused),
        until: h(locked),
        reason: reason.into(),
    };
    if let Some(at) = earliest_poll_heal(AG, &lock, &q.buckets) {
        i.lock_heals.insert("ag".into(), at);
    }
    i.quotas = vec![q];
    i.active_locks.insert("ag".into(), lock.until);
    i.usage = usage("acct:ag", "gemini-4-neon", 0.05);
    i.api_fallback_by_provider.insert(AG, false);
    i
}

fn capacity(
    i: &PlannerInput,
    run: &PlanRun,
    locks: &BTreeMap<String, DateTime<Utc>>,
) -> PoolCapacitySnapshot {
    compute_capacity(
        i,
        &run.calibration,
        &run.plan.runway,
        locks,
        &BTreeMap::new(),
    )
}

/// When seat `ag` is back, as the simulated world, the forecast's hours and
/// capacity all say. It is locked now whatever the answer.
fn back_at(i: &PlannerInput) -> DateTime<Utc> {
    let run = plan_run(i);
    let sim = run.world.accounts.iter().find(|a| a.id == "ag").unwrap();
    let at = sim.lock_until.expect("locked now");
    assert!(at > i.now, "{at}");

    let snap = capacity(i, &run, &i.active_locks);
    let a = snap.account("ag").unwrap();
    assert_eq!(a.state, AccountState::Locked, "{a:?}");
    assert_eq!(a.unlock_at, Some(at), "capacity and the simulation agree");

    // The detailed forecast is handed the raw locks a second time.
    let opts = ForecastOptions {
        active_locks: i.active_locks.clone(),
        ..Default::default()
    };
    let f = build_detailed_forecast_from_run(i, &run, &[], &opts);
    let lanes: Vec<_> = f
        .swimlanes
        .iter()
        .filter(|s| s.account_id == "ag")
        .collect();
    assert!(!lanes.is_empty());
    for lane in lanes {
        let first = &lane.segments[0];
        assert_eq!(first.state, LaneState::Locked, "{first:?}");
        let whole_hour = at + Duration::seconds((-at.timestamp()).rem_euclid(3600));
        assert_eq!(first.end_t, whole_hour, "{first:?}");
    }
    // `active_locks` is untouched: what holds after a reset are judged by.
    assert!(i.active_locks["ag"] >= at);
    at
}

/// The Gemini demand not served, hour by hour, without any reset.
fn unserved(i: &PlannerInput) -> Vec<f64> {
    let (world, _) = build_world(i);
    let sim = world.simulate(&world.empty_schedule(), false);
    sim.providers[&AG].spill_usd.clone()
}

fn excluded() -> QuotaBucket {
    plan_not_included_marker("claude_gpt")
}

#[test]
fn a_full_week_that_refreshes_inside_the_lock_ends_it() {
    // Refused with 98.4% of the week used; the week is new in 8 hours, the
    // lock runs for 4 more days.
    let i = seat(
        -72,
        96,
        REFUSED,
        vec![gemini(FIVE, 0.0, 5), gemini(WEEK, 98.4, 8), excluded()],
    );
    assert_eq!(back_at(&i), h(8));
    let left = unserved(&i);
    assert!(left[..8].iter().all(|v| *v > 0.0), "{:?}", &left[..10]);
    assert!(left[8..24].iter().all(|v| *v <= 1e-9), "{:?}", &left[..24]);

    // The next unlock of its lane is that same time.
    let run = plan_run(&i);
    let snap = capacity(&i, &run, &i.active_locks);
    let next = snap.provider(AG).unwrap().next_unlock.clone().unwrap();
    assert_eq!((next.at, next.kind), (h(8), AccountState::Locked));
}

#[test]
fn a_seat_refused_with_room_left_stays_locked_to_the_end() {
    let i = seat(
        -1,
        167,
        REFUSED,
        vec![gemini(FIVE, 0.0, 5), gemini(WEEK, 16.0, 27), excluded()],
    );
    assert_eq!(back_at(&i), h(167));
    assert!(unserved(&i)[..167].iter().all(|v| *v > 0.0));
}

#[test]
fn the_wait_after_the_refusal_counts_too() {
    // Refused just now, an hour before the weekly refresh, on a plan with an
    // exclusion: a poll lifts the lock 5 hours after the refusal.
    let week = |resets| vec![gemini(FIVE, 0.0, 5), gemini(WEEK, 99.0, resets), excluded()];
    assert_eq!(back_at(&seat(0, 168, REFUSED, week(1))), h(5));
    // Without one, at the refresh.
    let mut plain = week(1);
    plain.pop();
    assert_eq!(back_at(&seat(0, 168, REFUSED, plain)), h(1));

    // Only the 5h window full: the later of its refresh and that wait.
    let five = |resets| {
        vec![
            gemini(FIVE, 100.0, resets),
            gemini(WEEK, 40.0, 90),
            excluded(),
        ]
    };
    assert_eq!(back_at(&seat(-1, 167, REFUSED, five(2))), h(4));
    assert_eq!(back_at(&seat(-3, 165, REFUSED, five(4))), h(4));
    assert_eq!(back_at(&seat(-4, 164, REFUSED, five(3))), h(3));
}

#[test]
fn every_full_window_must_refresh() {
    let both = vec![gemini(FIVE, 100.0, 3), gemini(WEEK, 98.0, 30), excluded()];
    assert_eq!(back_at(&seat(-10, 90, GRANT, both)), h(30));
    // One held back by the provider blocks a poll as a full one does.
    let mut held = vec![gemini(FIVE, 0.0, 3), gemini(WEEK, 10.0, 30)];
    held[1].eligible = false;
    assert_eq!(back_at(&seat(-10, 90, REFUSED, held)), h(30));
    // Third-party windows count like Gemini's.
    let mut third = vec![gemini(FIVE, 0.0, 3), gemini(WEEK, 99.0, 30)];
    let key = BucketKey::scoped(WEEK, "claude_gpt");
    third.push(QuotaBucket::new(key, 100.0, Some(h(50))));
    assert_eq!(back_at(&seat(-10, 90, REFUSED, third)), h(50));
}

#[test]
fn never_later_than_the_locks_own_end() {
    let week = vec![gemini(FIVE, 0.0, 5), gemini(WEEK, 100.0, 60)];
    assert_eq!(back_at(&seat(-10, 12, REFUSED, week)), h(12));
}

#[test]
fn without_a_refresh_to_wait_for_the_lock_keeps_its_end() {
    let full = || vec![gemini(FIVE, 0.0, 5), gemini(WEEK, 100.0, 8)];
    let at = |i: PlannerInput| back_at(&i);
    // The control: this seat is back at the refresh.
    assert_eq!(at(seat(-72, 96, REFUSED, full())), h(8));

    // A full window without a reset, or with one the router only guessed.
    let mut undated = full();
    undated[1].resets_at = None;
    assert_eq!(at(seat(-72, 96, REFUSED, undated)), h(96));
    let mut one_undated = full();
    one_undated[0].used_pct = 100.0;
    one_undated[0].resets_at = None;
    assert_eq!(at(seat(-72, 96, REFUSED, one_undated)), h(96));
    let mut guessed = full();
    guessed[1].reset_guessed = true;
    assert_eq!(at(seat(-72, 96, REFUSED, guessed)), h(96));

    // Not a quota lock.
    for reason in ["grant:needs_signin", "grant:unauthorized"] {
        assert_eq!(at(seat(-72, 96, reason, full())), h(96), "{reason}");
    }

    // Weekly windows alone, where an unstarted week proves nothing: a grant
    // quota lock, or a plan with an exclusion. Any other lock ends.
    let weekly = || vec![gemini(WEEK, 100.0, 8)];
    assert_eq!(at(seat(-72, 96, GRANT, weekly())), h(96));
    let mut weekly_excluded = weekly();
    weekly_excluded.push(excluded());
    assert_eq!(at(seat(-72, 96, REFUSED, weekly_excluded)), h(96));
    assert_eq!(at(seat(-72, 96, REFUSED, weekly())), h(8));
}

#[test]
fn an_unknown_or_signed_out_quota_changes_nothing() {
    let full = vec![gemini(FIVE, 0.0, 5), gemini(WEEK, 100.0, 8)];
    // No reading at all, even were a heal time given.
    let mut i = seat(-72, 96, REFUSED, full.clone());
    i.quotas.clear();
    assert_eq!(expected_lock_ends(&i, &i.active_locks), i.active_locks);
    assert_eq!(back_at(&i), h(96));

    let mut i = seat(-72, 96, REFUSED, full);
    i.quotas[0].needs_signin = true;
    assert_eq!(expected_lock_ends(&i, &i.active_locks), i.active_locks);
}

#[test]
fn an_estimated_week_never_ends_a_lock() {
    // A Workspace Team seat reports no Gemini window: only the estimate says
    // that its week is out and refreshes in 8 hours.
    let mut i = seat(-72, 96, REFUSED, vec![excluded()]);
    let estimated = |kind, used, resets| {
        let mut b = gemini(kind, used, resets);
        b.estimated = true;
        b
    };
    let est = TeamEstimates {
        seats: BTreeMap::from([(
            "ag".to_string(),
            SeatEstimate {
                buckets: vec![estimated(FIVE, 0.0, 5), estimated(WEEK, 100.0, 8)],
                ..Default::default()
            },
        )]),
        short_window_hours: 5,
        ..Default::default()
    };
    i.apply_team_estimates(est);
    assert!(i.is_estimated("ag"));
    assert_eq!(back_at(&i), h(96));
    // Not even were a heal time given.
    i.lock_heals.insert("ag".into(), h(-60));
    assert_eq!(back_at(&i), h(96));
}

#[test]
fn a_seat_past_its_expected_end_is_locked_for_one_more_hour() {
    // The week refreshed an hour ago; the poll that lifts the lock is not in.
    let past = || vec![gemini(FIVE, 0.0, 5), gemini(WEEK, 100.0, -1), excluded()];
    assert_eq!(back_at(&seat(-72, 96, REFUSED, past())), h(1));
    let just = vec![gemini(FIVE, 0.0, 5), gemini(WEEK, 100.0, 0), excluded()];
    assert_eq!(back_at(&seat(-72, 96, REFUSED, just)), h(1));
    // Never later than the lock's own end.
    let mut i = seat(-72, 96, REFUSED, past());
    let soon = now() + Duration::minutes(20);
    i.active_locks.insert("ag".into(), soon);
    assert_eq!(back_at(&i), soon);
}

#[test]
fn a_later_model_lockout_health_check_or_other_lock_still_wins() {
    let full = || vec![gemini(FIVE, 0.0, 5), gemini(WEEK, 100.0, 8)];
    // Locked on the one model in demand, for longer than the seat's lock is
    // expected to last.
    let mut i = seat(-72, 96, REFUSED, full());
    let lock = |hours| {
        let lock = ModelLock {
            until: h(hours),
            plan_excluded: false,
        };
        BTreeMap::from([("gemini-4-neon".to_string(), lock)])
    };
    i.active_model_locks.insert("ag".into(), lock(20));
    assert_eq!(back_at(&i), h(20));
    i.active_model_locks.insert("ag".into(), lock(3));
    assert_eq!(back_at(&i), h(8));

    // Account health keeps it out until its next check: the control plane
    // gives no earlier heal than that.
    let mut i = seat(-72, 96, REFUSED, full());
    i.lock_heals.insert("ag".into(), h(24));
    assert_eq!(back_at(&i), h(24));

    // Another, longer lock seen by the snapshot alone.
    let i = seat(-72, 96, REFUSED, full());
    let longer = BTreeMap::from([("ag".to_string(), h(97))]);
    let snap = capacity(&i, &plan_run(&i), &longer);
    assert_eq!(snap.account("ag").unwrap().unlock_at, Some(h(97)));
}

// -------------------------------------------------------- banked resets

fn full_reset(acct: &str, provider: SubscriptionProvider) -> BankedGrant {
    BankedGrant {
        id: format!("{acct}:reset"),
        account_id: acct.into(),
        provider,
        label: "Full reset".into(),
        scope: GrantScope::AllModels,
        clears: vec![GrantClears::FiveHour, GrantClears::SevenDay],
        gives_back_weekly: false,
        restarts_week: provider == CODEX,
        requires_limit: false,
        starts_at: None,
        expires_at: Some(h(10 * 24)),
        cooldown_until: None,
        usable_now: true,
        paused: false,
        unavailable_reason: None,
        resets_left: 1,
    }
}

/// Claude Code and Codex pools with every account full and locked, or full,
/// or with room left (`busy`), each holding a reset.
fn paid_pools(busy: bool) -> PlannerInput {
    let mut i = PlannerInput::new(now());
    for (provider, model) in [(CC, "claude-opus-5-5"), (CODEX, "gpt-6.1-terra")] {
        for (n, used, resets, locked) in [
            (0, 100.0, 90, Some(90)),
            // Its week refreshes long before its lock ends: the shape that ends
            // a Gemini seat's lock early.
            (1, 99.0, 20, Some(120)),
            (2, 100.0, 40, None),
            (3, if busy { 60.0 } else { 100.0 }, 70, None),
        ] {
            let id = format!("{}-{n}", provider.as_str());
            let mut q = AccountQuota::new(&id, provider, now());
            for (kind, used, resets) in [
                (BucketKind::FiveHour, 10.0, 3),
                (BucketKind::SevenDay, used, resets),
            ] {
                q.upsert_bucket(QuotaBucket::new(
                    BucketKey::new(kind),
                    used,
                    Some(h(resets)),
                ));
            }
            if let Some(until) = locked {
                i.active_locks.insert(id.clone(), h(until));
            }
            i.accounts.push(account(&id, provider));
            i.quotas.push(q);
            i.grants.push(full_reset(&id, provider));
        }
        i.usage
            .extend(usage(&format!("acct:{}-3", provider.as_str()), model, 1.5));
        i.api_fallback_by_provider.insert(provider, false);
    }
    i
}

/// `i` with the locked Gemini seat added.
fn with_seat(i: &PlannerInput) -> PlannerInput {
    let s = seat(
        -72,
        96,
        REFUSED,
        vec![gemini(FIVE, 0.0, 5), gemini(WEEK, 98.4, 8), excluded()],
    );
    let mut i = i.clone();
    i.accounts.extend(s.accounts);
    i.quotas.extend(s.quotas);
    i.usage.extend(s.usage);
    i.active_locks.extend(s.active_locks);
    i.lock_heals.extend(s.lock_heals);
    i.api_fallback_by_provider
        .extend(s.api_fallback_by_provider);
    i
}

/// `i` with four idle Gemini seats, which serve all the Gemini demand while
/// `ag` is locked.
fn with_spares(mut i: PlannerInput) -> PlannerInput {
    for n in 0..4 {
        let id = format!("spare-{n}");
        let mut q = AccountQuota::new(&id, AG, now());
        q.buckets = vec![gemini(FIVE, 0.0, 5), gemini(WEEK, 0.0, 160), excluded()];
        i.accounts.push(account(&id, AG));
        i.quotas.push(q);
    }
    i
}

/// `recs` without what each reset is said to be worth. An hour counts as
/// recovered only when no provider at all is out in it, so while Antigravity
/// is out those figures are lower on every other provider's reset too.
/// Nothing that picks or sends a reset reads them.
fn without_worth(recs: &[GrantRecommendation]) -> Vec<GrantRecommendation> {
    let mut recs = recs.to_vec();
    for r in &mut recs {
        (r.hours_gained, r.net_value_usd) = (0.0, 0.0);
    }
    recs
}

/// All of a plan that is about banked resets and the providers that have
/// them, bar what each reset is worth ([`without_worth`]).
#[derive(Debug, PartialEq)]
struct PaidSide {
    recommendations: Vec<GrantRecommendation>,
    due_now: Vec<DuePick>,
    schedule: Vec<Option<usize>>,
    routing_hints: Vec<RoutingHint>,
    runway: Vec<RunwaySummary>,
    points: Vec<ForecastPoint>,
}

fn paid_side(run: &PlanRun) -> PaidSide {
    let p = &run.plan;
    let runway = p.runway.iter().filter(|r| r.provider != AG);
    let points = p.forecast.points.iter().filter(|f| f.provider != AG);
    PaidSide {
        recommendations: without_worth(&p.recommendations),
        due_now: p.due_now.clone(),
        schedule: run.schedule.clone(),
        routing_hints: p.routing_hints.clone(),
        runway: runway.cloned().collect(),
        points: points.cloned().collect(),
    }
}

#[test]
fn no_banked_reset_moves_when_a_seat_takes_the_expected_end() {
    for (busy, spares) in [(false, false), (false, true), (true, false), (true, true)] {
        let without = paid_pools(busy);
        let mut healed = with_seat(&without);
        if spares {
            healed = with_spares(healed);
        }
        let mut raw = healed.clone();
        raw.lock_heals.clear();
        // The seat does take the new path in one of them.
        assert_eq!((back_at(&healed), back_at(&raw)), (h(8), h(96)));
        let gemini_out = |i: &PlannerInput| unserved(i).iter().any(|v| *v > 1e-9);
        assert_eq!((gemini_out(&healed), gemini_out(&raw)), (!spares, !spares));

        let [a, b, c] = [&without, &raw, &healed].map(plan_run);
        // `common::plan` also checks what is due against the policy itself.
        assert_eq!(common::plan(&healed), c.plan);
        assert_eq!(!a.plan.due_now.is_empty(), !busy, "{:?}", a.plan.due_now);
        assert!(!a.redemptions.is_empty());
        // The same fleet, with and without the new path: equal to the bit.
        assert_eq!(paid_side(&b), paid_side(&c));
        assert_eq!(b.redemptions, c.redemptions);
        // Without the seat at all: its use alone moves the last digit of a
        // sum, so equal to six decimals.
        let rounded = |run: &PlanRun| format!("{:#.6?}", (paid_side(run), &run.redemptions));
        assert_eq!(rounded(&a), rounded(&c));
        if spares {
            assert_eq!(b.plan.recommendations, c.plan.recommendations);
            assert_eq!(b.plan.value, c.plan.value);
            let worth = |p: &ResetPlan| format!("{:#.6?}", (&p.recommendations, p.value));
            assert_eq!(worth(&a.plan), worth(&c.plan));
        }
    }
}

#[test]
fn a_claude_or_codex_lock_keeps_its_own_end() {
    // Even were a heal time given for them.
    let mut i = paid_pools(false);
    for id in i.active_locks.keys() {
        i.lock_heals.insert(id.clone(), h(-60));
    }
    assert_eq!(expected_lock_ends(&i, &i.active_locks), i.active_locks);
    let run = plan_run(&i);
    for a in &run.world.accounts {
        assert_eq!(a.lock_until, i.active_locks.get(&a.id).copied(), "{}", a.id);
    }
    let snap = capacity(&i, &run, &i.active_locks);
    for (id, until) in &i.active_locks {
        assert_eq!(snap.account(id).unwrap().unlock_at, Some(*until), "{id}");
    }
}
