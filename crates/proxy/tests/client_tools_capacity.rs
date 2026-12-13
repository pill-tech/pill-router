//! Client-side `tools` on a route mixing ACP-only accounts (which cannot run
//! them) with targets that can (HTTP OAuth accounts, API providers). The
//! terminal `400 client_tools_unsupported` is only for routes where no
//! target that could run the tools can serve the model at all. While such a
//! target is merely out of service for now (exhausted, locked, out of
//! credit), the request is a retryable `503` whose detail names those
//! targets, never "tools unsupported".

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use chrono::{Duration, Utc};
use common::*;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{LockKind, account_model_key};
use pill_router_core::{OAuthCredential, SubscriptionProvider};
use pill_router_proxy::CreditWarningKind;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const MODEL: &str = "claude-haiku-5-5";
/// The account that can run client tools (HTTP OAuth opted in).
const OAUTH: &str = "oauth-acct";
/// The ACP-only account (no HTTP OAuth): it cannot run client tools.
const ACP: &str = "acp-acct";
/// The API provider of the optional API tier.
const API: &str = "an";

/// A mock Anthropic `/v1/messages`: a plan refusal (the model is not on the
/// account's plan) while the returned flag is set, a normal reply otherwise.
async fn anthropic_mock() -> (String, Recorder, Arc<AtomicBool>) {
    let rec = Recorder::default();
    let refuse = Arc::new(AtomicBool::new(false));
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            let refuse = refuse.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                let refuse = refuse.load(Ordering::SeqCst);
                async move {
                    rec.record(&h, &b);
                    if refuse {
                        return json_resp(
                            400,
                            json!({"type": "error", "error": {
                                "type": "invalid_request_error",
                                "message": "model unavailable",
                                "subreason": "model_not_in_accessible_catalog"
                            }}),
                        );
                    }
                    json_resp(
                        200,
                        json!({
                            "id": "msg_ok",
                            "type": "message",
                            "role": "assistant",
                            "model": MODEL,
                            "content": [{"type": "text", "text": "ok"}],
                            "stop_reason": "end_turn",
                            "usage": {"input_tokens": 3, "output_tokens": 2}
                        }),
                    )
                }
            }
        }),
    );
    (spawn(app).await, rec, refuse)
}

/// Accounts [`OAUTH`] (enabled or not) and [`ACP`] in one Claude Code
/// subscription tier, then an optional API tier of [`API`].
fn harness(anthropic: &str, oauth_enabled: bool, api: Option<&str>) -> Harness {
    let mut toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{anthropic}"
        [[accounts]]
        id = "{OAUTH}"
        provider = "claude_code"
        enabled = {oauth_enabled}
        http_oauth_enabled = true
        [[accounts]]
        id = "{ACP}"
        provider = "claude_code"
        "#
    );
    if let Some(api) = api {
        toml.push_str(&format!(
            r#"
        [[api_providers]]
        id = "{API}"
        dialect = "anthropic_messages"
        base_url = "{api}"
        "#
        ));
    }
    toml.push_str(&format!(
        r#"
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        "#
    ));
    if api.is_some() {
        toml.push_str(&format!(
            r#"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["{API}"] }}
        "#
        ));
    }
    let h = Harness::new(&toml);
    if api.is_some() {
        h.add_key(API, "sk-test-an-000000001");
    }
    for id in [OAUTH, ACP] {
        h.db.upsert_account(id, SubscriptionProvider::ClaudeCode, "", "active")
            .unwrap();
    }
    let cred = OAuthCredential {
        access_token: "at-client-tools-test".into(),
        account_ref: Some("org-test".into()),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, OAUTH, &cred.to_secret(), None)
        .unwrap();
    h
}

fn tools_request() -> Value {
    json!({
        "model": MODEL,
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "look it up"}],
        "tools": [{
            "name": "lookup",
            "description": "Look something up.",
            "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}}
        }]
    })
}

async fn ask(h: &Harness) -> (u16, HeaderMap, String) {
    let (st, hd, body) = h.post("/v1/messages", tools_request()).await;
    (st.as_u16(), hd, String::from_utf8_lossy(&body).to_string())
}

fn errors_of_kind(h: &Harness, kind: &str) -> Vec<String> {
    h.db.recent_errors(100)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == kind)
        .map(|e| e.message)
        .collect()
}

fn lock(h: &Harness, key: &str, kind: LockKind, reason: &str) {
    let now = h.router.now();
    h.router
        .locks()
        .observe_rejection(key, kind, now, now + Duration::hours(1), reason);
}

/// Exhaust `id`'s five-hour window.
fn exhaust_five_hour(h: &Harness, id: &str) {
    let now = Utc::now();
    let mut q = AccountQuota::new(id, SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        100.0,
        Some(now + Duration::hours(3)),
    ));
    h.router.quotas().upsert(q);
}

/// A retryable 503 that never claims client tools are unsupported, and an
/// error ledger to match.
fn assert_retryable_503(h: &Harness, st: u16, body: &str, names: &str) {
    assert_eq!(st, 503, "{body}");
    assert!(!body.contains("not supported"), "{body}");
    assert!(!body.contains("unsupported"), "{body}");
    assert!(body.contains(names), "{body}");
    assert!(errors_of_kind(h, "client_tools_unsupported").is_empty());
    let failed = errors_of_kind(h, "all_targets_failed");
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(!failed[0].contains("unsupported"), "{failed:?}");
    assert!(failed[0].contains(names), "{failed:?}");
}

fn assert_client_tools_400(h: &Harness, st: u16, body: &str) {
    assert_eq!(st, 400, "{body}");
    assert!(
        body.contains("client-side `tools` are not supported"),
        "{body}"
    );
    assert_eq!(errors_of_kind(h, "client_tools_unsupported").len(), 1);
    assert!(errors_of_kind(h, "all_targets_failed").is_empty());
}

#[tokio::test]
async fn exhausted_oauth_account_beside_acp_only_one_is_503_not_400() {
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = harness(&anthropic, true, None);
    exhaust_five_hour(&h, OAUTH);
    let (st, _, body) = ask(&h).await;
    assert_retryable_503(&h, st, &body, "acct:oauth-acct");
    assert!(body.contains("temporarily unavailable"), "{body}");
    assert_eq!(rec.count(), 0);
}

#[tokio::test]
async fn locked_oauth_account_beside_acp_only_one_is_503_not_400() {
    for kind in [LockKind::Transient, LockKind::Hard] {
        let (anthropic, rec, _) = anthropic_mock().await;
        let h = harness(&anthropic, true, None);
        lock(&h, "acct:oauth-acct", kind, "rate limited");
        let (st, _, body) = ask(&h).await;
        assert_retryable_503(&h, st, &body, "acct:oauth-acct");
        assert!(body.contains("rate limited"), "{kind:?}: {body}");
        assert_eq!(rec.count(), 0, "{kind:?}");
    }
}

#[tokio::test]
async fn locked_api_tier_beside_acp_only_account_is_503_not_400() {
    for kind in [LockKind::Transient, LockKind::Hard] {
        let (anthropic, rec, _) = anthropic_mock().await;
        let (api, api_rec, _) = anthropic_mock().await;
        // The HTTP OAuth account is disabled: only the API tier could run
        // the tools, and it is locked for now.
        let h = harness(&anthropic, false, Some(&api));
        lock(&h, "api:an", kind, "upstream overloaded");
        let (st, _, body) = ask(&h).await;
        assert_retryable_503(&h, st, &body, "api:an");
        assert_eq!(rec.count(), 0, "{kind:?}");
        assert_eq!(api_rec.count(), 0, "{kind:?}");
    }
}

#[tokio::test]
async fn out_of_credit_api_tier_beside_acp_only_account_is_the_credit_503() {
    let (anthropic, _, _) = anthropic_mock().await;
    let (api, api_rec, _) = anthropic_mock().await;
    let h = harness(&anthropic, false, Some(&api));
    let cfg = h.state.config.current();
    let p = cfg.api_provider(API).unwrap();
    h.state.pool.record_credit_warning(
        API,
        CreditWarningKind::Exhausted,
        MODEL,
        "insufficient credit",
        Some(402),
    );
    h.state.pool.trip_credit_breaker(p, MODEL, None);
    let (st, hd, body) = ask(&h).await;
    assert_eq!(st, 503, "{body}");
    assert!(body.contains("out of credit"), "{body}");
    assert!(!body.contains("not supported"), "{body}");
    assert_eq!(hd["x-pill-router-upstream-status"], "402");
    assert!(errors_of_kind(&h, "client_tools_unsupported").is_empty());
    assert_eq!(api_rec.count(), 0);
}

#[tokio::test]
async fn acp_only_pool_with_a_disabled_oauth_account_stays_400() {
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = harness(&anthropic, false, None);
    let (st, _, body) = ask(&h).await;
    assert_client_tools_400(&h, st, &body);
    assert_eq!(rec.count(), 0);
}

#[tokio::test]
async fn acp_only_pool_with_a_disabled_but_locked_oauth_account_stays_400() {
    // A lock on a disabled account changes nothing: it still cannot serve.
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = harness(&anthropic, false, None);
    lock(&h, "acct:oauth-acct", LockKind::Hard, "quota exhausted");
    let (st, _, body) = ask(&h).await;
    assert_client_tools_400(&h, st, &body);
    assert_eq!(rec.count(), 0);
}

#[tokio::test]
async fn oauth_account_refusing_the_model_by_plan_stays_400() {
    // Known before planning: the (account, model) pair is hard-locked.
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = harness(&anthropic, true, None);
    lock(
        &h,
        &account_model_key(OAUTH, MODEL),
        LockKind::Hard,
        "model not on this plan",
    );
    let (st, _, body) = ask(&h).await;
    assert_client_tools_400(&h, st, &body);
    assert_eq!(rec.count(), 0);
}

#[tokio::test]
async fn oauth_account_refusing_the_model_during_the_request_is_400() {
    // Found out on this request: the upstream refuses the model by plan.
    let (anthropic, rec, refuse) = anthropic_mock().await;
    refuse.store(true, Ordering::SeqCst);
    let h = harness(&anthropic, true, None);
    let (st, _, body) = ask(&h).await;
    assert_client_tools_400(&h, st, &body);
    assert_eq!(rec.count(), 1);
    // The refusal locked only that (account, model) pair.
    let now = h.router.now();
    let pair = h
        .router
        .locks()
        .get(&account_model_key(OAUTH, MODEL), now)
        .map(|l| l.kind);
    assert_eq!(pair, Some(LockKind::Hard));
    assert!(h.router.locks().get("acct:oauth-acct", now).is_none());
}

#[tokio::test]
async fn healthy_oauth_account_serves_tools_beside_acp_only_one() {
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = harness(&anthropic, true, None);
    let (st, _, body) = ask(&h).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(rec.count(), 1);
}
