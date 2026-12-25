//! Upstream timeouts, streaming usage accounting, stream-error propagation,
//! image failover and OAuth refresh-on-401.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request};
use axum::response::Response;
use axum::routing::post;
use chrono::{Duration, Utc};
use common::*;
use futures::StreamExt;
use http_body_util::BodyExt;
use pill_router_core::usage::UsageRollup;
use pill_router_core::{CoreResult, CredentialRefresher, OAuthCredential, SubscriptionProvider};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

/// A streaming response that sends `first` and then never sends another byte.
fn stalls_after(first: &'static str) -> Response {
    let s = futures::stream::once(async move { Ok::<Bytes, std::io::Error>(Bytes::from(first)) })
        .chain(futures::stream::pending());
    let mut r = Response::new(Body::from_stream(s));
    r.headers_mut()
        .insert("content-type", "text/event-stream".parse().unwrap());
    r
}

fn two_tier(a: &str, b: &str, a_timeout: u64) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "slow"
        dialect = "anthropic_messages"
        base_url = "{a}"
        timeout_secs = {a_timeout}
        [[api_providers]]
        id = "good"
        dialect = "anthropic_messages"
        base_url = "{b}"
        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["slow"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["good"] }}
        "#
    )
}

fn msg(stream: bool) -> Value {
    json!({"model": "claude-opus-5-5", "max_tokens": 8, "stream": stream,
        "messages": [{"role": "user", "content": "x"}]})
}

#[tokio::test]
async fn stalled_upstream_before_progress_fails_over_within_budget() {
    let slow = spawn(Router::new().route(
        "/v1/messages",
        post(|| async {
            stalls_after("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\n")
        }),
    ))
    .await;
    let rb = Recorder::default();
    let good = spawn(Router::new().route(
        "/v1/messages",
        post({
            let r = rb.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                sse(anthropic_text_sse("rescued"))
            }
        }),
    ))
    .await;
    let h = Harness::new(&two_tier(&slow, &good, 1));
    let started = std::time::Instant::now();
    let (s, _, body) = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        h.post("/v1/messages", msg(true)),
    )
    .await
    .expect("a stalled upstream must not hang the request");
    assert_eq!(s, 200);
    assert!(String::from_utf8_lossy(&body).contains("rescued"));
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(rb.count(), 1);
    let errs = h.db.recent_errors(10).unwrap();
    assert!(errs.iter().any(|e| e.target.as_deref() == Some("api:slow")
        && (e.message.contains("timed out") || e.message.contains("idle"))));
}

#[tokio::test]
async fn stream_idle_after_commit_ends_instead_of_hanging() {
    let slow = spawn(Router::new().route(
        "/v1/messages",
        post(|| async {
            stalls_after(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n",
            )
        }),
    ))
    .await;
    let h = Harness::new(&two_tier(&slow, "http://127.0.0.1:9", 1));
    let req = Request::post("/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(msg(true).to_string()))
        .unwrap();
    let done = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let resp = h.app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        // The body either errors or ends once the idle budget expires.
        let _ = resp.into_body().collect().await;
    })
    .await;
    assert!(done.is_ok(), "idle upstream stream must be cut off");
}

#[tokio::test]
async fn non_stream_client_gets_error_status_for_stream_embedded_error() {
    let up = spawn(Router::new().route(
        "/v1/messages",
        post(|| async {
            sse("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"half\"}}\n\n\
event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded mid-stream\"}}\n\n")
        }),
    ))
    .await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "p"
        dialect = "anthropic_messages"
        base_url = "{up}"
        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["p"] }}
        "#
    );
    let h = Harness::new(&toml);
    // Upstream streams but the client asked for JSON: translate + assemble.
    // The overload is retryable elsewhere, so the request fails over; with
    // no other target it ends as every target failed, never a 200.
    let (s, _, body) = h.post("/v1/chat/completions", msg(false)).await;
    assert_eq!(s, 503, "{}", String::from_utf8_lossy(&body));
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Overloaded")
    );
}

#[tokio::test]
async fn streaming_chat_passthrough_reports_usage_without_leaking_the_usage_chunk() {
    let rec = Recorder::default();
    let up = spawn(Router::new().route(
        "/v1/chat/completions",
        post({
            let r = rec.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                chunked(
                    vec![
                        "data: {\"id\":\"c1\",\"model\":\"gpt-x\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":null}],\"usage\":null}\n\n".into(),
                        "data: {\"id\":\"c1\",\"model\":\"gpt-x\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":null}\n\ndata: {\"id\":\"c1\",\"model\":\"gpt-x\",\"choi".into(),
                        "ces\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":500,\"total_tokens\":1500}}\n\ndata: [DONE]\n\n".into(),
                    ],
                    Some("text/event-stream"),
                )
            }
        }),
    ))
    .await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_chat"
        base_url = "{up}/v1"
        [api_providers.pricing]
        input_per_mtok = 1.0
        output_per_mtok = 2.0
        [[models]]
        model = "gpt-x"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (s, _, body) = h
        .post(
            "/v1/chat/completions",
            json!({"model": "gpt-x", "stream": true, "messages": [{"role": "user", "content": "x"}]}),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(rec.last_body()["stream_options"]["include_usage"], true);
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("\"content\":\"hi\"") && text.contains("[DONE]"));
    assert!(
        !text.contains("\"choices\":[]"),
        "usage-only chunk leaked: {text}"
    );
    let rows = h.db.usage_since(Utc::now() - Duration::hours(1)).unwrap();
    let row = rows.iter().find(|r| r.target == "api:oa").unwrap();
    assert_eq!((row.input_tokens, row.output_tokens), (1000, 500));
    assert!((row.actual_api_usd - 0.002).abs() < 1e-9);
    assert_eq!(h.state.pool.reserved_usd("oa"), 0.0);
}

#[tokio::test]
async fn client_that_asked_for_usage_still_gets_it() {
    let up = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            sse("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n")
        }),
    ))
    .await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_chat"
        base_url = "{up}/v1"
        [[models]]
        model = "gpt-x"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (_, _, body) = h
        .post(
            "/v1/chat/completions",
            json!({"model": "gpt-x", "stream": true, "stream_options": {"include_usage": true},
                "messages": [{"role": "user", "content": "x"}]}),
        )
        .await;
    assert!(String::from_utf8_lossy(&body).contains("\"choices\":[]"));
}

fn image_cfg(a: &str, b: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "ia"
        dialect = "openai_chat"
        base_url = "{a}"
        priority = 0
        [[api_providers]]
        id = "ib"
        dialect = "openai_chat"
        base_url = "{b}"
        priority = 1
        [api_providers.headers]
        Authorization = "Bearer custom-override"
        [[models]]
        model = "img-x"
        image_generation = true
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["ia", "ib"] }}
        "#
    )
}

fn image_upstream(rec: Recorder, status: u16) -> Router {
    Router::new().route(
        "/images/generations",
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                if status == 200 {
                    json_resp(200, json!({"created": 1, "data": [{"b64_json": "AAAA"}]}))
                } else {
                    json_resp(
                        status,
                        json!({"error": {"message": format!("status {status}")}}),
                    )
                }
            }
        }),
    )
}

#[tokio::test]
async fn image_generation_fails_over_on_auth_and_rate_limits_and_dedups_auth() {
    for first_status in [401u16, 403, 429, 503] {
        let (ra, rb) = (Recorder::default(), Recorder::default());
        let a = spawn(image_upstream(ra.clone(), first_status)).await;
        let b = spawn(image_upstream(rb.clone(), 200)).await;
        let h = Harness::new(&image_cfg(&a, &b));
        h.add_key("ia", "sk-a-key-1");
        h.add_key("ia", "sk-a-key-2");
        h.add_key("ib", "sk-b-key-1");
        let (s, _, body) = h
            .post(
                "/v1/images/generations",
                json!({"model": "img-x", "prompt": "a cat"}),
            )
            .await;
        assert_eq!(s, 200, "{first_status}: {}", String::from_utf8_lossy(&body));
        // Auth errors rotate through every key of `ia` before failing over.
        let expect_a = if matches!(first_status, 401 | 403) {
            2
        } else {
            1
        };
        assert_eq!(ra.count(), expect_a, "{first_status}");
        assert_eq!(rb.count(), 1);
        let hd = rb.last_headers();
        let auths: Vec<_> = hd.get_all("authorization").iter().collect();
        assert_eq!(auths.len(), 1, "duplicate authorization headers: {auths:?}");
        assert_eq!(auths[0], "Bearer custom-override");
    }
}

struct FakeRefresher {
    fresh_calls: AtomicUsize,
    forced: AtomicUsize,
}

fn cred(token: &str) -> OAuthCredential {
    OAuthCredential {
        access_token: token.into(),
        refresh_token: Some("rt".into()),
        ..Default::default()
    }
}

#[async_trait]
impl CredentialRefresher for FakeRefresher {
    async fn fresh(&self, _account_id: &str) -> CoreResult<OAuthCredential> {
        self.fresh_calls.fetch_add(1, Ordering::SeqCst);
        Ok(cred("at-stale"))
    }
    async fn refresh_after_unauthorized(
        &self,
        _account_id: &str,
        rejected: &str,
    ) -> CoreResult<OAuthCredential> {
        assert_eq!(rejected, "at-stale");
        self.forced.fetch_add(1, Ordering::SeqCst);
        Ok(cred("at-rotated"))
    }
}

#[tokio::test]
async fn oauth_executor_refreshes_once_on_401_and_retries() {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    if h["authorization"] == "Bearer at-rotated" {
                        sse(anthropic_text_sse("after refresh"))
                    } else {
                        json_resp(401, json!({"type": "error", "error": {"type": "authentication_error", "message": "token expired"}}))
                    }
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
        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        "#
    );
    let h = Harness::new(&toml);
    h.db.upsert_account("cc", SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    let r = Arc::new(FakeRefresher {
        fresh_calls: AtomicUsize::new(0),
        forced: AtomicUsize::new(0),
    });
    h.state.set_refresher(Some(r.clone()));
    let (s, _, body) = h.post("/v1/messages", msg(true)).await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert!(String::from_utf8_lossy(&body).contains("after refresh"));
    assert_eq!(rec.count(), 2);
    assert_eq!(r.fresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(r.forced.load(Ordering::SeqCst), 1);
}

/// `500` headers, then a partial error body that never finishes.
fn error_body_stalls() -> Response {
    let big = "{\"error\":{\"message\":\"overloaded".to_string();
    let s = futures::stream::once(async move { Ok::<Bytes, std::io::Error>(Bytes::from(big)) })
        .chain(futures::stream::pending());
    let mut r = Response::new(Body::from_stream(s));
    *r.status_mut() = axum::http::StatusCode::INTERNAL_SERVER_ERROR;
    r.headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    r
}

#[tokio::test]
async fn stalled_error_body_is_bounded_and_fails_over() {
    let slow =
        spawn(Router::new().route("/v1/messages", post(|| async { error_body_stalls() }))).await;
    let good = spawn(Router::new().route(
        "/v1/messages",
        post(|| async { sse(anthropic_text_sse("rescued")) }),
    ))
    .await;
    let h = Harness::new(&two_tier(&slow, &good, 2));
    for _ in 0..2 {
        let started = std::time::Instant::now();
        let (s, _, body) = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            h.post("/v1/messages", msg(true)),
        )
        .await
        .expect("a stalled error body must not hang the request");
        assert_eq!(s, 200);
        assert!(String::from_utf8_lossy(&body).contains("rescued"));
        assert!(started.elapsed() < std::time::Duration::from_secs(15));
    }
    let errs = h.db.recent_errors(10).unwrap();
    let e = errs
        .iter()
        .find(|e| e.target.as_deref() == Some("api:slow"))
        .expect("the 500 is recorded");
    assert!(e.message.contains("overloaded"), "{}", e.message);
}

#[tokio::test]
async fn upstream_network_errors_never_carry_the_upstream_url_into_the_ledger() {
    // A port with nothing listening: the send fails before any response.
    let dead_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let rb = Recorder::default();
    let good = spawn(Router::new().route(
        "/v1/messages",
        post({
            let r = rb.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                json_resp(
                    200,
                    json!({"id": "m", "type": "message", "role": "assistant",
                        "model": "claude-opus-5-5", "stop_reason": "end_turn",
                        "content": [{"type": "text", "text": "rescued"}],
                        "usage": {"input_tokens": 1, "output_tokens": 1}}),
                )
            }
        }),
    ))
    .await;
    // An operator base URL with a key in its query and a private path.
    let dead = format!("http://127.0.0.1:{dead_port}/private-gw?key=sekrit-query-key");
    let h = Harness::new(&two_tier(&dead, &good, 5));
    let (s, _, body) = h.post("/v1/messages", msg(false)).await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(rb.count(), 1);
    let errs = h.db.recent_errors(10).unwrap();
    let dead_errs: Vec<_> = errs
        .iter()
        .filter(|e| e.target.as_deref() == Some("api:slow"))
        .collect();
    assert!(
        !dead_errs.is_empty(),
        "the failed send is recorded: {errs:?}"
    );
    for e in dead_errs {
        for leak in ["sekrit", "key=", "?", "private-gw", "127.0.0.1"] {
            assert!(!e.message.contains(leak), "{leak:?} in {:?}", e.message);
        }
    }
}

/// The same limit as for images: a chat reply's absurd count is saved as 0,
/// and the hour's row stays readable.
#[tokio::test]
async fn chat_replies_with_absurd_token_counts_leave_the_ledger_readable() {
    let base = spawn(Router::new().route(
        "/chat/completions",
        post(|| async {
            json_resp(
                200,
                json!({"id": "c1", "object": "chat.completion", "model": "gpt-x",
                    "choices": [{"index": 0, "finish_reason": "stop",
                        "message": {"role": "assistant", "content": "hi"}}],
                    "usage": {"prompt_tokens": 50,
                        "completion_tokens": 5_000_000_000_000_000_000_u64}}),
            )
        }),
    ))
    .await;
    let h = Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "chat"
        dialect = "openai_chat"
        base_url = "{base}"
        [[models]]
        model = "gpt-x"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["chat"] }}
        "#
    ));
    for _ in 0..2 {
        let body = json!({"model": "gpt-x", "messages": [{"role": "user", "content": "x"}]});
        let (s, _, out) = h.post("/v1/chat/completions", body).await;
        assert_eq!(s, 200, "{}", String::from_utf8_lossy(&out));
    }
    let rows = h.db.usage_since(Utc::now() - Duration::hours(1));
    let rows = rows.expect("the ledger must be readable");
    let sum = |f: fn(&UsageRollup) -> u64| rows.iter().map(f).sum::<u64>();
    assert_eq!(sum(|r| r.requests), 2, "{rows:?}");
    assert_eq!(sum(|r| r.input_tokens), 100, "{rows:?}");
    assert_eq!(sum(|r| r.output_tokens), 0, "{rows:?}");
}
