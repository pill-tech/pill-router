//! Protocol translation, thinking + signature preservation, same-dialect passthrough.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use pill_router_core::signatures::{SignatureNamespace, signature_key};
use serde_json::{Value, json};

fn route(provider_id: &str, dialect: &str, base: &str, model: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "{provider_id}"
        dialect = "{dialect}"
        base_url = "{base}"

        [[models]]
        model = "{model}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["{provider_id}"] }}
        "#
    )
}

fn mock(
    path: &'static str,
    rec: Recorder,
    reply: impl Fn() -> axum::response::Response + Clone + Send + Sync + 'static,
) -> Router {
    Router::new().route(
        path,
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            let reply = reply.clone();
            async move {
                rec.record(&h, &b);
                reply()
            }
        }),
    )
}

#[tokio::test]
async fn same_dialect_passthrough_is_byte_exact() {
    let rec = Recorder::default();
    // Unusual spacing and an unknown event type must survive untouched.
    let upstream = format!(
        "{}event: vendor_extension\ndata: {{\"x\":   1}}\n\n",
        anthropic_text_sse("exact bytes")
    );
    let up = upstream.clone();
    let base = spawn(mock("/v1/messages", rec.clone(), move || sse(up.clone()))).await;
    let h = Harness::new(&route("p", "anthropic_messages", &base, "claude-opus-5-5"));
    let (status, _, body) = h
        .post_with(
            "/v1/messages",
            json!({"model": "claude-opus-5-5", "max_tokens": 9, "stream": true, "metadata": {"user_id": "u-1"},
                   "messages": [{"role": "user", "content": "hi"}]}),
            &[("anthropic-beta", "context-management-2025-06-27")],
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(body.as_ref(), upstream.as_bytes());
    // unknown fields and betas forwarded on the passthrough path
    assert_eq!(rec.last_body()["metadata"]["user_id"], "u-1");
    assert_eq!(
        rec.last_headers()["anthropic-beta"],
        "context-management-2025-06-27"
    );
}

#[tokio::test]
async fn anthropic_client_to_openai_chat_upstream_with_thinking_and_tools() {
    let rec = Recorder::default();
    let chunks = [
        json!({"id": "c1", "model": "gpt-6", "choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "Let me think."}}]}),
        json!({"id": "c1", "choices": [{"index": 0, "delta": {"content": "Calling a tool."}}]}),
        json!({"id": "c1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": ""}}]}}]}),
        json!({"id": "c1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{\"city\":\"Paris\"}"}}]}}]}),
        json!({"id": "c1", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        json!({"id": "c1", "choices": [], "usage": {"prompt_tokens": 120, "completion_tokens": 20, "prompt_tokens_details": {"cached_tokens": 100}, "completion_tokens_details": {"reasoning_tokens": 8}}}),
    ];
    let mut body = String::new();
    for c in &chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    let base = spawn(mock("/v1/chat/completions", rec.clone(), move || {
        sse(body.clone())
    }))
    .await;
    let h = Harness::new(&route(
        "oa",
        "openai_chat",
        &format!("{base}/v1"),
        "gpt-6-astra",
    ));
    let (status, _, out) = h
        .post(
            "/v1/messages",
            json!({
                "model": "gpt-6-astra", "max_tokens": 100, "stream": true,
                "system": "be brief",
                "tools": [{"name": "get_weather", "description": "weather", "input_schema": {"type": "object"}}],
                "messages": [
                    {"role": "user", "content": "weather?"},
                    {"role": "assistant", "content": [{"type": "tool_use", "id": "t0", "name": "get_weather", "input": {"city": "Rome"}}]},
                    {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t0", "content": "sunny"}]}
                ]
            }),
        )
        .await;
    assert_eq!(status, 200);
    // Upstream got a proper chat request.
    let up = rec.last_body();
    assert_eq!(
        up["messages"][0],
        json!({"role": "system", "content": "be brief"})
    );
    assert_eq!(
        up["messages"][2]["tool_calls"][0]["function"]["name"],
        "get_weather"
    );
    assert_eq!(
        up["messages"][3],
        json!({"role": "tool", "tool_call_id": "t0", "content": "sunny"})
    );
    assert_eq!(up["tools"][0]["function"]["name"], "get_weather");
    assert_eq!(up["stream_options"]["include_usage"], true);

    // Client got a well-formed Anthropic stream.
    let fr = frames(&out);
    let names: Vec<String> = fr.iter().filter_map(|(e, _)| e.clone()).collect();
    assert_eq!(names.first().map(String::as_str), Some("message_start"));
    assert_eq!(names.last().map(String::as_str), Some("message_stop"));
    let deltas: Vec<&Value> = fr
        .iter()
        .filter(|(e, _)| e.as_deref() == Some("content_block_delta"))
        .map(|(_, v)| v)
        .collect();
    assert!(
        deltas
            .iter()
            .any(|d| d["delta"]["thinking"] == "Let me think.")
    );
    assert!(
        deltas
            .iter()
            .any(|d| d["delta"]["text"] == "Calling a tool.")
    );
    assert!(
        deltas
            .iter()
            .any(|d| d["delta"]["partial_json"] == "{\"city\":\"Paris\"}")
    );
    let tool_start = fr
        .iter()
        .find(|(e, v)| {
            e.as_deref() == Some("content_block_start") && v["content_block"]["type"] == "tool_use"
        })
        .unwrap();
    assert_eq!(tool_start.1["content_block"]["id"], "call_1");
    let md = fr
        .iter()
        .find(|(e, _)| e.as_deref() == Some("message_delta"))
        .unwrap();
    assert_eq!(md.1["delta"]["stop_reason"], "tool_use");
    assert_eq!(md.1["usage"]["cache_read_input_tokens"], 100);
    assert_eq!(md.1["usage"]["input_tokens"], 20);
}

#[tokio::test]
async fn openai_chat_client_to_anthropic_upstream_captures_signature() {
    let rec = Recorder::default();
    let up = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":5}}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Deep thought.\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"claude-sig-1\"}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"42\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":9}}\n\n";
    let base = spawn(mock("/v1/messages", rec.clone(), move || sse(up))).await;
    let h = Harness::new(&route("an", "anthropic_messages", &base, "claude-opus-5-5"));
    let (status, _, out) = h
        .post(
            "/v1/chat/completions",
            json!({"model": "claude-opus-5-5", "stream": true, "reasoning_effort": "high",
                   "messages": [{"role": "system", "content": "sys"}, {"role": "user", "content": "q"}]}),
        )
        .await;
    assert_eq!(status, 200);
    let upb = rec.last_body();
    assert_eq!(upb["system"], "sys");
    // Claude 5.5 takes adaptive thinking with an effort, never a budget.
    assert_eq!(upb["thinking"], json!({"type": "adaptive"}), "{upb}");
    assert_eq!(upb["output_config"], json!({"effort": "high"}), "{upb}");
    // No client cap: the model default.
    assert_eq!(upb["max_tokens"], 32000);
    let fr = frames(&out);
    let reasoning: String = fr
        .iter()
        .filter_map(|(_, v)| v["choices"][0]["delta"]["reasoning_content"].as_str())
        .collect();
    let text: String = fr
        .iter()
        .filter_map(|(_, v)| v["choices"][0]["delta"]["content"].as_str())
        .collect();
    assert_eq!((reasoning.as_str(), text.as_str()), ("Deep thought.", "42"));
    // signature captured for the claude family, keyed by the thinking text
    let key = signature_key("Deep thought.");
    assert_eq!(
        h.state
            .signatures
            .lookup(SignatureNamespace::Captured, "claude-sonnet-5-5", &key)
            .unwrap()
            .as_deref(),
        Some("claude-sig-1")
    );
    assert!(
        h.state
            .signatures
            .lookup(SignatureNamespace::Captured, "gemini-4-neon", &key)
            .unwrap()
            .is_none()
    );

    // Next turn from the chat client carries reasoning_content without a signature:
    // the stored claude signature is injected for the claude upstream.
    let (status, _, _) = h
        .post(
            "/v1/chat/completions",
            json!({"model": "claude-opus-5-5", "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "reasoning_content": "Deep thought.", "content": "42"},
                {"role": "user", "content": "and?"}
            ]}),
        )
        .await;
    assert_eq!(status, 200);
    let upb = rec.last_body();
    assert_eq!(
        upb["messages"][1]["content"][0],
        json!({"type": "thinking", "thinking": "Deep thought.", "signature": "claude-sig-1"})
    );
}

/// The Responses twin of
/// `openai_chat_client_to_anthropic_upstream_captures_signature`: a
/// Responses client replays the router's own output (a reasoning item by
/// `id`, no `encrypted_content`) on the next turn. It is no conversation
/// state: the Anthropic upstream gets it as thinking with the captured
/// signature restored by its text.
#[tokio::test]
async fn a_responses_client_replays_reasoning_by_id_to_an_anthropic_upstream() {
    let rec = Recorder::default();
    let up = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":5}}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Deep thought.\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"s9\"}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"42\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":9}}\n\n";
    let base = spawn(mock("/v1/messages", rec.clone(), move || sse(up))).await;
    let h = Harness::new(&route("an", "anthropic_messages", &base, "claude-opus-5-5"));
    let (status, _, out) = h
        .post(
            "/v1/responses",
            json!({"model": "claude-opus-5-5", "input": "q", "reasoning": {"effort": "high"}}),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    let v: Value = serde_json::from_slice(&out).unwrap();
    let output = v["output"].as_array().unwrap().clone();
    let reasoning = output
        .iter()
        .find(|it| it["type"] == "reasoning")
        .unwrap_or_else(|| panic!("{v}"));
    assert!(reasoning["id"].is_string(), "{reasoning}");
    assert!(reasoning.get("encrypted_content").is_none(), "{reasoning}");
    assert_eq!(
        reasoning["summary"][0]["text"], "Deep thought.",
        "{reasoning}"
    );

    // Turn 2 resends the output as input.
    let mut input = vec![json!({"role": "user", "content": "q"})];
    input.extend(output);
    input.push(json!({"role": "user", "content": "and?"}));
    let (status, _, out) = h
        .post(
            "/v1/responses",
            json!({"model": "claude-opus-5-5", "input": input, "reasoning": {"effort": "high"}}),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    assert_eq!(rec.count(), 2);
    let upb = rec.last_body();
    let thinking = json!({"type": "thinking", "thinking": "Deep thought.", "signature": "s9"});
    let msgs = upb["messages"].as_array().unwrap();
    assert!(
        msgs.iter()
            .filter(|m| m["role"] == "assistant")
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .any(|p| *p == thinking),
        "{upb}"
    );
}

#[tokio::test]
async fn signatures_never_cross_claude_and_gemini() {
    let rec = Recorder::default();
    let gem_reply = json!({"candidates": [{"content": {"role": "model", "parts": [
        {"text": "Gemini ponders.", "thought": true, "thoughtSignature": "gem-sig-7"},
        {"text": "answer"}
    ]}, "finishReason": "STOP"}], "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 2, "thoughtsTokenCount": 3}});
    let base = spawn(mock(
        "/v1beta/models/gemini-4-neon:generateContent",
        rec.clone(),
        move || json_resp(200, gem_reply.clone()),
    ))
    .await;
    let h = Harness::new(&route("gm", "gemini_native", &base, "gemini-4-neon"));
    h.add_key("gm", "gk-test-key-123456");

    // Anthropic client replays a *Claude*-signed thinking block to a Gemini route.
    let (status, _, out) = h
        .post(
            "/v1/messages",
            json!({"model": "gemini-4-neon", "max_tokens": 50, "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Claude pondered.", "signature": "claude-sig-xyz"},
                    {"type": "text", "text": "prev"}
                ]},
                {"role": "user", "content": "go on"}
            ]}),
        )
        .await;
    assert_eq!(status, 200);
    let upstream = rec.last_body().to_string();
    assert!(
        !upstream.contains("claude-sig-xyz"),
        "claude signature leaked to gemini: {upstream}"
    );
    assert!(!upstream.contains("Claude pondered."));
    assert_eq!(rec.last_headers()["x-goog-api-key"], "gk-test-key-123456");
    // Anthropic-shaped non-stream reply assembled from Gemini output.
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["content"][0]["type"], "thinking");
    // The Gemini signature is never handed to an Anthropic client (a Claude
    // upstream would reject it if the client replayed it).
    assert!(
        !String::from_utf8_lossy(&out).contains("gem-sig-7"),
        "gemini signature leaked to an anthropic client"
    );
    assert_eq!(v["content"][1]["text"], "answer");
    assert_eq!(v["usage"]["output_tokens"], 5);

    // The Gemini signature was captured for the gemini family only.
    let key = signature_key("Gemini ponders.");
    assert_eq!(
        h.state
            .signatures
            .lookup(SignatureNamespace::Captured, "gemini-4-neon", &key)
            .unwrap()
            .as_deref(),
        Some("gem-sig-7")
    );
    assert!(
        h.state
            .signatures
            .lookup(SignatureNamespace::Captured, "claude-opus-5-5", &key)
            .unwrap()
            .is_none()
    );

    // Replay through a chat client (no signature in the wire format): injected for gemini.
    let (status, _, _) = h
        .post(
            "/v1/chat/completions",
            json!({"model": "gemini-4-neon", "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "reasoning_content": "Gemini ponders.", "content": "answer"},
                {"role": "user", "content": "more"}
            ]}),
        )
        .await;
    assert_eq!(status, 200);
    let parts = &rec.last_body()["contents"][1]["parts"];
    assert_eq!(
        parts[0],
        json!({"text": "Gemini ponders.", "thought": true, "thoughtSignature": "gem-sig-7"})
    );

    // Next turn: the client replays the (unsigned) Gemini thinking; the router
    // re-injects the captured Gemini signature for the Gemini upstream.
    let (status, _, _) = h
        .post(
            "/v1/messages",
            json!({"model": "gemini-4-neon", "max_tokens": 50, "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Gemini ponders."},
                    {"type": "text", "text": "answer"}
                ]},
                {"role": "user", "content": "more"}
            ]}),
        )
        .await;
    assert_eq!(status, 200);
    let parts = rec.last_body()["contents"][1]["parts"].clone();
    assert_eq!(
        parts[0],
        json!({"text": "Gemini ponders.", "thought": true, "thoughtSignature": "gem-sig-7"})
    );
}

#[tokio::test]
async fn private_requests_use_private_signature_namespace() {
    let rec = Recorder::default();
    let up = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"secret plan\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"priv-sig\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n";
    let base = spawn(mock("/v1/messages", rec.clone(), move || sse(up))).await;
    let h = Harness::new(&route("an", "anthropic_messages", &base, "claude-opus-5-5"));
    let (status, _, _) = h
        .post_with(
            "/v1/chat/completions",
            json!({"model": "claude-opus-5-5", "stream": true, "messages": [{"role": "user", "content": "x"}]}),
            &[("x-pill-private", "1")],
        )
        .await;
    assert_eq!(status, 200);
    let key = signature_key("secret plan");
    assert!(
        h.state
            .signatures
            .lookup(SignatureNamespace::Captured, "claude-opus-5-5", &key)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        h.state
            .signatures
            .lookup(SignatureNamespace::Private, "claude-opus-5-5", &key)
            .unwrap()
            .as_deref(),
        Some("priv-sig")
    );
    assert!(h.db.get_signature("claude", &key).unwrap().is_none());
}

#[tokio::test]
async fn responses_client_to_anthropic_upstream_non_stream() {
    let rec = Recorder::default();
    let reply = json!({"id": "msg_9", "type": "message", "content": [
        {"type": "thinking", "thinking": "hmm", "signature": "s9"},
        {"type": "text", "text": "done"},
        {"type": "tool_use", "id": "tu_1", "name": "run", "input": {"cmd": "ls"}}
    ], "stop_reason": "tool_use", "usage": {"input_tokens": 7, "output_tokens": 3, "cache_creation_input_tokens": 50}});
    let base = spawn(mock("/v1/messages", rec.clone(), move || {
        json_resp(200, reply.clone())
    }))
    .await;
    let h = Harness::new(&route("an", "anthropic_messages", &base, "claude-opus-5-5"));
    let (status, _, out) = h
        .post(
            "/v1/responses",
            json!({"model": "claude-opus-5-5", "instructions": "sys", "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "list"}]},
                {"type": "function_call", "call_id": "c0", "name": "run", "arguments": "{\"cmd\":\"pwd\"}"},
                {"type": "function_call_output", "call_id": "c0", "output": "/home"}
            ]}),
        )
        .await;
    assert_eq!(status, 200);
    let upb = rec.last_body();
    assert_eq!(upb["system"], "sys");
    assert_eq!(upb["messages"][1]["content"][0]["type"], "tool_use");
    assert_eq!(upb["messages"][2]["content"][0]["type"], "tool_result");
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["object"], "response");
    let types: Vec<&str> = v["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, vec!["reasoning", "message", "function_call"]);
    // A Claude signature is not OpenAI `encrypted_content`: never shown to a
    // Responses client (it stays server-side for the next Claude turn).
    assert!(v["output"][0].get("encrypted_content").is_none());
    assert_eq!(v["output"][0]["summary"][0]["text"], "hmm");
    assert_eq!(v["output"][2]["call_id"], "tu_1");
    assert_eq!(v["usage"]["input_tokens"], 57);
}

/// How a mock Anthropic upstream answers.
#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Sse,
    /// A gateway that ignores `stream: true` and answers JSON.
    Json,
}

/// The upstream body of a request to `path` translated to an Anthropic
/// upstream serving `model`, after checking the client got a 200 in its own
/// mode: SSE when it streamed, assembled JSON otherwise.
async fn to_anthropic(path: &str, model: &str, extra: Value, reply: Reply) -> Value {
    let streaming = extra.get("stream") == Some(&json!(true));
    let rec = Recorder::default();
    let json_reply = json!({"id": "msg_1", "type": "message", "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}});
    let base = spawn(mock("/v1/messages", rec.clone(), move || match reply {
        Reply::Sse => sse(anthropic_text_sse("ok")),
        Reply::Json => json_resp(200, json_reply.clone()),
    }))
    .await;
    let h = Harness::new(&route("an", "anthropic_messages", &base, model));
    let mut body = if path == "/v1/responses" {
        json!({"model": model, "input": "hi"})
    } else {
        json!({"model": model, "messages": [{"role": "user", "content": "hi"}]})
    };
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    let (status, hdrs, out) = h.post(path, body).await;
    let text = String::from_utf8_lossy(&out);
    assert_eq!(status, 200, "{text}");
    let ctype = hdrs
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if streaming {
        assert!(ctype.starts_with("text/event-stream"), "{ctype}");
    } else {
        assert!(ctype.starts_with("application/json"), "{ctype}: {text}");
        let v: Value = serde_json::from_slice(&out).expect("assembled JSON");
        let answer = if path == "/v1/responses" {
            v["output"][0]["content"][0]["text"].clone()
        } else {
            v["choices"][0]["message"]["content"].clone()
        };
        assert_eq!(answer, "ok", "{v}");
    }
    let upb = rec.last_body();
    // Translated Anthropic requests always stream upstream.
    assert_eq!(upb["stream"], json!(true), "{upb}");
    upb
}

/// `(max_tokens, thinking, output_config)` of a Responses request translated
/// to an Anthropic upstream serving `model`.
async fn responses_to_anthropic(model: &str, extra: Value) -> (Value, Value, Value) {
    let upb = to_anthropic("/v1/responses", model, extra, Reply::Sse).await;
    (
        upb["max_tokens"].clone(),
        upb.get("thinking").cloned().unwrap_or(Value::Null),
        upb.get("output_config").cloned().unwrap_or(Value::Null),
    )
}

fn enabled(budget: u64) -> Value {
    json!({"type": "enabled", "budget_tokens": budget})
}

fn adaptive_effort(effort: &str) -> (Value, Value) {
    (json!({"type": "adaptive"}), json!({ "effort": effort }))
}

#[tokio::test]
async fn responses_client_without_max_output_tokens_gets_model_default() {
    // Streaming or not, the request streams upstream, so the default follows
    // the model (no non-streaming ceiling).
    for flag in [json!({"stream": true}), json!({"stream": false}), json!({})] {
        let with = |effort: &str| {
            let mut v = flag.clone();
            v["reasoning"] = json!({ "effort": effort });
            v
        };
        let got = responses_to_anthropic("claude-opus-5-5", flag.clone()).await;
        assert_eq!(got, (json!(32000), Value::Null, Value::Null), "{flag}");

        // Claude 5.5: adaptive thinking with an effort.
        let (m, t, oc) = responses_to_anthropic("claude-opus-5-5", with("high")).await;
        assert_eq!(
            (m, (t, oc)),
            (json!(32000), adaptive_effort("high")),
            "{flag}"
        );
        // A 128K-output model gives `xhigh` 64K.
        let (m, t, oc) = responses_to_anthropic("claude-opus-5-5", with("xhigh")).await;
        assert_eq!(
            (m, (t, oc)),
            (json!(64000), adaptive_effort("xhigh")),
            "{flag}"
        );
        let (m, t, oc) = responses_to_anthropic("claude-opus-5-5", with("minimal")).await;
        assert_eq!(
            (m, (t, oc)),
            (json!(32000), adaptive_effort("low")),
            "{flag}"
        );

        // Claude 4.5: a thinking budget, with room above it.
        let got = responses_to_anthropic("claude-sonnet-4-5", with("high")).await;
        assert_eq!(got, (json!(32000), enabled(16000), Value::Null), "{flag}");
        let got = responses_to_anthropic("claude-sonnet-4-5", with("xhigh")).await;
        assert_eq!(got, (json!(40192), enabled(32000), Value::Null), "{flag}");

        // Opus 4.1 tops out at 32K output: the budget is lowered to fit.
        let got = responses_to_anthropic("claude-opus-4-1", with("xhigh")).await;
        assert_eq!(got, (json!(32000), enabled(30976), Value::Null), "{flag}");
    }
}

#[tokio::test]
async fn chat_client_reasoning_reaches_each_claude_generation_in_its_shape() {
    for flag in [json!({"stream": true}), json!({"stream": false}), json!({})] {
        let mut req = flag.clone();
        req["reasoning_effort"] = json!("high");
        let upb = to_anthropic(
            "/v1/chat/completions",
            "claude-opus-5-5",
            req.clone(),
            Reply::Sse,
        )
        .await;
        assert_eq!(upb["thinking"], json!({"type": "adaptive"}), "{upb}");
        assert_eq!(upb["output_config"], json!({"effort": "high"}), "{upb}");
        assert!(upb.pointer("/thinking/budget_tokens").is_none(), "{upb}");
        assert_eq!(upb["max_tokens"], 32000);

        let upb = to_anthropic(
            "/v1/chat/completions",
            "claude-sonnet-4-5",
            req.clone(),
            Reply::Sse,
        )
        .await;
        assert_eq!(upb["thinking"], enabled(16000), "{upb}");
        assert!(upb.get("output_config").is_none(), "{upb}");
        assert_eq!(upb["max_tokens"], 32000);

        // `none` turns thinking off where leaving it out does ...
        req["reasoning_effort"] = json!("none");
        for model in ["claude-opus-4-7", "claude-opus-4-6", "claude-sonnet-4-5"] {
            let upb = to_anthropic("/v1/chat/completions", model, req.clone(), Reply::Sse).await;
            assert!(upb.get("thinking").is_none(), "{model}: {upb}");
            assert!(upb.get("output_config").is_none(), "{model}: {upb}");
        }
        // ... and down to the lowest effort on models that think by default.
        for model in [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-mythos-preview",
            "claude-fable",
        ] {
            let upb = to_anthropic("/v1/chat/completions", model, req.clone(), Reply::Sse).await;
            assert!(upb.get("thinking").is_none(), "{model}: {upb}");
            assert_eq!(
                upb["output_config"],
                json!({"effort": "low"}),
                "{model}: {upb}"
            );
            assert_eq!(upb["max_tokens"], 32000, "{model}");
        }
    }
}

#[tokio::test]
async fn a_gateway_that_answers_json_to_a_stream_request_still_serves_every_client() {
    for path in ["/v1/chat/completions", "/v1/responses"] {
        for flag in [json!({"stream": true}), json!({"stream": false}), json!({})] {
            let upb = to_anthropic(path, "glm-5", flag.clone(), Reply::Json).await;
            assert_eq!(upb["max_tokens"], 8192, "{path} {flag}");
        }
    }
}

#[tokio::test]
async fn responses_client_max_output_tokens_is_kept_verbatim() {
    for flag in [json!({"stream": true}), json!({})] {
        let with = |extra: Value| {
            let mut v = flag.clone();
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            v
        };
        let got = responses_to_anthropic(
            "claude-opus-5-5",
            with(json!({"max_output_tokens": 50000, "reasoning": {"effort": "high"}})),
        )
        .await;
        let (t, oc) = adaptive_effort("high");
        assert_eq!(got, (json!(50000), t, oc), "{flag}");

        let got = responses_to_anthropic(
            "claude-sonnet-4-5",
            with(json!({"max_output_tokens": 50000, "reasoning": {"effort": "high"}})),
        )
        .await;
        assert_eq!(got, (json!(50000), enabled(16000), Value::Null), "{flag}");

        let got = responses_to_anthropic(
            "claude-opus-5-5",
            with(json!({"max_output_tokens": 100000})),
        )
        .await;
        assert_eq!(got, (json!(100000), Value::Null, Value::Null), "{flag}");
    }
}

#[tokio::test]
async fn cross_family_tool_loop_survives_thinking_signature_stripping() {
    // Claude target: the replayed tool-calling turn came from another family,
    // so its thinking is stripped; extended thinking would be turned off, but
    // Claude 5.5 thinks anyway, so its thinking and effort are sent as asked.
    let rec = Recorder::default();
    let reply = json!({"id": "msg_1", "type": "message", "content": [
        {"type": "text", "text": "done"}
    ], "stop_reason": "end_turn", "usage": {"input_tokens": 5, "output_tokens": 1}});
    let base = spawn(mock("/v1/messages", rec.clone(), move || {
        json_resp(200, reply.clone())
    }))
    .await;
    let h = Harness::new(&route("an", "anthropic_messages", &base, "claude-opus-5-5"));
    let (status, _, _) = h
        .post(
            "/v1/chat/completions",
            json!({"model": "claude-opus-5-5", "reasoning_effort": "high", "messages": [
                {"role": "user", "content": "list"},
                {"role": "assistant", "reasoning_content": "other family plan", "content": null,
                 "tool_calls": [{"id": "c1", "type": "function",
                                 "function": {"name": "run", "arguments": "{\"cmd\":\"ls\"}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "a.txt"}
            ]}),
        )
        .await;
    assert_eq!(status, 200);
    let upb = rec.last_body();
    assert_eq!(upb["thinking"], json!({"type": "adaptive"}), "{upb}");
    assert_eq!(upb["output_config"], json!({"effort": "high"}), "{upb}");
    assert_eq!(upb["messages"][1]["content"][0]["type"], "tool_use");

    // Gemini target: a Claude-produced tool call has no Gemini signature, so
    // the documented placeholder is attached to the functionCall part.
    let rec = Recorder::default();
    let gem_reply = json!({"candidates": [{"content": {"role": "model", "parts": [
        {"text": "ok"}
    ]}, "finishReason": "STOP"}]});
    let base = spawn(mock(
        "/v1beta/models/gemini-4-neon:generateContent",
        rec.clone(),
        move || json_resp(200, gem_reply.clone()),
    ))
    .await;
    let h = Harness::new(&route("gm", "gemini_native", &base, "gemini-4-neon"));
    h.add_key("gm", "gk-test-key-123456");
    let (status, _, _) = h
        .post(
            "/v1/messages",
            json!({"model": "gemini-4-neon", "max_tokens": 50, "messages": [
                {"role": "user", "content": "list"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Claude plan.", "signature": "claude-sig-1"},
                    {"type": "tool_use", "id": "tu_1", "name": "run", "input": {"cmd": "ls"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": "a.txt"}
                ]}
            ]}),
        )
        .await;
    assert_eq!(status, 200);
    let upb = rec.last_body();
    assert!(!upb.to_string().contains("claude-sig-1"), "{upb}");
    let call = upb["contents"][1]["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p.get("functionCall").is_some())
        .cloned()
        .unwrap();
    assert_eq!(call["functionCall"]["name"], "run");
    assert_eq!(call["thoughtSignature"], "skip_thought_signature_validator");
}

#[tokio::test]
async fn data_urls_with_no_media_type_are_typed_or_refused_before_any_upstream() {
    use base64::Engine;
    let rec = Recorder::default();
    let base = spawn(mock("/v1/messages", rec.clone(), || {
        sse(anthropic_text_sse("a png"))
    }))
    .await;
    let h = Harness::new(&route("an", "anthropic_messages", &base, "claude-opus-5-5"));
    let ask = |url: String| {
        json!({"model": "claude-opus-5-5", "messages": [{"role": "user", "content": [
            {"type": "text", "text": "what is this"},
            {"type": "image_url", "image_url": {"url": url}}
        ]}]})
    };

    // PNG bytes with no media type: the upstream gets `image/png`.
    let png = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR");
    let (status, _, out) = h
        .post("/v1/chat/completions", ask(format!("data:;base64,{png}")))
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    let img = &rec.last_body()["messages"][0]["content"][1];
    assert_eq!(img["source"]["media_type"], "image/png", "{img}");

    // Bytes of no known type: a clear 400 from the router, and no upstream call.
    let before = rec.count();
    let (status, _, out) = h
        .post("/v1/chat/completions", ask("data:;base64,AAAA".into()))
        .await;
    assert_eq!(status, 400);
    assert!(
        String::from_utf8_lossy(&out).contains("image data URL has no media type"),
        "{}",
        String::from_utf8_lossy(&out)
    );
    assert_eq!(rec.count(), before, "nothing reached the upstream");
}

#[tokio::test]
async fn a_data_url_with_no_payload_is_refused_before_any_upstream() {
    let rec = Recorder::default();
    let base = spawn(mock("/v1/messages", rec.clone(), || {
        sse(anthropic_text_sse("never"))
    }))
    .await;
    let h = Harness::new(&route("an", "anthropic_messages", &base, "claude-opus-5-5"));
    for url in ["data:image/png;base64", " DATA:image/png;base64 "] {
        let (status, _, out) = h
            .post(
                "/v1/chat/completions",
                json!({"model": "claude-opus-5-5", "messages": [{"role": "user", "content": [
                    {"type": "text", "text": "what is this"},
                    {"type": "image_url", "image_url": {"url": url}}
                ]}]}),
            )
            .await;
        assert_eq!(status, 400, "{url:?}: {}", String::from_utf8_lossy(&out));
        assert!(
            String::from_utf8_lossy(&out).contains("image data URL has no data"),
            "{}",
            String::from_utf8_lossy(&out)
        );
    }
    assert_eq!(rec.count(), 0, "nothing reached the upstream");
}

/// An API route `canonical-api-secret` (alias `public-api-alias`) on an
/// Anthropic upstream that names its own model `upstream-model-id`.
async fn alias_route(reply: Reply) -> Harness {
    let json_reply = json!({"id": "msg_1", "type": "message", "model": "upstream-model-id",
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}});
    let sse_reply =
        anthropic_text_sse("ok").replace("\"model\":\"up\"", "\"model\":\"upstream-model-id\"");
    assert!(sse_reply.contains("upstream-model-id"));
    let base = spawn(mock(
        "/v1/messages",
        Recorder::default(),
        move || match reply {
            Reply::Sse => sse(sse_reply.clone()),
            Reply::Json => json_resp(200, json_reply.clone()),
        },
    ))
    .await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{base}"

        [[models]]
        model = "canonical-api-secret"
        aliases = ["public-api-alias"]
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["an"] }}
        "#
    );
    Harness::new(&toml)
}

fn assert_only_alias(body: &[u8]) {
    let text = String::from_utf8_lossy(body);
    for hidden in ["canonical-api-secret", "upstream-model-id"] {
        assert!(!text.contains(hidden), "leaked `{hidden}`: {text}");
    }
}

#[tokio::test]
async fn translated_reply_names_the_alias_the_client_asked_for() {
    for reply in [Reply::Json, Reply::Sse] {
        let h = alias_route(reply).await;
        let (status, _, out) = h
            .post(
                "/v1/chat/completions",
                json!({"model": "public-api-alias", "messages": [{"role": "user", "content": "hi"}]}),
            )
            .await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["model"], "public-api-alias", "{v}");
        assert_eq!(v["choices"][0]["message"]["content"], "ok");
        assert_only_alias(&out);
    }
}

#[tokio::test]
async fn streamed_translated_reply_names_the_alias_the_client_asked_for() {
    for reply in [Reply::Sse, Reply::Json] {
        let h = alias_route(reply).await;
        let (status, _, out) = h
            .post(
                "/v1/chat/completions",
                json!({"model": "public-api-alias", "stream": true,
                       "messages": [{"role": "user", "content": "hi"}]}),
            )
            .await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
        let chunks: Vec<Value> = frames(&out)
            .into_iter()
            .map(|(_, v)| v)
            .filter(|v| v.is_object())
            .collect();
        assert!(!chunks.is_empty(), "{}", String::from_utf8_lossy(&out));
        for c in &chunks {
            assert_eq!(c["model"], "public-api-alias", "{c}");
        }
        assert_only_alias(&out);
    }
}
