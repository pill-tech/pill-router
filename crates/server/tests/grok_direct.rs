//! `/v1` requests on Grok accounts connected to xAI directly, through the full
//! server stack: a fake of the plan endpoint takes the requests, and a
//! stand-in for the Grok CLI keeps the sign-in.
//!
//! Every test ends in [`Direct::assert_safe`]: whatever it did, nothing but
//! the access token of the account asked ever left, and only to that endpoint.

mod common;

use axum::body::Body;
use axum::http::StatusCode;
use chrono::Utc;
use common::*;
use parking_lot::Mutex;
use pill_router_core::SubscriptionProvider;
use pill_router_core::config::HarnessBinary;
use pill_router_core::routing::{LockKind, QuotaLock, account_key, account_model_key};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const GROK: SubscriptionProvider = SubscriptionProvider::Grok;
/// In every refresh token here, and nowhere else.
const REFRESH: &str = "refresh-never-leaves";

fn access(id: &str) -> String {
    format!("{id}-access-0123456789abcdef")
}

#[derive(Debug, Clone)]
struct Seen {
    path: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|(k, _)| k == name);
        found.map(|(_, v)| v.as_str())
    }

    /// The account whose token it was sent with.
    fn by(&self) -> &str {
        let token = self.header("authorization").unwrap();
        let token = token.strip_prefix("Bearer ").unwrap();
        token.split_once("-access-").unwrap().0
    }

    fn input(&self, kind: &str) -> Vec<&Value> {
        let items = self.body["input"].as_array().unwrap();
        items.iter().filter(|i| i["type"] == kind).collect()
    }
}

type Answer = (u16, Vec<(&'static str, String)>, String);
type Answers = Arc<Mutex<Box<dyn Fn(&Seen) -> Answer + Send>>>;

struct Direct {
    h: Harness,
    seen: Arc<Mutex<Vec<Seen>>>,
    answers: Answers,
}

fn sse(events: &[Value]) -> Answer {
    let text = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    (
        200,
        vec![("content-type", "text/event-stream".into())],
        text,
    )
}

/// A finished reply that holds `items`.
fn reply(items: &[Value]) -> Value {
    json!({"id": "resp_1", "object": "response", "status": "completed", "model": "grok-9",
        "output": items, "usage": {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 40},
            "output_tokens": 7, "output_tokens_details": {"reasoning_tokens": 2}, "total_tokens": 107}})
}

fn streamed(items: &[Value]) -> Answer {
    let mut events = vec![json!({"type": "response.created",
        "response": {"id": "resp_1", "model": "grok-9", "status": "in_progress", "output": []}})];
    for (i, item) in items.iter().enumerate() {
        events.push(json!({"type": "response.output_item.added", "output_index": i, "item": item}));
        if item["type"] == "message" {
            events.push(
                json!({"type": "response.output_text.delta", "output_index": i,
                "content_index": 0, "item_id": "m", "delta": item["content"][0]["text"]}),
            );
        }
        if item["type"] == "function_call" {
            events.push(json!({"type": "response.function_call_arguments.delta",
                "output_index": i, "item_id": "f", "delta": item["arguments"]}));
        }
        events.push(json!({"type": "response.output_item.done", "output_index": i, "item": item}));
    }
    events.push(json!({"type": "response.completed", "response": reply(items)}));
    sse(&events)
}

fn says(text: &str) -> Value {
    json!({"type": "message", "id": "m", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}]})
}

fn calls_tool() -> Value {
    json!({"type": "function_call", "id": "f", "call_id": "call_1", "name": "get_weather",
        "arguments": "{\"city\":\"Oslo\"}", "status": "completed"})
}

fn refused(status: u16, body: Value) -> Answer {
    (
        status,
        vec![("content-type", "application/json".into())],
        body.to_string(),
    )
}

/// Signed-in accounts `g1`, then `g2`, behind `grok-9`, both connected
/// directly unless `on` is false.
async fn direct(on: bool) -> Direct {
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let answers: Answers = Arc::new(Mutex::new(Box::new(|_| streamed(&[says("pong")]))));
    let app = {
        let (seen, answers) = (seen.clone(), answers.clone());
        axum::Router::new().fallback(move |req: axum::extract::Request| {
            let (seen, answers) = (seen.clone(), answers.clone());
            async move {
                let (parts, body) = req.into_parts();
                let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                let header = |(k, v): (&axum::http::HeaderName, &axum::http::HeaderValue)| {
                    (k.to_string(), v.to_str().unwrap().to_string())
                };
                let one = Seen {
                    path: parts.uri.to_string(),
                    headers: parts.headers.iter().map(header).collect(),
                    body: serde_json::from_slice(&bytes).unwrap_or_default(),
                };
                seen.lock().push(one.clone());
                let (status, headers, text) = (*answers.lock())(&one);
                let mut r = axum::http::Response::builder().status(status);
                for (k, v) in headers {
                    r = r.header(k, v);
                }
                r.body(Body::from(text)).unwrap()
            }
        })
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let h = harness().await;
    let parsed = pill_router_core::RouterConfig::parse(&format!(
        r#"
        [[accounts]]
        id = "g1"
        provider = "grok"
        http_oauth_enabled = {on}
        [[accounts]]
        id = "g2"
        provider = "grok"
        http_oauth_enabled = {on}
        [[models]]
        model = "grok-9"
        aliases = ["house-grok"]
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "grok", accounts = ["g1", "g2"], harness_model = "grok-9" }}
        "#
    ))
    .unwrap();
    h.services
        .config
        .update(|c| {
            c.pollers.grok_base_url = base;
            let cli = HarnessBinary {
                path: mock_grok_bin(),
                args: GROK.default_harness_args(),
            };
            c.harness.binaries.insert(GROK, cli);
            c.accounts.extend(parsed.accounts.iter().cloned());
            c.models.extend(parsed.models.iter().cloned());
            Ok(())
        })
        .unwrap();
    let d = Direct { h, seen, answers };
    for id in ["g1", "g2"] {
        let db = &d.h.services.db;
        db.upsert_account(id, GROK, id, "active").unwrap();
        d.sign_in(id, &access(id), 3600);
        d.set(
            id,
            "mock-models",
            r#"[{"modelId": "grok-9", "_meta": {"reasoningEfforts":
                [{"value": "low"}, {"value": "medium"}, {"value": "high", "default": true}]}}]"#,
        );
    }
    d
}

impl Direct {
    fn home(&self, id: &str) -> PathBuf {
        let data = self.h.services.config.current().server.data_dir.clone();
        data.join("homes").join("grok").join(id)
    }

    fn set(&self, id: &str, file: &str, text: &str) {
        let path = self.home(id).join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn sign_in(&self, id: &str, key: &str, left: i64) {
        let ends = Utc::now() + chrono::Duration::seconds(left);
        let auth = json!({"https://auth.x.ai::mock": {"key": key, "auth_mode": "oidc",
            "user_id": id, "email": format!("{id}@example.invalid"),
            "refresh_token": format!("{id}-{REFRESH}"), "expires_at": ends.to_rfc3339()}});
        self.set(id, ".grok/auth.json", &auth.to_string());
    }

    fn answer(&self, f: impl Fn(&Seen) -> Answer + Send + 'static) {
        *self.answers.lock() = Box::new(f);
    }

    /// `g1` is answered with `a`, any other account with a reply.
    fn answer_g1(&self, a: Answer) {
        self.answer(move |s| match s.by() {
            "g1" => a.clone(),
            _ => streamed(&[says("pong")]),
        });
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().clone()
    }

    /// The accounts asked so far, in order.
    fn asked(&self) -> Vec<String> {
        self.seen().iter().map(|s| s.by().to_string()).collect()
    }

    async fn post(&self, path: &str, body: Value, headers: &[(&str, &str)]) -> Resp {
        send(&self.h.app, json_req("POST", path, body, headers)).await
    }

    async fn chat(&self) -> Resp {
        self.post("/v1/chat/completions", ask(json!({})), &[]).await
    }

    /// The requests the account's CLI was sent, by method.
    fn cli(&self, id: &str, method: &str) -> usize {
        let text = std::fs::read_to_string(self.home(id).join("mock-requests"));
        let text = text.unwrap_or_default();
        let whole = text.rsplit_once('\n').map_or("", |(whole, _)| whole);
        whole
            .lines()
            .filter(|l| serde_json::from_str::<Value>(l).unwrap()["method"] == method)
            .count()
    }

    fn lock(&self, key: &str) -> Option<QuotaLock> {
        let pool = &self.h.services.pool;
        pool.locks().get(key, pool.now())
    }

    fn needs_signin(&self, id: &str) -> bool {
        let q = self.h.services.pool.quotas().get(id);
        q.is_some_and(|q| q.needs_signin)
    }

    /// `g1` is paused for a moment, as by any passing failure.
    fn assert_paused(&self, what: &str) {
        let lock = self.lock(&account_key("g1")).expect(what);
        assert_eq!(lock.kind, LockKind::Transient, "{what}: {lock:?}");
        assert!(lock.until - lock.rejected_at <= chrono::Duration::seconds(60));
        assert!(!self.needs_signin("g1"), "{what}");
        assert_eq!(self.lock(&account_model_key("g1", "grok-9")), None);
    }

    fn assert_untouched(&self, what: &str) {
        for key in [account_key("g1"), account_model_key("g1", "grok-9")] {
            assert_eq!(self.lock(&key), None, "{what}");
        }
        assert!(!self.needs_signin("g1"), "{what}");
    }

    /// No prompt went through a CLI instead, what was sent is what may be,
    /// and no token is anywhere a person or a client can read.
    fn assert_safe(&self) {
        for id in ["g1", "g2"] {
            assert_eq!(self.cli(id, "session/prompt"), 0, "{id}");
        }
        for s in self.seen() {
            assert_eq!(s.path, "/v1/responses");
            let all = format!("{s:?}");
            for never in [REFRESH, "auth_mode", "example.invalid", "oidc"] {
                assert!(!all.contains(never), "{never}: {all}");
            }
            let mut names: Vec<&str> = s.headers.iter().map(|(k, _)| k.as_str()).collect();
            names.retain(|n| *n != "x-grok-conv-id");
            names.sort();
            assert_eq!(
                names,
                [
                    "accept",
                    "authorization",
                    "content-length",
                    "content-type",
                    "host",
                    "x-authenticateresponse",
                    "x-grok-client-version",
                    "x-grok-model-override",
                    "x-xai-token-auth",
                ]
            );
            assert_eq!(s.body["stream"], true);
            assert_eq!(s.body["store"], false);
            assert_eq!(s.body["include"], json!(["reasoning.encrypted_content"]));
        }
        let rows = format!("{:?}", self.h.services.db.recent_errors(1000).unwrap());
        for id in ["g1", "g2"] {
            assert!(!rows.contains(&access(id)), "{rows}");
        }
        assert!(!rows.contains(REFRESH), "{rows}");
    }
}

/// A chat request with the fields of `more`.
fn ask(more: Value) -> Value {
    let mut v = json!({"model": "grok-9", "messages": [{"role": "user", "content": "ping"}]});
    for (k, x) in more.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}

fn weather() -> Value {
    json!({"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]})
}

// ---------------------------------------------------------------- requests

#[tokio::test]
async fn a_request_names_what_the_endpoint_needs_and_nothing_of_the_client() {
    let d = direct(true).await;
    let body = ask(
        json!({"model": "house-grok", "max_tokens": 321, "reasoning_effort": "high",
        "service_tier": "priority", "user": "mine-user",
        "metadata": {"k": "mine-meta"},
        "messages": [{"role": "system", "content": "Be brief."},
            {"role": "user", "content": "ping"}]}),
    );
    let headers = [
        ("x-session-id", "mine-session"),
        ("user-agent", "mine-agent/1.0"),
        ("x-custom", "mine-header"),
    ];
    let r = d.post("/v1/chat/completions", body, &headers).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["choices"][0]["message"]["content"], "pong");
    let seen = d.seen();
    assert_eq!(seen.len(), 1);
    let s = &seen[0];
    for (name, want) in [
        ("authorization", format!("Bearer {}", access("g1"))),
        ("x-xai-token-auth", "xai-grok-cli".into()),
        ("x-authenticateresponse", "authenticate-response".into()),
        ("x-grok-model-override", "grok-9".into()),
        ("x-grok-client-version", "1.0.122".into()),
    ] {
        assert_eq!(s.header(name), Some(want.as_str()), "{name}");
    }
    let conv = s.header("x-grok-conv-id").unwrap().to_string();
    assert_eq!(conv.len(), 36);
    assert!(!format!("{s:?}").contains("mine-"), "{s:?}");
    assert_eq!(s.body["model"], "grok-9");
    assert_eq!(s.body["max_output_tokens"], 321);
    assert_eq!(s.body["reasoning"]["effort"], "high");
    assert!(s.body.get("instructions").is_none() && s.body.get("service_tier").is_none());
    let input = s.body["input"].as_array().unwrap();
    assert_eq!(
        input[0],
        json!({"type": "message", "role": "system", "content": "Be brief."})
    );
    assert_eq!(input[1]["role"], "user");
    assert!(!s.body.to_string().contains("<system>"));

    // The same conversation has the same id, on another account another one;
    // without a session there is none.
    d.post("/v1/chat/completions", ask(json!({})), &headers[..1])
        .await;
    assert_eq!(d.seen()[1].header("x-grok-conv-id"), Some(conv.as_str()));
    d.answer_g1(refused(500, json!({"error": "broken"})));
    d.post("/v1/chat/completions", ask(json!({})), &headers[..1])
        .await;
    let last = d.seen().pop().unwrap();
    assert_eq!(last.by(), "g2");
    assert_ne!(last.header("x-grok-conv-id"), Some(conv.as_str()));
    let usage = d.h.services.db.recent_errors(10).unwrap();
    assert!(usage.iter().all(|e| e.kind == "transient"), "{usage:?}");
    d.assert_safe();
}

/// A tool call and its result, from a client on each API, streamed and not.
#[tokio::test]
async fn tools_work_on_every_client_api() {
    for stream in [false, true] {
        let d = direct(true).await;
        let chat_tool = json!([{"type": "function", "function": {"name": "get_weather",
            "description": "Weather", "parameters": weather()}}]);
        let chat_result = json!([{"role": "user", "content": "weather?"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function",
                "function": {"name": "get_weather", "arguments": "{\"city\":\"Oslo\"}"}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "rain"}]);
        let item_result = json!([{"type": "message", "role": "user", "content": "weather?"},
            {"type": "function_call", "call_id": "call_1", "name": "get_weather",
                "arguments": "{\"city\":\"Oslo\"}"},
            {"type": "function_call_output", "call_id": "call_1", "output": "rain"}]);
        let block_result = json!([{"role": "user", "content": "weather?"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "call_1",
                "name": "get_weather", "input": {"city": "Oslo"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_1",
                "content": "rain"}]}]);
        for (path, first, second) in [
            (
                "/v1/chat/completions",
                json!({"model": "grok-9", "tools": chat_tool,
                    "messages": [{"role": "user", "content": "weather?"}]}),
                json!({"model": "grok-9", "tools": chat_tool, "messages": chat_result}),
            ),
            (
                "/v1/responses",
                json!({"model": "grok-9", "input": "weather?", "tools": [{"type": "function",
                    "name": "get_weather", "parameters": weather(), "strict": true}]}),
                json!({"model": "grok-9", "input": item_result, "tools": [{"type": "function",
                    "name": "get_weather", "parameters": weather()}]}),
            ),
            (
                "/v1/messages",
                json!({"model": "grok-9", "max_tokens": 99, "messages": [
                    {"role": "user", "content": "weather?"}],
                    "tools": [{"name": "get_weather", "input_schema": weather()}]}),
                json!({"model": "grok-9", "max_tokens": 99, "messages": block_result,
                    "tools": [{"name": "get_weather", "input_schema": weather()}]}),
            ),
        ] {
            let what = format!("{path} {stream}");
            let with = |mut b: Value| {
                b["stream"] = json!(stream);
                b
            };
            d.answer(|_| streamed(&[calls_tool()]));
            let r = d.post(path, with(first), &[]).await;
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
            for part in ["get_weather", "call_1", "Oslo"] {
                assert!(r.text.contains(part), "{what}: {}", r.text);
            }
            let s = d.seen().pop().unwrap();
            let tool = &s.body["tools"][0];
            assert_eq!(tool["type"], "function", "{what}");
            assert_eq!(tool["name"], "get_weather", "{what}");
            assert_eq!(tool["parameters"], weather(), "{what}");
            let nulls = tool.as_object().unwrap().values().any(Value::is_null);
            assert!(!nulls, "{what}: {tool}");

            d.answer(|_| streamed(&[says("Take an umbrella.")]));
            let r = d.post(path, with(second), &[]).await;
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
            assert!(r.text.contains("umbrella"), "{what}: {}", r.text);
            let s = d.seen().pop().unwrap();
            let call = s.input("function_call");
            assert_eq!(call[0]["call_id"], "call_1", "{what}");
            assert_eq!(call[0]["name"], "get_weather", "{what}");
            let out = s.input("function_call_output");
            assert_eq!(out[0]["call_id"], "call_1", "{what}");
            assert!(out[0]["output"].to_string().contains("rain"), "{what}");
        }
        d.assert_safe();
    }
}

#[tokio::test]
async fn a_plain_json_reply_is_read_too_and_cached_input_is_counted_apart() {
    for json_reply in [false, true] {
        let d = direct(true).await;
        if json_reply {
            d.answer(|_| refused(200, reply(&[says("pong")])));
        }
        for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
            for stream in [false, true] {
                let mut body = ask(json!({"stream": stream, "max_tokens": 9}));
                if path == "/v1/responses" {
                    body = json!({"model": "grok-9", "input": "ping", "stream": stream});
                }
                let r = d.post(path, body, &[]).await;
                assert_eq!(r.status, StatusCode::OK, "{path}: {}", r.text);
                assert!(r.text.contains("pong"), "{path}: {}", r.text);
                assert_eq!(r.text.contains("data: "), stream, "{path}: {}", r.text);
            }
        }
        let r = d
            .post(
                "/v1/messages",
                json!({"model": "grok-9", "max_tokens": 9,
                    "messages": [{"role": "user", "content": "ping"}]}),
                &[],
            )
            .await;
        let usage = &r.body["usage"];
        assert_eq!(usage["input_tokens"], 60, "{usage}");
        assert_eq!(usage["cache_read_input_tokens"], 40, "{usage}");
        // No window is read off a reply: those come from the CLI's poll.
        let q = d.h.services.pool.quotas().get("g1");
        assert!(q.is_none_or(|q| q.buckets.is_empty()));
        d.assert_safe();
    }
}

#[tokio::test]
async fn an_effort_the_model_does_not_list_takes_the_nearest_one() {
    let d = direct(true).await;
    let polled = d.h.services.poller.account_health_check("g1").await;
    assert!(polled.unwrap().error.is_none());
    for (sent, want) in [("xhigh", "high"), ("minimal", "low"), ("medium", "medium")] {
        let r = d
            .post(
                "/v1/chat/completions",
                ask(json!({"reasoning_effort": sent})),
                &[],
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        let s = d.seen().pop().unwrap();
        assert_eq!(s.body["reasoning"]["effort"], want, "{sent}");
    }
    d.assert_safe();
}

/// Encrypted reasoning goes back to the account that issued it, and to no
/// other. Plain reasoning goes nowhere.
#[tokio::test]
async fn only_an_accounts_own_reasoning_is_sent_back_to_it() {
    let d = direct(true).await;
    let thought = json!({"type": "reasoning", "id": "rs_1", "summary": [],
        "encrypted_content": "sealed-by-g1"});
    let t = thought.clone();
    d.answer(move |_| streamed(&[t.clone(), says("pong")]));
    let r = d
        .post(
            "/v1/responses",
            json!({"model": "grok-9", "input": "ping"}),
            &[],
        )
        .await;
    assert!(r.text.contains("sealed-by-g1"), "{}", r.text);

    let sealed = |by: &str| json!({"type": "reasoning", "summary": [], "encrypted_content": by});
    let history = json!({"model": "grok-9", "input": [
        {"type": "message", "role": "user", "content": "ping"},
        sealed("gAAAAA-sealed-by-openai"), sealed("sealed-by-nobody-known"),
        {"type": "reasoning", "summary": [], "content": [{"type": "reasoning_text", "text": "plainly"}]},
        sealed("sealed-by-g1"),
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "pong"}]},
        {"type": "message", "role": "user", "content": "again"}]});
    let r = d.post("/v1/responses", history.clone(), &[]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let s = d.seen().pop().unwrap();
    let kept = s.input("reasoning");
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0]["encrypted_content"], "sealed-by-g1");
    assert!(!s.body.to_string().contains("plainly"));

    d.answer_g1(refused(500, json!({"error": "broken"})));
    let r = d.post("/v1/responses", history, &[]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let s = d.seen().pop().unwrap();
    assert_eq!(s.by(), "g2");
    assert!(s.input("reasoning").is_empty());
    d.assert_safe();
}

// ------------------------------------------------ what stays off this path

#[tokio::test]
async fn with_the_switch_off_nothing_is_sent_and_tools_still_get_their_400() {
    let d = direct(false).await;
    let tools = json!([{"type": "function", "function": {"name": "f", "parameters": weather()}}]);
    let r = d
        .post("/v1/chat/completions", ask(json!({"tools": tools})), &[])
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert!(r.text.contains("client-side `tools`"), "{}", r.text);
    // Nor with a token about to end, and the CLI answers as before.
    d.sign_in("g1", &access("g1"), 60);
    let r = d.chat().await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(d.cli("g1", "session/prompt"), 1);
    assert_eq!(d.cli("g1", "_x.ai/auth/getBearerToken"), 0);
    for (path, body) in [
        (
            "/v1/responses/compact",
            json!({"model": "grok-9", "input": "x"}),
        ),
        ("/v1/alpha/search", json!({"model": "grok-9", "query": "x"})),
        (
            "/v1/images/generations",
            json!({"model": "grok-9", "prompt": "x"}),
        ),
    ] {
        let _ = d.post(path, body, &[]).await;
    }
    assert!(d.seen().is_empty(), "{:?}", d.seen());
}

/// None of these is ever sent, and none of them even reads the sign-in: it is
/// unreadable here, which would leave a pause.
#[tokio::test]
async fn compaction_search_hosted_tools_and_media_are_declined_before_the_sign_in() {
    let d = direct(true).await;
    for id in ["g1", "g2"] {
        d.set(id, ".grok/auth.json", "{\"half");
    }
    let image = "data:image/png;base64,iVBORw0KGgo=";
    let hosted = |t: Value| json!({"model": "grok-9", "input": "x", "tools": [t]});
    for (path, body) in [
        (
            "/v1/responses/compact",
            json!({"model": "grok-9", "input": [{"type": "message", "role": "user", "content": "x"}]}),
        ),
        ("/v1/alpha/search", json!({"model": "grok-9", "query": "x"})),
        ("/v1/responses", hosted(json!({"type": "web_search"}))),
        (
            "/v1/responses",
            hosted(json!({"type": "custom", "name": "patch"})),
        ),
        (
            "/v1/responses",
            json!({"model": "grok-9", "input": "x", "previous_response_id": "resp_0"}),
        ),
        (
            "/v1/responses",
            json!({"model": "grok-9", "input": [{"type": "message", "role": "user",
                "content": [{"type": "input_image", "image_url": image}]}]}),
        ),
        (
            "/v1/chat/completions",
            ask(json!({"messages": [{"role": "user", "content": [
                {"type": "text", "text": "x"},
                {"type": "image_url", "image_url": {"url": image}}]}]})),
        ),
        (
            "/v1/messages",
            json!({"model": "grok-9", "max_tokens": 9, "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                    "data": "iVBORw0KGgo="}}]}]}),
        ),
    ] {
        let r = d.post(path, body.clone(), &[]).await;
        assert!(!r.status.is_success(), "{path} {body}: {}", r.text);
        d.assert_untouched(&format!("{path} {body}"));
    }
    assert!(d.seen().is_empty(), "{:?}", d.seen());
    d.assert_safe();
}

#[tokio::test]
async fn a_redirect_takes_the_token_nowhere() {
    let d = direct(true).await;
    let elsewhere = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let to = format!("http://{}/v1/responses", elsewhere.local_addr().unwrap());
    d.answer_g1((307, vec![("location", to)], String::new()));
    let r = d.chat().await;
    assert!(!r.text.contains(&access("g1")), "{}", r.text);
    let none = tokio::time::timeout(Duration::from_millis(200), elsewhere.accept()).await;
    assert!(none.is_err(), "the redirect was followed");
    d.assert_safe();
}

// -------------------------------------------------------------- the sign-in

#[tokio::test]
async fn a_token_about_to_end_is_renewed_before_it_is_sent() {
    for left in [60, -60] {
        let d = direct(true).await;
        d.sign_in("g1", &access("g1"), left);
        d.set("g1", "mock-bearer", "g1-access-renewed");
        let r = d.chat().await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        let sent = d.seen();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].header("authorization"),
            Some("Bearer g1-access-renewed")
        );
        d.assert_safe();
    }
}

#[tokio::test]
async fn an_ended_token_is_never_sent() {
    // The CLI cannot renew now: a short pause, and nobody has to sign in.
    let d = direct(true).await;
    d.sign_in("g1", &access("g1"), -60);
    d.set("g1", "mock-bearer", "down");
    let r = d.chat().await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(d.asked(), ["g2"]);
    d.assert_paused("down");
    d.assert_safe();

    // It is signed out: that it needs a sign-in is true then.
    let d = direct(true).await;
    d.sign_in("g1", &access("g1"), -60);
    d.set("g1", "mock-bearer", "refused");
    let r = d.chat().await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(d.asked(), ["g2"]);
    assert!(d.needs_signin("g1") && !d.needs_signin("g2"));
    wait_for("the stored status", || {
        let row = d.h.services.db.get_account("g1").unwrap().unwrap();
        row.status == "needs_signin"
    })
    .await;
    // Nobody asks it again until then.
    d.chat().await;
    assert_eq!(d.asked(), ["g2", "g2"]);
    d.assert_safe();
}

#[tokio::test]
async fn a_refused_token_is_sent_again_only_if_the_cli_has_another() {
    let d = direct(true).await;
    d.set("g1", "mock-bearer", "g1-access-second");
    d.answer(|s| match s.header("authorization") {
        Some("Bearer g1-access-second") => streamed(&[says("pong")]),
        _ => refused(
            401,
            json!({"code": "unauthenticated", "error": "bad token"}),
        ),
    });
    let r = d.chat().await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(d.asked(), ["g1", "g1"]);
    d.assert_untouched("another token");
    d.assert_safe();
}

#[tokio::test]
async fn a_refused_token_with_no_other_pauses_the_account_and_has_it_checked_once() {
    let d = direct(true).await;
    let said = format!("Bearer {} was refused", access("g1"));
    d.answer_g1(refused(
        401,
        json!({"code": "unauthenticated", "error": said}),
    ));
    let r = d.chat().await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(d.asked(), ["g1", "g2"]);
    d.assert_paused("401");
    let checks = || d.cli("g1", "_x.ai/billing");
    wait_for("the check", || checks() == 1).await;
    assert_eq!(d.cli("g1", "_x.ai/auth/getBearerToken"), 1);
    // The next refusals start no other.
    for _ in 0..2 {
        let router = &d.h.services.pool;
        router.locks().clear(&account_key("g1"));
        d.chat().await;
    }
    assert_eq!(d.asked().iter().filter(|a| *a == "g1").count(), 3);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(checks(), 1);
    assert!(!d.needs_signin("g1"));
    d.assert_safe();
}

async fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(std::time::Instant::now() < deadline, "never saw {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ------------------------------------------------------------ what xAI says

/// Both shapes of an error body.
fn shapes(code: &str, words: &str) -> [Value; 2] {
    [
        json!({"code": code, "error": words}),
        json!({"error": {"code": code, "message": words, "type": "error"}}),
    ]
}

#[tokio::test]
async fn a_refused_prompt_is_the_requests_own_error() {
    const SORRY: &str = "I'm sorry, I can't help with that request.";
    for body in shapes("permission-denied", SORRY) {
        let d = direct(true).await;
        d.answer_g1(refused(403, body));
        let r = d.chat().await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
        assert_eq!(r.headers["x-should-retry"], "false");
        assert!(r.text.contains(SORRY), "{}", r.text);
        assert_eq!(r.body["error"]["type"], "invalid_request_error");
        assert_eq!(d.asked(), ["g1"]);
        d.assert_untouched("refused prompt");
        d.assert_safe();
    }
}

#[tokio::test]
async fn limits_pause_the_account_for_as_long_as_they_mean() {
    for (status, code, words, kind) in [
        (402, "payment-required", "Payment required", LockKind::Hard),
        (
            429,
            "subscription:free-usage-exhausted",
            "Come back later.",
            LockKind::Hard,
        ),
        (
            429,
            "usage_limit",
            "You have run out of included usage. Resets in 2 days.",
            LockKind::Hard,
        ),
        (
            403,
            "permission-denied",
            "You have reached your limit",
            LockKind::Hard,
        ),
        (429, "rate-limited", "Slow down", LockKind::Transient),
    ] {
        for body in shapes(code, words) {
            let d = direct(true).await;
            d.answer_g1(refused(status, body));
            let r = d.chat().await;
            let what = format!("{status} {words}");
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
            assert_eq!(d.asked(), ["g1", "g2"], "{what}");
            let lock = d.lock(&account_key("g1")).expect(&what);
            assert_eq!(lock.kind, kind, "{what}");
            if words.contains("2 days") {
                let left = lock.until - d.h.services.pool.now();
                assert!(left > chrono::Duration::hours(47), "{what}: {left}");
            }
            assert!(!d.needs_signin("g1"), "{what}");
            d.assert_safe();
        }
    }
}

#[tokio::test]
async fn a_model_outside_the_plan_is_kept_off_that_account_alone() {
    for (status, words) in [
        (403, "The model 'grok-9' requires a Grok subscription."),
        (
            404,
            "The model grok-9 does not exist or your team does not have access to it",
        ),
    ] {
        let d = direct(true).await;
        d.answer_g1(refused(status, json!({"code": "x", "error": words})));
        let r = d.chat().await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(d.asked(), ["g1", "g2"]);
        assert_eq!(d.lock(&account_key("g1")), None, "{words}");
        let pair = d.lock(&account_model_key("g1", "grok-9")).expect(words);
        assert_eq!(pair.kind, LockKind::Hard);
        d.assert_safe();
    }
}

/// The client's to fix: answered as it is, whatever model it names.
#[tokio::test]
async fn a_bad_request_is_answered_and_held_against_nobody() {
    for words in [
        "Argument not supported on this model: frequency_penalty",
        "Model grok-9 does not support parameter stop: unsupported",
    ] {
        let d = direct(true).await;
        d.answer_g1(refused(
            400,
            json!({"code": "invalid-argument", "error": words}),
        ));
        let r = d.chat().await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
        assert!(r.text.contains(words), "{}", r.text);
        assert_eq!(d.asked(), ["g1"]);
        d.assert_untouched(words);
        d.assert_safe();
    }
}

#[tokio::test]
async fn an_old_cli_version_and_any_other_403_pause_the_account() {
    for (status, words) in [
        (426, "Upgrade required"),
        (403, "Your account is suspended."),
        (
            403,
            "Your account is on hold. I can't help with that request.",
        ),
        (403, "unauthorized region"),
    ] {
        let d = direct(true).await;
        d.answer_g1(refused(
            status,
            json!({"code": "permission-denied", "error": words}),
        ));
        let r = d.chat().await;
        assert_eq!(r.status, StatusCode::OK, "{words}: {}", r.text);
        assert_eq!(d.asked(), ["g1", "g2"], "{words}");
        d.assert_paused(words);
        let row = d.h.services.db.get_account("g1").unwrap().unwrap();
        let told = row.last_error.unwrap_or_default();
        assert_eq!(
            told.contains("update the Grok CLI"),
            status == 426,
            "{told}"
        );
        d.assert_safe();
    }
}

/// An error inside a reply, before any output and after some.
#[tokio::test]
async fn an_error_inside_a_reply_never_asks_for_a_sign_in() {
    for late in [false, true] {
        let d = direct(true).await;
        let mut events = vec![json!({"type": "response.created",
            "response": {"id": "r", "model": "grok-9", "status": "in_progress", "output": []}})];
        if late {
            events.push(
                json!({"type": "response.output_text.delta", "output_index": 0,
                "content_index": 0, "item_id": "m", "delta": "partly"}),
            );
        }
        events.push(
            json!({"type": "response.failed", "response": {"id": "r", "status": "failed",
            "error": {"code": "permission-denied", "message": "unauthorized region"}}}),
        );
        d.answer_g1(sse(&events));
        let r = d
            .post("/v1/chat/completions", ask(json!({"stream": true})), &[])
            .await;
        let want: &[&str] = if late { &["g1"] } else { &["g1", "g2"] };
        assert_eq!(d.asked(), want, "{}", r.text);
        d.assert_paused("in a reply");
        d.assert_safe();
    }
}

// ------------------------------------------------------ what clients are told

#[tokio::test]
async fn capabilities_follow_the_switch_of_a_usable_account() {
    let of = |r: &Resp| {
        let all = r.body["models"].as_array().unwrap().clone();
        let m = all.into_iter().find(|m| m["id"] == "grok-9").unwrap();
        (
            m["http_tools_supported"].clone(),
            m["wires"].clone(),
            m["recommended_harnesses"].clone(),
            m["input"]["modalities"].clone(),
        )
    };
    let none = (json!(false), json!([]), json!([]));
    let d = direct(false).await;
    let (tools, wires, harnesses, input) = of(&send(&d.h.app, get("/v1/capabilities", &[])).await);
    assert_eq!((tools, wires, harnesses), none);
    assert_eq!(input, json!(["text", "image"]));

    let d = direct(true).await;
    let (tools, wires, harnesses, input) = of(&send(&d.h.app, get("/v1/capabilities", &[])).await);
    assert_eq!(tools, true);
    assert_eq!(wires, json!(["openai_responses", "openai_chat"]));
    assert_eq!(harnesses, json!(["opencode", "pi", "grok"]));
    assert_eq!(input, json!(["text"]));

    // Nobody left to serve it that way.
    for id in ["g1", "g2"] {
        let db = &d.h.services.db;
        db.set_account_status(id, "needs_signin", None).unwrap();
        let quotas = d.h.services.pool.quotas();
        quotas.set_flags(id, Some(true), None);
    }
    let (tools, wires, harnesses, _) = of(&send(&d.h.app, get("/v1/capabilities", &[])).await);
    assert_eq!((tools, wires, harnesses), none);
}

/// The switch itself, as the portal and an admin agent flip it.
#[tokio::test]
async fn the_switch_is_flipped_over_the_api_and_kept() {
    let d = direct(false).await;
    for on in [true, false] {
        let r = send(
            &d.h.app,
            json_req(
                "PATCH",
                "/api/accounts/g1",
                json!({"http_oauth_enabled": on}),
                &[("x-pill-router-csrf", "1")],
            ),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.body["http_oauth_enabled"], on);
        assert_eq!(r.body["http_oauth_supported"], true);
        let cfg = d.h.services.config.current();
        assert_eq!(cfg.account("g1").unwrap().http_oauth_enabled, on);
    }
}

/// An account removed while its token is renewed gets no request, and its
/// sign-in does not come back.
#[tokio::test]
async fn an_account_removed_during_its_renewal_is_gone() {
    let d = direct(true).await;
    d.sign_in("g1", &access("g1"), -60);
    d.set("g1", "mock-bearer", "g1-access-late");
    d.set("g1", "mock-bearer-ms", "500");
    let (app, body) = (d.h.app.clone(), ask(json!({})));
    let asked = tokio::spawn(async move {
        send(&app, json_req("POST", "/v1/chat/completions", body, &[])).await
    });
    wait_for("the question", || {
        d.cli("g1", "_x.ai/auth/getBearerToken") == 1
    })
    .await;
    let gone = json!({"account_id": "g1"});
    d.h.services.control.account_remove(gone).await.unwrap();
    let r = asked.await.unwrap();
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(d.asked(), ["g2"]);
    assert!(!d.home("g1").exists());
    let s = &d.h.services;
    let kept = s.db.account_credential_secret(&s.vault, "g1").unwrap();
    assert!(kept.is_none());
}
