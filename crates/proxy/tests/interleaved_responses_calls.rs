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
use pill_router_proxy::BreakerState;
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

/// A finished call that never started is dropped: its `call_id` says that it
/// is none of the others, whatever its `output_index`.
#[test]
fn a_done_event_never_fills_another_call() {
    let evs = decode(&[added(0, "a"), call_done(0, "b", "{\"y\":2}")]);
    assert_eq!(evs.concat(), [s("a")]);
    // Without an item id, too.
    let mut b = call_done(0, "b", "{\"y\":2}");
    b["item"]["id"].take();
    assert_eq!(decode(&[added(0, "a"), b]).concat(), [s("a")]);
}

/// Events of a call that was never added join no other: not the one before,
/// which has ended, whether it had arguments or not.
#[test]
fn events_of_a_call_never_added_leave_an_ended_call_alone() {
    for full in ["{\"path\":\"a\"}", ""] {
        let mut frames = vec![added(0, "a")];
        let mut want = vec![s("a")];
        if !full.is_empty() {
            frames.push(args(0, "a", full));
            want.push(a("a", full));
        }
        frames.extend([args_done(0, "a", full), call_done(0, "a", full)]);
        frames.extend([
            args(1, "b", "{\"cmd\":"),
            args(1, "b", "\"ls\"}"),
            args_done(1, "b", "{\"cmd\":\"ls\"}"),
        ]);
        // Without an index, too.
        let mut bare = args(1, "b", "{\"cmd\":\"ls\"}");
        bare["output_index"].take();
        frames.push(bare);
        assert_eq!(decode(&frames).concat(), want, "{full:?}");
        // What follows is written as ever.
        frames.push(text("hi"));
        want.push(t("hi"));
        assert_eq!(decode(&frames).concat(), want, "{full:?}");
    }
}

/// While the latest call goes on, an event that names none we know is still
/// that call's.
#[test]
fn events_that_name_no_known_call_belong_to_the_open_one() {
    let frames = [
        added(0, "a"),
        args(7, "x", "{\"path\":"),
        args(8, "y", "\"a\"}"),
        args_done(9, "z", "{\"path\":\"a\"}"),
    ];
    assert_eq!(
        decode(&frames).concat(),
        [s("a"), a("a", "{\"path\":"), a("a", "\"a\"}")]
    );
}

/// Both copies of each id a held call is found by count while it is held, a
/// shared one once less, and nothing does afterwards.
#[test]
fn the_ids_a_held_call_is_found_by_are_counted() {
    let big = "i".repeat(1000);
    let call = |n: u64, id: &str| {
        let mut v = added(n, "b");
        v["item"]["id"] = json!(id);
        v["item"]["call_id"] = json!(format!("c{n}"));
        v
    };
    let mut d = decoder_for(ApiDialect::OpenaiResponses);
    let mut read = |v: Value| {
        d.frame(&SseFrame {
            event: None,
            data: v.to_string(),
        });
        (d.held_bytes(), d.held_output_bytes())
    };
    assert_eq!(read(added(0, "a")), (0, 0));
    read(args(0, "a", "{"));
    // The entry, `call_id` three times, the name, and the item id twice.
    let one = 64 + 3 * 2 + "fn_b".len() + 2 * big.len();
    assert_eq!(read(call(1, &big)), (one, 0));
    // The same item id again: only the call's own copy is new.
    assert_eq!(read(call(2, &big)), (2 * one - big.len(), 0));
    assert_eq!(read(args(0, "a", "}")), (one - big.len(), 0));
    assert_eq!(read(ended("completed")), (0, 0));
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
    // 64 for each of the two on top of what is in them, and two copies each
    // of the ids the call is found by.
    let keys = 2 * ("b".len() + "fc_b".len());
    assert_eq!(d.held_bytes(), 2 * 64 + "b".len() + "fn_b".len() + keys + 3);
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

/// What the client's stream says for these events.
fn written(client: ApiDialect, evs: &[StreamEvent]) -> Vec<u8> {
    let mut w = writer_for(client, "m");
    let mut bytes: Vec<_> = evs.iter().flat_map(|e| w.write(e)).collect();
    bytes.extend(w.finish());
    bytes.concat()
}

const CLIENTS: [ApiDialect; 2] = [ApiDialect::OpenaiResponses, ApiDialect::AnthropicMessages];

/// What each client gets of `frames`, streamed and whole. A Messages reply
/// has no empty input: `{}` stands for it.
fn views(frames: &[Value]) -> Vec<(String, Vec<Got>)> {
    let evs = decode(frames).concat();
    let mut views = Vec::new();
    for client in CLIENTS {
        let got = streamed(client, &written(client, &evs));
        views.push((format!("{client:?}, streamed"), got));
        let reply = assemble(client, "m", &evs);
        views.push((
            format!("{client:?}, whole"),
            whole(match client {
                ApiDialect::OpenaiResponses => &reply["output"],
                _ => &reply["content"],
            }),
        ));
    }
    views
}

fn call_got(id: &str, args: &str) -> Got {
    Got::Call(id.into(), args.into())
}

/// The stream of llama.cpp's server: a call has a `call_id` only, its deltas
/// give that as their item id, nothing has an `output_index`, and every
/// `output_item.done` comes at the end.
fn llama(calls: &[(&str, &str)]) -> Vec<Value> {
    let item = |id: &str, args: &str| json!({"type": "function_call", "call_id": id, "name": format!("fn_{id}"), "arguments": args});
    let mut frames = vec![created()];
    for (id, args) in calls {
        frames.push(json!({"type": "response.output_item.added", "item": item(id, "")}));
        let (head, tail) = args.split_at(3);
        frames.extend([head, tail].map(|d| {
            json!({"type": "response.function_call_arguments.delta", "item_id": id, "delta": d})
        }));
    }
    frames.extend(
        calls
            .iter()
            .map(|(id, args)| json!({"type": "response.output_item.done", "item": item(id, args)})),
    );
    frames.push(ended("completed"));
    frames
}

/// Each argument once, with its own call, and as it comes.
#[test]
fn calls_named_by_their_call_id_alone_get_their_arguments_once() {
    let (a_args, b_args) = ("{\"path\":\"a\"}", "{\"cmd\":\"ls\"}");
    for n in [1, 2] {
        let frames = llama(&[("a", a_args), ("b", b_args)][..n]);
        let want = [call_got("a", a_args), call_got("b", b_args)];
        for (view, got) in views(&frames) {
            assert_eq!(got, want[..n], "{view}");
        }
        assert_eq!(
            decode(&frames)[1..4],
            [
                vec![s("a")],
                vec![a("a", "{\"p")],
                vec![a("a", "ath\":\"a\"}")]
            ]
        );
    }
}

/// `arguments.done` without arguments leaves the call to its
/// `output_item.done`: what comes between the two does not cut it.
#[test]
fn an_empty_arguments_done_does_not_end_a_call_without_arguments() {
    let full = "{\"x\":1}";
    let mut bare = args_done(0, "a", "");
    bare.as_object_mut().unwrap().remove("arguments");
    for empty in [args_done(0, "a", ""), bare] {
        let frames = [
            added(0, "a"),
            empty,
            text("hi"),
            call_done(0, "a", full),
            ended("completed"),
        ];
        for (view, got) in views(&frames) {
            assert_eq!(got, [call_got("a", full), Got::Text("hi".into())], "{view}");
        }
    }
}

/// How an upstream may fill in an id: its own for each item, the `call_id`,
/// one for all, another one in each event, or none.
const IDS: [&str; 5] = ["own", "call_id", "same", "new", "none"];

/// Two calls, one after the other, with text behind the first, from any
/// upstream: whatever ids and indexes its events have and whenever its done
/// events come, no call gets arguments that are not its own, and all that
/// streamed is there. Before calls were held, that was so for a Responses
/// client whatever the ids.
#[test]
fn sequential_calls_keep_their_arguments_whatever_their_events_name() {
    let mut fresh = 0;
    let mut id = |kind: &str, call: &str| match kind {
        "own" => json!(format!("fc_{call}")),
        "call_id" => json!(call),
        "same" => json!("fc"),
        "new" => {
            fresh += 1;
            json!(format!("opaque_{fresh}"))
        }
        _ => Value::Null,
    };
    let index = |kind: &str, n: usize| match kind {
        "own" => json!(n),
        "same" => json!(0),
        _ => Value::Null,
    };
    // Which done events come (`arguments.done`, `output_item.done`), and
    // whether each call's come at once or all at the end.
    let ends = [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (true, false, true),
        (false, true, true),
        (true, true, true),
    ];
    let full = ["{\"path\":\"a\"}", "{\"cmd\":\"ls\"}"];
    for (added_id, event_id, out) in IDS
        .iter()
        .flat_map(|a| IDS.map(|e| (*a, e)))
        .flat_map(|(a, e)| ["own", "same", "none"].map(|o| (a, e, o)))
    {
        for (args_done, item_done, late) in ends {
            for with_call_id in [true, false] {
                if !with_call_id && !item_done {
                    continue;
                }
                for given in [full, [full[0], ""], ["", full[1]]] {
                    for streams in [true, false] {
                        let mut frames = vec![created()];
                        let mut last = Vec::new();
                        for (n, call) in ["a", "b"].into_iter().enumerate() {
                            let index = index(out, n);
                            let item = |args: &str, id: Value| {
                                json!({"type": "function_call", "id": id, "call_id": call,
                                    "name": "f", "arguments": args})
                            };
                            frames.push(json!({"type": "response.output_item.added",
                                "output_index": index, "item": item("", id(added_id, call))}));
                            if streams && !given[n].is_empty() {
                                let (head, tail) = given[n].split_at(4);
                                for d in [head, tail] {
                                    frames.push(json!({
                                        "type": "response.function_call_arguments.delta",
                                        "output_index": index, "item_id": id(event_id, call),
                                        "delta": d}));
                                }
                            }
                            let mut done = Vec::new();
                            if args_done {
                                done.push(json!({
                                    "type": "response.function_call_arguments.done",
                                    "output_index": index, "item_id": id(event_id, call),
                                    "arguments": given[n]}));
                            }
                            if item_done {
                                let mut item = item(given[n], id(added_id, call));
                                if !with_call_id {
                                    item["call_id"].take();
                                }
                                done.push(json!({"type": "response.output_item.done",
                                    "output_index": index, "item": item}));
                            }
                            if late {
                                last.extend(done);
                            } else {
                                frames.extend(done);
                            }
                            if n == 0 {
                                frames.push(text("hi"));
                            }
                        }
                        frames.extend(last);
                        frames.push(ended("completed"));

                        // Arguments that only a done event has are there when
                        // it names its call, and never at another one.
                        let certain = streams || item_done && with_call_id;
                        let case = format!(
                            "added: {added_id}, events: {event_id}, index: {out}, done: \
                             {args_done} {item_done}, late: {late}, call_id: {with_call_id}, \
                             streams: {streams}, {given:?}"
                        );
                        for (view, got) in views(&frames) {
                            let [Got::Call(a, x), Got::Text(t), Got::Call(b, y)] = &got[..] else {
                                panic!("{view}, {case}: {got:?}");
                            };
                            assert_eq!([a, t, b], ["a", "hi", "b"], "{view}, {case}");
                            for (got, own) in [x, y].into_iter().zip(given) {
                                let none = got.is_empty() || got == "{}";
                                assert!(
                                    got == own || none && (own.is_empty() || !certain),
                                    "{view}, {case}: {got} for {own}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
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
        for client in CLIENTS {
            let what = || format!("seed {seed}, {client:?}: {frames:#?}");
            let got = split(&streamed(client, &written(client, &evs)));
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
    let (_, status, out) = ask_router(path, stream, body).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&out));
    out
}

/// As [`ask`], with the router that answered and its status.
async fn ask_router(path: &str, stream: bool, body: String) -> (Harness, u16, Vec<u8>) {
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
    (h, status.as_u16(), out.to_vec())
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

/// The same for calls that have a `call_id` only.
#[tokio::test]
async fn clients_get_calls_named_by_their_call_id_alone() {
    let (a_args, b_args) = ("{\"path\":\"a\"}", "{\"cmd\":\"ls\"}");
    for n in [1, 2] {
        let sent = sent(&llama(&[("a", a_args), ("b", b_args)][..n]));
        let want = [call_got("a", a_args), call_got("b", b_args)];
        let out = ask("/v1/messages", true, sent.clone()).await;
        assert_eq!(streamed(ApiDialect::AnthropicMessages, &out), want[..n]);
        let out = ask("/v1/messages", false, sent).await;
        let out: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(whole(&out["content"]), want[..n]);
    }
}

/// Everything held counts toward the limit: a great many empty deltas, and
/// images that are all media type.
#[tokio::test]
async fn held_events_without_a_payload_count_toward_the_limit() {
    // 64 bytes each: 34 MiB in all.
    let part = json!({"type": "output_text", "text": ""});
    let empty = item_done(
        1,
        json!({"type": "message", "content": vec![part; 16 * 1024]}),
    );
    let format = "x".repeat(1024 * 1024);
    let image = item_done(
        1,
        json!({"type": "image_generation_call", "output_format": format, "result": ""}),
    );
    for big in [empty, image] {
        let mut frames = vec![created(), added(0, "a"), args(0, "a", "{")];
        frames.extend(std::iter::repeat_n(big, 34));
        frames.extend([args(0, "a", "}"), ended("completed")]);
        let out = ask("/v1/messages", true, sent(&frames)).await;
        let out = String::from_utf8_lossy(&out);
        assert!(out.len() < 64 * 1024, "{} bytes", out.len());
        assert!(out.contains("exceeded maximum buffered size"), "{out}");
        assert!(!out.contains("message_stop"), "{out}");
    }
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

/// Item ids count toward the 32 MiB too: many held calls with large ones.
#[tokio::test]
async fn held_item_ids_count_toward_the_limit() {
    let id = "i".repeat(1024 * 1024);
    let mut frames = vec![created(), added(0, "a"), args(0, "a", "{")];
    frames.extend((1..=20).map(|n| {
        let mut v = added(n, "b");
        v["item"]["id"] = json!(format!("{n}{id}"));
        v["item"]["call_id"] = json!(format!("c{n}"));
        v
    }));
    frames.extend([args(0, "a", "}"), ended("completed")]);
    let out = String::from_utf8(ask("/v1/messages", true, sent(&frames)).await).unwrap();
    assert!(out.contains("exceeded maximum buffered size"), "{out}");
    assert!(!out.contains("message_stop"), "{out}");
}

/// A reply given up at the limit leaves one line in the log, with sizes and
/// names only. The answer is as ever, and the target gets no blame.
#[tokio::test]
async fn a_reply_given_up_for_its_size_is_logged() {
    let mib = "x".repeat(1024 * 1024);
    let mut frames = vec![created(), added(0, "a"), args(0, "a", "{")];
    frames.extend(std::iter::repeat_n(signed(1, &mib), 34));
    frames.extend([args(0, "a", "}"), ended("completed")]);
    for stream in [true, false] {
        let (log, _guard) = LogCapture::start();
        let (h, status, out) = ask_router("/v1/messages", stream, sent(&frames)).await;
        let out = String::from_utf8(out).unwrap();
        assert_eq!(status, if stream { 200 } else { 502 }, "{out}");
        assert!(out.contains("exceeded maximum buffered size"), "{out}");

        let log = log.text();
        let lines: Vec<&str> = log
            .lines()
            .filter(|l| l.contains("exceeded maximum buffered size"))
            .collect();
        let [line] = lines[..] else {
            panic!("stream={stream}: {} lines", lines.len());
        };
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains("target=api:up"), "{line}");
        assert!(line.contains(&format!("model={MODEL}")), "{line}");
        let held = line.split("held_bytes=").nth(1).expect(line);
        let held: usize = held.split(' ').next().unwrap().parse().expect(line);
        assert!(held > 32 * 1024 * 1024, "{line}");
        assert!(line.len() < 400 && !line.contains("xxx"), "{line}");

        let rows = h.db.recent_errors(100).unwrap();
        assert!(rows.is_empty(), "{rows:?}");
        let now = h.router.now();
        assert!(h.router.locks().snapshot(now).is_empty());
        let health = h.state.pool.status(&h.state.config.current());
        assert!(health.iter().all(|p| p.breaker == BreakerState::Closed));
    }
}
