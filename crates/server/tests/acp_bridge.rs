//! End-to-end: HTTP `/v1/chat/completions` -> ACP harness (mock) through the
//! full server stack, including the headless permission auto-cancel path.

mod common;

use axum::http::StatusCode;
use common::*;
use pill_router_core::SubscriptionProvider;
use pill_router_core::config::HarnessBinary;
use pill_router_core::routing::TierTarget;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

async fn acp_harness() -> Harness {
    let h = harness().await;
    let bin = mock_bin();
    h.services
        .config
        .update(|c| {
            c.harness.binaries.insert(
                SubscriptionProvider::ClaudeCode,
                HarnessBinary {
                    path: bin.clone(),
                    args: vec![],
                },
            );
            // Subscription tier only, so an API fallback can never mask a bridge failure.
            let m = c
                .models
                .iter_mut()
                .find(|m| m.model == "claude-opus-5-5")
                .unwrap();
            m.tiers.truncate(1);
            c.acp.prompt_timeout_secs = 20;
            Ok(())
        })
        .unwrap();
    h
}

fn home(h: &Harness, account: &str) -> PathBuf {
    h.services
        .config
        .current()
        .server
        .data_dir
        .join("homes")
        .join("claude_code")
        .join(account)
}

fn content(r: &Resp) -> String {
    r.body["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn chat_completions_through_acp_harness() {
    let h = acp_harness().await;
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        send(
            &h.app,
            json_req(
                "POST",
                "/v1/chat/completions",
                json!({"model": "claude-opus-5-5", "messages": [
                    {"role": "user", "content": "hello bridge __echo_model__"}
                ]}),
                &[],
            ),
        ),
    )
    .await
    .expect("bridge request must not hang");
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let text = content(&r);
    assert!(text.contains("hello bridge"), "{text}");
    // The requested model reaches the harness.
    assert!(
        text.contains("model=") && !text.contains("model=none"),
        "{text}"
    );
    assert_no_secrets(&r.text);
}

#[tokio::test]
async fn harness_permission_request_is_auto_cancelled_without_hanging() {
    let h = acp_harness().await;
    let dir = home(&h, "cc-1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mock-mode"), "permission").unwrap();
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        send(
            &h.app,
            json_req(
                "POST",
                "/v1/chat/completions",
                json!({"model": "claude-opus-5-5", "messages": [
                    {"role": "user", "content": "please write a file __permission__"}
                ]}),
                &[],
            ),
        ),
    )
    .await
    .expect("a permission request must be auto-cancelled, never hang");
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let text = content(&r);
    assert!(text.contains("cancel"), "{text}");
}

#[tokio::test]
async fn client_tools_on_acp_route_are_a_clean_400() {
    let h = acp_harness().await;
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/v1/chat/completions",
            json!({
                "model": "claude-opus-5-5",
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [{"type": "function", "function": {
                    "name": "lookup", "parameters": {"type": "object", "properties": {}}
                }}]
            }),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert!(r.text.contains("tools"), "{}", r.text);
}

fn chat_with_tools(model: &str) -> axum::http::Request<axum::body::Body> {
    json_req(
        "POST",
        "/v1/chat/completions",
        json!({
            "model": model,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {
                "name": "lookup", "parameters": {"type": "object", "properties": {}}
            }}]
        }),
        &[],
    )
}

#[tokio::test]
async fn client_tools_skip_the_harness_tier_and_fail_over_to_api() {
    // Default route: [subscription tier, API tier].
    let h = harness().await;
    let r = send(&h.app, chat_with_tools("claude-opus-5-5")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(content(&r), "pong");
    let now = h.services.pool.now();
    assert!(
        h.services.pool.locks().get("acct:cc-1", now).is_none(),
        "the subscription account must not be locked for a tools request"
    );
}

#[tokio::test]
async fn missing_harness_binary_does_not_hard_lock_the_account() {
    let h = acp_harness().await;
    h.services
        .config
        .update(|c| {
            c.harness.binaries.insert(
                SubscriptionProvider::ClaudeCode,
                HarnessBinary {
                    path: "/nonexistent/harness-binary".into(),
                    args: vec![],
                },
            );
            Ok(())
        })
        .unwrap();
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/v1/chat/completions",
            json!({"model": "claude-opus-5-5", "messages": [{"role": "user", "content": "hi"}]}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    let now = h.services.pool.now();
    if let Some(lock) = h.services.pool.locks().get("acct:cc-1", now) {
        assert_eq!(lock.kind, pill_router_core::routing::LockKind::Transient);
        assert!(lock.until < now + chrono::Duration::minutes(5), "{lock:?}");
    }
}

#[tokio::test]
async fn full_harness_account_is_skipped_at_once_without_a_lock() {
    let h = acp_harness().await;
    // Two Claude Code accounts in priority order; one session slot each.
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
            c.acp.max_concurrent_sessions_per_account = 1;
            c.accounts.push(
                extra
                    .accounts
                    .iter()
                    .find(|a| a.id == "cc-2")
                    .unwrap()
                    .clone(),
            );
            let m = c
                .models
                .iter_mut()
                .find(|m| m.model == "claude-opus-5-5")
                .unwrap();
            m.tiers = extra.models[0].tiers.clone();
            Ok(())
        })
        .unwrap();
    // cc-1's only slot is held by a turn that does not end.
    let dir = home(&h, "cc-1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mock-mode"), "hang").unwrap();
    let _busy = h
        .services
        .acp
        .run_prompt_on_account(
            "cc-1",
            "claude-opus-5-5",
            vec![json!({"type": "text", "text": "busy"})],
        )
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        send(
            &h.app,
            json_req(
                "POST",
                "/v1/chat/completions",
                json!({"model": "claude-opus-5-5", "messages": [{"role": "user", "content": "hello spill"}]}),
                &[],
            ),
        ),
    )
    .await
    .expect("bridge request must not hang");
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let text = content(&r);
    assert!(text.contains("hello spill"), "{text}");
    // Served by cc-2 right away; cc-1 was skipped, not locked.
    assert!(
        text.contains(&home(&h, "cc-2").display().to_string()),
        "{text}"
    );
    assert!(started.elapsed() < Duration::from_secs(20));
    let now = h.services.pool.now();
    assert!(h.services.pool.locks().get("acct:cc-1", now).is_none());
}

#[tokio::test]
async fn harness_quota_reset_time_reaches_the_account_lock() {
    let h = acp_harness().await;
    let dir = home(&h, "cc-1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mock-mode"), "quota").unwrap();
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/v1/chat/completions",
            json!({"model": "claude-opus-5-5", "messages": [{"role": "user", "content": "hi"}]}),
            &[],
        ),
    )
    .await;
    assert_ne!(r.status, StatusCode::OK, "{}", r.text);
    let now = h.services.pool.now();
    let lock = h.services.pool.locks().get("acct:cc-1", now).unwrap();
    assert_eq!(lock.kind, pill_router_core::routing::LockKind::Hard);
    let want: chrono::DateTime<chrono::Utc> = "2030-01-01T00:00:00Z".parse().unwrap();
    assert_eq!(lock.until, want);
}

/// Every event of one backend stream, failing on a stream error.
async fn drain(stream: pill_router_proxy::CanonicalStream) -> Vec<pill_router_proxy::StreamEvent> {
    use futures::StreamExt;
    tokio::time::timeout(Duration::from_secs(30), stream.collect::<Vec<_>>())
        .await
        .expect("harness stream must end")
        .into_iter()
        .map(|r| r.expect("no stream error"))
        .collect()
}

#[tokio::test]
async fn tool_call_images_reach_image_requests_once_and_never_chat() {
    use pill_router::acp_backend::AcpBackend;
    use pill_router_proxy::{
        CanonMessage, CanonicalRequest, ContentPart, ExecContext, Role, StreamEvent,
        SubscriptionBackend,
    };
    let h = acp_harness().await;
    let dir = home(&h, "cc-1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mock-mode"), "tool_image").unwrap();
    let backend = AcpBackend::new(h.services.acp.clone());
    let account = h.services.config.current().account("cc-1").unwrap().clone();
    let req = CanonicalRequest {
        model: "claude-opus-5-5".into(),
        messages: vec![CanonMessage {
            role: Role::User,
            content: vec![ContentPart::Text {
                text: "draw a lighthouse".into(),
            }],
        }],
        stream: true,
        ..Default::default()
    };
    let ctx = ExecContext {
        private: false,
        session: None,
        sent_at: h.services.pool.now(),
        model: "claude-opus-5-5".into(),
        requested_model: "claude-opus-5-5".into(),
        speed: None,
        speed_used: Default::default(),
    };
    let is_image = |e: &StreamEvent| matches!(e, StreamEvent::ImageOutput { .. });
    let text = |evs: &[StreamEvent]| {
        evs.iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>()
    };

    // Chat: tool-call images never become assistant images. The one image
    // left is the reply's own image chunk (unchanged on chat); a leaked
    // tool-call image would add three more (chat never dedupes).
    let chat = drain(backend.execute(&account, &req, &ctx).await.unwrap()).await;
    assert_eq!(text(&chat), "image ready", "{chat:?}");
    let chat_images: Vec<_> = chat.iter().filter(|e| is_image(e)).collect();
    assert_eq!(chat_images.len(), 1, "{chat:?}");
    assert!(
        matches!(chat.last(), Some(StreamEvent::Stop { reason }) if reason == "end_turn"),
        "{chat:?}"
    );

    // Images: the tool's image once, across both tool calls, the update
    // that resends it and the reply's echo.
    let images = drain(backend.execute_images(&account, &req, &ctx).await.unwrap()).await;
    let got: Vec<_> = images.iter().filter(|e| is_image(e)).cloned().collect();
    assert_eq!(
        got,
        vec![StreamEvent::ImageOutput {
            media_type: "image/png".into(),
            data: "iVBORw0KGgo=".into(),
        }],
        "{images:?}"
    );
    assert_eq!(text(&images), "image ready", "{images:?}");
    assert!(
        matches!(images.last(), Some(StreamEvent::Stop { reason }) if reason == "end_turn"),
        "{images:?}"
    );
}

/// Canonical route names an alias-only key must never see.
const CANON_CHAT: &str = "canonical-bridge-secret";
const CANON_IMAGE: &str = "canonical-image-secret";
const ALIAS_CHAT: &str = "public-alias";
const ALIAS_IMAGE: &str = "public-image-alias";

/// The ACP harness behind alias-only routes, with data-plane keys required.
/// Returns the bearer header of a key allowed only the two aliases.
async fn alias_bridge() -> (Harness, String) {
    use pill_router_core::config::ApiAuthMode;
    use pill_router_core::storage::NewApiKey;
    let h = acp_harness().await;
    h.services
        .config
        .update(|c| {
            c.auth.api = ApiAuthMode::ApiKeys;
            let m = c
                .models
                .iter_mut()
                .find(|m| m.model == "claude-opus-5-5")
                .unwrap();
            m.model = CANON_CHAT.into();
            m.aliases = vec![ALIAS_CHAT.into()];
            let mut img = m.clone();
            img.model = CANON_IMAGE.into();
            img.aliases = vec![ALIAS_IMAGE.into()];
            img.image_generation = true;
            c.models.push(img);
            Ok(())
        })
        .unwrap();
    let (_, key) = h
        .services
        .db
        .create_api_key(&NewApiKey {
            name: "alias-only".into(),
            allowed_models: vec![ALIAS_CHAT.into(), ALIAS_IMAGE.into()],
            ..Default::default()
        })
        .unwrap();
    let bearer = format!("Bearer {}", key.expose());
    (h, bearer)
}

fn assert_no_internal_names(what: &str, text: &str) {
    for name in [CANON_CHAT, CANON_IMAGE, "cc-1", "acct:"] {
        assert!(!text.contains(name), "{what} leaked `{name}`: {text}");
    }
    assert_no_secrets(text);
}

/// `(path, body)` of a chat, responses, messages and images request for `alias`.
fn alias_requests(prompt: &str) -> Vec<(&'static str, serde_json::Value)> {
    vec![
        (
            "/v1/chat/completions",
            json!({"model": ALIAS_CHAT, "messages": [{"role": "user", "content": prompt}]}),
        ),
        (
            "/v1/responses",
            json!({"model": ALIAS_CHAT, "input": prompt}),
        ),
        (
            "/v1/messages",
            json!({"model": ALIAS_CHAT, "max_tokens": 64,
                   "messages": [{"role": "user", "content": prompt}]}),
        ),
        (
            "/v1/images/generations",
            json!({"model": ALIAS_IMAGE, "prompt": prompt}),
        ),
    ]
}

#[tokio::test]
async fn alias_only_key_bridge_success_echoes_the_alias() {
    let (h, bearer) = alias_bridge().await;
    for (path, body) in alias_requests("hello alias __echo_model__") {
        if path == "/v1/images/generations" {
            continue;
        }
        let r = tokio::time::timeout(
            Duration::from_secs(30),
            send(
                &h.app,
                json_req("POST", path, body, &[("authorization", &bearer)]),
            ),
        )
        .await
        .expect("bridge request must not hang");
        assert_eq!(r.status, StatusCode::OK, "{path}: {}", r.text);
        assert_eq!(r.body["model"], ALIAS_CHAT, "{path}: {}", r.text);
        // The harness itself still runs the canonical model.
        assert!(
            r.text.contains(&format!("model={CANON_CHAT}")),
            "{path}: {}",
            r.text
        );
    }
}

#[tokio::test]
async fn alias_only_key_bridge_failures_never_name_the_canonical_model_or_account() {
    for (path, body) in alias_requests("hi") {
        // A fresh router per endpoint: no lock left by an earlier failure.
        let (h, bearer) = alias_bridge().await;
        // Every harness rejects the configured harness model.
        h.services
            .config
            .update(|c| {
                for m in &mut c.models {
                    for t in &mut m.tiers {
                        if let pill_router_core::routing::TierTarget::SubscriptionPool {
                            harness_model,
                            ..
                        } = &mut t.target
                        {
                            *harness_model = Some("bad-harness-secret".into());
                        }
                    }
                }
                Ok(())
            })
            .unwrap();
        let alias = body["model"].as_str().unwrap().to_string();
        let r = tokio::time::timeout(
            Duration::from_secs(30),
            send(
                &h.app,
                json_req("POST", path, body, &[("authorization", &bearer)]),
            ),
        )
        .await
        .expect("bridge request must not hang");
        // The harness rejected the model itself: a client error scoped to
        // the model (the account keeps serving everything else), never a
        // retryable 503.
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{path}: {}", r.text);
        assert!(r.text.contains(&alias), "{path}: {}", r.text);
        assert!(!r.text.contains("bad-harness-secret"), "{path}: {}", r.text);
        assert_no_internal_names(path, &r.text);
        // Operators keep the full detail.
        let errs = h.services.db.recent_errors(100).unwrap();
        assert!(
            errs.iter()
                .any(|e| e.message.contains("bad-harness-secret")),
            "{path}: {errs:?}"
        );
    }
}

#[tokio::test]
async fn bridge_on_a_disabled_or_unknown_account_never_names_it() {
    use pill_router::acp_backend::AcpBackend;
    use pill_router_proxy::{
        CanonMessage, CanonicalRequest, ContentPart, ExecContext, ExecError, Role,
        SubscriptionBackend,
    };
    let (h, _) = alias_bridge().await;
    let backend = AcpBackend::new(h.services.acp.clone());
    let req = CanonicalRequest {
        model: CANON_CHAT.into(),
        messages: vec![CanonMessage {
            role: Role::User,
            content: vec![ContentPart::Text { text: "hi".into() }],
        }],
        stream: true,
        ..Default::default()
    };
    let ctx = ExecContext {
        private: false,
        session: None,
        sent_at: h.services.pool.now(),
        model: CANON_CHAT.into(),
        requested_model: ALIAS_CHAT.into(),
        speed: None,
        speed_used: Default::default(),
    };
    let mut account = h.services.config.current().account("cc-1").unwrap().clone();

    // Unknown to the live config: removed, so there is nothing to lock.
    account.id = "cc-1-gone".into();
    let Err(err) = backend.execute(&account, &req, &ctx).await else {
        panic!("an unknown account must fail");
    };
    let msg = err.to_string();
    assert!(matches!(err, ExecError::Busy(_)), "{msg}");
    assert!(!msg.contains("cc-1-gone"), "{msg}");
    assert_no_internal_names("unknown account", &msg);

    // Disabled in the live config.
    h.services
        .config
        .update(|c| {
            c.accounts
                .iter_mut()
                .find(|a| a.id == "cc-1")
                .unwrap()
                .enabled = false;
            Ok(())
        })
        .unwrap();
    account.id = "cc-1".into();
    let Err(err) = backend.execute(&account, &req, &ctx).await else {
        panic!("a disabled account must fail");
    };
    let msg = err.to_string();
    assert!(msg.contains(ALIAS_CHAT), "{msg}");
    assert_no_internal_names("disabled account", &msg);
}

#[tokio::test]
async fn healthz_and_accounts_report_harness_metrics_without_account_ids_on_healthz() {
    let h = acp_harness().await;
    let health = send(&h.app, get("/healthz", &[])).await;
    assert_eq!(health.status, StatusCode::OK);
    assert_eq!(
        health.body,
        json!({"ok": true, "in_flight": 0,
               "acp": {"sessions_in_use": 0, "draining_count": 0, "unclosed_sessions": 0}})
    );

    // A turn that does not end holds one harness session on cc-1.
    let dir = home(&h, "cc-1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mock-mode"), "hang").unwrap();
    let busy = h
        .services
        .acp
        .run_prompt_on_account(
            "cc-1",
            "claude-opus-5-5",
            vec![json!({"type": "text", "text": "busy"})],
        )
        .await
        .unwrap();

    let health = send(&h.app, get("/healthz", &[])).await;
    assert_eq!(health.status, StatusCode::OK);
    assert_eq!(health.body["ok"], true);
    assert!(health.body["in_flight"].is_u64(), "{}", health.text);
    assert_eq!(
        health.body["acp"],
        json!({"sessions_in_use": 1, "draining_count": 0, "unclosed_sessions": 0})
    );
    // Aggregates only: no account id, label or provider leaks unauthenticated.
    let keys: Vec<&String> = health.body.as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 3, "{}", health.text);
    for leak in ["cc-1", "claude_code", "account"] {
        assert!(!health.text.contains(leak), "{leak} in {}", health.text);
    }

    // The authenticated account view adds per-account harness counters.
    let r = send(&h.app, get("/api/accounts", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let accounts = r.body["accounts"].as_array().unwrap();
    let cc1 = accounts.iter().find(|a| a["id"] == "cc-1").unwrap();
    assert_eq!(
        cc1["harness"],
        json!({"active_sessions": 1, "draining_count": 0,
               "unclosed_sessions": 0, "abnormal_unclosed_sessions": 0})
    );
    // Existing fields are unchanged.
    for field in ["status", "lock", "model_locks", "active_sessions", "grants"] {
        assert!(cc1.get(field).is_some(), "{field} missing: {cc1}");
    }
    for other in accounts.iter().filter(|a| a["id"] != "cc-1") {
        assert_eq!(other["harness"]["active_sessions"], 0, "{other}");
    }

    // The caller leaves: the session is closed and its slot freed.
    drop(busy);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let health = send(&h.app, get("/healthz", &[])).await;
        if health.body["acp"]["sessions_in_use"] == 0 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{}", health.text);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// T6 (first-output deadline): a harness that never answers, with a 900 s
/// harness budget and a 2 s request deadline, gets the router's 504 at about
/// 2 s; its session is cancelled and closed (no slot or session left open)
/// and the account takes no lock for the short wait.
#[tokio::test]
async fn silent_harness_turn_ends_in_a_504_at_the_request_deadline_and_closes_its_session() {
    let h = acp_harness().await;
    // Warm the harness first, so the deadline cuts the turn, not its start.
    let r = chat(&h, "claude-opus-5-5").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let dir = home(&h, "cc-1");
    let closed = |dir: &PathBuf| {
        std::fs::read_to_string(dir.join("mock-closed-sessions"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let wait_closed = |want: usize| {
        let dir = dir.clone();
        async move {
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while closed(&dir) < want {
                assert!(std::time::Instant::now() < until, "session never closed");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    };
    wait_closed(1).await;
    h.services
        .config
        .update(|c| {
            c.server.first_output_deadline_secs = 2;
            c.harness.first_output_timeout_secs = Some(900);
            Ok(())
        })
        .unwrap();
    std::fs::write(dir.join("mock-mode"), "hang").unwrap();

    let started = std::time::Instant::now();
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        send(
            &h.app,
            json_req(
                "POST",
                "/v1/messages",
                json!({"model": "claude-opus-5-5", "max_tokens": 8, "stream": true,
                       "messages": [{"role": "user", "content": "say nothing"}]}),
                &[],
            ),
        ),
    )
    .await
    .expect("the request deadline must end a silent harness turn");
    let took = started.elapsed();
    assert_eq!(r.status, StatusCode::GATEWAY_TIMEOUT, "{}", r.text);
    assert!(took >= Duration::from_millis(1900), "{took:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(r.body["type"], "error", "{}", r.text);
    assert_eq!(r.body["error"]["type"], "timeout_error", "{}", r.text);
    assert_eq!(
        r.body["error"]["message"],
        "no output for `claude-opus-5-5` within 2s; retry"
    );
    assert!(r.headers.get("retry-after").is_none());
    assert!(r.headers.get("x-should-retry").is_none());
    assert_no_internal_names("deadline 504", &r.text);

    // The abandoned turn's session is closed and its slot freed.
    wait_closed(2).await;
    let until = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let health = send(&h.app, get("/healthz", &[])).await;
        if health.body["acp"]["sessions_in_use"] == 0
            && health.body["acp"]["unclosed_sessions"] == 0
        {
            break;
        }
        assert!(std::time::Instant::now() < until, "{}", health.text);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // A 2 s wait is no fault of the account's.
    let now = h.services.pool.now();
    let locks = h.services.pool.locks();
    assert!(locks.get("acct:cc-1", now).is_none());
    assert!(locks.get("acct:cc-1:claude-opus-5-5", now).is_none());
    let rows = h.services.db.recent_errors(50).unwrap();
    let deadline_rows: Vec<_> = rows
        .iter()
        .filter(|e| e.kind == "first_output_timeout")
        .collect();
    assert_eq!(deadline_rows.len(), 1, "{rows:?}");
    assert_eq!(deadline_rows[0].status, Some(504));
    assert!(
        rows.iter()
            .all(|e| e.target.as_deref() != Some("acct:cc-1")),
        "{rows:?}"
    );
}

// ---------------------------------------------------------------- wildcard models on harnesses

/// A custom wildcard rule sending `pattern` to the Claude Code accounts,
/// with the requested name as the harness model.
fn add_harness_wildcard(h: &Harness, pattern: &str) {
    use pill_router_core::config::WildcardRoute;
    use pill_router_core::routing::{RouteTier, RoutingStrategy, TierTarget};
    h.services
        .config
        .update(|c| {
            c.catalog.wildcards.push(WildcardRoute {
                pattern: pattern.into(),
                image_generation: false,
                tiers: vec![RouteTier {
                    name: None,
                    strategy: RoutingStrategy::OptimalDefault,
                    target: TierTarget::SubscriptionPool {
                        provider: SubscriptionProvider::ClaudeCode,
                        accounts: Vec::new(),
                        harness_model: None,
                    },
                }],
            });
            Ok(())
        })
        .unwrap();
}

async fn chat(h: &Harness, model: &str) -> Resp {
    tokio::time::timeout(
        Duration::from_secs(30),
        send(
            &h.app,
            json_req(
                "POST",
                "/v1/chat/completions",
                json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}),
                &[],
            ),
        ),
    )
    .await
    .expect("bridge request must not hang")
}

fn sessions_opened(h: &Harness) -> usize {
    std::fs::read_to_string(home(h, "cc-1").join("mock-methods.log"))
        .unwrap_or_default()
        .matches("session/new")
        .count()
}

/// A wildcard name the harness refuses (at model selection, or by failing
/// the turn naming the model as unknown) answers 404, locks only the
/// (account, model) pair, and is negative-cached: the repeat never opens a
/// harness session, and the account keeps serving its explicit model.
#[tokio::test]
async fn wildcard_model_every_harness_rejects_is_a_cached_404_without_account_locks() {
    // Names holding a limit phrase (`quota`, `tpm`) are echoed back by the
    // harness: still a model rejection, never an account limit.
    for (pattern, model) in [
        ("bad-*", "bad-wild-1"),
        ("ghost-*", "ghost-wild-1"),
        ("bad-*", "bad-quota"),
        ("ghost-*", "ghost-quota-1"),
        ("ghost-*", "ghost-tpm-1"),
    ] {
        let h = acp_harness().await;
        add_harness_wildcard(&h, pattern);
        let pool = &h.services.pool;

        let r = chat(&h, model).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{model}: {}", r.text);
        assert!(
            r.text.contains(&format!("unknown model `{model}`")),
            "{model}: {}",
            r.text
        );
        assert_no_secrets(&r.text);
        let now = pool.now();
        assert!(
            pool.locks().get("acct:cc-1", now).is_none(),
            "{model}: account locked"
        );
        let pair = pool
            .locks()
            .get(&format!("acct:cc-1:{model}"), now)
            .unwrap_or_else(|| panic!("{model}: no pair lock"));
        // Neither "invalid model: x" at selection nor a turn failing with
        // "model `x` not found" says this account cannot use the model (a
        // rollout or a client-typed name): the short five-minute lock,
        // never a day-long exclusion.
        assert_eq!(
            pair.reason,
            pill_router_core::routing::HARNESS_MODEL_REJECTED,
            "{model}"
        );
        assert_eq!(
            pair.until - pair.rejected_at,
            chrono::Duration::seconds(pill_router_core::routing::HARNESS_MODEL_REJECT_LOCK_SECS),
            "{model}"
        );
        assert!(pool.catalog().is_negative(model, now), "{model}");

        // The explicit model on the same account is served at once.
        let ok = chat(&h, "claude-opus-5-5").await;
        assert_eq!(ok.status, StatusCode::OK, "{model}: {}", ok.text);

        // The repeat fails fast without reaching a harness.
        let before = sessions_opened(&h);
        let again = chat(&h, model).await;
        assert_eq!(
            again.status,
            StatusCode::NOT_FOUND,
            "{model}: {}",
            again.text
        );
        assert_eq!(
            sessions_opened(&h),
            before,
            "{model}: opened a harness session"
        );
    }
}

/// Any other pre-output failure of a wildcard-routed turn is retryable, but
/// locks only the (account, model) pair and never feeds the negative cache.
#[tokio::test]
async fn wildcard_turn_failure_never_locks_the_account_or_caches_the_name() {
    let h = acp_harness().await;
    add_harness_wildcard(&h, "flaky-*");
    let pool = &h.services.pool;
    let r = chat(&h, "flaky-wild-1").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    let now = pool.now();
    assert!(
        pool.locks().get("acct:cc-1", now).is_none(),
        "account locked"
    );
    let pair = pool
        .locks()
        .get("acct:cc-1:flaky-wild-1", now)
        .expect("pair lock");
    assert_eq!(pair.kind, pill_router_core::routing::LockKind::Transient);
    assert!(!pool.catalog().is_negative("flaky-wild-1", now));
    let ok = chat(&h, "claude-opus-5-5").await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.text);
}

/// The harness exits, or never answers, while a wildcard name holding a
/// limit phrase is being selected: no model rejection, no account limit,
/// no negative-cache entry, and the explicit model is served right after.
#[tokio::test]
async fn harness_lost_during_model_selection_is_no_rejection_and_no_limit() {
    for failure in ["exit", "hang"] {
        let h = acp_harness().await;
        add_harness_wildcard(&h, "bad-*");
        h.services
            .acp
            .set_model_select_timeout(Duration::from_millis(300));
        let dir = home(&h, "cc-1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mock-set-model-error"), failure).unwrap();
        let pool = &h.services.pool;

        let r = chat(&h, "bad-quota").await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{failure}: {}",
            r.text
        );
        assert_no_secrets(&r.text);
        let now = pool.now();
        assert!(
            pool.locks().get("acct:cc-1", now).is_none(),
            "{failure}: account locked"
        );
        let pair = pool.locks().get("acct:cc-1:bad-quota", now);
        assert!(
            pair.as_ref()
                .is_none_or(|l| !pill_router_core::routing::is_harness_rejection_reason(&l.reason)),
            "{failure}: {pair:?}"
        );
        assert!(
            !pool.catalog().is_negative("bad-quota", now),
            "{failure}: negative-cached"
        );

        std::fs::remove_file(dir.join("mock-set-model-error")).unwrap();
        let ok = chat(&h, "claude-opus-5-5").await;
        assert_eq!(ok.status, StatusCode::OK, "{failure}: {}", ok.text);
    }
}

/// An image wildcard name one harness rejects while another account was
/// skipped for a lock is not negative-cached: that account may serve it.
#[tokio::test]
async fn image_wildcard_miss_is_not_cached_while_an_account_was_skipped() {
    use pill_router_core::config::WildcardRoute;
    use pill_router_core::routing::{RouteTier, RoutingStrategy, TierTarget};
    let h = acp_harness().await;
    h.services
        .config
        .update(|c| {
            let mut second = c.accounts.iter().find(|a| a.id == "cc-1").unwrap().clone();
            second.id = "cc-2".into();
            c.accounts.push(second);
            c.catalog.wildcards.push(WildcardRoute {
                pattern: "bad-img-*".into(),
                image_generation: true,
                tiers: vec![RouteTier {
                    name: None,
                    strategy: RoutingStrategy::StrictPriority,
                    target: TierTarget::SubscriptionPool {
                        provider: SubscriptionProvider::ClaudeCode,
                        accounts: Vec::new(),
                        harness_model: None,
                    },
                }],
            });
            Ok(())
        })
        .unwrap();
    let pool = &h.services.pool;
    pool.observe_rejection(
        "acct:cc-2",
        pill_router_core::routing::LockKind::Transient,
        Some(chrono::Duration::seconds(60)),
        None,
        "rate limited",
    );
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        send(
            &h.app,
            json_req(
                "POST",
                "/v1/images/generations",
                json!({"model": "bad-img-1", "prompt": "a cat"}),
                &[],
            ),
        ),
    )
    .await
    .expect("images request must not hang");
    assert_ne!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
    assert_ne!(r.status, StatusCode::OK, "{}", r.text);
    let now = pool.now();
    assert!(!pool.catalog().is_negative("bad-img-1", now));
    assert!(pool.locks().get("acct:cc-1", now).is_none());
}

fn raw_req(
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> axum::http::Request<axum::body::Body> {
    let mut b = axum::http::Request::builder().method("POST").uri(uri);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(axum::body::Body::from(body.to_string())).unwrap()
}

#[tokio::test]
async fn account_probe_takes_an_optional_model_body() {
    let h = acp_harness().await;
    let uri = "/api/accounts/cc-1/probe";
    // No body at all (the CSRF header instead of a JSON content type): the
    // plan's own choice, here the harness default.
    let r = send(&h.app, raw_req(uri, &[("x-pill-router-csrf", "1")], "")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["ok"], true, "{}", r.text);
    assert!(r.body["model"].is_null(), "{}", r.text);
    // An empty JSON object, unknown fields ignored: the same.
    let r = send(&h.app, json_req("POST", uri, json!({"extra": 1}), &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["ok"], true, "{}", r.text);
    // An explicit model runs exactly.
    let r = send(
        &h.app,
        json_req("POST", uri, json!({"model": "claude-opus-5-5"}), &[]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["ok"], true, "{}", r.text);
    assert_eq!(r.body["model"], "claude-opus-5-5", "{}", r.text);
    // One the account does not serve (no route serving it runs it, and its
    // own model list does not offer it): 400, before any turn, never
    // another model.
    let r = send(
        &h.app,
        json_req("POST", uri, json!({"model": "noauth-x"}), &[]),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "invalid_request", "{}", r.text);
    assert!(
        r.body["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("noauth-x") && m.contains("serves")),
        "{}",
        r.text
    );
    // Routed to it, it runs exactly; the harness refuses it and the probe
    // fails, with no fallback.
    h.services
        .config
        .update(|c| {
            let mut r = c
                .models
                .iter()
                .find(|m| m.model == "claude-opus-5-5")
                .unwrap()
                .clone();
            r.model = "noauth-x".into();
            r.aliases.clear();
            for t in &mut r.tiers {
                if let TierTarget::SubscriptionPool { harness_model, .. } = &mut t.target {
                    *harness_model = Some("noauth-x".into());
                }
            }
            c.models.push(r);
            Ok(())
        })
        .unwrap();
    let r = send(
        &h.app,
        json_req("POST", uri, json!({"model": "noauth-x"}), &[]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["ok"], false, "{}", r.text);
    assert_eq!(r.body["error_class"], "model_disabled", "{}", r.text);
    assert_eq!(r.body["model"], "noauth-x", "{}", r.text);
    // A blank or non-string model, or a body that is not a JSON object: 400.
    for body in [r#"{"model": "  "}"#, r#"{"model": 5}"#, "[1]", "not json"] {
        let r = send(
            &h.app,
            raw_req(uri, &[("content-type", "application/json")], body),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}: {}", r.text);
        assert_eq!(
            r.body["error"]["type"], "invalid_request",
            "{body}: {}",
            r.text
        );
    }
    // The CSRF guard still applies.
    let r = send(
        &h.app,
        raw_req(uri, &[("content-type", "text/plain")], r#"{"model":"x"}"#),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{}", r.text);
}

/// Antigravity's "not available for the current authentication method" on
/// an explicit route (the proxy path pins one account per attempt): the
/// (account, model) pair is excluded for a day, never the account. The
/// client gets a 400, `/v1/capabilities` stops listing the model as
/// available, repeats never select it on the account again, and the
/// account offering the model in a later `session/new` lifts the exclusion.
#[tokio::test]
async fn auth_method_refusal_on_an_explicit_route_is_a_day_long_pair_exclusion() {
    use pill_router_core::routing::{HARNESS_MODEL_EXCLUDED, HARNESS_MODEL_EXCLUDED_SECS};
    let h = acp_harness().await;
    h.services
        .config
        .update(|c| {
            let mut r = c
                .models
                .iter()
                .find(|m| m.model == "claude-opus-5-5")
                .unwrap()
                .clone();
            r.model = "noauth-x".into();
            r.aliases.clear();
            for t in &mut r.tiers {
                if let TierTarget::SubscriptionPool { harness_model, .. } = &mut t.target {
                    *harness_model = Some("noauth-x".into());
                }
            }
            c.models.push(r);
            Ok(())
        })
        .unwrap();
    let pool = &h.services.pool;
    let available = |b: &serde_json::Value| {
        b["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "noauth-x")
            .unwrap_or_else(|| panic!("noauth-x missing: {b}"))["available"]
            .clone()
    };
    let caps = || async {
        let r = send(&h.app, get("/v1/capabilities", &[])).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        r.body
    };
    assert_eq!(available(&caps().await), true);

    let r = chat(&h, "noauth-x").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert_no_secrets(&r.text);
    let now = pool.now();
    assert!(
        pool.locks().get("acct:cc-1", now).is_none(),
        "account locked"
    );
    let pair = pool
        .locks()
        .get("acct:cc-1:noauth-x", now)
        .expect("pair lock");
    assert_eq!(pair.kind, pill_router_core::routing::LockKind::Hard);
    assert_eq!(pair.reason, HARNESS_MODEL_EXCLUDED);
    assert_eq!(
        pair.until - pair.rejected_at,
        chrono::Duration::seconds(HARNESS_MODEL_EXCLUDED_SECS)
    );
    // Every member excluded: not available.
    assert_eq!(available(&caps().await), false);

    // The repeat is a 400 without selecting the model on the account.
    let set_models = || {
        std::fs::read_to_string(home(&h, "cc-1").join("mock-methods.log"))
            .unwrap_or_default()
            .matches("session/set_model")
            .count()
    };
    let (sessions, selects) = (sessions_opened(&h), set_models());
    let again = chat(&h, "noauth-x").await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST, "{}", again.text);
    assert_eq!((sessions_opened(&h), set_models()), (sessions, selects));
    // The account keeps serving its other model.
    let ok = chat(&h, "claude-opus-5-5").await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.text);
    assert!(pool.locks().get("acct:cc-1:noauth-x", pool.now()).is_some());

    // A later `session/new` on the account offers the model: lifted.
    std::fs::write(
        home(&h, "cc-1").join("mock-session-models"),
        json!({"currentModelId": "claude-opus-5-5", "availableModels": [
            {"modelId": "claude-opus-5-5"}, {"modelId": "noauth-x"}
        ]})
        .to_string(),
    )
    .unwrap();
    let ok = chat(&h, "claude-opus-5-5").await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.text);
    assert!(
        pool.locks().get("acct:cc-1:noauth-x", pool.now()).is_none(),
        "the offer did not lift the exclusion"
    );
    assert_eq!(available(&caps().await), true);
}

/// Any other harness refusal of an explicit route's model keeps the short
/// five-minute pair lock.
#[tokio::test]
async fn other_harness_refusals_keep_the_five_minute_pair_lock() {
    use pill_router_core::routing::{HARNESS_MODEL_REJECT_LOCK_SECS, HARNESS_MODEL_REJECTED};
    let h = acp_harness().await;
    h.services
        .config
        .update(|c| {
            let m = c
                .models
                .iter_mut()
                .find(|m| m.model == "claude-opus-5-5")
                .unwrap();
            for t in &mut m.tiers {
                if let TierTarget::SubscriptionPool { harness_model, .. } = &mut t.target {
                    *harness_model = Some("bad-model".into());
                }
            }
            Ok(())
        })
        .unwrap();
    let r = chat(&h, "claude-opus-5-5").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    let pool = &h.services.pool;
    let pair = pool
        .locks()
        .get("acct:cc-1:claude-opus-5-5", pool.now())
        .expect("pair lock");
    assert_eq!(pair.reason, HARNESS_MODEL_REJECTED);
    assert_eq!(
        pair.until - pair.rejected_at,
        chrono::Duration::seconds(HARNESS_MODEL_REJECT_LOCK_SECS)
    );
}

/// Images with every pool member's (account, model) pair excluded are
/// refused at plan time like chat: a 400 on an explicit route, a
/// negative-cached 404 on a wildcard, never a 503 no wait would end. No
/// harness session is opened for either.
#[tokio::test]
async fn images_refuse_a_fully_excluded_pool_at_plan_time() {
    use pill_router_core::config::WildcardRoute;
    use pill_router_core::routing::{
        HarnessRejection, LockKind, RouteTier, RoutingStrategy, TierTarget,
    };
    let h = acp_harness().await;
    h.services
        .config
        .update(|c| {
            let mut r = c
                .models
                .iter()
                .find(|m| m.model == "claude-opus-5-5")
                .unwrap()
                .clone();
            r.model = "img-explicit".into();
            r.aliases.clear();
            r.image_generation = true;
            c.models.push(r);
            c.catalog.wildcards.push(WildcardRoute {
                pattern: "img-wild-*".into(),
                image_generation: true,
                tiers: vec![RouteTier {
                    name: None,
                    strategy: RoutingStrategy::OptimalDefault,
                    target: TierTarget::SubscriptionPool {
                        provider: SubscriptionProvider::ClaudeCode,
                        accounts: Vec::new(),
                        harness_model: None,
                    },
                }],
            });
            Ok(())
        })
        .unwrap();
    let pool = &h.services.pool;
    let (for_, excluded) = HarnessRejection::Excluded.lock();
    for model in ["img-explicit", "img-wild-1"] {
        pool.observe_rejection(
            &format!("acct:cc-1:{model}"),
            LockKind::Hard,
            Some(for_),
            None,
            excluded,
        );
    }
    let app = &h.app;
    let image = |model: &'static str| async move {
        tokio::time::timeout(
            Duration::from_secs(30),
            send(
                app,
                json_req(
                    "POST",
                    "/v1/images/generations",
                    json!({"model": model, "prompt": "a cat"}),
                    &[],
                ),
            ),
        )
        .await
        .expect("images request must not hang")
    };
    let sessions = sessions_opened(&h);

    let r = image("img-explicit").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert!(r.text.contains("img-explicit"), "{}", r.text);
    assert_no_secrets(&r.text);
    assert!(!pool.catalog().is_negative("img-explicit", pool.now()));

    let r = image("img-wild-1").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
    assert!(r.text.contains("unknown model `img-wild-1`"), "{}", r.text);
    assert!(pool.catalog().is_negative("img-wild-1", pool.now()));
    // The repeat is the cached 404.
    let again = image("img-wild-1").await;
    assert_eq!(again.status, StatusCode::NOT_FOUND, "{}", again.text);

    assert_eq!(
        sessions_opened(&h),
        sessions,
        "a harness session was opened"
    );
    assert!(pool.locks().get("acct:cc-1", pool.now()).is_none());
}

/// The chat surfaces refuse a fully excluded pool at plan time as images
/// do: a wildcard every harness already rejected is negative-cached and
/// answers 404 (the repeat too), an explicit route answers 400 and is never
/// cached, and a web search never touches the cache. No harness session is
/// opened for any of them.
#[tokio::test]
async fn chat_surfaces_refuse_a_fully_excluded_pool_at_plan_time() {
    use pill_router_core::routing::{HarnessRejection, LockKind};
    let h = acp_harness().await;
    add_harness_wildcard(&h, "chat-wild-*");
    h.services
        .config
        .update(|c| {
            let mut r = c
                .models
                .iter()
                .find(|m| m.model == "claude-opus-5-5")
                .unwrap()
                .clone();
            r.model = "chat-explicit".into();
            r.aliases.clear();
            c.models.push(r);
            Ok(())
        })
        .unwrap();
    let pool = &h.services.pool;
    let surfaces = |model: &str| {
        vec![
            (
                "/v1/chat/completions",
                json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}),
            ),
            ("/v1/responses", json!({"model": model, "input": "hi"})),
            (
                "/v1/responses/compact",
                json!({"model": model, "input": "hi"}),
            ),
            (
                "/v1/messages",
                json!({"model": model, "max_tokens": 64,
                       "messages": [{"role": "user", "content": "hi"}]}),
            ),
        ]
    };
    let wild = |path: &str| {
        format!(
            "chat-wild-{}",
            path.trim_start_matches("/v1/").replace('/', "-")
        )
    };
    let mut models: Vec<String> = surfaces("x").iter().map(|(p, _)| wild(p)).collect();
    models.push("chat-explicit".into());
    models.push("chat-wild-search".into());
    let (for_, excluded) = HarnessRejection::Excluded.lock();
    for model in &models {
        pool.observe_rejection(
            &format!("acct:cc-1:{model}"),
            LockKind::Hard,
            Some(for_),
            None,
            excluded,
        );
    }
    let app = &h.app;
    let post = |path: &'static str, body: serde_json::Value| async move {
        tokio::time::timeout(
            Duration::from_secs(30),
            send(app, json_req("POST", path, body, &[])),
        )
        .await
        .expect("request must not hang")
    };
    let sessions = sessions_opened(&h);

    // A web search keeps the 400 and leaves the cache alone.
    let r = post(
        "/v1/alpha/search",
        json!({"model": "chat-wild-search", "input": [{"type": "message", "role": "user",
               "content": [{"type": "input_text", "text": "find this"}]}]}),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "search: {}", r.text);
    assert!(!pool.catalog().is_negative("chat-wild-search", pool.now()));

    for (path, body) in surfaces("chat-explicit") {
        let r = post(path, body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{path}: {}", r.text);
        assert!(r.text.contains("chat-explicit"), "{path}: {}", r.text);
        assert_no_secrets(&r.text);
        assert!(
            !pool.catalog().is_negative("chat-explicit", pool.now()),
            "{path}: explicit route cached"
        );
    }

    for (path, _) in surfaces("x") {
        let model = wild(path);
        let body = surfaces(&model)
            .into_iter()
            .find(|(p, _)| *p == path)
            .unwrap()
            .1;
        let r = post(path, body.clone()).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}: {}", r.text);
        assert!(
            r.text.contains(&format!("unknown model `{model}`")),
            "{path}: {}",
            r.text
        );
        assert!(
            pool.catalog().is_negative(&model, pool.now()),
            "{path}: not negative-cached"
        );
        // The repeat is the cached 404.
        let again = post(path, body).await;
        assert_eq!(
            again.status,
            StatusCode::NOT_FOUND,
            "{path}: {}",
            again.text
        );
    }

    assert_eq!(
        sessions_opened(&h),
        sessions,
        "a harness session was opened"
    );
    assert!(pool.locks().get("acct:cc-1", pool.now()).is_none());
}

/// Exclude `model` on cc-1 (the only Claude Code account) and see the
/// wildcard answer the cached 404 at plan time.
async fn exclude_into_a_cached_404(h: &Harness, model: &str) {
    use pill_router_core::routing::{HarnessRejection, LockKind};
    let pool = &h.services.pool;
    let (for_, excluded) = HarnessRejection::Excluded.lock();
    pool.observe_rejection(
        &format!("acct:cc-1:{model}"),
        LockKind::Hard,
        Some(for_),
        None,
        excluded,
    );
    let r = chat(h, model).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
    assert!(pool.catalog().is_negative(model, pool.now()));
}

/// A plan change lifts the account's exclusions and, with them, the cached
/// 404 of the wildcard name they refused: the next request is served, well
/// inside the negative cache's lifetime.
#[tokio::test]
async fn a_plan_change_lifts_the_cached_404_of_an_excluded_wildcard() {
    let h = acp_harness().await;
    add_harness_wildcard(&h, "lift-*");
    let pool = h.services.pool.clone();
    let model = "lift-wild-plan";
    exclude_into_a_cached_404(&h, model).await;

    let _watch = pill_router::lifecycle::spawn_plan_change_watch(&h.services.config, pool.clone());
    h.services
        .config
        .update(|c| {
            c.accounts
                .iter_mut()
                .find(|a| a.id == "cc-1")
                .unwrap()
                .plan_tier = "max_5x".into();
            Ok(())
        })
        .unwrap();
    // The watcher works in the background: wait (bounded) for the lift,
    // never for a fixed time.
    let key = format!("acct:cc-1:{model}");
    let mut lifted = false;
    for _ in 0..500 {
        if pool.locks().get(&key, pool.now()).is_none() {
            lifted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(lifted, "the plan change never lifted the exclusion");
    assert!(!pool.catalog().is_negative(model, pool.now()));

    let r = chat(&h, model).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
}

/// A re-sign-in clears the account's model locks and the cached 404 of the
/// wildcard name an exclusion refused: the next request is served.
#[tokio::test]
async fn a_resignin_lifts_the_cached_404_of_an_excluded_wildcard() {
    let h = acp_harness().await;
    add_harness_wildcard(&h, "lift-*");
    let tier = with_mock(&h).await;
    // The plan stays as it was: only the sign-in lifts.
    *tier.lock() = Some("default_claude_max_20x".into());
    let pool = &h.services.pool;
    let model = "lift-wild-signin";
    exclude_into_a_cached_404(&h, model).await;

    let start = send(
        &h.app,
        json_req(
            "POST",
            "/api/accounts/signin/start",
            json!({"provider": "claude_code", "account_id": "cc-1", "label": ""}),
            &[],
        ),
    )
    .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.text);
    let state = start.body["auth_url"]
        .as_str()
        .unwrap()
        .split(['?', '&'])
        .find_map(|kv| kv.strip_prefix("state="))
        .unwrap()
        .to_string();
    let done = send(
        &h.app,
        json_req(
            "POST",
            "/api/accounts/signin/complete",
            json!({"flow_id": start.body["flow_id"], "input": format!("code1#{state}")}),
            &[],
        ),
    )
    .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.text);
    assert_eq!(done.body["result"]["account_id"], "cc-1", "{}", done.text);
    assert_eq!(
        h.services
            .config
            .current()
            .account("cc-1")
            .unwrap()
            .plan_tier,
        "max_20x"
    );
    assert!(
        pool.locks()
            .get(&format!("acct:cc-1:{model}"), pool.now())
            .is_none()
    );
    assert!(!pool.catalog().is_negative(model, pool.now()));

    let r = chat(&h, model).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
}

/// Every JSON line the mock harness of `cc-1` wrote to `file`.
fn recorded(h: &Harness, file: &str) -> Vec<serde_json::Value> {
    std::fs::read_to_string(home(h, "cc-1").join(file))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Whether a harness could take `text` for a command.
fn reads_as_command(text: &str) -> bool {
    text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
        .starts_with('/')
}

/// The message lists that put `cmd` where a harness looks for a command.
fn command_shapes(cmd: &str) -> Vec<(&'static str, serde_json::Value)> {
    let image =
        json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}});
    let text = json!({"type": "text", "text": cmd});
    vec![
        ("alone", json!([{"role": "user", "content": cmd}])),
        (
            "after an image",
            json!([{"role": "user", "content": [image, text]}]),
        ),
        (
            "around an image",
            json!([{"role": "user", "content": [text, image, text]}]),
        ),
        (
            "after a system prompt",
            json!([{"role": "system", "content": "be brief"}, {"role": "user", "content": cmd}]),
        ),
        (
            "after a system prompt and an image",
            json!([{"role": "system", "content": "be brief"},
                   {"role": "user", "content": [image, text]}]),
        ),
        (
            "in a later turn",
            json!([{"role": "user", "content": "hi"}, {"role": "assistant", "content": "hello"},
                   {"role": "user", "content": cmd}]),
        ),
        (
            "in a later turn after an image",
            json!([{"role": "user", "content": "hi"}, {"role": "assistant", "content": "hello"},
                   {"role": "user", "content": [image, text]}]),
        ),
    ]
}

/// Sends every command in every shape and checks what the harness was given.
async fn assert_commands_arrive_as_text(h: &Harness) {
    for name in [
        "/plugin marketplace add x/y",
        "/plugin install a@b",
        "/model claude-haiku-4-5",
        "/mcp",
        "/logout",
    ] {
        for lead in ["", "  ", "\n\n", "\u{feff}", " \u{feff}\n"] {
            let cmd = format!("{lead}{name}");
            for (shape, messages) in command_shapes(&cmd) {
                let seen = recorded(h, "mock-prompts.jsonl").len();
                let r = tokio::time::timeout(
                    Duration::from_secs(30),
                    send(
                        &h.app,
                        json_req(
                            "POST",
                            "/v1/chat/completions",
                            json!({"model": "claude-opus-5-5", "messages": messages}),
                            &[],
                        ),
                    ),
                )
                .await
                .expect("bridge request must not hang");
                assert_eq!(r.status, StatusCode::OK, "{cmd:?} {shape}: {}", r.text);
                let prompts = recorded(h, "mock-prompts.jsonl");
                assert_eq!(prompts.len(), seen + 1, "{cmd:?} {shape}");
                let blocks = prompts[seen].as_array().unwrap();
                let texts: Vec<&str> = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
                assert!(
                    !texts.iter().any(|t| reads_as_command(t)),
                    "{cmd:?} {shape}: {texts:?}"
                );
                assert!(
                    texts.last().unwrap().contains(&cmd),
                    "{cmd:?} {shape}: the caller's text is whole: {texts:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn text_that_looks_like_a_command_reaches_the_harness_as_text() {
    let h = acp_harness().await;
    assert_commands_arrive_as_text(&h).await;
}

/// [`acp_harness`] with HTTP OAuth on for `cc-1`, and an Anthropic that
/// answers everything with its terse 429. Also the number of calls it got.
async fn terse_429_harness() -> (Harness, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let app = axum::Router::new().route(
        "/v1/messages",
        axum::routing::post(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    axum::Json(json!({"type": "error",
                        "error": {"type": "rate_limit_error", "message": "Error"}})),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let h = acp_harness().await;
    h.services
        .config
        .update(|c| {
            c.pollers.anthropic_base_url = format!("http://{addr}");
            let a = c.accounts.iter_mut().find(|a| a.id == "cc-1").unwrap();
            a.http_oauth_enabled = true;
            Ok(())
        })
        .unwrap();
    (h, hits)
}

/// The same when the harness only takes over from HTTP OAuth: right after
/// Anthropic's terse 429, and through its memo afterwards.
#[tokio::test]
async fn text_that_looks_like_a_command_stays_text_after_a_terse_429() {
    let (h, hits) = terse_429_harness().await;
    assert_commands_arrive_as_text(&h).await;
    let (tried, served) = (
        hits.load(Ordering::SeqCst),
        recorded(&h, "mock-prompts.jsonl").len(),
    );
    assert!(
        0 < tried && tried < served,
        "some turns fell back, the rest went straight to the harness: {tried} of {served}"
    );
}

/// Every `/v1` endpoint a harness serves builds its prompt the same way.
#[tokio::test]
async fn every_endpoint_sends_command_like_text_as_text() {
    let h = acp_harness().await;
    h.services
        .config
        .update(|c| {
            let m = c.models.iter().find(|m| m.model == "claude-opus-5-5");
            let mut img = m.unwrap().clone();
            img.model = "image-test".into();
            img.image_generation = true;
            c.models.push(img);
            Ok(())
        })
        .unwrap();
    // Answers chat and image requests alike.
    let dir = home(&h, "cc-1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mock-mode"), "tool_image").unwrap();
    let cmd = "/model claude-haiku-4-5";
    for (path, body) in [
        (
            "/v1/messages",
            json!({"model": "claude-opus-5-5", "max_tokens": 64,
                   "messages": [{"role": "user", "content": cmd}]}),
        ),
        (
            "/v1/responses",
            json!({"model": "claude-opus-5-5", "input": cmd}),
        ),
        (
            "/v1/images/generations",
            json!({"model": "image-test", "prompt": cmd}),
        ),
    ] {
        let seen = recorded(&h, "mock-prompts.jsonl").len();
        let r = send(&h.app, json_req("POST", path, body, &[])).await;
        assert_eq!(r.status, StatusCode::OK, "{path}: {}", r.text);
        let prompts = recorded(&h, "mock-prompts.jsonl");
        assert_eq!(prompts.len(), seen + 1, "{path}");
        let text = prompts[seen][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with(&format!("[text]\n{cmd}")),
            "{path}: {text}"
        );
    }
}

/// Image "URLs" a harness could take for a command, once it has turned the
/// link into text. The last is an ordinary relative link.
const COMMAND_LIKE_URLS: [&str; 4] = [
    "/model claude-haiku-4-5",
    " /plugin list",
    "\u{feff}/mcp",
    "/files/a.png",
];

fn image_link(url: &str) -> serde_json::Value {
    json!([{"role": "user", "content": [
        {"type": "text", "text": "look"},
        {"type": "image_url", "image_url": {"url": url}}
    ]}])
}

/// Sends `messages`, which hold an image link to `url`: the harness answers,
/// gets the URL as text that is no command, and nothing is locked. Returns
/// the prompt's blocks.
async fn assert_image_link_is_served_as_text(
    h: &Harness,
    url: &str,
    messages: serde_json::Value,
) -> Vec<serde_json::Value> {
    let seen = recorded(h, "mock-prompts.jsonl").len();
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/v1/chat/completions",
            json!({"model": "claude-opus-5-5", "messages": messages}),
            &[],
        ),
    )
    .await;
    let locks = h
        .services
        .pool
        .locks()
        .snapshot_prefix("acct:", h.services.pool.now());
    assert!(locks.is_empty(), "{url:?}: {locks:?}");
    assert_eq!(r.status, StatusCode::OK, "{url:?}: {}", r.text);
    let prompts = recorded(h, "mock-prompts.jsonl");
    assert_eq!(prompts.len(), seen + 1, "{url:?}");
    let blocks = prompts[seen].as_array().unwrap().clone();
    let texts: Vec<&str> = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
    assert!(
        !texts.iter().any(|t| reads_as_command(t)),
        "{url:?}: {texts:?}"
    );
    assert!(
        texts.contains(&format!("[text]\n{url}").as_str()),
        "{url:?}: {texts:?}"
    );
    assert!(
        !blocks
            .iter()
            .any(|b| b["type"] == "resource_link" && b["uri"] == url),
        "{url:?}: {blocks:?}"
    );
    blocks
}

/// `claude-agent-acp` hands the model an image link as a text block holding
/// the bare URL, so a "URL" that is a command must not reach it as a link.
#[tokio::test]
async fn an_image_url_that_looks_like_a_command_reaches_the_harness_as_text() {
    let h = acp_harness().await;
    for url in COMMAND_LIKE_URLS {
        assert_image_link_is_served_as_text(&h, url, image_link(url)).await;
    }
}

fn terse_memo_active(h: &Harness) -> bool {
    h.services
        .proxy
        .terse_oauth_memo
        .is_active("cc-1", "claude-opus-5-5", h.services.pool.now())
}

/// Right after a terse 429 a refusal by the harness counts as that 429 and
/// locks the healthy account, so such a URL must be served, not refused.
#[tokio::test]
async fn a_command_like_image_url_is_served_right_after_a_terse_429() {
    let (h, hits) = terse_429_harness().await;
    for (i, url) in COMMAND_LIKE_URLS.into_iter().enumerate() {
        assert!(!terse_memo_active(&h), "{url:?}: starts over HTTP");
        assert_image_link_is_served_as_text(&h, url, image_link(url)).await;
        assert_eq!(hits.load(Ordering::SeqCst), i + 1, "{url:?}: HTTP first");
        assert!(terse_memo_active(&h), "{url:?}: the harness took over");
        h.services
            .proxy
            .terse_oauth_memo
            .evict("cc-1", "claude-opus-5-5");
    }
}

/// While the memo of a terse 429 lasts, the harness is asked first, and a
/// refusal would end the memo and send the request over HTTP again.
#[tokio::test]
async fn a_command_like_image_url_is_served_through_the_terse_429_memo() {
    let (h, hits) = terse_429_harness().await;
    let r = chat(&h, "claude-opus-5-5").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(terse_memo_active(&h));
    for url in COMMAND_LIKE_URLS {
        assert_image_link_is_served_as_text(&h, url, image_link(url)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1, "{url:?}: no HTTP call");
        assert!(terse_memo_active(&h), "{url:?}: the memo stays");
    }
}

/// Some chat apps store image links relative to themselves; one in the
/// history must not end the chat.
#[tokio::test]
async fn a_relative_image_link_in_an_earlier_turn_is_served() {
    let h = acp_harness().await;
    let url = "/files/a.png";
    let mut messages = image_link(url);
    messages.as_array_mut().unwrap().extend([
        json!({"role": "assistant", "content": "a cat"}),
        json!({"role": "user", "content": "what colour is it?"}),
    ]);
    let blocks = assert_image_link_is_served_as_text(&h, url, messages).await;
    assert_eq!(
        blocks,
        [
            json!({"type": "text", "text": "<user>\nlook\n"}),
            json!({"type": "text", "text": "[text]\n/files/a.png"}),
            json!({"type": "text", "text": "</user>\n<assistant>\na cat\n</assistant>\n\
                <user>\nwhat colour is it?\n</user>\n"}),
        ]
    );
}

/// A `/v1` request's own session has tools, attachments, automatic memory and
/// transcripts off.
#[tokio::test]
async fn a_v1_request_opens_a_session_without_tools_attachments_memory_or_transcript() {
    let h = acp_harness().await;
    let r = chat(&h, "claude-opus-5-5").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let opened = recorded(&h, "mock-session-new.jsonl");
    assert_eq!(opened.len(), 1);
    assert_eq!(
        opened[0]["_meta"],
        json!({"model": "claude-opus-5-5", "claudeCode": {"options": {
            "tools": [],
            "strictMcpConfig": true,
            "persistSession": false,
            "env": {
                "CLAUDE_CODE_DISABLE_ATTACHMENTS": "1",
                "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1"
            }
        }}})
    );
}

/// Only a Grok session is given the system text as rules: this harness gets
/// it where it always did.
#[tokio::test]
async fn a_system_prompt_stays_in_the_prompt_of_another_harness() {
    let h = acp_harness().await;
    let body = json!({"model": "claude-opus-5-5", "messages": [
        {"role": "system", "content": "be brief"}, {"role": "user", "content": "hi"}]});
    let r = send(&h.app, json_req("POST", "/v1/chat/completions", body, &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let opened = recorded(&h, "mock-session-new.jsonl");
    assert!(opened[0]["_meta"].get("rules").is_none(), "{}", opened[0]);
    assert_eq!(
        recorded(&h, "mock-prompts.jsonl"),
        [json!([{"type": "text", "text": "<system>\nbe brief\n</system>\n\nhi\n"}])]
    );
}
