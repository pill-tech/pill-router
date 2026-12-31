//! Muse Code on a model that only a Chat provider serves: its `namespace`
//! tools reach the provider as plain functions and its calls come back under
//! their own names, reasoning survives a tool loop, and the plain reasoning
//! such a session leaves in its history does not stop a switch to a Codex
//! account. The tests use the public API only, so they run unchanged against
//! the code before the change.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use pill_router_core::{OAuthCredential, SubscriptionProvider};
use serde_json::{Value, json};

const MODEL: &str = "glm-5.3";
const SEND: &str = "transforms = { send_reasoning_content = true }";

/// 65 characters once the dot is `__`.
const LONG: &str = "mcp__synthetic.look_up_the_synthetic_inventory_rec__d7b2ae152fbb";

// -------------------------------------------------------------- upstreams

/// One reply of a Chat provider.
#[derive(Clone, Default)]
struct Reply {
    reasoning: &'static str,
    text: &'static str,
    /// `(id, name, arguments)`.
    calls: Vec<(&'static str, &'static str, &'static str)>,
}

impl Reply {
    fn finish(&self) -> &'static str {
        if self.calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        }
    }

    fn json(&self) -> Value {
        let calls: Vec<Value> = self
            .calls
            .iter()
            .map(|(id, name, args)| {
                json!({"id": id, "type": "function", "function": {"name": name, "arguments": args}})
            })
            .collect();
        let mut message = json!({"role": "assistant", "content": self.text});
        if !self.reasoning.is_empty() {
            message["reasoning_content"] = json!(self.reasoning);
        }
        if !calls.is_empty() {
            message["tool_calls"] = json!(calls);
        }
        json!({"id": "c1", "object": "chat.completion", "model": "up",
            "choices": [{"index": 0, "message": message, "finish_reason": self.finish()}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}})
    }

    fn sse(&self) -> String {
        let delta =
            |d: Value| json!({"id": "c1", "model": "up", "choices": [{"index": 0, "delta": d}]});
        let mut frames = Vec::new();
        let (a, b) = self.reasoning.split_at(self.reasoning.len() / 2);
        for part in [a, b].into_iter().filter(|p| !p.is_empty()) {
            frames.push(delta(json!({"reasoning_content": part})));
        }
        if !self.text.is_empty() {
            frames.push(delta(json!({"content": self.text})));
        }
        for (i, (id, name, args)) in self.calls.iter().enumerate() {
            frames.push(delta(
                json!({"tool_calls": [{"index": i, "id": id, "type": "function",
                "function": {"name": name, "arguments": ""}}]}),
            ));
            frames.push(delta(
                json!({"tool_calls": [{"index": i, "function": {"arguments": args}}]}),
            ));
        }
        frames.push(json!({"id": "c1", "choices": [{"index": 0, "delta": {},
            "finish_reason": self.finish()}]}));
        frames.push(json!({"id": "c1", "choices": [],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}}));
        frames
            .iter()
            .map(|f| format!("data: {f}\n\n"))
            .chain(["data: [DONE]\n\n".to_string()])
            .collect()
    }
}

/// A Chat provider that gives `replies` in turn, then the last again.
async fn chat(replies: Vec<Reply>) -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().fallback(post({
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| {
            let (rec, replies) = (rec.clone(), replies.clone());
            async move {
                let reply = replies[rec.count().min(replies.len() - 1)].clone();
                rec.record(&h, &b);
                if rec.last_body()["stream"] == true {
                    sse(reply.sse())
                } else {
                    json_resp(200, reply.json())
                }
            }
        }
    }));
    (spawn(app).await, rec)
}

fn says(text: &'static str) -> Reply {
    Reply {
        text,
        ..Reply::default()
    }
}

/// An upstream answering any POST with `status` and `reply`.
async fn fixed(status: u16, reply: Value) -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().fallback(post({
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| {
            let (rec, reply) = (rec.clone(), reply.clone());
            async move {
                rec.record(&h, &b);
                json_resp(status, reply)
            }
        }
    }));
    (spawn(app).await, rec)
}

/// An upstream answering any POST with the event stream `reply`.
async fn streams(reply: String) -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().fallback(post({
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| {
            let (rec, reply) = (rec.clone(), reply.clone());
            async move {
                rec.record(&h, &b);
                sse(reply)
            }
        }
    }));
    (spawn(app).await, rec)
}

/// A route of [`MODEL`] on the providers `(id, dialect, base_url, extra
/// TOML)`, in order.
fn route(apis: &[(&str, &str, &str, &str)]) -> Harness {
    let mut toml = String::new();
    for (id, dialect, url, more) in apis {
        toml.push_str(&format!(
            "\n[[api_providers]]\nid = \"{id}\"\ndialect = \"{dialect}\"\nbase_url = \"{url}\"\n{more}\n"
        ));
    }
    let ids: Vec<String> = apis.iter().map(|(id, ..)| format!("\"{id}\"")).collect();
    toml.push_str(&format!(
        "\n[[models]]\nmodel = \"{MODEL}\"\n[[models.tiers]]\nstrategy = \"strict_priority\"\n\
         target = {{ kind = \"api_provider_pool\", providers = [{}] }}\n",
        ids.join(", ")
    ));
    Harness::new(&toml)
}

fn chat_route(url: &str, more: &str) -> Harness {
    route(&[("chat", "openai_chat", url, more)])
}

// --------------------------------------------------------------- requests

fn function(name: &str) -> Value {
    json!({"type": "function", "name": name, "description": format!("Does {name}."),
        "parameters": {"type": "object", "properties": {}}})
}

fn namespace(name: &str, tools: &[&str]) -> Value {
    let tools: Vec<Value> = tools.iter().map(|t| function(t)).collect();
    json!({"type": "namespace", "name": name, "description": "", "tools": tools})
}

/// Muse Code's tools for a bare `gpt-*` id: plain functions, no namespace.
fn flat_muse_tools() -> Vec<Value> {
    vec![function("bash"), function("mcp__synthetic__add_numbers")]
}

/// Muse Code's tools: its own, and those of one MCP server.
fn muse_tools() -> Vec<Value> {
    let (server, long) = LONG.split_once('.').unwrap();
    vec![
        namespace("muse", &["bash", "cron_list"]),
        namespace(server, &["add_numbers", long]),
    ]
}

fn request(input: Value, tools: Vec<Value>, stream: bool) -> Value {
    json!({"model": MODEL, "input": input, "instructions": "Be brief.",
        "max_output_tokens": 32000, "store": false, "stream": stream, "tools": tools,
        "reasoning": {"effort": "high", "summary": "auto"},
        "include": ["reasoning.encrypted_content"]})
}

fn user(text: &str) -> Value {
    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
}

/// Reasoning as Muse Code sends it back.
fn plain_reasoning(text: &str) -> Value {
    json!({"type": "reasoning", "id": "rs_1", "summary": [],
        "content": [{"type": "reasoning_text", "text": text}]})
}

fn call(id: &str, name: &str) -> Value {
    json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": id, "name": name,
        "arguments": "{}"})
}

fn output(id: &str) -> Value {
    json!({"type": "function_call_output", "call_id": id, "output": format!("ok {id}")})
}

/// Post `body` and give the finished output items, after checking that a
/// stream says the same everywhere.
async fn ask(h: &Harness, body: Value) -> Vec<Value> {
    let stream = body["stream"] == true;
    let (status, _, out) = h.post("/v1/responses", body).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    if !stream {
        let v: Value = serde_json::from_slice(&out).unwrap();
        return v["output"].as_array().unwrap().clone();
    }
    let frames: Vec<Value> = frames(&out).into_iter().map(|(_, v)| v).collect();
    let items = |ty: &str| -> Vec<Value> {
        let of = frames.iter().filter(|f| f["type"] == ty);
        of.map(|f| f["item"].clone()).collect()
    };
    let (added, done) = (
        items("response.output_item.added"),
        items("response.output_item.done"),
    );
    let last = frames.last().unwrap();
    assert_eq!(last["type"], "response.completed", "{last}");
    assert_eq!(last["response"]["output"], json!(done));
    assert_eq!(added.len(), done.len());
    for (a, d) in added.iter().zip(&done) {
        assert_eq!((&a["id"], &a["name"]), (&d["id"], &d["name"]));
    }
    done
}

async fn refused(h: &Harness, body: Value, what: &str) {
    let (status, _, out) = h.post("/v1/responses", body).await;
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(status, 400, "{v}");
    assert_eq!(v["error"]["code"], "unsupported_input_modality", "{v}");
    assert_eq!(
        v["error"]["message"],
        format!("model {MODEL} cannot take {what} on this route"),
        "{v}"
    );
}

const TOOLS: &str = "Responses-only tools";

/// The function names in a Chat body's `tools`.
fn sent_tools(up: &Value) -> Vec<String> {
    let tools = up["tools"].as_array().unwrap();
    tools
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap().to_string())
        .collect()
}

/// The function names in a Chat body's earlier calls.
fn sent_calls(up: &Value) -> Vec<String> {
    let messages = up["messages"].as_array().unwrap();
    messages
        .iter()
        .flat_map(|m| m["tool_calls"].as_array().cloned().unwrap_or_default())
        .map(|c| c["function"]["name"].as_str().unwrap().to_string())
        .collect()
}

fn assistants(up: &Value) -> Vec<Value> {
    let messages = up["messages"].as_array().unwrap();
    messages
        .iter()
        .filter(|m| m["role"] == "assistant")
        .cloned()
        .collect()
}

/// The tool names of the calls in a reply's `items`.
fn item_names(items: &[Value]) -> Vec<&str> {
    let calls = items.iter().filter(|i| i["type"] == "function_call");
    calls.map(|i| i["name"].as_str().unwrap()).collect()
}

fn assert_chat_names(names: &[String]) {
    for n in names {
        let ok = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        assert!(!n.is_empty() && n.len() <= 64 && n.chars().all(ok), "{n}");
    }
    let mut unique = names.to_vec();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), names.len(), "{names:?}");
}

// -------------------------------------------------------------- tool loop

/// Two turns of a tool loop, two calls in the first reply: the provider sees
/// plain functions with safe names, the same on both turns, and Muse gets its
/// own names and its reasoning back, once each.
#[tokio::test]
async fn a_tool_loop_with_reasoning_runs_on_a_chat_provider() {
    for stream in [false, true] {
        let first = Reply {
            reasoning: "Add, then list.",
            text: "",
            calls: vec![
                ("c1", "mcp__synthetic__add_numbers", "{\"a\":2,\"b\":3}"),
                ("c2", "muse__cron_list", "{}"),
            ],
        };
        let (url, rec) = chat(vec![first, says("5, and no jobs.")]).await;
        let h = chat_route(&url, SEND);
        let mut input = vec![user("add and list")];
        let items = ask(&h, request(json!(input), muse_tools(), stream)).await;

        let up = rec.last_body();
        let names = sent_tools(&up);
        assert_chat_names(&names);
        assert_eq!(
            names[..3],
            [
                "muse__bash",
                "muse__cron_list",
                "mcp__synthetic__add_numbers"
            ]
        );
        assert_eq!(
            up["tools"][2]["function"]["description"],
            "Does add_numbers."
        );
        assert_eq!(
            up["tools"][2]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );

        let [reasoning, add, list] = &items[..] else {
            panic!("{items:?}");
        };
        assert_eq!(
            reasoning["content"],
            json!([{"type": "reasoning_text", "text": "Add, then list."}])
        );
        assert_eq!(
            reasoning["summary"],
            json!([{"type": "summary_text", "text": "Add, then list."}])
        );
        assert!(reasoning.get("encrypted_content").is_none());
        assert_eq!(add["name"], "mcp__synthetic.add_numbers");
        assert_eq!(add["arguments"], "{\"a\":2,\"b\":3}");
        assert_eq!(list["name"], "muse.cron_list");
        for call in [add, list] {
            assert!(call.get("namespace").is_none(), "{call}");
        }

        // The next turn, as Muse sends it: its reasoning items lose their
        // summary. A client that keeps both says the text only once.
        for keeps_summary in [false, true] {
            let mut back = items.clone();
            if !keeps_summary {
                back[0]["summary"] = json!([]);
            }
            let mut next = input.clone();
            next.extend(back);
            next.extend([output("c1"), output("c2")]);
            let done = ask(&h, request(json!(next), muse_tools(), stream)).await;
            assert_eq!(done[0]["content"][0]["text"], "5, and no jobs.");
            let again = rec.last_body();
            assert_eq!(again["tools"].to_string(), up["tools"].to_string());
            assert_eq!(
                again["messages"].as_array().unwrap()[2..],
                [
                    json!({"role": "assistant", "content": "",
                        "reasoning_content": "Add, then list.", "tool_calls": [
                        {"id": "c1", "type": "function", "function": {
                            "name": "mcp__synthetic__add_numbers",
                            "arguments": "{\"a\":2,\"b\":3}"}},
                        {"id": "c2", "type": "function", "function": {
                            "name": "muse__cron_list", "arguments": "{}"}}]}),
                    json!({"role": "tool", "tool_call_id": "c1", "content": "ok c1"}),
                    json!({"role": "tool", "tool_call_id": "c2", "content": "ok c2"}),
                ]
            );
        }
        input.clear();
    }
}

/// `/v1/capabilities` lists Muse for a model that only Chat providers serve,
/// of either family it does so for, and that model then answers Muse, with the
/// tools Muse declares for its id: plain functions for a bare `gpt-*` one, as
/// any Responses client's, and namespaces for the others.
#[tokio::test]
async fn a_model_that_lists_muse_on_chat_alone_serves_it() {
    let namespaced = ("muse__bash", "muse.bash");
    let flat = ("bash", "bash");
    for (model, tools, (sent, own), codex) in [
        (MODEL, muse_tools(), namespaced, false),
        ("openai/gpt-5.6-luna", muse_tools(), namespaced, true),
        ("gpt-6-luna", flat_muse_tools(), flat, true),
    ] {
        let reply = Reply {
            calls: vec![("c1", sent, "{}")],
            ..Reply::default()
        };
        let (url, rec) = chat(vec![reply]).await;
        let h = Harness::new(&format!(
            r#"
[[api_providers]]
id = "chat"
dialect = "openai_chat"
base_url = "{url}"
[[models]]
model = "{model}"
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["chat"] }}
"#
        ));
        for stream in [false, true] {
            let mut body = request(json!([user("list")]), tools.clone(), stream);
            body["model"] = json!(model);
            let items = ask(&h, body).await;
            assert_eq!(sent_tools(&rec.last_body())[0], sent, "{model}");
            assert_eq!(item_names(&items), [own], "{model}");
        }
        assert_eq!(rec.count(), 2);

        let (status, _, out) = h.get("/v1/capabilities").await;
        assert_eq!(status, 200);
        let caps: Value = serde_json::from_slice(&out).unwrap();
        let models = caps["models"].as_array().unwrap();
        let listed = models.iter().find(|m| m["id"] == model).unwrap();
        assert_eq!(listed["wires"], json!(["openai_responses", "openai_chat"]));
        let harnesses = listed["recommended_harnesses"].as_array().unwrap();
        assert!(harnesses.contains(&json!("muse")), "{listed}");
        assert_eq!(harnesses.contains(&json!("codex")), codex, "{listed}");
    }
}

/// Every tool gets a name Chat takes, all different; a plain function keeps
/// its own. The same names stand for calls of tools no longer declared and
/// for a chosen tool, and each finds its way back.
#[tokio::test]
async fn names_are_safe_distinct_and_reversible() {
    let very_long = "t".repeat(300);
    let tools = vec![
        namespace("muse", &["bash", "a b", "a/b"]),
        namespace("mcp__x", &[&very_long]),
        namespace(
            LONG.split_once('.').unwrap().0,
            &[LONG.split_once('.').unwrap().1],
        ),
        // What `muse.bash` would be called.
        function("muse__bash"),
        function("plain-1"),
    ];
    let own = [
        "muse.bash".to_string(),
        "muse.a b".to_string(),
        "muse.a/b".to_string(),
        format!("mcp__x.{very_long}"),
        LONG.to_string(),
        "muse__bash".to_string(),
        "plain-1".to_string(),
    ];
    let history = json!([
        user("go"),
        call("h1", "mcp__gone.old tool"),
        output("h1"),
        call("h2", &own[3]),
        output("h2"),
        user("again")
    ]);
    let (url, rec) = chat(vec![says("ok")]).await;
    let h = chat_route(&url, "");
    let mut body = request(history, tools.clone(), false);
    body["tool_choice"] = json!({"type": "function", "name": "muse.bash"});
    ask(&h, body).await;
    let up = rec.last_body();
    let names = sent_tools(&up);
    assert_chat_names(&names);
    assert_eq!(names.len(), own.len());
    assert_eq!(names[5..], ["muse__bash", "plain-1"]);
    assert!(names[0].starts_with("muse__bash_"), "{names:?}");
    assert_eq!(names[1], "muse__a_b");
    assert!(names[2].starts_with("muse__a_b_"), "{names:?}");
    for cut in &names[3..5] {
        assert_eq!(cut.len(), 64, "{names:?}");
    }
    assert_eq!(sent_calls(&up), ["mcp__gone__old_tool", names[3].as_str()]);
    assert_eq!(
        up["tool_choice"],
        json!({"type": "function", "function": {"name": names[0]}})
    );

    // Each name back, streamed or not, also that of the tool that is gone,
    // and one that nobody declared as it came.
    let mut back: Vec<(String, String)> = names.into_iter().zip(own).collect();
    back.push(("mcp__gone__old_tool".into(), "mcp__gone.old tool".into()));
    back.push(("made__up".into(), "made__up".into()));
    for (sent, own) in back {
        let reply = Reply {
            calls: vec![("c", Box::leak(sent.into_boxed_str()), "{}")],
            ..Reply::default()
        };
        let (url, _) = chat(vec![reply]).await;
        let h = chat_route(&url, "");
        for stream in [false, true] {
            let history = json!([user("go"), call("h1", "mcp__gone.old tool"), output("h1")]);
            let items = ask(&h, request(history, tools.clone(), stream)).await;
            assert_eq!(items[0]["name"], own);
        }
    }
}

/// `old.tool` and `old__tool` are both in the history, or one there and the
/// other in `tool_choice`, and neither is declared: each goes out under a name
/// of its own, and a call of either comes back as what it is. `old.tool` alone
/// needs no hash.
#[tokio::test]
async fn undeclared_tools_never_share_a_name() {
    const HASHED: &str = "old__tool_92563f344437";
    let both = ["old__tool", "old.tool"];
    for (calls, choice, sent, sent_choice, back) in [
        (
            vec!["old__tool", "old.tool"],
            None,
            vec!["old__tool", HASHED],
            None,
            both,
        ),
        (
            vec!["old.tool", "old__tool"],
            None,
            vec![HASHED, "old__tool"],
            None,
            both,
        ),
        (
            vec!["old.tool"],
            Some("old__tool"),
            vec![HASHED],
            Some("old__tool"),
            both,
        ),
        (
            vec!["old__tool"],
            Some("old.tool"),
            vec!["old__tool"],
            Some(HASHED),
            both,
        ),
        // No tool was sent as `HASHED`: a call of it is left as it is.
        (
            vec![],
            Some("old.tool"),
            vec![],
            Some("old__tool"),
            ["old.tool", HASHED],
        ),
    ] {
        let case = format!("{calls:?}, {choice:?}");
        let mut input = vec![user("go")];
        for (i, name) in calls.iter().enumerate() {
            let id = format!("h{i}");
            input.extend([call(&id, name), output(&id)]);
        }
        let reply = Reply {
            calls: vec![("c1", "old__tool", "{}"), ("c2", HASHED, "{}")],
            ..Reply::default()
        };
        let (url, rec) = chat(vec![reply]).await;
        let h = chat_route(&url, "");
        for stream in [false, true] {
            let tools = vec![namespace("muse", &["bash"])];
            let mut body = request(json!(input), tools, stream);
            if let Some(name) = choice {
                body["tool_choice"] = json!({"type": "function", "name": name});
            }
            let items = ask(&h, body).await;
            let up = rec.last_body();
            assert_eq!(sent_tools(&up), ["muse__bash"]);
            assert_eq!(sent_calls(&up), sent, "{case}");
            let chosen = up["tool_choice"]["function"]["name"].as_str();
            assert_eq!(chosen, sent_choice, "{case}");
            assert_eq!(item_names(&items), back, "{case}");
        }
    }
}

/// Three renamed calls whose arguments come in turns: each comes back whole, in
/// order, under its tool's own name, also where that name was cut.
#[tokio::test]
async fn interleaved_calls_come_back_under_their_own_names() {
    const CUT: &str = "mcp__synthetic__look_up_the_synthetic_inventory_rec_b7ba3057d4b4";
    let calls = |tcs: Value| json!({"id": "c1", "model": "up", "choices": [{"index": 0, "delta": {"tool_calls": tcs}}]});
    let start = |i: u64, id: &str, name: &str, args: &str| {
        calls(json!([{"index": i, "id": id, "type": "function",
            "function": {"name": name, "arguments": args}}]))
    };
    let args = |i: u64, a: &str| calls(json!([{"index": i, "function": {"arguments": a}}]));
    let chunks = [
        start(0, "c1", CUT, "{\"id\":"),
        start(1, "c2", "muse__bash", "{\"cmd\":"),
        args(0, "\"}\""),
        args(1, "\"ls\""),
        start(2, "c3", "mcp__synthetic__add_numbers", ""),
        args(2, "{}"),
        args(1, "}"),
        args(0, "}"),
        json!({"id": "c1", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
    ];
    let mut reply: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
    reply.push_str("data: [DONE]\n\n");
    let (url, rec) = streams(reply).await;
    let h = chat_route(&url, "");
    let body = request(json!("q"), muse_tools(), true);
    let (status, _, out) = h.post("/v1/responses", body.clone()).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    // The names the provider was sent are those it calls.
    let sent = sent_tools(&rec.last_body());
    for name in [CUT, "muse__bash", "mcp__synthetic__add_numbers"] {
        assert!(sent.iter().any(|s| s == name), "{name}: {sent:?}");
    }
    let want = [
        ("c1", LONG, "{\"id\":\"}\"}"),
        ("c2", "muse.bash", "{\"cmd\":\"ls\"}"),
        ("c3", "mcp__synthetic.add_numbers", "{}"),
    ];
    // What the client puts together from the deltas, and the finished items.
    let mut streamed: Vec<(Value, String, String)> = Vec::new();
    for (_, f) in frames(&out) {
        if f["type"] == "response.output_item.added" {
            let name = f["item"]["name"].as_str().unwrap().to_string();
            streamed.push((f["item"]["id"].clone(), name, String::new()));
        } else if f["type"] == "response.function_call_arguments.delta" {
            let call = streamed.iter_mut().find(|c| c.0 == f["item_id"]).unwrap();
            call.2.push_str(f["delta"].as_str().unwrap());
        }
    }
    let streamed: Vec<_> = streamed.iter().map(|c| (&c.1[..], &c.2[..])).collect();
    assert_eq!(streamed, want.map(|(_, name, args)| (name, args)));
    let items = ask(&h, body).await;
    let items: Vec<_> = items
        .iter()
        .map(|i| ["call_id", "name", "arguments"].map(|k| i[k].as_str().unwrap()))
        .collect();
    assert_eq!(items, want.map(|(id, name, args)| [id, name, args]));
}

// ---------------------------------------------------------- what is refused

/// A list with one entry no Chat provider can be sent stays a 400, whole:
/// no tool is dropped. So does every namespace without one called `muse`.
#[tokio::test]
async fn other_tools_are_refused_as_before() {
    let (url, rec) = chat(vec![says("ok")]).await;
    let h = chat_route(&url, "");
    let with = |tool: Value| {
        let mut tools = muse_tools();
        tools.push(tool);
        tools
    };
    let mut mixed = namespace("mcp__x", &["f"]);
    mixed["tools"][0]["type"] = json!("custom");
    let mut nameless = namespace("mcp__x", &["f"]);
    nameless["tools"][0]["name"].take();
    let mut no_list = namespace("mcp__x", &[]);
    no_list["tools"].take();
    let lists = [
        with(json!({"type": "custom", "name": "exec"})),
        with(json!({"type": "web_search"})),
        with(mixed),
        with(nameless),
        with(no_list),
        with(namespace("", &["f"])),
        with(json!("exec")),
        // Codex's.
        vec![namespace("mcp__x", &["f"])],
        vec![namespace("mcp__x", &["f"]), function("muse")],
        vec![namespace("muses", &["f"]), json!({"type": "web_search"})],
    ];
    for tools in lists {
        for stream in [false, true] {
            refused(&h, request(json!("q"), tools.clone(), stream), TOOLS).await;
        }
    }
    let mut chosen = request(json!("q"), muse_tools(), false);
    chosen["tool_choice"] = json!({"type": "allowed_tools", "mode": "auto",
        "tools": [{"type": "function", "name": "muse.bash"}]});
    refused(&h, chosen, TOOLS).await;
    assert_eq!(rec.count(), 0);
}

/// Anthropic and Gemini providers are skipped for Muse's tools as before,
/// with a 400 when there is no other.
#[tokio::test]
async fn only_a_chat_provider_takes_translated_tools() {
    let (other, seen) = fixed(500, json!({})).await;
    let (url, rec) = chat(vec![says("ok")]).await;
    let others = [
        ("anth", "anthropic_messages", other.as_str(), ""),
        ("gem", "gemini_native", other.as_str(), ""),
    ];
    let h = route(&others);
    refused(&h, request(json!("q"), muse_tools(), false), TOOLS).await;
    let h = route(&[others[0], others[1], ("chat", "openai_chat", &url, "")]);
    ask(&h, request(json!("q"), muse_tools(), false)).await;
    assert_eq!((seen.count(), rec.count()), (0, 1));
    let now = h.router.now();
    assert!(h.router.locks().snapshot(now).is_empty());
}

/// A Responses provider still gets the tools and the reasoning as sent.
#[tokio::test]
async fn a_responses_provider_gets_the_request_as_sent() {
    let reply = json!({"id": "resp_ok", "object": "response", "status": "completed",
        "output": [{"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "ok"}]}]});
    let (url, rec) = fixed(200, reply).await;
    let h = route(&[("resp", "openai_responses", &url, "")]);
    let sent = request(
        json!([
            user("q"),
            plain_reasoning("hm"),
            call("c", "muse.bash"),
            output("c")
        ]),
        muse_tools(),
        false,
    );
    ask(&h, sent.clone()).await;
    assert_eq!(rec.last_body().to_string(), sent.to_string());
}

/// A Chat provider that fails hands over to the next, which gets the same
/// request.
#[tokio::test]
async fn a_failed_chat_provider_fails_over_to_the_next() {
    for stream in [false, true] {
        let (bad, first) = fixed(500, json!({"error": {"message": "boom"}})).await;
        let reply = Reply {
            calls: vec![("c", "muse__bash", "{}")],
            ..Reply::default()
        };
        let (good, second) = chat(vec![reply]).await;
        let h = route(&[
            ("one", "openai_chat", &bad, ""),
            ("two", "openai_chat", &good, ""),
        ]);
        let items = ask(&h, request(json!("q"), muse_tools(), stream)).await;
        assert_eq!(items[0]["name"], "muse.bash");
        assert!(first.count() > 0);
        assert_eq!(first.last_body(), second.last_body());
    }
}

// ------------------------------------------------------------- other clients

/// What a Responses client without Muse's namespace sends and gets on a Chat
/// provider, byte for byte.
#[tokio::test]
async fn other_responses_clients_see_no_change() {
    let reply = Reply {
        reasoning: "hm",
        text: "",
        calls: vec![("c2", "a__b", "{}")],
    };
    let (url, rec) = chat(vec![reply]).await;
    let h = chat_route(&url, "");
    for stream in [false, true] {
        let mut body = request(
            json!([
                user("q"),
                plain_reasoning("hm"),
                call("c", "a.b"),
                output("c")
            ]),
            vec![function("a.b")],
            stream,
        );
        body["tool_choice"] = json!({"type": "function", "name": "a.b"});
        let items = ask(&h, body).await;
        let options = if stream {
            r#""stream":true,"stream_options":{"include_usage":true}"#
        } else {
            r#""stream":false"#
        };
        assert_eq!(
            rec.last_body().to_string(),
            [
                r#"{"model":"glm-5.3","messages":[{"role":"system","content":"Be brief."},"#,
                r#"{"role":"user","content":"q"},{"role":"assistant","content":"","tool_calls":"#,
                r#"[{"id":"c","type":"function","function":{"name":"a.b","arguments":"{}"}}]},"#,
                r#"{"role":"tool","tool_call_id":"c","content":"ok c"}],"#,
                options,
                r#","max_tokens":32000,"tools":[{"type":"function","function":{"name":"a.b","#,
                r#""description":"Does a.b.","parameters":{"type":"object","properties":{}}}}],"#,
                r#""tool_choice":{"type":"function","function":{"name":"a.b"}},"#,
                r#""reasoning_effort":"high"}"#,
            ]
            .concat()
        );
        let id = |i: usize| items[i]["id"].as_str().unwrap();
        assert_eq!(
            items[0].to_string(),
            format!(
                r#"{{"type":"reasoning","id":"{}","summary":[{{"type":"summary_text","text":"hm"}}]}}"#,
                id(0)
            )
        );
        assert_eq!(
            items[1].to_string(),
            format!(
                r#"{{"type":"function_call","id":"{}","call_id":"c2","name":"a__b","arguments":"{{}}","status":"completed"}}"#,
                id(1)
            )
        );
    }
}

// ------------------------------------------------------- reasoning_content

/// With the transform on, each earlier turn's thinking goes along with it,
/// signed or not, several parts joined; off, none does.
#[tokio::test]
async fn earlier_reasoning_goes_to_a_provider_that_wants_it() {
    let mut signed = plain_reasoning("Signed.");
    signed["encrypted_content"] = json!("gAAA");
    signed["id"].take();
    let summary = json!({"type": "reasoning", "id": "rs_2", "summary": [
        {"type": "summary_text", "text": "One."}, {"type": "summary_text", "text": "Two."}]});
    let empty = json!({"type": "reasoning", "summary": [], "encrypted_content": "gAAB"});
    let input = json!([
        user("a"),
        signed,
        call("c1", "f"),
        output("c1"),
        summary,
        plain_reasoning("Three."),
        json!({"type": "message", "role": "assistant", "content": "done"}),
        user("b"),
        plain_reasoning(" \n"),
        empty,
        call("c2", "f"),
        output("c2"),
        // Reasoning alone is still no message.
        plain_reasoning("Alone."),
        user("c")
    ]);
    // Not Muse alone: any Responses client.
    for tools in [vec![function("f")], muse_tools()] {
        for (more, want) in [
            (SEND, [Some("Signed."), Some("One.\nTwo.\nThree."), None]),
            ("", [None; 3]),
            ("transforms = { send_reasoning_content = false }", [None; 3]),
        ] {
            let (url, rec) = chat(vec![says("ok")]).await;
            let h = chat_route(&url, more);
            ask(&h, request(input.clone(), tools.clone(), false)).await;
            let up = rec.last_body();
            let got = assistants(&up);
            assert_eq!(got.len(), 3, "{up}");
            for (m, want) in got.iter().zip(want) {
                let field = m.get("reasoning_content");
                assert_eq!(field, want.map(|w| json!(w)).as_ref(), "{more}: {m}");
            }
            assert_eq!(up["messages"].as_array().unwrap().len(), 9, "{up}");
        }
    }
}

/// An Anthropic client's thinking is not sent, on or off.
#[tokio::test]
async fn an_anthropic_clients_thinking_is_never_sent() {
    let mut bodies = Vec::new();
    for more in ["", SEND] {
        let (url, rec) = chat(vec![says("ok")]).await;
        let h = chat_route(&url, more);
        let (status, _, out) = h
            .post(
                "/v1/messages",
                json!({"model": MODEL, "max_tokens": 64, "messages": [
                    {"role": "user", "content": "a"},
                    {"role": "assistant", "content": [
                        {"type": "thinking", "thinking": "Hm.", "signature": "s"},
                        {"type": "text", "text": "b"}]},
                    {"role": "user", "content": "c"}]}),
            )
            .await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
        bodies.push(rec.last_body().to_string());
    }
    assert!(!bodies[0].contains("Hm."), "{}", bodies[0]);
    assert_eq!(bodies[0], bodies[1]);
}

/// A turn with more calls than the provider takes in one message: each
/// message split off it carries the reasoning.
#[tokio::test]
async fn split_turns_carry_the_reasoning_on_every_message() {
    let (url, rec) = chat(vec![says("ok")]).await;
    let more = "transforms = { send_reasoning_content = true, max_tool_calls_per_message = 2 }";
    let h = chat_route(&url, more);
    let mut input = vec![user("go"), plain_reasoning("All five.")];
    let ids = ["c1", "c2", "c3", "c4", "c5"];
    input.extend(ids.map(|id| call(id, "muse.bash")));
    input.extend(ids.map(output));
    ask(&h, request(json!(input), muse_tools(), false)).await;
    let got = assistants(&rec.last_body());
    let calls = got
        .iter()
        .map(|m| m["tool_calls"].as_array().unwrap().len());
    assert_eq!(calls.collect::<Vec<_>>(), [2, 2, 1]);
    for m in got {
        assert_eq!(m["reasoning_content"], "All five.", "{m}");
    }
}

// ------------------------------------------------------- on to a GPT model

const CODEX_REPLY: &str = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\",\"output\":[]}}\n\n\
event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"m\",\"delta\":\"ok\"}\n\n\
event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n";

/// A route of a signed-in Codex account alone.
async fn codex() -> (Harness, Recorder) {
    let rec = Recorder::default();
    let answer = |compact: bool| {
        let rec = rec.clone();
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                if compact {
                    json_resp(
                        200,
                        json!({"id": "cmp", "object": "response.compaction", "output": []}),
                    )
                } else {
                    sse(CODEX_REPLY)
                }
            }
        })
    };
    let app = Router::new()
        .route("/backend-api/codex/responses", answer(false))
        .route("/backend-api/codex/responses/compact", answer(true));
    let base = spawn(app).await;
    (codex_route(&base, "", &[CODEX_TIER]), rec)
}

const CODEX_TIER: &str = "{ kind = \"subscription_pool\", provider = \"codex\" }";
const CHAT_TIER: &str = "{ kind = \"api_provider_pool\", providers = [\"chat\"] }";

/// A route of [`MODEL`] on `tiers`, in order, with a Codex account signed in
/// at `base`; `more` TOML goes before the model.
fn codex_route(base: &str, more: &str, tiers: &[&str]) -> Harness {
    let tiers: String = tiers
        .iter()
        .map(|t| format!("[[models.tiers]]\ntarget = {t}\n"))
        .collect();
    let h = Harness::new(&format!(
        r#"
[pollers]
openai_base_url = "{base}"
[[accounts]]
id = "cx"
provider = "codex"
http_oauth_enabled = true
{more}
[[models]]
model = "{MODEL}"
{tiers}"#
    ));
    h.db.upsert_account("cx", SubscriptionProvider::Codex, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-muse-test-0001".into(),
        account_ref: Some("org-1".into()),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "cx", &cred.to_secret(), None)
        .unwrap();
    h
}

/// A turn of a tool loop, with plain reasoning in its history, that has a Chat
/// provider and a Codex account to go to.
fn loop_input() -> [Value; 5] {
    [
        user("a"),
        plain_reasoning("Add first."),
        call("c1", "mcp__synthetic.add_numbers"),
        output("c1"),
        user("b"),
    ]
}

/// What a Chat provider is sent of [`loop_input`] and [`muse_tools`].
fn assert_sent_to_chat(up: &Value) {
    let names = sent_tools(up);
    assert_chat_names(&names);
    assert_eq!(
        names[..3],
        [
            "muse__bash",
            "muse__cron_list",
            "mcp__synthetic__add_numbers"
        ]
    );
    assert_eq!(sent_calls(up), ["mcp__synthetic__add_numbers"]);
    assert_eq!(assistants(up)[0]["reasoning_content"], "Add first.");
}

/// What a Codex account is sent of them: all as the client wrote it, but for
/// the plain reasoning.
fn assert_sent_to_codex(up: &Value) {
    let mut kept = loop_input().to_vec();
    kept.remove(1);
    assert_eq!(up["input"], json!(kept));
    assert_eq!(up["tools"], json!(muse_tools()));
}

/// A Chat provider fails and a Codex account serves the same request: it gets
/// the client's own tool names, and its reply is not read with the names the
/// Chat provider was sent.
#[tokio::test]
async fn a_failed_chat_provider_fails_over_to_a_codex_account() {
    let items = [
        json!({"type": "reasoning", "id": "rs_2", "summary": [], "encrypted_content": "gAAA"}),
        json!({"type": "function_call", "id": "fc_1", "call_id": "c2", "name": "muse.bash",
            "arguments": "{}", "status": "completed"}),
        // What the Chat provider knew `muse.cron_list` by.
        json!({"type": "function_call", "id": "fc_2", "call_id": "c3", "name": "muse__cron_list",
            "arguments": "{}", "status": "completed"}),
    ];
    let mut events = vec![json!({"type": "response.created",
        "response": {"id": "r", "status": "in_progress", "output": []}})];
    for (i, item) in items.iter().enumerate() {
        for ty in ["response.output_item.added", "response.output_item.done"] {
            events.push(json!({"type": ty, "output_index": i, "item": item}));
        }
    }
    events.push(json!({"type": "response.completed", "response": {"id": "r",
        "status": "completed", "output": items,
        "usage": {"input_tokens": 5, "output_tokens": 2}}}));
    let reply: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    for stream in [false, true] {
        let (chat, first) = fixed(500, json!({"error": {"message": "boom"}})).await;
        let (base, second) = streams(reply.clone()).await;
        let provider = format!(
            "[[api_providers]]\nid = \"chat\"\ndialect = \"openai_chat\"\nbase_url = \"{chat}\"\n{SEND}"
        );
        let h = codex_route(&base, &provider, &[CHAT_TIER, CODEX_TIER]);
        let got = ask(&h, request(json!(loop_input()), muse_tools(), stream)).await;
        assert!(first.count() > 0);
        assert_sent_to_chat(&first.last_body());
        assert_eq!(second.count(), 1);
        assert_sent_to_codex(&second.last_body());
        assert_eq!(item_names(&got), ["muse.bash", "muse__cron_list"]);
        assert_eq!(got[0]["encrypted_content"], "gAAA");
        assert!(got[0].get("content").is_none(), "{}", got[0]);
    }
}

/// The reverse: the Chat provider gets safe names and the reasoning, and the
/// client its own names and reasoning it can send back.
#[tokio::test]
async fn a_failed_codex_account_fails_over_to_a_chat_provider() {
    for stream in [false, true] {
        let (base, first) = fixed(500, json!({"error": {"message": "boom"}})).await;
        let reply = Reply {
            reasoning: "Now list.",
            text: "",
            calls: vec![
                ("c2", "muse__cron_list", "{}"),
                ("c3", "mcp__synthetic__add_numbers", "{}"),
            ],
        };
        let (chat, second) = chat(vec![reply]).await;
        let provider = format!(
            "[[api_providers]]\nid = \"chat\"\ndialect = \"openai_chat\"\nbase_url = \"{chat}\"\n{SEND}"
        );
        let h = codex_route(&base, &provider, &[CODEX_TIER, CHAT_TIER]);
        let got = ask(&h, request(json!(loop_input()), muse_tools(), stream)).await;
        assert!(first.count() > 0);
        assert_sent_to_codex(&first.last_body());
        assert_eq!(second.count(), 1);
        assert_sent_to_chat(&second.last_body());
        assert_eq!(
            item_names(&got),
            ["muse.cron_list", "mcp__synthetic.add_numbers"]
        );
        assert_eq!(got[0]["content"][0]["text"], "Now list.");
        assert!(got[0].get("encrypted_content").is_none(), "{}", got[0]);
    }
}

/// After a switch to a GPT model, reasoning in plain text stays behind and
/// the rest of the history goes to the Codex account as sent: a turn and a
/// compaction, whether the items have an id or not. From any Responses
/// client.
#[tokio::test]
async fn plain_reasoning_stays_behind_before_a_codex_account() {
    let mut no_id = plain_reasoning("Two.");
    no_id["id"].take();
    let mut null = plain_reasoning("Three.");
    null["encrypted_content"] = Value::Null;
    let kept = [
        user("a"),
        json!({"type": "reasoning", "id": "rs_9", "summary": [], "encrypted_content": "gAAA"}),
        json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": "s"}]}),
        call("c1", "muse.bash"),
        output("c1"),
        user("b"),
    ];
    let mut input = kept.to_vec();
    input.insert(1, plain_reasoning("One."));
    input.insert(3, no_id);
    input.insert(5, null);
    for tools in [vec![function("f")], muse_tools()] {
        for (path, stream) in [
            ("/v1/responses", false),
            ("/v1/responses", true),
            ("/v1/responses/compact", false),
        ] {
            let (h, rec) = codex().await;
            let mut body = request(json!(input), tools.clone(), stream);
            if path.ends_with("compact") {
                body = json!({"model": MODEL, "input": input, "tools": tools});
            }
            let (status, _, out) = h.post(path, body).await;
            assert_eq!(status, 200, "{path}: {}", String::from_utf8_lossy(&out));
            let up = rec.last_body();
            assert_eq!(up["input"], json!(kept), "{path}");
            assert_eq!(up["tools"], json!(tools), "{path}");
        }
    }
}

/// An item by `id` with a summary alone still points at reasoning the
/// account does not have: refused as before.
#[tokio::test]
async fn a_summary_by_id_still_stops_a_codex_account() {
    let (h, rec) = codex().await;
    let item = json!({"type": "reasoning", "id": "rs_1", "content": [],
        "summary": [{"type": "summary_text", "text": "s"}]});
    for item in [item.clone(), {
        let mut i = item;
        i["content"].take();
        i
    }] {
        let body = request(json!([user("a"), item, user("b")]), Vec::new(), false);
        refused(&h, body, "conversation state").await;
    }
    assert_eq!(rec.count(), 0);
}
