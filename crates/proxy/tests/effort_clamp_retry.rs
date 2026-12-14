//! An upstream `400` that rejects the request's reasoning effort and names
//! the efforts it supports is retried once on the same key at the nearest
//! supported effort. The retry is bounded, installs no lock and no breaker,
//! and is recorded as `effort_clamped_retry`.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use common::*;
use pill_router_proxy::BreakerState;
use serde_json::{Value, json};

const MODEL: &str = "reasoner-1";

const EFFORT_400: &str =
    "Unsupported reasoning_effort for this model. Supported values: none, low, high, xhigh, max.";

fn effort_400() -> Value {
    json!({"error": {
        "message": EFFORT_400,
        "type": "unsupported_parameter",
        "code": "unsupported_parameter"
    }})
}

fn completion() -> Value {
    json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "created": 1,
        "model": MODEL,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
    })
}

/// An OpenAI chat upstream that accepts only the efforts in `accepted`,
/// answering the reasoning-effort 400 otherwise.
async fn upstream(rec: &Recorder, accepted: &'static [&'static str]) -> String {
    let rec = rec.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                let body: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
                match body["reasoning_effort"].as_str() {
                    Some(e) if !accepted.contains(&e) => json_resp(400, effort_400()),
                    _ => json_resp(200, completion()),
                }
            }
        }),
    );
    spawn(app).await
}

fn harness(base: &str) -> Harness {
    let toml = format!(
        r#"
        [[api_providers]]
        id = "up"
        dialect = "openai_chat"
        base_url = "{base}/v1"
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["up"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("up", "sk-test-key-0001");
    h
}

fn request(effort: &str) -> Value {
    json!({
        "model": MODEL,
        "reasoning_effort": effort,
        "messages": [{"role": "user", "content": "hi"}]
    })
}

fn efforts(rec: &Recorder) -> Vec<String> {
    rec.bodies
        .lock()
        .iter()
        .map(|b| {
            b["reasoning_effort"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

fn assert_unpoisoned(h: &Harness) {
    let now = h.router.now();
    assert!(h.router.locks().get("api:up", now).is_none());
    assert!(
        h.router
            .locks()
            .get(&format!("api:up:{MODEL}"), now)
            .is_none()
    );
    assert_eq!(
        h.state.pool.breaker_state("up", MODEL),
        BreakerState::Closed
    );
}

fn clamp_events(h: &Harness) -> usize {
    h.db.recent_errors(50)
        .unwrap()
        .iter()
        .filter(|e| e.kind == "effort_clamped_retry" && e.status == Some(400))
        .count()
}

#[tokio::test]
async fn rejected_effort_is_retried_once_at_the_nearest_supported_effort() {
    let rec = Recorder::default();
    let base = upstream(&rec, &["none", "low", "high", "xhigh", "max"]).await;
    let h = harness(&base);

    let (st, _, body) = h.post("/v1/chat/completions", request("medium")).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "ok");
    assert_eq!(efforts(&rec), vec!["medium", "high"]);
    // Everything but the effort is resent as is.
    let bodies = rec.bodies.lock().clone();
    assert_eq!(bodies[0]["messages"], bodies[1]["messages"]);
    assert_unpoisoned(&h);
    assert_eq!(clamp_events(&h), 1);

    // The next request still reaches the same provider.
    let (st, _, _) = h.post("/v1/chat/completions", request("low")).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rec.count(), 3);
}

#[tokio::test]
async fn a_second_rejection_is_relayed_without_another_retry() {
    let rec = Recorder::default();
    // Rejects every effort, even the ones it lists.
    let base = upstream(&rec, &[]).await;
    let h = harness(&base);

    let (st, _, body) = h.post("/v1/chat/completions", request("medium")).await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(efforts(&rec), vec!["medium", "high"]);
    assert!(String::from_utf8_lossy(&body).contains("Supported values"));
    assert_eq!(clamp_events(&h), 1);
}

#[tokio::test]
async fn no_retry_when_no_safe_effort_exists() {
    let rec = Recorder::default();
    let base = upstream(&rec, &["low", "high"]).await;
    let h = harness(&base);

    // `none` is never turned into thinking.
    let (st, _, _) = h.post("/v1/chat/completions", request("none")).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(efforts(&rec), vec!["none"]);
    // An effort the upstream lists is not retried either.
    let (st, _, _) = h.post("/v1/chat/completions", request("xhigh")).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(efforts(&rec), vec!["none", "xhigh"]);
    assert_eq!(clamp_events(&h), 0);
}
