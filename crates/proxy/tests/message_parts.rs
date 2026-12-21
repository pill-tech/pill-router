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

// N3 review follow-ups (gate/n3-review-followups).

const R: ApiDialect = ApiDialect::OpenaiResponses;

/// A `refusal` part whose words are in its `text`, not its `refusal`.
fn refusal_in_text() -> Value {
    json!({"type": "refusal", "text": "I cannot help with that."})
}

/// F2a: a `refusal` part with a non-blank `text` marks `wire_items`,
/// whatever its `refusal` (Step 4, Minor 2: a readable `refusal` beside it
/// too), wherever a `refusal` part is translated: a Responses message of
/// any role, a non-string `instructions` (a bare part, a message item's
/// part) and a chat `user` / `assistant` message. Every parser reads a
/// `refusal` part by its `refusal` alone, so before, those words were
/// dropped with no mark.
#[test]
fn a_refusal_part_with_its_words_in_text_is_passthrough_only() {
    let shapes = [
        refusal_in_text(),
        json!({"type": "refusal", "refusal": "", "text": "words"}),
        json!({"type": "refusal", "refusal": "  ", "text": "words"}),
        json!({"type": "refusal", "refusal": 7, "text": "words"}),
        json!({"type": "refusal", "refusal": "No.", "text": "more"}),
        json!({"type": "refusal", "refusal": "No.", "text": {"x": 1}}),
    ];
    for part in &shapes {
        let mut bodies = vec![];
        for role in ["system", "developer", "user", "assistant"] {
            bodies.push((
                R,
                json!({"model": "m", "input": [
                    {"type": "message", "role": "user", "content": "q"},
                    {"type": "message", "role": role, "content": [part]}]}),
            ));
        }
        bodies.push((
            R,
            json!({"model": "m", "input": "q", "instructions": [part]}),
        ));
        bodies.push((R, json!({"model": "m", "input": "q", "instructions": part})));
        bodies.push((
            R,
            json!({"model": "m", "input": "q", "instructions": [
                {"type": "message", "role": "developer", "content": [part]}]}),
        ));
        for role in ["user", "assistant"] {
            bodies.push((C, chat_with(role, json!([part]))));
        }
        for (wire, body) in &bodies {
            assert_wire_items(&scan_media(*wire, body), body);
        }
    }
    // A readable `refusal` with no words in a `text`, or one that carries
    // nothing at all, is not marked (its handling is unchanged).
    for part in [
        json!({"type": "refusal", "refusal": "No."}),
        json!({"type": "refusal", "refusal": "No.", "text": "  "}),
        json!({"type": "refusal", "refusal": "No.", "text": null}),
        json!({"type": "refusal", "refusal": ""}),
        json!({"type": "refusal", "refusal": "", "text": "   "}),
        json!({"type": "refusal", "text": null}),
    ] {
        for body in [
            json!({"model": "m", "input": [
                {"type": "message", "role": "assistant", "content": [part]}]}),
            json!({"model": "m", "input": "q", "instructions": [part]}),
        ] {
            assert!(!scan_media(R, &body).wire_items, "{body}");
        }
        let body = chat_with("assistant", json!([part]));
        assert!(!scan_media(C, &body).wire_items, "{body}");
    }
}

/// F2b: a message item of a non-string `instructions` that carries a
/// `text` of its own marks `wire_items`: the system text reads a message
/// item's `content` only, so before, that `text` was dropped with no
/// mark. A blank or null `text` carries nothing and is not marked.
#[test]
fn an_instructions_message_item_with_its_own_text_is_passthrough_only() {
    for item in [
        json!({"role": "developer", "text": "Answer in French."}),
        json!({"type": "message", "role": "developer", "content": "c", "text": "Answer in French."}),
        json!({"type": "message", "role": "system", "content": [
            {"type": "input_text", "text": "c"}], "text": "Answer in French."}),
        json!({"type": "message", "role": "developer", "content": null, "text": {"x": 1}}),
    ] {
        for instructions in [json!([item.clone()]), item.clone()] {
            let body = json!({"model": "m", "input": "q", "instructions": instructions});
            assert_wire_items(&scan_media(R, &body), &body);
        }
    }
    for item in [
        json!({"type": "message", "role": "developer", "content": "c"}),
        json!({"type": "message", "role": "developer", "content": "c", "text": null}),
        json!({"type": "message", "role": "developer", "content": "c", "text": "  "}),
    ] {
        let body = json!({"model": "m", "input": "q", "instructions": [item]});
        assert!(!scan_media(R, &body).wire_items, "{body}");
        // The system text is unchanged: the message's `content`.
        let req = parse_request(R, &body).unwrap();
        assert_eq!(req.system.as_deref(), Some("c"), "{body}");
    }
}

/// Step 4 (P2): a Responses `input` message item (typed `message` or
/// type-less) of any role with a non-blank `text` of its own marks
/// `wire_items`. The parse reads a message item's `content` only (the
/// system text too), so before, `{"role": "developer", "text": "Answer in
/// French."}` gave a blank system with no mark and every translation lost
/// the words. A blank, null or missing `text` carries nothing and is not
/// marked, and the parse is unchanged.
#[test]
fn an_input_message_item_with_its_own_text_is_passthrough_only() {
    let user = json!({"role": "user", "content": "hi"});
    for item in [
        json!({"role": "developer", "text": "Answer in French."}),
        json!({"role": "system", "text": "Answer in French."}),
        json!({"type": "message", "role": "user", "text": "hi"}),
        json!({"text": "hi"}),
        json!({"type": null, "role": "user", "text": "hi"}),
        json!({"type": "message", "role": "assistant", "content": "c", "text": "more"}),
        json!({"type": "message", "role": "critic", "content": "c", "text": "more"}),
        json!({"type": "message", "role": "developer", "content": [
            {"type": "input_text", "text": "c"}], "text": {"x": 1}}),
    ] {
        let body = json!({"model": "m", "input": [item, user]});
        assert_wire_items(&scan_media(R, &body), &body);
    }
    for (item, system, user_text) in [
        (
            json!({"type": "message", "role": "developer", "content": "c", "text": "  "}),
            Some("c"),
            vec!["hi"],
        ),
        (
            json!({"role": "developer", "content": "c", "text": null}),
            Some("c"),
            vec!["hi"],
        ),
        (
            json!({"type": "message", "role": "user", "content": "u", "text": ""}),
            None,
            vec!["u", "hi"],
        ),
    ] {
        let body = json!({"model": "m", "input": [item, user]});
        assert!(!scan_media(R, &body).wire_items, "{body}");
        let req = parse_request(R, &body).unwrap();
        assert_eq!(req.system.as_deref(), system, "{body}");
        assert_eq!(texts(&req, Role::User), user_text, "{body}");
    }
}

/// F6 (W2-R4): a message-level `container_upload` with a string `file_id`
/// notes an Anthropic file id, so only a target that keeps the client's
/// file ids takes it; it still marks `wire_items`. Before, the scan
/// counted file ids for `image` / `document` `file` sources only.
#[test]
fn a_container_upload_file_id_is_pinned_like_any_file_id() {
    use pill_router_proxy::canonical::FileProvider;
    let body = anthropic_with(
        "user",
        json!([{"type": "text", "text": "run it"},
            {"type": "container_upload", "file_id": "file_011CNha8iCJcU1wXNR6q4V8w"}]),
    );
    let got = scan_media(A, &body);
    assert_wire_items(&got, &body);
    assert!(got.file_ids.contains(FileProvider::Anthropic), "{body}");
    assert!(got.file_ids.only(FileProvider::Anthropic), "{body}");
    // No string `file_id`: nothing to pin (still passthrough only).
    for block in [
        json!({"type": "container_upload"}),
        json!({"type": "container_upload", "file_id": 7}),
    ] {
        let body = anthropic_with("user", json!([block]));
        let got = scan_media(A, &body);
        assert_wire_items(&got, &body);
        assert!(got.file_ids.is_empty(), "{body}");
    }
}

/// F7: a chat message whose `role` is a string other than `system`,
/// `developer`, `user`, `assistant` or `tool` (legacy `function`, an
/// unknown or future role) marks `wire_items` (default-deny). The parse
/// is unchanged (it still reads the message as `user`), and a missing or
/// non-string `role` is not marked. Before, such a message was read as
/// user with no mark.
#[test]
fn a_chat_message_with_an_unknown_role_is_passthrough_only() {
    for role in ["function", "critic"] {
        let body = json!({"model": "m", "messages": [
            {"role": "user", "content": "q"},
            {"role": role, "name": "lookup", "content": "42"}]});
        assert_wire_items(&scan_media(C, &body), &body);
        let req = parse_request(C, &body).unwrap();
        assert_eq!(texts(&req, Role::User), ["q", "42"], "{body}");
    }
    for m in [
        json!({"content": "42"}),
        json!({"role": null, "content": "42"}),
        json!({"role": 7, "content": "42"}),
        json!({"role": "user", "content": "42"}),
        json!({"role": "developer", "content": "42"}),
        json!({"role": "system", "content": "42"}),
    ] {
        let body = json!({"model": "m", "messages": [{"role": "user", "content": "q"}, m]});
        assert!(!scan_media(C, &body).wire_items, "{body}");
    }
    let body = json!({"model": "m", "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function",
            "function": {"name": "f", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "c1", "content": "ok"}]});
    assert!(!scan_media(C, &body).wire_items, "{body}");
}
