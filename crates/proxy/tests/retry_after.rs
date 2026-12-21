//! The router's own 503s (`no_capacity`, `all_targets_failed`) say when to
//! retry: `Retry-After` (whole seconds) and `retry-after-ms`, taken from when
//! the earliest target it passed over can serve again (its lock, quota reset
//! or open breaker), on the router's clock. A target that can never serve is
//! ignored; one that may serve now (or at an unknown time) removes both
//! headers, as does a wait over five minutes; when every target waits that
//! long, the 503 says `x-should-retry: false` and names the time instead (a
//! dry pool). Statuses stay as they were, and so do error types, except a
//! dry pool's to an Anthropic client (`api_error`). An account at the
//! router's own session limit (busy) counts from a short floor; when every
//! account tried was busy, the 503 is the router's own `session_limit`.
//! An every-target-failed 503 that ends with the last error shows it with
//! the target's names and ids cut out (13; the out-of-credit 503 is not
//! covered here).

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use chrono::{DateTime, Datelike, Duration, Months, SubsecRound, Utc};
use common::*;
use futures::StreamExt;
use parking_lot::Mutex;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{AffinityDecision, LockKind, SessionKey, SessionKeySource};
use pill_router_core::usage::{ErrorEvent, ErrorProvenance, UsageRecord};
use pill_router_core::{
    AccountConfig, CoreError, CoreResult, CredentialRefresher, ManualClock, OAuthCredential,
    SubscriptionProvider,
};
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, CreditWarningKind, ErrorKind, ExecContext, ExecError,
    StreamEvent, SubscriptionBackend,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const MODEL: &str = "claude-opus-5-5";
const ALIAS: &str = "public-chat-alias";
/// The model name inside the harness's own busy text: the client never sees
/// it (the 503 names only the model the client asked for).
const HARNESS_TEXT_MODEL: &str = "harness-side-model-name";
/// The ledger text of an all-busy 503 over `n` targets tried.
fn session_limit_text(n: usize) -> String {
    format!("every target tried ({n}) is at its concurrent session limit")
}

/// What the scripted harness answers for an account.
#[derive(Clone)]
enum Reply {
    /// A rate limit, with the harness's own retry time if any.
    RateLimited(Option<DateTime<Utc>>),
    /// Busy: at its concurrent session limit, which leaves no lock.
    Busy,
    /// Busy, after the router's clock moved on by this much while it ran.
    BusyAfter(Duration),
    /// An empty completion: a failure that leaves no lock.
    Empty,
    /// Signed out: an auth error before any output.
    SignedOut,
    /// Out of quota until the given reset.
    QuotaExhausted(Option<DateTime<Utc>>),
    Text,
}

#[derive(Default)]
struct Scripted {
    replies: Mutex<HashMap<String, Reply>>,
    calls: Mutex<HashMap<String, usize>>,
    /// The router's manual clock, for [`Reply::BusyAfter`].
    clock: Mutex<Option<ManualClock>>,
}

impl Scripted {
    fn set(&self, account: &str, reply: Reply) {
        self.replies.lock().insert(account.to_string(), reply);
    }

    fn calls(&self, account: &str) -> usize {
        self.calls.lock().get(account).copied().unwrap_or(0)
    }
}

#[async_trait]
impl SubscriptionBackend for Scripted {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        *self.calls.lock().entry(account.id.clone()).or_default() += 1;
        let reply = self
            .replies
            .lock()
            .get(&account.id)
            .cloned()
            .unwrap_or(Reply::Text);
        let busy = || {
            Err(ExecError::Busy(format!(
                "every account for `{HARNESS_TEXT_MODEL}` is at its concurrent session limit"
            )))
        };
        match reply {
            Reply::RateLimited(retry_at) => Err(ExecError::RateLimited { retry_at }),
            Reply::Busy => busy(),
            Reply::BusyAfter(d) => {
                let clock = self.clock.lock().clone();
                clock.expect("BusyAfter needs the clock").advance(d);
                busy()
            }
            Reply::Empty => Ok(futures::stream::iter(vec![
                Ok(StreamEvent::MessageStart {
                    id: None,
                    model: None,
                }),
                Ok(StreamEvent::Stop {
                    reason: "end_turn".into(),
                }),
            ])
            .boxed()),
            Reply::QuotaExhausted(reset_at) => Err(ExecError::QuotaExhausted { reset_at }),
            Reply::SignedOut => Ok(futures::stream::iter(vec![
                Ok(StreamEvent::MessageStart {
                    id: None,
                    model: None,
                }),
                Ok(StreamEvent::Error {
                    kind: ErrorKind::Auth,
                    message: "signed out".into(),
                }),
            ])
            .boxed()),
            Reply::Text => Ok(futures::stream::iter(vec![
                Ok(StreamEvent::MessageStart {
                    id: None,
                    model: None,
                }),
                Ok(StreamEvent::TextDelta { text: "ok".into() }),
                Ok(StreamEvent::Stop {
                    reason: "end_turn".into(),
                }),
            ])
            .boxed()),
        }
    }
}

struct Env {
    h: Harness,
    clock: ManualClock,
    backend: Arc<Scripted>,
}

/// Claude Code accounts `ids` (with extra TOML lines per account) in one
/// strict-priority subscription tier of [`MODEL`] (aliased [`ALIAS`]), on a
/// manual clock.
fn env(accounts: &[(&str, &str)]) -> Env {
    let mut toml = String::new();
    for (id, extra) in accounts {
        toml.push_str(&format!(
            "[[accounts]]\nid = \"{id}\"\nprovider = \"claude_code\"\n{extra}\n"
        ));
    }
    toml.push_str(&format!(
        r#"
        [[models]]
        model = "{MODEL}"
        aliases = ["{ALIAS}"]
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        "#
    ));
    let clock = ManualClock::new(Utc::now());
    let backend = Arc::new(Scripted::default());
    *backend.clock.lock() = Some(clock.clone());
    let h = Harness::with(
        &toml,
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            backend: Some(backend.clone()),
        },
    );
    Env { h, clock, backend }
}

/// Every data-plane chat endpoint with a minimal body for `model`.
fn chat_requests(model: &str) -> Vec<(&'static str, Value)> {
    vec![
        (
            "/v1/chat/completions",
            json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}),
        ),
        ("/v1/responses", json!({"model": model, "input": "hi"})),
        (
            "/v1/responses/compact",
            json!({"model": model, "input": [{"role": "user", "content": "hi"}]}),
        ),
        (
            "/v1/messages",
            json!({"model": model, "max_tokens": 16,
                   "messages": [{"role": "user", "content": "hi"}]}),
        ),
    ]
}

async fn ask(h: &Harness) -> (StatusCode, HeaderMap, String) {
    let (path, body) = chat_requests(MODEL).remove(0);
    let (st, hd, b) = h.post(path, body).await;
    (st, hd, String::from_utf8_lossy(&b).to_string())
}

/// The `(Retry-After, retry-after-ms)` pair, both plain integers sent once
/// each, or `None` when neither is sent (never just one).
fn hint(h: &HeaderMap) -> Option<(u64, u64)> {
    let one = |name: &str| {
        let all: Vec<_> = h.get_all(name).iter().collect();
        assert!(all.len() <= 1, "{name} sent {} times", all.len());
        all.first().map(|v| {
            let v = v.to_str().unwrap();
            assert!(
                !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()),
                "{name}: not a plain integer: {v:?}"
            );
            v.parse::<u64>().unwrap()
        })
    };
    match (one(header::RETRY_AFTER.as_str()), one("retry-after-ms")) {
        (Some(s), Some(ms)) => Some((s, ms)),
        (None, None) => None,
        other => panic!("Retry-After and retry-after-ms must come together: {other:?}"),
    }
}

/// The `x-pill-router-error` header, if sent (once at most): every 503 the
/// router composes itself names why, so a client or gateway can tell the
/// router answered for this model.
fn router_error(h: &HeaderMap) -> Option<String> {
    let all: Vec<_> = h.get_all("x-pill-router-error").iter().collect();
    assert!(
        all.len() <= 1,
        "x-pill-router-error sent {} times",
        all.len()
    );
    all.first().map(|v| v.to_str().unwrap().to_string())
}

fn assert_no_capacity(st: StatusCode, body: &str) {
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("no capacity for"), "{body}");
    assert!(body.contains("overloaded_error"), "{body}");
}

fn assert_all_failed(st: StatusCode, body: &str) {
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("every target failed"), "{body}");
    assert!(body.contains("overloaded_error"), "{body}");
}

/// Exhaust `id`'s five-hour window, resetting at `reset` (unknown if `None`).
fn exhaust(h: &Harness, id: &str, reset: Option<DateTime<Utc>>) {
    let now = h.router.now();
    let mut q = AccountQuota::new(id, SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        100.0,
        reset,
    ));
    h.router.quotas().upsert(q);
}

fn secs(n: i64) -> Duration {
    Duration::seconds(n)
}

/// 1. A 429 with no hint locks the only account for the default 5s: the
///    failing request and the plan-time `no_capacity` after it say so, and
///    the time counts down on the router's clock.
#[tokio::test]
async fn a_transient_lock_on_the_only_target_names_its_remaining_time() {
    let e = env(&[("a", "")]);
    e.backend.set("a", Reply::RateLimited(None));
    let (st, hd, body) = ask(&e.h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((5, 5000)));
    assert_eq!(router_error(&hd).as_deref(), Some("all_targets_failed"));
    assert_eq!(should_retry(&hd), None);

    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((5, 5000)));
    assert_eq!(router_error(&hd).as_deref(), Some("no_capacity"));
    assert_eq!(should_retry(&hd), None);
    assert_eq!(e.backend.calls("a"), 1, "the lock kept it from upstream");

    e.clock.advance(secs(3));
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((2, 2000)));

    // Past the lock the account serves again, with no hint on success.
    e.clock.advance(secs(2));
    e.backend.set("a", Reply::Text);
    let (st, hd, body) = ask(&e.h).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(hint(&hd), None);
}

/// 2. The upstream's own `Retry-After` reaches the client through the lock
///    it set, as one value, never passed through separately.
#[tokio::test]
async fn the_upstream_retry_after_reaches_the_client_through_the_lock() {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    let mut r = json_resp(
                        429,
                        json!({"type": "error", "error": {
                            "type": "rate_limit_error",
                            "message": "slow down"
                        }}),
                    );
                    r.headers_mut()
                        .insert(header::RETRY_AFTER, "12".parse().unwrap());
                    r
                }
            }
        }),
    );
    let url = spawn(app).await;
    let clock = ManualClock::new(Utc::now());
    let h = Harness::with(
        &format!(
            r#"
            [[api_providers]]
            id = "p"
            dialect = "anthropic_messages"
            base_url = "{url}"

            [[models]]
            model = "{MODEL}"
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["p"] }}
            "#
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    h.add_key("p", "sk-test-retry-after-000001");
    let (st, hd, body) = ask(&h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((12, 12000)));

    let (st, hd, body) = ask(&h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((12, 12000)));
    assert_eq!(rec.count(), 1);

    clock.advance(Duration::milliseconds(1500));
    let (st, hd, body) = ask(&h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((11, 10500)));
}

/// 3. Every target fails for now in one request: the earliest lock wins.
#[tokio::test]
async fn all_targets_failed_names_the_earliest_lock() {
    let e = env(&[("a", ""), ("b", "")]);
    let now = e.h.router.now();
    e.backend.set("a", Reply::RateLimited(Some(now + secs(8))));
    e.backend.set("b", Reply::RateLimited(Some(now + secs(3))));
    let (st, hd, body) = ask(&e.h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((3, 3000)));
    assert_eq!((e.backend.calls("a"), e.backend.calls("b")), (1, 1));

    // Planned again: both skipped as locked, the earliest still wins.
    e.clock.advance(secs(1));
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((2, 2000)));
}

/// 4. A target that failed without a lock may serve at any moment: no hint.
#[tokio::test]
async fn a_target_that_may_serve_now_removes_the_header() {
    let e = env(&[("a", ""), ("b", "")]);
    e.backend.set("a", Reply::RateLimited(None));
    e.backend.set("b", Reply::Empty);
    let (st, hd, body) = ask(&e.h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), None);
    // Unknown time: still the router's own answer, still retryable.
    assert_eq!(router_error(&hd).as_deref(), Some("all_targets_failed"));
    assert_eq!(should_retry(&hd), None);
    // Again: `a` is skipped as locked, `b` is tried and runs empty again.
    // Every target tried ran empty: the non-retryable 502, still no hint.
    let (st, hd, body) = ask(&e.h).await;
    assert_empty_completion(st, &hd, &body);
    assert_eq!((e.backend.calls("a"), e.backend.calls("b")), (1, 2));
}

/// Every target tried ran empty: the non-retryable `502`, with no
/// `Retry-After` whatever the targets passed over are waiting on.
fn assert_empty_completion(st: StatusCode, hd: &HeaderMap, body: &str) {
    assert_eq!(st, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(router_error(hd), None, "a 502 names no 503 reason: {body}");
    assert!(body.contains("empty completion"), "{body}");
    assert!(body.contains("api_error"), "{body}");
    assert_eq!(hd["x-should-retry"], "false", "{body}");
    assert_eq!(hint(hd), None, "{body}");
}

/// Every error row recorded so far, oldest first.
fn errors(h: &Harness) -> Vec<ErrorEvent> {
    let mut rows = h.db.recent_errors(100).unwrap();
    rows.reverse();
    rows
}

fn assert_session_limit(st: StatusCode, body: &str) {
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("overloaded_error"), "{body}");
    assert!(
        body.contains("concurrent session limit") && body.contains(MODEL),
        "{body}"
    );
    assert!(!body.contains("every target failed"), "{body}");
}

/// 4c. Every account is busy (the router's own per-account session cap):
///     the 503 is the router's own `session_limit`, never an upstream
///     `all_targets_failed`, and it says to retry after the short busy floor
///     on every chat dialect. Busy locks nothing, so each request tries every
///     account again.
#[tokio::test]
async fn every_account_busy_is_a_local_session_limit_with_a_short_hint() {
    let e = env(&[("work-1", ""), ("work-2", "")]);
    e.backend.set("work-1", Reply::Busy);
    e.backend.set("work-2", Reply::Busy);
    let floor = pill_router_proxy::engine::BUSY_RETRY_FLOOR_SECS as u64;
    assert!((1..=5).contains(&floor));
    let paths = ["/v1/messages", "/v1/chat/completions", "/v1/responses"];
    for (i, path) in paths.into_iter().enumerate() {
        let (_, body) = chat_requests(MODEL)
            .into_iter()
            .find(|(p, _)| *p == path)
            .unwrap();
        let (st, hd, b) = e.h.post(path, body).await;
        let body = String::from_utf8_lossy(&b).to_string();
        assert_session_limit(st, &body);
        assert_eq!(
            router_error(&hd).as_deref(),
            Some("session_limit"),
            "{path}: {body}"
        );
        assert_eq!(should_retry(&hd), None, "{path}");
        assert!(!body.contains("work-"), "{path}: names no account: {body}");
        assert!(
            !body.contains(HARNESS_TEXT_MODEL),
            "{path}: never the harness's own text: {body}"
        );
        assert_eq!(hint(&hd), Some((floor, floor * 1000)), "{path}: {body}");
        let n = i + 1;
        assert_eq!(
            (e.backend.calls("work-1"), e.backend.calls("work-2")),
            (n, n),
            "{path}: no lock kept either from upstream"
        );
    }
    let now = e.h.router.now();
    for key in ["acct:work-1", "acct:work-2"] {
        assert!(e.h.router.locks().get(key, now).is_none(), "{key} locked");
    }
    let rows = errors(&e.h);
    assert_eq!(rows.len(), paths.len(), "{rows:?}");
    for r in &rows {
        assert_eq!(r.provenance, ErrorProvenance::Local, "{r:?}");
        assert_eq!(r.kind, "session_limit", "{r:?}");
        assert_eq!(r.status, Some(503), "{r:?}");
        assert_eq!(r.target, None, "{r:?}");
        assert_eq!(r.model.as_deref(), Some(MODEL), "{r:?}");
        // The count only: each target's own error is the same busy text.
        assert_eq!(r.message, session_limit_text(2), "{r:?}");
    }

    // Asked by an alias, the text names the alias, never the canonical
    // model (nor the harness's own text).
    let (path, body) = chat_requests(ALIAS).remove(0);
    let (st, hd, b) = e.h.post(path, body).await;
    let body = String::from_utf8_lossy(&b).to_string();
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body.contains(&format!(
            "every target for `{ALIAS}` is at its concurrent session limit"
        )),
        "{body}"
    );
    assert!(!body.contains(MODEL), "{body}");
    assert!(!body.contains(HARNESS_TEXT_MODEL), "{body}");
    assert_eq!(hint(&hd), Some((floor, floor * 1000)));
    let rows = errors(&e.h);
    let last = rows.last().unwrap();
    assert_eq!(last.kind, "session_limit", "{rows:?}");
    // The ledger keeps the canonical model.
    assert_eq!(last.model.as_deref(), Some(MODEL), "{rows:?}");

    // Compaction never reaches a harness: each account declines it before
    // any busy answer, so the pool is no busy one here. Every target tried
    // declined it before any upstream call: the router's own
    // `compaction_unsupported` in the ledger, while the client still gets
    // the usual every-target-failed 503. A decline is never a retry time
    // (no clock brings compaction to an account), and no other target has
    // one: no hint.
    let calls = (e.backend.calls("work-1"), e.backend.calls("work-2"));
    let (path, body) = chat_requests(MODEL)
        .into_iter()
        .find(|(p, _)| *p == "/v1/responses/compact")
        .unwrap();
    let (st, hd, b) = e.h.post(path, body).await;
    let body = String::from_utf8_lossy(&b).to_string();
    assert_all_failed(st, &body);
    assert!(
        body.contains(
            "every target failed; last error: compaction is not supported through the \
             harness backend"
        ),
        "{body}"
    );
    assert_eq!(hint(&hd), None, "{body}");
    assert_eq!(
        (e.backend.calls("work-1"), e.backend.calls("work-2")),
        calls,
        "no harness call"
    );
    let rows = errors(&e.h);
    let last = rows.last().unwrap();
    assert_eq!(last.provenance, ErrorProvenance::Local, "{rows:?}");
    assert_eq!(last.kind, "compaction_unsupported", "{rows:?}");
    assert_eq!(last.status, Some(503), "{rows:?}");
    assert_eq!(last.target, None, "{rows:?}");
    assert_eq!(
        last.message, "every target tried (2) declined compaction before any upstream call",
        "{rows:?}"
    );
}

/// A base URL nothing listens on: for an API provider never reached.
const UNREACHABLE: &str = "http://127.0.0.1:9";

/// Account `a` (the scripted harness) in a strict-priority subscription tier
/// of [`MODEL`], then API provider `p` (`dialect`, at `url`, keyed;
/// `api_extra` TOML lines in its table) in a second tier, on a manual clock
/// at noon UTC (so the UTC day never rolls over mid-test).
fn account_then_api_env(dialect: &str, url: &str, api_extra: &str) -> Env {
    let noon = Utc::now().date_naive().and_hms_opt(12, 0, 0).unwrap();
    let clock = ManualClock::new(noon.and_utc());
    let backend = Arc::new(Scripted::default());
    *backend.clock.lock() = Some(clock.clone());
    let h = Harness::with(
        &format!(
            r#"
            [[accounts]]
            id = "a"
            provider = "claude_code"

            [[api_providers]]
            id = "p"
            dialect = "{dialect}"
            base_url = "{url}"
            {api_extra}

            [[models]]
            model = "{MODEL}"
            [[models.tiers]]
            strategy = "strict_priority"
            target = {{ kind = "subscription_pool", provider = "claude_code" }}
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["p"] }}
            "#
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            backend: Some(backend.clone()),
        },
    );
    h.add_key("p", "sk-test-retry-after-000021");
    Env { h, clock, backend }
}

async fn compact(h: &Harness) -> (StatusCode, HeaderMap, String) {
    let (path, body) = chat_requests(MODEL)
        .into_iter()
        .find(|(p, _)| *p == "/v1/responses/compact")
        .unwrap();
    let (st, hd, b) = h.post(path, body).await;
    (st, hd, String::from_utf8_lossy(&b).to_string())
}

/// 4c'. A compaction an account declines beside an OpenAI Responses API
///      provider that really fails it upstream (a 500) is an upstream
///      failure: `all_targets_failed`, never `compaction_unsupported`. An
///      API provider with no compaction URL declines it too, before any
///      upstream call: with the account, that is the router's own
///      `compaction_unsupported` over both.
#[tokio::test]
async fn a_compaction_decline_beside_an_upstream_failure_stays_all_targets_failed() {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/responses/compact",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    json_resp(
                        500,
                        json!({"error": {"type": "server_error", "message": "boom"}}),
                    )
                }
            }
        }),
    );
    let url = spawn(app).await;
    let e = account_then_api_env("openai_responses", &url, "");
    let (st, hd, body) = compact(&e.h).await;
    assert_all_failed(st, &body);
    // The header names what the ledger row does.
    assert_eq!(
        router_error(&hd).as_deref(),
        Some("all_targets_failed"),
        "{body}"
    );
    assert_eq!(rec.count(), 1, "the provider was tried upstream");
    assert_eq!(e.backend.calls("a"), 0, "no harness call");
    let rows = errors(&e.h);
    let last = rows.last().expect("a row");
    assert_eq!(last.provenance, ErrorProvenance::Upstream, "{rows:?}");
    assert_eq!(last.kind, "all_targets_failed", "{rows:?}");
    assert!(
        !rows.iter().any(|r| r.kind == "compaction_unsupported"),
        "{rows:?}"
    );

    // An Anthropic Messages provider has no compaction URL: it declines too.
    // The client text of this all-declined 503 ends with that decline, the
    // provider's id quoted in it cut out (one letter long as it is).
    let e = account_then_api_env("anthropic_messages", UNREACHABLE, "");
    let (st, hd, body) = compact(&e.h).await;
    assert_all_failed(st, &body);
    assert_eq!(
        error_message(&body),
        "every target failed; last error: provider `[redacted]` does not support this endpoint"
    );
    assert!(!body.contains("`p`"), "{body}");
    assert_eq!(hint(&hd), None, "{body}");
    assert_eq!(
        router_error(&hd).as_deref(),
        Some("compaction_unsupported"),
        "{body}"
    );
    assert_eq!(should_retry(&hd), None, "{body}");
    assert_eq!(e.backend.calls("a"), 0, "no harness call");
    let rows = errors(&e.h);
    let last = rows.last().expect("a row");
    assert_eq!(last.provenance, ErrorProvenance::Local, "{rows:?}");
    assert_eq!(last.kind, "compaction_unsupported", "{rows:?}");
    assert_eq!(last.target, None, "{rows:?}");
    assert_eq!(
        last.message, "every target tried (2) declined compaction before any upstream call",
        "{rows:?}"
    );
}

/// 4d. Busy beside a real upstream failure stays `all_targets_failed`; the
///     busy floor only joins the earliest-unlock time, under the usual rules.
#[tokio::test]
async fn busy_beside_an_upstream_failure_stays_all_targets_failed() {
    let only_all_failed = |h: &Harness| {
        let rows = errors(h);
        let last = rows.last().expect("a row");
        assert_eq!(last.provenance, ErrorProvenance::Upstream, "{rows:?}");
        assert_eq!(last.kind, "all_targets_failed", "{rows:?}");
        assert!(!rows.iter().any(|r| r.kind == "session_limit"), "{rows:?}");
    };

    // A quota exhaustion resetting in 40s: the busy floor is earlier.
    let e = env(&[("a", ""), ("b", "")]);
    let now = e.h.router.now();
    e.backend.set("a", Reply::Busy);
    e.backend
        .set("b", Reply::QuotaExhausted(Some(now + secs(40))));
    let (st, hd, body) = ask(&e.h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((2, 2000)));
    only_all_failed(&e.h);
    assert!(
        e.h.router.locks().get("acct:a", now).is_none(),
        "busy locks nothing"
    );

    // Busy tried after a rate limit (default 5s lock): still the floor.
    let e = env(&[("a", ""), ("b", "")]);
    e.backend.set("a", Reply::RateLimited(None));
    e.backend.set("b", Reply::Busy);
    let (st, hd, body) = ask(&e.h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((2, 2000)));
    only_all_failed(&e.h);

    // An empty completion may serve now (unknown): no header at all.
    let e = env(&[("a", ""), ("b", "")]);
    e.backend.set("a", Reply::Busy);
    e.backend.set("b", Reply::Empty);
    let (st, hd, body) = ask(&e.h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), None);
    only_all_failed(&e.h);
}

/// 4e. A busy account then one that serves: no error row at all.
#[tokio::test]
async fn busy_then_a_served_request_records_no_error() {
    let e = env(&[("a", ""), ("b", "")]);
    e.backend.set("a", Reply::Busy);
    let (st, hd, body) = ask(&e.h).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(hint(&hd), None);
    assert_eq!((e.backend.calls("a"), e.backend.calls("b")), (1, 1));
    assert!(errors(&e.h).is_empty(), "{:?}", errors(&e.h));
}

/// 4f. An account the plan passed over (locked 7s) was not reached by this
///     request: the busy rest is still the router's own `session_limit`, and
///     the earliest of the busy floor and that lock is the hint.
#[tokio::test]
async fn busy_beside_a_plan_skipped_account_is_still_a_session_limit() {
    let e = env(&[("a", ""), ("b", "")]);
    e.h.router
        .observe_rejection("acct:a", LockKind::Transient, Some(secs(7)), None, "429");
    e.backend.set("b", Reply::Busy);
    let (st, hd, body) = ask(&e.h).await;
    assert_session_limit(st, &body);
    assert_eq!(hint(&hd), Some((2, 2000)));
    assert_eq!((e.backend.calls("a"), e.backend.calls("b")), (0, 1));
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].provenance, ErrorProvenance::Local);
    assert_eq!(rows[0].kind, "session_limit");
}

/// 4g. An account the plan passed over as exhausted with no known reset may
///     serve at an unknown time, which drops the hint from any other 503.
///     An all-busy 503 still sends the busy floor: a client told nothing
///     would retry the busy pool at once.
#[tokio::test]
async fn busy_beside_an_unknown_quota_reset_still_sends_the_busy_floor() {
    let e = env(&[("a", ""), ("b", "")]);
    exhaust(&e.h, "a", None);
    e.backend.set("b", Reply::Busy);
    let (st, hd, body) = ask(&e.h).await;
    assert_session_limit(st, &body);
    assert_eq!(hint(&hd), Some((2, 2000)));
    assert_eq!((e.backend.calls("a"), e.backend.calls("b")), (0, 1));
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].provenance, ErrorProvenance::Local, "{rows:?}");
    assert_eq!(rows[0].kind, "session_limit", "{rows:?}");
    assert_eq!(rows[0].message, session_limit_text(1), "{rows:?}");
}

/// 4g'. A passed-over lock that runs out while the busy account is tried
///      leaves the earliest time in the past by the 503: an all-busy 503
///      still sends the busy floor, never no hint.
#[tokio::test]
async fn busy_beside_a_lock_that_ran_out_mid_request_still_sends_the_busy_floor() {
    let e = env(&[("a", ""), ("b", "")]);
    e.h.router
        .observe_rejection("acct:a", LockKind::Transient, Some(secs(7)), None, "429");
    e.backend.set("b", Reply::BusyAfter(secs(10)));
    let (st, hd, body) = ask(&e.h).await;
    assert_session_limit(st, &body);
    assert_eq!(hint(&hd), Some((2, 2000)), "{body}");
    assert_eq!((e.backend.calls("a"), e.backend.calls("b")), (0, 1));
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].provenance, ErrorProvenance::Local, "{rows:?}");
    assert_eq!(rows[0].kind, "session_limit", "{rows:?}");
}

/// 4h. A target skipped inside the failover loop was never tried: busy `a`
///     beside API `p`, which the pool refuses (recorded spend already
///     reached its $5 daily cap), is still the router's own `session_limit`.
///     The cap rolls over hours later, so the busy floor is the hint.
#[tokio::test]
async fn busy_beside_an_api_refused_by_its_reached_cap_is_a_session_limit() {
    let e = account_then_api_env("anthropic_messages", UNREACHABLE, "daily_cap_usd = 5.0");
    e.backend.set("a", Reply::Busy);
    e.h.state
        .ledger
        .record(&UsageRecord {
            ts: e.h.router.now(),
            model: MODEL.into(),
            target: "api:p".into(),
            requests: 1,
            actual_api_usd: 6.0,
            ..Default::default()
        })
        .unwrap();
    assert!(e.h.state.pool.spend_today("p") >= 5.0);
    let (st, hd, body) = ask(&e.h).await;
    assert_session_limit(st, &body);
    assert!(!body.contains("provider `p`"), "{body}");
    assert_eq!(hint(&hd), Some((2, 2000)));
    assert_eq!(e.backend.calls("a"), 1);
    let rows = errors(&e.h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].provenance, ErrorProvenance::Local, "{rows:?}");
    assert_eq!(rows[0].kind, "session_limit", "{rows:?}");
    assert_eq!(rows[0].message, session_limit_text(1), "{rows:?}");
}

/// 4i. An API provider an out-of-credit breaker keeps from the request was
///     never tried either, but running out of credit is the upstream's
///     doing: busy `a` beside it is the credit 503 and an upstream
///     `all_targets_failed` row, never `session_limit`.
#[tokio::test]
async fn busy_beside_an_out_of_credit_api_is_the_credit_503() {
    let e = account_then_api_env("anthropic_messages", UNREACHABLE, "");
    e.backend.set("a", Reply::Busy);
    let cfg = e.h.state.config.current();
    let p = cfg.api_provider("p").unwrap();
    e.h.state.pool.record_credit_warning(
        "p",
        CreditWarningKind::Exhausted,
        MODEL,
        "insufficient credit",
        Some(402),
    );
    e.h.state.pool.trip_credit_breaker(p, MODEL, None);
    let (st, hd, body) = ask(&e.h).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("out of credit"), "{body}");
    assert!(!body.contains("concurrent session limit"), "{body}");
    assert_eq!(hd["x-pill-router-upstream-status"], "402");
    assert_eq!(e.backend.calls("a"), 1);
    let rows = errors(&e.h);
    let last = rows.last().expect("a row");
    assert_eq!(last.provenance, ErrorProvenance::Upstream, "{rows:?}");
    assert_eq!(last.kind, "all_targets_failed", "{rows:?}");
    assert!(!rows.iter().any(|r| r.kind == "session_limit"), "{rows:?}");
}

/// 4i'. The same out-of-credit guard holds for a compaction every tried
///      target declined: `a` declines it before any upstream call and the
///      OpenAI Responses provider `p` (which could compact) is kept from the
///      request by its out-of-credit breaker. That is the upstream's doing:
///      the credit 503 and an upstream `all_targets_failed` row, never the
///      router's own `compaction_unsupported`.
#[tokio::test]
async fn a_compaction_decline_beside_an_out_of_credit_api_is_the_credit_503() {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/responses/compact",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    json_resp(500, json!({"error": {"type": "server_error"}}))
                }
            }
        }),
    );
    let url = spawn(app).await;
    let e = account_then_api_env("openai_responses", &url, "");
    let cfg = e.h.state.config.current();
    let p = cfg.api_provider("p").unwrap();
    e.h.state.pool.record_credit_warning(
        "p",
        CreditWarningKind::Exhausted,
        MODEL,
        "insufficient credit",
        Some(402),
    );
    e.h.state.pool.trip_credit_breaker(p, MODEL, None);
    let (st, hd, body) = compact(&e.h).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("out of credit"), "{body}");
    assert_eq!(hd["x-pill-router-upstream-status"], "402");
    assert_eq!(rec.count(), 0, "the breaker kept `p` from the request");
    assert_eq!(e.backend.calls("a"), 0, "no harness call");
    let rows = errors(&e.h);
    let last = rows.last().expect("a row");
    assert_eq!(last.provenance, ErrorProvenance::Upstream, "{rows:?}");
    assert_eq!(last.kind, "all_targets_failed", "{rows:?}");
    assert!(
        !rows.iter().any(|r| r.kind == "compaction_unsupported"),
        "{rows:?}"
    );
}

/// 4j. A Claude Code HTTP OAuth account whose terse 429 falls back to its
///     harness, which answers busy: the 429 keeps its own
///     `oauth_terse_429_fallback` row and locks nothing, and the account
///     counts as busy, so the request is the router's own `session_limit`.
#[tokio::test]
async fn a_terse_oauth_429_whose_harness_is_busy_counts_as_busy() {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    json_resp(
                        429,
                        json!({"type": "error",
                               "error": {"type": "rate_limit_error", "message": "Error"}}),
                    )
                }
            }
        }),
    );
    let url = spawn(app).await;
    let clock = ManualClock::new(Utc::now());
    let backend = Arc::new(Scripted::default());
    let h = Harness::with(
        &format!(
            r#"
            [pollers]
            anthropic_base_url = "{url}"
            [[accounts]]
            id = "a"
            provider = "claude_code"
            http_oauth_enabled = true

            [[models]]
            model = "{MODEL}"
            [[models.tiers]]
            target = {{ kind = "subscription_pool", provider = "claude_code" }}
            "#
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock)),
            backend: Some(backend.clone()),
        },
    );
    h.db.upsert_account("a", SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-retry-after-terse-busy-0001".into(),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "a", &cred.to_secret(), None)
        .unwrap();
    backend.set("a", Reply::Busy);

    let (st, hd, body) = ask(&h).await;
    assert_session_limit(st, &body);
    assert_eq!(hint(&hd), Some((2, 2000)));
    assert_eq!((rec.count(), backend.calls("a")), (1, 1));
    assert!(
        h.router.locks().get("acct:a", h.router.now()).is_none(),
        "neither the terse 429 nor busy locks"
    );
    let rows = errors(&h);
    let kinds: Vec<_> = rows.iter().map(|r| r.kind.as_str()).collect();
    assert_eq!(
        kinds,
        ["oauth_terse_429_fallback", "session_limit"],
        "{rows:?}"
    );
    assert_eq!(rows[0].provenance, ErrorProvenance::Upstream, "{rows:?}");
    assert_eq!(rows[1].provenance, ErrorProvenance::Local, "{rows:?}");
    assert_eq!(rows[1].message, session_limit_text(1), "{rows:?}");
}

/// 4j'. A Claude Code HTTP OAuth account declines compaction on its own
///      account type (Anthropic Messages, never OpenAI Responses) before any
///      upstream call: no HTTP request, no harness call, and a request whose
///      only target declined it is the router's own `compaction_unsupported`
///      (local, no target, 503) while the client gets the usual
///      every-target-failed 503 with no hint.
#[tokio::test]
async fn an_http_oauth_account_declining_compaction_is_compaction_unsupported() {
    let rec = Recorder::default();
    let app = Router::new().fallback({
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                json_resp(500, json!({"type": "error"}))
            }
        }
    });
    let url = spawn(app).await;
    let clock = ManualClock::new(Utc::now());
    let backend = Arc::new(Scripted::default());
    let h = Harness::with(
        &format!(
            r#"
            [pollers]
            anthropic_base_url = "{url}"
            [[accounts]]
            id = "a"
            provider = "claude_code"
            http_oauth_enabled = true

            [[models]]
            model = "{MODEL}"
            [[models.tiers]]
            target = {{ kind = "subscription_pool", provider = "claude_code" }}
            "#
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock)),
            backend: Some(backend.clone()),
        },
    );
    h.db.upsert_account("a", SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-retry-after-compact-decline-0001".into(),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "a", &cred.to_secret(), None)
        .unwrap();

    let (st, hd, body) = compact(&h).await;
    assert_all_failed(st, &body);
    assert!(
        body.contains(
            "every target failed; last error: compaction is not supported on this account type"
        ),
        "{body}"
    );
    assert_eq!(hint(&hd), None, "{body}");
    assert_eq!(
        router_error(&hd).as_deref(),
        Some("compaction_unsupported"),
        "{body}"
    );
    assert_eq!(
        (rec.count(), backend.calls("a")),
        (0, 0),
        "no upstream call"
    );
    assert!(
        h.router.locks().get("acct:a", h.router.now()).is_none(),
        "a decline locks nothing"
    );
    let rows = errors(&h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].provenance, ErrorProvenance::Local, "{rows:?}");
    assert_eq!(rows[0].kind, "compaction_unsupported", "{rows:?}");
    assert_eq!(rows[0].status, Some(503), "{rows:?}");
    assert_eq!(rows[0].target, None, "{rows:?}");
    assert_eq!(
        rows[0].message, "every target tried (1) declined compaction before any upstream call",
        "{rows:?}"
    );
}

/// Counts every credential read; refreshing always fails, so a read falls
/// back to the vault copy.
#[derive(Default)]
struct CountingRefresher {
    reads: AtomicUsize,
}

#[async_trait]
impl CredentialRefresher for CountingRefresher {
    async fn fresh(&self, _account_id: &str) -> CoreResult<OAuthCredential> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Err(CoreError::Invalid("refresh unavailable".into()))
    }
    async fn refresh_after_unauthorized(
        &self,
        _account_id: &str,
        _rejected: &str,
    ) -> CoreResult<OAuthCredential> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Err(CoreError::Invalid("refresh unavailable".into()))
    }
}

/// 4j''. The same decline happens on the account type alone, before the
///       credential is read: no refresh, and an account with no stored
///       credential is neither flagged for sign-in nor counted as failed.
#[tokio::test]
async fn an_http_oauth_compaction_decline_never_reads_the_credential() {
    let rec = Recorder::default();
    let app = Router::new().fallback({
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                json_resp(500, json!({"type": "error"}))
            }
        }
    });
    let url = spawn(app).await;
    let backend = Arc::new(Scripted::default());
    let h = Harness::with(
        &format!(
            r#"
            [pollers]
            anthropic_base_url = "{url}"
            [[accounts]]
            id = "a"
            provider = "claude_code"
            http_oauth_enabled = true

            [[models]]
            model = "{MODEL}"
            [[models.tiers]]
            target = {{ kind = "subscription_pool", provider = "claude_code" }}
            "#
        ),
        HarnessOpts {
            clock: Some(Arc::new(ManualClock::new(Utc::now()))),
            backend: Some(backend.clone()),
        },
    );
    // No stored credential: reading it would flag the account's quota entry
    // (upserted here, so the flag has somewhere to land) for sign-in.
    h.db.upsert_account("a", SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    h.router.quotas().upsert(AccountQuota::new(
        "a",
        SubscriptionProvider::ClaudeCode,
        h.router.now(),
    ));
    let refresher = Arc::new(CountingRefresher::default());
    h.state.set_refresher(Some(refresher.clone()));

    let (st, hd, body) = compact(&h).await;
    // Checked first: an engine that reads the credential fails on the flag.
    assert!(
        h.router.quotas().get("a").is_some_and(|q| !q.needs_signin),
        "a decline flags no sign-in"
    );
    assert_all_failed(st, &body);
    assert!(
        body.contains(
            "every target failed; last error: compaction is not supported on this account type"
        ),
        "{body}"
    );
    assert!(!body.contains("credential"), "{body}");
    assert_eq!(hint(&hd), None, "{body}");
    assert_eq!(
        refresher.reads.load(Ordering::SeqCst),
        0,
        "no credential read"
    );
    assert_eq!(
        (rec.count(), backend.calls("a")),
        (0, 0),
        "no upstream call"
    );
    let rows = errors(&h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].provenance, ErrorProvenance::Local, "{rows:?}");
    assert_eq!(rows[0].kind, "compaction_unsupported", "{rows:?}");
    assert_eq!(rows[0].status, Some(503), "{rows:?}");
    assert_eq!(rows[0].target, None, "{rows:?}");
    assert_eq!(
        rows[0].message, "every target tried (1) declined compaction before any upstream call",
        "{rows:?}"
    );
}

/// 4j'''. A decline is never a retry time: an HTTP OAuth account that
///        declined compaction (with or without a stored credential) leaves
///        the 503's hint to an OpenAI Responses API provider the plan
///        skipped as locked for 30s.
#[tokio::test]
async fn an_http_oauth_compaction_decline_keeps_a_skipped_providers_hint() {
    for stored in [false, true] {
        let noon = Utc::now().date_naive().and_hms_opt(12, 0, 0).unwrap();
        let clock = ManualClock::new(noon.and_utc());
        let backend = Arc::new(Scripted::default());
        let h = Harness::with(
            &format!(
                r#"
                [pollers]
                anthropic_base_url = "{UNREACHABLE}"
                [[accounts]]
                id = "a"
                provider = "claude_code"
                http_oauth_enabled = true

                [[api_providers]]
                id = "p"
                dialect = "openai_responses"
                base_url = "{UNREACHABLE}"

                [[models]]
                model = "{MODEL}"
                [[models.tiers]]
                strategy = "strict_priority"
                target = {{ kind = "subscription_pool", provider = "claude_code" }}
                [[models.tiers]]
                target = {{ kind = "api_provider_pool", providers = ["p"] }}
                "#
            ),
            HarnessOpts {
                clock: Some(Arc::new(clock)),
                backend: Some(backend.clone()),
            },
        );
        h.add_key("p", "sk-test-retry-after-000031");
        h.db.upsert_account("a", SubscriptionProvider::ClaudeCode, "", "active")
            .unwrap();
        if stored {
            let cred = OAuthCredential {
                access_token: "at-retry-after-compact-decline-0002".into(),
                ..Default::default()
            };
            h.db.set_account_credential(&h.vault, "a", &cred.to_secret(), None)
                .unwrap();
        }
        h.router.quotas().upsert(AccountQuota::new(
            "a",
            SubscriptionProvider::ClaudeCode,
            h.router.now(),
        ));
        h.router.observe_rejection(
            &format!("api:p:{MODEL}"),
            LockKind::Transient,
            Some(secs(30)),
            None,
            "overloaded",
        );

        let (st, hd, body) = compact(&h).await;
        assert_all_failed(st, &body);
        assert_eq!(hint(&hd), Some((30, 30000)), "stored={stored}: {body}");
        assert_eq!(backend.calls("a"), 0, "stored={stored}: no harness call");
        let rows = errors(&h);
        let last = rows.last().expect("a row");
        assert_eq!(last.kind, "compaction_unsupported", "{rows:?}");
        assert_eq!(
            last.message, "every target tried (1) declined compaction before any upstream call",
            "{rows:?}"
        );
    }
}

/// Claude Code HTTP OAuth account `a` (a stored credential; it declines
/// compaction on its account type) and, with `with_b`, Claude Code account
/// `b` in one strict-priority subscription tier of [`MODEL`], then the API
/// providers `apis` (`(id, dialect, extra TOML)`, each keyed, none reached)
/// in a second tier, on a manual clock at noon UTC.
fn oauth_decline_env(with_b: bool, apis: &[(&str, &str, &str)]) -> Env {
    oauth_decline_env_with("", with_b, apis)
}

/// [`oauth_decline_env`] with top-level TOML tables `top` (such as
/// `[affinity]`) first.
fn oauth_decline_env_with(top: &str, with_b: bool, apis: &[(&str, &str, &str)]) -> Env {
    let noon = Utc::now().date_naive().and_hms_opt(12, 0, 0).unwrap();
    let clock = ManualClock::new(noon.and_utc());
    let backend = Arc::new(Scripted::default());
    *backend.clock.lock() = Some(clock.clone());
    let mut toml = format!(
        r#"
        {top}
        [pollers]
        anthropic_base_url = "{UNREACHABLE}"
        [[accounts]]
        id = "a"
        provider = "claude_code"
        http_oauth_enabled = true
        "#
    );
    if with_b {
        toml.push_str("[[accounts]]\nid = \"b\"\nprovider = \"claude_code\"\n");
    }
    for (id, dialect, extra) in apis {
        toml.push_str(&format!(
            "[[api_providers]]\nid = \"{id}\"\ndialect = \"{dialect}\"\n\
             base_url = \"{UNREACHABLE}\"\n{extra}\n"
        ));
    }
    toml.push_str(&format!(
        r#"
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        "#
    ));
    if !apis.is_empty() {
        let ids: Vec<String> = apis.iter().map(|(id, _, _)| format!("\"{id}\"")).collect();
        toml.push_str(&format!(
            "[[models.tiers]]\ntarget = {{ kind = \"api_provider_pool\", providers = [{}] }}\n",
            ids.join(", ")
        ));
    }
    let h = Harness::with(
        &toml,
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            backend: Some(backend.clone()),
        },
    );
    for (i, (id, _, _)) in apis.iter().enumerate() {
        h.add_key(id, &format!("sk-test-retry-after-0000{}", 40 + i));
    }
    h.db.upsert_account("a", SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-retry-after-compact-decline-0003".into(),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "a", &cred.to_secret(), None)
        .unwrap();
    Env { h, clock, backend }
}

/// Lock `key` (`acct:<id>` or `api:<id>:<model>`) for `n` seconds.
fn lock_for(h: &Harness, key: &str, n: i64) {
    h.router
        .observe_rejection(key, LockKind::Transient, Some(secs(n)), None, "429");
}

/// The last error row's kind.
fn last_kind(h: &Harness) -> String {
    let rows = errors(h);
    rows.last().expect("a row").kind.clone()
}

/// 4k. A passed-over target that can never take compaction is no retry
///     time: `a` declines it, and `b` (a Claude Code account the plan
///     skipped as locked for 30s) would only decline it once its lock ends.
///     No hint, as when `a` alone declined.
#[tokio::test]
async fn a_passed_over_account_that_cannot_compact_gives_no_hint() {
    let e = oauth_decline_env(true, &[]);
    lock_for(&e.h, "acct:b", 30);
    let (st, hd, body) = compact(&e.h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), None, "{body}");
    assert_eq!(
        (e.backend.calls("a"), e.backend.calls("b")),
        (0, 0),
        "no harness call"
    );
    assert_eq!(last_kind(&e.h), "compaction_unsupported");
}

/// 4k'. Beside it, a passed-over OpenAI Responses provider (which can
///      compact) still names its time: `p` locked 30s gives 30, and `b`
///      locked only 10s is dropped.
#[tokio::test]
async fn a_passed_over_compaction_capable_provider_keeps_its_hint() {
    let e = oauth_decline_env(true, &[("p", "openai_responses", "")]);
    lock_for(&e.h, "acct:b", 10);
    lock_for(&e.h, &format!("api:p:{MODEL}"), 30);
    let (st, hd, body) = compact(&e.h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((30, 30000)), "{body}");
    assert_eq!(last_kind(&e.h), "compaction_unsupported");
}

/// 4k''. An API provider that cannot take compaction and that the pool
///       refuses (its breaker open for 20s) would only decline it once
///       admitted: no retry time, so beside `a`'s decline, no hint.
#[tokio::test]
async fn an_api_refused_at_admission_that_cannot_compact_gives_no_hint() {
    let e = oauth_decline_env(
        false,
        &[(
            "q",
            "anthropic_messages",
            "[api_providers.breaker]\nfailure_threshold = 1\ncooldown_secs = 20",
        )],
    );
    let cfg = e.h.state.config.current();
    e.h.state
        .pool
        .record_failure(cfg.api_provider("q").unwrap(), MODEL);
    assert_eq!(
        e.h.state.pool.breaker_open_until("q", MODEL),
        Some(e.h.router.now() + secs(20)),
        "the breaker is open for 20s"
    );
    let (st, hd, body) = compact(&e.h).await;
    assert_all_failed(st, &body);
    // Refused at admission, not passed over by the plan. The client text
    // says so without the provider's id, however short.
    assert!(
        body.contains("provider `[redacted]` skipped: BREAKER_OPEN"),
        "{body}"
    );
    assert!(!body.contains("`q`"), "{body}");
    assert_eq!(hint(&hd), None, "{body}");
    assert_eq!(e.backend.calls("a"), 0, "no harness call");
}

/// 4k'''. The plan-time `no_capacity` 503 drops a passed-over target that
///        cannot take compaction too: only Claude Code `b`, locked 30s,
///        gives no hint. Beside an OpenAI Responses provider `p` locked
///        30s (with the account locked only 10s), the hint is `p`'s 30.
#[tokio::test]
async fn a_plan_time_compaction_503_counts_only_targets_that_can_compact() {
    let e = env(&[("b", "")]);
    lock_for(&e.h, "acct:b", 30);
    let (st, hd, body) = compact(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), None, "{body}");
    assert_eq!(e.backend.calls("b"), 0, "no harness call");

    let e = account_then_api_env("openai_responses", UNREACHABLE, "");
    lock_for(&e.h, "acct:a", 10);
    lock_for(&e.h, &format!("api:p:{MODEL}"), 30);
    let (st, hd, body) = compact(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((30, 30000)), "{body}");
}

/// 4k''''. An Anthropic Messages provider admitted and tried declines
///         compaction (it has no compaction URL): never a retry time, so a
///         passed-over OpenAI Responses provider locked 30s names the hint.
#[tokio::test]
async fn a_tried_api_decline_keeps_a_skipped_providers_hint() {
    let noon = Utc::now().date_naive().and_hms_opt(12, 0, 0).unwrap();
    let clock = ManualClock::new(noon.and_utc());
    let h = Harness::with(
        &format!(
            r#"
            [[api_providers]]
            id = "q"
            dialect = "anthropic_messages"
            base_url = "{UNREACHABLE}"

            [[api_providers]]
            id = "p"
            dialect = "openai_responses"
            base_url = "{UNREACHABLE}"

            [[models]]
            model = "{MODEL}"
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["q", "p"] }}
            "#
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock)),
            ..Default::default()
        },
    );
    h.add_key("q", "sk-test-retry-after-000050");
    h.add_key("p", "sk-test-retry-after-000051");
    lock_for(&h, &format!("api:p:{MODEL}"), 30);
    let (st, hd, body) = compact(&h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((30, 30000)), "{body}");
    let rows = errors(&h);
    let last = rows.last().expect("a row");
    assert_eq!(last.kind, "compaction_unsupported", "{rows:?}");
    assert_eq!(
        last.message, "every target tried (1) declined compaction before any upstream call",
        "{rows:?}"
    );
}

/// A compaction body with one client-side function tool.
fn compact_with_tools() -> Value {
    json!({
        "model": MODEL,
        "input": [{"role": "user", "content": "hi"}],
        "tools": [{
            "type": "function",
            "name": "lookup",
            "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}
        }]
    })
}

/// 4l. The client-side-tools `no_capacity` 503 drops a passed-over target
///     that cannot take compaction too: with only ACP-only `b` planned (it
///     cannot run the tools), Claude Code HTTP OAuth `a`, locked 30s, could
///     run them but would only decline the compaction: no hint. Beside an
///     OpenAI Responses provider `p` locked 30s (with `a` locked only 10s),
///     the hint is `p`'s 30.
#[tokio::test]
async fn a_tools_compaction_503_counts_only_targets_that_can_compact() {
    let e = oauth_decline_env(true, &[]);
    lock_for(&e.h, "acct:a", 30);
    let (st, hd, b) =
        e.h.post("/v1/responses/compact", compact_with_tools())
            .await;
    let body = String::from_utf8_lossy(&b).to_string();
    assert_no_capacity(st, &body);
    assert!(body.contains("with client-side `tools`"), "{body}");
    assert_eq!(hint(&hd), None, "{body}");
    assert_eq!(
        (e.backend.calls("a"), e.backend.calls("b")),
        (0, 0),
        "no harness call"
    );

    let e = oauth_decline_env(true, &[("p", "openai_responses", "")]);
    lock_for(&e.h, "acct:a", 10);
    lock_for(&e.h, &format!("api:p:{MODEL}"), 30);
    let (st, hd, b) =
        e.h.post("/v1/responses/compact", compact_with_tools())
            .await;
    let body = String::from_utf8_lossy(&b).to_string();
    assert_no_capacity(st, &body);
    assert!(body.contains("with client-side `tools`"), "{body}");
    assert_eq!(hint(&hd), Some((30, 30000)), "{body}");
}

/// 4l'. A sticky lead that stays locked past the wait budget and cannot
///      take compaction is no retry time either: session pinned to Claude
///      Code `b`, locked 1s (within a 1.5s budget, so the plan waits on it;
///      the router's clock stands still, so the lock outlasts the wait),
///      beside `a`'s decline. No hint, as when `a` alone declined.
#[tokio::test]
async fn a_sticky_lead_locked_past_the_wait_that_cannot_compact_gives_no_hint() {
    let e = oauth_decline_env_with("[affinity]\nshort_lock_wait_ms = 1500\n", true, &[]);
    let session = SessionKey {
        value: "pinned-compaction".into(),
        source: SessionKeySource::Header,
        field: "x-claude-code-session-id".into(),
    };
    e.h.router.bind(MODEL, &session, "acct:b");
    lock_for(&e.h, "acct:b", 1);
    let plan =
        e.h.router
            .plan_readonly(&e.h.state.config.current(), MODEL, Some(&session))
            .unwrap();
    assert!(
        matches!(&plan.affinity, AffinityDecision::WaitThenUse { target, .. } if target == "acct:b"),
        "{:?}",
        plan.affinity
    );

    let (path, body) = chat_requests(MODEL)
        .into_iter()
        .find(|(p, _)| *p == "/v1/responses/compact")
        .unwrap();
    let (st, hd, b) =
        e.h.post_with(
            path,
            body,
            &[("x-claude-code-session-id", "pinned-compaction")],
        )
        .await;
    let body = String::from_utf8_lossy(&b).to_string();
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), None, "{body}");
    assert_eq!(
        (e.backend.calls("a"), e.backend.calls("b")),
        (0, 0),
        "no harness call"
    );
    // `b` was never attempted: only `a`'s decline counts.
    let rows = errors(&e.h);
    let last = rows.last().expect("a row");
    assert_eq!(last.kind, "compaction_unsupported", "{rows:?}");
    assert_eq!(
        last.message, "every target tried (1) declined compaction before any upstream call",
        "{rows:?}"
    );
}

/// An Anthropic stream that ends a genuine empty turn: `end_turn` with zero
/// output tokens. An empty completion sets no lock, strike or breaker
/// failure, so the target that sent it may serve again at once.
const EMPTY_END_TURN_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":5}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":0}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// 4b. An API target that answered an empty completion was the only one
///     tried (the other is locked): the non-retryable 502, and the other
///     target's lock is no hint.
#[tokio::test]
async fn a_lone_api_target_that_ran_empty_answers_a_502_with_no_hint() {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    sse(EMPTY_END_TURN_SSE)
                }
            }
        }),
    );
    let url = spawn(app).await;
    let clock = ManualClock::new(Utc::now());
    let h = Harness::with(
        &format!(
            r#"
            [[api_providers]]
            id = "a"
            dialect = "anthropic_messages"
            base_url = "{url}"

            [[api_providers]]
            id = "b"
            dialect = "anthropic_messages"
            base_url = "{url}"

            [[models]]
            model = "{MODEL}"
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["a", "b"] }}
            "#
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock)),
            ..Default::default()
        },
    );
    h.add_key("a", "sk-test-retry-after-000003");
    h.add_key("b", "sk-test-retry-after-000004");
    // `b` is out for 4s; `a`, the only target tried, answers an empty
    // completion: the 502 names no retry time, `b`'s 4s included.
    h.router.observe_rejection(
        &format!("api:b:{MODEL}"),
        LockKind::Transient,
        Some(secs(4)),
        None,
        "overloaded",
    );
    // Not `/v1/responses/compact`: an `anthropic_messages` provider has no
    // compaction URL, so it would never reach the upstream.
    let paths = ["/v1/messages", "/v1/chat/completions", "/v1/responses"];
    for (i, path) in paths.into_iter().enumerate() {
        let (_, body) = chat_requests(MODEL)
            .into_iter()
            .find(|(p, _)| *p == path)
            .unwrap();
        let (st, hd, b) = h.post(path, body).await;
        let body = String::from_utf8_lossy(&b).to_string();
        assert_empty_completion(st, &hd, &body);
        assert_eq!(rec.count(), i + 1, "{path}: only `a` is tried");
    }
}

/// 5. A target nothing brings back (disabled) is ignored.
#[tokio::test]
async fn a_target_that_never_serves_is_ignored() {
    let e = env(&[("a", ""), ("b", "enabled = false")]);
    e.backend.set("a", Reply::RateLimited(None));
    let (st, hd, body) = ask(&e.h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((5, 5000)));
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((5, 5000)));
    assert_eq!(e.backend.calls("b"), 0);
}

/// 6. A quota exhaustion with no known reset blocks the hint; with a known
///    reset it competes with the locks.
#[tokio::test]
async fn an_unknown_quota_reset_blocks_the_header_and_a_known_one_counts() {
    let e = env(&[("a", ""), ("b", "")]);
    let now = e.h.router.now();
    e.backend.set("a", Reply::RateLimited(Some(now + secs(90))));
    exhaust(&e.h, "b", None);
    let (st, hd, body) = ask(&e.h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), None);
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), None);

    exhaust(&e.h, "b", Some(now + secs(60)));
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((60, 60000)));
    // A reset after the lock ends: the lock wins.
    exhaust(&e.h, "b", Some(now + secs(120)));
    let (_, hd, _) = ask(&e.h).await;
    assert_eq!(hint(&hd), Some((90, 90000)));
    // Out of quota and locked as well: free only once both have ended,
    // whether the lock is on the account or on this model.
    exhaust(&e.h, "b", Some(now + secs(10)));
    e.h.router
        .observe_rejection("acct:b", LockKind::Transient, Some(secs(30)), None, "429");
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((30, 30000)));
    e.h.router.observe_rejection(
        &format!("acct:b:{MODEL}"),
        LockKind::Transient,
        Some(secs(45)),
        None,
        "429",
    );
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((45, 45000)));
    assert_eq!(e.backend.calls("b"), 0);
}

/// An account that failed in the request is judged as the planner would
/// judge it next: signed out is never (not its 5-minute lock), and a quota
/// exhaustion counts its reset.
#[tokio::test]
async fn a_tried_account_counts_as_the_planner_will_see_it() {
    // Alone: signed out is never, so neither 503 names its 5-minute
    // sign-in lock (exactly the cap, so it would show as 300).
    let e = env(&[("a", "")]);
    let now = e.h.router.now();
    let mut q = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        10.0,
        Some(now + Duration::hours(2)),
    ));
    e.h.router.quotas().upsert(q);
    e.backend.set("a", Reply::SignedOut);
    let (st, hd, body) = ask(&e.h).await;
    assert_all_failed(st, &body);
    assert!(e.h.router.locks().get("acct:a", now).is_some(), "locked");
    assert_eq!(hint(&hd), None);
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), None);
    assert_eq!(e.backend.calls("a"), 1);

    let e = env(&[("a", ""), ("b", "")]);
    // Polled, so the sign-in flag lands on its quota.
    let now = e.h.router.now();
    // `b` is out for 7s: the hint, once signed-out `a` counts as never
    // (an unknown time for `a` would send none).
    e.h.router
        .observe_rejection("acct:b", LockKind::Transient, Some(secs(7)), None, "429");
    let mut q = AccountQuota::new("a", SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        10.0,
        Some(now + Duration::hours(2)),
    ));
    e.h.router.quotas().upsert(q);
    e.backend.set("a", Reply::SignedOut);
    let (st, hd, body) = ask(&e.h).await;
    assert_all_failed(st, &body);
    assert!(e.h.router.locks().get("acct:a", now).is_some(), "locked");
    assert_eq!(hint(&hd), Some((7, 7000)));
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((7, 7000)));
    assert_eq!((e.backend.calls("a"), e.backend.calls("b")), (1, 0));

    let e = env(&[("a", "")]);
    let now = e.h.router.now();
    e.backend
        .set("a", Reply::QuotaExhausted(Some(now + secs(40))));
    let (st, hd, body) = ask(&e.h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((40, 40000)));
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((40, 40000)));
}

/// 7. Waits over five minutes are no retry hint: no `Retry-After` or
///    `retry-after-ms`. Every target then waits past the cap, so the 503
///    says `x-should-retry: false` instead (see 12a-12e).
#[tokio::test]
async fn waits_past_the_cap_send_no_hint_and_say_not_to_retry() {
    // Hard lock for the default hour.
    let e = env(&[("a", "")]);
    e.h.router
        .observe_rejection("acct:a", LockKind::Hard, None, None, "quota");
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), None);
    assert_eq!(should_retry(&hd).as_deref(), Some("false"));
    assert_eq!(router_error(&hd).as_deref(), Some("no_capacity"));

    // Exactly the cap still counts and stays retryable; a second more is
    // no hint and says not to retry.
    for (wait, want, retry) in [
        (300, Some((300, 300_000)), None),
        (301, None, Some("false")),
    ] {
        let e = env(&[("a", "")]);
        e.h.router
            .observe_rejection("acct:a", LockKind::Hard, Some(secs(wait)), None, "quota");
        let (st, hd, body) = ask(&e.h).await;
        assert_no_capacity(st, &body);
        assert_eq!(hint(&hd), want, "{wait}s");
        assert_eq!(should_retry(&hd).as_deref(), retry, "{wait}s");
        // Dry past the cap or hinted within it: the router's own answer.
        assert_eq!(router_error(&hd).as_deref(), Some("no_capacity"), "{wait}s");
        assert_eq!(body.contains(" until "), retry.is_some(), "{wait}s: {body}");
    }

    // A quota reset an hour out.
    let e = env(&[("a", "")]);
    exhaust(&e.h, "a", Some(e.h.router.now() + Duration::hours(1)));
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), None);
    assert_eq!(should_retry(&hd).as_deref(), Some("false"));
    assert_eq!(e.backend.calls("a"), 0);
}

/// 8. An API provider's open breaker counts until it lets requests through
///    again, both when it opens in the request and when it refuses one.
#[tokio::test]
async fn an_open_breaker_names_when_it_closes() {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    json_resp(
                        500,
                        json!({"type": "error", "error": {
                            "type": "api_error",
                            "message": "boom"
                        }}),
                    )
                }
            }
        }),
    );
    let url = spawn(app).await;
    let clock = ManualClock::new(Utc::now());
    let h = Harness::with(
        &format!(
            r#"
            [[api_providers]]
            id = "p"
            dialect = "anthropic_messages"
            base_url = "{url}"
            [api_providers.breaker]
            failure_threshold = 1
            cooldown_secs = 20

            [[models]]
            model = "{MODEL}"
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["p"] }}
            "#
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    h.add_key("p", "sk-test-retry-after-000002");
    // The failure locks the model for 5s and opens its breaker for 20s:
    // it serves again once both have ended.
    let (st, hd, body) = ask(&h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((20, 20000)));
    assert_eq!(
        h.state.pool.breaker_open_until("p", MODEL),
        Some(h.router.now() + secs(20))
    );

    // The lock is over; the open breaker refuses admission.
    clock.advance(secs(6));
    let (st, hd, body) = ask(&h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((14, 14000)));
    assert_eq!(rec.count(), 1, "the breaker kept it from upstream");
}

/// A spend cap names the next UTC day only once spend already recorded has
/// reached it. Refused because of reservations still in flight, the
/// provider may serve again within seconds: no hint.
#[tokio::test]
async fn a_spend_cap_counts_only_on_recorded_spend() {
    // Noon, so the UTC day never rolls over mid-test.
    let noon = Utc::now().date_naive().and_hms_opt(12, 0, 0).unwrap();
    let clock = ManualClock::new(noon.and_utc());
    let h = Harness::with(
        &format!(
            r#"
            [[api_providers]]
            id = "capped"
            dialect = "anthropic_messages"
            base_url = "http://127.0.0.1:9"
            daily_cap_usd = 0.01

            [[api_providers]]
            id = "q"
            dialect = "anthropic_messages"
            base_url = "http://127.0.0.1:9"

            [[models]]
            model = "{MODEL}"
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["capped", "q"] }}
            "#
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock)),
            ..Default::default()
        },
    );
    h.add_key("capped", "sk-test-retry-after-000005");
    h.add_key("q", "sk-test-retry-after-000006");
    h.router.observe_rejection(
        &format!("api:q:{MODEL}"),
        LockKind::Transient,
        Some(secs(7)),
        None,
        "429",
    );
    let cfg = h.state.config.current();
    let capped = cfg.api_provider("capped").unwrap();

    // In-flight reservations fill the cap; nothing is recorded yet.
    let held = h.state.pool.admit(capped, MODEL, 0.01).unwrap();
    assert_eq!(h.state.pool.spend_today("capped"), 0.0);
    let (st, hd, body) = ask(&h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), None);
    drop(held);

    // Recorded spend reaches the cap: the next UTC day (hours away, so
    // never a hint itself), which the locked target's earlier end beats.
    h.state
        .ledger
        .record(&UsageRecord {
            ts: h.router.now(),
            model: MODEL.into(),
            target: "api:capped".into(),
            requests: 1,
            actual_api_usd: 0.02,
            ..Default::default()
        })
        .unwrap();
    assert!(h.state.pool.spend_today("capped") >= 0.01);
    let (st, hd, body) = ask(&h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((7, 7000)));
}

/// A $0 spend cap pauses its provider: no roll-over ever brings it back, so
/// it counts as never (as a disabled one does) and names no time. A second
/// provider locked for 20s sets the floor. Ten seconds before UTC midnight,
/// a reached $5 daily cap says 10; a $0 one, or a reached $5 daily cap
/// beside a $0 monthly one, leaves the lock's 20. So does a $0 monthly cap
/// ten seconds before the UTC month turns.
#[tokio::test]
async fn a_zero_spend_cap_never_names_the_next_day() {
    let today = Utc::now().date_naive();
    let tomorrow = (today + Duration::days(1))
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    // Keep clear of month-end, so only the daily roll-over is 10s away.
    let tomorrow = if tomorrow.day() == 1 {
        tomorrow + Duration::days(1)
    } else {
        tomorrow
    };
    let next_month = (today.with_day(1).unwrap() + Months::new(1))
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    for (roll, caps, want) in [
        (tomorrow, "daily_cap_usd = 5.0", Some((10, 10000))),
        (tomorrow, "daily_cap_usd = 0.0", Some((20, 20000))),
        (tomorrow, "monthly_cap_usd = 0.0", Some((20, 20000))),
        (
            tomorrow,
            "daily_cap_usd = 5.0\nmonthly_cap_usd = 0.0",
            Some((20, 20000)),
        ),
        (next_month, "monthly_cap_usd = 0.0", Some((20, 20000))),
    ] {
        let (h, clock) = api_env(&[
            ("capped", "http://127.0.0.1:9", caps),
            ("q", "http://127.0.0.1:9", ""),
        ]);
        clock.set(roll - secs(10));
        h.router.observe_rejection(
            &format!("api:q:{MODEL}"),
            LockKind::Transient,
            Some(secs(20)),
            None,
            "429",
        );
        h.state
            .ledger
            .record(&UsageRecord {
                ts: h.router.now(),
                model: MODEL.into(),
                target: "api:capped".into(),
                requests: 1,
                actual_api_usd: 5.0,
                ..Default::default()
            })
            .unwrap();
        let (st, hd, body) = ask(&h).await;
        assert_all_failed(st, &body);
        assert_eq!(hint(&hd), want, "{caps} at {roll}");
    }
}

/// 10. For every client dialect the 503 body is byte-for-byte the one sent
///     without the header (same status, type and message). A Claude Code
///     account can never take compaction, so its lock is no compaction hint.
#[tokio::test]
async fn bodies_are_unchanged_in_every_dialect() {
    let hinted = env(&[("a", "")]);
    hinted
        .h
        .router
        .observe_rejection("acct:a", LockKind::Transient, Some(secs(7)), None, "429");
    let plain = env(&[("a", "enabled = false")]);
    for (path, body) in chat_requests(MODEL) {
        let (st1, hd1, b1) = hinted.h.post(path, body.clone()).await;
        let (st2, hd2, b2) = plain.h.post(path, body).await;
        assert_eq!(st1, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(st2, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        let want = (path != "/v1/responses/compact").then_some((7, 7000));
        assert_eq!(hint(&hd1), want, "{path}");
        assert_eq!(hint(&hd2), None, "{path}");
        assert_eq!(b1, b2, "{path}");
        let v: Value = serde_json::from_slice(&b1).unwrap();
        let kind = v["error"]["type"].as_str();
        assert_eq!(kind, Some("overloaded_error"), "{path}: {v}");
        // Same headers otherwise: no new retry or router headers.
        let names = |h: &HeaderMap| {
            let mut n: Vec<String> = h
                .keys()
                .map(|k| k.as_str().to_string())
                .filter(|k| k != "retry-after" && k != "retry-after-ms")
                .collect();
            n.sort();
            n
        };
        assert_eq!(names(&hd1), names(&hd2), "{path}");
        assert!(hd1.get("x-should-retry").is_none(), "{path}");
        for hd in [&hd1, &hd2] {
            assert_eq!(router_error(hd).as_deref(), Some("no_capacity"), "{path}");
        }
    }
}

/// 11. Asked by an alias, the hint names nothing but a number: no account,
///     provider or canonical model. Image generation answers the same way.
///     Compaction gets none: a Claude Code account can never take it.
#[tokio::test]
async fn hints_by_alias_name_nothing_and_images_get_them_too() {
    let clock = ManualClock::new(Utc::now());
    let backend = Arc::new(Scripted::default());
    let h = Harness::with(
        &format!(
            r#"
            [[accounts]]
            id = "secret-acct-id"
            provider = "claude_code"

            [[api_providers]]
            id = "secret-img-provider"
            dialect = "openai_chat"
            base_url = "http://127.0.0.1:9/v1"

            [[models]]
            model = "{MODEL}"
            aliases = ["{ALIAS}"]
            [[models.tiers]]
            target = {{ kind = "subscription_pool", provider = "claude_code" }}

            [[models]]
            model = "canonical-img-sentinel"
            aliases = ["public-img-alias"]
            image_generation = true
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["secret-img-provider"] }}
            "#
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            backend: Some(backend),
        },
    );
    h.router.observe_rejection(
        "acct:secret-acct-id",
        LockKind::Transient,
        Some(secs(7)),
        None,
        "429",
    );
    h.router.observe_rejection(
        "api:secret-img-provider",
        LockKind::Transient,
        Some(secs(9)),
        None,
        "429",
    );
    let mut asks = chat_requests(ALIAS)
        .into_iter()
        .map(|(p, b)| (p, b, (p != "/v1/responses/compact").then_some((7, 7000))))
        .collect::<Vec<_>>();
    asks.push((
        "/v1/images/generations",
        json!({"model": "public-img-alias", "prompt": "a lighthouse"}),
        Some((9, 9000)),
    ));
    for (path, body, want) in asks {
        let alias = body["model"].as_str().unwrap().to_string();
        let (st, hd, b) = h.post(path, body).await;
        let text = String::from_utf8_lossy(&b).to_string();
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{path}: {text}");
        assert!(
            text.contains(&format!(
                "no capacity for `{alias}`: every tier is exhausted or ineligible"
            )),
            "{path}: {text}"
        );
        assert_eq!(hint(&hd), want, "{path}");
        // Chat and images alike: the plan-time 503 is the router's own.
        assert_eq!(router_error(&hd).as_deref(), Some("no_capacity"), "{path}");
        for private in [
            MODEL,
            "canonical-img-sentinel",
            "secret-acct-id",
            "secret-img-provider",
            "acct:",
            "api:",
        ] {
            assert!(!text.contains(private), "{path}: body leaked {private}");
            for (name, value) in &hd {
                let v = value.to_str().unwrap_or_default();
                assert!(
                    !v.contains(private),
                    "{path}: header {name} leaked {private}"
                );
            }
        }
    }
}

/// A mock upstream answering every `/v1/messages` call with `status`, plus
/// `Retry-After: retry_after` when given.
async fn failing_upstream(status: u16, retry_after: Option<u64>) -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    let mut r = json_resp(
                        status,
                        json!({"type": "error", "error": {
                            "type": "api_error",
                            "message": "boom"
                        }}),
                    );
                    if let Some(s) = retry_after {
                        r.headers_mut()
                            .insert(header::RETRY_AFTER, s.to_string().parse().unwrap());
                    }
                    r
                }
            }
        }),
    );
    (spawn(app).await, rec)
}

/// API providers `(id, base_url, extra TOML)` in one tier of [`MODEL`], on
/// a manual clock, each keyed.
fn api_env(providers: &[(&str, &str, &str)]) -> (Harness, ManualClock) {
    let mut toml = String::new();
    for (id, url, extra) in providers {
        toml.push_str(&format!(
            "[[api_providers]]\nid = \"{id}\"\ndialect = \"anthropic_messages\"\n\
             base_url = \"{url}\"\n{extra}\n"
        ));
    }
    let ids: Vec<String> = providers
        .iter()
        .map(|(id, _, _)| format!("\"{id}\""))
        .collect();
    toml.push_str(&format!(
        r#"
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "api_provider_pool", providers = [{}] }}
        "#,
        ids.join(", ")
    ));
    let clock = ManualClock::new(Utc::now());
    let h = Harness::with(
        &toml,
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    for (i, (id, _, _)) in providers.iter().enumerate() {
        h.add_key(id, &format!("sk-test-retry-after-1000{i:02}"));
    }
    (h, clock)
}

const BREAKER_1_20: &str = "[api_providers.breaker]\nfailure_threshold = 1\ncooldown_secs = 20";

/// A1. One 500 locks the model 5s and opens its breaker 20s. The planner
///     skips it as locked: the plan-time hint waits for the breaker too
///     (the lock alone says 4 here, then a second 503 would say 15).
#[tokio::test]
async fn a_plan_time_api_lock_waits_for_its_open_breaker() {
    let (url, rec) = failing_upstream(500, None).await;
    let (h, clock) = api_env(&[("p", &url, BREAKER_1_20)]);
    let (st, hd, body) = ask(&h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((20, 20000)));
    assert!(
        h.router
            .locks()
            .get(&format!("api:p:{MODEL}"), h.router.now())
            .is_some()
    );

    clock.advance(secs(1));
    let (st, hd, body) = ask(&h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((19, 19000)));
    assert_eq!(rec.count(), 1, "the lock kept it from upstream");
}

/// A2. A lock that outlasts the breaker (the upstream asked for 30s, the
///     breaker closes after 20s): the lock wins.
#[tokio::test]
async fn a_plan_time_api_lock_past_its_breaker_names_the_lock() {
    let (url, rec) = failing_upstream(429, Some(30)).await;
    let (h, _clock) = api_env(&[("p", &url, BREAKER_1_20)]);
    let (st, hd, body) = ask(&h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((30, 30000)));
    assert_eq!(
        h.state.pool.breaker_open_until("p", MODEL),
        Some(h.router.now() + secs(20)),
        "the 429 opened the breaker too"
    );
    let (st, hd, body) = ask(&h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((30, 30000)));
    assert_eq!(rec.count(), 1);
}

/// A3. The final 503 merges a plan-skipped provider (lock 5s inside a 20s
///     breaker) with a tried one (429, `Retry-After: 25`): 20 (the lock
///     alone says 5).
#[tokio::test]
async fn all_targets_failed_counts_the_breaker_of_a_plan_skipped_provider() {
    let (q_url, q_rec) = failing_upstream(429, Some(25)).await;
    let (h, _clock) = api_env(&[("p", "http://127.0.0.1:9", BREAKER_1_20), ("q", &q_url, "")]);
    let cfg = h.state.config.current();
    h.state
        .pool
        .record_failure(cfg.api_provider("p").unwrap(), MODEL);
    h.router.observe_rejection(
        &format!("api:p:{MODEL}"),
        LockKind::Transient,
        Some(secs(5)),
        None,
        "500",
    );
    let (st, hd, body) = ask(&h).await;
    assert_all_failed(st, &body);
    assert_eq!(hint(&hd), Some((20, 20000)));
    assert_eq!(q_rec.count(), 1);
}

/// A4. The breaker is keyed by the upstream model name a provider's
///     `model_aliases` maps the route to; one on another upstream model is
///     no reason to wait.
#[tokio::test]
async fn the_breaker_is_found_under_the_upstream_model_name() {
    let aliased = format!("model_aliases = {{ \"{MODEL}\" = \"upstream-name\" }}\n{BREAKER_1_20}");
    for (broken, want) in [("upstream-name", (20, 20000)), ("another-model", (5, 5000))] {
        let (h, _clock) = api_env(&[("p", "http://127.0.0.1:9", &aliased)]);
        let cfg = h.state.config.current();
        h.state
            .pool
            .record_failure(cfg.api_provider("p").unwrap(), broken);
        // The lock sits on the upstream name, as a real failure puts it.
        h.router.observe_rejection(
            "api:p:upstream-name",
            LockKind::Transient,
            Some(secs(5)),
            None,
            "500",
        );
        let (st, hd, body) = ask(&h).await;
        assert_no_capacity(st, &body);
        assert_eq!(hint(&hd), Some(want), "breaker on {broken}");
    }
}

/// A5. Image generation's plan-time `no_capacity` waits for the image
///     provider's open breaker too.
#[tokio::test]
async fn images_plan_time_hint_waits_for_the_open_breaker() {
    let clock = ManualClock::new(Utc::now());
    let h = Harness::with(
        &format!(
            r#"
            [[api_providers]]
            id = "img"
            dialect = "openai_chat"
            base_url = "http://127.0.0.1:9/v1"
            {BREAKER_1_20}

            [[models]]
            model = "img-model"
            image_generation = true
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["img"] }}
            "#
        ),
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    h.add_key("img", "sk-test-retry-after-200001");
    let cfg = h.state.config.current();
    h.state
        .pool
        .record_failure(cfg.api_provider("img").unwrap(), "img-model");
    h.router
        .observe_rejection("api:img", LockKind::Transient, Some(secs(9)), None, "429");
    let (st, hd, b) = h
        .post(
            "/v1/images/generations",
            json!({"model": "img-model", "prompt": "a lighthouse"}),
        )
        .await;
    let text = String::from_utf8_lossy(&b).to_string();
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    assert!(text.contains("no capacity for `img-model`"), "{text}");
    assert_eq!(hint(&hd), Some((20, 20000)));
    assert_eq!(router_error(&hd).as_deref(), Some("no_capacity"));
}

// ---- A dry pool fails fast ----
//
// When every target that can serve again does so at a known time (none may
// serve now or at an unknown time) and the first is more than 300 s away,
// the router's own 503 says `x-should-retry: false`, sends no hint, and
// names in its message the time capacity returns (RFC 3339 UTC, rounded up
// to the second). Status and ledger kind stay as they were; the error type
// too, except to an Anthropic client (`api_error`, which Claude Code does
// not retry when told not to).

/// The `x-should-retry` header, if sent (once at most).
fn should_retry(h: &HeaderMap) -> Option<String> {
    let all: Vec<_> = h.get_all("x-should-retry").iter().collect();
    assert!(all.len() <= 1, "x-should-retry sent {} times", all.len());
    all.first().map(|v| v.to_str().unwrap().to_string())
}

/// `t` as a dry pool's message names it: RFC 3339 UTC, rounded up to the
/// whole second.
fn named_time(t: DateTime<Utc>) -> String {
    (t + Duration::nanoseconds(999_999_999))
        .trunc_subsecs(0)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The client message of an error body in any chat dialect. Its error type
/// is `overloaded_error`, except a dry pool's (its message names a time) to
/// an Anthropic client: `api_error`, as Claude Code retries any
/// `overloaded_error` whatever `x-should-retry` says.
fn error_message(body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or_else(|_| panic!("{body}"));
    let msg = v["error"]["message"].as_str().unwrap().to_string();
    let anthropic = v["type"] == "error";
    let want = if anthropic && msg.contains(" until ") {
        "api_error"
    } else {
        "overloaded_error"
    };
    assert_eq!(v["error"]["type"], want, "{body}");
    msg
}

/// 12a. Every account is out of quota until a reset 20 minutes out: on
///      every chat dialect the plan-time 503 says not to retry, sends no
///      hint and names the reset, naming no account or canonical model.
///      Its error type is `api_error` on `/v1/messages`, else
///      `overloaded_error`.
///      Compaction, which no Claude Code account can take, has no time at
///      all: today's plain 503. The ledger still says `no_capacity`.
#[tokio::test]
async fn a_dry_pool_past_the_cap_says_not_to_retry_and_names_when() {
    let e = env(&[("dry-acct-one", ""), ("dry-acct-two", "")]);
    let now = e.h.router.now();
    // A sub-second offset on top of the clock's own: rounded up.
    let reset = now + Duration::minutes(20) + Duration::milliseconds(250);
    exhaust(&e.h, "dry-acct-one", Some(reset));
    exhaust(&e.h, "dry-acct-two", Some(reset + Duration::minutes(5)));
    let want = named_time(reset);
    assert!(want.ends_with('Z') && !want.contains('.'), "{want}");
    for (path, body) in chat_requests(ALIAS) {
        let (st, hd, b) = e.h.post(path, body).await;
        let text = String::from_utf8_lossy(&b).to_string();
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{path}: {text}");
        assert_eq!(hint(&hd), None, "{path}");
        assert_eq!(router_error(&hd).as_deref(), Some("no_capacity"), "{path}");
        let msg = error_message(&text);
        if path == "/v1/responses/compact" {
            assert_eq!(should_retry(&hd), None, "{path}");
            assert_eq!(
                msg,
                format!("no capacity for `{ALIAS}`: every tier is exhausted or ineligible"),
                "{path}"
            );
        } else {
            assert_eq!(should_retry(&hd).as_deref(), Some("false"), "{path}");
            let kind = if path == "/v1/messages" {
                "api_error"
            } else {
                "overloaded_error"
            };
            assert!(
                text.contains(&format!("\"type\":\"{kind}\"")),
                "{path}: {text}"
            );
            assert_eq!(
                msg,
                format!(
                    "no capacity for `{ALIAS}` until {want}: every tier is exhausted or \
                     ineligible"
                ),
                "{path}"
            );
        }
        for private in [MODEL, "dry-acct", "acct:", "claude_code"] {
            assert!(!text.contains(private), "{path} leaked `{private}`: {text}");
        }
        assert_eq!(last_kind(&e.h), "no_capacity", "{path}");
    }
    assert_eq!(
        (
            e.backend.calls("dry-acct-one"),
            e.backend.calls("dry-acct-two")
        ),
        (0, 0)
    );
}

/// `(dry, available_at)` of [`MODEL`] on `GET /v1/capabilities` and on
/// `GET /v1/models`, which must agree.
async fn listed_dry(h: &Harness) -> (bool, Option<String>) {
    let read = |body: &[u8]| -> Value { serde_json::from_slice(body).unwrap() };
    let (st, _, caps) = h.get("/v1/capabilities").await;
    assert_eq!(st, StatusCode::OK);
    let caps = read(&caps);
    let c = caps["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == MODEL)
        .unwrap_or_else(|| panic!("{caps}"))
        .clone();
    let (st, _, models) = h.get("/v1/models").await;
    assert_eq!(st, StatusCode::OK);
    let models = read(&models);
    let m = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == MODEL)
        .unwrap_or_else(|| panic!("{models}"))["health"]
        .clone();
    for v in [&c, &m] {
        // Both fields always present: `available_at` is null unless dry.
        assert!(v["dry"].is_boolean(), "{v}");
        assert!(v.get("available_at").is_some(), "{v}");
        assert_eq!(v["dry"], v["available_at"].is_string(), "{v}");
        if v["dry"] == true {
            assert_eq!(v["available"], false, "{v}");
        }
    }
    assert_eq!(
        (&c["available"], &c["dry"], &c["available_at"]),
        (&m["available"], &m["dry"], &m["available_at"])
    );
    (
        c["dry"].as_bool().unwrap(),
        c["available_at"].as_str().map(str::to_string),
    )
}

/// The time a chat dialect's dry-pool 503 names, or `None` when it is not
/// told not to retry.
async fn told_until(h: &Harness, path: &str, body: Value) -> Option<String> {
    let (st, hd, b) = h.post(path, body).await;
    let text = String::from_utf8_lossy(&b).to_string();
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{path}: {text}");
    let msg = error_message(&text);
    let until = msg
        .split_once(" until ")
        .map(|(_, rest)| rest.split(':').take(3).collect::<Vec<_>>().join(":"));
    assert_eq!(
        should_retry(&hd).as_deref(),
        until.as_ref().map(|_| "false"),
        "{path}: {text}"
    );
    until
}

/// 12a'. The availability listings say what the 503 says: on the same dry
///       pool `GET /v1/capabilities` and `GET /v1/models` list the model
///       as `dry` with `available_at` the time every chat dialect's 503
///       names (RFC 3339 UTC, rounded up). Within five minutes of that
///       time, `dry` is false and `available_at` null while the 503 gives
///       a retry hint; once it comes, the model is available again.
#[tokio::test]
async fn the_listings_name_a_dry_pool_and_when_it_returns() {
    let e = env(&[("dry-acct-one", ""), ("dry-acct-two", "")]);
    let now = e.h.router.now();
    let reset = now + Duration::minutes(20) + Duration::milliseconds(250);
    exhaust(&e.h, "dry-acct-one", Some(reset));
    exhaust(&e.h, "dry-acct-two", Some(reset + Duration::minutes(5)));
    let want = named_time(reset);
    assert_eq!(listed_dry(&e.h).await, (true, Some(want.clone())));
    for (path, body) in chat_requests(ALIAS) {
        if path == "/v1/responses/compact" {
            continue;
        }
        assert_eq!(
            told_until(&e.h, path, body).await.as_deref(),
            Some(want.as_str()),
            "{path}"
        );
    }
    // Listing it recorded nothing and sent nothing upstream.
    let errors = e.h.db.recent_errors(100).unwrap().len();
    listed_dry(&e.h).await;
    assert_eq!(e.h.db.recent_errors(100).unwrap().len(), errors);
    assert_eq!(e.backend.calls("dry-acct-one"), 0);

    // A millisecond over 300 s before the reset: still dry (the wait rounds
    // up to 301 s). Exactly 300 s before: the 503 gives a hint instead,
    // and the listings say not dry.
    e.clock
        .advance(reset - e.h.router.now() - Duration::milliseconds(300_001));
    assert_eq!(listed_dry(&e.h).await, (true, Some(want.clone())));
    e.clock.advance(Duration::milliseconds(1));
    assert_eq!(listed_dry(&e.h).await, (false, None));
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(should_retry(&hd), None);
    assert_eq!(hint(&hd), Some((300, 300_000)));

    // Past the reset: not dry.
    e.clock.advance(secs(301));
    assert_eq!(listed_dry(&e.h).await, (false, None));
}

/// 12a''. Not dry, alike on the listings and the 503: one target with no
///        known reset (it may serve at any moment), or one ready account.
#[tokio::test]
async fn the_listings_are_not_dry_when_a_target_is_unknown_or_ready() {
    // One exhaustion with no known reset beside one with a reset 20 min out.
    let e = env(&[("dry-acct-one", ""), ("dry-acct-two", "")]);
    let reset = e.h.router.now() + Duration::minutes(20);
    exhaust(&e.h, "dry-acct-one", Some(reset));
    exhaust(&e.h, "dry-acct-two", None);
    assert_eq!(listed_dry(&e.h).await, (false, None));
    for (path, body) in chat_requests(ALIAS) {
        assert_eq!(told_until(&e.h, path, body).await, None, "{path}");
    }

    // One ready account beside one exhausted for 20 min.
    let e = env(&[("dry-acct-one", ""), ("ready-acct", "")]);
    exhaust(&e.h, "dry-acct-one", Some(reset));
    assert_eq!(listed_dry(&e.h).await, (false, None));
    let (st, _, models) = e.h.get("/v1/capabilities").await;
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&models).unwrap();
    let m = v["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == MODEL)
        .unwrap();
    assert_eq!(m["available"], true, "{m}");
}

/// 12a'''. The listings match the 503 on an API route the pool refuses
///         (no lock, an open breaker): with a 600 s breaker both name its
///         end and every chat dialect's every-target-failed 503 says not
///         to retry; 300 s before that end, and with a 60 s breaker, both
///         say not dry and the 503 gives the hint.
#[tokio::test]
async fn the_listings_match_the_503_on_a_pool_refused_api_route() {
    for cooldown in [600, 60] {
        let extra =
            format!("[api_providers.breaker]\nfailure_threshold = 1\ncooldown_secs = {cooldown}");
        let (h, clock) = api_env(&[("p", UNREACHABLE, &extra)]);
        let cfg = h.state.config.current();
        h.state
            .pool
            .record_failure(cfg.api_provider("p").unwrap(), MODEL);
        let end = h.state.pool.breaker_open_until("p", MODEL).unwrap();
        if cooldown == 60 {
            assert_eq!(listed_dry(&h).await, (false, None));
            let (st, hd, body) = ask(&h).await;
            assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert_eq!(should_retry(&hd), None, "{body}");
            assert_eq!(hint(&hd), Some((60, 60_000)), "{body}");
            continue;
        }
        let want = named_time(end);
        assert_eq!(listed_dry(&h).await, (true, Some(want.clone())));
        for (path, body) in chat_requests(MODEL) {
            // No API provider here takes compaction: its 503 has no time.
            if path == "/v1/responses/compact" {
                continue;
            }
            assert_eq!(
                told_until(&h, path, body).await.as_deref(),
                Some(want.as_str()),
                "{path}"
            );
        }
        // Exactly 300 s before the breaker ends: not dry, and a hint.
        clock.advance(end - h.router.now() - secs(300));
        assert_eq!(listed_dry(&h).await, (false, None));
        let (st, hd, body) = ask(&h).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(should_retry(&hd), None, "{body}");
        assert_eq!(hint(&hd), Some((300, 300_000)), "{body}");
    }
}

/// 12b. The pool runs dry during the request (the only account answers out
///      of quota until 20 minutes out): on every chat dialect but
///      compaction (no Claude Code account takes it), the every-target-
///      failed 503 says not to retry too, keeps its wording and ledger
///      kind, and names the reset. Its error type is `api_error` on
///      `/v1/messages`, else `overloaded_error`.
#[tokio::test]
async fn a_pool_that_runs_dry_mid_request_says_not_to_retry() {
    for (path, body) in chat_requests(ALIAS) {
        if path == "/v1/responses/compact" {
            continue;
        }
        let e = env(&[("dry-acct-one", "")]);
        let reset = e.h.router.now() + Duration::minutes(20);
        e.backend
            .set("dry-acct-one", Reply::QuotaExhausted(Some(reset)));
        let (st, hd, b) = e.h.post(path, body.clone()).await;
        let text = String::from_utf8_lossy(&b).to_string();
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{path}: {text}");
        assert_eq!(should_retry(&hd).as_deref(), Some("false"), "{path}");
        assert_eq!(hint(&hd), None, "{path}");
        // Dry or not, the every-target-failed 503 names what the ledger
        // row does.
        assert_eq!(
            router_error(&hd).as_deref(),
            Some("all_targets_failed"),
            "{path}"
        );
        let kind = if path == "/v1/messages" {
            "api_error"
        } else {
            "overloaded_error"
        };
        assert!(
            text.contains(&format!("\"type\":\"{kind}\"")),
            "{path}: {text}"
        );
        // Only the model asked for and the time: never the last error,
        // which names the account (the ledger keeps it).
        assert_eq!(
            error_message(&text),
            format!(
                "no capacity for `{ALIAS}` until {}: every target failed",
                named_time(reset)
            ),
            "{path}"
        );
        for private in [MODEL, "dry-acct", "acct:", "claude_code", "last error"] {
            assert!(!text.contains(private), "{path} leaked `{private}`: {text}");
        }
        assert_eq!(last_kind(&e.h), "all_targets_failed", "{path}");
        // The next request is the plan-time one, dry alike.
        let (st, hd, b) = e.h.post(path, body).await;
        let text = String::from_utf8_lossy(&b).to_string();
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{path}: {text}");
        assert!(text.contains("no capacity for"), "{path}: {text}");
        assert!(
            text.contains(&format!("\"type\":\"{kind}\"")),
            "{path}: {text}"
        );
        assert_eq!(should_retry(&hd).as_deref(), Some("false"), "{path}");
        assert_eq!(hint(&hd), None, "{path}");
        assert_eq!(router_error(&hd).as_deref(), Some("no_capacity"), "{path}");
        assert!(text.contains(&named_time(reset)), "{path}: {text}");
        assert_eq!(e.backend.calls("dry-acct-one"), 1, "{path}");
    }
}

/// 12c. A reset two minutes out is within the cap: the usual hint, never
///      `x-should-retry`, and no time in the message.
#[tokio::test]
async fn a_reset_within_the_cap_keeps_the_hint_and_stays_retryable() {
    let e = env(&[("a", ""), ("b", "")]);
    let now = e.h.router.now();
    exhaust(&e.h, "a", Some(now + Duration::minutes(2)));
    exhaust(&e.h, "b", Some(now + Duration::minutes(30)));
    for (path, body) in chat_requests(MODEL) {
        if path == "/v1/responses/compact" {
            continue;
        }
        let (st, hd, b) = e.h.post(path, body).await;
        let text = String::from_utf8_lossy(&b).to_string();
        assert_no_capacity(st, &text);
        assert_eq!(hint(&hd), Some((120, 120_000)), "{path}");
        assert_eq!(should_retry(&hd), None, "{path}");
        assert!(!text.contains(" until "), "{path}: {text}");
    }
}

/// 12d. One account resets 20 minutes out, the other at an unknown time
///      (it may serve at any moment): today's plain 503, neither header.
#[tokio::test]
async fn an_unknown_reset_beside_a_far_one_keeps_todays_503() {
    let e = env(&[("a", ""), ("b", "")]);
    let now = e.h.router.now();
    exhaust(&e.h, "a", Some(now + Duration::minutes(20)));
    exhaust(&e.h, "b", None);
    for (path, body) in chat_requests(MODEL) {
        let (st, hd, b) = e.h.post(path, body).await;
        let text = String::from_utf8_lossy(&b).to_string();
        assert_no_capacity(st, &text);
        assert_eq!(hint(&hd), None, "{path}");
        assert_eq!(should_retry(&hd), None, "{path}");
        assert_eq!(
            error_message(&text),
            format!("no capacity for `{MODEL}`: every tier is exhausted or ineligible"),
            "{path}"
        );
    }
}

/// 12e. One account resets 20 minutes out, the other in 60 s: the earliest
///      wins, so the 60 s hint and no `x-should-retry`.
#[tokio::test]
async fn a_near_reset_beside_a_far_one_sends_the_near_hint() {
    let e = env(&[("a", ""), ("b", "")]);
    let now = e.h.router.now();
    exhaust(&e.h, "a", Some(now + Duration::minutes(20)));
    exhaust(&e.h, "b", Some(now + secs(60)));
    let (st, hd, body) = ask(&e.h).await;
    assert_no_capacity(st, &body);
    assert_eq!(hint(&hd), Some((60, 60_000)));
    assert_eq!(should_retry(&hd), None);
    assert!(!body.contains(" until "), "{body}");
}

// 13. When the pool is not dry, the every-target-failed 503 still ends with
// the last error, but with every name that tells which target failed cut
// out (account ids and labels, provider ids, names and hosts, upstream and
// canonical model ids, `acct:`/`api:` keys, email addresses). The error
// log keeps the last error whole.

const LEAK_ACCOUNT: &str = "leak-acct-7";
const LEAK_LABEL: &str = "Leaky Seat Label";
const LEAK_PROVIDER: &str = "leak-provider";
const LEAK_PROVIDER_NAME: &str = "Leaky Relay";
const LEAK_UPSTREAM_MODEL: &str = "leak-upstream-model";
const LEAK_EMAIL: &str = "owner@leak.example.com";

/// A Responses upstream that fails every call with a `500` whose message
/// names everything about the target it can: the account, the provider,
/// both model ids, their target keys, an email address and its own host.
async fn leaky_upstream() -> String {
    let app = Router::new().fallback(|h: HeaderMap| async move {
        let host = h
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        json_resp(
            500,
            json!({"error": {"type": "server_error", "message": format!(
                "upstream boom: {LEAK_UPSTREAM_MODEL} ({MODEL}) on {LEAK_PROVIDER} \
                 ({LEAK_PROVIDER_NAME}) for {LEAK_LABEL}, acct:{LEAK_ACCOUNT}, \
                 api:{LEAK_PROVIDER}:{LEAK_UPSTREAM_MODEL}, {LEAK_EMAIL} via {host}"
            )}}),
        )
    });
    spawn(app).await
}

/// A disabled Claude Code account [`LEAK_ACCOUNT`] (labelled), then the
/// Responses provider [`LEAK_PROVIDER`] at `url` (named, its upstream model
/// aliased), for [`MODEL`] asked as [`ALIAS`].
fn leaky_env(url: &str) -> Harness {
    let h = Harness::with(
        &format!(
            r#"
            [[accounts]]
            id = "{LEAK_ACCOUNT}"
            provider = "claude_code"
            label = "{LEAK_LABEL}"
            enabled = false

            [[api_providers]]
            id = "{LEAK_PROVIDER}"
            name = "{LEAK_PROVIDER_NAME}"
            dialect = "openai_responses"
            base_url = "{url}"
            model_aliases = {{ "{MODEL}" = "{LEAK_UPSTREAM_MODEL}" }}

            [[models]]
            model = "{MODEL}"
            aliases = ["{ALIAS}"]
            [[models.tiers]]
            strategy = "strict_priority"
            target = {{ kind = "subscription_pool", provider = "claude_code" }}
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["{LEAK_PROVIDER}"] }}
            "#
        ),
        HarnessOpts {
            clock: Some(Arc::new(ManualClock::new(Utc::now()))),
            ..Default::default()
        },
    );
    h.add_key(LEAK_PROVIDER, "sk-test-retry-after-000131");
    h
}

/// 13. On all four chat endpoints, a not-dry every-target-failed 503 keeps
///     its status, error type (`overloaded_error`, `/v1/messages` too) and
///     `last error:` tail, with the upstream's own words, but names no
///     account, provider or model id but the one asked for. The ledger row
///     keeps every name.
#[tokio::test]
async fn the_every_target_failed_tail_names_no_target_on_any_dialect() {
    let url = leaky_upstream().await;
    for (path, body) in chat_requests(ALIAS) {
        let h = leaky_env(&url);
        let (st, hd, b) = h.post(path, body).await;
        let text = String::from_utf8_lossy(&b).to_string();
        assert_all_failed(st, &text);
        assert_eq!(should_retry(&hd), None, "{path}");
        let msg = error_message(&text);
        assert!(
            msg.starts_with("every target failed; last error: "),
            "{path}: {msg}"
        );
        assert!(msg.contains("upstream boom: [redacted]"), "{path}: {msg}");
        assert!(msg.contains("for [redacted],"), "{path}: {msg}");
        for private in [
            MODEL,
            LEAK_ACCOUNT,
            LEAK_LABEL,
            LEAK_PROVIDER,
            LEAK_PROVIDER_NAME,
            LEAK_UPSTREAM_MODEL,
            LEAK_EMAIL,
            "acct:",
            "api:",
            "127.0.0.1",
        ] {
            assert!(!text.contains(private), "{path} leaked `{private}`: {text}");
        }
        let rows = errors(&h);
        let row = rows
            .iter()
            .find(|r| r.kind == "all_targets_failed")
            .unwrap_or_else(|| panic!("{path}: {rows:?}"));
        for kept in [
            LEAK_PROVIDER,
            LEAK_UPSTREAM_MODEL,
            LEAK_LABEL,
            &format!("acct:{LEAK_ACCOUNT}"),
        ] {
            assert!(row.message.contains(kept), "{path}: {row:?}");
        }
    }
}
