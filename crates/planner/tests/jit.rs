//! Just-in-time banked-reset redemption (owner policy, December 2026):
//! a reset is spent only when a pool runs out, one at a time, on the blocked
//! account that refills last, weekly-blocked accounts first, never one that
//! refills on its own within the hour.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use std::sync::Arc;

use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{
    BankedGrant, ConsumeMode, EffectiveConsume, GrantClears, GrantRedeemer, GrantScope,
    RedeemOutcome,
};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::storage::Database;
use pill_router_core::usage::UsageRollup;
use pill_router_planner::jit::{pool_lanes, pool_state};
use pill_router_planner::*;

const CC: SubscriptionProvider = SubscriptionProvider::ClaudeCode;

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
    assert_eq!(plan.due_now_grant_id, None, "{}", describe(&plan));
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
        p.due_now_grant_id,
        spent_now(p).len(),
        at_zero,
        run.redemptions.len(),
        before_expiry,
        run.redemptions.iter().map(|r| r.hour).min(),
    );
    assert_eq!(p.due_now_grant_id, None);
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
    assert_eq!(
        p.due_now_grant_id.as_deref(),
        Some(gid("a").as_str()),
        "{}",
        describe(&p)
    );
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
    // `a` (back in 100h) and `b` (back in 50h) are both spent. One reset
    // carries the pool for a while; the next goes to `b` once it runs out
    // again, never at the same time.
    let i = pool(
        &[
            ("a", (0.0, 180), (100.0, 100 * 60), true),
            ("b", (0.0, 180), (100.0, 50 * 60), true),
        ],
        2.0,
    );
    let run = plan_run(&i);
    let p = &run.plan;
    assert_eq!(p.due_now_grant_id.as_deref(), Some(gid("a").as_str()));
    let order: Vec<(String, usize)> = run
        .redemptions
        .iter()
        .map(|r| (run.world.grants[r.grant_index].grant.id.clone(), r.hour))
        .collect();
    assert_eq!(order.first().map(|o| o.0.as_str()), Some(gid("a").as_str()));
    assert_eq!(order[0].1, 0);
    if let Some((id, h)) = order.get(1) {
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
}

#[tokio::test]
async fn u3_the_executor_looks_again_only_after_a_fresh_poll_or_two_minutes() {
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
    // A fresh poll of `a` (still spent): the pool is out again, so `b`'s
    // reset goes now.
    let t2 = now() + Duration::seconds(60);
    for q in &mut after.quotas {
        q.updated_at = t2;
    }
    *source.input.lock() = after.clone();
    let third = sched.run_once(t2).await.unwrap();
    assert_eq!(third.redemptions.len(), 1, "{:?}", third.redemptions);
    assert_eq!(third.redemptions[0].grant_id, gid("b"));
    assert_eq!(mock.calls().len(), 2);
}

#[test]
fn u3_an_account_back_within_the_hour_is_never_reset_and_the_pool_waits() {
    let i = pool(
        &[
            ("c", (0.0, 180), (100.0, 30), true),
            ("d", (0.0, 180), (100.0, 20), true),
        ],
        2.0,
    );
    let p = plan(&i);
    assert_eq!(p.due_now_grant_id, None, "{}", describe(&p));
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
    if r.action == RecommendationAction::Wait {
        assert!(
            r.reason.starts_with("Not used: `c` refills on its own at"),
            "{}",
            r.reason
        );
    }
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
    assert_eq!(
        p.due_now_grant_id.as_deref(),
        Some(gid("b").as_str()),
        "{}",
        describe(&p)
    );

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
    assert_eq!(
        p.due_now_grant_id.as_deref(),
        Some(gid("a").as_str()),
        "{}",
        describe(&p)
    );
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
        p.due_now_grant_id.as_deref(),
        Some(gid("a").as_str()),
        "{m} min: {}",
        describe(&p)
    );

    let slow = nearly_out(0.2);
    let m = minutes_left(&slow);
    assert!(m > 120.0, "{m}");
    let p = plan(&slow);
    assert_eq!(p.due_now_grant_id, None, "{m} min: {}", describe(&p));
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
    let due = run.plan.due_now_grant_id.clone().expect("one due now");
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
    assert_eq!(p.due_now_grant_id, None);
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
    assert_eq!(p.due_now_grant_id, None);
    assert_eq!(spent_now(&p), vec![gid("a").as_str()], "{}", describe(&p));
    assert!(rec(&p, &gid("a")).reason.contains("only a suggestion"));
    let (sched, mock, _) = scheduler(i);
    assert!(sched.run_once(now()).await.unwrap().redemptions.is_empty());
    assert!(mock.calls().is_empty());
}

// ---------------------------------------------------------------- harness

struct Source {
    input: Mutex<PlannerInput>,
}

#[async_trait]
impl PlannerInputSource for Source {
    async fn planner_input(
        &self,
        now: DateTime<Utc>,
    ) -> pill_router_core::CoreResult<PlannerInput> {
        let mut i = self.input.lock().clone();
        i.now = now;
        Ok(i)
    }
}

struct Redeemer {
    calls: Mutex<Vec<String>>,
}

impl Redeemer {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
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
        RedeemOutcome::Redeemed {
            detail: "ok".into(),
        }
    }
}

fn scheduler(i: PlannerInput) -> (AutoConsumeScheduler, Arc<Redeemer>, Arc<Source>) {
    let source = Arc::new(Source {
        input: Mutex::new(i),
    });
    let mock = Arc::new(Redeemer {
        calls: Mutex::new(Vec::new()),
    });
    let exec = Arc::new(
        RedemptionExecutor::new(Database::open_in_memory().unwrap())
            .with_redeemer(CC, mock.clone()),
    );
    (
        AutoConsumeScheduler::new(source.clone(), exec, None),
        mock,
        source,
    )
}
