//! Activity events the data plane records on its own: an account paused at
//! its limit (or after repeated failures), a request moving to another
//! subscription account, and paid-API spill behind subscriptions.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::routing::post;
use chrono::{Duration, Utc};
use common::*;
use futures::StreamExt;
use pill_router_core::events::{ActivityEvent, ActivityEventKind, ActivityQuery, ActivitySeverity};
use pill_router_core::routing::LockKind;
use pill_router_core::{AccountConfig, ManualClock, SubscriptionProvider};
use pill_router_proxy::oauth::{RateLimitApplier, parse_unified_headers};
use pill_router_proxy::{
    AccountLock, CanonicalRequest, CanonicalStream, ErrorKind, ExecContext, ExecError, StreamEvent,
    SubscriptionBackend,
};
use serde_json::json;
use std::sync::Arc;

fn events(h: &Harness, kind: ActivityEventKind) -> Vec<ActivityEvent> {
    h.db.query_activity_events(&ActivityQuery {
        kind: Some(kind),
        ..Default::default()
    })
    .unwrap()
    .events
}

fn ok_stream(text: &str) -> CanonicalStream {
    futures::stream::iter(vec![
        Ok(StreamEvent::MessageStart {
            id: None,
            model: None,
        }),
        Ok(StreamEvent::TextDelta { text: text.into() }),
        Ok(StreamEvent::Stop {
            reason: "end_turn".into(),
        }),
    ])
    .boxed()
}

/// `acct-1` fails before output (overloaded), `acct-2` is out of quota,
/// any other account answers.
struct FailoverBackend;

#[async_trait]
impl SubscriptionBackend for FailoverBackend {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        match account.id.as_str() {
            "acct-1" => Ok(futures::stream::iter(vec![
                Ok(StreamEvent::MessageStart {
                    id: None,
                    model: None,
                }),
                Ok(StreamEvent::Error {
                    kind: ErrorKind::Transient,
                    message: "overloaded: capacity".into(),
                }),
            ])
            .boxed()),
            "acct-2" => Err(ExecError::QuotaExhausted { reset_at: None }),
            id => Ok(ok_stream(&format!("from {id}"))),
        }
    }
}

/// Every account answers.
struct OkBackend;

#[async_trait]
impl SubscriptionBackend for OkBackend {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        Ok(ok_stream(&format!("from {}", account.id)))
    }
}

/// Every account is out of quota.
struct ExhaustedBackend;

#[async_trait]
impl SubscriptionBackend for ExhaustedBackend {
    async fn execute(
        &self,
        _account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        Err(ExecError::QuotaExhausted { reset_at: None })
    }
}

const THREE_ACCOUNTS: &str = r#"
    [[accounts]]
    id = "acct-1"
    provider = "claude_code"
    label = "Work"
    [[accounts]]
    id = "acct-2"
    provider = "claude_code"
    label = "Spare"
    [[accounts]]
    id = "acct-3"
    provider = "claude_code"
    label = "Home"

    [[models]]
    model = "claude-opus-5-5"
    [[models.tiers]]
    strategy = "strict_priority"
    target = { kind = "subscription_pool", provider = "claude_code" }
"#;

fn chat(session: Option<&str>) -> (serde_json::Value, Vec<(&'static str, String)>) {
    let body = json!({"model": "claude-opus-5-5", "stream": true,
        "messages": [{"role": "user", "content": "hi"}]});
    let headers = session
        .map(|s| vec![("x-session-id", s.to_string())])
        .unwrap_or_default();
    (body, headers)
}

async fn send_chat(h: &Harness, session: Option<&str>) -> String {
    let (body, headers) = chat(session);
    let hdrs: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (status, _, out) = h.post_with("/v1/chat/completions", body, &hdrs).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    frames(&out)
        .iter()
        .filter_map(|(_, v)| v["choices"][0]["delta"]["content"].as_str())
        .collect()
}

#[tokio::test]
async fn failover_records_one_switch_and_the_new_limit_only() {
    let h = Harness::with(
        THREE_ACCOUNTS,
        HarnessOpts {
            backend: Some(Arc::new(FailoverBackend)),
            ..Default::default()
        },
    );
    assert_eq!(send_chat(&h, None).await, "from acct-3");

    let switches = events(&h, ActivityEventKind::AccountSwitch);
    assert_eq!(switches.len(), 1, "{switches:?}");
    let s = &switches[0];
    assert_eq!(s.summary, "Switched claude-opus-5-5 from Work to Home");
    assert_eq!(s.severity, ActivitySeverity::Info);
    assert_eq!(s.account_id.as_deref(), Some("acct-3"));
    assert_eq!(s.provider.as_deref(), Some("claude_code"));
    assert_eq!(s.model.as_deref(), Some("claude-opus-5-5"));
    let d = s.detail.as_ref().unwrap();
    assert_eq!(d["from_account_id"], "acct-1");
    assert_eq!(d["to_account_id"], "acct-3");

    // acct-2's limit is news; one overloaded reply on acct-1 is not.
    let locks = events(&h, ActivityEventKind::QuotaLock);
    assert_eq!(locks.len(), 1, "{locks:?}");
    assert_eq!(locks[0].account_id.as_deref(), Some("acct-2"));
    assert_eq!(locks[0].severity, ActivitySeverity::Warn);
    assert!(
        locks[0]
            .summary
            .starts_with("Spare reached its limit for claude-opus-5-5; paused until "),
        "{}",
        locks[0].summary
    );
    assert_eq!(locks[0].detail.as_ref().unwrap()["cause"], "limit");
    assert!(events(&h, ActivityEventKind::PaidApiSpill).is_empty());
    for e in switches.iter().chain(&locks) {
        for jargon in ["LOCKED:", "acct:", "ACP", "SSE", "{"] {
            assert!(!e.summary.contains(jargon), "{jargon} in {}", e.summary);
        }
    }
}

#[tokio::test]
async fn a_session_failing_over_off_its_account_is_a_switch_a_plain_request_is_not() {
    let h = Harness::with(
        THREE_ACCOUNTS,
        HarnessOpts {
            backend: Some(Arc::new(OkBackend)),
            ..Default::default()
        },
    );
    assert_eq!(send_chat(&h, Some("sess-1")).await, "from acct-1");
    assert!(events(&h, ActivityEventKind::AccountSwitch).is_empty());

    // The session's account hits its limit elsewhere: the next turn fails
    // over without a failed attempt of its own.
    h.router
        .observe_rejection("acct:acct-1", LockKind::Hard, None, None, "x");
    assert_eq!(send_chat(&h, Some("sess-1")).await, "from acct-2");
    let switches = events(&h, ActivityEventKind::AccountSwitch);
    assert_eq!(switches.len(), 1, "{switches:?}");
    assert_eq!(
        switches[0].summary,
        "Switched claude-opus-5-5 from Work to Spare"
    );
    // Staying there is no news.
    assert_eq!(send_chat(&h, Some("sess-1")).await, "from acct-2");
    assert_eq!(events(&h, ActivityEventKind::AccountSwitch).len(), 1);
}

#[tokio::test]
async fn paid_api_behind_subscriptions_is_a_spill_an_api_only_route_is_not() {
    let reply = json!({"id": "msg_p", "type": "message", "role": "assistant", "model": "x",
        "content": [{"type": "text", "text": "from api"}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 3, "output_tokens": 2}});
    let api = Router::new().route(
        "/v1/messages",
        post(move || {
            let reply = reply.clone();
            async move { json_resp(200, reply) }
        }),
    );
    let base = spawn(api).await;
    let toml = format!(
        r#"
        [[accounts]]
        id = "acct-1"
        provider = "claude_code"
        label = "Work"

        [[api_providers]]
        id = "paid"
        name = "Paid"
        dialect = "anthropic_messages"
        base_url = "{base}"

        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["paid"] }}

        [[models]]
        model = "api-only"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["paid"] }}
        "#
    );
    let h = Harness::with(
        &toml,
        HarnessOpts {
            backend: Some(Arc::new(ExhaustedBackend)),
            ..Default::default()
        },
    );
    h.add_key("paid", "sk-paid-test");
    let ask = |model: &str| {
        json!({"model": model, "max_tokens": 8,
            "messages": [{"role": "user", "content": "x"}]})
    };
    // The subscription fails over to the paid API.
    let (status, _, body) = h.post("/v1/messages", ask("claude-opus-5-5")).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let spills = events(&h, ActivityEventKind::PaidApiSpill);
    assert_eq!(spills.len(), 1, "{spills:?}");
    assert_eq!(
        spills[0].summary,
        "No subscription account could serve claude-opus-5-5, so paid API Paid took over"
    );
    assert_eq!(spills[0].target.as_deref(), Some("api:paid"));
    // The account is now paused: the plan goes straight to the paid API,
    // still a spill, but the same spell.
    let (status, _, _) = h.post("/v1/messages", ask("claude-opus-5-5")).await;
    assert_eq!(status, 200);
    assert_eq!(events(&h, ActivityEventKind::PaidApiSpill).len(), 1);
    assert_eq!(events(&h, ActivityEventKind::QuotaLock).len(), 1);
    // A route that only ever uses the paid API spills nothing.
    let (status, _, _) = h.post("/v1/messages", ask("api-only")).await;
    assert_eq!(status, 200);
    let spills = events(&h, ActivityEventKind::PaidApiSpill);
    assert_eq!(spills.len(), 1, "{spills:?}");
}

const TWO_ACCOUNTS: &str = r#"
    [[accounts]]
    id = "acct-1"
    provider = "claude_code"
    label = "Work"
    [[accounts]]
    id = "acct-2"
    provider = "codex"
"#;

fn lock<'a>(
    key: &'a str,
    account_id: &'a str,
    kind: LockKind,
    until: Option<chrono::DateTime<Utc>>,
) -> AccountLock<'a> {
    AccountLock {
        key,
        account_id,
        model: "m",
        kind,
        retry_after: None,
        until,
        reason: "test",
        sent_at: None,
        auth: false,
    }
}

#[tokio::test]
async fn hard_locks_are_reported_once_per_limit() {
    let t0 = Utc::now();
    let clock = ManualClock::new(t0);
    let h = Harness::with(
        TWO_ACCOUNTS,
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    let until = t0 + Duration::hours(1);
    h.state
        .lock_account(lock("acct:acct-1", "acct-1", LockKind::Hard, Some(until)));
    // The same limit again, or stretched by a reply already in flight.
    h.state
        .lock_account(lock("acct:acct-1", "acct-1", LockKind::Hard, Some(until)));
    h.state.lock_account(lock(
        "acct:acct-1",
        "acct-1",
        LockKind::Hard,
        Some(until + Duration::days(1)),
    ));
    let locks = events(&h, ActivityEventKind::QuotaLock);
    assert_eq!(locks.len(), 1, "{locks:?}");
    assert_eq!(locks[0].detail.as_ref().unwrap()["cause"], "limit");
    assert_eq!(locks[0].provider.as_deref(), Some("claude_code"));
    // Much later, a limit further out is news.
    clock.advance(Duration::minutes(10));
    h.state.lock_account(lock(
        "acct:acct-1",
        "acct-1",
        LockKind::Hard,
        Some(until + Duration::days(2)),
    ));
    assert_eq!(events(&h, ActivityEventKind::QuotaLock).len(), 2);

    // A sign-in refusal reads as one, and an unlabelled account by its id.
    h.state.lock_account(AccountLock {
        retry_after: Some(Duration::minutes(5)),
        auth: true,
        ..lock("acct:acct-2", "acct-2", LockKind::Hard, None)
    });
    let locks = events(&h, ActivityEventKind::QuotaLock);
    assert_eq!(locks.len(), 3);
    assert_eq!(
        locks[0].summary,
        "acct-2 was refused sign-in for m; paused for a few minutes"
    );
    assert_eq!(locks[0].detail.as_ref().unwrap()["cause"], "sign_in");
    assert_eq!(locks[0].provider.as_deref(), Some("codex"));
    // The lock itself is the router's, as before.
    let l = h.router.locks().get("acct:acct-2", clock_now(&h)).unwrap();
    assert_eq!(l.kind, LockKind::Hard);
}

fn clock_now(h: &Harness) -> chrono::DateTime<Utc> {
    h.router.now()
}

#[tokio::test]
async fn repeated_failures_are_reported_when_the_streak_escalates() {
    let t0 = Utc::now();
    let clock = ManualClock::new(t0);
    let h = Harness::with(
        TWO_ACCOUNTS,
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    let fail = |h: &Harness| {
        h.state.lock_account(AccountLock {
            sent_at: Some(h.router.now()),
            ..lock("acct:acct-1", "acct-1", LockKind::Transient, None)
        })
    };
    for i in 1..=pill_router_core::routing::TRANSIENT_ESCALATION_THRESHOLD {
        fail(&h);
        let n = events(&h, ActivityEventKind::QuotaLock).len();
        let want = usize::from(i >= pill_router_core::routing::TRANSIENT_ESCALATION_THRESHOLD);
        assert_eq!(n, want, "after failure {i}");
        clock.advance(Duration::seconds(1));
    }
    // Further failures in the same run are not news.
    fail(&h);
    let locks = events(&h, ActivityEventKind::QuotaLock);
    assert_eq!(locks.len(), 1, "{locks:?}");
    assert_eq!(
        locks[0].summary,
        "Work kept failing for m; paused for a few minutes"
    );
    assert_eq!(
        locks[0].detail.as_ref().unwrap()["cause"],
        "repeated_failures"
    );

    // A lock on the (account, model) pair stays on the pair and is never
    // reported, however often it fails.
    for _ in 0..5 {
        clock.advance(Duration::seconds(1));
        h.state.lock_account(AccountLock {
            sent_at: Some(h.router.now()),
            ..lock("acct:acct-2:m", "acct-2", LockKind::Transient, None)
        });
    }
    h.state
        .lock_account(lock("acct:acct-2:m", "acct-2", LockKind::Hard, None));
    let now = h.router.now();
    assert!(h.router.locks().get("acct:acct-2", now).is_none());
    assert!(h.router.locks().get("acct:acct-2:m", now).is_some());
    assert_eq!(events(&h, ActivityEventKind::QuotaLock).len(), 1);
}

#[test]
fn a_unified_rejection_reports_a_new_account_lock_once() {
    let t0 = Utc::now();
    let clock = ManualClock::new(t0);
    let router = pill_router_core::routing::ModelPoolRouter::new(Arc::new(clock.clone()));
    let acct = AccountConfig {
        id: "a".into(),
        provider: SubscriptionProvider::ClaudeCode,
        label: String::new(),
        enabled: true,
        http_oauth_enabled: true,
        plan_tier: String::new(),
        priority: 0,
        weight: 1,
    };
    let reset = t0 + Duration::hours(3);
    let mut hm = axum::http::HeaderMap::new();
    for (k, v) in [
        ("anthropic-ratelimit-unified-status", "rejected".to_string()),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "five_hour".into(),
        ),
        (
            "anthropic-ratelimit-unified-reset",
            reset.timestamp().to_string(),
        ),
        ("anthropic-ratelimit-unified-5h-utilization", "1.0".into()),
    ] {
        hm.insert(k, v.parse().unwrap());
    }
    let rl = parse_unified_headers(&hm);
    let applier = RateLimitApplier::new();
    let out = applier.apply_detailed_for_model(&router, &acct, &rl, t0, Some("claude-opus-5-5"));
    assert_eq!(out.scoped_rejection, None);
    let until = router.locks().get("acct:a", t0).unwrap().until;
    assert_eq!(out.newly_hard_locked, Some(Some(until)));
    // The same rejection again (another reply in flight): not news.
    let out = applier.apply_detailed_for_model(&router, &acct, &rl, t0, Some("claude-opus-5-5"));
    assert_eq!(out.newly_hard_locked, None);
    // Headers that do not reject lock nothing.
    let mut ok = hm.clone();
    ok.insert(
        "anthropic-ratelimit-unified-status",
        "allowed".parse().unwrap(),
    );
    let out =
        applier.apply_detailed_for_model(&router, &acct, &parse_unified_headers(&ok), t0, None);
    assert_eq!(out.newly_hard_locked, None);
}
