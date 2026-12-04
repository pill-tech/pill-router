//! Opt-in HTTP OAuth executors: compliance guard, unified headers, monotonic guard.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::post;
use chrono::{Duration, Utc};
use common::*;
use pill_router_core::config::PollerConfig;
use pill_router_core::quota::{BucketKey, BucketKind};
use pill_router_core::routing::{LockKind, ModelPoolRouter};
use pill_router_core::{AccountConfig, ManualClock, OAuthCredential, SubscriptionProvider};
use pill_router_proxy::oauth::{
    RateLimitApplier, http_oauth_allowed, oauth_target, parse_unified_headers,
};
use serde_json::json;
use std::sync::Arc;

fn account(provider: SubscriptionProvider, enabled: bool) -> AccountConfig {
    AccountConfig {
        id: "acct".into(),
        provider,
        label: String::new(),
        enabled: true,
        http_oauth_enabled: enabled,
        plan_tier: String::new(),
        priority: 0,
        weight: 1,
    }
}

fn cred() -> OAuthCredential {
    OAuthCredential {
        access_token: "at-oauth-test-0001".into(),
        account_ref: Some("org-123".into()),
        ..Default::default()
    }
}

#[test]
fn guard_rejects_acp_only_providers_and_requires_opt_in() {
    for p in [
        SubscriptionProvider::Antigravity,
        SubscriptionProvider::Muse,
    ] {
        assert!(
            http_oauth_allowed(&account(p, true)).is_err(),
            "{p} must be ACP-only"
        );
        assert!(
            oauth_target(
                &account(p, true),
                &cred(),
                &PollerConfig::default(),
                None,
                false
            )
            .is_err()
        );
    }
    assert!(http_oauth_allowed(&account(SubscriptionProvider::ClaudeCode, false)).is_err());
    assert!(http_oauth_allowed(&account(SubscriptionProvider::ClaudeCode, true)).is_ok());
    assert!(http_oauth_allowed(&account(SubscriptionProvider::Codex, true)).is_ok());

    let t = oauth_target(
        &account(SubscriptionProvider::Codex, true),
        &cred(),
        &PollerConfig::default(),
        None,
        true,
    )
    .unwrap();
    assert!(t.url.ends_with("/backend-api/codex/responses/compact"));
    assert!(
        t.headers
            .iter()
            .any(|(k, v)| k == "chatgpt-account-id" && v == "org-123")
    );
    let t = oauth_target(
        &account(SubscriptionProvider::ClaudeCode, true),
        &cred(),
        &PollerConfig::default(),
        Some("x-beta"),
        false,
    )
    .unwrap();
    assert!(
        t.headers
            .iter()
            .any(|(k, v)| k == "anthropic-beta" && v == "oauth-2025-04-20,x-beta")
    );
    // the debug form of the target never leaks the bearer via the credential type
    assert!(!format!("{:?}", cred()).contains("at-oauth-test-0001"));
}

fn hdrs(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.insert(
            axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            v.parse().unwrap(),
        );
    }
    h
}

#[test]
fn unified_headers_parse_and_monotonic_guard() {
    let t0 = Utc::now();
    let clock = ManualClock::new(t0);
    let router = ModelPoolRouter::new(Arc::new(clock.clone()));
    let acct = account(SubscriptionProvider::ClaudeCode, true);
    let applier = RateLimitApplier::new();
    let reset5 = (t0 + Duration::hours(2)).timestamp().to_string();
    let reset7 = (t0 + Duration::days(3)).timestamp().to_string();

    let fresh = parse_unified_headers(&hdrs(&[
        ("anthropic-ratelimit-unified-status", "allowed"),
        ("anthropic-ratelimit-unified-5h-utilization", "0.9"),
        ("anthropic-ratelimit-unified-5h-reset", &reset5),
        ("anthropic-ratelimit-unified-7d-utilization", "0.4"),
        ("anthropic-ratelimit-unified-7d-reset", &reset7),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "five_hour",
        ),
    ]));
    assert_eq!(fresh.five_hour.as_ref().unwrap().utilization, 0.9);
    assert_eq!(
        fresh
            .seven_day
            .as_ref()
            .unwrap()
            .reset
            .unwrap()
            .timestamp()
            .to_string(),
        reset7
    );

    // request B (sent at t0+10s) answers first with 90% 5h usage
    assert!(applier.apply(&router, &acct, &fresh, t0 + Duration::seconds(10)));
    // request A (sent earlier, t0) answers late with stale 10% usage: ignored
    let stale = parse_unified_headers(&hdrs(&[
        ("anthropic-ratelimit-unified-status", "allowed"),
        ("anthropic-ratelimit-unified-5h-utilization", "0.1"),
    ]));
    assert!(!applier.apply(&router, &acct, &stale, t0));
    let q = router.quotas().get("acct").unwrap();
    assert_eq!(
        q.bucket(&BucketKey::new(BucketKind::FiveHour))
            .unwrap()
            .used_pct,
        90.0
    );
    assert_eq!(
        q.bucket(&BucketKey::new(BucketKind::SevenDay))
            .unwrap()
            .used_pct,
        40.0
    );

    // A rejection at t0+20s locks hard until the reset...
    clock.set(t0 + Duration::seconds(20));
    let rejected = parse_unified_headers(&hdrs(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        ("anthropic-ratelimit-unified-reset", &reset5),
        ("anthropic-ratelimit-unified-5h-utilization", "1.0"),
    ]));
    applier.apply(&router, &acct, &rejected, t0 + Duration::seconds(15));
    let lock = router.locks().get("acct:acct", clock_now(&clock)).unwrap();
    assert_eq!(lock.kind, LockKind::Hard);
    assert_eq!(lock.until.timestamp().to_string(), reset5);
    // ...and an older in-flight 200 (sent at t0+12s, before the rejection) cannot clear it.
    let ok_old = parse_unified_headers(&hdrs(&[
        ("anthropic-ratelimit-unified-status", "allowed"),
        ("anthropic-ratelimit-unified-5h-utilization", "0.95"),
    ]));
    applier.apply(&router, &acct, &ok_old, t0 + Duration::seconds(12));
    assert!(router.locks().get("acct:acct", clock_now(&clock)).is_some());
    // A request sent after the rejection that succeeds does clear it.
    applier.apply(&router, &acct, &ok_old, t0 + Duration::seconds(30));
    assert!(router.locks().get("acct:acct", clock_now(&clock)).is_none());
}

fn clock_now(c: &ManualClock) -> chrono::DateTime<Utc> {
    use pill_router_core::Clock;
    c.now()
}

#[tokio::test]
async fn claude_oauth_executor_end_to_end() {
    let rec = Recorder::default();
    let reset = (Utc::now() + Duration::hours(3)).timestamp().to_string();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                let reset = reset.clone();
                async move {
                    rec.record(&h, &b);
                    let mut r: Response = sse(anthropic_text_sse("via oauth"));
                    r.headers_mut().insert(
                        "anthropic-ratelimit-unified-status",
                        "allowed".parse().unwrap(),
                    );
                    r.headers_mut().insert(
                        "anthropic-ratelimit-unified-5h-utilization",
                        "0.42".parse().unwrap(),
                    );
                    r.headers_mut().insert(
                        "anthropic-ratelimit-unified-5h-reset",
                        reset.parse().unwrap(),
                    );
                    r
                }
            }
        }),
    );
    let base = spawn(app).await;
    let toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{base}"
        [[accounts]]
        id = "cc"
        provider = "claude_code"
        http_oauth_enabled = true
        [[accounts]]
        id = "ag"
        provider = "antigravity"
        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "antigravity" }}
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        "#
    );
    let h = Harness::new(&toml);
    h.db.upsert_account("cc", SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    h.db.set_account_credential(&h.vault, "cc", &cred().to_secret(), None)
        .unwrap();
    let (status, _, body) = h
        .post(
            "/v1/messages",
            json!({"model": "claude-opus-5-5", "max_tokens": 5, "stream": true, "messages": [{"role": "user", "content": "x"}]}),
        )
        .await;
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&body).contains("via oauth"));
    // Only the Claude Code account reached HTTP: the Antigravity tier never used the OAuth path.
    assert_eq!(rec.count(), 1);
    let hd = rec.last_headers();
    assert_eq!(hd["authorization"], "Bearer at-oauth-test-0001");
    assert!(
        hd["anthropic-beta"]
            .to_str()
            .unwrap()
            .contains("oauth-2025-04-20")
    );
    let q = h.router.quotas().get("cc").unwrap();
    assert_eq!(
        q.bucket(&BucketKey::new(BucketKind::FiveHour))
            .unwrap()
            .used_pct,
        42.0
    );
    let errs = h.db.recent_errors(10).unwrap();
    assert!(
        errs.iter()
            .any(|e| e.target.as_deref() == Some("acct:ag") && e.kind == "no_backend")
    );
}
