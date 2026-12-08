//! One failing upstream model on an API provider must not take its healthy
//! siblings on the same provider down: transient locks, failure streaks and
//! circuit breakers (with their half-open probes) are kept per
//! `(provider, upstream model)`, while disabled providers, spend caps and
//! quota exhaustion stay provider-wide.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::http::Request;
use axum::routing::post;
use chrono::{Duration, Utc};
use common::*;
use parking_lot::Mutex;
use pill_router_core::ManualClock;
use pill_router_core::routing::LockKind;
use pill_router_core::usage::UsageRecord;
use pill_router_proxy::{BreakerState, SkipReason};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Notify;

const A: &str = "api:shared:model-a";
const B: &str = "api:shared:model-b";

#[derive(Clone)]
enum Reply {
    Ok,
    Status(u16),
    /// Waits for the notify before answering (a stalled upstream).
    Hang(Arc<Notify>),
}

/// A provider answering per upstream model (the `model` of the request body).
#[derive(Clone, Default)]
struct Upstream {
    replies: Arc<Mutex<HashMap<String, Reply>>>,
    hits: Arc<Mutex<Vec<String>>>,
}

impl Upstream {
    fn set(&self, model: &str, reply: Reply) {
        self.replies.lock().insert(model.to_string(), reply);
    }

    fn hits(&self, model: &str) -> usize {
        self.hits.lock().iter().filter(|m| *m == model).count()
    }

    async fn spawn(&self) -> String {
        let chat = {
            let up = self.clone();
            post(move |_h: HeaderMap, b: Bytes| {
                let up = up.clone();
                async move { up.answer(&b, false).await }
            })
        };
        let images = {
            let up = self.clone();
            post(move |_h: HeaderMap, b: Bytes| {
                let up = up.clone();
                async move { up.answer(&b, true).await }
            })
        };
        let app = Router::new()
            .route("/v1/messages", chat)
            .route("/images/generations", images);
        spawn(app).await
    }

    async fn answer(&self, body: &Bytes, image: bool) -> axum::response::Response {
        let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let model = v["model"].as_str().unwrap_or_default().to_string();
        self.hits.lock().push(model.clone());
        let reply = self
            .replies
            .lock()
            .get(&model)
            .cloned()
            .unwrap_or(Reply::Ok);
        if let Reply::Hang(n) = &reply {
            n.notified().await;
        }
        match reply {
            Reply::Status(429) => json_resp(
                429,
                json!({"error": {"type": "rate_limit_error", "message": "slow down"}}),
            ),
            Reply::Status(503) => json_resp(
                503,
                json!({"error": {"message": "No requested model is ready"}}),
            ),
            Reply::Status(code) => json_resp(code, json!({"error": {"message": "bad gateway"}})),
            Reply::Ok | Reply::Hang(_) if image => {
                json_resp(200, json!({"created": 0, "data": [{"b64_json": "aGk="}]}))
            }
            Reply::Ok | Reply::Hang(_) => sse(anthropic_text_sse(&format!("from {model}"))),
        }
    }
}

/// `shared` serves `model-a` and `model-b` (and `route-a2`/`route-c` through
/// aliases); each route has `shared` as its only target.
fn config(url: &str, provider_extra: &str) -> String {
    let mut s = format!(
        r#"
        [[api_providers]]
        id = "shared"
        dialect = "anthropic_messages"
        base_url = "{url}"
        model_aliases = {{ "route-a2" = "model-a", "route-c" = "model-c" }}
        {provider_extra}
        [api_providers.breaker]
        failure_threshold = 2
        cooldown_secs = 30
        "#
    );
    for m in ["model-a", "model-b", "route-a2", "route-c"] {
        s.push_str(&format!(
            "[[models]]\nmodel = \"{m}\"\n[[models.tiers]]\ntarget = {{ kind = \"api_provider_pool\", providers = [\"shared\"] }}\n"
        ));
    }
    s
}

fn harness(toml: &str) -> (Harness, ManualClock) {
    let clock = ManualClock::new(Utc::now());
    let h = Harness::with(
        toml,
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    (h, clock)
}

fn chat(model: &str) -> Value {
    json!({"model": model, "max_tokens": 8, "stream": true,
           "messages": [{"role": "user", "content": "hi"}]})
}

async fn ask(h: &Harness, model: &str) -> (u16, String) {
    let (status, _, body) = h.post("/v1/messages", chat(model)).await;
    (status.as_u16(), String::from_utf8_lossy(&body).into_owned())
}

fn breaker_of(h: &Harness, model: &str) -> BreakerState {
    h.state.pool.breaker_state("shared", model)
}

fn models_health(v: &Value) -> HashMap<String, bool> {
    v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["id"].as_str().unwrap().to_string(),
                m["health"]["available"].as_bool().unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_transient_failure_locks_only_the_failing_model() {
    for code in [502u16, 503, 524, 429] {
        let up = Upstream::default();
        let url = up.spawn().await;
        let (h, _) = harness(&config(&url, ""));
        up.set("model-a", Reply::Status(code));

        let (st, body) = ask(&h, "model-a").await;
        assert_ne!(st, 200, "{code}: {body}");
        let now = h.router.now();
        let lock = h.router.locks().get(A, now).expect("model-a locked");
        assert_eq!(lock.kind, LockKind::Transient, "{code}");
        assert_eq!(h.router.locks().transient_streak(A), 1, "{code}");
        assert!(h.router.locks().get("api:shared", now).is_none(), "{code}");
        assert_eq!(h.router.locks().transient_streak("api:shared"), 0);

        // the sibling model on the same provider serves at once
        let (st, body) = ask(&h, "model-b").await;
        assert_eq!(st, 200, "{code}: {body}");
        assert!(body.contains("from model-b"), "{code}: {body}");
        assert!(h.router.locks().get(B, now).is_none(), "{code}");
        assert_eq!(breaker_of(&h, "model-b"), BreakerState::Closed);

        // model-a stays locked: skipped without reaching the upstream
        let (st, _) = ask(&h, "model-a").await;
        assert_ne!(st, 200, "{code}");
        assert_eq!(up.hits("model-a"), 1, "{code}");
        // the error event still names the provider
        let errors = h.db.recent_errors(10).unwrap();
        assert!(
            errors
                .iter()
                .any(|e| e.target.as_deref() == Some("api:shared")
                    && e.model.as_deref() == Some("model-a")),
            "{code}: {errors:?}"
        );
    }
}

#[tokio::test]
async fn the_breaker_opens_for_the_failing_model_only() {
    let up = Upstream::default();
    let url = up.spawn().await;
    let (h, _) = harness(&config(&url, ""));
    up.set("model-a", Reply::Status(502));
    for _ in 0..2 {
        let (st, _) = ask(&h, "model-a").await;
        assert_ne!(st, 200);
        // the transient lock would also skip model-a; clear it so the breaker is what's tested
        h.router.locks().clear(A);
    }
    assert_eq!(up.hits("model-a"), 2);
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::Open);
    assert_eq!(breaker_of(&h, "model-b"), BreakerState::Closed);
    let cfg = h.state.config.current();
    let p = cfg.api_provider("shared").unwrap();
    assert_eq!(
        h.state.pool.peek_available(p, "model-a"),
        Err(SkipReason::BreakerOpen)
    );
    assert_eq!(h.state.pool.peek_available(p, "model-b"), Ok(()));

    // model-a is refused without reaching the upstream; model-b serves
    let (st, body) = ask(&h, "model-a").await;
    assert_ne!(st, 200);
    assert!(body.contains("BREAKER_OPEN"), "{body}");
    assert_eq!(up.hits("model-a"), 2);
    let (st, body) = ask(&h, "model-b").await;
    assert_eq!(st, 200, "{body}");

    // the provider stays available; the degraded model is listed
    let health = h.state.pool.status(&cfg);
    let shared = health.iter().find(|p| p.id == "shared").unwrap();
    assert!(shared.available, "{shared:?}");
    assert_eq!(shared.skip_reason, None);
    assert_eq!(shared.model_breakers.len(), 1, "{shared:?}");
    let mb = &shared.model_breakers[0];
    assert_eq!(mb.model, "model-a");
    assert_eq!(mb.breaker, BreakerState::Open);
    assert_eq!(mb.consecutive_failures, 2);
    assert!(mb.open_until.is_some());
    assert_eq!(shared.breaker, BreakerState::Open);
    assert_eq!(shared.open_until, mb.open_until);
    assert_eq!(shared.consecutive_failures, 2);

    // dry runs and the model list agree
    let ra = pill_router_proxy::route_test(&h.state, "model-a", None).await;
    assert!(!ra.ok, "{ra:?}");
    assert_eq!(
        ra.api_tiers[0].pool_skipped,
        vec![("shared".to_string(), "BREAKER_OPEN".to_string())]
    );
    let rb = pill_router_proxy::route_test(&h.state, "model-b", None).await;
    assert_eq!(rb.selected.as_deref(), Some("api:shared"));
    let (st, _, body) = h.get("/v1/models").await;
    assert_eq!(st, 200);
    let avail = models_health(&serde_json::from_slice(&body).unwrap());
    assert!(!avail["model-a"]);
    assert!(!avail["route-a2"], "an alias of model-a shares its breaker");
    assert!(avail["model-b"]);
    assert!(avail["route-c"]);
}

#[tokio::test]
async fn an_elapsed_cooldown_shows_as_half_open_in_health() {
    let up = Upstream::default();
    let url = up.spawn().await;
    let (h, clock) = harness(&config(&url, ""));
    let cfg = h.state.config.current();
    let p = cfg.api_provider("shared").unwrap();
    h.state.pool.record_failure(p, "model-a");
    h.state.pool.record_failure(p, "model-a");
    clock.advance(Duration::seconds(31));
    let shared = h.state.pool.status(&cfg).remove(0);
    let mb = &shared.model_breakers[0];
    assert_eq!(mb.breaker, BreakerState::HalfOpen);
    assert_eq!(mb.open_until, None);
    assert!(!mb.probe_in_flight);
    assert_eq!(shared.breaker, BreakerState::HalfOpen);
    assert_eq!(shared.open_until, None);
}

#[tokio::test]
async fn breakers_of_models_no_route_sends_to_the_provider_are_forgotten() {
    let up = Upstream::default();
    let url = up.spawn().await;
    let (h, _) = harness(&config(&url, ""));
    let cfg = h.state.config.current();
    let p = cfg.api_provider("shared").unwrap();
    h.state.pool.record_failure(p, "model-a");
    h.state.pool.record_failure(p, "model-a");
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::Open);

    // deleting the `model-a` route: `route-a2` still sends model-a here
    let cfg = h
        .state
        .config
        .update(|c| {
            c.models.retain(|m| m.model != "model-a");
            Ok(())
        })
        .unwrap();
    let shared = h.state.pool.status(&cfg).remove(0);
    assert_eq!(shared.model_breakers.len(), 1, "{shared:?}");
    assert_eq!(shared.breaker, BreakerState::Open);

    // re-pointing that alias leaves model-a unrouted: its breaker is gone
    let cfg = h
        .state
        .config
        .update(|c| {
            let p = c
                .api_providers
                .iter_mut()
                .find(|p| p.id == "shared")
                .unwrap();
            p.model_aliases
                .insert("route-a2".to_string(), "model-z".to_string());
            Ok(())
        })
        .unwrap();
    let shared = h.state.pool.status(&cfg).remove(0);
    assert!(shared.model_breakers.is_empty(), "{shared:?}");
    assert_eq!(shared.breaker, BreakerState::Closed);
    assert_eq!(shared.open_until, None);
    assert_eq!(shared.consecutive_failures, 0);
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::Closed);
    // the re-pointed route serves through the healthy upstream model
    let (st, body) = ask(&h, "route-a2").await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from model-z"), "{body}");
}

/// Leaves `model-a` unrouted on `shared`: drops the `model-a` route and
/// re-points the `route-a2` alias at `model-z`.
fn unroute_model_a(h: &Harness) -> Arc<pill_router_core::RouterConfig> {
    h.state
        .config
        .update(|c| {
            c.models.retain(|m| m.model != "model-a");
            let p = c
                .api_providers
                .iter_mut()
                .find(|p| p.id == "shared")
                .unwrap();
            p.model_aliases
                .insert("route-a2".to_string(), "model-z".to_string());
            Ok(())
        })
        .unwrap()
}

#[tokio::test]
async fn an_unrouted_breaker_is_kept_while_its_probe_is_out_then_forgotten() {
    let up = Upstream::default();
    let url = up.spawn().await;
    let (h, clock) = harness(&config(&url, ""));
    let cfg = h.state.config.current();
    let p = cfg.api_provider("shared").unwrap();
    h.state.pool.record_failure(p, "model-a");
    h.state.pool.record_failure(p, "model-a");
    clock.advance(Duration::seconds(31));
    let probe = h.state.pool.check_available(p, "model-a").unwrap();
    assert!(probe.is_probe());
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::HalfOpen);

    // the route goes away while the probe is held: hidden, but kept
    let cfg = unroute_model_a(&h);
    let shared = h.state.pool.status(&cfg).remove(0);
    assert!(shared.model_breakers.is_empty(), "{shared:?}");
    assert_eq!(shared.breaker, BreakerState::Closed);
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::HalfOpen);

    // the probe's admission drops: the next status forgets the entry
    drop(probe);
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::HalfOpen);
    let shared = h.state.pool.status(&cfg).remove(0);
    assert!(shared.model_breakers.is_empty(), "{shared:?}");
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::Closed);
}

#[tokio::test]
async fn model_listings_never_prune_breakers_and_track_live_state() {
    let up = Upstream::default();
    let url = up.spawn().await;
    let (h, _) = harness(&config(&url, ""));
    let cfg = h.state.config.current();
    let p = cfg.api_provider("shared").unwrap();
    // an idle breaker of a model no route sends to `shared`
    h.state.pool.record_failure(p, "model-y");
    h.state.pool.record_failure(p, "model-y");
    assert_eq!(breaker_of(&h, "model-y"), BreakerState::Open);
    h.state.pool.record_failure(p, "model-a");
    h.state.pool.record_failure(p, "model-a");

    let (st, _, body) = h.get("/v1/models").await;
    assert_eq!(st, 200);
    let avail = models_health(&serde_json::from_slice(&body).unwrap());
    assert!(!avail["model-a"]);
    assert!(!avail["route-a2"]);
    assert!(avail["model-b"]);
    assert!(avail["route-c"]);
    let summary = pill_router_proxy::route_test_summary(&h.state, &cfg, "model-a");
    assert!(!summary.ok, "{summary:?}");
    assert!(summary.providers.is_empty());
    assert_eq!(
        summary.api_tiers[0].pool_skipped,
        vec![("shared".to_string(), "BREAKER_OPEN".to_string())]
    );
    // neither listing touched the unrouted entry
    assert_eq!(breaker_of(&h, "model-y"), BreakerState::Open);

    // the listing follows the live breaker: model-a recovers
    h.state.pool.record_success("shared", "model-a", None);
    let (_, _, body) = h.get("/v1/models").await;
    let avail = models_health(&serde_json::from_slice(&body).unwrap());
    assert!(avail["model-a"]);
    assert!(avail["route-a2"]);
    assert_eq!(breaker_of(&h, "model-y"), BreakerState::Open);

    // a full route_test still builds the health snapshot, which prunes it
    let full = pill_router_proxy::route_test(&h.state, "model-a", None).await;
    assert!(full.ok, "{full:?}");
    assert_eq!(full.providers.len(), 1);
    assert_eq!(breaker_of(&h, "model-y"), BreakerState::Closed);
}

#[tokio::test]
async fn a_slow_half_open_probe_never_blocks_a_sibling_model() {
    let up = Upstream::default();
    let url = up.spawn().await;
    let (h, clock) = harness(&config(&url, ""));
    let cfg = h.state.config.current();
    let p = cfg.api_provider("shared").unwrap();
    h.state.pool.record_failure(p, "model-a");
    h.state.pool.record_failure(p, "model-a");
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::Open);
    clock.advance(Duration::seconds(31));

    // model-a's probe stalls upstream
    let gate = Arc::new(Notify::new());
    up.set("model-a", Reply::Hang(gate.clone()));
    let app = h.app.clone();
    let probe = tokio::spawn(async move {
        let req = Request::post("/v1/messages")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(chat("model-a").to_string()))
            .unwrap();
        send(app, req).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while up.hits("model-a") == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("probe reached the upstream");
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::HalfOpen);
    let shared = h.state.pool.status(&cfg).remove(0);
    assert!(shared.model_breakers[0].probe_in_flight);
    assert_eq!(shared.model_breakers[0].breaker, BreakerState::HalfOpen);
    assert_eq!(shared.model_breakers[0].open_until, None);
    assert_eq!(shared.open_until, None);

    // a second model-a request is refused while the probe is out...
    let (st, body) = ask(&h, "model-a").await;
    assert_ne!(st, 200);
    assert!(body.contains("BREAKER_OPEN"), "{body}");
    assert_eq!(up.hits("model-a"), 1);
    assert_eq!(
        h.state.pool.peek_available(p, "model-a"),
        Err(SkipReason::BreakerOpen)
    );
    // ...while model-b on the same provider is admitted and served at once
    for _ in 0..3 {
        let (st, body) =
            tokio::time::timeout(std::time::Duration::from_secs(5), ask(&h, "model-b"))
                .await
                .expect("model-b is not blocked by model-a's probe");
        assert_eq!(st, 200, "{body}");
        assert!(body.contains("from model-b"), "{body}");
    }
    assert_eq!(h.state.pool.peek_available(p, "model-b"), Ok(()));
    assert!(!probe.is_finished(), "the probe is still in flight");

    // the probe succeeds: model-a's breaker closes
    gate.notify_one();
    let (st, _, _) = tokio::time::timeout(std::time::Duration::from_secs(10), probe)
        .await
        .expect("probe finished")
        .unwrap();
    assert_eq!(st, 200);
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::Closed);
    assert!(
        h.state.pool.status(&cfg)[0].model_breakers.is_empty(),
        "a closed breaker is forgotten"
    );
}

#[tokio::test]
async fn a_sibling_success_never_clears_the_failing_models_state() {
    let up = Upstream::default();
    let url = up.spawn().await;
    let (h, _) = harness(&config(&url, ""));
    up.set("model-a", Reply::Status(503));
    let (st, _) = ask(&h, "model-a").await;
    assert_ne!(st, 200);
    for _ in 0..2 {
        let (st, body) = ask(&h, "model-b").await;
        assert_eq!(st, 200, "{body}");
    }
    let now = h.router.now();
    assert!(h.router.locks().get(A, now).is_some());
    assert_eq!(h.router.locks().transient_streak(A), 1);
    let cfg = h.state.config.current();
    let shared = h.state.pool.status(&cfg).remove(0);
    assert_eq!(shared.model_breakers.len(), 1);
    assert_eq!(shared.model_breakers[0].model, "model-a");
    assert_eq!(shared.model_breakers[0].consecutive_failures, 1);

    // an open breaker survives sibling successes too
    let p = cfg.api_provider("shared").unwrap();
    h.state.pool.record_failure(p, "model-a");
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::Open);
    let (st, _) = ask(&h, "model-b").await;
    assert_eq!(st, 200);
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::Open);
    assert!(h.router.locks().get(A, h.router.now()).is_some());
}

#[tokio::test]
async fn aliases_to_the_same_upstream_model_share_its_isolation_state() {
    let up = Upstream::default();
    let url = up.spawn().await;
    let (h, _) = harness(&config(&url, ""));
    up.set("model-a", Reply::Status(502));
    // route-a2 is an alias of model-a: its failure locks model-a...
    let (st, _) = ask(&h, "route-a2").await;
    assert_ne!(st, 200);
    assert!(h.router.locks().get(A, h.router.now()).is_some());
    // ...so model-a itself is skipped, while route-c (model-c) serves
    let (st, _) = ask(&h, "model-a").await;
    assert_ne!(st, 200);
    assert_eq!(up.hits("model-a"), 1);
    let (st, body) = ask(&h, "route-c").await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from model-c"), "{body}");

    // breakers follow the upstream model too
    h.router.locks().clear(A);
    let cfg = h.state.config.current();
    let p = cfg.api_provider("shared").unwrap();
    h.state.pool.record_failure(p, p.upstream_model("route-a2"));
    h.state.pool.record_failure(p, p.upstream_model("model-a"));
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::Open);
    assert_eq!(
        h.state.pool.peek_available(p, p.upstream_model("model-a")),
        Err(SkipReason::BreakerOpen)
    );
    assert_eq!(
        h.state.pool.peek_available(p, p.upstream_model("route-c")),
        Ok(())
    );
}

#[tokio::test]
async fn provider_wide_quota_exhaustion_still_blocks_every_model() {
    let gate = Router::new().route(
        "/v1/messages",
        post(|| async {
            json_resp(
                429,
                json!({"error": {"type": "insufficient_quota", "message": "You exceeded your current quota"}}),
            )
        }),
    );
    let quota_url = spawn(gate).await;
    let (h, _) = harness(&config(&quota_url, ""));
    let (st, _) = ask(&h, "model-a").await;
    assert_ne!(st, 200);
    let now = h.router.now();
    let lock = h
        .router
        .locks()
        .get("api:shared", now)
        .expect("provider locked");
    assert_eq!(lock.kind, LockKind::Hard);
    assert!(h.router.locks().get(A, now).is_none());
    for m in ["model-a", "model-b"] {
        let r = pill_router_proxy::route_test(&h.state, m, None).await;
        assert!(!r.ok, "{m}: {r:?}");
        let (st, _) = ask(&h, m).await;
        assert_ne!(st, 200, "{m}");
    }
}

#[tokio::test]
async fn disabled_providers_and_spend_caps_still_block_every_model() {
    let up = Upstream::default();
    let url = up.spawn().await;

    // disabled
    let (h, _) = harness(&config(&url, "enabled = false"));
    for m in ["model-a", "model-b"] {
        let (st, _) = ask(&h, m).await;
        assert_ne!(st, 200, "{m}");
        let r = pill_router_proxy::route_test(&h.state, m, None).await;
        assert!(!r.ok, "{m}");
    }
    let cfg = h.state.config.current();
    let p = cfg.api_provider("shared").unwrap();
    assert_eq!(
        h.state.pool.peek_available(p, "model-b"),
        Err(SkipReason::Disabled)
    );
    assert_eq!(up.hits("model-a") + up.hits("model-b"), 0);

    // daily cap: reservations are shared across models
    let (h, _) = harness(&config(&url, "daily_cap_usd = 0.01"));
    let cfg = h.state.config.current();
    let p = cfg.api_provider("shared").unwrap();
    let a = h.state.pool.admit(p, "model-a", 0.006).unwrap();
    assert_eq!(
        h.state.pool.admit(p, "model-b", 0.006).unwrap_err(),
        SkipReason::DailyCap
    );
    drop(a);
    assert!(h.state.pool.admit(p, "model-b", 0.006).is_ok());

    // monthly cap already spent: every model is out, and health says so
    let (h, _) = harness(&config(&url, "monthly_cap_usd = 5.0"));
    h.state
        .ledger
        .record(&UsageRecord {
            ts: h.router.now() - Duration::minutes(5),
            model: "model-a".into(),
            target: "api:shared".into(),
            requests: 1,
            actual_api_usd: 6.0,
            ..Default::default()
        })
        .unwrap();
    let cfg = h.state.config.current();
    let p = cfg.api_provider("shared").unwrap();
    for m in ["model-a", "model-b"] {
        assert_eq!(
            h.state.pool.peek_available(p, m),
            Err(SkipReason::MonthlyCap),
            "{m}"
        );
        let (st, _) = ask(&h, m).await;
        assert_ne!(st, 200, "{m}");
    }
    let shared = h.state.pool.status(&cfg).remove(0);
    assert!(!shared.available);
    assert_eq!(shared.skip_reason.as_deref(), Some("MONTHLY_SPEND_CAP"));
}

#[tokio::test]
async fn spend_and_usage_stay_on_the_provider_key() {
    let up = Upstream::default();
    let url = up.spawn().await;
    let (h, _) = harness(&config(
        &url,
        "[api_providers.pricing]\ninput_per_mtok = 1.0\noutput_per_mtok = 1.0",
    ));
    let (st, body) = ask(&h, "model-b").await;
    assert_eq!(st, 200, "{body}");
    let usage = h.db.usage_since(Utc::now() - Duration::hours(1)).unwrap();
    assert!(usage.iter().all(|u| u.target == "api:shared"), "{usage:?}");
    assert!(!usage.is_empty());
    assert_eq!(h.router.locks().transient_streak(B), 0);
}

fn images_config(url: &str) -> String {
    let mut s = format!(
        r#"
        [[api_providers]]
        id = "shared"
        dialect = "openai_chat"
        base_url = "{url}"
        [api_providers.breaker]
        failure_threshold = 1
        cooldown_secs = 30
        "#
    );
    for m in ["model-a", "model-b"] {
        s.push_str(&format!(
            "[[models]]\nmodel = \"{m}\"\nimage_generation = true\n[[models.tiers]]\ntarget = {{ kind = \"api_provider_pool\", providers = [\"shared\"] }}\n"
        ));
    }
    s
}

async fn image(h: &Harness, model: &str) -> u16 {
    let (st, _, _) = h
        .post(
            "/v1/images/generations",
            json!({"model": model, "prompt": "a cat"}),
        )
        .await;
    st.as_u16()
}

#[tokio::test]
async fn image_generation_isolates_breakers_and_locks_per_model() {
    let up = Upstream::default();
    let url = up.spawn().await;
    let (h, _) = harness(&images_config(&url));

    // a 5xx opens model-a's breaker (threshold 1), not the provider's
    up.set("model-a", Reply::Status(502));
    assert_ne!(image(&h, "model-a").await, 200);
    assert_eq!(breaker_of(&h, "model-a"), BreakerState::Open);
    assert_eq!(breaker_of(&h, "model-b"), BreakerState::Closed);
    assert_ne!(image(&h, "model-a").await, 200);
    assert_eq!(up.hits("model-a"), 1, "open breaker skips model-a");
    assert_eq!(image(&h, "model-b").await, 200);

    // a 429 locks model-b only
    up.set("model-b", Reply::Status(429));
    assert_ne!(image(&h, "model-b").await, 200);
    let now = h.router.now();
    assert!(h.router.locks().get(B, now).is_some());
    assert!(h.router.locks().get("api:shared", now).is_none());
    assert_eq!(breaker_of(&h, "model-b"), BreakerState::Closed);

    // a success clears only its own model's state
    let (h, _) = harness(&images_config(&url));
    up.set("model-b", Reply::Ok);
    h.router
        .observe_rejection(A, LockKind::Transient, None, None, "429");
    assert_eq!(image(&h, "model-b").await, 200);
    assert!(h.router.locks().get(A, h.router.now()).is_some());
    assert_eq!(breaker_of(&h, "model-b"), BreakerState::Closed);
}
