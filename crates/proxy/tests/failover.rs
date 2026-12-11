//! Pre-commit peek failover, ordered failover and subscription backend failover.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use futures::StreamExt;
use pill_router_core::AccountConfig;
use pill_router_core::usage::ErrorProvenance;
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ErrorKind, ExecContext, ExecError, StreamEvent,
    SubscriptionBackend,
};
use serde_json::json;
use std::sync::Arc;

fn three_provider_config(a: &str, b: &str, c: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "a"
        dialect = "anthropic_messages"
        base_url = "{a}"
        priority = 0
        [api_providers.pricing]
        input_per_mtok = 3.0
        output_per_mtok = 15.0

        [[api_providers]]
        id = "b"
        dialect = "anthropic_messages"
        base_url = "{b}"
        priority = 1

        [[api_providers]]
        id = "c"
        dialect = "anthropic_messages"
        base_url = "{c}"

        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["a", "b"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["c"] }}
        "#
    )
}

#[tokio::test]
async fn empty_stream_and_sse_overloaded_error_fail_over_to_next_tier() {
    let (ra, rb, rc) = (
        Recorder::default(),
        Recorder::default(),
        Recorder::default(),
    );
    // a: a stream that ends without any user-visible progress
    let a_app = Router::new().route(
        "/v1/messages",
        post({
            let r = ra.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                sse("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":1}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n")
            }
        }),
    );
    // b: SSE-embedded overloaded error before any content
    let b_app = Router::new().route(
        "/v1/messages",
        post({
            let r = rb.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                sse("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n")
            }
        }),
    );
    let good = anthropic_text_sse("hello from c");
    let c_app = Router::new().route(
        "/v1/messages",
        post({
            let r = rc.clone();
            let good = good.clone();
            move |h: HeaderMap, b: Bytes| {
                let good = good.clone();
                async move {
                    r.record(&h, &b);
                    sse(good)
                }
            }
        }),
    );
    let (a, b, c) = (spawn(a_app).await, spawn(b_app).await, spawn(c_app).await);
    let h = Harness::new(&three_provider_config(&a, &b, &c));
    h.add_key("a", "sk-test-a-000000001");

    let (status, headers, body) = h
        .post(
            "/v1/messages",
            json!({"model": "claude-opus-5-5", "max_tokens": 64, "stream": true,
                   "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "text/event-stream");
    // The client sees exactly one clean stream: c's bytes, untouched.
    assert_eq!(body.as_ref(), good.as_bytes());
    assert_eq!((ra.count(), rb.count(), rc.count()), (1, 1, 1));
    // Key injection for provider a.
    assert_eq!(ra.last_headers()["x-api-key"], "sk-test-a-000000001");

    let errors = h.db.recent_errors(10).unwrap();
    assert!(errors.iter().any(|e| e.target.as_deref() == Some("api:b")
        && e.provenance == ErrorProvenance::Upstream
        && e.message.contains("overloaded")));
    assert!(
        errors
            .iter()
            .any(|e| e.target.as_deref() == Some("api:a") && e.message.contains("empty"))
    );
    // b's model is briefly locked after the overload; the provider is not
    assert!(
        h.router
            .locks()
            .get("api:b:claude-opus-5-5", h.router.now())
            .is_some()
    );
    assert!(h.router.locks().get("api:b", h.router.now()).is_none());
    // exact usage recorded against c
    let usage =
        h.db.usage_since(chrono::Utc::now() - chrono::Duration::hours(1))
            .unwrap();
    let c_row = usage.iter().find(|u| u.target == "api:c").unwrap();
    assert_eq!(
        (
            c_row.input_tokens,
            c_row.cache_read_tokens,
            c_row.output_tokens
        ),
        (10, 30, 5)
    );
}

#[tokio::test]
async fn ordered_failover_on_5xx_and_non_stream_passthrough() {
    let (ra, rb) = (Recorder::default(), Recorder::default());
    let a_app = Router::new().route(
        "/v1/messages",
        post({
            let r = ra.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                json_resp(
                    503,
                    json!({"type": "error", "error": {"type": "api_error", "message": "down"}}),
                )
            }
        }),
    );
    let reply = json!({"id": "msg_b", "type": "message", "role": "assistant", "model": "x",
        "content": [{"type": "text", "text": "from b"}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 3, "output_tokens": 2}});
    let b_app = Router::new().route(
        "/v1/messages",
        post({
            let r = rb.clone();
            let reply = reply.clone();
            move |h: HeaderMap, b: Bytes| {
                let reply = reply.clone();
                async move {
                    r.record(&h, &b);
                    json_resp(200, reply)
                }
            }
        }),
    );
    let (a, b) = (spawn(a_app).await, spawn(b_app).await);
    let h = Harness::new(&three_provider_config(&a, &b, "http://127.0.0.1:9"));
    let (status, _, body) = h
        .post("/v1/messages", json!({"model": "claude-opus-5-5", "max_tokens": 8, "messages": [{"role": "user", "content": "x"}]}))
        .await;
    assert_eq!(status, 200);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v, reply);
    assert_eq!((ra.count(), rb.count()), (1, 1));
    assert_eq!(rb.last_body()["model"], "claude-opus-5-5");
}

#[tokio::test]
async fn client_4xx_is_returned_not_failed_over() {
    let (ra, rb) = (Recorder::default(), Recorder::default());
    let a_app = Router::new().route(
        "/v1/messages",
        post({
            let r = ra.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                json_resp(400, json!({"type": "error", "error": {"type": "invalid_request_error", "message": "bad field"}}))
            }
        }),
    );
    let b_app = Router::new().route(
        "/v1/messages",
        post({
            let r = rb.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                sse(anthropic_text_sse("x"))
            }
        }),
    );
    let (a, b) = (spawn(a_app).await, spawn(b_app).await);
    let h = Harness::new(&three_provider_config(&a, &b, "http://127.0.0.1:9"));
    let (status, _, body) = h
        .post("/v1/messages", json!({"model": "claude-opus-5-5", "max_tokens": 8, "messages": [{"role": "user", "content": "x"}]}))
        .await;
    assert_eq!(status, 400);
    assert!(String::from_utf8_lossy(&body).contains("bad field"));
    assert_eq!(rb.count(), 0);
}

/// Mock harness backend: first account overloaded before output, second streams text.
struct MockBackend;

#[async_trait]
impl SubscriptionBackend for MockBackend {
    async fn execute(
        &self,
        account: &AccountConfig,
        req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        assert_eq!(req.model, "claude-opus-5-5");
        let evs: Vec<Result<StreamEvent, ExecError>> = match account.id.as_str() {
            "acct-1" => vec![
                Ok(StreamEvent::MessageStart {
                    id: None,
                    model: None,
                }),
                Ok(StreamEvent::Error {
                    kind: ErrorKind::Transient,
                    message: "overloaded: capacity".into(),
                }),
            ],
            "acct-2" => return Err(ExecError::QuotaExhausted { reset_at: None }),
            _ => vec![
                Ok(StreamEvent::MessageStart {
                    id: None,
                    model: None,
                }),
                Ok(StreamEvent::TextDelta {
                    text: "from acct-3".into(),
                }),
                Ok(StreamEvent::Usage {
                    usage: pill_router_proxy::Usage {
                        input_tokens: 4,
                        output_tokens: 3,
                        ..Default::default()
                    },
                }),
                Ok(StreamEvent::Stop {
                    reason: "end_turn".into(),
                }),
            ],
        };
        Ok(futures::stream::iter(evs).boxed())
    }
}

/// Harness that reports a quota reset already in the past: `acct-1` when it
/// starts, `acct-2` before its first output; `acct-3` answers.
struct StaleQuotaBackend;

#[async_trait]
impl SubscriptionBackend for StaleQuotaBackend {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        let stale = ExecError::QuotaExhausted {
            reset_at: Some(chrono::Utc::now() - chrono::Duration::minutes(5)),
        };
        let start = Ok(StreamEvent::MessageStart {
            id: None,
            model: None,
        });
        let evs: Vec<Result<StreamEvent, ExecError>> = match account.id.as_str() {
            "acct-1" => return Err(stale),
            "acct-2" => vec![start, Err(stale)],
            _ => vec![
                start,
                Ok(StreamEvent::TextDelta {
                    text: "from acct-3".into(),
                }),
                Ok(StreamEvent::Stop {
                    reason: "end_turn".into(),
                }),
            ],
        };
        Ok(futures::stream::iter(evs).boxed())
    }
}

#[tokio::test]
async fn stale_quota_reset_falls_back_to_the_hour_lock() {
    let toml = r#"
        [[accounts]]
        id = "acct-1"
        provider = "claude_code"
        [[accounts]]
        id = "acct-2"
        provider = "claude_code"
        [[accounts]]
        id = "acct-3"
        provider = "claude_code"

        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "claude_code" }
    "#;
    let h = Harness::with(
        toml,
        HarnessOpts {
            backend: Some(Arc::new(StaleQuotaBackend)),
            ..Default::default()
        },
    );
    let (status, _, body) = h
        .post(
            "/v1/chat/completions",
            json!({"model": "claude-opus-5-5", "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(String::from_utf8_lossy(&body).contains("from acct-3"));
    let now = h.router.now();
    for acct in ["acct:acct-1", "acct:acct-2"] {
        let lock = h
            .router
            .locks()
            .get(acct, now)
            .unwrap_or_else(|| panic!("{acct}: a past reset must not leave it unlocked"));
        assert_eq!(
            lock.kind,
            pill_router_core::routing::LockKind::Hard,
            "{acct}"
        );
        assert!(
            lock.until > now + chrono::Duration::minutes(59)
                && lock.until <= now + chrono::Duration::hours(1),
            "{acct}: {lock:?}"
        );
    }
}

/// Harness whose `acct-1` answers its first request, then reports a quota
/// error resetting at `reset` before any output; any other account answers.
struct QuotaAfterFirstBackend {
    reset: chrono::DateTime<chrono::Utc>,
    acct1_calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl SubscriptionBackend for QuotaAfterFirstBackend {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        use std::sync::atomic::Ordering;
        if account.id == "acct-1" && self.acct1_calls.fetch_add(1, Ordering::SeqCst) > 0 {
            return Err(ExecError::QuotaExhausted {
                reset_at: Some(self.reset),
            });
        }
        let evs: Vec<Result<StreamEvent, ExecError>> = vec![
            Ok(StreamEvent::MessageStart {
                id: None,
                model: None,
            }),
            Ok(StreamEvent::TextDelta {
                text: format!("from {}", account.id),
            }),
            Ok(StreamEvent::Stop {
                reason: "end_turn".into(),
            }),
        ];
        Ok(futures::stream::iter(evs).boxed())
    }
}

/// Two Claude accounts on a manual clock; `acct-1` has general windows at
/// `general_pct` and a `scoped_weekly:opus` allowance resetting before the
/// harness's quota reset. A session is first served (and bound) by `acct-1`,
/// whose next answer is a harness quota error.
async fn harness_quota_on_a_bound_session(
    general_pct: f64,
) -> (Harness, chrono::DateTime<chrono::Utc>) {
    use pill_router_core::SubscriptionProvider;
    use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
    let t0 = chrono::Utc::now();
    let reset = t0 + chrono::Duration::days(3);
    let toml = r#"
        [[accounts]]
        id = "acct-1"
        provider = "claude_code"
        [[accounts]]
        id = "acct-2"
        provider = "claude_code"

        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "claude_code" }
    "#;
    let h = Harness::with(
        toml,
        HarnessOpts {
            backend: Some(Arc::new(QuotaAfterFirstBackend {
                reset,
                acct1_calls: Default::default(),
            })),
            clock: Some(Arc::new(pill_router_core::ManualClock::new(t0))),
        },
    );
    let mut q = AccountQuota::new("acct-1", SubscriptionProvider::ClaudeCode, t0);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        general_pct.min(40.0),
        Some(t0 + chrono::Duration::hours(3)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        general_pct,
        Some(t0 + chrono::Duration::days(4)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "opus"),
        60.0,
        Some(t0 + chrono::Duration::days(1)),
    ));
    h.router.quotas().upsert(q);
    for want in ["from acct-1", "from acct-2"] {
        let (status, _, body) = h
            .post_with(
                "/v1/chat/completions",
                json!({"model": "claude-opus-5-5", "messages": [{"role": "user", "content": "hi"}]}),
                &[("x-session-id", "sess-scoped")],
            )
            .await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        assert!(String::from_utf8_lossy(&body).contains(want), "{want}");
    }
    (h, reset)
}

fn bound_to(h: &Harness) -> Option<String> {
    h.router.affinity().peek(
        "claude-opus-5-5",
        "sess-scoped",
        h.router.now(),
        chrono::Duration::hours(1),
    )
}

fn opus_scoped(h: &Harness) -> (f64, Option<chrono::DateTime<chrono::Utc>>) {
    use pill_router_core::quota::{BucketKey, BucketKind};
    let q = h.router.quotas().get("acct-1").unwrap();
    let b = q
        .bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "opus"))
        .unwrap();
    (b.used_pct, b.resets_at)
}

#[tokio::test]
async fn harness_quota_before_output_for_a_scoped_model_pauses_only_that_family() {
    let (h, reset) = harness_quota_on_a_bound_session(66.0).await;
    let now = h.router.now();
    assert!(
        h.router.locks().get("acct:acct-1", now).is_none(),
        "a scoped harness quota error must not lock the whole account"
    );
    assert_eq!(opus_scoped(&h), (100.0, Some(reset)));
    // The session left acct-1 and is bound to the account that served it.
    assert_eq!(bound_to(&h).as_deref(), Some("acct:acct-2"));
}

#[tokio::test]
async fn harness_quota_before_output_with_a_nearly_full_general_window_locks_the_account() {
    let (h, reset) = harness_quota_on_a_bound_session(99.0).await;
    let now = h.router.now();
    let lock = h.router.locks().get("acct:acct-1", now).unwrap();
    assert_eq!(lock.kind, pill_router_core::routing::LockKind::Hard);
    assert_eq!(lock.until, reset);
    assert_eq!(opus_scoped(&h).0, 60.0, "the scoped bucket is untouched");
    assert_eq!(bound_to(&h).as_deref(), Some("acct:acct-2"));
}

#[tokio::test]
async fn subscription_backend_fails_over_before_first_output() {
    let toml = r#"
        [[accounts]]
        id = "acct-1"
        provider = "claude_code"
        [[accounts]]
        id = "acct-2"
        provider = "claude_code"
        [[accounts]]
        id = "acct-3"
        provider = "claude_code"

        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "claude_code" }
    "#;
    let h = Harness::with(
        toml,
        HarnessOpts {
            backend: Some(Arc::new(MockBackend)),
            ..Default::default()
        },
    );
    let (status, _, body) = h
        .post_with(
            "/v1/chat/completions",
            json!({"model": "claude-opus-5-5", "stream": true, "messages": [{"role": "user", "content": "hi"}]}),
            &[("x-session-id", "sess-9")],
        )
        .await;
    assert_eq!(status, 200);
    let fr = frames(&body);
    let text: String = fr
        .iter()
        .filter_map(|(_, v)| v["choices"][0]["delta"]["content"].as_str())
        .collect();
    assert_eq!(text, "from acct-3");
    assert!(!String::from_utf8_lossy(&body).contains("overloaded"));
    assert_eq!(fr.last().unwrap().1, json!("[DONE]"));
    let now = h.router.now();
    assert_eq!(
        h.router.locks().get("acct:acct-1", now).unwrap().kind,
        pill_router_core::routing::LockKind::Transient
    );
    assert_eq!(
        h.router.locks().get("acct:acct-2", now).unwrap().kind,
        pill_router_core::routing::LockKind::Hard
    );
    // session bound to the account that served it
    assert_eq!(
        h.router
            .affinity()
            .get("claude-opus-5-5", "sess-9", now, chrono::Duration::hours(1))
            .as_deref(),
        Some("acct:acct-3")
    );
}

#[tokio::test]
async fn unknown_model_and_missing_backend_are_local_errors() {
    let toml = r#"
        [[accounts]]
        id = "ag"
        provider = "antigravity"
        [[models]]
        model = "gemini-4-neon"
        [[models.tiers]]
        target = { kind = "subscription_pool", provider = "antigravity" }
    "#;
    let h = Harness::new(toml);
    let (s, _, _) = h
        .post(
            "/v1/chat/completions",
            json!({"model": "nope", "messages": []}),
        )
        .await;
    assert_eq!(s, 404);
    let (s, _, _) = h
        .post(
            "/v1/chat/completions",
            json!({"model": "gemini-4-neon", "messages": [{"role": "user", "content": "x"}]}),
        )
        .await;
    assert_eq!(s, 503);
    let errs = h.db.recent_errors(10).unwrap();
    assert!(
        errs.iter()
            .any(|e| e.kind == "no_backend" && e.provenance == ErrorProvenance::Local)
    );
    assert!(
        errs.iter()
            .any(|e| e.kind == "unknown_model" && e.provenance == ErrorProvenance::Local)
    );
}
