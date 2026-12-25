//! Just-in-time banked-reset redemption (owner policy, December 2026):
//! a reset is spent only when a pool runs out, one at a time, on the blocked
//! account that refills last, weekly-blocked accounts first, never one that
//! refills on its own within the hour.

use async_trait::async_trait;
use chrono::{DateTime, Duration, DurationRound, Utc};
use parking_lot::Mutex;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{
    BankedGrant, ConsumeMode, EffectiveConsume, GRANT_CHECK_MAX, GrantClears, GrantRedeemer,
    GrantScope, GrantStateProbe, REDEEM_CALL_MAX, RedeemOutcome, sign_in_needed_detail,
};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::RoutingPriority;
use pill_router_core::storage::{self, Database};
use pill_router_core::usage::UsageRollup;
use pill_router_planner::jit::{pool_lanes, pool_state};
use pill_router_planner::*;

mod common;
use common::plan;

const CC: SubscriptionProvider = SubscriptionProvider::ClaudeCode;
const REST: RoutingPriority = RoutingPriority::Rest;

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-21T19:41:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn account(id: &str, tier: &str) -> AccountConfig {
    AccountConfig {
        id: id.into(),
        provider: CC,
        label: String::new(),
        enabled: true,
        http_oauth_enabled: false,
        plan_tier: tier.into(),
        priority: 0,
        weight: 1,
    }
}

/// A reading: used %, and the minutes until the window refills.
type Reading = (f64, i64);

fn quota(id: &str, five: Reading, week: Reading) -> AccountQuota {
    let mut q = AccountQuota::new(id, CC, now());
    for (kind, (used, mins)) in [(BucketKind::FiveHour, five), (BucketKind::SevenDay, week)] {
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(kind),
            used,
            Some(now() + Duration::minutes(mins)),
        ));
    }
    q
}

/// The December 2026 "One full limit reset" shape: all models, clears the
/// 5h, weekly and scoped weekly windows, keeps the reset date, lapses
/// 2026-12-25 07:59Z.
fn full_reset(acct: &str) -> BankedGrant {
    BankedGrant {
        id: format!("{acct}:full-reset-2612"),
        account_id: acct.into(),
        provider: CC,
        label: "One full limit reset (December 2026)".into(),
        scope: GrantScope::AllModels,
        clears: vec![
            GrantClears::FiveHour,
            GrantClears::SevenDay,
            GrantClears::ScopedWeekly,
        ],
        gives_back_weekly: false,
        restarts_week: false,
        requires_limit: false,
        starts_at: Some(now() - Duration::minutes(41)),
        expires_at: Some(
            DateTime::parse_from_rfc3339("2026-12-25T07:59:00Z")
                .unwrap()
                .with_timezone(&Utc),
        ),
        cooldown_until: None,
        usable_now: true,
        paused: false,
        unavailable_reason: None,
        resets_left: 1,
    }
}

fn gid(acct: &str) -> String {
    format!("{acct}:full-reset-2612")
}

/// Flat `usd_per_hour` of Claude use over the last week, recorded on no
/// account of the pool (so it never moves a capacity calibration).
fn usage(usd_per_hour: f64) -> Vec<UsageRollup> {
    (1..=168)
        .map(|h| UsageRollup {
            hour: now() - Duration::hours(h),
            model: "claude-opus-5-5".into(),
            target: "acct:elsewhere".into(),
            requests: 1,
            api_equiv_usd: usd_per_hour,
            ..Default::default()
        })
        .collect()
}

/// Pro accounts `(id, 5h reading, weekly reading, holds a grant)` under
/// `usd_per_hour` of recorded use, no paid fallback.
fn pool(accounts: &[(&str, Reading, Reading, bool)], usd_per_hour: f64) -> PlannerInput {
    let mut i = PlannerInput::new(now());
    for (id, five, week, has_grant) in accounts {
        i.accounts.push(account(id, "pro"));
        i.quotas.push(quota(id, *five, *week));
        if *has_grant {
            i.grants.push(full_reset(id));
        }
    }
    i.usage = usage(usd_per_hour);
    i.api_fallback_by_provider.insert(CC, false);
    i
}

fn rec<'a>(p: &'a ResetPlan, id: &str) -> &'a GrantRecommendation {
    p.recommendations
        .iter()
        .find(|r| r.grant_id == id)
        .unwrap_or_else(|| panic!("no recommendation for {id}"))
}

fn spent_now(p: &ResetPlan) -> Vec<&str> {
    p.recommendations
        .iter()
        .filter(|r| {
            matches!(
                r.action,
                RecommendationAction::SpendNow | RecommendationAction::Harvest
            )
        })
        .map(|r| r.grant_id.as_str())
        .collect()
}

/// The one grant due now (one pool in these fixtures).
fn due(p: &ResetPlan) -> Option<&str> {
    assert!(p.due_now.len() <= 1, "{:?}", p.due_now);
    p.due_now.first().map(|d| d.grant_id.as_str())
}

fn describe(p: &ResetPlan) -> String {
    p.recommendations
        .iter()
        .map(|r| {
            format!(
                "{} {:?} {:?}: {}",
                r.grant_id, r.action, r.scheduled_at, r.reason
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------- the Dec-21 pool

/// The Claude pool at 2026-12-21 19:41Z: 88 Max 20x accounts, 57 at their
/// weekly limit with refills spread from 18 minutes to 160 hours out, 8 at
/// 80-99%, 9 at 50-80% and 14 under 50%, each holding the December full
/// reset. No usage is recorded, so demand is what the readings imply.
fn dec21_pool() -> PlannerInput {
    let mut i = PlannerInput::new(now());
    let mut add = |n: usize, used: f64, refill_mins: i64| {
        let id = format!("claude{n:02}");
        i.accounts.push(account(&id, "max_20x"));
        i.quotas.push(quota(&id, (0.0, 120), (used, refill_mins)));
        i.grants.push(full_reset(&id));
    };
    let mut n = 0;
    for k in 0..57 {
        add(n, 100.0, 18 + k * (9_600 - 18) / 56);
        n += 1;
    }
    let headroom = [
        98.0, 96.0, 94.0, 92.0, 90.0, 88.0, 85.0, 82.0, // 80-99%
        79.0, 75.0, 72.0, 68.0, 65.0, 61.0, 58.0, 54.0, 51.0, // 50-80%
        48.0, 46.0, 45.0, 44.0, 42.0, 38.0, 35.0, 33.0, 31.0, 29.0, 25.0, 22.0, 21.0,
        19.0, // under 50%
    ];
    for (k, used) in headroom.into_iter().enumerate() {
        add(n, used, 360 + k as i64 * 300);
        n += 1;
    }
    i
}

#[test]
fn u1_car_crash_no_demand_spends_nothing_and_the_grants_lapse() {
    let i = dec21_pool();
    assert_eq!(i.accounts.len(), 88);
    // With no demand at all, the policy never spends a reset over the whole
    // horizon: every grant lapses.
    let (mut world, _) = build_world(&i);
    world.demand.scale(0.0);
    let policy = JitPolicy::new(&world, &i.policy);
    let (_, redemptions) = world.simulate_jit(&policy, false);
    assert!(redemptions.is_empty(), "{redemptions:?}");

    // Live, 31 accounts still serve: nothing is due now, whatever the
    // readings say about later.
    let plan = plan(&i);
    assert_eq!(due(&plan), None, "{}", describe(&plan));
    assert!(spent_now(&plan).is_empty(), "{}", describe(&plan));
    assert!(
        plan.recommendations
            .iter()
            .all(|r| r.scheduled_at.is_none_or(|t| t > now())),
        "{}",
        describe(&plan)
    );
}

#[test]
fn u7_dec21_replay_spends_nothing_while_accounts_still_serve() {
    let i = dec21_pool();
    let run = plan_run(&i);
    let p = &run.plan;
    let at_zero = run.redemptions.iter().filter(|r| r.hour == 0).count();
    let before_expiry = run
        .redemptions
        .iter()
        .filter(|r| run.world.t(r.hour) < full_reset("x").expires_at.unwrap())
        .count();
    println!(
        "dec21_replay accounts={} grants={} due_now={:?} spend_now={} at_hour_0={} \
         planned={} planned_before_expiry={} first_planned_hour={:?}",
        i.accounts.len(),
        i.grants.len(),
        due(p),
        spent_now(p).len(),
        at_zero,
        run.redemptions.len(),
        before_expiry,
        run.redemptions.iter().map(|r| r.hour).min(),
    );
    assert_eq!(due(p), None);
    assert!(spent_now(p).is_empty(), "{}", describe(p));
    assert_eq!(at_zero, 0, "{:?}", run.redemptions);
    // Never on an account that refills on its own within the hour.
    for r in &run.redemptions {
        assert!(
            r.refills_at - run.world.t(r.hour) >= Duration::minutes(60),
            "{r:?}"
        );
    }
    // The accounts that refill on their own within minutes or hours are
    // never reset before that refill.
    for id in ["claude00", "claude01", "claude02", "claude03", "claude04"] {
        let q = i.quotas.iter().find(|q| q.account_id == id).unwrap();
        let refill = q
            .buckets
            .iter()
            .find(|b| b.key.kind == BucketKind::SevenDay)
            .and_then(|b| b.resets_at)
            .unwrap();
        let r = rec(p, &gid(id));
        assert!(
            r.scheduled_at.is_none_or(|t| t >= refill),
            "{id} refills at {refill}: {r:?}"
        );
    }
}

// ---------------------------------------------------------------- run-out

/// `a` and `b` have spent their week (back in 100h and 30h), `c` its 5h
/// window (back in 3h, 40% of its week used): no account can serve.
fn all_blocked() -> PlannerInput {
    pool(
        &[
            ("a", (0.0, 180), (100.0, 100 * 60), true),
            ("b", (0.0, 180), (100.0, 30 * 60), true),
            ("c", (100.0, 180), (40.0, 120 * 60), true),
        ],
        3.0,
    )
}

#[test]
fn u2_a_run_out_pool_spends_one_reset_on_the_latest_weekly_refill() {
    let i = all_blocked();
    let p = plan(&i);
    assert_eq!(due(&p), Some(gid("a").as_str()), "{}", describe(&p));
    assert_eq!(spent_now(&p), vec![gid("a").as_str()], "{}", describe(&p));
    let r = rec(&p, &gid("a"));
    assert_eq!(r.trigger, RecommendationTrigger::ShortfallRescue);
    assert_eq!(r.scheduled_at, Some(now()));
    assert!(
        r.reason
            .starts_with("Used now: Claude Code ran out; this account refills last"),
        "{}",
        r.reason
    );
}

#[tokio::test]
async fn u2_the_executor_spends_exactly_one_reset_per_trigger() {
    let (sched, mock, _) = scheduler(all_blocked());
    let run = sched.run_once(now()).await.unwrap();
    assert_eq!(run.redemptions.len(), 1, "{:?}", run.redemptions);
    assert_eq!(run.redemptions[0].grant_id, gid("a"));
    assert_eq!(mock.calls().len(), 1);
}

#[test]
fn u3_the_next_reset_waits_for_the_pool_to_run_out_again() {
    // `a` (back in 100h) and `b` (back in 90h) are both spent. One reset
    // carries the pool for a while (a Pro week at $2/h lasts ~60h); the
    // next goes to `b` once it runs out again, never at the same time.
    let i = pool(
        &[
            ("a", (0.0, 180), (100.0, 100 * 60), true),
            ("b", (0.0, 180), (100.0, 90 * 60), true),
        ],
        2.0,
    );
    let run = plan_run(&i);
    let p = &run.plan;
    assert_eq!(due(p), Some(gid("a").as_str()));
    let order: Vec<(String, usize)> = run
        .redemptions
        .iter()
        .map(|r| (run.world.grants[r.grant_index].grant.id.clone(), r.hour))
        .collect();
    assert_eq!(order.first().map(|o| o.0.as_str()), Some(gid("a").as_str()));
    assert_eq!(order[0].1, 0);
    let (id, h) = order
        .get(1)
        .expect("a second reset once the pool runs out again");
    assert_eq!(id, &gid("b"), "{order:?}");
    assert!(*h > 0, "{order:?}");
    let r = rec(p, &gid("b"));
    assert!(
        matches!(r.action, RecommendationAction::ScheduleAt(t) if t > now()),
        "{r:?}"
    );
    assert!(
        r.reason.starts_with("Waits until Claude Code runs out"),
        "{}",
        r.reason
    );
}

/// An account whose reset shows, but that cannot serve: signed out since.
fn reset_but_signed_out(id: &str) -> AccountQuota {
    let mut q = quota(id, (0.0, 300), (0.0, 7 * 24 * 60));
    q.needs_signin = true;
    q
}

#[tokio::test]
async fn u3_the_executor_looks_again_only_after_a_fresh_poll() {
    let i = pool(
        &[
            ("a", (0.0, 180), (100.0, 100 * 60), true),
            ("b", (0.0, 180), (100.0, 50 * 60), true),
        ],
        2.0,
    );
    let (sched, mock, source) = scheduler(i.clone());
    let first = sched.run_once(now()).await.unwrap();
    assert_eq!(first.redemptions.len(), 1);
    assert_eq!(first.redemptions[0].grant_id, gid("a"));
    // `a` is spent again and its grant is gone, but its quota was not polled
    // since: no second reset yet.
    let mut after = i.clone();
    after.grants.retain(|g| g.account_id != "a");
    *source.input.lock() = after.clone();
    let t1 = now() + Duration::seconds(30);
    let second = sched.run_once(t1).await.unwrap();
    assert!(second.redemptions.is_empty(), "{:?}", second.redemptions);
    // A fresh poll of `a` that still reads spent is the provider being late:
    // nothing goes yet.
    let t2 = now() + Duration::seconds(60);
    after = polled(after, t2);
    *source.input.lock() = after.clone();
    let late = sched.run_once(t2).await.unwrap();
    assert!(late.redemptions.is_empty(), "{:?}", late.redemptions);
    // One that shows the reset, on an account now signed out: the pool is
    // out again, so `b`'s reset goes now.
    after.quotas[0] = reset_but_signed_out("a");
    after = polled(after, t2);
    *source.input.lock() = after.clone();
    let third = sched.run_once(t2).await.unwrap();
    assert_eq!(third.redemptions.len(), 1, "{:?}", third.redemptions);
    assert_eq!(third.redemptions[0].grant_id, gid("b"));
    assert_eq!(mock.calls().len(), 2);
}

#[tokio::test]
async fn u3_the_executor_spends_the_next_once_fifteen_minutes_pass_without_a_poll() {
    let i = pool(
        &[
            ("a", (0.0, 180), (100.0, 100 * 60), true),
            ("b", (0.0, 180), (100.0, 50 * 60), true),
        ],
        2.0,
    );
    let (sched, mock, source) = scheduler(i.clone());
    let first = sched.run_once(now()).await.unwrap();
    assert_eq!(first.redemptions.len(), 1);
    assert_eq!(first.redemptions[0].grant_id, gid("a"));
    // `a`'s grant is gone; its quota is never polled again (the poll fails).
    let mut after = i.clone();
    after.grants.retain(|g| g.account_id != "a");
    *source.input.lock() = after;
    for secs in [1, 60, 121, 240, jit::UNCLEAR_HOLD_MAX_SECS - 5] {
        let run = sched
            .run_once(now() + Duration::seconds(secs))
            .await
            .unwrap();
        assert!(
            run.redemptions.is_empty(),
            "+{secs}s: {:?}",
            run.redemptions
        );
    }
    // Fifteen minutes after the reset ended, the pool is looked at again: `b`
    // goes.
    let run = sched
        .run_once(now() + Duration::seconds(jit::UNCLEAR_HOLD_MAX_SECS + 1))
        .await
        .unwrap();
    assert_eq!(run.redemptions.len(), 1, "{:?}", run.redemptions);
    assert_eq!(run.redemptions[0].grant_id, gid("b"));
    assert_eq!(mock.calls(), vec![gid("a"), gid("b")]);
}

#[test]
fn u3_an_account_back_within_the_hour_is_never_reset_and_the_pool_waits() {
    // Both refill on their own within the hour, and two fresh weeks carry
    // the 48h horizon: no reset at all.
    let mut i = pool(
        &[
            ("c", (0.0, 180), (100.0, 30), true),
            ("d", (0.0, 180), (100.0, 20), true),
        ],
        2.0,
    );
    i.horizon_hours = Some(48);
    let p = plan(&i);
    assert_eq!(due(&p), None, "{}", describe(&p));
    assert!(spent_now(&p).is_empty(), "{}", describe(&p));
    for id in ["c", "d"] {
        let r = rec(&p, &gid(id));
        assert!(
            r.scheduled_at
                .is_none_or(|t| t > now() + Duration::minutes(30)),
            "{r:?}"
        );
    }
    let r = rec(&p, &gid("c"));
    assert_eq!(r.action, RecommendationAction::Wait, "{}", describe(&p));
    assert!(
        r.reason
            .starts_with("Not used: `c` refills on its own at Mon 21 Dec 20:11 UTC"),
        "{}",
        r.reason
    );
}

#[test]
fn u4_weekly_blocked_accounts_go_before_five_hour_ones() {
    // `a` is held back by its 5h window (back in 4h, half its week left),
    // `b` by its week (back in 40h): `b` is reset.
    let i = pool(
        &[
            ("a", (100.0, 240), (50.0, 120 * 60), true),
            ("b", (0.0, 180), (100.0, 40 * 60), true),
        ],
        3.0,
    );
    let p = plan(&i);
    assert_eq!(due(&p), Some(gid("b").as_str()), "{}", describe(&p));

    // Only 5h-blocked accounts hold resets (the weekly-blocked `d` has
    // none): the latest 5h refill at least an hour out, `a`, not `c`.
    let i = pool(
        &[
            ("a", (100.0, 240), (50.0, 120 * 60), true),
            ("c", (100.0, 30), (50.0, 120 * 60), true),
            ("d", (0.0, 180), (100.0, 40 * 60), true),
        ],
        3.0,
    );
    let mut i = i;
    i.grants.retain(|g| g.account_id != "d");
    let p = plan(&i);
    assert_eq!(due(&p), Some(gid("a").as_str()), "{}", describe(&p));
    assert!(
        rec(&p, &gid("a"))
            .reason
            .contains("no weekly-limited account has a usable reset"),
        "{}",
        rec(&p, &gid("a")).reason
    );
}

/// One Pro account at 96% of its week (back in 100h), `usd_per_hour` used.
fn nearly_out(usd_per_hour: f64) -> PlannerInput {
    pool(&[("a", (0.0, 180), (96.0, 100 * 60), true)], usd_per_hour)
}

/// Minutes the pool of `i` lasts right now.
fn minutes_left(i: &PlannerInput) -> f64 {
    let (world, _) = build_world(i);
    let key = StreamKey::base(CC);
    let lanes = pool_lanes(&world.accounts, &key);
    pool_state(&world, &world.accounts, &lanes, &key, now())
        .minutes_left()
        .expect("demand")
}

#[test]
fn u5_a_reset_goes_once_the_pool_is_within_the_lead_time_of_running_out() {
    let fast = nearly_out(40.0);
    let m = minutes_left(&fast);
    assert!(m < 10.0, "{m}");
    let p = plan(&fast);
    assert_eq!(
        due(&p),
        Some(gid("a").as_str()),
        "{m} min: {}",
        describe(&p)
    );

    let slow = nearly_out(0.2);
    let m = minutes_left(&slow);
    assert!(m > 120.0, "{m}");
    let p = plan(&slow);
    assert_eq!(due(&p), None, "{m} min: {}", describe(&p));
    assert!(spent_now(&p).is_empty(), "{}", describe(&p));
    let r = rec(&p, &gid("a"));
    assert!(
        r.scheduled_at
            .is_none_or(|t| t > now() + Duration::minutes(60)),
        "{r:?}"
    );
}

#[test]
fn u8_forecast_and_recommendations_show_what_the_executor_spends() {
    let i = all_blocked();
    let run = plan_run(&i);
    let due = due(&run.plan).expect("one due now").to_string();
    assert_eq!(spent_now(&run.plan), vec![due.as_str()]);
    let first = run
        .redemptions
        .iter()
        .filter(|r| r.hour == 0)
        .min_by_key(|r| r.order)
        .expect("a redemption at hour 0");
    assert_eq!(run.world.grants[first.grant_index].grant.id, due);
    let f = build_detailed_forecast(&i, &[], &ForecastOptions::default());
    let redeemed_now: Vec<&str> = f
        .swimlanes
        .iter()
        .filter(|s| {
            s.events
                .iter()
                .any(|e| e.kind == ForecastEventKind::GrantRedeem && e.at == now())
        })
        .map(|s| s.account_id.as_str())
        .collect();
    assert_eq!(redeemed_now, vec!["a"], "{redeemed_now:?}");
}

#[tokio::test]
async fn u9_hold_never_spends_and_a_manual_spend_still_goes_through() {
    let mut i = all_blocked();
    i.policy.per_provider.insert(CC, ConsumeMode::Hold);
    let p = plan(&i);
    assert_eq!(due(&p), None);
    for r in &p.recommendations {
        assert_eq!(r.action, RecommendationAction::Hold, "{r:?}");
        assert_eq!(r.effective_mode, EffectiveConsume::Hold);
        assert!(
            r.reason.contains("Held by your reset policy"),
            "{}",
            r.reason
        );
    }
    let (sched, mock, _) = scheduler(i.clone());
    let run = sched.run_once(now()).await.unwrap();
    assert!(run.redemptions.is_empty());
    assert!(mock.calls().is_empty());
    // A manual spend is the operator's call: it goes through on any account.
    let b = i.accounts.iter().find(|a| a.id == "b").unwrap();
    let g = i.grants.iter().find(|g| g.account_id == "b").unwrap();
    sched.redeem_exclusive(b, g, "manual").await.unwrap();
    assert_eq!(mock.calls().len(), 1);

    // Suggest-only: shown as the pick, never spent automatically.
    let mut i = all_blocked();
    i.policy.per_provider.insert(CC, ConsumeMode::SuggestOnly);
    let p = plan(&i);
    assert_eq!(due(&p), None);
    assert_eq!(spent_now(&p), vec![gid("a").as_str()], "{}", describe(&p));
    assert!(rec(&p, &gid("a")).reason.contains("only a suggestion"));
    let (sched, mock, _) = scheduler(i);
    assert!(sched.run_once(now()).await.unwrap().redemptions.is_empty());
    assert!(mock.calls().is_empty());
}

// ---------------------------------------------------------------- the 8% floor (P2-1)

/// A Pro Claude account whose week is spent (back in `week_h` hours), with
/// its Fable lane (half the week) at `fable_pct` and a Fable launch reset
/// that hands the Fable share back to the week.
fn spent_week_with_fable(
    i: &mut PlannerInput,
    id: &str,
    fable_pct: f64,
    week_used: f64,
    week_h: i64,
) {
    i.accounts.push(account(id, "pro"));
    let mut q = quota(id, (0.0, 180), (week_used, week_h * 60));
    let mut fable = QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
        fable_pct,
        Some(now() + Duration::hours(week_h)),
    );
    fable.allowance_of_weekly = Some(0.5);
    q.upsert_bucket(fable);
    i.quotas.push(q);
    let mut g = full_reset(id);
    g.id = fable_gid(id);
    g.label = "New model launch: one Fable reset".into();
    g.scope = GrantScope::Scoped("fable".into());
    g.clears = vec![GrantClears::FiveHour, GrantClears::ScopedWeekly];
    g.gives_back_weekly = true;
    i.grants.push(g);
}

fn fable_gid(acct: &str) -> String {
    format!("{acct}:launch-fable")
}

/// The pick due now in pool `pool` (`claude_code`, `claude_code:fable`).
fn due_in<'a>(p: &'a ResetPlan, pool: &str) -> Option<&'a str> {
    p.due_now
        .iter()
        .find(|d| d.pool == pool)
        .map(|d| d.grant_id.as_str())
}

#[test]
fn p2_1_a_dry_pool_takes_a_sliver_only_when_nothing_clears_the_floor() {
    // Claude is fully out. `x` and `y` can only hand back 2-3% of a week
    // (their Fable lanes are nearly empty); `w` hands back 30%.
    let base = || {
        let mut i = PlannerInput::new(now());
        spent_week_with_fable(&mut i, "x", 4.0, 100.0, 100);
        spent_week_with_fable(&mut i, "y", 6.0, 100.0, 60);
        i.usage = usage(3.0);
        i.api_fallback_by_provider.insert(CC, false);
        i
    };
    // Only slivers: the best of them goes (latest refill, `x`), still
    // one at a time.
    let p = plan(&base());
    assert_eq!(
        due_in(&p, "claude_code"),
        Some(fable_gid("x").as_str()),
        "{}",
        describe(&p)
    );
    let r = rec(&p, &fable_gid("x"));
    assert!(
        r.reason.starts_with("Used now: Claude Code ran out"),
        "{}",
        r.reason
    );

    // `w` clears the floor: it goes, though `x` refills later.
    let mut i = base();
    spent_week_with_fable(&mut i, "w", 60.0, 100.0, 30);
    let p = plan(&i);
    assert_eq!(
        due_in(&p, "claude_code"),
        Some(fable_gid("w").as_str()),
        "{}",
        describe(&p)
    );
}

#[test]
fn p2_1_the_floor_stays_strict_while_the_pool_still_serves() {
    // `z` (no reset) still serves for a few minutes: the pool is within the
    // lead time, not out, so the slivers on `x` and `y` wait.
    let mut i = base_nearly_out();
    spent_week_with_fable(&mut i, "x", 4.0, 100.0, 100);
    spent_week_with_fable(&mut i, "y", 6.0, 100.0, 60);
    let m = minutes_left(&i);
    assert!(m > 0.0 && m < 10.0, "{m}");
    let p = plan(&i);
    assert!(p.due_now.is_empty(), "{:?}\n{}", p.due_now, describe(&p));
    // Once `z` has run dry too (within the hour), the pool is fully out and
    // the best sliver, `x`, goes then: not now.
    let r = rec(&p, &fable_gid("x"));
    assert!(r.scheduled_at.is_some_and(|t| t > now()), "{r:?}");
    assert!(
        r.reason.starts_with("Waits until Claude Code runs out"),
        "{}",
        r.reason
    );
    // The pick itself: strict while the pool still serves, the best sliver
    // once it is fully out.
    let (world, _) = build_world(&i);
    let policy = JitPolicy::new(&world, &i.policy);
    let used = vec![None; world.grants.len()];
    let key = StreamKey::base(CC);
    let pick = |pool_out: bool| {
        jit::pick(
            &world,
            &policy,
            &world.accounts,
            &key,
            0,
            now(),
            &used,
            pool_out,
        )
        .map(|c| world.grants[c.grant_index].grant.id.clone())
    };
    assert_eq!(pick(false), None);
    assert_eq!(pick(true), Some(fable_gid("x")));
}

/// `z` (Pro, no reset) at 96% of its week, back in 100h, under $40/h. Its
/// Fable lane is unused, so it serves Fable too (from the same 4%).
fn base_nearly_out() -> PlannerInput {
    let mut i = pool(&[("z", (0.0, 180), (96.0, 100 * 60), false)], 40.0);
    let mut fable = QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
        0.0,
        Some(now() + Duration::hours(100)),
    );
    fable.allowance_of_weekly = Some(0.5);
    i.quotas[0].upsert_bucket(fable);
    i
}

// ---------------------------------------------------------------- all-model grants in a scoped pool (P2-2)

#[test]
fn p2_2_a_full_reset_serves_a_dry_fable_pool_on_the_latest_fable_refill() {
    // Fable is out on every account; their general weeks have room. Only
    // all-model full resets are held: one goes, on the account whose Fable
    // week refills last (`f`).
    let mut i = PlannerInput::new(now());
    for (id, fable_h) in [("e", 50), ("f", 120), ("g", 80)] {
        i.accounts.push(account(id, "pro"));
        let mut q = quota(id, (0.0, 180), (40.0, 130 * 60));
        let mut fable = QuotaBucket::new(
            BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
            100.0,
            Some(now() + Duration::hours(fable_h)),
        );
        fable.allowance_of_weekly = Some(0.5);
        q.upsert_bucket(fable);
        i.quotas.push(q);
        i.grants.push(full_reset(id));
    }
    i.usage = (1..=168)
        .map(|h| UsageRollup {
            hour: now() - Duration::hours(h),
            model: "claude-fable-5-2".into(),
            target: "acct:elsewhere".into(),
            requests: 1,
            api_equiv_usd: 2.0,
            ..Default::default()
        })
        .collect();
    i.api_fallback_by_provider.insert(CC, false);
    let p = plan(&i);
    assert_eq!(
        p.due_now_grant_ids(),
        vec![gid("f").as_str()],
        "{}",
        describe(&p)
    );
    assert_eq!(due_in(&p, "claude_code:fable"), Some(gid("f").as_str()));
    let r = rec(&p, &gid("f"));
    assert!(
        r.reason
            .starts_with("Used now: Claude Code (Fable) ran out; this account refills last"),
        "{}",
        r.reason
    );
    for id in ["e", "g"] {
        let r = rec(&p, &gid(id));
        assert_ne!(r.action, RecommendationAction::SpendNow, "{}", describe(&p));
    }
}

// ---------------------------------------------------------------- a refused reset (P2-3)

#[tokio::test]
async fn p2_3_a_refused_reset_lets_the_next_one_in_the_pool_go() {
    let (sched, mock, _) = scheduler(all_blocked());
    mock.reject.lock().push(gid("a"));
    let first = sched.run_once(now()).await.unwrap();
    assert_eq!(first.redemptions.len(), 1);
    assert_eq!(first.redemptions[0].grant_id, gid("a"));
    assert_eq!(
        first.redemptions[0].status,
        pill_router_core::storage::RedemptionStatus::Rejected
    );
    // The next pass (no poll in between: a refusal changed nothing) spends
    // the next pick instead of asking for `a` again.
    let second = sched.run_once(now() + Duration::seconds(15)).await.unwrap();
    assert_eq!(second.redemptions.len(), 1, "{:?}", second.plan.due_now);
    assert_eq!(second.redemptions[0].grant_id, gid("b"));
    assert_eq!(mock.calls(), vec![gid("a"), gid("b")]);
    let r = rec(&second.plan, &gid("a"));
    assert!(r.reason.contains("turned this reset down"), "{}", r.reason);
}

// ---------------------------------------------------------------- one per pool (M1)

const CX: SubscriptionProvider = SubscriptionProvider::Codex;

/// One Codex Pro account that spent its week (back in 90h), holding a
/// Full reset, under $1/h of Codex use.
fn add_dry_codex(i: &mut PlannerInput) {
    let mut a = account("cx", "pro");
    a.provider = CX;
    i.accounts.push(a);
    let mut q = AccountQuota::new("cx", CX, now());
    for (kind, (used, h)) in [
        (BucketKind::FiveHour, (0.0, 3)),
        (BucketKind::SevenDay, (100.0, 90)),
    ] {
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(kind),
            used,
            Some(now() + Duration::hours(h)),
        ));
    }
    i.quotas.push(q);
    let mut g = full_reset("cx");
    g.id = "cx:full".into();
    g.provider = CX;
    g.label = "Full reset".into();
    g.clears = vec![GrantClears::FiveHour, GrantClears::SevenDay];
    g.restarts_week = true;
    i.grants.push(g);
    i.usage.extend((1..=168).map(|h| UsageRollup {
        hour: now() - Duration::hours(h),
        model: "gpt-6.1-terra".into(),
        target: "acct:elsewhere-cx".into(),
        requests: 1,
        api_equiv_usd: 1.0,
        ..Default::default()
    }));
    i.api_fallback_by_provider.insert(CX, false);
}

#[tokio::test]
async fn m1_each_pool_that_ran_out_gets_its_own_reset() {
    let mut i = all_blocked();
    add_dry_codex(&mut i);
    let p = plan(&i);
    assert_eq!(due_in(&p, "claude_code"), Some(gid("a").as_str()));
    assert_eq!(due_in(&p, "codex"), Some("cx:full"));
    assert_eq!(p.due_now.len(), 2, "{:?}", p.due_now);

    let (sched, mock, source) = scheduler(i.clone());
    let run = sched.run_once(now()).await.unwrap();
    let mut spent: Vec<String> = run.redemptions.iter().map(|r| r.grant_id.clone()).collect();
    spent.sort();
    assert_eq!(spent, vec![gid("a"), "cx:full".to_string()]);
    // Neither pool gets a second one before its account is looked at again.
    let mut after = i.clone();
    after
        .grants
        .retain(|g| g.account_id != "a" && g.account_id != "cx");
    *source.input.lock() = after;
    let run = sched.run_once(now() + Duration::seconds(20)).await.unwrap();
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    assert_eq!(mock.calls().len(), 2);
}

#[tokio::test]
async fn m1_a_reset_awaiting_its_recheck_never_holds_up_another_provider() {
    let (sched, mock, source) = scheduler(all_blocked());
    let run = sched.run_once(now()).await.unwrap();
    assert_eq!(run.redemptions[0].grant_id, gid("a"));
    // Claude's reset is not confirmed yet when Codex runs out: Codex's goes.
    let mut i = all_blocked();
    i.grants.retain(|g| g.account_id != "a");
    add_dry_codex(&mut i);
    *source.input.lock() = i;
    let run = sched.run_once(now() + Duration::seconds(20)).await.unwrap();
    let spent: Vec<&str> = run
        .redemptions
        .iter()
        .map(|r| r.grant_id.as_str())
        .collect();
    assert_eq!(spent, vec!["cx:full"], "{:?}", run.plan.due_now);
    assert_eq!(mock.calls(), vec![gid("a"), "cx:full".to_string()]);
}

// ---------------------------------------------------------------- restart (M3)

#[tokio::test]
async fn m3_a_restart_remembers_the_last_automatic_reset() {
    let db = Database::open_in_memory().unwrap();
    let i = all_blocked();
    let (sched, _, _) = scheduler_on(i.clone(), db.clone());
    let run = sched.run_once(now()).await.unwrap();
    assert_eq!(run.redemptions[0].grant_id, gid("a"));
    drop(sched);
    // Restarted before `a` was polled again: no second reset yet.
    let mut after = i.clone();
    after.grants.retain(|g| g.account_id != "a");
    let (sched, mock, _) = scheduler_on(after, db);
    let t = now() + Duration::seconds(5);
    let run = sched.run_once(t).await.unwrap();
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    // Two minutes on, `a` was still not read; after fifteen, `b` goes.
    let run = sched
        .run_once(t + Duration::seconds(jit::RECHECK_FLOOR_SECS))
        .await
        .unwrap();
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    let run = sched
        .run_once(t + Duration::seconds(jit::UNCLEAR_HOLD_MAX_SECS))
        .await
        .unwrap();
    assert_eq!(run.redemptions.len(), 1, "{:?}", run.plan.due_now);
    assert_eq!(run.redemptions[0].grant_id, gid("b"));
    assert_eq!(mock.calls(), vec![gid("b")]);
}

/// The input still lists the reset that was used: nothing is sent, and it is
/// no new reset to wait for.
#[tokio::test]
async fn a_used_reset_picked_again_starts_no_hold() {
    let i = all_blocked();
    let (sched, mock, _) = scheduler(i.clone());
    let run = sched.run_once(now()).await.unwrap();
    assert_eq!(run.redemptions[0].grant_id, gid("a"));
    let t = now() + Duration::seconds(jit::UNCLEAR_HOLD_MAX_SECS + 1);
    let run = sched.run_once(t).await.unwrap();
    assert_eq!(run.redemptions[0].grant_id, gid("a"));
    assert_eq!(mock.calls(), vec![gid("a")], "sent once");
    let mut view = i;
    sched.apply_holds(&mut view, t + Duration::seconds(1));
    assert!(view.awaiting_recheck.is_empty());
}

/// While the pool waits for `a` to be read, its next pick is planned for when
/// that ends at the latest, and the one after it later still.
#[tokio::test]
async fn the_next_in_line_waits_for_the_one_before_it() {
    let week = |hours: i64| (100.0, hours * 60);
    let i = pool(
        &[
            ("a", (0.0, 180), week(100), true),
            ("b", (0.0, 180), week(50), true),
            ("c", (0.0, 180), week(30), true),
        ],
        // More than one account serves within the hour.
        2000.0,
    );
    let (sched, _, source) = scheduler(i.clone());
    let run = sched.run_once(now()).await.unwrap();
    assert_eq!(run.redemptions[0].grant_id, gid("a"));
    let mut after = i;
    after.grants.retain(|g| g.account_id != "a");
    *source.input.lock() = after;
    let t = now() + Duration::seconds(200);
    let p = sched.preview(t).await.unwrap();
    let at = |id: &str| match rec(&p, &gid(id)).action {
        RecommendationAction::ScheduleAt(at) => at,
        ref other => panic!("{id}: {other:?}\n{}", describe(&p)),
    };
    let limit = now() + Duration::seconds(jit::UNCLEAR_HOLD_MAX_SECS);
    assert!((at("b") - limit).num_seconds().abs() < 5, "{}", at("b"));
    assert!(rec(&p, &gid("c")).reason.starts_with("Next in line"));
    assert_eq!(
        at("c"),
        at("b") + Duration::seconds(jit::RECHECK_FLOOR_SECS)
    );
}

// ---------------------------------------------------------------- an unclear answer (P2-A)

/// Every account's quota freshly polled at `t`.
fn polled(mut i: PlannerInput, t: DateTime<Utc>) -> PlannerInput {
    for q in &mut i.quotas {
        q.updated_at = t;
        q.buckets.iter_mut().for_each(|b| b.mark_read(t));
    }
    i
}

/// What the provider says a grant looks like now, and how often it was asked.
struct GrantCheck {
    grant: Option<BankedGrant>,
    asked: Mutex<usize>,
}

#[async_trait]
impl GrantStateProbe for GrantCheck {
    async fn current_grant(
        &self,
        _account: &AccountConfig,
        _grant_id: &str,
    ) -> pill_router_core::CoreResult<Option<BankedGrant>> {
        *self.asked.lock() += 1;
        Ok(self.grant.clone())
    }
}

/// A reset the router stopped in the middle of is still tried again once its
/// account was read: the provider is asked first, and it is sent only if it
/// never went through, under the same request id.
#[tokio::test]
async fn a_reset_cut_off_by_a_restart_is_checked_before_it_is_sent_again() {
    let status = pill_router_core::storage::RedemptionStatus::InFlight;
    for (grant, sent) in [(None, vec![]), (Some(full_reset("a")), vec![gid("a")])] {
        let db = Database::open_in_memory().unwrap();
        let id = format!("rdm_{}_1", gid("a"));
        db.insert_redemption(&id, &gid("a"), "a", "auto").unwrap();
        assert!(db.update_redemption(&id, status, "").unwrap());
        let source = Arc::new(Source {
            input: Mutex::new(all_blocked()),
            starts: Mutex::new(Vec::new()),
            fails: Mutex::new(false),
            before_read: Mutex::new(None),
        });
        let mock = redeemer();
        let check = Arc::new(GrantCheck {
            grant,
            asked: Mutex::new(0),
        });
        let exec = RedemptionExecutor::new(db.clone())
            .with_redeemer(CC, mock.clone())
            .with_probe(check.clone());
        let sched = AutoConsumeScheduler::new(source.clone(), Arc::new(exec), None);
        // Held past the two minutes of a confirmed reset, and by a reading
        // that still shows it out while the call may still have run.
        for secs in [0, 180, 300] {
            let t = now() + Duration::seconds(secs);
            *source.input.lock() = polled(all_blocked(), t);
            let run = sched.run_once(t).await.unwrap();
            assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
        }
        let t = now() + Duration::seconds(400);
        *source.input.lock() = polled(all_blocked(), t);
        let run = sched.run_once(t).await.unwrap();
        let ids: Vec<_> = run.redemptions.iter().map(|r| &r.request_id).collect();
        assert_eq!(ids, [&id]);
        assert_eq!(*check.asked.lock(), 1);
        assert_eq!(mock.calls(), sent);
        assert_eq!(db.list_redemptions(10).unwrap().len(), 1);
    }
}

#[tokio::test]
async fn p2_a_an_unclear_answer_holds_its_pools_until_a_real_poll() {
    let (sched, mock, source) = scheduler(all_blocked());
    mock.unclear.lock().push(gid("a"));
    let first = sched.run_once(now()).await.unwrap();
    assert_eq!(first.redemptions[0].grant_id, gid("a"));
    assert_eq!(
        first.redemptions[0].status,
        pill_router_core::storage::RedemptionStatus::Ambiguous
    );
    // No poll yet: past the 2-minute floor, nothing else goes. `a`'s
    // reset may have gone through.
    for secs in [120, 180] {
        let run = sched
            .run_once(now() + Duration::seconds(secs))
            .await
            .unwrap();
        assert!(
            run.redemptions.is_empty(),
            "+{secs}s: {:?}",
            run.redemptions
        );
        let r = rec(&run.plan, &gid("a"));
        assert!(
            r.reason.contains("gave no clear answer") && !r.reason.contains("turned"),
            "{}",
            r.reason
        );
        // The next pick, `b`, shows the real wait: `a`'s next quota check,
        // 15 minutes at the latest (O-3).
        let r = rec(&run.plan, &gid("b"));
        assert!(
            r.reason
                .contains("the provider gave no clear answer about the reset on `a`"),
            "{}",
            r.reason
        );
        let wait = r.scheduled_at.expect("scheduled") - now();
        assert!(
            wait >= Duration::minutes(15) && wait < Duration::minutes(16),
            "{wait:?}"
        );
    }
    // A poll that still shows `a` spent: it did not go through, so `b` goes.
    let t = now() + Duration::seconds(200);
    *source.input.lock() = polled(all_blocked(), t);
    let run = sched.run_once(t).await.unwrap();
    assert_eq!(run.redemptions.len(), 1, "{:?}", run.plan.due_now);
    assert_eq!(run.redemptions[0].grant_id, gid("b"));
    assert_eq!(mock.calls(), vec![gid("a"), gid("b")]);

    // A poll that shows `a` refilled: it went through, nothing more.
    let (sched, mock, source) = scheduler(all_blocked());
    mock.unclear.lock().push(gid("a"));
    sched.run_once(now()).await.unwrap();
    let mut i = all_blocked();
    i.quotas[0] = quota("a", (0.0, 300), (0.0, 7 * 24 * 60));
    *source.input.lock() = polled(i, t);
    let run = sched.run_once(t).await.unwrap();
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    assert_eq!(mock.calls(), vec![gid("a")]);
}

// ---------------------------------------------------------------- hardening (O-1, O-2, O-5)

#[tokio::test]
async fn o1_a_poll_stored_during_a_slow_unclear_call_does_not_release_the_hold() {
    let (sched, mock, source) = scheduler(all_blocked());
    mock.unclear.lock().push(gid("a"));
    *mock.delay.lock() = Some(std::time::Duration::from_millis(400));
    // While `a`'s call hangs, a poll of `a` taken before the reset landed
    // upstream is stored (100 ms into the pass).
    let polled_during_call = polled(all_blocked(), now() + Duration::milliseconds(100));
    let store = {
        let source = source.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            *source.input.lock() = polled_during_call;
        })
    };
    let first = sched.run_once(now()).await.unwrap();
    store.await.unwrap();
    assert_eq!(first.redemptions[0].grant_id, gid("a"));
    // That poll predates the end of the call: `a` stays held, so `b` waits.
    let run = sched.run_once(now() + Duration::seconds(5)).await.unwrap();
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    // Nor does a full one right after it: the provider may be late.
    let t = now() + Duration::seconds(30);
    *source.input.lock() = polled(all_blocked(), t);
    let run = sched.run_once(t).await.unwrap();
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    // A minute after the call ended, a full one releases it.
    let t = now() + Duration::seconds(60);
    *source.input.lock() = polled(all_blocked(), t);
    let run = sched.run_once(t).await.unwrap();
    assert_eq!(run.redemptions.len(), 1, "{:?}", run.plan.due_now);
    assert_eq!(run.redemptions[0].grant_id, gid("b"));
}

/// A pass that waited behind a redeem that timed out starts over a minute
/// late, one behind two resets that hung to their limits more than ten. The
/// reset spent after it still counts from when it ended.
#[tokio::test]
async fn o1_a_pass_over_a_minute_late_does_not_date_the_reset_early() {
    let two_hung = 2 * (GRANT_CHECK_MAX + REDEEM_CALL_MAX).as_secs() as i64;
    for late in [61, two_hung + 1] {
        let (sched, _, _) = scheduler(all_blocked());
        let mut i = all_blocked();
        let (a, g) = (i.accounts[0].clone(), i.grants[0].clone());
        sched.apply_holds(&mut i, Utc::now() - Duration::seconds(late));
        let r = sched.redeem_exclusive(&a, &g, "manual").await.unwrap();
        let ms = Duration::milliseconds(1);
        for (at, held) in [(r.updated_at - ms, true), (r.updated_at + ms, false)] {
            let mut i = all_blocked();
            i.quotas[0] = reset_but_signed_out("a");
            let mut i = polled(i, at);
            sched.apply_holds(&mut i, Utc::now());
            let waits = i.awaiting_recheck.contains_key("a");
            assert_eq!(waits, held, "{late}s late: {}", at - r.updated_at);
        }
    }
}

/// While the provider works on a reset, the plan says it is under way. Only
/// once the call ended without an answer, or cannot run any more, does it say
/// there was none.
#[tokio::test(start_paused = true)]
async fn a_reset_under_way_is_not_called_unclear() {
    let i = all_blocked();
    let at = |secs| now() + Duration::seconds(secs);
    let slow = |id| {
        let (sched, mock, _) = scheduler(all_blocked());
        mock.unclear.lock().push(gid(id));
        *mock.delay.lock() = Some(std::time::Duration::from_secs(60));
        (sched, mock)
    };
    let sent = async |mock: &Redeemer| {
        while mock.calls().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    };
    // What the next pick, `a`, says.
    let told = async |sched: &AutoConsumeScheduler, secs| {
        let p = sched.preview(at(secs)).await.unwrap();
        assert_eq!(due(&p), None);
        rec(&p, &gid("a")).reason.clone()
    };

    // `c` is reset by hand.
    let (c, g) = (i.accounts[2].clone(), i.grants[2].clone());
    assert_eq!((c.id.as_str(), g.account_id.as_str()), ("c", "c"));
    let (sched, mock) = slow("c");
    sched.preview(now()).await.unwrap();
    let view = async {
        sent(&mock).await;
        told(&sched, 1).await
    };
    let (_, reason) = tokio::join!(sched.redeem_exclusive(&c, &g, "manual"), view);
    assert!(
        reason.contains("a reset on `c` is under way") && reason.contains("this account goes"),
        "{reason}"
    );
    assert!(!reason.contains("answer"), "{reason}");
    let reason = told(&sched, 2).await;
    assert!(
        reason.contains("gave no clear answer about the reset on `c`"),
        "{reason}"
    );

    // `a` itself, cut off: nobody sees it end. It may run on until its time
    // is up.
    let (a, g) = (i.accounts[0].clone(), i.grants[0].clone());
    let (sched, mock) = slow("a");
    sched.preview(now()).await.unwrap();
    tokio::select! {
        _ = sched.redeem_exclusive(&a, &g, "manual") => panic!("not answered yet"),
        _ = sent(&mock) => {}
    }
    // The first look dates the call from the ledger, by this test's clock.
    sched.preview(now()).await.unwrap();
    let limit = REDEEM_CALL_MAX.as_secs() as i64;
    let (before, after) = (limit - 30, limit + 30);
    let reason = told(&sched, before).await;
    assert!(
        reason.contains("a reset on `a` may still be under way") && !reason.contains("answer"),
        "{reason}"
    );
    let reason = told(&sched, after).await;
    assert!(
        reason.contains("gave no clear answer about the reset on `a`"),
        "{reason}"
    );
    // The views' cached plan does not outlive the change.
    let signed = |secs| sched.hold_signature(&i.quotas, &i.active_locks, at(secs));
    assert_eq!(signed(1), signed(before));
    assert_ne!(signed(before), signed(after));
}

#[tokio::test]
async fn o2_a_manual_spend_after_a_pass_holds_its_pools_at_once() {
    // A pass while `c` still serves: nothing to do.
    let serving = pool(
        &[
            ("a", (0.0, 180), (100.0, 100 * 60), true),
            ("b", (0.0, 180), (100.0, 30 * 60), true),
            ("c", (0.0, 180), (40.0, 120 * 60), true),
        ],
        3.0,
    );
    let (sched, mock, source) = scheduler(serving);
    assert!(sched.run_once(now()).await.unwrap().redemptions.is_empty());
    // `c` runs dry and the operator spends its reset by hand.
    let i = all_blocked();
    let c = i.accounts.iter().find(|a| a.id == "c").unwrap().clone();
    let g = i
        .grants
        .iter()
        .find(|g| g.account_id == "c")
        .unwrap()
        .clone();
    sched.redeem_exclusive(&c, &g, "manual").await.unwrap();
    let mut after = all_blocked();
    after.grants.retain(|g| g.account_id != "c");
    *source.input.lock() = after.clone();
    // The next pass sees the pool out on stale readings: it waits for `c`.
    let t = now() + Duration::seconds(5);
    let run = sched.run_once(t).await.unwrap();
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    // `c` re-polled, and signed out since: `a` goes.
    let t2 = now() + Duration::seconds(30);
    after.quotas[2] = reset_but_signed_out("c");
    *source.input.lock() = polled(after, t2);
    let run = sched.run_once(t2).await.unwrap();
    assert_eq!(run.redemptions.len(), 1, "{:?}", run.plan.due_now);
    assert_eq!(run.redemptions[0].grant_id, gid("a"));
    assert_eq!(mock.calls(), vec![gid("c"), gid("a")]);
}

#[tokio::test]
async fn o5_a_restart_keeps_an_unclear_hold_for_fifteen_minutes() {
    let db = Database::open_in_memory().unwrap();
    let (sched, mock, _) = scheduler_on(all_blocked(), db.clone());
    mock.unclear.lock().push(gid("a"));
    let run = sched.run_once(now()).await.unwrap();
    assert_eq!(
        run.redemptions[0].status,
        pill_router_core::storage::RedemptionStatus::Ambiguous
    );
    drop(sched);
    // Restarted, `a` never polled: no reset past the 2-minute floor...
    let (sched, mock, _) = scheduler_on(all_blocked(), db);
    let t = now() + Duration::seconds(5);
    for secs in [0, 180, 14 * 60] {
        let run = sched.run_once(t + Duration::seconds(secs)).await.unwrap();
        assert!(
            run.redemptions.is_empty(),
            "+{secs}s: {:?}",
            run.redemptions
        );
    }
    // ...until the 15-minute cap: then `b` goes (`a`'s grant stays out).
    let run = sched
        .run_once(t + Duration::seconds(jit::UNCLEAR_HOLD_MAX_SECS + 1))
        .await
        .unwrap();
    assert_eq!(run.redemptions.len(), 1, "{:?}", run.plan.due_now);
    assert_eq!(run.redemptions[0].grant_id, gid("b"));
    assert_eq!(mock.calls(), vec![gid("b")]);
}

// ---------------------------------------------------------------- a try that sent nothing

const REJECTED: storage::RedemptionStatus = storage::RedemptionStatus::Rejected;
const UNCLEAR: storage::RedemptionStatus = storage::RedemptionStatus::Ambiguous;

/// Resets that cannot be sent hold nothing back, however many come first:
/// each is tried once, then the working one goes. After a restart too.
#[tokio::test]
async fn resets_that_cannot_be_sent_never_hold_up_a_working_one() {
    // Two on one account, then one each on two accounts.
    let mut two = all_blocked();
    let mut second = full_reset("a");
    second.id = "a:second".into();
    two.grants.push(second);
    let one_account = (two, vec![gid("a"), "a:second".into()], gid("b"));
    let two_accounts = (all_blocked(), vec![gid("a"), gid("b")], gid("c"));
    for (input, broken, works) in [one_account, two_accounts] {
        for restarts in [false, true] {
            let db = Database::open_in_memory().unwrap();
            let start = || {
                let (sched, mock, _) = scheduler_on(input.clone(), db.clone());
                *mock.unsent.lock() = broken.clone();
                sched
            };
            let mut sched = start();
            let mut tried = Vec::new();
            for pass in 0..3 {
                let t = now() + Duration::seconds(15 * pass);
                let run = sched.run_once(t).await.unwrap();
                assert_eq!(run.redemptions.len(), 1, "{:?}", run.plan.due_now);
                let r = &run.redemptions[0];
                let want = if r.grant_id == works {
                    storage::RedemptionStatus::Redeemed
                } else {
                    REJECTED
                };
                assert_eq!(r.status, want, "{}", r.grant_id);
                tried.push(r.grant_id.clone());
                if restarts {
                    drop(sched);
                    sched = start();
                }
            }
            assert_eq!(tried.pop(), Some(works.clone()), "restarts: {restarts}");
            tried.sort();
            assert_eq!(tried, broken);
        }
    }
}

/// A reset that cannot be sent goes exactly like one the provider turns
/// down: the same picks, holds and rows, pass by pass, after restarts too.
/// Only the words differ.
#[tokio::test]
async fn an_unsent_reset_differs_from_a_refused_one_only_in_words() {
    const REFUSED: &str = "Not used: the provider turned this reset down in the last 30 minutes, so it is left out for now.";
    const UNSENT: &str = "Not used: this reset could not be sent to the provider in the last 30 minutes, so it is left out for now.";
    let signed_out = |id| {
        format!(
            "Not used: this reset could not be sent in the last 30 minutes because `{id}` needed a new sign-in, so it is left out for now."
        )
    };
    type Broken = fn(&Redeemer) -> &Mutex<Vec<String>>;
    // What each pass did and left behind, and what its plan said of `a`.
    let passes = async |broken: Broken, restarts: bool| {
        let db = Database::open_in_memory().unwrap();
        let start = || {
            let (sched, mock, _) = scheduler_on(all_blocked(), db.clone());
            *broken(&mock).lock() = vec![gid("a"), gid("b")];
            (sched, mock)
        };
        let (mut sched, mut mock) = start();
        let (mut told, mut seen) = (Vec::new(), Vec::new());
        for pass in 0..5 {
            let t = now() + Duration::seconds(15 * pass);
            let mut plan = sched.run_once(t).await.unwrap().plan;
            for r in &mut plan.recommendations {
                if r.grant_id == gid("a") {
                    told.push(r.reason.clone());
                }
                for unsent in [UNSENT, &signed_out("a"), &signed_out("b")] {
                    r.reason = r.reason.replace(unsent, REFUSED);
                }
                // The wait after a reset counts from when its call ended, by
                // the wall clock: a few milliseconds more or less each run.
                if let Some(at) = &mut r.scheduled_at {
                    *at = at.duration_trunc(Duration::minutes(1)).unwrap();
                }
                if let RecommendationAction::ScheduleAt(at) = &mut r.action {
                    *at = at.duration_trunc(Duration::minutes(1)).unwrap();
                }
            }
            let rows = db.list_redemptions(10).unwrap().into_iter();
            let rows: Vec<_> = rows
                .map(|r| (r.request_id, r.grant_id, r.status, r.attempts, r.trigger))
                .collect();
            let ledger = ledger_holds(&db).unwrap();
            let refused: Vec<String> = ledger.refused.into_keys().collect();
            let held: Vec<(String, bool, bool)> = ledger
                .recent
                .into_iter()
                .map(|s| (s.request_id, s.unclear, s.open))
                .collect();
            let mut after = all_blocked();
            sched.apply_holds(&mut after, t);
            let waits: Vec<String> = after.awaiting_recheck.into_keys().collect();
            seen.push((
                plan,
                rows,
                (refused, held, ledger.rejected, waits),
                mock.calls(),
            ));
            if restarts {
                (sched, mock) = start();
            }
        }
        (told, seen)
    };
    for restarts in [false, true] {
        let refused = passes(|m| &m.reject, restarts).await;
        // Pass 1 picks `a`; the next ones say why it is left out.
        assert_eq!(refused.0[1], REFUSED);
        let others: [(Broken, String); 3] = [
            (|m| &m.unsent, UNSENT.into()),
            (|m| &m.signed_out, signed_out("a")),
            (|m| &m.refuse, REFUSED.into()),
        ];
        for (broken, says) in others {
            let other = passes(broken, restarts).await;
            assert_eq!(other.0[1], says);
            assert_eq!(refused.1.len(), other.1.len());
            for (pass, (r, o)) in refused.1.iter().zip(&other.1).enumerate() {
                let which = format!("{says} pass {pass}, restarts: {restarts}");
                assert_eq!((&r.1, &r.2, &r.3), (&o.1, &o.2, &o.3), "{which}");
                assert_eq!(r.0.recommendations, o.0.recommendations, "{which}");
                assert!(r.0 == o.0, "{which}: the rest of the plan");
            }
            assert_eq!(other.1.last().unwrap().1.len(), 3, "a, b, then c");
        }
    }
}

/// The plan's word on a reset, before and after a restart: turned down, never
/// sent, or tried again to no avail after a try without a clear answer.
#[tokio::test]
async fn the_plan_tells_an_unsent_reset_from_a_refused_and_an_unclear_one() {
    let i = all_blocked();
    let (a, g) = (i.accounts[0].clone(), i.grants[0].clone());
    let down = "turned this reset down";
    let unsent = "could not be sent to the provider";
    let signed_out = "because `a` needed a new sign-in";
    let unclear = "Not used again yet: the provider gave no clear answer when this reset was tried, so this waits for `a`'s quota to show whether it went through.";
    // The tries, the plan's word, then what the row says of the last try: not
    // sent, sign-in needed, and whether an earlier one may have gone through.
    let cases = [
        (["reject"].as_slice(), down, (false, false, false)),
        (&["refuse"], down, (false, false, false)),
        (&["unsent"], unsent, (true, false, false)),
        (&["signed_out"], signed_out, (true, true, false)),
        (&["unclear", "unsent"], unclear, (true, false, true)),
        (&["unclear", "signed_out"], unclear, (true, true, true)),
        (&["unclear", "refuse"], unclear, (false, false, true)),
        // Only the last try counts, and the provider's no settles the row.
        (
            &["unclear", "signed_out", "refuse"],
            unclear,
            (false, false, true),
        ),
        (
            &["unclear", "refuse", "reject"],
            down,
            (false, false, false),
        ),
    ];
    for (tries, says, want) in cases {
        let db = Database::open_in_memory().unwrap();
        let (sched, mock, _) = scheduler_on(i.clone(), db.clone());
        sched.preview(now()).await.unwrap();
        for how in tries {
            for (name, list) in [
                ("reject", &mock.reject),
                ("unclear", &mock.unclear),
                ("unsent", &mock.unsent),
                ("signed_out", &mock.signed_out),
                ("refuse", &mock.refuse),
            ] {
                *list.lock() = Vec::from_iter((name == *how).then(|| gid("a")));
            }
            sched.redeem_exclusive(&a, &g, "manual").await.unwrap();
        }
        let row = db.list_redemptions(10).unwrap().remove(0);
        let last = LastTry::of(&row);
        let got = (
            last.not_sent,
            last.sign_in_needed,
            last.earlier_try_at.is_some(),
        );
        assert_eq!(got, want, "{tries:?}");
        let (restarted, _, _) = scheduler_on(i.clone(), db.clone());
        for s in [&sched, &restarted] {
            let p = s.preview(now()).await.unwrap();
            let reason = &rec(&p, &gid("a")).reason;
            assert!(reason.contains(says), "{tries:?}: {reason}");
            assert!(!reason.contains("not sent:"), "{reason}");
            assert!(!reason.contains("HTTP"), "{reason}");
        }
    }
}

/// The views' cached plan is planned afresh when a hold only turns out to be
/// known from the ledger alone: the plan may word it differently.
#[tokio::test]
async fn the_view_cache_key_tells_a_hold_from_the_ledger_apart() {
    // The wall clock, so that both schedulers date the hold alike.
    let t = Utc::now();
    let mut i = PlannerInput::new(t);
    i.accounts.push(account("a", "pro"));
    let (a, g) = (i.accounts[0].clone(), full_reset("a"));
    let db = Database::open_in_memory().unwrap();
    let (own, mock, _) = scheduler_on(i.clone(), db.clone());
    own.preview(t).await.unwrap();
    mock.unclear.lock().push(gid("a"));
    own.redeem_exclusive(&a, &g, "manual").await.unwrap();
    let (restarted, _, _) = scheduler_on(i.clone(), db);
    let seen = |s: &AutoConsumeScheduler| {
        let mut i = i.clone();
        s.apply_holds(&mut i, t);
        let hold = i.awaiting_recheck["a"];
        (hold, s.hold_signature(&i.quotas, &i.active_locks, t))
    };
    let ((own, own_key), (ledger, ledger_key)) = (seen(&own), seen(&restarted));
    assert!(!own.from_ledger && ledger.from_ledger);
    // Nothing else differs.
    let from_ledger = true;
    assert_eq!(RecheckHold { from_ledger, ..own }, ledger);
    assert_ne!(own_key, ledger_key);
}

/// An unfinished try this process only knows from the ledger may have been
/// cut off with the process that made it.
#[tokio::test]
async fn an_unfinished_reset_from_the_ledger_may_still_be_under_way() {
    let db = Database::open_in_memory().unwrap();
    let id = format!("rdm_{}_1", gid("c"));
    db.insert_redemption(&id, &gid("c"), "c", "auto").unwrap();
    db.update_redemption(&id, storage::RedemptionStatus::InFlight, "")
        .unwrap();
    let (sched, _, _) = scheduler_on(all_blocked(), db);
    let p = sched.preview(now()).await.unwrap();
    let reason = &rec(&p, &gid("a")).reason;
    assert!(
        reason.contains("a reset on `c` may still be under way; if"),
        "{reason}"
    );
}

/// Date the last change of the only row in `db` this long ago.
fn age_row(db: &Database, ago: Duration) {
    let at = (Utc::now() - ago).to_rfc3339();
    let n = db.with(|c| c.execute("UPDATE redemptions SET updated_at=?1", [at]));
    assert_eq!(n.unwrap(), 1);
}

/// What the ledger holds `a` by. How often it was tried is left out.
fn held_by(db: &Database) -> Option<RecentSpend> {
    let mut recent = ledger_holds(db).unwrap().recent;
    assert!(recent.len() <= 1, "{recent:?}");
    recent.pop().map(|s| RecentSpend { attempts: 0, ..s })
}

/// An unclear reset, then tries of it that change nothing: the first hold ends
/// when it would have, and the request id stays.
#[tokio::test]
async fn tries_that_change_nothing_leave_an_unclear_ones_hold_alone() {
    let minutes = |m| now() + Duration::minutes(m);
    let i = all_blocked();
    let (a, g) = (i.accounts[0].clone(), i.grants[0].clone());
    let db = Database::open_in_memory().unwrap();
    let (sched, mock, _) = scheduler_on(i, db.clone());
    mock.unclear.lock().push(gid("a"));
    let first = sched.run_once(now()).await.unwrap().redemptions.remove(0);
    assert_eq!((&first.grant_id, first.status), (&gid("a"), UNCLEAR));
    let held = held_by(&db);
    assert!(held.is_some());
    mock.unclear.lock().clear();
    // Not sent, the sign-in refused, then turned away.
    for (m, list, says) in [
        (5, &mock.unsent, "] not sent: no token"),
        (9, &mock.signed_out, "] not sent: sign-in needed: no token"),
        (14, &mock.refuse, "] HTTP 403"),
    ] {
        for l in [&mock.unsent, &mock.signed_out, &mock.refuse] {
            l.lock().clear();
        }
        list.lock().push(gid("a"));
        let run = sched.run_once(minutes(m)).await.unwrap();
        assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
        let r = sched.redeem_exclusive(&a, &g, "manual").await.unwrap();
        assert_eq!((&r.request_id, r.status), (&first.request_id, UNCLEAR));
        assert!(r.detail.ends_with(says), "{}", r.detail);
        assert_eq!(held_by(&db), held, "+{m} min");
    }
    let run = sched.run_once(minutes(14)).await.unwrap();
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    // Its 15 minutes are up: `b` goes, while `a`'s grant stays out.
    let t = minutes(15) + Duration::seconds(5);
    let run = sched.run_once(t).await.unwrap();
    assert_eq!(run.redemptions.len(), 1, "{:?}", run.plan.due_now);
    assert_eq!(run.redemptions[0].grant_id, gid("b"));
    assert_eq!(db.list_redemptions(10).unwrap().len(), 2);
}

/// The same across a restart, for a reset without a clear answer and one the
/// router stopped in the middle of.
#[tokio::test]
async fn an_unclear_ones_hold_survives_a_restart_after_tries_that_sent_nothing() {
    let i = all_blocked();
    let (a, g) = (i.accounts[0].clone(), i.grants[0].clone());
    for status in [UNCLEAR, storage::RedemptionStatus::InFlight] {
        let db = Database::open_in_memory().unwrap();
        let id = format!("rdm_{}_1", gid("a"));
        db.insert_redemption(&id, &gid("a"), "a", "auto").unwrap();
        db.update_redemption(&id, status, "").unwrap();
        age_row(&db, Duration::minutes(10));
        let held = held_by(&db);
        assert!(held.is_some());
        for _ in 0..2 {
            let (sched, mock, _) = scheduler_on(i.clone(), db.clone());
            mock.unsent.lock().push(gid("a"));
            let r = sched.redeem_exclusive(&a, &g, "manual").await.unwrap();
            assert_eq!((&r.request_id, r.status), (&id, UNCLEAR));
            assert_eq!(held_by(&db), held, "{status:?}");
        }
        if status != UNCLEAR {
            // Counted from the start of each process, as without the tries.
            continue;
        }
        let (sched, _, _) = scheduler_on(i.clone(), db.clone());
        for m in [0, 4] {
            let run = sched.run_once(now() + Duration::minutes(m)).await.unwrap();
            assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
        }
        let t = now() + Duration::seconds(5 * 60 + 5);
        let run = sched.run_once(t).await.unwrap();
        assert_eq!(run.redemptions[0].grant_id, gid("b"));
    }
}

/// The grant's own cooldown does start over with a try that sent nothing.
#[tokio::test]
async fn a_try_that_sent_nothing_starts_its_grants_cooldown_over() {
    let i = all_blocked();
    let (a, g) = (i.accounts[0].clone(), i.grants[0].clone());
    let db = Database::open_in_memory().unwrap();
    let id = format!("rdm_{}_1", gid("a"));
    db.insert_redemption(&id, &gid("a"), "a", "auto").unwrap();
    db.update_redemption(&id, UNCLEAR, "").unwrap();
    age_row(&db, Duration::minutes(jit::REFUSED_COOLDOWN_MINUTES + 10));
    assert!(ledger_holds(&db).unwrap().refused.is_empty());
    let (sched, mock, _) = scheduler_on(i, db.clone());
    mock.unsent.lock().push(gid("a"));
    sched.redeem_exclusive(&a, &g, "manual").await.unwrap();
    let ledger = ledger_holds(&db).unwrap();
    assert!(ledger.refused.contains_key(&gid("a")));
    assert_eq!(ledger.recent, []);
    // Nothing holds the pool: `b` goes at once.
    let run = sched.run_once(now()).await.unwrap();
    assert_eq!(run.redemptions[0].grant_id, gid("b"));
}

// ---------------------------------------------------------------- J4 before borrowing (M-b)

/// `q` with a scoped Fable lane at `pct`, refilling in `hours`.
fn with_fable(mut q: AccountQuota, pct: f64, hours: i64) -> AccountQuota {
    let mut fable = QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
        pct,
        Some(now() + Duration::hours(hours)),
    );
    fable.allowance_of_weekly = Some(0.5);
    q.upsert_bucket(fable);
    q
}

/// A Fable launch reset on `acct` that clears its 5h window and Fable week.
fn fable_reset(acct: &str) -> BankedGrant {
    let mut g = full_reset(acct);
    g.id = fable_gid(acct);
    g.label = "New model launch: one Fable reset".into();
    g.scope = GrantScope::Scoped("fable".into());
    g.clears = vec![GrantClears::FiveHour, GrantClears::ScopedWeekly];
    g
}

/// `usd_per_hour` of Fable use over the last week, on no account here.
fn fable_usage(usd_per_hour: f64) -> Vec<UsageRollup> {
    (1..=168)
        .map(|h| UsageRollup {
            hour: now() - Duration::hours(h),
            model: "claude-fable-5-2".into(),
            target: "acct:elsewhere".into(),
            requests: 1,
            api_equiv_usd: usd_per_hour,
            ..Default::default()
        })
        .collect()
}

#[test]
fn m_b_a_weekly_block_goes_before_a_pools_own_five_hour_grant() {
    // Fable is out: `p`'s Fable week is spent (back in 100h), `q` is held
    // only by its 5h window (back in 3h). `p` holds a full reset (borrowed
    // from the whole provider), `q` its own Fable reset. J4: the weekly
    // block first, so `p`.
    let mut i = PlannerInput::new(now());
    i.accounts.push(account("p", "pro"));
    i.quotas.push(with_fable(
        quota("p", (0.0, 180), (40.0, 130 * 60)),
        100.0,
        100,
    ));
    i.grants.push(full_reset("p"));
    i.accounts.push(account("q", "pro"));
    i.quotas.push(with_fable(
        quota("q", (100.0, 180), (40.0, 130 * 60)),
        0.0,
        130,
    ));
    i.grants.push(fable_reset("q"));
    i.usage = fable_usage(2.0);
    i.api_fallback_by_provider.insert(CC, false);
    let p = plan(&i);
    assert_eq!(
        due_in(&p, "claude_code:fable"),
        Some(gid("p").as_str()),
        "{}",
        describe(&p)
    );
}

// ---------------------------------------------------------------- a cooling endpoint (M-c)

#[tokio::test]
async fn m_c_a_cooling_endpoint_holds_its_pools_and_logs_nothing() {
    let (sched, mock, _) = scheduler(all_blocked());
    *mock.cooling.lock() = Some(std::time::Duration::from_secs(6 * 3600));
    for secs in [0, 15, 30] {
        let run = sched
            .run_once(now() + Duration::seconds(secs))
            .await
            .unwrap();
        assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
        assert!(run.plan.due_now.is_empty(), "{:?}", run.plan.due_now);
        let r = rec(&run.plan, &gid("a"));
        assert!(
            r.reason.contains("reset service is unavailable until"),
            "{}",
            r.reason
        );
    }
    assert!(mock.calls().is_empty());
    assert!(
        sched
            .executor()
            .db()
            .list_redemptions(10)
            .unwrap()
            .is_empty(),
        "no attempt rows while cooling down"
    );
    // The endpoint is back: the pick goes.
    *mock.cooling.lock() = None;
    let run = sched.run_once(now() + Duration::seconds(45)).await.unwrap();
    assert_eq!(run.redemptions.len(), 1);
    assert_eq!(run.redemptions[0].grant_id, gid("a"));
}

// ---------------------------------------------------------------- a manual spend (M-d)

#[tokio::test]
async fn m_d_a_manual_spend_holds_its_pools_until_the_recheck() {
    let manual_on_c = || async {
        let (sched, mock, source) = scheduler(all_blocked());
        let i = all_blocked();
        let c = i.accounts.iter().find(|a| a.id == "c").unwrap().clone();
        let g = i
            .grants
            .iter()
            .find(|g| g.account_id == "c")
            .unwrap()
            .clone();
        sched.redeem_exclusive(&c, &g, "manual").await.unwrap();
        let mut after = all_blocked();
        after.grants.retain(|g| g.account_id != "c");
        *source.input.lock() = after.clone();
        (sched, mock, source, after)
    };
    // Not polled again: no automatic spend, through the floor's end.
    let (sched, mock, source, mut after) = manual_on_c().await;
    let t = now() + Duration::seconds(1);
    let run = sched.run_once(t).await.unwrap();
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    // `c` re-polled, and signed out since: `a` goes.
    let t2 = t + Duration::seconds(30);
    after.quotas[2] = reset_but_signed_out("c");
    *source.input.lock() = polled(after, t2);
    let run = sched.run_once(t2).await.unwrap();
    assert_eq!(run.redemptions.len(), 1, "{:?}", run.plan.due_now);
    assert_eq!(run.redemptions[0].grant_id, gid("a"));
    assert_eq!(mock.calls(), vec![gid("c"), gid("a")]);

    // Never re-polled: `a` goes once the time limit has passed.
    let (sched, mock, _, _) = manual_on_c().await;
    let run = sched.run_once(t).await.unwrap();
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    let run = sched
        .run_once(t + Duration::seconds(jit::UNCLEAR_HOLD_MAX_SECS + 1))
        .await
        .unwrap();
    assert_eq!(run.redemptions.len(), 1, "{:?}", run.plan.due_now);
    assert_eq!(mock.calls(), vec![gid("c"), gid("a")]);
}

// ---------------------------------------------------------------- a disabled account

/// `i` once `a` is turned on or off, and its used reset is gone.
fn with_a_enabled(mut i: PlannerInput, enabled: bool) -> PlannerInput {
    i.accounts[0].enabled = enabled;
    i.grants.retain(|g| g.account_id != "a");
    i
}

/// Whether what the plan says of the other accounts' resets names `a`.
fn names_a(p: &ResetPlan) -> bool {
    p.recommendations
        .iter()
        .any(|r| r.account_id != "a" && r.reason.contains("`a`"))
}

/// Nobody reads a disabled account's quota, and it serves nothing: a reset on
/// it by hand, or one without a clear answer, holds nobody up.
#[tokio::test]
async fn a_reset_on_a_disabled_account_holds_no_pool() {
    for unclear in [false, true] {
        let i = with_a_enabled(all_blocked(), false);
        let (sched, mock, _) = scheduler(i.clone());
        if unclear {
            mock.unclear.lock().push(gid("a"));
        }
        let r = sched
            .redeem_exclusive(&i.accounts[0], &full_reset("a"), "manual")
            .await
            .unwrap();
        assert_eq!(r.status == UNCLEAR, unclear);
        let t = now() + Duration::seconds(5);
        let run = sched.run_once(t).await.unwrap();
        assert_eq!(mock.calls(), [gid("a"), gid("b")], "unclear: {unclear}");
        assert!(!names_a(&run.plan), "{}", describe(&run.plan));
        let b = rec(&run.plan, &gid("b"));
        assert_eq!(b.action, RecommendationAction::SpendNow);
        // The hold itself is still there.
        let mut view = i;
        sched.apply_holds(&mut view, t);
        assert!(view.awaiting_recheck.contains_key("a"));
    }
}

#[tokio::test]
async fn an_account_disabled_after_its_automatic_reset_holds_no_pool() {
    let (sched, mock, source) = scheduler(all_blocked());
    sched.run_once(now()).await.unwrap();
    *source.input.lock() = with_a_enabled(all_blocked(), true);
    let run = sched.run_once(now() + Duration::seconds(5)).await.unwrap();
    assert!(run.redemptions.is_empty() && names_a(&run.plan));
    *source.input.lock() = with_a_enabled(all_blocked(), false);
    let run = sched.run_once(now() + Duration::seconds(10)).await.unwrap();
    assert!(!names_a(&run.plan), "{}", describe(&run.plan));
    assert_eq!(mock.calls(), [gid("a"), gid("b")]);
}

/// Its numbers are still those from before the reset: the pool waits again,
/// until the account is read or its time is up.
#[tokio::test]
async fn an_account_enabled_again_holds_its_pools_until_it_is_read() {
    let (sched, _, source) = scheduler(all_blocked());
    sched.run_once(now()).await.unwrap();
    let at = |secs| now() + Duration::seconds(secs);
    let plan_of = async |i: PlannerInput, secs| {
        *source.input.lock() = i;
        sched.preview(at(secs)).await.unwrap()
    };
    let b = gid("b");
    let off = with_a_enabled(all_blocked(), false);
    let on = with_a_enabled(all_blocked(), true);
    for secs in [1, 179] {
        assert_eq!(due(&plan_of(off.clone(), secs).await), Some(b.as_str()));
    }
    for secs in [180, jit::UNCLEAR_HOLD_MAX_SECS - 1] {
        let p = plan_of(on.clone(), secs).await;
        assert_eq!(due(&p), None, "+{secs}s");
        assert!(names_a(&p), "{}", describe(&p));
    }
    // Read, it holds nothing any more. Set to rest, so that the pool is out
    // all the same.
    let mut read = on.clone();
    read.quotas[0] = quota("a", (0.0, 300), (0.0, 7 * 24 * 60));
    read.routing_priorities.insert("a".into(), REST);
    let p = plan_of(read.clone(), 200).await;
    assert_eq!(due(&p), None, "not read since the reset");
    let p = plan_of(polled(read, at(190)), 200).await;
    assert_eq!(due(&p), Some(b.as_str()), "{}", describe(&p));
    // Never read, its time ends 15 minutes after the reset.
    let p = plan_of(on, jit::UNCLEAR_HOLD_MAX_SECS + 1).await;
    assert_eq!(due(&p), Some(b.as_str()), "{}", describe(&p));
}

/// Only a disabled account is passed over. One that serves nothing for
/// another reason is still read, so its reset is waited for.
#[tokio::test]
async fn an_account_out_for_another_reason_still_holds_its_pools() {
    type Out = fn(&mut PlannerInput);
    let cases: [(&str, Out); 6] = [
        ("not read yet", |_| {}),
        ("resting", |i| {
            i.routing_priorities.insert("a".into(), REST);
        }),
        ("signed out", |i| i.quotas[0].needs_signin = true),
        ("locked", |i| {
            i.active_locks
                .insert("a".into(), now() + Duration::hours(9));
        }),
        ("health", |i| {
            i.health_excluded.insert("a".into());
        }),
        ("health, as the router reports it", kept_out_by_health),
    ];
    for unclear in [false, true] {
        for (why, out) in cases {
            let (sched, mock, source) = scheduler(all_blocked());
            if unclear {
                mock.unclear.lock().push(gid("a"));
            }
            sched.run_once(now()).await.unwrap();
            let mut i = with_a_enabled(all_blocked(), true);
            out(&mut i);
            *source.input.lock() = i;
            let run = sched.run_once(now() + Duration::seconds(60)).await.unwrap();
            let why = format!("{why}, unclear: {unclear}");
            assert!(names_a(&run.plan), "{why}: {}", describe(&run.plan));
            assert_eq!(mock.calls(), [gid("a")], "{why}");
        }
    }
}

/// `a` as the router reports an account that health keeps out: excluded, and
/// locked until its next check.
fn kept_out_by_health(i: &mut PlannerInput) {
    i.health_excluded.insert("a".into());
    let next_check = now() + Duration::hours(1);
    i.active_locks.insert("a".into(), next_check);
}

/// Health keeps `a` out after an unclear answer. A reading that shows room
/// does not end the wait, since `a` still serves nothing; one that shows a
/// full week does, once the provider had time to show the reset.
#[tokio::test]
async fn an_account_kept_out_by_health_is_judged_like_a_locked_one() {
    use BucketKind::{FiveHour, SevenDay};
    let (sched, mock, _) = scheduler(all_blocked());
    mock.unclear.lock().push(gid("a"));
    sched.run_once(now()).await.unwrap();
    let ended = ended(&sched);
    let held = |week, ms| {
        let t = ended + Duration::milliseconds(ms);
        let mut i = a_read(&[(FiveHour, 0.0), (SevenDay, week)], false, t);
        kept_out_by_health(&mut i);
        holds_a(&sched, i, t)
    };
    let limit = jit::UNCLEAR_HOLD_MAX_SECS * 1000;
    assert!(held(0.0, 60_000) && held(0.0, limit - 1000));
    assert!(held(100.0, 44_000) && !held(100.0, 45_001));
    assert!(!held(0.0, limit + 1));
}

// ---------------------------------------------------------------- a lock after an unclear answer

/// When `a`'s reset, the only one so far, ended by the pass clock.
fn ended(sched: &AutoConsumeScheduler) -> DateTime<Utc> {
    let mut i = all_blocked();
    sched.apply_holds(&mut i, now());
    i.awaiting_recheck["a"].until - Duration::seconds(jit::UNCLEAR_HOLD_MAX_SECS)
}

/// `a` read at `t` with `windows`, hard locked or not.
fn a_read(windows: &[(BucketKind, f64)], locked: bool, t: DateTime<Utc>) -> PlannerInput {
    let mut i = all_blocked();
    let mut q = AccountQuota::new("a", CC, now());
    for (kind, used) in windows {
        let key = match kind {
            BucketKind::ScopedWeekly => BucketKey::scoped(*kind, "fable"),
            _ => BucketKey::new(*kind),
        };
        let refills = now() + Duration::hours(100);
        q.upsert_bucket(QuotaBucket::new(key, *used, Some(refills)));
    }
    i.quotas[0] = q;
    if locked {
        let until = now() + Duration::hours(100);
        i.active_locks.insert("a".into(), until);
    }
    polled(i, t)
}

/// A pass, `awaits_recheck` and the key of the cached plans must agree on
/// whether `a` is held in `i`.
fn holds_a(sched: &AutoConsumeScheduler, mut i: PlannerInput, t: DateTime<Utc>) -> bool {
    sched.apply_holds(&mut i, t);
    let held = i.awaiting_recheck.contains_key("a");
    let awaits = sched.awaits_recheck("a", Some(&i.quotas[0]), &i.active_locks, t);
    let nothing_held = scheduler(all_blocked())
        .0
        .hold_signature(&i.quotas, &i.active_locks, t);
    let key = sched.hold_signature(&i.quotas, &i.active_locks, t);
    assert_eq!((awaits, key != nothing_held), (held, held));
    held
}

/// A poll lifts a lock once every general window reads under 98%, whatever a
/// model's own week shows. So a locked account is judged by the same windows:
/// what they show full, and nothing else, says the reset did not go through.
#[tokio::test]
async fn a_lock_after_an_unclear_answer_is_judged_by_the_general_windows() {
    use BucketKind::{FiveHour, ScopedWeekly, SevenDay, SpendCap};
    let (sched, mock, _) = scheduler(all_blocked());
    mock.unclear.lock().push(gid("a"));
    sched.run_once(now()).await.unwrap();
    let ended = ended(&sched);
    let held = |windows: &[(BucketKind, f64)], locked, ms| {
        let t = ended + Duration::milliseconds(ms);
        holds_a(&sched, a_read(windows, locked, t), t)
    };
    // From 45 s after the try, and long after it.
    const BEFORE: i64 = 44_000;
    const FROM: i64 = 45_001;
    const LATE: i64 = 14 * 60_000;
    for kind in [FiveHour, SevenDay, SpendCap] {
        for fable in [0.0, 100.0] {
            let windows = |used| {
                let mut w = vec![(FiveHour, 0.0), (SevenDay, 0.0), (ScopedWeekly, fable)];
                w.retain(|(k, _)| *k != kind);
                w.push((kind, used));
                w
            };
            let which = format!("{kind:?}, Fable {fable}%");
            for used in [98.0, 98.5, 99.0, 100.0] {
                assert!(held(&windows(used), true, BEFORE), "{which}: {used}%");
                assert!(!held(&windows(used), true, FROM), "{which}: {used}%");
            }
            for used in [0.0, 97.9] {
                for ms in [BEFORE, FROM, LATE] {
                    assert!(held(&windows(used), true, ms), "{which}: {used}%, {ms} ms");
                }
            }
        }
    }
    // Not locked, any window counts as full from 99%, and room settles it at
    // once.
    let week = |general, fable| [(FiveHour, 0.0), (SevenDay, general), (ScopedWeekly, fable)];
    for full in [week(99.0, 0.0), week(0.0, 100.0)] {
        assert!(held(&full, false, BEFORE) && !held(&full, false, FROM));
    }
    assert!(!held(&week(98.5, 98.5), false, 1));
    // Nor is a lock judged otherwise without any general window.
    let model_only = |used| [(ScopedWeekly, used)];
    assert!(held(&model_only(99.0), true, BEFORE) && !held(&model_only(99.0), true, FROM));
    assert!(held(&model_only(98.5), true, LATE));
}

/// After a confirmed reset no reading of a locked account settles anything.
#[tokio::test]
async fn a_lock_after_a_confirmed_reset_waits_as_long_as_before() {
    use BucketKind::{FiveHour, ScopedWeekly, SevenDay};
    for (week, fable) in [(0.0, 0.0), (98.5, 0.0), (100.0, 0.0), (0.0, 100.0)] {
        let (sched, _, _) = scheduler(all_blocked());
        sched.run_once(now()).await.unwrap();
        let ended = ended(&sched);
        let windows = [(FiveHour, 0.0), (SevenDay, week), (ScopedWeekly, fable)];
        for (secs, held) in [(60, true), (119, true), (120, false)] {
            let t = ended + Duration::seconds(secs);
            let i = a_read(&windows, true, t);
            assert_eq!(holds_a(&sched, i, t), held, "{week}%, {fable}%, +{secs}s");
        }
    }
}

/// `a`'s reset went through without a clear answer, but does not clear its
/// full Fable week, and a request from before it was refused late. The lock
/// is no reason for a second reset: the next poll lifts it, however late.
#[tokio::test]
async fn a_full_model_week_and_a_late_refusal_bring_no_second_reset() {
    use BucketKind::{FiveHour, ScopedWeekly, SevenDay};
    let at = |secs| now() + Duration::seconds(secs);
    let windows = [(FiveHour, 0.0), (SevenDay, 0.0), (ScopedWeekly, 100.0)];
    let limit = jit::UNCLEAR_HOLD_MAX_SECS;
    for lifted in [120, limit + 1] {
        let (sched, mock, source) = scheduler(all_blocked());
        mock.unclear.lock().push(gid("a"));
        sched.run_once(now()).await.unwrap();
        for secs in [30, 60, 119, limit / 2, limit - 1] {
            if secs < lifted {
                *source.input.lock() = a_read(&windows, true, at(secs));
                let run = sched.run_once(at(secs)).await.unwrap();
                assert!(run.redemptions.is_empty(), "+{secs}s");
                assert!(names_a(&run.plan), "{}", describe(&run.plan));
            }
        }
        for secs in [lifted, limit + 60] {
            *source.input.lock() = a_read(&windows, false, at(secs));
            let run = sched.run_once(at(secs)).await.unwrap();
            assert!(run.plan.due_now.is_empty(), "{}", describe(&run.plan));
            assert!(!names_a(&run.plan), "{}", describe(&run.plan));
        }
        assert_eq!(mock.calls(), [gid("a")], "lifted at +{lifted}s");
    }
}

/// A week a poll does not lift the lock at says that the reset did not go
/// through: the pool does not wait on.
#[tokio::test]
async fn a_lock_no_poll_lifts_does_not_hold_the_pool_to_the_limit() {
    use BucketKind::{FiveHour, SevenDay};
    let at = |secs| now() + Duration::seconds(secs);
    for (week, spent) in [(98.5, vec![gid("a"), gid("b")]), (97.9, vec![gid("a")])] {
        let (sched, mock, source) = scheduler(all_blocked());
        mock.unclear.lock().push(gid("a"));
        sched.run_once(now()).await.unwrap();
        for secs in [44, 60] {
            assert_eq!(mock.calls(), [gid("a")], "{week}%");
            *source.input.lock() = a_read(&[(FiveHour, 0.0), (SevenDay, week)], true, at(secs));
            sched.run_once(at(secs)).await.unwrap();
        }
        assert_eq!(mock.calls(), spent, "{week}%");
    }
}

/// With quota polling off no account is ever read: a pass goes on planning on
/// the numbers from before the reset, and would spend the next one on them
/// every two minutes.
#[tokio::test]
async fn while_nothing_is_ever_read_one_reset_goes_in_fifteen_minutes() {
    let (sched, mock, source) = scheduler(all_blocked());
    sched.run_once(now()).await.unwrap();
    *source.input.lock() = with_a_enabled(all_blocked(), true);
    for secs in [121, 242, jit::UNCLEAR_HOLD_MAX_SECS - 1] {
        sched
            .run_once(now() + Duration::seconds(secs))
            .await
            .unwrap();
        assert_eq!(mock.calls(), [gid("a")], "+{secs}s");
    }
}

// ---------------------------------------------------------------- a change while a pass runs

/// Claude and Codex are both out: `a`'s reset goes first, then `cx`'s.
fn two_pools_out() -> PlannerInput {
    let mut i = all_blocked();
    add_dry_codex(&mut i);
    i
}

/// Adds the disabled account `off` of `provider`, as dry as the others, and
/// returns it with the reset it has.
fn add_disabled(
    i: &mut PlannerInput,
    provider: SubscriptionProvider,
) -> (AccountConfig, BankedGrant) {
    let mut account = account("off", "pro");
    (account.provider, account.enabled) = (provider, false);
    i.accounts.push(account.clone());
    let mut q = quota("off", (0.0, 180), (100.0, 80 * 60));
    q.provider = provider;
    i.quotas.push(q);
    let mut grant = full_reset("off");
    grant.provider = provider;
    (account, grant)
}

/// Runs a pass and makes `change` while its first reset is under way.
async fn pass_with(
    sched: &AutoConsumeScheduler,
    mock: &Redeemer,
    source: &Source,
    change: impl FnOnce(&mut PlannerInput),
) -> SchedulerRun {
    let (sent, answer) = mock.hold_next();
    let meanwhile = async {
        sent.await.unwrap();
        change(&mut source.input.lock());
        answer.send(()).unwrap();
    };
    let (run, ()) = tokio::join!(sched.run_once(now()), meanwhile);
    run.unwrap()
}

type Change = fn(&mut PlannerInput);

/// What is turned off, paused or removed while the first pool's reset runs
/// counts for the second pool's, which is then not even tried. The next pass
/// plans afresh.
#[tokio::test]
async fn a_change_during_a_pass_counts_for_the_resets_it_still_has_to_send() {
    let both = [gid("a"), "cx:full".to_string()];
    fn set(i: &mut PlannerInput, mode: ConsumeMode) {
        i.policy.per_grant.insert("cx:full".into(), mode);
    }
    let cases: [(&str, Change); 6] = [
        ("resets paused", |i| i.policy.auto_consume_enabled = false),
        ("grant held", |i| set(i, ConsumeMode::Hold)),
        ("grant only suggested", |i| set(i, ConsumeMode::SuggestOnly)),
        ("provider held", |i| {
            i.policy.per_provider.insert(CX, ConsumeMode::Hold);
        }),
        ("account disabled", |i| {
            i.accounts.last_mut().unwrap().enabled = false
        }),
        ("account removed", |i| i.accounts.retain(|a| a.id != "cx")),
    ];
    let mut sent_all_the_same = Vec::new();
    for (what, change) in cases {
        let (sched, mock, source) = scheduler(two_pools_out());
        let run = pass_with(&sched, &mock, &source, change).await;
        assert_eq!(run.plan.due_now_grant_ids(), both, "{what}");
        if mock.calls() != [gid("a")] {
            sent_all_the_same.push(what);
            continue;
        }
        assert_eq!(run.redemptions.len(), 1, "{what}");
        let db = sched.executor().db();
        assert_eq!(db.list_redemptions(10).unwrap().len(), 1, "{what}");
        assert_eq!(db.count_activity_events().unwrap(), 1, "{what}");
        // Changed back, it goes in the next pass.
        *source.input.lock() = two_pools_out();
        sched.run_once(now() + Duration::seconds(5)).await.unwrap();
        assert_eq!(mock.calls(), both, "{what}");
    }
    assert!(sent_all_the_same.is_empty(), "{sent_all_the_same:?}");
}

/// A disabled account holds no pool after its unclear reset. Enabled while
/// the pass runs, it holds the pools it serves, and no other provider's.
#[tokio::test]
async fn an_account_enabled_during_a_pass_holds_the_pools_it_serves() {
    let enable: Change = |i| {
        let off = i.accounts.iter_mut().find(|a| a.id == "off").unwrap();
        off.enabled = true;
    };
    let nothing: Change = |_| {};
    let (first, second) = (gid("a"), "cx:full".to_string());
    let cases = [
        (CX, nothing, vec![first.clone(), second.clone()]),
        (CX, enable, vec![first.clone()]),
        (CC, enable, vec![first, second]),
    ];
    for (provider, change, sent) in cases {
        let mut i = two_pools_out();
        let (off, grant) = add_disabled(&mut i, provider);
        let (sched, mock, source) = scheduler(i);
        mock.unclear.lock().push(gid("off"));
        let r = sched.redeem_exclusive(&off, &grant, "manual").await;
        assert_eq!(r.unwrap().status, UNCLEAR);
        mock.calls.lock().clear();
        let run = pass_with(&sched, &mock, &source, change).await;
        assert_eq!(run.plan.due_now.len(), 2, "{:?}", run.plan.due_now);
        assert_eq!(mock.calls(), sent, "{provider}");
        // The one by hand is there too.
        let rows = sched.executor().db().list_redemptions(10).unwrap();
        assert_eq!(rows.len(), 1 + sent.len(), "{provider}");
    }
}

/// Whatever can no longer be read is not known to be allowed.
#[tokio::test]
async fn a_pass_that_cannot_look_again_sends_nothing_more() {
    let (sched, mock, source) = scheduler(two_pools_out());
    let fail = |_: &mut PlannerInput| *source.fails.lock() = true;
    let run = pass_with(&sched, &mock, &source, fail).await;
    assert_eq!(run.redemptions.len(), 1);
    assert_eq!(mock.calls(), [gid("a")]);
}

#[tokio::test]
async fn a_change_during_a_pass_adds_no_reset_to_it() {
    let mut i = two_pools_out();
    i.policy
        .per_grant
        .insert("cx:full".into(), ConsumeMode::Hold);
    let (sched, mock, source) = scheduler(i);
    pass_with(&sched, &mock, &source, |i| i.policy.per_grant.clear()).await;
    assert_eq!(mock.calls(), [gid("a")]);
    sched.run_once(now() + Duration::seconds(5)).await.unwrap();
    assert_eq!(mock.calls(), [gid("a"), "cx:full".into()]);
}

/// `a` serves Fable too, and its own reset leaves Fable out: the plan counted
/// on that reset, so it does not hold back `c`'s in the same pass, however it
/// was answered.
#[tokio::test]
async fn a_pass_is_not_held_up_by_its_own_resets() {
    let i = fable_left_out();
    for unclear in [false, true] {
        let (sched, mock, source) = scheduler(i.clone());
        if unclear {
            mock.unclear.lock().push(gid("a"));
        }
        let run = pass_with(&sched, &mock, &source, |_| {}).await;
        let both = [gid("a"), fable_gid("c")];
        assert_eq!(run.plan.due_now_grant_ids(), both);
        assert_eq!(mock.calls(), both, "unclear: {unclear}");
    }
}

/// Between the pass's own read and its first reset: the same rule.
#[tokio::test]
async fn a_change_while_a_pass_plans_stops_its_first_reset() {
    let (sched, mock, source) = scheduler(two_pools_out());
    source.before_read(2, |i| i.policy.auto_consume_enabled = false);
    let run = sched.run_once(now()).await.unwrap();
    assert_eq!(run.plan.due_now.len(), 2, "{:?}", run.plan.due_now);
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    assert_eq!(mock.calls(), [""; 0]);
    let db = sched.executor().db();
    assert_eq!(db.list_redemptions(10).unwrap(), []);
}

/// Another process on the same ledger resets `account` with a grant this one
/// never tries.
fn reset_elsewhere(db: &Database, account: &str) {
    let (id, grant) = (format!("rdm_{account}:x_1"), format!("{account}:x"));
    db.insert_redemption(&id, &grant, account, "manual")
        .unwrap();
    let done = storage::RedemptionStatus::Redeemed;
    assert!(db.update_redemption(&id, done, "reset").unwrap());
}

/// The input can be read, but the ledger cannot: nobody knows who is held.
#[tokio::test]
async fn a_pass_that_cannot_read_the_ledger_again_sends_nothing_more() {
    let (sched, mock, source) = scheduler(two_pools_out());
    let db = sched.executor().db().clone();
    // One row of some other grant that cannot be read. A try of `cx` could
    // still be claimed and sent.
    let spoil = |_: &mut PlannerInput| {
        reset_elsewhere(&db, "z");
        let sql = "UPDATE redemptions SET detail=X'00' WHERE account_id='z'";
        assert_eq!(db.with(|c| c.execute(sql, [])).unwrap(), 1);
        assert!(ledger_holds(&db).is_err());
        assert!(db.get_redemption("rdm_cx:full_1").unwrap().is_none());
    };
    let run = pass_with(&sched, &mock, &source, spoil).await;
    assert_eq!(run.plan.due_now.len(), 2, "{:?}", run.plan.due_now);
    assert_eq!(run.redemptions.len(), 1);
    assert_eq!(mock.calls(), [gid("a")]);
}

/// Only the ledger tells of it: nothing in the input changed.
#[tokio::test]
async fn a_reset_elsewhere_during_a_pass_holds_the_pools_it_serves() {
    for (provider, holds) in [(CX, true), (CC, false)] {
        let mut i = two_pools_out();
        add_disabled(&mut i, provider);
        i.accounts.last_mut().unwrap().enabled = true;
        let (sched, mock, source) = scheduler(i);
        let db = sched.executor().db().clone();
        let run = pass_with(&sched, &mock, &source, |_| reset_elsewhere(&db, "off")).await;
        assert_eq!(run.plan.due_now.len(), 2, "{:?}", run.plan.due_now);
        assert_eq!(mock.calls().len(), if holds { 1 } else { 2 }, "{provider}");
    }
}

/// The plan does not know which pools it serves: it may be any of its
/// provider's.
#[tokio::test]
async fn an_account_added_during_a_pass_holds_the_pools_of_its_provider() {
    for (provider, holds) in [(CX, true), (CC, false)] {
        let (sched, mock, source) = scheduler(two_pools_out());
        let db = sched.executor().db().clone();
        let add = |i: &mut PlannerInput| {
            let mut new = account("new", "pro");
            new.provider = provider;
            i.accounts.push(new);
            reset_elsewhere(&db, "new");
        };
        let run = pass_with(&sched, &mock, &source, add).await;
        assert_eq!(run.plan.due_now.len(), 2, "{:?}", run.plan.due_now);
        assert_eq!(mock.calls().len(), if holds { 1 } else { 2 }, "{provider}");
    }
}

/// `a`'s own reset leaves Fable out and does not hold it back. Another one on
/// `a` that the plan does not know may have refilled it, whether it ended
/// before the pass's own or after.
#[tokio::test]
async fn a_reset_elsewhere_on_an_account_the_pass_reset_holds_its_pools() {
    for before_its_own in [true, false] {
        let (sched, mock, source) = scheduler(fable_left_out());
        let db = sched.executor().db().clone();
        let run = if before_its_own {
            pass_with(&sched, &mock, &source, |_| reset_elsewhere(&db, "a")).await
        } else {
            source.before_read(3, move |_| reset_elsewhere(&db, "a"));
            sched.run_once(now()).await.unwrap()
        };
        assert_eq!(run.plan.due_now_grant_ids(), [gid("a"), fable_gid("c")]);
        assert_eq!(mock.calls(), [gid("a")], "before: {before_its_own}");
    }
}

/// [`claude_and_fable_out`], but `a`'s reset does not clear its Fable week.
fn fable_left_out() -> PlannerInput {
    let mut i = claude_and_fable_out();
    i.grants[0].clears = vec![GrantClears::FiveHour, GrantClears::SevenDay];
    i
}

/// The row is gone by the time the answer comes, so nobody recorded how the
/// reset ended. It holds like any other.
#[tokio::test]
async fn a_reset_that_ends_in_an_error_holds_the_later_picks() {
    let (sched, mock, source) = scheduler(fable_left_out());
    let db = sched.executor().db().clone();
    let lose = |_: &mut PlannerInput| {
        let n = db.with(|c| c.execute("DELETE FROM redemptions", []));
        assert_eq!(n.unwrap(), 1);
    };
    let run = pass_with(&sched, &mock, &source, lose).await;
    assert_eq!(run.plan.due_now.len(), 2, "{:?}", run.plan.due_now);
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    assert_eq!(mock.calls(), [gid("a")]);
}

/// `a`'s full reset gives its week back, then its Fable reset the Fable week:
/// worth nothing while the week is still spent. So the second goes only after
/// a first one that went through.
#[tokio::test]
async fn a_later_reset_on_an_account_goes_only_if_the_one_before_it_went_through() {
    let mut i = fable_left_out();
    i.grants[1] = fable_reset("a");
    let both = [gid("a"), fable_gid("a")];
    type List = fn(&Redeemer) -> &Mutex<Vec<String>>;
    let cases: [(&str, Option<List>); 6] = [
        ("confirmed", None),
        ("unclear", Some(|m| &m.unclear)),
        ("turned down", Some(|m| &m.reject)),
        ("turned away", Some(|m| &m.refuse)),
        ("not sent", Some(|m| &m.unsent)),
        ("sign-in needed", Some(|m| &m.signed_out)),
    ];
    for (what, list) in cases {
        let (sched, mock, _) = scheduler(i.clone());
        if let Some(list) = list {
            list(&mock).lock().push(gid("a"));
        }
        let run = sched.run_once(now()).await.unwrap();
        assert_eq!(run.plan.due_now_grant_ids(), both, "{what}");
        let sent = if list.is_some() { 1 } else { 2 };
        assert_eq!(mock.calls(), both[..sent], "{what}");
        assert_eq!(run.redemptions.len(), sent, "{what}");
    }
    // Nor after one that was not even tried any more.
    let (sched, mock, source) = scheduler(i);
    source.before_read(2, |i| {
        i.policy.per_grant.insert(gid("a"), ConsumeMode::Hold);
    });
    let run = sched.run_once(now()).await.unwrap();
    assert_eq!(run.plan.due_now_grant_ids(), both);
    assert_eq!(mock.calls(), [""; 0]);
}

// ---------------------------------------------------------------- a change while the provider is asked

type Answer = pill_router_core::CoreResult<Option<BankedGrant>>;

/// Asked what a grant looks like now, it waits for the test to say.
struct HeldCheck(mpsc::UnboundedSender<oneshot::Sender<Answer>>);

#[async_trait]
impl GrantStateProbe for HeldCheck {
    async fn current_grant(&self, _: &AccountConfig, _: &str) -> Answer {
        let (answer, answered) = oneshot::channel();
        self.0.send(answer).ok().unwrap();
        answered.await.unwrap()
    }
}

/// `a`'s reset got no clear answer 40 minutes ago: it is picked again, and the
/// provider is asked about it before it is sent again.
struct TriedBefore {
    sched: AutoConsumeScheduler,
    mock: Arc<Redeemer>,
    source: Arc<Source>,
    db: Database,
    asked: mpsc::UnboundedReceiver<oneshot::Sender<Answer>>,
    id: String,
}

fn tried_before(i: PlannerInput) -> TriedBefore {
    let db = Database::open_in_memory().unwrap();
    let id = format!("rdm_{}_1", gid("a"));
    db.insert_redemption(&id, &gid("a"), "a", "auto").unwrap();
    assert!(db.update_redemption(&id, UNCLEAR, "timed out").unwrap());
    age_row(&db, Duration::minutes(jit::REFUSED_COOLDOWN_MINUTES + 10));
    let (asks, asked) = mpsc::unbounded_channel();
    let exec = RedemptionExecutor::new(db.clone()).with_probe(Arc::new(HeldCheck(asks)));
    let (sched, mock, source) = scheduler_with(i, exec);
    TriedBefore {
        sched,
        mock,
        source,
        db,
        asked,
        id,
    }
}

impl TriedBefore {
    fn row(&self) -> storage::RedemptionRecord {
        self.db.get_redemption(&self.id).unwrap().unwrap()
    }

    /// Runs a pass, makes `change` while the provider is asked, and has it
    /// answer `answer`.
    async fn pass(
        &mut self,
        t: DateTime<Utc>,
        change: impl FnOnce(&mut PlannerInput),
        answer: Answer,
    ) -> SchedulerRun {
        let (asked, source) = (&mut self.asked, &self.source);
        let meanwhile = async {
            let limit = std::time::Duration::from_secs(20);
            let asks = tokio::time::timeout(limit, asked.recv()).await;
            let asks = asks.expect("nobody asked within 20 s").unwrap();
            change(&mut source.input.lock());
            asks.send(answer).unwrap();
        };
        let (run, ()) = tokio::join!(self.sched.run_once(t), meanwhile);
        run.unwrap()
    }
}

fn unreadable() -> pill_router_core::CoreError {
    pill_router_core::CoreError::Invalid("unreadable".into())
}

/// The question takes up to 25 s. What is paused, held or turned off by its
/// end is not sent, and the row is as if nothing had been tried: the next
/// pass that may sends the same request.
#[tokio::test]
async fn a_change_while_the_provider_is_asked_withdraws_the_reset() {
    let cases: [(&str, Change); 3] = [
        ("resets paused", |i| i.policy.auto_consume_enabled = false),
        ("grant held", |i| {
            i.policy.per_grant.insert(gid("a"), ConsumeMode::Hold);
        }),
        ("account disabled", |i| i.accounts[0].enabled = false),
    ];
    for (what, change) in cases {
        for fails in [false, true] {
            let what = format!("{what}, the question fails: {fails}");
            let answer = || match fails {
                true => Err(unreadable()),
                false => Ok(Some(full_reset("a"))),
            };
            let mut t = tried_before(all_blocked());
            let before = t.row();
            let run = t.pass(now(), change, answer()).await;
            assert_eq!(run.plan.due_now_grant_ids(), [gid("a")], "{what}");
            assert_eq!(t.mock.calls(), [""; 0], "{what}");
            assert!(run.redemptions.is_empty(), "{what}");
            assert_eq!(t.db.list_redemptions(10).unwrap(), [before], "{what}");
            assert_eq!(t.db.count_activity_events().unwrap(), 0, "{what}");

            *t.source.input.lock() = all_blocked();
            let next = now() + Duration::seconds(5);
            let run = t.pass(next, |_| {}, answer()).await;
            assert_eq!(t.mock.calls(), [gid("a")], "{what}");
            assert_eq!(run.redemptions, [t.row()], "{what}");
            let done = storage::RedemptionStatus::Redeemed;
            assert_eq!(t.row().status, done, "{what}");
            assert_eq!(t.db.list_redemptions(10).unwrap().len(), 1, "{what}");
        }
    }
}

/// The same when the look itself fails, on either side.
#[tokio::test]
async fn a_reset_that_cannot_be_checked_after_the_question_is_not_sent() {
    for ledger in [false, true] {
        let mut t = tried_before(all_blocked());
        let before = t.row();
        let (db, source) = (t.db.clone(), t.source.clone());
        let spoil = move |_: &mut PlannerInput| {
            if ledger {
                reset_elsewhere(&db, "z");
                let sql = "UPDATE redemptions SET detail=X'00' WHERE account_id='z'";
                assert_eq!(db.with(|c| c.execute(sql, [])).unwrap(), 1);
            } else {
                *source.fails.lock() = true;
            }
        };
        let run = t.pass(now(), spoil, Ok(Some(full_reset("a")))).await;
        assert_eq!(t.mock.calls(), [""; 0], "ledger: {ledger}");
        assert!(run.redemptions.is_empty(), "ledger: {ledger}");
        assert_eq!(t.row(), before, "ledger: {ledger}");
    }
}

/// Paused or not, an answer that proves the reset was used settles it.
#[tokio::test]
async fn a_reset_found_used_is_settled_while_resets_are_paused() {
    let mut t = tried_before(all_blocked());
    let pause = |i: &mut PlannerInput| i.policy.auto_consume_enabled = false;
    let run = t.pass(now(), pause, Ok(None)).await;
    assert_eq!(t.mock.calls(), [""; 0]);
    assert_eq!(t.row().status, storage::RedemptionStatus::Redeemed);
    assert_eq!(run.redemptions, [t.row()]);
    assert_eq!(t.db.count_activity_events().unwrap(), 1);
}

/// While `a`'s reset waits for the answer, another process resets `a` with
/// another grant: the numbers this one planned on are old.
#[tokio::test]
async fn a_reset_elsewhere_while_the_provider_is_asked_withdraws_this_one() {
    let mut t = tried_before(all_blocked());
    let before = t.row();
    let db = t.db.clone();
    let elsewhere = move |_: &mut PlannerInput| reset_elsewhere(&db, "a");
    let run = t.pass(now(), elsewhere, Ok(Some(full_reset("a")))).await;
    assert_eq!(t.mock.calls(), [""; 0]);
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    assert_eq!(t.row(), before);
}

/// The same request again, by another process: under way, or without a clear
/// answer. Either is news, though the row is this one's own.
#[tokio::test]
async fn a_retry_elsewhere_while_the_provider_is_asked_withdraws_this_one() {
    for ended in [false, true] {
        let mut t = tried_before(all_blocked());
        let before = t.row();
        let (db, id) = (t.db.clone(), t.id.clone());
        let elsewhere = move |_: &mut PlannerInput| {
            let before = db.start_redemption_attempt(&id).unwrap().unwrap();
            if ended {
                let (attempt, end) = (before.attempts + 1, storage::AttemptEnd::Unclear);
                let end = db.end_redemption_attempt(&id, attempt, end, "timed out");
                assert!(end.unwrap());
            }
        };
        let run = t.pass(now(), elsewhere, Ok(Some(full_reset("a")))).await;
        assert_eq!(run.plan.due_now_grant_ids(), [gid("a")], "{ended}");
        assert_eq!(t.mock.calls(), [""; 0], "ended: {ended}");
        assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
        assert_eq!(t.row().attempts, before.attempts + 1, "ended: {ended}");
        // It holds the pool like any other, so the provider is not even asked.
        let next = now() + Duration::seconds(5);
        let run = t.sched.run_once(next).await.unwrap();
        assert_eq!(run.plan.due_now, [], "ended: {ended}");
    }
}

/// The pass sent nothing on `a`: its reset turned out used before. That one
/// holds the pools `a` serves, as the plan did not know it.
#[tokio::test]
async fn a_reset_found_used_holds_the_later_picks() {
    let mut t = tried_before(fable_left_out());
    let run = t.pass(now(), |_| {}, Ok(None)).await;
    assert_eq!(run.plan.due_now_grant_ids(), [gid("a"), fable_gid("c")]);
    assert_eq!(t.mock.calls(), [""; 0]);
    assert_eq!(run.redemptions, [t.row()]);
}

// ---------------------------------------------------------------- Claude holds Fable (M-f, M-e)

/// Claude is out: `a`'s week and Fable week are spent (back in 100h) and it
/// holds a full reset; `c` is held by its 5h window (back in 3h), its Fable
/// week spent (back in 120h), and holds its own Fable reset. Claude and
/// Fable are both in use.
fn claude_and_fable_out() -> PlannerInput {
    let mut i = PlannerInput::new(now());
    i.accounts.push(account("a", "pro"));
    i.quotas.push(with_fable(
        quota("a", (0.0, 180), (100.0, 100 * 60)),
        100.0,
        100,
    ));
    i.grants.push(full_reset("a"));
    i.accounts.push(account("c", "pro"));
    i.quotas.push(with_fable(
        quota("c", (100.0, 180), (40.0, 130 * 60)),
        100.0,
        120,
    ));
    i.grants.push(fable_reset("c"));
    i.usage = usage(2.0);
    i.usage.extend(fable_usage(2.0));
    i.api_fallback_by_provider.insert(CC, false);
    i
}

#[tokio::test]
async fn m_f_a_pending_claude_full_reset_holds_fable_on_the_same_account() {
    let (sched, mock, source) = scheduler(claude_and_fable_out());
    // Claude's pick, `a`: its full reset clears Fable on `a` too, so Fable
    // needs nothing more.
    let run = sched.run_once(now()).await.unwrap();
    let spent: Vec<&str> = run
        .redemptions
        .iter()
        .map(|r| r.grant_id.as_str())
        .collect();
    assert_eq!(spent, vec![gid("a").as_str()], "{:?}", run.plan.due_now);
    // Before `a` is polled again its stale reading shows Fable still out,
    // and `c`'s Fable reset would be the pick: it waits for `a`'s re-check.
    let mut after = claude_and_fable_out();
    after.grants.retain(|g| g.account_id != "a");
    *source.input.lock() = after.clone();
    let t = now() + Duration::seconds(20);
    let run = sched.run_once(t).await.unwrap();
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    assert!(run.plan.due_now.is_empty(), "{:?}", run.plan.due_now);
    let r = rec(&run.plan, &fable_gid("c"));
    assert!(
        r.reason
            .contains("`a` was just reset and waits to be checked again")
            && !r.reason.starts_with("Used now"),
        "{}",
        r.reason
    );
    // `a` re-polled, and signed out since: Fable is still out, so `c`'s
    // goes.
    let t2 = now() + Duration::seconds(60);
    after.quotas[0] = with_fable(reset_but_signed_out("a"), 0.0, 7 * 24);
    *source.input.lock() = polled(after, t2);
    let run = sched.run_once(t2).await.unwrap();
    let spent: Vec<&str> = run
        .redemptions
        .iter()
        .map(|r| r.grant_id.as_str())
        .collect();
    assert_eq!(
        spent,
        vec![fable_gid("c").as_str()],
        "{:?}",
        run.plan.due_now
    );
    assert_eq!(mock.calls(), vec![gid("a"), fable_gid("c")]);
}

// ---------------------------------------------------------------- judged as sent

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;

/// Why the reset picked for a pool does not go in this pass.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Waits {
    /// Its policy is `suggest_only`.
    Suggested,
    /// Another one goes first in its pool.
    SecondInPool,
    /// The pool runs out later in the hour.
    LaterInTheHour,
    /// The pool waits for another account's re-check. A Claude account serves
    /// every Claude pool, so this one is about Antigravity's two lanes.
    Held,
}

const WAITS: [Waits; 4] = [
    Waits::Suggested,
    Waits::SecondInPool,
    Waits::LaterInTheHour,
    Waits::Held,
];

/// Claude's pick is the full reset of `a`, whose week and Fable week are spent
/// (back in 100h), but it waits because of `why`. Fable is out everywhere.
fn full_reset_waits(why: Waits) -> PlannerInput {
    let mut i = PlannerInput::new(now());
    let mut add = |id: &str, week: Reading| {
        i.accounts.push(account(id, "pro"));
        i.quotas
            .push(with_fable(quota(id, (0.0, 180), week), 100.0, 100));
    };
    add("a", (100.0, 100 * 60));
    match why {
        Waits::Suggested => {}
        // Goes first, and lasts for minutes.
        Waits::SecondInPool => add("z", (100.0, 120 * 60)),
        // Still serves, for less than an hour.
        Waits::LaterInTheHour => add("z", (96.0, 100 * 60)),
        Waits::Held => unreachable!("not on Claude"),
    }
    i.grants.push(full_reset("a"));
    if why == Waits::Suggested {
        let only = ConsumeMode::SuggestOnly;
        i.policy.per_grant.insert(gid("a"), only);
    }
    if why == Waits::SecondInPool {
        let mut first = full_reset("z");
        first.clears = vec![GrantClears::FiveHour, GrantClears::SevenDay];
        i.grants.push(first);
    }
    let busy = why == Waits::SecondInPool;
    i.usage = usage(if busy { 100.0 } else { 10.0 });
    i.usage.extend(fable_usage(2.0));
    i.api_fallback_by_provider.insert(CC, false);
    i
}

/// An Antigravity account with a 5h and a weekly reading per lane.
fn add_lanes(i: &mut PlannerInput, id: &str, lanes: &[(&str, Reading, Reading)]) {
    let mut a = account(id, "pro");
    a.provider = AG;
    i.accounts.push(a);
    let mut q = AccountQuota::new(id, AG, now());
    for (lane, five, week) in lanes {
        for (kind, (used, mins)) in [
            (BucketKind::FamilyFiveHour, *five),
            (BucketKind::FamilySevenDay, *week),
        ] {
            let back = Some(now() + Duration::minutes(mins));
            q.upsert_bucket(QuotaBucket::new(BucketKey::scoped(kind, *lane), used, back));
        }
    }
    i.quotas.push(q);
}

/// A reset of `acct` on Antigravity that clears `clears`.
fn lane_reset(id: String, acct: &str, scope: GrantScope, clears: &[GrantClears]) -> BankedGrant {
    let mut g = full_reset(acct);
    (g.id, g.provider, g.scope) = (id, AG, scope);
    g.clears = clears.to_vec();
    g
}

/// Both Antigravity lanes are out. The one before Gemini's in pool order waits
/// for `h`, which has no Gemini lane ([`hold_h`]).
fn lanes_out() -> PlannerInput {
    let mut i = PlannerInput::new(now());
    add_lanes(&mut i, "h", &[("claude_gpt", (0.0, 180), (100.0, 80 * 60))]);
    for model in ["claude-opus-5-5", "gemini-3.5-pro"] {
        i.usage.extend((1..=168).map(|h| UsageRollup {
            hour: now() - Duration::hours(h),
            model: model.into(),
            target: "acct:h".into(),
            requests: 1,
            api_equiv_usd: 2.0,
            ..Default::default()
        }));
    }
    i.api_fallback_by_provider.insert(AG, false);
    i
}

/// `h` was reset by hand, without a clear answer.
async fn hold_h(sched: &AutoConsumeScheduler, mock: &Redeemer, i: &PlannerInput) {
    let h = i.accounts.iter().find(|a| a.id == "h").unwrap();
    let grant = lane_reset(
        gid("h"),
        "h",
        GrantScope::AllModels,
        &[GrantClears::SevenDay],
    );
    mock.unclear.lock().push(gid("h"));
    let r = sched.redeem_exclusive(h, &grant, "manual").await.unwrap();
    assert_eq!(r.status, UNCLEAR);
    mock.calls.lock().clear();
}

/// `a`'s scoped reset (automatic) gives nothing back by itself: it helps only
/// after `a`'s full one, which waits because of `why`.
fn worth_nothing_alone(why: Waits) -> PlannerInput {
    if why == Waits::Held {
        let mut i = lanes_out();
        let (out, room) = ((100.0, 180), (40.0, 100 * 60));
        let lanes = [
            ("claude_gpt", out, room),
            ("gemini", out, (100.0, 100 * 60)),
        ];
        add_lanes(&mut i, "a", &lanes);
        let (all, five) = (GrantScope::AllModels, [GrantClears::FiveHour]);
        i.grants.push(lane_reset(gid("a"), "a", all, &five));
        let gemini = GrantScope::Scoped("gemini".into());
        let week = [GrantClears::ScopedWeekly];
        i.grants
            .push(lane_reset(fable_gid("a"), "a", gemini, &week));
        return i;
    }
    let mut i = full_reset_waits(why);
    i.grants[0].clears = vec![GrantClears::FiveHour, GrantClears::SevenDay];
    i.grants.push(fable_reset("a"));
    i
}

/// `c`'s scoped reset (automatic) is the one for the second pool. `a`'s full
/// one would refill that pool as well, but waits because of `why`.
fn needless_only_later(why: Waits) -> PlannerInput {
    if why == Waits::Held {
        let mut i = lanes_out();
        let spent = |back: i64| ((0.0, 180), (100.0, back * 60));
        let (a, c) = (spent(100), spent(120));
        add_lanes(
            &mut i,
            "a",
            &[("claude_gpt", a.0, a.1), ("gemini", a.0, a.1)],
        );
        add_lanes(&mut i, "c", &[("gemini", c.0, c.1)]);
        let full = [GrantClears::FiveHour, GrantClears::SevenDay];
        i.grants
            .push(lane_reset(gid("a"), "a", GrantScope::AllModels, &full));
        let gemini = GrantScope::Scoped("gemini".into());
        let week = [GrantClears::FiveHour, GrantClears::ScopedWeekly];
        i.grants
            .push(lane_reset(fable_gid("c"), "c", gemini, &week));
        return i;
    }
    let mut i = full_reset_waits(why);
    i.accounts.push(account("c", "pro"));
    let c = quota("c", (100.0, 180), (40.0, 130 * 60));
    i.quotas.push(with_fable(c, 100.0, 120));
    i.grants.push(fable_reset("c"));
    i
}

/// One pass over `i`: the plan, and what it sent.
async fn sent_by_a_pass(why: Waits, i: PlannerInput) -> (ResetPlan, Vec<String>) {
    let (sched, mock, _) = scheduler(i.clone());
    if why == Waits::Held {
        hold_h(&sched, &mock, &i).await;
    }
    let run = sched.run_once(now()).await.unwrap();
    assert_eq!(run.plan.due_now_grant_ids(), mock.calls(), "{why:?}");
    (run.plan, mock.calls())
}

/// What goes first in the full reset's own pool.
fn before_the_full_one(why: Waits) -> Vec<String> {
    match why {
        Waits::SecondInPool => vec![gid("z")],
        _ => Vec::new(),
    }
}

/// A reset sent for one that does not go is wasted.
#[tokio::test]
async fn a_reset_that_helps_only_after_one_that_waits_is_not_sent() {
    let mut wrong = Vec::new();
    for why in WAITS {
        let (plan, sent) = sent_by_a_pass(why, worth_nothing_alone(why)).await;
        if sent != before_the_full_one(why) {
            wrong.push((why, sent));
            continue;
        }
        let (full, scoped) = (rec(&plan, &gid("a")), rec(&plan, &fable_gid("a")));
        if why == Waits::Suggested {
            assert_eq!(full.action, RecommendationAction::SpendNow, "{full:?}");
            assert!(full.reason.contains("only a suggestion"), "{full:?}");
            assert_eq!(scoped.action, RecommendationAction::Wait, "{scoped:?}");
            assert_eq!(scoped.scheduled_at, None);
            assert_eq!(
                scoped.reason,
                "Not used: it helps only after the suggested reset on `a`."
            );
            continue;
        }
        // It goes in the pass after the full one, whenever that is.
        assert!(
            scoped
                .reason
                .starts_with("Next in line: used once the reset before it is confirmed"),
            "{why:?}: {scoped:?}"
        );
        let full_at = full.scheduled_at.unwrap();
        assert!(full_at > now(), "{why:?}: {full:?}");
        let after = Duration::seconds(jit::RECHECK_FLOOR_SECS);
        assert_eq!(scoped.scheduled_at, Some(full_at + after), "{why:?}");
        let at = RecommendationAction::ScheduleAt(full_at + after);
        assert_eq!(scoped.action, at, "{why:?}");
    }
    assert!(wrong.is_empty(), "wasted: {wrong:?}");
}

/// A pool that is out does not wait for a reset that may never come.
#[tokio::test]
async fn a_pool_is_not_left_dry_for_a_reset_that_waits() {
    let mut wrong = Vec::new();
    for why in WAITS {
        let (plan, sent) = sent_by_a_pass(why, needless_only_later(why)).await;
        let mut want = before_the_full_one(why);
        want.push(fable_gid("c"));
        if sent != want {
            wrong.push((why, sent));
            continue;
        }
        let r = rec(&plan, &fable_gid("c"));
        assert_eq!(r.action, RecommendationAction::SpendNow, "{why:?}: {r:?}");
        assert!(r.reason.starts_with("Used now"), "{why:?}: {r:?}");
    }
    assert!(wrong.is_empty(), "left dry: {wrong:?}");
}

/// The fixtures are what they say: the full reset is `a`'s pool's pick, and it
/// waits for the reason given.
#[test]
fn the_reset_that_waits_does_so_for_the_reason_given() {
    let m = |why| minutes_left(&full_reset_waits(why));
    assert_eq!(m(Waits::Suggested), 0.0);
    assert_eq!(m(Waits::SecondInPool), 0.0);
    let later = m(Waits::LaterInTheHour);
    assert!(later > 10.5 && later < 60.0, "{later}");
}

/// Its account is read after `a`'s automatic full reset went through: the
/// Fable one is judged by that reading. Another full one that is only
/// suggested does not count.
#[tokio::test]
async fn a_scoped_reset_after_the_full_one_goes_by_what_was_read() {
    for shows in [false, true] {
        let mut i = worth_nothing_alone(Waits::Suggested);
        let mut other = i.grants[0].clone();
        other.id = "a:other-full".into();
        let only = ConsumeMode::SuggestOnly;
        i.policy.per_grant = [(other.id.clone(), only)].into();
        i.grants[1].starts_at = Some(now() + Duration::seconds(30));
        i.grants.push(other);
        let (sched, mock, source) = scheduler(i.clone());
        sched.run_once(now()).await.unwrap();
        assert_eq!(mock.calls(), [gid("a")]);

        i.grants.remove(0);
        if shows {
            let week = quota("a", (0.0, 300), (0.0, 7 * 24 * 60));
            i.quotas[0] = with_fable(week, 100.0, 100);
        }
        let t = now() + Duration::seconds(jit::RECHECK_FLOOR_SECS + 60);
        *source.input.lock() = polled(i, t);
        sched.run_once(t).await.unwrap();
        let mut want = vec![gid("a")];
        if shows {
            want.push(fable_gid("a"));
        }
        assert_eq!(mock.calls(), want, "the reset shows: {shows}");
    }
}

/// Pass after pass nothing is sent, stored or logged for a pick that is not
/// due.
#[tokio::test]
async fn a_reset_that_is_not_due_leaves_no_trace_in_any_pass() {
    for why in [Waits::Suggested, Waits::LaterInTheHour] {
        let i = worth_nothing_alone(why);
        let (sched, mock, source) = scheduler(i.clone());
        Logged::listen();
        for n in 0..5 {
            let t = now() + Duration::seconds(60 * n);
            *source.input.lock() = polled(i.clone(), t);
            sched.run_once(t).await.unwrap();
        }
        assert_eq!(Logged::take(), [""; 0], "{why:?}");
        assert_eq!(mock.calls(), [""; 0], "{why:?}");
        let db = sched.executor().db();
        assert_eq!(db.list_redemptions(10).unwrap(), [], "{why:?}");
        assert_eq!(db.count_activity_events().unwrap(), 0, "{why:?}");
    }
}

/// An automatic full reset that goes and clears Fable too still serves both
/// pools: the Fable one is kept.
#[tokio::test]
async fn a_full_reset_that_goes_still_covers_both_pools() {
    let mut i = needless_only_later(Waits::Suggested);
    i.policy.per_grant.clear();
    let (sched, mock, _) = scheduler(i);
    let run = sched.run_once(now()).await.unwrap();
    assert_eq!(mock.calls(), [gid("a")]);
    let r = rec(&run.plan, &fable_gid("c"));
    assert_ne!(r.action, RecommendationAction::SpendNow, "{r:?}");
}

/// Fable is out. `a` has an automatic Fable reset, and a full one that is only
/// suggested and leaves Fable out; `b` has a Fable reset that is only
/// suggested. Each gives back what is left of its account's week, `a_week` and
/// `b_week` of which are used. The Fable resets lapse within the hour, so they
/// are planned now or not at all.
fn helps_after_suggested(a_week: f64, b_week: f64) -> PlannerInput {
    let mut i = PlannerInput::new(now());
    for (id, week, back) in [("a", a_week, 100), ("b", b_week, 90)] {
        i.accounts.push(account(id, "pro"));
        let q = quota(id, (0.0, 180), (week, back * 60));
        i.quotas.push(with_fable(q, 100.0, back));
        let mut fable = fable_reset(id);
        fable.expires_at = Some(now() + Duration::minutes(30));
        i.grants.push(fable);
    }
    let mut full = full_reset("a");
    full.clears = vec![GrantClears::FiveHour, GrantClears::SevenDay];
    i.grants.push(full);
    let only = ConsumeMode::SuggestOnly;
    i.policy.per_grant = [(gid("a"), only), (fable_gid("b"), only)].into();
    i.usage = usage(1000.0);
    i.usage.extend(fable_usage(2.0));
    i.api_fallback_by_provider.insert(CC, false);
    i
}

const AFTER_THE_SUGGESTED: &str = "Not used: it helps only after the suggested reset on `a`.";

/// By itself `a`'s gives back 1.5% of its week, less than the 8% floor. That
/// counts like nothing: it waits for the suggested one, and no automatic one is
/// before it.
#[test]
fn a_reset_under_the_floor_without_a_suggested_one_is_not_next_in_line() {
    let p = plan(&helps_after_suggested(98.5, 88.0));
    assert_eq!(p.due_now, [], "{}", describe(&p));
    let r = rec(&p, &fable_gid("a"));
    assert_eq!(r.reason, AFTER_THE_SUGGESTED);
    assert_eq!(r.action, RecommendationAction::Wait);
    assert_eq!(r.scheduled_at, None);
}

/// A reset that counts on a suggested one covers no pool: the others are
/// judged as if it were not there.
#[test]
fn a_reset_that_needs_a_suggested_one_covers_nothing() {
    let alone = "Not used: the plan counts on the suggested reset on `a` first. \
                 Without it, this reset would help Claude Code (Fable) by itself.";
    let too_little = "Not used: Claude Code (Fable) is out, but resetting `b` would give back \
                      too little to be worth a reset.";
    for (a_week, b_week, why) in [(100.0, 98.0, too_little), (98.5, 88.0, alone)] {
        let p = plan(&helps_after_suggested(a_week, b_week));
        assert_eq!(rec(&p, &fable_gid("a")).reason, AFTER_THE_SUGGESTED);
        let b = rec(&p, &fable_gid("b"));
        assert_eq!(b.reason, why, "{b_week}");
        assert_eq!(b.action, RecommendationAction::Wait);
    }
    // `a`'s other suggested one hands its use back, so it helps alone.
    let mut i = helps_after_suggested(98.5, 88.0);
    let mut back = i.grants[0].clone();
    (back.id, back.gives_back_weekly) = ("a:other-fable".into(), true);
    let only = ConsumeMode::SuggestOnly;
    i.policy.per_grant.insert(back.id.clone(), only);
    i.grants.push(back);
    let p = plan(&i);
    assert_eq!(rec(&p, &fable_gid("a")).reason, AFTER_THE_SUGGESTED);
    let other = alone.replace("the suggested", "the other suggested");
    assert_eq!(rec(&p, "a:other-fable").reason, other);
    // `b` is reset in this pass, which clears its Fable week as well, but
    // Fable needs more than that. That leaves nothing to clear the floor, so
    // `a`'s goes once Fable is out, if it gives back anything by itself.
    for (a_week, a_why, b_why) in [
        (
            98.5,
            "Waits until Claude Code (Fable) runs out (forecast",
            "Not needed now: the reset on `a` covers Claude Code (Fable).",
        ),
        (
            100.0,
            AFTER_THE_SUGGESTED,
            "Not needed now: another reset on `b` is used now.",
        ),
    ] {
        let mut i = helps_after_suggested(a_week, 40.0);
        let five = BucketKind::FiveHour;
        let full = i.quotas[1].buckets.iter_mut().find(|b| b.key.kind == five);
        *full.unwrap() = QuotaBucket::new(
            BucketKey::new(five),
            100.0,
            Some(now() + Duration::hours(3)),
        );
        i.grants.push(full_reset("b"));
        i.usage.extend(fable_usage(500.0));
        let p = plan(&i);
        assert_eq!(p.due_now_grant_ids(), [gid("b")], "{}", describe(&p));
        let a = rec(&p, &fable_gid("a"));
        assert!(a.reason.starts_with(a_why), "{a:?}");
        assert_eq!(rec(&p, &fable_gid("b")).reason, b_why);
    }
}

/// `z`, `a` and `b` go one after another for Claude, and each leaves Fable
/// out. The Fable resets of `a` and `b` count on those, and Fable needs both.
#[test]
fn a_later_pick_of_a_pool_is_never_shown_before_an_earlier_one() {
    let mut i = PlannerInput::new(now());
    for (id, back) in [("z", 120), ("a", 100), ("b", 90)] {
        i.accounts.push(account(id, "pro"));
        let q = quota(id, (0.0, 180), (100.0, back * 60));
        i.quotas.push(with_fable(q, 100.0, back));
        let mut full = full_reset(id);
        full.clears = vec![GrantClears::FiveHour, GrantClears::SevenDay];
        i.grants.push(full);
        if id != "z" {
            i.grants.push(fable_reset(id));
        }
    }
    i.usage = usage(1000.0);
    i.usage.extend(fable_usage(500.0));
    i.api_fallback_by_provider.insert(CC, false);
    let p = plan(&i);
    assert_eq!(p.due_now_grant_ids(), [gid("z")]);
    let claude = minutes_until(&p, ["z", "a", "b"].map(gid));
    let fable = minutes_until(&p, ["a", "b"].map(fable_gid));
    assert_eq!((claude, fable), ([0, 2, 4], [4, 6]), "{}", describe(&p));
}

/// Claude's reset service is unavailable for the next five minutes.
fn unavailable(mut i: PlannerInput) -> (PlannerInput, DateTime<Utc>) {
    let until = now() + Duration::minutes(5);
    i.redeem_cooldowns.insert(CC, until);
    (i, until)
}

/// Nothing clears the floor without the suggested reset, so `a`'s goes though
/// it gives back little: at once, or as soon as nothing holds the pool.
#[test]
fn a_reset_under_the_floor_goes_by_itself_when_nothing_clears_it() {
    let i = helps_after_suggested(98.5, 98.0);
    assert_eq!(plan(&i).due_now_grant_ids(), [fable_gid("a")]);
    let (held, until) = unavailable(i);
    let p = plan(&held);
    assert_eq!(p.due_now, []);
    let r = rec(&p, &fable_gid("a"));
    assert!(r.reason.starts_with("Waiting: Claude Code (Fable) ran out"));
    assert!(r.reason.contains("this account goes first then"), "{r:?}");
    assert_eq!(r.action, RecommendationAction::ScheduleAt(until));
}

/// The same while `w` serves Fable for a few more minutes: it goes once `w` has
/// run dry, not within the lead time. So does `b`'s, if it is automatic and
/// `a`'s needs the suggested one, though the plan does not use it.
#[test]
fn a_reset_under_the_floor_waits_until_its_pool_has_run_dry() {
    let mut i = helps_after_suggested(98.5, 98.0);
    i.accounts.push(account("w", "pro"));
    let w = quota("w", (0.0, 180), (40.0, 90 * 60));
    i.quotas.push(with_fable(w, 98.0, 90));
    i.usage.extend(fable_usage(10.0));
    let (world, _) = build_world(&i);
    let mut keys = world.demand.streams.keys();
    let fable = keys.find(|k| k.scope.is_some()).unwrap();
    let lanes = pool_lanes(&world.accounts, fable);
    let left = pool_state(&world, &world.accounts, &lanes, fable, now());
    let left = left.minutes_left().unwrap();
    assert!(left > 1.0 && left < 10.0, "{left}");

    let p = plan(&i);
    assert_eq!(p.due_now, [], "{}", describe(&p));
    let r = rec(&p, &fable_gid("a"));
    let at = now() + Duration::minutes(left.ceil() as i64);
    assert_eq!(r.scheduled_at, Some(at), "{r:?}");
    let waits = "Waits until Claude Code (Fable) runs out (forecast";
    assert!(r.reason.starts_with(waits), "{r:?}");
    let mut other = i.clone();
    // Once `w` serves no more, it goes.
    i.quotas[2] = with_fable(quota("w", (0.0, 180), (40.0, 90 * 60)), 100.0, 1);
    assert_eq!(plan(&i).due_now_grant_ids(), [fable_gid("a")]);

    let spent = quota("a", (0.0, 180), (100.0, 100 * 60));
    other.quotas[0] = with_fable(spent, 100.0, 100);
    other.policy.per_grant.remove(&fable_gid("b"));
    let p = plan(&other);
    assert_eq!(p.due_now, [], "{}", describe(&p));
    assert_eq!(rec(&p, &fable_gid("a")).reason, AFTER_THE_SUGGESTED);
    let b = rec(&p, &fable_gid("b"));
    assert!(b.reason.starts_with(waits), "{b:?}");
    let little = "it gives back too little to go before that.";
    assert!(b.reason.ends_with(little), "{b:?}");
    other.quotas[2] = i.quotas[2].clone();
    assert_eq!(plan(&other).due_now_grant_ids(), [fable_gid("b")]);
}

/// The same while the pool is held as well: what ends later counts.
#[test]
fn a_reset_under_the_floor_waits_for_the_hold_and_for_its_pool_to_run_dry() {
    let mut i = helps_after_suggested(98.5, 98.0);
    i.accounts.push(account("w", "pro"));
    let w = quota("w", (0.0, 180), (40.0, 90 * 60));
    i.quotas.push(with_fable(w, 98.0, 90));
    i.usage.extend(fable_usage(10.0));
    let dry = rec(&plan(&i), &fable_gid("a")).scheduled_at.unwrap();
    assert!(dry > now() + Duration::minutes(2), "{dry}");
    let waits = "Waits until Claude Code (Fable) runs out (forecast";
    // As planned, and `b`'s, which the plan does not use.
    let mut unused = i.clone();
    let spent = quota("a", (0.0, 180), (100.0, 100 * 60));
    unused.quotas[0] = with_fable(spent, 100.0, 100);
    unused.policy.per_grant.remove(&fable_gid("b"));
    for (until, first) in [(now() + Duration::minutes(1), false), (dry, true)] {
        i.redeem_cooldowns.insert(CC, until);
        let p = plan(&i);
        let r = rec(&p, &fable_gid("a"));
        assert_eq!(r.scheduled_at, Some(dry), "{until}: {r:?}");
        assert_eq!(r.action, RecommendationAction::ScheduleAt(dry), "{until}");
        assert_eq!(r.reason.contains("goes first then"), first, "{r:?}");
        assert_eq!(r.reason.starts_with(waits), !first, "{r:?}");

        unused.redeem_cooldowns.insert(CC, until);
        let p = plan(&unused);
        let r = rec(&p, &fable_gid("b"));
        assert_eq!(r.reason.contains("may go then"), first, "{r:?}");
        assert_eq!(r.reason.starts_with(waits), !first, "{r:?}");
    }
}

/// `z` was just reset and is out all the same, as are `a` and `b`, which have
/// an automatic full and an automatic Fable reset each. The Fable ones hand
/// their use back to the week, and lapse before the forecast needs them again.
fn held_after_a_reset(fable_usd_per_hour: f64) -> PlannerInput {
    let mut i = PlannerInput::new(now());
    for (id, back) in [("z", 120), ("a", 100), ("b", 90)] {
        i.accounts.push(account(id, "pro"));
        let q = quota(id, (0.0, 180), (100.0, back * 60));
        i.quotas.push(with_fable(q, 100.0, back));
        if id != "z" {
            let mut fable = fable_reset(id);
            fable.gives_back_weekly = true;
            fable.expires_at = Some(now() + Duration::hours(12));
            i.grants.extend([full_reset(id), fable]);
        }
    }
    i.usage = usage(0.1);
    i.usage.extend(fable_usage(fable_usd_per_hour));
    i.api_fallback_by_provider.insert(CC, false);
    i.awaiting_recheck.insert("z".into(), waiting());
    i
}

/// `a`'s full reset goes once `z` is read and refills Fable too, so none of the
/// Fable resets goes then.
#[test]
fn a_held_reset_says_which_one_goes_first_and_covers_its_pool() {
    let i = held_after_a_reset(0.1);
    let mut free = i.clone();
    free.awaiting_recheck.clear();
    assert_eq!(plan(&free).due_now_grant_ids(), [gid("a")]);
    let p = plan(&i);
    assert_eq!(p.due_now, []);
    assert_eq!(rec(&p, &gid("a")).scheduled_at, Some(waiting().until));
    for (id, which) in [("a", "another"), ("b", "the")] {
        let r = rec(&p, &fable_gid(id));
        assert_eq!(
            r.reason,
            format!(
                "Waiting: Claude Code (Fable) ran out, but `z` was just reset and waits to be \
                 checked again; if Claude Code is still out after that, {which} reset on `a` \
                 goes first and covers Claude Code (Fable)."
            )
        );
        assert_eq!(r.action, RecommendationAction::Wait);
        assert_eq!(r.scheduled_at, None);
    }
    // The same while nobody knows how `z`'s reset went, or it still runs.
    let unclear = "the provider gave no clear answer about the reset on `z`";
    for (running, why) in [(false, unclear), (true, "a reset on `z` is under way")] {
        let mut i = i.clone();
        let hold = i.awaiting_recheck.get_mut("z").unwrap();
        (hold.unclear, hold.running) = (true, running);
        let r = plan(&i);
        assert_eq!(
            rec(&r, &fable_gid("b")).reason,
            format!(
                "Waiting: Claude Code (Fable) ran out, but {why}, and `z` waits to be checked \
                 again; if Claude Code is still out after that, the reset on `a` goes first and \
                 covers Claude Code (Fable)."
            )
        );
    }
    // So much Fable is used that `a`'s full reset does not cover it. `b`'s are
    // only suggested, and `a`'s Fable reset, which lapses within the hour, has
    // nothing left to clear.
    let mut i = held_after_a_reset(500.0);
    i.grants[1].expires_at = Some(now() + Duration::minutes(40));
    for id in [gid("b"), fable_gid("b")] {
        i.policy.per_grant.insert(id, ConsumeMode::SuggestOnly);
    }
    let p = plan(&i);
    let r = rec(&p, &fable_gid("a"));
    let first = "if Claude Code is still out after that, another reset on `a` goes first.";
    assert!(r.reason.ends_with(first), "{r:?}");
}

/// `a`'s resets lapse in three minutes and say only that. `b`'s, planned after
/// one of them, does not say that it comes next, and keeps its time.
#[test]
fn a_reset_that_lapses_during_a_hold_does_not_say_that_it_may_go() {
    let mut i = held_after_a_reset(0.1);
    i.grants.retain(|g| g.id != gid("a") && g.id != gid("b"));
    for (q, back) in i.quotas.iter_mut().zip([120, 100, 90]) {
        let id = q.account_id.clone();
        *q = with_fable(quota(&id, (0.0, 180), (40.0, back * 60)), 100.0, back);
    }
    i.usage = fable_usage(0.1);
    i.grants[0].expires_at = Some(now() + Duration::minutes(3));
    let mut second = i.grants[0].clone();
    second.id = "a:second".into();
    i.grants.push(second);
    let mut cooling = i.clone();
    cooling.awaiting_recheck.clear();
    assert_eq!(plan(&cooling).due_now_grant_ids(), [fable_gid("a")]);
    let (cooling, until) = unavailable(cooling);
    let read = "Waiting: Claude Code (Fable) ran out, but `z` was just reset and waits to be \
                checked again (by Mon 21 Dec 19:56 UTC at the latest); this reset may lapse \
                before that, at Mon 21 Dec 19:44 UTC.";
    let out = "Not used: the reset service is unavailable until Mon 21 Dec 19:46 UTC, and this \
               reset lapses before that, at Mon 21 Dec 19:44 UTC.";
    for (i, until, why) in [(i, waiting().until, read), (cooling, until, out)] {
        let p = plan(&i);
        for id in ["a:launch-fable", "a:second"] {
            let r = rec(&p, id);
            assert_eq!(r.reason, why, "{id}");
            assert_eq!(r.action, RecommendationAction::Wait, "{id}");
            assert_eq!(r.scheduled_at, None, "{id}");
        }
        let mut i = i.clone();
        i.usage = fable_usage(500.0);
        let p = plan(&i);
        let b = rec(&p, &fable_gid("b"));
        let waits = b
            .reason
            .starts_with("Waiting: Claude Code (Fable) ran out, but ");
        assert!(waits && !b.reason.contains("; "), "{b:?}");
        let after = until + Duration::seconds(jit::RECHECK_FLOOR_SECS);
        assert!(b.scheduled_at >= Some(after), "{b:?}");
    }
    // One the plan does not use, as it counts on a suggested one.
    let mut i = needless_only_later(Waits::Suggested);
    i.grants[1].expires_at = Some(now() + Duration::minutes(3));
    let p = plan(&unavailable(i).0);
    assert_eq!(rec(&p, &fable_gid("c")).reason, out);
}

/// `a`'s reset serves both lanes. One waits for `h`, for the other it goes now:
/// that it lapses before the wait ends changes nothing.
#[test]
fn a_reset_due_in_another_pool_goes_though_it_lapses_during_a_hold() {
    let mut i = needless_only_later(Waits::Held);
    i.grants.truncate(1);
    i.grants[0].expires_at = Some(now() + Duration::minutes(3));
    i.awaiting_recheck.insert("h".into(), waiting());
    let p = plan(&i);
    assert_eq!(p.due_now_grant_ids(), [gid("a")]);
    assert_eq!(rec(&p, &gid("a")).action, RecommendationAction::SpendNow);
}

/// The plan counts on `a`'s resets, of which one is only suggested. `b`'s
/// automatic one goes as soon as nothing holds the pool, so it is not "not
/// used", whether it helps a lot or a little, and whether it is planned for
/// later or not at all.
#[test]
fn an_automatic_reset_that_goes_after_a_hold_says_so() {
    for b_week in [40.0, 98.0] {
        for lapses in [true, false] {
            let what = format!("{b_week}, lapses: {lapses}");
            let mut i = helps_after_suggested(100.0, b_week);
            i.policy.per_grant.remove(&fable_gid("b"));
            if !lapses {
                i.grants[1].expires_at = full_reset("b").expires_at;
            }
            let mut second = i.grants[1].clone();
            second.id = "b:second".into();
            i.grants.push(second);
            assert_eq!(plan(&i).due_now_grant_ids(), ["b:launch-fable"], "{what}");
            let (held, until) = unavailable(i);
            let p = plan(&held);
            assert_eq!(p.due_now, [], "{what}");
            assert_eq!(rec(&p, &fable_gid("a")).reason, AFTER_THE_SUGGESTED);
            let b = rec(&p, &fable_gid("b"));
            let waits = "Waiting: Claude Code (Fable) ran out, but the reset service is \
                         unavailable until Mon 21 Dec 19:46 UTC; this reset may go then, if \
                         Claude Code (Fable) is still out.";
            assert!(b.reason.starts_with(waits), "{what}: {b:?}");
            assert_eq!(b.action, RecommendationAction::ScheduleAt(until), "{what}");
            assert_eq!(b.scheduled_at, Some(until), "{what}");
            // Only one goes, and it covers the pool.
            let second = rec(&p, "b:second");
            if lapses {
                let covered = "if Claude Code (Fable) is still out after that, another reset on \
                               `b` goes first and covers it.";
                assert!(second.reason.ends_with(covered), "{what}: {second:?}");
                assert_eq!(second.action, RecommendationAction::Wait, "{what}");
            }
            assert!(!second.reason.starts_with("Not used"), "{what}: {second:?}");
        }
    }
}

/// `a`'s needs a suggested one, so `b`'s, planned after it, is the one that
/// goes once nothing holds the pool.
#[test]
fn a_reset_that_needs_a_suggested_one_is_not_the_first_of_its_pool() {
    let mut i = helps_after_suggested(100.0, 40.0);
    i.policy.per_grant.remove(&fable_gid("b"));
    i.usage.extend(fable_usage(500.0));
    assert_eq!(plan(&i).due_now_grant_ids(), [fable_gid("b")]);
    let (held, until) = unavailable(i);
    let p = plan(&held);
    assert_eq!(rec(&p, &fable_gid("a")).reason, AFTER_THE_SUGGESTED);
    let b = rec(&p, &fable_gid("b"));
    assert!(
        b.reason.contains("this account goes first then"),
        "{}",
        describe(&p)
    );
    assert_eq!(b.scheduled_at, Some(until));
}

/// How many minutes from now each of `ids` is planned.
fn minutes_until<const N: usize>(p: &ResetPlan, ids: [String; N]) -> [i64; N] {
    ids.map(|id| (rec(p, &id).scheduled_at.unwrap() - now()).num_minutes())
}

/// Each reset lasts 5.5 minutes. With two of them Claude lasts 11, one more
/// than the lead time, but the second does not go before two minutes passed.
#[test]
fn a_reset_for_later_in_the_hour_is_not_shown_before_the_one_before_it() {
    let out = |id, back: i64| (id, (0.0, 180), (100.0, back * 60), true);
    let i = pool(&[out("z", 120), out("a", 100), out("c", 90)], 131.0);
    let p = plan(&i);
    assert_eq!(p.due_now_grant_ids(), [gid("z")]);
    let times = minutes_until(&p, ["z", "a", "c"].map(gid));
    assert_eq!(times, [0, 2, 4], "{}", describe(&p));
}

/// `b`'s Fable reset helps only after its full one, third in line for Claude,
/// whatever goes before it for Fable.
#[test]
fn a_reset_is_not_shown_before_the_one_on_its_account_it_counts_on() {
    let mut i = PlannerInput::new(now());
    for (id, week, back) in [
        ("z", 100.0, 120),
        ("y", 100.0, 100),
        ("b", 100.0, 90),
        ("w", 40.0, 130),
    ] {
        i.accounts.push(account(id, "pro"));
        let q = quota(id, (0.0, 180), (week, back * 60));
        i.quotas.push(with_fable(q, 100.0, back));
        if id != "w" {
            let mut full = full_reset(id);
            full.clears = vec![GrantClears::FiveHour, GrantClears::SevenDay];
            i.grants.push(full);
        }
    }
    i.grants.extend(["b", "w"].map(fable_reset));
    i.usage = usage(1000.0);
    i.usage.extend(fable_usage(500.0));
    i.api_fallback_by_provider.insert(CC, false);
    let p = plan(&i);
    assert_eq!(p.due_now_grant_ids(), [gid("z"), fable_gid("w")]);
    let claude = minutes_until(&p, ["z", "y", "b"].map(gid));
    let fable = minutes_until(&p, ["w", "b"].map(fable_gid));
    assert_eq!((claude, fable), ([0, 2, 4], [0, 6]), "{}", describe(&p));
}

/// Every fixture of two pools, under every policy and with any one account
/// held: what is due is always worth it by itself, and shown as it is. What
/// would be due without the hold never reads "not used" with it.
#[test]
fn what_is_due_is_judged_as_sent_under_every_policy() {
    let mut fixtures = vec![two_pools_out(), claude_and_fable_out(), fable_left_out()];
    for why in WAITS {
        fixtures.push(worth_nothing_alone(why));
        fixtures.push(needless_only_later(why));
    }
    for (a_week, b_week) in [(98.5, 98.0), (98.5, 88.0), (100.0, 40.0)] {
        fixtures.push(helps_after_suggested(a_week, b_week));
    }
    let modes = [ConsumeMode::Auto, ConsumeMode::SuggestOnly];
    let (mut plans, mut due) = (0, 0);
    for i in fixtures {
        let held = i.accounts.iter().map(|a| Some(a.id.clone()));
        for held in held.chain([None]) {
            for n in 0..1 << i.grants.len() {
                let mut i = i.clone();
                for (k, g) in i.grants.iter().enumerate() {
                    let mode = modes[n >> k & 1];
                    i.policy.per_grant.insert(g.id.clone(), mode);
                }
                let free = plan(&i);
                i.awaiting_recheck
                    .extend(held.iter().map(|a| (a.clone(), waiting())));
                let p = plan(&i);
                for d in &free.due_now {
                    let r = rec(&p, &d.grant_id);
                    let used = !r.reason.starts_with("Not used");
                    assert!(used, "{d:?}, {held:?} held\n{}", describe(&p));
                }
                plans += 1;
                due += p.due_now.len();
            }
        }
    }
    assert!(plans > 150 && due > 100, "{plans} plans, {due} due");
}

/// An account just reset, not read since.
fn waiting() -> RecheckHold {
    RecheckHold {
        until: now() + Duration::minutes(15),
        unclear: false,
        running: false,
        from_ledger: false,
    }
}

thread_local! {
    static LOGGED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Keeps what each thread logs at info or above apart. Process-wide: one set
/// for a single test can miss a line another test's thread logged first.
struct Logged;

impl Logged {
    fn listen() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::subscriber::set_global_default(Logged).unwrap());
        Self::take();
    }

    /// What this thread logged since the last call.
    fn take() -> Vec<String> {
        LOGGED.with(|l| std::mem::take(&mut *l.borrow_mut()))
    }
}

impl tracing::Subscriber for Logged {
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        *meta.level() <= tracing::Level::INFO
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                self.0 += &format!("{}={v:?} ", f.name());
            }
        }
        let mut text = Text(String::new());
        event.record(&mut text);
        let _ = LOGGED.try_with(|l| l.borrow_mut().push(text.0));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

// ---------------------------------------------------------------- nudges (P1-1)

fn secs(s: f64) -> std::time::Duration {
    std::time::Duration::from_secs_f64(s)
}

/// A running scheduler loop (60 s ticks) on an empty fleet.
fn running() -> (
    Arc<AutoConsumeScheduler>,
    Arc<Source>,
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<()>,
) {
    let (sched, _, source) = scheduler(PlannerInput::new(now()));
    let sched = Arc::new(sched);
    let (stop, rx) = tokio::sync::watch::channel(false);
    let handle = sched.clone().spawn_until(secs(60.0), rx);
    (sched, source, stop, handle)
}

#[tokio::test(start_paused = true)]
async fn p1_1_a_storm_of_nudges_runs_at_most_two_passes() {
    let t0 = tokio::time::Instant::now();
    let (sched, source, stop, handle) = running();
    // The first tick's pass, then quiet until 30 s.
    tokio::time::sleep_until(t0 + secs(30.0)).await;
    assert_eq!(source.starts.lock().len(), 1);
    // 100 nudges within one second.
    for _ in 0..100 {
        sched.nudge();
        tokio::time::sleep(secs(0.01)).await;
    }
    tokio::time::sleep_until(t0 + secs(55.0)).await;
    let starts: Vec<tokio::time::Instant> = source.starts.lock()[1..].to_vec();
    assert!(
        (1..=2).contains(&starts.len()),
        "{:?}",
        starts.iter().map(|s| *s - t0).collect::<Vec<_>>()
    );
    if let [a, b] = starts[..] {
        assert!(b - a >= secs(15.0), "{:?}", b - a);
    }
    stop.send(true).unwrap();
    handle.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn p1_1_a_nudge_inside_the_gap_is_deferred_to_its_end() {
    let t0 = tokio::time::Instant::now();
    let (sched, source, stop, handle) = running();
    tokio::time::sleep_until(t0 + secs(5.0)).await;
    let first = source.starts.lock().clone();
    assert_eq!(first.len(), 1);
    sched.nudge();
    tokio::time::sleep_until(t0 + secs(40.0)).await;
    let starts = source.starts.lock().clone();
    assert_eq!(
        starts.len(),
        2,
        "{:?}",
        starts.iter().map(|s| *s - t0).collect::<Vec<_>>()
    );
    let gap = starts[1] - starts[0];
    assert!(gap >= secs(15.0) && gap <= secs(16.0), "{gap:?}");
    stop.send(true).unwrap();
    handle.await.unwrap();
}

/// A pass that panics is over, and the next one comes at its usual time.
#[tokio::test(start_paused = true)]
async fn the_loop_outlives_a_pass_that_panics() {
    for until_stopped in [true, false] {
        Logged::listen();
        let (sched, _, source) = scheduler(PlannerInput::new(now()));
        let sched = Arc::new(sched);
        source.before_read(1, |_| {
            let quoted = "{token: hunter2}";
            panic!("cannot read reply {quoted}")
        });
        let t0 = tokio::time::Instant::now();
        let (stop, rx) = tokio::sync::watch::channel(false);
        let handle = if until_stopped {
            sched.clone().spawn_until(secs(60.0), rx)
        } else {
            sched.clone().spawn(secs(60.0))
        };
        tokio::time::sleep_until(t0 + secs(59.0)).await;
        assert_eq!(source.starts.lock().len(), 1, "no retry before its time");
        assert!(sched.latest_plan().is_none());
        tokio::time::sleep_until(t0 + secs(61.0)).await;
        assert_eq!(source.starts.lock().len(), 2);
        assert!(sched.latest_plan().is_some());

        let lines = Logged::take();
        let count = |text: &str| lines.iter().filter(|l| l.contains(text)).count();
        assert_eq!(count("a reset planner pass ended unexpectedly"), 1);
        assert_eq!(count("hunter2"), 0, "{lines:?}");
        assert!(!handle.is_finished());
        if until_stopped {
            stop.send(true).unwrap();
            handle.await.unwrap();
        } else {
            handle.abort();
        }
    }
}

// ---------------------------------------------------------------- harness

struct Source {
    input: Mutex<PlannerInput>,
    /// When each pass asked for its input (the pass starts).
    starts: Mutex<Vec<tokio::time::Instant>>,
    /// Nothing can be read any more.
    fails: Mutex<bool>,
    /// Done right before the read of this number: a pass reads once to plan
    /// (1), then once for each reset it looks at again.
    before_read: Mutex<Option<(usize, Meanwhile)>>,
}

type Meanwhile = Box<dyn FnOnce(&mut PlannerInput) + Send>;

impl Source {
    fn before_read(&self, n: usize, f: impl FnOnce(&mut PlannerInput) + Send + 'static) {
        *self.before_read.lock() = Some((n, Box::new(f)));
    }
}

#[async_trait]
impl PlannerInputSource for Source {
    async fn planner_input(
        &self,
        now: DateTime<Utc>,
    ) -> pill_router_core::CoreResult<PlannerInput> {
        self.starts.lock().push(tokio::time::Instant::now());
        let reads = self.starts.lock().len();
        let due = self.before_read.lock().take_if(|(n, _)| *n == reads);
        if let Some((_, f)) = due {
            f(&mut self.input.lock());
        }
        if *self.fails.lock() {
            return Err(pill_router_core::CoreError::Invalid("unreadable".into()));
        }
        let mut i = self.input.lock().clone();
        i.now = now;
        Ok(i)
    }
}

struct Redeemer {
    calls: Mutex<Vec<String>>,
    /// Grant ids the provider turns down.
    reject: Mutex<Vec<String>>,
    /// Grant ids the provider gives no clear answer for.
    unclear: Mutex<Vec<String>>,
    /// Grant ids whose request is never sent.
    unsent: Mutex<Vec<String>>,
    /// Grant ids whose account needs to be signed in again.
    signed_out: Mutex<Vec<String>>,
    /// Grant ids whose request the provider turns away unjudged.
    refuse: Mutex<Vec<String>>,
    /// The redeem endpoint is cooling down for this long.
    cooling: Mutex<Option<std::time::Duration>>,
    /// Each call takes this long.
    delay: Mutex<Option<std::time::Duration>>,
    /// The next call says that it was sent, and waits to be answered.
    held: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

impl Redeemer {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }

    /// Hold the next call open: when it was sent, and how to let it go on.
    fn hold_next(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (sent, was_sent) = oneshot::channel();
        let (answer, answered) = oneshot::channel();
        *self.held.lock() = Some((sent, answered));
        (was_sent, answer)
    }
}

#[async_trait]
impl GrantRedeemer for Redeemer {
    async fn redeem(
        &self,
        _account: &AccountConfig,
        grant: &BankedGrant,
        _request_id: &str,
    ) -> RedeemOutcome {
        self.calls.lock().push(grant.id.clone());
        let delay = *self.delay.lock();
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        let held = self.held.lock().take();
        if let Some((sent, answered)) = held {
            sent.send(()).unwrap();
            answered.await.unwrap();
        }
        if self.reject.lock().contains(&grant.id) {
            return RedeemOutcome::Rejected {
                reason: "not allowed".into(),
            };
        }
        if self.unclear.lock().contains(&grant.id) {
            return RedeemOutcome::Ambiguous {
                reason: "timed out".into(),
            };
        }
        if self.unsent.lock().contains(&grant.id) {
            // Without the marker: the executor sees to it.
            return RedeemOutcome::NotSent {
                reason: "no token".into(),
            };
        }
        if self.signed_out.lock().contains(&grant.id) {
            return RedeemOutcome::NotSent {
                reason: sign_in_needed_detail("no token"),
            };
        }
        if self.refuse.lock().contains(&grant.id) {
            return RedeemOutcome::Refused {
                reason: "HTTP 403".into(),
            };
        }
        RedeemOutcome::Redeemed {
            detail: "ok".into(),
        }
    }

    fn cooling_down(&self) -> Option<std::time::Duration> {
        *self.cooling.lock()
    }
}

fn scheduler(i: PlannerInput) -> (AutoConsumeScheduler, Arc<Redeemer>, Arc<Source>) {
    scheduler_on(i, Database::open_in_memory().unwrap())
}

fn redeemer() -> Arc<Redeemer> {
    Arc::new(Redeemer {
        calls: Mutex::new(Vec::new()),
        reject: Mutex::new(Vec::new()),
        unclear: Mutex::new(Vec::new()),
        unsent: Mutex::new(Vec::new()),
        signed_out: Mutex::new(Vec::new()),
        refuse: Mutex::new(Vec::new()),
        cooling: Mutex::new(None),
        delay: Mutex::new(None),
        held: Mutex::new(None),
    })
}

/// [`scheduler`] on the ledger `db`: as after a restart, when `db` is one
/// an earlier scheduler used.
fn scheduler_on(
    i: PlannerInput,
    db: Database,
) -> (AutoConsumeScheduler, Arc<Redeemer>, Arc<Source>) {
    scheduler_with(i, RedemptionExecutor::new(db))
}

fn scheduler_with(
    i: PlannerInput,
    exec: RedemptionExecutor,
) -> (AutoConsumeScheduler, Arc<Redeemer>, Arc<Source>) {
    let source = Arc::new(Source {
        input: Mutex::new(i),
        starts: Mutex::new(Vec::new()),
        fails: Mutex::new(false),
        before_read: Mutex::new(None),
    });
    let mock = redeemer();
    let exec = Arc::new(
        exec.with_redeemer(CC, mock.clone())
            .with_redeemer(CX, mock.clone())
            .with_redeemer(AG, mock.clone()),
    );
    (
        AutoConsumeScheduler::new(source.clone(), exec, None),
        mock,
        source,
    )
}
