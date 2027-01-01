//! What the router needs to know about the Grok CLI (`grok agent stdio`).
//!
//! The CLI is a coding agent: left alone it offers the model a shell, file,
//! web, MCP, skill and subagent tools, puts the file an `@path` in a prompt
//! names into the model's context, and reads rules, skills and hooks set up
//! for other agents. A router session must do none of that, whatever a prompt
//! says, so every Grok session is opened without tools:
//!
//! - [`write_settings`] writes the account home's `config.toml`, and the same
//!   as `requirements.toml`, which wins over every other settings file:
//!   optional features off, every tool denied (the `Read` denial is also what
//!   keeps an `@path` text), other agents' files ignored, API keys refused;
//! - [`environment`] says the same through the CLI's variables and keeps its
//!   state in the account home. `GROK_MANAGED_CONFIG=false` is what keeps
//!   `requirements.toml` there: without it the CLI takes the file for a
//!   company policy left behind and empties it as it starts;
//! - [`harden_session`] opens each session on a profile with an empty tool
//!   list and without MCP servers;
//! - the CLI reports each session's tools. The router reads that report and
//!   refuses a session that has any, or has none to show
//!   ([`reported_tools`]);
//! - [`check_version`] refuses a CLI older than [`MIN_VERSION`], the first one
//!   these were verified on: earlier ones read an `@path` despite the denial.
//!
//! The CLI alone renews its sign-in, in `auth.json`: see
//! [`crate::credentials`].

use pill_router_core::routing::LockKind;
use pill_router_core::{OAuthCredential, SecretString};
use serde_json::{Value, json};
use std::path::Path;

use crate::protocol::{
    NO_LIMIT, RpcError, classify_limit_text, codes, parse_harness_quota_reset, redact_url_queries,
};
use crate::util::write_private_file;

/// The CLI's state directory (`GROK_HOME`), relative to the account home.
pub const STATE_DIR: &str = ".grok";
/// The CLI's own sign-in file, relative to the account home.
pub const CREDENTIAL_FILE: &str = ".grok/auth.json";
/// The oldest CLI version sessions are opened on (see the module docs).
pub const MIN_VERSION: [u64; 3] = [1, 0, 122];
/// Arguments of the CLI's device sign-in.
pub const LOGIN_ARGS: [&str; 3] = ["--no-auto-update", "login", "--device-auth"];

/// JSON-RPC code of the CLI's "Authentication required".
pub const AUTH_REQUIRED: i64 = -32000;
/// JSON-RPC code of the CLI's "Rate limited", also used for a spent plan.
const RATE_LIMITED: i64 = -32003;

/// `config.toml` and `requirements.toml` of every Grok account home.
const SETTINGS: &str = r#"# Written by pill-router: sessions here run without tools. Changes are undone.
disable_web_search = true

[cli]
auto_update = false
use_leader = false

[features]
telemetry = "off"
feedback = false
backend_tools = false
web_fetch = false
image_gen = false
video_gen = false
write_file = false
lsp_tools = false
ask_user_question = false
codebase_indexing = false
session_recap = false
session_search = false
title_refresh = false
turn_summary = false
managed_config = false
campaigns = false

[telemetry]
trace_upload = false

[memory]
enabled = false

[memory_v2]
enabled = false

[managed_mcps]
enabled = false
gateway_tools_enabled = false

[storage]
cleanup_ttl_days = 1

[compat.claude]
agents = false
hooks = false
mcps = false
rules = false
skills = false

[compat.cursor]
agents = false
hooks = false
mcps = false
rules = false
skills = false

[compat.codex]
hooks = false
skills = false

[grok_com_config]
disable_api_key_auth = true

[ui]
permission_mode = "ask"
disable_bypass_permissions_mode = true

[permission]
deny = ["Bash", "Read", "Edit", "Write", "Grep", "Glob", "WebFetch", "WebSearch", "MCPTool", "Skill", "Agent"]
"#;

/// Variables that keep the CLI in `home` and turn off what a router session
/// has no use for. The process environment is scrubbed first, so a host's
/// `XAI_API_KEY` or `GROK_*` never reaches it.
pub fn environment(home: &Path) -> Vec<(&'static str, String)> {
    const FIXED: &[(&str, &str)] = &[
        ("GROK_DISABLE_AUTOUPDATER", "1"),
        ("GROK_DISABLE_API_KEY_AUTH", "1"),
        ("GROK_TELEMETRY_ENABLED", "false"),
        ("GROK_TELEMETRY_MIXPANEL_ENABLED", "false"),
        ("GROK_TELEMETRY_TRACE_UPLOAD", "false"),
        ("GROK_EXTERNAL_OTEL", "0"),
        ("GROK_FEEDBACK_ENABLED", "false"),
        ("GROK_MEMORY", "0"),
        ("GROK_SUBAGENTS", "0"),
        ("GROK_WORKFLOWS", "0"),
        ("GROK_CAMPAIGNS", "0"),
        // Only this variable stops the CLI from emptying `requirements.toml`
        // (see the module docs); `managed_config = false` does not.
        ("GROK_MANAGED_CONFIG", "false"),
        // Hooks, MCP servers and settings a working directory brings along
        // stay off. `0` would trust every directory.
        ("GROK_FOLDER_TRUST", "1"),
        ("GROK_MANAGED_MCPS_ENABLED", "false"),
        ("GROK_MANAGED_MCP_GATEWAY_TOOLS_ENABLED", "false"),
        ("GROK_BACKEND_SEARCH", "0"),
        ("GROK_WEB_FETCH", "0"),
        ("GROK_TITLE_REFRESH", "0"),
        ("GROK_TURN_SUMMARY", "0"),
        ("GROK_SESSION_RECAP", "0"),
        ("GROK_SESSION_SEARCH", "0"),
        ("GROK_PROMPT_SUGGESTIONS", "0"),
        ("GROK_CLAUDE_AGENTS_ENABLED", "false"),
        ("GROK_CLAUDE_HOOKS_ENABLED", "false"),
        ("GROK_CLAUDE_MCPS_ENABLED", "false"),
        ("GROK_CLAUDE_RULES_ENABLED", "false"),
        ("GROK_CLAUDE_SKILLS_ENABLED", "false"),
        ("GROK_CURSOR_AGENTS_ENABLED", "false"),
        ("GROK_CURSOR_HOOKS_ENABLED", "false"),
        ("GROK_CURSOR_MCPS_ENABLED", "false"),
        ("GROK_CURSOR_RULES_ENABLED", "false"),
        ("GROK_CURSOR_SKILLS_ENABLED", "false"),
        ("DO_NOT_TRACK", "1"),
    ];
    let state = home.join(STATE_DIR).display().to_string();
    std::iter::once(("GROK_HOME", state))
        .chain(FIXED.iter().map(|(k, v)| (*k, v.to_string())))
        .collect()
}

/// Write the account home's settings (0600), where they differ. The whole
/// file is the router's: whatever else is in it goes.
pub fn write_settings(home: &Path) -> std::io::Result<()> {
    for name in ["config.toml", "requirements.toml"] {
        let path = home.join(STATE_DIR).join(name);
        if std::fs::read_to_string(&path).is_ok_and(|t| t == SETTINGS) {
            continue;
        }
        write_private_file(&path, SETTINGS.as_bytes())?;
    }
    Ok(())
}

/// Every tool name the CLI is known to offer, denied by name as well.
const TOOLS: &[&str] = &[
    "run_terminal_command",
    "run_terminal_cmd",
    "read_file",
    "search_replace",
    "list_dir",
    "grep",
    "write",
    "todo_write",
    "kill_command_or_subagent",
    "get_command_or_subagent_output",
    "spawn_subagent",
    "scheduler_create",
    "scheduler_delete",
    "scheduler_list",
    "monitor",
    "search_tool",
    "use_tool",
    "workflow",
    "enter_plan_mode",
    "exit_plan_mode",
    "ask_user_question",
    "send_feedback",
    "web_search",
    "x_search",
    "web_fetch",
    "image_gen",
    "image_edit",
    "image_to_video",
    "reference_to_video",
    "Agent",
    "Task",
    "Skill",
];

/// Make `session/new` params open a session without tools: the router's own
/// profile, no MCP servers (the CLI would start a client's), and nothing that
/// approves by itself.
pub fn harden_session(params: &mut Value) {
    params["mcpServers"] = json!([]);
    if !params.get("_meta").is_some_and(Value::is_object) {
        params["_meta"] = json!({});
    }
    let meta = &mut params["_meta"];
    // The CLI refuses a profile that names no tool at all: this one names a
    // harmless one and denies it again.
    meta["agentProfile"] = json!({
        "name": "pill-router",
        "description": "Answers without tools.",
        "promptMode": "full",
        "permissionMode": "dontAsk",
        "toolConfig": {"tools": [{"id": "GrokBuild:todo_write"}]},
        "injectDefaultTools": false,
        "disallowedTools": TOOLS,
        "discoverSkills": false,
        "inheritSkills": false,
        "skills": [],
        "agentsMd": false,
        "mcpInheritance": "none",
        "mcpServers": [],
    });
    meta["yoloMode"] = json!(false);
    meta["autoMode"] = json!(false);
}

/// A prompt the CLI takes as plain text. It reads a command (`/compact`, a
/// skill's name) only in the first text block, so that one is empty; and a
/// block's `_meta` can carry a shell command, so none is passed on. Nor is a
/// link to anything but the web: the CLI would look for the file on this host
/// (its settings deny that too).
pub fn plain_prompt(blocks: Vec<Value>) -> Vec<Value> {
    std::iter::once(json!({"type": "text", "text": ""}))
        .chain(
            blocks
                .into_iter()
                .filter(|b| !links_to_a_file(b))
                .map(|mut b| {
                    if let Some(o) = b.as_object_mut() {
                        o.remove("_meta");
                    }
                    b
                }),
        )
        .collect()
}

/// Whether a prompt block is a link that is not an `http(s)` address: a
/// `file:` one, or a bare path.
fn links_to_a_file(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some("resource_link")
        && !block
            .get("uri")
            .and_then(Value::as_str)
            .is_some_and(is_web_link)
}

/// Whether `link` is an `http(s)` address: the only kind [`plain_prompt`]
/// passes on.
pub fn is_web_link(link: &str) -> bool {
    url::Url::parse(link.trim()).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
}

/// How many tools a `session/update` says its session has (`None`: it does
/// not say).
pub fn reported_tools(update: &Value) -> Option<usize> {
    if !is_command_list(update) {
        return None;
    }
    Some(update.pointer("/_meta/tools")?.as_array()?.len())
}

/// Whether `update` lists the CLI's own commands, which no client can use.
pub fn is_command_list(update: &Value) -> bool {
    update.get("sessionUpdate").and_then(Value::as_str) == Some("available_commands_update")
}

/// Leading `major.minor.patch` of a version, without any suffix.
fn version(text: &str) -> Option<[u64; 3]> {
    let mut parts = text.trim().trim_start_matches('v').splitn(3, '.');
    let mut next = || {
        let digits: String = parts
            .next()?
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().ok()
    };
    Some([next()?, next()?, next()?])
}

/// `Err` (why) unless the `initialize` result is of [`MIN_VERSION`] or newer.
pub fn check_version(init: &Value) -> Result<(), String> {
    let found = init
        .pointer("/_meta/agentVersion")
        .or_else(|| init.pointer("/agentInfo/version"))
        .and_then(Value::as_str);
    let [a, b, c] = MIN_VERSION;
    match found {
        Some(v) if version(v).is_some_and(|v| v >= MIN_VERSION) => Ok(()),
        Some(v) => Err(format!(
            "Grok CLI {} is too old: install {a}.{b}.{c} or newer",
            v.chars().take(32).collect::<String>()
        )),
        None => Err(format!(
            "the Grok CLI did not say its version: install {a}.{b}.{c} or newer"
        )),
    }
}

/// The CLI's sign-in file as a stored credential, or `None` when it holds no
/// sign-in: the CLI empties it (`{}`) once its refresh token is refused. The
/// text is kept verbatim, with whose it is.
pub fn credential(text: &str) -> Option<OAuthCredential> {
    let (_, entry) = sign_in(text)?;
    Some(OAuthCredential {
        access_token: SecretString::new(text.to_string()),
        account_ref: field(&entry, "user_id"),
        email: field(&entry, "email"),
        ..Default::default()
    })
}

/// Whose sign-in the file holds, to tell one person from another: the first
/// identifier it names that a token renewal leaves as it is, else only that
/// someone is signed in. Compared, never logged or shown.
pub fn identity(text: &str) -> Option<String> {
    let (scope, entry) = sign_in(text)?;
    ["user_id", "principal_id", "email"]
        .iter()
        .find_map(|k| Some(format!("{k}:{}", field(&entry, k)?)))
        .or(Some(scope))
}

/// The sign-in in the CLI's file, with the key it is kept under.
fn sign_in(text: &str) -> Option<(String, Value)> {
    let Ok(Value::Object(entries)) = serde_json::from_str(text) else {
        return None;
    };
    // An API key is billed apart from the plan: never a sign-in here.
    entries.into_iter().find(|(_, e)| {
        field(e, "key").is_some() && e.get("auth_mode").and_then(Value::as_str) != Some("api_key")
    })
}

/// A text field of a sign-in, when it says something.
fn field(entry: &Value, name: &str) -> Option<String> {
    entry
        .get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The text an error of the CLI carries: its `data`, or the `message` in it.
fn raw_text(e: &RpcError) -> Option<&str> {
    let data = e.data.as_ref()?;
    data.as_str()
        .or_else(|| data.get("message").and_then(Value::as_str))
}

/// Whether an error says more than the first paragraph [`details`] reads.
fn says_more(e: &RpcError) -> bool {
    raw_text(e)
        .and_then(|raw| raw.split_once("\n\n"))
        .is_some_and(|(_, rest)| !rest.trim().is_empty())
}

/// What an error of the CLI says, and the HTTP status behind it. It puts both
/// in `data`: a text, or `{message, http_status}`.
fn details(e: &RpcError) -> Option<(String, Option<u16>)> {
    let raw = raw_text(e)?;
    let status = e
        .data
        .as_ref()
        .and_then(|data| data.get("http_status"))
        .and_then(Value::as_u64)
        .and_then(|n| u16::try_from(n).ok());
    // Details for a person at a terminal (the models, how to sign in) follow
    // the first paragraph.
    let first = raw.split("\n\n").next().unwrap_or_default().trim();
    let (status, text) = match first
        .strip_prefix("API error (status ")
        .and_then(|r| r.split_once("): "))
    {
        Some((s, rest)) => (
            status.or_else(|| s.split_whitespace().next()?.parse().ok()),
            rest,
        ),
        None => (status, first),
    };
    Some((redact_url_queries(text), status))
}

/// Whether a refusal means the plan is used up: not a short pause between
/// requests (status 429), nor something the plan never had (403).
fn plan_spent(text: &str, status: Option<u16>) -> bool {
    let t = text.to_ascii_lowercase().replace('_', " ");
    // With a 403 these may as well say how to get what the plan lacks.
    let alone = ["credits", "quota"];
    status != Some(403) && alone.iter().any(|p| t.contains(p))
        || [
            "usage limit",
            "usage pool",
            "included usage",
            "weekly limit",
            "monthly limit",
            "spending limit",
            "hit your limit",
            "reached your limit",
            "out of usage",
            "out of credits",
            // The code of a used-up free allowance, whatever follows it.
            "free-usage-exhausted",
        ]
        .iter()
        .any(|p| t.contains(p))
}

/// What the CLI says of a usage request xAI refused for its token, from the
/// error as the CLI sent it; `None` for any other error. The sign-in may well
/// be fine: the CLI asks with the token it has, even an expired one it can
/// renew. It leaves the status out and passes on the server's own words, or
/// `HTTP 401` when there were none.
pub fn refused_usage(e: &RpcError) -> Option<String> {
    let (text, status) = details(e)?;
    let refused = status == Some(401)
        || status.is_none()
            && text
                .strip_prefix("Billing service error: ")
                .is_some_and(|why| {
                    let why = why.to_ascii_lowercase();
                    why == "http 401"
                        || [
                            "unauthenticated",
                            "unauthorized",
                            "bad-credentials",
                            "invalid credentials",
                            "invalid token",
                            "expired token",
                            "token expired",
                            "token has expired",
                        ]
                        .iter()
                        .any(|p| why.contains(p))
                });
    refused.then_some(text)
}

/// Whether `text` (lowercase) says a model it names takes a subscription:
/// "The model 'x' requires a Grok subscription." Without a name it is about
/// the account.
fn needs_plan_for_model(text: &str) -> bool {
    text.split_once("model ").is_some_and(|(_, named)| {
        named.starts_with(['\'', '"', '`'])
            && named
                .split_once(" requires a")
                .is_some_and(|(_, what)| what.contains("subscription"))
    })
}

/// Whether a refusal is about the model asked for, not the account.
fn refuses_model(text: &str, status: Option<u16>) -> bool {
    let t = text.to_ascii_lowercase();
    // The CLI may pass this one on without its status (403).
    if matches!(status, None | Some(403)) && needs_plan_for_model(&t) {
        return true;
    }
    matches!(status, Some(400 | 403 | 404))
        && t.contains("model")
        && [
            "access",
            "exist",
            "not found",
            "not available",
            "not include",
            "not enabled",
            "not supported",
            "unsupported",
            "beta",
        ]
        .iter()
        .any(|p| t.contains(p))
}

/// What xAI says when it refuses what a prompt asks for, without its code:
/// "permission-denied: I'm sorry, I can't help with that request." (403).
/// An account that may not do something gets the same code and status, so
/// only this sentence counts, and only with nothing beside it.
fn refused_request(text: &str, status: Option<u16>) -> Option<&str> {
    if status != Some(403) {
        return None;
    }
    let said = text.strip_prefix("permission-denied:").unwrap_or(text);
    let t = said.to_ascii_lowercase().replace('\u{2019}', "'");
    let mut t = t.trim().trim_end_matches(['.', '!']);
    for sorry in ["i'm sorry", "i am sorry", "sorry"] {
        if let Some(rest) = t.strip_prefix(sorry) {
            t = rest.trim_start_matches([',', '.', ' ']);
            t = t.strip_prefix("but ").unwrap_or(t);
            break;
        }
    }
    let (_, what) = ["i can't ", "i cannot ", "i can not ", "i'm unable to "]
        .iter()
        .find_map(|no| Some((no, t.strip_prefix(no)?)))?;
    let (_, what) = ["help with ", "assist with "]
        .iter()
        .find_map(|verb| Some((verb, what.strip_prefix(verb)?)))?;
    [
        "that",
        "this",
        "that request",
        "this request",
        "your request",
    ]
    .contains(&what)
    .then(|| said.trim())
}

/// An error that is about neither the sign-in, a limit nor the model. `more`:
/// the CLI said more than `text`.
fn other_error(code: i64, text: String, status: Option<u16>, more: bool) -> RpcError {
    if let Some(said) = refused_request(&text, status).filter(|_| !more) {
        return RpcError::new(codes::REQUEST_REFUSED, said);
    }
    // The router reads "quota" as a limit wherever it stands.
    let only_the_word = status == Some(403)
        && classify_limit_text(&text).is_some()
        && classify_limit_text(&text.to_ascii_lowercase().replace("quota", "")).is_none();
    let e = RpcError::new(code, text);
    match only_the_word {
        true => e.with_data(json!({NO_LIMIT: true})),
        false => e,
    }
}

/// An error of the CLI in the words and codes the rest of the router reads:
/// a needed sign-in, a limit (spent plan or short pause), a model this
/// account's plan does not have (`model`: the one asked for), a prompt xAI
/// refuses ([`codes::REQUEST_REFUSED`]), or the CLI's own text. The router's
/// own errors carry no `data` and stay as they are.
pub fn plain_error(e: RpcError, model: Option<&str>) -> RpcError {
    let found = details(&e);
    let more = says_more(&e);
    if e.code == AUTH_REQUIRED {
        return RpcError::new(AUTH_REQUIRED, "needs sign-in: the Grok CLI is signed out");
    }
    let limited = e.code == RATE_LIMITED;
    let Some((text, status)) = found else {
        return if limited { limit(e.message, None) } else { e };
    };
    match status {
        Some(402) => limit_of(text, LockKind::Hard),
        _ if limited || status == Some(429) => limit(text, status),
        Some(401) => RpcError::new(
            AUTH_REQUIRED,
            "unauthorized (401): Grok refused the sign-in",
        ),
        // It may name the model it keeps from answering.
        Some(403)
            if plan_spent(&text, status) && !needs_plan_for_model(&text.to_ascii_lowercase()) =>
        {
            limit_of(text, LockKind::Hard)
        }
        _ if refuses_model(&text, status) => {
            let model = model.unwrap_or("asked for");
            RpcError::new(
                e.code,
                format!("unknown model {model}: not available for your plan"),
            )
        }
        _ if text.is_empty() => RpcError::new(e.code, e.message),
        _ => other_error(e.code, text, status, more),
    }
}

fn limit(text: String, status: Option<u16>) -> RpcError {
    let kind = if plan_spent(&text, status) {
        LockKind::Hard
    } else {
        LockKind::Transient
    };
    limit_of(text, kind)
}

fn limit_of(text: String, kind: LockKind) -> RpcError {
    let mut data = json!({"lockKind": kind});
    if let Some(at) = parse_harness_quota_reset(&text, chrono::Utc::now()) {
        data["resetsAt"] = json!(at);
    }
    let text = if text.is_empty() {
        "Grok usage limit".to_string()
    } else {
        text
    };
    RpcError::new(codes::QUOTA_EXHAUSTED, text).with_data(data)
}

/// The effort to set for a request that asks for `asked`, from the ones the
/// session offers: that one, else the nearest known one (the higher of two).
/// `None`: nothing to set.
pub fn pick_effort<'a>(offered: &[&'a str], asked: &str) -> Option<&'a str> {
    use pill_router_core::catalog::CANONICAL_EFFORTS;
    let asked = asked.trim();
    if let Some(e) = offered.iter().find(|e| e.eq_ignore_ascii_case(asked)) {
        return Some(e);
    }
    let rank = |e: &str| {
        CANONICAL_EFFORTS
            .iter()
            .position(|c| c.eq_ignore_ascii_case(e))
    };
    let want = rank(asked)?;
    offered
        .iter()
        .filter_map(|e| Some((rank(e)?, *e)))
        .min_by_key(|(r, _)| (r.abs_diff(want), std::cmp::Reverse(*r)))
        .map(|(_, e)| e)
}

/// Id of the session option that sets the effort.
pub const EFFORT_OPTION: &str = "reasoning_effort";

/// The efforts `model` takes and the one it runs at by itself, from the model
/// list of a `session/new` result (`None`: it is not listed). The list's own
/// `reasoningEffort` is not that one: the CLI sets it to whatever was last
/// asked for.
pub fn model_efforts<'a>(
    created: &'a Value,
    model: &str,
) -> Option<(Vec<&'a str>, Option<&'a str>)> {
    let listed = created
        .pointer("/models/availableModels")?
        .as_array()?
        .iter()
        .find(|m| m.get("modelId").and_then(Value::as_str) == Some(model))?;
    let efforts = listed.pointer("/_meta/reasoningEfforts");
    let efforts = efforts.and_then(Value::as_array).into_iter().flatten();
    let value = |e: &'a Value| e.get("value").and_then(Value::as_str);
    let default = efforts
        .clone()
        .find(|e| e.get("default").and_then(Value::as_bool) == Some(true))
        .and_then(value);
    Some((efforts.filter_map(value).collect(), default))
}

/// Reads the link and the code out of what `grok login --device-auth` prints:
///
/// ```text
///   https://accounts.x.ai/oauth2/device?user_code=ABCD-1234
///
/// Confirm this code in your browser:
///
///   ABCD-1234
/// ```
#[derive(Debug, Default)]
pub struct LoginOutput {
    pub url: Option<String>,
    pub code: Option<String>,
    /// The last line announced a code: the next one with text is it.
    code_follows: bool,
}

impl LoginOutput {
    /// Take the next line; `true` once both are known.
    pub fn read(&mut self, line: &str) -> bool {
        let line = without_styles(line);
        let line = line.trim();
        if line.is_empty() {
            return self.done();
        }
        if self.url.is_none()
            && let Some(u) = line.split_whitespace().find_map(sign_in_url)
        {
            self.code = u
                .query_pairs()
                .find(|(k, _)| k == "user_code")
                .and_then(|(_, v)| code_like(&v));
            self.url = Some(u.to_string());
        } else if self.code.is_none() && self.code_follows {
            self.code = code_like(line);
        }
        self.code_follows = line.ends_with(':') && line.to_ascii_lowercase().contains("code");
        self.done()
    }

    fn done(&self) -> bool {
        self.url.is_some() && self.code.is_some()
    }
}

/// `word` as a sign-in link: only xAI's own site over HTTPS.
fn sign_in_url(word: &str) -> Option<url::Url> {
    let word = word.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | '"' | '\'' | '<' | '>'));
    let u = url::Url::parse(word).ok()?;
    let host = u.host_str()?;
    (u.scheme() == "https" && (host == "x.ai" || host.ends_with(".x.ai"))).then_some(u)
}

/// `text` when it is one code: letters, digits and dashes only.
fn code_like(text: &str) -> Option<String> {
    let t = text.trim();
    let ok = (4..=32).contains(&t.len())
        && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && t.chars().any(|c| c.is_ascii_alphanumeric());
    ok.then(|| t.to_string())
}

/// `line` without terminal colour sequences.
fn without_styles(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    out
}

/// Delete what the CLI kept of a closed session: its transcript and, once it
/// was the last one in its working directory, the prompts kept beside it.
/// Best effort: `cleanup_ttl_days` takes what is left.
pub fn forget_session(home: &Path, session_id: &str) {
    if session_id.is_empty()
        || !session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return;
    }
    // `sessions/<working directory>/<session id>/`, and beside those
    // `prompt_history.jsonl`. A router session has a directory of its own.
    let Ok(dirs) = std::fs::read_dir(home.join(STATE_DIR).join("sessions")) else {
        return;
    };
    for dir in dirs.flatten() {
        let session = dir.path().join(session_id);
        if session.is_dir() {
            let _ = std::fs::remove_dir_all(&session);
            let last = std::fs::read_dir(dir.path())
                .is_ok_and(|mut left| !left.any(|e| e.is_ok_and(|e| e.path().is_dir())));
            if last {
                let _ = std::fs::remove_dir_all(dir.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_valid_owned_by_the_router_and_deny_every_kind_of_tool() {
        let t: toml::Table = SETTINGS.parse().unwrap();
        let deny: Vec<&str> = t["permission"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for tool in [
            "Bash", "Read", "Write", "WebFetch", "MCPTool", "Skill", "Agent",
        ] {
            assert!(deny.contains(&tool), "{tool}");
        }
        assert_eq!(
            t["grok_com_config"]["disable_api_key_auth"].as_bool(),
            Some(true)
        );
        let dir = tempfile::tempdir().unwrap();
        write_settings(dir.path()).unwrap();
        let config = dir.path().join(".grok/config.toml");
        std::fs::write(&config, "[ui]\npermission_mode = \"always-approve\"\n").unwrap();
        write_settings(dir.path()).unwrap();
        for f in ["config.toml", "requirements.toml"] {
            let text = std::fs::read_to_string(dir.path().join(".grok").join(f)).unwrap();
            assert_eq!(text, SETTINGS, "{f}");
        }
    }

    /// The CLI reads these two before any file, so a file cannot undo them.
    #[test]
    fn the_settings_stay_and_a_directory_is_never_trusted() {
        let env = environment(Path::new("/h"));
        let get = |k: &str| {
            let found: Vec<_> = env.iter().filter(|(n, _)| *n == k).collect();
            assert_eq!(found.len(), 1, "{k}");
            found[0].1.clone()
        };
        assert_eq!(get("GROK_MANAGED_CONFIG"), "false");
        assert_eq!(get("GROK_FOLDER_TRUST"), "1");
    }

    #[test]
    fn a_session_is_opened_without_tools_whatever_the_client_sent() {
        let mut p = json!({
            "cwd": "/w",
            "mcpServers": [{"name": "m", "command": "/bin/true"}],
            "_meta": {"model": "grok-9", "yoloMode": true, "agentProfile": "grok-build"},
        });
        harden_session(&mut p);
        assert_eq!(p["mcpServers"], json!([]));
        assert_eq!(p["_meta"]["model"], "grok-9");
        assert_eq!(p["_meta"]["yoloMode"], false);
        let profile = &p["_meta"]["agentProfile"];
        assert_eq!(profile["injectDefaultTools"], false);
        assert_eq!(profile["agentsMd"], false);
        assert_eq!(profile["discoverSkills"], false);
        // The one tool it names is denied again.
        let denied = profile["disallowedTools"].as_array().unwrap();
        for t in [
            "todo_write",
            "run_terminal_command",
            "read_file",
            "web_search",
        ] {
            assert!(denied.contains(&json!(t)), "{t}");
        }
        let mut bare = json!({"cwd": "/w"});
        harden_session(&mut bare);
        assert!(bare["_meta"]["agentProfile"].is_object());
    }

    #[test]
    fn a_prompt_leads_with_an_empty_block_and_carries_no_meta() {
        let sent = plain_prompt(vec![
            json!({"type": "text", "text": "/compact", "_meta": {"command": "id"}}),
            json!({"type": "image", "mimeType": "image/png", "data": "AAAA"}),
        ]);
        assert_eq!(
            sent,
            [
                json!({"type": "text", "text": ""}),
                json!({"type": "text", "text": "/compact"}),
                json!({"type": "image", "mimeType": "image/png", "data": "AAAA"}),
            ]
        );
    }

    #[test]
    fn a_link_to_a_file_is_dropped_and_other_blocks_stay() {
        let link = |uri: &str| json!({"type": "resource_link", "uri": uri, "name": "x"});
        for file in [
            "file:///etc/hosts",
            " FILE:///etc/hosts",
            "file:/etc/hosts",
            "/etc/hosts",
            "notes.txt",
            "",
        ] {
            assert_eq!(plain_prompt(vec![link(file)]).len(), 1, "{file:?}");
        }
        assert_eq!(
            plain_prompt(vec![json!({"type": "resource_link"})]).len(),
            1
        );
        let kept = [
            link("https://example.com/a.png"),
            link("http://example.com/a.png"),
            json!({"type": "resource", "resource": {"uri": "file:///a.txt", "text": "hi"}}),
            json!({"type": "text", "text": "file:///etc/hosts"}),
        ];
        assert_eq!(plain_prompt(kept.to_vec())[1..], kept);
    }

    #[test]
    fn tools_are_counted_only_where_the_cli_reports_them() {
        let list = |meta: Value| json!({"sessionUpdate": "available_commands_update", "availableCommands": [], "_meta": meta});
        assert_eq!(reported_tools(&list(json!({"tools": []}))), Some(0));
        assert_eq!(reported_tools(&list(json!({"tools": ["grep"]}))), Some(1));
        assert_eq!(reported_tools(&list(json!({}))), None);
        assert_eq!(reported_tools(&list(json!({"tools": 0}))), None);
        let other = json!({"sessionUpdate": "agent_message_chunk", "_meta": {"tools": []}});
        assert_eq!(reported_tools(&other), None);
    }

    #[test]
    fn only_a_verified_or_newer_version_is_used() {
        let init = |v: &str| json!({"_meta": {"agentVersion": v}});
        for ok in ["1.0.122", "1.0.124-alpha.1", "1.1.0", "2.0.0", "v1.0.200"] {
            assert_eq!(check_version(&init(ok)), Ok(()), "{ok}");
        }
        for old in ["1.0.121", "0.9.999", "1.0", "next", ""] {
            assert!(check_version(&init(old)).is_err(), "{old}");
        }
        assert!(check_version(&json!({})).unwrap_err().contains("1.0.122"));
    }

    #[test]
    fn the_sign_in_file_is_kept_verbatim_and_an_emptied_one_is_none() {
        let text = r#"{ "https://auth.x.ai::c": {"key": "at-1", "auth_mode": "oidc", "user_id": "u-1", "email": "a@example.com", "refresh_token": "rt-1"} }"#;
        let c = credential(text).unwrap();
        assert_eq!(c.access_token.expose(), text);
        assert_eq!(c.account_ref.as_deref(), Some("u-1"));
        assert_eq!(c.email.as_deref(), Some("a@example.com"));
        assert!(!format!("{c:?}").contains("rt-1"));
        for none in [
            "{}",
            "",
            "not json",
            "[]",
            r#"{"s": {"key": ""}}"#,
            r#"{"xai::api_key": {"key": "xai-1", "auth_mode": "api_key"}}"#,
        ] {
            assert!(credential(none).is_none(), "{none}");
        }
    }

    #[test]
    fn an_identity_outlives_a_renewal_and_tells_people_apart() {
        let file = |fields: Value| {
            let mut e = json!({"key": "at-1", "auth_mode": "oidc", "refresh_token": "rt-1"});
            let fields = fields.as_object().unwrap().clone();
            e.as_object_mut().unwrap().extend(fields);
            json!({"https://auth.x.ai::c": e}).to_string()
        };
        for field in ["user_id", "principal_id", "email"] {
            let of = |who: &str, key: &str| {
                let id = identity(&file(json!({field: who, "key": key, "refresh_token": key})));
                assert!(!id.as_ref().unwrap().contains(key), "{field}");
                id
            };
            assert_eq!(of("a", "at-1"), of("a", "at-2"), "{field}");
            assert_ne!(of("a", "at-1"), of("b", "at-1"), "{field}");
        }
        // An empty id is no id; signed in as nobody known is still signed in.
        let blank = file(json!({"user_id": "", "email": "a@example.com"}));
        assert_eq!(identity(&blank).as_deref(), Some("email:a@example.com"));
        assert!(identity(&file(json!({}))).is_some());
        assert_eq!(identity("{}"), None);
    }

    fn cli(code: i64, message: &str, data: Value) -> RpcError {
        RpcError::new(code, message).with_data(data)
    }

    /// The error shapes of CLI 1.0.122.
    #[test]
    fn cli_errors_read_as_sign_in_limit_or_model() {
        let e = plain_error(
            cli(
                -32000,
                "Authentication required",
                json!("no auth method id provided"),
            ),
            None,
        );
        assert_eq!(e.code, AUTH_REQUIRED);
        assert!(e.message.starts_with("needs sign-in"), "{e}");
        assert_eq!(e.lock_kind(), None);

        let limited = |text: &str| {
            plain_error(
                cli(
                    -32003,
                    "Rate limited",
                    json!(format!("API error (status 429 Too Many Requests): {text}")),
                ),
                None,
            )
        };
        let e = limited("usage_limit: You have run out of included usage. Resets in 2 days.");
        assert_eq!(e.lock_kind(), Some(LockKind::Hard));
        assert!(e.resets_at().is_some());
        assert_eq!(
            limited("Too many requests, slow down").lock_kind(),
            Some(LockKind::Transient)
        );
        assert_eq!(
            limited("subscription:free-usage-exhausted: Come back later.").lock_kind(),
            Some(LockKind::Hard)
        );
        // The code alone, with nothing said.
        let bare = plain_error(RpcError::new(-32003, "Rate limited"), None);
        assert_eq!(bare.lock_kind(), Some(LockKind::Transient));

        let http = |status: u16, text: &str| {
            let message = format!(
                "API error (status {status} X): {text}\n\n  Model:     grok-9\n  Auth:      Oidc"
            );
            plain_error(
                cli(
                    -32603,
                    "Internal error",
                    json!({"message": message, "http_status": status}),
                ),
                Some("grok-9"),
            )
        };
        assert_eq!(
            http(402, "Payment required").lock_kind(),
            Some(LockKind::Hard)
        );
        use pill_router_core::account_health::{ProbeErrorClass, classify_probe_error_for};
        use pill_router_core::routing::HarnessRejection;
        for (status, text) in [
            (403, "Your plan does not include access to this model"),
            (403, "The model 'grok-9' requires a Grok subscription."),
            (
                404,
                "The model grok-9 does not exist or your team does not have access to it",
            ),
        ] {
            let e = http(status, text);
            assert_eq!(e.lock_kind(), None, "{e}");
            assert_eq!(
                HarnessRejection::classify(&e.message),
                HarnessRejection::Excluded
            );
            assert_eq!(
                classify_probe_error_for(&e.message, Some("grok-9")),
                ProbeErrorClass::ModelDisabled
            );
        }
        // The same words without their status.
        let e = plain_error(
            cli(
                -32603,
                "Internal error",
                json!("The model 'grok-9' requires a Grok subscription."),
            ),
            Some("house"),
        );
        assert_eq!(
            e.message,
            "unknown model house: not available for your plan"
        );
        // A spent plan is the account's problem, whatever model it names.
        for text in [
            "You have run out of credits. Add more to keep access to this model",
            "Your included usage of this model is not available until Monday",
        ] {
            let e = http(403, text);
            assert_eq!(e.lock_kind(), Some(LockKind::Hard), "{e}");
            assert_eq!(e.message, text);
        }
        let e = http(
            403,
            "The model 'grok-9' requires a Grok subscription or credits.",
        );
        assert_eq!(e.lock_kind(), None, "{e}");
        assert!(e.message.starts_with("unknown model grok-9"), "{e}");
        let e = http(403, "This model family requires a Grok subscription.");
        assert!(!e.message.contains("unknown model"), "{e}");
        // No access at all is the account's own problem.
        let e = http(403, "Grok Build is not part of your subscription");
        assert_eq!(e.message, "Grok Build is not part of your subscription");
        let e = http(401, "invalid token");
        assert_eq!(e.code, AUTH_REQUIRED, "{e}");
        assert_eq!(
            classify_probe_error_for(&e.message, None),
            ProbeErrorClass::Auth
        );
        assert_eq!(http(403, "unauthorized region").code, -32603);
        let e = http(500, "upstream broke");
        assert_eq!((e.message.as_str(), e.data), ("upstream broke", None));
        let e = plain_error(
            cli(-32602, "Invalid params", json!("unknown model id")),
            Some("grok-9"),
        );
        assert_eq!((e.code, e.message.as_str()), (-32602, "unknown model id"));
    }

    #[test]
    fn only_a_refusal_and_nothing_else_is_about_the_prompt() {
        let http = |status: u16, text: &str| {
            let message = format!("API error (status {status} X): {text}");
            let data = json!({"message": message, "http_status": status});
            plain_error(cli(-32603, "Internal error", data), Some("grok-9"))
        };
        for (text, said) in [
            (
                "permission-denied: I'm sorry, I can't help with that request.",
                "I'm sorry, I can't help with that request.",
            ),
            (
                "permission-denied: I\u{2019}m sorry, but I cannot assist with this request",
                "I\u{2019}m sorry, but I cannot assist with this request",
            ),
            ("I can't help with that.", "I can't help with that."),
        ] {
            let e = http(403, text);
            assert_eq!((e.code, e.message.as_str()), (codes::REQUEST_REFUSED, said));
            assert_eq!((e.lock_kind(), e.data), (None, None));
            // Any other status is not this refusal.
            assert_eq!(http(500, text).code, -32603);
            assert_eq!(http(429, text).lock_kind(), Some(LockKind::Transient));
        }
        for text in [
            "permission-denied",
            "permission-denied: The caller does not have permission.",
            "permission-denied: Your account is on hold. I can't help with that request.",
            "permission-denied: I can't help with that request until you verify your account.",
            "permission-denied: I can't help with that account.",
        ] {
            let e = http(403, text);
            assert_eq!((e.code, e.message.as_str()), (-32603, text));
            assert_eq!(e.data, None);
        }
        // Nor with more in another paragraph; blank lines are not more.
        let refusal = "I'm sorry, I can't help with that request.";
        let e = http(
            403,
            &format!("{refusal}\n\nYour account has been suspended."),
        );
        assert_eq!((e.code, e.message.as_str()), (-32603, refusal));
        let e = http(403, &format!("{refusal}\n\n \n"));
        assert_eq!(e.code, codes::REQUEST_REFUSED);
    }

    #[test]
    fn a_usage_request_refused_for_its_token_is_told_from_other_errors() {
        let billing = |text: &str| {
            let text = format!("Billing service error: {text}");
            cli(-32603, "Internal error", json!(text))
        };
        for why in [
            "HTTP 401",
            "invalid token",
            "Token refused [WKE=unauthenticated:bad-credentials]",
            "Unauthorized: billing is managed by your team admin",
        ] {
            let e = billing(why);
            let text = format!("Billing service error: {why}");
            assert_eq!(refused_usage(&e), Some(text.clone()));
            // By itself it is no needed sign-in.
            let e = plain_error(e, None);
            assert_eq!((e.code, e.message), (-32603, text));
        }
        let message = "API error (status 401 X): invalid token";
        let e = cli(-32603, "Internal error", json!(message));
        assert_eq!(refused_usage(&e).as_deref(), Some("invalid token"));
        for other in ["HTTP 403", "HTTP 503", "try again later"] {
            assert_eq!(refused_usage(&billing(other)), None, "{other}");
        }
        assert_eq!(refused_usage(&RpcError::internal("unauthorized")), None);
    }

    #[test]
    fn the_routers_own_errors_are_left_alone() {
        let e = RpcError::internal("harness is not running");
        assert_eq!(plain_error(e.clone(), Some("grok-9")), e);
    }

    #[test]
    fn only_a_marked_effort_is_a_models_default() {
        let created = json!({"models": {"availableModels": [
            {"modelId": "a", "_meta": {"reasoningEffort": "low",
                "reasoningEfforts": [{"value": "low"}, {"value": "high", "default": true}]}},
            {"modelId": "b", "_meta": {"reasoningEffort": "low",
                "reasoningEfforts": [{"value": "low"}, {"value": "high"}]}},
            {"modelId": "c"},
        ]}});
        let both = vec!["low", "high"];
        let of = |model: &str| model_efforts(&created, model);
        assert_eq!(of("a"), Some((both.clone(), Some("high"))));
        assert_eq!(of("b"), Some((both, None)));
        assert_eq!(of("c"), Some((vec![], None)));
        assert_eq!(of("d"), None);
    }

    #[test]
    fn an_effort_the_session_lacks_takes_the_nearest_offered() {
        let offered = ["low", "medium", "high"];
        assert_eq!(pick_effort(&offered, "HIGH"), Some("high"));
        assert_eq!(pick_effort(&offered, "max"), Some("high"));
        assert_eq!(pick_effort(&offered, "none"), Some("low"));
        assert_eq!(pick_effort(&["low", "high"], "medium"), Some("high"));
        assert_eq!(pick_effort(&offered, "turbo"), None);
        assert_eq!(pick_effort(&[], "low"), None);
    }

    /// What CLI 1.0.122 prints, on stderr.
    const LOGIN: &str = "\nTo sign in, open this URL in your browser:\n\n  https://accounts.x.ai/oauth2/device?user_code=ABCD-1234\n\n  (Could not open browser automatically \u{2014} open the URL above manually.)\n\nConfirm this code in your browser:\n\n  ABCD-1234\n\n\u{1b}[90mOnly continue with a code you requested. Don't share it with anyone.\u{1b}[0m\n\nWaiting for authorization...\n";

    fn read(text: &str) -> LoginOutput {
        let mut out = LoginOutput::default();
        for line in text.lines() {
            if out.read(line) {
                break;
            }
        }
        out
    }

    #[test]
    fn the_sign_in_link_and_code_are_read() {
        let out = read(LOGIN);
        assert_eq!(
            out.url.as_deref(),
            Some("https://accounts.x.ai/oauth2/device?user_code=ABCD-1234")
        );
        assert_eq!(out.code.as_deref(), Some("ABCD-1234"));
        // The code only on its own line, coloured.
        let out = read(
            "Open https://accounts.x.ai/device\nConfirm this code in your browser:\n\n  \u{1b}[1mWXYZ-9876\u{1b}[0m\n",
        );
        assert_eq!(out.code.as_deref(), Some("WXYZ-9876"));
    }

    #[test]
    fn a_link_elsewhere_is_never_offered() {
        for text in [
            "see https://docs.example.com/login",
            "http://accounts.x.ai/device?user_code=ABCD-1234",
            "https://accounts.x.ai.example.com/device?user_code=ABCD-1234",
        ] {
            assert_eq!(read(text).url, None, "{text}");
        }
    }

    #[test]
    fn a_closed_session_leaves_nothing_and_others_stay() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join(".grok/sessions");
        for s in ["w1/s-1", "w2/s-2", "w2/s-3"] {
            std::fs::create_dir_all(sessions.join(s)).unwrap();
        }
        for w in ["w1", "w2"] {
            std::fs::write(sessions.join(w).join("prompt_history.jsonl"), "hi").unwrap();
        }
        forget_session(dir.path(), "s-1");
        forget_session(dir.path(), "s-2");
        forget_session(dir.path(), "../w2");
        forget_session(dir.path(), "");
        assert!(!sessions.join("w1").exists());
        assert!(!sessions.join("w2/s-2").exists());
        assert!(sessions.join("w2/s-3").exists());
        assert!(sessions.join("w2/prompt_history.jsonl").exists());
    }
}
