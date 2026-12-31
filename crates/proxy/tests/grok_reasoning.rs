//! Grok's encrypted reasoning on the Responses API: every turn's comes back
//! to Grok as xAI sent it, and never crosses between Grok and GPT models.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::post;
use common::*;
use pill_router_core::ModelFamily;
use pill_router_core::signatures::{SignatureNamespace, signature_key};
use serde_json::{Value, json};

const GROK: &str = "grok-4.7";
const GPT: &str = "gpt-6-astra";
/// The shapes xAI and OpenAI send.
const GROK_BLOB: &str = "Hfq+g7jQ4QfQnY";
const GPT_BLOB: &str = "gAAAAABpZ0x4QfQnY";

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
/// `n`th request's reasoning, then a message. Streamed if asked.
fn reply(n: usize, model: &str, blob: &str, summary: &[&str], stream: bool) -> Response {
    let output = vec![
        reasoning(&format!("rs_{n}"), summary, &format!("{blob}{n}")),
        message(&format!("msg_{n}"), &format!("answer {n}")),
    ];
    let done = json!({"id": format!("resp_{n}"), "object": "response", "status": "completed",
        "model": model, "output": output, "usage": {"input_tokens": 9, "output_tokens": 3}});
    if !stream {
        return json_resp(200, done);
    }
    let mut events = vec![json!({"type": "response.created",
        "response": {"id": format!("resp_{n}"), "model": model, "status": "in_progress"}})];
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
    let (grok, gpt) = (Recorder::default(), Recorder::default());
    let xai = upstream(&grok, GROK_BLOB, summary).await;
    let openai = upstream(&gpt, GPT_BLOB, summary).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "xai"
        dialect = "openai_responses"
        base_url = "{xai}/v1"
        {extra}

        [[api_providers]]
        id = "openai"
        dialect = "openai_responses"
        base_url = "{openai}/v1"

        [[models]]
        model = "{GROK}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["xai"] }}

        [[models]]
        model = "{GPT}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["openai"] }}
        "#
    );
    Setup {
        h: Harness::new(&toml),
        grok,
        gpt,
    }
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

/// A body the router rebuilds (images inlined for the provider) keeps to the
/// same rules.
#[tokio::test]
async fn a_rebuilt_request_keeps_only_groks_reasoning() {
    let s = setup("transforms = { inline_remote_images = true }", &[]).await;
    let mut input = vec![user("hi")];
    for model in [GROK, GPT, GROK] {
        let output = turn(&s.h, model, &input, false, false).await;
        input.extend(output);
        input.push(user("more"));
    }
    turn(&s.h, GROK, &input, false, false).await;
    assert_eq!(
        blobs(&s.grok.last_body()),
        vec![format!("{GROK_BLOB}1"), format!("{GROK_BLOB}2")]
    );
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
