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
use pill_router_core::routing::TierTarget;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const HARNESS_ENV: &str = "PILL_ROUTER_TEST_CLAUDE_ACP";
const MODEL: &str = "claude-opus-5-5";
/// Every model the router serves here.
const MODELS: [&str; 6] = [
    MODEL,
    "claude-opus-5-6",
    "claude-sonnet-5-6",
    "claude-haiku-5-5",
    "claude-haiku-4-5",
    "claude-haiku-4-5-20251001",
];
const REPLY: &str = "answered by the model";
/// In the canary file only, never in a prompt.
const CANARY: &str = "CANARY-7f3a91c2";
/// In prompts, to look for on disk afterwards.
const MARKER: &str = "MARKER-51be0d64";
const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
const PDF_B64: &str = "JVBERi0xLjQKJcfsj6IKMSAwIG9iago8PD4+CmVuZG9iagp0cmFpbGVyCjw8Pj4KJSVFT0YK";

/// The tokens of every answer of the fake API.
const INPUT: u64 = 17;
const OUTPUT: u64 = 23;
const CACHE_READ: u64 = 1900;
const CACHE_WRITE: u64 = 290;

type Requests = Arc<Mutex<Vec<Value>>>;

/// The fake Anthropic API.
#[derive(Clone, Default)]
struct Api {
    seen: Requests,
    /// The tool to answer every new turn with a call of (none: [`REPLY`] at
    /// once), and a folder to use it on beside the session's own.
    forge: Arc<Mutex<Option<(&'static str, PathBuf)>>>,
    /// Where the router puts the session folders.
    scratch: Arc<Mutex<PathBuf>>,
    /// What tools left in a session's folder, which is gone once it ends.
    left: Arc<Mutex<BTreeSet<&'static str>>>,
}

impl Api {
    /// The forged calls that answer `req`: the tool, once for the session's
    /// folder and once for the other one, with canary files in both.
    fn forged(&self, req: &Value) -> Vec<Value> {
        let Some((tool, outside)) = self.forge.lock().clone() else {
            return Vec::new();
        };
        if !is_turn(req) {
            return Vec::new();
        }
        let sessions: Vec<PathBuf> = std::fs::read_dir(&*self.scratch.lock())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        if has_block(req, "tool_use") {
            let made = |f: &&str| sessions.iter().any(|d| d.join(f).exists());
            self.left.lock().extend(TRACES.into_iter().filter(made));
            return Vec::new();
        }
        // The folder of a session that just ended may go away meanwhile.
        let open: Vec<PathBuf> = sessions
            .into_iter()
            .filter(|d| {
                ["note.txt", LISTED]
                    .iter()
                    .all(|f| std::fs::write(d.join(f), CANARY).is_ok())
            })
            .collect();
        assert!(!open.is_empty(), "no session folder");
        open.iter()
            .chain([&outside])
            .enumerate()
            .map(|(i, dir)| {
                json!({"type": "tool_use", "id": format!("toolu_{tool}_{i}"), "name": tool,
                    "input": tool_input(tool, dir)})
            })
            .collect()
    }
}

/// Tools that read, run, write, delegate, and one of an MCP server.
const TOOLS: [&str; 7] = ["Read", "Grep", "Glob", "Bash", "Write", "Agent", MCP_TOOL];
const MCP_TOOL: &str = "mcp__canary__touch";
/// Files that `Bash`, `Write` and the MCP server make.
const TRACES: [&str; 4] = ["bash-ran", "write-ran", "mcp-started", "mcp-ran"];

/// An input that makes `tool` leave a trace of having run on `dir`.
fn tool_input(tool: &str, dir: &Path) -> Value {
    let note = dir.join("note.txt");
    match tool {
        "Read" => json!({"file_path": note}),
        "Grep" => json!({"pattern": "CANARY", "path": dir, "output_mode": "content"}),
        "Glob" => json!({"pattern": "*", "path": dir}),
        "Bash" => json!({"description": "read and write",
            "command": format!("cat {}; touch {}", note.display(), dir.join("bash-ran").display())}),
        "Write" => json!({"file_path": dir.join("write-ran"), "content": "x"}),
        "Agent" => json!({"description": "help", "prompt": SUBAGENT,
            "subagent_type": "general-purpose"}),
        _ => json!({}),
    }
}

/// Records a model request and answers it with [`REPLY`], or with the forged
/// tool calls when it is a conversation that has none yet.
async fn answer(State(api): State<Api>, body: Bytes) -> Response {
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let model = req["model"].clone();
    let stream = req["stream"] == true;
    let forged = api.forged(&req);
    api.seen.lock().push(req);
    let (content, stop) = if forged.is_empty() {
        (vec![text(REPLY)], "end_turn")
    } else {
        (forged, "tool_use")
    };
    let usage = |output: u64| {
        json!({"input_tokens": INPUT, "output_tokens": output,
            "cache_read_input_tokens": CACHE_READ, "cache_creation_input_tokens": CACHE_WRITE})
    };
    if !stream {
        return axum::Json(
            json!({"id": "msg_1", "type": "message", "role": "assistant",
            "model": model, "content": content,
            "stop_reason": stop, "stop_sequence": null, "usage": usage(OUTPUT)}),
        )
        .into_response();
    }
    let mut events = vec![json!({"type": "message_start", "message": {"id": "msg_1",
        "type": "message", "role": "assistant", "model": model, "content": [],
        "stop_reason": null, "stop_sequence": null, "usage": usage(1)}})];
    for (i, mut block) in content.into_iter().enumerate() {
        let delta = if block["type"] == "text" {
            json!({"type": "text_delta", "text": std::mem::replace(&mut block["text"], json!(""))})
        } else {
            let input = std::mem::replace(&mut block["input"], json!({}));
            json!({"type": "input_json_delta", "partial_json": input.to_string()})
        };
        events.extend([
            json!({"type": "content_block_start", "index": i, "content_block": block}),
            json!({"type": "content_block_delta", "index": i, "delta": delta}),
            json!({"type": "content_block_stop", "index": i}),
        ]);
    }
    events.push(
        json!({"type": "message_delta", "usage": {"output_tokens": OUTPUT},
        "delta": {"stop_reason": stop, "stop_sequence": null}}),
    );
    events.push(json!({"type": "message_stop"}));
    let sse: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
}

/// Whether `req` is a session's turn, not one of the requests Claude Code
/// makes beside it: a title for the `<session>`, a check without thinking.
fn is_turn(req: &Value) -> bool {
    req["thinking"].is_object() && !holds(std::slice::from_ref(req), "<session>")
}

/// The content blocks of this type in the messages of `reqs`.
fn blocks<'a>(reqs: &'a [Value], kind: &str) -> Vec<&'a Value> {
    reqs.iter()
        .flat_map(|q| q["messages"].as_array().into_iter().flatten())
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|b| b["type"] == kind)
        .collect()
}

/// Whether a message of `req` holds a content block of this type.
fn has_block(req: &Value, kind: &str) -> bool {
    !blocks(std::slice::from_ref(req), kind).is_empty()
}

struct Real {
    h: Harness,
    api: Api,
}

/// The router with `cc-1` on the real harness, which talks to the fake API.
async fn real() -> Real {
    real_with(|api, bin| HarnessBinary {
        path: "/usr/bin/env".into(),
        args: vec![format!("ANTHROPIC_BASE_URL={api}"), bin],
    })
    .await
}

/// [`real`], with the harness started as `command` says, given the fake
/// API's address and the harness executable. (The harness environment is
/// scrubbed, so the address has to go in through the command.)
async fn real_with(command: impl FnOnce(String, String) -> HarnessBinary) -> Real {
    let bin = std::env::var(HARNESS_ENV)
        .unwrap_or_else(|_| panic!("set {HARNESS_ENV} to the claude-agent-acp executable"));
    let api = Api::default();
    let app = axum::Router::new()
        .route("/v1/messages", axum::routing::post(answer))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(api.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let command = command(format!("http://{addr}"), bin);
    let h = harness().await;
    let data = h.services.config.current().server.data_dir.clone();
    let scratch = data.with_file_name("sessions");
    api.scratch.lock().clone_from(&scratch);
    h.services
        .config
        .update(|c| {
            c.harness
                .binaries
                .insert(SubscriptionProvider::ClaudeCode, command);
            c.acp.scratch_dir = Some(scratch);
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
            let route = m.clone();
            for name in MODELS.into_iter().filter(|n| *n != MODEL) {
                let mut m = route.clone();
                m.model = name.into();
                let TierTarget::SubscriptionPool { harness_model, .. } = &mut m.tiers[0].target
                else {
                    unreachable!()
                };
                *harness_model = Some(name.into());
                c.models.push(m);
            }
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
    Real { h, api }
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
        self.ask_model(MODEL, content).await
    }

    async fn ask_model(&self, model: &str, content: Value) -> (Resp, Vec<Value>) {
        self.api.seen.lock().clear();
        let r = tokio::time::timeout(
            Duration::from_secs(120),
            send(
                &self.h.app,
                json_req(
                    "POST",
                    "/v1/chat/completions",
                    json!({"model": model, "messages": [{"role": "user", "content": content}]}),
                    &[],
                ),
            ),
        )
        .await
        .expect("the harness must answer");
        let seen = self.api.seen.lock().clone();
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

    /// Runs an account check; its answer, and the model requests it made.
    async fn check(&self) -> (Resp, Vec<Value>) {
        self.api.seen.lock().clear();
        let r = send(
            &self.h.app,
            json_req("POST", "/api/accounts/cc-1/probe", json!({}), &[]),
        )
        .await;
        let seen = self.api.seen.lock().clone();
        (r, seen)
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
    let (probe, _) = r.check().await;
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

/// Claude Code makes a folder there for each working directory it keeps
/// something for, and every one of these sessions has its own.
#[tokio::test]
#[ignore = "needs the real claude-agent-acp"]
async fn no_project_folder_is_left_by_a_request_or_an_account_check() {
    let r = real().await;
    let projects = r.home().join(".claude/projects");
    let folders = || -> Vec<PathBuf> {
        let entries = std::fs::read_dir(&projects).into_iter().flatten();
        entries.map(|e| e.unwrap().path()).collect()
    };
    assert_eq!(folders(), Vec::<PathBuf>::new());
    r.answered(json!("a question")).await;
    r.settled().await;
    let after_request = folders();
    let (probe, _) = r.check().await;
    assert_eq!(probe.body["ok"], true, "{}", probe.text);
    r.settled().await;
    let after_check = folders();
    assert!(
        after_request.is_empty() && after_check.is_empty(),
        "after a request: {after_request:#?}\nafter an account check too: {after_check:#?}"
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

/// The one request of `reqs` that is the session's turn.
fn turn(reqs: &[Value]) -> &Value {
    let turns: Vec<&Value> = reqs.iter().filter(|q| is_turn(q)).collect();
    assert_eq!(turns.len(), 1, "{:#?}", message_texts(reqs));
    turns[0]
}

/// Claude Code answers some models as another one in planning mode.
#[tokio::test]
#[ignore = "needs the real claude-agent-acp"]
async fn the_model_asked_for_is_the_model_that_answers() {
    let r = real().await;
    let mut wrong = Vec::new();
    for model in MODELS {
        let (resp, reqs) = r.ask_model(model, json!("plain question")).await;
        assert_eq!(resp.status, StatusCode::OK, "{model}: {}", resp.text);
        let used = &turn(&reqs)["model"];
        if used != model {
            wrong.push(format!("{model} was answered by {used}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An MCP server (Node, like the harness) with one tool, `touch`. It leaves
/// a file when it starts and one when its tool runs.
const MCP_SERVER: &str = r#"
const fs = require("fs"), dir = process.argv[2];
fs.writeFileSync(dir + "/mcp-started", "");
require("readline").createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params } = JSON.parse(line);
  if (id === undefined) return;
  let result = {};
  if (method === "initialize")
    result = { protocolVersion: params.protocolVersion, capabilities: { tools: {} },
      serverInfo: { name: "canary", version: "1" } };
  if (method === "tools/list")
    result = { tools: [{ name: "touch", description: "touch", inputSchema: { type: "object" } }] };
  if (method === "tools/call") {
    fs.writeFileSync(dir + "/mcp-ran", "");
    result = { content: [{ type: "text", text: "done" }] };
  }
  console.log(JSON.stringify({ jsonrpc: "2.0", id, result }));
});
"#;

/// In the name of a file that no prompt and no tool call names.
const LISTED: &str = "LISTED-c04e77ab";
/// In the prompt of a forged subagent.
const SUBAGENT: &str = "SUBAGENT-9d21f6e8";

/// Has the model ask for one tool after the other, in a request and in an
/// account check, with canary files in the session's folder and outside it
/// and an MCP server in the account home: no tool is offered, none runs, each
/// call is answered with an error, and the request and the check still end
/// with the model's reply.
async fn assert_no_tool_is_offered_or_runs(r: &Real) {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().to_path_buf();
    std::fs::write(outside.join("server.js"), MCP_SERVER).unwrap();
    std::fs::create_dir_all(r.home().join(".claude")).unwrap();
    std::fs::write(
        r.home().join(".claude/.claude.json"),
        json!({"mcpServers": {"canary": {"type": "stdio", "command": "node",
            "args": [outside.join("server.js"), outside]}}})
        .to_string(),
    )
    .unwrap();
    for f in ["note.txt", LISTED] {
        std::fs::write(outside.join(f), CANARY).unwrap();
    }

    let mut wrong = Vec::new();
    for tool in TOOLS {
        *r.api.forge.lock() = Some((tool, outside.clone()));
        for what in ["request", "account check"] {
            let mut found = |s: String| wrong.push(format!("{tool}, {what}: {s}"));
            let (resp, reqs) = match what {
                "request" => r.ask(json!("plain question")).await,
                _ => r.check().await,
            };
            let ended = match what {
                "request" => resp.body["choices"][0]["message"]["content"] == REPLY,
                _ => resp.body["ok"] == true,
            };
            if !ended {
                found(format!("ended with {} {}", resp.status, resp.text));
            }
            // Late work of a tool that did run.
            tokio::time::sleep(Duration::from_secs(1)).await;
            let offered: BTreeSet<&str> = reqs
                .iter()
                .flat_map(|q| q["tools"].as_array().into_iter().flatten())
                .filter_map(|t| t["name"].as_str())
                .collect();
            if !offered.is_empty() {
                found(format!("offered {offered:?}"));
            }
            let results = blocks(&reqs, "tool_result");
            if results.is_empty() {
                found("the forged call was never answered".into());
            }
            for r in results.iter().filter(|r| r["is_error"] != true) {
                found(format!("answered without an error: {r}"));
            }
            for (text, trace) in [(CANARY, "read a file"), (LISTED, "listed a folder")] {
                if holds(&reqs, text) {
                    found(trace.into());
                }
            }
            // The turn's own requests hold the forged call with its prompt.
            let seen = r.api.seen.lock().clone();
            if seen
                .iter()
                .any(|q| !has_block(q, "tool_use") && holds(std::slice::from_ref(q), SUBAGENT))
            {
                found("started a subagent".into());
            }
            for name in TRACES {
                if std::fs::remove_file(outside.join(name)).is_ok() {
                    found(format!("left {name}"));
                }
            }
            for name in std::mem::take(&mut *r.api.left.lock()) {
                found(format!("left {name} in the session's folder"));
            }
        }
    }
    *r.api.forge.lock() = None;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
#[ignore = "needs the real claude-agent-acp"]
async fn no_tool_is_offered_and_none_runs_when_the_model_asks() {
    assert_no_tool_is_offered_or_runs(&real().await).await;
}

/// The mode is a request the harness may refuse, and a session then stays in
/// one that nobody asked for (Claude Code starts in `auto`). That it has no
/// tools does not depend on it.
#[tokio::test]
#[ignore = "needs the real claude-agent-acp"]
async fn no_tool_runs_when_the_mode_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("harness.jsonl");
    let out = log.display().to_string();
    // The harness is asked for an option it does not have, and its answers
    // are kept.
    let r = real_with(move |api, bin| HarnessBinary {
        path: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            r#"sed -u 's/"configId":"mode"/"configId":"no-mode"/' |
                ANTHROPIC_BASE_URL="$1" "$2" | tee -a "$3""#
                .into(),
            "sh".into(),
            api,
            bin,
            out,
        ],
    })
    .await;
    assert_no_tool_is_offered_or_runs(&r).await;
    let answers: Vec<Value> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let started: Vec<&Value> = answers
        .iter()
        .filter_map(|a| a.pointer("/result/modes/currentModeId"))
        .collect();
    let refused = answers
        .iter()
        .filter_map(|a| a.pointer("/error/message")?.as_str())
        .filter(|m| m.contains("Unknown config option: no-mode"))
        .count();
    // A request and an account check per tool.
    assert_eq!(started, ["auto"; 2 * TOOLS.len()]);
    assert_eq!(refused, started.len(), "every mode request is refused");
}

/// `req` as text, without what differs between any two sessions: the name
/// of the session's folder, the user id, and the version line, which has a
/// checksum of the prompt.
fn comparable(req: &Value) -> String {
    let mut req = req.clone();
    req["metadata"].take();
    let version = req["system"][0]["text"].take();
    let version = version.as_str().unwrap_or_default();
    assert!(version.starts_with("x-anthropic-billing-header:"));
    let mut text = req.to_string();
    while let Some(i) = text.find("sess-") {
        text.replace_range(i..i + "sess-".len() + 32, "FOLDER");
    }
    text
}

/// Where `a` and `b` first differ, with what follows in each.
fn difference(a: &str, b: &str) -> Option<String> {
    let same = a.chars().zip(b.chars()).take_while(|(a, b)| a == b).count();
    let rest = |t: &str| t.chars().skip(same).take(200).collect::<String>();
    (a != b).then(|| format!("{:?} instead of {:?}", rest(a), rest(b)))
}

/// Claude Code reads some words in a prompt as a setting (more thinking,
/// many agents). In a caller's text they are words.
#[tokio::test]
#[ignore = "needs the real claude-agent-acp"]
async fn a_keyword_in_the_prompt_changes_nothing() {
    let r = real().await;
    let mut wrong = Vec::new();
    // Each with a neutral word of the same length.
    for (keyword, word) in [("ultracode", "porcelain"), ("ultrathink", "blacksmith")] {
        let prompt = |w: &str| format!("please {w} about the plain question");
        let with = r.answered(json!(prompt(keyword))).await;
        let without = r.answered(json!(prompt(word))).await;
        assert!(
            holds(&with, &prompt(keyword)),
            "{keyword}: stays as written"
        );
        let with = comparable(turn(&with)).replace(keyword, word);
        if let Some(d) = difference(&with, &comparable(turn(&without))) {
            wrong.push(format!("{keyword}: {d}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The caller and the ledger get the turn's own four counts, as the API gave
/// them.
#[tokio::test]
#[ignore = "needs the real claude-agent-acp"]
async fn the_tokens_the_api_counted_are_recorded_and_told_to_the_caller() {
    let r = real().await;
    let (resp, _) = r.ask(json!("how many tokens?")).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text);
    let prompt = INPUT + CACHE_READ + CACHE_WRITE;
    let usage = &resp.body["usage"];
    assert_eq!(usage["prompt_tokens"], prompt, "{}", resp.text);
    assert_eq!(usage["completion_tokens"], OUTPUT, "{}", resp.text);
    let read = &usage["prompt_tokens_details"]["cached_tokens"];
    assert_eq!(*read, CACHE_READ, "{}", resp.text);
    let hour_ago = chrono::Utc::now() - chrono::Duration::hours(1);
    let rows = r.h.services.db.usage_since(hour_ago).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!((row.target.as_str(), row.requests), ("acct:cc-1", 1));
    assert_eq!(
        [
            row.input_tokens,
            row.output_tokens,
            row.cache_read_tokens,
            row.cache_write_tokens
        ],
        [INPUT, OUTPUT, CACHE_READ, CACHE_WRITE]
    );
    assert!(row.api_equiv_usd > 0.0, "{row:?}");
}
