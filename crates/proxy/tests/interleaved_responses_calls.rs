//! A Responses upstream may send the function calls of one turn interleaved,
//! and other output between the argument deltas of a call. A translated
//! client gets each call whole, in order, with its own arguments. The tests
//! use the public API only, so they run unchanged against the code before the
//! change.

mod common;

use axum::Router;
use axum::routing::post;
use common::*;
use pill_router_core::ApiDialect;
use pill_router_proxy::canonical::StreamEvent;
use pill_router_proxy::dialect::{assemble, decoder_for, writer_for};
use pill_router_proxy::sse::{SseFrame, SseParser};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::{Value, json};

// --------------------------------------------------------------- upstream

fn created() -> Value {
    json!({"type": "response.created", "response": {"id": "r", "model": "up", "output": []}})
}

fn ended(status: &str) -> Value {
    json!({"type": format!("response.{status}"), "response": {"id": "r", "status": status,
        "output": [], "usage": {"input_tokens": 3, "output_tokens": 4}}})
}

/// The function call `id` as an output item with these arguments.
fn item(id: &str, args: &str) -> Value {
    json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": id,
        "name": format!("fn_{id}"), "arguments": args})
}

fn added(out: u64, id: &str) -> Value {
    json!({"type": "response.output_item.added", "output_index": out, "item": item(id, "")})
}

fn args(out: u64, id: &str, delta: &str) -> Value {
    json!({"type": "response.function_call_arguments.delta", "output_index": out,
        "item_id": format!("fc_{id}"), "delta": delta})
}

fn args_done(out: u64, id: &str, args: &str) -> Value {
    json!({"type": "response.function_call_arguments.done", "output_index": out,
        "item_id": format!("fc_{id}"), "arguments": args})
}

fn item_done(out: u64, item: Value) -> Value {
    json!({"type": "response.output_item.done", "output_index": out, "item": item})
}

fn call_done(out: u64, id: &str, args: &str) -> Value {
    item_done(out, item(id, args))
}

fn text(t: &str) -> Value {
    json!({"type": "response.output_text.delta", "item_id": "msg", "delta": t})
}

fn summary(t: &str) -> Value {
    json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs", "delta": t})
}

/// The end of a reasoning item whose summary streamed.
fn signed(out: u64, sig: &str) -> Value {
    item_done(
        out,
        json!({"type": "reasoning", "id": "rs", "summary": [], "encrypted_content": sig}),
    )
}

fn search() -> Value {
    json!({"type": "web_search_call", "id": "ws", "status": "completed"})
}

fn image() -> Value {
    json!({"type": "image_generation_call", "id": "ig", "result": "AAAA"})
}

// ----------------------------------------------------------------- events

/// The events of each frame, without the `MessageStart` of the first.
fn decode(frames: &[Value]) -> Vec<Vec<StreamEvent>> {
    let mut d = decoder_for(ApiDialect::OpenaiResponses);
    frames
        .iter()
        .map(|f| {
            let mut evs = d.frame(&SseFrame {
                event: None,
                data: f.to_string(),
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

fn think(text: &str) -> StreamEvent {
    StreamEvent::ThinkingDelta { text: text.into() }
}

fn sig(s: &str) -> StreamEvent {
    StreamEvent::SignatureDelta {
        signature: s.into(),
    }
}

/// A sign of life, not output: held bytes count once they are handed out.
const HELD: StreamEvent = StreamEvent::Keepalive;

const NONE: Vec<StreamEvent> = Vec::new();

fn is_end(e: &StreamEvent) -> bool {
    matches!(
        e,
        StreamEvent::Usage { .. } | StreamEvent::Stop { .. } | StreamEvent::Error { .. }
    )
}

/// What OpenAI sends, one item after another: every event comes out in its
/// own frame, none held, none added.
#[test]
fn sequential_calls_are_never_held() {
    let evs = decode(&[
        created(),
        summary("plan"),
        signed(0, "enc"),
        text("on it"),
        item_done(
            1,
            json!({"type": "message", "content": [{"type": "output_text", "text": "on it"}]}),
        ),
        added(2, "a"),
        args(2, "a", "{\"x\""),
        args(2, "a", ":1}"),
        args_done(2, "a", "{\"x\":1}"),
        call_done(2, "a", "{\"x\":1}"),
        added(3, "b"),
        args(3, "b", "{}"),
        args_done(3, "b", "{}"),
        call_done(3, "b", "{}"),
        // A call without arguments ends all the same.
        added(4, "c"),
        args_done(4, "c", ""),
        call_done(4, "c", ""),
        item_done(5, search()),
        added(6, "d"),
        args(6, "d", "1"),
        args_done(6, "d", "1"),
        call_done(6, "d", "1"),
        text("bye"),
        ended("completed"),
    ]);
    assert_eq!(
        evs[..evs.len() - 1],
        [
            NONE,
            vec![think("plan")],
            vec![sig("enc"), StreamEvent::Progress],
            vec![t("on it")],
            NONE,
            vec![s("a")],
            vec![a("a", "{\"x\"")],
            vec![a("a", ":1}")],
            NONE,
            NONE,
            vec![s("b")],
            vec![a("b", "{}")],
            NONE,
            NONE,
            vec![s("c")],
            NONE,
            NONE,
            vec![StreamEvent::RawItem { item: search() }],
            vec![s("d")],
            vec![a("d", "1")],
            NONE,
            NONE,
            vec![t("bye")],
        ]
    );
    assert!(evs.last().unwrap().contains(&StreamEvent::Stop {
        reason: "tool_use".into()
    }));
}

#[test]
fn a_call_is_held_until_the_one_before_it_ends() {
    // Its JSON is whole, `arguments.done` or `output_item.done`: the first of
    // the three ends it.
    let number = args_done(0, "a", "1");
    let item = call_done(0, "a", "1");
    for (head, end, last) in [
        ("{\"x\":", args(0, "a", "1}"), vec![a("a", "1}")]),
        ("1", number, vec![]),
        ("1", item, vec![]),
    ] {
        let evs = decode(&[
            added(0, "a"),
            added(1, "b"),
            args(0, "a", head),
            args(1, "b", "{\"y\":"),
            end,
            args(1, "b", "2}"),
        ]);
        let released = [last, vec![s("b"), a("b", "{\"y\":")]].concat();
        assert_eq!(
            evs,
            [
                vec![s("a")],
                vec![HELD],
                vec![a("a", head)],
                vec![HELD],
                released,
                vec![a("b", "2}")],
            ],
            "{head}"
        );
    }
}

/// Everything that would close the call in a writer waits for its end, in
/// the order it came. `Progress` alone never waits.
#[test]
fn content_inside_a_call_follows_it() {
    for (head, tail) in [("{\"x\":", "1}"), ("", "{}"), ("1", "2")] {
        let evs = decode(&[
            added(0, "a"),
            args(0, "a", head),
            text("one"),
            summary("why"),
            signed(1, "enc"),
            json!({"type": "response.refusal.delta", "delta": "no"}),
            item_done(2, search()),
            item_done(3, image()),
            args(0, "a", tail),
            args_done(0, "a", &format!("{head}{tail}")),
            text("two"),
        ]);
        let all: Vec<StreamEvent> = evs
            .concat()
            .into_iter()
            .filter(|e| *e != HELD && *e != StreamEvent::Progress && *e != a("a", ""))
            .collect();
        let mut want = vec![s("a")];
        want.extend(
            [head, tail]
                .iter()
                .filter(|x| !x.is_empty())
                .map(|x| a("a", x)),
        );
        want.extend([
            t("one"),
            think("why"),
            sig("enc"),
            StreamEvent::RefusalDelta { text: "no".into() },
            StreamEvent::RawItem { item: search() },
            StreamEvent::ImageOutput {
                media_type: "image/png".into(),
                data: "AAAA".into(),
            },
            t("two"),
        ]);
        assert_eq!(all, want, "{head}");
        assert_eq!(evs[2], [HELD]);
        assert_eq!(evs[4], [StreamEvent::Progress]);
        assert_eq!(evs[6], [HELD]);
    }
}

/// Arguments that only the done events carry are taken from them, once.
#[test]
fn arguments_without_deltas_come_from_the_done_events() {
    let full = "{\"x\":1}";
    for ends in [
        vec![args_done(0, "a", full)],
        vec![call_done(0, "a", full)],
        vec![args_done(0, "a", full), call_done(0, "a", full)],
    ] {
        let frames = [vec![added(0, "a")], ends, vec![added(1, "b")]].concat();
        assert_eq!(
            decode(&frames).concat(),
            [s("a"), a("a", full), s("b")],
            "{frames:?}"
        );
    }
    // Held behind another call.
    assert_eq!(
        decode(&[
            added(0, "a"),
            added(1, "b"),
            args_done(1, "b", full),
            call_done(1, "b", full),
            args(0, "a", "{}"),
        ])
        .concat(),
        [s("a"), HELD, HELD, a("a", "{}"), s("b"), a("b", full)]
    );
}

/// Whatever ends the reply, what is held comes first.
#[test]
fn the_end_of_the_reply_releases_held_calls_first() {
    let ends = [
        ended("completed"),
        ended("incomplete"),
        json!({"type": "response.failed", "response": {"error": {"code": "x", "message": "y"}}}),
        json!({"type": "error", "code": "x", "message": "y"}),
    ];
    for end in ends {
        let evs = decode(&[
            added(0, "a"),
            args(0, "a", "{"),
            added(1, "b"),
            args(1, "b", "{}"),
            text("hi"),
            end.clone(),
        ]);
        let last = evs.last().unwrap();
        assert_eq!(last[..3], [s("b"), a("b", "{}"), t("hi")], "{end}");
        assert!(last.len() > 3 && last[3..].iter().all(is_end), "{last:?}");
    }
}

/// Some upstreams give an item no id, or another one in each event: its
/// `output_index` tells the calls apart too.
#[test]
fn calls_are_told_apart_by_output_index_without_a_steady_item_id() {
    for unsteady in [false, true] {
        let mut frames = [
            added(0, "a"),
            added(1, "b"),
            args(0, "a", "{\"x\":"),
            args(1, "b", "{}"),
            args(0, "a", "1}"),
        ];
        for (n, f) in frames.iter_mut().enumerate() {
            let id = unsteady.then(|| json!(format!("opaque_{n}")));
            if let Some(item) = f.get_mut("item") {
                item["id"] = id.unwrap_or(Value::Null);
            } else {
                f["item_id"] = id.unwrap_or(Value::Null);
            }
        }
        let evs: Vec<StreamEvent> = decode(&frames)
            .concat()
            .into_iter()
            .filter(|e| *e != HELD)
            .collect();
        assert_eq!(
            evs,
            [
                s("a"),
                a("a", "{\"x\":"),
                a("a", "1}"),
                s("b"),
                a("b", "{}")
            ],
            "unsteady: {unsteady}"
        );
    }
}

/// A caller that writes no event gets each one as it is read.
#[test]
fn stop_holding_hands_out_everything_as_it_comes() {
    let mut d = decoder_for(ApiDialect::OpenaiResponses);
    let mut read = |v: Value| {
        d.frame(&SseFrame {
            event: None,
            data: v.to_string(),
        })
    };
    read(added(0, "a"));
    read(args(0, "a", "{"));
    read(added(1, "b"));
    read(signed(2, "enc"));
    assert_eq!(d.held_bytes(), "b".len() + "fn_b".len() + "enc".len());
    assert_eq!(d.stop_holding(), [s("b"), sig("enc")]);
    assert_eq!(d.held_bytes(), 0);
    let mut read = |v: Value| {
        d.frame(&SseFrame {
            event: None,
            data: v.to_string(),
        })
    };
    assert_eq!(read(args(0, "a", "}")), [a("a", "}")]);
    assert_eq!(read(args(1, "b", "{")), [a("b", "{")]);
    assert_eq!(read(text("hi")), [t("hi")]);
    assert_eq!(d.finish(), []);
}

// ---------------------------------------------------------------- clients

/// What a client got of a reply, in order.
#[derive(Debug, Clone, PartialEq)]
enum Got {
    Call(String, String),
    Text(String),
}

fn push_text(got: &mut Vec<Got>, t: &str) {
    match got.last_mut() {
        Some(Got::Text(have)) => have.push_str(t),
        _ => got.push(Got::Text(t.into())),
    }
}

/// The calls of `got` in order, and all its text in order.
fn split(got: &[Got]) -> (Vec<(String, String)>, String) {
    let mut calls = Vec::new();
    let mut text = String::new();
    for g in got {
        match g {
            Got::Call(id, args) => calls.push((id.clone(), args.clone())),
            Got::Text(t) => text.push_str(t),
        }
    }
    (calls, text)
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_else(|| panic!("{v}")).to_string()
}

/// The reply in a Responses `output`, or an Anthropic `content`.
fn whole(items: &Value) -> Vec<Got> {
    let mut got = Vec::new();
    for i in items.as_array().unwrap() {
        match i["type"].as_str().unwrap() {
            "function_call" => got.push(Got::Call(str_of(&i["call_id"]), str_of(&i["arguments"]))),
            "tool_use" => got.push(Got::Call(str_of(&i["id"]), i["input"].to_string())),
            "message" => push_text(&mut got, i["content"][0]["text"].as_str().unwrap()),
            "text" => push_text(&mut got, i["text"].as_str().unwrap()),
            other => panic!("{other}"),
        }
    }
    got
}

/// The reply a client puts together from the deltas of its stream.
fn streamed(client: ApiDialect, bytes: &[u8]) -> Vec<Got> {
    let mut got = Vec::new();
    for f in SseParser::new().push(bytes) {
        let v: Value = serde_json::from_str(&f.data).unwrap();
        let mut more = |delta: &Value| {
            let Some(Got::Call(_, args)) = got.last_mut() else {
                panic!("arguments outside a call: {v}");
            };
            args.push_str(delta.as_str().unwrap());
        };
        match (client, v["type"].as_str().unwrap()) {
            (_, "response.function_call_arguments.delta") => more(&v["delta"]),
            (_, "content_block_delta") if v["delta"]["type"] == "input_json_delta" => {
                more(&v["delta"]["partial_json"]);
            }
            (_, "response.output_item.added") if v["item"]["type"] == "function_call" => {
                got.push(Got::Call(str_of(&v["item"]["call_id"]), String::new()));
            }
            (_, "content_block_start") if v["content_block"]["type"] == "tool_use" => {
                got.push(Got::Call(str_of(&v["content_block"]["id"]), String::new()));
            }
            (_, "response.output_text.delta") => {
                push_text(&mut got, v["delta"].as_str().unwrap());
            }
            (_, "content_block_delta") if v["delta"]["type"] == "text_delta" => {
                push_text(&mut got, v["delta"]["text"].as_str().unwrap());
            }
            // The terminal event says the same as the deltas.
            (ApiDialect::OpenaiResponses, "response.completed") => {
                assert_eq!(whole(&v["response"]["output"]), got);
            }
            _ => {}
        }
    }
    got
}

/// Cut `s` into random pieces.
fn pieces(rng: &mut StdRng, s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        let n = rng.gen_range(1..=rest.len());
        out.push(rest[..n].to_string());
        rest = &rest[n..];
    }
    out
}

/// Any interleaving of calls and text gives every call its own whole
/// arguments, the calls in the order they started and the text in its order.
#[test]
fn any_interleaving_keeps_calls_whole_and_text_in_order() {
    for seed in 0..500 {
        let mut rng = StdRng::seed_from_u64(seed);
        let n = rng.gen_range(1..=4u64);
        let mut want = Vec::new();
        // What is still to be sent: each queue in order, any queue next.
        let mut queues: Vec<Vec<Value>> = Vec::new();
        for i in 0..n {
            let id = format!("c{i}");
            // Brackets and quotes inside strings, and nesting.
            let full = match rng.gen_range(0..4) {
                0 => "{}".to_string(),
                1 => json!({"k": i, "s": "}\"]{\\"}).to_string(),
                2 => json!({"a": [{"b": [i, null]}, "x"], "c": {}}).to_string(),
                _ => json!({"path": "a b/c", "n": -1.5e3}).to_string(),
            };
            want.push((id.clone(), full.clone()));
            let mut q = vec![added(i, &id)];
            let deltas = rng.gen_bool(0.85);
            if deltas {
                q.extend(pieces(&mut rng, &full).iter().map(|p| args(i, &id, p)));
            }
            // An upstream may leave out either done event, or both when the
            // arguments streamed.
            let end = rng.gen_range(0..4);
            if end == 1 || end == 3 {
                q.push(args_done(i, &id, &full));
            }
            if end == 2 || end == 3 || (end == 0 && !deltas) {
                q.push(call_done(i, &id, &full));
            }
            queues.push(q);
        }
        let words: Vec<String> = (0..rng.gen_range(0..5)).map(|w| format!("w{w} ")).collect();
        queues.push(words.iter().map(|w| text(w)).collect());

        let mut frames = vec![created()];
        let mut order = Vec::new();
        while queues.iter().any(|q| !q.is_empty()) {
            let k = rng.gen_range(0..queues.len());
            if queues[k].is_empty() {
                continue;
            }
            let f = queues[k].remove(0);
            if f["type"] == "response.output_item.added" {
                order.push(k);
            }
            frames.push(f);
        }
        frames.push(ended("completed"));
        let want: Vec<(String, String)> = order.iter().map(|&k| want[k].clone()).collect();
        let words = words.concat();

        let evs = decode(&frames).concat();
        for client in [ApiDialect::OpenaiResponses, ApiDialect::AnthropicMessages] {
            let what = || format!("seed {seed}, {client:?}: {frames:#?}");
            let mut w = writer_for(client, "m");
            let mut bytes = Vec::new();
            for b in evs.iter().flat_map(|e| w.write(e)).collect::<Vec<_>>() {
                bytes.extend_from_slice(&b);
            }
            for b in w.finish() {
                bytes.extend_from_slice(&b);
            }
            let got = split(&streamed(client, &bytes));
            assert_eq!(got, (want.clone(), words.clone()), "{}", what());

            let reply = assemble(client, "m", &evs);
            let (calls, text) = split(&whole(match client {
                ApiDialect::OpenaiResponses => &reply["output"],
                _ => &reply["content"],
            }));
            // As values: a Messages reply holds the input parsed.
            let values = |calls: &[(String, String)]| -> Vec<(String, Value)> {
                calls
                    .iter()
                    .map(|(id, a)| (id.clone(), serde_json::from_str(a).unwrap()))
                    .collect()
            };
            assert_eq!(values(&calls), values(&want), "{}", what());
            assert_eq!(text, words, "{}", what());
        }
    }
}

// ------------------------------------------------------------- end to end

const MODEL: &str = "responses-only-model";

/// What `path` answers when the Responses upstream streams `body`.
async fn ask(path: &str, stream: bool, body: String) -> Vec<u8> {
    let base = spawn(Router::new().route(
        "/v1/responses",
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
        dialect = "openai_responses"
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

fn sent(frames: &[Value]) -> String {
    frames
        .iter()
        .map(|f| format!("event: {}\ndata: {f}\n\n", f["type"].as_str().unwrap()))
        .collect()
}

#[tokio::test]
async fn an_anthropic_client_gets_every_argument() {
    let frames = [
        created(),
        added(0, "a"),
        added(1, "b"),
        args(0, "a", "{\"x\":"),
        args(1, "b", "{\"y\":"),
        text("hi"),
        args(0, "a", "1}"),
        args(1, "b", "2}"),
        ended("completed"),
    ];
    let want = [
        Got::Call("a".into(), "{\"x\":1}".into()),
        Got::Call("b".into(), "{\"y\":2}".into()),
        Got::Text("hi".into()),
    ];
    let out = ask("/v1/messages", true, sent(&frames)).await;
    assert_eq!(streamed(ApiDialect::AnthropicMessages, &out), want);
    let out = ask("/v1/messages", false, sent(&frames)).await;
    let out: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(whole(&out["content"]), want);
}

/// Held signatures and opaque items count toward the 32 MiB a stream may
/// hold back. Passed through, nothing is held.
#[tokio::test]
async fn held_signatures_and_opaque_items_count_toward_the_limit() {
    let mib = "x".repeat(1024 * 1024);
    let raw = item_done(
        1,
        json!({"type": "custom_tool_call", "id": "ctc", "input": mib}),
    );
    for big in [signed(1, &mib), raw] {
        let mut frames = vec![created(), added(0, "a"), args(0, "a", "{")];
        // Two over: the last may come in one read with the end of the call.
        frames.extend(std::iter::repeat_n(big, 34));
        frames.extend([args(0, "a", "}"), ended("completed")]);
        let sent = sent(&frames);
        let out = String::from_utf8(ask("/v1/messages", true, sent.clone()).await).unwrap();
        assert!(out.len() < 64 * 1024, "{} bytes", out.len());
        assert!(out.contains("exceeded maximum buffered size"), "{out}");
        assert!(!out.contains("message_stop"), "{out}");
        let out = ask("/v1/responses", true, sent.clone()).await;
        assert!(out == sent.as_bytes(), "{} bytes", out.len());
    }
}
