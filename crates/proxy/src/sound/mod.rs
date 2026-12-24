//! OpenAI Sound for any MCP client: `POST /v1/mcp/sound` and
//! `GET /v1/sound/files/{id}`, through pooled Codex HTTP OAuth accounts.
//!
//! What this module holds to:
//!
//! - **Default deny.** Clients see five router-owned tools ([`args`]); only
//!   the names in [`upstream::UpstreamTool`] are ever called upstream.
//! - **Never render twice.** A render moves to the next account only when it
//!   certainly was not taken on (no connection, or a 401, 403 or 429). Any
//!   other failure after sending is `unknown_outcome`.
//! - **Stock voices only.** Speech is sent only with a voice on the stock
//!   list, never one the account owner saved.
//! - **One deadline per tool call.** Everything a client waits for ends
//!   within `reply_wait_secs`; renders go on in the background.
//! - **Failures stay with Sound.** They lock `sound:acct:{id}` at most, a key
//!   no other route, health check or quota view reads, and move the account
//!   back in Sound's own order.
//! - **No client or upstream content** (prompts, links, upstream ids, tokens,
//!   upstream error text) is logged, stored or passed on: failures are
//!   recorded and answered with the router's own codes.

mod args;
mod tasks;
mod upstream;

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Extension, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use futures::StreamExt;
use pill_router_core::Destination;
use pill_router_core::routing::{LockKind, account_key};
use pill_router_core::usage::{ErrorProvenance, UsageRecord};
use pill_router_core::{
    ApiDialect, CallerIdentity, ErrorCaller, OAuthCredential, RouterConfig, SubscriptionProvider,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use url::{Host, Url};

use crate::engine::{DEFAULT_TRANSIENT_LOCK_SECS, error_response, record_error};
use crate::handlers::client_product;
use crate::inflight::{RequestEntry, RequestGuard, Transport};
use crate::oauth::{CodexClientHeaders, http_oauth_allowed};
use crate::state::ProxyState;
use args::{Call, Render};
use tasks::{EndOnDrop, Slot, Task, TaskState, TaskStore, UpstreamTask};
use upstream::{Answer, ToolReply, UpstreamTool};

/// The endpoint, as `/v1/capabilities` names it.
pub const MCP_PATH: &str = "/v1/mcp/sound";
/// Where clips are served, before the file id (a secret while the API is open).
pub const FILES_PATH: &str = "/v1/sound/files/";
/// What Sound is called in key allowlists, usage rows and the error log.
pub const MODEL: &str = "codex-sound";

const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const INSTRUCTIONS: &str = "Makes sound effects, music and speech as WAV files. Use generate_audio for sound and music, and extend_audio with a voice from list_voices for speech. A long render answers `pending`: call get_audio_result with its task_id.";

const MAX_REQUEST_BYTES: usize = 1024 * 1024;
/// Largest clip passed on: well over 180 s of 48 kHz stereo WAV.
const MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;
const DOWNLOAD_HOST_SUFFIX: &str = ".oaiusercontent.com";

/// Longest wait for a lookup (a result, the voice list), for a download to
/// start and between two of its chunks.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);
const FIRST_POLL: Duration = Duration::from_secs(1);
const MAX_POLL: Duration = Duration::from_secs(15);
/// Failed polls in a row after which a render is left as unknown.
const MAX_FAILED_POLLS: u32 = 5;

const VOICE_SOURCE: &str = "voicecaster";
const VOICES_TTL_SECS: i64 = 600;
/// How long an older list serves after a read of a newer one failed.
const VOICES_RETRY_SECS: i64 = 60;
/// Longest one account may take to list the voices, its token included.
const VOICES_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_VOICE_DESCRIPTION_CHARS: usize = 500;

/// Backoff of an account that refused Sound's sign-in or plan.
const AUTH_LOCK_SECS: i64 = 300;
/// Backoff of an account at its limit, when it names none.
const LIMIT_LOCK_SECS: i64 = 60;
const MAX_LOCK_SECS: i64 = 3600;
const LIMITED: &str = "sound_limited";
const AUTH: &str = "sound_auth";
/// How long an account that gave a render no verdict goes last.
const DEMOTED_SECS: i64 = 3600;

/// Why a tool call has no clip, in the router's words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorCode {
    InvalidArgument,
    Blocked,
    Limited,
    VoiceUnavailable,
    /// Spoken words asked of `generate_audio`.
    VoiceRequired,
    NotFound,
    Unavailable,
    UnknownOutcome,
}

impl ErrorCode {
    fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid_argument",
            Self::Blocked => "blocked",
            Self::Limited => "limited",
            Self::VoiceUnavailable | Self::VoiceRequired => "voice_unavailable",
            Self::NotFound => "not_found",
            Self::Unavailable => "unavailable",
            Self::UnknownOutcome => "unknown_outcome",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::InvalidArgument => "Sound did not accept these arguments.",
            Self::Blocked => "Sound declined this request under its content rules.",
            Self::Limited => "Sound is at its limit. Try again later.",
            Self::VoiceUnavailable => "That voice is not available. Pick one from list_voices.",
            Self::VoiceRequired => {
                "Spoken words need a voice. Use extend_audio with a voice from list_voices."
            }
            Self::NotFound => "No such render, or it is no longer kept.",
            Self::Unavailable => "Sound is not available right now. Try again later.",
            Self::UnknownOutcome => {
                "It is not known whether this render finished, so it was not sent again. A new call may make a second clip."
            }
        }
    }

    /// The `status` a render that ended this way shows.
    fn status(self) -> &'static str {
        match self {
            Self::UnknownOutcome => "unknown",
            _ => "failed",
        }
    }
}

struct Voice {
    voice_id: String,
    description: String,
}

struct VoiceList {
    /// When to read it again.
    due: DateTime<Utc>,
    voices: Arc<Vec<Voice>>,
}

/// Sound's state in the proxy: renders and the stock voice list, in memory.
#[derive(Default)]
pub struct Sound {
    tasks: TaskStore,
    voices: parking_lot::Mutex<Option<VoiceList>>,
    /// Held while the voices are read, so callers arriving together share
    /// one request.
    voices_read: tokio::sync::Mutex<()>,
    /// Accounts that go last in Sound's order, and until when.
    demoted: parking_lot::Mutex<HashMap<String, DateTime<Utc>>>,
    download_origin: parking_lot::RwLock<Option<Url>>,
}

impl Sound {
    /// Tests only: fetch clips from `origin` (a local mock) instead of the
    /// link's own host. The link is still checked first.
    #[doc(hidden)]
    pub fn set_download_origin(&self, origin: Url) {
        *self.download_origin.write() = Some(origin);
    }

    /// The voice list, while it needs no new read.
    fn fresh_voices(&self, now: DateTime<Utc>) -> Option<Arc<Vec<Voice>>> {
        let list = self.voices.lock();
        list.as_ref()
            .filter(|l| now < l.due)
            .map(|l| l.voices.clone())
    }

    /// Put account `id` last for a while: it gave a render no verdict.
    /// `why` is a fixed word, never upstream text.
    fn demote(&self, id: &str, why: &'static str, now: DateTime<Utc>) {
        tracing::warn!(target = %account_key(id), reason = why, "sound account goes last");
        let mut g = self.demoted.lock();
        g.retain(|_, until| *until > now);
        g.insert(id.to_string(), now + ChronoDuration::seconds(DEMOTED_SECS));
    }

    /// Account `id` finished a render: it takes its usual place again.
    fn promote(&self, id: &str) {
        self.demoted.lock().remove(id);
    }
}

/// `sound` in `GET /v1/capabilities`. Field names are a contract with
/// clients.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SoundCapabilities {
    pub version: u32,
    pub mcp: &'static str,
    /// Some account can take a render now.
    pub available: bool,
}

/// `None` when Sound is off or `caller` may not use it.
pub(crate) fn capabilities(
    state: &ProxyState,
    cfg: &RouterConfig,
    caller: Option<&CallerIdentity>,
    sub_refused: bool,
) -> Option<SoundCapabilities> {
    if !cfg.sound.enabled || caller.is_some_and(|c| !c.allows(MODEL)) {
        return None;
    }
    Some(SoundCapabilities {
        version: 1,
        mcp: MCP_PATH,
        available: !sub_refused && !accounts(state, cfg).open.is_empty(),
    })
}

/// The two routes. `limit` is the data plane's body limit.
pub(crate) fn routes(limit: usize) -> Router<ProxyState> {
    let limit = DefaultBodyLimit::max(limit.min(MAX_REQUEST_BYTES));
    Router::new()
        // Any other method, `GET` included, answers 405: no server-initiated
        // stream and no session to end.
        .route(MCP_PATH, post(handle_mcp).layer(limit))
        // `HEAD` would run the `GET` handler: a lookup and a download for
        // nothing.
        .route("/v1/sound/files/{id}", get(handle_file).head(no_head))
}

async fn no_head() -> impl IntoResponse {
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")])
}

/// Why this caller gets no Sound at all, as an HTTP answer.
fn refusal(state: &ProxyState, caller: Option<&CallerIdentity>) -> Option<Response> {
    let deny = |status, kind, msg: &str| Some(error_response(DIALECT, status, kind, msg));
    if !state.config.current().sound.enabled {
        return deny(
            StatusCode::NOT_FOUND,
            "not_found_error",
            "Sound is not enabled on this router",
        );
    }
    if caller.is_some_and(|c| !c.allows(MODEL)) {
        return deny(
            StatusCode::FORBIDDEN,
            "permission_error",
            &format!("model `{MODEL}` is not allowed for this API key"),
        );
    }
    let msg = state.subscription_refusal()?;
    deny(StatusCode::FORBIDDEN, "permission_error", &msg)
}

const DIALECT: ApiDialect = ApiDialect::OpenaiChat;

/// One client request's facts a tool call needs.
struct Caller {
    key: Option<String>,
    /// Codex's own identity headers, when the client is Codex.
    client: CodexClientHeaders,
    /// The call's entry among the running requests.
    entry: RequestEntry,
    base_url: String,
}

/// Count a Sound request on `route` as running. Sound carries no session
/// key: only the client family and its product token are known.
fn enter(
    state: &ProxyState,
    route: &'static str,
    header: impl Fn(&str) -> Option<String> + Copy,
) -> RequestGuard {
    state.inflight.enter(
        route,
        MODEL,
        None,
        client_product(header),
        ErrorCaller::from_request(header, None),
    )
}

async fn handle_mcp(
    State(state): State<ProxyState>,
    uri: Uri,
    headers: HeaderMap,
    identity: Option<Extension<CallerIdentity>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let identity = identity.map(|e| e.0);
    if let Some(r) = refusal(&state, identity.as_ref()) {
        return r;
    }
    let body = match body {
        Ok(b) => b,
        Err(e) => {
            return error_response(
                DIALECT,
                e.status(),
                "invalid_request_error",
                "could not read the request body",
            );
        }
    };
    let bad = |code: i64, msg: &str| {
        let e = rpc_error(Value::Null, code, msg);
        (StatusCode::BAD_REQUEST, Json(e)).into_response()
    };
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
        return bad(PARSE_ERROR, "parse error");
    };
    // No batches: one request would pass the key's rate limit as many.
    if !msg.is_object() || msg["jsonrpc"] != "2.0" {
        return bad(INVALID_REQUEST, "expected one JSON-RPC 2.0 message");
    }
    let id = msg.get("id").cloned();
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        // A client's answer to a request: none was ever sent, so ignored.
        if msg.get("result").is_some() || msg.get("error").is_some() {
            return StatusCode::ACCEPTED.into_response();
        }
        return bad(INVALID_REQUEST, "missing `method`");
    };
    // A notification is never answered, and never runs a tool.
    let Some(id) = id else {
        return StatusCode::ACCEPTED.into_response();
    };
    if !(id.is_string() || id.is_number()) {
        return bad(INVALID_REQUEST, "`id` must be a string or a number");
    }
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let answer = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str();
            rpc_ok(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSIONS
                        .into_iter()
                        .find(|v| Some(*v) == asked)
                        .unwrap_or(PROTOCOL_VERSIONS[0]),
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {
                        "name": "pill-router-sound",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, json!({"tools": args::tool_list()})),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            if !args::is_tool(name) {
                rpc_error(id, INVALID_PARAMS, "unknown tool")
            } else {
                let arguments = match params.get("arguments") {
                    None | Some(Value::Null) => json!({}),
                    Some(a) => a.clone(),
                };
                let lookup = |name: &str| {
                    headers
                        .get(name)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string)
                };
                let in_flight = enter(&state, MCP_PATH, lookup);
                let caller = Caller {
                    key: identity.and_then(|c| c.api_key_id),
                    client: CodexClientHeaders::from_headers(&headers),
                    entry: in_flight.entry(),
                    base_url: base_url(&state.config.current(), &headers, &uri),
                };
                rpc_ok(id, call_tool(&state, caller, name, arguments).await)
            }
        }
        _ => rpc_error(id, METHOD_NOT_FOUND, "method not found"),
    };
    let mut r = Json(answer).into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

// The control plane's `/mcp` has its own copy of these few lines: its crate
// depends on this one.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Where clients reach this router: `server.public_url`, else the host this
/// request named. The server's Host allowlist has already turned away any
/// name that is not the router's own.
fn base_url(cfg: &RouterConfig, headers: &HeaderMap, uri: &Uri) -> String {
    if let Some(u) = cfg.server.public_url.as_deref() {
        let u = u.trim().trim_end_matches('/');
        if !u.is_empty() {
            return u.to_string();
        }
    }
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()))
        .filter(|h| !h.contains('@') && h.parse::<axum::http::uri::Authority>().is_ok())
        .unwrap_or(&cfg.server.bind);
    format!("http://{host}")
}

async fn call_tool(state: &ProxyState, caller: Caller, name: &str, arguments: Value) -> Value {
    let cfg = state.config.current();
    // Everything below that the client waits for ends by then.
    let deadline = Instant::now() + Duration::from_secs(cfg.sound.reply_wait_secs);
    let call = match args::parse(name, arguments) {
        Ok(c) => c,
        Err(why) => return failure(None, ErrorCode::InvalidArgument, &why),
    };
    match call {
        Call::Render(render) => {
            if let Some(voice_id) = &render.voice_id {
                match voices(state, &cfg, &caller, deadline).await {
                    Ok(all) if all.iter().any(|v| v.voice_id == *voice_id) => {}
                    Ok(_) => return failed(None, ErrorCode::VoiceUnavailable),
                    Err(_) => return failed(None, ErrorCode::Unavailable),
                }
            }
            let Some(slot) = state.sound.tasks.slot(cfg.sound.max_concurrent_renders) else {
                return failed(None, ErrorCode::Limited);
            };
            let now = state.clock.now();
            let task =
                state
                    .sound
                    .tasks
                    .insert(caller.key.clone(), render.seconds, &cfg.sound, now);
            let Some(task) = task else {
                return failed(None, ErrorCode::Limited);
            };
            // On its own, so that neither the reply deadline nor a client
            // that hangs up stops a render already paid for.
            tokio::spawn(run_render(
                state.clone(),
                task.clone(),
                render,
                caller.client,
                caller.entry,
                slot,
            ));
            let at = task.wait(deadline).await;
            show(&task, &at, &caller.base_url)
        }
        Call::Result { task_id } => {
            let now = state.clock.now();
            let owner = caller.key.as_deref();
            let Some(task) = state.sound.tasks.get(&task_id, owner, &cfg.sound, now) else {
                return failed(None, ErrorCode::NotFound);
            };
            let mut at = task.wait(deadline).await;
            if let TaskState::Unresolved(up) = &at {
                at = ask_again(state, &cfg, &task, up, &caller, deadline).await;
            }
            show(&task, &at, &caller.base_url)
        }
        Call::ListVoices {
            query,
            limit,
            offset,
        } => match voices(state, &cfg, &caller, deadline).await {
            Ok(all) => {
                let query = query.to_lowercase();
                let words: Vec<&str> = query.split_whitespace().collect();
                let found: Vec<&Voice> = all
                    .iter()
                    .filter(|v| {
                        let text = v.description.to_lowercase();
                        words.iter().all(|w| text.contains(w))
                    })
                    .collect();
                let page: Vec<Value> = found
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|v| voice_json(v))
                    .collect();
                success(
                    json!({
                        "voices": page, "total": found.len(),
                        "limit": limit, "offset": offset,
                    }),
                    None,
                )
            }
            Err(code) => failed(None, code),
        },
        Call::GetVoice { voice_id } => match voices(state, &cfg, &caller, deadline).await {
            Ok(all) => match all.iter().find(|v| v.voice_id == voice_id) {
                Some(v) => success(voice_json(v), None),
                None => failed(None, ErrorCode::VoiceUnavailable),
            },
            Err(code) => failed(None, code),
        },
    }
}

fn voice_json(v: &Voice) -> Value {
    json!({"voice_id": v.voice_id, "description": v.description})
}

/// A `tools/call` result: `body` as structured content and as JSON text,
/// then `link`.
fn tool_result(body: Value, link: Option<Value>, is_error: bool) -> Value {
    let mut content = vec![json!({"type": "text", "text": body.to_string()})];
    content.extend(link);
    json!({"content": content, "structuredContent": body, "isError": is_error})
}

fn success(body: Value, link: Option<Value>) -> Value {
    tool_result(body, link, false)
}

fn failed(task: Option<&Task>, code: ErrorCode) -> Value {
    failure(task, code, code.message())
}

fn failure(task: Option<&Task>, code: ErrorCode, message: &str) -> Value {
    let mut body = json!({
        "status": code.status(),
        "error": {"code": code.as_str(), "message": message},
    });
    if let Some(t) = task {
        body["task_id"] = json!(t.id);
        body["seconds"] = json!(t.seconds);
    }
    tool_result(body, None, true)
}

/// A render as the client sees it.
fn show(task: &Task, at: &TaskState, base_url: &str) -> Value {
    match at {
        TaskState::Running => success(
            json!({"task_id": task.id, "status": "pending", "seconds": task.seconds}),
            None,
        ),
        TaskState::Unresolved(_) => failed(Some(task), ErrorCode::UnknownOutcome),
        TaskState::Failed(code) => failed(Some(task), *code),
        TaskState::Done { size, .. } => {
            let url = format!("{base_url}{FILES_PATH}{}", task.file_id);
            let name = file_name(task);
            let mut file = json!({"url": url, "name": name, "mime_type": "audio/wav"});
            let mut link = json!({
                "type": "resource_link", "uri": url, "name": name, "mimeType": "audio/wav",
            });
            if let Some(n) = size {
                file["size"] = json!(n);
                link["size"] = json!(n);
            }
            success(
                json!({
                    "task_id": task.id, "status": "completed",
                    "seconds": task.seconds, "file": file,
                }),
                Some(link),
            )
        }
    }
}

/// The router's own name for a clip: the upstream's may hold its task id.
fn file_name(task: &Task) -> String {
    format!("sound-{}.wav", task.created.format("%Y%m%d-%H%M%S"))
}

/// The lock key only Sound reads for account `id`.
fn lock_key(id: &str) -> String {
    format!("sound:{}", account_key(id))
}

/// The accounts Sound may use, best first.
struct Accounts {
    open: Vec<String>,
    /// Some account is only waiting out a limit.
    limited: bool,
}

fn accounts(state: &ProxyState, cfg: &RouterConfig) -> Accounts {
    let capable = cfg
        .accounts
        .iter()
        .filter(|a| a.provider == SubscriptionProvider::Codex && http_oauth_allowed(a).is_ok())
        .filter(|a| crate::capabilities::account_usable(state, a))
        .map(|a| a.id.clone())
        .collect();
    let mut open = state
        .router
        .plan_accounts(cfg, MODEL, SubscriptionProvider::Codex, capable);
    let now = state.router.now();
    let mut limited = false;
    open.retain(|id| match state.router.locks().get(&lock_key(id), now) {
        Some(l) => {
            limited |= l.reason.starts_with(LIMITED);
            false
        }
        None => true,
    });
    // An order only: with no other account left, a demoted one still serves.
    // The oldest failure goes first among them, so that no account that keeps
    // failing stays ahead of one that failed once.
    let demoted = state.sound.demoted.lock();
    open.sort_by_key(|id| demoted.get(id).copied().filter(|until| *until > now));
    Accounts { open, limited }
}

/// The account's token: a fresh one, else the stored one while it is still
/// valid. Sound itself never flags an account without one.
async fn credential(state: &ProxyState, id: &str, deadline: Instant) -> Option<OAuthCredential> {
    if let Some(r) = state.refresher() {
        // A deadline or a client that hangs up only stops the waiting: a
        // refresh already sent ends on its own (see `CredentialRefresher`).
        let until = deadline.min(Instant::now() + LOOKUP_TIMEOUT);
        if let Ok(Ok(c)) = tokio::time::timeout_at(until, r.fresh(id)).await {
            return Some(c);
        }
        tracing::warn!(account = %id, "no refreshed credential for sound; trying the stored one");
    }
    let secret = state
        .db
        .account_credential_secret(&state.vault, id)
        .ok()??;
    OAuthCredential::from_secret(&secret)
        .ok()
        .filter(|c| !c.expired_at(state.clock.now()))
}

/// What a call is for, which decides what its failure locks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// Any failure backs Sound off from the account.
    Render,
    /// Only a limit or a refused sign-in does: a slow or broken list says
    /// nothing about renders.
    Voices,
    /// About a render on this very account: nothing does.
    Result,
}

/// One call on account `id`. Its failure is recorded by code alone, and
/// locks at most Sound's own key on the account (see [`Purpose`]).
#[allow(clippy::too_many_arguments)]
async fn ask(
    state: &ProxyState,
    cfg: &RouterConfig,
    id: &str,
    client: &CodexClientHeaders,
    entry: &RequestEntry,
    tool: UpstreamTool,
    arguments: &Value,
    deadline: Instant,
    purpose: Purpose,
) -> Answer {
    let Some(acct) = cfg.account(id).filter(|a| a.enabled) else {
        return Answer::NotSent;
    };
    let key = account_key(id);
    entry.set_target(&key, Transport::Http);
    let Some(cred) = credential(state, id, deadline).await else {
        record_error(
            state,
            entry.caller(),
            ErrorProvenance::Local,
            MODEL,
            Some(&key),
            None,
            "sound_no_credential",
            "no valid token for this account",
        );
        return Answer::NotSent;
    };
    // Out of time before anything was sent: no fault of the account's.
    if Instant::now() >= deadline {
        return Answer::NotSent;
    }
    let sent_at = state.router.now();
    let answer = upstream::call(state, cfg, acct, &cred, client, tool, arguments, deadline).await;
    let (kind, status, lock_secs) = match &answer {
        Answer::Reply(r) if r.error == Some(ErrorCode::Limited) => {
            (LIMITED, None, Some(LIMIT_LOCK_SECS))
        }
        Answer::Reply(r) if r.error == Some(ErrorCode::UnknownOutcome) && !r.is_open() => {
            ("sound_unknown", None, None)
        }
        Answer::Reply(r) => {
            // A lookup that works says nothing about a render limit.
            if purpose == Purpose::Render && r.error.is_none() {
                state.router.observe_success(&lock_key(id), sent_at);
            }
            return answer;
        }
        Answer::NotSent => ("sound_unreachable", None, Some(DEFAULT_TRANSIENT_LOCK_SECS)),
        Answer::Refused {
            status: 429,
            retry_after,
        } => {
            let secs = retry_after.map_or(LIMIT_LOCK_SECS, |d| d.num_seconds());
            (LIMITED, Some(429), Some(secs.clamp(1, MAX_LOCK_SECS)))
        }
        Answer::Refused { status, .. } => (AUTH, Some(*status), Some(AUTH_LOCK_SECS)),
        Answer::Unsupported { status } => {
            ("sound_unsupported", Some(*status), Some(AUTH_LOCK_SECS))
        }
        Answer::Rejected { status } => ("sound_rejected", Some(*status), None),
        Answer::Unclear { status } => ("sound_unclear", *status, Some(DEFAULT_TRANSIENT_LOCK_SECS)),
    };
    let may_lock = match purpose {
        Purpose::Render => true,
        Purpose::Voices => matches!(kind, LIMITED | AUTH),
        Purpose::Result => false,
    };
    if let Some(secs) = lock_secs.filter(|_| may_lock) {
        state.router.observe_rejection_at(
            &lock_key(id),
            LockKind::Transient,
            Some(ChronoDuration::seconds(secs)),
            None,
            kind,
            Some(sent_at),
        );
    }
    tracing::warn!(target = %key, status, code = kind, "sound call failed");
    record_error(
        state,
        entry.caller(),
        ErrorProvenance::Upstream,
        MODEL,
        Some(&key),
        status,
        kind,
        "sound call failed",
    );
    answer
}

/// Send a render to the first account that takes it, and say which did.
async fn ask_pool(
    state: &ProxyState,
    cfg: &RouterConfig,
    client: &CodexClientHeaders,
    entry: &RequestEntry,
    tool: UpstreamTool,
    arguments: &Value,
    deadline: Instant,
) -> Result<(String, ToolReply), ErrorCode> {
    let Accounts { open, mut limited } = accounts(state, cfg);
    for id in open {
        let answer = ask(
            state,
            cfg,
            &id,
            client,
            entry,
            tool,
            arguments,
            deadline,
            Purpose::Render,
        )
        .await;
        // No verdict on the request itself: the next render starts elsewhere.
        let why = match &answer {
            Answer::Rejected { .. } => Some("rejected"),
            Answer::Unsupported { .. } => Some("unsupported"),
            Answer::Unclear { .. } => Some("unclear"),
            Answer::Reply(_) | Answer::NotSent | Answer::Refused { .. } => None,
        };
        if let Some(why) = why {
            state.sound.demote(&id, why, state.router.now());
        }
        match answer {
            Answer::Reply(r) => return Ok((id, r)),
            // Certainly not taken on: the only two ways to the next account.
            Answer::NotSent => {}
            Answer::Refused { status, .. } => limited |= status == 429,
            Answer::Rejected { .. } | Answer::Unsupported { .. } => {
                return Err(ErrorCode::Unavailable);
            }
            Answer::Unclear { .. } => return Err(ErrorCode::UnknownOutcome),
        }
    }
    Err(if limited {
        ErrorCode::Limited
    } else {
        ErrorCode::Unavailable
    })
}

/// Take one render to its end, in the background.
async fn run_render(
    state: ProxyState,
    task: Arc<Task>,
    render: Render,
    client: CodexClientHeaders,
    entry: RequestEntry,
    _slot: Slot,
) {
    let _end = EndOnDrop(task.clone());
    let cfg = state.config.current();
    let deadline = Instant::now() + Duration::from_secs(cfg.sound.render_timeout_secs);
    let first = ask_pool(
        &state,
        &cfg,
        &client,
        &entry,
        render.tool,
        &render.arguments,
        deadline,
    )
    .await;
    let (account, reply) = match first {
        Ok(x) => x,
        Err(code) => {
            task.settle(TaskState::Failed(code));
            return;
        }
    };
    let mut at = judge(&account, None, reply, render.tool);
    let (mut pause, mut failed_polls) = (FIRST_POLL, 0);
    while let Verdict::Open(up) = at {
        let next = Instant::now() + pause;
        if next >= deadline || failed_polls >= MAX_FAILED_POLLS {
            at = Verdict::Lost(Some(up));
            break;
        }
        tokio::time::sleep_until(next).await;
        pause = (pause * 2).min(MAX_POLL);
        let limit = deadline.min(Instant::now() + LOOKUP_TIMEOUT);
        at = look_up(&state, &cfg, &up, &client, &entry, limit).await;
        // A lookup that failed says nothing about the render: ask again.
        if let Verdict::Lost(_) = at {
            failed_polls += 1;
            at = Verdict::Open(up);
        } else {
            failed_polls = 0;
        }
    }
    // As in `ask_pool`: the account answered, but settled nothing.
    let why = match &at {
        Verdict::Lost(_) => Some("no_outcome"),
        Verdict::Failed(ErrorCode::Unavailable) => Some("unavailable"),
        Verdict::Done { .. } | Verdict::Open(_) | Verdict::Failed(_) => None,
    };
    if let Some(why) = why {
        state.sound.demote(&account, why, state.router.now());
    }
    finish(&state, &task, at);
}

/// Where a reply leaves a render.
enum Verdict {
    Done {
        at: UpstreamTask,
        size: Option<u64>,
    },
    /// Still rendering upstream.
    Open(UpstreamTask),
    Failed(ErrorCode),
    /// No telling; with a task, it can be asked about again later.
    Lost(Option<UpstreamTask>),
}

/// Read a reply about a render on `account`. `known` is its upstream id when
/// the reply answers a lookup.
fn judge(account: &str, known: Option<&str>, r: ToolReply, tool: UpstreamTool) -> Verdict {
    let open = r.is_open();
    let over = r.says_failed();
    let up = known
        .map(str::to_string)
        .or(r.task_id)
        .map(|id| UpstreamTask {
            account: account.to_string(),
            id,
        });
    if let Some(code) = r.error {
        return match (code, up) {
            (ErrorCode::UnknownOutcome, Some(up)) if open => Verdict::Open(up),
            (ErrorCode::UnknownOutcome, up) => Verdict::Lost(up),
            // The only thing a speech render can fail to find is its voice.
            (ErrorCode::NotFound, _) if tool == UpstreamTool::ExtendAudio => {
                Verdict::Failed(ErrorCode::VoiceUnavailable)
            }
            (ErrorCode::NotFound, _) if tool == UpstreamTool::GenerateAudio => {
                Verdict::Failed(ErrorCode::Unavailable)
            }
            // It takes no voice, so the words are what it refused.
            (ErrorCode::VoiceUnavailable, _) if tool == UpstreamTool::GenerateAudio => {
                Verdict::Failed(ErrorCode::VoiceRequired)
            }
            (code, _) => Verdict::Failed(code),
        };
    }
    match (up, r.wav) {
        (Some(at), Some(w)) => Verdict::Done { at, size: w.size },
        (Some(_), None) if over => Verdict::Failed(ErrorCode::Unavailable),
        (Some(up), None) => Verdict::Open(up),
        // Without its id the clip could never be fetched again.
        (None, _) => Verdict::Lost(None),
    }
}

/// Ask the render's own account how it stands. An answer that is about the
/// lookup rather than the render (busy, not found yet) reads as `Lost`.
async fn look_up(
    state: &ProxyState,
    cfg: &RouterConfig,
    up: &UpstreamTask,
    client: &CodexClientHeaders,
    entry: &RequestEntry,
    deadline: Instant,
) -> Verdict {
    let tool = UpstreamTool::GetAudioResult;
    let arguments = json!({"task_id": up.id});
    let answer = ask(
        state,
        cfg,
        &up.account,
        client,
        entry,
        tool,
        &arguments,
        deadline,
        Purpose::Result,
    )
    .await;
    let Answer::Reply(r) = answer else {
        return Verdict::Lost(Some(up.clone()));
    };
    match judge(&up.account, Some(&up.id), r, tool) {
        Verdict::Failed(ErrorCode::NotFound | ErrorCode::Limited | ErrorCode::InvalidArgument) => {
            Verdict::Lost(Some(up.clone()))
        }
        v => v,
    }
}

/// Settle `task` as `at` says, and count a finished render once.
fn finish(state: &ProxyState, task: &Task, at: Verdict) {
    match at {
        Verdict::Done { at, size } => {
            state.sound.promote(&at.account);
            let target = account_key(&at.account);
            if task.settle(TaskState::Done { at, size }) {
                let usage = UsageRecord {
                    ts: state.clock.now(),
                    model: MODEL.to_string(),
                    target,
                    requests: 1,
                    ..Default::default()
                };
                if state.ledger.record(&usage).is_err() {
                    tracing::warn!("failed to record sound usage");
                }
            }
        }
        Verdict::Failed(code) => {
            task.settle(TaskState::Failed(code));
        }
        Verdict::Lost(Some(up)) | Verdict::Open(up) => {
            task.settle(TaskState::Unresolved(up));
        }
        Verdict::Lost(None) => {
            task.settle(TaskState::Failed(ErrorCode::UnknownOutcome));
        }
    }
}

/// A client asks about a render the router stopped waiting for: one lookup.
async fn ask_again(
    state: &ProxyState,
    cfg: &RouterConfig,
    task: &Task,
    up: &UpstreamTask,
    caller: &Caller,
    deadline: Instant,
) -> TaskState {
    let until = deadline.min(Instant::now() + LOOKUP_TIMEOUT);
    let at = look_up(state, cfg, up, &caller.client, &caller.entry, until).await;
    // Still rendering, or no time left to find out: shown as pending, asked
    // about again next time.
    let out_of_time = matches!(at, Verdict::Lost(_)) && Instant::now() >= deadline;
    if out_of_time || matches!(at, Verdict::Open(_)) {
        return TaskState::Running;
    }
    finish(state, task, at);
    task.state()
}

/// The stock voices, read at most once every [`VOICES_TTL_SECS`]. When a new
/// read fails, the older list goes on serving.
async fn voices(
    state: &ProxyState,
    cfg: &RouterConfig,
    caller: &Caller,
    deadline: Instant,
) -> Result<Arc<Vec<Voice>>, ErrorCode> {
    let now = state.clock.now();
    if let Some(v) = state.sound.fresh_voices(now) {
        return Ok(v);
    }
    let reading = tokio::time::timeout_at(deadline, state.sound.voices_read.lock()).await;
    let read = match &reading {
        Err(_) => Err(ErrorCode::Unavailable),
        Ok(_) => {
            // Whoever held it may just have read them.
            if let Some(v) = state.sound.fresh_voices(now) {
                return Ok(v);
            }
            read_voices(state, cfg, caller, deadline).await
        }
    };
    let now = state.clock.now();
    let mut list = state.sound.voices.lock();
    match (read, list.as_mut()) {
        (Ok(voices), _) => {
            let voices = Arc::new(voices);
            *list = Some(VoiceList {
                due: now + ChronoDuration::seconds(VOICES_TTL_SECS),
                voices: voices.clone(),
            });
            Ok(voices)
        }
        (Err(_), Some(older)) => {
            older.due = older
                .due
                .max(now + ChronoDuration::seconds(VOICES_RETRY_SECS));
            Ok(older.voices.clone())
        }
        (Err(code), None) => Err(code),
    }
}

/// Read the stock voices from the first account with a usable list. Reading
/// changes nothing upstream, so any other answer moves on to the next one.
async fn read_voices(
    state: &ProxyState,
    cfg: &RouterConfig,
    caller: &Caller,
    deadline: Instant,
) -> Result<Vec<Voice>, ErrorCode> {
    let Accounts { open, mut limited } = accounts(state, cfg);
    for id in open {
        if Instant::now() >= deadline {
            break;
        }
        let answer = ask(
            state,
            cfg,
            &id,
            &caller.client,
            &caller.entry,
            UpstreamTool::ListVoices,
            &json!({"source": VOICE_SOURCE}),
            deadline.min(Instant::now() + VOICES_TIMEOUT),
            Purpose::Voices,
        )
        .await;
        match answer {
            Answer::Reply(r) => {
                limited |= r.error == Some(ErrorCode::Limited);
                if let Some(voices) = usable_voices(&r) {
                    return Ok(voices);
                }
                tracing::warn!(account = %id, "unusable stock voice list; trying the next account");
            }
            Answer::Refused { status, .. } => limited |= status == 429,
            _ => {}
        }
    }
    Err(if limited {
        ErrorCode::Limited
    } else {
        ErrorCode::Unavailable
    })
}

/// The voices in a `list_voices` reply; `None` when it failed, lists another
/// source (the account owner's own voices), or has no usable voice. One
/// shorter than its `total` is used as it is, with a warning: what upstream
/// counts there is not known.
fn usable_voices(reply: &ToolReply) -> Option<Vec<Voice>> {
    if reply.error.is_some() || reply.structured["source"] != VOICE_SOURCE {
        return None;
    }
    let listed = reply.structured["voices"].as_array()?;
    let voices: Vec<Voice> = listed
        .iter()
        .filter_map(|v| {
            let voice_id = v["voice_id"].as_str()?;
            args::valid_voice_id(voice_id).then(|| Voice {
                voice_id: voice_id.to_string(),
                description: v["description"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .take(MAX_VOICE_DESCRIPTION_CHARS)
                    .collect(),
            })
        })
        .collect();
    if voices.is_empty() {
        return None;
    }
    if let Some(total) = reply.structured["total"].as_u64()
        && (listed.len() as u64) < total
    {
        tracing::warn!(
            listed = listed.len(),
            total,
            "the stock voice list is shorter than its total"
        );
    }
    Some(voices)
}

async fn handle_file(
    State(state): State<ProxyState>,
    identity: Option<Extension<CallerIdentity>>,
    headers: HeaderMap,
    Path(file_id): Path<String>,
) -> Response {
    let identity = identity.map(|e| e.0);
    if let Some(r) = refusal(&state, identity.as_ref()) {
        return r;
    }
    let cfg = state.config.current();
    let owner = identity.as_ref().and_then(|c| c.api_key_id.as_deref());
    let task = state
        .sound
        .tasks
        .by_file(&file_id, owner, &cfg.sound, state.clock.now());
    let Some((task, TaskState::Done { at, size })) = task.map(|t| {
        let at = t.state();
        (t, at)
    }) else {
        return error_response(
            DIALECT,
            StatusCode::NOT_FOUND,
            "not_found_error",
            "no such sound file, or it is no longer kept",
        );
    };
    let lookup = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let in_flight = enter(&state, FILES_PATH, lookup);
    let Some((resp, len)) = open_clip(&state, &cfg, &at, size, &in_flight.entry()).await else {
        return error_response(
            DIALECT,
            StatusCode::BAD_GATEWAY,
            "api_error",
            "the sound file could not be fetched; retry later",
        );
    };
    let mut chunks = resp.bytes_stream();
    let body = async_stream::stream! {
        let _in_flight = in_flight;
        let mut left = len;
        // The chunk that completes the file waits until the upstream has
        // ended too: once it is sent, the client takes the file as whole.
        let mut last = None;
        loop {
            match tokio::time::timeout(LOOKUP_TIMEOUT, chunks.next()).await {
                Ok(Some(Ok(c))) if c.is_empty() => {}
                Ok(Some(Ok(c))) if (c.len() as u64) < left => {
                    left -= c.len() as u64;
                    yield Ok::<Bytes, std::io::Error>(c);
                }
                Ok(Some(Ok(c))) if c.len() as u64 == left => {
                    left = 0;
                    last = Some(c);
                }
                Ok(None) if left == 0 => {
                    if let Some(c) = last.take() {
                        yield Ok(c);
                    }
                    return;
                }
                // Cut short, stalled or longer than announced: the client
                // sees a broken download, never a wrong file that looks whole.
                _ => {
                    yield Err(std::io::Error::other("sound download interrupted"));
                    return;
                }
            }
        }
    };
    let mut r = Response::new(Body::from_stream(body));
    let disposition = format!("attachment; filename=\"{}\"", file_name(&task));
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/wav"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    r
}

/// Start downloading a finished clip through a fresh link: the response and
/// its length.
async fn open_clip(
    state: &ProxyState,
    cfg: &RouterConfig,
    at: &UpstreamTask,
    size: Option<u64>,
    entry: &RequestEntry,
) -> Option<(reqwest::Response, u64)> {
    let answer = ask(
        state,
        cfg,
        &at.account,
        &CodexClientHeaders::default(),
        entry,
        UpstreamTool::GetAudioResult,
        &json!({"task_id": at.id}),
        Instant::now() + LOOKUP_TIMEOUT,
        Purpose::Result,
    )
    .await;
    let Answer::Reply(ToolReply {
        error: None,
        wav: Some(wav),
        ..
    }) = answer
    else {
        return None;
    };
    let Some(mut link) = wav.url.as_deref().and_then(download_link) else {
        tracing::warn!("sound file link is not on the expected host; refused");
        return None;
    };
    let mut to = Destination::PublicOnly;
    if let Some(origin) = state.sound.download_origin.read().as_ref() {
        to = Destination::Any;
        let mut local = origin.clone();
        local.set_path(link.path());
        local.set_query(link.query());
        link = local;
    }
    // The shared client follows no redirect and adds no header of its own:
    // the link is its own permission, so no token goes to that host.
    let sent = state.http.get(to, link).ok()?.send();
    let resp = tokio::time::timeout(LOOKUP_TIMEOUT, sent)
        .await
        .ok()?
        .ok()?;
    let Some(len) = resp.content_length().or(wav.size).or(size) else {
        tracing::warn!("sound file has no known length; refused");
        return None;
    };
    if resp.status() != reqwest::StatusCode::OK || len == 0 || len > MAX_FILE_BYTES {
        tracing::warn!(
            status = resp.status().as_u16(),
            "sound file could not be fetched"
        );
        return None;
    }
    Some((resp, len))
}

/// `raw` when it is an `https` link, on the default port and without a user
/// part, to a host below `oaiusercontent.com`.
fn download_link(raw: &str) -> Option<Url> {
    let u = Url::parse(raw).ok()?;
    let host_ok = matches!(u.host(), Some(Host::Domain(d))
        if d.len() > DOWNLOAD_HOST_SUFFIX.len() && d.ends_with(DOWNLOAD_HOST_SUFFIX));
    (host_ok
        && u.scheme() == "https"
        && u.port().is_none()
        && u.username().is_empty()
        && u.password().is_none())
    .then_some(u)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_links_below_the_download_host_pass() {
        for ok in [
            "https://files.oaiusercontent.com/files/a/raw?sig=1",
            "https://a.b.OAIusercontent.com:443/x",
        ] {
            assert!(download_link(ok).is_some(), "{ok}");
        }
        for bad in [
            "http://files.oaiusercontent.com/x",
            "https://oaiusercontent.com/x",
            "https://.oaiusercontent.com/x",
            "https://eviloaiusercontent.com/x",
            "https://files.oaiusercontent.com.evil.example/x",
            "https://evil.example/files.oaiusercontent.com",
            "https://evil.example#.oaiusercontent.com",
            "https://evil.example\\.oaiusercontent.com/x",
            "https://files.oaiusercontent.com@evil.example/x",
            "https://user@files.oaiusercontent.com/x",
            "https://files.oaiusercontent.com:8443/x",
            "https://127.0.0.1/x",
            "file:///etc/passwd",
            "sediment://file_1",
            "",
        ] {
            assert!(download_link(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn lock_keys_are_invisible_to_the_account() {
        assert_eq!(lock_key("a"), "sound:acct:a");
        assert_eq!(
            pill_router_core::account_health::account_of_key(&lock_key("a")),
            None
        );
    }

    #[test]
    fn base_url_prefers_the_public_url_then_the_request_host() {
        let mut cfg = RouterConfig::default();
        let uri = Uri::from_static("/v1/mcp/sound");
        let mut h = HeaderMap::new();
        assert_eq!(
            base_url(&cfg, &h, &uri),
            format!("http://{}", cfg.server.bind)
        );
        h.insert(header::HOST, HeaderValue::from_static("localhost:8317"));
        assert_eq!(base_url(&cfg, &h, &uri), "http://localhost:8317");
        cfg.server.public_url = Some("https://router.example.com/".into());
        assert_eq!(base_url(&cfg, &h, &uri), "https://router.example.com");
    }
}
