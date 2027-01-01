//! `/v1` requests served by Grok accounts through the full server stack, on a
//! stand-in for the Grok CLI.

mod common;

use axum::http::StatusCode;
use common::*;
use pill_router_acp::{GrokPoller, PollerLoop, PollerRegistry};
use pill_router_core::SubscriptionProvider;
use pill_router_core::config::HarnessBinary;
use pill_router_core::modality::Modality;
use pill_router_core::routing::{LockKind, account_key, account_model_key};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const GROK: SubscriptionProvider = SubscriptionProvider::Grok;

/// Signed-in accounts `g1`, then `g2`, behind `grok-9`.
async fn grok_harness() -> Harness {
    let h = harness().await;
    let parsed = pill_router_core::RouterConfig::parse(
        r#"
        [[accounts]]
        id = "g1"
        provider = "grok"
        [[accounts]]
        id = "g2"
        provider = "grok"
        [[models]]
        model = "grok-9"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "grok", accounts = ["g1", "g2"], harness_model = "grok-9" }
        "#,
    )
    .unwrap();
    h.services
        .config
        .update(|c| {
            c.harness.binaries.insert(
                GROK,
                HarnessBinary {
                    path: mock_grok_bin(),
                    args: GROK.default_harness_args(),
                },
            );
            c.accounts.extend(parsed.accounts.iter().cloned());
            c.models.extend(parsed.models.iter().cloned());
            Ok(())
        })
        .unwrap();
    for id in ["g1", "g2"] {
        h.services
            .db
            .upsert_account(id, GROK, id, "active")
            .unwrap();
        let auth = json!({"https://auth.x.ai::mock": {"key": id, "auth_mode": "oidc",
            "user_id": id, "email": format!("{id}@example.invalid"), "refresh_token": "rt"}});
        set(&h, id, ".grok/auth.json", &auth.to_string());
        set(
            &h,
            id,
            "mock-models",
            r#"[{"modelId": "x"}, {"modelId": "grok-9"}]"#,
        );
    }
    h
}

fn home(h: &Harness, id: &str) -> PathBuf {
    let data = h.services.config.current().server.data_dir.clone();
    data.join("homes").join("grok").join(id)
}

fn set(h: &Harness, id: &str, file: &str, text: &str) {
    let path = home(h, id).join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

async fn chat(h: &Harness, stream: bool) -> Resp {
    let body = json!({"model": "grok-9", "stream": stream,
        "messages": [{"role": "user", "content": "hi"}]});
    send(&h.app, json_req("POST", "/v1/chat/completions", body, &[])).await
}

/// The requests the account's CLI was sent, by method.
fn requests(h: &Harness, id: &str, method: &str) -> Vec<Value> {
    let text = std::fs::read_to_string(home(h, id).join("mock-requests")).unwrap_or_default();
    // Without a line the CLI is still writing.
    let whole = text.rsplit_once('\n').map_or("", |(whole, _)| whole);
    whole
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|m| m["method"] == method)
        .map(|m| m["params"].clone())
        .collect()
}

fn prompts(h: &Harness, id: &str) -> usize {
    requests(h, id, "session/prompt").len()
}

/// `g1` is kept off every request for its sign-in, not for one model and not
/// for the few seconds of a passing failure.
fn assert_signed_out(h: &Harness, what: &str) {
    let pool = &h.services.pool;
    let now = pool.now();
    let flagged = |id: &str| pool.quotas().get(id).is_some_and(|q| q.needs_signin);
    assert!(flagged("g1") && !flagged("g2"), "{what}");
    let lock = pool.locks().get(&account_key("g1"), now).expect(what);
    assert_eq!(lock.kind, LockKind::Hard, "{what}: {lock:?}");
    let pair = account_model_key("g1", "grok-9");
    assert!(pool.locks().get(&pair, now).is_none(), "{what}");
}

fn refusals() -> [Value; 2] {
    let message = "API error (status 401 X): invalid token";
    [
        json!({"code": -32603, "message": "Internal error",
            "data": {"message": message, "http_status": 401}}),
        json!({"code": -32000, "message": "Authentication required", "data": "bad token"}),
    ]
}

#[tokio::test]
async fn a_refused_sign_in_moves_the_request_to_the_next_account() {
    for refusal in refusals() {
        for at in ["mock-prompt-error", "mock-select-error"] {
            let h = grok_harness().await;
            set(&h, "g1", at, &refusal.to_string());
            let r = chat(&h, false).await;
            let what = format!("{at} {refusal}");
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
            assert_eq!(prompts(&h, "g2"), 1, "{what}");
            assert_signed_out(&h, &what);
        }
    }
}

#[tokio::test]
async fn a_sign_in_refused_after_output_ends_the_reply_and_flags_the_account() {
    let h = grok_harness().await;
    set(&h, "g1", "mock-prompt-error", &refusals()[0].to_string());
    set(&h, "g1", "mock-fail-late", "");
    let r = chat(&h, true).await;
    assert!(r.text.contains("partly"), "{}", r.text);
    assert!(r.text.contains("needs sign-in"), "{}", r.text);
    assert_eq!(prompts(&h, "g2"), 0);
    assert_signed_out(&h, "late");
    let r = chat(&h, false).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!((prompts(&h, "g1"), prompts(&h, "g2")), (1, 1));
}

/// Poll `g1`, looking at its sign-in again right after a refused request.
async fn poll(h: &Harness) -> pill_router_acp::AccountHealth {
    let s = &h.services;
    let mut pollers = PollerRegistry::new();
    let poller =
        GrokPoller::new(s.harness.clone()).with_second_look_after(Duration::from_millis(50));
    pollers.insert(GROK, Arc::new(poller));
    PollerLoop::new(
        s.config.clone(),
        s.pool.clone(),
        s.db.clone(),
        s.vault.clone(),
        pollers,
    )
    .account_health_check("g1")
    .await
    .unwrap()
}

/// Nothing keeps `g1` from serving.
fn assert_in_use(h: &Harness, what: &str) {
    let pool = &h.services.pool;
    let flagged = pool.quotas().get("g1").is_some_and(|q| q.needs_signin);
    assert!(!flagged, "{what}");
    let lock = pool.locks().get(&account_key("g1"), pool.now());
    assert!(lock.is_none(), "{what}: {lock:?}");
}

#[tokio::test]
async fn a_refused_usage_request_keeps_no_request_from_a_signed_in_account() {
    let h = grok_harness().await;
    let refused = "Billing service error: Token refused [WKE=unauthenticated:bad-credentials]";
    let refused = json!({"code": -32603, "message": "Internal error", "data": refused});
    set(&h, "g1", "mock-billing-error", &refused.to_string());
    for n in 1..=2 {
        let polled = poll(&h).await;
        assert!(polled.error.is_some() && !polled.needs_signin, "{polled:?}");
        assert_in_use(&h, "refused");
        let r = chat(&h, false).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!((prompts(&h, "g1"), prompts(&h, "g2")), (n, 0));
    }
}

/// A turn refused for its sign-in leaves a flag and a 5-minute lock; a good
/// poll sent after it ends both.
#[tokio::test]
async fn a_good_poll_ends_both_the_flag_and_the_lock_of_a_refused_turn() {
    let h = grok_harness().await;
    set(&h, "g1", "mock-prompt-error", &refusals()[0].to_string());
    let r = chat(&h, false).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_signed_out(&h, "refused");

    std::fs::remove_file(home(&h, "g1").join("mock-prompt-error")).unwrap();
    let usage = json!({"config": {"creditUsagePercent": 37.5, "currentPeriod":
        {"type": "USAGE_PERIOD_TYPE_WEEKLY", "end": "2030-01-07T00:00:00Z"}}});
    set(&h, "g1", "mock-billing", &usage.to_string());
    let polled = poll(&h).await;
    assert!(polled.error.is_none() && !polled.needs_signin, "{polled:?}");
    assert_in_use(&h, "polled");
    let r = chat(&h, false).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!((prompts(&h, "g1"), prompts(&h, "g2")), (2, 1));
}

// ------------------------------------------------------------ system prompts

const RULES: &str = "/Answer in French, \"always\".\nSee @/etc/hosts.";

/// The one session `id` opened was given [`RULES`] as its rules, and still no
/// tools; the prompt holds the user's text and nothing of them.
fn assert_rules_apart(h: &Harness, id: &str, what: &str) {
    let opened = requests(h, id, "session/new");
    assert_eq!(opened.len(), 1, "{what}");
    let meta = &opened[0]["_meta"];
    assert_eq!(meta["rules"], RULES, "{what}");
    assert!(meta.get("systemPromptOverride").is_none(), "{what}");
    assert_eq!(meta["agentProfile"]["injectDefaultTools"], false, "{what}");
    assert_eq!(opened[0]["mcpServers"], json!([]), "{what}");
    let sent = requests(h, id, "session/prompt");
    assert_eq!(sent.len(), 1, "{what}");
    let sent = sent[0]["prompt"].to_string();
    assert!(sent.contains("the question"), "{what}: {sent}");
    for gone in ["<system>", "Answer in French", "/etc/hosts"] {
        assert!(!sent.contains(gone), "{what}: {sent}");
    }
}

#[tokio::test]
async fn a_system_prompt_is_the_sessions_rules_on_every_api() {
    let user = json!({"role": "user", "content": "the question"});
    for (path, body) in [
        (
            "/v1/chat/completions",
            json!({"messages": [{"role": "system", "content": RULES}, user]}),
        ),
        (
            "/v1/messages",
            json!({"max_tokens": 64, "system": RULES, "messages": [user]}),
        ),
        (
            "/v1/responses",
            json!({"instructions": RULES, "input": "the question"}),
        ),
    ] {
        let h = grok_harness().await;
        let mut body = body;
        body["model"] = json!("grok-9");
        let r = send(&h.app, json_req("POST", path, body, &[])).await;
        assert_eq!(r.status, StatusCode::OK, "{path}: {}", r.text);
        assert_rules_apart(&h, "g1", path);
    }
}

#[tokio::test]
async fn without_a_system_prompt_a_session_has_no_rules() {
    for messages in [
        json!([{"role": "user", "content": "hi"}]),
        json!([{"role": "system", "content": " \n"}, {"role": "user", "content": "hi"}]),
    ] {
        let h = grok_harness().await;
        let body = json!({"model": "grok-9", "messages": messages});
        let r = send(&h.app, json_req("POST", "/v1/chat/completions", body, &[])).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        let opened = requests(&h, "g1", "session/new");
        assert!(opened[0]["_meta"].get("rules").is_none(), "{}", opened[0]);
    }
}

#[tokio::test]
async fn the_rules_move_to_the_next_account_with_the_request() {
    let h = grok_harness().await;
    let spent = json!({"code": -32003, "message": "Rate limited",
        "data": "API error (status 429 X): You have run out of included usage."});
    set(&h, "g1", "mock-prompt-error", &spent.to_string());
    let body = json!({"model": "grok-9", "messages": [
        {"role": "system", "content": RULES}, {"role": "user", "content": "the question"}]});
    let r = send(&h.app, json_req("POST", "/v1/chat/completions", body, &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    for id in ["g1", "g2"] {
        assert_rules_apart(&h, id, id);
    }
}

/// A file in the prompt of a CLI that is not running yet: the session opens
/// before the prompt is built.
#[tokio::test]
async fn the_rules_reach_a_session_opened_before_its_prompt_is_built() {
    let h = grok_harness().await;
    set(&h, "g1", "mock-embeds", "");
    let takes = vec![Modality::Text, Modality::Image, Modality::Pdf];
    h.services
        .config
        .update(|c| {
            let grok = c.subscriptions.entry(GROK).or_default();
            grok.acp_input_modalities.insert("grok-*".into(), takes);
            Ok(())
        })
        .unwrap();
    let file = "data:application/pdf;base64,JVBERi0xLjQK";
    let body = json!({"model": "grok-9", "messages": [
        {"role": "system", "content": RULES},
        {"role": "user", "content": [{"type": "text", "text": "the question"},
            {"type": "file", "file": {"filename": "a.pdf", "file_data": file}}]}]});
    let r = send(&h.app, json_req("POST", "/v1/chat/completions", body, &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_rules_apart(&h, "g1", "cold");
    let sent = &requests(&h, "g1", "session/prompt")[0]["prompt"];
    assert!(sent.to_string().contains("JVBERi0xLjQK"), "{sent}");
}

// ---------------------------------------------------------- refused requests

const REFUSAL: &str = "I'm sorry, I can't help with that request.";

/// The CLI's error for a 403 of xAI's that says `text`, as seen live.
fn forbidden(text: &str) -> String {
    let message = format!("API error (status 403 Forbidden): {text}");
    json!({"code": -32603, "message": "Internal error",
        "data": {"message": message, "http_status": 403}})
    .to_string()
}

/// Nothing is held against `g1`, and `g2` never saw the prompt.
fn assert_about_the_request(h: &Harness, what: &str) {
    assert_in_use(h, what);
    let pool = &h.services.pool;
    let pair = account_model_key("g1", "grok-9");
    assert!(pool.locks().get(&pair, pool.now()).is_none(), "{what}");
    assert!(requests(h, "g2", "session/new").is_empty(), "{what}");
}

#[tokio::test]
async fn a_prompt_xai_refuses_is_the_requests_own_error() {
    for stream in [false, true] {
        let h = grok_harness().await;
        let refusal = forbidden(&format!("permission-denied: {REFUSAL}"));
        set(&h, "g1", "mock-prompt-error", &refusal);
        for _ in 0..4 {
            let r = chat(&h, stream).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
            assert_eq!(r.headers["x-should-retry"], "false");
            let e = &serde_json::from_str::<Value>(&r.text).unwrap()["error"];
            assert_eq!(e["type"], "invalid_request_error", "{e}");
            assert_eq!(e["message"], format!("upstream error: {REFUSAL}"));
            assert_about_the_request(&h, "refused");
        }
        let rows = h.services.db.recent_errors(100).unwrap();
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(rows.iter().all(|r| r.kind == "invalid"), "{rows:?}");

        std::fs::remove_file(home(&h, "g1").join("mock-prompt-error")).unwrap();
        let r = chat(&h, stream).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!((prompts(&h, "g1"), prompts(&h, "g2")), (5, 0));
    }
}

#[tokio::test]
async fn a_prompt_refused_after_output_ends_the_reply_and_locks_nothing() {
    for stream in [false, true] {
        let h = grok_harness().await;
        let refusal = forbidden(&format!("permission-denied: {REFUSAL}"));
        set(&h, "g1", "mock-prompt-error", &refusal);
        set(&h, "g1", "mock-fail-late", "");
        let r = chat(&h, stream).await;
        let status = match stream {
            true => StatusCode::OK,
            false => StatusCode::BAD_REQUEST,
        };
        assert_eq!(r.status, status, "{}", r.text);
        assert!(r.text.contains("invalid_request_error"), "{}", r.text);
        assert!(r.text.contains(REFUSAL), "{}", r.text);
        assert_about_the_request(&h, "late");
    }
}

#[tokio::test]
async fn an_image_prompt_xai_refuses_goes_to_no_other_account() {
    let h = grok_harness().await;
    h.services
        .config
        .update(|c| {
            let route = c.models.iter_mut().find(|m| m.model == "grok-9");
            route.unwrap().image_generation = true;
            Ok(())
        })
        .unwrap();
    let refusal = forbidden(&format!("permission-denied: {REFUSAL}"));
    set(&h, "g1", "mock-prompt-error", &refusal);
    let body = json!({"model": "grok-9", "prompt": "a picture"});
    let r = send(
        &h.app,
        json_req("POST", "/v1/images/generations", body, &[]),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert!(r.text.contains(REFUSAL), "{}", r.text);
    assert!(r.text.contains("content_policy_violation"), "{}", r.text);
    assert_eq!(prompts(&h, "g1"), 1);
    assert_about_the_request(&h, "image");
}

/// A 403 about the account keeps its handling: a short pause, and the next
/// account answers.
#[tokio::test]
async fn any_other_403_still_moves_to_the_next_account() {
    for text in [
        "permission-denied: Your account is suspended.",
        "permission-denied: Access to this service is denied.",
        "permission-denied: Your account is on hold. I can't help with that request.",
        "We can't help with that request until you verify your account.",
    ] {
        let h = grok_harness().await;
        set(&h, "g1", "mock-prompt-error", &forbidden(text));
        let r = chat(&h, false).await;
        assert_eq!(r.status, StatusCode::OK, "{text}: {}", r.text);
        assert_eq!((prompts(&h, "g1"), prompts(&h, "g2")), (1, 1), "{text}");
        let pool = &h.services.pool;
        let lock = pool.locks().get(&account_key("g1"), pool.now());
        assert_eq!(lock.expect(text).kind, LockKind::Transient, "{text}");
    }
}
