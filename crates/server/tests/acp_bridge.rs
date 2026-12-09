//! End-to-end: HTTP `/v1/chat/completions` -> ACP harness (mock) through the
//! full server stack, including the headless permission auto-cancel path.

mod common;

use axum::http::StatusCode;
use common::*;
use pill_router_core::SubscriptionProvider;
use pill_router_core::config::HarnessBinary;
use serde_json::json;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

/// Path of the workspace's mock ACP harness binary. Cargo puts binaries in
/// the profile artifact dir (`target/<profile>/`), which is an ancestor of
/// this test executable in both the classic and the split build-dir layouts.
/// Built on demand when this test binary runs without the rest of the workspace.
fn mock_bin() -> String {
    static BIN: OnceLock<String> = OnceLock::new();
    BIN.get_or_init(|| {
        let name = format!("mock-acp-harness{}", std::env::consts::EXE_SUFFIX);
        let find = || {
            let exe = std::env::current_exe().unwrap();
            let mut roots: Vec<PathBuf> = exe.ancestors().map(PathBuf::from).collect();
            if let Ok(t) = std::env::var("CARGO_TARGET_DIR") {
                roots.push(PathBuf::from(t).join("debug"));
            }
            roots.push(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../../target/debug")
                    .to_path_buf(),
            );
            roots
                .into_iter()
                .map(|d| d.join(&name))
                .find(|p| p.is_file())
        };
        if let Some(p) = find() {
            return p.display().to_string();
        }
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let status = std::process::Command::new(cargo)
            .args([
                "build",
                "-p",
                "pill-router-acp",
                "--bin",
                "mock-acp-harness",
            ])
            .status()
            .expect("build mock harness");
        assert!(status.success(), "building mock-acp-harness failed");
        find()
            .expect("mock-acp-harness not found after building it")
            .display()
            .to_string()
    })
    .clone()
}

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
