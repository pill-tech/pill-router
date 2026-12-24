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
//! - **Failures stay with Sound.** They lock `sound:acct:{id}` at most, a key
//!   no other route, health check or quota view reads.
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
use pill_router_core::routing::{LockKind, account_key};
use pill_router_core::usage::{ErrorProvenance, UsageRecord};
use pill_router_core::{
    ApiDialect, CallerIdentity, ErrorCaller, OAuthCredential, RouterConfig, SubscriptionProvider,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use url::{Host, Url};

use crate::engine::{DEFAULT_TRANSIENT_LOCK_SECS, error_response, record_error};
use crate::oauth::{CodexClientHeaders, http_oauth_allowed};
use crate::state::ProxyState;
use args::{Call, Render};
use tasks::{EndOnDrop, Slot, Task, TaskState, TaskStore, UpstreamTask};
use upstream::{Answer, ToolReply, UpstreamTool};

/// The endpoint, as `/v1/capabilities` names it.
pub const MCP_PATH: &str = "/v1/mcp/sound";
const FILES_PATH: &str = "/v1/sound/files/";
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
const MAX_VOICE_DESCRIPTION_CHARS: usize = 500;

/// Backoff of an account that refused Sound's sign-in or plan.
const AUTH_LOCK_SECS: i64 = 300;
/// Backoff of an account at its limit, when it names none.
const LIMIT_LOCK_SECS: i64 = 60;
const MAX_LOCK_SECS: i64 = 3600;
const LIMITED: &str = "sound_limited";

/// Why a tool call has no clip, in the router's words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorCode {
    InvalidArgument,
    Blocked,
    Limited,
    VoiceUnavailable,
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
            Self::VoiceUnavailable => "voice_unavailable",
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
    read_at: DateTime<Utc>,
    voices: Arc<Vec<Voice>>,
}

/// Sound's state in the proxy: renders and the stock voice list, in memory.
#[derive(Default)]
pub struct Sound {
    tasks: TaskStore,
    /// The stock voices. Held while they are read, so callers arriving
    /// together share one request.
    voices: tokio::sync::Mutex<Option<VoiceList>>,
    download_origin: parking_lot::RwLock<Option<Url>>,
}

impl Sound {
    /// Tests only: fetch clips from `origin` (a local mock) instead of the
    /// link's own host. The link is still checked first.
    #[doc(hidden)]
    pub fn set_download_origin(&self, origin: Url) {
        *self.download_origin.write() = Some(origin);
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
        available: !sub_refused
            && accounts(state, cfg).open.iter().any(|id| {
                cfg.account(id)
                    .is_some_and(|a| crate::capabilities::account_usable(state, a))
            }),
    })
}

/// The two routes. `limit` is the data plane's body limit.
pub(crate) fn routes(limit: usize) -> Router<ProxyState> {
    let limit = DefaultBodyLimit::max(limit.min(MAX_REQUEST_BYTES));
    Router::new()
        // Any other method, `GET` included, answers 405: no server-initiated
        // stream and no session to end.
        .route(MCP_PATH, post(handle_mcp).layer(limit))
        .route("/v1/sound/files/{id}", get(handle_file))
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
    error_caller: ErrorCaller,
    base_url: String,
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
                let _in_flight = state.inflight.enter();
                let lookup = |name: &str| {
                    headers
                        .get(name)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string)
                };
                let caller = Caller {
                    key: identity.and_then(|c| c.api_key_id),
                    client: CodexClientHeaders::from_headers(&headers),
                    error_caller: ErrorCaller::from_request(lookup, None),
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
    let call = match args::parse(name, arguments) {
        Ok(c) => c,
        Err(why) => return failure(None, ErrorCode::InvalidArgument, &why),
    };
    let reply_wait = Duration::from_secs(cfg.sound.reply_wait_secs);
    match call {
        Call::Render(render) => {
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
                caller.error_caller,
                slot,
            ));
            let at = task.wait(reply_wait).await;
            show(&task, &at, &caller.base_url)
        }
        Call::Result { task_id } => {
            let now = state.clock.now();
            let owner = caller.key.as_deref();
            let Some(task) = state.sound.tasks.get(&task_id, owner, &cfg.sound, now) else {
                return failed(None, ErrorCode::NotFound);
            };
            let mut at = task.wait(reply_wait).await;
            if let TaskState::Unresolved(up) = &at {
                at = ask_again(state, &cfg, &task, up, &caller, reply_wait).await;
            }
            show(&task, &at, &caller.base_url)
        }
        Call::ListVoices {
            query,
            limit,
            offset,
        } => match voices(state, &cfg, &caller, reply_wait).await {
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
        Call::GetVoice { voice_id } => match voices(state, &cfg, &caller, reply_wait).await {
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
    Accounts { open, limited }
}

/// The account's token. Unlike a model request, an account without one is
/// only passed over, never flagged.
async fn credential(state: &ProxyState, id: &str) -> Option<OAuthCredential> {
    if let Some(r) = state.refresher() {
        match r.fresh(id).await {
            Ok(c) => return Some(c),
            Err(_) => {
                tracing::warn!(account = %id, "credential refresh failed; using stored credential");
            }
        }
    }
    let secret = state
        .db
        .account_credential_secret(&state.vault, id)
        .ok()??;
    OAuthCredential::from_secret(&secret).ok()
}

/// One call on account `id`. Its failure is recorded by code alone. With
/// `may_lock` (a call any account could take) the outcome also sets or lifts
/// Sound's own lock on the account.
#[allow(clippy::too_many_arguments)]
async fn ask(
    state: &ProxyState,
    cfg: &RouterConfig,
    id: &str,
    client: &CodexClientHeaders,
    error_caller: ErrorCaller,
    tool: UpstreamTool,
    arguments: &Value,
    deadline: Instant,
    may_lock: bool,
) -> Answer {
    let Some(acct) = cfg.account(id).filter(|a| a.enabled) else {
        return Answer::NotSent;
    };
    let Some(cred) = credential(state, id).await else {
        return Answer::NotSent;
    };
    let sent_at = state.router.now();
    let answer = upstream::call(state, cfg, acct, &cred, client, tool, arguments, deadline).await;
    let (kind, status, lock_secs) = match &answer {
        Answer::Reply(r) if r.error == Some(ErrorCode::Limited) => {
            (LIMITED, None, Some(LIMIT_LOCK_SECS))
        }
        Answer::Reply(_) => {
            // A lookup that works says nothing about a render limit.
            if may_lock {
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
        Answer::Refused { status, .. } => ("sound_auth", Some(*status), Some(AUTH_LOCK_SECS)),
        Answer::Rejected { status } => ("sound_rejected", Some(*status), None),
        Answer::Unclear { status } => ("sound_unclear", *status, Some(DEFAULT_TRANSIENT_LOCK_SECS)),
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
    let key = account_key(id);
    tracing::warn!(target = %key, status, code = kind, "sound call failed");
    record_error(
        state,
        error_caller,
        ErrorProvenance::Upstream,
        MODEL,
        Some(&key),
        status,
        kind,
        "sound call failed",
    );
    answer
}

/// Call `tool` on the first account that takes it, and say which did.
async fn ask_pool(
    state: &ProxyState,
    cfg: &RouterConfig,
    client: &CodexClientHeaders,
    error_caller: ErrorCaller,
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
            error_caller,
            tool,
            arguments,
            deadline,
            true,
        )
        .await;
        match answer {
            Answer::Reply(r) => return Ok((id, r)),
            // Certainly not taken on: the only two ways to the next account.
            Answer::NotSent => {}
            Answer::Refused { status, .. } => limited |= status == 429,
            Answer::Rejected { .. } => return Err(ErrorCode::Unavailable),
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
    error_caller: ErrorCaller,
    _slot: Slot,
) {
    let _end = EndOnDrop(task.clone());
    let cfg = state.config.current();
    let deadline = Instant::now() + Duration::from_secs(cfg.sound.render_timeout_secs);
    let first = ask_pool(
        &state,
        &cfg,
        &client,
        error_caller,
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
        at = look_up(&state, &cfg, &up, &client, error_caller, limit).await;
        // A lookup that failed says nothing about the render: ask again.
        if let Verdict::Lost(_) = at {
            failed_polls += 1;
            at = Verdict::Open(up);
        } else {
            failed_polls = 0;
        }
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
    error_caller: ErrorCaller,
    deadline: Instant,
) -> Verdict {
    let tool = UpstreamTool::GetAudioResult;
    let arguments = json!({"task_id": up.id});
    let answer = ask(
        state,
        cfg,
        &up.account,
        client,
        error_caller,
        tool,
        &arguments,
        deadline,
        false,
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
    wait: Duration,
) -> TaskState {
    let deadline = Instant::now() + wait.min(LOOKUP_TIMEOUT);
    let at = look_up(
        state,
        cfg,
        up,
        &caller.client,
        caller.error_caller,
        deadline,
    )
    .await;
    if let Verdict::Open(_) = at {
        // Still rendering: shown as pending, asked about again next time.
        return TaskState::Running;
    }
    finish(state, task, at);
    task.state()
}

/// The stock voices, read at most once every [`VOICES_TTL_SECS`].
async fn voices(
    state: &ProxyState,
    cfg: &RouterConfig,
    caller: &Caller,
    wait: Duration,
) -> Result<Arc<Vec<Voice>>, ErrorCode> {
    let deadline = Instant::now() + wait.min(LOOKUP_TIMEOUT);
    let Ok(mut cached) = tokio::time::timeout_at(deadline, state.sound.voices.lock()).await else {
        return Err(ErrorCode::Unavailable);
    };
    let now = state.clock.now();
    if let Some(list) = cached.as_ref()
        && now - list.read_at < ChronoDuration::seconds(VOICES_TTL_SECS)
    {
        return Ok(list.voices.clone());
    }
    let (_, reply) = ask_pool(
        state,
        cfg,
        &caller.client,
        caller.error_caller,
        UpstreamTool::ListVoices,
        &json!({"source": VOICE_SOURCE}),
        deadline,
    )
    .await
    .map_err(|c| match c {
        ErrorCode::Limited => ErrorCode::Limited,
        _ => ErrorCode::Unavailable,
    })?;
    let list = read_voices(&reply).ok_or(match reply.error {
        Some(ErrorCode::Limited) => ErrorCode::Limited,
        _ => ErrorCode::Unavailable,
    })?;
    let voices = Arc::new(list);
    *cached = Some(VoiceList {
        read_at: now,
        voices: voices.clone(),
    });
    Ok(voices)
}

/// The voices in a `list_voices` reply; `None` when it failed or lists
/// another source (the account owner's own voices).
fn read_voices(reply: &ToolReply) -> Option<Vec<Voice>> {
    if reply.error.is_some() || reply.structured["source"] != VOICE_SOURCE {
        return None;
    }
    let voices = reply.structured["voices"].as_array()?;
    Some(
        voices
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
            .collect(),
    )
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
    let in_flight = state.inflight.enter();
    let Some((resp, len)) = open_clip(&state, &cfg, &at, size, &headers).await else {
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
        while left > 0 {
            match tokio::time::timeout(LOOKUP_TIMEOUT, chunks.next()).await {
                Ok(Some(Ok(c))) if c.len() as u64 <= left => {
                    left -= c.len() as u64;
                    yield Ok::<Bytes, std::io::Error>(c);
                }
                // Cut short, stalled or longer than announced: the client
                // sees a broken download, never a short file that looks whole.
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
    headers: &HeaderMap,
) -> Option<(reqwest::Response, u64)> {
    let lookup = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let answer = ask(
        state,
        cfg,
        &at.account,
        &CodexClientHeaders::default(),
        ErrorCaller::from_request(lookup, None),
        UpstreamTool::GetAudioResult,
        &json!({"task_id": at.id}),
        Instant::now() + LOOKUP_TIMEOUT,
        false,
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
    if let Some(origin) = state.sound.download_origin.read().as_ref() {
        let mut local = origin.clone();
        local.set_path(link.path());
        local.set_query(link.query());
        link = local;
    }
    // The shared client follows no redirect and adds no header of its own:
    // the link is its own permission, so no token goes to that host.
    let sent = state.http.get(link).send();
    let resp = tokio::time::timeout(LOOKUP_TIMEOUT, sent)
        .await
        .ok()?
        .ok()?;
    let len = resp.content_length().or(wav.size).or(size)?;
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
