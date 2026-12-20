//! An upstream `400` that rejects the request's reasoning effort and names
//! the efforts it supports is retried once on the same key at the nearest
//! supported effort. The retry is bounded, installs no lock and no breaker,
//! and is recorded as `effort_clamped_retry` once per learned clamp. A
//! successful clamp is remembered for a while, so later requests for that
//! effort are sent at the clamped one straight away, and the efforts the
//! upstream named are listed in `GET /v1/capabilities` meanwhile.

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

/// `(effort, status, body)`: the answer to requests at that effort.
type EffortFault = Option<(&'static str, u16, Value)>;

/// What the mock upstream accepts, and what its 400 says it supports; or,
/// while `fault` is set, the one answer it gives to every request; or, while
/// `effort_fault` is set, the answer it gives to requests at that effort.
#[derive(Clone)]
struct Efforts {
    lists: Arc<Mutex<(Vec<&'static str>, Vec<&'static str>)>>,
    fault: Arc<Mutex<Option<(u16, Value)>>>,
    effort_fault: Arc<Mutex<EffortFault>>,
    /// While set, a body with a `service_tier` gets a 400 with this message.
    refuse_tier: Arc<Mutex<Option<&'static str>>>,
}

impl Efforts {
    fn new(accepted: &[&'static str], listed: &[&'static str]) -> Self {
        Self {
            lists: Arc::new(Mutex::new((accepted.to_vec(), listed.to_vec()))),
            fault: Arc::default(),
            effort_fault: Arc::default(),
            refuse_tier: Arc::default(),
        }
    }

    fn set(&self, accepted: &[&'static str], listed: &[&'static str]) {
        *self.lists.lock().unwrap() = (accepted.to_vec(), listed.to_vec());
    }

    fn fail_with(&self, status: u16, body: Value) {
        *self.fault.lock().unwrap() = Some((status, body));
    }

    fn refuse_tier(&self, message: Option<&'static str>) {
        *self.refuse_tier.lock().unwrap() = message;
    }

    fn fail_effort_with(&self, effort: &'static str, status: u16, body: Value) {
        *self.effort_fault.lock().unwrap() = Some((effort, status, body));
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
                let refusal = *efforts.refuse_tier.lock().unwrap();
                if let Some(message) = refusal
                    && body.get("service_tier").is_some()
                {
                    return json_resp(
                        400,
                        json!({"error": {
                            "message": message,
                            "type": "invalid_request_error"
                        }}),
                    );
                }
                if let Some((effort, status, fault)) = efforts.effort_fault.lock().unwrap().clone()
                    && body["reasoning_effort"].as_str() == Some(effort)
                {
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

/// The efforts `GET /v1/capabilities` lists for [`MODEL`] (`None`: omitted).
/// A learned ladder never carries a default.
async fn listed_efforts(h: &Harness) -> Option<Vec<String>> {
    let (st, _, body) = h.get("/v1/capabilities").await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let text = String::from_utf8_lossy(&body);
    assert!(
        !text.contains("127.0.0.1") && !text.contains("sk-test"),
        "{text}"
    );
    let v: Value = serde_json::from_slice(&body).unwrap();
    let m = v["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == MODEL)
        .unwrap()
        .clone();
    assert!(m.get("default_effort").is_none(), "{m}");
    m.get("efforts").map(|e| {
        e.as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap().to_string())
            .collect()
    })
}

fn ladder(efforts: &[&str]) -> Option<Vec<String>> {
    Some(efforts.iter().map(|e| e.to_string()).collect())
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
    assert_eq!(listed_efforts(&h).await, None);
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
async fn a_refused_speed_tier_keeps_the_clamp() {
    let rec = Recorder::default();
    let up = Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM);
    let base = upstream(&rec, &up).await;
    let h = harness(&base);

    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(h.state.effort_clamp_memo.len(), 1);
    // The clamped send is refused for its tier alone: the speed retry keeps
    // the clamped effort, and the clamp stays learnt.
    up.refuse_tier(Some("Unsupported value for service_tier on this model."));
    let mut req = request("medium");
    req["service_tier"] = json!("priority");
    let (st, hd, body) = h.post("/v1/chat/completions", req).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(efforts(&rec), vec!["medium", "high", "high", "high"]);
    let bodies = rec.bodies.lock().clone();
    assert_eq!(bodies[2]["service_tier"], "priority");
    assert!(bodies[3].get("service_tier").is_none());
    assert_eq!(
        hd.get("x-pill-router-speed").and_then(|v| v.to_str().ok()),
        Some("standard")
    );
    assert_eq!(h.state.effort_clamp_memo.len(), 1);
    assert_eq!(clamp_events(&h), 1);
    assert_unpoisoned(&h);
    // The next request still goes out clamped straight away.
    up.refuse_tier(None);
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(
        efforts(&rec),
        vec!["medium", "high", "high", "high", "high"]
    );
}

#[tokio::test]
async fn a_refused_router_default_in_camel_case_keeps_the_clamp() {
    let rec = Recorder::default();
    let up = Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM);
    let base = upstream(&rec, &up).await;
    let h = harness(&base);

    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(h.state.effort_clamp_memo.len(), 1);
    // A strict upstream names the field in camelCase: still about the tier
    // alone, so the clamped send's `default` is dropped and the clamp stays.
    up.refuse_tier(Some("unknown field `serviceTier`"));
    let mut req = request("medium");
    req["service_tier"] = json!("default");
    let (st, hd, body) = h.post("/v1/chat/completions", req).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(efforts(&rec), vec!["medium", "high", "high", "high"]);
    let bodies = rec.bodies.lock().clone();
    assert_eq!(bodies[2]["service_tier"], "default");
    assert!(bodies[3].get("service_tier").is_none());
    assert_eq!(
        hd.get("x-pill-router-speed").and_then(|v| v.to_str().ok()),
        Some("standard")
    );
    assert_eq!(h.state.effort_clamp_memo.len(), 1);
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    assert_eq!(clamp_events(&h), 1);
    assert_unpoisoned(&h);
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
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    up.fail_with(422, effort_400(&["low", "medium", "xhigh"]));
    assert_eq!(chat(&h, "medium").await, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(efforts(&rec), vec!["medium", "high", "high"]);
    assert!(h.state.effort_clamp_memo.is_empty());
    // The refused clamp's ladder is stale too.
    assert_eq!(listed_efforts(&h).await, None);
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
    // The newly named ladder replaces the stale one.
    assert_eq!(listed_efforts(&h).await, ladder(&["low"]));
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

#[tokio::test]
async fn capabilities_list_a_verified_ladder_and_keep_it_for_listed_efforts() {
    let rec = Recorder::default();
    let base = upstream(&rec, &Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM)).await;
    let h = harness(&base);

    // Nothing is known before a clamp.
    assert_eq!(listed_efforts(&h).await, None);
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["medium", "high"]);
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    // An effort the ladder lists, served as is, keeps it.
    assert_eq!(chat(&h, "high").await, StatusCode::OK);
    assert_eq!(chat(&h, "none").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["medium", "high", "high", "none"]);
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    // So does a proactive clamp, without refreshing it.
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    assert_eq!(clamp_events(&h), 1);
    assert_unpoisoned(&h);
}

#[tokio::test]
async fn capabilities_drop_a_ladder_once_an_unlisted_effort_is_served() {
    let rec = Recorder::default();
    let up = Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM);
    let base = upstream(&rec, &up).await;
    let h = harness(&base);

    // `minimal` is clamped to `low`, learning the ladder.
    assert_eq!(chat(&h, "minimal").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["minimal", "low"]);
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    // The model now takes `medium`, which the ladder lacks: it is stale.
    up.set(
        &["none", "low", "medium", "high", "xhigh", "max"],
        ALL_BUT_MEDIUM,
    );
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["minimal", "low", "medium"]);
    assert_eq!(listed_efforts(&h).await, None);
    // The clamp for `minimal` itself is still held.
    assert_eq!(h.state.effort_clamp_memo.len(), 1);
    assert_eq!(chat(&h, "minimal").await, StatusCode::OK);
    assert_eq!(rec.last_body()["reasoning_effort"], "low");
    assert_unpoisoned(&h);
}

#[tokio::test]
async fn capabilities_list_no_ladder_from_a_failed_clamp() {
    let rec = Recorder::default();
    let up = Efforts::new(&[], ALL_BUT_MEDIUM);
    let base = upstream(&rec, &up).await;
    let h = harness(&base);

    // Rejected, clamped, rejected again: nothing learned.
    assert_eq!(chat(&h, "medium").await, StatusCode::BAD_REQUEST);
    assert_eq!(efforts(&rec), vec!["medium", "high"]);
    assert_eq!(listed_efforts(&h).await, None);

    // A ladder learned earlier is cleared by a later failed clamp.
    up.set(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM);
    assert_eq!(chat(&h, "minimal").await, StatusCode::OK);
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    up.set(&[], ALL_BUT_MEDIUM);
    assert_eq!(chat(&h, "xhigh").await, StatusCode::BAD_REQUEST);
    // A 400 relayed without a clamp retry leaves the ladder alone.
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    assert_eq!(chat(&h, "medium").await, StatusCode::BAD_REQUEST);
    assert_eq!(
        efforts(&rec),
        vec![
            "medium", "high", "minimal", "low", "xhigh", "medium", "high"
        ]
    );
    assert_eq!(listed_efforts(&h).await, None);
    assert_unpoisoned(&h);
}

#[tokio::test]
async fn capabilities_forget_a_ladder_on_a_config_change() {
    let rec = Recorder::default();
    let base = upstream(&rec, &Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM)).await;
    let h = harness(&base);

    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    h.state
        .config
        .replace(RouterConfig::parse(&config(&base)).unwrap())
        .unwrap();
    // Hidden at once, before any request catches the memo up.
    assert_eq!(listed_efforts(&h).await, None);
    // Learned afresh under the new configuration.
    assert_eq!(chat(&h, "medium").await, StatusCode::OK);
    assert_eq!(efforts(&rec), vec!["medium", "high", "medium", "high"]);
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
}

#[tokio::test]
async fn capabilities_ladder_expires_with_its_clamp() {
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
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    clock.advance(ChronoDuration::seconds(1));
    assert_eq!(listed_efforts(&h).await, None);
}

#[tokio::test]
async fn capabilities_keep_a_ladder_through_a_transient_clamp_retry_failure() {
    let overloaded = || json!({"error": {"message": "overloaded", "type": "server_error"}});

    // A transient failure of the clamp retry learns nothing.
    let rec = Recorder::default();
    let up = Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM);
    up.fail_effort_with("high", 503, overloaded());
    let base = upstream(&rec, &up).await;
    let h = harness(&base);
    assert_ne!(chat(&h, "medium").await, StatusCode::OK);
    let sent = efforts(&rec);
    assert_eq!(sent[..2], ["medium", "high"], "{sent:?}");
    assert_eq!(listed_efforts(&h).await, None);
    assert!(h.state.effort_clamp_memo.is_empty());
    assert_eq!(h.state.effort_clamp_memo.ladders_len(), 0);

    // Nor does it wipe a ladder verified earlier.
    let rec = Recorder::default();
    let up = Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM);
    let base = upstream(&rec, &up).await;
    let h = harness(&base);
    assert_eq!(chat(&h, "minimal").await, StatusCode::OK);
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    up.fail_effort_with("high", 503, overloaded());
    assert_ne!(chat(&h, "medium").await, StatusCode::OK);
    let sent = efforts(&rec);
    assert_eq!(sent[..4], ["minimal", "low", "medium", "high"], "{sent:?}");
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    // Only the earlier clamp is held; the failed one was not recorded.
    assert_eq!(h.state.effort_clamp_memo.len(), 1);
    assert_eq!(h.state.effort_clamp_memo.ladders_len(), 1);
}

#[tokio::test]
async fn capabilities_keep_a_ladder_through_an_in_stream_refusal_of_the_clamp_retry() {
    // A refusal by code with no HTTP status (here a 200 error body) is about
    // the request, not its effort: the ladder it was clamped from holds.
    let refusal = || {
        json!({"error": {"code": "cyber_policy",
            "message": "This content was flagged for possible cybersecurity risk."}})
    };
    let rec = Recorder::default();
    let up = Efforts::new(ALL_BUT_MEDIUM, ALL_BUT_MEDIUM);
    let base = upstream(&rec, &up).await;
    let h = harness(&base);
    assert_eq!(chat(&h, "minimal").await, StatusCode::OK);
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    assert_eq!(clamp_events(&h), 1);

    up.fail_effort_with("high", 200, refusal());
    assert_eq!(chat(&h, "medium").await, StatusCode::BAD_REQUEST);
    assert_eq!(efforts(&rec), vec!["minimal", "low", "medium", "high"]);
    assert_eq!(listed_efforts(&h).await, ladder(ALL_BUT_MEDIUM));
    assert_eq!(h.state.effort_clamp_memo.ladders_len(), 1);
    // The failed clamp is not kept, and its row still shows.
    assert_eq!(h.state.effort_clamp_memo.len(), 1);
    assert_eq!(clamp_events(&h), 2);
    assert_unpoisoned(&h);
}
