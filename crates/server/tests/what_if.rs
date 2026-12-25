//! Resting accounts in the dashboard, the what-if forecast and the reset
//! dry run, over the Admin API and MCP in parity.

mod common;

use chrono::{Duration, Utc};
use serde_json::{Value, json};

use common::*;
use pill_router_core::SubscriptionProvider;
use pill_router_core::events::ActivityQuery;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::RoutingPriority;
use pill_router_core::storage::RedemptionStatus;
use pill_router_core::usage::UsageRecord;

fn set_cc_quota(h: &Harness, used5: f64, used7: f64) {
    let now = Utc::now();
    let mut q = AccountQuota::new("cc-1", SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        used5,
        Some(now + Duration::hours(2)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        used7,
        Some(now + Duration::hours(100)),
    ));
    h.services.pool.quotas().upsert(q);
}

/// Two days of steady Claude demand on the subscription account.
fn seed_demand(h: &Harness) {
    let now = Utc::now();
    for hours_ago in 1..=48 {
        h.services
            .control
            .ledger
            .record(&UsageRecord {
                ts: now - Duration::hours(hours_ago),
                model: "claude-opus-5-5".into(),
                target: "acct:cc-1".into(),
                requests: 1,
                api_equiv_usd: 2.0,
                ..Default::default()
            })
            .unwrap();
    }
}

fn save_grant(h: &Harness) {
    let grant: pill_router_core::grants::BankedGrant = serde_json::from_value(json!({
        "id": "g-1", "account_id": "cc-1", "provider": "claude_code", "label": "Weekly reset",
        "scope": {"type": "all_models"}, "clears": ["five_hour", "seven_day"]
    }))
    .unwrap();
    h.services.db.save_grants("cc-1", &[grant]).unwrap();
}

/// A date alone keeps a reset closed, now and in every later hour of the plan:
/// the plan asks `usable_now` only for the first.
#[tokio::test]
async fn a_reset_closed_by_an_absurd_date_is_in_no_plan() {
    let h = harness().await;
    set_cc_quota(&h, 0.0, 100.0);
    seed_demand(&h);
    // How many resets are sent now, and the hours the plan uses one in.
    let plan = |reset: Value, account_cooldown: Value| {
        let mut entry = json!({"id": "g", "clears": ["five_hour", "seven_day"]});
        let fields = reset.as_object().unwrap().clone();
        entry.as_object_mut().unwrap().extend(fields);
        let v = json!({"cedar_ember": {"cooldown_until": account_cooldown, "grants": [entry]}});
        let grants = pill_router_acp::pollers::parse_anthropic_usage("cc-1", &v).grants;
        assert_eq!(grants.len(), 1, "{v}");
        h.services.db.save_grants("cc-1", &grants).unwrap();
        let input = h.services.control.planner_input(None).unwrap();
        assert_eq!(input.grants, grants, "{v}");
        let run = pill_router_planner::plan_run(&input);
        let hours: Vec<usize> = run.redemptions.iter().map(|r| r.hour).collect();
        (run.plan.due_now.len(), hours)
    };
    // Without such a date it goes now, or once the provider allows it.
    assert_eq!(plan(json!({}), json!(null)), (1, vec![0]));
    let (due, hours) = plan(json!({"usable_now": false}), json!(null));
    assert!(
        due == 0 && hours.first().is_some_and(|h| *h > 0),
        "{hours:?}"
    );

    let mut closed = Vec::new();
    for far in [
        json!("9999-12-31T23:59:59-00:01"),
        json!(1.8e15),
        json!(1e30),
    ] {
        closed.push((json!({"starts_at": far}), json!(null)));
        closed.push((json!({"cooldown_until": far}), json!(null)));
        closed.push((json!({}), far));
    }
    for past in ["0001-01-01T00:00:00Z", "1969-12-31T23:59:59Z"] {
        closed.push((json!({"expires_at": past}), json!(null)));
    }
    for (reset, account_cooldown) in closed {
        for usable_now in [json!(null), json!(false)] {
            let mut reset = reset.clone();
            reset["usable_now"] = usable_now;
            let planned = plan(reset.clone(), account_cooldown.clone());
            assert_eq!(planned, (0, vec![]), "{reset} {account_cooldown}");
        }
    }
}

async fn tool(h: &Harness, name: &str, args: Value) -> (bool, Value, String) {
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": name, "arguments": args}),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{name}: {}", r.text);
    let result = &r.body["result"];
    (
        result["isError"].as_bool().unwrap_or(false),
        result["structuredContent"].clone(),
        r.text.clone(),
    )
}

fn find<'a>(arr: &'a Value, field: &str, want: &str) -> &'a Value {
    arr.as_array()
        .unwrap_or_else(|| panic!("not an array: {arr}"))
        .iter()
        .find(|x| x[field] == want)
        .unwrap_or_else(|| panic!("no {field}={want} in {arr}"))
}

fn patch(id: &str, body: Value) -> axum::http::Request<axum::body::Body> {
    json_req("PATCH", &format!("/api/accounts/{id}"), body, &[])
}

fn post(uri: &str) -> axum::http::Request<axum::body::Body> {
    json_req("POST", uri, json!({}), &[])
}

#[tokio::test]
async fn a_resting_account_serves_nothing_in_the_overview_and_previews() {
    let h = harness().await;
    set_cc_quota(&h, 10.0, 30.0);
    let r = send(&h.app, patch("cc-1", json!({"routing_priority": "rest"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);

    let r = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let cap = &r.body["capacity"];
    let acct = find(&cap["accounts"], "account_id", "cc-1");
    assert_eq!(acct["routing_priority"], "rest");
    assert_eq!(acct["usable_now_pct"], 0.0);
    assert_eq!(acct["trapped_week_pct"], 70.0);
    assert_eq!(acct["binding"], "rest");
    let cc = find(&cap["providers"], "provider", "claude_code");
    assert_eq!(cc["counts"]["resting"], 1);
    assert_eq!(cc["counts"]["ready"], 0);
    assert_eq!(cc["usable_now_pct"], 0.0);
    // The model's pooled share counts it as nothing.
    let opus = find(&r.body["summary"]["models"], "model", "claude-opus-5-5");
    assert_eq!(opus["pooled_remaining_pct"], 0.0);
    assert_eq!(opus["ready_accounts"], 0);
    let n = find(&r.body["next_up"], "model", "claude-opus-5-5");
    assert_eq!(n["next"]["target"], "api:mock");
    let skip = find(&n["skipped"], "target", "acct:cc-1");
    assert_eq!(skip["reason"], "RESTING");
    assert_eq!(skip["plain_reason"], "Resting");

    // MCP reads the same.
    let (err, v, t) = tool(&h, "quotas_summary", json!({})).await;
    assert!(!err, "{t}");
    let opus = find(&v["models"], "model", "claude-opus-5-5");
    assert_eq!(opus["pooled_remaining_pct"], 0.0);
    assert_eq!(opus["ready_accounts"], 0);
    assert_eq!(
        find(&v["capacity"]["accounts"], "account_id", "cc-1")["binding"],
        "rest"
    );
    let (err, v, t) = tool(&h, "route_preview", json!({"model": "claude-opus-5-5"})).await;
    assert!(!err, "{t}");
    assert_eq!(v["next"]["target"], "api:mock");
    assert_eq!(
        find(&v["skipped"], "target", "acct:cc-1")["plain_reason"],
        "Resting"
    );

    // Back to normal: ready and counted again.
    let r = send(&h.app, patch("cc-1", json!({"routing_priority": "normal"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = send(&h.app, get("/api/overview", &[])).await;
    let opus = find(&r.body["summary"]["models"], "model", "claude-opus-5-5");
    assert_eq!(opus["pooled_remaining_pct"], 70.0);
    assert_eq!(opus["ready_accounts"], 1);
}

#[tokio::test]
async fn forecast_what_if_over_the_admin_api_and_mcp() {
    let h = harness().await;
    set_cc_quota(&h, 0.0, 100.0);
    seed_demand(&h);
    save_grant(&h);

    let plain = send(&h.app, get("/api/forecast?horizon_hours=48", &[])).await;
    assert_eq!(plain.status, 200, "{}", plain.text);
    assert!(plain.body.get("what_if").is_none(), "{}", plain.body);

    // Twice the demand: more paid API than the live forecast.
    let r = send(
        &h.app,
        get("/api/forecast?horizon_hours=48&demand_multiplier=2", &[]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_no_secrets(&r.text);
    let w = &r.body["what_if"];
    assert_eq!(w["demand_multiplier"], 2.0);
    assert_eq!(w["offline_accounts"], json!([]));
    assert!(w["preview_grant_id"].is_null());
    assert!(
        w["delta"]["paid_api_delta_usd"].as_f64().unwrap() > 0.0,
        "{w}"
    );
    let summary = w["delta"]["summary"].as_str().unwrap();
    assert!(summary.contains("paid API"), "{summary}");

    // Offline accounts: trimmed, empty entries skipped, repeats dropped.
    let r = send(
        &h.app,
        get(
            "/api/forecast?horizon_hours=48&offline_accounts=cc-1,%20cc-1,,",
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["what_if"]["offline_accounts"], json!(["cc-1"]));
    // Simulated only: the live account is untouched.
    assert_eq!(
        h.services.pool.priorities().get("cc-1"),
        RoutingPriority::Normal
    );
    assert!(h.services.config.current().account("cc-1").unwrap().enabled);

    // Previewing the banked grant saves paid API.
    let r = send(
        &h.app,
        get("/api/forecast?horizon_hours=48&preview_grant_id=g-1", &[]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let w = &r.body["what_if"];
    assert_eq!(w["preview_grant_id"], "g-1");
    assert!(
        w["delta"]["paid_api_delta_usd"].as_f64().unwrap() < 0.0,
        "{w}"
    );

    // MCP takes the same what-if, with a list of accounts.
    let (err, v, t) = tool(
        &h,
        "quotas_forecast",
        json!({"horizon_hours": 48, "demand_multiplier": 1.5,
               "offline_accounts": ["cc-1"], "preview_grant_id": "g-1"}),
    )
    .await;
    assert!(!err, "{t}");
    assert_eq!(v["what_if"]["demand_multiplier"], 1.5);
    assert_eq!(v["what_if"]["offline_accounts"], json!(["cc-1"]));
    assert_eq!(v["what_if"]["preview_grant_id"], "g-1");
    let http = send(
        &h.app,
        get(
            "/api/forecast?horizon_hours=48&demand_multiplier=1.5&offline_accounts=cc-1&preview_grant_id=g-1",
            &[],
        ),
    )
    .await;
    assert_eq!(http.status, 200, "{}", http.text);
    for k in ["demand_multiplier", "offline_accounts", "preview_grant_id"] {
        assert_eq!(http.body["what_if"][k], v["what_if"][k], "{k}");
    }

    // Bad multipliers are a 400 (and an error over MCP).
    for bad in ["NaN", "inf", "-1", "0.1", "4.5", "abc"] {
        let r = send(
            &h.app,
            get(&format!("/api/forecast?demand_multiplier={bad}"), &[]),
        )
        .await;
        assert_eq!(r.status, 400, "{bad}: {}", r.text);
        assert_eq!(r.body["error"]["type"], "invalid_request", "{bad}");
    }
    for bad in [json!(5), json!(0.0), json!("x"), json!([1])] {
        let (err, _, t) = tool(&h, "quotas_forecast", json!({"demand_multiplier": bad})).await;
        assert!(err, "{bad}: {t}");
    }
    let (err, _, t) = tool(&h, "quotas_forecast", json!({"offline_accounts": [3]})).await;
    assert!(err, "{t}");
    // Unknown grant or account: 404.
    for q in ["preview_grant_id=nope", "offline_accounts=cc-1,ghost"] {
        let r = send(&h.app, get(&format!("/api/forecast?{q}"), &[])).await;
        assert_eq!(r.status, 404, "{q}: {}", r.text);
    }
    let (err, _, t) = tool(&h, "quotas_forecast", json!({"preview_grant_id": "nope"})).await;
    assert!(err, "{t}");

    // A used reset, still listed: 400, as the dry run answers.
    let db = &h.services.db;
    let claim = db.claim_redemption("g-1", 1, "cc-1", "manual").unwrap();
    let id = &claim.record().request_id;
    db.update_redemption(id, RedemptionStatus::Redeemed, "reset")
        .unwrap();
    let used = "grant `g-1` was already used";
    for req in [
        get("/api/forecast?preview_grant_id=g-1", &[]),
        json_req("POST", "/api/resets/g-1/spend?dry_run=1", json!({}), &[]),
    ] {
        let r = send(&h.app, req).await;
        assert_eq!(r.status, 400, "{}", r.text);
        assert_eq!(r.body["error"]["message"], used, "{}", r.text);
    }
    let (err, _, t) = tool(&h, "quotas_forecast", json!({"preview_grant_id": "g-1"})).await;
    assert!(err && t.contains(used), "{t}");
}

#[tokio::test]
async fn reset_dry_run_previews_without_spending_anything() {
    let h = harness().await;
    set_cc_quota(&h, 0.0, 100.0);
    seed_demand(&h);
    save_grant(&h);
    let db = &h.services.db;
    let grants_before = serde_json::to_value(db.list_grants().unwrap()).unwrap();
    let events_before = db
        .query_activity_events(&ActivityQuery::default())
        .unwrap()
        .events
        .len();

    for flag in ["1", "true", "TRUE"] {
        let r = send(
            &h.app,
            post(&format!("/api/resets/g-1/spend?dry_run={flag}")),
        )
        .await;
        assert_eq!(r.status, 200, "{flag}: {}", r.text);
        assert_no_secrets(&r.text);
        let p = &r.body;
        assert_eq!(p["dry_run"], true);
        assert_eq!(p["grant_id"], "g-1");
        assert_eq!(p["account_id"], "cc-1");
        assert_eq!(p["provider"], "claude_code");
        assert_eq!(p["label"], "Weekly reset");
        assert_eq!(p["redeemable_now"], true);
        assert_eq!(p["on_hold"], false);
        assert!(p["recovered_usd"].as_f64().unwrap() > 0.0, "{p}");
        assert!(p["paid_api_delta_usd"].as_f64().unwrap() < 0.0, "{p}");
        assert!(
            p["summary"].as_str().unwrap().starts_with("Using it now"),
            "{p}"
        );
        assert!(p.get("redemption").is_none());
    }
    // Strictly read-only: no redemption row, no grant change, no event.
    assert!(db.list_redemptions(100).unwrap().is_empty());
    assert_eq!(
        serde_json::to_value(db.list_grants().unwrap()).unwrap(),
        grants_before
    );
    assert_eq!(
        db.query_activity_events(&ActivityQuery::default())
            .unwrap()
            .events
            .len(),
        events_before
    );

    // MCP parity.
    let (err, v, t) = tool(
        &h,
        "reset_spend",
        json!({"grant_id": "g-1", "dry_run": true}),
    )
    .await;
    assert!(!err, "{t}");
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["redeemable_now"], true);
    let (err, _, t) = tool(
        &h,
        "reset_spend",
        json!({"grant_id": "g-1", "dry_run": "yes"}),
    )
    .await;
    assert!(err, "{t}");
    assert!(db.list_redemptions(100).unwrap().is_empty());

    // Bad flag: 400. Unknown grant: 404.
    let r = send(&h.app, post("/api/resets/g-1/spend?dry_run=maybe")).await;
    assert_eq!(r.status, 400, "{}", r.text);
    let r = send(&h.app, post("/api/resets/nope/spend?dry_run=1")).await;
    assert_eq!(r.status, 404, "{}", r.text);

    // On hold: a real spend is refused, the preview still answers.
    let (err, _, t) = tool(
        &h,
        "reset_policy_set",
        json!({"grant_id": "g-1", "mode": "hold"}),
    )
    .await;
    assert!(!err, "{t}");
    let r = send(&h.app, post("/api/resets/g-1/spend?dry_run=1")).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["on_hold"], true);
    assert!(
        r.body["summary"].as_str().unwrap().contains("on hold"),
        "{}",
        r.body
    );
    let r = send(&h.app, post("/api/resets/g-1/spend")).await;
    assert_eq!(r.status, 400, "{}", r.text);
    let r = send(&h.app, post("/api/resets/g-1/spend?dry_run=0")).await;
    assert_eq!(r.status, 400, "{}", r.text);

    // A resting account: a manual spend still redeems the reset (as the real
    // spend does), but nothing draws on the account, so the forecast does
    // not move. The preview says so.
    let r = send(&h.app, patch("cc-1", json!({"routing_priority": "rest"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = send(&h.app, post("/api/resets/g-1/spend?dry_run=1")).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let p = &r.body;
    assert_eq!(p["redeemable_now"], true, "{p}");
    assert_eq!(p["on_hold"], true, "{p}");
    assert!(p["recovered_usd"].as_f64().unwrap() > 0.0, "{p}");
    assert_eq!(p["hours_gained"], 0.0, "{p}");
    assert_eq!(p["paid_api_delta_usd"], 0.0, "{p}");
    let summary = p["summary"].as_str().unwrap();
    assert!(summary.contains("set to rest"), "{summary}");
    assert!(summary.contains("refills it"), "{summary}");
    assert!(summary.contains("on hold"), "{summary}");
    let (err, v, t) = tool(
        &h,
        "reset_spend",
        json!({"grant_id": "g-1", "dry_run": true}),
    )
    .await;
    assert!(!err, "{t}");
    assert_eq!(v["redeemable_now"], true);
    assert_eq!(v["summary"], p["summary"]);

    // Turned off and resting: the same answer, with the turned-off wording.
    let r = send(&h.app, patch("cc-1", json!({"enabled": false}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = send(&h.app, post("/api/resets/g-1/spend?dry_run=1")).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let p = &r.body;
    assert_eq!(p["redeemable_now"], true, "{p}");
    assert_eq!(p["hours_gained"], 0.0, "{p}");
    let summary = p["summary"].as_str().unwrap();
    assert!(summary.contains("turned off"), "{summary}");
    assert!(!summary.contains("set to rest"), "{summary}");
    assert!(db.list_redemptions(100).unwrap().is_empty());
}

#[tokio::test]
async fn a_resting_account_is_not_counted_as_waiting() {
    let h = harness().await;
    // 5h window full, half the week left: waiting for its 5h window.
    set_cc_quota(&h, 100.0, 50.0);
    let opus = |body: &Value| find(&body["summary"]["models"], "model", "claude-opus-5-5").clone();
    let r = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(opus(&r.body)["waiting_accounts"], 1);

    let r = send(&h.app, patch("cc-1", json!({"routing_priority": "rest"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(opus(&r.body)["waiting_accounts"], 0, "{}", r.body);
    let (err, v, t) = tool(&h, "quotas_summary", json!({})).await;
    assert!(!err, "{t}");
    assert_eq!(
        find(&v["models"], "model", "claude-opus-5-5")["waiting_accounts"],
        0
    );

    let r = send(&h.app, patch("cc-1", json!({"routing_priority": "normal"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(opus(&r.body)["waiting_accounts"], 1);
}
