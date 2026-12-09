//! OpenAI Chat upstreams with a per-message tool-call cap get oversized
//! assistant turns split (translated and passthrough requests alike), and a
//! Chat `finish_reason: "length"` reaches Responses clients as `incomplete`
//! with `incomplete_details.reason == "max_output_tokens"`.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use serde_json::{Value, json};

const MODEL: &str = "gpt-6-split";

fn route(base: &str, cap: Option<usize>) -> String {
    let transforms = cap
        .map(|c| format!("[api_providers.transforms]\nmax_tool_calls_per_message = {c}\n"))
        .unwrap_or_default();
    format!(
        r#"
[[api_providers]]
id = "oa"
dialect = "openai_chat"
base_url = "{base}/v1"
{transforms}
[[models]]
model = "{MODEL}"
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["oa"] }}
"#
    )
}

/// A Chat upstream answering `text` with `finish`, as SSE when the request
/// streams and as JSON otherwise.
async fn upstream(rec: Recorder, text: &'static str, finish: &'static str) -> String {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                let req: Value = serde_json::from_slice(&b).unwrap();
                if req["stream"] == true {
                    let chunks = [
                        json!({"id": "c1", "model": "up", "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}}]}),
                        json!({"id": "c1", "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}),
                        json!({"id": "c1", "choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
                    ];
                    let mut body = String::new();
                    for c in &chunks {
                        body.push_str(&format!("data: {c}\n\n"));
                    }
                    body.push_str("data: [DONE]\n\n");
                    sse(body)
                } else {
                    json_resp(
                        200,
                        json!({"id": "c1", "object": "chat.completion", "model": "up",
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": text},
                                "finish_reason": finish}],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
                    )
                }
            }
        }),
    );
    spawn(app).await
}

fn call_ids(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("call_{i}")).collect()
}

/// Sizes of every assistant `tool_calls` array in an upstream Chat body,
/// after checking each run of tool results answers exactly the calls of the
/// assistant message before it.
fn tool_call_sizes(up: &Value) -> Vec<usize> {
    let mut sizes = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for m in up["messages"].as_array().unwrap() {
        if m["role"] == "tool" {
            let id = m["tool_call_id"].as_str().unwrap();
            let pos = pending
                .iter()
                .position(|p| p == id)
                .unwrap_or_else(|| panic!("tool result {id} answers no pending call"));
            pending.remove(pos);
            continue;
        }
        assert!(pending.is_empty(), "unanswered {pending:?} before {m}");
        if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
            sizes.push(calls.len());
            pending = calls
                .iter()
                .map(|c| c["id"].as_str().unwrap().to_string())
                .collect();
        }
    }
    assert!(pending.is_empty(), "unanswered {pending:?} at the end");
    sizes
}

fn responses_replay(n: usize) -> Value {
    let ids = call_ids(n);
    let mut input = vec![json!({"type": "message", "role": "user", "content": "run them all"})];
    for id in &ids {
        input.push(
            json!({"type": "function_call", "call_id": id, "name": "probe", "arguments": "{}"}),
        );
    }
    for id in &ids {
        input.push(
            json!({"type": "function_call_output", "call_id": id, "output": format!("ok {id}")}),
        );
    }
    input.push(json!({"type": "message", "role": "user", "content": "now summarise"}));
    json!({"model": MODEL, "stream": false, "input": input,
        "tools": [{"type": "function", "name": "probe", "parameters": {"type": "object"}}]})
}

#[tokio::test]
async fn responses_replay_of_40_calls_is_split_32_plus_8_upstream() {
    let rec = Recorder::default();
    let base = upstream(rec.clone(), "done", "stop").await;
    let h = Harness::new(&route(&base, Some(32)));
    let (status, _, out) = h.post("/v1/responses", responses_replay(40)).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    let up = rec.last_body();
    assert_eq!(tool_call_sizes(&up), [32, 8]);
    let msgs = up["messages"].as_array().unwrap();
    assert_eq!(msgs.iter().filter(|m| m["role"] == "tool").count(), 40);
    assert_eq!(msgs.last().unwrap()["content"], "now summarise");
    let resp: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(resp["status"], "completed");
    assert!(resp.get("incomplete_details").is_none());
}

#[tokio::test]
async fn without_a_cap_the_assistant_turn_is_sent_whole() {
    let rec = Recorder::default();
    let base = upstream(rec.clone(), "done", "stop").await;
    let h = Harness::new(&route(&base, None));
    let (status, _, _) = h.post("/v1/responses", responses_replay(40)).await;
    assert_eq!(status, 200);
    assert_eq!(tool_call_sizes(&rec.last_body()), [40]);
}

#[tokio::test]
async fn chat_passthrough_is_split_too() {
    let rec = Recorder::default();
    let base = upstream(rec.clone(), "done", "stop").await;
    let h = Harness::new(&route(&base, Some(32)));
    let ids = call_ids(69);
    let mut messages = vec![json!({"role": "user", "content": "go"})];
    messages.push(json!({"role": "assistant", "content": "working",
        "tool_calls": ids.iter().map(|id| json!({"id": id, "type": "function",
            "function": {"name": "probe", "arguments": "{}"}})).collect::<Vec<_>>()}));
    // Results out of order: they still land after their own chunk.
    for id in ids.iter().rev() {
        messages.push(json!({"role": "tool", "tool_call_id": id, "content": "ok"}));
    }
    messages.push(json!({"role": "user", "content": "next"}));
    let (status, _, out) = h
        .post(
            "/v1/chat/completions",
            json!({"model": MODEL, "stream": false, "messages": messages, "user": "u-1"}),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    let up = rec.last_body();
    assert_eq!(tool_call_sizes(&up), [32, 32, 5]);
    let assistants: Vec<&Value> = up["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .collect();
    assert_eq!(assistants[0]["content"], "working");
    assert_eq!(assistants[1]["content"], "");
    assert_eq!(assistants[2]["content"], "");
    // Other passthrough fields survive.
    assert_eq!(up["user"], "u-1");
}

#[tokio::test]
async fn anthropic_client_to_chat_upstream_is_split() {
    let rec = Recorder::default();
    let base = upstream(rec.clone(), "done", "stop").await;
    let h = Harness::new(&route(&base, Some(32)));
    let ids = call_ids(33);
    let uses: Vec<Value> = ids
        .iter()
        .map(|id| json!({"type": "tool_use", "id": id, "name": "probe", "input": {}}))
        .collect();
    let results: Vec<Value> = ids
        .iter()
        .map(|id| json!({"type": "tool_result", "tool_use_id": id, "content": "ok"}))
        .collect();
    let (status, _, out) = h
        .post(
            "/v1/messages",
            json!({"model": MODEL, "max_tokens": 64,
            "tools": [{"name": "probe", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": "go"},
                {"role": "assistant", "content": uses},
                {"role": "user", "content": results}
            ]}),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    assert_eq!(tool_call_sizes(&rec.last_body()), [32, 1]);
}

#[tokio::test]
async fn chat_length_reaches_responses_client_as_incomplete_json() {
    let rec = Recorder::default();
    let base = upstream(rec.clone(), "partial", "length").await;
    let h = Harness::new(&route(&base, Some(32)));
    let (status, _, out) = h
        .post(
            "/v1/responses",
            json!({"model": MODEL, "stream": false, "input": "write a lot"}),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    let resp: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(resp["status"], "incomplete");
    assert_eq!(
        resp["incomplete_details"],
        json!({"reason": "max_output_tokens"})
    );
}

#[tokio::test]
async fn chat_length_reaches_responses_client_as_incomplete_stream() {
    let rec = Recorder::default();
    let base = upstream(rec.clone(), "partial", "length").await;
    let h = Harness::new(&route(&base, Some(32)));
    let (status, _, out) = h
        .post(
            "/v1/responses",
            json!({"model": MODEL, "stream": true, "input": "write a lot"}),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    let fr = frames(&out);
    let (event, last) = fr.last().unwrap();
    assert_eq!(event.as_deref(), Some("response.incomplete"));
    assert_eq!(last["type"], "response.incomplete");
    assert_eq!(last["response"]["status"], "incomplete");
    assert_eq!(
        last["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    assert!(
        !fr.iter()
            .any(|(e, _)| e.as_deref() == Some("response.completed"))
    );
}

#[tokio::test]
async fn chat_stop_still_completes_the_stream() {
    let rec = Recorder::default();
    let base = upstream(rec.clone(), "all of it", "stop").await;
    let h = Harness::new(&route(&base, Some(32)));
    let (status, _, out) = h
        .post(
            "/v1/responses",
            json!({"model": MODEL, "stream": true, "input": "short"}),
        )
        .await;
    assert_eq!(status, 200);
    let fr = frames(&out);
    let (event, last) = fr.last().unwrap();
    assert_eq!(event.as_deref(), Some("response.completed"));
    assert_eq!(last["response"]["status"], "completed");
    assert!(last["response"].get("incomplete_details").is_none());
}
