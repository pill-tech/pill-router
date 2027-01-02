//! When a Claude Code login ends, as the portal and the MCP tools show it,
//! and only they.

mod common;
#[path = "../../test_log.rs"]
mod test_log;

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};

use common::*;
use pill_router_core::login_end::LoginEnds;
use pill_router_core::quota::AccountQuota;
use pill_router_core::{AccountConfig, OAuthCredential, SubscriptionProvider};

const CLAUDE: SubscriptionProvider = SubscriptionProvider::ClaudeCode;

/// A signed-in Claude Code account whose login ends in `days` days.
fn add(h: &Harness, id: &str, days: i64, enabled: bool) -> DateTime<Utc> {
    let account: AccountConfig = serde_json::from_value(
        json!({"id": id, "provider": CLAUDE, "label": id, "enabled": enabled}),
    )
    .unwrap();
    h.services
        .config
        .update(|c| {
            c.accounts.push(account);
            Ok(())
        })
        .unwrap();
    let db = &h.services.db;
    db.upsert_account(id, CLAUDE, id, "active").unwrap();
    let cred = OAuthCredential {
        access_token: OAUTH_ACCESS.into(),
        ..Default::default()
    };
    db.set_account_credential(&h.services.vault, id, &cred.to_secret(), None)
        .unwrap();
    let now = Utc::now();
    let ends = now + Duration::days(days);
    db.record_login(id, now, Some(ends)).unwrap();
    ends
}

async fn overview(h: &Harness) -> Value {
    let r = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    r.body
}

async fn login_ends(h: &Harness, id: &str) -> Value {
    let r = send(&h.app, get("/api/accounts", &[])).await;
    let accounts = r.body["accounts"].as_array().unwrap();
    let account = accounts.iter().find(|a| a["id"] == id).unwrap();
    account
        .get("login_ends")
        .expect("there, even if null")
        .clone()
}

fn flags(overview: &Value, kind: &str) -> Vec<Value> {
    let all = overview["summary"]["attention"].as_array().unwrap();
    all.iter().filter(|a| a["kind"] == kind).cloned().collect()
}

#[tokio::test]
async fn an_account_shows_when_its_login_ends() {
    let h = harness().await;
    let db = &h.services.db;
    // Nothing is known but the day it was added.
    let ends: LoginEnds = serde_json::from_value(login_ends(&h, "cc-1").await).unwrap();
    let added = db.get_account("cc-1").unwrap().unwrap().created_at;
    assert!(ends.estimated);
    assert_eq!(ends.earliest, added + Duration::days(27));
    assert_eq!(ends.latest, added + Duration::days(30));

    let latest = Utc::now() + Duration::days(20);
    db.record_login("cc-1", Utc::now(), Some(latest)).unwrap();
    let ends: LoginEnds = serde_json::from_value(login_ends(&h, "cc-1").await).unwrap();
    let earliest = latest - Duration::days(3);
    assert_eq!(
        ends,
        LoginEnds {
            earliest,
            latest,
            estimated: false
        }
    );
    assert_eq!(login_ends(&h, "ag-1").await, Value::Null);

    // Known to need a sign-in, though that is not stored yet.
    let mut q = AccountQuota::new("cc-1", CLAUDE, Utc::now());
    q.needs_signin = true;
    h.services.pool.quotas().upsert(q);
    assert_eq!(login_ends(&h, "cc-1").await, Value::Null);
}

/// However many accounts there are.
#[tokio::test]
async fn a_request_reads_the_logins_once() {
    let h = harness().await;
    for more in ["few", "many"] {
        let count = if more == "few" { 1 } else { 12 };
        for n in 0..count {
            add(&h, &format!("{more}-{n}"), 5, true);
        }
        for uri in ["/api/overview", "/api/accounts", "/api/quotas"] {
            let log = test_log::TestLog::listen();
            let r = send(&h.app, get(uri, &[])).await;
            assert_eq!(r.status, 200, "{uri}: {}", r.text);
            let ends = r.text.matches("\"login_ends\":{").count();
            assert!(ends > count, "{uri} {more}: shows {ends}");
            let reads = log.lines("reading Claude Code logins");
            assert_eq!(reads.len(), 1, "{uri} {more}: {reads:?}");
        }
    }
}

#[tokio::test]
async fn logins_that_end_soon_are_one_flag_and_change_no_count() {
    let h = harness().await;
    let before = overview(&h).await;
    assert_eq!(flags(&before, "logins_ending"), [Value::Null; 0]);

    add(&h, "later", 20, true);
    add(&h, "off", 5, false);
    let first = add(&h, "soon-1", 5, true);
    let last = add(&h, "soon-2", 9, true);
    let after = overview(&h).await;
    assert_eq!(
        flags(&after, "logins_ending"),
        [json!({
            "kind": "logins_ending",
            "provider": "claude_code",
            "accounts": ["soon-1", "soon-2"],
            "earliest": first - Duration::days(3),
            "latest": last,
            "estimated": false,
        })]
    );
    let needing = |v: &Value| {
        (
            flags(v, "needs_signin").len(),
            v["summary"]["account_health"]["attention"].clone(),
            v["summary"]["headline"].clone(),
        )
    };
    assert_eq!(needing(&after), needing(&before));
}

#[tokio::test]
async fn the_data_plane_says_nothing_of_it() {
    let h = harness().await;
    add(&h, "soon", 5, true);
    for uri in ["/v1/models", "/v1/capabilities"] {
        let r = send(&h.app, get(uri, &[])).await;
        assert_eq!(r.status, 200, "{uri}: {}", r.text);
        let said = format!("{} {:?}", r.text, r.headers);
        assert!(!said.contains("login"), "{uri}: {said}");
    }
}
