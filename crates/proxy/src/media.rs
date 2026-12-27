//! Media-aware routing: which targets can take a request's media.
//!
//! A target serves a request only when the request's media kinds (see
//! [`crate::dialect::scan_media`]) are all in its effective set for this
//! request: what it is verified to take ([`pill_router_core::modality::verified`],
//! deny by default) and what can reach it intact from the client's wire
//! ([`carriable`]), with nested and opaque parts passthrough-only and file
//! ids pinned to opted-in providers ([`can_carry`]). A target that cannot
//! is skipped (`media_unsupported`)
//! with no lock, breaker, error row or health effect (the target that serves
//! binds the session as usual); when every candidate is skipped so, the
//! client gets a 400: `input_modality_disabled` when a target that could
//! take them is switched off (disabled, or paused by a $0 spend cap), else
//! `unsupported_input_modality`. Never a silent drop.

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use pill_router_core::modality::{PromptCaps, PromptCapsBoard, SubTransport, TargetRef, verified};
use pill_router_core::{AccountConfig, ApiDialect, ModalitySet, RouterConfig};

use crate::canonical::{FileProvider, FileProviderSet};
use crate::dialect::media_wire::{acp_kinds, base64_kinds};
use crate::dialect::{self, MediaSet, MediaShape};
use crate::engine::json_response;

/// Skip reason of a target that cannot take the request's media.
pub const MEDIA_UNSUPPORTED: &str = "media_unsupported";

/// Error `code` of the 400 when no target, switched on or off, can take the
/// request's media.
pub const UNSUPPORTED_INPUT_MODALITY: &str = "unsupported_input_modality";

/// Error `code` of the 400 when no target switched on can take the request's
/// media, now or by waiting, but one that is switched off (disabled, or
/// paused by a $0 spend cap) could.
pub const INPUT_MODALITY_DISABLED: &str = "input_modality_disabled";

/// Error `code` of the 413 for too much inline media (or too large a body).
pub const INPUT_TOO_LARGE: &str = "input_too_large";

/// Most inline media a request may carry: three quarters of the data
/// plane's body limit, `body_limit` (what fits in the body once
/// base64-encoded). Pass [`crate::ProxyState::body_limit`], the limit the
/// data plane enforces, never the live `server.max_body_bytes`: a reload
/// does not change the enforced limit, so neither does this cap.
pub fn inline_max_bytes(body_limit: usize) -> u64 {
    (body_limit as u64).saturating_mul(3) / 4
}

/// How a subscription account is served: HTTP OAuth when allowed, else its
/// ACP harness (as the engine decides).
pub(crate) fn account_transport(a: &AccountConfig) -> SubTransport {
    if crate::oauth::http_oauth_allowed(a).is_ok() {
        SubTransport::HttpOauth
    } else {
        SubTransport::Acp
    }
}

/// Whether target `key` gets a `client`-dialect body verbatim (same-dialect
/// passthrough): an API provider speaking the client's dialect with no
/// request rewrite that re-encodes it (`inline_remote_images`), or an HTTP
/// OAuth account whose wire is the client's (Claude Code: Anthropic
/// Messages; Codex: OpenAI Responses). ACP harnesses never do.
pub(crate) fn passes_through(cfg: &RouterConfig, client: ApiDialect, key: &str) -> bool {
    if let Some(id) = key.strip_prefix("acct:") {
        cfg.account(id).is_some_and(|a| {
            crate::oauth::http_oauth_allowed(a).is_ok()
                && crate::oauth::oauth_dialect(a.provider) == Some(client)
        })
    } else if let Some(id) = key.strip_prefix("api:") {
        cfg.api_provider(id)
            .is_some_and(|p| p.dialect == client && !p.transforms.inline_remote_images)
    } else {
        false
    }
}

/// Whether target `key`'s upstream wire is the client's: the arms of
/// [`passes_through`] without its `inline_remote_images` exclusion (that
/// rewrite rebuilds the body, but on the client's wire, so a same-origin
/// build keeps every field the client sent in `extra`). An API provider
/// speaking `client`'s dialect, or an HTTP OAuth account whose wire is
/// `client`'s; ACP harnesses never are. The rule for tool definitions with
/// no canonical form ([`MediaShape::wire_tools`]), from a Responses, an
/// Anthropic or a chat client (no HTTP OAuth account speaks chat, so only
/// a chat API provider takes a chat client's).
pub(crate) fn same_wire(cfg: &RouterConfig, client: ApiDialect, key: &str) -> bool {
    if let Some(id) = key.strip_prefix("acct:") {
        cfg.account(id).is_some_and(|a| {
            crate::oauth::http_oauth_allowed(a).is_ok()
                && crate::oauth::oauth_dialect(a.provider) == Some(client)
        })
    } else if let Some(id) = key.strip_prefix("api:") {
        cfg.api_provider(id).is_some_and(|p| p.dialect == client)
    } else {
        false
    }
}

/// [`passes_through`] for this request: any target on the client's wire when
/// the body is never rebuilt ([`MediaShape::as_sent`]).
fn gets_as_sent(cfg: &RouterConfig, client: ApiDialect, key: &str, media: &MediaShape) -> bool {
    passes_through(cfg, client, key) || (media.as_sent && same_wire(cfg, client, key))
}

/// The prompt capabilities account `id`'s harness last advertised (none
/// until one initialized, or with no board).
fn caps_of(caps: Option<&PromptCapsBoard>, id: &str) -> Option<PromptCaps> {
    caps.and_then(|b| b.get(id))
}

/// What can reach target `key` intact from a `client`-dialect request, by
/// kind: text and images always; every kind through same-dialect
/// passthrough; else the kinds the target's wire maps from inline bytes
/// (a translation to an API provider's or an HTTP OAuth account's wire),
/// or, for an ACP harness, those its advertised capabilities allow (all
/// while none are known: the prompt-time build decides). `caps` is the
/// router's [`PromptCapsBoard`].
pub fn carriable(
    cfg: &RouterConfig,
    caps: Option<&PromptCapsBoard>,
    client: ApiDialect,
    key: &str,
) -> ModalitySet {
    if passes_through(cfg, client, key) {
        return pill_router_core::Modality::ALL.into_iter().collect();
    }
    let wire = if let Some(id) = key.strip_prefix("acct:") {
        match cfg.account(id) {
            Some(a) => match account_transport(a) {
                SubTransport::HttpOauth => {
                    crate::oauth::oauth_dialect(a.provider).map_or(ModalitySet::EMPTY, base64_kinds)
                }
                SubTransport::Acp => acp_kinds(caps_of(caps, id)),
            },
            None => ModalitySet::EMPTY,
        }
    } else if let Some(id) = key.strip_prefix("api:") {
        cfg.api_provider(id)
            .map_or(ModalitySet::EMPTY, |p| base64_kinds(p.dialect))
    } else {
        ModalitySet::EMPTY
    };
    ModalitySet::LEGACY.union(wire)
}

/// The route target `key` names, for the verified lookup.
pub(crate) fn target_ref<'k>(cfg: &RouterConfig, key: &'k str) -> Option<TargetRef<'k>> {
    if let Some(id) = key.strip_prefix("acct:") {
        cfg.account(id)
            .map(|a| TargetRef::Subscription(a.provider, account_transport(a)))
    } else {
        key.strip_prefix("api:").map(TargetRef::Api)
    }
}

/// What target `key` can take on this request for canonical `model`:
/// verified ∩ carriable. An unknown target keeps the legacy pair.
pub fn effective(
    cfg: &RouterConfig,
    caps: Option<&PromptCapsBoard>,
    model: &str,
    client: ApiDialect,
    key: &str,
) -> ModalitySet {
    let v = target_ref(cfg, key).map_or(ModalitySet::LEGACY, |t| verified(cfg, t, model).set);
    v.intersect(carriable(cfg, caps, client, key))
}

/// [`effective`] for this request: everything verified when the target
/// [`gets_as_sent`].
fn effective_for(
    cfg: &RouterConfig,
    caps: Option<&PromptCapsBoard>,
    model: &str,
    client: ApiDialect,
    key: &str,
    media: &MediaShape,
) -> ModalitySet {
    if gets_as_sent(cfg, client, key, media) {
        target_ref(cfg, key).map_or(ModalitySet::LEGACY, |t| verified(cfg, t, model).set)
    } else {
        effective(cfg, caps, model, client, key)
    }
}

/// Whether target `key` may get a request holding file ids of `file_ids`
/// (ruling W2-R4): only an API provider that opted in (`file_ids = true`)
/// and whose dialect family issued every id. Subscriptions never.
pub fn file_ids_ok(cfg: &RouterConfig, key: &str, file_ids: FileProviderSet) -> bool {
    if file_ids.is_empty() {
        return true;
    }
    key.strip_prefix("api:")
        .and_then(|id| cfg.api_provider(id))
        .is_some_and(|p| p.file_ids && file_ids.only(FileProvider::of_dialect(p.dialect)))
}

/// Whether target `key` keeps the request's Responses-only fields
/// ([`MediaShape::responses_only`]): its stored prompt
/// ([`MediaShape::template`]) and its conversation state
/// ([`MediaShape::state`], `previous_response_id` / `conversation`). Only
/// an API provider on the Responses wire does (it gets the fields as
/// sent). A `pmpt_` id belongs to the Platform project that made it, so a
/// subscription never does (like file ids, ruling W2-R4; Codex HTTP OAuth
/// relays its 400 with no failover). Neither does it keep state: the
/// router sends Codex `store: false` (Codex takes nothing else), so no
/// response or conversation is ever stored there to point at. No other
/// wire has a form for either field. Every such target is skipped rather
/// than sent the request without them.
pub fn responses_only_ok(cfg: &RouterConfig, key: &str, media: &MediaShape) -> bool {
    !media.responses_only()
        || key
            .strip_prefix("api:")
            .and_then(|id| cfg.api_provider(id))
            .is_some_and(|p| p.dialect == ApiDialect::OpenaiResponses)
}

/// Whether target `key` can take a `client`-dialect request holding
/// reasoning pinned by `id` ([`MediaShape::reasoning_ids`]).
///
/// - A Responses reasoning item by `id`: every target but one on the
///   OpenAI Responses wire that would send the item on without the
///   reasoning it points at. That is a Responses API provider whose
///   rewrite rebuilds the body (`inline_remote_images`, not
///   [`passes_through`]: the parse keeps only the reasoning's text, which
///   the Responses build drops as unsigned thinking, so the upstream gets
///   the turn without its reasoning), and a Codex HTTP OAuth account (it
///   passes the body through, but the router sends it `store: false`, so
///   nothing is stored there for the `id` to point at). A passthrough
///   Responses API provider gets the item verbatim; any other wire (an
///   Anthropic or Gemini API, Claude Code HTTP OAuth, chat, an ACP
///   harness) gets it parsed to thinking, its signature restored by its
///   text, else dropped as unsigned reasoning, as any foreign reasoning.
/// - An Anthropic client's non-empty `redacted_thinking`: every target but
///   an Anthropic API provider that rebuilds the body
///   (`inline_remote_images`, not [`passes_through`]): the parse has no
///   form for it, so a same-family rebuild would send the turn on without
///   reasoning the upstream needs. Claude Code HTTP OAuth and a
///   passthrough Anthropic API provider get it verbatim; every other
///   family (an ACP harness too) drops it as any foreign reasoning, the
///   family-bound rule.
/// - A chat client's signed or encrypted reasoning
///   ([`crate::dialect::has_pinned_chat_reasoning`]): the same rule on the
///   chat wire. Every target but a chat API provider that rebuilds the
///   body (`inline_remote_images`, not [`passes_through`]): the chat
///   rebuild drops all thinking, so the upstream would get the turn
///   without the reasoning it needs. A passthrough chat API provider gets
///   it verbatim; every other family (Codex HTTP OAuth and a rebuilding
///   Responses provider included: a translation, for this client) drops it
///   as any foreign reasoning.
///
/// Plan time ([`can_carry`]) and attempt time (the engine's safety net)
/// both read this one rule; the Claude Code terse-429 harness fallback
/// ([`harness_can_take`]) does not need it.
pub(crate) fn reasoning_ids_ok(
    cfg: &RouterConfig,
    client: ApiDialect,
    key: &str,
    media: &MediaShape,
) -> bool {
    if !media.reasoning_ids {
        return true;
    }
    if matches!(
        client,
        ApiDialect::AnthropicMessages | ApiDialect::OpenaiChat
    ) {
        return !key
            .strip_prefix("api:")
            .and_then(|id| cfg.api_provider(id))
            .is_some_and(|p| p.dialect == client && !passes_through(cfg, client, key));
    }
    let responses = ApiDialect::OpenaiResponses;
    if let Some(id) = key.strip_prefix("acct:") {
        !cfg.account(id).is_some_and(|a| {
            account_transport(a) == SubTransport::HttpOauth
                && crate::oauth::oauth_dialect(a.provider) == Some(responses)
        })
    } else if let Some(id) = key.strip_prefix("api:") {
        !cfg.api_provider(id)
            .is_some_and(|p| p.dialect == responses && !gets_as_sent(cfg, client, key, media))
    } else {
        true
    }
}

/// Whether target `key` can take every media part of `media`: its kinds
/// are all in [`effective`]; nested or opaque parts only through
/// same-dialect passthrough (ruling W2-R2), which a compaction gets from any
/// target on its wire ([`MediaShape::as_sent`]); file ids only per
/// [`file_ids_ok`]; a stored prompt or conversation state only per
/// [`responses_only_ok`]; reasoning pinned by `id` (a Responses item by
/// `id`, an Anthropic `redacted_thinking`, or a chat client's signed or
/// encrypted reasoning) only per [`reasoning_ids_ok`]; tool definitions
/// with no canonical form ([`MediaShape::wire_tools`]) only on the
/// client's wire ([`same_wire`]). Plan-time skips, `may_serve`, the
/// `Retry-After` logic, the 400 and the capabilities all read this one
/// rule.
pub fn can_carry(
    cfg: &RouterConfig,
    caps: Option<&PromptCapsBoard>,
    model: &str,
    client: ApiDialect,
    key: &str,
    media: &MediaShape,
) -> bool {
    if media.is_empty() {
        return true;
    }
    media
        .kinds
        .media()
        .is_subset_of(effective_for(cfg, caps, model, client, key, media))
        && (!media.passthrough_only() || gets_as_sent(cfg, client, key, media))
        && file_ids_ok(cfg, key, media.file_ids)
        && responses_only_ok(cfg, key, media)
        && reasoning_ids_ok(cfg, client, key, media)
        && (!media.wire_tools || same_wire(cfg, client, key))
}

/// Whether an HTTP OAuth account's ACP harness could take the request's
/// media (the Claude Code terse-429 fallback): no file ids, no
/// passthrough-only part, no tool definition with no canonical
/// form ([`MediaShape::wire_tools`]), and every kind verified for the harness
/// transport and allowed by the capabilities it advertised (unknown caps:
/// none beyond text and images). Reasoning pinned by `id` (a Responses
/// item by `id`, an Anthropic `redacted_thinking`, or a chat client's
/// signed or encrypted reasoning, [`MediaShape::reasoning_ids`]) never
/// stops it: the harness gets it as thinking, or drops it (a
/// `redacted_thinking`, a chat payload), like any translation.
pub(crate) fn harness_can_take(
    cfg: &RouterConfig,
    caps: Option<&PromptCapsBoard>,
    model: &str,
    acct: &AccountConfig,
    media: &MediaShape,
) -> bool {
    if media.is_empty() {
        return true;
    }
    let v = verified(
        cfg,
        TargetRef::Subscription(acct.provider, SubTransport::Acp),
        model,
    )
    .set;
    let wire = ModalitySet::LEGACY
        .union(caps_of(caps, &acct.id).map_or(ModalitySet::EMPTY, |c| c.prompt_media()));
    media.file_ids.is_empty()
        && !media.responses_only()
        && !media.passthrough_only()
        && !media.wire_tools
        && media.kinds.media().is_subset_of(v.intersect(wire))
}

/// The media kind the 400 names, of those [`uncarried`] found: a non-image
/// kind first (an image is rarely what a route lacks), else the first.
fn named_kind(missing: MediaSet) -> &'static str {
    missing
        .non_image()
        .iter()
        .chain(missing.media().iter())
        .next()
        .map_or("media", |m| m.as_str())
}

/// What the 400 calls input items with no canonical form
/// ([`MediaShape::wire_items`]) from a Responses client.
pub(crate) const WIRE_ITEMS_NOUN: &str = "Responses-only input items";

/// What the 400 calls tool definitions with no canonical form
/// ([`MediaShape::wire_tools`]) from a Responses client.
pub(crate) const WIRE_TOOLS_NOUN: &str = "Responses-only tools";

/// What the 400 calls both ([`MediaShape::wire_items`] and
/// [`MediaShape::wire_tools`]) from a Responses client.
pub(crate) const WIRE_ITEMS_AND_TOOLS_NOUN: &str = "Responses-only input items and tools";

/// What the 400 calls tool definitions with no canonical form
/// ([`MediaShape::wire_tools`]) from an Anthropic client.
pub(crate) const ANTHROPIC_WIRE_TOOLS_NOUN: &str = "Anthropic-only tools";

/// What the 400 calls both ([`MediaShape::wire_items`] and
/// [`MediaShape::wire_tools`]) from an Anthropic client.
pub(crate) const ANTHROPIC_WIRE_ITEMS_AND_TOOLS_NOUN: &str =
    "Anthropic-only content parts and tools";

/// What the 400 calls tool definitions with no canonical form
/// ([`MediaShape::wire_tools`]) from a chat client.
pub(crate) const CHAT_WIRE_TOOLS_NOUN: &str = "Chat-only tools";

/// What the 400 calls both ([`MediaShape::wire_items`] and
/// [`MediaShape::wire_tools`]) from a chat client.
pub(crate) const CHAT_WIRE_ITEMS_AND_TOOLS_NOUN: &str = "Chat-only content parts and tools";

/// What the 400 calls content parts with no canonical form
/// ([`MediaShape::wire_items`]) from a chat client.
pub(crate) const CHAT_WIRE_ITEMS_NOUN: &str = "Chat-only content parts";

/// What the 400 calls content blocks with no canonical form
/// ([`MediaShape::wire_items`]) from an Anthropic client.
pub(crate) const ANTHROPIC_WIRE_ITEMS_NOUN: &str = "Anthropic-only content parts";

/// What the 400 calls a `client`-dialect request's content with no
/// canonical form ([`MediaShape::wire_items`]): the noun follows the
/// client's wire. Gemini clients set no such mark.
pub(crate) fn wire_items_noun(client: ApiDialect) -> &'static str {
    match client {
        ApiDialect::OpenaiChat => CHAT_WIRE_ITEMS_NOUN,
        ApiDialect::AnthropicMessages => ANTHROPIC_WIRE_ITEMS_NOUN,
        ApiDialect::OpenaiResponses | ApiDialect::GeminiNative => WIRE_ITEMS_NOUN,
    }
}

/// What the 400 calls a `client`-dialect request's tool definitions with
/// no canonical form ([`MediaShape::wire_tools`]): the noun follows the
/// client's wire. Gemini native is no client wire: it sets no mark.
pub(crate) fn wire_tools_noun(client: ApiDialect) -> &'static str {
    match client {
        ApiDialect::AnthropicMessages => ANTHROPIC_WIRE_TOOLS_NOUN,
        ApiDialect::OpenaiChat => CHAT_WIRE_TOOLS_NOUN,
        ApiDialect::OpenaiResponses | ApiDialect::GeminiNative => WIRE_TOOLS_NOUN,
    }
}

/// What the 400 calls both of a `client`-dialect request's marks
/// ([`MediaShape::wire_items`] and [`MediaShape::wire_tools`]), as
/// [`wire_tools_noun`].
pub(crate) fn wire_items_and_tools_noun(client: ApiDialect) -> &'static str {
    match client {
        ApiDialect::AnthropicMessages => ANTHROPIC_WIRE_ITEMS_AND_TOOLS_NOUN,
        ApiDialect::OpenaiChat => CHAT_WIRE_ITEMS_AND_TOOLS_NOUN,
        ApiDialect::OpenaiResponses | ApiDialect::GeminiNative => WIRE_ITEMS_AND_TOOLS_NOUN,
    }
}

/// Whether some target of `keys` refuses the request's reasoning pinned
/// by `id` (a Responses item by `id`, an Anthropic `redacted_thinking`,
/// or a chat client's signed or encrypted reasoning:
/// [`MediaShape::reasoning_ids`], per
/// [`reasoning_ids_ok`]): only
/// then do the 400 and the 503 name it as the conversation state it points
/// at. Where every target takes it, it is not what stops the request.
pub(crate) fn reasoning_ids_refused(
    cfg: &RouterConfig,
    client: ApiDialect,
    keys: impl IntoIterator<Item = impl AsRef<str>>,
    media: &MediaShape,
) -> bool {
    media.reasoning_ids
        && keys
            .into_iter()
            .any(|k| !reasoning_ids_ok(cfg, client, k.as_ref(), media))
}

/// What the media 400s say is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Uncarried {
    /// No target takes these kinds (see [`uncarried`]).
    Kinds(MediaSet),
    /// The kinds are taken, but no target may get the request's file ids.
    FileRefs,
    /// The kinds are taken, but no target passes the request's content with
    /// no canonical form through ([`MediaShape::wire_items`]), named by the
    /// client's wire ([`wire_items_noun`]).
    WireItems(&'static str),
    /// The kinds are taken, but no target on the client's wire would get
    /// the request's tool definitions with no canonical form
    /// ([`MediaShape::wire_tools`]), named by the client's wire
    /// ([`wire_tools_noun`]).
    WireTools(&'static str),
    /// [`Self::WireItems`] and [`Self::WireTools`] both, named by the
    /// client's wire ([`wire_items_and_tools_noun`]).
    WireItemsAndTools(&'static str),
    /// No target keeps the stored prompt and/or conversation state
    /// ([`responses_only_ok`]; named by
    /// [`MediaShape::responses_only_noun`]), or the request has no media
    /// kind besides them.
    ResponsesOnly(&'static str),
}

impl Uncarried {
    pub(crate) fn describe(&self) -> String {
        match self {
            Uncarried::Kinds(k) => format!("{} input", k.names().join(", ")),
            Uncarried::FileRefs => "file references".into(),
            Uncarried::WireItems(noun)
            | Uncarried::WireTools(noun)
            | Uncarried::WireItemsAndTools(noun) => (*noun).into(),
            Uncarried::ResponsesOnly(what) => (*what).into(),
        }
    }

    /// What the client is told: [`Self::describe`], but of several media
    /// kinds only one ([`named_kind`]).
    fn client_noun(&self) -> String {
        match self {
            Uncarried::Kinds(k) => format!("{} input", named_kind(*k)),
            other => other.describe(),
        }
    }
}

/// The client 400 when no target of the route can take the request's
/// media. Names the model the client asked for and what no target takes
/// ([`Uncarried::client_noun`] of [`uncarried`]), never a target.
pub(crate) fn unsupported_modality_response(
    client: ApiDialect,
    requested: &str,
    missing: Uncarried,
) -> Response {
    let what = missing.client_noun();
    json_response(
        StatusCode::BAD_REQUEST,
        dialect::error_body_with_code(
            client,
            "invalid_request_error",
            UNSUPPORTED_INPUT_MODALITY,
            &format!("model {requested} cannot take {what} on this route"),
        ),
    )
}

/// The client 400 when only a switched-off target of the route could take
/// the request's media: names the same things as
/// [`unsupported_modality_response`] in other words, since some clients read
/// that one's as final for the session. Waiting does not help
/// (`x-should-retry: false`, no `Retry-After`); switching the target on does.
pub(crate) fn modality_disabled_response(
    client: ApiDialect,
    requested: &str,
    missing: Uncarried,
) -> Response {
    let what = missing.client_noun();
    let mut resp = json_response(
        StatusCode::BAD_REQUEST,
        dialect::error_body_with_code(
            client,
            "invalid_request_error",
            INPUT_MODALITY_DISABLED,
            &format!(
                "model {requested} has no target switched on that can take {what}: one that can \
                 is disabled or paused by a $0 spend cap"
            ),
        ),
    );
    resp.headers_mut().insert(
        HeaderName::from_static("x-should-retry"),
        HeaderValue::from_static("false"),
    );
    resp
}

/// What of `media` none of `keys` can take now, for the text of both media
/// 400s (a switched-off target stays in `keys`): the kinds no target takes;
/// when each kind is taken somewhere but no single target takes them all, the
/// kinds some target lacks (each is really missing where it is asked). When
/// some target takes every kind, the request's structure is what no target
/// can take: its file references, else its nested or opaque parts
/// (passthrough only; an image in system content,
/// [`MediaShape::system_images`], too), named by kind, else its stored prompt
/// or conversation state (whose keeper is out of service). A stored prompt or
/// conversation state no target keeps ([`responses_only_ok`]; reasoning
/// pinned by `id`, a Responses item by `id`, an Anthropic `redacted_thinking`
/// or chat signed reasoning, counts as conversation state when some target
/// refuses it, [`reasoning_ids_refused`]) is named before any kind, and so
/// are they with no media kind at all. Content with no canonical form
/// ([`MediaShape::wire_items`]) is named where an opaque part is, by the
/// client's wire ([`wire_items_noun`]), and so are tool definitions with none
/// ([`MediaShape::wire_tools`]) when no target that takes every kind is on
/// the client's wire ([`same_wire`]), both together as one noun. Tool
/// definitions with none are also named when their taker on the client's wire
/// is out of service (disabled, paused by a $0 cap, refusing the model) where
/// the kinds would otherwise be named, and when the request has no media kind
/// and no target takes every kind: never an empty kind list.
pub(crate) fn uncarried(
    cfg: &RouterConfig,
    caps: Option<&PromptCapsBoard>,
    model: &str,
    client: ApiDialect,
    keys: impl IntoIterator<Item = impl AsRef<str>>,
    media: &MediaShape,
) -> Uncarried {
    let keys: Vec<_> = keys.into_iter().collect();
    // Reasoning pinned by `id` (a Responses item by `id`, an Anthropic
    // `redacted_thinking`, or chat signed reasoning) is named as the
    // conversation state it points at only when some target refuses it
    // ([`reasoning_ids_ok`]); else it is not what the route cannot take.
    let named = MediaShape {
        state: media.state || reasoning_ids_refused(cfg, client, &keys, media),
        ..*media
    };
    let keeps =
        |k: &str| responses_only_ok(cfg, k, media) && reasoning_ids_ok(cfg, client, k, media);
    let responses_only = named.responses_only_noun().map(Uncarried::ResponsesOnly);
    if let Some(r) = responses_only
        && !keys.iter().any(|k| keeps(k.as_ref()))
    {
        return r;
    }
    let need = media.kinds.media();
    // Responses-only fields with no media kind: they are all no target
    // can take (a Responses API provider that keeps them may be disabled
    // or paused), never an empty kind list.
    if let Some(r) = responses_only
        && need.is_empty()
    {
        return r;
    }
    let mut taken = ModalitySet::EMPTY;
    let mut lacked = ModalitySet::EMPTY;
    let mut all_kinds = false;
    let mut pinned = false;
    let mut wire_tools_taken = false;
    for k in keys {
        let k = k.as_ref();
        let e = effective_for(cfg, caps, model, client, k, media);
        taken = taken.union(e);
        lacked = lacked.union(need.minus(e));
        if need.is_subset_of(e) && keeps(k) {
            all_kinds = true;
            pinned |= file_ids_ok(cfg, k, media.file_ids);
            wire_tools_taken |= same_wire(cfg, client, k);
        }
    }
    let missing = need.minus(taken);
    if !missing.is_empty() {
        return Uncarried::Kinds(missing);
    }
    if all_kinds {
        if !media.file_ids.is_empty() && !pinned {
            return Uncarried::FileRefs;
        }
        let mut structural = media.nested.non_image();
        if media.system_images {
            structural.insert(pill_router_core::Modality::Image);
        }
        if !structural.is_empty() {
            return Uncarried::Kinds(structural);
        }
        let wire_tools = media.wire_tools && !wire_tools_taken;
        match (media.wire_items, wire_tools) {
            (true, true) => return Uncarried::WireItemsAndTools(wire_items_and_tools_noun(client)),
            (true, false) => return Uncarried::WireItems(wire_items_noun(client)),
            (false, true) => return Uncarried::WireTools(wire_tools_noun(client)),
            (false, false) => {}
        }
        if media.opaque {
            return Uncarried::Kinds(MediaSet::EMPTY.with(pill_router_core::Modality::File));
        }
        // Every kind is taken by a target that would keep the
        // Responses-only fields, yet none could serve: that keeper is out
        // of service (disabled, or paused by a $0 cap; it stays in `keys`)
        // or its rewrite cannot pass a stored-state input item through.
        // The fields are what the route cannot take now, not the kinds
        // (another target takes those).
        if let Some(r) = responses_only {
            return r;
        }
        // Tool definitions with no canonical form whose taker on the
        // client's wire is out of service (disabled, paused by a $0 cap,
        // refusing the model; it stays in `keys`): the tools are what the
        // route cannot take now, never an empty kind list. (Input items
        // with no canonical form were named above.)
        if media.wire_tools {
            return Uncarried::WireTools(wire_tools_noun(client));
        }
        return Uncarried::Kinds(need);
    }
    if media.wire_tools && need.is_empty() {
        return if media.wire_items {
            Uncarried::WireItemsAndTools(wire_items_and_tools_noun(client))
        } else {
            Uncarried::WireTools(wire_tools_noun(client))
        };
    }
    Uncarried::Kinds(if lacked.is_empty() { need } else { lacked })
}

/// The client 413 for a request over the inline media cap (or the body
/// limit): a dialect-shaped JSON error naming the limit in MiB.
pub fn too_large_response(client: ApiDialect, limit_bytes: u64, what: &str) -> Response {
    let kind = match client {
        ApiDialect::AnthropicMessages => "request_too_large",
        _ => "invalid_request_error",
    };
    let mib = limit_bytes as f64 / (1024.0 * 1024.0);
    let shown = if (mib - mib.round()).abs() < 0.05 {
        format!("{}", mib.round() as u64)
    } else {
        format!("{mib:.1}")
    };
    json_response(
        StatusCode::PAYLOAD_TOO_LARGE,
        dialect::error_body_with_code(
            client,
            kind,
            INPUT_TOO_LARGE,
            &format!("{what} exceeds the {shown} MiB limit"),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::Modality;

    const CFG: &str = r#"
[[accounts]]
id = "cc-oauth"
provider = "claude_code"
http_oauth_enabled = true

[[accounts]]
id = "cc-acp"
provider = "claude_code"

[[accounts]]
id = "cx-oauth"
provider = "codex"
http_oauth_enabled = true

[[accounts]]
id = "ag"
provider = "antigravity"

[[api_providers]]
id = "anth"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9"

[[api_providers]]
id = "anth-inline"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9"
transforms = { inline_remote_images = true }

[[api_providers]]
id = "chat"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9"

[[api_providers]]
id = "chat-inline"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9"
transforms = { inline_remote_images = true }

[[api_providers]]
id = "resp"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9"

[[api_providers]]
id = "resp-inline"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9"
transforms = { inline_remote_images = true }

[[api_providers]]
id = "resp-lite"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9"
input_modalities = { "m" = ["text", "image"] }

[[models]]
model = "m"
input_modalities = ["text", "image", "pdf"]
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["anth", "anth-inline", "chat"] }
"#;

    fn set(names: &[Modality]) -> ModalitySet {
        ModalitySet::LEGACY.union(ModalitySet::of(names))
    }

    fn kinds(ms: &[Modality]) -> MediaShape {
        MediaShape::of_kinds(ModalitySet::of(ms))
    }

    #[test]
    fn carriable_is_what_the_target_wire_maps() {
        use Modality::{Audio, File, Pdf, Video};
        let cfg = RouterConfig::parse(CFG).unwrap();
        let a = ApiDialect::AnthropicMessages;
        let all: ModalitySet = Modality::ALL.into_iter().collect();
        // Same-dialect passthrough carries everything.
        assert_eq!(carriable(&cfg, None, a, "api:anth"), all);
        assert_eq!(carriable(&cfg, None, a, "acct:cc-oauth"), all);
        // A translation carries what the target wire's builder maps.
        assert_eq!(
            carriable(&cfg, None, a, "api:anth-inline"),
            set(&[Pdf, File])
        );
        assert_eq!(carriable(&cfg, None, a, "api:chat"), all);
        assert_eq!(
            carriable(&cfg, None, a, "acct:cx-oauth"),
            set(&[Pdf, Audio, File])
        );
        // A harness whose caps are unknown: every kind at plan time.
        assert_eq!(carriable(&cfg, None, a, "acct:cc-acp"), all);
        assert_eq!(carriable(&cfg, None, a, "acct:ag"), all);
        let r = ApiDialect::OpenaiResponses;
        assert_eq!(carriable(&cfg, None, r, "acct:cx-oauth"), all);
        assert_eq!(carriable(&cfg, None, r, "acct:cc-oauth"), set(&[Pdf, File]));
        assert_eq!(carriable(&cfg, None, r, "api:nope"), ModalitySet::LEGACY);
        // Known caps gate a harness: audio needs `audio`, blobs need
        // `embeddedContext`.
        let board = PromptCapsBoard::new();
        board.set(
            "ag",
            PromptCaps {
                image: true,
                audio: true,
                embedded_context: false,
            },
        );
        board.set(
            "cc-acp",
            PromptCaps {
                image: true,
                audio: false,
                embedded_context: true,
            },
        );
        assert_eq!(carriable(&cfg, Some(&board), a, "acct:ag"), set(&[Audio]));
        assert_eq!(
            carriable(&cfg, Some(&board), a, "acct:cc-acp"),
            set(&[Pdf, Video, File])
        );
    }

    #[test]
    fn effective_is_verified_and_carriable() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let a = ApiDialect::AnthropicMessages;
        let pdf = kinds(&[Modality::Pdf]);
        assert!(can_carry(&cfg, None, "m", a, "api:anth", &pdf));
        assert!(can_carry(&cfg, None, "m", a, "acct:cc-oauth", &pdf));
        // W2: a translation now carries the PDF.
        assert!(can_carry(&cfg, None, "m", a, "api:chat", &pdf));
        assert!(can_carry(&cfg, None, "m", a, "api:anth-inline", &pdf));
        // A harness reads its own table only: the route's list adds nothing.
        assert!(!can_carry(&cfg, None, "m", a, "acct:cc-acp", &pdf));
        // Not verified on another route: deny by default.
        assert!(!can_carry(&cfg, None, "other", a, "api:anth", &pdf));
        // Images and text pass everywhere unless the config leaves them out.
        let img = kinds(&[Modality::Image]);
        assert!(can_carry(&cfg, None, "other", a, "acct:ag", &img));
        assert!(can_carry(
            &cfg,
            None,
            "m",
            a,
            "api:chat",
            &MediaShape::default()
        ));
        let audio = kinds(&[Modality::Audio]);
        assert!(!can_carry(&cfg, None, "m", a, "api:anth", &audio));
        assert_eq!(
            uncarried(
                &cfg,
                None,
                "m",
                a,
                ["api:anth", "api:chat"],
                &kinds(&[Modality::Pdf, Modality::Audio])
            ),
            Uncarried::Kinds(ModalitySet::of(&[Modality::Audio]))
        );
    }

    /// A compaction is never rebuilt: a Responses provider that inlines
    /// images takes what a passthrough one does. No other target changes.
    #[test]
    fn a_body_that_goes_as_sent_passes_through_every_target_on_its_wire() {
        let cfg = RouterConfig::parse(&CFG.replace(
            r#"["text", "image", "pdf"]"#,
            r#"["text", "image", "pdf", "video"]"#,
        ))
        .unwrap();
        let r = ApiDialect::OpenaiResponses;
        let video = ModalitySet::of(&[Modality::Video]);
        for media in [
            MediaShape::of_kinds(video),
            MediaShape {
                nested: video,
                ..MediaShape::of_kinds(video)
            },
            MediaShape {
                wire_items: true,
                ..MediaShape::default()
            },
            MediaShape {
                state: true,
                state_items: true,
                ..MediaShape::default()
            },
            MediaShape {
                reasoning_ids: true,
                ..MediaShape::default()
            },
        ] {
            let sent = MediaShape {
                as_sent: true,
                ..media
            };
            let takes = |key: &str, m: &MediaShape| can_carry(&cfg, None, "m", r, key, m);
            assert!(!takes("api:resp-inline", &media), "{media:?}");
            assert!(takes("api:resp-inline", &sent), "{media:?}");
            for key in [
                "api:resp",
                "api:resp-lite",
                "api:chat",
                "api:chat-inline",
                "api:anth",
                "api:anth-inline",
                "acct:cx-oauth",
                "acct:cc-oauth",
                "acct:cc-acp",
                "acct:ag",
                "api:nope",
            ] {
                assert_eq!(takes(key, &sent), takes(key, &media), "{key} {media:?}");
            }
        }
        // It is no media of its own.
        let sent = MediaShape {
            as_sent: true,
            ..MediaShape::default()
        };
        assert!(sent.is_empty() && !sent.passthrough_only());
        // Still only what is verified: this one takes no video.
        let refused = MediaShape {
            as_sent: true,
            ..MediaShape::of_kinds(video)
        };
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:resp-lite"], &refused),
            Uncarried::Kinds(video)
        );
        // What a 400 names is judged by the same rule: this one takes the
        // video, but no file ids.
        let by_id = MediaShape {
            file_ids: FileProviderSet::default().with(FileProvider::Openai),
            ..refused
        };
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:resp-inline"], &by_id),
            Uncarried::FileRefs
        );
    }

    #[test]
    fn a_stored_prompt_is_kept_by_a_responses_api_provider_only() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let r = ApiDialect::OpenaiResponses;
        let t = MediaShape {
            template: true,
            ..MediaShape::default()
        };
        assert!(!t.is_empty());
        assert!(can_carry(&cfg, None, "m", r, "api:resp", &t));
        assert!(responses_only_ok(&cfg, "api:resp-lite", &t));
        // Codex HTTP OAuth speaks Responses, but a subscription never gets
        // a stored prompt (its id belongs to a Platform project).
        for key in [
            "acct:cx-oauth",
            "api:chat",
            "api:anth",
            "api:anth-inline",
            "acct:cc-oauth",
            "acct:cc-acp",
            "acct:ag",
            "api:nope",
        ] {
            assert!(!can_carry(&cfg, None, "m", r, key, &t), "{key}");
            assert!(!responses_only_ok(&cfg, key, &t), "{key}");
        }
        // Without a template every target passes the rule.
        assert!(responses_only_ok(
            &cfg,
            "acct:cx-oauth",
            &MediaShape::default()
        ));
        let cc = cfg.account("cc-oauth").unwrap();
        assert!(!harness_can_take(&cfg, None, "m", cc, &t));
        // No Responses API provider: the 400 names the stored prompt.
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:chat", "acct:cx-oauth"], &t),
            Uncarried::ResponsesOnly("a stored prompt")
        );
        assert_eq!(
            Uncarried::ResponsesOnly("a stored prompt").describe(),
            "a stored prompt"
        );
        // A Responses API provider keeps the template but can never serve
        // now (disabled, or paused by a $0 cap: still in the keys): a
        // template with no media kind names the template, never an empty
        // kind list. So does one whose contents are unknown (opaque).
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:resp", "api:chat"], &t),
            Uncarried::ResponsesOnly("a stored prompt")
        );
        let opaque = MediaShape { opaque: true, ..t };
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:resp"], &opaque),
            Uncarried::ResponsesOnly("a stored prompt")
        );
        // No keys at all (an empty tier): a template is named, and media
        // without one names its kinds.
        let none = std::iter::empty::<&str>;
        assert_eq!(
            uncarried(&cfg, None, "m", r, none(), &t),
            Uncarried::ResponsesOnly("a stored prompt")
        );
        let image = ModalitySet::of(&[Modality::Image]);
        assert_eq!(
            uncarried(&cfg, None, "m", r, none(), &MediaShape::of_kinds(image)),
            Uncarried::Kinds(image)
        );
        // With a Responses provider, the 400 names what it lacks, even
        // where a target that drops the template takes every kind (here
        // the chat provider takes the PDF and would make it "file
        // references").
        let pdf = ModalitySet::of(&[Modality::Pdf]);
        let tp = MediaShape {
            kinds: pdf,
            file_ids: FileProviderSet::default().with(FileProvider::Openai),
            ..t
        };
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:chat", "api:resp-lite"], &tp),
            Uncarried::Kinds(pdf)
        );
        let no_template = MediaShape {
            template: false,
            ..tp
        };
        assert_eq!(
            uncarried(
                &cfg,
                None,
                "m",
                r,
                ["api:chat", "api:resp-lite"],
                &no_template
            ),
            Uncarried::FileRefs
        );
    }

    #[test]
    fn conversation_state_is_kept_by_a_responses_api_provider_only() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let r = ApiDialect::OpenaiResponses;
        let st = MediaShape {
            state: true,
            ..MediaShape::default()
        };
        // State alone engages the media rules (a text-only request).
        assert!(!st.is_empty() && st.responses_only());
        assert!(can_carry(&cfg, None, "m", r, "api:resp", &st));
        assert!(can_carry(&cfg, None, "m", r, "api:resp-lite", &st));
        // Codex HTTP OAuth speaks Responses but stores nothing (the router
        // sends it `store: false`): no subscription, no other wire, no
        // harness keeps conversation state.
        for key in [
            "acct:cx-oauth",
            "api:chat",
            "api:anth",
            "api:anth-inline",
            "acct:cc-oauth",
            "acct:cc-acp",
            "acct:ag",
            "api:nope",
        ] {
            assert!(!can_carry(&cfg, None, "m", r, key, &st), "{key}");
            assert!(!responses_only_ok(&cfg, key, &st), "{key}");
        }
        let cc = cfg.account("cc-oauth").unwrap();
        assert!(!harness_can_take(&cfg, None, "m", cc, &st));
        // The 400 names the state, alone or with a stored prompt, before
        // any kind; and with no media kind even where a Responses provider
        // keeps it (it may be disabled or paused).
        let state = Uncarried::ResponsesOnly("conversation state");
        assert_eq!(st.responses_only_noun(), Some("conversation state"));
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:chat", "acct:cx-oauth"], &st),
            state
        );
        assert_eq!(uncarried(&cfg, None, "m", r, ["api:resp"], &st), state);
        assert_eq!(state.describe(), "conversation state");
        let both = MediaShape {
            template: true,
            ..st
        };
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:chat"], &both),
            Uncarried::ResponsesOnly("a stored prompt and conversation state")
        );
        // With a Responses provider that keeps it, the 400 names the kind
        // it lacks, even where a target that would drop the state takes
        // the PDF.
        let pdf = ModalitySet::of(&[Modality::Pdf]);
        let sp = MediaShape { kinds: pdf, ..st };
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:chat", "api:resp-lite"], &sp),
            Uncarried::Kinds(pdf)
        );
        assert!(!can_carry(&cfg, None, "m", r, "api:chat", &sp));
        assert!(can_carry(&cfg, None, "m", r, "api:resp", &sp));
        // Without state (or a prompt) every target passes the rule.
        assert_eq!(MediaShape::default().responses_only_noun(), None);
        assert!(responses_only_ok(
            &cfg,
            "acct:cx-oauth",
            &MediaShape::default()
        ));
    }

    /// A stored-state input item (`item_reference`, the type-less `{id}`
    /// item, an `image_generation_call` by `id` with no `result`) has no
    /// canonical form: only a Responses API provider in byte passthrough
    /// keeps it. Not one whose rewrite rebuilds the body
    /// (`inline_remote_images`), not Codex HTTP OAuth (it passes the body
    /// through but stores nothing), no translation and no harness.
    #[test]
    fn stored_state_items_reach_a_passthrough_responses_provider_only() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let r = ApiDialect::OpenaiResponses;
        let si = MediaShape {
            state: true,
            state_items: true,
            ..MediaShape::default()
        };
        assert!(!si.is_empty() && si.responses_only() && si.passthrough_only());
        assert!(can_carry(&cfg, None, "m", r, "api:resp", &si));
        assert!(passes_through(&cfg, r, "acct:cx-oauth"));
        for key in [
            "api:resp-inline",
            "acct:cx-oauth",
            "api:chat",
            "api:anth",
            "acct:cc-oauth",
            "acct:cc-acp",
            "acct:ag",
        ] {
            assert!(!can_carry(&cfg, None, "m", r, key, &si), "{key}");
        }
        let cc = cfg.account("cc-oauth").unwrap();
        assert!(!harness_can_take(&cfg, None, "m", cc, &si));
        // The 400 names the state: on a route with no Responses provider,
        // and on one whose only Responses provider rebuilds the body, with
        // or without a PDF another target takes.
        let state = Uncarried::ResponsesOnly("conversation state");
        assert_eq!(uncarried(&cfg, None, "m", r, ["api:chat"], &si), state);
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:resp-inline", "api:chat"], &si),
            state
        );
        let pdf = MediaShape {
            kinds: ModalitySet::of(&[Modality::Pdf]),
            ..si
        };
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:resp-inline", "api:chat"], &pdf),
            state
        );
    }

    /// A reasoning item by `id` (no `encrypted_content`) is not
    /// conversation state: every target takes it (a passthrough Responses
    /// provider verbatim; any other wire, or a harness, as thinking whose
    /// signature is restored by its text) except one on the Responses wire
    /// that would send it on without its stored reasoning: a rebuilding
    /// Responses provider (`inline_remote_images`) and Codex HTTP OAuth
    /// (`store: false`). With no other target, the 400 names conversation
    /// state.
    #[test]
    fn reasoning_by_id_is_refused_by_a_responses_rebuild_and_codex_oauth_only() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let r = ApiDialect::OpenaiResponses;
        let ri = MediaShape {
            reasoning_ids: true,
            ..MediaShape::default()
        };
        assert!(!ri.is_empty() && !ri.responses_only() && !ri.passthrough_only());
        assert_eq!(ri.responses_only_noun(), None);
        for key in [
            "api:resp",
            "api:resp-lite",
            "api:anth",
            "api:anth-inline",
            "api:chat",
            "acct:cc-oauth",
            "acct:cc-acp",
            "acct:ag",
        ] {
            assert!(reasoning_ids_ok(&cfg, r, key, &ri), "{key}");
            assert!(can_carry(&cfg, None, "m", r, key, &ri), "{key}");
        }
        for key in ["api:resp-inline", "acct:cx-oauth"] {
            assert!(!reasoning_ids_ok(&cfg, r, key, &ri), "{key}");
            assert!(!can_carry(&cfg, None, "m", r, key, &ri), "{key}");
        }
        // Without the flag, both take the same request.
        let plain = MediaShape::default();
        for key in ["api:resp-inline", "acct:cx-oauth"] {
            assert!(reasoning_ids_ok(&cfg, r, key, &plain), "{key}");
            assert!(can_carry(&cfg, None, "m", r, key, &plain), "{key}");
        }
        // The terse-429 harness fallback ignores it.
        let cc = cfg.account("cc-oauth").unwrap();
        assert!(harness_can_take(&cfg, None, "m", cc, &ri));
        // With a PDF, the same rule (and the PDF's own).
        let pdf = MediaShape {
            kinds: ModalitySet::of(&[Modality::Pdf]),
            ..ri
        };
        assert!(can_carry(&cfg, None, "m", r, "api:anth", &pdf));
        assert!(can_carry(&cfg, None, "m", r, "api:resp", &pdf));
        assert!(!can_carry(&cfg, None, "m", r, "api:resp-inline", &pdf));
        // Only refusing targets: the 400 names conversation state, with or
        // without a PDF; with a stored prompt too, both.
        let state = Uncarried::ResponsesOnly("conversation state");
        let keys = ["api:resp-inline", "acct:cx-oauth"];
        assert_eq!(uncarried(&cfg, None, "m", r, keys, &ri), state);
        assert_eq!(uncarried(&cfg, None, "m", r, keys, &pdf), state);
        let tp = MediaShape {
            template: true,
            ..ri
        };
        assert_eq!(
            uncarried(&cfg, None, "m", r, keys, &tp),
            Uncarried::ResponsesOnly("a stored prompt and conversation state")
        );
    }

    /// M3: an Anthropic client's non-empty `redacted_thinking` (the same
    /// [`MediaShape::reasoning_ids`] bit) is refused only by an Anthropic
    /// API provider that rebuilds the body (`inline_remote_images`). Claude
    /// Code HTTP OAuth and a passthrough Anthropic provider get it
    /// verbatim; every other target (Codex HTTP OAuth and a rebuilding
    /// Responses provider included: a translation, for this client) drops
    /// it as foreign reasoning. With no other target, the 400 names
    /// conversation state.
    #[test]
    fn redacted_thinking_is_refused_by_an_anthropic_rebuild_only() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let a = ApiDialect::AnthropicMessages;
        let ri = MediaShape {
            reasoning_ids: true,
            ..MediaShape::default()
        };
        for key in [
            "api:anth",
            "api:chat",
            "api:resp",
            "api:resp-inline",
            "acct:cc-oauth",
            "acct:cc-acp",
            "acct:cx-oauth",
            "acct:ag",
        ] {
            assert!(reasoning_ids_ok(&cfg, a, key, &ri), "{key}");
            assert!(can_carry(&cfg, None, "m", a, key, &ri), "{key}");
        }
        assert!(!reasoning_ids_ok(&cfg, a, "api:anth-inline", &ri));
        assert!(!can_carry(&cfg, None, "m", a, "api:anth-inline", &ri));
        assert!(reasoning_ids_ok(
            &cfg,
            a,
            "api:anth-inline",
            &MediaShape::default()
        ));
        assert!(!reasoning_ids_refused(
            &cfg,
            a,
            ["api:anth", "api:anth-inline"],
            &MediaShape::default()
        ));
        assert!(reasoning_ids_refused(
            &cfg,
            a,
            ["api:anth", "api:anth-inline"],
            &ri
        ));
        assert!(!reasoning_ids_refused(
            &cfg,
            a,
            ["api:anth", "api:chat"],
            &ri
        ));
        assert_eq!(
            uncarried(&cfg, None, "m", a, ["api:anth-inline"], &ri),
            Uncarried::ResponsesOnly("conversation state")
        );
    }

    /// Default-deny follow-ups 4 (F7): a chat client's signed or encrypted
    /// reasoning (the same [`MediaShape::reasoning_ids`] bit) is refused
    /// only by a chat API provider that rebuilds the body
    /// (`inline_remote_images`): that rebuild drops all thinking. A
    /// passthrough chat provider gets it verbatim; every other target
    /// (Codex HTTP OAuth and a rebuilding Responses provider included: a
    /// translation, for this client) drops it as foreign reasoning.
    #[test]
    fn chat_pinned_reasoning_is_refused_by_a_chat_rebuild_only() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let c = ApiDialect::OpenaiChat;
        let ri = MediaShape {
            reasoning_ids: true,
            ..MediaShape::default()
        };
        for key in [
            "api:chat",
            "api:anth",
            "api:resp",
            "api:resp-inline",
            "acct:cx-oauth",
            "acct:cc-oauth",
            "acct:cc-acp",
            "acct:ag",
        ] {
            assert!(reasoning_ids_ok(&cfg, c, key, &ri), "{key}");
        }
        assert!(!reasoning_ids_ok(&cfg, c, "api:chat-inline", &ri));
        assert!(reasoning_ids_ok(
            &cfg,
            c,
            "api:chat-inline",
            &MediaShape::default()
        ));
        assert!(reasoning_ids_refused(
            &cfg,
            c,
            ["api:chat", "api:chat-inline"],
            &ri
        ));
        assert!(!reasoning_ids_refused(
            &cfg,
            c,
            ["api:chat", "api:resp-inline", "acct:cx-oauth"],
            &ri
        ));
        assert_eq!(
            uncarried(&cfg, None, "m", c, ["api:chat-inline"], &ri),
            Uncarried::ResponsesOnly("conversation state")
        );
    }

    /// Media with a Responses-only field whose only keeper is out of
    /// service (disabled or paused, still in the keys): another target
    /// takes the media, so the 400 names the field, never the media kind.
    #[test]
    fn a_pinned_field_whose_keeper_is_out_names_the_field_not_the_media() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let r = ApiDialect::OpenaiResponses;
        let pdf = ModalitySet::of(&[Modality::Pdf]);
        for (shape, noun) in [
            (
                MediaShape {
                    kinds: pdf,
                    state: true,
                    ..MediaShape::default()
                },
                "conversation state",
            ),
            (
                MediaShape {
                    kinds: pdf,
                    template: true,
                    ..MediaShape::default()
                },
                "a stored prompt",
            ),
        ] {
            assert_eq!(
                uncarried(
                    &cfg,
                    None,
                    "m",
                    r,
                    ["acct:cc-acp", "api:chat", "api:resp"],
                    &shape
                ),
                Uncarried::ResponsesOnly(noun),
                "{noun}"
            );
            // Without the field, the kind is what is missing.
            let plain = MediaShape::of_kinds(pdf);
            assert_eq!(
                uncarried(
                    &cfg,
                    None,
                    "m",
                    r,
                    ["acct:cc-acp", "api:chat", "api:resp"],
                    &plain
                ),
                Uncarried::Kinds(pdf)
            );
        }
    }

    #[test]
    fn nested_and_opaque_media_are_passthrough_only() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let a = ApiDialect::AnthropicMessages;
        let mut nested = kinds(&[Modality::Pdf]);
        nested.nested = ModalitySet::of(&[Modality::Pdf]);
        assert!(can_carry(&cfg, None, "m", a, "api:anth", &nested));
        assert!(can_carry(&cfg, None, "m", a, "acct:cc-oauth", &nested));
        assert!(!can_carry(&cfg, None, "m", a, "api:chat", &nested));
        assert!(!can_carry(&cfg, None, "m", a, "api:anth-inline", &nested));
        // Nested images keep the W1 behaviour (no passthrough rule).
        let mut img = kinds(&[Modality::Image]);
        img.nested = ModalitySet::of(&[Modality::Image]);
        assert!(can_carry(&cfg, None, "m", a, "api:chat", &img));
        let mut opaque = kinds(&[Modality::File]);
        opaque.opaque = true;
        let cfg_file = RouterConfig::parse(&CFG.replace(
            r#"input_modalities = ["text", "image", "pdf"]"#,
            r#"input_modalities = ["text", "image", "pdf", "file"]"#,
        ))
        .unwrap();
        assert!(can_carry(&cfg_file, None, "m", a, "api:anth", &opaque));
        assert!(!can_carry(&cfg_file, None, "m", a, "api:chat", &opaque));
        // The 400 names the nested kind when every kind is taken somewhere.
        assert_eq!(
            uncarried(&cfg, None, "m", a, ["api:chat"], &nested),
            Uncarried::Kinds(ModalitySet::of(&[Modality::Pdf]))
        );
    }

    /// T4 (R2): a chat `system` / `developer` image and an Anthropic
    /// `system` image reach a same-dialect passthrough target only, and
    /// with none the 400 names `image input`.
    #[test]
    fn chat_and_anthropic_system_images_are_passthrough_only() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let (a, c) = (ApiDialect::AnthropicMessages, ApiDialect::OpenaiChat);
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAE=";
        let chat = crate::dialect::scan_media(
            c,
            &serde_json::json!({"model": "m", "messages": [
                {"role": "system", "content": [{"type": "image_url",
                    "image_url": {"url": format!("data:image/png;base64,{png}")}}]},
                {"role": "user", "content": "q"}]}),
        );
        let anth = crate::dialect::scan_media(
            a,
            &serde_json::json!({"model": "m", "max_tokens": 8, "system": [{"type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": png}}],
                "messages": [{"role": "user", "content": "q"}]}),
        );
        for img in [chat, anth] {
            assert!(img.system_images && img.passthrough_only(), "{img:?}");
            assert_eq!(img.kinds.media(), ModalitySet::of(&[Modality::Image]));
        }
        assert!(can_carry(&cfg, None, "m", c, "api:chat", &chat));
        assert!(!can_carry(&cfg, None, "m", c, "api:anth", &chat));
        assert!(!can_carry(&cfg, None, "m", c, "api:resp", &chat));
        assert!(can_carry(&cfg, None, "m", a, "api:anth", &anth));
        assert!(can_carry(&cfg, None, "m", a, "acct:cc-oauth", &anth));
        assert!(!can_carry(&cfg, None, "m", a, "api:anth-inline", &anth));
        assert!(!can_carry(&cfg, None, "m", a, "api:chat", &anth));
        let cc = cfg.account("cc-oauth").unwrap();
        assert!(!harness_can_take(&cfg, None, "m", cc, &anth));
        let image = Uncarried::Kinds(ModalitySet::of(&[Modality::Image]));
        assert_eq!(uncarried(&cfg, None, "m", c, ["api:anth"], &chat), image);
        assert_eq!(uncarried(&cfg, None, "m", a, ["api:chat"], &anth), image);
        assert_eq!(image.describe(), "image input");
    }

    /// T5 (R3): content with no canonical form is named by the client's
    /// wire: `Responses-only input items`, `Chat-only content parts`,
    /// `Anthropic-only content parts`.
    #[test]
    fn wire_items_are_named_by_the_clients_wire() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let wire = MediaShape {
            wire_items: true,
            ..MediaShape::default()
        };
        for (client, key, noun) in [
            (
                ApiDialect::OpenaiResponses,
                "api:chat",
                "Responses-only input items",
            ),
            (
                ApiDialect::OpenaiChat,
                "api:anth",
                "Chat-only content parts",
            ),
            (
                ApiDialect::AnthropicMessages,
                "api:chat",
                "Anthropic-only content parts",
            ),
        ] {
            assert!(
                !can_carry(&cfg, None, "m", client, key, &wire),
                "{client:?}"
            );
            let got = uncarried(&cfg, None, "m", client, [key], &wire);
            assert_eq!(got, Uncarried::WireItems(noun), "{client:?}");
            assert_eq!(got.describe(), noun);
            assert_eq!(wire_items_noun(client), noun);
        }
        // A same-dialect passthrough target takes them.
        assert!(can_carry(
            &cfg,
            None,
            "m",
            ApiDialect::OpenaiChat,
            "api:chat",
            &wire
        ));
        assert!(can_carry(
            &cfg,
            None,
            "m",
            ApiDialect::AnthropicMessages,
            "api:anth",
            &wire
        ));
    }

    #[test]
    fn responses_system_images_are_passthrough_only() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let r = ApiDialect::OpenaiResponses;
        let img = crate::dialect::scan_media(
            r,
            &serde_json::json!({"model": "m", "input": [
                {"role": "developer", "content": [
                    {"type": "input_image", "image_url": "https://x/a.png"}]},
                {"role": "user", "content": "q"}]}),
        );
        assert_eq!(img.kinds.media(), ModalitySet::of(&[Modality::Image]));
        assert!(img.passthrough_only() && !img.wire_items && !img.opaque);
        assert!(can_carry(&cfg, None, "m", r, "api:resp", &img));
        assert!(can_carry(&cfg, None, "m", r, "acct:cx-oauth", &img));
        assert!(!can_carry(&cfg, None, "m", r, "api:chat", &img));
        assert!(!can_carry(&cfg, None, "m", r, "api:anth", &img));
        assert!(!can_carry(&cfg, None, "m", r, "api:resp-inline", &img));
        let cc = cfg.account("cc-oauth").unwrap();
        assert!(!harness_can_take(&cfg, None, "m", cc, &img));
        // With no passthrough target the 400 names the image.
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:chat", "api:anth"], &img),
            Uncarried::Kinds(ModalitySet::of(&[Modality::Image]))
        );
    }

    #[test]
    fn file_ids_are_pinned_to_opted_in_providers_of_their_family() {
        let cfg = RouterConfig::parse(
            r#"
[[accounts]]
id = "cx-oauth"
provider = "codex"
http_oauth_enabled = true

[[api_providers]]
id = "oai"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9"
file_ids = true

[[api_providers]]
id = "oai-chat"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9"
file_ids = true

[[api_providers]]
id = "oai-plain"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9"

[[api_providers]]
id = "anth"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9"
file_ids = true

[[models]]
model = "m"
input_modalities = ["text", "image", "file", "pdf"]
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex" }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["oai", "oai-chat", "oai-plain", "anth"] }
"#,
        )
        .unwrap();
        let r = ApiDialect::OpenaiResponses;
        let mut ids = kinds(&[Modality::File]);
        ids.file_ids = FileProviderSet::EMPTY.with(FileProvider::Openai);
        // Opt-in and family match, passthrough or translation.
        assert!(can_carry(&cfg, None, "m", r, "api:oai", &ids));
        assert!(can_carry(&cfg, None, "m", r, "api:oai-chat", &ids));
        // Not opted in (even same-dialect passthrough: W1 tightened), the
        // wrong family, or a subscription: never.
        assert!(!can_carry(&cfg, None, "m", r, "api:oai-plain", &ids));
        assert!(!can_carry(&cfg, None, "m", r, "api:anth", &ids));
        assert!(!can_carry(&cfg, None, "m", r, "acct:cx-oauth", &ids));
        // Mixed providers: no target, and the 400 names file references.
        let mut mixed = ids;
        mixed.file_ids = mixed.file_ids.with(FileProvider::Anthropic);
        let keys = [
            "api:oai",
            "api:oai-chat",
            "api:oai-plain",
            "api:anth",
            "acct:cx-oauth",
        ];
        assert!(
            keys.iter()
                .all(|k| !can_carry(&cfg, None, "m", r, k, &mixed))
        );
        assert_eq!(
            uncarried(&cfg, None, "m", r, keys, &mixed),
            Uncarried::FileRefs
        );
        assert!(file_ids_ok(&cfg, "acct:cx-oauth", FileProviderSet::EMPTY));
    }

    #[test]
    fn harness_fallback_takes_only_media_its_caps_and_table_allow() {
        let cfg = RouterConfig::parse(
            r#"
[[accounts]]
id = "cc"
provider = "claude_code"
http_oauth_enabled = true

[subscriptions.claude_code.input_modalities]
"*" = ["image", "pdf"]

[subscriptions.claude_code.acp_input_modalities]
"m" = ["image", "pdf"]

[[models]]
model = "m"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }
"#,
        )
        .unwrap();
        let acct = cfg.account("cc").unwrap();
        let pdf = kinds(&[Modality::Pdf]);
        let board = PromptCapsBoard::new();
        // Unknown caps: no media beyond images.
        assert!(!harness_can_take(&cfg, Some(&board), "m", acct, &pdf));
        assert!(harness_can_take(
            &cfg,
            Some(&board),
            "m",
            acct,
            &kinds(&[Modality::Image])
        ));
        board.set(
            "cc",
            PromptCaps {
                image: true,
                audio: false,
                embedded_context: true,
            },
        );
        assert!(harness_can_take(&cfg, Some(&board), "m", acct, &pdf));
        // Not verified for the harness on another model.
        assert!(!harness_can_take(&cfg, Some(&board), "other", acct, &pdf));
        let mut ids = pdf;
        ids.file_ids = FileProviderSet::EMPTY.with(FileProvider::Anthropic);
        assert!(!harness_can_take(&cfg, Some(&board), "m", acct, &ids));
    }

    #[test]
    fn inline_cap_is_three_quarters_of_the_body_limit() {
        let cfg = RouterConfig::default();
        assert_eq!(
            inline_max_bytes(cfg.server.max_body_bytes),
            48 * 1024 * 1024
        );
        assert_eq!(inline_max_bytes(4096), 3072);
    }

    #[test]
    fn the_400_names_a_kind_some_target_lacks_preferring_non_image() {
        // No route list (text and images for everyone); `anth` verified
        // for PDFs but not images on `m`.
        let cfg = RouterConfig::parse(
            r#"
[[api_providers]]
id = "anth"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9"
input_modalities = { "m" = ["text", "pdf"] }

[[api_providers]]
id = "chat"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9"

[[models]]
model = "m"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["anth", "chat"] }
"#,
        )
        .unwrap();
        let a = ApiDialect::AnthropicMessages;
        let both = kinds(&[Modality::Image, Modality::Pdf]);
        // Each kind is taken somewhere, never both by one target.
        assert!(can_carry(
            &cfg,
            None,
            "m",
            a,
            "api:anth",
            &kinds(&[Modality::Pdf])
        ));
        assert!(can_carry(
            &cfg,
            None,
            "m",
            a,
            "api:chat",
            &kinds(&[Modality::Image])
        ));
        assert!(!can_carry(&cfg, None, "m", a, "api:anth", &both));
        assert!(!can_carry(&cfg, None, "m", a, "api:chat", &both));
        let missing = uncarried(&cfg, None, "m", a, ["api:anth", "api:chat"], &both);
        assert_eq!(
            missing,
            Uncarried::Kinds(ModalitySet::of(&[Modality::Image, Modality::Pdf]))
        );
        assert_eq!(
            named_kind(ModalitySet::of(&[Modality::Image, Modality::Pdf])),
            "pdf"
        );
        // Only images lacking: they are named.
        assert_eq!(named_kind(MediaSet::EMPTY.with(Modality::Image)), "image");
        // A kind nothing takes is named over one that is merely split.
        let audio = kinds(&[Modality::Image, Modality::Pdf, Modality::Audio]);
        assert_eq!(
            uncarried(&cfg, None, "m", a, ["api:anth", "api:chat"], &audio),
            Uncarried::Kinds(ModalitySet::of(&[Modality::Audio]))
        );
    }

    /// Responses tool definitions with no canonical form
    /// ([`MediaShape::wire_tools`]) reach a target only on the client's
    /// wire: a Responses API provider in passthrough or whose rewrite
    /// rebuilds the body (`inline_remote_images`: a same-origin build sends
    /// `tools` and `tool_choice` verbatim), and Codex HTTP OAuth. Never a
    /// translation (chat, Anthropic, Gemini) and never an ACP harness.
    #[test]
    fn wire_tools_reach_a_target_on_the_clients_wire_only() {
        let toml = format!(
            "{CFG}\n[[api_providers]]\nid = \"gem\"\ndialect = \"gemini_native\"\nbase_url = \"http://127.0.0.1:9\"\n"
        );
        let cfg = RouterConfig::parse(&toml).unwrap();
        let r = ApiDialect::OpenaiResponses;
        let wt = MediaShape {
            wire_tools: true,
            ..MediaShape::default()
        };
        assert!(!wt.is_empty() && !wt.passthrough_only() && !wt.responses_only());
        for key in ["api:resp", "api:resp-inline", "acct:cx-oauth"] {
            assert!(same_wire(&cfg, r, key), "{key}");
            assert!(can_carry(&cfg, None, "m", r, key, &wt), "{key}");
        }
        assert!(!passes_through(&cfg, r, "api:resp-inline"));
        for key in [
            "api:chat",
            "api:anth",
            "api:anth-inline",
            "api:gem",
            "acct:cc-oauth",
            "acct:cc-acp",
            "acct:ag",
            "api:nope",
        ] {
            assert!(!same_wire(&cfg, r, key), "{key}");
            assert!(!can_carry(&cfg, None, "m", r, key, &wt), "{key}");
        }
        // No harness takes them, whatever its account.
        for id in ["cc-oauth", "cc-acp"] {
            let acct = cfg.account(id).unwrap();
            assert!(!harness_can_take(&cfg, None, "m", acct, &wt), "{id}");
        }
        // A Codex account without HTTP OAuth (the default) is served by
        // its harness: off the client's wire, so it never takes them.
        let cx_acp = format!("{toml}\n[[accounts]]\nid = \"cx-acp\"\nprovider = \"codex\"\n");
        let cx_acp = RouterConfig::parse(&cx_acp).unwrap();
        let acct = cx_acp.account("cx-acp").unwrap();
        assert!(crate::oauth::http_oauth_allowed(acct).is_err());
        assert!(!same_wire(&cx_acp, r, "acct:cx-acp"));
        assert!(!can_carry(&cx_acp, None, "m", r, "acct:cx-acp", &wt));
        assert!(!harness_can_take(&cx_acp, None, "m", acct, &wt));
        assert!(can_carry(&cx_acp, None, "m", r, "acct:cx-oauth", &wt));
        // The 400 names them where no target on the client's wire takes
        // every kind, and with input items with no canonical form too, as
        // one noun.
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:chat", "acct:cc-acp"], &wt),
            Uncarried::WireTools(WIRE_TOOLS_NOUN)
        );
        assert_eq!(
            Uncarried::WireTools(WIRE_TOOLS_NOUN).describe(),
            "Responses-only tools"
        );
        // A taker on the client's wire that can never serve (here
        // disabled) still leaves the tools named, never an empty kind list.
        let off = format!(
            "{toml}\n[[api_providers]]\nid = \"resp-off\"\ndialect = \"openai_responses\"\nbase_url = \"http://127.0.0.1:9\"\nenabled = false\n"
        );
        let off = RouterConfig::parse(&off).unwrap();
        assert_eq!(
            uncarried(&off, None, "m", r, ["api:chat", "api:resp-off"], &wt),
            Uncarried::WireTools(WIRE_TOOLS_NOUN)
        );
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:chat", "api:resp"], &wt),
            Uncarried::WireTools(WIRE_TOOLS_NOUN)
        );
        assert_eq!(
            uncarried(&cfg, None, "m", r, Vec::<&str>::new(), &wt),
            Uncarried::WireTools(WIRE_TOOLS_NOUN)
        );
        let both = MediaShape {
            wire_items: true,
            ..wt
        };
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:chat", "api:resp-inline"], &both),
            Uncarried::WireItems(WIRE_ITEMS_NOUN)
        );
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:chat", "api:anth"], &both),
            Uncarried::WireItemsAndTools(WIRE_ITEMS_AND_TOOLS_NOUN)
        );
        assert_eq!(
            Uncarried::WireItemsAndTools(WIRE_ITEMS_AND_TOOLS_NOUN).describe(),
            "Responses-only input items and tools"
        );
        // A kind no target takes is named first.
        let video = MediaShape {
            kinds: ModalitySet::of(&[Modality::Video]),
            ..wt
        };
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:chat"], &video),
            Uncarried::Kinds(ModalitySet::of(&[Modality::Video]))
        );
    }

    /// T6: Anthropic tool definitions with no canonical form
    /// ([`MediaShape::wire_tools`]: a server tool such as `web_search_*`, a
    /// declared `mcp_servers`) reach a target only on the client's wire:
    /// Claude Code HTTP OAuth and an Anthropic API provider, passthrough or
    /// one that rebuilds the body (`inline_remote_images`). Never a
    /// translation and never an ACP harness, Claude Code's included. The
    /// 400 names them by the client's wire; the Responses nouns are
    /// unchanged.
    #[test]
    fn anthropic_wire_tools_reach_a_target_on_the_clients_wire_only() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let a = ApiDialect::AnthropicMessages;
        let wt = MediaShape {
            wire_tools: true,
            ..MediaShape::default()
        };
        for key in ["api:anth", "api:anth-inline", "acct:cc-oauth"] {
            assert!(same_wire(&cfg, a, key), "{key}");
            assert!(can_carry(&cfg, None, "m", a, key, &wt), "{key}");
        }
        assert!(!passes_through(&cfg, a, "api:anth-inline"));
        for key in [
            "api:chat",
            "api:resp",
            "api:resp-inline",
            "acct:cx-oauth",
            "acct:cc-acp",
            "acct:ag",
        ] {
            assert!(!same_wire(&cfg, a, key), "{key}");
            assert!(!can_carry(&cfg, None, "m", a, key, &wt), "{key}");
        }
        for id in ["cc-oauth", "cc-acp"] {
            let acct = cfg.account(id).unwrap();
            assert!(!harness_can_take(&cfg, None, "m", acct, &wt), "{id}");
        }
        assert_eq!(
            uncarried(&cfg, None, "m", a, ["api:chat", "acct:cc-acp"], &wt),
            Uncarried::WireTools(ANTHROPIC_WIRE_TOOLS_NOUN)
        );
        assert_eq!(
            uncarried(&cfg, None, "m", a, Vec::<&str>::new(), &wt),
            Uncarried::WireTools(ANTHROPIC_WIRE_TOOLS_NOUN)
        );
        assert_eq!(
            Uncarried::WireTools(ANTHROPIC_WIRE_TOOLS_NOUN).describe(),
            "Anthropic-only tools"
        );
        let both = MediaShape {
            wire_items: true,
            ..wt
        };
        // An Anthropic rebuild takes the tools: only the content is named.
        assert_eq!(
            uncarried(&cfg, None, "m", a, ["api:chat", "api:anth-inline"], &both),
            Uncarried::WireItems(ANTHROPIC_WIRE_ITEMS_NOUN)
        );
        assert_eq!(
            uncarried(&cfg, None, "m", a, ["api:chat", "api:resp"], &both),
            Uncarried::WireItemsAndTools(ANTHROPIC_WIRE_ITEMS_AND_TOOLS_NOUN)
        );
        assert_eq!(
            Uncarried::WireItemsAndTools(ANTHROPIC_WIRE_ITEMS_AND_TOOLS_NOUN).describe(),
            "Anthropic-only content parts and tools"
        );
        // The Responses nouns are unchanged.
        let r = ApiDialect::OpenaiResponses;
        assert_eq!(wire_tools_noun(r), "Responses-only tools");
        assert_eq!(
            wire_items_and_tools_noun(r),
            "Responses-only input items and tools"
        );
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:chat", "api:anth"], &both),
            Uncarried::WireItemsAndTools(WIRE_ITEMS_AND_TOOLS_NOUN)
        );
    }

    /// Chat tool definitions with no canonical form
    /// ([`MediaShape::wire_tools`]: a `custom` tool, `allowed_tools`, the
    /// legacy `functions`, ...) reach a chat API provider only: no HTTP
    /// OAuth account speaks chat, and never a translation or an ACP
    /// harness. The 400 names them by the chat wire.
    #[test]
    fn chat_wire_tools_reach_a_chat_provider_only() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let c = ApiDialect::OpenaiChat;
        let wt = MediaShape {
            wire_tools: true,
            ..MediaShape::default()
        };
        assert!(same_wire(&cfg, c, "api:chat"));
        assert!(can_carry(&cfg, None, "m", c, "api:chat", &wt));
        for key in [
            "api:anth",
            "api:anth-inline",
            "api:resp",
            "api:resp-inline",
            "acct:cc-oauth",
            "acct:cx-oauth",
            "acct:cc-acp",
            "acct:ag",
        ] {
            assert!(!same_wire(&cfg, c, key), "{key}");
            assert!(!can_carry(&cfg, None, "m", c, key, &wt), "{key}");
        }
        assert_eq!(wire_tools_noun(c), "Chat-only tools");
        assert_eq!(
            wire_items_and_tools_noun(c),
            "Chat-only content parts and tools"
        );
        assert_eq!(
            uncarried(&cfg, None, "m", c, ["api:anth", "acct:cc-acp"], &wt),
            Uncarried::WireTools(CHAT_WIRE_TOOLS_NOUN)
        );
        let both = MediaShape {
            wire_items: true,
            ..wt
        };
        assert_eq!(
            uncarried(&cfg, None, "m", c, ["api:anth", "api:resp"], &both),
            Uncarried::WireItemsAndTools(CHAT_WIRE_ITEMS_AND_TOOLS_NOUN)
        );
        assert_eq!(
            Uncarried::WireItemsAndTools(CHAT_WIRE_ITEMS_AND_TOOLS_NOUN).describe(),
            "Chat-only content parts and tools"
        );
    }
}
