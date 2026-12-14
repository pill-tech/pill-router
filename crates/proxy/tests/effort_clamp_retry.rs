//! An upstream `400` that rejects the request's reasoning effort and names
//! the efforts it supports is retried once on the same key at the nearest
//! supported effort. The retry is bounded, installs no lock and no breaker,
//! and is recorded as `effort_clamped_retry` once per learned clamp. A
//! successful clamp is remembered for a while, so later requests for that
//! effort are sent at the clamped one straight away.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use chrono::{Duration as ChronoDuration, TimeZone, Utc};
use common::*;
use pill_router_core::{ManualClock, RouterConfig};
use pill_router_proxy::BreakerState;
use pill_router_proxy::state::EFFORT_CLAMP_MEMO_TTL_SECS;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const MODEL: &str = "reasoner-1";

const ALL_BUT_MEDIUM: &[&str] = &["none", "low", "high", "xhigh", "max"];

fn effort_400(listed: &[&str]) -> Value {
    json!({"error": {
        "message": format!(
            "Unsupported reasoning_effort for this model. Supported values: {}.",
            listed.join(", ")
        ),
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

/// What the mock upstream accepts, and what its 400 says it supports; or,
/// while `fault` is set, the one answer it gives to every request.
#[derive(Clone)]
struct Efforts {
    lists: Arc<Mutex<(Vec<&'static str>, Vec<&'static str>)>>,
    fault: Arc<Mutex<Option<(u16, Value)>>>,
}

impl Efforts {
    fn new(accepted: &[&'static str], listed: &[&'static str]) -> Self {
        Self {
            lists: Arc::new(Mutex::new((accepted.to_vec(), listed.to_vec()))),
            fault: Arc::default(),
        }
    }

    fn set(&self, accepted: &[&'static str], listed: &[&'static str]) {
        *self.lists.lock().unwrap() = (accepted.to_vec(), listed.to_vec());
    }

    fn fail_with(&self, status: u16, body: Value) {
        *self.fault.lock().unwrap() = Some((status, body));
    }
}

/// An OpenAI chat upstream that accepts only the efforts `efforts` accepts,
/// answering the reasoning-effort 400 (naming its listed efforts) otherwise.
async fn upstream(rec: &Recorder, efforts: &Efforts) -> String {
    let rec = rec.clone();
    let efforts = efforts.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            let efforts = efforts.clone();
            async move {
                rec.record(&h, &b);
                let body: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
                if let Some((status, fault)) = efforts.fault.lock().unwrap().clone() {
                    return json_resp(status, fault);
                }
                let (accepted, listed) = efforts.lists.lock().unwrap().clone();
                match body["reasoning_effort"].as_str() {
                    Some(e) if !accepted.contains(&e) => json_resp(400, effort_400(&listed)),
                    _ => json_resp(200, completion()),
                }
            }
        }),
    );
    spawn(app).await
}

fn config(base: &str) -> String {
    // One failure would open the breaker, so an unpoisoned breaker means the
    // rejected effort was never counted as one.
    format!(
        r#"
        [[api_providers]]
        id = "up"
        dialect = "openai_chat"
        base_url = "{base}/v1"
        [api_providers.breaker]
        failure_threshold = 1
        cooldown_secs = 30
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["up"] }}
        "#
    )
}

fn harness_with(base: &str, opts: HarnessOpts) -> Harness {
    let h = Harness::with(&config(base), opts);
    h.add_key("up", "sk-test-key-0001");
    h
}

fn harness(base: &str) -> Harness {
    harness_with(base, HarnessOpts::default())
}

fn request(effort: &str) -> Value {
    json!({
        "model": MODEL,
        "reasoning_effort": effort,
        "messages": [{"role": "user", "content": "hi"}]
    })
}

async fn chat(h: &Harness, effort: &str) -> StatusCode {
    let (st, _, body) = h.post("/v1/chat/completions", request(effort)).await;
    if st == StatusCode::OK {
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["choices"][0]["message"]["content"], "ok");
    }
    st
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
    let health = h.state.pool.status(&h.state.config.current());
    let up = health.iter().find(|p| p.id == "up").unwrap();
    assert_eq!(up.consecutive_failures, 0);
    assert_eq!(up.breaker, BreakerState::Closed);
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
    let base = upstream(&rec, &Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM)).await;
    let h = harness(&base);

    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["medium", "high"]);
    // Everything but the effort is resent as is.
    let bodies = rec.bodies.lock().clone();
    assert_eq!(bodies[0]["messages"], bodies[1]["messages"]);
    assert_unpoisoned(&h);
    assert_eq!(clamp_events(&h), 1);
    assert_eq!(h.state.effort_clamp_memo.len(), 1);

    // The next request still reaches the same provider.
    assert_eq!(chat(&h, "low").await, StatusCode::OK);
    assert_eq!(rec.count(), 3);
}

#[tokio::test]
async fn a_learned_clamp_is_sent_directly_and_recorded_once() {
    let rec = Recorder::default();
    let base = upstream(&rec, &Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM)).await;
    let h = harness(&base);

    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["medium", "high"]);
    assert_eq!(clamp_events(&h), 1);
    // Later requests for the same effort, in any case, skip the rejection.
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(chat(&h, "MEDIUM").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["medium", "high", "high", "high"]);
    assert_eq!(clamp_events(&h), 1);
    assert_unpoisoned(&h);
    // Other efforts are untouched.
    assert_eq!(chat(&h, "low").await, StatusCode::OK);
    assert_eq!(rec.last_body()["reasoning_effort"], "low");
}

#[tokio::test]
async fn a_learned_clamp_expires_and_the_requested_effort_is_probed_again() {
    let t0 = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let rec = Recorder::default();
    let base = upstream(&rec, &Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM)).await;
    let h = harness_with(
        &base,
        HarnessOpts {
            clock: Some(clock.clone()),
            ..Default::default()
        },
    );

    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    clock.advance(ChronoDuration::seconds(EFFORT_CLAMP_MEMO_TTL_SECS - 1));
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["medium", "high", "high"]);
    // A hit never extends the entry: at its TTL the effort is probed again.
    clock.advance(ChronoDuration::seconds(1));
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(
        efforts(&rec),
        vec!["medium", "high", "high", "medium", "high"]
    );
    assert_eq!(clamp_events(&h), 2);
    assert_unpoisoned(&h);
}

#[tokio::test]
async fn a_stale_clamp_is_forgotten_and_the_request_recovers() {
    let rec = Recorder::default();
    let up = Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM);
    let base = upstream(&rec, &up).await;
    let h = harness(&base);

    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(h.state.effort_clamp_memo.len(), 1);
    // The model now takes `medium` and refuses `high`, while still listing it.
    up.set(&["none", "low", "medium"], ALL_BUT_MEDIUM);
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["medium", "high", "high", "medium"]);
    assert!(h.state.effort_clamp_memo.is_empty());
    // Nothing new was learned.
    assert_eq!(clamp_events(&h), 1);
    assert_unpoisoned(&h);
    // The next request goes straight out as asked.
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(
        efforts(&rec),
        vec!["medium", "high", "high", "medium", "medium"]
    );
}

#[tokio::test]
async fn a_stale_clamp_recovers_as_asked_when_the_requested_effort_is_listed_again() {
    let rec = Recorder::default();
    let up = Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM);
    let base = upstream(&rec, &up).await;
    let h = harness(&base);

    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    // `high` is now refused and `medium` listed: `xhigh` is as near to the
    // refused `high` as `medium` is, but the request asked for `medium`.
    up.set(&["low", "medium", "xhigh"], &["low", "medium", "xhigh"]);
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["medium", "high", "high", "medium"]);
    assert!(h.state.effort_clamp_memo.is_empty());
    assert_eq!(clamp_events(&h), 1);
    assert_unpoisoned(&h);
}

#[tokio::test]
async fn a_transient_error_on_a_clamped_send_keeps_the_clamp() {
    let rec = Recorder::default();
    let up = Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM);
    let base = upstream(&rec, &up).await;
    let h = harness(&base);

    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(h.state.effort_clamp_memo.len(), 1);
    up.fail_with(
        503,
        json!({"error": {"message": "overloaded", "type": "server_error"}}),
    );
    assert_ne!(chat(&h, "medium").await, StatusCode::OK);
    // Inspected before any later send: the open breaker (threshold 1) is
    // the transient failure's business, not the clamp's.
    assert_eq!(h.state.effort_clamp_memo.len(), 1);
    let sent = efforts(&rec);
    assert!(sent.len() >= 3, "{sent:?}");
    assert!(sent[2..].iter().all(|e| e == "high"), "{sent:?}");
    assert_eq!(clamp_events(&h), 1);
}

#[tokio::test]
async fn a_422_on_a_clamped_send_evicts_without_a_retry() {
    let rec = Recorder::default();
    let up = Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM);
    let base = upstream(&rec, &up).await;
    let h = harness(&base);

    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    up.fail_with(422, effort_400(&["low", "medium", "xhigh"]));
    assert_eq!(chat(&h, "medium").await, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(efforts(&rec), vec!["medium", "high", "high"]);
    assert!(h.state.effort_clamp_memo.is_empty());
    assert_eq!(clamp_events(&h), 1);
    assert_unpoisoned(&h);
}

#[tokio::test]
async fn an_unrelated_400_on_a_clamped_send_evicts_and_is_relayed_as_is() {
    let rec = Recorder::default();
    let up = Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM);
    let base = upstream(&rec, &up).await;
    let h = harness(&base);

    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    up.fail_with(
        400,
        json!({"error": {
            "message": "Invalid 'max_tokens': integer above maximum value. Supported values: low, medium, xhigh.",
            "type": "invalid_request_error",
            "param": "max_tokens"
        }}),
    );
    let (st, _, body) = h.post("/v1/chat/completions", request("medium")).await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert!(String::from_utf8_lossy(&body).contains("max_tokens"));
    assert_eq!(efforts(&rec), vec!["medium", "high", "high"]);
    assert!(h.state.effort_clamp_memo.is_empty());
    assert_eq!(clamp_events(&h), 1);
    assert_unpoisoned(&h);
}

#[tokio::test]
async fn a_stale_clamp_is_relearned_when_the_supported_list_moved() {
    let rec = Recorder::default();
    let up = Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM);
    let base = upstream(&rec, &up).await;
    let h = harness(&base);

    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    up.set(&["low"], &["low"]);
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["medium", "high", "high", "low"]);
    assert_eq!(clamp_events(&h), 2);
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["medium", "high", "high", "low", "low"]);
    assert_eq!(clamp_events(&h), 2);
    assert_unpoisoned(&h);
}

#[tokio::test]
async fn a_config_change_forgets_learned_clamps() {
    let rec = Recorder::default();
    let base = upstream(&rec, &Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM)).await;
    let h = harness(&base);

    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["medium", "high"]);
    let rev = h.state.config.revision();
    h.state
        .config
        .replace(RouterConfig::parse(&config(&base)).unwrap())
        .unwrap();
    assert!(h.state.config.revision() > rev);
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["medium", "high", "medium", "high"]);
    assert_eq!(clamp_events(&h), 2);
}

#[tokio::test]
async fn a_second_rejection_is_relayed_without_another_retry() {
    let rec = Recorder::default();
    // Rejects every effort, even the ones it lists.
    let base = upstream(&rec, &Efforts::new(&[], ALL_BUT_MEDIUM)).await;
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
    // A clamp that failed is never remembered: the next request starts over.
    assert!(h.state.effort_clamp_memo.is_empty());
    assert_eq!(chat(&h, "medium").await, StatusCode::BAD_REQUEST);
    assert_eq!(efforts(&rec), vec!["medium", "high", "medium", "high"]);
    assert_eq!(clamp_events(&h), 2);
    assert!(h.state.effort_clamp_memo.is_empty());
    assert_unpoisoned(&h);
}

#[tokio::test]
async fn no_retry_when_no_safe_effort_exists() {
    let rec = Recorder::default();
    // Refuses `none` without listing it, and refuses `xhigh` while listing it.
    let base = upstream(
        &rec,
        &Efforts::new(&["low", "high"], &["low", "high", "xhigh"]),
    )
    .await;
    let h = harness(&base);

    // `none` is never turned into thinking.
    assert_eq!(chat(&h, "none").await, StatusCode::BAD_REQUEST);
    assert_eq!(efforts(&rec), vec!["none"]);
    // An effort the upstream lists is not retried either.
    assert_eq!(chat(&h, "xhigh").await, StatusCode::BAD_REQUEST);
    assert_eq!(efforts(&rec), vec!["none", "xhigh"]);
    assert_eq!(clamp_events(&h), 0);
    assert!(h.state.effort_clamp_memo.is_empty());
    assert_unpoisoned(&h);
}
