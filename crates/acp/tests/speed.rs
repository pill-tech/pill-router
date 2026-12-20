//! A requested speed on a pinned (HTTP bridge) harness session: set on a
//! `codex-acp` session through its `speed` config option (`fast-mode`: an
//! `off`/`on` select from 2.8.0, `off`/`fast`/`ultrafast` from 2.16.0), the
//! speed the session runs at reported back, and what the option offers
//! recorded for `/v1/capabilities`. A harness without the option, or one
//! refusing it, runs at standard. Claude Code harness sessions are set
//! their `fast` option too; when Claude Code then turns it off (a
//! `config_option_update` after a "Fast mode turned off" notice) the
//! refusal is noted for the (account, route) and not asked for again.

mod common;

use common::{env_with, mock_bin};
use pill_router_acp::PromptEvent;
use pill_router_core::catalog::HarnessSpeeds;
use pill_router_core::config::HarnessBinary;
use pill_router_core::{RouterConfig, SubscriptionProvider};
use serde_json::{Value, json};

const CODEX: SubscriptionProvider = SubscriptionProvider::Codex;
const CLAUDE: SubscriptionProvider = SubscriptionProvider::ClaudeCode;
/// Served by `cx1` (codex-acp).
const GPT: &str = "gpt-5.5";
/// Served by `cx1` with a `harness_model` to select.
const GPT_PINNED: &str = "gpt-5.5-pinned";
/// Served by `cc1` (claude-agent-acp).
const OPUS: &str = "claude-opus-5-5";

/// A Codex account `cx1` and a Claude Code account `cc1`, both on the mock
/// harness.
fn env() -> common::Env {
    let mut cfg = RouterConfig::parse(
        r#"
        [[accounts]]
        id = "cx1"
        provider = "codex"
        [[accounts]]
        id = "cc1"
        provider = "claude_code"

        [[models]]
        model = "gpt-5.5"
        [[models.tiers]]
        target = { kind = "subscription_pool", provider = "codex", accounts = ["cx1"] }

        [[models]]
        model = "gpt-5.5-pinned"
        [[models.tiers]]
        target = { kind = "subscription_pool", provider = "codex", accounts = ["cx1"], harness_model = "gpt-5.5-codex" }

        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        target = { kind = "subscription_pool", provider = "claude_code", accounts = ["cc1"] }
        "#,
    )
    .unwrap();
    for p in [CODEX, CLAUDE] {
        cfg.harness.binaries.insert(
            p,
            HarnessBinary {
                path: mock_bin(),
                args: vec![],
            },
        );
    }
    env_with(cfg)
}

fn account(model: &str) -> (&'static str, SubscriptionProvider) {
    if model == OPUS {
        ("cc1", CLAUDE)
    } else {
        ("cx1", CODEX)
    }
}

fn write(e: &common::Env, model: &str, name: &str, body: &str) {
    let (id, p) = account(model);
    let home = e.home(p, id);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(name), body).unwrap();
}

/// What `session/set_config_option` set on `model`'s harness, in order.
fn set_lines(e: &common::Env, model: &str) -> Vec<String> {
    let (id, p) = account(model);
    std::fs::read_to_string(e.home(p, id).join("mock-set-config-option"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// `codex-acp` 2.16's speed select.
fn codex_speed(current: &str, values: &[&str]) -> Value {
    let options: Vec<Value> = values
        .iter()
        .map(|v| json!({"value": v, "name": v}))
        .collect();
    json!([{"id": "fast-mode", "name": "Speed", "category": "speed", "type": "select",
        "currentValue": current, "options": options}])
}

/// `codex-acp` 2.8 to 2.15's boolean `fast-mode`, as the `off`/`on` select
/// it sends a client without boolean options (this router).
fn codex_speed_2_8(current: &str) -> Value {
    json!([{"id": "fast-mode", "name": "Fast mode", "category": "speed", "type": "select",
        "currentValue": current,
        "options": [{"value": "off", "name": "Off"}, {"value": "on", "name": "On"}]}])
}

/// `claude-agent-acp`'s fast mode, as the select it sends a client without
/// boolean options.
fn claude_fast(current: &str) -> Value {
    json!([{"id": "fast", "name": "Fast mode", "category": "speed", "type": "select",
        "currentValue": current,
        "options": [{"value": "off", "name": "Off"}, {"value": "on", "name": "On"}]}])
}

async fn try_run(
    e: &common::Env,
    model: &str,
    speed: Option<&'static str>,
) -> Result<Option<&'static str>, pill_router_acp::AcpError> {
    try_run_events(e, model, speed).await.map(|(used, _)| used)
}

/// The speed the bind reports and every event of the turn.
async fn try_run_events(
    e: &common::Env,
    model: &str,
    speed: Option<&'static str>,
) -> Result<(Option<&'static str>, Vec<PromptEvent>), pill_router_acp::AcpError> {
    let (id, p) = account(model);
    e.store_credential(id, p, &format!("access-{id}"));
    let (mut rx, used) = e
        .router
        .run_prompt_on_account_at_speed(
            id,
            model,
            model,
            speed,
            vec![json!({"type": "text", "text": "hi"})],
        )
        .await?;
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.push(ev);
    }
    assert!(
        matches!(events.last(), Some(PromptEvent::Done { .. })),
        "{events:?}"
    );
    Ok((used, events))
}

async fn run(e: &common::Env, model: &str, speed: Option<&'static str>) -> Option<&'static str> {
    try_run(e, model, speed).await.unwrap()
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
        let e = env();
        let opts = codex_speed("off", &["off", "fast", "ultrafast"]);
        write(&e, GPT, "mock-config-options", &opts.to_string());
        assert_eq!(run(&e, GPT, Some(asked)).await, Some(asked));
        assert_eq!(set_lines(&e, GPT), vec![format!("fast-mode={set}")]);
        assert_eq!(
            e.pool.harness_speeds().get("cx1", GPT),
            offer(&["standard", "fast", "ultrafast"], "standard")
        );
    }
}

#[tokio::test]
async fn codex_2_8_fast_mode_is_turned_on_and_ultrafast_runs_at_standard() {
    let e = env();
    write(
        &e,
        GPT,
        "mock-config-options",
        &codex_speed_2_8("off").to_string(),
    );
    assert_eq!(run(&e, GPT, Some("fast")).await, Some("fast"));
    assert_eq!(set_lines(&e, GPT), vec!["fast-mode=on".to_string()]);
    assert_eq!(
        e.pool.harness_speeds().get("cx1", GPT),
        offer(&["standard", "fast"], "standard")
    );

    // Not offered: nothing is set, the session runs at standard.
    let e = env();
    write(
        &e,
        GPT,
        "mock-config-options",
        &codex_speed_2_8("off").to_string(),
    );
    assert_eq!(run(&e, GPT, Some("ultrafast")).await, Some("standard"));
    assert!(set_lines(&e, GPT).is_empty());

    // A session that starts on is turned off for a requested standard.
    let e = env();
    write(
        &e,
        GPT,
        "mock-config-options",
        &codex_speed_2_8("on").to_string(),
    );
    assert_eq!(run(&e, GPT, Some("standard")).await, Some("standard"));
    assert_eq!(set_lines(&e, GPT), vec!["fast-mode=off".to_string()]);
}

#[tokio::test]
async fn a_boolean_speed_option_is_sent_a_boolean() {
    let e = env();
    let opts = json!([{"id": "fast-mode", "name": "Fast mode", "category": "speed",
        "type": "boolean", "currentValue": false}]);
    write(&e, GPT, "mock-config-options", &opts.to_string());
    assert_eq!(run(&e, GPT, Some("fast")).await, Some("fast"));
    assert_eq!(set_lines(&e, GPT), vec!["fast-mode=true".to_string()]);
}

#[tokio::test]
async fn a_requested_standard_turns_a_fast_start_off() {
    let e = env();
    let opts = codex_speed("fast", &["off", "fast"]);
    write(&e, GPT, "mock-config-options", &opts.to_string());
    assert_eq!(run(&e, GPT, Some("standard")).await, Some("standard"));
    assert_eq!(set_lines(&e, GPT), vec!["fast-mode=off".to_string()]);
    // What the session started at is the route's harness default.
    assert_eq!(
        e.pool.harness_speeds().get("cx1", GPT),
        offer(&["standard", "fast"], "fast")
    );
}

#[tokio::test]
async fn no_speed_option_runs_at_standard_and_lists_nothing() {
    let e = env();
    assert_eq!(run(&e, GPT, Some("fast")).await, Some("standard"));
    assert!(set_lines(&e, GPT).is_empty());
    assert_eq!(e.pool.harness_speeds().get("cx1", GPT), None);
}

#[tokio::test]
async fn a_refused_or_ignored_speed_is_standard() {
    for flag in ["mock-speed-refuse", "mock-speed-ignore"] {
        let e = env();
        let opts = codex_speed("off", &["off", "fast"]);
        write(&e, GPT, "mock-config-options", &opts.to_string());
        write(&e, GPT, flag, "");
        assert_eq!(run(&e, GPT, Some("fast")).await, Some("standard"), "{flag}");
    }
}

#[tokio::test]
async fn an_unanswered_speed_set_fails_the_attempt() {
    let e = env();
    let opts = codex_speed("off", &["off", "fast"]);
    write(&e, GPT, "mock-config-options", &opts.to_string());
    write(&e, GPT, "mock-speed-exit", "");
    let err = try_run(&e, GPT, Some("fast")).await.unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("harness failed to set the requested speed"),
        "{msg}"
    );
}

#[tokio::test]
async fn no_speed_asked_leaves_the_option_alone_but_records_it() {
    let e = env();
    let opts = codex_speed("off", &["off", "fast"]);
    write(&e, GPT, "mock-config-options", &opts.to_string());
    assert_eq!(run(&e, GPT, None).await, None);
    assert!(set_lines(&e, GPT).is_empty());
    assert_eq!(
        e.pool.harness_speeds().get("cx1", GPT),
        offer(&["standard", "fast"], "standard")
    );
}

#[tokio::test]
async fn after_a_legacy_set_model_no_speed_offer_is_recorded() {
    // No model option: the harness model is selected with the legacy
    // `session/set_model`, whose answer carries no options, so the speed
    // option read at `session/new` may be another model's.
    let e = env();
    let opts = codex_speed("off", &["off", "fast", "ultrafast"]);
    write(&e, GPT_PINNED, "mock-config-options", &opts.to_string());
    e.pool
        .harness_speeds()
        .record("cx1", GPT_PINNED, offer(&["standard", "fast"], "standard"));
    // The set's own answer still says what the session runs at.
    assert_eq!(run(&e, GPT_PINNED, Some("fast")).await, Some("fast"));
    assert_eq!(
        set_lines(&e, GPT_PINNED),
        vec!["fast-mode=fast".to_string()]
    );
    assert_eq!(e.pool.harness_speeds().get("cx1", GPT_PINNED), None);
}

#[tokio::test]
async fn claude_code_fast_mode_is_set_through_its_option() {
    for (asked, used, set) in [
        ("fast", "fast", vec!["fast=on".to_string()]),
        ("standard", "standard", vec![]),
        // Not offered: standard, nothing set.
        ("ultrafast", "standard", vec![]),
    ] {
        let e = env();
        write(
            &e,
            OPUS,
            "mock-config-options",
            &claude_fast("off").to_string(),
        );
        assert_eq!(run(&e, OPUS, Some(asked)).await, Some(used), "{asked}");
        assert_eq!(set_lines(&e, OPUS), set, "{asked}");
        assert_eq!(
            e.pool.harness_speeds().get("cc1", OPUS),
            offer(&["standard", "fast"], "standard"),
            "{asked}"
        );
    }
}

fn texts(events: &[PromptEvent]) -> String {
    events
        .iter()
        .filter_map(|ev| match ev {
            PromptEvent::Update(u) => u.pointer("/content/text").and_then(Value::as_str),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn claude_code_turning_fast_mode_off_is_noted_and_not_asked_again() {
    let e = env();
    write(
        &e,
        OPUS,
        "mock-config-options",
        &claude_fast("off").to_string(),
    );
    write(&e, OPUS, "mock-mode", "fast_mode_off");
    // The set's reply says on: the bind reports fast.
    let (used, events) = try_run_events(&e, OPUS, Some("fast")).await.unwrap();
    assert_eq!(used, Some("fast"));
    assert_eq!(set_lines(&e, OPUS), vec!["fast=on".to_string()]);
    // The router declared notices, so the harness sent one: it reaches
    // neither the bridge nor the reply text. The update turning the option
    // off does (the bridge reads it for the reply's speed).
    let (id, p) = account(OPUS);
    let caps: Value = serde_json::from_str(
        &std::fs::read_to_string(e.home(p, id).join("mock-client-capabilities")).unwrap(),
    )
    .unwrap();
    assert_eq!(caps["session"]["notices"], json!({}), "{caps}");
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, PromptEvent::Update(u) if u["sessionUpdate"] == "notice")),
        "{events:?}"
    );
    let text = texts(&events);
    assert!(text.contains("echo: hi"), "{text}");
    assert!(!text.contains("Fast mode"), "{text}");
    assert!(
        events.iter().any(|ev| matches!(ev, PromptEvent::Update(u)
            if pill_router_acp::speed::update_speed(u) == Some("standard"))),
        "{events:?}"
    );
    // Noted for this account and route: fast is not offered any more.
    let now = chrono::Utc::now();
    let board = e.pool.harness_speeds();
    assert!(board.refused("cc1", OPUS, "fast", now));
    assert!(!board.refused("cc1", GPT, "fast", now));
    assert_eq!(board.offered("cc1", OPUS, now), None);
    // The next request skips the set and runs at standard.
    assert_eq!(run(&e, OPUS, Some("fast")).await, Some("standard"));
    assert_eq!(set_lines(&e, OPUS), vec!["fast=on".to_string()]);
    // Once the note expires, fast is asked for again.
    board.refuse("cc1", OPUS, "fast", now - chrono::Duration::seconds(1));
    write(&e, OPUS, "mock-mode", "ok");
    assert_eq!(run(&e, OPUS, Some("fast")).await, Some("fast"));
    assert_eq!(set_lines(&e, OPUS).len(), 2);
}

#[tokio::test]
async fn fast_mode_turned_off_after_output_is_still_noted() {
    let e = env();
    write(
        &e,
        OPUS,
        "mock-config-options",
        &claude_fast("off").to_string(),
    );
    write(&e, OPUS, "mock-mode", "fast_mode_off_after_output");
    let (used, events) = try_run_events(&e, OPUS, Some("fast")).await.unwrap();
    assert_eq!(used, Some("fast"));
    assert!(!texts(&events).contains("Fast mode"));
    assert!(
        e.pool
            .harness_speeds()
            .refused("cc1", OPUS, "fast", chrono::Utc::now())
    );
    // A speed option that turns off with no speed asked is no refusal.
    let e = env();
    write(
        &e,
        OPUS,
        "mock-config-options",
        &claude_fast("off").to_string(),
    );
    write(&e, OPUS, "mock-mode", "fast_mode_off");
    assert_eq!(run(&e, OPUS, None).await, None);
    assert!(
        !e.pool
            .harness_speeds()
            .refused("cc1", OPUS, "fast", chrono::Utc::now())
    );
}

#[tokio::test]
async fn after_a_legacy_set_model_the_speed_set_is_always_sent() {
    // The options read at `session/new` are the default model's and start
    // fast (e.g. a `service_tier` in the account's Codex config); the routed
    // model, selected through the legacy `session/set_model`, offers no
    // fast. Their stale `currentValue` is no reason to send nothing: the
    // set goes out and its answer (codex-acp shows standard for a speed the
    // model does not offer) is what the session runs at.
    let e = env();
    let opts = codex_speed("fast", &["off", "fast"]);
    write(&e, GPT_PINNED, "mock-config-options", &opts.to_string());
    write(
        &e,
        GPT_PINNED,
        "mock-speed-answer",
        &codex_speed("off", &["off"]).to_string(),
    );
    assert_eq!(run(&e, GPT_PINNED, Some("fast")).await, Some("standard"));
    assert_eq!(
        set_lines(&e, GPT_PINNED),
        vec!["fast-mode=fast".to_string()]
    );

    // A requested standard turns the session off even when the stale
    // options already say off.
    let e = env();
    let opts = codex_speed("off", &["off", "fast"]);
    write(&e, GPT_PINNED, "mock-config-options", &opts.to_string());
    assert_eq!(
        run(&e, GPT_PINNED, Some("standard")).await,
        Some("standard")
    );
    assert_eq!(set_lines(&e, GPT_PINNED), vec!["fast-mode=off".to_string()]);

    // A refused set reports standard, not the stale start speed.
    let e = env();
    let opts = codex_speed("fast", &["off", "fast"]);
    write(&e, GPT_PINNED, "mock-config-options", &opts.to_string());
    write(&e, GPT_PINNED, "mock-speed-refuse", "");
    assert_eq!(run(&e, GPT_PINNED, Some("fast")).await, Some("standard"));
}
