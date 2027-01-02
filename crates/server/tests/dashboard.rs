//! Dashboard backend: truthful capacity in the overview, route preview,
//! detailed forecast and usage series over the Admin API and MCP.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Datelike, Days, Duration, Months, Utc};
use serde_json::{Value, json};

use common::*;
use pill_router_core::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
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

/// A skip's `resets_at`, checked against `want` computed from the clock on
/// both sides of the request (so a test crossing midnight cannot flake).
fn assert_resets_at(
    skip: &Value,
    before: DateTime<Utc>,
    after: DateTime<Utc>,
    want: impl Fn(DateTime<Utc>) -> DateTime<Utc>,
) {
    let got: DateTime<Utc> = skip["resets_at"]
        .as_str()
        .unwrap_or_else(|| panic!("no resets_at: {skip}"))
        .parse()
        .unwrap();
    assert!(got == want(before) || got == want(after), "{skip}");
}

fn next_utc_midnight(t: DateTime<Utc>) -> DateTime<Utc> {
    (t.date_naive() + Days::new(1))
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
}

fn next_utc_month(t: DateTime<Utc>) -> DateTime<Utc> {
    (t.date_naive().with_day(1).unwrap() + Months::new(1))
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
}

#[tokio::test]
async fn overview_reports_truthful_capacity_and_next_up() {
    let h = harness().await;
    // 5h window full, half the week left: nothing usable now.
    set_cc_quota(&h, 100.0, 50.0);
    let r = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_no_secrets(&r.text);
    let cap = &r.body["capacity"];
    let cc = find(&cap["providers"], "provider", "claude_code");
    assert_eq!(cc["usable_now_pct"], 0.0);
    assert_eq!(cc["week_left_pct"], 50.0);
    assert_eq!(cc["trapped_week_pct"], 50.0);
    assert_eq!(cc["counts"]["waiting_5h"], 1);
    assert_eq!(cc["counts"]["ready"], 0);
    assert_eq!(cc["next_unlock"]["account_id"], "cc-1");
    assert_eq!(cc["next_unlock"]["account_label"], "primary");
    assert_eq!(cc["next_unlock"]["kind"], "waiting_5h");
    assert_eq!(cc["next_unlock"]["adds_pool_pct"], 50.0);
    let acct = find(&cap["accounts"], "account_id", "cc-1");
    assert_eq!(acct["state"], "waiting_5h");
    assert_eq!(acct["tier_weight"], 20.0);
    assert_eq!(acct["quota_known"], true);
    assert_eq!(acct["calibrated"], false);
    // No credential stored for the Antigravity account.
    let ag = find(&cap["accounts"], "account_id", "ag-1");
    assert_eq!(ag["state"], "needs_signin");
    assert_eq!(ag["usable_now_pct"], 0.0);
    // Never polled: no made-up poll time.
    assert!(ag["updated_at"].is_null(), "{ag}");
    assert!(acct["updated_at"].is_string(), "{acct}");

    // Promoted, not duplicated.
    let summary = &r.body["summary"];
    assert!(summary.get("capacity").is_none());
    assert!(summary.get("next_up").is_none());
    assert!(summary["headline"].is_string());
    assert!(summary["usage_24h"]["cache_hit_rate"].is_number());
    let opus = find(&summary["models"], "model", "claude-opus-5-5");
    assert_eq!(opus["pooled_remaining_pct"], 0.0);
    assert_eq!(opus["ready_accounts"], 0);
    assert_eq!(opus["waiting_accounts"], 1);
    assert!(opus["next_account_id"].is_null());
    assert_eq!(opus["api_fallback_providers"], 1);

    let next_up = r.body["next_up"].as_array().unwrap();
    assert_eq!(next_up.len(), 2);
    // No traffic yet: config order.
    assert_eq!(next_up[0]["model"], "gpt-test");
    assert_eq!(next_up[0]["next"]["target"], "api:mock");
    let n = &next_up[1];
    assert_eq!(n["model"], "claude-opus-5-5");
    assert_eq!(n["next"]["target"], "api:mock");
    assert_eq!(n["next"]["label"], "Mock");
    let skip = find(&n["skipped"], "target", "acct:cc-1");
    assert_eq!(skip["plain_reason"], "5h window full");
    assert_eq!(skip["label"], "primary");
    assert!(skip["resets_at"].is_string(), "{skip}");

    // Busiest model first once there is traffic.
    h.services
        .control
        .ledger
        .record(&UsageRecord {
            ts: Utc::now(),
            model: "claude-opus-5-5".into(),
            target: "api:mock".into(),
            requests: 3,
            ..Default::default()
        })
        .unwrap();
    let r = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(r.body["next_up"][0]["model"], "claude-opus-5-5");
    assert_eq!(r.body["next_up"][0]["requests_24h"], 3);

    // A fresh account is ready, next and counted in the pooled share.
    set_cc_quota(&h, 10.0, 30.0);
    let (err, v, t) = tool(&h, "quotas_summary", json!({})).await;
    assert!(!err, "{t}");
    let opus = find(&v["models"], "model", "claude-opus-5-5");
    assert_eq!(opus["pooled_remaining_pct"], 70.0);
    assert_eq!(opus["ready_accounts"], 1);
    assert_eq!(opus["next_account_id"], "cc-1");
    assert_eq!(opus["next_account_label"], "primary");
    let cc = find(&v["capacity"]["providers"], "provider", "claude_code");
    assert_eq!(cc["usable_now_pct"], 70.0);
    assert_eq!(cc["counts"]["ready"], 1);
    assert_eq!(
        find(&v["capacity"]["accounts"], "account_id", "cc-1")["route_rank"],
        0
    );
}

#[tokio::test]
async fn route_preview_over_admin_api_and_mcp() {
    let h = harness().await;
    let r = send(
        &h.app,
        get("/api/route/preview?model=claude-opus-5-5&session=s-1", &[]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_no_secrets(&r.text);
    assert_eq!(r.body["resolved"], "claude-opus-5-5");
    assert_eq!(r.body["session"], "s-1");
    assert_eq!(r.body["next"]["target"], "acct:cc-1");
    assert_eq!(r.body["next"]["kind"], "subscription");
    assert_eq!(r.body["next"]["label"], "primary");
    assert_eq!(r.body["next"]["provider"], "claude_code");
    assert_eq!(r.body["next"]["state"], "ready");
    assert_eq!(r.body["alternates"][0]["target"], "api:mock");
    assert_eq!(r.body["alternates"][0]["label"], "Mock");
    assert!(r.body["alternates"].as_array().unwrap().len() <= 3);

    // Weekly cap spent: plain-English skip with its reset time.
    set_cc_quota(&h, 0.0, 100.0);
    let r = send(&h.app, get("/api/route/preview?model=claude-opus-5-5", &[])).await;
    assert_eq!(r.body["next"]["target"], "api:mock");
    let skip = find(&r.body["skipped"], "target", "acct:cc-1");
    assert_eq!(skip["plain_reason"], "Weekly cap spent");
    assert_eq!(skip["reason"], "EXHAUSTED:seven_day");
    assert!(skip["resets_at"].is_string());

    // Disabled API provider: skipped as disabled, nothing next.
    h.services
        .config
        .update(|c| {
            c.api_providers[0].enabled = false;
            Ok(())
        })
        .unwrap();
    let (err, v, t) = tool(&h, "route_preview", json!({"model": "claude-opus-5-5"})).await;
    assert!(!err, "{t}");
    assert!(v["next"].is_null(), "{v}");
    assert_eq!(v["ok"], false);
    assert_eq!(
        find(&v["skipped"], "target", "api:mock")["plain_reason"],
        "Disabled"
    );

    // A target skipped in two tiers is listed once.
    h.services
        .config
        .update(|c| {
            let r = c
                .models
                .iter_mut()
                .find(|m| m.model == "claude-opus-5-5")
                .unwrap();
            let api = r.tiers[1].clone();
            r.tiers.push(api);
            Ok(())
        })
        .unwrap();
    let (err, v, t) = tool(&h, "route_preview", json!({"model": "claude-opus-5-5"})).await;
    assert!(!err, "{t}");
    let listed = v["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["target"] == "api:mock")
        .count();
    assert_eq!(listed, 1, "{v}");

    let missing = send(&h.app, get("/api/route/preview", &[])).await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);
    let unknown = send(&h.app, get("/api/route/preview?model=nope", &[])).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn route_preview_reads_a_zero_spend_cap_as_paused() {
    let h = harness().await;
    set_cc_quota(&h, 0.0, 100.0);
    let set_caps = |daily: Option<f64>, monthly: Option<f64>| {
        h.services
            .config
            .update(|c| {
                c.api_providers[0].daily_cap_usd = daily;
                c.api_providers[0].monthly_cap_usd = monthly;
                Ok(())
            })
            .unwrap();
    };
    let mock_skip = |v: &Value| find(&v["skipped"], "target", "api:mock").clone();

    // A $0 daily cap is a deliberate pause, with no reset to wait for.
    set_caps(Some(0.0), None);
    let r = send(&h.app, get("/api/route/preview?model=claude-opus-5-5", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let skip = mock_skip(&r.body);
    assert_eq!(skip["reason"], "DAILY_SPEND_CAP");
    assert_eq!(skip["plain_reason"], "Paused");
    assert!(skip["resets_at"].is_null(), "{skip}");

    // The same over MCP, for a $0 monthly cap.
    set_caps(None, Some(0.0));
    let (err, v, t) = tool(&h, "route_preview", json!({"model": "claude-opus-5-5"})).await;
    assert!(!err, "{t}");
    let skip = mock_skip(&v);
    assert_eq!(skip["reason"], "MONTHLY_SPEND_CAP");
    assert_eq!(skip["plain_reason"], "Paused");
    assert!(skip["resets_at"].is_null(), "{skip}");

    // $5 spent today: a reached $5 daily cap is a cap, not a pause...
    h.services
        .control
        .ledger
        .record(&UsageRecord {
            ts: Utc::now(),
            model: "gpt-test".into(),
            target: "api:mock".into(),
            requests: 1,
            api_equiv_usd: 5.0,
            actual_api_usd: 5.0,
            ..Default::default()
        })
        .unwrap();
    // It frees at the next UTC midnight, when the day's spend rolls over.
    set_caps(Some(5.0), None);
    let before = h.services.pool.now();
    let r = send(&h.app, get("/api/route/preview?model=claude-opus-5-5", &[])).await;
    let after = h.services.pool.now();
    let skip = mock_skip(&r.body);
    assert_eq!(skip["reason"], "DAILY_SPEND_CAP");
    assert_eq!(skip["plain_reason"], "Spend cap reached");
    assert_resets_at(&skip, before, after, next_utc_midnight);

    // A reached $5 monthly cap frees on the 1st of next month (UTC).
    set_caps(None, Some(5.0));
    let before = h.services.pool.now();
    let (err, v, t) = tool(&h, "route_preview", json!({"model": "claude-opus-5-5"})).await;
    let after = h.services.pool.now();
    assert!(!err, "{t}");
    let skip = mock_skip(&v);
    assert_eq!(skip["reason"], "MONTHLY_SPEND_CAP");
    assert_eq!(skip["plain_reason"], "Spend cap reached");
    assert_resets_at(&skip, before, after, next_utc_month);

    // ...but with a $0 monthly cap behind it the provider is paused, even
    // though the daily cap is the one that tripped.
    set_caps(Some(5.0), Some(0.0));
    let (err, v, t) = tool(&h, "route_preview", json!({"model": "claude-opus-5-5"})).await;
    assert!(!err, "{t}");
    let skip = mock_skip(&v);
    assert_eq!(skip["reason"], "DAILY_SPEND_CAP");
    assert_eq!(skip["plain_reason"], "Paused");
    assert!(skip["resets_at"].is_null(), "{skip}");
}

#[tokio::test]
async fn route_preview_reads_a_locked_zero_cap_api_as_paused_and_disabled_wins() {
    use pill_router_core::routing::{LockKind, api_key, api_model_key};
    let h = harness().await;
    set_cc_quota(&h, 0.0, 100.0);
    let set_api = |enabled: bool, daily: Option<f64>| {
        h.services
            .config
            .update(|c| {
                c.api_providers[0].enabled = enabled;
                c.api_providers[0].daily_cap_usd = daily;
                c.api_providers[0].monthly_cap_usd = None;
                Ok(())
            })
            .unwrap();
    };
    let mock_skip = |v: &Value| find(&v["skipped"], "target", "api:mock").clone();

    // A router lock from before the pause: the router reports the lock
    // before the pool ever sees the spend cap.
    let now = h.services.pool.now();
    let until = now + Duration::hours(1);
    h.services.pool.locks().observe_rejection(
        &api_key("mock"),
        LockKind::Hard,
        now,
        until,
        "usage limit",
    );

    // Without a $0 cap the lock reads as a lock, ending when it ends.
    set_api(true, None);
    let r = send(&h.app, get("/api/route/preview?model=claude-opus-5-5", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let skip = mock_skip(&r.body);
    assert!(
        skip["reason"].as_str().unwrap().starts_with("LOCKED:"),
        "{skip}"
    );
    assert_eq!(skip["plain_reason"], "Temporarily locked");
    let ends: DateTime<Utc> = skip["resets_at"].as_str().unwrap().parse().unwrap();
    assert_eq!(ends, until);

    // With a $0 cap it is paused: nothing to wait for once the lock ends.
    set_api(true, Some(0.0));
    for v in [
        send(&h.app, get("/api/route/preview?model=claude-opus-5-5", &[]))
            .await
            .body,
        tool(&h, "route_preview", json!({"model": "claude-opus-5-5"}))
            .await
            .1,
    ] {
        let skip = mock_skip(&v);
        assert!(
            skip["reason"].as_str().unwrap().starts_with("LOCKED:"),
            "{skip}"
        );
        assert_eq!(skip["plain_reason"], "Paused");
        assert!(skip["resets_at"].is_null(), "{skip}");
    }

    // Disabled wins over a $0 cap, lock or not.
    set_api(false, Some(0.0));
    let (err, v, t) = tool(&h, "route_preview", json!({"model": "claude-opus-5-5"})).await;
    assert!(!err, "{t}");
    let skip = mock_skip(&v);
    assert_eq!(skip["reason"], "DISABLED");
    assert_eq!(skip["plain_reason"], "Disabled");
    assert!(skip["resets_at"].is_null(), "{skip}");
    h.services.pool.locks().clear(&api_key("mock"));
    let r = send(&h.app, get("/api/route/preview?model=claude-opus-5-5", &[])).await;
    let skip = mock_skip(&r.body);
    assert_eq!(skip["reason"], "DISABLED");
    assert_eq!(skip["plain_reason"], "Disabled");
    assert!(skip["resets_at"].is_null(), "{skip}");

    // A lock on this model only (no provider-wide lock) on an enabled $0-cap
    // API reads as paused too: the lock still names the skip, with no time.
    let upstream = h
        .services
        .config
        .current()
        .api_provider("mock")
        .unwrap()
        .upstream_model("claude-opus-5-5")
        .to_string();
    let narrow = api_model_key("mock", &upstream);
    h.services
        .pool
        .locks()
        .observe_rejection(&narrow, LockKind::Hard, now, until, "usage limit");
    set_api(true, Some(0.0));
    for v in [
        send(&h.app, get("/api/route/preview?model=claude-opus-5-5", &[]))
            .await
            .body,
        tool(&h, "route_preview", json!({"model": "claude-opus-5-5"}))
            .await
            .1,
    ] {
        let skip = mock_skip(&v);
        assert!(
            skip["reason"].as_str().unwrap().starts_with("LOCKED:"),
            "{skip}"
        );
        assert_eq!(skip["plain_reason"], "Paused");
        assert!(skip["resets_at"].is_null(), "{skip}");
    }
    h.services.pool.locks().clear(&narrow);
}

/// A skip's `resets_at` as a time.
fn resets_at(skip: &Value) -> DateTime<Utc> {
    skip["resets_at"]
        .as_str()
        .unwrap_or_else(|| panic!("no resets_at: {skip}"))
        .parse()
        .unwrap()
}

#[tokio::test]
async fn route_preview_dates_a_lock_on_only_this_model_as_the_router_does() {
    use pill_router_core::routing::{LockKind, account_model_key, api_key, api_model_key};
    let h = harness().await;
    let upstream = h
        .services
        .config
        .current()
        .api_provider("mock")
        .unwrap()
        .upstream_model("claude-opus-5-5")
        .to_string();
    let narrow = api_model_key("mock", &upstream);
    let locks = h.services.pool.locks();
    let now = h.services.pool.now();

    // An API locked for this model only (no provider-wide lock, no $0 cap):
    // the router frees it when that lock ends.
    set_cc_quota(&h, 0.0, 100.0);
    let narrow_until = now + Duration::minutes(90);
    locks.observe_rejection(&narrow, LockKind::Hard, now, narrow_until, "usage limit");
    let (err, v, t) = tool(&h, "route_preview", json!({"model": "claude-opus-5-5"})).await;
    assert!(!err, "{t}");
    let skip = find(&v["skipped"], "target", "api:mock");
    assert!(
        skip["reason"].as_str().unwrap().starts_with("LOCKED:"),
        "{skip}"
    );
    assert_eq!(skip["plain_reason"], "Temporarily locked");
    assert_eq!(resets_at(skip), narrow_until);

    // A shorter provider-wide lock on top: still free only once both end.
    locks.observe_rejection(
        &api_key("mock"),
        LockKind::Hard,
        now,
        now + Duration::minutes(30),
        "usage limit",
    );
    let r = send(&h.app, get("/api/route/preview?model=claude-opus-5-5", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(
        resets_at(find(&r.body["skipped"], "target", "api:mock")),
        narrow_until
    );
    locks.clear(&api_key("mock"));
    locks.clear(&narrow);

    // A subscription account with a short lock on this model only.
    set_cc_quota(&h, 10.0, 30.0);
    let model_until = now + Duration::minutes(20);
    locks.observe_rejection(
        &account_model_key("cc-1", "claude-opus-5-5"),
        LockKind::Transient,
        now,
        model_until,
        "429",
    );
    let r = send(&h.app, get("/api/route/preview?model=claude-opus-5-5", &[])).await;
    let skip = find(&r.body["skipped"], "target", "acct:cc-1");
    assert!(
        skip["reason"].as_str().unwrap().starts_with("LOCKED:"),
        "{skip}"
    );
    assert_eq!(resets_at(skip), model_until);
}

#[tokio::test]
async fn route_preview_dates_exhausted_windows_by_the_latest_reset() {
    use pill_router_core::routing::{LockKind, account_key};
    let h = harness().await;
    let now = h.services.pool.now();
    let five = now + Duration::hours(2);
    let week = now + Duration::hours(100);
    let set = |five_reset: Option<DateTime<Utc>>, week_reset: Option<DateTime<Utc>>| {
        let mut q = AccountQuota::new("cc-1", SubscriptionProvider::ClaudeCode, now);
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            100.0,
            five_reset,
        ));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            100.0,
            week_reset,
        ));
        h.services.pool.quotas().upsert(q);
    };
    let cc_skip = |v: &Value| find(&v["skipped"], "target", "acct:cc-1").clone();

    // Both windows spent: the 5h window is named first, but the account is
    // only admitted again once the week resets too.
    set(Some(five), Some(week));
    let (err, v, t) = tool(&h, "route_preview", json!({"model": "claude-opus-5-5"})).await;
    assert!(!err, "{t}");
    let skip = cc_skip(&v);
    assert_eq!(skip["reason"], "EXHAUSTED:five_hour");
    assert_eq!(skip["plain_reason"], "5h window full");
    assert_eq!(resets_at(&skip), week);

    // The same when nothing can serve (no-capacity plan).
    h.services
        .config
        .update(|c| {
            c.api_providers[0].enabled = false;
            Ok(())
        })
        .unwrap();
    let (err, v, t) = tool(&h, "route_preview", json!({"model": "claude-opus-5-5"})).await;
    assert!(!err, "{t}");
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(resets_at(&cc_skip(&v)), week);
    h.services
        .config
        .update(|c| {
            c.api_providers[0].enabled = true;
            Ok(())
        })
        .unwrap();

    // One spent window with no known reset: the router knows no time.
    set(Some(five), None);
    let r = send(&h.app, get("/api/route/preview?model=claude-opus-5-5", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let skip = cc_skip(&r.body);
    assert_eq!(skip["reason"], "EXHAUSTED:five_hour");
    assert!(skip["resets_at"].is_null(), "{skip}");

    // Only the 5h window spent, but a lock that outlasts its reset: free
    // once the lock ends, as the router reads it.
    let mut q = AccountQuota::new("cc-1", SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        100.0,
        Some(five),
    ));
    h.services.pool.quotas().upsert(q);
    let lock_until = now + Duration::hours(3);
    h.services.pool.locks().observe_rejection(
        &account_key("cc-1"),
        LockKind::Transient,
        now,
        lock_until,
        "429",
    );
    let (err, v, t) = tool(&h, "route_preview", json!({"model": "claude-opus-5-5"})).await;
    assert!(!err, "{t}");
    let skip = cc_skip(&v);
    assert_eq!(skip["reason"], "EXHAUSTED:five_hour");
    assert_eq!(resets_at(&skip), lock_until);
}

#[tokio::test]
async fn route_preview_dates_an_open_breaker_as_the_router_does() {
    let h = harness().await;
    set_cc_quota(&h, 0.0, 100.0);
    // The API serves the model under another upstream name, so the breaker
    // is keyed on that name: dating it by the canonical name finds none.
    // The route also has an alias the API has no mapping for: asked by it,
    // the pool skip is dated by the canonical name, then its upstream name.
    h.services
        .config
        .update(|c| {
            c.models
                .iter_mut()
                .find(|m| m.model == "claude-opus-5-5")
                .unwrap()
                .aliases
                .push("opus-alias".into());
            c.api_providers[0]
                .model_aliases
                .insert("claude-opus-5-5".into(), "mock-opus-upstream".into());
            Ok(())
        })
        .unwrap();
    let p = h
        .services
        .config
        .current()
        .api_provider("mock")
        .unwrap()
        .clone();
    let upstream = p.upstream_model("claude-opus-5-5").to_string();
    assert_eq!(upstream, "mock-opus-upstream");
    let api = &h.services.proxy.pool;
    let mock_skip = |v: &Value| find(&v["skipped"], "target", "api:mock").clone();

    // The upstream said this model is out of credit: the pool skips the API
    // until the breaker ends, the time the router's 503 Retry-After uses.
    api.trip_credit_breaker(&p, &upstream, Some(Duration::seconds(120)));
    let until = api.breaker_open_until("mock", &upstream).unwrap();
    for v in [
        send(&h.app, get("/api/route/preview?model=claude-opus-5-5", &[]))
            .await
            .body,
        tool(&h, "route_preview", json!({"model": "claude-opus-5-5"}))
            .await
            .1,
        send(&h.app, get("/api/route/preview?model=opus-alias", &[]))
            .await
            .body,
    ] {
        let skip = mock_skip(&v);
        assert_eq!(skip["reason"], "BREAKER_OPEN");
        assert_eq!(skip["plain_reason"], "Circuit open");
        assert_eq!(resets_at(&skip), until, "{skip}");
        assert_eq!(v["resolved"], "claude-opus-5-5", "{v}");
    }

    // A $0 cap pauses the provider behind its breaker: nothing to wait for.
    h.services
        .config
        .update(|c| {
            c.api_providers[0].daily_cap_usd = Some(0.0);
            Ok(())
        })
        .unwrap();
    let r = send(&h.app, get("/api/route/preview?model=claude-opus-5-5", &[])).await;
    let skip = mock_skip(&r.body);
    assert_eq!(skip["reason"], "DAILY_SPEND_CAP");
    assert_eq!(skip["plain_reason"], "Paused");
    assert!(skip["resets_at"].is_null(), "{skip}");
}

#[tokio::test]
async fn route_preview_dates_a_locked_api_by_a_breaker_that_outlasts_the_lock() {
    use pill_router_core::routing::{LockKind, api_key};
    let h = harness().await;
    // The route has an alias and the API serves it under another upstream
    // name, so the breaker is keyed on neither the name asked nor the
    // route's own: dating it needs the canonical name, then the upstream.
    h.services
        .config
        .update(|c| {
            c.models
                .iter_mut()
                .find(|m| m.model == "claude-opus-5-5")
                .unwrap()
                .aliases
                .push("opus-alias".into());
            c.api_providers[0]
                .model_aliases
                .insert("claude-opus-5-5".into(), "mock-opus-upstream".into());
            Ok(())
        })
        .unwrap();
    let p = h
        .services
        .config
        .current()
        .api_provider("mock")
        .unwrap()
        .clone();
    let upstream = p.upstream_model("claude-opus-5-5").to_string();
    assert_eq!(upstream, "mock-opus-upstream");
    let locks = h.services.pool.locks();
    let api = &h.services.proxy.pool;
    let mock_skip = |v: &Value| find(&v["skipped"], "target", "api:mock").clone();

    // Locked for a minute, but out of credit on this model for two: the
    // router's Retry-After waits for the breaker, and so does the preview.
    let now = h.services.pool.now();
    let lock_until = now + Duration::seconds(60);
    locks.observe_rejection(
        &api_key("mock"),
        LockKind::Hard,
        now,
        lock_until,
        "usage limit",
    );
    api.trip_credit_breaker(&p, &upstream, Some(Duration::seconds(120)));
    let breaker = api.breaker_open_until("mock", &upstream).unwrap();
    assert!(breaker > lock_until);

    // cc-1 spent: no capacity, asked by the alias.
    set_cc_quota(&h, 0.0, 100.0);
    for v in [
        send(&h.app, get("/api/route/preview?model=opus-alias", &[]))
            .await
            .body,
        tool(&h, "route_preview", json!({"model": "opus-alias"}))
            .await
            .1,
    ] {
        assert_eq!(v["next"], Value::Null, "{v}");
        let skip = mock_skip(&v);
        assert!(
            skip["reason"].as_str().unwrap().starts_with("LOCKED:"),
            "{skip}"
        );
        assert_eq!(skip["plain_reason"], "Temporarily locked");
        assert_eq!(resets_at(&skip), breaker, "{skip}");
        assert_eq!(v["resolved"], "claude-opus-5-5", "{v}");
    }

    // cc-1 serves: the API is still a plan skip dated by its breaker.
    set_cc_quota(&h, 10.0, 30.0);
    let r = send(&h.app, get("/api/route/preview?model=claude-opus-5-5", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["next"]["target"], "acct:cc-1", "{}", r.text);
    assert_eq!(resets_at(&mock_skip(&r.body)), breaker);

    // A lock that outlasts the breaker dates the lock: only ever later.
    let long_until = now + Duration::minutes(10);
    locks.observe_rejection(
        &api_key("mock"),
        LockKind::Hard,
        now,
        long_until,
        "usage limit",
    );
    let r = send(&h.app, get("/api/route/preview?model=opus-alias", &[])).await;
    assert_eq!(resets_at(&mock_skip(&r.body)), long_until);
}

#[tokio::test]
async fn forecast_horizons_filters_and_legacy_shape() {
    let h = harness().await;
    set_cc_quota(&h, 20.0, 40.0);
    for (q, want) in [
        ("", 168),
        ("?days=2", 48),
        ("?horizon_hours=24", 24),
        ("?horizon_hours=48&days=7", 48),
        ("?horizon_hours=336", 336),
    ] {
        let r = send(&h.app, get(&format!("/api/forecast{q}"), &[])).await;
        assert_eq!(r.status, 200, "{q}: {}", r.text);
        assert_eq!(r.body["horizon_hours"], want, "{q}");
        let pts = r.body["series"]["claude_code"].as_array().unwrap();
        assert_eq!(pts.len(), want, "{q}");
        assert_no_secrets(&r.text);
    }
    let r = send(&h.app, get("/api/forecast?horizon_hours=48", &[])).await;
    let pt = &r.body["series"]["claude_code"][0];
    for k in [
        "t",
        "without_resets",
        "with_resets",
        "api_spill_usd_without",
        "api_spill_usd_with",
        "usable_pct_without",
        "usable_pct_with",
        "outcome_without",
        "outcome_with",
        "ready_count_with",
    ] {
        assert!(pt.get(k).is_some(), "missing {k}: {pt}");
    }
    assert_eq!(pt["usable_pct_without"], 60.0);
    // The used share with no recorded traffic is forecast as unmetered
    // demand, served from the one ready account.
    assert_eq!(pt["outcome_without"], "covered");
    assert_eq!(pt["ready_count_without"], 1);
    assert!(r.body["runway"].is_array());
    assert!(r.body["value"].is_object());
    assert!(r.body["unlocks"].is_array());
    assert!(r.body["waste_risks"].is_array());
    let lanes = r.body["swimlanes"].as_array().unwrap();
    assert!(lanes.iter().any(|l| l["account_id"] == "cc-1"));
    assert_eq!(r.body["paid_api"]["api_fallback_available"], true);
    let mock = find(&r.body["paid_api"]["providers"], "id", "mock");
    assert_eq!(mock["name"], "Mock");

    let only = send(
        &h.app,
        get("/api/forecast?horizon_hours=24&provider=antigravity", &[]),
    )
    .await;
    assert_eq!(only.status, 200, "{}", only.text);
    let keys: Vec<&String> = only.body["series"].as_object().unwrap().keys().collect();
    assert_eq!(keys, vec!["antigravity"]);
    assert_eq!(only.body["provider"], "antigravity");

    let bad = send(&h.app, get("/api/forecast?provider=bogus", &[])).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);

    let (err, v, t) = tool(
        &h,
        "quotas_forecast",
        json!({"horizon_hours": 24, "group": "gemini"}),
    )
    .await;
    assert!(!err, "{t}");
    assert_eq!(v["horizon_hours"], 24);
    assert_eq!(v["group"], "gemini");
}

#[tokio::test]
async fn forecast_keeps_tier_keys_and_reports_calendar_api_spend() {
    let h = harness().await;
    let now = Utc::now();
    let midnight = now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc();
    let first = now
        .date_naive()
        .with_day(1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    let spend = |ts, usd: f64| {
        h.services
            .control
            .ledger
            .record(&UsageRecord {
                ts,
                model: "gpt-test".into(),
                target: "api:mock".into(),
                requests: 1,
                actual_api_usd: usd,
                ..Default::default()
            })
            .unwrap();
    };
    // Today; the last minute of yesterday (always inside the rolling 24h,
    // never in today); the last minute of last month (never in this month).
    spend(now, 1.0);
    spend(midnight - Duration::minutes(1), 2.0);
    if first != midnight {
        spend(first - Duration::minutes(1), 4.0);
    }
    let hour = |t: chrono::DateTime<Utc>| pill_router_core::usage::floor_hour(t);
    let prev_month_in_30d =
        first != midnight && hour(first - Duration::minutes(1)) >= hour(now - Duration::days(30));

    let r = send(&h.app, get("/api/forecast?horizon_hours=24", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let mock = find(&r.body["paid_api"]["providers"], "id", "mock");
    assert_eq!(mock["spent_today_usd"], 1.0, "{mock}");
    assert_eq!(mock["spent_24h_usd"], 3.0, "{mock}");
    let month = if first == midnight { 1.0 } else { 3.0 };
    assert_eq!(mock["spent_month_usd"], month, "{mock}");
    let rolling = 3.0 + if prev_month_in_30d { 4.0 } else { 0.0 };
    assert_eq!(mock["spent_30d_usd"], rolling, "{mock}");

    // Plan tier identifiers are not secrets.
    let cal = r.body["calibration"].as_array().unwrap();
    assert!(!cal.is_empty());
    assert!(cal.iter().all(|c| c["tier_key"] != "[REDACTED]"), "{cal:?}");
    find(&r.body["calibration"], "tier_key", "claude_code:max_20x");
    let (err, v, t) = tool(&h, "quotas_forecast", json!({"horizon_hours": 24})).await;
    assert!(!err, "{t}");
    find(&v["calibration"], "tier_key", "claude_code:max_20x");
}

#[tokio::test]
async fn usage_series_buckets_groups_and_errors() {
    let h = harness().await;
    let now = Utc::now();
    for k in 0..10u64 {
        h.services
            .control
            .ledger
            .record(&UsageRecord {
                ts: now,
                model: format!("model-{k}"),
                target: "acct:cc-1".into(),
                requests: 1 + k,
                input_tokens: 100,
                cache_read_tokens: 300,
                api_equiv_usd: 1.0 + k as f64,
                ..Default::default()
            })
            .unwrap();
    }
    h.services
        .control
        .ledger
        .record(&UsageRecord {
            ts: now,
            model: "gpt-test".into(),
            target: "api:mock".into(),
            requests: 2,
            api_equiv_usd: 4.0,
            actual_api_usd: 3.0,
            ..Default::default()
        })
        .unwrap();

    let r = send(&h.app, get("/api/usage/series", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_no_secrets(&r.text);
    assert_eq!(r.body["hours"], 168);
    assert_eq!(r.body["bucket_kind"], "hour");
    assert_eq!(r.body["group"], "target");
    let pts = r.body["points"].as_array().unwrap();
    assert_eq!(pts.len(), 168);
    let total: u64 = pts.iter().map(|p| p["requests"].as_u64().unwrap()).sum();
    assert_eq!(total, 57);
    assert_eq!(r.body["totals"]["requests"], 57);
    assert_eq!(r.body["totals"]["api_equiv_usd"], 59.0);
    assert_eq!(r.body["totals"]["actual_api_usd"], 3.0);
    assert_eq!(r.body["totals"]["saved_vs_api_usd"], 56.0);
    assert_eq!(r.body["totals"]["cache_hit_rate"], 0.75);
    // Zero-filled: every hour is present, almost all empty.
    assert!(pts.iter().filter(|p| p["requests"] == 0).count() >= 166);
    let keys = r.body["series_keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0]["key"], "acct:cc-1");
    assert_eq!(keys[0]["label"], "primary");
    assert_eq!(keys[1]["key"], "api:mock");
    assert_eq!(keys[1]["label"], "Mock");
    let busy = pts.iter().find(|p| p["requests"] != 0).unwrap();
    assert_eq!(busy["values"]["api:mock"]["actual_api_usd"], 3.0);
    assert_eq!(pts[0]["values"]["acct:cc-1"]["requests"], 0);

    let r = send(&h.app, get("/api/usage/series?group=model&hours=24", &[])).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body["points"].as_array().unwrap().len(), 24);
    let keys = r.body["series_keys"].as_array().unwrap();
    assert_eq!(keys.len(), 9);
    assert_eq!(keys[0]["key"], "model-9");
    assert_eq!(keys[8]["key"], "other");
    assert_eq!(keys[8]["label"], "Other");
    // The 8 most valuable keys stay on their own; model-2, model-1 and
    // model-0 (3 + 2 + 1 requests) fold into `other`.
    assert_eq!(keys[8]["requests"], 6);
    assert_eq!(keys[8]["api_equiv_usd"], 6.0);

    let r = send(&h.app, get("/api/usage/series?group=provider", &[])).await;
    let keys = r.body["series_keys"].as_array().unwrap();
    assert_eq!(
        find(&r.body["series_keys"], "key", "claude_code")["label"],
        "Claude Code"
    );
    assert_eq!(
        find(&r.body["series_keys"], "key", "api:mock")["label"],
        "Mock"
    );
    assert_eq!(keys.len(), 2);

    let r = send(&h.app, get("/api/usage/series?hours=720", &[])).await;
    assert_eq!(r.body["bucket_kind"], "day");
    assert_eq!(r.body["points"].as_array().unwrap().len(), 30);
    assert_eq!(r.body["totals"]["requests"], 57);

    let r = send(&h.app, get("/api/usage/series?hours=9999", &[])).await;
    assert_eq!(r.body["hours"], 720);

    let bad = send(&h.app, get("/api/usage/series?group=bogus", &[])).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert_eq!(bad.body["error"]["type"], "invalid_request");

    let (err, v, t) = tool(&h, "usage_series", json!({"hours": 48, "group": "model"})).await;
    assert!(!err, "{t}");
    assert_eq!(v["points"].as_array().unwrap().len(), 48);
    let (err, _, _) = tool(&h, "usage_series", json!({"group": "bogus"})).await;
    assert!(err);
}

#[tokio::test]
async fn new_tools_are_read_only_and_routes_protected() {
    let h = harness().await;
    let list = mcp(&h.app, "tools/list", json!({}), None).await;
    for name in [
        "route_preview",
        "usage_series",
        "quotas_forecast",
        "quotas_summary",
    ] {
        let t = find(&list.body["result"]["tools"], "name", name);
        assert_eq!(t["annotations"]["readOnlyHint"], true, "{name}");
        assert_eq!(t["annotations"]["destructiveHint"], false, "{name}");
    }
    let schema = &find(&list.body["result"]["tools"], "name", "quotas_forecast")["inputSchema"];
    assert_eq!(schema["properties"]["horizon_hours"]["maximum"], 720);

    h.services
        .db
        .set_portal_password_hash(Some(
            &pill_router::auth::hash_password("portal-pass-123").unwrap(),
        ))
        .unwrap();
    h.services
        .config
        .update(|c| {
            c.auth.portal = pill_router_core::config::PortalAuthMode::Password;
            Ok(())
        })
        .unwrap();
    for path in [
        "/api/route/preview?model=claude-opus-5-5",
        "/api/usage/series",
        "/api/forecast?horizon_hours=24",
        "/api/overview",
    ] {
        let r = send(&h.app, get(path, &[])).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{path}");
    }
}

fn discover(h: &Harness, account: &str, model: &str) {
    let now = h.services.pool.now();
    h.services
        .pool
        .catalog()
        .upsert_models([pill_router_core::catalog::DiscoveredModel {
            source_kind: pill_router_core::catalog::DiscoveredSourceKind::Subscription,
            source_id: account.into(),
            origin: Default::default(),
            model_id: model.into(),
            display_name: None,
            image_generation: false,
            efforts: Vec::new(),
            default_effort: None,
            speeds: Vec::new(),
            default_speed: None,
            context_window: None,
            first_seen_at: now,
            last_seen_at: now,
        }]);
}

/// M14: the dashboard resolves models through the catalog (discovered and
/// wildcard routes), not only `[[models]]`.
#[tokio::test]
async fn dashboard_previews_discovered_and_wildcard_models() {
    let h = harness().await;
    set_cc_quota(&h, 10.0, 30.0);
    discover(&h, "cc-1", "claude-fable-9");

    // Discovered model: previewed and listed in quotas_summary.
    let r = send(&h.app, get("/api/route/preview?model=claude-fable-9", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["resolved"], "claude-fable-9");
    assert_eq!(r.body["next"]["target"], "acct:cc-1");
    let (err, v, t) = tool(&h, "quotas_summary", json!({})).await;
    assert!(!err, "{t}");
    let fable = find(&v["models"], "model", "claude-fable-9");
    assert_eq!(fable["source"], "discovered");
    assert_eq!(fable["ready_accounts"], 1);
    assert_eq!(fable["next_account_id"], "cc-1");

    // Wildcard model (built-in `claude-*`, cc-1 enabled): previewed too.
    let (err, v, t) = tool(&h, "route_preview", json!({"model": "claude-wild-9"})).await;
    assert!(!err, "{t}");
    assert_eq!(v["resolved"], "claude-wild-9");
    assert_eq!(v["next"]["target"], "acct:cc-1");

    // Traffic on a wildcard name puts it first in next_up.
    h.services
        .control
        .ledger
        .record(&UsageRecord {
            ts: Utc::now(),
            model: "claude-wild-9".into(),
            target: "acct:cc-1".into(),
            requests: 5,
            ..Default::default()
        })
        .unwrap();
    let r = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["next_up"][0]["model"], "claude-wild-9", "{}", r.text);
    assert_eq!(r.body["next_up"][0]["requests_24h"], 5);
    assert_eq!(r.body["next_up"][0]["next"]["target"], "acct:cc-1");

    // Names nothing routes still 404.
    let unknown = send(&h.app, get("/api/route/preview?model=nope-9", &[])).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn models_refresh_reports_sources_without_secrets() {
    let h = harness().await;
    // models_list carries catalog status.
    let r = send(&h.app, get("/api/models", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let cat = &r.body["catalog"];
    assert_eq!(cat["enabled"], true);
    assert_eq!(cat["wildcard_enabled"], true);
    assert_eq!(cat["poll_interval_secs"], 900);
    assert_eq!(cat["stale_ttl_secs"], 86400);
    assert!(cat["last_refresh_at"].is_null());
    assert_eq!(cat["discovered_count"], 0);

    // Every source: the Claude Code account is asked (its mock base URL
    // refuses connections, so it errors and keeps its rows), Antigravity
    // is passive, and the API provider without discovery is never asked.
    discover(&h, "cc-1", "claude-kept-9");
    for req in [
        json_req("POST", "/api/models/refresh", json!({}), &[]),
        // An empty body (no JSON) needs the CSRF header instead.
        Request::builder()
            .method("POST")
            .uri("/api/models/refresh")
            .header("x-pill-router-csrf", "1")
            .body(Body::empty())
            .unwrap(),
    ] {
        let r = send(&h.app, req).await;
        assert_eq!(r.status, 200, "{}", r.text);
        assert_no_secrets(&r.text);
        assert_eq!(r.body["enabled"], true);
        assert!(r.body["refreshed_sources"].as_array().unwrap().is_empty());
        let e = find(&r.body["errors"], "source_id", "cc-1");
        assert_eq!(e["source_kind"], "subscription");
        assert!(e["message"].is_string());
        assert!(!r.text.contains("127.0.0.1"), "{}", r.text);
        let p = find(&r.body["passive_sources"], "source_id", "ag-1");
        assert_eq!(p["provider"], "antigravity");
        assert!(r.body["last_refresh_at"].is_string());
        assert!(
            !r.body["errors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["source_id"] == "mock")
        );
    }
    // A failed refresh never wipes what the source listed before.
    let r = send(&h.app, get("/api/route/preview?model=claude-kept-9", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = send(&h.app, get("/api/models", &[])).await;
    assert!(r.body["catalog"]["last_refresh_at"].is_string());

    // Scoped: unknown source 404, provider without discovery 400, bad kind 400.
    for (body, want) in [
        (json!({"source_id": "nope"}), StatusCode::NOT_FOUND),
        (json!({"source_id": "mock"}), StatusCode::BAD_REQUEST),
        (json!({"source_kind": "weird"}), StatusCode::BAD_REQUEST),
        (json!(["not", "an", "object"]), StatusCode::BAD_REQUEST),
    ] {
        let r = send(
            &h.app,
            json_req("POST", "/api/models/refresh", body.clone(), &[]),
        )
        .await;
        assert_eq!(r.status, want, "{body}: {}", r.text);
    }

    // Same over MCP.
    let (err, v, t) = tool(
        &h,
        "models_catalog_refresh",
        json!({"source_kind": "subscription", "source_id": "ag-1"}),
    )
    .await;
    assert!(!err, "{t}");
    assert!(v["errors"].as_array().unwrap().is_empty(), "{v}");
    assert_eq!(v["passive_sources"][0]["source_id"], "ag-1");
}

#[tokio::test]
async fn planner_input_holds_only_hard_locks_and_judges_fallback_per_provider() {
    use pill_router_core::routing::{LockKind, account_key};
    use std::collections::BTreeMap;
    let h = harness().await;
    let locks = h.services.pool.locks();
    let now = h.services.pool.now();
    // `cc-1` is out of quota for 2h; `ag-1` only had a 30s overload.
    locks.observe_rejection(
        &account_key("cc-1"),
        LockKind::Hard,
        now,
        now + Duration::hours(2),
        "EXHAUSTED:seven_day",
    );
    locks.observe_rejection(
        &account_key("ag-1"),
        LockKind::Transient,
        now,
        now + Duration::seconds(30),
        "529",
    );
    let input = h.services.control.planner_input(None).unwrap();
    // The hourly simulation holds back only the hard-locked account: a
    // seconds-long overload must never read as an hour's outage.
    assert_eq!(
        input.active_locks,
        BTreeMap::from([("cc-1".to_string(), now + Duration::hours(2))])
    );
    // Every provider is judged on its own routes, accounts or not: only
    // Claude Code's route spills onto the enabled `mock` API provider.
    let expect = |claude: bool| -> BTreeMap<SubscriptionProvider, bool> {
        SubscriptionProvider::ALL
            .iter()
            .map(|&p| (p, claude && p == SubscriptionProvider::ClaudeCode))
            .collect()
    };
    assert_eq!(input.api_fallback_by_provider, expect(true));
    assert!(input.api_fallback_available);

    // A disabled API provider is skipped by the router: no fallback left.
    h.services
        .config
        .update(|c| {
            for p in c.api_providers.iter_mut() {
                p.enabled = false;
            }
            Ok(())
        })
        .unwrap();
    let input = h.services.control.planner_input(None).unwrap();
    assert_eq!(input.api_fallback_by_provider, expect(false));
    assert!(!input.api_fallback_available);
}

#[tokio::test]
async fn planner_input_holds_hard_model_locks_and_marks_plan_and_learned_exclusions() {
    use pill_router_core::routing::{
        HARNESS_MODEL_EXCLUDED, HARNESS_MODEL_REJECTED, LockKind, account_key, account_model_key,
    };
    use pill_router_planner::ModelLock;
    use pill_router_proxy::canonical::{MODEL_NOT_IN_ACCESSIBLE_CATALOG, plan_exclusion_reason};
    use std::collections::BTreeMap;
    let h = harness().await;
    let locks = h.services.pool.locks();
    let now = h.services.pool.now();
    let until = now + Duration::hours(1);
    // The plan refuses one model; another is out for a while; a third had
    // a seconds-long overload, which never belongs in the plan.
    locks.observe_rejection(
        &account_model_key("cc-1", "model-a"),
        LockKind::Hard,
        now,
        until,
        plan_exclusion_reason(MODEL_NOT_IN_ACCESSIBLE_CATALOG),
    );
    locks.observe_rejection(
        &account_model_key("cc-1", "model-b"),
        LockKind::Hard,
        now,
        now + Duration::hours(3),
        "upstream does not serve this model (model_not_found)",
    );
    // The harness said this account cannot use one model as signed in (a
    // learned exclusion), and briefly refused another.
    locks.observe_rejection(
        &account_model_key("cc-1", "model-d"),
        LockKind::Hard,
        now,
        now + Duration::hours(24),
        HARNESS_MODEL_EXCLUDED,
    );
    locks.observe_rejection(
        &account_model_key("cc-1", "model-e"),
        LockKind::Hard,
        now,
        now + Duration::minutes(5),
        HARNESS_MODEL_REJECTED,
    );
    locks.observe_rejection(
        &account_model_key("cc-1", "model-c"),
        LockKind::Transient,
        now,
        now + Duration::seconds(30),
        "529",
    );
    // An account-wide lock is not a model lock.
    locks.observe_rejection(
        &account_key("ag-1"),
        LockKind::Hard,
        now,
        until,
        "EXHAUSTED:seven_day",
    );
    let input = h.services.control.planner_input(None).unwrap();
    assert_eq!(
        input.active_model_locks,
        BTreeMap::from([(
            "cc-1".to_string(),
            BTreeMap::from([
                (
                    "model-a".to_string(),
                    ModelLock {
                        until,
                        plan_excluded: true,
                    },
                ),
                (
                    "model-b".to_string(),
                    ModelLock {
                        until: now + Duration::hours(3),
                        plan_excluded: false,
                    },
                ),
                (
                    "model-d".to_string(),
                    ModelLock {
                        until: now + Duration::hours(24),
                        plan_excluded: true,
                    },
                ),
                (
                    "model-e".to_string(),
                    ModelLock {
                        until: now + Duration::minutes(5),
                        plan_excluded: false,
                    },
                ),
            ]),
        )])
    );
    assert_eq!(
        input.active_locks,
        BTreeMap::from([("ag-1".to_string(), until)])
    );
}

/// The control plane hands the planner each Antigravity lock's own end and,
/// beside it, when a clean poll can lift it: `/api/overview` and
/// `/api/forecast` then both have the seat back once its full week refreshes.
#[tokio::test]
async fn an_antigravity_lock_a_poll_lifts_reads_back_at_the_weekly_refresh() {
    use pill_router_core::routing::{LockKind, account_key};
    use std::collections::BTreeMap;
    let h = harness().await;
    let now = h.services.pool.now();
    let full = |id: &str, provider, kinds: [BucketKey; 2]| {
        let mut q = AccountQuota::new(id, provider, now);
        let [five, week] = kinds;
        q.upsert_bucket(QuotaBucket::new(five, 0.0, Some(now + Duration::hours(5))));
        q.upsert_bucket(QuotaBucket::new(
            week,
            99.0,
            Some(now + Duration::hours(30)),
        ));
        h.services.pool.quotas().upsert(q);
    };
    full(
        "ag-1",
        SubscriptionProvider::Antigravity,
        [
            BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
            BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
        ],
    );
    full(
        "cc-1",
        SubscriptionProvider::ClaudeCode,
        [
            BucketKey::new(BucketKind::FiveHour),
            BucketKey::new(BucketKind::SevenDay),
        ],
    );
    let refused = now - Duration::minutes(1);
    let until = now + Duration::days(6);
    let lock = |id: &str, kind, until, reason: &str| {
        let locks = h.services.pool.locks();
        locks.clear(&account_key(id));
        locks.observe_rejection(&account_key(id), kind, refused, until, reason);
    };
    let control = &h.services.control;
    let input = || control.planner_input(None).unwrap();
    let ag = |at: DateTime<Utc>| BTreeMap::from([("ag-1".to_string(), at)]);

    // Only a lock a poll lifts gets a time, after its own wait; a Claude
    // Code lock never does.
    lock("cc-1", LockKind::Hard, until, "EXHAUSTED");
    for (reason, wait) in [
        ("EXHAUSTED", Some(0)),
        ("grant:quota_exhausted", Some(60)),
        ("grant:needs_signin", None),
    ] {
        lock("ag-1", LockKind::Hard, until, reason);
        let i = input();
        assert_eq!(i.active_locks["ag-1"], until);
        assert_eq!(i.active_locks["cc-1"], until);
        let want = wait.map(|s| ag(refused + Duration::seconds(s)));
        assert_eq!(i.lock_heals, want.unwrap_or_default(), "{reason}");
    }
    lock(
        "ag-1",
        LockKind::Transient,
        now + Duration::seconds(30),
        "529",
    );
    assert!(input().lock_heals.is_empty());

    // A Workspace plan waits 5 hours, its exclusion read or not.
    lock("ag-1", LockKind::Hard, until, "EXHAUSTED");
    let tier = |tier: &str| {
        let set = |c: &mut pill_router_core::RouterConfig| {
            let a = c.accounts.iter_mut().find(|a| a.id == "ag-1").unwrap();
            a.plan_tier = tier.into();
            Ok(())
        };
        h.services.config.update(set).unwrap();
    };
    tier(WS_TIER);
    assert_eq!(input().lock_heals, ag(refused + Duration::hours(5)));

    let cred = pill_router_core::credentials::OAuthCredential {
        access_token: OAUTH_ACCESS.into(),
        refresh_token: Some(OAUTH_REFRESH.into()),
        ..Default::default()
    };
    for id in ["ag-1", "cc-1"] {
        h.services
            .db
            .set_account_credential(&h.services.vault, id, &cred.to_secret(), None)
            .unwrap();
    }
    let time = |v: &Value| v.as_str().unwrap().parse::<DateTime<Utc>>().unwrap();
    let r = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let accounts = &r.body["capacity"]["accounts"];
    let seat = find(accounts, "account_id", "ag-1");
    assert_eq!(seat["state"], "locked", "{seat}");
    let back = time(&seat["unlock_at"]);
    assert_eq!(back, now + Duration::hours(30));
    let claude = find(accounts, "account_id", "cc-1");
    assert_eq!(time(&claude["unlock_at"]), until, "{claude}");

    let r = send(&h.app, get("/api/forecast?horizon_hours=72", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let lane = find(&r.body["swimlanes"], "account_id", "ag-1");
    let first = &lane["segments"][0];
    assert_eq!(first["state"], "locked", "{lane}");
    let end = time(&first["end_t"]);
    assert!(back <= end && end < back + Duration::hours(1), "{lane}");
}

// ------------------------------------------------- estimated Team quota

const WS_TIER: &str = "ws-gemini-teams-premium-tier";

/// `[estimates.workspace_team]` with one profile for the Team Premium tier.
fn estimates_on(c: &mut pill_router_core::RouterConfig, weekly_tokens: u64) {
    use pill_router_core::config::{TeamEstimateProfile, WorkspaceTeamEstimates};
    let mut w = WorkspaceTeamEstimates::default();
    w.profiles.insert(
        "standard".into(),
        TeamEstimateProfile {
            short_window_tokens: Some(10_000_000),
            weekly_tokens: Some(weekly_tokens),
        },
    );
    w.tiers.insert(WS_TIER.into(), "standard".into());
    c.estimates.workspace_team = Some(w);
}

/// Make `ag-1` a signed-in Workspace Team seat of `example.com` with a
/// Gemini route, its unmetered quota, and 2M grant-reported tokens an hour
/// ago.
fn workspace_seat(h: &Harness) {
    use pill_router_core::usage_study::{LedgerKind, NewLedgerEntry, ReportedUsage, SOURCE_GRANT};
    h.services
        .config
        .update(|c| {
            c.accounts
                .iter_mut()
                .find(|a| a.id == "ag-1")
                .unwrap()
                .plan_tier = WS_TIER.into();
            c.models.push(
                serde_json::from_value(json!({
                    "model": "gemini-3-flash",
                    "tiers": [{"target": {"kind": "subscription_pool", "provider": "antigravity"}}]
                }))
                .unwrap(),
            );
            Ok(())
        })
        .unwrap();
    let db = &h.services.db;
    db.set_account_meta("ag-1", "workspace_domain", "example.com")
        .unwrap();
    let cred = pill_router_core::credentials::OAuthCredential {
        access_token: OAUTH_ACCESS.into(),
        refresh_token: Some(OAUTH_REFRESH.into()),
        ..Default::default()
    };
    db.set_account_credential(&h.services.vault, "ag-1", &cred.to_secret(), None)
        .unwrap();
    let now = Utc::now();
    let mut q = AccountQuota::new("ag-1", SubscriptionProvider::Antigravity, now);
    q.upsert_bucket(pill_router_core::quota::plan_not_included_marker(
        "claude_gpt",
    ));
    h.services.pool.quotas().upsert(q);
    let mut e = NewLedgerEntry::new(
        now - Duration::hours(1),
        LedgerKind::Feedback,
        SOURCE_GRANT,
        "ag-1",
    );
    e.model = Some("gemini-3-flash".into());
    e.usage = Some(ReportedUsage {
        input: Some(2_000_000),
        requests: Some(1),
        ..ReportedUsage::default()
    });
    db.insert_ledger_entry(&e).unwrap();
}

/// Every object in `v` naming `account_id` `id`.
fn collect_account(v: &Value, id: &str, out: &mut Vec<Value>) {
    match v {
        Value::Object(m) => {
            if m.get("account_id").and_then(Value::as_str) == Some(id) {
                out.push(v.clone());
            }
            for x in m.values() {
                collect_account(x, id, out);
            }
        }
        Value::Array(a) => {
            for x in a {
                collect_account(x, id, out);
            }
        }
        _ => {}
    }
}

fn hints(run: &pill_router_planner::SchedulerRun) -> Value {
    serde_json::to_value(&run.plan.routing_hints).unwrap()
}

#[tokio::test]
async fn estimates_never_reach_routing_auto_consume_or_the_quota_graph() {
    let h = harness().await;
    workspace_seat(&h);
    let control = &h.services.control;
    let off = control.planner_input(None).unwrap();
    let off_run = h.services.scheduler.run_once(Utc::now()).await.unwrap();

    h.services
        .config
        .update(|c| {
            estimates_on(c, 10_000_000);
            Ok(())
        })
        .unwrap();
    // The views apply them...
    let r = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let ws = find(&r.body["capacity"]["accounts"], "account_id", "ag-1");
    assert_eq!(ws["quota_estimated"], true, "{ws}");
    assert!(control.team_estimates(Utc::now()).unwrap().is_some());

    // ...the planning auto-consume and routing hints read never does.
    let on = control.planner_input(None).unwrap();
    assert!(on.estimates.is_none());
    assert_eq!(on.quotas, off.quotas);
    assert_eq!(on.usage, off.usage);
    assert_eq!(on.accounts, off.accounts);
    assert!(
        on.quotas
            .iter()
            .flat_map(|q| &q.buckets)
            .all(|b| !b.estimated)
    );
    let on_run = h.services.scheduler.run_once(Utc::now()).await.unwrap();
    assert_eq!(hints(&on_run), hints(&off_run));
    assert_eq!(
        serde_json::to_value(&on_run.plan.runway).unwrap(),
        serde_json::to_value(&off_run.plan.runway).unwrap()
    );
    // Nor the live quota graph.
    assert!(
        h.services
            .pool
            .quotas()
            .snapshot()
            .iter()
            .flat_map(|q| &q.buckets)
            .all(|b| !b.estimated)
    );
    // `resets_plan` plans like auto-consume, without estimates.
    let (err, plan, t) = tool(&h, "resets_plan", json!({})).await;
    assert!(!err, "{t}");
    assert!(!plan.to_string().contains("estimate"), "{plan}");
}

#[tokio::test]
async fn overview_and_forecast_carry_estimated_team_quota() {
    let h = harness().await;
    workspace_seat(&h);
    h.services
        .config
        .update(|c| {
            estimates_on(c, 10_000_000);
            Ok(())
        })
        .unwrap();
    let r = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_no_secrets(&r.text);
    let cap = &r.body["capacity"];
    let pool = &cap["estimates"][0];
    assert_eq!(pool["domain"], "example.com", "{cap}");
    assert_eq!(pool["profile"], "standard");
    assert_eq!(pool["seats"], json!(["ag-1"]));
    assert_eq!(pool["active_seats"], 1);
    assert_eq!(pool["week"]["used_tokens"], 2_000_000);
    assert_eq!(pool["week"]["remaining_pct"], 80.0);
    assert_eq!(pool["week"]["anchor"], "rolling");
    assert_eq!(pool["short"]["remaining_pct"], 80.0);
    let ws = find(&cap["accounts"], "account_id", "ag-1");
    assert_eq!(
        ws["quota_known"], false,
        "an estimate is never a measurement"
    );
    assert_eq!(ws["quota_estimated"], true);
    assert_eq!(ws["usable_now_pct"], 80.0);
    let gem = cap["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider"] == "antigravity" && p["group"] == "gemini")
        .unwrap();
    assert_eq!(gem["quota_estimated"], true, "{gem}");
    assert_eq!(gem["estimated_accounts"], 1);
    assert_eq!(gem["unmetered_accounts"], 0);
    assert_eq!(gem["usable_now_pct"], 80.0);
    let model = find(&r.body["summary"]["models"], "model", "gemini-3-flash");
    assert_eq!(model["quota_estimated"], true, "{model}");
    assert_eq!(model["estimated_accounts"], 1);
    assert_eq!(model["pooled_remaining_pct"], 80.0);
    // MCP reads the same.
    let (err, v, t) = tool(&h, "quotas_summary", json!({})).await;
    assert!(!err, "{t}");
    assert_eq!(v["capacity"]["estimates"][0]["domain"], "example.com");
    // Its text marks the estimated runway, and `next_up` the estimated seat.
    assert!(
        v["runway"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["estimated"] == true && r["has_demand"] == true),
        "{}",
        v["runway"]
    );
    let headline = v["headline"].as_str().unwrap();
    assert!(headline.contains("Antigravity (Gemini) est."), "{headline}");
    let summary = v["planner_summary"].as_str().unwrap();
    assert!(summary.contains("Antigravity (Gemini) est."), "{summary}");
    let mut seats = Vec::new();
    collect_account(&v["next_up"], "ag-1", &mut seats);
    assert!(!seats.is_empty(), "{}", v["next_up"]);
    assert!(
        seats.iter().all(|s| s["quota_estimated"] == true),
        "{seats:?}"
    );

    let f = send(&h.app, get("/api/forecast?horizon_hours=24", &[])).await;
    assert_eq!(f.status, 200, "{}", f.text);
    assert_eq!(f.body["estimates_applied"], true, "{}", f.text);
    let lanes = f.body["swimlanes"].as_array().unwrap();
    assert!(
        lanes
            .iter()
            .any(|l| l["account_id"] == "ag-1" && l["estimated"] == true),
        "{lanes:?}"
    );
    assert!(
        f.body["runway"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["provider"] == "antigravity" && r["estimated"] == true),
        "{}",
        f.body["runway"]
    );
}

#[tokio::test]
async fn without_estimates_nothing_new_is_said() {
    let h = harness().await;
    workspace_seat(&h);
    let check = |text: &str| {
        // The end of a login is an estimate of its own, not one of a quota.
        let mut v: Value = serde_json::from_str(text).unwrap();
        for a in v["accounts"].as_array_mut().into_iter().flatten() {
            a.as_object_mut().unwrap().remove("login_ends");
        }
        let text = v.to_string();
        for key in [
            "estimate",
            "quota_estimated",
            "estimated_accounts",
            "estimates_applied",
        ] {
            assert!(!text.contains(key), "{key} in {text}");
        }
    };
    for path in ["/api/overview", "/api/forecast?horizon_hours=24"] {
        let r = send(&h.app, get(path, &[])).await;
        assert_eq!(r.status, 200, "{}", r.text);
        check(&r.text);
    }
    // A section turned off reads as absent.
    h.services
        .config
        .update(|c| {
            estimates_on(c, 10_000_000);
            c.estimates.workspace_team.as_mut().unwrap().enabled = false;
            Ok(())
        })
        .unwrap();
    for path in ["/api/overview", "/api/forecast?horizon_hours=24"] {
        let r = send(&h.app, get(path, &[])).await;
        check(&r.text);
    }
    assert!(
        h.services
            .control
            .team_estimates(Utc::now())
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn estimates_are_cached_until_the_config_changes() {
    let h = harness().await;
    workspace_seat(&h);
    let control = &h.services.control;
    h.services
        .config
        .update(|c| {
            estimates_on(c, 10_000_000);
            Ok(())
        })
        .unwrap();
    let now = Utc::now();
    let a = control.team_estimates(now).unwrap().unwrap();
    let b = control
        .team_estimates(now + Duration::seconds(10))
        .unwrap()
        .unwrap();
    assert!(std::sync::Arc::ptr_eq(&a, &b), "reused inside the minute");
    let c = control
        .team_estimates(now + Duration::seconds(61))
        .unwrap()
        .unwrap();
    assert!(!std::sync::Arc::ptr_eq(&a, &c), "recomputed after it");
    // A reload recomputes at once.
    h.services
        .config
        .update(|c| {
            estimates_on(c, 20_000_000);
            Ok(())
        })
        .unwrap();
    let d = control
        .team_estimates(now + Duration::seconds(62))
        .unwrap()
        .unwrap();
    assert_eq!(d.pools[0].week.as_ref().unwrap().budget_tokens, 20_000_000);
    assert_eq!(d.pools[0].week.as_ref().unwrap().remaining_pct, 90.0);
}

#[tokio::test]
async fn only_quota_limit_locks_mark_a_team_pool_limited() {
    use pill_router_core::routing::{
        HARNESS_MODEL_EXCLUDED, LockKind, account_key, account_model_key,
    };
    let h = harness().await;
    workspace_seat(&h);
    h.services
        .config
        .update(|c| {
            estimates_on(c, 10_000_000);
            Ok(())
        })
        .unwrap();
    let control = &h.services.control;
    let pool = &h.services.pool;
    let now = Utc::now();
    // Each read a minute apart: past the estimates cache.
    let short_limited = |at: DateTime<Utc>| {
        let e = control.team_estimates(at).unwrap().unwrap();
        e.pools[0].short.as_ref().unwrap().limited
    };
    assert!(!short_limited(now));
    // A learned exclusion on a Gemini pair, and a sign-in lock on the
    // seat, are no quota limits.
    pool.observe_rejection(
        &account_model_key("ag-1", "gemini-3-pro"),
        LockKind::Hard,
        Some(Duration::hours(24)),
        None,
        HARNESS_MODEL_EXCLUDED,
    );
    assert!(!short_limited(now + Duration::seconds(61)));
    pool.observe_rejection(
        &account_key("ag-1"),
        LockKind::Hard,
        Some(Duration::hours(1)),
        None,
        "grant:needs_signin",
    );
    assert!(!short_limited(now + Duration::seconds(122)));
    // A quota limit is.
    pool.locks().clear(&account_key("ag-1"));
    pool.observe_rejection(
        &account_key("ag-1"),
        LockKind::Hard,
        Some(Duration::hours(1)),
        None,
        "RESOURCE_EXHAUSTED",
    );
    assert!(short_limited(now + Duration::seconds(183)));
    // Lifted, it ends at once (its ledger rows say when).
    pool.locks().clear(&account_key("ag-1"));
    assert!(!short_limited(now + Duration::seconds(244)));
}

#[tokio::test]
async fn a_storage_error_leaves_estimates_out_and_fails_no_view() {
    let h = harness().await;
    workspace_seat(&h);
    h.services
        .config
        .update(|c| {
            estimates_on(c, 10_000_000);
            Ok(())
        })
        .unwrap();
    // The ledger the estimates read is gone.
    h.services
        .db
        .with(|c| c.execute_batch("DROP TABLE lease_ledger"))
        .unwrap();
    let control = &h.services.control;
    let now = Utc::now();
    assert!(control.team_estimates(now).is_err());
    // The failure is cached as no estimates for the usual minute: views in
    // it neither retry nor warn again.
    assert!(
        control
            .team_estimates(now + Duration::seconds(30))
            .unwrap()
            .is_none()
    );
    for path in ["/api/overview", "/api/forecast?horizon_hours=24"] {
        let r = send(&h.app, get(path, &[])).await;
        assert_eq!(r.status, 200, "{path}: {}", r.text);
        assert!(!r.text.contains("estimates_applied"), "{path}");
        assert!(!r.text.contains("quota_estimated"), "{path}");
    }
    let (err, v, t) = tool(&h, "quotas_summary", json!({})).await;
    assert!(!err, "{t}");
    assert!(
        v["capacity"].get("estimates").is_none(),
        "{}",
        v["capacity"]
    );
    // Past the minute it is tried (and fails) once more, then cached again.
    let later = now + Duration::seconds(61);
    assert!(control.team_estimates(later).is_err());
    assert!(
        control
            .team_estimates(later + Duration::seconds(1))
            .unwrap()
            .is_none()
    );
    // A config change tries again at once.
    h.services
        .config
        .update(|c| {
            estimates_on(c, 20_000_000);
            Ok(())
        })
        .unwrap();
    assert!(
        control
            .team_estimates(later + Duration::seconds(2))
            .is_err()
    );
}
