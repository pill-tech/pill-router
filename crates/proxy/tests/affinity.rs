//! Sticky session affinity over the Claude Code HTTP OAuth path: warm sessions
//! stay on their account through transient blips, and hard failures (quota,
//! auth, repeated 5xx) fail over and rebind cleanly.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::post;
use chrono::{Duration, Utc};
use common::*;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{
    AffinityDecision, LockKind, RoutingHint, RoutingHintKind, SessionKey, SessionKeySource,
};
use pill_router_core::{Clock, ManualClock, OAuthCredential, SubscriptionProvider};
use pill_router_proxy::oauth::{RateLimitApplier, model_scoped_claim, parse_unified_headers};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

const OPUS: &str = "claude-opus-5-5";
const SONNET: &str = "claude-sonnet-5-5";
const TOKEN_A: &str = "at-affinity-acct-a-0001";
const TOKEN_B: &str = "at-affinity-acct-b-0002";

/// One scripted upstream reply: a JSON body, or an SSE stream when `sse` is set.
#[derive(Clone)]
struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Value,
    sse: Option<String>,
}

/// A Claude `/v1/messages` mock: replies are queued per bearer token; an empty
/// queue answers 200 with a text stream naming the account.
#[derive(Clone, Default)]
struct Upstream {
    queues: Arc<Mutex<HashMap<String, VecDeque<Reply>>>>,
    hits: Arc<Mutex<Vec<(String, String)>>>,
    /// Advance this clock by this much while answering the next request, as
    /// if the upstream took that long.
    slow_next: Arc<Mutex<Option<(ManualClock, Duration)>>>,
}

impl Upstream {
    fn push(&self, token: &str, r: Reply) {
        self.queues
            .lock()
            .unwrap()
            .entry(token.to_string())
            .or_default()
            .push_back(r);
    }

    /// `(account, model)` of every upstream call so far.
    fn hits(&self) -> Vec<(String, String)> {
        self.hits.lock().unwrap().clone()
    }

    async fn spawn(&self) -> String {
        let up = self.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move |h: HeaderMap, b: Bytes| {
                let up = up.clone();
                async move {
                    let token = h["authorization"]
                        .to_str()
                        .unwrap()
                        .trim_start_matches("Bearer ")
                        .to_string();
                    let body: Value = serde_json::from_slice(&b).unwrap();
                    let acct = if token == TOKEN_A { "a" } else { "b" };
                    up.hits.lock().unwrap().push((
                        acct.to_string(),
                        body["model"].as_str().unwrap_or_default().to_string(),
                    ));
                    if let Some((clock, d)) = up.slow_next.lock().unwrap().take() {
                        clock.advance(d);
                    }
                    let next = up
                        .queues
                        .lock()
                        .unwrap()
                        .get_mut(&token)
                        .and_then(VecDeque::pop_front);
                    match next {
                        Some(r) => {
                            let mut resp: Response = match r.sse {
                                Some(text) => sse(text),
                                None => json_resp(r.status, r.body),
                            };
                            for (k, v) in r.headers {
                                resp.headers_mut().insert(k, v.parse().unwrap());
                            }
                            resp
                        }
                        None => sse(anthropic_text_sse(&format!("from {acct}"))),
                    }
                }
            }),
        );
        spawn(app).await
    }
}

fn harness(base: &str, clock: Option<ManualClock>) -> Harness {
    let toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{base}"
        [[accounts]]
        id = "a"
        provider = "claude_code"
        http_oauth_enabled = true
        [[accounts]]
        id = "b"
        provider = "claude_code"
        http_oauth_enabled = true
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        [[models]]
        model = "{SONNET}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        "#
    );
    let h = Harness::with(
        &toml,
        HarnessOpts {
            clock: clock.map(|c| Arc::new(c) as pill_router_core::SharedClock),
            ..Default::default()
        },
    );
    for (id, token) in [("a", TOKEN_A), ("b", TOKEN_B)] {
        h.db.upsert_account(id, SubscriptionProvider::ClaudeCode, "", "active")
            .unwrap();
        let cred = OAuthCredential {
            access_token: token.into(),
            ..Default::default()
        };
        h.db.set_account_credential(&h.vault, id, &cred.to_secret(), None)
            .unwrap();
    }
    h
}

async fn ask(h: &Harness, model: &str, session: &str) -> (u16, String) {
    let (status, _, body) = h
        .post_with(
            "/v1/messages",
            json!({"model": model, "max_tokens": 8, "stream": true,
                   "messages": [{"role": "user", "content": "hi"}]}),
            &[("x-claude-code-session-id", session)],
        )
        .await;
    (status.as_u16(), String::from_utf8_lossy(&body).into_owned())
}

fn key(v: &str) -> SessionKey {
    SessionKey {
        value: v.into(),
        source: SessionKeySource::Header,
        field: "x-claude-code-session-id".into(),
    }
}

fn bound(h: &Harness, model: &str, session: &str) -> Option<String> {
    h.router
        .affinity()
        .peek(model, session, h.router.now(), Duration::hours(1))
}

fn decision(h: &Harness, model: &str, session: &str) -> AffinityDecision {
    let cfg = h.state.config.current();
    h.router
        .plan_readonly(&cfg, model, Some(&key(session)))
        .unwrap()
        .affinity
}

fn status(code: u16, body: Value) -> Reply {
    Reply {
        status: code,
        headers: Vec::new(),
        body,
        sse: None,
    }
}

fn with_header(mut r: Reply, name: &'static str, value: &str) -> Reply {
    r.headers.push((name, value.to_string()));
    r
}

fn overloaded_529() -> Reply {
    status(
        529,
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    )
}

fn unified_rejection(claim: &str, reset: chrono::DateTime<Utc>) -> Reply {
    Reply {
        status: 429,
        headers: vec![
            ("anthropic-ratelimit-unified-status", "rejected".into()),
            (
                "anthropic-ratelimit-unified-representative-claim",
                claim.into(),
            ),
            (
                "anthropic-ratelimit-unified-reset",
                reset.timestamp().to_string(),
            ),
        ],
        body: json!({"type": "error", "error": {"type": "rate_limit_error", "message": "rate limited"}}),
        sse: None,
    }
}

#[test]
fn model_scoped_claims_are_recognized_and_account_wide_ones_are_not() {
    for (claim, want) in [
        ("seven_day_sonnet", Some("sonnet")),
        ("seven_day_opus", Some("opus")),
        ("SEVEN_DAY_HAIKU", Some("haiku")),
        ("7d_sonnet", Some("sonnet")),
        ("seven_day", None),
        ("five_hour", None),
        ("seven_day_oauth_apps", None),
        ("seven_day_overage_included", None),
        ("seven_day_mystery", None),
        ("", None),
    ] {
        assert_eq!(model_scoped_claim(claim, &[]).as_deref(), want, "{claim}");
    }
    // A scope the account already reports as a scoped weekly bucket counts.
    assert_eq!(
        model_scoped_claim("seven_day_fable", &["fable".to_string()]).as_deref(),
        Some("fable")
    );
}

#[test]
fn scoped_rejection_marks_only_its_bucket_and_never_locks_the_account() {
    let t0 = Utc::now();
    let clock = ManualClock::new(t0);
    let router = pill_router_core::routing::ModelPoolRouter::new(Arc::new(clock.clone()));
    let acct = pill_router_core::AccountConfig {
        id: "a".into(),
        provider: SubscriptionProvider::ClaudeCode,
        label: String::new(),
        enabled: true,
        http_oauth_enabled: true,
        plan_tier: String::new(),
        priority: 0,
        weight: 1,
    };
    let applier = RateLimitApplier::new();
    let reset = t0 + Duration::days(2);
    let mut h = HeaderMap::new();
    for (k, v) in [
        ("anthropic-ratelimit-unified-status", "rejected".to_string()),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "seven_day_sonnet".into(),
        ),
        (
            "anthropic-ratelimit-unified-reset",
            reset.timestamp().to_string(),
        ),
        ("anthropic-ratelimit-unified-7d-utilization", "0.6".into()),
    ] {
        h.insert(k, v.parse().unwrap());
    }
    let out = applier.apply_detailed(&router, &acct, &parse_unified_headers(&h), t0);
    assert_eq!(out.scoped_rejection.as_deref(), Some("sonnet"));
    assert!(router.locks().get("acct:a", t0).is_none());
    let q = router.quotas().get("a").unwrap();
    let b = q
        .bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "sonnet"))
        .unwrap();
    assert_eq!(b.used_pct, 100.0);
    assert_eq!(b.resets_at.unwrap().timestamp(), reset.timestamp());
    assert!(q.eligibility(OPUS, t0).eligible);
    let e = q.eligibility(SONNET, t0);
    assert!(!e.eligible);
    assert_eq!(e.reason.as_deref(), Some("EXHAUSTED:scoped_weekly:sonnet"));

    // A later rejection naming an earlier reset keeps the known later one.
    let mut h = HeaderMap::new();
    for (k, v) in [
        ("anthropic-ratelimit-unified-status", "rejected".to_string()),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "seven_day_sonnet".into(),
        ),
        (
            "anthropic-ratelimit-unified-reset",
            (t0 + Duration::days(1)).timestamp().to_string(),
        ),
    ] {
        h.insert(k, v.parse().unwrap());
    }
    applier.apply_detailed(
        &router,
        &acct,
        &parse_unified_headers(&h),
        t0 + Duration::milliseconds(500),
    );
    let q = router.quotas().get("a").unwrap();
    let b = q
        .bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "sonnet"))
        .unwrap();
    assert_eq!(b.resets_at.unwrap().timestamp(), reset.timestamp());

    // An account-wide claim still locks the whole account.
    let mut h = HeaderMap::new();
    h.insert(
        "anthropic-ratelimit-unified-status",
        "rejected".parse().unwrap(),
    );
    h.insert(
        "anthropic-ratelimit-unified-representative-claim",
        "seven_day".parse().unwrap(),
    );
    let out = applier.apply_detailed(
        &router,
        &acct,
        &parse_unified_headers(&h),
        t0 + Duration::seconds(1),
    );
    assert!(out.scoped_rejection.is_none());
    assert_eq!(
        router.locks().get("acct:a", t0).unwrap().kind,
        LockKind::Hard
    );
}

#[tokio::test]
async fn scoped_sonnet_rejection_keeps_warm_opus_session_on_its_account() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    let (st, body) = ask(&h, OPUS, "s-opus").await;
    assert_eq!(st, 200);
    assert!(body.contains("from a"));
    assert_eq!(bound(&h, OPUS, "s-opus").as_deref(), Some("acct:a"));

    up.push(
        TOKEN_A,
        unified_rejection("seven_day_sonnet", Utc::now() + Duration::days(3)),
    );
    let (st, body) = ask(&h, SONNET, "s-sonnet").await;
    assert_eq!(st, 200);
    assert!(body.contains("from b"), "{body}");
    assert_eq!(bound(&h, SONNET, "s-sonnet").as_deref(), Some("acct:b"));
    // No account-wide lock: only the sonnet family is paused on `a`.
    assert!(h.router.locks().get("acct:a", h.router.now()).is_none());

    assert_eq!(
        decision(&h, OPUS, "s-opus"),
        AffinityDecision::Hit {
            target: "acct:a".into()
        }
    );
    let (st, body) = ask(&h, OPUS, "s-opus").await;
    assert_eq!(st, 200);
    assert!(body.contains("from a"));
    // A new sonnet session skips `a` without calling it.
    let before = up.hits().len();
    let (_, body) = ask(&h, SONNET, "s-sonnet-2").await;
    assert!(body.contains("from b"));
    assert_eq!(up.hits()[before..], [("b".to_string(), SONNET.to_string())]);
}

#[tokio::test]
async fn hard_quota_rejection_fails_over_mid_session_and_rebinds() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    assert!(ask(&h, OPUS, "s1").await.1.contains("from a"));
    assert!(ask(&h, OPUS, "s2").await.1.contains("from a"));

    up.push(
        TOKEN_A,
        unified_rejection("five_hour", Utc::now() + Duration::hours(2)),
    );
    let (st, body) = ask(&h, OPUS, "s1").await;
    assert_eq!(st, 200);
    assert!(body.contains("from b"));
    assert_eq!(bound(&h, OPUS, "s1").as_deref(), Some("acct:b"));
    assert_eq!(
        h.router.locks().get("acct:a", h.router.now()).unwrap().kind,
        LockKind::Hard
    );
    assert_eq!(
        decision(&h, OPUS, "s1"),
        AffinityDecision::Hit {
            target: "acct:b".into()
        }
    );
    // The other session pinned to `a` fails over cleanly too.
    assert!(matches!(
        decision(&h, OPUS, "s2"),
        AffinityDecision::Failover { ref from, .. } if from == "acct:a"
    ));
    assert!(ask(&h, OPUS, "s2").await.1.contains("from b"));
    assert_eq!(bound(&h, OPUS, "s2").as_deref(), Some("acct:b"));
}

#[tokio::test]
async fn auth_failure_fails_over_and_rebinds() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    assert!(ask(&h, OPUS, "s1").await.1.contains("from a"));
    assert!(ask(&h, OPUS, "s2").await.1.contains("from a"));
    up.push(
        TOKEN_A,
        status(
            401,
            json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid token"}}),
        ),
    );
    let (st, body) = ask(&h, OPUS, "s1").await;
    assert_eq!(st, 200);
    assert!(body.contains("from b"));
    assert_eq!(bound(&h, OPUS, "s1").as_deref(), Some("acct:b"));
    assert_eq!(
        h.router.locks().get("acct:a", h.router.now()).unwrap().kind,
        LockKind::Hard
    );
    // The other pinned session is moved off (and unbound) on its next plan.
    let cfg = h.state.config.current();
    let p = h.router.plan(&cfg, OPUS, Some(&key("s2"))).unwrap();
    assert!(matches!(p.affinity, AffinityDecision::Failover { ref from, .. } if from == "acct:a"));
    assert!(bound(&h, OPUS, "s2").is_none());
}

#[tokio::test]
async fn transient_blips_keep_pinned_sessions_and_repeated_5xx_escalates() {
    let up = Upstream::default();
    let clock = ManualClock::new(Utc::now());
    let h = harness(&up.spawn().await, Some(clock.clone()));
    for s in ["s2", "s3", "s4"] {
        assert!(ask(&h, OPUS, s).await.1.contains("from a"), "{s}");
    }
    // The failing requests come from new conversations (no warm account to
    // retry on), one after another.

    // 1) A 529 without Retry-After: a 5s lock, within the 8s wait budget.
    up.push(TOKEN_A, overloaded_529());
    let (st, body) = ask(&h, OPUS, "f1").await;
    assert_eq!(st, 200);
    assert!(body.contains("from b"));
    let lock = h.router.locks().get("acct:a", clock.now()).unwrap();
    assert_eq!(lock.kind, LockKind::Transient);
    assert_eq!(lock.until - lock.rejected_at, Duration::seconds(5));
    assert_eq!(
        decision(&h, OPUS, "s2"),
        AffinityDecision::WaitThenUse {
            target: "acct:a".into(),
            wait_ms: 5000
        }
    );
    for s in ["s2", "s3", "s4"] {
        assert_eq!(bound(&h, OPUS, s).as_deref(), Some("acct:a"), "{s}");
    }

    // 2) Anthropic's terse 429 is transient too: still a short wait.
    clock.advance(Duration::seconds(6));
    up.push(
        TOKEN_A,
        status(
            429,
            json!({"type": "error", "error": {"type": "rate_limit_error", "message": "Error"}}),
        ),
    );
    assert!(ask(&h, OPUS, "f2").await.1.contains("from b"));
    assert!(matches!(
        decision(&h, OPUS, "s3"),
        AffinityDecision::WaitThenUse { wait_ms: 5000, .. }
    ));
    assert_eq!(bound(&h, OPUS, "s3").as_deref(), Some("acct:a"));

    // 3) A third transient failure in a row escalates past the wait budget.
    clock.advance(Duration::seconds(6));
    up.push(
        TOKEN_A,
        status(
            503,
            json!({"type": "error", "error": {"type": "api_error", "message": "unavailable"}}),
        ),
    );
    assert!(ask(&h, OPUS, "f3").await.1.contains("from b"));
    let lock = h.router.locks().get("acct:a", clock.now()).unwrap();
    let cfg = h.state.config.current();
    assert!(
        lock.remaining(clock.now()).num_milliseconds() as u64 > cfg.affinity.short_lock_wait_ms
    );
    assert!(matches!(
        decision(&h, OPUS, "s4"),
        AffinityDecision::Failover { ref from, .. } if from == "acct:a"
    ));
    let before = up.hits().len();
    assert!(ask(&h, OPUS, "s4").await.1.contains("from b"));
    assert_eq!(up.hits()[before..], [("b".to_string(), OPUS.to_string())]);
    assert_eq!(bound(&h, OPUS, "s4").as_deref(), Some("acct:b"));
}

#[tokio::test]
async fn requests_failing_together_in_one_blip_count_once() {
    let up = Upstream::default();
    let clock = ManualClock::new(Utc::now());
    let h = harness(&up.spawn().await, Some(clock.clone()));
    assert!(ask(&h, OPUS, "pinned").await.1.contains("from a"));
    for _ in 0..3 {
        up.push(TOKEN_A, overloaded_529());
    }
    // three requests in flight together (same send time) all hit the blip
    let (r1, r2, r3) = tokio::join!(
        ask(&h, OPUS, "c1"),
        ask(&h, OPUS, "c2"),
        ask(&h, OPUS, "c3")
    );
    for (st, body) in [r1, r2, r3] {
        assert_eq!(st, 200);
        assert!(body.contains("from b"), "{body}");
    }
    assert!(up.hits().iter().filter(|(a, _)| a == "a").count() >= 2);
    assert_eq!(h.router.locks().transient_streak("acct:a"), 1);
    let lock = h.router.locks().get("acct:a", clock.now()).unwrap();
    assert_eq!(lock.kind, LockKind::Transient);
    assert_eq!(lock.remaining(clock.now()), Duration::seconds(5));
    // the pinned session still just waits out the blip
    assert_eq!(
        decision(&h, OPUS, "pinned"),
        AffinityDecision::WaitThenUse {
            target: "acct:a".into(),
            wait_ms: 5000
        }
    );
    assert_eq!(bound(&h, OPUS, "pinned").as_deref(), Some("acct:a"));
}

#[tokio::test]
async fn allowed_headers_on_a_failing_stream_do_not_reset_the_streak() {
    let up = Upstream::default();
    let clock = ManualClock::new(Utc::now());
    let h = harness(&up.spawn().await, Some(clock.clone()));
    // A 200 with healthy unified headers whose stream then errors.
    let failing_200 = || {
        Reply {
        status: 200,
        headers: vec![
            ("anthropic-ratelimit-unified-status", "allowed".into()),
            ("anthropic-ratelimit-unified-5h-utilization", "0.5".into()),
        ],
        body: json!(null),
        sse: Some(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n"
                .into(),
        ),
    }
    };
    // `b` has used more of its 5h window than the 50% the headers report for
    // `a`, so every new conversation still tries `a` first.
    let mut qb = AccountQuota::new("b", SubscriptionProvider::ClaudeCode, clock.now());
    qb.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        90.0,
        Some(clock.now() + Duration::hours(4)),
    ));
    h.router.quotas().upsert(qb);
    for (i, s) in ["n1", "n2", "n3"].into_iter().enumerate() {
        up.push(TOKEN_A, failing_200());
        let (st, body) = ask(&h, OPUS, s).await;
        assert_eq!(st, 200);
        assert!(body.contains("from b"), "round {i}: {body}");
        assert_eq!(h.router.locks().transient_streak("acct:a"), i as u32 + 1);
        clock.advance(Duration::seconds(6));
    }
    clock.advance(Duration::seconds(-6));
    let lock = h.router.locks().get("acct:a", clock.now()).unwrap();
    let cfg = h.state.config.current();
    assert!(
        lock.remaining(clock.now()).num_milliseconds() as u64 > cfg.affinity.short_lock_wait_ms,
        "{lock:?}"
    );
    // the headers still updated the quota graph
    let q = h.router.quotas().get("a").unwrap();
    assert_eq!(
        q.bucket(&BucketKey::new(BucketKind::FiveHour))
            .unwrap()
            .used_pct,
        50.0
    );
}

#[tokio::test]
async fn warm_session_waits_out_a_brief_blip_and_stays_on_its_account() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    assert!(ask(&h, OPUS, "warm").await.1.contains("from a"));
    // a 529 asking for a 1s pause, then a normal reply
    up.push(TOKEN_A, with_header(overloaded_529(), "retry-after", "1"));
    let before = up.hits().len();
    let (st, body) = ask(&h, OPUS, "warm").await;
    assert_eq!(st, 200);
    assert!(body.contains("from a"), "{body}");
    assert_eq!(
        up.hits()[before..],
        [
            ("a".to_string(), OPUS.to_string()),
            ("a".to_string(), OPUS.to_string())
        ]
    );
    assert_eq!(bound(&h, OPUS, "warm").as_deref(), Some("acct:a"));
    // the success sent after the blip cleared it
    assert_eq!(h.router.locks().transient_streak("acct:a"), 0);
    assert!(h.router.locks().get("acct:a", h.router.now()).is_none());

    // A second failure on the retry is a real second strike: move on.
    up.push(TOKEN_A, with_header(overloaded_529(), "retry-after", "1"));
    up.push(TOKEN_A, with_header(overloaded_529(), "retry-after", "1"));
    let before = up.hits().len();
    let (_, body) = ask(&h, OPUS, "warm").await;
    assert!(body.contains("from b"), "{body}");
    let hits: Vec<_> = up.hits()[before..].iter().map(|(a, _)| a.clone()).collect();
    assert_eq!(hits, ["a", "a", "b"]);
    assert_eq!(h.router.locks().transient_streak("acct:a"), 2);
}

#[tokio::test]
async fn slow_transient_failure_on_the_sticky_account_fails_over_without_a_warm_retry() {
    let up = Upstream::default();
    let clock = ManualClock::new(Utc::now());
    let h = harness(&up.spawn().await, Some(clock.clone()));
    assert!(ask(&h, OPUS, "slow").await.1.contains("from a"));
    assert_eq!(
        decision(&h, OPUS, "slow"),
        AffinityDecision::Hit {
            target: "acct:a".into()
        }
    );
    // The sticky account takes longer than the whole wait budget to fail
    // with a short transient error.
    let cfg = h.state.config.current();
    let slow = Duration::milliseconds(cfg.affinity.short_lock_wait_ms as i64 + 1_000);
    *up.slow_next.lock().unwrap() = Some((clock.clone(), slow));
    up.push(TOKEN_A, with_header(overloaded_529(), "retry-after", "1"));
    // A warm retry would wait out the 1s lock; this expires it meanwhile, so
    // such a retry would land on `a` again.
    let expire = {
        let clock = clock.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            clock.advance(Duration::seconds(2));
        })
    };
    let before = up.hits().len();
    let (st, body) = ask(&h, OPUS, "slow").await;
    expire.await.unwrap();
    assert_eq!(st, 200);
    assert!(body.contains("from b"), "{body}");
    let hits: Vec<_> = up.hits()[before..].iter().map(|(a, _)| a.clone()).collect();
    assert_eq!(hits, ["a", "b"]);
    // the failure is still a strike
    assert_eq!(h.router.locks().transient_streak("acct:a"), 1);
}

#[tokio::test]
async fn waiting_session_skips_an_account_that_turns_hard_while_it_waits() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    assert!(ask(&h, OPUS, "p1").await.1.contains("from a"));
    h.router.observe_rejection(
        "acct:a",
        LockKind::Transient,
        Some(Duration::seconds(1)),
        None,
        "529",
    );
    assert!(matches!(
        decision(&h, OPUS, "p1"),
        AffinityDecision::WaitThenUse { .. }
    ));
    let router = h.router.clone();
    let turn_hard = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        router.observe_rejection("acct:a", LockKind::Hard, None, None, "quota exhausted");
    });
    let before = up.hits().len();
    let (st, body) = ask(&h, OPUS, "p1").await;
    turn_hard.await.unwrap();
    assert_eq!(st, 200);
    assert!(body.contains("from b"), "{body}");
    assert_eq!(up.hits()[before..], [("b".to_string(), OPUS.to_string())]);
}

#[tokio::test]
async fn mismatched_scope_pause_is_short_and_not_a_strike() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    // an Opus request answered with a Sonnet-scoped weekly rejection that
    // asks to retry in three days
    let three_days = (3 * 24 * 3600).to_string();
    up.push(
        TOKEN_A,
        with_header(
            unified_rejection("seven_day_sonnet", Utc::now() + Duration::days(3)),
            "retry-after",
            &three_days,
        ),
    );
    let (st, body) = ask(&h, OPUS, "o1").await;
    assert_eq!(st, 200);
    assert!(body.contains("from b"), "{body}");
    let now = h.router.now();
    let lock = h.router.locks().get("acct:a", now).unwrap();
    assert_eq!(lock.kind, LockKind::Transient);
    assert!(lock.remaining(now) <= Duration::seconds(5), "{lock:?}");
    assert_eq!(h.router.locks().transient_streak("acct:a"), 0);
    // Opus stays eligible on `a`; only Sonnet is paused there
    let q = h.router.quotas().get("a").unwrap();
    assert!(q.eligibility(OPUS, now).eligible);
    assert!(!q.eligibility(SONNET, now).eligible);
}

#[tokio::test]
async fn claude_code_user_id_keeps_affinity_when_account_uuid_appears() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    let sid = "6a0c1f8e-2d3b-4e5f-8a9b-0c1d2e3f4a5b";
    let send = |user_id: Value| {
        let h = &h;
        async move {
            let (_, _, body) = h
                .post(
                    "/v1/messages",
                    json!({"model": OPUS, "max_tokens": 8, "stream": true,
                           "metadata": {"user_id": user_id},
                           "messages": [{"role": "user", "content": "hi"}]}),
                )
                .await;
            String::from_utf8_lossy(&body).into_owned()
        }
    };
    assert!(
        send(json!(format!("user_d1e2_account__session_{sid}")))
            .await
            .contains("from a")
    );
    // The planner now prefers b; the warm session must stay on a.
    h.router.hints().publish(vec![RoutingHint {
        account_id: "b".into(),
        kind: RoutingHintKind::DrainForRestartCredit,
        weight: 1.0,
        expires_at: Utc::now() + Duration::hours(1),
        reason: "drain".into(),
    }]);
    let json_form =
        json!({"device_id": "d1e2", "account_uuid": "acct-uuid-1", "session_id": sid}).to_string();
    assert!(send(json!(json_form)).await.contains("from a"));
    assert!(
        send(json!({"device_id": "d1e2", "account_uuid": "acct-uuid-1", "session_id": sid}))
            .await
            .contains("from a")
    );
    // A different conversation follows the planner.
    assert!(
        send(json!("user_d1e2_account_acct-uuid-1_session_other"))
            .await
            .contains("from b")
    );
}
