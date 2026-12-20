//! End-to-end: a requested speed through the full server stack (engine ->
//! `AcpBackend` -> ACP router -> mock harness). A `codex-acp` session is set
//! to the speed through its `fast-mode` option and the reply says the speed
//! it runs at; a harness without the option runs at standard with
//! `speed_downgraded`. A Claude Code harness session is set its `fast`
//! option (standard for a client on another wire when fast mode is not
//! allowed there); when Claude Code turns fast mode off before any output
//! (a notice, then a `config_option_update`), the reply says standard with
//! `speed_downgraded`, carries no notice text, and later requests skip the
//! set while the refusal is noted.

mod common;

use axum::http::{HeaderMap, StatusCode};
use common::*;
use pill_router_core::config::HarnessBinary;
use pill_router_core::modality::Modality;
use pill_router_core::{AccountConfig, OAuthCredential, SubscriptionProvider};
use pill_router_proxy::speed::{HEADER_SPEED, SPEED_DOWNGRADED};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

const CODEX: SubscriptionProvider = SubscriptionProvider::Codex;
const CLAUDE: SubscriptionProvider = SubscriptionProvider::ClaudeCode;
/// Served by the Codex harness account `cx-1` only.
const GPT: &str = "gpt-acp";
/// Served by the Claude Code harness account `cc-1` only.
const OPUS: &str = "claude-opus-5-5";
const REASON: &str = "x-pill-router-route-switch-reason";
const WAV_B64: &str = "UklGRiQAAABXQVZFZm10IBAAAAABAAEAQB8AAEAfAAABAAgAZGF0YQAAAAA=";

/// The mock harness on `cc-1` (Claude Code) and a new `cx-1` (Codex), each
/// route on its subscription tier only, so an API tier never masks the
/// harness path. `cx-1` is verified for audio over ACP.
async fn speed_harness() -> Harness {
    let h = harness().await;
    let cx: AccountConfig =
        serde_json::from_value(json!({"id": "cx-1", "provider": "codex", "label": "work"}))
            .unwrap();
    let route: pill_router_core::routing::ModelRoute = serde_json::from_value(json!({
        "model": GPT,
        "tiers": [{"target": {"kind": "subscription_pool", "provider": "codex",
            "accounts": ["cx-1"]}}]
    }))
    .unwrap();
    h.services
        .config
        .update(|c| {
            c.accounts.push(cx.clone());
            c.models.push(route.clone());
            for p in [CODEX, CLAUDE] {
                c.harness.binaries.insert(
                    p,
                    HarnessBinary {
                        path: mock_bin(),
                        args: vec![],
                    },
                );
            }
            c.subscriptions
                .entry(CODEX)
                .or_default()
                .acp_input_modalities
                .insert("gpt-*".into(), vec![Modality::Text, Modality::Audio]);
            let m = c.models.iter_mut().find(|m| m.model == OPUS).unwrap();
            m.tiers.truncate(1);
            c.acp.prompt_timeout_secs = 20;
            Ok(())
        })
        .unwrap();
    h.services
        .db
        .upsert_account("cx-1", CODEX, "work", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "codex-access-value".into(),
        refresh_token: Some("codex-refresh-value".into()),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..Default::default()
    };
    h.services
        .db
        .set_account_credential(
            &h.services.vault,
            "cx-1",
            &cred.to_secret(),
            cred.expires_at,
        )
        .unwrap();
    h
}

fn home(h: &Harness, model: &str) -> PathBuf {
    let (dir, id) = if model == GPT {
        ("codex", "cx-1")
    } else {
        ("claude_code", "cc-1")
    };
    let p = h
        .services
        .config
        .current()
        .server
        .data_dir
        .join("homes")
        .join(dir)
        .join(id);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn write(h: &Harness, model: &str, name: &str, body: &str) {
    std::fs::write(home(h, model).join(name), body).unwrap();
}

/// What `session/set_config_option` set on `model`'s harness, in order.
fn set_lines(h: &Harness, model: &str) -> Vec<String> {
    std::fs::read_to_string(home(h, model).join("mock-set-config-option"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// How many `method` requests `model`'s harness has received.
fn calls(h: &Harness, model: &str, method: &str) -> usize {
    std::fs::read_to_string(home(h, model).join("mock-methods.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| *l == method)
        .count()
}

/// `codex-acp` 2.16's speed select.
fn codex_speed(values: &[&str]) -> String {
    let options: Vec<Value> = values
        .iter()
        .map(|v| json!({"value": v, "name": v}))
        .collect();
    json!([{"id": "fast-mode", "name": "Speed", "category": "speed", "type": "select",
        "currentValue": "off", "options": options}])
    .to_string()
}

/// `claude-agent-acp`'s fast mode, as the select it sends this router.
fn claude_fast() -> String {
    json!([{"id": "fast", "name": "Fast mode", "category": "speed", "type": "select",
        "currentValue": "off",
        "options": [{"value": "off", "name": "Off"}, {"value": "on", "name": "On"}]}])
    .to_string()
}

async fn post(h: &Harness, path: &str, body: Value) -> Resp {
    tokio::time::timeout(
        Duration::from_secs(30),
        send(&h.app, json_req("POST", path, body, &[])),
    )
    .await
    .expect("bridge request must not hang")
}

/// OpenAI chat with `service_tier`.
async fn chat(h: &Harness, model: &str, content: Value, tier: &str) -> Resp {
    post(
        h,
        "/v1/chat/completions",
        json!({"model": model, "service_tier": tier,
            "messages": [{"role": "user", "content": content}]}),
    )
    .await
}

/// Anthropic messages with `speed`.
async fn messages(h: &Harness, model: &str, speed: &str) -> Resp {
    post(
        h,
        "/v1/messages",
        json!({"model": model, "max_tokens": 64, "speed": speed,
            "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await
}

fn header<'h>(h: &'h HeaderMap, name: &str) -> Option<&'h str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

fn assert_ran_at(r: &Resp, speed: &str, downgraded: bool) {
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(header(&r.headers, HEADER_SPEED), Some(speed), "{}", r.text);
    assert_eq!(
        header(&r.headers, REASON) == Some(SPEED_DOWNGRADED),
        downgraded,
        "{:?}",
        r.headers
    );
}

#[tokio::test]
async fn codex_runs_the_requested_speed_and_says_so() {
    let h = speed_harness().await;
    write(
        &h,
        GPT,
        "mock-config-options",
        &codex_speed(&["off", "fast", "ultrafast"]),
    );
    let r = chat(&h, GPT, json!("hi"), "priority").await;
    assert_ran_at(&r, "fast", false);
    assert_eq!(set_lines(&h, GPT), vec!["fast-mode=fast".to_string()]);

    let r = messages(&h, GPT, "fast").await;
    assert_ran_at(&r, "fast", false);
    let r = chat(&h, GPT, json!("hi"), "ultrafast").await;
    assert_ran_at(&r, "ultrafast", false);
    assert_eq!(
        set_lines(&h, GPT),
        vec![
            "fast-mode=fast".to_string(),
            "fast-mode=fast".to_string(),
            "fast-mode=ultrafast".to_string(),
        ]
    );
    // What the option offers feeds `/v1/capabilities`.
    let offered = h.services.pool.harness_speeds().get("cx-1", GPT).unwrap();
    assert_eq!(offered.speeds, vec!["standard", "fast", "ultrafast"]);
}

#[tokio::test]
async fn codex_speed_is_set_on_a_cold_harness_building_a_media_prompt() {
    let h = speed_harness().await;
    write(
        &h,
        GPT,
        "mock-config-options",
        &codex_speed(&["off", "fast"]),
    );
    write(
        &h,
        GPT,
        "mock-prompt-caps",
        &json!({"audio": true}).to_string(),
    );
    assert_eq!(calls(&h, GPT, "initialize"), 0, "the harness starts cold");
    let r = chat(
        &h,
        GPT,
        json!([
            {"type": "text", "text": "listen __echo_blocks__"},
            {"type": "input_audio", "input_audio": {"data": WAV_B64, "format": "wav"}}
        ]),
        "priority",
    )
    .await;
    assert_ran_at(&r, "fast", false);
    let text = r.body["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("blocks=text,audio:audio/wav"), "{text}");
    assert_eq!(calls(&h, GPT, "initialize"), 1);
    assert_eq!(set_lines(&h, GPT), vec!["fast-mode=fast".to_string()]);
}

#[tokio::test]
async fn a_harness_without_the_option_runs_at_standard_downgraded() {
    let h = speed_harness().await;
    let r = chat(&h, GPT, json!("hi"), "priority").await;
    assert_ran_at(&r, "standard", true);
    assert!(set_lines(&h, GPT).is_empty());
    assert_eq!(h.services.pool.harness_speeds().get("cx-1", GPT), None);
    // An option without the speed asked for: standard, downgraded too.
    write(
        &h,
        GPT,
        "mock-config-options",
        &codex_speed(&["off", "fast"]),
    );
    let r = chat(&h, GPT, json!("hi"), "ultrafast").await;
    assert_ran_at(&r, "standard", true);
    assert!(set_lines(&h, GPT).is_empty());
}

/// `/v1/capabilities` speeds of `model`.
async fn caps_speeds(h: &Harness, model: &str) -> Value {
    let r = send(&h.app, get("/v1/capabilities", &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    r.body["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == model)
        .map(|m| m["speeds"].clone())
        .unwrap_or(Value::Null)
}

fn reply_text(r: &Resp) -> String {
    r.body["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn claude_code_harness_runs_fast_mode_and_says_so() {
    let h = speed_harness().await;
    write(&h, OPUS, "mock-config-options", &claude_fast());
    for r in [
        chat(&h, OPUS, json!("hi"), "priority").await,
        chat(&h, OPUS, json!("hi"), "fast").await,
        messages(&h, OPUS, "fast").await,
    ] {
        assert_ran_at(&r, "fast", false);
    }
    assert_eq!(set_lines(&h, OPUS), vec!["fast=on".to_string(); 3]);
    let offered = h.services.pool.harness_speeds().get("cc-1", OPUS).unwrap();
    assert_eq!(offered.speeds, vec!["standard", "fast"]);
    assert_eq!(caps_speeds(&h, OPUS).await, json!(["standard", "fast"]));
}

#[tokio::test]
async fn claude_code_harness_gets_standard_where_fast_mode_is_not_allowed() {
    let h = speed_harness().await;
    write(&h, OPUS, "mock-config-options", &claude_fast());
    // The route lists standard only: a speed from another wire is not sent
    // to Claude Code as fast mode (as over HTTP), nothing is set.
    h.services
        .config
        .update(|c| {
            let m = c.models.iter_mut().find(|m| m.model == OPUS).unwrap();
            m.speeds = vec!["standard".into()];
            Ok(())
        })
        .unwrap();
    let r = chat(&h, OPUS, json!("hi"), "priority").await;
    assert_ran_at(&r, "standard", true);
    assert!(set_lines(&h, OPUS).is_empty());
    // An Anthropic client's own `speed` goes as sent.
    let r = messages(&h, OPUS, "fast").await;
    assert_ran_at(&r, "fast", false);
    assert_eq!(set_lines(&h, OPUS), vec!["fast=on".to_string()]);
}

/// The set's reply says on, then the turn turns fast mode
/// off (a "Fast mode turned off" notice, then a `config_option_update`)
/// before any output.
#[tokio::test]
async fn claude_code_turning_fast_mode_off_reads_standard_downgraded() {
    let h = speed_harness().await;
    write(&h, OPUS, "mock-config-options", &claude_fast());
    write(&h, OPUS, "mock-mode", "fast_mode_off");
    let r = chat(&h, OPUS, json!("hi"), "priority").await;
    assert_ran_at(&r, "standard", true);
    assert_eq!(set_lines(&h, OPUS), vec!["fast=on".to_string()]);
    let text = reply_text(&r);
    assert!(text.contains("echo: hi"), "{text}");
    assert!(!text.contains("Fast mode"), "{text}");
    // The router told the harness it takes notices.
    let caps: Value = serde_json::from_str(
        &std::fs::read_to_string(home(&h, OPUS).join("mock-client-capabilities")).unwrap(),
    )
    .unwrap();
    assert_eq!(caps["session"]["notices"], json!({}));
    // Noted: later requests skip the set and say standard, and
    // capabilities drop fast for the route.
    assert_eq!(caps_speeds(&h, OPUS).await, json!(["standard"]));
    write(&h, OPUS, "mock-mode", "ok");
    for r in [
        chat(&h, OPUS, json!("hi"), "priority").await,
        messages(&h, OPUS, "fast").await,
    ] {
        assert_ran_at(&r, "standard", true);
    }
    assert_eq!(set_lines(&h, OPUS), vec!["fast=on".to_string()]);
    assert_eq!(calls(&h, OPUS, "session/prompt"), 3);
}

#[tokio::test]
async fn fast_mode_turned_off_after_streamed_output_keeps_the_reply_and_skips_the_next() {
    let h = speed_harness().await;
    write(&h, OPUS, "mock-config-options", &claude_fast());
    write(&h, OPUS, "mock-mode", "fast_mode_off_after_output");
    // Streamed output came first: its headers already said fast.
    let r = post(
        &h,
        "/v1/chat/completions",
        json!({"model": OPUS, "service_tier": "priority", "stream": true,
            "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_ran_at(&r, "fast", false);
    assert!(r.text.contains("echo: hi"), "{}", r.text);
    assert!(!r.text.contains("Fast mode"), "{}", r.text);
    // The next request is not set fast.
    write(&h, OPUS, "mock-mode", "ok");
    let r = chat(&h, OPUS, json!("hi"), "priority").await;
    assert_ran_at(&r, "standard", true);
    assert_eq!(set_lines(&h, OPUS), vec!["fast=on".to_string()]);
}

/// A refusal the turn's result reports (after its output) on a non-streamed
/// reply: nothing reached the client until the turn ended, so the reply
/// says standard.
#[tokio::test]
async fn fast_mode_turned_off_at_the_result_of_a_non_streamed_reply_reads_standard() {
    let h = speed_harness().await;
    write(&h, OPUS, "mock-config-options", &claude_fast());
    write(&h, OPUS, "mock-mode", "fast_mode_off_after_output");
    for r in [
        chat(&h, OPUS, json!("hi"), "priority").await,
        messages(&h, OPUS, "fast").await,
    ] {
        assert_ran_at(&r, "standard", true);
        assert!(!r.text.contains("Fast mode"), "{}", r.text);
    }
    // The first turned it off (noted): the second was not set fast.
    assert_eq!(set_lines(&h, OPUS), vec!["fast=on".to_string()]);
}

/// `codex-acp` sends its warnings as `notice` updates once told the router
/// takes them: an HTTP reply carries none.
#[tokio::test]
async fn codex_warnings_never_reach_an_http_reply() {
    let h = speed_harness().await;
    write(&h, GPT, "mock-mode", "codex_warning");
    let r = post(
        &h,
        "/v1/chat/completions",
        json!({"model": GPT, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let text = reply_text(&r);
    assert!(text.contains("echo: hi"), "{text}");
    assert!(!text.contains("Warning"), "{text}");
    let caps: Value = serde_json::from_str(
        &std::fs::read_to_string(home(&h, GPT).join("mock-client-capabilities")).unwrap(),
    )
    .unwrap();
    assert_eq!(caps["session"]["notices"], json!({}));
}
