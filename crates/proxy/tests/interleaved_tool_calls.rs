//! A Chat Completions upstream may send the tool calls of one turn
//! interleaved, each delta tagged with its call's `index`. Every client gets
//! each call whole, in order, with its own arguments. The tests use the
//! public API only, so they run unchanged against the code before the change.

mod common;

use axum::Router;
use axum::routing::post;
use common::*;
use pill_router_core::ApiDialect;
use pill_router_proxy::canonical::StreamEvent;
use pill_router_proxy::dialect::decoder_for;
use pill_router_proxy::sse::SseFrame;
use serde_json::{Value, json};

/// A stream chunk with these `tool_calls`.
fn calls(tcs: Value) -> Value {
    json!({"id": "c", "model": "up", "choices": [{"index": 0, "delta": {"tool_calls": tcs}}]})
}

fn start(index: u64, id: &str, args: &str) -> Value {
    calls(json!([{"index": index, "id": id, "type": "function",
        "function": {"name": format!("fn_{id}"), "arguments": args}}]))
}

fn args(index: u64, a: &str) -> Value {
    calls(json!([{"index": index, "function": {"arguments": a}}]))
}

fn content(t: &str) -> Value {
    json!({"id": "c", "model": "up", "choices": [{"index": 0, "delta": {"content": t}}]})
}

fn finish() -> Value {
    json!({"id": "c", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})
}

fn done() -> Value {
    json!("[DONE]")
}

fn data(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_string)
}

/// The events of each chunk, without the `MessageStart` of the first.
fn decode(chunks: &[Value]) -> Vec<Vec<StreamEvent>> {
    let mut d = decoder_for(ApiDialect::OpenaiChat);
    chunks
        .iter()
        .map(|c| {
            let mut evs = d.frame(&SseFrame {
                event: None,
                data: data(c),
            });
            evs.retain(|e| !matches!(e, StreamEvent::MessageStart { .. }));
            evs
        })
        .collect()
}

fn s(id: &str) -> StreamEvent {
    StreamEvent::ToolCallStart {
        id: id.into(),
        name: format!("fn_{id}"),
    }
}

fn a(id: &str, arguments: &str) -> StreamEvent {
    StreamEvent::ToolCallDelta {
        id: id.into(),
        arguments: arguments.into(),
    }
}

fn t(text: &str) -> StreamEvent {
    StreamEvent::TextDelta { text: text.into() }
}

fn stop() -> StreamEvent {
    StreamEvent::Stop {
        reason: "tool_use".into(),
    }
}

/// A sign of life, not output: held bytes count once they are handed out.
const HELD: StreamEvent = StreamEvent::Keepalive;

/// Two calls whose arguments arrive in turns.
fn two() -> Vec<Value> {
    vec![
        start(0, "a", "{\"x\":"),
        start(1, "b", "{\"y\":"),
        args(0, "\"}\""),
        args(1, "2"),
        args(0, "}"),
        args(1, "}"),
    ]
}

const TWO: [(&str, &str); 2] = [("a", "{\"x\":\"}\"}"), ("b", "{\"y\":2}")];

#[test]
fn a_call_is_held_until_the_one_before_it_is_whole() {
    let mut chunks = two();
    chunks.push(finish());
    assert_eq!(
        decode(&chunks),
        [
            vec![s("a"), a("a", "{\"x\":")],
            vec![HELD],
            // The bracket inside the string ends nothing.
            vec![a("a", "\"}\"")],
            vec![HELD],
            vec![a("a", "}"), s("b"), a("b", "{\"y\":2")],
            vec![a("b", "}")],
            vec![stop()],
        ]
    );
}

#[test]
fn three_calls_come_out_in_order() {
    assert_eq!(
        decode(&[
            calls(json!([
                {"index": 0, "id": "a", "function": {"name": "fn_a", "arguments": "["}},
                {"index": 1, "id": "b", "function": {"name": "fn_b", "arguments": "{}"}},
                {"index": 2, "id": "c", "function": {"name": "fn_c", "arguments": "{\"z\""}}
            ])),
            args(2, ":"),
            args(0, "]"),
            args(2, "3}"),
            finish(),
        ]),
        [
            vec![s("a"), a("a", "[")],
            vec![HELD],
            // `b` is whole already, so `c` follows it at once.
            vec![a("a", "]"), s("b"), a("b", "{}"), s("c"), a("c", "{\"z\":")],
            vec![a("c", "3}")],
            vec![stop()],
        ]
    );
}

#[test]
fn a_call_with_empty_arguments_holds_the_next() {
    // Its arguments come late.
    assert_eq!(
        decode(&[
            start(0, "a", ""),
            start(1, "b", "{}"),
            args(0, "{\"x\":1}"),
            finish(),
        ]),
        [
            vec![s("a")],
            vec![HELD],
            vec![a("a", "{\"x\":1}"), s("b"), a("b", "{}")],
            vec![stop()],
        ]
    );
    // They never come: the next call, and the text after it, keep their
    // order and arrive before the stop.
    assert_eq!(
        decode(&[
            start(0, "a", ""),
            start(1, "b", "{}"),
            content("hi"),
            finish(),
        ]),
        [
            vec![s("a")],
            vec![HELD],
            vec![HELD],
            vec![s("b"), a("b", "{}"), t("hi"), stop()],
        ]
    );
}

#[test]
fn held_calls_are_released_when_done_ends_the_reply() {
    let mut chunks = two();
    chunks.truncate(4);
    chunks.push(done());
    assert_eq!(
        decode(&chunks).last().unwrap(),
        &[s("b"), a("b", "{\"y\":2"), stop()]
    );
}

#[test]
fn an_error_releases_held_calls_first() {
    let evs = decode(&[
        start(0, "a", "{"),
        start(1, "b", "{}"),
        json!({"error": {"message": "boom", "type": "server_error"}}),
    ]);
    assert_eq!(evs[2][..2], [s("b"), a("b", "{}")]);
    assert!(matches!(evs[2][2], StreamEvent::Error { .. }));
}

/// Space after a whole value is not another call's arguments.
#[test]
fn trailing_space_never_reaches_the_next_call() {
    assert_eq!(
        decode(&[
            start(0, "a", "{}"),
            start(1, "b", "{\"y\":\""),
            args(0, "\n"),
            args(1, "k\"}"),
            finish(),
        ]),
        [
            vec![s("a"), a("a", "{}")],
            vec![s("b"), a("b", "{\"y\":\"")],
            vec![HELD],
            vec![a("b", "k\"}")],
            vec![stop()],
        ]
    );
}

/// Calls sent one after another give the same events, chunk by chunk, as
/// before calls were ever held.
#[test]
fn sequential_calls_are_never_held() {
    // One call after another, each with its own index.
    assert_eq!(
        decode(&[
            content("on it"),
            start(0, "a", ""),
            args(0, "{\"x\""),
            args(0, ":{\"k\":[1]}}"),
            start(1, "b", ""),
            args(1, "{\"q\":\"\\\"}\"}"),
            start(2, "c", "null"),
            start(3, "d", "{}"),
            content("bye"),
            finish(),
            done(),
        ]),
        [
            vec![t("on it")],
            vec![s("a")],
            vec![a("a", "{\"x\"")],
            vec![a("a", ":{\"k\":[1]}}")],
            vec![s("b")],
            vec![a("b", "{\"q\":\"\\\"}\"}")],
            vec![s("c"), a("c", "null")],
            vec![s("d"), a("d", "{}")],
            vec![t("bye")],
            vec![stop()],
            vec![],
        ]
    );
    // An upstream that gives every call the same index (or none): a new id
    // ends the call before it, whole or not.
    let bare = |id: &str, args: &str| {
        calls(json!([{"id": id,
            "function": {"name": format!("fn_{id}"), "arguments": args}}]))
    };
    assert_eq!(
        decode(&[
            bare("a", ""),
            bare("b", "{\"y\""),
            bare("c", "{}"),
            finish()
        ]),
        [
            vec![s("a")],
            vec![s("b"), a("b", "{\"y\"")],
            vec![s("c"), a("c", "{}")],
            vec![stop()],
        ]
    );
    // Arguments at an index no call started at.
    assert_eq!(decode(&[args(4, "{}")]), [vec![a("", "{}")]]);
}

/// Content inside a call's arguments comes after the call: a writer would
/// close the call for it.
#[test]
fn content_inside_the_arguments_waits_for_the_call() {
    for (head, tail) in [("{\"x\":", "1}"), ("\"k", "\""), ("[", "]"), ("tr", "ue")] {
        assert_eq!(
            decode(&[
                start(0, "a", head),
                content("\n"),
                args(0, tail),
                content("bye"),
                finish(),
            ]),
            [
                vec![s("a"), a("a", head)],
                vec![HELD],
                vec![a("a", tail), t("\n")],
                vec![t("bye")],
                vec![stop()],
            ],
            "{head}"
        );
    }
    // Arguments that have not begun, or that may be whole, hold no content.
    for head in ["1", "-2.5e", " "] {
        assert_eq!(
            decode(&[start(0, "a", head), content("hi"), finish()]),
            [vec![s("a"), a("a", head)], vec![t("hi")], vec![stop()]],
            "{head}"
        );
    }
    assert_eq!(
        decode(&[start(0, "a", ""), content("hi"), finish()]),
        [vec![s("a")], vec![t("hi")], vec![stop()]]
    );
    // The arguments never end: the content still comes, before the stop.
    assert_eq!(
        decode(&[start(0, "a", "{"), content("hi"), finish()])[2],
        [t("hi"), stop()]
    );
}

/// The end of the reply releases every call, whole or not. A late delta of
/// one that is no longer the last would land on another call.
#[test]
fn a_late_delta_never_reaches_a_later_call() {
    let evs = decode(&[
        start(0, "a", "{"),
        start(1, "b", "{"),
        finish(),
        args(0, "}"),
        args(1, "}"),
    ]);
    assert_eq!(evs[2], [s("b"), a("b", "{"), stop()]);
    assert_eq!(evs[3], [HELD]);
    assert_eq!(evs[4], [a("b", "}")]);
}

/// Some upstreams send `finish_reason: ""` with every chunk: it ends nothing.
#[test]
fn an_empty_finish_reason_releases_nothing() {
    let mut chunks = two();
    for c in &mut chunks {
        c["choices"][0]["finish_reason"] = json!("");
    }
    chunks.push(finish());
    let evs: Vec<StreamEvent> = decode(&chunks)
        .concat()
        .into_iter()
        .filter(|e| {
            matches!(
                e,
                StreamEvent::ToolCallStart { .. } | StreamEvent::ToolCallDelta { .. }
            )
        })
        .collect();
    assert_eq!(
        evs,
        [
            s("a"),
            a("a", "{\"x\":"),
            a("a", "\"}\""),
            a("a", "}"),
            s("b"),
            a("b", "{\"y\":2"),
            a("b", "}"),
        ]
    );
}

// ------------------------------------------------------------- end to end

const MODEL: &str = "chat-only-model";

/// What `path` answers when the Chat upstream streams `chunks`.
async fn ask(path: &str, stream: bool, chunks: &[Value]) -> Vec<u8> {
    let body: String = chunks
        .iter()
        .map(|c| format!("data: {}\n\n", data(c)))
        .collect();
    let base = spawn(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let body = body.clone();
            async move { sse(body) }
        }),
    ))
    .await;
    let h = Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "up"
        dialect = "openai_chat"
        base_url = "{base}/v1"

        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["up"] }}
        "#
    ));
    h.add_key("up", "sk-test-up-000000001");
    let req = if path == "/v1/responses" {
        json!({"model": MODEL, "stream": stream, "input": "go"})
    } else {
        json!({"model": MODEL, "stream": stream, "max_tokens": 64,
            "messages": [{"role": "user", "content": "go"}]})
    };
    let (status, _, out) = h.post(path, req).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    out.to_vec()
}

/// `(call id, arguments)` of each call a Responses client streams: from the
/// deltas, which must agree with the finished items and the terminal output.
async fn responses_calls(chunks: &[Value]) -> Vec<(String, String)> {
    let out = ask("/v1/responses", true, chunks).await;
    let fr: Vec<Value> = frames(&out).into_iter().map(|(_, v)| v).collect();
    let of = |ty: &'static str| fr.iter().filter(move |f| f["type"] == ty);
    let mut got = Vec::new();
    for item in of("response.output_item.done")
        .map(|f| &f["item"])
        .filter(|i| i["type"] == "function_call")
    {
        let deltas: String = of("response.function_call_arguments.delta")
            .filter(|f| f["item_id"] == item["id"])
            .map(|f| f["delta"].as_str().unwrap())
            .collect();
        assert_eq!(item["arguments"], deltas);
        got.push((item["call_id"].as_str().unwrap().to_string(), deltas));
    }
    if let Some(last) = of("response.completed").next() {
        let items: Vec<&Value> = of("response.output_item.done")
            .map(|f| &f["item"])
            .collect();
        assert_eq!(json!(items), last["response"]["output"]);
    }
    got
}

/// `(call id, arguments)` of each `tool_use` block an Anthropic client streams.
async fn anthropic_calls(chunks: &[Value]) -> Vec<(String, String)> {
    let out = ask("/v1/messages", true, chunks).await;
    let fr: Vec<Value> = frames(&out).into_iter().map(|(_, v)| v).collect();
    fr.iter()
        .filter(|f| f["content_block"]["type"] == "tool_use")
        .map(|b| {
            let json = fr
                .iter()
                .filter(|f| f["type"] == "content_block_delta" && f["index"] == b["index"])
                .map(|f| f["delta"]["partial_json"].as_str().unwrap())
                .collect();
            (b["content_block"]["id"].as_str().unwrap().into(), json)
        })
        .collect()
}

fn owned(want: &[(&str, &str)]) -> Vec<(String, String)> {
    want.iter()
        .map(|(i, a)| (i.to_string(), a.to_string()))
        .collect()
}

/// `body` ended by a finish reason, and by `[DONE]` alone.
fn endings(body: Vec<Value>) -> [Vec<Value>; 2] {
    [vec![finish(), done()], vec![done()]].map(|end| body.iter().cloned().chain(end).collect())
}

/// Upstream chunks, and the `(call id, arguments)` a client must get.
type Reply = (Vec<Value>, Vec<(&'static str, &'static str)>);

fn replies() -> Vec<Reply> {
    vec![
        (two(), TWO.to_vec()),
        (
            vec![
                start(0, "a", "{\"x\":"),
                start(1, "b", ""),
                start(2, "c", "{"),
                args(2, "}"),
                args(1, "{\"y\":2}"),
                args(0, "1}"),
            ],
            vec![("a", "{\"x\":1}"), ("b", "{\"y\":2}"), ("c", "{}")],
        ),
        (
            vec![
                start(0, "a", ""),
                start(1, "b", "{\"y\":2}"),
                args(0, "{\"x\":1}"),
            ],
            vec![("a", "{\"x\":1}"), ("b", "{\"y\":2}")],
        ),
        // Text inside the arguments of a call.
        (
            vec![
                start(0, "a", "{\"x\":"),
                content("\n"),
                args(0, "1}"),
                start(1, "b", "{}"),
            ],
            vec![("a", "{\"x\":1}"), ("b", "{}")],
        ),
        // One after another: nothing to put right.
        (
            vec![
                start(0, "a", ""),
                args(0, "{\"x\":1}"),
                start(1, "b", ""),
                args(1, "{\"y\":2}"),
            ],
            vec![("a", "{\"x\":1}"), ("b", "{\"y\":2}")],
        ),
    ]
}

#[tokio::test]
async fn a_responses_client_gets_each_call_its_own_arguments() {
    for (body, want) in replies() {
        for chunks in endings(body) {
            assert_eq!(responses_calls(&chunks).await, owned(&want), "{chunks:?}");
        }
    }
}

#[tokio::test]
async fn an_anthropic_client_gets_every_argument() {
    for (body, want) in replies() {
        for chunks in endings(body) {
            assert_eq!(anthropic_calls(&chunks).await, owned(&want), "{chunks:?}");
        }
    }
}

/// Text inside a call's arguments reaches the client whole, after the call.
#[tokio::test]
async fn text_inside_a_call_follows_it() {
    let chunks = [
        start(0, "a", "{\"x\":"),
        content("\n"),
        args(0, "1}"),
        finish(),
        done(),
    ];
    let out = ask("/v1/responses", true, &chunks).await;
    let last = frames(&out).pop().unwrap().1;
    assert_eq!(last["type"], "response.completed");
    let output = &last["response"]["output"];
    assert_eq!(output[0]["arguments"], "{\"x\":1}", "{output}");
    assert_eq!(output[1]["content"][0]["text"], "\n", "{output}");

    let out = ask("/v1/messages", true, &chunks).await;
    let blocks: Vec<Value> = frames(&out)
        .into_iter()
        .filter(|(_, f)| f["type"] == "content_block_start")
        .map(|(_, f)| f["content_block"]["type"].clone())
        .collect();
    assert_eq!(blocks, ["tool_use", "text"]);
}

/// A translated stream holds back 32 MiB at most: past it the reply ends with
/// an error, and nothing that was held is sent. A client of the upstream's
/// own wire gets the bytes as they came, however long the reply.
#[tokio::test]
async fn a_stream_that_holds_too_much_ends_with_an_error() {
    let mut chunks = vec![start(0, "a", "{"), start(1, "b", "{}")];
    let mib = "x".repeat(1024 * 1024);
    chunks.extend((0..33).map(|_| content(&mib)));
    chunks.extend([args(0, "}"), finish(), done()]);
    for path in ["/v1/responses", "/v1/messages"] {
        let out = String::from_utf8(ask(path, true, &chunks).await).unwrap();
        // Not the reply itself in the message: it is long.
        assert!(out.len() < 64 * 1024, "{path}: {} bytes", out.len());
        assert!(out.contains("exceeded maximum buffered size"), "{out}");
        assert!(out.contains("fn_a") && !out.contains("fn_b"), "{out}");
        for end in ["response.completed", "output_item.done", "message_stop"] {
            assert!(!out.contains(end), "{out}");
        }
    }
    let sent: String = chunks
        .iter()
        .map(|c| format!("data: {}\n\n", data(c)))
        .collect();
    let out = ask("/v1/chat/completions", true, &chunks).await;
    assert!(out == sent.as_bytes(), "{} bytes", out.len());
}

/// The connection closes with no finish reason and no `[DONE]`: the reply is
/// cut off, and the client still gets what came before the error.
#[tokio::test]
async fn a_cut_off_stream_still_hands_out_held_calls() {
    let mut chunks = two();
    chunks.truncate(4);
    let want = owned(&[("a", "{\"x\":\"}\""), ("b", "{\"y\":2")]);
    assert_eq!(anthropic_calls(&chunks).await, want);
}

#[tokio::test]
async fn a_whole_reply_is_assembled_from_interleaved_calls() {
    let mut chunks = two();
    chunks.extend([finish(), done()]);
    let out: Value = serde_json::from_slice(&ask("/v1/responses", false, &chunks).await).unwrap();
    let got: Vec<(String, String)> = out["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["call_id"].as_str().unwrap().into(),
                i["arguments"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(got, owned(&TWO));
}
