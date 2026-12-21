//! One tool call per turn across wires: chat and Responses
//! `parallel_tool_calls: false` and Anthropic
//! `tool_choice.disable_parallel_tool_use: true` map onto each other
//! through the canonical request. A build writes the setting only for one
//! call per turn and only when it has a tool; Anthropic's `none` choice
//! stays bare; Gemini has no such setting and drops it. A same-origin build
//! is byte for byte what it was. Dialect-level tests on the public API, so
//! they run unchanged against the code before the change (where every
//! cross-wire one fails: the setting was dropped).

use pill_router_core::ApiDialect;
use pill_router_proxy::dialect::{build_request, parse_request};
use serde_json::{Value, json};

const C: ApiDialect = ApiDialect::OpenaiChat;
const R: ApiDialect = ApiDialect::OpenaiResponses;
const A: ApiDialect = ApiDialect::AnthropicMessages;
const G: ApiDialect = ApiDialect::GeminiNative;

/// A tool choice, by kind, on any wire.
#[derive(Clone, Copy, Debug)]
enum Choice {
    /// No `tool_choice`.
    Absent,
    Auto,
    /// Chat and Responses `required`, Anthropic `any`.
    Required,
    None,
    /// The tool `f`, forced.
    Forced,
}

const CHOICES: [Choice; 5] = [
    Choice::Absent,
    Choice::Auto,
    Choice::Required,
    Choice::None,
    Choice::Forced,
];

/// `choice` as `wire` writes it (`None` for [`Choice::Absent`]).
fn choice_on(wire: ApiDialect, choice: Choice) -> Option<Value> {
    Some(match (wire, choice) {
        (_, Choice::Absent) => return None,
        (A, Choice::Auto) => json!({"type": "auto"}),
        (A, Choice::Required) => json!({"type": "any"}),
        (A, Choice::None) => json!({"type": "none"}),
        (A, Choice::Forced) => json!({"type": "tool", "name": "f"}),
        (_, Choice::Auto) => json!("auto"),
        (_, Choice::Required) => json!("required"),
        (_, Choice::None) => json!("none"),
        (R, Choice::Forced) => json!({"type": "function", "name": "f"}),
        (_, Choice::Forced) => json!({"type": "function", "function": {"name": "f"}}),
    })
}

/// A client body on `wire`, with the tool `f` when `tools`, `choice`, and
/// `parallel` as the wire says it: chat and Responses
/// `parallel_tool_calls`, Anthropic `disable_parallel_tool_use` (its
/// negation) inside the choice, which becomes `{"type": "auto", ...}` when
/// there is none.
fn body(wire: ApiDialect, tools: bool, choice: Choice, parallel: Option<bool>) -> Value {
    let schema = json!({"type": "object", "properties": {"a": {"type": "string"}}});
    let mut b = match wire {
        A => json!({"model": "m", "max_tokens": 64,
            "messages": [{"role": "user", "content": "q"}]}),
        R => json!({"model": "m", "input": "q"}),
        _ => json!({"model": "m", "messages": [{"role": "user", "content": "q"}]}),
    };
    if tools {
        b["tools"] = match wire {
            A => json!([{"name": "f", "description": "d", "input_schema": schema}]),
            R => json!([{"type": "function", "name": "f", "description": "d",
                "parameters": schema}]),
            _ => json!([{"type": "function", "function": {"name": "f", "description": "d",
                "parameters": schema}}]),
        };
    }
    let mut tc = choice_on(wire, choice);
    match (wire, parallel) {
        (_, None) => {}
        (A, Some(p)) => {
            let c = tc.get_or_insert_with(|| json!({"type": "auto"}));
            c["disable_parallel_tool_use"] = json!(!p);
        }
        (_, Some(p)) => b["parallel_tool_calls"] = json!(p),
    }
    if let Some(c) = tc {
        b["tool_choice"] = c;
    }
    b
}

fn translate(from: ApiDialect, to: ApiDialect, sent: &Value) -> Value {
    let req = parse_request(from, sent).unwrap_or_else(|e| panic!("{e}: {sent}"));
    build_request(to, &req, "up").unwrap_or_else(|e| panic!("{e}: {sent}"))
}

/// What `to` must carry for `sent`, built with `tools`, `choice` and
/// `parallel`: the choice as `to` writes it, and the one-call setting
/// only for `Some(false)` with a tool. On Anthropic that is
/// `disable_parallel_tool_use: true` in the choice (`{"type": "auto"}`
/// when there was none), but never in a `none` choice.
fn assert_mapped(
    from: ApiDialect,
    to: ApiDialect,
    tools: bool,
    choice: Choice,
    parallel: Option<bool>,
) {
    let sent = body(from, tools, choice, parallel);
    let out = translate(from, to, &sent);
    let one = parallel == Some(false) && tools;
    let ctx =
        format!("{from:?} -> {to:?}, tools {tools}, {choice:?}, {parallel:?}: {sent} => {out}");
    // An Anthropic client with no choice sent the flag in an `auto` one.
    let choice = match (from, choice, parallel) {
        (A, Choice::Absent, Some(_)) => Choice::Auto,
        _ => choice,
    };
    let mut want = choice_on(to, choice);
    if to == A {
        if one && !matches!(choice, Choice::None) {
            let c = want.get_or_insert_with(|| json!({"type": "auto"}));
            c["disable_parallel_tool_use"] = json!(true);
        }
        assert_eq!(out.get("tool_choice"), want.as_ref(), "{ctx}");
        assert!(out.get("parallel_tool_calls").is_none(), "{ctx}");
    } else {
        assert_eq!(out.get("tool_choice"), want.as_ref(), "{ctx}");
        assert_eq!(
            out.get("parallel_tool_calls"),
            one.then(|| json!(false)).as_ref(),
            "{ctx}"
        );
    }
    // The forced tool survives beside the setting.
    if tools {
        assert_eq!(out["tools"].as_array().map(Vec::len), Some(1), "{ctx}");
    }
}

/// Every choice, with and without tools, for `false`, `true` and absent.
fn assert_pair(from: ApiDialect, to: ApiDialect) {
    for choice in CHOICES {
        for tools in [true, false] {
            for parallel in [Some(false), Some(true), None] {
                assert_mapped(from, to, tools, choice, parallel);
            }
        }
    }
}

/// Chat `parallel_tool_calls: false` reaches Anthropic as
/// `disable_parallel_tool_use: true`: in a forced, `auto` or `any` choice,
/// in a new `{"type": "auto"}` when there was none, never in `none`; never
/// with no tools, nor for `true` or absent. Before, it was dropped.
#[test]
fn chat_one_call_reaches_anthropic() {
    assert_pair(C, A);
}

/// Anthropic `disable_parallel_tool_use: true` reaches chat as
/// `parallel_tool_calls: false` beside the mapped choice (`none` too, as
/// OpenAI takes it there); `false`, absent or no tools write nothing.
/// Before, `tool_choice_to_openai` dropped it.
#[test]
fn anthropic_one_call_reaches_chat() {
    assert_pair(A, C);
}

/// Responses → Anthropic, as chat → Anthropic.
#[test]
fn responses_one_call_reaches_anthropic() {
    assert_pair(R, A);
}

/// Anthropic → Responses, as Anthropic → chat.
#[test]
fn anthropic_one_call_reaches_responses() {
    assert_pair(A, R);
}

/// Chat → Responses: `parallel_tool_calls: false` crosses with a tool.
/// Before, it sat in `extra`, which never crosses wires.
#[test]
fn chat_one_call_reaches_responses() {
    assert_pair(C, R);
}

/// Responses → chat, as chat → Responses.
#[test]
fn responses_one_call_reaches_chat() {
    assert_pair(R, C);
}

/// A non-boolean `parallel_tool_calls` is no setting at all: nothing
/// crosses, where the boolean `false` does (the control). A non-boolean
/// `disable_parallel_tool_use` neither.
#[test]
fn non_boolean_settings_are_ignored() {
    for (from, to) in [(C, A), (R, A), (C, R), (R, C)] {
        let mut sent = body(from, true, Choice::Auto, None);
        sent["parallel_tool_calls"] = json!("false");
        let out = translate(from, to, &sent);
        assert!(out.get("parallel_tool_calls").is_none(), "{out}");
        if to == A {
            assert_eq!(out["tool_choice"], json!({"type": "auto"}), "{out}");
        }
        sent["parallel_tool_calls"] = json!(false);
        let out = translate(from, to, &sent);
        if to == A {
            assert_eq!(
                out["tool_choice"]["disable_parallel_tool_use"],
                json!(true),
                "{out}"
            );
        } else {
            assert_eq!(out["parallel_tool_calls"], json!(false), "{out}");
        }
    }
    let mut sent = body(A, true, Choice::Auto, None);
    sent["tool_choice"]["disable_parallel_tool_use"] = json!(1);
    for to in [C, R] {
        let out = translate(A, to, &sent);
        assert!(out.get("parallel_tool_calls").is_none(), "{out}");
    }
}

/// A Gemini target has no one-call setting: the request builds, with no
/// such key anywhere, from every wire. The control: the same request to
/// chat does carry it (it would not before the change).
#[test]
fn gemini_target_drops_the_setting_silently() {
    for from in [C, R, A] {
        for choice in CHOICES {
            let sent = body(from, true, choice, Some(false));
            let out = translate(from, G, &sent);
            let text = out.to_string();
            assert!(
                !text.contains("parallel_tool") && !text.contains("disable_parallel"),
                "{from:?} {choice:?}: {out}"
            );
            assert!(out["tools"][0]["functionDeclarations"].is_array(), "{out}");
        }
        let to = if from == C { R } else { C };
        let out = translate(from, to, &body(from, true, Choice::Auto, Some(false)));
        assert_eq!(out["parallel_tool_calls"], json!(false), "{from:?}: {out}");
    }
}

/// `body` with its top-level `key` removed, order kept.
fn without(body: &Value, key: &str) -> Value {
    let mut b = body.clone();
    b.as_object_mut().unwrap().shift_remove(key);
    b
}

/// A same-origin chat or Responses build sends the client's
/// `parallel_tool_calls` (`false` or `true`, tools or none) as it did
/// before the change: from `extra`, after every key the builder writes
/// (the client sent it last), byte for byte. So the body is the build
/// without it, with the client's value appended. Each case runs bare, and
/// shaped with a reasoning effort (Responses `reasoning`, chat
/// `reasoning_effort`: the builder writes keys after its own
/// `parallel_tool_calls`) and a client key before the setting
/// (`metadata`, appended from `extra`), so a build that left the
/// builder's key in its own place fails on either wire.
#[test]
fn same_origin_openai_builds_are_byte_equal() {
    for wire in [C, R] {
        for choice in CHOICES {
            for tools in [true, false] {
                for p in [false, true] {
                    for shaped in [false, true] {
                        let mut sent =
                            without(&body(wire, tools, choice, Some(p)), "parallel_tool_calls");
                        if shaped {
                            if wire == R {
                                sent["reasoning"] = json!({"effort": "low"});
                            } else {
                                sent["reasoning_effort"] = json!("low");
                            }
                            sent["metadata"] = json!({"k": "v"});
                        }
                        // The client's key order, with the setting last.
                        sent["parallel_tool_calls"] = json!(p);
                        let out = translate(wire, wire, &sent);
                        let mut want =
                            translate(wire, wire, &without(&sent, "parallel_tool_calls"));
                        want["parallel_tool_calls"] = json!(p);
                        assert_eq!(
                            serde_json::to_string(&out).unwrap(),
                            serde_json::to_string(&want).unwrap(),
                            "{wire:?} {choice:?} tools {tools} {p} shaped {shaped}"
                        );
                    }
                }
            }
        }
    }
}

/// A same-origin Anthropic build sends the client's `tool_choice` as sent,
/// `disable_parallel_tool_use` and all (`true` or `false`, in a `none`
/// choice too, tools or none), in the place it took before: the body is
/// the build with the flag-free choice, that choice replaced in place.
#[test]
fn same_origin_anthropic_builds_are_byte_equal() {
    for choice in CHOICES {
        for tools in [true, false] {
            for p in [false, true] {
                let sent = body(A, tools, choice, Some(p));
                let out = translate(A, A, &sent);
                let mut bare = sent.clone();
                bare["tool_choice"]
                    .as_object_mut()
                    .unwrap()
                    .shift_remove("disable_parallel_tool_use");
                let mut want = translate(A, A, &bare);
                want["tool_choice"] = sent["tool_choice"].clone();
                assert_eq!(
                    serde_json::to_string(&out).unwrap(),
                    serde_json::to_string(&want).unwrap(),
                    "{choice:?} tools {tools} {p}"
                );
                assert_eq!(out["tool_choice"], sent["tool_choice"], "{out}");
            }
        }
    }
}
