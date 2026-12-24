//! `/v1/images/generations` while the router shuts down (the marks of
//! `pill_router_core::shutdown`; `shutdown_cut.rs` has the chat side). A
//! harness attempt the shutdown cuts is one local `shutdown_cut` row naming no
//! target, blames nobody, and nothing further starts in the exiting process:
//! the client gets the retryable `503`. Images already received are served.
//! An HTTP generation in flight is left alone, and its failure stays its own.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use common::*;
use futures::StreamExt;
use pill_router_core::AccountConfig;
use pill_router_core::routing::{HarnessRejection, LockKind, api_model_key};
use pill_router_core::shutdown::{HARNESS_SHUTDOWN_MSG, SHUTDOWN_CUT_KIND, SHUTDOWN_CUT_MSG};
use pill_router_core::usage::{ErrorEvent, ErrorProvenance};
use pill_router_proxy::{
    BreakerState, CanonicalRequest, CanonicalStream, CreditWarningKind, ErrorKind, ExecContext,
    ExecError, ProxyState, StreamEvent, SubscriptionBackend, Transport,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const MODEL: &str = "img-x";
/// The image `ag-1` sends, and the one every other target answers with.
const FIRST: &str = "RklSU1Q=";
const OTHER: &str = "T1RIRVI=";
/// What a harness the router did not stop fails its calls with.
const HARNESS_EXITED: &str = "harness exited";
/// The subscription tier in [`config`].
const HARNESS: &str = "harness";

type Events = Vec<Result<StreamEvent, ExecError>>;
/// The router under test, filled in once it is built.
type Slot = Arc<OnceLock<ProxyState>>;
/// The target a request's entry named at each harness call.
type Targets = Arc<Mutex<Vec<Option<(String, Transport)>>>>;

/// What reaches the process while an attempt runs.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mark {
    None,
    /// A stop signal; the router has not stopped its harnesses.
    Stopping,
    /// The router stops its harnesses.
    Cut,
}

impl Mark {
    fn set(self, state: &ProxyState) {
        match self {
            Mark::None => {}
            Mark::Stopping => state.shutdown.mark_stopping(),
            Mark::Cut => state.shutdown.set(),
        }
    }
}

/// `ag-1`'s one turn: `before`, then `mark`, then `end` (`Err`: the turn
/// never starts).
#[derive(Clone)]
struct Turn {
    before: Vec<StreamEvent>,
    mark: Mark,
    /// The exit records the requests still running before the turn ends.
    exit_records: bool,
    end: Result<Events, ExecError>,
}

fn turn(before: Vec<StreamEvent>, mark: Mark, end: Result<Events, ExecError>) -> Turn {
    Turn {
        before,
        mark,
        exit_records: false,
        end,
    }
}

fn image(data: &str) -> StreamEvent {
    StreamEvent::ImageOutput {
        media_type: "image/png".into(),
        data: data.into(),
    }
}

fn text() -> StreamEvent {
    StreamEvent::TextDelta {
        text: "drawing".into(),
    }
}

fn stop(reason: &str) -> StreamEvent {
    StreamEvent::Stop {
        reason: reason.into(),
    }
}

/// How the ACP backend maps a harness turn error.
fn failed(message: &str) -> Result<StreamEvent, ExecError> {
    Ok(StreamEvent::Error {
        kind: ErrorKind::Transient,
        message: message.into(),
    })
}

fn transient(message: &str) -> ExecError {
    ExecError::Transient(message.into())
}

/// An image harness: `ag-1` runs `turn`, any other account answers with an
/// image. Every call's account is logged, with the target the request's
/// entry names meanwhile.
struct ImageHarness {
    turn: Turn,
    state: Slot,
    calls: Arc<Mutex<Vec<String>>>,
    targets: Targets,
}

#[async_trait]
impl SubscriptionBackend for ImageHarness {
    async fn execute(
        &self,
        _account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        panic!("an image request ran as chat");
    }

    async fn execute_images(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        let state = self.state.get().expect("router wired").clone();
        self.calls.lock().unwrap().push(account.id.clone());
        for r in state.inflight.running() {
            self.targets.lock().unwrap().push(r.target());
        }
        if account.id != "ag-1" {
            let evs: Events = vec![Ok(image(OTHER)), Ok(stop("end_turn"))];
            return Ok(futures::stream::iter(evs).boxed());
        }
        let t = self.turn.clone();
        let end = match t.end {
            Ok(evs) => evs,
            Err(e) => {
                t.mark.set(&state);
                return Err(e);
            }
        };
        let head = futures::stream::iter(t.before.into_iter().map(Ok).collect::<Events>());
        let tail = futures::stream::once(async move {
            t.mark.set(&state);
            if t.exit_records {
                let until = tokio::time::Instant::now() + Duration::from_secs(5);
                state.record_cut_requests(until).await;
            }
            futures::stream::iter(end)
        })
        .flatten();
        Ok(head.chain(tail).boxed())
    }
}

/// One answer of an HTTP provider: it waits, sets the mark, then answers.
#[derive(Clone)]
struct Answer {
    delay: Duration,
    mark: Mark,
    status: u16,
    body: Value,
}

fn answer(mark: Mark, status: u16, body: Value) -> Answer {
    Answer {
        delay: Duration::ZERO,
        mark,
        status,
        body,
    }
}

fn http_image() -> Value {
    json!({"created": 1, "data": [{"b64_json": OTHER}]})
}

fn http_error(message: &str) -> Value {
    json!({"error": {"message": message}})
}

/// An OpenAI-style image provider that counts its calls.
async fn provider(state: &Slot, a: Answer) -> (String, Recorder) {
    let rec = Recorder::default();
    let (state, seen) = (state.clone(), rec.clone());
    let base = spawn(Router::new().route(
        "/images/generations",
        post(move |h: HeaderMap, b: Bytes| {
            let (state, seen, a) = (state.clone(), seen.clone(), a.clone());
            async move {
                seen.record(&h, &b);
                tokio::time::sleep(a.delay).await;
                a.mark.set(state.get().expect("router wired"));
                json_resp(a.status, a.body)
            }
        }),
    ))
    .await;
    (base, rec)
}

struct Rig {
    h: Harness,
    calls: Arc<Mutex<Vec<String>>>,
    targets: Targets,
    /// The calls of provider `pa`, then of `pb`.
    pa: Recorder,
    pb: Recorder,
}

impl Rig {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn rows(&self) -> Vec<ErrorEvent> {
        self.h.db.recent_errors(100).unwrap()
    }

    /// Requests recorded as served by (or burnt on) `target`.
    fn usage(&self, target: &str) -> u64 {
        self.h
            .db
            .usage_since(chrono::Utc::now() - chrono::Duration::hours(2))
            .unwrap()
            .iter()
            .filter(|u| u.target == target)
            .map(|u| u.requests)
            .sum()
    }

    /// What the account health of `ag-1` learnt: each attempt's success.
    fn outcomes(&self) -> Vec<bool> {
        let health = self.h.router.health();
        health.outcomes("ag-1").iter().map(|a| a.ok).collect()
    }

    async fn generate(&self) -> (StatusCode, HeaderMap, Value) {
        let body = json!({"model": MODEL, "prompt": "a lighthouse"});
        let (s, h, b) = tokio::time::timeout(
            Duration::from_secs(30),
            self.h.post("/v1/images/generations", body),
        )
        .await
        .expect("the image request must end");
        (s, h, serde_json::from_slice(&b).expect("a JSON answer"))
    }

    /// The shutdown's answer, whatever else went on.
    async fn generate_cut(&self, name: &str) {
        let (s, h, v) = self.generate().await;
        assert_eq!(s, 503, "{name}: {v}");
        assert_eq!(h["retry-after"], "1", "{name}");
        assert_eq!(h["connection"], "close", "{name}");
        assert_eq!(v["error"]["message"], SHUTDOWN_CUT_MSG, "{name}: {v}");
    }

    /// No lock on any target, account or model, and no streak.
    fn assert_no_blame(&self, name: &str) {
        let (locks, now) = (self.h.router.locks(), self.h.router.now());
        assert!(locks.snapshot_prefix("", now).is_empty(), "{name}");
        assert_eq!(locks.transient_streak("acct:ag-1"), 0, "{name}");
    }

    /// Exactly one row: the local, target-free shutdown cut saying `msg`.
    fn assert_one_cut_row(&self, name: &str, msg: &str) {
        let rows = self.rows();
        assert_eq!(rows.len(), 1, "{name}: {rows:?}");
        let r = &rows[0];
        assert_eq!(r.provenance, ErrorProvenance::Local, "{name}: {r:?}");
        assert_eq!(r.kind, SHUTDOWN_CUT_KIND, "{name}: {r:?}");
        assert_eq!(r.model.as_deref(), Some(MODEL), "{name}: {r:?}");
        assert_eq!((&r.target, r.status), (&None, None), "{name}: {r:?}");
        assert!(r.message.contains(msg), "{name}: {r:?}");
    }

    /// Exactly one row: the failure of `target`, as with no shutdown.
    fn assert_one_upstream_row(&self, name: &str, target: &str, status: Option<u16>) {
        let rows = self.rows();
        assert_eq!(rows.len(), 1, "{name}: {rows:?}");
        let r = &rows[0];
        assert_eq!(r.provenance, ErrorProvenance::Upstream, "{name}: {r:?}");
        assert_eq!(r.kind, "image_generation", "{name}: {r:?}");
        assert_eq!(r.target.as_deref(), Some(target), "{name}: {r:?}");
        assert_eq!(r.status, status, "{name}: {r:?}");
    }
}

/// Accounts `ag-1` then `ag-2` in the [`HARNESS`] tier, providers `pa` and
/// `pb` in tiers of their own, in the order of `tiers`. One failure opens a
/// provider's breaker.
async fn rig(deadline: u64, tiers: &[&str], turn: Turn, pa: Answer, pb: Answer) -> Rig {
    let state = Slot::default();
    let ((a, pa), (b, pb)) = (provider(&state, pa).await, provider(&state, pb).await);
    let mut toml = format!("[server]\nfirst_output_deadline_secs = {deadline}\n");
    for id in ["ag-1", "ag-2"] {
        toml.push_str(&format!(
            "[[accounts]]\nid = \"{id}\"\nprovider = \"antigravity\"\n"
        ));
    }
    for (id, base) in [("pa", a), ("pb", b)] {
        toml.push_str(&format!(
            "[[api_providers]]\nid = \"{id}\"\ndialect = \"openai_chat\"\nbase_url = \"{base}\"\n\
             breaker = {{ failure_threshold = 1 }}\n"
        ));
    }
    toml.push_str(&format!(
        "[[models]]\nmodel = \"{MODEL}\"\nimage_generation = true\n"
    ));
    for tier in tiers {
        let target = if *tier == HARNESS {
            "{ kind = \"subscription_pool\", provider = \"antigravity\" }".to_string()
        } else {
            format!("{{ kind = \"api_provider_pool\", providers = [\"{tier}\"] }}")
        };
        toml.push_str(&format!(
            "[[models.tiers]]\nstrategy = \"strict_priority\"\ntarget = {target}\n"
        ));
    }
    let backend = Arc::new(ImageHarness {
        turn,
        state: state.clone(),
        calls: Arc::default(),
        targets: Arc::default(),
    });
    let (calls, targets) = (backend.calls.clone(), backend.targets.clone());
    let h = Harness::with(
        &toml,
        HarnessOpts {
            backend: Some(backend),
            clock: None,
        },
    );
    assert!(state.set(h.state.clone()).is_ok());
    Rig {
        h,
        calls,
        targets,
        pa,
        pb,
    }
}

/// `turn` on `ag-1`, with `ag-2` and then provider `pa` behind it.
async fn harness_rig(turn: Turn) -> Rig {
    let ok = || answer(Mark::None, 200, http_image());
    rig(0, &[HARNESS, "pa"], turn, ok(), ok()).await
}

/// Providers `pa` then `pb`, then the harness, which would all serve.
async fn http_rig(deadline: u64, tiers: &[&str], pa: Answer) -> Rig {
    let ok = turn(vec![], Mark::None, Ok(vec![Ok(image(FIRST))]));
    rig(
        deadline,
        tiers,
        ok,
        pa,
        answer(Mark::None, 200, http_image()),
    )
    .await
}

/// a, b: every way a harness attempt fails under the shutdown.
#[tokio::test]
async fn a_harness_attempt_the_shutdown_cuts_is_a_local_503_and_the_last() {
    use Mark::{Cut, Stopping};
    let stopped = || Ok(vec![failed(HARNESS_SHUTDOWN_MSG)]);
    let cases = [
        // The router stopped the harness.
        (
            "never starts",
            turn(vec![], Cut, Err(transient(HARNESS_SHUTDOWN_MSG))),
            HARNESS_SHUTDOWN_MSG,
        ),
        (
            "error event",
            turn(vec![text()], Cut, stopped()),
            HARNESS_SHUTDOWN_MSG,
        ),
        (
            "stream error",
            turn(
                vec![text()],
                Cut,
                Ok(vec![Err(transient(HARNESS_SHUTDOWN_MSG))]),
            ),
            HARNESS_SHUTDOWN_MSG,
        ),
        (
            "cancelled",
            turn(vec![text()], Cut, Ok(vec![Ok(stop("cancelled"))])),
            "cancelled",
        ),
        (
            "no image",
            turn(vec![text()], Cut, Ok(vec![Ok(stop("end_turn"))])),
            "no image",
        ),
        ("nothing at all", turn(vec![], Cut, Ok(vec![])), "no image"),
        // Once it did, whatever the attempt says: never a lock.
        (
            "limit, never starts",
            turn(vec![], Cut, Err(ExecError::RateLimited { retry_at: None })),
            "rate limited",
        ),
        (
            "quota in the stream",
            turn(
                vec![],
                Cut,
                Ok(vec![Err(ExecError::QuotaExhausted { reset_at: None })]),
            ),
            "quota exhausted",
        ),
        (
            "model refused",
            turn(
                vec![],
                Cut,
                Err(ExecError::ModelUnsupported(
                    "no".into(),
                    HarnessRejection::Rejected,
                )),
            ),
            "model unsupported",
        ),
        // The stop signal took the harness first.
        (
            "stopping, never starts",
            turn(vec![], Stopping, Err(transient(HARNESS_EXITED))),
            HARNESS_EXITED,
        ),
        (
            "stopping, error event",
            turn(vec![text()], Stopping, Ok(vec![failed(HARNESS_EXITED)])),
            HARNESS_EXITED,
        ),
        (
            "stopping, stream error",
            turn(vec![], Stopping, Ok(vec![Err(transient(HARNESS_EXITED))])),
            HARNESS_EXITED,
        ),
    ];
    for (name, turn, msg) in cases {
        let r = harness_rig(turn).await;
        r.generate_cut(name).await;
        assert_eq!(r.calls(), ["ag-1"], "{name}");
        assert_eq!(r.pa.count(), 0, "{name}");
        r.assert_one_cut_row(name, msg);
        r.assert_no_blame(name);
        assert_eq!(r.usage("acct:ag-1"), 0, "{name}");
        assert!(r.outcomes().is_empty(), "{name}");
        // The request ended: the exit has nothing left to record.
        assert_eq!(r.h.state.inflight.count(), 0, "{name}");
    }
}

/// The exit recorded the running request before its harness died: the one
/// mark both share keeps it at that row.
#[tokio::test]
async fn a_request_the_exit_recorded_gets_no_second_row() {
    let mut t = turn(
        vec![text()],
        Mark::Cut,
        Ok(vec![failed(HARNESS_SHUTDOWN_MSG)]),
    );
    t.exit_records = true;
    let r = harness_rig(t).await;
    r.generate_cut("recorded").await;
    assert_eq!(r.calls(), ["ag-1"]);
    r.assert_one_cut_row("recorded", "still running when pill-router");
}

/// c: an image that arrived before the cut is served, and its turn's end
/// blames nobody.
#[tokio::test]
async fn an_image_received_before_the_cut_is_served() {
    use Mark::{Cut, Stopping};
    let cases: [(&str, Mark, Events); 5] = [
        ("error event", Cut, vec![failed(HARNESS_SHUTDOWN_MSG)]),
        (
            "stream error",
            Cut,
            vec![Err(transient(HARNESS_SHUTDOWN_MSG))],
        ),
        (
            "limit",
            Cut,
            vec![Err(ExecError::RateLimited { retry_at: None })],
        ),
        ("just ends", Cut, vec![]),
        ("stopping", Stopping, vec![failed(HARNESS_EXITED)]),
    ];
    for (name, mark, end) in cases {
        let r = harness_rig(turn(vec![image(FIRST)], mark, Ok(end))).await;
        let (s, _, v) = r.generate().await;
        assert_eq!(s, 200, "{name}: {v}");
        assert_eq!(v["data"].as_array().unwrap().len(), 1, "{name}: {v}");
        assert_eq!(v["data"][0]["b64_json"], FIRST, "{name}: {v}");
        assert_eq!(r.calls(), ["ag-1"], "{name}");
        assert_eq!(r.pa.count(), 0, "{name}");
        assert!(r.rows().is_empty(), "{name}: {:?}", r.rows());
        r.assert_no_blame(name);
        assert_eq!(r.usage("acct:ag-1"), 1, "{name}");
        // Only a turn that ended well speaks for the account's health.
        let ended_well = name == "just ends";
        assert_eq!(r.outcomes(), vec![true; usize::from(ended_well)], "{name}");
    }
}

/// d: nothing starts once the shutdown began, whichever target is first.
#[tokio::test]
async fn nothing_is_attempted_once_the_shutdown_began() {
    for tiers in [&[HARNESS, "pa"], &["pa", HARNESS]] {
        let name = format!("{tiers:?}");
        let r = http_rig(0, tiers, answer(Mark::None, 200, http_image())).await;
        r.h.state.shutdown.set();
        r.generate_cut(&name).await;
        assert!(r.calls().is_empty(), "{name}");
        assert_eq!(r.pa.count(), 0, "{name}");
        assert!(r.rows().is_empty(), "{name}: {:?}", r.rows());
    }
}

/// e: an HTTP provider that fails after the shutdown began keeps its own row
/// and verdict. The next target is not tried, and with none left the answer
/// is the same.
#[tokio::test]
async fn an_http_failure_under_the_shutdown_is_the_providers_and_the_last() {
    let cases = [
        ("500", 500, http_error("down"), BreakerState::Open),
        ("429", 429, http_error("slow down"), BreakerState::Closed),
        ("408", 408, http_error("too slow"), BreakerState::Closed),
        ("401", 401, http_error("bad key"), BreakerState::Closed),
        ("402", 402, http_error("no credit"), BreakerState::Open),
        (
            "error in a 200",
            200,
            http_error("boom"),
            BreakerState::Open,
        ),
        ("no image", 200, json!({"data": []}), BreakerState::Closed),
    ];
    for (name, status, body, breaker) in cases {
        for tiers in [&["pa", "pb"][..], &["pa", HARNESS], &["pa"]] {
            let name = format!("{name} {tiers:?}");
            let r = http_rig(0, tiers, answer(Mark::Cut, status, body.clone())).await;
            r.generate_cut(&name).await;
            assert_eq!((r.pa.count(), r.pb.count()), (1, 0), "{name}");
            assert!(r.calls().is_empty(), "{name}");
            r.assert_one_upstream_row(&name, "api:pa", Some(status));
            assert_eq!(r.h.state.pool.breaker_state("pa", MODEL), breaker, "{name}");
            let locked =
                r.h.router
                    .locks()
                    .get(&api_model_key("pa", MODEL), r.h.router.now());
            assert_eq!(locked.is_some(), status == 429, "{name}");
        }
    }
}

/// e: the same between two keys of one provider: the second is never sent
/// and leaves nothing. What the first said about credit is settled as at the
/// request deadline: only a shortfall for this request is kept.
#[tokio::test]
async fn no_next_key_once_the_shutdown_began() {
    let short = "Insufficient USDC credit for the request reservation: \
                 requires 1371669 micro-USDC, available 1151431";
    for (status, said, warning) in [
        (401, "bad key", None),
        (402, "no credit", None),
        (402, short, Some(CreditWarningKind::LowCredit)),
    ] {
        let first = answer(Mark::Cut, status, http_error(said));
        let r = http_rig(0, &["pa", "pb"], first).await;
        r.h.add_key("pa", "sk-shutdown-key-0001");
        r.h.add_key("pa", "sk-shutdown-key-0002");
        r.generate_cut(said).await;
        assert_eq!((r.pa.count(), r.pb.count()), (1, 0), "{said}");
        r.assert_one_upstream_row(said, "api:pa", Some(status));
        let pool = &r.h.state.pool;
        let breaker = pool.breaker_state("pa", MODEL);
        assert_eq!(breaker, BreakerState::Closed, "{said}");
        let warned = pool.credit_warning("pa").map(|w| w.kind);
        assert_eq!(warned, warning, "{said}");
    }
}

/// e: an answer that is about the request itself stays the answer.
#[tokio::test]
async fn an_http_verdict_on_the_request_keeps_its_answer() {
    let refused = json!({"error": {"message": "not this", "code": "content_policy_violation"}});
    for (body, code) in [
        (http_error("bad size"), "invalid_request_error"),
        (refused, "content_policy_violation"),
    ] {
        let r = http_rig(0, &["pa", "pb"], answer(Mark::Cut, 400, body)).await;
        let (s, _, v) = r.generate().await;
        assert_eq!((s.as_u16(), &v["error"]["code"]), (400, &json!(code)));
        assert_eq!(r.pb.count(), 0);
        r.assert_one_upstream_row(code, "api:pa", Some(400));
    }
    // The second image-less answer reaches the cap: its 422 stands.
    let empty = |mark| answer(mark, 200, json!({"data": []}));
    let unused = turn(vec![], Mark::None, Ok(vec![]));
    let r = rig(
        0,
        &["pa", "pb", HARNESS],
        unused,
        empty(Mark::None),
        empty(Mark::Cut),
    )
    .await;
    let (s, _, v) = r.generate().await;
    assert_eq!(s, 422, "{v}");
    assert_eq!(v["error"]["code"], "no_image_generated", "{v}");
    assert!(r.calls().is_empty());
}

/// f: a generation in flight when the shutdown begins is served.
#[tokio::test]
async fn an_http_generation_in_flight_is_served() {
    let r = http_rig(0, &["pa", "pb"], answer(Mark::Cut, 200, http_image())).await;
    let (s, _, v) = r.generate().await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v, http_image());
    assert_eq!((r.pa.count(), r.pb.count()), (1, 0));
    assert!(r.rows().is_empty(), "{:?}", r.rows());
    assert_eq!(r.usage("api:pa"), 1);
}

/// g: a harness that dies with no shutdown, and a real upstream error while
/// the process is only stopping, blame `ag-1` and fail over as ever.
#[tokio::test]
async fn a_failure_the_shutdown_does_not_explain_fails_over() {
    use Mark::{None, Stopping};
    let overloaded = "upstream overloaded";
    let limit = || ExecError::RateLimited {
        retry_at: Option::None,
    };
    let cases = [
        (
            "exited, never starts",
            turn(vec![], None, Err(transient(HARNESS_EXITED))),
            false,
        ),
        (
            "exited, error event",
            turn(vec![text()], None, Ok(vec![failed(HARNESS_EXITED)])),
            false,
        ),
        (
            "exited, stream error",
            turn(vec![], None, Ok(vec![Err(transient(HARNESS_EXITED))])),
            false,
        ),
        (
            "stopping, never starts",
            turn(vec![], Stopping, Err(transient(overloaded))),
            false,
        ),
        (
            "stopping, error event",
            turn(vec![text()], Stopping, Ok(vec![failed(overloaded)])),
            false,
        ),
        (
            "stopping, cancelled",
            turn(vec![], Stopping, Ok(vec![Ok(stop("cancelled"))])),
            false,
        ),
        (
            "stopping, no image",
            turn(vec![], Stopping, Ok(vec![Ok(stop("end_turn"))])),
            false,
        ),
        (
            "stopping, limit",
            turn(vec![], Stopping, Err(limit())),
            true,
        ),
        (
            "stopping, limit in the stream",
            turn(vec![], Stopping, Ok(vec![Err(limit())])),
            true,
        ),
    ];
    for (name, turn, locked) in cases {
        let r = harness_rig(turn).await;
        let (s, _, v) = r.generate().await;
        assert_eq!(s, 200, "{name}: {v}");
        assert_eq!(v["data"][0]["b64_json"], OTHER, "{name}: {v}");
        assert_eq!(r.calls(), ["ag-1", "ag-2"], "{name}");
        assert_eq!(r.pa.count(), 0, "{name}");
        r.assert_one_upstream_row(name, "acct:ag-1", Option::None);
        let lock = r.h.router.locks().get("acct:ag-1", r.h.router.now());
        assert_eq!(
            lock.map(|l| l.kind),
            locked.then_some(LockKind::Transient),
            "{name}"
        );
    }
}

/// Neither a reply the caller did not read in time nor a policy refusal is
/// the shutdown's, even under it.
#[tokio::test]
async fn a_stalled_caller_and_a_refusal_keep_their_answers_under_the_shutdown() {
    let stalled = StreamEvent::Error {
        kind: ErrorKind::CallerStalled,
        message: "the reply was not read in time".into(),
    };
    let r = harness_rig(turn(vec![], Mark::Cut, Ok(vec![Ok(stalled)]))).await;
    let (s, _, v) = r.generate().await;
    assert_eq!(s, 502, "{v}");
    assert_eq!(r.calls(), ["ag-1"]);
    assert!(r.rows().is_empty(), "{:?}", r.rows());

    let end = vec![Ok(stop("refusal")), failed(HARNESS_SHUTDOWN_MSG)];
    let r = harness_rig(turn(vec![], Mark::Cut, Ok(end))).await;
    let (s, _, v) = r.generate().await;
    assert_eq!(s, 400, "{v}");
    assert_eq!(v["error"]["code"], "content_policy_violation", "{v}");
    assert_eq!(r.calls(), ["ag-1"]);
    r.assert_one_upstream_row("refusal", "acct:ag-1", None);
}

/// h: the shutdown began and the request deadline passed: the shutdown's
/// answer, never the 504, with or without a target left.
#[tokio::test]
async fn the_shutdown_answer_wins_over_the_deadline() {
    for tiers in [&["pa", "pb"][..], &["pa", HARNESS], &["pa"]] {
        let name = format!("{tiers:?}");
        let mut slow = answer(Mark::Cut, 500, http_error("down"));
        slow.delay = Duration::from_millis(1200);
        let r = http_rig(1, tiers, slow).await;
        r.generate_cut(&name).await;
        assert_eq!((r.pa.count(), r.pb.count()), (1, 0), "{name}");
        assert!(r.calls().is_empty(), "{name}");
        // No `first_output_timeout` row either.
        r.assert_one_upstream_row(&name, "api:pa", Some(500));
    }
}

/// While a harness runs an image request, its entry names that account and
/// the harness, following failover.
#[tokio::test]
async fn an_image_request_on_a_harness_names_it() {
    let r = harness_rig(turn(vec![], Mark::None, Err(transient(HARNESS_EXITED)))).await;
    assert_eq!(r.generate().await.0, 200);
    let on = |id: &str| Some((format!("acct:{id}"), Transport::Harness));
    assert_eq!(*r.targets.lock().unwrap(), [on("ag-1"), on("ag-2")]);
}
