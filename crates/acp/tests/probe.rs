//! The isolated validation probe: one turn on one account through the
//! harness manager only, its session closed afterwards however it ends.
#![cfg(unix)]

mod common;

use common::{Env, env};
use pill_router_acp::{
    MAX_PROBE_MODEL_TRIES, ModelFilter, ProbeModels, probe_account, probe_account_filtered,
    probe_account_with,
};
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
    assert_closed_after(e, id, 1);
}

/// [`assert_closed`] after `news` `session/new` requests (all but the last
/// one refused, so the harness made one session).
fn assert_closed_after(e: &Env, id: &str, news: usize) {
    assert_eq!(count(e, id, "session/new"), news);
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

fn write(e: &Env, id: &str, name: &str, text: &str) {
    let h = home(e, id);
    std::fs::create_dir_all(&h).unwrap();
    std::fs::write(h.join(name), text).unwrap();
}

/// The session advertises a model option offering `values` (`current` set).
fn advertise(e: &Env, id: &str, current: &str, values: &[&str]) {
    let options: Vec<serde_json::Value> = values
        .iter()
        .map(|v| serde_json::json!({"value": v, "name": v}))
        .collect();
    let opts = serde_json::json!([{
        "id": "model", "category": "model", "type": "select",
        "currentValue": current, "options": options,
    }]);
    write(e, id, "mock-config-options", &opts.to_string());
}

fn candidates(models: &[&str]) -> ProbeModels {
    ProbeModels::Candidates(models.iter().map(|m| m.to_string()).collect())
}

#[tokio::test]
async fn candidates_the_session_does_not_offer_are_skipped() {
    // A stale `flash` route first; the session offers only `neon` models.
    let e = env("strict_priority");
    advertise(
        &e,
        "a1",
        "gemini-4-neon-high",
        &["gemini-4-neon-low", "gemini-4-neon-high"],
    );
    let models = candidates(&["gemini-3.8-flash-high", "gemini-4-neon-low"]);
    let r = probe_account_with(&e.harness, &account(&e, "a1"), &models, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some("gemini-4-neon-low"));
    assert_eq!(
        lines(&e, "a1", "mock-set-config-option"),
        vec!["model=gemini-4-neon-low".to_string()]
    );
    assert_eq!(count(&e, "a1", "session/set_model"), 0);
    assert_eq!(count(&e, "a1", "session/prompt"), 1);
    assert_closed(&e, "a1");
}

/// Antigravity's own shape (agy 1.5.2): the model option lists bare model
/// ids and the effort is a separate `thinking_level` option.
fn advertise_agy(e: &Env, id: &str) {
    let opts = serde_json::json!([
        {
            "id": "model", "category": "model", "type": "select",
            "currentValue": "gemini-4-neon",
            "options": [
                {"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
                {"value": "gemini-4-carbon", "name": "Gemini 4 Carbon"},
                {"value": "gemini-4-hydrogen", "name": "Gemini 4 Hydrogen"},
            ],
        },
        {
            "id": "thinking_level", "category": "thought_level", "type": "select",
            "currentValue": "high",
            "options": [
                {"value": "low", "name": "Low"},
                {"value": "high", "name": "High"},
            ],
        },
    ]);
    write(e, id, "mock-config-options", &opts.to_string());
}

#[tokio::test]
async fn an_effort_variant_of_a_bare_advertised_model_is_offered() {
    // A stale `flash` route first, then a `neon` route at an effort the
    // list does not spell out: the bare `gemini-4-neon` offers it.
    let e = env("strict_priority");
    advertise_agy(&e, "a1");
    let models = candidates(&["gemini-3.8-flash-high", "gemini-4-neon-low"]);
    let r = probe_account_with(&e.harness, &account(&e, "a1"), &models, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some("gemini-4-neon-low"));
    // Not a listed value: selected through `session/set_model`, once.
    assert_eq!(count(&e, "a1", "session/set_model"), 1);
    assert!(lines(&e, "a1", "mock-set-config-option").is_empty());
    assert_eq!(count(&e, "a1", "session/prompt"), 1);
    assert_closed(&e, "a1");

    // Led by a `[health.probe_models]` pin in the same variant form.
    let e = env("strict_priority");
    advertise_agy(&e, "a1");
    let models = candidates(&[
        "gemini-4-neon-low",
        "gemini-3.8-flash-high",
        "gemini-4-carbon-high",
    ]);
    let r = probe_account_with(&e.harness, &account(&e, "a1"), &models, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some("gemini-4-neon-low"));
    assert_eq!(count(&e, "a1", "session/set_model"), 1);
    assert_eq!(count(&e, "a1", "session/prompt"), 1);
    assert_closed(&e, "a1");
}

#[test]
fn offers_matches_ids_across_effort_forms() {
    use pill_router_acp::probe::offers;
    let adv = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let bare = adv(&["gemini-4-neon", "gemini-4-carbon"]);
    assert!(offers(&bare, "gemini-4-neon-low"));
    assert!(offers(&bare, "Gemini-4-Neon-HIGH"));
    assert!(offers(&bare, "gemini-4-neon/xhigh"));
    assert!(offers(&bare, "gemini-4-carbon"));
    assert!(!offers(&bare, "gemini-3.8-flash-high"));
    assert!(!offers(&bare, "gemini-4-neonhigh"));
    // Either side may carry the effort.
    assert!(offers(&adv(&["gemini-4-neon-high"]), "gemini-4-neon"));
    assert!(offers(&adv(&["gpt-x/high", "gpt-x/low"]), "gpt-x-medium"));
    assert!(!offers(
        &adv(&["gemini-4-neon-high"]),
        "gemini-4-carbon-high"
    ));
}

#[tokio::test]
async fn a_list_offering_no_candidate_still_tries_them_in_order() {
    // The session lists none of them (aliases, ids it accepts unlisted):
    // each is tried in turn, the harness deciding, never its default.
    let e = env("strict_priority");
    advertise(&e, "a1", "gemini-4-carbon", &["gemini-4-carbon"]);
    let models = candidates(&["noauth-a", "noauth-b", "gemini-4-neon-low"]);
    let r = probe_account_with(&e.harness, &account(&e, "a1"), &models, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some("gemini-4-neon-low"));
    assert_eq!(count(&e, "a1", "session/set_model"), 3);
    assert_eq!(count(&e, "a1", "session/prompt"), 1);
    assert_closed(&e, "a1");

    // All refused: model_disabled, naming the last one tried.
    let e = env("strict_priority");
    advertise(&e, "a1", "gemini-4-carbon", &["gemini-4-carbon"]);
    let models = candidates(&["noauth-a", "noauth-b"]);
    let r = probe_account_with(&e.harness, &account(&e, "a1"), &models, TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::ModelDisabled);
    assert_eq!(r.model.as_deref(), Some("noauth-b"));
    assert_eq!(count(&e, "a1", "session/set_model"), 2);
    assert_eq!(count(&e, "a1", "session/prompt"), 0);
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn a_session_refused_for_its_model_is_reopened_on_the_next_candidate() {
    let e = env("strict_priority");
    write(&e, "a1", "mock-new-noauth", "");
    let models = candidates(&["noauth-1", "noauth-2", "gemini-4-neon-low"]);
    let r = probe_account_with(&e.harness, &account(&e, "a1"), &models, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some("gemini-4-neon-low"));
    assert_eq!(count(&e, "a1", "session/prompt"), 1);
    assert_closed_after(&e, "a1", 3);
}

#[tokio::test]
async fn models_refused_by_session_new_count_toward_the_three() {
    // `session/new` refuses two models and opens on a third the session's
    // list then drops: a fourth model is never sent.
    let e = env("strict_priority");
    write(&e, "a1", "mock-new-noauth", "");
    advertise_agy(&e, "a1");
    let models = candidates(&[
        "noauth-1",
        "noauth-2",
        "gemini-3.8-flash-high",
        "gemini-4-neon-low",
    ]);
    let r = probe_account_with(&e.harness, &account(&e, "a1"), &models, TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::ModelDisabled);
    let error = r.error.as_deref().unwrap();
    assert!(
        error.contains("noauth-1")
            && error.contains("noauth-2")
            && error.contains("gemini-3.8-flash-high")
            && !error.contains("gemini-4-neon-low"),
        "{error}"
    );
    assert_eq!(r.model.as_deref(), Some("gemini-3.8-flash-high"));
    assert_eq!(count(&e, "a1", "session/set_model"), 0);
    assert!(lines(&e, "a1", "mock-set-config-option").is_empty());
    assert_eq!(count(&e, "a1", "session/prompt"), 0);
    assert_closed_after(&e, "a1", 3);
}

#[tokio::test]
async fn a_rejected_model_gives_way_to_the_next_candidate_in_the_same_session() {
    // No advertised list: the harness itself refuses the stale model.
    let e = env("strict_priority");
    let models = candidates(&["noauth-flash-high", "gemini-4-neon-low"]);
    let r = probe_account_with(&e.harness, &account(&e, "a1"), &models, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some("gemini-4-neon-low"));
    assert_eq!(count(&e, "a1", "session/set_model"), 2);
    assert_eq!(count(&e, "a1", "session/prompt"), 1);
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn a_turn_refusing_its_model_gives_way_to_the_next_candidate() {
    // The session starts on the stale model (so nothing is selected) and
    // only the turn refuses it.
    let e = env("strict_priority");
    advertise(
        &e,
        "a1",
        "noauth-flash-high",
        &["noauth-flash-high", "gemini-4-neon-low"],
    );
    let models = candidates(&["noauth-flash-high", "gemini-4-neon-low"]);
    let r = probe_account_with(&e.harness, &account(&e, "a1"), &models, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some("gemini-4-neon-low"));
    assert_eq!(count(&e, "a1", "session/prompt"), 2);
    assert_eq!(
        lines(&e, "a1", "mock-set-config-option"),
        vec!["model=gemini-4-neon-low".to_string()]
    );
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn a_candidate_the_session_opened_on_is_selected_again_after_another_was_refused() {
    // The session opens on the second candidate; the first is selected and
    // its turn refused, so the second must be selected back, not assumed.
    let e = env("strict_priority");
    advertise(
        &e,
        "a1",
        "gemini-4-neon-low",
        &["noauth-flash-high", "gemini-4-neon-low"],
    );
    let models = candidates(&["noauth-flash-high", "gemini-4-neon-low"]);
    let r = probe_account_with(&e.harness, &account(&e, "a1"), &models, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some("gemini-4-neon-low"));
    assert_eq!(
        lines(&e, "a1", "mock-set-config-option"),
        vec![
            "model=noauth-flash-high".to_string(),
            "model=gemini-4-neon-low".to_string()
        ]
    );
    assert_eq!(count(&e, "a1", "session/prompt"), 2);
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn at_most_three_models_are_tried() {
    let e = env("strict_priority");
    let models = candidates(&["noauth-1", "noauth-2", "noauth-3", "gemini-4-neon-low"]);
    let r = probe_account_with(&e.harness, &account(&e, "a1"), &models, TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::ModelDisabled);
    assert_eq!(MAX_PROBE_MODEL_TRIES, 3);
    assert_eq!(count(&e, "a1", "session/set_model"), 3);
    assert_eq!(r.model.as_deref(), Some("noauth-3"));
    assert!(
        r.error
            .as_deref()
            .unwrap()
            .contains("not available for the current authentication method"),
        "{r:?}"
    );
    assert_eq!(count(&e, "a1", "session/prompt"), 0);
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn an_exact_model_is_neither_checked_against_the_list_nor_replaced() {
    let e = env("strict_priority");
    advertise(&e, "a1", "gemini-4-neon-low", &["gemini-4-neon-low"]);
    // Not advertised, but asked for: the harness decides.
    let r = probe_account(&e.harness, &account(&e, "a1"), Some(MODEL), TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some(MODEL));
    // Refused: no fallback.
    let e = env("strict_priority");
    let r = probe_account(&e.harness, &account(&e, "a1"), Some("noauth-x"), TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::ModelDisabled);
    assert_eq!(r.model.as_deref(), Some("noauth-x"));
    assert_eq!(count(&e, "a1", "session/set_model"), 1);
    assert_eq!(count(&e, "a1", "session/prompt"), 0);
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn a_refused_harness_default_gives_way_to_the_sessions_own_models() {
    // The session opens on a default the sign-in cannot run (as a g1 seat
    // on a stale default): its own listed models follow, lightest family
    // first, never the refused default again.
    let e = env("strict_priority");
    write(&e, "a1", "mock-default-model", "noauth-default");
    advertise(
        &e,
        "a1",
        "noauth-default",
        &["claude-opus-x", "noauth-default", "claude-haiku-x"],
    );
    let r = probe_account(&e.harness, &account(&e, "a1"), None, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some("claude-haiku-x"));
    assert_eq!(
        lines(&e, "a1", "mock-set-config-option"),
        vec!["model=claude-haiku-x".to_string()]
    );
    assert_eq!(count(&e, "a1", "session/prompt"), 2);
    assert_closed(&e, "a1");

    // The default counts as one of the three models.
    let e = env("strict_priority");
    write(&e, "a1", "mock-default-model", "noauth-default");
    advertise(
        &e,
        "a1",
        "noauth-default",
        &["noauth-default", "noauth-a", "noauth-b", "gemini-4-neon"],
    );
    let r = probe_account(&e.harness, &account(&e, "a1"), None, TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::ModelDisabled);
    assert_eq!(r.model.as_deref(), Some("noauth-b"));
    assert_eq!(count(&e, "a1", "session/prompt"), 3);
    assert_eq!(
        lines(&e, "a1", "mock-set-config-option"),
        vec!["model=noauth-a".to_string(), "model=noauth-b".to_string()]
    );
    assert_closed(&e, "a1");

    // Nothing listed: the default's refusal stands.
    let e = env("strict_priority");
    write(&e, "a1", "mock-default-model", "noauth-default");
    advertise(&e, "a1", "noauth-default", &["noauth-default"]);
    let r = probe_account(&e.harness, &account(&e, "a1"), None, TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::ModelDisabled);
    assert_eq!(r.model, None);
    assert_eq!(count(&e, "a1", "session/prompt"), 1);
    assert!(lines(&e, "a1", "mock-set-config-option").is_empty());
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn a_harness_default_failing_for_another_reason_is_not_replaced() {
    let e = env("strict_priority");
    e.set_mode("a1", "quota_long");
    advertise(
        &e,
        "a1",
        "claude-opus-x",
        &["claude-opus-x", "claude-haiku-x"],
    );
    let r = probe_account(&e.harness, &account(&e, "a1"), None, TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::Quota);
    assert_eq!(r.model, None);
    assert!(lines(&e, "a1", "mock-set-config-option").is_empty());
    assert_closed(&e, "a1");
}

/// The session lists its models only as ACP `models` (no model option):
/// `current` is its `currentModelId`.
fn advertise_models(e: &Env, id: &str, current: &str, ids: &[&str]) {
    let models: Vec<serde_json::Value> = ids
        .iter()
        .map(|m| serde_json::json!({"modelId": m, "name": m}))
        .collect();
    let v = serde_json::json!({"currentModelId": current, "availableModels": models});
    write(e, id, "mock-session-models", &v.to_string());
}

#[tokio::test]
async fn a_refused_default_named_only_by_current_model_id_is_never_retried() {
    // `models`-only `session/new`: the refused default is known from
    // `currentModelId`, and none of its effort forms is tried again. The
    // default is the lightest family (`haiku`), so its forms would rank
    // ahead of every other model if the default were not known.
    let e = env("strict_priority");
    write(&e, "a1", "mock-default-model", "noauth-haiku");
    let listed = [
        "noauth-haiku",
        "noauth-haiku/high",
        "noauth-haiku-low",
        "claude opus",
        "claude-opus-x",
        "claude-opus-x/high",
        "claude-sonnet-x",
    ];
    advertise_models(&e, "a1", "noauth-haiku", &listed);
    let r = probe_account(&e.harness, &account(&e, "a1"), None, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some("claude-sonnet-x"));
    // Only `claude-sonnet-x` was selected: no form of the default again.
    assert_eq!(count(&e, "a1", "session/set_model"), 1);
    assert_eq!(count(&e, "a1", "session/prompt"), 2);
    assert_closed(&e, "a1");

    // The plan filter: a model it refuses is never tried.
    let e = env("strict_priority");
    write(&e, "a1", "mock-default-model", "noauth-haiku");
    advertise_models(&e, "a1", "noauth-haiku", &listed);
    let allow: ModelFilter = std::sync::Arc::new(|m: &str| !m.contains("sonnet"));
    let r = probe_account_filtered(
        &e.harness,
        &account(&e, "a1"),
        &ProbeModels::HarnessDefault,
        Some(allow),
        TIMEOUT,
    )
    .await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some("claude-opus-x"));
    assert_eq!(count(&e, "a1", "session/set_model"), 1);
    assert_closed(&e, "a1");

    // One per base model: `noauth-a/high` never takes the third try, so
    // `noauth-b` gets it.
    let e = env("strict_priority");
    write(&e, "a1", "mock-default-model", "noauth-default");
    advertise_models(
        &e,
        "a1",
        "noauth-default",
        &[
            "noauth-default",
            "noauth-default-low",
            "noauth-a",
            "noauth-a/high",
            "noauth-b",
        ],
    );
    let r = probe_account(&e.harness, &account(&e, "a1"), None, TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::ModelDisabled);
    assert_eq!(r.model.as_deref(), Some("noauth-b"));
    // Both are refused at the selection (the default at its turn).
    assert_eq!(count(&e, "a1", "session/set_model"), 2);
    assert_eq!(count(&e, "a1", "session/prompt"), 1);
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn a_model_option_left_on_default_still_names_the_default_from_current_model_id() {
    // The model option says only `default`; `models.currentModelId` names
    // the refused default, so none of its forms is selected again.
    let e = env("strict_priority");
    write(&e, "a1", "mock-default-model", "noauth-haiku");
    advertise(
        &e,
        "a1",
        "default",
        &[
            "default",
            "noauth-haiku",
            "noauth-haiku-low",
            "claude-sonnet-x",
        ],
    );
    advertise_models(
        &e,
        "a1",
        "noauth-haiku",
        &["noauth-haiku", "noauth-haiku-low", "claude-sonnet-x"],
    );
    let r = probe_account(&e.harness, &account(&e, "a1"), None, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some("claude-sonnet-x"));
    assert_eq!(
        lines(&e, "a1", "mock-set-config-option"),
        vec!["model=claude-sonnet-x".to_string()]
    );
    assert_eq!(count(&e, "a1", "session/prompt"), 2);
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn a_turn_saying_its_model_is_not_found_gives_way_to_the_next_candidate() {
    // The mock's `ghost-` turn error ("model `ghost-x` not found") names
    // the probed model: a model refusal, so the next candidate runs.
    let e = env("strict_priority");
    let models = candidates(&["ghost-x", MODEL]);
    let r = probe_account_with(&e.harness, &account(&e, "a1"), &models, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some(MODEL));
    assert_eq!(count(&e, "a1", "session/prompt"), 2);
    assert_closed(&e, "a1");

    // Alone (an exact model), it fails as `model_disabled`: no evidence.
    let e = env("strict_priority");
    let r = probe_account(&e.harness, &account(&e, "a1"), Some("ghost-x"), TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::ModelDisabled);
    assert_eq!(r.model.as_deref(), Some("ghost-x"));
    assert_closed(&e, "a1");

    // A harness default named so is classified against the session's
    // model, and the session's own models follow.
    let e = env("strict_priority");
    write(&e, "a1", "mock-default-model", "ghost-default");
    advertise_models(
        &e,
        "a1",
        "ghost-default",
        &["ghost-default", "claude-haiku-x"],
    );
    let r = probe_account(&e.harness, &account(&e, "a1"), None, TIMEOUT).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.model.as_deref(), Some("claude-haiku-x"));
    assert_eq!(count(&e, "a1", "session/set_model"), 1);
    assert_closed(&e, "a1");

    // Nothing else listed: the default's refusal stands as `model_disabled`.
    let e = env("strict_priority");
    write(&e, "a1", "mock-default-model", "ghost-default");
    advertise_models(&e, "a1", "ghost-default", &["ghost-default"]);
    let r = probe_account(&e.harness, &account(&e, "a1"), None, TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::ModelDisabled);
    assert_eq!(r.model, None);
    assert_closed(&e, "a1");
}

#[tokio::test]
async fn a_default_refused_at_session_new_is_reported_as_is() {
    // No session is made, so nothing lists other models: the refusal
    // stands as `model_disabled` (no evidence about the account).
    let e = env("strict_priority");
    write(&e, "a1", "mock-default-model", "noauth-default");
    flag(&e, "a1", "mock-new-noauth");
    advertise(
        &e,
        "a1",
        "noauth-default",
        &["noauth-default", "claude-haiku-x"],
    );
    let r = probe_account(&e.harness, &account(&e, "a1"), None, TIMEOUT).await;
    assert_failed(&r, ProbeErrorClass::ModelDisabled);
    assert_eq!(r.model, None);
    assert_eq!(count(&e, "a1", "session/new"), 1);
    assert_eq!(count(&e, "a1", "session/prompt"), 0);
    assert!(lines(&e, "a1", "mock-closed-sessions").is_empty());
    let child = e.harness.current("a1").expect("harness stays warm");
    assert_eq!(child.active_sessions(), 0);
}

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
const AG_MODEL: &str = "gemini-test";

/// One Antigravity account (`ag1`) behind [`AG_MODEL`], served by the mock
/// harness in `mode`.
fn ag_env(mode: &str) -> Env {
    let mut cfg = pill_router_core::RouterConfig::parse(&format!(
        r#"
        [[accounts]]
        id = "ag1"
        provider = "antigravity"

        [[models]]
        model = "{AG_MODEL}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "antigravity", accounts = ["ag1"] }}
        "#
    ))
    .unwrap();
    cfg.harness.binaries.insert(
        AG,
        pill_router_core::config::HarnessBinary {
            path: common::mock_bin(),
            args: vec![],
        },
    );
    let e = common::env_with(cfg);
    e.store_credential("ag1", AG, "token-ag1");
    let h = e.home(AG, "ag1");
    std::fs::create_dir_all(&h).unwrap();
    std::fs::write(h.join("mock-mode"), mode).unwrap();
    e
}

#[tokio::test]
async fn a_tos_ban_banner_fails_the_probe_as_tos_suspended() {
    // Google disabled the account: Antigravity says so as a plain assistant
    // chunk with an appeal link, then ends the turn normally.
    // Two candidates the session offers, so a model rejection would move on
    // to the second one (a second `session/prompt`).
    let e = ag_env("antigravity_tos_ban_banner");
    let h = e.home(AG, "ag1");
    let models = serde_json::json!({
        "currentModelId": AG_MODEL,
        "availableModels": [
            {"modelId": AG_MODEL, "name": AG_MODEL},
            {"modelId": "gemini-other", "name": "gemini-other"},
        ],
    });
    std::fs::write(h.join("mock-session-models"), models.to_string()).unwrap();
    let acct = e.config.current().account("ag1").cloned().unwrap();
    let r = probe_account_with(
        &e.harness,
        &acct,
        &candidates(&[AG_MODEL, "gemini-other"]),
        TIMEOUT,
    )
    .await;
    assert_failed(&r, ProbeErrorClass::TosSuspended);
    assert_eq!(
        r.error.as_deref(),
        Some(pill_router_acp::protocol::HARNESS_TOS_BAN_SUMMARY)
    );
    // No other model is tried: the ban is about the account.
    let methods = std::fs::read_to_string(h.join("mock-methods.log")).unwrap_or_default();
    assert_eq!(
        methods.lines().filter(|m| *m == "session/prompt").count(),
        1,
        "{methods}"
    );
    assert_eq!(r.model.as_deref(), Some(AG_MODEL));
}

#[tokio::test]
async fn a_tos_ban_probe_never_marks_the_account_as_serving() {
    use pill_router_acp::health::{HarnessProber, HealthMonitor, TRIGGER_MANUAL};
    use pill_router_core::account_health::HealthState;
    let e = ag_env("antigravity_tos_ban_banner");
    let monitor = std::sync::Arc::new(HealthMonitor::new(
        e.config.clone(),
        e.db.clone(),
        e.pool.clone(),
        std::sync::Arc::new(HarnessProber {
            harness: e.harness.clone(),
        }),
    ));
    let (r, rec) = monitor.probe_now("ag1", TRIGGER_MANUAL).await.unwrap();
    assert!(!r.ok, "{r:?}");
    assert_eq!(r.error_class, Some(ProbeErrorClass::TosSuspended));
    assert_eq!(rec.last_success_at, None);
    assert_eq!(rec.state, HealthState::Broken);
    let stored = e.db.account_health("ag1").unwrap().unwrap();
    assert_eq!(stored.last_success_at, None);
    let last = stored.last_probe.expect("probe stored");
    assert!(!last.ok);
    assert_eq!(last.error_class, Some(ProbeErrorClass::TosSuspended));
    let json = serde_json::to_value(&last).unwrap();
    assert_eq!(json["error_class"], "tos_suspended");
    assert_eq!(json["ok"], false);

    // The same account answering normally passes and is stamped.
    std::fs::write(e.home(AG, "ag1").join("mock-mode"), "ok").unwrap();
    let (r, rec) = monitor.probe_now("ag1", TRIGGER_MANUAL).await.unwrap();
    assert!(r.ok, "{r:?}");
    assert!(rec.last_success_at.is_some());
}
