//! Default-deny follow-ups: an Anthropic `document` of a known source type
//! whose payload is not a string (F1) and a Responses `reasoning` item
//! whose summary words the parser cannot read (F2) are passthrough only;
//! the Anthropic writer sends no empty text block in an assistant turn
//! (F3); a Responses `input_image` / `input_file` with no usable source is
//! opaque (F4), judged by the source the parser reads, so a blank field
//! shadowing a usable one is opaque too, and pins the file id it holds. Dialect-level tests on the public API, so they run
//! unchanged against the code before the change: each fails there, but
//! the ones named guards, which pass on both.

use pill_router_core::ApiDialect;
use pill_router_proxy::canonical::{
    CanonMessage, CanonicalRequest, ContentPart, FileProvider, Role,
};
use pill_router_proxy::dialect::{MediaShape, build_request, parse_request, scan_media};
use serde_json::{Value, json};

const A: ApiDialect = ApiDialect::AnthropicMessages;
const R: ApiDialect = ApiDialect::OpenaiResponses;

fn assert_wire_items(got: &MediaShape, body: &Value) {
    assert!(got.wire_items && got.passthrough_only(), "{body}");
    assert!(
        !got.state && !got.responses_only() && !got.reasoning_ids,
        "{body}"
    );
}

/// A Responses body: `item`, then a user `q`.
fn responses_with(item: Value) -> Value {
    json!({"model": "m", "input": [item, {"role": "user", "content": "q"}]})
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

// ---------------------------------------------------------------- F1

/// F1: a `document` of a known source type whose payload (`data` for
/// `text` and `base64`, `url` for `url`, `file_id` for `file`) is present,
/// not null and not a string marks `wire_items`, in a message, a
/// `tool_result` and the `system`. Before, the parser read it as empty.
#[test]
fn an_anthropic_document_with_a_non_string_payload_is_passthrough_only() {
    for src in [
        json!({"type": "text", "media_type": "text/plain", "data": 42}),
        json!({"type": "base64", "media_type": "application/pdf", "data": {}}),
        json!({"type": "url", "url": 1}),
        json!({"type": "file", "file_id": []}),
    ] {
        for body in anthropic_sites(json!({"type": "document", "source": src})) {
            assert_wire_items(&scan_media(A, &body), &body);
        }
    }
}

/// Guard: a missing, null or empty-string payload, and a string one, are
/// not marked.
#[test]
fn guard_an_anthropic_document_with_a_string_or_no_payload_is_unmarked() {
    for src in [
        json!({"type": "text", "media_type": "text/plain", "data": ""}),
        json!({"type": "text", "media_type": "text/plain"}),
        json!({"type": "text", "media_type": "text/plain", "data": null}),
        json!({"type": "text", "media_type": "text/plain", "data": "words"}),
        json!({"type": "base64", "media_type": "application/pdf", "data": "JVBERg=="}),
        json!({"type": "url", "url": "https://example.com/a.pdf"}),
        json!({"type": "file", "file_id": "file_1"}),
    ] {
        for body in anthropic_sites(json!({"type": "document", "source": src})) {
            assert!(!scan_media(A, &body).wire_items, "{body}");
        }
    }
}

// ---------------------------------------------------------------- F2

/// F2: a `reasoning` item whose `summary` is not an array or null, holds
/// an element that is not an object, or an element whose `text` is not a
/// string marks `wire_items`. Before, the parser dropped those words.
#[test]
fn a_responses_reasoning_summary_the_parser_cannot_read_is_passthrough_only() {
    for summary in [
        json!([{"type": "summary_text", "text": 7}]),
        json!(["x"]),
        json!("x"),
        json!([{"type": "summary_text", "text": "ok"}, 3]),
        json!([{"type": "summary_text", "text": ["a"]}]),
    ] {
        let body = responses_with(json!({
            "type": "reasoning", "summary": summary, "encrypted_content": "gAAAAB"
        }));
        assert_wire_items(&scan_media(R, &body), &body);
    }
}

/// Guard: an empty or readable summary, an element with no or a null
/// `text`, and a Codex-shaped encrypted reasoning item are not marked.
#[test]
fn guard_a_readable_responses_reasoning_summary_is_unmarked() {
    for item in [
        json!({"type": "reasoning", "summary": [], "encrypted_content": "gAAAAB"}),
        json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": "ok"}], "encrypted_content": "gAAAAB"}),
        json!({"type": "reasoning", "summary": [{"type": "summary_text"}], "encrypted_content": "gAAAAB"}),
        json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": null}], "encrypted_content": "gAAAAB"}),
        json!({"type": "reasoning", "summary": null, "encrypted_content": "gAAAAB"}),
        // As Codex CLI resends it.
        json!({"type": "reasoning", "id": "rs_1", "summary": [
            {"type": "summary_text", "text": "**Planning**\n\nLooking at the files."}
        ], "content": null, "encrypted_content": "gAAAAABpZ0x"}),
    ] {
        let body = responses_with(item);
        let got = scan_media(R, &body);
        assert!(!got.wire_items && !got.passthrough_only(), "{body}");
    }
}

// ---------------------------------------------------------------- F3

fn msg(role: Role, content: Vec<ContentPart>) -> CanonMessage {
    CanonMessage { role, content }
}

fn text(t: &str) -> ContentPart {
    ContentPart::Text { text: t.into() }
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

fn build_anthropic(messages: Vec<CanonMessage>) -> Value {
    let req = CanonicalRequest {
        model: "m".into(),
        messages,
        ..Default::default()
    };
    build_request(A, &req, "up").unwrap()
}

fn sent(built: &Value) -> &[Value] {
    built["messages"].as_array().unwrap()
}

/// F3: an assistant turn holding only an empty text block, between tool
/// turns, adds no message. Before, it sent `{"type":"text","text":""}`,
/// which the Anthropic API rejects.
#[test]
fn an_anthropic_assistant_turn_of_only_empty_text_adds_no_message() {
    let built = build_anthropic(vec![
        msg(Role::User, vec![text("q")]),
        msg(Role::Assistant, vec![tool_use("t1")]),
        msg(Role::User, vec![tool_result("t1")]),
        msg(Role::Assistant, vec![text("")]),
        msg(Role::User, vec![text("next")]),
    ]);
    let roles: Vec<&str> = sent(&built)
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "assistant", "user", "user"], "{built}");
    assert!(!built.to_string().contains(r#""text":"""#), "{built}");
}

/// F3: an assistant turn of an empty text block and a `tool_use` sends
/// only the `tool_use`.
#[test]
fn an_anthropic_assistant_turn_sends_no_empty_text_block() {
    let built = build_anthropic(vec![
        msg(Role::User, vec![text("q")]),
        msg(Role::Assistant, vec![text(""), tool_use("t1")]),
        msg(Role::User, vec![tool_result("t1")]),
    ]);
    let m = &sent(&built)[1];
    assert_eq!(m["role"], "assistant", "{built}");
    let types: Vec<&str> = m["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, ["tool_use"], "{built}");
}

/// Guard: whitespace in an assistant turn is still sent, and a user turn
/// of an empty text block is unchanged.
#[test]
fn guard_anthropic_whitespace_and_user_empty_text_are_sent() {
    let built = build_anthropic(vec![
        msg(Role::User, vec![text("q")]),
        msg(Role::Assistant, vec![text(" ")]),
        msg(Role::User, vec![text("")]),
    ]);
    let msgs = sent(&built);
    assert_eq!(msgs.len(), 3, "{built}");
    assert_eq!(
        msgs[1],
        json!({"role": "assistant", "content": [{"type": "text", "text": " "}]})
    );
    assert_eq!(
        msgs[2],
        json!({"role": "user", "content": [{"type": "text", "text": ""}]})
    );
}

/// F3 with a tool-result image: an Anthropic client's assistant turn of
/// only empty text between the results that answer one turn's calls is
/// dropped, so the lifted image waits past it and follows both results.
/// Before, the image was placed before that turn, which was sent as an
/// empty text block.
#[test]
fn a_tool_result_image_waits_past_an_empty_text_assistant_turn() {
    let call = |id: &str| json!({"type": "tool_use", "id": id, "name": "f", "input": {}});
    let image = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}});
    for empty in [json!([{"type": "text", "text": ""}]), json!("")] {
        let body = json!({"model": "m", "max_tokens": 10, "messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [call("t1"), call("t2")]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [image.clone()]}]},
            {"role": "assistant", "content": empty},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t2", "content": "ok"}]}
        ]});
        let req = parse_request(A, &body).unwrap();
        let built = build_request(A, &req, "up").unwrap();
        // The user turns after the calls, as Anthropic joins them.
        let after: Vec<&str> = sent(&built)[2..]
            .iter()
            .inspect(|m| assert_eq!(m["role"], "user", "{built}"))
            .flat_map(|m| m["content"].as_array().unwrap())
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(after, ["tool_result", "tool_result", "image"], "{built}");
    }
}

// ---------------------------------------------------------------- F4

fn assert_opaque(body: &Value) {
    let got = scan_media(R, body);
    assert!(got.opaque && got.passthrough_only(), "{body}");
}

/// F4: an `input_image` with no non-blank string URL and no file id, bare
/// or in a message's content, is opaque. Before, the parser sent an empty
/// URL.
#[test]
fn a_responses_input_image_with_no_source_is_opaque() {
    for part in [
        json!({"type": "input_image"}),
        json!({"type": "input_image", "image_url": ""}),
        json!({"type": "input_image", "image_url": "  "}),
        json!({"type": "input_image", "image_url": {"url": 5}}),
        json!({"type": "input_image", "image_url": null, "file_id": 3}),
    ] {
        assert_opaque(&responses_with(part.clone()));
        assert_opaque(&responses_with(
            json!({"role": "user", "content": [part.clone(), {"type": "input_text", "text": "q"}]}),
        ));
        assert_opaque(&responses_with(
            json!({"role": "assistant", "content": [part.clone()]}),
        ));
        assert_opaque(&responses_with(json!({
            "type": "function_call_output", "call_id": "c", "output": [part.clone()]
        })));
        assert_opaque(&json!({"model": "m", "instructions": [part], "input": "q"}));
    }
}

/// F4: an `input_file` with no non-blank string `file_data`, `file_url` or
/// `file_id` is opaque.
#[test]
fn a_responses_input_file_with_no_source_is_opaque() {
    for part in [
        json!({"type": "input_file"}),
        json!({"type": "input_file", "filename": "a.pdf"}),
        json!({"type": "input_file", "file_url": "", "file_data": " ", "file_id": ""}),
        json!({"type": "input_file", "file_url": 1}),
    ] {
        assert_opaque(&responses_with(part.clone()));
        assert_opaque(&responses_with(json!({"role": "user", "content": [part]})));
    }
}

/// Guard: a URL image, a file-id image (opaque, pinned as today) and a
/// file with a URL behave as before.
#[test]
fn guard_responses_images_and_files_with_a_source_are_unchanged() {
    for part in [
        json!({"type": "input_image", "image_url": "https://example.com/a.png"}),
        json!({"type": "input_image", "image_url": {"url": "https://example.com/a.png"}}),
        json!({"type": "input_file", "file_url": "https://example.com/a.pdf"}),
        json!({"type": "input_file", "file_data": "data:application/pdf;base64,JVBERg==", "filename": "a.pdf"}),
    ] {
        let body = responses_with(json!({"role": "user", "content": [part]}));
        let got = scan_media(R, &body);
        assert!(!got.opaque && !got.passthrough_only(), "{body}");
    }
    let body = responses_with(
        json!({"role": "user", "content": [{"type": "input_image", "file_id": "file_1"}]}),
    );
    let got = scan_media(R, &body);
    assert!(got.opaque && !got.file_ids.is_empty(), "{body}");
    let body = responses_with(
        json!({"role": "user", "content": [{"type": "input_file", "file_id": "file_1"}]}),
    );
    let got = scan_media(R, &body);
    assert!(!got.opaque && !got.file_ids.is_empty(), "{body}");
}

/// F4: the parser reads the first present of `file_data`, `file_url` and
/// `file_id`, so a blank one shadows a usable later source: opaque. Before,
/// any usable field cleared it, and the parser sent an empty URL.
#[test]
fn a_responses_input_file_whose_read_source_is_blank_is_opaque() {
    let part =
        json!({"type": "input_file", "file_data": "", "file_url": "https://example.com/a.pdf"});
    assert_opaque(&responses_with(json!({"role": "user", "content": [part]})));
}

/// F4: a blank `file_url` beside a `file_id` is opaque, and the file id
/// is pinned as one alone is. Before, neither.
#[test]
fn a_responses_input_file_with_a_blank_url_and_a_file_id_is_opaque_and_pinned() {
    let part = json!({"type": "input_file", "file_url": "", "file_id": "file_1"});
    let body = responses_with(json!({"role": "user", "content": [part]}));
    assert_opaque(&body);
    assert!(
        scan_media(R, &body).file_ids.contains(FileProvider::Openai),
        "{body}"
    );
}

/// F4: an `input_image` with a blank URL beside a `file_id` pins the file
/// id as one alone does. Before, it was opaque but unpinned.
#[test]
fn a_responses_input_image_with_a_blank_url_and_a_file_id_is_pinned() {
    let part = json!({"type": "input_image", "image_url": "", "file_id": "file_1"});
    let body = responses_with(json!({"role": "user", "content": [part]}));
    assert_opaque(&body);
    assert!(
        scan_media(R, &body).file_ids.contains(FileProvider::Openai),
        "{body}"
    );
}

/// Guard: a file by URL is not opaque; a file by id alone is pinned (and
/// not opaque, as before); an image by id alone is opaque and pinned.
#[test]
fn guard_responses_sources_read_first_are_unchanged() {
    let body = responses_with(json!({"role": "user", "content": [
        {"type": "input_file", "file_url": "https://example.com/a.pdf"}
    ]}));
    assert!(!scan_media(R, &body).opaque, "{body}");
    let body = responses_with(json!({"role": "user", "content": [
        {"type": "input_file", "file_id": "file_1"}
    ]}));
    let got = scan_media(R, &body);
    assert!(
        !got.opaque && got.file_ids.contains(FileProvider::Openai),
        "{body}"
    );
    let body = responses_with(json!({"role": "user", "content": [
        {"type": "input_image", "file_id": "file_1"}
    ]}));
    let got = scan_media(R, &body);
    assert!(
        got.opaque && got.file_ids.contains(FileProvider::Openai),
        "{body}"
    );
}
