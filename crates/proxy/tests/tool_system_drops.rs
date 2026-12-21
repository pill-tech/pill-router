//! N3 silent drops (folded): images in tool results are lifted to user
//! images placed after their turn's tool results (R1), system images are
//! passthrough only on every wire (R2), every content array a parser
//! flattens to text has a default-deny allow-list (R3), and a non-string
//! Responses `instructions` is leading `developer` content, Codex HTTP
//! OAuth included (R4). Dialect-level tests on the public API, so they
//! run unchanged against the code before the change (where each fails).

use pill_router_core::{ApiDialect, Modality, ModalitySet};
use pill_router_proxy::canonical::{ContentPart, ImageSource};
use pill_router_proxy::dialect::{build_request, parse_request, scan_media};
use pill_router_proxy::oauth::normalize_codex_responses_body;
use pill_router_proxy::prefetch::{ImageFetcher, PrefetchError};
use serde_json::{Value, json};

const PDF: &str = "JVBERi0xLjcK"; // "%PDF-1.7\n"

fn chat(part: Value) -> Value {
    json!({"model": "m", "messages": [{"role": "user", "content": [
        {"type": "text", "text": "q"}, part
    ]}]})
}

fn anthropic(block: Value) -> Value {
    json!({"model": "m", "max_tokens": 10, "messages": [{"role": "user", "content": [
        {"type": "text", "text": "q"}, block
    ]}]})
}

/// An image's base64.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAE=";
const PNG2: &str = "iVBORw0KGgoAAAANSUhEUgAAAAI=";

fn png_url(data: &str) -> String {
    format!("data:image/png;base64,{data}")
}

fn png(data: &str) -> ContentPart {
    ContentPart::Image {
        source: ImageSource::Base64 {
            media_type: "image/png".into(),
            data: data.into(),
        },
    }
}

fn tool_result(id: &str, text: &str) -> ContentPart {
    ContentPart::ToolResult {
        tool_use_id: id.into(),
        content: text.into(),
        is_error: false,
    }
}

fn text(t: &str) -> ContentPart {
    ContentPart::Text { text: t.into() }
}

/// The blocks of an Anthropic build's last message.
fn last_blocks(built: &Value) -> Vec<Value> {
    built["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_array()
        .unwrap()
        .clone()
}

/// T1 (R1, A5, A8): a Responses `function_call_output` whose `output`
/// holds an `input_image` is lifted to a user image right after the
/// turn's tool results, in source order and before the turn's other
/// parts; the tool result keeps its text and the router adds no words.
/// Built for Anthropic (`tool_result`, then `image`), chat (`tool`
/// messages, then a `user` message) and Gemini (a `functionResponse`
/// content, then a separate `user` content with `inlineData`). With two parallel calls they stay one assistant
/// turn and the Anthropic blocks are `[tool_result, tool_result,
/// image]`. Before, the image was dropped with no mark.
#[test]
fn responses_tool_output_images_are_lifted_after_the_tool_results() {
    use ApiDialect::{
        AnthropicMessages as A, GeminiNative as G, OpenaiChat as C, OpenaiResponses as R,
    };
    let image = |d: &str| json!({"type": "input_image", "image_url": png_url(d)});
    let call = |id: &str| json!({"type": "function_call", "call_id": id, "name": "view_image", "arguments": "{}"});
    let body = json!({"model": "m", "input": [
        {"role": "user", "content": "look"},
        call("c1"),
        {"type": "function_call_output", "call_id": "c1",
         "output": [{"type": "input_text", "text": "seen"}, image(PNG)]},
        {"role": "user", "content": "next"}]});
    let shape = scan_media(R, &body);
    assert!(!shape.passthrough_only() && !shape.wire_items, "{shape:?}");
    assert_eq!(shape.kinds, ModalitySet::of(&[Modality::Image]));
    let req = parse_request(R, &body).unwrap();
    assert_eq!(
        req.messages.last().unwrap().content,
        [tool_result("c1", "seen"), png(PNG), text("next")]
    );
    let built = build_request(A, &req, "m").unwrap();
    let blocks = last_blocks(&built);
    assert_eq!(
        blocks[0],
        json!({"type": "tool_result", "tool_use_id": "c1", "content": "seen", "is_error": false}),
        "{built}"
    );
    assert_eq!(
        blocks[1],
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}),
        "{built}"
    );
    assert_eq!(
        blocks[2],
        json!({"type": "text", "text": "next"}),
        "{built}"
    );
    let built = build_request(C, &req, "m").unwrap();
    let msgs = built["messages"].as_array().unwrap();
    let n = msgs.len();
    assert_eq!(
        msgs[n - 2],
        json!({"role": "tool", "tool_call_id": "c1", "content": "seen"}),
        "{built}"
    );
    assert_eq!(msgs[n - 1]["role"], "user", "{built}");
    assert_eq!(
        msgs[n - 1]["content"][0],
        json!({"type": "image_url", "image_url": {"url": png_url(PNG)}}),
        "{built}"
    );
    assert_eq!(msgs[n - 1]["content"][1]["text"], "next", "{built}");
    // Gemini: the `functionResponse` alone in its content (G1), then the
    // turn's other parts in a separate `user` content (G2).
    let built = build_request(G, &req, "m").unwrap();
    let contents = built["contents"].as_array().unwrap();
    let n = contents.len();
    assert_eq!(contents[n - 2]["role"], "user", "{built}");
    let parts = contents[n - 2]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1, "{built}");
    assert!(parts[0].get("functionResponse").is_some(), "{built}");
    assert_eq!(contents[n - 1]["role"], "user", "{built}");
    let parts = contents[n - 1]["parts"].clone();
    assert_eq!(
        parts,
        json!([{"inlineData": {"mimeType": "image/png", "data": PNG}}, {"text": "next"}]),
        "{built}"
    );

    // Two parallel calls, an image in each output: the calls stay one
    // assistant turn, the results lead the next user turn, and the
    // images follow in source order (the only link from an image to its
    // call).
    let body = json!({"model": "m", "input": [
        {"role": "user", "content": "look"},
        call("c1"), call("c2"),
        {"type": "function_call_output", "call_id": "c1", "output": [image(PNG)]},
        {"type": "function_call_output", "call_id": "c2",
         "output": [{"type": "input_text", "text": "two"}, image(PNG2)]}]});
    let req = parse_request(R, &body).unwrap();
    let last = req.messages.last().unwrap();
    assert_eq!(
        last.content[..2],
        [tool_result("c1", ""), tool_result("c2", "two")],
        "{last:?}"
    );
    let built = build_request(A, &req, "m").unwrap();
    let msgs = built["messages"].as_array().unwrap();
    let uses = msgs[msgs.len() - 2]["content"].as_array().unwrap();
    let kinds: Vec<_> = uses.iter().map(|b| b["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["tool_use", "tool_use"], "{built}");
    let blocks = last_blocks(&built);
    let kinds: Vec<_> = blocks.iter().map(|b| b["type"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        ["tool_result", "tool_result", "image", "image"],
        "{built}"
    );
    assert_eq!(blocks[2]["source"]["data"], PNG, "{built}");
    assert_eq!(blocks[3]["source"]["data"], PNG2, "{built}");

    // One parallel output with an image: `[tool_result, tool_result,
    // image]`.
    let body = json!({"model": "m", "input": [
        {"role": "user", "content": "look"},
        call("c1"), call("c2"),
        {"type": "function_call_output", "call_id": "c1", "output": [image(PNG)]},
        {"type": "function_call_output", "call_id": "c2", "output": "ok"}]});
    let built = build_request(A, &parse_request(R, &body).unwrap(), "m").unwrap();
    let kinds: Vec<_> = last_blocks(&built)
        .iter()
        .map(|b| b["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, ["tool_result", "tool_result", "image"], "{built}");

    // An image by file id is not lifted: opaque, passthrough only.
    let body = json!({"model": "m", "input": [
        {"role": "user", "content": "look"}, call("c1"),
        {"type": "function_call_output", "call_id": "c1",
         "output": [{"type": "input_image", "file_id": "file-i"}]}]});
    let shape = scan_media(R, &body);
    assert!(shape.opaque && shape.passthrough_only(), "{shape:?}");
    let req = parse_request(R, &body).unwrap();
    assert!(
        req.messages
            .iter()
            .flat_map(|m| &m.content)
            .all(|p| !matches!(p, ContentPart::Image { .. })),
        "{req:?}"
    );
}

/// A Gemini body's contents as `(role, part kinds)`: each part named by
/// its first key of `functionCall`, `functionResponse`, `inlineData`,
/// `fileData` and `text`.
fn gemini_shape(built: &Value) -> Vec<(String, Vec<&'static str>)> {
    built["contents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let kinds = c["parts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| {
                    [
                        "functionCall",
                        "functionResponse",
                        "inlineData",
                        "fileData",
                        "text",
                    ]
                    .into_iter()
                    .find(|k| p.get(*k).is_some())
                    .unwrap_or("?")
                })
                .collect();
            (c["role"].as_str().unwrap().to_string(), kinds)
        })
        .collect()
}

/// G1/G2: Gemini answers a model turn's N `functionCall` parts with a
/// content of exactly N `functionResponse` parts and nothing else (400
/// INVALID_ARGUMENT otherwise: "the number of function response parts is
/// equal to the number of function call parts"). So the user content
/// after a model turn holds only that turn's `functionResponse` parts,
/// merged across consecutive canonical user messages, and every other
/// part of those messages (a lifted image, text, media) follows in one
/// separate `user` content, in source order. From Responses, chat and
/// Anthropic clients (split and unsplit runs), and with a plain image and
/// text after the results. A single call with no image is unchanged.
/// Before (`6ddc4ea`), the lifted image shared the responses' content,
/// and a split Anthropic run gave two contents of one response each.
#[test]
fn gemini_function_responses_are_alone_in_their_content() {
    use ApiDialect::{
        AnthropicMessages as A, GeminiNative as G, OpenaiChat as C, OpenaiResponses as R,
    };
    let shape = |client: ApiDialect, body: Value| {
        let req = parse_request(client, &body).unwrap();
        let built = build_request(G, &req, "gemini-2.5-pro").unwrap();
        (gemini_shape(&built), built)
    };
    let s = |v: &str| v.to_string();
    let want = vec![
        (s("user"), vec!["text"]),
        (s("model"), vec!["functionCall", "functionCall"]),
        (s("user"), vec!["functionResponse", "functionResponse"]),
        (s("user"), vec!["inlineData"]),
    ];
    let call =
        |id: &str| json!({"type": "function_call", "call_id": id, "name": "f", "arguments": "{}"});
    let responses = json!({"model": "m", "input": [
        {"role": "user", "content": "look"},
        call("c1"), call("c2"),
        {"type": "function_call_output", "call_id": "c1",
         "output": [{"type": "input_image", "image_url": png_url(PNG)}]},
        {"type": "function_call_output", "call_id": "c2", "output": "ok"}]});
    let chat = json!({"model": "m", "messages": [
        {"role": "user", "content": "look"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}},
            {"id": "c2", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "c1",
         "content": [{"type": "image_url", "image_url": {"url": png_url(PNG)}}]},
        {"role": "tool", "tool_call_id": "c2", "content": "ok"}]});
    let image = json!({"type": "image",
        "source": {"type": "base64", "media_type": "image/png", "data": PNG}});
    let uses = json!({"role": "assistant", "content": [
        {"type": "tool_use", "id": "c1", "name": "f", "input": {}},
        {"type": "tool_use", "id": "c2", "name": "f", "input": {}}]});
    let tr1 = json!({"type": "tool_result", "tool_use_id": "c1", "content": [image]});
    let tr2 = json!({"type": "tool_result", "tool_use_id": "c2", "content": "ok"});
    let unsplit = json!({"model": "m", "max_tokens": 10, "messages": [
        {"role": "user", "content": "look"}, uses,
        {"role": "user", "content": [tr1, tr2]}]});
    let split = json!({"model": "m", "max_tokens": 10, "messages": [
        {"role": "user", "content": "look"}, uses,
        {"role": "user", "content": [tr1]},
        {"role": "user", "content": [tr2]}]});
    for (client, body) in [(R, responses), (C, chat), (A, unsplit), (A, split)] {
        let (got, built) = shape(client, body);
        assert_eq!(got, want, "{client:?}: {built}");
        let n = built["contents"].as_array().unwrap().len();
        assert_eq!(
            built["contents"][n - 1]["parts"][0],
            json!({"inlineData": {"mimeType": "image/png", "data": PNG}}),
            "{client:?}: {built}"
        );
    }
    // `[TR, TR, image, text]` in one user message: the responses, then
    // the image and the text in one content, in source order.
    let after = json!({"model": "m", "max_tokens": 10, "messages": [
        {"role": "user", "content": "look"}, uses,
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "c1", "content": "a"}, tr2,
            image, {"type": "text", "text": "q"}]}]});
    let (got, built) = shape(A, after);
    assert_eq!(
        got[2..],
        [
            (s("user"), vec!["functionResponse", "functionResponse"]),
            (s("user"), vec!["inlineData", "text"]),
        ],
        "{built}"
    );
    assert_eq!(
        built["contents"][3]["parts"][1],
        json!({"text": "q"}),
        "{built}"
    );
    // A single call with no image: unchanged.
    let single = json!({"model": "m", "input": [
        {"role": "user", "content": "look"}, call("c1"),
        {"type": "function_call_output", "call_id": "c1", "output": "ok"}]});
    let (got, built) = shape(R, single);
    assert_eq!(
        got,
        [
            (s("user"), vec!["text"]),
            (s("model"), vec!["functionCall"]),
            (s("user"), vec!["functionResponse"]),
        ],
        "{built}"
    );
    assert_eq!(
        built["contents"][2]["parts"][0],
        json!({"functionResponse": {"name": "f", "response": {"content": "ok"}}}),
        "{built}"
    );
}

/// T2 (R1): a chat `tool` message's `image_url` is lifted after the
/// run of tool messages and carried by the Anthropic and Responses
/// builds. Before, it was dropped with no mark.
#[test]
fn chat_tool_images_are_lifted_after_the_tool_messages() {
    use ApiDialect::{AnthropicMessages as A, OpenaiChat as C, OpenaiResponses as R};
    let body = json!({"model": "m", "messages": [
        {"role": "user", "content": "look"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "t1", "type": "function", "function": {"name": "f", "arguments": "{}"}},
            {"id": "t2", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "t1", "content": [
            {"type": "text", "text": "seen"},
            {"type": "image_url", "image_url": {"url": png_url(PNG)}}]},
        {"role": "system", "content": "between"},
        {"role": "tool", "tool_call_id": "t2", "content": "ok"},
        {"role": "user", "content": "next"}]});
    let shape = scan_media(C, &body);
    assert!(!shape.passthrough_only() && !shape.wire_items, "{shape:?}");
    let req = parse_request(C, &body).unwrap();
    assert_eq!(
        req.messages.last().unwrap().content,
        [
            tool_result("t1", "seen"),
            tool_result("t2", "ok"),
            png(PNG),
            text("next")
        ]
    );
    let built = build_request(A, &req, "m").unwrap();
    let kinds: Vec<_> = last_blocks(&built)
        .iter()
        .map(|b| b["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        kinds,
        ["tool_result", "tool_result", "image", "text"],
        "{built}"
    );
    assert_eq!(last_blocks(&built)[2]["source"]["data"], PNG, "{built}");
    let built = build_request(R, &req, "m").unwrap();
    let input = built["input"].as_array().unwrap();
    let n = input.len();
    assert_eq!(input[n - 3]["type"], "function_call_output", "{built}");
    assert_eq!(input[n - 2]["type"], "function_call_output", "{built}");
    assert_eq!(
        input[n - 1]["content"][0],
        json!({"type": "input_image", "image_url": png_url(PNG)}),
        "{built}"
    );
    // A tool run at the end of the request: the image still follows.
    let body = json!({"model": "m", "messages": [
        {"role": "user", "content": "look"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "t1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "t1", "content": [
            {"type": "image_url", "image_url": {"url": png_url(PNG)}}]}]});
    let req = parse_request(C, &body).unwrap();
    assert_eq!(
        req.messages.last().unwrap().content,
        [tool_result("t1", ""), png(PNG)]
    );
}

/// T3 (R1, A5): an Anthropic `tool_result`'s `image` (base64 or URL) is
/// lifted: `[tool_result(image), tool_result, text]` is `[result,
/// result, image, text]`, and the chat build sends the `tool` messages,
/// then a `user` message with the image. An image with a `file`
/// source is not lifted (opaque). Before, the image was dropped.
#[test]
fn anthropic_tool_result_images_are_lifted_after_the_run() {
    use ApiDialect::{AnthropicMessages as A, OpenaiChat as C};
    let b64 = json!({"type": "image",
        "source": {"type": "base64", "media_type": "image/png", "data": PNG}});
    let url = json!({"type": "image", "source": {"type": "url", "url": "https://x/a.png"}});
    let body = json!({"model": "m", "max_tokens": 10, "messages": [
        {"role": "user", "content": "look"},
        {"role": "assistant", "content": [
            {"type": "tool_use", "id": "t1", "name": "f", "input": {}},
            {"type": "tool_use", "id": "t2", "name": "f", "input": {}}]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1",
             "content": [b64, {"type": "text", "text": "seen"}, url]},
            {"type": "tool_result", "tool_use_id": "t2", "content": "ok"},
            {"type": "text", "text": "next"}]}]});
    let shape = scan_media(A, &body);
    assert!(!shape.passthrough_only() && !shape.wire_items, "{shape:?}");
    let req = parse_request(A, &body).unwrap();
    assert_eq!(
        req.messages.last().unwrap().content,
        [
            tool_result("t1", "seen"),
            tool_result("t2", "ok"),
            png(PNG),
            ContentPart::Image {
                source: ImageSource::Url {
                    url: "https://x/a.png".into()
                }
            },
            text("next")
        ]
    );
    let built = build_request(C, &req, "m").unwrap();
    let msgs = built["messages"].as_array().unwrap();
    let n = msgs.len();
    assert_eq!(
        msgs[n - 3],
        json!({"role": "tool", "tool_call_id": "t1", "content": "seen"})
    );
    assert_eq!(
        msgs[n - 2],
        json!({"role": "tool", "tool_call_id": "t2", "content": "ok"})
    );
    assert_eq!(
        msgs[n - 1],
        json!({"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": png_url(PNG)}},
            {"type": "image_url", "image_url": {"url": "https://x/a.png"}},
            {"type": "text", "text": "next"}]}),
        "{built}"
    );
    // An image by file id: opaque, never lifted.
    let body = json!({"model": "m", "max_tokens": 10, "messages": [
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1",
            "content": [{"type": "image", "source": {"type": "file", "file_id": "f"}}]}]}]});
    assert!(scan_media(A, &body).opaque);
    let req = parse_request(A, &body).unwrap();
    assert_eq!(req.messages[0].content, [tool_result("t1", "")]);
}

/// P2-2: an Anthropic client may split one turn's run of tool results
/// over consecutive user messages. The images lifted from them are held
/// across those messages and placed after the whole run, so the chat
/// build is `assistant(tool_calls), tool, tool, user[image_url]` and the
/// Anthropic build's user blocks after the calls are `[tool_result,
/// tool_result, image]`. An image held when a user message with string
/// content comes goes before its text. Before, the image was placed
/// inside the run (`[tool_result, image] [tool_result]`), which both
/// wires refuse.
#[test]
fn anthropic_tool_result_images_held_across_split_user_messages() {
    use ApiDialect::{AnthropicMessages as A, OpenaiChat as C};
    let image = json!({"type": "image",
        "source": {"type": "base64", "media_type": "image/png", "data": PNG}});
    let calls = json!({"role": "assistant", "content": [
        {"type": "tool_use", "id": "t1", "name": "f", "input": {}},
        {"type": "tool_use", "id": "t2", "name": "f", "input": {}}]});
    let body = json!({"model": "m", "max_tokens": 10, "messages": [
        {"role": "user", "content": "look"},
        calls,
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1",
            "content": [{"type": "text", "text": "seen"}, image]}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t2", "content": "ok"}]}]});
    let req = parse_request(A, &body).unwrap();
    assert_eq!(req.messages[2].content, [tool_result("t1", "seen")]);
    assert_eq!(req.messages[3].content, [tool_result("t2", "ok"), png(PNG)]);
    let built = build_request(C, &req, "m").unwrap();
    let msgs = built["messages"].as_array().unwrap();
    let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(
        roles,
        ["user", "assistant", "tool", "tool", "user"],
        "{built}"
    );
    assert_eq!(
        msgs[1]["tool_calls"].as_array().unwrap().len(),
        2,
        "{built}"
    );
    assert_eq!(msgs[2]["tool_call_id"], "t1");
    assert_eq!(msgs[3]["tool_call_id"], "t2");
    assert_eq!(
        msgs[4]["content"],
        json!([{"type": "image_url", "image_url": {"url": png_url(PNG)}}]),
        "{built}"
    );
    let built = build_request(A, &req, "m").unwrap();
    let blocks: Vec<Value> = built["messages"].as_array().unwrap()[2..]
        .iter()
        .flat_map(|m| {
            assert_eq!(m["role"], "user", "{built}");
            m["content"].as_array().unwrap().clone()
        })
        .collect();
    let types: Vec<&str> = blocks.iter().map(|b| b["type"].as_str().unwrap()).collect();
    assert_eq!(types, ["tool_result", "tool_result", "image"], "{built}");
    assert_eq!(blocks[2], image);
    // A held image goes before the text of a string-content user message,
    // and an assistant message places it at the end of the run.
    let body = json!({"model": "m", "max_tokens": 10, "messages": [
        calls,
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1",
            "content": [image]}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t2", "content": "ok"}]},
        {"role": "user", "content": "next"},
        calls,
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1",
            "content": [image]}]},
        {"role": "user", "content": []},
        {"role": "assistant", "content": "done"}]});
    let req = parse_request(A, &body).unwrap();
    let content: Vec<&[ContentPart]> = req.messages.iter().map(|m| &m.content[..]).collect();
    let tool_use = |id: &str| ContentPart::ToolUse {
        id: id.into(),
        name: "f".into(),
        input: json!({}),
        signature: None,
    };
    let uses = [tool_use("t1"), tool_use("t2")];
    assert_eq!(content[0], uses);
    assert_eq!(content[4], uses);
    assert_eq!(
        content[1..],
        [
            &[tool_result("t1", "")][..],
            &[tool_result("t2", "ok")][..],
            &[png(PNG), text("next")][..],
            &uses[..],
            &[tool_result("t1", "")][..],
            &[png(PNG)][..],
            &[text("done")][..],
        ]
    );
}

/// Minor 3 (and Review 2 M1): an Anthropic `image` with no `source` (or
/// a null one) has no canonical form anywhere, in a `tool_result`, the
/// `system` or message content: the parser neither lifts nor keeps it,
/// so it marks `MediaShape::opaque` (passthrough only). Before, it was
/// allowed and unmarked in a tool result, so a translation dropped it
/// with no mark; until M1, one in message content was unmarked too.
#[test]
fn an_anthropic_image_with_no_source_is_opaque() {
    use ApiDialect::AnthropicMessages as A;
    for image in [
        json!({"type": "image"}),
        json!({"type": "image", "source": null}),
    ] {
        let tool = json!({"model": "m", "max_tokens": 10, "messages": [
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "f", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1",
                "content": [{"type": "text", "text": "a"}, image]}]}]});
        let system = json!({"model": "m", "max_tokens": 10,
            "system": [{"type": "text", "text": "a"}, image],
            "messages": [{"role": "user", "content": "q"}]});
        let message = anthropic(image);
        for body in [tool, system, message] {
            let got = scan_media(A, &body);
            assert!(got.opaque && got.passthrough_only(), "{body}");
            assert!(!got.wire_items, "{body}");
        }
    }
}

/// T4 (R2): a chat `system` / `developer` `image_url` and an Anthropic
/// `system` `image` mark `MediaShape::system_images`: passthrough
/// only, since the canonical system is text only. Still image media.
#[test]
fn chat_and_anthropic_system_images_are_passthrough_only() {
    use ApiDialect::{AnthropicMessages as A, OpenaiChat as C};
    let image = ModalitySet::of(&[Modality::Image]);
    let mut rows = Vec::new();
    for role in ["system", "developer"] {
        rows.push((
            C,
            json!({"model": "m", "messages": [
                {"role": role, "content": [{"type": "text", "text": "be brief"},
                    {"type": "image_url", "image_url": {"url": png_url(PNG)}}]},
                {"role": "user", "content": "q"}]}),
        ));
    }
    rows.push((
        A,
        json!({"model": "m", "max_tokens": 10, "system": [
            {"type": "text", "text": "be brief"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}],
            "messages": [{"role": "user", "content": "q"}]}),
    ));
    for (wire, body) in rows {
        let got = scan_media(wire, &body);
        assert!(got.system_images && got.passthrough_only(), "{body}");
        assert!(!got.wire_items && !got.opaque, "{body}");
        assert_eq!(got.kinds, image, "{body}");
        let req = parse_request(wire, &body).unwrap();
        assert_eq!(req.system.as_deref(), Some("be brief"), "{body}");
    }
    // A user image is not marked.
    let got = scan_media(
        C,
        &chat(json!({"type": "image_url",
        "image_url": {"url": png_url(PNG)}})),
    );
    assert!(!got.system_images && !got.passthrough_only());
}

/// T5 (R3): a part off the allow-list in content a parser flattens to
/// text marks `MediaShape::wire_items`: chat `tool` / `system` /
/// `developer` content (`refusal`, an unknown type, a non-string
/// type), an Anthropic `tool_result` (`search_result`, whose words are
/// not in a top-level `text`) and the Anthropic `system` (an unknown
/// block, a `tool_reference`). A `tool_reference` in a `tool_result`
/// is allowed (a translation drops it as redundant, since it carries
/// the client's full `tools`; before, it was marked). Type-less parts,
/// bare strings and string content are not. User and message content
/// has the same rule since the N3 follow-up (`message_parts.rs`).
#[test]
fn unknown_flattened_parts_are_passthrough_only() {
    use ApiDialect::{AnthropicMessages as A, OpenaiChat as C};
    let calls = json!({"role": "assistant", "content": null, "tool_calls": [
        {"id": "t1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]});
    let chat_at = |role: &str, content: Value| {
        if role == "tool" {
            json!({"model": "m", "messages": [{"role": "user", "content": "q"}, calls,
                {"role": "tool", "tool_call_id": "t1", "content": content}]})
        } else {
            json!({"model": "m", "messages": [{"role": role, "content": content},
                {"role": "user", "content": "q"}]})
        }
    };
    let anth_tool = |content: Value| {
        json!({"model": "m", "max_tokens": 10, "messages": [
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "f", "input": {}}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": content}]}]})
    };
    let anth_system = |system: Value| {
        json!({"model": "m", "max_tokens": 10, "system": system,
            "messages": [{"role": "user", "content": "q"}]})
    };
    let mut marked = Vec::new();
    let mut unmarked = Vec::new();
    for role in ["tool", "system", "developer"] {
        for part in [
            json!({"type": "refusal", "refusal": "no"}),
            json!({"type": "future_part", "data": 1}),
            json!({"type": 7, "text": "x"}),
            json!({"type": ["text"], "text": "x"}),
        ] {
            marked.push((
                C,
                chat_at(role, json!([{"type": "text", "text": "a"}, part])),
            ));
        }
        for content in [
            json!("plain"),
            json!(null),
            json!(["bare"]),
            json!([{"text": "type-less"}]),
            json!([{"type": null, "text": "null type"}]),
            json!([{"type": "text", "text": "a"},
                {"type": "file", "file": {"file_data": format!("data:application/pdf;base64,{PDF}")}}]),
        ] {
            unmarked.push((C, chat_at(role, content)));
        }
    }
    // Chat user content: the same default-deny rule (N3 follow-up, M1).
    marked.push((C, chat(json!({"type": "future_part"}))));
    for part in [
        json!({"type": "search_result", "source": "s", "title": "t",
            "content": [{"type": "text", "text": "found"}]}),
        json!({"type": "tool_result", "tool_use_id": "t0", "content": "inner"}),
        json!({"type": 7}),
    ] {
        marked.push((A, anth_tool(json!([{"type": "text", "text": "a"}, part]))));
    }
    let tool_reference = json!({"type": "tool_reference", "tool_name": "x"});
    for block in [json!({"type": "future_block"}), tool_reference.clone()] {
        marked.push((
            A,
            anth_system(json!([{"type": "text", "text": "a"}, block])),
        ));
    }
    // A `tool_reference` in a `tool_result`: a translation drops it as
    // redundant (it carries the client's full `tools`).
    unmarked.push((
        A,
        anth_tool(json!([{"type": "text", "text": "a"}, tool_reference])),
    ));
    for content in [
        json!("plain"),
        json!([{"type": "text", "text": "a"}]),
        json!([{"text": "type-less"}]),
        json!([{"type": "document", "source": {"type": "base64",
            "media_type": "application/pdf", "data": PDF}}]),
    ] {
        unmarked.push((A, anth_tool(content.clone())));
        unmarked.push((A, anth_system(content)));
    }
    // Anthropic message-level blocks: the same default-deny rule (N3
    // follow-up, M2).
    marked.push((A, anthropic(json!({"type": "future_block"}))));
    for (wire, body) in marked {
        let got = scan_media(wire, &body);
        assert!(got.wire_items && got.passthrough_only(), "{body}");
        assert!(!got.state && !got.state_items, "{body}");
    }
    for (wire, body) in unmarked {
        assert!(!scan_media(wire, &body).wire_items, "{body}");
    }
}

/// T6 (R4): a non-string Responses `instructions` is leading
/// `developer` content. An array of a message item, text parts and a
/// bare string gives the full system text, ahead of the system text
/// from `input`; an object is a one-element array. An image in it marks
/// `MediaShape::system_images`; an `input_file` is nested; an unknown
/// part, a `function_call` item, any other element and a scalar
/// `instructions` mark `MediaShape::wire_items`. Before, the parse
/// dropped it whole.
#[test]
fn non_string_instructions_are_leading_developer_content() {
    use ApiDialect::OpenaiResponses as R;
    let with = |instructions: Value| {
        json!({"model": "m", "instructions": instructions, "input": [
            {"role": "developer", "content": "from input"},
            {"role": "user", "content": "q"}]})
    };
    let body = with(json!([
        {"type": "message", "role": "developer", "content": [
            {"type": "input_text", "text": "A"}, {"type": "refusal", "refusal": "B"}]},
        {"type": "input_text", "text": "C"},
        "D",
        {"role": "system", "content": "E"},
        {"text": "F"}]));
    let req = parse_request(R, &body).unwrap();
    assert_eq!(
        req.system.as_deref(),
        Some("A\nB\nC\nD\nE\nF\n\nfrom input")
    );
    let got = scan_media(R, &body);
    assert!(got.is_empty() && !got.wire_items, "{got:?}");
    // An object: one element.
    for (obj, want) in [
        (json!({"type": "input_text", "text": "X"}), "X"),
        (
            json!({"type": "message", "role": "developer", "content": "Y"}),
            "Y",
        ),
    ] {
        let body = with(obj);
        let req = parse_request(R, &body).unwrap();
        assert_eq!(
            req.system.as_deref(),
            Some(format!("{want}\n\nfrom input").as_str())
        );
        assert!(scan_media(R, &body).is_empty(), "{body}");
    }
    // An image: system_images, at the top level or in a message item.
    let image = json!({"type": "input_image", "image_url": png_url(PNG)});
    for instructions in [
        json!([{"type": "input_text", "text": "A"}, image]),
        json!({"type": "message", "role": "developer", "content": [image]}),
        image.clone(),
    ] {
        let body = with(instructions);
        let got = scan_media(R, &body);
        assert!(got.system_images && got.passthrough_only(), "{body}");
        assert!(!got.wire_items, "{body}");
        assert_eq!(got.kinds, ModalitySet::of(&[Modality::Image]), "{body}");
    }
    // A file: nested, passthrough only by its kind.
    let body = with(json!([{"type": "input_file",
        "file_data": format!("data:application/pdf;base64,{PDF}"), "filename": "a.pdf"}]));
    let got = scan_media(R, &body);
    assert_eq!(got.nested, ModalitySet::of(&[Modality::Pdf]));
    assert!(got.passthrough_only() && !got.wire_items && !got.system_images);
    // Unknown parts, items and values, and scalars: wire items.
    for instructions in [
        json!([{"type": "input_text", "text": "A"}, {"type": "future_part"}]),
        json!([{"type": "function_call", "call_id": "c", "name": "f", "arguments": "{}"}]),
        json!([{"type": "message", "role": "developer",
            "content": [{"type": "output_audio", "data": "x"}]}]),
        json!([7]),
        json!([true]),
        json!([{"type": 7, "text": "x"}]),
        json!([{"secret": "x"}]),
        json!({"type": "custom_tool_call", "call_id": "c", "name": "f", "input": "x"}),
        json!(3),
        json!(false),
    ] {
        let body = with(instructions);
        let got = scan_media(R, &body);
        assert!(got.wire_items && got.passthrough_only(), "{body}");
        assert!(!got.state && !got.state_items, "{body}");
    }
    // A string, null or missing one: unchanged.
    for instructions in [json!("S"), json!(null)] {
        let body = with(instructions.clone());
        assert!(scan_media(R, &body).is_empty(), "{body}");
        let req = parse_request(R, &body).unwrap();
        let want = if instructions.is_null() {
            "from input".to_string()
        } else {
            "S\n\nfrom input".to_string()
        };
        assert_eq!(req.system.as_deref(), Some(want.as_str()));
    }
}

/// T6 (R4, A1-A4): an array or object `instructions` becomes the text
/// of its text parts, bare strings and all-text message items, by the
/// parser's rule (before, it was ""), and every other element is
/// prepended to `input` in source order, so nothing is dropped: each
/// run of consecutive non-text content parts as one `developer`
/// message, a message item with a part that is not text, or any other
/// item or value (an unknown part type included), as sent. The prepend
/// follows the string-to-array conversion of `input`, and a missing or
/// null `input` becomes the prepended items.
#[test]
fn codex_structured_instructions_keep_their_non_text_elements() {
    let img = json!({"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo="});
    let file = json!({"type": "input_file", "file_id": "file-1"});
    let audio = json!({"type": "input_audio", "input_audio": {"data": "UklG", "format": "wav"}});
    let future = json!({"type": "future_part", "x": 1});
    let msg = json!({"type": "message", "role": "developer",
        "content": [{"type": "input_text", "text": "M"}, img]});
    let call = json!({"type": "function_call", "call_id": "c", "name": "f", "arguments": "{}"});
    let instructions = json!([
        {"type": "input_text", "text": "A"},
        img, file,
        "B",
        audio,
        msg,
        future,
        call,
        {"type": "refusal", "refusal": "R"},
        7
    ]);
    let user = json!({"type": "message", "role": "user",
        "content": [{"type": "input_text", "text": "x"}]});
    let developer =
        |parts: Value| json!({"type": "message", "role": "developer", "content": parts});
    let leading = vec![
        developer(json!([img, file, audio])),
        msg.clone(),
        // A part type off the allow-list is no known part: as sent.
        future.clone(),
        call.clone(),
        json!(7),
    ];
    for (input, want_input) in [
        (Some(json!("x")), {
            let mut v = leading.clone();
            v.push(user.clone());
            Value::Array(v)
        }),
        (
            Some(json!([user.clone()])),
            Value::Array(leading.iter().cloned().chain([user.clone()]).collect()),
        ),
        (None, Value::Array(leading.clone())),
        (Some(json!(null)), Value::Array(leading.clone())),
        // Any other non-array `input` is left as is.
        (Some(json!(5)), json!(5)),
    ] {
        let mut b = json!({"model": "m", "instructions": instructions});
        if let Some(i) = &input {
            b["input"] = i.clone();
        }
        normalize_codex_responses_body(&mut b);
        // `msg` has an image: prepended whole, its text not folded.
        assert_eq!(b["instructions"], "A\nB\nR", "{input:?}");
        assert_eq!(b["input"], want_input, "{input:?}");
    }
    // An object is a one-element array.
    let mut b = json!({"model": "m", "input": "x", "instructions": img});
    normalize_codex_responses_body(&mut b);
    assert_eq!(b["instructions"], "");
    assert_eq!(b["input"][0], developer(json!([img])));
    assert_eq!(b["input"][1], user);
    let mut b = json!({"model": "m", "input": "x", "instructions": msg});
    normalize_codex_responses_body(&mut b);
    assert_eq!(b["instructions"], "");
    assert_eq!(b["input"], json!([msg, user]));
    // Text only (parts, bare strings, a type-less part): nothing is
    // prepended.
    let mut b = json!({"model": "m", "input": "x", "instructions": [
        {"type": "input_text", "text": "A"}, "B", {"text": "C"},
        {"type": "output_text", "text": "D"}, {"type": "text", "text": "E"}]});
    normalize_codex_responses_body(&mut b);
    assert_eq!(b["instructions"], "A\nB\nC\nD\nE");
    assert_eq!(b["input"], json!([user]));
}

/// T6 (R4, P2-1): each message item of a non-string `instructions` is
/// classified once. The Codex normalize folds an all-text one (string,
/// null or missing `content`, or only text parts: `input_text`,
/// `output_text`, `text`, `refusal`, a type-less part with a `text`, a
/// bare string) into `instructions` and does not prepend it; it prepends
/// any other one as sent and does not fold its text. Either way each
/// message's text is sent once. The parser keeps every message's text
/// exactly once, and an element with no text adds no blank line. Before,
/// every message item was both folded and prepended, and an empty one
/// put a blank line in the join.
#[test]
fn codex_instructions_message_items_are_folded_or_prepended_never_both() {
    use ApiDialect::OpenaiResponses as R;
    let user = json!({"type": "message", "role": "user",
        "content": [{"type": "input_text", "text": "x"}]});
    let all_text = json!({"type": "message", "role": "developer", "content": [
        {"type": "input_text", "text": "T1"}, {"type": "output_text", "text": "T2"},
        {"type": "text", "text": "T3"}, {"type": "refusal", "refusal": "T4"},
        {"text": "T5"}, "T6"]});
    let string = json!({"role": "system", "content": "S"});
    let empty = json!({"type": "message", "role": "developer", "content": []});
    let null_content = json!({"type": "message", "role": "developer", "content": null});
    let mixed = json!({"type": "message", "role": "developer", "content": [
        {"type": "input_text", "text": "M"},
        {"type": "input_image", "image_url": png_url(PNG)}]});
    // A type-less part with no text is not text: the item is kept as
    // sent, so neither its text nor the part is lost.
    let textless = json!({"role": "developer", "content": [
        {"type": "input_text", "text": "N"}, {"note": 1}]});
    let instructions = json!([
        all_text, "B", empty, mixed, string, null_content, textless,
        {"type": "input_text", "text": ""}, "C"]);
    let mut b = json!({"model": "m", "input": "x", "instructions": instructions});
    normalize_codex_responses_body(&mut b);
    assert_eq!(b["instructions"], "T1\nT2\nT3\nT4\nT5\nT6\nB\nS\nC");
    assert_eq!(b["input"], json!([mixed, textless, user]));
    // The parser keeps every message's text once, with no blank line.
    let body = json!({"model": "m", "instructions": instructions,
        "input": [{"role": "user", "content": "q"}]});
    let req = parse_request(R, &body).unwrap();
    assert_eq!(
        req.system.as_deref(),
        Some("T1\nT2\nT3\nT4\nT5\nT6\nB\nM\nS\nN\nC")
    );
    // One all-text item: folded, nothing prepended.
    let mut b = json!({"model": "m", "input": "x", "instructions": all_text});
    normalize_codex_responses_body(&mut b);
    assert_eq!(b["instructions"], "T1\nT2\nT3\nT4\nT5\nT6");
    assert_eq!(b["input"], json!([user]));
    // One mixed item: prepended as sent, nothing folded.
    let mut b = json!({"model": "m", "input": "x", "instructions": [mixed]});
    normalize_codex_responses_body(&mut b);
    assert_eq!(b["instructions"], "");
    assert_eq!(b["input"], json!([mixed, user]));
}

/// Review 2 M2: a part counts as text only when the system text can read
/// its words: a `refusal` part by a non-blank string `refusal`, an
/// `input_text`, `output_text` or `text` part by a string `text`. A
/// `refusal` part whose words are in a `text`, or a text part with a
/// non-string `text`, is not: as an element it joins a `developer` run,
/// and its message item is prepended as sent. A message item with a
/// `text` of its own (and no `content`) is not all text either, since the
/// system text reads only `content`. The Codex HTTP OAuth normalize
/// folds none of them, so it never drops their words. At `6ddc4ea` each
/// was folded as text with no words read: "R", "R2", 5 and "X" were
/// dropped.
#[test]
fn codex_never_folds_a_part_whose_words_the_text_cannot_read() {
    let user = json!({"type": "message", "role": "user",
        "content": [{"type": "input_text", "text": "x"}]});
    let developer =
        |parts: Value| json!({"type": "message", "role": "developer", "content": parts});
    let refusal_msg = json!({"role": "developer", "content": [{"type": "refusal", "text": "R"}]});
    let refusal_part = json!({"type": "refusal", "text": "R2"});
    let number_msg = json!({"type": "message", "role": "developer",
        "content": [{"type": "input_text", "text": 5}]});
    let number_part = json!({"type": "output_text", "text": 5});
    let text_msg = json!({"role": "developer", "text": "X"});
    let instructions = json!([
        "A",
        refusal_msg,
        refusal_part,
        number_msg,
        number_part,
        text_msg,
        {"type": "refusal", "refusal": "ok"},
        "B"
    ]);
    let mut b = json!({"model": "m", "input": "x", "instructions": instructions});
    normalize_codex_responses_body(&mut b);
    assert_eq!(b["instructions"], "A\nok\nB");
    assert_eq!(
        b["input"],
        json!([
            refusal_msg,
            developer(json!([refusal_part])),
            number_msg,
            developer(json!([number_part])),
            text_msg,
            user
        ])
    );
    // Each alone: prepended as sent, nothing folded.
    for el in [&refusal_msg, &number_msg, &text_msg] {
        let mut b = json!({"model": "m", "input": "x", "instructions": [el]});
        normalize_codex_responses_body(&mut b);
        assert_eq!(b["instructions"], "", "{el}");
        assert_eq!(b["input"], json!([el, user]), "{el}");
    }
}

/// N3 review follow-ups, Step 4 (Minor 2): a `refusal` part with a
/// readable `refusal` and a non-blank `text` too is not text either: the
/// system text reads its `refusal` alone, so folding it would drop the
/// `text`. As an element it joins a `developer` run, and its message item
/// is prepended as sent. A blank `text` beside it carries nothing, so that
/// part still folds. Before, both were folded and "more" was dropped.
#[test]
fn codex_never_folds_a_refusal_with_words_in_its_text_too() {
    let user = json!({"type": "message", "role": "user",
        "content": [{"type": "input_text", "text": "x"}]});
    let developer =
        |parts: Value| json!({"type": "message", "role": "developer", "content": parts});
    let both = json!({"type": "refusal", "refusal": "No.", "text": "more"});
    let both_msg = json!({"type": "message", "role": "developer", "content": [both.clone()]});
    let instructions = json!([
        "A",
        both,
        both_msg,
        {"type": "refusal", "refusal": "ok", "text": "  "},
        "B"
    ]);
    let mut b = json!({"model": "m", "input": "x", "instructions": instructions});
    normalize_codex_responses_body(&mut b);
    assert_eq!(b["instructions"], "A\nok\nB");
    assert_eq!(
        b["input"],
        json!([developer(json!([both])), both_msg, user])
    );
}

/// A7: an image lifted from a tool result is a top-level canonical
/// image, so the prefetch walker (`CanonicalRequest::indexed_images_mut`)
/// reaches it and its remote URL goes through the SSRF check: a
/// loopback or link-local one is refused before any network access, on
/// every client wire.
#[tokio::test]
async fn a_lifted_tool_result_image_url_goes_through_the_ssrf_check() {
    let f = ImageFetcher::default();
    for url in ["http://127.0.0.1:9/a.png", "http://169.254.169.254/a.png"] {
        for (client, body) in [
            (
                ApiDialect::OpenaiResponses,
                json!({"model": "m", "input": [
                    {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
                    {"type": "function_call_output", "call_id": "c1",
                     "output": [{"type": "input_image", "image_url": url}]}]}),
            ),
            (
                ApiDialect::OpenaiChat,
                json!({"model": "m", "messages": [
                    {"role": "tool", "tool_call_id": "c1",
                     "content": [{"type": "image_url", "image_url": {"url": url}}]}]}),
            ),
            (
                ApiDialect::AnthropicMessages,
                json!({"model": "m", "messages": [{"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "c1",
                     "content": [{"type": "image", "source": {"type": "url", "url": url}}]}]}]}),
            ),
        ] {
            let mut req = parse_request(client, &body).unwrap();
            assert_eq!(req.indexed_images_mut().count(), 1, "{client:?}");
            let r = f.inline_images(&mut req).await;
            assert!(
                matches!(r, Err(PrefetchError::PrivateAddress(_))),
                "{client:?} {url}: {r:?}"
            );
        }
    }
}
