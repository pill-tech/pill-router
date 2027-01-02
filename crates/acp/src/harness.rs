//! Per-account harness processes with isolated homes.
//!
//! Each subscription account gets its own home at
//! `<data_dir>/homes/<provider>/<account_id>/` (mode 0700). The provider's ACP
//! server (`claude-agent-acp`, `codex-acp`, `agy_acp_server`, `muse acp`,
//! `grok agent stdio`, or a configured override) runs with `HOME` and the
//! provider config-dir variables pointed at that home and a scrubbed
//! environment, so accounts never share credentials, caches or session state. Before spawning, the account's vault
//! credential is written into the home in the harness's own credential format
//! (0600), together with the config files that make the harness read it.

use parking_lot::Mutex;
use pill_router_core::config::AccountConfig;
use pill_router_core::netguard::{Destination, OutboundClient, error_text};
use pill_router_core::panics::contain;
use pill_router_core::shutdown::{HARNESS_SHUTDOWN_MSG, STOP_RACE, ShutdownFlag};
use pill_router_core::{ConfigStore, Database, OAuthCredential, SubscriptionProvider, Vault};

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use crate::credentials::{credential_writes, replaced_since};
use crate::error::{AccountWork, AcpError, AcpResult};
use crate::grok;
use crate::process::OwnedChild;
use crate::protocol::{Message, PROTOCOL_VERSION, RequestId, RpcError, codes, methods};
use crate::removal::{HomeWork, configured, unless_removed};
use crate::signin::{SigninEndpoints, SigninSettings};
use crate::util::{create_private_dir, write_private_file};

/// Environment variables passed through to harness processes. Everything else is scrubbed.
const ENV_PASSTHROUGH: &[&str] = &[
    "PATH",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "TERM",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
];

/// Credential file written for Muse device sign-ins (relative to the account home).
pub const MUSE_CREDENTIAL_FILE: &str = ".muse/credentials.json";

/// Antigravity ACP server state directory (relative to the account home).
pub const ANTIGRAVITY_ACP_DIR: &str = ".gemini/antigravity-acp";

/// Antigravity OAuth credential, Google authorized-user JSON (relative to the home).
pub const ANTIGRAVITY_TOKEN_FILE: &str = ".gemini/antigravity-acp/acp_token.json";

/// Antigravity's private temp directory (relative to the account home).
pub const ANTIGRAVITY_TMP_DIR: &str = "tmp";

/// How long a harness may take to answer `initialize`. Antigravity's
/// packaged server unpacks itself on a cold start, which can take a while.
fn initialize_timeout(provider: SubscriptionProvider) -> Duration {
    match provider {
        SubscriptionProvider::Antigravity => Duration::from_secs(60),
        _ => Duration::from_secs(30),
    }
}

/// ACP `authenticate` method of Antigravity's personal Google OAuth sign-in.
pub const ANTIGRAVITY_AUTH_METHOD: &str = "oauth-personal";

/// Longest single JSON-RPC line accepted from a harness. Longer lines are
/// discarded (and logged) instead of growing memory without bound.
pub const MAX_HARNESS_LINE: usize = 32 * 1024 * 1024;

/// How long a stopped harness (and its helpers) gets to exit on SIGTERM
/// before the rest of its process group is killed.
pub const TERMINATE_GRACE: Duration = Duration::from_secs(2);

/// Per-session buffer of harness events awaiting the router's forwarder.
const SUBSCRIBER_CAPACITY: usize = 4096;

/// How long a harness may take to answer `session/close` (it may first wait
/// for a cancelled turn to end).
pub const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(15);

/// How often [`HarnessManager::acquire_session_child`] retries when the
/// cached harness was retired or started draining under it.
const ACQUIRE_ATTEMPTS: usize = 4;

/// ACP "resource not found" error code (an unknown session on `session/close`).
const RESOURCE_NOT_FOUND: i64 = -32002;

/// What happened to a `session/close` sent to a harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseOutcome {
    /// The harness ended the session (or no longer knew it).
    Closed,
    /// The harness has no `session/close`: the session stays open in it.
    Unsupported,
    /// `session/close` failed or timed out on a live harness.
    Failed,
    /// The harness is no longer running: nothing is left to close.
    ChildDead,
}

/// A command for any harness / provider CLI child process: the environment is
/// cleared and only [`ENV_PASSTHROUGH`] plus the isolated-home variables are
/// set, so no router secret (master key, API keys, tokens) can leak into a
/// child. Every child spawn in this crate goes through here (see
/// [`provider_command`] for the per-provider variables).
///
/// On Unix the child leads its own process group, so [`OwnedChild`] can end
/// it together with every helper it starts.
pub fn scrubbed_command(binary: &str, home: &Path) -> Command {
    let mut cmd = Command::new(binary);
    cmd.current_dir(home).env_clear().kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    for k in ENV_PASSTHROUGH {
        if let Ok(v) = std::env::var(k) {
            cmd.env(k, v);
        }
    }
    cmd.env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CACHE_HOME", home.join(".cache"));
    cmd
}

/// Per-provider variables that pin a harness to its isolated home and turn
/// off telemetry, update checks and other non-essential traffic.
pub fn provider_env(provider: SubscriptionProvider, home: &Path) -> Vec<(&'static str, String)> {
    let p = |rel: &str| home.join(rel).display().to_string();
    let one = |v: &str| v.to_string();
    match provider {
        SubscriptionProvider::ClaudeCode => vec![
            ("CLAUDE_CONFIG_DIR", p(".claude")),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", one("1")),
            ("DISABLE_TELEMETRY", one("1")),
            ("DISABLE_ERROR_REPORTING", one("1")),
            ("DO_NOT_TRACK", one("1")),
        ],
        SubscriptionProvider::Codex => {
            vec![("CODEX_HOME", p(".codex")), ("DO_NOT_TRACK", one("1"))]
        }
        SubscriptionProvider::Antigravity => vec![
            ("GEMINI_HOME", p(".gemini")),
            ("AGY_ACP_FORCE_FILE_STORAGE", one("1")),
            ("AGY_CLI_DISABLE_AUTO_UPDATE", one("1")),
            ("PYTHONUNBUFFERED", one("1")),
            ("DO_NOT_TRACK", one("1")),
            // Headless: never try to open a local browser.
            ("SSH_CONNECTION", one("127.0.0.1 0 127.0.0.1 0")),
            // The packaged server unpacks itself here, inside the isolated home.
            // Kept short: it also holds Unix sockets, and macOS caps socket
            // paths at 104 bytes.
            ("TMPDIR", p(ANTIGRAVITY_TMP_DIR)),
        ],
        SubscriptionProvider::Muse => vec![
            ("MUSE_EXPERIMENTAL_ACP", one("on")),
            ("DO_NOT_TRACK", one("1")),
        ],
        SubscriptionProvider::Grok => grok::environment(home),
    }
}

/// [`scrubbed_command`] plus [`provider_env`]; creates the private
/// directories those variables point at.
pub fn provider_command(
    provider: SubscriptionProvider,
    binary: &str,
    home: &Path,
) -> std::io::Result<Command> {
    if provider == SubscriptionProvider::Antigravity {
        create_private_dir(&home.join(ANTIGRAVITY_TMP_DIR))?;
    }
    let mut cmd = scrubbed_command(binary, home);
    for (k, v) in provider_env(provider, home) {
        cmd.env(k, v);
    }
    Ok(cmd)
}

/// Read one `\n`-terminated line of at most `max` bytes into `buf` (without the
/// newline). Returns `Ok(None)` at EOF, `Ok(Some(false))` when the line was
/// longer than `max` (its bytes are discarded), `Ok(Some(true))` otherwise.
pub async fn read_capped_line<R: AsyncBufRead + Unpin>(
    r: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<Option<bool>> {
    buf.clear();
    let mut overflow = false;
    let mut any = false;
    loop {
        let chunk = r.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(if any { Some(!overflow) } else { None });
        }
        any = true;
        let (take, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(i) => (i, true),
            None => (chunk.len(), false),
        };
        if !overflow {
            if buf.len() + take > max {
                overflow = true;
                buf.clear();
            } else {
                buf.extend_from_slice(&chunk[..take]);
            }
        }
        let consumed = if done { take + 1 } else { take };
        r.consume(consumed);
        if done {
            return Ok(Some(!overflow));
        }
    }
}

/// Make an id safe to use as a single path component.
pub fn sanitize_component(id: &str) -> String {
    let s: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() || s.chars().all(|c| c == '.') {
        "_".to_string()
    } else {
        s
    }
}

/// `<data_dir>/homes/<provider>/<account_id>/` (see [`pill_router_core::layout`]).
pub fn account_home(data_dir: &Path, provider: SubscriptionProvider, account_id: &str) -> PathBuf {
    pill_router_core::layout::DataLayout::of(data_dir)
        .homes
        .join(provider.as_str())
        .join(sanitize_component(account_id))
}

/// Path of the harness-native credential file inside an account home.
pub fn credential_path(provider: SubscriptionProvider, home: &Path) -> PathBuf {
    match provider {
        SubscriptionProvider::ClaudeCode => home.join(".claude/.credentials.json"),
        SubscriptionProvider::Codex => home.join(".codex/auth.json"),
        SubscriptionProvider::Muse => home.join(MUSE_CREDENTIAL_FILE),
        SubscriptionProvider::Grok => home.join(grok::CREDENTIAL_FILE),
        SubscriptionProvider::Antigravity => home.join(ANTIGRAVITY_TOKEN_FILE),
    }
}

fn jwt_exp(token: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    crate::util::parse_time(v.get("exp")?)
}

/// Google authorized-user `expiry` (RFC 3339, or naive UTC without an offset).
/// `None` past the year 9999. Before 1970 it is the start of 1970: Go writes
/// `0001-01-01T00:00:00Z` for no date, and that token is due for a renewal.
fn parse_expiry(v: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    let t = crate::util::read_time(v).or_else(|| {
        let t = v.as_str()?.trim().trim_end_matches('Z');
        chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%.f")
            .ok()
            .map(|n| n.and_utc())
    })?;
    pill_router_core::times::plausible_time(t.max(chrono::DateTime::UNIX_EPOCH))
}

/// A JSON array of strings (`None` when absent, not an array or empty).
fn string_list(v: Option<&Value>) -> Option<Vec<String>> {
    let out: Vec<String> = v?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    (!out.is_empty()).then_some(out)
}

/// Parse the harness-native credential file in `home` (the inverse of
/// [`materialize_credential`]). `None` when missing or unreadable.
pub fn read_home_credential(
    provider: SubscriptionProvider,
    home: &Path,
) -> Option<(OAuthCredential, std::time::SystemTime)> {
    use pill_router_core::SecretString;
    let path = credential_path(provider, home);
    let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok()?;
    let text = std::fs::read_to_string(&path).ok()?;
    let s = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_string);
    let cred = match provider {
        SubscriptionProvider::Muse => OAuthCredential {
            access_token: SecretString::new(text),
            ..Default::default()
        },
        SubscriptionProvider::Grok => grok::credential(&text)?,
        SubscriptionProvider::ClaudeCode => {
            let v: Value = serde_json::from_str(&text).ok()?;
            let o = v.get("claudeAiOauth")?;
            OAuthCredential {
                access_token: SecretString::new(s(o.get("accessToken"))?),
                refresh_token: s(o.get("refreshToken")).map(SecretString::new),
                id_token: None,
                expires_at: o.get("expiresAt").and_then(crate::util::parse_time),
                account_ref: None,
                plan_tier: s(o.get("subscriptionType")),
                scopes: string_list(o.get("scopes")),
                email: None,
                login_ends_at: crate::util::login_end_at(
                    o.get("refreshTokenExpiresAt"),
                    chrono::Utc::now(),
                ),
            }
        }
        SubscriptionProvider::Codex => {
            let v: Value = serde_json::from_str(&text).ok()?;
            let t = v.get("tokens")?;
            let access = s(t.get("access_token"))?;
            OAuthCredential {
                expires_at: jwt_exp(&access),
                access_token: SecretString::new(access),
                refresh_token: s(t.get("refresh_token")).map(SecretString::new),
                id_token: s(t.get("id_token")).map(SecretString::new),
                account_ref: s(t.get("account_id")),
                plan_tier: None,
                scopes: None,
                email: None,
                login_ends_at: None,
            }
        }
        SubscriptionProvider::Antigravity => {
            let v: Value = serde_json::from_str(&text).ok()?;
            OAuthCredential {
                access_token: SecretString::new(
                    s(v.get("token")).or_else(|| s(v.get("access_token")))?,
                ),
                refresh_token: s(v.get("refresh_token")).map(SecretString::new),
                id_token: None,
                expires_at: v
                    .get("expiry")
                    .or_else(|| v.get("expires_at"))
                    .and_then(parse_expiry),
                account_ref: s(v.get("account")).filter(|a| !a.is_empty()),
                plan_tier: None,
                scopes: string_list(v.get("scopes")),
                email: None,
                login_ends_at: None,
            }
        }
    };
    Some((cred, mtime))
}

/// Claude Code tools denied on the router's own files (vault key, sibling
/// account homes and credentials) inside every isolated Claude Code home.
const DENIED_TOOLS: &[&str] = &["Read", "Grep", "Glob", "Edit", "Write"];

/// Deny rules for `data_dir` in Claude Code permission syntax (`//` = absolute path).
pub fn claude_deny_rules(data_dir: &Path) -> Vec<String> {
    let data = data_dir
        .canonicalize()
        .unwrap_or_else(|_| data_dir.to_path_buf());
    let layout = pill_router_core::layout::DataLayout::of(&data);
    let mut rules = Vec::new();
    for dir in [
        data.as_path(),
        layout.private.as_path(),
        layout.homes.as_path(),
    ] {
        let d = dir.display().to_string();
        let d = d.trim_end_matches('/');
        for tool in DENIED_TOOLS {
            rules.push(format!("{tool}(/{d}/**)"));
        }
        // Shell commands naming the directory (best effort: a shell can always
        // build a path at run time, see SECURITY.md).
        rules.push(format!("Bash(*{d}*)"));
    }
    rules
}

/// Merge [`claude_deny_rules`] into `<home>/.claude/settings.json`, keeping
/// every existing setting and rule. A malformed settings file is replaced.
pub fn write_claude_settings(home: &Path, data_dir: &Path) -> std::io::Result<()> {
    let path = home.join(".claude/settings.json");
    let mut v: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    if !v.get("permissions").is_some_and(Value::is_object) {
        v["permissions"] = json!({});
    }
    let perms = &mut v["permissions"];
    if !perms.get("deny").is_some_and(Value::is_array) {
        perms["deny"] = json!([]);
    }
    let deny = perms["deny"].as_array_mut().expect("array");
    let mut changed = !path.exists();
    for rule in claude_deny_rules(data_dir) {
        if !deny.iter().any(|r| r.as_str() == Some(rule.as_str())) {
            deny.push(Value::String(rule));
            changed = true;
        }
    }
    if changed {
        let body = serde_json::to_vec_pretty(&v).map_err(std::io::Error::other)?;
        write_private_file(&path, &body)?;
    }
    Ok(())
}

/// Write `cred` into `home` in the harness's native credential format (0600 files).
pub fn materialize_credential(
    provider: SubscriptionProvider,
    home: &Path,
    cred: &OAuthCredential,
) -> std::io::Result<PathBuf> {
    materialize_credential_with(provider, home, cred, None)
}

/// [`materialize_credential`] with the effective OAuth client for `provider`.
/// Antigravity's token file names the client the harness refreshes with: the
/// file's own client is kept while its refresh token is unchanged, otherwise
/// `oauth` is used (falling back to the file's values when `oauth` is `None`
/// or lacks a field).
pub fn materialize_credential_with(
    provider: SubscriptionProvider,
    home: &Path,
    cred: &OAuthCredential,
    oauth: Option<&SigninEndpoints>,
) -> std::io::Result<PathBuf> {
    let (path, body) = match provider {
        SubscriptionProvider::ClaudeCode => (
            home.join(".claude/.credentials.json"),
            json!({
                "claudeAiOauth": {
                    "accessToken": cred.access_token.expose(),
                    "refreshToken": cred.refresh_token.as_ref().map(|s| s.expose()),
                    "expiresAt": cred.expires_at.map(|t| t.timestamp_millis()),
                    // Claude Code only treats a login carrying `user:inference`
                    // as a subscription login.
                    "scopes": claude_scopes(cred, oauth),
                    "subscriptionType": cred.plan_tier,
                }
            }),
        ),
        SubscriptionProvider::Codex => {
            let path = home.join(".codex/auth.json");
            let body = codex_auth_json(&path, cred);
            (path, body)
        }
        SubscriptionProvider::Muse | SubscriptionProvider::Grok => {
            // Device sign-in stores the CLI-written credential file verbatim.
            let path = credential_path(provider, home);
            write_private_file(&path, cred.access_token.expose().as_bytes())?;
            return Ok(path);
        }
        SubscriptionProvider::Antigravity => {
            let path = home.join(ANTIGRAVITY_TOKEN_FILE);
            let body = antigravity_token_json(&path, cred, oauth);
            (path, body)
        }
    };
    let text = serde_json::to_vec_pretty(&body).map_err(std::io::Error::other)?;
    write_private_file(&path, &text)?;
    Ok(path)
}

/// Scopes written into Claude Code's credential file: the granted scopes,
/// else the configured sign-in scopes, else the defaults; `user:inference`
/// is always present.
fn claude_scopes(cred: &OAuthCredential, oauth: Option<&SigninEndpoints>) -> Vec<String> {
    let mut scopes = cred
        .scopes
        .clone()
        .filter(|v| !v.is_empty())
        .or_else(|| oauth.map(|e| e.scopes.clone()).filter(|v| !v.is_empty()))
        .unwrap_or_else(|| SigninSettings::default().claude_code.scopes);
    if !scopes.iter().any(|s| s == CLAUDE_INFERENCE_SCOPE) {
        scopes.push(CLAUDE_INFERENCE_SCOPE.to_string());
    }
    scopes
}

/// Scope that marks a Claude Code OAuth login as a subscription login.
pub const CLAUDE_INFERENCE_SCOPE: &str = "user:inference";

fn read_json(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

/// Codex `auth.json`. Codex needs `id_token` to be a JWT whose payload
/// decodes to claims and `refresh_token` to be a string, so neither is ever
/// written as `null` or left out: the credential's `id_token` wins, then an
/// existing one written for the same refresh token, then an unsigned token
/// carrying the access token's claims ([`synthetic_id_token`]). A missing
/// refresh token is written as `""`.
fn codex_auth_json(path: &Path, cred: &OAuthCredential) -> Value {
    let existing = read_json(path);
    let old = existing.get("tokens");
    let same_refresh = cred.refresh_token.as_ref().is_some_and(|r| {
        old.and_then(|t| t.get("refresh_token"))
            .and_then(Value::as_str)
            == Some(r.expose())
    });
    let id_token = cred
        .id_token
        .as_ref()
        .map(|s| s.expose().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            same_refresh
                .then(|| old.and_then(|t| t.get("id_token")))
                .flatten()
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| synthetic_id_token(cred.access_token.expose()));
    let mut tokens = serde_json::Map::new();
    tokens.insert("id_token".into(), json!(id_token));
    tokens.insert("access_token".into(), json!(cred.access_token.expose()));
    tokens.insert(
        "refresh_token".into(),
        json!(cred.refresh_token.as_ref().map_or("", |s| s.expose())),
    );
    tokens.insert("account_id".into(), json!(cred.account_ref));
    json!({
        "OPENAI_API_KEY": null,
        "tokens": tokens,
        "last_refresh": chrono::Utc::now(),
    })
}

/// An unsigned (`alg: none`) JWT for Codex's `id_token` when the provider
/// returned none. Its payload is the access token's JWT claims when the access
/// token is a JWT with a JSON object payload (email, account and plan claims
/// carry over), else `{}`. Codex only decodes the payload; it never verifies
/// the signature.
fn synthetic_id_token(access_token: &str) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let claims = {
        let mut parts = access_token.split('.');
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(_), Some(p), Some(_), None) => b64
                .decode(p.trim_end_matches('='))
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .filter(Value::is_object),
            _ => None,
        }
    }
    .unwrap_or_else(|| json!({}));
    let header = json!({"alg": "none", "typ": "JWT"});
    format!(
        "{}.{}.{}",
        b64.encode(header.to_string()),
        b64.encode(claims.to_string()),
        b64.encode("unsigned")
    )
}

/// Google authorized-user JSON for Antigravity's ACP server.
fn antigravity_token_json(
    path: &Path,
    cred: &OAuthCredential,
    oauth: Option<&SigninEndpoints>,
) -> Value {
    let existing = read_json(path);
    // The file was written for this same grant: its client and scopes are the
    // ones the refresh token was issued to, so they win over live config
    // (rotating `[signin.antigravity]` must not break existing refresh tokens).
    let same_grant = cred
        .refresh_token
        .as_ref()
        .is_some_and(|r| existing.get("refresh_token").and_then(Value::as_str) == Some(r.expose()));
    let kept = |k: &str| {
        same_grant
            .then(|| existing.get(k))
            .flatten()
            .filter(|v| !v.is_null())
            .cloned()
    };
    // Last resort when no live client is known (`oauth` is `None` or lacks a field).
    let any_kept = |k: &str| existing.get(k).filter(|v| !v.is_null()).cloned();
    let defaults = SigninSettings::default().antigravity;
    // Fields this function does not manage (e.g. `project_id`) describe the
    // same grant and are kept; everything managed below is rewritten.
    const MANAGED: &[&str] = &[
        "type",
        "token",
        "access_token",
        "token_type",
        "refresh_token",
        "token_uri",
        "client_id",
        "client_secret",
        "scopes",
        "expiry",
        "account",
    ];
    let mut o = serde_json::Map::new();
    if same_grant && let Some(old) = existing.as_object() {
        for (k, v) in old {
            if !MANAGED.contains(&k.as_str()) && !v.is_null() {
                o.insert(k.clone(), v.clone());
            }
        }
    }
    o.insert("type".into(), json!("authorized_user"));
    o.insert("token".into(), json!(cred.access_token.expose()));
    o.insert("access_token".into(), json!(cred.access_token.expose()));
    o.insert("token_type".into(), json!("Bearer"));
    if let Some(r) = &cred.refresh_token {
        o.insert("refresh_token".into(), json!(r.expose()));
    }
    let token_uri = kept("token_uri")
        .or_else(|| oauth.map(|e| json!(e.token_url)))
        .or_else(|| any_kept("token_uri"))
        .unwrap_or_else(|| json!(defaults.token_url));
    o.insert("token_uri".into(), token_uri);
    if let Some(v) = kept("client_id").or_else(|| {
        oauth
            .and_then(|e| e.client_id.as_ref())
            .map(|id| json!(id))
            .or_else(|| any_kept("client_id"))
    }) {
        o.insert("client_id".into(), v);
    }
    if let Some(v) = kept("client_secret").or_else(|| {
        oauth
            .and_then(|e| e.client_secret.as_ref())
            .map(|s| json!(s.expose()))
            .or_else(|| any_kept("client_secret"))
    }) {
        o.insert("client_secret".into(), v);
    }
    // Only scopes actually granted to this refresh token: asking Google to
    // renew with scopes it never granted fails with `invalid_scope`, so
    // unknown scopes are left out entirely.
    if let Some(scopes) = cred
        .scopes
        .as_ref()
        .filter(|v| !v.is_empty())
        .map(|v| json!(v))
        .or_else(|| kept("scopes"))
    {
        o.insert("scopes".into(), scopes);
    }
    if let Some(t) = cred.expires_at {
        o.insert(
            "expiry".into(),
            json!(t.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)),
        );
    }
    if let Some(a) = &cred.account_ref {
        o.insert("account".into(), json!(a));
    }
    Value::Object(o)
}

/// Make `<home>/.gemini/antigravity-acp/settings.json` select personal Google
/// OAuth, keeping any other settings. Written only when it changes.
pub fn write_antigravity_settings(home: &Path) -> std::io::Result<()> {
    let path = home.join(ANTIGRAVITY_ACP_DIR).join("settings.json");
    let mut v: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    if v.pointer("/auth/type").and_then(Value::as_str) == Some(ANTIGRAVITY_AUTH_METHOD)
        && path.exists()
    {
        return Ok(());
    }
    if !v.get("auth").is_some_and(Value::is_object) {
        v["auth"] = json!({});
    }
    v["auth"]["type"] = json!(ANTIGRAVITY_AUTH_METHOD);
    let mut body = serde_json::to_vec(&v).map_err(std::io::Error::other)?;
    body.push(b'\n');
    write_private_file(&path, &body)
}

/// Settings `<home>/.codex/config.toml` must carry so `codex-acp` uses the
/// ChatGPT login in `auth.json` (never an OS keychain) and stays quiet.
fn codex_required_config() -> toml::Table {
    let mut t = toml::Table::new();
    t.insert("model_provider".into(), "openai".into());
    t.insert("cli_auth_credentials_store".into(), "file".into());
    t.insert("forced_login_method".into(), "chatgpt".into());
    t.insert("check_for_update_on_startup".into(), false.into());
    let off = || {
        let mut x = toml::Table::new();
        x.insert("enabled".into(), false.into());
        toml::Value::Table(x)
    };
    t.insert("analytics".into(), off());
    t.insert("feedback".into(), off());
    let mut otel = toml::Table::new();
    otel.insert("exporter".into(), "none".into());
    otel.insert("log_user_prompt".into(), false.into());
    t.insert("otel".into(), toml::Value::Table(otel));
    t
}

/// Merge [`codex_required_config`] into `<home>/.codex/config.toml` (0600),
/// keeping every other setting. A malformed file is replaced.
pub fn write_codex_config(home: &Path) -> std::io::Result<()> {
    let path = home.join(".codex/config.toml");
    let existing: Option<toml::Table> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| t.parse().ok());
    let mut cfg = existing.clone().unwrap_or_default();
    for (k, v) in codex_required_config() {
        if let (Some(toml::Value::Table(have)), toml::Value::Table(want)) = (cfg.get_mut(&k), &v) {
            for (wk, wv) in want {
                have.insert(wk.clone(), wv.clone());
            }
            continue;
        }
        cfg.insert(k, v);
    }
    if existing.as_ref() == Some(&cfg) {
        return Ok(());
    }
    let text = toml::to_string_pretty(&cfg).map_err(std::io::Error::other)?;
    write_private_file(&path, text.as_bytes())
}

/// Something the harness sent that is addressed to a client session.
#[derive(Debug)]
pub enum ChildEvent {
    Notification {
        method: String,
        params: Value,
    },
    /// Agent→client request (permission prompts, fs reads...). Answer with [`AcpChild::respond`].
    Request {
        id: RequestId,
        method: String,
        params: Value,
    },
    /// Ordering barrier: completes once every earlier event for the session was consumed.
    Flush(oneshot::Sender<()>),
}

struct Shared {
    pending: Mutex<HashMap<RequestId, oneshot::Sender<Result<Value, RpcError>>>>,
    subscribers: Mutex<HashMap<String, mpsc::Sender<ChildEvent>>>,
    alive: AtomicBool,
    /// The harness died unasked, and the first [`Shared::fail_all_on_death`]
    /// decides how its open calls fail. Set as `alive` goes, under the
    /// `pending` lock.
    death_reported: AtomicBool,
    /// Lines for the harness's stdin; `None` once it is over (see
    /// [`Shared::close_input`]).
    out_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    /// The manager's shutdown marks (see [`AcpChild::watch_shutdown`]).
    shutdown: OnceLock<ShutdownFlag>,
    /// Set for a Grok harness alone: what it says of its sessions' tools.
    tools: OnceLock<ToolReports>,
}

/// How many tools each session of a Grok harness says it has. It must be none
/// (see [`crate::grok`]).
#[derive(Default)]
struct ToolReports {
    counts: Mutex<HashMap<String, usize>>,
    /// Why the harness is over, once it is: it reports nothing any more.
    over: OnceLock<String>,
    news: tokio::sync::Notify,
}

impl ToolReports {
    fn note(&self, params: &Value) {
        let session = params.get("sessionId").and_then(Value::as_str);
        let count = params.get("update").and_then(grok::reported_tools);
        if let (Some(sid), Some(n)) = (session, count) {
            self.counts.lock().insert(sid.to_string(), n);
            self.news.notify_waiters();
        }
    }

    /// The harness is over, for the reason its open calls fail with.
    fn end(&self, why: &str) {
        let _ = self.over.set(why.to_string());
        self.news.notify_waiters();
    }

    /// `Err` when `session_id` has a tool, `None` before it said anything.
    fn verdict(&self, session_id: &str) -> Option<Result<(), RpcError>> {
        self.counts.lock().get(session_id).map(|n| match n {
            0 => Ok(()),
            _ => Err(RpcError::internal(GROK_HAS_TOOLS)),
        })
    }

    /// The verdict, waited for up to `wait` while the harness runs: a session
    /// that never says which tools it has is refused too.
    async fn wait(&self, session_id: &str, wait: Duration) -> Result<(), RpcError> {
        let said = async {
            loop {
                let mut news = std::pin::pin!(self.news.notified());
                news.as_mut().enable();
                if let Some(v) = self.verdict(session_id) {
                    return v;
                }
                if let Some(why) = self.over.get() {
                    return Err(RpcError::internal(why.clone()));
                }
                news.await;
            }
        };
        tokio::time::timeout(wait, said)
            .await
            .unwrap_or_else(|_| Err(RpcError::internal(GROK_TOOLS_UNKNOWN)))
    }
}

/// Why a Grok session is refused (see [`crate::grok`]).
const GROK_HAS_TOOLS: &str = "the Grok CLI opened a session with tools; it is not used";
const GROK_TOOLS_UNKNOWN: &str =
    "the Grok CLI did not say which tools its session has; it is not used";
/// How long a new Grok session may take to say which tools it has (it does so
/// before it answers `session/new`).
const GROK_TOOLS_WAIT: Duration = Duration::from_secs(10);

impl Shared {
    /// With the lines its [`write_lines`] is to send.
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<String>) {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let shared = Self {
            pending: Mutex::new(HashMap::new()),
            subscribers: Mutex::new(HashMap::new()),
            alive: AtomicBool::new(true),
            death_reported: AtomicBool::new(false),
            out_tx: Mutex::new(Some(out_tx)),
            shutdown: OnceLock::new(),
            tools: OnceLock::new(),
        };
        (Arc::new(shared), out_rx)
    }

    /// Queue `line` for the harness. `false` when nobody sends it any more.
    fn send_line(&self, line: String) -> bool {
        let out_tx = self.out_tx.lock();
        out_tx.as_ref().is_some_and(|tx| tx.send(line).is_ok())
    }

    /// Queue `line`, which nobody waits for. Once nobody sends it, the calls
    /// that are still open fail, as when a write fails: a cancelled turn whose
    /// harness is over ends by that alone if a helper keeps the output open.
    ///
    /// Not the calls of a harness that died unasked: they are left to
    /// [`Shared::fail_all_on_death`], which may still look for a stop. A
    /// harness is marked dead before its lines go unsent, so no such report
    /// can begin after the look at it here.
    fn tell(&self, line: String) {
        if !self.send_line(line) && !self.death_reported.load(Ordering::SeqCst) {
            self.fail_all("harness stdin closed");
        }
    }

    /// The harness is over (and marked dead): its writer sends what is queued,
    /// then ends and closes the harness's stdin. The writer cannot tell by
    /// itself, and an open session may hold the dead harness for long.
    fn close_input(&self) {
        // A call queues its line under this lock, after its look at `alive`:
        // none is refused here that was let in.
        let _pending = self.pending.lock();
        *self.out_tx.lock() = None;
    }

    /// The harness went away on its own (its output closed, or its input
    /// broke) and nothing here stopped it: fail its pending calls with
    /// `why`, or with [`HARNESS_SHUTDOWN_MSG`] when the process is stopping.
    ///
    /// A service stop signals the router and its harnesses at once, and the
    /// harness's output can close before the router's signal task marks the
    /// stop. So, unless the router is known to be stopping already, this
    /// waits up to [`STOP_RACE`] for that mark first. Only a harness that
    /// died unasked pays the wait (one the router stops is no longer alive).
    ///
    /// Both the reader and the writer report a death. The first report alone
    /// decides, with its `why`: a later one leaves the calls to it. Only the
    /// router's own shutdown ([`AcpChild::terminate_for_shutdown`]) fails them
    /// before it does.
    ///
    /// The harness is marked dead before the wait: new turns never reach it
    /// (they start a fresh harness, or fail with "harness is not running"),
    /// only the calls it already had wait for the verdict.
    async fn fail_all_on_death(&self, why: &str) {
        let unasked = {
            // Atomic with `AcpChild::try_retire`: retired or died, never both.
            let _pending = self.pending.lock();
            if self.death_reported.load(Ordering::SeqCst) {
                return;
            }
            let unasked = self.alive.swap(false, Ordering::SeqCst);
            self.death_reported.store(unasked, Ordering::SeqCst);
            unasked
        };
        let stopping = match self.shutdown.get() {
            Some(flag) if unasked => flag.stopping_within(STOP_RACE).await,
            _ => false,
        };
        self.fail_all(if stopping { HARNESS_SHUTDOWN_MSG } else { why });
    }

    /// Mark the harness dead and fail its open calls with `why`, in one step:
    /// no death report can begin in between and fail them with its own text.
    fn fail_all(&self, why: &str) {
        let failed: Vec<_> = {
            let mut pending = self.pending.lock();
            self.alive.store(false, Ordering::SeqCst);
            pending.drain().collect()
        };
        for (_, tx) in failed {
            let _ = tx.send(Err(RpcError::internal(why.to_string())));
        }
        if let Some(tools) = self.tools.get() {
            tools.end(why);
        }
    }

    async fn dispatch(&self, line: &str) {
        let msg = match Message::parse_str(line) {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(error = %e, "harness emitted a non JSON-RPC line");
                return;
            }
        };
        match msg {
            Message::Response { id, result } => {
                if let Some(tx) = self.pending.lock().remove(&id) {
                    let _ = tx.send(result);
                }
            }
            Message::Notification { method, params } => {
                if let Some(tools) = self.tools.get() {
                    // The CLI's own notifications, and its commands, are for
                    // its terminal client.
                    tools.note(&params);
                    if method != methods::SESSION_UPDATE
                        || params.get("update").is_some_and(grok::is_command_list)
                    {
                        return;
                    }
                }
                let sub = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .and_then(|sid| self.subscribers.lock().get(sid).cloned());
                if let Some(tx) = sub {
                    // Bounded: a slow consumer applies backpressure to the harness.
                    let _ = tx.send(ChildEvent::Notification { method, params }).await;
                }
            }
            // A Grok session has nothing to ask for: no tools to approve, no
            // files, no terminal. Refused here, no client sees it and it does
            // not count as output of the turn.
            Message::Request { id, method, .. } if self.tools.get().is_some() => {
                let answer = crate::router::headless_answer(&method);
                self.tell(Message::response(id, answer).to_line());
            }
            Message::Request { id, method, params } => {
                let target = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .and_then(|sid| self.subscribers.lock().get(sid).cloned());
                let undelivered = match target {
                    Some(tx) => match tx.send(ChildEvent::Request { id, method, params }).await {
                        Ok(()) => None,
                        Err(mpsc::error::SendError(ChildEvent::Request { id, method, .. })) => {
                            Some((id, method))
                        }
                        Err(_) => None,
                    },
                    None => Some((id, method)),
                };
                if let Some((id, method)) = undelivered {
                    let resp = Message::response(
                        id,
                        Err(RpcError::method_not_found(&format!(
                            "{method} (no client attached)"
                        ))),
                    );
                    self.tell(resp.to_line());
                }
            }
        }
    }
}

/// A harness's writer: sends every outgoing line, until [`Shared::close_input`].
/// Whatever ends it early, a panic included, the open calls fail.
async fn write_lines(
    shared: Arc<Shared>,
    mut lines: mpsc::UnboundedReceiver<String>,
    mut stdin: impl AsyncWrite + Unpin,
) {
    let all_sent = contain("writing to a harness", async {
        while let Some(line) = lines.recv().await {
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                return false;
            }
        }
        true
    });
    if all_sent.await != Some(true) {
        shared.fail_all_on_death("harness stdin closed").await;
    }
}

/// Access-token expiry an Antigravity harness was started with. Set once,
/// before the harness is shared (see [`AcpChild::watch_token`]).
#[derive(Clone, Copy, Debug, Default)]
struct TokenWatch {
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The harness started with a token valid beyond the refresh skew, so it
    /// is retired (and its token renewed unless another path already did)
    /// once that token nears expiry, whatever is on disk by then. A
    /// harness started with an already-expiring token (its renewal failed
    /// softly) is left alone, so a token endpoint outage cannot make every
    /// turn kill and respawn it, until a later renewal lands a newer token
    /// (see [`token_verdict`]). Judged by [`token_renewable`] against the
    /// moment the pre-spawn renewal check started, never a later one.
    renewable: bool,
}

/// Client sessions opened on one harness process (see
/// [`AcpChild::try_begin_session`]).
#[derive(Debug)]
struct Lifecycle {
    /// Sessions currently open on the harness (each holds a [`ChildSessionGuard`]).
    active_sessions: u64,
    /// Sessions ever opened on the harness.
    sessions_opened: u64,
    /// When the last session ended (or the harness started); `None` while
    /// sessions are open.
    idle_since: Option<Instant>,
    /// No new sessions: the harness ends once its last session does.
    draining: bool,
}

/// One open client session on a harness, counted while it lives. Dropping
/// it ends the count (and starts the harness's idle clock at zero).
pub struct ChildSessionGuard {
    child: Arc<AcpChild>,
}

impl ChildSessionGuard {
    pub fn child(&self) -> &Arc<AcpChild> {
        &self.child
    }
}

impl std::fmt::Debug for ChildSessionGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildSessionGuard")
            .field("account_id", &self.child.account_id)
            .finish()
    }
}

impl Drop for ChildSessionGuard {
    fn drop(&mut self) {
        let mut l = self.child.lifecycle.lock();
        l.active_sessions = l.active_sessions.saturating_sub(1);
        if l.active_sessions == 0 {
            l.idle_since = Some(Instant::now());
        }
    }
}

/// Removes a request's entry from the pending map when its caller stops
/// waiting (answered, timed out or dropped), so an abandoned request never
/// counts as in flight.
struct PendingEntry<'a> {
    shared: &'a Shared,
    id: RequestId,
}

impl Drop for PendingEntry<'_> {
    fn drop(&mut self) {
        self.shared.pending.lock().remove(&self.id);
    }
}

/// A running harness process speaking ACP over stdio.
pub struct AcpChild {
    account_id: String,
    provider: SubscriptionProvider,
    home: PathBuf,
    shared: Arc<Shared>,
    next_id: AtomicI64,
    agent_info: Mutex<Value>,
    /// Retired by the manager while idle (see [`HarnessManager::retire_if_idle`]).
    retired: AtomicBool,
    /// Unset for other providers (nothing to watch).
    token: OnceLock<TokenWatch>,
    /// Who a Grok harness was started as (see
    /// [`HarnessManager::signed_in_as_another`]).
    signed_in_as: Option<String>,
    lifecycle: Mutex<Lifecycle>,
    /// The harness answered `session/close` with "method not found".
    close_unsupported: AtomicBool,
    /// Sessions the harness may still hold although their client is gone
    /// (no `session/close`, a failed close, an unanswered `session/new`).
    unclosed_sessions: AtomicU64,
    /// The part of `unclosed_sessions` left by something going wrong (a
    /// failed or unanswered close, an unanswered `session/new`), as opposed
    /// to a harness that simply has no `session/close`.
    abnormal_unclosed_sessions: AtomicU64,
    // Dropping the child kills its whole process group (see [`OwnedChild`]).
    process: tokio::sync::Mutex<OwnedChild>,
}

impl std::fmt::Debug for AcpChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpChild")
            .field("account_id", &self.account_id)
            .field("provider", &self.provider)
            .field("alive", &self.is_alive())
            .finish()
    }
}

impl AcpChild {
    /// Spawn `binary args...` in `home` and wire up the JSON-RPC reader/writer tasks.
    pub fn spawn(
        account_id: &str,
        provider: SubscriptionProvider,
        home: &Path,
        binary: &str,
        args: &[String],
    ) -> AcpResult<Self> {
        let mut cmd = provider_command(provider, binary, home)?;
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = OwnedChild::new(
            cmd.spawn()
                .map_err(|e| AcpError::Harness(format!("failed to spawn `{binary}`: {e}")))?,
        );
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AcpError::Harness("no stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AcpError::Harness("no stdout".into()))?;
        let stderr = child.stderr.take();

        let (shared, out_rx) = Shared::new();
        if provider == SubscriptionProvider::Grok {
            let _ = shared.tools.set(ToolReports::default());
        }
        tokio::spawn(write_lines(shared.clone(), out_rx, stdin));

        // Reader: dispatch responses, notifications and agent→client requests.
        // Whatever ends it, a panic included, the open calls fail.
        let reader_shared = shared.clone();
        let acct = account_id.to_string();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            contain("reading from a harness", async {
                loop {
                    match read_capped_line(&mut reader, &mut buf, MAX_HARNESS_LINE).await {
                        Ok(Some(true)) => {
                            let line = String::from_utf8_lossy(&buf);
                            if !line.trim().is_empty() {
                                reader_shared.dispatch(&line).await;
                            }
                        }
                        Ok(Some(false)) => {
                            tracing::warn!(account = %acct, max = MAX_HARNESS_LINE, "dropped an oversized harness line");
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
                tracing::debug!(account = %acct, "harness stdout closed");
            })
            .await;
            reader_shared.fail_all_on_death("harness exited").await;
            reader_shared.close_input();
        });

        if let Some(stderr) = stderr {
            let acct = account_id.to_string();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut buf = Vec::new();
                while let Ok(Some(ok)) = read_capped_line(&mut reader, &mut buf, 64 * 1024).await {
                    if ok {
                        tracing::debug!(account = %acct, "harness stderr: {}", String::from_utf8_lossy(&buf));
                    }
                }
            });
        }

        Ok(Self {
            account_id: account_id.to_string(),
            provider,
            home: home.to_path_buf(),
            shared,
            next_id: AtomicI64::new(1),
            agent_info: Mutex::new(Value::Null),
            retired: AtomicBool::new(false),
            token: OnceLock::new(),
            signed_in_as: grok_identity(provider, home),
            lifecycle: Mutex::new(Lifecycle {
                active_sessions: 0,
                sessions_opened: 0,
                idle_since: Some(Instant::now()),
                draining: false,
            }),
            close_unsupported: AtomicBool::new(false),
            unclosed_sessions: AtomicU64::new(0),
            abnormal_unclosed_sessions: AtomicU64::new(0),
            process: tokio::sync::Mutex::new(child),
        })
    }

    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn provider(&self) -> SubscriptionProvider {
        self.provider
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn is_alive(&self) -> bool {
        self.shared.alive.load(Ordering::SeqCst)
    }

    /// Whether any request to the harness (e.g. a `session/prompt`) is
    /// still waiting for its answer.
    pub fn has_in_flight(&self) -> bool {
        !self.shared.pending.lock().is_empty()
    }

    /// Whether the manager retired this harness while it was idle. A request
    /// that lost the race against the retirement fails with "harness is not
    /// running" before reaching the harness, so the caller may rebind.
    ///
    /// The router rebinds a session whose binding sees this to the same
    /// account (see `AcpRouter::prompt_session`), unless it moved on or the
    /// account is flagged `needs_signin`. A bound session only ever
    /// sees a retire for the access token ([`AcpChild::token_expiring`]):
    /// the retire of an unused harness
    /// ([`AcpChild::try_retire_when_unused`]) needs zero open sessions, and
    /// every binding holds one.
    pub fn was_retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    /// Mark an idle, live harness as no longer usable. Refused (`false`) while
    /// a request is in flight. Atomic with [`AcpChild::request`]: once this
    /// returns `true`, no new request can reach the harness.
    fn try_retire(&self) -> bool {
        let pending = self.shared.pending.lock();
        if !pending.is_empty() || !self.is_alive() {
            return false;
        }
        self.retired.store(true, Ordering::SeqCst);
        self.shared.alive.store(false, Ordering::SeqCst);
        true
    }

    /// Whether the harness is dead without the manager having retired it, and
    /// its open calls have failed: nobody else ends what is left of it.
    fn died(&self) -> bool {
        // In this order: `terminate` marks the harness dead without the
        // `pending` lock, so maybe in the middle of a `try_retire`.
        // `has_in_flight` waits for that one, and `was_retired` then tells.
        !self.is_alive() && !self.has_in_flight() && !self.was_retired()
    }

    /// Count a new client session on this harness. `None` when the harness
    /// is no longer running or is draining (the caller acquires another).
    /// Atomic with [`AcpChild::try_retire_when_unused`].
    pub fn try_begin_session(self: &Arc<Self>) -> Option<ChildSessionGuard> {
        let mut l = self.lifecycle.lock();
        if !self.is_alive() || l.draining {
            return None;
        }
        l.active_sessions += 1;
        l.sessions_opened += 1;
        l.idle_since = None;
        Some(ChildSessionGuard {
            child: self.clone(),
        })
    }

    /// Mark a live harness that has no open session and no request in flight
    /// as no longer usable. Atomic with [`AcpChild::try_begin_session`] and
    /// [`AcpChild::request`]: once this returns `true`, no new session or
    /// request can reach the harness.
    fn try_retire_when_unused(&self) -> bool {
        let l = self.lifecycle.lock();
        let pending = self.shared.pending.lock();
        if !self.is_alive() || l.active_sessions > 0 || !pending.is_empty() {
            return false;
        }
        self.retired.store(true, Ordering::SeqCst);
        self.shared.alive.store(false, Ordering::SeqCst);
        true
    }

    /// Stop handing out new sessions on this harness.
    fn mark_draining(&self) {
        self.lifecycle.lock().draining = true;
    }

    /// Whether the harness takes no new sessions (see [`HarnessManager`]).
    pub fn is_draining(&self) -> bool {
        self.lifecycle.lock().draining
    }

    /// Client sessions currently open on the harness.
    pub fn active_sessions(&self) -> u64 {
        self.lifecycle.lock().active_sessions
    }

    /// Client sessions ever opened on the harness.
    pub fn sessions_opened(&self) -> u64 {
        self.lifecycle.lock().sessions_opened
    }

    /// How long the harness has had no open session (`None` while it has one).
    pub fn idle_for(&self) -> Option<Duration> {
        self.lifecycle.lock().idle_since.map(|t| t.elapsed())
    }

    /// Sessions the harness may still hold although their client is gone.
    pub fn unclosed_sessions(&self) -> u64 {
        self.unclosed_sessions.load(Ordering::SeqCst)
    }

    /// Sessions left unclosed because something went wrong (see
    /// [`AcpChild::note_unclosed_session`]).
    pub fn abnormal_unclosed_sessions(&self) -> u64 {
        self.abnormal_unclosed_sessions.load(Ordering::SeqCst)
    }

    /// Whether the harness has no `session/close`: it did not advertise
    /// `sessionCapabilities.close`, or answered it with "method not found".
    pub fn close_unsupported(&self) -> bool {
        self.close_unsupported.load(Ordering::SeqCst)
    }

    /// Record a session the harness may still hold because something went
    /// wrong (a failed close, a `session/new` that was never answered).
    pub fn note_unclosed_session(&self) {
        if self.is_alive() {
            self.unclosed_sessions.fetch_add(1, Ordering::SeqCst);
            self.abnormal_unclosed_sessions
                .fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Record a session a harness without `session/close` keeps.
    fn note_unsupported_close(&self) {
        if self.is_alive() {
            self.unclosed_sessions.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The harness process id (while it runs).
    pub async fn pid(&self) -> Option<u32> {
        self.process.lock().await.id()
    }

    /// End `child_sid` inside the harness with ACP `session/close`, so the
    /// harness frees what it holds for it (e.g. `claude-agent-acp` ends the
    /// session's `claude` process). A harness without `session/close` is
    /// asked only once; sessions it cannot close are counted (see
    /// [`AcpChild::unclosed_sessions`]) so the manager can recycle it.
    pub async fn close_session(&self, child_sid: &str) -> CloseOutcome {
        self.close_session_with_timeout(child_sid, SESSION_CLOSE_TIMEOUT)
            .await
    }

    /// [`AcpChild::close_session`] waiting at most `timeout` for the answer.
    pub async fn close_session_with_timeout(
        &self,
        child_sid: &str,
        timeout: Duration,
    ) -> CloseOutcome {
        if !self.is_alive() {
            return CloseOutcome::ChildDead;
        }
        if self.close_unsupported() {
            self.note_unsupported_close();
            return CloseOutcome::Unsupported;
        }
        let r = self
            .request(
                methods::SESSION_CLOSE,
                json!({"sessionId": child_sid}),
                Some(timeout),
            )
            .await;
        if let Some(tools) = self.shared.tools.get() {
            tools.counts.lock().remove(child_sid);
            grok::forget_session(&self.home, child_sid);
        }
        match r {
            Ok(_) => CloseOutcome::Closed,
            Err(e) if e.code == RESOURCE_NOT_FOUND || e.code == codes::SESSION_NOT_FOUND => {
                CloseOutcome::Closed
            }
            Err(_) if !self.is_alive() => CloseOutcome::ChildDead,
            // Advertised but missing: treated like a harness without it.
            Err(e) if e.code == codes::METHOD_NOT_FOUND => {
                self.close_unsupported.store(true, Ordering::SeqCst);
                self.note_unsupported_close();
                CloseOutcome::Unsupported
            }
            Err(e) => {
                tracing::debug!(account = %self.account_id, error = %e, "session/close failed");
                self.note_unclosed_session();
                CloseOutcome::Failed
            }
        }
    }

    /// Stop the harness process and everything it started (SIGTERM, then
    /// SIGKILL after [`TERMINATE_GRACE`]), and reap it. Every holder of this
    /// child then sees `!is_alive()` and rebinds; only call it on an idle
    /// harness (see [`HarnessManager::retire_if_idle`]), since in-flight
    /// requests fail.
    pub async fn terminate(&self) {
        self.shared.alive.store(false, Ordering::SeqCst);
        self.process.lock().await.shutdown(TERMINATE_GRACE).await;
        // Its reader does this too, once the output closes. A helper that got
        // away can hold that open.
        self.shared.close_input();
    }

    /// Read `flag` when this harness dies on its own (see
    /// [`Shared::fail_all_on_death`]). Set once, right after the spawn.
    pub fn watch_shutdown(&self, flag: ShutdownFlag) {
        let _ = self.shared.shutdown.set(flag);
    }

    /// [`AcpChild::terminate`] for the router's shutdown: the pending calls
    /// fail with [`HARNESS_SHUTDOWN_MSG`] at once, before the process is
    /// signalled (so never with "harness exited").
    pub async fn terminate_for_shutdown(&self) {
        self.shared.fail_all(HARNESS_SHUTDOWN_MSG);
        self.terminate().await;
    }

    /// Remember the access-token expiry the harness was started with;
    /// `checked_at` is when its pre-spawn renewal check started (see
    /// [`token_renewable`]). Called once, right after the spawn and before
    /// the harness is shared; a second call is a bug (it panics in debug
    /// builds, and changes nothing in release builds).
    fn watch_token(
        &self,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
        checked_at: chrono::DateTime<chrono::Utc>,
    ) {
        let renewable = token_renewable(expires_at, checked_at);
        let set = self.token.set(TokenWatch {
            expires_at,
            renewable,
        });
        debug_assert!(set.is_ok(), "watch_token called twice");
    }

    /// Whether this Antigravity harness should be retired before its next
    /// turn for its access token (see [`token_verdict`]): the token it was
    /// started with is expired or within the refresh skew (its in-process
    /// refresh would stall on `invalid_scope`), or the harness was left on
    /// such a token by a soft renewal failure and a later renewal has landed
    /// a fresh one. Always `false` for other providers.
    ///
    /// Cheap on the hot path: no I/O while the remembered expiry is clear of
    /// the skew, nor for a renewable harness past it; only a harness left on
    /// an old token reads the home `acp_token.json` (where every renewal and
    /// sign-in writes the new token next to the vault copy) once per turn.
    pub fn token_expiring(&self) -> bool {
        if self.provider != SubscriptionProvider::Antigravity {
            return false;
        }
        let w = self.token.get().copied().unwrap_or_default();
        let on_disk =
            || read_home_credential(self.provider, &self.home).and_then(|(c, _)| c.expires_at);
        token_verdict(w.expires_at, w.renewable, chrono::Utc::now(), on_disk)
            == TokenVerdict::Retire
    }

    /// The `initialize` result reported by the harness.
    pub fn agent_info(&self) -> Value {
        self.agent_info.lock().clone()
    }

    /// `session/new`. A Grok session is opened without tools, and refused
    /// (and closed again) unless it says it has none (see [`crate::grok`]).
    pub async fn new_session(&self, mut params: Value) -> Result<Value, RpcError> {
        let Some(tools) = self.shared.tools.get() else {
            return self.request(methods::SESSION_NEW, params, None).await;
        };
        grok::harden_session(&mut params);
        let created = self.request(methods::SESSION_NEW, params, None).await?;
        let Some(sid) = created.get("sessionId").and_then(Value::as_str) else {
            return Ok(created);
        };
        if let Err(e) = tools.wait(sid, GROK_TOOLS_WAIT).await {
            tracing::warn!(account = %self.account_id, error = %e, "refused a Grok session");
            self.close_session(sid).await;
            return Err(e);
        }
        Ok(created)
    }

    /// `session/prompt`. Its first poll queues it, as [`AcpChild::request`]'s
    /// does. A Grok session gets it as plain text, and none at all once it
    /// has come by a tool.
    pub async fn prompt(&self, mut params: Value) -> Result<Value, RpcError> {
        let Some(tools) = self.shared.tools.get() else {
            return self.request(methods::SESSION_PROMPT, params, None).await;
        };
        let sid = params.get("sessionId").and_then(Value::as_str);
        tools
            .verdict(sid.unwrap_or_default())
            .unwrap_or_else(|| Err(RpcError::internal(GROK_TOOLS_UNKNOWN)))?;
        let model = params
            .pointer("/_meta/model")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(Value::Array(blocks)) = params.get_mut("prompt").map(Value::take) {
            params["prompt"] = Value::Array(grok::plain_prompt(blocks));
        }
        self.send(methods::SESSION_PROMPT, params, None)
            .await
            .map_err(|e| grok::plain_error(e, model.as_deref()))
    }

    /// Send a request and await its response.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, RpcError> {
        let answer = self.send(method, params, timeout).await;
        match self.provider {
            SubscriptionProvider::Grok => answer.map_err(|e| grok::plain_error(e, None)),
            _ => answer,
        }
    }

    /// [`AcpChild::request`] with the harness's error as it came, not put in
    /// the router's words.
    pub(crate) async fn send(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, RpcError> {
        if !self.is_alive() {
            return Err(RpcError::internal("harness is not running"));
        }
        let id = RequestId::Num(self.next_id.fetch_add(1, Ordering::SeqCst));
        let line = Message::request(id.clone(), method, params).to_line();
        let (tx, rx) = oneshot::channel();
        let queued = {
            // Checked, and the line queued, under the pending lock: see
            // `try_retire` and `Shared::close_input`.
            let mut pending = self.shared.pending.lock();
            if !self.is_alive() {
                return Err(RpcError::internal("harness is not running"));
            }
            pending.insert(id.clone(), tx);
            self.shared.send_line(line)
        };
        // From here on the entry leaves the pending map however this ends
        // (answer, timeout, or the caller dropping this future).
        let _entry = PendingEntry {
            shared: &self.shared,
            id,
        };
        if !queued {
            return Err(RpcError::internal("harness stdin closed"));
        }
        let fut = async {
            rx.await
                .unwrap_or_else(|_| Err(RpcError::internal("harness dropped the request")))
        };
        match timeout {
            Some(t) => match tokio::time::timeout(t, fut).await {
                Ok(r) => r,
                Err(_) => Err(RpcError::internal(format!(
                    "harness did not answer `{method}` within {t:?}"
                ))),
            },
            None => fut.await,
        }
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.shared
            .tell(Message::notification(method, params).to_line());
    }

    /// Answer an agent→client request.
    pub fn respond(&self, id: RequestId, result: Result<Value, RpcError>) {
        self.shared.tell(Message::response(id, result).to_line());
    }

    /// Receive every event addressed to `child_session_id` (bounded channel).
    pub fn subscribe(&self, child_session_id: &str) -> mpsc::Receiver<ChildEvent> {
        let (tx, rx) = mpsc::channel(SUBSCRIBER_CAPACITY);
        self.shared
            .subscribers
            .lock()
            .insert(child_session_id.to_string(), tx);
        rx
    }

    /// Queue a barrier behind every event already dispatched to `child_session_id`.
    /// Resolves once the subscriber has consumed them (or immediately if none).
    pub fn flush(&self, child_session_id: &str) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        let sub = self
            .shared
            .subscribers
            .lock()
            .get(child_session_id)
            .cloned();
        match sub {
            Some(s) => match s.try_send(ChildEvent::Flush(tx)) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(ev)) => {
                    // Queue behind the backlog without blocking the caller.
                    tokio::spawn(async move {
                        if let Err(mpsc::error::SendError(ChildEvent::Flush(tx))) = s.send(ev).await
                        {
                            let _ = tx.send(());
                        }
                    });
                }
                Err(mpsc::error::TrySendError::Closed(ChildEvent::Flush(tx))) => {
                    let _ = tx.send(());
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            },
            None => {
                let _ = tx.send(());
            }
        }
        rx
    }

    pub fn unsubscribe(&self, child_session_id: &str) {
        self.shared.subscribers.lock().remove(child_session_id);
    }

    async fn initialize(&self) -> AcpResult<()> {
        let result = self
            .request(
                methods::INITIALIZE,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "clientCapabilities": client_capabilities(self.provider)
                }),
                Some(initialize_timeout(self.provider)),
            )
            .await
            .map_err(|e| AcpError::Harness(format!("initialize failed: {e}")))?;
        if self.provider == SubscriptionProvider::Grok {
            grok::check_version(&result).map_err(AcpError::Harness)?;
        }
        // Antigravity answers prompts only after its personal OAuth method is
        // selected; it reads the token materialized in the home.
        if offers_auth_method(self.provider, &result) {
            self.request(
                methods::AUTHENTICATE,
                json!({"methodId": ANTIGRAVITY_AUTH_METHOD}),
                Some(Duration::from_secs(30)),
            )
            .await
            .map_err(|e| AcpError::Harness(format!("authenticate failed: {e}")))?;
        }
        // ACP: `session/close` may only be sent to agents that advertise it.
        if !supports_session_close(&result) {
            self.close_unsupported.store(true, Ordering::SeqCst);
        }
        *self.agent_info.lock() = result;
        Ok(())
    }
}

/// The `clientCapabilities` the router declares to a `provider`'s harness.
/// `session.notices` only to `claude-agent-acp` and `codex-acp` (both send
/// their user notices, e.g. "Fast mode turned off" or a Codex warning, as
/// `notice` updates once declared, never as reply text): Antigravity's and
/// Muse's banners are read from assistant text (quota, verification), so
/// they are never told to send notices instead. Grok's sessions have no
/// tools, so it is offered no files either.
pub fn client_capabilities(provider: SubscriptionProvider) -> Value {
    let files = provider != SubscriptionProvider::Grok;
    let mut caps = json!({
        "fs": {"readTextFile": files, "writeTextFile": files},
        "terminal": false
    });
    if matches!(
        provider,
        SubscriptionProvider::ClaudeCode | SubscriptionProvider::Codex
    ) {
        caps["session"] = json!({"notices": {}});
    }
    caps
}

/// Whether an `initialize` result advertises `session/close`
/// (`agentCapabilities.sessionCapabilities.close`).
pub fn supports_session_close(init: &Value) -> bool {
    init.pointer("/agentCapabilities/sessionCapabilities/close")
        .is_some_and(|v| !v.is_null())
}

/// What an `initialize` result advertises in
/// `agentCapabilities.promptCapabilities` (`image`, `audio`,
/// `embeddedContext`; each `false` when absent, as ACP defines). A hint
/// only: it never enables routing.
pub fn prompt_capabilities(init: &Value) -> pill_router_core::modality::PromptCaps {
    let caps = init.pointer("/agentCapabilities/promptCapabilities");
    let flag = |k: &str| {
        caps.and_then(|c| c.get(k))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    pill_router_core::modality::PromptCaps {
        image: flag("image"),
        audio: flag("audio"),
        embedded_context: flag("embeddedContext"),
    }
}

/// Whether `initialize` advertised the Antigravity personal OAuth method.
fn offers_auth_method(provider: SubscriptionProvider, init: &Value) -> bool {
    provider == SubscriptionProvider::Antigravity
        && init
            .get("authMethods")
            .and_then(Value::as_array)
            .is_some_and(|m| {
                m.iter()
                    .any(|x| x.get("id").and_then(Value::as_str) == Some(ANTIGRAVITY_AUTH_METHOD))
            })
}

/// Whose sign-in is in a Grok account's `home` (`None` for other providers,
/// and while signed out): see [`grok::identity`].
fn grok_identity(provider: SubscriptionProvider, home: &Path) -> Option<String> {
    if provider != SubscriptionProvider::Grok {
        return None;
    }
    grok::identity(&std::fs::read_to_string(home.join(grok::CREDENTIAL_FILE)).ok()?)
}

/// Connect and request timeout of the pre-spawn Antigravity token renewal.
const ANTIGRAVITY_RENEW_TIMEOUT: Duration = Duration::from_secs(15);

/// Lifetime assumed for an Antigravity access token whose response gives no
/// usable `expires_in` (Google access tokens last one hour).
pub(crate) const DEFAULT_ACCESS_TOKEN_SECS: i64 = 3600;

/// OAuth client used to renew an Antigravity refresh token.
struct RenewClient {
    token_url: String,
    client_id: String,
    client_secret: Option<pill_router_core::SecretString>,
}

/// The client that issued `refresh_token`: the one named in the home's
/// `acp_token.json` when that file holds the same refresh token, else the
/// configured `[signin.antigravity]` client. `None` without a client id.
fn antigravity_issuing_client(
    home: &Path,
    refresh_token: &str,
    configured: Option<&SigninEndpoints>,
) -> Option<RenewClient> {
    let file = read_json(&home.join(ANTIGRAVITY_TOKEN_FILE));
    let field = |k: &str| {
        file.get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    if field("refresh_token").as_deref() == Some(refresh_token)
        && let (Some(token_url), Some(client_id)) = (field("token_uri"), field("client_id"))
    {
        return Some(RenewClient {
            token_url,
            client_id,
            client_secret: field("client_secret").map(pill_router_core::SecretString::new),
        });
    }
    let ep = configured?;
    Some(RenewClient {
        token_url: ep.token_url.clone(),
        client_id: ep.client_id.clone().filter(|id| !id.is_empty())?,
        client_secret: ep.client_secret.clone(),
    })
}

/// Per-account-home lock serializing Antigravity token renewals across the
/// harness manager and the quota poller.
pub(crate) fn antigravity_renew_lock(home: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
        std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
    LOCKS.lock().entry(home.to_path_buf()).or_default().clone()
}

/// Renew an expired (or nearly expired) Antigravity access token before
/// its harness (or a quota probe) starts. Returns the effective credential
/// (the renewed one, else the reconciled vault/home copy; `None` when the
/// account has no credential at all).
///
/// Given an expired `acp_token.json`, Antigravity's ACP server refreshes
/// it itself and asks for every scope it knows about; Google refuses that
/// (`invalid_scope`) for refresh tokens granted before a scope was added,
/// and the server then waits for an interactive browser login until
/// `authenticate` times out. Renewing here first, with the client that
/// issued the refresh token and no `scope` parameter (so Google keeps the
/// original grant), hands the harness a valid token instead.
///
/// A rejected renewal (HTTP 400/401/403) marks the account `needs_signin`
/// and fails at once. Network errors and other statuses only log: the
/// harness is still started and may manage on its own (the reconciled
/// credential is returned unchanged).
///
/// Once the renewal may have been sent it runs to its end, and is stored,
/// even if the caller goes away (`vault` is shared with that task).
pub async fn renew_expiring_antigravity_token(
    config: &ConfigStore,
    db: &Database,
    vault: &Arc<Vault>,
    http: &OutboundClient,
    data_dir: &Path,
    account_id: &str,
) -> AcpResult<Option<OAuthCredential>> {
    renew_expiring_antigravity_token_with_skew(
        config,
        db,
        vault,
        http,
        data_dir,
        account_id,
        crate::credentials::REFRESH_SKEW_SECS,
    )
    .await
}

/// [`renew_expiring_antigravity_token`] renewing once the access token
/// expires within `skew_secs` (instead of the default refresh skew).
pub async fn renew_expiring_antigravity_token_with_skew(
    config: &ConfigStore,
    db: &Database,
    vault: &Arc<Vault>,
    http: &OutboundClient,
    data_dir: &Path,
    account_id: &str,
    skew_secs: i64,
) -> AcpResult<Option<OAuthCredential>> {
    renew_antigravity_token_inner(
        config,
        db,
        vault,
        http,
        data_dir,
        account_id,
        None,
        skew_secs.max(0),
    )
    .await
}

/// Renew the access token `rejected` (the provider just refused it), even if
/// it has not expired yet. When the effective credential no longer carries
/// `rejected` (another caller renewed it meanwhile), that credential is
/// returned without spending the refresh token again.
pub async fn renew_rejected_antigravity_token(
    config: &ConfigStore,
    db: &Database,
    vault: &Arc<Vault>,
    http: &OutboundClient,
    data_dir: &Path,
    account_id: &str,
    rejected: &str,
) -> AcpResult<Option<OAuthCredential>> {
    renew_antigravity_token_inner(
        config,
        db,
        vault,
        http,
        data_dir,
        account_id,
        Some(rejected),
        crate::credentials::REFRESH_SKEW_SECS,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn renew_antigravity_token_inner(
    config: &ConfigStore,
    db: &Database,
    vault: &Arc<Vault>,
    http: &OutboundClient,
    data_dir: &Path,
    account_id: &str,
    rejected: Option<&str>,
    skew_secs: i64,
) -> AcpResult<Option<OAuthCredential>> {
    let provider = SubscriptionProvider::Antigravity;
    let home = account_home(data_dir, provider, account_id);
    // A caller that outlives the account must not bring its home back.
    credential_writes(account_id, || {
        if db.get_account(account_id)?.is_some() {
            create_private_dir(&home)?;
        }
        AcpResult::Ok(())
    })?;
    // One renewal at a time per account home: the harness manager and the
    // quota probe share this path and must not both spend the refresh token.
    let turn = antigravity_renew_lock(&home).lock_owned().await;
    let settings = SigninSettings::from_config_and_env(&config.current().signin);
    let configured = settings.endpoints(provider);
    // Same reconciliation `prepare_home` runs: the newest of vault and home.
    let Some(cred) = crate::credentials::reconcile_home_credential_with(
        db, vault, provider, account_id, &home, configured,
    )?
    else {
        return Ok(None);
    };
    let Some(refresh) = cred.refresh_token.clone() else {
        return Ok(Some(cred));
    };
    if let Some(rejected) = rejected {
        // Someone else already replaced the rejected token: use theirs.
        if cred.access_token.expose() != rejected {
            return Ok(Some(cred));
        }
    } else {
        let Some(expires_at) = cred.expires_at else {
            return Ok(Some(cred));
        };
        let skew = chrono::Duration::seconds(skew_secs);
        if expires_at > chrono::Utc::now() + skew {
            return Ok(Some(cred));
        }
    }
    let Some(client) = antigravity_issuing_client(&home, refresh.expose(), configured) else {
        tracing::warn!(
            account = %account_id,
            "Antigravity access token is expired but no OAuth client is known to renew it"
        );
        return Ok(Some(cred));
    };
    let renewal = AntigravityRenewal {
        db: db.clone(),
        vault: vault.clone(),
        http: http.clone(),
        account_id: account_id.to_string(),
        home,
        configured: configured.cloned(),
        client,
        cred,
        refresh,
    };
    crate::credentials::run_to_end(turn, run_antigravity_renewal(renewal))
        .await
        .unwrap_or_else(|| {
            Err(AcpError::Unavailable(format!(
                "Antigravity token renewal of account `{account_id}` ended unexpectedly"
            )))
        })
}

/// One Antigravity token exchange and what follows from its answer, owning
/// everything it needs to end without its caller.
struct AntigravityRenewal {
    db: Database,
    vault: Arc<Vault>,
    http: OutboundClient,
    account_id: String,
    home: PathBuf,
    /// The `[signin.antigravity]` client.
    configured: Option<SigninEndpoints>,
    /// The client that issued `refresh`.
    client: RenewClient,
    /// The credential being renewed.
    cred: OAuthCredential,
    /// Its refresh token.
    refresh: pill_router_core::SecretString,
}

/// The exchange, the vault store and the home write (or a rejection's
/// bookkeeping), under the lock its caller took. A credential replaced during
/// the exchange is left as it is, and returned.
async fn run_antigravity_renewal(
    renewal: AntigravityRenewal,
) -> AcpResult<Option<OAuthCredential>> {
    let AntigravityRenewal {
        db,
        vault,
        http,
        account_id,
        home,
        configured,
        client,
        cred,
        refresh,
    } = renewal;
    let provider = SubscriptionProvider::Antigravity;
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh.expose()),
        ("client_id", client.client_id.as_str()),
    ];
    if let Some(secret) = &client.client_secret {
        form.push(("client_secret", secret.expose()));
    }
    let sent = match http.post(Destination::Account, &client.token_url) {
        Ok(rb) => rb
            .timeout(ANTIGRAVITY_RENEW_TIMEOUT)
            .header("accept", "application/json")
            .form(&form)
            .send()
            .await
            .map_err(error_text),
        Err(why) => Err(why.to_string()),
    };
    let resp = match sent {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(account = %account_id, error = %e, "Antigravity token renewal failed; continuing with the current token");
            return Ok(Some(cred));
        }
    };
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let summary = crate::pollers::error_summary(&text);
        if matches!(status.as_u16(), 400 | 401 | 403) {
            let why = format!(
                "Antigravity token renewal rejected (HTTP {}): {summary}",
                status.as_u16()
            );
            let replaced = credential_writes(&account_id, || {
                let replaced = replaced_since(&db, &vault, provider, &account_id, &cred)?;
                if replaced.is_none() {
                    let _ = pill_router_core::events::set_account_status_noting_signin(
                        &db,
                        &account_id,
                        "needs_signin",
                        Some(&why),
                        chrono::Utc::now(),
                    );
                    // The explicit verdict quota probes honour (a `needs_signin`
                    // status alone may come from weaker evidence and is retried).
                    let _ = db.set_account_meta(
                        &account_id,
                        crate::credentials::META_RENEWAL_REJECTED,
                        &why,
                    );
                }
                Ok::<_, pill_router_core::CoreError>(replaced)
            })?;
            if replaced.is_some() {
                return Ok(replaced);
            }
            return Err(AcpError::NeedsSignin {
                account_id,
                reason: why,
            });
        }
        tracing::warn!(account = %account_id, status = status.as_u16(), %summary, "Antigravity token renewal failed; continuing with the current token");
        return Ok(Some(cred));
    }
    let v: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            tracing::warn!(account = %account_id, "Antigravity token endpoint returned invalid JSON; continuing with the current token");
            return Ok(Some(cred));
        }
    };
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let Some(access) = s("access_token") else {
        tracing::warn!(account = %account_id, "Antigravity token renewal returned no access_token; continuing with the current token");
        return Ok(Some(cred));
    };
    use pill_router_core::SecretString;
    let now = chrono::Utc::now();
    let fresh = OAuthCredential {
        access_token: SecretString::new(access),
        refresh_token: s("refresh_token")
            .map(SecretString::new)
            .or_else(|| cred.refresh_token.clone()),
        id_token: cred.id_token.clone(),
        // Without a usable `expires_in` the old (past) expiry must not be
        // kept (the harness would treat the new token as expired and
        // refresh itself), and no expiry at all would stop later renewals:
        // assume Google's standard one-hour lifetime.
        expires_at: Some(
            crate::util::num(v.get("expires_in"))
                .filter(|n| *n >= 1.0)
                .and_then(|n| crate::util::secs_from(now, n))
                .unwrap_or_else(|| now + chrono::Duration::seconds(DEFAULT_ACCESS_TOKEN_SECS)),
        ),
        account_ref: cred.account_ref.clone(),
        plan_tier: cred.plan_tier.clone(),
        scopes: OAuthCredential::parse_scope(v.get("scope").and_then(Value::as_str))
            .or_else(|| cred.scopes.clone()),
        email: cred.email.clone(),
        login_ends_at: None,
    };
    // Written straight into the home so the harness sees the new token
    // (and keeps the client that issued the grant, even if Google rotated
    // the refresh token); `prepare_home` then finds both copies equal.
    let mut issuer = configured.unwrap_or_else(|| SigninSettings::default().antigravity);
    issuer.token_url = client.token_url;
    issuer.client_id = Some(client.client_id);
    issuer.client_secret = client.client_secret;
    let replaced = credential_writes(&account_id, || {
        let replaced = replaced_since(&db, &vault, provider, &account_id, &cred)?;
        if replaced.is_none() {
            crate::credentials::store_vault_credential(&db, &vault, &account_id, &fresh)?;
            crate::credentials::write_home(
                &db,
                provider,
                &account_id,
                &home,
                &fresh,
                Some(&issuer),
            )?;
        }
        Ok::<_, pill_router_core::CoreError>(replaced)
    })?;
    if replaced.is_some() {
        return Ok(replaced);
    }
    tracing::info!(account = %account_id, "renewed the Antigravity access token");
    Ok(Some(fresh))
}

/// Harness counters of one account, summed over its live harnesses (the
/// cached one and any still draining). Counts only, never ids or secrets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HarnessAccountMetrics {
    /// Client sessions open on the account's harnesses.
    pub active_sessions: u64,
    /// The account's harnesses that are draining (evicted, still serving).
    pub draining_count: usize,
    /// Sessions the account's harnesses may still hold although their
    /// client is gone (see [`AcpChild::unclosed_sessions`]).
    pub unclosed_sessions: u64,
    /// Of those, the ones left unclosed because something went wrong (see
    /// [`AcpChild::abnormal_unclosed_sessions`]).
    pub abnormal_unclosed_sessions: u64,
}

/// [`HarnessAccountMetrics`] summed over every account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HarnessMetrics {
    pub active_sessions: u64,
    pub draining_count: usize,
    pub unclosed_sessions: u64,
    pub abnormal_unclosed_sessions: u64,
}

/// Spawns and caches one harness process per account.
pub struct HarnessManager {
    config: ConfigStore,
    db: Database,
    vault: Arc<Vault>,
    data_dir: PathBuf,
    /// Pre-spawn Antigravity access-token renewal (see [`HarnessManager::child`]).
    http: OutboundClient,
    children: Mutex<HashMap<String, Arc<AcpChild>>>,
    /// Harnesses evicted from `children` that still serve open sessions;
    /// each ends once its last session does (see [`HarnessManager::after_session_end`]).
    /// Dead ones too, until [`HarnessManager::end_dead`] ends them.
    draining: Mutex<Vec<(String, Arc<AcpChild>)>>,
    /// Harnesses that left both lists to be ended, for
    /// [`HarnessManager::shutdown`] alone. One gets here before it leaves the
    /// others, or under their lock.
    ending: Mutex<Vec<Weak<AcpChild>>>,
    /// Per-account spawn/initialize lock: one slow harness never blocks others.
    init_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Where each account's harness `promptCapabilities` are recorded once
    /// it initializes (see [`prompt_capabilities`]).
    prompt_caps: Option<Arc<pill_router_core::modality::PromptCapsBoard>>,
    /// Where the version each Grok account's CLI reported is noted.
    cli_versions: Option<Arc<pill_router_core::grok::CliVersions>>,
    /// Grok accounts whose models were waited for in vain (see
    /// [`HarnessManager::note_models_read`]). Written under the `children` lock.
    models_unread: Mutex<HashSet<String>>,
    /// Set by [`HarnessManager::shutdown`]: no harness starts after it, and
    /// the stopped ones fail their pending calls with
    /// [`HARNESS_SHUTDOWN_MSG`]. Shared with the proxy (see
    /// [`HarnessManager::with_shutdown`]).
    shutdown: ShutdownFlag,
}

impl HarnessManager {
    pub fn new(
        config: ConfigStore,
        db: Database,
        vault: Arc<Vault>,
        data_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            config,
            db,
            vault,
            data_dir: data_dir.into(),
            http: OutboundClient::new(ANTIGRAVITY_RENEW_TIMEOUT),
            children: Mutex::new(HashMap::new()),
            draining: Mutex::new(Vec::new()),
            ending: Mutex::new(Vec::new()),
            init_locks: Mutex::new(HashMap::new()),
            prompt_caps: None,
            cli_versions: None,
            models_unread: Mutex::default(),
            shutdown: ShutdownFlag::new(),
        }
    }

    /// Share `flag` as this manager's shutdown mark: [`HarnessManager::shutdown`]
    /// sets it, so whoever holds a clone (the proxy) sees the shutdown.
    pub fn with_shutdown(mut self, flag: ShutdownFlag) -> Self {
        self.shutdown = flag;
        self
    }

    /// This manager's shutdown mark.
    pub fn shutdown_flag(&self) -> &ShutdownFlag {
        &self.shutdown
    }

    /// Record each account's harness `promptCapabilities` on `board`.
    pub fn with_prompt_caps(
        mut self,
        board: Arc<pill_router_core::modality::PromptCapsBoard>,
    ) -> Self {
        self.prompt_caps = Some(board);
        self
    }

    /// Note the version each Grok account's CLI reports on `board`.
    pub fn with_cli_versions(mut self, board: Arc<pill_router_core::grok::CliVersions>) -> Self {
        self.cli_versions = Some(board);
        self
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn config(&self) -> &ConfigStore {
        &self.config
    }

    pub fn home(&self, provider: SubscriptionProvider, account_id: &str) -> PathBuf {
        account_home(&self.data_dir, provider, account_id)
    }

    /// Create the account home (0700) and reconcile its credential with the vault.
    /// Claude Code homes also get deny rules for the router's data directory.
    ///
    /// The harness may rotate its own OAuth tokens while it runs. If the
    /// credential file in the home is newer than the vault copy it is synced
    /// back into the vault first; the vault copy is only written into the home
    /// when the home copy is missing or strictly older.
    ///
    /// An account that has left the config gets no home
    /// ([`AcpError::AccountRemoved`]).
    pub fn prepare_home(&self, account: &AccountConfig) -> AcpResult<PathBuf> {
        self.enter_home(account).map(|(_, home)| home)
    }

    /// [`HarnessManager::prepare_home`] for a process that is to run there.
    fn enter_home(&self, account: &AccountConfig) -> AcpResult<(HomeWork, PathBuf)> {
        let home = self.home(account.provider, &account.id);
        // The live `[signin]` config + environment name the OAuth client.
        let settings = SigninSettings::from_config_and_env(&self.config.current().signin);
        let prepare = || {
            create_private_dir(&home)?;
            match account.provider {
                SubscriptionProvider::ClaudeCode => write_claude_settings(&home, &self.data_dir)?,
                SubscriptionProvider::Codex => write_codex_config(&home)?,
                SubscriptionProvider::Antigravity => {
                    write_antigravity_settings(&home)?;
                    create_private_dir(&home.join(ANTIGRAVITY_TMP_DIR))?;
                }
                SubscriptionProvider::Grok => grok::write_settings(&home)?,
                SubscriptionProvider::Muse => {}
            }
            crate::credentials::reconcile_in_turn(
                &self.db,
                &self.vault,
                account.provider,
                &account.id,
                &home,
                settings.endpoints(account.provider),
            )?;
            AcpResult::Ok(())
        };
        let (work, prepared) = unless_removed(&self.config, &account.id, |_| {
            (self.home_work(&account.id), prepare())
        })
        .ok_or_else(|| AcpError::removed(&account.id, AccountWork::HarnessStart))?;
        prepared?;
        Ok((work, home))
    }

    /// Held while a process of the account may write into its home.
    fn home_work(&self, account_id: &str) -> HomeWork {
        HomeWork::new(&self.config, &self.db, &self.data_dir, account_id)
    }

    /// End `child`, which [`HarnessManager::stop`] does not find (any more),
    /// then see to its home. Both happen even if the caller goes away, whoever
    /// else still holds the harness.
    fn end(&self, child: Arc<AcpChild>, work: HomeWork) -> tokio::task::JoinHandle<()> {
        note_ending(&mut self.ending.lock(), &child);
        work.after(async move { child.terminate().await })
    }

    /// [`HarnessManager::end`] for a harness that was just retired (it takes no
    /// request any more), out of whichever list it is in.
    async fn retire(&self, account_id: &str, child: &Arc<AcpChild>) {
        let ended = self.end(child.clone(), self.home_work(account_id));
        self.forget(account_id, child);
        self.draining.lock().retain(|(_, c)| !Arc::ptr_eq(c, child));
        let _ = ended.await;
    }

    /// End what is left of every harness that [`AcpChild::died`]: its process
    /// can still run (its reader panicked, say), or its helpers. Whoever takes
    /// one out of its list ends it, so each is ended once.
    fn end_dead(&self) -> Vec<tokio::task::JoinHandle<()>> {
        let mut ended = Vec::new();
        let mut stays = |account_id: &str, child: &Arc<AcpChild>| {
            let died = child.died();
            if died {
                tracing::info!(account = %account_id, "ending what is left of a dead harness");
                ended.push(self.end(child.clone(), self.home_work(account_id)));
            }
            !died
        };
        self.children.lock().retain(|id, c| stays(id, c));
        self.draining.lock().retain(|(id, c)| stays(id, c));
        ended
    }

    /// See [`renew_expiring_antigravity_token`].
    async fn renew_expiring_antigravity_token(&self, account: &AccountConfig) -> AcpResult<()> {
        renew_expiring_antigravity_token(
            &self.config,
            &self.db,
            &self.vault,
            &self.http,
            &self.data_dir,
            &account.id,
        )
        .await
        .map(|_| ())
    }

    /// `account_id`'s effective Antigravity credential, renewed first when its
    /// access token expires within the refresh skew (see
    /// [`renew_expiring_antigravity_token`]), under the same per-home renewal
    /// lock the harness and pollers use. `None` without any credential.
    pub async fn antigravity_token(&self, account_id: &str) -> AcpResult<Option<OAuthCredential>> {
        renew_expiring_antigravity_token(
            &self.config,
            &self.db,
            &self.vault,
            &self.http,
            &self.data_dir,
            account_id,
        )
        .await
    }

    /// [`HarnessManager::antigravity_token`] renewing once the access token
    /// expires within `skew_secs` (e.g. a longer horizon for leased tokens).
    pub async fn antigravity_token_with_skew(
        &self,
        account_id: &str,
        skew_secs: i64,
    ) -> AcpResult<Option<OAuthCredential>> {
        renew_expiring_antigravity_token_with_skew(
            &self.config,
            &self.db,
            &self.vault,
            &self.http,
            &self.data_dir,
            account_id,
            skew_secs,
        )
        .await
    }

    /// Renew `account_id`'s Antigravity access token after the provider
    /// rejected `rejected` (see [`renew_rejected_antigravity_token`]).
    pub async fn antigravity_token_rejected(
        &self,
        account_id: &str,
        rejected: &str,
    ) -> AcpResult<Option<OAuthCredential>> {
        renew_rejected_antigravity_token(
            &self.config,
            &self.db,
            &self.vault,
            &self.http,
            &self.data_dir,
            account_id,
            rejected,
        )
        .await
    }

    fn live(&self, account_id: &str) -> Option<Arc<AcpChild>> {
        self.children
            .lock()
            .get(account_id)
            .filter(|c| c.is_alive() && !c.is_draining())
            .cloned()
    }

    /// The live, cached harness of `account_id`, without spawning one.
    pub fn current(&self, account_id: &str) -> Option<Arc<AcpChild>> {
        self.live(account_id)
    }

    /// Whether the account's models were waited for in vain, and not read
    /// since.
    pub(crate) fn models_unread(&self, account_id: &str) -> bool {
        self.models_unread.lock().contains(account_id)
    }

    /// Note whether `child` had its account's models read in time. Nothing
    /// for a harness that is no longer the account's: after
    /// [`HarnessManager::stop`] the id may be another account's.
    pub(crate) fn note_models_read(&self, child: &Arc<AcpChild>, read: bool) {
        let id = child.account_id();
        let children = self.children.lock();
        if !children.get(id).is_some_and(|c| Arc::ptr_eq(c, child)) {
            return;
        }
        let mut unread = self.models_unread.lock();
        if read {
            unread.remove(id);
        } else {
            unread.insert(id.to_string());
        }
    }

    fn init_lock(&self, account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.init_locks
            .lock()
            .entry(account_id.to_string())
            .or_default()
            .clone()
    }

    /// The live harness for `account`, spawning (or respawning) it when needed.
    ///
    /// An idle Antigravity harness due to be retired for its access token
    /// (see [`AcpChild::token_expiring`]) is retired first and respawned on
    /// the current, renewed if need be, token; one serving a request is
    /// returned untouched, so an active turn is never killed.
    ///
    /// An account that leaves the config during the start ends with
    /// [`AcpError::AccountRemoved`], whatever went wrong on the way, and
    /// leaves neither a harness nor a home behind.
    pub async fn child(&self, account: &AccountConfig) -> AcpResult<Arc<AcpChild>> {
        // An exiting process starts no harness.
        self.refuse_if_shutting_down()?;
        if let Some(c) = self.live(&account.id)
            && !c.token_expiring()
            && !Self::signed_in_as_another(&c)
        {
            return Ok(c);
        }
        self.start_child(account).await.map_err(|e| {
            if self.shutdown.is_set() || configured(&self.config, &account.id) {
                return e;
            }
            tracing::debug!(account = %account.id, error = %e, "account removed during its harness start");
            AcpError::removed(&account.id, AccountWork::HarnessStart)
        })
    }

    /// [`HarnessManager::child`] without a harness ready to use.
    async fn start_child(&self, account: &AccountConfig) -> AcpResult<Arc<AcpChild>> {
        let lock = self.init_lock(&account.id);
        let _guard = lock.lock().await;
        self.refuse_if_shutting_down()?;
        if let Some(c) = self.live(&account.id)
            && Self::signed_in_as_another(&c)
        {
            // Its open sessions end on it; new ones get the new sign-in.
            self.drain(&account.id, &c);
            self.retire_unused(&account.id, &c, "signed in again").await;
        }
        if let Some(c) = self.live(&account.id) {
            if !c.token_expiring() || !c.try_retire() {
                return Ok(c);
            }
            self.retire(&account.id, &c).await;
            tracing::info!(account = %account.id, "retired an idle Antigravity harness for its access token");
        }
        // Taken before the renewal check: the harness's token is judged
        // against it (see [`token_renewable`]), not after the spawn.
        let checked_at = chrono::Utc::now();
        if account.provider == SubscriptionProvider::Antigravity {
            self.renew_expiring_antigravity_token(account).await?;
        }
        let (work, home) = self.enter_home(account)?;
        let bin = self.config.current().harness.binary_for(account.provider);
        let spawned = AcpChild::spawn(&account.id, account.provider, &home, &bin.path, &bin.args);
        let child = match spawned {
            Ok(child) => Arc::new(child),
            Err(e) => {
                work.finish().await;
                return Err(e);
            }
        };
        child.watch_shutdown(self.shutdown.clone());
        if account.provider == SubscriptionProvider::Antigravity {
            child.watch_token(
                read_home_credential(account.provider, &home).and_then(|(c, _)| c.expires_at),
                checked_at,
            );
        }
        if let Err(e) = child.initialize().await {
            // A failed cold start leaves no process (or helper) behind.
            let _ = self.end(child, work).await;
            return Err(e);
        }
        // Checked under the `children` lock, which `shutdown` takes after it
        // sets the mark: either that drain sees this harness, or this sees
        // the mark. A shutdown that began during the cold start already
        // stopped every harness it could see, so this one would outlive it.
        // The same goes for a removal, which takes the account out of the
        // config before its `stop` takes this lock.
        let (shutting_down, removed, replaced) = {
            let mut children = self.children.lock();
            let down = self.shutdown.is_set();
            let removed = !configured(&self.config, &account.id);
            let mut replaced = false;
            if !down && !removed {
                if let Some(board) = &self.prompt_caps {
                    board.set(account.id.clone(), prompt_capabilities(&child.agent_info()));
                }
                if account.provider == SubscriptionProvider::Grok
                    && let Some(board) = &self.cli_versions
                    && let Some(v) = grok::reported_version(&child.agent_info())
                {
                    board.set(&account.id, v);
                }
                // A dead one, which an open session may still hold. It stays
                // in sight until `end_dead` ends it.
                if let Some(old) = children.insert(account.id.clone(), child.clone())
                    && !old.was_retired()
                {
                    self.draining.lock().push((account.id.clone(), old));
                    replaced = true;
                }
            }
            (down, removed, replaced)
        };
        if replaced {
            // Not waited for: the new one is ready.
            drop(self.end_dead());
        }
        if shutting_down {
            child.shared.fail_all(HARNESS_SHUTDOWN_MSG);
            let _ = self.end(child, work).await;
            return Err(AcpError::Harness(HARNESS_SHUTDOWN_MSG.into()));
        }
        if removed {
            let _ = self.end(child, work).await;
            return Err(AcpError::removed(&account.id, AccountWork::HarnessStart));
        }
        Ok(child)
    }

    /// Whether a Grok harness was started on another sign-in than its home
    /// holds now: the account was signed in again as someone else, for the
    /// first time, or out. (A sign-in of the same person needs no restart:
    /// the CLI reads its own file again.)
    fn signed_in_as_another(c: &AcpChild) -> bool {
        c.provider == SubscriptionProvider::Grok
            && c.signed_in_as != grok_identity(c.provider, &c.home)
    }

    /// Store what an ACP-only provider's CLI has made of its sign-in since
    /// (it renews its own tokens) in the vault. Nothing for an account that
    /// has left the config.
    pub fn save_home_credential(&self, account: &AccountConfig) -> AcpResult<()> {
        let home = self.home(account.provider, &account.id);
        unless_removed(&self.config, &account.id, |_| {
            crate::credentials::reconcile_in_turn(
                &self.db,
                &self.vault,
                account.provider,
                &account.id,
                &home,
                None,
            )
        })
        .transpose()?;
        Ok(())
    }

    fn refuse_if_shutting_down(&self) -> AcpResult<()> {
        if self.shutdown.is_set() {
            return Err(AcpError::Harness(HARNESS_SHUTDOWN_MSG.into()));
        }
        Ok(())
    }

    /// A live harness for `account` with one more client session counted on
    /// it. A harness retired or set draining between the lookup and the
    /// count is skipped and another acquired, so recycling never surfaces as
    /// a spurious "harness is not running". A harness that reaches
    /// `acp.max_sessions_per_harness` with this session starts draining:
    /// later sessions get a fresh harness.
    pub async fn acquire_session_child(
        &self,
        account: &AccountConfig,
    ) -> AcpResult<ChildSessionGuard> {
        for _ in 0..ACQUIRE_ATTEMPTS {
            let child = self.child(account).await?;
            let Some(guard) = child.try_begin_session() else {
                continue;
            };
            let cap = self.config.current().acp.max_sessions_per_harness;
            if cap > 0 && child.sessions_opened() >= cap {
                self.drain(&account.id, &child);
                tracing::info!(account = %account.id, sessions = cap, "harness reached its session cap; draining");
            }
            return Ok(guard);
        }
        Err(AcpError::Harness(
            "harness is not running (recycled while acquiring)".into(),
        ))
    }

    /// Evict `child` from the cache and keep it as draining: it takes no new
    /// sessions and ends once its last one does. One step under the `children`
    /// lock, so a [`HarnessManager::stop`] beside it finds the harness in one
    /// place or the other. Nothing takes the two locks the other way round.
    fn drain(&self, account_id: &str, child: &Arc<AcpChild>) {
        let mut children = self.children.lock();
        child.mark_draining();
        // Else it is draining already, or whoever took it out ends it.
        if children
            .get(account_id)
            .is_some_and(|c| Arc::ptr_eq(c, child))
        {
            children.remove(account_id);
            // One that just died too, for `end_dead`; a retired one is being
            // ended.
            if !child.was_retired() {
                let mut draining = self.draining.lock();
                draining.push((account_id.to_string(), child.clone()));
            }
        }
    }

    /// Retire and stop `child` if it has no open session and no request in
    /// flight. Returns whether it was stopped.
    async fn retire_unused(&self, account_id: &str, child: &Arc<AcpChild>, why: &str) -> bool {
        if !child.try_retire_when_unused() {
            return false;
        }
        self.retire(account_id, child).await;
        tracing::info!(account = %account_id, reason = why, "recycled a harness");
        true
    }

    /// Recycle policy, run after one client session on `child` ended (its
    /// `session/close` sent and its [`ChildSessionGuard`] dropped):
    ///
    /// - a harness left with a session after something went wrong (a failed
    ///   or unanswered close, an unanswered `session/new`) is stopped as soon
    ///   as it is unused;
    /// - a harness that reached `acp.max_unclosed_sessions_per_harness`
    ///   unclosed sessions (including those of a harness without
    ///   `session/close`, which otherwise stays warm) drains;
    /// - a harness past `acp.max_sessions_per_harness` drains;
    /// - a draining harness is stopped once unused.
    pub async fn after_session_end(&self, account_id: &str, child: &Arc<AcpChild>) {
        if !child.is_alive() {
            // Not waited for: nobody uses them.
            drop(self.end_dead());
            return;
        }
        let acp = self.config.current().acp.clone();
        let unclosed = child.unclosed_sessions();
        let abnormal = child.abnormal_unclosed_sessions();
        let generational = acp.max_sessions_per_harness > 0
            && child.sessions_opened() >= acp.max_sessions_per_harness;
        let dirty_cap = unclosed > 0
            && acp.max_unclosed_sessions_per_harness > 0
            && unclosed >= acp.max_unclosed_sessions_per_harness;
        if (generational || dirty_cap) && !child.is_draining() {
            self.drain(account_id, child);
            tracing::info!(account = %account_id, unclosed, "harness draining");
        }
        if abnormal > 0 {
            self.retire_unused(account_id, child, "unclosed sessions")
                .await;
        } else if child.is_draining() {
            self.retire_unused(account_id, child, "drained").await;
        }
    }

    /// Stop every harness that has had no open session for at least
    /// `max_idle` (and every unused draining one). A harness with an open
    /// session (e.g. an idle multi-turn ACP client) is never touched.
    /// Returns how many were stopped, without the dead ones it clears away
    /// (see [`HarnessManager::end_dead`]).
    pub async fn prune_idle_harnesses(&self, max_idle: Duration) -> usize {
        futures::future::join_all(self.end_dead()).await;
        let mut candidates: Vec<(String, Arc<AcpChild>)> = self
            .children
            .lock()
            .iter()
            .map(|(k, c)| (k.clone(), c.clone()))
            .collect();
        candidates.extend(self.draining.lock().iter().cloned());
        let mut stopped = 0;
        for (id, c) in candidates {
            let idle = c.idle_for().is_some_and(|d| d >= max_idle);
            if (idle || c.is_draining()) && self.retire_unused(&id, &c, "idle").await {
                stopped += 1;
            }
        }
        stopped
    }

    /// Every live harness (cached or draining) with its account and
    /// whether it is draining, read without waiting on any harness.
    fn live_harnesses(&self) -> Vec<(String, Arc<AcpChild>, bool)> {
        let mut out: Vec<(String, Arc<AcpChild>, bool)> = self
            .children
            .lock()
            .iter()
            .filter(|(_, c)| c.is_alive())
            .map(|(id, c)| (id.clone(), c.clone(), false))
            .collect();
        for (id, c) in self.draining.lock().iter() {
            if c.is_alive() && !out.iter().any(|(_, o, _)| Arc::ptr_eq(o, c)) {
                out.push((id.clone(), c.clone(), true));
            }
        }
        out
    }

    /// Harness counters of `account_id` (see [`HarnessAccountMetrics`]).
    /// Never blocks on a harness.
    pub fn account_metrics(&self, account_id: &str) -> HarnessAccountMetrics {
        let mut m = HarnessAccountMetrics::default();
        for (_, c, draining) in self
            .live_harnesses()
            .into_iter()
            .filter(|(id, _, _)| id == account_id)
        {
            m.active_sessions += c.active_sessions();
            m.draining_count += usize::from(draining);
            m.unclosed_sessions += c.unclosed_sessions();
            m.abnormal_unclosed_sessions += c.abnormal_unclosed_sessions();
        }
        m
    }

    /// Harness counters over every account (see [`HarnessMetrics`]). Never
    /// blocks on a harness.
    pub fn metrics(&self) -> HarnessMetrics {
        let mut m = HarnessMetrics::default();
        for (_, c, draining) in self.live_harnesses() {
            m.active_sessions += c.active_sessions();
            m.draining_count += usize::from(draining);
            m.unclosed_sessions += c.unclosed_sessions();
            m.abnormal_unclosed_sessions += c.abnormal_unclosed_sessions();
        }
        m
    }

    /// Live harnesses that are draining (evicted, still serving sessions).
    pub fn draining_count(&self) -> usize {
        self.draining
            .lock()
            .iter()
            .filter(|(_, c)| c.is_alive())
            .count()
    }

    /// Drop `child` from the cache if it is still the one cached for `account_id`.
    fn forget(&self, account_id: &str, child: &Arc<AcpChild>) {
        let mut children = self.children.lock();
        if children
            .get(account_id)
            .is_some_and(|c| Arc::ptr_eq(c, child))
        {
            children.remove(account_id);
        }
    }

    /// Retire `child` (the harness of `account_id`) if no request is in
    /// flight on it: it leaves the cache and its process is stopped, so the
    /// next [`HarnessManager::child`] call renews the token and respawns.
    /// Returns `false`, leaving the harness alone, while it serves a request.
    pub async fn retire_if_idle(&self, account_id: &str, child: &Arc<AcpChild>) -> bool {
        let lock = self.init_lock(account_id);
        let _guard = lock.lock().await;
        if !child.try_retire() {
            return false;
        }
        self.retire(account_id, child).await;
        tracing::info!(account = %account_id, "retired an idle harness");
        true
    }

    /// Whether a harness process is live for `account_id` (non-blocking),
    /// including one that is draining: it still uses the account's
    /// credential, so the credential must not be rotated under it.
    pub fn is_live(&self, account_id: &str) -> bool {
        let cached = self
            .children
            .lock()
            .get(account_id)
            .is_some_and(|c| c.is_alive());
        cached
            || self
                .draining
                .lock()
                .iter()
                .any(|(id, c)| id == account_id && c.is_alive())
    }

    /// Account ids with a live harness process (cached or draining).
    pub async fn running(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .children
            .lock()
            .iter()
            .filter(|(_, c)| c.is_alive())
            .map(|(k, _)| k.clone())
            .collect();
        ids.extend(
            self.draining
                .lock()
                .iter()
                .filter(|(_, c)| c.is_alive())
                .map(|(k, _)| k.clone()),
        );
        ids.sort();
        ids.dedup();
        ids
    }

    /// Stop one account's harness (e.g. after removal or sign-out), and
    /// everything it started. The prompt capabilities it advertised go too:
    /// the next harness started for the account reports its own. So does the
    /// note that its models were waited for in vain: an account added again
    /// under this id gets its own wait.
    pub async fn stop(&self, account_id: &str) {
        let mut children: Vec<Arc<AcpChild>> = {
            let mut children = self.children.lock();
            // Under the lock a starting harness reports its own in.
            if let Some(board) = &self.prompt_caps {
                board.remove(account_id);
            }
            self.models_unread.lock().remove(account_id);
            let found = children.remove(account_id);
            if let Some(c) = &found {
                note_ending(&mut self.ending.lock(), c);
            }
            found.into_iter().collect()
        };
        self.draining.lock().retain(|(id, c)| {
            if id == account_id {
                note_ending(&mut self.ending.lock(), c);
                children.push(c.clone());
                false
            } else {
                true
            }
        });
        futures::future::join_all(children.iter().map(|c| c.terminate())).await;
    }

    /// Stop every harness process (cached, draining or already being ended,
    /// which this then waits for), and everything they
    /// started, for the router's shutdown: the shutdown mark is set first, so
    /// the requests this cuts are known as the router's own doing (see
    /// [`ShutdownFlag`]), no harness starts after it, and the pending calls
    /// fail with [`HARNESS_SHUTDOWN_MSG`].
    pub async fn shutdown(&self) {
        self.shutdown.set();
        let mut children: Vec<Arc<AcpChild>> =
            self.children.lock().drain().map(|(_, c)| c).collect();
        children.extend(self.draining.lock().drain(..).map(|(_, c)| c));
        children.extend(self.ending.lock().iter().filter_map(Weak::upgrade));
        futures::future::join_all(children.iter().map(|c| c.terminate_for_shutdown())).await;
    }
}

/// Add `child` to [`HarnessManager`]'s `ending`, and drop who is gone.
fn note_ending(ending: &mut Vec<Weak<AcpChild>>, child: &Arc<AcpChild>) {
    ending.retain(|c| c.strong_count() > 0);
    ending.push(Arc::downgrade(child));
}

/// Whether a harness started with an access token expiring at `expires_at`
/// is retired once that token nears expiry ([`TokenWatch::renewable`]):
/// the token was clear of the refresh skew at `checked_at`, when the
/// pre-spawn renewal check started.
///
/// Judged at `checked_at`, not when the harness is watched: the renewal
/// check (its own `now`, at or after `checked_at`) leaves a token clear of
/// the skew alone, and home preparation and the spawn take time after it.
/// Judged at the later moment, a token that crossed the skew in between
/// was neither renewed nor watched, so its harness was never retired and
/// its in-process refresh stalled once the token expired.
///
/// A renewed token is clear of it (it expires after `checked_at` plus its
/// lifetime); an expired or expiring token whose renewal failed softly is
/// not, unless it crossed the skew only after `checked_at` (waiting for the
/// renewal lock): then the next turn retires the harness once more and its
/// respawn, after that renewal fails too, is left alone.
fn token_renewable(
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
    checked_at: chrono::DateTime<chrono::Utc>,
) -> bool {
    let skew = chrono::Duration::seconds(crate::credentials::REFRESH_SKEW_SECS);
    expires_at.is_some_and(|t| t > checked_at + skew)
}

/// What [`AcpChild::token_expiring`] makes of a harness's watched token.
#[derive(Debug, PartialEq, Eq)]
enum TokenVerdict {
    /// Keep the harness.
    Keep,
    /// Retire it (once idle) and respawn it on the current credential.
    Retire,
}

/// The verdict on a harness started with a token expiring at `remembered`
/// (`renewable` per [`token_renewable`]), at `now`. `on_disk` reads the
/// expiry of the home credential; it is called only for a harness left on
/// an old token whose remembered expiry is within the refresh skew, so a
/// harness on a valid token costs no I/O.
///
/// - A renewable harness is retired once its token nears expiry, whatever
///   the home credential holds: the router's renewals (at spawn, by the
///   quota poller, for a grant lease, of a rejected token) and sign-ins
///   write a fresh token there too, but the running harness keeps the one
///   it was started with, and its in-process refresh would run on that old
///   grant. Its respawn starts on the current token, renewing it only if no
///   other path did.
/// - A harness left on an expired or expiring token by a soft renewal
///   failure is kept while renewal keeps failing (no newer token), so an
///   outage cannot make every turn respawn it. Once the home credential
///   holds a token clear of the skew (so later than its own, which is
///   within it: a renewal by the quota poller or another spawn, or a
///   sign-in, landed), it is retired: the harness would stay on its dead
///   token otherwise. Its respawn starts on that token and is renewable.
/// - No expiry known: nothing to watch.
fn token_verdict(
    remembered: Option<chrono::DateTime<chrono::Utc>>,
    renewable: bool,
    now: chrono::DateTime<chrono::Utc>,
    on_disk: impl FnOnce() -> Option<chrono::DateTime<chrono::Utc>>,
) -> TokenVerdict {
    let deadline = now + chrono::Duration::seconds(crate::credentials::REFRESH_SKEW_SECS);
    if !remembered.is_some_and(|t| t <= deadline) {
        return TokenVerdict::Keep;
    }
    if renewable || on_disk().is_some_and(|t| t > deadline) {
        TokenVerdict::Retire
    } else {
        TokenVerdict::Keep
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_are_declared_only_to_claude_code_and_codex() {
        for p in [
            SubscriptionProvider::ClaudeCode,
            SubscriptionProvider::Codex,
        ] {
            assert_eq!(
                client_capabilities(p)["session"]["notices"],
                json!({}),
                "{p:?}"
            );
        }
        for p in [
            SubscriptionProvider::Antigravity,
            SubscriptionProvider::Muse,
        ] {
            let caps = client_capabilities(p);
            assert!(caps.get("session").is_none(), "{p:?}: {caps}");
            assert_eq!(caps["terminal"], false);
        }
    }

    #[test]
    fn a_token_clear_of_the_skew_when_checked_is_renewable_however_slow_the_spawn() {
        let skew = crate::credentials::REFRESH_SKEW_SECS;
        let now = chrono::Utc::now();
        let secs = chrono::Duration::seconds;
        // Checked 10 s ago, with 305 s left then: not renewed (clear of the
        // skew), and renewable although it is within the skew by now.
        let checked_at = now - secs(10);
        assert!(token_renewable(Some(now + secs(295)), checked_at));
        // A renewed token: clear of it by its lifetime.
        assert!(token_renewable(Some(now + secs(3599)), checked_at));
        assert!(token_renewable(Some(now + secs(skew + 2)), now));
        // Expired, or within the skew when checked (its renewal failed
        // softly): left alone.
        assert!(!token_renewable(Some(now - secs(600)), now));
        assert!(!token_renewable(Some(checked_at + secs(skew)), checked_at));
        assert!(!token_renewable(
            Some(checked_at + secs(skew - 1)),
            checked_at
        ));
        // Clear of the skew when checked, crossing it only while the
        // renewal waited for its lock (here 2 s later), then failing softly:
        // renewable (one more retire on the next turn; that respawn is left
        // alone), never a harness that can't be retired.
        let renewal_check = checked_at + secs(2);
        let crossed = checked_at + secs(skew + 1);
        assert!(crossed <= renewal_check + secs(skew));
        assert!(token_renewable(Some(crossed), checked_at));
        // No expiry known: nothing to watch.
        assert!(!token_renewable(None, now));
    }

    #[test]
    fn a_harness_left_on_an_old_token_is_retired_only_once_a_newer_one_lands() {
        use TokenVerdict::{Keep, Retire};
        let skew = crate::credentials::REFRESH_SKEW_SECS;
        let now = chrono::Utc::now();
        let secs = chrono::Duration::seconds;
        let no_io = || -> Option<chrono::DateTime<chrono::Utc>> { panic!("read the disk") };
        let disk = |t: Option<chrono::DateTime<chrono::Utc>>| move || t;

        // A remembered expiry clear of the skew, or none: kept, no I/O.
        for renewable in [true, false] {
            let clear = Some(now + secs(skew + 1));
            assert_eq!(token_verdict(clear, renewable, now, no_io), Keep);
            assert_eq!(token_verdict(None, renewable, now, no_io), Keep);
        }

        // Renewable, nearing expiry: retired without reading the disk, even
        // when another path (a grant lease, the quota poller, a sign-in)
        // already put a fresh token there: the harness still runs on its own.
        for near in [now + secs(skew), now + secs(skew - 10), now - secs(600)] {
            assert_eq!(token_verdict(Some(near), true, now, no_io), Retire);
        }

        let fresh = now + secs(3599);
        // Left on an expired or expiring token: kept while renewal keeps
        // failing (the same token on disk, an unreadable one, or one no
        // later than its own) ...
        for old in [now - secs(600), now + secs(120)] {
            let old = Some(old);
            assert_eq!(token_verdict(old, false, now, disk(old)), Keep);
            assert_eq!(token_verdict(old, false, now, disk(None)), Keep);
            let older = old.map(|t| t - secs(60));
            assert_eq!(token_verdict(old, false, now, disk(older)), Keep);
            // ... or once a newer token lands still inside the skew ...
            let short = Some(now + secs(skew));
            assert_eq!(token_verdict(old, false, now, disk(short)), Keep);
            // ... and retired once a newer one clear of it lands.
            assert_eq!(token_verdict(old, false, now, disk(Some(fresh))), Retire);
            let just_clear = Some(now + secs(skew + 1));
            assert_eq!(token_verdict(old, false, now, disk(just_clear)), Retire);
        }
    }

    #[test]
    fn prompt_capabilities_are_read_from_initialize() {
        let init = json!({"protocolVersion": 1, "agentCapabilities": {
            "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
            "sessionCapabilities": {"close": {}}
        }});
        let caps = prompt_capabilities(&init);
        assert!(caps.image && !caps.audio && caps.embedded_context);
        assert_eq!(caps.advertised().names(), vec!["image"]);
        // Absent (or not a bool): false, as ACP defines.
        let caps = prompt_capabilities(&json!({"agentCapabilities": {
            "promptCapabilities": {"audio": "yes"}
        }}));
        assert_eq!(caps, pill_router_core::modality::PromptCaps::default());
        assert_eq!(
            prompt_capabilities(&Value::Null),
            pill_router_core::modality::PromptCaps::default()
        );
    }

    #[test]
    fn claude_settings_deny_the_data_dir_and_keep_existing_settings() {
        let d = tempfile::tempdir().unwrap();
        let data = d.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let home = data.join("homes/claude_code/a1");
        let settings = home.join(".claude/settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(
            &settings,
            r#"{"model": "keep-me", "permissions": {"deny": ["Bash(rm *)"], "allow": ["Read(./x)"]}}"#,
        )
        .unwrap();
        write_claude_settings(&home, &data).unwrap();
        write_claude_settings(&home, &data).unwrap();
        let v: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
        assert_eq!(v["model"], "keep-me");
        assert_eq!(v["permissions"]["allow"][0], "Read(./x)");
        let deny: Vec<&str> = v["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(deny.contains(&"Bash(rm *)"));
        let root = data.canonicalize().unwrap().display().to_string();
        for tool in ["Read", "Grep", "Glob", "Edit", "Write"] {
            let rule = format!("{tool}(/{root}/**)");
            assert_eq!(deny.iter().filter(|r| **r == rule).count(), 1, "{rule}");
            assert!(deny.contains(&format!("{tool}(/{root}/private/**)").as_str()));
            assert!(deny.contains(&format!("{tool}(/{root}/homes/**)").as_str()));
        }
        assert!(deny.contains(&format!("Bash(*{root}*)").as_str()));
    }

    #[test]
    fn sanitizes_ids() {
        assert_eq!(sanitize_component("acct-1"), "acct-1");
        assert_eq!(sanitize_component("../x"), ".._x");
        assert_eq!(sanitize_component(".."), "_");
        assert_eq!(sanitize_component("a/b c"), "a_b_c");
        let p = account_home(Path::new("/d"), SubscriptionProvider::Codex, "x");
        assert_eq!(p, PathBuf::from("/d/homes/codex/x"));
    }

    #[cfg(unix)]
    #[test]
    fn materializes_native_formats() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let cred = OAuthCredential {
            access_token: "at".into(),
            refresh_token: Some("rt".into()),
            id_token: Some("it".into()),
            expires_at: Some(chrono::Utc::now()),
            account_ref: Some("acct-ref".into()),
            plan_tier: None,
            scopes: None,
            email: None,
            login_ends_at: None,
        };
        let p = materialize_credential(SubscriptionProvider::ClaudeCode, d.path(), &cred).unwrap();
        let v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["claudeAiOauth"]["accessToken"], "at");
        assert_eq!(
            v["claudeAiOauth"]["scopes"],
            json!(SigninSettings::default().claude_code.scopes)
        );
        assert!(v["claudeAiOauth"]["expiresAt"].is_i64());
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let p = materialize_credential(SubscriptionProvider::Codex, d.path(), &cred).unwrap();
        let v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["tokens"]["account_id"], "acct-ref");
        assert_eq!(v["tokens"]["refresh_token"], "rt");
    }

    #[tokio::test]
    async fn capped_lines() {
        let data = b"short\n0123456789abcdef\nok\nlast".to_vec();
        let mut r = tokio::io::BufReader::with_capacity(4, &data[..]);
        let mut buf = Vec::new();
        assert_eq!(
            read_capped_line(&mut r, &mut buf, 8).await.unwrap(),
            Some(true)
        );
        assert_eq!(buf, b"short");
        assert_eq!(
            read_capped_line(&mut r, &mut buf, 8).await.unwrap(),
            Some(false)
        );
        assert!(buf.is_empty());
        assert_eq!(
            read_capped_line(&mut r, &mut buf, 8).await.unwrap(),
            Some(true)
        );
        assert_eq!(buf, b"ok");
        assert_eq!(
            read_capped_line(&mut r, &mut buf, 8).await.unwrap(),
            Some(true)
        );
        assert_eq!(buf, b"last");
        assert_eq!(read_capped_line(&mut r, &mut buf, 8).await.unwrap(), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scrubbed_command_does_not_leak_router_env() {
        // `cargo test` runs this process with CARGO_* variables set: they are
        // the sentinel that must not reach the child.
        let d = tempfile::tempdir().unwrap();
        let mut cmd = scrubbed_command("/usr/bin/env", d.path());
        let envs: Vec<String> = cmd
            .as_std()
            .get_envs()
            .map(|(k, _)| k.to_string_lossy().to_string())
            .collect();
        for k in &envs {
            assert!(
                ENV_PASSTHROUGH.contains(&k.as_str())
                    || ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"]
                        .contains(&k.as_str()),
                "unexpected env {k}"
            );
        }
        let out = cmd.output().await.unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains(&format!("HOME={}", d.path().display())));
        assert!(!text.contains("PILL_ROUTER_MASTER_KEY"));
        assert!(
            !text.contains("CARGO_PKG_NAME"),
            "cargo test env leaked: {text}"
        );
    }

    fn env_of(cmd: &Command) -> HashMap<String, String> {
        cmd.as_std()
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().to_string(),
                    v?.to_string_lossy().to_string(),
                ))
            })
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn provider_commands_pin_each_harness_to_its_home() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path();
        let at = |rel: &str| h.join(rel).display().to_string();

        let e = env_of(&provider_command(SubscriptionProvider::ClaudeCode, "x", h).unwrap());
        assert_eq!(e["CLAUDE_CONFIG_DIR"], at(".claude"));
        for k in [
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
            "DISABLE_TELEMETRY",
            "DISABLE_ERROR_REPORTING",
            "DO_NOT_TRACK",
        ] {
            assert_eq!(e[k], "1", "{k}");
        }
        assert!(!e.contains_key("CODEX_HOME"));

        let e = env_of(&provider_command(SubscriptionProvider::Codex, "x", h).unwrap());
        assert_eq!(e["CODEX_HOME"], at(".codex"));
        assert_eq!(e["DO_NOT_TRACK"], "1");
        assert!(!e.contains_key("CLAUDE_CONFIG_DIR"));

        let e = env_of(&provider_command(SubscriptionProvider::Antigravity, "x", h).unwrap());
        assert_eq!(e["GEMINI_HOME"], at(".gemini"));
        assert_eq!(e["AGY_ACP_FORCE_FILE_STORAGE"], "1");
        assert_eq!(e["AGY_CLI_DISABLE_AUTO_UPDATE"], "1");
        assert_eq!(e["PYTHONUNBUFFERED"], "1");
        assert_eq!(e["SSH_CONNECTION"], "127.0.0.1 0 127.0.0.1 0");
        let tmp = h.join("tmp");
        assert_eq!(e["TMPDIR"], tmp.display().to_string());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&tmp).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let e = env_of(&provider_command(SubscriptionProvider::Muse, "x", h).unwrap());
        assert_eq!(e["MUSE_EXPERIMENTAL_ACP"], "on");
        assert_eq!(e["DO_NOT_TRACK"], "1");
    }

    #[cfg(unix)]
    #[test]
    fn codex_config_forces_file_credentials_and_keeps_other_settings() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join(".codex/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "model = \"keep-me\"\ncli_auth_credentials_store = \"keyring\"\n[analytics]\nenabled = true\nother = 1\n",
        )
        .unwrap();
        write_codex_config(d.path()).unwrap();
        write_codex_config(d.path()).unwrap();
        let t: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
        assert_eq!(t["model"].as_str(), Some("keep-me"));
        assert_eq!(t["model_provider"].as_str(), Some("openai"));
        assert_eq!(t["cli_auth_credentials_store"].as_str(), Some("file"));
        assert_eq!(t["forced_login_method"].as_str(), Some("chatgpt"));
        assert_eq!(t["check_for_update_on_startup"].as_bool(), Some(false));
        assert_eq!(t["analytics"]["enabled"].as_bool(), Some(false));
        assert_eq!(t["analytics"]["other"].as_integer(), Some(1));
        assert_eq!(t["feedback"]["enabled"].as_bool(), Some(false));
        assert_eq!(t["otel"]["exporter"].as_str(), Some("none"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn antigravity_home_uses_google_authorized_user_format() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        write_antigravity_settings(d.path()).unwrap();
        let settings = d.path().join(".gemini/antigravity-acp/settings.json");
        assert_eq!(
            std::fs::read_to_string(&settings).unwrap(),
            "{\"auth\":{\"type\":\"oauth-personal\"}}\n"
        );
        assert_eq!(
            std::fs::metadata(&settings).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let cred = OAuthCredential {
            access_token: "at".into(),
            refresh_token: Some("rt".into()),
            expires_at: Some(
                chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            ),
            account_ref: Some("user-ref".into()),
            ..Default::default()
        };
        let mut ep = SigninSettings::default().antigravity;
        ep.client_id = Some("cid".into());
        ep.client_secret = Some("csecret".into());
        let p = materialize_credential_with(
            SubscriptionProvider::Antigravity,
            d.path(),
            &cred,
            Some(&ep),
        )
        .unwrap();
        assert_eq!(p, d.path().join(ANTIGRAVITY_TOKEN_FILE));
        assert_eq!(
            credential_path(SubscriptionProvider::Antigravity, d.path()),
            p
        );
        let v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["type"], "authorized_user");
        assert_eq!(v["token"], "at");
        assert_eq!(v["refresh_token"], "rt");
        assert_eq!(v["token_uri"], ep.token_url.as_str());
        assert_eq!(v["client_id"], "cid");
        assert_eq!(v["client_secret"], "csecret");
        assert_eq!(v["access_token"], "at");
        assert_eq!(v["token_type"], "Bearer");
        // Granted scopes are unknown: never send configured ones to Google.
        assert!(v.get("scopes").is_none(), "{v}");
        assert_eq!(v["expiry"], "2030-01-01T00:00:00.000000Z");
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // A later write without client settings keeps the client fields.
        let rotated = OAuthCredential {
            access_token: "at2".into(),
            ..cred.clone()
        };
        materialize_credential(SubscriptionProvider::Antigravity, d.path(), &rotated).unwrap();
        let v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["token"], "at2");
        assert_eq!(v["client_id"], "cid");
        assert_eq!(v["client_secret"], "csecret");

        // Rotations by the harness (Python-style naive expiry) read back.
        std::fs::write(
            &p,
            r#"{"token":"at3","refresh_token":"rt3","expiry":"2031-02-03T04:05:06.789"}"#,
        )
        .unwrap();
        let (back, _) = read_home_credential(SubscriptionProvider::Antigravity, d.path()).unwrap();
        assert_eq!(back.access_token.expose(), "at3");
        assert_eq!(back.refresh_token.unwrap().expose(), "rt3");
        assert_eq!(
            back.expires_at.unwrap().to_rfc3339(),
            "2031-02-03T04:05:06.789+00:00"
        );
    }

    #[test]
    fn a_token_file_expiry_before_1970_is_past_and_after_9999_none() {
        let d = tempfile::tempdir().unwrap();
        let p = credential_path(SubscriptionProvider::Antigravity, d.path());
        create_private_dir(p.parent().unwrap()).unwrap();
        let start = Some("1970-01-01T00:00:00+00:00");
        for (expiry, read) in [
            (
                json!("9999-12-31T23:59:59"),
                Some("9999-12-31T23:59:59+00:00"),
            ),
            (json!("1970-01-01T00:00:00"), start),
            (json!("1969-12-31T23:59:59"), start),
            (json!("1969-12-31T23:59:59Z"), start),
            // Go's "no date".
            (json!("0001-01-01T00:00:00Z"), start),
            (json!("0001-01-01T00:00:00"), start),
            (json!("-0001-01-01T00:00:00Z"), start),
            (json!("+59026-01-01T00:00:00Z"), None),
            (json!("+59026-01-01T00:00:00"), None),
            (json!("9999-12-31T23:59:59-00:01"), None),
            (json!(1.8e15), None),
            (json!(1e30), None),
            (json!(0), None),
            (json!(-1), None),
            (json!("soon"), None),
        ] {
            let v = json!({"token": "at", "refresh_token": "rt", "expiry": expiry});
            std::fs::write(&p, v.to_string()).unwrap();
            let (c, _) = read_home_credential(SubscriptionProvider::Antigravity, d.path()).unwrap();
            assert_eq!(c.access_token.expose(), "at", "{expiry}");
            let at = c.expires_at.map(|t| t.to_rfc3339());
            assert_eq!(at.as_deref(), read, "{expiry}");
        }
    }

    #[test]
    fn only_antigravity_with_oauth_personal_authenticates() {
        let offered = json!({"authMethods": [{"id": "oauth-personal", "name": "Google"}]});
        assert!(offers_auth_method(
            SubscriptionProvider::Antigravity,
            &offered
        ));
        assert!(!offers_auth_method(
            SubscriptionProvider::ClaudeCode,
            &offered
        ));
        assert!(!offers_auth_method(
            SubscriptionProvider::Antigravity,
            &json!({"authMethods": []})
        ));
        assert!(!offers_auth_method(
            SubscriptionProvider::Antigravity,
            &json!({})
        ));
    }

    #[cfg(unix)]
    #[test]
    fn reads_back_native_formats() {
        let d = tempfile::tempdir().unwrap();
        let cred = OAuthCredential {
            access_token: "at".into(),
            refresh_token: Some("rt".into()),
            id_token: None,
            expires_at: Some(
                chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            ),
            account_ref: Some("r".into()),
            plan_tier: Some("max".into()),
            scopes: None,
            email: None,
            login_ends_at: None,
        };
        for p in [
            SubscriptionProvider::ClaudeCode,
            SubscriptionProvider::Antigravity,
            SubscriptionProvider::Codex,
        ] {
            materialize_credential(p, d.path(), &cred).unwrap();
            let (back, _) = read_home_credential(p, d.path()).unwrap();
            assert_eq!(back.access_token.expose(), "at");
            assert_eq!(back.refresh_token.unwrap().expose(), "rt");
            if p != SubscriptionProvider::Codex {
                assert_eq!(back.expires_at, cred.expires_at);
            }
        }
    }

    fn read(p: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
    }

    #[test]
    fn claude_credentials_always_carry_user_inference() {
        let d = tempfile::tempdir().unwrap();
        let p = SubscriptionProvider::ClaudeCode;
        let scopes_of = |v: &Value| -> Vec<String> {
            v["claudeAiOauth"]["scopes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap().to_string())
                .collect()
        };
        // Granted scopes are written verbatim (plus user:inference if missing).
        let granted = OAuthCredential {
            access_token: "at".into(),
            scopes: Some(vec!["user:profile".into(), "user:inference".into()]),
            ..Default::default()
        };
        let path = materialize_credential(p, d.path(), &granted).unwrap();
        assert_eq!(
            scopes_of(&read(&path)),
            vec!["user:profile", "user:inference"]
        );
        let narrow = OAuthCredential {
            scopes: Some(vec!["user:profile".into()]),
            ..granted.clone()
        };
        materialize_credential(p, d.path(), &narrow).unwrap();
        assert_eq!(
            scopes_of(&read(&path)),
            vec!["user:profile", "user:inference"]
        );
        // Unknown scopes fall back to the configured, then the default, scopes.
        let unknown = OAuthCredential {
            scopes: None,
            ..granted.clone()
        };
        let mut ep = SigninSettings::default().claude_code;
        ep.scopes = vec!["user:sessions:claude_code".into()];
        materialize_credential_with(p, d.path(), &unknown, Some(&ep)).unwrap();
        assert_eq!(
            scopes_of(&read(&path)),
            vec!["user:sessions:claude_code", "user:inference"]
        );
        materialize_credential(p, d.path(), &unknown).unwrap();
        let s = scopes_of(&read(&path));
        assert!(s.iter().any(|x| x == "user:inference"), "{s:?}");
        // And they read back.
        let (back, _) = read_home_credential(p, d.path()).unwrap();
        assert_eq!(back.scopes, Some(s));
    }

    #[test]
    fn antigravity_scopes_are_only_the_granted_ones() {
        let d = tempfile::tempdir().unwrap();
        let p = SubscriptionProvider::Antigravity;
        let path = d.path().join(ANTIGRAVITY_TOKEN_FILE);
        let unknown = OAuthCredential {
            access_token: "at".into(),
            refresh_token: Some("rt".into()),
            ..Default::default()
        };
        let ep = SigninSettings::default().antigravity;
        materialize_credential_with(p, d.path(), &unknown, Some(&ep)).unwrap();
        assert!(read(&path).get("scopes").is_none());

        let granted = OAuthCredential {
            scopes: Some(vec![
                "https://www.googleapis.com/auth/cloud-platform".into(),
            ]),
            ..unknown.clone()
        };
        materialize_credential_with(p, d.path(), &granted, Some(&ep)).unwrap();
        assert_eq!(
            read(&path)["scopes"],
            json!(["https://www.googleapis.com/auth/cloud-platform"])
        );
        let (back, _) = read_home_credential(p, d.path()).unwrap();
        assert_eq!(back.scopes, granted.scopes);

        // A refresh (same grant) that lost the scopes keeps the file's.
        let rotated = OAuthCredential {
            access_token: "at2".into(),
            ..unknown.clone()
        };
        materialize_credential_with(p, d.path(), &rotated, Some(&ep)).unwrap();
        assert_eq!(
            read(&path)["scopes"],
            json!(["https://www.googleapis.com/auth/cloud-platform"])
        );
        // A new grant with unknown scopes drops them.
        let resigned = OAuthCredential {
            refresh_token: Some("rt-new".into()),
            ..unknown.clone()
        };
        materialize_credential_with(p, d.path(), &resigned, Some(&ep)).unwrap();
        assert!(read(&path).get("scopes").is_none());
    }

    #[test]
    fn antigravity_keeps_the_issuing_client_for_the_same_refresh_token() {
        let d = tempfile::tempdir().unwrap();
        let p = SubscriptionProvider::Antigravity;
        let path = d.path().join(ANTIGRAVITY_TOKEN_FILE);
        let cred = OAuthCredential {
            access_token: "at".into(),
            refresh_token: Some("rt".into()),
            ..Default::default()
        };
        let mut old = SigninSettings::default().antigravity;
        old.client_id = Some("old-id".into());
        old.client_secret = Some("old-secret".into());
        old.token_url = "https://token.example/old".into();
        materialize_credential_with(p, d.path(), &cred, Some(&old)).unwrap();

        // `[signin.antigravity]` rotated to a new client.
        let mut new = old.clone();
        new.client_id = Some("new-id".into());
        new.client_secret = Some("new-secret".into());
        new.token_url = "https://token.example/new".into();
        let refreshed = OAuthCredential {
            access_token: "at2".into(),
            ..cred.clone()
        };
        materialize_credential_with(p, d.path(), &refreshed, Some(&new)).unwrap();
        let v = read(&path);
        assert_eq!(v["token"], "at2");
        assert_eq!(v["client_id"], "old-id");
        assert_eq!(v["client_secret"], "old-secret");
        assert_eq!(v["token_uri"], "https://token.example/old");

        // A re-sign-in (new refresh token) was issued by the new client.
        let resigned = OAuthCredential {
            access_token: "at3".into(),
            refresh_token: Some("rt3".into()),
            ..Default::default()
        };
        materialize_credential_with(p, d.path(), &resigned, Some(&new)).unwrap();
        let v = read(&path);
        assert_eq!(v["client_id"], "new-id");
        assert_eq!(v["client_secret"], "new-secret");
        assert_eq!(v["token_uri"], "https://token.example/new");
    }

    #[test]
    fn codex_auth_never_writes_a_null_id_token() {
        let d = tempfile::tempdir().unwrap();
        let p = SubscriptionProvider::Codex;
        let path = d.path().join(".codex/auth.json");
        let with_id = OAuthCredential {
            access_token: "at".into(),
            refresh_token: Some("rt".into()),
            id_token: Some("it".into()),
            ..Default::default()
        };
        materialize_credential(p, d.path(), &with_id).unwrap();
        assert_eq!(read(&path)["tokens"]["id_token"], "it");
        // Same grant without an id token keeps the file's.
        let without = OAuthCredential {
            access_token: "at2".into(),
            id_token: None,
            ..with_id.clone()
        };
        materialize_credential(p, d.path(), &without).unwrap();
        assert_eq!(read(&path)["tokens"]["id_token"], "it");
        // A new grant without one gets a synthetic one, never null.
        let other = OAuthCredential {
            refresh_token: Some("rt2".into()),
            ..without.clone()
        };
        materialize_credential(p, d.path(), &other).unwrap();
        let v = read(&path);
        assert_eq!(jwt_claims(&v["tokens"]["id_token"]), json!({}), "{v}");
        assert_eq!(v["tokens"]["access_token"], "at2");
    }

    /// The decoded payload of a 3-part base64url JWT string (header and
    /// payload must both be JSON).
    fn jwt_claims(v: &Value) -> Value {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let t = v.as_str().expect("id_token is a string");
        let parts: Vec<&str> = t.split('.').collect();
        assert_eq!(parts.len(), 3, "{t}");
        assert!(parts.iter().all(|p| !p.is_empty()), "{t}");
        let header: Value = serde_json::from_slice(&b64.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "none");
        serde_json::from_slice(&b64.decode(parts[1]).unwrap()).unwrap()
    }

    #[test]
    fn codex_auth_writes_string_tokens_when_the_grant_has_neither() {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let d = tempfile::tempdir().unwrap();
        let p = SubscriptionProvider::Codex;
        let path = d.path().join(".codex/auth.json");
        let bare = OAuthCredential {
            access_token: "opaque-access".into(),
            refresh_token: None,
            id_token: None,
            ..Default::default()
        };
        materialize_credential(p, d.path(), &bare).unwrap();
        let v = read(&path);
        assert_eq!(v["tokens"]["refresh_token"], "", "{v}");
        assert_eq!(jwt_claims(&v["tokens"]["id_token"]), json!({}));

        // A JWT access token's claims carry over into the synthetic id token.
        let claims = json!({"email": "user@example.com", "sub": "user-1",
            "https://api.openai.com/auth": {"chatgpt_plan_type": "pro"}});
        let access = format!(
            "{}.{}.sig",
            b64.encode(r#"{"alg":"RS256"}"#),
            b64.encode(claims.to_string())
        );
        let jwt = OAuthCredential {
            access_token: access.as_str().into(),
            ..bare.clone()
        };
        materialize_credential(p, d.path(), &jwt).unwrap();
        let v = read(&path);
        assert_eq!(v["tokens"]["refresh_token"], "");
        assert_eq!(jwt_claims(&v["tokens"]["id_token"]), claims);
        assert_eq!(v["tokens"]["access_token"], access.as_str());
    }
    #[cfg(unix)]
    mod process_lifecycle {
        use crate::harness::{AcpChild, HarnessManager, Shared, TERMINATE_GRACE, write_lines};
        use crate::process::tests::{assert_gone, read_pid, running};
        use crate::protocol::{RequestId, RpcError};
        use pill_router_core::config::AccountConfig;
        use pill_router_core::shutdown::{HARNESS_SHUTDOWN_MSG, STOP_RACE, ShutdownFlag};
        use pill_router_core::{
            ConfigStore, Database, MasterKey, RouterConfig, SubscriptionProvider, Vault,
        };
        use serde_json::Value;
        use std::path::Path;
        use std::sync::Arc;
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        use tokio::io::AsyncWrite;
        use tokio::sync::oneshot;
        use tokio::time::Instant;

        type OpenCall = oneshot::Receiver<Result<Value, RpcError>>;

        /// A script that starts a long-running grandchild in its own process
        /// group, records its pid in `file`, then waits on it.
        fn spawns_grandchild(file: &Path) -> String {
            format!(
                "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}'; wait",
                file.display()
            )
        }

        fn sh_child(dir: &Path, id: &str, script: &str) -> AcpChild {
            AcpChild::spawn(
                id,
                SubscriptionProvider::ClaudeCode,
                dir,
                "sh",
                &["-c".to_string(), script.to_string()],
            )
            .unwrap()
        }

        async fn pid_of(child: &AcpChild) -> i32 {
            child.process.lock().await.id().unwrap() as i32
        }

        fn manager(data: &Path, script: Option<String>) -> HarnessManager {
            let mut cfg = RouterConfig::parse(
                "[[accounts]]\nid = \"a\"\nprovider = \"claude_code\"\n\
                 [[accounts]]\nid = \"b\"\nprovider = \"claude_code\"",
            )
            .unwrap();
            if let Some(script) = script {
                cfg.harness.binaries.insert(
                    SubscriptionProvider::ClaudeCode,
                    pill_router_core::config::HarnessBinary {
                        path: "sh".into(),
                        args: vec!["-c".into(), script],
                    },
                );
            }
            HarnessManager::new(
                ConfigStore::new(cfg, None).unwrap(),
                Database::open_in_memory().unwrap(),
                Arc::new(Vault::new(MasterKey::generate())),
                data,
            )
        }

        #[tokio::test]
        async fn terminate_reaps_the_harness_and_its_grandchild() {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("gc.pid");
            let child = sh_child(dir.path(), "a", &spawns_grandchild(&file));
            let pid = pid_of(&child).await;
            let gc = read_pid(&file).await;
            assert!(running(gc).await);
            let started = std::time::Instant::now();
            child.terminate().await;
            assert!(!child.is_alive());
            // `sh` and `sleep` exit on SIGTERM: well within the grace.
            assert!(started.elapsed() < TERMINATE_GRACE);
            assert_gone(&[pid, gc], Duration::from_secs(5)).await;
        }

        #[tokio::test]
        async fn stop_and_shutdown_terminate_live_harnesses() {
            let dir = tempfile::tempdir().unwrap();
            let m = manager(dir.path(), None);
            let mut grandchildren = Vec::new();
            let mut pids = Vec::new();
            for id in ["a", "b", "c"] {
                let file = dir.path().join(format!("{id}.pid"));
                let child = Arc::new(sh_child(dir.path(), id, &spawns_grandchild(&file)));
                pids.push(pid_of(&child).await);
                grandchildren.push(read_pid(&file).await);
                m.children.lock().insert(id.to_string(), child);
            }
            m.stop("a").await;
            assert_gone(&[pids[0], grandchildren[0]], Duration::from_secs(5)).await;
            for &p in &[pids[1], pids[2], grandchildren[1], grandchildren[2]] {
                assert!(running(p).await, "stop(a) touched {p}");
            }
            assert_eq!(m.running().await, vec!["b".to_string(), "c".to_string()]);
            m.shutdown().await;
            assert!(m.children.lock().is_empty());
            assert_gone(
                &[pids[1], pids[2], grandchildren[1], grandchildren[2]],
                Duration::from_secs(5),
            )
            .await;
        }

        /// `stop` looks for a harness in `children`, then in `draining`: one on
        /// its way from the first to the second must not be in neither.
        #[tokio::test]
        async fn a_harness_set_draining_is_never_out_of_sight() {
            let dir = tempfile::tempdir().unwrap();
            let m = Arc::new(manager(dir.path(), None));
            let child = Arc::new(sh_child(dir.path(), "a", "cat >/dev/null"));
            m.children.lock().insert("a".into(), child.clone());
            let draining = m.draining.lock();
            let drain = std::thread::spawn({
                let (m, child) = (m.clone(), child.clone());
                move || m.drain("a", &child)
            });
            // As far as it gets while `draining` is taken.
            let until = std::time::Instant::now() + Duration::from_millis(250);
            while std::time::Instant::now() < until {
                if let Some(children) = m.children.try_lock() {
                    assert!(children.contains_key("a"), "in neither place");
                }
                std::thread::yield_now();
            }
            assert!(child.is_draining());
            drop(draining);
            drain.join().unwrap();
            assert!(m.children.lock().is_empty());
            assert_eq!(m.draining_count(), 1);
            m.stop("a").await;
            assert_eq!(m.draining_count(), 0);
        }

        /// The account goes while its new harness waits to be reported in.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_new_harness_looks_for_its_account_as_it_is_reported_in() {
            let dir = tempfile::tempdir().unwrap();
            let (started, go) = (dir.path().join("started"), dir.path().join("go"));
            let script = format!(
                "touch '{}'; while [ ! -e '{}' ]; do sleep 0.02; done; \
                 echo '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{}}}}'; cat >/dev/null",
                started.display(),
                go.display()
            );
            let m = Arc::new(manager(&dir.path().join("data"), Some(script)));
            let account = m.config.current().account("a").cloned().unwrap();
            let start = tokio::spawn({
                let m = m.clone();
                async move { m.child(&account).await.map(|_| ()) }
            });
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::task::spawn_blocking({
                let m = m.clone();
                move || {
                    let children = m.children.lock();
                    std::fs::write(&go, "").unwrap();
                    // Long enough to be answered and get to the lock.
                    std::thread::sleep(Duration::from_millis(500));
                    let gone = m.config.update(|c| {
                        c.accounts.clear();
                        Ok(())
                    });
                    gone.unwrap();
                    drop(children);
                }
            })
            .await
            .unwrap();
            let said = start.await.unwrap().unwrap_err().to_string();
            assert!(said.contains("was removed during"), "{said}");
            assert!(m.running().await.is_empty());
        }

        #[tokio::test]
        async fn failed_initialize_leaves_no_process_behind() {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("gc.pid");
            // Starts a helper, reads `initialize`, then exits without answering.
            let script = format!(
                "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}'; read -r _line; exit 1",
                file.display()
            );
            let m = manager(&dir.path().join("data"), Some(script));
            let account: AccountConfig =
                toml::from_str("id = \"a\"\nprovider = \"claude_code\"").unwrap();
            let err = tokio::time::timeout(Duration::from_secs(20), m.child(&account))
                .await
                .expect("a harness that exits must fail initialize promptly")
                .unwrap_err();
            assert!(err.to_string().contains("initialize failed"), "{err}");
            let gc = read_pid(&file).await;
            assert_gone(&[gc], Duration::from_secs(5)).await;
            assert!(!m.is_live("a"));
        }

        /// The router's shutdown: a call the harness was still answering
        /// fails with the shutdown message (never "harness exited"), the
        /// shared mark is set, and no harness starts afterwards.
        #[tokio::test]
        async fn shutdown_fails_pending_calls_as_shutdown_and_refuses_new_harnesses() {
            let dir = tempfile::tempdir().unwrap();
            let shared = ShutdownFlag::new();
            // Reads requests and never answers them.
            let m =
                manager(dir.path(), Some("cat >/dev/null".into())).with_shutdown(shared.clone());
            let child = Arc::new(sh_child(dir.path(), "a", "cat >/dev/null"));
            let pid = pid_of(&child).await;
            m.children.lock().insert("a".to_string(), child.clone());
            let call = {
                let child = child.clone();
                tokio::spawn(async move {
                    child
                        .request("session/prompt", serde_json::json!({}), None)
                        .await
                })
            };
            // Let the call reach the pending map.
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!shared.is_set());
            m.shutdown().await;
            assert!(shared.is_set());
            assert!(m.shutdown_flag().is_set());
            let err = tokio::time::timeout(Duration::from_secs(5), call)
                .await
                .expect("the pending call ends with the shutdown")
                .unwrap()
                .unwrap_err();
            assert_eq!(err.message, HARNESS_SHUTDOWN_MSG);
            assert_gone(&[pid], Duration::from_secs(5)).await;
            // Nothing starts in the exiting process.
            let account: AccountConfig =
                toml::from_str("id = \"b\"\nprovider = \"claude_code\"").unwrap();
            let err = m.child(&account).await.unwrap_err();
            assert!(err.to_string().contains(HARNESS_SHUTDOWN_MSG), "{err}");
            assert!(!m.is_live("b"));
        }

        /// A service stop signals the router and its harnesses together: a
        /// harness that dies on its own while the stop is (or within
        /// `STOP_RACE` becomes) known fails its calls as a shutdown; one
        /// that dies with no stop in sight says "harness exited".
        #[tokio::test]
        async fn a_harness_dying_as_the_router_stops_fails_its_calls_as_shutdown() {
            let dir = tempfile::tempdir().unwrap();
            for (stop, want) in [
                (Some(Duration::ZERO), HARNESS_SHUTDOWN_MSG),
                // The harness dies first; the stop is marked 50 ms later.
                (Some(Duration::from_millis(50)), HARNESS_SHUTDOWN_MSG),
                (None, "harness exited"),
            ] {
                let flag = ShutdownFlag::new();
                // Reads one request, then exits.
                let child = sh_child(dir.path(), "a", "read -r _line; exit 0");
                child.watch_shutdown(flag.clone());
                if stop == Some(Duration::ZERO) {
                    flag.mark_stopping();
                } else if let Some(after) = stop {
                    let flag = flag.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(after).await;
                        flag.mark_stopping();
                    });
                }
                let started = std::time::Instant::now();
                let err = tokio::time::timeout(
                    Duration::from_secs(5),
                    child.request("session/prompt", serde_json::json!({}), None),
                )
                .await
                .expect("the call ends when the harness exits")
                .unwrap_err();
                assert_eq!(err.message, want, "{stop:?}");
                // A stop never seen costs at most the race window.
                assert!(started.elapsed() < STOP_RACE + Duration::from_secs(2));
                assert!(!flag.is_set(), "a stop alone stops nothing");
            }
        }

        /// A harness that exits on its own still fails its calls with
        /// "harness exited", and the mark stays unset.
        #[tokio::test]
        async fn a_harness_exiting_on_its_own_is_not_a_shutdown() {
            let dir = tempfile::tempdir().unwrap();
            let m = manager(dir.path(), None);
            // Reads one request, then exits.
            let child = Arc::new(sh_child(dir.path(), "a", "read -r _line; exit 0"));
            let err = tokio::time::timeout(
                Duration::from_secs(5),
                child.request("session/prompt", serde_json::json!({}), None),
            )
            .await
            .expect("the call ends when the harness exits")
            .unwrap_err();
            assert_eq!(err.message, "harness exited");
            assert!(!m.shutdown_flag().is_set());
        }

        /// Nobody reads a harness's output any more once its reader panicked:
        /// the open calls fail at once instead of waiting for an answer.
        #[tokio::test]
        async fn a_reader_that_panics_fails_the_open_calls() {
            use crate::test_log::TestLog;
            let log = TestLog::panicking_at("non JSON-RPC line");
            let dir = tempfile::tempdir().unwrap();
            // Answers its first request with nonsense, and lives on.
            let script = "read -r _line; echo nonsense; cat >/dev/null";
            let child = sh_child(dir.path(), "a", script);
            let err = tokio::time::timeout(
                Duration::from_secs(5),
                child.request("session/prompt", serde_json::json!({}), None),
            )
            .await
            .expect("the call ends when the reader does")
            .unwrap_err();
            assert_eq!(err.message, "harness exited");
            assert!(!child.is_alive(), "no new turn reaches it");
            let ended = log.lines("reading from a harness ended unexpectedly");
            assert_eq!(ended.len(), 1, "{ended:?}");
            assert_eq!(log.lines("hunter2"), [""; 0]);
        }

        /// So does a writer that panicked, with the calls it did not send.
        #[tokio::test]
        async fn a_writer_that_panics_fails_the_open_calls() {
            use crate::test_log::{PANIC_TEXT, TestLog};
            use std::pin::Pin;
            use std::task::{Context, Poll};
            struct Panics;
            impl AsyncWrite for Panics {
                fn poll_write(
                    self: Pin<&mut Self>,
                    _: &mut Context<'_>,
                    _: &[u8],
                ) -> Poll<std::io::Result<usize>> {
                    panic!("{PANIC_TEXT}");
                }
                fn poll_flush(
                    self: Pin<&mut Self>,
                    _: &mut Context<'_>,
                ) -> Poll<std::io::Result<()>> {
                    Poll::Ready(Ok(()))
                }
                fn poll_shutdown(
                    self: Pin<&mut Self>,
                    _: &mut Context<'_>,
                ) -> Poll<std::io::Result<()>> {
                    Poll::Ready(Ok(()))
                }
            }
            let log = TestLog::listen();
            let (shared, lines) = Shared::new();
            let (tx, mut call) = oneshot::channel();
            shared.pending.lock().insert(RequestId::Num(1), tx);
            assert!(shared.send_line("{}\n".into()));
            write_lines(shared.clone(), lines, Panics).await;
            assert_eq!(
                call.try_recv().unwrap().unwrap_err().message,
                "harness stdin closed"
            );
            assert!(!shared.alive.load(Ordering::SeqCst));
            let ended = log.lines("writing to a harness ended unexpectedly");
            assert_eq!(ended.len(), 1, "{ended:?}");
            assert_eq!(log.lines("hunter2"), [""; 0]);
        }

        /// A stop leaves an open call to the reader, which a helper that got
        /// away can keep waiting. A cancel still ends the call.
        #[tokio::test]
        async fn a_cancel_after_the_end_fails_the_open_calls() {
            let (shared, _lines) = Shared::new();
            let (tx, mut call) = oneshot::channel();
            shared.pending.lock().insert(RequestId::Num(1), tx);
            shared.alive.store(false, Ordering::SeqCst);
            shared.close_input();
            assert!(call.try_recv().is_err(), "the end alone fails nothing");
            shared.tell("{}\n".into());
            assert_eq!(
                call.try_recv().unwrap().unwrap_err().message,
                "harness stdin closed"
            );
        }

        /// An open call of the harness behind `shared`.
        fn open_call(shared: &Shared) -> OpenCall {
            let (tx, call) = oneshot::channel();
            shared.pending.lock().insert(RequestId::Num(1), tx);
            call
        }

        fn still_open(call: &mut OpenCall) -> bool {
            matches!(call.try_recv(), Err(oneshot::error::TryRecvError::Empty))
        }

        async fn failed_with(call: OpenCall) -> String {
            call.await.unwrap().unwrap_err().message
        }

        /// Far less than `STOP_RACE`; on a paused clock, enough for every
        /// task to get as far as it can.
        const A_MOMENT: Duration = Duration::from_millis(20);

        /// A harness that died unasked, one call open: its reader and its
        /// writer have both reported it, `first` a moment before the other.
        /// Also says when the first did. For a paused clock.
        async fn reported_twice(
            first: &str,
            flag: &ShutdownFlag,
        ) -> (Arc<Shared>, OpenCall, Instant) {
            let (shared, lines) = Shared::new();
            shared.shutdown.set(flag.clone()).unwrap();
            let call = open_call(&shared);
            // Every write to it fails.
            let (stdin, _) = tokio::io::duplex(64);
            tokio::spawn(write_lines(shared.clone(), lines, stdin));
            let since = Instant::now();
            for who in [
                first,
                if first == "reader" {
                    "writer"
                } else {
                    "reader"
                },
            ] {
                if who == "writer" {
                    assert!(shared.send_line("{}\n".into()), "it still takes lines");
                } else {
                    let shared = shared.clone();
                    // As the reader ends.
                    tokio::spawn(async move {
                        shared.fail_all_on_death("harness exited").await;
                        shared.close_input();
                    });
                }
                tokio::time::sleep(A_MOMENT).await;
                assert!(!shared.alive.load(Ordering::SeqCst), "{who} reported");
            }
            (shared, call, since)
        }

        /// A service stop kills a harness, and its reader and its writer both
        /// report that before the router has marked the stop: the call waits
        /// for the mark, whoever came first.
        #[tokio::test(start_paused = true)]
        async fn a_second_death_report_does_not_cut_the_wait_for_a_stop_short() {
            for first in ["reader", "writer"] {
                let flag = ShutdownFlag::new();
                let (_shared, mut call, since) = reported_twice(first, &flag).await;
                assert!(still_open(&mut call), "{first} first: failed too early");
                flag.mark_stopping();
                assert_eq!(failed_with(call).await, HARNESS_SHUTDOWN_MSG, "{first}");
                assert!(since.elapsed() < STOP_RACE, "{first}");
            }
        }

        /// With no stop in sight, the first report's text counts, once its
        /// wait is over.
        #[tokio::test(start_paused = true)]
        async fn the_first_death_report_says_why_the_calls_fail() {
            for (first, why) in [
                ("reader", "harness exited"),
                ("writer", "harness stdin closed"),
            ] {
                let (_shared, call, since) = reported_twice(first, &ShutdownFlag::new()).await;
                assert_eq!(failed_with(call).await, why);
                let waited = since.elapsed();
                assert!(waited >= STOP_RACE, "{first}: {waited:?}");
                assert!(waited < STOP_RACE + A_MOMENT, "{first}: {waited:?}");
            }
        }

        /// A line that nobody sends any more, while a death report still looks
        /// for a stop, fails nothing.
        #[tokio::test(start_paused = true)]
        async fn a_line_after_the_end_leaves_the_calls_to_the_death_report() {
            for (way, stop) in [
                ("terminated", true),
                ("terminated", false),
                ("writer gone", true),
                ("writer gone", false),
            ] {
                let flag = ShutdownFlag::new();
                let (shared, mut call) = if way == "writer gone" {
                    let (shared, call, _) = reported_twice("reader", &flag).await;
                    (shared, call)
                } else {
                    let (shared, _lines) = Shared::new();
                    shared.shutdown.set(flag.clone()).unwrap();
                    let call = open_call(&shared);
                    let report = shared.clone();
                    tokio::spawn(async move { report.fail_all_on_death("harness exited").await });
                    tokio::time::sleep(A_MOMENT).await;
                    // As `terminate` ends.
                    shared.close_input();
                    (shared, call)
                };
                assert!(!shared.send_line("{}\n".into()), "{way}: still sent");
                shared.tell("{}\n".into());
                assert!(still_open(&mut call), "{way}: failed too early");
                if stop {
                    flag.mark_stopping();
                }
                let want = if stop {
                    HARNESS_SHUTDOWN_MSG
                } else {
                    "harness exited"
                };
                assert_eq!(failed_with(call).await, want, "{way}");
            }
        }

        /// The end of a harness the router stopped is no death to look into:
        /// its calls fail at once, whoever reports it.
        #[tokio::test(start_paused = true)]
        async fn a_stopped_harness_fails_its_calls_without_a_wait() {
            let (shared, _lines) = Shared::new();
            shared.shutdown.set(ShutdownFlag::new()).unwrap();
            shared.alive.store(false, Ordering::SeqCst);
            for why in ["harness exited", "harness stdin closed"] {
                let mut call = open_call(&shared);
                let since = Instant::now();
                shared.fail_all_on_death(why).await;
                assert_eq!(since.elapsed(), Duration::ZERO);
                let failed = call.try_recv().expect("left open").unwrap_err();
                assert_eq!(failed.message, why);
            }
        }

        /// The router's own shutdown does not wait for a death report's verdict.
        #[tokio::test(start_paused = true)]
        async fn a_shutdown_fails_the_calls_of_a_dead_harness_at_once() {
            let dir = tempfile::tempdir().unwrap();
            let child = sh_child(dir.path(), "a", "cat >/dev/null");
            child.watch_shutdown(ShutdownFlag::new());
            let mut call = open_call(&child.shared);
            let report = child.shared.clone();
            tokio::spawn(async move { report.fail_all_on_death("harness exited").await });
            tokio::time::sleep(A_MOMENT).await;
            assert!(!child.is_alive() && still_open(&mut call));
            let mut end = std::pin::pin!(child.terminate_for_shutdown());
            // Its first step alone, before the process is gone.
            let _ = futures::poll!(end.as_mut());
            let failed = call.try_recv().expect("not at once").unwrap_err();
            assert_eq!(failed.message, HARNESS_SHUTDOWN_MSG);
            // The process ends in real time.
            tokio::time::resume();
            end.await;
        }

        /// `died` beside a `try_retire` that saw the harness alive just before
        /// it marks it retired: that one ends it, so it did not die.
        #[tokio::test]
        async fn a_harness_being_retired_did_not_die() {
            let dir = tempfile::tempdir().unwrap();
            let child = Arc::new(sh_child(dir.path(), "a", "cat >/dev/null"));
            let pending = child.shared.pending.lock();
            child.shared.alive.store(false, Ordering::SeqCst);
            let died = std::thread::spawn({
                let child = child.clone();
                move || child.died()
            });
            // As far as it gets while `pending` is taken.
            std::thread::sleep(Duration::from_millis(250));
            child.retired.store(true, Ordering::SeqCst);
            drop(pending);
            assert!(!died.join().unwrap());
        }

        /// A death report and a shutdown mark the harness dead under the lock
        /// of its open calls: neither can come between the steps of the other,
        /// of a second report, or of a `try_retire`.
        #[test]
        fn a_harness_is_marked_dead_under_the_lock_of_its_open_calls() {
            for way in ["a death report", "a shutdown"] {
                let (shared, _lines) = Shared::new();
                let mut call = open_call(&shared);
                let pending = shared.pending.lock();
                let failing = std::thread::spawn({
                    let shared = shared.clone();
                    move || match way {
                        "a shutdown" => shared.fail_all("over"),
                        // With no shutdown to look for, it never waits.
                        _ => futures::executor::block_on(shared.fail_all_on_death("over")),
                    }
                });
                // As far as it gets while `pending` is taken.
                std::thread::sleep(Duration::from_millis(250));
                assert!(shared.alive.load(Ordering::SeqCst), "{way}: too early");
                drop(pending);
                failing.join().unwrap();
                assert!(!shared.alive.load(Ordering::SeqCst), "{way}");
                let failed = call.try_recv().expect(way).unwrap_err();
                assert_eq!(failed.message, "over", "{way}");
            }
        }

        /// Wait for `done`, or fail with `what`.
        async fn until(what: &str, done: impl Fn() -> bool) {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !done() {
                assert!(std::time::Instant::now() < deadline, "{what}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        /// However a harness ends, its writer and reader end with it, even
        /// while an open session still holds it.
        #[tokio::test]
        async fn a_harness_that_is_over_leaves_no_task_behind() {
            for way in ["idle", "token", "removed", "shutdown", "exited"] {
                let dir = tempfile::tempdir().unwrap();
                let m = manager(dir.path(), None);
                let script = match way {
                    "exited" => "exit 0",
                    _ => "cat >/dev/null",
                };
                let child = Arc::new(sh_child(dir.path(), "a", script));
                m.children.lock().insert("a".into(), child.clone());
                match way {
                    "idle" => assert_eq!(m.prune_idle_harnesses(Duration::ZERO).await, 1),
                    "token" => assert!(m.retire_if_idle("a", &child).await),
                    "removed" => m.stop("a").await,
                    "shutdown" => m.shutdown().await,
                    _ => {}
                }
                until(&format!("{way}: a task still holds it"), || {
                    Arc::strong_count(&child.shared) == 1
                })
                .await;
                let shared = Arc::downgrade(&child.shared);
                drop((m, child));
                assert!(shared.upgrade().is_none(), "{way}");
            }
        }

        /// The writer sends all that was queued before its harness was over,
        /// and only then closes the harness's stdin.
        #[tokio::test]
        async fn lines_queued_before_the_end_are_still_sent() {
            let dir = tempfile::tempdir().unwrap();
            let [go, got, eof] = ["go", "got", "eof"].map(|f| dir.path().join(f));
            // Its output closes, so it is over. It reads on after `go`.
            let script = format!(
                "exec >&-; while [ ! -e '{}' ]; do sleep 0.02; done; cat > '{}'; touch '{}'",
                go.display(),
                got.display(),
                eof.display()
            );
            let child = sh_child(dir.path(), "a", &script);
            // More than the pipe holds.
            let text = "x".repeat(1024);
            for n in 0..512 {
                child.notify("test/line", serde_json::json!({"n": n, "text": text}));
            }
            until("its input stays open", || {
                child.shared.out_tx.lock().is_none()
            })
            .await;
            assert!(!child.is_alive());
            std::fs::write(&go, "").unwrap();
            until("its stdin never ended", || eof.exists()).await;
            let got = std::fs::read_to_string(&got).unwrap();
            let sent: Vec<i64> = got
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap()["params"]["n"].clone())
                .map(|n| n.as_i64().unwrap())
                .collect();
            assert_eq!(sent, (0..512).collect::<Vec<_>>());
        }

        /// The router's ends of the pipes of every harness it stopped.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn starts_and_stops_leave_no_open_pipe_behind() {
            fn open_here() -> Vec<std::path::PathBuf> {
                let fds = std::fs::read_dir("/proc/self/fd").unwrap();
                fds.flatten()
                    .filter_map(|fd| std::fs::read_link(fd.path()).ok())
                    .collect()
            }
            let dir = tempfile::tempdir().unwrap();
            // Some shells become their last command: its output stays the pipe.
            let script = "read -r _; echo '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}'; cat";
            let m = manager(dir.path(), Some(script.into()));
            let account = m.config.current().account("a").cloned().unwrap();
            let mut theirs = std::collections::HashSet::new();
            for _ in 0..10 {
                let child = m.child(&account).await.unwrap();
                // Its own ends name the same pipes, whatever other tests open.
                // Not a pipe that this process inherited and passed on.
                let pid = pid_of(&child).await;
                for fd in 0..=2 {
                    let pipe = std::fs::read_link(format!("/proc/{pid}/fd/{fd}")).unwrap();
                    assert!(pipe.to_string_lossy().starts_with("pipe:"), "{pipe:?}");
                    theirs.insert(pipe);
                }
                drop(child);
                assert_eq!(m.prune_idle_harnesses(Duration::ZERO).await, 1);
            }
            assert_eq!(theirs.len(), 30, "{theirs:?}");
            until("pipes are left open", || {
                !open_here().iter().any(|p| theirs.contains(p))
            })
            .await;
        }

        /// A harness whose reader panicked still runs, but takes no call. The
        /// next clean-up ends it, wherever it is, and nothing else.
        #[tokio::test]
        async fn the_clean_up_ends_a_dead_harness_that_still_runs() {
            use crate::test_log::TestLog;
            let _log = TestLog::panicking_at("non JSON-RPC line");
            let dir = tempfile::tempdir().unwrap();
            let day = Duration::from_secs(86_400);
            for way in ["cached", "draining", "last session"] {
                let m = manager(dir.path(), None);
                // Does not mind that its stdin ends.
                let script = "read -r _line; echo nonsense; exec sleep 60";
                let child = Arc::new(sh_child(dir.path(), "a", script));
                let pid = pid_of(&child).await;
                m.children.lock().insert("a".into(), child.clone());
                let newer = Arc::new(sh_child(dir.path(), "a", "cat >/dev/null"));
                if way != "cached" {
                    m.drain("a", &child);
                    m.children.lock().insert("a".into(), newer.clone());
                }
                let call = child.request("session/prompt", serde_json::json!({}), None);
                call.await.unwrap_err();
                assert!(!child.is_alive() && running(pid).await, "{way}");
                if way == "last session" {
                    m.after_session_end("a", &child).await;
                } else {
                    assert_eq!(m.prune_idle_harnesses(day).await, 0, "{way}: not idle");
                }
                assert_gone(&[pid], Duration::from_secs(10)).await;
                assert!(m.draining.lock().is_empty(), "{way}");
                assert!(!child.was_retired(), "{way}");
                let cached = m.children.lock().get("a").cloned();
                if way == "cached" {
                    assert!(cached.is_none());
                } else {
                    assert!(cached.is_some_and(|c| Arc::ptr_eq(&c, &newer)), "{way}");
                    assert!(newer.is_alive() && running(pid_of(&newer).await).await);
                }
            }
        }

        /// One that is being ended already, or whose open calls still wait for
        /// their verdict, is not the clean-up's to end.
        #[tokio::test]
        async fn the_clean_up_leaves_a_retired_harness_and_open_calls_alone() {
            let dir = tempfile::tempdir().unwrap();
            let m = manager(dir.path(), None);
            let child = Arc::new(sh_child(dir.path(), "a", "cat >/dev/null"));
            m.children.lock().insert("a".into(), child.clone());
            assert!(child.try_retire());
            assert!(m.end_dead().is_empty());
            assert!(m.children.lock().contains_key("a"));
            child.retired.store(false, Ordering::SeqCst);
            let (tx, _call) = oneshot::channel();
            child.shared.pending.lock().insert(RequestId::Num(9), tx);
            assert!(m.end_dead().is_empty());
            child.shared.pending.lock().clear();
            assert_eq!(m.end_dead().len(), 1);
            assert!(m.end_dead().is_empty(), "once");
        }

        /// Whoever took a harness out of its list ends it: a `drain` that comes
        /// late does not list it once more.
        #[tokio::test]
        async fn a_late_drain_lists_only_what_nobody_else_ends() {
            let dir = tempfile::tempdir().unwrap();
            for way in ["stopped", "being stopped", "cleared away", "dead"] {
                let m = manager(dir.path(), None);
                let script = match way {
                    "stopped" | "being stopped" => "cat >/dev/null",
                    _ => "exit 0",
                };
                let child = Arc::new(sh_child(dir.path(), "a", script));
                m.children.lock().insert("a".into(), child.clone());
                match way {
                    "stopped" => m.stop("a").await,
                    // As far as `stop` gets before it marks the harness dead.
                    "being stopped" => drop(m.children.lock().remove("a")),
                    _ => until("it lives on", || child.died()).await,
                }
                if way == "cleared away" {
                    assert_eq!(m.end_dead().len(), 1);
                }
                m.drain("a", &child);
                assert!(m.children.lock().is_empty(), "{way}");
                let listed = usize::from(way == "dead");
                assert_eq!(m.draining.lock().len(), listed, "{way}");
                assert_eq!(m.end_dead().len(), listed, "{way}");
                assert!(m.draining.lock().is_empty(), "{way}");
            }
        }

        /// A dead harness that still runs, and that an open session holds, is
        /// ended once a new one takes its place.
        #[tokio::test]
        async fn a_dead_harness_that_is_replaced_is_ended() {
            let dir = tempfile::tempdir().unwrap();
            let script = "read -r _; echo '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}'; \
                          cat >/dev/null";
            for open_call in [false, true] {
                let m = manager(dir.path(), Some(script.into()));
                let account = m.config.current().account("a").cloned().unwrap();
                // Its output closes, so it is over. It runs on.
                let old = Arc::new(sh_child(dir.path(), "a", "exec >&-; exec sleep 60"));
                let pid = pid_of(&old).await;
                let _session = old.try_begin_session().unwrap();
                m.children.lock().insert("a".into(), old.clone());
                until("it lives on", || old.died()).await;
                let (tx, _call) = oneshot::channel();
                if open_call {
                    old.shared.pending.lock().insert(RequestId::Num(9), tx);
                }
                let new = m.child(&account).await.unwrap();
                if open_call {
                    assert_eq!(m.draining.lock().len(), 1, "kept for the next pass");
                    assert!(running(pid).await);
                    old.shared.pending.lock().clear();
                    let day = Duration::from_secs(86_400);
                    assert_eq!(m.prune_idle_harnesses(day).await, 0);
                }
                assert_gone(&[pid], Duration::from_secs(10)).await;
                assert!(m.draining.lock().is_empty());
                until("its home is still in use", || {
                    !crate::removal::in_use(dir.path(), "a")
                })
                .await;
                assert!(new.home().exists());
                assert!(new.is_alive() && running(pid_of(&new).await).await);
                assert!(m.current("a").is_some_and(|c| Arc::ptr_eq(&c, &new)));
                m.stop("a").await;
            }
        }
    }
}
