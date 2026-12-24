//! TEST FIXTURE — a scripted ACP harness used by pill-router's integration tests.
//!
//! It is not a real agent. It speaks ACP (ndjson JSON-RPC) over stdio and reads
//! its behaviour from `$HOME/mock-mode` on every prompt:
//!
//! - `ok` (default): streams `echo: <prompt text>` and `home: $HOME`, then `end_turn`.
//! - `quota`: fails `session/prompt` with a usage-limit error before any output.
//! - `quota_new`: fails `session/new` with a usage-limit error.
//! - `quota_long`: fails `session/prompt` with a usage-limit error whose
//!   message is over 1000 characters and names an email address
//!   (`someone@example.com`) and a link whose query holds `SECRETQUERY`
//!   (scrubbing tests).
//! - `quota_text`: reports the usage limit as the first assistant message chunk.
//! - `quota_after_output`: streams `partial`, then fails with a usage-limit error.
//! - `slow`: like `ok`, with a delay before each chunk (150 ms, or as many
//!   milliseconds as `$HOME/mock-slow-ms` says).
//! - `burst`: streams the chunks `b0`, `b1`, ... at once (as many as
//!   `$HOME/mock-burst-count` says, default 100), then `end_turn`.
//! - `flood`: streams `$HOME/mock-burst-count` chunks (default 100) at once,
//!   each its number in six digits, a space and `x` as many times as
//!   `$HOME/mock-burst-size` says (default 40), then `end_turn`. With
//!   `$HOME/mock-flood-ask` it also asks the client
//!   `session/request_permission` before the chunks (`first`), after them
//!   (`last`) or both (`both`), waits for each answer once all is sent, and
//!   streams the outcomes like `permission`. With `$HOME/mock-flood-exit`
//!   the harness process exits after the chunks instead; with
//!   `$HOME/mock-flood-hang` it then goes on like `hang`.
//! - `permission`: asks the client `session/request_permission` and echoes the outcome.
//! - `hang`: answers `session/prompt` only when the turn is cancelled
//!   (`session/cancel`), with `stopReason: cancelled` (timeout tests).
//! - `quota_error_update`: reports a limit as a `sessionUpdate: "error"` frame
//!   before any output, then ends the turn.
//! - `antigravity_quota_banner`: reports the limit the way Antigravity's ACP
//!   server does, as a single "Usage Limit Reached" assistant message chunk,
//!   then ends the turn normally.
//! - `antigravity_quota_banner_after_output`: streams `partial answer`, then
//!   the same banner chunk, then ends the turn normally.
//! - `antigravity_quota_banner_split`: sends the banner title and body as two
//!   separate chunks (not what Antigravity does), then ends the turn.
//! - `antigravity_validation_banner`: asks for Google account verification
//!   the way Antigravity's ACP server does, as a single "Verify your account
//!   to continue." assistant message chunk carrying a sign-in link (whose
//!   `plt=` token is `MOCKPLTSECRET`), then ends the turn normally.
//! - `antigravity_validation_banner_after_output`: streams `partial answer`,
//!   then the same verification chunk, then ends the turn normally.
//! - `antigravity_tos_ban_banner`: says the account is disabled for a Terms
//!   of Service violation the way Antigravity's ACP server does, as a single
//!   "This service has been disabled in this account..." assistant message
//!   chunk ending in a "Submit Appeal:" link, then ends the turn normally.
//! - `tool_image`: an image tool's output: `tool_call` and `tool_call_update`
//!   carrying one image (`TOOL_IMAGE`), the same image under a second
//!   `toolCallId` and again as an assistant image chunk, then the text chunk
//!   `image ready`, then `end_turn`.
//! - `fast_mode_off`: like `ok`, after first turning fast mode off the way
//!   `claude-agent-acp` does when Claude Code refuses it: a "Fast mode
//!   turned off" notice (a `notice` update when the client's `initialize`
//!   declared `clientCapabilities.session.notices`, else its transcript
//!   line as an assistant message chunk), then a `config_option_update`
//!   with every `speed` option off (`false`, or `"off"`).
//! - `fast_mode_off_after_output`: like `ok`, turning fast mode off the
//!   same way after its output (a refusal a turn's result reports).
//! - `codex_warning`: like `ok`, after first sending a warning the way
//!   `codex-acp` does: a `notice` (title `Warning: model metadata not
//!   found`) when the client declared notices, else the line as assistant
//!   text.
//! - `notice_then_quota`: sends the "Fast mode turned off" notice (as
//!   `fast_mode_off` does, without the option update), then fails the
//!   prompt with a usage-limit error before any output.
//!
//! The banners reset "in 3 days, 59 minutes" unless `$HOME/mock-banner-reset`
//! names another duration (e.g. `45 minutes`). Usage-limit errors carry
//! `resetsAt` 2030-01-01 unless `$HOME/mock-quota-resets-at` names another.
//!
//! The outcome of every permission request is also appended to
//! `$HOME/mock-permission-outcomes` (`turn-cancelled` when `session/cancel`
//! ended the turn before an answer came).
//!
//! Prompt-text markers (any mode that streams normally):
//! - `__permission__`: sends `session/request_permission` to the client and only
//!   finishes the turn after an answer, replying `permission:<outcome>`
//!   (`optionId` when selected, else the outcome kind, or `error`).
//! - `__echo_model__`: the reply includes `model=<model from session/new>` (or `model=none`).
//! - `__echo_cwd__`: the reply includes `cwd=<cwd from session/new>`.
//! - `__echo_blocks__`: the reply includes `blocks=<type[:mimeType],...>`, one
//!   entry per prompt content block (a `resource`'s inner `mimeType`).
//!
//! `session/set_model` switches the session's model (echoed by `__echo_model__`);
//! a `modelId` starting with `bad-` is rejected with an invalid-params error,
//! one starting with `noauth-` with Antigravity's "Model '<id>' is not
//! available for the current authentication method." (`-32603`).
//! A turn on a session whose model starts with `ghost-` fails before any
//! output with an error naming that model as not found; one starting with
//! `flaky-` fails with `internal failure` (naming no model), one starting
//! with `noauth-` with the same authentication-method error. With
//! `$HOME/mock-new-noauth` present, `session/new` asked for a model starting
//! with `noauth-` is refused with that error too (no session is made).
//! A `session/new` naming no model opens on the model in
//! `$HOME/mock-default-model` when that file exists (the harness default).
//! `mock-set-model-error` makes it fail instead: a JSON-RPC error code,
//! `quota` for a usage-limit error, `exit` to exit the harness process, or
//! `hang` to never answer.
//!
//! Handshake files in `$HOME`: `mock-auth-methods` (JSON array) is returned as
//! `authMethods` from `initialize`, and `authenticate` records its `methodId`
//! in `mock-authenticated` (plus, when an Antigravity `acp_token.json` exists,
//! its `token` in `mock-auth-token`). `mock-modes` (JSON array of mode ids) is advertised
//! as `modes.availableModes` from `session/new`, and `session/set_mode` records
//! its `modeId` in `mock-set-mode`. `mock-config-options` (JSON array) is
//! returned verbatim as `configOptions` from `session/new` (or the file
//! named by `--mock-config-options <file>`, for a probe's throwaway home;
//! `--mock-config-options-by-model <file>`, a JSON object of model id to
//! `configOptions` array, answers a switch of the model option to that
//! model before `mock-config-options-after-model` is tried),
//! and `mock-session-models` (a JSON object) verbatim as its `models`;
//! `session/set_config_option` appends `<configId>=<value>` lines to
//! `mock-set-config-option`, switches the session's model when the option is
//! the model option (`category`/`id` `model`), answers any other option
//! with its `currentValue` set to the value, and rejects values starting
//! with `bad-` (on a `speed` category option, also every value while
//! `mock-speed-refuse` exists; `mock-speed-ignore` answers without changing
//! it, `mock-speed-exit` exits without answering, and `mock-speed-answer`
//! (JSON array) is the answer's `configOptions`, as the routed model's).
//! On the model option, `mock-set-config-option-error` (a JSON-RPC
//! error code) makes it fail with that code instead, and
//! `mock-config-options-after-model` (JSON array) is returned as the
//! result's `configOptions` in place of `mock-config-options`. Every request
//! method is appended to `mock-methods.log` (and to the file named by
//! `--mock-methods-log <file>`), each line in one write, so servers sharing
//! the file never interleave their lines.
//!
//! While `mock-hold` holds the name of a method, a request for it is held:
//! logged, then dealt with (its mode read) only once the file is gone (or
//! after two minutes).
//!
//! The params of every `session/new` and the `prompt` of every
//! `session/prompt` are appended to `mock-session-new.jsonl` and
//! `mock-prompts.jsonl`, one JSON value per line.
//!
//! `initialize` writes the client's `clientCapabilities` to
//! `mock-client-capabilities`.
//!
//! `mock-prompt-caps` (a JSON object) is advertised verbatim as
//! `agentCapabilities.promptCapabilities` from `initialize` (none without it).
//!
//! `initialize` advertises `agentCapabilities.sessionCapabilities.close`
//! unless `mock-close-unsupported` exists (a harness without it, which also
//! answers it with `-32601`). `session/close` ends a session: its id is
//! appended to `mock-closed-sessions` and `{}` returned (an unknown id fails
//! with `-32002`). `mock-close-method-not-found` makes it fail with `-32601`
//! although advertised, `mock-close-error` with `-32603`, and
//! `mock-close-hang` leaves it unanswered; in all of these the session stays
//! open. `mock-new-hang` leaves `session/new` unanswered (after starting its
//! worker, see below). With `mock-spawn-child`, every `session/new` starts a
//! real `sleep 60` worker process (its pid appended to `mock-child-pids`), the
//! way `claude-agent-acp` starts one `claude` process per session; a
//! successful `session/close` kills and reaps it.
//!
//! Subcommands: `login [args]` (records its arguments in `$HOME/mock-login-args`,
//! prints a verification URL + user code, writes
//! `$HOME/.muse/credentials.json`, exits 0), `usage [--json]` (prints usage
//! from `$HOME/mock-usage.json` or a default), `ag-status` (prints Antigravity
//! quota JSON from `$HOME/mock-ag.json` or a default; exits 3 with
//! `VALIDATION_REQUIRED` on stderr when `$HOME/mock-ag-blocked` exists) and
//! `env` (prints its environment, for isolation tests).
//!
//! Antigravity probe flags: with `--debug` and `--mock-ag-debug <file>`, the
//! file's contents are written to stderr when `session/new` arrives (the
//! server's debug log). If they contain `Launching browser login flow`,
//! `session/new` is never answered (the server waits for a browser login);
//! the same for `__hang__` (a server that never finishes starting).
//! `--mock-ag-hold <file>` holds `session/new` until that file exists (a
//! server a test releases on its own signal, not after a set time; given up
//! after two minutes so a forgotten hold never leaks a process).
//! `--mock-ag-delay-ms <n>` waits that long on `session/new` before writing
//! the debug log and answering (a slow server). The hold and the delay both
//! come after the methods-log line, which is written when the request
//! arrives: tests count `session/new` there as the signal that a probe holds
//! its slot.
//! `--mock-switch-delay-ms <n>` waits that long
//! before answering each `session/set_config_option` on the model option (a
//! slow model switch). `--mock-ag-pidfile <file>` writes the
//! process id there at start-up, and `--mock-ag-env <file>` writes `TMPDIR`
//! and `HOME` there (one `KEY=value` per line), plus `TOKEN` (the access token
//! of its `acp_token.json`). `--mock-ag-litter` writes a
//! uniquely named file and a directory into `$TMPDIR` at start-up and never
//! removes them (like the real server, which is killed before it cleans up);
//! with `--mock-ag-env`, the file's path is added as `LITTER=`.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
}

fn mode() -> String {
    std::fs::read_to_string(home().join("mock-mode"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "ok".into())
}

/// Antigravity's account-verification banner (with a fake sign-in token).
const VALIDATION_BANNER: &str = "Verify your account to continue.\n\nVerify your account: https://accounts.google.com/v3/signin/continue?plt=MOCKPLTSECRET&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini";

/// Antigravity's notice for an account disabled for a Terms of Service
/// violation, word for word (the turn then ends normally).
const TOS_BAN_BANNER: &str = "This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product.\n\nSubmit Appeal: https://antigravity.google.com/appeal";

/// Antigravity's quota banner, resetting after `mock-banner-reset` (if set).
fn banner() -> String {
    let reset = std::fs::read_to_string(home().join("mock-banner-reset"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "3 days, 59 minutes".into());
    format!(
        "Usage Limit Reached\n\nYou have reached your current quota for this period. Your limit will reset in {reset}."
    )
}

/// `--mock-config-options <file>`: read the `configOptions` from this file
/// instead of `$HOME/mock-config-options` (a probe runs in a throwaway home).
static CONFIG_OPTIONS_FILE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn config_options() -> Option<Value> {
    let path = CONFIG_OPTIONS_FILE
        .get()
        .cloned()
        .unwrap_or_else(|| home().join("mock-config-options"));
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(Value::is_array)
}

/// Antigravity's refusal of a model the sign-in method does not offer.
fn noauth_message(model: &str) -> String {
    format!("Model '{model}' is not available for the current authentication method.")
}

fn flag_file(name: &str) -> bool {
    home().join(name).exists()
}

fn append_line(name: &str, line: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home().join(name))
    {
        // One write per line: servers appending to the same file at once
        // never interleave their lines.
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
}

/// A per-session worker process (see `mock-spawn-child`), in the harness's
/// own process group so stopping the harness ends it too.
fn spawn_worker() -> Option<Child> {
    let child = Command::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    append_line("mock-child-pids", &child.id().to_string());
    Some(child)
}

fn send(out: &mut impl Write, v: Value) {
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

fn chunk(out: &mut impl Write, sid: &str, text: &str) {
    send(
        out,
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": sid,
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}
        }}),
    );
}

/// The trimmed text of a file in the home, if it exists.
fn home_text(name: &str) -> Option<String> {
    let text = std::fs::read_to_string(home().join(name)).ok()?;
    Some(text.trim().to_string())
}

fn home_number(name: &str, default: usize) -> usize {
    home_text(name)
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn ask_permission(out: &mut impl Write, sid: &str, id: i64) {
    send(
        out,
        json!({"jsonrpc": "2.0", "id": id, "method": "session/request_permission", "params": {
            "sessionId": sid,
            "toolCall": {"toolCallId": "t1", "title": "write file"},
            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}]
        }}),
    );
}

/// Wait for the client's answer to permission request `id`, or for the turn
/// to be cancelled.
fn await_permission(lines: &mut impl Iterator<Item = std::io::Result<String>>, id: i64) -> String {
    let mut outcome = String::from("none");
    while let Some(Ok(l)) = lines.next() {
        let Ok(r) = serde_json::from_str::<Value>(&l) else {
            continue;
        };
        if r.get("method") == Some(&json!("session/cancel")) {
            outcome = "turn-cancelled".into();
            break;
        }
        if r.get("id") == Some(&json!(id)) && r.get("method").is_none() {
            outcome = r
                .pointer("/result/outcome/optionId")
                .or_else(|| r.pointer("/result/outcome/outcome"))
                .and_then(Value::as_str)
                .unwrap_or("error")
                .to_string();
            break;
        }
    }
    append_line("mock-permission-outcomes", &outcome);
    outcome
}

/// `claude-agent-acp` turning fast mode off: its notice (a `notice` update
/// when the client takes notices, else the transcript line as an assistant
/// message chunk), then a `config_option_update` with the speed option off.
fn fast_mode_off(out: &mut impl Write, sid: &str, notices: bool) {
    let update = if notices {
        json!({"sessionUpdate": "notice", "severity": "warning",
            "title": "Fast mode turned off",
            "description": "Extra usage is turned off for this account."})
    } else {
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text",
            "text": "\n\n> **Fast mode turned off:** extra usage is turned off for this account.\n\n"}})
    };
    send(
        out,
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": update}}),
    );
    let mut opts = config_options().unwrap_or_else(|| json!([]));
    for o in opts.as_array_mut().into_iter().flatten() {
        if o.get("category").and_then(Value::as_str) == Some("speed") {
            o["currentValue"] = if o.get("type").and_then(Value::as_str) == Some("boolean") {
                json!(false)
            } else {
                json!("off")
            };
        }
    }
    send(
        out,
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid,
            "update": {"sessionUpdate": "config_option_update", "configOptions": opts}}}),
    );
}

/// `codex-acp`'s warning: a `notice` when the client takes notices, else
/// assistant text.
fn codex_warning(out: &mut impl Write, sid: &str, notices: bool) {
    const TITLE: &str = "Warning: model metadata not found";
    if notices {
        send(
            out,
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid,
                "update": {"sessionUpdate": "notice", "severity": "warning", "title": TITLE}}}),
        );
    } else {
        chunk(out, sid, TITLE);
    }
}

/// The image (base64 PNG bytes) the `tool_image` mode's tool produces.
const TOOL_IMAGE: &str = "iVBORw0KGgo=";

fn update(out: &mut impl Write, sid: &str, update: Value) {
    send(
        out,
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": sid, "update": update
        }}),
    );
}

/// The `tool_image` mode's updates (see the module docs).
fn tool_image(out: &mut impl Write, sid: &str) {
    let image = json!({"type": "image", "data": TOOL_IMAGE, "mimeType": "image/png"});
    let content = json!([
        {"type": "content", "content": {"type": "text", "text": "Generated an image"}},
        {"type": "content", "content": image}
    ]);
    update(
        out,
        sid,
        json!({"sessionUpdate": "tool_call", "toolCallId": "img-1", "title": "generate_image",
               "status": "in_progress", "content": content}),
    );
    update(
        out,
        sid,
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "img-1",
               "status": "completed", "content": content}),
    );
    update(
        out,
        sid,
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "img-2",
               "status": "completed", "content": [image]}),
    );
    update(
        out,
        sid,
        json!({"sessionUpdate": "agent_message_chunk", "content": image}),
    );
    chunk(out, sid, "image ready");
}

fn quota_error(out: &mut impl Write, id: &Value) {
    let resets_at = std::fs::read_to_string(home().join("mock-quota-resets-at"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "2030-01-01T00:00:00Z".into());
    send(
        out,
        json!({"jsonrpc": "2.0", "id": id, "error": {
            "code": -32000,
            "message": "Usage limit reached for this account",
            "data": {"type": "rate_limit_error", "resetsAt": resets_at}
        }}),
    );
}

/// A usage-limit error with a long message carrying an email address and a
/// link query (`quota_long`).
fn quota_error_long(out: &mut impl Write, id: &Value) {
    let message = format!(
        "Usage limit reached for this account someone@example.com. Upgrade at https://example.com/billing?token=SECRETQUERY {}",
        "detail ".repeat(150)
    );
    send(
        out,
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": message}}),
    );
}

fn login(args: &[String]) {
    let _ = std::fs::write(home().join("mock-login-args"), args.join(" "));
    let dir = home().join(".muse");
    let _ = std::fs::create_dir_all(&dir);
    println!("To sign in, open https://example.invalid/device and enter code: WXYZ-1234");
    let _ = std::io::stdout().flush();
    let _ = std::fs::write(
        dir.join("credentials.json"),
        r#"{"token":"mock-device-token"}"#,
    );
}

fn usage(json_out: bool) {
    let custom = std::fs::read_to_string(home().join("mock-usage.json")).ok();
    if json_out {
        match custom {
            Some(c) => println!("{}", c.trim()),
            None => println!(
                "{}",
                json!({"five_hour": {"used_percent": 12.5, "resets_at": "2030-01-01T05:00:00Z"},
                       "seven_day": {"used_percent": 40, "resets_at": "2030-01-07T00:00:00Z"},
                       "plan": "plus"})
            ),
        }
    } else {
        println!("5h: 12% used, resets 2030-01-01T05:00:00Z\nWeekly: 40% used (resets in 2d 3h)");
    }
}

fn ag_status() {
    if home().join("mock-ag-blocked").exists() {
        eprintln!("error: VALIDATION_REQUIRED: verify your account");
        std::process::exit(3);
    }
    match std::fs::read_to_string(home().join("mock-ag.json")) {
        Ok(c) => println!("{}", c.trim()),
        Err(_) => println!(
            "{}",
            json!({"families": {"claude_gpt": {"five_hour": {"used_percent": 12}}}})
        ),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("login") => return login(&args[1..]),
        Some("usage") => return usage(args.iter().any(|a| a == "--json")),
        Some("ag-status") => return ag_status(),
        Some("env") => {
            for (k, v) in std::env::vars() {
                println!("{k}={v}");
            }
            return;
        }
        _ => {}
    }

    let debug_log = args
        .iter()
        .any(|a| a == "--debug")
        .then(|| {
            args.iter()
                .position(|a| a == "--mock-ag-debug")
                .and_then(|i| args.get(i + 1))
                .and_then(|p| std::fs::read_to_string(p).ok())
        })
        .flatten();
    let flag = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    if let Some(p) = flag("--mock-config-options") {
        let _ = CONFIG_OPTIONS_FILE.set(PathBuf::from(p));
    }
    let methods_log = flag("--mock-methods-log").map(PathBuf::from);
    let options_by_model: Option<Value> = flag("--mock-config-options-by-model")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(Value::is_object);
    let session_delay = flag("--mock-ag-delay-ms")
        .and_then(|v| v.parse::<u64>().ok())
        .map(std::time::Duration::from_millis);
    let session_hold = flag("--mock-ag-hold").map(PathBuf::from);
    let switch_delay = flag("--mock-switch-delay-ms")
        .and_then(|v| v.parse::<u64>().ok())
        .map(std::time::Duration::from_millis);
    if let Some(p) = flag("--mock-ag-pidfile") {
        let _ = std::fs::write(p, std::process::id().to_string());
    }
    let mut litter = String::new();
    if args.iter().any(|a| a == "--mock-ag-litter")
        && let Some(tmp) = std::env::var_os("TMPDIR")
    {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let tag = format!("{}_{nanos}", std::process::id());
        let tmp = PathBuf::from(tmp);
        let file = tmp.join(format!("cacerts_resource_{tag}.txt"));
        let _ = std::fs::create_dir_all(tmp.join(format!("unpacked_{tag}/lib")));
        if std::fs::write(&file, vec![b'x'; 4096]).is_ok() {
            litter = file.display().to_string();
        }
    }
    if let Some(p) = flag("--mock-ag-env") {
        let get = |k: &str| std::env::var(k).unwrap_or_default();
        // The access token the server was started with.
        let token = std::fs::read_to_string(home().join(".gemini/antigravity-acp/acp_token.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("token").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        let _ = std::fs::write(
            p,
            format!(
                "TMPDIR={}\nHOME={}\nLITTER={litter}\nTOKEN={token}\n",
                get("TMPDIR"),
                get("HOME")
            ),
        );
    }

    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    let mut lines = stdin.lock().lines();
    let mut next_session = 0u32;
    let mut next_req = 1000i64;
    let mut sessions: HashMap<String, (Option<String>, String)> = HashMap::new();
    let mut workers: HashMap<String, Child> = HashMap::new();
    // `hang` mode: the unanswered prompt of each session.
    let mut hung: HashMap<String, Value> = HashMap::new();
    // The client declared `session.notices` at `initialize`.
    let mut client_notices = false;
    while let Some(Ok(line)) = lines.next() {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        if !method.is_empty() {
            use std::io::Write as _;
            for path in std::iter::once(home().join("mock-methods.log")).chain(methods_log.clone())
            {
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                {
                    // One write per line (see `append_line`): two servers
                    // logging at once never interleave their lines.
                    let _ = f.write_all(format!("{method}\n").as_bytes());
                }
            }
        }
        let held = std::time::Instant::now();
        while home_text("mock-hold").as_deref() == Some(method)
            && held.elapsed() < std::time::Duration::from_secs(120)
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        match method {
            "initialize" => {
                let client_caps = params
                    .get("clientCapabilities")
                    .cloned()
                    .unwrap_or(Value::Null);
                client_notices = client_caps
                    .pointer("/session/notices")
                    .is_some_and(Value::is_object);
                let _ = std::fs::write(
                    home().join("mock-client-capabilities"),
                    client_caps.to_string(),
                );
                let auth: Value = std::fs::read_to_string(home().join("mock-auth-methods"))
                    .ok()
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or_else(|| json!([]));
                let mut caps = if flag_file("mock-close-unsupported") {
                    json!({})
                } else {
                    json!({"sessionCapabilities": {"close": {}}})
                };
                if let Some(pc) = std::fs::read_to_string(home().join("mock-prompt-caps"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                {
                    caps["promptCapabilities"] = pc;
                }
                send(
                    &mut out,
                    json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": 1, "agentCapabilities": caps, "authMethods": auth}}),
                )
            }
            "authenticate" => {
                let m = params.get("methodId").and_then(Value::as_str).unwrap_or("");
                let _ = std::fs::write(home().join("mock-authenticated"), m);
                // Record the Antigravity access token the harness would use.
                if let Some(t) =
                    std::fs::read_to_string(home().join(".gemini/antigravity-acp/acp_token.json"))
                        .ok()
                        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                        .and_then(|v| v.get("token").and_then(Value::as_str).map(str::to_string))
                {
                    let _ = std::fs::write(home().join("mock-auth-token"), t);
                }
                send(&mut out, json!({"jsonrpc": "2.0", "id": id, "result": {}}));
            }
            "session/set_mode" => {
                let m = params.get("modeId").and_then(Value::as_str).unwrap_or("");
                let _ = std::fs::write(home().join("mock-set-mode"), m);
                send(&mut out, json!({"jsonrpc": "2.0", "id": id, "result": {}}));
            }
            "session/new" => {
                append_line("mock-session-new.jsonl", &params.to_string());
                if let Some(hold) = &session_hold {
                    let started = std::time::Instant::now();
                    while !hold.exists() && started.elapsed() < std::time::Duration::from_secs(120)
                    {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                }
                if let Some(d) = session_delay {
                    std::thread::sleep(d);
                }
                if let Some(log) = &debug_log {
                    let mut err = std::io::stderr();
                    let _ = err.write_all(log.as_bytes());
                    let _ = err.flush();
                    if log.contains("Launching browser login flow") || log.contains("__hang__") {
                        continue;
                    }
                }
                if mode() == "quota_new" {
                    quota_error(&mut out, &id);
                    continue;
                }
                // Not asked for one: the harness default (`mock-default-model`
                // when present, else none named).
                let model = params
                    .get("model")
                    .or_else(|| params.pointer("/_meta/model"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        std::fs::read_to_string(home().join("mock-default-model"))
                            .ok()
                            .map(|t| t.trim().to_string())
                            .filter(|t| !t.is_empty())
                    });
                if let Some(m) = model.as_deref().filter(|m| m.starts_with("noauth-"))
                    && flag_file("mock-new-noauth")
                {
                    send(
                        &mut out,
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": noauth_message(m)}}),
                    );
                    continue;
                }
                next_session += 1;
                let sid = format!("mock-{next_session}");
                let cwd = params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                sessions.insert(sid.clone(), (model, cwd));
                if flag_file("mock-spawn-child")
                    && let Some(w) = spawn_worker()
                {
                    workers.insert(sid.clone(), w);
                }
                if flag_file("mock-new-hang") {
                    continue;
                }
                let mut result = json!({"sessionId": sid});
                if let Some(ids) = std::fs::read_to_string(home().join("mock-modes"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok())
                {
                    let modes: Vec<Value> =
                        ids.iter().map(|m| json!({"id": m, "name": m})).collect();
                    result["modes"] =
                        json!({"currentModeId": ids.first(), "availableModes": modes});
                }
                if let Some(opts) = config_options() {
                    result["configOptions"] = opts;
                }
                if let Some(models) = std::fs::read_to_string(home().join("mock-session-models"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                {
                    result["models"] = models;
                }
                send(
                    &mut out,
                    json!({"jsonrpc": "2.0", "id": id, "result": result}),
                );
            }
            "session/prompt" => {
                append_line("mock-prompts.jsonl", &params["prompt"].to_string());
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let text = params
                    .get("prompt")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|b| b.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                // `__echo_blocks__`: each prompt block's type, and its
                // `mimeType` (a resource's too) when it has one.
                let blocks = params
                    .get("prompt")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .map(|b| {
                                let ty = b.get("type").and_then(Value::as_str).unwrap_or("?");
                                let mime = b
                                    .get("mimeType")
                                    .or_else(|| b.pointer("/resource/mimeType"))
                                    .and_then(Value::as_str);
                                match mime {
                                    Some(m) => format!("{ty}:{m}"),
                                    None => ty.to_string(),
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default();
                let home_s = home().display().to_string();
                let (model, cwd) = sessions.get(&sid).cloned().unwrap_or((None, String::new()));
                let session_model = model.as_deref().unwrap_or_default();
                if session_model.starts_with("ghost-")
                    || session_model.starts_with("flaky-")
                    || session_model.starts_with("noauth-")
                {
                    let message = if session_model.starts_with("ghost-") {
                        format!("model `{session_model}` not found")
                    } else if session_model.starts_with("noauth-") {
                        noauth_message(session_model)
                    } else {
                        "internal failure".to_string()
                    };
                    send(
                        &mut out,
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": message}}),
                    );
                    continue;
                }
                let mut mode = mode();
                if text.contains("__permission__") && !mode.starts_with("quota") {
                    mode = "permission_marker".into();
                }
                match mode.as_str() {
                    "hang" => {
                        hung.insert(sid.clone(), id.clone());
                    }
                    "quota_error_update" => {
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                                "sessionId": sid,
                                "update": {"sessionUpdate": "error", "message": "Usage limit reached for this account"}
                            }}),
                        );
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    }
                    "antigravity_quota_banner" => {
                        chunk(&mut out, &sid, &banner());
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    }
                    "antigravity_validation_banner" => {
                        chunk(&mut out, &sid, VALIDATION_BANNER);
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    }
                    "antigravity_tos_ban_banner" => {
                        chunk(&mut out, &sid, TOS_BAN_BANNER);
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    }
                    "antigravity_validation_banner_after_output" => {
                        chunk(&mut out, &sid, "partial answer");
                        chunk(&mut out, &sid, VALIDATION_BANNER);
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    }
                    "antigravity_quota_banner_after_output" => {
                        chunk(&mut out, &sid, "partial answer");
                        chunk(&mut out, &sid, &banner());
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    }
                    "antigravity_quota_banner_split" => {
                        chunk(&mut out, &sid, "Usage Limit Reached");
                        chunk(
                            &mut out,
                            &sid,
                            "\n\nYou have reached your current quota for this period. Your limit will reset in 3 days, 59 minutes.",
                        );
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    }
                    "tool_image" => {
                        tool_image(&mut out, &sid);
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    }
                    "burst" => {
                        for i in 0..home_number("mock-burst-count", 100) {
                            chunk(&mut out, &sid, &format!("b{i}"));
                        }
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    }
                    "flood" => {
                        let ask = home_text("mock-flood-ask").unwrap_or_default();
                        let pad = "x".repeat(home_number("mock-burst-size", 40));
                        let mut asked = Vec::new();
                        if matches!(ask.as_str(), "first" | "both") {
                            next_req += 1;
                            ask_permission(&mut out, &sid, next_req);
                            asked.push(next_req);
                        }
                        for i in 0..home_number("mock-burst-count", 100) {
                            chunk(&mut out, &sid, &format!("{i:06} {pad}"));
                        }
                        if flag_file("mock-flood-exit") {
                            std::process::exit(1);
                        }
                        if flag_file("mock-flood-hang") {
                            hung.insert(sid, id);
                            continue;
                        }
                        if matches!(ask.as_str(), "last" | "both") {
                            next_req += 1;
                            ask_permission(&mut out, &sid, next_req);
                            asked.push(next_req);
                        }
                        for request in asked {
                            let outcome = await_permission(&mut lines, request);
                            chunk(&mut out, &sid, &format!("permission: {outcome}"));
                        }
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    }
                    "quota" => quota_error(&mut out, &id),
                    "notice_then_quota" => {
                        let update = if client_notices {
                            json!({"sessionUpdate": "notice", "severity": "warning",
                                "title": "Fast mode turned off",
                                "description": "Extra usage is turned off for this account."})
                        } else {
                            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text",
                                "text": "\n\n> **Fast mode turned off:** extra usage is turned off for this account.\n\n"}})
                        };
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": update}}),
                        );
                        quota_error(&mut out, &id);
                    }
                    "quota_long" => quota_error_long(&mut out, &id),
                    "quota_text" => {
                        chunk(
                            &mut out,
                            &sid,
                            "You've hit your usage limit. Resets at 5pm.",
                        );
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    }
                    "quota_after_output" => {
                        chunk(&mut out, &sid, "partial");
                        quota_error(&mut out, &id);
                    }
                    "permission" | "permission_marker" => {
                        let marker = mode == "permission_marker";
                        next_req += 1;
                        ask_permission(&mut out, &sid, next_req);
                        let outcome = await_permission(&mut lines, next_req);
                        if marker {
                            chunk(&mut out, &sid, &format!("permission:{outcome}"));
                        } else {
                            chunk(&mut out, &sid, &format!("permission: {outcome}"));
                        }
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    }
                    m => {
                        let slow = (m == "slow").then(|| {
                            std::fs::read_to_string(home().join("mock-slow-ms"))
                                .ok()
                                .and_then(|v| v.trim().parse::<u64>().ok())
                                .unwrap_or(150)
                        });
                        if m == "fast_mode_off" {
                            fast_mode_off(&mut out, &sid, client_notices);
                        }
                        if m == "codex_warning" {
                            codex_warning(&mut out, &sid, client_notices);
                        }
                        let mut lines = vec![format!("echo: {text}"), format!("home: {home_s}")];
                        if text.contains("__echo_model__") {
                            lines.push(format!("model={}", model.as_deref().unwrap_or("none")));
                        }
                        if text.contains("__echo_cwd__") {
                            lines.push(format!("cwd={cwd}"));
                        }
                        if text.contains("__echo_blocks__") {
                            lines.push(format!("blocks={blocks}"));
                        }
                        for t in lines {
                            if let Some(ms) = slow {
                                std::thread::sleep(std::time::Duration::from_millis(ms));
                            }
                            chunk(&mut out, &sid, &t);
                        }
                        if m == "fast_mode_off_after_output" {
                            fast_mode_off(&mut out, &sid, client_notices);
                        }
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    }
                }
            }
            "session/set_model" => {
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let model = params
                    .get("modelId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let forced = std::fs::read_to_string(home().join("mock-set-model-error"))
                    .map(|t| t.trim().to_string())
                    .ok();
                match forced.as_deref() {
                    Some("quota") => {
                        quota_error(&mut out, &id);
                        continue;
                    }
                    // The harness dies while the model is being selected.
                    Some("exit") => std::process::exit(1),
                    // The harness never answers the selection.
                    Some("hang") => continue,
                    Some(code) => {
                        if let Ok(code) = code.parse::<i64>() {
                            send(
                                &mut out,
                                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": "set_model refused"}}),
                            );
                            continue;
                        }
                    }
                    None => {}
                }
                if model.starts_with("bad-") {
                    send(
                        &mut out,
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": format!("invalid model: {model}")}}),
                    );
                    continue;
                }
                if model.starts_with("noauth-") {
                    send(
                        &mut out,
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": noauth_message(&model)}}),
                    );
                    continue;
                }
                if let Some(s) = sessions.get_mut(&sid) {
                    s.0 = Some(model);
                }
                send(&mut out, json!({"jsonrpc": "2.0", "id": id, "result": {}}));
            }
            "session/set_config_option" => {
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let config_id = params
                    .get("configId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let raw_value = params.get("value").cloned().unwrap_or(Value::Null);
                let value = match &raw_value {
                    Value::Bool(b) => b.to_string(),
                    v => v.as_str().unwrap_or("").to_string(),
                };
                let is_speed = config_options()
                    .and_then(|o| o.as_array().cloned())
                    .into_iter()
                    .flatten()
                    .any(|o| {
                        o.get("id").and_then(Value::as_str) == Some(config_id.as_str())
                            && o.get("category").and_then(Value::as_str) == Some("speed")
                    });
                if is_speed && flag_file("mock-speed-exit") {
                    std::process::exit(1);
                }
                if value.starts_with("bad-") || (is_speed && flag_file("mock-speed-refuse")) {
                    send(
                        &mut out,
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": format!("invalid value: {value}")}}),
                    );
                    continue;
                }
                let is_model = config_options()
                    .and_then(|o| o.as_array().cloned())
                    .into_iter()
                    .flatten()
                    .any(|o| {
                        o.get("id").and_then(Value::as_str) == Some(config_id.as_str())
                            && (o.get("category").and_then(Value::as_str) == Some("model")
                                || config_id == "model")
                    });
                let forced = std::fs::read_to_string(home().join("mock-set-config-option-error"))
                    .ok()
                    .and_then(|t| t.trim().parse::<i64>().ok());
                if let Some(code) = forced.filter(|_| is_model) {
                    send(
                        &mut out,
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": "set_config_option refused"}}),
                    );
                    continue;
                }
                if is_model && let Some(d) = switch_delay {
                    std::thread::sleep(d);
                }
                let log = home().join("mock-set-config-option");
                let mut prev = std::fs::read_to_string(&log).unwrap_or_default();
                prev.push_str(&format!("{config_id}={value}\n"));
                let _ = std::fs::write(&log, prev);
                let after = is_model
                    .then(|| {
                        options_by_model
                            .as_ref()
                            .and_then(|m| m.get(&value))
                            .filter(|o| o.is_array())
                            .cloned()
                            .or_else(|| {
                                std::fs::read_to_string(
                                    home().join("mock-config-options-after-model"),
                                )
                                .ok()
                                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                                .filter(Value::is_array)
                            })
                    })
                    .flatten();
                if is_model && let Some(s) = sessions.get_mut(&sid) {
                    s.0 = Some(value);
                }
                // `mock-speed-answer`: a speed set answers with these
                // options verbatim (the routed model's, e.g. one that does
                // not offer the speed asked for).
                let speed_answer = is_speed
                    .then(|| {
                        std::fs::read_to_string(home().join("mock-speed-answer"))
                            .ok()
                            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                            .filter(Value::is_array)
                    })
                    .flatten();
                let answered = speed_answer.is_some();
                let mut opts = speed_answer
                    .or(after)
                    .or_else(config_options)
                    .unwrap_or(json!([]));
                // Any other option takes the value it was set to (unless
                // `mock-speed-ignore` keeps a speed option as it was).
                if !is_model
                    && !answered
                    && !(is_speed && flag_file("mock-speed-ignore"))
                    && let Some(o) = opts.as_array_mut().and_then(|a| {
                        a.iter_mut().find(|o| {
                            o.get("id").and_then(Value::as_str) == Some(config_id.as_str())
                        })
                    })
                {
                    o["currentValue"] = raw_value;
                }
                send(
                    &mut out,
                    json!({"jsonrpc": "2.0", "id": id, "result": {"configOptions": opts}}),
                );
            }
            "session/cancel" => {
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(pid) = hung.remove(sid) {
                    send(
                        &mut out,
                        json!({"jsonrpc": "2.0", "id": pid, "result": {"stopReason": "cancelled"}}),
                    );
                }
            }
            "session/close" => {
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if flag_file("mock-close-hang") {
                    continue;
                }
                if flag_file("mock-close-unsupported") || flag_file("mock-close-method-not-found") {
                    send(
                        &mut out,
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found: session/close"}}),
                    );
                    continue;
                }
                if flag_file("mock-close-error") {
                    send(
                        &mut out,
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": "close failed"}}),
                    );
                    continue;
                }
                if sessions.remove(&sid).is_none() {
                    send(
                        &mut out,
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32002, "message": format!("session not found: {sid}")}}),
                    );
                    continue;
                }
                if let Some(mut w) = workers.remove(&sid) {
                    let _ = w.kill();
                    let _ = w.wait();
                }
                append_line("mock-closed-sessions", &sid);
                send(&mut out, json!({"jsonrpc": "2.0", "id": id, "result": {}}));
            }
            _ if !id.is_null() && msg.get("method").is_some() => send(
                &mut out,
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found"}}),
            ),
            _ => {}
        }
    }
}
