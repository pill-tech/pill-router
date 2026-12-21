//! N3 follow-up, message-level parts: chat `user` / `assistant` content
//! (M1) and Anthropic message content (M2) have a default-deny
//! allow-list, a bare string or a type-less part with a string `text` is
//! text in place, and an Anthropic `redacted_thinking` with data is pinned
//! like a reasoning item by `id` (M3). Dialect-level tests on the public
//! API, so they run unchanged against the code before the change (where
//! each fails).

use pill_router_core::ApiDialect;
use pill_router_proxy::canonical::{CanonicalRequest, ContentPart, Role};
use pill_router_proxy::dialect::{MediaShape, build_request, parse_request, scan_media};
use serde_json::{Value, json};

const C: ApiDialect = ApiDialect::OpenaiChat;
const A: ApiDialect = ApiDialect::AnthropicMessages;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAE=";
const PDF: &str = "JVBERi0xLjcK";
const WAV: &str = "UklGRiQAAABXQVZFZm10IBAAAAABAAEAQB8AAEAfAAABAAgAZGF0YQAAAAA=";

/// A chat body whose `role` message holds `content` (after a user `q` when
/// it is an assistant message).
fn chat_with(role: &str, content: Value) -> Value {
    let mut messages = vec![];
    if role == "assistant" {
        messages.push(json!({"role": "user", "content": "q"}));
    }
    messages.push(json!({"role": role, "content": content}));
    json!({"model": "m", "messages": messages})
}

/// An Anthropic body whose `role` message holds `content` (after a user
/// `q` when it is an assistant message).
fn anthropic_with(role: &str, content: Value) -> Value {
    let mut messages = vec![];
    if role == "assistant" {
        messages.push(json!({"role": "user", "content": "q"}));
    }
    messages.push(json!({"role": role, "content": content}));
    json!({"model": "m", "max_tokens": 10, "messages": messages})
}

fn texts(req: &CanonicalRequest, role: Role) -> Vec<String> {
    req.messages
        .iter()
        .filter(|m| m.role == role)
        .flat_map(|m| &m.content)
        .filter_map(|p| match p {
            ContentPart::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn assert_wire_items(got: &MediaShape, body: &Value) {
    assert!(got.wire_items && got.passthrough_only(), "{body}");
    assert!(
        !got.state && !got.responses_only() && !got.reasoning_ids,
        "{body}"
    );
}

/// U1 (M1): a chat `user` or `assistant` part off the allow-list (an
/// unknown type, a non-string `type`) marks `wire_items`, and so does a
/// `content` that is an object or another non-array, non-string value.
/// Before, the parser dropped the part with no mark.
#[test]
fn chat_message_parts_off_the_allow_list_are_passthrough_only() {
    chat_message_parts_on_the_allow_list_are_unmarked();
    for role in ["user", "assistant"] {
        for part in [
            json!({"type": "future_part", "data": 1}),
            json!({"type": "input_text", "text": "a"}),
            json!({"type": "audio_url", "audio_url": {"url": "https://x/a.wav"}}),
            json!({"type": 7, "text": "x"}),
            json!({"type": {"k": "v"}}),
        ] {
            let body = chat_with(role, json!([{"type": "text", "text": "a"}, part]));
            assert_wire_items(&scan_media(C, &body), &body);
        }
        for content in [json!({"type": "text", "text": "a"}), json!(5), json!(true)] {
            let body = chat_with(role, content);
            assert_wire_items(&scan_media(C, &body), &body);
        }
    }
    // A role the parser reads as `user` (a missing one) has the same rule.
    let body = json!({"model": "m", "messages": [
        {"content": [{"type": "future_part"}]}]});
    assert_wire_items(&scan_media(C, &body), &body);
}

/// U1 (M1): `refusal`, the five known types, a type-less part, a bare
/// string and a string, null, empty or missing `content` stay unmarked
/// in a `user` or `assistant` message (a guard, checked first by the
/// test above).
fn chat_message_parts_on_the_allow_list_are_unmarked() {
    let parts = [
        json!({"type": "text", "text": "a"}),
        json!({"type": "refusal", "refusal": "No."}),
        json!({"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{PNG}")}}),
        json!({"type": "input_audio", "input_audio": {"data": WAV, "format": "wav"}}),
        json!({"type": "file", "file": {"file_data": format!("data:application/pdf;base64,{PDF}"),
                                        "filename": "a.pdf"}}),
        json!({"type": "video_url", "video_url": {"url": "https://x/a.mp4"}}),
        json!({"text": "a"}),
        json!({"type": null, "text": "a"}),
        json!({"type": null}),
        json!({}),
        json!("bare"),
    ];
    for role in ["user", "assistant"] {
        for part in &parts {
            let body = chat_with(role, json!([part]));
            assert!(!scan_media(C, &body).wire_items, "{body}");
        }
        for content in [json!("a"), json!(""), Value::Null, json!([])] {
            let body = chat_with(role, content);
            assert!(!scan_media(C, &body).wire_items, "{body}");
        }
        let body = json!({"model": "m", "messages": [{"role": role}]});
        assert!(!scan_media(C, &body).wire_items, "{body}");
    }
    // `refusal` in flattened content stays marked (N3 R3).
    let body = json!({"model": "m", "messages": [
        {"role": "system", "content": [{"type": "refusal", "refusal": "No."}]},
        {"role": "user", "content": "q"}]});
    assert!(scan_media(C, &body).wire_items, "{body}");
}

/// U1 (M1): a bare string and a type-less part with a string `text` in
/// chat `user` / `assistant` content are text, in order, and reach an
/// Anthropic build. Before, both were dropped.
#[test]
fn chat_bare_strings_and_typeless_text_are_text_in_order() {
    let body = json!({"model": "m", "messages": [
        {"role": "user", "content": [
            "one", {"type": "text", "text": "two"}, {"text": "three"},
            {"type": null, "text": "four"}, {"type": null}]},
        {"role": "assistant", "content": ["five", {"text": "six"}]},
        {"role": "user", "content": "seven"}]});
    let req = parse_request(C, &body).unwrap();
    assert_eq!(
        texts(&req, Role::User),
        ["one", "two", "three", "four", "seven"]
    );
    assert_eq!(texts(&req, Role::Assistant), ["five", "six"]);
    let built = build_request(A, &req, "m").unwrap();
    let words: Vec<&str> = built["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap())
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert_eq!(
        words,
        ["one", "two", "three", "four", "five", "six", "seven"],
        "{built}"
    );
}

/// The Anthropic message blocks with no neutral form (server tool, MCP,
/// code execution, `compaction`). A `server_tool_use` here has no `name`;
/// server-side web search is translated as text (`web_search_blocks.rs`).
const OPAQUE: [&str; 9] = [
    "server_tool_use",
    "web_fetch_tool_result",
    "tool_search_tool_result",
    "mcp_tool_use",
    "mcp_tool_result",
    "code_execution_tool_result",
    "bash_code_execution_tool_result",
    "text_editor_code_execution_tool_result",
    "compaction",
];

/// U2 (M2): an Anthropic message block off the allow-list marks
/// `wire_items`: each server tool / MCP / code execution / `compaction`
/// block, `container_upload`, a message-level `search_result`,
/// `tool_reference`, an unknown type and a non-string `type`, and so does
/// an object (or other non-array, non-string) `content`. Before, the
/// parser dropped them with no mark.
#[test]
fn anthropic_message_blocks_off_the_allow_list_are_passthrough_only() {
    anthropic_message_blocks_on_the_allow_list_are_unmarked();
    let mut blocks: Vec<Value> = OPAQUE
        .iter()
        .map(|t| json!({"type": t, "id": "srvtoolu_1", "content": []}))
        .collect();
    blocks.extend([
        json!({"type": "container_upload", "file_id": "file_1"}),
        json!({"type": "search_result", "source": "https://x", "title": "t",
               "content": [{"type": "text", "text": "found"}]}),
        json!({"type": "tool_reference", "tool_name": "f"}),
        json!({"type": "future_block", "x": 1}),
        json!({"type": 7, "text": "x"}),
        json!({"type": ["text"], "text": "x"}),
    ]);
    for role in ["user", "assistant"] {
        for block in &blocks {
            let body = anthropic_with(role, json!([{"type": "text", "text": "a"}, block]));
            assert_wire_items(&scan_media(A, &body), &body);
        }
        for content in [json!({"type": "text", "text": "a"}), json!(5), json!(false)] {
            let body = anthropic_with(role, content);
            assert_wire_items(&scan_media(A, &body), &body);
        }
    }
}

/// U2 (M2): the six translated block types, a type-less block, a bare
/// string and a string, null or missing `content` stay unmarked (a guard,
/// checked first by the test above).
fn anthropic_message_blocks_on_the_allow_list_are_unmarked() {
    let user = [
        json!({"type": "text", "text": "a"}),
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}),
        json!({"type": "document", "source": {"type": "base64", "media_type": "application/pdf",
                                               "data": PDF}}),
        json!({"type": "tool_result", "tool_use_id": "t1", "content": "r"}),
        json!({"text": "a"}),
        json!({"type": null, "text": "a"}),
        json!({}),
        json!("bare"),
    ];
    for block in &user {
        let body = anthropic_with("user", json!([block]));
        let got = scan_media(A, &body);
        assert!(!got.wire_items && !got.reasoning_ids, "{body}");
    }
    for block in [
        json!({"type": "text", "text": "a"}),
        json!({"type": "thinking", "thinking": "t", "signature": "sig"}),
        json!({"type": "tool_use", "id": "t1", "name": "f", "input": {}}),
    ] {
        let body = anthropic_with("assistant", json!([block]));
        let got = scan_media(A, &body);
        assert!(!got.wire_items && !got.reasoning_ids, "{body}");
    }
    for content in [json!("a"), Value::Null, json!([])] {
        let body = anthropic_with("user", content);
        assert!(!scan_media(A, &body).wire_items, "{body}");
    }
    let body = json!({"model": "m", "max_tokens": 10, "messages": [{"role": "user"}]});
    assert!(!scan_media(A, &body).wire_items, "{body}");
}

/// U2 (M2): a bare string and a type-less block with a string `text` in
/// Anthropic message content are text, in order (a type-less block with
/// no `text` adds nothing). Before, both were dropped.
#[test]
fn anthropic_bare_strings_and_typeless_text_are_text_in_order() {
    let body = json!({"model": "m", "max_tokens": 10, "messages": [
        {"role": "user", "content": [
            "one", {"type": "text", "text": "two"}, {"text": "three"},
            {"type": null, "text": "four"}, {}]},
        {"role": "assistant", "content": ["five", {"text": "six"}]}]});
    let req = parse_request(A, &body).unwrap();
    assert_eq!(texts(&req, Role::User), ["one", "two", "three", "four"]);
    assert_eq!(texts(&req, Role::Assistant), ["five", "six"]);
    let built = build_request(C, &req, "m").unwrap();
    let s = built.to_string();
    for w in ["one", "two", "three", "four", "five", "six"] {
        assert!(s.contains(w), "{w}: {s}");
    }
}

/// U4 (M3): a `redacted_thinking` block whose `data` is a non-empty
/// string sets `reasoning_ids` (never `wire_items`); an empty, missing or
/// non-string `data` marks nothing. Before, nothing was marked.
#[test]
fn redacted_thinking_with_data_is_pinned_like_reasoning_by_id() {
    let asst =
        |block: Value| anthropic_with("assistant", json!([block, {"type": "text", "text": "a"}]));
    let body = asst(json!({"type": "redacted_thinking", "data": "EmwKAhgBEgy"}));
    let got = scan_media(A, &body);
    assert!(got.reasoning_ids, "{body}");
    assert!(
        !got.wire_items && !got.passthrough_only() && !got.state && !got.is_empty(),
        "{body}"
    );
    for block in [
        json!({"type": "redacted_thinking", "data": ""}),
        json!({"type": "redacted_thinking"}),
        json!({"type": "redacted_thinking", "data": null}),
    ] {
        let body = asst(block);
        let got = scan_media(A, &body);
        assert!(
            !got.reasoning_ids && !got.wire_items && got.is_empty(),
            "{body}"
        );
    }
}
