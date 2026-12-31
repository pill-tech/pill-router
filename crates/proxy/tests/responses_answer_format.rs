//! A Responses client's answer format (`text.format`) on a Chat provider:
//! sent as the `response_format` its model takes, when the provider's
//! `transforms.response_format` says which, and as before when it does not.
//! The tests use the public API only, so they run unchanged against the code
//! before the change.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::sync::Arc;

/// What clients ask for.
const MODEL: &str = "kimi-k3";
/// What the providers know it by.
const UP: &str = "moonshotai/kimi-k3";

const SCHEMA: &str = r#"response_format = { "moonshotai/kimi-k3" = "json_schema" }"#;
const OBJECT: &str = r#"response_format = { "moonshotai/kimi-k3" = "json_object" }"#;

/// What stands before the schema in the system message. Fixed for good: other
/// words would lose every provider's prompt cache.
const PROMPT: &str = "When you give your final answer, reply with only a JSON value that matches this JSON Schema, with no other text or code fences:";

// -------------------------------------------------------------- upstreams

/// An upstream and the bodies it was sent, byte for byte.
struct Upstream {
    url: String,
    rec: Recorder,
    raw: Arc<Mutex<Vec<String>>>,
}

impl Upstream {
    /// Answers any POST with `status` and `reply`, or a streamed request with
    /// `stream` when that is not empty.
    async fn new(status: u16, reply: Value, stream: String) -> Self {
        Self::after(None, status, reply, stream).await
    }

    /// As [`Self::new`], but the first request gets the error `first`.
    async fn after(first: Option<(u16, &str)>, status: u16, reply: Value, stream: String) -> Self {
        let first = first.map(|(status, message)| (status, refusal(message)));
        let (rec, raw) = (Recorder::default(), Arc::<Mutex<Vec<String>>>::default());
        let app = Router::new().fallback(post({
            let (rec, raw) = (rec.clone(), raw.clone());
            move |h: HeaderMap, b: Bytes| {
                rec.record(&h, &b);
                raw.lock().push(String::from_utf8(b.to_vec()).unwrap());
                let streams = rec.last_body()["stream"] == true && !stream.is_empty();
                let resp = if let Some((status, error)) = &first
                    && rec.count() == 1
                {
                    json_resp(*status, error.clone())
                } else if streams {
                    sse(stream.clone())
                } else {
                    json_resp(status, reply.clone())
                };
                async move { resp }
            }
        }));
        let url = spawn(app).await;
        Self { url, rec, raw }
    }

    /// A Chat provider that answers `ok`.
    async fn chat() -> Self {
        Self::chat_after(None).await
    }

    /// As [`Self::chat`], but the first request gets the error `first`.
    async fn chat_after(first: Option<(u16, &str)>) -> Self {
        let reply = json!({"id": "c1", "object": "chat.completion", "model": "up",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}});
        let frames = [
            json!({"id": "c1", "model": "up", "choices": [{"index": 0, "delta": {"content": "ok"}}]}),
            json!({"id": "c1", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
            json!({"id": "c1", "choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
        ];
        let mut stream: String = frames.iter().map(|f| format!("data: {f}\n\n")).collect();
        stream.push_str("data: [DONE]\n\n");
        Self::after(first, 200, reply, stream).await
    }

    async fn failing(status: u16, message: &str) -> Self {
        Self::new(status, refusal(message), String::new()).await
    }

    fn body(&self) -> Value {
        self.rec.last_body()
    }

    fn raw(&self) -> String {
        self.raw.lock().last().cloned().unwrap()
    }
}

fn refusal(message: &str) -> Value {
    json!({"error": {"message": message, "type": "invalid_request_error"}})
}

/// A route of [`MODEL`] on the providers `(id, dialect, upstream,
/// transforms)`, in order; each knows the model as [`UP`].
fn route(apis: &[(&str, &str, &Upstream, &str)]) -> Harness {
    let mut toml = String::new();
    for (id, dialect, up, transforms) in apis {
        toml.push_str(&format!(
            "\n[[api_providers]]\nid = \"{id}\"\ndialect = \"{dialect}\"\nbase_url = \"{}\"\n\
             model_aliases = {{ \"{MODEL}\" = \"{UP}\" }}\ntransforms = {{ {transforms} }}\n",
            up.url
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

fn chat_route(up: &Upstream, transforms: &str) -> Harness {
    route(&[("chat", "openai_chat", up, transforms)])
}

// --------------------------------------------------------------- requests

/// Not in alphabetical order, so that a rewrite would show.
fn schema() -> Value {
    json!({"type": "object", "required": ["total"], "additionalProperties": false,
        "properties": {"total": {"type": "number"}, "currency": {"enum": ["EUR", "AED"]}}})
}

/// [`schema`] as it goes in the system message.
const COMPACT: &str = r#"{"type":"object","required":["total"],"additionalProperties":false,"properties":{"total":{"type":"number"},"currency":{"enum":["EUR","AED"]}}}"#;

fn schema_format() -> Value {
    json!({"type": "json_schema", "name": "invoice", "strict": true, "schema": schema()})
}

fn request(format: Value, stream: bool) -> Value {
    json!({"model": MODEL, "input": "hi", "instructions": "Be brief.",
        "max_output_tokens": 100, "stream": stream,
        "tools": [{"type": "function", "name": "f", "description": "Does f.",
            "parameters": {"type": "object", "properties": {}}}],
        "text": {"format": format}})
}

/// The body a Chat provider is sent of [`request`] without its format, as it
/// was before the router knew any.
fn plain(stream: bool) -> String {
    let stream = if stream {
        r#"true,"stream_options":{"include_usage":true}"#
    } else {
        "false"
    };
    format!(
        r#"{{"model":"moonshotai/kimi-k3","messages":[{{"role":"system","content":"Be brief."}},{{"role":"user","content":"hi"}}],"stream":{stream},"max_tokens":100,"tools":[{{"type":"function","function":{{"name":"f","description":"Does f.","parameters":{{"type":"object","properties":{{}}}}}}}}]}}"#
    )
}

/// Post `body` and check that it is answered with `ok`.
async fn ask(h: &Harness, path: &str, body: Value) {
    let (status, _, out) = h.post(path, body).await;
    let out = String::from_utf8_lossy(&out);
    assert_eq!(status, 200, "{out}");
    assert!(out.contains("ok"), "{out}");
}

const RESPONSES: &str = "/v1/responses";

fn system(up: &Value) -> Vec<&str> {
    let messages = up["messages"].as_array().unwrap();
    messages
        .iter()
        .filter(|m| m["role"] == "system")
        .map(|m| m["content"].as_str().unwrap())
        .collect()
}

/// The router's warnings of a format that was not sent.
fn warnings(log: &LogCapture) -> Vec<String> {
    let text = log.text();
    let lines = text.lines().filter(|l| l.contains("answer format"));
    lines.map(str::to_string).collect()
}

// ------------------------------------------------------------ the mapping

/// Every format on a model of each setting: `response_format` and the system
/// message, and nothing else of the body changes.
#[tokio::test]
async fn each_format_goes_as_the_model_takes_it() {
    let json_mode = json!({"type": "json_object"});
    let whole = json!({"type": "json_schema",
        "json_schema": {"name": "invoice", "schema": schema(), "strict": true}});
    let own = "Be brief.".to_string();
    let with_schema = format!("Be brief.\n\n{PROMPT}\n{COMPACT}");
    let object = json!({"type": "json_object"});
    for (format, setting, want, prompt) in [
        (schema_format(), SCHEMA, Some(&whole), &own),
        (schema_format(), OBJECT, Some(&json_mode), &with_schema),
        (object.clone(), SCHEMA, Some(&json_mode), &own),
        (object, OBJECT, Some(&json_mode), &own),
        (json!({"type": "text"}), SCHEMA, None, &own),
        (json!({"type": "text"}), OBJECT, None, &own),
        (Value::Null, SCHEMA, None, &own),
        (Value::Null, OBJECT, None, &own),
    ] {
        let up = Upstream::chat().await;
        let h = chat_route(&up, setting);
        for stream in [false, true] {
            let (log, _guard) = LogCapture::start();
            ask(&h, RESPONSES, request(format.clone(), stream)).await;
            let mut expected: Value = serde_json::from_str(&plain(stream)).unwrap();
            expected["messages"][0]["content"] = json!(prompt);
            if let Some(want) = want {
                expected["response_format"] = want.clone();
            }
            assert_eq!(
                up.raw(),
                expected.to_string(),
                "{format} {setting} {stream}"
            );
            assert_eq!(warnings(&log), Vec::<String>::new());
        }
    }
}

/// No `format`, or no `text`: nothing is asked for.
#[tokio::test]
async fn no_format_changes_nothing() {
    for setting in ["", SCHEMA, OBJECT] {
        let up = Upstream::chat().await;
        let h = chat_route(&up, setting);
        for text in [Some(json!({"verbosity": "low"})), Some(Value::Null), None] {
            let (log, _guard) = LogCapture::start();
            let mut body = request(Value::Null, false);
            match text {
                Some(t) => body["text"] = t,
                None => drop(body.as_object_mut().unwrap().remove("text")),
            }
            ask(&h, RESPONSES, body).await;
            assert_eq!(up.raw(), plain(false), "{setting}");
            assert_eq!(warnings(&log), Vec::<String>::new());
        }
    }
}

/// `strict` and `description` go along as sent, and only when the client sent
/// a value.
#[tokio::test]
async fn strict_and_description_go_along_when_sent() {
    let up = Upstream::chat().await;
    let h = chat_route(&up, SCHEMA);
    for (strict, description) in [
        (Some(json!(true)), Some(json!("One invoice."))),
        (Some(json!(false)), None),
        (Some(Value::Null), Some(Value::Null)),
        (None, Some(json!("One invoice."))),
        (None, None),
    ] {
        let mut format = json!({"type": "json_schema", "name": "invoice", "schema": schema()});
        let mut want = json!({"name": "invoice", "schema": schema()});
        for (k, v) in [("strict", &strict), ("description", &description)] {
            if let Some(v) = v {
                format[k] = v.clone();
                if !v.is_null() {
                    want[k] = v.clone();
                }
            }
        }
        ask(&h, RESPONSES, request(format.clone(), false)).await;
        let sent = &up.body()["response_format"];
        assert_eq!(sent["type"], "json_schema");
        assert_eq!(sent["json_schema"], want, "{format}");
    }
}

/// An exact id wins over `"*"`, and an entry is for the provider's own id of
/// the model, never the client's.
#[tokio::test]
async fn the_setting_is_by_upstream_model() {
    for (map, want) in [
        (
            r#"{ "*" = "json_object", "moonshotai/kimi-k3" = "json_schema" }"#,
            Some("json_schema"),
        ),
        (
            r#"{ "*" = "json_schema", "moonshotai/kimi-k3" = "json_object" }"#,
            Some("json_object"),
        ),
        (r#"{ "*" = "json_schema" }"#, Some("json_schema")),
        (
            r#"{ "*" = "json_object", "kimi-k3" = "json_schema" }"#,
            Some("json_object"),
        ),
        (r#"{ "kimi-k3" = "json_schema" }"#, None),
        (r#"{ "moonshotai/*" = "json_schema" }"#, None),
    ] {
        let up = Upstream::chat().await;
        let h = chat_route(&up, &format!("response_format = {map}"));
        ask(&h, RESPONSES, request(schema_format(), false)).await;
        let sent = &up.body()["response_format"]["type"];
        assert_eq!(sent.as_str(), want, "{map}");
    }
}

// ------------------------------------------- the schema in the system text

/// The schema ends the system message, made if there is none, in the same
/// words on every turn, also when a later one brings the system text more.
#[tokio::test]
async fn a_schema_in_the_system_message_is_the_same_every_turn() {
    let prompt = format!("{PROMPT}\n{COMPACT}");
    let user = json!({"type": "message", "role": "user",
        "content": [{"type": "input_text", "text": "hi"}]});
    let first = json!([user]);
    let later = json!([user,
        {"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "f", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "c1", "output": "12"}]);
    let noted = json!([user, {"type": "message", "role": "developer", "content": "Now hurry."}]);
    let up = Upstream::chat().await;
    let h = chat_route(&up, OBJECT);
    for (instructions, input, want) in [
        (json!("Be brief."), &first, format!("Be brief.\n\n{prompt}")),
        (json!("Be brief."), &later, format!("Be brief.\n\n{prompt}")),
        (
            json!("Be brief."),
            &noted,
            format!("Be brief.\n\nNow hurry.\n\n{prompt}"),
        ),
        (Value::Null, &first, prompt.clone()),
        (Value::Null, &later, prompt.clone()),
        (json!(""), &first, prompt.clone()),
    ] {
        for stream in [false, true] {
            let mut body = request(schema_format(), stream);
            body["input"] = input.clone();
            body["instructions"] = instructions.clone();
            ask(&h, RESPONSES, body).await;
            let sent = up.body();
            assert_eq!(system(&sent), [&want], "{instructions} {input}");
            assert_eq!(sent["messages"][0]["role"], "system");
            assert_eq!(sent["response_format"], json!({"type": "json_object"}));
            assert_eq!(sent["tools"][0]["function"]["name"], "f");
        }
    }
}

// ------------------------------------------------------------- Muse Code

/// `muse exec --output-schema`: its tools, its earlier reasoning and the
/// format all arrive.
#[tokio::test]
async fn muse_tools_reasoning_and_format_arrive_together() {
    let input = json!([
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]},
        {"type": "reasoning", "id": "rs_1", "summary": [],
            "content": [{"type": "reasoning_text", "text": "List first."}]},
        {"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "muse.bash",
            "arguments": "{}"},
        {"type": "function_call_output", "call_id": "c1", "output": "a b"}]);
    for (setting, ty, ends) in [
        (SCHEMA, "json_schema", "Be brief."),
        (OBJECT, "json_object", COMPACT),
    ] {
        let up = Upstream::chat().await;
        let h = chat_route(&up, &format!("send_reasoning_content = true, {setting}"));
        for stream in [false, true] {
            let mut body = request(schema_format(), stream);
            body["input"] = input.clone();
            body["tools"] = json!([{"type": "namespace", "name": "muse", "description": "",
                "tools": [{"type": "function", "name": "bash", "description": "Runs.",
                    "parameters": {"type": "object", "properties": {}}}]}]);
            ask(&h, RESPONSES, body).await;
            let sent = up.body();
            assert_eq!(sent["tools"][0]["function"]["name"], "muse__bash");
            let turn = &sent["messages"][2];
            assert_eq!(turn["reasoning_content"], "List first.", "{sent}");
            assert_eq!(turn["tool_calls"][0]["function"]["name"], "muse__bash");
            assert_eq!(sent["response_format"]["type"], ty);
            assert!(system(&sent)[0].ends_with(ends), "{sent}");
        }
    }
}

// ------------------------------------------------------- what stays as is

/// A model with no setting, and a format type the router does not know: the
/// body of before, byte for byte, and a warning that says what was lost but
/// nothing of the schema.
#[tokio::test]
async fn a_format_that_is_not_sent_is_logged_and_changes_nothing() {
    let unknown = json!({"type": "grammar\nx", "name": "invoice", "schema": schema()});
    let elsewhere = r#"response_format = { "glm-5.3" = "json_schema" }"#;
    for (format, setting, ty) in [
        (schema_format(), "", "\"json_schema\""),
        (schema_format(), elsewhere, "\"json_schema\""),
        (json!({"type": "json_object"}), "", "\"json_object\""),
        // Not even a sound one.
        (json!({"type": "json_schema"}), "", "\"json_schema\""),
        (unknown.clone(), "", r#""grammar\nx""#),
        (unknown.clone(), SCHEMA, r#""grammar\nx""#),
        (unknown, OBJECT, r#""grammar\nx""#),
        (json!({"name": "invoice"}), SCHEMA, "\"none\""),
    ] {
        let up = Upstream::chat().await;
        let h = chat_route(&up, setting);
        for stream in [false, true] {
            let (log, _guard) = LogCapture::start();
            ask(&h, RESPONSES, request(format.clone(), stream)).await;
            assert_eq!(up.raw(), plain(stream), "{format} {setting}");
            let warned = warnings(&log);
            assert_eq!(warned.len(), 1, "{warned:?}");
            for part in [
                "WARN",
                "provider=chat",
                &format!("model={UP}"),
                &format!("format={ty}"),
            ] {
                assert!(warned[0].contains(part), "{part}: {}", warned[0]);
            }
            for private in ["invoice", "total", "properties"] {
                assert!(!warned[0].contains(private), "{}", warned[0]);
            }
        }
    }
}

/// A Responses provider gets `text` as the client sent it, whatever the
/// setting says, and even a schema a Chat provider could not be sent.
#[tokio::test]
async fn a_responses_provider_gets_the_format_as_sent() {
    let reply = json!({"id": "r", "object": "response", "status": "completed",
        "output": [{"type": "message", "id": "m", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": "ok", "annotations": []}]}],
        "usage": {"input_tokens": 5, "output_tokens": 2}});
    let up = Upstream::new(200, reply, String::new()).await;
    for setting in ["", SCHEMA, OBJECT] {
        let h = route(&[("native", "openai_responses", &up, setting)]);
        for format in [schema_format(), json!({"type": "json_schema"})] {
            let (log, _guard) = LogCapture::start();
            let mut want = request(format, false);
            ask(&h, RESPONSES, want.clone()).await;
            want["model"] = json!(UP);
            assert_eq!(up.raw(), want.to_string());
            assert_eq!(warnings(&log), Vec::<String>::new());
        }
    }
}

/// Anthropic and Gemini providers: a format, even half of one, changes
/// nothing of what they are sent, whatever the setting says.
#[tokio::test]
async fn anthropic_and_gemini_providers_are_sent_no_format() {
    let gemini = json!({"candidates": [{"index": 0, "finishReason": "STOP",
            "content": {"role": "model", "parts": [{"text": "ok"}]}}],
        "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 2}});
    for (dialect, reply, events) in [
        ("anthropic_messages", Value::Null, anthropic_text_sse("ok")),
        ("gemini_native", gemini, String::new()),
    ] {
        for stream in [false, true] {
            let mut sent = Vec::new();
            for setting in ["", SCHEMA, OBJECT] {
                let up = Upstream::new(200, reply.clone(), events.clone()).await;
                let h = route(&[("other", dialect, &up, setting)]);
                for format in [
                    Value::Null,
                    schema_format(),
                    json!({"type": "json_object"}),
                    json!({"type": "json_schema"}),
                ] {
                    ask(&h, RESPONSES, request(format, stream)).await;
                    sent.push(up.raw());
                }
            }
            assert!(sent[0].contains("Be brief."), "{}", sent[0]);
            for body in &sent {
                assert_eq!(*body, sent[0], "{dialect} {stream}");
            }
        }
    }
}

/// Chat and Anthropic clients: the setting changes nothing, in a body sent on
/// as it is or built anew. A Chat client's own `response_format` stays.
#[tokio::test]
async fn other_clients_are_left_alone() {
    let own = json!({"type": "json_schema", "json_schema": {"name": "mine", "schema": {}}});
    let chat = json!({"model": MODEL, "messages": [{"role": "user", "content": "hi"}],
        "response_format": own, "text": {"format": schema_format()}});
    let anthropic = json!({"model": MODEL, "max_tokens": 64,
        "messages": [{"role": "user", "content": "hi"}], "text": {"format": schema_format()}});
    for (path, body, more) in [
        ("/v1/chat/completions", &chat, ""),
        // The router builds the body itself.
        (
            "/v1/chat/completions",
            &chat,
            "inline_remote_images = true, ",
        ),
        ("/v1/messages", &anthropic, ""),
    ] {
        let mut sent = Vec::new();
        for setting in ["", SCHEMA, OBJECT] {
            let up = Upstream::chat().await;
            let h = chat_route(&up, format!("{more}{setting}").trim_end_matches(", "));
            let (log, _guard) = LogCapture::start();
            ask(&h, path, body.clone()).await;
            assert_eq!(warnings(&log), Vec::<String>::new());
            assert_eq!(
                up.body().get("response_format"),
                body.get("response_format")
            );
            sent.push(up.raw());
        }
        assert_eq!(sent[0], sent[1], "{path}");
        assert_eq!(sent[0], sent[2], "{path}");
    }
}

// ---------------------------------------------------- failover and errors

/// Each provider tried is sent the format as its own setting says.
#[tokio::test]
async fn each_provider_of_a_failover_gets_its_own_body() {
    let formatted = |setting: &str, stream: bool| -> String {
        let mut v: Value = serde_json::from_str(&plain(stream)).unwrap();
        match setting {
            "" => {}
            SCHEMA => {
                v["response_format"] = json!({"type": "json_schema",
                    "json_schema": {"name": "invoice", "schema": schema(), "strict": true}});
            }
            _ => {
                v["messages"][0]["content"] = json!(format!("Be brief.\n\n{PROMPT}\n{COMPACT}"));
                v["response_format"] = json!({"type": "json_object"});
            }
        }
        v.to_string()
    };
    for (a, b) in [
        (SCHEMA, ""),
        ("", SCHEMA),
        (OBJECT, ""),
        (OBJECT, SCHEMA),
        ("", ""),
    ] {
        for stream in [false, true] {
            let first = Upstream::failing(500, "boom").await;
            let second = Upstream::chat().await;
            let h = route(&[
                ("a", "openai_chat", &first, a),
                ("b", "openai_chat", &second, b),
            ]);
            let (log, _guard) = LogCapture::start();
            ask(&h, RESPONSES, request(schema_format(), stream)).await;
            assert_eq!(first.raw(), formatted(a, stream), "{a} / {b}");
            assert_eq!(second.raw(), formatted(b, stream), "{a} / {b}");
            // One warning for each attempt that went without.
            let warned = warnings(&log);
            let tried = [("provider=a", a), ("provider=b", b)];
            let without: Vec<_> = tried.iter().filter(|t| t.1.is_empty()).collect();
            assert_eq!(warned.len(), without.len(), "{warned:?}");
            for (line, (provider, _)) in warned.iter().zip(without) {
                assert!(line.contains(provider), "{line}");
            }
        }
    }
}

/// A schema with no name, or that is no object, on a model with a setting is
/// the client's error: the upstream is not asked.
#[tokio::test]
async fn half_a_schema_is_the_clients_error() {
    let up = Upstream::chat().await;
    for setting in [SCHEMA, OBJECT] {
        let h = chat_route(&up, setting);
        for format in [
            json!({"type": "json_schema"}),
            json!({"type": "json_schema", "schema": schema()}),
            json!({"type": "json_schema", "name": null, "schema": schema()}),
            json!({"type": "json_schema", "name": 7, "schema": schema()}),
            json!({"type": "json_schema", "name": "invoice"}),
            json!({"type": "json_schema", "name": "invoice", "schema": null}),
            json!({"type": "json_schema", "name": "invoice", "schema": "{}"}),
            json!({"type": "json_schema", "name": "invoice", "schema": true}),
            // Chat's own form.
            json!({"type": "json_schema", "json_schema": {"name": "invoice", "schema": schema()}}),
        ] {
            for stream in [false, true] {
                let (status, _, out) = h.post(RESPONSES, request(format.clone(), stream)).await;
                let v: Value = serde_json::from_slice(&out).unwrap();
                assert_eq!(status, 400, "{format}: {v}");
                assert_eq!(v["error"]["type"], "invalid_request_error", "{v}");
                let message = v["error"]["message"].as_str().unwrap();
                assert!(message.contains("`text.format`"), "{message}");
                assert!(!message.contains("invoice"), "{message}");
            }
        }
    }
    assert_eq!(up.rec.count(), 0);
}

/// An upstream that refuses the field is not asked again without it: its
/// error is the client's answer.
#[tokio::test]
async fn a_refused_format_is_not_dropped_on_a_retry() {
    const REFUSAL: &str = "response_format is not supported by this model";
    for setting in [SCHEMA, OBJECT] {
        for stream in [false, true] {
            let up = Upstream::failing(400, REFUSAL).await;
            let h = chat_route(&up, setting);
            let (status, _, out) = h.post(RESPONSES, request(schema_format(), stream)).await;
            let out = String::from_utf8_lossy(&out);
            assert_eq!(status, 400, "{out}");
            assert!(out.contains(REFUSAL), "{out}");
            assert_eq!(up.rec.count(), 1);
            assert!(up.body().get("response_format").is_some());
        }
    }
}

/// A second try on the same key, at an effort the model takes, changes the
/// effort alone.
#[tokio::test]
async fn an_effort_retry_keeps_the_format() {
    const REFUSAL: &str =
        "Unsupported reasoning_effort for this model. Supported values: low, high.";
    for setting in [SCHEMA, OBJECT] {
        for stream in [false, true] {
            let up = Upstream::chat_after(Some((400, REFUSAL))).await;
            let h = chat_route(&up, setting);
            let mut body = request(schema_format(), stream);
            body["reasoning"] = json!({"effort": "medium"});
            ask(&h, RESPONSES, body).await;
            let sent = up.raw.lock().clone();
            let [first, second] = &sent[..] else {
                panic!("{sent:?}");
            };
            assert!(first.contains("\"response_format\":{"), "{first}");
            let (medium, high) = (
                r#""reasoning_effort":"medium""#,
                r#""reasoning_effort":"high""#,
            );
            assert!(first.contains(medium), "{first}");
            assert_eq!(*second, first.replace(medium, high));
        }
    }
}

/// A key without the credit for a request passes it to the next key whole.
/// The router picks no `max_tokens` for a Chat provider, so it has none to
/// make smaller.
#[tokio::test]
async fn the_next_key_after_a_402_gets_the_format() {
    const SHORT: &str = "Insufficient USDC credit for the request reservation: requires 1371669 micro-USDC, available 1151431 (input bound 1048576, output bound 65536 tokens)";
    for setting in [SCHEMA, OBJECT] {
        for stream in [false, true] {
            let up = Upstream::chat_after(Some((402, SHORT))).await;
            let h = chat_route(&up, setting);
            h.add_key("chat", "chat-key-1");
            h.add_key("chat", "chat-key-2");
            let mut body = request(schema_format(), stream);
            body.as_object_mut().unwrap().remove("max_output_tokens");
            ask(&h, RESPONSES, body).await;
            let sent = up.raw.lock().clone();
            let [first, second] = &sent[..] else {
                panic!("{sent:?}");
            };
            assert!(first.contains("\"response_format\":{"), "{first}");
            assert!(!first.contains("max_tokens"), "{first}");
            assert_eq!(first, second);
            let headers = up.rec.headers.lock();
            assert_ne!(headers[0]["authorization"], headers[1]["authorization"]);
        }
    }
}

/// `drop_fields` runs last. It drops the field alone: a schema that went in
/// the system message stays there.
#[tokio::test]
async fn drop_fields_still_wins() {
    for (setting, prompt) in [
        (SCHEMA, "Be brief.".to_string()),
        (OBJECT, format!("Be brief.\n\n{PROMPT}\n{COMPACT}")),
    ] {
        let up = Upstream::chat().await;
        let h = chat_route(
            &up,
            &format!("drop_fields = [\"response_format\"], {setting}"),
        );
        for stream in [false, true] {
            ask(&h, RESPONSES, request(schema_format(), stream)).await;
            let mut want: Value = serde_json::from_str(&plain(stream)).unwrap();
            want["messages"][0]["content"] = json!(prompt);
            assert_eq!(up.raw(), want.to_string(), "{setting}");
        }
    }
}
