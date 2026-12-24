//! What a `/v1` request does inside the real `claude-agent-acp`, end to end:
//! router -> harness -> Claude Code -> a fake Anthropic API that records every
//! request. Fake tokens only. Opt-in, since the harness is an npm
//! package that is neither in this repository nor installed by CI:
//!
//! ```sh
//! npm install --prefix /tmp/acp @agentclientprotocol/claude-agent-acp@0.115.0
//! PILL_ROUTER_TEST_CLAUDE_ACP=/tmp/acp/node_modules/.bin/claude-agent-acp \
//!   cargo test -p pill-router --test real_harness -- --ignored
//! ```
#![cfg(unix)]

mod common;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use common::*;
use parking_lot::Mutex;
use pill_router_core::SubscriptionProvider;
use pill_router_core::config::HarnessBinary;
use pill_router_core::credentials::OAuthCredential;
use pill_router_core::modality::Modality;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const HARNESS_ENV: &str = "PILL_ROUTER_TEST_CLAUDE_ACP";
const MODEL: &str = "claude-opus-5-5";
const REPLY: &str = "answered by the model";
/// In the canary file only, never in a prompt.
const CANARY: &str = "CANARY-7f3a91c2";
/// In prompts, to look for on disk afterwards.
const MARKER: &str = "MARKER-51be0d64";
const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
const PDF_B64: &str = "JVBERi0xLjQKJcfsj6IKMSAwIG9iago8PD4+CmVuZG9iagp0cmFpbGVyCjw8Pj4KJSVFT0YK";

type Requests = Arc<Mutex<Vec<Value>>>;

/// Records a model request and answers it with [`REPLY`].
async fn answer(State(seen): State<Requests>, body: Bytes) -> Response {
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let model = req["model"].clone();
    let stream = req["stream"] == true;
    seen.lock().push(req);
    let usage = json!({"input_tokens": 1, "output_tokens": 1});
    if !stream {
        return axum::Json(
            json!({"id": "msg_1", "type": "message", "role": "assistant",
            "model": model, "content": [{"type": "text", "text": REPLY}],
            "stop_reason": "end_turn", "stop_sequence": null, "usage": usage}),
        )
        .into_response();
    }
    let events = [
        json!({"type": "message_start", "message": {"id": "msg_1", "type": "message",
               "role": "assistant", "model": model, "content": [], "stop_reason": null,
               "stop_sequence": null, "usage": usage}}),
        json!({"type": "content_block_start", "index": 0,
               "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0,
               "delta": {"type": "text_delta", "text": REPLY}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "usage": {"output_tokens": 1},
               "delta": {"stop_reason": "end_turn", "stop_sequence": null}}),
        json!({"type": "message_stop"}),
    ];
    let sse: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
}

struct Real {
    h: Harness,
    seen: Requests,
}

/// The router with `cc-1` on the real harness, which talks to the fake API.
async fn real() -> Real {
    let bin = std::env::var(HARNESS_ENV)
        .unwrap_or_else(|_| panic!("set {HARNESS_ENV} to the claude-agent-acp executable"));
    let seen = Requests::default();
    let app = axum::Router::new()
        .route("/v1/messages", axum::routing::post(answer))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let h = harness().await;
    h.services
        .config
        .update(|c| {
            // The harness environment is scrubbed, so the fake API's address
            // goes in through `env`.
            c.harness.binaries.insert(
                SubscriptionProvider::ClaudeCode,
                HarnessBinary {
                    path: "/usr/bin/env".into(),
                    args: vec![format!("ANTHROPIC_BASE_URL=http://{addr}"), bin.clone()],
                },
            );
            c.subscriptions
                .entry(SubscriptionProvider::ClaudeCode)
                .or_default()
                .acp_input_modalities
                .insert(
                    "claude-*".into(),
                    vec![Modality::Text, Modality::Image, Modality::Pdf],
                );
            let m = c.models.iter_mut().find(|m| m.model == MODEL).unwrap();
            m.tiers.truncate(1);
            c.acp.prompt_timeout_secs = 90;
            Ok(())
        })
        .unwrap();
    // No refresh token: Claude Code would try to use the fake one, and then
    // blank the credential file, signing the account out for later sessions.
    let cred = OAuthCredential {
        access_token: OAUTH_ACCESS.into(),
        expires_at: Some("2099-01-01T00:00:00Z".parse().unwrap()),
        plan_tier: Some("max".into()),
        ..Default::default()
    };
    h.services
        .db
        .set_account_credential(&h.services.vault, "cc-1", &cred.to_secret(), None)
        .unwrap();
    Real { h, seen }
}

impl Real {
    fn home(&self) -> PathBuf {
        self.h
            .services
            .config
            .current()
            .server
            .data_dir
            .join("homes/claude_code/cc-1")
    }

    /// Sends one user message; its status, and the model requests it made.
    async fn ask(&self, content: Value) -> (Resp, Vec<Value>) {
        self.seen.lock().clear();
        let r = tokio::time::timeout(
            Duration::from_secs(120),
            send(
                &self.h.app,
                json_req(
                    "POST",
                    "/v1/chat/completions",
                    json!({"model": MODEL, "messages": [{"role": "user", "content": content}]}),
                    &[],
                ),
            ),
        )
        .await
        .expect("the harness must answer");
        let seen = self.seen.lock().clone();
        (r, seen)
    }

    /// [`Self::ask`], where the model itself must have answered.
    async fn answered(&self, content: Value) -> Vec<Value> {
        let (r, seen) = self.ask(content.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{content}: {}", r.text);
        assert_eq!(
            r.body["choices"][0]["message"]["content"], REPLY,
            "{content}: {}",
            r.text
        );
        seen
    }

    /// Waits until the harness has closed every session.
    async fn settled(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while self.h.services.acp.sessions_in_use("cc-1") > 0 {
            assert!(tokio::time::Instant::now() < deadline, "session not closed");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Claude Code flushes its files as it exits.
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Every string in the messages of `reqs`.
fn message_texts(reqs: &[Value]) -> Vec<String> {
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => out.push(s.clone()),
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            Value::Object(o) => o.values().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for r in reqs {
        walk(&r["messages"], &mut out);
    }
    out
}

fn holds(reqs: &[Value], text: &str) -> bool {
    message_texts(reqs).iter().any(|t| t.contains(text))
}

/// Every regular file under `dir`.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let t = e.file_type().unwrap();
        if t.is_dir() {
            out.extend(files(&e.path()));
        } else if t.is_file() {
            out.push(e.path());
        }
    }
    out
}

/// The files under `dir` that hold `text`.
fn files_holding(dir: &Path, text: &str) -> Vec<PathBuf> {
    files(dir)
        .into_iter()
        .filter(|p| {
            std::fs::read(p).is_ok_and(|b| b.windows(text.len()).any(|w| w == text.as_bytes()))
        })
        .collect()
}

fn text(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

fn image() -> Value {
    json!({"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{PNG_B64}")}})
}

#[tokio::test]
#[ignore = "needs the real claude-agent-acp"]
async fn an_at_path_puts_no_host_file_in_a_model_request() {
    let r = real().await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("canary.txt");
    std::fs::write(&file, CANARY).unwrap();
    let path = file.display().to_string();
    for content in [
        json!(format!("what does @{path} say?")),
        json!(format!("@{path}")),
        json!(format!("what does @\"{path}\" say?")),
        json!([image(), text(&format!("what does @{path} say?"))]),
    ] {
        let reqs = r.answered(content.clone()).await;
        assert!(holds(&reqs, &path), "{content}: the path stays as written");
        let all = serde_json::to_string(&reqs).unwrap();
        assert!(!all.contains(CANARY), "{content}: the file was read");
    }
}

#[tokio::test]
#[ignore = "needs the real claude-agent-acp"]
async fn a_command_reaches_the_model_as_text_and_changes_nothing() {
    let r = real().await;
    // A marketplace that installs from disk, so a command that ran would work.
    let market = tempfile::tempdir().unwrap();
    let root = market.path();
    std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
    std::fs::create_dir_all(root.join("plug/.claude-plugin")).unwrap();
    std::fs::write(
        root.join(".claude-plugin/marketplace.json"),
        json!({"name": "canary-market", "owner": {"name": "test"},
               "plugins": [{"name": "canary-plugin", "source": "./plug"}]})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        root.join("plug/.claude-plugin/plugin.json"),
        json!({"name": "canary-plugin", "version": "1.0.0"}).to_string(),
    )
    .unwrap();
    let mut ran = Vec::new();
    for cmd in [
        format!("/plugin marketplace add {}", root.display()),
        "/plugin install canary-plugin@canary-market".to_string(),
        "/model claude-haiku-4-5".to_string(),
        "/mcp".to_string(),
        "\u{feff} /model claude-haiku-4-5".to_string(),
    ] {
        for content in [json!(cmd), json!([image(), text(&cmd)])] {
            let (resp, reqs) = r.ask(content.clone()).await;
            let reply = &resp.body["choices"][0]["message"]["content"];
            if reply != REPLY || !holds(&reqs, &format!("[text]\n{cmd}")) {
                ran.push(format!("{content} -> {}", resp.text));
            }
        }
    }
    r.settled().await;
    let claude = r.home().join(".claude");
    let plugins: Vec<PathBuf> = ["canary-market", "canary-plugin"]
        .iter()
        .flat_map(|n| {
            let mut f = files_holding(&claude.join("plugins"), n);
            f.extend(files_holding(&claude.join("settings.json"), n));
            f
        })
        .collect();
    assert!(
        ran.is_empty() && plugins.is_empty(),
        "commands that ran: {ran:#?}\nplugin files: {plugins:#?}"
    );
    // A question that starts with a path is a question.
    let reqs = r.answered(json!("/etc/hosts - what is this?")).await;
    assert!(holds(&reqs, "[text]\n/etc/hosts - what is this?"));
}

#[tokio::test]
#[ignore = "needs the real claude-agent-acp"]
async fn a_command_as_an_image_url_reaches_the_model_as_text() {
    let r = real().await;
    // The model of each request that holds `t`.
    let models = |reqs: &[Value], t: &str| -> Vec<Value> {
        reqs.iter()
            .filter(|q| holds(std::slice::from_ref(*q), t))
            .map(|q| q["model"].clone())
            .collect()
    };
    let before = models(&r.answered(json!("plain question")).await, "plain question");
    assert!(!before.is_empty());
    for url in ["/model claude-haiku-4-5", "/mcp", "/files/a.png"] {
        // Answered by the model, so no command took the prompt's place.
        let reqs = r
            .answered(json!([text("look"),
                {"type": "image_url", "image_url": {"url": url}}]))
            .await;
        let used = models(&reqs, &format!("[text]\n{url}"));
        assert_eq!(used, before, "{url}: the URL arrives, on the same model");
    }
    let after = models(&r.answered(json!("plain question")).await, "plain question");
    assert_eq!(after, before, "no model switch is left behind");
}

#[tokio::test]
#[ignore = "needs the real claude-agent-acp"]
async fn no_transcript_is_left_by_a_request_or_an_account_check() {
    let r = real().await;
    let reqs = r.answered(json!(format!("remember {MARKER}"))).await;
    assert!(holds(&reqs, MARKER));
    let probe = send(
        &r.h.app,
        json_req("POST", "/api/accounts/cc-1/probe", json!({}), &[]),
    )
    .await;
    assert_eq!(probe.body["ok"], true, "{}", probe.text);
    r.settled().await;
    let home = r.home();
    let transcripts: Vec<PathBuf> = files(&home.join(".claude/projects"))
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    let kept = files_holding(&home, MARKER);
    assert!(
        transcripts.is_empty() && kept.is_empty(),
        "transcripts: {transcripts:#?}\nfiles with the prompt: {kept:#?}"
    );
}

#[tokio::test]
#[ignore = "needs the real claude-agent-acp"]
async fn an_image_and_a_pdf_still_reach_the_model() {
    let r = real().await;
    let reqs = r
        .answered(json!([
            text("compare these"),
            image(),
            {"type": "file", "file": {"filename": "report.pdf",
                "file_data": format!("data:application/pdf;base64,{PDF_B64}")}}
        ]))
        .await;
    let blocks: Vec<&Value> = reqs
        .iter()
        .flat_map(|q| q["messages"].as_array().into_iter().flatten())
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .collect();
    assert!(blocks.iter().any(|b| b["type"] == "image"), "{blocks:#?}");
    let pdf = blocks.iter().find(|b| b["type"] == "document");
    assert_eq!(
        pdf.map(|b| &b["source"]["data"]),
        Some(&json!(PDF_B64)),
        "{blocks:#?}"
    );
}
