//! Muse Code on a Chat provider: its `namespace` tools, and reasoning it can
//! send back.
//!
//! Muse declares its tools as `{"type": "namespace", "name", "tools": [...]}`
//! and names one `namespace.tool`, in its history and in the calls it runs.
//! That is the name inside the router too. Chat has no namespaces and takes
//! no dot in a name, so [`ToolNames`] gives each tool a safe one on the way
//! out and [`MuseReply`] puts its own back.
//!
//! Codex declares namespaces as well, but wants a call back as a bare name
//! with a `namespace` field: only a request that [`is_muse_request`] knows is
//! treated so.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use pill_router_core::signatures::signature_key;
use serde_json::{Value, json};

use super::{arr, is_uncanonical_tool, is_uncanonical_tool_choice, present, str_at};
use crate::canonical::{CanonicalRequest, ContentPart};

/// Whether Responses request `body` is Muse Code's: it declares a namespace
/// called `muse`, as every request of Muse's does and none of Codex's.
pub(crate) fn is_muse_request(body: &Value) -> bool {
    arr(body.get("tools"))
        .any(|t| str_at(t, "type") == Some("namespace") && str_at(t, "name") == Some("muse"))
}

/// The name and the tools of a `namespace` entry that holds named functions
/// alone; `None` for any other entry.
pub(super) fn function_namespace(tool: &Value) -> Option<(&str, &[Value])> {
    if str_at(tool, "type") != Some("namespace") {
        return None;
    }
    let name = str_at(tool, "name").filter(|n| !n.is_empty())?;
    let tools = tool.get("tools")?.as_array()?;
    (!tools.iter().any(is_uncanonical_tool)).then_some((name, tools))
}

/// Whether every tool of Responses request `body` is a function, in a
/// namespace or not, and its `tool_choice` has a canonical form: a Chat
/// provider can then be sent all of them.
pub(super) fn tools_translate(body: &Value) -> bool {
    body.get("tools").is_some_and(Value::is_array)
        && arr(body.get("tools"))
            .all(|t| !is_uncanonical_tool(t) || function_namespace(t).is_some())
        && !body
            .get("tool_choice")
            .is_some_and(is_uncanonical_tool_choice)
}

/// Longest function name a Chat provider takes.
const MAX_NAME: usize = 64;

/// Hex digits of a name's hash, where it needs one to be told apart.
const HASH_LEN: usize = 12;

fn is_safe_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

/// Whether Chat takes `name` as it is. An empty one is left alone: no other
/// name would be more right.
fn is_safe(name: &str) -> bool {
    name.len() <= MAX_NAME && name.chars().all(is_safe_char)
}

/// `name` in the characters Chat takes: `__` for a dot, `_` for any other.
fn safe_chars(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 1);
    for c in name.chars() {
        match c {
            '.' => out.push_str("__"),
            c if is_safe_char(c) => out.push(c),
            _ => out.push('_'),
        }
    }
    out
}

/// The tool names of one request to a Chat provider, to find a tool's own
/// name by the one it was sent under.
#[derive(Debug, Default)]
pub(crate) struct ToolNames {
    own: HashMap<String, String>,
}

impl ToolNames {
    /// Give every tool of `req` a name Chat takes, in `tools`, in the calls of
    /// its history (also of tools no longer declared) and in `tool_choice`.
    ///
    /// The name follows from the tool's own alone, unless two would share
    /// one: a safe name is then kept, and an unsafe one gets a hash (of two
    /// unsafe ones, the later). The history never changes a declared tool's
    /// name, so with the same tools it is the same every turn. A tool that
    /// only the history or `tool_choice` names, and whose name is unsafe, has
    /// no such promise: it gets a hash from the turn on which a safe name it
    /// would share appears there.
    ///
    /// A tool that only the history or `tool_choice` names, and whose name is
    /// safe, keeps it. No declared tool makes way for it: the two may share a
    /// name, and a new call is then the declared one's.
    pub(crate) fn rename(req: &mut CanonicalRequest) -> Self {
        let mut taken: HashSet<String> = req
            .tools
            .iter()
            .filter(|t| is_safe(&t.name))
            .map(|t| t.name.clone())
            .collect();
        let mut sent: HashMap<String, String> = HashMap::new();
        let mut rename = |name: &mut String, taken: &mut HashSet<String>| {
            if is_safe(name) {
                return;
            }
            if let Some(wire) = sent.get(name.as_str()) {
                name.clone_from(wire);
                return;
            }
            let wire = Self::wire_name(name, taken);
            taken.insert(wire.clone());
            sent.insert(std::mem::replace(name, wire.clone()), wire);
        };
        for t in &mut req.tools {
            rename(&mut t.name, &mut taken);
        }
        // Only now, so that none of these changes a declared tool's name.
        let calls = req.messages.iter().flat_map(|m| &m.content);
        let called = calls.filter_map(|p| match p {
            ContentPart::ToolUse { name, .. } => Some(name.as_str()),
            _ => None,
        });
        let chosen = req.tool_choice.as_ref().and_then(|c| str_at(c, "name"));
        taken.extend(
            called
                .chain(chosen)
                .filter(|n| is_safe(n))
                .map(str::to_string),
        );
        for p in req.messages.iter_mut().flat_map(|m| &mut m.content) {
            if let ContentPart::ToolUse { name, .. } = p {
                rename(name, &mut taken);
            }
        }
        if let Some(Value::String(name)) = req.tool_choice.as_mut().and_then(|c| c.get_mut("name"))
        {
            rename(name, &mut taken);
        }
        Self {
            own: sent.into_iter().map(|(own, wire)| (wire, own)).collect(),
        }
    }

    /// A safe name for `own` that is not `taken`: its safe characters when
    /// they fit, else their start and a hash of the whole name.
    fn wire_name(own: &str, taken: &HashSet<String>) -> String {
        let safe = safe_chars(own);
        if safe.len() <= MAX_NAME && !taken.contains(&safe) {
            return safe;
        }
        // Safe characters are ASCII: any byte is a boundary.
        let start = &safe[..safe.len().min(MAX_NAME - 1 - HASH_LEN)];
        let mut key = own.to_string();
        loop {
            let name = format!("{start}_{}", &signature_key(&key)[..HASH_LEN]);
            if !taken.contains(&name) {
                return name;
            }
            key.push('\n');
        }
    }

    /// The tool's own name for `name`, or `name` when it is none of ours.
    fn own<'n>(&'n self, name: &'n str) -> &'n str {
        self.own.get(name).map_or(name, String::as_str)
    }
}

/// What a reply to Muse Code needs besides what every Responses client gets:
/// calls under the tools' own names, and reasoning in the one form Muse sends
/// back on the next turn when it is not encrypted.
#[derive(Debug, Clone, Default)]
pub(crate) struct MuseReply {
    /// The names a Chat provider was sent; none for any other target.
    names: Option<Arc<ToolNames>>,
}

impl MuseReply {
    pub(crate) fn new(names: Option<Arc<ToolNames>>) -> Self {
        Self { names }
    }

    /// The tool's own name for the `name` the upstream called.
    pub(super) fn tool_name<'n>(&'n self, name: &'n str) -> &'n str {
        self.names.as_ref().map_or(name, |n| n.own(name))
    }

    /// Make a finished output item one for Muse.
    pub(super) fn finish_item(&self, item: &mut Value) {
        match str_at(item, "type") {
            Some("function_call") => {
                if let Some(name) = str_at(item, "name") {
                    item["name"] = json!(self.tool_name(name));
                }
            }
            Some("reasoning")
                if !present(item, "encrypted_content")
                    && arr(item.get("content")).next().is_none() =>
            {
                // As the request parse joins them, so that it finds the two
                // to be one text.
                let text = arr(item.get("summary"))
                    .filter_map(|s| str_at(s, "text"))
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    item["content"] = json!([{"type": "reasoning_text", "text": text}]);
                }
            }
            _ => {}
        }
    }

    /// Make a whole Responses object one for Muse.
    pub(crate) fn finish(&self, response: &mut Value) {
        let output = response.get_mut("output").and_then(Value::as_array_mut);
        for item in output.into_iter().flatten() {
            self.finish_item(item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::{ApiDialect, parse_request};

    const R: ApiDialect = ApiDialect::OpenaiResponses;

    /// The wire names of a Muse request's `tools`, given as `namespace.tool`
    /// or, for a plain function, a bare name, then of its `history`.
    fn names(tools: &[&str], history: &[&str]) -> Vec<String> {
        let function = |n: &str| json!({"type": "function", "name": n});
        let mut list = vec![json!({"type": "namespace", "name": "muse", "tools": []})];
        list.extend(tools.iter().map(|t| match t.split_once('.') {
            Some((ns, name)) => {
                json!({"type": "namespace", "name": ns, "tools": [function(name)]})
            }
            None => function(t),
        }));
        let calls = history
            .iter()
            .map(|n| json!({"type": "function_call", "call_id": "c", "name": n}));
        let body = json!({"model": "m", "tools": list, "input": calls.collect::<Vec<_>>()});
        let mut req = parse_request(R, &body).unwrap();
        ToolNames::rename(&mut req);
        let calls = req.messages.iter().flat_map(|m| &m.content);
        let calls = calls.filter_map(|p| match p {
            ContentPart::ToolUse { name, .. } => Some(name.clone()),
            _ => None,
        });
        let tools = req.tools.iter().map(|t| t.name.clone());
        tools.chain(calls).collect()
    }

    #[test]
    fn a_name_follows_from_the_tools_own_alone() {
        let long = format!("mcp__x.{}", "t".repeat(90));
        let alone = names(&[&long], &[]);
        // Fixed for good: a new form, or another hash, would lose every
        // provider's prompt cache.
        assert_eq!(
            alone,
            ["mcp__x__ttttttttttttttttttttttttttttttttttttttttttt_b8a54a61aa6a"]
        );
        // Whatever else is declared, in any order, and in the history.
        assert_eq!(names(&["a.b", &long], &[])[1..], alone);
        assert_eq!(
            names(&[&long, "a.b"], &["x.y", &long]).last(),
            alone.first()
        );
        // One character too long; the longest that fits; characters of more
        // than one byte.
        let n = |len: usize| names(&[&format!("a.{}", "b".repeat(len))], &[]).remove(0);
        assert_eq!(n(61), format!("a__{}", "b".repeat(61)));
        assert_eq!(n(62).len(), 64);
        assert_ne!(n(62), n(63));
        assert_eq!(names(&["mcp.größe ü"], &[]), ["mcp__gr__e__"]);
        let wide = names(&[&format!("mcp.{}", "ü".repeat(80))], &[]);
        assert!(wide[0].len() == 64 && is_safe(&wide[0]), "{wide:?}");
    }

    #[test]
    fn the_later_of_two_equal_names_gets_a_hash() {
        // A declared function keeps its name, also behind the other.
        let got = names(&["a.b", "a__b"], &[]);
        assert_eq!(got[1], "a__b");
        let hashed = format!("a__b_{}", &signature_key("a.b")[..12]);
        assert_eq!(got[0], hashed);
        // Even one that has the hashed form.
        let got = names(&["a.b", "a__b", &hashed], &[]);
        assert_eq!(got[1..], ["a__b", hashed.as_str()]);
        assert!(!got[1..].contains(&got[0]) && is_safe(&got[0]), "{got:?}");
        // Declared tools go first, then the history in its order.
        assert_eq!(names(&["m.a b", "m.a/b"], &[])[0], "m__a_b");
        let got = names(&["m.a b"], &["m.a/b", "m.a b", "m.a/b"]);
        assert_eq!((&got[0], &got[2]), (&"m__a_b".into(), &"m__a_b".into()));
        assert_eq!(got[1], got[3]);
        assert_ne!(got[0], got[1]);
        // A flat name an earlier model was given changes nothing for the
        // declared tool, and nor is it changed.
        assert_eq!(names(&["mcp__x.f"], &["mcp__x__f"]), ["mcp__x__f"; 2]);
    }

    #[test]
    fn a_safe_name_nobody_declared_is_kept_for_its_own_tool() {
        // In either order, and beside a declared tool.
        let hashed = "old__tool_92563f344437";
        assert_eq!(
            names(&["muse.bash"], &["old__tool", "old.tool"]),
            ["muse__bash", "old__tool", hashed]
        );
        assert_eq!(
            names(&["muse.bash"], &["old.tool", "old__tool"]),
            ["muse__bash", hashed, "old__tool"]
        );
        // Also the hashed form.
        let got = names(&["muse.bash"], &["old.tool", "old__tool", hashed]);
        assert_eq!(got[2..], ["old__tool", hashed]);
        assert!(!got[2..].contains(&got[1]) && is_safe(&got[1]), "{got:?}");
        // A declared tool has its name first, whatever the history has.
        assert_eq!(
            names(&["old.tool"], &["old__tool", "old.tool"]),
            ["old__tool"; 3]
        );
    }

    #[test]
    fn a_request_is_muses_by_its_namespace() {
        let namespace = |name: Value| json!({"type": "namespace", "name": name, "tools": []});
        for (tools, muse) in [
            (json!([namespace(json!("muse"))]), true),
            (
                json!([{"type": "web_search"}, namespace(json!("muse"))]),
                true,
            ),
            (json!([namespace(json!("mcp__muse"))]), false),
            (json!([namespace(json!(["muse"]))]), false),
            (json!([{"type": "function", "name": "muse"}]), false),
            (json!({"type": "namespace", "name": "muse"}), false),
            (json!(null), false),
        ] {
            assert_eq!(is_muse_request(&json!({"tools": tools})), muse, "{tools}");
        }
    }

    #[test]
    fn plain_text_goes_into_unencrypted_reasoning_once() {
        let muse = MuseReply::default();
        let summary = |t: &str| json!({"type": "summary_text", "text": t});
        let done = |mut item: Value| {
            muse.finish_item(&mut item);
            item
        };
        let two =
            done(json!({"type": "reasoning", "id": "r", "summary": [summary("a"), summary("b")]}));
        assert_eq!(
            two["content"],
            json!([{"type": "reasoning_text", "text": "a\nb"}])
        );
        // The parse reads the two as one text.
        let body = json!({"model": "m", "input": [two]});
        let req = parse_request(R, &body).unwrap();
        assert!(
            matches!(&req.messages[0].content[..],
                [ContentPart::Thinking { text, .. }] if text == "a\nb"),
            "{req:?}"
        );
        // Encrypted, without text, or with its own content: as it is.
        for item in [
            json!({"type": "reasoning", "summary": [summary("a")], "encrypted_content": "e"}),
            json!({"type": "reasoning", "summary": []}),
            json!({"type": "reasoning", "summary": [summary("a")],
                "content": [{"type": "reasoning_text", "text": "raw"}]}),
            json!({"type": "message", "content": []}),
        ] {
            assert_eq!(done(item.clone()), item);
        }
        // Different texts are both kept.
        let body = json!({"model": "m", "input": [{"type": "reasoning",
            "summary": [summary("a")], "content": [{"type": "reasoning_text", "text": "raw"}]}]});
        let req = parse_request(R, &body).unwrap();
        assert!(
            matches!(&req.messages[0].content[..],
                [ContentPart::Thinking { text, .. }] if text == "a\nraw"),
            "{req:?}"
        );
    }
}
