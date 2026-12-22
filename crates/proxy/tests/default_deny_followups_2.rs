//! Default-deny follow-ups 2: chat media with no source the parser can
//! read (P1), an `input_audio` with a blank `data` (P2) and an Anthropic
//! `image` with a blank payload (P3) are opaque; a Responses `reasoning`
//! item's `content` words are read as thinking, and unreadable ones are
//! passthrough only (P4); the writers drop blank text where a wire
//! rejects it, never a whole user turn (P5); and the chat parse holds a
//! tool-result image past a quiet assistant message, or a message that
//! adds no part, inside a tool run (P6). Dialect-level tests on the public API, so they run unchanged
//! against the code before the change: each fails there, but the ones
//! named guards, which pass on both.

use pill_router_core::ApiDialect;
use pill_router_proxy::canonical::{
    CanonMessage, CanonicalRequest, ContentPart, FileProvider, Role,
};
use pill_router_proxy::dialect::{MediaShape, build_request, parse_request, scan_media};
use serde_json::{Value, json};

const A: ApiDialect = ApiDialect::AnthropicMessages;
const C: ApiDialect = ApiDialect::OpenaiChat;
const R: ApiDialect = ApiDialect::OpenaiResponses;

const PNG: &str = "iVBORw0KGgo=";

fn assert_opaque(client: ApiDialect, body: &Value) -> MediaShape {
    let got = scan_media(client, body);
    assert!(got.opaque && got.passthrough_only(), "{body}");
    got
}

fn assert_not_opaque(client: ApiDialect, body: &Value) -> MediaShape {
    let got = scan_media(client, body);
    assert!(!got.opaque, "{body}");
    got
}

/// A chat body with `part` in a user message.
fn chat_user(part: Value) -> Value {
    json!({"model": "m", "messages": [
        {"role": "user", "content": [part, {"type": "text", "text": "q"}]}
    ]})
}

/// A chat body with `part` in a `tool` message's content.
fn chat_tool(part: Value) -> Value {
    json!({"model": "m", "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}
        ]},
        {"role": "tool", "tool_call_id": "c1", "content": [part]}
    ]})
}

/// A Responses body with `part` in a user message.
fn responses_user(part: Value) -> Value {
    json!({"model": "m", "input": [{"role": "user", "content": [part]}]})
}

/// Anthropic bodies holding `block` in a user message, in a `tool_result`
/// and in the `system`.
fn anthropic_sites(block: Value) -> [Value; 3] {
    [
        json!({"model": "m", "max_tokens": 10, "messages": [
            {"role": "user", "content": [block.clone(), {"type": "text", "text": "q"}]}
        ]}),
        json!({"model": "m", "max_tokens": 10, "messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "f", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [block.clone()]}]}
        ]}),
        json!({"model": "m", "max_tokens": 10, "system": [block],
            "messages": [{"role": "user", "content": "q"}]}),
    ]
}

// ---------------------------------------------------------------- P1

/// P1: a chat `image_url` / `video_url` with no non-blank string URL, and
/// a `file` with no usable source, are opaque. Before, the parser sent an
/// empty URL.
#[test]
fn chat_media_with_no_source_is_opaque() {
    for part in [
        json!({"type": "image_url", "image_url": {}}),
        json!({"type": "image_url", "image_url": {"url": ""}}),
        json!({"type": "image_url", "image_url": {"url": 5}}),
        json!({"type": "image_url"}),
        json!({"type": "video_url", "video_url": {"url": " "}}),
        json!({"type": "file", "file": {}}),
        json!({"type": "file", "file": {"file_data": ""}}),
    ] {
        assert_opaque(C, &chat_user(part));
    }
}

/// P1: a blank `image_url` inside a `tool` message's content is opaque.
#[test]
fn a_chat_tool_image_with_no_source_is_opaque() {
    for part in [
        json!({"type": "image_url", "image_url": {"url": ""}}),
        json!({"type": "image_url", "image_url": {}}),
    ] {
        assert_opaque(C, &chat_tool(part));
    }
}

/// P1: the parser reads `file_data` when present, so a blank one shadows a
/// `file_id`: opaque, and the file id is pinned. Before, neither.
#[test]
fn a_chat_file_with_blank_data_and_a_file_id_is_opaque_and_pinned() {
    let body = chat_user(json!({"type": "file", "file": {"file_data": "", "file_id": "file_1"}}));
    let got = assert_opaque(C, &body);
    assert!(got.file_ids.contains(FileProvider::Openai), "{body}");
}

/// Guard: a URL image, a data-URL file and a `file` by `file_id` alone
/// behave as today (not opaque; the file id pinned).
#[test]
fn guard_chat_media_with_a_source_is_unchanged() {
    for part in [
        json!({"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}),
        json!({"type": "image_url", "image_url": format!("data:image/png;base64,{PNG}")}),
        json!({"type": "file", "file": {"file_data": "data:application/pdf;base64,JVBERg==", "filename": "a.pdf"}}),
    ] {
        let body = chat_user(part);
        let got = assert_not_opaque(C, &body);
        assert!(!got.passthrough_only() && got.file_ids.is_empty(), "{body}");
    }
    let body =
        chat_tool(json!({"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}));
    assert_not_opaque(C, &body);
    let body = chat_user(json!({"type": "file", "file": {"file_id": "file_1"}}));
    let got = assert_not_opaque(C, &body);
    assert!(got.file_ids.contains(FileProvider::Openai), "{body}");
}

// ---------------------------------------------------------------- P2

/// P2: an `input_audio` with a blank `data` is opaque, on chat and
/// Responses. Before, the parser sent empty base64.
#[test]
fn an_input_audio_with_no_data_is_opaque() {
    for audio in [
        json!({}),
        json!({"data": ""}),
        json!({"data": 7}),
        json!({"data": "  ", "format": "wav"}),
    ] {
        let part = json!({"type": "input_audio", "input_audio": audio});
        assert_opaque(C, &chat_user(part.clone()));
        assert_opaque(R, &responses_user(part));
    }
}

/// Guard: valid audio is unmarked.
#[test]
fn guard_valid_input_audio_is_unmarked() {
    let part = json!({"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}});
    for (client, body) in [(C, chat_user(part.clone())), (R, responses_user(part))] {
        let got = assert_not_opaque(client, &body);
        assert!(!got.passthrough_only(), "{body}");
    }
}

// ---------------------------------------------------------------- P3

/// P3: an Anthropic `image` whose payload the parser reads (`data` for
/// `base64`, `url` for any other type) is blank is opaque, in a message,
/// a `tool_result` and the `system`. Before, the parser sent an empty
/// image.
#[test]
fn an_anthropic_image_with_a_blank_payload_is_opaque() {
    for src in [
        json!({"type": "base64", "media_type": "image/png", "data": 7}),
        json!({"type": "base64", "media_type": "image/png"}),
        json!({"type": "url", "url": ""}),
        json!({"type": "url", "url": {}}),
    ] {
        for body in anthropic_sites(json!({"type": "image", "source": src})) {
            assert_opaque(A, &body);
        }
    }
}

/// Guard: a valid base64 image and a valid URL image are not opaque; a
/// file image is opaque and pinned, as today.
#[test]
fn guard_anthropic_images_with_a_payload_are_unchanged() {
    for src in [
        json!({"type": "base64", "media_type": "image/png", "data": PNG}),
        json!({"type": "url", "url": "https://example.com/a.png"}),
    ] {
        let [message, tool_result, _system] =
            anthropic_sites(json!({"type": "image", "source": src}));
        for body in [message, tool_result] {
            let got = assert_not_opaque(A, &body);
            assert!(!got.passthrough_only(), "{body}");
        }
    }
    for body in
        anthropic_sites(json!({"type": "image", "source": {"type": "file", "file_id": "file_1"}}))
    {
        let got = assert_opaque(A, &body);
        assert!(got.file_ids.contains(FileProvider::Anthropic), "{body}");
    }
}

// ---------------------------------------------------------------- P4

fn thinking_of(item: Value) -> Vec<String> {
    let body = json!({"model": "m", "input": [{"role": "user", "content": "q"}, item]});
    parse_request(R, &body)
        .unwrap()
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|p| match p {
            ContentPart::Thinking { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// P4: a reasoning item's `content` words are read after its summary
/// words. Before, they were dropped.
#[test]
fn a_responses_reasoning_content_is_read_as_thinking() {
    let both = json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": "s"}],
        "content": [{"type": "reasoning_text", "text": "r"}]});
    assert_eq!(thinking_of(both), ["s\nr"]);
    let content_only = json!({"type": "reasoning", "summary": [],
        "content": [{"type": "reasoning_text", "text": "r"}]});
    assert_eq!(thinking_of(content_only), ["r"]);
}

/// P4: a reasoning `content` the parser cannot read is passthrough only.
#[test]
fn an_unreadable_responses_reasoning_content_is_passthrough_only() {
    for content in [
        json!("x"),
        json!([1]),
        json!([{"type": "reasoning_text", "text": 5}]),
    ] {
        let body = json!({"model": "m", "input": [
            {"type": "reasoning", "summary": [], "content": content},
            {"role": "user", "content": "q"}
        ]});
        let got = scan_media(R, &body);
        assert!(got.wire_items && got.passthrough_only(), "{body}");
    }
}

/// Guard: a null `content` and a Codex encrypted item are unmarked.
#[test]
fn guard_readable_responses_reasoning_is_unmarked() {
    for item in [
        json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": "s"}], "content": null}),
        json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "gAAA"}),
    ] {
        let body = json!({"model": "m", "input": [item, {"role": "user", "content": "q"}]});
        let got = scan_media(R, &body);
        assert!(!got.wire_items && !got.passthrough_only(), "{body}");
    }
}

// ---------------------------------------------------------------- P5

fn msg(role: Role, content: Vec<ContentPart>) -> CanonMessage {
    CanonMessage { role, content }
}

fn text(t: &str) -> ContentPart {
    ContentPart::Text { text: t.into() }
}

fn image() -> ContentPart {
    ContentPart::Image {
        source: pill_router_proxy::canonical::ImageSource::Base64 {
            media_type: "image/png".into(),
            data: PNG.into(),
        },
    }
}

fn tool_use(id: &str) -> ContentPart {
    ContentPart::ToolUse {
        id: id.into(),
        name: "f".into(),
        input: json!({}),
        signature: None,
    }
}

fn tool_result(id: &str) -> ContentPart {
    ContentPart::ToolResult {
        tool_use_id: id.into(),
        content: "r".into(),
        is_error: false,
    }
}

fn build(wire: ApiDialect, messages: Vec<CanonMessage>) -> Value {
    let req = CanonicalRequest {
        model: "m".into(),
        messages,
        ..Default::default()
    };
    build_request(wire, &req, "up").unwrap()
}

fn sent(built: &Value) -> &[Value] {
    built["messages"].as_array().unwrap()
}

fn types(m: &Value) -> Vec<&str> {
    m["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect()
}

/// P5: an Anthropic assistant turn of only whitespace text adds no
/// message. Before, it sent a whitespace-only text block, which the
/// Anthropic API rejects.
#[test]
fn an_anthropic_assistant_turn_of_only_blank_text_adds_no_message() {
    let built = build(
        A,
        vec![
            msg(Role::User, vec![text("q")]),
            msg(Role::Assistant, vec![text(" ")]),
            msg(Role::User, vec![text("next")]),
        ],
    );
    let roles: Vec<&str> = sent(&built)
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "user"], "{built}");
}

/// P5: an Anthropic assistant turn of whitespace text and a `tool_use`
/// sends only the `tool_use`.
#[test]
fn an_anthropic_assistant_turn_sends_no_blank_text_block() {
    let built = build(
        A,
        vec![
            msg(Role::User, vec![text("q")]),
            msg(Role::Assistant, vec![text(" "), tool_use("t1")]),
            msg(Role::User, vec![tool_result("t1")]),
        ],
    );
    assert_eq!(types(&sent(&built)[1]), ["tool_use"], "{built}");
}

/// P5: an Anthropic user turn drops a blank text block beside another
/// block.
#[test]
fn an_anthropic_user_turn_drops_blank_text_beside_another_block() {
    let built = build(
        A,
        vec![
            msg(Role::User, vec![text("q")]),
            msg(Role::Assistant, vec![tool_use("t1")]),
            msg(Role::User, vec![tool_result("t1"), text("")]),
        ],
    );
    assert_eq!(types(&sent(&built)[2]), ["tool_result"], "{built}");
    let built = build(A, vec![msg(Role::User, vec![text(" "), image()])]);
    assert_eq!(types(&sent(&built)[0]), ["image"], "{built}");
}

/// Guard: an Anthropic user turn of only blank text is sent unchanged
/// (dropping it could leave a prefill).
#[test]
fn guard_an_anthropic_user_turn_of_only_blank_text_is_sent() {
    for t in ["", " "] {
        let built = build(
            A,
            vec![
                msg(Role::User, vec![text("q")]),
                msg(Role::Assistant, vec![text("a")]),
                msg(Role::User, vec![text(t)]),
            ],
        );
        assert_eq!(
            sent(&built)[2],
            json!({"role": "user", "content": [{"type": "text", "text": t}]}),
            "{built}"
        );
    }
}

/// P5: a chat user turn drops an empty text part beside another part.
#[test]
fn a_chat_user_turn_drops_empty_text_beside_an_image() {
    let built = build(C, vec![msg(Role::User, vec![text(""), image()])]);
    assert_eq!(types(&sent(&built)[0]), ["image_url"], "{built}");
}

/// Guard: a chat user turn keeps whitespace text beside an image, and a
/// user turn of only empty text is sent unchanged.
#[test]
fn guard_chat_user_whitespace_and_lone_empty_text_are_sent() {
    let built = build(C, vec![msg(Role::User, vec![text(" "), image()])]);
    assert_eq!(types(&sent(&built)[0]), ["text", "image_url"], "{built}");
    let built = build(C, vec![msg(Role::User, vec![text("")])]);
    assert_eq!(
        sent(&built)[0],
        json!({"role": "user", "content": ""}),
        "{built}"
    );
}

/// P5: a chat user turn of a tool result and empty text sends only the
/// `tool` message, with no `user` message of `""`.
#[test]
fn a_chat_user_turn_drops_empty_text_beside_a_tool_result() {
    let built = build(
        C,
        vec![
            msg(Role::User, vec![text("q")]),
            msg(Role::Assistant, vec![tool_use("c1")]),
            msg(Role::User, vec![tool_result("c1"), text("")]),
        ],
    );
    assert_eq!(
        &sent(&built)[2..],
        [json!({"role": "tool", "tool_call_id": "c1", "content": "r"})],
        "{built}"
    );
}

/// Guard: whitespace text beside a tool result is still sent, as a
/// `user` message after the `tool` message.
#[test]
fn guard_chat_user_whitespace_beside_a_tool_result_is_sent() {
    let built = build(
        C,
        vec![
            msg(Role::User, vec![text("q")]),
            msg(Role::Assistant, vec![tool_use("c1")]),
            msg(Role::User, vec![tool_result("c1"), text(" ")]),
        ],
    );
    assert_eq!(
        &sent(&built)[2..],
        [
            json!({"role": "tool", "tool_call_id": "c1", "content": "r"}),
            json!({"role": "user", "content": " "}),
        ],
        "{built}"
    );
}

/// The block types of the user turns after the first assistant turn of
/// Anthropic body `built` (Anthropic joins consecutive user turns).
fn user_types_after_calls(built: &Value) -> Vec<&str> {
    sent(built)[2..]
        .iter()
        .inspect(|m| assert_eq!(m["role"], "user", "{built}"))
        .flat_map(|m| m["content"].as_array().unwrap())
        .map(|b| b["type"].as_str().unwrap())
        .collect()
}

/// P5: a tool-result image across an assistant turn of only whitespace
/// text between results lands after the run, on Anthropic, from an
/// Anthropic client. Before, it was placed before that turn, which was
/// sent as a whitespace text block.
#[test]
fn an_anthropic_tool_result_image_waits_past_a_blank_text_assistant_turn() {
    let call = |id: &str| json!({"type": "tool_use", "id": id, "name": "f", "input": {}});
    let image = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}});
    for blank in [json!([{"type": "text", "text": " "}]), json!(" ")] {
        let body = json!({"model": "m", "max_tokens": 10, "messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [call("t1"), call("t2")]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [image.clone()]}]},
            {"role": "assistant", "content": blank},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t2", "content": "ok"}]}
        ]});
        let req = parse_request(A, &body).unwrap();
        let built = build_request(A, &req, "up").unwrap();
        assert_eq!(
            user_types_after_calls(&built),
            ["tool_result", "tool_result", "image"],
            "{built}"
        );
    }
}

/// P5: the same from a Responses client: an assistant message of only
/// whitespace `output_text` between `function_call_output`s.
#[test]
fn a_responses_tool_output_image_waits_past_a_blank_text_assistant_turn() {
    let call =
        |id: &str| json!({"type": "function_call", "call_id": id, "name": "f", "arguments": "{}"});
    let body = json!({"model": "m", "input": [
        {"role": "user", "content": "q"},
        call("c1"),
        call("c2"),
        {"type": "function_call_output", "call_id": "c1", "output": [
            {"type": "input_text", "text": "ok"},
            {"type": "input_image", "image_url": format!("data:image/png;base64,{PNG}")}
        ]},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": " "}]},
        {"type": "function_call_output", "call_id": "c2", "output": "ok"}
    ]});
    let req = parse_request(R, &body).unwrap();
    let built = build_request(A, &req, "up").unwrap();
    assert_eq!(
        user_types_after_calls(&built),
        ["tool_result", "tool_result", "image"],
        "{built}"
    );
}

// ---------------------------------------------------------------- P6

/// A chat body: an assistant's calls `c1`, `c2`, a `tool` message for
/// `c1` holding an image, then `between`, then the `tool` message for
/// `c2`.
fn chat_run(between: Value) -> Value {
    let call = |id: &str| json!({"id": id, "type": "function", "function": {"name": "f", "arguments": "{}"}});
    json!({"model": "m", "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": null, "tool_calls": [call("c1"), call("c2")]},
        {"role": "tool", "tool_call_id": "c1", "content": [
            {"type": "text", "text": "ok"},
            {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{PNG}")}}
        ]},
        between,
        {"role": "tool", "tool_call_id": "c2", "content": "ok"}
    ]})
}

/// The canonical parts after the calls, as `role:kind` tokens.
fn shape_after_calls(req: &CanonicalRequest) -> Vec<String> {
    req.messages[2..]
        .iter()
        .flat_map(|m| {
            let role = if m.role == Role::User {
                "user"
            } else {
                "assistant"
            };
            m.content.iter().map(move |p| {
                let kind = match p {
                    ContentPart::Text { .. } => "text",
                    ContentPart::Image { .. } => "image",
                    ContentPart::Thinking { .. } => "thinking",
                    ContentPart::ToolResult { tool_use_id, .. } => {
                        return format!("{role}:tr_{tool_use_id}");
                    }
                    _ => "other",
                };
                format!("{role}:{kind}")
            })
        })
        .collect()
}

/// P6: a chat assistant message with empty or null content between the
/// `tool` messages that answer one turn adds no part: the image follows
/// both results, `user[tr c1, tr c2, image]`. Before, it was placed
/// before the second result.
#[test]
fn a_chat_tool_image_waits_past_an_empty_assistant_message() {
    for between in [
        json!({"role": "assistant", "content": ""}),
        json!({"role": "assistant", "content": null}),
    ] {
        let body = chat_run(between);
        let req = parse_request(C, &body).unwrap();
        assert_eq!(req.messages.len(), 3, "{body}");
        assert_eq!(
            shape_after_calls(&req),
            ["user:tr_c1", "user:tr_c2", "user:image"],
            "{body}"
        );
    }
}

/// P6: a user message that adds no part (`content` of `""`, `null` or
/// `[]`) between the `tool` messages that answer one turn is transparent
/// too: the image follows both results, `user[tr c1, tr c2, image]`, and
/// the Anthropic build joins them into one valid user turn. Before, it
/// placed the image before the second result.
#[test]
fn a_chat_tool_image_waits_past_a_user_message_that_adds_nothing() {
    for between in [
        json!({"role": "user", "content": ""}),
        json!({"role": "user", "content": null}),
        json!({"role": "user", "content": []}),
    ] {
        let body = chat_run(between);
        let req = parse_request(C, &body).unwrap();
        assert_eq!(req.messages.len(), 3, "{body}");
        assert_eq!(
            shape_after_calls(&req),
            ["user:tr_c1", "user:tr_c2", "user:image"],
            "{body}"
        );
        let built = build_request(A, &req, "up").unwrap();
        let roles: Vec<&str> = sent(&built)
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "user"], "{built}");
        assert_eq!(
            user_types_after_calls(&built),
            ["tool_result", "tool_result", "image"],
            "{built}"
        );
    }
}

/// P6: an assistant message of only empty text parts, of only
/// whitespace text, or of only `reasoning_content` is held past as well: the image follows the second
/// result.
#[test]
fn a_chat_tool_image_waits_past_a_quiet_assistant_message() {
    for (between, quiet) in [
        (
            json!({"role": "assistant", "content": [{"type": "text", "text": ""}]}),
            "assistant:text",
        ),
        (
            json!({"role": "assistant", "content": " "}),
            "assistant:text",
        ),
        (
            json!({"role": "assistant", "content": null, "reasoning_content": "r"}),
            "assistant:thinking",
        ),
    ] {
        let body = chat_run(between);
        let req = parse_request(C, &body).unwrap();
        assert_eq!(
            shape_after_calls(&req),
            ["user:tr_c1", quiet, "user:tr_c2", "user:image"],
            "{body}"
        );
        // On the Anthropic wire the quiet turn is dropped, so the results
        // join and the image follows both.
        let built = build_request(A, &req, "up").unwrap();
        assert_eq!(
            user_types_after_calls(&built),
            ["tool_result", "tool_result", "image"],
            "{built}"
        );
    }
}

/// Guard: an assistant message with real text still places the image
/// before it.
#[test]
fn guard_a_chat_tool_image_flushes_before_assistant_text() {
    let body = chat_run(json!({"role": "assistant", "content": "a"}));
    let req = parse_request(C, &body).unwrap();
    assert_eq!(
        shape_after_calls(&req),
        ["user:tr_c1", "user:image", "assistant:text", "user:tr_c2"],
        "{body}"
    );
}
