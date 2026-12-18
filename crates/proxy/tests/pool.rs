//! Custom API provider pool: weighted LB, breakers, spend caps, cost/latency ordering.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use chrono::{Duration, Utc};
use common::*;
use pill_router_core::routing::RoutingStrategy;
use pill_router_core::usage::UsageRecord;
use pill_router_core::{ManualClock, RouterConfig};
use pill_router_proxy::{BreakerState, SkipReason};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

const OPUS: &str = "claude-opus-5-5";

fn providers_cfg(urls: &[(&str, &str)], extra: &str, tiers: &str) -> String {
    let mut s = String::new();
    for (id, url) in urls {
        s.push_str(&format!(
            "[[api_providers]]\nid = \"{id}\"\ndialect = \"anthropic_messages\"\nbase_url = \"{url}\"\n{}\n",
            extra.replace("{id}", id)
        ));
    }
    s.push_str(&format!(
        "[[models]]\nmodel = \"claude-opus-5-5\"\n{tiers}\n"
    ));
    s
}

fn ok_upstream(rec: Recorder, text: &'static str) -> Router {
    Router::new().route(
        "/v1/messages",
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                sse(anthropic_text_sse(text))
            }
        }),
    )
}

fn failing_upstream(rec: Recorder) -> Router {
    Router::new().route(
        "/v1/messages",
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                json_resp(
                    500,
                    json!({"error": {"type": "api_error", "message": "boom"}}),
                )
            }
        }),
    )
}

fn req() -> serde_json::Value {
    json!({"model": "claude-opus-5-5", "max_tokens": 8, "stream": true, "messages": [{"role": "user", "content": "x"}]})
}

#[tokio::test]
async fn weighted_lb_distribution() {
    let toml = r#"
        [[api_providers]]
        id = "heavy"
        dialect = "openai_chat"
        base_url = "http://127.0.0.1:9/v1"
        weight = 3
        [[api_providers]]
        id = "light"
        dialect = "openai_chat"
        base_url = "http://127.0.0.1:9/v1"
        weight = 1
    "#;
    let h = Harness::new(toml);
    let cfg = h.state.config.current();
    let mut firsts: HashMap<String, usize> = HashMap::new();
    for _ in 0..40 {
        let order = h.state.pool.order(
            &["light".into(), "heavy".into()],
            RoutingStrategy::WeightedLb,
            &cfg,
        );
        assert_eq!(order.len(), 2);
        *firsts.entry(order[0].clone()).or_default() += 1;
    }
    assert_eq!(firsts["heavy"], 30);
    assert_eq!(firsts["light"], 10);
}

#[tokio::test]
async fn lowest_cost_and_lowest_latency_and_priority_orders() {
    let toml = r#"
        [[api_providers]]
        id = "pricey"
        dialect = "openai_chat"
        base_url = "http://127.0.0.1:9/v1"
        priority = 0
        [api_providers.pricing]
        input_per_mtok = 10.0
        output_per_mtok = 30.0
        [[api_providers]]
        id = "cheap"
        dialect = "openai_chat"
        base_url = "http://127.0.0.1:9/v1"
        priority = 5
        [api_providers.pricing]
        input_per_mtok = 1.0
        output_per_mtok = 2.0
    "#;
    let h = Harness::new(toml);
    let cfg = h.state.config.current();
    let ids = vec!["pricey".to_string(), "cheap".to_string()];
    assert_eq!(
        h.state.pool.order(&ids, RoutingStrategy::LowestCost, &cfg)[0],
        "cheap"
    );
    assert_eq!(
        h.state
            .pool
            .order(&ids, RoutingStrategy::StrictPriority, &cfg)[0],
        "pricey"
    );
    h.state.pool.record_success("pricey", OPUS, Some(50.0));
    h.state.pool.record_success("cheap", OPUS, Some(400.0));
    assert_eq!(
        h.state
            .pool
            .order(&ids, RoutingStrategy::LowestLatencyEwma, &cfg)[0],
        "pricey"
    );
    let _busy = h.state.pool.start("pricey");
    assert_eq!(
        h.state
            .pool
            .order(&ids, RoutingStrategy::LeastActiveSessions, &cfg)[0],
        "cheap"
    );
}

#[tokio::test]
async fn circuit_breaker_opens_skips_and_half_opens() {
    let start = Utc::now();
    let clock = ManualClock::new(start);
    let (rf, rg) = (Recorder::default(), Recorder::default());
    let (f, g) = (
        spawn(failing_upstream(rf.clone())).await,
        spawn(ok_upstream(rg.clone(), "ok")).await,
    );
    let toml = providers_cfg(
        &[("flaky", &f), ("good", &g)],
        "priority = 0\n[api_providers.breaker]\nfailure_threshold = 2\ncooldown_secs = 30",
        "[[models.tiers]]\ntarget = { kind = \"api_provider_pool\", providers = [\"flaky\", \"good\"] }",
    );
    let h = Harness::with(
        &toml,
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    for _ in 0..2 {
        let (s, _, _) = h.post("/v1/messages", req()).await;
        assert_eq!(s, 200);
        // the router's transient lock would also skip `flaky`; clear it so the breaker is what's tested
        h.router.locks().clear("api:flaky:claude-opus-5-5");
    }
    assert_eq!(rf.count(), 2);
    assert_eq!(
        h.state.pool.breaker_state("flaky", OPUS),
        BreakerState::Open
    );
    let (s, _, _) = h.post("/v1/messages", req()).await;
    assert_eq!(s, 200);
    assert_eq!(rf.count(), 2, "open breaker must skip the provider");
    let cfg: Arc<RouterConfig> = h.state.config.current();
    let flaky = cfg.api_provider("flaky").unwrap();
    assert_eq!(
        h.state.pool.peek_available(flaky, OPUS),
        Err(SkipReason::BreakerOpen)
    );

    clock.advance(Duration::seconds(31));
    // half-open: exactly one probe gets through
    let probe = h.state.pool.check_available(flaky, OPUS).unwrap();
    assert!(probe.is_probe());
    assert_eq!(
        h.state.pool.breaker_state("flaky", OPUS),
        BreakerState::HalfOpen
    );
    assert_eq!(
        h.state.pool.check_available(flaky, OPUS).unwrap_err(),
        SkipReason::BreakerOpen
    );
    h.state.pool.record_failure(flaky, OPUS);
    drop(probe);
    assert_eq!(
        h.state.pool.breaker_state("flaky", OPUS),
        BreakerState::Open
    );
    clock.advance(Duration::seconds(31));
    let probe = h.state.pool.check_available(flaky, OPUS).unwrap();
    h.state.pool.record_success("flaky", OPUS, Some(10.0));
    drop(probe);
    assert_eq!(
        h.state.pool.breaker_state("flaky", OPUS),
        BreakerState::Closed
    );
}

#[tokio::test]
async fn half_open_probe_released_when_dropped_without_verdict() {
    let clock = ManualClock::new(Utc::now());
    let toml = providers_cfg(
        &[("p", "http://127.0.0.1:9")],
        "[api_providers.breaker]\nfailure_threshold = 1\ncooldown_secs = 10",
        "[[models.tiers]]\ntarget = { kind = \"api_provider_pool\", providers = [\"p\"] }",
    );
    let h = Harness::with(
        &toml,
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    let cfg = h.state.config.current();
    let p = cfg.api_provider("p").unwrap();
    h.state.pool.record_failure(p, OPUS);
    clock.advance(Duration::seconds(11));
    // A probe that ends without success/failure (quota error, client error,
    // disconnect, panic) must not wedge the breaker half-open forever.
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _probe = h.state.pool.check_available(p, OPUS).unwrap();
        panic!("request task panicked mid-probe");
    }));
    assert!(res.is_err());
    assert_eq!(
        h.state.pool.breaker_state("p", OPUS),
        BreakerState::HalfOpen
    );
    let again = h.state.pool.check_available(p, OPUS).unwrap();
    assert!(again.is_probe());
}

#[tokio::test]
async fn concurrent_reservations_cannot_overshoot_spend_cap() {
    let toml = r#"
        [[api_providers]]
        id = "capped"
        dialect = "openai_chat"
        base_url = "http://127.0.0.1:9/v1"
        daily_cap_usd = 0.01
        [api_providers.pricing]
        input_per_mtok = 1.0
        output_per_mtok = 1.0
    "#;
    let h = Harness::new(toml);
    let cfg = h.state.config.current();
    let p = cfg.api_provider("capped").unwrap();
    let a = h.state.pool.admit(p, OPUS, 0.006).unwrap();
    assert!((h.state.pool.reserved_usd("capped") - 0.006).abs() < 1e-9);
    // A second concurrent request would push spend + reservations past the cap.
    assert_eq!(
        h.state.pool.admit(p, OPUS, 0.006).unwrap_err(),
        SkipReason::DailyCap
    );
    assert_eq!(h.state.pool.peek_available(p, OPUS), Ok(()));
    // A small one still fits.
    let b = h.state.pool.admit(p, OPUS, 0.003).unwrap();
    drop(a);
    drop(b);
    assert_eq!(h.state.pool.reserved_usd("capped"), 0.0);
    assert!(h.state.pool.admit(p, OPUS, 0.006).is_ok());
}

#[tokio::test]
async fn route_test_is_a_pure_dry_run_and_predicts_the_live_pick() {
    let (ra, rb) = (Recorder::default(), Recorder::default());
    let (a, b) = (
        spawn(ok_upstream(ra.clone(), "from-a")).await,
        spawn(ok_upstream(rb.clone(), "from-b")).await,
    );
    let mut toml = String::new();
    for (id, url, w) in [("a", &a, 1), ("b", &b, 3)] {
        toml.push_str(&format!(
            "[[api_providers]]\nid = \"{id}\"\ndialect = \"anthropic_messages\"\nbase_url = \"{url}\"\nweight = {w}\n"
        ));
    }
    toml.push_str(
        "[[models]]\nmodel = \"claude-opus-5-5\"\n[[models.tiers]]\nstrategy = \"weighted_lb\"\ntarget = { kind = \"api_provider_pool\", providers = [\"a\", \"b\"] }\n",
    );
    let h = Harness::new(&toml);
    for round in 0..3 {
        let first = pill_router_proxy::route_test(&h.state, "claude-opus-5-5", Some("s1"))
            .await
            .selected
            .unwrap();
        for _ in 0..5 {
            let r = pill_router_proxy::route_test(&h.state, "claude-opus-5-5", Some("s1")).await;
            assert_eq!(r.selected.as_deref(), Some(first.as_str()), "round {round}");
        }
        // No affinity was bound by the dry runs.
        assert!(h.router.affinity().is_empty());
        let (before_a, before_b) = (ra.count(), rb.count());
        let (s, _, body) = h.post("/v1/messages", req()).await;
        assert_eq!(s, 200);
        let body = String::from_utf8_lossy(&body);
        match first.as_str() {
            "api:a" => assert!(ra.count() == before_a + 1 && body.contains("from-a")),
            "api:b" => assert!(rb.count() == before_b + 1 && body.contains("from-b")),
            other => panic!("unexpected selection {other}"),
        }
    }
}

/// A session bound to a provider paused by a $0 spend cap: the router has no
/// lock on it, but the pool skips it. The route test must not say the session
/// sticks to it: it moves off it (the pool's reason), the selection is the
/// next target, and the live request is served there and rebinds the session.
#[tokio::test]
async fn session_bound_to_a_zero_cap_api_moves_off_it_in_route_test_and_live() {
    let (rz, rn) = (Recorder::default(), Recorder::default());
    let (z, n) = (
        spawn(ok_upstream(rz.clone(), "from-zero")).await,
        spawn(ok_upstream(rn.clone(), "from-next")).await,
    );
    let toml = format!(
        r#"
        [[api_providers]]
        id = "zero"
        dialect = "anthropic_messages"
        base_url = "{z}"
        monthly_cap_usd = 0.0

        [[api_providers]]
        id = "next"
        dialect = "anthropic_messages"
        base_url = "{n}"

        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["zero"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["next"] }}
        "#
    );
    let h = Harness::new(&toml);
    let sess = pill_router_core::routing::SessionKey {
        value: "s-zero".into(),
        source: pill_router_core::routing::SessionKeySource::Header,
        field: "x-session-id".into(),
    };
    h.router.bind(OPUS, &sess, "api:zero");
    let bound = || {
        h.router
            .affinity()
            .peek(OPUS, "s-zero", h.router.now(), Duration::hours(1))
    };

    let r = pill_router_proxy::route_test(&h.state, OPUS, Some("s-zero")).await;
    assert_eq!(
        r.affinity,
        Some(pill_router_core::routing::AffinityDecision::Failover {
            from: "api:zero".into(),
            reason: SkipReason::MonthlyCap.as_str().into(),
        })
    );
    assert_eq!(r.selected.as_deref(), Some("api:next"));
    assert!(
        r.api_tiers
            .iter()
            .any(|t| t.pool_skipped == vec![("zero".to_string(), "MONTHLY_SPEND_CAP".to_string())])
    );
    // The dry run left the binding alone.
    assert_eq!(bound().as_deref(), Some("api:zero"));

    let (s, _, body) = h
        .post_with("/v1/messages", req(), &[("x-session-id", "s-zero")])
        .await;
    assert_eq!(s, 200);
    assert!(String::from_utf8_lossy(&body).contains("from-next"));
    assert_eq!((rz.count(), rn.count()), (0, 1));
    assert_eq!(bound().as_deref(), Some("api:next"));

    // Now bound to the provider that serves: a plain hit.
    let r = pill_router_proxy::route_test(&h.state, OPUS, Some("s-zero")).await;
    assert_eq!(
        r.affinity,
        Some(pill_router_core::routing::AffinityDecision::Hit {
            target: "api:next".into()
        })
    );
    assert_eq!(r.selected.as_deref(), Some("api:next"));
}

#[tokio::test]
async fn monthly_and_daily_spend_caps_trip_to_next_tier() {
    let (rp, rf) = (Recorder::default(), Recorder::default());
    let (p, fb) = (
        spawn(ok_upstream(rp.clone(), "paid")).await,
        spawn(ok_upstream(rf.clone(), "fallback")).await,
    );
    let toml = format!(
        r#"
        [[api_providers]]
        id = "capped"
        dialect = "anthropic_messages"
        base_url = "{p}"
        daily_cap_usd = 0.5
        monthly_cap_usd = 100.0
        [api_providers.pricing]
        input_per_mtok = 100000.0
        output_per_mtok = 0.0
        cache_read_per_mtok = 0.0001

        [[api_providers]]
        id = "fallback"
        dialect = "anthropic_messages"
        base_url = "{fb}"

        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["capped"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["fallback"] }}
        "#
    );
    let h = Harness::new(&toml);
    // 1st request: under the cap. Upstream reports 10 input tokens -> $1.00 spent.
    let (_, _, body) = h.post("/v1/messages", req()).await;
    assert!(String::from_utf8_lossy(&body).contains("paid"));
    assert!(h.state.pool.spend_today("capped") >= 0.99);
    // 2nd request: daily cap tripped -> next tier.
    let (_, _, body) = h.post("/v1/messages", req()).await;
    assert!(String::from_utf8_lossy(&body).contains("fallback"));
    assert_eq!((rp.count(), rf.count()), (1, 1));

    // Monthly cap: a second provider config with only a monthly cap already exceeded.
    let toml2 = toml
        .replace("daily_cap_usd = 0.5\n", "")
        .replace("monthly_cap_usd = 100.0", "monthly_cap_usd = 5.0");
    let h2 = Harness::new(&toml2);
    h2.state
        .ledger
        .record(&UsageRecord {
            ts: Utc::now() - Duration::minutes(5),
            model: "claude-opus-5-5".into(),
            target: "api:capped".into(),
            requests: 1,
            actual_api_usd: 6.0,
            ..Default::default()
        })
        .unwrap();
    let before = rp.count();
    let (_, _, body) = h2.post("/v1/messages", req()).await;
    assert!(String::from_utf8_lossy(&body).contains("fallback"));
    assert_eq!(rp.count(), before);
    let cfg = h2.state.config.current();
    assert_eq!(
        h2.state
            .pool
            .peek_available(cfg.api_provider("capped").unwrap(), OPUS),
        Err(SkipReason::MonthlyCap)
    );
    let health = h2.state.pool.status(&cfg);
    let capped = health.iter().find(|p| p.id == "capped").unwrap();
    assert!(!capped.available && capped.spend_month_usd >= 6.0);
}

#[tokio::test]
async fn key_rotation_and_auth_failover_to_next_key() {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    if h["x-api-key"] == "sk-revoked-key-0001" {
                        json_resp(401, json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid key"}}))
                    } else {
                        sse(anthropic_text_sse("ok"))
                    }
                }
            }
        }),
    );
    let base = spawn(app).await;
    let toml = providers_cfg(
        &[("p", &base)],
        "",
        "[[models.tiers]]\ntarget = { kind = \"api_provider_pool\", providers = [\"p\"] }",
    );
    let h = Harness::new(&toml);
    h.add_key("p", "sk-revoked-key-0001");
    h.add_key("p", "sk-working-key-0002");
    for _ in 0..2 {
        let (s, _, _) = h.post("/v1/messages", req()).await;
        assert_eq!(s, 200);
    }
    // round robin: request 1 starts on the revoked key then retries the good one;
    // request 2 starts on the good key.
    assert_eq!(rec.count(), 3);
    let health = h.state.pool.status(&h.state.config.current());
    assert_eq!(health[0].key_count, 2);
    let dump = serde_json::to_string(&health).unwrap();
    assert!(!dump.contains("sk-working-key-0002") && !dump.contains("sk-revoked"));
}

/// Provider `p` with routes for `model-a` and `model-b` (besides the default
/// model), so `status()` never forgets their breakers as unrouted.
fn two_model_cfg() -> String {
    let tier = "[[models.tiers]]\ntarget = { kind = \"api_provider_pool\", providers = [\"p\"] }";
    let mut s = providers_cfg(
        &[("p", "http://127.0.0.1:9")],
        "[api_providers.breaker]\nfailure_threshold = 1\ncooldown_secs = 10",
        tier,
    );
    for m in ["model-a", "model-b"] {
        s.push_str(&format!("[[models]]\nmodel = \"{m}\"\n{tier}\n"));
    }
    s
}

#[tokio::test]
async fn half_open_probes_are_held_and_released_per_model() {
    let clock = ManualClock::new(Utc::now());
    let h = Harness::with(
        &two_model_cfg(),
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    let cfg = h.state.config.current();
    let p = cfg.api_provider("p").unwrap();
    h.state.pool.record_failure(p, "model-a");
    h.state.pool.record_failure(p, "model-b");
    clock.advance(Duration::seconds(11));
    // each model gets its own probe
    let probe_a = h.state.pool.check_available(p, "model-a").unwrap();
    let probe_b = h.state.pool.check_available(p, "model-b").unwrap();
    assert!(probe_a.is_probe() && probe_b.is_probe());
    // dropping b's probe frees b only
    drop(probe_b);
    assert_eq!(
        h.state.pool.check_available(p, "model-a").unwrap_err(),
        SkipReason::BreakerOpen
    );
    let again_b = h.state.pool.check_available(p, "model-b").unwrap();
    assert!(again_b.is_probe());
    drop(probe_a);
    assert!(
        h.state
            .pool
            .check_available(p, "model-a")
            .unwrap()
            .is_probe()
    );
}

#[tokio::test]
async fn a_stale_probe_never_releases_a_newer_probe_of_the_same_model() {
    let clock = ManualClock::new(Utc::now());
    let h = Harness::with(
        &two_model_cfg(),
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    let cfg = h.state.config.current();
    let p = cfg.api_provider("p").unwrap();
    h.state.pool.record_failure(p, "model-a");
    clock.advance(Duration::seconds(11));
    let stale = h.state.pool.check_available(p, "model-a").unwrap();
    assert!(stale.is_probe());
    // the probe's request succeeded (its breaker entry is forgotten) before
    // its admission dropped; model-a then fails again and re-probes
    h.state.pool.record_success("p", "model-a", None);
    assert_eq!(
        h.state.pool.breaker_state("p", "model-a"),
        BreakerState::Closed
    );
    h.state.pool.record_failure(p, "model-a");
    clock.advance(Duration::seconds(11));
    let fresh = h.state.pool.check_available(p, "model-a").unwrap();
    assert!(fresh.is_probe());
    // the stale admission drops: the fresh probe is still held
    drop(stale);
    assert_eq!(
        h.state.pool.check_available(p, "model-a").unwrap_err(),
        SkipReason::BreakerOpen
    );
    drop(fresh);
    assert!(
        h.state
            .pool
            .check_available(p, "model-a")
            .unwrap()
            .is_probe()
    );
}
