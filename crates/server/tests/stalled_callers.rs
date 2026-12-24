//! A `/v1` caller that stops reading a subscription account's reply, then
//! reads again. The router gives up on it to limit what it holds in memory,
//! and that costs the account nothing: no lock, no strike, no error row, no
//! credit, no failover, and the session stays where it was. The caller is
//! told its reply was cut short, never that it was complete.

mod common;

use axum::body::Body;
use axum::http::StatusCode;
use common::*;
use http_body_util::BodyExt;
use pill_router_core::SubscriptionProvider;
use pill_router_core::config::HarnessBinary;
use pill_router_core::routing::LockKind;
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;
use tower::ServiceExt;

const MODEL: &str = "claude-opus-5-5";
const SESSION: &str = "sess-stalled-caller";
const KIB: usize = 1024;

/// `cc-1`, then `cc-2`, behind [`MODEL`], on the mock harness.
async fn two_accounts() -> Harness {
    let h = harness().await;
    let extra = pill_router_core::RouterConfig::parse(
        r#"
        [[accounts]]
        id = "cc-1"
        provider = "claude_code"
        [[accounts]]
        id = "cc-2"
        provider = "claude_code"
        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "claude_code", accounts = ["cc-1", "cc-2"] }
        "#,
    )
    .unwrap();
    h.services
        .config
        .update(|c| {
            c.harness.binaries.insert(
                SubscriptionProvider::ClaudeCode,
                HarnessBinary {
                    path: mock_bin(),
                    args: vec![],
                },
            );
            c.accounts.push(extra.accounts[1].clone());
            let m = c.models.iter_mut().find(|m| m.model == MODEL).unwrap();
            m.tiers = extra.models[0].tiers.clone();
            Ok(())
        })
        .unwrap();
    // One earlier failure, long over: a success would clear it, another
    // failure would count on.
    h.services.pool.observe_rejection(
        "acct:cc-1",
        LockKind::Transient,
        Some(chrono::Duration::milliseconds(1)),
        None,
        "test",
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    h
}

fn home(h: &Harness, account: &str) -> PathBuf {
    let data = h.services.config.current().server.data_dir.clone();
    data.join("homes").join("claude_code").join(account)
}

/// `cc-1` answers with `count` numbered updates of `size` bytes.
fn flood(h: &Harness, count: usize, size: usize) {
    let dir = home(h, "cc-1");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, text) in [
        ("mock-mode", "flood".to_string()),
        ("mock-burst-count", count.to_string()),
        ("mock-burst-size", size.to_string()),
    ] {
        std::fs::write(dir.join(name), text).unwrap();
    }
}

fn set_prompt_timeout(h: &Harness, secs: u64) {
    h.services
        .config
        .update(|c| {
            c.acp.prompt_timeout_secs = secs;
            Ok(())
        })
        .unwrap();
}

fn request(path: &str, stream: bool) -> axum::http::Request<Body> {
    json_req(
        "POST",
        path,
        json!({"model": MODEL, "max_tokens": 64, "stream": stream,
               "messages": [{"role": "user", "content": "go"}]}),
        &[("x-session-id", SESSION)],
    )
}

/// The turn is over and holds nothing on the account anymore.
async fn wait_for_release(h: &Harness) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while h.services.acp.sessions_in_use("cc-1") > 0 {
        assert!(std::time::Instant::now() < deadline, "never released");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The numbers of the updates in a reply, in order.
fn numbers(text: &str) -> Vec<usize> {
    text.match_indices(" xxxxx")
        .filter_map(|(at, _)| text.get(at.checked_sub(6)?..at)?.parse().ok())
        .collect()
}

fn bound(h: &Harness) -> Option<String> {
    let pool = &h.services.pool;
    pool.affinity()
        .peek(MODEL, SESSION, pool.now(), chrono::Duration::hours(1))
}

/// Nothing the router remembers of `cc-1` changed, and nobody else was asked.
fn assert_no_verdict(h: &Harness, case: &str) {
    let pool = &h.services.pool;
    let lock = pool.locks().get("acct:cc-1", pool.now());
    assert!(lock.is_none(), "{case}: {lock:?}");
    let streak = pool.locks().transient_streak("acct:cc-1");
    assert_eq!(streak, 1, "{case}: neither credited nor blamed");
    let errors = h.services.db.recent_errors(50).unwrap();
    assert!(errors.is_empty(), "{case}: {errors:?}");
    assert!(!home(h, "cc-2").join("mock-methods.log").exists(), "{case}");
}

fn assert_cut_short(text: &str, case: &str) {
    assert!(text.contains("cut short"), "{case}: no error");
    for clean in [
        "[DONE]",
        "message_stop",
        "\"finish_reason\":\"stop\"",
        "end_turn",
    ] {
        assert!(!text.contains(clean), "{case}: {clean}");
    }
}

#[tokio::test]
async fn a_caller_that_stalls_and_reads_again_costs_the_account_nothing() {
    for path in ["/v1/chat/completions", "/v1/messages"] {
        for case in ["cut", "cut, after the grace", "ended, past the deadline"] {
            let case = format!("{path}: {case}");
            let h = two_accounts().await;
            let acp = &h.services.acp;
            let ended = case.contains("ended");
            let grace = ended || case.ends_with("after the grace");
            let total = 100;
            if ended {
                flood(&h, total, 10);
                set_prompt_timeout(&h, 1);
            } else {
                acp.set_queue_limits(1024 * KIB, 1024 * KIB);
                flood(&h, total, 64 * KIB);
            }
            if grace {
                acp.set_tail_capacity(4);
                acp.set_tail_read_grace(Duration::from_millis(50));
            }
            // The reply starts, and is not read.
            let r = h.app.clone().oneshot(request(path, true)).await.unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{case}");
            wait_for_release(&h).await;
            if grace {
                tokio::time::sleep(Duration::from_secs(if ended { 3 } else { 1 })).await;
            }
            assert_no_verdict(&h, &case);

            let body = r.into_body().collect().await.unwrap().to_bytes();
            let text = String::from_utf8_lossy(&body);
            let got = numbers(&text);
            assert!(
                !got.is_empty() && got.len() < total,
                "{case}: {}",
                got.len()
            );
            if grace {
                assert!(got.len() <= 5, "{case}: {got:?}");
            }
            assert_eq!(got, (0..got.len()).collect::<Vec<_>>(), "{case}");
            assert_cut_short(&text, &case);
            assert_no_verdict(&h, &case);
            assert_eq!(bound(&h).as_deref(), Some("acct:cc-1"), "{case}");

            // The next turn runs on the same account, and does credit it.
            set_prompt_timeout(&h, 600);
            std::fs::write(home(&h, "cc-1").join("mock-mode"), "ok").unwrap();
            let r = send(&h.app, request(path, false)).await;
            assert_eq!(r.status, StatusCode::OK, "{case}: {}", r.text);
            assert!(r.text.contains("echo: "), "{case}: {}", r.text);
            let locks = h.services.pool.locks();
            assert_eq!(locks.transient_streak("acct:cc-1"), 0, "{case}");
        }
    }
}

#[tokio::test]
async fn a_caller_that_pauses_inside_the_deadline_gets_the_whole_reply() {
    for (path, clean) in [
        ("/v1/chat/completions", "[DONE]"),
        ("/v1/messages", "message_stop"),
    ] {
        let h = two_accounts().await;
        h.services.acp.set_tail_capacity(4);
        h.services
            .acp
            .set_tail_read_grace(Duration::from_millis(50));
        flood(&h, 100, 10);
        let r = h.app.clone().oneshot(request(path, true)).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{path}");
        // The harness is done, and its account free, during the pause.
        wait_for_release(&h).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_no_verdict(&h, path);
        let body = r.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body);
        assert_eq!(numbers(&text), (0..100).collect::<Vec<_>>(), "{path}");
        assert!(text.contains(clean), "{path}: no clean end");
        assert!(!text.contains("cut short"), "{path}");
        // It counts as the success it is.
        let locks = h.services.pool.locks();
        assert_eq!(locks.transient_streak("acct:cc-1"), 0, "{path}");
        assert!(h.services.db.recent_errors(50).unwrap().is_empty());
        assert_eq!(bound(&h).as_deref(), Some("acct:cc-1"), "{path}");
    }
}

#[tokio::test]
async fn a_whole_reply_that_was_not_read_in_time_is_an_error_without_failover() {
    let h = two_accounts().await;
    // Any two updates at once are too many to wait for the router itself.
    h.services.acp.set_queue_limits(0, 0);
    flood(&h, 400, 10);
    let r = send(&h.app, request("/v1/chat/completions", false)).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.text);
    assert_cut_short(&r.text, "non-streaming");
    assert!(r.body["error"].is_object(), "{}", r.text);
    wait_for_release(&h).await;
    assert_no_verdict(&h, "non-streaming");
}

#[tokio::test]
async fn a_harness_that_cuts_its_own_stream_short_is_still_penalized() {
    let h = two_accounts().await;
    flood(&h, 20, 10);
    std::fs::write(home(&h, "cc-1").join("mock-flood-exit"), "").unwrap();
    let r = send(&h.app, request("/v1/chat/completions", true)).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(numbers(&r.text), (0..20).collect::<Vec<_>>());
    assert!(r.text.contains("error"), "{}", r.text);
    assert!(!r.text.contains("[DONE]"), "{}", r.text);
    let pool = &h.services.pool;
    let lock = pool.locks().get("acct:cc-1", pool.now()).expect("locked");
    assert_eq!(lock.kind, LockKind::Transient);
    assert_eq!(pool.locks().transient_streak("acct:cc-1"), 2);
    assert!(!h.services.db.recent_errors(50).unwrap().is_empty());
    assert_eq!(bound(&h), None);
}
