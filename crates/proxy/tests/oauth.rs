//! Opt-in HTTP OAuth executors: compliance guard, unified headers, monotonic guard.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{MethodRouter, post};
use chrono::{Duration, Utc};
use common::*;
use futures::StreamExt;
use pill_router_core::config::PollerConfig;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{LockKind, ModelPoolRouter, SessionKeySource};
use pill_router_core::usage::{ErrorEvent, ErrorProvenance};
use pill_router_core::{
    AccountConfig, ClientFamily, ManualClock, OAuthCredential, SharedClock, SubscriptionProvider,
};
use pill_router_proxy::oauth::{
    CodexRoute, RateLimitApplier, http_oauth_allowed, oauth_target, parse_unified_headers,
};
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ExecContext, ExecError, StreamEvent, SubscriptionBackend,
    Transport, Usage,
};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Semaphore, mpsc};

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
                CodexRoute::Responses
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
        CodexRoute::Compact,
    )
    .unwrap();
    assert!(t.url.ends_with("/backend-api/codex/responses/compact"));
    assert!(
        t.headers
            .iter()
            .any(|(k, v)| k == "chatgpt-account-id" && v == "org-123")
    );
    for (route, suffix) in [
        (CodexRoute::Responses, "/backend-api/codex/responses"),
        (CodexRoute::Search, "/backend-api/codex/alpha/search"),
    ] {
        let t = oauth_target(
            &account(SubscriptionProvider::Codex, true),
            &cred(),
            &PollerConfig::default(),
            None,
            route,
        )
        .unwrap();
        assert!(t.url.ends_with(suffix), "{route:?}: {}", t.url);
        assert!(
            t.headers
                .iter()
                .any(|(k, v)| k == "chatgpt-account-id" && v == "org-123")
        );
    }
    let t = oauth_target(
        &account(SubscriptionProvider::ClaudeCode, true),
        &cred(),
        &PollerConfig::default(),
        Some("x-beta"),
        CodexRoute::Responses,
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
    clock.set(t0 + Duration::seconds(10));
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

#[test]
fn applier_clears_only_hard_locks_outside_the_request_path() {
    let t0 = Utc::now();
    let clock = ManualClock::new(t0);
    let router = ModelPoolRouter::new(Arc::new(clock.clone()));
    let acct = account(SubscriptionProvider::ClaudeCode, true);
    let applier = RateLimitApplier::new();
    let ok = parse_unified_headers(&hdrs(&[
        ("anthropic-ratelimit-unified-status", "allowed"),
        ("anthropic-ratelimit-unified-5h-utilization", "0.2"),
    ]));

    // A hard (quota) lock installed before the snapshot's request was sent
    // is cleared by a snapshot that is not a rejection.
    router.observe_rejection("acct:acct", LockKind::Hard, None, None, "quota");
    clock.set(t0 + Duration::seconds(5));
    assert!(applier.apply(&router, &acct, &ok, t0 + Duration::seconds(5)));
    assert!(router.locks().get("acct:acct", clock_now(&clock)).is_none());

    // An active transient lock and its streak are left alone.
    router.observe_rejection(
        "acct:acct",
        LockKind::Transient,
        Some(Duration::seconds(5)),
        None,
        "529",
    );
    assert_eq!(router.locks().transient_streak("acct:acct"), 1);
    clock.set(t0 + Duration::seconds(6));
    assert!(applier.apply(&router, &acct, &ok, t0 + Duration::seconds(6)));
    let lock = router
        .locks()
        .get("acct:acct", clock_now(&clock))
        .expect("transient lock survives");
    assert_eq!(lock.kind, LockKind::Transient);
    assert_eq!(router.locks().transient_streak("acct:acct"), 1);
}

/// The clock was set back: readings dated later than now keep nothing out.
#[test]
fn headers_still_apply_after_the_clock_was_set_back() {
    let t0 = Utc::now();
    let clock = ManualClock::new(t0);
    let router = ModelPoolRouter::new(Arc::new(clock.clone()));
    let acct = account(SubscriptionProvider::ClaudeCode, true);
    let applier = RateLimitApplier::new();
    let used = |pct: &str, sent_at| {
        let rl = parse_unified_headers(&hdrs(&[
            ("anthropic-ratelimit-unified-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-utilization", pct),
        ]));
        applier.apply(&router, &acct, &rl, sent_at);
        let q = router.quotas().get("acct").unwrap();
        q.bucket(&BucketKey::new(BucketKind::SevenDay))
            .unwrap()
            .used_pct
    };
    assert_eq!(used("0.9", t0), 90.0);
    let back = t0 - Duration::minutes(10);
    clock.set(back);
    assert_eq!(used("0.25", back), 25.0);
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
    // The Codex body rules never touch the Claude OAuth body.
    let up = rec.last_body();
    assert_eq!(up["max_tokens"], 5);
    assert!(up.get("store").is_none(), "{up}");
    assert!(up.get("instructions").is_none(), "{up}");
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

/// A strict Claude Code `/v1/messages` mock: a body that does not stream gets
/// a 400, a streamed one the SSE reply.
async fn claude_oauth_stream_only_mock() -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    let v: serde_json::Value =
                        serde_json::from_slice(&b).unwrap_or(serde_json::Value::Null);
                    if v["stream"] != json!(true) {
                        return json_resp(
                            400,
                            json!({"type": "error", "error": {"type": "invalid_request_error",
                                   "message": "this test upstream only streams"}}),
                        );
                    }
                    let mut r: Response = sse(anthropic_text_sse("assembled from sse"));
                    r.headers_mut().insert(
                        "anthropic-ratelimit-unified-status",
                        "allowed".parse().unwrap(),
                    );
                    r
                }
            }
        }),
    );
    (spawn(app).await, rec)
}

#[tokio::test]
async fn claude_oauth_streams_upstream_and_assembles_json_for_non_streaming_clients() {
    let (base, rec) = claude_oauth_stream_only_mock().await;
    let toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{base}"
        [[accounts]]
        id = "cc"
        provider = "claude_code"
        http_oauth_enabled = true
        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        "#
    );
    let h = Harness::new(&toml);
    h.db.upsert_account("cc", SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    h.db.set_account_credential(&h.vault, "cc", &cred().to_secret(), None)
        .unwrap();

    let user = json!([{"role": "user", "content": "x"}]);
    for (path, req) in [
        (
            "/v1/chat/completions",
            json!({"model": "claude-opus-5-5", "stream": false, "messages": user}),
        ),
        (
            "/v1/chat/completions",
            json!({"model": "claude-opus-5-5", "messages": user}),
        ),
        (
            "/v1/responses",
            json!({"model": "claude-opus-5-5", "stream": false, "input": "x"}),
        ),
    ] {
        let before = rec.count();
        let (status, hd, body) = h.post(path, req.clone()).await;
        assert_eq!(
            status,
            200,
            "{path} {req}: {}",
            String::from_utf8_lossy(&body)
        );
        // One upstream call, and it streamed.
        assert_eq!(rec.count(), before + 1, "{path}");
        let up = rec.last_body();
        assert_eq!(up["stream"], true, "{path}: {up}");
        // The model default, with no non-streaming ceiling.
        assert_eq!(up["max_tokens"], 32_000, "{path}: {up}");
        assert_eq!(
            rec.last_headers()["authorization"],
            "Bearer at-oauth-test-0001"
        );
        // The client gets one JSON body, not SSE.
        assert!(
            hd["content-type"]
                .to_str()
                .unwrap()
                .starts_with("application/json"),
            "{path}: {hd:?}"
        );
        let v: serde_json::Value = serde_json::from_slice(&body).expect("json body");
        let text = if path == "/v1/responses" {
            assert_eq!(v["object"], "response", "{v}");
            assert_eq!(v["status"], "completed", "{v}");
            v["output"][0]["content"][0]["text"].clone()
        } else {
            assert_eq!(v["object"], "chat.completion", "{v}");
            assert_eq!(v["choices"][0]["finish_reason"], "stop", "{v}");
            v["choices"][0]["message"]["content"].clone()
        };
        assert_eq!(text, "assembled from sse", "{path}: {v}");
        assert_eq!(v["model"], "claude-opus-5-5", "{path}: {v}");
    }
}

// ------------------------------------------------------------ Codex /responses

/// Codex SSE for a text reply. Like the real backend, `response.completed`
/// carries an empty `output`: the text only exists in the deltas.
fn codex_text_sse(text: &str) -> String {
    let (a, b) = text.split_at(text.len() / 2);
    format!(
        "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_codex\",\"model\":\"gpt-5.5-codex\",\"status\":\"in_progress\",\"output\":[]}}}}\n\n\
event: response.in_progress\ndata: {{\"type\":\"response.in_progress\",\"response\":{{\"id\":\"resp_codex\",\"status\":\"in_progress\"}}}}\n\n\
event: response.output_item.added\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[]}}}}\n\n\
event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"{a}\"}}\n\n\
event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"{b}\"}}\n\n\
event: response.output_item.done\ndata: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text}\"}}]}}}}\n\n\
event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_codex\",\"status\":\"completed\",\"output\":[],\"usage\":{{\"input_tokens\":12,\"output_tokens\":4,\"total_tokens\":16}}}}}}\n\n"
    )
}

/// What the real Codex `/responses` endpoint refuses, as a 400 reason.
fn codex_body_problem(b: &serde_json::Value) -> Option<String> {
    if b["stream"] != json!(true) {
        return Some(format!("stream must be true, got {}", b["stream"]));
    }
    if b["store"] != json!(false) {
        return Some(format!("store must be false, got {}", b["store"]));
    }
    if !b["instructions"].is_string() {
        return Some(format!(
            "instructions must be a string, got {}",
            b["instructions"]
        ));
    }
    for k in ["max_output_tokens", "max_tokens", "max_completion_tokens"] {
        if b.get(k).is_some() {
            return Some(format!("Unsupported parameter: {k}"));
        }
    }
    // The public Responses API allows a plain-string `input`; Codex does not.
    if b.get("input").is_some_and(|i| !i.is_array()) {
        return Some("Input must be a list".into());
    }
    None
}

struct CodexMock {
    base: String,
    responses: Recorder,
    compact: Recorder,
}

/// A strict Codex `/backend-api/codex/responses` route: any unnormalized body
/// gets a 400, an accepted one gets `reply()`.
fn strict_codex_responses<F>(rec: Recorder, reply: F) -> MethodRouter
where
    F: Fn() -> Response + Clone + Send + Sync + 'static,
{
    post(move |h: HeaderMap, b: Bytes| {
        let rec = rec.clone();
        let reply = reply.clone();
        async move {
            rec.record(&h, &b);
            let v: serde_json::Value =
                serde_json::from_slice(&b).unwrap_or(serde_json::Value::Null);
            if let Some(problem) = codex_body_problem(&v) {
                return json_resp(
                    400,
                    json!({"error": {"message": problem, "type": "invalid_request_error"}}),
                );
            }
            reply()
        }
    })
}

/// Mock ChatGPT backend: a strict `/backend-api/codex/responses` (400 on any
/// unnormalized body, SSE otherwise) and a JSON `/responses/compact`.
async fn codex_mock() -> CodexMock {
    let responses = Recorder::default();
    let compact = Recorder::default();
    let app = Router::new()
        .route(
            "/backend-api/codex/responses",
            strict_codex_responses(responses.clone(), || {
                let mut r: Response = sse(codex_text_sse("hello codex"));
                r.headers_mut()
                    .insert("x-codex-primary-used-percent", "25".parse().unwrap());
                r
            }),
        )
        .route(
            "/backend-api/codex/responses/compact",
            post({
                let rec = compact.clone();
                move |h: HeaderMap, b: Bytes| {
                    let rec = rec.clone();
                    async move {
                        rec.record(&h, &b);
                        json_resp(
                            200,
                            json!({
                                "id": "resp_compact",
                                "object": "response.compaction",
                                "output": [{"type": "compaction", "encrypted_content": "opaque"}],
                                "usage": {"input_tokens": 100, "output_tokens": 7}
                            }),
                        )
                    }
                }
            }),
        );
    CodexMock {
        base: spawn(app).await,
        responses,
        compact,
    }
}

/// A Codex backend whose `/responses` answers every accepted body with `reply()`.
async fn codex_mock_replying<F>(reply: F) -> (String, Recorder)
where
    F: Fn() -> Response + Clone + Send + Sync + 'static,
{
    let rec = Recorder::default();
    let app = Router::new().route(
        "/backend-api/codex/responses",
        strict_codex_responses(rec.clone(), reply),
    );
    (spawn(app).await, rec)
}

/// An OpenAI Responses API provider that answers every request with JSON text.
async fn api_responses_mock() -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/responses",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    json_resp(
                        200,
                        json!({
                            "id": "resp_api",
                            "object": "response",
                            "status": "completed",
                            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "via api"}]}],
                            "usage": {"input_tokens": 3, "output_tokens": 2}
                        }),
                    )
                }
            }
        }),
    );
    (spawn(app).await, rec)
}

/// Route `[codex subscription pool, openai_responses API provider]`.
fn codex_then_api_harness(codex_base: &str, api_base: &str) -> Harness {
    let toml = format!(
        r#"
        [pollers]
        openai_base_url = "{codex_base}"
        [[accounts]]
        id = "cx"
        provider = "codex"
        http_oauth_enabled = true
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{api_base}/v1"
        [[models]]
        model = "gpt-5.5-codex"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "codex" }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.db.upsert_account("cx", SubscriptionProvider::Codex, "", "active")
        .unwrap();
    h.db.set_account_credential(&h.vault, "cx", &cred().to_secret(), None)
        .unwrap();
    h
}

fn codex_harness(base: &str) -> Harness {
    let toml = format!(
        r#"
        [pollers]
        openai_base_url = "{base}"
        [[accounts]]
        id = "cx"
        provider = "codex"
        http_oauth_enabled = true
        [[models]]
        model = "gpt-5.5-codex"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "codex" }}
        "#
    );
    let h = Harness::new(&toml);
    h.db.upsert_account("cx", SubscriptionProvider::Codex, "", "active")
        .unwrap();
    h.db.set_account_credential(&h.vault, "cx", &cred().to_secret(), None)
        .unwrap();
    h
}

fn content_type(h: &HeaderMap) -> String {
    h.get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

fn assert_normalized(b: &serde_json::Value) {
    assert_eq!(codex_body_problem(b), None, "upstream body: {b}");
}

#[tokio::test]
async fn codex_non_streaming_responses_client_gets_assembled_json() {
    let m = codex_mock().await;
    let h = codex_harness(&m.base);
    let input = json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]);
    // Explicit `stream: false`, then `stream` omitted.
    for stream in [Some(false), None] {
        let mut req = json!({
            "model": "gpt-5.5-codex",
            "input": input,
            "store": true,
            "max_output_tokens": 256,
            "reasoning": {"effort": "low"}
        });
        if let Some(s) = stream {
            req["stream"] = json!(s);
        }
        let (status, hd, body) = h.post("/v1/responses", req).await;
        let text = String::from_utf8_lossy(&body).to_string();
        assert_eq!(status, 200, "{text}");
        assert!(content_type(&hd).starts_with("application/json"), "{hd:?}");
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["object"], "response");
        assert_eq!(v["status"], "completed");
        assert_eq!(v["id"], "resp_codex");
        assert_eq!(v["output"][0]["type"], "message");
        assert_eq!(v["output"][0]["content"][0]["text"], "hello codex");
        assert_eq!(v["usage"]["input_tokens"], 12);
        assert_eq!(v["usage"]["output_tokens"], 4);

        let up = m.responses.last_body();
        assert_normalized(&up);
        assert_eq!(up["instructions"], "");
        assert_eq!(up["input"], input);
        assert_eq!(up["reasoning"], json!({"effort": "low"}));
        // store:false means reasoning can only be replayed from its encrypted content.
        assert_eq!(up["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(up["model"], "gpt-5.5-codex");
    }
    assert_eq!(m.responses.count(), 2);
    assert_eq!(m.compact.count(), 0);
    // The Codex usage headers on the forced-stream reply reach the quota graph.
    let q = h.router.quotas().get("cx").unwrap();
    assert_eq!(
        q.bucket(&BucketKey::new(BucketKind::FiveHour))
            .unwrap()
            .used_pct,
        25.0
    );
}

#[tokio::test]
async fn codex_streaming_responses_client_gets_sse_passthrough() {
    let m = codex_mock().await;
    let h = codex_harness(&m.base);
    let (status, hd, body) = h
        .post(
            "/v1/responses",
            json!({
                "model": "gpt-5.5-codex",
                "input": "hi",
                "instructions": "be brief",
                "stream": true,
                "max_output_tokens": 256
            }),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(content_type(&hd).starts_with("text/event-stream"), "{hd:?}");
    // Passthrough: the upstream bytes reach the client verbatim.
    assert_eq!(
        String::from_utf8_lossy(&body),
        codex_text_sse("hello codex")
    );
    let up = m.responses.last_body();
    assert_normalized(&up);
    assert_eq!(up["instructions"], "be brief");
    assert_eq!(up["input"], wrapped_user_input("hi"));
}

/// What a plain-string Responses `input` becomes on the way to Codex.
fn wrapped_user_input(text: &str) -> serde_json::Value {
    json!([{
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": text}]
    }])
}

#[test]
fn codex_mock_refuses_plain_string_input_like_the_live_backend() {
    let mut b = json!({"stream": true, "store": false, "instructions": "", "input": "x"});
    assert_eq!(
        codex_body_problem(&b).as_deref(),
        Some("Input must be a list")
    );
    b["input"] = wrapped_user_input("x");
    assert_eq!(codex_body_problem(&b), None);
}

#[tokio::test]
async fn codex_plain_string_input_is_wrapped_for_non_streaming_and_streaming_clients() {
    const PROMPT: &str = "Reply with the single word OK.";
    let m = codex_mock().await;
    let h = codex_harness(&m.base);

    // stream:false: the forced-stream reply is assembled into JSON.
    let (status, hd, body) = h
        .post(
            "/v1/responses",
            json!({"model": "gpt-5.5-codex", "input": PROMPT, "stream": false}),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(content_type(&hd).starts_with("application/json"), "{hd:?}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["object"], "response");
    assert_eq!(v["output"][0]["content"][0]["text"], "hello codex");
    let up = m.responses.last_body();
    assert_normalized(&up);
    assert_eq!(up["input"], wrapped_user_input(PROMPT));

    // stream:true: the SSE reply passes through.
    let (status, hd, body) = h
        .post(
            "/v1/responses",
            json!({"model": "gpt-5.5-codex", "input": PROMPT, "stream": true}),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(content_type(&hd).starts_with("text/event-stream"), "{hd:?}");
    assert_eq!(
        String::from_utf8_lossy(&body),
        codex_text_sse("hello codex")
    );
    let up = m.responses.last_body();
    assert_normalized(&up);
    assert_eq!(up["input"], wrapped_user_input(PROMPT));
    assert_eq!(m.responses.count(), 2);
}

#[tokio::test]
async fn codex_chat_completions_client_is_translated_and_normalized() {
    let m = codex_mock().await;
    let h = codex_harness(&m.base);
    let (status, hd, body) = h
        .post(
            "/v1/chat/completions",
            json!({
                "model": "gpt-5.5-codex",
                "messages": [
                    {"role": "system", "content": "sys prompt"},
                    {"role": "user", "content": "hi"}
                ],
                "max_tokens": 100,
                "max_completion_tokens": 200
            }),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(content_type(&hd).starts_with("application/json"), "{hd:?}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["object"], "chat.completion");
    assert_eq!(v["choices"][0]["message"]["content"], "hello codex");
    let up = m.responses.last_body();
    assert_normalized(&up);
    // The translated system prompt survives as the Codex instructions.
    assert_eq!(up["instructions"], "sys prompt");
    assert!(up["input"].is_array());

    // An Anthropic Messages client without a system prompt gets `instructions: ""`.
    let (status, hd, body) = h
        .post(
            "/v1/messages",
            json!({
                "model": "gpt-5.5-codex",
                "max_tokens": 50,
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(content_type(&hd).starts_with("application/json"), "{hd:?}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["type"], "message");
    assert_eq!(v["content"][0]["text"], "hello codex");
    let up = m.responses.last_body();
    assert_normalized(&up);
    assert_eq!(up["instructions"], "");
}

#[tokio::test]
async fn codex_compact_is_not_normalized_and_passes_json_through() {
    let m = codex_mock().await;
    let h = codex_harness(&m.base);
    let req = json!({
        "model": "gpt-5.5-codex",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "long history"}]}],
        "instructions": "compact it"
    });
    let (status, hd, body) = h.post("/v1/responses/compact", req.clone()).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(content_type(&hd).starts_with("application/json"), "{hd:?}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["object"], "response.compaction");
    assert_eq!(v["output"][0]["encrypted_content"], "opaque");
    assert_eq!(m.compact.count(), 1);
    assert_eq!(m.responses.count(), 0);
    let up = m.compact.last_body();
    // Only the model is rewritten: no forced stream/store on compaction.
    assert!(up.get("stream").is_none(), "{up}");
    assert!(up.get("store").is_none(), "{up}");
    assert_eq!(up["instructions"], "compact it");
    assert_eq!(up["input"], req["input"]);
}

/// A Codex backend whose `/alpha/search` answers `status` with `body`.
async fn codex_search_mock(status: u16, body: &'static str) -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/backend-api/codex/alpha/search",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    let mut r = chunked(vec![body.to_string()], Some("application/json"));
                    *r.status_mut() = axum::http::StatusCode::from_u16(status).unwrap();
                    r
                }
            }
        }),
    );
    (spawn(app).await, rec)
}

const SEARCH_REPLY: &str = r#"{"output":"search result","encrypted_output":"ciphertext","results":[{"type":"text_result","ref_id":"turn0search0","url":"https://example.com/r"}]}"#;

fn codex_search_req() -> serde_json::Value {
    json!({
        "id": "search-session",
        "model": "gpt-5.5-codex",
        "input": "plain string input stays as sent",
        "commands": {"search_query": [{"q": "rust"}]},
        "settings": {"search_context_size": "low"},
        "max_output_tokens": 2500
    })
}

#[tokio::test]
async fn codex_search_goes_to_alpha_search_unnormalized() {
    let (base, rec) = codex_search_mock(200, SEARCH_REPLY).await;
    let h = codex_harness(&base);
    let req = codex_search_req();
    let (status, hd, body) = h.post("/v1/alpha/search", req.clone()).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(content_type(&hd).starts_with("application/json"), "{hd:?}");
    assert_eq!(body.as_ref(), SEARCH_REPLY.as_bytes());
    assert_eq!(rec.count(), 1);
    // No `/responses` normalization: no forced stream/store/instructions, the
    // token limit and string input stay.
    assert_eq!(rec.last_body(), req);
    let hdrs = rec.last_headers();
    assert_eq!(hdrs["authorization"], "Bearer at-oauth-test-0001");
    assert_eq!(hdrs["chatgpt-account-id"], "org-123");
    // No client headers: Codex's own defaults.
    assert_eq!(hdrs["originator"], "codex_cli_rs");
    assert_eq!(hdrs["version"], "0.179.0");
    assert_eq!(hdrs["user-agent"], "codex_cli_rs/0.179.0");

    // The client's own Codex headers are forwarded as sent.
    let (status, _, body) = h
        .post_with(
            "/v1/alpha/search",
            req,
            &[
                ("originator", "codex_cli_rs"),
                ("version", "0.179.3"),
                ("user-agent", "codex_cli_rs/0.179.3 (Linux; x86_64) term"),
            ],
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let hdrs = rec.last_headers();
    assert_eq!(hdrs["originator"], "codex_cli_rs");
    assert_eq!(hdrs["version"], "0.179.3");
    assert_eq!(
        hdrs["user-agent"],
        "codex_cli_rs/0.179.3 (Linux; x86_64) term"
    );
}

#[tokio::test]
async fn codex_search_rate_limit_fails_over_to_the_api_tier() {
    let (codex_base, codex_rec) = codex_search_mock(
        429,
        r#"{"error":{"type":"usage_limit_reached","message":"limit"}}"#,
    )
    .await;
    let rec = Recorder::default();
    let api = Router::new().route(
        "/v1/alpha/search",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    chunked(vec![SEARCH_REPLY.to_string()], Some("application/json"))
                }
            }
        }),
    );
    let api_base = spawn(api).await;
    let h = codex_then_api_harness(&codex_base, &api_base);
    let (status, _, body) = h.post("/v1/alpha/search", codex_search_req()).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(body.as_ref(), SEARCH_REPLY.as_bytes());
    assert_eq!((codex_rec.count(), rec.count()), (1, 1));
}

#[tokio::test]
async fn api_key_responses_tier_body_is_not_codex_normalized() {
    let (base, rec) = api_responses_mock().await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{base}/v1"
        [[models]]
        model = "gpt-5.5-codex"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (status, _, body) = h
        .post(
            "/v1/responses",
            json!({
                "model": "gpt-5.5-codex",
                "input": "hi",
                "stream": false,
                "store": true,
                "max_output_tokens": 77
            }),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["output"][0]["content"][0]["text"], "via api");
    let up = rec.last_body();
    assert_eq!(up["stream"], json!(false));
    assert_eq!(up["store"], json!(true));
    assert_eq!(up["max_output_tokens"], 77);
    assert!(up.get("instructions").is_none(), "{up}");
}

/// The Responses request a non-streaming client sends: everything Codex
/// refuses (`stream: false`, `store: true`, a token cap, no `instructions`).
fn non_streaming_client_request() -> serde_json::Value {
    json!({
        "model": "gpt-5.5-codex",
        "input": "hi",
        "stream": false,
        "store": true,
        "max_output_tokens": 64
    })
}

/// The API tier gets the client's body as sent: no Codex rules leak into it.
fn assert_client_body_unchanged(up: &serde_json::Value) {
    assert_eq!(up["stream"], json!(false), "{up}");
    assert_eq!(up["store"], json!(true), "{up}");
    assert_eq!(up["max_output_tokens"], 64, "{up}");
    assert_eq!(up["input"], "hi", "{up}");
    assert!(up.get("instructions").is_none(), "{up}");
    assert!(up.get("include").is_none(), "{up}");
}

fn lock_kind(h: &Harness, key: &str) -> Option<LockKind> {
    h.router.locks().get(key, h.router.now()).map(|l| l.kind)
}

#[tokio::test]
async fn codex_failover_to_api_tier_preserves_unnormalized_client_body() {
    let (codex, codex_rec) = codex_mock_replying(|| {
        json_resp(
            429,
            json!({"error": {
                "type": "usage_limit_reached",
                "message": "The usage limit has been reached",
                "resets_in_seconds": 3600
            }}),
        )
    })
    .await;
    let (api, api_rec) = api_responses_mock().await;
    let h = codex_then_api_harness(&codex, &api);
    let (status, hd, body) = h
        .post("/v1/responses", non_streaming_client_request())
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(content_type(&hd).starts_with("application/json"), "{hd:?}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["output"][0]["content"][0]["text"], "via api");

    // Codex got the normalized body on the same request...
    assert_eq!(codex_rec.count(), 1);
    let up = codex_rec.last_body();
    assert_normalized(&up);
    assert_eq!(up["instructions"], "");
    // ...and the API tier the client's body, untouched.
    assert_eq!(api_rec.count(), 1);
    assert_client_body_unchanged(&api_rec.last_body());
    // The usage limit locks the Codex account until its reset.
    assert_eq!(lock_kind(&h, "acct:cx"), Some(LockKind::Hard));
}

/// Codex SSE that fails before any output: HTTP 200, then `response.failed`.
fn codex_failed_before_output_sse() -> String {
    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_codex\",\"status\":\"in_progress\",\"output\":[]}}\n\n\
event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_codex\",\"status\":\"failed\",\"output\":[],\"error\":{\"code\":\"server_error\",\"message\":\"The model failed to generate a response.\"}}}\n\n"
        .to_string()
}

#[tokio::test]
async fn codex_response_failed_before_output_fails_over_and_never_returns_200() {
    // Two tiers: the failure is caught before commit and the API tier answers.
    let (codex, codex_rec) = codex_mock_replying(|| sse(codex_failed_before_output_sse())).await;
    let (api, api_rec) = api_responses_mock().await;
    let h = codex_then_api_harness(&codex, &api);
    let (status, _, body) = h
        .post("/v1/responses", non_streaming_client_request())
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["output"][0]["content"][0]["text"], "via api");
    assert_eq!(codex_rec.count(), 1);
    assert_normalized(&codex_rec.last_body());
    assert_eq!(api_rec.count(), 1);
    assert_client_body_unchanged(&api_rec.last_body());
    // A server error is short-lived: a transient lock, not a hard one.
    assert_eq!(lock_kind(&h, "acct:cx"), Some(LockKind::Transient));

    // Codex alone: the client gets an error, never a 200 with empty output.
    let (codex, _) = codex_mock_replying(|| sse(codex_failed_before_output_sse())).await;
    let h = codex_harness(&codex);
    let (status, _, body) = h
        .post("/v1/responses", non_streaming_client_request())
        .await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_ne!(status, 200, "{text}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v["error"].is_object(), "{text}");
    assert_eq!(lock_kind(&h, "acct:cx"), Some(LockKind::Transient));
}

#[tokio::test]
async fn codex_error_after_text_delta_fails_over_never_a_partial_200() {
    let (codex, codex_rec) = codex_mock_replying(|| {
        sse(
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_codex\",\"status\":\"in_progress\",\"output\":[]}}\n\n\
event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[]}}\n\n\
event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"partial answ\"}\n\n\
event: error\ndata: {\"type\":\"error\",\"code\":\"server_error\",\"message\":\"stream interrupted\"}\n\n",
        )
    })
    .await;
    let (api, api_rec) = api_responses_mock().await;
    let h = codex_then_api_harness(&codex, &api);
    let (status, hd, body) = h
        .post("/v1/responses", non_streaming_client_request())
        .await;
    let text = String::from_utf8_lossy(&body).to_string();
    // Output had started upstream, but a non-streaming client had not seen
    // any of it: the request fails over to the API tier...
    assert_eq!(codex_rec.count(), 1);
    assert_eq!(api_rec.count(), 1);
    assert_eq!(status, 200, "{text}");
    assert!(content_type(&hd).starts_with("application/json"), "{hd:?}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["output"][0]["content"][0]["text"], "via api", "{text}");
    // ...never answering Codex's partial output.
    assert!(!text.contains("partial answ"), "{text}");
    assert_eq!(lock_kind(&h, "acct:cx"), Some(LockKind::Transient));
}

// ------------------------------------------- Anthropic terse OAuth 429 -> ACP

/// What Anthropic answers a raw HTTP OAuth call it refuses at the transport.
fn terse_429_body() -> serde_json::Value {
    json!({"type": "error", "error": {"type": "rate_limit_error", "message": "Error"}})
}

/// A mock Anthropic `/v1/messages` that answers every call with a terse 429,
/// plus `extra` headers (such as a rejected unified status).
async fn anthropic_terse_429_mock(extra: Vec<(&'static str, String)>) -> (String, Recorder) {
    let rec = Recorder::default();
    let extra = Arc::new(extra);
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                let extra = extra.clone();
                async move {
                    rec.record(&h, &b);
                    let mut r = json_resp(429, terse_429_body());
                    for (k, v) in extra.iter() {
                        r.headers_mut().insert(*k, v.parse().unwrap());
                    }
                    r
                }
            }
        }),
    );
    (spawn(app).await, rec)
}

/// An Anthropic Messages API provider that answers every call with JSON text.
async fn anthropic_api_mock() -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    json_resp(
                        200,
                        json!({
                            "id": "msg_api",
                            "type": "message",
                            "role": "assistant",
                            "model": "claude-haiku-5-5",
                            "content": [{"type": "text", "text": "via api"}],
                            "stop_reason": "end_turn",
                            "usage": {"input_tokens": 3, "output_tokens": 2}
                        }),
                    )
                }
            }
        }),
    );
    (spawn(app).await, rec)
}

#[derive(Clone, Copy)]
enum AcpReply {
    Text,
    /// On this account: some text, then a rate limit failing the turn (the
    /// harness's limit notice streams before its error). Others: `Text`.
    RateLimitedAfterTextOn(&'static str),
    QuotaExhausted,
    Transient,
    ClientError,
    Unsupported,
    /// Never answers.
    Hang,
    /// Some text, then a stop reaches the router (its stopping mark is set)
    /// and the harness dies with it.
    DiesWhileStopping,
}

/// Harness backend that records which accounts it served and answers as told.
#[derive(Clone)]
struct AcpBackend {
    reply: Arc<Mutex<AcpReply>>,
    calls: Arc<Mutex<Vec<String>>>,
    /// The router's shutdown marks, for [`AcpReply::DiesWhileStopping`].
    shutdown: Arc<std::sync::OnceLock<pill_router_core::shutdown::ShutdownFlag>>,
    /// Runs on every call.
    on_call: Arc<Mutex<Option<OnCall>>>,
}

type OnCall = Box<dyn Fn() + Send>;

impl AcpBackend {
    fn new(reply: AcpReply) -> Self {
        Self {
            reply: Arc::new(Mutex::new(reply)),
            calls: Arc::default(),
            shutdown: Arc::default(),
            on_call: Arc::default(),
        }
    }

    fn set_reply(&self, reply: AcpReply) {
        *self.reply.lock().unwrap() = reply;
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl SubscriptionBackend for AcpBackend {
    async fn execute(
        &self,
        account: &AccountConfig,
        req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        assert_eq!(req.model, "claude-haiku-5-5");
        self.calls.lock().unwrap().push(account.id.clone());
        if let Some(f) = &*self.on_call.lock().unwrap() {
            f();
        }
        let reply = *self.reply.lock().unwrap();
        match reply {
            AcpReply::RateLimitedAfterTextOn(id) if account.id == id => {
                let evs: Vec<Result<StreamEvent, ExecError>> = vec![
                    Ok(StreamEvent::MessageStart {
                        id: None,
                        model: None,
                    }),
                    Ok(StreamEvent::TextDelta {
                        text: "You've hit your limit".into(),
                    }),
                    Err(ExecError::RateLimited { retry_at: None }),
                ];
                Ok(futures::stream::iter(evs).boxed())
            }
            AcpReply::DiesWhileStopping => {
                self.shutdown
                    .get()
                    .expect("shutdown marks wired")
                    .mark_stopping();
                let evs: Vec<Result<StreamEvent, ExecError>> = vec![
                    Ok(StreamEvent::MessageStart {
                        id: None,
                        model: None,
                    }),
                    Ok(StreamEvent::TextDelta {
                        text: "half".into(),
                    }),
                    // How the ACP backend maps a harness that died mid-turn.
                    Ok(StreamEvent::Error {
                        kind: pill_router_proxy::ErrorKind::Transient,
                        message: "harness exited".into(),
                    }),
                ];
                Ok(futures::stream::iter(evs).boxed())
            }
            AcpReply::Hang => std::future::pending().await,
            AcpReply::QuotaExhausted => Err(ExecError::QuotaExhausted { reset_at: None }),
            AcpReply::Transient => Err(ExecError::Transient("harness overloaded".into())),
            AcpReply::ClientError => Err(ExecError::Client("unsupported shape".into())),
            AcpReply::Unsupported => Err(ExecError::Unsupported("harness declined".into())),
            AcpReply::Text | AcpReply::RateLimitedAfterTextOn(_) => {
                let evs: Vec<Result<StreamEvent, ExecError>> = vec![
                    Ok(StreamEvent::MessageStart {
                        id: None,
                        model: None,
                    }),
                    Ok(StreamEvent::TextDelta {
                        text: format!("via acp {}", account.id),
                    }),
                    Ok(StreamEvent::Usage {
                        usage: Usage {
                            input_tokens: 4,
                            output_tokens: 3,
                            ..Default::default()
                        },
                    }),
                    Ok(StreamEvent::Stop {
                        reason: "end_turn".into(),
                    }),
                ];
                Ok(futures::stream::iter(evs).boxed())
            }
        }
    }
}

/// `claude-haiku-5-5` on HTTP OAuth account `cc`, then optionally an ACP-only
/// Claude account `cc2`, then optionally an Anthropic API provider tier.
fn claude_oauth_harness(
    anthropic_base: &str,
    second_acp_account: bool,
    api_base: Option<&str>,
    backend: Option<AcpBackend>,
) -> Harness {
    claude_oauth_harness_at(anthropic_base, second_acp_account, api_base, backend, None)
}

/// [`claude_oauth_harness`] on `clock` (the system clock when `None`).
fn claude_oauth_harness_at(
    anthropic_base: &str,
    second_acp_account: bool,
    api_base: Option<&str>,
    backend: Option<AcpBackend>,
    clock: Option<SharedClock>,
) -> Harness {
    let mut toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{anthropic_base}"
        [[accounts]]
        id = "cc"
        provider = "claude_code"
        http_oauth_enabled = true
        "#
    );
    if second_acp_account {
        toml.push_str(
            r#"
        [[accounts]]
        id = "cc2"
        provider = "claude_code"
        "#,
        );
    }
    if let Some(api) = api_base {
        toml.push_str(&format!(
            r#"
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{api}"
        "#
        ));
    }
    toml.push_str(
        r#"
        [[models]]
        model = "claude-haiku-5-5"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "claude_code" }
        "#,
    );
    if api_base.is_some() {
        toml.push_str(
            r#"
        [[models.tiers]]
        target = { kind = "api_provider_pool", providers = ["an"] }
        "#,
        );
    }
    let h = Harness::with(
        &toml,
        HarnessOpts {
            backend: backend.map(|b| Arc::new(b) as Arc<dyn SubscriptionBackend>),
            clock,
        },
    );
    h.db.upsert_account("cc", SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    h.db.set_account_credential(&h.vault, "cc", &cred().to_secret(), None)
        .unwrap();
    h
}

fn haiku_request(stream: bool) -> serde_json::Value {
    json!({
        "model": "claude-haiku-5-5",
        "max_tokens": 16,
        "stream": stream,
        "messages": [{"role": "user", "content": "recall"}]
    })
}

#[tokio::test]
async fn terse_oauth_429_falls_back_to_acp_on_the_same_account_unlocked() {
    let (anthropic, oauth_rec) = anthropic_terse_429_mock(Vec::new()).await;
    let backend = AcpBackend::new(AcpReply::Text);
    let h = claude_oauth_harness(&anthropic, false, None, Some(backend.clone()));

    // Non-streaming client: Anthropic JSON from the harness.
    let (status, hd, body) = h.post("/v1/messages", haiku_request(false)).await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 200, "{text}");
    assert!(content_type(&hd).starts_with("application/json"), "{hd:?}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["type"], "message", "{text}");
    assert_eq!(v["content"][0]["text"], "via acp cc", "{text}");

    // Streaming client: Anthropic SSE from the harness. Forget the refusal
    // first so this request takes the HTTP OAuth path again.
    h.state.terse_oauth_memo.evict("cc", "claude-haiku-5-5");
    let (status, hd, body) = h.post("/v1/messages", haiku_request(true)).await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 200, "{text}");
    assert!(content_type(&hd).starts_with("text/event-stream"), "{hd:?}");
    assert!(text.contains("via acp cc"), "{text}");
    assert!(!text.contains("rate_limit_error"), "{text}");

    // A translated client (Chat Completions): the raw upstream 429 is still
    // recognised and the harness reply comes back in the client's dialect.
    h.state.terse_oauth_memo.evict("cc", "claude-haiku-5-5");
    let (status, hd, body) = h
        .post(
            "/v1/chat/completions",
            json!({
                "model": "claude-haiku-5-5",
                "messages": [{"role": "user", "content": "recall"}]
            }),
        )
        .await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 200, "{text}");
    assert!(content_type(&hd).starts_with("application/json"), "{hd:?}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        v["choices"][0]["message"]["content"], "via acp cc",
        "{text}"
    );

    // Each request tried HTTP OAuth once, then the harness on the same account.
    assert_eq!(oauth_rec.count(), 3);
    assert_eq!(backend.calls(), ["cc", "cc", "cc"]);
    // Healthy quota: the account is never locked.
    assert_eq!(lock_kind(&h, "acct:cc"), None);
}

/// The fallback's warning names the calling client by its product token,
/// and the running request's entry follows it from HTTP to the harness.
#[tokio::test]
async fn the_terse_429_fallback_names_its_caller_and_moves_to_the_harness() {
    let (anthropic, _) = anthropic_terse_429_mock(Vec::new()).await;
    let backend = AcpBackend::new(AcpReply::Hang);
    let h = claude_oauth_harness(&anthropic, false, None, Some(backend.clone()));
    let (log, _guard) = LogCapture::start();
    let request = haiku_request(false);
    let headers = [("user-agent", "my-app/1.2 (ua-sentinel; arm64)")];
    let running = async {
        while backend.calls().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        h.state.inflight.running()
    };
    let running = tokio::select! {
        r = h.post_with("/v1/messages", request, &headers) => panic!("answered: {r:?}"),
        r = running => r,
        _ = tokio::time::sleep(std::time::Duration::from_secs(20)) => panic!("no fallback"),
    };
    assert_eq!(running.len(), 1);
    assert_eq!(
        running[0].target(),
        Some(("acct:cc".to_string(), pill_router_proxy::Transport::Harness))
    );
    let log = log.text();
    let warned: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("falling back to ACP harness backend"))
        .collect();
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(
        warned[0].contains(r#"client_product="my-app/1.2""#),
        "{}",
        warned[0]
    );
    assert!(!warned[0].contains("ua-sentinel"), "{}", warned[0]);
}

/// A harness that declines hands the account back to HTTP OAuth: the running
/// request's entry says so, after the terse-429 fallback (the 429 then ends
/// the attempt) and after the memo sent it to the harness first (HTTP OAuth
/// is tried next).
#[tokio::test]
async fn a_harness_decline_moves_the_entry_back_to_http() {
    for memo in [false, true] {
        for decline in [AcpReply::Unsupported, AcpReply::ClientError] {
            let (anthropic, oauth_rec) = anthropic_terse_429_mock(Vec::new()).await;
            let backend = AcpBackend::new(decline);
            let h = claude_oauth_harness(&anthropic, false, None, Some(backend.clone()));
            if memo {
                let now = h.router.now();
                h.state
                    .terse_oauth_memo
                    .record("cc", "claude-haiku-5-5", now);
            }
            // Taken while the harness has the request; it outlives it.
            let entry = Arc::new(Mutex::new(None));
            *backend.on_call.lock().unwrap() = Some({
                let (entry, inflight) = (entry.clone(), h.state.inflight.clone());
                Box::new(move || {
                    let running = inflight.running();
                    assert_eq!(running.len(), 1);
                    *entry.lock().unwrap() = Some((running[0].target(), running[0].clone()));
                })
            });
            let (status, _, _) = h.post("/v1/messages", haiku_request(false)).await;
            // A decline ends in the 429; a refused request in its own 400.
            let expected = match decline {
                AcpReply::ClientError => 400,
                _ => 503,
            };
            assert_eq!(status, expected, "memo: {memo}");
            assert_eq!((oauth_rec.count(), backend.calls().len()), (1, 1));
            let (during, entry) = entry.lock().unwrap().take().expect("the harness was asked");
            let on = |t| Some(("acct:cc".to_string(), t));
            assert_eq!(during, on(Transport::Harness), "memo: {memo}");
            assert_eq!(entry.target(), on(Transport::Http), "memo: {memo}");
        }
    }
}

#[tokio::test]
async fn rejected_unified_status_429_locks_hard_and_skips_acp_on_that_account() {
    let reset = (Utc::now() + Duration::hours(3)).timestamp().to_string();
    let (anthropic, oauth_rec) = anthropic_terse_429_mock(vec![
        ("anthropic-ratelimit-unified-status", "rejected".into()),
        ("anthropic-ratelimit-unified-reset", reset),
    ])
    .await;
    let backend = AcpBackend::new(AcpReply::Text);
    let h = claude_oauth_harness(&anthropic, true, None, Some(backend.clone()));
    let (status, _, body) = h.post("/v1/messages", haiku_request(false)).await;
    let text = String::from_utf8_lossy(&body).to_string();
    // Failover moves on to the next account, which the harness serves.
    assert_eq!(status, 200, "{text}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["content"][0]["text"], "via acp cc2", "{text}");
    assert_eq!(oauth_rec.count(), 1);
    // The exhausted account never reached the harness and is hard-locked.
    assert_eq!(backend.calls(), ["cc2"]);
    assert_eq!(lock_kind(&h, "acct:cc"), Some(LockKind::Hard));
    assert_eq!(lock_kind(&h, "acct:cc2"), None);
    // One rejected reply counts once against the account's health, though
    // both its headers and its body locked the account.
    let failures = h.router.health().outcomes("cc");
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(!failures[0].ok);
}

#[tokio::test]
async fn terse_oauth_429_with_client_tools_skips_acp_and_fails_over() {
    let (anthropic, oauth_rec) = anthropic_terse_429_mock(Vec::new()).await;
    let (api, api_rec) = anthropic_api_mock().await;
    let backend = AcpBackend::new(AcpReply::Text);
    let h = claude_oauth_harness(&anthropic, false, Some(&api), Some(backend.clone()));
    let mut req = haiku_request(false);
    req["tools"] = json!([{
        "name": "lookup",
        "description": "Look something up.",
        "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}}
    }]);
    let (status, _, body) = h.post("/v1/messages", req).await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 200, "{text}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["content"][0]["text"], "via api", "{text}");
    assert_eq!(oauth_rec.count(), 1);
    assert_eq!(api_rec.count(), 1);
    // The harness cannot run client tools: it is never tried.
    assert!(backend.calls().is_empty());
    // A refusal of the request's shape, not of the account: never locked.
    assert_eq!(lock_kind(&h, "acct:cc"), None);
}

#[tokio::test]
async fn terse_oauth_429_without_a_backend_rejects_normally() {
    let (anthropic, oauth_rec) = anthropic_terse_429_mock(Vec::new()).await;
    let h = claude_oauth_harness(&anthropic, false, None, None);
    let (status, _, body) = h.post("/v1/messages", haiku_request(false)).await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 503, "{text}");
    assert_eq!(oauth_rec.count(), 1);
    assert_eq!(lock_kind(&h, "acct:cc"), Some(LockKind::Transient));
}

#[tokio::test]
async fn acp_fallback_failure_goes_through_backend_lock_handling() {
    for (reply, lock) in [
        (AcpReply::QuotaExhausted, LockKind::Hard),
        (AcpReply::Transient, LockKind::Transient),
    ] {
        let (anthropic, oauth_rec) = anthropic_terse_429_mock(Vec::new()).await;
        let (api, api_rec) = anthropic_api_mock().await;
        let backend = AcpBackend::new(reply);
        let h = claude_oauth_harness(&anthropic, false, Some(&api), Some(backend.clone()));
        let (status, _, body) = h.post("/v1/messages", haiku_request(false)).await;
        let text = String::from_utf8_lossy(&body).to_string();
        // The harness failure locks the account and failover reaches the API tier.
        assert_eq!(status, 200, "{text}");
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["content"][0]["text"], "via api", "{text}");
        assert_eq!(oauth_rec.count(), 1);
        assert_eq!(backend.calls(), ["cc"]);
        assert_eq!(api_rec.count(), 1);
        assert_eq!(lock_kind(&h, "acct:cc"), Some(lock));
        // The harness took over, so the 429 is recorded as a fallback once;
        // its failure is not remembered as a working bypass.
        assert_eq!(errors_of_kind(&h, "oauth_terse_429_fallback"), 1);
        assert!(!memo_active(&h));
    }
}

#[tokio::test]
async fn harness_client_error_on_fallback_keeps_failover_going() {
    let (anthropic, oauth_rec) = anthropic_terse_429_mock(Vec::new()).await;
    let (api, api_rec) = anthropic_api_mock().await;
    let backend = AcpBackend::new(AcpReply::ClientError);
    let h = claude_oauth_harness(&anthropic, false, Some(&api), Some(backend.clone()));
    let (status, _, body) = h.post("/v1/messages", haiku_request(false)).await;
    let text = String::from_utf8_lossy(&body).to_string();
    // Not the harness's 400 while the API tier can answer. The request is at
    // fault, not the account: no lock.
    assert_eq!(status, 200, "{text}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["content"][0]["text"], "via api", "{text}");
    assert_eq!(oauth_rec.count(), 1);
    assert_eq!(backend.calls(), ["cc"]);
    assert_eq!(api_rec.count(), 1);
    assert_eq!(lock_kind(&h, "acct:cc"), None);
}

// ------------------------------------------ a refusal that comes late

/// The router of a harness, filled in once it is built.
type RouterSlot = Arc<std::sync::OnceLock<Arc<ModelPoolRouter>>>;

/// While the request runs, a poll reads both windows of `id` at `used`%.
fn read_meanwhile(router: &RouterSlot, id: &str, provider: SubscriptionProvider, used: f64) {
    let router = router.get().unwrap();
    let now = router.now();
    let mut q = AccountQuota::new(id, provider, now);
    for kind in [BucketKind::FiveHour, BucketKind::SevenDay] {
        let resets_at = Some(now + Duration::days(1));
        let mut b = QuotaBucket::new(BucketKey::new(kind), used, resets_at);
        b.mark_read(now);
        q.upsert_bucket(b);
    }
    router.quotas().upsert(q);
}

/// A reset came between a request and its refusal: the request moves on, the
/// account stays free. When the reading since shows no room it is locked.
#[tokio::test]
async fn a_refusal_from_before_a_fresh_reading_moves_on_without_a_lock() {
    // Claude, refused in its rate-limit headers.
    for (used, lock) in [(5.0, None), (99.0, Some(LockKind::Hard))] {
        let slot = RouterSlot::default();
        let app = Router::new().route(
            "/v1/messages",
            post({
                let slot = slot.clone();
                move || async move {
                    read_meanwhile(&slot, "cc", SubscriptionProvider::ClaudeCode, used);
                    let mut r = json_resp(429, terse_429_body());
                    for (k, v) in [
                        ("status", "rejected"),
                        ("representative-claim", "seven_day"),
                    ] {
                        let k = format!("anthropic-ratelimit-unified-{k}");
                        let k: axum::http::HeaderName = k.parse().unwrap();
                        r.headers_mut().insert(k, v.parse().unwrap());
                    }
                    r
                }
            }),
        );
        let (api, api_rec) = anthropic_api_mock().await;
        let h = claude_oauth_harness(&spawn(app).await, false, Some(&api), None);
        let _ = slot.set(h.router.clone());
        let (status, _, _) = h.post("/v1/messages", haiku_request(false)).await;
        assert_eq!((status.as_u16(), api_rec.count()), (200, 1), "{used}%");
        assert_eq!(lock_kind(&h, "acct:cc"), lock, "headers, {used}%");
    }
    // Codex, refused in the body alone.
    for (used, lock) in [(5.0, None), (99.0, Some(LockKind::Hard))] {
        let slot = RouterSlot::default();
        let (codex, _) = codex_mock_replying({
            let slot = slot.clone();
            move || {
                read_meanwhile(&slot, "cx", SubscriptionProvider::Codex, used);
                let error = json!({"type": "usage_limit_reached", "message": "limit"});
                json_resp(429, json!({ "error": error }))
            }
        })
        .await;
        let (api, api_rec) = api_responses_mock().await;
        let h = codex_then_api_harness(&codex, &api);
        let _ = slot.set(h.router.clone());
        let request = non_streaming_client_request();
        let (status, _, _) = h.post("/v1/responses", request).await;
        assert_eq!((status.as_u16(), api_rec.count()), (200, 1), "{used}%");
        assert_eq!(lock_kind(&h, "acct:cx"), lock, "body, {used}%");
    }
}

/// The same from a harness, whose turns can run for minutes.
#[tokio::test]
async fn a_late_harness_refusal_moves_on_without_a_lock() {
    struct Slow(RouterSlot, f64);
    #[async_trait]
    impl SubscriptionBackend for Slow {
        async fn execute(
            &self,
            account: &AccountConfig,
            _req: &CanonicalRequest,
            _ctx: &ExecContext,
        ) -> Result<CanonicalStream, ExecError> {
            read_meanwhile(&self.0, &account.id, account.provider, self.1);
            Err(ExecError::QuotaExhausted { reset_at: None })
        }
    }
    const TOML: &str = r#"
        [[accounts]]
        id = "cc"
        provider = "claude_code"
        [[models]]
        model = "claude-haiku-5-5"
        [[models.tiers]]
        target = { kind = "subscription_pool", provider = "claude_code" }
    "#;
    for (used, lock) in [(5.0, None), (99.0, Some(LockKind::Hard))] {
        let slot = RouterSlot::default();
        let opts = HarnessOpts {
            backend: Some(Arc::new(Slow(slot.clone(), used))),
            clock: None,
        };
        let h = Harness::with(TOML, opts);
        let _ = slot.set(h.router.clone());
        let (status, _, _) = h.post("/v1/messages", haiku_request(false)).await;
        assert_eq!(status, 503, "{used}%");
        assert_eq!(lock_kind(&h, "acct:cc"), lock, "{used}%");
    }
}

// ------------------------------------- terse 429 fallback polish (N2, N3, N4)

/// A normal Anthropic JSON reply from HTTP OAuth.
fn oauth_ok_body() -> serde_json::Value {
    json!({
        "id": "msg_oauth",
        "type": "message",
        "role": "assistant",
        "model": "claude-haiku-5-5",
        "content": [{"type": "text", "text": "via oauth"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 3, "output_tokens": 2}
    })
}

/// A mock Anthropic `/v1/messages` for HTTP OAuth: a terse 429 for tool-less
/// requests while the returned flag is false, a normal JSON reply once it is
/// set. Requests with client tools are always served, as Anthropic does while
/// it refuses tool-less ones.
async fn anthropic_oauth_switch_mock() -> (String, Recorder, Arc<AtomicBool>) {
    let rec = Recorder::default();
    let ok = Arc::new(AtomicBool::new(false));
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            let ok = ok.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                let ok = ok.load(Ordering::SeqCst);
                async move {
                    rec.record(&h, &b);
                    let tools = serde_json::from_slice::<serde_json::Value>(&b)
                        .is_ok_and(|v| v.get("tools").is_some());
                    if !ok && !tools {
                        return json_resp(429, terse_429_body());
                    }
                    json_resp(200, oauth_ok_body())
                }
            }
        }),
    );
    (spawn(app).await, rec, ok)
}

/// A mock Anthropic `/v1/messages` for HTTP OAuth that serves every request,
/// each only once the test adds a permit to the returned gate. It sends on
/// the returned channel as each request arrives.
async fn anthropic_oauth_gated_mock() -> (String, Arc<Semaphore>, mpsc::UnboundedReceiver<()>) {
    let gate = Arc::new(Semaphore::new(0));
    let (arrived_tx, arrived_rx) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let gate = gate.clone();
            move |_: Bytes| {
                let gate = gate.clone();
                let arrived = arrived_tx.clone();
                async move {
                    let _ = arrived.send(());
                    gate.acquire().await.unwrap().forget();
                    json_resp(200, oauth_ok_body())
                }
            }
        }),
    );
    (spawn(app).await, gate, arrived_rx)
}

fn errors(h: &Harness) -> Vec<ErrorEvent> {
    h.db.recent_errors(100).unwrap()
}

fn errors_of_kind(h: &Harness, kind: &str) -> usize {
    errors(h).iter().filter(|e| e.kind == kind).count()
}

fn memo_active(h: &Harness) -> bool {
    h.state
        .terse_oauth_memo
        .is_active("cc", "claude-haiku-5-5", h.router.now())
}

fn with_tools(mut req: serde_json::Value) -> serde_json::Value {
    req["tools"] = json!([{
        "name": "lookup",
        "description": "Look something up.",
        "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}}
    }]);
    req
}

async fn reply_text(h: &Harness, req: serde_json::Value) -> String {
    let (status, _, body) = h.post("/v1/messages", req).await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 200, "{text}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    v["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn terse_oauth_429_harness_unsupported_locks_and_fails_over() {
    let (anthropic, oauth_rec) = anthropic_terse_429_mock(Vec::new()).await;
    let (api, api_rec) = anthropic_api_mock().await;
    let backend = AcpBackend::new(AcpReply::Unsupported);
    let h = claude_oauth_harness(&anthropic, true, Some(&api), Some(backend.clone()));
    assert_eq!(reply_text(&h, haiku_request(false)).await, "via api");
    assert_eq!(oauth_rec.count(), 1);
    // `cc` fell back to the harness, which declined; ACP-only `cc2` was
    // declined directly.
    assert_eq!(backend.calls(), ["cc", "cc2"]);
    assert_eq!(api_rec.count(), 1);
    // The fallback's decline is the original 429: a brief lock on `cc`. A
    // direct harness decline still skips its account unlocked.
    assert_eq!(lock_kind(&h, "acct:cc"), Some(LockKind::Transient));
    assert_eq!(lock_kind(&h, "acct:cc2"), None);
    assert!(!memo_active(&h));
    // The 429 is recorded once, as a rejection, never as a fallback.
    let cc: Vec<_> = errors(&h)
        .into_iter()
        .filter(|e| e.target.as_deref() == Some("acct:cc"))
        .collect();
    assert_eq!(cc.len(), 1, "{cc:?}");
    assert_eq!(cc[0].kind, "transient", "{cc:?}");
    assert_eq!(cc[0].status, Some(429), "{cc:?}");
    assert_eq!(errors_of_kind(&h, "oauth_terse_429_fallback"), 0);
}

#[tokio::test]
async fn harness_client_error_on_fallback_records_the_429_once() {
    let (anthropic, _) = anthropic_terse_429_mock(Vec::new()).await;
    let (api, _) = anthropic_api_mock().await;
    let backend = AcpBackend::new(AcpReply::ClientError);
    let h = claude_oauth_harness(&anthropic, false, Some(&api), Some(backend.clone()));
    assert_eq!(reply_text(&h, haiku_request(false)).await, "via api");
    let cc: Vec<_> = errors(&h)
        .into_iter()
        .filter(|e| e.target.as_deref() == Some("acct:cc"))
        .collect();
    assert_eq!(cc.len(), 1, "{cc:?}");
    assert_eq!(cc[0].kind, "oauth_terse_429_unfallbackable", "{cc:?}");
    assert_eq!(cc[0].status, Some(429), "{cc:?}");
    assert_eq!(errors_of_kind(&h, "oauth_terse_429_fallback"), 0);
    assert!(!memo_active(&h));
}

#[tokio::test]
async fn terse_oauth_429_fallback_records_a_visible_error_without_locking() {
    let (anthropic, _) = anthropic_terse_429_mock(Vec::new()).await;
    let backend = AcpBackend::new(AcpReply::Text);
    let h = claude_oauth_harness(&anthropic, false, None, Some(backend.clone()));
    assert_eq!(reply_text(&h, haiku_request(false)).await, "via acp cc");
    assert_eq!(lock_kind(&h, "acct:cc"), None);
    let errs = errors(&h);
    assert_eq!(errs.len(), 1, "{errs:?}");
    let e = &errs[0];
    assert_eq!(e.kind, "oauth_terse_429_fallback");
    assert_eq!(e.status, Some(429));
    assert_eq!(e.target.as_deref(), Some("acct:cc"));
    assert_eq!(e.model.as_deref(), Some("claude-haiku-5-5"));
    assert_eq!(e.provenance, ErrorProvenance::Upstream);
    assert!(memo_active(&h));
}

#[tokio::test]
async fn terse_429_memo_sends_tool_less_requests_to_the_harness_until_it_expires() {
    let t0 = Utc::now();
    let clock = ManualClock::new(t0);
    let (anthropic, oauth_rec, ok) = anthropic_oauth_switch_mock().await;
    let backend = AcpBackend::new(AcpReply::Text);
    let h = claude_oauth_harness_at(
        &anthropic,
        false,
        None,
        Some(backend.clone()),
        Some(Arc::new(clock.clone())),
    );

    assert_eq!(reply_text(&h, haiku_request(false)).await, "via acp cc");
    assert_eq!((oauth_rec.count(), backend.calls().len()), (1, 1));
    assert!(memo_active(&h));

    // Within the 15 minutes: straight to the harness, streaming or not.
    let (status, _, body) = h.post("/v1/messages", haiku_request(true)).await;
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&body).contains("via acp cc"));
    assert_eq!((oauth_rec.count(), backend.calls().len()), (1, 2));
    clock.set(t0 + Duration::seconds(899));
    assert_eq!(reply_text(&h, haiku_request(false)).await, "via acp cc");
    assert_eq!((oauth_rec.count(), backend.calls().len()), (1, 3));
    // A bypass never extends the memory or records another fallback.
    assert_eq!(errors_of_kind(&h, "oauth_terse_429_fallback"), 1);

    // Past it: HTTP OAuth is tried again (still refused, so remembered again).
    clock.set(t0 + Duration::seconds(901));
    assert_eq!(reply_text(&h, haiku_request(false)).await, "via acp cc");
    assert_eq!((oauth_rec.count(), backend.calls().len()), (2, 4));
    assert!(memo_active(&h));
    assert_eq!(errors_of_kind(&h, "oauth_terse_429_fallback"), 2);

    // Past it again with HTTP OAuth working: served there, memory cleared.
    ok.store(true, Ordering::SeqCst);
    clock.set(t0 + Duration::seconds(1802));
    assert_eq!(reply_text(&h, haiku_request(false)).await, "via oauth");
    assert_eq!((oauth_rec.count(), backend.calls().len()), (3, 4));
    assert!(h.state.terse_oauth_memo.is_empty());
    assert_eq!(lock_kind(&h, "acct:cc"), None);
}

#[tokio::test]
async fn tool_request_http_oauth_success_keeps_the_terse_429_memo() {
    let t0 = Utc::now();
    let clock = ManualClock::new(t0);
    let (anthropic, oauth_rec, ok) = anthropic_oauth_switch_mock().await;
    let backend = AcpBackend::new(AcpReply::Text);
    let h = claude_oauth_harness_at(
        &anthropic,
        false,
        None,
        Some(backend.clone()),
        Some(Arc::new(clock.clone())),
    );
    assert_eq!(reply_text(&h, haiku_request(false)).await, "via acp cc");
    assert_eq!((oauth_rec.count(), backend.calls().len()), (1, 1));
    assert!(memo_active(&h));

    // Anthropic still refuses tool-less HTTP OAuth but serves requests with
    // client tools there: they use HTTP OAuth, memo or not, and leave the
    // memory alone, so the next tool-less request still skips the refused
    // HTTP round trip.
    for _ in 0..2 {
        assert_eq!(
            reply_text(&h, with_tools(haiku_request(false))).await,
            "via oauth"
        );
        assert!(memo_active(&h));
        assert_eq!(reply_text(&h, haiku_request(false)).await, "via acp cc");
    }
    assert_eq!((oauth_rec.count(), backend.calls().len()), (3, 3));
    // No further refusal was paid for or recorded, and nothing was locked.
    let errs = errors(&h);
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].kind, "oauth_terse_429_fallback");
    assert_eq!(lock_kind(&h, "acct:cc"), None);

    // Once the memory lapses and HTTP OAuth serves tool-less requests again,
    // they stay there.
    ok.store(true, Ordering::SeqCst);
    clock.set(t0 + Duration::seconds(901));
    assert_eq!(reply_text(&h, haiku_request(false)).await, "via oauth");
    assert!(h.state.terse_oauth_memo.is_empty());
    assert_eq!(reply_text(&h, haiku_request(false)).await, "via oauth");
    assert_eq!((oauth_rec.count(), backend.calls().len()), (5, 3));
    assert_eq!(errors_of_kind(&h, "oauth_terse_429_fallback"), 1);
}

#[tokio::test]
async fn http_oauth_success_clears_the_memo_only_for_tool_less_requests() {
    for tools in [false, true] {
        let (anthropic, gate, mut arrived) = anthropic_oauth_gated_mock().await;
        let backend = AcpBackend::new(AcpReply::Text);
        let h = claude_oauth_harness(&anthropic, false, None, Some(backend.clone()));
        let req = if tools {
            with_tools(haiku_request(false))
        } else {
            haiku_request(false)
        };
        // A terse 429 is remembered while this request is on HTTP OAuth, so
        // only the success itself can clear the memory.
        let (text, ()) = tokio::join!(reply_text(&h, req), async {
            arrived.recv().await.unwrap();
            assert!(!memo_active(&h));
            h.state
                .terse_oauth_memo
                .record("cc", "claude-haiku-5-5", h.router.now());
            gate.add_permits(1);
        });
        assert_eq!(text, "via oauth");
        // A tool-less success proves HTTP OAuth serves what the memory
        // bypasses; a client-tools success does not.
        assert_eq!(memo_active(&h), tools, "tools: {tools}");
        assert!(backend.calls().is_empty(), "tools: {tools}");
    }
}

#[tokio::test]
async fn memoized_bypass_declined_by_the_harness_evicts_and_uses_http_oauth() {
    for (decline, lock) in [
        (AcpReply::Unsupported, Some(LockKind::Transient)),
        // The request is at fault, not the account.
        (AcpReply::ClientError, None),
    ] {
        // HTTP OAuth works again: it serves the request.
        let (anthropic, oauth_rec, ok) = anthropic_oauth_switch_mock().await;
        let backend = AcpBackend::new(AcpReply::Text);
        let h = claude_oauth_harness(&anthropic, false, None, Some(backend.clone()));
        assert_eq!(reply_text(&h, haiku_request(false)).await, "via acp cc");
        assert!(memo_active(&h));
        backend.set_reply(decline);
        ok.store(true, Ordering::SeqCst);
        assert_eq!(reply_text(&h, haiku_request(false)).await, "via oauth");
        assert_eq!((oauth_rec.count(), backend.calls().len()), (2, 2));
        assert!(!memo_active(&h));
        assert_eq!(lock_kind(&h, "acct:cc"), None);

        // HTTP OAuth still refused: the original 429 locks the account briefly
        // (after a decline) and failover moves on, without asking the harness
        // a second time.
        let (anthropic, oauth_rec, _) = anthropic_oauth_switch_mock().await;
        let (api, api_rec) = anthropic_api_mock().await;
        let backend = AcpBackend::new(AcpReply::Text);
        let h = claude_oauth_harness(&anthropic, false, Some(&api), Some(backend.clone()));
        assert_eq!(reply_text(&h, haiku_request(false)).await, "via acp cc");
        backend.set_reply(decline);
        assert_eq!(reply_text(&h, haiku_request(false)).await, "via api");
        assert_eq!((oauth_rec.count(), backend.calls().len()), (2, 2));
        assert_eq!(api_rec.count(), 1);
        assert!(!memo_active(&h));
        assert_eq!(lock_kind(&h, "acct:cc"), lock);
    }
}

/// The live failure: Anthropic refuses `cc`'s HTTP OAuth with a terse 429,
/// the harness on the same account streams its limit notice and then fails
/// the turn with a rate limit. A non-streaming client saw none of it, so the
/// request fails over to `cc2`; the harness fallback that failed is never
/// remembered as the way to reach `cc`.
#[tokio::test]
async fn terse_429_harness_rate_limit_after_text_fails_over_without_the_memo() {
    let (anthropic, oauth_rec) = anthropic_terse_429_mock(Vec::new()).await;
    let backend = AcpBackend::new(AcpReply::RateLimitedAfterTextOn("cc"));
    let h = claude_oauth_harness(&anthropic, true, None, Some(backend.clone()));
    let (status, _, body) = h.post("/v1/messages", haiku_request(false)).await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 200, "{text}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["content"][0]["text"], "via acp cc2", "{text}");
    assert!(!text.contains("hit your limit"), "{text}");
    assert_eq!(oauth_rec.count(), 1);
    assert_eq!(backend.calls(), ["cc", "cc2"]);
    assert!(h.state.terse_oauth_memo.is_empty());
    assert_eq!(lock_kind(&h, "acct:cc"), Some(LockKind::Transient));
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e.target.as_deref() == Some("acct:cc") && e.kind == "mid_stream_error"),
        "{errors:?}"
    );
    assert!(
        errors.iter().all(|e| !e.message.contains("None")),
        "{errors:?}"
    );
}

// ------------------- terse 429 on a request the harness cannot take over

/// Bearer token of pool account `id`.
fn pool_token(id: &str) -> String {
    format!("at-pool-{id}")
}

/// A mock Anthropic `/v1/messages` for a pool of HTTP OAuth accounts: each
/// call is answered by `reply(account, body, nth call overall)` and its
/// account recorded, in order.
async fn anthropic_pool_mock<F>(reply: F) -> (String, Arc<Mutex<Vec<String>>>)
where
    F: Fn(&str, &serde_json::Value, usize) -> Response + Send + Sync + 'static,
{
    let hits: Arc<Mutex<Vec<String>>> = Arc::default();
    let reply = Arc::new(reply);
    let app = Router::new().route(
        "/v1/messages",
        post({
            let hits = hits.clone();
            move |h: HeaderMap, b: Bytes| {
                let hits = hits.clone();
                let reply = reply.clone();
                async move {
                    let token = h["authorization"]
                        .to_str()
                        .unwrap()
                        .trim_start_matches("Bearer ")
                        .to_string();
                    let acct = token.trim_start_matches("at-pool-").to_string();
                    let body: serde_json::Value = serde_json::from_slice(&b).unwrap();
                    let n = {
                        let mut hits = hits.lock().unwrap();
                        hits.push(acct.clone());
                        hits.len() - 1
                    };
                    reply(&acct, &body, n)
                }
            }
        }),
    );
    (spawn(app).await, hits)
}

/// A terse 429 for requests carrying client tools, a normal reply otherwise.
fn refuse_tools(_: &str, body: &serde_json::Value, _: usize) -> Response {
    if body.get("tools").is_some() {
        json_resp(429, terse_429_body())
    } else {
        json_resp(200, oauth_ok_body())
    }
}

/// An Anthropic Messages API provider that answers every call with `status`.
async fn anthropic_api_status_mock(status: u16) -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    json_resp(
                        status,
                        json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
                    )
                }
            }
        }),
    );
    (spawn(app).await, rec)
}

/// `claude-haiku-5-5` on the HTTP OAuth Claude Code accounts `ids` (in that
/// priority order, each with its own token), then optionally an Anthropic
/// API provider tier `an`. The ACP harness is configured, as in production.
fn claude_oauth_pool_harness(
    anthropic_base: &str,
    ids: &[&str],
    api_base: Option<&str>,
) -> Harness {
    claude_oauth_pool_harness_with(anthropic_base, ids, api_base, false)
}

/// [`claude_oauth_pool_harness`], with PDFs verified for `claude-*` on
/// Claude Code accounts and on the API provider when `verify_pdf`.
fn claude_oauth_pool_harness_with(
    anthropic_base: &str,
    ids: &[&str],
    api_base: Option<&str>,
    verify_pdf: bool,
) -> Harness {
    let mut toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{anthropic_base}"
        "#
    );
    let pdf = r#"{ "claude-*" = ["text", "image", "pdf"] }"#;
    if verify_pdf {
        toml.push_str(&format!(
            r#"
        [subscriptions.claude_code]
        input_modalities = {pdf}
        "#
        ));
    }
    for id in ids {
        toml.push_str(&format!(
            r#"
        [[accounts]]
        id = "{id}"
        provider = "claude_code"
        http_oauth_enabled = true
        "#
        ));
    }
    if let Some(api) = api_base {
        toml.push_str(&format!(
            r#"
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{api}"
        "#
        ));
        if verify_pdf {
            toml.push_str(&format!("        input_modalities = {pdf}\n"));
        }
    }
    toml.push_str(
        r#"
        [[models]]
        model = "claude-haiku-5-5"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "claude_code" }
        "#,
    );
    if api_base.is_some() {
        toml.push_str(
            r#"
        [[models.tiers]]
        target = { kind = "api_provider_pool", providers = ["an"] }
        "#,
        );
    }
    let h = Harness::with(
        &toml,
        HarnessOpts {
            backend: Some(Arc::new(AcpBackend::new(AcpReply::Text)) as Arc<dyn SubscriptionBackend>),
            clock: None,
        },
    );
    for id in ids {
        h.db.upsert_account(id, SubscriptionProvider::ClaudeCode, "", "active")
            .unwrap();
        let cred = OAuthCredential {
            access_token: pool_token(id).into(),
            ..Default::default()
        };
        h.db.set_account_credential(&h.vault, id, &cred.to_secret(), None)
            .unwrap();
    }
    h
}

fn bound_account(h: &Harness, session: &str) -> Option<String> {
    h.router.affinity().peek(
        "claude-haiku-5-5",
        session,
        h.router.now(),
        Duration::hours(1),
    )
}

fn transient_streak(h: &Harness, key: &str) -> u32 {
    h.router.locks().transient_streak(key)
}

#[tokio::test]
async fn terse_oauth_429_with_client_tools_does_not_lock_or_fanout_and_returns_400() {
    let (anthropic, hits) = anthropic_pool_mock(refuse_tools).await;
    let h = claude_oauth_pool_harness(&anthropic, &["cc1", "cc2", "cc3"], None);

    // A warm Claude Code session on `cc1`.
    let (status, _, body) = h
        .post_with(
            "/v1/messages",
            haiku_request(false),
            &[("x-claude-code-session-id", "warm")],
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(bound_account(&h, "warm").as_deref(), Some("acct:cc1"));
    assert_eq!(*hits.lock().unwrap(), ["cc1"]);

    for n in 1..=5 {
        let (status, hd, body) = h
            .post_with(
                "/v1/messages",
                with_tools(haiku_request(false)),
                &[("x-claude-code-session-id", "tools-client")],
            )
            .await;
        let text = String::from_utf8_lossy(&body).to_string();
        assert_eq!(status, 400, "{text}");
        assert_eq!(hd["x-pill-router-error"], "oauth_terse_429_unsupported");
        assert_eq!(hd["x-should-retry"], "false");
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"]["type"], "invalid_request_error", "{text}");
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(msg.contains("`claude-haiku-5-5`"), "{msg}");
        assert!(msg.contains("client-side tools"), "{msg}");
        assert!(!msg.contains("429"), "{msg}");
        for id in ["cc1", "cc2", "cc3"] {
            assert!(!text.contains(id), "{text}");
        }

        // One HTTP OAuth call per request: no fanout to `cc2` or `cc3`.
        assert_eq!(hits.lock().unwrap().len(), 1 + n);
        assert!(hits.lock().unwrap()[1..].iter().all(|a| a == "cc1"));
        // No account locked, and no transient strike toward escalation.
        for key in ["acct:cc1", "acct:cc2", "acct:cc3"] {
            assert_eq!(lock_kind(&h, key), None, "{key} after {n}");
            assert_eq!(transient_streak(&h, key), 0, "{key} after {n}");
        }
        // One visible refusal per request, nothing else.
        let errs = errors(&h);
        assert_eq!(errs.len(), n, "{errs:?}");
        for e in &errs {
            assert_eq!(e.kind, "oauth_terse_429_unfallbackable", "{e:?}");
            assert_eq!(e.status, Some(429), "{e:?}");
            assert_eq!(e.provenance, ErrorProvenance::Upstream, "{e:?}");
            assert_eq!(e.target.as_deref(), Some("acct:cc1"), "{e:?}");
            assert_eq!(e.model.as_deref(), Some("claude-haiku-5-5"), "{e:?}");
        }
        assert_eq!(errors_of_kind(&h, "transient"), 0);
        assert_eq!(errors_of_kind(&h, "all_targets_failed"), 0);
    }

    // The warm session keeps its account and its next turn is served there.
    assert_eq!(bound_account(&h, "warm").as_deref(), Some("acct:cc1"));
    let (status, _, _) = h
        .post_with(
            "/v1/messages",
            haiku_request(false),
            &[("x-claude-code-session-id", "warm")],
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(hits.lock().unwrap().last().map(String::as_str), Some("cc1"));
    assert_eq!(bound_account(&h, "warm").as_deref(), Some("acct:cc1"));
}

#[tokio::test]
async fn terse_oauth_429_with_client_tools_fails_over_to_api_provider_without_locking_oauth() {
    let (anthropic, hits) = anthropic_pool_mock(refuse_tools).await;
    let (api, api_rec) = anthropic_api_mock().await;
    let h = claude_oauth_pool_harness(&anthropic, &["cc1", "cc2"], Some(&api));
    assert_eq!(
        reply_text(&h, with_tools(haiku_request(false))).await,
        "via api"
    );
    // `cc2` is skipped without a request.
    assert_eq!(*hits.lock().unwrap(), ["cc1"]);
    assert_eq!(api_rec.count(), 1);
    assert_eq!(lock_kind(&h, "acct:cc1"), None);
    assert_eq!(lock_kind(&h, "acct:cc2"), None);
    let errs = errors(&h);
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].kind, "oauth_terse_429_unfallbackable");
}

/// A terse 429 for requests carrying a `document` block, a normal reply otherwise.
fn refuse_documents(_: &str, body: &serde_json::Value, _: usize) -> Response {
    let has_doc = body["messages"].as_array().into_iter().flatten().any(|m| {
        m["content"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|b| b["type"] == "document")
    });
    if has_doc {
        json_resp(429, terse_429_body())
    } else {
        json_resp(200, oauth_ok_body())
    }
}

fn haiku_pdf_request() -> serde_json::Value {
    json!({
        "model": "claude-haiku-5-5",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": [
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0xLjQK"}},
            {"type": "text", "text": "summarize"}
        ]}]
    })
}

#[tokio::test]
async fn terse_oauth_429_on_a_media_request_does_not_lock_or_fanout_and_fails_over_to_api() {
    let (anthropic, hits) = anthropic_pool_mock(refuse_documents).await;
    let (api, api_rec) = anthropic_api_mock().await;
    let h = claude_oauth_pool_harness_with(&anthropic, &["cc1", "cc2"], Some(&api), true);
    let sent = haiku_pdf_request();
    // The harness would drop the PDF, so it never takes the turn: the API
    // provider serves it, with the document intact.
    assert_eq!(reply_text(&h, sent.clone()).await, "via api");
    assert_eq!(api_rec.count(), 1);
    assert_eq!(api_rec.last_body()["messages"], sent["messages"]);
    // `cc2` is skipped without a request.
    assert_eq!(*hits.lock().unwrap(), ["cc1"]);
    // No account locked, and no transient strike toward escalation.
    for key in ["acct:cc1", "acct:cc2"] {
        assert_eq!(lock_kind(&h, key), None, "{key}");
        assert_eq!(transient_streak(&h, key), 0, "{key}");
    }
    // One visible, unlocked refusal, nothing else.
    let errs = errors(&h);
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].kind, "oauth_terse_429_unfallbackable");
    assert_eq!(errs[0].target.as_deref(), Some("acct:cc1"));

    // Text traffic still reaches the Claude Code accounts.
    assert_eq!(reply_text(&h, haiku_request(false)).await, "via oauth");
    assert_eq!(*hits.lock().unwrap(), ["cc1", "cc1"]);
}

#[tokio::test]
async fn terse_oauth_429_with_client_tools_and_failing_api_provider_returns_503() {
    let (anthropic, hits) = anthropic_pool_mock(refuse_tools).await;
    let (api, api_rec) = anthropic_api_status_mock(503).await;
    let h = claude_oauth_pool_harness(&anthropic, &["cc1"], Some(&api));
    let (status, hd, body) = h
        .post("/v1/messages", with_tools(haiku_request(false)))
        .await;
    let text = String::from_utf8_lossy(&body).to_string();
    // The API provider may serve a retry: retryable, never the 400.
    assert_eq!(status, 503, "{text}");
    // The router's own every-target-failed 503, never the terse-429
    // refusal.
    assert_eq!(hd["x-pill-router-error"], "all_targets_failed", "{hd:?}");
    assert_eq!(*hits.lock().unwrap(), ["cc1"]);
    assert!(api_rec.count() >= 1);
    assert_eq!(lock_kind(&h, "acct:cc1"), None);
    assert_eq!(errors_of_kind(&h, "oauth_terse_429_unfallbackable"), 1);
}

/// The terse-429 row names the client behind it.
#[tokio::test]
async fn terse_oauth_429_row_names_the_client() {
    let (anthropic, _) = anthropic_pool_mock(refuse_tools).await;
    let (api, _) = anthropic_api_status_mock(503).await;
    let h = claude_oauth_pool_harness(&anthropic, &["cc1"], Some(&api));
    let (status, _, _) = h
        .post_with(
            "/v1/messages",
            with_tools(haiku_request(false)),
            &[
                ("user-agent", "claude-cli/2.1.0 (external, cli)"),
                ("x-claude-code-session-id", "conversation-key-3"),
            ],
        )
        .await;
    assert_eq!(status, 503);
    let errs = errors(&h);
    let terse: Vec<_> = errs
        .iter()
        .filter(|e| e.kind == "oauth_terse_429_unfallbackable")
        .collect();
    assert_eq!(terse.len(), 1, "{errs:?}");
    assert_eq!(terse[0].client, Some(ClientFamily::ClaudeCode));
    assert_eq!(terse[0].session_source, Some(SessionKeySource::Header));
    // Every row this request wrote names it the same way.
    for e in &errs {
        assert_eq!(e.client, Some(ClientFamily::ClaudeCode), "{e:?}");
    }
    assert!(!format!("{errs:?}").contains("conversation-key-3"));
}

#[tokio::test]
async fn terse_oauth_429_with_client_tools_and_skipped_api_provider_returns_503() {
    let (anthropic, hits) = anthropic_pool_mock(refuse_tools).await;
    let (api, api_rec) = anthropic_api_mock().await;
    let h = claude_oauth_pool_harness(&anthropic, &["cc1"], Some(&api));
    // The API provider is out for now: the plan skips it.
    let now = h.router.now();
    h.router.locks().observe_rejection(
        "api:an",
        LockKind::Transient,
        now,
        now + Duration::minutes(10),
        "overloaded",
    );
    let (status, hd, body) = h
        .post("/v1/messages", with_tools(haiku_request(false)))
        .await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 503, "{text}");
    // The router's own every-target-failed 503, never the terse-429
    // refusal.
    assert_eq!(hd["x-pill-router-error"], "all_targets_failed", "{hd:?}");
    assert_eq!(*hits.lock().unwrap(), ["cc1"]);
    assert_eq!(api_rec.count(), 0);
    assert_eq!(lock_kind(&h, "acct:cc1"), None);
    assert_eq!(errors_of_kind(&h, "oauth_terse_429_unfallbackable"), 1);
}

#[tokio::test]
async fn real_rate_limit_429_with_client_tools_still_locks_and_fails_over() {
    let descriptive = || {
        json_resp(
            429,
            json!({"type": "error", "error": {
                "type": "rate_limit_error",
                "message": "This request would exceed your account's rate limit. Please try again later."
            }}),
        )
    };
    let rejected = || {
        let mut r = json_resp(429, terse_429_body());
        let reset = (Utc::now() + Duration::hours(3)).timestamp().to_string();
        r.headers_mut().insert(
            "anthropic-ratelimit-unified-status",
            "rejected".parse().unwrap(),
        );
        r.headers_mut()
            .insert("anthropic-ratelimit-unified-reset", reset.parse().unwrap());
        r
    };
    for (name, limited) in [
        ("descriptive", descriptive as fn() -> Response),
        ("rejected", rejected),
    ] {
        let (anthropic, hits) = anthropic_pool_mock(move |acct, _, _| {
            if acct == "cc1" {
                limited()
            } else {
                json_resp(200, oauth_ok_body())
            }
        })
        .await;
        let h = claude_oauth_pool_harness(&anthropic, &["cc1", "cc2"], None);
        assert_eq!(
            reply_text(&h, with_tools(haiku_request(false))).await,
            "via oauth",
            "{name}"
        );
        assert_eq!(*hits.lock().unwrap(), ["cc1", "cc2"], "{name}");
        assert!(lock_kind(&h, "acct:cc1").is_some(), "{name}");
        assert_eq!(lock_kind(&h, "acct:cc2"), None, "{name}");
        assert_eq!(
            errors_of_kind(&h, "oauth_terse_429_unfallbackable"),
            0,
            "{name}"
        );
    }
}

// ------------------------------------------------- One tool call per turn

/// Codex HTTP OAuth: an Anthropic client's
/// `tool_choice.disable_parallel_tool_use: true` becomes
/// `parallel_tool_calls: false` in the translated Responses body, and the
/// Codex normalize keeps it (the backend accepts it; Codex CLI sends it).
#[tokio::test]
async fn codex_oauth_translation_keeps_one_call_per_turn() {
    let m = codex_mock().await;
    let h = codex_harness(&m.base);
    let (status, _, body) = h
        .post(
            "/v1/messages",
            json!({
                "model": "gpt-5.5-codex",
                "max_tokens": 50,
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [{"name": "f", "description": "d", "input_schema": {"type": "object"}}],
                "tool_choice": {"type": "any", "disable_parallel_tool_use": true}
            }),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let up = m.responses.last_body();
    assert_normalized(&up);
    assert_eq!(up["parallel_tool_calls"], json!(false), "{up}");
    assert_eq!(up["tool_choice"], json!("required"), "{up}");
}

/// Claude Code HTTP OAuth: a chat client's `parallel_tool_calls: false`
/// becomes `tool_choice.disable_parallel_tool_use: true` in the Anthropic
/// body, beside its forced tool.
#[tokio::test]
async fn claude_oauth_translation_keeps_one_call_per_turn() {
    let (base, rec) = claude_oauth_stream_only_mock().await;
    let toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{base}"
        [[accounts]]
        id = "cc"
        provider = "claude_code"
        http_oauth_enabled = true
        [[models]]
        model = "claude-opus-5-5"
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
            "/v1/chat/completions",
            json!({
                "model": "claude-opus-5-5",
                "messages": [{"role": "user", "content": "x"}],
                "tools": [{"type": "function", "function": {"name": "f", "description": "d",
                    "parameters": {"type": "object"}}}],
                "tool_choice": {"type": "function", "function": {"name": "f"}},
                "parallel_tool_calls": false
            }),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(rec.count(), 1);
    let up = rec.last_body();
    assert_eq!(
        up["tool_choice"],
        json!({"type": "tool", "name": "f", "disable_parallel_tool_use": true}),
        "{up}"
    );
    assert!(up.get("parallel_tool_calls").is_none(), "{up}");
}

/// A Claude Code account on the HTTP OAuth to harness fallback whose harness
/// dies with a stop: the drained non-streaming reply is the router's own
/// shutdown cut. It is answered with the shutdown's 503, never sent again
/// over HTTP OAuth and never judged as the account's 429.
#[tokio::test]
async fn a_harness_fallback_cut_by_a_stop_is_the_shutdown_503() {
    for memo in [true, false] {
        let (anthropic, oauth_rec) = anthropic_terse_429_mock(Vec::new()).await;
        let backend = AcpBackend::new(AcpReply::DiesWhileStopping);
        let h = claude_oauth_harness(&anthropic, false, None, Some(backend.clone()));
        backend.shutdown.set(h.state.shutdown.clone()).unwrap();
        if memo {
            // A recent terse 429: the harness is tried first.
            h.state
                .terse_oauth_memo
                .record("cc", "claude-haiku-5-5", h.state.router.now());
        }
        let (status, hd, body) = h.post("/v1/messages", haiku_request(false)).await;
        let text = String::from_utf8_lossy(&body).to_string();
        assert_eq!(status, 503, "memo={memo}: {text}");
        assert_eq!(hd["retry-after"], "1", "memo={memo}");
        assert_eq!(backend.calls(), ["cc"], "memo={memo}");
        // The memo path never reaches HTTP OAuth; the 429 path did once,
        // before the harness, and never again after it.
        assert_eq!(oauth_rec.count(), usize::from(!memo), "memo={memo}");
        let rows = h.db.recent_errors(20).unwrap();
        assert!(
            rows.iter()
                .all(|r| r.provenance != ErrorProvenance::Upstream),
            "memo={memo}: {rows:?}"
        );
        assert!(
            rows.iter().any(|r| r.kind == "shutdown_cut"),
            "memo={memo}: {rows:?}"
        );
        assert!(
            h.router.locks().get("acct:cc", h.router.now()).is_none(),
            "memo={memo}"
        );
    }
}
