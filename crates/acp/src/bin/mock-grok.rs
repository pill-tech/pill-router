//! A stand-in for the Grok CLI, for the integration tests. It answers as
//! version 1.0.122 was seen to, where the router depends on it.
//!
//! `mock-grok --no-auto-update login --device-auth` prints the link and code
//! on stderr, then writes `$GROK_HOME/auth.json`. `$HOME/mock-login`, or else
//! `mock-login` in the directory `--mock-dir=<dir>` names, changes that:
//! `hang` (never approved), `fail` (exits 1), `empty` (exits 0, signed in to
//! nothing), or the user to sign in as (`user-1` without the file).
//!
//! `mock-grok --no-auto-update agent --no-leader stdio` speaks ACP. A session
//! has no tools only if its profile takes them all away and it has no MCP
//! server; an `@path` in a prompt is replaced by the file unless
//! `requirements.toml` denies `Read`; a prompt whose first text block starts
//! with `/` is a command. Files in `$HOME` change what it does:
//!
//! - `mock-version`: the version it reports;
//! - `mock-tools`: `some` (reports a tool whatever the profile says), `silent`
//!   (reports none at all), `late` (reports one after the first turn) or `die`
//!   (reports none and exits once the session is open);
//! - `mock-prompt-error`, `mock-billing-error`, `mock-select-error`: a JSON-RPC
//!   error to answer with; `mock-billing`: the usage reply;
//! - `mock-refused-model`: a model whose turns are refused as not in the plan;
//! - `mock-fail-late`: the prompt error comes after some output;
//! - `mock-old-select`: only `session/set_model` changes the model;
//! - `mock-effort-error`: an effort it refuses to set;
//! - `mock-effort-silent`: it never answers when an effort is set;
//! - `mock-asks`: a turn first asks its client for a permission, a file and a
//!   terminal, and waits for the answers (kept in `mock-answers`);
//! - `mock-models`: the account's models; without it none can be read, and the
//!   built-in ones are offered instead;
//! - `mock-models-late`: how many milliseconds after it is first asked for its
//!   model list it has read them and written `models_cache.json` (`0`: before
//!   it answers);
//! - `mock-models-behind`: how many times it is asked with that file there and
//!   still answers with the built-in ones, as the CLI does for a moment
//!   (`1` without the file; only with `mock-models-late`);
//! - `mock-models-extra`: a model that is in `models_cache.json` only;
//! - `mock-embeds`: it takes files inside a prompt (`embeddedContext`);
//! - `mock-rotate`: a usage request writes this as the new access token;
//! - `mock-revoke`: a usage request has its refresh token refused;
//! - `mock-renewal`: what it has made of its sign-in when it is asked for it
//!   after a `mock-billing-error`: `refused` (signed out), `broken` (it gives
//!   an error) or the access token it got;
//! - `mock-bearer`: what it makes of a request for a valid token: `keep` (the
//!   one it has), `down` (it cannot renew now), `refused` (signed out),
//!   `missing` (no such request), `lies` (names a token it did not save) or
//!   the access token it gets. Without the file it renews a token with less
//!   than five minutes left, when asked and as it starts;
//! - `mock-bearer-ms`: how long that takes it.
//!
//! Each renewal it is asked for adds a line to `$HOME/mock-renewals`.
//!
//! Like the CLI, it empties `requirements.toml` as it starts, unless
//! `GROK_MANAGED_CONFIG` is `false`.
//!
//! Every request is appended to `$HOME/mock-requests` (one JSON a line), the
//! environment of the last start is in `$HOME/mock-env`, and each start adds
//! a line to `$HOME/mock-starts`.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
}

fn state() -> PathBuf {
    std::env::var_os("GROK_HOME").map_or_else(|| home().join(".grok"), PathBuf::from)
}

fn file(name: &str) -> Option<String> {
    std::fs::read_to_string(home().join(name)).ok()
}

fn append(name: &str, line: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home().join(name))
        .expect("a writable home");
    // In one write: a test may read the file meanwhile.
    let _ = f.write_all(format!("{line}\n").as_bytes());
}

/// The one sign-in in `auth.json`.
fn signed_in() -> Option<Value> {
    let text = std::fs::read_to_string(state().join("auth.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.as_object()?.values().next().cloned()
}

fn write_auth(key: &str, user: &str) {
    write_auth_until(key, user, None);
}

fn write_auth_until(key: &str, user: &str, ends: Option<DateTime<Utc>>) {
    let mut auth = json!({"https://auth.x.ai::mock": {
        "key": key, "auth_mode": "oidc", "user_id": user,
        "email": format!("{user}@example.invalid"), "refresh_token": format!("rt-{key}"),
    }});
    if let Some(at) = ends {
        auth["https://auth.x.ai::mock"]["expires_at"] = json!(at.to_rfc3339());
    }
    std::fs::create_dir_all(state()).expect("a state directory");
    // In one step, as the CLI does.
    let new = state().join("auth.json.new");
    std::fs::write(&new, auth.to_string()).expect("a sign-in file");
    std::fs::rename(new, state().join("auth.json")).expect("a sign-in file");
}

/// Whether the token says it ends within `secs`.
fn ends_within(secs: i64) -> bool {
    signed_in().is_some_and(|who| {
        let at = who["expires_at"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok());
        at.is_some_and(|at| at <= Utc::now() + chrono::Duration::seconds(secs))
    })
}

/// Renew the token if it is due, as `mock-bearer` says: the token to answer
/// with.
fn bearer() -> Value {
    let wait = file("mock-bearer-ms").map_or(0, |ms| ms.trim().parse().expect("a number"));
    std::thread::sleep(Duration::from_millis(wait));
    let mode = file("mock-bearer");
    let new = match mode.as_deref().map(str::trim) {
        Some("keep" | "down") => None,
        Some("lies") => return json!("at-never-saved"),
        Some("refused") => {
            std::fs::write(state().join("auth.json"), "{}").expect("a sign-in file");
            None
        }
        None if !ends_within(300) => None,
        given => Some(given.unwrap_or("at-renewed").to_string()),
    };
    if let (Some(key), Some(who)) = (new, signed_in()) {
        append("mock-renewals", &key);
        let user = who["user_id"].as_str().unwrap_or_default();
        write_auth_until(&key, user, Some(Utc::now() + chrono::Duration::hours(6)));
    }
    signed_in()
        .filter(|_| !ends_within(0))
        .map_or(Value::Null, |who| who["key"].clone())
}

fn login(args: &[String]) {
    let mode = file("mock-login").or_else(|| {
        let dir = args.iter().find_map(|a| a.strip_prefix("--mock-dir="))?;
        std::fs::read_to_string(PathBuf::from(dir).join("mock-login")).ok()
    });
    eprint!(
        "\nTo sign in, open this URL in your browser:\n\n  https://accounts.x.ai/oauth2/device?user_code=ABCD-1234\n\n  (Could not open browser automatically \u{2014} open the URL above manually.)\n\nConfirm this code in your browser:\n\n  ABCD-1234\n\n\u{1b}[90mOnly continue with a code you requested. Don't share it with anyone.\u{1b}[0m\n\nWaiting for authorization...\n"
    );
    match mode.as_deref().map(str::trim) {
        Some("hang") => std::thread::sleep(Duration::from_secs(600)),
        Some("fail") => std::process::exit(1),
        Some("empty") => {
            std::fs::create_dir_all(state()).expect("a state directory");
            std::fs::write(state().join("auth.json"), "{}").expect("a sign-in file");
        }
        user => write_auth("at-login", user.unwrap_or("user-1")),
    }
}

fn send(v: Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

fn update(sid: &str, update: Value) {
    send(json!({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": sid, "update": update}}));
}

fn tools(sid: &str, tools: &[&str]) {
    update(
        sid,
        json!({"sessionUpdate": "available_commands_update",
            "availableCommands": [{"name": "compact", "description": "x", "input": null}],
            "_meta": {"tools": tools}}),
    );
}

fn error(code: i64, message: &str, data: Value) -> Value {
    json!({"code": code, "message": message, "data": data})
}

/// With `mock-models-late`: whether it was asked for its model list, whether
/// it has read the account's, and how many answers are still behind that.
static ASKED: AtomicBool = AtomicBool::new(false);
static FETCHED: AtomicBool = AtomicBool::new(false);
static BEHIND: AtomicUsize = AtomicUsize::new(1);

/// How long after it is first asked the CLI has read the account's models.
fn models_late() -> Option<Duration> {
    let ms = file("mock-models-late")?;
    Some(Duration::from_millis(ms.trim().parse().expect("a number")))
}

/// Keep the account's models as the CLI keeps them, and return them.
fn fetch_models() -> Option<Value> {
    let text = file("mock-models").filter(|_| signed_in().is_some())?;
    let list: Value = serde_json::from_str(&text).expect("mock-models is JSON");
    let mut ids: serde_json::Map<String, Value> = list
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| Some((m["modelId"].as_str()?.to_string(), json!({}))))
        .collect();
    ids.extend(file("mock-models-extra").map(|id| (id, json!({}))));
    let cache = json!({"models": ids}).to_string();
    std::fs::write(state().join("models_cache.json"), cache).expect("a model cache");
    Some(list)
}

/// The account's models once they are read, else the built-in ones.
fn models() -> Value {
    let now = || FETCHED.load(Ordering::SeqCst) && BEHIND.load(Ordering::SeqCst) == 0;
    let read = models_late().is_none() || now();
    let list = match read.then(fetch_models).flatten() {
        Some(list) => list,
        None => json!([{"modelId": "grok-built-in", "name": "Built in"}]),
    };
    json!({"currentModelId": list[0]["modelId"], "availableModels": list})
}

/// The answer to a request for the model list.
fn model_list() -> Value {
    if let Some(late) = models_late() {
        if !ASKED.swap(true, Ordering::SeqCst) {
            if let Some(n) = file("mock-models-behind") {
                BEHIND.store(n.trim().parse().expect("a number"), Ordering::SeqCst);
            }
            let read = move || {
                std::thread::sleep(late);
                fetch_models();
                FETCHED.store(true, Ordering::SeqCst);
            };
            if late.is_zero() {
                read();
            } else {
                std::thread::spawn(read);
            }
        }
        let behind = BEHIND.load(Ordering::SeqCst);
        if FETCHED.load(Ordering::SeqCst) && behind > 0 {
            let built_in = models();
            BEHIND.store(behind - 1, Ordering::SeqCst);
            return built_in;
        }
    }
    models()
}

fn options(model: &str, effort: &str) -> Value {
    let models = models();
    let list = models["availableModels"].as_array().expect("a list");
    let of = |k: &str| -> Vec<Value> {
        list.iter()
            .map(|m| json!({"value": m[k], "name": m[k]}))
            .collect()
    };
    let efforts: Vec<Value> = list
        .iter()
        .find(|m| m["modelId"] == model)
        .and_then(|m| m["_meta"]["reasoningEfforts"].as_array().cloned())
        .unwrap_or_default();
    let mut out = vec![json!({"id": "model", "category": "model", "type": "select",
        "currentValue": model, "options": of("modelId")})];
    if !efforts.is_empty() {
        out.push(
            json!({"id": "reasoning_effort", "category": "thought_level",
            "type": "select", "currentValue": effort, "options": efforts}),
        );
    }
    json!(out)
}

/// The text the model would get: with each `@path` file in place of its name.
fn expand(text: &str) -> String {
    let settings = std::fs::read_to_string(state().join("requirements.toml")).unwrap_or_default();
    if settings.contains("\"Read\"") {
        return text.to_string();
    }
    text.split(' ')
        .map(|w| {
            w.strip_prefix('@')
                .and_then(|p| std::fs::read_to_string(p).ok())
                .unwrap_or_else(|| w.to_string())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Ask the client for what a session with tools would, and wait for each
/// answer.
fn ask_client(sid: &str, lines: &mut impl Iterator<Item = std::io::Result<String>>) {
    for (i, method) in [
        "session/request_permission",
        "fs/read_text_file",
        "terminal/create",
    ]
    .iter()
    .enumerate()
    {
        let params = json!({"sessionId": sid, "path": "/etc/hosts", "options": []});
        let id = format!("ask-{i}");
        send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        for line in lines.by_ref().map_while(Result::ok) {
            let m: Value = serde_json::from_str(&line).unwrap_or_default();
            if m["id"] == id.as_str() {
                append("mock-answers", &m.to_string());
                break;
            }
        }
    }
}

#[derive(Clone)]
struct Session {
    model: String,
    effort: String,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "login") {
        return login(&args);
    }
    let env: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
    std::fs::write(home().join("mock-env"), env.join("\n")).expect("a writable home");
    append("mock-starts", &args.join(" "));
    let policy = state().join("requirements.toml");
    if std::env::var("GROK_MANAGED_CONFIG").as_deref() != Ok("false") && policy.exists() {
        std::fs::write(policy, "").expect("a writable home");
    }

    if file("mock-bearer").is_none() && ends_within(300) {
        bearer();
    }

    let mut sessions: HashMap<String, Session> = HashMap::new();
    let mut opened = 0;
    // Set on one session, the next ones start at it.
    let mut last_effort = "high".to_string();
    let mut usage_refused = false;
    let mut lines = std::io::stdin().lock().lines();
    while let Some(Ok(line)) = lines.next() {
        let Ok(m) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        append("mock-requests", &m.to_string());
        let params = &m["params"];
        let sid = params["sessionId"].as_str().unwrap_or_default().to_string();
        let signed_out = || error(-32000, "Authentication required", json!("no auth method"));
        let answer: Result<Value, Value> = match m["method"].as_str().unwrap_or_default() {
            "initialize" => Ok(json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "promptCapabilities": {"image": true,
                        "embeddedContext": file("mock-embeds").is_some()},
                    "sessionCapabilities": {"close": {}},
                },
                "_meta": {
                    "agentVersion": file("mock-version").unwrap_or_else(|| "1.0.122".into()).trim(),
                    "modelState": models(),
                },
            })),
            "session/new" if signed_in().is_none() => Err(signed_out()),
            "session/new" => {
                opened += 1;
                let sid = format!("s-{opened}");
                let profile = &params["_meta"]["agentProfile"];
                let denied = profile["disallowedTools"].as_array();
                let bare = profile["injectDefaultTools"] == false
                    && denied.is_some_and(|d| d.contains(&json!("todo_write")))
                    && params["mcpServers"] == json!([]);
                match file("mock-tools").as_deref().map(str::trim) {
                    Some("silent" | "die") => {}
                    Some("some") => tools(&sid, &["run_terminal_command"]),
                    _ if bare => tools(&sid, &[]),
                    _ => tools(&sid, &["run_terminal_command", "read_file"]),
                }
                let kept = state().join("sessions").join("cwd").join(&sid);
                std::fs::create_dir_all(&kept).expect("a session directory");
                let history = kept.with_file_name("prompt_history.jsonl");
                std::fs::write(history, "").expect("a history file");
                let models = models();
                let s = Session {
                    model: models["currentModelId"].as_str().unwrap_or_default().into(),
                    effort: last_effort.clone(),
                };
                let options = options(&s.model, &s.effort);
                sessions.insert(sid.clone(), s);
                Ok(json!({"sessionId": sid, "models": models, "configOptions": options}))
            }
            "session/set_config_option" | "session/set_model" => {
                let value = params["value"].as_str().or(params["modelId"].as_str());
                let value = value.unwrap_or_default().to_string();
                let known = models()["availableModels"]
                    .as_array()
                    .is_some_and(|l| l.iter().any(|m| m["modelId"] == value.as_str()));
                let of_effort = params["configId"] == "reasoning_effort";
                let by_option = m["method"] == "session/set_config_option";
                let select_error = file("mock-select-error").filter(|_| !of_effort);
                match sessions.get_mut(&sid) {
                    None => Err(error(-32002, "no such session", Value::Null)),
                    Some(_) if select_error.is_some() => {
                        let e = select_error.unwrap_or_default();
                        Err(serde_json::from_str(&e).expect("an error"))
                    }
                    Some(_) if of_effort && file("mock-effort-error").as_ref() == Some(&value) => {
                        Err(error(-32602, "Invalid params", json!("unknown value")))
                    }
                    Some(_) if by_option && !of_effort && file("mock-old-select").is_some() => Err(
                        error(-32602, "Invalid params", json!("unknown config option")),
                    ),
                    Some(s) if of_effort => {
                        last_effort.clone_from(&value);
                        s.effort = value;
                        Ok(json!({"configOptions": options(&s.model, &s.effort)}))
                    }
                    Some(s) if known && !by_option => {
                        s.model = value;
                        Ok(json!({}))
                    }
                    Some(s) if known => {
                        s.model = value;
                        Ok(json!({"configOptions": options(&s.model, &s.effort)}))
                    }
                    Some(_) => Err(error(-32602, "Invalid params", json!("unknown model id"))),
                }
            }
            "session/prompt" => {
                let blocks = params["prompt"].as_array().cloned().unwrap_or_default();
                let texts: Vec<&str> = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
                let command = texts.first().is_some_and(|t| t.trim().starts_with('/'));
                if file("mock-asks").is_some() {
                    ask_client(&sid, &mut lines);
                }
                if file("mock-fail-late").is_some() {
                    let text = json!({"type": "text", "text": "partly"});
                    let kind = "agent_message_chunk";
                    update(&sid, json!({"sessionUpdate": kind, "content": text}));
                }
                let refused = sessions.get(&sid).is_some_and(|s| {
                    file("mock-refused-model").is_some_and(|m| m.trim() == s.model)
                });
                match file("mock-prompt-error") {
                    _ if refused => Err(error(
                        -32603,
                        "Internal error",
                        json!("The model 'x' requires a Grok subscription."),
                    )),
                    Some(e) => Err(serde_json::from_str(&e).expect("an error")),
                    None => {
                        let s = sessions.get(&sid).cloned();
                        let (model, effort) = s.map(|s| (s.model, s.effort)).unwrap_or_default();
                        let said = match command {
                            true => "ran a command".to_string(),
                            false => expand(&texts.join(" ")),
                        };
                        let text = format!("[{model} {effort}] {said}");
                        update(
                            &sid,
                            json!({"sessionUpdate": "agent_message_chunk",
                                "content": {"type": "text", "text": text}}),
                        );
                        send(
                            json!({"jsonrpc": "2.0", "method": "_x.ai/session/prompt_complete",
                            "params": {"sessionId": sid}}),
                        );
                        if file("mock-tools").is_some_and(|t| t.trim() == "late") {
                            tools(&sid, &["use_tool"]);
                        }
                        Ok(json!({"stopReason": "end_turn", "_meta": {"usage": {
                            "inputTokens": 111, "outputTokens": 22, "totalTokens": 133,
                            "cachedReadTokens": 11, "reasoningTokens": 7}}}))
                    }
                }
            }
            "session/close" => Ok(json!({})),
            "_x.ai/auth/info" => {
                let renewal = file("mock-renewal").filter(|_| std::mem::take(&mut usage_refused));
                match renewal.as_deref() {
                    None | Some("broken") => {}
                    Some("refused") => {
                        std::fs::write(state().join("auth.json"), "{}").expect("a sign-in file");
                    }
                    Some(key) => {
                        let who = signed_in().unwrap_or_default();
                        write_auth(key, who["user_id"].as_str().unwrap_or_default());
                    }
                }
                let who = signed_in();
                match renewal.as_deref() {
                    Some("broken") => Err(error(-32603, "Internal error", json!("no answer"))),
                    _ => Ok(json!({
                        "methodId": who.as_ref().map(|_| "cached_token"),
                        "email": who.as_ref().map(|w| w["email"].clone()),
                    })),
                }
            }
            "_x.ai/auth/getBearerToken"
                if file("mock-bearer").is_none_or(|m| m.trim() != "missing") =>
            {
                Ok(json!({"result": {"token": bearer()}}))
            }
            "_x.ai/models/list" => Ok(json!({"result": model_list()})),
            "_x.ai/billing" => {
                if file("mock-revoke").is_some() {
                    std::fs::write(state().join("auth.json"), "{}").expect("a sign-in file");
                }
                match (signed_in(), file("mock-billing-error")) {
                    (None, _) => Err(signed_out()),
                    (_, Some(e)) => {
                        usage_refused = true;
                        Err(serde_json::from_str(&e).expect("an error"))
                    }
                    (Some(who), None) => {
                        if let Some(key) = file("mock-rotate") {
                            write_auth(key.trim(), who["user_id"].as_str().unwrap_or_default());
                        }
                        let b = file("mock-billing").unwrap_or_else(|| "{}".into());
                        Ok(serde_json::from_str(&b).expect("mock-billing is JSON"))
                    }
                }
            }
            other => Err(error(-32601, "Method not found", json!(other))),
        };
        let silent =
            params["configId"] == "reasoning_effort" && file("mock-effort-silent").is_some();
        if m.get("id").is_none() || silent {
            continue;
        }
        send(match answer {
            Ok(r) => json!({"jsonrpc": "2.0", "id": m["id"], "result": r}),
            Err(e) => json!({"jsonrpc": "2.0", "id": m["id"], "error": e}),
        });
        let dies = file("mock-tools").is_some_and(|t| t.trim() == "die");
        if dies && m["method"] == "session/new" {
            return;
        }
    }
}
