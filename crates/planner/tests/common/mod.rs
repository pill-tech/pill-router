//! Checks shared by the planner's test files.

use std::collections::BTreeSet;

use pill_router_core::grants::EffectiveConsume;
use pill_router_planner::jit::{pick, pool_lanes, pool_state};
use pill_router_planner::simulator::{World, apply_redemption};
use pill_router_planner::*;

/// The plan of `input`, with what it sends right now checked.
pub fn plan(input: &PlannerInput) -> ResetPlan {
    let run = plan_run(input);
    assert_due_as_sent(input, &run);
    run.plan
}

/// What `run`, the plan of `input`, sends right now: what the policy says
/// ([`due_by_the_rules`]), and exactly the automatic resets its
/// recommendations call "used now".
fn assert_due_as_sent(input: &PlannerInput, run: &PlanRun) {
    let due = &run.plan.due_now;
    assert_eq!(*due, due_by_the_rules(input, &run.world));
    let spends_now: BTreeSet<&str> = run
        .plan
        .recommendations
        .iter()
        .filter(|r| r.effective_mode == EffectiveConsume::Auto)
        .filter(|r| r.action == RecommendationAction::SpendNow)
        .map(|r| r.grant_id.as_str())
        .collect();
    let sent: BTreeSet<&str> = due.iter().map(|d| d.grant_id.as_str()).collect();
    assert_eq!(sent, spends_now, "due (left) and shown as used now (right)");
}

/// Pool by pool, the best reset for each that is out (or within the lead time)
/// and not held, by the accounts as they are plus only the ones before it.
/// Nothing for a pool whose best one is only suggested.
fn due_by_the_rules(input: &PlannerInput, world: &World) -> Vec<DuePick> {
    let policy = JitPolicy::with_refused(world, &input.policy, &input.refused_grants);
    let mut accounts = world.accounts.clone();
    let mut used = vec![None; world.grants.len()];
    let mut due = Vec::new();
    for (key, stream) in &world.demand.streams {
        let lanes = pool_lanes(&accounts, key);
        let waits_for = |id: &str| {
            let on = input.accounts.iter().any(|a| a.id == id && a.enabled);
            on && lanes.iter().any(|&(i, _)| accounts[i].id == id)
        };
        let held = input.redeem_cooldowns.contains_key(&key.provider)
            || input.awaiting_recheck.keys().any(|id| waits_for(id));
        let pool = pool_state(world, &accounts, &lanes, key, input.now);
        let asked_for = stream.base_usd_per_hour > 0.0;
        if held || !asked_for || !pool.out_within(policy.lead_minutes) {
            continue;
        }
        let (now, out) = (input.now, pool.out());
        let best = pick(world, &policy, &accounts, key, 0, now, &used, out);
        let Some(best) = best.filter(|c| c.auto) else {
            continue;
        };
        let g = &world.grants[best.grant_index];
        let account = &mut accounts[g.account_index];
        assert!(apply_redemption(account, &g.grant, now, true).applied);
        used[best.grant_index] = Some(0);
        due.push(DuePick {
            pool: pool_id(key),
            grant_id: g.grant.id.clone(),
            account_id: account.id.clone(),
        });
    }
    due
}

/// A pool as [`DuePick::pool`] names it.
fn pool_id(key: &StreamKey) -> String {
    let provider = key.provider.as_str();
    match &key.scope {
        None => provider.to_string(),
        Some(s) => format!("{provider}:{s}"),
    }
}
