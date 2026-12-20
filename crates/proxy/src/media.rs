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
//! client gets a 400 `unsupported_input_modality`. Never a silent drop.

use axum::http::StatusCode;
use axum::response::Response;
use pill_router_core::modality::{PromptCaps, PromptCapsBoard, SubTransport, TargetRef, verified};
use pill_router_core::{AccountConfig, ApiDialect, ModalitySet, RouterConfig};

use crate::canonical::{FileProvider, FileProviderSet};
use crate::dialect::media_wire::{acp_kinds, base64_kinds};
use crate::dialect::{self, MediaSet, MediaShape};
use crate::engine::json_response;

/// Skip reason of a target that cannot take the request's media.
pub const MEDIA_UNSUPPORTED: &str = "media_unsupported";

/// Error `code` of the 400 when no target can take the request's media.
pub const UNSUPPORTED_INPUT_MODALITY: &str = "unsupported_input_modality";

/// Skip reason of a target whose wire would drop the request's Responses
/// `prompt` template, and error `code` of the 400 when no target keeps it.
pub const PROMPT_TEMPLATE_UNSUPPORTED: &str = "prompt_template_unsupported";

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
    keeps_template(cfg, client, key)
        && !key
            .strip_prefix("api:")
            .and_then(|id| cfg.api_provider(id))
            .is_some_and(|p| p.transforms.inline_remote_images)
}

/// Whether target `key`'s wire is the client's own: an API provider of the
/// client's dialect or an HTTP OAuth account whose wire is the client's.
/// Only such a target gets the request's unknown fields (a Responses
/// `prompt` template among them, see [`MediaShape::template`]); a
/// translation or an ACP harness never does.
pub fn keeps_template(cfg: &RouterConfig, client: ApiDialect, key: &str) -> bool {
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

/// Whether target `key` can take every media part of `media`: its kinds
/// are all in [`effective`]; nested or opaque parts only through
/// same-dialect passthrough (ruling W2-R2); file ids only per
/// [`file_ids_ok`]; a prompt template only on the client's own wire
/// ([`keeps_template`]). Plan-time skips, `may_serve`, the `Retry-After`
/// logic, the 400 and the capabilities all read this one rule.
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
        .is_subset_of(effective(cfg, caps, model, client, key))
        && (!media.passthrough_only() || passes_through(cfg, client, key))
        && file_ids_ok(cfg, key, media.file_ids)
        && (!media.template || keeps_template(cfg, client, key))
}

/// Why target `key` cannot take `media` (one that [`can_carry`] refuses),
/// as its skip reason: [`PROMPT_TEMPLATE_UNSUPPORTED`] when its wire would
/// drop the prompt template, else [`MEDIA_UNSUPPORTED`].
pub fn skip_reason(
    cfg: &RouterConfig,
    client: ApiDialect,
    key: &str,
    media: &MediaShape,
) -> &'static str {
    if media.template && !keeps_template(cfg, client, key) {
        PROMPT_TEMPLATE_UNSUPPORTED
    } else {
        MEDIA_UNSUPPORTED
    }
}

/// Whether an HTTP OAuth account's ACP harness could take the request's
/// media (the Claude Code terse-429 fallback): no file ids, no
/// passthrough-only part, no prompt template, and every kind verified for the harness
/// transport and allowed by the capabilities it advertised (unknown caps:
/// none beyond text and images).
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
        && !media.passthrough_only()
        && !media.template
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

/// What the 400 says is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Uncarried {
    /// No target takes these kinds (see [`uncarried`]).
    Kinds(MediaSet),
    /// The kinds are taken, but no target may get the request's file ids.
    FileRefs,
    /// No target's wire keeps the request's Responses `prompt` template.
    PromptTemplate,
}

impl Uncarried {
    pub(crate) fn describe(&self) -> String {
        match self {
            Uncarried::Kinds(k) => format!("{} input", k.names().join(", ")),
            Uncarried::FileRefs => "file references".into(),
            Uncarried::PromptTemplate => "a prompt template".into(),
        }
    }

    /// The 400's error `code`.
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Uncarried::PromptTemplate => PROMPT_TEMPLATE_UNSUPPORTED,
            _ => UNSUPPORTED_INPUT_MODALITY,
        }
    }
}

/// The client 400 when no target of the route can take the request's
/// media. Names the model the client asked for and one media kind
/// ([`named_kind`] of [`uncarried`]), the file references or the prompt
/// template, never a target.
pub(crate) fn unsupported_modality_response(
    client: ApiDialect,
    requested: &str,
    missing: Uncarried,
) -> Response {
    let what = match missing {
        Uncarried::Kinds(k) => format!("{} input", named_kind(k)),
        Uncarried::FileRefs | Uncarried::PromptTemplate => missing.describe(),
    };
    json_response(
        StatusCode::BAD_REQUEST,
        dialect::error_body_with_code(
            client,
            "invalid_request_error",
            missing.code(),
            &format!("model {requested} cannot take {what} on this route"),
        ),
    )
}

/// What of `media` none of `keys` can take, for the 400 text: the prompt
/// template when no target's wire keeps it (or it is all the request
/// holds); else, among the targets that keep it, the kinds no
/// target takes; when each kind is taken somewhere but no single target
/// takes them all, the kinds some target lacks (each is really missing
/// where it is asked). When some target takes every kind, the request's
/// structure is what no target can take: its file references, else its
/// nested or opaque parts (passthrough only), named by kind.
pub(crate) fn uncarried(
    cfg: &RouterConfig,
    caps: Option<&PromptCapsBoard>,
    model: &str,
    client: ApiDialect,
    keys: impl IntoIterator<Item = impl AsRef<str>>,
    media: &MediaShape,
) -> Uncarried {
    let need = media.kinds.media();
    let mut taken = ModalitySet::EMPTY;
    let mut lacked = ModalitySet::EMPTY;
    let mut all_kinds = false;
    let mut pinned = false;
    let mut kept = false;
    for k in keys {
        let k = k.as_ref();
        if media.template && !keeps_template(cfg, client, k) {
            continue;
        }
        kept = true;
        let e = effective(cfg, caps, model, client, k);
        taken = taken.union(e);
        lacked = lacked.union(need.minus(e));
        if need.is_subset_of(e) {
            all_kinds = true;
            pinned |= file_ids_ok(cfg, k, media.file_ids);
        }
    }
    if media.template && (!kept || need.is_empty()) {
        return Uncarried::PromptTemplate;
    }
    let missing = need.minus(taken);
    if !missing.is_empty() {
        return Uncarried::Kinds(missing);
    }
    if all_kinds {
        if !media.file_ids.is_empty() && !pinned {
            return Uncarried::FileRefs;
        }
        let structural = media.nested.non_image();
        if !structural.is_empty() {
            return Uncarried::Kinds(structural);
        }
        if media.opaque {
            return Uncarried::Kinds(MediaSet::EMPTY.with(pill_router_core::Modality::File));
        }
        return Uncarried::Kinds(need);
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

    /// A Responses `prompt` template reaches only a target on the client's
    /// own wire (it travels as an unknown field): a Responses API provider
    /// (a re-encoding one too) or a Codex HTTP OAuth account; never a
    /// translation or an ACP harness. With none left, the 400 names it.
    #[test]
    fn a_prompt_template_reaches_only_the_clients_own_wire() {
        let cfg = RouterConfig::parse(&format!(
            "{CFG}{}",
            r#"
[[api_providers]]
id = "resp"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9"

[[api_providers]]
id = "resp-inline"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9"
transforms = { inline_remote_images = true }
"#
        ))
        .unwrap();
        let r = ApiDialect::OpenaiResponses;
        let template = MediaShape {
            template: true,
            ..MediaShape::default()
        };
        assert!(!template.is_empty() && !template.passthrough_only());
        for key in ["api:resp", "api:resp-inline", "acct:cx-oauth"] {
            assert!(keeps_template(&cfg, r, key), "{key}");
            assert!(can_carry(&cfg, None, "m", r, key, &template), "{key}");
        }
        assert!(!passes_through(&cfg, r, "api:resp-inline"));
        for key in [
            "api:chat",
            "api:anth",
            "acct:cc-oauth",
            "acct:cc-acp",
            "acct:ag",
            "unknown",
        ] {
            assert!(!keeps_template(&cfg, r, key), "{key}");
            assert!(!can_carry(&cfg, None, "m", r, key, &template), "{key}");
            assert_eq!(
                skip_reason(&cfg, r, key, &template),
                PROMPT_TEMPLATE_UNSUPPORTED
            );
        }
        // A media skip on the template's own wire stays a media skip.
        let mut audio = template;
        audio.kinds = ModalitySet::of(&[Modality::Audio]);
        assert!(!can_carry(&cfg, None, "m", r, "api:resp", &audio));
        assert_eq!(skip_reason(&cfg, r, "api:resp", &audio), MEDIA_UNSUPPORTED);
        // No harness fallback ever takes it.
        let cc = cfg.account("cc-oauth").unwrap();
        assert!(!harness_can_take(&cfg, None, "m", cc, &template));
        // The 400: the template when no target keeps it (or it is all the
        // request holds), else what the targets that keep it lack.
        let u = uncarried(&cfg, None, "m", r, ["api:chat", "acct:ag"], &template);
        assert_eq!(u, Uncarried::PromptTemplate);
        assert_eq!(u.code(), PROMPT_TEMPLATE_UNSUPPORTED);
        assert_eq!(u.describe(), "a prompt template");
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:resp"], &template),
            Uncarried::PromptTemplate
        );
        assert_eq!(
            uncarried(&cfg, None, "m", r, ["api:resp", "api:chat"], &audio),
            Uncarried::Kinds(ModalitySet::of(&[Modality::Audio]))
        );
        assert_eq!(
            Uncarried::FileRefs.code(),
            UNSUPPORTED_INPUT_MODALITY,
            "media keep their code"
        );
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
}
