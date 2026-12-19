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
use pill_router_proxy::oauth::{
    RateLimitApplier, UnifiedRateLimit, model_scoped_claim, parse_unified_headers,
};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

const OPUS: &str = "claude-opus-5-5";
const SONNET: &str = "claude-sonnet-5-5";
const HAIKU: &str = "claude-haiku-5-5";
const FABLE: &str = "claude-fable-5-2";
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
        [[models]]
        model = "{HAIKU}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        [[models]]
        model = "{FABLE}"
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
        ("seven_day_fable", Some("fable")),
        ("seven_day_mythos", Some("mythos")),
        ("7d_fable", Some("fable")),
        ("seven_day_overage_included", None),
        ("seven_day_scoped", None),
        ("seven_day_cowork", None),
        ("7d_cowork", None),
        ("seven_day_omelette", Some("omelette")),
        ("SEVEN_DAY_OMELETTE", Some("omelette")),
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
    // A known scope keeps the stored bucket's casing.
    assert_eq!(
        model_scoped_claim("seven_day_fable", &["Fable".to_string()]).as_deref(),
        Some("Fable")
    );
    // A product-surface cap never counts, even when a bucket was stored for it.
    assert_eq!(
        model_scoped_claim("seven_day_cowork", &["cowork".to_string()]),
        None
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

fn claude_account(id: &str) -> pill_router_core::AccountConfig {
    pill_router_core::AccountConfig {
        id: id.into(),
        provider: SubscriptionProvider::ClaudeCode,
        label: String::new(),
        enabled: true,
        http_oauth_enabled: true,
        plan_tier: String::new(),
        priority: 0,
        weight: 1,
    }
}

/// A Claude account's quota: `seven_day` (and `five_hour` when given) plus a
/// `scoped_weekly:fable` allowance at `fable_pct`.
fn claude_quota(
    id: &str,
    now: chrono::DateTime<Utc>,
    five_hour: Option<f64>,
    seven_day: f64,
    fable_pct: Option<f64>,
) -> AccountQuota {
    let mut q = AccountQuota::new(id, SubscriptionProvider::ClaudeCode, now);
    if let Some(p) = five_hour {
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            p,
            Some(now + Duration::hours(3)),
        ));
    }
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        seven_day,
        Some(now + Duration::days(4)),
    ));
    if let Some(p) = fable_pct {
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
            p,
            Some(now + Duration::days(5)),
        ));
    }
    q
}

/// A router at `t0` whose account `a` has `seven_day` used (and `five_hour`
/// when given) and a `scoped_weekly:fable` allowance at 40%.
fn scoped_router(
    t0: chrono::DateTime<Utc>,
    five_hour: Option<f64>,
    seven_day: f64,
) -> pill_router_core::routing::ModelPoolRouter {
    let router = pill_router_core::routing::ModelPoolRouter::new(Arc::new(ManualClock::new(t0)));
    router
        .quotas()
        .upsert(claude_quota("a", t0, five_hour, seven_day, Some(40.0)));
    router
}

fn rejection(pairs: &[(&'static str, String)]) -> UnifiedRateLimit {
    let mut h = HeaderMap::new();
    h.insert(
        "anthropic-ratelimit-unified-status",
        "rejected".parse().unwrap(),
    );
    for (k, v) in pairs {
        h.insert(*k, v.parse().unwrap());
    }
    parse_unified_headers(&h)
}

#[test]
fn unnamed_scoped_rejection_pauses_only_the_requested_family() {
    let t0 = Utc::now();
    let reset = t0 + Duration::days(6);
    for claim in [
        Some("seven_day_overage_included"),
        Some("overage_included"),
        None,
    ] {
        let router = scoped_router(t0, None, 66.0);
        let mut pairs = vec![
            (
                "anthropic-ratelimit-unified-reset",
                reset.timestamp().to_string(),
            ),
            ("anthropic-ratelimit-unified-7d-utilization", "0.66".into()),
        ];
        if let Some(c) = claim {
            pairs.push((
                "anthropic-ratelimit-unified-representative-claim",
                c.to_string(),
            ));
        }
        let out = RateLimitApplier::new().apply_detailed_for_model(
            &router,
            &claude_account("a"),
            &rejection(&pairs),
            t0,
            Some(FABLE),
        );
        assert_eq!(out.scoped_rejection.as_deref(), Some("fable"), "{claim:?}");
        assert!(
            router.locks().get("acct:a", t0).is_none(),
            "{claim:?}: the whole account must stay unlocked"
        );
        let q = router.quotas().get("a").unwrap();
        let fable = q
            .bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "fable"))
            .unwrap();
        assert_eq!(fable.used_pct, 100.0);
        assert_eq!(fable.resets_at.unwrap().timestamp(), reset.timestamp());
        assert_eq!(
            q.bucket(&BucketKey::new(BucketKind::SevenDay))
                .unwrap()
                .used_pct,
            66.0
        );
        for m in [OPUS, SONNET, HAIKU] {
            assert!(q.eligibility(m, t0).eligible, "{claim:?}: {m}");
        }
        assert!(!q.eligibility(FABLE, t0).eligible);
    }

    // Without a requested model, a scoped marker names the account's only
    // scoped weekly bucket.
    let router = scoped_router(t0, None, 66.0);
    let out = RateLimitApplier::new().apply_detailed(
        &router,
        &claude_account("a"),
        &rejection(&[(
            "anthropic-ratelimit-unified-representative-claim",
            "seven_day_overage_included".into(),
        )]),
        t0,
    );
    assert_eq!(out.scoped_rejection.as_deref(), Some("fable"));
    assert!(router.locks().get("acct:a", t0).is_none());
}

/// What a case names, the account's `five_hour` and `seven_day` use, the
/// requested model and the rejection.
type WideCase = (
    &'static str,
    Option<f64>,
    f64,
    Option<&'static str>,
    UnifiedRateLimit,
);

#[test]
fn account_wide_rejections_still_lock_the_whole_account() {
    let t0 = Utc::now();
    let claim = |c: &str| {
        (
            "anthropic-ratelimit-unified-representative-claim",
            c.to_string(),
        )
    };
    let cases: Vec<WideCase> = vec![
        (
            "seven_day claim",
            None,
            66.0,
            Some(FABLE),
            rejection(&[claim("seven_day")]),
        ),
        (
            "five_hour claim",
            Some(40.0),
            66.0,
            Some(FABLE),
            rejection(&[claim("five_hour")]),
        ),
        (
            "7d claim",
            None,
            66.0,
            Some(FABLE),
            rejection(&[claim("7d")]),
        ),
        (
            "seven_day_oauth_apps claim",
            None,
            66.0,
            Some(FABLE),
            rejection(&[claim("seven_day_oauth_apps")]),
        ),
        (
            "7d_oauth_apps claim",
            None,
            66.0,
            Some(FABLE),
            rejection(&[claim("7d_oauth_apps")]),
        ),
        (
            "seven_day at 100% in the headers",
            None,
            66.0,
            Some(FABLE),
            rejection(&[("anthropic-ratelimit-unified-7d-utilization", "1.0".into())]),
        ),
        (
            "five_hour at 100% in the headers",
            None,
            66.0,
            Some(FABLE),
            rejection(&[
                claim("seven_day_overage_included"),
                ("anthropic-ratelimit-unified-5h-utilization", "1.0".into()),
            ]),
        ),
        (
            "seven_day at 100% in the quota graph",
            None,
            100.0,
            Some(FABLE),
            rejection(&[claim("seven_day_overage_included")]),
        ),
        (
            "five_hour at 100% in the quota graph",
            Some(100.0),
            66.0,
            Some(FABLE),
            rejection(&[]),
        ),
        (
            "a model without a scoped weekly bucket",
            None,
            66.0,
            Some(OPUS),
            rejection(&[]),
        ),
        (
            "no model and no scoped marker",
            None,
            66.0,
            None,
            rejection(&[]),
        ),
    ];
    for (what, five, seven, model, rl) in cases {
        let router = scoped_router(t0, five, seven);
        let out = RateLimitApplier::new().apply_detailed_for_model(
            &router,
            &claude_account("a"),
            &rl,
            t0,
            model,
        );
        assert!(out.scoped_rejection.is_none(), "{what}");
        assert_eq!(
            router.locks().get("acct:a", t0).map(|l| l.kind),
            Some(LockKind::Hard),
            "{what}"
        );
        let q = router.quotas().get("a").unwrap();
        assert_eq!(
            q.bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "fable"))
                .unwrap()
                .used_pct,
            40.0,
            "{what}: the scoped bucket is untouched"
        );
    }
}

#[test]
fn scoped_marker_for_another_familys_sole_bucket_locks_the_account() {
    // A sonnet request rejected with a scoped marker on an account whose only
    // scoped weekly bucket is fable: fable is not what ran out, so its bucket
    // stays as it was and the whole account is locked (a clean poll heals it).
    let t0 = Utc::now();
    let router = scoped_router(t0, None, 66.0);
    let out = RateLimitApplier::new().apply_detailed_for_model(
        &router,
        &claude_account("a"),
        &rejection(&[
            (
                "anthropic-ratelimit-unified-representative-claim",
                "seven_day_overage_included".into(),
            ),
            ("anthropic-ratelimit-unified-7d-utilization", "0.66".into()),
        ]),
        t0,
        Some(SONNET),
    );
    assert!(out.scoped_rejection.is_none());
    assert_eq!(
        router.locks().get("acct:a", t0).map(|l| l.kind),
        Some(LockKind::Hard)
    );
    let q = router.quotas().get("a").unwrap();
    assert_eq!(
        q.bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "fable"))
            .unwrap()
            .used_pct,
        40.0,
        "another family's scoped bucket is never exhausted"
    );
}

/// Seed `a` with `seven_day` used and a `scoped_weekly:fable` allowance, and
/// `b` nearly out (`b_seven_day`), so new conversations try `a` first.
fn seed_scoped(h: &Harness, a_seven_day: f64, b_seven_day: f64) {
    let now = h.router.now();
    h.router
        .quotas()
        .upsert(claude_quota("a", now, None, a_seven_day, Some(50.0)));
    h.router
        .quotas()
        .upsert(claude_quota("b", now, None, b_seven_day, None));
}

fn weekly_limit_429() -> Reply {
    status(
        429,
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": "Weekly usage limit reached"}}),
    )
}

#[tokio::test]
async fn plain_429_for_a_scoped_model_pauses_only_that_family() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    seed_scoped(&h, 80.0, 97.0);
    up.push(TOKEN_A, weekly_limit_429());
    let (st, body) = ask(&h, FABLE, "s-fable").await;
    assert_eq!(st, 200);
    assert!(body.contains("from b"), "{body}");
    assert_eq!(up.hits()[0], ("a".to_string(), FABLE.to_string()));
    assert!(
        h.router.locks().get("acct:a", h.router.now()).is_none(),
        "a plain scoped 429 must not lock the whole account"
    );
    let q = h.router.quotas().get("a").unwrap();
    assert_eq!(
        q.bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "fable"))
            .unwrap()
            .used_pct,
        100.0
    );
    for (m, s) in [(OPUS, "s-opus"), (SONNET, "s-sonnet"), (HAIKU, "s-haiku")] {
        let (st, body) = ask(&h, m, s).await;
        assert_eq!(st, 200, "{m}");
        assert!(body.contains("from a"), "{m}: {body}");
    }
    // A new fable conversation skips `a` without calling it.
    let before = up.hits().len();
    let (_, body) = ask(&h, FABLE, "s-fable-2").await;
    assert!(body.contains("from b"), "{body}");
    assert_eq!(up.hits()[before..], [("b".to_string(), FABLE.to_string())]);
}

/// A quota `429` whose unified headers are `allowed`: the claim names only the
/// binding window, so it says nothing about what ran out.
fn allowed_quota_429(five_hour: &str, seven_day: &str) -> Reply {
    let mut r = weekly_limit_429();
    r.headers = vec![
        ("anthropic-ratelimit-unified-status", "allowed".into()),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "five_hour".into(),
        ),
        (
            "anthropic-ratelimit-unified-5h-utilization",
            five_hour.into(),
        ),
        (
            "anthropic-ratelimit-unified-7d-utilization",
            seven_day.into(),
        ),
    ];
    r
}

#[tokio::test]
async fn allowed_header_quota_429_for_a_scoped_model_pauses_only_that_family() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    seed_scoped(&h, 66.0, 97.0);
    up.push(TOKEN_A, allowed_quota_429("0.10", "0.66"));
    let (st, body) = ask(&h, FABLE, "s-fable").await;
    assert_eq!(st, 200);
    assert!(body.contains("from b"), "{body}");
    assert_eq!(up.hits()[0], ("a".to_string(), FABLE.to_string()));
    assert!(
        h.router.locks().get("acct:a", h.router.now()).is_none(),
        "an allowed five_hour claim must not lock the whole account"
    );
    let q = h.router.quotas().get("a").unwrap();
    assert_eq!(
        q.bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "fable"))
            .unwrap()
            .used_pct,
        100.0
    );
    for (m, s) in [(OPUS, "s-opus"), (SONNET, "s-sonnet"), (HAIKU, "s-haiku")] {
        let (st, body) = ask(&h, m, s).await;
        assert_eq!(st, 200, "{m}");
        assert!(body.contains("from a"), "{m}: {body}");
    }
}

#[tokio::test]
async fn allowed_header_quota_429_with_a_full_five_hour_window_locks_the_account() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    seed_scoped(&h, 66.0, 97.0);
    up.push(TOKEN_A, allowed_quota_429("1.0", "0.66"));
    let (st, body) = ask(&h, FABLE, "s-fable").await;
    assert_eq!(st, 200);
    assert!(body.contains("from b"), "{body}");
    assert_eq!(up.hits()[0], ("a".to_string(), FABLE.to_string()));
    assert_eq!(
        h.router
            .locks()
            .get("acct:a", h.router.now())
            .map(|l| l.kind),
        Some(LockKind::Hard)
    );
    let q = h.router.quotas().get("a").unwrap();
    assert_eq!(
        q.bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "fable"))
            .unwrap()
            .used_pct,
        50.0
    );
}

#[tokio::test]
async fn unified_overage_included_rejection_keeps_other_models_on_the_account() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    seed_scoped(&h, 66.0, 97.0);
    up.push(
        TOKEN_A,
        unified_rejection("seven_day_overage_included", Utc::now() + Duration::days(3)),
    );
    let (st, body) = ask(&h, FABLE, "s-fable").await;
    assert_eq!(st, 200);
    assert!(body.contains("from b"), "{body}");
    assert!(h.router.locks().get("acct:a", h.router.now()).is_none());
    let (st, body) = ask(&h, OPUS, "s-opus").await;
    assert_eq!(st, 200);
    assert!(body.contains("from a"), "{body}");
}

#[tokio::test]
async fn plain_429_with_a_nearly_full_general_window_locks_the_account() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    seed_scoped(&h, 99.5, 99.8);
    up.push(TOKEN_A, weekly_limit_429());
    let (st, body) = ask(&h, FABLE, "s-fable").await;
    assert_eq!(st, 200);
    assert!(body.contains("from b"), "{body}");
    assert_eq!(up.hits()[0], ("a".to_string(), FABLE.to_string()));
    assert_eq!(
        h.router
            .locks()
            .get("acct:a", h.router.now())
            .map(|l| l.kind),
        Some(LockKind::Hard)
    );
    let q = h.router.quotas().get("a").unwrap();
    assert_eq!(
        q.bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "fable"))
            .unwrap()
            .used_pct,
        50.0
    );
}

#[tokio::test]
async fn plain_429_for_a_model_without_a_scoped_bucket_locks_the_account() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    seed_scoped(&h, 80.0, 97.0);
    up.push(TOKEN_A, weekly_limit_429());
    let (st, body) = ask(&h, OPUS, "s-opus").await;
    assert_eq!(st, 200);
    assert!(body.contains("from b"), "{body}");
    assert_eq!(
        h.router
            .locks()
            .get("acct:a", h.router.now())
            .map(|l| l.kind),
        Some(LockKind::Hard)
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

/// Seed `a` with `seven_day` at 66% and one scoped weekly bucket named
/// `scope` at 50%, and `b` nearly out, so new conversations try `a` first.
fn seed_scope(h: &Harness, scope: &str) {
    let now = h.router.now();
    let mut a = claude_quota("a", now, None, 66.0, None);
    a.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, scope),
        50.0,
        Some(now + Duration::days(5)),
    ));
    h.router.quotas().upsert(a);
    h.router
        .quotas()
        .upsert(claude_quota("b", now, None, 97.0, None));
}

/// The scoped weekly buckets of account `id`, as `(scope, used_pct)`.
fn scoped_buckets(h: &Harness, id: &str) -> Vec<(String, f64)> {
    h.router
        .quotas()
        .get(id)
        .unwrap()
        .buckets
        .iter()
        .filter(|b| b.key.kind == BucketKind::ScopedWeekly)
        .map(|b| (b.key.scope.clone().unwrap_or_default(), b.used_pct))
        .collect()
}

/// Error kinds recorded against account `a`.
fn account_a_error_kinds(h: &Harness) -> Vec<String> {
    h.db.recent_errors(100)
        .unwrap()
        .into_iter()
        .filter(|e| e.target.as_deref() == Some("acct:a"))
        .map(|e| e.kind)
        .collect()
}

/// Assert account `a` was neither locked nor struck by a scoped rejection.
fn assert_scoped_pause_only(h: &Harness, what: &str) {
    let now = h.router.now();
    assert!(
        h.router.locks().get("acct:a", now).is_none(),
        "{what}: the whole account must stay unlocked"
    );
    assert_eq!(h.router.locks().transient_streak("acct:a"), 0, "{what}");
    assert_eq!(
        account_a_error_kinds(h),
        vec!["quota_exhausted".to_string()],
        "{what}: a scoped quota rejection, never a transient pause"
    );
}

#[tokio::test]
async fn mixed_case_stored_scope_rejection_is_not_a_transient_pause() {
    for claim in ["seven_day_overage_included", "seven_day_fable"] {
        let up = Upstream::default();
        let h = harness(&up.spawn().await, None);
        seed_scope(&h, "Fable");
        up.push(
            TOKEN_A,
            unified_rejection(claim, Utc::now() + Duration::days(3)),
        );
        let (st, body) = ask(&h, FABLE, "s-fable").await;
        assert_eq!(st, 200, "{claim}");
        assert!(body.contains("from b"), "{claim}: {body}");
        assert_eq!(up.hits()[0], ("a".to_string(), FABLE.to_string()));
        assert_scoped_pause_only(&h, claim);
        assert_eq!(
            scoped_buckets(&h, "a"),
            vec![("Fable".to_string(), 100.0)],
            "{claim}: the stored bucket is updated in place"
        );
        let (st, body) = ask(&h, OPUS, "s-opus").await;
        assert_eq!(st, 200, "{claim}");
        assert!(body.contains("from a"), "{claim}: {body}");
    }
}

#[tokio::test]
async fn display_name_scope_rejection_pauses_only_its_model() {
    let rung_1 = unified_rejection("seven_day_overage_included", Utc::now() + Duration::days(3));
    for (what, reply) in [("rung 1", rung_1), ("rung 2", weekly_limit_429())] {
        let up = Upstream::default();
        let h = harness(&up.spawn().await, None);
        seed_scope(&h, "claude_fable_5.2");
        up.push(TOKEN_A, reply);
        let (st, body) = ask(&h, FABLE, "s-fable").await;
        assert_eq!(st, 200, "{what}");
        assert!(body.contains("from b"), "{what}: {body}");
        assert_eq!(up.hits()[0], ("a".to_string(), FABLE.to_string()));
        assert_scoped_pause_only(&h, what);
        assert_eq!(
            scoped_buckets(&h, "a"),
            vec![("claude_fable_5.2".to_string(), 100.0)],
            "{what}"
        );
        let now = h.router.now();
        let q = h.router.quotas().get("a").unwrap();
        assert!(!q.eligibility(FABLE, now).eligible, "{what}");
        assert!(q.eligibility("claude-fable-5-1", now).eligible, "{what}");
        assert!(q.eligibility(OPUS, now).eligible, "{what}");
        let (st, body) = ask(&h, OPUS, "s-opus").await;
        assert_eq!(st, 200, "{what}");
        assert!(body.contains("from a"), "{what}: {body}");
    }
}

#[tokio::test]
async fn codenamed_opus_weekly_rejection_pauses_only_opus() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await, None);
    seed_scope(&h, "fable");
    up.push(
        TOKEN_A,
        unified_rejection("seven_day_omelette", Utc::now() + Duration::days(3)),
    );
    let (st, body) = ask(&h, OPUS, "s-opus").await;
    assert_eq!(st, 200);
    assert!(body.contains("from b"), "{body}");
    assert_eq!(up.hits()[0], ("a".to_string(), OPUS.to_string()));
    assert_scoped_pause_only(&h, "seven_day_omelette");
    assert_eq!(
        scoped_buckets(&h, "a"),
        vec![("fable".to_string(), 50.0), ("omelette".to_string(), 100.0)]
    );
    // Sonnet keeps `a`; a new Opus conversation skips it without calling it.
    let (st, body) = ask(&h, SONNET, "s-sonnet").await;
    assert_eq!(st, 200);
    assert!(body.contains("from a"), "{body}");
    let before = up.hits().len();
    let (_, body) = ask(&h, OPUS, "s-opus-2").await;
    assert!(body.contains("from b"), "{body}");
    assert_eq!(up.hits()[before..], [("b".to_string(), OPUS.to_string())]);
}

#[tokio::test]
async fn cowork_rejection_locks_the_account_and_spares_scoped_buckets() {
    for claim in ["seven_day_cowork", "7d_cowork"] {
        let up = Upstream::default();
        let h = harness(&up.spawn().await, None);
        seed_scope(&h, "fable");
        up.push(
            TOKEN_A,
            unified_rejection(claim, Utc::now() + Duration::days(3)),
        );
        let (st, body) = ask(&h, FABLE, "s-fable").await;
        assert_eq!(st, 200, "{claim}");
        assert!(body.contains("from b"), "{claim}: {body}");
        assert_eq!(up.hits()[0], ("a".to_string(), FABLE.to_string()));
        assert_eq!(
            h.router
                .locks()
                .get("acct:a", h.router.now())
                .map(|l| l.kind),
            Some(LockKind::Hard),
            "{claim}: a product-surface cap is account-wide"
        );
        assert_eq!(
            scoped_buckets(&h, "a"),
            vec![("fable".to_string(), 50.0)],
            "{claim}: no model's scoped bucket is exhausted"
        );
    }
}
