//! Checks shared by the planner's test files.

use std::collections::BTreeSet;

use pill_router_core::grants::EffectiveConsume;
use pill_router_planner::simulator::apply_redemption;
use pill_router_planner::*;

/// The plan of `input`, with what it sends right now checked.
pub fn plan(input: &PlannerInput) -> ResetPlan {
    let run = plan_run(input);
    assert_due_as_sent(input, &run);
    run.plan
}

/// What `run`, the plan of `input`, sends right now: at most one reset per
/// pool, exactly the automatic ones its recommendations call "used now", and
/// each worth it by the accounts as they are plus only the ones sent before it.
fn assert_due_as_sent(input: &PlannerInput, run: &PlanRun) {
    let due = &run.plan.due_now;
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
    let pools: BTreeSet<&str> = due.iter().map(|d| d.pool.as_str()).collect();
    assert_eq!((sent.len(), pools.len()), (due.len(), due.len()), "{due:?}");

    let world = &run.world;
    let policy = JitPolicy::with_refused(world, &input.policy, &input.refused_grants);
    let mut accounts = world.accounts.clone();
    let mut used = vec![None; world.grants.len()];
    for d in due {
        let mut keys = world.demand.streams.keys();
        let key = keys.find(|k| d.pool == pool_id(k)).unwrap();
        let mut slots = world.grants.iter();
        let gi = slots.position(|g| g.grant.id == d.grant_id).unwrap();
        let g = &world.grants[gi];
        let worth = jit::assess(world, &policy, &accounts, key, gi, 0, input.now, &used);
        assert!(worth.is_ok(), "{d:?} is {worth:?} in {due:?}");
        let account = &mut accounts[g.account_index];
        assert!(apply_redemption(account, &g.grant, input.now, true).applied);
        used[gi] = Some(0);
    }
}

/// A pool as [`DuePick::pool`] names it.
fn pool_id(key: &StreamKey) -> String {
    let provider = key.provider.as_str();
    match &key.scope {
        None => provider.to_string(),
        Some(s) => format!("{provider}:{s}"),
    }
}
