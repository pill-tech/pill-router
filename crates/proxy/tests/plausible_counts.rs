//! A token count beyond any real reply is saved as 0 and not priced: it
//! never trips a spend cap or fills a caller key's spend, and the reply's
//! other counts keep their price.

mod common;

use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request};
use axum::routing::post;
use axum::{Extension, Router};
use chrono::{Duration, Utc};
use common::*;
use futures::StreamExt;
use pill_router_core::storage::NewApiKey;
use pill_router_core::usage::{MAX_TOKEN_COUNT, UsageRollup};
use pill_router_core::{AccountConfig, CallerIdentity};
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ExecContext, ExecError, StreamEvent, SubscriptionBackend,
    Usage,
};
use serde_json::{Value, json};
use std::sync::Arc;

const MODEL: &str = "test-model";
const ABSURD: u64 = 5_000_000_000_000_000_000;
/// 50 input tokens at $2 per million.
const INPUT_USD: f64 = 0.0001;
const WARNING: &str = "implausible token counts";

/// One paid provider with a daily and a monthly cap.
fn capped(base: &str, image: bool) -> Harness {
    Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "paid"
        dialect = "openai_chat"
        base_url = "{base}"
        daily_cap_usd = 5.0
        monthly_cap_usd = 50.0
        [api_providers.pricing]
        input_per_mtok = 2.0
        output_per_mtok = 10.0
        per_image = 0.1
        [[models]]
        model = "{MODEL}"
        image_generation = {image}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["paid"] }}
        "#
    ))
}

/// The proxy as a caller with its own API key sees it.
fn as_caller(h: &Harness) -> Router {
    let (key, _) =
        h.db.create_api_key(&NewApiKey {
            name: "ci".into(),
            allowed_models: vec![MODEL.into()],
            ..Default::default()
        })
        .unwrap();
    h.app.clone().layer(Extension(CallerIdentity {
        api_key_id: Some(key.id),
        allowed_models: key.allowed_models,
        private: false,
    }))
}

async fn call(app: &Router, path: &str, body: &Value) -> (u16, String) {
    let req = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (s, _, out) = send(app.clone(), req).await;
    (s.as_u16(), String::from_utf8_lossy(&out).into_owned())
}

/// An upstream answering every request to `path` with `reply`.
async fn upstream(path: &str, rec: Recorder, reply: Value) -> String {
    let answer = post(move |h: HeaderMap, b: Bytes| {
        let (rec, reply) = (rec.clone(), reply.clone());
        async move {
            rec.record(&h, &b);
            json_resp(200, reply)
        }
    });
    spawn(Router::new().route(path, answer)).await
}

fn rows(h: &Harness) -> Vec<UsageRollup> {
    h.db.usage_since(Utc::now() - Duration::hours(1)).unwrap()
}

/// After `n` such requests: the paid money is the price of their input
/// alone, in the ledger, against the caps and on the caller's key.
fn assert_only_input_paid(h: &Harness, n: u64) {
    let rows = rows(h);
    let sum = |f: fn(&UsageRollup) -> u64| rows.iter().map(f).sum::<u64>();
    assert_eq!(sum(|r| r.requests), n, "{rows:?}");
    assert_eq!(sum(|r| r.input_tokens), 50 * n, "{rows:?}");
    assert_eq!(sum(|r| r.output_tokens), 0, "{rows:?}");
    let want = INPUT_USD * n as f64;
    for (what, usd) in [
        ("paid", rows.iter().map(|r| r.actual_api_usd).sum::<f64>()),
        ("equiv", rows.iter().map(|r| r.api_equiv_usd).sum::<f64>()),
        ("today", h.state.pool.spend_today("paid")),
        ("month", h.state.pool.spend_month("paid")),
        ("key", h.db.list_api_keys().unwrap()[0].spent_usd),
    ] {
        assert!((usd - want).abs() < 1e-12, "{what}: {usd}, not {want}");
    }
}

/// The warnings logged so far: one per request, naming what was dropped and
/// neither the count nor the caller.
fn assert_warned(h: &Harness, logs: &LogCapture, n: usize, target: &str, dropped: &str) {
    let text = logs.text();
    let warnings: Vec<_> = text.lines().filter(|l| l.contains(WARNING)).collect();
    assert_eq!(warnings.len(), n, "{warnings:?}");
    for w in warnings {
        assert!(w.contains("WARN"), "{w}");
        for part in [
            format!("target={target}"),
            format!("model={MODEL}"),
            format!("dropped={dropped}"),
        ] {
            assert!(w.split_whitespace().any(|t| t == part), "{part}: {w}");
        }
        assert!(!w.contains(&ABSURD.to_string()), "{w}");
        for key in h.db.list_api_keys().unwrap() {
            assert!(!w.contains(&key.id), "{w}");
        }
    }
}

#[tokio::test]
async fn an_absurd_chat_count_never_trips_the_spend_cap() {
    let rec = Recorder::default();
    let base = upstream(
        "/chat/completions",
        rec.clone(),
        json!({"id": "c1", "object": "chat.completion", "model": MODEL,
            "choices": [{"index": 0, "finish_reason": "stop",
                "message": {"role": "assistant", "content": "hi"}}],
            "usage": {"prompt_tokens": 50, "completion_tokens": ABSURD}}),
    )
    .await;
    let h = capped(&base, false);
    let app = as_caller(&h);
    let (logs, _guard) = LogCapture::start();
    let body = json!({"model": MODEL, "messages": [{"role": "user", "content": "x"}]});
    for n in 1..=2 {
        let (s, out) = call(&app, "/v1/chat/completions", &body).await;
        assert_eq!(s, 200, "request {n}: {out}");
        // The caller is told what the upstream said.
        assert!(out.contains(&ABSURD.to_string()), "{out}");
        assert_eq!(rec.count(), n, "request {n} is served by the provider");
        assert_only_input_paid(&h, n as u64);
        assert_warned(&h, &logs, n, "api:paid", "output");
    }
}

#[tokio::test]
async fn an_absurd_count_of_an_empty_image_reply_never_trips_the_spend_cap() {
    let rec = Recorder::default();
    let base = upstream(
        "/images/generations",
        rec.clone(),
        json!({"created": 1, "data": [],
            "usage": {"input_tokens": 50, "output_tokens": ABSURD}}),
    )
    .await;
    let h = capped(&base, true);
    let app = as_caller(&h);
    let (logs, _guard) = LogCapture::start();
    let body = json!({"model": MODEL, "prompt": "a red fox"});
    for n in 1..=2 {
        let (_, out) = call(&app, "/v1/images/generations", &body).await;
        assert!(out.contains("no_image_generated"), "request {n}: {out}");
        assert_eq!(rec.count(), n, "request {n} reaches the provider");
        assert_only_input_paid(&h, n as u64);
        assert_warned(&h, &logs, n, "api:paid", "output");
    }
}

/// A harness that reports `usage` with its one-word reply.
struct Reports(Usage);

#[async_trait]
impl SubscriptionBackend for Reports {
    async fn execute(
        &self,
        _account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        Ok(futures::stream::iter(vec![
            Ok(StreamEvent::TextDelta { text: "hi".into() }),
            Ok(StreamEvent::Usage { usage: self.0 }),
            Ok(StreamEvent::Stop {
                reason: "end_turn".into(),
            }),
        ])
        .boxed())
    }
}

/// The value of a subscription reply leaves such a count out too, and one at
/// the limit is still valued, with no warning.
#[tokio::test]
async fn a_subscription_reply_is_not_valued_for_an_absurd_count() {
    let price = |input: u64, output: u64| {
        let p = pill_router_core::pricing::builtin_reference_pricing(MODEL);
        pill_router_core::pricing::token_cost_usd(&p, input, output, 0, 0)
    };
    for (output, want, warnings) in [
        (MAX_TOKEN_COUNT, price(50, MAX_TOKEN_COUNT), 0),
        (MAX_TOKEN_COUNT + 1, price(50, 0), 1),
        (ABSURD, price(50, 0), 1),
    ] {
        let h = Harness::with(
            &format!(
                r#"
                [[accounts]]
                id = "sub"
                provider = "claude_code"
                [[models]]
                model = "{MODEL}"
                [[models.tiers]]
                target = {{ kind = "subscription_pool", provider = "claude_code" }}
                "#
            ),
            HarnessOpts {
                backend: Some(Arc::new(Reports(Usage {
                    input_tokens: 50,
                    output_tokens: output,
                    ..Default::default()
                }))),
                ..Default::default()
            },
        );
        let (logs, _guard) = LogCapture::start();
        let body = json!({"model": MODEL, "messages": [{"role": "user", "content": "x"}]});
        let (s, out) = call(&h.app, "/v1/chat/completions", &body).await;
        assert_eq!(s, 200, "{output}: {out}");
        let rows = rows(&h);
        assert_eq!(rows.len(), 1, "{output}: {rows:?}");
        assert!(want > 0.0);
        assert!(
            (rows[0].api_equiv_usd - want).abs() < want * 1e-9,
            "{output}: {}, not {want}",
            rows[0].api_equiv_usd
        );
        assert_eq!(rows[0].actual_api_usd, 0.0, "{output}");
        assert_warned(&h, &logs, warnings, "acct:sub", "output");
    }
}
