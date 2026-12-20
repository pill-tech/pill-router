//! End-to-end: media on a cold ACP harness. A harness reports what it takes
//! (`promptCapabilities`) only once it has started, so the first media
//! request after a restart starts it and reads its capabilities before the
//! prompt is built: media it can take is served at once, media it cannot is
//! a skip (no lock) and the client's 400.

mod common;

use axum::http::StatusCode;
use common::*;
use pill_router_core::SubscriptionProvider;
use pill_router_core::config::HarnessBinary;
use pill_router_core::modality::Modality;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

const MODEL: &str = "claude-opus-5-5";
const WAV_B64: &str = "UklGRiQAAABXQVZFZm10IBAAAAABAAEAQB8AAEAfAAABAAgAZGF0YQAAAAA=";
const PDF_B64: &str = "JVBERi0xLjQKJcfsj6IKMSAwIG9iago8PD4+CmVuZG9iagp0cmFpbGVyCjw8Pj4KJSVFT0YK";

/// The mock harness on `cc-1`, verified over ACP for text, images, audio and
/// PDFs, advertising `prompt_caps` once it starts. The route has its
/// subscription tier only, so an API tier never masks the harness path.
async fn media_harness(prompt_caps: Value) -> Harness {
    let h = harness().await;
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
            c.subscriptions
                .entry(SubscriptionProvider::ClaudeCode)
                .or_default()
                .acp_input_modalities
                .insert(
                    "claude-*".into(),
                    vec![
                        Modality::Text,
                        Modality::Image,
                        Modality::Audio,
                        Modality::Pdf,
                    ],
                );
            let m = c.models.iter_mut().find(|m| m.model == MODEL).unwrap();
            m.tiers.truncate(1);
            c.acp.prompt_timeout_secs = 20;
            Ok(())
        })
        .unwrap();
    let dir = home(&h);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mock-prompt-caps"), prompt_caps.to_string()).unwrap();
    h
}

fn home(h: &Harness) -> PathBuf {
    h.services
        .config
        .current()
        .server
        .data_dir
        .join("homes")
        .join("claude_code")
        .join("cc-1")
}

/// How many `method` requests the harness of `cc-1` has received.
fn calls(h: &Harness, method: &str) -> usize {
    std::fs::read_to_string(home(h).join("mock-methods.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| *l == method)
        .count()
}

/// How many harness sessions of `cc-1` were closed (`session/close`).
fn closed_sessions(h: &Harness) -> usize {
    std::fs::read_to_string(home(h).join("mock-closed-sessions"))
        .unwrap_or_default()
        .lines()
        .count()
}

/// Waits (at most 10 s) until `cond` holds.
async fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn chat(h: &Harness, content: Value) -> Resp {
    tokio::time::timeout(
        Duration::from_secs(30),
        send(
            &h.app,
            json_req(
                "POST",
                "/v1/chat/completions",
                json!({"model": MODEL, "messages": [{"role": "user", "content": content}]}),
                &[],
            ),
        ),
    )
    .await
    .expect("request must not hang")
}

fn audio_message() -> Value {
    json!([
        {"type": "text", "text": "listen __echo_blocks__"},
        {"type": "input_audio", "input_audio": {"data": WAV_B64, "format": "wav"}}
    ])
}

fn reply(r: &Resp) -> String {
    r.body["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn assert_unsupported_audio(r: &Resp) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert_eq!(
        r.body["error"]["code"], "unsupported_input_modality",
        "{}",
        r.text
    );
    let msg = r.body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        msg.starts_with(&format!("model {MODEL} cannot take")) && msg.contains("audio"),
        "{msg}"
    );
}

#[tokio::test]
async fn a_cold_audio_harness_serves_audio_on_the_first_request() {
    let h = media_harness(json!({"audio": true})).await;
    assert_eq!(calls(&h, "initialize"), 0, "the harness starts cold");
    let r = chat(&h, audio_message()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let text = reply(&r);
    assert!(text.contains("blocks=text,audio:audio/wav"), "{text}");
    assert_eq!(calls(&h, "initialize"), 1);
    assert_eq!(calls(&h, "session/prompt"), 1);
}

#[tokio::test]
async fn a_cold_embedded_context_harness_serves_a_pdf_on_the_first_request() {
    let h = media_harness(json!({"image": true, "embeddedContext": true})).await;
    assert_eq!(calls(&h, "initialize"), 0, "the harness starts cold");
    let r = chat(
        &h,
        json!([
            {"type": "text", "text": "read __echo_blocks__"},
            {"type": "file", "file": {
                "file_data": format!("data:application/pdf;base64,{PDF_B64}"),
                "filename": "report.pdf"
            }}
        ]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let text = reply(&r);
    assert!(
        text.contains("blocks=text,resource:application/pdf"),
        "{text}"
    );
    // Never a `resource_link` the harness may ignore.
    assert!(!text.contains("resource_link"), "{text}");
    assert_eq!(calls(&h, "initialize"), 1);
}

#[tokio::test]
async fn a_warmed_harness_without_the_capability_skips_then_400s() {
    let h = media_harness(json!({"image": true})).await;
    // One session slot: a slot the skip kept would refuse the text turn.
    h.services
        .config
        .update(|c| {
            c.acp.max_concurrent_sessions_per_account = 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(calls(&h, "initialize"), 0, "the harness starts cold");
    // Cold: the harness starts, advertises no `audio`, and the prompt is
    // never sent. The one session it opened is closed and its slot freed.
    let r = chat(&h, audio_message()).await;
    assert_unsupported_audio(&r);
    assert_eq!(calls(&h, "initialize"), 1);
    assert_eq!(calls(&h, "session/new"), 1);
    assert_eq!(calls(&h, "session/prompt"), 0);
    eventually("the skipped session is closed in the harness", || {
        closed_sessions(&h) == 1
    })
    .await;
    eventually("the skipped session frees its slot", || {
        h.services.acp.sessions_in_use("cc-1") == 0
    })
    .await;
    // Warm: its capabilities are known, so the same request is refused
    // without any harness work.
    let new_sessions = calls(&h, "session/new");
    let r = chat(&h, audio_message()).await;
    assert_unsupported_audio(&r);
    assert_eq!(calls(&h, "initialize"), 1);
    assert_eq!(calls(&h, "session/new"), new_sessions);
    assert_eq!(calls(&h, "session/prompt"), 0);
    // A skip locks nothing: a text turn is served by the same account.
    let r = chat(&h, json!("hello")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(reply(&r).contains("echo: hello"), "{}", r.text);
}
