//! The event stream a Responses client gets for a translated reply: every
//! event the native API sends, in its order and with its fields, and a
//! terminal `output` that holds the streamed items themselves. Dialect-level
//! tests on the public API, so they run unchanged against the code before
//! the change.

use pill_router_core::{ApiDialect, ModelFamily};
use pill_router_proxy::canonical::StreamEvent;
use pill_router_proxy::dialect::writer_for_producer;
use pill_router_proxy::sse::SseParser;
use serde_json::{Value, json};

fn text(t: &str) -> StreamEvent {
    StreamEvent::TextDelta { text: t.into() }
}

fn thinking(t: &str) -> StreamEvent {
    StreamEvent::ThinkingDelta { text: t.into() }
}

fn signature(s: &str) -> StreamEvent {
    StreamEvent::SignatureDelta {
        signature: s.into(),
    }
}

fn refusal(t: &str) -> StreamEvent {
    StreamEvent::RefusalDelta { text: t.into() }
}

fn call(id: &str) -> StreamEvent {
    StreamEvent::ToolCallStart {
        id: id.into(),
        name: format!("fn_{id}"),
    }
}

fn args(id: &str, a: &str) -> StreamEvent {
    StreamEvent::ToolCallDelta {
        id: id.into(),
        arguments: a.into(),
    }
}

fn stop(reason: &str) -> StreamEvent {
    StreamEvent::Stop {
        reason: reason.into(),
    }
}

/// The frames of `events` for a Responses client, after checking what holds
/// for every reply: it opens with `created` and `in_progress`, each frame is
/// named after its type, `sequence_number` has no gap, items finish one
/// after another, every event of an item carries its id, and the terminal
/// `output` is exactly the finished items.
fn stream(producer: ModelFamily, events: &[StreamEvent]) -> Vec<Value> {
    let mut w = writer_for_producer(ApiDialect::OpenaiResponses, "m", producer);
    let mut bytes = Vec::new();
    let start = StreamEvent::MessageStart {
        id: Some("up".into()),
        model: Some("up".into()),
    };
    for out in std::iter::once(&start)
        .chain(events)
        .map(|e| w.write(e))
        .collect::<Vec<_>>()
        .into_iter()
        .chain([w.finish()])
    {
        out.iter().for_each(|b| bytes.extend_from_slice(b));
    }
    let frames: Vec<Value> = SseParser::new()
        .push(&bytes)
        .into_iter()
        .map(|f| {
            let v: Value = serde_json::from_str(&f.data).unwrap();
            assert_eq!(f.event.as_deref(), v["type"].as_str(), "{v}");
            v
        })
        .collect();

    let mut done: Vec<Value> = Vec::new();
    for (n, f) in frames.iter().enumerate() {
        assert_eq!(f["sequence_number"], n, "{f}");
        if f.get("output_index").is_some() {
            assert_eq!(f["output_index"], done.len(), "{f}");
        }
        if f["type"] == "response.output_item.done" {
            done.push(f["item"].clone());
        }
    }
    let ids: Vec<&Value> = done.iter().map(|i| &i["id"]).collect();
    for f in frames.iter().filter(|f| f.get("item_id").is_some()) {
        let at = f["output_index"].as_u64().unwrap() as usize;
        assert_eq!(&f["item_id"], ids[at], "{f}");
    }
    for f in frames
        .iter()
        .filter(|f| f["type"] == "response.output_item.added")
    {
        let at = f["output_index"].as_u64().unwrap() as usize;
        assert_eq!(&f["item"]["id"], ids[at], "{f}");
    }

    for (n, ty) in ["response.created", "response.in_progress"]
        .iter()
        .enumerate()
    {
        assert_eq!(frames[n]["type"], *ty);
        assert_eq!(frames[n]["response"]["status"], "in_progress");
        assert_eq!(frames[n]["response"]["output"], json!([]));
    }
    assert_eq!(frames[0]["response"], frames[1]["response"]);
    let last = &frames.last().unwrap()["response"];
    assert_eq!(last["id"], frames[0]["response"]["id"]);
    assert_eq!(last["output"], Value::Array(done), "terminal output");
    frames
}

/// The event types between `response.in_progress` and the terminal event,
/// without their `response.` prefix, and the terminal one.
fn types(frames: &[Value]) -> (Vec<&str>, &str) {
    let mut t: Vec<&str> = frames[2..]
        .iter()
        .map(|f| {
            let ty = f["type"].as_str().unwrap();
            ty.strip_prefix("response.").unwrap()
        })
        .collect();
    let last = t.pop().unwrap();
    (t, last)
}

/// The `ty` frames, without the fields [`stream`] checked already.
fn fields(frames: &[Value], ty: &str) -> Vec<Value> {
    frames
        .iter()
        .filter(|f| f["type"] == format!("response.{ty}"))
        .map(|f| {
            let mut f = f.clone();
            let o = f.as_object_mut().unwrap();
            assert!(o.remove("item_id").is_some_and(|i| i.is_string()));
            for k in ["type", "sequence_number", "output_index"] {
                assert!(o.remove(k).is_some(), "{k}");
            }
            f
        })
        .collect()
}

const TEXT: [&str; 7] = [
    "output_item.added",
    "content_part.added",
    "output_text.delta",
    "output_text.delta",
    "output_text.done",
    "content_part.done",
    "output_item.done",
];

const REASONING: [&str; 7] = [
    "output_item.added",
    "reasoning_summary_part.added",
    "reasoning_summary_text.delta",
    "reasoning_summary_text.delta",
    "reasoning_summary_text.done",
    "reasoning_summary_part.done",
    "output_item.done",
];

const CALL: [&str; 4] = [
    "output_item.added",
    "function_call_arguments.delta",
    "function_call_arguments.done",
    "output_item.done",
];

#[test]
fn text_sends_its_content_part() {
    let f = stream(
        ModelFamily::Openai,
        &[text("hel"), text("lo"), stop("end_turn")],
    );
    assert_eq!(types(&f), (TEXT.to_vec(), "completed"));
    let part = |t: &str| {
        json!({"content_index": 0,
            "part": {"type": "output_text", "text": t, "annotations": []}})
    };
    assert_eq!(fields(&f, "content_part.added"), [part("")]);
    assert_eq!(
        fields(&f, "output_text.delta"),
        [
            json!({"content_index": 0, "delta": "hel", "logprobs": []}),
            json!({"content_index": 0, "delta": "lo", "logprobs": []}),
        ]
    );
    assert_eq!(
        fields(&f, "output_text.done"),
        [json!({"content_index": 0, "text": "hello", "logprobs": []})]
    );
    assert_eq!(fields(&f, "content_part.done"), [part("hello")]);
}

#[test]
fn refusal_sends_its_content_part() {
    let f = stream(
        ModelFamily::Openai,
        &[refusal("I "), refusal("can't."), stop("refusal")],
    );
    assert_eq!(
        types(&f),
        (
            vec![
                "output_item.added",
                "content_part.added",
                "refusal.delta",
                "refusal.delta",
                "refusal.done",
                "content_part.done",
                "output_item.done",
            ],
            "incomplete"
        )
    );
    let part = |t: &str| json!({"content_index": 0, "part": {"type": "refusal", "refusal": t}});
    assert_eq!(fields(&f, "content_part.added"), [part("")]);
    assert_eq!(
        fields(&f, "refusal.done"),
        [json!({"content_index": 0, "refusal": "I can't."})]
    );
    assert_eq!(fields(&f, "content_part.done"), [part("I can't.")]);
}

/// Reasoning ends at the next item, at a signature it keeps, or at a foreign
/// signature that is dropped: the same events each way.
#[test]
fn reasoning_sends_its_summary_part_however_it_ends() {
    for (producer, ending, kept) in [
        (ModelFamily::Openai, None, None),
        (ModelFamily::Openai, Some("enc"), Some("enc")),
        (ModelFamily::Claude, Some("foreign"), None),
    ] {
        let mut evs = vec![thinking("pla"), thinking("n")];
        evs.extend(ending.map(signature));
        evs.extend([text("o"), text("k"), stop("end_turn")]);
        let f = stream(producer, &evs);
        let want = [REASONING, TEXT].concat();
        assert_eq!(types(&f), (want, "completed"), "{ending:?}");
        let part = |t: &str| {
            json!({"summary_index": 0,
                "part": {"type": "summary_text", "text": t}})
        };
        assert_eq!(fields(&f, "reasoning_summary_part.added"), [part("")]);
        assert_eq!(
            fields(&f, "reasoning_summary_text.done"),
            [json!({"summary_index": 0, "text": "plan"})]
        );
        assert_eq!(fields(&f, "reasoning_summary_part.done"), [part("plan")]);
        let item = &f.last().unwrap()["response"]["output"][0];
        assert_eq!(
            item["summary"],
            json!([{"type": "summary_text", "text": "plan"}])
        );
        assert_eq!(
            item.get("encrypted_content"),
            kept.map(|k| json!(k)).as_ref()
        );
    }
}

/// Reasoning with no summary text, only a signature: an item and no part.
#[test]
fn signature_only_reasoning_has_no_summary_part() {
    for evs in [
        vec![signature("enc"), stop("end_turn")],
        vec![thinking(""), signature("enc"), stop("end_turn")],
    ] {
        let f = stream(ModelFamily::Openai, &evs);
        assert_eq!(
            types(&f),
            (vec!["output_item.added", "output_item.done"], "completed")
        );
        let item = &f.last().unwrap()["response"]["output"][0];
        assert_eq!(item["summary"], json!([]));
        assert_eq!(item["encrypted_content"], "enc");
    }
}

#[test]
fn reasoning_text_and_two_calls_keep_their_ids() {
    let f = stream(
        ModelFamily::Openai,
        &[
            thinking("a"),
            thinking("b"),
            text("c"),
            text("d"),
            call("c1"),
            args("c1", "{\"x\":1}"),
            call("c2"),
            args("c2", "{}"),
            stop("tool_use"),
        ],
    );
    let want: Vec<&str> = REASONING
        .into_iter()
        .chain(TEXT)
        .chain(CALL)
        .chain(CALL)
        .collect();
    assert_eq!(types(&f), (want, "completed"));
    let out = &f.last().unwrap()["response"]["output"];
    let kinds: Vec<&str> = out
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["reasoning", "message", "function_call", "function_call"]
    );
    assert_eq!(out[2]["call_id"], "c1");
    assert_eq!(out[2]["name"], "fn_c1");
    assert_eq!(out[2]["arguments"], "{\"x\":1}");
    assert_eq!(out[3]["call_id"], "c2");
}

#[test]
fn images_and_raw_items_are_in_the_terminal_output_as_streamed() {
    let raw = json!({"type": "web_search_call", "id": "ws_1", "status": "completed"});
    let f = stream(
        ModelFamily::Openai,
        &[
            StreamEvent::RawItem { item: raw.clone() },
            StreamEvent::ImageOutput {
                media_type: "image/png".into(),
                data: "AAAA".into(),
            },
            stop("end_turn"),
        ],
    );
    assert_eq!(
        types(&f),
        (
            vec![
                "output_item.added",
                "output_item.done",
                "output_item.added",
                "output_item.done",
            ],
            "completed"
        )
    );
    let out = &f.last().unwrap()["response"]["output"];
    assert_eq!(out[0], raw);
    assert_eq!(out[1]["result"], "AAAA");
    // The image is announced without its data.
    let added = f
        .iter()
        .rfind(|f| f["type"] == "response.output_item.added")
        .unwrap();
    assert_eq!(
        added["item"],
        json!({"type": "image_generation_call", "id": out[1]["id"], "status": "in_progress"})
    );
    assert_eq!(added["output_index"], 1);
}

#[test]
fn an_empty_reply_is_created_in_progress_and_completed() {
    let f = stream(ModelFamily::Openai, &[stop("end_turn")]);
    assert_eq!(types(&f), (vec![], "completed"));
}

#[test]
fn a_cut_off_reply_is_incomplete_with_its_items_and_usage() {
    let f = stream(
        ModelFamily::Openai,
        &[
            text("par"),
            text("t"),
            StreamEvent::Usage {
                usage: pill_router_proxy::canonical::Usage {
                    input_tokens: 3,
                    output_tokens: 2,
                    ..Default::default()
                },
            },
            stop("max_tokens"),
        ],
    );
    assert_eq!(types(&f), (TEXT.to_vec(), "incomplete"));
    let r = &f.last().unwrap()["response"];
    assert_eq!(r["status"], "incomplete");
    assert_eq!(r["incomplete_details"]["reason"], "max_output_tokens");
    assert_eq!(r["usage"]["total_tokens"], 5);
    assert_eq!(r["output"][0]["content"][0]["text"], "part");
}
