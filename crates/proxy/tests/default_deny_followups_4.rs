//! Default-deny follow-ups 4: structured reasoning on chat messages, which
//! the parse never read and so dropped silently. A request reads the text of
//! `reasoning_text`, `reasoning_details` and `thinking_blocks` after the
//! plain `reasoning_content` / `reasoning` (F1, F2), never with a signature;
//! a signed or encrypted payload is pinned ([`MediaShape::reasoning_ids`],
//! not passthrough only: F3); a shape the parse cannot read is passthrough
//! only, as is any of these keys on a `system` / `developer` / `tool`
//! message (F4, F5); and a message-level `refusal` the parse does not read
//! is passthrough only (F6). Dialect-level tests on the public API, so they
//! run unchanged against the code before the change: each `F` test fails
//! there, and the `guard` (`G`) tests pass on both.

use pill_router_core::ApiDialect;
use pill_router_proxy::canonical::{CanonMessage, ContentPart, Role};
use pill_router_proxy::dialect::{MediaShape, parse_request, scan_media};
use serde_json::{Value, json};

const C: ApiDialect = ApiDialect::OpenaiChat;

const PNG: &str = "iVBORw0KGgo=";

/// A chat body: a user question, then `m`.
fn after_user(m: Value) -> Value {
    json!({"model": "m", "messages": [{"role": "user", "content": "q"}, m]})
}

/// A chat body: a user question, then an assistant message with `content`
/// "a" and `key: value`.
fn assistant_with(key: &str, value: Value) -> Value {
    let mut m = json!({"role": "assistant", "content": "a"});
    m[key] = value;
    after_user(m)
}

/// A chat body: a user question, a call, then a `role` message with
/// `key: value` (a `tool` message answers the call).
fn on_role(role: &str, key: &str, value: Value) -> Value {
    let mut m = json!({"role": role, "content": "x"});
    if role == "tool" {
        m["tool_call_id"] = json!("c1");
    }
    m[key] = value;
    json!({"model": "m", "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}
        ]},
        m
    ]})
}

fn assert_marked(body: &Value) {
    let got = scan_media(C, body);
    assert!(got.wire_items && got.passthrough_only(), "{body}");
}

fn assert_unmarked(body: &Value) -> MediaShape {
    let got = scan_media(C, body);
    assert!(!got.wire_items && !got.passthrough_only(), "{body}");
    got
}

/// Pinned: [`MediaShape::reasoning_ids`], never passthrough only.
fn assert_pinned(body: &Value) {
    let got = scan_media(C, body);
    assert!(
        got.reasoning_ids && !got.wire_items && !got.passthrough_only(),
        "{body}"
    );
}

fn parsed(body: &Value) -> Vec<CanonMessage> {
    parse_request(C, body).unwrap().messages
}

fn text(t: &str) -> ContentPart {
    ContentPart::Text { text: t.into() }
}

fn thinking(t: &str) -> ContentPart {
    ContentPart::Thinking {
        text: t.into(),
        signature: None,
    }
}

fn assistant_parts(body: &Value) -> Vec<ContentPart> {
    parsed(body)
        .into_iter()
        .filter(|m| m.role == Role::Assistant)
        .flat_map(|m| m.content)
        .collect()
}

// ---------------------------------------------------------------- F1, F2

/// F1: an OpenRouter-style `reasoning_details` is read as thinking: each
/// entry's `text`, else its `summary`, in order, with no signature. Before,
/// it was dropped.
#[test]
fn f1_reasoning_details_text_is_read() {
    let body = after_user(
        json!({"role": "assistant", "content": "a", "reasoning_details": [
            {"type": "reasoning.text", "text": "t1"},
            {"type": "reasoning.summary", "summary": "s2"}
        ]}),
    );
    assert_unmarked(&body);
    assert_eq!(assistant_parts(&body), [thinking("t1s2"), text("a")]);
}

/// F2: Copilot's `reasoning_text` and LiteLLM's `thinking_blocks` text are
/// read as thinking, never with the block's signature (which is pinned).
#[test]
fn f2_reasoning_text_and_thinking_blocks_are_read() {
    let body = assistant_with("reasoning_text", json!("rt"));
    assert_unmarked(&body);
    assert_eq!(assistant_parts(&body), [thinking("rt"), text("a")]);

    let body = assistant_with(
        "thinking_blocks",
        json!([{"type": "thinking", "thinking": "tb", "signature": "sig"}]),
    );
    assert_pinned(&body);
    assert_eq!(assistant_parts(&body), [thinking("tb"), text("a")]);
}

// -------------------------------------------------------------------- F3

/// F3: a signed or encrypted payload the parse has no form for is pinned
/// ([`MediaShape::reasoning_ids`]), not passthrough only.
#[test]
fn f3_signed_or_encrypted_reasoning_is_pinned() {
    for (key, value) in [
        (
            "reasoning_details",
            json!([{"type": "reasoning.encrypted", "data": "gAAAA"}]),
        ),
        (
            "reasoning_details",
            json!([{"type": "reasoning.text", "text": "t", "signature": "EqQ",
                "format": "anthropic-claude-v1"}]),
        ),
        (
            "reasoning_details",
            json!([{"type": "reasoning.encrypted", "data": "EtcMsig",
                "format": "google-gemini-v1", "id": "tool_c1", "index": 0}]),
        ),
        (
            "thinking_blocks",
            json!([{"type": "redacted_thinking", "data": "x"}]),
        ),
        ("reasoning_opaque", json!("op")),
    ] {
        assert_pinned(&assistant_with(key, value));
    }
    // The signed text entry's words are still read, unsigned.
    let body = assistant_with(
        "reasoning_details",
        json!([{"type": "reasoning.text", "text": "t", "signature": "EqQ",
            "format": "anthropic-claude-v1"}]),
    );
    assert_eq!(assistant_parts(&body), [thinking("t"), text("a")]);
    // `reasoning_opaque` alone (Copilot Gemini thought state): no text.
    let opaque = after_user(json!({"role": "assistant", "content": null,
    "reasoning_opaque": "op", "tool_calls": [
        {"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}
    ]}));
    assert_pinned(&opaque);
}

// -------------------------------------------------------------------- F4

/// F4: structured reasoning the parse cannot read is passthrough only (a
/// default-deny allow-list on shape and entry type).
#[test]
fn f4_unreadable_structured_reasoning_is_passthrough_only() {
    let cases = [
        ("reasoning_details", json!({})),
        ("reasoning_details", json!("x")),
        ("reasoning_details", json!([5])),
        (
            "reasoning_details",
            json!([{"type": "reasoning.foo", "text": "t"}]),
        ),
        ("reasoning_details", json!([{"text": "t"}])),
        (
            "reasoning_details",
            json!([{"type": "reasoning.text", "text": {"a": 1}}]),
        ),
        (
            "reasoning_details",
            json!([{"type": "reasoning.encrypted", "data": 5}]),
        ),
        // OpenRouter's server-tool record has no canonical form, unlike
        // Anthropic web search, which is translated as text (W1-W3): off
        // the allow-list on purpose, so widening it is a deliberate choice.
        (
            "reasoning_details",
            json!([{"type": "reasoning.server_tool_call",
                "tool_name": "openrouter:web_search", "arguments": "{}", "result": "r"}]),
        ),
        ("thinking_blocks", json!({})),
        ("thinking_blocks", json!([{"type": "tool_use"}])),
        (
            "thinking_blocks",
            json!([{"type": "thinking", "thinking": 5}]),
        ),
        ("reasoning_text", json!({})),
        ("reasoning_opaque", json!(5)),
    ];
    for (key, value) in cases {
        assert_marked(&assistant_with(key, value.clone()));
        // A user message (read as a turn) too.
        let mut user = json!({"role": "user", "content": "q2"});
        user[key] = value;
        assert_marked(&after_user(user));
    }
}

// -------------------------------------------------------------------- F5

/// F5: the parse reads none of these keys on a `system`, `developer` or
/// `tool` message, so any with content is passthrough only.
#[test]
fn f5_structured_reasoning_on_system_and_tool_messages_is_passthrough_only() {
    for (role, key, value) in [
        (
            "system",
            "reasoning_details",
            json!([{"type": "reasoning.text", "text": "x"}]),
        ),
        (
            "tool",
            "thinking_blocks",
            json!([{"type": "thinking", "thinking": "x"}]),
        ),
        ("developer", "reasoning_text", json!("x")),
        ("tool", "reasoning_opaque", json!("o")),
    ] {
        assert_marked(&on_role(role, key, value));
    }
}

// -------------------------------------------------------------------- F6

/// F6: a message-level `refusal` the parse does not read is passthrough
/// only: one with words on any role but `assistant`, and a non-string one
/// on an `assistant`.
#[test]
fn f6_unread_message_refusal_is_passthrough_only() {
    assert_marked(&after_user(
        json!({"role": "user", "content": "q2", "refusal": "no"}),
    ));
    assert_marked(&on_role("tool", "refusal", json!("no")));
    assert_marked(&assistant_with("refusal", json!({"text": "x"})));
    assert_marked(&assistant_with("refusal", json!(5)));
}

// ---------------------------------------------------------------- guards

/// G1: an AI SDK replay (plain `reasoning` mirrored in a signed
/// `reasoning_details` entry) reads the text once, unsigned, and is not
/// passthrough only.
#[test]
fn guard_g1_ai_sdk_replay_reads_the_text_once() {
    let body = after_user(
        json!({"role": "assistant", "content": "a", "reasoning": "t",
        "reasoning_details": [{"type": "reasoning.text", "text": "t", "signature": "sig",
            "format": "anthropic-claude-v1", "id": "r1", "index": 0}]}),
    );
    let got = scan_media(C, &body);
    assert!(!got.wire_items && !got.passthrough_only(), "{body}");
    assert_eq!(assistant_parts(&body), [thinking("t"), text("a")]);
}

/// G2: a lower source with text mirrors the higher one: the higher wins.
#[test]
fn guard_g2_mirrors_read_the_first_source() {
    let body = after_user(
        json!({"role": "assistant", "content": "x", "reasoning_content": "a",
        "reasoning_details": [{"type": "reasoning.text", "text": "b"}]}),
    );
    assert_unmarked(&body);
    assert_eq!(assistant_parts(&body), [thinking("a"), text("x")]);
    let body = after_user(
        json!({"role": "assistant", "content": "x", "reasoning_content": "a",
        "thinking_blocks": [{"type": "thinking", "thinking": "a"}]}),
    );
    assert_unmarked(&body);
    assert_eq!(assistant_parts(&body), [thinking("a"), text("x")]);
}

/// G3: nothing to carry: unmarked, unpinned, no thinking.
#[test]
fn guard_g3_empty_reasoning_is_unmarked() {
    for (key, value) in [
        ("reasoning_details", Value::Null),
        ("reasoning_details", json!([])),
        (
            "reasoning_details",
            json!([{"type": "reasoning.text", "text": "", "signature": ""}]),
        ),
        (
            "reasoning_details",
            json!([{"type": "reasoning.encrypted"}]),
        ),
        ("reasoning_opaque", json!("")),
        ("thinking_blocks", Value::Null),
        ("refusal", Value::Null),
    ] {
        let body = assistant_with(key, value);
        assert!(!assert_unmarked(&body).reasoning_ids, "{body}");
        assert_eq!(assistant_parts(&body), [text("a")], "{body}");
    }
    assert_unmarked(&on_role("tool", "reasoning_details", json!([])));
    for refusal in [Value::Null, json!(""), json!(" ")] {
        assert_unmarked(&after_user(
            json!({"role": "user", "content": "q2", "refusal": refusal}),
        ));
    }
}

/// G4: existing behaviour holds: an assistant's string `refusal` is its
/// text, unmarked, and an Anthropic `redacted_thinking` still pins.
#[test]
fn guard_g4_existing_behaviour_holds() {
    let body = after_user(json!({"role": "assistant", "content": null, "refusal": "no"}));
    assert_unmarked(&body);
    assert_eq!(assistant_parts(&body), [text("no")]);
    let anth = json!({"model": "m", "max_tokens": 8, "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": [
            {"type": "redacted_thinking", "data": "x"},
            {"type": "text", "text": "a"}
        ]},
        {"role": "user", "content": "q2"}
    ]});
    let got = scan_media(ApiDialect::AnthropicMessages, &anth);
    assert!(got.reasoning_ids && !got.passthrough_only(), "{anth}");
}

/// G5: an assistant message of only `reasoning_details` text between two
/// `tool` messages of one run is quiet: the first result's image is held
/// past it, after the second result.
#[test]
fn guard_g5_reasoning_details_only_assistant_holds_the_image() {
    let call = |id: &str| json!({"id": id, "type": "function", "function": {"name": "f", "arguments": "{}"}});
    let body = json!({"model": "m", "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": null, "tool_calls": [call("c1"), call("c2")]},
        {"role": "tool", "tool_call_id": "c1", "content": [
            {"type": "text", "text": "ok"},
            {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{PNG}")}}
        ]},
        {"role": "assistant", "content": null,
            "reasoning_details": [{"type": "reasoning.text", "text": "r"}]},
        {"role": "tool", "tool_call_id": "c2", "content": "ok"}
    ]});
    let req = parse_request(C, &body).unwrap();
    let shape: Vec<&str> = req.messages[2..]
        .iter()
        .flat_map(|m| {
            m.content.iter().map(|p| match p {
                ContentPart::ToolResult { .. } => "result",
                ContentPart::Image { .. } => "image",
                ContentPart::Thinking { .. } => "thinking",
                _ => "other",
            })
        })
        .collect();
    let image = shape.iter().position(|k| *k == "image").unwrap();
    let last_result = shape.iter().rposition(|k| *k == "result").unwrap();
    assert!(image > last_result, "{shape:?}");
}
