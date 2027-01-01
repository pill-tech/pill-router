//! Opt-in HTTP OAuth executors (Claude Code, Codex and Grok) and provider
//! rate-limit header handling with the monotonic `sent_at` guard.

use chrono::{DateTime, Duration, TimeZone, Utc};
use http::HeaderMap;
use parking_lot::Mutex;
use pill_router_core::config::PollerConfig;
use pill_router_core::quota::{
    BucketKey, BucketKind, QuotaBucket, UsageWindow, file_usage_windows, is_non_model_scope_suffix,
    scoped_weekly_codename_family,
};
use pill_router_core::routing::{LockKind, ModelPoolRouter, QuotaLock, account_key};
use pill_router_core::times::{plausible_time, time_from};
use pill_router_core::{
    AccountConfig, ApiDialect, CoreError, OAuthCredential, SubscriptionProvider,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;

/// Compliance guard: the HTTP OAuth path is only for Claude Code, Codex and
/// Grok accounts that explicitly opted in. Antigravity and Muse are refused
/// always.
pub fn http_oauth_allowed(account: &AccountConfig) -> Result<(), CoreError> {
    if !account.provider.supports_http_oauth() {
        return Err(CoreError::Compliance(format!(
            "{} accounts are ACP-only; the HTTP OAuth executor is never used for them",
            account.provider
        )));
    }
    if !account.http_oauth_enabled {
        return Err(CoreError::Compliance(format!(
            "account `{}` has not opted in to http_oauth_enabled",
            account.id
        )));
    }
    Ok(())
}

/// A ready-to-send OAuth upstream request.
#[derive(Clone)]
pub struct OAuthTarget {
    pub url: String,
    pub dialect: ApiDialect,
    pub headers: Vec<(String, String)>,
}

/// Header names only: the values hold the bearer token and client tokens.
impl std::fmt::Debug for OAuthTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthTarget")
            .field("url", &self.url)
            .field("dialect", &self.dialect)
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(k, _)| k.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// Which Codex OAuth endpoint (under `/backend-api/codex`) a request goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexRoute {
    /// `/responses`: streamed, unstored turns (the body is normalized).
    Responses,
    /// `/responses/compact`: server-side compaction, JSON passed through.
    Compact,
    /// `/alpha/search`: Codex's standalone web search, JSON passed through.
    Search,
}

impl CodexRoute {
    /// The path below `/backend-api/codex`.
    pub fn suffix(self) -> &'static str {
        match self {
            CodexRoute::Responses => "/responses",
            CodexRoute::Compact => "/responses/compact",
            CodexRoute::Search => "/alpha/search",
        }
    }
}

/// The Codex CLI version a web search reports when neither the client nor
/// `pollers.codex_client_version` names one: the first Codex release that
/// calls `/alpha/search` (`web.run`).
pub const CODEX_SEARCH_CLIENT_VERSION: &str = "0.179.0";

/// The Codex originator a web search reports when the client names none.
pub const CODEX_ORIGINATOR: &str = "codex_cli_rs";

/// Longest client header value forwarded upstream.
const MAX_CLIENT_HEADER_LEN: usize = 256;

/// Longest `x-codex-turn-state` value taken from a client or an upstream.
pub const MAX_TURN_STATE_LEN: usize = 4096;

/// Codex's sticky-routing token: the upstream issues it on a reply and the
/// client echoes it on its next turn so that turn lands on the same shard.
pub const CODEX_TURN_STATE_HEADER: &str = "x-codex-turn-state";

/// The Codex session headers forwarded on a Codex HTTP OAuth turn
/// (`/responses` and `/responses/compact`), in this order.
pub const CODEX_SESSION_HEADERS: [&str; 3] = ["session-id", "session_id", "x-codex-window-id"];

/// Whether `v` may travel as an `x-codex-turn-state` value: non-empty, at
/// most [`MAX_TURN_STATE_LEN`] bytes, visible ASCII only (no spaces).
pub fn valid_turn_state(v: &str) -> bool {
    !v.is_empty() && v.len() <= MAX_TURN_STATE_LEN && v.bytes().all(|b| b.is_ascii_graphic())
}

/// The Codex client's own `originator`, `version` and `user-agent` headers,
/// as the client sent them (visible ASCII, bounded), for web search and
/// Codex turns; on a Codex turn also its session, window and turn-state
/// headers (see [`codex_session_headers`]; the turn-state is forwarded only
/// to the account that issued it).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CodexClientHeaders {
    pub originator: Option<String>,
    pub version: Option<String>,
    pub user_agent: Option<String>,
    /// `session-id`, `session_id` and `x-codex-window-id`, in
    /// [`CODEX_SESSION_HEADERS`] order.
    pub session: [Option<String>; 3],
    /// The client's `x-codex-turn-state` (never logged).
    pub turn_state: Option<String>,
}

impl std::fmt::Debug for CodexClientHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexClientHeaders")
            .field("originator", &self.originator)
            .field("version", &self.version)
            .field("user_agent", &self.user_agent)
            .field(
                "session",
                &self
                    .session
                    .each_ref()
                    .map(|v| v.as_ref().map(|_| "<redacted>")),
            )
            .field(
                "turn_state",
                &self.turn_state.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl CodexClientHeaders {
    /// Read them from the client's request headers. A value that is blank,
    /// over its cap or not a valid header value is dropped.
    pub fn from_headers(h: &HeaderMap) -> Self {
        let get = |name: &str| {
            h.get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty() && v.len() <= MAX_CLIENT_HEADER_LEN)
                .filter(|v| http::HeaderValue::from_str(v).is_ok())
                .map(str::to_string)
        };
        Self {
            originator: get("originator"),
            version: get("version"),
            user_agent: get("user-agent"),
            session: CODEX_SESSION_HEADERS.map(get),
            turn_state: h
                .get(CODEX_TURN_STATE_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| valid_turn_state(v))
                .map(str::to_string),
        }
    }
}

/// The client's Codex session headers ([`CODEX_SESSION_HEADERS`]) it sent,
/// for a Codex HTTP OAuth turn. Nothing is synthesised.
pub fn codex_session_headers(client: &CodexClientHeaders) -> Vec<(String, String)> {
    CODEX_SESSION_HEADERS
        .iter()
        .zip(&client.session)
        .filter_map(|(k, v)| v.as_ref().map(|v| (k.to_string(), v.clone())))
        .collect()
}

/// `originator`, `version` and `user-agent` for a Codex web search or a
/// Codex turn (`/responses`, `/responses/compact`): the
/// client's own values, else `codex_cli_rs`, `pollers.codex_client_version`
/// (or [`CODEX_SEARCH_CLIENT_VERSION`]) and `codex_cli_rs/{version}`, as
/// the Codex model list fetch reports them.
pub fn codex_client_headers(
    client: &CodexClientHeaders,
    pollers: &PollerConfig,
) -> Vec<(String, String)> {
    let version = client
        .version
        .clone()
        .or_else(|| {
            pollers
                .codex_client_version
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| CODEX_SEARCH_CLIENT_VERSION.to_string());
    let originator = client
        .originator
        .clone()
        .unwrap_or_else(|| CODEX_ORIGINATOR.to_string());
    let user_agent = client
        .user_agent
        .clone()
        .unwrap_or_else(|| format!("{CODEX_ORIGINATOR}/{version}"));
    vec![
        ("originator".into(), originator),
        ("version".into(), version),
        ("user-agent".into(), user_agent),
    ]
}

/// `originator`, `version` and `user-agent` for a Codex turn
/// (`/responses`, `/responses/compact`), as one consistent identity: the
/// client's own (each missing one filled as [`codex_client_headers`] does)
/// only when it sent an `originator` (Codex always does), else all three
/// defaults. A client's own `user-agent` never rides beside the default
/// `originator`. Web search keeps [`codex_client_headers`] as it is.
pub fn codex_turn_identity_headers(
    client: &CodexClientHeaders,
    pollers: &PollerConfig,
) -> Vec<(String, String)> {
    if client.originator.is_some() {
        codex_client_headers(client, pollers)
    } else {
        codex_client_headers(&CodexClientHeaders::default(), pollers)
    }
}

/// The upstream dialect an HTTP OAuth account speaks: it hangs on the
/// provider alone, so it is known before any credential is read.
/// `oauth_target` builds the same one. ACP-only providers have none.
pub fn oauth_dialect(provider: SubscriptionProvider) -> Option<ApiDialect> {
    match provider {
        SubscriptionProvider::ClaudeCode => Some(ApiDialect::AnthropicMessages),
        SubscriptionProvider::Codex | SubscriptionProvider::Grok => {
            Some(ApiDialect::OpenaiResponses)
        }
        SubscriptionProvider::Antigravity | SubscriptionProvider::Muse => None,
    }
}

/// Whether an HTTP OAuth account of `provider` is sent a `client`-dialect
/// request as the client's own body: its wire is the client's. Never Grok,
/// though it speaks Responses: its requests are always built by the router,
/// so nothing a Responses client alone can say (hosted tools, media, file
/// ids, compaction, web search) ever reaches xAI with a plan's token.
pub fn relays_client_body(provider: SubscriptionProvider, client: ApiDialect) -> bool {
    provider != SubscriptionProvider::Grok && oauth_dialect(provider) == Some(client)
}

/// Build the endpoint, dialect and headers for an opted-in subscription account.
/// `route` picks the Codex endpoint; Claude Code always uses `/v1/messages`.
/// Refused for Grok, whose stored credential is its CLI's whole sign-in file:
/// see [`grok_target`].
pub fn oauth_target(
    account: &AccountConfig,
    cred: &OAuthCredential,
    pollers: &PollerConfig,
    client_betas: Option<&str>,
    route: CodexRoute,
) -> Result<OAuthTarget, CoreError> {
    http_oauth_allowed(account)?;
    let bearer = format!("Bearer {}", cred.access_token.expose());
    match account.provider {
        SubscriptionProvider::ClaudeCode => {
            let mut beta = "oauth-2025-04-20".to_string();
            if let Some(b) = client_betas.filter(|b| !b.trim().is_empty()) {
                beta.push(',');
                beta.push_str(b);
            }
            Ok(OAuthTarget {
                url: format!("{}/v1/messages", pollers.anthropic_base()?),
                dialect: ApiDialect::AnthropicMessages,
                headers: vec![
                    ("authorization".into(), bearer),
                    ("anthropic-version".into(), "2023-06-01".into()),
                    ("anthropic-beta".into(), beta),
                ],
            })
        }
        SubscriptionProvider::Codex => {
            let mut headers = vec![("authorization".into(), bearer)];
            if let Some(acct) = &cred.account_ref {
                headers.push(("chatgpt-account-id".into(), acct.clone()));
            }
            Ok(OAuthTarget {
                url: format!(
                    "{}/backend-api/codex{}",
                    pollers.openai_base()?,
                    route.suffix()
                ),
                dialect: ApiDialect::OpenaiResponses,
                headers,
            })
        }
        // Its access token is not `cred.access_token`.
        SubscriptionProvider::Grok => Err(CoreError::Compliance(
            "a Grok request is built by grok_target alone".into(),
        )),
        // Unreachable: guarded above, kept explicit for the compliance invariant.
        SubscriptionProvider::Antigravity | SubscriptionProvider::Muse => {
            Err(CoreError::Compliance("ACP-only provider".into()))
        }
    }
}

/// What a direct Grok request names beside its token.
#[derive(Clone, Copy)]
pub struct GrokCall<'a> {
    /// The model id: the plan endpoint routes by this header, not by the body.
    pub model: &'a str,
    /// The version of the account's own CLI: the endpoint refuses old ones.
    pub client_version: &'a str,
    /// The router's key of the conversation, if it has one.
    pub session: Option<&'a str>,
}

/// The endpoint and headers of a direct request on the Grok plan of `account`.
///
/// The endpoint and header names are from xAI's public CLI source, and were
/// seen sent by CLI 1.0.122 to a fake server. Nobody has seen xAI answer the
/// router's own request. These are all the headers there are: the CLI's
/// `User-Agent` and client identifier are not claimed, and no client header
/// is passed on.
///
/// `cred` is the CLI's whole sign-in file, refresh token included. Only the
/// access token in it is used, and without one ([`pill_router_core::grok::token`])
/// there is no request.
pub fn grok_target(
    account: &AccountConfig,
    cred: &OAuthCredential,
    pollers: &PollerConfig,
    call: GrokCall<'_>,
) -> Result<OAuthTarget, CoreError> {
    http_oauth_allowed(account)?;
    if account.provider != SubscriptionProvider::Grok {
        return Err(CoreError::Compliance("not a Grok account".into()));
    }
    let token = pill_router_core::grok::token(cred.access_token.expose())
        .map_err(|e| CoreError::NoCredential(e.to_string()))?;
    let plain = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_graphic());
    if !plain(call.model) || !plain(call.client_version) {
        return Err(CoreError::Invalid("not a Grok model id".into()));
    }
    let mut headers: Vec<(String, String)> = vec![
        (
            "authorization".into(),
            format!("Bearer {}", token.key.expose()),
        ),
        ("x-xai-token-auth".into(), "xai-grok-cli".into()),
        // The CLI's source calls this one required beside the one above.
        (
            "x-authenticateresponse".into(),
            "authenticate-response".into(),
        ),
        ("x-grok-model-override".into(), call.model.into()),
        ("x-grok-client-version".into(), call.client_version.into()),
    ];
    if let Some(session) = call.session {
        headers.push(("x-grok-conv-id".into(), grok_conv_id(&account.id, session)));
    }
    Ok(OAuthTarget {
        url: format!("{}/v1/responses", pollers.grok_base()?),
        dialect: ApiDialect::OpenaiResponses,
        headers,
    })
}

/// The conversation id xAI is told: a hash of the router's own key for it,
/// another one for each account, in the shape of the ids the CLI sends. Never
/// a client's own id.
pub fn grok_conv_id(account_id: &str, session: &str) -> String {
    let digest = pill_router_core::storage::hash_token(&format!(
        "grok-conversation\u{0}{account_id}\u{0}{session}"
    ));
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, digest.as_bytes()).to_string()
}

/// The fields a direct Grok request may hold. Everything else a Responses
/// client sent is its own business with OpenAI (ids, metadata, tiers).
const GROK_FIELDS: &[&str] = &[
    "model",
    "input",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "max_output_tokens",
    "temperature",
    "top_p",
    "text",
    "reasoning",
];

/// Shape a Responses `body` the router built for the Grok plan endpoint, as
/// the CLI shapes its own (seen with 1.0.122):
///
/// - `stream: true`, `store: false`, and `include` asks for the encrypted
///   reasoning. A client that wants JSON still gets it;
/// - the system text is a `system` item that leads the `input`;
/// - of earlier reasoning only what `issued` accepts stays: the encrypted
///   content this same account was given. Plain reasoning goes;
/// - an image says `detail: auto`, as the CLI's do. Its caller made it inline;
/// - an effort not in `efforts` (the model's; empty: not known) becomes the
///   nearest one ([`pill_router_core::grok::pick_effort`]);
/// - no speed, and no field outside [`GROK_FIELDS`]. `max_output_tokens` stays.
pub fn normalize_grok_body(body: &mut Value, efforts: &[&str], issued: impl Fn(&str) -> bool) {
    let Some(o) = body.as_object_mut() else {
        return;
    };
    let system = o.remove("instructions");
    o.retain(|k, v| GROK_FIELDS.contains(&k.as_str()) && !v.is_null());
    if let Some(input) = o.get_mut("input").and_then(Value::as_array_mut) {
        input.retain_mut(|item| {
            if item.get("type").and_then(Value::as_str) != Some("reasoning") {
                return true;
            }
            let Some(sealed) = item.get("encrypted_content").and_then(Value::as_str) else {
                return false;
            };
            if !issued(sealed) {
                return false;
            }
            // Most of xAI's reasoning comes without text: no empty part.
            if let Some(s) = item.get_mut("summary").and_then(Value::as_array_mut) {
                s.retain(|p| p.get("text").and_then(Value::as_str) != Some(""));
            }
            true
        });
        for part in input
            .iter_mut()
            .filter_map(|item| item.get_mut("content")?.as_array_mut())
            .flatten()
        {
            if part.get("type").and_then(Value::as_str) == Some("input_image")
                && part.get("detail").is_none()
            {
                part["detail"] = Value::String("auto".into());
            }
        }
        if let Some(text) = system.as_ref().and_then(Value::as_str)
            && !text.trim().is_empty()
        {
            input.insert(
                0,
                serde_json::json!({"type": "message", "role": "system", "content": text}),
            );
        }
    }
    for tool in o
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if let Some(t) = tool.as_object_mut() {
            t.retain(|_, v| !v.is_null());
        }
    }
    let asked = o
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str);
    let effort = match asked {
        Some(e) if !efforts.is_empty() => {
            pill_router_core::grok::pick_effort(efforts, e).map(str::to_string)
        }
        e => e.map(str::to_string),
    };
    let mut reasoning = serde_json::json!({"summary": "concise"});
    if let Some(e) = effort {
        reasoning["effort"] = Value::String(e);
    }
    o.insert("reasoning".into(), reasoning);
    o.insert("stream".into(), Value::Bool(true));
    o.insert("store".into(), Value::Bool(false));
    o.insert(
        "include".into(),
        serde_json::json!([REASONING_ENCRYPTED_CONTENT]),
    );
}

/// Token-limit fields the Codex `/backend-api/codex/responses` endpoint rejects.
const CODEX_UNSUPPORTED_LIMIT_FIELDS: &[&str] =
    &["max_output_tokens", "max_tokens", "max_completion_tokens"];

/// The `include` entry that returns reasoning items' encrypted content.
const REASONING_ENCRYPTED_CONTENT: &str = "reasoning.encrypted_content";

/// Apply provider-specific body rules to an outgoing HTTP OAuth request body.
///
/// Only Codex requests are changed (Grok's have [`normalize_grok_body`]). A turn and a compaction
/// (`/responses/compact`) go without another model's plain reasoning
/// ([`crate::dialect::is_plain_reasoning`]): the upstream refuses the whole
/// request for it. A turn is also shaped by
/// [`normalize_codex_responses_body`]. Web search (`/alpha/search`) and every
/// other provider are left exactly as built.
pub fn normalize_oauth_body(provider: SubscriptionProvider, route: CodexRoute, body: &mut Value) {
    if provider != SubscriptionProvider::Codex || route == CodexRoute::Search {
        return;
    }
    if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
        input.retain(|item| !crate::dialect::is_plain_reasoning(item));
    }
    if route == CodexRoute::Responses {
        normalize_codex_responses_body(body);
    }
}

/// Shape a Responses body for the Codex OAuth `/responses` endpoint, which
/// only accepts streamed, unstored requests:
///
/// - `stream` is forced to `true`. A non-streaming client still gets JSON: the
///   engine sees the SSE reply differs from the client's mode and assembles it.
/// - `store` is forced to `false`.
/// - `instructions` is a string: an existing string is kept; missing and
///   `null` become `""`; a number or bool is left as sent (the upstream
///   refuses it loudly; it is never replaced by `""`). An array, or an
///   object as a one-element array, is leading `developer` content
///   ([`crate::dialect::instruction_element`]), each element either folded
///   into the text or prepended, never both: `instructions` becomes the
///   text of its text parts, bare strings and all-text message items
///   ([`crate::dialect::openai_responses::codex_instructions_text`], the
///   parser's rule; other keys of a part are never stringified into the
///   prompt), and every other element (an image, an `input_file` or
///   `input_audio`, an unknown part, a message item with any part that is
///   not text, any other item or value) is prepended to `input`, in source
///   order, so nothing is dropped: each run of consecutive known content
///   parts (images, `input_file`, `input_audio`) as one `developer`
///   message, a message item (its text with it), an unknown part or any
///   other item or value as sent (an upstream refusal is loud, never
///   silent).
/// - `max_output_tokens`, `max_tokens` and `max_completion_tokens` are removed.
/// - `include` always gains `reasoning.encrypted_content`, whatever
///   `reasoning` is (a Codex model reasons by default even when the body
///   sets no effort): with `store: false` the reasoning items can only be
///   replayed on the next turn from their encrypted content. A missing or
///   non-array `include` is replaced; an array keeps its entries (no
///   duplicate).
/// - A plain-string `input` (allowed by the public Responses API, refused by
///   Codex with `Input must be a list`) becomes a single user message:
///   `[{"type":"message","role":"user","content":[{"type":"input_text","text":s}]}]`.
///   An array `input` is kept verbatim; a missing, `null` or other non-string
///   `input` is left as is (never added), except that the elements an
///   array or object `instructions` prepends (above; after this
///   conversion) become a missing or `null` `input`. Any other non-array
///   `input` is left as is.
///
/// All other fields (`tools`, `reasoning`, `parallel_tool_calls`, ...) are
/// untouched. A non-object body is left as is.
pub fn normalize_codex_responses_body(body: &mut Value) {
    let Some(o) = body.as_object_mut() else {
        return;
    };
    if let Some(input) = o.get_mut("input").filter(|v| v.is_string()) {
        let text = input.take();
        *input = serde_json::json!([{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": text}],
        }]);
    }
    o.insert("stream".into(), Value::Bool(true));
    o.insert("store".into(), Value::Bool(false));
    let instructions = o.get("instructions");
    let (text, leading) = match instructions {
        Some(Value::String(_) | Value::Number(_) | Value::Bool(_)) => (None, Vec::new()),
        Some(Value::Array(_) | Value::Object(_)) => (
            Some(crate::dialect::openai_responses::codex_instructions_text(
                instructions,
            )),
            instructions_leading_items(instructions),
        ),
        _ => (Some(String::new()), Vec::new()),
    };
    if let Some(i) = text {
        o.insert("instructions".into(), Value::String(i));
    }
    if !leading.is_empty() {
        match o.get_mut("input") {
            Some(Value::Array(input)) => {
                input.splice(0..0, leading);
            }
            None | Some(Value::Null) => {
                o.insert("input".into(), Value::Array(leading));
            }
            Some(_) => {}
        }
    }
    for k in CODEX_UNSUPPORTED_LIMIT_FIELDS {
        o.remove(*k);
    }
    let encrypted = Value::String(REASONING_ENCRYPTED_CONTENT.into());
    match o.get_mut("include").and_then(Value::as_array_mut) {
        Some(include) => {
            if !include.contains(&encrypted) {
                include.push(encrypted);
            }
        }
        None => {
            o.insert("include".into(), Value::Array(vec![encrypted]));
        }
    }
}

/// The elements of an array or object `instructions` that its text
/// ([`crate::dialect::openai_responses::codex_instructions_text`]) does
/// not hold, as `input` items to prepend, in source order: every element
/// but a text part or a bare string ([`crate::dialect::is_text_part`]) or
/// an all-text message item ([`crate::dialect::Instruction::TextMessage`]).
/// Each run of consecutive other parts (`input_image`, `input_file`,
/// `input_audio`, a part whose words the text does not read: a type-less
/// or text part with no string `text`, a `refusal` part with no non-blank
/// `refusal` or with a non-blank `text`; consecutive among these elements,
/// so a text element between two does not split them) becomes one
/// `developer` message; a message item with any part that is not text or
/// a `text` of its own, or any other element
/// ([`crate::dialect::Instruction::Other`]: an unknown part type, a
/// non-message item, a scalar), is kept as sent.
fn instructions_leading_items(instructions: Option<&Value>) -> Vec<Value> {
    use crate::dialect::Instruction;
    fn developer(parts: &mut Vec<Value>, out: &mut Vec<Value>) {
        if !parts.is_empty() {
            out.push(serde_json::json!({
                "type": "message",
                "role": "developer",
                "content": std::mem::take(parts),
            }));
        }
    }
    let mut out = Vec::new();
    let mut parts = Vec::new();
    for el in crate::dialect::instruction_elements(instructions) {
        match crate::dialect::instruction_element(el) {
            Instruction::Part(p) => {
                if !crate::dialect::is_text_part(p) {
                    parts.push(p.clone());
                }
            }
            Instruction::TextMessage(_) => {}
            Instruction::Message(v) | Instruction::Other(v) => {
                developer(&mut parts, &mut out);
                out.push(v.clone());
            }
        }
    }
    developer(&mut parts, &mut out);
    out
}

/// One window from the unified rate-limit headers.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WindowStatus {
    /// 0..1
    pub utilization: f64,
    pub reset: Option<DateTime<Utc>>,
}

/// Parsed `anthropic-ratelimit-unified-*` headers.
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct UnifiedRateLimit {
    /// `allowed`, `allowed_warning` or `rejected`.
    pub status: Option<String>,
    pub reset: Option<DateTime<Utc>>,
    pub five_hour: Option<WindowStatus>,
    pub seven_day: Option<WindowStatus>,
    pub representative_claim: Option<String>,
}

impl UnifiedRateLimit {
    pub fn rejected(&self) -> bool {
        self.status.as_deref() == Some("rejected")
    }

    pub fn is_empty(&self) -> bool {
        self.status.is_none() && self.five_hour.is_none() && self.seven_day.is_none()
    }
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok()).map(str::trim)
}

/// Unix seconds or RFC 3339 text. `None` outside the years 1970 to 9999.
fn epoch(s: &str) -> Option<DateTime<Utc>> {
    let t = match s.parse::<i64>() {
        Ok(n) => Utc.timestamp_opt(n, 0).single(),
        Err(_) => DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.with_timezone(&Utc)),
    };
    t.and_then(plausible_time)
}

pub fn parse_unified_headers(h: &HeaderMap) -> UnifiedRateLimit {
    let p = "anthropic-ratelimit-unified";
    let window = |w: &str| {
        let util =
            header(h, &format!("{p}-{w}-utilization")).and_then(|v| v.parse::<f64>().ok())?;
        Some(WindowStatus {
            utilization: util,
            reset: header(h, &format!("{p}-{w}-reset")).and_then(epoch),
        })
    };
    UnifiedRateLimit {
        status: header(h, &format!("{p}-status")).map(str::to_string),
        reset: header(h, &format!("{p}-reset")).and_then(epoch),
        five_hour: window("5h"),
        seven_day: window("7d"),
        representative_claim: header(h, &format!("{p}-representative-claim")).map(str::to_string),
    }
}

/// Whether the unified headers report any limit as reached: the overall or a
/// per-window (`5h`, `7d`) status of `rejected` (case aside), or a window at
/// finite utilization of 100% or more. Unlike [`UnifiedRateLimit::rejected`],
/// which decides lock scope, this only says the quota is not healthy.
fn unified_any_window_rejected_or_full(h: &HeaderMap) -> bool {
    let p = "anthropic-ratelimit-unified";
    let rejected = |name: &str| header(h, name).is_some_and(|v| v.eq_ignore_ascii_case("rejected"));
    if rejected(&format!("{p}-status")) {
        return true;
    }
    ["5h", "7d"].into_iter().any(|w| {
        rejected(&format!("{p}-{w}-status"))
            || header(h, &format!("{p}-{w}-utilization"))
                .and_then(|v| v.parse::<f64>().ok())
                .is_some_and(|u| u.is_finite() && u >= 1.0)
    })
}

/// Whether a Claude Code HTTP OAuth `429` is Anthropic's terse transport
/// refusal (`rate_limit_error` with message `Error`) rather than a real limit.
///
/// Such a reply reports no reached limit in its unified headers (no overall
/// or per-window `rejected` status, no window at 100%) and the account's
/// quota is healthy, so the same account can still serve the request through
/// its ACP harness. A genuine exhaustion or a descriptive rate-limit message
/// is never a match.
pub fn is_anthropic_terse_oauth_429(
    provider: SubscriptionProvider,
    headers: &HeaderMap,
    body: &str,
) -> bool {
    if provider != SubscriptionProvider::ClaudeCode || unified_any_window_rejected_or_full(headers)
    {
        return false;
    }
    // A real limit or a credit error is never the terse transport refusal.
    if matches!(
        crate::canonical::classify_error_text("", body),
        crate::canonical::ErrorKind::QuotaExhausted
            | crate::canonical::ErrorKind::CreditReservation
            | crate::canonical::ErrorKind::CreditExhausted
    ) {
        return false;
    }
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    if v["error"]["type"].as_str() != Some("rate_limit_error") {
        return false;
    }
    v["error"]["message"].as_str().is_some_and(|m| {
        let m = m.trim();
        m.is_empty() || m.eq_ignore_ascii_case("error")
    })
}

/// Codex usage headers (`x-codex-{primary,secondary}-*`).
///
/// The windows are filed as the 5h or 7d window by
/// [`file_usage_windows`], the same rule the usage poller uses: by length
/// (`x-codex-*-window-minutes`), not by position, since upstream can report
/// the weekly window as `primary`. A zeroed window without a length is a
/// placeholder and skipped; an unlabeled window takes the slot left free; when
/// both land in one slot the more constraining one is kept.
///
/// A rejection (any window at 100%) carries `reset` = the latest reset among
/// the full windows, read before filing so a dropped window still counts; the
/// account lock ends there.
pub fn parse_codex_headers(h: &HeaderMap, now: DateTime<Utc>) -> UnifiedRateLimit {
    let window = |w: &str| {
        let used_pct =
            header(h, &format!("x-codex-{w}-used-percent")).and_then(|v| v.parse::<f64>().ok())?;
        let resets_at = header(h, &format!("x-codex-{w}-reset-after-seconds"))
            .and_then(|v| v.parse::<i64>().ok())
            .and_then(Duration::try_seconds)
            .and_then(|d| time_from(now, d));
        let length_secs = header(h, &format!("x-codex-{w}-window-minutes"))
            .and_then(|v| v.parse::<u64>().ok())
            .map(|m| m as f64 * 60.0);
        Some(UsageWindow {
            used_pct,
            resets_at,
            length_secs,
        })
    };
    let (primary, secondary) = (window("primary"), window("secondary"));
    let full: Vec<&UsageWindow> = [primary.as_ref(), secondary.as_ref()]
        .into_iter()
        .flatten()
        .filter(|w| w.used_pct / 100.0 >= 1.0)
        .collect();
    let rejected = !full.is_empty();
    let reset = full.iter().filter_map(|w| w.resets_at).max();
    let filed = file_usage_windows(primary, secondary);
    if let Some((slot, dropped)) = &filed.dropped {
        let kept = match slot {
            BucketKind::FiveHour => filed.five_hour.as_ref(),
            _ => filed.seven_day.as_ref(),
        };
        tracing::debug!(
            slot = slot.as_str(),
            kept_used_pct = kept.map(|w| w.used_pct),
            kept_window_minutes = kept.and_then(|w| w.length_secs).map(|s| s / 60.0),
            dropped_used_pct = dropped.used_pct,
            dropped_window_minutes = dropped.length_secs.map(|s| s / 60.0),
            "codex usage headers: both windows map to one slot; keeping the more constraining one"
        );
    }
    let status = |w: UsageWindow| WindowStatus {
        utilization: w.used_pct / 100.0,
        reset: w.resets_at,
    };
    let five = filed.five_hour.map(status);
    let seven = filed.seven_day.map(status);
    UnifiedRateLimit {
        status: (five.is_some() || seven.is_some())
            .then(|| if rejected { "rejected" } else { "allowed" }.to_string()),
        reset,
        five_hour: five,
        seven_day: seven,
        representative_claim: None,
    }
}

/// Model families a weekly `representative_claim` can be scoped to (the
/// Claude families of the Anthropic dialect).
const MODEL_SCOPES: &[&str] = &["opus", "sonnet", "haiku", "fable", "mythos"];
/// `seven_day_*` claim suffixes that are not model scopes on top of the ones
/// shared with the usage poller (`oauth_apps`, `overage_included` and
/// `cowork`, see `pill_router_core::quota::NON_MODEL_SCOPE_SUFFIXES`).
/// `scoped` is a generic marker only a `representative_claim` uses
/// (`seven_day_scoped`): it says a scoped weekly allowance was hit without
/// naming the model.
const CLAIM_ONLY_NON_MODEL_SUFFIXES: &[&str] = &["scoped"];
/// Claims that name a window shared by every model on the account.
const ACCOUNT_WIDE_CLAIMS: &[&str] = &[
    "five_hour",
    "5h",
    "seven_day",
    "7d",
    "seven_day_oauth_apps",
    "7d_oauth_apps",
    "seven_day_cowork",
    "7d_cowork",
];
/// Claims that name a scoped weekly allowance without naming its model.
const SCOPED_MARKER_CLAIMS: &[&str] = &[
    "seven_day_scoped",
    "7d_scoped",
    "seven_day_overage_included",
    "7d_overage_included",
    "overage_included",
];

/// The quota scope a rejected `representative_claim` names, when it is
/// model-scoped (`seven_day_sonnet` -> `sonnet`, codenamed
/// `seven_day_omelette` -> `omelette`). `known_scopes` are the account's
/// existing scoped weekly buckets; a claim naming one of them in any casing
/// returns that bucket's own scope, so the bucket is updated in place.
/// Account-wide claims (`five_hour`, `seven_day`), product-surface caps
/// (`seven_day_cowork`) and unrecognized claims return `None`.
pub fn model_scoped_claim(claim: &str, known_scopes: &[String]) -> Option<String> {
    let c = claim.trim().to_ascii_lowercase();
    let scope = c
        .strip_prefix("seven_day_")
        .or_else(|| c.strip_prefix("7d_"))?;
    if scope.is_empty()
        || is_non_model_scope_suffix(scope)
        || CLAIM_ONLY_NON_MODEL_SUFFIXES.contains(&scope)
    {
        return None;
    }
    if let Some(k) = known_scopes.iter().find(|k| k.eq_ignore_ascii_case(scope)) {
        return Some(k.clone());
    }
    let known = MODEL_SCOPES.iter().any(|m| scope.contains(m))
        || scoped_weekly_codename_family(scope).is_some();
    known.then(|| scope.to_string())
}

/// Whether `claim` names a window shared by every model on the account.
fn claim_is_account_wide(claim: &str) -> bool {
    ACCOUNT_WIDE_CLAIMS.contains(&claim.trim().to_ascii_lowercase().as_str())
}

/// Whether `claim` names a scoped weekly allowance without naming its model.
fn claim_is_scoped_marker(claim: &str) -> bool {
    SCOPED_MARKER_CLAIMS.contains(&claim.trim().to_ascii_lowercase().as_str())
}

/// The scoped weekly bucket a quota rejection most likely hit, when nothing
/// says the whole account is out of quota.
///
/// Used when a rejection names no model scope (an absent, generic or
/// overage-included `representative_claim`, a plain `429` without unified
/// headers, or a harness quota error). Returns the scope only when:
///
/// - `rl` (when given) is not a rejection naming an account-wide window
///   (`five_hour`, `seven_day`, `oauth_apps`, `cowork`) and reports neither
///   window at 100% (an allowed snapshot's claim only names the binding
///   window, so it is ignored);
/// - the account's general buckets (`five_hour`, `seven_day`) are each below
///   `general_full_pct` as of now;
/// - `model` draws on one of the account's scoped weekly buckets, or no
///   model is known, the claim is a scoped marker
///   (`seven_day_overage_included`, ...) and the account has exactly one
///   scoped weekly bucket.
///
/// Anything else (`None`) keeps the account-wide lock.
pub fn infer_scoped_weekly_rejection(
    router: &ModelPoolRouter,
    account_id: &str,
    model: Option<&str>,
    rl: Option<&UnifiedRateLimit>,
    general_full_pct: f64,
) -> Option<String> {
    // On an allowed snapshot `representative_claim` only names the binding
    // window (Anthropic sends `five_hour`/`seven_day` on nearly every
    // response), so only a rejected snapshot's claim says what ran out.
    let claim = rl
        .filter(|r| r.rejected())
        .and_then(|r| r.representative_claim.as_deref());
    if claim.is_some_and(claim_is_account_wide) {
        return None;
    }
    if let Some(r) = rl {
        let full = |w: &Option<WindowStatus>| w.as_ref().is_some_and(|w| w.utilization >= 1.0);
        if full(&r.five_hour) || full(&r.seven_day) {
            return None;
        }
    }
    let now = router.now();
    let quotas = router.quotas();
    match model {
        // A known model only ever pauses its own family's bucket: the sole
        // bucket of another family is never the one this request hit.
        Some(m) => quotas.scoped_weekly_for_model(account_id, m, now, general_full_pct),
        None => claim
            .is_some_and(claim_is_scoped_marker)
            .then(|| quotas.sole_scoped_weekly(account_id, now, general_full_pct))
            .flatten(),
    }
}

/// Mark the account's `scope` scoped weekly bucket exhausted after a refusal
/// of a request sent at `sent_at`, leaving every other bucket and the
/// account's locks alone. See
/// [`pill_router_core::quota::QuotaGraph::mark_scoped_weekly_exhausted`].
pub fn mark_scoped_weekly_exhausted(
    router: &ModelPoolRouter,
    account_id: &str,
    provider: SubscriptionProvider,
    scope: &str,
    sent_at: DateTime<Utc>,
    named_reset: Option<DateTime<Utc>>,
) {
    router.quotas().mark_scoped_weekly_refused(
        account_id,
        provider,
        scope,
        router.now(),
        sent_at,
        named_reset,
    );
}

/// What [`RateLimitApplier::apply_detailed`] did with a header snapshot.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RateLimitOutcome {
    /// The snapshot updated the quota graph.
    pub applied: bool,
    /// A rejection scoped to one model family: that scoped weekly bucket was
    /// marked exhausted instead of locking the whole account.
    pub scoped_rejection: Option<String>,
    /// The rejection hard-locked the whole account: the lock on it just
    /// before and the lock's end, so the caller can tell whether it is news
    /// (see [`crate::ProxyState::apply_oauth_rate_limits`]).
    pub account_lock: Option<AccountHardLock>,
    /// The rejection was out of date: the window it is about was read by a
    /// request sent later and shows room, so nothing was locked and nothing
    /// may be locked for this reply.
    pub late_rejection: bool,
}

/// A whole-account hard lock a rate-limit rejection installed (or kept).
#[derive(Debug, Clone, PartialEq)]
pub struct AccountHardLock {
    /// The account's lock just before the rejection.
    pub prior: Option<QuotaLock>,
    /// When the account's hard lock ends now.
    pub until: DateTime<Utc>,
}

/// Applies header-derived quota state with a per-account monotonic guard: data
/// from a request sent before the most recently applied one is ignored, and
/// so is what it says about a window that a request sent later (a poll, say)
/// already read.
#[derive(Debug, Default)]
pub struct RateLimitApplier {
    last_applied: Mutex<HashMap<String, DateTime<Utc>>>,
}

impl RateLimitApplier {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when the snapshot was applied to the quota graph.
    ///
    /// Outside the request path, a snapshot that is not a rejection shows the
    /// account has quota again, so it clears a hard (quota) lock installed
    /// before the snapshot's request was sent. It is not a success: transient
    /// locks and transient streaks are left for a committed response to
    /// clear. The request path uses [`RateLimitApplier::apply_detailed`].
    pub fn apply(
        &self,
        router: &ModelPoolRouter,
        account: &AccountConfig,
        rl: &UnifiedRateLimit,
        sent_at: DateTime<Utc>,
    ) -> bool {
        let out = self.apply_detailed(router, account, rl, sent_at);
        if out.applied && !rl.rejected() {
            router.clear_hard_lock(&account_key(&account.id), sent_at);
        }
        out.applied
    }

    /// [`RateLimitApplier::apply_detailed_for_model`] without a requested
    /// model: only an explicit model-scoped claim (or a scoped marker on an
    /// account with a single scoped weekly bucket) avoids the account lock.
    pub fn apply_detailed(
        &self,
        router: &ModelPoolRouter,
        account: &AccountConfig,
        rl: &UnifiedRateLimit,
        sent_at: DateTime<Utc>,
    ) -> RateLimitOutcome {
        self.apply_detailed_for_model(router, account, rl, sent_at, None)
    }

    /// Apply a snapshot to the quota graph and report a model-scoped rejection.
    ///
    /// A rejection whose `representative_claim` is scoped to one model family
    /// (e.g. `seven_day_sonnet`) only exhausts that family's scoped weekly
    /// bucket, so other models on the account keep their sessions. A
    /// rejection naming no model scope is treated the same way when
    /// [`infer_scoped_weekly_rejection`] finds the requested `model`'s scoped
    /// weekly bucket and no sign that the account's general windows are out.
    /// Any other rejection locks the whole account until its reset, unless
    /// it is out of date ([`RateLimitOutcome::late_rejection`]): a request
    /// sent before a banked reset may be refused only after it, and must not
    /// make the account look out again.
    ///
    /// Never reports success: a response can carry `allowed` headers and still
    /// fail (a 5xx, or a 200 whose stream then errors). On the request path
    /// only a committed response clears locks and transient streaks.
    pub fn apply_detailed_for_model(
        &self,
        router: &ModelPoolRouter,
        account: &AccountConfig,
        rl: &UnifiedRateLimit,
        sent_at: DateTime<Utc>,
        model: Option<&str>,
    ) -> RateLimitOutcome {
        let mut out = RateLimitOutcome::default();
        if rl.is_empty() {
            return out;
        }
        let key = account_key(&account.id);
        let scoped = if rl.rejected() {
            let known: Vec<String> = router
                .quotas()
                .get(&account.id)
                .map(|q| {
                    q.buckets
                        .iter()
                        .filter(|b| b.key.kind == BucketKind::ScopedWeekly)
                        .filter_map(|b| b.key.scope.clone())
                        .collect()
                })
                .unwrap_or_default();
            rl.representative_claim
                .as_deref()
                .and_then(|c| model_scoped_claim(c, &known))
                .or_else(|| {
                    // Rung 1 of the threshold ladder (100%): see
                    // `SCOPED_FALLBACK_GENERAL_FULL_PCT`.
                    infer_scoped_weekly_rejection(router, &account.id, model, Some(rl), 100.0)
                })
        } else {
            None
        };
        if let Some(scope) = &scoped {
            mark_scoped_weekly_exhausted(
                router,
                &account.id,
                account.provider,
                scope,
                sent_at,
                rl.reset.or(rl.seven_day.as_ref().and_then(|w| w.reset)),
            );
            tracing::info!(
                account = %account.id,
                scope = %scope,
                representative_claim = rl.representative_claim.as_deref().unwrap_or(""),
                "model-scoped rate limit rejected; only that model family is paused on this account"
            );
            out.scoped_rejection = Some(scope.clone());
        } else if rl.rejected()
            && refused_windows(rl).is_some_and(|refused| {
                router.quotas().get(&account.id).is_some_and(|q| {
                    q.shows_room_since(&refused, sent_at.min(router.now()), router.now())
                })
            })
        {
            tracing::info!(
                account = %account.id,
                representative_claim = rl.representative_claim.as_deref().unwrap_or(""),
                "unified rate limit rejected a request sent before the account's quota was last read; it shows room, so the account is not paused"
            );
            out.late_rejection = true;
        } else if rl.rejected() {
            // A rejection is always fresh information about *now*.
            let window = match rl.representative_claim.as_deref() {
                Some(c) if c.contains("7d") || c.contains("seven") => rl.seven_day.as_ref(),
                _ => rl.five_hour.as_ref().or(rl.seven_day.as_ref()),
            };
            let until = rl.reset.or(window.and_then(|w| w.reset));
            tracing::warn!(
                account = %account.id,
                representative_claim = rl.representative_claim.as_deref().unwrap_or(""),
                five_hour_util = ?rl.five_hour.as_ref().map(|w| w.utilization),
                seven_day_util = ?rl.seven_day.as_ref().map(|w| w.utilization),
                until = ?until,
                "unified rate limit rejected; pausing the whole account"
            );
            let now = router.now();
            let prior = router.locks().get(&key, now);
            router.observe_rejection(
                &key,
                LockKind::Hard,
                None,
                until,
                "unified rate limit rejected",
            );
            out.account_lock = router
                .locks()
                .get(&key, now)
                .filter(|l| l.kind == LockKind::Hard)
                .map(|l| AccountHardLock {
                    prior,
                    until: l.until,
                });
        }
        {
            let mut g = self.last_applied.lock();
            // One dated in the future (the clock was set back) blocks nothing.
            if let Some(prev) = g.get(&account.id)
                && sent_at < *prev
                && *prev <= router.now()
            {
                return out;
            }
            g.insert(account.id.clone(), sent_at);
        }
        out.applied = true;
        let now = router.now();
        let sent_at = sent_at.min(now);
        let quotas = router.quotas();
        quotas.update(&account.id, account.provider, now, |q| {
            for (kind, w) in [
                (BucketKind::FiveHour, &rl.five_hour),
                (BucketKind::SevenDay, &rl.seven_day),
            ] {
                let k = BucketKey::new(kind);
                if let Some(w) = w
                    && !q.knows_newer(&k, sent_at, now)
                {
                    let mut b = q
                        .bucket(&k)
                        .cloned()
                        .unwrap_or_else(|| QuotaBucket::new(k, 0.0, None));
                    b.used_pct = (w.utilization * 100.0).clamp(0.0, 100.0);
                    b.mark_read(sent_at);
                    if w.reset.is_some() {
                        b.resets_at = w.reset;
                        b.reset_guessed = false;
                    }
                    q.upsert_bucket(b);
                }
            }
            q.mark_polled(now);
        });
        out
    }
}

/// The general windows a rejected snapshot is about: the one its claim
/// names, else those it reports full. Empty when it says neither. `None` for
/// a claim about another allowance, which no general window speaks for.
fn refused_windows(rl: &UnifiedRateLimit) -> Option<Vec<BucketKind>> {
    let claim = rl.representative_claim.as_deref().map(str::trim);
    match claim.map(str::to_ascii_lowercase).as_deref() {
        Some("five_hour" | "5h") => Some(vec![BucketKind::FiveHour]),
        Some("seven_day" | "7d") => Some(vec![BucketKind::SevenDay]),
        None | Some("") => {
            let full = |w: &Option<WindowStatus>| w.as_ref().is_some_and(|w| w.utilization >= 1.0);
            let mut windows = Vec::new();
            if full(&rl.five_hour) {
                windows.push(BucketKind::FiveHour);
            }
            if full(&rl.seven_day) {
                windows.push(BucketKind::SevenDay);
            }
            Some(windows)
        }
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::quota::AccountQuota;
    use serde_json::json;

    #[test]
    fn the_dialect_known_before_the_credential_is_the_one_the_target_uses() {
        let cred = OAuthCredential {
            access_token: "at-dialect-check".into(),
            ..Default::default()
        };
        let pollers = PollerConfig::default();
        for provider in SubscriptionProvider::ALL {
            let acct = AccountConfig {
                id: "x".into(),
                provider,
                label: String::new(),
                enabled: true,
                http_oauth_enabled: true,
                plan_tier: String::new(),
                priority: 0,
                weight: 1,
            };
            for route in [
                CodexRoute::Responses,
                CodexRoute::Compact,
                CodexRoute::Search,
            ] {
                let built = oauth_target(&acct, &cred, &pollers, None, route);
                if provider == SubscriptionProvider::Grok {
                    // Its credential is a whole file, which this would send.
                    assert!(matches!(built, Err(CoreError::Compliance(_))));
                    continue;
                }
                assert_eq!(
                    built.ok().map(|t| t.dialect),
                    oauth_dialect(provider),
                    "{provider}"
                );
            }
        }
    }

    fn grok_account(on: bool) -> AccountConfig {
        AccountConfig {
            id: "g".into(),
            provider: SubscriptionProvider::Grok,
            label: String::new(),
            enabled: true,
            http_oauth_enabled: on,
            plan_tier: String::new(),
            priority: 0,
            weight: 1,
        }
    }

    const GROK_CALL: GrokCall<'static> = GrokCall {
        model: "grok-9",
        client_version: "1.0.122",
        session: None,
    };

    #[test]
    fn a_grok_request_takes_one_field_of_the_sign_in_or_is_none() {
        let pollers = PollerConfig::default();
        let cred = |text: String| OAuthCredential {
            access_token: text.into(),
            ..Default::default()
        };
        let file = json!({"https://auth.x.ai::c": {"key": "at-1", "refresh_token": "rt-1"}});
        let file = file.to_string();
        let acct = grok_account(true);
        let t = grok_target(&acct, &cred(file.clone()), &pollers, GROK_CALL).unwrap();
        assert_eq!(t.url, "https://cli-chat-proxy.grok.com/v1/responses");
        assert_eq!(t.dialect, oauth_dialect(acct.provider).unwrap());
        assert_eq!(t.headers[0].1, "Bearer at-1");
        assert!(t.headers.iter().all(|(k, v)| !v.contains("rt-1")
            && !k.contains("user-agent")
            && k != "x-grok-conv-id"));
        assert!(!format!("{t:?}").contains("at-1"));

        for bad in [
            "at-1".to_string(),
            "{}".into(),
            file.replace("auth.x.ai", "x.ai"),
        ] {
            let e = grok_target(&acct, &cred(bad.clone()), &pollers, GROK_CALL).unwrap_err();
            assert!(!e.to_string().contains("at-1"), "{bad}: {e}");
        }
        let off = grok_target(
            &grok_account(false),
            &cred(file.clone()),
            &pollers,
            GROK_CALL,
        );
        assert!(matches!(off, Err(CoreError::Compliance(_))));
        for model in ["", "grok 9", "grok-9\r\nx: y"] {
            let call = GrokCall { model, ..GROK_CALL };
            assert!(grok_target(&acct, &cred(file.clone()), &pollers, call).is_err());
        }
        let plain = PollerConfig {
            grok_base_url: "http://plan.example.test".into(),
            ..Default::default()
        };
        assert!(grok_target(&acct, &cred(file), &plain, GROK_CALL).is_err());
    }

    #[test]
    fn a_grok_conversation_id_is_the_accounts_own_and_never_the_clients() {
        let id = grok_conv_id("g1", "client-session");
        assert_eq!(id, grok_conv_id("g1", "client-session"));
        assert_ne!(id, grok_conv_id("g2", "client-session"));
        assert_ne!(id, grok_conv_id("g1", "client-session-2"));
        assert!(uuid::Uuid::parse_str(&id).is_ok());
    }

    #[test]
    fn a_grok_body_keeps_only_what_the_endpoint_is_to_get() {
        let mut b = json!({"model": "grok-9", "instructions": "Be brief.", "input": [
                {"type": "message", "role": "user", "content": "hi"},
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": ""}], "encrypted_content": "mine"},
                {"type": "reasoning", "summary": [], "encrypted_content": "theirs"},
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "plain"}]}],
            "tools": [{"type": "function", "name": "f", "description": null, "parameters": {}}],
            "tool_choice": "auto", "max_output_tokens": 5, "temperature": 0.5, "top_p": null,
            "service_tier": "priority", "prompt_cache_key": "k", "user": "u", "metadata": {},
            "include": ["web_search_call.action.sources"], "store": true, "stream": false,
            "reasoning": {"effort": "max", "summary": "auto"}});
        normalize_grok_body(&mut b, &["low", "high"], |s| s == "mine");
        assert_eq!(
            b,
            json!({"model": "grok-9", "input": [
                    {"type": "message", "role": "system", "content": "Be brief."},
                    {"type": "message", "role": "user", "content": "hi"},
                    {"type": "reasoning", "summary": [], "encrypted_content": "mine"}],
                "tools": [{"type": "function", "name": "f", "parameters": {}}],
                "tool_choice": "auto", "max_output_tokens": 5, "temperature": 0.5,
                "include": ["reasoning.encrypted_content"], "store": false, "stream": true,
                "reasoning": {"effort": "high", "summary": "concise"}})
        );
        // Nothing asked for, nothing known: the model's own effort.
        for (efforts, asked, want) in [
            (&["low"][..], Value::Null, Value::Null),
            (&[][..], json!("max"), json!("max")),
            (&["low"][..], json!("turbo"), Value::Null),
        ] {
            let mut b = json!({"input": [], "reasoning": {"effort": asked}});
            normalize_grok_body(&mut b, efforts, |_| true);
            assert_eq!(b["reasoning"]["effort"], want);
            assert_eq!(b["input"], json!([]));
        }
    }

    #[test]
    fn codex_search_headers_forward_the_client_or_fall_back() {
        let get = |hs: &[(String, String)], k: &str| {
            hs.iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        let mut pollers = PollerConfig::default();
        let hs = codex_client_headers(&CodexClientHeaders::default(), &pollers);
        assert_eq!(get(&hs, "originator"), "codex_cli_rs");
        assert_eq!(get(&hs, "version"), CODEX_SEARCH_CLIENT_VERSION);
        assert_eq!(get(&hs, "user-agent"), "codex_cli_rs/0.179.0");
        pollers.codex_client_version = Some(" 0.181.0 ".into());
        let hs = codex_client_headers(&CodexClientHeaders::default(), &pollers);
        assert_eq!(get(&hs, "version"), "0.181.0");
        assert_eq!(get(&hs, "user-agent"), "codex_cli_rs/0.181.0");

        let mut h = HeaderMap::new();
        h.insert("originator", "codex_exec".parse().unwrap());
        h.insert("version", "0.179.2".parse().unwrap());
        h.insert("user-agent", "codex_exec/0.179.2 (Linux)".parse().unwrap());
        let client = CodexClientHeaders::from_headers(&h);
        let hs = codex_client_headers(&client, &pollers);
        assert_eq!(get(&hs, "originator"), "codex_exec");
        assert_eq!(get(&hs, "version"), "0.179.2");
        assert_eq!(get(&hs, "user-agent"), "codex_exec/0.179.2 (Linux)");
        // Blank or oversized values are not forwarded.
        h.insert("version", " ".parse().unwrap());
        h.insert("originator", "x".repeat(300).parse().unwrap());
        let client = CodexClientHeaders::from_headers(&h);
        assert_eq!((client.version, client.originator), (None, None));
    }

    const TERSE: &str = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Error"}}"#;

    fn terse_body(message: &str) -> String {
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": message}})
            .to_string()
    }

    #[test]
    fn non_model_claims_name_no_scope_in_any_casing() {
        for claim in [
            "seven_day_scoped",
            "7d_scoped",
            "Seven_Day_Scoped",
            "seven_day_cowork",
            "7d_CoWork",
            "seven_day_oauth_apps",
            "Seven_Day_OAuth_Apps",
            "seven_day_overage_included",
            "7D_OVERAGE_INCLUDED",
            "seven_day_",
            "seven_day",
            "five_hour",
        ] {
            assert_eq!(model_scoped_claim(claim, &[]), None, "{claim:?}");
        }
        assert_eq!(
            model_scoped_claim("seven_day_omelette", &[]).as_deref(),
            Some("omelette")
        );
        assert_eq!(
            model_scoped_claim("Seven_Day_Omelette", &["Omelette".into()]).as_deref(),
            Some("Omelette")
        );
        assert_eq!(
            model_scoped_claim("7d_sonnet", &[]).as_deref(),
            Some("sonnet")
        );
    }

    #[test]
    fn terse_429_matches_claude_code_without_rejected_status() {
        let cc = SubscriptionProvider::ClaudeCode;
        assert!(is_anthropic_terse_oauth_429(cc, &HeaderMap::new(), TERSE));
        for m in ["error", "ERROR", "  Error \n", "", "   "] {
            assert!(
                is_anthropic_terse_oauth_429(cc, &HeaderMap::new(), &terse_body(m)),
                "{m:?}"
            );
        }
        // Non-rejected unified headers do not block the match.
        let mut h = HeaderMap::new();
        h.insert(
            "anthropic-ratelimit-unified-status",
            "allowed".parse().unwrap(),
        );
        assert!(is_anthropic_terse_oauth_429(cc, &h, TERSE));
    }

    #[test]
    fn terse_429_matches_with_a_top_level_request_id() {
        let body = json!({
            "type": "error",
            "error": {"type": "rate_limit_error", "message": "Error"},
            "request_id": "req_01abc"
        })
        .to_string();
        assert!(is_anthropic_terse_oauth_429(
            SubscriptionProvider::ClaudeCode,
            &HeaderMap::new(),
            &body
        ));
    }

    #[test]
    fn terse_429_never_matches_quota_exhaustion_outside_the_message() {
        // The message alone would match: only the exhaustion guard rejects these.
        // Plain "quota" text loses to `rate_limit` in the classifier, so the guard
        // keys on the explicit exhaustion markers.
        for detail in ["usage_limit_reached", "insufficient_quota"] {
            let body = json!({
                "type": "error",
                "error": {"type": "rate_limit_error", "message": "Error", "detail": detail}
            })
            .to_string();
            assert_eq!(
                crate::canonical::classify_error_text("", &body),
                crate::canonical::ErrorKind::QuotaExhausted,
                "{body}"
            );
            assert!(
                !is_anthropic_terse_oauth_429(
                    SubscriptionProvider::ClaudeCode,
                    &HeaderMap::new(),
                    &body
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn terse_429_never_matches_other_providers() {
        for p in [
            SubscriptionProvider::Codex,
            SubscriptionProvider::Antigravity,
            SubscriptionProvider::Muse,
            SubscriptionProvider::Grok,
        ] {
            assert!(
                !is_anthropic_terse_oauth_429(p, &HeaderMap::new(), TERSE),
                "{p}"
            );
        }
    }

    #[test]
    fn terse_429_never_matches_a_rejected_unified_status() {
        let mut h = HeaderMap::new();
        h.insert(
            "anthropic-ratelimit-unified-status",
            "rejected".parse().unwrap(),
        );
        assert!(!is_anthropic_terse_oauth_429(
            SubscriptionProvider::ClaudeCode,
            &h,
            TERSE
        ));
    }

    fn unified(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn terse_429_never_matches_a_rejected_status_in_any_case_or_window() {
        let cc = SubscriptionProvider::ClaudeCode;
        for name in [
            "anthropic-ratelimit-unified-status",
            "anthropic-ratelimit-unified-5h-status",
            "anthropic-ratelimit-unified-7d-status",
        ] {
            for v in ["rejected", "REJECTED", " Rejected "] {
                let h = unified(&[("anthropic-ratelimit-unified-status", "allowed"), (name, v)]);
                assert!(
                    !is_anthropic_terse_oauth_429(cc, &h, TERSE),
                    "{name}: {v:?}"
                );
            }
        }
        // Allowed windows keep the match.
        let h = unified(&[
            ("anthropic-ratelimit-unified-status", "allowed_warning"),
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-status", "allowed_warning"),
        ]);
        assert!(is_anthropic_terse_oauth_429(cc, &h, TERSE));
    }

    #[test]
    fn terse_429_never_matches_a_full_window() {
        let cc = SubscriptionProvider::ClaudeCode;
        for (w, u) in [("5h", "1.0"), ("5h", "1"), ("7d", "1.05"), ("7d", " 2.5 ")] {
            let name = format!("anthropic-ratelimit-unified-{w}-utilization");
            let mut h = unified(&[("anthropic-ratelimit-unified-status", "allowed")]);
            h.insert(
                http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                u.parse().unwrap(),
            );
            assert!(!is_anthropic_terse_oauth_429(cc, &h, TERSE), "{w}={u}");
        }
        for u in ["0.95", "0.999", "NaN", "inf", "not-a-number"] {
            let h = unified(&[
                ("anthropic-ratelimit-unified-status", "allowed"),
                ("anthropic-ratelimit-unified-5h-utilization", u),
                ("anthropic-ratelimit-unified-7d-utilization", "0.5"),
            ]);
            assert!(is_anthropic_terse_oauth_429(cc, &h, TERSE), "{u}");
        }
    }

    #[test]
    fn rejected_lock_semantics_stay_overall_status_only() {
        // Per-window statuses never widen `rejected()`, which decides lock scope.
        let h = unified(&[
            ("anthropic-ratelimit-unified-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-status", "rejected"),
            ("anthropic-ratelimit-unified-5h-utilization", "1.0"),
        ]);
        assert!(!parse_unified_headers(&h).rejected());
    }

    #[test]
    fn terse_429_never_matches_descriptive_or_other_errors() {
        let cc = SubscriptionProvider::ClaudeCode;
        let none = HeaderMap::new();
        for body in [
            terse_body(
                "This request would exceed your account's rate limit. Please try again later.",
            ),
            terse_body("Errors"),
            terse_body("usage limit reached for your plan"),
            terse_body("insufficient_quota"),
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "Error"}})
                .to_string(),
            json!({"type": "error", "error": {"type": "rate_limit_error"}}).to_string(),
            json!({"type": "error", "error": {"type": "rate_limit_error", "message": 429}})
                .to_string(),
            json!({"error": "rate_limit_error"}).to_string(),
            "Error".to_string(),
            String::new(),
            "<html>429 Too Many Requests</html>".to_string(),
        ] {
            assert!(!is_anthropic_terse_oauth_429(cc, &none, &body), "{body}");
        }
    }

    #[test]
    fn codex_body_is_streamed_unstored_with_string_instructions_and_no_limits() {
        let mut b = json!({
            "model": "gpt-5.5-codex",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "stream": false,
            "store": true,
            "max_output_tokens": 64,
            "max_tokens": 32,
            "max_completion_tokens": 16,
            "reasoning": {"effort": "high", "summary": "auto"},
            "tools": [{"type": "function", "name": "f", "parameters": {}}],
            "parallel_tool_calls": false,
            "temperature": 0.2
        });
        let input = b["input"].clone();
        normalize_oauth_body(SubscriptionProvider::Codex, CodexRoute::Responses, &mut b);
        assert_eq!(b["stream"], json!(true));
        assert_eq!(b["store"], json!(false));
        assert_eq!(b["instructions"], json!(""));
        for k in ["max_output_tokens", "max_tokens", "max_completion_tokens"] {
            assert!(b.get(k).is_none(), "{k} must be stripped");
        }
        assert_eq!(b["input"], input);
        assert_eq!(b["reasoning"], json!({"effort": "high", "summary": "auto"}));
        assert_eq!(b["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(b["tools"][0]["name"], "f");
        // One tool call per turn: the Codex backend takes it.
        assert_eq!(b["parallel_tool_calls"], json!(false));
        assert_eq!(b["temperature"], json!(0.2));
        assert_eq!(b["model"], "gpt-5.5-codex");
    }

    #[test]
    fn codex_body_stream_and_store_are_forced_from_any_value() {
        for (stream, store) in [
            (None, None),
            (Some(json!(true)), Some(json!(false))),
            (Some(json!("yes")), Some(json!("no"))),
            (Some(json!(null)), Some(json!(1))),
        ] {
            let mut b = json!({"model": "m", "input": "x"});
            if let Some(s) = stream {
                b["stream"] = s;
            }
            if let Some(s) = store {
                b["store"] = s;
            }
            normalize_codex_responses_body(&mut b);
            assert_eq!(b["stream"], json!(true));
            assert_eq!(b["store"], json!(false));
        }
    }

    #[test]
    fn codex_instructions_string_is_kept_and_non_strings_default_to_empty() {
        let mut b = json!({"model": "m", "input": "x", "instructions": "be brief"});
        normalize_codex_responses_body(&mut b);
        assert_eq!(b["instructions"], "be brief");
        let mut b = json!({"model": "m", "input": "x", "instructions": ""});
        normalize_codex_responses_body(&mut b);
        assert_eq!(b["instructions"], "");
        for bad in [json!(null), json!([])] {
            let mut b = json!({"model": "m", "input": "x", "instructions": bad});
            normalize_codex_responses_body(&mut b);
            assert_eq!(b["instructions"], "");
            assert_eq!(b["input"].as_array().map(Vec::len), Some(1), "{b}");
        }
        let mut b = json!({"model": "m", "input": "x"});
        normalize_codex_responses_body(&mut b);
        assert_eq!(b["instructions"], "");
        // A4: a number or bool is left as sent (the upstream refuses it
        // loudly), never replaced by "".
        for scalar in [json!(3), json!(true)] {
            let mut b = json!({"model": "m", "input": "x", "instructions": scalar});
            normalize_codex_responses_body(&mut b);
            assert_eq!(b["instructions"], scalar);
            assert_eq!(b["input"].as_array().map(Vec::len), Some(1), "{b}");
        }
        // An object that is neither a part nor a message: no text, and it
        // is prepended to `input` as sent, never dropped.
        let mut b = json!({"model": "m", "input": "x", "instructions": {"a": 1}});
        normalize_codex_responses_body(&mut b);
        assert_eq!(b["instructions"], "");
        assert_eq!(b["input"][0], json!({"a": 1}), "{b}");
        assert_eq!(b["input"][1]["role"], "user", "{b}");
    }

    #[test]
    fn codex_structured_instructions_are_flattened_not_dropped() {
        for (instructions, want) in [
            (
                json!([{"type": "input_text", "text": "Be concise."}]),
                "Be concise.",
            ),
            (
                json!([{"type": "input_text", "text": "Be concise."},
                    {"type": "input_text", "text": "Use Rust."}]),
                "Be concise.\nUse Rust.",
            ),
            (json!(["a", "b"]), "a\nb"),
            (json!({"text": "Be concise."}), "Be concise."),
            (
                json!({"type": "input_text", "text": "Be concise."}),
                "Be concise.",
            ),
            // Object keys other than `text` never reach the prompt.
            (json!({"secret": "x", "text": 7}), ""),
        ] {
            let mut b = json!({"model": "m", "input": "x", "instructions": instructions});
            normalize_codex_responses_body(&mut b);
            assert_eq!(b["instructions"], want, "{instructions}");
        }
    }

    #[test]
    fn codex_reasoning_requests_encrypted_content_without_duplicates() {
        let reasoning = json!({"effort": "low"});
        let cases = [
            (None, json!(["reasoning.encrypted_content"])),
            (Some(json!(null)), json!(["reasoning.encrypted_content"])),
            (Some(json!("x")), json!(["reasoning.encrypted_content"])),
            (Some(json!([])), json!(["reasoning.encrypted_content"])),
            (
                Some(json!(["foo"])),
                json!(["foo", "reasoning.encrypted_content"]),
            ),
            (
                Some(json!(["reasoning.encrypted_content", "foo"])),
                json!(["reasoning.encrypted_content", "foo"]),
            ),
        ];
        for (include, want) in cases {
            let mut b = json!({"model": "m", "input": "x", "reasoning": reasoning});
            if let Some(i) = include.clone() {
                b["include"] = i;
            }
            normalize_codex_responses_body(&mut b);
            assert_eq!(b["include"], want, "include {include:?}");
            assert_eq!(b["reasoning"], reasoning);
        }
    }

    #[test]
    fn codex_include_gains_encrypted_content_without_reasoning() {
        // Flipped (R2 N2): `include` used to be left untouched when the
        // body set no `reasoning`; Codex still reasons then, and under
        // `store: false` that reasoning is replayable only from its
        // encrypted content, so the entry is always asked for.
        for reasoning in [None, Some(json!(null))] {
            for (include, want) in [
                (None, json!(["reasoning.encrypted_content"])),
                (Some(json!("x")), json!(["reasoning.encrypted_content"])),
                (
                    Some(json!(["foo"])),
                    json!(["foo", "reasoning.encrypted_content"]),
                ),
                (
                    Some(json!(["reasoning.encrypted_content", "foo"])),
                    json!(["reasoning.encrypted_content", "foo"]),
                ),
            ] {
                let mut b = json!({"model": "m", "input": "x"});
                if let Some(r) = reasoning.clone() {
                    b["reasoning"] = r;
                }
                if let Some(i) = include.clone() {
                    b["include"] = i;
                }
                normalize_codex_responses_body(&mut b);
                assert_eq!(
                    b["include"], want,
                    "reasoning {reasoning:?} include {include:?}"
                );
                assert_eq!(b.get("reasoning"), reasoning.as_ref());
            }
        }
    }

    #[test]
    fn compact_search_and_other_providers_are_untouched() {
        let original = json!({
            "model": "m",
            "input": "x",
            "stream": false,
            "store": true,
            "instructions": null,
            "max_output_tokens": 10,
            "max_tokens": 10
        });
        let cases = [
            (SubscriptionProvider::Codex, CodexRoute::Compact),
            (SubscriptionProvider::Codex, CodexRoute::Search),
            (SubscriptionProvider::ClaudeCode, CodexRoute::Responses),
            (SubscriptionProvider::ClaudeCode, CodexRoute::Compact),
            (SubscriptionProvider::Antigravity, CodexRoute::Responses),
            (SubscriptionProvider::Muse, CodexRoute::Responses),
            (SubscriptionProvider::Grok, CodexRoute::Responses),
        ];
        for (p, route) in cases {
            let mut b = original.clone();
            normalize_oauth_body(p, route, &mut b);
            assert_eq!(b, original, "{p} {route:?} must not change");
        }
        let mut not_object = json!(["x"]);
        normalize_codex_responses_body(&mut not_object);
        assert_eq!(not_object, json!(["x"]));
    }

    fn wrapped(text: &str) -> Value {
        json!([{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": text}]
        }])
    }

    #[test]
    fn codex_string_input_is_wrapped_into_one_user_message() {
        let mut b = json!({"model": "m", "input": "Reply with the single word OK."});
        normalize_oauth_body(SubscriptionProvider::Codex, CodexRoute::Responses, &mut b);
        assert_eq!(b["input"], wrapped("Reply with the single word OK."));
        assert_eq!(b["stream"], json!(true));
        assert_eq!(b["store"], json!(false));
    }

    #[test]
    fn codex_empty_string_input_wraps_cleanly() {
        let mut b = json!({"model": "m", "input": ""});
        normalize_codex_responses_body(&mut b);
        assert_eq!(b["input"], wrapped(""));
    }

    #[test]
    fn codex_array_input_is_kept_verbatim() {
        let input = json!([
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call_output", "call_id": "c1", "output": "42"},
            {"type": "message", "role": "user", "content": "plain"},
            "loose string item"
        ]);
        let mut b = json!({"model": "m", "input": input});
        normalize_codex_responses_body(&mut b);
        assert_eq!(b["input"], input);
        let mut empty = json!({"model": "m", "input": []});
        normalize_codex_responses_body(&mut empty);
        assert_eq!(empty["input"], json!([]));
    }

    #[test]
    fn codex_missing_null_or_other_input_is_left_alone() {
        let mut b = json!({"model": "m"});
        normalize_codex_responses_body(&mut b);
        assert!(b.get("input").is_none(), "input must not be fabricated");
        for other in [json!(null), json!(3), json!(true), json!({"text": "x"})] {
            let mut b = json!({"model": "m", "input": other});
            normalize_codex_responses_body(&mut b);
            assert_eq!(b["input"], other);
        }
    }

    #[test]
    fn string_input_is_untouched_for_compact_and_other_providers() {
        let cases = [
            (SubscriptionProvider::Codex, CodexRoute::Compact),
            (SubscriptionProvider::Codex, CodexRoute::Search),
            (SubscriptionProvider::ClaudeCode, CodexRoute::Responses),
            (SubscriptionProvider::Antigravity, CodexRoute::Responses),
            (SubscriptionProvider::Muse, CodexRoute::Responses),
            (SubscriptionProvider::Grok, CodexRoute::Responses),
        ];
        for (p, route) in cases {
            let mut b = json!({"model": "m", "input": "hello"});
            normalize_oauth_body(p, route, &mut b);
            assert_eq!(b["input"], json!("hello"), "{p} {route:?}");
        }
    }

    fn codex_headers(windows: &[(&str, &str, Option<&str>, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (w, pct, minutes, reset) in windows {
            let name = |f: &str| {
                http::header::HeaderName::from_bytes(format!("x-codex-{w}-{f}").as_bytes()).unwrap()
            };
            h.insert(name("used-percent"), pct.parse().unwrap());
            h.insert(name("reset-after-seconds"), reset.parse().unwrap());
            if let Some(m) = minutes {
                h.insert(name("window-minutes"), m.parse().unwrap());
            }
        }
        h
    }

    fn codex_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
    }

    fn at(reset_s: i64) -> Option<DateTime<Utc>> {
        Some(codex_now() + Duration::seconds(reset_s))
    }

    fn win(pct: f64, reset_s: i64) -> Option<WindowStatus> {
        Some(WindowStatus {
            utilization: pct / 100.0,
            reset: at(reset_s),
        })
    }

    #[test]
    fn codex_windows_in_the_usual_order_map_by_length() {
        let h = codex_headers(&[
            ("primary", "12", Some("300"), "600"),
            ("secondary", "40", Some("10080"), "86400"),
        ]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.five_hour, win(12.0, 600));
        assert_eq!(rl.seven_day, win(40.0, 86400));
        assert_eq!(rl.status.as_deref(), Some("allowed"));
        assert_eq!(rl.reset, None);
    }

    #[test]
    fn codex_windows_in_swapped_order_map_by_length() {
        let h = codex_headers(&[
            ("primary", "37", Some("10080"), "400000"),
            ("secondary", "0", Some("300"), "0"),
        ]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.five_hour, win(0.0, 0));
        assert_eq!(rl.seven_day, win(37.0, 400000));
        assert_eq!(rl.status.as_deref(), Some("allowed"));
    }

    #[test]
    fn codex_windows_without_a_usable_length_fall_back_to_position() {
        let h = codex_headers(&[
            ("primary", "12", None, "600"),
            ("secondary", "40", None, "86400"),
        ]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.five_hour, win(12.0, 600));
        assert_eq!(rl.seven_day, win(40.0, 86400));

        // Unparseable, negative or zero lengths are unknown and fall back the
        // same way when neither window has a usable one.
        for (a, b) in [("abc", ""), ("-5", "3d"), ("0", "0"), ("", "0")] {
            let h = codex_headers(&[
                ("primary", "12", (!a.is_empty()).then_some(a), "600"),
                ("secondary", "40", (!b.is_empty()).then_some(b), "86400"),
            ]);
            let rl = parse_codex_headers(&h, codex_now());
            assert_eq!(rl.five_hour, win(12.0, 600), "{a}/{b}");
            assert_eq!(rl.seven_day, win(40.0, 86400), "{a}/{b}");
        }

        // There is no in-between band: anything over a day is the 7d window.
        let h = codex_headers(&[
            ("primary", "12", Some("2880"), "600"),
            ("secondary", "40", Some("4320"), "86400"),
        ]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.five_hour, None);
        assert_eq!(rl.seven_day, win(40.0, 86400));
    }

    #[test]
    fn codex_live_placeholder_secondary_is_skipped() {
        // Live shape: the weekly window as primary, a zeroed secondary with
        // window-minutes 0 (or no window-minutes at all).
        for minutes in [Some("0"), None] {
            let h = codex_headers(&[
                ("primary", "37", Some("10080"), "400000"),
                ("secondary", "0", minutes, "0"),
            ]);
            let rl = parse_codex_headers(&h, codex_now());
            assert_eq!(rl.seven_day, win(37.0, 400000), "{minutes:?}");
            assert_eq!(rl.five_hour, None, "{minutes:?}");
            assert_eq!(rl.status.as_deref(), Some("allowed"));
            // Filing reports no collision, so no debug line is logged.
            let w = |pct, len: Option<f64>, s| UsageWindow {
                used_pct: pct,
                resets_at: at(s),
                length_secs: len,
            };
            let filed = file_usage_windows(
                Some(w(37.0, Some(604800.0), 400000)),
                Some(w(0.0, minutes.map(|_| 0.0), 0)),
            );
            assert_eq!(filed.dropped, None);
        }
        // Placeholders alone are no snapshot at all.
        let h = codex_headers(&[
            ("primary", "0", Some("0"), "0"),
            ("secondary", "0", None, "0"),
        ]);
        assert!(parse_codex_headers(&h, codex_now()).is_empty());
    }

    #[test]
    fn codex_partial_headers_put_the_unlabeled_window_in_the_free_slot() {
        // Labeled weekly first, unlabeled second.
        let h = codex_headers(&[
            ("primary", "37", Some("10080"), "400000"),
            ("secondary", "5", None, "60"),
        ]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.seven_day, win(37.0, 400000));
        assert_eq!(rl.five_hour, win(5.0, 60));

        // Unlabeled first, labeled 5h second.
        let h = codex_headers(&[
            ("primary", "37", None, "400000"),
            ("secondary", "5", Some("300"), "60"),
        ]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.seven_day, win(37.0, 400000));
        assert_eq!(rl.five_hour, win(5.0, 60));
    }

    #[test]
    fn codex_lone_weekly_window_is_filed_as_seven_day() {
        let h = codex_headers(&[("primary", "55", Some("10080"), "86400")]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.five_hour, None);
        assert_eq!(rl.seven_day, win(55.0, 86400));
        assert_eq!(rl.status.as_deref(), Some("allowed"));

        let h = codex_headers(&[("secondary", "100", Some("10080"), "86400")]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.five_hour, None);
        assert_eq!(rl.seven_day, win(100.0, 86400));
        assert_eq!(rl.status.as_deref(), Some("rejected"));
        assert_eq!(rl.reset, at(86400));
    }

    #[test]
    fn codex_windows_of_the_same_length_keep_the_more_constraining() {
        let h = codex_headers(&[
            ("primary", "20", Some("10080"), "1000"),
            ("secondary", "70", Some("10080"), "2000"),
        ]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.five_hour, None);
        assert_eq!(rl.seven_day, win(70.0, 2000));

        let h = codex_headers(&[
            ("primary", "90", Some("300"), "1000"),
            ("secondary", "30", Some("300"), "2000"),
        ]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.five_hour, win(90.0, 1000));
        assert_eq!(rl.seven_day, None);

        // Equal utilization: the later reset is the more constraining.
        let h = codex_headers(&[
            ("primary", "50", Some("300"), "5000"),
            ("secondary", "50", Some("300"), "100"),
        ]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.five_hour, win(50.0, 5000));

        // A full window still rejects whichever slot it shares.
        let h = codex_headers(&[
            ("primary", "100", Some("10080"), "1000"),
            ("secondary", "10", Some("10080"), "2000"),
        ]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.seven_day, win(100.0, 1000));
        assert_eq!(rl.status.as_deref(), Some("rejected"));
        assert_eq!(rl.reset, at(1000));
    }

    #[test]
    fn codex_rejection_reset_is_the_latest_full_window_even_when_dropped() {
        // Both full in one slot: the dropped window's later reset still counts.
        let h = codex_headers(&[
            ("primary", "100", Some("10080"), "1000"),
            ("secondary", "100", Some("2880"), "900000"),
        ]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.status.as_deref(), Some("rejected"));
        assert_eq!(rl.reset, at(900000));
        // Both full in different slots: the later reset.
        let h = codex_headers(&[
            ("primary", "100", Some("300"), "60"),
            ("secondary", "100", Some("10080"), "86400"),
        ]);
        assert_eq!(parse_codex_headers(&h, codex_now()).reset, at(86400));
        // Only the full window's reset counts, not a later non-full one.
        let h = codex_headers(&[
            ("primary", "100", Some("300"), "60"),
            ("secondary", "40", Some("10080"), "86400"),
        ]);
        assert_eq!(parse_codex_headers(&h, codex_now()).reset, at(60));
    }

    #[test]
    fn codex_rejects_when_either_window_is_full_in_any_order() {
        let h = codex_headers(&[
            ("primary", "100", Some("10080"), "86400"),
            ("secondary", "5", Some("300"), "60"),
        ]);
        let rl = parse_codex_headers(&h, codex_now());
        assert_eq!(rl.seven_day, win(100.0, 86400));
        assert_eq!(rl.five_hour, win(5.0, 60));
        assert_eq!(rl.status.as_deref(), Some("rejected"));
        assert_eq!(rl.reset, at(86400));
        assert!(
            parse_codex_headers(&HeaderMap::new(), codex_now())
                .status
                .is_none()
        );
    }

    #[test]
    fn codex_out_of_range_reset_after_seconds_drops_the_reset() {
        for secs in [
            i64::MAX.to_string(),
            i64::MIN.to_string(),
            "9000000000000000".to_string(),
        ] {
            let h = codex_headers(&[
                ("primary", "100", Some("300"), secs.as_str()),
                ("secondary", "40", Some("10080"), "86400"),
            ]);
            let rl = parse_codex_headers(&h, codex_now());
            assert_eq!(
                rl.five_hour,
                Some(WindowStatus {
                    utilization: 1.0,
                    reset: None
                }),
                "{secs}"
            );
            assert_eq!(rl.seven_day, win(40.0, 86400), "{secs}");
            assert_eq!(rl.status.as_deref(), Some("rejected"));
            assert_eq!(rl.reset, None, "{secs}");
        }
    }

    #[test]
    fn codex_reset_more_than_366_days_away_is_no_reset() {
        let most = 366 * 86400;
        for (secs, reset) in [
            (most, at(most)),
            (-most, at(-most)),
            (most + 1, None),
            (-most - 1, None),
            (1_800_000_000_000, None),
        ] {
            let rl = parse_codex_headers(
                &codex_headers(&[("primary", "100", Some("300"), &secs.to_string())]),
                codex_now(),
            );
            let five = rl.five_hour.unwrap();
            assert_eq!((five.utilization, five.reset), (1.0, reset), "{secs}");
            assert_eq!(rl.reset, reset, "{secs}");
        }
    }

    #[test]
    fn unified_reset_outside_1970_to_9999_is_no_reset() {
        let last = Utc.with_ymd_and_hms(9999, 12, 31, 23, 59, 59).unwrap();
        for (reset, want) in [
            ("0", Some(DateTime::UNIX_EPOCH)),
            ("253402300799", Some(last)),
            ("9999-12-31T23:59:59Z", Some(last)),
            ("-1", None),
            ("253402300800", None),
            ("1800000000000", None),
            ("1969-12-31T23:59:59Z", None),
            ("9999-12-31T23:59:59-00:01", None),
        ] {
            let rl = parse_unified_headers(&unified(&[
                ("anthropic-ratelimit-unified-status", "allowed"),
                ("anthropic-ratelimit-unified-reset", reset),
                ("anthropic-ratelimit-unified-5h-utilization", "0.5"),
                ("anthropic-ratelimit-unified-5h-reset", reset),
            ]));
            assert_eq!(rl.reset, want, "{reset}");
            let five = rl.five_hour.unwrap();
            assert_eq!((five.utilization, five.reset), (0.5, want), "{reset}");
        }
    }

    fn codex_lock_until(windows: &[(&str, &str, Option<&str>, &str)]) -> Option<DateTime<Utc>> {
        let t0 = codex_now();
        let clock = pill_router_core::ManualClock::new(t0);
        let router = ModelPoolRouter::new(std::sync::Arc::new(clock));
        let acct = AccountConfig {
            id: "cx".into(),
            provider: SubscriptionProvider::Codex,
            label: String::new(),
            enabled: true,
            http_oauth_enabled: true,
            plan_tier: String::new(),
            priority: 0,
            weight: 1,
        };
        let rl = parse_codex_headers(&codex_headers(windows), t0);
        let out = RateLimitApplier::new().apply_detailed(&router, &acct, &rl, t0);
        assert!(out.scoped_rejection.is_none());
        out.account_lock.map(|l| l.until)
    }

    #[test]
    fn a_reset_in_the_headers_replaces_the_routers_guess() {
        let t0 = codex_now();
        let router =
            ModelPoolRouter::new(std::sync::Arc::new(pill_router_core::ManualClock::new(t0)));
        let acct = AccountConfig {
            id: "cx".into(),
            provider: SubscriptionProvider::Codex,
            label: String::new(),
            enabled: true,
            http_oauth_enabled: true,
            plan_tier: String::new(),
            priority: 0,
            weight: 1,
        };
        let key = BucketKey::new(BucketKind::FiveHour);
        let mut b = QuotaBucket::new(key.clone(), 100.0, at(3600));
        b.reset_guessed = true;
        let mut q = AccountQuota::new("cx", SubscriptionProvider::Codex, t0);
        q.upsert_bucket(b);
        router.quotas().upsert(q);
        let applier = RateLimitApplier::new();
        let apply = |reset: Option<DateTime<Utc>>, sent_at| {
            let rl = UnifiedRateLimit {
                five_hour: Some(WindowStatus {
                    utilization: 0.5,
                    reset,
                }),
                ..Default::default()
            };
            assert!(applier.apply_detailed(&router, &acct, &rl, sent_at).applied);
            let b = router.quotas().get("cx").unwrap().bucket(&key).cloned();
            b.map(|b| (b.used_pct, b.resets_at, b.reset_guessed))
        };
        // Headers without a reset leave the guess in place, still a guess.
        assert_eq!(apply(None, t0), Some((50.0, at(3600), true)));
        assert_eq!(apply(at(600), t0), Some((50.0, at(600), false)));
    }

    #[test]
    fn codex_rejection_locks_until_the_full_windows_reset_in_any_order() {
        // Swapped order, weekly full: the weekly reset.
        assert_eq!(
            codex_lock_until(&[
                ("primary", "100", Some("10080"), "86400"),
                ("secondary", "5", Some("300"), "60"),
            ]),
            at(86400)
        );
        // Swapped order, 5h full: the 5h reset.
        assert_eq!(
            codex_lock_until(&[
                ("primary", "30", Some("10080"), "86400"),
                ("secondary", "100", Some("300"), "60"),
            ]),
            at(60)
        );
        // Usual order, weekly full while the 5h is not: the weekly reset,
        // not the 5h one.
        assert_eq!(
            codex_lock_until(&[
                ("primary", "40", Some("300"), "60"),
                ("secondary", "100", Some("10080"), "86400"),
            ]),
            at(86400)
        );
        // Usual order, 5h full: the 5h reset.
        assert_eq!(
            codex_lock_until(&[
                ("primary", "100", Some("300"), "60"),
                ("secondary", "40", Some("10080"), "86400"),
            ]),
            at(60)
        );
        // Live shape with the weekly full: the lock is not installed expired.
        assert_eq!(
            codex_lock_until(&[
                ("primary", "100", Some("10080"), "400000"),
                ("secondary", "0", Some("0"), "0"),
            ]),
            at(400000)
        );
    }
}
