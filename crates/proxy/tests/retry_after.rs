//! `Retry-After` on the router's own `503`s: a local `no_capacity` answer and
//! an `all_targets_failed` answer carry the time left on the locks (or open
//! breakers) that keep every target out, rounded up and capped; the error
//! bodies stay exactly as they were.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use chrono::{Duration, Utc};
use common::*;
use futures::StreamExt;
use parking_lot::Mutex;
use pill_router_core::routing::LockKind;
use pill_router_core::{AccountConfig, ManualClock, SharedClock};
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ExecContext, ExecError, StreamEvent, SubscriptionBackend,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Arc;

const MODEL: &str = "claude-opus-5-5";
const NO_CAPACITY: &str =
    "no capacity for `claude-opus-5-5`: every tier is exhausted or ineligible";

/// A mock Anthropic upstream answering queued replies (a normal reply once
/// the queue is empty).
#[derive(Clone, Default)]
struct Upstream {
    queue: Arc<Mutex<VecDeque<Response>>>,
    rec: Recorder,
}

impl Upstream {
    async fn spawn(&self) -> String {
        let up = self.clone();
        spawn(Router::new().route(
            "/v1/messages",
            post(move |h: HeaderMap, b: Bytes| {
                let up = up.clone();
                async move {
                    up.rec.record(&h, &b);
                    up.queue
                        .lock()
                        .pop_front()
                        .unwrap_or_else(|| sse(anthropic_text_sse("ok")))
                }
            }),
        ))
        .await
    }

    fn push_429(&self, retry_after: Option<&str>) {
        let mut r = json_resp(
            429,
            json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}}),
        );
        if let Some(v) = retry_after {
            r.headers_mut().insert("retry-after", v.parse().unwrap());
        }
        self.queue.lock().push_back(r);
    }
}

fn config(a: &str, extra: &str, providers: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "a"
        dialect = "anthropic_messages"
        base_url = "{a}"
        {extra}

        [[api_providers]]
        id = "b"
        dialect = "anthropic_messages"
        base_url = "{a}"
        enabled = false

        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = [{providers}] }}
        "#
    )
}

fn harness(toml: &str, clock: &ManualClock) -> Harness {
    let h = Harness::with(
        toml,
        HarnessOpts {
            clock: Some(Arc::new(clock.clone()) as SharedClock),
            ..Default::default()
        },
    );
    h.add_key("a", "sk-test-a-000000001");
    h
}

/// The endpoints a client may call, with a body for `MODEL`.
fn dialects() -> [(&'static str, Value); 3] {
    let msgs = json!([{"role": "user", "content": "hi"}]);
    [
        (
            "/v1/messages",
            json!({"model": MODEL, "max_tokens": 8, "messages": msgs}),
        ),
        (
            "/v1/chat/completions",
            json!({"model": MODEL, "max_tokens": 8, "messages": msgs}),
        ),
        ("/v1/responses", json!({"model": MODEL, "input": "hi"})),
    ]
}

/// The error body each dialect answered with before this change.
fn golden(path: &str, kind: &str, message: &str) -> Value {
    if path == "/v1/messages" {
        json!({"type": "error", "error": {"type": kind, "message": message}})
    } else {
        json!({"error": {"message": message, "type": kind, "code": kind}})
    }
}

async fn ask(h: &Harness, path: &str, body: Value) -> (StatusCode, HeaderMap, Value) {
    let (st, headers, bytes) = h.post(path, body).await;
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (st, headers, v)
}

fn retry_after(headers: &HeaderMap) -> Option<i64> {
    let all: Vec<_> = headers.get_all("retry-after").iter().collect();
    assert!(all.len() <= 1, "one Retry-After at most: {all:?}");
    all.first().map(|v| v.to_str().unwrap().parse().unwrap())
}

#[tokio::test]
async fn a_transient_lock_on_the_only_target_sends_its_time_left() {
    let clock = ManualClock::new(Utc::now());
    let up = Upstream::default();
    let h = harness(&config(&up.spawn().await, "", r#""a""#), &clock);

    // The upstream's 429 names no wait: the default 5s pair lock.
    up.push_429(None);
    let (path, body) = &dialects()[0];
    let (st, headers, v) = ask(&h, path, body.clone()).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(retry_after(&headers), Some(5), "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("every target failed; last error:")
    );
    assert_eq!(up.rec.count(), 1);

    // Nothing reaches the upstream while the lock lasts: a local 503 with
    // the time left on it, rounded up, on every dialect, with the body as
    // it always was.
    clock.advance(Duration::milliseconds(2_500));
    for (path, body) in dialects() {
        let (st, headers, v) = ask(&h, path, body).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{path}: {v}");
        assert_eq!(retry_after(&headers), Some(3), "{path}: {v}");
        assert_eq!(v, golden(path, "overloaded_error", NO_CAPACITY), "{path}");
    }
    assert_eq!(up.rec.count(), 1);

    // Less than a second left: still at least 1.
    clock.advance(Duration::milliseconds(2_400));
    let (_, headers, _) = ask(&h, path, body.clone()).await;
    assert_eq!(retry_after(&headers), Some(1));

    // The lock ran out: the request is served.
    clock.advance(Duration::milliseconds(200));
    let (st, headers, _) = ask(&h, path, body.clone()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(retry_after(&headers), None);
    assert_eq!(up.rec.count(), 2);
}

#[tokio::test]
async fn an_upstream_retry_after_sets_the_lock_and_the_hint_without_passing_through() {
    let clock = ManualClock::new(Utc::now());
    let up = Upstream::default();
    let h = harness(&config(&up.spawn().await, "", r#""a""#), &clock);

    up.push_429(Some("12"));
    let (path, body) = &dialects()[1];
    let (st, headers, v) = ask(&h, path, body.clone()).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    // The lock's own value, once (never the upstream header besides it).
    assert_eq!(retry_after(&headers), Some(12));

    clock.advance(Duration::seconds(4));
    let (st, headers, v) = ask(&h, path, body.clone()).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v, golden(path, "overloaded_error", NO_CAPACITY));
    let secs = retry_after(&headers).unwrap();
    assert!((1..=12).contains(&secs), "{secs}");
    assert_eq!(secs, 8);
    assert_eq!(up.rec.count(), 1);
}

#[tokio::test]
async fn a_disabled_target_that_can_never_serve_leaves_the_hint_to_the_locked_one() {
    let clock = ManualClock::new(Utc::now());
    let up = Upstream::default();
    let h = harness(&config(&up.spawn().await, "", r#""a", "b""#), &clock);
    h.router.observe_rejection(
        &format!("api:a:{MODEL}"),
        LockKind::Transient,
        Some(Duration::seconds(4)),
        None,
        "overloaded",
    );
    let (path, body) = &dialects()[0];
    let (st, headers, v) = ask(&h, path, body.clone()).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(retry_after(&headers), Some(4));
    assert_eq!(v, golden(path, "overloaded_error", NO_CAPACITY));
    assert_eq!(up.rec.count(), 0);
}

#[tokio::test]
async fn a_lock_beyond_the_cap_is_no_retry_hint() {
    let clock = ManualClock::new(Utc::now());
    let up = Upstream::default();
    let h = harness(&config(&up.spawn().await, "", r#""a""#), &clock);
    // A quota lock that ends in two hours.
    h.router.observe_rejection(
        "api:a",
        LockKind::Hard,
        Some(Duration::hours(2)),
        None,
        "quota exhausted",
    );
    for (path, body) in dialects() {
        let (st, headers, v) = ask(&h, path, body).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{path}: {v}");
        assert_eq!(retry_after(&headers), None, "{path}");
        assert_eq!(v, golden(path, "overloaded_error", NO_CAPACITY), "{path}");
    }

    // Exactly at the cap: still a hint.
    let clock = ManualClock::new(Utc::now());
    let h = harness(&config(&up.spawn().await, "", r#""a""#), &clock);
    h.router.observe_rejection(
        "api:a",
        LockKind::Hard,
        Some(Duration::seconds(300)),
        None,
        "quota exhausted",
    );
    let (path, body) = &dialects()[0];
    let (_, headers, _) = ask(&h, path, body.clone()).await;
    assert_eq!(retry_after(&headers), Some(300));

    // A second past it: none.
    let clock = ManualClock::new(Utc::now());
    let h = harness(&config(&up.spawn().await, "", r#""a""#), &clock);
    h.router.observe_rejection(
        "api:a",
        LockKind::Hard,
        Some(Duration::seconds(301)),
        None,
        "quota exhausted",
    );
    let (_, headers, _) = ask(&h, path, body.clone()).await;
    assert_eq!(retry_after(&headers), None);
}

#[tokio::test]
async fn an_open_breaker_after_the_lock_ran_out_sends_its_cooldown() {
    let clock = ManualClock::new(Utc::now());
    let up = Upstream::default();
    let extra =
        "[api_providers.breaker]\n        failure_threshold = 1\n        cooldown_secs = 20";
    let h = harness(&config(&up.spawn().await, extra, r#""a""#), &clock);

    up.push_429(Some("2"));
    let (path, body) = &dialects()[0];
    let (st, headers, _) = ask(&h, path, body.clone()).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    // The lock (2s) ends first; the breaker stays open longer.
    assert_eq!(retry_after(&headers), Some(2));

    // The lock ran out, the breaker is still open: the plan keeps the
    // provider, the breaker turns it away, and the hint is its cooldown.
    clock.advance(Duration::seconds(3));
    let (st, headers, v) = ask(&h, path, body.clone()).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(retry_after(&headers), Some(17), "{v}");
    assert_eq!(up.rec.count(), 1);
}

/// An Anthropic stream that ends a genuine empty turn: `end_turn` with zero
/// output tokens. An empty completion sets no lock, strike or breaker
/// failure, so the target that sent it may serve again at once.
const EMPTY_END_TURN_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":5}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":0}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// Lock provider `id`'s pair for `MODEL` for `secs` seconds, as a transient
/// upstream failure would.
fn lock_pair(h: &Harness, id: &str, secs: i64) {
    h.router.observe_rejection(
        &format!("api:{id}:{MODEL}"),
        LockKind::Transient,
        Some(Duration::seconds(secs)),
        None,
        "overloaded",
    );
}

#[tokio::test]
async fn an_api_target_that_failed_without_a_lock_may_serve_now_so_no_hint() {
    let clock = ManualClock::new(Utc::now());
    let up = Upstream::default();
    let url = up.spawn().await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "a"
        dialect = "anthropic_messages"
        base_url = "{url}"

        [[api_providers]]
        id = "b"
        dialect = "anthropic_messages"
        base_url = "{url}"

        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["a", "b"] }}
        "#
    );
    let h = harness(&toml, &clock);
    h.add_key("b", "sk-test-b-000000001");
    // `b` is out for 4s; `a` answers an empty completion, which leaves it
    // free. A hint of 4 would send the client away while `a` could serve.
    lock_pair(&h, "b", 4);
    let empty = format!(
        "every target failed; last error: empty completion from upstream \
         (stop_reason=end_turn, output_tokens=0, body=sse, bytes={})",
        EMPTY_END_TURN_SSE.len()
    );
    for (i, (path, body)) in dialects().into_iter().enumerate() {
        up.queue.lock().push_back(sse(EMPTY_END_TURN_SSE));
        let (st, headers, v) = ask(&h, path, body).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{path}: {v}");
        assert_eq!(retry_after(&headers), None, "{path}: {v}");
        assert_eq!(v, golden(path, "overloaded_error", &empty), "{path}");
        assert_eq!(up.rec.count(), i + 1, "{path}: only `a` is tried");
    }
}

/// Harness backend whose every account streams an empty completion.
#[derive(Clone, Default)]
struct EmptyBackend(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl SubscriptionBackend for EmptyBackend {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.0.lock().push(account.id.clone());
        let evs: Vec<Result<StreamEvent, ExecError>> = vec![
            Ok(StreamEvent::MessageStart {
                id: None,
                model: None,
            }),
            Ok(StreamEvent::Stop {
                reason: "end_turn".into(),
            }),
        ];
        Ok(futures::stream::iter(evs).boxed())
    }
}

#[tokio::test]
async fn a_subscription_target_that_failed_without_a_lock_may_serve_now_so_no_hint() {
    let clock = ManualClock::new(Utc::now());
    let up = Upstream::default();
    let url = up.spawn().await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "b"
        dialect = "anthropic_messages"
        base_url = "{url}"

        [[accounts]]
        id = "s"
        provider = "claude_code"

        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["b"] }}
        "#
    );
    let backend = EmptyBackend::default();
    let h = Harness::with(
        &toml,
        HarnessOpts {
            clock: Some(Arc::new(clock.clone()) as SharedClock),
            backend: Some(Arc::new(backend.clone())),
        },
    );
    h.add_key("b", "sk-test-b-000000001");
    // The API tier is out for 4s; the harness account answers an empty
    // completion, which leaves it free to take the retry at once.
    lock_pair(&h, "b", 4);
    let (path, body) = &dialects()[0];
    let (st, headers, v) = ask(&h, path, body.clone()).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(retry_after(&headers), None, "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("every target failed; last error: empty completion from harness"),
        "{v}"
    );
    assert_eq!(*backend.0.lock(), ["s"]);
    assert_eq!(up.rec.count(), 0);
}
