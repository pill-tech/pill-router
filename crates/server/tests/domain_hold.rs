//! A Workspace domain held out by account health: capacity and the forecast
//! count none of its seats, and the banked resets of the other providers are
//! planned exactly as without it. Through the real poll path, health monitor
//! and planner input.

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

use pill_router::app::{Services, bootstrap};
use pill_router_acp::PollResult;
use pill_router_acp::account_identity::META_WORKSPACE_DOMAIN;
use pill_router_acp::pollers::apply_poll_result_at;
use pill_router_core::grants::BankedGrant;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::usage::UsageRecord;
use pill_router_core::usage_study::{LedgerKind, NewLedgerEntry, ReportedUsage, SOURCE_GRANT};
use pill_router_core::{ConfigStore, ManualClock, MasterKey, SecretString, SubscriptionProvider};
use pill_router_planner::{
    Calibration, ForecastOptions, LaneState, PlannerInput, build_detailed_forecast,
    compute_capacity, plan_run,
};

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
const SEATS: [&str; 5] = ["ws-1", "ws-2", "ws-3", "ws-4", "ws-5"];
/// Out of their week, each with a banked reset.
const OUT: [(&str, SubscriptionProvider); 4] = [
    ("cc-1", SubscriptionProvider::ClaudeCode),
    ("cc-2", SubscriptionProvider::ClaudeCode),
    ("cx-1", SubscriptionProvider::Codex),
    ("cx-2", SubscriptionProvider::Codex),
];

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-16T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn start(dir: &std::path::Path, clock: Arc<ManualClock>) -> Services {
    let mut text = format!(
        "[server]\ndata_dir = {:?}\n",
        dir.join("data").display().to_string()
    );
    for (model, provider) in [
        ("claude-opus-5-5", "claude_code"),
        ("gpt-6.1-terra", "codex"),
        ("gemini-4-neon", "antigravity"),
    ] {
        text.push_str(&format!(
            "\n[[models]]\nmodel = \"{model}\"\n[[models.tiers]]\n\
             target = {{ kind = \"subscription_pool\", provider = \"{provider}\" }}\n"
        ));
    }
    let seats = SEATS.map(|id| (id, AG, "ws-gemini-teams-premium-tier"));
    let out = OUT.map(|(id, p)| (id, p, "pro"));
    let all = seats
        .into_iter()
        .chain(out)
        .chain([("ag-ultra", AG, "g1-ultra-tier")]);
    for (id, provider, plan) in all.clone() {
        text.push_str(&format!(
            "\n[[accounts]]\nid = \"{id}\"\nprovider = \"{}\"\nplan_tier = \"{plan}\"\n",
            provider.as_str()
        ));
    }
    let path = dir.join("router.toml");
    std::fs::write(&path, text).unwrap();
    let store = ConfigStore::load(&path).unwrap();
    let s = bootstrap(store, clock, Some(MasterKey::from_bytes([7; 32]))).unwrap();
    for (id, provider, _) in all {
        s.db.upsert_account(id, provider, id, "active").unwrap();
        s.db.set_account_credential(&s.vault, id, &SecretString::new("cred"), None)
            .unwrap();
    }
    s
}

/// A poll of the Antigravity account `id` at `t`: 5 h window empty, 30% of
/// the week used.
fn poll(s: &Services, clock: &ManualClock, id: &str, t: DateTime<Utc>) {
    clock.set(t);
    let window = |kind, used, hours| {
        let reset = Some(now() + Duration::hours(hours));
        QuotaBucket::new(BucketKey::scoped(kind, "gemini"), used, reset)
    };
    let r = PollResult {
        buckets: vec![
            window(BucketKind::FamilyFiveHour, 0.0, 5),
            window(BucketKind::FamilySevenDay, 30.0, 90),
        ],
        ..Default::default()
    };
    let cfg = s.config.current();
    apply_poll_result_at(&s.pool, &s.db, cfg.account(id).unwrap(), &r, Some(t)).unwrap();
}

fn report(s: &Services, id: &str, t: DateTime<Utc>, outcome: &str) {
    let mut e = NewLedgerEntry::new(t, LedgerKind::Feedback, SOURCE_GRANT, id);
    e.model = Some("gemini-4-neon".into());
    e.outcome = Some(outcome.into());
    e.usage = (outcome == "usage").then(|| ReportedUsage {
        output: Some(100),
        ..Default::default()
    });
    s.db.insert_ledger_entry(&e).unwrap();
}

/// Claude Code and Codex pools that ran out with resets banked, and steady
/// demand on every provider.
fn seed_demand_and_resets(s: &Services) {
    for (i, (id, provider)) in OUT.into_iter().enumerate() {
        let mut q = AccountQuota::new(id, provider, now());
        for (kind, used, hours) in [
            (BucketKind::FiveHour, 0.0, 3),
            (BucketKind::SevenDay, 100.0, 40 + 20 * i as i64),
        ] {
            let reset = Some(now() + Duration::hours(hours));
            q.upsert_bucket(QuotaBucket::new(BucketKey::new(kind), used, reset));
        }
        s.pool.quotas().upsert(q);
        let grant: BankedGrant = serde_json::from_value(json!({
            "id": format!("{id}:full"), "account_id": id, "provider": provider,
            "label": "One full limit reset", "scope": {"type": "all_models"},
            "clears": ["five_hour", "seven_day"],
        }))
        .unwrap();
        s.db.save_grants(id, &[grant]).unwrap();
    }
    for h in 1..=167 {
        for model in ["claude-opus-5-5", "gpt-6.1-terra", "gemini-4-neon"] {
            s.db.record_usage(&UsageRecord {
                ts: now() - Duration::hours(h),
                model: model.into(),
                target: "acct:elsewhere".into(),
                requests: 1,
                api_equiv_usd: 3.0,
                ..Default::default()
            })
            .unwrap();
        }
    }
}

/// What the planner would do about the resets of Claude Code and Codex: every
/// decision, and what is due now. What a reset is said to be worth
/// (`hours_gained`, `net_value_usd`) is left out: the planner counts an hour
/// as lost when any provider is out, so that figure follows Antigravity's
/// capacity too. No decision reads it.
fn resets(input: &PlannerInput) -> (Vec<Value>, Vec<String>) {
    let plan = plan_run(input).plan;
    let ours = plan
        .recommendations
        .iter()
        .filter(|r| OUT.iter().any(|(id, _)| *id == r.account_id))
        .map(|r| {
            let mut v = serde_json::to_value(r).unwrap();
            for worth in ["hours_gained", "net_value_usd"] {
                assert!(v.as_object_mut().unwrap().remove(worth).is_some());
            }
            v
        })
        .collect();
    let due = plan.due_now.iter().map(|d| d.grant_id.clone()).collect();
    (ours, due)
}

#[tokio::test]
async fn a_held_domain_is_no_capacity_and_moves_no_reset() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(now() - Duration::hours(3)));
    let s = start(dir.path(), clock.clone());
    for id in SEATS {
        s.db.set_account_meta(id, META_WORKSPACE_DOMAIN, "example.com")
            .unwrap();
    }
    seed_demand_and_resets(&s);
    let health = &s.control.health;
    health.evaluate(now() - Duration::hours(3)).unwrap();
    for (i, id) in SEATS.into_iter().enumerate() {
        let t = now() - Duration::minutes(90 - 15 * i as i64);
        poll(&s, &clock, id, t - Duration::minutes(1));
        if i < 3 {
            report(&s, id, t, "quota_exhausted");
        }
        poll(&s, &clock, id, t + Duration::minutes(2));
    }
    poll(&s, &clock, "ag-ultra", now() - Duration::minutes(20));
    report(&s, "ag-ultra", now() - Duration::minutes(20), "usage");
    clock.set(now());

    let capacity = |i: &PlannerInput| {
        compute_capacity(
            i,
            &Calibration::default(),
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
    };
    let before = s.control.planner_input(None).unwrap();
    let free = capacity(&before);
    assert_eq!(free.provider(AG).unwrap().counts.excluded, 0);
    assert!(
        SEATS
            .iter()
            .all(|id| free.account(id).unwrap().usable_now_pct > 0.0)
    );

    health.evaluate(now()).unwrap();
    let after = s.control.planner_input(None).unwrap();
    let held = capacity(&after);
    let pool = held.provider(AG).unwrap();
    assert_eq!((pool.counts.excluded, pool.counts.locked), (5, 0));
    assert_eq!(pool.counts.ready, 1);
    for id in SEATS {
        let a = held.account(id).unwrap();
        assert!(a.excluded, "{id}");
        assert_eq!(a.usable_now_pct, 0.0, "{id}");
    }

    // Nothing from them in any hour, not only until the next test.
    let f = build_detailed_forecast(&after, &[], &ForecastOptions::default());
    assert!(f.horizon_hours >= 14 * 24);
    let theirs = |id: &str| SEATS.contains(&id);
    let lanes: Vec<_> = f
        .swimlanes
        .iter()
        .filter(|l| theirs(&l.account_id))
        .collect();
    for seg in lanes.iter().flat_map(|l| &l.segments) {
        assert_ne!(seg.state, LaneState::Ready, "{seg:?}");
        assert_eq!((seg.start_usable_pct, seg.end_usable_pct), (0.0, 0.0));
    }
    assert!(f.unlocks.iter().all(|u| !theirs(&u.account_id)));
    assert!(f.waste_risks.iter().all(|w| !theirs(&w.account_id)));
    assert!(f.series[&AG].iter().all(|p| p.ready_count_without <= 1));

    let (plan, due) = resets(&before);
    assert_eq!((due.len(), plan.len()), (2, 4), "{due:?}");
    assert_eq!(resets(&after), (plan, due));
}
