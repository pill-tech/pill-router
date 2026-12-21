//! The read paths' shared planner pass: one pass however many callers ask
//! at once, a fresh one after every operator write, what-if forecasts and
//! dry runs outside it, and calibration history still recorded.

mod common;

use chrono::{Duration, Utc};
use serde_json::{Value, json};

use common::*;
use pill_router_core::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{LockKind, account_model_key};
use pill_router_core::usage::UsageRecord;

fn computes(h: &Harness) -> u64 {
    h.services.control.plan_cache.computes()
}

/// A half-used week and 5h window on `cc-1`, steady demand over the last
/// two days and a banked reset.
fn seed(h: &Harness) {
    let now = Utc::now();
    let mut q = AccountQuota::new("cc-1", SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        50.0,
        Some(now + Duration::hours(2)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        50.0,
        Some(now + Duration::hours(100)),
    ));
    h.services.pool.quotas().upsert(q);
    for hours_ago in 0..48 {
        h.services
            .control
            .ledger
            .record(&UsageRecord {
                ts: now - Duration::hours(hours_ago),
                model: "claude-opus-5-5".into(),
                target: "acct:cc-1".into(),
                requests: 1,
                api_equiv_usd: 50.0,
                ..Default::default()
            })
            .unwrap();
    }
    let grant: pill_router_core::grants::BankedGrant = serde_json::from_value(json!({
        "id": "g-1", "account_id": "cc-1", "provider": "claude_code", "label": "Weekly reset",
        "scope": {"type": "all_models"}, "clears": ["five_hour", "seven_day"]
    }))
    .unwrap();
    h.services.db.save_grants("cc-1", &[grant]).unwrap();
}

async fn tool(h: &Harness, name: &str, args: Value) -> Value {
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": name, "arguments": args}),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{name}: {}", r.text);
    r.body["result"].clone()
}

async fn overview(h: &Harness) -> Value {
    let r = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    r.body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_overviews_share_one_planner_pass() {
    let h = harness().await;
    seed(&h);
    let before = computes(&h);
    let replies =
        futures::future::join_all((0..8).map(|_| send(&h.app, get("/api/overview", &[])))).await;
    assert_eq!(computes(&h) - before, 1, "eight callers, one pass");
    for r in &replies {
        assert_eq!(r.status, 200, "{}", r.text);
        assert_eq!(
            r.body["summary"]["planner_summary"],
            replies[0].body["summary"]["planner_summary"]
        );
        assert_eq!(
            r.body["summary"]["runway"],
            replies[0].body["summary"]["runway"]
        );
    }
    // Warm: `/api/quotas` and MCP `quotas_summary` read the same pass.
    let r = send(&h.app, get("/api/quotas", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let v = tool(&h, "quotas_summary", json!({})).await;
    assert_eq!(v["isError"], false, "{v}");
    overview(&h).await;
    assert_eq!(computes(&h) - before, 1);
    // `resets_plan` plans from the input without estimates: its own pass,
    // shared the same way.
    let replies =
        futures::future::join_all((0..4).map(|_| send(&h.app, get("/api/resets", &[])))).await;
    for r in &replies {
        assert_eq!(r.status, 200, "{}", r.text);
    }
    assert_eq!(computes(&h) - before, 2);
}

#[tokio::test]
async fn every_operator_write_starts_a_fresh_pass() {
    let h = harness().await;
    seed(&h);
    overview(&h).await;
    let mut last = computes(&h);
    let fresh = |h: &Harness, last: &mut u64, what: &str| {
        let now = computes(h);
        assert_eq!(now - *last, 1, "{what}: one fresh pass");
        *last = now;
    };

    // Cached: nothing changed.
    overview(&h).await;
    assert_eq!(computes(&h), last, "no write, no new pass");

    // Account toggles (enable, routing priority, label).
    let r = tool(
        &h,
        "account_toggle",
        json!({"account_id": "cc-1", "enabled": false}),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    overview(&h).await;
    fresh(&h, &mut last, "account disabled");
    tool(
        &h,
        "account_toggle",
        json!({"account_id": "cc-1", "enabled": true}),
    )
    .await;
    overview(&h).await;
    fresh(&h, &mut last, "account enabled");
    let r = tool(
        &h,
        "account_toggle",
        json!({"account_id": "cc-1", "routing_priority": "rest"}),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    overview(&h).await;
    fresh(&h, &mut last, "routing priority");

    // Reset policy.
    let r = tool(
        &h,
        "reset_policy_set",
        json!({"auto_consume_enabled": false}),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    overview(&h).await;
    fresh(&h, &mut last, "reset policy");

    // A real spend (tried: the test upstream refuses it) and a dry run,
    // which changes nothing.
    send(
        &h.app,
        json_req("POST", "/api/resets/g-1/spend", json!({}), &[]),
    )
    .await;
    overview(&h).await;
    fresh(&h, &mut last, "reset spend");
    let r = send(
        &h.app,
        json_req("POST", "/api/resets/g-1/spend?dry_run=1", json!({}), &[]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    overview(&h).await;
    assert_eq!(computes(&h), last, "a dry run is no write");

    // Clearing a hard model lock.
    let now = h.services.pool.now();
    h.services.pool.locks().observe_rejection(
        &account_model_key("cc-1", "model-x"),
        LockKind::Hard,
        now,
        now + Duration::hours(24),
        "test",
    );
    let r = tool(
        &h,
        "account_model_lock_clear",
        json!({"account_id": "cc-1", "model": "model-x"}),
    )
    .await;
    assert_eq!(r["structuredContent"]["cleared"], true, "{r}");
    overview(&h).await;
    fresh(&h, &mut last, "model lock cleared");

    // A config reload.
    h.services.config.reload().unwrap();
    overview(&h).await;
    fresh(&h, &mut last, "config reload");

    // Removing an account.
    let r = tool(&h, "account_remove", json!({"account_id": "ag-1"})).await;
    assert_eq!(r["isError"], false, "{r}");
    overview(&h).await;
    fresh(&h, &mut last, "account removed");

    // Direct invalidation (grant refreshes and other writers).
    h.services.control.plan_cache.invalidate();
    overview(&h).await;
    fresh(&h, &mut last, "invalidate");
}

#[tokio::test]
async fn what_if_forecasts_bypass_the_shared_pass() {
    let h = harness().await;
    seed(&h);
    let base = computes(&h);
    for q in [
        "/api/forecast?days=7&demand_multiplier=1.5",
        "/api/forecast?days=7&offline_accounts=cc-1",
        "/api/forecast?days=7&preview_grant_id=g-1",
    ] {
        let r = send(&h.app, get(q, &[])).await;
        assert_eq!(r.status, 200, "{q}: {}", r.text);
        assert!(r.body["what_if"].is_object(), "{q}: {}", r.text);
    }
    assert_eq!(computes(&h), base, "what-if never touches the shared pass");

    // The live forecast is shared per horizon, and a what-if on the same
    // horizon still runs its own pass.
    let live = send(&h.app, get("/api/forecast?days=7", &[])).await;
    assert_eq!(live.status, 200, "{}", live.text);
    assert!(live.body["what_if"].is_null(), "{}", live.text);
    let again = send(
        &h.app,
        get("/api/forecast?days=7&provider=claude_code", &[]),
    )
    .await;
    assert_eq!(again.status, 200, "{}", again.text);
    assert_eq!(computes(&h) - base, 1, "provider narrows a shared pass");
    send(&h.app, get("/api/forecast?days=3", &[])).await;
    send(&h.app, get("/api/forecast?horizon_hours=36", &[])).await;
    assert_eq!(computes(&h) - base, 3, "one pass per horizon");
    let r = send(&h.app, get("/api/forecast?days=7&demand_multiplier=2", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(computes(&h) - base, 3);
}

#[tokio::test]
async fn calibration_history_still_records_through_the_shared_pass() {
    let h = harness().await;
    seed(&h);
    let calibration = &h.services.control.calibration;
    assert!(calibration.samples().is_empty());
    overview(&h).await;
    let recorded = calibration.samples();
    assert!(
        recorded.iter().any(|s| s.account_id == "cc-1"),
        "{recorded:?}"
    );
    // The same reading is not recorded twice by a later pass.
    h.services.control.plan_cache.invalidate();
    overview(&h).await;
    assert_eq!(calibration.samples().len(), recorded.len());
}

#[tokio::test]
async fn capacity_reads_live_quota_over_the_shared_pass() {
    let h = harness().await;
    seed(&h);
    let set_five = |used: f64| {
        let now = Utc::now();
        let mut q = AccountQuota::new("cc-1", SubscriptionProvider::ClaudeCode, now);
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            used,
            Some(now + Duration::hours(2)),
        ));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            50.0,
            Some(now + Duration::hours(100)),
        ));
        h.services.pool.quotas().upsert(q);
    };
    let usable = |v: &Value| {
        v["capacity"]["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["provider"] == "claude_code")
            .unwrap()["usable_now_pct"]
            .clone()
    };
    set_five(100.0);
    assert_eq!(usable(&overview(&h).await), json!(0.0));
    let passes = computes(&h);
    // A fresh reading: the 5h window refilled.
    set_five(0.0);
    assert_eq!(usable(&overview(&h).await), json!(50.0));
    assert_eq!(computes(&h), passes, "the pass is reused");
}
