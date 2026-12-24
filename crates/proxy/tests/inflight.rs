//! What the router knows of the requests it is running, and the log lines and
//! `shutdown_cut` rows it makes of them when the process exits first
//! (`pill_router_proxy::inflight`). The real exits are in the server's
//! `upgrade` tests.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use pill_router_core::routing::session_hash;
use pill_router_core::shutdown::SHUTDOWN_CUT_KIND;
use pill_router_core::usage::{ErrorEvent, ErrorProvenance};
use pill_router_core::{ClientFamily, ErrorCaller, OAuthCredential, SubscriptionProvider};
use pill_router_proxy::inflight::{MAX_MODEL_CHARS, MAX_NAMED};
use pill_router_proxy::{RequestGuard, Transport};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const STILL_RUNNING: &str = "request still running at the end of the drain";
/// In every place a line or row must never quote.
const SECRET: &str = "marker-sentinel";

/// An upstream that records each request, then answers 500, or never.
async fn upstream(rec: &Recorder, answers: bool) -> String {
    let rec = rec.clone();
    let reply = post(move |h: HeaderMap, b: Bytes| {
        let rec = rec.clone();
        async move {
            rec.record(&h, &b);
            if !answers {
                std::future::pending::<()>().await;
            }
            json_resp(500, json!({"error": {"message": "down"}}))
        }
    });
    let app = Router::new()
        .route("/chat/completions", reply.clone())
        .route("/images/generations", reply.clone())
        .route("/backend-api/ps/mcp", reply);
    spawn(app).await
}

async fn wait_hit(rec: &Recorder) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while rec.count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the upstream was never reached");
}

/// Provider `a` then `b`, both serving `gpt-x` (alias `x`) and `img-x`.
async fn two_providers(a: &Recorder, b: &Recorder) -> Harness {
    let mut toml = String::new();
    for (id, base) in [
        ("a", upstream(a, true).await),
        ("b", upstream(b, false).await),
    ] {
        toml.push_str(&format!(
            "[[api_providers]]\nid = \"{id}\"\ndialect = \"openai_chat\"\nbase_url = \"{base}\"\n"
        ));
    }
    for head in [
        "model = \"gpt-x\"\naliases = [\"x\"]",
        "model = \"img-x\"\nimage_generation = true",
    ] {
        toml.push_str(&format!("[[models]]\n{head}\n"));
        for id in ["a", "b"] {
            toml.push_str(&format!(
                "[[models.tiers]]\ntarget = {{ kind = \"api_provider_pool\", providers = [\"{id}\"] }}\n"
            ));
        }
    }
    Harness::new(&toml)
}

/// Post `body` with [`SECRET`] in the session key, the API key and the
/// User-Agent past its product token.
fn start(
    h: &Harness,
    path: &'static str,
    body: Value,
) -> tokio::task::JoinHandle<axum::http::StatusCode> {
    let req = axum::http::Request::post(path)
        .header("content-type", "application/json")
        .header("user-agent", format!("my-app/1.2 ({SECRET}; arm64)"))
        .header("authorization", format!("Bearer {SECRET}"))
        .header("x-session-id", SECRET)
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let app = h.app.clone();
    tokio::spawn(async move { send(app, req).await.0 })
}

/// The lines [`InFlight::log_running`] writes now.
///
/// [`InFlight::log_running`]: pill_router_proxy::InFlight::log_running
fn lines(h: &Harness) -> Vec<String> {
    let (cap, _guard) = LogCapture::start();
    h.state.inflight.log_running();
    cap.text().lines().map(str::to_string).collect()
}

async fn record(h: &Harness, budget: Duration) {
    let until = tokio::time::Instant::now() + budget;
    h.state.record_cut_requests(until).await;
}

fn cut_rows(h: &Harness) -> Vec<ErrorEvent> {
    let mut rows = h.db.recent_errors(200).unwrap();
    rows.retain(|r| r.kind == SHUTDOWN_CUT_KIND);
    rows
}

fn enter(h: &Harness, model: &str) -> RequestGuard {
    h.state
        .inflight
        .enter("/v1/messages", model, None, None, ErrorCaller::NONE)
}

/// One request that failed over from `a` to `b`, which never answers: the
/// line and the row name what is known, and nothing the client keeps to
/// itself.
#[tokio::test]
async fn a_failover_names_the_second_target_and_a_dropped_request_nothing() {
    let (a, b) = (Recorder::default(), Recorder::default());
    let h = two_providers(&a, &b).await;
    let body = json!({"model": "x", "messages": [{"role": "user", "content": SECRET}]});
    let task = start(&h, "/v1/chat/completions", body);
    wait_hit(&b).await;
    assert_eq!(a.count(), 1);

    let running = h.state.inflight.running();
    assert_eq!(running.len(), 1);
    assert_eq!(
        running[0].target(),
        Some(("api:b".to_string(), Transport::Http))
    );
    let lines = lines(&h);
    assert_eq!(lines.len(), 1, "{lines:?}");
    let tag = format!("session={} ", &session_hash(SECRET)[..12]);
    for part in [
        STILL_RUNNING,
        &tag,
        r#"route="/v1/chat/completions""#,
        "model=gpt-x",
        r#"client_product="my-app/1.2""#,
        r#"client="other""#,
        r#"session_source="header""#,
        "target=api:b",
        r#"transport="http""#,
        "age_secs=0",
    ] {
        assert!(lines[0].contains(part), "no {part}: {}", lines[0]);
    }
    assert!(!lines[0].contains(SECRET), "{}", lines[0]);

    record(&h, Duration::from_secs(5)).await;
    // Its mark is set now: never a second row.
    record(&h, Duration::from_secs(5)).await;
    let rows = cut_rows(&h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    let r = &rows[0];
    assert_eq!(r.provenance, ErrorProvenance::Local);
    assert_eq!(r.model.as_deref(), Some("gpt-x"));
    assert_eq!((r.target.as_ref(), r.status), (None, None));
    assert_eq!(r.client, Some(ClientFamily::Other));
    assert_eq!(
        r.message,
        "still running when pill-router upgraded or restarted; cut off after 0 s"
    );
    let row = format!("{rows:?}");
    assert!(!row.contains(SECRET), "{row}");
    assert!(!row.contains(&session_hash(SECRET)[..12]), "{row}");
    // No verdict on the target it was waiting for.
    let locks = h.router.locks();
    assert!(locks.get("api:b", h.router.now()).is_none());

    // The client hangs up: nothing is left.
    task.abort();
    assert!(h.state.inflight.drain(Duration::from_secs(10)).await);
    assert_eq!(h.state.inflight.count(), 0);
    assert!(h.state.inflight.running().is_empty());
}

#[tokio::test]
async fn an_image_request_is_named_too() {
    let (a, b) = (Recorder::default(), Recorder::default());
    let h = two_providers(&a, &b).await;
    let body = json!({"model": "img-x", "prompt": SECRET});
    let task = start(&h, "/v1/images/generations", body);
    wait_hit(&b).await;
    let lines = lines(&h);
    assert_eq!(lines.len(), 1, "{lines:?}");
    for part in [
        r#"route="/v1/images/generations""#,
        "model=img-x",
        r#"client_product="my-app/1.2""#,
        "target=api:b",
        r#"transport="http""#,
    ] {
        assert!(lines[0].contains(part), "no {part}: {}", lines[0]);
    }
    assert!(!lines[0].contains(SECRET), "{}", lines[0]);
    task.abort();
}

#[tokio::test]
async fn a_sound_call_is_named_too() {
    let up = Recorder::default();
    let base = upstream(&up, false).await;
    let h = Harness::new(&format!(
        "[pollers]\nopenai_base_url = \"{base}\"\n[sound]\nenabled = true\n\
         [[accounts]]\nid = \"cx\"\nprovider = \"codex\"\nhttp_oauth_enabled = true\n"
    ));
    h.db.upsert_account("cx", SubscriptionProvider::Codex, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: SECRET.into(),
        account_ref: Some("ref".into()),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "cx", &cred.to_secret(), None)
        .unwrap();
    let quota = pill_router_core::quota::AccountQuota::new(
        "cx",
        SubscriptionProvider::Codex,
        h.router.now(),
    );
    h.router.quotas().upsert(quota);
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "generate_audio", "arguments": {"caption": {"description": SECRET}, "seconds": 1.0}}});
    let task = start(&h, "/v1/mcp/sound", body);
    wait_hit(&up).await;
    let lines = lines(&h);
    assert_eq!(lines.len(), 1, "{lines:?}");
    for part in [
        r#"route="/v1/mcp/sound""#,
        "model=codex-sound",
        r#"client_product="my-app/1.2""#,
        "target=acct:cx",
        r#"transport="http""#,
    ] {
        assert!(lines[0].contains(part), "no {part}: {}", lines[0]);
    }
    assert!(!lines[0].contains(SECRET), "{}", lines[0]);
    task.abort();
}

/// A request with no attempt yet has no target, and its model name, the
/// client's own text, stays short and on one line.
#[tokio::test]
async fn an_entry_starts_without_a_target_and_with_a_capped_model() {
    let h = Harness::new("");
    let guard = enter(&h, &format!("m\nINFO forged\u{1b}[31m{}", "x".repeat(1000)));
    let entry = guard.entry();
    assert_eq!(entry.target(), None);
    assert_eq!(entry.model().chars().count(), MAX_MODEL_CHARS);
    assert!(!entry.model().contains(char::is_control));
    let lines = lines(&h);
    assert_eq!(lines.len(), 1, "{lines:?}");
    for part in [
        "target=-",
        "session=- ",
        r#"transport="-""#,
        r#"client_product="-""#,
        r#"session_source="-""#,
    ] {
        assert!(lines[0].contains(part), "no {part}: {}", lines[0]);
    }
}

#[tokio::test]
async fn at_most_fifty_requests_are_named() {
    let h = Harness::new("");
    let guards: Vec<_> = (0..MAX_NAMED + 3)
        .map(|i| enter(&h, &format!("m{i}")))
        .collect();
    assert_eq!(h.state.inflight.count(), MAX_NAMED + 3);
    let lines = lines(&h);
    assert_eq!(lines.len(), MAX_NAMED + 1, "{lines:?}");
    // Oldest first.
    assert!(lines[0].contains("model=m0 "), "{}", lines[0]);
    let last = &lines[MAX_NAMED];
    assert!(last.contains("left_out=3"), "{last}");
    record(&h, Duration::from_secs(5)).await;
    assert_eq!(cut_rows(&h).len(), MAX_NAMED);
    drop(guards);
    assert_eq!(h.state.inflight.count(), 0);
}

#[tokio::test]
async fn the_drain_waits_for_the_last_request() {
    let h = Harness::new("");
    let inflight = h.state.inflight.clone();
    assert!(inflight.drain(Duration::ZERO).await, "nothing runs");
    let (one, two) = (enter(&h, "m"), enter(&h, "m"));
    drop(one);
    assert_eq!(inflight.count(), 1);
    assert!(!inflight.drain(Duration::from_millis(20)).await);
    let drained = tokio::spawn(async move { inflight.drain(Duration::from_secs(20)).await });
    tokio::task::yield_now().await;
    drop(two);
    assert!(drained.await.unwrap());
}

/// Only what started inside the window is owed time: not a request older
/// than the drain, nor one that came past its limit.
#[tokio::test]
async fn only_requests_that_started_in_the_window_are_owed_time() {
    let h = Harness::new("");
    let now = || {
        // Apart from the starts on either side.
        std::thread::sleep(Duration::from_millis(2));
        let at = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        at
    };
    let _older = enter(&h, "m");
    let from = now();
    let first = enter(&h, "m");
    let between = now();
    let second = enter(&h, "m");
    let to = now();
    let _after = enter(&h, "m");
    let owed = || h.state.inflight.started_between(from, to);
    let late = owed().unwrap();
    assert_eq!(late.requests, 2);
    assert!(late.newest > between && late.newest < to);
    drop(second);
    let late = owed().unwrap();
    assert_eq!(late.requests, 1);
    assert!(late.newest > from && late.newest < between);
    drop(first);
    assert_eq!(owed(), None);
    assert_eq!(h.state.inflight.count(), 2);
}

/// The one connection in use elsewhere past the budget: the rows are given
/// up, on time and with a warning.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recording_never_outlasts_its_budget() {
    let h = Harness::new("");
    let _guard = enter(&h, "m");
    let (held, is_held) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let db = h.db.clone();
    let holder = std::thread::spawn(move || {
        db.with(|_| {
            held.send(()).unwrap();
            let _ = released.recv();
            Ok(())
        })
        .unwrap();
    });
    is_held.recv().unwrap();
    let (log, _log_guard) = LogCapture::start();
    let began = Instant::now();
    record(&h, Duration::from_millis(300)).await;
    let took = began.elapsed();
    assert!(took < Duration::from_secs(3), "{took:?}");
    release.send(()).unwrap();
    holder.join().unwrap();
    let log = log.text();
    assert!(log.contains("record the requests the exit cuts"), "{log}");
    assert!(
        !log.contains("recorded the requests the exit cuts"),
        "{log}"
    );
}
