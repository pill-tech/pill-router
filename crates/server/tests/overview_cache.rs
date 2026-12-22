//! The read paths' shared planner pass: one pass however many callers ask
//! at once, a fresh one after every operator write, grant change and spend,
//! what-if forecasts and dry runs outside it, crafted horizons sharing one
//! pass, and calibration history still recorded.

mod common;

use chrono::{Duration, Utc};
use serde_json::{Value, json};

use common::*;
use pill_router_core::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{LockKind, account_model_key};
use pill_router_core::usage::UsageRecord;
use pill_router_mcp::control::PLAN_CACHE_MAX_SLOTS;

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

    // An operator health check of one account and of all of them (the
    // polls fail here: whatever they read, the check plans afresh), and one
    // that runs the planner hook (auto-consume may spend).
    let r = send(
        &h.app,
        json_req("POST", "/api/accounts/cc-1/health", json!({}), &[]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    overview(&h).await;
    fresh(&h, &mut last, "health check, one account");
    let r = tool(&h, "account_health_check", json!({})).await;
    assert_eq!(r["isError"], false, "{r}");
    overview(&h).await;
    fresh(&h, &mut last, "health check, every account");
    let r = tool(&h, "account_health_check", json!({"run_planner": true})).await;
    assert_eq!(r["isError"], false, "{r}");
    overview(&h).await;
    fresh(&h, &mut last, "health check with the planner hook");
}

/// A sign-in that completes and a validation probe each plan afresh.
#[tokio::test]
async fn signin_and_probe_start_a_fresh_pass() {
    let h = harness().await;
    with_mock(&h).await;
    let bin = mock_bin();
    h.services
        .config
        .update(|c| {
            c.harness.binaries.insert(
                SubscriptionProvider::ClaudeCode,
                pill_router_core::config::HarnessBinary {
                    path: bin.clone(),
                    args: vec![],
                },
            );
            Ok(())
        })
        .unwrap();
    seed(&h);
    overview(&h).await;
    let last = computes(&h);
    overview(&h).await;
    assert_eq!(computes(&h), last, "cached");

    let r = send(
        &h.app,
        json_req(
            "POST",
            "/api/accounts/cc-1/probe",
            json!({"model": "claude-opus-5-5"}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    overview(&h).await;
    assert_eq!(computes(&h) - last, 1, "probe: one fresh pass");
    let last = computes(&h);

    let start = send(
        &h.app,
        json_req(
            "POST",
            "/api/accounts/signin/start",
            json!({"provider": "claude_code", "label": "Fresh"}),
            &[],
        ),
    )
    .await;
    assert_eq!(start.status, 200, "{}", start.text);
    overview(&h).await;
    assert_eq!(computes(&h), last, "a sign-in started writes nothing");
    let state = start.body["auth_url"]
        .as_str()
        .unwrap()
        .split(['?', '&'])
        .find_map(|kv| kv.strip_prefix("state="))
        .unwrap()
        .to_string();
    let done = send(
        &h.app,
        json_req(
            "POST",
            "/api/accounts/signin/complete",
            json!({"flow_id": start.body["flow_id"], "input": format!("code1#{state}")}),
            &[],
        ),
    )
    .await;
    assert_eq!(done.status, 200, "{}", done.text);
    overview(&h).await;
    assert_eq!(computes(&h) - last, 1, "sign-in complete: one fresh pass");
}

/// The background poller's grant saves and auto-consume's spends reach the
/// shared pass through the stored grants revision: a changed grant set or
/// a redemption that moved on plans afresh, the same set saved again does
/// not.
#[tokio::test]
async fn grant_saves_and_spends_start_a_fresh_pass() {
    let h = harness().await;
    // The plan the profile reports is the one configured: no config write.
    let tier = with_mock(&h).await;
    *tier.lock() = Some("default_claude_max_20x".into());
    seed(&h);
    overview(&h).await;
    let mut last = computes(&h);
    let revision = h.services.config.revision();

    // A poll pass as the background loop runs it (hook off here): the
    // mock reports no grants, so `g-1` is gone from storage.
    let polled = h.services.poller.poll_accounts(Some("cc-1"), false).await;
    assert_eq!(polled[0].status, "active", "{polled:?}");
    assert!(h.services.db.get_grant("g-1").unwrap().is_none());
    assert_eq!(h.services.config.revision(), revision, "no config write");
    overview(&h).await;
    assert_eq!(computes(&h) - last, 1, "grant set changed: one fresh pass");
    last = computes(&h);
    // The same (empty) set again: the pass stands.
    h.services.poller.poll_accounts(Some("cc-1"), false).await;
    overview(&h).await;
    assert_eq!(computes(&h), last, "same grants, same pass");

    // A grant the poll reads again, then an auto-consume spend of it (the
    // mock refuses it: tried is enough).
    let grant: pill_router_core::grants::BankedGrant = serde_json::from_value(json!({
        "id": "g-2", "account_id": "cc-1", "provider": "claude_code", "label": "Weekly reset",
        "scope": {"type": "all_models"}, "clears": ["five_hour", "seven_day"]
    }))
    .unwrap();
    h.services
        .db
        .save_grants("cc-1", std::slice::from_ref(&grant))
        .unwrap();
    overview(&h).await;
    assert_eq!(computes(&h) - last, 1, "grant added: one fresh pass");
    last = computes(&h);
    let account = h.services.config.current().account("cc-1").unwrap().clone();
    let _ = h
        .services
        .control
        .executor
        .redeem(&account, &grant, "auto")
        .await;
    assert!(
        !h.services.db.list_redemptions(5).unwrap().is_empty(),
        "the spend was tried"
    );
    overview(&h).await;
    assert_eq!(computes(&h) - last, 1, "spend: one fresh pass");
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

/// Horizons past the limits share the clamped pass (30 days and 720 hours
/// are one horizon, so one pass), and however many horizons callers ask
/// for, the cache keeps a bounded number of passes.
#[tokio::test]
async fn crafted_horizons_never_grow_the_cache() {
    let h = harness().await;
    seed(&h);
    let base = computes(&h);
    for days in [30, 31, 45, 1000, u32::MAX] {
        let r = send(&h.app, get(&format!("/api/forecast?days={days}"), &[])).await;
        assert_eq!(r.status, 200, "{days}: {}", r.text);
    }
    assert_eq!(computes(&h) - base, 1, "days past 30 plan the 30-day pass");
    for hours in [720, 721, 100_000] {
        let r = send(
            &h.app,
            get(&format!("/api/forecast?horizon_hours={hours}"), &[]),
        )
        .await;
        assert_eq!(r.status, 200, "{hours}: {}", r.text);
    }
    assert_eq!(
        computes(&h) - base,
        1,
        "hours past 720 plan the 720-hour pass, the 30-day one"
    );
    for days in 1..=20 {
        send(&h.app, get(&format!("/api/forecast?days={days}"), &[])).await;
        assert!(h.services.control.plan_cache.slots() <= PLAN_CACHE_MAX_SLOTS);
    }
    assert_eq!(h.services.control.plan_cache.slots(), PLAN_CACHE_MAX_SLOTS);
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

/// A forecast of the configured horizon reuses the overview's pass, and
/// any other horizon has one pass of its own, whichever of `days` and
/// `horizon_hours` names it. This proves the pass is shared; that the body
/// matches what a pass of its own would plan is proven in the planner
/// (`explicit_horizon_hours_plans_like_the_configured_horizon` in
/// `crates/planner/tests/fleet_perf.rs`).
#[tokio::test]
async fn the_configured_horizon_forecast_shares_the_overview_pass() {
    let h = harness().await;
    seed(&h);
    let days = h.services.control.config.current().planner.horizon_days;
    assert_ne!(days, 7, "the plain forecast's 7 days must differ");
    assert_ne!(days, 3);
    let hours = days as usize * 24;
    let base = computes(&h);
    // Cold: the forecast starts the pass the overview then reads.
    let first = send(
        &h.app,
        get(&format!("/api/forecast?horizon_hours={hours}"), &[]),
    )
    .await;
    assert_eq!(first.status, 200, "{}", first.text);
    assert!(first.body["what_if"].is_null(), "{}", first.text);
    assert_eq!(first.body["horizon_hours"], json!(hours), "{}", first.text);
    overview(&h).await;
    assert_eq!(computes(&h) - base, 1, "forecast and overview: one pass");
    for q in [
        format!("?days={days}"),
        format!("?days={days}&horizon_hours={hours}"),
        format!("?days=3&horizon_hours={hours}"),
    ] {
        let r = send(&h.app, get(&format!("/api/forecast{q}"), &[])).await;
        assert_eq!(r.status, 200, "{q}: {}", r.text);
        assert_eq!(r.text, first.text, "{q}: read from the same pass");
    }
    assert_eq!(computes(&h) - base, 1, "every spelling reads the same pass");
    // Any other horizon keeps its own pass, shared by its spellings: a
    // plain forecast is 7 days, and `days` is inert next to an explicit
    // horizon.
    let plain = send(&h.app, get("/api/forecast", &[])).await;
    assert_eq!(plain.status, 200, "{}", plain.text);
    assert_eq!(plain.body["horizon_hours"], json!(7 * 24), "{}", plain.text);
    assert_eq!(computes(&h) - base, 2, "the plain forecast: its own pass");
    for q in ["?days=3&horizon_hours=168", "?horizon_hours=168", "?days=7"] {
        let r = send(&h.app, get(&format!("/api/forecast{q}"), &[])).await;
        assert_eq!(r.status, 200, "{q}: {}", r.text);
        assert_eq!(r.text, plain.text, "{q}: read from the same pass");
    }
    assert_eq!(computes(&h) - base, 2, "every 168 h spelling: one pass");
    let other = send(
        &h.app,
        get(&format!("/api/forecast?horizon_hours={}", hours - 1), &[]),
    )
    .await;
    assert_eq!(other.status, 200, "{}", other.text);
    assert_eq!(
        other.body["horizon_hours"],
        json!(hours - 1),
        "{}",
        other.text
    );
    assert_eq!(computes(&h) - base, 3);
}

/// `days` past the limit: the cache key and the planner input clamp it to
/// the same planner-wide maximum.
#[tokio::test]
async fn cache_key_and_planner_input_clamp_days_alike() {
    use pill_router_mcp::control::PlanKey;
    use pill_router_planner::MAX_HORIZON_DAYS;
    let h = harness().await;
    let key = PlanKey {
        view: true,
        days: Some(45),
        horizon_hours: None,
    }
    .normalized();
    let input = h.services.control.planner_input(Some(45)).unwrap();
    assert_eq!(key.days, Some(input.config.horizon_days));
    assert_eq!(input.config.horizon_days, MAX_HORIZON_DAYS);
    assert_eq!(MAX_HORIZON_DAYS, 30);
}
