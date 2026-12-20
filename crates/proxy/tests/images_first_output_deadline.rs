//! The request-wide first-output deadline (`server.first_output_deadline_secs`)
//! on `/v1/images/generations`: once it passes, no further provider, API key
//! or harness turn starts and the request ends with the router's retryable
//! `504`; a generation already in flight is never cut, the image-less `422`
//! keeps its answer, and `0` turns it all off.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use common::*;
use futures::StreamExt;
use pill_router_core::AccountConfig;
use pill_router_core::usage::{ErrorEvent, ErrorProvenance};
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ExecContext, ExecError, StreamEvent, SubscriptionBackend,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const MODEL: &str = "gemini-nano-banana-3";

fn image_reply() -> Value {
    json!({"created": 1, "data": [{"b64_json": "QVBJ"}]})
}

/// An OpenAI-style `/images/generations` upstream that records each request,
/// waits `delay`, then answers `status` and `reply`.
async fn upstream(rec: Recorder, delay: Duration, status: u16, reply: Value) -> String {
    spawn(Router::new().route(
        "/images/generations",
        post(move |h: HeaderMap, b: Bytes| {
            let (rec, reply) = (rec.clone(), reply.clone());
            async move {
                rec.record(&h, &b);
                tokio::time::sleep(delay).await;
                json_resp(status, reply)
            }
        }),
    ))
    .await
}

/// `deadline` seconds of first-output deadline, then one OpenAI-dialect
/// image provider per `(id, base_url)`, each in its own API tier, in order.
fn config(deadline: u64, providers: &[(&str, &str)]) -> String {
    let mut s = format!("[server]\nfirst_output_deadline_secs = {deadline}\n");
    for (id, base) in providers {
        s.push_str(&format!(
            "[[api_providers]]\nid = \"{id}\"\ndialect = \"openai_chat\"\nbase_url = \"{base}\"\ntimeout_secs = 30\n"
        ));
    }
    s.push_str(&format!(
        "[[models]]\nmodel = \"{MODEL}\"\nimage_generation = true\n"
    ));
    for (id, _) in providers {
        s.push_str(&format!(
            "[[models.tiers]]\ntarget = {{ kind = \"api_provider_pool\", providers = [\"{id}\"] }}\n"
        ));
    }
    s
}

/// One image request, bounded so a deadline that never fires fails the
/// test instead of hanging it.
async fn generate(h: &Harness) -> (StatusCode, HeaderMap, Value, Duration) {
    let started = Instant::now();
    let (status, headers, bytes) = tokio::time::timeout(
        Duration::from_secs(30),
        h.post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a lighthouse"}),
        ),
    )
    .await
    .expect("the image request must end");
    let v: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, headers, v, started.elapsed())
}

fn rows(h: &Harness, kind: &str) -> Vec<ErrorEvent> {
    h.db.recent_errors(100)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == kind)
        .collect()
}

/// The deadline's 504: the router's own retryable `timeout_error` naming
/// only the requested model, with no `Retry-After` and no `x-should-retry`.
fn assert_deadline_504(status: StatusCode, headers: &HeaderMap, v: &Value, secs: u64) {
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{v}");
    assert_eq!(v["error"]["type"], "timeout_error", "{v}");
    assert_eq!(
        v["error"]["message"],
        format!("no output for `{MODEL}` within {secs}s; retry"),
        "{v}"
    );
    assert!(headers.get("retry-after").is_none(), "{headers:?}");
    assert!(headers.get("retry-after-ms").is_none(), "{headers:?}");
    assert!(headers.get("x-should-retry").is_none(), "{headers:?}");
}

/// Exactly one `first_output_timeout` row: `upstream`, `504`, the model.
fn assert_one_deadline_row(h: &Harness) -> ErrorEvent {
    let r = rows(h, "first_output_timeout");
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0].status, Some(504));
    assert_eq!(r[0].provenance, ErrorProvenance::Upstream);
    assert_eq!(r[0].model.as_deref(), Some(MODEL));
    r[0].clone()
}

/// T1: provider A takes 1.5 s to fail under a 1 s deadline: provider B, in
/// the next tier, is never started and the client gets the 504.
#[tokio::test]
async fn no_further_provider_starts_past_the_deadline() {
    let (ra, rb) = (Recorder::default(), Recorder::default());
    let a = upstream(
        ra.clone(),
        Duration::from_millis(1500),
        500,
        json!({"error": {"message": "pa overloaded"}}),
    )
    .await;
    let b = upstream(rb.clone(), Duration::ZERO, 200, image_reply()).await;
    let h = Harness::new(&config(1, &[("pa", &a), ("pb", &b)]));

    let (status, headers, v, took) = generate(&h).await;
    assert_deadline_504(status, &headers, &v, 1);
    assert!(took >= Duration::from_millis(1400), "{took:?}");
    assert!(took < Duration::from_secs(4), "{took:?}");
    assert_eq!((ra.count(), rb.count()), (1, 0));

    // The 504's row keeps A's text; A's own failure row is the only other.
    let row = assert_one_deadline_row(&h);
    assert!(row.message.contains("pa overloaded"), "{row:?}");
    let all = h.db.recent_errors(100).unwrap();
    let others: Vec<_> = all
        .iter()
        .filter(|e| e.kind != "first_output_timeout")
        .collect();
    assert_eq!(others.len(), 1, "{all:?}");
    assert_eq!(others[0].target.as_deref(), Some("api:pa"), "{all:?}");
    assert_eq!(others[0].status, Some(500), "{all:?}");
}

/// T2: one provider with two keys, the first taking 1.5 s to answer `401`
/// under a 1 s deadline: the second key is never sent.
#[tokio::test]
async fn no_next_key_past_the_deadline() {
    let rec = Recorder::default();
    let a = upstream(
        rec.clone(),
        Duration::from_millis(1500),
        401,
        json!({"error": {"message": "bad key"}}),
    )
    .await;
    let h = Harness::new(&config(1, &[("pa", &a)]));
    h.add_key("pa", "sk-deadline-key-0001");
    h.add_key("pa", "sk-deadline-key-0002");

    let (status, headers, v, took) = generate(&h).await;
    assert_deadline_504(status, &headers, &v, 1);
    assert!(took < Duration::from_secs(4), "{took:?}");
    // Exactly one key went out, whichever the pool tried first.
    assert_eq!(rec.count(), 1);
    let sent: Vec<String> = rec
        .headers
        .lock()
        .iter()
        .filter_map(|h| h.get("authorization")?.to_str().ok().map(str::to_string))
        .collect();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0] == "Bearer sk-deadline-key-0001" || sent[0] == "Bearer sk-deadline-key-0002",
        "{sent:?}"
    );
    // The skipped key leaves no row: only the sent key's 401 and the 504.
    let row = assert_one_deadline_row(&h);
    assert!(row.message.contains("bad key"), "{row:?}");
    let all = h.db.recent_errors(100).unwrap();
    assert_eq!(
        all.iter()
            .filter(|e| e.target.as_deref() == Some("api:pa"))
            .count(),
        1,
        "{all:?}"
    );
}

/// A harness that counts its image turns and would answer with an image.
#[derive(Default)]
struct CountingHarness {
    turns: Arc<AtomicUsize>,
}

impl CountingHarness {
    fn turn(&self) -> CanonicalStream {
        self.turns.fetch_add(1, Ordering::SeqCst);
        futures::stream::iter(vec![
            Ok(StreamEvent::ImageOutput {
                media_type: "image/png".into(),
                data: "SEFSTkVTUw==".into(),
            }),
            Ok(StreamEvent::Stop {
                reason: "end_turn".into(),
            }),
        ])
        .boxed()
    }
}

#[async_trait]
impl SubscriptionBackend for CountingHarness {
    async fn execute(
        &self,
        _account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        Ok(self.turn())
    }

    async fn execute_images(
        &self,
        _account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        Ok(self.turn())
    }
}

/// T3: an API tier that ends past the 1 s deadline, then a subscription
/// tier: its harness turn is never started and the client gets the 504.
#[tokio::test]
async fn no_harness_turn_starts_past_the_deadline() {
    let ra = Recorder::default();
    let a = upstream(
        ra.clone(),
        Duration::from_millis(1500),
        500,
        json!({"error": {"message": "pa overloaded"}}),
    )
    .await;
    let backend = Arc::new(CountingHarness::default());
    let turns = backend.turns.clone();
    let h = Harness::with(
        &format!(
            r#"
            [server]
            first_output_deadline_secs = 1
            [[accounts]]
            id = "ag-1"
            provider = "antigravity"
            [[api_providers]]
            id = "pa"
            dialect = "openai_chat"
            base_url = "{a}"
            timeout_secs = 30
            [[models]]
            model = "{MODEL}"
            image_generation = true
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["pa"] }}
            [[models.tiers]]
            target = {{ kind = "subscription_pool", provider = "antigravity" }}
            "#
        ),
        HarnessOpts {
            backend: Some(backend),
            ..Default::default()
        },
    );

    let (status, headers, v, took) = generate(&h).await;
    assert_deadline_504(status, &headers, &v, 1);
    assert!(took < Duration::from_secs(4), "{took:?}");
    assert_eq!(ra.count(), 1);
    assert_eq!(turns.load(Ordering::SeqCst), 0);
    assert_one_deadline_row(&h);
}

/// T4: a generation started before the deadline is never cut: it answers
/// after it, within its own `timeout_secs`, and its image is served.
#[tokio::test]
async fn a_generation_in_flight_runs_past_the_deadline() {
    let ra = Recorder::default();
    let a = upstream(ra.clone(), Duration::from_secs(2), 200, image_reply()).await;
    let h = Harness::new(&config(1, &[("pa", &a)]));

    let (status, _, v, took) = generate(&h).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v, image_reply());
    assert!(took >= Duration::from_millis(1900), "{took:?}");
    assert_eq!(ra.count(), 1);
    assert!(rows(&h, "first_output_timeout").is_empty());
}

/// T5: `0` turns the deadline off: the T1 setup fails over to B, which
/// serves the image.
#[tokio::test]
async fn deadline_zero_is_off() {
    let (ra, rb) = (Recorder::default(), Recorder::default());
    let a = upstream(
        ra.clone(),
        Duration::from_millis(1500),
        500,
        json!({"error": {"message": "pa overloaded"}}),
    )
    .await;
    let b = upstream(rb.clone(), Duration::ZERO, 200, image_reply()).await;
    let h = Harness::new(&config(0, &[("pa", &a), ("pb", &b)]));

    let (status, _, v, _) = generate(&h).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v, image_reply());
    assert_eq!((ra.count(), rb.count()), (1, 1));
    assert!(rows(&h, "first_output_timeout").is_empty());
}

/// T6: every target failed well before the deadline: today's
/// every-target-failed 503, never the 504.
#[tokio::test]
async fn every_target_failing_before_the_deadline_keeps_the_503() {
    let (ra, rb) = (Recorder::default(), Recorder::default());
    let a = upstream(
        ra.clone(),
        Duration::ZERO,
        500,
        json!({"error": {"message": "pa down"}}),
    )
    .await;
    let b = upstream(
        rb.clone(),
        Duration::ZERO,
        500,
        json!({"error": {"message": "pb down"}}),
    )
    .await;
    let h = Harness::new(&config(30, &[("pa", &a), ("pb", &b)]));

    let (status, _, v, _) = generate(&h).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    let msg = v["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.starts_with("every target failed"), "{v}");
    assert_eq!((ra.count(), rb.count()), (1, 1));
    assert!(rows(&h, "first_output_timeout").is_empty());
}

/// T7: the image-less cap is a definitive answer: A answers image-less at
/// once, B starts before the 1 s deadline and answers image-less after it;
/// the client gets the 422 `no_image_generated`, never the 504.
#[tokio::test]
async fn the_no_image_cap_keeps_its_422_past_the_deadline() {
    let (ra, rb) = (Recorder::default(), Recorder::default());
    let a = upstream(ra.clone(), Duration::ZERO, 200, json!({"data": []})).await;
    let b = upstream(
        rb.clone(),
        Duration::from_millis(1500),
        200,
        json!({"data": []}),
    )
    .await;
    let h = Harness::new(&config(1, &[("pa", &a), ("pb", &b)]));

    let (status, _, v, took) = generate(&h).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["error"]["code"], "no_image_generated", "{v}");
    assert!(took >= Duration::from_millis(1400), "{took:?}");
    assert_eq!((ra.count(), rb.count()), (1, 1));
    assert!(rows(&h, "first_output_timeout").is_empty());
}

/// A harness whose image turns answer in text only (no image): turn `n`
/// (from 0) first waits `delays[n]` (none past the list).
struct ImagelessHarness {
    turns: Arc<AtomicUsize>,
    delays: Vec<Duration>,
}

impl ImagelessHarness {
    async fn turn(&self) -> CanonicalStream {
        let n = self.turns.fetch_add(1, Ordering::SeqCst);
        if let Some(d) = self.delays.get(n) {
            tokio::time::sleep(*d).await;
        }
        futures::stream::iter(vec![
            Ok(StreamEvent::TextDelta {
                text: "no picture".into(),
            }),
            Ok(StreamEvent::Stop {
                reason: "end_turn".into(),
            }),
        ])
        .boxed()
    }
}

#[async_trait]
impl SubscriptionBackend for ImagelessHarness {
    async fn execute(
        &self,
        _account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        Ok(self.turn().await)
    }

    async fn execute_images(
        &self,
        _account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        Ok(self.turn().await)
    }
}

/// T7 for harness turns: the first image-less turn answers at once, the
/// second starts before the 1 s deadline and answers image-less after it.
/// That reaches the cap, so the client gets the 422 `no_image_generated`,
/// never the 504.
#[tokio::test]
async fn the_harness_no_image_cap_keeps_its_422_past_the_deadline() {
    let backend = Arc::new(ImagelessHarness {
        turns: Arc::default(),
        delays: vec![Duration::ZERO, Duration::from_millis(1500)],
    });
    let turns = backend.turns.clone();
    let h = Harness::with(
        &format!(
            r#"
            [server]
            first_output_deadline_secs = 1
            [[accounts]]
            id = "ag-1"
            provider = "antigravity"
            [[accounts]]
            id = "ag-2"
            provider = "antigravity"
            [[models]]
            model = "{MODEL}"
            image_generation = true
            [[models.tiers]]
            target = {{ kind = "subscription_pool", provider = "antigravity" }}
            "#
        ),
        HarnessOpts {
            backend: Some(backend),
            ..Default::default()
        },
    );

    let (status, _, v, took) = generate(&h).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["error"]["code"], "no_image_generated", "{v}");
    assert!(took >= Duration::from_millis(1400), "{took:?}");
    assert_eq!(turns.load(Ordering::SeqCst), 2);
    assert!(rows(&h, "first_output_timeout").is_empty());
}
