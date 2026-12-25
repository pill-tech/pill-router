//! Account routing priority and the plain-English activity event log over
//! the Admin API and MCP, in parity.

mod common;

use chrono::{Duration, Utc};
use serde_json::{Value, json};

use common::*;
use pill_router_core::events::{
    ActivityEventKind, ActivityQuery, ActivitySeverity, NewActivityEvent,
};
use pill_router_core::routing::{RESTING, RoutingPriority};

fn patch(id: &str, body: Value) -> axum::http::Request<axum::body::Body> {
    json_req("PATCH", &format!("/api/accounts/{id}"), body, &[])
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

fn control_events(h: &Harness) -> Vec<pill_router_core::events::ActivityEvent> {
    h.services
        .db
        .query_activity_events(&ActivityQuery {
            kind: Some(ActivityEventKind::AccountControl),
            ..Default::default()
        })
        .unwrap()
        .events
}

#[tokio::test]
async fn patch_routing_priority_persists_routes_and_logs_once() {
    let h = harness().await;
    let r = send(&h.app, get("/api/accounts", &[])).await;
    let cc = r.body["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "cc-1")
        .unwrap()
        .clone();
    assert_eq!(cc["routing_priority"], "normal");

    let r = send(&h.app, patch("cc-1", json!({"routing_priority": "rest"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["routing_priority"], "rest");
    assert_eq!(r.body["enabled"], true);
    assert_no_secrets(&r.text);
    assert_eq!(
        h.services.pool.priorities().get("cc-1"),
        RoutingPriority::Rest
    );
    assert_eq!(
        h.services.db.list_account_routing_priorities().unwrap(),
        vec![("cc-1".to_string(), RoutingPriority::Rest)]
    );
    // A resting account takes no traffic: the plan skips it.
    let cfg = h.services.config.current();
    let plan = h
        .services
        .pool
        .plan_readonly(&cfg, "claude-opus-5-5", None)
        .unwrap();
    assert!(
        plan.tiers
            .iter()
            .flat_map(|t| t.skipped.iter())
            .any(|(k, why)| k == "acct:cc-1" && why == RESTING),
        "{plan:?}"
    );
    let ev = control_events(&h);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].summary, "primary is resting and takes no requests");
    assert_eq!(ev[0].account_id.as_deref(), Some("cc-1"));
    assert_eq!(ev[0].provider.as_deref(), Some("claude_code"));
    assert_eq!(ev[0].severity, ActivitySeverity::Info);
    assert_eq!(ev[0].detail.as_ref().unwrap()["from"], "normal");
    assert_eq!(ev[0].detail.as_ref().unwrap()["to"], "rest");

    // The same value again changes nothing and logs nothing.
    let r = send(&h.app, patch("cc-1", json!({"routing_priority": "rest"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(control_events(&h).len(), 1);

    // Combined with a rename and a toggle: all applied, two more events.
    let r = send(
        &h.app,
        patch(
            "cc-1",
            json!({"routing_priority": "use_first", "enabled": false, "label": "main"}),
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["routing_priority"], "use_first");
    assert_eq!(r.body["enabled"], false);
    assert_eq!(r.body["label"], "main");
    let ev = control_events(&h);
    assert_eq!(ev.len(), 3);
    assert_eq!(ev[0].summary, "main set to Use first");
    assert_eq!(ev[1].summary, "main turned off");

    // Back to normal: the stored row goes.
    let r = send(&h.app, patch("cc-1", json!({"routing_priority": "normal"}))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(
        h.services
            .db
            .list_account_routing_priorities()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        h.services.pool.priorities().get("cc-1"),
        RoutingPriority::Normal
    );
}

#[tokio::test]
async fn invalid_routing_priority_is_a_400_and_changes_nothing() {
    let h = harness().await;
    for bad in [json!("turbo"), json!(""), json!(3), json!(["rest"])] {
        let r = send(&h.app, patch("cc-1", json!({"routing_priority": bad}))).await;
        assert_eq!(r.status, 400, "{bad}: {}", r.text);
        assert_eq!(r.body["error"]["type"], "invalid_request", "{}", r.text);
    }
    // Refused before anything else in the request is applied.
    let r = send(
        &h.app,
        patch(
            "cc-1",
            json!({"routing_priority": "turbo", "enabled": false}),
        ),
    )
    .await;
    assert_eq!(r.status, 400);
    assert!(h.services.config.current().account("cc-1").unwrap().enabled);
    assert!(control_events(&h).is_empty());
    // Unknown account.
    let r = send(&h.app, patch("nope", json!({"routing_priority": "rest"}))).await;
    assert_eq!(r.status, 404, "{}", r.text);
    assert!(
        h.services
            .db
            .list_account_routing_priorities()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn mcp_account_toggle_sets_priority_and_remove_clears_it() {
    let h = harness().await;
    let (err, v, t) = tool(
        &h,
        "account_toggle",
        json!({"account_id": "ag-1", "routing_priority": "save_for_last"}),
    )
    .await;
    assert!(!err, "{t}");
    assert_eq!(v["routing_priority"], "save_for_last");
    let (err, _, t) = tool(
        &h,
        "account_toggle",
        json!({"account_id": "ag-1", "routing_priority": "sometimes"}),
    )
    .await;
    assert!(err, "{t}");
    assert_eq!(
        h.services.pool.priorities().get("ag-1"),
        RoutingPriority::SaveForLast
    );
    // The schema advertises the field.
    let list = mcp(&h.app, "tools/list", json!({}), None).await;
    let toggle = list.body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "account_toggle")
        .unwrap()
        .clone();
    assert_eq!(
        toggle["inputSchema"]["properties"]["routing_priority"]["enum"],
        json!(["use_first", "normal", "save_for_last", "rest"])
    );

    let r = send(
        &h.app,
        json_req("DELETE", "/api/accounts/ag-1", json!({}), &[]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(
        h.services.pool.priorities().get("ag-1"),
        RoutingPriority::Normal
    );
    assert!(
        h.services
            .db
            .list_account_routing_priorities()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn priority_writes_racing_a_removal_leave_no_priority_behind() {
    for _ in 0..6 {
        let h = harness().await;
        let mut races = Vec::new();
        for id in ["cc-1", "ag-1"] {
            let (a, b) = (h.app.clone(), h.app.clone());
            let set = tokio::spawn(async move {
                send(&a, patch(id, json!({"routing_priority": "rest"}))).await
            });
            let remove = tokio::spawn(async move {
                send(
                    &b,
                    json_req("DELETE", &format!("/api/accounts/{id}"), json!({}), &[]),
                )
                .await
            });
            races.push((set, remove));
        }
        for (set, remove) in races {
            let (set, remove) = (set.await.unwrap(), remove.await.unwrap());
            assert_eq!(remove.status, 200, "{}", remove.text);
            assert!(matches!(set.status.as_u16(), 200 | 404), "{}", set.text);
        }
        // Whichever ran first, the removed accounts keep no priority.
        for id in ["cc-1", "ag-1"] {
            assert_eq!(
                h.services.pool.priorities().get(id),
                RoutingPriority::Normal
            );
        }
        assert!(
            h.services
                .db
                .list_account_routing_priorities()
                .unwrap()
                .is_empty()
        );
    }
    // A priority write after the removal is refused and stores nothing.
    let h = harness().await;
    let r = send(
        &h.app,
        json_req("DELETE", "/api/accounts/ag-1", json!({}), &[]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = send(&h.app, patch("ag-1", json!({"routing_priority": "rest"}))).await;
    assert_eq!(r.status, 404, "{}", r.text);
    let (err, _, t) = tool(
        &h,
        "account_toggle",
        json!({"account_id": "ag-1", "routing_priority": "rest"}),
    )
    .await;
    assert!(err, "{t}");
    assert_eq!(
        h.services.pool.priorities().get("ag-1"),
        RoutingPriority::Normal
    );
    assert!(
        h.services
            .db
            .list_account_routing_priorities()
            .unwrap()
            .is_empty()
    );
}

fn seed_events(h: &Harness) -> Vec<i64> {
    let t0 = Utc::now() - Duration::minutes(30);
    let mut ids = Vec::new();
    for i in 0..5i64 {
        let (kind, account) = match i {
            0 | 2 => (ActivityEventKind::AccountSwitch, "cc-1"),
            1 => (ActivityEventKind::SigninAlert, "ag-1"),
            _ => (ActivityEventKind::QuotaLock, "cc-1"),
        };
        let provider = if account == "cc-1" {
            "claude_code"
        } else {
            "antigravity"
        };
        ids.push(
            h.services
                .db
                .insert_activity_event(
                    &NewActivityEvent::new(kind, ActivitySeverity::Info, format!("event {i}"))
                        .at(t0 + Duration::minutes(i * 5))
                        .account(account)
                        .provider(provider),
                )
                .unwrap(),
        );
    }
    ids
}

fn summaries(v: &Value) -> Vec<String> {
    v["events"]
        .as_array()
        .unwrap_or_else(|| panic!("no events in {v}"))
        .iter()
        .map(|e| e["summary"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn events_filter_page_and_match_mcp() {
    let h = harness().await;
    let ids = seed_events(&h);

    let r = send(&h.app, get("/api/events", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(
        summaries(&r.body),
        vec!["event 4", "event 3", "event 2", "event 1", "event 0"]
    );
    assert_eq!(r.body["has_more"], false);
    assert!(r.body["next_before_id"].is_null());
    let first = &r.body["events"][0];
    assert_eq!(first["kind"], "quota_lock");
    assert_eq!(first["severity"], "info");
    assert_eq!(first["account_id"], "cc-1");
    assert_eq!(first["target"], "acct:cc-1");
    assert!(first["ts"].is_string());
    assert!(first.get("detail").is_none(), "{first}");

    // Paging with before_id.
    let r = send(&h.app, get("/api/events?limit=2", &[])).await;
    assert_eq!(summaries(&r.body), vec!["event 4", "event 3"]);
    assert_eq!(r.body["has_more"], true);
    assert_eq!(r.body["next_before_id"], ids[3]);
    let next = r.body["next_before_id"].as_i64().unwrap();
    let r = send(
        &h.app,
        get(&format!("/api/events?limit=2&before_id={next}"), &[]),
    )
    .await;
    assert_eq!(summaries(&r.body), vec!["event 2", "event 1"]);

    // Filters.
    let r = send(
        &h.app,
        get("/api/events?kind=account_switch&account_id=cc-1", &[]),
    )
    .await;
    assert_eq!(summaries(&r.body), vec!["event 2", "event 0"]);
    let r = send(&h.app, get("/api/events?provider=antigravity", &[])).await;
    assert_eq!(summaries(&r.body), vec!["event 1"]);
    let since =
        (Utc::now() - Duration::minutes(16)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let r = send(&h.app, get(&format!("/api/events?since={since}"), &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(summaries(&r.body), vec!["event 4", "event 3"]);

    // MCP returns exactly the same page.
    let paged = format!("limit=2&before_id={next}");
    for (query, args) in [
        ("limit=2", json!({"limit": 2})),
        (
            "kind=account_switch&account_id=cc-1",
            json!({"kind": "account_switch", "account_id": "cc-1"}),
        ),
        (paged.as_str(), json!({"limit": 2, "before_id": next})),
    ] {
        let http = send(&h.app, get(&format!("/api/events?{query}"), &[])).await;
        let (err, v, t) = tool(&h, "events_recent", args).await;
        assert!(!err, "{t}");
        assert_eq!(v, http.body, "{query}");
    }
    let list = mcp(&h.app, "tools/list", json!({}), None).await;
    let def = list.body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "events_recent")
        .unwrap()
        .clone();
    assert_eq!(def["annotations"]["readOnlyHint"], true);
    assert_eq!(def["annotations"]["destructiveHint"], false);
}

#[tokio::test]
async fn events_reject_bad_filters_with_400() {
    let h = harness().await;
    seed_events(&h);
    for q in [
        "kind=nope",
        "since=yesterday",
        "since=2026-12-01",
        // Outside the years 1970 to 9999.
        "since=10000-01-01T00:00:00Z",
        "since=9999-12-31T23:59:59-00:01",
        "since=1969-12-31T23:59:59Z",
        "limit=abc",
        "before_id=x",
        "before_id=0",
        "provider=foo",
        "provider=openai",
    ] {
        let r = send(&h.app, get(&format!("/api/events?{q}"), &[])).await;
        assert_eq!(r.status, 400, "{q}: {}", r.text);
        assert_eq!(r.body["error"]["type"], "invalid_request", "{q}");
    }
    for args in [
        json!({"kind": "nope"}),
        json!({"since": "yesterday"}),
        json!({"since": "9999-12-31T23:59:59-00:01"}),
        json!({"limit": "abc"}),
        json!({"provider": "foo"}),
    ] {
        let (err, _, t) = tool(&h, "events_recent", args.clone()).await;
        assert!(err, "{args}: {t}");
    }
    for (since, n) in [("1970-01-01T00:00:00Z", 5), ("9999-12-31T23:59:59Z", 0)] {
        let r = send(&h.app, get(&format!("/api/events?since={since}"), &[])).await;
        assert_eq!(r.status, 200, "{since}: {}", r.text);
        assert_eq!(r.body["events"].as_array().unwrap().len(), n, "{since}");
    }
    // A provider in another casing reads as its canonical name.
    let canonical = send(&h.app, get("/api/events?provider=antigravity", &[])).await;
    let cased = send(&h.app, get("/api/events?provider=Antigravity", &[])).await;
    assert_eq!(cased.status, 200, "{}", cased.text);
    assert_eq!(cased.body, canonical.body);
    assert_eq!(cased.body["events"].as_array().unwrap().len(), 1);
    // Out-of-range limits are clamped, not refused.
    let r = send(&h.app, get("/api/events?limit=0", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["events"].as_array().unwrap().len(), 1);
    let r = send(&h.app, get("/api/events?limit=100000", &[])).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body["events"].as_array().unwrap().len(), 5);
}

#[tokio::test]
async fn events_are_scrubbed_on_write_and_on_read() {
    let h = harness().await;
    // Through the normal path: scrubbed before it is stored.
    h.services
        .control
        .ledger
        .record_activity_event(
            NewActivityEvent::new(
                ActivityEventKind::QuotaLock,
                ActivitySeverity::Warn,
                format!("limit hit using {PROVIDER_SECRET}"),
            )
            .account("cc-1")
            .detail(
                json!({"refresh_token": OAUTH_REFRESH, "note": format!("Bearer {OAUTH_ACCESS}")}),
            ),
        )
        .unwrap();
    let raw: String = h
        .services
        .db
        .with(|c| {
            c.query_row(
                "SELECT summary || COALESCE(detail_json, '') FROM activity_events",
                [],
                |r| r.get(0),
            )
        })
        .unwrap();
    assert_no_secrets(&raw);
    // A row written behind the scrubber's back is still scrubbed on the way out.
    h.services
        .db
        .with(|c| {
            c.execute(
                "INSERT INTO activity_events(ts, kind, severity, summary, detail_json) VALUES ('2026-12-01T00:00:00.000000Z','signin_alert','warn',?1,?2)",
                [
                    format!("raw {PROVIDER_SECRET}"),
                    json!({"access_token": OAUTH_ACCESS}).to_string(),
                ],
            )
        })
        .unwrap();
    let r = send(&h.app, get("/api/events", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["events"].as_array().unwrap().len(), 2);
    assert_no_secrets(&r.text);
    let (err, v, t) = tool(&h, "events_recent", json!({})).await;
    assert!(!err, "{t}");
    assert_eq!(v["events"].as_array().unwrap().len(), 2);
    assert_no_secrets(&t);
}
