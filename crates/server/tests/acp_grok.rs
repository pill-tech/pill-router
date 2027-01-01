//! `/v1` requests served by Grok accounts through the full server stack, on a
//! stand-in for the Grok CLI.

mod common;

use axum::http::StatusCode;
use common::*;
use pill_router_acp::{GrokPoller, PollerLoop, PollerRegistry};
use pill_router_core::SubscriptionProvider;
use pill_router_core::config::HarnessBinary;
use pill_router_core::routing::{LockKind, account_key, account_model_key};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const GROK: SubscriptionProvider = SubscriptionProvider::Grok;

/// Signed-in accounts `g1`, then `g2`, behind `grok-9`.
async fn grok_harness() -> Harness {
    let h = harness().await;
    let parsed = pill_router_core::RouterConfig::parse(
        r#"
        [[accounts]]
        id = "g1"
        provider = "grok"
        [[accounts]]
        id = "g2"
        provider = "grok"
        [[models]]
        model = "grok-9"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "grok", accounts = ["g1", "g2"], harness_model = "grok-9" }
        "#,
    )
    .unwrap();
    h.services
        .config
        .update(|c| {
            c.harness.binaries.insert(
                GROK,
                HarnessBinary {
                    path: mock_grok_bin(),
                    args: GROK.default_harness_args(),
                },
            );
            c.accounts.extend(parsed.accounts.iter().cloned());
            c.models.extend(parsed.models.iter().cloned());
            Ok(())
        })
        .unwrap();
    for id in ["g1", "g2"] {
        h.services
            .db
            .upsert_account(id, GROK, id, "active")
            .unwrap();
        let auth = json!({"https://auth.x.ai::mock": {"key": id, "auth_mode": "oidc",
            "user_id": id, "email": format!("{id}@example.invalid"), "refresh_token": "rt"}});
        set(&h, id, ".grok/auth.json", &auth.to_string());
        set(
            &h,
            id,
            "mock-models",
            r#"[{"modelId": "x"}, {"modelId": "grok-9"}]"#,
        );
    }
    h
}

fn home(h: &Harness, id: &str) -> PathBuf {
    let data = h.services.config.current().server.data_dir.clone();
    data.join("homes").join("grok").join(id)
}

fn set(h: &Harness, id: &str, file: &str, text: &str) {
    let path = home(h, id).join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

async fn chat(h: &Harness, stream: bool) -> Resp {
    let body = json!({"model": "grok-9", "stream": stream,
        "messages": [{"role": "user", "content": "hi"}]});
    send(&h.app, json_req("POST", "/v1/chat/completions", body, &[])).await
}

fn prompts(h: &Harness, id: &str) -> usize {
    let text = std::fs::read_to_string(home(h, id).join("mock-requests")).unwrap_or_default();
    // Without a line the CLI is still writing.
    let whole = text.rsplit_once('\n').map_or("", |(whole, _)| whole);
    whole
        .lines()
        .filter(|l| {
            let m: Value = serde_json::from_str(l).unwrap();
            m["method"] == "session/prompt"
        })
        .count()
}

/// `g1` is kept off every request for its sign-in, not for one model and not
/// for the few seconds of a passing failure.
fn assert_signed_out(h: &Harness, what: &str) {
    let pool = &h.services.pool;
    let now = pool.now();
    let flagged = |id: &str| pool.quotas().get(id).is_some_and(|q| q.needs_signin);
    assert!(flagged("g1") && !flagged("g2"), "{what}");
    let lock = pool.locks().get(&account_key("g1"), now).expect(what);
    assert_eq!(lock.kind, LockKind::Hard, "{what}: {lock:?}");
    let pair = account_model_key("g1", "grok-9");
    assert!(pool.locks().get(&pair, now).is_none(), "{what}");
}

fn refusals() -> [Value; 2] {
    let message = "API error (status 401 X): invalid token";
    [
        json!({"code": -32603, "message": "Internal error",
            "data": {"message": message, "http_status": 401}}),
        json!({"code": -32000, "message": "Authentication required", "data": "bad token"}),
    ]
}

#[tokio::test]
async fn a_refused_sign_in_moves_the_request_to_the_next_account() {
    for refusal in refusals() {
        for at in ["mock-prompt-error", "mock-select-error"] {
            let h = grok_harness().await;
            set(&h, "g1", at, &refusal.to_string());
            let r = chat(&h, false).await;
            let what = format!("{at} {refusal}");
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
            assert_eq!(prompts(&h, "g2"), 1, "{what}");
            assert_signed_out(&h, &what);
        }
    }
}

#[tokio::test]
async fn a_sign_in_refused_after_output_ends_the_reply_and_flags_the_account() {
    let h = grok_harness().await;
    set(&h, "g1", "mock-prompt-error", &refusals()[0].to_string());
    set(&h, "g1", "mock-fail-late", "");
    let r = chat(&h, true).await;
    assert!(r.text.contains("partly"), "{}", r.text);
    assert!(r.text.contains("needs sign-in"), "{}", r.text);
    assert_eq!(prompts(&h, "g2"), 0);
    assert_signed_out(&h, "late");
    let r = chat(&h, false).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!((prompts(&h, "g1"), prompts(&h, "g2")), (1, 1));
}

/// Poll `g1`, looking at its sign-in again right after a refused request.
async fn poll(h: &Harness) -> pill_router_acp::AccountHealth {
    let s = &h.services;
    let mut pollers = PollerRegistry::new();
    let poller =
        GrokPoller::new(s.harness.clone()).with_second_look_after(Duration::from_millis(50));
    pollers.insert(GROK, Arc::new(poller));
    PollerLoop::new(
        s.config.clone(),
        s.pool.clone(),
        s.db.clone(),
        s.vault.clone(),
        pollers,
    )
    .account_health_check("g1")
    .await
    .unwrap()
}

/// Nothing keeps `g1` from serving.
fn assert_in_use(h: &Harness, what: &str) {
    let pool = &h.services.pool;
    let flagged = pool.quotas().get("g1").is_some_and(|q| q.needs_signin);
    assert!(!flagged, "{what}");
    let lock = pool.locks().get(&account_key("g1"), pool.now());
    assert!(lock.is_none(), "{what}: {lock:?}");
}

#[tokio::test]
async fn a_refused_usage_request_keeps_no_request_from_a_signed_in_account() {
    let h = grok_harness().await;
    let refused = "Billing service error: Token refused [WKE=unauthenticated:bad-credentials]";
    let refused = json!({"code": -32603, "message": "Internal error", "data": refused});
    set(&h, "g1", "mock-billing-error", &refused.to_string());
    for n in 1..=2 {
        let polled = poll(&h).await;
        assert!(polled.error.is_some() && !polled.needs_signin, "{polled:?}");
        assert_in_use(&h, "refused");
        let r = chat(&h, false).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!((prompts(&h, "g1"), prompts(&h, "g2")), (n, 0));
    }
}

/// A turn refused for its sign-in leaves a flag and a 5-minute lock; a good
/// poll sent after it ends both.
#[tokio::test]
async fn a_good_poll_ends_both_the_flag_and_the_lock_of_a_refused_turn() {
    let h = grok_harness().await;
    set(&h, "g1", "mock-prompt-error", &refusals()[0].to_string());
    let r = chat(&h, false).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_signed_out(&h, "refused");

    std::fs::remove_file(home(&h, "g1").join("mock-prompt-error")).unwrap();
    let usage = json!({"config": {"creditUsagePercent": 37.5, "currentPeriod":
        {"type": "USAGE_PERIOD_TYPE_WEEKLY", "end": "2030-01-07T00:00:00Z"}}});
    set(&h, "g1", "mock-billing", &usage.to_string());
    let polled = poll(&h).await;
    assert!(polled.error.is_none() && !polled.needs_signin, "{polled:?}");
    assert_in_use(&h, "polled");
    let r = chat(&h, false).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!((prompts(&h, "g1"), prompts(&h, "g2")), (2, 1));
}
