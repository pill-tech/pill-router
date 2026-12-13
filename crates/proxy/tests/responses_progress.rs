//! Streaming `/v1/responses` turns whose only output has no neutral
//! translation (custom tool calls, refusals, encrypted-only reasoning) commit
//! as real progress instead of failing over as an empty completion.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use pill_router_core::{OAuthCredential, SubscriptionProvider};
use serde_json::{Value, json};

const MODEL: &str = "gpt-6-astra";

fn ev(v: Value) -> String {
    format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap())
}

fn sse_body(events: Vec<Value>) -> String {
    events.into_iter().map(ev).collect()
}

fn created() -> Value {
    json!({"type": "response.created", "sequence_number": 0, "response": {"id": "resp_up",
        "object": "response", "model": MODEL, "status": "in_progress", "output": []}})
}

fn completed(output: Value) -> Value {
    json!({"type": "response.completed", "response": {"id": "resp_up", "object": "response",
        "model": MODEL, "status": "completed", "output": output,
        "usage": {"input_tokens": 12, "output_tokens": 4}}})
}

/// The upstream turn Codex CLI sees for an `exec` custom tool call with no
/// text or reasoning summary before it.
fn custom_tool_call_events() -> Vec<Value> {
    let done_item = json!({"type": "custom_tool_call", "id": "ctc_1", "call_id": "call_exec_1",
        "name": "exec", "input": "ls -la", "status": "completed"});
    vec![
        created(),
        json!({"type": "response.output_item.added", "output_index": 0,
            "item": {"type": "custom_tool_call", "id": "ctc_1", "call_id": "call_exec_1",
                "name": "exec", "input": "", "status": "in_progress"}}),
        json!({"type": "response.custom_tool_call_input.delta", "item_id": "ctc_1",
            "output_index": 0, "delta": "ls -la"}),
        json!({"type": "response.custom_tool_call_input.done", "item_id": "ctc_1",
            "output_index": 0, "input": "ls -la"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": done_item}),
        completed(json!([done_item])),
    ]
}

/// Encrypted-only reasoning (no summary), then the `exec` custom tool call:
/// what Codex sends when it requests `reasoning.encrypted_content`.
fn encrypted_reasoning_then_exec_events() -> Vec<Value> {
    let reasoning = json!({"type": "reasoning", "id": "rs_1", "summary": [],
        "encrypted_content": "gAAAAB-opaque-reasoning"});
    let mut events = vec![
        created(),
        json!({"type": "response.output_item.added", "output_index": 0,
            "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning}),
    ];
    // Then the custom tool call turn, minus its own `response.created`.
    events.extend(custom_tool_call_events().into_iter().skip(1));
    events
}

fn one_provider(base: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{base}/v1"

        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    )
}

/// A mock `/v1/responses` upstream that always answers with `body` as SSE.
async fn upstream(rec: &Recorder, body: String) -> String {
    let app = Router::new().route(
        "/v1/responses",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let body = body.clone();
                async move {
                    rec.record(&h, &b);
                    sse(body)
                }
            }
        }),
    );
    spawn(app).await
}

fn codex_request() -> Value {
    json!({
        "model": MODEL,
        "stream": true,
        "instructions": "You are a coding agent.",
        "input": [{"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "list the files"}]}],
        "tools": [
            {"type": "custom", "name": "exec", "description": "Run a shell command."},
            {"type": "custom", "name": "apply_patch", "description": "Apply a patch."}
        ],
        "tool_choice": "auto",
        "parallel_tool_calls": false
    })
}

/// Posts the Codex-style request through a single-provider proxy and checks
/// the upstream stream reaches the client verbatim, with one upstream hit and
/// no account lock.
async fn assert_passthrough_commits(events: Vec<Value>, must_contain: &[&str]) {
    let rec = Recorder::default();
    let body = sse_body(events);
    let base = upstream(&rec, body.clone()).await;
    let h = Harness::new(&one_provider(&base));
    h.add_key("oa", "sk-test-oa-000000001");

    let (status, headers, out) = h.post("/v1/responses", codex_request()).await;
    let text = String::from_utf8_lossy(&out);
    assert_eq!(status, 200, "{text}");
    assert_eq!(headers["content-type"], "text/event-stream");
    assert_eq!(
        out.as_ref(),
        body.as_bytes(),
        "stream must be forwarded verbatim"
    );
    for needle in must_contain {
        assert!(text.contains(needle), "missing {needle}: {text}");
    }
    assert_eq!(rec.count(), 1, "no retry of a committed stream");
    assert!(h.router.locks().get("api:oa", h.router.now()).is_none());
    let errors = h.db.recent_errors(10).unwrap();
    assert!(
        !errors.iter().any(|e| e.message.contains("empty")),
        "{errors:?}"
    );
}

#[tokio::test]
async fn custom_tool_call_exec_stream_is_committed_not_503() {
    assert_passthrough_commits(
        custom_tool_call_events(),
        &[
            "custom_tool_call",
            "\"name\":\"exec\"",
            "response.custom_tool_call_input.delta",
        ],
    )
    .await;
}

#[tokio::test]
async fn refusal_only_stream_is_committed_not_503() {
    let item = json!({"type": "message", "id": "msg_1", "role": "assistant",
        "status": "completed", "content": [{"type": "refusal", "refusal": "I can't help with that."}]});
    assert_passthrough_commits(
        vec![
            created(),
            json!({"type": "response.output_item.added", "output_index": 0,
                "item": {"type": "message", "id": "msg_1", "role": "assistant",
                    "status": "in_progress", "content": []}}),
            json!({"type": "response.content_part.added", "item_id": "msg_1", "output_index": 0,
                "content_index": 0, "part": {"type": "refusal", "refusal": ""}}),
            json!({"type": "response.refusal.delta", "item_id": "msg_1", "output_index": 0,
                "content_index": 0, "delta": "I can't help with that."}),
            json!({"type": "response.refusal.done", "item_id": "msg_1", "output_index": 0,
                "content_index": 0, "refusal": "I can't help with that."}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
            completed(json!([item])),
        ],
        &["response.refusal.delta", "I can't help with that."],
    )
    .await;
}

#[tokio::test]
async fn encrypted_only_reasoning_then_custom_tool_call_is_committed() {
    assert_passthrough_commits(
        encrypted_reasoning_then_exec_events(),
        &["gAAAAB-opaque-reasoning", "custom_tool_call"],
    )
    .await;
}

#[tokio::test]
async fn non_stream_custom_tool_call_json_is_committed() {
    let rec = Recorder::default();
    let resp = json!({"id": "resp_up", "object": "response", "model": MODEL,
        "status": "completed",
        "output": [{"type": "custom_tool_call", "id": "ctc_1", "call_id": "call_exec_1",
            "name": "exec", "input": "ls", "status": "completed"}],
        "usage": {"input_tokens": 5, "output_tokens": 2}});
    let app = Router::new().route(
        "/v1/responses",
        post({
            let rec = rec.clone();
            let resp = resp.clone();
            move |h: HeaderMap, b: Bytes| {
                let resp = resp.clone();
                async move {
                    rec.record(&h, &b);
                    json_resp(200, resp)
                }
            }
        }),
    );
    let base = spawn(app).await;
    let h = Harness::new(&one_provider(&base));
    let mut req = codex_request();
    req["stream"] = json!(false);
    let (status, _, out) = h.post("/v1/responses", req).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["output"][0]["type"], "custom_tool_call");
    assert_eq!(rec.count(), 1);
}

#[tokio::test]
async fn truly_empty_stream_still_fails_over() {
    let (r1, r2) = (Recorder::default(), Recorder::default());
    let empty = sse_body(vec![created(), completed(json!([]))]);
    let good = sse_body(custom_tool_call_events());
    let b1 = upstream(&r1, empty).await;
    let b2 = upstream(&r2, good.clone()).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "first"
        dialect = "openai_responses"
        base_url = "{b1}/v1"

        [[api_providers]]
        id = "second"
        dialect = "openai_responses"
        base_url = "{b2}/v1"

        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["first"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["second"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (status, headers, out) = h.post("/v1/responses", codex_request()).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    assert_eq!(headers["content-type"], "text/event-stream");
    assert_eq!(out.as_ref(), good.as_bytes());
    assert_eq!((r1.count(), r2.count()), (1, 1));
    let errors = h.db.recent_errors(10).unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e.target.as_deref() == Some("api:first") && e.message.contains("empty")),
        "{errors:?}"
    );
}

#[tokio::test]
async fn truly_empty_stream_with_no_fallback_is_still_an_error() {
    let rec = Recorder::default();
    let empty = sse_body(vec![
        created(),
        json!({"type": "response.output_item.added", "output_index": 0,
            "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": []}}),
        completed(json!([])),
    ]);
    let base = upstream(&rec, empty).await;
    let h = Harness::new(&one_provider(&base));
    let (status, _, out) = h.post("/v1/responses", codex_request()).await;
    assert!(
        status.is_server_error(),
        "{status}: {}",
        String::from_utf8_lossy(&out)
    );
    assert!(rec.count() >= 1);
}

// ------------------------------------------------- Codex OAuth `/responses`

/// What the real Codex `/responses` endpoint refuses, as a 400 reason.
fn codex_body_problem(b: &Value) -> Option<String> {
    if b["stream"] != json!(true) {
        return Some(format!("stream must be true, got {}", b["stream"]));
    }
    if b["store"] != json!(false) {
        return Some(format!("store must be false, got {}", b["store"]));
    }
    if !b["instructions"].is_string() {
        return Some(format!(
            "instructions must be a string, got {}",
            b["instructions"]
        ));
    }
    for k in ["max_output_tokens", "max_tokens", "max_completion_tokens"] {
        if b.get(k).is_some() {
            return Some(format!("Unsupported parameter: {k}"));
        }
    }
    None
}

/// A strict Codex `/backend-api/codex/responses` backend: any unnormalized
/// body gets a 400, an accepted one gets `body` as SSE.
async fn codex_upstream(rec: &Recorder, body: String) -> String {
    let app = Router::new().route(
        "/backend-api/codex/responses",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let body = body.clone();
                async move {
                    rec.record(&h, &b);
                    let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
                    if let Some(problem) = codex_body_problem(&v) {
                        return json_resp(
                            400,
                            json!({"error": {"message": problem, "type": "invalid_request_error"}}),
                        );
                    }
                    sse(body)
                }
            }
        }),
    );
    spawn(app).await
}

/// A proxy whose only route for `MODEL` is one Codex OAuth account, `cx`.
fn codex_harness(base: &str) -> Harness {
    let toml = format!(
        r#"
        [pollers]
        openai_base_url = "{base}"
        [[accounts]]
        id = "cx"
        provider = "codex"
        http_oauth_enabled = true
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "codex" }}
        "#
    );
    let h = Harness::new(&toml);
    h.db.upsert_account("cx", SubscriptionProvider::Codex, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-oauth-test-0001".into(),
        account_ref: Some("org-123".into()),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "cx", &cred.to_secret(), None)
        .unwrap();
    h
}

fn assert_codex_committed(h: &Harness, rec: &Recorder) {
    assert_eq!(rec.count(), 1, "no retry of a committed stream");
    assert_eq!(codex_body_problem(&rec.last_body()), None);
    assert!(h.router.locks().get("acct:cx", h.router.now()).is_none());
    let errors = h.db.recent_errors(10).unwrap();
    assert!(
        !errors.iter().any(|e| e.message.contains("empty")),
        "{errors:?}"
    );
}

#[tokio::test]
async fn codex_oauth_stream_encrypted_reasoning_then_exec_is_committed() {
    let rec = Recorder::default();
    let body = sse_body(encrypted_reasoning_then_exec_events());
    let base = codex_upstream(&rec, body.clone()).await;
    let h = codex_harness(&base);

    let (status, headers, out) = h.post("/v1/responses", codex_request()).await;
    let text = String::from_utf8_lossy(&out);
    assert_eq!(status, 200, "{text}");
    assert_eq!(headers["content-type"], "text/event-stream");
    assert_eq!(
        out.as_ref(),
        body.as_bytes(),
        "stream must be forwarded verbatim"
    );
    assert!(text.contains("custom_tool_call") && text.contains("\"name\":\"exec\""));
    assert_codex_committed(&h, &rec);
}

#[tokio::test]
async fn codex_oauth_non_stream_encrypted_reasoning_then_exec_is_committed() {
    let rec = Recorder::default();
    let base = codex_upstream(&rec, sse_body(encrypted_reasoning_then_exec_events())).await;
    let h = codex_harness(&base);

    let mut req = codex_request();
    req["stream"] = json!(false);
    let (status, headers, out) = h.post("/v1/responses", req).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["object"], "response");
    assert_eq!(v["status"], "completed");
    // The upstream's own object: its id and the `custom_tool_call` verbatim.
    assert_eq!(v["id"], "resp_up");
    assert_eq!(v["model"], MODEL);
    let ctc = custom_tool_call_events()[4]["item"].clone();
    assert_eq!(ctc["type"], "custom_tool_call");
    assert!(
        v["output"].as_array().unwrap().contains(&ctc),
        "{}",
        v["output"]
    );
    assert_codex_committed(&h, &rec);
}

// ------------------------------------- non-stream assembly and stream hardening

fn non_stream(mut req: Value) -> Value {
    req["stream"] = json!(false);
    req
}

#[tokio::test]
async fn codex_oauth_non_stream_keeps_ids_annotations_and_incomplete_details() {
    let msg = json!({"type": "message", "id": "msg_up_7", "role": "assistant",
        "status": "incomplete", "content": [{"type": "output_text", "text": "See docs",
            "annotations": [{"type": "url_citation", "start_index": 4, "end_index": 8,
                "url": "https://example.com/docs", "title": "Docs"}]}]});
    let rs = json!({"type": "reasoning", "id": "rs_up_7", "summary": [],
        "encrypted_content": "gAAAAB-keep"});
    let events = vec![
        created(),
        json!({"type": "response.output_item.done", "output_index": 0, "item": rs}),
        json!({"type": "response.output_text.delta", "item_id": "msg_up_7",
            "output_index": 1, "content_index": 0, "delta": "See docs"}),
        json!({"type": "response.output_item.done", "output_index": 1, "item": msg}),
        // Codex leaves `output` empty on its final object.
        json!({"type": "response.incomplete", "response": {"id": "resp_up",
            "object": "response", "model": "gpt-upstream-internal", "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"}, "output": [],
            "usage": {"input_tokens": 12, "output_tokens": 4}}}),
    ];
    let rec = Recorder::default();
    let base = codex_upstream(&rec, sse_body(events)).await;
    let h = codex_harness(&base);
    let (status, _, out) = h.post("/v1/responses", non_stream(codex_request())).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["id"], "resp_up");
    assert_eq!(v["model"], MODEL);
    assert_eq!(v["status"], "incomplete");
    assert_eq!(v["incomplete_details"]["reason"], "max_output_tokens");
    assert_eq!(v["output"], json!([rs, msg]));
    assert_eq!(v["usage"]["output_tokens"], 4);
    assert_codex_committed(&h, &rec);
}

#[tokio::test]
async fn codex_oauth_non_stream_truncated_stream_fails_over_not_completed() {
    let events = vec![
        created(),
        json!({"type": "response.output_text.delta", "item_id": "msg_1",
            "output_index": 0, "content_index": 0, "delta": "half an ans"}),
    ];
    let rec = Recorder::default();
    let base = codex_upstream(&rec, sse_body(events)).await;
    let h = codex_harness(&base);
    let (status, _, out) = h.post("/v1/responses", non_stream(codex_request())).await;
    let text = String::from_utf8_lossy(&out);
    // Nothing reached the client, so the request failed over; with no other
    // target it ends as every target failed.
    assert_eq!(status, 503, "{text}");
    assert!(
        text.contains("upstream stream ended before completion"),
        "{text}"
    );
    assert!(!text.contains("\"completed\""), "{text}");
    assert_eq!(rec.count(), 1);
}

#[tokio::test]
async fn codex_oauth_structured_instructions_reach_codex_as_text() {
    let rec = Recorder::default();
    let base = codex_upstream(&rec, sse_body(custom_tool_call_events())).await;
    let h = codex_harness(&base);
    let mut req = codex_request();
    req["instructions"] = json!([{"type": "input_text", "text": "Be concise."}]);
    let (status, _, out) = h.post("/v1/responses", req).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    assert_eq!(rec.last_body()["instructions"], "Be concise.");
}

fn context_length_failure() -> String {
    sse_body(vec![
        created(),
        json!({"type": "response.failed", "response": {"id": "resp_up", "status": "failed",
            "error": {"code": "context_length_exceeded",
                "message": "Your input exceeds the context window of this model."}}}),
    ])
}

#[tokio::test]
async fn codex_oauth_in_stream_invalid_request_is_400_without_failover() {
    for stream in [true, false] {
        let rec = Recorder::default();
        let base = codex_upstream(&rec, context_length_failure()).await;
        let h = codex_harness(&base);
        let mut req = codex_request();
        req["stream"] = json!(stream);
        let (status, _, out) = h.post("/v1/responses", req).await;
        let text = String::from_utf8_lossy(&out);
        assert_eq!(status, 400, "stream={stream}: {text}");
        assert!(text.contains("context_length_exceeded"), "{text}");
        assert!(!text.contains("overloaded_error"), "{text}");
        assert_eq!(rec.count(), 1);
        assert!(h.router.locks().get("acct:cx", h.router.now()).is_none());
    }
}

#[tokio::test]
async fn api_in_stream_invalid_request_is_400_and_does_not_fail_over() {
    let (r1, r2) = (Recorder::default(), Recorder::default());
    let b1 = upstream(&r1, context_length_failure()).await;
    let b2 = upstream(&r2, sse_body(custom_tool_call_events())).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "first"
        dialect = "openai_responses"
        base_url = "{b1}/v1"

        [[api_providers]]
        id = "second"
        dialect = "openai_responses"
        base_url = "{b2}/v1"

        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["first"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["second"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (status, _, out) = h.post("/v1/responses", codex_request()).await;
    let text = String::from_utf8_lossy(&out);
    assert_eq!(status, 400, "{text}");
    assert!(text.contains("context_length_exceeded"), "{text}");
    assert_eq!((r1.count(), r2.count()), (1, 0));
    assert!(h.router.locks().get("api:first", h.router.now()).is_none());
}

#[tokio::test]
async fn refusal_reaches_chat_and_anthropic_clients_when_translated() {
    let item = json!({"type": "message", "id": "msg_1", "role": "assistant",
        "status": "completed", "content": [{"type": "refusal", "refusal": "I can't help with that."}]});
    let body = sse_body(vec![
        created(),
        json!({"type": "response.refusal.delta", "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "delta": "I can't help with that."}),
        json!({"type": "response.refusal.done", "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "refusal": "I can't help with that."}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        completed(json!([item])),
    ]);
    let rec = Recorder::default();
    let base = upstream(&rec, body).await;
    let h = Harness::new(&one_provider(&base));
    h.add_key("oa", "sk-test-oa-000000001");

    let (status, _, out) = h
        .post(
            "/v1/chat/completions",
            json!({"model": MODEL, "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        v["choices"][0]["message"]["refusal"],
        "I can't help with that."
    );

    let (status, _, out) = h
        .post(
            "/v1/messages",
            json!({"model": MODEL, "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["content"][0]["text"], "I can't help with that.");
}
