//! Grok's encrypted reasoning on the Responses API: every turn's comes back
//! to Grok as xAI sent it, and never crosses between Grok and GPT models.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::post;
use common::*;
use pill_router_core::config::{ConfigStore, RouterConfig};
use pill_router_core::routing::ModelPoolRouter;
use pill_router_core::signatures::{SignatureNamespace, ThoughtSignatureStore, signature_key};
use pill_router_core::{ApiDialect, ModelFamily};
use pill_router_proxy::canonical::{CanonMessage, CanonicalRequest, ContentPart, Role};
use pill_router_proxy::state::{ProxyDeps, ProxyState};
use pill_router_proxy::thinking::{
    SignatureCapture, sanitize_passthrough_json, sanitize_signatures,
};
use serde_json::{Value, json};
use std::sync::Arc;

const GROK: &str = "grok-4.7";
const GPT: &str = "gpt-6-astra";
/// The shapes xAI and OpenAI send.
const GROK_BLOB: &str = "Hfq+g7jQ4QfQnY";
const GPT_BLOB: &str = "gAAAAABpZ0x4QfQnY";
/// The other way round: nothing but the record of who sent them tells.
const GROK_BLOB_LIKE_GPT: &str = "gAAAGrokQfQnY";
const GPT_BLOB_LIKE_GROK: &str = "QfGptQnY";
const CLAUDE: &str = "claude-sonnet-4-5";

/// A reasoning item as xAI sends it: usually with no summary at all.
fn reasoning(id: &str, summary: &[&str], blob: &str) -> Value {
    let summary: Vec<_> = summary
        .iter()
        .map(|t| json!({"type": "summary_text", "text": t}))
        .collect();
    json!({"id": id, "type": "reasoning", "status": "completed",
        "summary": summary, "encrypted_content": blob})
}

fn message(id: &str, text: &str) -> Value {
    json!({"id": id, "type": "message", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}]})
}

fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}

/// The reply every turn gets from a model whose blobs start with `blob`: the
/// `n`th request's reasoning, then a message. Streamed if asked. An empty
/// `model` is left out.
fn reply(n: usize, model: &str, blob: &str, summary: &[&str], stream: bool) -> Response {
    let output = vec![
        reasoning(&format!("rs_{n}"), summary, &format!("{blob}{n}")),
        message(&format!("msg_{n}"), &format!("answer {n}")),
    ];
    let named = |mut v: Value| {
        if !model.is_empty() {
            v["model"] = json!(model);
        }
        v
    };
    let done = named(
        json!({"id": format!("resp_{n}"), "object": "response", "status": "completed",
        "output": output, "usage": {"input_tokens": 9, "output_tokens": 3}}),
    );
    if !stream {
        return json_resp(200, done);
    }
    let mut events = vec![json!({"type": "response.created",
        "response": named(json!({"id": format!("resp_{n}"), "status": "in_progress"}))})];
    for (i, item) in output.iter().enumerate() {
        events.push(json!({"type": "response.output_item.done", "output_index": i, "item": item}));
    }
    events.push(json!({"type": "response.completed", "response": done}));
    sse(events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect::<String>())
}

async fn upstream(rec: &Recorder, blob: &'static str, summary: &'static [&'static str]) -> String {
    let rec = rec.clone();
    spawn(Router::new().route(
        "/v1/responses",
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                let body = rec.last_body();
                reply(
                    rec.count(),
                    body["model"].as_str().unwrap(),
                    blob,
                    summary,
                    body["stream"] == true,
                )
            }
        }),
    ))
    .await
}

struct Setup {
    h: Harness,
    grok: Recorder,
    gpt: Recorder,
}

/// `grok-4.7` on one Responses provider and `gpt-6-astra` on another.
/// `extra`: more settings for the Grok provider.
async fn setup(extra: &str, summary: &'static [&'static str]) -> Setup {
    setup_blobs(extra, summary, GROK_BLOB, GPT_BLOB).await
}

async fn setup_blobs(
    extra: &str,
    summary: &'static [&'static str],
    grok_blob: &'static str,
    gpt_blob: &'static str,
) -> Setup {
    let (grok, gpt) = (Recorder::default(), Recorder::default());
    let xai = upstream(&grok, grok_blob, summary).await;
    let openai = upstream(&gpt, gpt_blob, summary).await;
    let toml = [
        provider("xai", "openai_responses", &format!("{xai}/v1"), extra),
        provider("openai", "openai_responses", &format!("{openai}/v1"), ""),
        route(GROK, "xai"),
        route(GPT, "openai"),
    ]
    .concat();
    Setup {
        h: Harness::new(&toml),
        grok,
        gpt,
    }
}

fn provider(id: &str, dialect: &str, base_url: &str, extra: &str) -> String {
    format!(
        "[[api_providers]]\nid = \"{id}\"\ndialect = \"{dialect}\"\n\
         base_url = \"{base_url}\"\n{extra}\n"
    )
}

fn route(model: &str, provider: &str) -> String {
    format!(
        "[[models]]\nmodel = \"{model}\"\n[[models.tiers]]\n\
         target = {{ kind = \"api_provider_pool\", providers = [\"{provider}\"] }}\n"
    )
}

/// Sends `input` to `model` and returns the reply's output items as the
/// client got them.
async fn turn(
    h: &Harness,
    model: &str,
    input: &[Value],
    stream: bool,
    private: bool,
) -> Vec<Value> {
    let headers: &[(&str, &str)] = if private {
        &[("x-pill-private", "1")]
    } else {
        &[]
    };
    let body = json!({"model": model, "stream": stream, "store": false,
        "include": ["reasoning.encrypted_content"], "input": input});
    let (status, _, out) = h.post_with("/v1/responses", body, headers).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    let done = if stream {
        frames(&out)
            .into_iter()
            .map(|(_, v)| v)
            .find(|v| v["type"] == "response.completed")
            .expect("a completed event")["response"]
            .clone()
    } else {
        serde_json::from_slice(&out).unwrap()
    };
    done["output"].as_array().unwrap().clone()
}

/// The `encrypted_content` of every reasoning item in a request.
fn blobs(body: &Value) -> Vec<String> {
    body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == "reasoning")
        .map(|i| i["encrypted_content"].as_str().unwrap_or("").to_string())
        .collect()
}

#[tokio::test]
async fn grok_gets_every_turns_reasoning_back_unchanged() {
    for summary in [&[][..], &["one"][..], &["one", "two"][..]] {
        for stream in [false, true] {
            for private in [false, true] {
                let s = setup("", summary).await;
                let mut input = vec![user("hi")];
                for n in 1..=3 {
                    let output = turn(&s.h, GROK, &input, stream, private).await;
                    assert_eq!(
                        output,
                        vec![
                            reasoning(&format!("rs_{n}"), summary, &format!("{GROK_BLOB}{n}")),
                            message(&format!("msg_{n}"), &format!("answer {n}")),
                        ],
                        "{summary:?} stream {stream} private {private}"
                    );
                    input.extend(output);
                    input.push(user("more"));
                }
                turn(&s.h, GROK, &input, stream, private).await;
                assert_eq!(s.grok.last_body()["input"], json!(input));
            }
        }
    }
}

/// A conversation that moves between the two families hands each only its
/// own reasoning, and loses nothing else.
#[tokio::test]
async fn reasoning_never_crosses_between_grok_and_gpt() {
    for summary in [&[][..], &["same words"][..], &["one", "two"][..]] {
        for stream in [false, true] {
            for private in [false, true] {
                let s = setup("", summary).await;
                let mut input = vec![user("hi")];
                for model in [GROK, GPT, GROK, GPT] {
                    let output = turn(&s.h, model, &input, stream, private).await;
                    input.extend(output);
                    input.push(user("more"));
                }
                turn(&s.h, GROK, &input, stream, private).await;
                turn(&s.h, GPT, &input, stream, private).await;
                let what = format!("{summary:?} stream {stream} private {private}");
                for (rec, blob) in [(&s.grok, GROK_BLOB), (&s.gpt, GPT_BLOB)] {
                    let up = rec.last_body();
                    assert_eq!(
                        blobs(&up),
                        vec![format!("{blob}1"), format!("{blob}2")],
                        "{what}"
                    );
                    let rest = |v: &[Value]| -> Vec<Value> {
                        v.iter()
                            .filter(|i| i["type"] != "reasoning")
                            .cloned()
                            .collect()
                    };
                    assert_eq!(
                        rest(up["input"].as_array().unwrap()),
                        rest(&input),
                        "{what}"
                    );
                }
            }
        }
    }
}

/// With no record of who wrote them (a restart, or a conversation begun
/// elsewhere), the blobs still go only where they belong.
#[tokio::test]
async fn unrecorded_reasoning_goes_only_to_its_own_family() {
    let s = setup("", &[]).await;
    let input = [
        user("hi"),
        reasoning("rs_a", &[], GROK_BLOB),
        reasoning("rs_b", &["words"], GROK_BLOB),
        reasoning("rs_c", &[], GPT_BLOB),
        reasoning("rs_d", &["words"], GPT_BLOB),
        user("more"),
    ];
    turn(&s.h, GROK, &input, false, false).await;
    assert_eq!(blobs(&s.grok.last_body()), vec![GROK_BLOB, GROK_BLOB]);
    turn(&s.h, GPT, &input, false, false).await;
    assert_eq!(blobs(&s.gpt.last_body()), vec![GPT_BLOB, GPT_BLOB]);
}

/// Releases before Grok was its own family stored its reasoning as OpenAI's.
#[tokio::test]
async fn reasoning_stored_as_openais_before_the_upgrade_still_goes_to_grok() {
    let s = setup("", &[]).await;
    s.h.state
        .signatures
        .capture_family(
            SignatureNamespace::Captured,
            ModelFamily::Openai,
            &signature_key("words"),
            GROK_BLOB,
        )
        .unwrap();
    let input = [
        user("hi"),
        reasoning("rs_a", &["words"], GROK_BLOB),
        user("more"),
    ];
    turn(&s.h, GROK, &input, false, false).await;
    assert_eq!(blobs(&s.grok.last_body()), vec![GROK_BLOB]);
    turn(&s.h, GPT, &input, false, false).await;
    assert!(blobs(&s.gpt.last_body()).is_empty());
}

/// An Anthropic Messages provider's Grok model keeps its signed thinking on
/// an Anthropic client's next turn, and Claude never gets it.
#[tokio::test]
async fn grok_on_the_anthropic_wire_keeps_its_own_thinking() {
    let (grok, claude) = (Recorder::default(), Recorder::default());
    let mock = |rec: &Recorder, model: &'static str, sig: &'static str| {
        let rec = rec.clone();
        spawn(Router::new().route(
            "/v1/messages",
            post(move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    json_resp(
                        200,
                        json!({"id": "msg_1", "type": "message", "role": "assistant", "model": model,
                            "content": [
                                {"type": "thinking", "thinking": format!("plan of {model}"), "signature": sig},
                                {"type": "text", "text": "ok"}],
                            "stop_reason": "end_turn", "stop_sequence": null,
                            "usage": {"input_tokens": 9, "output_tokens": 3}}),
                    )
                }
            }),
        ))
    };
    let xai = mock(&grok, GROK, "grok-sig").await;
    let anthropic = mock(&claude, "claude-sonnet-4-5", "claude-sig").await;
    let h = Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "xai"
        dialect = "anthropic_messages"
        base_url = "{xai}"

        [[api_providers]]
        id = "anthropic"
        dialect = "anthropic_messages"
        base_url = "{anthropic}"

        [[models]]
        model = "{GROK}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["xai"] }}

        [[models]]
        model = "claude-sonnet-4-5"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["anthropic"] }}
        "#
    ));
    let mut messages = vec![user("hi")];
    for model in [GROK, "claude-sonnet-4-5", GROK, "claude-sonnet-4-5"] {
        let (status, _, out) = h
            .post(
                "/v1/messages",
                json!({"model": model, "max_tokens": 4096, "messages": messages}),
            )
            .await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
        let v: Value = serde_json::from_slice(&out).unwrap();
        messages.push(json!({"role": "assistant", "content": v["content"]}));
        messages.push(user("more"));
    }
    for (rec, sig) in [(&grok, "grok-sig"), (&claude, "claude-sig")] {
        let up = rec.last_body();
        let sigs: Vec<_> = up["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["content"].as_array())
            .flatten()
            .filter_map(|b| b["signature"].as_str())
            .collect();
        assert_eq!(sigs, vec![sig], "{up}");
    }
}

/// An Anthropic Messages upstream: its `n`th reply, from `model`, holds
/// `content(n)`. Streamed if asked.
async fn anthropic_upstream(
    rec: &Recorder,
    model: &'static str,
    content: fn(usize) -> Value,
) -> String {
    anthropic_upstream_as(rec, move |_| model, content).await
}

/// [`anthropic_upstream`], whose `n`th reply names the model `model(n)`.
async fn anthropic_upstream_as(
    rec: &Recorder,
    model: impl Fn(usize) -> &'static str + Clone + Send + Sync + 'static,
    content: fn(usize) -> Value,
) -> String {
    let rec = rec.clone();
    spawn(Router::new().route(
        "/v1/messages",
        post(move |h: HeaderMap, b: Bytes| {
            let (rec, model) = (rec.clone(), model.clone());
            async move {
                rec.record(&h, &b);
                let content = content(rec.count());
                let model = model(rec.count());
                let head = json!({"id": "msg_1", "type": "message", "role": "assistant",
                    "model": model, "usage": {"input_tokens": 9, "output_tokens": 3}});
                if rec.last_body()["stream"] != true {
                    let mut whole = head;
                    whole["content"] = content;
                    whole["stop_reason"] = json!("end_turn");
                    return json_resp(200, whole);
                }
                let mut events = vec![json!({"type": "message_start", "message": head})];
                for (i, block) in content.as_array().unwrap().iter().enumerate() {
                    let mut start = block.clone();
                    let mut deltas = Vec::new();
                    for (kind, key) in [
                        ("thinking_delta", "thinking"),
                        ("signature_delta", "signature"),
                        ("text_delta", "text"),
                    ] {
                        if let Some(v) = block.get(key) {
                            start[key] = json!("");
                            deltas.push(json!({"type": kind, key: v}));
                        }
                    }
                    events.push(json!({"type": "content_block_start", "index": i,
                        "content_block": start}));
                    for d in deltas {
                        events.push(json!({"type": "content_block_delta", "index": i, "delta": d}));
                    }
                    events.push(json!({"type": "content_block_stop", "index": i}));
                }
                events.push(json!({"type": "message_delta",
                    "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}));
                events.push(json!({"type": "message_stop"}));
                sse(events
                    .iter()
                    .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
                    .collect::<String>())
            }
        }),
    ))
    .await
}

/// Sends `messages` to `model` as an Anthropic client and returns the
/// signatures the client got.
async fn messages_turn(
    h: &Harness,
    model: &str,
    messages: &[Value],
    stream: bool,
    private: bool,
) -> Vec<String> {
    let headers: &[(&str, &str)] = if private {
        &[("x-pill-private", "1")]
    } else {
        &[]
    };
    let body = json!({"model": model, "max_tokens": 4096, "stream": stream, "messages": messages});
    let (status, _, out) = h.post_with("/v1/messages", body, headers).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    let blocks: Vec<Value> = if stream {
        frames(&out)
            .into_iter()
            .map(|(_, v)| v["delta"].clone())
            .collect()
    } else {
        let whole: Value = serde_json::from_slice(&out).unwrap();
        whole["content"].as_array().unwrap().clone()
    };
    blocks
        .iter()
        .filter_map(|b| b["signature"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn assistant(content: Value) -> Value {
    json!({"role": "assistant", "content": content})
}

/// The `field` of every `kind` block in an Anthropic request.
fn block_values(body: &Value, kind: &str, field: &str) -> Vec<String> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|b| b["type"] == kind)
        .map(|b| b[field].as_str().unwrap_or("").to_string())
        .collect()
}

fn text(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

/// Claude's omitted thinking has no text to know its signature by. A client
/// that moves it into a reasoning item must not get it sent to Grok.
#[tokio::test]
async fn a_claude_signature_without_text_never_goes_to_grok() {
    for stream in [false, true] {
        for private in [false, true] {
            let (grok, claude) = (Recorder::default(), Recorder::default());
            let xai = upstream(&grok, GROK_BLOB, &[]).await;
            let anthropic = anthropic_upstream(&claude, CLAUDE, |_| {
                json!([{"type": "thinking", "thinking": "", "signature": "EqClaude"}, text("ok")])
            })
            .await;
            let h = Harness::new(
                &[
                    provider("xai", "openai_responses", &format!("{xai}/v1"), ""),
                    provider("anthropic", "anthropic_messages", &anthropic, ""),
                    route(GROK, "xai"),
                    route(CLAUDE, "anthropic"),
                ]
                .concat(),
            );
            messages_turn(&h, CLAUDE, &[user("hi")], stream, private).await;
            let input = [
                user("hi"),
                reasoning("rs_a", &[], "EqClaude"),
                reasoning("rs_b", &[], GROK_BLOB),
                user("more"),
            ];
            turn(&h, GROK, &input, stream, private).await;
            assert_eq!(
                blobs(&grok.last_body()),
                [GROK_BLOB],
                "stream {stream} private {private}"
            );
        }
    }
}

/// The other way: a Grok blob moved into a thinking block's signature.
#[tokio::test]
async fn a_grok_blob_sent_as_a_thinking_signature_never_goes_to_claude() {
    for stream in [false, true] {
        for private in [false, true] {
            let (grok, claude) = (Recorder::default(), Recorder::default());
            let xai = upstream(&grok, GROK_BLOB, &[]).await;
            let anthropic = anthropic_upstream(&claude, CLAUDE, |_| json!([text("ok")])).await;
            let h = Harness::new(
                &[
                    provider("xai", "openai_responses", &format!("{xai}/v1"), ""),
                    provider("anthropic", "anthropic_messages", &anthropic, ""),
                    route(GROK, "xai"),
                    route(CLAUDE, "anthropic"),
                ]
                .concat(),
            );
            turn(&h, GROK, &[user("hi")], stream, private).await;
            let history = [
                user("hi"),
                assistant(json!([
                    {"type": "thinking", "thinking": "", "signature": format!("{GROK_BLOB}1")},
                    {"type": "thinking", "thinking": "", "signature": "EqClaude"},
                    text("ok")
                ])),
                user("more"),
            ];
            messages_turn(&h, CLAUDE, &history, stream, private).await;
            assert_eq!(
                block_values(&claude.last_body(), "thinking", "signature"),
                ["EqClaude"],
                "stream {stream} private {private}"
            );
        }
    }
}

/// Who sent a blob outranks what it looks like: a Grok blob in OpenAI's
/// format and a GPT blob in another one each go home, and only there.
#[tokio::test]
async fn the_record_of_a_blobs_producer_outranks_its_format() {
    for stream in [false, true] {
        for private in [false, true] {
            let s = setup_blobs("", &[], GROK_BLOB_LIKE_GPT, GPT_BLOB_LIKE_GROK).await;
            let mut input = vec![user("hi")];
            for model in [GROK, GPT, GROK, GPT] {
                let output = turn(&s.h, model, &input, stream, private).await;
                input.extend(output);
                input.push(user("more"));
            }
            turn(&s.h, GROK, &input, stream, private).await;
            turn(&s.h, GPT, &input, stream, private).await;
            for (rec, blob) in [(&s.grok, GROK_BLOB_LIKE_GPT), (&s.gpt, GPT_BLOB_LIKE_GROK)] {
                assert_eq!(
                    blobs(&rec.last_body()),
                    [format!("{blob}1"), format!("{blob}2")],
                    "stream {stream} private {private}"
                );
            }
        }
    }
}

/// `redacted_thinking` goes back to whichever of Claude and Grok wrote it.
/// One nobody is on record for goes to Claude only.
#[tokio::test]
async fn redacted_thinking_goes_only_to_its_producer() {
    for stream in [false, true] {
        for private in [false, true] {
            let (grok, claude) = (Recorder::default(), Recorder::default());
            let xai = anthropic_upstream(
                &grok,
                GROK,
                |_| json!([{"type": "redacted_thinking", "data": "grok-data"}, text("ok")]),
            )
            .await;
            let anthropic = anthropic_upstream(
                &claude,
                CLAUDE,
                |_| json!([{"type": "redacted_thinking", "data": "claude-data"}, text("ok")]),
            )
            .await;
            let h = Harness::new(
                &[
                    provider("xai", "anthropic_messages", &xai, ""),
                    provider("anthropic", "anthropic_messages", &anthropic, ""),
                    route(GROK, "xai"),
                    route(CLAUDE, "anthropic"),
                ]
                .concat(),
            );
            let history = [
                user("hi"),
                assistant(json!([
                    {"type": "redacted_thinking", "data": "grok-data"},
                    {"type": "redacted_thinking", "data": "claude-data"},
                    {"type": "redacted_thinking", "data": "unknown-data"},
                    text("ok")
                ])),
                user("more"),
            ];
            for model in [GROK, CLAUDE] {
                messages_turn(&h, model, &[user("hi")], stream, private).await;
            }
            for model in [GROK, CLAUDE] {
                messages_turn(&h, model, &history, stream, private).await;
            }
            let data = |rec: &Recorder| block_values(&rec.last_body(), "redacted_thinking", "data");
            let what = format!("stream {stream} private {private}");
            assert_eq!(data(&grok), ["grok-data"], "{what}");
            assert_eq!(data(&claude), ["claude-data", "unknown-data"], "{what}");
        }
    }
}

/// A second process over the same database.
fn restarted(h: &Harness, toml: &str) -> Harness {
    let config = ConfigStore::new(RouterConfig::parse(toml).unwrap(), None).unwrap();
    let clock = pill_router_core::system_clock();
    let router = Arc::new(ModelPoolRouter::new(clock.clone()));
    let state = ProxyState::new(ProxyDeps::new(
        config,
        router.clone(),
        h.db.clone(),
        h.vault.clone(),
        clock,
    ));
    Harness {
        app: pill_router_proxy::router(state.clone()),
        state,
        db: h.db.clone(),
        vault: h.vault.clone(),
        router,
    }
}

/// A Responses upstream whose `n`th reply is `reply_as(n)`, whatever it is
/// asked for: the model it names (empty: none) and the blob it carries.
async fn deployment_as(
    rec: &Recorder,
    reply_as: impl Fn(usize) -> (&'static str, &'static str) + Clone + Send + Sync + 'static,
) -> String {
    let rec = rec.clone();
    spawn(Router::new().route(
        "/v1/responses",
        post(move |h: HeaderMap, b: Bytes| {
            let (rec, reply_as) = (rec.clone(), reply_as.clone());
            async move {
                rec.record(&h, &b);
                let stream = rec.last_body()["stream"] == true;
                let (reported, blob) = reply_as(rec.count());
                reply(rec.count(), reported, blob, &[], stream)
            }
        }),
    ))
    .await
}

/// A host may serve Grok under a name of the customer's own; its replies say
/// what it is. Its reasoning goes back to it every turn, after a restart too
/// (but for private requests, whose blobs have no record then either), and
/// never to a GPT deployment with such a name.
#[tokio::test]
async fn grok_behind_a_chosen_name_gets_its_reasoning_back() {
    for stream in [false, true] {
        for private in [false, true] {
            let (grok, gpt) = (Recorder::default(), Recorder::default());
            // The third reply names no model: what the others said stays.
            let a = deployment_as(&grok, |n| (if n == 3 { "" } else { GROK }, GROK_BLOB)).await;
            let b = deployment_as(&gpt, |n| (if n == 3 { "" } else { GPT }, GPT_BLOB)).await;
            let toml = [
                provider("host-a", "openai_responses", &format!("{a}/v1"), ""),
                provider("host-b", "openai_responses", &format!("{b}/v1"), ""),
                route("prod-chat", "host-a"),
                route("prod-code", "host-b"),
            ]
            .concat();
            let mut h = Harness::new(&toml);
            let mut input = vec![user("hi")];
            for model in ["prod-chat", "prod-code"].repeat(3) {
                let output = turn(&h, model, &input, stream, private).await;
                input.extend(output);
                input.push(user("more"));
            }
            for restart in [false, true] {
                if restart {
                    h = restarted(&h, &toml);
                }
                let what = format!("stream {stream} private {private} restart {restart}");
                let recorded = !(private && restart);
                for (model, rec, blob) in [
                    ("prod-chat", &grok, GROK_BLOB),
                    ("prod-code", &gpt, GPT_BLOB),
                ] {
                    turn(&h, model, &input, stream, private).await;
                    let mut sent = blobs(&rec.last_body());
                    if !recorded {
                        sent.retain(|b| b.starts_with(blob));
                    }
                    let all = [1, 2, 3].map(|n| format!("{blob}{n}"));
                    assert_eq!(sent, all, "{what}");
                }
            }
        }
    }
}

/// A host serves Claude under a name of its own, and one reply from a GPT
/// model (a gateway's fallback). That one costs the next request its
/// reasoning; once the host's own name is back, so is everything else.
#[tokio::test]
async fn one_gpt_reply_does_not_make_a_claude_deployment_gpts() {
    for stream in [false, true] {
        for private in [false, true] {
            for restart in [false, true] {
                let what = format!("stream {stream} private {private} restart {restart}");
                let rec = Recorder::default();
                let host = anthropic_upstream_as(
                    &rec,
                    |n| if n == 2 { GPT } else { "smart" },
                    |n| {
                        json!([{"type": "thinking", "thinking": "",
                            "signature": format!("sig-{n}")}, text("ok")])
                    },
                )
                .await;
                let toml = [
                    provider("host", "anthropic_messages", &host, ""),
                    route("smart", "host"),
                ]
                .concat();
                let mut h = Harness::new(&toml);
                let mut messages = vec![user("hi")];
                let mut got = Vec::new();
                for n in 1..=5 {
                    if restart && n == 4 {
                        h = restarted(&h, &toml);
                    }
                    let signatures = messages_turn(&h, "smart", &messages, stream, private).await;
                    let sent = block_values(&rec.last_body(), "thinking", "signature");
                    if n >= 4 {
                        assert_eq!(sent, got, "{what} turn {n}");
                    }
                    if n != 2 {
                        assert_eq!(signatures, [format!("sig-{n}")], "{what} turn {n}");
                    }
                    let mut content: Vec<_> = signatures
                        .iter()
                        .map(|s| json!({"type": "thinking", "thinking": "", "signature": s}))
                        .collect();
                    content.push(text("ok"));
                    messages.extend([assistant(json!(content)), user("more")]);
                    got.extend(signatures);
                }
                assert_eq!(got, ["sig-1", "sig-3", "sig-4", "sig-5"], "{what}");
            }
        }
    }
}

/// The same on the Responses wire, with one reply from Grok: what GPT makes
/// after it is GPT's, and never goes to a Grok model.
#[tokio::test]
async fn one_grok_reply_does_not_make_a_gpt_deployment_groks() {
    for stream in [false, true] {
        for private in [false, true] {
            for restart in [false, true] {
                let what = format!("stream {stream} private {private} restart {restart}");
                let (host, grok) = (Recorder::default(), Recorder::default());
                let a = deployment_as(&host, |n| match n {
                    2 => (GROK, GROK_BLOB),
                    _ => ("smart", GPT_BLOB),
                })
                .await;
                let b = upstream(&grok, GROK_BLOB, &[]).await;
                let toml = [
                    provider("host", "openai_responses", &format!("{a}/v1"), ""),
                    provider("xai", "openai_responses", &format!("{b}/v1"), ""),
                    route("smart", "host"),
                    route(GROK, "xai"),
                ]
                .concat();
                let mut h = Harness::new(&toml);
                let mut input = vec![user("hi")];
                for _ in 0..3 {
                    let output = turn(&h, "smart", &input, stream, private).await;
                    input.extend(output);
                    input.push(user("more"));
                }
                if restart {
                    h = restarted(&h, &toml);
                }
                turn(&h, "smart", &input, stream, private).await;
                let mut sent = blobs(&host.last_body());
                if private && restart {
                    // No record is left of the Grok one, so it goes back.
                    sent.retain(|b| b.starts_with(GPT_BLOB));
                }
                assert_eq!(
                    sent,
                    [format!("{GPT_BLOB}1"), format!("{GPT_BLOB}3")],
                    "{what}"
                );
                turn(&h, GROK, &input, stream, private).await;
                assert_eq!(
                    blobs(&grok.last_body()),
                    [format!("{GROK_BLOB}2")],
                    "{what}"
                );
            }
        }
    }
}

/// What a private request makes a host's name mean is not used for logged
/// ones, nor written down.
#[tokio::test]
async fn a_private_reply_changes_nothing_for_logged_requests() {
    let rec = Recorder::default();
    let host = deployment_as(&rec, |n| match n {
        2 => (GROK, GROK_BLOB),
        _ => ("smart", GPT_BLOB),
    })
    .await;
    let h = Harness::new(
        &[
            provider("host", "openai_responses", &format!("{host}/v1"), ""),
            route("smart", "host"),
        ]
        .concat(),
    );
    let mut input = vec![user("hi")];
    input.extend(turn(&h, "smart", &input, false, false).await);
    input.push(user("more"));
    turn(&h, "smart", &input, false, true).await;
    turn(&h, "smart", &input, false, false).await;
    assert_eq!(blobs(&rec.last_body()), [format!("{GPT_BLOB}1")]);
}

/// Private reasoning is known from memory alone, so the many blocks a long
/// logged conversation replays must not push it out.
#[test]
fn replayed_logged_blobs_never_push_out_private_reasoning() {
    let db = pill_router_core::storage::Database::open_in_memory().unwrap();
    let (logged, private) = (SignatureNamespace::Captured, SignatureNamespace::Private);
    let (grok, claude) = (
        SignatureCapture::new(ModelFamily::Grok),
        SignatureCapture::new(ModelFamily::Claude),
    );
    let blob = |n: usize| format!("{GROK_BLOB}{n}");
    let before = ThoughtSignatureStore::new(8, Some(db.clone()));
    for n in 0..50 {
        grok.record_blob(&blob(n), logged, &before);
    }

    let store = ThoughtSignatureStore::new(8, Some(db));
    let key = signature_key("private words");
    store
        .capture_family(private, ModelFamily::Claude, &key, "private-sig")
        .unwrap();
    claude.record_blob("private-blob", private, &store);
    let items: Vec<_> = (0..50).map(|n| reasoning("rs", &[], &blob(n))).collect();
    let mut body = json!({"input": items});
    let sent = body.clone();
    let to_grok = |body: &mut Value, ns| {
        sanitize_passthrough_json(
            body,
            ApiDialect::OpenaiResponses,
            ModelFamily::Grok,
            GROK,
            ns,
            &store,
            |_| false,
        )
    };
    to_grok(&mut body, logged);
    assert_eq!(body, sent);
    for n in 50..100 {
        grok.record_blob(&blob(n), logged, &store);
    }

    assert_eq!(
        store.lookup(private, CLAUDE, &key).unwrap().as_deref(),
        Some("private-sig")
    );
    let mut body = json!({"input": [reasoning("rs", &[], "private-blob")]});
    assert_eq!(to_grok(&mut body, private), 1, "Claude's, by its record");
}

/// Two turns with the same words: what the client sent for each decides, not
/// the last signature stored for those words. (A Responses client on an
/// Anthropic provider, whose request the router builds itself.)
#[tokio::test]
async fn a_rebuilt_request_keeps_each_turns_own_reasoning() {
    for private in [false, true] {
        let (grok, gpt) = (Recorder::default(), Recorder::default());
        let xai = anthropic_upstream(&grok, GROK, |n| {
            json!([{"type": "thinking", "thinking": "same plan", "signature": format!("grok-sig-{n}")},
                text("ok")])
        })
        .await;
        let openai = upstream(&gpt, GPT_BLOB_LIKE_GROK, &["same plan"]).await;
        let h = Harness::new(
            &[
                provider("xai", "anthropic_messages", &xai, ""),
                provider("openai", "openai_responses", &format!("{openai}/v1"), ""),
                route(GROK, "xai"),
                route(GPT, "openai"),
            ]
            .concat(),
        );
        for model in [GROK, GROK, GPT] {
            turn(&h, model, &[user("hi")], false, private).await;
        }
        let mut input = vec![user("hi")];
        for blob in [
            "grok-sig-1".to_string(),
            format!("{GPT_BLOB_LIKE_GROK}1"),
            GPT_BLOB.to_string(),
            "grok-sig-2".to_string(),
        ] {
            input.push(reasoning("rs", &["same plan"], &blob));
            input.push(message("msg", "ok"));
            input.push(user("more"));
        }
        turn(&h, GROK, &input, false, private).await;
        assert_eq!(
            block_values(&grok.last_body(), "thinking", "signature"),
            ["grok-sig-1", "grok-sig-2"],
            "private {private}"
        );
        // A client that sends none still gets the last one stored.
        let mut bare = reasoning("rs", &["same plan"], "");
        bare.as_object_mut().unwrap().remove("encrypted_content");
        let input = [user("hi"), bare, message("msg", "ok"), user("more")];
        turn(&h, GROK, &input, false, private).await;
        assert_eq!(
            block_values(&grok.last_body(), "thinking", "signature"),
            ["grok-sig-3"],
            "private {private}"
        );
    }
}

/// A signature restored by its text, for a client that holds none, is
/// checked too: a Grok blob stored as OpenAI's before the upgrade never
/// reaches GPT. GPT's own still do, in whatever format.
#[tokio::test]
async fn only_gpt_blobs_are_restored_to_gpt() {
    let s = setup_blobs("", &["gpt words"], GROK_BLOB, GPT_BLOB_LIKE_GROK).await;
    messages_turn(&s.h, GPT, &[user("hi")], false, false).await;
    for (words, blob) in [("old grok words", GROK_BLOB), ("old gpt words", GPT_BLOB)] {
        s.h.state
            .signatures
            .capture_family(
                SignatureNamespace::Captured,
                ModelFamily::Openai,
                &signature_key(words),
                blob,
            )
            .unwrap();
    }
    for (n, signature) in [(1, None), (2, Some(GROK_BLOB))] {
        let mut old = json!({"type": "thinking", "thinking": "old grok words"});
        if let Some(sig) = signature {
            old["signature"] = json!(sig);
        }
        let history = [
            user("hi"),
            assistant(json!([
                old,
                {"type": "thinking", "thinking": "old gpt words"},
                {"type": "thinking", "thinking": "gpt words"},
                text("ok")
            ])),
            user("more"),
        ];
        messages_turn(&s.h, GPT, &history, false, false).await;
        assert_eq!(
            blobs(&s.gpt.last_body()),
            [GPT_BLOB.to_string(), format!("{GPT_BLOB_LIKE_GROK}{n}")],
            "{signature:?}"
        );
    }
}

/// Reasoning with no text is never looked up by it: all of it would share
/// one key, and a long conversation would read SQLite for each item on every
/// turn. Rows planted under that key show a read.
#[test]
fn empty_summaries_are_never_looked_up_by_text() {
    let db = pill_router_core::storage::Database::open_in_memory().unwrap();
    let ns = SignatureNamespace::Captured;
    let store = ThoughtSignatureStore::new(64, Some(db.clone()));
    let items: Vec<Value> = (0..6)
        .map(|n| reasoning(&format!("rs_{n}"), &[], &format!("{GROK_BLOB}{n}")))
        .collect();
    let empty = signature_key("");
    db.put_signature("claude", &empty, &format!("{GROK_BLOB}0"))
        .unwrap();
    db.put_signature("grok", &empty, "another turn's").unwrap();

    let mut body = json!({"input": items});
    let sent = body.clone();
    sanitize_passthrough_json(
        &mut body,
        ApiDialect::OpenaiResponses,
        ModelFamily::Grok,
        GROK,
        ns,
        &store,
        |_| false,
    );
    assert_eq!(body, sent);

    let sent: Vec<ContentPart> = (0..6)
        .map(|n| ContentPart::Thinking {
            text: String::new(),
            signature: Some(format!("{GROK_BLOB}{n}")),
        })
        .collect();
    let mut req = CanonicalRequest {
        messages: vec![CanonMessage {
            role: Role::Assistant,
            content: sent.clone(),
        }],
        origin: Some(ApiDialect::OpenaiResponses),
        ..Default::default()
    };
    assert_eq!(
        sanitize_signatures(&mut req, ModelFamily::Grok, GROK, ns, &store),
        0
    );
    assert_eq!(req.messages[0].content, sent);
}

/// Reasoning with no summary after a tool call in the same reply is the
/// model's, not the call's signature.
#[tokio::test]
async fn reasoning_after_a_tool_call_is_recorded() {
    for stream in [false, true] {
        let grok = Recorder::default();
        let rec = grok.clone();
        let xai = spawn(Router::new().route(
            "/v1/responses",
            post(move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    let output = json!([
                        {"id": "fc_1", "type": "function_call", "status": "completed",
                            "call_id": "call_1", "name": "f", "arguments": "{}"},
                        reasoning("rs_1", &[], GROK_BLOB_LIKE_GPT)
                    ]);
                    let done = json!({"id": "resp_1", "object": "response", "status": "completed",
                        "model": GROK, "output": output,
                        "usage": {"input_tokens": 9, "output_tokens": 3}});
                    if rec.last_body()["stream"] != true {
                        return json_resp(200, done);
                    }
                    let events = [
                        json!({"type": "response.created", "response": {"id": "resp_1",
                            "model": GROK, "status": "in_progress"}}),
                        json!({"type": "response.output_item.added", "output_index": 0,
                            "item": output[0]}),
                        json!({"type": "response.output_item.done", "output_index": 0,
                            "item": output[0]}),
                        json!({"type": "response.output_item.done", "output_index": 1,
                            "item": output[1]}),
                        json!({"type": "response.completed", "response": done}),
                    ];
                    sse(events
                        .iter()
                        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
                        .collect::<String>())
                }
            }),
        ))
        .await;
        let gpt = Recorder::default();
        let openai = upstream(&gpt, GPT_BLOB, &[]).await;
        let h = Harness::new(
            &[
                provider("xai", "openai_responses", &format!("{xai}/v1"), ""),
                provider("openai", "openai_responses", &format!("{openai}/v1"), ""),
                route(GROK, "xai"),
                route(GPT, "openai"),
            ]
            .concat(),
        );
        let mut input = vec![user("hi")];
        input.extend(turn(&h, GROK, &input, stream, false).await);
        input.push(json!({"type": "function_call_output", "call_id": "call_1", "output": "ok"}));
        turn(&h, GROK, &input, stream, false).await;
        assert_eq!(
            blobs(&grok.last_body()),
            [GROK_BLOB_LIKE_GPT],
            "stream {stream}"
        );
        turn(&h, GPT, &input, stream, false).await;
        assert!(blobs(&gpt.last_body()).is_empty(), "stream {stream}");
    }
}
