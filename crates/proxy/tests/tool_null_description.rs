//! A translated tool with no description carries no `description` key on
//! any wire (Anthropic, chat, Responses, Gemini), never a JSON `null`:
//! Anthropic refuses one with a `400` (`tools.0.custom.description: Input
//! should be a valid string`), and MCP and many agent tools leave the
//! description out. One with a description is built byte for byte as
//! before. A same-origin rebuild (Anthropic, chat, Responses) sends the
//! client's `tools` as sent. Tests on the public API, so they run unchanged
//! against the code before the change (where each translation one fails).

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use common::*;
use pill_router_core::ApiDialect;
use pill_router_proxy::canonical::{CanonTool, CanonicalRequest};
use pill_router_proxy::dialect::{build_request, parse_request};
use serde_json::{Value, json};

const C: ApiDialect = ApiDialect::OpenaiChat;
const R: ApiDialect = ApiDialect::OpenaiResponses;
const A: ApiDialect = ApiDialect::AnthropicMessages;
const G: ApiDialect = ApiDialect::GeminiNative;

const MODEL: &str = "claude-tools-5";

/// A canonical request with the one tool `f` (schema `{"type": "object"}`)
/// and the description `description`.
fn canon(description: Option<&str>) -> CanonicalRequest {
    CanonicalRequest {
        model: "m".into(),
        max_tokens: Some(64),
        tools: vec![CanonTool {
            name: "f".into(),
            description: description.map(str::to_string),
            input_schema: json!({"type": "object"}),
        }],
        ..Default::default()
    }
}

/// The built tool declaration on `wire`: the entry itself (Anthropic,
/// Responses), its `function` (chat) or its function declaration (Gemini).
fn decl(wire: ApiDialect, out: &Value) -> Value {
    match wire {
        C => out["tools"][0]["function"].clone(),
        G => out["tools"][0]["functionDeclarations"][0].clone(),
        _ => out["tools"][0].clone(),
    }
}

/// Unit, per target wire: a canonical tool with no description is built
/// with no `description` key (before: `"description": null`).
#[test]
fn a_tool_with_no_description_is_built_with_no_description_key() {
    for wire in [A, C, R, G] {
        let out = build_request(wire, &canon(None), "up").unwrap();
        let d = decl(wire, &out);
        assert_eq!(d["name"], "f", "{wire:?}: {out}");
        assert!(
            d.as_object()
                .is_some_and(|o| !o.contains_key("description")),
            "{wire:?}: {out}"
        );
    }
}

/// Unit, per target wire: with a description, the whole `tools` value is
/// byte for byte what it was before the change (same keys, same order).
#[test]
fn a_tool_with_a_description_is_built_byte_equal() {
    let want = [
        (
            A,
            r#"[{"name":"f","description":"d","input_schema":{"type":"object"}}]"#,
        ),
        (
            C,
            r#"[{"type":"function","function":{"name":"f","description":"d","parameters":{"type":"object"}}}]"#,
        ),
        (
            R,
            r#"[{"type":"function","name":"f","description":"d","parameters":{"type":"object"}}]"#,
        ),
        (
            G,
            r#"[{"functionDeclarations":[{"name":"f","description":"d","parameters":{"type":"object"}}]}]"#,
        ),
    ];
    for (wire, want) in want {
        let out = build_request(wire, &canon(Some("d")), "up").unwrap();
        assert_eq!(
            serde_json::to_string(&out["tools"]).unwrap(),
            want,
            "{wire:?}"
        );
    }
}

/// A client body on `wire` with the description-less tool `f` and
/// `tool_choice` auto.
fn client_body(wire: ApiDialect) -> Value {
    match wire {
        A => json!({"model": MODEL, "max_tokens": 64,
            "messages": [{"role": "user", "content": "q"}],
            "tools": [{"name": "f", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "auto"}}),
        R => json!({"model": MODEL, "input": "q",
            "tools": [{"type": "function", "name": "f", "parameters": {"type": "object"}}],
            "tool_choice": "auto"}),
        _ => json!({"model": MODEL, "messages": [{"role": "user", "content": "q"}],
            "tools": [{"type": "function", "function": {"name": "f",
                "parameters": {"type": "object"}}}],
            "tool_choice": "auto"}),
    }
}

/// Every client wire to every other: the translated tool has no
/// `description` key.
#[test]
fn translations_carry_no_null_description() {
    for from in [A, C, R] {
        for to in [A, C, R, G] {
            if from == to {
                continue;
            }
            let req = parse_request(from, &client_body(from)).unwrap();
            let out = build_request(to, &req, "up").unwrap();
            let d = decl(to, &out);
            assert_eq!(d["name"], "f", "{from:?} -> {to:?}: {out}");
            assert!(
                d.as_object()
                    .is_some_and(|o| !o.contains_key("description")),
                "{from:?} -> {to:?}: {out}"
            );
        }
    }
}

/// Same origin: an Anthropic, chat or Responses rebuild sends the client's
/// `tools` exactly as sent, with no description added (and a client's own
/// `"description": null` is its own, sent as is).
#[test]
fn same_origin_rebuilds_send_the_clients_tools_as_sent() {
    for wire in [A, C, R] {
        for null in [false, true] {
            let mut sent = client_body(wire);
            if null {
                let t = &mut sent["tools"][0];
                let t = if wire == C { &mut t["function"] } else { t };
                t["description"] = Value::Null;
            }
            let req = parse_request(wire, &sent).unwrap();
            let out = build_request(wire, &req, "up").unwrap();
            assert_eq!(
                serde_json::to_string(&out["tools"]).unwrap(),
                serde_json::to_string(&sent["tools"]).unwrap(),
                "{wire:?} null {null}"
            );
        }
    }
}

/// A mock Anthropic Messages upstream: a `400` as Anthropic answers it for
/// any tool whose `description` is present and not a string, else a `200`.
async fn anthropic_mock() -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().fallback(post({
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                let body: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
                let bad = body["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .position(|t| t.get("description").is_some_and(|d| !d.is_string()));
                match bad {
                    Some(i) => json_resp(
                        400,
                        json!({"type": "error", "error": {"type": "invalid_request_error",
                            "message": format!(
                                "tools.{i}.custom.description: Input should be a valid string")}}),
                    ),
                    None => json_resp(
                        200,
                        json!({"id": "msg_ok", "type": "message", "role": "assistant",
                            "model": MODEL, "content": [{"type": "text", "text": "ok"}],
                            "stop_reason": "end_turn",
                            "usage": {"input_tokens": 3, "output_tokens": 2}}),
                    ),
                }
            }
        }
    }));
    (spawn(app).await, rec)
}

/// One Anthropic Messages API provider for [`MODEL`].
fn anthropic_env(url: &str) -> Harness {
    let h = Harness::new(&format!(
        r#"
[[api_providers]]
id = "anth"
dialect = "anthropic_messages"
base_url = "{url}"

[[models]]
model = "{MODEL}"
[[models.tiers]]
strategy = "strict_priority"
target = {{ kind = "api_provider_pool", providers = ["anth"] }}
"#
    ));
    h.add_key("anth", "sk-test-anth-000000001");
    h
}

/// Engine: a chat client's and a Responses client's description-less
/// function tool, routed to an Anthropic provider, reach it with no
/// `description` key, and the upstream answers `200` (before: the null
/// description was a `400`).
#[tokio::test]
async fn a_description_less_tool_reaches_an_anthropic_provider_and_serves() {
    for (path, wire) in [("/v1/chat/completions", C), ("/v1/responses", R)] {
        let (url, rec) = anthropic_mock().await;
        let h = anthropic_env(&url);
        let (st, _, b) = h.post(path, client_body(wire)).await;
        assert_eq!(
            st,
            StatusCode::OK,
            "{path}: {}",
            String::from_utf8_lossy(&b)
        );
        assert_eq!(rec.count(), 1, "{path}");
        let up = rec.last_body();
        assert_eq!(
            serde_json::to_string(&up["tools"]).unwrap(),
            r#"[{"name":"f","input_schema":{"type":"object"}}]"#,
            "{path}: {up}"
        );
    }
}
