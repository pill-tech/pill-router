//! A requested speed on a pinned (HTTP bridge) harness session: set through
//! the session's `speed` config option (`codex-acp`'s `fast-mode` select,
//! `claude-agent-acp`'s `fast` on/off select or boolean), the speed the
//! session runs at reported back, and what the option offers recorded for
//! `/v1/capabilities`. A harness without the option, or one refusing it,
//! runs at standard.

mod common;

use common::env;
use pill_router_acp::PromptEvent;
use pill_router_core::SubscriptionProvider;
use pill_router_core::catalog::HarnessSpeeds;
use serde_json::{Value, json};

const MODEL: &str = "claude-opus-5-5";

fn write(e: &common::Env, name: &str, body: &str) {
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(name), body).unwrap();
}

/// What `session/set_config_option` set on `a1`'s harness, in order.
fn set_lines(e: &common::Env) -> Vec<String> {
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    std::fs::read_to_string(home.join("mock-set-config-option"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// `codex-acp`'s speed select.
fn codex_speed(current: &str, values: &[&str]) -> Value {
    let options: Vec<Value> = values
        .iter()
        .map(|v| json!({"value": v, "name": v}))
        .collect();
    json!([{"id": "fast-mode", "name": "Speed", "category": "speed", "type": "select",
        "currentValue": current, "options": options}])
}

/// `claude-agent-acp`'s fast mode, as the select it sends a client without
/// boolean options.
fn claude_fast(current: &str) -> Value {
    json!([{"id": "fast", "name": "Fast mode", "category": "speed", "type": "select",
        "currentValue": current,
        "options": [{"value": "off", "name": "Off"}, {"value": "on", "name": "On"}]}])
}

async fn run(e: &common::Env, speed: Option<&'static str>) -> Option<&'static str> {
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "access-a1");
    let (mut rx, used) = e
        .router
        .run_prompt_on_account_at_speed(
            "a1",
            MODEL,
            MODEL,
            speed,
            vec![json!({"type": "text", "text": "hi"})],
        )
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.push(ev);
    }
    assert!(
        matches!(events.last(), Some(PromptEvent::Done { .. })),
        "{events:?}"
    );
    used
}

fn offer(speeds: &[&str], def: &str) -> Option<HarnessSpeeds> {
    Some(HarnessSpeeds {
        speeds: speeds.iter().map(|s| s.to_string()).collect(),
        default_speed: Some(def.to_string()),
    })
}

#[tokio::test]
async fn codex_speed_select_is_set_to_the_requested_speed() {
    for (asked, set) in [("fast", "fast"), ("ultrafast", "ultrafast")] {
        let e = env("strict_priority");
        let opts = codex_speed("off", &["off", "fast", "ultrafast"]);
        write(&e, "mock-config-options", &opts.to_string());
        assert_eq!(run(&e, Some(asked)).await, Some(asked));
        assert_eq!(set_lines(&e), vec![format!("fast-mode={set}")]);
        assert_eq!(
            e.pool.harness_speeds().get("a1", MODEL),
            offer(&["standard", "fast", "ultrafast"], "standard")
        );
    }
}

#[tokio::test]
async fn claude_fast_mode_is_turned_on_and_ultrafast_runs_at_standard() {
    let e = env("strict_priority");
    write(&e, "mock-config-options", &claude_fast("off").to_string());
    assert_eq!(run(&e, Some("fast")).await, Some("fast"));
    assert_eq!(set_lines(&e), vec!["fast=on".to_string()]);
    assert_eq!(
        e.pool.harness_speeds().get("a1", MODEL),
        offer(&["standard", "fast"], "standard")
    );

    // Not offered: nothing is set, the session runs at standard.
    let e = env("strict_priority");
    write(&e, "mock-config-options", &claude_fast("off").to_string());
    assert_eq!(run(&e, Some("ultrafast")).await, Some("standard"));
    assert!(set_lines(&e).is_empty());
}

#[tokio::test]
async fn a_boolean_speed_option_is_sent_a_boolean() {
    let e = env("strict_priority");
    let opts = json!([{"id": "fast", "name": "Fast mode", "category": "speed",
        "type": "boolean", "currentValue": false}]);
    write(&e, "mock-config-options", &opts.to_string());
    assert_eq!(run(&e, Some("fast")).await, Some("fast"));
    assert_eq!(set_lines(&e), vec!["fast=true".to_string()]);
}

#[tokio::test]
async fn a_requested_standard_turns_a_fast_start_off() {
    let e = env("strict_priority");
    let opts = codex_speed("fast", &["off", "fast"]);
    write(&e, "mock-config-options", &opts.to_string());
    assert_eq!(run(&e, Some("standard")).await, Some("standard"));
    assert_eq!(set_lines(&e), vec!["fast-mode=off".to_string()]);
    // What the session started at is the route's harness default.
    assert_eq!(
        e.pool.harness_speeds().get("a1", MODEL),
        offer(&["standard", "fast"], "fast")
    );
}

#[tokio::test]
async fn no_speed_option_runs_at_standard_and_lists_nothing() {
    let e = env("strict_priority");
    assert_eq!(run(&e, Some("fast")).await, Some("standard"));
    assert!(set_lines(&e).is_empty());
    assert_eq!(e.pool.harness_speeds().get("a1", MODEL), None);
}

#[tokio::test]
async fn a_refused_or_ignored_speed_is_standard() {
    for flag in ["mock-speed-refuse", "mock-speed-ignore"] {
        let e = env("strict_priority");
        let opts = codex_speed("off", &["off", "fast"]);
        write(&e, "mock-config-options", &opts.to_string());
        write(&e, flag, "");
        assert_eq!(run(&e, Some("fast")).await, Some("standard"), "{flag}");
    }
}

#[tokio::test]
async fn no_speed_asked_leaves_the_option_alone_but_records_it() {
    let e = env("strict_priority");
    let opts = codex_speed("off", &["off", "fast"]);
    write(&e, "mock-config-options", &opts.to_string());
    assert_eq!(run(&e, None).await, None);
    assert!(set_lines(&e).is_empty());
    assert_eq!(
        e.pool.harness_speeds().get("a1", MODEL),
        offer(&["standard", "fast"], "standard")
    );
}
