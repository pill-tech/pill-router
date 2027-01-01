//! The failover engine: plan -> attempt each target -> pre-commit peek ->
//! commit (passthrough or translate) with exact usage tracking.

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Timelike, Utc};
use futures::StreamExt;
use futures::stream::BoxStream;
use http_body_util::{BodyExt, Full};
use pill_router_core::catalog::{DiscoveredSourceKind, RouteSource};
use pill_router_core::config::{ApiProviderConfig, Pricing};
use pill_router_core::netguard::{Destination, error_text};
use pill_router_core::quota::{
    DISABLED, SCOPED_FALLBACK_GENERAL_FULL_PCT, scoped_weekly_matches_model,
};
use pill_router_core::routing::{
    AffinityDecision, LockKind, MODEL_UNSUPPORTED, PlannedTierKind, RetryAt, RetryFloor,
    RouteError, RoutePlan, SessionGuard, SessionKey, TierTarget, UNKNOWN_TARGET, account_key,
    account_model_key, api_key, api_model_key, is_harness_rejection_reason, session_hash,
};
use pill_router_core::shutdown::{SHUTDOWN_CUT_KIND, SHUTDOWN_CUT_MSG};
use pill_router_core::signatures::{SignatureNamespace, ThoughtSignatureStore, signature_key};
use pill_router_core::usage::{ErrorEvent, ErrorProvenance, UsageRecord, plausible_count};
use pill_router_core::{
    AccountConfig, ApiDialect, CallerIdentity, ErrorCaller, OAuthCredential, RouterConfig,
    SecretString, SubscriptionProvider,
};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::backend::{CanonicalStream, ExecContext, ExecError, SpeedSlot};
use crate::canonical::{
    CanonicalRequest, ContentPart, ErrorKind, StreamEvent, Usage, classify_credit_body,
    credit_affordable_tokens, extract_error_message, is_explicit_credit_error,
};
use crate::diagnostics::{
    self, CommitDiag, PrefixDiag, PrefixLaneKey, RouteSwitchReason, TransportKind,
};
use crate::dialect::openai_responses::ResponsesCollector;
use crate::dialect::{self, Decoder, MediaShape, gemini};
use crate::inflight::{RequestEntry, RequestGuard, Transport};
use crate::media;
use crate::oauth::{
    CODEX_TURN_STATE_HEADER, CodexClientHeaders, CodexRoute, UnifiedRateLimit,
    codex_client_headers, codex_session_headers, codex_turn_identity_headers,
    infer_scoped_weekly_rejection, is_anthropic_terse_oauth_429, mark_scoped_weekly_exhausted,
    normalize_oauth_body, oauth_dialect, oauth_target, parse_codex_headers, parse_unified_headers,
    valid_turn_state,
};
use crate::pool::{
    Admission, CREDIT_EXHAUSTED_BASE_COOLDOWN_SECS, CREDIT_EXHAUSTED_MAX_COOLDOWN_SECS,
    CREDIT_EXHAUSTED_MIN_COOLDOWN_SECS, CallerRefusal, CreditWarningKind, InFlightGuard,
    SkipReason, cut_credit_message, redact_credentials_keeping,
};
use crate::sniff::{BodyKind, sniff_body};
use crate::speed;
use crate::sse::{SseFrame, SseParser};
use crate::state::{AccountLock, ProxyState};
use crate::thinking;
mod grok_direct;

use crate::thinking::{
    SignatureCapture, producing_family, reply_family, sanitize_passthrough_json,
    sanitize_signatures,
};

const MAX_JSON_BODY: usize = 64 * 1024 * 1024;
/// Max bytes buffered in the pre-commit peek window. A stream that has shown
/// no error by then is committed instead of being buffered without bound.
pub const PEEK_MAX_BYTES: usize = 256 * 1024;
/// Max silence between upstream body chunks once a stream is flowing.
pub const STREAM_IDLE_TIMEOUT_SECS: u64 = 300;
/// First-progress budget for harness (ACP) backends without an explicit setting.
const BACKEND_FIRST_PROGRESS_SECS: u64 = 900;
/// Lock for a transient upstream error that names no `Retry-After`. Kept
/// within the default sticky wait budget (`affinity.short_lock_wait_ms`, 8s)
/// so one blip makes pinned sessions wait instead of all moving at once;
/// repeated failures escalate in the router.
pub const DEFAULT_TRANSIENT_LOCK_SECS: i64 = 5;
/// Targets one request may try that answer with an empty completion before it
/// fails fast. An empty completion is usually deterministic for the request
/// (every account answers it the same way), so sweeping the whole pool only
/// stalls the client; the targets themselves stay healthy and unlocked.
pub const MAX_EMPTY_COMPLETION_ATTEMPTS: usize = 2;
/// How soon a subscription account at its concurrent session limit
/// ([`ExecError::Busy`]) counts as able to serve again, for the
/// `Retry-After` of a local `503`. A `/v1` request never waits for a slot
/// (it moves to the next account at once), and a slot frees only when
/// another turn on that account ends, at no known time. The floor only has
/// to stop a client retrying the busy pool within milliseconds: 2 seconds
/// cuts such a loop by orders of magnitude yet stays under the backoff most
/// SDKs use anyway, so a client honouring it loses little when a slot frees
/// sooner.
pub const BUSY_RETRY_FLOOR_SECS: i64 = 2;
/// Most a non-streaming translated reply may hold in memory while the
/// upstream stream is drained and assembled. Past it the request fails with a
/// 502 instead of growing without bound. A translated stream may hold back as
/// much of the reply ([`Source::held_bytes`]); past it the stream ends with an
/// error.
pub const MAX_NON_STREAM_ASSEMBLE_BYTES: usize = 32 * 1024 * 1024;

/// Upstream timing budget for one attempt.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timeouts {
    /// From send until the first user-visible progress (headers, sniff and peek included).
    pub first_progress: std::time::Duration,
    /// Between body chunks.
    pub idle: std::time::Duration,
}

impl Timeouts {
    pub(crate) fn for_secs(timeout_secs: u64) -> Self {
        let t = timeout_secs.max(1);
        Self {
            first_progress: std::time::Duration::from_secs(t),
            idle: std::time::Duration::from_secs(t.min(STREAM_IDLE_TIMEOUT_SECS)),
        }
    }
}

/// Shortest first-progress wait the request deadline may cut short and still
/// blame the target (lock, strike, breaker failure), as for its own timeout.
/// A target that only got the request's leftover seconds is not at fault.
pub const DEADLINE_STRIKE_FLOOR_SECS: u64 = 60;

/// When one attempt's first-progress wait ends: `now + budget`, cut to the
/// request-wide deadline when that comes first (`clamped`). Without a
/// request deadline (`server.first_output_deadline_secs = 0`) the attempt
/// keeps its own budget.
pub(crate) fn clamp_deadline(
    now: tokio::time::Instant,
    budget: std::time::Duration,
    request_deadline: Option<tokio::time::Instant>,
) -> (tokio::time::Instant, bool) {
    let own = now + budget;
    match request_deadline {
        Some(d) if d < own => (d, true),
        _ => (own, false),
    }
}

/// The request-wide first-output deadline of a request that entered at
/// `entered` under `server.first_output_deadline_secs = secs`. `0` is off,
/// and so is a deadline too far out to represent (never a panic).
pub(crate) fn request_deadline(
    entered: tokio::time::Instant,
    secs: u64,
) -> Option<tokio::time::Instant> {
    (secs > 0)
        .then(|| entered.checked_add(std::time::Duration::from_secs(secs)))
        .flatten()
}

/// Whether the request deadline `d` has passed (never without one).
pub(crate) fn deadline_passed(d: Option<tokio::time::Instant>) -> bool {
    d.is_some_and(|d| tokio::time::Instant::now() >= d)
}

/// Whether a first-progress timeout the request deadline cut short still
/// counts against the target: only once it waited at least
/// [`DEADLINE_STRIKE_FLOOR_SECS`].
pub(crate) fn deadline_timeout_penalizes(waited: std::time::Duration) -> bool {
    waited >= std::time::Duration::from_secs(DEADLINE_STRIKE_FLOOR_SECS)
}

/// The current attempt's first-progress wait (see [`Engine::attempt_deadline`]).
#[derive(Debug, Clone, Copy)]
struct AttemptClock {
    started: tokio::time::Instant,
    /// The request deadline cut this wait's own budget.
    clamped: bool,
}

/// Data-plane endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endpoint {
    Messages,
    ChatCompletions,
    Responses,
    Compact,
    /// `/v1/alpha/search`: Codex's standalone web search (`web.run`).
    Search,
}

impl Endpoint {
    /// The path clients call it at.
    pub fn path(&self) -> &'static str {
        match self {
            Endpoint::Messages => "/v1/messages",
            Endpoint::ChatCompletions => "/v1/chat/completions",
            Endpoint::Responses => "/v1/responses",
            Endpoint::Compact => "/v1/responses/compact",
            Endpoint::Search => "/v1/alpha/search",
        }
    }

    pub fn client_dialect(&self) -> ApiDialect {
        match self {
            Endpoint::Messages => ApiDialect::AnthropicMessages,
            Endpoint::ChatCompletions => ApiDialect::OpenaiChat,
            Endpoint::Responses | Endpoint::Compact | Endpoint::Search => {
                ApiDialect::OpenaiResponses
            }
        }
    }

    /// A non-streaming OpenAI Responses side endpoint (compaction, web
    /// search): its JSON body goes upstream as sent, never rebuilt, and its
    /// JSON reply comes back as received. Of a web search only `model` is
    /// rewritten; a compaction gets the edits any passed-through turn does
    /// (`model`, foreign signatures, an unsupported effort, the provider's
    /// transforms). Only an OpenAI Responses upstream can serve it; never a
    /// translation or a harness.
    pub fn is_json_passthrough(&self) -> bool {
        matches!(self, Endpoint::Compact | Endpoint::Search)
    }

    /// The Codex OAuth endpoint this request goes to.
    pub fn codex_route(&self) -> CodexRoute {
        match self {
            Endpoint::Compact => CodexRoute::Compact,
            Endpoint::Search => CodexRoute::Search,
            Endpoint::Messages | Endpoint::ChatCompletions | Endpoint::Responses => {
                CodexRoute::Responses
            }
        }
    }

    /// Why a target that cannot serve this endpoint was skipped, for the
    /// side endpoints (see [`Self::is_json_passthrough`]).
    fn unsupported(&self, on: &str) -> String {
        let what = match self {
            Endpoint::Search => "web search",
            _ => "compaction",
        };
        format!("{what} is not supported {on}")
    }
}

/// Everything known about an inbound request.
pub struct RequestCtx {
    pub endpoint: Endpoint,
    pub body: Value,
    /// Size of the client body for cost estimates (see [`priced_body_len`]).
    pub body_len: usize,
    pub model: String,
    pub caller: Option<CallerIdentity>,
    pub private: bool,
    pub session: Option<SessionKey>,
    pub client_stream: bool,
    pub anthropic_beta: Option<String>,
    /// The client's Codex `originator`, `version` and `user-agent` headers
    /// (forwarded on a Codex OAuth web search and a Codex OAuth turn), and
    /// its session, window and turn-state headers (a Codex OAuth turn only;
    /// the turn-state only to the account that issued it).
    pub client_headers: CodexClientHeaders,
    /// The request's non-identifying caller class, for error rows.
    pub error_caller: ErrorCaller,
    /// The client's product token (`name/version`, never the full
    /// User-Agent; see `handlers::client_product`), for log lines only.
    pub client_product: Option<String>,
}

impl RequestCtx {
    pub fn ns(&self) -> SignatureNamespace {
        if self.private {
            SignatureNamespace::Private
        } else {
            SignatureNamespace::Captured
        }
    }
}

pub(crate) fn json_response(status: StatusCode, v: Value) -> Response {
    (status, axum::Json(v)).into_response()
}

pub(crate) fn error_response(
    client: ApiDialect,
    status: StatusCode,
    kind: &str,
    message: &str,
) -> Response {
    json_response(status, dialect::error_body(client, kind, message))
}

/// Header naming why the router answered an error itself. Every `503` the
/// router composes carries it (never a relayed upstream status), so a client
/// or gateway can tell "the router answered for this model" from "the
/// router is down".
pub const ROUTER_ERROR_HEADER: &str = "x-pill-router-error";

/// Why the router answered a `503` itself: the value of
/// [`ROUTER_ERROR_HEADER`]. An out-of-credit `503` names its own
/// ([`CREDIT_EXHAUSTED_ERROR`], [`CREDIT_RESERVATION_ERROR`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Router503 {
    /// No target can take the request now: a pool with no capacity at plan
    /// time (chat, web search, images) or for the request's client-side
    /// tools or media, an API key over its search rate limit or monthly cap
    /// (`/v1/alpha/search`), or no eligible (or every paused) account for an
    /// Antigravity grant.
    NoCapacity,
    /// Every target tried was at the router's own concurrent session cap.
    SessionLimit,
    /// Every target tried declined the compaction.
    CompactionUnsupported,
    /// The router tried targets and every one failed (chat, web search,
    /// images).
    AllTargetsFailed,
}

/// [`ROUTER_ERROR_HEADER`] on the router's `503` when an upstream reported
/// it is out of credit.
pub const CREDIT_EXHAUSTED_ERROR: &str = "upstream_credit_exhausted";

/// [`ROUTER_ERROR_HEADER`] on the router's `503` when an upstream refused
/// the credit reservation the request needs.
pub const CREDIT_RESERVATION_ERROR: &str = "upstream_credit_reservation";

impl Router503 {
    /// The header value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Router503::NoCapacity => "no_capacity",
            Router503::SessionLimit => "session_limit",
            Router503::CompactionUnsupported => "compaction_unsupported",
            Router503::AllTargetsFailed => "all_targets_failed",
        }
    }
}

/// Tag one of the router's own `503`s with why it answered
/// ([`ROUTER_ERROR_HEADER`]). Nothing else on the response changes.
pub fn tag_router_503(resp: &mut Response, why: Router503) {
    resp.headers_mut().insert(
        header::HeaderName::from_static(ROUTER_ERROR_HEADER),
        HeaderValue::from_static(why.as_str()),
    );
}

/// The router's own `503` in the client's dialect, tagged with why it
/// answered ([`tag_router_503`]). Retry hints are the caller's.
pub(crate) fn router_503(
    client: ApiDialect,
    kind: &str,
    why: Router503,
    message: &str,
) -> Response {
    let mut resp = error_response(client, StatusCode::SERVICE_UNAVAILABLE, kind, message);
    tag_router_503(&mut resp, why);
    resp
}

/// The answer when an API key's monthly cap did not take a request
/// ([`reserve_caller`](crate::pool::ApiProviderPool::reserve_caller)). It
/// names a retry time only when requests in flight are all that is in the
/// way: they end at no known time, so it is the same short floor as for a
/// busy account ([`BUSY_RETRY_FLOOR_SECS`]).
pub(crate) fn caller_refusal_response(
    client: ApiDialect,
    search: bool,
    why: CallerRefusal,
    now: DateTime<Utc>,
) -> Response {
    let mut resp = match why {
        CallerRefusal::LookupFailed => {
            return error_response(
                client,
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
                "key lookup failed",
            );
        }
        _ if search => router_503(
            client,
            "overloaded_error",
            Router503::NoCapacity,
            "web search is unavailable: this API key reached its monthly USD cap; retry later",
        ),
        CallerRefusal::CapReached => error_response(
            client,
            StatusCode::TOO_MANY_REQUESTS,
            "budget_exceeded",
            "API key monthly USD cap reached",
        ),
        CallerRefusal::HeldInFlight => error_response(
            client,
            StatusCode::TOO_MANY_REQUESTS,
            "budget_exceeded",
            "API key monthly USD cap reached, counting its requests in flight",
        ),
    };
    if why == CallerRefusal::HeldInFlight {
        let floor = now + ChronoDuration::seconds(BUSY_RETRY_FLOOR_SECS);
        local_retry_after(&mut resp, Some(floor), now);
    }
    resp
}

/// USD cost of one request's `usage` at `pricing`. Unpriced cache tokens fall
/// back to the common convention (reads at 10% of input, writes at 125%). A
/// count the ledger saves as 0 ([`plausible_count`]) costs nothing.
pub fn cost_usd(pricing: &Pricing, u: &Usage) -> f64 {
    pill_router_core::pricing::token_cost_usd(
        pricing,
        plausible_count(u.input_tokens),
        plausible_count(u.output_tokens),
        plausible_count(u.cache_read_tokens),
        plausible_count(u.cache_write_tokens),
    )
}

/// Reference API pricing for a model: the first API provider in its route,
/// or built-in list prices when none is configured (or its token prices are
/// all zero).
pub fn reference_pricing(cfg: &RouterConfig, model: &str) -> Pricing {
    pill_router_core::pricing::reference_pricing(cfg, model)
}

/// Short, fixed, model-free lock and skip reason for an account whose plan
/// refused the model (`code` from [`crate::canonical::account_model_unsupported`]).
fn model_unsupported_reason(code: &str) -> String {
    crate::canonical::plan_exclusion_reason(code)
}

/// Lock reason when an upstream on a discovered route does not know the
/// model at all (a definitive model-not-found).
const DISCOVERED_MODEL_NOT_FOUND: &str = "upstream does not serve this model (model_not_found)";

/// The reason to answer a plan refusal (a 400) when no target of the route
/// can serve the model: every target was skipped as disabled or as
/// `MODEL_UNSUPPORTED`, or (for `remaining`, the targets planned for this
/// request) refused it now (`unsupported`, key -> reason). At least one must
/// have refused. Anything else (quota, locks, sign-in, failures) means the
/// model is only out of capacity for now: `None`, and the caller answers 503.
///
/// A skip for a target that is also in `remaining` is stale: the target was
/// promoted into the plan anyway (a sticky session waiting out a short lock
/// keeps its `LOCKED:Transient` skip in its own tier), so it is judged only
/// by how this request went for it.
pub(crate) fn model_unsupported_everywhere(
    skipped: &[(String, String)],
    remaining: &[String],
    unsupported: &HashMap<String, String>,
) -> Option<String> {
    refusal_reasons(skipped, remaining, unsupported)?
        .into_iter()
        .next()
}

/// The plan-skipped targets (`(key, reason)`) that could run client-side
/// `tools` but are only out of service for now: locked, exhausted or
/// otherwise ineligible. A disabled or unknown target, an account whose plan
/// refused this model, an ACP-only account (no HTTP OAuth) and an API
/// provider a $0 spend cap pauses ([`can_run_client_tools`]) never count;
/// nor does a skip of a target in `remaining` (the planned chain), such as a
/// sticky account waiting out a short lock: it was tried (or tool-skipped)
/// on this request, as in [`refusal_reasons`]. Each key appears once, at its
/// first skip, even when it sits in several tiers.
/// While any such target exists, a tools request the remaining candidates
/// could not serve is a `503`, not `client_tools_unsupported`.
fn tool_capable_skips<'a>(
    cfg: &RouterConfig,
    skipped: &'a [(String, String)],
    remaining: &[String],
) -> Vec<&'a (String, String)> {
    let mut seen = std::collections::HashSet::new();
    skipped
        .iter()
        .filter(|(key, why)| {
            if remaining.contains(key) || why == DISABLED || why.starts_with(MODEL_UNSUPPORTED) {
                return false;
            }
            can_run_client_tools(cfg, key, why) && seen.insert(key.as_str())
        })
        .collect()
}

/// Whether target `key`, skipped by the plan for `why`, could run a
/// request's client-side `tools` once it is back in service: an HTTP OAuth
/// account or a known API provider. An ACP-only account never can, nor can
/// an API provider a $0 spend cap pauses ([`paused_by_cap`]): like a
/// disabled one, it is never back in service until someone raises the cap,
/// whether or not it is also locked.
fn can_run_client_tools(cfg: &RouterConfig, key: &str, why: &str) -> bool {
    if let Some(id) = key.strip_prefix("acct:") {
        cfg.account(id)
            .is_some_and(|a| crate::oauth::http_oauth_allowed(a).is_ok())
    } else if let Some(id) = key.strip_prefix("api:") {
        why != UNKNOWN_TARGET && !cfg.api_provider(id).is_some_and(paused_by_cap)
    } else {
        false
    }
}

/// Whether a request carries client-side `tools`: a `tools` field whose
/// parsed neutral form keeps at least one tool. `parsed_tools`, called only
/// when the field is present, counts the parsed form's tools (0 when the
/// body does not parse). The plan-time `503` and the failover loop both ask
/// this, so they cannot drift apart.
fn carries_client_tools(body: &Value, parsed_tools: impl FnOnce() -> usize) -> bool {
    body.get("tools").is_some() && parsed_tools() > 0
}

/// A Claude Code account that would be sent over HTTP OAuth: the set one
/// terse-429 shape refusal rules out for the rest of the request.
fn is_claude_code_http_oauth(acct: &AccountConfig) -> bool {
    acct.provider == SubscriptionProvider::ClaudeCode
        && crate::oauth::http_oauth_allowed(acct).is_ok()
}

/// The floor a subscription account's tried time goes to: the Claude Code
/// HTTP OAuth accounts' own (`claude_oauth`), counted only when no shape
/// refusal came, else the request's.
fn tried_floor<'f>(
    claude_oauth: bool,
    retry: &'f mut RetryFloor,
    cc_oauth_retry: &'f mut RetryFloor,
) -> &'f mut RetryFloor {
    if claude_oauth { cc_oauth_retry } else { retry }
}

/// Why an upstream body could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BodyError {
    /// The request is invalid (or a remote part could not be fetched): the
    /// client's 400.
    Invalid(String),
    /// The target's wire cannot hold a media part of this kind: a
    /// `media_unsupported` skip, never a drop.
    MediaUnmapped(crate::canonical::MediaKind),
    /// The media fetched take the request over its inline cap (bytes): 413.
    TooLarge(u64),
    /// The request deadline passed while remote media were being fetched:
    /// no fault of the target's or the client's (the loop answers the 504).
    DeadlinePassed,
}

/// The client's 400 for a remote image that cannot be fetched.
fn image_prefetch_failed(e: crate::prefetch::PrefetchError) -> BodyError {
    BodyError::Invalid(format!("image prefetch failed: {e}"))
}

/// `fetch` under the request `deadline`, when one is set: past it, what is
/// still in flight is dropped.
async fn by_deadline(
    deadline: Option<tokio::time::Instant>,
    fetch: impl Future<Output = Result<(), BodyError>>,
) -> Result<(), BodyError> {
    let Some(deadline) = deadline else {
        return fetch.await;
    };
    tokio::time::timeout_at(deadline, fetch)
        .await
        .unwrap_or(Err(BodyError::DeadlinePassed))
}

impl From<String> for BodyError {
    fn from(e: String) -> Self {
        BodyError::Invalid(e)
    }
}

impl From<dialect::BuildError> for BodyError {
    fn from(e: dialect::BuildError) -> Self {
        match e {
            dialect::BuildError::Invalid(m) => BodyError::Invalid(m),
            dialect::BuildError::MediaUnmapped { kind } => BodyError::MediaUnmapped(kind),
        }
    }
}

/// What this request's shape rules out, for the `Retry-After` of a local
/// `503`: a plan-skipped target counts only if it could serve this request
/// once it is back in service.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RequestShape<'a> {
    /// The request carries client-side `tools` ([`carries_client_tools`]).
    pub(crate) client_tools: bool,
    /// Anthropic refused this request's shape over Claude Code HTTP OAuth
    /// (terse 429): every such account would refuse it alike.
    pub(crate) claude_oauth_refused: bool,
    /// The request's media ([`dialect::scan_media`]): only a target that
    /// can take it all ([`media::can_carry`]) counts.
    pub(crate) media: MediaShape,
    /// The harnesses' advertised prompt capabilities, for [`media::can_carry`].
    pub(crate) caps: Option<&'a pill_router_core::modality::PromptCapsBoard>,
    /// The client's dialect, for [`media::can_carry`].
    pub(crate) client: ApiDialect,
    /// The route's canonical model, for [`media::can_carry`].
    pub(crate) model: &'a str,
}

impl Default for RequestShape<'_> {
    fn default() -> Self {
        Self {
            client_tools: false,
            claude_oauth_refused: false,
            media: MediaShape::default(),
            caps: None,
            client: ApiDialect::OpenaiChat,
            model: "",
        }
    }
}

impl RequestShape<'_> {
    /// Whether target `key`, skipped by the plan for `why`, could serve a
    /// request of this shape once it is back in service. Never one that
    /// cannot take its media. With client `tools`, only a target that can
    /// run them ([`can_run_client_tools`]).
    /// After a Claude Code HTTP OAuth shape refusal, no subscription account
    /// that is a Claude Code HTTP OAuth account (each would refuse alike) or
    /// that has no HTTP OAuth at all (a harness declines that shape; an
    /// unknown account counts as one): other providers' HTTP OAuth accounts
    /// and API providers still count.
    pub(crate) fn may_serve(&self, cfg: &RouterConfig, key: &str, why: &str) -> bool {
        // A target that cannot take the request's media never serves it,
        // however long one waits.
        if !media::can_carry(cfg, self.caps, self.model, self.client, key, &self.media) {
            return false;
        }
        if self.client_tools && !can_run_client_tools(cfg, key, why) {
            return false;
        }
        if !self.claude_oauth_refused {
            return true;
        }
        match key.strip_prefix("acct:") {
            Some(id) => {
                can_run_client_tools(cfg, key, why)
                    && !cfg.account(id).is_some_and(is_claude_code_http_oauth)
            }
            None => true,
        }
    }
}

/// When the router would next admit target `key`, which the plan skipped
/// until `at` (its [`RoutePlan::skipped_retry`] time). The planner sees
/// router locks only, so an API provider's lock time is raised to the end of
/// its open breaker on the route's upstream model (`model` is the canonical
/// name), as `api_retry_at` does for one it tried: concurrent failures
/// count once toward a lock but each toward the breaker. Only ever later,
/// never earlier. A locked provider paused by a $0 spend cap is never, as
/// [`admit_retry_at`] says for one the pool refused: its lock ending brings
/// nothing back. Any other target, or a time that is not `At`, is `at`.
///
/// Public so the dashboard's route preview dates a plan skip by the same
/// rule as the `Retry-After` on the router's 503 (`skipped_floor`).
pub fn skipped_retry_at(
    state: &ProxyState,
    cfg: &RouterConfig,
    model: &str,
    key: &str,
    at: RetryAt,
) -> RetryAt {
    let provider = key.strip_prefix("api:").and_then(|id| cfg.api_provider(id));
    match (at, provider) {
        (RetryAt::At(_), Some(p)) if paused_by_cap(p) => RetryAt::Never,
        (RetryAt::At(t), Some(p)) => RetryAt::At(
            state
                .pool
                .breaker_open_until(&p.id, p.upstream_model(model))
                .map_or(t, |b| b.max(t)),
        ),
        (at, _) => at,
    }
}

/// The [`RetryFloor`] of the plan-skipped targets (`skipped_retry`, with
/// each one's reason in `skipped`) that `keep(key, why)` accepts; the rest
/// are dropped, not counted as never. Each is dated by
/// [`skipped_retry_at`] (`model` is the canonical name).
pub(crate) fn skipped_floor(
    state: &ProxyState,
    cfg: &RouterConfig,
    model: &str,
    skipped_retry: &[(String, RetryAt)],
    skipped: &[(String, String)],
    keep: impl Fn(&str, &str) -> bool,
) -> RetryFloor {
    let mut floor = RetryFloor::default();
    for (key, at) in skipped_retry {
        let why = skipped
            .iter()
            .find(|(k, _)| k == key)
            .map_or("", |(_, w)| w.as_str());
        if !keep(key, why) {
            continue;
        }
        floor.note(skipped_retry_at(state, cfg, model, key, *at));
    }
    floor
}

/// The operator detail (error ledger only, never the client) when every
/// candidate was an ACP-only account skipped for client-side `tools` while
/// tool-capable targets were skipped by the plan: names (a bounded number
/// of) those targets and why they are out.
fn tool_capable_unavailable_message(skips: &[&(String, String)]) -> String {
    const SHOWN: usize = 3;
    let mut parts: Vec<String> = skips
        .iter()
        .take(SHOWN)
        .map(|(key, why)| format!("{key} ({why})"))
        .collect();
    if skips.len() > SHOWN {
        parts.push(format!("{} more", skips.len() - SHOWN));
    }
    format!(
        "every target that can run client-side `tools` is temporarily unavailable: {}",
        parts.join(", ")
    )
}

/// Every refusal reason behind [`model_unsupported_everywhere`], in order
/// (`None` under the same conditions, or when nothing refused).
fn refusal_reasons(
    skipped: &[(String, String)],
    remaining: &[String],
    unsupported: &HashMap<String, String>,
) -> Option<Vec<String>> {
    let mut reasons = Vec::new();
    for (key, why) in skipped {
        if remaining.contains(key) {
            continue;
        }
        match why.strip_prefix(MODEL_UNSUPPORTED) {
            Some(r) => reasons.push(r.trim_start_matches(':').to_string()),
            None if why == DISABLED => {}
            None => return None,
        }
    }
    for key in remaining {
        reasons.push(unsupported.get(key)?.clone());
    }
    (!reasons.is_empty()).then_some(reasons)
}

/// Whether every target of a wildcard route refused the model because its
/// harness rejected the name itself (not a plan refusal: that model exists).
/// Then nobody here serves it, and the miss may be negative-cached.
fn harness_rejected_everywhere(
    skipped: &[(String, String)],
    remaining: &[String],
    unsupported: &HashMap<String, String>,
) -> bool {
    refusal_reasons(skipped, remaining, unsupported)
        .is_some_and(|r| r.iter().all(|x| is_harness_rejection_reason(x)))
}

/// The client 404 for a model nothing routes (or a wildcard model every
/// harness rejected).
fn unknown_model_response(
    state: &ProxyState,
    caller: ErrorCaller,
    client: ApiDialect,
    model: &str,
) -> Response {
    record_error(
        state,
        caller,
        ErrorProvenance::Local,
        model,
        None,
        Some(404),
        "unknown_model",
        "model has no route",
    );
    error_response(
        client,
        StatusCode::NOT_FOUND,
        "not_found_error",
        &format!("unknown model `{model}`"),
    )
}

/// What the media 503 calls the part of the request only some targets
/// take: its media, its stored prompt ([`MediaShape::template`]), its
/// conversation state ([`MediaShape::state`], or reasoning pinned by `id`,
/// a Responses item by `id`, an Anthropic `redacted_thinking` or a chat
/// client's signed or encrypted reasoning, [`MediaShape::reasoning_ids`],
/// when some of `keys`, the route's targets, refuses it:
/// [`media::reasoning_ids_refused`]), or several of them. Input items or
/// content parts with no canonical form ([`MediaShape::wire_items`]) and
/// tool definitions with none ([`MediaShape::wire_tools`]) count as media,
/// as an opaque part does.
fn media_noun(
    cfg: &RouterConfig,
    client: ApiDialect,
    keys: impl IntoIterator<Item = impl AsRef<str>>,
    media: &MediaShape,
) -> &'static str {
    let kinds = !media.kinds.media().is_empty();
    let state = media.state || media::reasoning_ids_refused(cfg, client, keys, media);
    match (kinds, media.template, state) {
        (_, false, false) => "media",
        (false, true, false) => "stored prompt",
        (true, true, false) => "media and stored prompt",
        (false, false, true) => "conversation state",
        (true, false, true) => "media and conversation state",
        (false, true, true) => "stored prompt and conversation state",
        (true, true, true) => "media, stored prompt and conversation state",
    }
}

/// Whether target `key` is configured but switched off: a disabled account,
/// or an API provider that is disabled or paused by a $0 spend cap
/// ([`paused_by_cap`]), locked or not. No wait brings it back; its operator
/// can. An unknown target is not switched off.
fn switched_off(cfg: &RouterConfig, key: &str) -> bool {
    if let Some(id) = key.strip_prefix("acct:") {
        cfg.account(id).is_some_and(|a| !a.enabled)
    } else if let Some(id) = key.strip_prefix("api:") {
        cfg.api_provider(id)
            .is_some_and(|p| !p.enabled || paused_by_cap(p))
    } else {
        false
    }
}

/// Why no target of a route can take a request's media, now or by waiting
/// ([`media_gap`]), and what of them to name.
enum MediaGap {
    /// A switched-off target ([`switched_off`]) could take them.
    SwitchedOff(media::Uncarried),
    /// No target could, switched on or off.
    Never(media::Uncarried),
}

/// Whether no target of the route can take the request's media
/// ([`media::can_carry`]) now or by waiting: none of the plan-skipped
/// targets (`skipped`, except those in `remaining`, the planned chain, and
/// any that never comes back by waiting: switched off ([`switched_off`]),
/// refusing the model or unknown). A switched-off target counts whether the
/// plan skipped it or it is in the chain. `None` when the request has no
/// media, or a target that could take them is out of service only for now.
fn media_gap(
    state: &ProxyState,
    cfg: &RouterConfig,
    client: ApiDialect,
    model: &str,
    media: &MediaShape,
    skipped: &[(String, String)],
    remaining: &[String],
) -> Option<MediaGap> {
    if media.is_empty() {
        return None;
    }
    let keys = || {
        skipped
            .iter()
            .map(|(k, _)| k.as_str())
            .chain(remaining.iter().map(String::as_str))
    };
    // Reasoning pinned by `id` (a Responses item by `id`, an Anthropic
    // `redacted_thinking`, or a chat client's signed or encrypted
    // reasoning) that no target of the route refuses
    // ([`media::reasoning_ids_ok`]), and nothing else: it is not what
    // stops the request, so the answer is the one with no media.
    let others = MediaShape {
        reasoning_ids: false,
        ..*media
    };
    if others.is_empty() && keys().all(|k| media::reasoning_ids_ok(cfg, client, k, media)) {
        return None;
    }
    let caps = Some(state.router.prompt_caps().as_ref());
    let can_carry = |k: &str| media::can_carry(cfg, caps, model, client, k, media);
    let out_for_now = skipped.iter().any(|(k, why)| {
        !remaining.contains(k)
            && !switched_off(cfg, k)
            && why != UNKNOWN_TARGET
            && !why.starts_with(MODEL_UNSUPPORTED)
            && can_carry(k)
    });
    if out_for_now {
        return None;
    }
    let missing = media::uncarried(cfg, caps, model, client, keys(), media);
    Some(if keys().any(|k| switched_off(cfg, k) && can_carry(k)) {
        MediaGap::SwitchedOff(missing)
    } else {
        MediaGap::Never(missing)
    })
}

/// The client 400 for a [`MediaGap`], with its one ledger row:
/// `input_modality_disabled` when a switched-off target could take the
/// media, else `unsupported_input_modality`.
fn media_gap_response(
    state: &ProxyState,
    caller: ErrorCaller,
    client: ApiDialect,
    requested: &str,
    model: &str,
    gap: MediaGap,
) -> Response {
    let (kind, message, resp) = match gap {
        MediaGap::SwitchedOff(missing) => (
            media::INPUT_MODALITY_DISABLED,
            format!(
                "no target of this route that is switched on can take {}: one that can is \
                 disabled or paused by a $0 spend cap",
                missing.describe()
            ),
            media::modality_disabled_response(client, requested, missing),
        ),
        MediaGap::Never(missing) => (
            media::UNSUPPORTED_INPUT_MODALITY,
            format!("no target of this route can take {}", missing.describe()),
            media::unsupported_modality_response(client, requested, missing),
        ),
    };
    record_error(
        state,
        caller,
        ErrorProvenance::Local,
        model,
        None,
        Some(400),
        kind,
        &message,
    );
    resp
}

/// The client 400 for client-side `tools` on a route where no target that
/// could run them (HTTP OAuth account or API provider) can serve the model.
fn client_tools_unsupported_response(
    state: &ProxyState,
    caller: ErrorCaller,
    client: ApiDialect,
    model: &str,
) -> Response {
    let msg = "client-side `tools` are not supported on subscription (ACP harness) routes; \
               connect via ACP (/acp), or add an API provider tier to this model \
               (or re-enable one, or raise its $0 spend cap)";
    record_error(
        state,
        caller,
        ErrorProvenance::Local,
        model,
        None,
        Some(400),
        "client_tools_unsupported",
        msg,
    );
    error_response(
        client,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        msg,
    )
}

/// Whether target `key` could ever take a JSON passthrough (compaction or
/// web search, see [`Endpoint::is_json_passthrough`]): an opted-in Codex
/// HTTP OAuth account or an enabled OpenAI Responses API provider. Every
/// other target declines one before any upstream call. Lock and quota state
/// play no part.
fn target_takes_json_passthrough(cfg: &RouterConfig, key: &str) -> bool {
    if let Some(id) = key.strip_prefix("acct:") {
        cfg.account(id).is_some_and(|a| {
            a.provider == SubscriptionProvider::Codex && crate::oauth::http_oauth_allowed(a).is_ok()
        })
    } else if let Some(id) = key.strip_prefix("api:") {
        cfg.api_provider(id)
            .is_some_and(|p| p.enabled && p.dialect == ApiDialect::OpenaiResponses)
    } else {
        false
    }
}

/// Whether any target of `plan` could ever serve web search
/// ([`target_takes_json_passthrough`]): one it will try, or one it passed
/// over that some clock brings back. A passed-over target nothing will ever
/// retry (disabled, resting, broken, model-refused, paused by a $0 cap) does
/// not count, so such a route gets the 400. A capable target that is merely
/// out for now still ends in the 503.
fn route_can_search(state: &ProxyState, cfg: &RouterConfig, plan: &RoutePlan) -> bool {
    let skipped = plan
        .skipped_retry
        .iter()
        .filter(|(k, at)| skipped_retry_at(state, cfg, &plan.model, k, *at) != RetryAt::Never)
        .map(|(k, _)| k.clone());
    plan.chain()
        .into_iter()
        .chain(skipped)
        .any(|key| target_takes_json_passthrough(cfg, &key))
}

/// The 400 for web search on a route nothing on it could ever serve. The
/// client reads its own name for the model (`client_model`); the operator
/// log keeps the route's canonical name (`canonical`) too.
fn search_unsupported_response(
    state: &ProxyState,
    caller: ErrorCaller,
    client: ApiDialect,
    client_model: &str,
    canonical: &str,
) -> Response {
    let why = "its route has no Codex subscription account (with HTTP OAuth) or OpenAI \
               Responses API provider that can serve it";
    record_error(
        state,
        caller,
        ErrorProvenance::Local,
        canonical,
        None,
        Some(400),
        "search_unsupported",
        &format!(
            "web search is not supported for model `{canonical}` (requested as `{client_model}`): {why}"
        ),
    );
    error_response(
        client,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        &format!("web search is not supported for model `{client_model}`: {why}"),
    )
}

/// Prefix of the lock keys only web search reads (see
/// [`search_account_lock_key`]). No health, usage ledger, grant or
/// dashboard view reads a key outside `acct:` and `api:`, so a search
/// failure never holds back a `/v1/responses` turn.
const SEARCH_LOCK_PREFIX: &str = "search:";

/// Web search's own lock key for account `id`: `search:acct:{id}`.
fn search_account_lock_key(id: &str) -> String {
    format!("{SEARCH_LOCK_PREFIX}{}", account_key(id))
}

/// Web search's own lock key for API provider `id` and its upstream model:
/// `search:api:{id}:{model}`.
fn search_api_lock_key(id: &str, upstream_model: &str) -> String {
    format!("{SEARCH_LOCK_PREFIX}{}", api_model_key(id, upstream_model))
}

/// Web search's own lock key for target `t`.
fn search_lock_key(t: &Target<'_>) -> String {
    match (t.api, t.account) {
        (Some(p), _) => search_api_lock_key(&p.id, &t.upstream_model),
        (None, Some(a)) => search_account_lock_key(&a.id),
        (None, None) => format!("{SEARCH_LOCK_PREFIX}{}", t.key),
    }
}

/// How one failed web-search attempt counts. Every kind fails over to the
/// next target; the kinds differ only in the operator log code and in the
/// final answer when no target serves (see [`search_failed_response`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchFailure {
    /// Sign-in or entitlement (401, 403; a 402 from a subscription account).
    Auth,
    /// The account's plan or the provider refused the model, or another
    /// 4xx that says nothing about the body.
    Refused,
    /// The target has no web search endpoint (404, 405, 501).
    NoEndpoint,
    /// The upstream judged the request body itself invalid.
    BadRequest,
    /// Rate limit, quota, credit, overload or network: it may serve later.
    Unavailable,
}

impl SearchFailure {
    /// `kind` is the general classification of the failure
    /// ([`classify_status`] or an in-body error); `account` says the target
    /// is a subscription account, where a 402 is an entitlement refusal
    /// rather than prepaid credit.
    fn classify(
        kind: ErrorKind,
        status: Option<StatusCode>,
        text: &str,
        model: &str,
        upstream_model: &str,
        account: bool,
    ) -> Self {
        let code = status.map(|s| s.as_u16());
        let model_refused = (code == Some(400)
            && crate::canonical::account_model_unsupported(text, model).is_some())
            || crate::canonical::is_definitive_model_not_found(status, text, model, upstream_model);
        if model_refused {
            return SearchFailure::Refused;
        }
        match code {
            Some(404 | 405 | 501) => return SearchFailure::NoEndpoint,
            Some(402) if account => return SearchFailure::Auth,
            _ => {}
        }
        match kind {
            ErrorKind::Auth => SearchFailure::Auth,
            ErrorKind::QuotaExhausted
            | ErrorKind::Transient
            | ErrorKind::CreditReservation
            | ErrorKind::CreditExhausted
            | ErrorKind::CallerStalled
            | ErrorKind::Other => SearchFailure::Unavailable,
            ErrorKind::Invalid => match code {
                // An in-body error with no status reads like a 400.
                None | Some(400 | 413 | 415 | 422) => SearchFailure::BadRequest,
                Some(_) => SearchFailure::Refused,
            },
        }
    }

    /// The operator error log code.
    fn code(self) -> &'static str {
        match self {
            SearchFailure::Auth => "search_auth",
            SearchFailure::Refused => "search_refused",
            SearchFailure::NoEndpoint => "search_no_endpoint",
            SearchFailure::BadRequest => "search_bad_request",
            SearchFailure::Unavailable => "search_unavailable",
        }
    }
}

/// What the failed attempts of one web search say about its final answer.
#[derive(Debug, Default, Clone, Copy)]
struct SearchTally {
    /// Some target judged the request body invalid.
    bad_request: bool,
    /// When the target of the attempt that just failed can serve search
    /// again; taken by the failover loop (`None`: never).
    last_retry: Option<RetryAt>,
}

/// The answer once no target served a web search. Never a 401, 402 or 429
/// and never upstream text: older gateways read those statuses as a
/// sign-out, a spent credit lock or a model lock on the whole router.
///
/// - `503` (with `Retry-After` when known) while some target may serve later
///   (`retry`: rate-limited, out of capacity, failing, locked);
/// - else `400` when a target judged the request body invalid;
/// - else `502`: every target refused it (sign-in, entitlement, plan, no
///   web search endpoint).
///
/// The client reads its own model name (`client_model`); the operator log
/// keeps the canonical name and the last failure (`detail`).
fn search_failed_response(
    state: &ProxyState,
    caller: ErrorCaller,
    client_model: &str,
    canonical: &str,
    bad_request: bool,
    retry: &RetryFloor,
    detail: &str,
) -> Response {
    let (status, kind, why) = if retry.any() {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "overloaded_error",
            "every target that can serve it is rate-limited, out of capacity or failing; \
             retry later",
        )
    } else if bad_request {
        (
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "the upstream rejected the request as invalid",
        )
    } else {
        (
            StatusCode::BAD_GATEWAY,
            "api_error",
            "every target on its route refused it (sign-in, entitlement or plan)",
        )
    };
    record_error(
        state,
        caller,
        ErrorProvenance::Upstream,
        canonical,
        None,
        Some(status.as_u16()),
        "search_failed",
        &format!("web search for model `{canonical}` failed: {why}; last error: {detail}"),
    );
    let mut resp = error_response(
        ApiDialect::OpenaiResponses,
        status,
        kind,
        &format!("web search for model `{client_model}` failed: {why}"),
    );
    match status {
        StatusCode::SERVICE_UNAVAILABLE => {
            tag_router_503(&mut resp, Router503::AllTargetsFailed);
            local_retry_after(&mut resp, retry.earliest(), state.router.now());
        }
        StatusCode::BAD_GATEWAY => {
            resp.headers_mut().insert(
                header::HeaderName::from_static("x-should-retry"),
                HeaderValue::from_static("false"),
            );
        }
        _ => {}
    }
    resp
}

/// The last word on every web search reply: a `401` or `402` becomes a
/// `502`, a `429` a `503` (its `Retry-After` kept), each with the router's
/// own message. [`search_failed_response`] already answers so; this keeps
/// any other path from ever relaying those statuses. Any other reply passes
/// unchanged.
fn search_status_guard(resp: Response, client_model: &str) -> Response {
    let (status, kind) = match resp.status() {
        StatusCode::UNAUTHORIZED | StatusCode::PAYMENT_REQUIRED => {
            (StatusCode::BAD_GATEWAY, "api_error")
        }
        StatusCode::TOO_MANY_REQUESTS => (StatusCode::SERVICE_UNAVAILABLE, "overloaded_error"),
        _ => return resp,
    };
    tracing::warn!(
        from = resp.status().as_u16(),
        to = status.as_u16(),
        "web search reply status rewritten for the client"
    );
    let mut out = error_response(
        ApiDialect::OpenaiResponses,
        status,
        kind,
        &format!("web search for model `{client_model}` failed upstream"),
    );
    if status == StatusCode::SERVICE_UNAVAILABLE {
        tag_router_503(&mut out, Router503::AllTargetsFailed);
        for name in [header::RETRY_AFTER.as_str(), "retry-after-ms"] {
            if let Some(v) = resp.headers().get(name) {
                out.headers_mut()
                    .insert(header::HeaderName::from_static(name), v.clone());
            }
        }
    }
    out
}

/// Whether `key` names a Claude Code account.
fn is_claude_code_account(cfg: &RouterConfig, key: &str) -> bool {
    key.strip_prefix("acct:")
        .and_then(|id| cfg.account(id))
        .is_some_and(|a| a.provider == SubscriptionProvider::ClaudeCode)
}

/// The client 400 when Anthropic refused the request's shape over Claude
/// Code HTTP OAuth (terse 429) and no other target can serve it. Not
/// retryable; names only the model the client asked for.
fn oauth_transport_refused_response(client: ApiDialect, model: &str, has_tools: bool) -> Response {
    let msg = if has_tools {
        format!(
            "Claude accounts can't serve this request with client-side tools for `{model}`, and no \
             API provider is available for it. Add an API provider for this model, or send the \
             request without tools."
        )
    } else {
        format!(
            "Claude accounts can't serve this kind of request for `{model}`, and no API provider \
             is available for it. Add an API provider for this model."
        )
    };
    let mut resp = error_response(
        client,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        &msg,
    );
    let h = resp.headers_mut();
    h.insert(
        header::HeaderName::from_static(ROUTER_ERROR_HEADER),
        HeaderValue::from_static("oauth_terse_429_unsupported"),
    );
    h.insert(
        header::HeaderName::from_static("x-should-retry"),
        HeaderValue::from_static("false"),
    );
    resp
}

/// The client 400 for a model no account's plan in the route includes.
fn model_unsupported_response(
    state: &ProxyState,
    caller: ErrorCaller,
    client: ApiDialect,
    model: &str,
    reason: &str,
) -> Response {
    let msg = format!("no account in this route can use `{model}`: {reason}");
    record_error(
        state,
        caller,
        ErrorProvenance::Local,
        model,
        None,
        Some(400),
        "model_unsupported",
        &msg,
    );
    error_response(
        client,
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        &msg,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn error_event(
    state: &ProxyState,
    caller: ErrorCaller,
    prov: ErrorProvenance,
    model: &str,
    target: Option<&str>,
    status: Option<u16>,
    kind: &str,
    msg: &str,
) -> ErrorEvent {
    ErrorEvent {
        ts: state.clock.now(),
        provenance: prov,
        model: Some(model.to_string()),
        target: target.map(str::to_string),
        status,
        kind: kind.to_string(),
        message: msg.chars().take(2000).collect(),
        client: None,
        session_source: None,
    }
    .with_caller(caller)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_error(
    state: &ProxyState,
    caller: ErrorCaller,
    prov: ErrorProvenance,
    model: &str,
    target: Option<&str>,
    status: Option<u16>,
    kind: &str,
    msg: &str,
) {
    let ev = error_event(state, caller, prov, model, target, status, kind, msg);
    if let Err(e) = state.ledger.record_error(&ev) {
        tracing::warn!(error = %e, "failed to record error event");
    }
    if kind == "no_capacity" {
        state.capacity_miss();
    }
}

/// Record that the router's own shutdown cut this request (see
/// [`ShutdownFlag::cuts`](pill_router_core::shutdown::ShutdownFlag::cuts)):
/// one local [`SHUTDOWN_CUT_KIND`] row per request (`noted`, the request's
/// "cut" mark, guards it), naming no target. Nothing else: no lock, streak,
/// breaker, health or session change. A request no failure reaches before
/// the process exits gets its row from [`ProxyState::record_cut_requests`].
pub(crate) fn note_shutdown_cut(
    state: &ProxyState,
    caller: ErrorCaller,
    model: &str,
    noted: &AtomicBool,
    msg: &str,
) {
    if noted.swap(true, Ordering::SeqCst) {
        return;
    }
    tracing::info!(model = %model, "in-flight request cut by the router's shutdown; not the upstream's failure");
    record_error(
        state,
        caller,
        ErrorProvenance::Local,
        model,
        None,
        None,
        SHUTDOWN_CUT_KIND,
        msg,
    );
}

/// Whether a failure `msg` is the router's own shutdown: always once it
/// stopped its harnesses; while it is only stopping, for a `harness`
/// attempt's death alone (see
/// [`ShutdownFlag::cuts_harness`](pill_router_core::shutdown::ShutdownFlag::cuts_harness)).
/// An HTTP upstream's text is never read for it.
pub(crate) fn shutdown_cuts(state: &ProxyState, harness: bool, msg: &str) -> bool {
    if harness {
        state.shutdown.cuts_harness(msg)
    } else {
        state.shutdown.is_set()
    }
}

/// The answer to a request the router's shutdown cut before any byte of it
/// went out: a retryable `503` that closes the connection, so the client
/// retries on the process that serves now.
pub(crate) fn shutdown_cut_response(client: ApiDialect) -> Response {
    let mut resp = error_response(
        client,
        StatusCode::SERVICE_UNAVAILABLE,
        "overloaded_error",
        SHUTDOWN_CUT_MSG,
    );
    let h = resp.headers_mut();
    h.insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    // HTTP/1 only: hyper strips it from an HTTP/2 answer (the server sends
    // GOAWAY there instead).
    h.insert(header::CONNECTION, HeaderValue::from_static("close"));
    resp
}

// ---------------------------------------------------------------- sources

/// One unit read from an upstream: raw bytes (when the upstream is HTTP) and the
/// neutral events they decode to.
pub(crate) struct Chunk {
    raw: Option<Bytes>,
    events: Vec<StreamEvent>,
    /// Output bytes the decoder had read but not handed out by the end of
    /// the chunk ([`Decoder::held_output_bytes`]).
    held: usize,
    /// The same as each usage report among `events` was read, in their
    /// order: the report covers those bytes too. Empty for a source that
    /// holds nothing back.
    held_at_usage: Vec<usize>,
    /// The `redacted_thinking` data read ([`Decoder::take_redacted`]).
    redacted: Vec<String>,
}

impl Chunk {
    /// A chunk of a source that holds nothing back.
    fn new(raw: Option<Bytes>, events: Vec<StreamEvent>) -> Self {
        Self {
            raw,
            events,
            held: 0,
            held_at_usage: Vec::new(),
            redacted: Vec::new(),
        }
    }

    /// Decode `frame` into the chunk.
    fn decode(&mut self, decoder: &mut dyn Decoder, frame: &SseFrame) {
        let events = decoder.frame(frame);
        // A usage report comes last in its frame, after all output.
        let reports = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::Usage { .. }))
            .count();
        self.held_at_usage
            .extend(std::iter::repeat_n(decoder.held_output_bytes(), reports));
        self.events.extend(events);
        self.redacted.extend(decoder.take_redacted());
    }
}

/// Re-read the kind of each in-stream error with the client-controlled
/// model names in `mask` masked out of its text
/// ([`crate::canonical::reclassify_stream_error`]): a decoder classifies
/// the raw text, where an echoed `claude-quota` reads as a quota.
fn remask_errors(mut events: Vec<StreamEvent>, mask: &[String]) -> Vec<StreamEvent> {
    if mask.is_empty() {
        return events;
    }
    let ids: Vec<&str> = mask.iter().map(String::as_str).collect();
    for ev in &mut events {
        if let StreamEvent::Error { kind, message } = ev {
            *kind = crate::canonical::reclassify_stream_error(*kind, message, &ids);
        }
    }
    events
}

/// How the errors inside a reply are read, once and before anything else in
/// the router sees them: the failover, the locks, the error log and the client
/// all go by what [`ReplyErrors::settle`] makes of them.
#[derive(Default)]
pub(crate) struct ReplyErrors {
    /// Client-controlled model names masked out of an error's text before it
    /// is read as a limit ([`remask_errors`]).
    mask: Vec<String>,
    /// The reply of a Grok account asked directly: xAI's own rules decide
    /// ([`grok_direct::settle_error`]), by what the attempt was sent with.
    grok: Option<grok_direct::Asked>,
}

impl ReplyErrors {
    fn settle(&self, events: Vec<StreamEvent>) -> Vec<StreamEvent> {
        let mut events = remask_errors(events, &self.mask);
        if let Some(asked) = &self.grok {
            for ev in &mut events {
                if let StreamEvent::Error { kind, message } = ev {
                    (*kind, *message) =
                        grok_direct::settle_error(*kind, message, &self.mask, asked);
                }
            }
        }
        events
    }
}

pub(crate) enum Source {
    Sse {
        body: BoxStream<'static, Result<Bytes, reqwest::Error>>,
        parser: SseParser,
        decoder: Box<dyn Decoder>,
        done: bool,
        idle: std::time::Duration,
        errors: ReplyErrors,
    },
    Json {
        body: Option<BoxStream<'static, Result<Bytes, reqwest::Error>>>,
        dialect: ApiDialect,
        idle: std::time::Duration,
        errors: ReplyErrors,
    },
    Events(CanonicalStream),
}

impl Source {
    async fn next(&mut self) -> Option<Result<Chunk, String>> {
        match self {
            Source::Sse {
                body,
                parser,
                decoder,
                done,
                idle,
                errors,
            } => {
                if *done {
                    return None;
                }
                let next = match tokio::time::timeout(*idle, body.next()).await {
                    Ok(n) => n,
                    Err(_) => {
                        *done = true;
                        return Some(Err(format!("upstream stream idle for {}s", idle.as_secs())));
                    }
                };
                match next {
                    Some(Ok(bytes)) => {
                        let mut chunk = Chunk::new(None, Vec::new());
                        for f in parser.push(&bytes) {
                            chunk.decode(decoder.as_mut(), &f);
                        }
                        // Also when the read completed no frame: what was
                        // held before it still is.
                        chunk.held = decoder.held_output_bytes();
                        if parser.overflowed() {
                            *done = true;
                            return Some(Err("upstream SSE frame too large".into()));
                        }
                        chunk.raw = Some(bytes);
                        chunk.events = errors.settle(chunk.events);
                        Some(Ok(chunk))
                    }
                    Some(Err(e)) => {
                        *done = true;
                        Some(Err(format!("upstream stream error: {e}")))
                    }
                    None => {
                        *done = true;
                        let mut chunk = Chunk::new(None, Vec::new());
                        if let Some(f) = parser.finish() {
                            chunk.decode(decoder.as_mut(), &f);
                        }
                        chunk.events.extend(decoder.finish());
                        chunk.held = decoder.held_output_bytes();
                        if chunk.events.is_empty() {
                            None
                        } else {
                            chunk.events = errors.settle(chunk.events);
                            Some(Ok(chunk))
                        }
                    }
                }
            }
            Source::Json {
                body,
                dialect,
                idle,
                errors,
            } => {
                let mut b = body.take()?;
                let mut buf = Vec::new();
                loop {
                    let chunk = match tokio::time::timeout(*idle, b.next()).await {
                        Ok(Some(c)) => c,
                        Ok(None) => break,
                        Err(_) => {
                            return Some(Err(format!(
                                "upstream body idle for {}s",
                                idle.as_secs()
                            )));
                        }
                    };
                    match chunk {
                        Ok(c) => {
                            if buf.len() + c.len() > MAX_JSON_BODY {
                                return Some(Err("upstream JSON body too large".into()));
                            }
                            buf.extend_from_slice(&c);
                        }
                        Err(e) => return Some(Err(format!("upstream body error: {e}"))),
                    }
                }
                let v: Value = match serde_json::from_slice(&buf) {
                    Ok(v) => v,
                    Err(e) => return Some(Err(format!("upstream returned invalid JSON: {e}"))),
                };
                let mut chunk = Chunk::new(
                    Some(Bytes::from(buf)),
                    errors.settle(dialect::decode_json(*dialect, &v)),
                );
                chunk.redacted = dialect::redacted_in_json(*dialect, &v);
                Some(Ok(chunk))
            }
            Source::Events(s) => match s.next().await? {
                Ok(ev) => Some(Ok(Chunk::new(None, vec![ev]))),
                Err(e) => Some(Ok(Chunk::new(
                    None,
                    vec![StreamEvent::Error {
                        kind: e.kind(),
                        message: e.to_string(),
                    }],
                ))),
            },
        }
    }

    /// Payload bytes the decoder read but has not handed out yet.
    fn held_bytes(&self) -> usize {
        match self {
            Source::Sse { decoder, .. } => decoder.held_bytes(),
            Source::Json { .. } | Source::Events(_) => 0,
        }
    }

    /// Hold no event back from now on; what was held so far, if anything.
    fn stop_holding(&mut self) -> Option<Chunk> {
        let Source::Sse { decoder, .. } = self else {
            return None;
        };
        let events = decoder.stop_holding();
        (!events.is_empty()).then(|| Chunk::new(None, events))
    }

    fn body_kind(&self) -> BodyKind {
        match self {
            Source::Sse { .. } => BodyKind::Sse,
            Source::Json { .. } => BodyKind::Json,
            Source::Events(_) => BodyKind::Unknown,
        }
    }
}

enum Peek {
    Committed {
        buffered: Vec<Chunk>,
        /// When the reply committed (`CommitDiag`'s ttft).
        ttft_ms: f64,
        /// When its first real output ([`StreamEvent::is_output`]) came, if
        /// the peek saw it: a commit on keepalives alone leaves it unset.
        first_output_ms: Option<f64>,
        /// Set when the reply streamed no content but stopped on its token
        /// budget after spending output tokens (see
        /// [`EmptyInfo::is_token_budget_stop`]): its metadata, for the log.
        budget_stop: Option<EmptyInfo>,
    },
    Failed {
        kind: ErrorKind,
        message: String,
    },
    /// The body ended without progress (see [`EmptyInfo::decoded`]).
    Empty(EmptyInfo),
}

/// An attempt's clock at commit (see [`Peek::Committed`]).
struct CommitTiming {
    /// When the attempt was sent.
    started: tokio::time::Instant,
    /// When it committed.
    ttft_ms: f64,
    /// When its first real output came, if the peek saw it.
    first_output_ms: Option<f64>,
}

/// Upstream response headers that may carry the upstream's request id.
const REQUEST_ID_HEADERS: [&str; 3] = ["request-id", "x-request-id", "anthropic-request-id"];
/// Longest upstream request id or stop reason kept in a diagnostic.
const MAX_DIAG_ID: usize = 128;

/// What an empty completion looked like, for logs and error events. It holds
/// only metadata: never prompt text, body bytes, tokens or credentials.
#[derive(Debug, Clone, PartialEq)]
struct EmptyInfo {
    /// The body held at least one protocol event (a real, content-free
    /// completion) rather than bytes that are not an API response at all
    /// (an HTML page, an empty body).
    decoded: bool,
    /// The last stop reason the upstream sent.
    stop_reason: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    body_kind: BodyKind,
    /// Raw body bytes received.
    buffered_bytes: usize,
    /// Kinds of the decoded events, each once, in arrival order.
    event_kinds: Vec<&'static str>,
    upstream_request_id: Option<String>,
}

impl EmptyInfo {
    fn from_buffered(buffered: &[Chunk], body_kind: BodyKind) -> Self {
        let mut info = EmptyInfo {
            decoded: false,
            stop_reason: None,
            input_tokens: None,
            output_tokens: None,
            body_kind,
            buffered_bytes: buffered
                .iter()
                .map(|c| c.raw.as_ref().map_or(0, Bytes::len))
                .sum(),
            event_kinds: Vec::new(),
            upstream_request_id: None,
        };
        for ev in buffered.iter().flat_map(|c| &c.events) {
            // JSON decoders open every object with a synthesized MessageStart, so only
            // an event beyond it (Usage, Stop, ...) shows the body was an API response.
            info.decoded |= !matches!(ev, StreamEvent::MessageStart { .. });
            let kind = event_kind(ev);
            if !info.event_kinds.contains(&kind) {
                info.event_kinds.push(kind);
            }
            match ev {
                StreamEvent::Stop { reason } => info.stop_reason = sanitize_diag(reason),
                StreamEvent::Usage { usage } => {
                    let max = |a: Option<u64>, b: u64| Some(a.map_or(b, |a| a.max(b)));
                    info.input_tokens = max(info.input_tokens, usage.input_tokens);
                    info.output_tokens = max(info.output_tokens, usage.output_tokens);
                }
                _ => {}
            }
        }
        info
    }

    /// A real API reply that spent output tokens and stopped on its token
    /// budget: a truncation the caller must see (`max_tokens` / `length`),
    /// not an empty completion to retry elsewhere. The tokens may be hidden
    /// reasoning or a single token of a `max_tokens: 1` probe. Without any
    /// output tokens reported it stays an empty completion.
    fn is_token_budget_stop(&self) -> bool {
        self.decoded
            && self.stop_reason.as_deref() == Some("max_tokens")
            && self.output_tokens.is_some_and(|n| n > 0)
    }

    /// ` (stop_reason=..., output_tokens=..., body=..., bytes=..., request_id=...)`,
    /// omitting what is unknown; empty when nothing is known. `with_body`:
    /// the target answered with a byte body (an HTTP target, not a harness).
    fn suffix(&self, with_body: bool) -> String {
        let mut parts = Vec::new();
        if let Some(r) = &self.stop_reason {
            parts.push(format!("stop_reason={r}"));
        }
        if let Some(n) = self.output_tokens {
            parts.push(format!("output_tokens={n}"));
        }
        if with_body {
            parts.push(format!("body={}", body_label(self.body_kind)));
            parts.push(format!("bytes={}", self.buffered_bytes));
        }
        if let Some(id) = &self.upstream_request_id {
            parts.push(format!("request_id={id}"));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(" ({})", parts.join(", "))
        }
    }
}

fn body_label(kind: BodyKind) -> &'static str {
    match kind {
        BodyKind::Sse => "sse",
        BodyKind::Json => "json",
        BodyKind::Unknown => "unknown",
    }
}

fn event_kind(ev: &StreamEvent) -> &'static str {
    match ev {
        StreamEvent::MessageStart { .. } => "message_start",
        StreamEvent::TextDelta { .. } => "text_delta",
        StreamEvent::ThinkingDelta { .. } => "thinking_delta",
        StreamEvent::SignatureDelta { .. } => "signature_delta",
        StreamEvent::ToolCallStart { .. } => "tool_call_start",
        StreamEvent::ToolCallDelta { .. } => "tool_call_delta",
        StreamEvent::ImageOutput { .. } => "image_output",
        StreamEvent::Usage { .. } => "usage",
        StreamEvent::Stop { .. } => "stop",
        StreamEvent::Error { .. } => "error",
        StreamEvent::RawItem { .. } => "raw_item",
        StreamEvent::RefusalDelta { .. } => "refusal_delta",
        StreamEvent::Progress => "progress",
        StreamEvent::Keepalive => "keepalive",
    }
}

/// Printable ASCII only (no spaces), at most [`MAX_DIAG_ID`] characters;
/// `None` when nothing is left.
fn sanitize_diag(s: &str) -> Option<String> {
    let clean: String = s
        .chars()
        .filter(char::is_ascii_graphic)
        .take(MAX_DIAG_ID)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

/// The upstream's own request id, from the first header that carries one.
fn upstream_request_id(headers: &HeaderMap) -> Option<String> {
    REQUEST_ID_HEADERS.iter().find_map(|h| {
        headers
            .get(*h)
            .and_then(|v| v.to_str().ok())
            .and_then(sanitize_diag)
    })
}

/// Milliseconds since `started`.
fn elapsed_ms(started: tokio::time::Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// `reported` collects the usage reports read, for a caller dropped while it
/// waits here (see [`LeftCharge`]).
async fn peek(
    source: &mut Source,
    require_progress: bool,
    started: tokio::time::Instant,
    deadline: tokio::time::Instant,
    reported: &mut Usage,
) -> Peek {
    let mut buffered = Vec::new();
    let mut buffered_bytes = 0usize;
    let mut first_output_ms = None;
    // A whole JSON reply (compaction, web search) needs no progress event to
    // commit: the reply itself is its first output. Safe as a latency
    // sample: Compact and Search only reach OpenAI Responses upstreams,
    // which send no keepalives.
    let committed = |buffered, first_output_ms: Option<f64>, budget_stop| {
        let ttft_ms = elapsed_ms(started);
        Peek::Committed {
            buffered,
            ttft_ms,
            first_output_ms: first_output_ms.or((!require_progress).then_some(ttft_ms)),
            budget_stop,
        }
    };
    loop {
        let next = match tokio::time::timeout_at(deadline, source.next()).await {
            Ok(n) => n,
            Err(_) => {
                return Peek::Failed {
                    kind: ErrorKind::Transient,
                    message: TIMEOUT_PROGRESS.into(),
                };
            }
        };
        match next {
            None => {
                let has_body = buffered.iter().any(|c: &Chunk| {
                    c.raw
                        .as_ref()
                        .is_some_and(|r| !r.iter().all(u8::is_ascii_whitespace))
                });
                if !require_progress && has_body {
                    return committed(buffered, first_output_ms, None);
                }
                let info = EmptyInfo::from_buffered(&buffered, source.body_kind());
                if info.is_token_budget_stop() {
                    return committed(buffered, first_output_ms, Some(info));
                }
                return Peek::Empty(info);
            }
            Some(Err(e)) => {
                return Peek::Failed {
                    kind: ErrorKind::Transient,
                    message: e,
                };
            }
            Some(Ok(chunk)) => {
                let mut progressed = false;
                for ev in &chunk.events {
                    if let StreamEvent::Usage { usage } = ev {
                        reported.merge(usage);
                    }
                    if let StreamEvent::Error { kind, message } = ev
                        && !progressed
                    {
                        return Peek::Failed {
                            kind: *kind,
                            message: message.clone(),
                        };
                    }
                    if ev.is_progress() {
                        progressed = true;
                    }
                    if first_output_ms.is_none() && ev.is_output() {
                        first_output_ms = Some(elapsed_ms(started));
                    }
                }
                // Compaction output has no "progress" deltas: any non-error body commits.
                if !require_progress && !chunk.events.is_empty() {
                    progressed = true;
                }
                buffered_bytes +=
                    chunk.raw.as_ref().map(Bytes::len).unwrap_or(0) + chunk.events.len() * 64;
                buffered.push(chunk);
                // Bounded peek window: a long error-free preamble commits rather
                // than being held in memory indefinitely.
                if progressed || buffered_bytes > PEEK_MAX_BYTES {
                    return committed(buffered, first_output_ms, None);
                }
            }
        }
    }
}

// ---------------------------------------------------------------- tracker

/// Records usage, captures signatures and releases guards when the response ends.
struct Tracker {
    state: ProxyState,
    model: String,
    /// The target's key: usage rows and its latency sample.
    target: String,
    /// When the attempt was sent (the peek's clock).
    started: tokio::time::Instant,
    /// When the reply's first real output ([`StreamEvent::is_output`])
    /// came: its time to first output, the target's latency sample. Seeded
    /// from the peek; unset while only keepalives have come.
    first_output_ms: Option<f64>,
    /// Record the latency sample in [`Tracker::observe`] as the first output
    /// comes. Off for a drained (non-stream) reply: its sample is recorded
    /// only once the drain gives an answer the client gets.
    live_latency: bool,
    paid_pricing: Option<Pricing>,
    equiv_pricing: Option<Pricing>,
    caller_key: Option<String>,
    ns: SignatureNamespace,
    usage: Usage,
    images: u64,
    /// Output bytes of the events observed.
    output_bytes: u64,
    /// Output bytes read but still held back by the decoder: billed too if
    /// the reply ends before they are handed out.
    held_bytes: usize,
    /// Output bytes read by the last usage report with output tokens, handed
    /// out or held: it covers them.
    reported_bytes: u64,
    /// Input tokens to assume when none are reported.
    input_estimate: u64,
    /// The upstream is done with the reply: it ended, broke off or reported
    /// an error. Dropped before that, the client left.
    ended: bool,
    capture: SignatureCapture,
    /// The Grok account that answers directly: the encrypted reasoning in its
    /// reply goes back to it alone.
    grok_account: Option<String>,
    /// The message id the client received (`msg_...`, `chatcmpl-...`,
    /// `resp_...`), for joining the cache diagnostic log line with client
    /// transcripts.
    message_id: Option<String>,
    /// The client gets a translated reply: only the id the router's writer
    /// or assembler put on the wire is recorded, never one read off the
    /// upstream stream (see [`Tracker::note_client_message_id`]).
    translated: bool,
    /// Cache diagnostics of the committed reply (see [`crate::diagnostics`]).
    diag: CommitDiag,
    /// The attempt failed before any byte reached the client and the request
    /// moved on to another target: it is no served request, so it records
    /// only the usage it spent (and nothing when it spent none).
    failed_over: bool,
    _session: Option<SessionGuard>,
    _provider: Option<InFlightGuard>,
    _request: Option<RequestGuard>,
    /// Spend reservation + breaker probe; released only after `Drop` recorded
    /// the actual cost (fields drop after the `Drop` body).
    _admission: Option<Admission>,
}

impl Tracker {
    /// Take in all of a chunk: what the provider streamed is billed whether
    /// or not the client stays to read it.
    fn observe_chunk(&mut self, chunk: &Chunk) {
        let mut held_at_usage = chunk.held_at_usage.iter();
        for ev in &chunk.events {
            if matches!(ev, StreamEvent::Usage { .. }) {
                self.held_bytes = held_at_usage.next().copied().unwrap_or(0);
            }
            self.observe(ev);
        }
        for data in &chunk.redacted {
            self.capture
                .record_blob(data, self.ns, &self.state.signatures);
        }
        self.held_bytes = chunk.held;
    }

    /// Output bytes read since the last usage report.
    fn unreported_bytes(&self) -> u64 {
        (self.output_bytes + self.held_bytes as u64).saturating_sub(self.reported_bytes)
    }

    fn observe(&mut self, ev: &StreamEvent) {
        if self.first_output_ms.is_none() && ev.is_output() {
            let ms = elapsed_ms(self.started);
            self.first_output_ms = Some(ms);
            if self.live_latency {
                self.state.router.record_latency(&self.target, ms);
            }
        }
        match ev {
            StreamEvent::MessageStart { id: Some(id), .. } if !self.translated => {
                self.note_client_message_id(Some(id));
            }
            StreamEvent::Usage { usage } => {
                if usage.output_tokens > 0 {
                    self.reported_bytes = self.output_bytes + self.held_bytes as u64;
                }
                self.usage.merge(usage);
            }
            StreamEvent::ImageOutput { .. } => self.images += 1,
            StreamEvent::TextDelta { text }
            | StreamEvent::ThinkingDelta { text }
            | StreamEvent::RefusalDelta { text } => self.output_bytes += text.len() as u64,
            StreamEvent::ToolCallDelta { arguments, .. } => {
                self.output_bytes += arguments.len() as u64;
            }
            // Output without a neutral form: about one token.
            StreamEvent::Progress => self.output_bytes += BYTES_PER_TOKEN,
            StreamEvent::Error { .. } => self.ended = true,
            StreamEvent::SignatureDelta { signature } => {
                if let Some(id) = &self.grok_account {
                    let now = self.state.router.now();
                    let issued = &self.state.reasoning_issuer;
                    issued.record(signature, id, now);
                    // Removed meanwhile: nobody's, as what it issued before.
                    // Looked at only now, so a removal either shows here or
                    // has its own sweep still to come.
                    if self.state.config.current().account(id).is_none() {
                        issued.disown(id);
                    }
                }
            }
            _ => {}
        }
        self.capture.observe(ev, self.ns, &self.state.signatures);
    }

    /// Record the message id the client received (the first valid one wins).
    fn note_client_message_id(&mut self, id: Option<&str>) {
        if self.message_id.is_some() {
            return;
        }
        if let Some(id) = id.filter(|id| crate::cache_diag::valid_message_id(id)) {
            self.message_id = Some(id.to_string());
        }
    }
}

impl Tracker {
    /// One structured log line and one [`crate::cache_diag::CacheDiagRing`]
    /// entry per served, non-private reply: diagnostic digests and enums,
    /// token counts and the client-visible message id only. A failed-over
    /// attempt is no served reply, so it reports nothing.
    fn report_cache_diag(&self) {
        if self.failed_over || self.diag.private {
            return;
        }
        let d = &self.diag;
        let u = &self.usage;
        // The time to first output once known, else the commit time.
        let ttft_ms = self
            .first_output_ms
            .map_or(d.ttft_ms, |ms| ms.max(0.0).round() as u64);
        self.state
            .cache_diag_ring
            .push(crate::cache_diag::CacheDiagEntry {
                message_id: self.message_id.clone(),
                at_ms: self.state.clock.now().timestamp_millis(),
                model: self.model.clone(),
                cache_cohort: d.cache_cohort.clone(),
                route_switch_reason: d.route_switch_reason.as_str().to_string(),
                transport: d.transport.as_str().to_string(),
                mode: d.mode.to_string(),
                prefix_hash: d.prefix_hash.clone(),
                breakpoint_hashes: d.breakpoint_hashes.clone(),
                prev_prefix_match: d
                    .prev_prefix_match
                    .unwrap_or(diagnostics::PrevPrefixMatch::None)
                    .as_str()
                    .to_string(),
                sanitizer_modified: d.sanitizer_modified,
                session_source: d.session_source.unwrap_or("none").to_string(),
                cache_read_tokens: u.cache_read_tokens,
                cache_write_tokens: u.cache_write_tokens,
                cache_write_5m_tokens: u.cache_write_5m_tokens.unwrap_or(0),
                cache_write_1h_tokens: u.cache_write_1h_tokens.unwrap_or(0),
                input_tokens: u.input_tokens,
                output_tokens: u.output_tokens,
                ttft_ms,
                wait_ms: d.wait_ms,
            });
        tracing::info!(
            target: "pill_router::cache_diag",
            message_id = self.message_id.as_deref().unwrap_or(""),
            model = %self.model,
            cache_cohort = %d.cache_cohort,
            org_cohort = d.org_cohort.as_deref().unwrap_or(""),
            route_switch_reason = d.route_switch_reason.as_str(),
            transport = d.transport.as_str(),
            mode = d.mode,
            prefix_hash = d.prefix_hash.as_deref().unwrap_or(""),
            breakpoint_hashes = d.breakpoint_hashes.as_deref().unwrap_or(""),
            prev_prefix_match = d.prev_prefix_match.map(|m| m.as_str()).unwrap_or(""),
            sanitizer_modified = d.sanitizer_modified,
            session_source = d.session_source.unwrap_or("none"),
            cache_read_tokens = self.usage.cache_read_tokens,
            cache_write_tokens = self.usage.cache_write_tokens,
            cache_write_5m_tokens = ?self.usage.cache_write_5m_tokens,
            cache_write_1h_tokens = ?self.usage.cache_write_1h_tokens,
            input_tokens = self.usage.input_tokens,
            output_tokens = self.usage.output_tokens,
            ttft_ms,
            wait_ms = d.wait_ms,
            speed = d.speed_used.unwrap_or(""),
            "cache diagnostic"
        );
    }
}

impl Drop for Tracker {
    fn drop(&mut self) {
        self.report_cache_diag();
        if self.failed_over && self.usage == Usage::default() && self.images == 0 {
            return;
        }
        let unreported = self.unreported_bytes();
        // Billed though never reported: output without a usage report, or a
        // reply the client left, even before its first output.
        if (unreported > 0 || !self.ended)
            && !self.failed_over
            && self.paid_pricing.as_ref().is_some_and(Pricing::is_priced)
        {
            assume_unreported(&mut self.usage, unreported, self.input_estimate);
        }
        let actual = self
            .paid_pricing
            .as_ref()
            .map(|p| cost_usd(p, &self.usage) + p.per_image * self.images as f64)
            .unwrap_or(0.0);
        let equiv = if self.paid_pricing.is_some() {
            actual
        } else {
            self.equiv_pricing
                .as_ref()
                .map(|p| cost_usd(p, &self.usage) + p.per_image * self.images as f64)
                .unwrap_or(0.0)
        };
        let rec = UsageRecord {
            ts: self.state.clock.now(),
            model: self.model.clone(),
            target: self.target.clone(),
            requests: u64::from(!self.failed_over),
            input_tokens: self.usage.input_tokens,
            output_tokens: self.usage.output_tokens,
            reasoning_tokens: self.usage.reasoning_tokens,
            cache_read_tokens: self.usage.cache_read_tokens,
            cache_write_tokens: self.usage.cache_write_tokens,
            api_equiv_usd: equiv,
            actual_api_usd: actual,
            bucket_delta_pct: 0.0,
        };
        record_spend(&self.state, self.caller_key.as_deref(), rec);
    }
}

/// Write one request's usage row, and what it cost to its API key. An amount
/// that is no real one (not finite, or negative) is recorded as $0: added to
/// a total, it would stay there and close or lift a cap for good.
pub(crate) fn record_spend(state: &ProxyState, caller_key: Option<&str>, mut rec: UsageRecord) {
    for usd in [&mut rec.actual_api_usd, &mut rec.api_equiv_usd] {
        if !usd.is_finite() || *usd < 0.0 {
            tracing::warn!(
                target = %rec.target,
                model = %rec.model,
                usd = *usd,
                "the cost of a request is not a valid amount: recorded as $0"
            );
            *usd = 0.0;
        }
    }
    if let Err(e) = state.ledger.record(&rec) {
        tracing::warn!(error = %e, "failed to record usage");
    }
    if let Some(k) = caller_key
        && rec.actual_api_usd > 0.0
        && let Err(e) = state.db.add_api_key_spend(k, rec.actual_api_usd, rec.ts)
    {
        tracing::warn!(error = %e, "failed to record an API key's spend");
    }
}

/// Add to `u` what a provider billed without reporting it: `output_bytes`
/// streamed since its last report and, if it reported no input at all,
/// `input_tokens`.
///
/// Zeros count as no report: a stream starts with them as a placeholder (this
/// router's own Anthropic writer sends `"input_tokens": 0` in
/// `message_start`), and no real request has neither input nor cache tokens.
/// Taken at their word, a client leaving early would be charged nothing.
fn assume_unreported(u: &mut Usage, output_bytes: u64, input_tokens: u64) {
    u.output_tokens = u
        .output_tokens
        .saturating_add(output_bytes.div_ceil(BYTES_PER_TOKEN));
    if (u.input_tokens, u.cache_read_tokens, u.cache_write_tokens) == (0, 0, 0) {
        u.input_tokens = input_tokens;
    }
}

/// Charges a paid attempt whose client leaves before the provider's answer is
/// known (before a [`Tracker`] exists; for images, at any time). The provider
/// bills it all the same, so when this is dropped, with the request on its way
/// upstream and the attempt not [`settled`](Self::settled), it records:
/// - text: the usage reported so far, else the request's own size as input.
///   Output nobody saw is not guessed;
/// - images: the price of every image asked for.
///
/// A provider without prices bills nothing, so nothing is recorded for it.
///
/// Declare it after the attempt's [`Admission`], so that it drops, and
/// records, before the hold is released.
pub(crate) struct LeftCharge {
    state: ProxyState,
    model: String,
    target: String,
    pricing: Pricing,
    caller_key: Option<String>,
    usage: Usage,
    input_estimate: u64,
    images: u64,
    /// The request's body started to go out on a connection.
    sent: Arc<AtomicBool>,
    settled: bool,
}

impl LeftCharge {
    /// For a text request of about `input_tokens`, or one of `images` images.
    pub(crate) fn new(
        state: &ProxyState,
        p: &ApiProviderConfig,
        model: &str,
        caller: Option<&CallerIdentity>,
        input_tokens: u64,
        images: u64,
    ) -> Self {
        Self {
            state: state.clone(),
            model: model.to_string(),
            target: api_key(&p.id),
            pricing: p.pricing.clone(),
            caller_key: caller.and_then(|c| c.api_key_id.clone()),
            usage: Usage::default(),
            input_estimate: input_tokens,
            images,
            sent: Arc::default(),
            settled: false,
        }
    }

    /// `body` for the request, noting when it starts to go out: nothing is
    /// charged for a client that left while the router was still connecting.
    pub(crate) fn body(&self, body: Vec<u8>) -> reqwest::Body {
        let sent = self.sent.clone();
        reqwest::Body::wrap(
            Full::new(Bytes::from(body))
                .inspect_frame(move |_| sent.store(true, Ordering::Relaxed)),
        )
    }

    /// The attempt has its answer (or failed): whoever handles that records
    /// what it cost, if anything.
    pub(crate) fn settled(&mut self) {
        self.settled = true;
    }
}

impl Drop for LeftCharge {
    fn drop(&mut self) {
        if self.settled || !self.sent.load(Ordering::Relaxed) || !self.pricing.is_priced() {
            return;
        }
        assume_unreported(&mut self.usage, 0, self.input_estimate);
        let u = &self.usage;
        let usd = cost_usd(&self.pricing, u) + self.pricing.per_image * self.images as f64;
        let rec = UsageRecord {
            ts: self.state.clock.now(),
            model: self.model.clone(),
            target: self.target.clone(),
            requests: 1,
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            reasoning_tokens: u.reasoning_tokens,
            cache_read_tokens: u.cache_read_tokens,
            cache_write_tokens: u.cache_write_tokens,
            api_equiv_usd: usd,
            actual_api_usd: usd,
            bucket_delta_pct: 0.0,
        };
        record_spend(&self.state, self.caller_key.as_deref(), rec);
    }
}

// ---------------------------------------------------------------- attempts

enum Outcome {
    Done(Response),
    Next(String),
    Client(Response),
    /// The target finished its stream without any output. Not the target's
    /// fault: it is neither locked nor counted as a failure.
    Empty(String),
    /// The account's plan does not include the requested model (an HTTP 400
    /// scoped to this account and model). Failover moves to the next
    /// account; `response` is the client-formatted 400, returned only when
    /// no target of the route can serve the model (see
    /// [`model_unsupported_everywhere`]). `reason` is short and fixed, never
    /// upstream text.
    ModelUnsupported {
        response: Response,
        reason: String,
    },
    /// Anthropic refused a Claude Code account's raw HTTP OAuth transport
    /// with its terse 429 on a request the ACP harness cannot take over
    /// (client-side `tools`, compaction, a body that does not parse to the
    /// neutral form) or refused as invalid. Not the account's fault: it is
    /// neither locked nor counted as a failure, and every other Claude Code
    /// HTTP OAuth account would refuse the same request, so failover skips
    /// them.
    /// `reason` is short and fixed, never upstream text. `answer` is what the
    /// harness path said of the request, when it was asked and refused it:
    /// the client's reply if nothing else serves the request.
    OAuthTransportRefused {
        reason: String,
        answer: Option<Response>,
    },
    /// The caller stopped reading its reply: answered as it is, with no
    /// verdict on the target and no other target tried.
    CallerStalled(Response),
    /// The target would get the request through a translation or a harness
    /// that cannot carry its non-image media (the translate-time safety
    /// net behind the plan-time media filter): a `media_unsupported` skip
    /// with no lock, breaker, error row or health effect. Never a silent
    /// drop.
    MediaUnsupported,
}

/// Why a [`Outcome::OAuthTransportRefused`] happened, for the error ledger and
/// as the failover loop's last error.
const OAUTH_TRANSPORT_REFUSED: &str = "Anthropic refused HTTP OAuth with a terse 429 on a request \
     shape the ACP harness cannot take over; skipped remaining Claude HTTP OAuth accounts \
     without locking";

/// How the client response is produced from the upstream.
enum Mode {
    /// Forward upstream bytes verbatim.
    Passthrough,
    /// Re-encode events for the client dialect.
    Translate,
}

#[derive(Clone)]
struct Target<'a> {
    key: String,
    upstream_dialect: Option<ApiDialect>,
    upstream_model: String,
    api: Option<&'a ApiProviderConfig>,
    account: Option<&'a AccountConfig>,
}

impl Target<'_> {
    /// Whether this is a Grok account asked directly, not through its CLI
    /// (a harness target has no upstream dialect).
    fn is_direct_grok(&self) -> bool {
        self.upstream_dialect.is_some()
            && self
                .account
                .is_some_and(|a| a.provider == SubscriptionProvider::Grok)
    }

    /// Expected producing family of this target's responses.
    fn family(&self) -> pill_router_core::ModelFamily {
        producing_family(
            &self.upstream_model,
            self.upstream_dialect,
            self.account.map(|a| a.provider),
        )
    }

    /// Key its replies' reported family is remembered under, for an API
    /// provider's model id that names no known family (a deployment name the
    /// host's customer chose), on the wires that carry opaque reasoning.
    /// `None` for any other target: its id or its account says enough.
    fn report_key(&self) -> Option<String> {
        let carries_reasoning = matches!(
            self.upstream_dialect,
            Some(ApiDialect::AnthropicMessages | ApiDialect::OpenaiResponses)
        );
        (self.api.is_some()
            && carries_reasoning
            && pill_router_core::ModelFamily::classify(&self.upstream_model)
                == pill_router_core::ModelFamily::Other)
            .then(|| {
                signature_key(&format!(
                    "target\u{0}{}\u{0}{}",
                    self.key, self.upstream_model
                ))
            })
    }

    /// [`Self::family`], by what its replies last reported when its id does
    /// not tell.
    fn family_seen(
        &self,
        ns: SignatureNamespace,
        signatures: &ThoughtSignatureStore,
    ) -> pill_router_core::ModelFamily {
        self.report_key()
            .and_then(|key| signatures.target_family(ns, &key))
            .unwrap_or_else(|| self.family())
    }
}

/// A send whose first-progress deadline passed before response headers came
/// (or before it was sent at all: see [`send`]).
const TIMEOUT_HEADERS: &str = "timed out waiting for upstream response headers";
/// A peek whose first-progress deadline passed before any output.
const TIMEOUT_PROGRESS: &str = "timed out waiting for upstream progress";
/// A 2xx whose first-progress deadline passed before its body could be sniffed.
const TIMEOUT_BODY: &str = "timed out waiting for the upstream body";
/// A harness session that did not start before its first-progress deadline.
const TIMEOUT_HARNESS_START: &str = "timed out starting the harness session";
/// The request deadline passed while remote media were being fetched.
const TIMEOUT_MEDIA_PREFETCH: &str = "timed out fetching remote media";

/// Whether an attempt failed because its first-progress wait ran out: no
/// status, and one of the router's own timeout texts. Any other failure
/// (a status, an upstream error event, a broken connection) is the
/// target's answer, even when it is handled after the request deadline.
fn is_wait_timeout(status: Option<StatusCode>, msg: &str) -> bool {
    status.is_none()
        && [
            TIMEOUT_HEADERS,
            TIMEOUT_PROGRESS,
            TIMEOUT_BODY,
            TIMEOUT_HARNESS_START,
        ]
        .contains(&msg)
}

/// Result of a single HTTP send.
enum Sent {
    Ok(reqwest::Response),
    Status(StatusCode, HeaderMap, String),
    Network(String),
}

async fn send(
    state: &ProxyState,
    to: Destination,
    url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
    deadline: tokio::time::Instant,
    left: Option<&mut LeftCharge>,
) -> Sent {
    // A deadline already past (a one-shot retry, the next API key or the
    // resend after a 401 refresh that ran past the request deadline) sends
    // nothing: `timeout_at` polls its future once before it checks the
    // clock, and that poll may already write the request upstream.
    if tokio::time::Instant::now() >= deadline {
        return Sent::Network(TIMEOUT_HEADERS.into());
    }
    let mut rb = match state.http.post(to, url) {
        Ok(rb) => rb.header("content-type", "application/json"),
        Err(why) => return Sent::Network(why.to_string()),
    };
    for (k, v) in headers {
        rb = rb.header(k.as_str(), v.as_str());
    }
    let body = match &left {
        Some(l) => l.body(body),
        None => body.into(),
    };
    let fut = rb.body(body).send();
    let resp = match tokio::time::timeout_at(deadline, fut).await {
        Err(_) => return Sent::Network(TIMEOUT_HEADERS.into()),
        Ok(Err(e)) => return Sent::Network(error_text(e)),
        Ok(Ok(r)) => r,
    };
    if resp.status().is_success() {
        return Sent::Ok(resp);
    }
    // Rejected: nothing to charge, even if the client leaves during the read.
    if let Some(l) = left {
        l.settled();
    }
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers = resp.headers().clone();
    let text = read_error_body(resp, deadline).await;
    Sent::Status(status, headers, text)
}

/// Largest upstream error body read (the rest is dropped).
pub(crate) const MAX_ERROR_BODY: usize = 64 * 1024;

/// `text` cut to at most [`MAX_ERROR_BODY`] bytes, on a character boundary:
/// an error text read whole (images reads its bodies so) kept to what a
/// capped read would hold.
pub(crate) fn cap_error_text(text: &str) -> &str {
    let mut end = text.len().min(MAX_ERROR_BODY);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
/// Longest wait for an upstream error body.
const ERROR_BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Read an upstream error body, capped at [`MAX_ERROR_BODY`] bytes and bounded
/// by `min(deadline, now + 10s)`: a stalled error body can never hang the
/// request or pin a half-open breaker probe. Whatever arrived in time is kept.
pub(crate) async fn read_error_body(
    resp: reqwest::Response,
    deadline: tokio::time::Instant,
) -> String {
    let limit = deadline.min(tokio::time::Instant::now() + ERROR_BODY_TIMEOUT);
    let mut body = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while buf.len() < MAX_ERROR_BODY {
        match tokio::time::timeout_at(limit, body.next()).await {
            Ok(Some(Ok(chunk))) => {
                let take = chunk.len().min(MAX_ERROR_BODY - buf.len());
                buf.extend_from_slice(&chunk[..take]);
            }
            _ => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Longest retry hint honoured (anything larger is clamped).
const MAX_RETRY_HINT_SECS: f64 = 8.0 * 24.0 * 3600.0;

fn secs_to_duration(secs: f64) -> Option<ChronoDuration> {
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    Some(ChronoDuration::milliseconds(
        (secs.min(MAX_RETRY_HINT_SECS) * 1000.0).round() as i64,
    ))
}

/// Parse `"13s"`, `"1.5s"`, `"500ms"`, `"2m"` or a bare number of seconds.
fn parse_duration_str(s: &str) -> Option<f64> {
    let s = s.trim();
    if let Some(v) = s.strip_suffix("ms") {
        return v.trim().parse::<f64>().ok().map(|ms| ms / 1000.0);
    }
    if let Some(v) = s.strip_suffix('s') {
        return v.trim().parse::<f64>().ok();
    }
    if let Some(v) = s.strip_suffix('m') {
        return v.trim().parse::<f64>().ok().map(|m| m * 60.0);
    }
    s.parse::<f64>().ok()
}

fn find_key<'v>(v: &'v Value, key: &str, depth: usize) -> Option<&'v Value> {
    if depth > 8 {
        return None;
    }
    match v {
        Value::Object(o) => o
            .get(key)
            .or_else(|| o.values().find_map(|x| find_key(x, key, depth + 1))),
        Value::Array(a) => a.iter().find_map(|x| find_key(x, key, depth + 1)),
        _ => None,
    }
}

/// Retry hint from an upstream error: `retry-after-ms`, `retry-after`
/// (seconds), Gemini `RetryInfo.retryDelay`, Codex `resets_in_seconds`.
pub(crate) fn retry_hint(h: &HeaderMap, body: &str) -> Option<ChronoDuration> {
    let hdr = |n: &str| h.get(n).and_then(|v| v.to_str().ok()).map(str::trim);
    if let Some(ms) = hdr("retry-after-ms").and_then(|v| v.parse::<f64>().ok()) {
        return secs_to_duration(ms / 1000.0);
    }
    if let Some(secs) = hdr(header::RETRY_AFTER.as_str()).and_then(|v| v.parse::<f64>().ok()) {
        return secs_to_duration(secs);
    }
    let v: Value = serde_json::from_str(body).ok()?;
    if let Some(d) = find_key(&v, "retryDelay", 0) {
        let secs = match d {
            Value::String(s) => parse_duration_str(s),
            Value::Number(n) => n.as_f64(),
            Value::Object(o) => {
                let secs = o.get("seconds").and_then(|x| {
                    x.as_f64()
                        .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
                });
                let nanos = o.get("nanos").and_then(Value::as_f64).unwrap_or(0.0);
                secs.map(|s| s + nanos / 1e9)
            }
            _ => None,
        };
        if let Some(secs) = secs {
            return secs_to_duration(secs);
        }
    }
    for key in ["resets_in_seconds", "retry_after_seconds"] {
        if let Some(n) = find_key(&v, key, 0).and_then(Value::as_f64) {
            return secs_to_duration(n);
        }
    }
    if let Some(n) = find_key(&v, "retry_after_ms", 0).and_then(Value::as_f64) {
        return secs_to_duration(n / 1000.0);
    }
    None
}

/// Whether an upstream `400` is a credit error (some providers answer an
/// empty balance with a 400, not a 402). Only the upstream's own credit code,
/// or a billing sentence that opens the error message, counts (see
/// [`is_explicit_credit_error`]); a validation error that echoes a client
/// field or value stays a client error.
pub(crate) fn is_credit_400(body: &str) -> bool {
    is_explicit_credit_error("", body)
}

/// What one request learnt about upstream credit across its targets, for the
/// all-targets-failed answer.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct CreditFailure {
    /// A target had credit, but not enough to reserve this request.
    pub reservation: bool,
    /// A target had no usable credit left.
    pub exhausted: bool,
    /// An upstream answered with HTTP 402.
    pub upstream_402: bool,
    /// Longest credit-breaker cooldown installed or still running.
    pub cooldown: Option<ChronoDuration>,
    /// Another target failed in a way a retry may get past (overload, rate
    /// limit, network), so the client is not told to stop retrying.
    pub had_retryable_failure: bool,
}

impl CreditFailure {
    pub(crate) fn any(&self) -> bool {
        self.reservation || self.exhausted
    }

    pub(crate) fn note(
        &mut self,
        kind: CreditWarningKind,
        upstream_status: Option<u16>,
        cooldown: Option<ChronoDuration>,
    ) {
        match kind {
            CreditWarningKind::LowCredit => self.reservation = true,
            CreditWarningKind::Exhausted => self.exhausted = true,
        }
        self.upstream_402 |= upstream_status == Some(402);
        if let Some(c) = cooldown {
            self.cooldown = Some(self.cooldown.map_or(c, |cur| cur.max(c)));
        }
    }

    /// Fold in what another target of the same request learnt.
    pub(crate) fn merge(&mut self, other: &CreditFailure) {
        self.reservation |= other.reservation;
        self.exhausted |= other.exhausted;
        self.upstream_402 |= other.upstream_402;
        self.had_retryable_failure |= other.had_retryable_failure;
        if let Some(c) = other.cooldown {
            self.cooldown = Some(self.cooldown.map_or(c, |cur| cur.max(c)));
        }
    }

    /// Fold in out-of-credit breakers that skipped this request's API
    /// targets outright (no attempt, so no note of their own).
    pub(crate) fn absorb_pool(&mut self, state: &ProxyState, cfg: &RouterConfig, plan: &RoutePlan) {
        for tier in &plan.tiers {
            let PlannedTierKind::Api { providers } = &tier.kind else {
                continue;
            };
            for id in providers {
                let Some(p) = cfg.api_provider(id) else {
                    continue;
                };
                let model = p.upstream_model(&plan.model);
                if let Some(sig) = state.pool.credit_signal(&p.id, model) {
                    self.note(sig.kind, sig.upstream_status, sig.cooldown);
                }
            }
        }
    }

    /// `Retry-After` seconds for an out-of-credit answer, within `5..=300`.
    pub(crate) fn retry_after_secs(&self) -> i64 {
        self.cooldown
            .map_or(CREDIT_EXHAUSTED_BASE_COOLDOWN_SECS, |c| {
                c.num_seconds() + i64::from(c.subsec_nanos() > 0)
            })
            .clamp(
                CREDIT_EXHAUSTED_MIN_COOLDOWN_SECS,
                CREDIT_EXHAUSTED_MAX_COOLDOWN_SECS,
            )
    }

    /// The client answer once every target failed and one of them for lack
    /// of upstream credit: a `503` that blames the upstream, never a raw
    /// `402` that reads as if the router itself were out of funds. `last`
    /// (any target's error, not only a credit one) is shown as
    /// [`credit_last_error`] says: no credentials, no account or provider
    /// names, bounded. `requested` is the model the client asked for,
    /// `canonical` the route's own id.
    pub(crate) fn response(
        &self,
        client: ApiDialect,
        cfg: &RouterConfig,
        requested: &str,
        canonical: &str,
        last: &str,
    ) -> Response {
        let last = credit_last_error(cfg, requested, canonical, last);
        let msg = if self.reservation {
            format!(
                concat!(
                    "an upstream provider does not have enough credit left to reserve this ",
                    "request (smaller requests can still go through); try fewer max_tokens ",
                    "or a shorter input. Last error: {}"
                ),
                last
            )
        } else {
            format!(
                concat!(
                    "an upstream provider is out of credit for this model; the router keeps ",
                    "serving other models and retries this one shortly. Last error: {}"
                ),
                last
            )
        };
        let mut resp = error_response(
            client,
            StatusCode::SERVICE_UNAVAILABLE,
            "overloaded_error",
            &msg,
        );
        let h = resp.headers_mut();
        if self.upstream_402 {
            h.insert(
                "x-pill-router-upstream-status",
                HeaderValue::from_static("402"),
            );
        }
        if self.reservation {
            h.insert(
                ROUTER_ERROR_HEADER,
                HeaderValue::from_static(CREDIT_RESERVATION_ERROR),
            );
            // Retrying the same request only helps where another target
            // failed for a passing reason.
            if !self.had_retryable_failure {
                h.insert("x-should-retry", HeaderValue::from_static("false"));
            }
        } else {
            h.insert(
                ROUTER_ERROR_HEADER,
                HeaderValue::from_static(CREDIT_EXHAUSTED_ERROR),
            );
            h.insert(
                header::RETRY_AFTER,
                HeaderValue::from(self.retry_after_secs()),
            );
        }
        resp
    }
}

/// Credit failures of one API provider's keys for one request.
#[derive(Debug, Default)]
pub(crate) struct KeyCredit {
    low: bool,
    none: bool,
    status: Option<StatusCode>,
    retry: Option<ChronoDuration>,
    /// The upstream's error message (not its JSON envelope).
    message: String,
}

impl KeyCredit {
    /// One key answered with a credit error.
    pub(crate) fn note(
        &mut self,
        kind: ErrorKind,
        status: Option<StatusCode>,
        headers: &HeaderMap,
        text: &str,
    ) {
        if kind == ErrorKind::CreditReservation {
            self.low = true;
        } else {
            self.none = true;
            self.retry = retry_hint(headers, text).or(self.retry);
        }
        if self.status != Some(StatusCode::PAYMENT_REQUIRED) {
            self.status = status.or(self.status);
        }
        self.message = extract_error_message(text);
    }

    /// Decide for the provider once it is done with this request.
    ///
    /// `complete`: every key answered with a credit (or auth) error. A
    /// reservation shortfall on any key then records a low-credit warning and
    /// nothing else: smaller requests and sibling models keep going, so no
    /// lock and no breaker. Otherwise an out-of-credit key records the
    /// warning and opens the breaker of this upstream model only (bounded,
    /// with a half-open probe after), never a provider-wide lock.
    ///
    /// Not `complete` (a later key failed for another reason): only a
    /// reservation shortfall is kept, as a warning; a partial out-of-credit
    /// verdict trips nothing.
    ///
    /// Returns the request's credit note and, when credit decided the
    /// provider, the failover message.
    pub(crate) fn finish(
        &self,
        state: &ProxyState,
        p: &ApiProviderConfig,
        upstream_model: &str,
        complete: bool,
    ) -> (CreditFailure, Option<String>) {
        let mut note = CreditFailure::default();
        let status = self.status.map(|s| s.as_u16());
        let (kind, cooldown, what) = if self.low {
            (
                CreditWarningKind::LowCredit,
                None,
                "lacks credit for this request",
            )
        } else if self.none && complete {
            let cooldown = state
                .pool
                .trip_credit_breaker(p, upstream_model, self.retry);
            (
                CreditWarningKind::Exhausted,
                Some(cooldown),
                "is out of credit",
            )
        } else {
            return (note, None);
        };
        state
            .pool
            .record_credit_warning(&p.id, kind, upstream_model, &self.message, status);
        note.note(kind, status, cooldown);
        (
            note,
            Some(format!("provider `{}` {what}: {}", p.id, self.message)),
        )
    }

    /// The provider is left early after a failure a retry may get past
    /// (overload, rate limit, network): settle what earlier keys said (see
    /// [`KeyCredit::finish`], not `complete`) and mark the request retryable.
    pub(crate) fn left_early(
        &self,
        state: &ProxyState,
        p: &ApiProviderConfig,
        upstream_model: &str,
    ) -> CreditFailure {
        let (mut note, _) = self.finish(state, p, upstream_model, false);
        note.had_retryable_failure = true;
        note
    }
}

/// A Claude Code quota rejection that names no model scope (a plain `429`
/// without unified rejection headers, or a harness quota error): when `model`
/// draws on one of the account's scoped weekly buckets and its general
/// windows are below [`SCOPED_FALLBACK_GENERAL_FULL_PCT`] (and `rl`, when
/// given, reports neither general window at 100%), only that bucket is
/// marked exhausted and its scope returned. The caller then skips the
/// account-wide lock. `None` leaves the rejection account-wide.
///
/// A rejected unified snapshot never reaches this fallback (the request path
/// only calls it when `rl` is absent or not a rejection; rejected headers
/// already decided the lock scope), so `rl` only contributes its window
/// utilizations. `sent_at` is when the refused request was sent.
fn scoped_quota_fallback(
    state: &ProxyState,
    account_id: &str,
    provider: SubscriptionProvider,
    model: &str,
    rl: Option<&UnifiedRateLimit>,
    sent_at: DateTime<Utc>,
    named_reset: Option<DateTime<Utc>>,
) -> Option<String> {
    if provider != SubscriptionProvider::ClaudeCode {
        return None;
    }
    let scope = infer_scoped_weekly_rejection(
        &state.router,
        account_id,
        Some(model),
        rl,
        SCOPED_FALLBACK_GENERAL_FULL_PCT,
    )?;
    if !scoped_weekly_matches_model(&scope, model) {
        return None;
    }
    mark_scoped_weekly_exhausted(
        &state.router,
        account_id,
        provider,
        &scope,
        sent_at,
        named_reset,
    );
    tracing::info!(
        account = %account_id,
        model,
        scope = %scope,
        "quota rejection matches this model's scoped weekly limit; only that model family is paused on this account"
    );
    Some(scope)
}

/// Error event kind for an upstream rejection: snake_case, matching the
/// harness and backend rows. Exhaustive on purpose, so a new variant must
/// pick its spelling here instead of inheriting a lowercased Debug name.
fn rejection_label(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::Transient => "transient",
        ErrorKind::QuotaExhausted => "quota_exhausted",
        ErrorKind::Auth => "auth",
        ErrorKind::Invalid => "invalid",
        ErrorKind::Other => "other",
        ErrorKind::CallerStalled => "caller_stalled",
        ErrorKind::CreditReservation => "credit_reservation",
        ErrorKind::CreditExhausted => "credit_exhausted",
    }
}

/// Classify a non-2xx upstream status.
fn classify_status(
    status: StatusCode,
    headers: &HeaderMap,
    body: &str,
    retry_statuses: &[u16],
    // Client-controlled model names, masked out of the body before its
    // text can promote a 429 to a quota.
    ids: &[&str],
) -> ErrorKind {
    let code = status.as_u16();
    if code == 401 || code == 403 {
        return ErrorKind::Auth;
    }
    // A 402 is always about the upstream's prepaid credit, never the request.
    if status == StatusCode::PAYMENT_REQUIRED {
        return classify_credit_body(body);
    }
    if status == StatusCode::BAD_REQUEST && is_credit_400(body) {
        return classify_credit_body(body);
    }
    if code == 429 {
        let unified_rejected = headers
            .get("anthropic-ratelimit-unified-status")
            .and_then(|v| v.to_str().ok())
            == Some("rejected");
        let text_kind = crate::canonical::classify_error_text_masking("", body, ids);
        return if unified_rejected || text_kind == ErrorKind::QuotaExhausted {
            ErrorKind::QuotaExhausted
        } else if matches!(
            text_kind,
            ErrorKind::CreditReservation | ErrorKind::CreditExhausted
        ) {
            text_kind
        } else {
            ErrorKind::Transient
        };
    }
    if matches!(code, 408 | 500 | 502 | 503 | 504 | 529)
        || retry_statuses.contains(&code)
        || status.is_server_error()
    {
        return ErrorKind::Transient;
    }
    ErrorKind::Invalid
}

fn apply_transforms(body: &mut Value, p: &ApiProviderConfig) {
    let Some(o) = body.as_object_mut() else {
        return;
    };
    let t = &p.transforms;
    if t.strip_thinking_fields {
        for k in ["thinking", "reasoning", "reasoning_effort", "include"] {
            o.remove(k);
        }
        if let Some(gc) = o.get_mut("generationConfig").and_then(Value::as_object_mut) {
            gc.remove("thinkingConfig");
        }
        // Anthropic's effort; sibling keys such as `format` stay.
        if let Some(oc) = o.get_mut("output_config").and_then(Value::as_object_mut) {
            oc.remove("effort");
            if oc.is_empty() {
                o.remove("output_config");
            }
        }
    }
    if let Some(tier) = &t.enforce_service_tier
        && p.dialect != ApiDialect::GeminiNative
    {
        o.insert("service_tier".into(), json!(tier));
    }
    for k in &t.drop_fields {
        o.remove(k);
    }
    if p.dialect == ApiDialect::OpenaiChat
        && let Some(max) = t.max_tool_calls_per_message.filter(|m| *m > 0)
    {
        dialect::openai_chat::split_oversized_tool_calls(body, max);
    }
}

/// Whether [`apply_transforms`] removes `thinking` from a body sent to `p`.
fn removes_thinking(p: &ApiProviderConfig) -> bool {
    p.transforms.strip_thinking_fields || drops(p, "thinking")
}

/// Apply `p`'s transforms to a built API body. `defaulted`: the router chose
/// its `max_tokens` (see [`Engine::upstream_body`]). Returns whether it still
/// did afterwards: a dropped `max_tokens` is the upstream's own default. When
/// the transforms removed Anthropic thinking from such a body, `max_tokens`
/// goes back to the model default without thinking room.
fn prepare_api_body(
    body: &mut Value,
    p: &ApiProviderConfig,
    upstream_model: &str,
    defaulted: bool,
) -> bool {
    let had_thinking = body.get("thinking").is_some();
    apply_transforms(body, p);
    let defaulted = defaulted && body.get("max_tokens").is_some_and(Value::is_u64);
    if defaulted
        && p.dialect == ApiDialect::AnthropicMessages
        && had_thinking
        && body.get("thinking").is_none()
    {
        body["max_tokens"] = json!(dialect::anthropic::default_max_tokens(upstream_model));
    }
    defaulted
}

/// `max_tokens` for the one retry after a credit-reservation 402 on a
/// router-chosen cap with no usable affordable count.
const DEFAULT_402_RETRY_MAX_TOKENS: u64 = 8_192;

/// Smallest affordable `max_tokens` worth retrying at.
const MIN_402_RETRY_MAX_TOKENS: u64 = 256;

/// Below this retry cap, an `xhigh` / `max` effort could spend all of it on
/// thinking and leave no answer, so the retry asks for less (see
/// [`credit_retry_body`]).
const RETRY_HIGH_EFFORT_MIN_TOKENS: u64 = 16_384;

/// The body to resend once after a credit-reservation error on a body whose
/// `max_tokens` the router chose, or `None` when no smaller cap is worth
/// trying.
///
/// The new cap is the affordable token count the error names when it is
/// below the current cap, else [`DEFAULT_402_RETRY_MAX_TOKENS`] when that is
/// below it. A named count under [`MIN_402_RETRY_MAX_TOKENS`] is not retried.
/// The effort steps down so that a higher effort never retries below a lower
/// one: under [`RETRY_HIGH_EFFORT_MIN_TOKENS`], `xhigh` / `max` become `high`;
/// at or under [`DEFAULT_402_RETRY_MAX_TOKENS`], `xhigh` / `max` / `high`
/// become `medium`. A thinking budget over half the new cap is
/// clamped to half of it (at least Anthropic's 1,024), so a defaulted
/// `medium` budget never leaves less answer room than a halved `high` one;
/// thinking is dropped when even that does not fit. `body` is left as is, so
/// the next key still gets the full default.
fn credit_retry_body(body: &Value, error_text: &str) -> Option<Value> {
    let current = body.get("max_tokens")?.as_u64()?;
    let cap = match credit_affordable_tokens(error_text) {
        Some(n) if n < MIN_402_RETRY_MAX_TOKENS => return None,
        Some(n) if n < current => n,
        _ if DEFAULT_402_RETRY_MAX_TOKENS < current => DEFAULT_402_RETRY_MAX_TOKENS,
        _ => return None,
    };
    let mut retry = body.clone();
    retry["max_tokens"] = json!(cap);
    if let Some(effort) = retry.pointer_mut("/output_config/effort") {
        let lower = match effort.as_str() {
            Some("xhigh" | "max" | "high") if cap <= DEFAULT_402_RETRY_MAX_TOKENS => Some("medium"),
            Some("xhigh" | "max") if cap < RETRY_HIGH_EFFORT_MIN_TOKENS => Some("high"),
            _ => None,
        };
        if let Some(e) = lower {
            *effort = json!(e);
        }
    }
    if let Some(b) = retry
        .pointer("/thinking/budget_tokens")
        .and_then(Value::as_u64)
        && b > cap / 2
    {
        if cap >= 2_048 {
            retry["thinking"]["budget_tokens"] = json!((cap / 2).max(1_024));
        } else if let Some(o) = retry.as_object_mut() {
            o.remove("thinking");
        }
    }
    Some(retry)
}

/// A one-shot retry at a supported reasoning effort (see [`effort_retry_body`]).
#[derive(Debug)]
struct EffortRetry {
    /// The request body with the effort rewritten.
    body: Value,
    /// The requested effort, lower-cased.
    from: String,
    /// The supported effort it is retried at.
    to: &'static str,
    /// Every effort the upstream named as supported, in canonical order
    /// (`none` included when listed).
    supported: Vec<&'static str>,
}

/// A reactive clamp retry in flight, settled once the retry answers.
struct PendingEffortClamp {
    from: String,
    to: &'static str,
    supported: Vec<&'static str>,
    /// The upstream error that named the supported efforts.
    error_text: String,
}

/// The body to resend once after an upstream `400` that rejects the
/// request's reasoning effort and names the efforts it supports; `None`
/// when the error is about anything else, names no usable list, or no safe
/// nearer effort exists.
///
/// Only the OpenAI chat `reasoning_effort` and responses `reasoning.effort`
/// fields are rewritten. The nearest supported effort in
/// [`CANONICAL_EFFORTS`](pill_router_core::catalog::CANONICAL_EFFORTS) order
/// wins, ties going up; thinking is never turned on (`none` is kept) nor off
/// (`none` is never picked), and an effort the list already holds is not
/// retried. `body` is left as is, so the next key starts from the request.
fn effort_retry_body(body: &Value, dialect: ApiDialect, error_text: &str) -> Option<EffortRetry> {
    let pointer = effort_pointer(dialect)?;
    let requested = body.pointer(pointer)?.as_str()?.to_ascii_lowercase();
    let message = extract_error_message(error_text);
    if !names_reasoning_effort(error_text, &message) {
        return None;
    }
    let mut supported = supported_efforts(&message);
    if supported.is_empty() {
        supported = supported_efforts(error_text);
    }
    let to = pick_clamped_effort(&requested, &supported)?;
    let mut retry = body.clone();
    *retry.pointer_mut(pointer)? = json!(to);
    supported.sort_unstable();
    supported.dedup();
    Some(EffortRetry {
        body: retry,
        from: requested,
        to,
        supported: supported
            .into_iter()
            .map(|r| pill_router_core::catalog::CANONICAL_EFFORTS[r])
            .collect(),
    })
}

/// The JSON pointer of the reasoning effort the clamp may rewrite in a
/// `dialect` body: OpenAI chat `reasoning_effort`, responses
/// `reasoning.effort`; `None` for every other dialect.
fn effort_pointer(dialect: ApiDialect) -> Option<&'static str> {
    match dialect {
        ApiDialect::OpenaiChat => Some("/reasoning_effort"),
        ApiDialect::OpenaiResponses => Some("/reasoning/effort"),
        ApiDialect::AnthropicMessages | ApiDialect::GeminiNative => None,
    }
}

/// Whether an upstream error is about the reasoning effort. A non-empty JSON
/// `param` alone decides; without one, the text must name it.
fn names_reasoning_effort(error_text: &str, message: &str) -> bool {
    const NAMES: [&str; 2] = ["reasoning_effort", "reasoning.effort"];
    let param = serde_json::from_str::<Value>(error_text.trim())
        .ok()
        .and_then(|v| {
            [v.pointer("/error/param"), v.get("param")]
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|p| p.trim().to_ascii_lowercase())
                .find(|p| !p.is_empty())
        });
    if let Some(p) = param {
        return NAMES.contains(&p.as_str());
    }
    let (m, raw) = (
        message.to_ascii_lowercase(),
        error_text.to_ascii_lowercase(),
    );
    NAMES.iter().any(|n| m.contains(n) || raw.contains(n))
}

/// Canonical effort ranks listed after `supported values` (optionally `are`
/// and `:`) up to the end of that clause, in order; empty when none. The
/// mark must start a word, so `unsupported values` never counts.
fn supported_efforts(text: &str) -> Vec<usize> {
    const MARK: &str = "supported values";
    let lower = text.to_ascii_lowercase();
    let mut from = 0;
    let at = loop {
        let Some(i) = lower[from..].find(MARK).map(|i| from + i) else {
            return Vec::new();
        };
        if i == 0 || !lower.as_bytes()[i - 1].is_ascii_alphabetic() {
            break i;
        }
        from = i + MARK.len();
    };
    let rest = lower[at + MARK.len()..].trim_start();
    let rest = rest
        .strip_prefix("are")
        .filter(|r| !r.starts_with(|c: char| c.is_ascii_alphanumeric()))
        .unwrap_or(rest)
        .trim_start();
    let rest = rest.strip_prefix(':').unwrap_or(rest).trim_start();
    let clause = rest
        .find(['.', ';', '\n', ')'])
        .map_or(rest, |end| &rest[..end]);
    let mut ranks = Vec::new();
    for token in clause.split(|c: char| c == ',' || c == '|' || c == '/' || c.is_whitespace()) {
        let token = token.trim_matches(|c: char| matches!(c, '\'' | '"' | '`' | '[' | ']'));
        if let Some(rank) = pill_router_core::catalog::CANONICAL_EFFORTS
            .iter()
            .position(|e| *e == token)
            && !ranks.contains(&rank)
        {
            ranks.push(rank);
        }
    }
    ranks
}

/// The supported effort nearest `requested` (ties go up), or `None` when
/// `requested` is unknown, is `none`, is already supported, or only `none`
/// is left.
fn pick_clamped_effort(requested: &str, supported: &[usize]) -> Option<&'static str> {
    use pill_router_core::catalog::CANONICAL_EFFORTS;
    let req = CANONICAL_EFFORTS.iter().position(|e| *e == requested)?;
    if req == 0 || supported.contains(&req) {
        return None;
    }
    let best = supported
        .iter()
        .copied()
        .filter(|&r| r > 0)
        .min_by_key(|&r| (r.abs_diff(req), r < req))?;
    Some(CANONICAL_EFFORTS[best])
}

fn api_url(
    p: &ApiProviderConfig,
    endpoint: Endpoint,
    upstream_model: &str,
    stream: bool,
) -> Option<String> {
    let base = p.base_url.trim_end_matches('/');
    Some(match (p.dialect, endpoint) {
        (ApiDialect::OpenaiResponses, Endpoint::Compact) => format!("{base}/responses/compact"),
        (ApiDialect::OpenaiResponses, Endpoint::Search) => format!("{base}/alpha/search"),
        (_, Endpoint::Compact | Endpoint::Search) => return None,
        (ApiDialect::AnthropicMessages, _) => format!("{base}/v1/messages"),
        (ApiDialect::OpenaiChat, _) => format!("{base}/chat/completions"),
        (ApiDialect::OpenaiResponses, _) => format!("{base}/responses"),
        (ApiDialect::GeminiNative, _) => format!("{base}{}", gemini::path(upstream_model, stream)),
    })
}

/// Upstream headers for an API provider (shared with model discovery).
pub(crate) use pill_router_core::config::api_auth_headers as auth_headers;

/// Make a streaming OpenAI chat request report usage. Returns `true` when the
/// router added it (the client did not ask), so the usage-only final chunk
/// must be stripped from the client stream.
pub(crate) fn ensure_stream_usage(body: &mut Value) -> bool {
    let Some(o) = body.as_object_mut() else {
        return false;
    };
    let already = o
        .get("stream_options")
        .and_then(|so| so.get("include_usage"))
        .and_then(Value::as_bool)
        == Some(true);
    if already {
        return false;
    }
    match o.get_mut("stream_options").and_then(Value::as_object_mut) {
        Some(so) => {
            so.insert("include_usage".into(), json!(true));
        }
        None => {
            o.insert("stream_options".into(), json!({"include_usage": true}));
        }
    }
    true
}

/// Drops usage-only chunks from passthrough SSE bytes (frame-aligned) when
/// active; otherwise forwards bytes untouched.
struct UsageStripper {
    split: Option<crate::sse::FrameSplitter>,
}

impl UsageStripper {
    fn new(active: bool) -> Self {
        Self {
            split: active.then(crate::sse::FrameSplitter::new),
        }
    }

    fn filter(&mut self, raw: Bytes) -> Option<Bytes> {
        let Some(sp) = self.split.as_mut() else {
            return Some(raw);
        };
        let mut out = Vec::with_capacity(raw.len());
        for (len, frame) in sp.push(&raw) {
            let usage_only =
                crate::sse::parse_frame(&frame[..len]).is_some_and(|f| is_usage_only_chunk(&f));
            if !usage_only {
                out.extend_from_slice(&frame);
            }
        }
        (!out.is_empty()).then(|| Bytes::from(out))
    }

    fn finish(&mut self) -> Option<Bytes> {
        let rest = self.split.as_mut()?.take_rest();
        let usage_only = crate::sse::parse_frame(&rest).is_some_and(|f| is_usage_only_chunk(&f));
        (!rest.is_empty() && !usage_only).then(|| Bytes::from(rest))
    }
}

/// An OpenAI chat chunk carrying only usage (`choices: []`).
fn is_usage_only_chunk(frame: &crate::sse::SseFrame) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(&frame.data) else {
        return false;
    };
    v.get("choices")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
        && v.get("usage").is_some_and(|u| !u.is_null())
}

/// Rough size of one token, for cost estimates.
const BYTES_PER_TOKEN: u64 = 4;

/// Size of a `client` body of `raw_len` bytes for cost estimates: an inline
/// base64 file, in a field that holds one, counts as about one image
/// ([`dialect::PRICED_FILE_BYTES`]) when it is an image, PDF, audio or video,
/// else as its decoded size. All else counts in full, whatever it looks like.
pub fn priced_body_len(client: ApiDialect, body: &Value, raw_len: usize) -> usize {
    let excess = dialect::scan_media(client, body).file_excess;
    raw_len.saturating_sub(usize::try_from(excess).unwrap_or(usize::MAX))
}

/// The most answers to one request a cost estimate counts (the most OpenAI
/// takes): an absurd count must not fill a provider's shared cap while it
/// waits to be rejected.
const MAX_ANSWERS: u64 = 128;

/// How many answers provider `p` is asked for by `body`: the `n` of a chat
/// client on a chat provider, unless its transforms drop it. No other wire is
/// sent it (it is one of the fields that never cross wires,
/// [`dialect::build_request`]) and none has a count of its own a client can
/// set, so a translated request gets one answer. An `n` that is no positive
/// whole number counts as 1: the provider judges it.
fn answers_asked(client: ApiDialect, p: &ApiProviderConfig, body: &Value) -> u64 {
    if (client, p.dialect) != (ApiDialect::OpenaiChat, ApiDialect::OpenaiChat) || drops(p, "n") {
        return 1;
    }
    let n = body.get("n").and_then(whole_number);
    n.unwrap_or(1).clamp(1, MAX_ANSWERS)
}

/// `v` as a whole number, not negative. JSON has one number type: `2.0` is
/// one too.
pub(crate) fn whole_number(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        v.as_f64()
            .filter(|f| *f >= 0.0 && f.fract() == 0.0)
            .map(|f| f as u64)
    })
}

/// Whether `p`'s transforms drop the top-level body field `field`.
fn drops(p: &ApiProviderConfig, field: &str) -> bool {
    p.transforms.drop_fields.iter().any(|d| d == field)
}

/// Whether `p` is sent the client's own body, not one the router builds
/// ([`media::gets_own_body`]). A compaction or a web search always is
/// ([`Endpoint::is_json_passthrough`]).
fn forwards_body(endpoint: Endpoint, p: &ApiProviderConfig) -> bool {
    media::gets_own_body(endpoint.client_dialect(), p)
}

/// The output tokens a cost estimate counts for an answer with no limit.
const DEFAULT_OUTPUT_TOKENS: u64 = 4_096;

/// The most output tokens a cost estimate counts for one answer.
const MAX_OUTPUT_TOKENS: u64 = 256_000;

/// The top-level fields that hold an output limit on the `wire`, the one the
/// router writes first. `generationConfig` holds it as `maxOutputTokens`.
const fn limit_fields(wire: ApiDialect) -> &'static [&'static str] {
    match wire {
        ApiDialect::AnthropicMessages => &["max_tokens"],
        ApiDialect::OpenaiChat => &["max_tokens", "max_completion_tokens"],
        ApiDialect::OpenaiResponses => &["max_output_tokens"],
        ApiDialect::GeminiNative => &["generationConfig"],
    }
}

/// The output limit in `body`'s top-level `field` ([`limit_fields`]). Only a
/// positive whole number is one.
fn limit_in(body: &Value, field: &str) -> Option<u64> {
    let mut v = body.get(field)?;
    if field == "generationConfig" {
        v = v.get("maxOutputTokens")?;
    }
    whole_number(v).filter(|n| *n > 0)
}

/// Every output limit in `body`. A client's body can hold those of any wire,
/// and one sent on as it came keeps them all.
fn limits_in(body: &Value) -> impl Iterator<Item = u64> + '_ {
    [
        "max_tokens",
        "max_output_tokens",
        "max_completion_tokens",
        "generationConfig",
    ]
    .into_iter()
    .filter_map(|k| limit_in(body, k))
}

/// The output tokens one answer may still use when `p` is not sent the
/// output limit in the client's `body`, for cost estimates: the limit the
/// router writes itself for an Anthropic provider, else
/// [`DEFAULT_OUTPUT_TOKENS`]. `None` when `p` is sent the client's limit in a
/// field its wire reads: a provider may ignore any other one.
///
/// A web search goes as sent, whatever the provider's transforms. A
/// compaction has no output limit in its API, so none counts as sent.
/// `parsed` is the request a body is built from (`None`: it does not parse),
/// asked for only when one is; `uncapped`: that body goes without a limit
/// ([`Engine::builds_uncapped`]).
fn output_left<'c>(
    endpoint: Endpoint,
    p: &ApiProviderConfig,
    upstream_model: &str,
    body: &Value,
    uncapped: bool,
    parsed: impl FnOnce() -> Option<&'c CanonicalRequest>,
) -> Option<u64> {
    let fields = limit_fields(p.dialect);
    let search = endpoint == Endpoint::Search;
    let sent = if endpoint == Endpoint::Compact {
        false
    } else if search || forwards_body(endpoint, p) {
        fields
            .iter()
            .any(|k| (search || !drops(p, k)) && limit_in(body, k).is_some())
    } else if uncapped || drops(p, fields[0]) {
        false
    } else {
        match parsed() {
            Some(c) if c.max_tokens.is_none() && p.dialect == ApiDialect::AnthropicMessages => {
                // Thinking the transforms remove leaves the default without
                // room for it, as in [`prepare_api_body`].
                let thinking = c.thinking.as_ref().filter(|_| !removes_thinking(p));
                return Some(dialect::anthropic::chosen_max_tokens(
                    thinking,
                    upstream_model,
                ));
            }
            c => c.and_then(|c| c.max_tokens).is_some_and(|n| n > 0),
        }
    };
    (!sent).then_some(DEFAULT_OUTPUT_TOKENS)
}

/// Whether `pricing` charges for tokens.
fn charges_tokens(pricing: &Pricing) -> bool {
    pricing.input_per_mtok > 0.0 || pricing.output_per_mtok > 0.0
}

/// Rough upper-bound cost of a request (for spend-cap reservations): input at
/// ~4 bytes per token plus the output budget of each of its `answers`
/// ([`answers_asked`]): the largest limit in the client's `body`, or what the
/// provider is `left` with when it is not sent that one ([`output_left`]) if
/// that is more.
pub fn estimate_cost_usd(
    pricing: &Pricing,
    body: &Value,
    body_len: usize,
    answers: u64,
    left: Option<u64>,
) -> f64 {
    if !charges_tokens(pricing) {
        return 0.0;
    }
    let limit = limits_in(body).max();
    let max_out = limit
        .max(left)
        .unwrap_or(DEFAULT_OUTPUT_TOKENS)
        .min(MAX_OUTPUT_TOKENS) as f64;
    let input = body_len as f64 / BYTES_PER_TOKEN as f64;
    let output = max_out * answers as f64;
    (input * pricing.input_per_mtok + output * pricing.output_per_mtok) / 1_000_000.0
}

/// Family of the model a reply names in its first event: `Other` if it names
/// one of no known family, `None` if it names none.
fn reported_family(buffered: &[Chunk]) -> Option<pill_router_core::ModelFamily> {
    buffered
        .iter()
        .flat_map(|c| &c.events)
        .find_map(|e| match e {
            StreamEvent::MessageStart { model: Some(m), .. } if !m.trim().is_empty() => {
                Some(pill_router_core::ModelFamily::classify(m))
            }
            _ => None,
        })
}

/// Family that produced a committed response, by the family it `reported`
/// ([`reported_family`]), else by what is known of the target. A name of no
/// known family is the target's own, so what an earlier reply reported no
/// longer counts.
fn committed_family(
    t: &Target<'_>,
    reported: Option<pill_router_core::ModelFamily>,
    ns: SignatureNamespace,
    signatures: &ThoughtSignatureStore,
) -> pill_router_core::ModelFamily {
    match reported {
        Some(pill_router_core::ModelFamily::Other) => t.family(),
        Some(f) => f,
        None => t.family_seen(ns, signatures),
    }
}

/// HTTP status for an error that surfaced inside an upstream stream.
fn stream_error_status(kind: ErrorKind) -> StatusCode {
    match kind {
        ErrorKind::QuotaExhausted => StatusCode::TOO_MANY_REQUESTS,
        ErrorKind::Invalid => StatusCode::BAD_REQUEST,
        ErrorKind::Transient | ErrorKind::Auth | ErrorKind::Other | ErrorKind::CallerStalled => {
            StatusCode::BAD_GATEWAY
        }
        ErrorKind::CreditReservation | ErrorKind::CreditExhausted => {
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

/// Non-stream client response for an assembled upstream reply. An upstream
/// error inside the stream is returned as a client-dialect error with a
/// matching status instead of a `200` with an empty `stop`.
pub(crate) fn assembled_response(
    client: ApiDialect,
    model: &str,
    a: &dialect::Assembled,
) -> Response {
    if let Some((kind, message)) = &a.error {
        let ty = match kind {
            ErrorKind::QuotaExhausted => "rate_limit_error",
            ErrorKind::Invalid => "invalid_request_error",
            ErrorKind::Auth => "authentication_error",
            ErrorKind::Transient | ErrorKind::Other | ErrorKind::CallerStalled => "api_error",
            ErrorKind::CreditReservation | ErrorKind::CreditExhausted => "overloaded_error",
        };
        let mut resp = error_response(
            client,
            stream_error_status(*kind),
            ty,
            &format!("upstream error: {message}"),
        );
        // An invalid request (a content-policy refusal among them) fails the
        // same way on a retry.
        if *kind == ErrorKind::Invalid {
            resp.headers_mut().insert(
                header::HeaderName::from_static("x-should-retry"),
                HeaderValue::from_static("false"),
            );
        }
        // The router's own out-of-credit 503 names why, as the failover
        // loop's does.
        let credit = match kind {
            ErrorKind::CreditReservation => Some(CREDIT_RESERVATION_ERROR),
            ErrorKind::CreditExhausted => Some(CREDIT_EXHAUSTED_ERROR),
            _ => None,
        };
        if let Some(v) = credit {
            resp.headers_mut().insert(
                header::HeaderName::from_static(ROUTER_ERROR_HEADER),
                HeaderValue::from_static(v),
            );
        }
        return resp;
    }
    assembled_json_response(dialect::assemble_parts(client, model, a))
}

/// A `200` carrying an assembled reply body.
fn assembled_json_response(v: Value) -> Response {
    let mut resp = Response::new(Body::from(v.to_string()));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp
}

/// Bytes an event holds once buffered for assembly (its payload strings).
fn event_payload_len(ev: &StreamEvent) -> usize {
    match ev {
        StreamEvent::MessageStart { id, model } => {
            id.as_ref().map_or(0, String::len) + model.as_ref().map_or(0, String::len)
        }
        StreamEvent::TextDelta { text }
        | StreamEvent::ThinkingDelta { text }
        | StreamEvent::RefusalDelta { text } => text.len(),
        StreamEvent::SignatureDelta { signature } => signature.len(),
        StreamEvent::ToolCallStart { id, name } => id.len() + name.len(),
        StreamEvent::ToolCallDelta { id, arguments } => id.len() + arguments.len(),
        StreamEvent::ImageOutput { media_type, data } => media_type.len() + data.len(),
        StreamEvent::RawItem { item } => item.to_string().len(),
        StreamEvent::Stop { reason } => reason.len(),
        StreamEvent::Error { message, .. } => message.len(),
        StreamEvent::Usage { .. } | StreamEvent::Progress | StreamEvent::Keepalive => 0,
    }
}

/// A fully drained upstream reply for a non-streaming client.
enum Drained {
    Done {
        assembled: Box<dialect::Assembled>,
        /// The upstream's own Responses object, when collected losslessly.
        lossless: Option<ResponsesCollector>,
    },
    /// The stream ended cleanly without a terminal event.
    Truncated,
    /// More than the assembly cap was buffered: this many bytes.
    TooLarge(usize),
}

/// A reply of `target` was given up for its size, `held_bytes` of it held in
/// memory. The client gets an error, but it is no verdict on the target (no
/// error row, lock or breaker failure), so this line is its only trace.
fn log_too_large(target: &str, model: &str, held_bytes: usize) {
    tracing::warn!(target = %target, model = %model, held_bytes, "{TOO_LARGE_MSG}");
}

/// Drain `buffered` and the rest of `source` for a non-streaming client,
/// reducing events as they arrive. Signatures are kept only when
/// `keep_signatures`. With `lossless`, the raw SSE bytes also feed it.
/// `observe` gets each chunk.
///
/// `cap` bounds what a stream may buffer. A JSON body is exempt: it arrives
/// whole, already bounded by `MAX_JSON_BODY`, so capping it again would save
/// no memory and only refuse replies that passthrough accepts.
async fn drain_non_stream(
    source: &mut Source,
    buffered: Vec<Chunk>,
    mut observe: impl FnMut(&Chunk),
    keep_signatures: bool,
    mut lossless: Option<ResponsesCollector>,
    cap: usize,
) -> Drained {
    // A stream (SSE or harness events) must end with a stop or an error.
    let expects_terminal = matches!(source, Source::Sse { .. } | Source::Events(_));
    let capped = source.body_kind() != BodyKind::Json;
    let mut assembled = dialect::Assembled::default();
    let mut bytes = 0usize;
    let mut terminal = false;
    let mut buffered = buffered.into_iter();
    loop {
        let chunk = match buffered.next() {
            Some(c) => c,
            None => match source.next().await {
                Some(Ok(c)) => c,
                // The reply already completed: a transport error after its
                // stop event (a dropped final chunk, an idle peer) is no
                // failure, unless a call is still held: that one is lost.
                Some(Err(_))
                    if terminal && assembled.error.is_none() && source.held_bytes() == 0 =>
                {
                    break;
                }
                Some(Err(e)) => {
                    assembled.push(&StreamEvent::Error {
                        kind: ErrorKind::Transient,
                        message: e,
                    });
                    terminal = true;
                    break;
                }
                None => break,
            },
        };
        if let (Some(c), Some(raw)) = (lossless.as_mut(), chunk.raw.as_ref()) {
            bytes += raw.len();
            c.push(raw);
        }
        observe(&chunk);
        for ev in &chunk.events {
            bytes += event_payload_len(ev);
            terminal |= matches!(ev, StreamEvent::Stop { .. } | StreamEvent::Error { .. });
            if keep_signatures || !matches!(ev, StreamEvent::SignatureDelta { .. }) {
                assembled.push(ev);
            }
        }
        let held = bytes.saturating_add(source.held_bytes());
        if capped && held > cap {
            return Drained::TooLarge(held);
        }
    }
    if let Some(c) = lossless.as_mut() {
        c.finish();
    }
    if expects_terminal && !terminal {
        return Drained::Truncated;
    }
    Drained::Done {
        assembled: Box::new(assembled),
        lossless,
    }
}

/// Client response for a drained reply.
#[cfg(test)]
fn drained_response(
    client: ApiDialect,
    model: &str,
    keep_signatures: bool,
    d: Drained,
) -> Response {
    drained_reply(client, model, keep_signatures, None, d).0
}

/// Client response for a drained reply, and the message id its body carries
/// (`None` for an error response). `muse`: the client is Muse Code.
fn drained_reply(
    client: ApiDialect,
    model: &str,
    keep_signatures: bool,
    muse: Option<&dialect::muse::MuseReply>,
    d: Drained,
) -> (Response, Option<String>) {
    let body_id = |v: &Value| v.get("id").and_then(Value::as_str).map(str::to_string);
    match d {
        Drained::Truncated => (
            error_response(
                client,
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                TRUNCATED_STREAM_MSG,
            ),
            None,
        ),
        Drained::TooLarge(_) => (
            error_response(
                client,
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                TOO_LARGE_MSG,
            ),
            None,
        ),
        Drained::Done {
            assembled,
            lossless,
        } => {
            if assembled.error.is_some() {
                return (assembled_response(client, model, &assembled), None);
            }
            let for_client = |v: &mut Value| {
                if let Some(muse) = muse {
                    muse.finish(v);
                }
            };
            if let Some(mut v) = lossless.and_then(|c| c.into_response(model, keep_signatures)) {
                // An upstream object with no output items (deltas only,
                // no `output_item.done`) must not hide what streamed.
                let has_items = v["output"].as_array().is_some_and(|o| !o.is_empty());
                if has_items || !assembled.has_output() {
                    for_client(&mut v);
                    let id = body_id(&v);
                    return (json_response(StatusCode::OK, v), id);
                }
            }
            let mut v = dialect::assemble_parts(client, model, &assembled);
            for_client(&mut v);
            let id = body_id(&v);
            (assembled_json_response(v), id)
        }
    }
}

/// The route switch reason a failed attempt reports.
///
/// A transient failure is reported as a transient lock only when the
/// upstream answered with an HTTP status; a network or in-stream failure is
/// an attempt error, although [`Engine::reject`] locks the target either way.
fn attempt_fail_reason(kind: ErrorKind, status: Option<StatusCode>) -> RouteSwitchReason {
    match kind {
        ErrorKind::QuotaExhausted | ErrorKind::CreditReservation | ErrorKind::CreditExhausted => {
            RouteSwitchReason::FailoverExhausted
        }
        ErrorKind::Auth => RouteSwitchReason::FailoverHardLock,
        ErrorKind::Transient if status.is_some() => RouteSwitchReason::FailoverTransientLock,
        _ => RouteSwitchReason::FailoverAttemptError,
    }
}

/// The error a drained (never sent) reply ended on, if it did: its kind, the
/// error-event code and the message.
fn drained_error(d: &Drained) -> Option<(ErrorKind, &'static str, String)> {
    match d {
        Drained::Truncated => Some((
            ErrorKind::Transient,
            "truncated_stream",
            TRUNCATED_STREAM_MSG.to_string(),
        )),
        Drained::Done { assembled, .. } => assembled
            .error
            .as_ref()
            .map(|(kind, msg)| (*kind, "mid_stream_error", msg.clone())),
        Drained::TooLarge(_) => None,
    }
}

/// Whether a drained (never sent) reply's failure is the target's, so the
/// request may fail over: a stream cut short, or an in-stream error a retry
/// elsewhere can get past. Returns the kind, the error-event code and the
/// message. An invalid request fails the same everywhere, an unknown failure
/// is no verdict on the target (nor is a reply that was not read in time),
/// and a reply too large to buffer would be on any target: those are
/// answered, never failed over.
fn drained_failover(d: &Drained) -> Option<(ErrorKind, &'static str, String)> {
    drained_error(d).filter(|(kind, ..)| match kind {
        ErrorKind::QuotaExhausted
        | ErrorKind::Transient
        | ErrorKind::Auth
        | ErrorKind::CreditReservation
        | ErrorKind::CreditExhausted => true,
        ErrorKind::Invalid | ErrorKind::Other | ErrorKind::CallerStalled => false,
    })
}

/// The first typed error a harness stream yielded (lock kind, reset time),
/// which its in-band [`StreamEvent::Error`] only carries as text.
type TypedErrorSlot = std::sync::Arc<std::sync::Mutex<Option<ExecError>>>;

/// Message for a reply past [`MAX_NON_STREAM_ASSEMBLE_BYTES`].
const TOO_LARGE_MSG: &str = "upstream response exceeded maximum buffered size";

/// Message for a committed stream that ended without a terminal event.
const TRUNCATED_STREAM_MSG: &str = "upstream stream ended before completion";

/// The verdict on a committed attempt, settled once the stream ends.
///
/// The target is only credited (lock streak cleared, breaker closed) once the
/// stream completes cleanly, and is penalized like [`Engine::reject`] (error
/// event, lock, breaker strike, sticky unbind) when it fails or is cut short
/// after commit. It settles at most once; a stream the client abandons never
/// reaches a verdict, so the target is neither credited nor penalized.
struct Settle {
    state: ProxyState,
    model: String,
    target_key: String,
    api: Option<ApiProviderConfig>,
    upstream_model: String,
    account_id: Option<String>,
    account_provider: Option<SubscriptionProvider>,
    session: Option<SessionKey>,
    /// The request's client, for the error rows the stream records.
    caller: ErrorCaller,
    sent_at: DateTime<Utc>,
    typed: Option<TypedErrorSlot>,
    /// Web search: the target's search-only lock key. Its verdict touches
    /// that key alone (see [`Engine::search_failure`]).
    search_lock: Option<String>,
    /// The request's "cut by the router's shutdown" mark (see
    /// [`note_shutdown_cut`]).
    cut_by_shutdown: std::sync::Arc<AtomicBool>,
    /// The stream comes from a harness (see [`Engine::cut_by_shutdown_msg`]).
    harness: bool,
    settled: bool,
}

impl Settle {
    /// The stream completed cleanly: clear this target's lock and streak
    /// (for API targets, this model's only) and close its breaker. `ttft_ms`
    /// is the reply's time to first output (the tracker's), `None` when it
    /// had none: the pool's latency then keeps its earlier value.
    fn record_clean_success(&mut self, ttft_ms: Option<f64>) {
        if std::mem::replace(&mut self.settled, true) {
            return;
        }
        let router = &self.state.router;
        if let Some(key) = &self.search_lock {
            router.observe_success(key, self.sent_at);
            return;
        }
        if let Some(p) = &self.api {
            router.observe_success(&api_model_key(&p.id, &self.upstream_model), self.sent_at);
        }
        if let Some(acct_id) = &self.account_id {
            // This account serves this model again: drop any plan refusal.
            router.observe_success(&account_model_key(acct_id, &self.model), self.sent_at);
        }
        router.observe_success(&self.target_key, self.sent_at);
        if let Some(p) = &self.api {
            self.state
                .pool
                .record_success(&p.id, &self.upstream_model, ttft_ms);
        }
    }

    /// The stream failed after commit: record it and apply the same lock and
    /// breaker penalty as a rejection before commit, then drop the session's
    /// binding to this target so its next turn fails over. A reply the client
    /// left unread settles like one it abandoned: with no verdict.
    fn penalize(&mut self, kind: ErrorKind, code: &str, msg: &str) {
        if std::mem::replace(&mut self.settled, true) || kind == ErrorKind::CallerStalled {
            return;
        }
        // The router's own shutdown cut the stream: no verdict on the target.
        if shutdown_cuts(&self.state, self.harness, msg) {
            note_shutdown_cut(
                &self.state,
                self.caller,
                &self.model,
                &self.cut_by_shutdown,
                msg,
            );
            return;
        }
        if let Some(key) = &self.search_lock {
            // Web search: recorded, and a rate limit or overload backs off
            // the target's search-only key; nothing else is touched.
            record_error(
                &self.state,
                self.caller,
                ErrorProvenance::Upstream,
                &self.model,
                Some(&self.target_key),
                None,
                &format!("search_{code}"),
                msg,
            );
            if matches!(kind, ErrorKind::QuotaExhausted | ErrorKind::Transient) {
                self.state.router.observe_rejection_at(
                    key,
                    LockKind::Transient,
                    Some(ChronoDuration::seconds(DEFAULT_TRANSIENT_LOCK_SECS)),
                    None,
                    &format!("search_{code}"),
                    Some(self.sent_at),
                );
            }
            return;
        }
        let direct_grok =
            self.account_provider == Some(SubscriptionProvider::Grok) && !self.harness;
        if let Some(id) = &self.account_id
            && direct_grok
            && grok_direct::cut_off(&self.state, id).is_some()
        {
            // No longer asked this way: logged, and held against nobody.
            record_error(
                &self.state,
                self.caller,
                ErrorProvenance::Upstream,
                &self.model,
                Some(&self.target_key),
                None,
                code,
                msg,
            );
            if let Some(s) = &self.session {
                let router = &self.state.router;
                router.unbind_if_target(&self.model, s, &self.target_key);
            }
            return;
        }
        if let Some(id) = &self.account_id
            && direct_grok
            && grok_direct::refuses_model(kind, msg, &self.upstream_model)
        {
            // The plan lacks this model: the account serves its others.
            grok_direct::keep_model_off(
                &self.state,
                self.caller,
                (id, &self.target_key, &self.model),
                None,
                msg,
            );
            if let Some(s) = &self.session {
                let router = &self.state.router;
                router.unbind_if_target(&self.model, s, &self.target_key);
            }
            return;
        }
        record_error(
            &self.state,
            self.caller,
            ErrorProvenance::Upstream,
            &self.model,
            Some(&self.target_key),
            None,
            code,
            msg,
        );
        let typed = self
            .typed
            .as_ref()
            .and_then(|s| s.lock().unwrap_or_else(|p| p.into_inner()).clone())
            .filter(|e| e.kind() == kind);
        let router = &self.state.router;
        let now = router.now();
        match kind {
            ErrorKind::QuotaExhausted => {
                let until = match typed {
                    Some(ExecError::QuotaExhausted { reset_at }) => {
                        crate::backend::future_reset(reset_at, now)
                    }
                    _ if direct_grok => pill_router_core::times::reset_in_text(msg, now),
                    _ => None,
                };
                let scoped = match (&self.account_id, self.account_provider) {
                    (Some(id), Some(provider)) => scoped_quota_fallback(
                        &self.state,
                        id,
                        provider,
                        &self.model,
                        None,
                        self.sent_at,
                        until,
                    ),
                    _ => None,
                };
                if scoped.is_none() {
                    match &self.account_id {
                        Some(id) => self.state.lock_account(AccountLock {
                            key: &self.target_key,
                            account_id: id,
                            model: &self.model,
                            kind: LockKind::Hard,
                            retry_after: None,
                            until,
                            reason: msg,
                            sent_at: Some(self.sent_at),
                            auth: false,
                        }),
                        None => router.observe_rejection(
                            &self.target_key,
                            LockKind::Hard,
                            None,
                            until,
                            msg,
                        ),
                    }
                }
            }
            ErrorKind::Transient => {
                let retry = match typed {
                    Some(ExecError::RateLimited { retry_at: Some(at) }) => {
                        Some(at - now).filter(|d| *d > ChronoDuration::zero())
                    }
                    _ => None,
                }
                .or(Some(ChronoDuration::seconds(DEFAULT_TRANSIENT_LOCK_SECS)));
                match (&self.api, &self.account_id) {
                    (Some(p), _) => {
                        self.state.pool.record_failure(p, &self.upstream_model);
                        router.observe_rejection_at(
                            &api_model_key(&p.id, &self.upstream_model),
                            LockKind::Transient,
                            retry,
                            None,
                            msg,
                            Some(self.sent_at),
                        );
                    }
                    (None, Some(id)) => self.state.lock_account(AccountLock {
                        key: &self.target_key,
                        account_id: id,
                        model: &self.model,
                        kind: LockKind::Transient,
                        retry_after: retry,
                        until: None,
                        reason: msg,
                        sent_at: Some(self.sent_at),
                        auth: false,
                    }),
                    (None, None) => router.observe_rejection_at(
                        &self.target_key,
                        LockKind::Transient,
                        retry,
                        None,
                        msg,
                        Some(self.sent_at),
                    ),
                }
            }
            ErrorKind::Auth => {
                if let Some(id) = &self.account_id {
                    router.quotas().set_flags(id, Some(true), None);
                    self.state.lock_account(AccountLock {
                        key: &self.target_key,
                        account_id: id,
                        model: &self.model,
                        kind: LockKind::Hard,
                        retry_after: Some(ChronoDuration::minutes(5)),
                        until: None,
                        reason: msg,
                        sent_at: None,
                        auth: true,
                    });
                }
            }
            // A credit error after commit: no lock (as in `Engine::reject`);
            // the event is recorded above and the session moves off this target.
            ErrorKind::CreditReservation | ErrorKind::CreditExhausted => {}
            // Not the target's fault: recorded only, as in `Engine::reject`.
            ErrorKind::Invalid | ErrorKind::Other | ErrorKind::CallerStalled => return,
        }
        if let Some(s) = &self.session {
            router.unbind_if_target(&self.model, s, &self.target_key);
        }
    }
}

/// Whether raw SSE bytes end on a frame boundary (a blank line).
fn ends_frame(raw: &[u8]) -> bool {
    raw.ends_with(b"\n\n") || raw.ends_with(b"\r\n\r\n") || raw.ends_with(b"\r\r")
}

/// Per-request engine context.
struct Engine<'a> {
    state: &'a ProxyState,
    ctx: &'a RequestCtx,
    cfg: &'a RouterConfig,
    plan: &'a RoutePlan,
    canonical: Option<Result<CanonicalRequest, String>>,
    request_guard: Option<RequestGuard>,
    /// The router injected `stream_options.include_usage` into a passthrough
    /// chat stream: drop the usage-only final chunk before the client sees it.
    strip_usage_chunk: bool,
    /// The last attempt failed with a transient error (set by `reject`).
    transient_failure: AtomicBool,
    /// The current HTTP OAuth reply's rate-limit headers hard-locked its
    /// account (reported once there, never again by `reject`).
    headers_hard_locked: AtomicBool,
    /// The current HTTP OAuth reply's rate-limit headers refused it for a
    /// limit its account has since moved past
    /// ([`crate::oauth::RateLimitOutcome::late_rejection`]): `reject` locks
    /// nothing for it.
    headers_late_rejection: AtomicBool,
    /// Upstream credit failures seen by this request, across targets.
    credit: parking_lot::Mutex<CreditFailure>,
    /// SHA-256 of the session key (never the key itself), when there is one.
    session_hash: Option<String>,
    /// The current attempt's lane kind and outbound prefix analysis; `None`
    /// when private.
    diag_pending: Option<(PrefixLaneKey, PrefixDiag)>,
    /// The current attempt's body had a foreign signature removed or replaced.
    sanitizer_modified: bool,
    /// The current attempt's reply comes from the recovery retry after the
    /// upstream refused replayed thinking ([`thinking::THINKING_REPLAY_REJECTED`]).
    thinking_recovered: bool,
    /// The current attempt is an HTTP OAuth account served through its
    /// harness instead (terse 429 or its memo).
    transport_fallback: bool,
    /// The current attempt's target declined a JSON passthrough (compaction
    /// or web search) it cannot serve, before any upstream call: no failure
    /// of its own. Set only at the decline sites, never from error text.
    passthrough_declined: bool,
    /// Vault id of the API key the current attempt sends with.
    api_key_id: Option<String>,
    /// Time this request spent waiting out its sticky target's short locks.
    waited_ms: u64,
    /// Why the current attempt failed, as a route switch reason (first wins).
    attempt_fail: parking_lot::Mutex<Option<RouteSwitchReason>>,
    /// Why the session's sticky target failed during this request.
    sticky_fail: Option<RouteSwitchReason>,
    /// The `x-codex-turn-state` the current Codex HTTP OAuth turn's upstream
    /// returned (valid and bounded), with the id of the account whose send
    /// got it, for [`Self::client_turn_state`]. Reset at every attempt and
    /// every send.
    turn_state: Option<(String, String)>,
    /// The [`ConfigStore::revision`] read just before `cfg` was snapshotted:
    /// what this request's learned effort clamps are recorded under.
    config_rev: u64,
    /// Web search only: what its failed attempts say about the final answer.
    search_tally: SearchTally,
    /// The request's media ([`dialect::scan_media`]; none for web search).
    media: MediaShape,
    /// The names the current attempt sent Muse Code's tools under, on the
    /// Chat wire: its reply is read with them.
    tool_names: Option<std::sync::Arc<dialect::muse::ToolNames>>,
    /// Remote parts this request already fetched: failover attempts reuse
    /// them instead of fetching again.
    prefetched: crate::prefetch::PrefetchMemo,
    /// The canonical speed the client asked for ([`speed::requested_speed`]);
    /// `None` when it asked for none (nothing speed-related is then changed).
    speed: Option<&'static str>,
    /// The speed the current attempt runs at (set when it maps the request).
    speed_used: Option<&'static str>,
    /// A harness attempt's speed as its backend reports it, read again once
    /// a non-streamed reply is collected (a harness may turn its speed down
    /// while the turn runs, before anything reached the client).
    speed_slot: Option<SpeedSlot>,
    /// When this request's time to first output runs out
    /// (`server.first_output_deadline_secs` after `route_request` began);
    /// `None` when that is off.
    request_deadline: Option<tokio::time::Instant>,
    /// The current attempt's latest first-progress wait.
    attempt_clock: parking_lot::Mutex<Option<AttemptClock>>,
    /// The router's shutdown cut this request, and that was recorded (see
    /// [`note_shutdown_cut`]): nothing more is tried. Shared with each
    /// committed attempt's [`Settle`].
    cut_by_shutdown: std::sync::Arc<AtomicBool>,
    /// The current attempt runs on a harness (ACP): a harness death while
    /// the process is stopping is then the router's shutdown (see
    /// [`Self::cut_by_shutdown_msg`]). Never for an HTTP upstream's text.
    harness_attempt: bool,
    /// The request's entry in [`crate::inflight::InFlight`].
    entry: RequestEntry,
}

impl<'a> Engine<'a> {
    /// The current attempt goes to target `key` over `transport` from here.
    fn trying(&mut self, key: &str, transport: Transport) {
        self.harness_attempt = transport == Transport::Harness;
        self.entry.set_target(key, transport);
    }

    /// When a first-progress wait of `budget` starting now ends: cut to the
    /// request deadline when that comes first (`clamped`). Every
    /// first-progress deadline goes through here, so a timeout of this wait
    /// can tell the request deadline apart from the target's own budget.
    fn attempt_deadline(&self, budget: std::time::Duration) -> (tokio::time::Instant, bool) {
        let now = tokio::time::Instant::now();
        let (deadline, clamped) = clamp_deadline(now, budget, self.request_deadline);
        *self.attempt_clock.lock() = Some(AttemptClock {
            started: now,
            clamped,
        });
        (deadline, clamped)
    }

    /// Whether the request deadline has passed.
    fn deadline_passed(&self) -> bool {
        deadline_passed(self.request_deadline)
    }

    /// For a transient failure of the current attempt: `Some(penalize)` when
    /// it is the request deadline cutting the attempt's wait short (that
    /// wait was clamped and the deadline has passed), `penalize` saying
    /// whether the target still takes the blame
    /// ([`deadline_timeout_penalizes`]); `None` for any other failure.
    fn deadline_cut(&self) -> Option<bool> {
        let clock = (*self.attempt_clock.lock())?;
        (clock.clamped && self.deadline_passed())
            .then(|| deadline_timeout_penalizes(clock.started.elapsed()))
    }

    /// The request in neutral form, parsed once and borrowed.
    fn canonical_ref(&mut self) -> Result<&CanonicalRequest, &str> {
        let ctx = self.ctx;
        let (client, body) = (ctx.endpoint.client_dialect(), &ctx.body);
        self.canonical
            .get_or_insert_with(|| dialect::parse_request(client, body))
            .as_ref()
            .map_err(String::as_str)
    }

    /// Whether the request parses to the neutral form (parsed once, never cloned).
    fn has_valid_canonical(&mut self) -> bool {
        self.canonical_ref().is_ok()
    }

    /// An owned copy of the neutral form, for callers that change it.
    fn canonical(&mut self) -> Result<CanonicalRequest, String> {
        self.canonical_ref().cloned().map_err(str::to_string)
    }

    fn client(&self) -> ApiDialect {
        self.ctx.endpoint.client_dialect()
    }

    /// Whether a body built for `dialect` goes without any output-token cap:
    /// a Gemini one, on a route with `image_generation`.
    fn builds_uncapped(&self, dialect: ApiDialect) -> bool {
        dialect == ApiDialect::GeminiNative
            && self
                .state
                .router
                .resolve_route(self.cfg, &self.plan.model)
                .is_some_and(|r| r.route.image_generation)
    }

    /// Rough upper-bound cost of this request on `p` ([`estimate_cost_usd`]).
    fn estimate_api_cost(&mut self, p: &ApiProviderConfig, upstream_model: &str) -> f64 {
        if !charges_tokens(&p.pricing) {
            return 0.0;
        }
        let ctx = self.ctx;
        let body = &ctx.body;
        let uncapped = self.builds_uncapped(p.dialect);
        let left = output_left(ctx.endpoint, p, upstream_model, body, uncapped, || {
            self.canonical_ref().ok()
        });
        let answers = answers_asked(self.client(), p, body);
        estimate_cost_usd(&p.pricing, body, ctx.body_len, answers, left)
    }

    /// Whether this request is a web search (`/v1/alpha/search`): its
    /// failures stay with the request (see [`Self::search_failure`]).
    fn is_search(&self) -> bool {
        self.ctx.endpoint == Endpoint::Search
    }

    /// Reset the per-attempt diagnostic state before trying a target.
    fn begin_attempt(&mut self) {
        self.diag_pending = None;
        self.sanitizer_modified = false;
        self.transport_fallback = false;
        self.passthrough_declined = false;
        self.api_key_id = None;
        self.speed_used = None;
        self.speed_slot = None;
        *self.attempt_fail.lock() = None;
        *self.attempt_clock.lock() = None;
        self.headers_hard_locked.store(false, Ordering::Relaxed);
        self.headers_late_rejection.store(false, Ordering::Relaxed);
        self.turn_state = None;
        self.harness_attempt = false;
        self.tool_names = None;
    }

    /// The upstream turn-state to return to the client on commit, recorded
    /// as issued by the committing account. Only for a Codex HTTP OAuth
    /// account on `/responses` or `/responses/compact` answering a
    /// Responses or compaction client; never for an API provider, a harness
    /// or any other client dialect.
    ///
    /// The committing target must be the very HTTP OAuth send that got the
    /// token: the same account, over HTTP (a harness target has no upstream
    /// dialect).
    fn client_turn_state(&mut self, t: &Target<'_>) -> Option<HeaderValue> {
        let (issuer, token) = self.turn_state.take()?;
        let acct = t.account.filter(|a| {
            a.provider == SubscriptionProvider::Codex
                && t.api.is_none()
                && t.upstream_dialect.is_some()
                && a.id == issuer
        })?;
        if self.transport_fallback
            || !matches!(self.ctx.endpoint, Endpoint::Responses | Endpoint::Compact)
            || !valid_turn_state(&token)
        {
            return None;
        }
        let value = HeaderValue::from_str(&token).ok()?;
        self.state
            .turn_state_memo
            .record(&token, &acct.id, self.state.router.now());
        Some(value)
    }

    /// Note why the current attempt failed (the first reason wins).
    fn note_attempt_fail(&self, reason: RouteSwitchReason) {
        self.attempt_fail.lock().get_or_insert(reason);
    }

    /// Why the current attempt failed, if it said.
    fn attempt_fail(&self) -> Option<RouteSwitchReason> {
        *self.attempt_fail.lock()
    }

    /// Note why the sticky target failed in this request (the first wins).
    fn note_sticky_fail(&mut self, reason: RouteSwitchReason) {
        self.sticky_fail.get_or_insert(reason);
    }

    /// The sticky target was skipped for this request's media: only a
    /// diagnostics label. The target that serves binds the session as
    /// usual (later turns resend the media, so the skipped one could never
    /// serve them), with no route-switch event of its own.
    fn note_sticky_media_skip(&mut self) {
        self.note_sticky_fail(RouteSwitchReason::FailoverMediaUnsupported);
    }

    /// The plan-time skip of target `key`, which cannot take this request's
    /// media ([`media::can_carry`]): a debug line, never a lock or error row.
    fn plan_media_skip(&mut self, key: &str, is_sticky: bool) {
        tracing::debug!(
            to = %key,
            model = %self.plan.model,
            media = ?self.media.kinds.media().names(),
            template = self.media.template,
            state = self.media.state,
            reasoning_ids = self.media.reasoning_ids,
            wire_items = self.media.wire_items,
            system_images = self.media.system_images,
            wire_tools = self.media.wire_tools,
            reason = media::MEDIA_UNSUPPORTED,
            "skipping a target that cannot take the request's media"
        );
        if is_sticky {
            self.note_sticky_media_skip();
        }
    }

    /// What the current attempt sends for the requested speed on an
    /// upstream of `dialect` (`None`: a harness) serving `upstream_model`,
    /// and the speed it runs at; `None` when no speed was requested.
    /// `account`: the serving subscription account (`None`: an API provider
    /// or a harness, as `api_provider` says). A Codex account's own catalog
    /// tiers decide for it; an Anthropic upstream gets fast mode mapped from
    /// another wire only where the route or the model allows it (see
    /// [`speed::pick_for`]).
    fn speed_pick(
        &mut self,
        dialect: Option<ApiDialect>,
        account: Option<&AccountConfig>,
        api_provider: bool,
        upstream_model: &str,
    ) -> Option<speed::SpeedPick> {
        let requested = self.speed?;
        let tiers = account
            .filter(|a| a.provider == SubscriptionProvider::Codex)
            .and_then(|a| {
                self.state.router.catalog().account_speeds(
                    self.cfg,
                    &a.id,
                    &[self.plan.model.as_str()],
                    self.state.router.now(),
                )
            })
            .map(|(t, _)| t);
        let anthropic_fast = dialect == Some(ApiDialect::AnthropicMessages)
            && speed::anthropic_fast_allowed(self.route_speeds(), upstream_model);
        let up = speed::Upstream {
            dialect,
            tiers: tiers.as_deref(),
            api_provider,
            anthropic_fast,
        };
        let pick = speed::pick_for(requested, self.client(), &up);
        self.speed_used = Some(pick.used);
        Some(pick)
    }

    /// The speed a harness attempt's backend reports now, when it is slower
    /// than `reported` (the speed read when the reply's first output came).
    fn speed_lowered_since(&self, reported: Option<&'static str>) -> Option<&'static str> {
        let was = reported?;
        let now = self.speed_slot.as_ref()?.get()?;
        speed::downgraded(was, now).then_some(now)
    }

    /// The route's explicit `speeds` (empty when it lists none).
    fn route_speeds(&self) -> &[String] {
        self.cfg
            .models
            .iter()
            .find(|m| m.model == self.plan.model)
            .map_or(&[][..], |m| m.speeds.as_slice())
    }

    /// The speed a harness attempt on `acct` asks its session for: the
    /// requested one, except that a Claude Code harness serving a client on
    /// another wire than Anthropic's is asked for standard unless fast mode
    /// is allowed there ([`speed::anthropic_fast_allowed`], as for Claude
    /// Code over HTTP). An Anthropic client's own `speed` goes as sent.
    fn harness_speed(&self, acct: &AccountConfig) -> Option<&'static str> {
        let requested = self.speed?;
        if acct.provider == SubscriptionProvider::ClaudeCode
            && self.client() != ApiDialect::AnthropicMessages
            && !speed::anthropic_fast_allowed(self.route_speeds(), &self.plan.model)
        {
            return Some(speed::STANDARD);
        }
        Some(requested)
    }

    /// The harnesses' advertised prompt capabilities.
    fn caps(&self) -> Option<&pill_router_core::modality::PromptCapsBoard> {
        Some(self.state.router.prompt_caps().as_ref())
    }

    /// The safety net before a translation (or a harness) to target `key`:
    /// whether the request holds a part only same-dialect passthrough keeps
    /// (nested non-image media, an opaque part) or file ids `key` may not
    /// get, a stored prompt or conversation state `key` cannot keep
    /// ([`media::responses_only_ok`]), or reasoning pinned by `id` (a
    /// Responses item by `id`, an Anthropic `redacted_thinking`, or a chat
    /// client's signed or encrypted reasoning) `key` would send on without
    /// the reasoning it points at
    /// ([`media::reasoning_ids_ok`], the plan-time rule), or tool
    /// definitions with no canonical form ([`MediaShape::wire_tools`]) that
    /// `key` cannot take ([`media::wire_tools_ok`], the plan-time rule; a
    /// `harness`, also one that stands in for an HTTP account, never can).
    /// The builder decides every other part ([`BodyError::MediaUnmapped`]).
    fn media_blocked(&self, key: &str, passthrough: bool, harness: bool) -> bool {
        (!passthrough && self.media.passthrough_only())
            || (harness && self.media.wire_tools)
            || !media::wire_tools_ok(self.cfg, self.client(), key, &self.media)
            || !media::file_ids_ok(self.cfg, key, self.media.file_ids)
            || !media::responses_only_ok(self.cfg, key, &self.media)
            || !media::reasoning_ids_ok(self.cfg, self.client(), key, &self.media)
    }

    /// The safety-net skip (`media_unsupported`) of target `key`, which
    /// would get this request's media through a translation or a harness
    /// that cannot hold it: never a silent drop, never a lock or error row.
    fn media_skip(&self, key: &str) -> Outcome {
        tracing::debug!(
            to = %key,
            model = %self.plan.model,
            media = ?self.media.kinds.media().names(),
            template = self.media.template,
            state = self.media.state,
            reasoning_ids = self.media.reasoning_ids,
            wire_items = self.media.wire_items,
            system_images = self.media.system_images,
            wire_tools = self.media.wire_tools,
            reason = media::MEDIA_UNSUPPORTED,
            "skipping a target that would drop the request's media"
        );
        Outcome::MediaUnsupported
    }

    /// The outcome of a body that could not be built: a media skip, a 413
    /// for too much media, or the client's 400 (recorded as `request_build`
    /// when `record` names the target).
    fn body_error(&self, key: &str, e: BodyError, record: bool) -> Outcome {
        match e {
            BodyError::MediaUnmapped(_) => self.media_skip(key),
            // No row, lock, strike or breaker failure: the admission is
            // released untouched, and the loop sees the deadline has passed.
            BodyError::DeadlinePassed => {
                tracing::debug!(
                    to = %key,
                    model = %self.plan.model,
                    "request deadline passed during media prefetch"
                );
                Outcome::Next(TIMEOUT_MEDIA_PREFETCH.into())
            }
            BodyError::TooLarge(limit) => {
                record_error(
                    self.state,
                    self.ctx.error_caller,
                    ErrorProvenance::Local,
                    &self.plan.model,
                    None,
                    Some(413),
                    media::INPUT_TOO_LARGE,
                    &format!("inline media exceed the {limit}-byte limit after prefetch"),
                );
                Outcome::Client(media::too_large_response(
                    self.client(),
                    limit,
                    "inline media",
                ))
            }
            BodyError::Invalid(e) => {
                if record {
                    record_error(
                        self.state,
                        self.ctx.error_caller,
                        ErrorProvenance::Local,
                        &self.plan.model,
                        Some(key),
                        None,
                        "request_build",
                        &e,
                    );
                }
                Outcome::Client(error_response(
                    self.client(),
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    &e,
                ))
            }
        }
    }

    /// Fetch the request's remote media parts that `wire` takes only as
    /// inline bytes (once per request: see [`Self::prefetched`]), and
    /// images too when `images`. A fetch failure is the client's 400; too
    /// much media a 413: the body's inline media plus what this attempt
    /// inlined (fetched now or reused, never a part it sends as a URL) over
    /// the inline cap, an images-only prefetch included.
    ///
    /// Runs under the request deadline when one is set: past it, the fetches
    /// still in flight are dropped ([`BodyError::DeadlinePassed`]); parts
    /// already fetched stay in the memo.
    async fn prefetch_media(
        &mut self,
        c: &mut CanonicalRequest,
        wire: dialect::media_wire::MediaWire,
        images: bool,
    ) -> Result<(), BodyError> {
        let deadline = self.request_deadline;
        by_deadline(deadline, self.fetch_media(c, wire, images)).await
    }

    /// Inline the remote images of `body`, a Responses client's own body,
    /// where they are ([`dialect::responses_image_urls`]), under the limits,
    /// the errors and the request deadline of [`Self::prefetch_media`]. All
    /// else stays as it is.
    async fn inline_own_images(&mut self, body: &mut Value) -> Result<(), BodyError> {
        let fetcher = &self.state.fetcher;
        self.prefetched.begin_attempt();
        let urls = dialect::responses_image_urls(body);
        let fetch = fetcher.inline_image_urls(urls, &mut self.prefetched);
        by_deadline(self.request_deadline, async {
            fetch.await.map_err(image_prefetch_failed)
        })
        .await?;
        self.check_inline_cap()
    }

    /// [`Self::prefetch_media`] without the request deadline.
    async fn fetch_media(
        &mut self,
        c: &mut CanonicalRequest,
        wire: dialect::media_wire::MediaWire,
        images: bool,
    ) -> Result<(), BodyError> {
        let fetcher = &self.state.fetcher;
        self.prefetched.begin_attempt();
        if images {
            fetcher
                .inline_images_memo(c, &mut self.prefetched)
                .await
                .map_err(image_prefetch_failed)?;
        }
        let inline_cap = media::inline_max_bytes(self.state.body_limit);
        fetcher
            .inline_media(
                c,
                &mut self.prefetched,
                |kind| dialect::media_wire::needs_prefetch(wire, kind),
                inline_cap,
                self.media.inline_bytes,
            )
            .await
            .map_err(|e| {
                if e.is_too_large() {
                    BodyError::TooLarge(inline_cap)
                } else {
                    BodyError::Invalid(format!("media prefetch failed: {e}"))
                }
            })?;
        self.check_inline_cap()
    }

    /// Whether the body's inline media plus what this attempt inlined fit the
    /// inline cap.
    fn check_inline_cap(&self) -> Result<(), BodyError> {
        let inline_cap = media::inline_max_bytes(self.state.body_limit);
        let inlined = self.prefetched.attempt_bytes();
        if self.media.inline_bytes.saturating_add(inlined) > inline_cap {
            return Err(BodyError::TooLarge(inline_cap));
        }
        Ok(())
    }

    /// The session's last committed prefix state on `lane` (none when private).
    fn prev_prefix(&self, lane: &PrefixLaneKey) -> Option<diagnostics::PrevPrefixState> {
        if self.ctx.private {
            return None;
        }
        let h = self.session_hash.as_deref()?;
        self.state.cache_prefixes.get(&self.plan.model, h, lane)
    }

    /// Analyse the outbound JSON body this attempt is about to send over
    /// `transport` (`HttpOauth` or `Api`).
    fn note_outbound_json(
        &mut self,
        transport: TransportKind,
        dialect: ApiDialect,
        upstream_model: &str,
        anthropic_beta: Option<&str>,
        body: &Value,
    ) {
        // Web search has no prompt prefix of the conversation's: it gets no
        // lane, so it never shifts the next turn's `prev_prefix_match`.
        self.diag_pending = if self.ctx.private || self.is_search() {
            None
        } else {
            let lane = PrefixLaneKey::new(transport, Some(dialect), upstream_model);
            let prev = self.prev_prefix(&lane);
            let d = diagnostics::analyze_json(
                &self.state.vault,
                dialect,
                upstream_model,
                anthropic_beta,
                body,
                prev.as_ref(),
            );
            Some((lane, d))
        };
    }

    /// Analyse the harness request this attempt is about to send.
    fn note_outbound_canonical(&mut self, upstream_model: &str, req: &CanonicalRequest) {
        self.diag_pending = if self.ctx.private {
            None
        } else {
            let lane = PrefixLaneKey::new(TransportKind::Acp, None, upstream_model);
            let prev = self.prev_prefix(&lane);
            let d = diagnostics::analyze_canonical(
                &self.state.vault,
                upstream_model,
                req,
                prev.as_ref(),
            );
            Some((lane, d))
        };
    }

    /// The committed reply's diagnostics.
    fn commit_diag(&self, t: &Target<'_>, passthrough: bool, ttft_ms: f64) -> CommitDiag {
        let transport = match (t.api, t.upstream_dialect) {
            (Some(_), _) => TransportKind::Api,
            (None, None) => TransportKind::Acp,
            (None, Some(_)) => TransportKind::HttpOauth,
        };
        let mode = match transport {
            TransportKind::Acp => "acp",
            _ if passthrough => "passthrough",
            _ => "translated",
        };
        let lane = match t.api {
            Some(p) => format!(
                "api:{}:{}",
                p.id,
                self.api_key_id.as_deref().unwrap_or("nokey")
            ),
            None => t.key.clone(),
        };
        let private = self.ctx.private;
        let pending = self
            .diag_pending
            .as_ref()
            .filter(|_| !private)
            .map(|(_, d)| d);
        // Subscription seats only: the organization whose prompt cache
        // served the reply, as a keyed digest.
        let org_cohort = diagnostics::target_org_cohort(
            &self.state.vault,
            self.state.router.orgs(),
            private,
            &t.key,
        );
        CommitDiag {
            private,
            cache_cohort: diagnostics::cache_cohort(&self.state.vault, transport, &lane),
            org_cohort,
            route_switch_reason: diagnostics::route_switch_reason(
                &self.plan.affinity,
                &t.key,
                self.transport_fallback,
                self.waited_ms,
                self.sticky_fail,
            ),
            transport,
            mode,
            prefix_hash: pending.map(PrefixDiag::prefix_hash),
            breakpoint_hashes: pending.and_then(PrefixDiag::breakpoint_header),
            prev_prefix_match: pending.map(|p| p.prev_match),
            sanitizer_modified: self.sanitizer_modified,
            session_source: self
                .ctx
                .session
                .as_ref()
                .map(|s| diagnostics::session_source_str(s.source)),
            ttft_ms: ttft_ms.max(0.0).round() as u64,
            wait_ms: self.waited_ms,
            speed_requested: self.speed,
            // Every attempt that maps the request sets it; standard otherwise.
            speed_used: self
                .speed
                .map(|_| self.speed_used.unwrap_or(speed::STANDARD)),
            thinking_replay_recovered: self.thinking_recovered,
        }
    }

    /// The reply committed: remember the session's prefix for its next turn.
    /// Never for private requests, failed attempts or drained failovers.
    fn record_committed_prefix(&self) {
        if self.ctx.private || self.is_search() {
            return;
        }
        if let (Some(h), Some((lane, p))) = (&self.session_hash, &self.diag_pending) {
            self.state
                .cache_prefixes
                .record(&self.plan.model, h, lane, p.state());
        }
    }

    /// Build the upstream body for `dialect`: passthrough of the client body or a translation.
    /// `producer` is the family of the upstream model that will answer.
    /// `inline_images`: the upstream cannot fetch remote images, so they are
    /// sent inline (in a passthrough, which only a Responses body is then,
    /// where they are).
    /// `extras`: what the provider takes besides
    /// ([`dialect::build_request_with`]).
    /// `issuer`: the directly connected Grok account the body is for. What
    /// another such account sealed goes to no one else.
    ///
    /// Also returns whether the router chose the body's `max_tokens` (a
    /// translation whose client set no cap); a client's own cap is never
    /// changed, except on a Gemini-native translation for a route with
    /// `image_generation`, which sends no output-token cap at all (Gemini
    /// image models such as Nano Banana 3 can refuse `maxOutputTokens`, and
    /// `/v1/images` never sends one).
    ///
    /// A translation to Anthropic always streams upstream: a non-streaming
    /// client gets the reply assembled as JSON (see [`Self::mode_for`]), and
    /// the idle timeout, not the first-progress one, bounds a long answer.
    #[allow(clippy::too_many_arguments)]
    async fn upstream_body(
        &mut self,
        dialect: ApiDialect,
        upstream_model: &str,
        producer: pill_router_core::ModelFamily,
        passthrough: bool,
        inline_images: bool,
        extras: dialect::ChatExtras,
        issuer: Option<&str>,
    ) -> Result<(Value, bool), BodyError> {
        self.strip_usage_chunk = false;
        self.thinking_recovered = false;
        let state = self.state;
        let now = state.router.now();
        let any_sealed = !state.reasoning_issuer.is_empty();
        let sealed_by_another = |sealed: &str| {
            let by = any_sealed.then(|| state.reasoning_issuer.issuer(sealed, now));
            by.flatten().is_some_and(|by| Some(by.as_str()) != issuer)
        };
        if passthrough {
            let mut b = self.ctx.body.clone();
            if let Some(o) = b.as_object_mut() {
                o.insert("model".into(), json!(upstream_model));
            }
            // A model that thinks by default rejects some thinking settings
            // (`disabled`, budgets, `between_tools`, depending on the model
            // and effort): first put the client's thinking in a form it
            // takes, so the sanitizer below sees what is sent.
            let normalized = dialect == ApiDialect::AnthropicMessages
                && dialect::anthropic::normalize_passthrough_thinking(&mut b, upstream_model);
            // Same-dialect passthrough still never forwards a foreign signature.
            self.sanitizer_modified = sanitize_passthrough_json(
                &mut b,
                dialect,
                producer,
                upstream_model,
                self.ctx.ns(),
                &self.state.signatures,
                sealed_by_another,
            ) > 0
                || normalized;
            if dialect == ApiDialect::OpenaiChat && self.ctx.client_stream {
                self.strip_usage_chunk = ensure_stream_usage(&mut b);
            }
            if inline_images {
                self.inline_own_images(&mut b).await?;
            }
            return Ok((b, false));
        }
        let mut c = self.canonical()?;
        c.check_image_urls()?;
        c.check_media_urls()?;
        // A part the wire cannot hold at all skips the target before any fetch.
        let wire = dialect::media_wire::MediaWire::Api(dialect);
        dialect::media_wire::precheck(wire, &c).map_err(BodyError::from)?;
        c.stream = self.ctx.client_stream || dialect == ApiDialect::AnthropicMessages;
        self.sanitizer_modified = sanitize_signatures(
            &mut c,
            producer,
            upstream_model,
            self.ctx.ns(),
            &self.state.signatures,
        ) > 0;
        // After the signatures are looked up, which may bring one back.
        if any_sealed {
            let dropped = thinking::drop_sealed_signatures(&mut c, sealed_by_another);
            self.sanitizer_modified |= dropped > 0;
        }
        self.prefetch_media(
            &mut c,
            wire,
            inline_images || dialect == ApiDialect::GeminiNative,
        )
        .await?;
        // After the signatures are looked up, which the client's names key.
        self.tool_names = (self.media.muse && dialect == ApiDialect::OpenaiChat)
            .then(|| dialect::muse::ToolNames::rename(&mut c).into());
        let mut body = dialect::build_request_with(dialect, &c, upstream_model, extras)?;
        if self.builds_uncapped(dialect) {
            dialect::gemini::drop_output_cap(&mut body);
        }
        let defaulted = c.max_tokens.is_none() && body.get("max_tokens").is_some_and(Value::is_u64);
        Ok((body, defaulted))
    }

    /// An upstream `400` refused replayed thinking because the conversation
    /// before it changed; the attempt gets one recovery on the same target
    /// ([`thinking::ReplayRetry`]). One ledger row of its own kind, with the
    /// router's own words: the upstream text is not kept, so nothing of the
    /// refused blocks is.
    fn note_thinking_replay_rejected(&self, t: &Target<'_>, status: Option<StatusCode>) {
        tracing::info!(
            target = %t.key,
            model = %t.upstream_model,
            "upstream refused replayed thinking (conversation changed); retrying once with drop_block"
        );
        record_error(
            self.state,
            self.ctx.error_caller,
            ErrorProvenance::Upstream,
            &self.plan.model,
            Some(&t.key),
            status.map(|s| s.as_u16()),
            thinking::THINKING_REPLAY_REJECTED,
            "upstream refused replayed thinking (conversation changed); retried with drop_block, else without thinking",
        );
    }

    /// Nothing more is tried for this request: the router stopped its
    /// harnesses, or its shutdown already cut this request.
    fn shut_down(&self) -> bool {
        self.state.shutdown.is_set() || self.cut_by_shutdown.load(Ordering::SeqCst)
    }

    /// Whether the current attempt's failure `msg` is the router's shutdown
    /// (see [`shutdown_cuts`]).
    fn cut_by_shutdown_msg(&self, msg: &str) -> bool {
        shutdown_cuts(self.state, self.harness_attempt, msg)
    }

    /// [`note_shutdown_cut`] for this request.
    fn note_shutdown_cut(&self, msg: &str) {
        note_shutdown_cut(
            self.state,
            self.ctx.error_caller,
            &self.plan.model,
            &self.cut_by_shutdown,
            msg,
        );
    }

    /// Record an upstream rejection for `target` without locking it.
    fn record_rejection(
        &self,
        t: &Target<'_>,
        kind: ErrorKind,
        status: Option<StatusCode>,
        msg: &str,
    ) {
        record_error(
            self.state,
            self.ctx.error_caller,
            ErrorProvenance::Upstream,
            &self.plan.model,
            Some(&t.key),
            status.map(|s| s.as_u16()),
            rejection_label(kind),
            msg,
        );
    }

    /// Note an upstream credit failure for the all-targets-failed answer.
    fn note_credit(
        &self,
        kind: CreditWarningKind,
        status: Option<StatusCode>,
        cooldown: Option<ChronoDuration>,
    ) {
        self.credit
            .lock()
            .note(kind, status.map(|s| s.as_u16()), cooldown);
    }

    /// Settle an API provider's key credit (see [`KeyCredit::finish`]) into
    /// this request's credit note; the failover message when credit decided.
    fn finish_credit(
        &self,
        credit: &KeyCredit,
        p: &ApiProviderConfig,
        upstream_model: &str,
        complete: bool,
    ) -> Option<String> {
        let (note, msg) = credit.finish(self.state, p, upstream_model, complete);
        self.credit.lock().merge(&note);
        msg
    }

    /// Log an empty completion from `t` with its metadata only (no prompt,
    /// body bytes or credentials). `from` is `upstream` or `harness`. An HTTP
    /// `upstream` body that decoded to nothing at all is logged as a
    /// "non-API 2xx response", so a search for empty completions does not
    /// count login or error pages; a harness stream is always an empty
    /// completion (see [`empty_log_label`]). The caller is named only by
    /// its session's [`session_tag`] and its product token, so a client
    /// that re-sends the same request can be told apart; never by its raw
    /// session key or full User-Agent.
    fn log_empty(&self, t: &Target<'_>, info: &EmptyInfo, from: &'static str) {
        let body_kind = if from == "harness" {
            "events"
        } else {
            body_label(info.body_kind)
        };
        tracing::warn!(
            session = %session_tag(self.ctx.session.as_ref()),
            client_product = self.ctx.client_product.as_deref().unwrap_or("-"),
            target = %t.key,
            model = %self.plan.model,
            decoded = info.decoded,
            stop_reason = info.stop_reason.as_deref().unwrap_or("-"),
            input_tokens = ?info.input_tokens,
            output_tokens = ?info.output_tokens,
            body_kind,
            buffered_bytes = info.buffered_bytes,
            events = %info.event_kinds.join(","),
            upstream_request_id = info.upstream_request_id.as_deref().unwrap_or("-"),
            "{} from {from}",
            empty_log_label(info.decoded, from)
        );
    }

    /// A reply that streamed no content but stopped on its token budget
    /// after spending output tokens: committed (the caller sees the real
    /// `max_tokens` / `length` stop), logged so a target that truncates at a
    /// token or two stays visible. Metadata only: no body bytes or text.
    fn log_budget_stop(&self, t: &Target<'_>, info: &EmptyInfo, from: &'static str) {
        tracing::info!(
            target = %t.key,
            model = %self.plan.model,
            stop_reason = info.stop_reason.as_deref().unwrap_or("-"),
            input_tokens = ?info.input_tokens,
            output_tokens = ?info.output_tokens,
            upstream_request_id = info.upstream_request_id.as_deref().unwrap_or("-"),
            "committed a content-free token-budget stop from {from}"
        );
    }

    /// An empty completion from `t`: recorded, but the target is not locked,
    /// gets no transient strike or breaker failure, and is not retried warm.
    fn empty_completion(&self, t: &Target<'_>, msg: &str) -> Outcome {
        record_error(
            self.state,
            self.ctx.error_caller,
            ErrorProvenance::Upstream,
            &self.plan.model,
            Some(&t.key),
            None,
            "empty_completion",
            msg,
        );
        Outcome::Empty(msg.to_string())
    }

    /// Handle an upstream rejection for `target` (locks + breaker + error event).
    /// `sent_at` is when the failing attempt was sent: transient failures are
    /// counted toward escalation by send time, so attempts that were in flight
    /// together count once.
    fn reject(
        &self,
        t: &Target<'_>,
        sent_at: DateTime<Utc>,
        kind: ErrorKind,
        status: Option<StatusCode>,
        retry: Option<ChronoDuration>,
        msg: &str,
    ) {
        // The router's own shutdown cut the attempt: not the target's fault.
        if self.cut_by_shutdown_msg(msg) {
            self.note_shutdown_cut(msg);
            return;
        }
        // The request deadline cut this attempt's wait short (it timed
        // out: [`is_wait_timeout`]) before the target had
        // [`DEADLINE_STRIKE_FLOOR_SECS`] to answer: not its fault. No error
        // row (the request's own `first_output_timeout` carries the text),
        // lock, strike or breaker failure; an undecided half-open probe is
        // released untouched with the admission. A status or error event
        // that came in time is penalized as always, even when it is
        // handled after the deadline.
        if kind == ErrorKind::Transient
            && is_wait_timeout(status, msg)
            && self.deadline_cut() == Some(false)
        {
            tracing::debug!(
                target = %t.key,
                model = %self.plan.model,
                "request deadline cut a short first-progress wait; target not penalized"
            );
            self.note_attempt_fail(RouteSwitchReason::FailoverAttemptError);
            return;
        }
        self.record_rejection(t, kind, status, msg);
        self.note_failed_attempt(kind, status);
        self.note_attempt_fail(attempt_fail_reason(kind, status));
        match kind {
            ErrorKind::QuotaExhausted => match t.account {
                Some(_) if self.headers_late_rejection.load(Ordering::Relaxed) => {}
                Some(a) => {
                    let l = AccountLock {
                        key: &t.key,
                        account_id: &a.id,
                        model: &self.plan.model,
                        kind: LockKind::Hard,
                        retry_after: retry,
                        until: None,
                        reason: msg,
                        sent_at: Some(sent_at),
                        auth: false,
                    };
                    // The rate-limit headers of this same reply already
                    // locked (and reported) the account at its limit.
                    if self.headers_hard_locked.load(Ordering::Relaxed) {
                        self.state.lock_account_already_reported(l);
                    } else {
                        self.state.lock_account(l);
                    }
                }
                None => {
                    self.state
                        .router
                        .observe_rejection(&t.key, LockKind::Hard, retry, None, msg);
                }
            },
            ErrorKind::Transient => {
                let retry = retry.or(Some(ChronoDuration::seconds(DEFAULT_TRANSIENT_LOCK_SECS)));
                // API providers: the lock, streak and breaker belong to the
                // failing upstream model, not the whole provider.
                match (t.api, t.account) {
                    (Some(p), _) => {
                        self.state
                            .pool
                            .record_failed_send(p, &t.upstream_model, msg);
                        self.state.router.observe_rejection_at(
                            &api_model_key(&p.id, &t.upstream_model),
                            LockKind::Transient,
                            retry,
                            None,
                            msg,
                            Some(sent_at),
                        );
                    }
                    (None, Some(a)) => self.state.lock_account(AccountLock {
                        key: &t.key,
                        account_id: &a.id,
                        model: &self.plan.model,
                        kind: LockKind::Transient,
                        retry_after: retry,
                        until: None,
                        reason: msg,
                        sent_at: Some(sent_at),
                        auth: false,
                    }),
                    (None, None) => self.state.router.observe_rejection_at(
                        &t.key,
                        LockKind::Transient,
                        retry,
                        None,
                        msg,
                        Some(sent_at),
                    ),
                }
            }
            ErrorKind::Auth => {
                if let Some(a) = t.account {
                    self.state
                        .router
                        .quotas()
                        .set_flags(&a.id, Some(true), None);
                    self.state.lock_account(AccountLock {
                        key: &t.key,
                        account_id: &a.id,
                        model: &self.plan.model,
                        kind: LockKind::Hard,
                        retry_after: Some(ChronoDuration::minutes(5)),
                        until: None,
                        reason: msg,
                        sent_at: None,
                        auth: true,
                    });
                }
            }
            // Subscription targets: no lock (a prepaid-credit error is not a
            // quota window); the request fails over and the answer says why
            // (noted by `note_failed_attempt`). API providers handle credit
            // in `attempt_api` instead.
            ErrorKind::CreditReservation | ErrorKind::CreditExhausted => {}
            // The admission guard releases an undecided half-open probe.
            ErrorKind::Invalid | ErrorKind::Other | ErrorKind::CallerStalled => {}
        }
    }

    /// A failed web-search attempt on `t`, in place of [`Self::reject`] and
    /// the per-dialect error paths. It stays with the request: recorded in
    /// the operator error log, and a rate limit or overload locks the
    /// target's search-only key ([`search_lock_key`]) so repeated searches
    /// back off from it. No health, sign-in flag, account or `(account,
    /// model)` lock, breaker, credit note, negative cache or affinity change,
    /// and the client never sees the upstream text: the request fails over
    /// and, if nothing serves, [`search_failed_response`] answers.
    fn search_failure(
        &mut self,
        t: &Target<'_>,
        sent_at: DateTime<Utc>,
        kind: ErrorKind,
        status: Option<StatusCode>,
        headers: &HeaderMap,
        text: &str,
    ) -> Outcome {
        // As in [`Self::reject`]: the router's shutdown is no search failure.
        if self.cut_by_shutdown_msg(text) {
            self.note_shutdown_cut(text);
            return Outcome::Next(SHUTDOWN_CUT_MSG.to_string());
        }
        // As in [`Self::reject`]: a short wait the request deadline cut is
        // no failure of the target's (no row, no search lock).
        if kind == ErrorKind::Transient
            && is_wait_timeout(status, text)
            && self.deadline_cut() == Some(false)
        {
            self.search_tally.last_retry = Some(RetryAt::Unknown);
            return Outcome::Next(text.to_string());
        }
        let f = SearchFailure::classify(
            kind,
            status,
            text,
            &self.plan.model,
            &t.upstream_model,
            t.account.is_some(),
        );
        let code = status.map(|s| s.as_u16());
        record_error(
            self.state,
            self.ctx.error_caller,
            ErrorProvenance::Upstream,
            &self.plan.model,
            Some(&t.key),
            code,
            f.code(),
            text,
        );
        let retry = match f {
            SearchFailure::Unavailable
                if matches!(kind, ErrorKind::QuotaExhausted | ErrorKind::Transient) =>
            {
                let key = search_lock_key(t);
                let wait = retry_hint(headers, text)
                    .filter(|d| *d > ChronoDuration::zero())
                    .unwrap_or_else(|| ChronoDuration::seconds(DEFAULT_TRANSIENT_LOCK_SECS));
                let router = &self.state.router;
                // The lock carries the short code, never the body.
                router.observe_rejection_at(
                    &key,
                    LockKind::Transient,
                    Some(wait),
                    None,
                    f.code(),
                    Some(sent_at),
                );
                router
                    .locks()
                    .get(&key, router.now())
                    .map_or(RetryAt::Unknown, |l| RetryAt::At(l.until))
            }
            SearchFailure::Unavailable => RetryAt::Unknown,
            SearchFailure::BadRequest => {
                self.search_tally.bad_request = true;
                RetryAt::Never
            }
            SearchFailure::Auth | SearchFailure::Refused | SearchFailure::NoEndpoint => {
                RetryAt::Never
            }
        };
        self.search_tally.last_retry = Some(retry);
        tracing::warn!(
            target = %t.key,
            model = %self.plan.model,
            status = code,
            code = f.code(),
            "web search attempt failed; trying the next target"
        );
        Outcome::Next(match code {
            Some(c) => format!("{} (upstream {c})", f.code()),
            None => f.code().to_string(),
        })
    }

    /// Request-level bookkeeping for an attempt that failed with `kind`,
    /// before commit ([`Self::reject`]) or in a drained reply the client
    /// never saw: the same-account blip retry, and the all-targets-failed
    /// credit answer.
    fn note_failed_attempt(&self, kind: ErrorKind, status: Option<StatusCode>) {
        self.transient_failure
            .store(kind == ErrorKind::Transient, Ordering::Relaxed);
        if matches!(kind, ErrorKind::Transient | ErrorKind::QuotaExhausted) {
            // A retry may get past this one, so a credit answer must not
            // tell the client to stop retrying.
            self.credit.lock().had_retryable_failure = true;
        }
        match kind {
            ErrorKind::CreditReservation => {
                self.note_credit(CreditWarningKind::LowCredit, status, None);
            }
            ErrorKind::CreditExhausted => {
                self.note_credit(CreditWarningKind::Exhausted, status, None);
            }
            _ => {}
        }
    }

    /// A target's reply is going to the client: bind the session to it. A
    /// web search never moves the session: it may be served by a target the
    /// conversation does not use. (Its latency sample is the time to first
    /// output, recorded by the [`Tracker`] as that output comes.)
    fn note_committed(&self, t: &Target<'_>) {
        if let Some(s) = &self.ctx.session
            && !self.is_search()
        {
            self.state.router.bind(&self.plan.model, s, &t.key);
        }
    }

    /// Turn a committed source into the client response.
    ///
    /// The session binding is recorded now; the target's latency once its
    /// first real output comes (now, if the peek saw it; see [`Tracker`]),
    /// never for a reply with none; its success only once the stream
    /// completes (see [`Settle`]).
    ///
    /// A non-streaming translated reply is drained whole before the client
    /// sees a byte, so a retryable upstream failure inside it (see
    /// [`drained_failover`]) penalizes the target and answers
    /// [`Outcome::Next`]: the request fails over like a rejection before
    /// commit. Its latency and binding are then only recorded once the drain
    /// gives an answer the client gets.
    #[allow(clippy::too_many_arguments)]
    async fn commit(
        &mut self,
        t: &Target<'_>,
        mut source: Source,
        mut buffered: Vec<Chunk>,
        mode: Mode,
        sent_at: DateTime<Utc>,
        timing: CommitTiming,
        provider_guard: Option<InFlightGuard>,
        admission: Option<Admission>,
        typed: Option<TypedErrorSlot>,
    ) -> Outcome {
        let state = self.state.clone();
        let drains = matches!(mode, Mode::Translate) && !self.ctx.client_stream;
        if matches!(mode, Mode::Passthrough) {
            // The upstream's bytes go out as they came: no event to put in order.
            buffered.extend(source.stop_holding());
        }
        let mut diag = self.commit_diag(t, matches!(mode, Mode::Passthrough), timing.ttft_ms);
        if !drains {
            self.note_committed(t);
            if let Some(ms) = timing.first_output_ms {
                state.router.record_latency(&t.key, ms);
            }
            self.record_committed_prefix();
        }
        // A half-open probe that made progress frees its slot now, so other
        // requests are not refused for a whole (possibly long) stream. The
        // breaker stays half-open until the stream's verdict closes it (clean
        // end) or reopens it (failure after commit).
        let mut admission = admission;
        if let Some(a) = admission.as_mut() {
            a.release_probe();
        }
        let mut settle = Settle {
            state: state.clone(),
            model: self.plan.model.clone(),
            target_key: t.key.clone(),
            api: t.api.cloned(),
            upstream_model: t.upstream_model.clone(),
            account_id: t.account.map(|a| a.id.clone()),
            account_provider: t.account.map(|a| a.provider),
            session: self.ctx.session.clone(),
            caller: self.ctx.error_caller,
            sent_at,
            typed,
            search_lock: self.is_search().then(|| search_lock_key(t)),
            cut_by_shutdown: self.cut_by_shutdown.clone(),
            harness: self.harness_attempt,
            settled: false,
        };
        let reported = reported_family(&buffered);
        let producer = committed_family(t, reported, self.ctx.ns(), &state.signatures);
        if let Some(key) = t.report_key()
            && let Some(f) = reported
        {
            state.signatures.note_target(self.ctx.ns(), &key, f);
        }
        let paid = t.api.map(|p| p.pricing.clone());
        let mut tracker = Tracker {
            state: state.clone(),
            model: self.plan.model.clone(),
            target: t.key.clone(),
            started: timing.started,
            first_output_ms: timing.first_output_ms,
            live_latency: !drains,
            equiv_pricing: if paid.is_none() {
                Some(reference_pricing(self.cfg, &self.plan.model))
            } else {
                None
            },
            paid_pricing: paid,
            caller_key: self.ctx.caller.as_ref().and_then(|c| c.api_key_id.clone()),
            ns: self.ctx.ns(),
            usage: Usage::default(),
            images: 0,
            output_bytes: 0,
            held_bytes: 0,
            reported_bytes: 0,
            input_estimate: self.ctx.body_len as u64 / BYTES_PER_TOKEN,
            ended: false,
            capture: SignatureCapture::new(producer).on_wire(t.upstream_dialect),
            grok_account: t
                .account
                .filter(|_| t.is_direct_grok())
                .map(|a| a.id.clone()),
            message_id: None,
            translated: matches!(mode, Mode::Translate),
            diag: diag.clone(),
            failed_over: false,
            _session: Some(state.router.session_started(&t.key)),
            _provider: provider_guard,
            _request: self.request_guard.take(),
            _admission: admission,
        };
        let client = self.client();
        let shown = reply_family(producer, t.upstream_dialect, client);
        // A translated reply always names the model the client asked for
        // (its alias, never the canonical or upstream id), whatever upstream
        // reports; passthrough streams upstream bytes verbatim.
        let model = self.ctx.model.clone();
        let muse = self
            .media
            .muse
            .then(|| dialect::muse::MuseReply::new(self.tool_names.clone()));
        let kind = source.body_kind();
        // A stream must end with a stop or an error event; a whole JSON body
        // needs none.
        let expects_terminal = matches!(source, Source::Sse { .. } | Source::Events(_));
        if !drains {
            // What the peek read counts even if the client leaves before it
            // reads any of it. (A drain observes it all itself.)
            for chunk in &buffered {
                tracker.observe_chunk(chunk);
            }
            // A JSON body was read whole by the peek.
            tracker.ended |= !expects_terminal;
        }
        match mode {
            Mode::Passthrough => {
                let content_type = kind.content_type();
                let sse = kind == BodyKind::Sse;
                let strip_usage = self.strip_usage_chunk && sse;
                let body = async_stream::stream! {
                    let mut strip = UsageStripper::new(strip_usage);
                    let mut terminal = false;
                    let mut saw_error = false;
                    // Whether the bytes sent so far end on an SSE frame boundary.
                    let mut at_boundary = true;
                    let mut chunks = buffered.into_iter();
                    let mut failed = false;
                    loop {
                        // Buffered chunks were observed at commit.
                        let (chunk, unseen) = match chunks.next() {
                            Some(c) => (c, false),
                            None => match source.next().await {
                                Some(Ok(c)) => (c, true),
                                // Completed already: a transport error after
                                // the stop event is no failure (see below).
                                Some(Err(_)) if terminal && !saw_error => break,
                                Some(Err(e)) => {
                                    failed = true;
                                    tracker.ended = true;
                                    settle.penalize(ErrorKind::Transient, "mid_stream_error", &e);
                                    if sse {
                                        // End the body cleanly after the error
                                        // event: an `Err` right behind it makes
                                        // hyper abort before the frame is flushed.
                                        let mut frame = Vec::new();
                                        if !at_boundary {
                                            frame.extend_from_slice(b"\n\n");
                                        }
                                        frame.extend_from_slice(&dialect::sse_error_frame(client, &e));
                                        yield Ok::<Bytes, std::io::Error>(Bytes::from(frame));
                                    } else {
                                        yield Err(std::io::Error::other(e));
                                    }
                                    break;
                                }
                                None => break,
                            },
                        };
                        if unseen {
                            tracker.observe_chunk(&chunk);
                        }
                        for ev in &chunk.events {
                            match ev {
                                StreamEvent::Stop { .. } => terminal = true,
                                StreamEvent::Error { kind, message } => {
                                    // The upstream's own error frame is forwarded verbatim.
                                    terminal = true;
                                    saw_error = true;
                                    settle.penalize(*kind, "mid_stream_error", message);
                                }
                                _ => {}
                            }
                        }
                        if let Some(raw) = chunk.raw.and_then(|r| strip.filter(r)) {
                            if !raw.is_empty() {
                                at_boundary = ends_frame(&raw);
                            }
                            yield Ok(raw);
                        }
                    }
                    tracker.ended = true;
                    if !failed {
                        if let Some(rest) = strip.finish() {
                            if !rest.is_empty() {
                                at_boundary = ends_frame(&rest);
                            }
                            yield Ok(rest);
                        }
                        if !saw_error {
                            if expects_terminal && !terminal {
                                settle.penalize(
                                    ErrorKind::Transient,
                                    "truncated_stream",
                                    TRUNCATED_STREAM_MSG,
                                );
                                if sse {
                                    let mut frame = Vec::new();
                                    if !at_boundary {
                                        frame.extend_from_slice(b"\n\n");
                                    }
                                    frame.extend_from_slice(&dialect::sse_error_frame(
                                        client,
                                        TRUNCATED_STREAM_MSG,
                                    ));
                                    yield Ok(Bytes::from(frame));
                                }
                            } else {
                                settle.record_clean_success(tracker.first_output_ms);
                            }
                        }
                    }
                    drop(tracker);
                };
                let mut resp = Response::new(Body::from_stream(body));
                resp.headers_mut()
                    .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
                if let Some(ts) = self.client_turn_state(t) {
                    resp.headers_mut().insert(CODEX_TURN_STATE_HEADER, ts);
                }
                diag.apply_headers(resp.headers_mut());
                Outcome::Done(resp)
            }
            Mode::Translate if self.ctx.client_stream => {
                let mut writer = dialect::writer_for_reply(client, &model, shown, muse);
                let body = async_stream::stream! {
                    let mut terminal = false;
                    let mut failed = false;
                    let mut chunks = buffered.into_iter();
                    'read: loop {
                        // Buffered chunks were observed at commit.
                        let (mut chunk, unseen) = match chunks.next() {
                            Some(c) => (c, false),
                            None => match source.next().await {
                                Some(Ok(c)) => (c, true),
                                // Completed already: finish cleanly below.
                                // Not while a call is held: it is lost.
                                Some(Err(_)) if terminal && source.held_bytes() == 0 => break 'read,
                                Some(Err(e)) => {
                                    failed = true;
                                    tracker.ended = true;
                                    settle.penalize(ErrorKind::Transient, "mid_stream_error", &e);
                                    let ev = StreamEvent::Error { kind: ErrorKind::Transient, message: e };
                                    for b in writer.write(&ev) { yield Ok::<Bytes, std::io::Error>(b); }
                                    break 'read;
                                }
                                None => break 'read,
                            },
                        };
                        // Before any of it is written: the client may leave
                        // at each write. An error ends the reply below.
                        if unseen {
                            let error = |e: &StreamEvent| matches!(e, StreamEvent::Error { .. });
                            if let Some(at) = chunk.events.iter().position(error) {
                                chunk.events.truncate(at + 1);
                            }
                            tracker.observe_chunk(&chunk);
                        }
                        for ev in &chunk.events {
                            if let StreamEvent::Error { kind, message } = ev {
                                // An error ends the reply: never follow it with a clean stop.
                                failed = true;
                                settle.penalize(*kind, "mid_stream_error", message);
                                for b in writer.write(ev) { yield Ok(b); }
                                break 'read;
                            }
                            terminal |= matches!(ev, StreamEvent::Stop { .. });
                            let out = writer.write(ev);
                            tracker.note_client_message_id(writer.emitted_message_id());
                            for b in out { yield Ok(b); }
                        }
                        // As for a reply buffered whole: no verdict on the
                        // target. What is held is not handed out: the call
                        // before it is unfinished.
                        let held = source.held_bytes();
                        if held > MAX_NON_STREAM_ASSEMBLE_BYTES {
                            log_too_large(&settle.target_key, &settle.model, held);
                            failed = true;
                            let ev = StreamEvent::Error {
                                kind: ErrorKind::Transient,
                                message: TOO_LARGE_MSG.into(),
                            };
                            for b in writer.write(&ev) { yield Ok(b); }
                            break 'read;
                        }
                    }
                    tracker.ended = true;
                    if !failed {
                        if expects_terminal && !terminal {
                            settle.penalize(ErrorKind::Transient, "truncated_stream", TRUNCATED_STREAM_MSG);
                            let ev = StreamEvent::Error {
                                kind: ErrorKind::Transient,
                                message: TRUNCATED_STREAM_MSG.into(),
                            };
                            for b in writer.write(&ev) { yield Ok(b); }
                        } else {
                            settle.record_clean_success(tracker.first_output_ms);
                            for b in writer.finish() { yield Ok(b); }
                        }
                    }
                    tracker.note_client_message_id(writer.emitted_message_id());
                    drop(tracker);
                };
                let mut resp = Response::new(Body::from_stream(body));
                resp.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream"),
                );
                resp.headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
                if let Some(ts) = self.client_turn_state(t) {
                    resp.headers_mut().insert(CODEX_TURN_STATE_HEADER, ts);
                }
                diag.apply_headers(resp.headers_mut());
                Outcome::Done(resp)
            }
            Mode::Translate => {
                // Non-stream client: drain everything first so an upstream error
                // becomes an error response, never a 200 with an empty `stop`;
                // a stream cut short or too large to buffer is a 502 too.
                let keep = dialect::client_keeps_signatures(client, shown);
                // Responses SSE for a Responses client (Codex's forced
                // `stream: true`): rebuild the upstream's own object instead of
                // re-assembling it from neutral events.
                let lossless = (kind == BodyKind::Sse
                    && client == ApiDialect::OpenaiResponses
                    && t.upstream_dialect == Some(ApiDialect::OpenaiResponses))
                .then(ResponsesCollector::default);
                let drained = drain_non_stream(
                    &mut source,
                    buffered,
                    |chunk| tracker.observe_chunk(chunk),
                    keep,
                    lossless,
                    MAX_NON_STREAM_ASSEMBLE_BYTES,
                )
                .await;
                tracker.ended = true;
                // A Grok account no longer asked directly is blamed for no
                // error, and none of them is the answer.
                let cut_off = drained_error(&drained)
                    .filter(|_| t.is_direct_grok())
                    .and_then(|e| Some((e, grok_direct::cut_off(&state, &t.account?.id)?)));
                if let Some(((kind, code, msg), why)) = cut_off
                    && !self.shut_down()
                {
                    settle.penalize(kind, code, &msg);
                    self.request_guard = tracker._request.take();
                    tracker.failed_over = true;
                    drop(tracker);
                    return Outcome::Next(why.into());
                }
                // Nothing reached the client yet: a retryable failure moves
                // the request on to the next target instead of answering it.
                if let Some((kind, code, msg)) = drained_failover(&drained) {
                    settle.penalize(kind, code, &msg);
                    // The router's own shutdown cut it: no failover in an
                    // exiting process. The client is told to retry; nothing
                    // answered it, so it is no served request (spent usage
                    // is still recorded).
                    if self.shut_down() {
                        tracker.failed_over = true;
                        drop(tracker);
                        return Outcome::Client(shutdown_cut_response(client));
                    }
                    let lacks_model = t.is_direct_grok()
                        && grok_direct::refuses_model(kind, &msg, &t.upstream_model);
                    // As for the same refusal before commit: no failure of
                    // the account's.
                    if !lacks_model {
                        self.note_failed_attempt(kind, None);
                        self.note_attempt_fail(attempt_fail_reason(kind, None));
                    }
                    // The request is still in flight on its next target.
                    self.request_guard = tracker._request.take();
                    tracker.failed_over = true;
                    drop(tracker);
                    tracing::warn!(
                        target = %t.key,
                        model = %self.plan.model,
                        code,
                        "non-streaming reply failed before reaching the client; failing over"
                    );
                    if lacks_model {
                        return self.grok_model_unsupported();
                    }
                    return Outcome::Next(msg);
                }
                // A harness that turned its speed down while the reply was
                // collected (Claude Code refusing fast mode at the turn's
                // result) ran slower than the speed read at the first output:
                // nothing reached the client yet, so the reply says so.
                if let Some(slower) = self.speed_lowered_since(diag.speed_used) {
                    self.speed_used = Some(slower);
                    diag.speed_used = Some(slower);
                    tracker.diag.speed_used = Some(slower);
                }
                self.note_committed(t);
                // The answer reaches the client: its latency sample, once,
                // at its first output (none for a reply without any).
                if let Some(ms) = tracker.first_output_ms {
                    state.router.record_latency(&t.key, ms);
                }
                self.record_committed_prefix();
                match &drained {
                    Drained::Done { assembled, .. } => match &assembled.error {
                        // Not retryable elsewhere (see `drained_failover`):
                        // recorded only, and answered to the client.
                        Some((ek, msg)) => settle.penalize(*ek, "mid_stream_error", msg),
                        None => settle.record_clean_success(tracker.first_output_ms),
                    },
                    // Too large to assemble is no verdict on the target.
                    Drained::TooLarge(held) => log_too_large(&t.key, &self.plan.model, *held),
                    // Always failed over above; settled the same way regardless.
                    Drained::Truncated => settle.penalize(
                        ErrorKind::Transient,
                        "truncated_stream",
                        TRUNCATED_STREAM_MSG,
                    ),
                }
                let (mut resp, id) = drained_reply(client, &model, keep, muse.as_ref(), drained);
                tracker.note_client_message_id(id.as_deref());
                drop(tracker);
                if let Some(ts) = self.client_turn_state(t) {
                    resp.headers_mut().insert(CODEX_TURN_STATE_HEADER, ts);
                }
                diag.apply_headers(resp.headers_mut());
                Outcome::Done(resp)
            }
        }
    }

    /// Wrap a successful HTTP response into a source (sniffing the body regardless of headers).
    /// Also returns the sniffed kind: an unrecognized body is read as SSE, so
    /// the source alone cannot say it was not one.
    async fn http_source(
        &self,
        resp: reqwest::Response,
        dialect: ApiDialect,
        timeouts: Timeouts,
        deadline: tokio::time::Instant,
        errors: ReplyErrors,
    ) -> Result<(Source, BodyKind), String> {
        let stream = resp.bytes_stream().boxed();
        let (kind, body) = match tokio::time::timeout_at(deadline, sniff_body(stream)).await {
            Err(_) => return Err(TIMEOUT_BODY.into()),
            Ok(r) => r.map_err(|e| format!("upstream body error: {e}"))?,
        };
        let idle = timeouts.idle;
        let source = match kind {
            BodyKind::Sse => Source::Sse {
                body,
                parser: SseParser::new(),
                decoder: dialect::decoder_for(dialect),
                done: false,
                idle,
                errors,
            },
            BodyKind::Json => Source::Json {
                body: Some(body),
                dialect,
                idle,
                errors,
            },
            BodyKind::Unknown => {
                // Empty or unrecognized: decode as SSE so an empty body reads as an empty stream.
                Source::Sse {
                    body,
                    parser: SseParser::new(),
                    decoder: dialect::decoder_for(dialect),
                    done: false,
                    idle,
                    errors,
                }
            }
        };
        Ok((source, kind))
    }

    fn mode_for(
        &self,
        upstream: ApiDialect,
        kind: BodyKind,
        passthrough_body: bool,
        producer: pill_router_core::ModelFamily,
    ) -> Mode {
        if !passthrough_body || upstream != self.client() {
            return Mode::Translate;
        }
        if self.ctx.endpoint.is_json_passthrough() {
            return Mode::Passthrough;
        }
        // Raw bytes would carry foreign-family signatures to the client
        // (e.g. a Gemini model behind an Anthropic-dialect API): re-encode.
        if matches!(
            self.client(),
            ApiDialect::AnthropicMessages | ApiDialect::OpenaiResponses
        ) && !dialect::client_keeps_signatures(
            self.client(),
            reply_family(producer, Some(upstream), self.client()),
        ) {
            return Mode::Translate;
        }
        let upstream_streams = kind == BodyKind::Sse;
        if upstream_streams == self.ctx.client_stream {
            Mode::Passthrough
        } else {
            Mode::Translate
        }
    }

    /// How an upstream error status of an attempt on `t` is classified, with
    /// every model name the client controls in it masked out of the text.
    fn status_kind(
        &self,
        t: &Target<'_>,
        status: StatusCode,
        headers: &HeaderMap,
        text: &str,
        retry_statuses: &[u16],
    ) -> ErrorKind {
        let ids = [
            self.ctx.model.as_str(),
            self.plan.model.as_str(),
            t.upstream_model.as_str(),
        ];
        classify_status(status, headers, text, retry_statuses, &ids)
    }

    /// Shared tail of an HTTP attempt once headers are back.
    #[allow(clippy::too_many_arguments)]
    async fn finish_http(
        &mut self,
        t: &Target<'_>,
        sent: Sent,
        sent_at: DateTime<Utc>,
        started: tokio::time::Instant,
        passthrough_body: bool,
        retry_statuses: &[u16],
        provider_guard: Option<InFlightGuard>,
        // Taken only when the response commits; otherwise it stays with the
        // caller until the rejection has been recorded.
        admission: &mut Option<Admission>,
        // Settled once the reply commits, fails or proves empty.
        mut left: Option<&mut LeftCharge>,
        timeouts: Timeouts,
        deadline: tokio::time::Instant,
        // The access tokens a Grok account was asked directly with.
        grok_tokens: &[SecretString],
    ) -> Result<Outcome, (ErrorKind, Option<StatusCode>, HeaderMap, String)> {
        let dialect = t.upstream_dialect.expect("http target has a dialect");
        match sent {
            Sent::Network(e) => Err((ErrorKind::Transient, None, HeaderMap::new(), e)),
            Sent::Status(status, headers, text) => {
                let kind = self.status_kind(t, status, &headers, &text, retry_statuses);
                Err((kind, Some(status), headers, text))
            }
            Sent::Ok(resp) => {
                let request_id = upstream_request_id(resp.headers());
                let errors = ReplyErrors {
                    // Every model name the client controls in this attempt.
                    mask: vec![
                        self.ctx.model.clone(),
                        self.plan.model.clone(),
                        t.upstream_model.clone(),
                    ],
                    grok: t.is_direct_grok().then(|| grok_direct::Asked {
                        tokens: grok_tokens.to_vec(),
                        model: t.upstream_model.clone(),
                    }),
                };
                let (mut source, sniffed) = self
                    .http_source(resp, dialect, timeouts, deadline, errors)
                    .await
                    .map_err(|e| (ErrorKind::Transient, None, HeaderMap::new(), e))?;
                let require_progress = !self.ctx.endpoint.is_json_passthrough();
                let mut unused = Usage::default();
                let reported = match left.as_deref_mut() {
                    Some(l) => &mut l.usage,
                    None => &mut unused,
                };
                let peeked = peek(&mut source, require_progress, started, deadline, reported).await;
                if let Some(l) = left {
                    l.settled();
                }
                match peeked {
                    Peek::Committed {
                        buffered,
                        ttft_ms,
                        first_output_ms,
                        budget_stop,
                    } => {
                        if let Some(mut info) = budget_stop {
                            info.upstream_request_id = request_id;
                            self.log_budget_stop(t, &info, "upstream");
                        }
                        let producer = committed_family(
                            t,
                            reported_family(&buffered),
                            self.ctx.ns(),
                            &self.state.signatures,
                        );
                        let mode =
                            self.mode_for(dialect, source.body_kind(), passthrough_body, producer);
                        Ok(self
                            .commit(
                                t,
                                source,
                                buffered,
                                mode,
                                sent_at,
                                CommitTiming {
                                    started,
                                    ttft_ms,
                                    first_output_ms,
                                },
                                provider_guard,
                                admission.take(),
                                None,
                            )
                            .await)
                    }
                    Peek::Failed { kind, message } => Err((kind, None, HeaderMap::new(), message)),
                    Peek::Empty(mut info) => {
                        info.upstream_request_id = request_id;
                        info.body_kind = sniffed;
                        self.log_empty(t, &info, "upstream");
                        let suffix = info.suffix(true);
                        if info.decoded {
                            Ok(self.empty_completion(
                                t,
                                &format!("empty completion from upstream{suffix}"),
                            ))
                        } else {
                            // Not an API response: a misbehaving target, handled like
                            // any transient upstream failure (lock, strike, breaker).
                            Err((
                                ErrorKind::Transient,
                                None,
                                HeaderMap::new(),
                                format!(
                                    "upstream returned a 2xx body that is not an API response{suffix}"
                                ),
                            ))
                        }
                    }
                }
            }
        }
    }

    fn client_error(&self, status: StatusCode, text: &str, upstream: ApiDialect) -> Response {
        if upstream == self.client() {
            let mut resp = Response::new(Body::from(text.to_string()));
            *resp.status_mut() = status;
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            return resp;
        }
        error_response(self.client(), status, "invalid_request_error", text)
    }

    /// A wildcard route's upstream said the model definitively does not
    /// exist: hold it in the negative cache so repeats fail fast (404)
    /// without reaching the upstream. Explicit and discovered routes, plan
    /// refusals and every other failure never touch the cache.
    fn note_model_not_found(&self, status: Option<StatusCode>, text: &str, upstream_model: &str) {
        if !self.plan.source.is_wildcard()
            || !crate::canonical::is_definitive_model_not_found(
                status,
                text,
                &self.plan.model,
                upstream_model,
            )
        {
            return;
        }
        let router = &self.state.router;
        router.catalog().record_negative(
            &self.plan.model,
            router.now(),
            self.cfg.catalog.negative_cache_ttl_secs,
        );
        tracing::info!(
            model = %self.plan.model,
            status = status.map(|s| s.as_u16()),
            "upstream does not know this wildcard-routed model; refusing it for a while"
        );
    }

    /// Client response for an upstream `Invalid` rejection. With an HTTP
    /// status the upstream body is relayed; an in-stream error (no status)
    /// carries only a message, so it becomes a 400 client-dialect error with
    /// `x-should-retry: false` (the same request fails the same way again,
    /// as a content-policy refusal does on every account).
    fn invalid_request(
        &self,
        status: Option<StatusCode>,
        text: &str,
        upstream: ApiDialect,
    ) -> Response {
        match status {
            Some(status) => self.client_error(status, text, upstream),
            None => {
                let mut resp = error_response(
                    self.client(),
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    &format!("upstream error: {text}"),
                );
                resp.headers_mut().insert(
                    header::HeaderName::from_static("x-should-retry"),
                    HeaderValue::from_static("false"),
                );
                resp
            }
        }
    }

    /// The attempt on `p`, which has no URL ([`api_url`]) for this request's
    /// endpoint: only a compaction or a web search has none on some dialects.
    fn decline_api(&mut self, p: &ApiProviderConfig) -> Outcome {
        self.trying(&api_key(&p.id), Transport::Http);
        self.passthrough_declined = self.ctx.endpoint.is_json_passthrough();
        Outcome::Next(format!(
            "provider `{}` does not support this endpoint",
            p.id
        ))
    }

    /// The attempt on `p` at `url` ([`api_url`]).
    async fn attempt_api(
        &mut self,
        p: &'a ApiProviderConfig,
        url: String,
        admission: Admission,
    ) -> Outcome {
        // `admission` (breaker probe + spend reservation) is released on every
        // path out of here unless the committed response takes ownership.
        let mut admission = Some(admission);
        self.trying(&api_key(&p.id), Transport::Http);
        let upstream_model = p.upstream_model(&self.plan.model).to_string();
        let target = Target {
            key: api_key(&p.id),
            upstream_dialect: Some(p.dialect),
            upstream_model: upstream_model.clone(),
            api: Some(p),
            account: None,
        };
        // Web search has its own request schema: the provider's transforms
        // (written for Responses turns) never touch it, and it is never
        // translated (`api_url` has none for any other dialect).
        let search = self.ctx.endpoint == Endpoint::Search;
        let passthrough = forwards_body(self.ctx.endpoint, p);
        if self.media_blocked(&target.key, passthrough, false) {
            return self.media_skip(&target.key);
        }
        let extras = dialect::ChatExtras {
            send_reasoning: p.transforms.send_reasoning_content,
            response_format: p.transforms.response_format_for(&upstream_model),
        };
        let (mut body, defaulted) = match self
            .upstream_body(
                p.dialect,
                &upstream_model,
                target.family_seen(self.ctx.ns(), &self.state.signatures),
                passthrough,
                p.transforms.inline_remote_images && !search,
                extras,
                None,
            )
            .await
        {
            Ok(b) => b,
            Err(e) => return self.body_error(&api_key(&p.id), e, true),
        };
        if self.client() == ApiDialect::OpenaiResponses
            && p.dialect == ApiDialect::OpenaiChat
            && let Some(format) =
                dialect::answer_format::unsent(self.ctx.body.get("text"), extras.response_format)
        {
            tracing::warn!(
                provider = %p.id,
                model = %upstream_model,
                format = ?format,
                "the client's answer format is not sent to this provider: the model may answer in free text"
            );
        }
        // The requested speed, in this provider's own field (web search
        // never has one: its body goes as sent).
        let speed_pick = self.speed_pick(Some(p.dialect), None, true, &upstream_model);
        if let Some(sp) = &speed_pick {
            speed::set_speed_field(&mut body, p.dialect, sp.wire.as_deref());
        }
        let defaulted = !search && prepare_api_body(&mut body, p, &upstream_model, defaulted);
        // What the body now asks for after the provider's transforms (an
        // enforced `service_tier` or a dropped field decides over the
        // request), and whether a 400 about it (or a 429 to it) gets one
        // retry at standard: never one that undoes an enforced tier.
        let speed_sent = speed_pick
            .as_ref()
            .map(|_| speed::requested_speed(p.dialect, &body).unwrap_or(speed::STANDARD));
        let speed_downgradable = speed_pick.as_ref().is_some_and(|sp| sp.wire.is_some())
            && speed_sent.is_some_and(|s| s != speed::STANDARD)
            && (p.dialect == ApiDialect::AnthropicMessages
                || p.transforms.enforce_service_tier.is_none());
        // The router's own `default` for a requested standard (OpenAI API
        // providers only, never an enforced tier): a provider that refuses
        // `service_tier`, or that value, gets one retry without the field.
        // It still runs at standard, so no `speed_downgraded`.
        let speed_default_droppable = speed_pick
            .as_ref()
            .is_some_and(|sp| sp.wire.as_deref() == Some(speed::OPENAI_STANDARD_TIER))
            && p.transforms.enforce_service_tier.is_none()
            && body.get("service_tier").and_then(Value::as_str)
                == Some(speed::OPENAI_STANDARD_TIER);
        // Anthropic fast mode rides on its beta.
        let beta: Option<String> = if speed_sent.is_some()
            && speed::needs_fast_beta(p.dialect, body.get("speed").and_then(Value::as_str))
        {
            Some(speed::with_fast_beta(self.ctx.anthropic_beta.as_deref()))
        } else {
            self.ctx.anthropic_beta.clone()
        };
        // A requested effort this provider's model recently rejected, and
        // then served at a supported one, is sent at that one straight away.
        let config_rev = self.config_rev;
        // Web search sends its body as given (only `model` is rewritten): no
        // effort clamp, and nothing learnt for `/v1/responses` from it.
        let pointer = effort_pointer(p.dialect).filter(|_| !search);
        // `(original effort as sent, lower-cased, clamped)` of a proactive clamp.
        let mut proactive_clamp: Option<(String, String, &'static str)> = None;
        if let Some(ptr) = pointer
            && let Some(raw) = body.pointer(ptr).and_then(Value::as_str)
            && let Some(clamped) = self.state.effort_clamp_memo.get(
                &p.id,
                &upstream_model,
                raw,
                self.state.router.now(),
                config_rev,
            )
        {
            let orig = (raw.to_string(), raw.to_ascii_lowercase(), clamped);
            tracing::debug!(
                provider = %p.id,
                model = %upstream_model,
                from = %orig.1,
                to = %clamped,
                "sending a recently clamped reasoning_effort"
            );
            if let Some(slot) = body.pointer_mut(ptr) {
                *slot = json!(clamped);
                proactive_clamp = Some(orig);
            }
        }
        let body_bytes = body.to_string().into_bytes();
        let timeouts = Timeouts::for_secs(p.timeout_secs);
        let keys = self.state.pool.keys(&p.id);
        let key_iter: Vec<(Option<String>, Option<String>)> = if keys.is_empty() {
            vec![(None, None)]
        } else {
            keys.iter()
                .map(|(id, k)| (Some(id.clone()), Some(k.expose().to_string())))
                .collect()
        };
        let mut last = String::new();
        let mut credit = KeyCredit::default();
        // Web search: a key refused for credit (the provider may serve later).
        let mut search_credit = false;
        for (key_id, key) in key_iter {
            self.api_key_id = key_id;
            // Each key starts from `body` (and its speed), not from a retry
            // an earlier key rewrote, so its prefix diagnostics do too.
            self.speed_used = speed_sent;
            self.note_outbound_json(
                TransportKind::Api,
                p.dialect,
                &upstream_model,
                beta.as_deref(),
                &body,
            );
            // A speed downgrade resends with the client's own betas only.
            let mut key_beta = beta.clone();
            let mut headers = auth_headers(p, key.as_deref(), key_beta.as_deref());
            let mut payload = body_bytes.clone();
            // What this key last sent: each one-shot retry below builds on
            // it, so neither undoes the other.
            let mut attempt_body = Cow::Borrowed(&body);
            // A router-chosen cap the key's credit cannot reserve gets one
            // smaller try on the same key; the client's own cap never does.
            let mut may_shrink = defaulted;
            // An effort the upstream model rejects, naming the ones it takes,
            // gets one try on the same key at the nearest supported effort.
            let mut may_clamp_effort = !search;
            // Whether `attempt_body` still carries the proactive clamp.
            let mut proactive_live = proactive_clamp.is_some();
            // A speed tier the upstream rejects gets one try on the same
            // key at standard.
            let mut may_downgrade_speed = speed_downgradable;
            // The router's own `default` the upstream refuses gets one try
            // on the same key without it.
            let mut may_drop_default_tier = speed_default_droppable;
            // A reactive clamp being retried.
            let mut pending_clamp: Option<PendingEffortClamp> = None;
            // Replayed thinking the upstream refuses (its conversation prefix
            // changed) gets one recovery on the same key.
            let mut replay_retry = if search {
                thinking::ReplayRetry::off()
            } else {
                thinking::ReplayRetry::default()
            };
            // The router added the thinking binding beta (the client had not).
            let mut binding_beta_added = false;
            self.thinking_recovered = false;
            let (result, sent_at) = loop {
                let guard = self.state.pool.start(&p.id);
                let sent_at = self.state.router.now();
                let started = tokio::time::Instant::now();
                // Cut to the request deadline, whichever comes first.
                let (deadline, _) = self.attempt_deadline(timeouts.first_progress);
                // Not for a web search: its replies report no usage, so a
                // finished one costs nothing either.
                let mut left = (!search).then(|| {
                    LeftCharge::new(
                        self.state,
                        p,
                        &self.plan.model,
                        self.ctx.caller.as_ref(),
                        self.ctx.body_len as u64 / BYTES_PER_TOKEN,
                        0,
                    )
                });
                let sent = send(
                    self.state,
                    p.destination(),
                    &url,
                    &headers,
                    std::mem::take(&mut payload),
                    deadline,
                    left.as_mut(),
                )
                .await;
                let result = self
                    .finish_http(
                        &target,
                        sent,
                        sent_at,
                        started,
                        passthrough,
                        &p.retry_statuses,
                        Some(guard),
                        &mut admission,
                        left.as_mut(),
                        timeouts,
                        deadline,
                        &[],
                    )
                    .await;
                if let Some(l) = &mut left {
                    l.settled();
                }
                if let Err((ErrorKind::CreditReservation, status, _, text)) = &result
                    && std::mem::take(&mut may_shrink)
                    && let Some(retry) = credit_retry_body(&attempt_body, text)
                {
                    tracing::info!(
                        provider = %p.id,
                        model = %target.upstream_model,
                        from = attempt_body["max_tokens"].as_u64().unwrap_or_default(),
                        to = retry["max_tokens"].as_u64().unwrap_or_default(),
                        "credit cannot reserve the default max_tokens; retrying this key once with a smaller cap"
                    );
                    self.record_rejection(&target, ErrorKind::CreditReservation, *status, text);
                    // A warning only: no lock, no breaker.
                    self.state.pool.record_credit_warning(
                        &p.id,
                        CreditWarningKind::LowCredit,
                        &target.upstream_model,
                        &extract_error_message(text),
                        status.map(|s| s.as_u16()),
                    );
                    attempt_body = Cow::Owned(retry);
                    payload = attempt_body.to_string().into_bytes();
                    continue;
                }
                // A proactively clamped effort the upstream now rejects: the
                // clamp is stale. Forget it and, on a 400 about the effort,
                // retry once from the requested effort: clamped afresh to
                // another supported one, or else as asked.
                if let (
                    Err((ErrorKind::Invalid, status, _, text)),
                    Some((orig_raw, orig_lower, clamped)),
                ) = (&result, proactive_clamp.as_ref())
                    && proactive_live
                    && matches!(
                        status,
                        Some(StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY)
                    )
                    // A refused speed tier says nothing about the clamp: the
                    // speed retry below keeps it.
                    && !(speed::carries_speed_field(&attempt_body, p.dialect)
                        && speed::names_speed(text)
                        && !names_reasoning_effort(text, &extract_error_message(text)))
                {
                    proactive_live = false;
                    self.state
                        .effort_clamp_memo
                        .evict(&p.id, &target.upstream_model, orig_lower);
                    // The ladder that clamp came from is stale too; a
                    // fresh clamp below learns the newly named one.
                    self.state
                        .effort_clamp_memo
                        .evict_ladder(&p.id, &target.upstream_model);
                    if *status == Some(StatusCode::BAD_REQUEST)
                        && std::mem::take(&mut may_clamp_effort)
                    {
                        let mut restored = Value::clone(&attempt_body);
                        if let Some(slot) = pointer.and_then(|ptr| restored.pointer_mut(ptr)) {
                            *slot = json!(orig_raw);
                        }
                        // Nearest to the requested effort, never the clamp
                        // just refused; `None` when the requested effort
                        // is listed again.
                        let fresh = effort_retry_body(&restored, p.dialect, text)
                            .filter(|r| r.to != *clamped);
                        if let Some(retry) = fresh {
                            tracing::info!(
                                provider = %p.id,
                                model = %target.upstream_model,
                                from = %retry.from,
                                to = %retry.to,
                                "upstream rejected a recently clamped reasoning_effort; retrying this key once with nearest supported effort"
                            );
                            pending_clamp = Some(PendingEffortClamp {
                                from: orig_lower.clone(),
                                to: retry.to,
                                supported: retry.supported,
                                error_text: text.clone(),
                            });
                            attempt_body = Cow::Owned(retry.body);
                            payload = attempt_body.to_string().into_bytes();
                            self.note_outbound_json(
                                TransportKind::Api,
                                p.dialect,
                                &target.upstream_model,
                                key_beta.as_deref(),
                                &attempt_body,
                            );
                            continue;
                        }
                        if names_reasoning_effort(text, &extract_error_message(text)) {
                            tracing::info!(
                                provider = %p.id,
                                model = %target.upstream_model,
                                effort = %orig_lower,
                                "upstream rejected a recently clamped reasoning_effort; retrying this key once with the requested effort"
                            );
                            attempt_body = Cow::Owned(restored);
                            payload = attempt_body.to_string().into_bytes();
                            self.note_outbound_json(
                                TransportKind::Api,
                                p.dialect,
                                &target.upstream_model,
                                key_beta.as_deref(),
                                &attempt_body,
                            );
                            continue;
                        }
                    }
                }
                if let Err((ErrorKind::Invalid, Some(StatusCode::BAD_REQUEST), _, text)) = &result
                    && may_clamp_effort
                    && let Some(retry) = effort_retry_body(&attempt_body, p.dialect, text)
                {
                    may_clamp_effort = false;
                    tracing::info!(
                        provider = %p.id,
                        model = %target.upstream_model,
                        from = %retry.from,
                        to = %retry.to,
                        "upstream rejected reasoning_effort; retrying this key once with nearest supported effort"
                    );
                    pending_clamp = Some(PendingEffortClamp {
                        from: retry.from,
                        to: retry.to,
                        supported: retry.supported,
                        error_text: text.clone(),
                    });
                    attempt_body = Cow::Owned(retry.body);
                    payload = attempt_body.to_string().into_bytes();
                    self.note_outbound_json(
                        TransportKind::Api,
                        p.dialect,
                        &target.upstream_model,
                        key_beta.as_deref(),
                        &attempt_body,
                    );
                    continue;
                }
                if let Err((_, status, _, text)) = &result
                    && let Some(resend) = replay_retry.next(
                        &attempt_body,
                        status.map(|s| s.as_u16()),
                        text,
                        p.dialect,
                        &target.upstream_model,
                    )
                {
                    if resend.first {
                        self.note_thinking_replay_rejected(&target, *status);
                    }
                    self.thinking_recovered = true;
                    if resend.binding_beta {
                        binding_beta_added = !thinking::has_beta(
                            key_beta.as_deref(),
                            thinking::THINKING_BINDING_BETA,
                        );
                        key_beta = Some(thinking::with_beta(
                            key_beta.as_deref(),
                            thinking::THINKING_BINDING_BETA,
                        ));
                    } else if std::mem::take(&mut binding_beta_added) {
                        key_beta = thinking::without_beta(
                            key_beta.as_deref(),
                            thinking::THINKING_BINDING_BETA,
                        );
                    }
                    headers = auth_headers(p, key.as_deref(), key_beta.as_deref());
                    attempt_body = Cow::Owned(resend.body);
                    payload = attempt_body.to_string().into_bytes();
                    self.note_outbound_json(
                        TransportKind::Api,
                        p.dialect,
                        &target.upstream_model,
                        key_beta.as_deref(),
                        &attempt_body,
                    );
                    continue;
                }
                if let Err((kind, status, _, text)) = &result
                    && may_downgrade_speed
                    && speed::refuses_speed(*kind, *status, text)
                {
                    may_downgrade_speed = false;
                    tracing::info!(
                        provider = %p.id,
                        model = %target.upstream_model,
                        from = self.speed_used.unwrap_or(speed::STANDARD),
                        status = status.map(|s| s.as_u16()),
                        "upstream refused the requested speed; retrying this key once at standard"
                    );
                    let mut retry = Value::clone(&attempt_body);
                    speed::set_speed_field(&mut retry, p.dialect, None);
                    self.speed_used = Some(speed::STANDARD);
                    attempt_body = Cow::Owned(retry);
                    payload = attempt_body.to_string().into_bytes();
                    // Without the speed, without the fast mode beta the
                    // router added: the client's own betas only (and the
                    // thinking binding beta while its body is out).
                    key_beta = self.ctx.anthropic_beta.clone();
                    if replay_retry.binding_beta() {
                        key_beta = Some(thinking::with_beta(
                            key_beta.as_deref(),
                            thinking::THINKING_BINDING_BETA,
                        ));
                    }
                    headers = auth_headers(p, key.as_deref(), key_beta.as_deref());
                    self.note_outbound_json(
                        TransportKind::Api,
                        p.dialect,
                        &target.upstream_model,
                        key_beta.as_deref(),
                        &attempt_body,
                    );
                    continue;
                }
                if let Err((ErrorKind::Invalid, Some(StatusCode::BAD_REQUEST), _, text)) = &result
                    && may_drop_default_tier
                    && speed::names_service_tier(text)
                {
                    may_drop_default_tier = false;
                    tracing::info!(
                        provider = %p.id,
                        model = %target.upstream_model,
                        "upstream refused service_tier \"default\"; retrying this key once without it"
                    );
                    let mut retry = Value::clone(&attempt_body);
                    speed::set_speed_field(&mut retry, p.dialect, None);
                    attempt_body = Cow::Owned(retry);
                    payload = attempt_body.to_string().into_bytes();
                    self.note_outbound_json(
                        TransportKind::Api,
                        p.dialect,
                        &target.upstream_model,
                        key_beta.as_deref(),
                        &attempt_body,
                    );
                    continue;
                }
                break (result, sent_at);
            };
            if let Some(pending) = pending_clamp {
                // Learned once per spell: concurrent first requests and
                // proactive hits add no row. A failed clamp is never kept,
                // and always shows. Telemetry only: no lock, no breaker.
                let report = match &result {
                    Ok(Outcome::Done(_)) => self.state.effort_clamp_memo.record(
                        &p.id,
                        &target.upstream_model,
                        &pending.from,
                        pending.to,
                        &pending.supported,
                        sent_at,
                        config_rev,
                    ),
                    Ok(_) => false,
                    // The upstream refused the clamped effort too: the ladder
                    // it named did not hold up, so report none. Only an HTTP
                    // refusal says so; an in-stream invalid (no status, e.g. a
                    // content-policy refusal) is about the request, not the
                    // efforts, and keeps the ladder like any other failure.
                    Err((ErrorKind::Invalid, Some(_), ..)) => {
                        self.state
                            .effort_clamp_memo
                            .evict_ladder(&p.id, &target.upstream_model);
                        true
                    }
                    // A transient, credit or auth failure says nothing about
                    // the efforts: a ladder verified earlier stays.
                    Err(_) => true,
                };
                if report {
                    record_error(
                        self.state,
                        self.ctx.error_caller,
                        ErrorProvenance::Upstream,
                        &self.plan.model,
                        Some(&target.key),
                        Some(400),
                        "effort_clamped_retry",
                        &pending.error_text,
                    );
                }
            } else if proactive_clamp.is_none() && matches!(result, Ok(Outcome::Done(_))) {
                // The requested effort was served as is: any clamp another
                // request just learned for it is stale, and so is a learned
                // ladder that does not list it.
                if let Some(req) = pointer
                    .and_then(|ptr| body.pointer(ptr))
                    .and_then(Value::as_str)
                {
                    self.state
                        .effort_clamp_memo
                        .note_accepted(&p.id, &target.upstream_model, req);
                }
            }
            if search && let Err((kind, status, headers, text)) = &result {
                // A key's own auth or credit: the next key may still serve.
                // Anything else is the provider's answer to the search.
                let credit_kind = matches!(
                    kind,
                    ErrorKind::CreditReservation | ErrorKind::CreditExhausted
                );
                if *kind != ErrorKind::Auth && !credit_kind {
                    return self.search_failure(&target, sent_at, *kind, *status, headers, text);
                }
                search_credit |= credit_kind;
                let code = if credit_kind {
                    SearchFailure::Unavailable.code()
                } else {
                    SearchFailure::Auth.code()
                };
                record_error(
                    self.state,
                    self.ctx.error_caller,
                    ErrorProvenance::Upstream,
                    &self.plan.model,
                    Some(&target.key),
                    status.map(|s| s.as_u16()),
                    code,
                    text,
                );
                last = code.to_string();
                continue;
            }
            match result {
                Ok(o) => return o,
                Err((ErrorKind::Auth, status, _, text)) => {
                    // Try the next key of the same provider.
                    record_error(
                        self.state,
                        self.ctx.error_caller,
                        ErrorProvenance::Upstream,
                        &self.plan.model,
                        Some(&target.key),
                        status.map(|s| s.as_u16()),
                        "auth",
                        &text,
                    );
                    last = text;
                    continue;
                }
                // Credit belongs to a key's account: try the next key, then
                // decide for the provider once every key has answered.
                Err((
                    kind @ (ErrorKind::CreditReservation | ErrorKind::CreditExhausted),
                    status,
                    headers,
                    text,
                )) => {
                    self.record_rejection(&target, kind, status, &text);
                    self.note_attempt_fail(RouteSwitchReason::FailoverExhausted);
                    credit.note(kind, status, &headers, &text);
                    last = text;
                    continue;
                }
                // An invalid request fails the same everywhere: answer the
                // client now, including an in-stream error before any output
                // (`status` is then `None`), instead of failing over.
                Err((ErrorKind::Invalid, status, _, text)) => {
                    self.finish_credit(&credit, p, &target.upstream_model, false);
                    self.reject(&target, sent_at, ErrorKind::Invalid, status, None, &text);
                    self.note_model_not_found(status, &text, &target.upstream_model);
                    return Outcome::Client(self.invalid_request(status, &text, p.dialect));
                }
                // A later key failed for another reason: an earlier key's
                // reservation shortfall still stays visible.
                Err((kind, status, headers, text)) => {
                    self.finish_credit(&credit, p, &target.upstream_model, false);
                    let retry = retry_hint(&headers, &text);
                    self.reject(&target, sent_at, kind, status, retry, &text);
                    return Outcome::Next(text);
                }
            }
        }
        if search {
            // Every key refused the search: no lock and no credit note for
            // the provider; it may serve later only if credit was the cause.
            self.search_tally.last_retry = Some(if search_credit {
                RetryAt::Unknown
            } else {
                RetryAt::Never
            });
            drop(admission);
            return Outcome::Next(format!("all keys of provider `{}` refused: {last}", p.id));
        }
        if let Some(msg) = self.finish_credit(&credit, p, &target.upstream_model, true) {
            drop(admission);
            return Outcome::Next(msg);
        }
        drop(admission);
        Outcome::Next(format!("all keys rejected: {last}"))
    }

    /// A usable credential for `acct`: the refresher's (refreshed when
    /// expiring) when one is wired, else the vault copy.
    async fn oauth_credential(&self, acct: &AccountConfig) -> Result<OAuthCredential, Outcome> {
        let key = account_key(&acct.id);
        if let Some(r) = self.state.refresher() {
            match r.fresh(&acct.id).await {
                Ok(c) => return Ok(c),
                Err(e) => {
                    tracing::warn!(account = %acct.id, error = %e, "credential refresh failed; using stored credential");
                }
            }
        }
        match self
            .state
            .db
            .account_credential_secret(&self.state.vault, &acct.id)
        {
            Ok(Some(s)) => {
                OAuthCredential::from_secret(&s).map_err(|e| Outcome::Next(e.to_string()))
            }
            Ok(None) => {
                self.state
                    .router
                    .quotas()
                    .set_flags(&acct.id, Some(true), None);
                record_error(
                    self.state,
                    self.ctx.error_caller,
                    ErrorProvenance::Local,
                    &self.plan.model,
                    Some(&key),
                    None,
                    "needs_signin",
                    "no stored credential",
                );
                Err(Outcome::Next("account has no stored credential".into()))
            }
            Err(e) => Err(Outcome::Next(e.to_string())),
        }
    }

    /// `client_tools`: the request carries client-side tools, which the
    /// harness backend cannot run, so it never falls back there.
    async fn attempt_oauth(&mut self, acct: &'a AccountConfig, client_tools: bool) -> Outcome {
        if acct.provider == SubscriptionProvider::Grok {
            return self.attempt_grok(acct).await;
        }
        let key = account_key(&acct.id);
        self.trying(&key, Transport::Http);
        // Compaction or web search: JSON passthrough no harness can take.
        let compact = self.ctx.endpoint.is_json_passthrough();
        // Only Responses accounts take a JSON passthrough. The dialect hangs
        // on the provider alone, so decline before reading the credential: a
        // decline never refreshes a token, records a sign-in or fails.
        if compact && oauth_dialect(acct.provider).is_some_and(|d| d != ApiDialect::OpenaiResponses)
        {
            self.passthrough_declined = true;
            return Outcome::Next(self.ctx.endpoint.unsupported("on this account type"));
        }
        // Media the account's wire cannot hold skip it before the
        // credential: file ids (never a subscription's), a passthrough-only
        // part on a translation, or a part its wire's builder cannot map.
        let own_wire = oauth_dialect(acct.provider) == Some(self.client());
        if self.media_blocked(&key, own_wire, false) {
            return self.media_skip(&key);
        }
        if !own_wire
            && !self.media.is_empty()
            && let Some(d) = oauth_dialect(acct.provider)
            && let Ok(c) = self.canonical_ref()
            && dialect::media_wire::precheck(dialect::media_wire::MediaWire::Api(d), c).is_err()
        {
            return self.media_skip(&key);
        }
        // Only a request the harness can serve may take any terse-429 path
        // (the body must also parse to the neutral form, checked last):
        // media only when the harness could carry them.
        let harness_ok = acct.provider == SubscriptionProvider::ClaudeCode
            && !client_tools
            && !compact
            && media::harness_can_take(self.cfg, self.caps(), &self.plan.model, acct, &self.media)
            && self.state.backend.is_some();
        // Anthropic just refused this account's raw HTTP transport for this
        // model while its harness served it: skip the doomed HTTP round trip.
        // The harness declining sends the request down the normal path.
        let mut harness_declined = false;
        // Its answer when it was the request that it could not take.
        let mut harness_answer = None;
        if harness_ok
            && self.state.terse_oauth_memo.is_active(
                &acct.id,
                &self.plan.model,
                self.state.router.now(),
            )
            && self.has_valid_canonical()
        {
            tracing::debug!(
                account = %acct.id,
                model = %self.plan.model,
                "recent terse 429 on Anthropic HTTP OAuth; using the ACP harness backend directly"
            );
            self.transport_fallback = true;
            match self.run_backend(acct).await {
                // The router's shutdown cut the harness reply: answered as
                // is, never sent again over HTTP OAuth.
                Ok(o) if self.shut_down() => return o,
                r @ (Ok(Outcome::Client(_)) | Err(_)) => {
                    self.transport_fallback = false;
                    self.trying(&key, Transport::Http);
                    self.state
                        .terse_oauth_memo
                        .evict(&acct.id, &self.plan.model);
                    harness_declined = true;
                    if let Ok(Outcome::Client(answer)) = r {
                        harness_answer = Some(answer);
                    }
                }
                Ok(o) => return o,
            }
        }
        let mut cred = match self.oauth_credential(acct).await {
            Ok(c) => c,
            Err(o) => return o,
        };
        let search = self.is_search();
        // A Codex turn (`/responses`, `/responses/compact`): Codex's own
        // identity, session and window headers ride along, so consecutive
        // turns keep their upstream shard (and its prompt cache).
        let codex_turn = acct.provider == SubscriptionProvider::Codex
            && matches!(
                self.ctx.endpoint.codex_route(),
                CodexRoute::Responses | CodexRoute::Compact
            );
        let (state, ctx) = (self.state, self.ctx);
        let build = |cred: &OAuthCredential| {
            let mut t = oauth_target(
                acct,
                cred,
                &self.cfg.pollers,
                self.ctx.anthropic_beta.as_deref(),
                self.ctx.endpoint.codex_route(),
            )?;
            // Codex's own client headers, as Codex sends them on web search.
            if search && acct.provider == SubscriptionProvider::Codex {
                t.headers.extend(codex_client_headers(
                    &self.ctx.client_headers,
                    &self.cfg.pollers,
                ));
            }
            // An explicit allow-list, never a passthrough of the client's
            // headers. The turn-state goes only to the account that issued it.
            if codex_turn {
                t.headers.extend(codex_turn_identity_headers(
                    &ctx.client_headers,
                    &self.cfg.pollers,
                ));
                t.headers.extend(codex_session_headers(&ctx.client_headers));
                if let Some(ts) = &ctx.client_headers.turn_state
                    && state
                        .turn_state_memo
                        .issued_by(ts, &acct.id, state.router.now())
                {
                    t.headers
                        .push((CODEX_TURN_STATE_HEADER.to_string(), ts.clone()));
                }
            }
            Ok::<_, pill_router_core::CoreError>(t)
        };
        let mut ot = match build(&cred) {
            Ok(t) => t,
            Err(e) => return Outcome::Next(e.to_string()),
        };
        // Declined above, before the credential (`oauth_dialect` is
        // `oauth_target`'s dialect). A backstop in release builds too: a
        // JSON passthrough body never reaches a non-Responses upstream.
        if compact && ot.dialect != ApiDialect::OpenaiResponses {
            debug_assert!(false, "oauth_dialect disagrees with oauth_target");
            self.passthrough_declined = true;
            return Outcome::Next(self.ctx.endpoint.unsupported("on this account type"));
        }
        let target = Target {
            key: key.clone(),
            upstream_dialect: Some(ot.dialect),
            upstream_model: self.plan.model.clone(),
            api: None,
            account: Some(acct),
        };
        let passthrough = ot.dialect == self.client();
        if self.media_blocked(&key, passthrough, false) {
            return self.media_skip(&key);
        }
        let (mut body, _) = match self
            .upstream_body(
                ot.dialect,
                &self.plan.model.clone(),
                target.family(),
                passthrough,
                false,
                dialect::ChatExtras::default(),
                None,
            )
            .await
        {
            Ok(b) => b,
            Err(e) => return self.body_error(&key, e, false),
        };
        // Codex `/responses` only takes streamed, unstored bodies: this applies to
        // both the passthrough and the translated body. A non-streaming client
        // still gets JSON because `mode_for` then picks `Mode::Translate` and
        // `commit` assembles the SSE reply.
        normalize_oauth_body(acct.provider, self.ctx.endpoint.codex_route(), &mut body);
        // The requested speed, in the account's own field: a Codex
        // account's catalog tiers decide what it is sent as.
        let upstream_model = self.plan.model.clone();
        let speed_pick = self.speed_pick(Some(ot.dialect), Some(acct), false, &upstream_model);
        if let Some(sp) = &speed_pick {
            speed::set_speed_field(&mut body, ot.dialect, sp.wire.as_deref());
        }
        // Anthropic fast mode rides on its beta: kept across a re-sign-in
        // while the body still carries `speed`, dropped by a downgrade.
        let mut fast_beta = speed_pick
            .as_ref()
            .is_some_and(|sp| speed::needs_fast_beta(ot.dialect, sp.wire.as_deref()));
        if fast_beta {
            speed::add_fast_beta_header(&mut ot.headers);
        }
        // A speed tier the upstream refuses gets one try at standard.
        let mut may_downgrade_speed = speed_pick.as_ref().is_some_and(|sp| sp.wire.is_some());
        let ctx = self.ctx;
        let outbound_beta = |ot: &crate::oauth::OAuthTarget| {
            ot.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
                .map(|(_, v)| v.clone())
                .or_else(|| ctx.anthropic_beta.clone())
        };
        let mut beta = outbound_beta(&ot);
        self.note_outbound_json(
            TransportKind::HttpOauth,
            ot.dialect,
            &upstream_model,
            beta.as_deref(),
            &body,
        );
        let mut body_bytes = body.to_string().into_bytes();
        let timeouts = Timeouts::for_secs(600);
        let mut refreshed = false;
        // Replayed thinking the upstream refuses (its conversation prefix
        // changed) gets one recovery on this account.
        let mut replay_retry = if search {
            thinking::ReplayRetry::off()
        } else {
            thinking::ReplayRetry::default()
        };
        // The router added the thinking binding beta (the account's headers
        // and the client's had not).
        let mut binding_beta_added = false;
        loop {
            let mut scoped_rejection: Option<String> = None;
            let mut unified: Option<UnifiedRateLimit> = None;
            self.headers_hard_locked.store(false, Ordering::Relaxed);
            self.headers_late_rejection.store(false, Ordering::Relaxed);
            let sent_at = self.state.router.now();
            let started = tokio::time::Instant::now();
            // Cut to the request deadline, whichever comes first (each
            // refresh, speed or effort retry below waits afresh within it).
            let (deadline, _) = self.attempt_deadline(timeouts.first_progress);
            let sent = send(
                self.state,
                Destination::Account,
                &ot.url,
                &ot.headers,
                body_bytes.clone(),
                deadline,
                None,
            )
            .await;
            // This send's own turn-state only (never an earlier send's).
            self.turn_state = match &sent {
                Sent::Ok(r) if codex_turn => r
                    .headers()
                    .get(CODEX_TURN_STATE_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .filter(|v| valid_turn_state(v))
                    .map(|v| (acct.id.clone(), v.to_string())),
                _ => None,
            };
            // Provider usage headers update the quota graph (monotonic per
            // account). Not a web search's: nobody has shown they report the
            // account's general windows.
            // A 429 to an attempt that sent a speed is about that speed's
            // own limit when it is retried once at standard below: its quota
            // headers then say nothing about the account at standard. One
            // that is not retried (a credit 429) keeps its headers.
            let speed_429 = may_downgrade_speed
                && matches!(&sent, Sent::Status(st, h, text)
                if *st == StatusCode::TOO_MANY_REQUESTS
                    && speed::refuses_speed(
                        self.status_kind(&target, *st, h, text, &[]),
                        Some(*st),
                        text,
                    ));
            let hdrs = match &sent {
                _ if search || speed_429 => None,
                Sent::Ok(r) => Some(r.headers().clone()),
                Sent::Status(_, h, _) => Some(h.clone()),
                Sent::Network(_) => None,
            };
            if let Some(h) = hdrs {
                let rl = match acct.provider {
                    SubscriptionProvider::Codex => parse_codex_headers(&h, sent_at),
                    _ => parse_unified_headers(&h),
                };
                let applied =
                    self.state
                        .apply_oauth_rate_limits(acct, &rl, sent_at, &self.plan.model);
                // This reply's own status may stretch the same limit
                // (`Retry-After`): [`Engine::reject`] then reports nothing new.
                self.headers_hard_locked
                    .store(applied.account_lock.is_some(), Ordering::Relaxed);
                self.headers_late_rejection
                    .store(applied.late_rejection, Ordering::Relaxed);
                scoped_rejection = applied.scoped_rejection;
                unified = Some(rl).filter(|r| !r.is_empty());
            }
            // A 401 gets exactly one single-flight refresh + resend. Not a web
            // search's: its 401 may refuse search alone, and the refresher
            // already renews tokens near expiry.
            if !refreshed
                && !search
                && let (Sent::Status(st, _, _), Some(r)) = (&sent, self.state.refresher())
                && st.as_u16() == 401
            {
                refreshed = true;
                match r
                    .refresh_after_unauthorized(&acct.id, cred.access_token.expose())
                    .await
                {
                    Ok(fresh) if fresh.access_token.expose() != cred.access_token.expose() => {
                        cred = fresh;
                        match build(&cred) {
                            Ok(t) => {
                                ot = t;
                                if fast_beta {
                                    speed::add_fast_beta_header(&mut ot.headers);
                                }
                                if replay_retry.binding_beta() {
                                    thinking::add_beta_header(
                                        &mut ot.headers,
                                        thinking::THINKING_BINDING_BETA,
                                    );
                                }
                                continue;
                            }
                            Err(e) => return Outcome::Next(e.to_string()),
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!(account = %acct.id, error = %e, "token refresh after 401 failed");
                    }
                }
            }
            let result = self
                .finish_http(
                    &target,
                    sent,
                    sent_at,
                    started,
                    passthrough,
                    &[],
                    None,
                    &mut None,
                    None,
                    timeouts,
                    deadline,
                    &[],
                )
                .await;
            if let Err((kind, status, _, text)) = &result
                && may_downgrade_speed
                && speed::refuses_speed(*kind, *status, text)
            {
                may_downgrade_speed = false;
                tracing::info!(
                    account = %acct.id,
                    model = %self.plan.model,
                    from = self.speed_used.unwrap_or(speed::STANDARD),
                    status = status.map(|s| s.as_u16()),
                    "upstream refused the requested speed; retrying this account once at standard"
                );
                speed::set_speed_field(&mut body, ot.dialect, None);
                body_bytes = body.to_string().into_bytes();
                self.speed_used = Some(speed::STANDARD);
                // Without the fast mode beta the router added: the headers
                // are built afresh with the client's own betas.
                if std::mem::take(&mut fast_beta) {
                    match build(&cred) {
                        Ok(t) => ot = t,
                        Err(e) => return Outcome::Next(e.to_string()),
                    }
                    if replay_retry.binding_beta() {
                        thinking::add_beta_header(&mut ot.headers, thinking::THINKING_BINDING_BETA);
                    }
                    beta = outbound_beta(&ot);
                }
                self.note_outbound_json(
                    TransportKind::HttpOauth,
                    ot.dialect,
                    &upstream_model,
                    beta.as_deref(),
                    &body,
                );
                continue;
            }
            if let Err((_, status, _, text)) = &result
                && let Some(resend) = replay_retry.next(
                    &body,
                    status.map(|s| s.as_u16()),
                    text,
                    ot.dialect,
                    &upstream_model,
                )
            {
                if resend.first {
                    self.note_thinking_replay_rejected(&target, *status);
                }
                self.thinking_recovered = true;
                if resend.binding_beta {
                    binding_beta_added =
                        !thinking::header_has_beta(&ot.headers, thinking::THINKING_BINDING_BETA);
                    thinking::add_beta_header(&mut ot.headers, thinking::THINKING_BINDING_BETA);
                } else if std::mem::take(&mut binding_beta_added) {
                    thinking::remove_beta_header(&mut ot.headers, thinking::THINKING_BINDING_BETA);
                }
                beta = outbound_beta(&ot);
                body = resend.body;
                body_bytes = body.to_string().into_bytes();
                self.note_outbound_json(
                    TransportKind::HttpOauth,
                    ot.dialect,
                    &upstream_model,
                    beta.as_deref(),
                    &body,
                );
                continue;
            }
            if search {
                return match result {
                    Ok(o) => o,
                    Err((kind, status, headers, text)) => {
                        self.search_failure(&target, sent_at, kind, status, &headers, &text)
                    }
                };
            }
            return match result {
                Ok(o) => {
                    // HTTP OAuth works again for this model: drop any bypass.
                    // Only a request the memo governs may clear it: Anthropic
                    // can keep serving tool-bearing requests over HTTP OAuth
                    // while still refusing tool-less ones, so a client-tools
                    // (or compact) success says nothing about the bypass.
                    if harness_ok && matches!(o, Outcome::Done(_)) {
                        self.state
                            .terse_oauth_memo
                            .evict(&acct.id, &self.plan.model);
                    }
                    o
                }
                Err((ErrorKind::Invalid, status, _, text)) => {
                    let refused = if status == Some(StatusCode::BAD_REQUEST) {
                        crate::canonical::account_model_unsupported(&text, &self.plan.model)
                    } else {
                        None
                    };
                    let reason = match refused {
                        Some(code) => model_unsupported_reason(code),
                        // A discovered route may lead with a provider that
                        // never listed the model (its family's built-in
                        // owner), or with a listing that went stale: an
                        // upstream that does not know the model is treated
                        // like a plan refusal, so the providers that listed
                        // it still get their turn.
                        None if matches!(self.plan.source, RouteSource::Discovered { .. })
                            && crate::canonical::is_definitive_model_not_found(
                                status,
                                &text,
                                &self.plan.model,
                                &self.plan.model,
                            ) =>
                        {
                            DISCOVERED_MODEL_NOT_FOUND.to_string()
                        }
                        None => {
                            // An in-stream refusal (no HTTP status, e.g. a
                            // content-policy code) is otherwise unlogged here:
                            // record it as `upstream` `invalid`. No lock,
                            // strike or failover, the account is fine. HTTP
                            // 4xx answers keep their existing logging.
                            if status.is_none() {
                                self.record_rejection(&target, ErrorKind::Invalid, status, &text);
                            }
                            self.note_model_not_found(status, &text, &self.plan.model);
                            return Outcome::Client(
                                self.invalid_request(status, &text, ot.dialect),
                            );
                        }
                    };
                    let code = status.map(|s| s.as_u16());
                    // This account cannot serve the model: lock only the
                    // (account, model) pair and try the next account. The
                    // account keeps serving its other models.
                    record_error(
                        self.state,
                        self.ctx.error_caller,
                        ErrorProvenance::Upstream,
                        &self.plan.model,
                        Some(&target.key),
                        code,
                        "model_unsupported",
                        &text,
                    );
                    tracing::warn!(
                        account = %acct.id,
                        model = %self.plan.model,
                        status = code,
                        "account cannot serve model; locking (account, model) and failing over"
                    );
                    // The lock carries the short reason, never the body.
                    self.state.router.observe_rejection(
                        &account_model_key(&acct.id, &self.plan.model),
                        LockKind::Hard,
                        Some(ChronoDuration::hours(1)),
                        None,
                        &reason,
                    );
                    // The upstream's own status is kept, for the client to
                    // see if no other target serves the model either.
                    Outcome::ModelUnsupported {
                        response: self.invalid_request(status, &text, ot.dialect),
                        reason,
                    }
                }
                Err((ErrorKind::QuotaExhausted, status, headers, text))
                    if scoped_rejection.is_some() =>
                {
                    let scope = scoped_rejection.unwrap_or_default();
                    if scoped_weekly_matches_model(&scope, &self.plan.model) {
                        // The scoped bucket now keeps this model off the
                        // account; other models on it are unaffected.
                        self.note_attempt_fail(RouteSwitchReason::FailoverExhausted);
                        self.record_rejection(&target, ErrorKind::QuotaExhausted, status, &text);
                    } else {
                        // A scope that does not match this model: back off
                        // briefly rather than pausing the whole account. The
                        // pause is capped (a weekly limit's Retry-After can be
                        // days) and is not a sign the account is failing, so
                        // it does not count toward escalation.
                        self.note_attempt_fail(RouteSwitchReason::FailoverTransientLock);
                        self.record_rejection(&target, ErrorKind::Transient, status, &text);
                        let cap = ChronoDuration::seconds(DEFAULT_TRANSIENT_LOCK_SECS);
                        let pause = retry_hint(&headers, &text)
                            .filter(|d| *d > ChronoDuration::zero())
                            .map_or(cap, |d| d.min(cap));
                        let now = self.state.router.now();
                        self.state.router.locks().observe_rejection(
                            &target.key,
                            LockKind::Transient,
                            now,
                            now + pause,
                            text.clone(),
                        );
                    }
                    Outcome::Next(text)
                }
                Err((kind, status, headers, text)) => {
                    // Anthropic's terse OAuth 429 refuses the raw HTTP transport, not
                    // the account: its quota is healthy, so the same account serves
                    // the request through its harness, unlocked. A passthrough body
                    // that does not parse to the neutral form cannot reach the harness,
                    // nor is it retried there when the harness just declined it.
                    let terse = status == Some(StatusCode::TOO_MANY_REQUESTS)
                        && is_anthropic_terse_oauth_429(acct.provider, &headers, &text);
                    // A request shape no harness can take over (client-side
                    // `tools`, compaction, a body that does not parse to the
                    // neutral form, or media the harness could not carry),
                    // which every Claude Code HTTP OAuth account refuses
                    // alike: never lock (or count a strike against) a
                    // healthy account for it, and stop the fanout across its
                    // siblings.
                    if terse
                        && (client_tools
                            || compact
                            || !self.has_valid_canonical()
                            || !media::harness_can_take(
                                self.cfg,
                                self.caps(),
                                &self.plan.model,
                                acct,
                                &self.media,
                            ))
                    {
                        return self.oauth_transport_refused(
                            acct,
                            &target,
                            client_tools,
                            compact,
                            None,
                        );
                    }
                    // The harness, asked first, already refused the request
                    // itself: as above, and it is not asked again.
                    if terse && harness_answer.is_some() {
                        return self.oauth_transport_refused(
                            acct,
                            &target,
                            client_tools,
                            compact,
                            harness_answer,
                        );
                    }
                    // Past the request deadline the harness is not tried
                    // (nothing may start then), and the 429 still refused
                    // only the transport: no fallback row, and no lock on
                    // the healthy account through `reject`. The loop answers
                    // the deadline's 504.
                    if terse && harness_ok && !harness_declined && self.deadline_passed() {
                        tracing::debug!(
                            account = %acct.id,
                            model = %self.plan.model,
                            "terse 429 on Anthropic HTTP OAuth after the request deadline; no harness fallback, no lock"
                        );
                        self.note_attempt_fail(RouteSwitchReason::FailoverAttemptError);
                        return Outcome::Next(text);
                    }
                    if terse && harness_ok && !harness_declined {
                        tracing::warn!(
                            client_product = self.ctx.client_product.as_deref().unwrap_or("-"),
                            account = %acct.id,
                            model = %self.plan.model,
                            "Anthropic HTTP OAuth returned terse 429; falling back to ACP harness backend"
                        );
                        self.transport_fallback = true;
                        match self.run_backend(acct).await {
                            // The router's shutdown cut the harness reply: answered
                            // as is, never judged as the original 429.
                            Ok(o) if self.shut_down() => return o,
                            // The request itself is at fault (an image that is
                            // not base64, a file that cannot be fetched), not the
                            // account: no harness can take it, so it is refused
                            // like the shapes above. Another tier may still serve
                            // it (an API provider fetches its own URLs).
                            Ok(Outcome::Client(answer)) => {
                                self.transport_fallback = false;
                                self.trying(&target.key, Transport::Http);
                                return self.oauth_transport_refused(
                                    acct,
                                    &target,
                                    client_tools,
                                    compact,
                                    Some(answer),
                                );
                            }
                            // The harness declining the request must not skip the
                            // account unlocked: treat it as the original 429
                            // below, which records it.
                            Err(_) => {
                                self.transport_fallback = false;
                                self.trying(&target.key, Transport::Http);
                            }
                            Ok(o) => {
                                // The harness took over (whatever it answered): no
                                // lock for the 429, but the refusal stays visible.
                                record_error(
                                    self.state,
                                    self.ctx.error_caller,
                                    ErrorProvenance::Upstream,
                                    &self.plan.model,
                                    Some(&target.key),
                                    Some(429),
                                    "oauth_terse_429_fallback",
                                    "Anthropic refused HTTP OAuth with a terse 429; retried through the ACP harness",
                                );
                                if matches!(o, Outcome::Done(_)) {
                                    self.state.terse_oauth_memo.record(
                                        &acct.id,
                                        &self.plan.model,
                                        self.state.router.now(),
                                    );
                                }
                                return o;
                            }
                        }
                    }
                    // A quota rejection the unified headers did not reject
                    // (they already decided the lock scope when they did):
                    // when it matches this model's scoped weekly limit and
                    // the account's general windows have room, pause only
                    // that model family on the account.
                    if kind == ErrorKind::QuotaExhausted
                        && !unified.as_ref().is_some_and(UnifiedRateLimit::rejected)
                        && scoped_quota_fallback(
                            self.state,
                            &acct.id,
                            acct.provider,
                            &self.plan.model,
                            unified.as_ref(),
                            sent_at,
                            None,
                        )
                        .is_some()
                    {
                        self.note_attempt_fail(RouteSwitchReason::FailoverExhausted);
                        self.record_rejection(&target, ErrorKind::QuotaExhausted, status, &text);
                        return Outcome::Next(text);
                    }
                    let retry = retry_hint(&headers, &text);
                    self.reject(&target, sent_at, kind, status, retry, &text);
                    Outcome::Next(text)
                }
            };
        }
    }

    /// [`Outcome::OAuthTransportRefused`] for `acct`'s terse 429: one
    /// visible, unlocked error event; no lock, no strike, no affinity change.
    fn oauth_transport_refused(
        &self,
        acct: &AccountConfig,
        target: &Target<'_>,
        client_tools: bool,
        compact: bool,
        answer: Option<Response>,
    ) -> Outcome {
        record_error(
            self.state,
            self.ctx.error_caller,
            ErrorProvenance::Upstream,
            &self.plan.model,
            Some(&target.key),
            Some(429),
            "oauth_terse_429_unfallbackable",
            OAUTH_TRANSPORT_REFUSED,
        );
        tracing::warn!(
            account = %acct.id,
            model = %self.plan.model,
            has_tools = client_tools,
            compact,
            "Anthropic HTTP OAuth returned terse 429 on a request the ACP harness cannot take; \
             skipping Claude HTTP OAuth accounts without locking"
        );
        Outcome::OAuthTransportRefused {
            reason: OAUTH_TRANSPORT_REFUSED.to_string(),
            answer,
        }
    }

    async fn attempt_backend(&mut self, acct: &'a AccountConfig) -> Outcome {
        // A harness declining the request is not the target's fault: skip it
        // without a lock.
        self.run_backend(acct).await.unwrap_or_else(Outcome::Next)
    }

    /// [`Self::attempt_backend`], with the harness declining the request
    /// (`ExecError::Unsupported`) kept apart as `Err` so the terse-429
    /// fallback can treat it as the original 429.
    async fn run_backend(&mut self, acct: &'a AccountConfig) -> Result<Outcome, String> {
        // From here this attempt's failures are the harness's (also when an
        // HTTP OAuth attempt falls back to it).
        let key = account_key(&acct.id);
        self.trying(&key, Transport::Harness);
        // A harness never takes file ids or a passthrough-only part; the
        // prompt build decides every other part (by the caps the harness
        // advertised).
        if self.media_blocked(&key, false, true) {
            return Ok(self.media_skip(&key));
        }
        // Search skips before anything is recorded; compaction keeps its old
        // order (the `no_backend` row first).
        if self.ctx.endpoint == Endpoint::Search {
            self.passthrough_declined = true;
            return Ok(Outcome::Next(
                self.ctx.endpoint.unsupported("through the harness backend"),
            ));
        }
        let Some(backend) = self.state.backend.clone() else {
            record_error(
                self.state,
                self.ctx.error_caller,
                ErrorProvenance::Local,
                &self.plan.model,
                Some(&key),
                None,
                "no_backend",
                "no subscription backend is configured for HTTP clients",
            );
            return Ok(Outcome::Next("no subscription backend configured".into()));
        };
        if self.ctx.endpoint.is_json_passthrough() {
            self.passthrough_declined = true;
            return Ok(Outcome::Next(
                self.ctx.endpoint.unsupported("through the harness backend"),
            ));
        }
        let mut req = match self.canonical().and_then(|c| {
            c.check_image_urls()?;
            c.check_media_urls()?;
            Ok(c)
        }) {
            Ok(c) => c,
            Err(e) => {
                return Ok(Outcome::Client(error_response(
                    self.client(),
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    &e,
                )));
            }
        };
        // A requested speed runs at standard unless the backend reports
        // its harness session runs at another (set through the harness's
        // own speed option, see `ExecContext::speed_used`).
        self.speed_pick(None, None, false, "");
        // Remote media reach a harness as inline blobs only (ruling W2-R1:
        // never a link it may ignore); images keep their links. A harness
        // not started yet has no known caps: it is checked as taking every
        // block, and the backend starts it and builds the prompt from what
        // it advertises (a media skip when that cannot carry a part).
        if req.messages.iter().any(|m| {
            m.content
                .iter()
                .any(|p| matches!(p, ContentPart::Media { .. }))
        }) {
            let caps = self
                .caps()
                .and_then(|b| b.get(&acct.id))
                .unwrap_or(dialect::media_wire::ACP_CAPS_UNKNOWN);
            let wire = dialect::media_wire::MediaWire::Acp(caps);
            if dialect::media_wire::precheck(wire, &req).is_err() {
                return Ok(self.media_skip(&key));
            }
            if let Err(e) = self.prefetch_media(&mut req, wire, false).await {
                return Ok(self.body_error(&key, e, false));
            }
        }
        req.model = self.plan.model.clone();
        let sent_at = self.state.router.now();
        let ctx = ExecContext {
            private: self.ctx.private,
            session: self.ctx.session.clone(),
            sent_at,
            model: self.plan.model.clone(),
            requested_model: self.ctx.model.clone(),
            speed: self.harness_speed(acct),
            speed_used: Default::default(),
        };
        let target = Target {
            key: key.clone(),
            upstream_dialect: None,
            upstream_model: self.plan.model.clone(),
            api: None,
            account: Some(acct),
        };
        self.sanitizer_modified = sanitize_signatures(
            &mut req,
            target.family(),
            &target.upstream_model,
            self.ctx.ns(),
            &self.state.signatures,
        ) > 0;
        let upstream_model = self.plan.model.clone();
        self.note_outbound_canonical(&upstream_model, &req);
        let started = tokio::time::Instant::now();
        let first_progress = std::time::Duration::from_secs(
            self.cfg
                .harness
                .first_output_timeout_secs
                .unwrap_or(BACKEND_FIRST_PROGRESS_SECS)
                .max(1),
        );
        // Cut to the request deadline, whichever comes first: it bounds
        // both starting the session and the peek for its first output.
        let (deadline, _) = self.attempt_deadline(first_progress);
        // Keep the typed backend error (lock kind, reset time) of a stream
        // that fails before committing; the peek only sees its text.
        let first_err: std::sync::Arc<std::sync::Mutex<Option<ExecError>>> = Default::default();
        let slot = first_err.clone();
        let stream =
            match tokio::time::timeout_at(deadline, backend.execute(acct, &req, &ctx)).await {
                Ok(Ok(s)) => s
                    .inspect(move |r| {
                        if let Err(e) = r {
                            let mut g = slot.lock().unwrap_or_else(|p| p.into_inner());
                            g.get_or_insert_with(|| e.clone());
                        }
                    })
                    .boxed(),
                Ok(Err(e)) => return self.backend_error(&target, sent_at, e),
                Err(_) => {
                    let msg = TIMEOUT_HARNESS_START;
                    let t = self.harness_failure_target(&target);
                    self.reject(&t, sent_at, ErrorKind::Transient, None, None, msg);
                    return Ok(Outcome::Next(msg.into()));
                }
            };
        let mut source = Source::Events(stream);
        let mut unused = Usage::default();
        let peeked = peek(&mut source, true, started, deadline, &mut unused).await;
        // Read once the first output (or the end) is in: a harness that
        // turned its speed down before it is reported at the slower speed.
        if self.speed.is_some()
            && let Some(used) = ctx.speed_used.get()
        {
            self.speed_used = Some(used);
        }
        self.speed_slot = Some(ctx.speed_used.clone());
        Ok(match peeked {
            Peek::Committed {
                buffered,
                ttft_ms,
                first_output_ms,
                budget_stop,
            } => {
                if let Some(info) = &budget_stop {
                    self.log_budget_stop(&target, info, "harness");
                }
                self.commit(
                    &target,
                    source,
                    buffered,
                    Mode::Translate,
                    sent_at,
                    CommitTiming {
                        started,
                        ttft_ms,
                        first_output_ms,
                    },
                    None,
                    None,
                    Some(first_err.clone()),
                )
                .await
            }
            Peek::Failed { kind, message } => {
                let typed = first_err.lock().unwrap_or_else(|p| p.into_inner()).take();
                if let Some(e) = typed {
                    return self.backend_error(&target, sent_at, e);
                }
                if kind == ErrorKind::CallerStalled {
                    // The caller's doing, on any target: answered, with no
                    // verdict on this one.
                    return Ok(Outcome::CallerStalled(error_response(
                        self.client(),
                        stream_error_status(kind),
                        "api_error",
                        &message,
                    )));
                }
                // The provider refused the request itself: answered like such
                // a refusal inside an HTTP stream, with no other target tried.
                if kind == ErrorKind::Invalid {
                    self.record_rejection(&target, kind, None, &message);
                    return Ok(Outcome::Client(self.invalid_request(
                        None,
                        &message,
                        self.client(),
                    )));
                }
                let t = if kind == ErrorKind::Transient {
                    self.harness_failure_target(&target)
                } else {
                    target.clone()
                };
                self.reject(&t, sent_at, kind, None, None, &message);
                Outcome::Next(message)
            }
            Peek::Empty(info) => {
                self.log_empty(&target, &info, "harness");
                self.empty_completion(
                    &target,
                    &format!("empty completion from harness{}", info.suffix(false)),
                )
            }
        })
    }

    /// `Err` when the harness declines the request (`ExecError::Unsupported`).
    fn backend_error(
        &self,
        target: &Target<'_>,
        sent_at: DateTime<Utc>,
        e: ExecError,
    ) -> Result<Outcome, String> {
        Ok(match &e {
            ExecError::QuotaExhausted { reset_at } => {
                self.note_attempt_fail(RouteSwitchReason::FailoverExhausted);
                record_error(
                    self.state,
                    self.ctx.error_caller,
                    ErrorProvenance::Upstream,
                    &self.plan.model,
                    Some(&target.key),
                    None,
                    "quota_exhausted",
                    &e.to_string(),
                );
                let now = self.state.router.now();
                let until = crate::backend::future_reset(*reset_at, now);
                let scoped = target.account.and_then(|a| {
                    scoped_quota_fallback(
                        self.state,
                        &a.id,
                        a.provider,
                        &self.plan.model,
                        None,
                        sent_at,
                        until,
                    )
                });
                if scoped.is_none() {
                    match target.account {
                        Some(a) => self.state.lock_account(AccountLock {
                            key: &target.key,
                            account_id: &a.id,
                            model: &self.plan.model,
                            kind: LockKind::Hard,
                            retry_after: None,
                            until,
                            reason: "harness quota exhausted",
                            sent_at: Some(sent_at),
                            auth: false,
                        }),
                        None => self.state.router.observe_rejection(
                            &target.key,
                            LockKind::Hard,
                            None,
                            until,
                            "harness quota exhausted",
                        ),
                    }
                }
                Outcome::Next(e.to_string())
            }
            ExecError::RateLimited { retry_at } => {
                let retry = retry_at.map(|t| t - self.state.router.now());
                let retry = retry.filter(|d| *d > ChronoDuration::zero());
                self.note_attempt_fail(RouteSwitchReason::FailoverTransientLock);
                self.reject(
                    target,
                    sent_at,
                    ErrorKind::Transient,
                    None,
                    retry,
                    &e.to_string(),
                );
                Outcome::Next(e.to_string())
            }
            ExecError::Unsupported(m) => return Err(m.clone()),
            // The harness's prompt cannot hold a media part: a skip like
            // the plan's, never a lock or error row.
            ExecError::MediaUnsupported(_) => return Ok(self.media_skip(&target.key)),
            // The harness rejected the model: lock only the (account, model)
            // pair, like a plan refusal, and move on. The client gets a 400
            // (a 404 for a wildcard every harness rejected) only when no
            // target of the route can serve the model.
            ExecError::ModelUnsupported(m, rejection) => {
                record_error(
                    self.state,
                    self.ctx.error_caller,
                    ErrorProvenance::Upstream,
                    &self.plan.model,
                    Some(&target.key),
                    None,
                    "model_unsupported",
                    m,
                );
                // An account that cannot use the model at all (a learned
                // exclusion) is kept off it for a day; any other refusal
                // for a few minutes.
                let (lock_for, reason) = rejection.lock();
                if let Some(acct) = target.account {
                    tracing::warn!(
                        account = %acct.id,
                        model = %self.plan.model,
                        reason,
                        "harness rejected model; locking (account, model) and failing over"
                    );
                    self.state.router.observe_rejection(
                        &account_model_key(&acct.id, &self.plan.model),
                        LockKind::Hard,
                        Some(lock_for),
                        None,
                        reason,
                    );
                }
                Outcome::ModelUnsupported {
                    response: error_response(
                        self.client(),
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        m,
                    ),
                    reason: reason.to_string(),
                }
            }
            // Busy, not failing: no lock, no failure count, no retry blip.
            ExecError::Busy(m) => {
                self.note_attempt_fail(RouteSwitchReason::FailoverBusy);
                Outcome::Next(m.clone())
            }
            ExecError::Client(m) => Outcome::Client(error_response(
                self.client(),
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                m,
            )),
            _ => {
                let t = if e.kind() == ErrorKind::Transient {
                    self.harness_failure_target(target)
                } else {
                    target.clone()
                };
                self.reject(&t, sent_at, e.kind(), None, None, &e.to_string());
                Outcome::Next(e.to_string())
            }
        })
    }

    /// The target a transient harness failure locks. On a wildcard route the
    /// model name is client-chosen, so the failure may be about that name
    /// alone: only the (account, model) pair is locked, never the account,
    /// and no client string can take an account out of service for every
    /// other model. The same holds for a discovered route's built-in owner
    /// tier when the owner never listed the model. Other routes lock the
    /// account as before.
    fn harness_failure_target<'t>(&self, t: &Target<'t>) -> Target<'t> {
        let mut out = t.clone();
        if let Some(a) = t.account
            && harness_failure_scoped_to_model(self.cfg, &self.plan.source, a.provider)
        {
            out.key = account_model_key(&a.id, &self.plan.model);
        }
        out
    }
}

/// Whether a transient harness failure on an account of `provider` locks
/// only the (account, model) pair: on a wildcard route, or on a subscription
/// discovered route where no account of `provider` listed the model (the
/// family's built-in owner, tried first on a guess).
fn harness_failure_scoped_to_model(
    cfg: &RouterConfig,
    source: &RouteSource,
    provider: SubscriptionProvider,
) -> bool {
    match source {
        RouteSource::Wildcard { .. } => true,
        RouteSource::Discovered {
            source_kind: DiscoveredSourceKind::Subscription,
            sources,
        } => !sources
            .iter()
            .any(|id| cfg.account(id).is_some_and(|a| a.provider == provider)),
        RouteSource::Discovered { .. } | RouteSource::Explicit => false,
    }
}

/// A session as log lines name it: the first 12 hex characters of its
/// key's SHA-256 (as [`log_affinity`] logs it), never the key; `-` without
/// one.
pub(crate) fn session_tag(session: Option<&SessionKey>) -> String {
    session.map_or_else(
        || "-".to_string(),
        |s| session_hash(&s.value)[..12].to_string(),
    )
}

/// Structured, redacted log of a session's routing decision: the session is
/// identified only by a short prefix of its SHA-256, never by its raw value.
fn log_affinity(plan: &RoutePlan, session: Option<&SessionKey>) {
    let Some(s) = session else { return };
    let source = s.source;
    let field = s.field.as_str();
    let session = session_tag(Some(s));
    let model = plan.model.as_str();
    match &plan.affinity {
        AffinityDecision::ColdRotation {
            from,
            to,
            idle_secs,
        } => tracing::info!(
            model,
            session_source = ?source,
            session_field = field,
            session = %session,
            from = %from,
            to = %to,
            idle_secs,
            "session affinity: cold session rotates to the preferred account"
        ),
        AffinityDecision::Failover { from, reason } => tracing::info!(
            model,
            session_source = ?source,
            session_field = field,
            session = %session,
            from = %from,
            reason = %reason,
            "session affinity: sticky target cannot serve; failing over"
        ),
        AffinityDecision::WaitThenUse { target, wait_ms } => tracing::debug!(
            model,
            session_source = ?source,
            session_field = field,
            session = %session,
            target = %target,
            wait_ms,
            "session affinity: waiting out a short lock to keep the prompt cache"
        ),
        AffinityDecision::None | AffinityDecision::NewBinding | AffinityDecision::Hit { .. } => {}
    }
}

/// Wait out a transient lock on `key` within `budget_ms` (reduced by the time
/// waited), never past the request deadline `deadline`. Returns `false` when
/// the target should be skipped: it is hard-locked, or its lock (perhaps
/// extended or escalated while waiting) would outlast the budget or the
/// request deadline.
async fn wait_out_lock(
    state: &ProxyState,
    key: &str,
    budget_ms: &mut u64,
    deadline: Option<tokio::time::Instant>,
) -> bool {
    loop {
        let now = state.router.now();
        let Some(lock) = state.router.locks().get(key, now) else {
            return true;
        };
        if lock.kind == LockKind::Hard {
            return false;
        }
        let ms = lock.remaining(now).num_milliseconds().max(0) as u64;
        if ms == 0 {
            return true;
        }
        if !lock_wait_fits(ms, *budget_ms, deadline, tokio::time::Instant::now()) {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        *budget_ms -= ms;
    }
}

/// Whether a lock wait of `ms` fits both the sticky wait budget and the time
/// left before the request deadline (none: no deadline).
fn lock_wait_fits(
    ms: u64,
    budget_ms: u64,
    deadline: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
) -> bool {
    let wake = now + std::time::Duration::from_millis(ms);
    ms <= budget_ms && deadline.is_none_or(|d| wake < d)
}

/// Whether `outcome` is the client's reply, whatever it says: nothing moves
/// on from it.
fn answers(outcome: &Outcome) -> bool {
    matches!(
        outcome,
        Outcome::Done(_) | Outcome::Client(_) | Outcome::CallerStalled(_)
    )
}

/// Whether a failed subscription attempt failed for the account's own
/// reasons, so the request moving on is an account switch: it was locked,
/// refused the model, ran empty, or failed in a way the attempt noted. A
/// harness at its session limit (busy), a harness declining the request, no
/// harness configured, compaction the account cannot run, or Anthropic
/// refusing the request's shape are no verdict on the account: moving past
/// them is routine and never logged.
fn account_fault(outcome: &Outcome, attempt_fail: Option<RouteSwitchReason>) -> bool {
    match outcome {
        Outcome::Done(_)
        | Outcome::Client(_)
        | Outcome::CallerStalled(_)
        | Outcome::OAuthTransportRefused { .. }
        | Outcome::MediaUnsupported => false,
        Outcome::ModelUnsupported { .. } | Outcome::Empty(_) => true,
        Outcome::Next(_) => attempt_fail.is_some_and(|r| r != RouteSwitchReason::FailoverBusy),
    }
}

/// Whether the API tier at `pos` in `plan` stands behind subscription
/// accounts: its route has a subscription tier ahead of it. A paid API
/// serving then is a spill (subscriptions failed over to it, or were all
/// out when the route was planned); on an API-only route it is not.
pub(crate) fn spills_behind_subscription(
    state: &ProxyState,
    cfg: &RouterConfig,
    plan: &RoutePlan,
    pos: usize,
    provider_id: &str,
) -> bool {
    let Some(tier) = plan.tiers.get(pos) else {
        return false;
    };
    let index = match tier.tier_index {
        Some(i) => i,
        // A session's lead tier: where its provider sits in the route.
        None => {
            let Some(resolved) = state.router.resolve_route(cfg, &plan.model) else {
                return false;
            };
            let found = resolved.route.tiers.iter().position(|t| {
                matches!(&t.target, TierTarget::ApiProviderPool { providers }
                    if providers.iter().any(|p| p == provider_id))
            });
            match found {
                Some(i) => i,
                None => return false,
            }
        }
    };
    plan.tiers.iter().any(|t| {
        matches!(t.kind, PlannedTierKind::Subscription { .. })
            && t.tier_index.is_some_and(|i| i < index)
    })
}

/// The account the session is pinned to and stays on for this request, if any.
fn sticky_lead(plan: &RoutePlan) -> Option<&str> {
    match &plan.affinity {
        AffinityDecision::Hit { target } | AffinityDecision::WaitThenUse { target, .. } => {
            Some(target.as_str())
        }
        _ => None,
    }
}

/// The fast-fail answer once [`MAX_EMPTY_COMPLETION_ATTEMPTS`] targets have
/// each returned an empty completion, or every target tried did (however
/// few): a non-retryable `502` with no `Retry-After`, so SDK and CLI retry
/// loops do not sweep the pool again.
fn empty_completion_response(
    state: &ProxyState,
    caller: ErrorCaller,
    client: ApiDialect,
    model: &str,
    attempts: usize,
    last: &str,
) -> Response {
    // Below the cap one target was tried and any others were passed over:
    // nothing was cut short, so the text never says so.
    let msg = if attempts == 1 {
        format!("upstream returned an empty completion on 1 target (last: {last})")
    } else {
        format!(
            "upstream returned an empty completion on {attempts} targets; \
             not trying further targets (last: {last})"
        )
    };
    record_error(
        state,
        caller,
        ErrorProvenance::Upstream,
        model,
        None,
        Some(StatusCode::BAD_GATEWAY.as_u16()),
        "empty_completion",
        &msg,
    );
    let mut resp = error_response(client, StatusCode::BAD_GATEWAY, "api_error", &msg);
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-should-retry"),
        HeaderValue::from_static("false"),
    );
    resp
}

/// Longest wait the router names in `Retry-After` on its own 503s. A longer
/// one (a quota reset, a long hard lock) is no retry hint, and SDKs ignore
/// large values anyway: such a 503 carries no `Retry-After`. When every
/// target waits that long, it says not to retry instead ([`dry_pool_until`]).
pub(crate) const LOCAL_RETRY_AFTER_MAX_SECS: i64 = 300;

/// `(seconds, milliseconds)` until `earliest`, both rounded up (seconds at
/// least 1), or `None` when there is no such time, it has already come, or
/// it is more than [`LOCAL_RETRY_AFTER_MAX_SECS`] away.
fn local_retry_after_values(
    earliest: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<(i64, i64)> {
    let wait = earliest? - now;
    let truncated = wait.num_milliseconds();
    let ms = if wait > ChronoDuration::milliseconds(truncated) {
        truncated.saturating_add(1)
    } else {
        truncated
    };
    if ms <= 0 {
        return None;
    }
    // `ms > 0` here: whole seconds rounded up, at least 1.
    let secs = ((ms - 1) / 1000 + 1).max(1);
    (secs <= LOCAL_RETRY_AFTER_MAX_SECS).then_some((secs, ms))
}

/// Put `Retry-After` (whole seconds) and `retry-after-ms` on one of the
/// router's own 503s, both or neither (see [`local_retry_after_values`]).
/// `earliest` is when a target it passed over can serve again
/// ([`RetryFloor::earliest`]), on the router's clock (`now`).
pub(crate) fn local_retry_after(
    resp: &mut Response,
    earliest: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) {
    if let Some((secs, ms)) = local_retry_after_values(earliest, now) {
        let headers = resp.headers_mut();
        headers.insert(header::RETRY_AFTER, HeaderValue::from(secs));
        headers.insert(
            header::HeaderName::from_static("retry-after-ms"),
            HeaderValue::from(ms),
        );
    }
}

/// When the capacity of a dry pool returns, if the router's own 503 should
/// tell the client not to retry: every target that can serve again does so
/// at a known time (no `Unknown`, at least one `At`: `earliest` is
/// [`RetryFloor::earliest`]) and the first is further away than
/// [`LOCAL_RETRY_AFTER_MAX_SECS`], so [`local_retry_after`] would send no
/// hint. `None` whenever it would send one, or there is no such time.
pub(crate) fn dry_pool_until(
    earliest: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    earliest.filter(|t| *t > now && local_retry_after_values(Some(*t), now).is_none())
}

/// When a route's dry pool returns, as a plain chat request to it (no
/// client-side tools, no media) would be told now: the time its dry-pool
/// `503` names ([`dry_pool_until`]), from the same targets and times that
/// answer counts. A no-capacity plan counts every target the plan passed
/// over ([`skipped_floor`]); a plan whose every API provider the pool would
/// refuse counts those too, each dated by [`admit_retry_at`] as when the
/// request tries them. `None` when any target is ready (`report.ok`), any
/// may serve now or at an unknown time, none comes back by itself, or the
/// first is back within [`LOCAL_RETRY_AFTER_MAX_SECS`]; and when that
/// request would get another answer than the dry-pool `503`: the
/// out-of-credit `503` (a provider the pool refuses for lack of credit,
/// [`CreditFailure::absorb_pool`]) or the subscription refusal's `403`
/// (`sub_refused` on a plan with a subscription tier). Strictly read-only:
/// `report` is a [`route_test_summary`](crate::report::route_test_summary).
///
/// For the availability listings (`GET /v1/capabilities`, `GET /v1/models`),
/// so a gateway can park a dry model until it returns instead of polling.
/// An image generation route is dated alike: a chat request to it gets this
/// `503`, while `/v1/images/generations` keeps its plain one.
pub(crate) fn route_dry_until(
    state: &ProxyState,
    cfg: &RouterConfig,
    report: &crate::report::RouteTestReport,
    sub_refused: bool,
) -> Option<DateTime<Utc>> {
    if report.ok || (sub_refused && report.has_subscription_tier()) {
        return None;
    }
    if let Some(plan) = &report.plan {
        let mut credit = CreditFailure::default();
        credit.absorb_pool(state, cfg, plan);
        if credit.any() {
            return None;
        }
    }
    let mut floor = skipped_floor(
        state,
        cfg,
        &report.model,
        &report.skipped_retry,
        &report.skipped,
        |_, _| true,
    );
    for (id, code) in report.api_tiers.iter().flat_map(|t| &t.pool_skipped) {
        floor.note(pool_skip_retry_at(state, cfg, &report.model, id, code));
    }
    dry_pool_until(floor.earliest(), state.router.now())
}

/// [`admit_retry_at`] for an API provider the route report says the pool
/// would skip (`code` is the [`SkipReason::as_str`] it records). A provider
/// or code it cannot read is unknown: it may serve at any moment.
fn pool_skip_retry_at(
    state: &ProxyState,
    cfg: &RouterConfig,
    model: &str,
    id: &str,
    code: &str,
) -> RetryAt {
    match (SkipReason::from_code(code), cfg.api_provider(id)) {
        (Some(r), Some(p)) => admit_retry_at(state, p, p.upstream_model(model), &r),
        _ => RetryAt::Unknown,
    }
}

/// `t` as the client reads it: RFC 3339 UTC, rounded up to the whole second
/// so it is never before capacity returns.
pub(crate) fn capacity_returns_at(t: DateTime<Utc>) -> String {
    let whole = t.with_nanosecond(0).unwrap_or(t);
    let up = if whole < t {
        whole
            .checked_add_signed(ChronoDuration::seconds(1))
            .unwrap_or(whole)
    } else {
        whole
    };
    up.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The router's own `503` for a pool with no capacity now (plan-time,
/// client-side tools, media, every target failed). `message` gets the time
/// capacity returns when the pool is dry for longer than
/// [`LOCAL_RETRY_AFTER_MAX_SECS`] ([`dry_pool_until`]): then the answer says
/// not to retry (`x-should-retry: false`, no `Retry-After`), and its error
/// type is `api_error` for an Anthropic client. Otherwise it is a retryable
/// `overloaded_error` with the usual hint, if any ([`local_retry_after`]).
/// The status is always `503`, tagged with `why` ([`tag_router_503`]):
/// [`Router503::AllTargetsFailed`] when every target was tried and failed,
/// else [`Router503::NoCapacity`].
fn local_capacity_503(
    client: ApiDialect,
    why: Router503,
    earliest: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    message: impl FnOnce(Option<&str>) -> String,
) -> Response {
    let until = dry_pool_until(earliest, now);
    let text = message(until.map(capacity_returns_at).as_deref());
    // Claude Code retries any `overloaded_error` before it reads
    // `x-should-retry`, so a dry pool's Anthropic answer is an `api_error`.
    let kind = if until.is_some() && client == ApiDialect::AnthropicMessages {
        "api_error"
    } else {
        "overloaded_error"
    };
    let mut resp = router_503(client, kind, why, &text);
    if until.is_some() {
        resp.headers_mut().insert(
            header::HeaderName::from_static("x-should-retry"),
            HeaderValue::from_static("false"),
        );
    } else {
        local_retry_after(&mut resp, earliest, now);
    }
    resp
}

/// `" until <time>"` for a dry pool's message, else nothing.
fn until_suffix(until: Option<&str>) -> String {
    until.map(|t| format!(" until {t}")).unwrap_or_default()
}

/// When an attempted subscription account can serve `model` again, as the
/// planner would see it now: once its account lock, its (account, model)
/// lock and any quota exhaustion have all run out. A hard pair lock (a plan
/// refusal) or another cause no clock lifts (sign-in, validation) is never;
/// an exhaustion with no known reset, or nothing holding it at all (it may
/// serve again at any moment), is unknown. Health (`BROKEN`) and resting are
/// not checked, so the time can only come early, never late.
pub(crate) fn account_retry_at(state: &ProxyState, acct: &AccountConfig, model: &str) -> RetryAt {
    let now = state.router.now();
    let locks = state.router.locks();
    let account = locks.get(&account_key(&acct.id), now);
    let pair = locks.get(&account_model_key(&acct.id, model), now);
    if pair.as_ref().is_some_and(|l| l.kind == LockKind::Hard) {
        return RetryAt::Never;
    }
    let quota = pill_router_core::quota::with_plan_exclusions(
        acct,
        state.router.quotas().get(&acct.id),
        now,
    )
    .map(|q| q.eligibility(model, now))
    .filter(|e| !e.eligible)
    .map(|e| RetryAt::of_ineligible(&e));
    let reset = match quota {
        Some(RetryAt::At(t)) => Some(t),
        Some(other) => return other,
        None => None,
    };
    account
        .iter()
        .chain(&pair)
        .map(|l| l.until)
        .chain(reset)
        .max()
        .map_or(RetryAt::Unknown, RetryAt::At)
}

/// When a subscription account that answered [`ExecError::Busy`] (at its
/// concurrent session limit) can serve `model` again: no sooner than
/// [`BUSY_RETRY_FLOOR_SECS`] from now, nor before anything else holding it
/// ([`account_retry_at`]) runs out. Busy sets no lock, so that is usually
/// the floor itself; a target nothing brings back stays never.
pub(crate) fn busy_retry_at(state: &ProxyState, acct: &AccountConfig, model: &str) -> RetryAt {
    let floor = state.router.now() + ChronoDuration::seconds(BUSY_RETRY_FLOOR_SECS);
    match account_retry_at(state, acct, model) {
        RetryAt::At(t) => RetryAt::At(t.max(floor)),
        RetryAt::Unknown => RetryAt::At(floor),
        RetryAt::Never => RetryAt::Never,
    }
}

/// When an attempted API provider can serve `upstream_model` again: once
/// its provider-wide and per-model locks and that model's open breaker have
/// all run out; unknown when none of them holds it.
pub(crate) fn api_retry_at(
    state: &ProxyState,
    p: &ApiProviderConfig,
    upstream_model: &str,
) -> RetryAt {
    let now = state.router.now();
    let locks = state.router.locks();
    let wide = locks.get(&api_key(&p.id), now);
    let narrow = locks.get(&api_model_key(&p.id, upstream_model), now);
    wide.iter()
        .chain(&narrow)
        .map(|l| l.until)
        .chain(state.pool.breaker_open_until(&p.id, upstream_model))
        .max()
        .map_or(RetryAt::Unknown, RetryAt::At)
}

/// When an API provider the pool refused to admit can serve again: an open
/// breaker's end (unknown while a half-open probe is in flight), the later
/// roll-over of the caps recorded spend has reached
/// ([`cap_resets_at`](crate::pool::ApiProviderPool::cap_resets_at); unknown
/// when in-flight reservations make up the difference), never when
/// disabled. A $0 (or negative) spend cap means paused: it blocks after
/// every roll-over, so a cap refusal on a provider with either cap at $0 is
/// never, whichever cap the pool named. `SkipReason::NoKeys` is mapped to
/// never but the pool never builds it: a keyless provider is admitted, fails
/// without a lock and then counts as unknown through `api_retry_at`.
///
/// Public so the dashboard's route preview dates a pool skip by the same
/// rule as the `Retry-After` on the router's 503.
pub fn admit_retry_at(
    state: &ProxyState,
    p: &ApiProviderConfig,
    upstream_model: &str,
    reason: &SkipReason,
) -> RetryAt {
    let now = state.router.now();
    match reason {
        SkipReason::Disabled | SkipReason::NoKeys => RetryAt::Never,
        SkipReason::BreakerOpen => state
            .pool
            .breaker_open_until(&p.id, upstream_model)
            .map_or(RetryAt::Unknown, RetryAt::At),
        // With no reservation in flight the pool refuses only once recorded
        // spend has reached the cap (`over_cap`); any other refusal comes
        // from in-flight reservations, which can settle within seconds.
        // A paused provider ($0 cap) stays refused past any roll-over,
        // until someone raises the cap.
        SkipReason::DailyCap | SkipReason::MonthlyCap if paused_by_cap(p) => RetryAt::Never,
        SkipReason::DailyCap | SkipReason::MonthlyCap => state
            .pool
            .cap_resets_at(p, reason, now)
            .map_or(RetryAt::Unknown, RetryAt::At),
    }
}

/// Whether a spend cap of $0 or less pauses the provider: spend can never
/// fall below it, so no UTC day or month brings the provider back.
fn paused_by_cap(p: &ApiProviderConfig) -> bool {
    [p.daily_cap_usd, p.monthly_cap_usd]
        .into_iter()
        .flatten()
        .any(|cap| cap <= 0.0)
}

/// Run the full failover loop for one request.
///
/// A web search's reply always passes [`search_status_guard`] last: the
/// client never gets a 401, 402 or 429 from it. (A bad or missing router
/// API key is refused before this, by the server's own auth gate.)
pub async fn handle(state: &ProxyState, ctx: RequestCtx) -> Response {
    if ctx.endpoint != Endpoint::Search {
        return route_request(state, ctx).await;
    }
    let client_model = ctx.model.clone();
    search_status_guard(route_request(state, ctx).await, &client_model)
}

async fn route_request(state: &ProxyState, ctx: RequestCtx) -> Response {
    // The request-wide first-output deadline counts from here.
    let entered = tokio::time::Instant::now();
    let caller = ctx.error_caller;
    let guard = state.inflight.enter(
        ctx.endpoint.path(),
        &ctx.model,
        ctx.session.as_ref(),
        ctx.client_product.clone(),
        caller,
    );
    let entry = guard.entry();
    let search = ctx.endpoint == Endpoint::Search;
    let client = ctx.endpoint.client_dialect();
    // Read before the snapshot: a publish swaps the config before bumping
    // the revision, so this request can never pair an older config with a
    // newer revision.
    let config_rev = state.config.revision();
    let cfg = state.config.current();
    let deadline_secs = cfg.server.first_output_deadline_secs;
    let request_deadline = request_deadline(entered, deadline_secs);
    if let Some(c) = &ctx.caller
        && !c.allows(&ctx.model)
    {
        record_error(
            state,
            caller,
            ErrorProvenance::Local,
            &ctx.model,
            None,
            Some(403),
            "model_not_allowed",
            "API key is not allowed to use this model",
        );
        return error_response(
            client,
            StatusCode::FORBIDDEN,
            "permission_error",
            &format!("this API key is not allowed to use model `{}`", ctx.model),
        );
    }
    // The request's media, read from the body as sent (a web search body
    // is no conversation turn: none). Too much inline media is a 413
    // before any planning.
    let scan = if search {
        MediaShape::default()
    } else {
        dialect::scan_media(client, &ctx.body)
    };
    let inline_cap = media::inline_max_bytes(state.body_limit);
    if scan.inline_bytes > inline_cap {
        record_error(
            state,
            caller,
            ErrorProvenance::Local,
            &ctx.model,
            None,
            Some(413),
            media::INPUT_TOO_LARGE,
            &format!(
                "inline media of {} bytes exceeds the {inline_cap}-byte limit",
                scan.inline_bytes
            ),
        );
        return media::too_large_response(client, inline_cap, "inline media");
    }
    let media = scan;
    let caps = Some(state.router.prompt_caps().as_ref());
    // A web search reads the session's binding but never changes it: no
    // warm-window slide, unbind or round-robin advance (see
    // `ModelPoolRouter::plan_readonly`).
    let planned = if search {
        state
            .router
            .plan_readonly(&cfg, &ctx.model, ctx.session.as_ref())
    } else {
        state.router.plan(&cfg, &ctx.model, ctx.session.as_ref())
    };
    let plan = match planned {
        Ok(p) => p,
        Err(RouteError::UnknownModel(m)) => {
            return unknown_model_response(state, caller, client, &m);
        }
        Err(
            ref e @ RouteError::NoCapacity {
                model: ref route_model,
                ref skipped,
                ref skipped_retry,
                ..
            },
        ) => {
            if let Some(reason) = model_unsupported_everywhere(skipped, &[], &HashMap::new()) {
                // A wildcard name every harness already rejected (or
                // excluded), the rest disabled: nobody here serves it.
                // Negative-cached and a 404, as after an attempt and as on
                // images. A web search never touches the cache.
                if !search
                    && harness_rejected_everywhere(skipped, &[], &HashMap::new())
                    && state
                        .router
                        .resolve_route(&cfg, route_model)
                        .is_some_and(|r| r.source.is_wildcard())
                {
                    state.router.catalog().record_negative(
                        route_model,
                        state.router.now(),
                        cfg.catalog.negative_cache_ttl_secs,
                    );
                    return unknown_model_response(state, caller, client, &ctx.model);
                }
                // Every account's plan recently refused this model (and
                // nothing else is enabled): the same 400 as the refusal
                // itself, never a 503.
                return model_unsupported_response(state, caller, client, &ctx.model, &reason);
            }
            // Media no passed-over target could take by waiting: the same
            // 400s as when every candidate is skipped for it.
            if let Some(gap) = media_gap(state, &cfg, client, route_model, &media, skipped, &[]) {
                return media_gap_response(state, caller, client, &ctx.model, route_model, gap);
            }
            // Web search where no passed-over target could ever serve it.
            let searchable = |k: &str, at: RetryAt| {
                target_takes_json_passthrough(&cfg, k)
                    && skipped_retry_at(state, &cfg, route_model, k, at) != RetryAt::Never
            };
            if search && !skipped_retry.iter().any(|(k, at)| searchable(k, *at)) {
                return search_unsupported_response(state, caller, client, &ctx.model, route_model);
            }
            record_error(
                state,
                caller,
                ErrorProvenance::Local,
                &ctx.model,
                None,
                Some(503),
                "no_capacity",
                &e.to_string(),
            );
            // Only the skipped targets that could serve this request's
            // shape (no refusal is known before any attempt): for a JSON
            // passthrough, only those that can take it.
            let shape = RequestShape {
                client_tools: carries_client_tools(&ctx.body, || {
                    dialect::parse_request(client, &ctx.body).map_or(0, |c| c.tools.len())
                }),
                claude_oauth_refused: false,
                media,
                caps,
                client,
                model: route_model,
            };
            let floor = skipped_floor(state, &cfg, route_model, skipped_retry, skipped, |k, w| {
                shape.may_serve(&cfg, k, w)
                    && (!ctx.endpoint.is_json_passthrough()
                        || target_takes_json_passthrough(&cfg, k))
            });
            let (earliest, now) = (floor.earliest(), state.router.now());
            if search {
                // A web search keeps its retry hint and is never told not to
                // retry: it answers as when it tried targets and failed
                // (`search_failed_response`).
                let mut resp = router_503(
                    client,
                    "overloaded_error",
                    Router503::NoCapacity,
                    &e.client_message(&ctx.model),
                );
                local_retry_after(&mut resp, earliest, now);
                return resp;
            }
            return local_capacity_503(client, Router503::NoCapacity, earliest, now, |until| {
                e.client_message_until(&ctx.model, until)
            });
        }
    };
    entry.set_model(&plan.model);
    log_affinity(&plan, ctx.session.as_ref());
    if let Some(msg) = state.plan_subscription_refusal(&plan, caller) {
        return error_response(client, StatusCode::FORBIDDEN, "permission_error", &msg);
    }
    if search && !route_can_search(state, &cfg, &plan) {
        return search_unsupported_response(state, caller, client, &ctx.model, &plan.model);
    }
    let mut engine = Engine {
        state,
        ctx: &ctx,
        cfg: &cfg,
        plan: &plan,
        canonical: None,
        request_guard: Some(guard),
        strip_usage_chunk: false,
        transient_failure: AtomicBool::new(false),
        headers_hard_locked: AtomicBool::new(false),
        headers_late_rejection: AtomicBool::new(false),
        credit: parking_lot::Mutex::new(CreditFailure::default()),
        session_hash: ctx
            .session
            .as_ref()
            .filter(|_| !ctx.private)
            .map(|s| session_hash(&s.value)),
        diag_pending: None,
        sanitizer_modified: false,
        thinking_recovered: false,
        transport_fallback: false,
        passthrough_declined: false,
        api_key_id: None,
        waited_ms: 0,
        attempt_fail: parking_lot::Mutex::new(None),
        sticky_fail: None,
        turn_state: None,
        config_rev,
        search_tally: SearchTally::default(),
        media,
        tool_names: None,
        prefetched: Default::default(),
        // The side endpoints (compaction, web search) go upstream as sent.
        speed: (!ctx.endpoint.is_json_passthrough())
            .then(|| speed::requested_speed(client, &ctx.body))
            .flatten(),
        speed_used: None,
        speed_slot: None,
        request_deadline,
        attempt_clock: parking_lot::Mutex::new(None),
        cut_by_shutdown: entry.cut_mark(),
        harness_attempt: false,
        entry,
    };
    let mut last = String::from("no eligible target");
    // Attempts made and the last target tried, for the deadline's log line.
    let (mut tries, mut last_target) = (0usize, None::<String>);
    // Harness targets cannot run client-side tool schemas: such requests skip
    // them (no lock) and answer 400 only when nothing else could serve them.
    // A web search body is no conversation turn: never read as one.
    let client_tools = !search
        && carries_client_tools(&ctx.body, || {
            engine.canonical_ref().map_or(0, |c| c.tools.len())
        });
    let (mut considered, mut tool_skips) = (0usize, 0usize);
    // Candidates skipped because they cannot take the request's media
    // ([`media::can_carry`], or the translate-time safety net): no lock,
    // breaker, error row, retry time or health effect, and warm affinity
    // never overrides it. Only when every candidate is skipped so (or can
    // never be admitted) does the request get a media 400 ([`media_gap`]).
    let mut media_skips = 0usize;
    // API providers the pool refused for good (paused by a $0 spend cap,
    // or disabled): like a disabled one the plan skipped, they never count
    // against the client-tools 400 below.
    let mut never_admitted = 0usize;
    // Tool-capable (HTTP OAuth) candidates whose plan refused this model
    // during this request: like the ACP-only skips, they cannot serve it.
    let mut tool_refusals = 0usize;
    // Accounts whose plan refused this model (key -> short reason), and the
    // last such upstream 400: when no target of the route can serve the
    // model, the client gets that 400, not a 503.
    let mut unsupported: HashMap<String, String> = HashMap::new();
    let mut last_unsupported: Option<Response> = None;
    let sticky = sticky_lead(&plan).map(str::to_string);
    // Time this request may spend waiting on its sticky account's short locks.
    let mut wait_budget_ms = cfg.affinity.short_lock_wait_ms;
    let wait_budget_start = wait_budget_ms;
    // Targets that answered with an empty completion, across all tiers.
    let mut empty_attempts = 0usize;
    // Anthropic refused this request's shape over Claude Code HTTP OAuth
    // (terse 429, no harness fallback): the other such accounts are skipped.
    let mut claude_oauth_transport_refused = false;
    // What the harness said of the request, when it was asked and refused it.
    let mut harness_answer: Option<Response> = None;
    // A target other than a Claude Code HTTP OAuth account failed for now
    // (it was locked, ran empty, or was skipped as out of service), so a
    // retry may succeed: a refused request then still ends in a retryable
    // 503, never a 400. An API provider the pool refused with no retry time
    // at all (paused by a $0 spend cap) does not count. An account only a
    // harness serves that was locked and never asked is noted apart, in
    // `harness_only_locked`; one that was asked and then failed counts here.
    let mut other_retryable = false;
    // An account only a harness serves stayed locked past the wait budget
    // and was never asked. A retry may reach it, unless a harness refused
    // the request itself, before or after: this one would refuse it alike.
    let mut harness_only_locked = false;
    // The subscription account this request moves off, for the account
    // switch event: the session's account that could not serve, else the
    // first subscription account that failed here for its own reasons (see
    // [`account_fault`]). A cold session moving to the preferred account, or
    // a move off a busy or declining harness, is no switch.
    let mut failed_sub: Option<String> = match &plan.affinity {
        AffinityDecision::Failover { from, .. } => from.strip_prefix("acct:").map(str::to_string),
        _ => None,
    };
    // When each target this request tried or passed over can serve again,
    // for the `Retry-After` of a final 503 (see [`local_retry_after`]).
    let mut retry = RetryFloor::default();
    // The same for the Claude Code HTTP OAuth accounts tried before any
    // shape refusal: they count only if none came (each would refuse a
    // refused shape alike), so they join `retry` only at the final 503s.
    let mut cc_oauth_retry = RetryFloor::default();
    // Targets the loop actually sent this request to (once each, however
    // many attempts), and those whose only answer was busy (at their
    // concurrent session limit, the router's own cap): when every target
    // tried was busy, the final 503 is the router's own `session_limit`, not
    // an upstream failure. Targets skipped before an attempt (locked past
    // the wait budget, refused by the plan or the pool, unable to run the
    // request) were never tried, so they count in neither. `declined`
    // counts those tried whose only answer was declining a JSON passthrough
    // they cannot serve, before any upstream call (see
    // `Engine::passthrough_declined`).
    let (mut attempted, mut busy_targets, mut declined) = (0usize, 0usize, 0usize);
    // Targets tried whose only answer was an empty completion (a blip
    // retried into an empty one still failed first). When every target
    // tried ran empty, however few, the request ends in the same
    // non-retryable 502 as the [`MAX_EMPTY_COMPLETION_ATTEMPTS`] cap.
    let mut empty_targets = 0usize;
    // The last empty completion's text: a target skipped after it would
    // otherwise name its own skip in that 502.
    let mut last_empty = String::new();
    'tiers: for (tier_pos, tier) in plan.tiers.iter().enumerate() {
        match &tier.kind {
            PlannedTierKind::Subscription { candidates, .. } => {
                for cand in candidates {
                    // The request deadline passed: no further target is tried.
                    if engine.deadline_passed() {
                        break 'tiers;
                    }
                    let Some(acct) = cfg.account(&cand.account_id) else {
                        continue;
                    };
                    considered += 1;
                    let key = cand.key();
                    let is_sticky = sticky.as_deref() == Some(key.as_str());
                    if !media::can_carry(&cfg, caps, &plan.model, client, &key, &media) {
                        media_skips += 1;
                        engine.plan_media_skip(&key, is_sticky);
                        continue;
                    }
                    let via_oauth = crate::oauth::http_oauth_allowed(acct).is_ok();
                    if client_tools && !via_oauth {
                        // No `last` here: should the request still end in a
                        // 503, its detail must be why the targets that could
                        // run the tools failed, never "tools unsupported".
                        tool_skips += 1;
                        // It can never run the tools.
                        retry.note(RetryAt::Never);
                        if is_sticky {
                            engine.note_sticky_fail(RouteSwitchReason::FailoverAttemptError);
                        }
                        continue;
                    }
                    let claude_oauth = is_claude_code_http_oauth(acct);
                    // Anthropic already refused this request's shape over
                    // Claude Code HTTP OAuth: every such account would refuse
                    // it alike. Skip without a request, lock or error event.
                    if claude_oauth && claude_oauth_transport_refused {
                        cc_oauth_retry.note(RetryAt::Never);
                        if is_sticky {
                            engine.note_sticky_fail(RouteSwitchReason::FailoverAttemptError);
                        }
                        continue;
                    }
                    // WaitThenUse: wait out the short lock, but skip the target
                    // when it turned hard or grew past the budget meanwhile.
                    if cand.wait_ms.is_some() {
                        let waited = wait_out_lock(
                            state,
                            &key,
                            &mut wait_budget_ms,
                            engine.request_deadline,
                        )
                        .await;
                        engine.waited_ms = wait_budget_start.saturating_sub(wait_budget_ms);
                        if !waited {
                            if is_sticky {
                                let hard = state
                                    .router
                                    .locks()
                                    .get(&key, state.router.now())
                                    .is_some_and(|l| l.kind == LockKind::Hard);
                                engine.note_sticky_fail(if hard {
                                    RouteSwitchReason::FailoverHardLock
                                } else {
                                    RouteSwitchReason::FailoverTransientLock
                                });
                                // The session moves off its locked account.
                                failed_sub.get_or_insert_with(|| acct.id.clone());
                            }
                            last = format!("{key} stayed locked past the wait budget");
                            // Once its lock ends, an account that cannot
                            // take a JSON passthrough would only decline
                            // it: never a retry time.
                            tried_floor(claude_oauth, &mut retry, &mut cc_oauth_retry).note(
                                if ctx.endpoint.is_json_passthrough()
                                    && !target_takes_json_passthrough(&cfg, &key)
                                {
                                    RetryAt::Never
                                } else {
                                    account_retry_at(state, acct, &plan.model)
                                },
                            );
                            if via_oauth {
                                other_retryable |= !claude_oauth;
                            } else {
                                harness_only_locked = true;
                            }
                            continue;
                        }
                    }
                    // Another request may have found this model off the
                    // account's plan since the route was planned (or while
                    // waiting): skip it without another refused round trip.
                    let pair = account_model_key(&acct.id, &plan.model);
                    if let Some(l) = state
                        .router
                        .locks()
                        .get(&pair, state.router.now())
                        .filter(|l| l.kind == LockKind::Hard)
                    {
                        if is_sticky {
                            engine.note_sticky_fail(RouteSwitchReason::FailoverHardLock);
                            failed_sub.get_or_insert_with(|| acct.id.clone());
                        }
                        last = l.reason.clone();
                        tried_floor(claude_oauth, &mut retry, &mut cc_oauth_retry)
                            .note(RetryAt::Never);
                        unsupported.insert(key, l.reason);
                        if client_tools {
                            tool_refusals += 1;
                        }
                        continue;
                    }
                    // A recent search failure backs web search (only) off
                    // this account.
                    if search
                        && let Some(l) = state
                            .router
                            .locks()
                            .get(&search_account_lock_key(&acct.id), state.router.now())
                    {
                        last = format!("{key}: web search backing off ({})", l.reason);
                        retry.note(RetryAt::At(l.until));
                        continue;
                    }
                    attempted += 1;
                    let mut retried = false;
                    loop {
                        // Not even a sticky retry once the deadline passed.
                        if engine.deadline_passed() {
                            break 'tiers;
                        }
                        // No new attempt in an exiting process.
                        if engine.shut_down() {
                            return shutdown_cut_response(client);
                        }
                        let attempt_at = state.router.now();
                        engine.transient_failure.store(false, Ordering::Relaxed);
                        engine.begin_attempt();
                        tries += 1;
                        last_target = Some(key.clone());
                        let outcome = if via_oauth {
                            engine.attempt_oauth(acct, client_tools).await
                        } else {
                            engine.attempt_backend(acct).await
                        };
                        if is_sticky && !answers(&outcome) {
                            let fallback = match outcome {
                                Outcome::ModelUnsupported { .. } => {
                                    RouteSwitchReason::FailoverHardLock
                                }
                                Outcome::MediaUnsupported => {
                                    RouteSwitchReason::FailoverMediaUnsupported
                                }
                                _ => RouteSwitchReason::FailoverAttemptError,
                            };
                            engine.note_sticky_fail(engine.attempt_fail().unwrap_or(fallback));
                        }
                        if account_fault(&outcome, engine.attempt_fail()) {
                            failed_sub.get_or_insert_with(|| acct.id.clone());
                        }
                        match outcome {
                            Outcome::Done(r) => {
                                // A web search moves no conversation.
                                if let Some(from) = failed_sub.as_deref().filter(|f| *f != acct.id)
                                    && !search
                                {
                                    state.record_account_switch(&plan.model, from, &acct.id);
                                }
                                return r;
                            }
                            // A harness that cannot take the request either,
                            // after one refused it: the next tier may.
                            Outcome::Client(_) if !via_oauth && harness_answer.is_some() => {
                                retry.note(RetryAt::Never);
                                break;
                            }
                            Outcome::Client(r) | Outcome::CallerStalled(r) => return r,
                            Outcome::Next(e) => {
                                // A lock means the target failed (a decline
                                // or a missing harness leaves none). So does
                                // a limit, which may leave none either: it
                                // paused one model family, or was out of
                                // date ([`ProxyState::lock_account`]).
                                other_retryable |= !claude_oauth
                                    && (engine.attempt_fail()
                                        == Some(RouteSwitchReason::FailoverExhausted)
                                        || state
                                            .router
                                            .locks()
                                            .get(&key, state.router.now())
                                            .is_some());
                                // Declined on its only attempt (a decline
                                // leaves no lock, so it is never retried).
                                declined += usize::from(engine.passthrough_declined && !retried);
                                last = e;
                            }
                            // Never tried: a skip, like the plan-time one.
                            Outcome::MediaUnsupported => {
                                attempted -= usize::from(!retried);
                                media_skips += 1;
                                if is_sticky {
                                    engine.note_sticky_media_skip();
                                }
                                break;
                            }
                            // Never waited out or retried on this account.
                            Outcome::OAuthTransportRefused { reason, answer } => {
                                claude_oauth_transport_refused = true;
                                harness_answer = answer;
                                retry.note(RetryAt::Never);
                                last = reason;
                                break;
                            }
                            // Not a blip: never retried on this account.
                            Outcome::ModelUnsupported { response, reason } => {
                                last_unsupported = Some(response);
                                last = reason.clone();
                                tried_floor(claude_oauth, &mut retry, &mut cc_oauth_retry)
                                    .note(RetryAt::Never);
                                unsupported.insert(key.clone(), reason);
                                if client_tools {
                                    tool_refusals += 1;
                                }
                                break;
                            }
                            // Never retried on the same account: move on, or
                            // stop once the cap is reached.
                            Outcome::Empty(e) => {
                                other_retryable |= !claude_oauth;
                                tried_floor(claude_oauth, &mut retry, &mut cc_oauth_retry).note(
                                    if search {
                                        RetryAt::Unknown
                                    } else {
                                        account_retry_at(state, acct, &plan.model)
                                    },
                                );
                                empty_attempts += 1;
                                empty_targets += usize::from(!retried);
                                last_empty.clone_from(&e);
                                if search && empty_attempts >= MAX_EMPTY_COMPLETION_ATTEMPTS {
                                    last = e;
                                    break 'tiers;
                                }
                                if empty_attempts >= MAX_EMPTY_COMPLETION_ATTEMPTS {
                                    return empty_completion_response(
                                        state,
                                        caller,
                                        client,
                                        &plan.model,
                                        empty_attempts,
                                        &e,
                                    );
                                }
                                last = e;
                                break;
                            }
                        }
                        // A brief transient blip on the account this session is
                        // pinned to: wait it out (within the budget) and retry
                        // it once, rather than moving the session and losing its
                        // warm prompt cache. A second failure counts as a new
                        // strike, so a failing account still escalates. A slow
                        // failure (one that took longer than the wait budget,
                        // such as a timeout) is no blip: the client has already
                        // waited, so move on at once.
                        let now = state.router.now();
                        let short_wait = ChronoDuration::milliseconds(
                            cfg.affinity.short_lock_wait_ms.min(i64::MAX as u64) as i64,
                        );
                        let blip = !retried
                            && sticky.as_deref() == Some(key.as_str())
                            && engine.transient_failure.load(Ordering::Relaxed)
                            && now - attempt_at <= short_wait
                            && state.router.locks().get(&key, now).is_some_and(|l| {
                                l.kind == LockKind::Transient && l.rejected_at >= attempt_at
                            });
                        if blip {
                            let waited = wait_out_lock(
                                state,
                                &key,
                                &mut wait_budget_ms,
                                engine.request_deadline,
                            )
                            .await;
                            engine.waited_ms = wait_budget_start.saturating_sub(wait_budget_ms);
                            if waited {
                                retried = true;
                                continue;
                            }
                        }
                        // Only a failure that moves on (`Outcome::Next`)
                        // gets here; its retry, if any, is behind us, and
                        // the reason its last attempt noted still stands.
                        // A web search's own failure dates it (never: no
                        // search failure, such as an unsupported account
                        // type). A busy account (no lock) serves again once
                        // a slot frees: counted from a short floor, never as
                        // "may serve now", which would drop the hint.
                        // A decline (compaction or web search on an account
                        // type that cannot take it) is never: no clock brings
                        // this request's shape back to it.
                        let busy = engine.attempt_fail() == Some(RouteSwitchReason::FailoverBusy);
                        let at = if engine.passthrough_declined {
                            engine.search_tally.last_retry.take();
                            RetryAt::Never
                        } else if search {
                            engine
                                .search_tally
                                .last_retry
                                .take()
                                .unwrap_or(RetryAt::Never)
                        } else if busy {
                            busy_retry_at(state, acct, &plan.model)
                        } else {
                            account_retry_at(state, acct, &plan.model)
                        };
                        tried_floor(claude_oauth, &mut retry, &mut cc_oauth_retry).note(at);
                        // Busy on its only attempt: no failure of its own
                        // (a blip retried into busy still failed first).
                        busy_targets += usize::from(busy && !retried);
                        break;
                    }
                }
            }
            PlannedTierKind::Api { providers } => {
                for id in state.pool.order(providers, tier.strategy, &cfg) {
                    // The request deadline passed: no further target is tried.
                    if engine.deadline_passed() {
                        break 'tiers;
                    }
                    let Some(p) = cfg.api_provider(&id) else {
                        continue;
                    };
                    considered += 1;
                    let is_sticky = sticky.as_deref() == Some(api_key(&id).as_str());
                    if !media::can_carry(&cfg, caps, &plan.model, client, &api_key(&id), &media) {
                        media_skips += 1;
                        engine.plan_media_skip(&api_key(&id), is_sticky);
                        continue;
                    }
                    let upstream_model = p.upstream_model(&plan.model);
                    let url = api_url(p, ctx.endpoint, upstream_model, ctx.client_stream);
                    if search
                        && let Some(l) = state.router.locks().get(
                            &search_api_lock_key(&id, upstream_model),
                            state.router.now(),
                        )
                    {
                        last = format!("provider `{id}`: web search backing off ({})", l.reason);
                        retry.note(RetryAt::At(l.until));
                        continue;
                    }
                    // A provider with no URL for the endpoint declines below
                    // without a call: it takes no breaker probe and holds
                    // nothing against its own caps or the key's.
                    let admitted = if url.is_some() {
                        let estimate = engine.estimate_api_cost(p, upstream_model);
                        state.pool.admit(p, upstream_model, estimate).map(Some)
                    } else {
                        state.pool.peek_available(p, upstream_model).map(|()| None)
                    };
                    let mut admission = match admitted {
                        Ok(a) => a,
                        Err(reason) => {
                            let at = admit_retry_at(state, p, upstream_model, &reason);
                            // A provider that cannot take the endpoint would
                            // only decline the request: never a retry time.
                            // Only the hint changes: the counts below keep
                            // `at`, as the answer's status does.
                            retry.note(if url.is_none() { RetryAt::Never } else { at });
                            if is_sticky {
                                engine.note_sticky_fail(RouteSwitchReason::FailoverExhausted);
                            }
                            last = format!("provider `{id}` skipped: {}", reason.as_str());
                            // A provider that can never serve again (paused
                            // by a $0 cap, or disabled) gives a retry nothing.
                            other_retryable |= at != RetryAt::Never;
                            never_admitted += usize::from(at == RetryAt::Never);
                            continue;
                        }
                    };
                    if let Some(admission) = &mut admission
                        && let Some(k) = ctx.caller.as_ref().and_then(|c| c.api_key_id.as_deref())
                        && let Err(why) = state.pool.reserve_caller(admission, k)
                    {
                        return caller_refusal_response(client, search, why, state.router.now());
                    }
                    // No new attempt in an exiting process.
                    if engine.shut_down() {
                        return shutdown_cut_response(client);
                    }
                    attempted += 1;
                    engine.begin_attempt();
                    tries += 1;
                    last_target = Some(api_key(&id));
                    let outcome = match url.zip(admission) {
                        Some((url, admission)) => engine.attempt_api(p, url, admission).await,
                        None => engine.decline_api(p),
                    };
                    if is_sticky && !answers(&outcome) {
                        let fallback = if matches!(outcome, Outcome::MediaUnsupported) {
                            RouteSwitchReason::FailoverMediaUnsupported
                        } else {
                            RouteSwitchReason::FailoverAttemptError
                        };
                        engine.note_sticky_fail(engine.attempt_fail().unwrap_or(fallback));
                    }
                    match outcome {
                        Outcome::Done(r) => {
                            if spills_behind_subscription(state, &cfg, &plan, tier_pos, &p.id) {
                                state.record_paid_api_spill(p, &plan.model);
                            }
                            return r;
                        }
                        Outcome::Client(r) | Outcome::CallerStalled(r) => return r,
                        Outcome::Next(e) => {
                            other_retryable = true;
                            declined += usize::from(engine.passthrough_declined);
                            // A decline is never: no clock brings this
                            // request's shape back to the provider.
                            retry.note(if engine.passthrough_declined {
                                engine.search_tally.last_retry.take();
                                RetryAt::Never
                            } else if search {
                                engine
                                    .search_tally
                                    .last_retry
                                    .take()
                                    .unwrap_or(RetryAt::Never)
                            } else {
                                api_retry_at(state, p, upstream_model)
                            });
                            last = e;
                        }
                        // Only subscription accounts report plan refusals;
                        // an API provider doing so would still count as a
                        // failure (a 503), never as a plan refusal.
                        Outcome::ModelUnsupported { reason, .. } => {
                            if cfg!(debug_assertions) {
                                unreachable!("API providers never report plan refusals");
                            }
                            retry.note(RetryAt::Unknown);
                            last = reason;
                        }
                        // Never tried: a skip, like the plan-time one. The
                        // admission was released unused.
                        Outcome::MediaUnsupported => {
                            attempted -= 1;
                            media_skips += 1;
                            if is_sticky {
                                engine.note_sticky_media_skip();
                            }
                        }
                        // Only Claude Code HTTP OAuth reports this.
                        Outcome::OAuthTransportRefused { reason, .. } => {
                            if cfg!(debug_assertions) {
                                unreachable!("API providers never report a transport refusal");
                            }
                            other_retryable = true;
                            retry.note(RetryAt::Unknown);
                            last = reason;
                        }
                        Outcome::Empty(e) => {
                            other_retryable = true;
                            retry.note(if search {
                                RetryAt::Unknown
                            } else {
                                api_retry_at(state, p, upstream_model)
                            });
                            empty_attempts += 1;
                            empty_targets += 1;
                            last_empty.clone_from(&e);
                            if search && empty_attempts >= MAX_EMPTY_COMPLETION_ATTEMPTS {
                                last = e;
                                break 'tiers;
                            }
                            if empty_attempts >= MAX_EMPTY_COMPLETION_ATTEMPTS {
                                return empty_completion_response(
                                    state,
                                    caller,
                                    client,
                                    &plan.model,
                                    empty_attempts,
                                    &e,
                                );
                            }
                            last = e;
                        }
                    }
                }
            }
        }
    }
    // The router's shutdown cut the last attempt: the client retries on the
    // process that serves now, never an all-targets-failed answer.
    if engine.shut_down() {
        return shutdown_cut_response(client);
    }
    // The request deadline passed with nothing sent: the router's own
    // retryable 504, never the answer of whatever ran out of time.
    if engine.deadline_passed() {
        return first_output_timeout_response(
            state,
            caller,
            client,
            &ctx.model,
            &plan.model,
            deadline_secs,
            entered.elapsed(),
            tries,
            last_target.as_deref(),
            &last,
        );
    }
    let skipped: Vec<(String, String)> = plan
        .tiers
        .iter()
        .flat_map(|t| t.skipped.iter().cloned())
        .collect();
    let chain = plan.chain();
    if search {
        // Web search: the targets tried (above) and those the plan passed
        // over that could serve it later decide the answer; never a plan
        // refusal 400 or a negative cache entry (see `search_failed_response`).
        retry.merge(cc_oauth_retry);
        retry.merge(skipped_floor(
            state,
            &cfg,
            &plan.model,
            &plan.skipped_retry,
            &skipped,
            |k, _| target_takes_json_passthrough(&cfg, k) && !chain.iter().any(|c| c == k),
        ));
        return search_failed_response(
            state,
            caller,
            &ctx.model,
            &plan.model,
            engine.search_tally.bad_request,
            &retry,
            &last,
        );
    }
    // Every target tried answered only with an empty completion, below the
    // cap (a pool narrowed to one account): the same non-retryable 502 as
    // the cap, never the every-target-failed 503. An empty
    // completion is driven by the request's shape, so a client re-sending
    // it would only get the same empty answer again. Targets never tried
    // (passed over by the plan or skipped in the loop) do not change that,
    // as they do not at the cap. Any other failure among those tried keeps
    // the request `all_targets_failed`.
    if empty_targets > 0 && empty_targets == attempted {
        return empty_completion_response(
            state,
            caller,
            client,
            &plan.model,
            empty_attempts,
            &last_empty,
        );
    }
    if let Some(reason) = model_unsupported_everywhere(&skipped, &chain, &unsupported) {
        // A wildcard name every harness rejected: no model anyone here
        // serves. Cache the miss so repeats answer 404 without a harness.
        if plan.source.is_wildcard() && harness_rejected_everywhere(&skipped, &chain, &unsupported)
        {
            state.router.catalog().record_negative(
                &plan.model,
                state.router.now(),
                cfg.catalog.negative_cache_ttl_secs,
            );
            tracing::info!(
                model = %plan.model,
                "every harness rejected this wildcard-routed model; refusing it for a while"
            );
            return unknown_model_response(state, caller, client, &ctx.model);
        }
        return match last_unsupported {
            Some(r) => r,
            None => model_unsupported_response(state, caller, client, &ctx.model, &reason),
        };
    }
    // Anthropic refused the request's shape over Claude Code HTTP OAuth and
    // nothing else could serve it: no other target failed only for now, and
    // none that could take the request (an API provider, or another
    // provider's HTTP OAuth account) was skipped by the plan as out of
    // service. An API provider a $0 spend cap pauses is no such target even
    // when the plan skipped it as locked: like a disabled one, no wait
    // brings it back ([`can_run_client_tools`] leaves it out), nor is one
    // that cannot take the request's media ([`media::can_carry`]). A retry
    // would only be refused again: a non-retryable 400. The refusal itself is
    // already recorded, so nothing more is. When the harness was asked too,
    // its answer says what is wrong with the request; an account only a
    // harness serves that was merely locked is then no reason to retry.
    if claude_oauth_transport_refused
        && !other_retryable
        && !(harness_only_locked && harness_answer.is_none())
        && !tool_capable_skips(&cfg, &skipped, &chain)
            .iter()
            .any(|(key, _)| {
                !is_claude_code_account(&cfg, key)
                    && media::can_carry(&cfg, caps, &plan.model, client, key, &media)
            })
    {
        return harness_answer
            .unwrap_or_else(|| oauth_transport_refused_response(client, &ctx.model, client_tools));
    }
    // Client-side tools only an ACP harness candidate was left to refuse:
    // a 400 only when no target that could run them is merely out of
    // service for now (exhausted or locked, skipped by the plan). Then
    // nothing upstream was tried: a 503 like the plan-time no-capacity
    // answer. The ledger names those targets and why; the client text names
    // only the model it asked for, never account ids or other requests'
    // upstream errors. An API provider a $0 spend cap
    // pauses, locked or not, reads as disabled here: it never comes back by
    // waiting, so it never turns the 400 into a 503. A nonzero cap it has
    // merely reached never counts in `never_admitted`: its refusal reads
    // `RetryAt::At` (the cap's rollover; `Unknown` while reservations are
    // in flight), so the request ends in the every-target-failed 503, not
    // in this block.
    // What this request's shape rules out, for the `Retry-After` below.
    let shape = RequestShape {
        client_tools,
        claude_oauth_refused: claude_oauth_transport_refused,
        media,
        caps,
        client,
        model: &plan.model,
    };
    // The Claude Code HTTP OAuth accounts tried here count toward both
    // final 503s below only when none refused the request's shape.
    if !claude_oauth_transport_refused {
        retry.merge(cc_oauth_retry);
    }
    // Every candidate was skipped for its media (or can never be admitted):
    // a 400 unless a target that could take them is merely out of service
    // for now (passed over by the plan), which answers a 503.
    if media_skips > 0 && media_skips + never_admitted == considered {
        if let Some(gap) = media_gap(state, &cfg, client, &plan.model, &media, &skipped, &chain) {
            return media_gap_response(state, caller, client, &ctx.model, &plan.model, gap);
        }
        let what = media_noun(
            &cfg,
            client,
            skipped
                .iter()
                .map(|(k, _)| k.as_str())
                .chain(chain.iter().map(String::as_str)),
            &media,
        );
        record_error(
            state,
            caller,
            ErrorProvenance::Local,
            &plan.model,
            None,
            Some(503),
            "no_capacity",
            &format!("every target that can take this request's {what} is temporarily unavailable"),
        );
        retry.merge(skipped_floor(
            state,
            &cfg,
            &plan.model,
            &plan.skipped_retry,
            &skipped,
            |k, w| {
                shape.may_serve(&cfg, k, w)
                    && (!ctx.endpoint.is_json_passthrough()
                        || target_takes_json_passthrough(&cfg, k))
                    && !chain.iter().any(|c| c == k)
            },
        ));
        return local_capacity_503(
            client,
            Router503::NoCapacity,
            retry.earliest(),
            state.router.now(),
            |until| {
                format!(
                    "no capacity for `{}` with this request's {what}{}: every target that can take \
                 it is exhausted or locked for now",
                    ctx.model,
                    until_suffix(until)
                )
            },
        );
    }
    // No candidate was skipped for its media, but the pool refused each for
    // good: when that is because it is switched off (a $0 spend cap), the
    // same 400 as when the plan passes it over. Any other reason, and a
    // target that could take the media out of service only for now, keep
    // the every-target-failed 503 below.
    if considered > 0
        && media_skips == 0
        && never_admitted == considered
        && let Some(gap @ MediaGap::SwitchedOff(_)) =
            media_gap(state, &cfg, client, &plan.model, &media, &skipped, &chain)
    {
        return media_gap_response(state, caller, client, &ctx.model, &plan.model, gap);
    }
    if tool_skips > 0 && tool_skips + tool_refusals + never_admitted + media_skips == considered {
        let tool_capable_out: Vec<_> = tool_capable_skips(&cfg, &skipped, &chain)
            .into_iter()
            .filter(|(k, _)| media::can_carry(&cfg, caps, &plan.model, client, k, &media))
            .collect();
        if tool_capable_out.is_empty() {
            return client_tools_unsupported_response(state, caller, client, &plan.model);
        }
        record_error(
            state,
            caller,
            ErrorProvenance::Local,
            &plan.model,
            None,
            Some(503),
            "no_capacity",
            &tool_capable_unavailable_message(&tool_capable_out),
        );
        // Only the targets that could run the tools (and those tried), and
        // for a compaction only those that can take it.
        retry.merge(skipped_floor(
            state,
            &cfg,
            &plan.model,
            &plan.skipped_retry,
            &skipped,
            |k, w| {
                tool_capable_out.iter().any(|(key, _)| key == k)
                    && shape.may_serve(&cfg, k, w)
                    && (!ctx.endpoint.is_json_passthrough()
                        || target_takes_json_passthrough(&cfg, k))
            },
        ));
        return local_capacity_503(
            client,
            Router503::NoCapacity,
            retry.earliest(),
            state.router.now(),
            |until| {
                format!(
                    "no capacity for `{}` with client-side `tools`{}: every target that can run \
                 them is exhausted or locked for now",
                    ctx.model,
                    until_suffix(until)
                )
            },
        );
    }
    // Targets skipped by an out-of-credit breaker count as credit failures.
    let mut credit = *engine.credit.lock();
    credit.absorb_pool(state, &cfg, &plan);
    // Every target the failover loop tried was busy (the router's own
    // per-account session cap) and none failed for its own reasons: the
    // router's own `session_limit`, not an upstream failure. Targets never
    // tried (passed over by the plan, or skipped in the loop) only feed the
    // hint below, except an API provider out of credit: that is the
    // upstream's doing, so the request stays `all_targets_failed` and gets
    // the credit 503. Busy mixed with any other failure stays
    // `all_targets_failed` too.
    let all_busy = busy_targets > 0 && busy_targets == attempted && !credit.any();
    // Every target tried declined the compaction before any upstream call
    // (web search ended above): the router's own `compaction_unsupported`.
    // A decline beside any other failure stays `all_targets_failed`. The
    // client answer is the usual every-target-failed 503 either way.
    let all_declined = declined > 0 && declined == attempted && !credit.any();
    // Compaction never reaches a harness, so a pool that declined it is
    // never busy: the two never both hold.
    debug_assert!(!(all_busy && all_declined));
    if all_busy {
        // Each tried target's error is the same busy text: the count says
        // it all.
        record_error(
            state,
            caller,
            ErrorProvenance::Local,
            &plan.model,
            None,
            Some(503),
            "session_limit",
            &format!("every target tried ({busy_targets}) is at its concurrent session limit"),
        );
    } else if all_declined {
        record_error(
            state,
            caller,
            ErrorProvenance::Local,
            &plan.model,
            None,
            Some(503),
            "compaction_unsupported",
            &format!(
                "every target tried ({declined}) declined compaction before any upstream call"
            ),
        );
    } else {
        record_error(
            state,
            caller,
            ErrorProvenance::Upstream,
            &plan.model,
            None,
            Some(503),
            "all_targets_failed",
            &last,
        );
    }
    if credit.any() {
        return credit.response(client, &cfg, &ctx.model, &plan.model, &last);
    }
    // The targets the plan passed over (only those that could run the
    // request's client-side tools, if it has any, once one refused its
    // shape no Claude Code HTTP OAuth account and no account reachable only
    // through a harness, and for a compaction only those that can take it),
    // with those tried: a waiting sticky lead keeps its skip in its tier,
    // but it was tried.
    let tool_capable = client_tools.then(|| tool_capable_skips(&cfg, &skipped, &chain));
    retry.merge(skipped_floor(
        state,
        &cfg,
        &plan.model,
        &plan.skipped_retry,
        &skipped,
        |k, w| {
            shape.may_serve(&cfg, k, w)
                && (!ctx.endpoint.is_json_passthrough() || target_takes_json_passthrough(&cfg, k))
                && match &tool_capable {
                    Some(out) => out.iter().any(|(key, _)| key == k),
                    None => !chain.iter().any(|c| c == k),
                }
        },
    ));
    let now = state.router.now();
    let earliest = final_retry_at(retry.earliest(), all_busy, now);
    // The client text names only the model it asked for, never an account,
    // provider or canonical model: the last error it may carry goes through
    // [`client_last_error`].
    if all_busy || all_declined {
        // The router's own busy and compaction answers keep their hint
        // (the busy floor at least) and are never told not to retry.
        let message = if all_busy {
            format!(
                "every target for `{}` is at its concurrent session limit; retry shortly",
                ctx.model
            )
        } else {
            format!(
                "every target failed; last error: {}",
                client_last_error(&cfg, &ctx.model, &plan.model, &last)
            )
        };
        let why = if all_busy {
            Router503::SessionLimit
        } else {
            Router503::CompactionUnsupported
        };
        let mut resp = router_503(client, "overloaded_error", why, &message);
        local_retry_after(&mut resp, earliest, now);
        return resp;
    }
    local_capacity_503(
        client,
        Router503::AllTargetsFailed,
        earliest,
        now,
        |until| match until {
            // A dry pool's text names only the model asked for and the time:
            // never the last error, which can name a provider or an account
            // (the ledger row keeps it).
            Some(t) => format!(
                "no capacity for `{}` until {t}: every target failed",
                ctx.model
            ),
            None => format!(
                "every target failed; last error: {}",
                client_last_error(&cfg, &ctx.model, &plan.model, &last)
            ),
        },
    )
}

/// Error ledger kind of the request-wide first-output deadline's `504`.
pub const FIRST_OUTPUT_TIMEOUT: &str = "first_output_timeout";

/// The request-wide first-output deadline passed with nothing sent: a
/// retryable `504` in the client's dialect. The message names only the
/// model the client asked for, never an account, provider or upstream text;
/// no `Retry-After` (another target may serve now) and no
/// `x-should-retry: false` (SDKs retry a 504). The ledger row keeps the last
/// attempt's text.
#[allow(clippy::too_many_arguments)]
pub(crate) fn first_output_timeout_response(
    state: &ProxyState,
    caller: ErrorCaller,
    client: ApiDialect,
    client_model: &str,
    route_model: &str,
    deadline_secs: u64,
    elapsed: std::time::Duration,
    attempts: usize,
    last_target: Option<&str>,
    last: &str,
) -> Response {
    tracing::warn!(
        model = %route_model,
        elapsed_ms = elapsed.as_millis() as u64,
        attempts,
        last_target = last_target.unwrap_or("-"),
        deadline_secs,
        "no first output before the request deadline; answering 504"
    );
    record_error(
        state,
        caller,
        ErrorProvenance::Upstream,
        route_model,
        None,
        Some(504),
        FIRST_OUTPUT_TIMEOUT,
        last,
    );
    error_response(
        client,
        StatusCode::GATEWAY_TIMEOUT,
        "timeout_error",
        &format!("no output for `{client_model}` within {deadline_secs}s; retry"),
    )
}

/// What stands in for a name cut out of a client message.
const REDACTED_NAME: &str = "[redacted]";

/// [`REDACTED_NAME`] in backticks, for a backtick-quoted name.
const REDACTED_QUOTED: &str = "`[redacted]`";

/// How a provider's own credit failover message
/// ([`KeyCredit::finish`]) starts once its id is cut.
const REDACTED_PROVIDER: &str = "provider `[redacted]` ";

/// The longest email address there is (RFC 5321): the scan for one never
/// reads further, so a long run of `.`, `+` or `@` stays linear.
const MAX_EMAIL_LEN: usize = 254;

/// The longest backtick-quoted span checked against the configured names.
const MAX_QUOTED_NAME_LEN: usize = 256;

/// The longest model name (in bytes) the client asks for that a client
/// message keeps as written ([`requested_len`]): a longer one is read like
/// any other text, so looking for it at each position reads a bounded span.
const MAX_KEPT_MODEL_LEN: usize = 256;

/// Base-URL path segments that name no one (an API version, a dialect, an
/// endpoint): a configured base-URL path made only of these is not a name.
const GENERIC_PATH_SEGMENTS: &[&str] = &[
    "v1",
    "v1beta",
    "v1alpha",
    "v2",
    "v3",
    "v4",
    "api",
    "apis",
    "openai",
    "anthropic",
    "beta",
    "compat",
    "compatible",
    "compatible-mode",
    "chat",
    "completions",
    "responses",
    "messages",
    "models",
    "gemini",
    "google",
    "inference",
];

/// Prefixes of upstream account, project, user and request ids: one
/// followed by at least [`MIN_UPSTREAM_ID_LEN`] letters and digits is an id.
const UPSTREAM_ID_PREFIXES: &[&str] = &["org-", "proj_", "user_", "req_"];

/// See [`UPSTREAM_ID_PREFIXES`].
const MIN_UPSTREAM_ID_LEN: usize = 16;

/// Prefixes of numeric upstream project ids (Google's). After `projects/`
/// a Google Cloud project's string id ([`gcp_project_id_len`]) is one too.
const NUMERIC_ID_PREFIXES: &[&str] = &["project_number:", "projects/"];

/// The fewest digits after `project ` that make a project number: shorter
/// counts (`project 2`) are prose.
const MIN_PROJECT_NUMBER_LEN: usize = 6;

/// The shortest and longest Google Cloud project string id.
const GCP_PROJECT_ID_LEN: std::ops::RangeInclusive<usize> = 6..=30;

/// Local directories an absolute path in a harness's error text starts in.
const LOCAL_PATH_PREFIXES: &[&str] = &[
    "/home/",
    "/Users/",
    "/root/",
    "/tmp/",
    "/var/",
    "/private/",
    "/Volumes/",
];

/// The last error as the client reads it at the end of an every-target-
/// failed `503`: the upstream's own message out of its JSON envelope
/// ([`extract_error_message`]), credentials redacted
/// ([`redact_credentials_around`]), and every name or id that tells which
/// target failed cut out ([`redact_target_names`]). The model the client
/// asked for (`requested`) is kept in both passes where it stands whole
/// and nothing longer covers it: the client sent it. The error log keeps
/// the text whole.
pub(crate) fn client_last_error(
    cfg: &RouterConfig,
    requested: &str,
    canonical: &str,
    last: &str,
) -> String {
    let message = redact_credentials_around(&extract_error_message(last), requested);
    redact_target_names(cfg, requested, canonical, &message)
}

/// [`redact_credentials`](crate::pool::redact_credentials) over `text`,
/// in one run, with the client's own model left alone:
/// - a word that is `requested`, both trimmed of the characters at their
///   ends that are no name character ([`trim_to_name_chars`]), ASCII case
///   aside ([`keeps_requested`]), is never redacted (it still starts a
///   `Bearer`-style pair). A name glued to the model (`<model>-Основной`)
///   is part of the word, so the word is not the model;
/// - every other word is judged as a key with each whole occurrence of
///   `requested` ([`requested_len`]) read as one `-`
///   ([`without_requested`]).
///
/// So a long dated model id, alone or as `model=<id>`, is no key, while a
/// key, a `Bearer` token or a `key=` value that merely holds the model is
/// still cut whole.
fn redact_credentials_around(text: &str, requested: &str) -> String {
    let own = Some(trim_to_name_chars(requested)).filter(|own| keeps_requested(own));
    redact_credentials_keeping(
        text,
        |word| own.is_some_and(|own| trim_to_name_chars(word).eq_ignore_ascii_case(own)),
        |word| without_requested(word, requested),
    )
}

/// `s` without the characters at its ends that are no name character
/// ([`name_char`]): the punctuation around a word.
fn trim_to_name_chars(s: &str) -> &str {
    s.trim_matches(|c: char| !name_char(c))
}

/// `word` with each whole occurrence of `requested` ([`requested_len`],
/// the word's edges counting as word starts and ends) read as one `-`: a
/// key character that is neither a letter nor a digit, so what is left is
/// judged as if the model were not there.
fn without_requested<'w>(word: &'w str, requested: &str) -> std::borrow::Cow<'w, str> {
    let mut out: Option<String> = None;
    let mut kept_to = 0;
    let mut i = 0;
    let mut prev: Option<char> = None;
    while let Some(c) = word[i..].chars().next() {
        let word_start = prev.is_none_or(|p| !name_char(p));
        if let Some(len) = requested_len(&word[i..], word_start, requested) {
            let out = out.get_or_insert_with(|| String::with_capacity(word.len()));
            out.push_str(&word[kept_to..i]);
            out.push('-');
            i += len;
            kept_to = i;
            prev = word[..i].chars().next_back();
            continue;
        }
        i += c.len_utf8();
        prev = Some(c);
    }
    match out {
        Some(mut out) => {
            out.push_str(&word[kept_to..]);
            std::borrow::Cow::Owned(out)
        }
        None => std::borrow::Cow::Borrowed(word),
    }
}

/// The byte length of `requested` when `rest` starts with it whole
/// ([`whole_from`]; `word_start`: no name character right before `rest`),
/// ASCII case aside; never for one shorter than two characters or longer
/// than [`MAX_KEPT_MODEL_LEN`] bytes ([`keeps_requested`]).
fn requested_len(rest: &str, word_start: bool, requested: &str) -> Option<usize> {
    (keeps_requested(requested) && whole_from(rest, word_start, requested))
        .then_some(requested.len())
}

/// Whether a client message may keep `requested` as written: two
/// characters or more (one would keep every such word), at most
/// [`MAX_KEPT_MODEL_LEN`] bytes.
fn keeps_requested(requested: &str) -> bool {
    requested.chars().nth(1).is_some() && requested.len() <= MAX_KEPT_MODEL_LEN
}

/// Whether `rest` starts with `name`, ASCII case aside, and whole: no name
/// character ([`name_char`]) touches it on a side where `name` itself
/// starts or ends with one. `word_start`: no name character comes right
/// before `rest` (worked out once per position, not once per name).
fn whole_from(rest: &str, word_start: bool, name: &str) -> bool {
    starts_with_ignore_case(rest, name)
        && (word_start || !name.starts_with(name_char))
        && (!name.ends_with(name_char)
            || rest[name.len()..]
                .chars()
                .next()
                .is_none_or(|c| !name_char(c)))
}

/// The last error as the out-of-credit `503` shows it: as
/// [`client_last_error`], a leading ``provider `[redacted]` `` (a provider's
/// own credit message) read as "a provider", then cut to
/// [`CREDIT_WARNING_MAX_CHARS`](crate::pool::CREDIT_WARNING_MAX_CHARS)
/// characters ([`cut_credit_message`]). Redacted before the cut, so the
/// cut never leaves part of a name or credential behind.
fn credit_last_error(cfg: &RouterConfig, requested: &str, canonical: &str, last: &str) -> String {
    let shown = client_last_error(cfg, requested, canonical, last);
    let shown = match shown.strip_prefix(REDACTED_PROVIDER) {
        Some(rest) => format!("a provider {rest}"),
        None => shown,
    };
    cut_credit_message(&shown)
}

/// `text` with every name and id that tells which target failed replaced
/// by [`REDACTED_NAME`] ([`redact_names`] says where they match):
/// - any `acct:` or `api:` target key, email address, upstream id
///   ([`UPSTREAM_ID_PREFIXES`], [`NUMERIC_ID_PREFIXES`]) and absolute local
///   path ([`LOCAL_PATH_PREFIXES`]);
/// - each name the config holds ([`target_names`]), plus `canonical`, the
///   request's own model id.
///
/// `requested`, the model the client asked for, is no name here, whatever
/// else it is spelled like: the client sent it. Wherever it stands whole,
/// it is kept as written unless a cut as long or longer starts at the same
/// place, or one starting inside it runs past it ([`redact_names`]).
fn redact_target_names(cfg: &RouterConfig, requested: &str, canonical: &str, text: &str) -> String {
    let names = target_names(cfg, requested, canonical);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    redact_names(text, &names, requested)
}

/// The names [`redact_target_names`] cuts: every account's id and label;
/// every API provider's id, name and upstream model ids; every route's
/// canonical model id and its tiers' harness model ids; `canonical`; the
/// host of every API provider's base URL and of the quota pollers'
/// Anthropic, OpenAI and Grok base URLs, and the path of each such base URL that
/// holds a segment not in [`GENERIC_PATH_SEGMENTS`]. Trimmed, never empty,
/// never `requested` (ASCII case aside), each once, the longest first (so a
/// name never leaves part of a longer one).
fn target_names(cfg: &RouterConfig, requested: &str, canonical: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for a in &cfg.accounts {
        names.extend([a.id.clone(), a.label.clone()]);
    }
    let mut base_urls: Vec<&str> = vec![
        cfg.pollers.anthropic_base_url.as_str(),
        cfg.pollers.openai_base_url.as_str(),
        cfg.pollers.grok_base_url.as_str(),
    ];
    for p in &cfg.api_providers {
        names.extend([p.id.clone(), p.name.clone()]);
        names.extend(p.model_aliases.values().cloned());
        base_urls.push(&p.base_url);
    }
    for m in &cfg.models {
        names.push(m.model.clone());
        for t in &m.tiers {
            if let TierTarget::SubscriptionPool {
                harness_model: Some(h),
                ..
            } = &t.target
            {
                names.push(h.clone());
            }
        }
    }
    names.push(canonical.to_string());
    for url in base_urls.iter().filter_map(|u| url::Url::parse(u).ok()) {
        if let Some(host) = url.host_str() {
            names.push(host.to_string());
        }
        let path = url.path().trim_end_matches('/');
        let named = path.split('/').any(|seg| {
            !seg.is_empty()
                && !GENERIC_PATH_SEGMENTS
                    .iter()
                    .any(|g| g.eq_ignore_ascii_case(seg))
        });
        if named {
            names.push(path.to_string());
        }
    }
    let mut names: Vec<String> = names
        .into_iter()
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case(requested))
        .collect();
    names.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    names.dedup();
    names
}

/// A character inside a name: a name matches only where none is next to it.
fn name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '-' || c == '_'
}

/// Whether `s` starts with `prefix`, ASCII case aside.
fn starts_with_ignore_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// The core of [`redact_target_names`], over `names` sorted longest first.
/// One left-to-right pass, linear in `text` (each rule reads a bounded
/// span or consumes what it reads):
/// - a backtick-quoted span that is exactly one of `names`, of any length,
///   becomes `` `[redacted]` `` (the router's own texts quote ids so);
/// - at a word start (no name character before it, [`name_char`]): a
///   target key ([`target_key_len`]), an email address ([`email_len`]), an
///   upstream id ([`upstream_id_len`]), a Google project id after
///   `project `, `project #` or `project=` ([`project_id_len`]) or a local
///   path ([`local_path_len`]);
/// - anywhere else in prose, a name of two characters or more, matched
///   whole ([`ProseNames`]). A one-character name is cut only when quoted:
///   in prose it would cut every such word;
/// - `requested` standing whole is kept as written, unless a cut starting
///   at the same place is as long or longer, or a cut starting inside it
///   runs past its end ([`CutReach`]): then it is read like any other text.
fn redact_names(text: &str, names: &[&str], requested: &str) -> String {
    let prose = ProseNames::new(names);
    let mut reach = CutReach::default();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut prev: Option<char> = None;
    while let Some(c) = text[i..].chars().next() {
        let word_start = prev.is_none_or(|p| !name_char(p));
        let rest = &text[i..];
        let cut = cut_at(&text[..i], rest, word_start, names, &prose);
        let kept = requested_len(rest, word_start, requested)
            .filter(|&kept| cut.is_none_or(|(len, _)| kept > len))
            .filter(|&kept| !reach.runs_past(text, i, i + kept, names, &prose));
        let hit = match (kept, cut) {
            (Some(kept), _) => Some((kept, None)),
            (None, cut) => cut.map(|(len, with)| (len, Some(with))),
        };
        if let Some((len, with)) = hit {
            out.push_str(with.unwrap_or(&text[i..i + len]));
            i += len;
            prev = text[..i].chars().next_back();
            continue;
        }
        out.push(c);
        i += c.len_utf8();
        prev = Some(c);
    }
    out
}

/// The cut [`redact_names`] makes at the start of `rest` (after `before`;
/// `word_start`: no name character ends `before`), whatever the requested
/// model: its length and what stands in for it.
fn cut_at(
    before: &str,
    rest: &str,
    word_start: bool,
    names: &[&str],
    prose: &ProseNames,
) -> Option<(usize, &'static str)> {
    if let Some(len) = quoted_name_len(rest, names) {
        return Some((len, REDACTED_QUOTED));
    }
    let shaped = if word_start {
        target_key_len(rest)
            .or_else(|| email_len(rest))
            .or_else(|| upstream_id_len(rest))
            .or_else(|| project_id_len(before, rest))
            .or_else(|| local_path_len(rest))
    } else {
        None
    };
    shaped
        .or_else(|| prose.len_at(rest, word_start))
        .map(|len| (len, REDACTED_NAME))
}

/// The names [`redact_names`] cuts in prose (two characters or more), by
/// their first byte, ASCII case aside: at each position only the names
/// that start with its byte are tried, in the order given (longest first),
/// and none inside a word, where every name that could match starts with a
/// name character ([`whole_from`] needs a word start for those).
struct ProseNames<'n> {
    by_first: Vec<Vec<&'n str>>,
}

impl<'n> ProseNames<'n> {
    fn new(names: &[&'n str]) -> Self {
        let mut by_first = vec![Vec::new(); 256];
        for n in names.iter().copied().filter(|n| n.chars().nth(1).is_some()) {
            by_first[usize::from(n.as_bytes()[0].to_ascii_lowercase())].push(n);
        }
        Self { by_first }
    }

    /// The length of the first name `rest` starts with whole
    /// ([`whole_from`]), if any.
    fn len_at(&self, rest: &str, word_start: bool) -> Option<usize> {
        // A name `rest` starts with (ASCII case aside) starts with the same
        // character, so inside a word it starts with a name character too.
        if !word_start && rest.starts_with(name_char) {
            return None;
        }
        let first = *rest.as_bytes().first()?;
        self.by_first[usize::from(first.to_ascii_lowercase())]
            .iter()
            .find(|n| whole_from(rest, word_start, n))
            .map(|n| n.len())
    }
}

/// Where the cuts ([`cut_at`]) that start strictly inside a span of
/// [`redact_names`]' text end, for spans that only move right and are all
/// one length (the requested model's): a sliding-window maximum, so each
/// position's cut is worked out once however many spans overlap it.
#[derive(Default)]
struct CutReach {
    /// `(start, end)` of the cuts read so far that may still be the
    /// farthest-reaching one of a later span, ends decreasing.
    ends: std::collections::VecDeque<(usize, usize)>,
    /// The first position not read yet.
    next: usize,
}

impl CutReach {
    /// Whether a cut starting inside `start..end` (not at `start`) ends
    /// past `end`. `start` never goes back from one call to the next, and
    /// `end - start` stays the same.
    fn runs_past(
        &mut self,
        text: &str,
        start: usize,
        end: usize,
        names: &[&str],
        prose: &ProseNames,
    ) -> bool {
        self.next = self.next.max(start + 1);
        while self.next < end {
            let at = self.next;
            self.next += 1;
            if !text.is_char_boundary(at) {
                continue;
            }
            let word_start = text[..at].chars().next_back().is_none_or(|p| !name_char(p));
            if let Some((len, _)) = cut_at(&text[..at], &text[at..], word_start, names, prose) {
                while self.ends.back().is_some_and(|&(_, e)| e <= at + len) {
                    self.ends.pop_back();
                }
                self.ends.push_back((at, at + len));
            }
        }
        while self.ends.front().is_some_and(|&(s, _)| s <= start) {
            self.ends.pop_front();
        }
        self.ends.front().is_some_and(|&(_, e)| e > end)
    }
}

/// The length of the backtick-quoted span `s` starts with (backticks
/// included) when what it quotes is exactly one of `names`, ASCII case
/// aside. Only [`MAX_QUOTED_NAME_LEN`] bytes are read.
fn quoted_name_len(s: &str, names: &[&str]) -> Option<usize> {
    let inner = s.strip_prefix('`')?;
    let close = inner
        .char_indices()
        .take_while(|(at, _)| *at <= MAX_QUOTED_NAME_LEN)
        .find(|(_, c)| *c == '`')?
        .0;
    let quoted = &inner[..close];
    names
        .iter()
        .any(|n| n.eq_ignore_ascii_case(quoted))
        .then_some(close + 2)
}

/// The length of the `acct:` or `api:` target key `s` starts with (its
/// id, model and the like after the prefix), if it starts with one.
fn target_key_len(s: &str) -> Option<usize> {
    let prefix = ["acct:", "api:"]
        .into_iter()
        .find(|p| starts_with_ignore_case(s, p))?;
    let after = &s[prefix.len()..];
    let end = after
        .find(|c: char| !(name_char(c) || matches!(c, ':' | '.' | '/' | '@')))
        .unwrap_or(after.len());
    let key = after[..end].trim_end_matches(['.', ':', '/']);
    (!key.is_empty()).then_some(prefix.len() + key.len())
}

/// The length of the email address `s` starts with, if it starts with one.
/// Reads at most [`MAX_EMAIL_LEN`] bytes (plus one, to see where it ends).
fn email_len(s: &str) -> Option<usize> {
    if !s.starts_with(name_char) {
        return None;
    }
    let end = s
        .char_indices()
        .take_while(|(at, _)| *at <= MAX_EMAIL_LEN)
        .find(|(_, c)| !(name_char(*c) || matches!(c, '.' | '+' | '@')))
        .map_or(s.len(), |(at, _)| at);
    if end > MAX_EMAIL_LEN {
        return None;
    }
    let word = s[..end].trim_end_matches('.');
    let (local, domain) = word.split_once('@')?;
    let ok = !local.is_empty()
        && !domain.contains('@')
        && domain.split('.').count() >= 2
        && domain.split('.').all(|part| !part.is_empty());
    ok.then_some(word.len())
}

/// The length of the upstream id `s` starts with, if it starts with one:
/// an [`UPSTREAM_ID_PREFIXES`] prefix and at least [`MIN_UPSTREAM_ID_LEN`]
/// letters and digits (and the name characters that run on after them), or
/// a [`NUMERIC_ID_PREFIXES`] prefix and digits. ASCII case aside.
fn upstream_id_len(s: &str) -> Option<usize> {
    if let Some(p) = UPSTREAM_ID_PREFIXES
        .iter()
        .find(|p| starts_with_ignore_case(s, p))
    {
        let after = &s[p.len()..];
        let alnum = after
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(after.len());
        if alnum >= MIN_UPSTREAM_ID_LEN {
            let tail = after[alnum..]
                .find(|c: char| !name_char(c))
                .unwrap_or(after.len() - alnum);
            return Some(p.len() + alnum + tail);
        }
        return None;
    }
    let p = NUMERIC_ID_PREFIXES
        .iter()
        .find(|p| starts_with_ignore_case(s, p))?;
    let after = &s[p.len()..];
    let digits = after
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(after.len());
    if digits > 0 {
        return Some(p.len() + digits);
    }
    if *p != "projects/" {
        return None;
    }
    gcp_project_id_len(after).map(|len| p.len() + len)
}

/// The length of the Google project id `rest` starts with, when what comes
/// right before it (`before`) is `project ` or `project #` (then at least
/// [`MIN_PROJECT_NUMBER_LEN`] digits) or `project=` (then any digits), or
/// any of them then a string id ([`gcp_project_id_len`]), that word
/// standing alone (no name character before it: `myproject=1` is no
/// match). ASCII case aside; the id must end where a name character
/// ([`name_char`]) does not follow.
fn project_id_len(before: &str, rest: &str) -> Option<usize> {
    let after = |p: &str| {
        ends_with_ignore_case(before, p)
            && before[..before.len() - p.len()]
                .chars()
                .next_back()
                .is_none_or(|c| !name_char(c))
    };
    let min_digits = if after("project=") {
        1
    } else if after("project ") || after("project #") {
        MIN_PROJECT_NUMBER_LEN
    } else {
        return None;
    };
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let ends = rest[digits..].chars().next().is_none_or(|c| !name_char(c));
    if digits >= min_digits && ends {
        return Some(digits);
    }
    gcp_project_id_len(rest)
}

/// The length of the Google Cloud project string id `s` starts with, if it
/// starts with one: [`GCP_PROJECT_ID_LEN`] lowercase ASCII letters, digits
/// and `-`, the first a letter, with a digit or `-` among them (so a plain
/// word is none), and no name character ([`name_char`]) right after.
/// Reads at most one byte past the longest.
fn gcp_project_id_len(s: &str) -> Option<usize> {
    let id_char = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-';
    let len = s
        .bytes()
        .take(GCP_PROJECT_ID_LEN.end() + 1)
        .take_while(id_char)
        .count();
    let id = &s.as_bytes()[..len];
    let ok = GCP_PROJECT_ID_LEN.contains(&len)
        && id[0].is_ascii_lowercase()
        && id.iter().any(|b| b.is_ascii_digit() || *b == b'-')
        && s[len..].chars().next().is_none_or(|c| !name_char(c));
    ok.then_some(len)
}

/// Whether `s` ends with `suffix`, ASCII case aside.
fn ends_with_ignore_case(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.is_char_boundary(s.len() - suffix.len())
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

/// The length of the absolute local path `s` starts with
/// ([`LOCAL_PATH_PREFIXES`]), up to whitespace, a quote or a bracket, less
/// a trailing `.` or `:`.
fn local_path_len(s: &str) -> Option<usize> {
    LOCAL_PATH_PREFIXES
        .iter()
        .find(|p| starts_with_ignore_case(s, p))?;
    let end = s
        .find(|c: char| c.is_whitespace() || "`'\"()[]{}<>,;".contains(c))
        .unwrap_or(s.len());
    Some(s[..end].trim_end_matches(['.', ':']).len())
}

/// The retry time of the every-target-failed 503. A target that may serve
/// now or at an unknown time (one exhausted with no known reset, say) drops
/// the hint, and so does a time already past (a passed-over lock that ran
/// out during the request), but never on an all-busy 503: a client told
/// nothing retries the busy pool at once, so it gets the busy floor.
fn final_retry_at(
    earliest: Option<DateTime<Utc>>,
    all_busy: bool,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    earliest
        .filter(|t| *t > now)
        .or_else(|| all_busy.then(|| now + ChronoDuration::seconds(BUSY_RETRY_FLOOR_SECS)))
}

/// Message for an empty completion log line. Only an HTTP `upstream` body
/// that did not decode as the API is a "non-API 2xx response"; harness
/// streams and decoded bodies are empty completions.
fn empty_log_label(decoded: bool, from: &str) -> &'static str {
    if from == "upstream" && !decoded {
        "non-API 2xx response"
    } else {
        "empty completion"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::start_of_day;

    fn drained_with(error: Option<ErrorKind>) -> Drained {
        let mut assembled = dialect::Assembled::default();
        assembled.push(&StreamEvent::TextDelta {
            text: "half".into(),
        });
        match error {
            Some(kind) => assembled.push(&StreamEvent::Error {
                kind,
                message: "boom".into(),
            }),
            None => assembled.push(&StreamEvent::Stop {
                reason: "end_turn".into(),
            }),
        }
        Drained::Done {
            assembled: Box::new(assembled),
            lossless: None,
        }
    }

    #[test]
    fn only_retryable_drained_failures_fail_over() {
        let (kind, code, msg) = drained_failover(&Drained::Truncated).unwrap();
        assert_eq!(
            (kind, code, msg.as_str()),
            (
                ErrorKind::Transient,
                "truncated_stream",
                TRUNCATED_STREAM_MSG
            )
        );
        for kind in [
            ErrorKind::QuotaExhausted,
            ErrorKind::Transient,
            ErrorKind::Auth,
            ErrorKind::CreditReservation,
            ErrorKind::CreditExhausted,
        ] {
            assert_eq!(
                drained_failover(&drained_with(Some(kind))),
                Some((kind, "mid_stream_error", "boom".to_string())),
                "{kind:?}"
            );
        }
        for kind in [
            ErrorKind::Invalid,
            ErrorKind::Other,
            ErrorKind::CallerStalled,
        ] {
            assert_eq!(
                drained_failover(&drained_with(Some(kind))),
                None,
                "{kind:?}"
            );
        }
        assert_eq!(drained_failover(&drained_with(None)), None);
        assert_eq!(drained_failover(&Drained::TooLarge(1)), None);
    }

    #[test]
    fn tool_capable_skips_filter_dedupe_and_the_detail_caps_the_list() {
        let cfg = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "o1"
            provider = "claude_code"
            http_oauth_enabled = true
            [[accounts]]
            id = "o2"
            provider = "claude_code"
            http_oauth_enabled = true
            [[accounts]]
            id = "o3"
            provider = "claude_code"
            http_oauth_enabled = true
            [[accounts]]
            id = "o4"
            provider = "claude_code"
            http_oauth_enabled = true
            [[accounts]]
            id = "o5"
            provider = "claude_code"
            http_oauth_enabled = true
            [[accounts]]
            id = "o6"
            provider = "claude_code"
            http_oauth_enabled = true
            [[accounts]]
            id = "acp"
            provider = "claude_code"
            "#,
        )
        .unwrap();
        let s = |k: &str, w: &str| (k.to_string(), w.to_string());
        let skipped = vec![
            s("acct:o1", "LOCKED:Transient:429"),
            // ACP-only: cannot run client tools, whatever its state.
            s("acct:acp", "LOCKED:Hard:quota"),
            s("acct:o2", DISABLED),
            s("acct:o3", &format!("{MODEL_UNSUPPORTED}:not on plan")),
            s("acct:o4", "EXHAUSTED:five_hour"),
            // The same account skipped again in a later tier.
            s("acct:o1", "LOCKED:Transient:429"),
            // Planned anyway (a sticky account waiting out a short lock).
            s("acct:o6", "LOCKED:Transient:529"),
            s("acct:o5", "LOCKED:Hard:quota"),
            s("api:an", "LOCKED:Transient:overloaded"),
            s("api:ghost", UNKNOWN_TARGET),
        ];
        let chain = vec!["acct:o6".to_string(), "acct:acp".to_string()];
        let out = tool_capable_skips(&cfg, &skipped, &chain);
        let keys: Vec<&str> = out.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["acct:o1", "acct:o4", "acct:o5", "api:an"]);
        assert_eq!(
            tool_capable_unavailable_message(&out),
            "every target that can run client-side `tools` is temporarily unavailable: \
             acct:o1 (LOCKED:Transient:429), acct:o4 (EXHAUSTED:five_hour), \
             acct:o5 (LOCKED:Hard:quota), 1 more"
        );
        // Exactly the cap: no "more" suffix.
        assert!(!tool_capable_unavailable_message(&out[..3]).contains("more"));
    }

    #[test]
    fn harness_failures_lock_the_pair_on_wildcards_and_unlisted_owner_tiers() {
        let cfg = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "cc-1"
            provider = "claude_code"
            [[accounts]]
            id = "ag-1"
            provider = "antigravity"
            [[accounts]]
            id = "ag-off"
            provider = "antigravity"
            enabled = false
            "#,
        )
        .unwrap();
        let scoped = |source: &RouteSource, p| harness_failure_scoped_to_model(&cfg, source, p);
        let discovered = |kind, sources: &[&str]| RouteSource::Discovered {
            source_kind: kind,
            sources: sources.iter().map(|s| s.to_string()).collect(),
        };
        // Antigravity listed a `claude-*` id; Claude Code leads on a guess.
        let ag = discovered(DiscoveredSourceKind::Subscription, &["ag-1"]);
        assert!(scoped(&ag, SubscriptionProvider::ClaudeCode));
        assert!(!scoped(&ag, SubscriptionProvider::Antigravity));
        // A disabled discovering account still marks its provider as listed.
        let off = discovered(DiscoveredSourceKind::Subscription, &["ag-off"]);
        assert!(!scoped(&off, SubscriptionProvider::Antigravity));
        // Owner listed it too: the whole account, as before.
        let both = discovered(DiscoveredSourceKind::Subscription, &["ag-1", "cc-1"]);
        assert!(!scoped(&both, SubscriptionProvider::ClaudeCode));
        assert!(!scoped(&both, SubscriptionProvider::Antigravity));
        // Wildcards always scope; explicit and API-discovered routes never do.
        let wild = RouteSource::Wildcard {
            pattern: "claude-*".into(),
            builtin: true,
        };
        assert!(scoped(&wild, SubscriptionProvider::ClaudeCode));
        assert!(!scoped(
            &RouteSource::Explicit,
            SubscriptionProvider::ClaudeCode
        ));
        let api = discovered(DiscoveredSourceKind::ApiProvider, &["paid"]);
        assert!(!scoped(&api, SubscriptionProvider::ClaudeCode));
    }

    #[test]
    fn empty_log_label_names_non_api_bodies_only_for_upstream() {
        assert_eq!(empty_log_label(false, "upstream"), "non-API 2xx response");
        assert_eq!(empty_log_label(true, "upstream"), "empty completion");
        assert_eq!(empty_log_label(false, "harness"), "empty completion");
        assert_eq!(empty_log_label(true, "harness"), "empty completion");
    }

    fn provider(dialect: &str, transforms: Value) -> ApiProviderConfig {
        serde_json::from_value(json!({
            "id": "p", "dialect": dialect, "base_url": "http://upstream.invalid",
            "transforms": transforms
        }))
        .unwrap()
    }

    #[test]
    fn search_url_only_on_openai_responses_providers() {
        let url = |d: &str, e: Endpoint| api_url(&provider(d, json!({})), e, "m", false);
        assert_eq!(
            url("openai_responses", Endpoint::Search).as_deref(),
            Some("http://upstream.invalid/alpha/search")
        );
        assert_eq!(
            url("openai_responses", Endpoint::Compact).as_deref(),
            Some("http://upstream.invalid/responses/compact")
        );
        for d in ["openai_chat", "anthropic_messages", "gemini_native"] {
            assert_eq!(url(d, Endpoint::Search), None, "{d}");
            assert_eq!(url(d, Endpoint::Compact), None, "{d}");
        }
    }

    #[test]
    fn search_failures_classify_by_status_and_body() {
        use SearchFailure::*;
        let m = "gpt-7.1-codex";
        let c = |kind, status: u16, body: &str, account| {
            SearchFailure::classify(kind, StatusCode::from_u16(status).ok(), body, m, m, account)
        };
        let plain = r#"{"error":{"message":"nope"}}"#;
        assert_eq!(c(ErrorKind::Auth, 401, plain, true), Auth);
        assert_eq!(c(ErrorKind::Auth, 403, plain, false), Auth);
        // 402: an entitlement refusal on a subscription, credit on an API.
        assert_eq!(c(ErrorKind::CreditExhausted, 402, plain, true), Auth);
        assert_eq!(
            c(ErrorKind::CreditExhausted, 402, plain, false),
            Unavailable
        );
        let refusal = format!(
            r#"{{"detail":"The '{m}' model is not supported when using Codex with a ChatGPT account."}}"#
        );
        assert_eq!(c(ErrorKind::Invalid, 400, &refusal, true), Refused);
        let not_found = format!(
            r#"{{"error":{{"code":"model_not_found","message":"The model `{m}` does not exist"}}}}"#
        );
        assert_eq!(c(ErrorKind::Invalid, 404, &not_found, true), Refused);
        assert_eq!(
            c(ErrorKind::Invalid, 404, r#"{"detail":"Not Found"}"#, true),
            NoEndpoint
        );
        assert_eq!(c(ErrorKind::Invalid, 405, "", false), NoEndpoint);
        // A 501 classifies as a server error first: still no endpoint.
        assert_eq!(c(ErrorKind::Transient, 501, "", false), NoEndpoint);
        for status in [400, 413, 415, 422] {
            assert_eq!(
                c(ErrorKind::Invalid, status, plain, false),
                BadRequest,
                "{status}"
            );
        }
        assert_eq!(c(ErrorKind::Invalid, 409, plain, false), Refused);
        // An in-body error with no status reads like a 400.
        assert_eq!(
            SearchFailure::classify(ErrorKind::Invalid, None, plain, m, m, false),
            BadRequest
        );
        for kind in [
            ErrorKind::QuotaExhausted,
            ErrorKind::Transient,
            ErrorKind::CreditReservation,
            ErrorKind::Other,
        ] {
            assert_eq!(c(kind, 429, plain, true), Unavailable, "{kind:?}");
        }
        assert_eq!(
            SearchFailure::classify(ErrorKind::Transient, None, "timeout", m, m, true),
            Unavailable
        );
    }

    #[tokio::test]
    async fn search_status_guard_rewrites_only_401_402_and_429() {
        let upstream = |status: u16| {
            let mut r = error_response(
                ApiDialect::OpenaiResponses,
                StatusCode::from_u16(status).unwrap(),
                "rate_limit_error",
                "upstream-secret",
            );
            r.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("9"));
            r.headers_mut().insert(
                header::HeaderName::from_static("retry-after-ms"),
                HeaderValue::from_static("8500"),
            );
            r
        };
        for (from, to, kind) in [
            (401, 502, "api_error"),
            (402, 502, "api_error"),
            (429, 503, "overloaded_error"),
        ] {
            let r = search_status_guard(upstream(from), "astra");
            assert_eq!(r.status().as_u16(), to, "{from}");
            let keeps_retry = to == 503;
            assert_eq!(r.headers().contains_key(header::RETRY_AFTER), keeps_retry);
            assert_eq!(r.headers().contains_key("retry-after-ms"), keeps_retry);
            // The rewritten 503 is the router's own answer; a 502 names none.
            assert_eq!(
                r.headers()
                    .get(ROUTER_ERROR_HEADER)
                    .map(|v| v.to_str().unwrap()),
                keeps_retry.then_some("all_targets_failed"),
                "{from}"
            );
            let v = body_json(r).await;
            assert_eq!(v["error"]["type"], kind, "{v}");
            assert_eq!(
                v["error"]["message"],
                "web search for model `astra` failed upstream"
            );
        }
        for status in [200, 400, 403, 404, 502, 503] {
            let r = search_status_guard(upstream(status), "astra");
            assert_eq!(r.status().as_u16(), status);
            assert!(r.headers().contains_key(header::RETRY_AFTER));
            // A passed-through status is not the router's own answer, an
            // incoming 503 included: it names no reason.
            assert!(r.headers().get(ROUTER_ERROR_HEADER).is_none(), "{status}");
        }
    }

    #[test]
    fn search_lock_keys_stay_out_of_the_account_and_api_namespaces() {
        assert_eq!(search_account_lock_key("a"), "search:acct:a");
        assert_eq!(search_api_lock_key("p", "m"), "search:api:p:m");
        assert_eq!(
            pill_router_core::account_health::account_of_key("search:acct:a"),
            None
        );
    }

    #[test]
    fn search_endpoint_is_non_streaming_responses_passthrough() {
        assert_eq!(
            Endpoint::Search.client_dialect(),
            ApiDialect::OpenaiResponses
        );
        assert!(Endpoint::Search.is_json_passthrough());
        assert!(Endpoint::Compact.is_json_passthrough());
        assert!(!Endpoint::Responses.is_json_passthrough());
        assert_eq!(Endpoint::Search.codex_route(), CodexRoute::Search);
        assert_eq!(Endpoint::Compact.codex_route(), CodexRoute::Compact);
        for e in [
            Endpoint::Messages,
            Endpoint::ChatCompletions,
            Endpoint::Responses,
        ] {
            assert_eq!(e.codex_route(), CodexRoute::Responses);
        }
        assert_eq!(
            Endpoint::Search.unsupported("on this account type"),
            "web search is not supported on this account type"
        );
        assert_eq!(
            Endpoint::Compact.unsupported("through the harness backend"),
            "compaction is not supported through the harness backend"
        );
    }

    #[test]
    fn stripping_thinking_fields_drops_the_effort_but_keeps_output_format() {
        let p = provider("anthropic_messages", json!({"strip_thinking_fields": true}));
        let mut body = json!({"thinking": {"type": "adaptive"},
            "output_config": {"effort": "high", "format": {"type": "json_schema"}}});
        apply_transforms(&mut body, &p);
        assert_eq!(
            body,
            json!({"output_config": {"format": {"type": "json_schema"}}})
        );
        let mut body =
            json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "low"}});
        apply_transforms(&mut body, &p);
        assert_eq!(body, json!({}));
        // Without the transform, both stay.
        let p = provider("anthropic_messages", json!({}));
        let mut body = json!({"output_config": {"effort": "low"}});
        apply_transforms(&mut body, &p);
        assert_eq!(body, json!({"output_config": {"effort": "low"}}));
    }

    /// Claude 5.5 / 5.6 reject `thinking: disabled`, `between_tools` and
    /// `budget_tokens`: neither the thinking transform nor the smaller-cap
    /// credit retry ever writes one for them.
    #[test]
    fn always_thinking_models_never_get_disabled_thinking_or_a_budget() {
        let forbidden = |b: &Value| {
            let t = b.to_string();
            t.contains("disabled") || t.contains("budget_tokens") || t.contains("between_tools")
        };
        let strip = provider("anthropic_messages", json!({"strip_thinking_fields": true}));
        for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
            let adaptive = || {
                json!({"max_tokens": 128_000, "thinking": {"type": "adaptive"},
                       "output_config": {"effort": "max"}})
            };
            // The transform removes thinking and effort; it writes nothing.
            let mut body = adaptive();
            assert!(prepare_api_body(&mut body, &strip, model, true));
            assert_eq!(body, json!({"max_tokens": 32_000}), "{model}");
            assert!(!forbidden(&body), "{model}: {body}");
            // Credit retries step the cap and effort down, nothing else.
            for text in [
                "This request requires more credits, or fewer max_tokens. You requested up to 128000 tokens, but can only afford 12000.",
                "This request requires more credits, or fewer max_tokens. You requested up to 128000 tokens, but can only afford 3000.",
                "insufficient credits",
            ] {
                let retry = credit_retry_body(&adaptive(), text).expect("smaller cap");
                assert!(!forbidden(&retry), "{model} {text}: {retry}");
                assert_eq!(retry["thinking"], json!({"type": "adaptive"}), "{model}");
                assert!(retry["max_tokens"].as_u64().unwrap() < 128_000);
            }
            // An effort-only body (a turn whose thinking was stripped).
            let effort_only = json!({"max_tokens": 64_000, "output_config": {"effort": "xhigh"}});
            let retry = credit_retry_body(&effort_only, "insufficient credits").unwrap();
            assert!(retry.get("thinking").is_none(), "{model}: {retry}");
            assert!(!forbidden(&retry));
        }
    }

    #[test]
    fn a_defaulted_cap_loses_its_thinking_room_with_the_thinking() {
        let strip = provider("anthropic_messages", json!({"strip_thinking_fields": true}));
        let thinking = || {
            json!({"max_tokens": 40_192, "thinking": {"type": "adaptive"},
                   "output_config": {"effort": "xhigh"}})
        };
        let mut body = thinking();
        assert!(prepare_api_body(&mut body, &strip, "claude-opus-5-5", true));
        assert_eq!(body, json!({"max_tokens": 32_000}));
        let mut body = json!({"max_tokens": 24_192,
            "thinking": {"type": "enabled", "budget_tokens": 16_000}});
        assert!(prepare_api_body(&mut body, &strip, "glm-5", true));
        assert_eq!(body, json!({"max_tokens": 8_192}));
        // A client's own cap is never changed.
        let mut body = thinking();
        assert!(!prepare_api_body(
            &mut body,
            &strip,
            "claude-opus-5-5",
            false
        ));
        assert_eq!(body, json!({"max_tokens": 40_192}));
        // Thinking kept: so is the cap.
        let keep = provider("anthropic_messages", json!({}));
        let mut body = thinking();
        assert!(prepare_api_body(&mut body, &keep, "claude-opus-5-5", true));
        assert_eq!(body, thinking());
        // A dropped `max_tokens` is no longer the router's.
        let drop = provider("anthropic_messages", json!({"drop_fields": ["max_tokens"]}));
        let mut body = thinking();
        assert!(!prepare_api_body(&mut body, &drop, "claude-opus-5-5", true));
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn a_credit_retry_shrinks_only_to_an_affordable_or_safe_cap() {
        const OPENROUTER: &str = r#"{"error":{"code":402,"message":"This request requires more credits, or fewer max_tokens. You requested up to 40192 tokens, but can only afford 12000."}}"#;
        const USDC: &str = "Insufficient USDC credit for the request reservation: requires 1371669 micro-USDC, available 1151431";
        let afford = |n: u64| OPENROUTER.replace("afford 12000", &format!("afford {n}"));
        let adaptive = json!({"max_tokens": 40_192, "thinking": {"type": "adaptive"},
                              "output_config": {"effort": "xhigh", "format": {"type": "json_schema"}}});
        let retry = credit_retry_body(&adaptive, OPENROUTER).unwrap();
        assert_eq!(retry["max_tokens"], 12_000);
        assert_eq!(retry["thinking"], adaptive["thinking"]);
        // A smaller cap would mostly go on `xhigh` thinking: the retry asks
        // for `high`, keeping the client's other `output_config` keys.
        assert_eq!(
            retry["output_config"],
            json!({"effort": "high", "format": {"type": "json_schema"}})
        );
        assert_eq!(adaptive["max_tokens"], 40_192, "the original is untouched");
        assert_eq!(adaptive["output_config"]["effort"], "xhigh");
        let retry = credit_retry_body(&adaptive, USDC).unwrap();
        assert_eq!(retry["max_tokens"], 8_192);
        assert_eq!(retry["output_config"]["effort"], "medium");
        let max = json!({"max_tokens": 40_192, "output_config": {"effort": "max"}});
        let retry = credit_retry_body(&max, USDC).unwrap();
        assert_eq!(retry["output_config"]["effort"], "medium");
        // Room enough, or a lower effort already: the effort stays.
        let big = json!({"max_tokens": 64_000, "output_config": {"effort": "xhigh"}});
        let retry = credit_retry_body(&big, &afford(16_384)).unwrap();
        assert_eq!(
            (&retry["max_tokens"], &retry["output_config"]["effort"]),
            (&json!(16_384), &json!("xhigh"))
        );
        let medium = json!({"max_tokens": 32_000, "output_config": {"effort": "medium"}});
        let retry = credit_retry_body(&medium, USDC).unwrap();
        assert_eq!(retry["output_config"]["effort"], "medium");
        let high = json!({"max_tokens": 32_000, "output_config": {"effort": "high"}});
        let retry = credit_retry_body(&high, &afford(12_000)).unwrap();
        assert_eq!(retry["output_config"]["effort"], "high");

        // A budget that no longer fits is halved to the new cap.
        let budget = json!({"max_tokens": 40_192,
                            "thinking": {"type": "enabled", "budget_tokens": 32_000}});
        let retry = credit_retry_body(&budget, USDC).unwrap();
        assert_eq!(
            (&retry["max_tokens"], &retry["thinking"]["budget_tokens"]),
            (&json!(8_192), &json!(4_096))
        );
        let retry = credit_retry_body(&budget, OPENROUTER).unwrap();
        assert_eq!(
            (&retry["max_tokens"], &retry["thinking"]["budget_tokens"]),
            (&json!(12_000), &json!(6_000))
        );
        let retry = credit_retry_body(&budget, &afford(2_048)).unwrap();
        assert_eq!(
            (&retry["max_tokens"], &retry["thinking"]["budget_tokens"]),
            (&json!(2_048), &json!(1_024))
        );
        let retry = credit_retry_body(&budget, &afford(1_500)).unwrap();
        assert_eq!(retry["max_tokens"], 1_500);
        assert!(retry.get("thinking").is_none(), "no valid budget fits");
        // A budget within half the new cap is kept.
        let low = json!({"max_tokens": 32_000,
                         "thinking": {"type": "enabled", "budget_tokens": 2_048}});
        let retry = credit_retry_body(&low, USDC).unwrap();
        assert_eq!(retry["thinking"]["budget_tokens"], 2_048);
        let half = json!({"max_tokens": 32_000,
                          "thinking": {"type": "enabled", "budget_tokens": 4_096}});
        let retry = credit_retry_body(&half, USDC).unwrap();
        assert_eq!(retry["thinking"]["budget_tokens"], 4_096);

        // A named count too small to answer in: no retry at all.
        for n in [1, 100, 255] {
            assert!(credit_retry_body(&adaptive, &afford(n)).is_none(), "{n}");
        }
        assert_eq!(
            credit_retry_body(&adaptive, &afford(256)).unwrap()["max_tokens"],
            256
        );
        // A named count not below the cap: the safe cap.
        assert_eq!(
            credit_retry_body(&adaptive, &afford(50_000)).unwrap()["max_tokens"],
            8_192
        );
        // Nothing smaller worth trying.
        let at_default = json!({"max_tokens": 8_192});
        assert!(credit_retry_body(&at_default, USDC).is_none());
        assert!(credit_retry_body(&json!({"max_tokens": 4_096}), USDC).is_none());
        assert!(credit_retry_body(&json!({}), USDC).is_none());
        assert_eq!(
            credit_retry_body(&json!({"max_tokens": 8_193}), USDC).unwrap()["max_tokens"],
            8_192
        );
    }

    #[test]
    fn a_defaulted_medium_budget_keeps_as_much_answer_room_as_a_halved_high_one() {
        const USDC: &str = "Insufficient USDC credit for the request reservation: requires 1371669 micro-USDC, available 1151431";
        let budget = |b: u64| {
            json!({"max_tokens": 32_000,
                   "thinking": {"type": "enabled", "budget_tokens": b}})
        };
        // The router's defaults: medium 6,000 and high 16,000.
        let medium = credit_retry_body(&budget(6_000), USDC).unwrap();
        let high = credit_retry_body(&budget(16_000), USDC).unwrap();
        for r in [&medium, &high] {
            assert_eq!(r["max_tokens"], 8_192);
            assert_eq!(r["thinking"]["budget_tokens"], 4_096);
        }
        // Just over half is clamped; at half it stays.
        let r = credit_retry_body(&budget(4_097), USDC).unwrap();
        assert_eq!(r["thinking"]["budget_tokens"], 4_096);
        // Under 2,048 nothing valid fits: thinking goes.
        const OPENROUTER: &str = r#"{"error":{"code":402,"message":"This request requires more credits, or fewer max_tokens. You requested up to 40192 tokens, but can only afford 1800."}}"#;
        let r = credit_retry_body(&budget(1_024), OPENROUTER).unwrap();
        assert_eq!(r["max_tokens"], 1_800);
        assert!(r.get("thinking").is_none(), "{r}");
    }

    #[test]
    fn retry_efforts_step_down_monotonically() {
        let afford = |n: u64| {
            format!(
                r#"{{"error":{{"code":402,"message":"You requested up to 64000 tokens, but can only afford {n}."}}}}"#
            )
        };
        let effort_at = |e: &str, cap: u64| {
            let b = json!({"max_tokens": 64_000, "output_config": {"effort": e}});
            credit_retry_body(&b, &afford(cap)).unwrap()["output_config"]["effort"].clone()
        };
        let rank = |e: &Value| {
            ["low", "medium", "high", "xhigh", "max"]
                .iter()
                .position(|x| e == x)
                .unwrap()
        };
        // The 8,193 to 16,383 band: `xhigh` / `max` step to `high`, never
        // below a `high` client.
        for cap in [8_193, 12_000, 16_383] {
            for e in ["xhigh", "max"] {
                assert_eq!(effort_at(e, cap), "high", "{e} at {cap}");
            }
            assert_eq!(effort_at("high", cap), "high", "{cap}");
            assert_eq!(effort_at("medium", cap), "medium", "{cap}");
        }
        // At or under 8,192 all three meet at `medium`.
        for cap in [256, 4_000, 8_192] {
            for e in ["xhigh", "max", "high"] {
                assert_eq!(effort_at(e, cap), "medium", "{e} at {cap}");
            }
            assert_eq!(effort_at("low", cap), "low", "{cap}");
        }
        // From 16,384 up nothing changes.
        for e in ["xhigh", "max", "high"] {
            assert_eq!(effort_at(e, 16_384), e);
        }
        // For every cap, a higher client effort never retries lower.
        let order = ["low", "medium", "high", "xhigh", "max"];
        for cap in [256, 8_192, 8_193, 16_383, 16_384, 40_000] {
            for w in order.windows(2) {
                assert!(
                    rank(&effort_at(w[0], cap)) <= rank(&effort_at(w[1], cap)),
                    "{} vs {} at {cap}",
                    w[0],
                    w[1]
                );
            }
        }
    }

    #[test]
    fn adaptive_high_steps_down_one_level_at_the_safe_retry_cap() {
        const USDC: &str = "Insufficient USDC credit for the request reservation: requires 1371669 micro-USDC, available 1151431";
        let afford = |n: u64| {
            format!(
                r#"{{"error":{{"code":402,"message":"You requested up to 40192 tokens, but can only afford {n}."}}}}"#
            )
        };
        let high = json!({"max_tokens": 32_000, "thinking": {"type": "adaptive"},
                          "output_config": {"effort": "high", "format": {"type": "json_schema"}}});
        let retry = credit_retry_body(&high, USDC).unwrap();
        assert_eq!(retry["max_tokens"], 8_192);
        assert_eq!(retry["thinking"], json!({"type": "adaptive"}));
        assert_eq!(
            retry["output_config"],
            json!({"effort": "medium", "format": {"type": "json_schema"}})
        );
        // A smaller affordable count steps down too; a larger one does not.
        assert_eq!(
            credit_retry_body(&high, &afford(4_000)).unwrap()["output_config"]["effort"],
            "medium"
        );
        assert_eq!(
            credit_retry_body(&high, &afford(8_193)).unwrap()["output_config"]["effort"],
            "high"
        );
        // Lower efforts are left alone.
        for e in ["low", "medium"] {
            let b = json!({"max_tokens": 32_000, "output_config": {"effort": e}});
            assert_eq!(
                credit_retry_body(&b, USDC).unwrap()["output_config"]["effort"],
                e
            );
        }
    }

    fn hdrs(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    #[test]
    fn a_stale_skip_for_a_target_that_was_tried_does_not_hide_its_refusal() {
        let plan_reason = "plan does not include this model (model_not_in_accessible_catalog)";
        let refused = format!("{MODEL_UNSUPPORTED}:{plan_reason}");
        let skipped = vec![
            // A sticky account waiting out a short lock keeps this skip in
            // its own tier while it is promoted into the plan and tried.
            ("acct:a".to_string(), "LOCKED:Transient:529".to_string()),
            ("acct:b".to_string(), refused.clone()),
        ];
        let remaining = vec!["acct:a".to_string()];
        let unsupported = HashMap::from([("acct:a".to_string(), plan_reason.to_string())]);
        assert_eq!(
            model_unsupported_everywhere(&skipped, &remaining, &unsupported).as_deref(),
            Some(plan_reason)
        );
        // Tried but not refused (it stayed locked, or failed): still a 503.
        assert_eq!(
            model_unsupported_everywhere(&skipped, &remaining, &HashMap::new()),
            None
        );
        // A transient skip for a target that was never tried: a 503.
        let skipped = vec![
            ("acct:a".to_string(), refused.clone()),
            ("acct:c".to_string(), "LOCKED:Transient:529".to_string()),
        ];
        assert_eq!(
            model_unsupported_everywhere(&skipped, &remaining, &unsupported),
            None
        );
        // Disabled targets never count either way.
        let skipped = vec![
            ("acct:c".to_string(), DISABLED.to_string()),
            ("acct:b".to_string(), refused),
        ];
        assert_eq!(
            model_unsupported_everywhere(&skipped, &[], &HashMap::new()).as_deref(),
            Some(plan_reason)
        );
        // Nothing refused at all: a 503.
        let skipped = vec![("acct:c".to_string(), DISABLED.to_string())];
        assert_eq!(
            model_unsupported_everywhere(&skipped, &[], &HashMap::new()),
            None
        );
    }

    #[test]
    fn retry_hints_from_headers_and_bodies() {
        assert_eq!(
            retry_hint(&hdrs(&[("retry-after-ms", "1500")]), ""),
            Some(ChronoDuration::milliseconds(1500))
        );
        assert_eq!(
            retry_hint(&hdrs(&[("retry-after", "7")]), ""),
            Some(ChronoDuration::seconds(7))
        );
        let gemini = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[
            {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"13.5s"}]}}"#;
        assert_eq!(
            retry_hint(&HeaderMap::new(), gemini),
            Some(ChronoDuration::milliseconds(13_500))
        );
        let codex = r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":3600}}"#;
        assert_eq!(
            retry_hint(&HeaderMap::new(), codex),
            Some(ChronoDuration::seconds(3600))
        );
        assert_eq!(retry_hint(&HeaderMap::new(), "not json"), None);
        // Absurd values are clamped, negative ones ignored.
        assert!(
            retry_hint(&hdrs(&[("retry-after", "99999999")]), "").unwrap()
                <= ChronoDuration::days(8)
        );
        assert_eq!(retry_hint(&hdrs(&[("retry-after", "-5")]), ""), None);
    }

    #[test]
    fn credit_statuses_classify_as_credit_never_invalid() {
        let h = HeaderMap::new();
        let st = |code: u16, body: &str| {
            classify_status(StatusCode::from_u16(code).unwrap(), &h, body, &[402], &[])
        };
        let usdc_reservation_payload = "Insufficient USDC credit for the request reservation: requires 1371669 micro-USDC, available 1151431 (input bound 1048576, output bound 65536 tokens)";
        assert_eq!(
            st(402, usdc_reservation_payload),
            ErrorKind::CreditReservation
        );
        assert_eq!(
            st(
                402,
                &usdc_reservation_payload.replace("available 1151431", "available 0")
            ),
            ErrorKind::CreditExhausted
        );
        assert_eq!(
            st(
                402,
                r#"{"error":{"message":"This request requires more credits, or fewer max_tokens. You requested up to 65536 tokens, but can only afford 12000.","code":402}}"#
            ),
            ErrorKind::CreditReservation
        );
        assert_eq!(
            st(
                402,
                r#"{"error":{"message":"This request requires more credits, or fewer max_tokens. You requested up to 65536 tokens, but can only afford 0.","code":402}}"#
            ),
            ErrorKind::CreditExhausted
        );
        assert_eq!(
            st(402, "Insufficient credit: available 0.5, requires 1.0"),
            ErrorKind::CreditReservation
        );
        assert_eq!(st(402, ""), ErrorKind::CreditExhausted);
        assert_eq!(st(402, "Payment Required"), ErrorKind::CreditExhausted);
        assert_eq!(
            st(
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#
            ),
            ErrorKind::CreditExhausted
        );
        assert_eq!(
            st(
                400,
                r#"{"error":{"type":"invalid_request_error","message":"max_tokens: must be positive"}}"#
            ),
            ErrorKind::Invalid
        );
        assert_eq!(
            st(
                429,
                r#"{"error":{"type":"insufficient_quota","message":"You exceeded your current quota"}}"#
            ),
            ErrorKind::QuotaExhausted
        );
        // A 429 that names credit is a credit error, never a rate limit.
        assert_eq!(
            st(
                429,
                r#"{"error":{"type":"rate_limit_error","message":"Your credit balance is too low"}}"#
            ),
            ErrorKind::CreditExhausted
        );
        assert_eq!(
            st(429, "You have insufficient credits"),
            ErrorKind::CreditExhausted
        );
        assert_eq!(st(429, "slow down"), ErrorKind::Transient);
    }

    #[test]
    fn a_validation_400_that_echoes_a_client_field_is_never_credit() {
        let st = |body: &str| {
            classify_status(StatusCode::BAD_REQUEST, &HeaderMap::new(), body, &[], &[])
        };
        for body in [
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"insufficient_balance: Extra inputs are not permitted"}}"#,
            r#"{"error":{"type":"invalid_request_error","message":"Unrecognized request argument supplied: insufficient_credit"}}"#,
            r#"{"error":{"message":"Unknown field `out_of_credits`: credit balance is too low"}}"#,
            r#"{"error":{"type":"invalid_request_error","message":"insufficient_credits must be a string"}}"#,
            "insufficient_balance: Extra inputs are not permitted",
            // Echoed client values (Anthropic tag, OpenAI enum value).
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.0.content.0: Input tag 'your credit balance is too low' found using 'type' does not match any of the expected tags"}}"#,
            r#"{"error":{"message":"Invalid value: 'out of credits'. Supported values are: 'none', 'auto' and 'required'.","type":"invalid_request_error","param":"tool_choice","code":"invalid_value"}}"#,
            r#"{"error":{"message":"Out of credits","type":"invalid_request_error","code":"invalid_value"}}"#,
            "tool_choice: 'your credit balance is too low' is not valid",
        ] {
            assert!(!is_credit_400(body), "{body}");
            assert_eq!(st(body), ErrorKind::Invalid, "{body}");
        }
        for body in [
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}}"#,
            r#"{"error":{"type":"insufficient_balance","message":"payment needed"}}"#,
            r#"{"error":{"code":"credit_balance_too_low","message":"x"}}"#,
            r#"{"code":"BILLING_ERROR"}"#,
            "Your account has insufficient credits for this model",
        ] {
            assert!(is_credit_400(body), "{body}");
            assert_eq!(st(body), ErrorKind::CreditExhausted, "{body}");
        }
    }

    #[test]
    fn credit_failure_answers_503_with_scoped_headers() {
        let cfg = redaction_config();
        let mut c = CreditFailure::default();
        assert!(!c.any());
        c.note(
            CreditWarningKind::Exhausted,
            Some(402),
            Some(ChronoDuration::seconds(86_400)),
        );
        let r = c.response(
            ApiDialect::AnthropicMessages,
            &cfg,
            "opus",
            "claude-opus-5-5",
            "boom",
        );
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        let hv =
            |r: &Response, n: &str| r.headers().get(n).map(|v| v.to_str().unwrap().to_string());
        assert_eq!(
            hv(&r, "x-pill-router-upstream-status").as_deref(),
            Some("402")
        );
        assert_eq!(
            hv(&r, "x-pill-router-error").as_deref(),
            Some("upstream_credit_exhausted")
        );
        assert_eq!(hv(&r, "retry-after").as_deref(), Some("300"));
        assert_eq!(hv(&r, "x-should-retry"), None);

        let mut short = CreditFailure::default();
        short.note(
            CreditWarningKind::Exhausted,
            Some(400),
            Some(ChronoDuration::milliseconds(1500)),
        );
        let r = short.response(
            ApiDialect::OpenaiChat,
            &cfg,
            "opus",
            "claude-opus-5-5",
            "boom",
        );
        assert_eq!(hv(&r, "retry-after").as_deref(), Some("5"));
        assert_eq!(hv(&r, "x-pill-router-upstream-status"), None);

        // A reservation shortfall wins over exhaustion elsewhere.
        c.note(CreditWarningKind::LowCredit, Some(402), None);
        let r = c.response(
            ApiDialect::OpenaiChat,
            &cfg,
            "opus",
            "claude-opus-5-5",
            "boom",
        );
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            hv(&r, "x-pill-router-error").as_deref(),
            Some("upstream_credit_reservation")
        );
        assert_eq!(hv(&r, "x-should-retry").as_deref(), Some("false"));
        assert_eq!(hv(&r, "retry-after"), None);

        // Another target failed for a passing reason: retrying may help.
        let mut retryable = c;
        retryable.merge(&CreditFailure {
            had_retryable_failure: true,
            ..Default::default()
        });
        let r = retryable.response(
            ApiDialect::OpenaiChat,
            &cfg,
            "opus",
            "claude-opus-5-5",
            "boom",
        );
        assert_eq!(hv(&r, "x-should-retry"), None);
    }

    #[tokio::test]
    async fn credit_503_copy_is_clean_and_sanitized() {
        let cfg = redaction_config();
        let mut c = CreditFailure::default();
        c.note(CreditWarningKind::LowCredit, Some(402), None);
        let last = r#"{"error":{"type":"insufficient_credit","message":"Insufficient USDC credit for the request reservation: requires 5, available 1 (key sk-abcdef1234567890)"}}"#;
        let v = body_json(c.response(
            ApiDialect::OpenaiChat,
            &cfg,
            "opus",
            "claude-opus-5-5",
            last,
        ))
        .await;
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(!msg.contains("  "), "{msg}");
        assert!(!msg.contains('{'), "{msg}");
        assert!(!msg.contains("sk-abc"), "{msg}");
        assert!(
            msg.ends_with(
                "Last error: Insufficient USDC credit for the request reservation: requires 5, available 1 (key [redacted]"
            ),
            "{msg}"
        );
        assert_eq!(v["error"]["type"], "overloaded_error");
        let mut e = CreditFailure::default();
        e.note(CreditWarningKind::Exhausted, None, None);
        let v = body_json(e.response(
            ApiDialect::OpenaiChat,
            &cfg,
            "opus",
            "claude-opus-5-5",
            "gone",
        ))
        .await;
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(!msg.contains("  "), "{msg}");
        assert!(msg.ends_with("Last error: gone"), "{msg}");
    }

    #[test]
    fn stream_credit_errors_are_503_overloaded() {
        // `/v1/responses` keeps its in-stream quota status (web search
        // never relays it: see `search_status_guard`).
        assert_eq!(
            stream_error_status(ErrorKind::QuotaExhausted),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            stream_error_status(ErrorKind::CreditReservation),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            stream_error_status(ErrorKind::CreditExhausted),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            rejection_label(ErrorKind::CreditReservation),
            "credit_reservation"
        );
        assert_eq!(
            rejection_label(ErrorKind::CreditExhausted),
            "credit_exhausted"
        );
        assert_eq!(
            rejection_label(ErrorKind::QuotaExhausted),
            "quota_exhausted"
        );
        // The single-word kinds keep the spelling they were always stored under.
        for (kind, label) in [
            (ErrorKind::Transient, "transient"),
            (ErrorKind::Auth, "auth"),
            (ErrorKind::Invalid, "invalid"),
            (ErrorKind::Other, "other"),
        ] {
            assert_eq!(rejection_label(kind), label);
            assert_eq!(label, format!("{kind:?}").to_lowercase());
        }
    }

    #[test]
    fn stream_usage_injection_only_when_missing() {
        let mut b = json!({"stream": true});
        assert!(ensure_stream_usage(&mut b));
        assert_eq!(b["stream_options"]["include_usage"], true);
        let mut b = json!({"stream": true, "stream_options": {"include_usage": false, "x": 1}});
        assert!(ensure_stream_usage(&mut b));
        assert_eq!(b["stream_options"], json!({"include_usage": true, "x": 1}));
        let mut b = json!({"stream": true, "stream_options": {"include_usage": true}});
        assert!(!ensure_stream_usage(&mut b));
    }

    #[test]
    fn usage_stripper_drops_only_the_usage_chunk() {
        let mut s = UsageStripper::new(true);
        let a = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"usage\":null}\n\n";
        let u = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3}}\n\n";
        let done = "data: [DONE]\n\n";
        let mut out = Vec::new();
        // Split across chunk boundaries on purpose.
        let all = format!("{a}{u}{done}");
        for piece in all.as_bytes().chunks(7) {
            if let Some(b) = s.filter(Bytes::copy_from_slice(piece)) {
                out.extend_from_slice(&b);
            }
        }
        if let Some(b) = s.finish() {
            out.extend_from_slice(&b);
        }
        assert_eq!(String::from_utf8(out).unwrap(), format!("{a}{done}"));
        let mut pass = UsageStripper::new(false);
        assert_eq!(
            pass.filter(Bytes::from(u.to_string())).unwrap(),
            Bytes::from(u.to_string())
        );
    }

    #[test]
    fn subscription_only_models_are_valued_at_builtin_prices() {
        let cfg = RouterConfig::default();
        for m in [
            "claude-opus-5-5",
            "gpt-6.1-terra",
            "gemini-4-neon",
            "mystery-model",
        ] {
            let p = reference_pricing(&cfg, m);
            assert_eq!(p, pill_router_core::pricing::builtin_reference_pricing(m));
            let u = Usage {
                input_tokens: 1000,
                output_tokens: 500,
                ..Default::default()
            };
            assert!(cost_usd(&p, &u) > 0.0, "{m}");
        }
    }

    /// Each priced count is priced up to the ledger's limit and worth nothing
    /// above it; the others keep their price.
    #[test]
    fn a_count_the_ledger_drops_is_not_priced() {
        use pill_router_core::usage::MAX_TOKEN_COUNT;
        let p = Pricing {
            input_per_mtok: 1.0,
            output_per_mtok: 10.0,
            cache_read_per_mtok: 0.1,
            cache_write_per_mtok: 2.0,
            ..Default::default()
        };
        let cost = |n: [u64; 4]| {
            cost_usd(
                &p,
                &Usage {
                    input_tokens: n[0],
                    output_tokens: n[1],
                    cache_read_tokens: n[2],
                    cache_write_tokens: n[3],
                    ..Default::default()
                },
            )
        };
        let each = [1.0, 10.0, 0.1, 2.0];
        for (field, price) in each.into_iter().enumerate() {
            let others = each.iter().sum::<f64>() - price;
            for (n, want) in [
                (MAX_TOKEN_COUNT, others + price * 1000.0),
                (MAX_TOKEN_COUNT + 1, others),
                (u64::MAX, others),
            ] {
                let mut counts = [1_000_000; 4];
                counts[field] = n;
                let got = cost(counts);
                assert!((got - want).abs() < 1e-6, "{field}, {n}: {got}, not {want}");
            }
        }
    }

    #[test]
    fn estimate_uses_output_budget() {
        let p = Pricing {
            input_per_mtok: 1.0,
            output_per_mtok: 10.0,
            ..Default::default()
        };
        let e = estimate_cost_usd(&p, &json!({"max_tokens": 1000}), 4000, 1, None);
        assert!((e - (1000.0 * 1.0 + 1000.0 * 10.0) / 1e6).abs() < 1e-12);
        assert_eq!(
            estimate_cost_usd(&Pricing::default(), &json!({}), 10, 1, None),
            0.0
        );
    }

    /// A provider on the `wire` with these transforms.
    fn on(wire: ApiDialect, transforms: Value) -> ApiProviderConfig {
        let mut p = provider("openai_chat", transforms);
        p.dialect = wire;
        p
    }

    /// Where a `client`'s turns come in.
    fn turn_at(client: ApiDialect) -> Endpoint {
        match client {
            ApiDialect::AnthropicMessages => Endpoint::Messages,
            ApiDialect::OpenaiChat => Endpoint::ChatCompletions,
            ApiDialect::OpenaiResponses => Endpoint::Responses,
            ApiDialect::GeminiNative => unreachable!("no client speaks it"),
        }
    }

    /// The output tokens held for one answer to a `client`'s `body` on `p`,
    /// on a route with `image_generation` or not.
    fn held(
        client: ApiDialect,
        p: &ApiProviderConfig,
        model: &str,
        body: &Value,
        images: bool,
    ) -> u64 {
        let parsed = dialect::parse_request(client, body).ok();
        let uncapped = images && p.dialect == ApiDialect::GeminiNative;
        let left = output_left(turn_at(client), p, model, body, uncapped, || {
            parsed.as_ref()
        });
        held_with(body, left)
    }

    /// The output tokens held for one answer to `body`, on a provider `left`
    /// with that many.
    fn held_with(body: &Value, left: Option<u64>) -> u64 {
        let price = Pricing {
            output_per_mtok: 1e6,
            ..Default::default()
        };
        estimate_cost_usd(&price, body, 0, 1, left) as u64
    }

    /// The body `p` is sent for a `client`'s `body`, the router's own edits
    /// of a passthrough aside.
    fn sent_to(client: ApiDialect, p: &ApiProviderConfig, model: &str, body: &Value) -> Value {
        let (mut sent, defaulted) = if forwards_body(turn_at(client), p) {
            (body.clone(), false)
        } else {
            let req = dialect::parse_request(client, body).unwrap();
            let built = dialect::build_request(p.dialect, &req, model).unwrap();
            (built, req.max_tokens.is_none())
        };
        prepare_api_body(&mut sent, p, model, defaulted);
        sent
    }

    /// `turn` with these fields added.
    fn asking(client: ApiDialect, fields: Value) -> Value {
        let mut body = turn(client, json!("x"));
        for (k, v) in fields.as_object().unwrap() {
            body[k] = v.clone();
        }
        body
    }

    /// The largest limit in any field is held, whichever the provider reads:
    /// a small one, a 0 or no number beside it hides nothing.
    #[test]
    fn the_largest_output_limit_is_held() {
        use ApiDialect::{AnthropicMessages, OpenaiChat, OpenaiResponses};
        for (client, wire, fields, want) in [
            (
                OpenaiResponses,
                AnthropicMessages,
                json!({"max_tokens": 0, "max_output_tokens": 100_000}),
                100_000,
            ),
            (
                OpenaiChat,
                AnthropicMessages,
                json!({"max_tokens": 0, "max_completion_tokens": 100_000}),
                100_000,
            ),
            (
                OpenaiChat,
                AnthropicMessages,
                json!({"max_tokens": 1, "max_completion_tokens": 100_000}),
                100_000,
            ),
            (
                OpenaiChat,
                OpenaiChat,
                json!({"max_tokens": 1, "max_completion_tokens": 100_000}),
                100_000,
            ),
            (
                OpenaiChat,
                OpenaiChat,
                json!({"max_tokens": 100_000, "max_completion_tokens": 1}),
                100_000,
            ),
            (
                OpenaiChat,
                OpenaiChat,
                json!({"max_tokens": 9, "generationConfig": {"maxOutputTokens": 70_000}}),
                70_000,
            ),
            (
                OpenaiResponses,
                OpenaiResponses,
                json!({"max_output_tokens": 100_000.0}),
                100_000,
            ),
        ] {
            let body = asking(client, fields);
            let p = on(wire, json!({}));
            assert_eq!(held(client, &p, "m", &body, false), want, "{wire:?} {body}");
        }
        // Several answers, each without a limit.
        let body = asking(OpenaiChat, json!({"max_output_tokens": 0, "n": 3}));
        let p = on(OpenaiChat, json!({}));
        assert_eq!(answers_asked(OpenaiChat, &p, &body), 3);
        assert_eq!(held(OpenaiChat, &p, "m", &body, false), 4_096);

        // In each field alone, on a provider sent the body as it came: one
        // its wire does not read holds nothing down.
        for field in [
            "max_tokens",
            "max_output_tokens",
            "max_completion_tokens",
            "generationConfig",
        ] {
            for (n, want) in [
                (json!(1), 1),
                (json!(100_000.0), 100_000),
                (json!(256_000), 256_000),
                (json!(256_001), 256_000),
                (json!(u64::MAX), 256_000),
                (json!(1e300), 256_000),
                (json!(0), 4_096),
                (json!(0.0), 4_096),
                (json!(-5), 4_096),
                (json!(2.5), 4_096),
                (json!("9"), 4_096),
                (json!([9]), 4_096),
                (Value::Null, 4_096),
            ] {
                let v = match field {
                    "generationConfig" => json!({"maxOutputTokens": n}),
                    _ => n,
                };
                for client in CLIENTS {
                    let body = asking(client, json!({field: v}));
                    let p = on(client, json!({}));
                    let read = match client {
                        AnthropicMessages => field == "max_tokens",
                        OpenaiChat => ["max_tokens", "max_completion_tokens"].contains(&field),
                        _ => field == "max_output_tokens",
                    };
                    let want = if read { want } else { want.max(4_096) };
                    assert_eq!(
                        held(client, &p, "m", &body, false),
                        want,
                        "{client:?} {body}"
                    );
                }
            }
        }
        for client in CLIENTS {
            let p = on(client, json!({}));
            let unset = asking(client, json!({}));
            assert_eq!(held(client, &p, "m", &unset, false), 4_096, "{client:?}");
        }
    }

    /// With no limit of the client's, the `max_tokens` the router writes for
    /// an Anthropic provider is held, by model and thinking, and by whether
    /// the provider's transforms remove the thinking.
    #[test]
    fn the_output_limit_the_router_picks_is_held() {
        use ApiDialect::{AnthropicMessages, OpenaiChat, OpenaiResponses};
        let mut asks = vec![
            (OpenaiChat, json!({})),
            (
                OpenaiChat,
                json!({"max_completion_tokens": null, "max_tokens": 10}),
            ),
            (OpenaiChat, json!({"max_tokens": 10.0})),
            (OpenaiResponses, json!({})),
            (OpenaiResponses, json!({"max_tokens": 10})),
            (AnthropicMessages, json!({})),
            (AnthropicMessages, json!({"thinking": {"type": "disabled"}})),
            (AnthropicMessages, json!({"thinking": {"type": "adaptive"}})),
        ];
        for b in [0, 1_024, 10_000, 30_000, 60_000, 200_000, u64::MAX] {
            let thinking = json!({"type": "enabled", "budget_tokens": b});
            asks.push((AnthropicMessages, json!({"thinking": thinking})));
        }
        for e in [
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "odd",
        ] {
            asks.extend([
                (OpenaiChat, json!({"reasoning_effort": e})),
                (OpenaiResponses, json!({"reasoning": {"effort": e}})),
                (AnthropicMessages, json!({"output_config": {"effort": e}})),
                (
                    AnthropicMessages,
                    json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": e}}),
                ),
            ]);
        }
        // An Anthropic client's body is rebuilt to inline its images.
        let inlining = |mut transforms: Value| {
            transforms["inline_remote_images"] = json!(true);
            on(AnthropicMessages, transforms)
        };
        let p = inlining(json!({}));
        // Other providers, and whether their transforms remove the thinking.
        let others = [
            (inlining(json!({"strip_thinking_fields": true})), true),
            (inlining(json!({"drop_fields": ["thinking"]})), true),
            (
                inlining(json!({"strip_thinking_fields": true, "drop_fields": ["thinking"]})),
                true,
            ),
            (
                inlining(json!({"drop_fields": ["output_config", "reasoning"]})),
                false,
            ),
        ];
        // A thinking budget past the clamp, on a model of no known limit, is
        // held as the clamp.
        let sent_max = |client, p: &ApiProviderConfig, model: &str, body: &Value| {
            let sent = sent_to(client, p, model, body)["max_tokens"].as_u64();
            sent.map(|n| n.min(MAX_OUTPUT_TOKENS))
        };
        let mut picked = std::collections::BTreeSet::new();
        for model in [
            "claude-opus-5-5",
            "claude-sonnet-5",
            "claude-haiku-5-5",
            "claude-fable-5",
            "claude-mythos-preview",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-sonnet-4-5",
            "claude-opus-4-1",
            "claude-3-7-sonnet",
            "claude-3-5-sonnet",
            "claude-3-opus",
            "claude-instant-1",
            "glm-5",
        ] {
            for (client, fields) in &asks {
                let mut body = asking(*client, fields.clone());
                let sent = sent_max(*client, &p, model, &body);
                let held_now = held(*client, &p, model, &body, false);
                assert_eq!(Some(held_now), sent, "{model} {body}");
                picked.insert(held_now);
                for (p, removes) in &others {
                    let at = format!("{model} {body} {:?}", p.transforms);
                    let want = if *removes {
                        dialect::anthropic::default_max_tokens(model)
                    } else {
                        held_now
                    };
                    assert_eq!(held(*client, p, model, &body, false), want, "{at}");
                    assert_eq!(sent_max(*client, p, model, &body), Some(want), "{at}");
                }

                // A tool turn may go without its thinking, so with less.
                if *client == OpenaiResponses {
                    continue;
                }
                let messages = body["messages"].as_array_mut().unwrap();
                if *client == OpenaiChat {
                    messages.extend([
                        json!({"role": "assistant", "tool_calls": [{"id": "t", "type": "function",
                            "function": {"name": "f", "arguments": "{}"}}]}),
                        json!({"role": "tool", "tool_call_id": "t", "content": "y"}),
                    ]);
                } else {
                    messages.extend([
                        json!({"role": "assistant", "content": [
                            {"type": "tool_use", "id": "t", "name": "f", "input": {}}]}),
                        json!({"role": "user", "content": [
                            {"type": "tool_result", "tool_use_id": "t", "content": "y"}]}),
                    ]);
                }
                for p in others.iter().map(|(p, _)| p).chain([&p]) {
                    let sent = sent_max(*client, p, model, &body);
                    let held = held(*client, p, model, &body, false);
                    let at = format!("{model} {body} {:?}", p.transforms);
                    assert!(sent.is_some_and(|n| held >= n), "{held} {sent:?} {at}");
                }
            }
        }
        // From the oldest models' default to the whole of the newest's.
        assert_eq!(picked.first(), Some(&4_096));
        assert!(picked.contains(&128_000));
        assert_eq!(picked.last(), Some(&MAX_OUTPUT_TOKENS));

        // The client's own limit is the one sent and held.
        let body = asking(
            OpenaiChat,
            json!({"max_tokens": 10, "reasoning_effort": "max"}),
        );
        let sent = sent_to(OpenaiChat, &p, "claude-opus-5-5", &body);
        assert_eq!(sent["max_tokens"], 10);
        assert_eq!(held(OpenaiChat, &p, "claude-opus-5-5", &body, false), 10);
        // A larger one the parser cannot read is still held.
        let body = asking(OpenaiChat, json!({"max_tokens": 100_000.0}));
        assert_eq!(held(OpenaiChat, &p, "glm-5", &body, false), 100_000);
    }

    /// A limit the provider is not sent holds nothing down: at least the
    /// default is held, or a larger limit of the client's.
    #[test]
    fn an_output_limit_that_is_not_sent_does_not_lower_the_hold() {
        use ApiDialect::{AnthropicMessages, GeminiNative, OpenaiChat, OpenaiResponses};
        let drop = |fields: &[&str]| json!({"drop_fields": fields});
        let rebuild = json!({"inline_remote_images": true});
        let both = json!({"max_tokens": 10, "max_completion_tokens": 20});
        for (client, wire, transforms, fields, want) in [
            // Dropped, on a passthrough and on a built body.
            (
                AnthropicMessages,
                AnthropicMessages,
                drop(&["max_tokens"]),
                json!({"max_tokens": 10}),
                4_096,
            ),
            (
                OpenaiChat,
                AnthropicMessages,
                drop(&["max_tokens"]),
                json!({"max_tokens": 10}),
                4_096,
            ),
            (
                OpenaiChat,
                AnthropicMessages,
                drop(&["max_tokens"]),
                json!({}),
                4_096,
            ),
            (
                OpenaiChat,
                OpenaiChat,
                drop(&["max_tokens"]),
                json!({"max_tokens": 10}),
                4_096,
            ),
            (
                OpenaiChat,
                OpenaiChat,
                drop(&["max_tokens", "max_completion_tokens"]),
                both.clone(),
                4_096,
            ),
            (
                OpenaiResponses,
                OpenaiResponses,
                drop(&["max_output_tokens"]),
                json!({"max_output_tokens": 10}),
                4_096,
            ),
            // What is left is no field of the wire.
            (
                OpenaiResponses,
                OpenaiResponses,
                drop(&["max_output_tokens"]),
                json!({"max_output_tokens": 10, "max_tokens": 10}),
                4_096,
            ),
            (
                OpenaiChat,
                OpenaiResponses,
                drop(&["max_output_tokens"]),
                json!({"max_tokens": 10}),
                4_096,
            ),
            (
                OpenaiChat,
                GeminiNative,
                drop(&["generationConfig"]),
                json!({"max_tokens": 10}),
                4_096,
            ),
            // Sent, but in no field the wire reads.
            (
                OpenaiResponses,
                OpenaiResponses,
                json!({}),
                json!({"max_tokens": 1}),
                4_096,
            ),
            (
                AnthropicMessages,
                AnthropicMessages,
                json!({}),
                json!({"max_completion_tokens": 10, "max_output_tokens": 20}),
                4_096,
            ),
            (
                OpenaiChat,
                OpenaiChat,
                json!({}),
                json!({"max_tokens": 0, "max_output_tokens": 9_000}),
                9_000,
            ),
            // A larger one still counts.
            (
                OpenaiChat,
                OpenaiChat,
                drop(&["max_tokens"]),
                json!({"max_tokens": 9_000}),
                9_000,
            ),
            // A built body whose parser read none.
            (
                OpenaiChat,
                OpenaiResponses,
                json!({}),
                json!({"max_completion_tokens": null, "max_tokens": 10}),
                4_096,
            ),
            (
                OpenaiChat,
                GeminiNative,
                json!({}),
                json!({"max_tokens": 10.0}),
                4_096,
            ),
            (
                OpenaiChat,
                OpenaiChat,
                rebuild.clone(),
                json!({"max_tokens": 10.0}),
                4_096,
            ),
            (
                OpenaiResponses,
                OpenaiChat,
                json!({}),
                json!({"max_tokens": 10}),
                4_096,
            ),
        ] {
            let body = asking(client, fields);
            let p = on(wire, transforms);
            let sent = sent_to(client, &p, "glm-5", &body);
            let read = limit_fields(wire).iter().find_map(|k| limit_in(&sent, k));
            assert_eq!(read, None, "{wire:?} {body}: {sent}");
            assert_eq!(
                held(client, &p, "glm-5", &body, false),
                want,
                "{wire:?} {body}"
            );
        }
        // Still sent: another field is dropped, or one the wire reads is left.
        for (client, wire, transforms, fields, want) in [
            (
                OpenaiChat,
                OpenaiChat,
                drop(&["user"]),
                json!({"max_tokens": 10}),
                10,
            ),
            (
                OpenaiChat,
                OpenaiChat,
                drop(&["max_completion_tokens"]),
                both.clone(),
                20,
            ),
            (
                OpenaiChat,
                AnthropicMessages,
                drop(&["max_completion_tokens"]),
                both,
                20,
            ),
            (
                OpenaiChat,
                OpenaiChat,
                json!({}),
                json!({"max_completion_tokens": null, "max_tokens": 10}),
                10,
            ),
            (
                OpenaiChat,
                OpenaiChat,
                rebuild.clone(),
                json!({"max_tokens": 10}),
                10,
            ),
            // Sent as the client wrote it, so read there too.
            (
                OpenaiResponses,
                OpenaiResponses,
                rebuild,
                json!({"max_output_tokens": 10.0}),
                10,
            ),
            (
                OpenaiResponses,
                GeminiNative,
                json!({}),
                json!({"max_output_tokens": 10}),
                10,
            ),
        ] {
            let body = asking(client, fields);
            let p = on(wire, transforms);
            let sent = sent_to(client, &p, "glm-5", &body);
            assert!(
                limit_fields(wire)
                    .iter()
                    .any(|k| limit_in(&sent, k).is_some()),
                "{sent}"
            );
            assert_eq!(
                held(client, &p, "glm-5", &body, false),
                want,
                "{wire:?} {body}"
            );
        }
        // A Gemini route with `image_generation`; no other wire's.
        let body = asking(OpenaiChat, json!({"max_tokens": 10}));
        for (wire, want) in [(GeminiNative, 4_096), (OpenaiResponses, 10)] {
            let p = on(wire, json!({}));
            assert_eq!(held(OpenaiChat, &p, "m", &body, true), want, "{wire:?}");
        }
        // A request that does not parse is never built.
        let bad = json!({"model": "m", "max_tokens": 10});
        assert!(dialect::parse_request(OpenaiChat, &bad).is_err());
        let p = on(GeminiNative, json!({}));
        assert_eq!(held(OpenaiChat, &p, "m", &bad, false), 4_096);
    }

    /// A web search goes as sent: the provider's transforms change nothing,
    /// and only a limit in the field its wire reads is held as it is.
    #[test]
    fn a_search_is_held_to_the_limit_its_wire_reads() {
        use ApiDialect::OpenaiResponses;
        for transforms in [
            json!({}),
            json!({"inline_remote_images": true}),
            json!({"drop_fields": ["max_output_tokens", "max_tokens"]}),
        ] {
            let p = on(OpenaiResponses, transforms);
            for (body, want) in [
                (json!({}), 4_096),
                (json!({"max_tokens": 1}), 4_096),
                (json!({"max_completion_tokens": 9_000}), 9_000),
                (json!({"max_output_tokens": 0}), 4_096),
                (json!({"max_output_tokens": 10}), 10),
                (json!({"max_output_tokens": 10, "max_tokens": 20}), 20),
            ] {
                let left = output_left(Endpoint::Search, &p, "m", &body, false, || {
                    panic!("a search is never parsed")
                });
                assert_eq!(held_with(&body, left), want, "{body}");
            }
        }
    }

    /// Compaction has no output limit in its API: a small one, in any field,
    /// holds nothing down, and a larger one is still held.
    #[test]
    fn a_compaction_is_never_held_to_less_than_the_default() {
        for transforms in [
            json!({}),
            json!({"inline_remote_images": true}),
            json!({"drop_fields": ["max_output_tokens"]}),
        ] {
            let p = on(ApiDialect::OpenaiResponses, transforms);
            for (limit, want) in [
                (json!(null), 4_096),
                (json!(1), 4_096),
                (json!(10_000), 10_000),
                (json!(1_000_000), MAX_OUTPUT_TOKENS),
            ] {
                for body in [
                    json!({"max_tokens": limit}),
                    json!({"max_output_tokens": limit}),
                    json!({"max_completion_tokens": limit}),
                    json!({"generationConfig": {"maxOutputTokens": limit}}),
                ] {
                    let left = output_left(Endpoint::Compact, &p, "m", &body, false, || {
                        panic!("a compaction is never parsed")
                    });
                    assert_eq!(held_with(&body, left), want, "{body}");
                }
            }
        }
    }

    /// A provider whose transforms drop `n` gives one answer.
    #[test]
    fn a_dropped_answer_count_is_one_answer() {
        use ApiDialect::OpenaiChat;
        let body = asking(OpenaiChat, json!({"n": 5, "user": "u"}));
        for inline in [false, true] {
            for (drop, want) in [(json!(["n"]), 1), (json!(["user"]), 5), (json!([]), 5)] {
                let p = on(
                    OpenaiChat,
                    json!({"drop_fields": drop, "inline_remote_images": inline}),
                );
                assert_eq!(
                    answers_asked(OpenaiChat, &p, &body),
                    want,
                    "{drop} {inline}"
                );
                let sent = sent_to(OpenaiChat, &p, "m", &body);
                assert_eq!(
                    sent.get("n").map_or(1, |n| n.as_u64().unwrap()),
                    want,
                    "{sent}"
                );
            }
        }
    }

    /// Each answer asked for may use the whole output budget; the input is
    /// billed once.
    #[test]
    fn estimate_counts_every_answer_the_provider_is_asked_for() {
        use ApiDialect::{AnthropicMessages, GeminiNative, OpenaiChat, OpenaiResponses};
        let p = Pricing {
            input_per_mtok: 1.0,
            output_per_mtok: 10.0,
            ..Default::default()
        };
        // The answers `body` is priced for from `client` on `upstream`.
        let priced_for = |client, upstream, body: &Value| {
            let n = answers_asked(client, &on(upstream, json!({})), body);
            let e = estimate_cost_usd(&p, body, 4000, n, None);
            let output = e * 1e6 - 1000.0;
            assert!(
                (output - n as f64 * 10_000.0).abs() < 1e-6,
                "{output}: {body}"
            );
            n
        };
        let chat = |n: Value| {
            json!({"model": "m", "max_tokens": 1000, "n": n,
                "generationConfig": {"candidateCount": 3},
                "messages": [{"role": "user", "content": "x"}]})
        };
        for (n, want) in [
            (json!(1), 1),
            (json!(3), 3),
            (json!(3.0), 3),
            (json!(128), 128),
            (json!(129), 128),
            (json!(u64::MAX), 128),
            (json!(1e300), 128),
            (json!(0), 1),
            (json!(-3), 1),
            (json!(2.5), 1),
            (json!("3"), 1),
            (json!([3]), 1),
            (json!(true), 1),
            (Value::Null, 1),
        ] {
            assert_eq!(
                priced_for(OpenaiChat, OpenaiChat, &chat(n.clone())),
                want,
                "{n}"
            );
        }
        let unset = json!({"max_tokens": 1000});
        assert_eq!(priced_for(OpenaiChat, OpenaiChat, &unset), 1);

        // Priced as sent: a rebuild for the chat wire keeps `n`, and one for
        // any other holds no count at all.
        let body = chat(json!(3));
        let req = dialect::parse_request(OpenaiChat, &body).unwrap();
        for upstream in [OpenaiChat, OpenaiResponses, AnthropicMessages, GeminiNative] {
            let sent = dialect::build_request(upstream, &req, "m").unwrap();
            let config = sent.get("generationConfig");
            let count = config.and_then(|g| g.get("candidateCount"));
            let want = if upstream == OpenaiChat {
                assert_eq!(sent["n"], 3);
                3
            } else {
                assert!(sent.get("n").is_none() && count.is_none(), "{sent}");
                1
            };
            assert_eq!(
                priced_for(OpenaiChat, upstream, &body),
                want,
                "{upstream:?}"
            );
        }
        // A field another client's wire has no meaning for.
        for client in [OpenaiResponses, AnthropicMessages] {
            for upstream in [OpenaiChat, client, GeminiNative] {
                assert_eq!(priced_for(client, upstream, &body), 1, "{client:?}");
            }
        }
    }

    /// `(priced, raw)` size of a `client` body.
    fn priced(client: ApiDialect, body: &Value) -> (usize, usize) {
        let raw = body.to_string().len();
        (priced_body_len(client, body, raw), raw)
    }

    const CLIENTS: [ApiDialect; 3] = [
        ApiDialect::OpenaiChat,
        ApiDialect::OpenaiResponses,
        ApiDialect::AnthropicMessages,
    ];

    /// A body of `client` with one user turn.
    fn turn(client: ApiDialect, content: Value) -> Value {
        let key = match client {
            ApiDialect::OpenaiResponses => "input",
            _ => "messages",
        };
        json!({"model": "m", key: [{"role": "user", "content": content}]})
    }

    #[test]
    fn an_inline_file_is_priced_as_one_image() {
        use ApiDialect::{AnthropicMessages, OpenaiChat, OpenaiResponses};
        let file = "iVBORw0KGgo+/".repeat(100_000);
        let url = |mime: &str| format!("data:{mime};base64,{file}");
        let source = json!({"type": "base64", "media_type": "image/png", "data": file});
        let result = |content: Value| json!([{"type": "tool_result", "tool_use_id": "t", "content": content}]);
        let part = |client, part: Value| (client, turn(client, json!([part])));
        let item = |item: Value| (OpenaiResponses, json!({"model": "m", "input": [item]}));
        for (client, body) in [
            part(
                OpenaiChat,
                json!({"type": "image_url", "image_url": {"url": url("image/png")}}),
            ),
            part(
                OpenaiChat,
                json!({"type": "image_url", "image_url": url("image/png")}),
            ),
            part(
                OpenaiChat,
                json!({"type": "video_url", "video_url": {"url": url("video/mp4")}}),
            ),
            part(
                OpenaiChat,
                json!({"type": "input_audio", "input_audio": {"data": file, "format": "wav"}}),
            ),
            part(
                OpenaiChat,
                json!({"type": "file", "file": {"file_data": url("application/pdf")}}),
            ),
            part(
                OpenaiChat,
                json!({"type": "file", "file": {"file_data": file, "filename": "a.pdf"}}),
            ),
            // The router's own reply, resent.
            (
                OpenaiChat,
                json!({"model": "m", "messages": [{"role": "assistant", "content": "",
                "images": [{"type": "image_url", "image_url": {"url": url("image/png")}}]}]}),
            ),
            (
                OpenaiChat,
                json!({"model": "m", "messages": [{"role": "tool", "tool_call_id": "t",
                "content": [{"type": "image_url", "image_url": {"url": url("image/png")}}]}]}),
            ),
            part(
                OpenaiResponses,
                json!({"type": "input_image", "image_url": url("image/png")}),
            ),
            part(
                OpenaiResponses,
                json!({"type": "input_file", "file_data": url("application/pdf")}),
            ),
            part(
                OpenaiResponses,
                json!({"type": "input_file", "file_url": url("application/pdf")}),
            ),
            part(
                OpenaiResponses,
                json!({"type": "input_audio", "audio_url": url("audio/wav")}),
            ),
            part(
                OpenaiResponses,
                json!({"type": "input_audio", "input_audio": {"data": file, "format": "wav"}}),
            ),
            item(json!({"type": "image_generation_call", "id": "i", "result": file})),
            item(json!({"type": "function_call_output", "call_id": "c",
                "output": [{"type": "input_image", "image_url": url("image/png")}]})),
            item(json!({"type": "computer_call_output", "call_id": "c",
                "output": {"type": "computer_screenshot", "image_url": url("image/png")}})),
            part(
                AnthropicMessages,
                json!({"type": "image", "source": source}),
            ),
            part(
                AnthropicMessages,
                json!({"type": "image", "source": {"type": "url", "url": url("image/png")}}),
            ),
            part(
                AnthropicMessages,
                json!({"type": "document",
                "source": {"type": "base64", "media_type": "application/pdf", "data": file}}),
            ),
            part(
                AnthropicMessages,
                json!({"type": "document",
                "source": {"type": "content", "content": [{"type": "image", "source": source}]}}),
            ),
            (
                AnthropicMessages,
                turn(
                    AnthropicMessages,
                    result(json!([{"type": "image", "source": source}])),
                ),
            ),
        ] {
            let shape = body.to_string().replace(&file, "FILE");
            let (priced, _) = priced(client, &body);
            assert!((6_000..6_300).contains(&priced), "{priced}: {shape}");
        }
        // Wrapped into lines; and of two files, each counts.
        let lines = "iVBORw0KGgo+/AAA\r\n".repeat(10_000);
        let image = json!({"type": "image", "source": {"type": "base64", "data": lines}});
        let (priced, raw) = priced(
            AnthropicMessages,
            &turn(AnthropicMessages, json!([image, image])),
        );
        assert_eq!(priced, raw - 2 * (lines.trim().len() - 6_000));
    }

    /// A part that holds one file, of a client.
    struct FilePart {
        client: ApiDialect,
        part: Value,
        /// Whether its field takes any file, so says nothing of the type.
        any: bool,
    }

    /// Every part `client`s send a file in, holding `data` as `mime` (none
    /// declared without one).
    fn file_parts(mime: Option<&str>, data: &str) -> Vec<FilePart> {
        use ApiDialect::{AnthropicMessages, OpenaiChat, OpenaiResponses};
        let url = format!("data:{};base64,{data}", mime.unwrap_or_default());
        let mut source = json!({"type": "base64", "data": data});
        if let Some(mime) = mime {
            source["media_type"] = json!(mime);
        }
        let by_url = json!({"type": "url", "url": url});
        let result =
            |part: Value| json!({"type": "tool_result", "tool_use_id": "t", "content": [part]});
        let image = json!({"type": "image", "source": source});
        let document = json!({"type": "document", "source": source});
        [
            (
                OpenaiChat,
                true,
                json!({"type": "file", "file": {"file_data": url}}),
            ),
            (
                OpenaiChat,
                false,
                json!({"type": "image_url", "image_url": {"url": url}}),
            ),
            (
                OpenaiChat,
                false,
                json!({"type": "video_url", "video_url": {"url": url}}),
            ),
            (
                OpenaiChat,
                false,
                json!({"type": "input_audio", "input_audio": {"data": url}}),
            ),
            (
                OpenaiResponses,
                true,
                json!({"type": "input_file", "file_data": url}),
            ),
            (
                OpenaiResponses,
                true,
                json!({"type": "input_file", "file_url": url}),
            ),
            (
                OpenaiResponses,
                false,
                json!({"type": "input_image", "image_url": url}),
            ),
            (
                OpenaiResponses,
                false,
                json!({"type": "input_audio", "audio_url": url}),
            ),
            (
                OpenaiResponses,
                false,
                json!({"type": "input_audio", "input_audio": {"data": url}}),
            ),
            (AnthropicMessages, true, document.clone()),
            (AnthropicMessages, true, result(document)),
            (
                AnthropicMessages,
                true,
                json!({"type": "document", "source": by_url}),
            ),
            (AnthropicMessages, false, image.clone()),
            (AnthropicMessages, false, result(image.clone())),
            (
                AnthropicMessages,
                false,
                json!({"type": "image", "source": by_url}),
            ),
            (
                AnthropicMessages,
                false,
                json!({"type": "document",
                "source": {"type": "content", "content": [image]}}),
            ),
        ]
        .into_iter()
        .map(|(client, any, part)| FilePart { client, part, any })
        .collect()
    }

    /// 40,000 characters of base64: 30,000 bytes decoded.
    fn encoded() -> String {
        "QUJD".repeat(10_000)
    }

    /// What the encoded data alone of a one-part `body` counts as.
    fn file_size(client: ApiDialect, body: &Value, data: &str) -> usize {
        let (priced, raw) = priced(client, body);
        priced - (raw - data.len())
    }

    /// An image, PDF, audio or video counts as one image in any field, file
    /// containers included; every other file as its decoded size, in a field
    /// for images too.
    #[test]
    fn an_inline_file_is_priced_by_its_type() {
        let data = encoded();
        for (mime, want) in [
            ("image/png", 6_000),
            ("IMAGE/PNG; x=y", 6_000),
            ("application/pdf", 6_000),
            ("audio/wav", 6_000),
            ("video/mp4", 6_000),
            ("image/svg+xml", 30_000),
            ("text/plain", 30_000),
            ("text/csv; charset=utf-8", 30_000),
            ("application/json", 30_000),
            ("application/xml", 30_000),
            (
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                30_000,
            ),
        ] {
            for f in file_parts(Some(mime), &data) {
                let size = file_size(f.client, &turn(f.client, json!([f.part])), &data);
                let shape = f.part.to_string().replace(&data, "DATA");
                assert_eq!(size, want, "{:?} {shape}", f.client);
            }
            let part = json!({"inlineData": {"mimeType": mime, "data": data}});
            let body = json!({"contents": [{"role": "user", "parts": [part]}]});
            assert_eq!(
                file_size(ApiDialect::GeminiNative, &body, &data),
                want,
                "{mime}"
            );
        }
    }

    /// With no type declared, the field says what it is, unless it takes any
    /// file: then nobody knows, and it counts as its decoded size.
    #[test]
    fn an_inline_file_of_no_type_is_priced_by_its_field() {
        let data = encoded();
        for f in file_parts(None, &data) {
            let size = file_size(f.client, &turn(f.client, json!([f.part])), &data);
            let shape = f.part.to_string().replace(&data, "DATA");
            let want = if f.any { 30_000 } else { 6_000 };
            assert_eq!(size, want, "{:?} {shape}", f.client);
        }
        let body = json!({"contents": [{"parts": [{"inlineData": {"data": data}}]}]});
        assert_eq!(file_size(ApiDialect::GeminiNative, &body, &data), 30_000);
    }

    /// Types that say nothing of the bytes.
    const GENERIC: [&str; 5] = [
        "",
        "application/octet-stream",
        "Application/Octet-Stream; x=y",
        "binary/octet-stream",
        "application/binary",
    ];

    /// A generic type is none declared: the field decides, as with no type.
    #[test]
    fn an_inline_file_of_a_generic_type_is_priced_by_its_field() {
        let data = encoded();
        for mime in GENERIC {
            for f in file_parts(Some(mime), &data) {
                let size = file_size(f.client, &turn(f.client, json!([f.part])), &data);
                let shape = f.part.to_string().replace(&data, "DATA");
                let want = if f.any { 30_000 } else { 6_000 };
                assert_eq!(size, want, "{:?} {shape}", f.client);
            }
        }
    }

    /// And the file's name decides before the field does.
    #[test]
    fn an_inline_file_of_a_generic_type_is_priced_by_its_name() {
        let data = encoded();
        for mime in GENERIC {
            for (name, want) in [
                (Some("a.pdf"), 6_000),
                (Some("a.PNG"), 6_000),
                (Some("a.avif"), 6_000),
                (Some("a.txt"), 30_000),
                (Some("a.svg"), 30_000),
                (Some("octet-stream"), 30_000),
                (None, 30_000),
            ] {
                for (client, body) in named_file(&format!("data:{mime};base64,{data}"), name) {
                    let size = file_size(client, &body, &data);
                    assert_eq!(size, want, "{client:?} {mime} {name:?}");
                }
            }
        }
    }

    /// Bodies with `file` in each part that takes a file name.
    fn named_file(file: &str, name: Option<&str>) -> [(ApiDialect, Value); 2] {
        use ApiDialect::{OpenaiChat, OpenaiResponses};
        let chat = json!({"type": "file", "file": {"file_data": file, "filename": name}});
        let item = json!({"type": "input_file", "file_data": file, "filename": name});
        [
            (OpenaiChat, turn(OpenaiChat, json!([chat]))),
            (OpenaiResponses, turn(OpenaiResponses, json!([item]))),
        ]
    }

    /// Image types routing does not know by name are priced as images.
    #[test]
    fn an_untyped_image_of_a_rarer_kind_is_priced_as_one() {
        let data = encoded();
        for name in ["a.avif", "a.bmp", "a.tif", "a.tiff", "b.c.AVIF", " a.bmp "] {
            for (client, body) in named_file(&data, Some(name)) {
                assert_eq!(file_size(client, &body, &data), 6_000, "{client:?} {name}");
            }
            // Never against a declared type.
            let text = format!("data:text/plain;base64,{data}");
            for (client, body) in named_file(&text, Some(name)) {
                assert_eq!(file_size(client, &body, &data), 30_000, "{client:?} {name}");
            }
        }
        for name in ["avif", "a.avif.txt", "a.bmpx"] {
            for (client, body) in named_file(&data, Some(name)) {
                assert_eq!(file_size(client, &body, &data), 30_000, "{client:?} {name}");
            }
        }
    }

    /// An Anthropic `document` or `image` declares a type twice when its
    /// data is a `data:` URL.
    fn twice_typed(kind: &str, media_type: &str, url_type: &str, data: &str) -> Value {
        let url = format!("data:{url_type};base64,{data}");
        let source = json!({"type": "base64", "media_type": media_type, "data": url});
        turn(
            ApiDialect::AnthropicMessages,
            json!([{"type": kind, "source": source}]),
        )
    }

    /// Two types that disagree: only a file both call an image, a PDF, audio
    /// or video is priced as one.
    #[test]
    fn an_inline_file_is_priced_by_all_its_declared_types() {
        let data = encoded();
        for (a, b, want) in [
            ("text/plain", "application/pdf", 30_000),
            ("image/svg+xml", "image/png", 30_000),
            ("application/json", "video/mp4", 30_000),
            ("application/pdf", "image/png", 6_000),
            ("application/pdf", "application/pdf", 6_000),
            // A generic one says nothing against the other.
            ("application/octet-stream", "application/pdf", 6_000),
            ("application/octet-stream", "text/plain", 30_000),
        ] {
            for (media_type, url_type) in [(a, b), (b, a)] {
                for kind in ["document", "image"] {
                    let body = twice_typed(kind, media_type, url_type, &data);
                    let size = file_size(ApiDialect::AnthropicMessages, &body, &data);
                    assert_eq!(size, want, "{kind} {media_type} {url_type}");
                }
            }
        }
    }

    /// What a file is priced as changes nothing of how it is routed: a type
    /// is read there as ever, generic ones and the first of two included.
    #[test]
    fn pricing_a_file_does_not_change_its_routing() {
        use pill_router_core::Modality::{File, Image, Pdf};
        let data = encoded();
        let url = |mime: &str| format!("data:{mime};base64,{data}");
        let mut cases = Vec::new();
        for (file, name, kind) in [
            (data.clone(), "a.avif", File),
            (data.clone(), "a.bmp", File),
            (data.clone(), "a.tif", File),
            (data.clone(), "a.tiff", File),
            (data.clone(), "a.pdf", Pdf),
            (url(""), "a.pdf", Pdf),
            (url("application/octet-stream"), "a.pdf", File),
            (url("binary/octet-stream"), "a.pdf", File),
            (url("application/binary"), "a.txt", File),
            (url("application/pdf"), "a.txt", Pdf),
        ] {
            for (client, body) in named_file(&file, Some(name)) {
                cases.push((client, body, kind));
            }
        }
        for (block, media_type, url_type, kind) in [
            ("document", "text/plain", "application/pdf", File),
            ("document", "application/pdf", "text/plain", Pdf),
            (
                "document",
                "application/octet-stream",
                "application/pdf",
                File,
            ),
            ("image", "text/plain", "image/png", Image),
            ("image", "image/png", "text/plain", Image),
        ] {
            let body = twice_typed(block, media_type, url_type, &data);
            cases.push((ApiDialect::AnthropicMessages, body, kind));
        }
        for (client, body, kind) in cases {
            let s = dialect::scan_media(client, &body);
            let what = body.to_string().replace(&data, "DATA");
            assert_eq!(
                s.kinds,
                pill_router_core::ModalitySet::of(&[kind]),
                "{what}"
            );
            assert_eq!(s.nested, pill_router_core::ModalitySet::EMPTY, "{what}");
            assert_eq!(s.inline_bytes, 30_000, "{what}");
            assert!(!s.opaque && !s.wire_items, "{what}");
        }
    }

    /// A file's name says its type when nothing declares it, never against a
    /// declared one.
    #[test]
    fn an_inline_file_of_no_declared_type_is_priced_by_its_name() {
        use ApiDialect::{OpenaiChat, OpenaiResponses};
        let data = encoded();
        let untyped = format!("data:;base64,{data}");
        let text = format!("data:text/plain;base64,{data}");
        let pdf = format!("data:application/pdf;base64,{data}");
        for (name, file, want) in [
            ("a.pdf", &data, 6_000),
            ("report #3.PDF", &data, 6_000),
            ("a.png", &data, 6_000),
            ("a.mp3", &data, 6_000),
            ("a.mp4", &data, 6_000),
            ("a.pdf", &untyped, 6_000),
            ("a.txt", &data, 30_000),
            ("a.csv", &data, 30_000),
            ("a.svg", &data, 30_000),
            ("a.rs", &untyped, 30_000),
            ("a.docx", &data, 30_000),
            ("pdf", &data, 30_000),
            ("a.pdf", &text, 30_000),
            ("a.txt", &pdf, 6_000),
        ] {
            for (client, part) in [
                (
                    OpenaiChat,
                    json!({"type": "file", "file": {"file_data": file, "filename": name}}),
                ),
                (
                    OpenaiResponses,
                    json!({"type": "input_file", "file_data": file, "filename": name}),
                ),
            ] {
                let size = file_size(client, &turn(client, json!([part])), &data);
                assert_eq!(size, want, "{client:?} {name} {}", &file[..20]);
            }
        }
        // By URL: the name counts for a `data:` URL alone.
        let part = json!({"type": "input_file", "file_url": untyped, "filename": "a.pdf"});
        let body = turn(OpenaiResponses, json!([part]));
        assert_eq!(file_size(OpenaiResponses, &body, &data), 6_000);
    }

    /// A text file is priced by its bytes however small or wrapped it is, and
    /// data that is not all base64 is text, counted in full.
    #[test]
    fn a_text_file_is_priced_as_decoded_and_near_base64_in_full() {
        let chat = |data: &str| {
            let url = format!("data:text/plain;base64,{data}");
            let part = json!({"type": "file", "file": {"file_data": url}});
            priced(
                ApiDialect::OpenaiChat,
                &turn(ApiDialect::OpenaiChat, json!([part])),
            )
        };
        let (size, raw) = chat("QUJDRA==");
        assert_eq!(size, raw - 8 + 4);
        let lines = "QUJDQUJDQUJD\r\n".repeat(1_000);
        let (size, raw) = chat(&lines);
        assert_eq!(size, raw - (lines.trim().len() - 9_000));
        for odd in ["!", " ", ".", "\u{e9}"] {
            let (size, raw) = chat(&format!("{}{odd}{}", encoded(), encoded()));
            assert_eq!(size, raw, "{odd:?}");
        }
    }

    /// Text is priced by its length wherever it is, whatever it looks like.
    #[test]
    fn text_that_looks_like_a_file_is_priced_in_full() {
        let prose = "word ".repeat(10_000);
        let hex = "0123456789abcdef".repeat(5_000);
        for text in [
            prose.clone(),
            format!("{prose};base64,"),
            format!("{prose};base64,QUJD"),
            format!("{prose};base64,{hex}"),
            hex.clone(),
            format!("data:image/png;base64,{hex}"),
        ] {
            let mut bodies = Vec::new();
            for client in CLIENTS {
                let kind = match client {
                    ApiDialect::OpenaiResponses => "input_text",
                    _ => "text",
                };
                bodies.push((client, turn(client, json!(text))));
                bodies.push((client, turn(client, json!([{"type": kind, "text": text}]))));
            }
            let input = json!({"type": "image", "source": {"type": "base64", "data": text}});
            bodies.extend([
                // System prompts.
                (ApiDialect::OpenaiChat, json!({"messages": [{"role": "system", "content": text}]})),
                (ApiDialect::OpenaiResponses, json!({"instructions": text, "input": text})),
                (ApiDialect::AnthropicMessages, json!({"system": text, "messages": []})),
                (ApiDialect::AnthropicMessages, json!({"system": [{"type": "text", "text": text}]})),
                // Tool arguments, even shaped as a file part, and results.
                (ApiDialect::OpenaiChat, json!({"messages": [{"role": "assistant", "tool_calls": [
                    {"id": "t", "type": "function", "function": {"name": "f", "arguments": text}}]}]})),
                (ApiDialect::OpenaiChat, json!({"messages": [
                    {"role": "tool", "tool_call_id": "t", "content": text}]})),
                (ApiDialect::OpenaiResponses, json!({"input": [
                    {"type": "function_call", "call_id": "c", "name": "f", "arguments": text},
                    {"type": "function_call_output", "call_id": "c", "output": text},
                    {"type": "function_call_output", "call_id": "c",
                        "output": [{"type": "input_text", "text": text}]}]})),
                (ApiDialect::AnthropicMessages, turn(ApiDialect::AnthropicMessages, json!([
                    {"type": "tool_use", "id": "t", "name": "f", "input": input},
                    {"type": "tool_result", "tool_use_id": "t", "content": text},
                    {"type": "tool_result", "tool_use_id": "t",
                        "content": [{"type": "text", "text": text}]},
                    {"type": "document", "source": {"type": "text", "data": text}}]))),
            ]);
            for (client, body) in bodies {
                let (priced, raw) = priced(client, &body);
                assert_eq!(priced, raw, "{client:?} {}", &body.to_string()[..200]);
            }
        }
        // In a file's own field, text and a data URL's parameters count too.
        let url = |url: String| json!([{"type": "image_url", "image_url": {"url": url}}]);
        for content in [
            url(prose.clone()),
            url(hex.clone()),
            url(format!("{prose};base64,{hex}")),
            url(format!("data:image/png,{hex}")),
            url(format!("data:image/png;base64,{prose}")),
            url(format!("data:image/png;name={prose};base64,QUJD")),
            json!([{"type": "file", "file": {"file_data": prose}}]),
        ] {
            let (priced, raw) = priced(
                ApiDialect::OpenaiChat,
                &turn(ApiDialect::OpenaiChat, content),
            );
            assert_eq!(priced, raw);
        }
    }

    #[tokio::test]
    async fn error_body_read_is_capped_and_time_bounded() {
        let resp = |first: Bytes| {
            let s = futures::stream::once(async move { Ok::<Bytes, std::io::Error>(first) })
                .chain(futures::stream::pending());
            reqwest::Response::from(
                http::Response::builder()
                    .status(500)
                    .body(reqwest::Body::wrap_stream(s))
                    .unwrap(),
            )
        };
        let far = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let started = std::time::Instant::now();
        let big = read_error_body(resp(Bytes::from(vec![b'x'; 200 * 1024])), far).await;
        assert_eq!(big.len(), MAX_ERROR_BODY);
        let soon = tokio::time::Instant::now() + std::time::Duration::from_millis(300);
        let partial = read_error_body(resp(Bytes::from_static(b"{\"err")), soon).await;
        assert_eq!(partial, "{\"err");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn assembled_stream_error_is_not_a_200() {
        let mut a = dialect::Assembled::default();
        a.push(&StreamEvent::TextDelta {
            text: "partial".into(),
        });
        a.push(&StreamEvent::Error {
            kind: ErrorKind::Transient,
            message: "connection reset".into(),
        });
        let r = assembled_response(ApiDialect::AnthropicMessages, "m", &a);
        assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
        let mut q = dialect::Assembled::default();
        q.push(&StreamEvent::Error {
            kind: ErrorKind::QuotaExhausted,
            message: "usage limit".into(),
        });
        let r = assembled_response(ApiDialect::OpenaiChat, "m", &q);
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
        let mut ok = dialect::Assembled::default();
        ok.push(&StreamEvent::TextDelta { text: "hi".into() });
        assert_eq!(
            assembled_response(ApiDialect::OpenaiChat, "m", &ok).status(),
            StatusCode::OK
        );
    }

    fn sse_source(frames: &[Value], chunk: usize) -> Source {
        let body: String = frames
            .iter()
            .map(|v| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap()))
            .collect();
        let parts: Vec<Result<Bytes, reqwest::Error>> = body
            .as_bytes()
            .chunks(chunk)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        Source::Sse {
            body: futures::stream::iter(parts).boxed(),
            parser: SseParser::new(),
            decoder: dialect::decoder_for(ApiDialect::OpenaiResponses),
            done: false,
            idle: std::time::Duration::from_secs(5),
            errors: ReplyErrors::default(),
        }
    }

    fn delta(text: &str) -> Value {
        json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": text})
    }

    async fn body_json(r: Response) -> Value {
        let b = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&b).unwrap()
    }

    async fn drain(src: &mut Source, lossless: bool, cap: usize) -> Drained {
        drain_non_stream(
            src,
            Vec::new(),
            |_| {},
            true,
            lossless.then(ResponsesCollector::default),
            cap,
        )
        .await
    }

    #[test]
    fn assemble_cap_is_32_mib() {
        assert_eq!(MAX_NON_STREAM_ASSEMBLE_BYTES, 32 * 1024 * 1024);
    }

    #[tokio::test]
    async fn sse_eof_without_terminal_event_is_a_502_not_a_completed_200() {
        let frames = [
            json!({"type": "response.created", "response": {"id": "resp_1", "output": []}}),
            delta("partial answ"),
        ];
        for lossless in [false, true] {
            let mut src = sse_source(&frames, 9);
            let d = drain(&mut src, lossless, MAX_NON_STREAM_ASSEMBLE_BYTES).await;
            assert!(matches!(d, Drained::Truncated));
            for client in [ApiDialect::OpenaiResponses, ApiDialect::AnthropicMessages] {
                let mut src = sse_source(&frames, 9);
                let d = drain(&mut src, lossless, MAX_NON_STREAM_ASSEMBLE_BYTES).await;
                let r = drained_response(client, "m", true, d);
                assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
                let v = body_json(r).await;
                assert!(
                    v.to_string()
                        .contains("upstream stream ended before completion"),
                    "{v}"
                );
            }
        }
    }

    #[tokio::test]
    async fn stream_over_the_assembly_cap_stops_reading_with_a_502() {
        let mut frames = vec![json!({"type": "response.created", "response": {"id": "r"}})];
        frames.extend((0..200).map(|_| delta(&"x".repeat(100))));
        frames.push(json!({"type": "response.completed", "response": {"id": "r", "output": []}}));
        for lossless in [false, true] {
            let mut src = sse_source(&frames, 512);
            let d = drain(&mut src, lossless, 4 * 1024).await;
            assert!(matches!(d, Drained::TooLarge(_)));
            // Reading stopped at the cap: the rest of the body is still unread.
            assert!(src.next().await.is_some(), "drain read past the cap");
            let r = drained_response(ApiDialect::OpenaiResponses, "m", true, d);
            assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
            let v = body_json(r).await;
            assert!(
                v.to_string().contains("exceeded maximum buffered size"),
                "{v}"
            );
            // The same reply under the real cap completes, text included.
            let mut src = sse_source(&frames, 512);
            let d = drain(&mut src, lossless, MAX_NON_STREAM_ASSEMBLE_BYTES).await;
            let r = drained_response(ApiDialect::OpenaiResponses, "m", true, d);
            assert_eq!(r.status(), StatusCode::OK);
            let v = body_json(r).await;
            assert_eq!(
                v["output"][0]["content"][0]["text"],
                "x".repeat(20_000),
                "lossless={lossless}"
            );
        }
    }

    /// What a decoder holds back (an interleaved tool call) counts toward the
    /// cap as it is read, not only once it is handed out.
    #[tokio::test]
    async fn held_tool_calls_count_toward_the_assembly_cap() {
        let call = |index: u64, args: &str| {
            let v = json!({"id": "c", "choices": [{"index": 0, "delta": {"tool_calls": [
                {"index": index, "id": format!("call_{index}"),
                    "function": {"name": "f", "arguments": args}}]}}]});
            format!("data: {v}\n\n")
        };
        let more = json!({"id": "c", "choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 1, "function": {"arguments": "x".repeat(100)}}]}}]});
        let mut frames = vec![call(0, "{"), call(1, "{\"")];
        frames.extend((0..200).map(|_| format!("data: {more}\n\n")));
        let parts: Vec<Result<Bytes, reqwest::Error>> =
            frames.into_iter().map(|f| Ok(Bytes::from(f))).collect();
        let mut src = Source::Sse {
            body: futures::stream::iter(parts).boxed(),
            parser: SseParser::new(),
            decoder: dialect::decoder_for(ApiDialect::OpenaiChat),
            done: false,
            idle: std::time::Duration::from_secs(5),
            errors: ReplyErrors::default(),
        };
        let d = drain(&mut src, false, 4 * 1024).await;
        assert!(matches!(d, Drained::TooLarge(_)));
        assert!(src.next().await.is_some(), "drain read past the cap");
    }

    #[tokio::test]
    async fn lossless_empty_completed_output_falls_back_to_assembled_deltas() {
        // Deltas only: no `output_item.done`, and `output: []` at the end.
        let frames = [
            json!({"type": "response.created", "response": {"id": "resp_up", "output": []}}),
            delta("hello "),
            delta("world"),
            json!({"type": "response.completed", "response": {"id": "resp_up",
                "status": "completed", "output": [], "usage": {"input_tokens": 2}}}),
        ];
        let mut src = sse_source(&frames, 17);
        let d = drain(&mut src, true, MAX_NON_STREAM_ASSEMBLE_BYTES).await;
        let r = drained_response(ApiDialect::OpenaiResponses, "m", true, d);
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["output"][0]["content"][0]["text"], "hello world", "{v}");
        assert_eq!(v["id"], "resp_up");

        // A genuinely empty reply still gets the upstream's own object.
        let frames = [
            json!({"type": "response.created", "response": {"id": "resp_up", "output": []}}),
            json!({"type": "response.completed", "response": {"id": "resp_up",
                "status": "completed", "output": [], "marker": 1}}),
        ];
        let mut src = sse_source(&frames, 17);
        let d = drain(&mut src, true, MAX_NON_STREAM_ASSEMBLE_BYTES).await;
        let v = body_json(drained_response(ApiDialect::OpenaiResponses, "m", true, d)).await;
        assert_eq!(v["marker"], 1, "{v}");
        assert_eq!(v["output"], json!([]));
    }

    fn json_source(v: &Value) -> Source {
        let parts: Vec<Result<Bytes, reqwest::Error>> =
            vec![Ok(Bytes::from(serde_json::to_vec(v).unwrap()))];
        Source::Json {
            body: Some(futures::stream::iter(parts).boxed()),
            dialect: ApiDialect::OpenaiResponses,
            idle: std::time::Duration::from_secs(5),
            errors: ReplyErrors::default(),
        }
    }

    #[tokio::test]
    async fn assembly_cap_applies_to_streams_not_to_json_bodies() {
        let text = "y".repeat(8 * 1024);
        let cap = 1024;
        // A JSON body arrives whole (bounded by `MAX_JSON_BODY`): no cap.
        let body = json!({"id": "resp_json", "status": "completed", "output": [
            {"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": text}]}]});
        let mut src = json_source(&body);
        let d = drain(&mut src, false, cap).await;
        assert!(matches!(d, Drained::Done { .. }));
        let r = drained_response(ApiDialect::OpenaiChat, "m", true, d);
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["choices"][0]["message"]["content"], text);

        // The same text streamed over SSE is capped.
        let frames = [
            json!({"type": "response.created", "response": {"id": "r"}}),
            delta(&text),
            json!({"type": "response.completed", "response": {"id": "r", "output": []}}),
        ];
        let mut src = sse_source(&frames, 512);
        let d = drain(&mut src, false, cap).await;
        assert!(matches!(d, Drained::TooLarge(_)));
        let r = drained_response(ApiDialect::OpenaiChat, "m", true, d);
        assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn completed_responses_stream_is_returned_losslessly() {
        let msg = json!({"type": "message", "id": "msg_up", "role": "assistant",
            "status": "completed", "content": [{"type": "output_text", "text": "hi",
                "annotations": [{"type": "url_citation", "url": "https://example.com"}]}]});
        let frames = [
            json!({"type": "response.created", "response": {"id": "resp_up", "output": []}}),
            delta("hi"),
            json!({"type": "response.output_item.done", "output_index": 0, "item": msg}),
            json!({"type": "response.completed", "response": {"id": "resp_up",
                "status": "completed", "output": [], "usage": {"input_tokens": 2},
                "extra_field": 1}}),
        ];
        let mut src = sse_source(&frames, 13);
        let d = drain(&mut src, true, MAX_NON_STREAM_ASSEMBLE_BYTES).await;
        let r = drained_response(ApiDialect::OpenaiResponses, "client-model", true, d);
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["id"], "resp_up");
        assert_eq!(v["object"], "response");
        assert_eq!(v["model"], "client-model");
        assert_eq!(v["extra_field"], 1);
        assert_eq!(v["output"], json!([msg]));
    }

    #[tokio::test]
    async fn in_stream_error_after_output_is_an_error_not_truncation_or_200() {
        let frames = [
            json!({"type": "response.created", "response": {"id": "r"}}),
            delta("partial"),
            json!({"type": "response.failed", "response": {"error":
                {"code": "context_length_exceeded", "message": "too long"}}}),
        ];
        for lossless in [false, true] {
            let mut src = sse_source(&frames, 11);
            let d = drain(&mut src, lossless, MAX_NON_STREAM_ASSEMBLE_BYTES).await;
            let r = drained_response(ApiDialect::OpenaiResponses, "m", true, d);
            assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        }
    }

    fn anthropic_source(body: &str) -> Source {
        dialect_source(body, ApiDialect::AnthropicMessages)
    }

    fn dialect_source(body: &str, dialect: ApiDialect) -> Source {
        let parts: Vec<Result<Bytes, reqwest::Error>> = vec![Ok(Bytes::from(body.to_string()))];
        Source::Sse {
            body: futures::stream::iter(parts).boxed(),
            parser: SseParser::new(),
            decoder: dialect::decoder_for(dialect),
            done: false,
            idle: std::time::Duration::from_secs(5),
            errors: ReplyErrors::default(),
        }
    }

    fn anthropic_sse(frames: &[Value]) -> String {
        frames
            .iter()
            .map(|v| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap()))
            .collect()
    }

    fn content_free(stop: &str, output_tokens: u64) -> String {
        anthropic_sse(&[
            json!({"type": "message_start", "message": {"id": "msg_1", "model": "m",
                "usage": {"input_tokens": 12}}}),
            json!({"type": "message_delta", "delta": {"stop_reason": stop},
                "usage": {"output_tokens": output_tokens}}),
            json!({"type": "message_stop"}),
        ])
    }

    async fn peek_body(body: &str) -> Peek {
        let mut src = anthropic_source(body);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        peek(
            &mut src,
            true,
            tokio::time::Instant::now(),
            deadline,
            &mut Usage::default(),
        )
        .await
    }

    /// A Claude 5.x keepalive commits the peek but sets no first-output
    /// time; real output in the peeked window does.
    #[tokio::test]
    async fn peek_commits_on_a_keepalive_but_times_only_real_output() {
        let frame = |v: Value| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap());
        let mut body = [
            json!({"type": "message_start", "message": {"id": "m"}}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": ""}}),
        ]
        .map(frame)
        .concat();
        let Peek::Committed {
            first_output_ms, ..
        } = peek_body(&body).await
        else {
            panic!("a keepalive commits");
        };
        assert_eq!(first_output_ms, None);
        body.push_str(&frame(json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "Let me see"}})));
        let Peek::Committed {
            first_output_ms, ..
        } = peek_body(&body).await
        else {
            panic!("output commits");
        };
        assert!(first_output_ms.is_some());
        // A whole JSON reply (compaction, web search) commits with no
        // progress event: the reply itself is its first output.
        let mut src = anthropic_source(&frame(
            json!({"type": "message_start", "message": {"id": "m"}}),
        ));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let Peek::Committed {
            ttft_ms,
            first_output_ms,
            ..
        } = peek(
            &mut src,
            false,
            tokio::time::Instant::now(),
            deadline,
            &mut Usage::default(),
        )
        .await
        else {
            panic!("any body commits without require_progress");
        };
        assert_eq!(first_output_ms, Some(ttft_ms));
    }

    #[tokio::test]
    async fn content_free_refusal_commits_instead_of_being_empty() {
        match peek_body(&content_free("refusal", 0)).await {
            Peek::Committed { buffered, .. } => {
                let stopped = buffered
                    .iter()
                    .flat_map(|c| &c.events)
                    .any(|e| matches!(e, StreamEvent::Stop { reason } if reason == "refusal"));
                assert!(stopped);
            }
            _ => panic!("a refusal must commit"),
        }
    }

    #[tokio::test]
    async fn genuine_empty_end_turn_is_empty_with_diagnostics() {
        let body = content_free("end_turn", 0);
        let Peek::Empty(info) = peek_body(&body).await else {
            panic!("an empty end_turn must stay empty");
        };
        assert!(info.decoded);
        assert_eq!(info.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(info.input_tokens, Some(12));
        assert_eq!(info.output_tokens, Some(0));
        assert_eq!(info.body_kind, BodyKind::Sse);
        assert_eq!(info.buffered_bytes, body.len());
        assert_eq!(info.event_kinds, ["message_start", "usage", "stop"]);
        assert_eq!(info.upstream_request_id, None);
        assert_eq!(
            info.suffix(true),
            format!(
                " (stop_reason=end_turn, output_tokens=0, body=sse, bytes={})",
                body.len()
            )
        );
        assert_eq!(
            info.suffix(false),
            " (stop_reason=end_turn, output_tokens=0)"
        );
    }

    #[tokio::test]
    async fn opaque_blocks_commit_but_empty_redacted_thinking_does_not() {
        let start = json!({"type": "message_start", "message": {"id": "msg_1"}});
        let stop = json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}});
        let block = |b: Value| {
            anthropic_sse(&[
                start.clone(),
                json!({"type": "content_block_start", "index": 0, "content_block": b}),
                json!({"type": "content_block_stop", "index": 0}),
                stop.clone(),
            ])
        };
        let committed = [
            json!({"type": "redacted_thinking", "data": "EmwKAhgBEgy"}),
            json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {}}),
            json!({"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": []}),
            json!({"type": "compaction", "content": "summary"}),
        ];
        for b in committed {
            assert!(
                matches!(peek_body(&block(b.clone())).await, Peek::Committed { .. }),
                "{b}"
            );
        }
        for b in [
            json!({"type": "redacted_thinking", "data": ""}),
            json!({"type": "compaction"}),
        ] {
            assert!(
                matches!(peek_body(&block(b.clone())).await, Peek::Empty(_)),
                "{b}"
            );
        }
    }

    #[tokio::test]
    async fn a_max_tokens_stop_that_spent_tokens_commits() {
        for n in [1, 32000] {
            let Peek::Committed {
                budget_stop: Some(info),
                ..
            } = peek_body(&content_free("max_tokens", n)).await
            else {
                panic!("max_tokens with {n} output tokens must commit as a budget stop");
            };
            assert_eq!(info.stop_reason.as_deref(), Some("max_tokens"));
            assert_eq!(info.output_tokens, Some(n));
            assert_eq!(info.input_tokens, Some(12));
        }
        // A reply with content commits on its progress, not as a budget stop.
        let text = anthropic_sse(&[
            json!({"type": "message_start", "message": {"id": "msg_1"}}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": "cut of"}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"},
                "usage": {"output_tokens": 2}}),
        ]);
        let Peek::Committed { budget_stop, .. } = peek_body(&text).await else {
            panic!("text must commit");
        };
        assert!(budget_stop.is_none());
    }

    #[tokio::test]
    async fn a_gemini_reply_with_only_a_trailing_signature_stays_empty() {
        let peek_gemini = |chunks: &[Value]| {
            let body: String = chunks.iter().map(|v| format!("data: {v}\n\n")).collect();
            async move {
                let mut src = dialect_source(&body, ApiDialect::GeminiNative);
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                peek(
                    &mut src,
                    true,
                    tokio::time::Instant::now(),
                    deadline,
                    &mut Usage::default(),
                )
                .await
            }
        };
        let usage = json!({"promptTokenCount": 5, "candidatesTokenCount": 0,
            "thoughtsTokenCount": 812});
        for part in [
            json!({"text": "", "thoughtSignature": "AYsignature"}),
            json!({"text": "", "thought": true, "thoughtSignature": "AYsignature"}),
        ] {
            let chunk = json!({"candidates": [{"content": {"role": "model", "parts": [part]},
                "finishReason": "STOP"}], "usageMetadata": usage});
            let Peek::Empty(info) = peek_gemini(&[chunk]).await else {
                panic!("a signed empty Gemini reply must fail over: {part}");
            };
            assert!(info.decoded);
            assert!(info.event_kinds.contains(&"signature_delta"), "{part}");
        }
        // The same signature on a real answer still commits.
        let chunk = json!({"candidates": [{"content": {"role": "model", "parts": [
            {"text": "hi", "thoughtSignature": "AYsignature"}]}, "finishReason": "STOP"}],
            "usageMetadata": usage});
        assert!(matches!(
            peek_gemini(&[chunk]).await,
            Peek::Committed { .. }
        ));
    }

    #[tokio::test]
    async fn content_free_stops_without_a_spent_budget_stay_empty() {
        // max_tokens with no output tokens, or no usage at all.
        let Peek::Empty(info) = peek_body(&content_free("max_tokens", 0)).await else {
            panic!("max_tokens with 0 output tokens must stay empty");
        };
        assert_eq!(info.stop_reason.as_deref(), Some("max_tokens"));
        let no_usage = anthropic_sse(&[
            json!({"type": "message_start", "message": {"id": "msg_1"}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}}),
            json!({"type": "message_stop"}),
        ]);
        let Peek::Empty(info) = peek_body(&no_usage).await else {
            panic!("max_tokens with no usage must stay empty");
        };
        assert_eq!(info.output_tokens, None);
        // Any other stop with output tokens but no content stays empty.
        for stop in ["end_turn", "tool_use", "stop_sequence"] {
            assert!(
                matches!(peek_body(&content_free(stop, 1)).await, Peek::Empty(_)),
                "{stop}"
            );
        }
        let no_stop = anthropic_sse(&[
            json!({"type": "message_start", "message": {"id": "msg_1",
                "usage": {"input_tokens": 3, "output_tokens": 5}}}),
            json!({"type": "message_stop"}),
        ]);
        assert!(matches!(peek_body(&no_stop).await, Peek::Empty(_)));
    }

    #[tokio::test]
    async fn omitted_thinking_with_only_a_signature_commits() {
        let body = |keepalive: bool, sig: &str| {
            let mut frames = vec![
                json!({"type": "message_start", "message": {"id": "msg_1", "model": "m",
                    "usage": {"input_tokens": 3}}}),
                json!({"type": "content_block_start", "index": 0,
                    "content_block": {"type": "thinking", "thinking": ""}}),
            ];
            if keepalive {
                frames.push(json!({"type": "content_block_delta", "index": 0,
                    "delta": {"type": "thinking_delta", "thinking": ""}}));
            }
            frames.extend([
                json!({"type": "content_block_delta", "index": 0,
                    "delta": {"type": "signature_delta", "signature": sig}}),
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                    "usage": {"output_tokens": 0}}),
                json!({"type": "message_stop"}),
            ]);
            anthropic_sse(&frames)
        };
        // Stop reason and usage are set so only the signature can commit it.
        let sig = "S".repeat(140 * 1024);
        assert!(matches!(
            peek_body(&body(false, &sig)).await,
            Peek::Committed { .. }
        ));
        assert!(matches!(peek_body(&body(false, "")).await, Peek::Empty(_)));
        // An empty thinking delta is the model reasoning (Claude 5.6 sends
        // one about once a second while it thinks): it commits.
        assert!(matches!(
            peek_body(&body(true, "")).await,
            Peek::Committed { .. }
        ));
    }

    #[tokio::test]
    async fn a_non_api_body_is_empty_but_not_decoded() {
        let Peek::Empty(info) = peek_body("<!doctype html><p>Sign in</p>").await else {
            panic!("an HTML page has no progress");
        };
        assert!(!info.decoded);
        assert_eq!(info.stop_reason, None);
        assert_eq!(info.output_tokens, None);
        assert!(info.event_kinds.is_empty());
        assert_eq!(info.suffix(false), "");
    }

    #[test]
    fn upstream_request_id_is_bounded_printable_ascii() {
        assert_eq!(
            upstream_request_id(&hdrs(&[("request-id", "req_01abc")])).as_deref(),
            Some("req_01abc")
        );
        assert_eq!(
            upstream_request_id(&hdrs(&[("x-request-id", "id 1 2")])).as_deref(),
            Some("id12")
        );
        assert_eq!(
            upstream_request_id(&hdrs(&[("anthropic-request-id", "a")])).as_deref(),
            Some("a")
        );
        let long = "r".repeat(500);
        assert_eq!(
            upstream_request_id(&hdrs(&[("request-id", long.as_str())]))
                .unwrap()
                .len(),
            MAX_DIAG_ID
        );
        assert_eq!(upstream_request_id(&hdrs(&[("request-id", "   ")])), None);
        assert_eq!(
            upstream_request_id(&hdrs(&[("authorization", "Bearer x")])),
            None
        );
    }

    const EFFORT_400: &str = r#"{"error":{"message":"Unsupported reasoning_effort for this model. Supported values: none, low, high, xhigh, max.","type":"unsupported_parameter","code":"unsupported_parameter"}}"#;

    /// `(body, from, to)` of [`effort_retry_body`].
    fn clamp_parts(
        body: &Value,
        dialect: ApiDialect,
        error_text: &str,
    ) -> Option<(Value, String, &'static str)> {
        effort_retry_body(body, dialect, error_text).map(|r| (r.body, r.from, r.to))
    }

    fn chat_effort(e: &str) -> Value {
        json!({"model": "m", "messages": [], "reasoning_effort": e})
    }

    fn responses_effort(e: &str) -> Value {
        json!({"model": "m", "input": "hi", "reasoning": {"effort": e, "summary": "auto"}})
    }

    fn unsupported(list: &str) -> String {
        json!({"error": {
            "message": format!("Unsupported reasoning_effort for this model. Supported values: {list}."),
            "type": "unsupported_parameter",
            "code": "unsupported_parameter"
        }})
        .to_string()
    }

    #[test]
    fn effort_retry_picks_the_nearest_supported_effort_ties_up() {
        let body = chat_effort("medium");
        let (retry, from, to) = clamp_parts(&body, ApiDialect::OpenaiChat, EFFORT_400).unwrap();
        assert_eq!((from.as_str(), to), ("medium", "high"));
        assert_eq!(retry["reasoning_effort"], "high");
        assert_eq!(retry["messages"], body["messages"]);
        // The original body is untouched for the next key.
        assert_eq!(body["reasoning_effort"], "medium");

        // An upper-case request is matched and named lower-case.
        let (_, from, to) =
            clamp_parts(&chat_effort("MEDIUM"), ApiDialect::OpenaiChat, EFFORT_400).unwrap();
        assert_eq!((from.as_str(), to), ("medium", "high"));
        // Above the list, the top non-`none` effort.
        let (_, _, to) = clamp_parts(
            &chat_effort("ultra"),
            ApiDialect::OpenaiChat,
            &unsupported("low, medium, high"),
        )
        .unwrap();
        assert_eq!(to, "high");
    }

    #[test]
    fn effort_retry_names_the_supported_ladder_in_canonical_order() {
        let r =
            effort_retry_body(&chat_effort("medium"), ApiDialect::OpenaiChat, EFFORT_400).unwrap();
        assert_eq!(r.supported, vec!["none", "low", "high", "xhigh", "max"]);
        // Listed out of order, with repeats and unknown names.
        let r = effort_retry_body(
            &chat_effort("medium"),
            ApiDialect::OpenaiChat,
            &unsupported("max, high, turbo, LOW, high, none"),
        )
        .unwrap();
        assert_eq!((r.from.as_str(), r.to), ("medium", "high"));
        assert_eq!(r.supported, vec!["none", "low", "high", "max"]);
    }

    #[test]
    fn effort_retry_never_drops_thinking_to_none() {
        let (_, from, to) = clamp_parts(
            &chat_effort("minimal"),
            ApiDialect::OpenaiChat,
            &unsupported("none, low, high"),
        )
        .unwrap();
        assert_eq!((from.as_str(), to), ("minimal", "low"));
        assert!(
            effort_retry_body(
                &chat_effort("low"),
                ApiDialect::OpenaiChat,
                &unsupported("none")
            )
            .is_none()
        );
    }

    #[test]
    fn effort_retry_never_turns_thinking_on() {
        assert!(
            effort_retry_body(
                &chat_effort("none"),
                ApiDialect::OpenaiChat,
                &unsupported("low, high")
            )
            .is_none()
        );
    }

    #[test]
    fn effort_retry_reads_openai_responses_errors() {
        let err = json!({"error": {
            "message": "Invalid value: 'xhigh'. Supported values are: 'low', 'medium', 'high'.",
            "type": "invalid_request_error",
            "param": "reasoning.effort",
            "code": null
        }})
        .to_string();
        let body = responses_effort("xhigh");
        let (retry, from, to) = clamp_parts(&body, ApiDialect::OpenaiResponses, &err).unwrap();
        assert_eq!((from.as_str(), to), ("xhigh", "high"));
        assert_eq!(
            retry["reasoning"],
            json!({"effort": "high", "summary": "auto"})
        );

        // The list may end with `and`, sit in brackets, or follow a bare `:`.
        for msg in [
            "Unsupported value: 'reasoning.effort' does not support 'xhigh' with this model. Supported values are: 'low', 'medium', and 'high'.",
            "reasoning.effort xhigh is not allowed (supported values: [low, medium, high])",
            "reasoning_effort: supported values: `low` | `high`\nsee docs",
        ] {
            let (_, _, to) = clamp_parts(&body, ApiDialect::OpenaiResponses, msg).unwrap();
            assert_eq!(to, "high", "{msg}");
        }
        // A body without the dialect's field is not retried.
        assert!(effort_retry_body(&body, ApiDialect::OpenaiChat, &err).is_none());
        assert!(
            effort_retry_body(&chat_effort("xhigh"), ApiDialect::OpenaiResponses, &err).is_none()
        );
    }

    #[test]
    fn effort_retry_ignores_errors_about_other_fields() {
        let body = chat_effort("medium");
        for (param, list) in [
            ("model", "low, high"),
            ("service_tier", "auto, default, flex, priority"),
            ("tool_choice", "none, auto, required"),
        ] {
            let err = json!({"error": {
                "message": format!("Invalid value for {param}. Supported values: {list}."),
                "type": "invalid_request_error",
                "param": param
            }})
            .to_string();
            assert!(
                effort_retry_body(&body, ApiDialect::OpenaiChat, &err).is_none(),
                "{param}"
            );
        }
        // Names the effort but lists nothing usable.
        for err in [
            r#"{"error":{"message":"reasoning_effort is not supported for this model","param":"reasoning_effort"}}"#,
            r#"{"error":{"message":"Unsupported reasoning_effort. Supported values: fast, slow."}}"#,
            "upstream said no",
        ] {
            assert!(
                effort_retry_body(&body, ApiDialect::OpenaiChat, err).is_none(),
                "{err}"
            );
        }
    }

    #[test]
    fn effort_retry_lets_a_named_param_decide_alone() {
        let body = chat_effort("medium");
        // `param` names another field: its text mentioning the effort is
        // ignored, though it would clamp `xhigh` to `high` otherwise.
        let msg = "verbosity cannot be combined with reasoning_effort here. Supported values: 'medium', 'high'.";
        let err = json!({"error": {
            "message": msg,
            "type": "invalid_request_error",
            "param": "verbosity"
        }})
        .to_string();
        let xhigh = chat_effort("xhigh");
        assert!(effort_retry_body(&xhigh, ApiDialect::OpenaiChat, &err).is_none());
        let (_, _, to) = clamp_parts(&xhigh, ApiDialect::OpenaiChat, msg).unwrap();
        assert_eq!(to, "high");
        // A null, empty or blank `param` falls back to the text.
        for param in [Value::Null, json!(""), json!("  ")] {
            let err = json!({"error": {
                "message": "Unsupported reasoning_effort for this model. Supported values: low, high.",
                "type": "invalid_request_error",
                "param": param
            }})
            .to_string();
            let (_, from, to) =
                clamp_parts(&body, ApiDialect::OpenaiChat, &err).unwrap_or_else(|| panic!("{err}"));
            assert_eq!((from.as_str(), to), ("medium", "high"), "{err}");
        }
        // A padded or upper-case `param` still names the effort.
        let err = json!({"error": {
            "message": "Invalid value. Supported values: low, high.",
            "param": " Reasoning_Effort "
        }})
        .to_string();
        let (_, _, to) = clamp_parts(&body, ApiDialect::OpenaiChat, &err).unwrap();
        assert_eq!(to, "high");
    }

    #[test]
    fn effort_retry_skips_unsupported_values_lists() {
        let body = chat_effort("xhigh");
        let err =
            |msg: &str| json!({"error": {"message": msg, "param": "reasoning_effort"}}).to_string();
        let both =
            err("Unsupported values: 'xhigh'. Supported values are: 'low', 'medium', 'high'.");
        let (_, from, to) = clamp_parts(&body, ApiDialect::OpenaiChat, &both).unwrap();
        assert_eq!((from.as_str(), to), ("xhigh", "high"));
        assert!(
            effort_retry_body(
                &body,
                ApiDialect::OpenaiChat,
                &err("Unsupported values: 'xhigh'.")
            )
            .is_none()
        );
        assert_eq!(
            supported_efforts("Unsupported values: 'xhigh'."),
            Vec::<usize>::new()
        );
        assert_eq!(
            supported_efforts("supported values: low, high"),
            supported_efforts("x (supported values: low, high)")
        );
    }

    #[test]
    fn effort_retry_skips_an_effort_already_supported() {
        assert!(
            effort_retry_body(&chat_effort("high"), ApiDialect::OpenaiChat, EFFORT_400).is_none()
        );
        assert!(
            effort_retry_body(&chat_effort("turbo"), ApiDialect::OpenaiChat, EFFORT_400).is_none()
        );
    }

    #[test]
    fn local_retry_after_rounds_up_and_caps() {
        let now = Utc::now();
        let at = |ms: i64| Some(now + ChronoDuration::milliseconds(ms));
        assert_eq!(local_retry_after_values(at(999), now), Some((1, 999)));
        assert_eq!(local_retry_after_values(at(1000), now), Some((1, 1000)));
        assert_eq!(local_retry_after_values(at(1001), now), Some((2, 1001)));
        assert_eq!(local_retry_after_values(at(5000), now), Some((5, 5000)));
        // Sub-millisecond waits round up too.
        let tiny = Some(now + ChronoDuration::microseconds(1));
        assert_eq!(local_retry_after_values(tiny, now), Some((1, 1)));
        // Already free (or no time at all): no header.
        assert_eq!(local_retry_after_values(at(0), now), None);
        assert_eq!(local_retry_after_values(at(-1500), now), None);
        assert_eq!(local_retry_after_values(None, now), None);
        // The cap: exactly 300s still counts; a millisecond more does not.
        let cap = LOCAL_RETRY_AFTER_MAX_SECS * 1000;
        assert_eq!(local_retry_after_values(at(cap), now), Some((300, cap)));
        assert_eq!(local_retry_after_values(at(cap + 1), now), None);
        assert_eq!(local_retry_after_values(at(3_600_000), now), None);
    }

    #[test]
    fn a_dry_pool_starts_exactly_where_the_hint_ends() {
        let now = Utc::now();
        let at = |ms: i64| Some(now + ChronoDuration::milliseconds(ms));
        let cap = LOCAL_RETRY_AFTER_MAX_SECS * 1000;
        // Exactly one of the hint and the dry pool, past `now`.
        for ms in [1, 999, 60_000, cap - 1, cap, cap + 1, 1_200_000, 3_600_000] {
            let hinted = local_retry_after_values(at(ms), now).is_some();
            let dry = dry_pool_until(at(ms), now).is_some();
            assert!(hinted != dry, "{ms}ms: hint {hinted}, dry {dry}");
        }
        assert_eq!(dry_pool_until(at(cap), now), None);
        assert_eq!(dry_pool_until(at(cap + 1), now), at(cap + 1));
        // No time (unknown, or only never), or one already past: neither.
        for t in [None, at(0), at(-1), at(-3_600_000)] {
            assert_eq!(dry_pool_until(t, now), None, "{t:?}");
        }
    }

    #[test]
    fn router_503_reasons_are_the_four_contract_values() {
        let all = [
            Router503::NoCapacity,
            Router503::SessionLimit,
            Router503::CompactionUnsupported,
            Router503::AllTargetsFailed,
        ];
        let values: Vec<_> = all.iter().map(|w| w.as_str()).collect();
        assert_eq!(
            values,
            [
                "no_capacity",
                "session_limit",
                "compaction_unsupported",
                "all_targets_failed"
            ]
        );
        for why in all {
            let r = router_503(ApiDialect::OpenaiChat, "overloaded_error", why, "m");
            assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(r.headers()[ROUTER_ERROR_HEADER], why.as_str());
            assert_eq!(r.headers().get_all(ROUTER_ERROR_HEADER).iter().count(), 1);
        }
    }

    /// Every case of the router's own capacity 503 names the reason its
    /// caller gives (`no_capacity`, or `all_targets_failed` once every
    /// target was tried), and nothing else about it changes: status, body,
    /// error type, `Retry-After`, `retry-after-ms` and `x-should-retry` are
    /// as they were.
    #[tokio::test]
    async fn local_capacity_503_names_its_reason_and_keeps_its_headers() {
        let now = Utc::now();
        let hv =
            |r: &Response, n: &str| r.headers().get(n).map(|v| v.to_str().unwrap().to_string());
        // (earliest, dry, hint)
        let cases = [
            // Dry past the cap: told not to retry, no hint.
            (Some(now + ChronoDuration::seconds(1_200)), true, None),
            // Within the cap: the usual hint.
            (
                Some(now + ChronoDuration::seconds(60)),
                false,
                Some(("60", "60000")),
            ),
            // Unknown time: no hint, still retryable.
            (None, false, None),
        ];
        for client in [
            ApiDialect::AnthropicMessages,
            ApiDialect::OpenaiChat,
            ApiDialect::OpenaiResponses,
        ] {
            for ((earliest, dry, hint), (why, want_why)) in cases.into_iter().flat_map(|c| {
                [
                    (c, (Router503::NoCapacity, "no_capacity")),
                    (c, (Router503::AllTargetsFailed, "all_targets_failed")),
                ]
            }) {
                let mut text = String::new();
                let r = local_capacity_503(client, why, earliest, now, |until| {
                    text = format!("no capacity for `m`{}", until_suffix(until));
                    text.clone()
                });
                let label = format!("{client:?} {why:?} {earliest:?}");
                assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE, "{label}");
                assert_eq!(
                    hv(&r, ROUTER_ERROR_HEADER).as_deref(),
                    Some(want_why),
                    "{label}"
                );
                assert_eq!(
                    hv(&r, "x-should-retry").as_deref(),
                    dry.then_some("false"),
                    "{label}"
                );
                assert_eq!(
                    hv(&r, "retry-after").as_deref(),
                    hint.map(|h| h.0),
                    "{label}"
                );
                assert_eq!(
                    hv(&r, "retry-after-ms").as_deref(),
                    hint.map(|h| h.1),
                    "{label}"
                );
                // Only the header is new: the rest of the set is as before.
                let mut names: Vec<_> =
                    r.headers().keys().map(|k| k.as_str().to_string()).collect();
                names.sort();
                let mut want = vec!["content-type".to_string(), ROUTER_ERROR_HEADER.to_string()];
                if dry {
                    want.push("x-should-retry".into());
                }
                if hint.is_some() {
                    want.extend(["retry-after".into(), "retry-after-ms".into()]);
                }
                want.sort();
                assert_eq!(names, want, "{label}");
                // The body is the plain error body of the same type and text.
                let kind = if dry && client == ApiDialect::AnthropicMessages {
                    "api_error"
                } else {
                    "overloaded_error"
                };
                assert_eq!(dry, text.contains(" until "), "{label}");
                let plain = error_response(client, StatusCode::SERVICE_UNAVAILABLE, kind, &text);
                assert_eq!(body_json(r).await, body_json(plain).await, "{label}");
            }
        }
    }

    #[test]
    fn an_assembled_credit_503_names_its_credit_reason() {
        for (kind, want) in [
            (ErrorKind::CreditExhausted, "upstream_credit_exhausted"),
            (ErrorKind::CreditReservation, "upstream_credit_reservation"),
        ] {
            let mut a = dialect::Assembled::default();
            a.push(&StreamEvent::Error {
                kind,
                message: "out of credit".into(),
            });
            let r = assembled_response(ApiDialect::OpenaiChat, "m", &a);
            assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(r.headers()[ROUTER_ERROR_HEADER], want);
            assert!(r.headers().get("x-should-retry").is_none());
            assert!(r.headers().get(header::RETRY_AFTER).is_none());
        }
        // Any other in-stream error is no 503 and names no reason.
        let mut a = dialect::Assembled::default();
        a.push(&StreamEvent::Error {
            kind: ErrorKind::Transient,
            message: "reset".into(),
        });
        let r = assembled_response(ApiDialect::OpenaiChat, "m", &a);
        assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
        assert!(r.headers().get(ROUTER_ERROR_HEADER).is_none());
    }

    #[test]
    fn capacity_returns_at_rounds_up_to_the_second_in_utc() {
        let t = DateTime::parse_from_rfc3339("2026-12-20T21:00:16Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(capacity_returns_at(t), "2026-12-20T21:00:16Z");
        let late = t + ChronoDuration::milliseconds(1);
        assert_eq!(capacity_returns_at(late), "2026-12-20T21:00:17Z");
        let tiny = t - ChronoDuration::nanoseconds(1);
        assert_eq!(capacity_returns_at(tiny), "2026-12-20T21:00:16Z");
    }

    /// The config of the redaction tests: an account, a one-letter API
    /// provider, a named relay with an aliased upstream model and an
    /// account id in its base-URL path, and a harness model.
    fn redaction_config() -> RouterConfig {
        RouterConfig::parse(
            r#"
            [pollers]
            anthropic_base_url = "https://oauth-edge.example.org"

            [[accounts]]
            id = "work-max-2"
            provider = "claude_code"
            label = "Team Seat Nine"

            [[api_providers]]
            id = "q"
            dialect = "openai_chat"
            base_url = "https://q.example.net/v1"

            [[api_providers]]
            id = "gateway-east"
            name = "Acme Relay"
            dialect = "openai_chat"
            base_url = "https://relay.internal.example:8443/v1/acct-7741/gw-9/openai"
            model_aliases = { "claude-opus-5-5" = "acme/opus-five" }

            [[models]]
            model = "claude-opus-5-5"
            aliases = ["opus"]
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code", harness_model = "opus-harness-x1" }
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["gateway-east", "q"] }
            "#,
        )
        .unwrap()
    }

    #[test]
    fn the_client_last_error_names_no_target() {
        let cfg = redaction_config();
        let shown = |last: &str| client_last_error(&cfg, "opus", "claude-opus-5-5", last);
        // The router's own texts, ids quoted at any length.
        assert_eq!(
            shown("acct:work-max-2 stayed locked past the wait budget"),
            "[redacted] stayed locked past the wait budget"
        );
        assert_eq!(
            shown("provider `gateway-east` skipped: DAILY_SPEND_CAP"),
            "provider `[redacted]` skipped: DAILY_SPEND_CAP"
        );
        assert_eq!(
            shown("provider `q` skipped: BREAKER_OPEN"),
            "provider `[redacted]` skipped: BREAKER_OPEN"
        );
        assert_eq!(
            shown("provider `q` does not support this endpoint"),
            "provider `[redacted]` does not support this endpoint"
        );
        assert_eq!(
            shown("all keys of provider `gateway-east` refused: auth"),
            "all keys of provider `[redacted]` refused: auth"
        );
        assert_eq!(
            shown("api:gateway-east:acme/opus-five: web search backing off (429)"),
            "[redacted]: web search backing off (429)"
        );
        // An upstream's own text, any case, with a key in it.
        let raw = "Acme relay: model ACME/OPUS-FIVE (claude-opus-5-5) is overloaded for \
                   team seat nine <ops@corp.example.com> at relay.internal.example, \
                   key sk-abcdef1234567890; retry later";
        assert_eq!(
            shown(raw),
            "[redacted]: model [redacted] ([redacted]) is overloaded for [redacted] \
             <[redacted]> at [redacted], key [redacted] retry later"
        );
        // The harness model, a poller's host, and a base-URL path echoed
        // whole (a path of generic segments only, `/v1`, names no one).
        assert_eq!(
            shown("model opus-harness-x1 refused by oauth-edge.example.org"),
            "model [redacted] refused by [redacted]"
        );
        assert_eq!(
            shown(
                "POST https://relay.internal.example:8443/v1/acct-7741/gw-9/openai/chat/completions \
                 failed; see https://q.example.net/v1"
            ),
            "POST https://[redacted]:8443[redacted]/chat/completions failed; see \
             https://[redacted]/v1"
        );
        // The model the client asked for stays, a name inside a longer word
        // is no match, a one-letter name only counts quoted, and plain
        // upstream words stay readable.
        assert_eq!(
            shown("opus is overloaded; work-max-20 and gateway-eastern are not ours"),
            "opus is overloaded; work-max-20 and gateway-eastern are not ours"
        );
        assert_eq!(
            shown("q is not a queue; `qq` neither"),
            "q is not a queue; `qq` neither"
        );
        assert_eq!(
            shown("API: rate limited (upstream 529)"),
            "API: rate limited (upstream 529)"
        );
        assert_eq!(
            shown("compaction is not supported on this account type"),
            "compaction is not supported on this account type"
        );
        // Asked by the canonical name, it stays too.
        assert_eq!(
            client_last_error(
                &cfg,
                "claude-opus-5-5",
                "claude-opus-5-5",
                "claude-opus-5-5 busy"
            ),
            "claude-opus-5-5 busy"
        );
    }

    /// Upstream account, project, user and request ids, and local paths in
    /// harness texts, are cut by their shape; a JSON error body shows only
    /// its message.
    #[test]
    fn the_client_last_error_cuts_upstream_ids_and_local_paths() {
        let cfg = redaction_config();
        let shown = |last: &str| client_last_error(&cfg, "opus", "claude-opus-5-5", last);
        // OpenAI: organization and project ids.
        assert_eq!(
            shown(
                r#"{"error":{"message":"Rate limit reached for gpt-x in organization org-AbCdEf0123456789XyZ01234 on tokens per min (TPM): Limit 30000","type":"tokens","code":"rate_limit_exceeded"}}"#
            ),
            "Rate limit reached for gpt-x in organization [redacted] on tokens per min (TPM): \
             Limit 30000"
        );
        assert_eq!(
            shown("Project `proj_AbCdEf0123456789XyZ01234` does not have access to model `gpt-x`"),
            "Project `[redacted]` does not have access to model `gpt-x`"
        );
        // OpenRouter and Anthropic envelopes: only the message is shown, so
        // the user and request ids around it are not.
        let openrouter = r#"{"error":{"message":"Provider returned error","code":429},"user_id":"user_2abcDEF0123456789xyz"}"#;
        assert_eq!(shown(openrouter), "Provider returned error");
        let anthropic = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"},"request_id":"req_011CXyzAbc0123456789AbCd"}"#;
        assert_eq!(shown(anthropic), "Overloaded");
        // Outside an envelope, the shape alone.
        assert_eq!(
            shown(
                "upstream 500 (request_id: req_011CXyzAbc0123456789AbCd, user user_2abcDEF0123456789xyz)"
            ),
            "upstream 500 (request_id: [redacted], user [redacted])"
        );
        // Short look-alikes stay.
        assert_eq!(
            shown("req_short and org-team and user_id stay"),
            "req_short and org-team and user_id stay"
        );
        // Gemini: numeric project ids.
        assert_eq!(
            shown(
                "Quota exceeded for quota metric 'Generate Content API requests per minute' for \
                 consumer 'project_number:123456789012'. See projects/123456789012/locations"
            ),
            "Quota exceeded for quota metric 'Generate Content API requests per minute' for \
             consumer '[redacted]'. See [redacted]/locations"
        );
        // Harness texts: absolute local paths.
        assert_eq!(
            shown("failed to spawn `/home/someone/.local/bin/claude`: No such file or directory"),
            "failed to spawn `[redacted]`: No such file or directory"
        );
        assert_eq!(
            shown("acp.scratch_dir /var/lib/pill/scratch is not writable."),
            "acp.scratch_dir [redacted] is not writable."
        );
        assert_eq!(
            shown("cannot read /Users/someone/x and /tmp/y/z: denied"),
            "cannot read [redacted] and [redacted]: denied"
        );
        // macOS: an external volume and the `/private/` real paths.
        assert_eq!(
            shown("cannot read /Volumes/Work/x and /private/var/folders/ab/T/y: denied"),
            "cannot read [redacted] and [redacted]: denied"
        );
        // A path inside a URL is the URL's, not a local one.
        assert_eq!(
            shown("see https://docs.example.com/var/limits"),
            "see https://docs.example.com/var/limits"
        );
    }

    /// About 800 names: 266 API providers (id, name and host each), an
    /// account (id and the label `a.a.a`) and the route's model.
    fn many_names_config() -> RouterConfig {
        relay_names_config(266)
    }

    /// `providers` API providers (id, name and host each: `relay-NNN`,
    /// `Team Relay NNN`, `edge-NNN.example.net`), an account (id and the
    /// label `a.a.a`), the route's model and the 2 default poller hosts:
    /// `3 × providers + 5` names.
    fn relay_names_config(providers: usize) -> RouterConfig {
        let mut toml = String::from(
            r#"
            [[accounts]]
            id = "seat-a"
            provider = "claude_code"
            label = "a.a.a"
            "#,
        );
        for n in 0..providers {
            toml.push_str(&format!(
                r#"
                [[api_providers]]
                id = "relay-{n:03}"
                name = "Team Relay {n:03}"
                dialect = "openai_chat"
                base_url = "https://edge-{n:03}.example.net/v1"
                "#
            ));
        }
        toml.push_str(
            r#"
            [[models]]
            model = "claude-opus-5-5"
            aliases = ["opus"]
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code" }
            "#,
        );
        RouterConfig::parse(&toml).unwrap()
    }

    /// The fastest of `runs` calls of `f`: what the scan costs with the
    /// least interference from a loaded machine.
    fn fastest_of(runs: usize, mut f: impl FnMut()) -> std::time::Duration {
        (0..runs)
            .map(|_| {
                let started = std::time::Instant::now();
                f();
                started.elapsed()
            })
            .min()
            .unwrap()
    }

    /// The scan stays linear, and cheap per configured name: a 64 KiB
    /// upstream body (`MAX_ERROR_BODY`) of one long run where every byte
    /// starts a word (`.`, `+`, `a.`), of non-ASCII words or letters, of a
    /// prefix the shaped rules look behind (`project `), of names that share
    /// a first letter, or of the requested model itself (also one that
    /// overlaps itself and has a configured name running past each
    /// occurrence), with about 800 names configured, is redacted in well
    /// under the time a quadratic scan needs (seconds even optimized).
    ///
    /// Where the 800 names add none that start with the body's word-start
    /// bytes, 800 names cost about what 14 do: each position tries only the
    /// names that start with its byte, none inside a word, and works out
    /// once whether a word starts there.
    /// A scan that does either per name costs ~70× more with 800 (P2-1);
    /// the bound is a ratio of the fastest of 3 runs each, so a loaded
    /// machine slows both sides alike.
    #[test]
    fn the_client_last_error_is_linear_on_long_runs() {
        let small = redaction_config();
        let few = relay_names_config(3);
        let many = many_names_config();
        let names = target_names(&many, "opus", "claude-opus-5-5");
        assert!(names.len() >= 800, "{}", names.len());
        let few_names = target_names(&few, "opus", "claude-opus-5-5");
        assert!(few_names.len() <= 16, "{few_names:?}");
        let body = |unit: &str| unit.repeat(64 * 1024 / unit.len());
        let (mut costs, mut over) = (Vec::new(), false);
        // The names tried at these units' positions are the same few in
        // both configs: inside a word (`r`, `e`, `t` of `project`, which
        // start 266 names each) none is tried.
        for unit in [
            ".",
            "a.",
            "слово ",
            "é",
            "日本",
            "project ",
            "project #",
            "project=",
            "opus ",
        ] {
            let body = body(unit);
            let cost = |cfg: &RouterConfig| {
                fastest_of(3, || {
                    std::hint::black_box(client_last_error(cfg, "opus", "claude-opus-5-5", &body));
                })
            };
            let (few_took, many_took) = (cost(&few), cost(&many));
            let held = many_took <= few_took * 8 + std::time::Duration::from_millis(50);
            costs.push(format!(
                "{unit:?}: {many_took:?} with 800 names, {few_took:?} with 14{}",
                if held { "" } else { " (over)" }
            ));
            over |= !held;
        }
        assert!(!over, "{costs:#?}");
        // Over `a.a.a…`, each occurrence has `a.a.a` running past its end.
        let overlapping = format!("{}a", "a.".repeat(127));
        assert!(overlapping.len() <= MAX_KEPT_MODEL_LEN);
        let cases: &[(&RouterConfig, &str, &str)] = &[
            (&small, "opus", "."),
            (&small, "opus", "+"),
            (&small, "opus", "a."),
            (&small, "opus", "@"),
            (&small, "opus", "`"),
            (&many, "opus", "."),
            (&many, "opus", "a."),
            (&many, "opus", "слово "),
            (&many, "opus", "é"),
            (&many, "opus", "project "),
            (&many, "opus", "project #"),
            (&many, "opus", "project="),
            (&many, "opus", "relay-"),
            (&many, "opus", "Team Relay "),
            (&many, "opus", "opus "),
            (&many, "opus", "opus."),
            (&many, &overlapping, "a."),
        ];
        for (cfg, requested, unit) in cases {
            let body = body(unit);
            let started = std::time::Instant::now();
            let out = client_last_error(cfg, requested, "claude-opus-5-5", &body);
            let took = started.elapsed();
            assert!(
                took < std::time::Duration::from_secs(3),
                "{unit:?} (asked for {} bytes): {took:?}",
                requested.len()
            );
            assert!(!out.is_empty(), "{unit:?}");
        }
        // The overlapping model stays where no name runs past its end, and
        // is cut like any other text where one does.
        let shown = |last: &str| client_last_error(&many, &overlapping, "claude-opus-5-5", last);
        assert_eq!(shown(&overlapping), overlapping);
        let past = shown(&format!("{overlapping}.a"));
        assert!(!past.contains(&overlapping), "{past}");
        assert!(past.ends_with("[redacted]"), "{past}");
    }

    /// `cap_error_text` keeps at most `MAX_ERROR_BODY` bytes and never
    /// splits a character: a 2-, 3- or 4-byte character ending at each of
    /// the 4 offsets around the cap is kept whole when it fits and dropped
    /// whole when it does not.
    #[test]
    fn cap_error_text_cuts_on_a_character_boundary() {
        assert_eq!(cap_error_text(""), "");
        let full = "a".repeat(MAX_ERROR_BODY);
        assert_eq!(cap_error_text(&full), full);
        assert_eq!(cap_error_text(&format!("{full}b")), full);
        for wide in ['é', '日', '😀'] {
            let width = wide.len_utf8();
            // A run of `wide` starts `back` bytes before the cap, so one of
            // its characters ends at each of the 4 offsets `MAX - 3..=MAX`.
            for back in 0..4 {
                let lead = MAX_ERROR_BODY - back;
                let text = format!("{}{}", "a".repeat(lead), wide.to_string().repeat(4));
                let capped = cap_error_text(&text);
                // As many whole characters as fit, never part of one.
                let want = lead + back / width * width;
                assert_eq!(capped.len(), want, "{wide:?} {back} bytes back");
                assert!(capped.len() <= MAX_ERROR_BODY, "{wide:?} {back}");
                assert!(capped.len() + width > MAX_ERROR_BODY, "{wide:?} {back}");
                assert!(text.starts_with(capped), "{wide:?} {back}");
            }
        }
    }

    /// Mi-1: the model the client asked for is kept wherever it stands
    /// whole, in both passes: a dated id of 32+ characters is no key, and a
    /// configured name inside it (`gpt-5` in `gpt-5.2`, the canonical id
    /// in an `anthropic/` alias) does not cut it. Elsewhere those names
    /// are still cut, and a longer cut starting at the same place wins.
    #[test]
    fn the_client_last_error_keeps_the_requested_model() {
        let cfg = RouterConfig::parse(
            r#"
            [[api_providers]]
            id = "relay"
            dialect = "openai_chat"
            base_url = "https://relay.example.net/v1"
            [[models]]
            model = "gpt-5"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["relay"] }
            "#,
        )
        .unwrap();
        let shown = |requested: &str, last: &str| client_last_error(&cfg, requested, "gpt-5", last);
        assert_eq!(
            shown(
                "gpt-5.2",
                "model gpt-5.2 (`gpt-5.2`) is not served here; gpt-5 is"
            ),
            "model gpt-5.2 (`gpt-5.2`) is not served here; [redacted] is"
        );
        // A configured name and the requested model in one word: the
        // longer one decides.
        assert_eq!(
            shown("gpt-5.2", "gpt-5.2-mini failed"),
            "[redacted].2-mini failed"
        );
        for dated in [
            "gpt-4o-mini-search-preview-2025-03-11",
            "gemini-2.5-flash-preview-09-2025",
        ] {
            assert!(dated.len() >= 32, "{dated}");
            assert_eq!(
                shown(dated, &format!("model `{dated}` is overloaded: {dated}.")),
                format!("model `{dated}` is overloaded: {dated}.")
            );
            // Any other long key-like run is still a key.
            assert_eq!(
                shown(
                    dated,
                    &format!("{dated} with key 9f8e7d6c5b4a39281706f5e4d3c2b1a0")
                ),
                format!("{dated} with key [redacted]")
            );
        }
        // As `model=<id>` too: the model is read as one `-` when the word
        // is judged as a key.
        for dated in [
            "gpt-4o-mini-search-preview-2025-03-11",
            "claude-3-5-sonnet-20241022",
        ] {
            assert_eq!(
                shown(dated, &format!("unknown model={dated} here")),
                format!("unknown model={dated} here")
            );
        }
        // An email starting with the requested model is cut whole.
        assert_eq!(
            shown("gpt-5.2", "gpt-5.2@relay.example.org refused"),
            "[redacted] refused"
        );
        let cfg = redaction_config();
        assert_eq!(
            client_last_error(
                &cfg,
                "anthropic/claude-opus-5-5",
                "claude-opus-5-5",
                "anthropic/claude-opus-5-5 is busy; claude-opus-5-5 too"
            ),
            "anthropic/claude-opus-5-5 is busy; [redacted] too"
        );
        // A shaped cut as long as the requested model wins: asking for a
        // target key, an email or an org id confirms nothing.
        for (requested, last) in [
            ("acct:work-max-2", "acct:work-max-2 stayed locked"),
            ("ops@corp.example.com", "ops@corp.example.com stayed locked"),
            (
                "org-AbCdEf0123456789XyZ01234",
                "org-AbCdEf0123456789XyZ01234 stayed locked",
            ),
        ] {
            assert_eq!(
                client_last_error(&cfg, requested, "claude-opus-5-5", last),
                "[redacted] stayed locked",
                "{requested}"
            );
        }
    }

    /// Mi-1 holes: the requested model never shields a credential, in the
    /// one credential pass or the name pass.
    #[test]
    fn the_requested_model_shields_no_credential_or_name() {
        let cfg = RouterConfig::parse(
            r#"
            [[api_providers]]
            id = "relay"
            dialect = "openai_chat"
            base_url = "https://relay.example.net/v1"
            [[models]]
            model = "gpt-5"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["relay"] }
            "#,
        )
        .unwrap();
        let shown = |requested: &str, last: &str| client_last_error(&cfg, requested, "gpt-5", last);
        // A key split by the model is still one key.
        let (left, right) = ("AbCdEfGhIjKlMnOpQrStUvWx12", "Zz9YyXxWwVvUuTtSsRrQqPp2Rr");
        assert_eq!((left.len(), right.len()), (26, 26));
        for requested in ["gpt-5.2", "o1"] {
            assert_eq!(
                shown(
                    requested,
                    &format!("the key {left}/{requested}/{right} was rejected")
                ),
                "the key [redacted] was rejected",
                "{requested}"
            );
        }
        // A bearer token that starts with the model.
        assert_eq!(
            shown(
                "gpt-5.2",
                "sent Authorization: Bearer gpt-5.2.abcdEFGHijkl and failed"
            ),
            "sent Authorization: Bearer [redacted] and failed"
        );
        // A model named like a trigger word still triggers.
        for (requested, last, redacted) in [
            (
                "Bearer",
                "upstream saw Bearer abcd1234efgh5678 and refused",
                "upstream saw Bearer [redacted] and refused",
            ),
            (
                "Bearer",
                "Authorization: Bearer abcd1234efgh5678 refused",
                "Authorization: Bearer [redacted] refused",
            ),
            (
                "token:",
                "token: abcd1234efgh5678 refused",
                "token: [redacted] refused",
            ),
            (
                "x-api-key:",
                "x-api-key: abcd1234efgh5678 refused",
                "x-api-key: [redacted] refused",
            ),
            (
                "key",
                "GET /v1/models?key=abcd1234efgh5678 refused",
                "GET /v1/models?key=[redacted] refused",
            ),
        ] {
            assert_eq!(shown(requested, last), redacted, "{requested}");
        }
        // A configured name that starts inside the model and runs past it:
        // the model is read like any other text.
        assert_eq!(
            shown("gpt-5.relay", "gpt-5.relay.example.net refused"),
            "[redacted].[redacted] refused"
        );
        let cfg = RouterConfig::parse(
            r#"
            [[api_providers]]
            id = "relay"
            dialect = "openai_chat"
            base_url = "https://gpt-5.relay.example.net/v1"
            [[models]]
            model = "gpt-5"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["relay"] }
            "#,
        )
        .unwrap();
        assert_eq!(
            client_last_error(
                &cfg,
                "gpt-5.relay",
                "gpt-5",
                "gpt-5.relay.example.net refused"
            ),
            "[redacted] refused"
        );
        // Still kept where nothing longer covers it.
        assert_eq!(
            client_last_error(&cfg, "gpt-5.relay", "gpt-5", "gpt-5.relay refused"),
            "gpt-5.relay refused"
        );
    }

    /// Only a model of two characters or more (not bytes) and at most
    /// `MAX_KEPT_MODEL_LEN` bytes is kept.
    #[test]
    fn a_kept_model_counts_characters() {
        assert!(!keeps_requested("é"));
        assert!(!keeps_requested("q"));
        assert!(keeps_requested("éé"));
        assert!(keeps_requested("o1"));
        assert!(keeps_requested(&"m".repeat(MAX_KEPT_MODEL_LEN)));
        assert!(!keeps_requested(&"m".repeat(MAX_KEPT_MODEL_LEN + 1)));
        assert_eq!(requested_len("é x", true, "é"), None);
        assert_eq!(requested_len("éé x", true, "éé"), Some(4));
    }

    /// Round-2 Mi-1: a configured name glued to the requested model makes
    /// the word more than the model (only punctuation at its ends is
    /// trimmed), so the word is judged as a key: a long dated id with a
    /// non-ASCII label glued on, by `-`, `_` or nothing, is cut whole.
    #[test]
    fn a_name_glued_to_the_requested_model_is_not_the_model() {
        let cfg = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "seat-1"
            provider = "claude_code"
            label = "Основной"

            [[accounts]]
            id = "seat-2"
            provider = "claude_code"
            label = "日本チーム"

            [[models]]
            model = "gpt-5"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code" }
            "#,
        )
        .unwrap();
        let dated = "gpt-4o-mini-search-preview-2025-03-11";
        let shown = |last: &str| client_last_error(&cfg, dated, "gpt-5", last);
        for glued in [
            format!("{dated}-Основной"),
            format!("{dated}_Основной"),
            format!("{dated}日本チーム"),
            format!("Основной_{dated}"),
            format!("`{dated}-Основной`"),
        ] {
            assert_eq!(
                shown(&format!("model {glued} is overloaded")),
                "model [redacted] is overloaded",
                "{glued}"
            );
        }
        // Apart from it, the label is cut and the model kept, in each of
        // the forms the model is kept in.
        assert_eq!(
            shown(&format!("model {dated} (Основной) is overloaded")),
            format!("model {dated} ([redacted]) is overloaded")
        );
        for kept in [
            format!("`{dated}`"),
            format!("{dated}."),
            format!("({dated})"),
            format!("model={dated}"),
        ] {
            assert_eq!(
                shown(&format!("{kept} is overloaded on 日本チーム")),
                format!("{kept} is overloaded on [redacted]")
            );
        }
    }

    /// A configured name of one character, ASCII or not, is cut only when
    /// quoted: in prose it would cut every such word.
    #[test]
    fn a_one_character_name_is_left_in_prose() {
        assert_eq!(
            redact_names("日 and é stay; `日` and `é` go", &["日", "é"], "opus"),
            "日 and é stay; `[redacted]` and `[redacted]` go"
        );
        assert_eq!(
            redact_names("日本 and éé go", &["日本", "éé"], "opus"),
            "[redacted] and [redacted] go"
        );
    }

    /// Mi-2: a local path after `file://` (or any `/`) is cut too, never
    /// one inside a URL's path.
    #[test]
    fn the_client_last_error_cuts_file_urls() {
        let cfg = redaction_config();
        let shown = |last: &str| client_last_error(&cfg, "opus", "claude-opus-5-5", last);
        assert_eq!(
            shown("cannot open file:///home/alice/.config/x.json: denied"),
            "cannot open file://[redacted]: denied"
        );
        assert_eq!(
            shown("see file:///Users/alice/Library/x"),
            "see file://[redacted]"
        );
        assert_eq!(shown("wrote //var/lib/pill/x."), "wrote /[redacted].");
        assert_eq!(
            shown("see https://docs.example.com/home/limits"),
            "see https://docs.example.com/home/limits"
        );
    }

    /// Mi-3: Google project numbers after `project ` or `project #` (6+
    /// digits) or `project=` (any), and string project ids after any of
    /// them or `projects/`.
    #[test]
    fn the_client_last_error_cuts_google_project_ids() {
        let cfg = redaction_config();
        let shown = |last: &str| client_last_error(&cfg, "opus", "claude-opus-5-5", last);
        assert_eq!(
            shown(
                r#"{"error":{"code":403,"message":"Generative Language API has not been used in project 123456789012 before or it is disabled. Enable it by visiting https://console.developers.google.com/apis/api/generativelanguage.googleapis.com/overview?project=123456789012 then retry.","status":"PERMISSION_DENIED"}}"#
            ),
            "Generative Language API has not been used in project [redacted] before or it is \
             disabled. Enable it by visiting https://console.developers.google.com/apis/api/\
             generativelanguage.googleapis.com/overview?project=[redacted] then retry."
        );
        assert_eq!(
            shown("Permission denied on resource project example-proj-42x."),
            "Permission denied on resource project [redacted]."
        );
        assert_eq!(
            shown("Project Example-proj-42x and PROJECT 1234567 differ"),
            "Project Example-proj-42x and PROJECT [redacted] differ"
        );
        // (A word of 32+ key-like characters is cut whole as a key
        // first, so keep the path short.)
        assert_eq!(
            shown("denied in projects/example-proj-42x/x."),
            "denied in [redacted]/x."
        );
        // BILLING_DISABLED, as Google words it, with a number and with a
        // string id.
        for id in ["123456789012", "example-proj-42x"] {
            assert_eq!(
                shown(&format!(
                    "Billing is disabled. Please enable billing on project #{id} by visiting \
                     https://console.developers.google.com/billing/enable?project={id} then retry."
                )),
                "Billing is disabled. Please enable billing on project #[redacted] by visiting \
                 https://console.developers.google.com/billing/enable?project=[redacted] then \
                 retry.",
                "{id}"
            );
        }
        // Prose stays: short numbers, plain words, other ids.
        for kept in [
            "see project #12345 here",
            "myproject=example-proj-42x stays",
            "project 12345 is fine",
            "project settings are fine",
            "the project quota is fine",
            "myproject=123 and project-level 1234567",
            "project abcdefghij0123456789abcdefghij0 is too long",
            "projects/settings",
        ] {
            assert_eq!(shown(kept), kept);
        }
    }

    /// The out-of-credit 503's last error names no provider, whichever
    /// target's error it is, and reads "a provider" for the provider's own
    /// credit message; it is redacted before it is cut, so no part of a
    /// name is left at the cut.
    #[test]
    fn the_credit_last_error_names_no_provider() {
        let cfg = redaction_config();
        let shown = |last: &str| credit_last_error(&cfg, "opus", "claude-opus-5-5", last);
        assert_eq!(
            shown(
                "provider `gateway-east` lacks credit for this request: Insufficient credit \
                 on Acme Relay"
            ),
            "a provider lacks credit for this request: Insufficient credit on [redacted]"
        );
        assert_eq!(
            shown("provider `q` is out of credit: balance 0"),
            "a provider is out of credit: balance 0"
        );
        assert_eq!(
            shown("acct:work-max-2 stayed locked past the wait budget"),
            "[redacted] stayed locked past the wait budget"
        );
        let long = format!("{} gateway-east done", "a".repeat(233));
        let cut = shown(&long);
        assert_eq!(cut.chars().count(), crate::pool::CREDIT_WARNING_MAX_CHARS);
        assert!(cut.ends_with(" [reda…"), "{cut}");
        assert!(!cut.contains("gate"), "{cut}");
    }

    #[test]
    fn the_final_503_hint_keeps_the_busy_floor_past_a_stale_time() {
        let now = Utc::now();
        let at = |s: i64| Some(now + ChronoDuration::seconds(s));
        let floor = at(BUSY_RETRY_FLOOR_SECS);
        // A time that came during the request: the busy floor when every
        // target tried was busy, else no time (as `local_retry_after` would
        // drop it anyway).
        assert_eq!(final_retry_at(at(-3), true, now), floor);
        assert_eq!(final_retry_at(at(0), true, now), floor);
        assert_eq!(final_retry_at(at(-3), false, now), None);
        assert_eq!(final_retry_at(at(0), false, now), None);
        // A future time stands, busy or not.
        assert_eq!(final_retry_at(at(7), true, now), at(7));
        assert_eq!(final_retry_at(at(1), true, now), at(1));
        assert_eq!(final_retry_at(at(7), false, now), at(7));
        // No time: the floor only when all busy.
        assert_eq!(final_retry_at(None, true, now), floor);
        assert_eq!(final_retry_at(None, false, now), None);
        // Non-busy answers are the same as before the filter.
        for s in [-3, 0, 1, 7] {
            assert_eq!(
                local_retry_after_values(final_retry_at(at(s), false, now), now),
                local_retry_after_values(at(s), now),
                "{s}"
            );
        }
    }

    #[tokio::test]
    async fn local_retry_after_adds_headers_and_never_touches_the_body() {
        let now = Utc::now();
        let msg = "no capacity for `m`: every tier is exhausted or ineligible";
        for d in [
            ApiDialect::OpenaiChat,
            ApiDialect::OpenaiResponses,
            ApiDialect::AnthropicMessages,
            ApiDialect::GeminiNative,
        ] {
            let plain = error_response(d, StatusCode::SERVICE_UNAVAILABLE, "overloaded_error", msg);
            let mut hinted =
                error_response(d, StatusCode::SERVICE_UNAVAILABLE, "overloaded_error", msg);
            local_retry_after(
                &mut hinted,
                Some(now + ChronoDuration::milliseconds(4200)),
                now,
            );
            assert_eq!(hinted.status(), StatusCode::SERVICE_UNAVAILABLE, "{d:?}");
            assert_eq!(hinted.headers()[header::RETRY_AFTER], "5", "{d:?}");
            assert_eq!(hinted.headers()["retry-after-ms"], "4200", "{d:?}");
            assert_eq!(
                hinted.headers().get_all(header::RETRY_AFTER).iter().count(),
                1
            );
            // Nothing else changes: the other headers and the body bytes.
            let mut rest = hinted.headers().clone();
            rest.remove(header::RETRY_AFTER);
            rest.remove("retry-after-ms");
            assert_eq!(&rest, plain.headers(), "{d:?}");
            let golden = dialect::error_body(d, "overloaded_error", msg).to_string();
            let plain = axum::body::to_bytes(plain.into_body(), usize::MAX)
                .await
                .unwrap();
            let hinted = axum::body::to_bytes(hinted.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(hinted, plain, "{d:?}");
            assert_eq!(hinted, golden.as_bytes(), "{d:?}");
            // Out of range: no header at all.
            let mut none =
                error_response(d, StatusCode::SERVICE_UNAVAILABLE, "overloaded_error", msg);
            local_retry_after(&mut none, Some(now + ChronoDuration::seconds(301)), now);
            assert!(none.headers().get(header::RETRY_AFTER).is_none(), "{d:?}");
            assert!(none.headers().get("retry-after-ms").is_none(), "{d:?}");
        }
    }

    /// U1: which plan-skipped targets a request's shape lets count toward
    /// its `Retry-After`.
    #[test]
    fn request_shape_may_serve_table() {
        let cfg = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "acp"
            provider = "claude_code"
            [[accounts]]
            id = "cc"
            provider = "claude_code"
            http_oauth_enabled = true
            [[accounts]]
            id = "cx"
            provider = "codex"
            http_oauth_enabled = true
            [[api_providers]]
            id = "p"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"
            [[api_providers]]
            id = "paused"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"
            daily_cap_usd = 0.0
            "#,
        )
        .unwrap();
        let locked = "LOCKED:Transient:429";
        // (key, why, [no tools, tools] x [not refused, refused]).
        let table: [(&str, &str, [[bool; 2]; 2]); 7] = [
            // ACP-only: no tools; out once one refused (a harness declines
            // every shape Anthropic refuses over HTTP OAuth).
            ("acct:acp", locked, [[true, false], [false, false]]),
            // An unknown account counts as harness-only.
            ("acct:gone", locked, [[true, false], [false, false]]),
            // Claude Code HTTP OAuth: tools yes; out once one refused.
            ("acct:cc", locked, [[true, false], [true, false]]),
            // Another provider's HTTP OAuth: tools yes; never refused.
            ("acct:cx", locked, [[true, true], [true, true]]),
            ("api:p", locked, [[true, true], [true, true]]),
            // An unknown API target cannot run tools.
            ("api:p", UNKNOWN_TARGET, [[true, true], [false, false]]),
            // An API provider a $0 spend cap pauses, even locked, reads as
            // disabled for tools: it may serve a tool-free request only.
            ("api:paused", locked, [[true, true], [false, false]]),
        ];
        for (key, why, want) in table {
            for (t, client_tools) in [false, true].into_iter().enumerate() {
                for (r, claude_oauth_refused) in [false, true].into_iter().enumerate() {
                    let shape = RequestShape {
                        client_tools,
                        claude_oauth_refused,
                        ..RequestShape::default()
                    };
                    assert_eq!(
                        shape.may_serve(&cfg, key, why),
                        want[t][r],
                        "{key} {why} tools={client_tools} refused={claude_oauth_refused}"
                    );
                }
            }
        }
        // The default shape keeps everything (images).
        for key in ["acct:acp", "acct:cc", "acct:cx", "api:p", "acct:gone"] {
            assert!(
                RequestShape::default().may_serve(&cfg, key, locked),
                "{key}"
            );
        }
        // The plan-time and loop predicate: a `tools` field with at least
        // one parsed tool; the parse is never asked for without the field.
        assert!(carries_client_tools(&json!({"tools": [{}]}), || 1));
        assert!(!carries_client_tools(&json!({"tools": []}), || 0));
        assert!(!carries_client_tools(&json!({"tools": [{}]}), || 0));
        assert!(!carries_client_tools(&json!({}), || unreachable!()));
    }

    /// A spend cap the pool refused on names the next UTC day or month,
    /// but a $0 cap pauses the provider: never, whichever cap was named.
    #[test]
    fn admit_retry_at_a_zero_cap_is_never() {
        let cfg = RouterConfig::parse(
            r#"
            [[api_providers]]
            id = "day0"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"
            daily_cap_usd = 0.0
            [[api_providers]]
            id = "month0"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"
            monthly_cap_usd = 0.0
            [[api_providers]]
            id = "day5_month0"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"
            daily_cap_usd = 5.0
            monthly_cap_usd = 0.0
            [[api_providers]]
            id = "day5"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"
            daily_cap_usd = 5.0
            monthly_cap_usd = 100.0
            "#,
        )
        .unwrap();
        // Noon on the 15th, so neither the day nor the month rolls over.
        let noon = chrono::NaiveDate::from_ymd_opt(2026, 12, 15)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc();
        let clock: pill_router_core::SharedClock =
            std::sync::Arc::new(pill_router_core::ManualClock::new(noon));
        let router = std::sync::Arc::new(pill_router_core::routing::ModelPoolRouter::new(
            clock.clone(),
        ));
        let state = ProxyState::new(crate::state::ProxyDeps::new(
            pill_router_core::ConfigStore::new(cfg.clone(), None).unwrap(),
            router,
            pill_router_core::Database::open_in_memory().unwrap(),
            std::sync::Arc::new(pill_router_core::Vault::new(
                pill_router_core::MasterKey::generate(),
            )),
            clock,
        ));
        let at = |id: &str, reason: SkipReason| {
            admit_retry_at(&state, cfg.api_provider(id).unwrap(), "m", &reason)
        };
        let spend = |id: &str, usd: f64| {
            state
                .ledger
                .record(&UsageRecord {
                    ts: noon,
                    model: "m".into(),
                    target: api_key(id),
                    requests: 1,
                    actual_api_usd: usd,
                    ..Default::default()
                })
                .unwrap();
        };

        // $0 daily and $0 monthly: nothing recorded, still never.
        assert_eq!(at("day0", SkipReason::DailyCap), RetryAt::Never);
        assert_eq!(at("month0", SkipReason::MonthlyCap), RetryAt::Never);

        // $5 daily reached with a $0 monthly cap: the next UTC day would
        // still be refused, so never.
        spend("day5_month0", 5.0);
        assert_eq!(at("day5_month0", SkipReason::DailyCap), RetryAt::Never);
        assert_eq!(at("day5_month0", SkipReason::MonthlyCap), RetryAt::Never);

        // $5 daily reached, no $0 cap: unchanged, the next UTC day.
        assert_eq!(at("day5", SkipReason::DailyCap), RetryAt::Unknown);
        spend("day5", 5.0);
        let tomorrow = start_of_day(noon) + ChronoDuration::days(1);
        assert_eq!(at("day5", SkipReason::DailyCap), RetryAt::At(tomorrow));
        // Its monthly cap is not reached: in-flight reservations, unknown.
        assert_eq!(at("day5", SkipReason::MonthlyCap), RetryAt::Unknown);

        // A negative cap (whatever the config allows) pauses as $0 does.
        let mut neg = cfg.api_provider("day5").unwrap().clone();
        neg.monthly_cap_usd = Some(-1.0);
        assert_eq!(
            admit_retry_at(&state, &neg, "m", &SkipReason::DailyCap),
            RetryAt::Never
        );
    }

    /// `route_dry_until` dates an API provider the pool would refuse (no
    /// lock, an open breaker on the route's upstream model) by its
    /// breaker's end, as the request that tries it would: dry past five
    /// minutes, not within them. A ready provider is never dry, and neither
    /// is one refused for lack of credit (its request answers the
    /// out-of-credit `503`), even when a failed probe re-opened its breaker
    /// for longer than five minutes.
    #[test]
    fn route_dry_until_counts_a_pool_refused_provider_by_its_breaker() {
        let toml = |cooldown: u32| {
            format!(
                r#"
                [[api_providers]]
                id = "p"
                dialect = "anthropic_messages"
                base_url = "https://example.invalid"
                model_aliases = {{ "canon" = "up" }}
                [api_providers.breaker]
                failure_threshold = 1
                cooldown_secs = {cooldown}
                [[models]]
                model = "canon"
                [[models.tiers]]
                target = {{ kind = "api_provider_pool", providers = ["p"] }}
                "#
            )
        };
        let state_of = |cfg: &RouterConfig| {
            let clock = pill_router_core::system_clock();
            ProxyState::new(crate::state::ProxyDeps::new(
                pill_router_core::ConfigStore::new(cfg.clone(), None).unwrap(),
                std::sync::Arc::new(pill_router_core::routing::ModelPoolRouter::new(
                    clock.clone(),
                )),
                pill_router_core::Database::open_in_memory().unwrap(),
                std::sync::Arc::new(pill_router_core::Vault::new(
                    pill_router_core::MasterKey::generate(),
                )),
                clock,
            ))
        };
        for (cooldown, dry) in [(600, true), (60, false)] {
            let cfg = RouterConfig::parse(&toml(cooldown)).unwrap();
            let state = state_of(&cfg);
            let report = crate::report::route_test_summary(&state, &cfg, "canon");
            assert!(report.ok, "{report:?}");
            assert_eq!(route_dry_until(&state, &cfg, &report, false), None);

            state
                .pool
                .record_failure(cfg.api_provider("p").unwrap(), "up");
            let breaker = state.pool.breaker_open_until("p", "up").unwrap();
            let report = crate::report::route_test_summary(&state, &cfg, "canon");
            assert!(!report.ok, "{report:?}");
            assert!(report.skipped_retry.is_empty(), "{report:?}");
            assert_eq!(
                route_dry_until(&state, &cfg, &report, false),
                dry.then_some(breaker),
                "cooldown {cooldown}"
            );
            // A subscription refusal does not reach an API-only plan.
            assert_eq!(
                route_dry_until(&state, &cfg, &report, true),
                dry.then_some(breaker),
                "cooldown {cooldown}"
            );
        }

        // Out of credit, its breaker re-opened for 600 s by a failed probe:
        // the request answers the out-of-credit 503 (a hint of 300 s at
        // most), so the listing is not dry.
        let cfg = RouterConfig::parse(&toml(600)).unwrap();
        let state = state_of(&cfg);
        let p = cfg.api_provider("p").unwrap();
        state.pool.record_credit_warning(
            "p",
            CreditWarningKind::Exhausted,
            "up",
            "out of credit",
            Some(402),
        );
        state.pool.record_failure(p, "up");
        assert!(state.pool.credit_signal("p", "up").is_some());
        let breaker = state.pool.breaker_open_until("p", "up").unwrap();
        assert!(breaker - state.router.now() > ChronoDuration::seconds(300));
        let report = crate::report::route_test_summary(&state, &cfg, "canon");
        assert!(!report.ok, "{report:?}");
        assert_eq!(route_dry_until(&state, &cfg, &report, false), None);

        // A pool skip it cannot read may serve at any moment.
        let state = state_of(&cfg);
        for (id, code) in [("p", "UNKNOWN"), ("gone", "BREAKER_OPEN")] {
            assert_eq!(
                pool_skip_retry_at(&state, &cfg, "canon", id, code),
                RetryAt::Unknown,
                "{id} {code}"
            );
        }
        assert_eq!(
            pool_skip_retry_at(&state, &cfg, "canon", "p", "DISABLED"),
            RetryAt::Never
        );
        // Every reason reads back from its code.
        for r in [
            SkipReason::Disabled,
            SkipReason::BreakerOpen,
            SkipReason::DailyCap,
            SkipReason::MonthlyCap,
            SkipReason::NoKeys,
        ] {
            assert_eq!(SkipReason::from_code(r.as_str()), Some(r));
        }
        assert_eq!(SkipReason::from_code("UNKNOWN"), None);
    }

    /// U2: `skipped_floor` raises an API lock to its open breaker's end,
    /// leaves every other class alone, and drops what `keep` refuses.
    #[test]
    fn skipped_floor_takes_the_breaker_inside_an_api_lock() {
        let cfg = RouterConfig::parse(
            r#"
            [[api_providers]]
            id = "p"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"
            model_aliases = { "canon" = "up" }
            [api_providers.breaker]
            failure_threshold = 1
            cooldown_secs = 60
            [[api_providers]]
            id = "q"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"
            [api_providers.breaker]
            failure_threshold = 1
            cooldown_secs = 60
            [[api_providers]]
            id = "z"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"
            daily_cap_usd = 0.0
            "#,
        )
        .unwrap();
        let clock = pill_router_core::system_clock();
        let router = std::sync::Arc::new(pill_router_core::routing::ModelPoolRouter::new(
            clock.clone(),
        ));
        let state = ProxyState::new(crate::state::ProxyDeps::new(
            pill_router_core::ConfigStore::new(cfg.clone(), None).unwrap(),
            router,
            pill_router_core::Database::open_in_memory().unwrap(),
            std::sync::Arc::new(pill_router_core::Vault::new(
                pill_router_core::MasterKey::generate(),
            )),
            clock,
        ));
        // `p`'s breaker is open on its upstream name for the route; `q`'s
        // only on another upstream model.
        state
            .pool
            .record_failure(cfg.api_provider("p").unwrap(), "up");
        state
            .pool
            .record_failure(cfg.api_provider("q").unwrap(), "other");
        let breaker = state.pool.breaker_open_until("p", "up").unwrap();
        let now = state.router.now();
        let t = now + ChronoDuration::seconds(5);
        let all = |_: &str, _: &str| true;
        let floor = |entries: &[(&str, RetryAt)], keep: &dyn Fn(&str, &str) -> bool| {
            let entries: Vec<(String, RetryAt)> =
                entries.iter().map(|(k, a)| (k.to_string(), *a)).collect();
            let skipped: Vec<(String, String)> = entries
                .iter()
                .map(|(k, _)| (k.clone(), "LOCKED:Transient:429".to_string()))
                .collect();
            skipped_floor(&state, &cfg, "canon", &entries, &skipped, keep).earliest()
        };
        // A lock that ends first: the breaker's later end.
        assert_eq!(floor(&[("api:p", RetryAt::At(t))], &all), Some(breaker));
        // A lock that ends after the breaker: the lock.
        let late = breaker + ChronoDuration::seconds(30);
        assert_eq!(floor(&[("api:p", RetryAt::At(late))], &all), Some(late));
        // A breaker on another upstream model is no reason to wait.
        assert_eq!(floor(&[("api:q", RetryAt::At(t))], &all), Some(t));
        // A lock on a provider paused by a $0 cap is ignored: its end
        // brings nothing back.
        assert_eq!(floor(&[("api:z", RetryAt::At(t))], &all), None);
        let early = now + ChronoDuration::seconds(1);
        assert_eq!(
            floor(
                &[("api:z", RetryAt::At(early)), ("acct:a", RetryAt::At(t))],
                &all
            ),
            Some(t)
        );
        // Never and Unknown stay as they are; an account is untouched.
        assert_eq!(floor(&[("api:p", RetryAt::Never)], &all), None);
        assert_eq!(
            floor(
                &[("api:p", RetryAt::Never), ("acct:a", RetryAt::At(t))],
                &all
            ),
            Some(t)
        );
        assert_eq!(
            floor(
                &[("api:p", RetryAt::Unknown), ("acct:a", RetryAt::At(t))],
                &all
            ),
            None
        );
        assert_eq!(floor(&[("acct:a", RetryAt::At(t))], &all), Some(t));
        // `keep` false drops the entry outright: neither its unknown nor its
        // time counts.
        let not_p = |k: &str, _: &str| k != "api:p";
        assert_eq!(
            floor(
                &[("api:p", RetryAt::Unknown), ("acct:a", RetryAt::At(t))],
                &not_p
            ),
            Some(t)
        );
        assert_eq!(
            floor(
                &[("acct:b", RetryAt::At(early)), ("acct:a", RetryAt::At(t))],
                &|k, _| { k != "acct:b" }
            ),
            Some(t)
        );
        // `keep` sees each key's reason from `skipped`.
        let entries = vec![("api:p".to_string(), RetryAt::At(t))];
        let skipped = vec![("api:p".to_string(), UNKNOWN_TARGET.to_string())];
        let seen = std::cell::RefCell::new(Vec::new());
        skipped_floor(&state, &cfg, "canon", &entries, &skipped, |k, w| {
            seen.borrow_mut().push((k.to_string(), w.to_string()));
            true
        });
        assert_eq!(
            seen.into_inner(),
            vec![("api:p".to_string(), UNKNOWN_TARGET.to_string())]
        );
    }

    #[test]
    fn effort_retry_is_openai_only() {
        let body = json!({
            "model": "m",
            "reasoning_effort": "medium",
            "reasoning": {"effort": "medium"},
            "output_config": {"effort": "medium"}
        });
        for d in [ApiDialect::AnthropicMessages, ApiDialect::GeminiNative] {
            assert!(effort_retry_body(&body, d, EFFORT_400).is_none(), "{d:?}");
        }
    }

    // ------------------------------------------------ first-output deadline

    /// T1: the attempt deadline is the earlier of its own budget and the
    /// request deadline, `clamped` only when the request deadline decides;
    /// no request deadline (`0` = off) keeps the attempt's own budget.
    #[test]
    fn attempt_deadline_is_the_min_and_says_when_clamped() {
        use std::time::Duration;
        let now = tokio::time::Instant::now();
        let budget = Duration::from_secs(600);
        assert_eq!(
            clamp_deadline(now, budget, Some(now + Duration::from_secs(540))),
            (now + Duration::from_secs(540), true)
        );
        assert_eq!(
            clamp_deadline(
                now,
                Duration::from_secs(1),
                Some(now + Duration::from_secs(5))
            ),
            (now + Duration::from_secs(1), false)
        );
        // A tie is the attempt's own budget: not clamped.
        assert_eq!(
            clamp_deadline(now, budget, Some(now + budget)),
            (now + budget, false)
        );
        // Already past: clamped to the past deadline (the wait ends at once).
        let past = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
        assert_eq!(clamp_deadline(now, budget, Some(past)), (past, true));
        assert_eq!(clamp_deadline(now, budget, None), (now + budget, false));
    }

    /// T8: a clamped timeout counts against the target only once its wait
    /// reached the strike floor.
    #[test]
    fn deadline_timeout_penalizes_only_from_the_strike_floor() {
        use std::time::Duration;
        assert_eq!(DEADLINE_STRIKE_FLOOR_SECS, 60);
        assert!(!deadline_timeout_penalizes(Duration::ZERO));
        assert!(!deadline_timeout_penalizes(Duration::from_millis(59_999)));
        assert!(deadline_timeout_penalizes(Duration::from_secs(60)));
        assert!(deadline_timeout_penalizes(Duration::from_secs(540)));
    }

    /// M1: only the router's own first-progress timeouts can go unpenalized
    /// under the request deadline; a status or any other failure text never.
    #[test]
    fn only_a_wait_timeout_counts_as_the_deadline_cutting_in() {
        for t in [
            TIMEOUT_HEADERS,
            TIMEOUT_PROGRESS,
            TIMEOUT_BODY,
            TIMEOUT_HARNESS_START,
        ] {
            assert!(is_wait_timeout(None, t), "{t}");
            assert!(
                !is_wait_timeout(Some(StatusCode::GATEWAY_TIMEOUT), t),
                "{t}"
            );
        }
        assert!(!is_wait_timeout(
            Some(StatusCode::SERVICE_UNAVAILABLE),
            "overloaded"
        ));
        assert!(!is_wait_timeout(None, "overloaded"));
        assert!(!is_wait_timeout(None, "error sending request"));
    }

    /// Images T8: `0` and a deadline too far out to represent are off (no
    /// panic); an ordinary value is `entered + secs`, not passed at once.
    #[test]
    fn request_deadline_is_off_at_zero_and_on_overflow() {
        let entered = tokio::time::Instant::now();
        assert_eq!(request_deadline(entered, 0), None);
        assert_eq!(request_deadline(entered, u64::MAX), None);
        assert_eq!(
            request_deadline(entered, 30),
            Some(entered + std::time::Duration::from_secs(30))
        );
        assert!(!deadline_passed(None));
        assert!(!deadline_passed(request_deadline(entered, 30)));
        assert!(deadline_passed(Some(entered)));
    }

    /// T9 (pure part): a lock wait fits only within both the sticky wait
    /// budget and the time left before the request deadline.
    #[test]
    fn lock_wait_fits_the_budget_and_the_request_deadline() {
        use std::time::Duration;
        let now = tokio::time::Instant::now();
        assert!(lock_wait_fits(5_000, 8_000, None, now));
        assert!(!lock_wait_fits(9_000, 8_000, None, now));
        assert!(lock_wait_fits(
            5_000,
            8_000,
            Some(now + Duration::from_secs(6)),
            now
        ));
        assert!(!lock_wait_fits(
            5_000,
            8_000,
            Some(now + Duration::from_secs(5)),
            now
        ));
        assert!(!lock_wait_fits(
            5_000,
            8_000,
            Some(now + Duration::from_secs(1)),
            now
        ));
    }

    fn lock_test_state() -> ProxyState {
        let cfg = RouterConfig::default();
        let clock = pill_router_core::system_clock();
        let router = std::sync::Arc::new(pill_router_core::routing::ModelPoolRouter::new(
            clock.clone(),
        ));
        ProxyState::new(crate::state::ProxyDeps::new(
            pill_router_core::ConfigStore::new(cfg, None).unwrap(),
            router,
            pill_router_core::Database::open_in_memory().unwrap(),
            std::sync::Arc::new(pill_router_core::Vault::new(
                pill_router_core::MasterKey::generate(),
            )),
            clock,
        ))
    }

    /// T9: `wait_out_lock` never sleeps past the request deadline: a lock
    /// that outlasts it is skipped at once, even within the wait budget,
    /// while one that ends first is still waited out.
    #[tokio::test]
    async fn wait_out_lock_never_sleeps_past_the_request_deadline() {
        use std::time::Duration;
        let state = lock_test_state();
        state.router.observe_rejection(
            "acct:a",
            LockKind::Transient,
            Some(ChronoDuration::seconds(3)),
            None,
            "blip",
        );
        let started = tokio::time::Instant::now();
        let mut budget = 8_000;
        let deadline = Some(started + Duration::from_millis(500));
        assert!(!wait_out_lock(&state, "acct:a", &mut budget, deadline).await);
        assert!(started.elapsed() < Duration::from_millis(400));
        assert_eq!(budget, 8_000, "nothing was waited");

        // A short lock that ends before the deadline is waited out.
        state.router.observe_rejection(
            "acct:b",
            LockKind::Transient,
            Some(ChronoDuration::milliseconds(200)),
            None,
            "blip",
        );
        let started = tokio::time::Instant::now();
        let mut budget = 8_000;
        let deadline = Some(started + Duration::from_secs(10));
        assert!(wait_out_lock(&state, "acct:b", &mut budget, deadline).await);
        assert!(budget < 8_000);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// P2-2 / m1: `send` with a deadline already past answers the headers
    /// timeout before it builds (let alone sends) anything. The request
    /// here fails as soon as it is polled (an invalid header name), so a
    /// `send` that still polled it once under `timeout_at` would answer
    /// reqwest's builder error instead; with time left, it does.
    #[tokio::test]
    async fn send_past_its_deadline_builds_and_sends_nothing() {
        use std::time::Duration;
        let state = lock_test_state();
        let headers = vec![("in valid".to_owned(), "x".to_owned())];
        let url = "http://127.0.0.1:9/v1/messages";

        let past = tokio::time::Instant::now();
        match send(
            &state,
            Destination::Any,
            url,
            &headers,
            b"{}".to_vec(),
            past,
            None,
        )
        .await
        {
            Sent::Network(m) => assert_eq!(m, TIMEOUT_HEADERS),
            Sent::Ok(_) | Sent::Status(..) => panic!("nothing may be sent"),
        }

        // The same request with time left is polled and fails at once on
        // its own: the guard above is what kept it from being polled.
        let later = tokio::time::Instant::now() + Duration::from_secs(5);
        match send(
            &state,
            Destination::Any,
            url,
            &headers,
            b"{}".to_vec(),
            later,
            None,
        )
        .await
        {
            Sent::Network(m) => assert_ne!(m, TIMEOUT_HEADERS, "{m}"),
            Sent::Ok(_) | Sent::Status(..) => panic!("the builder must fail"),
        }
    }
}
