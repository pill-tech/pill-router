//! ACP-first subscription router.
//!
//! Clients talk ACP to pill-router; pill-router picks a subscription account
//! with the shared model pool router (quota bucket graph, strategies, locks)
//! and relays the session to that account's official harness process.
//!
//! Client-facing session ids are owned by the router and map onto
//! `(account, harness process, harness session id)`. If the account reports a
//! quota / usage-limit error before any user-visible output was forwarded, the
//! router locks the account, re-creates the session on the next candidate and
//! replays the prompt, so the client never sees the failed attempt.
//!
//! Security properties:
//! - Harness sessions never run in a client-chosen directory by default: each
//!   session gets a fresh `0700` scratch directory outside `data_dir`
//!   (removed when the session closes). With `acp.allow_client_cwd = true` a
//!   client `cwd` is canonicalized and refused if it is inside `data_dir`.
//!   A Grok session has no tools to use that directory with, so it gets a
//!   scratch directory either way.
//! - An agent->client request is answered only by the connection that owns its
//!   session, so one connection can never answer another session's permission
//!   prompt. A session that moves to another connection takes its unanswered
//!   requests along, and they are cancelled when it is closed.
//! - Every prompt is admitted through the configured [`CallerPolicy`] (model
//!   allowlist, per-key rate limit, monthly cap) and recorded in the usage ledger.

use axum::extract::ws::Utf8Bytes;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use pill_router_core::ClientFamily;
use pill_router_core::catalog::{DiscoveredEntry, HARNESS_SPEED_REFUSAL_SECS, RouteSource};
use pill_router_core::config::AccountConfig;
use pill_router_core::events::{
    ActivityEventKind, ActivitySeverity, NewActivityEvent, is_duplicate_hard_lock,
    summary_account_switch, summary_quota_lock, summary_repeated_failures,
};
use pill_router_core::modality::PromptCaps;
use pill_router_core::pricing::{reference_pricing, token_cost_usd};
use pill_router_core::quota::{BucketKind, SCOPED_FALLBACK_GENERAL_FULL_PCT};
use pill_router_core::routing::{
    Candidate, HarnessRejection, LockKind, ModelPoolRouter, PlannedTierKind, RouteError,
    SessionGuard, SessionKey, SessionKeySource, TRANSIENT_ESCALATION_THRESHOLD, account_key,
    account_model_key, skip_is_harness_rejection,
};
use pill_router_core::shutdown::{HARNESS_SHUTDOWN_MSG, SHUTDOWN_CUT_KIND};
use pill_router_core::usage::{ErrorEvent, ErrorProvenance, UsageRecord};
use pill_router_core::usage_study::{
    LedgerKind, NewLedgerEntry, SOURCE_DATA_PLANE, quoted_error_field,
};
use pill_router_core::{
    CallerIdentity, CallerPolicy, ConfigStore, Database, RouterConfig, SubscriptionProvider,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::error::{AccountWork, AcpError, AcpResult, quota_rpc};
use crate::grok::AUTH_REQUIRED;
use crate::harness::{
    AcpChild, ChildEvent, ChildSessionGuard, HarnessManager, prompt_capabilities,
};
use crate::outbound::{
    self, ClientQueue, ClientSink, Limits, Outgoing, Refused, Room, Tag, Transport,
};
use crate::protocol::{
    HARNESS_VALIDATION_SUMMARY, Message, PROTOCOL_VERSION, RequestId, RpcError, TurnUsage, codes,
    harness_quota_banner, harness_validation_banner, is_harness_quota_banner, is_visible_update,
    methods, parse_harness_quota_reset, quota_signal_masking,
};
use crate::removal::unless_removed;

const SESSION_NEW_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a new session waits for a slot on its last candidate account
/// (see `acp.max_concurrent_sessions_per_account`); earlier candidates that
/// are full are skipped at once.
const PERMIT_WAIT: Duration = Duration::from_secs(60);
/// Longest a queued session sleeps before re-reading the concurrency limit
/// (so a raised limit applies without waiting for a release).
const PERMIT_RECHECK: Duration = Duration::from_secs(1);
/// While waiting on several full accounts, how long one wait on the
/// preferred account lasts before the others are tried again.
const FULL_POLL: Duration = Duration::from_millis(250);
/// Once a one-shot prompt was cut or its deadline passed, how long its caller
/// may take to read each of the events left: a caller that keeps reading gets
/// all of them, one that stopped reading is given up on after this long.
const TAIL_READ_GRACE: Duration = Duration::from_secs(5);
/// Events that may be left with the end of a one-shot prompt: with fewer, the
/// end waits with them, and a caller that was given up on keeps this many.
const TAIL_CAPACITY: usize = 256;
/// How long a turn that asked its client something waits for a client to come
/// back and answer, however soon idle sessions are dropped otherwise.
const ANSWER_WAIT: Duration = Duration::from_secs(6 * 3600);
/// Least time between two passive model captures of one account that list
/// the same models (a changed list is recorded at once).
const MODEL_CAPTURE_EVERY: Duration = Duration::from_secs(600);
const CANCEL_GRACE: Duration = Duration::from_secs(5);
/// ACP session modes preferred for headless sessions (`/v1` requests and
/// account checks), in order: the read-only planning mode where advertised,
/// else a read-only mode (`codex-acp`), else the asking default.
const HEADLESS_MODES: [&str; 3] = ["plan", "read-only", "default"];
/// The same for Claude Code, which changes the model in planning mode (Haiku
/// 5.5 is answered by Sonnet 5.5), so that one comes last. What keeps these
/// sessions off the host is that they have no tools ([`headless_session_meta`]),
/// not their mode.
const CLAUDE_HEADLESS_MODES: [&str; 3] = ["default", "read-only", "plan"];

/// The `configOptions` entry of a `session/new` result for `category`
/// (matched on `category`, else on `id`).
pub(crate) fn config_option<'a>(session_new: &'a Value, category: &str) -> Option<&'a Value> {
    let opts = session_new.get("configOptions")?.as_array()?;
    opts.iter()
        .find(|o| o.get("category").and_then(Value::as_str) == Some(category))
        .or_else(|| {
            opts.iter()
                .find(|o| o.get("id").and_then(Value::as_str) == Some(category))
        })
}

/// Values a select config option offers (flat or grouped `options`).
pub(crate) fn config_option_values(opt: &Value) -> Vec<&str> {
    let mut out = Vec::new();
    for o in opt
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(v) = o.get("value").and_then(Value::as_str) {
            out.push(v);
        }
        for g in o
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(v) = g.get("value").and_then(Value::as_str) {
                out.push(v);
            }
        }
    }
    out
}

/// How to select the harness model on a new child session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelSelect {
    /// The session already uses it: send nothing.
    AlreadySet,
    /// `session/set_config_option` on the model option that offers it.
    ConfigOption { config_id: String },
    /// `session/set_model`: no model option, or the model is not one of its
    /// advertised values (aliases, unlisted model ids). `fallback_config_id`
    /// is the advertised model option, tried once when the harness has no
    /// `session/set_model` (some accept unlisted ids there).
    SetModel { fallback_config_id: Option<String> },
}

/// Pick how to select `model` from a `session/new` result: through its
/// `configOptions` model option only when that option offers `model` as a
/// value, else `session/set_model`.
pub fn model_select(session_new: &Value, model: &str) -> ModelSelect {
    if config_option(session_new, "model")
        .and_then(|opt| opt.get("currentValue"))
        .and_then(Value::as_str)
        == Some(model)
    {
        return ModelSelect::AlreadySet;
    }
    model_select_explicit(session_new, model)
}

/// Like [`model_select`], but never [`ModelSelect::AlreadySet`]: for a
/// session that may have moved off the model its `session/new` result
/// names.
pub(crate) fn model_select_explicit(session_new: &Value, model: &str) -> ModelSelect {
    let Some(opt) = config_option(session_new, "model") else {
        return ModelSelect::SetModel {
            fallback_config_id: None,
        };
    };
    match opt.get("id").and_then(Value::as_str) {
        Some(config_id) if config_option_values(opt).contains(&model) => {
            ModelSelect::ConfigOption {
                config_id: config_id.to_string(),
            }
        }
        config_id => ModelSelect::SetModel {
            fallback_config_id: config_id.map(str::to_string),
        },
    }
}

/// How to select the headless mode on a new child session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadlessModeSelect {
    /// Legacy `session/set_mode` with this mode id.
    SetMode(&'static str),
    /// `session/set_config_option` on the advertised mode option.
    SetConfigOption {
        config_id: String,
        value: &'static str,
    },
}

impl HeadlessModeSelect {
    pub fn mode(&self) -> &'static str {
        match self {
            Self::SetMode(m) => m,
            Self::SetConfigOption { value, .. } => value,
        }
    }
}

/// The headless mode to request from a `session/new` result of `provider`'s
/// harness: the first of [`HEADLESS_MODES`] ([`CLAUDE_HEADLESS_MODES`] for
/// Claude Code, whatever the model) offered by a `configOptions` mode option,
/// else listed in `modes.availableModes`. `None` (send nothing) when neither
/// offers one or the harness already uses it.
pub fn headless_mode_select(
    provider: SubscriptionProvider,
    session_new: &Value,
) -> Option<HeadlessModeSelect> {
    let wanted = match provider {
        SubscriptionProvider::ClaudeCode => CLAUDE_HEADLESS_MODES,
        SubscriptionProvider::Codex
        | SubscriptionProvider::Antigravity
        | SubscriptionProvider::Muse
        | SubscriptionProvider::Grok => HEADLESS_MODES,
    };
    if let Some(opt) = config_option(session_new, "mode") {
        let values = config_option_values(opt);
        if let (Some(config_id), Some(want)) = (
            opt.get("id").and_then(Value::as_str),
            wanted.into_iter().find(|w| values.contains(w)),
        ) {
            if opt.get("currentValue").and_then(Value::as_str) == Some(want) {
                return None;
            }
            return Some(HeadlessModeSelect::SetConfigOption {
                config_id: config_id.to_string(),
                value: want,
            });
        }
    }
    let modes = session_new
        .pointer("/modes/availableModes")
        .and_then(Value::as_array)?;
    let want = wanted.into_iter().find(|want| {
        modes
            .iter()
            .any(|m| m.get("id").and_then(Value::as_str) == Some(*want))
    })?;
    if session_new
        .pointer("/modes/currentModeId")
        .and_then(Value::as_str)
        == Some(want)
    {
        return None;
    }
    Some(HeadlessModeSelect::SetMode(want))
}

/// The headless mode a `session/new` result leads to requesting (see
/// [`headless_mode_select`]).
pub fn headless_mode(provider: SubscriptionProvider, session_new: &Value) -> Option<&'static str> {
    headless_mode_select(provider, session_new).map(|m| m.mode())
}

/// The `_meta` of a `session/new` nobody works in: a headless routed session
/// or a probe, one prompt and then closed. `model` as every session names it.
///
/// Claude Code also gets its own options for the session:
///
/// - no tools, neither its own (`tools`) nor those of MCP servers set up in
///   the account home or sent in an organization's managed settings
///   (`managedMcpServers`), and of the account's claude.ai connectors
///   (`strictMcpConfig`; `tools` alone leaves all three on). So no tool
///   runs, whatever a prompt or a reply says and whatever mode the session
///   is in. Hooks set up on the host (in the account home or in managed
///   settings) still run. A request that brings its own tools is never
///   served by a harness;
/// - attachments off, so an `@path` in the prompt stays text instead of
///   putting that host file in the model's context;
/// - automatic memory off, so Claude Code does not make a memory folder for
///   the session's working directory in the account home, where one would
///   stay behind for every session;
/// - not persisted, so no transcript stays in the account home.
///
/// They are set here and not in the harness environment or its
/// `settings.json`, which native `/acp` sessions on the same process and
/// home share.
pub(crate) fn headless_session_meta(provider: SubscriptionProvider, model: Option<&str>) -> Value {
    let mut meta = json!({});
    if let Some(m) = model {
        meta["model"] = json!(m);
    }
    if provider == SubscriptionProvider::ClaudeCode {
        meta["claudeCode"] = json!({"options": {
            "tools": [],
            "strictMcpConfig": true,
            "persistSession": false,
            "env": {
                "CLAUDE_CODE_DISABLE_ATTACHMENTS": "1",
                "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1",
            },
        }});
    }
    meta
}

/// Largest transcript replayed into a fresh harness session after failover.
pub const MAX_REPLAY_BYTES: usize = 256 * 1024;
/// Assistant text kept per turn for replay.
const MAX_TURN_TEXT: usize = 64 * 1024;

/// Identity of one client connection (stdio, WebSocket, HTTP caller).
#[derive(Debug, Clone, PartialEq)]
pub struct ConnCtx {
    /// Stable id of the connection: agent->client requests are only accepted
    /// back from the connection they were sent to.
    pub conn_id: String,
    pub caller: CallerIdentity,
    /// Whether this connection's client declared `session.notices` at its
    /// last `initialize` (held by the connection: gone when it closes).
    notices: NoticeOptIn,
}

/// A connection's `session.notices` opt-in. `None`: a connection that is
/// never sent notices (stateless HTTP requests, whatever they declare).
#[derive(Debug, Clone, Default)]
struct NoticeOptIn(Option<Arc<AtomicBool>>);

impl NoticeOptIn {
    fn on_connection() -> Self {
        Self(Some(Arc::new(AtomicBool::new(false))))
    }

    /// A handle a session keeps to its owner connection's opt-in: it stops
    /// counting once that connection is gone.
    fn handle(&self) -> Weak<AtomicBool> {
        self.0.as_ref().map(Arc::downgrade).unwrap_or_default()
    }
}

/// Two contexts are the same connection's when they share its opt-in.
impl PartialEq for NoticeOptIn {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
}

impl ConnCtx {
    /// The in-process / stdio connection (no data-plane caller identity).
    pub fn local() -> Self {
        Self {
            conn_id: "local".into(),
            caller: CallerIdentity::default(),
            notices: NoticeOptIn::on_connection(),
        }
    }

    /// A fresh connection id for a connection-oriented transport.
    pub fn connection(prefix: &str, caller: CallerIdentity) -> Self {
        Self {
            conn_id: format!("{prefix}-{}", uuid::Uuid::new_v4().simple()),
            caller,
            notices: NoticeOptIn::on_connection(),
        }
    }

    /// Stateless HTTP requests of one caller share a connection id.
    pub fn http(caller: CallerIdentity) -> Self {
        let who = caller
            .api_key_id
            .clone()
            .unwrap_or_else(|| "anonymous".into());
        Self {
            conn_id: format!("http:{who}"),
            caller,
            notices: NoticeOptIn::default(),
        }
    }
}

/// A per-session scratch working directory, removed on drop.
#[derive(Debug)]
pub struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    /// Create `<root>/sess-<uuid>` (both `0700`). Refuses a root inside
    /// `data_dir`, a symlinked root and (on Unix) a root owned by another user.
    pub fn create(root: &Path, data_dir: &Path) -> AcpResult<Self> {
        let refuse = |why: &str| {
            Err(AcpError::Config(format!(
                "acp.scratch_dir {}: {why}",
                root.display()
            )))
        };
        if std::fs::symlink_metadata(root).is_ok_and(|m| m.file_type().is_symlink()) {
            return refuse("must not be a symlink");
        }
        crate::util::create_private_dir(root)?;
        let meta = std::fs::symlink_metadata(root)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return refuse("must be a real directory");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let Ok(owner) = std::fs::metadata(data_dir).map(|m| m.uid())
                && meta.uid() != owner
            {
                return refuse("is owned by another user");
            }
        }
        let root_c = root.canonicalize()?;
        if let Ok(data_c) = data_dir.canonicalize()
            && root_c.starts_with(&data_c)
        {
            return Err(AcpError::Config(format!(
                "acp.scratch_dir {} must be outside the data directory",
                root.display()
            )));
        }
        let path = root_c.join(format!("sess-{}", uuid::Uuid::new_v4().simple()));
        crate::util::create_private_dir(&path)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Validate a client-supplied working directory (only with `allow_client_cwd`).
pub fn validate_client_cwd(cwd: &str, data_dir: &Path) -> AcpResult<PathBuf> {
    let p = Path::new(cwd);
    if !p.is_absolute() {
        return Err(AcpError::Rpc(RpcError::invalid_params(
            "cwd must be an absolute path",
        )));
    }
    let c = p
        .canonicalize()
        .map_err(|_| AcpError::Rpc(RpcError::invalid_params("cwd does not exist")))?;
    let data_c = data_dir
        .canonicalize()
        .unwrap_or_else(|_| data_dir.to_path_buf());
    if c.starts_with(&data_c) || data_c.starts_with(&c) {
        return Err(AcpError::Rpc(RpcError::invalid_params(
            "cwd must not contain or be inside the router data directory",
        )));
    }
    Ok(c)
}

/// Event stream produced by [`AcpRouter::run_prompt`] for the HTTP data-plane bridge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum PromptEvent {
    /// A raw ACP `session/update` payload (`params.update`).
    Update(Value),
    Done {
        stop_reason: String,
        account_id: String,
        /// The tokens the harness says the turn used (`None`: it did not
        /// say, or what it counts is not known, see [`TurnUsage`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TurnUsage>,
    },
    Error {
        quota: bool,
        message: String,
        /// How the caller should lock the account (`None` = not a limit).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lock_kind: Option<LockKind>,
        /// Provider-reported reset time of the limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at: Option<DateTime<Utc>>,
        /// The account's sign-in was refused (Grok; already flagged).
        #[serde(default)]
        needs_signin: bool,
        /// The provider refused the prompt itself (Grok): it says nothing of
        /// the account, and no other would answer.
        #[serde(default)]
        refused: bool,
    },
    /// The caller left so much of the reply unread, or left it for so long,
    /// that the router gave up on it: the updates before this are not the
    /// whole reply. Says nothing about the account, which must neither be
    /// locked nor credited for it.
    CallerStalled,
}

/// The events of a one-shot prompt, ending with one that says how it ended.
///
/// The updates are read straight from the turn's byte-limited queue, and the
/// end travels beside it, so it arrives however full that queue got. Dropping
/// this cancels the turn.
pub struct PromptEvents {
    updates: ClientQueue,
    end: End,
}

enum End {
    Awaited(oneshot::Receiver<PromptEvent>),
    Known(PromptEvent),
    Given,
}

impl PromptEvents {
    /// The next event; `None` after the end of the turn.
    pub async fn recv(&mut self) -> Option<PromptEvent> {
        std::future::poll_fn(|cx| self.poll_recv(cx)).await
    }

    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<PromptEvent>> {
        // Nothing follows the end, not even an update a timed-out turn still
        // sent while it was being cancelled.
        if matches!(self.end, End::Given) {
            return Poll::Ready(None);
        }
        // The end is sent after the last update was queued: looked at first
        // and given last, it never overtakes one.
        if let End::Awaited(rx) = &mut self.end
            && let Poll::Ready(end) = Pin::new(rx).poll(cx)
        {
            self.end = End::Known(end.unwrap_or_else(|_| PromptEvent::Error {
                quota: false,
                message: "the turn ended unexpectedly".into(),
                lock_kind: None,
                resets_at: None,
                needs_signin: false,
                refused: false,
            }));
        }
        if let Poll::Ready(Some(update)) = self.updates.poll_value(cx) {
            return Poll::Ready(Some(PromptEvent::Update(update)));
        }
        match std::mem::replace(&mut self.end, End::Given) {
            End::Known(end) => Poll::Ready(Some(end)),
            End::Given => Poll::Ready(None),
            awaited => {
                self.end = awaited;
                Poll::Pending
            }
        }
    }
}

impl std::fmt::Debug for PromptEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PromptEvents").finish_non_exhaustive()
    }
}

impl futures::Stream for PromptEvents {
    type Item = PromptEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<PromptEvent>> {
        self.poll_recv(cx)
    }
}

/// Why a Grok account needs a sign-in.
const GROK_SIGNED_OUT: &str = "the Grok CLI is signed out";

/// Why the last candidate of a session could not be used.
#[derive(Debug, Clone)]
enum Failure {
    Quota {
        message: String,
        kind: LockKind,
        resets_at: Option<DateTime<Utc>>,
    },
    /// The account is at its concurrent session limit (not its fault).
    AtCapacity,
    /// The harness rejected the model itself (client-safe message), and
    /// what the rejections said (an exclusion only while every one was).
    /// Kept only while every failure so far was one: see
    /// [`note_model_rejected`].
    ModelUnsupported(String, HarnessRejection),
    /// A Grok account's sign-in was refused, and why (client-safe).
    SignedOut {
        account_id: String,
        reason: String,
    },
    Other(String),
}

/// Remember that a candidate's harness rejected the model. Any other
/// failure already seen wins (the model may still be servable once that
/// clears), so the session reports `ModelUnsupported` only when every
/// candidate that failed rejected the model.
fn note_model_rejected(
    session: &RoutedSession,
    client_message: String,
    rejection: HarnessRejection,
) {
    session.harness_rejections.fetch_add(1, Ordering::SeqCst);
    let mut last = session.last_error.lock();
    let rejection = match &*last {
        None => rejection,
        Some(Failure::ModelUnsupported(_, seen)) => seen.and(rejection),
        Some(_) => return,
    };
    *last = Some(Failure::ModelUnsupported(client_message, rejection));
}

/// Whether a failed model selection is the harness's own answer, as opposed
/// to a local transport failure (timeout, dead, exited or closed harness)
/// that says nothing about the model. A harness that is no longer alive
/// never answered for the model, whatever the error says.
fn is_harness_answer(e: &RpcError, child: &AcpChild) -> bool {
    const LOCAL: [&str; 6] = [
        "harness did not answer",
        "harness is not running",
        "harness stdin closed",
        "harness dropped the request",
        "harness exited",
        HARNESS_SHUTDOWN_MSG,
    ];
    child.is_alive() && !LOCAL.iter().any(|p| e.message.starts_with(p))
}

/// Remember that a candidate was at its concurrent session limit, unless
/// a real limit was already seen (that one is reported).
fn note_at_capacity(session: &RoutedSession) {
    let mut last = session.last_error.lock();
    if !matches!(*last, Some(Failure::Quota { .. })) {
        *last = Some(Failure::AtCapacity);
    }
}

#[derive(Default)]
struct GateState {
    /// A prompt is in flight.
    active: bool,
    /// User-visible output was forwarded: no more transparent failover.
    committed: bool,
    /// A limit-looking error frame arrived before commit (heuristic: transient).
    quota_msg: Option<String>,
    /// Antigravity's quota banner arrived after output was already shown:
    /// the turn is delivered as is, but the account is locked afterwards.
    post_commit_quota: Option<String>,
    /// Antigravity's account-verification banner arrived. Its text (a
    /// one-time sign-in link) is never kept or forwarded: before commit the
    /// turn fails over, after commit the account is flagged once it ends.
    validation: bool,
}

#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    quota: Notify,
    /// The model selected in the harness for this binding, if any: masked,
    /// like the session's model names, out of error text before it is read
    /// as a limit.
    harness_model: Option<String>,
    /// The account this binding runs on.
    account_id: String,
    /// The router set this session's speed option: a `config_option_update`
    /// that turns it slower is a refusal (see `forward_events`).
    speed_watch: bool,
}

/// A session's way to its client: the attached connection's queue, or what
/// waits for the next one.
struct Outbox {
    sink: Option<ClientSink>,
    backlog: VecDeque<Outgoing>,
    backlog_bytes: usize,
    backlog_limit: usize,
    /// Updates dropped from the backlog since the client detached.
    dropped: u64,
    /// When the session lost its client (while `sink` is `None`).
    detached_at: Instant,
}

impl Outbox {
    fn new(sink: Option<ClientSink>, backlog_limit: usize) -> Self {
        Self {
            sink,
            backlog: VecDeque::new(),
            backlog_bytes: 0,
            backlog_limit,
            dropped: 0,
            detached_at: Instant::now(),
        }
    }

    /// Queue `m` for the attached client, or keep it for the next one.
    /// Never closes a session: that locks every outbox. A connection over
    /// its limit is only marked, and its own task closes its sessions.
    fn deliver(&mut self, m: Outgoing) {
        let Some(sink) = &self.sink else {
            return self.keep(m);
        };
        let m = match sink.push(m) {
            Ok(()) => return,
            // The connection is closing, and this session with it.
            Err(Refused::Ended) => return,
            Err(Refused::Over(_)) if sink.transport() != Transport::Sse => return,
            Err(Refused::Over(m)) => {
                tracing::warn!(
                    transport = sink.transport().as_str(),
                    sessions = 1,
                    queued_bytes = sink.cut_bytes().unwrap_or_default(),
                    "detached a client that stopped reading"
                );
                m
            }
            Err(Refused::Closed(m)) => m,
        };
        self.detach();
        self.keep(m);
    }

    /// Let go of the client. What an event stream was not handed yet goes
    /// back to the front of the backlog.
    fn detach(&mut self) {
        let Some(sink) = self.sink.take() else {
            return;
        };
        let mut items = sink.take_back();
        self.detached_at = sink.closed_at().unwrap_or_else(Instant::now);
        items.retain(|m| m.tag != Tag::Notice);
        items.append(&mut self.backlog);
        self.set_backlog(items);
    }

    fn set_backlog(&mut self, items: VecDeque<Outgoing>) {
        self.backlog_bytes = items.iter().map(Outgoing::cost).sum();
        self.backlog = items;
        self.trim();
    }

    fn keep(&mut self, m: Outgoing) {
        if m.tag == Tag::Notice {
            return;
        }
        self.backlog_bytes += m.cost();
        self.backlog.push_back(m);
        self.trim();
    }

    /// Drop the oldest messages past the limit (never the only one). An
    /// agent->client request dropped here is sent again at the re-attach.
    fn trim(&mut self) {
        let backlog_bytes = self.backlog_bytes;
        while self.backlog_bytes > self.backlog_limit && self.backlog.len() > 1 {
            let Some(m) = self.backlog.pop_front() else {
                break;
            };
            self.backlog_bytes -= m.cost();
            if m.tag != Tag::Plain {
                continue;
            }
            if self.dropped == 0 {
                tracing::warn!(
                    backlog_bytes,
                    "no client is reading this session: dropping its oldest updates"
                );
            }
            self.dropped += 1;
        }
    }

    /// Hand `sink` everything kept, then every request of `pending` that was
    /// not part of it. A kept request that is no longer pending is left out.
    /// `sink` may end here, cut off by what it already had waiting.
    fn attach(&mut self, sink: &ClientSink, mut pending: Vec<(u64, Utf8Bytes)>) {
        let mut items = std::mem::take(&mut self.backlog);
        items.retain(|m| match m.tag {
            Tag::Request(n) => match pending.iter().position(|(p, _)| *p == n) {
                Some(i) => {
                    pending.remove(i);
                    true
                }
                None => false,
            },
            _ => true,
        });
        let kept = items.len();
        items.extend(
            pending
                .into_iter()
                .map(|(n, text)| Outgoing::shared(text, Tag::Request(n))),
        );
        match sink.replay(items) {
            Ok(()) => {
                self.backlog_bytes = 0;
                self.sink = Some(sink.clone());
                if self.dropped > 0 {
                    tracing::info!(
                        dropped = self.dropped,
                        "a client re-attached after updates were dropped"
                    );
                    self.dropped = 0;
                }
            }
            // Gone already: still detached. The requests sent again are
            // pending all the same, and not part of the backlog.
            Err(mut items) => {
                items.truncate(kept);
                self.set_backlog(items);
            }
        }
    }

    /// Since when no client reads this session (`None`: one does).
    fn detached_since(&self) -> Option<Instant> {
        match &self.sink {
            Some(sink) => sink.closed_at(),
            None => Some(self.detached_at),
        }
    }
}

/// Admission of concurrent harness sessions on one account.
#[derive(Default)]
struct AccountGate {
    in_use: Mutex<usize>,
    released: Notify,
}

/// One slot of an account's concurrent harness sessions, held from before
/// `session/new` until the session's teardown has finished.
struct SessionPermit {
    gate: Arc<AccountGate>,
}

impl Drop for SessionPermit {
    fn drop(&mut self) {
        {
            let mut n = self.gate.in_use.lock();
            *n = n.saturating_sub(1);
        }
        self.gate.released.notify_waiters();
    }
}

/// Everything one harness session holds, released together when it ends
/// however it ends (normal completion, error, failover, a refused model,
/// cancellation of the bind, idle pruning, client disconnect): the session
/// is closed inside the harness (`session/cancel` first when a turn was cut
/// off), its count on the harness ends, the harness recycle policy runs,
/// and only then is the account's concurrency slot freed.
struct ChildLease {
    harness: Arc<HarnessManager>,
    account_id: String,
    child: Arc<AcpChild>,
    guard: Option<ChildSessionGuard>,
    /// The harness session id, once `session/new` returned one.
    child_sid: Option<String>,
    /// `session/new` was sent but never answered: the harness may hold a
    /// session the router cannot name.
    opening: bool,
    /// A turn was still running: cancel it before closing.
    cancel_first: bool,
    permit: Option<SessionPermit>,
    /// The harness session's own directory, when it is not the session's.
    scratch: Option<ScratchDir>,
}

impl Drop for ChildLease {
    fn drop(&mut self) {
        // Already torn down inline (see `Binding::teardown_keeping_permit`).
        if !self.opening
            && self.guard.is_none()
            && self.child_sid.is_none()
            && self.permit.is_none()
        {
            return;
        }
        if self.opening {
            self.child.note_unclosed_session();
        }
        let guard = self.guard.take();
        let permit = self.permit.take();
        let child_sid = self.child_sid.take();
        let child = self.child.clone();
        let harness = self.harness.clone();
        let account_id = std::mem::take(&mut self.account_id);
        let cancel_first = self.cancel_first;
        let scratch = self.scratch.take();
        let teardown = async move {
            if let Some(sid) = child_sid {
                if cancel_first {
                    child.notify(methods::SESSION_CANCEL, json!({"sessionId": sid}));
                }
                let outcome = child.close_session(&sid).await;
                tracing::debug!(account = %account_id, ?outcome, "closed harness session");
            }
            drop(scratch);
            drop(guard);
            harness.after_session_end(&account_id, &child).await;
            drop(permit);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn(teardown);
            }
            // No runtime left (process exit): the counts are released with
            // the future; the harness processes end with the manager.
            Err(_) => drop(teardown),
        }
    }
}

struct Binding {
    account: AccountConfig,
    child: Arc<AcpChild>,
    child_sid: String,
    gate: Arc<Gate>,
    forwarder: JoinHandle<()>,
    _guard: Option<SessionGuard>,
    /// Fresh harness session in the middle of a conversation: the next prompt
    /// carries a transcript of the earlier turns.
    needs_replay: bool,
    lease: ChildLease,
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.forwarder.abort();
        self.child.unsubscribe(&self.child_sid);
        // Dropped mid-turn (caller gone, timeout): stop the turn first.
        self.lease.cancel_first = self.gate.state.lock().active;
    }
}

impl Binding {
    /// Tear the binding down for a rebind on the same account, keeping its
    /// concurrency slot for the new binding: the forwarder stops, the
    /// harness session is closed, its count on the harness ends and the
    /// recycle policy runs, all before this returns. The slot thus changes
    /// hands without `acp.max_concurrent_sessions_per_account` ever being
    /// exceeded, and the rebind never waits on (or is refused by) its own
    /// slot. Cancelled midway, the binding's drop finishes the teardown and
    /// frees the slot. Returns the account and its slot.
    async fn teardown_keeping_permit(mut self) -> Option<(String, SessionPermit)> {
        self.forwarder.abort();
        self.child.unsubscribe(&self.child_sid);
        let cancel_first = self.gate.state.lock().active;
        let lease = &mut self.lease;
        lease.cancel_first = cancel_first;
        if let Some(sid) = lease.child_sid.clone() {
            if cancel_first {
                lease
                    .child
                    .notify(methods::SESSION_CANCEL, json!({"sessionId": sid}));
            }
            let outcome = lease.child.close_session(&sid).await;
            tracing::debug!(account = %lease.account_id, ?outcome, "closed harness session before a rebind");
            // Only once closed: a cancelled close is retried by the drop.
            lease.child_sid = None;
            lease.cancel_first = false;
        }
        drop(lease.guard.take());
        lease
            .harness
            .after_session_end(&lease.account_id, &lease.child)
            .await;
        let permit = lease.permit.take()?;
        Some((lease.account_id.clone(), permit))
    }
}

struct RoutedSession {
    id: String,
    /// Canonical model: routing, harness selection and operator records.
    model: String,
    /// Model name the client asked for (canonical or alias): admission and
    /// every client-facing message.
    requested_model: String,
    cwd: String,
    mcp_servers: Value,
    session_key: Option<SessionKey>,
    /// Pinned to one account by the HTTP bridge: no failover, no locks, no pool bookkeeping
    /// (the proxy's own failover loop owns those decisions).
    pinned: bool,
    /// The model's route was discovered or matched a wildcard when the
    /// session opened. Such a route can stop resolving (negative cache,
    /// aged-out discovery, catalog switched off): a later bind then fails
    /// instead of running the harness's default model under this name (so
    /// does one of an explicit route's name once it is removed: see
    /// `AcpRouter::never_default`).
    dynamic_route: bool,
    /// Candidates whose harness rejected the model (at selection, or held
    /// off by an earlier rejection's pair lock).
    harness_rejections: AtomicUsize,
    candidates: Mutex<VecDeque<Candidate>>,
    binding: tokio::sync::Mutex<Option<Binding>>,
    /// `(harness, harness session id)` of the current binding, for cancellation.
    current: Mutex<Option<(Arc<AcpChild>, String, String)>>,
    /// The account the session was last bound to (kept across failures, to
    /// report a switch to another account).
    served_by: Mutex<Option<String>>,
    outbox: Mutex<Outbox>,
    /// When the last prompt ended or, before any did, the session opened.
    last_used: Mutex<Instant>,
    last_error: Mutex<Option<Failure>>,
    /// Connection that receives this session's agent->client requests.
    owner_conn: Mutex<String>,
    /// That connection's `session.notices` opt-in (dead once it closed).
    owner_notices: Mutex<Weak<AtomicBool>>,
    /// Data-plane key that created the session (other keys cannot use it).
    owner_key: Option<String>,
    /// No interactive client (HTTP `/v1/*` bridge): agent->client requests are
    /// answered (cancelled) immediately so a prompt can never hang.
    headless: bool,
    /// The canonical speed asked for, set on each `codex-acp` and
    /// `claude-agent-acp` harness session through its `speed` config option
    /// (see [`crate::speed`]); other harnesses run at standard.
    speed: Option<&'static str>,
    /// The reasoning effort asked for (else the model's default), set on a
    /// Grok session through the option it offers for it; other harnesses
    /// choose their own.
    effort: Option<String>,
    /// The request's system text, which each Grok session opened for it gets
    /// as its rules. Never logged.
    rules: Option<String>,
    /// The speed the current harness session runs at (when one was asked).
    speed_used: Mutex<Option<&'static str>>,
    /// Completed turns (user text, assistant text) for failover replay.
    history: Mutex<Vec<(String, String)>>,
    /// Assistant text streamed during the current turn.
    turn_text: Mutex<String>,
    /// Changes as a turn starts (under the outbox lock) and as it ends, so a
    /// request a turn left open is told from one that is still waited for.
    turn: AtomicU64,
    /// Set once the session was closed (its requests were cancelled then).
    closed: AtomicBool,
    /// The session's own working directory (`None`: `cwd` is the client's).
    scratch: Option<ScratchDir>,
}

impl RoutedSession {
    /// `ctx`'s connection owns this session from now on (its agent->client
    /// requests and notices go there). Lock order: `outbox` before these.
    fn set_owner(&self, ctx: &ConnCtx) {
        *self.owner_conn.lock() = ctx.conn_id.clone();
        *self.owner_notices.lock() = ctx.notices.handle();
    }

    /// Whether this session's client takes `notice` updates: an interactive
    /// session whose owner connection is open and declared
    /// `session.notices` at its last `initialize`.
    fn takes_notices(&self) -> bool {
        !self.headless
            && self
                .owner_notices
                .lock()
                .upgrade()
                .is_some_and(|f| f.load(Ordering::SeqCst))
    }

    /// Send a harness notification to the client, or keep it for the next.
    fn emit(&self, method: &str, mut params: Value) {
        let m = if self.headless {
            // The HTTP bridge reads the updates alone, as values.
            let update = (method == methods::SESSION_UPDATE)
                .then(|| params.as_object_mut()?.remove("update"))
                .flatten();
            let Some(update) = update else { return };
            Outgoing::parsed(update)
        } else {
            Outgoing::call(None, method, &params, Tag::Plain)
        };
        self.outbox.lock().deliver(m);
    }

    /// Send a `notice` update only to a live sink whose owner connection
    /// takes notices, decided under the outbox lock (so a re-attach never
    /// slips in between); never backlogged, so nothing decided for one
    /// connection is replayed to another.
    fn emit_notice(&self, method: &str, params: &Value) {
        let mut ob = self.outbox.lock();
        if self.takes_notices() {
            ob.deliver(Outgoing::call(None, method, params, Tag::Notice));
        }
    }

    /// `ctx`'s connection takes over this session with `sink`: owner first,
    /// then the backlog and the unanswered `requests` flushed to it, all
    /// under the outbox lock (a notice is decided on the new owner's opt-in
    /// from then on, and a new request goes to the new owner). `false` when
    /// the session is closing (with its connection, or as abandoned) or
    /// `sink` is no longer read; a client attached before then stays, unless
    /// `sink` was only cut off by the flush.
    fn reattach(&self, requests: &AgentRequests, sink: ClientSink, ctx: &ConnCtx) -> bool {
        let mut ob = self.outbox.lock();
        if sink.is_closed()
            || sink.is_ended()
            || ob.sink.as_ref().is_some_and(ClientSink::is_ended)
            || self.closed.load(Ordering::SeqCst)
        {
            return false;
        }
        ob.detach();
        self.set_owner(ctx);
        ob.attach(&sink, requests.messages_of(self));
        !sink.is_closed()
    }

    fn touch(&self) {
        *self.last_used.lock() = Instant::now();
    }

    /// The session is ready: the time nobody uses it counts from now on, not
    /// from before its harness was started.
    fn opened(&self) {
        let mut ob = self.outbox.lock();
        if ob.sink.is_none() {
            ob.detached_at = Instant::now();
        }
        self.touch();
    }

    /// How to lock an account for harness error `e`, with every model name
    /// the client controls (requested, canonical and `harness_model`) masked
    /// out of its free text first: a harness echoing `bad-quota` is not
    /// reporting a quota.
    fn limit_kind(&self, e: &RpcError, harness_model: Option<&str>) -> Option<LockKind> {
        e.lock_kind_masking(&[
            &self.requested_model,
            &self.model,
            harness_model.unwrap_or_default(),
        ])
    }

    fn account_id(&self) -> Option<String> {
        self.current.lock().as_ref().map(|(_, _, a)| a.clone())
    }

    /// Whether a client is connected.
    fn is_attached(&self) -> bool {
        self.outbox.lock().detached_since().is_none()
    }

    /// Whether the session is closed, or will be with its connection.
    fn is_closing(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
            || self
                .outbox
                .lock()
                .sink
                .as_ref()
                .is_some_and(ClientSink::is_ended)
    }

    /// [`AcpError::SessionNotFound`] once the session is closed.
    fn refuse_if_closed(&self) -> AcpResult<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(AcpError::SessionNotFound(self.id.clone()));
        }
        Ok(())
    }

    /// Mark a session closed if, as of `now`, nobody will miss it: its last
    /// client left and its last prompt ended more than `max_idle` ago. A
    /// prompt still running keeps it, unless that prompt asked something and
    /// both the question and the client's absence are older than
    /// `answer_wait`, whatever is queued behind it. Decided under the outbox
    /// lock, which a client takes to come back and a prompt to start, so none
    /// slips in between.
    ///
    /// A client that times out and retries keeps its session, and with it the
    /// account slot, for as long as it goes on: it is using the session, even
    /// if every turn waits for an answer that never comes.
    fn abandon(
        &self,
        requests: &AgentRequests,
        now: Instant,
        max_idle: Duration,
        answer_wait: Duration,
    ) -> bool {
        let older = |t: Instant, limit: Duration| now.saturating_duration_since(t) > limit;
        let ob = self.outbox.lock();
        let Some(since) = ob.detached_since() else {
            return false;
        };
        if !older(since, max_idle) {
            return false;
        }
        let free = self.binding.try_lock();
        // Read only now: a prompt that ended just before the lock was tried
        // has marked the session as used by then.
        if !older(*self.last_used.lock(), max_idle) {
            return false;
        }
        let abandoned = free.is_ok()
            || requests
                .waiting_since(self)
                .is_some_and(|asked| older(asked, answer_wait) && older(since, answer_wait));
        if abandoned {
            self.closed.store(true, Ordering::SeqCst);
        }
        abandoned
    }

    /// Transcript of earlier turns for replay into a fresh harness session.
    fn transcript(&self) -> Option<String> {
        let h = self.history.lock();
        if h.is_empty() {
            return None;
        }
        let mut out = String::from(
            "[Context: this conversation moved to a new session. Earlier turns follow; continue from there.]\n",
        );
        for (u, a) in h.iter() {
            out.push_str("\nUser: ");
            out.push_str(u);
            out.push_str("\nAssistant: ");
            out.push_str(a);
            out.push('\n');
        }
        Some(out)
    }
}

/// Marks its session as used when dropped: at the end of a prompt, however it
/// ends (its future may be dropped at any await).
struct UsedUntilDrop<'a>(&'a RoutedSession);

impl Drop for UsedUntilDrop<'_> {
    fn drop(&mut self) {
        self.0.touch();
    }
}

struct PendingAgentRequest {
    /// The number in its client-facing id, in the order they were asked.
    number: u64,
    session_id: String,
    session: Weak<RoutedSession>,
    child: Weak<AcpChild>,
    child_id: RequestId,
    /// The request as sent to the client: sent again to one that re-attaches.
    message: Utf8Bytes,
    asked_at: Instant,
    /// The session's turn that asked.
    turn: u64,
}

/// Agent->client requests awaiting a client's answer, by client-facing id.
/// Only the connection that owns the session then may answer one. Lock order:
/// a session's `outbox`, then this, then the session's `owner_conn`.
#[derive(Default)]
struct AgentRequests(Mutex<HashMap<String, PendingAgentRequest>>);

impl AgentRequests {
    /// Remove and return request `id` if connection `conn_id` may answer it.
    fn answered_by(&self, conn_id: &str, id: &str) -> Option<PendingAgentRequest> {
        let mut g = self.0.lock();
        let session = g.get(id)?.session.upgrade()?;
        let owned = *session.owner_conn.lock() == conn_id;
        owned.then(|| g.remove(id)).flatten()
    }

    /// What `session`'s current turn asked and still waits for, by number.
    /// Not a question an earlier turn left open, nor one whose harness is
    /// gone: nobody waits for those answers.
    fn open_of<T>(
        &self,
        session: &RoutedSession,
        take: impl Fn(&PendingAgentRequest) -> T,
    ) -> Vec<T> {
        let turn = session.turn.load(Ordering::SeqCst);
        self.0
            .lock()
            .values()
            .filter(|p| p.session_id == session.id && p.turn == turn)
            .filter(|p| p.child.upgrade().is_some_and(|c| c.is_alive()))
            .map(take)
            .collect()
    }

    /// The requests to send to a client that re-attaches, oldest first.
    fn messages_of(&self, session: &RoutedSession) -> Vec<(u64, Utf8Bytes)> {
        let mut out = self.open_of(session, |p| (p.number, p.message.clone()));
        out.sort_unstable_by_key(|(n, _)| *n);
        out
    }

    /// Since when `session`'s current turn waits for an answer.
    fn waiting_since(&self, session: &RoutedSession) -> Option<Instant> {
        self.open_of(session, |p| p.asked_at).into_iter().min()
    }

    /// Cancel (answer) every pending request of `session_id`.
    fn purge(&self, session_id: &str) {
        let purged: Vec<PendingAgentRequest> = {
            let mut g = self.0.lock();
            let keys: Vec<_> = g
                .iter()
                .filter(|(_, p)| p.session_id == session_id)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| g.remove(&k)).collect()
        };
        for p in purged {
            if let Some(child) = p.child.upgrade() {
                child.respond(p.child_id, Ok(cancelled_outcome()));
            }
        }
    }
}

/// Session summary for observability (no secrets).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionInfo {
    pub session_id: String,
    pub model: String,
    pub account_id: Option<String>,
}

pub struct AcpRouter {
    config: ConfigStore,
    pool: Arc<ModelPoolRouter>,
    db: Database,
    harness: Arc<HarnessManager>,
    sessions: Mutex<HashMap<String, Arc<RoutedSession>>>,
    agent_requests: AgentRequests,
    next_agent_req: AtomicU64,
    policy: Mutex<Option<Arc<dyn CallerPolicy>>>,
    /// Per-account admission of concurrent harness sessions.
    gates: Mutex<HashMap<String, Arc<AccountGate>>>,
    /// Per-event stall timeout after a one-shot prompt ends ([`TAIL_READ_GRACE`]).
    tail_grace: Mutex<Duration>,
    /// Events left with the end of a one-shot prompt ([`TAIL_CAPACITY`]).
    tail_capacity: AtomicUsize,
    /// How long a turn waits for a client to answer ([`ANSWER_WAIT`]).
    answer_wait: Mutex<Duration>,
    /// Bytes a connection may leave unread and a detached session may keep.
    limits: Mutex<Limits>,
    /// How long a harness may take to select a model
    /// ([`SESSION_NEW_TIMEOUT`]).
    model_select_timeout: Mutex<Duration>,
    /// Last passive model capture per account: when, and a digest of the
    /// list (see [`MODEL_CAPTURE_EVERY`]).
    model_captures: Mutex<HashMap<String, (Instant, u64)>>,
    /// Serializes "was it already paused?" with the pause itself, so
    /// sessions hitting one account's limit together log one `quota_lock`.
    lock_notes: Mutex<()>,
}

impl AcpRouter {
    pub fn new(
        config: ConfigStore,
        pool: Arc<ModelPoolRouter>,
        db: Database,
        harness: Arc<HarnessManager>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            pool,
            db,
            harness,
            sessions: Mutex::new(HashMap::new()),
            agent_requests: AgentRequests::default(),
            next_agent_req: AtomicU64::new(1),
            policy: Mutex::new(None),
            gates: Mutex::new(HashMap::new()),
            tail_grace: Mutex::new(TAIL_READ_GRACE),
            tail_capacity: AtomicUsize::new(TAIL_CAPACITY),
            answer_wait: Mutex::new(ANSWER_WAIT),
            limits: Mutex::new(Limits::default()),
            model_select_timeout: Mutex::new(SESSION_NEW_TIMEOUT),
            model_captures: Mutex::new(HashMap::new()),
            lock_notes: Mutex::new(()),
        })
    }

    /// Record the models a harness offered in `session/new` for `account`
    /// (passive discovery: no extra RPC). Skipped while the catalog is off,
    /// and when the same list was recorded for the account within
    /// [`MODEL_CAPTURE_EVERY`]. They are stored as the account's *passive*
    /// rows: added or refreshed, never removed (a session may offer only
    /// part of what the account can use), and kept apart from the rows a
    /// poll lists, whose metadata wins (see `pill_router_core::catalog`).
    /// Ids the provider's passive filter rejects (Claude Code's picker
    /// aliases, see [`pill_router_core::catalog::passive_model_id_ok`]) are
    /// not stored.
    /// A recorded offer also lifts the account's learned exclusions of the
    /// models it offers that predate `asked_at` (when `session/new` was
    /// sent; see [`ModelPoolRouter::lift_listed_exclusions`]).
    /// Nothing is kept for an account that has left the config.
    pub fn capture_session_models(
        &self,
        account: &AccountConfig,
        created: &Value,
        asked_at: DateTime<Utc>,
    ) {
        use std::hash::{Hash, Hasher};
        // Grok's poller lists them: a session may offer the CLI's built-in
        // models, which the account need not have.
        if !self.config.current().catalog.enabled || account.provider == SubscriptionProvider::Grok
        {
            return;
        }
        let models = crate::catalog_sync::parse_session_models(created);
        if models.is_empty() {
            return;
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for m in &models {
            m.model_id.hash(&mut h);
            m.efforts.hash(&mut h);
        }
        let digest = h.finish();
        // In the account's turn: a removal deletes what was written before it.
        unless_removed(&self.config, &account.id, |_| {
            self.store_session_models(account, models, digest, asked_at);
        });
    }

    /// [`AcpRouter::capture_session_models`] for a configured account, whose
    /// offer has this `digest`.
    fn store_session_models(
        &self,
        account: &AccountConfig,
        models: Vec<DiscoveredEntry>,
        digest: u64,
        asked_at: DateTime<Utc>,
    ) {
        let now = Instant::now();
        {
            let mut seen = self.model_captures.lock();
            if seen.get(&account.id).is_some_and(|(at, d)| {
                *d == digest && now.duration_since(*at) < MODEL_CAPTURE_EVERY
            }) {
                return;
            }
            seen.insert(account.id.clone(), (now, digest));
        }
        // Every offered id lifts exclusions (a tier may name a picker alias
        // as its harness model); only the ones the provider's filter keeps
        // are stored.
        let ids: Vec<String> = models.iter().map(|m| m.model_id.clone()).collect();
        let stored: Vec<_> = models
            .into_iter()
            .filter(|m| {
                pill_router_core::catalog::passive_model_id_ok(account.provider, &m.model_id)
            })
            .collect();
        if !stored.is_empty()
            && let Err(e) = self.pool.catalog().upsert_discovery(
                &self.db,
                pill_router_core::catalog::DiscoveredSourceKind::Subscription,
                &account.id,
                stored,
                self.pool.now(),
            )
        {
            tracing::warn!(account = %account.id, error = %e, "could not record the models a harness offered");
            return;
        }
        let cfg = self.config.current();
        self.pool.lift_listed_exclusions(
            &cfg,
            &account.id,
            ids.iter().map(String::as_str),
            asked_at,
        );
    }

    /// Test hook: how long the caller of a one-shot prompt that was cut, or
    /// is past its deadline, may take to read each event left (default 5s).
    #[doc(hidden)]
    pub fn set_tail_read_grace(&self, grace: Duration) {
        *self.tail_grace.lock() = grace;
    }

    /// Test hook: how long a detached turn waits for a client to answer what
    /// it asked (default 6h).
    #[doc(hidden)]
    pub fn set_answer_wait(&self, wait: Duration) {
        *self.answer_wait.lock() = wait;
    }

    /// Test hook: how long a harness may take to select a model (default 60s).
    #[doc(hidden)]
    pub fn set_model_select_timeout(&self, timeout: Duration) {
        *self.model_select_timeout.lock() = timeout;
    }

    /// Test hook: how many events may be left, its end included, for a
    /// one-shot prompt to end without waiting for its caller (default 256,
    /// at least 1).
    #[doc(hidden)]
    pub fn set_tail_capacity(&self, capacity: usize) {
        self.tail_capacity.store(capacity.max(1), Ordering::SeqCst);
    }

    /// Test hook: how many bytes a new connection may leave unread (default
    /// 64 MiB), and a new session may keep without a client (default 128 MiB).
    #[doc(hidden)]
    pub fn set_queue_limits(&self, queue: usize, backlog: usize) {
        *self.limits.lock() = Limits { queue, backlog };
    }

    /// The queue of a new client connection.
    pub(crate) fn channel(&self, transport: Transport) -> (ClientSink, ClientQueue) {
        outbound::channel(transport, *self.limits.lock())
    }

    /// The queue of an in-process client, for [`AcpRouter::handle_with`]. A
    /// client that leaves too much unread is cut off: its queue ends, and
    /// [`AcpRouter::close_sessions_for`] then drops its sessions.
    pub fn client_channel(&self) -> (ClientSink, ClientQueue) {
        self.channel(Transport::Stdio)
    }

    /// Harness sessions holding a concurrency slot across every account
    /// (open, or still being torn down). Never blocks on a session.
    pub fn total_sessions_in_use(&self) -> usize {
        self.gates.lock().values().map(|g| *g.in_use.lock()).sum()
    }

    /// Harness sessions currently holding a concurrency slot on `account_id`
    /// (open, or still being torn down).
    pub fn sessions_in_use(&self, account_id: &str) -> usize {
        self.gates
            .lock()
            .get(account_id)
            .map_or(0, |g| *g.in_use.lock())
    }

    /// A concurrency slot on `account_id`, waiting at most `wait` for one
    /// (`acp.max_concurrent_sessions_per_account`, `0` = unlimited, read
    /// live so a config reload applies). `None` when none freed up in time.
    /// Dropping the returned future while it waits takes nothing.
    async fn acquire_permit(&self, account_id: &str, wait: Duration) -> Option<SessionPermit> {
        let gate = self
            .gates
            .lock()
            .entry(account_id.to_string())
            .or_default()
            .clone();
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            // Registered before the check, so a release between the check
            // and the wait is never missed.
            let released = gate.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            {
                let limit = self
                    .config
                    .current()
                    .acp
                    .max_concurrent_sessions_per_account;
                let mut n = gate.in_use.lock();
                if limit == 0 || *n < limit {
                    *n += 1;
                    return Some(SessionPermit { gate: gate.clone() });
                }
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return None;
            }
            let _ = tokio::time::timeout((deadline - now).min(PERMIT_RECHECK), released).await;
        }
    }

    /// Admit every ACP prompt through `policy` (model allowlist, rate limit, cap).
    pub fn set_caller_policy(&self, policy: Arc<dyn CallerPolicy>) {
        *self.policy.lock() = Some(policy);
    }

    fn admit(&self, caller: &CallerIdentity, model: &str) -> Result<(), RpcError> {
        if !caller.allows(model) {
            return Err(RpcError::new(
                codes::FORBIDDEN,
                format!("this API key may not use model `{model}`"),
            ));
        }
        let policy = self.policy.lock().clone();
        if let Some(p) = policy {
            p.admit_prompt(caller, model)
                .map_err(|m| RpcError::new(codes::FORBIDDEN, m))?;
        }
        Ok(())
    }

    /// Working directory for a new harness session (see the module docs).
    fn session_workdir(&self, requested: Option<&str>) -> AcpResult<(String, Option<ScratchDir>)> {
        let cfg = self.config.current();
        let data_dir = self.harness.data_dir();
        if cfg.acp.allow_client_cwd
            && let Some(cwd) = requested
        {
            let c = validate_client_cwd(cwd, data_dir)?;
            return Ok((c.display().to_string(), None));
        }
        let scratch = ScratchDir::create(&cfg.acp.scratch_root(), data_dir)?;
        Ok((scratch.path().display().to_string(), Some(scratch)))
    }

    pub fn pool(&self) -> &Arc<ModelPoolRouter> {
        &self.pool
    }

    pub fn harness(&self) -> &Arc<HarnessManager> {
        &self.harness
    }

    pub fn config(&self) -> &ConfigStore {
        &self.config
    }

    pub fn sessions(&self) -> Vec<SessionInfo> {
        let mut out: Vec<SessionInfo> = self
            .sessions
            .lock()
            .values()
            .map(|s| SessionInfo {
                session_id: s.id.clone(),
                model: s.model.clone(),
                account_id: s.account_id(),
            })
            .collect();
        out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        out
    }

    /// Handle one incoming client message on the local (stdio / in-process)
    /// connection. Returns the response for requests.
    pub async fn handle(
        self: &Arc<Self>,
        msg: Message,
        sink: Option<&ClientSink>,
    ) -> Option<Message> {
        self.handle_with(msg, sink, &ConnCtx::local()).await
    }

    /// Handle one incoming client message from connection `ctx`.
    /// Sessions created through this call send their notifications to `sink`.
    pub async fn handle_with(
        self: &Arc<Self>,
        msg: Message,
        sink: Option<&ClientSink>,
        ctx: &ConnCtx,
    ) -> Option<Message> {
        match msg {
            Message::Request { id, method, params } => {
                let result = self.dispatch(&method, params, sink, ctx).await;
                Some(Message::response(id, result))
            }
            Message::Notification { method, params } => {
                if method == methods::SESSION_CANCEL
                    && let Some(sid) = params.get("sessionId").and_then(Value::as_str)
                    && self.owned_session(sid, ctx).is_some()
                {
                    self.cancel(sid);
                }
                None
            }
            Message::Response { id, result } => {
                self.handle_client_response_from(ctx, &id, result);
                None
            }
        }
    }

    /// A session visible to `ctx` (created by the same data-plane key).
    fn owned_session(&self, sid: &str, ctx: &ConnCtx) -> Option<Arc<RoutedSession>> {
        self.sessions
            .lock()
            .get(sid)
            .filter(|s| s.owner_key == ctx.caller.api_key_id)
            .cloned()
    }

    async fn dispatch(
        self: &Arc<Self>,
        method: &str,
        params: Value,
        sink: Option<&ClientSink>,
        ctx: &ConnCtx,
    ) -> Result<Value, RpcError> {
        match method {
            methods::INITIALIZE => {
                note_client_notices(ctx, &params);
                Ok(self.initialize(&params))
            }
            methods::SESSION_NEW => {
                let model = params
                    .get("model")
                    .and_then(Value::as_str)
                    .or_else(|| params.pointer("/_meta/model").and_then(Value::as_str))
                    .map(str::to_string);
                let model = match model {
                    Some(m) => m,
                    None => self.default_model(&ctx.caller)?,
                };
                self.admit(&ctx.caller, &model)?;
                let (cwd, scratch) = self
                    .session_workdir(params.get("cwd").and_then(Value::as_str))
                    .map_err(|e| e.to_rpc())?;
                let mcp = params
                    .get("mcpServers")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                let session = self
                    .create_session(
                        model,
                        SessionOpts {
                            cwd,
                            scratch,
                            mcp_servers: mcp,
                            session_key: None,
                            sink: sink.cloned(),
                            owner_conn: ctx.conn_id.clone(),
                            owner_notices: ctx.notices.handle(),
                            owner_key: ctx.caller.api_key_id.clone(),
                            headless: false,
                            speed: None,
                            effort: None,
                            rules: None,
                        },
                    )
                    .await
                    .map_err(|e| e.to_rpc())?;
                // The connection ended while the session opened: nobody
                // would ever learn its id, or close it.
                if sink.is_some_and(ClientSink::is_ended) {
                    self.close_session(&session.id);
                    return Err(RpcError::internal("the connection closed"));
                }
                // A model-restricted key never learns internal account ids.
                let meta = if ctx.caller.allowed_models.is_empty() {
                    json!({"model": session.requested_model, "accountId": session.account_id()})
                } else {
                    json!({"model": session.requested_model})
                };
                Ok(json!({"sessionId": session.id, "_meta": {"pillRouter": meta}}))
            }
            methods::SESSION_PROMPT => {
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("sessionId is required"))?;
                let prompt = params
                    .get("prompt")
                    .and_then(Value::as_array)
                    .cloned()
                    .ok_or_else(|| {
                        RpcError::invalid_params("prompt must be an array of content blocks")
                    })?;
                let session = self
                    .owned_session(sid, ctx)
                    .ok_or_else(|| AcpError::SessionNotFound(sid.to_string()).to_rpc())?;
                self.admit(&ctx.caller, &session.requested_model)?;
                if let Some(s) = sink
                    && !session.is_attached()
                    && !session.reattach(&self.agent_requests, s.clone(), ctx)
                    // An in-process client that reads nothing anymore may
                    // still prompt: the turn runs detached.
                    && (s.is_ended() || !s.is_closed() || session.is_closing())
                {
                    return Err(AcpError::SessionNotFound(sid.to_string()).to_rpc());
                }
                self.prompt_session(&session, prompt).await
            }
            methods::SESSION_CLOSE => {
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("sessionId is required"))?;
                if self.owned_session(sid, ctx).is_none() {
                    return Err(AcpError::SessionNotFound(sid.to_string()).to_rpc());
                }
                self.close_session(sid);
                Ok(json!({}))
            }
            "session/load" => Err(RpcError::new(
                codes::METHOD_NOT_FOUND,
                "session/load is not supported",
            )),
            other => Err(RpcError::method_not_found(other)),
        }
    }

    fn initialize(&self, params: &Value) -> Value {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .unwrap_or(PROTOCOL_VERSION);
        json!({
            "protocolVersion": requested.min(PROTOCOL_VERSION),
            "agentCapabilities": {
                "loadSession": false,
                "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
                "sessionCapabilities": {"close": {}}
            },
            "authMethods": [],
            "agentInfo": {"name": "pill-router", "version": env!("CARGO_PKG_VERSION")}
        })
    }

    /// Route an agent->client response from the local connection.
    pub fn handle_client_response(&self, id: &RequestId, result: Result<Value, RpcError>) {
        self.handle_client_response_from(&ConnCtx::local(), id, result);
    }

    /// Route an agent->client response back to the harness that asked, but only
    /// when it comes from the connection that owns the session now.
    pub fn handle_client_response_from(
        &self,
        ctx: &ConnCtx,
        id: &RequestId,
        result: Result<Value, RpcError>,
    ) {
        let pending = self
            .agent_requests
            .answered_by(&ctx.conn_id, &id.to_string());
        if let Some(p) = pending
            && let Some(child) = p.child.upgrade()
        {
            child.respond(p.child_id, result);
        }
    }

    /// Number of agent->client requests awaiting a client answer.
    pub fn pending_agent_requests(&self) -> usize {
        self.agent_requests.0.lock().len()
    }

    /// Attach a client sink for a session owned by `ctx`'s caller; the session's
    /// agent->client requests then go to `ctx`'s connection.
    pub fn attach_owned(&self, session_id: &str, sink: ClientSink, ctx: &ConnCtx) -> bool {
        match self.owned_session(session_id, ctx) {
            Some(s) => s.reattach(&self.agent_requests, sink, ctx),
            None => false,
        }
    }

    pub fn has_session(&self, session_id: &str) -> bool {
        self.sessions.lock().contains_key(session_id)
    }

    /// Forward `session/cancel` to the session's current harness.
    pub fn cancel(&self, session_id: &str) {
        let cur = self
            .sessions
            .lock()
            .get(session_id)
            .and_then(|s| s.current.lock().clone());
        if let Some((child, child_sid, _)) = cur {
            child.notify(methods::SESSION_CANCEL, json!({"sessionId": child_sid}));
        }
    }

    /// Drop a session (and its harness subscription, scratch dir and pending
    /// requests). A turn still running on it is cancelled; the harness
    /// session is closed once the session is released.
    pub fn close_session(&self, session_id: &str) -> bool {
        let removed = self.sessions.lock().remove(session_id);
        if let Some(s) = &removed {
            // Before the purge: a request registered after it sees this. And
            // under the outbox lock: no client re-attaches to it from now on.
            let _ob = s.outbox.lock();
            s.closed.store(true, Ordering::SeqCst);
        }
        self.agent_requests.purge(session_id);
        if let Some(s) = &removed
            && s.binding.try_lock().is_err()
        {
            let cur = s.current.lock().clone();
            if let Some((child, child_sid, _)) = cur {
                child.notify(methods::SESSION_CANCEL, json!({"sessionId": child_sid}));
            }
        }
        removed.is_some()
    }

    /// Drop every session whose notifications go to `sink` (its connection closed).
    pub fn close_sessions_for(&self, sink: &ClientSink) -> usize {
        let ids: Vec<String> = self
            .sessions
            .lock()
            .values()
            .filter(|s| {
                s.outbox
                    .lock()
                    .sink
                    .as_ref()
                    .is_some_and(|x| x.same_channel(sink))
            })
            .map(|s| s.id.clone())
            .collect();
        ids.iter().filter(|id| self.close_session(id)).count()
    }

    /// Drop sessions with no connected client and no prompt running, once both
    /// the last client's leaving and the last prompt's end (however it ended)
    /// are longer than `max_idle` ago. A running prompt that asked the client
    /// something may never get its answer, so it holds its session for
    /// [`ANSWER_WAIT`] (or `max_idle`, if longer) and no more. Returns how
    /// many were removed.
    pub fn prune_idle(&self, max_idle: Duration) -> usize {
        self.prune_idle_at(Instant::now(), max_idle)
    }

    /// Test hook: [`AcpRouter::prune_idle`] as of `now`.
    #[doc(hidden)]
    pub fn prune_idle_at(&self, now: Instant, max_idle: Duration) -> usize {
        let cfg = self.config.current();
        self.model_captures
            .lock()
            .retain(|id, _| cfg.account(id).is_some());
        let answer_wait = max_idle.max(*self.answer_wait.lock());
        let sessions: Vec<_> = self.sessions.lock().values().cloned().collect();
        sessions
            .iter()
            .filter(|s| s.abandon(&self.agent_requests, now, max_idle, answer_wait))
            .filter(|s| self.close_session(&s.id))
            .count()
    }

    /// Model for a `session/new` that names none: the first subscription-backed
    /// route `caller` may use (explicit routes in config order, then
    /// discovered ones; never a wildcard), by its canonical name or else by
    /// one of its aliases. A name that resolves to another route (an alias
    /// shadowed by a canonical name or an earlier alias) is skipped, as in
    /// `/v1/models`. A restricted key that may use none of them is refused
    /// without naming any route it cannot see.
    fn default_model(&self, caller: &CallerIdentity) -> Result<String, RpcError> {
        let cfg = self.config.current();
        let routes: Vec<_> = self
            .pool
            .effective_models(&cfg)
            .into_iter()
            .map(|r| r.route)
            .filter(|m| m.has_subscription_tier())
            .collect();
        if routes.is_empty() {
            return Err(
                AcpError::Config("no model route with a subscription tier".into()).to_rpc(),
            );
        }
        routes
            .iter()
            .find_map(|m| {
                std::iter::once(&m.model)
                    .chain(&m.aliases)
                    .find(|name| {
                        caller.allows(name)
                            && self
                                .pool
                                .resolve_listed_route(&cfg, name)
                                .is_some_and(|r| r.route.model == m.model)
                    })
                    .cloned()
            })
            .ok_or_else(|| {
                RpcError::new(
                    codes::FORBIDDEN,
                    "this API key may not use any available subscription model",
                )
            })
    }

    async fn create_session(
        self: &Arc<Self>,
        model: String,
        opts: SessionOpts,
    ) -> AcpResult<Arc<RoutedSession>> {
        let cfg = self.config.current();
        let plan = self
            .pool
            .plan(&cfg, &model, opts.session_key.as_ref())
            .map_err(|e| match e {
                RouteError::UnknownModel(m) => AcpError::UnknownModel(m),
                // Every target's harness already refused the model (or is
                // disabled): the same client error as the refusal itself,
                // never a retryable "no capacity" that lasts as long as an
                // exclusion.
                RouteError::NoCapacity { skipped, .. } => {
                    match HarnessRejection::of_skips(&skipped) {
                        Some(rejection) => AcpError::ModelUnsupported(
                            format!("harness rejected model `{model}`"),
                            rejection,
                        ),
                        None => AcpError::NoCapacity(model.clone()),
                    }
                }
            })?;
        let mut candidates = VecDeque::new();
        for tier in &plan.tiers {
            // ACP sessions run on subscription harnesses only; API tiers are skipped.
            if let PlannedTierKind::Subscription { candidates: c, .. } = &tier.kind {
                for cand in c {
                    if !candidates
                        .iter()
                        .any(|x: &Candidate| x.account_id == cand.account_id)
                    {
                        candidates.push_back(cand.clone());
                    }
                }
            }
        }
        if candidates.is_empty() {
            return Err(AcpError::NoCapacity(model));
        }
        // A wildcard name may be negative-cached only when nothing left out
        // of this session could serve it: no API provider (served over HTTP,
        // not here), and every target the plan skipped was disabled or had
        // its harness reject the name already (as the proxy requires).
        let negative_cache = (plan.source.is_wildcard()
            && plan.tiers.iter().all(|t| match &t.kind {
                PlannedTierKind::Subscription { .. } => true,
                PlannedTierKind::Api { providers } => providers.is_empty(),
            })
            && plan
                .tiers
                .iter()
                .flat_map(|t| &t.skipped)
                .all(|(_, why)| skip_is_harness_rejection(why)))
        .then_some(cfg.catalog.negative_cache_ttl_secs);
        self.open_session(
            plan.model.clone(),
            model,
            opts,
            candidates,
            false,
            negative_cache,
        )
        .await
    }

    /// `model` is the canonical route name; `requested_model` is what the
    /// client asked for and the only one shown back to it.
    async fn open_session(
        self: &Arc<Self>,
        model: String,
        requested_model: String,
        opts: SessionOpts,
        candidates: VecDeque<Candidate>,
        pinned: bool,
        negative_cache: Option<u64>,
    ) -> AcpResult<Arc<RoutedSession>> {
        // Anything but a `[[models]]` route is dynamic, including a name
        // whose discovered or wildcard route already stopped resolving (a
        // concurrent request negative-cached it): such a session never
        // binds without selecting its model.
        let dynamic_route = self.config.current().route(&model).is_none();
        let planned = candidates.len();
        let session = Arc::new(RoutedSession {
            id: format!("pr-{}", uuid::Uuid::new_v4().simple()),
            model,
            requested_model,
            cwd: opts.cwd,
            mcp_servers: opts.mcp_servers,
            session_key: opts.session_key,
            pinned,
            dynamic_route,
            harness_rejections: AtomicUsize::new(0),
            candidates: Mutex::new(candidates),
            binding: tokio::sync::Mutex::new(None),
            current: Mutex::new(None),
            served_by: Mutex::new(None),
            outbox: Mutex::new(Outbox::new(opts.sink, self.limits.lock().backlog)),
            last_used: Mutex::new(Instant::now()),
            last_error: Mutex::new(None),
            owner_conn: Mutex::new(opts.owner_conn),
            owner_notices: Mutex::new(opts.owner_notices),
            owner_key: opts.owner_key,
            headless: opts.headless,
            speed: opts.speed,
            effort: opts.effort,
            rules: opts.rules,
            speed_used: Mutex::new(None),
            history: Mutex::new(Vec::new()),
            turn_text: Mutex::new(String::new()),
            turn: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            scratch: opts.scratch,
        });
        {
            let mut slot = session.binding.lock().await;
            match self.bind_next(&session).await {
                Ok(b) => *slot = Some(b),
                Err(e) => {
                    // Every candidate's harness rejected the name (none was
                    // skipped or failed otherwise): nobody here serves it,
                    // so repeats fail fast without a harness.
                    if let Some(ttl) = negative_cache.filter(|_| {
                        matches!(e, AcpError::ModelUnsupported(..))
                            && session.harness_rejections.load(Ordering::SeqCst) >= planned
                    }) {
                        self.pool
                            .catalog()
                            .record_negative(&session.model, self.pool.now(), ttl);
                        tracing::info!(
                            model = %session.model,
                            "every harness rejected this wildcard-routed model; refusing it for a while"
                        );
                    }
                    return Err(e);
                }
            }
        }
        session.opened();
        self.sessions
            .lock()
            .insert(session.id.clone(), session.clone());
        Ok(session)
    }

    /// Harness-layer failures carry no client: an HTTP request's own row
    /// (written by the proxy for the same failure) names it.
    fn record_error(
        &self,
        model: &str,
        target: &str,
        kind: &str,
        provenance: ErrorProvenance,
        message: &str,
    ) {
        let _ = self.db.record_error(&ErrorEvent {
            ts: Utc::now(),
            provenance,
            model: Some(model.to_string()),
            target: Some(target.to_string()),
            status: None,
            kind: kind.to_string(),
            message: message.to_string(),
            client: Some(ClientFamily::Unknown),
            session_source: None,
        });
    }

    /// Usage study: a data-plane turn hit a quota limit (`QUOTA_EXHAUSTED`
    /// or Antigravity's "Usage Limit Reached" banner). Written once per
    /// limit and model: not again while that limit is still open
    /// ([`Database::limit_open`]) and still held: the account is hard-locked,
    /// or (a Claude Code model-group limit) the scoped weekly bucket this
    /// model draws on is still spent. Called under `lock_notes`, before the
    /// lock is installed.
    fn record_limit_event(
        &self,
        model: &str,
        account_id: &str,
        reason: &str,
        resets_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) {
        // One row per limit and model: none while this account and model's
        // last limit is still open (as grant feedback dedupes). A model-group
        // limit installs no lock (see [`Self::pause_scoped_weekly`]): its
        // spent scoped weekly bucket is what holds it.
        let held = self
            .pool
            .locks()
            .get(&account_key(account_id), now)
            .is_some_and(|l| l.kind == LockKind::Hard)
            || self
                .scoped_weekly_scope(model, account_id, now)
                .and_then(|scope| self.scoped_weekly_state(account_id, &scope, now))
                .is_some_and(|(spent, _)| spent);
        if held
            && self
                .db
                .limit_open(account_id, Some(model), now)
                .unwrap_or(false)
        {
            return;
        }
        let mut e = NewLedgerEntry::new(now, LedgerKind::Limit, SOURCE_DATA_PLANE, account_id);
        e.model = Some(model.to_string());
        e.reason = Some(
            if is_harness_quota_banner(reason) {
                "usage_limit_reached"
            } else {
                "quota_exhausted"
            }
            .to_string(),
        );
        e.quota_reset_delay = quoted_error_field(reason, "quotaResetDelay");
        e.quota_reset_timestamp = quoted_error_field(reason, "quotaResetTimeStamp")
            .or_else(|| resets_at.map(|r| r.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)));
        e.message = Some(reason.to_string());
        e.lock_kind = Some("hard".into());
        e.lock_until = resets_at;
        if let Err(err) = self.db.insert_ledger_entry(&e) {
            tracing::debug!(account = %account_id, error = %err, "usage study: limit row not written");
        }
    }

    fn lock_account(
        &self,
        model: &str,
        account_id: &str,
        reason: &str,
        resets_at: Option<DateTime<Utc>>,
        kind: LockKind,
    ) {
        let key = account_key(account_id);
        let now = self.pool.now();
        // A reset already in the past falls back to the default lock length.
        let resets_at = resets_at.filter(|r| *r > now);
        // Each pause is logged once: not again for every session that runs
        // into the same limit while the account is already paused for it.
        let notes = self.lock_notes.lock();
        if kind == LockKind::Hard {
            self.record_limit_event(model, account_id, reason, resets_at, now);
        }
        if kind == LockKind::Hard
            && let Some(news) = self.pause_scoped_weekly(model, account_id, now, resets_at)
        {
            drop(notes);
            self.record_error(
                model,
                &key,
                "quota_exhausted",
                ErrorProvenance::Upstream,
                reason,
            );
            if news {
                self.note_quota_lock(model, account_id, resets_at, "model_group");
            }
            return;
        }
        // A transient lock never inherits a far-future provider reset time.
        let until = match kind {
            LockKind::Hard => resets_at,
            LockKind::Transient => None,
        };
        let prior = self.pool.locks().get(&key, now);
        let streak_before = self.pool.locks().transient_streak(&key);
        self.pool.observe_rejection(&key, kind, None, until, reason);
        match kind {
            LockKind::Hard => {
                let until = self.pool.locks().get(&key, now).map(|l| l.until);
                let already = prior.is_some_and(|p| {
                    p.kind == LockKind::Hard
                        && until.is_some_and(|u| is_duplicate_hard_lock(p.until, u))
                });
                if !already {
                    self.note_quota_lock(model, account_id, until, "limit");
                }
            }
            // Reported once, when repeated failures first stretch the lock.
            LockKind::Transient
                if streak_before < TRANSIENT_ESCALATION_THRESHOLD
                    && self.pool.locks().transient_streak(&key)
                        >= TRANSIENT_ESCALATION_THRESHOLD =>
            {
                self.note_quota_lock(model, account_id, None, "repeated_failures");
            }
            LockKind::Transient => {}
        }
        drop(notes);
        let antigravity = self
            .pool
            .quotas()
            .get(account_id)
            .is_some_and(|q| q.provider == SubscriptionProvider::Antigravity);
        if kind == LockKind::Hard && antigravity {
            // Show the spent window right away instead of after the next poll.
            // Only Antigravity's exact quota banner reaches here as a hard
            // limit; other harnesses' limit text is a looser heuristic.
            let fallback_until = resets_at.unwrap_or_else(|| now + chrono::Duration::hours(1));
            self.pool.quotas().mark_model_exhausted(
                account_id,
                model,
                now,
                resets_at,
                Some(fallback_until),
            );
        }
        self.record_error(
            model,
            &key,
            "quota_exhausted",
            ErrorProvenance::Upstream,
            reason,
        );
        tracing::info!(
            account = account_id,
            model,
            ?kind,
            "account limited; failing over"
        );
    }

    /// Antigravity asked for the account to be verified before it serves:
    /// flag it `validation_required` (routing and grants skip it, as when a
    /// quota poll flags it), store that status with a fixed reason (never
    /// the banner's sign-in link), and drop the session's affinity to it.
    fn flag_validation_required(&self, session: &RoutedSession, account_id: &str, key: &str) {
        let now = self.pool.now();
        let provider = self
            .config
            .current()
            .account(account_id)
            .map_or(SubscriptionProvider::Antigravity, |a| a.provider);
        // Latched: a poll (which cannot see this challenge) never lifts it.
        if let Err(e) = crate::validation::latch_validation_required(
            &self.pool,
            &self.db,
            account_id,
            provider,
            HARNESS_VALIDATION_SUMMARY,
            now,
        ) {
            tracing::warn!(account = account_id, error = %e, "could not store validation_required status");
        }
        if let Some(sk) = &session.session_key {
            self.pool.unbind_if_target(&session.model, sk, key);
        }
        self.record_error(
            &session.model,
            key,
            "validation_required",
            ErrorProvenance::Upstream,
            HARNESS_VALIDATION_SUMMARY,
        );
        tracing::warn!(
            account = account_id,
            model = %session.model,
            "account needs Google account verification; failing over"
        );
    }

    /// Lift a live verification latch on `account_id` set at or before
    /// `sent_at` (see [`crate::validation`]).
    fn lift_validation_latch(&self, account_id: &str, sent_at: DateTime<Utc>) {
        if !self
            .pool
            .quotas()
            .get(account_id)
            .is_some_and(|q| q.validation_required)
        {
            return;
        }
        if let Err(e) = crate::validation::clear_validation_latch_set_by(
            Some(&self.pool),
            &self.db,
            account_id,
            sent_at,
        ) {
            tracing::warn!(account = account_id, error = %e, "could not lift the verification latch");
        }
    }

    /// The account's display label (its id when blank or unknown).
    fn account_label(&self, account_id: &str) -> String {
        self.config
            .current()
            .account(account_id)
            .map(|a| a.label.trim().to_string())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| account_id.to_string())
    }

    /// A `quota_lock` activity event: `why` is `limit` (a hard quota limit),
    /// `model_group` (only the model's scoped weekly allowance is paused) or
    /// `repeated_failures` (an escalated transient lock). The harness's own
    /// wording is never copied into it.
    fn note_quota_lock(
        &self,
        model: &str,
        account_id: &str,
        until: Option<DateTime<Utc>>,
        why: &str,
    ) {
        let label = self.account_label(account_id);
        let summary = if why == "repeated_failures" {
            summary_repeated_failures(&label, model)
        } else {
            summary_quota_lock(&label, model, until, self.pool.now())
        };
        let mut ev = NewActivityEvent::new(
            ActivityEventKind::QuotaLock,
            ActivitySeverity::Warn,
            summary,
        )
        .at(self.pool.now())
        .account(account_id)
        .model(model)
        .detail(json!({ "why": why, "until": until }));
        if let Some(a) = self.config.current().account(account_id) {
            ev = ev.provider(a.provider.as_str());
        }
        pill_router_core::events::record(&self.db, ev);
    }

    /// An `account_switch` activity event: a session moved from `from` to
    /// `to` after `from` failed or could not serve.
    fn note_account_switch(&self, session: &RoutedSession, from: &str, to: &AccountConfig) {
        let summary = summary_account_switch(
            &session.model,
            &self.account_label(from),
            &self.account_label(&to.id),
        );
        pill_router_core::events::record(
            &self.db,
            NewActivityEvent::new(
                ActivityEventKind::AccountSwitch,
                ActivitySeverity::Info,
                summary,
            )
            .at(self.pool.now())
            .provider(to.provider.as_str())
            .account(&to.id)
            .model(&session.model)
            .detail(json!({ "from_account_id": from, "to_account_id": to.id })),
        );
    }

    /// The scope of the scoped weekly bucket `model` draws on at a Claude
    /// Code account whose general windows have room; `None` otherwise (a
    /// quota limit then may be account-wide).
    fn scoped_weekly_scope(
        &self,
        model: &str,
        account_id: &str,
        now: DateTime<Utc>,
    ) -> Option<String> {
        let quotas = self.pool.quotas();
        if !quotas
            .get(account_id)
            .is_some_and(|q| q.provider == SubscriptionProvider::ClaudeCode)
        {
            return None;
        }
        quotas.scoped_weekly_for_model(account_id, model, now, SCOPED_FALLBACK_GENERAL_FULL_PCT)
    }

    /// The account's `scope` scoped weekly bucket as `(spent, reset)`:
    /// whether it is still spent at `now`, and when it resets.
    fn scoped_weekly_state(
        &self,
        account_id: &str,
        scope: &str,
        now: DateTime<Utc>,
    ) -> Option<(bool, Option<DateTime<Utc>>)> {
        self.pool.quotas().get(account_id).and_then(|q| {
            q.buckets
                .iter()
                .find(|b| {
                    b.key.kind == BucketKind::ScopedWeekly
                        && b.key
                            .scope
                            .as_deref()
                            .is_some_and(|s| s.eq_ignore_ascii_case(scope))
                })
                .map(|b| (b.used_at(now) >= 100.0, b.resets_at))
        })
    }

    /// A Claude Code quota limit for `model`, when `model` draws on one of the
    /// account's scoped weekly buckets and the account's general windows have
    /// room: mark only that bucket exhausted (no account lock), so the
    /// account keeps serving its other models. Returns `None` when it did
    /// not, else whether this was news: the bucket was not spent before, or
    /// its reset moved later.
    fn pause_scoped_weekly(
        &self,
        model: &str,
        account_id: &str,
        now: DateTime<Utc>,
        resets_at: Option<DateTime<Utc>>,
    ) -> Option<bool> {
        let scope = self.scoped_weekly_scope(model, account_id, now)?;
        let bucket = || self.scoped_weekly_state(account_id, &scope, now);
        let before = bucket();
        self.pool.quotas().mark_scoped_weekly_exhausted(
            account_id,
            SubscriptionProvider::ClaudeCode,
            &scope,
            now,
            resets_at,
        );
        tracing::info!(
            account = account_id,
            model,
            scope = %scope,
            "quota limit matches this model's scoped weekly limit; only that model family is paused on this account"
        );
        // News when the bucket was not spent yet, or its reset moved later.
        let news = match (before, bucket()) {
            (Some((true, prior_reset)), Some((_, reset))) => reset > prior_reset,
            _ => true,
        };
        Some(news)
    }

    /// Record why `account_id` could not open a harness session; a limit
    /// error locks the account (unless the caller pinned it).
    ///
    /// `kind` is the limit `e` reports, classified by the caller with the
    /// client's model names masked (see [`RoutedSession::limit_kind`]) and
    /// before any model name was spliced into `e.message`: it is never read
    /// again from that text here.
    ///
    /// `client_message` replaces the harness text in what the client may later
    /// see; the operator record always keeps the full message.
    ///
    /// `Ok`: the next candidate may be tried. `Err`: the bind ends here, as
    /// the router is shutting down, or as [`AcpRouter::skip_removed`] says.
    fn note_failure(
        &self,
        session: &RoutedSession,
        account_id: &str,
        what: &str,
        e: &RpcError,
        kind: Option<LockKind>,
        client_message: Option<String>,
    ) -> AcpResult<()> {
        // The router's own shutdown cut the call: no lock, no upstream row,
        // and (for the caller) no other account in the exiting process.
        if self.harness.shutdown_flag().cuts_harness(&e.message) {
            self.note_shutdown_cut(session, &e.message);
            *session.last_error.lock() = Some(Failure::Other(HARNESS_SHUTDOWN_MSG.into()));
            return Err(AcpError::Harness(HARNESS_SHUTDOWN_MSG.into()));
        }
        self.unless_account_removed(session, account_id, || {
            self.record_failure(session, account_id, what, e, kind, client_message);
        })
    }

    /// `account`'s credential was rejected: keep every later session off it
    /// until it is signed in again (the planner skips accounts flagged
    /// `needs_signin`).
    fn note_needs_signin(
        &self,
        session: &RoutedSession,
        account: &AccountConfig,
        reason: String,
    ) -> AcpResult<()> {
        let full = AcpError::NeedsSignin {
            account_id: account.id.clone(),
            reason: reason.clone(),
        }
        .to_string();
        let now = self.pool.now();
        self.unless_account_removed(session, &account.id, || {
            self.pool
                .quotas()
                .update(&account.id, account.provider, now, |q| {
                    q.needs_signin = true;
                    q.updated_at = now;
                });
            self.record_error(
                &session.model,
                &account_key(&account.id),
                "needs_signin",
                ErrorProvenance::Local,
                &full,
            );
            // The client sees the reason, never the internal account id.
            *session.last_error.lock() = Some(if account.provider == SubscriptionProvider::Grok {
                Failure::SignedOut {
                    account_id: account.id.clone(),
                    reason,
                }
            } else {
                Failure::Other(format!("account needs sign-in: {reason}"))
            });
        })
    }

    /// The Grok CLI said during a turn that `account`'s sign-in is refused:
    /// flag it, and let go of `slot`'s binding and the session's affinity.
    fn leave_signed_out(
        &self,
        session: &RoutedSession,
        account: &AccountConfig,
        slot: &mut Option<Binding>,
    ) {
        // An account removed meanwhile has nothing to flag.
        let _ = self.note_needs_signin(session, account, GROK_SIGNED_OUT.to_string());
        if let Some(sk) = &session.session_key {
            let key = account_key(&account.id);
            self.pool.unbind_if_target(&session.model, sk, &key);
        }
        *slot = None;
        *session.current.lock() = None;
    }

    /// Record a failure of `account_id` with `note`, in the account's turn,
    /// unless it has left the config: then it is nobody's failure, see
    /// [`AcpRouter::skip_removed`].
    fn unless_account_removed(
        &self,
        session: &RoutedSession,
        account_id: &str,
        note: impl FnOnce(),
    ) -> AcpResult<()> {
        match unless_removed(&self.config, account_id, |_| note()) {
            Some(()) => Ok(()),
            None => Self::skip_removed(session, account_id),
        }
    }

    /// `account_id` left the config while `session` was being bound to it: no
    /// error row, no lock and no `last_error`. `Ok`: a native session goes on
    /// to its next candidate. A pinned one has none:
    /// [`AcpError::AccountRemoved`], for its caller to move on.
    fn skip_removed(session: &RoutedSession, account_id: &str) -> AcpResult<()> {
        tracing::debug!(account = %account_id, "account removed while a session was bound to it");
        if session.pinned {
            return Err(AcpError::removed(account_id, AccountWork::HarnessStart));
        }
        Ok(())
    }

    /// [`AcpRouter::note_failure`] for an account that is still there.
    fn record_failure(
        &self,
        session: &RoutedSession,
        account_id: &str,
        what: &str,
        e: &RpcError,
        kind: Option<LockKind>,
        client_message: Option<String>,
    ) {
        let failure = match kind {
            Some(kind) => {
                if !session.pinned {
                    self.lock_account(&session.model, account_id, &e.message, e.resets_at(), kind);
                }
                Failure::Quota {
                    message: e.message.clone(),
                    kind,
                    resets_at: e.resets_at(),
                }
            }
            None => {
                self.record_error(
                    &session.model,
                    &account_key(account_id),
                    what,
                    ErrorProvenance::Upstream,
                    &e.message,
                );
                Failure::Other(client_message.unwrap_or_else(|| e.message.clone()))
            }
        };
        *session.last_error.lock() = Some(failure);
    }

    /// The router's shutdown cut a call of `session` (see
    /// [`pill_router_core::shutdown::ShutdownFlag::cuts_harness`]): one local row
    /// naming no account for a native session. A pinned session's caller (the
    /// proxy) records its own.
    fn note_shutdown_cut(&self, session: &RoutedSession, message: &str) {
        if session.pinned {
            return;
        }
        let _ = self.db.record_error(&ErrorEvent {
            ts: Utc::now(),
            provenance: ErrorProvenance::Local,
            model: Some(session.model.clone()),
            target: None,
            status: None,
            kind: SHUTDOWN_CUT_KIND.to_string(),
            message: message.to_string(),
            client: Some(ClientFamily::Unknown),
            session_source: None,
        });
    }

    /// The error for a session whose candidates are all used up.
    fn bind_error(session: &RoutedSession) -> AcpError {
        let last = session.last_error.lock().clone();
        // Only a real limit is reported as a quota error: a missing
        // binary or a crash must not lock accounts for hours.
        match last {
            Some(Failure::Quota {
                message,
                kind,
                resets_at,
            }) => AcpError::Quota {
                message: format!(
                    "every account for `{}` is exhausted ({message})",
                    session.requested_model
                ),
                kind,
                resets_at,
            },
            Some(Failure::AtCapacity) => AcpError::AtCapacity(session.requested_model.clone()),
            Some(Failure::ModelUnsupported(e, rejection)) => AcpError::ModelUnsupported(
                format!("no harness could serve `{}` ({e})", session.requested_model),
                rejection,
            ),
            // The caller of a pinned session decides about the account.
            Some(Failure::SignedOut { account_id, reason }) if session.pinned => {
                AcpError::NeedsSignin { account_id, reason }
            }
            Some(Failure::SignedOut { reason, .. }) => AcpError::Unavailable(format!(
                "no harness could serve `{}` (account needs sign-in: {reason})",
                session.requested_model
            )),
            Some(Failure::Other(e)) => AcpError::Unavailable(format!(
                "no harness could serve `{}` ({e})",
                session.requested_model
            )),
            None => AcpError::NoCapacity(session.requested_model.clone()),
        }
    }

    /// Wait (at most [`PERMIT_WAIT`]) for a slot on one of the candidates
    /// that were full, once no other candidate is left. Candidates that
    /// became disabled, flagged or locked meanwhile are dropped (checked at
    /// least every [`PERMIT_RECHECK`]). `None` when no slot freed up in time
    /// (with a `session_limit` record), or when every candidate was dropped
    /// or the session was closed (not a capacity problem: nothing is recorded).
    async fn wait_for_full(
        &self,
        session: &RoutedSession,
        deferred: &mut Vec<Candidate>,
    ) -> Option<(Candidate, AccountConfig, SessionPermit)> {
        if deferred.is_empty() {
            return None;
        }
        let deadline = tokio::time::Instant::now() + PERMIT_WAIT;
        loop {
            if session.closed.load(Ordering::SeqCst) {
                return None;
            }
            let cfg = self.config.current();
            let now = self.pool.now();
            deferred.retain(|c| {
                cfg.account(&c.account_id).is_some_and(|a| self.routable(a))
                    && !self.needs_signin(&c.account_id)
                    && !self.awaits_verification(session, &c.account_id)
                    && self
                        .pool
                        .locks()
                        .get(&account_key(&c.account_id), now)
                        .is_none()
            });
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if deferred.is_empty() || left.is_zero() {
                break;
            }
            // One candidate: wait for it. Several: try each, then wait
            // briefly on the preferred one before trying them all again.
            let mut found = None;
            for (i, c) in deferred.iter().enumerate() {
                if let Some(p) = self.acquire_permit(&c.account_id, Duration::ZERO).await {
                    found = Some((i, p));
                    break;
                }
            }
            if found.is_none() {
                let wait = if deferred.len() == 1 {
                    left.min(PERMIT_RECHECK)
                } else {
                    left.min(FULL_POLL)
                };
                if let Some(p) = self.acquire_permit(&deferred[0].account_id, wait).await {
                    found = Some((0, p));
                }
            }
            if let Some((i, permit)) = found {
                let cand = deferred.remove(i);
                // Checked again after the wait: an account disabled, rested,
                // removed, flagged or locked while its slot freed up is not
                // bound.
                let cfg = self.config.current();
                let now = self.pool.now();
                let usable = cfg
                    .account(&cand.account_id)
                    .filter(|a| self.routable(a))
                    .filter(|a| !self.needs_signin(&a.id))
                    .filter(|a| !self.awaits_verification(session, &a.id))
                    .filter(|_| {
                        self.pool
                            .locks()
                            .get(&account_key(&cand.account_id), now)
                            .is_none()
                    })
                    .cloned();
                match usable {
                    Some(account) => return Some((cand, account, permit)),
                    None => drop(permit),
                }
            }
        }
        // No candidate left: every one became disabled or rested, was removed
        // from the config, got flagged (`needs_signin` or account
        // verification) or got locked while waiting. Whatever happened to
        // them is already recorded; it is not a full account, so `None`
        // without a `session_limit` record. Otherwise the wait timed out on
        // accounts still full: a genuine capacity limit, recorded below.
        let first_key = account_key(&deferred.first()?.account_id);
        deferred.clear();
        let msg = "account is at its concurrent session limit";
        self.record_error(
            &session.model,
            &first_key,
            "session_limit",
            ErrorProvenance::Local,
            msg,
        );
        note_at_capacity(session);
        None
    }

    /// Whether `account_id` is flagged for account verification and
    /// `session` may move off it (it is not pinned): such an account is never
    /// bound, and a binding to it is dropped before the next turn.
    fn awaits_verification(&self, session: &RoutedSession, account_id: &str) -> bool {
        !session.pinned
            && self
                .pool
                .quotas()
                .get(account_id)
                .is_some_and(|q| q.validation_required)
    }

    /// Whether new work may go to `account`: enabled and not resting.
    fn routable(&self, account: &AccountConfig) -> bool {
        account.enabled && !self.pool.priorities().get(&account.id).is_rest()
    }

    /// Whether `account_id` is flagged `needs_signin` (its credential was
    /// rejected): no session binds it until a sign-in clears the flag.
    fn needs_signin(&self, account_id: &str) -> bool {
        self.pool
            .quotas()
            .get(account_id)
            .is_some_and(|q| q.needs_signin)
    }

    /// Whether the harness's own choice of model must not stand in for the
    /// session's once nothing routes it: its route was never explicit, or
    /// the name has since been removed from the shared list, its explicit
    /// route with it.
    /// `cfg` is the config the route was looked up in.
    fn never_default(cfg: &RouterConfig, session: &RoutedSession) -> bool {
        session.dynamic_route || cfg.catalog.is_removed(&session.model)
    }

    /// Bind the session to the next usable candidate account. A session that
    /// was closed meanwhile starts nothing: [`AcpError::SessionNotFound`].
    async fn bind_next(self: &Arc<Self>, session: &Arc<RoutedSession>) -> AcpResult<Binding> {
        self.bind_next_with_permit(session, None).await
    }

    /// [`AcpRouter::bind_next`] with the concurrency slot of a binding just
    /// torn down for a rebind on the same account (see
    /// `Binding::teardown_keeping_permit`): the next candidate uses it when
    /// it is that account; otherwise the slot is freed.
    async fn bind_next_with_permit(
        self: &Arc<Self>,
        session: &Arc<RoutedSession>,
        mut reused: Option<(String, SessionPermit)>,
    ) -> AcpResult<Binding> {
        // A discovered or wildcard route that no longer resolves, or a
        // removed name: never bind (and so never run the harness's default
        // model) under it.
        let cfg = self.config.current();
        if Self::never_default(&cfg, session)
            && self.pool.resolve_route(&cfg, &session.model).is_none()
        {
            drop(reused);
            return Err(AcpError::UnknownModel(session.requested_model.clone()));
        }
        drop(cfg);
        // Candidates that were at their concurrent session limit: skipped
        // for the others, and waited on only once those are used up.
        let mut deferred_full: Vec<Candidate> = Vec::new();
        // The first account this bind tried, to report a failover away from it.
        let mut first_tried: Option<String> = None;
        loop {
            let popped = session.candidates.lock().pop_front();
            // Offered to the first candidate only: skipping it frees the slot.
            // Reusing it keeps the session's slot across a same-account rebind,
            // like any open session: a cap lowered by a reload is not re-applied.
            let reuse = reused.take();
            let (cand, account, permit) = match popped {
                Some(cand) => {
                    let key = account_key(&cand.account_id);
                    let now = self.pool.now();
                    if !session.pinned
                        && cand.wait_ms.is_none()
                        && self.pool.locks().get(&key, now).is_some()
                    {
                        continue;
                    }
                    // This account's harness (or plan) refused the model
                    // since the session was planned: skip it for this model.
                    let pair_lock = if session.pinned {
                        None
                    } else {
                        let pair = account_model_key(&cand.account_id, &session.model);
                        self.pool.locks().get(&pair, now)
                    };
                    if let Some(l) = pair_lock.filter(|l| l.kind == LockKind::Hard) {
                        if let Some(rejection) = HarnessRejection::of_reason(&l.reason) {
                            note_model_rejected(
                                session,
                                format!("harness rejected model `{}`", session.requested_model),
                                rejection,
                            );
                        }
                        continue;
                    }
                    if let Some(ms) = cand.wait_ms {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                    }
                    let cfg = self.config.current();
                    let Some(account) = cfg.account(&cand.account_id).cloned() else {
                        Self::skip_removed(session, &cand.account_id)?;
                        continue;
                    };
                    // Disabled or rested since the session was planned.
                    if !self.routable(&account) {
                        continue;
                    }
                    // Its credential was rejected since then (e.g. a rejected
                    // renewal on another session's respawn): binding it would
                    // only send the rejected refresh token again. The planner
                    // skips such accounts; a rebind of the binding's own
                    // account (`rebind_same_account`) is not planned, so it
                    // is checked here. A pinned session skips it too, like a
                    // disabled or rested account: no turn clears the flag
                    // (unlike account verification, which a pinned caller's
                    // turn lifts), so its caller has nothing to try on it.
                    // Its caller still learns why, as from a rejected
                    // renewal; other sessions get the planner's no-capacity.
                    if self.needs_signin(&account.id) {
                        if session.pinned {
                            let grok = account.provider == SubscriptionProvider::Grok;
                            *session.last_error.lock() = Some(if grok {
                                Failure::SignedOut {
                                    account_id: account.id.clone(),
                                    reason: GROK_SIGNED_OUT.into(),
                                }
                            } else {
                                Failure::Other("account needs sign-in".into())
                            });
                        }
                        continue;
                    }
                    // Flagged for account verification since then (e.g. by
                    // another session's turn): it cannot serve.
                    if self.awaits_verification(session, &account.id) {
                        continue;
                    }
                    let permit = match reuse {
                        Some((id, permit)) if id == account.id => Some(permit),
                        other => {
                            drop(other);
                            self.acquire_permit(&account.id, Duration::ZERO).await
                        }
                    };
                    match permit {
                        Some(permit) => (cand, account, permit),
                        // Pinned (the proxy's `/v1` path): never wait, the
                        // proxy moves to its next account at once.
                        None if session.pinned => {
                            tracing::debug!(account = %account.id, "account at its concurrent session limit");
                            note_at_capacity(session);
                            continue;
                        }
                        None => {
                            deferred_full.push(cand);
                            continue;
                        }
                    }
                }
                None => {
                    drop(reuse);
                    match self.wait_for_full(session, &mut deferred_full).await {
                        Some(found) => found,
                        None => {
                            session.refuse_if_closed()?;
                            return Err(Self::bind_error(session));
                        }
                    }
                }
            };
            let key = account_key(&cand.account_id);
            let cfg = self.config.current();
            if first_tried.is_none() {
                first_tried = Some(account.id.clone());
            }
            // The router is shutting down: no harness starts, and no other
            // account is tried in the exiting process.
            if self.harness.shutdown_flag().is_set() {
                return Err(AcpError::Harness(HARNESS_SHUTDOWN_MSG.into()));
            }
            // The waits above can take long.
            session.refuse_if_closed()?;
            let guard = match self.harness.acquire_session_child(&account).await {
                Ok(g) => g,
                Err(AcpError::AccountRemoved { account_id, .. }) => {
                    Self::skip_removed(session, &account_id)?;
                    continue;
                }
                Err(AcpError::NeedsSignin { reason, .. }) => {
                    self.note_needs_signin(session, &account, reason)?;
                    continue;
                }
                Err(e) => {
                    let msg = e.to_string();
                    self.unless_account_removed(session, &account.id, || {
                        self.record_error(
                            &session.model,
                            &key,
                            "harness_spawn",
                            ErrorProvenance::Local,
                            &msg,
                        );
                        // The client never sees server paths or OS errors.
                        *session.last_error.lock() =
                            Some(Failure::Other("harness failed to start".into()));
                    })?;
                    continue;
                }
            };
            let child = guard.child().clone();
            // From here on, every way out of this attempt (an error, a
            // refused model, this future being dropped) tears the harness
            // session down through the lease.
            let mut lease = ChildLease {
                harness: self.harness.clone(),
                account_id: account.id.clone(),
                child: child.clone(),
                guard: Some(guard),
                child_sid: None,
                opening: false,
                cancel_first: false,
                permit: Some(permit),
                scratch: None,
            };
            // So can a harness start.
            session.refuse_if_closed()?;
            let grok = account.provider == SubscriptionProvider::Grok;
            // Without tools, a client's directory is of no use to a Grok
            // session, which would only read settings out of it.
            if grok && session.scratch.is_none() {
                let root = cfg.acp.scratch_root();
                match ScratchDir::create(&root, self.harness.data_dir()) {
                    Ok(dir) => lease.scratch = Some(dir),
                    Err(e) => {
                        let e = RpcError::internal(e.to_string());
                        let client = Some("harness failed to start".into());
                        self.note_failure(session, &account.id, "scratch_dir", &e, None, client)?;
                        continue;
                    }
                }
            }
            let cwd = match &lease.scratch {
                Some(dir) => dir.path().display().to_string(),
                None => session.cwd.clone(),
            };
            lease.opening = true;
            // When the harness was asked: a model exclusion its offer would
            // lift must be older than the offer.
            let asked_at = self.pool.now();
            let mut meta = if session.headless {
                headless_session_meta(account.provider, Some(&session.model))
            } else {
                json!({"model": session.model})
            };
            if grok && let Some(rules) = &session.rules {
                meta["rules"] = json!(rules);
            }
            let created = tokio::time::timeout(
                SESSION_NEW_TIMEOUT,
                child.new_session(json!({
                    "cwd": cwd,
                    "mcpServers": session.mcp_servers,
                    "model": session.model,
                    "_meta": meta,
                })),
            )
            .await;
            let created = match created {
                Ok(r) => {
                    lease.opening = false;
                    r
                }
                // Unanswered: the harness may still create the session, so
                // the lease counts it as unclosed.
                Err(_) => Err(RpcError::internal(format!(
                    "harness did not answer `{}` within {SESSION_NEW_TIMEOUT:?}",
                    methods::SESSION_NEW
                ))),
            };
            let (child_sid, mut created) = match created {
                Ok(v) => match v.get("sessionId").and_then(Value::as_str) {
                    Some(s) => {
                        lease.child_sid = Some(s.to_string());
                        self.capture_session_models(&account, &v, asked_at);
                        (s.to_string(), v.clone())
                    }
                    None => {
                        let msg = "harness session/new returned no sessionId".to_string();
                        self.unless_account_removed(session, &account.id, || {
                            self.record_error(
                                &session.model,
                                &key,
                                "protocol",
                                ErrorProvenance::Upstream,
                                &msg,
                            );
                            *session.last_error.lock() = Some(Failure::Other(msg.clone()));
                        })?;
                        continue;
                    }
                },
                // The Grok CLI is the one to say that its sign-in is gone.
                Err(e) if grok && e.code == AUTH_REQUIRED => {
                    self.note_needs_signin(session, &account, GROK_SIGNED_OUT.into())?;
                    continue;
                }
                Err(e) => {
                    let kind = session.limit_kind(&e, None);
                    self.note_failure(session, &account.id, "session_new", &e, kind, None)?;
                    continue;
                }
            };
            // Resolve the route again: it may have stopped resolving (a
            // concurrent request negative-cached the name) or changed while
            // this bind waited for a slot or for `session/new`.
            let resolved = self.pool.resolve_route(&cfg, &session.model);
            let route_effort = resolved
                .as_ref()
                .and_then(|r| r.route.default_effort.clone());
            let harness_model = match resolved {
                // A dynamic or removed name nobody routes any more: never
                // run the harness's default model under it.
                None if Self::never_default(&cfg, session) => {
                    // A removed account takes the models it listed with it.
                    if self.config.current().account(&account.id).is_none() {
                        Self::skip_removed(session, &account.id)?;
                        continue;
                    }
                    return Err(AcpError::UnknownModel(session.requested_model.clone()));
                }
                None => None,
                Some(r) => match r.route.harness_model_for(&account) {
                    // A discovered or wildcard route always names the model
                    // to select; one that no longer serves this account
                    // skips it. (An explicit route without `harness_model`
                    // runs the harness's own choice, as configured.)
                    None if r.source != RouteSource::Explicit => {
                        self.unless_account_removed(session, &account.id, || {
                            *session.last_error.lock() = Some(Failure::Other(format!(
                                "model `{}` is no longer routed to this account",
                                session.requested_model
                            )));
                        })?;
                        continue;
                    }
                    hm => hm,
                },
            };
            // Whether `created`'s config options are the routed model's: a
            // legacy `session/set_model` answers without them, so the
            // options read at `session/new` may be another model's.
            let mut options_current = true;
            // Select the configured harness model; a harness that cannot
            // serve it fails over instead of silently using its default.
            if let Some(hm) = harness_model.clone() {
                let select_timeout = *self.model_select_timeout.lock();
                // Limits are read with every client-controlled model name
                // masked out, before any name is spliced into the message.
                let limit = |e: &RpcError| session.limit_kind(e, Some(hm.as_str()));
                let set_model = || {
                    child.request(
                        methods::SESSION_SET_MODEL,
                        json!({"sessionId": child_sid, "modelId": hm}),
                        Some(select_timeout),
                    )
                };
                let set_option = |config_id: &str| {
                    child.request(
                        methods::SESSION_SET_CONFIG_OPTION,
                        json!({"sessionId": child_sid, "configId": config_id, "value": hm}),
                        Some(select_timeout),
                    )
                };
                // Later selections read the options as they stand after the
                // model change.
                let adopt_options = |created: &mut Value, v: &Value| {
                    if let Some(opts) = v.get("configOptions").filter(|o| o.is_array()) {
                        created["configOptions"] = opts.clone();
                    }
                };
                let mut method = methods::SESSION_SET_MODEL;
                let set = match model_select(&created, &hm) {
                    ModelSelect::AlreadySet => Ok(()),
                    ModelSelect::ConfigOption { config_id } => {
                        match set_option(&config_id).await {
                            Ok(v) => {
                                adopt_options(&mut created, &v);
                                Ok(())
                            }
                            // The harness refused the option call itself:
                            // try the legacy method once.
                            Err(e)
                                if limit(&e).is_none()
                                    && (e.code == codes::INVALID_PARAMS
                                        || e.code == codes::METHOD_NOT_FOUND) =>
                            {
                                options_current = false;
                                set_model().await.map(drop)
                            }
                            Err(e) => {
                                method = methods::SESSION_SET_CONFIG_OPTION;
                                Err(e)
                            }
                        }
                    }
                    ModelSelect::SetModel { fallback_config_id } => match set_model().await {
                        Ok(_) => {
                            options_current = false;
                            Ok(())
                        }
                        // No `session/set_model` (e.g. claude-agent-acp): try
                        // the advertised model option once with the same id.
                        Err(e) if limit(&e).is_none() && e.code == codes::METHOD_NOT_FOUND => {
                            match fallback_config_id {
                                Some(config_id) => match set_option(&config_id).await {
                                    Ok(v) => {
                                        adopt_options(&mut created, &v);
                                        Ok(())
                                    }
                                    Err(e) => {
                                        method = methods::SESSION_SET_CONFIG_OPTION;
                                        Err(e)
                                    }
                                },
                                None => Err(e),
                            }
                        }
                        Err(e) => Err(e),
                    },
                };
                // About the account, whatever model was asked for.
                if grok && matches!(&set, Err(e) if e.code == AUTH_REQUIRED) {
                    self.note_needs_signin(session, &account, GROK_SIGNED_OUT.into())?;
                    continue;
                }
                if let Err(mut e) = set {
                    // Classified before `hm` is spliced into the message below.
                    let kind = limit(&e);
                    // What the refusal says about this account and model:
                    // read from the harness's own words, before they are
                    // rewritten for the record and the client.
                    let rejection = HarnessRejection::classify(&e.message);
                    // The operator record names the harness model; the client
                    // only ever sees the model it asked for.
                    let mut client = None;
                    let rejected = kind.is_none() && is_harness_answer(&e, &child);
                    if kind.is_none() {
                        let asked = &session.requested_model;
                        if e.code == codes::METHOD_NOT_FOUND {
                            e.message = format!("harness cannot select model `{hm}` (no {method})");
                            client = Some(format!(
                                "harness cannot select model `{asked}` (no {method})"
                            ));
                        } else if rejected {
                            e.message = format!("harness rejected model `{hm}`: {}", e.message);
                            client = Some(format!("harness rejected model `{asked}`"));
                        } else {
                            // Timeout or lost harness: nothing was said
                            // about the model.
                            e.message =
                                format!("harness failed to select model `{hm}`: {}", e.message);
                            client = Some(format!("harness failed to select model `{asked}`"));
                        }
                    }
                    if rejected {
                        // The harness answered: this account cannot run this
                        // model. Only the (account, model) pair is affected;
                        // the account keeps serving every other model.
                        self.unless_account_removed(session, &account.id, || {
                            self.record_error(
                                &session.model,
                                &key,
                                "set_model",
                                ErrorProvenance::Upstream,
                                &e.message,
                            );
                            if !session.pinned {
                                // An account that cannot use the model at all
                                // (a learned exclusion) is kept off it for a
                                // day; any other refusal for a few minutes.
                                let (lock_for, reason) = rejection.lock();
                                self.pool.observe_rejection(
                                    &account_model_key(&account.id, &session.model),
                                    LockKind::Hard,
                                    Some(lock_for),
                                    None,
                                    reason,
                                );
                            }
                            note_model_rejected(
                                session,
                                client.unwrap_or_else(|| {
                                    format!("harness rejected model `{}`", session.requested_model)
                                }),
                                rejection,
                            );
                        })?;
                    } else {
                        self.note_failure(session, &account.id, "set_model", &e, kind, client)?;
                    }
                    continue;
                }
            }
            if let Some(mode) =
                headless_mode_select(account.provider, &created).filter(|_| session.headless)
            {
                // No user to approve anything: pick a mode that acts on
                // nothing by itself, only when the harness advertises it.
                // Best effort: a Claude Code session has no tools anyway.
                let (method, params) = match mode {
                    HeadlessModeSelect::SetMode(m) => (
                        methods::SESSION_SET_MODE,
                        json!({"sessionId": child_sid, "modeId": m}),
                    ),
                    HeadlessModeSelect::SetConfigOption { config_id, value } => (
                        methods::SESSION_SET_CONFIG_OPTION,
                        json!({"sessionId": child_sid, "configId": config_id, "value": value}),
                    ),
                };
                let _ = child
                    .request(method, params, Some(Duration::from_secs(10)))
                    .await;
            }
            // Speed is set on codex-acp and claude-agent-acp sessions.
            // claude-agent-acp's set reply is not the last word (a refused
            // fast mode is turned off later, by a `config_option_update`):
            // the forwarder watches the option and notes a refusal (see
            // `forward_events`). The proxy asks a Claude Code harness for
            // standard when fast mode is not allowed for the client's wire
            // (`anthropic_fast_allowed`). Antigravity, Muse and Grok are
            // never set a speed.
            let speed_capable = matches!(
                account.provider,
                SubscriptionProvider::Codex | SubscriptionProvider::ClaudeCode
            );
            // What the harness offers as a speed here, for
            // `/v1/capabilities`: only from options known to be the routed
            // model's (none recorded otherwise, so it counts as standard).
            self.pool.harness_speeds().record(
                &account.id,
                &session.model,
                crate::speed::offer(&created).filter(|_| speed_capable && options_current),
            );
            if let Some(requested) = session.speed {
                // A speed this harness turned off here lately is not asked
                // for again until the note expires: the session is run at
                // standard (set only if it starts faster).
                let refused = speed_capable
                    && self.pool.harness_speeds().refused(
                        &account.id,
                        &session.model,
                        requested,
                        self.pool.now(),
                    );
                let ask = if refused {
                    crate::speed::STANDARD
                } else {
                    requested
                };
                let used = if speed_capable {
                    match apply_speed(&child, &child_sid, &created, options_current, ask).await {
                        Ok(used) => used,
                        // No answer (timeout, lost harness): the set may
                        // still land, so the session's speed is unknown.
                        Err(e) => {
                            self.note_failure(
                                session,
                                &account.id,
                                "set_speed",
                                &e,
                                None,
                                Some("harness failed to set the requested speed".into()),
                            )?;
                            continue;
                        }
                    }
                } else {
                    crate::speed::STANDARD
                };
                if used != requested {
                    tracing::info!(
                        model = %session.model,
                        account = %account.id,
                        requested,
                        used,
                        refused,
                        "harness session runs at another speed than requested"
                    );
                }
                *session.speed_used.lock() = Some(used);
            }
            // Also when none was asked for: the CLI starts a session at the
            // effort last set on another one. Best effort, like the mode.
            if grok {
                let wanted = [session.effort.as_deref(), route_effort.as_deref()];
                let plan =
                    EffortPlan::new(&created, options_current, harness_model.as_deref(), wanted);
                if !plan.apply(&child, &child_sid).await {
                    tracing::info!(
                        account = %account.id,
                        model = %session.model,
                        "the session's reasoning effort is unknown: it may be the one an earlier request asked for"
                    );
                }
            }
            let rx = child.subscribe(&child_sid);
            let gate = Arc::new(Gate {
                harness_model,
                account_id: account.id.clone(),
                speed_watch: speed_capable && session.speed.is_some(),
                ..Gate::default()
            });
            let forwarder = tokio::spawn(forward_events(
                Arc::downgrade(self),
                Arc::downgrade(session),
                child.clone(),
                rx,
                gate.clone(),
            ));
            *session.current.lock() = Some((child.clone(), child_sid.clone(), account.id.clone()));
            // Pinned sessions never fail over here (the proxy decides).
            let previous = session.served_by.lock().replace(account.id.clone());
            let switched_from = previous
                .or(first_tried)
                .filter(|f| !session.pinned && f != &account.id);
            if let Some(from) = switched_from {
                self.note_account_switch(session, &from, &account);
            }
            let pool_guard = (!session.pinned).then(|| self.pool.session_started(&key));
            let needs_replay = !session.history.lock().is_empty();
            return Ok(Binding {
                account,
                child,
                child_sid,
                gate,
                forwarder,
                _guard: pool_guard,
                needs_replay,
                lease,
            });
        }
    }

    /// Run one prompt with pre-first-output failover. Returns the `session/prompt` result.
    async fn prompt_session(
        self: &Arc<Self>,
        session: &Arc<RoutedSession>,
        prompt: Vec<Value>,
    ) -> Result<Value, RpcError> {
        let user_text = crate::protocol::content_text(&prompt);
        // Waiting here does not count as use: the prompt that runs may wait
        // for an answer that never comes.
        let mut slot = session.binding.lock().await;
        // Read before the outbox is locked: `close_sessions_for` takes the
        // outboxes while it holds the session map, so reading the map under
        // the outbox lock can deadlock with it.
        let registered = self.has_session(&session.id);
        {
            // In one step for `RoutedSession::abandon`: it closes the session
            // before, and this turn never starts, or finds the turn started,
            // and a question an earlier one left open no longer waited for.
            let _ob = session.outbox.lock();
            if !registered || session.closed.load(Ordering::SeqCst) {
                return Err(AcpError::SessionNotFound(session.id.clone()).to_rpc());
            }
            session.turn.fetch_add(1, Ordering::SeqCst);
        }
        // Declared after `slot`, so dropped before it: whoever finds the
        // binding free (see `RoutedSession::abandon`) sees when this ended.
        let _used = UsedUntilDrop(session);
        // A harness that died between turns is replaced (with history replay),
        // and so is a binding whose account was rested, or flagged for
        // account verification (e.g. by another session's turn), since: such
        // an account takes no more turns, so the conversation moves on. (A
        // pinned session never moves; its caller decides.)
        let moves_on = slot.as_ref().is_some_and(|b| {
            (!session.pinned && self.pool.priorities().get(&b.account.id).is_rest())
                || self.awaits_verification(session, &b.account.id)
        });
        // A same-account rebind hands its concurrency slot to the new binding.
        let mut reused: Option<(String, SessionPermit)> = None;
        // A harness retired between turns (for its access token, by another
        // session: its `HarnessManager::child` on a new session, or its
        // pre-turn `retire_if_idle` below) left its account usable: the same
        // account is bound again, like the pre-turn retire below, unless it
        // was flagged `needs_signin` since (see `bind_next_with_permit`). The
        // session's planned candidates may well be used up by now.
        if !moves_on && slot.as_ref().is_some_and(|b| b.child.was_retired()) {
            reused = self.rebind_same_account(session, &mut slot).await;
        } else if moves_on || slot.as_ref().is_some_and(|b| !b.child.is_alive()) {
            *slot = None;
            *session.current.lock() = None;
        }
        // An idle Antigravity harness due to be retired for its access token
        // (see `AcpChild::token_expiring`) is retired before this turn: the
        // same account is bound again, which renews the token if need be,
        // respawns the harness and replays the history.
        let expiring = slot
            .as_ref()
            .filter(|b| b.child.token_expiring())
            .map(|b| (b.account.id.clone(), b.child.clone()));
        if let Some((account_id, child)) = expiring
            && self.harness.retire_if_idle(&account_id, &child).await
        {
            reused = self.rebind_same_account(session, &mut slot).await;
        }
        // Retirements that lose the race against this turn's request (another
        // session retired the shared harness) are retried once on a new one.
        let mut retired_retry = true;
        loop {
            if slot.is_none() {
                *slot = Some(
                    self.bind_next_with_permit(session, reused.take())
                        .await
                        .map_err(|e| e.to_rpc())?,
                );
            }
            // Closed while it was bound: the turn is not sent.
            if let Err(e) = session.refuse_if_closed() {
                *slot = None;
                *session.current.lock() = None;
                return Err(e.to_rpc());
            }
            session.turn_text.lock().clear();
            let (
                result,
                committed,
                quota_msg,
                post_commit_quota,
                validation,
                account_id,
                key,
                sent_at,
                retired,
                harness_model,
                grok_account,
            ) = {
                let b = slot.as_ref().expect("binding present");
                let mut blocks = prompt.clone();
                if b.needs_replay {
                    let Some(t) = session.transcript() else {
                        return Err(RpcError::internal("lost conversation history"));
                    };
                    if t.len() > MAX_REPLAY_BYTES {
                        return Err(RpcError::internal(
                            "the conversation moved to a new account but its history is too large to replay; start a new session",
                        ));
                    }
                    blocks.insert(0, json!({"type": "text", "text": t}));
                }
                {
                    let mut st = b.gate.state.lock();
                    *st = GateState {
                        active: true,
                        ..Default::default()
                    };
                }
                let key = account_key(&b.account.id);
                let sent_at = self.pool.now();
                let req = b.child.prompt(json!({
                    "sessionId": b.child_sid,
                    "prompt": blocks,
                    "_meta": {"model": session.model},
                }));
                tokio::pin!(req);
                // The first poll queues the prompt. A close from now on finds
                // it queued; one before may have sent its `session/cancel`
                // ahead of it, so it is sent again (twice does no harm).
                let queued = futures::poll!(req.as_mut());
                if session.closed.load(Ordering::SeqCst) {
                    b.child
                        .notify(methods::SESSION_CANCEL, json!({"sessionId": b.child_sid}));
                }
                let mut quota_early = false;
                let result = match queued {
                    Poll::Ready(r) => Some(r),
                    Poll::Pending => tokio::select! {
                        r = &mut req => Some(r),
                        _ = b.gate.quota.notified() => { quota_early = true; None }
                    },
                };
                if quota_early {
                    // Stop the doomed turn; its output was withheld from the client.
                    b.child
                        .notify(methods::SESSION_CANCEL, json!({"sessionId": b.child_sid}));
                    let _ = tokio::time::timeout(CANCEL_GRACE, &mut req).await;
                }
                // Make sure every update sent before the response reached the client first.
                let _ = b.child.flush(&b.child_sid).await;
                // Whatever the turn asked, it no longer waits for an answer.
                session.turn.fetch_add(1, Ordering::SeqCst);
                let mut st = b.gate.state.lock();
                st.active = false;
                (
                    result,
                    st.committed,
                    st.quota_msg.take(),
                    st.post_commit_quota.take(),
                    std::mem::take(&mut st.validation),
                    b.account.id.clone(),
                    key,
                    sent_at,
                    b.child.was_retired(),
                    b.gate.harness_model.clone(),
                    (b.account.provider == SubscriptionProvider::Grok).then(|| b.account.clone()),
                )
            };
            // The Grok account whose sign-in this turn found refused.
            let signed_out =
                grok_account.filter(|_| matches!(&result, Some(Err(e)) if e.code == AUTH_REQUIRED));

            if retired && !committed && retired_retry && matches!(result, Some(Err(_))) {
                // The harness was retired before this prompt reached it.
                retired_retry = false;
                reused = self.rebind_same_account(session, &mut slot).await;
                continue;
            }

            if validation && !committed {
                // Google wants this account verified before it serves: flag
                // it (every router skips it until a poll or sign-in clears
                // it) and move on, unless the caller pinned the account.
                self.flag_validation_required(session, &account_id, &key);
                *slot = None;
                *session.current.lock() = None;
                if session.pinned {
                    return Err(validation_rpc());
                }
                *session.last_error.lock() =
                    Some(Failure::Other(HARNESS_VALIDATION_SUMMARY.to_string()));
                continue;
            }

            if !committed && let Some(account) = &signed_out {
                self.leave_signed_out(session, account, &mut slot);
                if session.pinned {
                    return Err(signin_rpc());
                }
                continue;
            }

            if !committed {
                // Error-frame text is a heuristic: at most a transient lock.
                // Antigravity's exact quota banner is the harness's own
                // period-quota notice, so it gets a hard lock.
                let quota_reason = match (&quota_msg, &result) {
                    (Some(m), _) => Some(if is_harness_quota_banner(m) {
                        (
                            m.clone(),
                            parse_harness_quota_reset(m, self.pool.now()),
                            LockKind::Hard,
                        )
                    } else {
                        (m.clone(), None, LockKind::Transient)
                    }),
                    (None, Some(Err(e))) => session
                        .limit_kind(e, harness_model.as_deref())
                        .map(|k| (e.message.clone(), e.resets_at(), k)),
                    _ => None,
                };
                if let Some((reason, resets_at, kind)) = quota_reason {
                    if session.pinned {
                        // The caller owns failover: report the quota error untouched.
                        *slot = None;
                        *session.current.lock() = None;
                        return Err(quota_rpc(reason, kind, resets_at));
                    }
                    self.lock_account(&session.model, &account_id, &reason, resets_at, kind);
                    *session.last_error.lock() = Some(Failure::Quota {
                        message: reason,
                        kind,
                        resets_at,
                    });
                    *slot = None;
                    *session.current.lock() = None;
                    continue;
                }
            }

            let Some(result) = result else {
                return Err(RpcError::internal("prompt aborted"));
            };
            let assistant = std::mem::take(&mut *session.turn_text.lock());
            if result.is_ok() {
                if let Some(b) = slot.as_mut() {
                    b.needs_replay = false;
                }
                session
                    .history
                    .lock()
                    .push((user_text.clone(), assistant.clone()));
            }
            if !session.headless {
                self.record_prompt_usage(&session.model, &account_id, &user_text, &assistant);
            }
            if !validation && result.is_ok() {
                // The account served a turn sent after it was flagged for
                // verification: it works. Only a pinned caller sends one;
                // other sessions drop a flagged binding before their next
                // turn and never bind a flagged account.
                self.lift_validation_latch(&account_id, sent_at);
            }
            if validation {
                // The banner came after output was already shown: the turn
                // ends as it is, and the session moves to another account
                // for its next turn.
                self.flag_validation_required(session, &account_id, &key);
                *slot = None;
                *session.current.lock() = None;
                return result;
            }
            if let Some(account) = &signed_out {
                // Output was already shown: the turn fails, and the next one
                // goes to another account.
                self.leave_signed_out(session, account, &mut slot);
                return Err(signin_rpc());
            }
            return match result {
                Ok(v) if session.pinned => Ok(v),
                Err(e) if session.pinned => Err(e),
                Ok(v) => {
                    if let Some(m) = post_commit_quota {
                        // The turn reached the client, but the harness reported
                        // its quota as spent: lock the account and move the
                        // session elsewhere for the next turn.
                        let resets_at = parse_harness_quota_reset(&m, self.pool.now());
                        self.lock_account(
                            &session.model,
                            &account_id,
                            &m,
                            resets_at,
                            LockKind::Hard,
                        );
                        *session.last_error.lock() = Some(Failure::Quota {
                            message: m,
                            kind: LockKind::Hard,
                            resets_at,
                        });
                        *slot = None;
                        *session.current.lock() = None;
                        return Ok(v);
                    }
                    self.pool.observe_success(&key, sent_at);
                    if let Some(sk) = &session.session_key {
                        self.pool.bind(&session.model, sk, &key);
                    }
                    Ok(v)
                }
                Err(e) if self.harness.shutdown_flag().cuts_harness(&e.message) => {
                    // The router's own shutdown cut the turn: no verdict on
                    // the account.
                    self.note_shutdown_cut(session, &e.message);
                    *slot = None;
                    *session.current.lock() = None;
                    Err(e)
                }
                Err(e) => {
                    if let Some(kind) = session.limit_kind(&e, harness_model.as_deref()) {
                        // Output was already shown: surface the error, but protect future sessions.
                        self.lock_account(
                            &session.model,
                            &account_id,
                            &e.message,
                            e.resets_at(),
                            kind,
                        );
                    } else {
                        self.record_error(
                            &session.model,
                            &key,
                            "prompt",
                            ErrorProvenance::Upstream,
                            &e.message,
                        );
                    }
                    Err(e)
                }
            };
        }
    }

    /// Queue the binding's own account to be bound again (its harness was
    /// retired) and tear the binding down, keeping its concurrency slot for
    /// the next [`AcpRouter::bind_next_with_permit`].
    async fn rebind_same_account(
        &self,
        session: &RoutedSession,
        slot: &mut Option<Binding>,
    ) -> Option<(String, SessionPermit)> {
        *session.current.lock() = None;
        let b = slot.take()?;
        session
            .candidates
            .lock()
            .push_front(rebind_candidate(&b.account));
        b.teardown_keeping_permit().await
    }

    /// Record one native ACP prompt in the usage ledger (token counts estimated
    /// from text). Never a headless one: the proxy records those, with the
    /// counts of [`PromptEvent::Done`].
    fn record_prompt_usage(&self, model: &str, account_id: &str, input: &str, output: &str) {
        let est = |s: &str| (s.chars().count() as u64).div_ceil(4);
        let (input_tokens, output_tokens) = (est(input), est(output));
        let pricing = reference_pricing(&self.config.current(), model);
        let api_equiv_usd = token_cost_usd(&pricing, input_tokens, output_tokens, 0, 0);
        let _ = self.db.record_usage(&UsageRecord {
            ts: Utc::now(),
            model: model.to_string(),
            target: account_key(account_id),
            requests: 1,
            input_tokens,
            output_tokens,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            api_equiv_usd,
            actual_api_usd: 0.0,
            bucket_delta_pct: 0.0,
        });
    }

    /// One-shot prompt for the HTTP data-plane bridge: routes `model` through the
    /// same pool (with affinity on `session_hint`), streams updates, then `Done`.
    pub async fn run_prompt(
        self: &Arc<Self>,
        model: &str,
        session_hint: Option<&str>,
        prompt: Vec<Value>,
    ) -> AcpResult<PromptEvents> {
        let key = session_hint.map(|h| SessionKey {
            value: h.to_string(),
            source: SessionKeySource::AcpSessionId,
            field: "session_hint".into(),
        });
        let (sink_tx, sink_rx) = self.channel(Transport::Bridge);
        let (cwd, scratch) = self.session_workdir(None)?;
        let session = self
            .create_session(
                model.to_string(),
                SessionOpts {
                    cwd,
                    scratch,
                    mcp_servers: json!([]),
                    session_key: key,
                    sink: Some(sink_tx),
                    owner_conn: format!("bridge-{}", uuid::Uuid::new_v4().simple()),
                    owner_notices: Weak::new(),
                    owner_key: None,
                    headless: true,
                    speed: None,
                    effort: None,
                    rules: None,
                },
            )
            .await?;
        Ok(self.stream_session(session, sink_rx, prompt))
    }

    /// One-shot prompt on exactly `account_id` for the proxy's subscription backend.
    ///
    /// Unlike [`AcpRouter::run_prompt`] this never fails over and never touches the
    /// pool's locks, affinity or session counters: a quota error before the first
    /// output is reported as `PromptEvent::Error { quota: true, .. }` and the
    /// proxy decides what to lock and where to go next. An Antigravity
    /// account-verification banner is the exception: the account is flagged
    /// `validation_required` (and latched, see [`crate::validation`]) and the
    /// turn ends with a fixed `VALIDATION_REQUIRED` error, never the banner.
    ///
    /// The session is headless: agent permission and `fs/*` requests are
    /// answered (cancelled / refused) immediately, `model` is forwarded to the
    /// harness, and the prompt is bounded by `acp.prompt_timeout_secs`.
    pub async fn run_prompt_on_account(
        self: &Arc<Self>,
        account_id: &str,
        model: &str,
        prompt: Vec<Value>,
    ) -> AcpResult<PromptEvents> {
        self.run_prompt_on_account_for_client(account_id, model, model, prompt)
            .await
    }

    /// [`AcpRouter::run_prompt_on_account`] for a client that asked for
    /// `requested_model` (canonical name or alias), which `model` (canonical)
    /// routes to. Errors the client may see name only `requested_model`, never
    /// the canonical model or the internal account id.
    pub async fn run_prompt_on_account_for_client(
        self: &Arc<Self>,
        account_id: &str,
        model: &str,
        requested_model: &str,
        prompt: Vec<Value>,
    ) -> AcpResult<PromptEvents> {
        self.run_prompt_on_account_at_speed(account_id, model, requested_model, None, prompt)
            .await
            .map(|(rx, _)| rx)
    }

    /// [`AcpRouter::run_prompt_on_account_for_client`] at the canonical
    /// `speed` the caller asked for, set on the harness session through its
    /// `speed` config option (see [`crate::speed`]). Also returns the speed
    /// that session runs at (`None` when no speed was asked for).
    pub async fn run_prompt_on_account_at_speed(
        self: &Arc<Self>,
        account_id: &str,
        model: &str,
        requested_model: &str,
        speed: Option<&'static str>,
        prompt: Vec<Value>,
    ) -> AcpResult<(PromptEvents, Option<&'static str>)> {
        let wishes = TurnWishes {
            speed,
            ..Default::default()
        };
        self.run_prompt_on_account_as_wished(account_id, model, requested_model, wishes, prompt)
            .await
    }

    /// [`AcpRouter::run_prompt_on_account_at_speed`] with everything the
    /// caller wants of the turn.
    pub async fn run_prompt_on_account_as_wished(
        self: &Arc<Self>,
        account_id: &str,
        model: &str,
        requested_model: &str,
        wishes: TurnWishes,
        prompt: Vec<Value>,
    ) -> AcpResult<(PromptEvents, Option<&'static str>)> {
        let (session, sink_rx) = self
            .open_pinned_session(account_id, model, requested_model, wishes)
            .await?;
        let used = *session.speed_used.lock();
        Ok((self.stream_session(session, sink_rx, prompt), used))
    }

    /// [`AcpRouter::run_prompt_on_account_for_client`] for a prompt that
    /// depends on what the harness takes: the session opens first (starting
    /// the account's harness when it is cold), then `build` gets the
    /// `promptCapabilities` the bound harness advertised at `initialize`.
    /// A build error ends the session unused (no prompt is sent, nothing is
    /// locked or recorded) and comes back as `Ok(Err(_))`.
    pub async fn run_built_prompt_on_account_for_client<E>(
        self: &Arc<Self>,
        account_id: &str,
        model: &str,
        requested_model: &str,
        build: impl FnOnce(PromptCaps) -> Result<Vec<Value>, E>,
    ) -> AcpResult<Result<PromptEvents, E>> {
        Ok(self
            .run_built_prompt_on_account_as_wished(
                account_id,
                model,
                requested_model,
                TurnWishes::default(),
                build,
            )
            .await?
            .map(|(rx, _)| rx))
    }

    /// [`AcpRouter::run_built_prompt_on_account_for_client`], as
    /// [`AcpRouter::run_prompt_on_account_as_wished`].
    pub async fn run_built_prompt_on_account_as_wished<E>(
        self: &Arc<Self>,
        account_id: &str,
        model: &str,
        requested_model: &str,
        wishes: TurnWishes,
        build: impl FnOnce(PromptCaps) -> Result<Vec<Value>, E>,
    ) -> AcpResult<Result<(PromptEvents, Option<&'static str>), E>> {
        let (session, sink_rx) = self
            .open_pinned_session(account_id, model, requested_model, wishes)
            .await?;
        let used = *session.speed_used.lock();
        // The session is registered now: nothing below may yield until it
        // is streaming or closed, or a request dropped there would hold its
        // slot and harness session until `prune_idle`. Its binding is
        // unshared (the id has not left this function), so `try_lock`
        // succeeds; if it ever did not, no caps are known and media parts
        // are skipped, never dropped.
        let caps = session
            .binding
            .try_lock()
            .ok()
            .and_then(|b| {
                b.as_ref()
                    .map(|b| prompt_capabilities(&b.child.agent_info()))
            })
            .unwrap_or_default();
        match build(caps) {
            Ok(prompt) => Ok(Ok((self.stream_session(session, sink_rx, prompt), used))),
            Err(e) => {
                // Release the harness session, its concurrency slot and
                // registry entry, as a finished turn does.
                let binding = session.binding.try_lock().ok().and_then(|mut b| b.take());
                drop(binding);
                self.close_session(&session.id);
                drop(session);
                Ok(Err(e))
            }
        }
    }

    /// A headless session pinned to exactly `account_id` (see
    /// [`AcpRouter::run_prompt_on_account`]), with the receiver of its
    /// notifications.
    async fn open_pinned_session(
        self: &Arc<Self>,
        account_id: &str,
        model: &str,
        requested_model: &str,
        wishes: TurnWishes,
    ) -> AcpResult<(Arc<RoutedSession>, ClientQueue)> {
        let cfg = self.config.current();
        let account = cfg
            .account(account_id)
            .ok_or_else(|| AcpError::removed(account_id, AccountWork::HarnessStart))?;
        if !account.enabled {
            return Err(AcpError::NoCapacity(requested_model.to_string()));
        }
        let cand = Candidate {
            account_id: account.id.clone(),
            provider: account.provider,
            wait_ms: None,
            remaining_pct: 100.0,
            hint_weight: 0.0,
            reason: "pinned by caller".into(),
        };
        let (sink_tx, sink_rx) = self.channel(Transport::Bridge);
        let (cwd, scratch) = self.session_workdir(None)?;
        let session = self
            .open_session(
                model.to_string(),
                requested_model.to_string(),
                SessionOpts {
                    cwd,
                    scratch,
                    mcp_servers: json!([]),
                    session_key: None,
                    sink: Some(sink_tx),
                    owner_conn: format!("bridge-{}", uuid::Uuid::new_v4().simple()),
                    owner_notices: Weak::new(),
                    owner_key: None,
                    headless: true,
                    speed: wishes.speed,
                    effort: wishes.effort,
                    rules: wishes.rules,
                },
                VecDeque::from([cand]),
                true,
                None,
            )
            .await?;
        Ok((session, sink_rx))
    }

    /// Drive one prompt on an ephemeral session. Its caller reads the updates
    /// straight from the session's queue `updates`.
    fn stream_session(
        self: &Arc<Self>,
        session: Arc<RoutedSession>,
        updates: ClientQueue,
        prompt: Vec<Value>,
    ) -> PromptEvents {
        let watch = updates.watch();
        let (end_tx, end_rx) = oneshot::channel();
        let router = self.clone();
        let capacity = self.tail_capacity.load(Ordering::SeqCst);
        let tail_grace = *self.tail_grace.lock();
        let limit = Duration::from_secs(self.config.current().acp.prompt_timeout_secs.max(1));
        let deadline = tokio::time::Instant::now() + limit;
        tokio::spawn(async move {
            let mut fut = Box::pin(router.prompt_session(&session, prompt));
            let mut running = true;
            let result = tokio::select! {
                r = &mut fut => {
                    running = false;
                    TurnResult::Ended(r)
                }
                _ = tokio::time::sleep_until(deadline) => TurnResult::Ended(Err(RpcError::internal(
                    format!("prompt timed out after {}s", limit.as_secs()),
                ))),
                _ = watch.cut() => TurnResult::Cut,
                _ = watch.reader_gone() => TurnResult::Unread,
            };
            if running {
                router.cancel(&session.id);
            }
            let cut = watch.cut_bytes();
            if let Some(queued_bytes) = cut {
                tracing::warn!(
                    transport = Transport::Bridge.as_str(),
                    sessions = 1,
                    queued_bytes,
                    "ended the turn of a caller that stopped reading"
                );
            }
            // Stop waiting on an abandoned turn: this releases the session's
            // binding (its harness session is then closed).
            drop(fut);
            // The turn is over: release its harness session, concurrency slot
            // and registry entry now, however slowly the caller reads what is
            // left. Every update sent before the turn's answer is already in
            // the queue (the turn flushed them); a timed-out turn is cancelled
            // before it is closed, and its forwarder stops.
            let account_id = session.account_id().unwrap_or_default();
            let binding = session.binding.lock().await.take();
            let harness_model = binding.as_ref().and_then(|b| b.gate.harness_model.clone());
            let provider = binding.as_ref().map(|b| b.account.provider);
            drop(binding);
            let mut end = result.end(cut.is_some(), account_id, provider, |e| {
                // An error that merely echoes a client-chosen model name is
                // not a limit (the bridge would lock the account for it).
                session.limit_kind(e, harness_model.as_deref())
            });
            router.close_session(&session.id);
            drop(session);
            // A caller still reading (however slowly) gets every update and
            // the end of the turn. One that paused has until the prompt's
            // deadline to go on, as if the turn still ran: what waits for it
            // is under the queue's limit. One that stopped for good, or whose
            // reply was cut anyway, is given up on after `tail_grace`:
            // whatever the end was, it did not get the reply.
            let keep_until = cut.is_none().then_some(deadline);
            match watch.room(capacity, tail_grace, keep_until).await {
                Room::Free => {}
                Room::Stalled => {
                    watch.keep_first(capacity);
                    end = PromptEvent::CallerStalled;
                }
                Room::Gone => return,
            }
            let _ = end_tx.send(end);
        });
        PromptEvents {
            updates,
            end: End::Awaited(end_rx),
        }
    }

    /// Send a harness request to `session`'s client under a client-facing id
    /// of the router's own, to be answered by whichever connection owns the
    /// session then.
    fn send_agent_request(
        &self,
        session: &Arc<RoutedSession>,
        child: &Arc<AcpChild>,
        child_id: RequestId,
        method: &str,
        params: Value,
    ) {
        let number = self.next_agent_req.fetch_add(1, Ordering::SeqCst);
        let id = format!("pr-req-{number}");
        let m = Outgoing::call(Some(&id), method, &params, Tag::Request(number));
        {
            // Registered and sent in one step: a re-attach sees both or none.
            let mut ob = session.outbox.lock();
            self.agent_requests.0.lock().insert(
                id,
                PendingAgentRequest {
                    number,
                    session_id: session.id.clone(),
                    session: Arc::downgrade(session),
                    child: Arc::downgrade(child),
                    child_id,
                    message: m.message(),
                    asked_at: Instant::now(),
                    turn: session.turn.load(Ordering::SeqCst),
                },
            );
            ob.deliver(m);
        }
        if session.closed.load(Ordering::SeqCst) {
            // Closed meanwhile: its requests were cancelled before this one.
            self.agent_requests.purge(&session.id);
        }
    }
}

/// Run a new harness session at `requested` through its `speed` config
/// option ([`crate::speed::select`]), returning the speed it runs at. A set
/// the harness answers with an error leaves the session at the speed it
/// started with (standard when that is unknown, or when `options_current`
/// is false and `created`'s options may be another model's); a set it never
/// answered (timeout, lost harness) is the error, as the speed is then
/// unknown.
async fn apply_speed(
    child: &AcpChild,
    child_sid: &str,
    created: &Value,
    options_current: bool,
    requested: &'static str,
) -> Result<&'static str, RpcError> {
    match crate::speed::select(created, requested, options_current) {
        crate::speed::SpeedSelect::Keep(s) => Ok(s),
        crate::speed::SpeedSelect::Set {
            config_id,
            value,
            boolean,
            speed,
        } => match child
            .request(
                methods::SESSION_SET_CONFIG_OPTION,
                crate::speed::set_params(child_sid, &config_id, &value, boolean),
                Some(Duration::from_secs(10)),
            )
            .await
        {
            Ok(v) => Ok(crate::speed::after_set(&v, speed)),
            Err(e) if is_harness_answer(&e, child) => {
                tracing::info!(
                    code = e.code,
                    "harness refused its speed option; the session keeps its own speed"
                );
                Ok(crate::speed::current_speed(created)
                    .filter(|_| options_current)
                    .unwrap_or(crate::speed::STANDARD))
            }
            Err(e) => Err(e),
        },
    }
}

/// Which effort a new Grok session is to run at.
#[derive(Debug, PartialEq)]
pub(crate) struct EffortPlan<'a> {
    config_id: &'a str,
    /// What the session runs at, when its options say so.
    current: Option<&'a str>,
    /// What to run it at: the first one the harness takes.
    choices: Vec<&'a str>,
    /// The model has no efforts: nothing to set, nothing unknown.
    fixed: bool,
}

impl<'a> EffortPlan<'a> {
    /// The first of `wanted` (the request's effort, then the route's default)
    /// that the model offers or comes near, then the model's own default.
    ///
    /// `created`'s options are another model's unless `options_current`: then
    /// what it lists for `model`, the one selected, counts.
    fn new(
        created: &'a Value,
        options_current: bool,
        model: Option<&str>,
        wanted: [Option<&str>; 2],
    ) -> Self {
        let opt = config_option(created, "thought_level");
        let own = opt.filter(|_| options_current);
        let model = match options_current {
            true => crate::probe::current_model(created),
            false => model.map(str::to_string),
        };
        let listed = model.and_then(|m| crate::grok::model_efforts(created, &m));
        let known = own.is_some() || listed.is_some() || options_current;
        let (listed, default) = listed.unwrap_or_default();
        let offered = own.map(config_option_values).unwrap_or(listed);
        let mut choices: Vec<&str> = Vec::new();
        let wanted = wanted.into_iter().flatten();
        for c in wanted
            .filter_map(|w| pill_router_core::grok::pick_effort(&offered, w))
            .chain(default.filter(|d| offered.contains(d)))
        {
            if !choices.contains(&c) {
                choices.push(c);
            }
        }
        Self {
            config_id: opt
                .and_then(|o| o.get("id")?.as_str())
                .unwrap_or(crate::grok::EFFORT_OPTION),
            current: own.and_then(|o| o.get("currentValue")?.as_str()),
            choices,
            fixed: known && offered.is_empty(),
        }
    }

    /// The lowest effort the model offers and no other, for an account check.
    /// `created`, `options_current` and `model` as for [`EffortPlan::new`].
    /// Always set: the check may have tried another model at another effort
    /// since `created`.
    pub(crate) fn lowest(created: &'a Value, options_current: bool, model: Option<&str>) -> Self {
        let lowest = pill_router_core::catalog::CANONICAL_EFFORTS[0];
        let mut plan = Self::new(created, options_current, model, [Some(lowest), None]);
        plan.choices.truncate(1);
        plan.current = None;
        plan
    }

    /// Whether the session now runs at a known effort.
    pub(crate) async fn apply(mut self, child: &AcpChild, child_sid: &str) -> bool {
        for value in std::mem::take(&mut self.choices) {
            if self.current == Some(value) {
                return true;
            }
            let set = child.request(
                methods::SESSION_SET_CONFIG_OPTION,
                json!({"sessionId": child_sid, "configId": self.config_id, "value": value}),
                Some(Duration::from_secs(10)),
            );
            match set.await {
                Ok(_) => return true,
                Err(e) => tracing::info!(code = e.code, value, "harness refused an effort"),
            }
            // Unanswered, it may still have been set.
            self.current = None;
        }
        self.fixed
    }
}

/// Options for opening a routed session.
struct SessionOpts {
    cwd: String,
    scratch: Option<ScratchDir>,
    mcp_servers: Value,
    session_key: Option<SessionKey>,
    sink: Option<ClientSink>,
    owner_conn: String,
    /// The owner connection's `session.notices` opt-in.
    owner_notices: Weak<AtomicBool>,
    owner_key: Option<String>,
    headless: bool,
    /// The canonical speed the caller asked for (`None`: none; the
    /// harness's speed option is then left alone).
    speed: Option<&'static str>,
    /// The reasoning effort the caller asked for (`None`: none).
    effort: Option<String>,
    /// See [`TurnWishes::rules`].
    rules: Option<String>,
}

/// How the caller of a one-shot prompt wants its turn run.
#[derive(Debug, Clone, Default)]
pub struct TurnWishes {
    /// The canonical speed (see [`AcpRouter::run_prompt_on_account_at_speed`]).
    pub speed: Option<&'static str>,
    /// The reasoning effort. Only a Grok session has it set: the one asked
    /// for, or the nearest it offers.
    pub effort: Option<String>,
    /// The request's system text, for a Grok session's `_meta.rules`: its
    /// model takes instructions inside a prompt for an injection. Any other
    /// harness is never told it, so there it belongs in the prompt.
    pub rules: Option<String>,
}

/// The error a pinned session gets when its account needs verification: a
/// fixed message, never the harness banner (it holds a sign-in link).
fn validation_rpc() -> RpcError {
    RpcError::new(
        codes::VALIDATION_REQUIRED,
        format!("account unavailable: {HARNESS_VALIDATION_SUMMARY}"),
    )
    .with_data(json!({"validationRequired": true}))
}

/// What a caller is told of a turn that found its Grok account signed out.
fn signin_rpc() -> RpcError {
    RpcError::new(
        codes::SIGNIN_REQUIRED,
        format!("account needs sign-in: {GROK_SIGNED_OUT}"),
    )
}

/// ACP `session/request_permission` result meaning "the user cancelled".
fn cancelled_outcome() -> Value {
    json!({"outcome": {"outcome": "cancelled"}})
}

/// Answer for an agent->client request on a headless or a Grok session.
pub(crate) fn headless_answer(method: &str) -> Result<Value, RpcError> {
    if method == methods::REQUEST_PERMISSION {
        Ok(cancelled_outcome())
    } else if method.starts_with("fs/") {
        Err(RpcError::new(
            codes::FORBIDDEN,
            "file system access is not available to headless sessions",
        ))
    } else {
        Err(RpcError::method_not_found(method))
    }
}

/// How the turn of a one-shot prompt came to its end.
enum TurnResult {
    /// The harness answered, or the prompt's deadline passed.
    Ended(Result<Value, RpcError>),
    /// Its caller left too much unread.
    Cut,
    /// Its caller went away.
    Unread,
}

impl TurnResult {
    /// The event that tells the caller. `cut`: some updates were lost to the
    /// queue's limit, so a turn that succeeded just then did not deliver its
    /// reply. A turn that failed by itself keeps its error. `provider`: whose
    /// harness answered, to read its token counts (`None`: not known, so
    /// none are read).
    fn end(
        self,
        cut: bool,
        account_id: String,
        provider: Option<SubscriptionProvider>,
        limit_kind: impl FnOnce(&RpcError) -> Option<LockKind>,
    ) -> PromptEvent {
        match self {
            TurnResult::Ended(Err(e)) => {
                let lock_kind = limit_kind(&e);
                PromptEvent::Error {
                    quota: lock_kind.is_some(),
                    lock_kind,
                    resets_at: e.resets_at(),
                    needs_signin: e.code == codes::SIGNIN_REQUIRED,
                    refused: e.code == codes::REQUEST_REFUSED,
                    message: e.message,
                }
            }
            TurnResult::Ended(Ok(v)) if !cut => PromptEvent::Done {
                stop_reason: v
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .unwrap_or("end_turn")
                    .to_string(),
                account_id,
                usage: provider.and_then(|p| TurnUsage::of_result(p, &v)),
            },
            TurnResult::Ended(Ok(_)) | TurnResult::Cut | TurnResult::Unread => {
                PromptEvent::CallerStalled
            }
        }
    }
}

/// A candidate that binds `account` again (after its harness was retired).
fn rebind_candidate(account: &AccountConfig) -> Candidate {
    Candidate {
        account_id: account.id.clone(),
        provider: account.provider,
        wait_ms: None,
        remaining_pct: 100.0,
        hint_weight: 0.0,
        reason: "harness retired; same account again".into(),
    }
}

/// Remember on `ctx`'s connection whether its client takes `notice` updates
/// (ACP v1: `clientCapabilities.session.notices` is an object; omitted or
/// `null` means it does not). Stateless HTTP connections never do.
fn note_client_notices(ctx: &ConnCtx, params: &Value) {
    if let Some(flag) = &ctx.notices.0 {
        let declared = params
            .pointer("/clientCapabilities/session/notices")
            .is_some_and(Value::is_object);
        flag.store(declared, Ordering::SeqCst);
    }
}

/// Log a harness `notice` update: its severity and title, bounded (never
/// its free-form description, which may quote an upstream error).
fn log_notice(account_id: &str, model: &str, update: &Value) {
    let field = |k: &str| {
        plain_line(
            update.get(k).and_then(Value::as_str).unwrap_or_default(),
            200,
        )
    };
    tracing::info!(
        account = %account_id,
        model = %model,
        severity = %field("severity"),
        title = %field("title"),
        "harness notice"
    );
}

/// At most `max` characters of `text` as one plain line for a log: ANSI
/// escape sequences dropped (CSI, and OSC / DCS / SOS / PM / APC with their
/// payloads, in 7- and 8-bit forms), bidi controls dropped, other control
/// characters and line breaks (newlines, U+2028, U+2029) turned into spaces.
///
/// Bounded so a stray byte never eats ordinary text: a control string ends
/// at BEL, ST (`ESC \`, U+009C), CAN, SUB or any other ESC (which then
/// starts the next sequence), as in ECMA-48; an 8-bit control-string
/// introducer with no such terminator anywhere after it, or an 8-bit CSI
/// not followed by a well-formed sequence (parameter bytes, intermediate
/// bytes, one final byte), is a plain control character (a space). The
/// 7-bit forms (`ESC ]`, `ESC [`) are unambiguous: an unterminated string
/// runs to the end of the text, a malformed CSI drops its `ESC [` alone.
fn plain_line(text: &str, max: usize) -> String {
    type Chars<'a> = std::iter::Peekable<std::str::CharIndices<'a>>;
    fn ends_string(c: char) -> bool {
        matches!(c, '\u{7}' | '\u{9c}' | '\u{18}' | '\u{1a}' | '\u{1b}')
    }
    /// Skip a control string's payload up to and including its terminator
    /// (or to the end of the text); an ESC other than `ESC \` ends it but is
    /// left for the caller.
    fn skip_string(chars: &mut Chars<'_>) {
        while let Some(&(_, c)) = chars.peek() {
            if c == '\u{1b}' {
                let mut ahead = chars.clone();
                ahead.next();
                if ahead.next_if(|&(_, n)| n == '\\').is_some() {
                    *chars = ahead;
                }
                return;
            }
            chars.next();
            if ends_string(c) {
                return;
            }
        }
    }
    /// `chars` past the well-formed CSI sequence at its head, if one is.
    fn csi_end<'a>(chars: &Chars<'a>) -> Option<Chars<'a>> {
        let mut it = chars.clone();
        while it
            .next_if(|&(_, c)| ('\u{30}'..='\u{3f}').contains(&c))
            .is_some()
        {}
        while it
            .next_if(|&(_, c)| ('\u{20}'..='\u{2f}').contains(&c))
            .is_some()
        {}
        it.next_if(|&(_, c)| ('\u{40}'..='\u{7e}').contains(&c))?;
        Some(it)
    }
    // An 8-bit introducer at a byte offset past this has no terminator.
    let last_end = text.rfind(ends_string);
    let mut out = String::new();
    let mut count = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if count >= max {
            break;
        }
        let shown = match c {
            '\u{1b}' => {
                match chars.next().map(|(_, n)| n) {
                    Some('[') => {
                        if let Some(rest) = csi_end(&chars) {
                            chars = rest;
                        }
                    }
                    Some(']' | 'P' | 'X' | '^' | '_') => skip_string(&mut chars),
                    _ => {}
                }
                None
            }
            '\u{9b}' => match csi_end(&chars) {
                Some(rest) => {
                    chars = rest;
                    None
                }
                None => Some(' '),
            },
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => {
                if last_end.is_some_and(|e| e > i) {
                    skip_string(&mut chars);
                    None
                } else {
                    Some(' ')
                }
            }
            '\u{2028}' | '\u{2029}' => Some(' '),
            c if is_bidi_control(c) => None,
            c => Some(if c.is_control() { ' ' } else { c }),
        };
        if let Some(c) = shown {
            out.push(c);
            count += 1;
        }
    }
    out
}

/// Unicode `Cf` bidi controls (marks, embeddings, overrides, isolates): a
/// log line holding one can display reordered.
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// A `config_option_update` on a session whose speed the router set says it
/// now runs at `reads`. Slower than the speed it was set to: the harness
/// refused that speed (Claude Code turning fast mode off: no usage credits,
/// out of credits), noted for the (account, route) for
/// [`HARNESS_SPEED_REFUSAL_SECS`] so later requests skip it. The reply's
/// own speed is the bridge's to lower (its speed slot, read when the reply
/// commits); the session's `speed_used` stays what the bind reported.
fn note_speed_change(
    router: &Weak<AcpRouter>,
    sess: &RoutedSession,
    gate: &Gate,
    reads: &'static str,
) {
    let Some(was) = *sess.speed_used.lock() else {
        return;
    };
    if !crate::speed::slower(reads, was) {
        return;
    }
    if let Some(r) = router.upgrade() {
        r.pool.harness_speeds().refuse(
            &gate.account_id,
            &sess.model,
            was,
            r.pool.now() + chrono::Duration::seconds(HARNESS_SPEED_REFUSAL_SECS),
        );
    }
    tracing::info!(
        account = %gate.account_id,
        model = %sess.model,
        was,
        now = reads,
        "harness turned its speed down; not asked for again for a while"
    );
}

/// Relay harness events for one binding to the client session, enforcing the
/// pre-commit gate (quota signals before visible output are withheld).
async fn forward_events(
    router: Weak<AcpRouter>,
    session: Weak<RoutedSession>,
    child: Arc<AcpChild>,
    mut rx: mpsc::Receiver<ChildEvent>,
    gate: Arc<Gate>,
) {
    while let Some(ev) = rx.recv().await {
        let Some(sess) = session.upgrade() else { break };
        match ev {
            ChildEvent::Flush(done) => {
                let _ = done.send(());
            }
            ChildEvent::Notification { method, mut params } => {
                if method == methods::SESSION_UPDATE {
                    // Taken out while it is looked at, and put back to be sent.
                    let update = params
                        .get_mut("update")
                        .map(Value::take)
                        .unwrap_or_default();
                    let provider = child.provider();
                    let mut st = gate.state.lock();
                    if st.quota_msg.is_some() || (st.validation && !st.committed) {
                        continue;
                    }
                    if crate::speed::is_notice(&update) {
                        // A live notice for the user (ACP `session.notices`,
                        // e.g. claude-agent-acp's "Fast mode turned off"):
                        // never reply text, history or a commit. Logged, and
                        // sent on only to a client that declared notices.
                        drop(st);
                        log_notice(&gate.account_id, &sess.model, &update);
                        params["update"] = update;
                        params["sessionId"] = json!(sess.id);
                        sess.emit_notice(&method, &params);
                        continue;
                    }
                    if gate.speed_watch
                        && let Some(reads) = crate::speed::update_speed(&update)
                    {
                        drop(st);
                        note_speed_change(&router, &sess, &gate, reads);
                        st = gate.state.lock();
                    }
                    if st.active && harness_validation_banner(provider, &update).is_some() {
                        // Google wants the account verified: the banner's
                        // sign-in link is withheld from the client and from
                        // the history whether or not output was shown.
                        st.validation = true;
                        let early = !st.committed;
                        drop(st);
                        if early {
                            gate.quota.notify_one();
                        }
                        continue;
                    }
                    let mut banner_after_commit = false;
                    if st.active && !st.committed {
                        let ids = [
                            sess.requested_model.as_str(),
                            sess.model.as_str(),
                            gate.harness_model.as_deref().unwrap_or_default(),
                        ];
                        if let Some(q) = quota_signal_masking(provider, &update, &ids) {
                            st.quota_msg = Some(q);
                            drop(st);
                            gate.quota.notify_one();
                            continue;
                        }
                        if is_visible_update(&update) {
                            st.committed = true;
                        }
                    } else if st.active && st.post_commit_quota.is_none() {
                        // Output already reached the client, so the banner is
                        // forwarded, but it locks the account after the turn.
                        if let Some(q) = harness_quota_banner(provider, &update) {
                            st.post_commit_quota = Some(q);
                            banner_after_commit = true;
                        }
                    }
                    drop(st);
                    // The banner is not assistant output: keep it out of the
                    // replayed history.
                    if !banner_after_commit
                        && update.get("sessionUpdate").and_then(Value::as_str)
                            == Some("agent_message_chunk")
                        && let Some(t) = update.pointer("/content/text").and_then(Value::as_str)
                    {
                        let mut tt = sess.turn_text.lock();
                        if tt.len() + t.len() <= MAX_TURN_TEXT {
                            tt.push_str(t);
                        }
                    }
                    if let Some(slot) = params.get_mut("update") {
                        *slot = update;
                    }
                }
                params["sessionId"] = json!(sess.id);
                sess.emit(&method, params);
            }
            ChildEvent::Request {
                id,
                method,
                mut params,
            } => {
                if sess.headless {
                    // Nobody can answer: refuse immediately so the turn can finish.
                    child.respond(id, headless_answer(&method));
                    continue;
                }
                // Agent->client interaction is user-visible: no replay after this.
                gate.state.lock().committed = true;
                let Some(router) = router.upgrade() else {
                    break;
                };
                params["sessionId"] = json!(sess.id);
                router.send_agent_request(&sess, &child, id, &method, params);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notice_opt_in_lives_and_dies_with_its_connection() {
        let declare = json!({"clientCapabilities": {"session": {"notices": {}}}});
        let undeclare = json!({"clientCapabilities": {"session": {"notices": null}}});
        let alive = |h: &Weak<AtomicBool>| h.upgrade().is_some_and(|f| f.load(Ordering::SeqCst));
        let ctx = ConnCtx::connection("ws", CallerIdentity::default());
        let h = ctx.notices.handle();
        assert!(!alive(&h));
        note_client_notices(&ctx, &declare);
        assert!(alive(&h));
        note_client_notices(&ctx, &undeclare);
        assert!(!alive(&h));
        // An `initialize` that runs after the connection closed (its task
        // still holds a clone) sets only that connection's own flag, which
        // goes with the last clone: nothing outlives it.
        let late = ctx.clone();
        drop(ctx);
        note_client_notices(&late, &declare);
        assert!(alive(&h));
        drop(late);
        assert!(h.upgrade().is_none());
        // Another connection never shares it.
        let other = ConnCtx::connection("ws", CallerIdentity::default());
        assert!(!alive(&other.notices.handle()));
        // Stateless HTTP requests never take notices, whatever they declare.
        let http = ConnCtx::http(CallerIdentity::default());
        note_client_notices(&http, &declare);
        assert!(http.notices.handle().upgrade().is_none());
    }

    #[test]
    fn logged_notice_text_is_one_plain_line() {
        assert_eq!(
            plain_line("\u{1b}[31mFast\u{1b}[0m mode\nturned\toff\u{7}", 200),
            "Fast mode turned off "
        );
        assert_eq!(plain_line(&"é".repeat(300), 200).chars().count(), 200);
        assert_eq!(plain_line("", 200), "");
    }

    #[test]
    fn logged_notice_text_drops_osc_and_other_control_strings() {
        // OSC payloads (a window title, an OSC 8 hyperlink target) go with
        // their introducer, whether BEL, ST or the end of text ends them.
        assert_eq!(plain_line("a\u{1b}]0;title\u{7}b", 200), "ab");
        assert_eq!(
            plain_line(
                "\u{1b}]8;;https://x.test\u{1b}\\link\u{1b}]8;;\u{1b}\\ off",
                200
            ),
            "link off"
        );
        assert_eq!(plain_line("a\u{1b}]x", 200), "a");
        assert_eq!(plain_line("a\u{9d}0;t\u{9c}b", 200), "ab");
        assert_eq!(plain_line("a\u{1b}Pq#0\u{1b}\\b", 200), "ab");
        assert_eq!(plain_line("a\u{9b}31mb", 200), "ab");
        // Any other escape drops one character, as before.
        assert_eq!(plain_line("a\u{1b}=b", 200), "ab");
    }

    #[test]
    fn logged_notice_text_keeps_text_after_a_stray_8_bit_introducer() {
        // No terminator after it: a plain control (a space), never the
        // rest of the line.
        for c in ['\u{90}', '\u{98}', '\u{9d}', '\u{9e}', '\u{9f}'] {
            assert_eq!(
                plain_line(&format!("Fast{c}mode off"), 200),
                "Fast mode off",
                "{c:?}"
            );
        }
        // A terminator before it does not count.
        assert_eq!(plain_line("a\u{7}b\u{9d}c d", 200), "a b c d");
        // An 8-bit CSI with no well-formed sequence after it.
        assert_eq!(plain_line("a\u{9b}\u{e9}t\u{e9}", 200), "a \u{e9}t\u{e9}");
        assert_eq!(plain_line("a\u{9b}12", 200), "a 12");
        assert_eq!(plain_line("a\u{9b}", 200), "a ");
        // Terminated, the 8-bit forms are still dropped whole.
        assert_eq!(plain_line("a\u{9d}0;t\u{7}b", 200), "ab");
        assert_eq!(plain_line("a\u{9b}1;31mb", 200), "ab");
        // A 7-bit CSI that is not well-formed drops its `ESC [` alone.
        assert_eq!(plain_line("a\u{1b}[\u{e9}t\u{e9}", 200), "a\u{e9}t\u{e9}");
        // The space stands for one character of the bound.
        assert_eq!(plain_line("\u{9d}abc", 2), " a");
    }

    #[test]
    fn logged_notice_control_strings_end_at_can_sub_and_any_escape() {
        for end in ['\u{18}', '\u{1a}'] {
            assert_eq!(plain_line(&format!("a\u{1b}]0;t{end}b"), 200), "ab");
            assert_eq!(plain_line(&format!("a\u{9d}0;t{end}b"), 200), "ab");
            assert_eq!(plain_line(&format!("a\u{1b}P1{end}b"), 200), "ab");
        }
        // Any other ESC ends the string and starts the next sequence.
        assert_eq!(plain_line("a\u{1b}]0;t\u{1b}[31mb", 200), "ab");
        assert_eq!(plain_line("a\u{9d}t\u{1b}[1mb c", 200), "ab c");
        assert_eq!(plain_line("a\u{1b}]0;t\u{1b}=b c", 200), "ab c");
        assert_eq!(plain_line("a\u{1b}_x\u{1b}]0;y\u{7}b", 200), "ab");
    }

    #[test]
    fn logged_notice_text_turns_unicode_line_breaks_into_spaces() {
        assert_eq!(
            plain_line("Fast\u{2028}mode\u{2029}off\u{85}now", 200),
            "Fast mode off now"
        );
    }

    #[test]
    fn logged_notice_text_drops_bidi_controls() {
        assert_eq!(
            plain_line(
                "Fast \u{202e}ffo\u{202c} mode\u{2066}x\u{2069}\u{200f}\u{61c}",
                200
            ),
            "Fast ffo modex"
        );
        for c in [
            '\u{202a}', '\u{202b}', '\u{202d}', '\u{2067}', '\u{2068}', '\u{200e}',
        ] {
            assert_eq!(plain_line(&format!("a{c}b"), 200), "ab", "{:?}", c);
        }
        // Dropped characters do not count toward the bound.
        assert_eq!(plain_line(&"\u{202e}a".repeat(10), 5), "aaaaa");
    }

    /// An interactive session owned by `owner`, with `sink` attached.
    fn session_owned_by(owner: &ConnCtx, sink: Option<ClientSink>) -> RoutedSession {
        RoutedSession {
            id: "pr-test".into(),
            model: "m".into(),
            requested_model: "m".into(),
            cwd: String::new(),
            mcp_servers: Value::Null,
            session_key: None,
            pinned: false,
            dynamic_route: false,
            harness_rejections: AtomicUsize::new(0),
            candidates: Mutex::new(VecDeque::new()),
            binding: tokio::sync::Mutex::new(None),
            current: Mutex::new(None),
            served_by: Mutex::new(None),
            outbox: Mutex::new(Outbox::new(sink, Limits::default().backlog)),
            last_used: Mutex::new(Instant::now()),
            last_error: Mutex::new(None),
            owner_conn: Mutex::new(owner.conn_id.clone()),
            owner_notices: Mutex::new(owner.notices.handle()),
            owner_key: None,
            headless: false,
            speed: None,
            effort: None,
            rules: None,
            speed_used: Mutex::new(None),
            history: Mutex::new(Vec::new()),
            turn_text: Mutex::new(String::new()),
            turn: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            scratch: None,
        }
    }

    fn conn(declares_notices: bool) -> ConnCtx {
        let ctx = ConnCtx::connection("ws", CallerIdentity::default());
        note_client_notices(
            &ctx,
            &json!({"clientCapabilities": {"session":
                {"notices": if declares_notices { json!({}) } else { Value::Null }}}}),
        );
        ctx
    }

    fn update(kind: &str) -> Value {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "pr-test",
            "update": {"sessionUpdate": kind, "title": "Fast mode turned off"}}})
    }

    fn emit(s: &RoutedSession, kind: &str) {
        s.emit("session/update", update(kind)["params"].take());
    }

    fn notice(s: &RoutedSession) {
        s.emit_notice("session/update", &update("notice")["params"]);
    }

    fn drain(rx: &mut ClientQueue) -> Vec<String> {
        std::iter::from_fn(|| rx.try_recv())
            .map(|m| {
                m["params"]["update"]["sessionUpdate"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn a_detached_sessions_notice_never_reaches_the_connection_that_reattaches() {
        // The declared owner's writer died before its reader noticed: the
        // sink is gone but the connection (and its opt-in) still lives.
        let a = conn(true);
        let (tx, rx) = outbound::channel(Transport::Ws, Limits::default());
        let s = session_owned_by(&a, Some(tx));
        drop(rx);
        assert!(s.takes_notices());
        notice(&s);
        emit(&s, "agent_message_chunk");
        assert_eq!(s.outbox.lock().backlog.len(), 1, "only the chunk waits");
        // An undeclared connection's `session/prompt` takes it over: the
        // backlog reaches it, the notice never does.
        let b = conn(false);
        let (tx, mut rx) = outbound::channel(Transport::Ws, Limits::default());
        s.reattach(&AgentRequests::default(), tx, &b);
        assert_eq!(drain(&mut rx), ["agent_message_chunk"]);
        assert_eq!(*s.owner_conn.lock(), b.conn_id);
        // Nor would a declared one get it replayed.
        let (tx, rx) = outbound::channel(Transport::Ws, Limits::default());
        let s = session_owned_by(&a, Some(tx));
        drop(rx);
        notice(&s);
        let c = conn(true);
        let (tx, mut rx) = outbound::channel(Transport::Ws, Limits::default());
        s.reattach(&AgentRequests::default(), tx, &c);
        assert!(drain(&mut rx).is_empty());
        drop(a);
    }

    #[test]
    fn a_reattached_session_decides_notices_on_the_new_owners_opt_in() {
        // Declared old owner, undeclared new one: no notice.
        let a = conn(true);
        let (tx, rx) = outbound::channel(Transport::Ws, Limits::default());
        let s = session_owned_by(&a, Some(tx));
        drop(rx);
        let b = conn(false);
        let (tx, mut rx) = outbound::channel(Transport::Ws, Limits::default());
        s.reattach(&AgentRequests::default(), tx, &b);
        assert!(!s.takes_notices());
        notice(&s);
        emit(&s, "agent_message_chunk");
        assert_eq!(drain(&mut rx), ["agent_message_chunk"]);
        // Undeclared old owner, declared new one: the notice goes through.
        let (tx, rx) = outbound::channel(Transport::Ws, Limits::default());
        let s = session_owned_by(&b, Some(tx));
        drop(rx);
        notice(&s);
        let (tx, mut rx) = outbound::channel(Transport::Ws, Limits::default());
        s.reattach(&AgentRequests::default(), tx, &a);
        assert!(s.takes_notices());
        notice(&s);
        assert_eq!(drain(&mut rx), ["notice"]);
        // With no live sink, a notice is dropped, never backlogged.
        drop(rx);
        notice(&s);
        assert!(s.outbox.lock().sink.is_none());
        assert!(s.outbox.lock().backlog.is_empty());
    }

    /// Numbered updates, each of the same size.
    fn numbered(s: &RoutedSession, range: std::ops::Range<usize>) {
        for n in range {
            s.emit("session/update", json!({"n": format!("{n:03}")}));
        }
    }

    fn numbers(rx: &mut ClientQueue) -> Vec<usize> {
        std::iter::from_fn(|| rx.try_recv())
            .map(|m| m["params"]["n"].as_str().unwrap().parse().unwrap())
            .collect()
    }

    /// Room for `queue` waiting updates, and `backlog` with no client.
    fn room_for(queue: usize, backlog: usize) -> Limits {
        let one = json!({"n": "000"});
        let cost = Outgoing::call(None, "session/update", &one, Tag::Plain).cost();
        Limits {
            queue: queue * cost,
            backlog: backlog * cost,
        }
    }

    fn detached_session(limits: Limits) -> RoutedSession {
        let s = session_owned_by(&conn(false), None);
        *s.outbox.lock() = Outbox::new(None, limits.backlog);
        s
    }

    #[test]
    fn a_replay_larger_than_the_queue_limit_does_not_cut_the_client() {
        for transport in [Transport::Sse, Transport::Ws] {
            let limits = room_for(3, 10);
            let s = detached_session(limits);
            numbered(&s, 0..9);
            let (tx, mut rx) = outbound::channel(transport, limits);
            assert!(s.reattach(&AgentRequests::default(), tx, &conn(false)));
            numbered(&s, 9..10);
            assert!(s.is_attached());
            assert_eq!(numbers(&mut rx), (0..10).collect::<Vec<_>>());
        }
    }

    #[test]
    fn a_client_that_stalls_again_after_a_replay_is_cut_again() {
        let limits = room_for(3, 10);
        let none = AgentRequests::default();
        // An event stream: everything it left goes back, up to the backlog.
        let s = detached_session(limits);
        numbered(&s, 0..9);
        let (tx, mut stalled) = outbound::channel(Transport::Sse, limits);
        s.reattach(&none, tx, &conn(false));
        assert_eq!(stalled.try_recv().unwrap()["params"]["n"], "000");
        numbered(&s, 9..13);
        assert!(!s.is_attached());
        assert!(stalled.try_recv().is_none());
        numbered(&s, 13..15);
        assert_eq!(s.outbox.lock().dropped, 4);
        let (tx, mut rx) = outbound::channel(Transport::Sse, limits);
        s.reattach(&none, tx, &conn(false));
        assert_eq!(s.outbox.lock().dropped, 0);
        assert_eq!(numbers(&mut rx), (5..15).collect::<Vec<_>>());
        // A connection: it ends, and the session stays with it to be closed.
        let s = detached_session(limits);
        numbered(&s, 0..9);
        let (tx, mut rx) = outbound::channel(Transport::Ws, limits);
        s.reattach(&none, tx.clone(), &conn(false));
        numbered(&s, 9..14);
        assert!(tx.cut_bytes().is_some());
        assert!(rx.try_recv().is_none());
        assert!(s.outbox.lock().sink.is_some());
        assert!(s.outbox.lock().backlog.is_empty());
        // Nobody takes it over meanwhile: its updates are gone.
        let (tx, _rx) = outbound::channel(Transport::Sse, limits);
        assert!(!s.reattach(&none, tx, &conn(false)));
    }

    #[test]
    fn a_stalled_connection_replayed_to_from_many_sessions_is_cut() {
        let limits = room_for(3, 10);
        let ctx = conn(false);
        let (tx, _rx) = outbound::channel(Transport::Ws, limits);
        let taken = (0..9)
            .take_while(|_| {
                let s = detached_session(limits);
                numbered(&s, 0..4);
                s.reattach(&AgentRequests::default(), tx.clone(), &ctx) && !tx.is_ended()
            })
            .count();
        // 12 waiting, two of them past the exemption; 16 are too many.
        assert_eq!(taken, 3);
        assert!(tx.cut_bytes().is_some());
    }

    #[test]
    fn a_stalled_event_stream_is_detached_and_loses_nothing() {
        for ends in ["cut", "drops", "replaced"] {
            let limits = room_for(if ends == "cut" { 5 } else { 100 }, 100);
            let none = AgentRequests::default();
            let (tx, mut old) = outbound::channel(Transport::Sse, limits);
            // Its connection lives on, and takes notices.
            let owner = conn(true);
            let s = session_owned_by(&owner, Some(tx));
            numbered(&s, 0..2);
            assert_eq!(old.try_recv().unwrap()["params"]["n"], "000");
            // Read by nobody from here on. A notice is not kept.
            s.emit_notice("session/update", &json!({"n": "999"}));
            numbered(&s, 2..8);
            let mut old = Some(old);
            match ends {
                "cut" => assert!(!s.is_attached()),
                "drops" => drop(old.take()),
                _ => assert!(s.is_attached()),
            }
            numbered(&s, 8..9);
            let (tx, mut rx) = outbound::channel(Transport::Sse, limits);
            assert!(s.reattach(&none, tx, &conn(true)));
            numbered(&s, 9..10);
            assert_eq!(numbers(&mut rx), (1..10).collect::<Vec<_>>(), "{ends}");
            assert!(old.is_none_or(|mut q| q.try_recv().is_none()), "{ends}");
        }
    }

    #[test]
    fn a_client_that_is_gone_takes_no_session_from_another() {
        let limits = room_for(3, 10);
        let none = AgentRequests::default();
        let (tx, mut rx) = outbound::channel(Transport::Sse, limits);
        let owner = conn(false);
        let s = session_owned_by(&owner, Some(tx));
        numbered(&s, 0..2);
        let (gone, unread) = outbound::channel(Transport::Ws, limits);
        drop(unread);
        assert!(!s.reattach(&none, gone, &conn(false)));
        assert_eq!(*s.owner_conn.lock(), owner.conn_id);
        numbered(&s, 2..3);
        assert_eq!(numbers(&mut rx), [0, 1, 2]);
        // One its own replay cuts off gets the session closed with it.
        let (busy, _unread) = outbound::channel(Transport::Ws, limits);
        for _ in 0..3 {
            let other = detached_session(limits);
            numbered(&other, 0..4);
            assert!(other.reattach(&none, busy.clone(), &conn(false)));
        }
        numbered(&s, 3..7);
        assert!(!s.is_attached());
        assert!(!s.reattach(&none, busy.clone(), &conn(false)));
        assert!(s.is_closing());
    }

    #[test]
    fn a_refused_replay_adds_nothing_to_the_backlog() {
        let mut ob = Outbox::new(None, usize::MAX);
        ob.keep(Outgoing::text(&json!({"n": 1}), Tag::Plain));
        ob.keep(Outgoing::text(&json!({"n": 2}), Tag::Request(7)));
        let before = ob.backlog_bytes;
        let (gone, unread) = outbound::channel(Transport::Sse, Limits::default());
        drop(unread);
        let pending = vec![
            (3, "other".to_string().into()),
            (7, "same".to_string().into()),
        ];
        ob.attach(&gone, pending);
        assert!(ob.sink.is_none());
        assert_eq!((ob.backlog.len(), ob.backlog_bytes), (2, before));
    }

    #[test]
    fn a_session_is_either_abandoned_or_taken_back() {
        let none = AgentRequests::default();
        let limits = room_for(3, 10);
        let idle = Duration::from_secs(60);
        let s = detached_session(limits);
        let later = || Instant::now() + idle * 2;
        // Taken back first: it stays, however idle it was.
        let (tx, rx) = outbound::channel(Transport::Sse, limits);
        assert!(s.reattach(&none, tx, &conn(false)));
        assert!(!s.abandon(&none, later(), idle, ANSWER_WAIT));
        // Abandoned first: no client gets it back.
        drop(rx);
        assert!(!s.abandon(&none, Instant::now(), idle, ANSWER_WAIT));
        assert!(s.abandon(&none, later(), idle, ANSWER_WAIT));
        let (tx, _rx) = outbound::channel(Transport::Sse, limits);
        assert!(!s.reattach(&none, tx, &conn(false)));
    }

    /// `abandon` reads when the session was last used while it holds the
    /// binding: read before, a prompt ending in between would go unnoticed.
    #[test]
    fn a_prune_takes_the_binding_before_it_reads_the_last_use() {
        let none = AgentRequests::default();
        let s = detached_session(room_for(3, 10));
        let idle = Duration::from_secs(60);
        let deadline = Instant::now() + Duration::from_secs(60);
        // How far the other thread got cannot be seen without taking the
        // binding from it, so a look that came too early is repeated, later.
        let held = (0..12).any(|attempt| {
            let last_used = s.last_used.lock();
            std::thread::scope(|scope| {
                scope.spawn(|| s.abandon(&none, Instant::now() + idle * 2, idle, ANSWER_WAIT));
                // It holds the outbox from its start to its end, and cannot
                // end without `last_used`. (No assertion before `last_used`
                // is free: the scope would wait for the thread forever.)
                let deciding = holds_outbox(&s, deadline);
                std::thread::sleep(Duration::from_millis(1 << attempt));
                let held = deciding && s.binding.try_lock().is_err();
                drop(last_used);
                held
            })
        });
        assert!(held, "waits for the last use without the binding");
    }

    /// Wait until another thread holds the outbox of `s`; `false` if none did
    /// by `deadline`.
    fn holds_outbox(s: &RoutedSession, deadline: Instant) -> bool {
        while s.outbox.try_lock().is_some() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::yield_now();
        }
        true
    }

    /// A session of `router` without a client, whose next bind waits for an
    /// hour.
    fn session_that_never_binds(router: &AcpRouter) -> Arc<RoutedSession> {
        let s = detached_session(room_for(3, 10));
        s.candidates.lock().push_back(Candidate {
            account_id: "a1".into(),
            provider: SubscriptionProvider::ClaudeCode,
            wait_ms: Some(3_600_000),
            remaining_pct: 100.0,
            hint_weight: 0.0,
            reason: String::new(),
        });
        let s = Arc::new(s);
        router.sessions.lock().insert(s.id.clone(), s.clone());
        s
    }

    /// Notes when its session was last used as it is woken.
    struct NotesLastUse {
        session: Arc<RoutedSession>,
        noted: Mutex<Option<Instant>>,
    }

    impl std::task::Wake for NotesLastUse {
        fn wake(self: Arc<Self>) {
            *self.noted.lock() = Some(*self.session.last_used.lock());
        }
    }

    /// A dropped prompt marks its session as used before it frees the
    /// binding: a prune that finds the binding free sees it.
    #[tokio::test]
    async fn a_dropped_prompt_marks_its_session_used_before_it_frees_the_binding() {
        let dir = tempfile::tempdir().unwrap();
        let router = router_in(dir.path());
        let s = session_that_never_binds(&router);
        let mut prompt = Box::pin(router.prompt_session(&s, Vec::new()));
        assert!(futures::poll!(prompt.as_mut()).is_pending());
        // The next in line for the binding is woken as it becomes free.
        let next = Arc::new(NotesLastUse {
            session: s.clone(),
            noted: Mutex::new(None),
        });
        let waker = std::task::Waker::from(next.clone());
        let mut binding = std::pin::pin!(s.binding.lock());
        let mut cx = Context::from_waker(&waker);
        assert!(binding.as_mut().poll(&mut cx).is_pending());
        std::thread::sleep(Duration::from_millis(2));
        let dropped = Instant::now();
        assert!(next.noted.lock().is_none());
        drop(prompt);
        let noted = next.noted.lock().expect("the binding is free");
        assert!(noted >= dropped, "freed, but not marked");
    }

    #[test]
    fn a_session_is_idle_from_when_it_opened() {
        let s = detached_session(room_for(3, 10));
        std::thread::sleep(Duration::from_millis(2));
        let opened = Instant::now();
        s.opened();
        assert!(s.outbox.lock().detached_since().unwrap() >= opened);
        assert!(*s.last_used.lock() >= opened);
        // A client that was there from the start still is.
        let (tx, _rx) = outbound::channel(Transport::Ws, Limits::default());
        let s = session_owned_by(&conn(false), Some(tx));
        s.opened();
        assert!(s.is_attached());
    }

    /// A question that a prompt left open as its caller hung up counts as the
    /// current turn's until the next prompt starts. A prune that finds the
    /// binding taken by that prompt just before may still close the session
    /// over it: then the prompt must not start.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_prompt_never_starts_on_a_session_a_prune_is_closing() {
        let dir = tempfile::tempdir().unwrap();
        let router = router_in(dir.path());
        let args = ["-c".into(), "cat >/dev/null".into()];
        let provider = SubscriptionProvider::ClaudeCode;
        let child =
            Arc::new(AcpChild::spawn("a1", provider, dir.path(), "/bin/sh", &args).unwrap());
        let s = session_that_never_binds(&router);
        let method = methods::REQUEST_PERMISSION;
        router.send_agent_request(&s, &child, RequestId::Num(1), method, json!({}));
        let turn = s.turn.load(Ordering::SeqCst);
        let idle = Duration::from_secs(60);
        let later = Instant::now() + ANSWER_WAIT * 2;
        let deadline = Instant::now() + Duration::from_secs(60);
        let runtime = tokio::runtime::Handle::current();

        // Held for the prompt, which is to have it as the prune looks.
        let binding = s.binding.try_lock().unwrap();
        // Holds the prune up in the middle of its decision.
        let requests = router.agent_requests.0.lock();
        let (pruned_tx, pruned_rx) = std::sync::mpsc::channel();
        let (deciding, pruned, refused) = std::thread::scope(|scope| {
            let prune = scope.spawn(|| s.abandon(&router.agent_requests, later, idle, ANSWER_WAIT));
            let deciding = holds_outbox(&s, deadline);
            std::thread::sleep(Duration::from_millis(20));
            drop(binding);
            let (router, s, runtime) = (&router, &s, &runtime);
            let prompt = scope.spawn(move || {
                let _runtime = runtime.enter();
                let mut prompt = std::pin::pin!(router.prompt_session(s, Vec::new()));
                let mut cx = Context::from_waker(std::task::Waker::noop());
                let mut refused = || match prompt.as_mut().poll(&mut cx) {
                    Poll::Ready(r) => Some(r.unwrap_err()),
                    Poll::Pending => None,
                };
                // A prune that was slow to try the binding holds it now: the
                // prompt gets it once the prune has ended.
                refused().or_else(|| {
                    let _ = pruned_rx.recv();
                    refused()
                })
            });
            // One that does not wait for the prune is done well before.
            for _ in 0..50 {
                if prompt.is_finished() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            drop(requests);
            let pruned = prune.join();
            // A prompt refused at once is not there to hear it.
            let _ = pruned_tx.send(());
            (deciding, pruned.unwrap(), prompt.join().unwrap())
        });
        assert!(deciding, "decides without the outbox");
        assert!(pruned, "the question is old, and nothing was used since");
        let unknown = AcpError::SessionNotFound(s.id.clone()).to_rpc();
        let refused = refused.expect("it started");
        assert_eq!(
            (refused.code, refused.message),
            (unknown.code, unknown.message)
        );
        assert_eq!(s.turn.load(Ordering::SeqCst), turn);
    }

    /// A session closed while its bind waits on a locked account does not go on
    /// to start that account's harness.
    #[tokio::test]
    async fn a_session_closed_during_a_wait_starts_no_harness() {
        let dir = tempfile::tempdir().unwrap();
        let config = pill_router_core::RouterConfig::parse(
            r#"
            [harness.binaries.claude_code]
            path = "/nonexistent/acp-harness"
            [[accounts]]
            id = "a1"
            provider = "claude_code"
            "#,
        );
        let router = router_with(config.unwrap(), dir.path());
        for close in [false, true] {
            let s = session_that_never_binds(&router);
            s.candidates.lock()[0].wait_ms = Some(20);
            let mut prompt = Box::pin(router.prompt_session(&s, Vec::new()));
            assert!(futures::poll!(prompt.as_mut()).is_pending());
            if close {
                assert!(router.close_session(&s.id));
            }
            let e = prompt.await.unwrap_err();
            let unknown = AcpError::SessionNotFound(s.id.clone()).to_rpc();
            assert_eq!(e.message == unknown.message, close, "{e:?}");
            // The start that failed for want of a binary is the open one's.
            assert_eq!(router.db.recent_errors(10).unwrap().len(), 1);
        }
    }

    /// An account that left the config between a request's plan and its bind.
    #[tokio::test]
    async fn a_bind_of_an_account_already_removed_blames_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let router = router_in(dir.path());
        for pinned in [false, true] {
            let mut s = detached_session(room_for(3, 10));
            s.pinned = pinned;
            s.candidates
                .lock()
                .push_back(session_that_never_binds(&router).candidates.lock()[0].clone());
            s.candidates.lock()[0].wait_ms = None;
            let Err(e) = router.bind_next(&Arc::new(s)).await else {
                panic!("bound");
            };
            if pinned {
                assert!(matches!(e, AcpError::AccountRemoved { .. }), "{e:?}");
            } else {
                assert!(matches!(e, AcpError::NoCapacity(_)), "{e:?}");
            }
            assert!(router.db.recent_errors(10).unwrap().is_empty());
        }
    }

    /// A router without accounts that keeps its files in `dir`.
    fn router_in(dir: &std::path::Path) -> Arc<AcpRouter> {
        router_with(pill_router_core::RouterConfig::default(), dir)
    }

    fn router_with(
        config: pill_router_core::RouterConfig,
        dir: &std::path::Path,
    ) -> Arc<AcpRouter> {
        use pill_router_core::{MasterKey, Vault};
        let config = ConfigStore::new(config, None).unwrap();
        let db = Database::open_in_memory().unwrap();
        let harness = Arc::new(HarnessManager::new(
            config.clone(),
            db.clone(),
            Arc::new(Vault::new(MasterKey::generate())),
            dir,
        ));
        let pool = Arc::new(ModelPoolRouter::new(pill_router_core::system_clock()));
        AcpRouter::new(config, pool, db, harness)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_question_asked_as_its_session_closes_is_cancelled() {
        use pill_router_core::SubscriptionProvider;
        let dir = tempfile::tempdir().unwrap();
        let router = router_in(dir.path());
        // Writes down what it is told.
        let said = dir.path().join("said");
        let args = [
            "-c".into(),
            "cat > \"$0\"".into(),
            said.display().to_string(),
        ];
        let provider = SubscriptionProvider::ClaudeCode;
        let child =
            Arc::new(AcpChild::spawn("a1", provider, dir.path(), "/bin/sh", &args).unwrap());
        let ask = |s: &Arc<RoutedSession>, id| {
            let method = methods::REQUEST_PERMISSION;
            router.send_agent_request(s, &child, RequestId::Num(id), method, json!({}));
        };
        let s = Arc::new(detached_session(room_for(3, 10)));
        ask(&s, 1);
        assert_eq!(router.pending_agent_requests(), 1);
        // The session was closed, and its questions cancelled, since the
        // harness sent this one.
        router.agent_requests.purge(&s.id);
        s.closed.store(true, Ordering::SeqCst);
        ask(&s, 2);
        assert_eq!(router.pending_agent_requests(), 0);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let answers = std::fs::read_to_string(&said).unwrap_or_default();
            if answers.lines().count() == 2 {
                assert!(
                    answers.lines().all(|l| l.contains("cancelled")),
                    "{answers}"
                );
                break;
            }
            assert!(Instant::now() < deadline, "not answered: {answers}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn nothing_follows_the_end_of_a_one_shot_prompt() {
        let (tx, updates) = outbound::channel(Transport::Bridge, Limits::default());
        let (end_tx, end_rx) = oneshot::channel();
        let mut events = PromptEvents {
            updates,
            end: End::Awaited(end_rx),
        };
        tx.push(Outgoing::parsed(json!(1))).unwrap();
        end_tx.send(PromptEvent::CallerStalled).unwrap();
        assert_eq!(events.recv().await, Some(PromptEvent::Update(json!(1))));
        assert_eq!(events.recv().await, Some(PromptEvent::CallerStalled));
        tx.push(Outgoing::parsed(json!(2))).unwrap();
        assert_eq!(events.recv().await, None);
    }

    #[test]
    fn a_turn_that_lost_updates_did_not_succeed() {
        let end = |r: Result<Value, RpcError>, cut| {
            let provider = Some(SubscriptionProvider::ClaudeCode);
            TurnResult::Ended(r).end(cut, "a1".into(), provider, |e| e.lock_kind())
        };
        let ok = || Ok(json!({"stopReason": "end_turn"}));
        assert_eq!(
            end(ok(), false),
            PromptEvent::Done {
                stop_reason: "end_turn".into(),
                account_id: "a1".into(),
                usage: None,
            }
        );
        assert_eq!(end(ok(), true), PromptEvent::CallerStalled);
        // The harness's own failure stays one.
        for cut in [false, true] {
            assert!(matches!(
                end(Err(quota_rpc("usage limit", LockKind::Hard, None)), cut),
                PromptEvent::Error { quota: true, .. }
            ));
        }
    }

    /// A `session/new` result listing legacy modes, none of them current.
    fn legacy_modes(ids: &[&str]) -> Value {
        json!({"sessionId": "s", "modes": {"currentModeId": "x", "availableModes":
            ids.iter().map(|id| json!({"id": id, "name": id})).collect::<Vec<_>>()}})
    }

    /// The same modes as a `configOptions` mode option.
    fn mode_option(ids: &[&str], current: &str) -> Value {
        json!({"sessionId": "s", "configOptions": [{"id": "mode", "name": "Mode",
            "category": "mode", "type": "select", "currentValue": current, "options":
            ids.iter().map(|id| json!({"value": id, "name": id})).collect::<Vec<_>>()}]})
    }

    #[test]
    fn headless_mode_is_the_providers_first_advertised_one() {
        use SubscriptionProvider::{Antigravity, ClaudeCode, Codex, Muse};
        const CLAUDE: &[&str] = &["auto", "default", "acceptEdits", "plan"];
        for (provider, offered, want) in [
            // Claude Code answers as another model in planning mode.
            (ClaudeCode, CLAUDE, Some("default")),
            (ClaudeCode, &["plan", "read-only"], Some("read-only")),
            (ClaudeCode, &["auto", "plan"], Some("plan")),
            (ClaudeCode, &["auto"], None),
            (
                Codex,
                &["read-only", "auto", "full-access"],
                Some("read-only"),
            ),
            (Codex, &["default", "read-only"], Some("read-only")),
            (
                Antigravity,
                &["default", "auto_edit", "yolo"],
                Some("default"),
            ),
            (Antigravity, &["default", "plan"], Some("plan")),
            (Antigravity, &["yolo"], None),
            (Muse, &["default", "plan"], Some("plan")),
        ] {
            let what = format!("{provider:?} {offered:?}");
            let legacy = headless_mode_select(provider, &legacy_modes(offered));
            assert_eq!(legacy, want.map(HeadlessModeSelect::SetMode), "{what}");
            let option = headless_mode_select(provider, &mode_option(offered, "x"));
            let set = |value| HeadlessModeSelect::SetConfigOption {
                config_id: "mode".into(),
                value,
            };
            assert_eq!(option, want.map(set), "{what}");
            assert_eq!(headless_mode(provider, &legacy_modes(offered)), want);
            // Already in the wanted mode: nothing to send.
            if let Some(want) = want {
                let mut current = legacy_modes(offered);
                current["modes"]["currentModeId"] = json!(want);
                assert_eq!(headless_mode_select(provider, &current), None, "{what}");
                let current = mode_option(offered, want);
                assert_eq!(headless_mode_select(provider, &current), None, "{what}");
            }
        }
        for provider in SubscriptionProvider::ALL {
            assert_eq!(headless_mode(provider, &json!({"sessionId": "s"})), None);
        }
    }

    #[test]
    fn headless_mode_option_wins_over_legacy_modes() {
        // codex-acp style: modes and a matching configOptions mode option.
        let mut v = mode_option(&["read-only", "auto", "full-access"], "auto");
        v["modes"] = legacy_modes(&["read-only", "auto", "full-access"])["modes"].take();
        assert_eq!(
            headless_mode_select(SubscriptionProvider::Codex, &v),
            Some(HeadlessModeSelect::SetConfigOption {
                config_id: "mode".into(),
                value: "read-only"
            })
        );
        // Grouped options, matched by category (an id of its own) or id only.
        let grouped = |id: &str, category: Value, current: &str| {
            json!({"sessionId": "s", "configOptions": [{"id": id, "category": category,
                "currentValue": current, "options": [{"group": "g", "name": "G",
                    "options": [{"value": "default"}, {"value": "yolo"}]}]}]})
        };
        let ag = SubscriptionProvider::Antigravity;
        assert_eq!(
            headless_mode_select(ag, &grouped("approval", json!("mode"), "default")),
            None
        );
        assert_eq!(
            headless_mode_select(ag, &grouped("mode", Value::Null, "yolo")),
            Some(HeadlessModeSelect::SetConfigOption {
                config_id: "mode".into(),
                value: "default"
            })
        );
    }

    #[test]
    fn model_is_selected_through_config_options_when_advertised() {
        let v = |current: &str| {
            json!({"sessionId": "s", "configOptions": [
                {"id": "mode", "category": "mode", "currentValue": "auto", "options": []},
                {"id": "model-pick", "category": "model", "currentValue": current,
                 "options": [{"value": "m1"}, {"value": "m2"}]}]})
        };
        assert_eq!(
            model_select(&v("m1"), "m2"),
            ModelSelect::ConfigOption {
                config_id: "model-pick".into()
            }
        );
        assert_eq!(model_select(&v("m2"), "m2"), ModelSelect::AlreadySet);
        // Not among the advertised values (an alias, an unlisted id): the
        // option id is kept for the no-`session/set_model` fallback.
        assert_eq!(
            model_select(&v("m1"), "opus"),
            ModelSelect::SetModel {
                fallback_config_id: Some("model-pick".into())
            }
        );
        let by_id = json!({"sessionId": "s", "configOptions": [{"id": "model",
            "currentValue": "x", "options": [{"group": "g", "options": [{"value": "y"}]}]}]});
        assert_eq!(
            model_select(&by_id, "y"),
            ModelSelect::ConfigOption {
                config_id: "model".into()
            }
        );
        let no_values =
            json!({"sessionId": "s", "configOptions": [{"id": "model", "currentValue": "x"}]});
        assert_eq!(
            model_select(&no_values, "y"),
            ModelSelect::SetModel {
                fallback_config_id: Some("model".into())
            }
        );
        assert_eq!(model_select(&no_values, "x"), ModelSelect::AlreadySet);
        let none = ModelSelect::SetModel {
            fallback_config_id: None,
        };
        assert_eq!(model_select(&json!({"sessionId": "s"}), "m2"), none);
        assert_eq!(
            model_select(&json!({"sessionId": "s", "configOptions": []}), "m2"),
            none
        );
        // A model option without an id cannot be set by option.
        let no_id = json!({"sessionId": "s", "configOptions": [{"category": "model",
            "currentValue": "x", "options": [{"value": "x"}]}]});
        assert_eq!(model_select(&no_id, "y"), none);
    }

    #[test]
    fn unlisted_claude_model_keeps_the_option_for_fallback() {
        // claude-agent-acp advertises short aliases but accepts full ids.
        let created = json!({"sessionId": "s", "configOptions": [{"id": "model",
            "category": "model", "currentValue": "default",
            "options": [{"value": "default"}, {"value": "haiku"},
                        {"value": "sonnet"}, {"value": "opus"}]}]});
        assert_eq!(
            model_select(&created, "claude-haiku-5-5"),
            ModelSelect::SetModel {
                fallback_config_id: Some("model".into())
            }
        );
    }
}
