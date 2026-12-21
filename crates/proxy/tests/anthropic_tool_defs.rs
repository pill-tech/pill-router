//! Anthropic tool definitions with no canonical form (A1-A7): the scan
//! marks `MediaShape::wire_tools` for every `tools` entry but a custom
//! tool, and for a declared `mcp_servers`; a same-origin Anthropic rebuild
//! sends the client's `tools` (but for each tool's own `defer_loading`) and
//! `tool_choice` as sent. Dialect-level
//! tests on the public API, so they run unchanged against the code before
//! the change (where each fails).

use pill_router_core::ApiDialect;
use pill_router_proxy::dialect::{MediaShape, build_request, parse_request, scan_media};
use serde_json::{Value, json};

const C: ApiDialect = ApiDialect::OpenaiChat;
const A: ApiDialect = ApiDialect::AnthropicMessages;

/// T1 (scan): Anthropic tool definitions with no canonical form (a
/// default-deny allow-list: only an object whose `type` is missing,
/// null or `custom` and which has a string `name` has one) mark
/// `MediaShape::wire_tools`: the server tools, the Anthropic-schema
/// client tools, any future type, a non-string `type`, a non-object
/// entry, an entry with no string `name`, and a `tools` that is neither
/// an array nor null. Neither passthrough only nor state, but media.
/// Before, the parse read each named one as a plain client tool, so a
/// translation re-declared it as a function the target cannot run.
#[test]
fn anthropic_uncanonical_tools_are_marked() {
    let marked = |got: &MediaShape, at: &Value| {
        assert!(got.wire_tools, "{at}");
        assert!(!got.passthrough_only() && !got.state, "{at}");
        assert!(!got.responses_only() && !got.is_empty(), "{at}");
        assert!(!got.wire_items && got.kinds.media().is_empty(), "{at}");
    };
    let msgs = json!([{"role": "user", "content": "q"}]);
    let custom = json!({"name": "Bash", "description": "Run a command.",
        "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}}});
    for tool in [
        json!({"type": "web_search_20250305", "name": "web_search", "max_uses": 8}),
        json!({"type": "web_fetch_20250910", "name": "web_fetch"}),
        json!({"type": "code_execution_20250825", "name": "code_execution"}),
        json!({"type": "bash_20250124", "name": "bash"}),
        json!({"type": "text_editor_20250728", "name": "str_replace_based_edit_tool"}),
        json!({"type": "computer_20250124", "name": "computer",
               "display_width_px": 1024, "display_height_px": 768}),
        json!({"type": "memory_20250818", "name": "memory"}),
        json!({"type": "tool_search_tool_regex_20251119", "name": "tool_search_tool_regex"}),
        json!({"type": "mcp_toolset", "mcp_server_name": "s"}),
        // The advisor Claude Code declares when a session enables it: a
        // server tool, so such a session is Anthropic wire only.
        json!({"type": "advisor_20260301", "name": "advisor", "model": "m"}),
        // Any future type, a numeric `type`, a non-object entry, an
        // entry with no string `name`.
        json!({"type": "foo_20270101", "name": "foo"}),
        json!({"type": 7, "name": "f"}),
        json!("Bash"),
        json!(7),
        json!({"input_schema": {"type": "object"}}),
        json!({"type": "custom", "name": 7}),
    ] {
        let body = json!({"model": "m", "max_tokens": 8, "messages": msgs,
            "tools": [custom, tool]});
        marked(&scan_media(A, &body), &body);
        // A chat body with the same keys is marked too: none of them is
        // a chat function tool (no `function` with a string `name`).
        let chat = json!({"model": "m", "messages": [], "tools": [tool]});
        assert!(scan_media(C, &chat).wire_tools, "{chat}");
    }
    // A `tools` that is neither an array nor null.
    for tools in [custom.clone(), json!("Bash"), json!(7)] {
        let body = json!({"model": "m", "max_tokens": 8, "messages": msgs, "tools": tools});
        marked(&scan_media(A, &body), &body);
    }
    // Custom tools only (no `type`, `custom`, a null one; per-tool keys
    // such as `cache_control` and `defer_loading` too), `[]`, null and
    // a missing `tools`: no mark.
    let typed_custom = json!({"type": "custom", "name": "Read",
        "input_schema": {"type": "object"}, "cache_control": {"type": "ephemeral"}});
    let null_typed = json!({"type": null, "name": "Grep", "defer_loading": true,
        "input_schema": {"type": "object"}});
    for tools in [
        Some(json!([custom, typed_custom, null_typed])),
        Some(json!([])),
        Some(json!(null)),
        None,
    ] {
        let mut body = json!({"model": "m", "max_tokens": 8, "messages": msgs,
            "tool_choice": {"type": "any"}});
        if let Some(t) = tools {
            body["tools"] = t;
        }
        let got = scan_media(A, &body);
        assert!(!got.wire_tools && got.is_empty(), "{body}");
    }
}

/// T2 (scan): a declared `mcp_servers` (the MCP connector: a non-empty
/// array, or any other non-null value that is not an array) marks
/// `MediaShape::wire_tools` for an Anthropic client; `[]`, null and a
/// missing key do not.
#[test]
fn anthropic_mcp_servers_are_marked() {
    let base = json!({"model": "m", "max_tokens": 8,
        "messages": [{"role": "user", "content": "q"}]});
    for servers in [
        json!([{"type": "url", "url": "https://example.com/mcp", "name": "ex"}]),
        json!({"type": "url", "url": "https://example.com/mcp", "name": "ex"}),
        json!("ex"),
    ] {
        let mut body = base.clone();
        body["mcp_servers"] = servers;
        let got = scan_media(A, &body);
        assert!(got.wire_tools && !got.is_empty(), "{body}");
        assert!(!got.passthrough_only() && !got.wire_items, "{body}");
    }
    for servers in [Some(json!([])), Some(json!(null)), None] {
        let mut body = base.clone();
        if let Some(s) = servers {
            body["mcp_servers"] = s;
        }
        let got = scan_media(A, &body);
        assert!(!got.wire_tools && got.is_empty(), "{body}");
    }
}

/// T5 (rebuild): a same-origin Anthropic build sends the client's
/// `tools` (built-in tools and every per-tool key but `defer_loading`,
/// which it removes: the rebuild drops the `tool_reference` blocks that
/// would load a deferred tool) and `tool_choice` exactly as sent,
/// `mcp_servers` too, and no `tools` or `tool_choice` key when the client
/// sent none. A build for another wire keeps the builder's function tools.
/// Before, the rebuild re-declared each named tool as a bare
/// `{name, description, input_schema}`, dropping its `type`,
/// `cache_control` and `strict`.
#[test]
fn same_origin_anthropic_build_keeps_tools_as_sent() {
    let tools = json!([
        {"name": "Bash", "description": "Run a command.",
         "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}},
         "cache_control": {"type": "ephemeral"}, "strict": true},
        {"type": "custom", "name": "Read", "input_schema": {"type": "object"},
         "defer_loading": true, "input_examples": [{"path": "a"}]},
        {"type": "web_search_20250305", "name": "web_search", "max_uses": 8,
         "allowed_domains": ["example.com"]}
    ]);
    // What goes up: the same, but for `defer_loading`.
    let mut expected = tools.clone();
    expected[1].as_object_mut().unwrap().remove("defer_loading");
    let choice = json!({"type": "any", "disable_parallel_tool_use": true});
    let servers = json!([{"type": "url", "url": "https://example.com/mcp", "name": "ex"}]);
    let body = json!({"model": "m", "max_tokens": 8,
        "messages": [{"role": "user", "content": "q"}],
        "tools": tools, "tool_choice": choice, "mcp_servers": servers});
    let req = parse_request(A, &body).unwrap();
    let out = build_request(A, &req, "up").unwrap();
    assert_eq!(out["tools"], expected, "{out}");
    assert!(out["tools"][1].get("defer_loading").is_none(), "{out}");
    assert_eq!(out["tool_choice"], choice, "{out}");
    assert_eq!(out["mcp_servers"], servers, "{out}");
    assert_eq!(
        serde_json::to_string(&out["tools"]).unwrap(),
        serde_json::to_string(&expected).unwrap(),
        "byte for byte, but for defer_loading"
    );
    // None sent: no key.
    let bare = json!({"model": "m", "max_tokens": 8,
        "messages": [{"role": "user", "content": "q"}]});
    let out = build_request(A, &parse_request(A, &bare).unwrap(), "up").unwrap();
    let o = out.as_object().unwrap();
    assert!(
        !o.contains_key("tools") && !o.contains_key("tool_choice"),
        "{out}"
    );
    // Another wire: the builder's function tools, nothing of `extra`.
    let out = build_request(ApiDialect::OpenaiChat, &req, "up").unwrap();
    let names: Vec<_> = out["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["type"].clone())
        .collect();
    assert!(names.iter().all(|t| t == "function"), "{out}");
    assert!(out.get("mcp_servers").is_none(), "{out}");
}
