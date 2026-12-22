//! Default-deny follow-ups 3: chat message keys the parse never read,
//! which were dropped silently. A non-null `audio` or message-level
//! `function_call` is passthrough only (F1, F2); thinking is the first
//! non-empty string of `reasoning_content`, `reasoning` (F3), and either
//! key the parse cannot read is passthrough only (F4, F5); a `tool_calls`
//! entry that is not a function call, a non-array `tool_calls`, and any
//! `tool_calls` on a `system` / `developer` / `tool` message are
//! passthrough only (F6, F7). Dialect-level tests on the public API, so
//! they run unchanged against the code before the change: each `F` test
//! fails there, and the `guard` (`G`) tests pass on both.

use pill_router_core::ApiDialect;
use pill_router_proxy::canonical::{CanonMessage, ContentPart, Role};
use pill_router_proxy::dialect::{parse_request, scan_media};
use serde_json::{Value, json};

const C: ApiDialect = ApiDialect::OpenaiChat;

/// A chat body: a user question, then `m`.
fn after_user(m: Value) -> Value {
    json!({"model": "m", "messages": [{"role": "user", "content": "q"}, m]})
}

/// A chat body: a user question, then an assistant message with
/// `tool_calls`, then its `tool` result.
fn with_calls(tool_calls: Value) -> Value {
    json!({"model": "m", "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": null, "tool_calls": tool_calls},
        {"role": "tool", "tool_call_id": "c1", "content": "r"}
    ]})
}

fn assert_marked(body: &Value) {
    let got = scan_media(C, body);
    assert!(got.wire_items && got.passthrough_only(), "{body}");
}

fn assert_unmarked(body: &Value) {
    let got = scan_media(C, body);
    assert!(!got.wire_items && !got.passthrough_only(), "{body}");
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

/// The `(name, input)` of each tool call the parse reads.
fn calls(body: &Value) -> Vec<(String, Value)> {
    assistant_parts(body)
        .into_iter()
        .filter_map(|p| match p {
            ContentPart::ToolUse { name, input, .. } => Some((name, input)),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------- F1, F2

/// F1: a message's `audio` (a stored-audio reference) is passthrough only,
/// in an assistant or a user message. Before, it was dropped unmarked.
#[test]
fn f1_a_message_audio_is_passthrough_only() {
    for m in [
        json!({"role": "assistant", "content": "hi", "audio": {"id": "audio_1"}}),
        json!({"role": "assistant", "content": "hi", "audio": {}}),
        json!({"role": "user", "content": "hi", "audio": {"id": "audio_1"}}),
    ] {
        assert_marked(&after_user(m));
    }
}

/// F2: a legacy message-level `function_call` is passthrough only. Before,
/// it was dropped unmarked.
#[test]
fn f2_a_message_function_call_is_passthrough_only() {
    for fc in [json!({"name": "f", "arguments": "{}"}), json!("f")] {
        assert_marked(&after_user(
            json!({"role": "assistant", "content": null, "function_call": fc}),
        ));
    }
}

// ---------------------------------------------------------------- F3-F5

/// F3: a `reasoning_content` of `null` or `""` falls through to
/// `reasoning`, which is read as thinking, unmarked. Before, it was
/// dropped.
#[test]
fn f3_reasoning_is_read_past_an_empty_reasoning_content() {
    for rc in [Value::Null, json!("")] {
        let body = after_user(
            json!({"role": "assistant", "reasoning_content": rc, "reasoning": "r", "content": "a"}),
        );
        assert_eq!(assistant_parts(&body), [thinking("r"), text("a")], "{body}");
        assert_unmarked(&body);
    }
}

/// F4: a `reasoning_content` or `reasoning` that is not a string (and not
/// null) is passthrough only, whichever key wins. Before, it was dropped
/// unmarked.
#[test]
fn f4_non_string_reasoning_is_passthrough_only() {
    for rc in [json!({"text": "x"}), json!(["x"]), json!(5)] {
        assert_marked(&after_user(
            json!({"role": "assistant", "reasoning_content": rc, "content": "a"}),
        ));
    }
    assert_marked(&after_user(json!({"role": "assistant",
        "reasoning_content": "a", "reasoning": {"text": "x"}, "content": "b"})));
}

/// F5: reasoning with words on a `system` or `tool` message, which the
/// parse reads only the content of, is passthrough only.
#[test]
fn f5_reasoning_on_system_and_tool_messages_is_passthrough_only() {
    assert_marked(&json!({"model": "m", "messages": [
        {"role": "system", "content": "s", "reasoning_content": "x"},
        {"role": "user", "content": "q"}
    ]}));
    assert_marked(&json!({"model": "m", "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}
        ]},
        {"role": "tool", "tool_call_id": "c1", "content": "r", "reasoning": "x"}
    ]}));
}

// ---------------------------------------------------------------- F6, F7

/// F6: a `tool_calls` entry that is not a function call, and a
/// `tool_calls` that is not an array, are passthrough only, with
/// function-only `tools` or none. Before, a `custom` call parsed as an
/// empty-named call with `{}` input, unmarked.
#[test]
fn f6_uncanonical_tool_calls_are_passthrough_only() {
    let custom = json!([{"id": "c1", "type": "custom",
        "custom": {"name": "apply_patch", "input": "*** patch"}}]);
    let mut with_tools = with_calls(custom.clone());
    with_tools["tools"] = json!([{"type": "function", "function": {"name": "f"}}]);
    assert_marked(&with_tools);
    for tc in [
        custom,
        json!([5]),
        json!([{"id": "c1", "type": "function"}]),
        json!([{"id": "c1", "function": {"name": 7}}]),
        json!([{"id": "c1", "function": {"name": "f", "arguments": {"a": 1}}}]),
        json!({}),
    ] {
        assert_marked(&with_calls(tc));
    }
}

/// F7: a `tool` message's `tool_calls`, which the parse never reads, is
/// passthrough only.
#[test]
fn f7_tool_calls_on_a_tool_message_are_passthrough_only() {
    assert_marked(&json!({"model": "m", "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}
        ]},
        {"role": "tool", "tool_call_id": "c1", "content": "r",
            "tool_calls": [{"id": "c1", "function": {"name": "f"}}]}
    ]}));
}

// ---------------------------------------------------------------- guards

/// G1: an SDK echo of an assistant message, with `audio`, `function_call`,
/// `tool_calls` and `refusal` null, is unmarked and parses as before.
#[test]
fn guard_g1_sdk_echo_nulls_are_unmarked() {
    let body = after_user(json!({"role": "assistant", "content": "hi",
        "audio": null, "function_call": null, "tool_calls": null, "refusal": null}));
    assert_unmarked(&body);
    assert_eq!(
        parsed(&body),
        [
            CanonMessage {
                role: Role::User,
                content: vec![text("q")]
            },
            CanonMessage {
                role: Role::Assistant,
                content: vec![text("hi")]
            },
        ]
    );
}

/// G2: two reasoning strings read `reasoning_content` alone; a lone
/// `reasoning_content` reads as before; a lone null one adds nothing. All
/// unmarked.
#[test]
fn guard_g2_string_reasoning_reads_as_before() {
    let both = after_user(
        json!({"role": "assistant", "reasoning_content": "a", "reasoning": "b", "content": "c"}),
    );
    assert_eq!(assistant_parts(&both), [thinking("a"), text("c")]);
    assert_unmarked(&both);
    let alone = after_user(json!({"role": "assistant", "reasoning_content": "r", "content": "c"}));
    assert_eq!(assistant_parts(&alone), [thinking("r"), text("c")]);
    assert_unmarked(&alone);
    let null = after_user(json!({"role": "assistant", "reasoning_content": null, "content": "c"}));
    assert_eq!(assistant_parts(&null), [text("c")]);
    assert_unmarked(&null);
}

/// G3: function calls, typed or not, with string, empty, null or missing
/// `arguments`, are unmarked and parse as before; so are a null or empty
/// `tool_calls` on assistant and `tool` messages.
#[test]
fn guard_g3_function_tool_calls_are_unmarked() {
    let cases = [
        (
            json!({"id": "c1", "function": {"name": "f", "arguments": "{\"a\":1}"}}),
            json!({"a": 1}),
        ),
        (
            json!({"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{\"a\":1}"}}),
            json!({"a": 1}),
        ),
        (
            json!({"id": "c1", "type": null, "function": {"name": "f", "arguments": "{\"a\":1}"}}),
            json!({"a": 1}),
        ),
        (json!({"id": "c1", "function": {"name": "f"}}), json!({})),
        (
            json!({"id": "c1", "function": {"name": "f", "arguments": null}}),
            json!({}),
        ),
    ];
    for (tc, input) in cases {
        let body = with_calls(json!([tc]));
        assert_unmarked(&body);
        assert_eq!(calls(&body), [("f".to_string(), input)], "{body}");
    }
    // An empty `arguments` string: unmarked, and read by the same
    // `parse_args` as before.
    let empty = with_calls(json!([{"id": "c1", "function": {"name": "f", "arguments": ""}}]));
    assert_unmarked(&empty);
    assert_eq!(calls(&empty).len(), 1);
    assert_eq!(calls(&empty)[0].0, "f");
    for tc in [Value::Null, json!([])] {
        assert_unmarked(&json!({"model": "m", "messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": "a", "tool_calls": tc.clone()},
            {"role": "user", "content": "q2"}
        ]}));
        assert_unmarked(&json!({"model": "m", "messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "c1", "content": "r", "tool_calls": tc}
        ]}));
    }
}

/// G4: a `custom` entry in `tools` still marks `wire_tools`, and a legacy
/// `role: "function"` message is still passthrough only.
#[test]
fn guard_g4_existing_marks_hold() {
    let body = json!({"model": "m", "messages": [{"role": "user", "content": "q"}],
        "tools": [{"type": "custom", "custom": {"name": "apply_patch"}}]});
    assert!(scan_media(C, &body).wire_tools, "{body}");
    assert_marked(&json!({"model": "m", "messages": [
        {"role": "user", "content": "q"},
        {"role": "function", "name": "f", "content": "r"}
    ]}));
}
