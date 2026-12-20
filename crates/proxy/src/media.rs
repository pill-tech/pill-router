//! Media-aware routing: which targets can take a request's media.
//!
//! A target serves a request only when the request's media kinds (see
//! [`crate::dialect::scan_media`]) are all in its effective set for this
//! request: what it is verified to take ([`pill_router_core::modality::verified`],
//! deny by default) and what can reach it intact from the client's wire
//! ([`carriable`]). A target that cannot is skipped (`media_unsupported`)
//! with no lock, breaker, error row, health or affinity effect; when every
//! candidate is skipped so, the client gets a 400
//! `unsupported_input_modality`. Never a silent drop.

use axum::http::StatusCode;
use axum::response::Response;
use pill_router_core::modality::{TargetRef, verified};
use pill_router_core::{ApiDialect, ModalitySet, RouterConfig};

use crate::dialect::{self, MediaSet};
use crate::engine::json_response;

/// Skip reason of a target that cannot take the request's media.
pub const MEDIA_UNSUPPORTED: &str = "media_unsupported";

/// Error `code` of the 400 when no target can take the request's media.
pub const UNSUPPORTED_INPUT_MODALITY: &str = "unsupported_input_modality";

/// Error `code` of the 413 for too much inline media (or too large a body).
pub const INPUT_TOO_LARGE: &str = "input_too_large";

/// Most inline media a request may carry: `server.max_body_bytes * 3 / 4`
/// raw bytes (what fits in the body once base64-encoded).
pub fn inline_max_bytes(cfg: &RouterConfig) -> u64 {
    (cfg.server.max_body_bytes as u64).saturating_mul(3) / 4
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

/// What can reach target `key` intact from a `client`-dialect request:
/// text and images always (the legacy behaviour); every other media kind
/// only through same-dialect passthrough ([`passes_through`]).
pub fn carriable(cfg: &RouterConfig, client: ApiDialect, key: &str) -> ModalitySet {
    if passes_through(cfg, client, key) {
        pill_router_core::Modality::ALL.into_iter().collect()
    } else {
        ModalitySet::LEGACY
    }
}

/// The route target `key` names, for the verified lookup.
pub(crate) fn target_ref<'k>(cfg: &RouterConfig, key: &'k str) -> Option<TargetRef<'k>> {
    if let Some(id) = key.strip_prefix("acct:") {
        cfg.account(id).map(|a| TargetRef::Subscription(a.provider))
    } else {
        key.strip_prefix("api:").map(TargetRef::Api)
    }
}

/// What target `key` can take on this request for canonical `model`:
/// verified ∩ carriable. An unknown target keeps the legacy pair.
pub fn effective(cfg: &RouterConfig, model: &str, client: ApiDialect, key: &str) -> ModalitySet {
    let v = target_ref(cfg, key).map_or(ModalitySet::LEGACY, |t| verified(cfg, t, model).set);
    v.intersect(carriable(cfg, client, key))
}

/// Whether target `key` can take every media kind in `media`.
pub fn can_carry(
    cfg: &RouterConfig,
    model: &str,
    client: ApiDialect,
    key: &str,
    media: MediaSet,
) -> bool {
    let need = media.media();
    need.is_empty() || need.is_subset_of(effective(cfg, model, client, key))
}

/// The client 400 when no target of the route can take the request's
/// media. Names the model the client asked for and the first media kind
/// nothing takes, never a target.
pub(crate) fn unsupported_modality_response(
    client: ApiDialect,
    requested: &str,
    missing: MediaSet,
) -> Response {
    let kind = missing
        .media()
        .iter()
        .next()
        .map_or("media", |m| m.as_str());
    json_response(
        StatusCode::BAD_REQUEST,
        dialect::error_body_with_code(
            client,
            "invalid_request_error",
            UNSUPPORTED_INPUT_MODALITY,
            &format!("model {requested} cannot take {kind} input on this route"),
        ),
    )
}

/// The media kinds of `media` none of `keys` can take, for the 400 text.
pub(crate) fn uncarried(
    cfg: &RouterConfig,
    model: &str,
    client: ApiDialect,
    keys: impl IntoIterator<Item = impl AsRef<str>>,
    media: MediaSet,
) -> MediaSet {
    let mut taken = ModalitySet::EMPTY;
    for k in keys {
        taken = taken.union(effective(cfg, model, client, k.as_ref()));
    }
    let missing = media.media().minus(taken);
    if missing.is_empty() {
        media.media()
    } else {
        missing
    }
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

    #[test]
    fn carriable_is_passthrough_only_for_non_image_media() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let a = ApiDialect::AnthropicMessages;
        let all: ModalitySet = Modality::ALL.into_iter().collect();
        assert_eq!(carriable(&cfg, a, "api:anth"), all);
        assert_eq!(carriable(&cfg, a, "api:anth-inline"), ModalitySet::LEGACY);
        assert_eq!(carriable(&cfg, a, "api:chat"), ModalitySet::LEGACY);
        assert_eq!(carriable(&cfg, a, "acct:cc-oauth"), all);
        assert_eq!(carriable(&cfg, a, "acct:cc-acp"), ModalitySet::LEGACY);
        assert_eq!(carriable(&cfg, a, "acct:ag"), ModalitySet::LEGACY);
        assert_eq!(carriable(&cfg, a, "acct:cx-oauth"), ModalitySet::LEGACY);
        let r = ApiDialect::OpenaiResponses;
        assert_eq!(carriable(&cfg, r, "acct:cx-oauth"), all);
        assert_eq!(carriable(&cfg, r, "acct:cc-oauth"), ModalitySet::LEGACY);
        assert_eq!(carriable(&cfg, r, "api:nope"), ModalitySet::LEGACY);
    }

    #[test]
    fn effective_is_verified_and_carriable() {
        let cfg = RouterConfig::parse(CFG).unwrap();
        let a = ApiDialect::AnthropicMessages;
        let pdf = MediaSet::EMPTY.with(Modality::Pdf);
        assert!(can_carry(&cfg, "m", a, "api:anth", pdf));
        assert!(can_carry(&cfg, "m", a, "acct:cc-oauth", pdf));
        assert!(!can_carry(&cfg, "m", a, "api:chat", pdf));
        assert!(!can_carry(&cfg, "m", a, "acct:cc-acp", pdf));
        // Not verified on another route: deny by default.
        assert!(!can_carry(&cfg, "other", a, "api:anth", pdf));
        // Images and text pass everywhere unless the config leaves them out.
        let img = MediaSet::EMPTY.with(Modality::Image);
        assert!(can_carry(&cfg, "other", a, "acct:ag", img));
        assert!(can_carry(&cfg, "m", a, "api:chat", MediaSet::EMPTY));
        let audio = MediaSet::EMPTY.with(Modality::Audio);
        assert!(!can_carry(&cfg, "m", a, "api:anth", audio));
        assert_eq!(
            uncarried(
                &cfg,
                "m",
                a,
                ["api:anth", "api:chat"],
                pdf.with(Modality::Audio)
            )
            .names(),
            vec!["audio"]
        );
    }

    #[test]
    fn inline_cap_is_three_quarters_of_the_body_limit() {
        let mut cfg = RouterConfig::default();
        assert_eq!(inline_max_bytes(&cfg), 48 * 1024 * 1024);
        cfg.server.max_body_bytes = 4096;
        assert_eq!(inline_max_bytes(&cfg), 3072);
    }
}
