//! Default-deny siblings: off-list message roles on the Responses and
//! Anthropic wires (G1), a message's own top-level `text` on chat and
//! Anthropic (G2), a text part whose `text` is not a string on every wire
//! (G3), a Responses message `content` that is an object, a number or a
//! bool (G7), and a Responses `tool_choice` holding both `name` and
//! `function` (N1) are passthrough only; a type-less part or bare string
//! in Responses user / assistant content (G6) and a bare top-level
//! `input_text` / `input_image` item (G8) are read in place.
//! Dialect-level tests on the public API, so they run unchanged against
//! the code before the change: each fails there, but the ones named
//! guards, which pass on both.

use pill_router_core::{ApiDialect, Modality};
use pill_router_proxy::canonical::{CanonicalRequest, ContentPart, ImageSource, Role};
use pill_router_proxy::dialect::{MediaShape, parse_request, scan_media};
use serde_json::{Value, json};

const C: ApiDialect = ApiDialect::OpenaiChat;
const A: ApiDialect = ApiDialect::AnthropicMessages;
const R: ApiDialect = ApiDialect::OpenaiResponses;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAE=";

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

/// A chat body: a user `q`, then `m`.
fn chat_with(m: Value) -> Value {
    json!({"model": "m", "messages": [{"role": "user", "content": "q"}, m]})
}

/// An Anthropic body: a user `q`, then `m`.
fn anthropic_with(m: Value) -> Value {
    json!({"model": "m", "max_tokens": 10, "messages": [{"role": "user", "content": "q"}, m]})
}

fn parts(req: &CanonicalRequest, role: Role) -> Vec<&ContentPart> {
    req.messages
        .iter()
        .filter(|m| m.role == role)
        .flat_map(|m| &m.content)
        .collect()
}

fn texts(req: &CanonicalRequest, role: Role) -> Vec<String> {
    parts(req, role)
        .into_iter()
        .filter_map(|p| match p {
            ContentPart::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------- G1

/// G1: a Responses message item in `input` (typed `message`, or type-less)
/// whose `role` is a string off `user`, `assistant`, `system`,
/// `developer` marks `wire_items`. Before, the parser read it as `user`
/// with no mark.
#[test]
fn a_responses_message_with_an_off_list_role_is_passthrough_only() {
    for item in [
        json!({"type": "message", "role": "tool", "content": "hi"}),
        json!({"role": "critic", "content": [{"type": "input_text", "text": "x"}]}),
        json!({"type": "message", "role": "function", "content": "x"}),
    ] {
        let body = responses_with(item);
        assert_wire_items(&scan_media(R, &body), &body);
    }
}

/// G1 guard (passes on base too): an on-list role, and a missing or
/// non-string one (still read as `user`), stay unmarked.
#[test]
fn guard_a_responses_message_with_an_on_list_or_no_string_role_is_unmarked() {
    for item in [
        json!({"type": "message", "role": "user", "content": "x"}),
        json!({"type": "message", "role": "assistant", "content": "x"}),
        json!({"type": "message", "role": "system", "content": "x"}),
        json!({"role": "developer", "content": "x"}),
        json!({"type": "message", "content": "x"}),
        json!({"type": "message", "role": null, "content": "x"}),
        json!({"role": 7, "content": "x"}),
    ] {
        let body = responses_with(item);
        assert!(!scan_media(R, &body).wire_items, "{body}");
    }
}

/// G1: an Anthropic message whose `role` is a string off `user`,
/// `assistant` marks `wire_items`. Before, the parser read it as `user`
/// with no mark.
#[test]
fn an_anthropic_message_with_an_off_list_role_is_passthrough_only() {
    for m in [
        json!({"role": "system", "content": "x"}),
        json!({"role": "tool", "content": [{"type": "text", "text": "x"}]}),
    ] {
        let body = anthropic_with(m);
        assert_wire_items(&scan_media(A, &body), &body);
    }
}

/// G1 guard (passes on base too).
#[test]
fn guard_an_anthropic_message_with_an_on_list_or_no_string_role_is_unmarked() {
    for m in [
        json!({"role": "user", "content": "x"}),
        json!({"role": "assistant", "content": "x"}),
        json!({"content": "x"}),
        json!({"role": null, "content": "x"}),
        json!({"role": 7, "content": "x"}),
    ] {
        let body = anthropic_with(m);
        assert!(!scan_media(A, &body).wire_items, "{body}");
    }
}

// ---------------------------------------------------------------- G2

/// G2: a chat message of any role with a non-blank `text` of its own
/// marks `wire_items` (the parse reads `content` only). Before, the words
/// were lost with no mark.
#[test]
fn a_chat_message_with_its_own_text_is_passthrough_only() {
    for m in [
        json!({"role": "user", "text": "hi"}),
        json!({"role": "system", "text": "x", "content": "y"}),
        json!({"role": "tool", "tool_call_id": "t", "text": "x"}),
    ] {
        let body = chat_with(m);
        assert_wire_items(&scan_media(C, &body), &body);
    }
}

/// G2: the same for an Anthropic message of any role.
#[test]
fn an_anthropic_message_with_its_own_text_is_passthrough_only() {
    for m in [
        json!({"role": "user", "text": "hi"}),
        json!({"role": "assistant", "text": "x", "content": [{"type": "text", "text": "a"}]}),
    ] {
        let body = anthropic_with(m);
        assert_wire_items(&scan_media(A, &body), &body);
    }
}

/// G2 guard (passes on base too): a blank, null or missing `text` carries
/// nothing.
#[test]
fn guard_a_blank_null_or_missing_message_text_is_unmarked() {
    for text in [Some(json!("  ")), Some(Value::Null), None] {
        let mut m = json!({"role": "user", "content": "x"});
        if let Some(t) = &text {
            m["text"] = t.clone();
        }
        let body = chat_with(m.clone());
        assert!(!scan_media(C, &body).wire_items, "{body}");
        let body = anthropic_with(m);
        assert!(!scan_media(A, &body).wire_items, "{body}");
    }
}

// ---------------------------------------------------------------- G3

/// G3: a text part (`text`, `input_text`, `output_text`, or type-less)
/// whose `text` is present and not a string marks `wire_items`, at every
/// site a Responses part is read by its `text`. Before, every parser
/// dropped those words with no mark.
#[test]
fn a_responses_text_part_with_a_non_string_text_is_passthrough_only() {
    let msg = |role: &str, part: Value| json!({"type": "message", "role": role, "content": [part]});
    for body in [
        responses_with(msg("user", json!({"type": "input_text", "text": 5}))),
        responses_with(msg("assistant", json!({"type": "output_text", "text": {}}))),
        responses_with(msg("developer", json!({"type": "input_text", "text": 5}))),
        responses_with(msg("user", json!({"text": 7}))),
        responses_with(msg("user", json!({"type": null, "text": false}))),
        responses_with(json!({"type": "function_call_output", "call_id": "c1",
            "output": [{"type": "text", "text": true}]})),
        responses_with(json!({"type": "input_text", "text": 5})),
        json!({"model": "m", "instructions": [{"type": "input_text", "text": [1]}], "input": "q"}),
        json!({"model": "m", "instructions": [{"text": 7}], "input": "q"}),
        json!({"model": "m", "instructions": [{"role": "developer",
            "content": [{"type": "input_text", "text": 5}]}], "input": "q"}),
    ] {
        assert_wire_items(&scan_media(R, &body), &body);
    }
}

/// G3 on chat: a user, assistant, `tool` or `system` message's text part
/// with a non-string `text`.
#[test]
fn a_chat_text_part_with_a_non_string_text_is_passthrough_only() {
    for m in [
        json!({"role": "user", "content": [{"type": "text", "text": 5}]}),
        json!({"role": "assistant", "content": [{"text": {"a": 1}}]}),
        json!({"role": "tool", "tool_call_id": "t", "content": [{"type": "text", "text": 5}]}),
        json!({"role": "system", "content": [{"type": "text", "text": [1]}]}),
    ] {
        let body = chat_with(m);
        assert_wire_items(&scan_media(C, &body), &body);
    }
}

/// G3 on Anthropic: a message block, a `tool_result`'s block and a
/// `system` block with a non-string `text`.
#[test]
fn an_anthropic_text_block_with_a_non_string_text_is_passthrough_only() {
    for body in [
        anthropic_with(json!({"role": "user", "content": [{"type": "text", "text": 5}]})),
        anthropic_with(json!({"role": "user", "content": [{"type": "tool_result",
            "tool_use_id": "t", "content": [{"type": "text", "text": 5}]}]})),
        json!({"model": "m", "max_tokens": 10, "system": [{"type": "text", "text": 5}],
            "messages": [{"role": "user", "content": "q"}]}),
    ] {
        assert_wire_items(&scan_media(A, &body), &body);
    }
}

/// G3 guard (passes on base too): a string `text`, an empty one included,
/// stays unmarked at the same sites.
#[test]
fn guard_a_text_part_with_a_string_text_is_unmarked() {
    for t in ["x", ""] {
        let msg =
            |role: &str, part: Value| json!({"type": "message", "role": role, "content": [part]});
        for body in [
            responses_with(msg("user", json!({"type": "input_text", "text": t}))),
            responses_with(msg("assistant", json!({"type": "output_text", "text": t}))),
            responses_with(msg("user", json!({"text": t}))),
            responses_with(json!({"type": "function_call_output", "call_id": "c1",
                "output": [{"type": "text", "text": t}]})),
            responses_with(json!({"type": "input_text", "text": t})),
            json!({"model": "m", "instructions": [{"type": "input_text", "text": t}], "input": "q"}),
        ] {
            assert!(!scan_media(R, &body).wire_items, "{body}");
        }
        for m in [
            json!({"role": "user", "content": [{"type": "text", "text": t}]}),
            json!({"role": "tool", "tool_call_id": "t", "content": [{"type": "text", "text": t}]}),
        ] {
            let body = chat_with(m);
            assert!(!scan_media(C, &body).wire_items, "{body}");
        }
        for body in [
            anthropic_with(json!({"role": "user", "content": [{"type": "text", "text": t}]})),
            anthropic_with(json!({"role": "user", "content": [{"type": "tool_result",
                "tool_use_id": "t", "content": [{"type": "text", "text": t}]}]})),
            json!({"model": "m", "max_tokens": 10, "system": [{"type": "text", "text": t}],
                "messages": [{"role": "user", "content": "q"}]}),
        ] {
            assert!(!scan_media(A, &body).wire_items, "{body}");
        }
    }
}

// ---------------------------------------------------------------- G7

/// G7: a Responses message item whose `content` is an object, a number or
/// a bool marks `wire_items`, of any role, in `input` and in a non-string
/// `instructions`. Before, a user or assistant one was dropped and a
/// `system` / `developer` one entered the system text as raw JSON, with
/// no mark.
#[test]
fn a_responses_message_with_unreadable_content_is_passthrough_only() {
    for body in [
        responses_with(json!({"role": "user", "content": {"a": 1}})),
        responses_with(json!({"role": "assistant", "content": 5})),
        responses_with(json!({"role": "system", "content": true})),
        json!({"model": "m", "instructions": [{"role": "developer", "content": {}}], "input": "q"}),
    ] {
        assert_wire_items(&scan_media(R, &body), &body);
    }
}

/// G7 guard (passes on base too): a string, array, null or missing
/// `content`.
#[test]
fn guard_a_responses_message_with_readable_content_is_unmarked() {
    for content in [Some(json!("x")), Some(json!([])), Some(Value::Null), None] {
        let mut item = json!({"type": "message", "role": "user"});
        let mut el = json!({"role": "developer"});
        if let Some(c) = &content {
            item["content"] = c.clone();
            el["content"] = c.clone();
        }
        let body = responses_with(item);
        assert!(!scan_media(R, &body).wire_items, "{body}");
        let body = json!({"model": "m", "instructions": [el], "input": "q"});
        assert!(!scan_media(R, &body).wire_items, "{body}");
    }
}

// ---------------------------------------------------------------- N1

/// N1: a Responses function `tool_choice` holding both a `name` and a
/// `function` key marks `wire_tools` (the Responses wire reads `name`, the
/// parser `function.name` first). Before, `{name: "f", function: {name:
/// 7}}` was unmarked and widened to `auto`, and `{name: "f", function:
/// {name: "g"}}` forced `g` on a translation while the wire forces `f`.
#[test]
fn a_responses_tool_choice_with_both_name_and_function_is_wire_only() {
    let tools = json!([
        {"type": "function", "name": "f", "parameters": {"type": "object"}},
        {"type": "function", "name": "g", "parameters": {"type": "object"}}]);
    for choice in [
        json!({"type": "function", "name": "f", "function": {"name": 7}}),
        json!({"type": "function", "name": "f", "function": {"name": "g"}}),
        json!({"type": "function", "name": "f", "function": null}),
    ] {
        let body = json!({"model": "m", "input": "q", "tools": tools, "tool_choice": choice});
        assert!(scan_media(R, &body).wire_tools, "{body}");
    }
}

/// N1 guard (passes on base too): each canonical shape alone stays
/// unmarked; a choice with no `type` is marked.
#[test]
fn guard_a_responses_tool_choice_in_one_shape_is_canonical() {
    let tools = json!([{"type": "function", "name": "f", "parameters": {"type": "object"}}]);
    for (choice, marked) in [
        (json!({"type": "function", "name": "f"}), false),
        (
            json!({"type": "function", "function": {"name": "f"}}),
            false,
        ),
        (json!({"name": "f"}), true),
    ] {
        let body = json!({"model": "m", "input": "q", "tools": tools, "tool_choice": choice});
        assert_eq!(scan_media(R, &body).wire_tools, marked, "{body}");
    }
}

// ---------------------------------------------------------------- G6

/// G6: a type-less part (no `type`, or a null one) with a string `text`,
/// or a bare string, in a Responses user or assistant message's `content`
/// is text in place, in order, and unmarked. Before, the parser dropped
/// it.
#[test]
fn responses_bare_strings_and_typeless_text_are_text_in_order() {
    for (role, r) in [("user", Role::User), ("assistant", Role::Assistant)] {
        let body = json!({"model": "m", "input": [
            {"role": "user", "content": "q"},
            {"type": "message", "role": role, "content": [
                {"text": "hi"}, "there", {"type": null, "text": "you"}]}]});
        assert!(!scan_media(R, &body).wire_items, "{body}");
        let req = parse_request(R, &body).unwrap();
        let want: &[&str] = if r == Role::User {
            &["q", "hi", "there", "you"]
        } else {
            &["hi", "there", "you"]
        };
        assert_eq!(texts(&req, r), want, "{body}");
    }
}

// ---------------------------------------------------------------- G8

/// G8: a bare top-level `input_text` (string `text`) or `input_image` item
/// is user content in place, in order. Before, both were dropped (and the
/// scan still counted the image as top-level image media).
#[test]
fn bare_input_text_and_input_image_items_are_user_content_in_place() {
    let url = format!("data:image/png;base64,{PNG}");
    let body = json!({"model": "m", "input": [
        {"role": "user", "content": "a"},
        {"type": "input_text", "text": "b"},
        {"type": "input_image", "image_url": url},
        {"role": "user", "content": "c"}]});
    let shape = scan_media(R, &body);
    assert!(!shape.wire_items && !shape.passthrough_only(), "{body}");
    assert!(shape.kinds.contains(Modality::Image), "{body}");
    let req = parse_request(R, &body).unwrap();
    assert_eq!(req.messages.len(), 1, "{req:?}");
    let got = parts(&req, Role::User);
    assert_eq!(got.len(), 4, "{got:?}");
    assert!(matches!(got[0], ContentPart::Text { text } if text == "a"));
    assert!(matches!(got[1], ContentPart::Text { text } if text == "b"));
    assert!(
        matches!(got[2], ContentPart::Image { source: ImageSource::Base64 { data, .. } } if data == PNG),
        "{got:?}"
    );
    assert!(matches!(got[3], ContentPart::Text { text } if text == "c"));
    // An `image_url` object reads the same.
    let body = json!({"model": "m", "input": [
        {"type": "input_image", "image_url": {"url": url}}]});
    let req = parse_request(R, &body).unwrap();
    assert!(
        matches!(parts(&req, Role::User)[..], [ContentPart::Image { .. }]),
        "{req:?}"
    );
}
