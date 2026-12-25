//! End-to-end planner scenarios: rescue, blip immunity, clock semantics,
//! expiry harvest, reset-prep hints, policy and idempotent redemption.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use std::sync::Arc;

use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{
    BankedGrant, ConsumeMode, EffectiveConsume, GrantClears, GrantRedeemer, GrantScope,
    GrantStateProbe, RedeemOutcome, sign_in_needed_detail,
};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{HintBoard, PriorityBoard, RoutingHintKind, RoutingPriority};
use pill_router_core::storage::{Database, RedemptionStatus};
use pill_router_core::usage::UsageRollup;
use pill_router_planner::calibration::nominal_window_usd;
use pill_router_planner::simulator::RedemptionEvent;
use pill_router_planner::*;

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-07T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn account(id: &str, provider: SubscriptionProvider) -> AccountConfig {
    AccountConfig {
        id: id.into(),
        provider,
        label: String::new(),
        enabled: true,
        http_oauth_enabled: false,
        plan_tier: "pro".into(), // nominal: $120 / 7d, $12 / 5h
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

/// Flat `usd_per_hour` of demand on `target` for the last 7 days.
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

fn grant(id: &str, acct: &str, provider: SubscriptionProvider) -> BankedGrant {
    BankedGrant {
        id: id.into(),
        account_id: acct.into(),
        provider,
        label: "reset".into(),
        scope: GrantScope::AllModels,
        clears: vec![GrantClears::FiveHour, GrantClears::SevenDay],
        gives_back_weekly: false,
        restarts_week: provider == SubscriptionProvider::Codex,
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

fn rec<'a>(p: &'a ResetPlan, id: &str) -> &'a GrantRecommendation {
    p.recommendations.iter().find(|r| r.grant_id == id).unwrap()
}

fn claude_dry() -> PlannerInput {
    let p = SubscriptionProvider::ClaudeCode;
    input(
        vec![account("a", p)],
        vec![quota("a", p, (0.0, 3), (100.0, 96))],
        vec![grant("g", "a", p)],
        flat_usage("acct:a", "claude-opus-5-5", 1.0),
    )
}

#[test]
fn shortfall_rescue_spends_now_when_weekly_runs_dry() {
    let plan = plan(&claude_dry());
    let r = rec(&plan, "g");
    assert_eq!(r.action, RecommendationAction::SpendNow, "{}", r.reason);
    assert_eq!(r.trigger, RecommendationTrigger::ShortfallRescue);
    assert_eq!(r.effective_mode, EffectiveConsume::Auto);
    assert!(r.hours_gained >= 90.0, "{}", r.hours_gained);
    assert!(r.api_usd_saved > 90.0);
    assert_eq!(r.forfeited_refill_usd, 0.0);
    assert!(
        r.reason.starts_with("Used now: Claude Code ran out"),
        "{}",
        r.reason
    );
    let rw = &plan.runway[0];
    assert!(rw.days_runway < 0.1);
    assert!(rw.days_runway_with_resets > rw.days_runway);
    assert!(rw.reason.contains("runs dry"), "{}", rw.reason);
    assert!(
        plan.summary.contains("1 reset(s) to spend now"),
        "{}",
        plan.summary
    );
    assert!(plan.value.net_value_usd > 0.0);
    assert_eq!(plan.horizon_hours, 14 * 24);
    assert!(!plan.forecast.points.is_empty());
}

#[test]
fn a_five_hour_block_is_lifted_only_once_the_pool_is_out_and_not_within_the_hour() {
    // The only account's 5h window is full for 3 more hours with most of its
    // week left: no weekly-blocked account holds a reset, so the 5h block
    // is lifted (owner rule J4).
    let p = SubscriptionProvider::ClaudeCode;
    let i = input(
        vec![account("a", p)],
        vec![quota("a", p, (100.0, 3), (20.0, 120))],
        vec![grant("g", "a", p)],
        flat_usage("acct:a", "claude-opus-5-5", 0.1),
    );
    let plan = plan(&i);
    let r = rec(&plan, "g");
    assert_eq!(r.action, RecommendationAction::SpendNow, "{}", r.reason);
    assert!(r.reason.contains("5h limit refills last"), "{}", r.reason);
    // Back within the hour: the pool waits for it.
    let mut soon = i.clone();
    soon.quotas = vec![quota("a", p, (100.0, 1), (20.0, 120))];
    let plan = pill_router_planner::plan(&soon);
    let r = rec(&plan, "g");
    assert_eq!(r.action, RecommendationAction::Wait, "{}", r.reason);
    assert!(
        r.reason.starts_with("Not used: `a` refills on its own"),
        "{}",
        r.reason
    );
}

#[test]
fn anthropic_keeps_clock_openai_restart_is_penalized() {
    // Same situation: weekly exhausted, natural reset in 24h, $1/h demand.
    let build = |provider: SubscriptionProvider| {
        input(
            vec![account("a", provider)],
            vec![quota("a", provider, (0.0, 3), (100.0, 24))],
            vec![grant("g", "a", provider)],
            flat_usage("acct:a", "claude-opus-5-5", 1.0),
        )
    };
    let mut anthropic = build(SubscriptionProvider::ClaudeCode);
    let mut openai = build(SubscriptionProvider::Codex);
    // make the model resolve to each provider's own account
    for r in &mut openai.usage {
        r.model = "gpt-6-astra".into();
    }
    for r in &mut anthropic.usage {
        r.model = "claude-opus-5-5".into();
    }
    let va = evaluate_schedule(&anthropic, &[("g", 0)]);
    let vo = evaluate_schedule(&openai, &[("g", 0)]);
    assert_eq!(va.forfeited_natural_refill_usd, 0.0);
    let expected = 120.0 * (1.0 - 24.0 / 168.0);
    assert!(
        (vo.forfeited_natural_refill_usd - expected).abs() < 1e-6,
        "{vo:?}"
    );
    assert!(
        va.net_value_usd > vo.net_value_usd + 50.0,
        "{va:?} vs {vo:?}"
    );

    // Redeeming the Anthropic grant now is worth it on its own (24h of runway, no forfeit)...
    assert!(
        va.recovered_working_hours >= 23.0 && va.avoided_api_fallback_usd > 20.0,
        "{va:?}"
    );
    // ...while the OpenAI restart now buys nothing over the horizon and forfeits the refill.
    assert!(vo.net_value_usd < 0.0, "{vo:?}");
    let pa = plan(&anthropic);
    let ra = rec(&pa, "g");
    // Over 14 days the optimizer may hold it for the larger later shortfall; either way no forfeit.
    assert!(
        matches!(
            ra.action,
            RecommendationAction::SpendNow | RecommendationAction::ScheduleAt(_)
        ),
        "{ra:?}"
    );
    assert_eq!(ra.forfeited_refill_usd, 0.0);
    assert!(ra.net_value_usd > 0.0);
    let po = plan(&openai);
    let ro = rec(&po, "g");
    // Just in time: the pool is out now and this is its only account, so
    // the week is restarted now, and the refill it gives up is reported.
    assert_eq!(ro.action, RecommendationAction::SpendNow, "{}", ro.reason);
    assert!(
        (ro.forfeited_refill_usd - vo.forfeited_natural_refill_usd).abs() < 1e-6,
        "{ro:?}"
    );
    assert!(ro.reason.contains("natural refill"), "{}", ro.reason);
}

#[test]
fn openai_credit_redeemed_right_after_natural_reset_is_not_penalized() {
    let p = SubscriptionProvider::Codex;
    let i = input(
        vec![account("a", p)],
        // exhausted with 160h of the week still ahead (just reset, then drained)
        vec![quota("a", p, (0.0, 3), (100.0, 160))],
        vec![grant("g", "a", p)],
        flat_usage("acct:a", "gpt-6-astra", 1.0),
    );
    let v = evaluate_schedule(&i, &[("g", 0)]);
    assert!(
        v.forfeited_natural_refill_usd < 120.0 * 0.05 + 1e-9,
        "{v:?}"
    );
    let plan = plan(&i);
    assert_eq!(
        rec(&plan, "g").action,
        RecommendationAction::SpendNow,
        "{}",
        rec(&plan, "g").reason
    );
}

#[test]
fn an_expiring_grant_is_never_spent_while_the_account_still_serves() {
    // Just in time: a grant lapsing in 48h on an account with 40% of its
    // week left is not spent early to "harvest" it. It goes only once the
    // pool runs out, and lapses if it never does.
    let p = SubscriptionProvider::ClaudeCode;
    let mut g = grant("g", "a", p);
    g.clears = vec![GrantClears::SevenDay];
    g.expires_at = Some(now() + Duration::hours(48));
    let i = input(
        vec![account("a", p)],
        vec![quota("a", p, (0.0, 3), (60.0, 120))],
        vec![g.clone()],
        flat_usage("acct:a", "claude-opus-5-5", 0.2),
    );
    let plan = plan(&i);
    let r = rec(&plan, "g");
    assert!(
        !matches!(
            r.action,
            RecommendationAction::SpendNow | RecommendationAction::Harvest
        ),
        "{r:?}"
    );
    match r.action {
        RecommendationAction::ScheduleAt(t) => {
            assert!(t > now() && t < g.expires_at.unwrap(), "{t}");
            assert!(
                r.reason.starts_with("Waits until Claude Code runs out"),
                "{}",
                r.reason
            );
        }
        _ => assert!(r.reason.contains("lapses unused"), "{}", r.reason),
    }

    // Expiring within the hour, with the account still serving: not spent.
    let mut g2 = g.clone();
    g2.expires_at = Some(now() + Duration::minutes(30));
    let mut i2 = i.clone();
    i2.grants = vec![g2];
    let p2 = pill_router_planner::plan(&i2);
    assert_eq!(
        rec(&p2, "g").action,
        RecommendationAction::Wait,
        "{}",
        rec(&p2, "g").reason
    );

    // Nothing used: never spent.
    let mut i3 = i.clone();
    i3.quotas = vec![quota("a", p, (0.0, 3), (0.0, 120))];
    i3.usage.clear();
    let p3 = pill_router_planner::plan(&i3);
    assert_eq!(
        rec(&p3, "g").action,
        RecommendationAction::Wait,
        "{}",
        rec(&p3, "g").reason
    );
}

#[test]
fn reset_prep_hints_for_both_kinds() {
    let codex = SubscriptionProvider::Codex;
    let claude = SubscriptionProvider::ClaudeCode;
    let mut limit_grant = grant("gl", "c", claude);
    limit_grant.requires_limit = true;
    limit_grant.expires_at = Some(now() + Duration::hours(48));
    let i = input(
        vec![account("x", codex), account("c", claude)],
        vec![
            // freshly reset: 160h of 168h ahead
            quota("x", codex, (0.0, 3), (5.0, 160)),
            quota("c", claude, (10.0, 3), (50.0, 100)),
        ],
        vec![grant("gx", "x", codex), limit_grant],
        [
            flat_usage("acct:x", "gpt-6-astra", 0.5),
            // `c`'s $60 left runs out in ~40h, before its week comes back
            // (100h): the just-in-time plan spends `gl` then.
            flat_usage("acct:c", "claude-opus-5-5", 1.5),
        ]
        .concat(),
    );
    let plan = plan(&i);
    let drain = plan
        .routing_hints
        .iter()
        .find(|h| h.kind == RoutingHintKind::DrainForRestartCredit)
        .expect("drain hint");
    assert_eq!(drain.account_id, "x");
    assert!(drain.reason.contains("week-restart credit"));
    let reach = plan
        .routing_hints
        .iter()
        .find(|h| h.kind == RoutingHintKind::ReachLimitForExpiringGrant)
        .expect("reach-limit hint");
    assert_eq!(reach.account_id, "c");
    assert!(reach.expires_at > now());
    assert!(
        reach.reason.contains("the forecast needs it"),
        "{}",
        reach.reason
    );

    // Expiring alone no longer steers traffic: at $0.5/h `c` never runs
    // out before its week comes back, so `gl` is never needed and lapses.
    let mut idle = i.clone();
    idle.usage = [
        flat_usage("acct:x", "gpt-6-astra", 0.5),
        flat_usage("acct:c", "claude-opus-5-5", 0.5),
    ]
    .concat();
    let p_idle = pill_router_planner::plan(&idle);
    assert!(
        p_idle
            .routing_hints
            .iter()
            .all(|h| h.kind != RoutingHintKind::ReachLimitForExpiringGrant),
        "{:?}",
        p_idle.routing_hints
    );

    // a Hold on the grant suppresses its hint
    let mut held = i.clone();
    held.policy.per_grant.insert("gl".into(), ConsumeMode::Hold);
    let p2 = pill_router_planner::plan(&held);
    assert!(
        p2.routing_hints
            .iter()
            .all(|h| h.kind != RoutingHintKind::ReachLimitForExpiringGrant)
    );
    assert_eq!(rec(&p2, "gl").action, RecommendationAction::Hold);
}

/// Mock redeemer recording every call and request id.
struct MockRedeemer {
    calls: Mutex<Vec<String>>,
    script: Mutex<Vec<RedeemOutcome>>,
}

impl MockRedeemer {
    fn new(script: Vec<RedeemOutcome>) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            script: Mutex::new(script),
        })
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }
}

#[async_trait]
impl GrantRedeemer for MockRedeemer {
    async fn redeem(
        &self,
        _account: &AccountConfig,
        _grant: &BankedGrant,
        request_id: &str,
    ) -> RedeemOutcome {
        self.calls.lock().push(request_id.to_string());
        let mut s = self.script.lock();
        if s.is_empty() {
            RedeemOutcome::Redeemed {
                detail: "ok".into(),
            }
        } else {
            s.remove(0)
        }
    }
}

#[tokio::test]
async fn auto_consume_on_by_default_and_overrides_block_execution() {
    let base = claude_dry();
    let plan = plan(&base);
    assert!(base.policy.auto_consume_enabled);

    // default: spends
    let mock = MockRedeemer::new(vec![]);
    let exec = RedemptionExecutor::new(Database::open_in_memory().unwrap())
        .with_redeemer(SubscriptionProvider::ClaudeCode, mock.clone());
    let done = exec
        .execute_due(&plan, &base.accounts, &base.grants, &base.policy, now())
        .await;
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].status, RedemptionStatus::Redeemed);
    assert_eq!(mock.calls().len(), 1);

    // global OFF: suggest only, nothing spent
    let mock = MockRedeemer::new(vec![]);
    let exec = RedemptionExecutor::new(Database::open_in_memory().unwrap())
        .with_redeemer(SubscriptionProvider::ClaudeCode, mock.clone());
    let mut off = base.policy.clone();
    off.auto_consume_enabled = false;
    assert!(
        exec.execute_due(&plan, &base.accounts, &base.grants, &off, now())
            .await
            .is_empty()
    );
    assert!(mock.calls().is_empty());
    let mut i_off = base.clone();
    i_off.policy = off;
    let p_off = pill_router_planner::plan(&i_off);
    assert_eq!(
        rec(&p_off, "g").effective_mode,
        EffectiveConsume::SuggestOnly
    );
    assert!(rec(&p_off, "g").reason.contains("only a suggestion"));

    // per-grant Hold: nothing spent even with auto on
    let mut hold = base.policy.clone();
    hold.per_grant.insert("g".into(), ConsumeMode::Hold);
    assert!(
        exec.execute_due(&plan, &base.accounts, &base.grants, &hold, now())
            .await
            .is_empty()
    );
    assert!(mock.calls().is_empty());
}

#[tokio::test]
async fn auto_consume_skips_resting_accounts_but_manual_spends_go_through() {
    let base = claude_dry();
    let plan = plan(&base);
    let board = Arc::new(PriorityBoard::new());
    board.set("a", RoutingPriority::Rest);
    let mock = MockRedeemer::new(vec![]);
    let exec = RedemptionExecutor::new(Database::open_in_memory().unwrap())
        .with_redeemer(SubscriptionProvider::ClaudeCode, mock.clone())
        .with_priorities(board.clone());

    // Resting: the due automatic spend is skipped, nothing is sent.
    assert!(
        exec.execute_due(&plan, &base.accounts, &base.grants, &base.policy, now())
            .await
            .is_empty()
    );
    assert!(mock.calls().is_empty());

    // Save-for-last is still in rotation: spent as usual.
    board.set("a", RoutingPriority::SaveForLast);
    let done = exec
        .execute_due(&plan, &base.accounts, &base.grants, &base.policy, now())
        .await;
    assert_eq!(done.len(), 1);
    assert_eq!(mock.calls().len(), 1);

    // An operator's manual spend on a resting account is allowed.
    let mock = MockRedeemer::new(vec![]);
    let exec = RedemptionExecutor::new(Database::open_in_memory().unwrap())
        .with_redeemer(SubscriptionProvider::ClaudeCode, mock.clone())
        .with_priorities(board.clone());
    board.set("a", RoutingPriority::Rest);
    let r = exec
        .redeem(&base.accounts[0], &base.grants[0], "manual")
        .await
        .unwrap();
    assert_eq!(r.status, RedemptionStatus::Redeemed);
    assert_eq!(mock.calls().len(), 1);
}

#[tokio::test]
async fn redemption_is_idempotent_across_ambiguous_retries() {
    let p = SubscriptionProvider::Codex;
    let acct = account("a", p);
    let mut g = grant("g_1", "a", p);
    g.resets_left = 2;
    let mock = MockRedeemer::new(vec![
        RedeemOutcome::Ambiguous {
            reason: "timeout".into(),
        },
        RedeemOutcome::Redeemed {
            detail: "ok".into(),
        },
    ]);
    let db = Database::open_in_memory().unwrap();
    let exec = RedemptionExecutor::new(db.clone()).with_redeemer(p, mock.clone());

    let first = exec.redeem(&acct, &g, "manual").await.unwrap();
    assert_eq!(first.status, RedemptionStatus::Ambiguous);
    assert_eq!(first.request_id, "rdm_g_1_2", "deterministic request id");
    let second = exec.redeem(&acct, &g, "manual").await.unwrap();
    assert_eq!(second.status, RedemptionStatus::Redeemed);
    assert_eq!(
        second.request_id, first.request_id,
        "retry must reuse the request id"
    );
    assert_eq!(second.attempts, 2);
    let calls = mock.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);

    // stale grant data (same resets_left): never re-sent
    let third = exec.redeem(&acct, &g, "auto").await.unwrap();
    assert_eq!(third.request_id, first.request_id);
    assert_eq!(mock.calls().len(), 2);

    // the provider now reports one reset left: a new, distinct request is allowed
    g.resets_left = 1;
    let fourth = exec.redeem(&acct, &g, "auto").await.unwrap();
    assert_ne!(fourth.request_id, first.request_id);
    assert_eq!(mock.calls().len(), 3);

    // a rejected attempt is not "redeemed": the next try gets a fresh request id
    let mock2 = MockRedeemer::new(vec![RedeemOutcome::Rejected {
        reason: "not at limit".into(),
    }]);
    let exec2 = RedemptionExecutor::new(Database::open_in_memory().unwrap())
        .with_redeemer(p, mock2.clone());
    let r1 = exec2.redeem(&acct, &g, "auto").await.unwrap();
    assert_eq!(r1.status, RedemptionStatus::Rejected);
    let r2 = exec2.redeem(&acct, &g, "auto").await.unwrap();
    assert_eq!(r2.status, RedemptionStatus::Redeemed);
    assert_ne!(r1.request_id, r2.request_id);

    // wrong account is refused; missing redeemer is refused
    assert!(exec.redeem(&account("other", p), &g, "auto").await.is_err());
    let none = RedemptionExecutor::new(Database::open_in_memory().unwrap());
    assert!(none.redeem(&acct, &g, "auto").await.is_err());
}

#[tokio::test]
async fn every_redemption_outcome_is_logged_in_plain_words() {
    use pill_router_core::events::{ActivityEventKind, ActivityQuery, ActivitySeverity};
    let p = SubscriptionProvider::Codex;
    let mut acct = account("a", p);
    acct.label = "Work".into();
    let mut g = grant("g_1", "a", p);
    g.resets_left = 2;
    let mock = MockRedeemer::new(vec![
        RedeemOutcome::Ambiguous {
            reason: "upstream said {\"error\":\"timeout\"}".into(),
        },
        RedeemOutcome::Redeemed {
            detail: "ok".into(),
        },
        RedeemOutcome::Rejected {
            reason: "not at limit".into(),
        },
    ]);
    let db = Database::open_in_memory().unwrap();
    let exec = RedemptionExecutor::new(db.clone()).with_redeemer(p, mock.clone());
    let events = || {
        db.query_activity_events(&ActivityQuery::default())
            .unwrap()
            .events
    };

    exec.redeem(&acct, &g, "manual").await.unwrap();
    exec.redeem(&acct, &g, "manual").await.unwrap();
    // Already confirmed: nothing sent, nothing logged.
    exec.redeem(&acct, &g, "auto").await.unwrap();
    g.resets_left = 1;
    exec.redeem(&acct, &g, "auto").await.unwrap();

    let ev = events();
    assert_eq!(ev.len(), 3, "{ev:?}");
    assert!(
        ev.iter()
            .all(|e| e.kind == ActivityEventKind::ResetRedeemed)
    );
    // Newest first.
    assert_eq!(ev[0].severity, ActivitySeverity::Error);
    assert_eq!(
        ev[0].summary,
        "A banked reset on Work was turned down by the provider"
    );
    assert_eq!(ev[0].detail.as_ref().unwrap()["trigger"], "auto");
    assert_eq!(ev[1].severity, ActivitySeverity::Info);
    assert_eq!(ev[1].summary, "Used a banked reset on Work");
    assert_eq!(ev[1].detail.as_ref().unwrap()["grant_id"], "g_1");
    assert_eq!(ev[2].severity, ActivitySeverity::Warn);
    assert!(ev[2].summary.contains("may not have gone through"));
    for e in &ev {
        assert_eq!(e.account_id.as_deref(), Some("a"));
        assert_eq!(e.provider.as_deref(), Some("codex"));
        // The provider's wording never reaches the log.
        assert!(!e.summary.contains("timeout") && !e.summary.contains('{'));
        assert!(!e.detail.as_ref().unwrap().to_string().contains("timeout"));
    }
}

/// A reset that was never sent is not logged as turned down. One that may
/// have gone through on an earlier try still reads that way.
#[tokio::test]
async fn an_unsent_reset_is_logged_as_not_sent() {
    use pill_router_core::events::{ActivityQuery, ActivitySeverity};
    let p = SubscriptionProvider::Codex;
    let mut acct = account("a", p);
    acct.label = "Work".into();
    let unsent = || RedeemOutcome::NotSent {
        reason: "no token".into(),
    };
    let unclear = RedeemOutcome::Ambiguous {
        reason: "timeout".into(),
    };
    let mock = MockRedeemer::new(vec![unsent(), unclear, unsent()]);
    let db = Database::open_in_memory().unwrap();
    let exec = RedemptionExecutor::new(db.clone()).with_redeemer(p, mock);
    let g = grant("g", "a", p);
    let first = exec.redeem(&acct, &g, "auto").await.unwrap();
    assert_eq!(first.status, RedemptionStatus::Rejected);
    assert_eq!(first.detail, "not sent: no token");
    exec.redeem(&acct, &g, "auto").await.unwrap();
    let last = exec.redeem(&acct, &g, "auto").await.unwrap();
    assert_eq!(last.status, RedemptionStatus::Ambiguous);

    let mut ev = db
        .query_activity_events(&ActivityQuery::default())
        .unwrap()
        .events;
    ev.reverse();
    let told: Vec<(&str, &str)> = ev
        .iter()
        .map(|e| {
            let outcome = &e.detail.as_ref().unwrap()["outcome"];
            (outcome.as_str().unwrap(), e.summary.as_str())
        })
        .collect();
    let unclear = "A banked reset on Work may not have gone through; it will be checked again";
    assert_eq!(
        told,
        [
            (
                "not_sent",
                "A banked reset on Work could not be sent, so nothing was used"
            ),
            ("ambiguous", unclear),
            ("ambiguous", unclear),
        ]
    );
    for e in &ev {
        assert_eq!(e.severity, ActivitySeverity::Warn);
        assert!(!e.detail.as_ref().unwrap().to_string().contains("token"));
    }
}

/// One that could not be sent for want of a sign-in says so, in the router's
/// own words.
#[tokio::test]
async fn a_reset_that_needs_a_sign_in_is_logged_as_such() {
    use pill_router_core::events::{ActivityQuery, ActivitySeverity};
    let p = SubscriptionProvider::Codex;
    let mut acct = account("a", p);
    acct.label = "Work".into();
    let mock = MockRedeemer::new(vec![RedeemOutcome::NotSent {
        reason: sign_in_needed_detail("invalid_grant"),
    }]);
    let db = Database::open_in_memory().unwrap();
    let exec = RedemptionExecutor::new(db.clone()).with_redeemer(p, mock);
    let r = exec.redeem(&acct, &grant("g", "a", p), "auto").await;
    assert_eq!(r.unwrap().status, RedemptionStatus::Rejected);
    let ev = db.query_activity_events(&ActivityQuery::default());
    let e = ev.unwrap().events.remove(0);
    assert_eq!(e.severity, ActivitySeverity::Warn);
    assert_eq!(
        e.summary,
        "A banked reset on Work could not be sent because the account needs to be signed in again; nothing was used"
    );
    let detail = e.detail.unwrap();
    assert_eq!(detail["outcome"], "not_sent");
    assert_eq!(detail["sign_in_needed"], true);
    assert!(!detail.to_string().contains("invalid_grant"));
}

/// A call the provider turned away without judging the reset leaves the row
/// and the event of a rejected one, when no earlier try may have gone through.
#[tokio::test]
async fn a_first_try_that_is_refused_reads_like_a_rejected_one() {
    use pill_router_core::events::{ActivityQuery, ActivitySeverity};
    let p = SubscriptionProvider::Codex;
    let (acct, g) = (account("a", p), grant("g", "a", p));
    let mut seen = Vec::new();
    let reason = || "HTTP 403".to_string();
    for outcome in [
        RedeemOutcome::Rejected { reason: reason() },
        RedeemOutcome::Refused { reason: reason() },
    ] {
        let db = Database::open_in_memory().unwrap();
        let mock = MockRedeemer::new(vec![outcome]);
        let exec = RedemptionExecutor::new(db.clone()).with_redeemer(p, mock.clone());
        let r = exec.redeem(&acct, &g, "auto").await.unwrap();
        let ev = db.query_activity_events(&ActivityQuery::default());
        let e = ev.unwrap().events.remove(0);
        assert_eq!(r.status, RedemptionStatus::Rejected);
        assert_eq!(e.severity, ActivitySeverity::Error);
        assert!(e.summary.ends_with("was turned down by the provider"));
        // The next try takes a new id.
        exec.redeem(&acct, &g, "auto").await.unwrap();
        let calls = mock.calls();
        assert_ne!(calls[0], calls[1]);
        let row = (r.request_id, r.status, r.detail, r.attempts);
        seen.push((row, e.severity, e.summary, e.detail, calls));
    }
    assert_eq!(seen[0], seen[1]);
}

struct StaticSource(PlannerInput);

#[async_trait]
impl PlannerInputSource for StaticSource {
    async fn planner_input(
        &self,
        now: DateTime<Utc>,
    ) -> pill_router_core::CoreResult<PlannerInput> {
        let mut i = self.0.clone();
        i.now = now;
        Ok(i)
    }
}

#[tokio::test]
async fn scheduler_plans_publishes_hints_and_auto_consumes() {
    let source = Arc::new(StaticSource(claude_dry()));
    let mock = MockRedeemer::new(vec![]);
    let exec = Arc::new(
        RedemptionExecutor::new(Database::open_in_memory().unwrap())
            .with_redeemer(SubscriptionProvider::ClaudeCode, mock.clone()),
    );
    let hints = Arc::new(HintBoard::new());
    let sched = AutoConsumeScheduler::new(source, exec, Some(hints));
    assert!(sched.latest_plan().is_none());
    let preview = sched.preview(now()).await.unwrap();
    assert_eq!(rec(&preview, "g").action, RecommendationAction::SpendNow);
    assert!(mock.calls().is_empty(), "preview never spends");
    let run = sched.run_once(now()).await.unwrap();
    assert_eq!(run.redemptions.len(), 1);
    assert_eq!(mock.calls().len(), 1);
    assert!(sched.latest_plan().is_some());
    // second pass with the same (stale) grant data does not double-spend
    sched.run_once(now()).await.unwrap();
    assert_eq!(mock.calls().len(), 1);
}

#[test]
fn hold_disabled_and_unavailable_grants_explain_themselves() {
    let p = SubscriptionProvider::ClaudeCode;
    let mut paused = grant("paused", "a", p);
    paused.paused = true;
    let mut gone = grant("gone", "a", p);
    gone.expires_at = Some(now() - Duration::hours(1));
    let orphan = grant("orphan", "missing", p);
    let mut i = claude_dry();
    i.grants = vec![paused, gone, orphan];
    let plan = plan(&i);
    assert!(rec(&plan, "paused").reason.contains("Paused"));
    assert!(rec(&plan, "gone").reason.contains("expired"));
    assert!(rec(&plan, "orphan").reason.contains("not configured"));
    assert!(
        plan.recommendations
            .iter()
            .all(|r| r.action == RecommendationAction::Wait)
    );
}

#[test]
fn plan_is_deterministic_and_serializable() {
    let i = claude_dry();
    let a = plan(&i);
    let b = plan(&i);
    assert_eq!(a, b);
    let json = serde_json::to_value(&a).unwrap();
    assert!(json["summary"].as_str().unwrap().contains("Claude Code"));
    assert_eq!(json["recommendations"][0]["action"]["type"], "spend_now");
}

// ---------------------------------------------------------------- fix round 1

#[test]
fn fallback_covered_hours_below_threshold_are_not_lost_hours() {
    // 3h dip at $0.1/h: $0.30 of spill in the day, under the $1/day threshold.
    let p = SubscriptionProvider::ClaudeCode;
    let i = input(
        vec![account("a", p)],
        vec![quota("a", p, (100.0, 3), (20.0, 120))],
        vec![grant("g", "a", p)],
        flat_usage("acct:a", "claude-opus-5-5", 0.1),
    );
    let (world, _) = build_world(&i);
    let base = world.simulate(&world.empty_schedule(), false);
    assert!(base.api_fallback_usd > 0.0);
    assert_eq!(
        base.dry_hours, 0,
        "covered by the fallback within tolerance"
    );
    let mut strict = i.clone();
    strict.config.fallback_threshold_usd = 0.0;
    let (world, _) = build_world(&strict);
    assert_eq!(world.simulate(&world.empty_schedule(), false).dry_hours, 3);
}

#[test]
fn zero_or_tiny_demand_expiring_grant_is_not_harvested_at_hour_zero() {
    let p = SubscriptionProvider::ClaudeCode;
    for usd_per_hour in [0.0, 0.01] {
        let mut g = grant("g", "a", p);
        g.clears = vec![GrantClears::SevenDay];
        g.expires_at = Some(now() + Duration::hours(300));
        let usage = if usd_per_hour > 0.0 {
            flat_usage("acct:a", "claude-opus-5-5", usd_per_hour)
        } else {
            Vec::new()
        };
        let i = input(
            vec![account("a", p)],
            vec![quota("a", p, (0.0, 3), (30.0, 200))],
            vec![g],
            usage,
        );
        let plan = plan(&i);
        let r = rec(&plan, "g");
        assert!(
            !matches!(
                r.action,
                RecommendationAction::Harvest | RecommendationAction::SpendNow
            ),
            "demand {usd_per_hour}: {:?} {}",
            r.action,
            r.reason
        );
        assert!(
            r.scheduled_at
                .is_none_or(|t| t > now() + Duration::hours(24)),
            "demand {usd_per_hour}: harvested early at {:?}",
            r.scheduled_at
        );
    }
}

#[test]
fn multi_use_grant_is_used_across_two_shortfalls() {
    // Weekly drained with 150h to the natural reset at $1/h: one reset covers
    // the first shortfall; the week runs dry again later in the horizon.
    let p = SubscriptionProvider::ClaudeCode;
    let mut g = grant("g", "a", p);
    g.resets_left = 2;
    let i = input(
        vec![account("a", p)],
        vec![quota("a", p, (0.0, 3), (100.0, 150))],
        vec![g],
        flat_usage("acct:a", "claude-opus-5-5", 1.0),
    );
    let plan = plan(&i);
    let r = rec(&plan, "g");
    assert_eq!(r.action, RecommendationAction::SpendNow, "{}", r.reason);
    assert_eq!(r.later_uses.len(), 1, "{r:?}");
    assert!(r.later_uses[0] > now() + Duration::hours(100), "{r:?}");
    assert!(r.reason.contains("next use"), "{}", r.reason);
    // A single-use grant in the same situation is used once.
    let mut single = i.clone();
    single.grants[0].resets_left = 1;
    let p1 = pill_router_planner::plan(&single);
    assert!(rec(&p1, "g").later_uses.is_empty());
    assert!(plan.value.net_value_usd > p1.value.net_value_usd);
}

#[test]
fn chained_grants_cover_sequential_shortfalls() {
    // Two single-use grants on one account: the second chains onto the
    // shortfall that only appears after the first redemption.
    let p = SubscriptionProvider::ClaudeCode;
    let i = input(
        vec![account("a", p)],
        vec![quota("a", p, (0.0, 3), (100.0, 150))],
        vec![grant("g1", "a", p), grant("g2", "a", p)],
        flat_usage("acct:a", "claude-opus-5-5", 1.0),
    );
    let plan = plan(&i);
    let scheduled = plan
        .recommendations
        .iter()
        .filter(|r| r.scheduled_at.is_some())
        .count();
    assert_eq!(scheduled, 2, "{:?}", plan.recommendations);
}

#[test]
fn suggest_only_grant_does_not_crowd_out_an_auto_grant() {
    let p = SubscriptionProvider::ClaudeCode;
    let auto_g = grant("g_auto", "a", p);
    // Cheaper-looking (multi-use) grant, but suggest-only.
    let mut sugg = grant("g_sugg", "a", p);
    sugg.resets_left = 3;
    let mut i = input(
        vec![account("a", p)],
        vec![quota("a", p, (0.0, 3), (100.0, 96))],
        vec![sugg, auto_g],
        flat_usage("acct:a", "claude-opus-5-5", 0.5),
    );
    i.policy
        .per_grant
        .insert("g_sugg".into(), ConsumeMode::SuggestOnly);
    let plan = plan(&i);
    let a = rec(&plan, "g_auto");
    assert_eq!(a.effective_mode, EffectiveConsume::Auto);
    assert_eq!(a.action, RecommendationAction::SpendNow, "{}", a.reason);
    assert!(auto_due(a, now()));
    let s = rec(&plan, "g_sugg");
    assert_eq!(s.effective_mode, EffectiveConsume::SuggestOnly);
    assert_eq!(s.action, RecommendationAction::Wait, "{}", s.reason);
}

/// Redeemer that sleeps before answering and counts calls.
struct SlowRedeemer {
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl GrantRedeemer for SlowRedeemer {
    async fn redeem(
        &self,
        _account: &AccountConfig,
        _grant: &BankedGrant,
        request_id: &str,
    ) -> RedeemOutcome {
        self.calls.lock().push(request_id.to_string());
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        RedeemOutcome::Redeemed {
            detail: "reset".into(),
        }
    }
}

#[tokio::test]
async fn concurrent_redeem_calls_make_exactly_one_upstream_call() {
    let p = SubscriptionProvider::ClaudeCode;
    let acct = account("a", p);
    let g = grant("g", "a", p);
    let slow = Arc::new(SlowRedeemer {
        calls: Mutex::new(Vec::new()),
    });
    let exec = Arc::new(
        RedemptionExecutor::new(Database::open_in_memory().unwrap()).with_redeemer(p, slow.clone()),
    );
    let (r1, r2) = tokio::join!(
        exec.redeem(&acct, &g, "auto"),
        exec.redeem(&acct, &g, "manual")
    );
    let (r1, r2) = (r1.unwrap(), r2.unwrap());
    assert_eq!(slow.calls.lock().len(), 1, "{:?}", slow.calls.lock());
    assert_eq!(r1.request_id, r2.request_id);
    assert_eq!(r1.request_id, "rdm_g_1");
    assert_eq!(r1.status, RedemptionStatus::Redeemed);
    assert_eq!(r2.status, RedemptionStatus::Redeemed);
}

struct Probe(Option<BankedGrant>);

#[async_trait]
impl GrantStateProbe for Probe {
    async fn current_grant(
        &self,
        _account: &AccountConfig,
        _grant_id: &str,
    ) -> pill_router_core::CoreResult<Option<BankedGrant>> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn ambiguous_redemption_reconciles_from_provider_state_without_resending() {
    let p = SubscriptionProvider::Codex;
    let acct = account("a", p);
    let g = grant("g", "a", p);
    // Provider reports the grant gone.
    let mock = MockRedeemer::new(vec![RedeemOutcome::Ambiguous {
        reason: "HTTP 503".into(),
    }]);
    let exec = RedemptionExecutor::new(Database::open_in_memory().unwrap())
        .with_redeemer(p, mock.clone())
        .with_probe(Arc::new(Probe(None)));
    let first = exec.redeem(&acct, &g, "auto").await.unwrap();
    assert_eq!(first.status, RedemptionStatus::Ambiguous);
    let second = exec.redeem(&acct, &g, "manual").await.unwrap();
    assert_eq!(second.status, RedemptionStatus::Redeemed);
    assert_eq!(second.request_id, first.request_id);
    assert!(second.detail.contains("reconciled"), "{}", second.detail);
    assert_eq!(mock.calls().len(), 1, "never resent");
    // The reconciled event credits the attempt that spent it (automatic),
    // not the manual call that found out.
    let ev = exec
        .db()
        .query_activity_events(&pill_router_core::events::ActivityQuery::default())
        .unwrap()
        .events;
    let reconciled = ev
        .iter()
        .find(|e| e.detail.as_ref().unwrap()["reconciled"] == true)
        .expect("reconciled event");
    assert_eq!(reconciled.detail.as_ref().unwrap()["trigger"], "auto");
    assert_eq!(reconciled.detail.as_ref().unwrap()["automatic"], true);

    // Provider still shows the grant unspent: retry with the same request id.
    let mock = MockRedeemer::new(vec![RedeemOutcome::Ambiguous {
        reason: "timeout".into(),
    }]);
    let exec = RedemptionExecutor::new(Database::open_in_memory().unwrap())
        .with_redeemer(p, mock.clone())
        .with_probe(Arc::new(Probe(Some(g.clone()))));
    exec.redeem(&acct, &g, "auto").await.unwrap();
    let retried = exec.redeem(&acct, &g, "auto").await.unwrap();
    assert_eq!(retried.status, RedemptionStatus::Redeemed);
    let calls = mock.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);

    // Without a probe, caller data showing fewer resets left reconciles too.
    let mock = MockRedeemer::new(vec![RedeemOutcome::Ambiguous {
        reason: "reset".into(),
    }]);
    let exec =
        RedemptionExecutor::new(Database::open_in_memory().unwrap()).with_redeemer(p, mock.clone());
    let mut g2 = g.clone();
    g2.resets_left = 2;
    exec.redeem(&acct, &g2, "auto").await.unwrap();
    g2.resets_left = 1;
    let r = exec.redeem(&acct, &g2, "auto").await.unwrap();
    assert_eq!(r.status, RedemptionStatus::Redeemed);
    assert_eq!(r.request_id, "rdm_g_2");
    assert_eq!(mock.calls().len(), 1);
}

/// What the provider says of a grant when asked: its count, gone, or no
/// answer; and how often it was asked.
struct Says {
    left: Result<Option<u32>, ()>,
    asked: Mutex<usize>,
}

#[async_trait]
impl GrantStateProbe for Says {
    async fn current_grant(
        &self,
        _account: &AccountConfig,
        grant_id: &str,
    ) -> pill_router_core::CoreResult<Option<BankedGrant>> {
        *self.asked.lock() += 1;
        let no_answer = |()| pill_router_core::CoreError::Invalid("no answer".into());
        let left = self.left.map_err(no_answer)?;
        Ok(left.map(|n| {
            let mut g = grant(grant_id, "a", SubscriptionProvider::ClaudeCode);
            g.resets_left = n;
            g
        }))
    }
}

/// A stored count lower than the one a try was made at settles nothing while
/// the provider can be asked: only its answer does.
#[tokio::test]
async fn a_lower_stored_count_does_not_confirm_a_try_the_provider_can_be_asked_about() {
    let p = SubscriptionProvider::ClaudeCode;
    let acct = account("a", p);
    let mut g = grant("g", "a", p);
    g.resets_left = 1;
    let unclear = [RedemptionStatus::Ambiguous, RedemptionStatus::InFlight];
    for status in unclear {
        // What the provider says, and whether the try is sent again.
        for (left, sent) in [
            (Err(()), true),
            (Ok(Some(2)), true),
            (Ok(Some(1)), false),
            (Ok(None), false),
        ] {
            let case = format!("{status:?} {left:?}");
            let db = Database::open_in_memory().unwrap();
            db.insert_redemption("rdm_g_2", "g", "a", "auto").unwrap();
            assert!(db.update_redemption("rdm_g_2", status, "").unwrap());
            let mock = MockRedeemer::new(vec![RedeemOutcome::Ambiguous {
                reason: "HTTP 503".into(),
            }]);
            let says = Arc::new(Says {
                left,
                asked: Mutex::new(0),
            });
            let exec = RedemptionExecutor::new(db.clone())
                .with_redeemer(p, mock.clone())
                .with_probe(says.clone());
            let r = exec.redeem(&acct, &g, "auto").await.unwrap();
            assert_eq!(r.request_id, "rdm_g_2", "{case}");
            assert_eq!(*says.asked.lock(), 1, "{case}");
            assert_eq!(mock.calls().len(), usize::from(sent), "{case}");
            let want = match sent {
                true => RedemptionStatus::Ambiguous,
                false => RedemptionStatus::Redeemed,
            };
            assert_eq!(r.status, want, "{case}");
        }
    }
}

/// A try that was claimed but never sent cannot have used the reset, whatever
/// the stored count says: it goes out once, under its own request id.
#[tokio::test]
async fn a_try_never_sent_is_not_confirmed_by_a_lower_stored_count() {
    let p = SubscriptionProvider::ClaudeCode;
    let mut g = grant("g", "a", p);
    g.resets_left = 1;
    let db = Database::open_in_memory().unwrap();
    let row = db.insert_redemption("rdm_g_2", "g", "a", "auto").unwrap();
    assert_eq!(row.status, RedemptionStatus::Pending);
    let mock = MockRedeemer::new(vec![RedeemOutcome::Redeemed {
        detail: "ok".into(),
    }]);
    let says = Arc::new(Says {
        left: Ok(Some(1)),
        asked: Mutex::new(0),
    });
    let exec = RedemptionExecutor::new(db.clone())
        .with_redeemer(p, mock.clone())
        .with_probe(says);
    let r = exec.redeem(&account("a", p), &g, "auto").await.unwrap();
    assert_eq!(mock.calls().len(), 1);
    assert_eq!((r.request_id.as_str(), r.attempts), ("rdm_g_2", 1));
    assert_eq!(
        (r.status, r.detail.as_str()),
        (RedemptionStatus::Redeemed, "ok")
    );
}

#[tokio::test]
async fn concurrent_scheduler_passes_and_manual_spend_never_double_execute() {
    let source = Arc::new(StaticSource(claude_dry()));
    let slow = Arc::new(SlowRedeemer {
        calls: Mutex::new(Vec::new()),
    });
    let exec = Arc::new(
        RedemptionExecutor::new(Database::open_in_memory().unwrap())
            .with_redeemer(SubscriptionProvider::ClaudeCode, slow.clone()),
    );
    let sched = AutoConsumeScheduler::new(source, exec, None);
    let base = claude_dry();
    let (a, b, c) = tokio::join!(
        sched.run_once(now()),
        sched.run_once(now()),
        sched.redeem_exclusive(&base.accounts[0], &base.grants[0], "manual"),
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(c.unwrap().status, RedemptionStatus::Redeemed);
    assert_eq!(slow.calls.lock().len(), 1, "{:?}", slow.calls.lock());
}

#[test]
fn one_post_restart_sample_is_not_measured_and_augment_never_double_counts() {
    let p = SubscriptionProvider::ClaudeCode;
    let i = input(
        vec![account("a", p)],
        vec![quota("a", p, (0.0, 3), (50.0, 100))],
        vec![],
        flat_usage("acct:a", "claude-opus-5-5", 1.0),
    );
    let cal = SharedCalibration::new(8);
    let mut first = i.clone();
    cal.augment(&mut first, now());
    let mut again = i.clone();
    cal.augment(&mut again, now());
    assert!(
        first.calibration_samples.is_empty(),
        "{:?}",
        first.calibration_samples
    );
    assert!(again.calibration_samples.is_empty());
    assert_eq!(cal.samples().len(), 1);
    let weekly = |plan: &ResetPlan| {
        plan.calibration
            .iter()
            .find(|c| c.kind == WindowKind::SevenDay)
            .unwrap()
            .clone()
    };
    assert_ne!(weekly(&plan(&again)).source, CalibrationSource::Measured);

    // A second, distinct observation later, with the value recorded since
    // the first, makes the tier measured.
    let mut later = i.clone();
    later.quotas = vec![quota("a", p, (0.0, 3), (60.0, 100))];
    later.usage.push(UsageRollup {
        hour: now() - Duration::hours(1),
        model: "claude-opus-5-5".into(),
        target: "acct:a".into(),
        requests: 1,
        api_equiv_usd: 12.0,
        ..Default::default()
    });
    cal.augment(&mut later, now());
    assert_eq!(later.calibration_samples.len(), 1);
    assert_eq!(weekly(&plan(&later)).source, CalibrationSource::Measured);
    // Clones share one history.
    assert_eq!(cal.clone().samples().len(), 2);
}

/// One provider runs dry, one covers the horizon, one has no demand at all.
#[test]
fn runway_reports_depleting_covered_and_no_demand_honestly() {
    let cc = SubscriptionProvider::ClaudeCode;
    let cx = SubscriptionProvider::Codex;
    let mu = SubscriptionProvider::Muse;
    let mut usage = flat_usage("acct:cc", "claude-opus-5-5", 1.0);
    usage.extend(flat_usage("acct:cx", "gpt-6.1-terra", 0.01));
    let i = input(
        vec![account("cc", cc), account("cx", cx), account("mu", mu)],
        vec![
            quota("cc", cc, (0.0, 3), (95.0, 96)),
            quota("cx", cx, (0.0, 3), (1.0, 100)),
            quota("mu", mu, (0.0, 3), (0.0, 100)),
        ],
        vec![],
        usage,
    );
    let plan = plan(&i);
    let get = |p| plan.runway.iter().find(|r| r.provider == p).unwrap();

    let dry = get(cc);
    assert!(dry.has_demand);
    assert!(dry.runs_dry_at.is_some());
    assert!(dry.days_runway < 14.0);
    assert_eq!(dry.state(false), RunwayState::Depletes);
    assert_eq!(
        dry.runway_label(false),
        Some(pill_router_planner::runway_days_label(dry.days_runway))
    );

    let covered = get(cx);
    assert!(covered.has_demand);
    assert!(covered.runs_dry_at.is_none());
    assert_eq!(covered.horizon_days, 14.0);
    assert_eq!(covered.state(false), RunwayState::CoversHorizon);
    assert_eq!(covered.runway_label(false).as_deref(), Some("14+ days"));

    let idle = get(mu);
    assert!(!idle.has_demand);
    assert!(idle.runs_dry_at.is_none());
    assert_eq!(idle.state(false), RunwayState::NoDemand);
    assert_eq!(idle.runway_label(false), None);
    assert!(idle.reason.contains("no recent demand"), "{}", idle.reason);

    let parts = runway_parts(&plan.runway, false);
    // Under a day it reads in hours.
    assert_eq!(
        parts[0],
        format!("{} Claude Code", runway_days_label(dry.days_runway)),
        "{parts:?}"
    );
    assert!(
        dry.days_runway < 1.0 && parts[0].ends_with("h Claude Code"),
        "{parts:?}"
    );
    assert_eq!(parts[1], "14+ days Codex");
    assert_eq!(parts[2], "No recent usage: Muse");
    assert!(!plan.summary.contains("14.0 days"), "{}", plan.summary);
    assert!(plan.summary.contains("14+ days Codex"), "{}", plan.summary);

    // Older JSON without the new fields still parses.
    let mut old = serde_json::to_value(dry).unwrap();
    let obj = old.as_object_mut().unwrap();
    obj.remove("has_demand");
    obj.remove("horizon_days");
    let back: RunwaySummary = serde_json::from_value(old).unwrap();
    assert!(!back.has_demand);
}

/// Antigravity used through direct token leases records no proxied usage,
/// yet its family windows show real depletion.
#[test]
fn grant_leased_antigravity_gets_runway_from_live_quota() {
    let ag = SubscriptionProvider::Antigravity;
    let family = |used_week: f64, week_left_h: i64| {
        let mut q = AccountQuota::new("ag", ag, now());
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "claude_gpt"),
            used_week,
            Some(now() + Duration::hours(week_left_h)),
        ));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, "claude_gpt"),
            0.0,
            Some(now() + Duration::hours(4)),
        ));
        q
    };

    // Heavy: 60% gone after one day of the week, runs dry within the horizon.
    let heavy = plan(&input(
        vec![account("ag", ag)],
        vec![family(60.0, 144)],
        vec![],
        vec![],
    ));
    let rw = heavy
        .runway
        .iter()
        .find(|r| r.provider == ag && r.group.as_deref() == Some("claude_gpt"))
        .unwrap();
    assert!(rw.has_demand, "{}", rw.reason);
    assert!(rw.runs_dry_at.is_some(), "{}", rw.reason);
    assert!(
        rw.days_runway > 0.0 && rw.days_runway < 2.0,
        "{}",
        rw.days_runway
    );

    // Light: 30% halfway through the week refills before it runs out.
    let light = plan(&input(
        vec![account("ag", ag)],
        vec![family(30.0, 84)],
        vec![],
        vec![],
    ));
    let rw = light
        .runway
        .iter()
        .find(|r| r.provider == ag && r.group.as_deref() == Some("claude_gpt"))
        .unwrap();
    assert!(rw.has_demand, "{}", rw.reason);
    assert!(rw.runs_dry_at.is_none(), "{}", rw.reason);
    assert_eq!(rw.runway_label(false).as_deref(), Some("14+ days"));

    // Untouched windows: still no demand.
    let none = plan(&input(
        vec![account("ag", ag)],
        vec![family(0.0, 84)],
        vec![],
        vec![],
    ));
    let rw = none
        .runway
        .iter()
        .find(|r| r.provider == ag && r.group.as_deref() == Some("claude_gpt"))
        .unwrap();
    assert!(!rw.has_demand);
}

/// Rollups recorded without any value (older releases) still drive runway.
#[test]
fn unvalued_token_rollups_drive_runway() {
    let p = SubscriptionProvider::ClaudeCode;
    let usage: Vec<UsageRollup> = (1..=168)
        .map(|h| UsageRollup {
            hour: now() - Duration::hours(h),
            model: "claude-opus-5-5".into(),
            target: "acct:a".into(),
            requests: 5,
            input_tokens: 200_000,
            output_tokens: 40_000,
            ..Default::default()
        })
        .collect();
    let plan = plan(&input(
        vec![account("a", p)],
        vec![quota("a", p, (0.0, 3), (0.0, 168))],
        vec![],
        usage,
    ));
    let rw = &plan.runway[0];
    assert!(rw.has_demand, "{}", rw.reason);
    assert!(!rw.reason.contains("no recent demand"), "{}", rw.reason);
}

/// A directly leased Antigravity account with one small recorded prompt still
/// runs dry on its live quota (the prompt explains well under 10% of it).
#[test]
fn a_stray_prompt_on_a_leased_account_keeps_the_quota_runway() {
    let ag = SubscriptionProvider::Antigravity;
    let mut q = AccountQuota::new("ag", ag, now());
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilySevenDay, "claude_gpt"),
        80.0,
        Some(now() + Duration::hours(84)),
    ));
    let stray = vec![UsageRollup {
        hour: now() - Duration::hours(10),
        model: "claude-opus-5-5".into(),
        target: "acct:ag".into(),
        requests: 1,
        api_equiv_usd: 0.035,
        ..Default::default()
    }];
    let mut i = input(vec![account("ag", ag)], vec![q], vec![], stray);
    // Earlier planner runs saw the same stray prompt at lower utilization.
    let cal = SharedCalibration::new(8);
    for used in [70.0, 75.0] {
        let mut earlier = i.clone();
        earlier.quotas[0].upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "claude_gpt"),
            used,
            Some(now() + Duration::hours(84)),
        ));
        cal.augment(&mut earlier, now());
    }
    cal.augment(&mut i, now());
    let plan = plan(&i);
    let rw = plan
        .runway
        .iter()
        .find(|r| r.provider == ag && r.group.as_deref() == Some("claude_gpt"))
        .unwrap();
    assert!(rw.has_demand, "{}", rw.reason);
    assert!(rw.runs_dry_at.is_some(), "{}", rw.reason);
    assert!(rw.days_runway < 2.0, "{}", rw.days_runway);
}

/// Weekly Gemini share each account of [`LeasedUltras`] uses per hour in a
/// week that runs dry before it refills, and in one that lasts.
const HEAVY_BURN: f64 = 0.009;
const LIGHT_BURN: f64 = 0.004;

/// Three Antigravity Ultra accounts with real 5h and weekly Gemini windows,
/// used steadily and mostly through direct leases. Their harness rows are
/// worth 0 until `go_live`, then `share` of what the use is worth at the
/// default window value (`share` 0: as before the harness was counted).
#[derive(Clone, Copy)]
struct LeasedUltras {
    share: f64,
    /// Weekly share each account uses per hour, until the window is full.
    burn: f64,
    /// How long before the go-live the first account's weekly window opened,
    /// in hours. The others opened 6h and 12h after it.
    open_before: i64,
}

impl LeasedUltras {
    const ACCOUNTS: [&str; 3] = ["u1", "u2", "u3"];
    const TIER: &str = "g1-ultra-tier";

    fn go_live() -> DateTime<Utc> {
        now()
    }

    fn first_open(&self, n: usize) -> DateTime<Utc> {
        Self::go_live() - Duration::hours(self.open_before - 6 * n as i64)
    }

    /// The `hours` long window of account `n` that is open at `t`.
    fn opened(&self, n: usize, hours: i64, t: DateTime<Utc>) -> DateTime<Utc> {
        let first = self.first_open(n);
        first + Duration::hours((t - first).num_hours().div_euclid(hours) * hours)
    }

    /// Share of its weekly window account `n` used from its open to `t`.
    fn week_used(&self, n: usize, t: DateTime<Utc>) -> f64 {
        let age = (t - self.opened(n, 168, t)).num_hours() as f64;
        (self.burn * age).min(1.0)
    }

    fn quota(&self, n: usize, t: DateTime<Utc>) -> AccountQuota {
        let tier = format!("antigravity:{}", Self::TIER);
        let value = |kind| nominal_window_usd(&tier, kind);
        let (week, five) = (self.opened(n, 168, t), self.opened(n, 5, t));
        // The same use, as a share of the 5h window.
        let since = if five < week { week } else { five };
        let five_used = (self.week_used(n, t) - self.week_used(n, since))
            * value(WindowKind::SevenDay)
            / value(WindowKind::FiveHour);
        let mut q = AccountQuota::new(Self::ACCOUNTS[n], SubscriptionProvider::Antigravity, t);
        for (kind, used, resets) in [
            (
                BucketKind::FamilySevenDay,
                self.week_used(n, t),
                week + Duration::hours(168),
            ),
            (
                BucketKind::FamilyFiveHour,
                five_used,
                five + Duration::hours(5),
            ),
        ] {
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::scoped(kind, "gemini"),
                used * 100.0,
                Some(resets),
            ));
        }
        q
    }

    /// The hourly harness rows of the week before `t`.
    fn rows(&self, t: DateTime<Utc>) -> Vec<UsageRollup> {
        let week_usd =
            nominal_window_usd(&format!("antigravity:{}", Self::TIER), WindowKind::SevenDay);
        let mut rows = Vec::new();
        for n in 0..Self::ACCOUNTS.len() {
            for h in 1..=168 {
                let hour = t - Duration::hours(h);
                let left = 1.0 - self.week_used(n, hour);
                let used = self.burn.min(left);
                let counted = self.share > 0.0 && hour >= Self::go_live();
                let mut row = UsageRollup {
                    hour,
                    model: "gemini-4-neon".into(),
                    target: format!("acct:{}", Self::ACCOUNTS[n]),
                    requests: 1,
                    ..Default::default()
                };
                if counted {
                    row.input_tokens = 2241;
                    row.output_tokens = 120;
                    row.reasoning_tokens = 116;
                    row.cache_read_tokens = 10414;
                    row.api_equiv_usd = self.share * used * week_usd;
                }
                rows.push(row);
            }
        }
        rows
    }

    /// The Gemini runway of a planner pass every 6h, from just before the
    /// go-live to a day into the weekly windows opened after it, with the
    /// readings each pass leaves the next. The input is made as the control
    /// plane makes it.
    fn runways(&self) -> Vec<RunwaySummary> {
        let ag = SubscriptionProvider::Antigravity;
        let cal = SharedCalibration::default();
        let end = 168 + 12 - self.open_before + 24;
        let mut out = Vec::new();
        for h in (-4..end).step_by(6) {
            let t = Self::go_live() + Duration::hours(h);
            let mut i = PlannerInput::new(t);
            i.accounts = Self::ACCOUNTS
                .iter()
                .map(|id| AccountConfig {
                    plan_tier: Self::TIER.into(),
                    ..account(id, ag)
                })
                .collect();
            i.quotas = (0..Self::ACCOUNTS.len())
                .map(|n| self.quota(n, t))
                .collect();
            i.usage = self.rows(t);
            i.leave_out_antigravity_value();
            cal.augment(&mut i, t);
            let gemini = plan(&i)
                .runway
                .into_iter()
                .find(|r| r.provider == ag && r.group.as_deref() == Some("gemini"));
            out.push(gemini.unwrap());
        }
        out
    }
}

/// Counting the harness rows of a mostly leased fleet does not touch its
/// Gemini runway: every pass gives exactly what it gives with those rows at
/// 0, in windows open at the go-live, in new ones and in the next ones.
#[test]
fn counted_harness_rows_leave_the_runway_of_leased_ultra_accounts_alone() {
    for (burn, dry) in [(HEAVY_BURN, true), (LIGHT_BURN, false)] {
        for open_before in [48, 0] {
            let zero = LeasedUltras {
                share: 0.0,
                burn,
                open_before,
            };
            let want = zero.runways();
            assert!(want.iter().any(|r| r.has_demand));
            assert_eq!(want.iter().any(|r| r.runs_dry_at.is_some()), dry);
            for share in [0.03, 0.07, 0.15, 0.50] {
                let counted = LeasedUltras { share, ..zero }.runways();
                assert_eq!(
                    counted, want,
                    "{share} recorded, burn {burn}, open {open_before}h before"
                );
            }
        }
    }
}

/// Review 2, P2-A: $0.40 recorded early in the week calibrates
/// `antigravity:pro` just above the floor (readings at 5% and 6% used value a
/// full window at $8.00 and $6.67, Measured at ~$7.33). Grant leases then take
/// the family to 50% in 48h with nothing more recorded. The same $0.40 passes
/// the 10% explained-share check (10% of 0.5 × $7.33 ≈ $0.37) but values a
/// full window far below the floor, so the burn must stay: about 2 days, not
/// "14+ days".
#[test]
fn early_small_readings_do_not_let_a_dollar_hide_a_leased_window() {
    let ag = SubscriptionProvider::Antigravity;
    let fam = |used: f64| CalibrationSample {
        account_id: "ag".into(),
        tier_key: "antigravity:pro".into(),
        kind: WindowKind::SevenDay,
        scope: Some("claude_gpt".into()),
        spent_usd: 0.40,
        utilization_frac: used,
        observed_at: now() - Duration::hours(40),
        window_opened: None,
    };
    let history = vec![fam(0.05), fam(0.06)];
    let cal = Calibration::from_samples(&history);
    let c = cal.capacity("antigravity:pro", WindowKind::SevenDay);
    assert_eq!(c.source, CalibrationSource::Measured);
    assert!((c.usd_per_window - (8.0 + 0.40 / 0.06) / 2.0).abs() < 1e-9);

    let mut q = AccountQuota::new("ag", ag, now());
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilySevenDay, "claude_gpt"),
        50.0,
        Some(now() + Duration::hours(120)),
    ));
    let early = vec![UsageRollup {
        hour: now() - Duration::hours(47),
        model: "claude-opus-5-5".into(),
        target: "acct:ag".into(),
        requests: 3,
        api_equiv_usd: 0.40,
        ..Default::default()
    }];
    let accounts = vec![account("ag", ag)];
    let quotas = vec![q];
    let observed = quota_observed_rates(&accounts, &quotas, &early, &cal, now());
    let key = StreamKey {
        provider: ag,
        scope: Some("claude_gpt".into()),
    };
    let want = (0.5 * c.usd_per_window - 0.40) / 48.0;
    assert!(
        (observed.get(&key).copied().unwrap_or(0.0) - want).abs() < 1e-9,
        "{observed:?}"
    );

    let mut i = input(accounts, quotas, vec![], early);
    i.calibration_samples = history;
    let plan = plan(&i);
    let rw = plan
        .runway
        .iter()
        .find(|r| r.provider == ag && r.group.as_deref() == Some("claude_gpt"))
        .unwrap();
    assert!(rw.has_demand, "{}", rw.reason);
    assert!(rw.runs_dry_at.is_some(), "{}", rw.reason);
    assert!(
        rw.days_runway < 2.5,
        "{} days: {}",
        rw.days_runway,
        rw.reason
    );
}

/// One recorded row of `usd` on `target`, `hours_ago` before `at`.
fn row_at(at: DateTime<Utc>, hours_ago: i64, target: &str, usd: f64) -> UsageRollup {
    UsageRollup {
        hour: at - Duration::hours(hours_ago),
        model: "claude-opus-5-5".into(),
        target: target.into(),
        requests: 1,
        api_equiv_usd: usd,
        ..Default::default()
    }
}

/// A `claude_gpt` family reading on `ag` (Antigravity pro) in the window that
/// opened at `opened`.
fn ag_reading(
    used: f64,
    spent: f64,
    opened: DateTime<Utc>,
    at: DateTime<Utc>,
) -> CalibrationSample {
    CalibrationSample {
        account_id: "ag".into(),
        tier_key: "antigravity:pro".into(),
        kind: WindowKind::SevenDay,
        scope: Some("claude_gpt".into()),
        spent_usd: spent,
        utilization_frac: used,
        observed_at: at,
        window_opened: Some(opened),
    }
}

fn weekly(plan: &ResetPlan, tier: &str) -> TierCalibration {
    plan.calibration
        .iter()
        .find(|c| c.kind == WindowKind::SevenDay && c.tier_key == tier)
        .unwrap()
        .clone()
}

/// Review 3, Note 1: a prior window measured `antigravity:pro` at $64.17.
/// This window opened 48h ago; $3.50 was recorded at 5% used, then grant
/// leases took the family to 50% with nothing more recorded. $3.50 passes
/// both whole-window checks (10% of 0.5 × $64.17 ≈ $3.21 and 0.5 × $6 floor
/// = $3.00), but the 45-point rise since the 5% reading has $0 behind it:
/// the burn stays (about 2 days, not "14+ days") and the capacity stays put.
#[test]
fn early_window_spend_cannot_hide_a_later_leased_rise() {
    let ag = SubscriptionProvider::Antigravity;
    let measured = 64.17;
    let opened = now() - Duration::hours(48);
    let prior = opened - Duration::hours(168);
    let history = vec![
        ag_reading(0.30, 0.30 * measured, prior, prior + Duration::hours(60)),
        ag_reading(0.50, 0.50 * measured, prior, prior + Duration::hours(100)),
        ag_reading(0.05, 3.50, opened, opened + Duration::hours(1)),
    ];
    let cal = Calibration::from_samples(&history);
    let c = cal.capacity("antigravity:pro", WindowKind::SevenDay);
    assert_eq!(c.source, CalibrationSource::Measured);
    assert!(
        (c.usd_per_window - measured).abs() < 1e-9,
        "{}",
        c.usd_per_window
    );

    let mut q = AccountQuota::new("ag", ag, now());
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilySevenDay, "claude_gpt"),
        50.0,
        Some(now() + Duration::hours(120)),
    ));
    let usage = vec![row_at(now(), 47, "acct:ag", 3.50)];
    let accounts = vec![account("ag", ag)];
    let quotas = vec![q];
    let key = StreamKey {
        provider: ag,
        scope: Some("claude_gpt".into()),
    };
    // Whole-window checks alone read the lane as metered.
    assert!(quota_observed_rates(&accounts, &quotas, &usage, &cal, now()).is_empty());
    let observed =
        quota_observed_rates_with_history(&accounts, &quotas, &usage, &cal, &history, now());
    let want = (0.5 * measured - 3.50) / 48.0;
    assert!(
        (observed.get(&key).copied().unwrap_or(0.0) - want).abs() < 1e-9,
        "{observed:?}"
    );

    let mut i = input(accounts, quotas, vec![], usage);
    i.calibration_samples = history;
    let plan = plan(&i);
    // The current 50% reading has no new value behind it: not calibrated from.
    let c = weekly(&plan, "antigravity:pro");
    assert_eq!(c.source, CalibrationSource::Measured);
    assert!(
        (c.usd_per_window - measured).abs() < 1e-9,
        "{}",
        c.usd_per_window
    );
    let rw = plan
        .runway
        .iter()
        .find(|r| r.provider == ag && r.group.as_deref() == Some("claude_gpt"))
        .unwrap();
    assert!(rw.has_demand, "{}", rw.reason);
    assert!(rw.runs_dry_at.is_some(), "{}", rw.reason);
    assert!(
        rw.days_runway < 2.5,
        "{} days: {}",
        rw.days_runway,
        rw.reason
    );
}

/// 32 planner passes over one window rising from 5% to 50% with the same
/// $3.50 recorded keep one reading: capacity never collapses toward ~$11.
#[test]
fn flat_recorded_value_over_32_readings_does_not_shrink_capacity() {
    let p = SubscriptionProvider::ClaudeCode;
    let usage = vec![row_at(now(), 47, "acct:a", 3.50)];
    let used = |i: usize| 5.0 + i as f64 * 45.0 / 31.0;
    let cal = SharedCalibration::new(32);
    let mut derived = Vec::new();
    let mut last = None;
    for n in 0..32 {
        let mut i = input(
            vec![account("a", p)],
            vec![quota("a", p, (0.0, 3), (used(n), 120))],
            vec![],
            usage.clone(),
        );
        derived.extend(pill_router_planner::calibration::derive_samples(
            &i.accounts[0],
            &i.quotas[0],
            &i.usage,
            &[],
            now(),
        ));
        cal.augment(&mut i, now());
        last = Some(i);
    }
    let kept = cal.samples();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!((kept[0].utilization_frac - 0.05).abs() < 1e-9);
    assert_eq!(kept[0].window_opened, Some(now() - Duration::hours(48)));

    let weekly_of = |samples: &[CalibrationSample]| {
        Calibration::from_samples(samples).capacity("claude_code:pro", WindowKind::SevenDay)
    };
    let c = weekly_of(&kept);
    assert_eq!(c.source, CalibrationSource::Nominal);
    assert_eq!(c.usd_per_window, 120.0);
    let c = weekly(&plan(&last.unwrap()), "claude_code:pro");
    assert_eq!(c.usd_per_window, 120.0);

    // All 32 readings handed to calibration at once: the same.
    let weekly_derived: Vec<_> = derived
        .into_iter()
        .filter(|s| s.kind == WindowKind::SevenDay)
        .collect();
    assert_eq!(weekly_derived.len(), 32);
    assert_eq!(weekly_of(&weekly_derived).usd_per_window, 120.0);

    // With an earlier window measured at $64.17, that value stands.
    let prior = now() - Duration::hours(48 + 168);
    let mut with_prior = weekly_derived.clone();
    for (u, h) in [(0.30, 60), (0.50, 100)] {
        with_prior.push(CalibrationSample {
            spent_usd: u * 64.17,
            utilization_frac: u,
            observed_at: prior + Duration::hours(h),
            window_opened: Some(prior),
            ..weekly_derived[0].clone()
        });
    }
    let c = weekly_of(&with_prior);
    assert_eq!(c.source, CalibrationSource::Measured);
    assert!(
        (c.usd_per_window - 64.17).abs() < 1e-9,
        "{}",
        c.usd_per_window
    );
}

/// A lane the router meters (10% → 30% → 50% → 80% with value recorded in
/// step, true size $100) calibrates to $100 and adds no quota burn on top of
/// its recorded demand.
#[test]
fn a_metered_lane_calibrates_true_and_is_not_counted_twice() {
    let p = SubscriptionProvider::ClaudeCode;
    let rows = [
        row_at(now(), 47, "acct:a", 10.0),
        row_at(now(), 30, "acct:a", 20.0),
        row_at(now(), 10, "acct:a", 20.0),
        row_at(now(), 1, "acct:a", 30.0),
    ];
    let cal = SharedCalibration::new(32);
    let mut last = None;
    for (n, used) in [10.0, 30.0, 50.0, 80.0].into_iter().enumerate() {
        let mut i = input(
            vec![account("a", p)],
            vec![quota("a", p, (0.0, 3), (used, 120))],
            vec![],
            rows[..=n].to_vec(),
        );
        cal.augment(&mut i, now());
        last = Some(i);
    }
    let last = last.unwrap();
    assert_eq!(cal.samples().len(), 4);
    assert_eq!(last.calibration_samples.len(), 3);
    let measured = Calibration::from_samples(&cal.samples());
    let c = measured.capacity("claude_code:pro", WindowKind::SevenDay);
    assert_eq!(c.source, CalibrationSource::Measured);
    assert!(
        (c.usd_per_window - 100.0).abs() < 1e-6,
        "{}",
        c.usd_per_window
    );
    assert!(
        quota_observed_rates_with_history(
            &last.accounts,
            &last.quotas,
            &last.usage,
            &measured,
            &last.calibration_samples,
            now(),
        )
        .is_empty()
    );
    let c = weekly(&plan(&last), "claude_code:pro");
    assert!(
        (c.usd_per_window - 100.0).abs() < 1e-6,
        "{}",
        c.usd_per_window
    );
    let (world, _) = build_world(&last);
    let s = &world.demand.streams[&StreamKey::base(p)];
    assert_eq!(s.observed_usd_per_hour, 0.0);
}

/// A provider reading that briefly lags or leads recorded value: the
/// calibration skips the flat tick and heals on the next one, and the lane
/// adds nothing while recorded value covers what the window shows.
#[test]
fn brief_poll_lag_heals_and_adds_nothing_when_recorded_covers_the_window() {
    let p = SubscriptionProvider::ClaudeCode;
    let cal = SharedCalibration::new(32);
    let step = |used: f64, recorded: f64| {
        let mut i = input(
            vec![account("a", p)],
            vec![quota("a", p, (0.0, 3), (used, 120))],
            vec![],
            vec![row_at(now(), 20, "acct:a", recorded)],
        );
        cal.augment(&mut i, now());
    };
    step(20.0, 24.0);
    step(22.0, 24.0); // provider ahead of the recorded value for a tick
    step(25.0, 30.0);
    let kept: Vec<f64> = cal.samples().iter().map(|s| s.utilization_frac).collect();
    assert_eq!(kept.len(), 2, "{kept:?}");
    assert!((kept[0] - 0.20).abs() < 1e-9 && (kept[1] - 0.25).abs() < 1e-9);

    // Router recorded $32 while the provider still showed 20%; it now shows
    // 26% with nothing new recorded. The rise has no value behind it, but
    // $32 covers 26% of $120, so nothing is added.
    let opened = now() - Duration::hours(48);
    let history = vec![CalibrationSample {
        account_id: "a".into(),
        tier_key: "claude_code:pro".into(),
        kind: WindowKind::SevenDay,
        scope: None,
        spent_usd: 32.0,
        utilization_frac: 0.20,
        observed_at: now() - Duration::hours(2),
        window_opened: Some(opened),
    }];
    let accounts = vec![account("a", p)];
    let quotas = vec![quota("a", p, (0.0, 3), (26.0, 120))];
    let usage = vec![row_at(now(), 20, "acct:a", 32.0)];
    assert!(
        quota_observed_rates_with_history(
            &accounts,
            &quotas,
            &usage,
            &Calibration::default(),
            &history,
            now(),
        )
        .is_empty()
    );
}

/// A new window is a fresh start: the same utilization is not a repeat, and
/// readings from the last window are not judged as the same window's rise.
#[test]
fn a_window_reset_starts_fresh_readings_and_checks() {
    let p = SubscriptionProvider::ClaudeCode;
    let cal = SharedCalibration::new(32);
    let at_week = |at: DateTime<Utc>| {
        let mut q = AccountQuota::new("a", p, at);
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            30.0,
            Some(at + Duration::hours(120)),
        ));
        let mut i = input(
            vec![account("a", p)],
            vec![q],
            vec![],
            vec![row_at(at, 20, "acct:a", 36.0)],
        );
        i.now = at;
        i
    };
    let mut first = at_week(now());
    cal.augment(&mut first, now());
    let next = now() + Duration::hours(168);
    let mut second = at_week(next);
    cal.augment(&mut second, next);
    let kept = cal.samples();
    assert_eq!(kept.len(), 2, "{kept:?}");
    assert_ne!(kept[0].window_opened, kept[1].window_opened);
    // The last window's reading is history, not this snapshot's repeat.
    assert_eq!(second.calibration_samples.len(), 1);
    let c = weekly(&plan(&second), "claude_code:pro");
    assert_eq!(c.source, CalibrationSource::Measured);

    // Last window: 10% with $50 recorded. This window: 50% with $50
    // recorded, which both whole-window checks call metered.
    let opened = now() - Duration::hours(48);
    let reading = |opened: DateTime<Utc>| CalibrationSample {
        account_id: "a".into(),
        tier_key: "claude_code:pro".into(),
        kind: WindowKind::SevenDay,
        scope: None,
        spent_usd: 50.0,
        utilization_frac: 0.10,
        observed_at: opened + Duration::hours(1),
        window_opened: Some(opened),
    };
    let accounts = vec![account("a", p)];
    let quotas = vec![quota("a", p, (0.0, 3), (50.0, 120))];
    let usage = vec![row_at(now(), 20, "acct:a", 50.0)];
    let cal = Calibration::default();
    let last_window = vec![reading(opened - Duration::hours(168))];
    assert!(
        quota_observed_rates_with_history(&accounts, &quotas, &usage, &cal, &last_window, now())
            .is_empty()
    );
    // The same reading taken in this window: the 40-point rise has no value
    // behind it, so the unexplained part is added.
    let this_window = vec![reading(opened)];
    let observed =
        quota_observed_rates_with_history(&accounts, &quotas, &usage, &cal, &this_window, now());
    let want = (0.5 * 120.0 - 50.0) / 48.0;
    assert!(
        (observed[&StreamKey::base(p)] - want).abs() < 1e-9,
        "{observed:?}"
    );
}

/// Review 1, P1-1: a redemption that keeps the window's clock drops use
/// inside one window (80% → 5%) while recorded value keeps counting from the
/// open. Readings are judged in the order they were taken, so the metered
/// readings before the drop still count and capacity stays at its true $100
/// instead of jumping to $600–$1,800.
#[test]
fn a_redemption_drop_inside_a_window_keeps_capacity_true() {
    let p = SubscriptionProvider::ClaudeCode;
    let opened = now() - Duration::hours(100);
    let resets = opened + Duration::hours(168);
    // (hours after open, used %, value recorded in the hour before)
    let steps = [
        (10, 10.0, 10.0),
        (20, 30.0, 20.0),
        (30, 50.0, 20.0),
        (40, 80.0, 30.0),
        (50, 5.0, 5.0),
        (60, 10.0, 5.0),
    ];
    let cal = SharedCalibration::new(32);
    let mut rows = Vec::new();
    let mut last = None;
    for (h, used, usd) in steps {
        let at = opened + Duration::hours(h);
        rows.push(row_at(at, 1, "acct:a", usd));
        let mut q = AccountQuota::new("a", p, at);
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            used,
            Some(resets),
        ));
        let mut i = input(vec![account("a", p)], vec![q], vec![], rows.clone());
        i.now = at;
        cal.augment(&mut i, at);
        last = Some(i);
    }
    let kept = cal.samples();
    assert_eq!(kept.len(), 6, "{kept:?}");
    assert!(kept.iter().all(|s| s.window_opened == Some(opened)));
    let spent: Vec<f64> = kept.iter().map(|s| s.spent_usd).collect();
    assert_eq!(spent, vec![10.0, 30.0, 50.0, 80.0, 85.0, 90.0]);

    let c = Calibration::from_samples(&kept).capacity("claude_code:pro", WindowKind::SevenDay);
    assert_eq!(c.source, CalibrationSource::Measured);
    assert!(
        (c.usd_per_window - 100.0).abs() < 1e-6,
        "{}",
        c.usd_per_window
    );
    let c = weekly(&plan(&last.unwrap()), "claude_code:pro");
    assert_eq!(c.source, CalibrationSource::Measured);
    assert!(
        (c.usd_per_window - 100.0).abs() < 1e-6,
        "{}",
        c.usd_per_window
    );
}

/// Review 1, P2-1: an exact five-point rise (10% → 15%) is checked for the
/// value recorded since, although `0.15 - 0.10` is just under `0.05`.
#[test]
fn an_exact_five_point_rise_is_checked_for_recorded_value() {
    let p = SubscriptionProvider::ClaudeCode;
    let opened = now() - Duration::hours(48);
    let accounts = vec![account("a", p)];
    let quotas = vec![quota("a", p, (0.0, 3), (15.0, 120))];
    // $12 recorded passes both whole-window checks at 15% of $120 ...
    let usage = vec![row_at(now(), 20, "acct:a", 12.0)];
    let cal = Calibration::default();
    assert!(quota_observed_rates(&accounts, &quotas, &usage, &cal, now()).is_empty());
    // ... but all of it was already recorded at 10%: the rise has no value
    // behind it, so the unexplained part is added.
    let history = vec![CalibrationSample {
        account_id: "a".into(),
        tier_key: "claude_code:pro".into(),
        kind: WindowKind::SevenDay,
        scope: None,
        spent_usd: 12.0,
        utilization_frac: 0.10,
        observed_at: now() - Duration::hours(2),
        window_opened: Some(opened),
    }];
    let rise = quotas[0].buckets[1].used_pct / 100.0 - history[0].utilization_frac;
    assert!(rise < pill_router_planner::demand::MIN_RECENT_METERING_DELTA_UTIL);
    let observed =
        quota_observed_rates_with_history(&accounts, &quotas, &usage, &cal, &history, now());
    let want = (0.15 * 120.0 - 12.0) / 48.0;
    assert!(
        (observed[&StreamKey::base(p)] - want).abs() < 1e-9,
        "{observed:?}"
    );
}

/// A pro weekly reading on `a` in the window that opened at `opened`.
fn pro_reading(
    used: f64,
    spent: f64,
    opened: DateTime<Utc>,
    at: DateTime<Utc>,
) -> CalibrationSample {
    CalibrationSample {
        account_id: "a".into(),
        tier_key: "claude_code:pro".into(),
        kind: WindowKind::SevenDay,
        scope: None,
        spent_usd: spent,
        utilization_frac: used,
        observed_at: at,
        window_opened: Some(opened),
    }
}

/// Review N-3(a): the lane was metered at $100 (10% → 80% with value in
/// step), then a redemption that keeps the window's clock dropped use to 5%.
/// A leased climb back to 50% with nothing new recorded is judged on the
/// segment since the drop alone: value recorded before it explains nothing.
#[test]
fn a_leased_climb_after_a_same_window_drop_is_not_metered() {
    let p = SubscriptionProvider::ClaudeCode;
    let opened = now() - Duration::hours(100);
    let resets = opened + Duration::hours(168);
    let pre: Vec<_> = [
        (0.10, 10.0, 10),
        (0.30, 30.0, 20),
        (0.50, 50.0, 30),
        (0.80, 80.0, 40),
    ]
    .into_iter()
    .map(|(u, usd, h)| pro_reading(u, usd, opened, opened + Duration::hours(h)))
    .collect();
    let cal = Calibration::from_samples(&pre);
    let c = cal.capacity("claude_code:pro", WindowKind::SevenDay);
    assert_eq!(c.source, CalibrationSource::Measured);
    assert!((c.usd_per_window - 100.0).abs() < 1e-9);

    let accounts = vec![account("a", p)];
    let week = |used: f64| {
        let mut q = AccountQuota::new("a", p, now());
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            used,
            Some(resets),
        ));
        vec![q]
    };
    let usage = |usd: f64| vec![row_at(now(), 50, "acct:a", usd)];
    let with_drop = |drop_at: DateTime<Utc>| {
        let mut h = pre.clone();
        h.push(pro_reading(0.05, 80.0, opened, drop_at));
        h
    };
    let rate = |history: &[CalibrationSample], used: f64, usd: f64| {
        quota_observed_rates_with_history(&accounts, &week(used), &usage(usd), &cal, history, now())
            .get(&StreamKey::base(p))
            .copied()
            .unwrap_or(0.0)
    };

    // 5% → 50% over 10h with $0 recorded since the drop: 45 points of a
    // $100 window over 10h.
    let history = with_drop(now() - Duration::hours(10));
    let got = rate(&history, 50.0, 80.0);
    assert!((got - 4.5).abs() < 1e-9, "{got}");
    // In any order.
    let mut shuffled = history.clone();
    shuffled.reverse();
    assert!((rate(&shuffled, 50.0, 80.0) - 4.5).abs() < 1e-9);
    // A climb right after the drop is spread over the 6h weekly floor.
    let got = rate(&with_drop(now() - Duration::hours(2)), 50.0, 80.0);
    assert!((got - 45.0 / 6.0).abs() < 1e-9, "{got}");
    // The same climb with its $45 recorded is metered.
    assert_eq!(rate(&history, 50.0, 125.0), 0.0);
    // A snapshot that is itself the drop adds nothing.
    assert_eq!(rate(&pre, 5.0, 80.0), 0.0);
    // Without the drop in history, the whole-window checks still apply.
    assert_eq!(rate(&pre, 85.0, 85.0), 0.0);

    // A redemption back to 0%: a leased climb to 50% is not metered.
    let mut zero = pre.clone();
    zero.push(pro_reading(0.0, 80.0, opened, now() - Duration::hours(10)));
    let got = rate(&zero, 50.0, 80.0);
    assert!((got - 5.0).abs() < 1e-9, "{got}");
    assert_eq!(rate(&zero, 50.0, 130.0), 0.0);
}

/// Review N-3(b): a same-window drop where use after it revisits the exact
/// pre-drop percentages. `augment` keeps the readings before the drop,
/// `build_world` keeps the live reading after it, and the plan calibrates
/// exactly as the recorded history does, at the true $100.
#[test]
fn revisiting_pre_drop_utilization_keeps_every_reading() {
    let p = SubscriptionProvider::ClaudeCode;
    let opened = now() - Duration::hours(100);
    let resets = opened + Duration::hours(168);
    // (hours after open, used %, value recorded in the hour before)
    let steps = [
        (10, 10.0, 10.0),
        (20, 30.0, 20.0),
        (30, 50.0, 20.0),
        (40, 80.0, 30.0),
        (50, 5.0, 5.0),
        (60, 10.0, 5.0),
        (70, 30.0, 20.0),
        (80, 50.0, 20.0),
        (90, 80.0, 30.0),
    ];
    let cal = SharedCalibration::new(32);
    let mut rows = Vec::new();
    let mut last = None;
    for (n, (h, used, usd)) in steps.into_iter().enumerate() {
        let at = opened + Duration::hours(h);
        rows.push(row_at(at, 1, "acct:a", usd));
        let mut q = AccountQuota::new("a", p, at);
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            used,
            Some(resets),
        ));
        let mut i = input(vec![account("a", p)], vec![q], vec![], rows.clone());
        i.now = at;
        cal.augment(&mut i, at);
        // Every earlier reading is handed over, the current one is not.
        assert_eq!(cal.samples().len(), n + 1);
        assert_eq!(
            i.calibration_samples.len(),
            n,
            "{:?}",
            i.calibration_samples
        );
        // Calling it again changes nothing.
        let mut again = i.clone();
        cal.augment(&mut again, at);
        assert_eq!(again.calibration_samples, i.calibration_samples);
        // The plan calibrates exactly as the recorded history does.
        let want = Calibration::from_samples(&cal.samples())
            .capacity("claude_code:pro", WindowKind::SevenDay);
        let got = weekly(&plan(&i), "claude_code:pro");
        assert_eq!(got.source, want.source, "step {n}");
        assert!(
            (got.usd_per_window - want.usd_per_window).abs() < 1e-9,
            "step {n}: {} != {}",
            got.usd_per_window,
            want.usd_per_window
        );
        last = Some(i);
    }
    let kept = cal.samples();
    let spent: Vec<f64> = kept.iter().map(|s| s.spent_usd).collect();
    assert_eq!(
        spent,
        vec![10.0, 30.0, 50.0, 80.0, 85.0, 90.0, 110.0, 130.0, 160.0]
    );
    let last = last.unwrap();
    // Every pre-drop reading is still handed to the planner.
    for u in [0.10, 0.30, 0.50, 0.80] {
        assert!(
            last.calibration_samples
                .iter()
                .any(|s| (s.utilization_frac - u).abs() < 1e-9 && s.spent_usd < 85.0),
            "{u}: {:?}",
            last.calibration_samples
        );
    }
    let c = weekly(&plan(&last), "claude_code:pro");
    assert_eq!(c.source, CalibrationSource::Measured);
    assert!(
        (c.usd_per_window - 100.0).abs() < 1e-6,
        "{}",
        c.usd_per_window
    );
    let (_, from_world) = build_world(&last);
    assert!(
        (from_world
            .capacity("claude_code:pro", WindowKind::SevenDay)
            .usd_per_window
            - 100.0)
            .abs()
            < 1e-6
    );
    // The climb after the drop was metered: no quota burn on top.
    let (world, _) = build_world(&last);
    assert_eq!(
        world.demand.streams[&StreamKey::base(p)].observed_usd_per_hour,
        0.0
    );
}

/// Review P2-1: a busy window keeps a reading on most planner ticks. Four
/// readings before a drop to 5%, then 31 metered rises of two points: the
/// history (32 per lane) evicts readings no segment needs, so the drop and
/// the reading before it stay, capacity stays $100 and metering still
/// measures from the drop.
#[test]
fn a_busy_window_keeps_its_drop_in_a_full_history() {
    let p = SubscriptionProvider::ClaudeCode;
    let opened = now() - Duration::hours(100);
    let resets = opened + Duration::hours(168);
    let pre_drop = pro_reading(0.80, 80.0, opened, opened + Duration::hours(4));
    let drop = pro_reading(0.05, 85.0, opened, opened + Duration::hours(10));
    let mut hist = CalibrationHistory::new(32);
    for (n, (u, usd)) in [(0.10, 10.0), (0.30, 30.0), (0.50, 50.0)]
        .into_iter()
        .enumerate()
    {
        hist.push(pro_reading(
            u,
            usd,
            opened,
            opened + Duration::hours(1 + n as i64),
        ));
    }
    hist.push(pre_drop.clone());
    hist.push(drop.clone());
    for i in 1..=31 {
        hist.push(pro_reading(
            0.05 + 0.02 * i as f64,
            85.0 + 2.0 * i as f64,
            opened,
            opened + Duration::hours(10 + i),
        ));
    }
    let history = hist.all();
    assert_eq!(history.len(), 32);
    assert_eq!(history[0], pre_drop);
    assert_eq!(history[1], drop);

    let cal = hist.calibration();
    let c = cal.capacity("claude_code:pro", WindowKind::SevenDay);
    assert_eq!(c.source, CalibrationSource::Measured);
    assert!(
        (c.usd_per_window - 100.0).abs() < 1e-6,
        "{}",
        c.usd_per_window
    );

    // Live: 90% with nothing recorded since the last reading (67%, $147).
    // From the drop, 85 points of $100 have $62 behind them; the whole-window
    // checks alone would read $147 as covering 90% and add nothing.
    let mut q = AccountQuota::new("a", p, now());
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        90.0,
        Some(resets),
    ));
    let observed = quota_observed_rates_with_history(
        &[account("a", p)],
        &[q],
        &[row_at(now(), 60, "acct:a", 147.0)],
        &cal,
        &history,
        now(),
    );
    let want = (0.85 * 100.0 - 62.0) / 90.0;
    let got = observed.get(&StreamKey::base(p)).copied().unwrap_or(0.0);
    assert!((got - want).abs() < 1e-6, "{got} != {want}: {observed:?}");
}

/// Review P2-2: `build_world` keeps a live reading after a drop that
/// revisits a pre-drop utilization. History holds 80% ($80) and the drop to
/// 5% ($85); the live snapshot is 80% again with $160 recorded. Kept, it is
/// a second estimate ($75 over 75 points) and the tier is measured at $100;
/// deduped against the pre-drop 80% it would leave one estimate (nominal).
#[test]
fn build_world_keeps_a_live_reading_that_revisits_a_pre_drop_value() {
    let p = SubscriptionProvider::ClaudeCode;
    let opened = now() - Duration::hours(100);
    let at = opened + Duration::hours(90);
    let mut q = AccountQuota::new("a", p, at);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        80.0,
        Some(opened + Duration::hours(168)),
    ));
    let mut i = input(
        vec![account("a", p)],
        vec![q],
        vec![],
        vec![row_at(at, 1, "acct:a", 160.0)],
    );
    i.now = at;
    i.calibration_samples = vec![
        pro_reading(0.80, 80.0, opened, opened + Duration::hours(40)),
        pro_reading(0.05, 85.0, opened, opened + Duration::hours(50)),
    ];
    // History alone: one estimate, not measured.
    let alone = Calibration::from_samples(&i.calibration_samples)
        .capacity("claude_code:pro", WindowKind::SevenDay);
    assert_eq!(alone.source, CalibrationSource::Nominal);
    assert_eq!(alone.usd_per_window, 120.0);

    let (_, cal) = build_world(&i);
    let c = cal.capacity("claude_code:pro", WindowKind::SevenDay);
    assert_eq!(c.source, CalibrationSource::Measured);
    assert!(
        (c.usd_per_window - 100.0).abs() < 1e-6,
        "{}",
        c.usd_per_window
    );
    let c = weekly(&plan(&i), "claude_code:pro");
    assert_eq!(c.source, CalibrationSource::Measured);
}

/// A Claude Max 20x account ($2400 / 7d nominal) at `seven_day = 100%`
/// with its Fable lane (half the weekly allowance) at `fable_pct`, both
/// resetting in `reset_h` hours, and its Fable launch reset: scoped, keeps
/// the week's clock and hands the Fable share back to the weekly limit.
fn exhausted_fable(
    id: &str,
    fable_pct: f64,
    reset_h: i64,
) -> (AccountConfig, AccountQuota, BankedGrant) {
    exhausted_fable_on(id, "max_20x", fable_pct, reset_h)
}

/// [`exhausted_fable`] on a Claude account of plan `tier`.
fn exhausted_fable_on(
    id: &str,
    tier: &str,
    fable_pct: f64,
    reset_h: i64,
) -> (AccountConfig, AccountQuota, BankedGrant) {
    let p = SubscriptionProvider::ClaudeCode;
    let mut acct = account(id, p);
    acct.plan_tier = tier.into();
    let mut q = quota(id, p, (0.0, 3), (100.0, reset_h));
    let mut fable = QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
        fable_pct,
        Some(now() + Duration::hours(reset_h)),
    );
    fable.allowance_of_weekly = Some(0.5);
    q.upsert_bucket(fable);
    let mut g = grant(&format!("{id}:launch-fable"), id, p);
    g.label = "New model launch: one Fable reset".into();
    g.scope = GrantScope::Scoped("fable".into());
    g.clears = vec![GrantClears::FiveHour, GrantClears::ScopedWeekly];
    g.gives_back_weekly = true;
    g.restarts_week = false;
    (acct, q, g)
}

/// General Claude and Fable demand on `target`, in USD per hour.
fn claude_and_fable_usage(target: &str, general: f64, fable: f64) -> Vec<UsageRollup> {
    let mut u = flat_usage(target, "claude-opus-5-5", general);
    u.extend(flat_usage(target, "claude-fable-5-2", fable));
    u
}

/// Exhausted Fable accounts `(id, fable %, reset in hours)`, each with
/// `general` + `fable` USD/h of its own recorded use: recorded use explains
/// each drained week, so no unmetered burn is added on top and forecast
/// demand is exactly the sum.
fn fable_fleet(accounts: &[(&str, f64, i64)], general: f64, fable: f64) -> PlannerInput {
    let mut i = input(Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (id, pct, reset_h) in accounts {
        let (a, q, g) = exhausted_fable(id, *pct, *reset_h);
        i.accounts.push(a);
        i.quotas.push(q);
        i.grants.push(g);
        i.usage.extend(claude_and_fable_usage(
            &format!("acct:{id}"),
            general,
            fable,
        ));
    }
    i
}

fn scheduled(p: &ResetPlan) -> Vec<&str> {
    let mut ids: Vec<&str> = p
        .recommendations
        .iter()
        .filter(|r| r.scheduled_at.is_some())
        .map(|r| r.account_id.as_str())
        .collect();
    ids.sort();
    ids
}

#[test]
fn drained_week_with_a_full_fable_lane_spends_the_fable_reset_now() {
    for api in [true, false] {
        let mut i = fable_fleet(&[("a", 98.0, 120)], 6.0, 4.0);
        i.api_fallback_available = api;
        let plan = plan(&i);
        let r = rec(&plan, "a:launch-fable");
        assert_eq!(
            r.action,
            RecommendationAction::SpendNow,
            "api {api}: {}",
            r.reason
        );
        assert!(
            r.reason.starts_with("Used now: Claude Code ran out"),
            "{}",
            r.reason
        );
        assert!(
            r.reason.contains("hands back ~49% of the weekly limit"),
            "{}",
            r.reason
        );
        assert!(r.net_value_usd > 0.0, "api {api}: {r:?}");
        let rw = &plan.runway[0];
        assert!(rw.days_runway < 0.1, "{rw:?}");
        assert!(rw.days_runway_with_resets > rw.days_runway, "{rw:?}");
        if !api {
            assert_eq!(
                r.api_usd_saved, 0.0,
                "no paid fallback, no API savings: {r:?}"
            );
            assert!(r.hours_gained > 0.0, "{r:?}");
        }
        // The planned redemption restores 49% of the week, counted once.
        let (world, _) = build_world(&i);
        let s = world.simulate(&vec![Some(0)], false);
        let e = &s.events[0];
        assert!(
            (e.weekly_giveback_usd - 0.49 * 2400.0).abs() < 1e-6,
            "{e:?}"
        );
        assert!((e.recovered_usd - 0.49 * 2400.0).abs() < 1e-6, "{e:?}");
        assert!(e.usable_usd <= e.recovered_usd + 1e-9, "{e:?}");
    }
}

#[test]
fn the_fullest_fable_lane_is_spent_first() {
    // $10.05/h needs ~$603 before the natural reset in 60h: the 98% ($1176)
    // or the 60% ($720) reset covers it alone, the 41% ($492) does not.
    let one = fable_fleet(
        &[("c41", 41.0, 60), ("a98", 98.0, 60), ("b60", 60.0, 60)],
        2.5,
        0.85,
    );
    let plan = plan(&one);
    assert_eq!(scheduled(&plan), vec!["a98"], "{:?}", plan.recommendations);
    assert_eq!(
        rec(&plan, "a98:launch-fable").action,
        RecommendationAction::SpendNow
    );
    // $15.6/h needs $1872 before the reset in 120h: 98% ($1176) + 60%
    // ($720) covers it, 98% + 41% ($1668) does not.
    let two = fable_fleet(
        &[("c41", 41.0, 120), ("a98", 98.0, 120), ("b60", 60.0, 120)],
        4.0,
        1.2,
    );
    let plan = pill_router_planner::plan(&two);
    // The next reset goes once the pool runs out again: the fuller lane
    // left, never both at once.
    let sched = scheduled(&plan);
    assert!(sched.contains(&"b60"), "{:?}", plan.recommendations);
    let at = |id: &str| rec(&plan, &format!("{id}:launch-fable")).scheduled_at;
    assert!(at("b60") > at("a98"), "{:?}", plan.recommendations);
    if let Some(c) = at("c41") {
        assert!(Some(c) > at("b60"), "{:?}", plan.recommendations);
    }
    assert_eq!(
        rec(&plan, "a98:launch-fable").action,
        RecommendationAction::SpendNow
    );
}

#[test]
fn a_grant_an_hour_before_its_natural_reset_is_not_wasted() {
    // A (95% Fable) refills on its own in 1h; B (65% Fable) only in 5 days.
    // $40/h of general demand drains A's fresh week by hour 61, before B's
    // natural reset at hour 120: B's reset is the one worth spending.
    let i = fable_fleet(&[("a", 95.0, 1), ("b", 65.0, 120)], 20.0, 0.0);
    let plan = plan(&i);
    assert_eq!(
        rec(&plan, "a:launch-fable").action,
        RecommendationAction::Wait,
        "{:?}",
        plan.recommendations
    );
    assert!(
        rec(&plan, "b:launch-fable").scheduled_at.is_some(),
        "{:?}",
        plan.recommendations
    );
}

#[test]
fn a_nearly_empty_fable_lane_is_not_spent() {
    // Half of a 1% Fable lane handed back leaves the week at 99.5%: the
    // account still could not serve, so the reset helps nothing.
    let i = fable_fleet(&[("a", 1.0, 120)], 6.0, 4.0);
    let plan = plan(&i);
    let r = rec(&plan, "a:launch-fable");
    assert_eq!(r.action, RecommendationAction::Wait, "{}", r.reason);
    assert!(r.scheduled_at.is_none(), "{r:?}");
    // The pool is out now: the reason says so plainly.
    assert!(
        r.reason
            .contains("is out, but resetting `a` would give back too little"),
        "{}",
        r.reason
    );
}

#[test]
fn a_small_fable_lane_is_spent_only_once_nothing_else_can_serve() {
    // Claude is fully out and the only reset hands back 5% of the week
    // (half of a 10% Fable lane), under the 8% floor: a sliver beats
    // nothing, so it goes (P2-1).
    let i = fable_fleet(&[("a", 10.0, 120)], 6.0, 4.0);
    let plan = plan(&i);
    let r = rec(&plan, "a:launch-fable");
    assert_eq!(r.action, RecommendationAction::SpendNow, "{}", r.reason);
    // A reset that clears the floor goes first, though the sliver's
    // account refills later.
    let i = fable_fleet(&[("a", 10.0, 120), ("b", 60.0, 60)], 6.0, 4.0);
    let plan = pill_router_planner::plan(&i);
    assert_eq!(
        rec(&plan, "b:launch-fable").action,
        RecommendationAction::SpendNow,
        "{:?}",
        plan.recommendations
    );
    let r = rec(&plan, "a:launch-fable");
    assert_ne!(r.scheduled_at, Some(now()), "{r:?}");
}

#[test]
fn a_full_fable_lane_waits_while_healthy_accounts_cover_demand() {
    let p = SubscriptionProvider::ClaudeCode;
    let mut i = fable_fleet(&[("a", 98.0, 120)], 4.0, 2.0);
    for id in ["b", "c"] {
        let mut acct = account(id, p);
        acct.plan_tier = "max_20x".into();
        i.accounts.push(acct);
        i.quotas.push(quota(id, p, (0.0, 3), (0.0, 120)));
    }
    let plan = plan(&i);
    let r = rec(&plan, "a:launch-fable");
    assert_eq!(r.action, RecommendationAction::Wait, "{}", r.reason);
    assert!(r.scheduled_at.is_none(), "{r:?}");
}

#[test]
fn fable_resets_chain_when_the_pool_runs_dry_again() {
    // $16/h needs $1920 before the natural reset: 98% ($1176) lasts ~73h,
    // then the 75% reset ($900) carries on when the pool runs dry again.
    let i = fable_fleet(&[("a98", 98.0, 120), ("b75", 75.0, 120)], 6.0, 2.0);
    let plan = plan(&i);
    let first = rec(&plan, "a98:launch-fable");
    assert_eq!(
        first.action,
        RecommendationAction::SpendNow,
        "{}",
        first.reason
    );
    let second = rec(&plan, "b75:launch-fable");
    match second.action {
        RecommendationAction::ScheduleAt(t) => {
            assert!(t >= now() + Duration::hours(60), "{t}");
            assert!(t <= now() + Duration::hours(100), "{t}");
        }
        ref other => panic!("{other:?}: {}", second.reason),
    }
}

// --- Live Fable starvation: rescue now, tier-fair waste, weekly-only use,
// per-provider paid fallback and hard locks. ---

const CC: SubscriptionProvider = SubscriptionProvider::ClaudeCode;

/// The planned redemption of grant `id` alone, simulated at `hour`.
fn redemption_at(i: &PlannerInput, id: &str, hour: usize) -> RedemptionEvent {
    let (world, _) = build_world(i);
    let gi = world.grants.iter().position(|g| g.grant.id == id).unwrap();
    let mut s = world.empty_schedule();
    s[gi] = Some(hour);
    let e = world
        .simulate(&s, false)
        .events
        .into_iter()
        .find(|e| e.grant_index == gi)
        .unwrap();
    assert!(e.applied, "{e:?}");
    e
}

fn assert_no_paid_api_claims(r: &GrantRecommendation) {
    assert_eq!(
        r.api_usd_saved, 0.0,
        "no paid fallback, no API savings: {r:?}"
    );
    assert!(!r.reason.contains("paid API"), "{}", r.reason);
}

#[test]
fn a_starved_max_20x_pool_spends_its_fable_reset_now_instead_of_tomorrow() {
    // Weekly limit spent, Fable lane at 32%, natural reset 35h away, every
    // Claude account out right now and no paid fallback for Claude.
    let mut i = fable_fleet(&[("a", 32.0, 35)], 10.0, 4.0);
    i.api_fallback_by_provider.insert(CC, false);
    let plan = plan(&i);
    let r = rec(&plan, "a:launch-fable");
    assert_eq!(r.action, RecommendationAction::SpendNow, "{}", r.reason);
    assert_eq!(r.trigger, RecommendationTrigger::ShortfallRescue);
    assert!(r.hours_gained > 0.0, "{r:?}");
    assert!(r.net_value_usd > 0.0, "{r:?}");
    assert_no_paid_api_claims(r);
    assert!(!plan.summary.contains("paid API"), "{}", plan.summary);
    // The reason's dollars are the weekly share it names, never inflated
    // by the 5h window the grant also clears.
    let e = redemption_at(&i, "a:launch-fable", 0);
    assert!(
        r.reason
            .contains(&format!("(~${:.0})", e.weekly_giveback_usd)),
        "{}: {e:?}",
        r.reason
    );
}

#[test]
fn a_max_20x_fable_rescue_outranks_a_fuller_max_5x_lane() {
    // 32% of a Max 20x Fable lane is several times the capacity of 41% of
    // a Max 5x one; either covers the pool's next hours alone.
    let mut i = input(Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (id, tier, pct) in [("small", "max_5x", 41.0), ("big", "max_20x", 32.0)] {
        let (a, q, g) = exhausted_fable_on(id, tier, pct, 35);
        i.accounts.push(a);
        i.quotas.push(q);
        i.grants.push(g);
        i.usage
            .extend(claude_and_fable_usage(&format!("acct:{id}"), 3.0, 1.5));
    }
    i.api_fallback_by_provider.insert(CC, false);
    let big = redemption_at(&i, "big:launch-fable", 0);
    let small = redemption_at(&i, "small:launch-fable", 0);
    assert!(
        big.weekly_giveback_usd > small.weekly_giveback_usd,
        "{big:?} {small:?}"
    );
    let plan = plan(&i);
    let r = rec(&plan, "big:launch-fable");
    assert_eq!(r.action, RecommendationAction::SpendNow, "{}", r.reason);
    assert_no_paid_api_claims(r);
    let other = rec(&plan, "small:launch-fable");
    assert_ne!(
        other.action,
        RecommendationAction::SpendNow,
        "{:?}",
        plan.recommendations
    );
}

#[test]
fn a_fleet_stuck_behind_five_hour_caps_is_rescued_now() {
    // Two Max 5x accounts with half their week left but full 5h windows
    // (back in 1h and 4h, and then capped at their 5h rate), and a Max 20x
    // account whose week is spent with its Fable lane at 32%.
    let mut i = fable_fleet(&[("a", 32.0, 35)], 20.0, 6.0);
    for (id, five_h) in [("b", 1), ("c", 4)] {
        let mut acct = account(id, CC);
        acct.plan_tier = "max_5x".into();
        i.accounts.push(acct);
        i.quotas.push(quota(id, CC, (100.0, five_h), (50.0, 100)));
        i.usage
            .extend(flat_usage(&format!("acct:{id}"), "claude-opus-5-5", 1.0));
    }
    i.api_fallback_by_provider.insert(CC, false);
    let (world, _) = build_world(&i);
    let baseline = world.simulate(&world.empty_schedule(), false);
    assert_eq!(baseline.providers[&CC].dry.first(), Some(&true));
    let plan = plan(&i);
    let r = rec(&plan, "a:launch-fable");
    assert_eq!(r.action, RecommendationAction::SpendNow, "{}", r.reason);
    assert_no_paid_api_claims(r);
    // Later hours, once the account's 5h window has filled, credit only the
    // weekly capacity handed back as weekly use.
    for h in [0, 6, 12, 20, 30] {
        let e = redemption_at(&i, "a:launch-fable", h);
        assert!(
            e.weekly_usable_usd <= e.weekly_giveback_usd + 1e-6,
            "hour {h}: {e:?}"
        );
        assert!(
            e.weekly_usable_usd <= e.usable_usd + 1e-9,
            "hour {h}: {e:?}"
        );
    }
}

#[test]
fn a_hard_locked_account_with_a_stale_reading_does_not_hide_a_starved_pool() {
    // `l` last read 80% of its week and 50% of its 5h window, but it is
    // rate-limited for the next 4h: right now nothing serves Claude.
    let mut i = fable_fleet(&[("a", 32.0, 35)], 20.0, 6.0);
    let mut l = account("l", CC);
    l.plan_tier = "max_20x".into();
    i.accounts.push(l);
    i.quotas.push(quota("l", CC, (50.0, 3), (80.0, 100)));
    i.usage.extend(flat_usage("acct:l", "claude-opus-5-5", 4.0));
    let unlocked = {
        let (world, _) = build_world(&i);
        world.simulate(&world.empty_schedule(), false)
    };
    assert_eq!(unlocked.providers[&CC].dry.first(), Some(&false));
    i.active_locks
        .insert("l".into(), now() + Duration::hours(4));
    let (world, _) = build_world(&i);
    let locked = world.simulate(&world.empty_schedule(), false);
    assert!(
        locked.providers[&CC].dry[..4].iter().all(|d| *d),
        "{locked:?}"
    );

    let plan = plan(&i);
    let r = rec(&plan, "a:launch-fable");
    assert_eq!(r.action, RecommendationAction::SpendNow, "{}", r.reason);

    let mut fi = i.clone();
    fi.horizon_hours = Some(24);
    let f = build_detailed_forecast(&fi, &[], &ForecastOptions::default());
    let lane = f.swimlanes.iter().find(|s| s.account_id == "l").unwrap();
    let first = &lane.segments[0];
    assert_eq!(first.state, LaneState::Locked, "{lane:?}");
    assert_eq!(first.start_usable_pct, 0.0, "{lane:?}");
    assert_eq!(first.end_t, now() + Duration::hours(4), "{lane:?}");
    assert_ne!(lane.segments[1].state, LaneState::Locked, "{lane:?}");
}

#[test]
fn another_providers_paid_fallback_never_covers_claude() {
    // Codex routes fall back to a paid API; Claude Code's are
    // subscription-only, so Claude's shortfall is work that stops.
    let mut i = fable_fleet(&[("a", 32.0, 35)], 10.0, 4.0);
    let cx = SubscriptionProvider::Codex;
    i.accounts.push(account("x", cx));
    i.quotas.push(quota("x", cx, (0.0, 3), (0.0, 100)));
    i.usage.extend(flat_usage("acct:x", "gpt-6", 0.2));
    i.api_fallback_available = true;
    i.api_fallback_by_provider.insert(cx, true);
    i.api_fallback_by_provider.insert(CC, false);

    let (world, _) = build_world(&i);
    assert!(world.has_api_fallback(cx));
    assert!(!world.has_api_fallback(CC));
    let baseline = world.simulate(&world.empty_schedule(), false);
    assert!(baseline.unmet_usd > 0.0, "{baseline:?}");
    assert_eq!(baseline.api_fallback_usd, 0.0, "Codex never spills");

    let v = evaluate_schedule(&i, &[("a:launch-fable", 0)]);
    assert!(v.recovered_hours_value_usd > 0.0, "{v:?}");
    assert_eq!(v.avoided_api_fallback_usd, 0.0, "{v:?}");

    let plan = plan(&i);
    let r = rec(&plan, "a:launch-fable");
    assert_eq!(r.action, RecommendationAction::SpendNow, "{}", r.reason);
    assert!(r.hours_gained > 0.0, "{r:?}");
    assert_no_paid_api_claims(r);
    assert!(!plan.summary.contains("paid API"), "{}", plan.summary);
    let claude = plan.runway.iter().find(|w| w.provider == CC).unwrap();
    assert_eq!(claude.api_usd_saved, 0.0, "{claude:?}");

    let mut fi = i.clone();
    fi.horizon_hours = Some(24);
    let f = build_detailed_forecast(&fi, &[], &ForecastOptions::default());
    let pts = &f.series[&CC];
    assert_eq!(pts[0].outcome_without, HourOutcome::Outage);
    assert!(pts[0].unmet_usd_without > 0.0);
    // Codex still has its fallback, so the forecast says one exists.
    assert!(f.paid_api.api_fallback_available);
    assert_eq!(f.paid_api.total_spill_usd_without, 0.0);
    let only_claude = build_detailed_forecast(
        &fi,
        &[],
        &ForecastOptions {
            provider: Some(CC),
            ..ForecastOptions::default()
        },
    );
    assert!(!only_claude.paid_api.api_fallback_available);
}

#[test]
fn the_weekly_reason_names_the_weekly_give_back_not_the_cleared_five_hour_window() {
    // The account's 5h window is 80% used: the grant also clears it, so it
    // recovers more than the weekly share it hands back.
    let (a, mut q, g) = exhausted_fable("a", 32.0, 35);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        80.0,
        Some(now() + Duration::hours(3)),
    ));
    let mut i = input(
        vec![a],
        vec![q],
        vec![g],
        claude_and_fable_usage("acct:a", 10.0, 4.0),
    );
    i.api_fallback_by_provider.insert(CC, false);
    let e = redemption_at(&i, "a:launch-fable", 0);
    assert!(
        e.recovered_usd > e.weekly_giveback_usd + 1.0,
        "the 5h window must add to the recovery: {e:?}"
    );
    let plan = plan(&i);
    let r = rec(&plan, "a:launch-fable");
    assert_eq!(r.action, RecommendationAction::SpendNow, "{}", r.reason);
    assert!(
        r.reason
            .contains(&format!("(~${:.0})", e.weekly_giveback_usd)),
        "{}: {e:?}",
        r.reason
    );
    assert!(
        !r.reason.contains(&format!("(~${:.0})", e.recovered_usd)),
        "{}: {e:?}",
        r.reason
    );
}

/// A Max 20x account `l` whose last reading shows 80% of its week (and 50%
/// of its 5h window) used, with its Fable lane at `fable_pct`, but which is
/// hard-locked for the next 100h, with $10/h of general demand.
fn locked_stale_fable(fable_pct: f64) -> PlannerInput {
    let (a, mut q, g) = exhausted_fable_on("l", "max_20x", fable_pct, 120);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        50.0,
        Some(now() + Duration::hours(3)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        80.0,
        Some(now() + Duration::hours(120)),
    ));
    let mut i = input(
        vec![a],
        vec![q],
        vec![g],
        flat_usage("acct:l", "claude-opus-5-5", 10.0),
    );
    i.active_locks
        .insert("l".into(), now() + Duration::hours(100));
    i
}

#[test]
fn a_reset_on_a_locked_account_restores_only_what_it_hands_back() {
    use pill_router_planner::simulator::apply_redemption;
    for pct in [10.0, 32.0] {
        let i = locked_stale_fable(pct);
        let (world, _) = build_world(&i);
        let mut acct = world.accounts[0].clone();
        assert!(acct.lock_until.is_some());
        let base = acct.base_lane().unwrap();
        let out = apply_redemption(&mut acct, &world.grants[0].grant, now(), true);
        assert!(out.applied, "{}", out.note);
        let week = acct.lanes[base].week.as_ref().unwrap();
        // Only the Fable share handed back is weekly headroom: the 20% the
        // stale reading showed is not.
        let handed = pct / 100.0 * 0.5 * week.cap_usd;
        assert!((out.weekly_giveback_usd - handed).abs() < 1e-6, "{out:?}");
        assert!(
            (week.cap_usd - week.used_usd - handed).abs() < 1e-6,
            "{week:?}"
        );
        assert_eq!(acct.lock_until, None, "the reset lifts the lock");
        let e = redemption_at(&i, "l:launch-fable", 0);
        assert!(e.weekly_usable_usd <= e.weekly_giveback_usd + 1e-6, "{e:?}");

        // The account is locked and the pool starved, with no other reset:
        // a 10% lane (5% of the week, under the 8% floor) is spent now as
        // the only thing that helps (P2-1), and so is a 32% lane.
        let plan = plan(&i);
        let r = rec(&plan, "l:launch-fable");
        assert_eq!(
            r.action,
            RecommendationAction::SpendNow,
            "{pct}%: {}",
            r.reason
        );
    }
}

#[test]
fn a_dip_under_the_paid_api_threshold_is_no_live_rescue() {
    // A Pro account with a paid fallback: its 5h window is full for one more
    // hour (about $1 of paid API, within the tolerated $1/day) and its week
    // drains in about a day. The grant waits for the drained week instead of
    // being spent on the dip.
    let i = input(
        vec![account("a", CC)],
        vec![quota("a", CC, (100.0, 1), (80.0, 150))],
        vec![grant("g", "a", CC)],
        flat_usage("acct:a", "claude-opus-5-5", 1.0),
    );
    assert_eq!(i.config.fallback_threshold_usd, 1.0);
    let (world, _) = build_world(&i);
    let baseline = world.simulate(&world.empty_schedule(), false);
    let s = &baseline.providers[&CC];
    assert_eq!(s.dry.first(), Some(&true));
    let day0: f64 = s.spill_usd.iter().take(24).sum();
    assert!(day0 <= i.config.fallback_threshold_usd + 1e-9, "{day0}");
    let plan = plan(&i);
    let r = rec(&plan, "g");
    match r.action {
        RecommendationAction::ScheduleAt(t) => {
            assert!(t >= now() + Duration::hours(12), "{t}")
        }
        ref other => panic!("{other:?}: {}", r.reason),
    }
}

#[test]
fn a_starved_pool_spends_a_lapsing_grant_on_a_locked_account_now() {
    // `l` is locked until its week resets (35h) while its stale reading
    // shows 20% of the week left and an empty 5h window, so nothing about
    // the reading itself says it is drained. Its Fable grant lapses in
    // 150h. The lock alone makes hour 0 a rescue: the grant is spent now,
    // not held to the last hour before the reset.
    let (a, mut q, mut g) = exhausted_fable_on("l", "max_20x", 32.0, 35);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        80.0,
        Some(now() + Duration::hours(35)),
    ));
    g.expires_at = Some(now() + Duration::hours(150));
    let mut i = input(
        vec![a],
        vec![q],
        vec![g],
        flat_usage("acct:l", "claude-opus-5-5", 10.0),
    );
    i.active_locks
        .insert("l".into(), now() + Duration::hours(35));
    let plan = plan(&i);
    let r = rec(&plan, "l:launch-fable");
    assert_eq!(r.scheduled_at, Some(now()), "{:?}: {}", r.action, r.reason);
}

const CODEX: SubscriptionProvider = SubscriptionProvider::Codex;

/// Codex usage on the two models in use, over the last week.
fn codex_usage(target: &str, usd_per_hour_each: f64) -> Vec<UsageRollup> {
    let mut u = flat_usage(target, "gpt-6.1-terra", usd_per_hour_each);
    u.extend(flat_usage(target, "gpt-6.3-astra", usd_per_hour_each));
    u
}

fn model_lock(hours: i64, plan_excluded: bool) -> ModelLock {
    ModelLock {
        until: now() + Duration::hours(hours),
        plan_excluded,
    }
}

/// A Full reset (it restarts the week) that lapses in 10 days, inside the
/// 14-day horizon.
fn lapsing_full_reset(id: &str, acct: &str) -> BankedGrant {
    let mut g = grant(id, acct, CODEX);
    g.label = "Full reset".into();
    g.restarts_week = true;
    g.expires_at = Some(now() + Duration::days(10));
    g
}

/// `codex-pro` has spent its week and is locked for 83h; `codex-free` has
/// its whole week left, but its plan includes neither model in use. Both
/// hold a lapsing Full reset; no paid API catches Codex spill. Demand fits
/// in one Pro account's week once it is back.
fn codex_pool_behind_a_plan_excluded_free_account() -> PlannerInput {
    let mut free = account("codex-free", CODEX);
    free.plan_tier = "free".into();
    let mut free_grant = lapsing_full_reset("free-reset", "codex-free");
    free_grant.label = "Full reset (Monthly)".into();
    let mut i = input(
        vec![account("codex-pro", CODEX), free],
        vec![
            quota("codex-pro", CODEX, (0.0, 3), (100.0, 83)),
            quota("codex-free", CODEX, (0.0, 3), (0.0, 100)),
        ],
        vec![lapsing_full_reset("pro-reset", "codex-pro"), free_grant],
        codex_usage("acct:codex-pro", 0.25),
    );
    i.api_fallback_by_provider.insert(CODEX, false);
    i.active_locks
        .insert("codex-pro".into(), now() + Duration::hours(83));
    i
}

fn with_free_model_locks(mut i: PlannerInput, locks: &[(&str, ModelLock)]) -> PlannerInput {
    i.active_model_locks.insert(
        "codex-free".into(),
        locks.iter().map(|(m, l)| (m.to_string(), *l)).collect(),
    );
    i
}

fn codex_capacity(i: &PlannerInput) -> (PoolCapacitySnapshot, ResetPlan) {
    let run = plan_run(i);
    let snap = compute_capacity(
        i,
        &run.calibration,
        &run.plan.runway,
        &i.active_locks,
        &std::collections::BTreeMap::new(),
    );
    (snap, run.plan)
}

#[test]
fn a_model_locked_free_account_does_not_mask_a_starved_codex_pool() {
    // Without the model locks the free account looks able to carry the
    // pool, which is what hid the outage.
    let open = codex_pool_behind_a_plan_excluded_free_account();
    let (world, _) = build_world(&open);
    let sim = world.simulate(&world.empty_schedule(), false);
    assert_eq!(sim.providers[&CODEX].dry.first(), Some(&false));

    let i = with_free_model_locks(
        open,
        &[
            ("gpt-6.1-terra", model_lock(1, true)),
            ("gpt-6.3-astra", model_lock(1, true)),
        ],
    );
    let (world, _) = build_world(&i);
    let free = world
        .accounts
        .iter()
        .find(|a| a.id == "codex-free")
        .unwrap();
    assert!(!free.active && free.plan_excluded, "{free:?}");
    let sim = world.simulate(&world.empty_schedule(), false);
    assert_eq!(sim.providers[&CODEX].dry.first(), Some(&true));

    let (snap, plan) = codex_capacity(&i);
    let p = snap.provider(CODEX).unwrap();
    assert_eq!(p.counts.ready, 0, "{p:?}");
    assert_eq!(p.usable_now_pct, 0.0, "{p:?}");
    assert_eq!(p.dry_at, Some(now()), "{p:?}");
    let fc = snap.account("codex-free").unwrap();
    assert_eq!(fc.state, AccountState::Locked, "{fc:?}");
    assert_eq!(fc.usable_now_pct, 0.0, "{fc:?}");
    // A plan that leaves the models out never unlocks on its own.
    assert_eq!(fc.unlock_at, None, "{fc:?}");

    // The free account's own grant is no rescue: it cannot serve the work.
    let r = rec(&plan, "free-reset");
    assert_eq!(r.action, RecommendationAction::Wait, "{}", r.reason);
    assert_eq!(r.trigger, RecommendationTrigger::None);
    assert!(
        r.reason.contains("plan does not include the models in use"),
        "{}",
        r.reason
    );
    for jargon in [
        "model_not_in_accessible_catalog",
        "LockKind",
        "PlannerInput",
    ] {
        assert!(!r.reason.contains(jargon), "{}", r.reason);
    }

    // The paid account's lapsing reset is spent now.
    let r = rec(&plan, "pro-reset");
    assert_eq!(r.action, RecommendationAction::SpendNow, "{}", r.reason);
    assert_eq!(r.trigger, RecommendationTrigger::ShortfallRescue);
    assert_eq!(r.scheduled_at, Some(now()));
}

#[test]
fn a_rarely_used_model_or_paid_api_use_never_hides_a_plan_excluded_free_account() {
    // The live shape: two models carry 98% of what the Codex accounts
    // served, a tail of rarely used (or unvalued) models the free account
    // was never asked for holds no lock there, and a same-family model runs
    // on a paid API. The free account still serves none of the work.
    let mut i = codex_pool_behind_a_plan_excluded_free_account();
    let week = |usd: f64| usd / 168.0;
    i.usage = flat_usage("acct:codex-pro", "gpt-6.1-terra", week(180.0));
    for (model, usd) in [
        ("gpt-6.3-astra", 194.0),
        ("gpt-6.2-sol", 3.0),
        ("gpt-6.2-astra", 0.06),
        ("gpt-6-luna", 0.0),
    ] {
        i.usage
            .extend(flat_usage("acct:codex-pro", model, week(usd)));
    }
    i.usage
        .extend(flat_usage("api:openrouter", "gpt-oss-120b", week(500.0)));
    let i = with_free_model_locks(
        i,
        &[
            ("gpt-6.1-terra", model_lock(1, true)),
            ("gpt-6.3-astra", model_lock(1, true)),
        ],
    );
    let (world, _) = build_world(&i);
    let free = world
        .accounts
        .iter()
        .find(|a| a.id == "codex-free")
        .unwrap();
    assert!(!free.active && free.plan_excluded, "{free:?}");
    let sim = world.simulate(&world.empty_schedule(), false);
    assert_eq!(sim.providers[&CODEX].dry.first(), Some(&true));
    let (snap, plan) = codex_capacity(&i);
    let p = snap.provider(CODEX).unwrap();
    assert_eq!(p.counts.ready, 0, "{p:?}");
    assert_eq!(p.usable_now_pct, 0.0, "{p:?}");
    assert_eq!(p.dry_at, Some(now()), "{p:?}");
    let r = rec(&plan, "free-reset");
    assert_eq!(r.action, RecommendationAction::Wait, "{}", r.reason);
}

#[test]
fn temporary_model_locks_on_every_demanded_model_hold_the_account_until_the_first_ends() {
    let i = with_free_model_locks(
        codex_pool_behind_a_plan_excluded_free_account(),
        &[
            ("gpt-6.1-terra", model_lock(6, false)),
            ("gpt-6.3-astra", model_lock(9, false)),
        ],
    );
    let (world, _) = build_world(&i);
    let free = world
        .accounts
        .iter()
        .find(|a| a.id == "codex-free")
        .unwrap();
    assert!(free.active && !free.plan_excluded, "{free:?}");
    assert_eq!(free.lock_until, Some(now() + Duration::hours(6)));
    let (snap, _) = codex_capacity(&i);
    let fc = snap.account("codex-free").unwrap();
    assert_eq!(fc.state, AccountState::Locked, "{fc:?}");
    assert_eq!(fc.unlock_at, Some(now() + Duration::hours(6)), "{fc:?}");
    assert_eq!(snap.provider(CODEX).unwrap().counts.ready, 0);
}

#[test]
fn a_lock_on_one_of_the_models_in_use_keeps_the_account_serving() {
    // Locked on `gpt-6.3-astra` only: it still serves `gpt-6.1-terra`.
    let i = with_free_model_locks(
        codex_pool_behind_a_plan_excluded_free_account(),
        &[("gpt-6.3-astra", model_lock(1, true))],
    );
    let (world, _) = build_world(&i);
    let free = world
        .accounts
        .iter()
        .find(|a| a.id == "codex-free")
        .unwrap();
    assert!(free.active && !free.plan_excluded, "{free:?}");
    assert_eq!(free.lock_until, None);
    let sim = world.simulate(&world.empty_schedule(), false);
    assert_eq!(sim.providers[&CODEX].dry.first(), Some(&false));
    let (snap, _) = codex_capacity(&i);
    let fc = snap.account("codex-free").unwrap();
    assert_eq!(fc.state, AccountState::Ready, "{fc:?}");
    assert!(fc.usable_now_pct > 0.0, "{fc:?}");
    assert_eq!(snap.provider(CODEX).unwrap().counts.ready, 1);

    // Without usage nothing is demanded, so even a lock on every model
    // listed takes nothing out.
    let mut idle = with_free_model_locks(
        codex_pool_behind_a_plan_excluded_free_account(),
        &[
            ("gpt-6.1-terra", model_lock(1, true)),
            ("gpt-6.3-astra", model_lock(1, true)),
        ],
    );
    idle.usage.clear();
    let (world, _) = build_world(&idle);
    let free = world
        .accounts
        .iter()
        .find(|a| a.id == "codex-free")
        .unwrap();
    assert!(free.active && !free.plan_excluded, "{free:?}");
    let (snap, _) = codex_capacity(&idle);
    assert_eq!(
        snap.account("codex-free").unwrap().state,
        AccountState::Ready
    );
}

/// One Pro Codex account whose week comes back in `reset_h` hours, with
/// `week_used` % of it spent and a Full reset that lapses in 10 days, under
/// `usd_per_hour_each` of demand on each of the two models in use.
fn lapsing_reset_on_one_account(
    week_used: f64,
    reset_h: i64,
    usd_per_hour_each: f64,
    paid_fallback: bool,
) -> PlannerInput {
    let mut i = input(
        vec![account("codex-pro", CODEX)],
        vec![quota("codex-pro", CODEX, (0.0, 3), (week_used, reset_h))],
        vec![lapsing_full_reset("pro-reset", "codex-pro")],
        codex_usage("acct:codex-pro", usd_per_hour_each),
    );
    i.api_fallback_by_provider.insert(CODEX, paid_fallback);
    i
}

fn assert_rescued_now(i: &PlannerInput) {
    let (world, _) = build_world(i);
    let baseline = world.simulate(&world.empty_schedule(), false);
    assert_eq!(baseline.providers[&CODEX].dry.first(), Some(&true));
    let plan = plan(i);
    let r = rec(&plan, "pro-reset");
    assert_eq!(r.action, RecommendationAction::SpendNow, "{}", r.reason);
    assert_eq!(r.trigger, RecommendationTrigger::ShortfallRescue);
    assert_eq!(r.scheduled_at, Some(now()));
}

#[test]
fn a_lapsing_full_reset_on_a_spent_week_rescues_a_starved_pool_now() {
    // The week is spent and comes back in 83h; the work spills onto paid
    // API well over the tolerated daily spend. Holding the reset for a
    // later drained week ranks higher on the discounted search (about 8
    // days out), but the pool is starved now: it is spent now.
    assert_rescued_now(&lapsing_reset_on_one_account(100.0, 83, 0.5, true));

    // Locked for 120h with a stale reading that still shows room: the lock
    // alone makes it a live rescue, not a wait for a later drained week.
    let mut locked = lapsing_reset_on_one_account(40.0, 120, 0.5, true);
    locked
        .active_locks
        .insert("codex-pro".into(), now() + Duration::hours(120));
    assert_rescued_now(&locked);

    // Without a paid fallback the same spent week is rescued now too.
    assert_rescued_now(&lapsing_reset_on_one_account(100.0, 83, 0.25, false));
}

// Sustained overload: demand the account cannot carry for a whole week. A
// week restart now only moves the account's refills earlier (the 14-day
// horizon holds two refills either way), so its undiscounted value sees no
// gain; the discounted search counts the work served now, while charging
// the whole forfeited refill now, so restarts close to the natural reset
// stay wasteful.

/// A Codex account on `tier` that has spent its week, which comes back in
/// `reset_h` hours, holding a Full reset (lapsing in 10 days when
/// `expiring`, else never), under `demand_usd_per_hour` of total demand.
fn spent_codex_week(
    tier: &str,
    reset_h: i64,
    demand_usd_per_hour: f64,
    expiring: bool,
    paid_fallback: bool,
) -> PlannerInput {
    let mut acct = account("codex-pro", CODEX);
    acct.plan_tier = tier.into();
    let mut g = lapsing_full_reset("pro-reset", "codex-pro");
    if !expiring {
        g.expires_at = None;
    }
    let mut i = input(
        vec![acct],
        vec![quota("codex-pro", CODEX, (0.0, 3), (100.0, reset_h))],
        vec![g],
        codex_usage("acct:codex-pro", demand_usd_per_hour / 2.0),
    );
    i.api_fallback_by_provider.insert(CODEX, paid_fallback);
    i
}

const PROLITE_WEEK_USD: f64 = 281.66;

/// Earlier readings that measure the `prolite` tier at
/// [`PROLITE_WEEK_USD`] a week (and a tenth of that per 5h window, the
/// same ratio as the nominal Pro tier).
fn calibrated_prolite(mut i: PlannerInput) -> PlannerInput {
    let reading = |kind: WindowKind, full: f64, used: f64, hours_ago: i64| CalibrationSample {
        account_id: "codex-pro".into(),
        tier_key: "codex:prolite".into(),
        kind,
        scope: None,
        spent_usd: full * used,
        utilization_frac: used,
        observed_at: now() - Duration::hours(hours_ago),
        window_opened: None,
    };
    i.calibration_samples = vec![
        reading(WindowKind::SevenDay, PROLITE_WEEK_USD, 0.5, 200),
        reading(WindowKind::SevenDay, PROLITE_WEEK_USD, 0.8, 180),
        reading(WindowKind::FiveHour, PROLITE_WEEK_USD / 10.0, 0.5, 30),
        reading(WindowKind::FiveHour, PROLITE_WEEK_USD / 10.0, 0.8, 20),
    ];
    i
}

/// `id` restarts the week now as a live rescue, explained truthfully, and
/// its reported value stays the undiscounted one.
fn assert_live_restart(i: &PlannerInput, id: &str, case: &str) -> GrantRecommendation {
    let (world, _) = build_world(i);
    let baseline = world.simulate(&world.empty_schedule(), false);
    assert_eq!(
        baseline.providers[&CODEX].dry.first(),
        Some(&true),
        "{case}"
    );
    let plan = plan(i);
    let r = rec(&plan, id).clone();
    assert_eq!(
        r.action,
        RecommendationAction::SpendNow,
        "{case}: {}",
        r.reason
    );
    assert_eq!(
        r.trigger,
        RecommendationTrigger::ShortfallRescue,
        "{case}: {}",
        r.reason
    );
    assert_eq!(r.scheduled_at, Some(now()), "{case}");
    assert!(r.forfeited_refill_usd > 0.0, "{case}: {r:?}");
    assert!(
        r.reason.starts_with("Used now: Codex ran out") && r.reason.contains("natural refill"),
        "{case}: {}",
        r.reason
    );
    for wrong in [
        "harvests",
        "waiting is worth more",
        "Expires",
        "instead of letting it lapse",
        "runway",
    ] {
        assert!(!r.reason.contains(wrong), "{case}: {}", r.reason);
    }
    if !world.has_api_fallback(CODEX) {
        assert!(!r.reason.contains("paid API"), "{case}: {}", r.reason);
    }
    r
}

/// The single grant `pro-reset` is not spent now.
fn assert_not_spent_now(i: &PlannerInput, case: &str) {
    let plan = plan(i);
    let r = rec(&plan, "pro-reset");
    assert_ne!(
        r.action,
        RecommendationAction::SpendNow,
        "{case}: {}",
        r.reason
    );
    assert_ne!(
        r.action,
        RecommendationAction::Harvest,
        "{case}: {}",
        r.reason
    );
    assert_ne!(r.scheduled_at, Some(now()), "{case}: {}", r.reason);
}

#[test]
fn sustained_overload_restarts_a_spent_pro_week_now() {
    for demand in [1.5, 2.7, 4.0, 9.0] {
        let case = format!("pro, ${demand}/h");
        let i = spent_codex_week("pro", 83, demand, true, false);
        // Restarting now serves no more work over the horizon and gives up
        // most of the natural refill: undiscounted it barely breaks even.
        let now_value = evaluate_schedule(&i, &[("pro-reset", 0)]);
        let idle_value = evaluate_schedule(&i, &[]);
        assert!(
            now_value.net_value_usd - idle_value.net_value_usd < 0.5,
            "{case}: {now_value:?} vs {idle_value:?}"
        );
        let r = assert_live_restart(&i, "pro-reset", &case);
        let refill = 120.0 * (1.0 - 83.0 / 168.0);
        assert!(
            (r.forfeited_refill_usd - refill).abs() < 1e-6,
            "{case}: {r:?}"
        );
        // The reported value is the undiscounted difference, never the
        // discounted search score.
        assert!(
            (r.net_value_usd - (now_value.net_value_usd - idle_value.net_value_usd)).abs() < 1e-6,
            "{case}: {r:?}"
        );
    }
}

#[test]
fn sustained_overload_restarts_a_calibrated_prolite_week_now() {
    for demand in [4.0, 9.0] {
        let case = format!("prolite, ${demand}/h");
        let i = calibrated_prolite(spent_codex_week("prolite", 83, demand, true, false));
        let plan = plan(&i);
        let week = weekly(&plan, "codex:prolite");
        assert_eq!(week.source, CalibrationSource::Measured, "{case}: {week:?}");
        assert!(
            (week.usd_per_window - PROLITE_WEEK_USD).abs() < 1e-6,
            "{case}: {week:?}"
        );
        let r = assert_live_restart(&i, "pro-reset", &case);
        let refill = PROLITE_WEEK_USD * (1.0 - 83.0 / 168.0);
        assert!(
            (r.forfeited_refill_usd - refill).abs() < 1e-6,
            "{case}: {r:?}"
        );
    }
}

#[test]
fn sustained_overload_behind_a_plan_excluded_free_account_restarts_the_pro_week_now() {
    let mut i = codex_pool_behind_a_plan_excluded_free_account();
    i.usage = codex_usage("acct:codex-pro", 4.5);
    let i = with_free_model_locks(
        i,
        &[
            ("gpt-6.1-terra", model_lock(1, true)),
            ("gpt-6.3-astra", model_lock(1, true)),
        ],
    );
    let plan = plan(&i);
    let free = rec(&plan, "free-reset");
    assert_eq!(free.action, RecommendationAction::Wait, "{}", free.reason);
    assert!(
        free.reason.contains("plan does not include"),
        "{}",
        free.reason
    );
    assert_live_restart(&i, "pro-reset", "live shape, $9/h");
}

#[test]
fn sustained_overload_restarts_a_non_expiring_week_now() {
    for demand in [1.5, 4.0, 9.0] {
        let i = spent_codex_week("pro", 83, demand, false, false);
        assert_live_restart(&i, "pro-reset", &format!("non-expiring, ${demand}/h"));
    }
}

#[test]
fn a_week_restart_close_to_the_natural_reset_is_not_spent_now() {
    // Back on its own within the hour: never reset, the pool waits for it.
    for expiring in [true, false] {
        let i = spent_codex_week("pro", 1, 9.0, expiring, false);
        assert_not_spent_now(&i, &format!("expiring {expiring}, reset in 1h"));
    }
}

#[test]
fn sustained_overload_on_two_spent_weeks_restarts_only_one_now() {
    let mut i = input(
        vec![account("codex-pro-1", CODEX), account("codex-pro-2", CODEX)],
        vec![
            quota("codex-pro-1", CODEX, (0.0, 3), (100.0, 83)),
            quota("codex-pro-2", CODEX, (0.0, 3), (100.0, 83)),
        ],
        vec![
            lapsing_full_reset("reset-1", "codex-pro-1"),
            lapsing_full_reset("reset-2", "codex-pro-2"),
        ],
        codex_usage("acct:codex-pro-1", 4.5),
    );
    i.api_fallback_by_provider.insert(CODEX, false);
    let plan = plan(&i);
    let now_ids: Vec<&str> = ["reset-1", "reset-2"]
        .into_iter()
        .filter(|id| rec(&plan, id).scheduled_at == Some(now()))
        .collect();
    assert_eq!(
        now_ids.len(),
        1,
        "{now_ids:?}: {:?}",
        plan.recommendations
            .iter()
            .map(|r| (&r.grant_id, &r.action, &r.reason))
            .collect::<Vec<_>>()
    );
    assert_live_restart(&i, now_ids[0], "two spent weeks");
}

#[test]
fn which_of_two_restarts_is_spent_now_never_depends_on_grant_order() {
    // Two spent Pro weeks: one Full reset lapses in 10 days, the other never
    // does. Spending the lapsing one now loses nothing it would keep; the
    // other is worth more held. Grant order comes from storage, so both
    // orders must agree.
    let lapsing = lapsing_full_reset("reset-lapse", "codex-pro-1");
    let mut keeps = lapsing_full_reset("reset-keep", "codex-pro-2");
    keeps.expires_at = None;
    for grants in [
        vec![lapsing.clone(), keeps.clone()],
        vec![keeps.clone(), lapsing.clone()],
    ] {
        let order: Vec<String> = grants.iter().map(|g| g.id.clone()).collect();
        let case = format!("order {order:?}");
        let mut i = input(
            vec![account("codex-pro-1", CODEX), account("codex-pro-2", CODEX)],
            vec![
                quota("codex-pro-1", CODEX, (0.0, 3), (100.0, 83)),
                quota("codex-pro-2", CODEX, (0.0, 3), (100.0, 83)),
            ],
            grants,
            codex_usage("acct:codex-pro-1", 4.5),
        );
        i.api_fallback_by_provider.insert(CODEX, false);
        assert_live_restart(&i, "reset-lapse", &case);
        let plan = plan(&i);
        let r = rec(&plan, "reset-keep");
        assert_ne!(
            r.action,
            RecommendationAction::SpendNow,
            "{case}: {}",
            r.reason
        );
        assert_ne!(r.scheduled_at, Some(now()), "{case}: {}", r.reason);
    }
}

#[test]
fn a_lapsing_grant_is_not_spent_on_a_dip_that_refills_within_the_hour() {
    // A reset lapsing in 30 minutes while the 5h window is full for one
    // more hour: the account is back on its own within the hour, so the
    // pool waits for it and the grant lapses unused.
    let mut g = grant("g", "a", CC);
    g.expires_at = Some(now() + Duration::minutes(30));
    let i = input(
        vec![account("a", CC)],
        vec![quota("a", CC, (100.0, 1), (60.0, 120))],
        vec![g],
        flat_usage("acct:a", "claude-opus-5-5", 0.2),
    );
    let plan = plan(&i);
    let r = rec(&plan, "g");
    assert_eq!(r.action, RecommendationAction::Wait, "{}", r.reason);
    assert!(
        r.reason.starts_with("Not used: `a` refills on its own"),
        "{}",
        r.reason
    );
}
