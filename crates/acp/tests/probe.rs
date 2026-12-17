//! The isolated validation probe: one turn on one account through the
//! harness manager only, its session closed afterwards however it ends.
#![cfg(unix)]

mod common;

use common::{Env, env};
use pill_router_acp::probe_account;
use pill_router_core::SubscriptionProvider;
use pill_router_core::account_health::{PROBE_ERROR_MAX, ProbeErrorClass, ProbeResult};
use pill_router_core::config::AccountConfig;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const MODEL: &str = "claude-opus-5-5";
const TIMEOUT: Duration = Duration::from_secs(20);

fn home(e: &Env, id: &str) -> PathBuf {
    e.home(SubscriptionProvider::ClaudeCode, id)
}

/// Create a marker file in `id`'s home.
fn flag(e: &Env, id: &str, name: &str) {
    let h = home(e, id);
    std::fs::create_dir_all(&h).unwrap();
    std::fs::write(h.join(name), "1").unwrap();
}

fn lines(e: &Env, id: &str, name: &str) -> Vec<String> {
    std::fs::read_to_string(home(e, id).join(name))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn count(e: &Env, id: &str, method: &str) -> usize {
    lines(e, id, "mock-methods.log")
        .iter()
        .filter(|m| *m == method)
        .count()
}

fn account(e: &Env, id: &str) -> AccountConfig {
    e.config.current().account(id).cloned().unwrap()
}

/// Poll `cond` until it holds (or fail after 10s with `what`).
async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn assert_failed(r: &ProbeResult, class: ProbeErrorClass) {
    assert!(!r.ok, "{r:?}");
    assert_eq!(r.error_class, Some(class), "{r:?}");
    let error = r.error.as_deref().expect("error text");
    assert!(!error.is_empty());
    assert!(error.chars().count() <= PROBE_ERROR_MAX, "{error}");
    assert_eq!(r.trigger, None);
}

/// The probe's one harness session was closed and nothing stays counted.
fn assert_closed(e: &Env, id: &str) {
    assert_eq!(count(e, id, "session/new"), 1);
    assert_eq!(
        lines(e, id, "mock-closed-sessions"),
        vec!["mock-1".to_string()]
    );
    let child = e.harness.current(id).expect("harness stays warm");
    assert_eq!(child.active_sessions(), 0);
    assert_eq!(child.abnormal_unclosed_sessions(), 0);
}

#[tokio::test]
async fn passing_probe_reports_ok_latency_and_model_and_closes_its_session() {
    let e = env("strict_priority");
    let before = chrono::Utc::now();
    let started = Instant::now();
    let r = probe_account(&e.harness, &account(&e, "a1"), Some(MODEL), TIMEOUT).await;
    let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap();
    assert!(r.ok, "{r:?}");
    assert_eq!(r.error, None);
    assert_eq!(r.error_class, None);
    assert_eq!(r.model.as_deref(), Some(MODEL));
    assert_eq!(r.trigger, None);
    assert!(r.at >= before && r.at <= chrono::Utc::now());
    assert!(r.latency_ms <= elapsed, "{} > {elapsed}", r.latency_ms);
    // The model was selected and one turn ran.
    assert_eq!(count(&e, "a1", "session/set_model"), 1);
    assert_eq!(count(&e, "a1", "session/prompt"), 1);
    assert_eq!(count(&e, "a1", "session/cancel"), 0);
    assert_closed(&e, "a1");
    // Only `a1` was touched.
    assert!(!e.harness.is_live("a2"));
}

#[tokio::test]
async fn probe_without_a_model_runs_the_harness_default() {
    let e = env("strict_priority");
    let r = probe_account(&e.harness, &account(&e, "a1"), None, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model, None);
    assert_eq!(count(&e, "a1", "session/set_model"), 0);
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn quota_error_fails_as_quota_with_scrubbed_capped_text() {
    let e = env("strict_priority");
    e.set_mode("a1", "quota_long");
    let r = probe_account(&e.harness, &account(&e, "a1"), Some(MODEL), TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::Quota);
    let error = r.error.as_deref().unwrap();
    assert!(error.starts_with("Usage limit reached"), "{error}");
    assert!(!error.contains("someone@example.com"), "{error}");
    assert!(!error.contains("SECRETQUERY"), "{error}");
    assert_eq!(r.model.as_deref(), Some(MODEL));
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn limit_reported_inside_the_turn_fails_although_the_prompt_ends() {
    let e = env("strict_priority");
    e.set_mode("a1", "quota_error_update");
    let r = probe_account(&e.harness, &account(&e, "a1"), Some(MODEL), TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::Quota);
    assert_eq!(
        r.error.as_deref(),
        Some("Usage limit reached for this account")
    );
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn quota_on_session_new_fails_as_quota() {
    let e = env("strict_priority");
    e.set_mode("a1", "quota_new");
    let r = probe_account(&e.harness, &account(&e, "a1"), Some(MODEL), TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::Quota);
    assert_eq!(count(&e, "a1", "session/prompt"), 0);
    let child = e.harness.current("a1").expect("harness stays warm");
    assert_eq!(child.active_sessions(), 0);
    assert_eq!(child.abnormal_unclosed_sessions(), 0);
}

#[tokio::test]
async fn rejected_model_fails_the_probe_before_any_turn() {
    let e = env("strict_priority");
    let r = probe_account(&e.harness, &account(&e, "a1"), Some("bad-model"), TIMEOUT).await;
    assert!(!r.ok, "{r:?}");
    assert!(
        r.error.as_deref().unwrap().contains("invalid model"),
        "{r:?}"
    );
    assert_eq!(r.model.as_deref(), Some("bad-model"));
    assert_eq!(count(&e, "a1", "session/prompt"), 0);
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn disabled_account_still_probes() {
    let e = env("strict_priority");
    e.config
        .update(|c| {
            c.accounts[0].enabled = false;
            Ok(())
        })
        .unwrap();
    let acct = account(&e, "a1");
    assert!(!acct.enabled);
    let r = probe_account(&e.harness, &acct, Some(MODEL), TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn permission_prompts_are_refused_so_the_probe_never_hangs() {
    let e = env("strict_priority");
    e.set_mode("a1", "permission");
    let r = probe_account(&e.harness, &account(&e, "a1"), None, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert!(r.latency_ms < TIMEOUT.as_millis() as u64);
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn hung_turn_times_out_then_is_cancelled_and_closed() {
    let e = env("strict_priority");
    e.set_mode("a1", "hang");
    // Warm, so the whole second goes to the turn.
    e.harness.child(&account(&e, "a1")).await.unwrap();
    let started = Instant::now();
    let r = probe_account(
        &e.harness,
        &account(&e, "a1"),
        Some(MODEL),
        Duration::from_secs(1),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_failed(&r, ProbeErrorClass::Unknown);
    assert_eq!(r.error.as_deref(), Some("probe timed out after 1s"));
    assert!(r.latency_ms >= 1000, "{r:?}");
    // Torn down before the probe returned: cancelled, then closed.
    assert_eq!(count(&e, "a1", "session/cancel"), 1);
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn unanswered_session_new_times_out_and_recycles_the_harness() {
    let e = env("strict_priority");
    flag(&e, "a1", "mock-new-hang");
    let child = e.harness.child(&account(&e, "a1")).await.unwrap();
    let r = probe_account(
        &e.harness,
        &account(&e, "a1"),
        Some(MODEL),
        Duration::from_secs(1),
    )
    .await;
    assert_failed(&r, ProbeErrorClass::Unknown);
    assert!(r.error.as_deref().unwrap().contains("timed out"), "{r:?}");
    // The harness may hold a session nobody can name: it is stopped.
    assert_eq!(child.abnormal_unclosed_sessions(), 1);
    wait_for("recycled", || !child.is_alive()).await;
    assert_eq!(child.active_sessions(), 0);
    assert!(!e.harness.is_live("a1"));
}

#[tokio::test]
async fn dropping_the_probe_still_tears_the_session_down() {
    let e = env("strict_priority");
    e.set_mode("a1", "hang");
    let harness = e.harness.clone();
    let acct = account(&e, "a1");
    let task =
        tokio::spawn(
            async move { probe_account(&harness, &acct, None, Duration::from_secs(60)).await },
        );
    wait_for("turn started", || count(&e, "a1", "session/prompt") == 1).await;
    task.abort();
    let _ = task.await;
    wait_for("session closed", || {
        lines(&e, "a1", "mock-closed-sessions") == vec!["mock-1".to_string()]
    })
    .await;
    assert_eq!(count(&e, "a1", "session/cancel"), 1);
    let child = e.harness.current("a1").expect("harness stays warm");
    wait_for("session count released", || child.active_sessions() == 0).await;
    assert_eq!(child.abnormal_unclosed_sessions(), 0);
}
