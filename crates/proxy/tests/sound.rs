//! Sound (`POST /v1/mcp/sound`, `GET /v1/sound/files/{id}`) against a mock
//! upstream. Tests are named by the invariant (a to k) they hold.

mod common;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{any, post};
use axum::{Extension, Router};
use common::*;
use pill_router_core::quota::AccountQuota;
use pill_router_core::routing::{RoutingPriority, account_model_key};
use pill_router_core::{CallerIdentity, ManualClock, OAuthCredential, SubscriptionProvider};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;

const MCP: &str = "/v1/mcp/sound";
const UP_ID: &str = "audiogen_0123456789abcdef0123456789abcdef";
const PROMPT: &str = "prompt-sentinel rain on a tin roof";
const LINE: &str = "transcript-sentinel hello there";
const SIG: &str = "sig-sentinel";
/// Upstream text that must never reach a client, a log or the ledger.
const UP_TEXT: &str = "upstream-text-sentinel";
const WAV: &[u8] = b"RIFF....WAVEfmt mock clip";

/// Nothing from this list may reach a client.
const NEVER_SHOWN: &[&str] = &[
    "audiogen_",
    "sediment://",
    ".dat",
    "_meta",
    "oaiusercontent",
    "openai",
    SIG,
    UP_TEXT,
    "tok-",
    "chatgpt",
];

#[derive(Clone)]
enum Step {
    /// A status, a body, a content type and headers.
    Http(u16, String, &'static str, Vec<(&'static str, &'static str)>),
    /// An SSE body that breaks off.
    Cut(String),
    Wait(Duration, Box<Step>),
}

/// A status, headers and a body.
type FileReply = (u16, Vec<(&'static str, String)>, Vec<u8>);

/// The plugin endpoint, a `/responses` endpoint and the download host in one.
#[derive(Clone, Default)]
struct Up {
    calls: Recorder,
    downloads: Recorder,
    script: Arc<Mutex<VecDeque<Step>>>,
    /// Replaces the download host's answer.
    file: Arc<Mutex<Option<FileReply>>>,
    link: Arc<Mutex<Option<String>>>,
}

fn rpc(result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "result": result})
}

fn event(v: &Value) -> String {
    format!("event: message\ndata: {v}\n\n")
}

fn as_sse(result: Value) -> Step {
    Step::Http(200, event(&rpc(result)), "text/event-stream", vec![])
}

fn status(code: u16) -> Step {
    let body = json!({"detail": UP_TEXT}).to_string();
    Step::Http(code, body, "application/json", vec![])
}

fn tool_error(structured: Value) -> Step {
    as_sse(json!({
        "content": [{"type": "text", "text": format!("{UP_TEXT} {UP_ID}")}],
        "structuredContent": structured,
        "isError": true,
    }))
}

fn pending() -> Step {
    as_sse(json!({
        "content": [
            {"type": "text", "text": "Status: pending"},
            {"type": "text", "text": format!("Task ID: {UP_ID}")},
        ],
        "structuredContent": null,
    }))
}

fn completed(link: &str) -> Value {
    json!({
        "content": [
            {
                "type": "resource_link", "name": "state.dat", "uri": "sediment://file_2",
                "mimeType": "application/octet-stream", "size": 9,
                "_meta": {"openai/downloadUrl": "https://files.oaiusercontent.com/files/2/raw"},
            },
            {
                "type": "resource_link", "name": format!("{UP_ID}.wav"),
                "uri": "sediment://file_1", "mimeType": "audio/wav", "size": WAV.len(),
                "_meta": {"openai/downloadUrl": link},
            },
            {"type": "text", "text": format!("A notice. {UP_TEXT}")},
            {"type": "text", "text": format!("Task ID: {UP_ID}")},
        ],
        "structuredContent": null,
    })
}

fn voice_list() -> Value {
    let mut voices = vec![
        json!({"voice_id": "voice_calm", "description": "Calm\u{7} low narrator", "preview": UP_TEXT}),
        json!({"voice_id": "voice_bright", "description": "Bright young narrator"}),
        json!({"voice_id": "not a voice id", "description": "dropped"}),
    ];
    for i in 0..60 {
        voices.push(json!({"voice_id": format!("voice_n{i}"), "description": "Filler"}));
    }
    json!({
        "content": [],
        "structuredContent": {"source": "voicecaster", "total": voices.len(), "voices": voices},
    })
}

fn respond(
    status: u16,
    body: Body,
    ct: &str,
    headers: &[(&'static str, &'static str)],
) -> Response {
    let mut r = Response::new(body);
    *r.status_mut() = StatusCode::from_u16(status).unwrap();
    r.headers_mut().insert("content-type", ct.parse().unwrap());
    for (k, v) in headers {
        r.headers_mut().insert(*k, v.parse().unwrap());
    }
    r
}

impl Up {
    fn then(&self, s: Step) -> &Self {
        self.script.lock().unwrap().push_back(s);
        self
    }

    fn tool(call: &Value) -> &str {
        call["params"]["name"].as_str().unwrap_or_default()
    }

    /// How often each upstream tool was called.
    fn count(&self, tool: &str) -> usize {
        let bodies = self.calls.bodies.lock();
        bodies.iter().filter(|b| Self::tool(b) == tool).count()
    }

    fn renders(&self) -> usize {
        self.count("sound.generate_audio") + self.count("sound.extend_audio")
    }

    /// The accounts called, in order, by their tokens.
    fn accounts(&self) -> Vec<String> {
        let headers = self.calls.headers.lock();
        headers
            .iter()
            .map(|h| h["authorization"].to_str().unwrap()["Bearer tok-".len()..].to_string())
            .collect()
    }

    fn default_step(&self, body: &Value) -> Step {
        match Self::tool(body) {
            "sound.list_voices" => as_sse(voice_list()),
            _ => {
                let link = self.link.lock().unwrap().clone().unwrap_or_else(|| {
                    format!("https://files.oaiusercontent.com/files/1/raw?{SIG}=1")
                });
                as_sse(completed(&link))
            }
        }
    }

    async fn spawn(&self) -> String {
        let me = self.clone();
        let plugin = post(move |h: HeaderMap, b: Bytes| {
            let me = me.clone();
            async move {
                me.calls.record(&h, &b);
                let next = me.script.lock().unwrap().pop_front();
                let mut step = next.unwrap_or_else(|| me.default_step(&me.calls.last_body()));
                while let Step::Wait(d, then) = step {
                    tokio::time::sleep(d).await;
                    step = *then;
                }
                match step {
                    Step::Http(s, body, ct, headers) => respond(s, body.into(), ct, &headers),
                    Step::Cut(start) => {
                        let parts = futures::stream::iter([
                            Ok(Bytes::from(start)),
                            Err(std::io::Error::other("cut")),
                        ]);
                        respond(200, Body::from_stream(parts), "text/event-stream", &[])
                    }
                    Step::Wait(..) => unreachable!(),
                }
            }
        });
        let me = self.clone();
        let files = any(move |h: HeaderMap, b: Bytes| {
            let me = me.clone();
            async move {
                me.downloads.record(&h, &b);
                match me.file.lock().unwrap().clone() {
                    None => respond(200, WAV.into(), "text/html", &[]),
                    Some((status, headers, body)) => {
                        let mut r = respond(status, body.into(), "text/html", &[]);
                        for (k, v) in headers {
                            r.headers_mut().insert(k, v.parse().unwrap());
                        }
                        r
                    }
                }
            }
        });
        let responses = post(|| async {
            sse(concat!(
                "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"m\",\"delta\":\"served\"}\n\n",
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":2,\"total_tokens\":7}}}\n\n",
            ))
        });
        spawn(
            Router::new()
                .route("/backend-api/ps/mcp", plugin)
                .route("/backend-api/codex/responses", responses)
                .route("/files/{*rest}", files),
        )
        .await
    }
}

fn toml(base: &str, sound: &str, accounts: &str) -> String {
    format!(
        "[pollers]\nopenai_base_url = \"{base}\"\n[sound]\nenabled = true\n{sound}\n{accounts}\n\
         [[models]]\nmodel = \"gpt-explicit\"\n[[models.tiers]]\n\
         target = {{ kind = \"subscription_pool\", provider = \"codex\" }}\n"
    )
}

fn codex(id: &str) -> String {
    format!("[[accounts]]\nid = \"{id}\"\nprovider = \"codex\"\nhttp_oauth_enabled = true\n")
}

fn seed(h: &Harness, id: &str) {
    let provider = h.state.config.current().account(id).unwrap().provider;
    h.db.upsert_account(id, provider, "", "active").unwrap();
    let cred = OAuthCredential {
        access_token: format!("tok-{id}").as_str().into(),
        account_ref: Some(format!("ref-{id}")),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, id, &cred.to_secret(), None)
        .unwrap();
    let quota = AccountQuota::new(id, provider, h.router.now());
    h.router.quotas().upsert(quota);
}

fn harness(base: &str, sound: &str, opts: HarnessOpts) -> Harness {
    let h = Harness::with(&toml(base, sound, &(codex("a") + &codex("b"))), opts);
    seed(&h, "a");
    seed(&h, "b");
    h.state.sound.set_download_origin(base.parse().unwrap());
    h
}

/// Accounts `a` and `b`, `a` first, on a mock upstream.
async fn setup(sound: &str) -> (Up, Harness) {
    let up = Up::default();
    let base = up.spawn().await;
    (up, harness(&base, sound, HarnessOpts::default()))
}

/// `h`'s app as API key `key` sees it.
fn as_key(h: &Harness, key: &str, models: &[&str]) -> Router {
    h.app.clone().layer(Extension(CallerIdentity {
        api_key_id: Some(key.into()),
        allowed_models: models.iter().map(|m| m.to_string()).collect(),
        private: false,
    }))
}

async fn rpc_to(app: &Router, method: &str, params: Value) -> (StatusCode, Value) {
    let body = json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params});
    let req = Request::post(MCP)
        .header("content-type", "application/json")
        .header("host", "router.test:8317")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (s, _, b) = send(app.clone(), req).await;
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

/// A tool's result, after checking that nothing of the upstream's shows.
async fn call_on(app: &Router, tool: &str, arguments: Value) -> Value {
    let params = json!({"name": tool, "arguments": arguments});
    let (s, v) = rpc_to(app, "tools/call", params).await;
    assert_eq!(s, 200, "{v}");
    let text = v.to_string();
    for bad in NEVER_SHOWN {
        assert!(!text.contains(bad), "{bad} shown: {text}");
    }
    let r = v["result"].clone();
    let copy = r["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{v}"));
    let copy: Value = serde_json::from_str(copy).unwrap();
    assert_eq!(copy, r["structuredContent"]);
    r
}

async fn call(h: &Harness, tool: &str, arguments: Value) -> Value {
    call_on(&h.app, tool, arguments).await
}

fn clip() -> Value {
    json!({"caption": {"description": PROMPT}, "seconds": 1.0})
}

fn speech() -> Value {
    json!({
        "caption": {"description": PROMPT}, "seconds": 2.0, "voice_id": "voice_calm",
        "transcript": [{"text": LINE, "start": 0.0, "end": 2.0}],
    })
}

fn state_of(r: &Value) -> (&str, &str) {
    let s = &r["structuredContent"];
    (
        s["status"].as_str().unwrap_or_default(),
        s["error"]["code"].as_str().unwrap_or_default(),
    )
}

fn task_id(r: &Value) -> String {
    let id = r["structuredContent"]["task_id"].as_str();
    id.unwrap_or_else(|| panic!("no task: {r}")).to_string()
}

/// The path of a finished render's file.
fn file_path(r: &Value) -> String {
    let url = r["structuredContent"]["file"]["url"].as_str();
    let uri: Uri = url
        .unwrap_or_else(|| panic!("no file: {r}"))
        .parse()
        .unwrap();
    uri.path().to_string()
}

async fn fetch(app: &Router, path: &str) -> (StatusCode, HeaderMap, Bytes) {
    send(app.clone(), Request::get(path).body(Body::empty()).unwrap()).await
}

fn usage(h: &Harness) -> Vec<(String, String, u64, u64)> {
    h.db.usage_since(chrono::Utc::now() - chrono::Duration::hours(2))
        .unwrap()
        .into_iter()
        .filter(|u| u.model == "codex-sound")
        .map(|u| {
            (
                u.model,
                u.target,
                u.requests,
                u.input_tokens + u.output_tokens,
            )
        })
        .collect()
}

// ------------------------------------------------------------- protocol

#[tokio::test]
async fn speaks_stateless_mcp() {
    let (up, h) = setup("").await;
    let asked = json!({"protocolVersion": "2025-03-26"});
    let (s, v) = rpc_to(&h.app, "initialize", asked).await;
    assert_eq!((s, &v["id"]), (StatusCode::OK, &json!(7)));
    assert_eq!(v["result"]["protocolVersion"], "2025-03-26");
    let asked = json!({"protocolVersion": "1999-01-01"});
    let (_, v) = rpc_to(&h.app, "initialize", asked).await;
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        rpc_to(&h.app, "ping", Value::Null).await.1["result"],
        json!({})
    );
    let (_, v) = rpc_to(&h.app, "tools/list", Value::Null).await;
    assert_eq!(v["result"]["tools"].as_array().unwrap().len(), 5);

    // A notification is accepted and runs nothing, a tool call included.
    for method in ["notifications/initialized", "tools/call"] {
        let body = json!({
            "jsonrpc": "2.0", "method": method,
            "params": {"name": "generate_audio", "arguments": clip()},
        });
        let (s, headers, b) = h.post(MCP, body).await;
        assert_eq!((s, b.len()), (StatusCode::ACCEPTED, 0), "{method}");
        assert!(headers.get("mcp-session-id").is_none());
    }
    // A batch would pass a key's rate limit as one request.
    let one = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    for bad in [json!([one, one]), json!([]), json!("x"), json!({"id": 1})] {
        assert_eq!(h.post(MCP, bad.clone()).await.0, 400, "{bad}");
    }
    for method in [Method::GET, Method::DELETE, Method::PUT] {
        let req = Request::builder()
            .method(method.clone())
            .uri(MCP)
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(h.app.clone(), req).await.0, 405, "{method}");
    }
    assert_eq!(up.calls.count(), 0);
}

#[tokio::test]
async fn a_finished_render_has_the_contract_shape() {
    let (up, h) = setup("").await;
    let r = call(&h, "generate_audio", clip()).await;
    assert_eq!(r["isError"], false);
    let s = &r["structuredContent"];
    assert_eq!((state_of(&r).0, &s["seconds"]), ("completed", &json!(1.0)));
    assert!(task_id(&r).starts_with("snd_"));
    let file = &s["file"];
    let url = file["url"].as_str().unwrap();
    assert!(
        url.starts_with("http://router.test:8317/v1/sound/files/"),
        "{url}"
    );
    assert!(file["name"].as_str().unwrap().ends_with(".wav"));
    assert_eq!(
        (&file["mime_type"], &file["size"]),
        (&json!("audio/wav"), &json!(WAV.len()))
    );
    let blocks = r["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(
        (&blocks[1]["type"], &blocks[1]["uri"]),
        (&json!("resource_link"), &file["url"])
    );

    // What went upstream, and as whom.
    let sent = up.calls.last_body();
    assert_eq!(sent["method"], "tools/call");
    assert_eq!(
        sent["params"],
        json!({"name": "sound.generate_audio", "arguments": clip()})
    );
    let hd = up.calls.last_headers();
    for (k, v) in [
        ("authorization", "Bearer tok-a"),
        ("chatgpt-account-id", "ref-a"),
        ("x-openai-product-sku", "codex"),
        ("mcp-protocol-version", "2025-06-18"),
        ("originator", "codex_cli_rs"),
        ("accept", "application/json, text/event-stream"),
    ] {
        assert_eq!(hd[k], v, "{k}");
    }

    // `public_url` names the router when set; a plain JSON reply reads alike.
    h.state
        .config
        .update(|c| {
            c.server.public_url = Some("https://router.example.com/".into());
            Ok(())
        })
        .unwrap();
    let link = "https://files.oaiusercontent.com/x";
    let body = rpc(completed(link)).to_string();
    up.then(Step::Http(200, body, "application/json", vec![]));
    let r = call(&h, "extend_audio", speech()).await;
    let url = r["structuredContent"]["file"]["url"].as_str().unwrap();
    assert!(
        url.starts_with("https://router.example.com/v1/sound/files/"),
        "{url}"
    );
    assert_eq!(up.calls.last_body()["params"]["arguments"], speech());
}

#[tokio::test]
async fn voices_are_stock_filtered_paged_and_cached() {
    let (up, h) = setup("").await;
    let r = call(&h, "list_voices", json!({"query": "NARRATOR low"})).await;
    let s = &r["structuredContent"];
    assert_eq!(s["total"], 1);
    assert_eq!(
        s["voices"],
        json!([{"voice_id": "voice_calm", "description": "Calm  low narrator"}])
    );
    let r = call(&h, "list_voices", json!({})).await;
    let s = &r["structuredContent"];
    // 62 usable: the one with a malformed id is dropped.
    assert_eq!(
        (s["voices"].as_array().unwrap().len(), &s["total"]),
        (20, &json!(62))
    );
    let r = call(&h, "list_voices", json!({"limit": 50, "offset": 60})).await;
    assert_eq!(
        r["structuredContent"]["voices"].as_array().unwrap().len(),
        2
    );
    let r = call(&h, "get_voice", json!({"voice_id": "voice_bright"})).await;
    assert_eq!(
        r["structuredContent"]["description"],
        "Bright young narrator"
    );
    let r = call(&h, "get_voice", json!({"voice_id": "voice_saved"})).await;
    assert_eq!(
        (state_of(&r).1, &r["isError"]),
        ("voice_unavailable", &json!(true))
    );
    // One upstream read served them all, for the stock voices only.
    assert_eq!(up.calls.count(), 1);
    assert_eq!(
        up.calls.last_body()["params"],
        json!({"name": "sound.list_voices", "arguments": {"source": "voicecaster"}})
    );
}

#[tokio::test]
async fn a_list_of_another_source_is_never_shown() {
    let (up, h) = setup("").await;
    let mut own = voice_list();
    own["structuredContent"]["source"] = json!("personal");
    up.then(as_sse(own));
    let r = call(&h, "list_voices", json!({})).await;
    assert_eq!(state_of(&r), ("failed", "unavailable"));
}

#[tokio::test]
async fn the_switch_is_live() {
    let (up, h) = setup("").await;
    let path = file_path(&call(&h, "generate_audio", clip()).await);
    let caps = |b: Bytes| serde_json::from_slice::<Value>(&b).unwrap()["sound"].clone();
    let want = json!({"version": 1, "mcp": MCP, "available": true});
    assert_eq!(caps(h.get("/v1/capabilities").await.2), want);
    let set = |on: bool| {
        let update = h.state.config.update(|c| {
            c.sound.enabled = on;
            Ok(())
        });
        update.unwrap();
    };
    set(false);
    assert_eq!(rpc_to(&h.app, "tools/list", Value::Null).await.0, 404);
    assert_eq!(fetch(&h.app, &path).await.0, 404);
    assert_eq!(caps(h.get("/v1/capabilities").await.2), Value::Null);
    assert_eq!(up.calls.count(), 1);
    set(true);
    assert_eq!(fetch(&h.app, &path).await.0, 200);
}

// --------------------------------------------------------- A: default deny

#[tokio::test]
async fn a_nothing_outside_the_five_tools_reaches_upstream() {
    let (up, h) = setup("").await;
    for name in [
        "",
        "create_voice",
        "list_generations",
        "sound.generate_audio",
        "sound.create_voice",
        "sound.list_generations",
        "Generate_audio",
        "generate_audio ",
        "gmail.search",
        "github.create_issue",
        "automations.create",
    ] {
        let params = json!({"name": name, "arguments": clip()});
        let (_, v) = rpc_to(&h.app, "tools/call", params).await;
        assert_eq!(v["error"]["code"], -32602, "{name}: {v}");
    }
    for method in [
        "resources/list",
        "resources/read",
        "resources/templates/list",
        "prompts/list",
        "prompts/get",
        "completion/complete",
        "logging/setLevel",
        "sound.generate_audio",
    ] {
        let (_, v) = rpc_to(&h.app, method, json!({"uri": "sediment://file_1"})).await;
        assert_eq!(v["error"]["code"], -32601, "{method}: {v}");
    }
    for tool in ["generate_audio", "extend_audio"] {
        for (key, value) in [
            ("source_state", json!({"file_id": "f", "download_url": "u"})),
            ("retry_task_id", json!(UP_ID)),
            ("transcript_mode", json!("exact")),
            ("sampling", json!({})),
            ("source", json!("personal")),
            ("extra", json!(1)),
        ] {
            let mut a = if tool == "extend_audio" {
                speech()
            } else {
                clip()
            };
            a[key] = value;
            let r = call_on(&h.app, tool, a).await;
            assert_eq!(state_of(&r), ("failed", "invalid_argument"), "{tool} {key}");
            assert_eq!(r["isError"], true);
        }
    }
    let mut nested = clip();
    nested["caption"]["extra"] = json!(1);
    let mut with_words = clip();
    with_words["transcript"] = speech()["transcript"].clone();
    let mut silent = speech();
    silent["transcript"] = json!([{"text": LINE, "throughout": true}]);
    for (tool, a) in [
        ("generate_audio", nested),
        ("generate_audio", with_words),
        ("generate_audio", json!([1])),
        ("extend_audio", silent),
        ("list_voices", json!({"source": "personal"})),
        (
            "get_voice",
            json!({"voice_id": "voice_calm", "source": "personal"}),
        ),
        (
            "get_audio_result",
            json!({"task_id": "snd_1", "download": true}),
        ),
    ] {
        let r = call(&h, tool, a.clone()).await;
        assert_eq!(state_of(&r).1, "invalid_argument", "{tool} {a}");
    }
    // An upstream id is not a task of the router's.
    let r = call_on(&h.app, "get_audio_result", json!({"task_id": UP_ID})).await;
    assert_eq!(state_of(&r).1, "not_found");
    assert_eq!(up.calls.count(), 0);
}

// ------------------------------------------------------------ B: isolation

#[tokio::test]
async fn b_another_keys_ids_read_as_unknown() {
    let (up, h) = setup("").await;
    let (k1, k2) = (as_key(&h, "key-1", &[]), as_key(&h, "key-2", &[]));
    let r = call_on(&k1, "generate_audio", clip()).await;
    let (id, path) = (task_id(&r), file_path(&r));
    let (made_up, no_path) = (
        format!("snd_{}", "0".repeat(48)),
        format!("/v1/sound/files/sndf_{}", "0".repeat(48)),
    );
    let before = up.calls.count();
    for app in [&k2, &h.app] {
        let foreign = call_on(app, "get_audio_result", json!({"task_id": id})).await;
        let unknown = call_on(app, "get_audio_result", json!({"task_id": made_up})).await;
        assert_eq!(state_of(&foreign).1, "not_found");
        assert_eq!(foreign, unknown);
        assert_eq!(fetch(app, &path).await, fetch(app, &no_path).await);
        assert_eq!(fetch(app, &path).await.0, 404);
    }
    assert_eq!(
        up.calls.count(),
        before,
        "no upstream call for a foreign id"
    );
    // Its own key reads it.
    let own = call_on(&k1, "get_audio_result", json!({"task_id": id})).await;
    assert_eq!(state_of(&own).0, "completed");
    assert_eq!(fetch(&k1, &path).await.0, 200);
}

// ---------------------------------------------------- C: never render twice

#[tokio::test]
async fn c_a_refused_render_moves_to_the_next_account() {
    for code in [401, 403, 429] {
        let (up, h) = setup("").await;
        up.then(status(code));
        let r = call(&h, "generate_audio", clip()).await;
        assert_eq!(state_of(&r).0, "completed", "{code}");
        assert_eq!(up.accounts(), ["a", "b"], "{code}");
    }
}

#[tokio::test]
async fn c_an_unclear_answer_is_never_sent_again() {
    let half = event(&rpc(completed("x")));
    let rpc_err = json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32603, "message": UP_TEXT}});
    let html = Step::Http(200, "<html>".into(), "text/html", vec![]);
    let no_id = as_sse(json!({"content": [], "structuredContent": null}));
    for (name, step) in [
        ("500", status(500)),
        ("502", status(502)),
        ("503", status(503)),
        ("504", status(504)),
        ("408", status(408)),
        ("409", status(409)),
        ("cut", Step::Cut(half[..half.len() / 2].to_string())),
        (
            "empty",
            Step::Http(200, String::new(), "text/event-stream", vec![]),
        ),
        ("html", html),
        (
            "rpc error",
            Step::Http(200, rpc_err.to_string(), "application/json", vec![]),
        ),
        ("no task id", no_id),
        ("unknown", tool_error(json!({"error_code": "UNKNOWN"}))),
    ] {
        let (up, h) = setup("").await;
        up.then(step);
        let r = call(&h, "generate_audio", clip()).await;
        assert_eq!(state_of(&r), ("unknown", "unknown_outcome"), "{name}");
        assert_eq!(r["isError"], true);
        // Asking about it does not send it again either.
        let again = call(&h, "get_audio_result", json!({"task_id": task_id(&r)})).await;
        assert_eq!(state_of(&again), ("unknown", "unknown_outcome"), "{name}");
        assert_eq!(
            (up.renders(), up.accounts()),
            (1, vec!["a".to_string()]),
            "{name}"
        );
        assert!(usage(&h).is_empty(), "{name}");
    }
}

#[tokio::test]
async fn c_a_timeout_or_reset_is_never_sent_again() {
    let (up, h) = setup("render_timeout_secs = 1").await;
    let late = as_sse(completed("x"));
    up.then(Step::Wait(Duration::from_secs(5), Box::new(late)));
    let r = call(&h, "generate_audio", clip()).await;
    assert_eq!(state_of(&r), ("unknown", "unknown_outcome"));
    assert_eq!(up.renders(), 1);

    // Reads the request, then hangs up without a word.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = s.read(&mut [0u8; 65536]).await;
        }
    });
    let h = harness(&base, "", HarnessOpts::default());
    let r = call(&h, "generate_audio", clip()).await;
    assert_eq!(state_of(&r), ("unknown", "unknown_outcome"));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn c_no_connection_tries_every_account() {
    let gone = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", gone.local_addr().unwrap());
    drop(gone);
    let h = harness(&base, "", HarnessOpts::default());
    let r = call(&h, "generate_audio", clip()).await;
    assert_eq!(state_of(&r), ("failed", "unavailable"));
    let targets: Vec<_> = h.db.recent_errors(10).unwrap();
    let targets: Vec<_> = targets.into_iter().filter_map(|e| e.target).collect();
    assert_eq!(targets, ["acct:b", "acct:a"], "newest first");
}

#[tokio::test]
async fn c_tool_errors_and_bad_requests_never_fail_over() {
    let invalid = json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602, "message": UP_TEXT}});
    for (step, tool, want) in [
        (
            tool_error(json!({"error_code": "INVALID_ARGUMENT"})),
            "generate_audio",
            "invalid_argument",
        ),
        (
            tool_error(json!({"error_code": "UNKNOWN", "error": {"code": "moderation_blocked"}})),
            "generate_audio",
            "blocked",
        ),
        (
            tool_error(json!({"error_code": "resource_exhausted"})),
            "generate_audio",
            "limited",
        ),
        (
            tool_error(json!({"error_code": "UNKNOWN", "error": {"code": "voice_required"}})),
            "extend_audio",
            "voice_unavailable",
        ),
        (
            tool_error(json!({"error_code": "NOT_FOUND"})),
            "extend_audio",
            "voice_unavailable",
        ),
        (status(400), "generate_audio", "unavailable"),
        (status(404), "generate_audio", "unavailable"),
        (
            Step::Http(200, invalid.to_string(), "application/json", vec![]),
            "generate_audio",
            "unavailable",
        ),
    ] {
        let (up, h) = setup("").await;
        up.then(step);
        let a = if tool == "extend_audio" {
            speech()
        } else {
            clip()
        };
        let r = call(&h, tool, a).await;
        assert_eq!(state_of(&r), ("failed", want));
        assert_eq!(up.accounts(), ["a"], "{want}");
    }
}

// ------------------------------------------------- D: pending and background

#[tokio::test]
async fn d_a_slow_render_answers_pending_and_is_picked_up() {
    let (up, h) = setup("reply_wait_secs = 1").await;
    let done = as_sse(completed("https://files.oaiusercontent.com/x"));
    up.then(Step::Wait(Duration::from_millis(1600), Box::new(done)));
    let began = std::time::Instant::now();
    let r = call(&h, "generate_audio", clip()).await;
    assert!(began.elapsed() < Duration::from_millis(1500));
    assert_eq!(
        (state_of(&r), &r["isError"]),
        (("pending", ""), &json!(false))
    );
    assert!(r["structuredContent"].get("file").is_none());
    let r = call(&h, "get_audio_result", json!({"task_id": task_id(&r)})).await;
    assert_eq!(state_of(&r).0, "completed");
    assert_eq!((up.renders(), usage(&h).len()), (1, 1));
}

#[tokio::test]
async fn d_a_render_outlives_its_client() {
    let (up, h) = setup("").await;
    let done = as_sse(completed("https://files.oaiusercontent.com/x"));
    up.then(Step::Wait(Duration::from_millis(400), Box::new(done)));
    let gone = tokio::time::timeout(
        Duration::from_millis(150),
        call(&h, "generate_audio", clip()),
    );
    assert!(gone.await.is_err(), "the client hung up");
    for _ in 0..50 {
        if !usage(&h).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!((up.renders(), usage(&h).len()), (1, 1));
}

#[tokio::test]
async fn d_an_upstream_pending_render_is_polled_on_its_account() {
    let (up, h) = setup("").await;
    // `a` refuses, `b` takes it; one failed poll does not end it.
    up.then(status(429)).then(pending()).then(status(500));
    let r = call(&h, "generate_audio", clip()).await;
    assert_eq!(state_of(&r).0, "completed");
    assert_eq!(up.accounts(), ["a", "b", "b", "b"]);
    assert_eq!((up.renders(), up.count("sound.get_audio_result")), (2, 2));
    assert_eq!(
        up.calls.last_body()["params"]["arguments"],
        json!({"task_id": UP_ID})
    );
    assert_eq!(usage(&h).len(), 1);
}

#[tokio::test]
async fn d_a_render_given_up_on_can_still_be_asked_about() {
    let (up, h) = setup("render_timeout_secs = 1").await;
    up.then(pending());
    let r = call(&h, "generate_audio", clip()).await;
    assert_eq!(state_of(&r), ("unknown", "unknown_outcome"));
    assert_eq!(up.calls.count(), 1);
    let id = json!({"task_id": task_id(&r)});
    up.then(pending());
    let r = call(&h, "get_audio_result", id.clone()).await;
    assert_eq!(state_of(&r).0, "pending");
    let r = call(&h, "get_audio_result", id.clone()).await;
    assert_eq!(state_of(&r).0, "completed");
    let r = call(&h, "get_audio_result", id).await;
    assert_eq!(state_of(&r).0, "completed");
    assert_eq!((up.renders(), usage(&h).len()), (1, 1));
}

// ---------------------------------------------------- E: failures stay here

#[tokio::test]
async fn e_failures_leave_the_account_alone() {
    for (name, step, kind) in [
        ("401", status(401), "sound_auth"),
        ("403", status(403), "sound_auth"),
        (
            "429",
            Step::Http(
                429,
                UP_TEXT.into(),
                "text/plain",
                vec![("retry-after", "120")],
            ),
            "sound_limited",
        ),
        ("500", status(500), "sound_unclear"),
        ("400", status(400), "sound_rejected"),
        (
            "limit",
            tool_error(json!({"error_code": "resource_exhausted"})),
            "sound_limited",
        ),
    ] {
        let up = Up::default();
        let base = up.spawn().await;
        let h = Harness::new(&toml(&base, "", &codex("a")));
        seed(&h, "a");
        up.then(step);
        let r = call(&h, "generate_audio", clip()).await;
        assert_eq!(r["isError"], true, "{name}");

        let now = h.router.now();
        for (key, _) in h.router.locks().snapshot(now) {
            assert_eq!(key, "sound:acct:a", "{name}");
        }
        assert!(h.router.locks().get("acct:a", now).is_none());
        for m in ["codex-sound", "gpt-explicit"] {
            let key = account_model_key("a", m);
            assert!(h.router.locks().get(&key, now).is_none(), "{name}");
        }
        assert!(!h.router.quotas().get("a").unwrap().needs_signin, "{name}");
        assert!(h.router.health().excluded("a").is_none(), "{name}");
        assert_eq!(h.router.health().rank("a"), 0, "{name}");
        assert!(h.router.affinity().is_empty(), "{name}");
        let errors = h.db.recent_errors(10).unwrap();
        assert_eq!(errors.len(), 1, "{name}");
        assert_eq!(errors[0].kind, kind, "{name}");
        // The account's normal Codex work goes on.
        let req = json!({"model": "gpt-explicit", "input": "hi", "stream": true});
        let (s, _, b) = h.post("/v1/responses", req).await;
        assert_eq!(s, 200, "{name}: {}", String::from_utf8_lossy(&b));
    }
}

#[tokio::test]
async fn e_a_limited_account_rests_for_sound_alone() {
    let (up, h) = setup("").await;
    let wait = vec![("retry-after", "120")];
    let path = file_path(&call(&h, "generate_audio", clip()).await);
    up.then(Step::Http(429, String::new(), "text/plain", wait.clone()));
    call(&h, "generate_audio", clip()).await;
    // `a` still hands out the clip it made, which lifts no limit.
    assert_eq!(fetch(&h.app, &path).await.0, 200);
    call(&h, "generate_audio", clip()).await;
    let seen = ["a", "a", "b", "a", "b"];
    assert_eq!(up.accounts(), seen, "`a` is passed over");
    up.then(Step::Http(429, String::new(), "text/plain", wait));
    let r = call(&h, "generate_audio", clip()).await;
    assert_eq!(state_of(&r), ("failed", "limited"));
    let r = call(&h, "generate_audio", clip()).await;
    assert_eq!(state_of(&r), ("failed", "limited"));
    assert_eq!(up.calls.count(), 6, "none left to ask");
    let (_, _, b) = h.get("/v1/capabilities").await;
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["sound"]["available"], false);
}

#[tokio::test]
async fn e_an_account_without_a_token_is_passed_over_not_flagged() {
    let up = Up::default();
    let base = up.spawn().await;
    let h = Harness::new(&toml(&base, "", &(codex("a") + &codex("b"))));
    let quota = AccountQuota::new("a", SubscriptionProvider::Codex, h.router.now());
    h.router.quotas().upsert(quota);
    seed(&h, "b");
    let r = call(&h, "generate_audio", clip()).await;
    assert_eq!(state_of(&r).0, "completed");
    assert_eq!(up.accounts(), ["b"]);
    assert!(!h.router.quotas().get("a").unwrap().needs_signin);
}

// ------------------------------------------------------------- F: accounts

#[tokio::test]
async fn f_only_opted_in_codex_accounts_in_normal_order() {
    let up = Up::default();
    let base = up.spawn().await;
    let accounts = [
        "[[accounts]]\nid = \"plain\"\nprovider = \"codex\"\n".to_string(),
        "[[accounts]]\nid = \"claude\"\nprovider = \"claude_code\"\nhttp_oauth_enabled = true\n"
            .to_string(),
        codex("off") + "enabled = false\n",
        codex("a"),
        codex("b"),
    ];
    let h = Harness::new(&toml(&base, "", &accounts.concat()));
    for id in ["plain", "claude", "off", "a", "b"] {
        seed(&h, id);
    }
    h.router.priorities().set("b", RoutingPriority::UseFirst);
    up.then(status(429)).then(status(429));
    let r = call(&h, "generate_audio", clip()).await;
    assert_eq!(state_of(&r), ("failed", "limited"));
    assert_eq!(up.accounts(), ["b", "a"]);

    let h = Harness::new(&toml(&base, "", &accounts[..3].concat()));
    for id in ["plain", "claude", "off"] {
        seed(&h, id);
    }
    let r = call(&h, "generate_audio", clip()).await;
    assert_eq!(state_of(&r), ("failed", "unavailable"));
    assert_eq!(up.calls.count(), 2, "no other account was used");
}

// ------------------------------------------------------------- G: download

#[tokio::test]
async fn g_a_file_streams_through_a_fresh_link_without_credentials() {
    let (up, h) = setup("").await;
    let path = file_path(&call(&h, "generate_audio", clip()).await);
    for n in 1..=2 {
        let (s, hd, b) = fetch(&h.app, &path).await;
        assert_eq!((s, b.as_ref()), (StatusCode::OK, WAV));
        assert_eq!(hd["content-type"], "audio/wav");
        assert_eq!(hd["content-length"], WAV.len().to_string());
        assert_eq!(hd["cache-control"], "private, no-store");
        assert_eq!(hd["x-content-type-options"], "nosniff");
        let name = hd["content-disposition"].to_str().unwrap();
        assert!(name.starts_with("attachment; filename=\"sound-"), "{name}");
        assert_eq!(up.count("sound.get_audio_result"), n, "a fresh link each");
    }
    let hd = up.downloads.last_headers();
    for k in [
        "authorization",
        "chatgpt-account-id",
        "cookie",
        "originator",
    ] {
        assert!(hd.get(k).is_none(), "{k} sent to the download host");
    }
    assert_eq!(up.renders(), 1);
}

#[tokio::test]
async fn g_links_to_other_hosts_are_never_followed() {
    let (up, h) = setup("").await;
    let path = file_path(&call(&h, "generate_audio", clip()).await);
    for bad in [
        "http://files.oaiusercontent.com/files/1/raw",
        "https://eviloaiusercontent.com/files/1/raw",
        "https://oaiusercontent.com/files/1/raw",
        "https://files.oaiusercontent.com.evil.example/files/1/raw",
        "https://files.oaiusercontent.com@evil.example/files/1/raw",
        "https://127.0.0.1/files/1/raw",
    ] {
        *up.link.lock().unwrap() = Some(bad.into());
        let (s, _, b) = fetch(&h.app, &path).await;
        assert_eq!(s, 502, "{bad}");
        assert!(!String::from_utf8_lossy(&b).contains("oaiusercontent"));
    }
    assert_eq!(up.downloads.count(), 0);
}

#[tokio::test]
async fn g_redirects_errors_and_oversized_files_are_refused() {
    let (up, h) = setup("").await;
    let path = file_path(&call(&h, "generate_audio", clip()).await);
    let huge = (128u64 * 1024 * 1024 + 1).to_string();
    for (status, headers, body) in [
        (
            302,
            vec![("location", "/files/elsewhere".to_string())],
            vec![],
        ),
        (403, vec![], UP_TEXT.as_bytes().to_vec()),
        (206, vec![], WAV.to_vec()),
        (200, vec![("content-length", huge)], vec![]),
        (200, vec![], vec![]),
    ] {
        *up.file.lock().unwrap() = Some((status, headers, body));
        let before = up.downloads.count();
        let (s, _, b) = fetch(&h.app, &path).await;
        assert_eq!(s, 502, "{status}");
        assert!(!String::from_utf8_lossy(&b).contains(UP_TEXT));
        assert_eq!(up.downloads.count(), before + 1, "{status}: one request");
    }
}

// -------------------------------------------------------------- H: secrecy

#[tokio::test]
async fn h_nothing_private_is_logged_or_stored() {
    let (log, _guard) = LogCapture::start();
    let (up, h) = setup("").await;
    let r = call(&h, "generate_audio", clip()).await;
    fetch(&h.app, &file_path(&r)).await;
    call(&h, "extend_audio", speech()).await;
    for step in [
        status(401),
        status(500),
        tool_error(json!({"error_code": "UNKNOWN"})),
        tool_error(json!({"error_code": "resource_exhausted"})),
    ] {
        up.then(step);
        call(&h, "extend_audio", speech()).await;
    }
    *up.link.lock().unwrap() = Some(format!("https://evil.example/{SIG}"));
    fetch(&h.app, &file_path(&r)).await;

    let errors = h.db.recent_errors(100).unwrap();
    assert!(!errors.is_empty());
    let stored = format!("{errors:?} {:?}", usage(&h));
    let log = log.text();
    assert!(log.contains("sound call failed"), "the capture works");
    for bad in [
        "prompt-sentinel",
        "transcript-sentinel",
        SIG,
        UP_TEXT,
        "audiogen_",
        "tok-a",
        "tok-b",
        "ref-a",
    ] {
        assert!(!log.contains(bad), "{bad} logged");
        assert!(!stored.contains(bad), "{bad} stored");
    }
}

// ------------------------------------------------------- I: restricted keys

#[tokio::test]
async fn i_a_restricted_key_needs_codex_sound_on_its_list() {
    let (up, h) = setup("").await;
    let yes = as_key(&h, "k", &["gpt-explicit", "codex-sound"]);
    let path = file_path(&call_on(&yes, "generate_audio", clip()).await);
    let before = up.calls.count();
    let no = as_key(&h, "k", &["gpt-explicit"]);
    for method in ["initialize", "tools/list", "tools/call"] {
        let params = json!({"name": "generate_audio", "arguments": clip()});
        assert_eq!(rpc_to(&no, method, params).await.0, 403, "{method}");
    }
    assert_eq!(fetch(&no, &path).await.0, 403);
    assert_eq!(up.calls.count(), before);
    for (app, listed) in [(&yes, true), (&no, false)] {
        let (_, _, b) = fetch(app, "/v1/capabilities").await;
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v.get("sound").is_some(), listed);
    }
}

// --------------------------------------------------------------- J: usage

#[tokio::test]
async fn j_one_usage_row_per_finished_render() {
    let (up, h) = setup("").await;
    let r = call(&h, "generate_audio", clip()).await;
    let row = |n| ("codex-sound".to_string(), "acct:a".to_string(), n, 0);
    assert_eq!(usage(&h), [row(1)]);
    // Looking, listing and downloading are free; so is a failure.
    call(&h, "get_audio_result", json!({"task_id": task_id(&r)})).await;
    call(&h, "list_voices", json!({})).await;
    fetch(&h.app, &file_path(&r)).await;
    up.then(tool_error(json!({"error_code": "INVALID_ARGUMENT"})));
    call(&h, "generate_audio", clip()).await;
    assert_eq!(usage(&h), [row(1)]);
    call(&h, "extend_audio", speech()).await;
    assert_eq!(usage(&h), [row(2)]);
}

// ------------------------------------------------------ K: bounded, in memory

#[tokio::test]
async fn k_evicted_expired_and_restarted_renders_are_not_found() {
    let up = Up::default();
    let base = up.spawn().await;
    let clock = ManualClock::new(chrono::Utc::now());
    let opts = || HarnessOpts {
        clock: Some(Arc::new(clock.clone())),
        ..Default::default()
    };
    let limits = "max_tasks = 2\ntask_ttl_secs = 100";
    let h = harness(&base, limits, opts());
    let mut made = Vec::new();
    for _ in 0..3 {
        made.push(call(&h, "generate_audio", clip()).await);
        clock.advance(chrono::Duration::seconds(10));
    }
    let state = async |h: &Harness, r: &Value| {
        let seen = call(h, "get_audio_result", json!({"task_id": task_id(r)})).await;
        let file = fetch(&h.app, &file_path(r)).await.0;
        assert_eq!(file == 200, state_of(&seen).0 == "completed");
        state_of(&seen).1 != "not_found"
    };
    assert!(!state(&h, &made[0]).await, "evicted");
    assert!(state(&h, &made[1]).await && state(&h, &made[2]).await);
    clock.advance(chrono::Duration::seconds(85));
    assert!(!state(&h, &made[1]).await, "expired");
    assert!(state(&h, &made[2]).await);
    // A restarted router knows none of them.
    assert!(!state(&harness(&base, limits, opts()), &made[2]).await);
}

#[tokio::test]
async fn k_renders_at_once_are_capped() {
    let (up, h) = setup("max_concurrent_renders = 1\nreply_wait_secs = 1").await;
    let done = as_sse(completed("https://files.oaiusercontent.com/x"));
    up.then(Step::Wait(Duration::from_millis(1500), Box::new(done)));
    let first = call(&h, "generate_audio", clip()).await;
    assert_eq!(state_of(&first).0, "pending");
    let r = call(&h, "generate_audio", clip()).await;
    assert_eq!(state_of(&r), ("failed", "limited"));
    assert_eq!(up.calls.count(), 1);
    let r = call(&h, "get_audio_result", json!({"task_id": task_id(&first)})).await;
    assert_eq!(state_of(&r).0, "completed");
    let r = call(&h, "generate_audio", clip()).await;
    assert_eq!(state_of(&r).0, "completed", "the place is free again");
}
