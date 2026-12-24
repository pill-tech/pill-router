//! Requests the router's own shutdown cuts (it stops the harnesses at the end
//! of a drain: see `pill_router_core::shutdown`) are no failure of the
//! upstream: one local `shutdown_cut` row naming no target, no lock, streak,
//! breaker or unbind, and no failover in the exiting process. A
//! non-streaming client, which got no byte yet, is answered a retryable
//! `503`. While the process is stopping (a stop signal reached it), a harness
//! that dies counts the same; a real upstream error keeps its verdict. The
//! same harness failure with no shutdown keeps today's upstream verdict and
//! failover.

mod common;

use async_trait::async_trait;
use common::*;
use futures::StreamExt;
use pill_router_core::AccountConfig;
use pill_router_core::routing::LockKind;
use pill_router_core::shutdown::{
    HARNESS_SHUTDOWN_MSG, SHUTDOWN_CUT_KIND, SHUTDOWN_CUT_MSG, ShutdownFlag,
};
use pill_router_core::usage::ErrorProvenance;
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ErrorKind, ExecContext, ExecError, StreamEvent,
    SubscriptionBackend,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, OnceLock};

const OPUS: &str = "claude-opus-5-5";
const SESSION: &str = "sess-shutdown-cut";
/// What a harness the router did not stop fails its calls with.
const HARNESS_EXITED: &str = "harness exited";

/// A harness backend: `acct-1` streams one delta, then its harness goes
/// away. With `shutdown` the router stops it to exit (the shutdown mark is
/// set first, as `HarnessManager::shutdown` does); otherwise it just exits.
/// Any other account answers cleanly. Every call's account is logged.
struct CutHarness {
    shutdown: bool,
    /// The harness goes away before any output (the turn fails to start).
    before_output: bool,
    /// A stop reaches the process (the mark is set, the router has not
    /// stopped its harnesses), then the turn fails with this text.
    stopping: Option<&'static str>,
    flag: Arc<OnceLock<ShutdownFlag>>,
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl SubscriptionBackend for CutHarness {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.calls.lock().unwrap().push(account.id.clone());
        let start = Ok(StreamEvent::MessageStart {
            id: None,
            model: None,
        });
        let delta = |t: &str| Ok(StreamEvent::TextDelta { text: t.into() });
        if account.id != "acct-1" {
            let evs: Vec<Result<StreamEvent, ExecError>> = vec![
                start,
                delta("whole"),
                Ok(StreamEvent::Stop {
                    reason: "end_turn".into(),
                }),
            ];
            return Ok(futures::stream::iter(evs).boxed());
        }
        if self.before_output {
            self.flag.get().expect("flag wired").set();
            return Err(ExecError::Transient(HARNESS_SHUTDOWN_MSG.into()));
        }
        let (shutdown, stopping, flag) = (self.shutdown, self.stopping, self.flag.clone());
        let head = futures::stream::iter(vec![start, delta("half")]);
        let cut = futures::stream::once(async move {
            let message = if let Some(m) = stopping {
                flag.get().expect("flag wired").mark_stopping();
                m
            } else if shutdown {
                flag.get().expect("flag wired").set();
                HARNESS_SHUTDOWN_MSG
            } else {
                HARNESS_EXITED
            };
            // How the ACP backend maps a harness turn error.
            Ok(StreamEvent::Error {
                kind: ErrorKind::Transient,
                message: message.into(),
            })
        });
        Ok(head.chain(cut).boxed())
    }
}

fn harness(shutdown: bool) -> (Harness, Arc<Mutex<Vec<String>>>) {
    harness_with(shutdown, false, 2)
}

/// [`harness`] where a stop reaches the process mid-turn and the turn then
/// fails with `message`.
fn harness_stopping(message: &'static str) -> (Harness, Arc<Mutex<Vec<String>>>) {
    let (h, calls, _) = build(false, false, Some(message), 2);
    (h, calls)
}

/// [`harness`], `before_output` as [`CutHarness`] says, with `accounts`
/// accounts (`acct-1`, then `acct-2`).
fn harness_with(
    shutdown: bool,
    before_output: bool,
    accounts: usize,
) -> (Harness, Arc<Mutex<Vec<String>>>) {
    let (h, calls, _) = build(shutdown, before_output, None, accounts);
    (h, calls)
}

fn build(
    shutdown: bool,
    before_output: bool,
    stopping: Option<&'static str>,
    accounts: usize,
) -> (Harness, Arc<Mutex<Vec<String>>>, ShutdownFlag) {
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    let flag: Arc<OnceLock<ShutdownFlag>> = Arc::default();
    let mut toml = String::new();
    for n in 1..=accounts {
        toml.push_str(&format!(
            "[[accounts]]\nid = \"acct-{n}\"\nprovider = \"claude_code\"\n"
        ));
    }
    toml.push_str(
        r#"
        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "claude_code" }
    "#,
    );
    let h = Harness::with(
        &toml,
        HarnessOpts {
            backend: Some(Arc::new(CutHarness {
                shutdown,
                before_output,
                stopping,
                flag: flag.clone(),
                calls: calls.clone(),
            })),
            clock: None,
        },
    );
    flag.set(h.state.shutdown.clone()).unwrap();
    let shutdown = h.state.shutdown.clone();
    (h, calls, shutdown)
}

fn chat_req(stream: bool) -> Value {
    json!({"model": OPUS, "stream": stream, "messages": [{"role": "user", "content": "hi"}]})
}

fn text(body: &[u8]) -> String {
    String::from_utf8_lossy(body).into_owned()
}

fn calls_of(calls: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    calls.lock().unwrap().clone()
}

fn bound(h: &Harness) -> Option<String> {
    h.router
        .affinity()
        .peek(OPUS, SESSION, h.router.now(), chrono::Duration::hours(1))
}

/// No lock, streak or breaker verdict on `acct-1`.
fn assert_no_blame(h: &Harness) {
    let now = h.router.now();
    assert!(h.router.locks().get("acct:acct-1", now).is_none());
    assert_eq!(h.router.locks().transient_streak("acct:acct-1"), 0);
}

/// Exactly one error row: the local, target-free shutdown cut.
fn assert_one_shutdown_row(h: &Harness) {
    assert_one_cut_row(h, HARNESS_SHUTDOWN_MSG);
}

/// Exactly one error row: a local, target-free shutdown cut saying `msg`.
fn assert_one_cut_row(h: &Harness, msg: &str) {
    let rows = h.db.recent_errors(10).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let r = &rows[0];
    assert_eq!(r.provenance, ErrorProvenance::Local, "{r:?}");
    assert_eq!(r.kind, SHUTDOWN_CUT_KIND, "{r:?}");
    assert_eq!(r.target, None, "{r:?}");
    assert_eq!(r.status, None, "{r:?}");
    assert!(r.message.contains(msg), "{r:?}");
}

#[tokio::test]
async fn non_stream_reply_cut_by_shutdown_is_a_local_503_without_failover() {
    let (h, calls) = harness(true);
    let (s, headers, body) = h
        .post_with(
            "/v1/chat/completions",
            chat_req(false),
            &[("x-session-id", SESSION)],
        )
        .await;
    let out = text(&body);
    assert_eq!(s, 503, "{out}");
    assert_eq!(headers["retry-after"], "1");
    assert_eq!(headers["connection"], "close");
    assert!(out.contains(SHUTDOWN_CUT_MSG), "{out}");
    assert!(!out.contains("half"), "{out}");
    // Never failed over to the healthy account in the exiting process.
    assert_eq!(calls_of(&calls), ["acct-1"]);
    assert_one_shutdown_row(&h);
    assert_no_blame(&h);
}

#[tokio::test]
async fn streamed_reply_cut_by_shutdown_after_commit_blames_no_target() {
    let (h, calls) = harness(true);
    let (s, _, body) = h
        .post_with(
            "/v1/chat/completions",
            chat_req(true),
            &[("x-session-id", SESSION)],
        )
        .await;
    let out = text(&body);
    // Committed: the client already has its bytes, and the stream stays cut.
    assert_eq!(s, 200, "{out}");
    assert!(out.contains("half"), "{out}");
    assert!(!out.contains("[DONE]"), "{out}");
    assert_eq!(calls_of(&calls), ["acct-1"]);
    assert_one_shutdown_row(&h);
    assert_no_blame(&h);
    // The session stays where it was: no unbind.
    assert_eq!(bound(&h).as_deref(), Some("acct:acct-1"));
}

/// A cut reply that recorded its row but is still being sent as the process
/// exits: the exit's own recording leaves it at that one row.
#[tokio::test]
async fn a_cut_reply_still_being_sent_at_the_exit_keeps_its_one_row() {
    let (h, _) = harness(true);
    let req = axum::http::Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(chat_req(true).to_string()))
        .unwrap();
    let resp = tower::ServiceExt::oneshot(h.app.clone(), req)
        .await
        .unwrap();
    let mut body = resp.into_body();
    // Read only until the row is there, never to the end of the stream.
    while h.db.recent_errors(10).unwrap().is_empty() {
        http_body_util::BodyExt::frame(&mut body)
            .await
            .expect("the stream ended without a row")
            .unwrap();
    }
    assert_eq!(h.state.inflight.count(), 1, "the reply is still running");
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    h.state.record_cut_requests(until).await;
    assert_one_shutdown_row(&h);
    drop(body);
    assert_eq!(h.state.inflight.count(), 0);
}

/// The turn fails to start because the shutdown stopped its harness: the
/// shutdown's 503, with no other account tried and, when none is left,
/// never an all-targets-failed answer.
#[tokio::test]
async fn a_turn_cut_before_output_is_the_shutdown_503() {
    for accounts in [1, 2] {
        check_cut_before_output(accounts).await;
    }
}

async fn check_cut_before_output(accounts: usize) {
    let (h, calls) = harness_with(true, true, accounts);
    let (s, headers, body) = h.post("/v1/chat/completions", chat_req(false)).await;
    let out = text(&body);
    assert_eq!(s, 503, "{out}");
    assert_eq!(headers["retry-after"], "1");
    assert!(out.contains(SHUTDOWN_CUT_MSG), "{out}");
    assert_eq!(calls_of(&calls), ["acct-1"]);
    assert_one_shutdown_row(&h);
    assert_no_blame(&h);
}

#[tokio::test]
async fn nothing_is_attempted_once_the_shutdown_began() {
    let (h, calls) = harness(true);
    h.state.shutdown.set();
    let (s, headers, body) = h.post("/v1/chat/completions", chat_req(false)).await;
    assert_eq!(s, 503, "{}", text(&body));
    assert_eq!(headers["retry-after"], "1");
    assert!(calls_of(&calls).is_empty());
    assert!(h.db.recent_errors(10).unwrap().is_empty());
}

/// Regression: a harness that exits on its own (no shutdown) keeps today's
/// upstream verdict, and the non-streaming request fails over.
#[tokio::test]
async fn harness_exit_without_shutdown_keeps_the_upstream_verdict() {
    let (h, calls) = harness(false);
    let (s, _, body) = h
        .post_with(
            "/v1/chat/completions",
            chat_req(false),
            &[("x-session-id", SESSION)],
        )
        .await;
    let out = text(&body);
    assert_eq!(s, 200, "{out}");
    assert!(out.contains("whole"), "{out}");
    assert_eq!(calls_of(&calls), ["acct-1", "acct-2"]);
    let rows = h.db.recent_errors(10).unwrap();
    assert!(
        rows.iter()
            .any(|r| r.provenance == ErrorProvenance::Upstream
                && r.kind == "mid_stream_error"
                && r.target.as_deref() == Some("acct:acct-1")
                && r.message == HARNESS_EXITED),
        "{rows:?}"
    );
    assert!(rows.iter().all(|r| r.kind != SHUTDOWN_CUT_KIND), "{rows:?}");
    assert!(
        h.router
            .locks()
            .get("acct:acct-1", h.router.now())
            .is_some_and(|l| l.kind == LockKind::Transient)
    );
    assert_eq!(bound(&h).as_deref(), Some("acct:acct-2"));
}

/// A service stop signals the router and its harnesses together: a harness
/// that dies while the process is stopping (before the router stops its
/// harnesses itself) is the router's shutdown too.
#[tokio::test]
async fn a_harness_death_while_stopping_is_a_local_503_without_failover() {
    let (h, calls) = harness_stopping(HARNESS_EXITED);
    let (s, headers, body) = h
        .post_with(
            "/v1/chat/completions",
            chat_req(false),
            &[("x-session-id", SESSION)],
        )
        .await;
    let out = text(&body);
    assert_eq!(s, 503, "{out}");
    assert_eq!(headers["retry-after"], "1");
    assert_eq!(calls_of(&calls), ["acct-1"]);
    assert_one_cut_row(&h, HARNESS_EXITED);
    assert_no_blame(&h);
    // Stopping never refuses work on its own.
    assert!(!h.state.shutdown.is_set());
}

/// While stopping, a real upstream error keeps its verdict and its failover.
#[tokio::test]
async fn a_real_upstream_error_while_stopping_keeps_its_verdict() {
    let (h, calls) = harness_stopping("upstream overloaded");
    let (s, _, body) = h
        .post_with(
            "/v1/chat/completions",
            chat_req(false),
            &[("x-session-id", SESSION)],
        )
        .await;
    let out = text(&body);
    assert_eq!(s, 200, "{out}");
    assert!(out.contains("whole"), "{out}");
    assert_eq!(calls_of(&calls), ["acct-1", "acct-2"]);
    let rows = h.db.recent_errors(10).unwrap();
    assert!(
        rows.iter()
            .any(|r| r.provenance == ErrorProvenance::Upstream
                && r.kind == "mid_stream_error"
                && r.target.as_deref() == Some("acct:acct-1")),
        "{rows:?}"
    );
    assert!(rows.iter().all(|r| r.kind != SHUTDOWN_CUT_KIND), "{rows:?}");
    assert!(
        h.router
            .locks()
            .get("acct:acct-1", h.router.now())
            .is_some_and(|l| l.kind == LockKind::Transient)
    );
}

/// While the process is stopping, an HTTP upstream's failure keeps its own
/// verdict even when its text reads like a harness death: the stopping rule
/// is for harness attempts only, never for an upstream's words.
#[tokio::test]
async fn an_http_failure_while_stopping_keeps_its_verdict_whatever_it_says() {
    for said in ["upstream harness exited", "write: broken pipe"] {
        let (ra, rb) = (Recorder::default(), Recorder::default());
        let a = {
            let ra = ra.clone();
            spawn(axum::Router::new().route(
                "/v1/chat/completions",
                axum::routing::post(move |h: axum::http::HeaderMap, b: axum::body::Bytes| {
                    let ra = ra.clone();
                    async move {
                        ra.record(&h, &b);
                        json_resp(502, json!({"error": {"message": said}}))
                    }
                }),
            ))
            .await
        };
        let b = {
            let rb = rb.clone();
            spawn(axum::Router::new().route(
                "/v1/chat/completions",
                axum::routing::post(move |h: axum::http::HeaderMap, b: axum::body::Bytes| {
                    let rb = rb.clone();
                    async move {
                        rb.record(&h, &b);
                        json_resp(
                            200,
                            json!({"id": "c1", "object": "chat.completion", "model": "gpt-x",
                                    "choices": [{"index": 0, "finish_reason": "stop",
                                        "message": {"role": "assistant", "content": "whole"}}],
                                    "usage": {"prompt_tokens": 1, "completion_tokens": 1}}),
                        )
                    }
                }),
            ))
            .await
        };
        let h = Harness::new(&format!(
            r#"
            [[api_providers]]
            id = "a"
            dialect = "openai_chat"
            base_url = "{a}/v1"
            [[api_providers]]
            id = "b"
            dialect = "openai_chat"
            base_url = "{b}/v1"
            [[models]]
            model = "gpt-x"
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["a"] }}
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["b"] }}
            "#
        ));
        h.state.shutdown.mark_stopping();
        let (s, _, body) = h
            .post(
                "/v1/chat/completions",
                json!({"model": "gpt-x", "stream": false,
                    "messages": [{"role": "user", "content": "hi"}]}),
            )
            .await;
        let out = text(&body);
        assert_eq!(s, 200, "{said}: {out}");
        assert!(out.contains("whole"), "{said}: {out}");
        assert!(ra.count() >= 1 && rb.count() == 1, "{said}");
        let rows = h.db.recent_errors(10).unwrap();
        assert!(
            rows.iter()
                .any(|r| r.provenance == ErrorProvenance::Upstream
                    && r.target.as_deref().is_some_and(|t| t.contains(":a"))),
            "{said}: {rows:?}"
        );
        assert!(
            rows.iter().all(|r| r.kind != SHUTDOWN_CUT_KIND),
            "{said}: {rows:?}"
        );
    }
}
