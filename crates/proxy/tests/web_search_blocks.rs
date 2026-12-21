//! Server-side web search in Anthropic message content (W1-W4): a
//! `server_tool_use` named `web_search` and a `web_search_tool_result`
//! (an error result included) are translated, each as one text part in
//! place: `\n`, the block's own compact JSON with every key that starts
//! with `encrypted_` and every `cache_control` key removed at any depth,
//! then `\n`. Every other server-tool block stays passthrough only (M2),
//! and so do web search blocks in a trailing assistant message (a paused
//! server-tool loop). Dialect-level tests on the public API, so they
//! run unchanged against the code before the change (where each fails).

use pill_router_core::ApiDialect;
use pill_router_proxy::canonical::{ContentPart, Role};
use pill_router_proxy::dialect::{build_request, parse_request, scan_media};
use serde_json::{Value, json};

const A: ApiDialect = ApiDialect::AnthropicMessages;
const C: ApiDialect = ApiDialect::OpenaiChat;
const R: ApiDialect = ApiDialect::OpenaiResponses;
const G: ApiDialect = ApiDialect::GeminiNative;

const ENCRYPTED: [&str; 6] = [
    "EqgfCioIARgBIiQ3",
    "EqgfSecond",
    "Eo8BCioIAhgB",
    "EncNestedContent",
    "EncNestedIndex",
    "EncNestedFoo",
];

fn server_tool_use() -> Value {
    json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search",
           "input": {"query": "rust release"}, "cache_control": {"type": "ephemeral"}})
}

fn search_result() -> Value {
    json!({"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": [
        {"type": "web_search_result", "url": "https://example.com/r1", "title": "Rust 1.99",
         "encrypted_content": "EqgfCioIARgBIiQ3", "page_age": "2 days ago"},
        {"type": "web_search_result", "url": "https://example.org/r2", "title": "Rust blog",
         "encrypted_content": "EqgfSecond", "page_age": null}]})
}

fn search_error() -> Value {
    json!({"type": "web_search_tool_result", "tool_use_id": "srvtoolu_2",
           "content": {"type": "web_search_tool_result_error", "error_code": "max_uses_exceeded"}})
}

/// A web search result block with an encrypted key and a cache
/// breakpoint at every level: `cache_control` on the block and on a
/// result, and nested `encrypted_index` and `encrypted_foo` (the prefix
/// rule) beside a key that is kept.
fn nested_secrets() -> Value {
    json!({"type": "web_search_tool_result", "tool_use_id": "srvtoolu_3",
           "cache_control": {"type": "ephemeral"}, "content": [
        {"type": "web_search_result", "url": "https://example.net/r3", "title": "Nested",
         "encrypted_content": "EncNestedContent", "page_age": "1 day ago",
         "cache_control": {"type": "ephemeral"},
         "meta": {"encrypted_index": "EncNestedIndex", "kept": "yes",
                  "deeper": [{"encrypted_foo": "EncNestedFoo", "also": "kept"}]}}]})
}

/// A Claude Code-style body with search history: an assistant turn
/// `[thinking, server_tool_use, web_search_tool_result, text, tool_use]`,
/// then a later user turn (`error` adds a second search whose result is
/// an error, and a result block with nested secrets, [`nested_secrets`]).
fn history(error: bool) -> Value {
    let mut assistant = vec![
        json!({"type": "thinking", "thinking": "look it up", "signature": "sig"}),
        server_tool_use(),
        search_result(),
    ];
    if error {
        assistant.push(json!({"type": "server_tool_use", "id": "srvtoolu_2",
                              "name": "web_search", "input": {"query": "rust 2.0"}}));
        assistant.push(search_error());
        assistant.push(nested_secrets());
    }
    assistant.push(
        json!({"type": "text", "text": "Rust shipped.", "citations": [
        {"type": "web_search_result_location", "url": "https://example.com/r1",
         "title": "Rust 1.99", "encrypted_index": "Eo8BCioIAhgB", "cited_text": "1.99"}]}),
    );
    assistant.push(json!({"type": "tool_use", "id": "toolu_1", "name": "Read",
                          "input": {"path": "x"}}));
    json!({"model": "m", "max_tokens": 64, "messages": [
        {"role": "user", "content": "what is new in rust?"},
        {"role": "assistant", "content": assistant},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"},
            {"type": "text", "text": "thanks, more?"}]}]})
}

/// `v` with every key that starts with `encrypted_` and every
/// `cache_control` key removed at any depth (the test's own copy).
fn stripped(v: &Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(
            o.iter()
                .filter(|(k, _)| !(k.starts_with("encrypted_") || *k == "cache_control"))
                .map(|(k, v)| (k.clone(), stripped(v)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(stripped).collect()),
        v => v.clone(),
    }
}

fn rendered(block: &Value) -> String {
    format!("\n{}\n", serde_json::to_string(&stripped(block)).unwrap())
}

fn assert_marked(body: &Value, marked: bool) {
    let got = scan_media(A, body);
    assert_eq!(got.wire_items, marked, "{body}");
    assert_eq!(got.passthrough_only(), marked, "{body}");
    assert!(!got.reasoning_ids && !got.state, "{body}");
}

/// `block` in an assistant turn, then a user turn (not a paused loop).
fn in_assistant(block: Value) -> Value {
    json!({"model": "m", "max_tokens": 10, "messages": [
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": [{"type": "text", "text": "a"}, block]},
        {"role": "user", "content": "more"}]})
}

/// X1 (W1, W4): server-side web search blocks in message content are not
/// marked (in an assistant turn a user turn follows, or a user message);
/// every other server-tool
/// block, and a `server_tool_use` with another or a non-string `name`,
/// still marks `wire_items`, as does web search inside a `tool_result` or
/// the `system` (flattened content: the rule is for message content).
#[test]
fn web_search_blocks_are_unmarked_and_other_server_tools_stay_marked() {
    for block in [server_tool_use(), search_result(), search_error()] {
        assert_marked(&in_assistant(block.clone()), false);
        let user = json!({"model": "m", "max_tokens": 10, "messages": [
            {"role": "user", "content": [block]}]});
        assert_marked(&user, false);
    }
    assert_marked(&history(true), false);
    for block in [
        json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_fetch",
               "input": {"url": "https://example.com"}}),
        json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": "code_execution",
               "input": {"code": "1"}}),
        json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": 7, "input": {}}),
        json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": ["web_search"]}),
        json!({"type": "server_tool_use", "id": "srvtoolu_1", "input": {}}),
        json!({"type": "web_fetch_tool_result", "tool_use_id": "srvtoolu_1",
               "content": {"type": "web_fetch_result", "url": "https://example.com"}}),
        json!({"type": "mcp_tool_use", "id": "mcptoolu_1", "name": "f", "server_name": "s"}),
        json!({"type": "mcp_tool_result", "tool_use_id": "mcptoolu_1", "content": []}),
        json!({"type": "code_execution_tool_result", "tool_use_id": "t", "content": {}}),
        json!({"type": "tool_search_tool_result", "tool_use_id": "t", "content": {}}),
        json!({"type": "compaction", "content": "summary"}),
    ] {
        assert_marked(&in_assistant(block), true);
    }
    let in_tool_result = json!({"model": "m", "max_tokens": 10, "messages": [
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t", "content": [search_result()]}]}]});
    assert_marked(&in_tool_result, true);
    let in_system = json!({"model": "m", "max_tokens": 10, "system": [server_tool_use()],
                           "messages": [{"role": "user", "content": "q"}]});
    assert_marked(&in_system, true);
}

/// The text of part `i` of the parsed assistant turn (production output).
fn part_text(parts: &[ContentPart], i: usize) -> &str {
    match &parts[i] {
        ContentPart::Text { text } => text.as_str(),
        p => panic!("part {i}: {p:?}"),
    }
}

/// X2 (W2): each web search block is one text part in place: `\n`, the
/// client's block without any `encrypted_*` or `cache_control` key at any
/// depth as compact JSON, `\n`; nothing else. Before, the parse dropped
/// both blocks; with a named key or the `encrypted_` prefix rule off the
/// strip set, the nested-secrets block fails here.
#[test]
fn web_search_blocks_are_their_own_json_as_text_in_place() {
    let body = history(true);
    let req = parse_request(A, &body).unwrap();
    let assistant = req
        .messages
        .iter()
        .find(|m| m.role == Role::Assistant)
        .unwrap();
    let parts = &assistant.content;
    let sent = body["messages"][1]["content"].as_array().unwrap();
    assert_eq!(parts.len(), sent.len(), "{parts:?}");
    assert!(matches!(&parts[0], ContentPart::Thinking { text, .. } if text == "look it up"));
    // Parts 1..=5: server_tool_use, result, server_tool_use, error
    // result, nested-secrets result.
    for (i, block) in sent.iter().enumerate().take(6).skip(1) {
        let text = part_text(parts, i);
        assert!(text.starts_with('\n') && text.ends_with('\n'), "{text:?}");
        assert_eq!(text.matches('\n').count(), 2, "{text:?}");
        let back: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(back, stripped(block), "part {i}");
        assert_eq!(text, rendered(block), "part {i}: exact layout");
        for key in ["encrypted_", "cache_control"] {
            assert!(!text.contains(key), "{text}");
        }
        for secret in ENCRYPTED {
            assert!(!text.contains(secret), "{text}");
        }
    }
    // Key order is the client's, and nothing but the block is added.
    assert_eq!(
        part_text(parts, 1),
        "\n{\"type\":\"server_tool_use\",\"id\":\"srvtoolu_1\",\"name\":\"web_search\",\
         \"input\":{\"query\":\"rust release\"}}\n"
    );
    let results: Value = serde_json::from_str(part_text(parts, 2).trim()).unwrap();
    for r in results["content"].as_array().unwrap() {
        let keys: Vec<&str> = r.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["type", "url", "title", "page_age"]);
    }
    let error: Value = serde_json::from_str(part_text(parts, 4).trim()).unwrap();
    assert_eq!(
        error["content"],
        json!({"type": "web_search_tool_result_error", "error_code": "max_uses_exceeded"})
    );
    // Every level of the nested-secrets block, as production renders it.
    assert_eq!(
        part_text(parts, 5),
        "\n{\"type\":\"web_search_tool_result\",\"tool_use_id\":\"srvtoolu_3\",\
         \"content\":[{\"type\":\"web_search_result\",\"url\":\"https://example.net/r3\",\
         \"title\":\"Nested\",\"page_age\":\"1 day ago\",\"meta\":{\"kept\":\"yes\",\
         \"deeper\":[{\"also\":\"kept\"}]}}]}\n"
    );
    assert!(matches!(&parts[6], ContentPart::Text { text } if text == "Rust shipped."));
    assert!(matches!(&parts[7], ContentPart::ToolUse { id, .. } if id == "toolu_1"));
}

/// X7/X8 (scan): web search blocks in the request's last message, when it
/// is an `assistant` one (a paused server-tool loop, resent after
/// `pause_turn`), mark `wire_items`: passthrough only. The same blocks in
/// an earlier assistant turn a user turn follows (X9), in a trailing user
/// message, or a trailing assistant message with no web search block, do
/// not. Before, the paused loop was translated.
#[test]
fn a_paused_server_search_turn_is_passthrough_only() {
    let paused = |content: Value| {
        json!({"model": "m", "max_tokens": 10, "messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": content}]})
    };
    for content in [
        json!([server_tool_use(), search_result()]),
        json!([server_tool_use()]),
        json!([{"type": "text", "text": "Searching."}, search_error()]),
    ] {
        assert_marked(&paused(content), true);
    }
    // X9: a user turn after it.
    let mut resumed = paused(json!([server_tool_use(), search_result()]));
    resumed["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "user", "content": "more"}));
    assert_marked(&resumed, false);
    assert_marked(&history(true), false);
    // A trailing assistant turn with no web search block, and web search
    // in a trailing user message, are no paused loop.
    let mut prefill = history(false);
    prefill["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "assistant", "content": [{"type": "text", "text": "Sure"}]}));
    assert_marked(&prefill, false);
    let user = json!({"model": "m", "max_tokens": 10, "messages": [
        {"role": "user", "content": [server_tool_use(), search_result()]}]});
    assert_marked(&user, false);
}

/// The text of `built`'s assistant turns on wire `d`, joined.
fn assistant_text(d: ApiDialect, built: &Value) -> String {
    let texts = |parts: &Value, key: &str| -> Vec<String> {
        match parts {
            Value::String(s) => vec![s.clone()],
            Value::Array(a) => a
                .iter()
                .filter_map(|p| p[key].as_str().map(str::to_string))
                .collect(),
            _ => vec![],
        }
    };
    let (list, role_key, role, parts, key) = match d {
        C => ("messages", "role", "assistant", "content", "text"),
        R => ("input", "role", "assistant", "content", "text"),
        G => ("contents", "role", "model", "parts", "text"),
        _ => unreachable!(),
    };
    built[list]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m[role_key] == role)
        .flat_map(|m| texts(&m[parts], key))
        .collect()
}

/// X3 (W3): a translation (chat, Responses, Gemini) carries the history:
/// the assistant text holds each rendered block (the query, every title
/// and URL, the error result's `error_code`), and the upstream body holds
/// no encrypted field. Before, all three lost the search silently.
#[test]
fn translations_carry_web_search_history_as_text() {
    for error in [false, true] {
        let body = history(error);
        let req = parse_request(A, &body).unwrap();
        for d in [C, R, G] {
            let built = build_request(d, &req, "m").unwrap();
            let text = assistant_text(d, &built);
            assert!(
                text.contains(&rendered(&server_tool_use())),
                "{d:?}: {text}"
            );
            assert!(text.contains(&rendered(&search_result())), "{d:?}: {text}");
            for want in [
                "rust release",
                "Rust 1.99",
                "Rust blog",
                "https://example.com/r1",
                "https://example.org/r2",
            ] {
                assert!(text.contains(want), "{d:?}: {want}");
            }
            if error {
                assert!(text.contains(&rendered(&search_error())), "{d:?}: {text}");
                assert!(text.contains("max_uses_exceeded"), "{d:?}");
                assert!(text.contains("rust 2.0"), "{d:?}");
            }
            // No encrypted value of the client's search blocks (or of a
            // citation) reaches the upstream body, and no rendered block
            // names an encrypted key. (A Responses build may still send its
            // own `reasoning` item's `encrypted_content`, the `thinking`
            // signature: not search data.)
            let wire = built.to_string();
            for secret in ENCRYPTED {
                assert!(!wire.contains(secret), "{d:?}: {wire}");
            }
            for key in ["encrypted_content", "encrypted_index", "cache_control"] {
                assert!(!text.contains(key), "{d:?}: {text}");
            }
            assert!(!wire.contains("encrypted_index"), "{d:?}: {wire}");
        }
    }
}

/// X6 (W3): the Anthropic rebuild (an API provider with
/// `inline_remote_images` builds from the parse) sends each web search
/// block as a `text` block in place, between the `thinking` and the
/// client's own text, and loses `encrypted_content`.
#[test]
fn the_anthropic_rebuild_sends_web_search_as_text_blocks_in_place() {
    let body = history(true);
    let req = parse_request(A, &body).unwrap();
    let built = build_request(A, &req, "m").unwrap();
    let blocks = built["messages"][1]["content"].as_array().unwrap();
    let sent = body["messages"][1]["content"].as_array().unwrap();
    let types: Vec<&str> = blocks.iter().map(|b| b["type"].as_str().unwrap()).collect();
    assert_eq!(
        types,
        [
            "thinking", "text", "text", "text", "text", "text", "text", "tool_use"
        ],
        "{built}"
    );
    for (got, block) in blocks[1..6].iter().zip(&sent[1..6]) {
        assert_eq!(got["text"], rendered(block), "{built}");
    }
    assert_eq!(blocks[6]["text"], "Rust shipped.");
    let wire = built.to_string();
    for secret in ENCRYPTED {
        assert!(!wire.contains(secret), "{wire}");
    }
}
