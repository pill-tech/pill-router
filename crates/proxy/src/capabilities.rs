//! `GET /v1/capabilities`: what this router serves, for client setup.
//!
//! Strictly read-only. Availability comes from [`route_test_summary`]
//! (read-only planning: no affinity binds, no round-robin cursor moves, no
//! breaker probes), account state from the stored account rows and the quota
//! graph, and the subscription refusal from [`ProxyState::subscription_refusal`]
//! (never `plan_subscription_refusal`, which records an error event). Nothing
//! here writes to the database or touches grant leases.
//!
//! The body carries no secrets and no account identity: no keys, tokens,
//! account ids, labels or emails, provider base URLs or headers.

use pill_router_core::catalog::{ResolvedRoute, RouteSource};
use pill_router_core::config::ApiAuthMode;
use pill_router_core::modality::{ModalitySource, TargetRef, verified};
use pill_router_core::routing::{ModelRoute, TierTarget, account_key, api_key};
use pill_router_core::{
    AccountConfig, ApiDialect, ApiProviderConfig, CallerIdentity, Modality, ModalitySet,
    ModelFamily, RouterConfig, SubscriptionProvider,
};
use serde::Serialize;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::engine::{capacity_returns_at, route_dry_until};
use crate::report::{route_test_summary, visible_names};
use crate::state::ProxyState;

/// Wire dialects of the HTTP data plane, in canonical order.
pub const DATA_PLANE_WIRES: [&str; 3] = ["anthropic", "openai_responses", "openai_chat"];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Capabilities {
    pub service: &'static str,
    pub version: &'static str,
    pub auth: AuthCapabilities,
    pub wires: Vec<&'static str>,
    pub grant_brokers: GrantBrokers,
    /// Version of the grant feedback usage contract this router accepts
    /// (SPEC.md §1): callers send `usage` reports only when it is present.
    pub grant_feedback_usage: u32,
    /// Sound generation (`/v1/mcp/sound`); omitted when it is off or the key
    /// may not use it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<crate::sound::SoundCapabilities>,
    pub models: Vec<ModelCapabilities>,
}

/// The grant feedback usage contract version (SPEC.md §1).
pub const GRANT_FEEDBACK_USAGE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuthCapabilities {
    pub data_plane_protected: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GrantBrokers {
    pub antigravity: GrantBroker,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GrantBroker {
    pub available: bool,
    pub active_accounts: usize,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelCapabilities {
    pub id: String,
    pub aliases: Vec<String>,
    /// The route's readable name (omitted when it sets none, and for a
    /// caller that only knows an alias: it tells which model is behind it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The route's context window in tokens (omitted when it sets none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    pub image_generation: bool,
    pub available: bool,
    /// The route's pool is dry: nothing serves it now, and the first target
    /// back returns at a known time over five minutes away, so a chat
    /// request gets the dry-pool `503` that says not to retry
    /// ([`crate::engine::route_dry_until`]). An image generation route is
    /// dated alike; `/v1/images/generations` still answers its plain `503`
    /// (a hint at most, no `x-should-retry`) while it is dry.
    pub dry: bool,
    /// When a dry pool's capacity returns (RFC 3339 UTC, rounded up to the
    /// second, as the dry-pool `503` names it); `null` unless `dry`.
    pub available_at: Option<String>,
    pub http_tools_supported: bool,
    pub wires: Vec<&'static str>,
    pub recommended_harnesses: Vec<&'static str>,
    /// Reasoning efforts this model accepts, lowest first (omitted when
    /// unknown).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    /// The effort used when a request names none (omitted when unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// Speed tiers a request may ask for, slowest first (`flex`,
    /// `standard`, `fast`, `ultrafast`): the route's explicit `speeds`, else
    /// those every target known to the router runs (targets nothing is
    /// known about do not narrow the list). `["standard"]`: known to run at
    /// standard only. Omitted when unknown. Field names are a contract with
    /// Pill.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speeds: Vec<String>,
    /// The tier the upstream's own client picks when its user names none
    /// (one of `speeds`; omitted when unknown). The router itself never
    /// picks a speed: a request that names none is sent no speed (an HTTP
    /// upstream runs its own default, a harness session as the harness
    /// starts it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_speed: Option<String>,
    /// The input modalities this route takes (omitted for image generation
    /// routes). Field names are a contract with Pill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<InputCapabilities>,
    /// The kinds of the route's usable tiers, `subscription` and/or `api`,
    /// deduplicated in route order, from the same filter as `input.tiers`
    /// (so for a route with `input`, its deduplicated `tiers[].kind`).
    /// Set up, not live: cooldowns, spent quota, locks and open breakers do
    /// not change it (`available` follows those). Present for every route,
    /// image generation routes included, and always serialized: `[]` means
    /// no tier is usable. A contract with Pill.
    pub tier_kinds: Vec<&'static str>,
}

/// `ModelCapabilities.input`: what a route takes, and from which tiers.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InputCapabilities {
    /// Union of the tiers' `modalities` (text always).
    pub modalities: ModalitySet,
    pub limits: InputLimits,
    /// Accepted MIME types per modality, where known (omitted otherwise).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub mime: BTreeMap<&'static str, Vec<&'static str>>,
    pub tiers: Vec<InputTier>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct InputLimits {
    /// Most inline media (raw bytes, after base64 decoding) one request may
    /// carry: three quarters of the enforced body limit
    /// ([`ProxyState::body_limit`]: `server.max_body_bytes` at startup).
    pub inline_max_bytes: u64,
}

/// One tier of a route, for `input.tiers`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InputTier {
    /// `subscription` or `api`.
    pub kind: &'static str,
    /// The subscription provider (`claude_code`), or `api:<wire>` for the
    /// route's API providers of one dialect (`api:anthropic`,
    /// `api:openai_responses`, `api:openai_chat`, `api:gemini`): never a
    /// provider id.
    pub provider: String,
    /// The API provider's wire dialect (API tiers only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialect: Option<&'static str>,
    /// What this tier takes from every client wire: verified (config) and
    /// carried intact from each data-plane wire.
    pub modalities: ModalitySet,
    /// Where the verified set came from: `config`, `probe` or `static`.
    pub source: ModalitySource,
    /// What the tier's harnesses claim (`promptCapabilities`): a hint only,
    /// never used for routing. Omitted until a harness has initialized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advertised: Option<ModalitySet>,
}

/// The client wires of the HTTP data plane, as dialects.
const DATA_PLANE_DIALECTS: [ApiDialect; 3] = [
    ApiDialect::AnthropicMessages,
    ApiDialect::OpenaiResponses,
    ApiDialect::OpenaiChat,
];

/// What the targets `keys` (any one of them) carry from every data-plane
/// wire.
fn carried_from_every_wire(
    cfg: &RouterConfig,
    caps: Option<&pill_router_core::modality::PromptCapsBoard>,
    keys: &[String],
) -> ModalitySet {
    DATA_PLANE_DIALECTS
        .iter()
        .map(|wire| {
            keys.iter().fold(ModalitySet::EMPTY, |acc, k| {
                acc.union(crate::media::carriable(cfg, caps, *wire, k))
            })
        })
        .fold(Modality::ALL.into_iter().collect(), ModalitySet::intersect)
}

/// The `input.tiers` name of the API providers speaking `d`.
fn api_tier_name(d: ApiDialect) -> &'static str {
    match d {
        ApiDialect::AnthropicMessages => "api:anthropic",
        ApiDialect::OpenaiResponses => "api:openai_responses",
        ApiDialect::OpenaiChat => "api:openai_chat",
        ApiDialect::GeminiNative => "api:gemini",
    }
}

/// One usable tier of a route, in route order: a subscription provider
/// with usable accounts (never when subscriptions are refused), or one
/// enabled API provider. Each subscription provider and API provider
/// appears once, at its first tier.
enum UsableTier<'a> {
    Subscription {
        provider: SubscriptionProvider,
        accounts: Vec<&'a AccountConfig>,
    },
    Api(&'a ApiProviderConfig),
}

impl UsableTier<'_> {
    /// `subscription` or `api`: the `input.tiers[].kind` and `tier_kinds`
    /// value.
    fn kind(&self) -> &'static str {
        match self {
            UsableTier::Subscription { .. } => "subscription",
            UsableTier::Api(_) => "api",
        }
    }
}

/// The usable tiers of route `m`, the one filter behind `input.tiers`,
/// `tier_kinds` and [`chat_only`].
fn usable_tiers<'a>(
    usable: &UsableAccounts<'_>,
    cfg: &'a RouterConfig,
    m: &'a ModelRoute,
    sub_refused: bool,
) -> Vec<UsableTier<'a>> {
    let mut out = Vec::new();
    let mut seen_subs: BTreeSet<SubscriptionProvider> = BTreeSet::new();
    let mut seen_apis: BTreeSet<&str> = BTreeSet::new();
    for t in &m.tiers {
        match &t.target {
            TierTarget::SubscriptionPool { provider, .. } => {
                if sub_refused || !seen_subs.insert(*provider) {
                    continue;
                }
                let accounts = usable_tier_accounts(usable, cfg, m, *provider, |_| true);
                if !accounts.is_empty() {
                    out.push(UsableTier::Subscription {
                        provider: *provider,
                        accounts,
                    });
                }
            }
            TierTarget::ApiProviderPool { providers } => {
                for p in providers.iter().filter_map(|id| cfg.api_provider(id)) {
                    if p.enabled && seen_apis.insert(p.id.as_str()) {
                        out.push(UsableTier::Api(p));
                    }
                }
            }
        }
    }
    out
}

/// Whether every one of a route's [`usable_tiers`] is an API provider on the
/// Chat wire, and there is one. Read from the list behind `input.tiers`, so a
/// client that decides by those tiers never disagrees.
fn chat_only(tiers: &[UsableTier<'_>]) -> bool {
    !tiers.is_empty()
        && tiers
            .iter()
            .all(|t| matches!(t, UsableTier::Api(p) if p.dialect == ApiDialect::OpenaiChat))
}

/// `ModelCapabilities.tier_kinds`: the kinds of `tiers`, deduplicated in
/// first-seen order.
fn tier_kinds(tiers: &[UsableTier<'_>]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for t in tiers {
        let k = t.kind();
        if !out.contains(&k) {
            out.push(k);
        }
    }
    out
}

/// `ModelCapabilities.input` of route `m` from its [`usable_tiers`]: one
/// tier per subscription provider and one per dialect of its API
/// providers, in route order. An API tier takes what any of its providers
/// takes; its source is `config` when any of theirs is.
fn input_capabilities(
    state: &ProxyState,
    cfg: &RouterConfig,
    m: &ModelRoute,
    usable_tiers: &[UsableTier<'_>],
) -> InputCapabilities {
    let mut tiers: Vec<InputTier> = Vec::new();
    // Index in `tiers` of each dialect's API tier.
    let mut api_tiers: HashMap<ApiDialect, usize> = HashMap::new();
    for t in usable_tiers {
        match t {
            UsableTier::Subscription { provider, accounts } => {
                let board = state.router.prompt_caps();
                // Each account by its own transport (HTTP OAuth or its ACP
                // harness): verified for that transport ∩ carried there.
                let mut modalities = ModalitySet::EMPTY;
                let mut source = ModalitySource::Static;
                for a in accounts {
                    let transport = crate::media::account_transport(a);
                    let v = verified(cfg, TargetRef::Subscription(*provider, transport), &m.model);
                    let keys = [account_key(&a.id)];
                    modalities = modalities.union(v.set.intersect(carried_from_every_wire(
                        cfg,
                        Some(board.as_ref()),
                        &keys,
                    )));
                    if v.source == ModalitySource::Config {
                        source = ModalitySource::Config;
                    }
                }
                let advertised = accounts
                    .iter()
                    .filter_map(|a| board.get(&a.id))
                    .map(|c| c.advertised())
                    .reduce(ModalitySet::union);
                tiers.push(InputTier {
                    kind: t.kind(),
                    provider: provider.as_str().to_string(),
                    dialect: None,
                    modalities,
                    source,
                    advertised,
                });
            }
            UsableTier::Api(p) => {
                let v = verified(cfg, TargetRef::Api(&p.id), &m.model);
                let keys = [api_key(&p.id)];
                let modalities = v.set.intersect(carried_from_every_wire(
                    cfg,
                    Some(state.router.prompt_caps().as_ref()),
                    &keys,
                ));
                match api_tiers.get(&p.dialect) {
                    Some(&i) => {
                        let tier = &mut tiers[i];
                        tier.modalities = tier.modalities.union(modalities);
                        if v.source == ModalitySource::Config {
                            tier.source = ModalitySource::Config;
                        }
                    }
                    None => {
                        api_tiers.insert(p.dialect, tiers.len());
                        tiers.push(InputTier {
                            kind: t.kind(),
                            provider: api_tier_name(p.dialect).to_string(),
                            dialect: Some(p.dialect.as_str()),
                            modalities,
                            source: v.source,
                            advertised: None,
                        });
                    }
                }
            }
        }
    }
    let modalities = tiers
        .iter()
        .fold(ModalitySet::TEXT, |acc, t| acc.union(t.modalities));
    let mut mime = BTreeMap::new();
    if modalities.contains(Modality::Pdf) {
        mime.insert(Modality::Pdf.as_str(), vec!["application/pdf"]);
    }
    InputCapabilities {
        modalities,
        limits: InputLimits {
            inline_max_bytes: crate::media::inline_max_bytes(state.body_limit),
        },
        mime,
        tiers,
    }
}

/// The context window set on a route, else the smallest one the usable
/// accounts of its subscription tiers list for the model each tier selects.
/// `None` for a route no subscription serves: what a plan offers says nothing
/// about an API provider. (`r.route` of a discovered route carries a window
/// taken from every account that lists the model, usable or not: it is read
/// again here.)
fn route_context_window(
    state: &ProxyState,
    usable: &UsableAccounts<'_>,
    cfg: &RouterConfig,
    r: &ResolvedRoute,
    sub_refused: bool,
) -> Option<u64> {
    let m = &r.route;
    if r.source == RouteSource::Explicit && m.context_window.is_some() {
        return m.context_window;
    }
    if sub_refused {
        return None;
    }
    let now = state.router.now();
    m.tiers
        .iter()
        .filter_map(|t| match &t.target {
            TierTarget::SubscriptionPool {
                provider,
                accounts,
                harness_model,
            } => {
                let ids: Vec<&str> = tier_accounts(cfg, *provider, accounts)
                    .into_iter()
                    .filter(|a| usable.check(a))
                    .map(|a| a.id.as_str())
                    .collect();
                let model = harness_model.as_deref().unwrap_or(&m.model);
                let catalog = state.router.catalog();
                catalog.discovered_context_window(cfg, &ids, model, now)
            }
            TierTarget::ApiProviderPool { .. } => None,
        })
        .min()
}

/// [`route_efforts_at`] under the configuration revision current now.
pub fn route_efforts(
    state: &ProxyState,
    cfg: &RouterConfig,
    m: &ModelRoute,
) -> (Vec<String>, Option<String>) {
    route_efforts_at(state, cfg, m, state.config.revision())
}

/// Effort metadata for a listed route, first found of:
/// 1. explicit `[[models]]` `efforts` / `default_effort`;
/// 2. fresh discovered rows for the model id or the harness / upstream ids
///    its tiers select (subscription rows win over API provider rows);
/// 3. the effort ladders the route's enabled API providers named in a
///    recently verified clamp retry (see
///    [`EffortClampMemo`](crate::state::EffortClampMemo)), learned under
///    `config_rev`, with no default;
/// 4. the built-in ladder of a known Claude model the route or its tiers
///    name (see [`builtin_claude_efforts`]), else of a known Grok model an
///    API provider of the route serves (see [`builtin_grok_efforts`]), with
///    its default.
///
/// An explicit `default_effort` applies to any of them when listed.
pub fn route_efforts_at(
    state: &ProxyState,
    cfg: &RouterConfig,
    m: &ModelRoute,
    config_rev: u64,
) -> (Vec<String>, Option<String>) {
    let now = state.router.now();
    let mut ids: Vec<&str> = vec![m.model.as_str()];
    for t in &m.tiers {
        match &t.target {
            TierTarget::SubscriptionPool {
                harness_model: Some(h),
                ..
            } => ids.push(h.as_str()),
            TierTarget::SubscriptionPool { .. } => {}
            TierTarget::ApiProviderPool { providers } => {
                ids.extend(
                    providers
                        .iter()
                        .filter_map(|id| cfg.api_provider(id))
                        .map(|p| p.upstream_model(&m.model)),
                );
            }
        }
    }
    let (mut efforts, mut default_effort) = if !m.efforts.is_empty() {
        (
            pill_router_core::catalog::normalize_efforts(m.efforts.iter().cloned()),
            None,
        )
    } else {
        state.router.catalog().discovered_efforts(cfg, &ids, now)
    };
    if efforts.is_empty() {
        efforts = learned_efforts(state, cfg, m, now, config_rev);
        default_effort = None;
    }
    if efforts.is_empty()
        && let Some((ladder, default)) = anthropic_wire_ids(cfg, m)
            .iter()
            .find_map(|id| builtin_claude_efforts(id))
            .or_else(|| {
                api_model_ids(cfg, m)
                    .into_iter()
                    .find_map(builtin_grok_efforts)
            })
    {
        efforts = ladder.iter().map(|e| e.to_string()).collect();
        default_effort = Some(default.to_string());
    }
    if let Some(d) = &m.default_effort {
        default_effort = Some(d.clone());
    }
    // A default always names a listed effort when both are present.
    if let Some(d) = &default_effort
        && !efforts.is_empty()
        && !efforts.contains(d)
    {
        default_effort = None;
    }
    (efforts, default_effort)
}

/// The model ids a route's Anthropic-wire tiers serve: a Claude Code
/// subscription tier's harness model (else the route id), and an Anthropic
/// Messages API provider's upstream model. Tiers on other wires say nothing
/// about Claude efforts.
fn anthropic_wire_ids<'a>(cfg: &'a RouterConfig, m: &'a ModelRoute) -> Vec<&'a str> {
    let mut ids = Vec::new();
    for t in &m.tiers {
        match &t.target {
            TierTarget::SubscriptionPool {
                provider: SubscriptionProvider::ClaudeCode,
                harness_model,
                ..
            } => ids.push(harness_model.as_deref().unwrap_or(m.model.as_str())),
            TierTarget::SubscriptionPool { .. } => {}
            TierTarget::ApiProviderPool { providers } => ids.extend(
                providers
                    .iter()
                    .filter_map(|id| cfg.api_provider(id))
                    .filter(|p| p.dialect == ApiDialect::AnthropicMessages)
                    .map(|p| p.upstream_model(&m.model)),
            ),
        }
    }
    ids
}

/// The upstream model of each enabled API provider in a route.
fn api_model_ids<'a>(cfg: &'a RouterConfig, m: &'a ModelRoute) -> Vec<&'a str> {
    m.tiers
        .iter()
        .filter_map(|t| match &t.target {
            TierTarget::ApiProviderPool { providers } => Some(providers),
            TierTarget::SubscriptionPool { .. } => None,
        })
        .flatten()
        .filter_map(|id| cfg.api_provider(id))
        .filter(|p| p.enabled)
        .map(|p| p.upstream_model(&m.model))
        .collect()
}

/// The effort ladder and default effort of a known Grok model, from xAI's
/// reasoning page (its model list names none). `None` for any other Grok
/// model: its efforts are unknown. Explicit, discovered and learned ladders
/// always win.
pub(crate) fn builtin_grok_efforts(model: &str) -> Option<(&'static [&'static str], &'static str)> {
    match pill_router_core::provider::grok_release(model)?.as_str() {
        // The beta takes no `xhigh`.
        "grok-5-beta" => Some((&["low", "medium", "high", "max"], "medium")),
        "grok-4.7" | "grok-4.6" => Some((&["low", "medium", "high", "xhigh"], "high")),
        "grok-4.5" => Some((&["low", "medium", "high"], "high")),
        "grok-4.3" => Some((&["none", "low", "medium"], "low")),
        _ => None,
    }
}

/// The effort ladder and default effort of a known Claude model, for routes
/// whose accounts report none (Claude subscription accounts list no
/// efforts). Explicit, discovered and learned ladders always win.
pub(crate) fn builtin_claude_efforts(
    model: &str,
) -> Option<(&'static [&'static str], &'static str)> {
    const FULL: &[&str] = &["low", "medium", "high", "xhigh", "max"];
    // Claude 4.6 takes no `xhigh`.
    const NO_XHIGH: &[&str] = &["low", "medium", "high", "max"];
    let m = crate::dialect::anthropic::parse_claude_model(model)?;
    match (m.family?, m.version?) {
        ("opus", (5, Some(5 | 6))) | ("sonnet", (5, Some(6))) | ("haiku", (5, Some(5))) => {
            Some((FULL, "medium"))
        }
        ("opus" | "sonnet", (5, None)) | ("sonnet", (5, Some(5))) | ("fable", (5, _)) => {
            Some((FULL, "high"))
        }
        ("opus", (4, Some(7 | 8))) => Some((FULL, "high")),
        ("opus" | "sonnet", (4, Some(6))) => Some((NO_XHIGH, "high")),
        _ => None,
    }
}

/// The union of the learned effort ladders of the route's enabled API
/// providers, normalized.
fn learned_efforts(
    state: &ProxyState,
    cfg: &RouterConfig,
    m: &ModelRoute,
    now: chrono::DateTime<chrono::Utc>,
    config_rev: u64,
) -> Vec<String> {
    let mut learned: Vec<String> = Vec::new();
    for t in &m.tiers {
        let TierTarget::ApiProviderPool { providers } = &t.target else {
            continue;
        };
        for p in providers.iter().filter_map(|id| cfg.api_provider(id)) {
            if !p.enabled {
                continue;
            }
            if let Some(ladder) = state.effort_clamp_memo.supported_efforts(
                &p.id,
                p.upstream_model(&m.model),
                now,
                config_rev,
            ) {
                learned.extend(ladder.into_iter().map(str::to_string));
            }
        }
    }
    pill_router_core::catalog::normalize_efforts(learned)
}

/// What one target of a route says about speeds.
enum TargetSpeeds {
    /// It runs these tiers (canonical, with its own default if known).
    Known(Vec<String>, Option<String>),
    /// It cannot carry a speed at all: it runs at standard.
    StandardOnly,
    /// Nothing is known.
    Unknown,
}

/// What a usable subscription account of a route runs.
fn account_speeds(
    state: &ProxyState,
    cfg: &RouterConfig,
    m: &ModelRoute,
    a: &AccountConfig,
) -> TargetSpeeds {
    let standard_fast = || {
        TargetSpeeds::Known(
            vec!["standard".to_string(), "fast".to_string()],
            Some("standard".to_string()),
        )
    };
    match a.provider {
        SubscriptionProvider::Codex if a.http_oauth_enabled => state
            .router
            .catalog()
            .account_speeds(cfg, &a.id, &[m.model.as_str()], state.router.now())
            .map_or(TargetSpeeds::Unknown, |(tiers, default)| {
                TargetSpeeds::Known(tiers.into_iter().map(|t| t.speed).collect(), default)
            }),
        SubscriptionProvider::ClaudeCode if a.http_oauth_enabled => {
            if crate::speed::anthropic_fast_mode(&m.model) {
                standard_fast()
            } else {
                TargetSpeeds::Unknown
            }
        }
        // A codex-acp or claude-agent-acp harness: the speeds its session
        // speed option offered for this route (forwarding works there),
        // without any it lately turned off here; standard until one has
        // shown it.
        SubscriptionProvider::Codex | SubscriptionProvider::ClaudeCode => state
            .router
            .harness_speeds()
            .offered(&a.id, &m.model, state.router.now())
            .map_or(TargetSpeeds::StandardOnly, |h| {
                TargetSpeeds::Known(h.speeds, h.default_speed)
            }),
        // Other harnesses are never set a speed: they run at standard.
        _ => TargetSpeeds::StandardOnly,
    }
}

/// What an enabled API provider of a route runs.
fn api_speeds(p: &pill_router_core::config::ApiProviderConfig, model: &str) -> TargetSpeeds {
    match p.dialect {
        ApiDialect::AnthropicMessages
            if crate::speed::anthropic_fast_mode(p.upstream_model(model)) =>
        {
            TargetSpeeds::Known(
                vec!["standard".to_string(), "fast".to_string()],
                Some("standard".to_string()),
            )
        }
        ApiDialect::GeminiNative => TargetSpeeds::StandardOnly,
        _ => TargetSpeeds::Unknown,
    }
}

/// Speed metadata for a listed route, first found of:
/// 1. explicit `[[models]]` `speeds` / `default_speed`;
/// 2. the tiers every target that could serve the route runs: the Codex
///    catalog rows of its usable Codex HTTP OAuth accounts, and standard
///    plus fast for Claude Code HTTP OAuth accounts and Anthropic API
///    providers on a fast mode model
///    ([`anthropic_fast_mode`](crate::speed::anthropic_fast_mode)),
///    intersected; a Codex or Claude Code harness account counts with the
///    speeds its harness's session speed option offered for the route,
///    less any it lately turned off there (see
///    [`HarnessSpeedBoard`](pill_router_core::catalog::HarnessSpeedBoard)).
///    Targets nothing is known about (OpenAI API providers, a Codex account
///    with no listing) do not narrow it. Targets that cannot carry a speed
///    (Gemini, other harnesses, a Codex harness that has shown no speed
///    option) narrow it to standard; when they are the only targets known,
///    the route is `["standard"]`. With no known target at all the speeds are unknown.
///
/// An explicit `default_speed` applies when listed; else the first known
/// target's default that survives the intersection, else `standard` when
/// listed.
fn route_speeds(
    state: &ProxyState,
    usable: &UsableAccounts<'_>,
    cfg: &RouterConfig,
    m: &ModelRoute,
    sub_refused: bool,
) -> (Vec<String>, Option<String>) {
    let in_order = |set: &BTreeSet<String>| -> Vec<String> {
        pill_router_core::catalog::CANONICAL_SPEEDS
            .iter()
            .filter(|c| set.contains(**c))
            .map(|c| c.to_string())
            .collect()
    };
    if !m.speeds.is_empty() {
        let set: BTreeSet<String> = m.speeds.iter().cloned().collect();
        let speeds = in_order(&set);
        let default_speed = m.default_speed.clone().filter(|d| speeds.contains(d));
        return (speeds, default_speed);
    }
    let mut targets: Vec<TargetSpeeds> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for t in &m.tiers {
        match &t.target {
            TierTarget::SubscriptionPool {
                provider, accounts, ..
            } if !sub_refused => {
                for a in tier_accounts(cfg, *provider, accounts) {
                    if usable.check(a) && seen.insert(a.id.as_str()) {
                        targets.push(account_speeds(state, cfg, m, a));
                    }
                }
            }
            TierTarget::SubscriptionPool { .. } => {}
            TierTarget::ApiProviderPool { providers } => {
                for p in providers.iter().filter_map(|id| cfg.api_provider(id)) {
                    if p.enabled {
                        targets.push(api_speeds(p, &m.model));
                    }
                }
            }
        }
    }
    let mut set: Option<BTreeSet<String>> = None;
    let mut defaults: Vec<String> = Vec::new();
    let mut standard_only = false;
    for t in targets {
        match t {
            TargetSpeeds::Known(tiers, default) => {
                let tiers: BTreeSet<String> = tiers.into_iter().collect();
                set = Some(match set {
                    Some(s) => s.intersection(&tiers).cloned().collect(),
                    None => tiers,
                });
                defaults.extend(default);
            }
            TargetSpeeds::StandardOnly => standard_only = true,
            TargetSpeeds::Unknown => {}
        }
    }
    let mut set = match set {
        Some(set) => set,
        // Only standard-only targets are known: the route runs at standard.
        None if standard_only => BTreeSet::from(["standard".to_string()]),
        None => return (Vec::new(), None),
    };
    if standard_only {
        set.retain(|s| s == "standard");
    }
    let speeds = in_order(&set);
    let default_speed = m
        .default_speed
        .clone()
        .filter(|d| speeds.contains(d))
        .or_else(|| defaults.into_iter().find(|d| speeds.contains(d)))
        .or_else(|| {
            speeds
                .iter()
                .any(|s| s == "standard")
                .then(|| "standard".to_string())
        });
    (speeds, default_speed)
}

/// Whether `caller` is limited to specific models.
fn restricted(caller: Option<&CallerIdentity>) -> bool {
    caller.is_some_and(|c| !c.allowed_models.is_empty())
}

/// Enabled, not signed out, not disabled, not waiting on validation. A rate
/// limited or quota exhausted account still counts: it is configured and
/// comes back on its own.
pub(crate) fn account_usable(state: &ProxyState, a: &AccountConfig) -> bool {
    if !a.enabled {
        return false;
    }
    let status_blocked = state
        .db
        .get_account(&a.id)
        .ok()
        .flatten()
        .is_some_and(|r| matches!(r.status.as_str(), "needs_signin" | "disabled"));
    if status_blocked {
        return false;
    }
    !state
        .router
        .quotas()
        .get(&a.id)
        .is_some_and(|q| q.needs_signin || q.validation_required)
}

/// Per-request memo of [`account_usable`]: each account's stored row and
/// quota flags are read at most once per request.
struct UsableAccounts<'s> {
    state: &'s ProxyState,
    seen: RefCell<HashMap<String, bool>>,
}

impl<'s> UsableAccounts<'s> {
    fn new(state: &'s ProxyState) -> Self {
        Self {
            state,
            seen: RefCell::new(HashMap::new()),
        }
    }

    fn check(&self, a: &AccountConfig) -> bool {
        let cached = self.seen.borrow().get(&a.id).copied();
        if let Some(v) = cached {
            return v;
        }
        let v = account_usable(self.state, a);
        self.seen.borrow_mut().insert(a.id.clone(), v);
        v
    }
}

/// Accounts a subscription tier draws from (empty list: every account of
/// the provider).
fn tier_accounts<'a>(
    cfg: &'a RouterConfig,
    provider: SubscriptionProvider,
    accounts: &'a [String],
) -> Vec<&'a AccountConfig> {
    if accounts.is_empty() {
        cfg.accounts
            .iter()
            .filter(|a| a.provider == provider)
            .collect()
    } else {
        accounts
            .iter()
            .filter_map(|id| cfg.account(id))
            .filter(|a| a.provider == provider)
            .collect()
    }
}

/// Usable accounts of `provider` across the route's tiers, matching `pred`.
fn usable_tier_accounts<'a>(
    usable: &UsableAccounts<'_>,
    cfg: &'a RouterConfig,
    m: &'a ModelRoute,
    provider: SubscriptionProvider,
    pred: impl Fn(&AccountConfig) -> bool,
) -> Vec<&'a AccountConfig> {
    let mut out: Vec<&AccountConfig> = Vec::new();
    for t in &m.tiers {
        if let TierTarget::SubscriptionPool {
            provider: p,
            accounts,
            ..
        } = &t.target
        {
            if *p != provider {
                continue;
            }
            for a in tier_accounts(cfg, provider, accounts) {
                if pred(a) && usable.check(a) && !out.iter().any(|o| o.id == a.id) {
                    out.push(a);
                }
            }
        }
    }
    out
}

/// Enabled API providers of the route's API tiers.
fn api_dialects(cfg: &RouterConfig, m: &ModelRoute) -> Vec<ApiDialect> {
    let mut out = Vec::new();
    for t in &m.tiers {
        if let TierTarget::ApiProviderPool { providers } = &t.target {
            for p in providers.iter().filter_map(|id| cfg.api_provider(id)) {
                if p.enabled {
                    out.push(p.dialect);
                }
            }
        }
    }
    out
}

/// What one route offers, before caller visibility is applied.
struct RouteFacts {
    has_api_tier: bool,
    has_anthropic_api: bool,
    has_responses_api: bool,
    has_claude_http_oauth: bool,
    has_codex_http_oauth: bool,
    /// A usable Grok account connected to xAI directly.
    has_grok_http_oauth: bool,
    has_antigravity_grant: bool,
    /// Usable Antigravity accounts a grant for this route draws from (empty
    /// unless `has_antigravity_grant`).
    antigravity_accounts: Vec<String>,
}

fn route_facts(
    usable: &UsableAccounts<'_>,
    cfg: &RouterConfig,
    m: &ModelRoute,
    sub_refused: bool,
) -> RouteFacts {
    let dialects = api_dialects(cfg, m);
    let oauth = |provider| {
        !sub_refused
            && !usable_tier_accounts(usable, cfg, m, provider, |a| a.http_oauth_enabled).is_empty()
    };
    let antigravity_accounts: Vec<String> = if m.image_generation || sub_refused {
        Vec::new()
    } else {
        usable_tier_accounts(usable, cfg, m, SubscriptionProvider::Antigravity, |_| true)
            .into_iter()
            .map(|a| a.id.clone())
            .collect()
    };
    RouteFacts {
        has_api_tier: !dialects.is_empty(),
        has_anthropic_api: dialects.contains(&ApiDialect::AnthropicMessages),
        has_responses_api: dialects.contains(&ApiDialect::OpenaiResponses),
        has_claude_http_oauth: oauth(SubscriptionProvider::ClaudeCode),
        has_codex_http_oauth: oauth(SubscriptionProvider::Codex),
        has_grok_http_oauth: oauth(SubscriptionProvider::Grok),
        has_antigravity_grant: !antigravity_accounts.is_empty(),
        antigravity_accounts,
    }
}

/// `(http_tools_supported, wires, recommended_harnesses)` of a route with the
/// [`usable_tiers`] `tiers`.
fn classify(
    m: &ModelRoute,
    f: &RouteFacts,
    tiers: &[UsableTier<'_>],
) -> (bool, Vec<&'static str>, Vec<&'static str>) {
    if m.image_generation {
        return (false, Vec::new(), Vec::new());
    }
    let family = ModelFamily::classify(&m.model);
    // A Grok plan connected directly takes function tools from Chat and
    // Responses clients. Codex and Muse Code send other tools too, unproven
    // there, so neither is listed for it. A route with an API tier says what
    // that tier can do.
    let grok = f.has_grok_http_oauth && !f.has_api_tier;
    let http = f.has_api_tier || f.has_claude_http_oauth || f.has_codex_http_oauth || grok;
    let anthropic = family == ModelFamily::Claude || f.has_claude_http_oauth || f.has_anthropic_api;
    let responses = family == ModelFamily::Openai || f.has_codex_http_oauth || f.has_responses_api;
    // Chat providers alone take Responses requests too, Muse Code's tools
    // included: the router translates them (`MediaShape::chat_tools`). Not
    // listed for Claude and Gemini models, whose tool loops from Muse are
    // untested there, nor beside any other tier: OpenCode and Pi would then
    // move to this wire on a route that is not Chat's alone.
    let translated = matches!(
        family,
        ModelFamily::Other | ModelFamily::Openai | ModelFamily::Grok
    ) && chat_only(tiers);

    let mut wires = Vec::new();
    if http {
        if anthropic {
            wires.push("anthropic");
        }
        if responses || translated || grok {
            wires.push("openai_responses");
        }
        wires.push("openai_chat");
    }
    if f.has_antigravity_grant {
        wires.push("antigravity_grant");
    }

    let mut harnesses = Vec::new();
    if http && anthropic {
        harnesses.push("claude-code");
    }
    // Not where the wire is only `translated`: Codex sends a hosted
    // `web_search`, which no Chat provider takes.
    if http && responses {
        harnesses.push("codex");
    }
    if f.has_antigravity_grant {
        harnesses.push("antigravity");
    }
    if http {
        harnesses.push("opencode");
        harnesses.push("pi");
    }
    // Muse Code speaks only the Responses API: listed where a target does so
    // natively, or where the router translates for Chat providers alone.
    if f.has_codex_http_oauth || f.has_responses_api || translated {
        harnesses.push("muse");
    }
    // Grok CLI speaks every client API; it is its maker's app, so it is
    // listed for Grok models alone.
    if http && family == ModelFamily::Grok {
        harnesses.push("grok");
    }
    (http, wires, harnesses)
}

/// `GET /v1/capabilities` for `caller` (`None`: the data plane is open and no
/// identity was attached).
pub fn capabilities(state: &ProxyState, caller: Option<&CallerIdentity>) -> Capabilities {
    // Read before the snapshot, as `engine::handle` does: a publish swaps
    // the config before bumping the revision, so this read can never pair
    // an older config with a newer revision.
    let config_rev = state.config.revision();
    let cfg = state.config.current();
    let sub_refused = state.subscription_refusal().is_some();
    let usable = UsableAccounts::new(state);

    let mut models = Vec::new();
    let mut ag_models = Vec::new();
    let mut ag_scoped: BTreeSet<String> = BTreeSet::new();
    for resolved in state.router.effective_models(&cfg) {
        let m = &resolved.route;
        let Some((id, aliases)) = visible_names(&state.router, &cfg, m, caller) else {
            continue;
        };
        let facts = route_facts(&usable, &cfg, m, sub_refused);
        if facts.has_antigravity_grant {
            ag_models.push(id.clone());
            ag_scoped.extend(facts.antigravity_accounts.iter().cloned());
        }
        let report = route_test_summary(state, &cfg, &m.model);
        let dry_until = route_dry_until(state, &cfg, &report, sub_refused);
        let tiers = usable_tiers(&usable, &cfg, m, sub_refused);
        let (http_tools_supported, wires, recommended_harnesses) = classify(m, &facts, &tiers);
        let (efforts, default_effort) = route_efforts_at(state, &cfg, m, config_rev);
        let (speeds, default_speed) = if m.image_generation {
            (Vec::new(), None)
        } else {
            route_speeds(state, &usable, &cfg, m, sub_refused)
        };
        let input = (!m.image_generation).then(|| input_capabilities(state, &cfg, m, &tiers));
        let display_name = m.display_name.clone().filter(|_| id == m.model);
        models.push(ModelCapabilities {
            id,
            aliases,
            display_name,
            context_window: route_context_window(state, &usable, &cfg, &resolved, sub_refused),
            image_generation: m.image_generation,
            available: report.ok && !(sub_refused && report.has_subscription_tier()),
            dry: dry_until.is_some(),
            available_at: dry_until.map(capacity_returns_at),
            http_tools_supported,
            wires,
            recommended_harnesses,
            efforts,
            default_effort,
            speeds,
            default_speed,
            input,
            tier_kinds: tier_kinds(&tiers),
        });
    }

    let antigravity = if sub_refused {
        GrantBroker {
            available: false,
            active_accounts: 0,
            models: Vec::new(),
        }
    } else {
        let active_accounts = if restricted(caller) {
            ag_scoped.len()
        } else {
            cfg.accounts
                .iter()
                .filter(|a| a.provider == SubscriptionProvider::Antigravity)
                .filter(|a| usable.check(a))
                .count()
        };
        GrantBroker {
            available: active_accounts > 0,
            active_accounts,
            models: ag_models,
        }
    };

    Capabilities {
        service: "pill-router",
        version: env!("CARGO_PKG_VERSION"),
        auth: AuthCapabilities {
            data_plane_protected: cfg.auth.api == ApiAuthMode::ApiKeys,
        },
        wires: DATA_PLANE_WIRES.to_vec(),
        grant_brokers: GrantBrokers { antigravity },
        grant_feedback_usage: GRANT_FEEDBACK_USAGE_VERSION,
        sound: crate::sound::capabilities(state, &cfg, caller, sub_refused),
        models,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ProxyDeps;
    use pill_router_core::routing::ModelPoolRouter;
    use pill_router_core::{ConfigStore, Database, MasterKey, Vault};
    use serde_json::json;
    use std::sync::Arc;

    const BASE: &str = r#"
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
id = "cx-acp"
provider = "codex"

[[accounts]]
id = "ag1"
provider = "antigravity"

[[accounts]]
id = "ag2"
provider = "antigravity"

[[accounts]]
id = "muse1"
provider = "muse"

[[api_providers]]
id = "chat"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/v1"

[[api_providers]]
id = "resp"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9/v1"

[[api_providers]]
id = "off"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9"
enabled = false

[[models]]
model = "claude-opus-5-5"
aliases = ["opus"]
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code", accounts = ["cc-oauth"] }

[[models]]
model = "claude-sonnet-acp"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code", accounts = ["cc-acp"] }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["off"] }

[[models]]
model = "gpt-6-codex"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", accounts = ["cx-oauth"] }

[[models]]
model = "gpt-6-acp"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", accounts = ["cx-acp"] }

[[models]]
model = "gpt-6-api"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["resp"] }

[[models]]
model = "gemini-4-neon"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "antigravity" }

[[models]]
model = "gemini-4-hybrid"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "antigravity", accounts = ["ag1"] }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "llama-4"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "muse-1"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "muse" }

[[models]]
model = "gemini-image"
image_generation = true
[[models.tiers]]
target = { kind = "subscription_pool", provider = "antigravity" }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }
"#;

    fn state(toml: &str) -> ProxyState {
        let cfg = RouterConfig::parse(toml).expect("config");
        let config = ConfigStore::new(cfg, None).unwrap();
        let db = Database::open_in_memory().unwrap();
        let vault = Arc::new(Vault::new(MasterKey::generate()));
        let clock = pill_router_core::system_clock();
        let router = Arc::new(ModelPoolRouter::new(clock.clone()));
        ProxyState::new(ProxyDeps::new(config, router, db, vault, clock))
    }

    fn model<'a>(c: &'a Capabilities, id: &str) -> &'a ModelCapabilities {
        c.models
            .iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("{id} missing"))
    }

    fn caller(models: &[&str]) -> CallerIdentity {
        CallerIdentity {
            api_key_id: Some("k".into()),
            allowed_models: models.iter().map(|s| s.to_string()).collect(),
            private: false,
        }
    }

    #[test]
    fn efforts_come_from_explicit_routes_then_fresh_subscription_discovery() {
        use pill_router_core::catalog::{DiscoveredModel, DiscoveredSourceKind};
        let toml = r#"
[[accounts]]
id = "cx"
provider = "codex"

[[api_providers]]
id = "paid"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/v1"
model_aliases = { "llama-cfg" = "llama-up" }
[api_providers.discovery]
enabled = true

[[models]]
model = "gpt-pinned"
efforts = ["high", "low"]
default_effort = "low"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex" }

[[models]]
model = "gpt-alias"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", harness_model = "gpt-9-codex" }

[[models]]
model = "llama-cfg"
default_effort = "max"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["paid"] }

[[models]]
model = "plain"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["paid"] }
"#;
        let s = state(toml);
        let now = s.router.now();
        let row =
            |kind, src: &str, id: &str, efforts: &[&str], def: Option<&str>| DiscoveredModel {
                source_kind: kind,
                source_id: src.into(),
                origin: Default::default(),
                model_id: id.into(),
                display_name: None,
                image_generation: false,
                efforts: efforts.iter().map(|e| e.to_string()).collect(),
                default_effort: def.map(str::to_string),
                speeds: Vec::new(),
                default_speed: None,
                context_window: None,
                first_seen_at: now,
                last_seen_at: now,
            };
        s.router.catalog().upsert_models([
            // Explicit efforts win over anything discovered.
            row(
                DiscoveredSourceKind::Subscription,
                "cx",
                "gpt-pinned",
                &["max"],
                Some("max"),
            ),
            // Found through the harness model the route selects.
            row(
                DiscoveredSourceKind::Subscription,
                "cx",
                "gpt-9-codex",
                &["medium", "low", "xhigh"],
                Some("medium"),
            ),
            // Found through the provider's upstream id; the explicit default
            // is not one of them, so it is dropped.
            row(
                DiscoveredSourceKind::ApiProvider,
                "paid",
                "llama-up",
                &["low", "high"],
                Some("high"),
            ),
            // Discovered only: subscription beats the API provider.
            row(
                DiscoveredSourceKind::Subscription,
                "cx",
                "gpt-new",
                &["low"],
                Some("low"),
            ),
            row(
                DiscoveredSourceKind::ApiProvider,
                "paid",
                "gpt-new",
                &["max"],
                Some("max"),
            ),
        ]);
        let c = capabilities(&s, None);
        let m = |id: &str| model(&c, id).clone();
        assert_eq!(m("gpt-pinned").efforts, vec!["low", "high"]);
        assert_eq!(m("gpt-pinned").default_effort.as_deref(), Some("low"));
        assert_eq!(m("gpt-alias").efforts, vec!["low", "medium", "xhigh"]);
        assert_eq!(m("gpt-alias").default_effort.as_deref(), Some("medium"));
        assert_eq!(m("llama-cfg").efforts, vec!["low", "high"]);
        assert_eq!(m("llama-cfg").default_effort, None);
        assert_eq!(m("gpt-new").efforts, vec!["low"]);
        assert_eq!(m("gpt-new").default_effort.as_deref(), Some("low"));
        // Unknown efforts are omitted from the JSON entirely.
        assert!(m("plain").efforts.is_empty());
        let v = serde_json::to_value(&c).unwrap();
        let plain = v["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == "plain")
            .unwrap();
        assert!(plain.get("efforts").is_none() && plain.get("default_effort").is_none());
        let pinned = v["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == "gpt-pinned")
            .unwrap();
        assert_eq!(pinned["efforts"], serde_json::json!(["low", "high"]));
        assert_eq!(pinned["default_effort"], "low");
    }

    #[test]
    fn claude_routes_without_listed_efforts_get_the_built_in_ladder() {
        let toml = r#"
[[accounts]]
id = "cc"
provider = "claude_code"

[[models]]
model = "claude-opus-5-6"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }

[[models]]
model = "claude-sonnet-5-6"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }

[[models]]
model = "claude-sonnet-5-5"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }

[[models]]
model = "claude-opus-4-6"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }

[[models]]
model = "claude-haiku-4-5"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }

[[models]]
model = "opus-alias"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code", harness_model = "claude-opus-5-6" }

[[models]]
model = "opus-short"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code", harness_model = "opus" }

[[models]]
model = "opus-pinned"
efforts = ["high", "low"]
default_effort = "high"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code", harness_model = "claude-opus-5-6" }

[[models]]
model = "sonnet-max"
default_effort = "max"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code", harness_model = "claude-sonnet-5-6" }

[[api_providers]]
id = "chat-wire"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/chat/v1"

[[api_providers]]
id = "anthropic-wire"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9/anthropic"

[[models]]
model = "claude-opus-5-5"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat-wire"] }

[[models]]
model = "claude-haiku-5-5"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["anthropic-wire"] }
"#;
        let s = state(toml);
        let c = capabilities(&s, None);
        let m = |id: &str| model(&c, id).clone();
        let full = vec!["low", "medium", "high", "xhigh", "max"];
        for id in ["claude-opus-5-6", "claude-sonnet-5-6", "opus-alias"] {
            assert_eq!(m(id).efforts, full, "{id}");
            assert_eq!(m(id).default_effort.as_deref(), Some("medium"), "{id}");
        }
        assert_eq!(m("claude-sonnet-5-5").efforts, full);
        assert_eq!(
            m("claude-sonnet-5-5").default_effort.as_deref(),
            Some("high")
        );
        assert_eq!(
            m("claude-opus-4-6").efforts,
            vec!["low", "medium", "high", "max"]
        );
        assert_eq!(m("claude-opus-4-6").default_effort.as_deref(), Some("high"));
        // A Claude Code picker alias names no version: no built-in ladder
        // (a full `claude-opus-5-6` harness model above gets one).
        assert!(m("opus-short").efforts.is_empty());
        assert_eq!(m("opus-short").default_effort, None);
        // Only Anthropic-wire tiers count: a Claude id served over another
        // wire gets no built-in ladder; an Anthropic API provider does.
        assert!(m("claude-opus-5-5").efforts.is_empty());
        assert_eq!(m("claude-opus-5-5").default_effort, None);
        assert_eq!(m("claude-haiku-5-5").efforts, full);
        assert_eq!(
            m("claude-haiku-5-5").default_effort.as_deref(),
            Some("medium")
        );
        // Models with no known ladder stay without one.
        assert!(m("claude-haiku-4-5").efforts.is_empty());
        assert_eq!(m("claude-haiku-4-5").default_effort, None);
        // An explicit ladder wins over the built-in one.
        assert_eq!(m("opus-pinned").efforts, vec!["low", "high"]);
        assert_eq!(m("opus-pinned").default_effort.as_deref(), Some("high"));
        // An explicit default applies to the built-in ladder.
        assert_eq!(m("sonnet-max").efforts, full);
        assert_eq!(m("sonnet-max").default_effort.as_deref(), Some("max"));
        // The JSON carries both.
        let v = serde_json::to_value(&c).unwrap();
        let opus = v["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == "claude-opus-5-6")
            .unwrap();
        assert_eq!(opus["efforts"], json!(full));
        assert_eq!(opus["default_effort"], "medium");
    }

    #[test]
    fn grok_routes_without_listed_efforts_get_the_built_in_ladder() {
        use pill_router_core::catalog::{DiscoveredModel, DiscoveredSourceKind};
        let route = |id: &str, extra: &str| {
            format!(
                "[[models]]\nmodel = \"{id}\"\n{extra}\n[[models.tiers]]\n\
                 target = {{ kind = \"api_provider_pool\", providers = [\"xai\"] }}\n"
            )
        };
        let toml = [
            r#"
[[api_providers]]
id = "xai"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9/v1"
model_aliases = { "grok-alias" = "x-ai/grok-4.6" }
[api_providers.discovery]
enabled = true

"#
            .to_string(),
            route("grok-5-beta", ""),
            route("x-ai/grok-4.7", ""),
            route("grok-alias", ""),
            route("grok-4.5", ""),
            route("grok-4.3", ""),
            route("grok-4.20-multi-agent", ""),
            route("grok-4.7-latest", "efforts = [\"high\", \"low\"]"),
            route("grok-4.5-latest", "default_effort = \"low\""),
        ]
        .concat();
        let s = state(&toml);
        let row = |id: &str| {
            let c = capabilities(&s, None);
            let m = model(&c, id);
            (m.efforts.join(" "), m.default_effort.clone())
        };
        for (id, efforts, default) in [
            ("grok-5-beta", "low medium high max", Some("medium")),
            ("x-ai/grok-4.7", "low medium high xhigh", Some("high")),
            ("grok-alias", "low medium high xhigh", Some("high")),
            ("grok-4.5", "low medium high", Some("high")),
            ("grok-4.3", "none low medium", Some("low")),
            // Unknown: left out.
            ("grok-4.20-multi-agent", "", None),
            // Explicit settings win.
            ("grok-4.7-latest", "low high", None),
            ("grok-4.5-latest", "low medium high", Some("low")),
        ] {
            assert_eq!(
                row(id),
                (efforts.to_string(), default.map(str::to_string)),
                "{id}"
            );
        }
        // So does what the provider lists for the model, or named in a refusal.
        let now = s.router.now();
        s.router.catalog().upsert_models([DiscoveredModel {
            source_kind: DiscoveredSourceKind::ApiProvider,
            source_id: "xai".into(),
            origin: Default::default(),
            model_id: "grok-4.5".into(),
            display_name: None,
            image_generation: false,
            efforts: vec!["low".into(), "xhigh".into()],
            default_effort: None,
            speeds: Vec::new(),
            default_speed: None,
            context_window: None,
            first_seen_at: now,
            last_seen_at: now,
        }]);
        assert_eq!(row("grok-4.5").0, "low xhigh");
        assert!(s.effort_clamp_memo.record(
            "xai",
            "grok-4.3",
            "high",
            "medium",
            &["low", "medium"],
            now,
            s.config.revision(),
        ));
        assert_eq!(row("grok-4.3"), ("low medium".to_string(), None));
    }

    /// A provider that is off serves nothing: it neither hides the ladder of
    /// the one that does nor lends the route its own.
    #[test]
    fn built_in_grok_ladders_skip_disabled_providers() {
        let s = state(
            r#"
[[api_providers]]
id = "off"
enabled = false
dialect = "openai_responses"
base_url = "http://127.0.0.1:9/v1"
model_aliases = { "fast" = "grok-4.3", "gone" = "grok-4.3" }

[[api_providers]]
id = "on"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9/v1"
model_aliases = { "fast" = "grok-4.7", "gone" = "some-model" }

[[models]]
model = "fast"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["off", "on"] }

[[models]]
model = "gone"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["off", "on"] }
"#,
        );
        let c = capabilities(&s, None);
        assert_eq!(
            model(&c, "fast").efforts,
            ["low", "medium", "high", "xhigh"]
        );
        assert!(model(&c, "gone").efforts.is_empty());
    }

    /// A route without a context window of its own reports the one its
    /// subscription's accounts list, by the harness model it selects.
    #[test]
    fn a_context_window_comes_from_the_route_then_the_subscription() {
        let s = state(
            r#"
[[accounts]]
id = "g1"
provider = "grok"
[[models]]
model = "house"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "grok", harness_model = "grok-9" }
[[models]]
model = "own"
context_window = 5
[[models.tiers]]
target = { kind = "subscription_pool", provider = "grok", harness_model = "grok-9" }
"#,
        );
        let now = s.router.now();
        let mut row = pill_router_core::catalog::DiscoveredEntry::new("grok-9").into_row(
            pill_router_core::catalog::DiscoveredSourceKind::Subscription,
            "g1",
            now,
        );
        let window = |id: &str| {
            let caps = capabilities(&s, None);
            let m = caps.models.iter().find(|m| m.id == id).unwrap();
            m.context_window
        };
        s.router.catalog().upsert_models([row.clone()]);
        assert_eq!((window("house"), window("own")), (None, Some(5)));
        row.context_window = Some(300_000);
        s.router.catalog().upsert_models([row]);
        assert_eq!((window("house"), window("own")), (Some(300_000), Some(5)));
        assert_eq!(window("grok-9"), Some(300_000));
    }

    /// What one plan offers says nothing about another account, an API
    /// provider, or a caller no subscription serves.
    #[test]
    fn a_context_window_is_only_that_of_the_accounts_that_can_serve() {
        let s = state(
            r#"
[[accounts]]
id = "g1"
provider = "grok"
[[accounts]]
id = "g2"
provider = "grok"
[[api_providers]]
id = "xai"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9/v1"
[[models]]
model = "grok-9"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["xai"] }
[[models]]
model = "second"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "grok", accounts = ["g2"], harness_model = "grok-9" }
[[models]]
model = "both"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "grok", harness_model = "grok-9" }
[[models]]
model = "claude"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code", harness_model = "grok-9" }
[[models]]
model = "own"
context_window = 5
[[models.tiers]]
target = { kind = "subscription_pool", provider = "grok", harness_model = "grok-9" }
"#,
        );
        for (account, model, window) in [
            ("g1", "grok-9", 100_000),
            ("g2", "grok-9", 300_000),
            ("g1", "grok-listed", 100_000),
            ("g2", "grok-listed", 300_000),
        ] {
            let mut row = pill_router_core::catalog::DiscoveredEntry::new(model).into_row(
                pill_router_core::catalog::DiscoveredSourceKind::Subscription,
                account,
                s.router.now(),
            );
            row.context_window = Some(window);
            s.router.catalog().upsert_models([row]);
        }
        let windows = || {
            let c = capabilities(&s, None);
            ["grok-9", "second", "both", "claude", "own", "grok-listed"]
                .map(|id| model(&c, id).context_window)
        };
        let (one, two) = (Some(100_000), Some(300_000));
        assert_eq!(windows(), [None, two, one, None, Some(5), one]);
        // Signed out, an account serves nobody.
        s.db.upsert_account("g1", SubscriptionProvider::Grok, "", "needs_signin")
            .unwrap();
        assert_eq!(windows(), [None, two, two, None, Some(5), two]);
        s.set_subscription_gate(Arc::new(|| Some("refused".to_string())));
        assert_eq!(windows(), [None, None, None, None, Some(5), None]);
    }

    /// Pill reads this: a Grok plan has no HTTP API and no tools, so no
    /// client app can be pointed at it.
    #[test]
    fn a_grok_model_served_by_a_plan_alone_lists_no_wire_and_no_app() {
        let s = state(
            r#"
[[accounts]]
id = "g1"
provider = "grok"
[[models]]
model = "grok-9"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "grok" }
"#,
        );
        let c = capabilities(&s, None);
        let m = model(&c, "grok-9");
        assert!(m.available && !m.http_tools_supported);
        assert_eq!(m.wires, Vec::<&str>::new());
        assert_eq!(m.recommended_harnesses, Vec::<&str>::new());
        assert_eq!(m.tier_kinds, ["subscription"]);
    }

    #[test]
    fn built_in_grok_ladders_follow_the_model() {
        for (id, want) in [
            (
                "grok-5-beta",
                Some((&["low", "medium", "high", "max"][..], "medium")),
            ),
            (
                "grok-4.7",
                Some((&["low", "medium", "high", "xhigh"][..], "high")),
            ),
            (
                "x-ai/grok-4.6",
                Some((&["low", "medium", "high", "xhigh"][..], "high")),
            ),
            ("grok-4.5", Some((&["low", "medium", "high"][..], "high"))),
            ("grok-4.3", Some((&["none", "low", "medium"][..], "low"))),
            ("grok-5", None),
            ("grok-4", None),
            ("grok-4.7-fast", None),
            ("gpt-6-astra", None),
        ] {
            assert_eq!(builtin_grok_efforts(id), want, "{id}");
        }
    }

    #[test]
    fn built_in_claude_ladders_follow_the_model() {
        let full: &[&str] = &["low", "medium", "high", "xhigh", "max"];
        let no_xhigh: &[&str] = &["low", "medium", "high", "max"];
        for (id, want) in [
            ("claude-opus-5-6", Some((full, "medium"))),
            ("claude-opus-5-5", Some((full, "medium"))),
            ("claude-sonnet-5-6", Some((full, "medium"))),
            ("claude-haiku-5-5", Some((full, "medium"))),
            ("anthropic/claude-opus-5.6", Some((full, "medium"))),
            ("claude-sonnet-5-5", Some((full, "high"))),
            ("claude-opus-5", Some((full, "high"))),
            ("claude-sonnet-5", Some((full, "high"))),
            ("claude-fable-5-2", Some((full, "high"))),
            ("claude-fable-5", Some((full, "high"))),
            ("claude-opus-4-7", Some((full, "high"))),
            ("claude-opus-4-8", Some((full, "high"))),
            ("claude-opus-4-6", Some((no_xhigh, "high"))),
            ("claude-sonnet-4-6", Some((no_xhigh, "high"))),
            ("claude-sonnet-4-5", None),
            ("claude-haiku-4-5", None),
            ("claude-mythos-preview", None),
            ("gpt-6.1-terra", None),
        ] {
            assert_eq!(builtin_claude_efforts(id), want, "{id}");
        }
    }

    #[test]
    fn speeds_come_from_explicit_routes_then_what_every_target_runs() {
        use pill_router_core::catalog::{
            DiscoveredModel, DiscoveredSourceKind, SPEED_WIRE_DEFAULT, SpeedTier,
        };
        let toml = r#"
[[accounts]]
id = "cx1"
provider = "codex"
http_oauth_enabled = true

[[accounts]]
id = "cx2"
provider = "codex"
http_oauth_enabled = true

[[accounts]]
id = "cx-acp"
provider = "codex"

[[accounts]]
id = "cc"
provider = "claude_code"
http_oauth_enabled = true

[[accounts]]
id = "cc-acp"
provider = "claude_code"

[[api_providers]]
id = "oai"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9/v1"

[[api_providers]]
id = "gem"
dialect = "gemini_native"
base_url = "http://127.0.0.1:9"

[[models]]
model = "gpt-pinned"
speeds = ["fast", "standard"]
default_speed = "standard"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", accounts = ["cx1"] }

[[models]]
model = "gpt-std-only"
speeds = ["standard"]
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", accounts = ["cx1"] }

[[models]]
model = "gpt-pool"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", accounts = ["cx1", "cx2"] }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["oai"] }

[[models]]
model = "gpt-one"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", accounts = ["cx1", "cx2"] }

[[models]]
model = "gpt-mixed"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", accounts = ["cx1", "cx-acp"] }

[[models]]
model = "gpt-unlisted"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", accounts = ["cx1"] }

[[models]]
model = "gpt-acp"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", accounts = ["cx-acp"] }

[[models]]
model = "claude-opus-5-5"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code", accounts = ["cc"] }

[[models]]
model = "claude-other"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code", accounts = ["cc"] }

[[models]]
model = "claude-acp"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code", accounts = ["cc-acp"] }

[[models]]
model = "gemini-x"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["gem"] }
"#;
        let s = state(toml);
        let now = s.router.now();
        let row =
            |src: &str, id: &str, tiers: &[(&str, &str)], def: Option<&str>| DiscoveredModel {
                source_kind: DiscoveredSourceKind::Subscription,
                source_id: src.into(),
                origin: Default::default(),
                model_id: id.into(),
                display_name: None,
                image_generation: false,
                efforts: Vec::new(),
                default_effort: None,
                speeds: tiers.iter().map(|(s, w)| SpeedTier::new(*s, *w)).collect(),
                default_speed: def.map(str::to_string),
                context_window: None,
                first_seen_at: now,
                last_seen_at: now,
            };
        let all = [
            ("standard", SPEED_WIRE_DEFAULT),
            ("fast", "priority"),
            ("ultrafast", "ultrafast"),
        ];
        let fast = [("standard", SPEED_WIRE_DEFAULT), ("fast", "priority")];
        s.router.catalog().upsert_models([
            // Explicit speeds win over anything discovered.
            row("cx1", "gpt-pinned", &all, Some("fast")),
            row("cx1", "gpt-std-only", &all, None),
            // Two accounts: only what both run, with the first default.
            row("cx1", "gpt-pool", &all, Some("ultrafast")),
            row("cx2", "gpt-pool", &fast, Some("fast")),
            // One account with no listing does not narrow it.
            row("cx1", "gpt-one", &all, Some("fast")),
            row("cx2", "gpt-one", &[], None),
            // A harness account narrows to standard.
            row("cx1", "gpt-mixed", &all, Some("fast")),
            row("cx-acp", "gpt-acp", &all, Some("fast")),
        ]);
        let c = capabilities(&s, None);
        let m = |id: &str| {
            let m = model(&c, id);
            (m.speeds.clone(), m.default_speed.clone())
        };
        let v = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let d = |x: &str| Some(x.to_string());
        assert_eq!(m("gpt-pinned"), (v(&["standard", "fast"]), d("standard")));
        assert_eq!(m("gpt-std-only"), (v(&["standard"]), None));
        assert_eq!(m("gpt-pool"), (v(&["standard", "fast"]), d("fast")));
        assert_eq!(
            m("gpt-one"),
            (v(&["standard", "fast", "ultrafast"]), d("fast"))
        );
        assert_eq!(m("gpt-mixed"), (v(&["standard"]), d("standard")));
        // Nothing known: omitted. A route whose only known targets are
        // harness accounts or Gemini runs at standard.
        assert_eq!(m("gpt-unlisted"), (Vec::new(), None));
        assert_eq!(m("gpt-acp"), (v(&["standard"]), d("standard")));
        assert_eq!(m("gemini-x"), (v(&["standard"]), d("standard")));
        // Anthropic fast mode models over HTTP OAuth.
        assert_eq!(
            m("claude-opus-5-5"),
            (v(&["standard", "fast"]), d("standard"))
        );
        assert_eq!(m("claude-other"), (Vec::new(), None));
        // A Claude Code harness account is never set a speed.
        assert_eq!(m("claude-acp"), (v(&["standard"]), d("standard")));
        let j = serde_json::to_value(&c).unwrap();
        let find = |id: &str| {
            j["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["id"] == id)
                .unwrap()
                .clone()
        };
        assert_eq!(
            find("gpt-std-only")["speeds"],
            serde_json::json!(["standard"])
        );
        let unknown = find("gpt-unlisted");
        assert!(unknown.get("speeds").is_none() && unknown.get("default_speed").is_none());

        // A harness account whose session showed a speed option counts with
        // what it offered (forwarding works there); one that showed none
        // (or a harness session without it since) stays at standard.
        let offer = |speeds: &[&str], def: &str| pill_router_core::catalog::HarnessSpeeds {
            speeds: v(speeds),
            default_speed: d(def),
        };
        let board = s.router.harness_speeds();
        board.record(
            "cx-acp",
            "gpt-acp",
            Some(offer(&["standard", "fast", "ultrafast"], "standard")),
        );
        board.record(
            "cx-acp",
            "gpt-mixed",
            Some(offer(&["standard", "fast"], "standard")),
        );
        // Another route's offer says nothing about this one.
        board.record(
            "cc",
            "claude-other",
            Some(offer(&["standard", "fast"], "standard")),
        );
        // A Claude Code harness counts with what its option offered too.
        board.record(
            "cc-acp",
            "claude-acp",
            Some(offer(&["standard", "fast"], "standard")),
        );
        let c = capabilities(&s, None);
        let m = |id: &str| {
            let m = model(&c, id);
            (m.speeds.clone(), m.default_speed.clone())
        };
        assert_eq!(
            m("gpt-acp"),
            (v(&["standard", "fast", "ultrafast"]), d("standard"))
        );
        // Intersected with the HTTP account's catalog tiers.
        assert_eq!(m("gpt-mixed"), (v(&["standard", "fast"]), d("fast")));
        // `cc` serves `claude-other` over HTTP OAuth, never a harness.
        assert_eq!(m("claude-other"), (Vec::new(), None));
        assert_eq!(m("claude-acp"), (v(&["standard", "fast"]), d("standard")));
        // A harness that turned fast off there lately: standard until the
        // note expires.
        let now = s.router.now();
        let claude_acp = |s: &ProxyState| {
            let c = capabilities(s, None);
            let m = model(&c, "claude-acp");
            (m.speeds.clone(), m.default_speed.clone())
        };
        board.refuse(
            "cc-acp",
            "claude-acp",
            "fast",
            now + chrono::Duration::minutes(5),
        );
        assert_eq!(claude_acp(&s), (v(&["standard"]), d("standard")));
        // An expired note no longer counts.
        board.refuse(
            "cc-acp",
            "claude-acp",
            "fast",
            now - chrono::Duration::seconds(1),
        );
        assert_eq!(claude_acp(&s), (v(&["standard", "fast"]), d("standard")));
        // Only standard offered, or the option gone: back to standard.
        board.record("cx-acp", "gpt-acp", Some(offer(&["standard"], "standard")));
        board.record("cx-acp", "gpt-mixed", None);
        let c = capabilities(&s, None);
        let m = |id: &str| {
            let m = model(&c, id);
            (m.speeds.clone(), m.default_speed.clone())
        };
        assert_eq!(m("gpt-acp"), (v(&["standard"]), d("standard")));
        assert_eq!(m("gpt-mixed"), (v(&["standard"]), d("standard")));
    }

    #[test]
    fn top_level_fields() {
        let s = state(BASE);
        let c = capabilities(&s, None);
        assert_eq!(c.service, "pill-router");
        assert_eq!(c.version, env!("CARGO_PKG_VERSION"));
        assert!(!c.auth.data_plane_protected);
        assert_eq!(c.grant_feedback_usage, 1);
        assert_eq!(
            c.wires,
            vec!["anthropic", "openai_responses", "openai_chat"]
        );
        // Config order is kept.
        let ids: Vec<_> = c.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids[0], "claude-opus-5-5");
        assert_eq!(ids.len(), 10);
        assert_eq!(model(&c, "claude-opus-5-5").aliases, vec!["opus"]);
    }

    #[test]
    fn classification_matrix() {
        let s = state(BASE);
        let c = capabilities(&s, None);
        let row = |id: &str| {
            let m = model(&c, id);
            (
                m.http_tools_supported,
                m.wires.clone(),
                m.recommended_harnesses.clone(),
            )
        };
        assert_eq!(
            row("claude-opus-5-5"),
            (
                true,
                vec!["anthropic", "openai_chat"],
                vec!["claude-code", "opencode", "pi"]
            )
        );
        // Claude over the harness only (its API provider is disabled).
        assert_eq!(row("claude-sonnet-acp"), (false, vec![], vec![]));
        assert_eq!(
            row("gpt-6-codex"),
            (
                true,
                vec!["openai_responses", "openai_chat"],
                vec!["codex", "opencode", "pi", "muse"]
            )
        );
        assert_eq!(row("gpt-6-acp"), (false, vec![], vec![]));
        assert_eq!(
            row("gpt-6-api"),
            (
                true,
                vec!["openai_responses", "openai_chat"],
                vec!["codex", "opencode", "pi", "muse"]
            )
        );
        assert_eq!(
            row("gemini-4-neon"),
            (false, vec!["antigravity_grant"], vec!["antigravity"])
        );
        assert_eq!(
            row("gemini-4-hybrid"),
            (
                true,
                vec!["openai_chat", "antigravity_grant"],
                vec!["antigravity", "opencode", "pi"]
            )
        );
        assert_eq!(
            row("llama-4"),
            (
                true,
                vec!["openai_responses", "openai_chat"],
                vec!["opencode", "pi", "muse"]
            )
        );
        assert_eq!(row("muse-1"), (false, vec![], vec![]));
        assert_eq!(row("gemini-image"), (false, vec![], vec![]));
        assert!(model(&c, "gemini-image").image_generation);
    }

    #[test]
    fn grant_broker_lists_non_image_antigravity_routes() {
        let s = state(BASE);
        let c = capabilities(&s, None);
        let ag = &c.grant_brokers.antigravity;
        assert!(ag.available);
        assert_eq!(ag.active_accounts, 2);
        assert_eq!(ag.models, vec!["gemini-4-neon", "gemini-4-hybrid"]);
    }

    #[test]
    fn unusable_accounts_are_not_counted() {
        let s = state(BASE);
        // ag1: needs sign-in in the quota graph; ag2: validation required.
        for id in ["ag1", "ag2"] {
            s.router
                .quotas()
                .upsert(pill_router_core::quota::AccountQuota::new(
                    id,
                    SubscriptionProvider::Antigravity,
                    chrono::Utc::now(),
                ));
        }
        s.router.quotas().set_flags("ag1", Some(true), None);
        s.router.quotas().set_flags("ag2", None, Some(true));
        let c = capabilities(&s, None);
        let ag = &c.grant_brokers.antigravity;
        assert_eq!((ag.available, ag.active_accounts), (false, 0));
        assert!(ag.models.is_empty());
        assert_eq!(model(&c, "gemini-4-neon").wires, Vec::<&str>::new());

        // Stored status `needs_signin` / `disabled`, and a disabled account.
        let s = state(BASE);
        s.db.upsert_account("ag1", SubscriptionProvider::Antigravity, "", "needs_signin")
            .unwrap();
        let c = capabilities(&s, None);
        assert_eq!(c.grant_brokers.antigravity.active_accounts, 1);
        // ag1 is the hybrid route's only Antigravity account.
        assert_eq!(c.grant_brokers.antigravity.models, vec!["gemini-4-neon"]);
        assert_eq!(
            model(&c, "gemini-4-hybrid").recommended_harnesses,
            vec!["opencode", "pi"]
        );
        s.db.upsert_account("ag2", SubscriptionProvider::Antigravity, "", "disabled")
            .unwrap();
        assert_eq!(
            capabilities(&s, None)
                .grant_brokers
                .antigravity
                .active_accounts,
            0
        );

        let s = state(&BASE.replace(
            "id = \"ag2\"\nprovider = \"antigravity\"",
            "id = \"ag2\"\nprovider = \"antigravity\"\nenabled = false",
        ));
        assert_eq!(
            capabilities(&s, None)
                .grant_brokers
                .antigravity
                .active_accounts,
            1
        );
    }

    #[test]
    fn restricted_callers_see_only_their_models() {
        let named =
            "aliases = [\"opus\"]\ndisplay_name = \"Claude Opus 5.5\"\ncontext_window = 200000";
        let s = state(&BASE.replacen("aliases = [\"opus\"]", named, 1));
        // Non-Antigravity model: no grant broker.
        let c = capabilities(&s, Some(&caller(&["llama-4"])));
        assert_eq!(c.models.len(), 1);
        assert_eq!(c.models[0].id, "llama-4");
        assert_eq!(
            c.grant_brokers.antigravity,
            GrantBroker {
                available: false,
                active_accounts: 0,
                models: vec![]
            }
        );
        // Antigravity model scoped to ag1: only that account counts.
        let c = capabilities(&s, Some(&caller(&["gemini-4-hybrid"])));
        assert_eq!(c.grant_brokers.antigravity.active_accounts, 1);
        assert_eq!(c.grant_brokers.antigravity.models, vec!["gemini-4-hybrid"]);
        let c = capabilities(&s, Some(&caller(&["gemini-4-neon"])));
        assert_eq!(c.grant_brokers.antigravity.active_accounts, 2);
        // Alias only: the alias is the id, the canonical name never shows,
        // nor does the readable one that would give it away.
        let c = capabilities(&s, Some(&caller(&["opus"])));
        assert_eq!(c.models.len(), 1);
        assert_eq!(c.models[0].id, "opus");
        assert!(c.models[0].aliases.is_empty());
        assert_eq!(c.models[0].context_window, Some(200_000));
        let body = serde_json::to_string(&c).unwrap();
        assert!(!body.contains("claude-opus-5-5"), "{body}");
        assert!(!body.contains("display_name"), "{body}");
        // Canonical plus alias: both shown.
        let c = capabilities(&s, Some(&caller(&["claude-opus-5-5", "opus"])));
        assert_eq!(c.models[0].id, "claude-opus-5-5");
        assert_eq!(c.models[0].aliases, vec!["opus"]);
        assert_eq!(c.models[0].display_name.as_deref(), Some("Claude Opus 5.5"));
        // An unrestricted identity sees everything.
        assert_eq!(capabilities(&s, Some(&caller(&[]))).models.len(), 10);
    }

    #[test]
    fn subscription_refusal_hides_subscription_paths() {
        let s = state(BASE);
        s.set_subscription_gate(Arc::new(|| Some("refused".to_string())));
        let c = capabilities(&s, None);
        assert_eq!(
            c.grant_brokers.antigravity,
            GrantBroker {
                available: false,
                active_accounts: 0,
                models: vec![]
            }
        );
        let m = model(&c, "claude-opus-5-5");
        assert!(!m.available);
        assert!(!m.http_tools_supported);
        assert!(m.wires.is_empty());
        let m = model(&c, "gemini-4-hybrid");
        assert!(!m.available);
        assert_eq!(m.wires, vec!["openai_chat"]);
        assert_eq!(m.recommended_harnesses, vec!["opencode", "pi"]);
        // Nothing was recorded.
        assert!(s.db.recent_errors(100).unwrap().is_empty());
    }

    #[test]
    fn colliding_aliases_only_name_the_route_they_reach() {
        // `shared` is an alias of both routes (the first wins), and `alpha`
        // is also an alias of `beta-model` (the canonical name wins).
        let s = state(
            r#"
[[api_providers]]
id = "chat"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/v1"

[[models]]
model = "alpha"
aliases = ["shared", "alpha-latest"]
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "beta-model"
aliases = ["shared", "alpha", "beta-latest"]
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }
"#,
        );
        let c = capabilities(&s, None);
        assert_eq!(model(&c, "alpha").aliases, vec!["shared", "alpha-latest"]);
        assert_eq!(model(&c, "beta-model").aliases, vec!["beta-latest"]);

        // A key allowed only the colliding names sees each route once, under
        // a name that reaches it.
        for allowed in [
            &["shared"][..],
            &["alpha"][..],
            &["shared", "alpha"][..],
            &["shared", "alpha", "beta-latest"][..],
        ] {
            let c = capabilities(&s, Some(&caller(allowed)));
            let ids: Vec<_> = c.models.iter().map(|m| m.id.as_str()).collect();
            let mut unique = ids.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(ids.len(), unique.len(), "{allowed:?}: {ids:?}");
            for m in &c.models {
                let reached = s.config.current().route(&m.id).unwrap().model.clone();
                for alias in &m.aliases {
                    assert_eq!(
                        s.config.current().route(alias).unwrap().model,
                        reached,
                        "{allowed:?}: {alias}"
                    );
                }
            }
        }
        let c = capabilities(&s, Some(&caller(&["shared", "alpha"])));
        assert_eq!(c.models.len(), 1);
        assert_eq!(c.models[0].id, "alpha");
        assert_eq!(c.models[0].aliases, vec!["shared"]);
        let c = capabilities(&s, Some(&caller(&["shared", "alpha", "beta-latest"])));
        let ids: Vec<_> = c.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["alpha", "beta-latest"]);
    }

    /// Models of each family on API dialects that are not their own, and one
    /// with both a Codex HTTP OAuth tier and a Chat API tier.
    const DIALECTS: &str = r#"
[[accounts]]
id = "cx-oauth"
provider = "codex"
http_oauth_enabled = true

[[api_providers]]
id = "chat"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/v1"

[[api_providers]]
id = "anth"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9"

[[api_providers]]
id = "resp"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9/v1"

[[models]]
model = "llama-4-anthropic"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["anth"] }

[[models]]
model = "llama-4-responses"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["resp"] }

[[models]]
model = "gpt-6-chat"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "claude-opus-responses"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["resp"] }

[[models]]
model = "gpt-6-codex-chat"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", accounts = ["cx-oauth"] }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }
"#;

    #[test]
    fn api_dialects_set_wires_for_other_families() {
        let s = state(DIALECTS);
        let c = capabilities(&s, None);
        let m = model(&c, "llama-4-anthropic");
        assert!(m.http_tools_supported);
        assert_eq!(m.wires, vec!["anthropic", "openai_chat"]);
        assert_eq!(
            m.recommended_harnesses,
            vec!["claude-code", "opencode", "pi"]
        );
        let m = model(&c, "llama-4-responses");
        assert!(m.http_tools_supported);
        assert_eq!(m.wires, vec!["openai_responses", "openai_chat"]);
        assert_eq!(
            m.recommended_harnesses,
            vec!["codex", "opencode", "pi", "muse"]
        );
    }

    /// Muse is listed with a target that speaks the Responses API natively,
    /// whatever serves beside it, and where Chat providers alone serve.
    #[test]
    fn muse_with_a_native_responses_target_or_chat_alone() {
        let s = state(DIALECTS);
        let row = |c: &Capabilities, id: &str| {
            let m = model(c, id);
            (m.wires.clone(), m.recommended_harnesses.clone())
        };
        let openai = (
            vec!["openai_responses", "openai_chat"],
            vec!["codex", "opencode", "pi", "muse"],
        );
        let c = capabilities(&s, None);
        // The router translates for a Chat provider.
        assert_eq!(row(&c, "gpt-6-chat"), openai);
        // Any family on a Responses provider gets both.
        assert_eq!(
            row(&c, "claude-opus-responses"),
            (
                vec!["anthropic", "openai_responses", "openai_chat"],
                vec!["claude-code", "codex", "opencode", "pi", "muse"]
            )
        );
        // One native target is enough, whatever the other tiers speak...
        assert_eq!(row(&c, "gpt-6-codex-chat"), openai);
        // ...and so is Chat alone, once subscriptions are refused.
        s.set_subscription_gate(Arc::new(|| Some("refused".to_string())));
        let c = capabilities(&s, None);
        assert_eq!(row(&c, "gpt-6-codex-chat"), openai);
    }

    /// A Responses target that cannot serve now leaves the hint as it is
    /// beside a Chat provider that can: natively or translated, Muse works.
    #[test]
    fn muse_beside_chat_when_the_native_target_is_out_of_service() {
        let base = |native: &str| {
            format!(
                r#"
{native}
[[api_providers]]
id = "chat"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/v1"
[[models]]
model = "gpt-6-mixed"
"#
            )
        };
        let provider = |more: &str| {
            base(&format!(
                "[[api_providers]]\nid = \"resp\"\ndialect = \"openai_responses\"\n\
                 base_url = \"http://127.0.0.1:9/v1\"\n{more}"
            )) + "[[models.tiers]]\n\
                  target = { kind = \"api_provider_pool\", providers = [\"resp\", \"chat\"] }"
        };
        let account = |more: &str| {
            base(&format!(
                "[[accounts]]\nid = \"cx\"\nprovider = \"codex\"\nhttp_oauth_enabled = true\n{more}"
            )) + "[[models.tiers]]\n\
                  target = { kind = \"subscription_pool\", provider = \"codex\" }\n\
                  [[models.tiers]]\n\
                  target = { kind = \"api_provider_pool\", providers = [\"chat\"] }"
        };
        let hint = |s: &ProxyState| {
            let c = capabilities(s, None);
            let m = model(&c, "gpt-6-mixed");
            assert_eq!(m.wires, vec!["openai_responses", "openai_chat"]);
            m.recommended_harnesses.clone()
        };
        let with = vec!["codex", "opencode", "pi", "muse"];

        assert_eq!(hint(&state(&provider(""))), with);
        assert_eq!(hint(&state(&provider("enabled = false"))), with);
        assert_eq!(hint(&state(&provider("monthly_cap_usd = 0.0"))), with);

        assert_eq!(hint(&state(&account(""))), with);
        assert_eq!(hint(&state(&account("enabled = false"))), with);
        let s = state(&account(""));
        s.db.upsert_account("cx", SubscriptionProvider::Codex, "", "needs_signin")
            .unwrap();
        assert_eq!(hint(&s), with);
    }

    /// Routes that only Chat providers serve, and the same models beside each
    /// other kind of tier.
    const CHAT_ONLY: &str = r#"
[[accounts]]
id = "cc"
provider = "claude_code"

[[accounts]]
id = "cx-oauth"
provider = "codex"
http_oauth_enabled = true

[[accounts]]
id = "cx-acp"
provider = "codex"

[[accounts]]
id = "ag"
provider = "antigravity"

[[api_providers]]
id = "chat"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/v1"

[[api_providers]]
id = "chat2"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/second/v1"

[[api_providers]]
id = "resp"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9/v1"

[[api_providers]]
id = "anth"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9"

[[api_providers]]
id = "gem"
dialect = "gemini_native"
base_url = "http://127.0.0.1:9"

[[api_providers]]
id = "resp-off"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9/v1"
enabled = false

[[api_providers]]
id = "anth-off"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9"
enabled = false

[[api_providers]]
id = "gem-off"
dialect = "gemini_native"
base_url = "http://127.0.0.1:9"
enabled = false

[[models]]
model = "glm-5.3"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "z-ai/glm-5.3"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat", "chat2"] }

[[models]]
model = "moonshotai/kimi-k3"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat2"] }

[[models]]
model = "deepseek/deepseek-v4.1-flash"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "glm-beside-off"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["resp-off", "chat", "gem-off"] }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["anth-off"] }

[[models]]
model = "x-ai/grok-chat"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "grok-responses"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["resp"] }

[[models]]
model = "grok-anthropic"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["anth"] }

[[models]]
model = "grok-chat-and-claude-code"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }

[[models]]
model = "grok-off"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["resp-off"] }

[[models]]
model = "gpt-6-chat"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "claude-opus-chat"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "google/gemini-4-chat"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "glm-and-claude-code"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }

[[models]]
model = "glm-and-antigravity"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "antigravity" }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "glm-and-codex"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", accounts = ["cx-oauth"] }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "glm-and-codex-acp"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", accounts = ["cx-acp"] }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "gpt-and-codex-acp"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex", accounts = ["cx-acp"] }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "glm-and-anthropic"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat", "anth"] }

[[models]]
model = "glm-and-gemini"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["gem"] }

[[models]]
model = "glm-and-responses"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat", "resp"] }

[[models]]
model = "glm-image"
image_generation = true
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "glm-off"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["resp-off"] }
"#;

    /// `(wires, recommended_harnesses)` of model `id`.
    fn lists(s: &ProxyState, id: &str) -> (Vec<&'static str>, Vec<&'static str>) {
        let c = capabilities(s, None);
        let m = model(&c, id);
        (m.wires.clone(), m.recommended_harnesses.clone())
    }

    #[test]
    fn chat_providers_alone_list_responses_and_muse() {
        let s = state(CHAT_ONLY);
        // No `codex`: its hosted `web_search` is not for a Chat provider.
        let translated = (
            vec!["openai_responses", "openai_chat"],
            vec!["opencode", "pi", "muse"],
        );
        for id in [
            "glm-5.3",
            // Two Chat providers in one tier, then in two.
            "z-ai/glm-5.3",
            "moonshotai/kimi-k3",
            "deepseek/deepseek-v4.1-flash",
            // A disabled provider of another dialect is no tier.
            "glm-beside-off",
        ] {
            assert_eq!(ModelFamily::classify(id), ModelFamily::Other, "{id}");
            assert_eq!(lists(&s, id), translated, "{id}");
        }
        assert_eq!(
            lists(&s, "gpt-6-chat"),
            (
                vec!["openai_responses", "openai_chat"],
                vec!["codex", "opencode", "pi", "muse"]
            )
        );
    }

    /// Grok CLI is listed last, for Grok models with an HTTP target only.
    #[test]
    fn grok_routes_list_the_grok_harness_last() {
        let s = state(CHAT_ONLY);
        for (id, wires, harnesses) in [
            (
                "grok-responses",
                vec!["openai_responses", "openai_chat"],
                vec!["codex", "opencode", "pi", "muse", "grok"],
            ),
            (
                "x-ai/grok-chat",
                vec!["openai_responses", "openai_chat"],
                vec!["opencode", "pi", "muse", "grok"],
            ),
            (
                "grok-anthropic",
                vec!["anthropic", "openai_chat"],
                vec!["claude-code", "opencode", "pi", "grok"],
            ),
            (
                "grok-chat-and-claude-code",
                vec!["openai_chat"],
                vec!["opencode", "pi", "grok"],
            ),
            ("grok-off", vec![], vec![]),
        ] {
            assert_eq!(lists(&s, id), (wires, harnesses), "{id}");
        }
        for m in &capabilities(&s, None).models {
            assert_eq!(
                m.recommended_harnesses.contains(&"grok"),
                m.id.contains("grok") && m.id != "grok-off",
                "{}",
                m.id
            );
        }
    }

    #[test]
    fn other_routes_with_a_chat_provider_list_what_they_did() {
        let s = state(CHAT_ONLY);
        for (id, wires, harnesses) in [
            (
                "claude-opus-chat",
                vec!["anthropic", "openai_chat"],
                vec!["claude-code", "opencode", "pi"],
            ),
            (
                "google/gemini-4-chat",
                vec!["openai_chat"],
                vec!["opencode", "pi"],
            ),
            (
                "glm-and-claude-code",
                vec!["openai_chat"],
                vec!["opencode", "pi"],
            ),
            (
                "glm-and-antigravity",
                vec!["openai_chat", "antigravity_grant"],
                vec!["antigravity", "opencode", "pi"],
            ),
            (
                "glm-and-codex",
                vec!["openai_responses", "openai_chat"],
                vec!["codex", "opencode", "pi", "muse"],
            ),
            (
                "glm-and-codex-acp",
                vec!["openai_chat"],
                vec!["opencode", "pi"],
            ),
            // The family's wire, but a tier Muse's tools cannot use.
            (
                "gpt-and-codex-acp",
                vec!["openai_responses", "openai_chat"],
                vec!["codex", "opencode", "pi"],
            ),
            (
                "glm-and-anthropic",
                vec!["anthropic", "openai_chat"],
                vec!["claude-code", "opencode", "pi"],
            ),
            (
                "glm-and-gemini",
                vec!["openai_chat"],
                vec!["opencode", "pi"],
            ),
            (
                "glm-and-responses",
                vec!["openai_responses", "openai_chat"],
                vec!["codex", "opencode", "pi", "muse"],
            ),
            ("glm-image", vec![], vec![]),
            ("glm-off", vec![], vec![]),
        ] {
            assert_eq!(lists(&s, id), (wires, harnesses), "{id}");
        }
    }

    /// A mixed route is Chat's alone while its subscription is refused or its
    /// account waits for a sign-in, and mixed again after.
    #[test]
    fn a_mixed_route_follows_its_subscription_in_and_out() {
        let mixed = (vec!["openai_chat"], vec!["opencode", "pi"]);
        let alone = (
            vec!["openai_responses", "openai_chat"],
            vec!["opencode", "pi", "muse"],
        );
        let s = state(CHAT_ONLY);
        let id = "glm-and-claude-code";
        assert_eq!(lists(&s, id), mixed);

        s.set_subscription_gate(Arc::new(|| Some("refused".to_string())));
        assert_eq!(lists(&s, id), alone);
        s.set_subscription_gate(Arc::new(|| None));
        assert_eq!(lists(&s, id), mixed);

        for (status, want) in [("needs_signin", &alone), ("active", &mixed)] {
            s.db.upsert_account("cc", SubscriptionProvider::ClaudeCode, "", status)
                .unwrap();
            assert_eq!(lists(&s, id), *want, "{status}");
        }

        s.router
            .quotas()
            .upsert(pill_router_core::quota::AccountQuota::new(
                "cc",
                SubscriptionProvider::ClaudeCode,
                chrono::Utc::now(),
            ));
        for (needs_signin, want) in [(true, &alone), (false, &mixed)] {
            s.router.quotas().set_flags("cc", Some(needs_signin), None);
            assert_eq!(lists(&s, id), *want, "{needs_signin}");
        }
    }

    /// A client that keeps OpenCode and Pi on Chat by `input.tiers` agrees
    /// with `wires`: the Responses wire of a model that is not OpenAI's comes
    /// from a target that speaks it, or every tier is a Chat provider.
    #[test]
    fn a_translated_responses_wire_agrees_with_the_input_tiers() {
        let mut translated = 0;
        for toml in SHARED {
            for refused in [false, true] {
                let s = state(toml);
                if refused {
                    s.set_subscription_gate(Arc::new(|| Some("refused".to_string())));
                }
                let cfg = s.config.current();
                for m in &capabilities(&s, None).models {
                    let route = cfg.route(&m.id).unwrap();
                    if !m.wires.contains(&"openai_responses")
                        || ModelFamily::classify(&route.model) == ModelFamily::Openai
                    {
                        continue;
                    }
                    let native = route.tiers.iter().any(|t| match &t.target {
                        TierTarget::SubscriptionPool {
                            provider, accounts, ..
                        } => {
                            !refused
                                && *provider == SubscriptionProvider::Codex
                                && cfg.accounts.iter().any(|a| {
                                    a.provider == *provider
                                        && a.enabled
                                        && a.http_oauth_enabled
                                        && (accounts.is_empty() || accounts.contains(&a.id))
                                })
                        }
                        TierTarget::ApiProviderPool { providers } => providers
                            .iter()
                            .filter_map(|id| cfg.api_provider(id))
                            .any(|p| p.enabled && p.dialect == ApiDialect::OpenaiResponses),
                    });
                    if native {
                        continue;
                    }
                    translated += 1;
                    let tiers = &m.input.as_ref().expect("input").tiers;
                    assert!(!tiers.is_empty(), "{}", m.id);
                    for t in tiers {
                        assert_eq!(
                            (t.kind, t.dialect),
                            ("api", Some("openai_chat")),
                            "{}: {t:?}",
                            m.id
                        );
                    }
                }
            }
        }
        assert!(translated > 0);
    }

    /// The fixtures the rules that hold for every route are checked on.
    const SHARED: [&str; 6] = [BASE, DIALECTS, CHAT_ONLY, LEARNED, MEDIA, KINDS];

    /// Every recommended client can use one of the model's wires, and each
    /// list keeps the same order.
    #[test]
    fn recommended_harnesses_match_wires_on_the_shared_fixtures() {
        const ORDER: [&str; 7] = [
            "claude-code",
            "codex",
            "antigravity",
            "opencode",
            "pi",
            "muse",
            "grok",
        ];
        for toml in SHARED {
            for refused in [false, true] {
                let s = state(toml);
                if refused {
                    s.set_subscription_gate(Arc::new(|| Some("refused".to_string())));
                }
                for m in &capabilities(&s, None).models {
                    for h in &m.recommended_harnesses {
                        let wire = match *h {
                            "claude-code" => "anthropic",
                            "codex" | "muse" => "openai_responses",
                            "antigravity" => "antigravity_grant",
                            "opencode" | "pi" | "grok" => "openai_chat",
                            other => panic!("{}: unknown harness {other}", m.id),
                        };
                        assert!(m.wires.contains(&wire), "{}: {h} without {wire}", m.id);
                    }
                    let in_order: Vec<_> = ORDER
                        .into_iter()
                        .filter(|h| m.recommended_harnesses.contains(h))
                        .collect();
                    assert_eq!(m.recommended_harnesses, in_order, "{}", m.id);
                }
            }
        }
    }

    #[test]
    fn account_checks_are_memoized_per_request() {
        let s = state(BASE);
        let usable = UsableAccounts::new(&s);
        let cfg = s.config.current();
        let ag1 = cfg.account("ag1").unwrap();
        assert!(usable.check(ag1));
        // A later change is not seen within the same request...
        s.db.upsert_account("ag1", SubscriptionProvider::Antigravity, "", "disabled")
            .unwrap();
        assert!(usable.check(ag1));
        assert_eq!(usable.seen.borrow().len(), 1);
        // ...but the next request reads it.
        assert!(!UsableAccounts::new(&s).check(ag1));
    }

    fn state_at(toml: &str, clock: pill_router_core::SharedClock) -> ProxyState {
        let cfg = RouterConfig::parse(toml).expect("config");
        let config = ConfigStore::new(cfg, None).unwrap();
        let db = Database::open_in_memory().unwrap();
        let vault = Arc::new(Vault::new(MasterKey::generate()));
        let router = Arc::new(ModelPoolRouter::new(clock.clone()));
        ProxyState::new(ProxyDeps::new(config, router, db, vault, clock))
    }

    const LEARNED: &str = r#"
[[api_providers]]
id = "ladder-prov-a"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/ladder-a/v1"
model_aliases = { "learned" = "upstream-learned-a" }

[[api_providers]]
id = "ladder-prov-b"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/ladder-b/v1"

[[api_providers]]
id = "ladder-prov-off"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/ladder-off/v1"
enabled = false

[[api_providers]]
id = "ladder-prov-disc"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/ladder-disc/v1"
[api_providers.discovery]
enabled = true

[[models]]
model = "learned"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["ladder-prov-a", "ladder-prov-off"] }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["ladder-prov-b"] }

[[models]]
model = "pinned"
efforts = ["high", "low"]
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["ladder-prov-b"] }

[[models]]
model = "discovered"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["ladder-prov-disc"] }

[[models]]
model = "default-listed"
default_effort = "high"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["ladder-prov-b"] }

[[models]]
model = "default-unlisted"
default_effort = "medium"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["ladder-prov-b"] }

[[models]]
model = "off-only"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["ladder-prov-off"] }
"#;

    #[test]
    fn learned_efforts_fill_in_only_after_explicit_and_discovered() {
        use pill_router_core::catalog::{DiscoveredModel, DiscoveredSourceKind};
        let t0 = chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 1, 1, 0, 0, 0).unwrap();
        let clock = Arc::new(pill_router_core::ManualClock::new(t0));
        let s = state_at(LEARNED, clock.clone());
        let rev = s.config.revision();
        let memo = &s.effort_clamp_memo;
        let learn = |prov: &str, model: &str, ladder: &[&str]| {
            assert!(memo.record(prov, model, "medium", "high", ladder, t0, rev));
        };
        // Keyed by the provider's upstream model id.
        learn("ladder-prov-a", "upstream-learned-a", &["high", "low"]);
        learn("ladder-prov-a", "learned", &["ultra"]);
        learn("ladder-prov-b", "learned", &["max", "none", "high"]);
        // A disabled provider's ladder never shows.
        learn("ladder-prov-off", "learned", &["xhigh"]);
        learn("ladder-prov-off", "off-only", &["xhigh"]);
        // Explicit and discovered efforts win.
        learn("ladder-prov-b", "pinned", &["max"]);
        learn("ladder-prov-disc", "discovered", &["max"]);
        for m in ["default-listed", "default-unlisted"] {
            learn("ladder-prov-b", m, &["none", "low", "high", "xhigh", "max"]);
        }
        s.router.catalog().upsert_models([DiscoveredModel {
            source_kind: DiscoveredSourceKind::ApiProvider,
            source_id: "ladder-prov-disc".into(),
            origin: Default::default(),
            model_id: "discovered".into(),
            display_name: None,
            image_generation: false,
            efforts: vec!["low".into(), "medium".into()],
            default_effort: Some("medium".into()),
            speeds: Vec::new(),
            default_speed: None,
            context_window: None,
            first_seen_at: t0,
            last_seen_at: t0,
        }]);

        let c = capabilities(&s, None);
        let m = |id: &str| model(&c, id).clone();
        // Union across enabled providers, canonical order, no default.
        assert_eq!(m("learned").efforts, vec!["none", "low", "high", "max"]);
        assert_eq!(m("learned").default_effort, None);
        assert!(m("off-only").efforts.is_empty());
        assert_eq!(m("pinned").efforts, vec!["low", "high"]);
        assert_eq!(m("discovered").efforts, vec!["low", "medium"]);
        assert_eq!(m("discovered").default_effort.as_deref(), Some("medium"));
        // An explicit default applies when the learned ladder lists it.
        assert_eq!(
            m("default-listed").efforts,
            vec!["none", "low", "high", "xhigh", "max"]
        );
        assert_eq!(m("default-listed").default_effort.as_deref(), Some("high"));
        assert_eq!(m("default-unlisted").default_effort, None);
        // The compatibility entry point reads the same.
        let cfg = s.config.current();
        let route = cfg.models.iter().find(|r| r.model == "learned").unwrap();
        assert_eq!(
            route_efforts(&s, &cfg, route).0,
            vec!["none", "low", "high", "max"]
        );

        // Nothing about providers, their URLs or upstream ids leaks.
        let text = serde_json::to_string(&c).unwrap();
        for leak in ["ladder-prov", "127.0.0.1", "upstream-learned"] {
            assert!(!text.contains(leak), "{leak} in {text}");
        }
        // Reading changed nothing.
        assert_eq!(memo.ladders_len(), 9);
    }

    #[test]
    fn learned_efforts_expire_and_a_reload_hides_them() {
        use crate::state::EFFORT_CLAMP_MEMO_TTL_SECS;
        let t0 = chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 1, 1, 0, 0, 0).unwrap();
        let clock = Arc::new(pill_router_core::ManualClock::new(t0));
        let s = state_at(LEARNED, clock.clone());
        let ladder = ["none", "low", "high", "xhigh", "max"];
        s.effort_clamp_memo.record(
            "ladder-prov-b",
            "learned",
            "medium",
            "high",
            &ladder,
            t0,
            s.config.revision(),
        );
        let efforts = |s: &ProxyState| model(&capabilities(s, None), "learned").efforts.clone();
        assert_eq!(efforts(&s), ladder);
        clock.advance(chrono::Duration::seconds(EFFORT_CLAMP_MEMO_TTL_SECS - 1));
        assert_eq!(efforts(&s), ladder);
        clock.advance(chrono::Duration::seconds(1));
        assert!(efforts(&s).is_empty());

        // Learned again, then the configuration is reloaded: hidden at once,
        // before any request catches the memo up.
        s.effort_clamp_memo.record(
            "ladder-prov-b",
            "learned",
            "medium",
            "high",
            &ladder,
            s.router.now(),
            s.config.revision(),
        );
        assert_eq!(efforts(&s), ladder);
        s.config
            .replace(RouterConfig::parse(LEARNED).unwrap())
            .unwrap();
        assert!(efforts(&s).is_empty());
        assert_eq!(s.effort_clamp_memo.ladders_len(), 1);
    }

    const MEDIA: &str = r#"
[[accounts]]
id = "cc-oauth"
provider = "claude_code"
http_oauth_enabled = true

[[accounts]]
id = "cc-acp"
provider = "claude_code"

[[api_providers]]
id = "anth"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9"
[api_providers.input_modalities]
"claude-*" = ["text", "image", "pdf"]

[[api_providers]]
id = "gem"
dialect = "gemini_native"
base_url = "http://127.0.0.1:9"

[[models]]
model = "claude-doc"
input_modalities = ["text", "image", "pdf", "audio"]
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["anth", "gem"] }

[[models]]
model = "text-only"
input_modalities = ["text"]
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["gem"] }

[[models]]
model = "gemini-image"
image_generation = true
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["gem"] }
"#;

    #[test]
    fn input_block_lists_tiers_and_what_every_wire_carries() {
        let s = state(MEDIA);
        let c = capabilities(&s, None);
        let input = model(&c, "claude-doc").input.clone().expect("input");
        assert_eq!(input.limits.inline_max_bytes, 48 * 1024 * 1024);
        // W2: a translation carries PDFs to the Claude tiers from every
        // wire (Anthropic `document`), and Gemini takes audio too. The
        // Claude Code harness (`cc-acp`) has no `acp_input_modalities`,
        // so it adds nothing beyond text and images.
        assert_eq!(
            input.modalities.names(),
            vec!["text", "image", "pdf", "audio"]
        );
        assert_eq!(input.mime.get("pdf"), Some(&vec!["application/pdf"]));
        let v = serde_json::to_value(&input).unwrap();
        assert_eq!(
            v,
            json!({
                "modalities": ["text", "image", "pdf", "audio"],
                "limits": {"inline_max_bytes": 50331648},
                "mime": {"pdf": ["application/pdf"]},
                "tiers": [
                    {"kind": "subscription", "provider": "claude_code",
                     "modalities": ["text", "image", "pdf"], "source": "config"},
                    {"kind": "api", "provider": "api:anthropic", "dialect": "anthropic_messages",
                     "modalities": ["text", "image", "pdf"], "source": "config"},
                    {"kind": "api", "provider": "api:gemini", "dialect": "gemini_native",
                     "modalities": ["text", "image", "pdf", "audio"], "source": "config"}
                ]
            })
        );
        // A route listing no `image` drops it; no list at all is `static`.
        let t = model(&c, "text-only").input.clone().unwrap();
        assert_eq!(t.modalities.names(), vec!["text"]);
        assert_eq!(t.tiers[0].source, ModalitySource::Config);
        assert_eq!(
            serde_json::to_value(model(&c, "claude-doc")).unwrap()["tier_kinds"],
            json!(["subscription", "api"])
        );
        // Image generation routes have no input block, but do have
        // `tier_kinds`.
        let v = serde_json::to_value(model(&c, "gemini-image")).unwrap();
        assert!(v.get("input").is_none(), "{v}");
        assert_eq!(v["tier_kinds"], json!(["api"]));
        // A reload never changes the enforced body limit, so the advertised
        // cap stays what is enforced.
        s.config
            .update(|c| {
                c.server.max_body_bytes = 4096;
                Ok(())
            })
            .unwrap();
        let c = capabilities(&s, None);
        let input = model(&c, "claude-doc").input.clone().unwrap();
        assert_eq!(input.limits.inline_max_bytes, 48 * 1024 * 1024);
    }

    #[test]
    fn input_tiers_carry_the_harness_hint_once_known() {
        let s = state(BASE);
        s.router.prompt_caps().set(
            "cc-oauth",
            pill_router_core::modality::PromptCaps {
                image: true,
                audio: false,
                embedded_context: true,
            },
        );
        let c = capabilities(&s, None);
        let input = model(&c, "claude-opus-5-5").input.clone().unwrap();
        assert_eq!(input.tiers.len(), 1);
        let tier = serde_json::to_value(&input.tiers[0]).unwrap();
        assert_eq!(
            tier,
            json!({"kind": "subscription", "provider": "claude_code",
                   "modalities": ["text", "image"], "source": "static",
                   "advertised": ["image"]})
        );
        // No harness has initialized for the Codex route: no hint.
        let input = model(&c, "gpt-6-codex").input.clone().unwrap();
        assert!(
            serde_json::to_value(&input.tiers[0])
                .unwrap()
                .get("advertised")
                .is_none()
        );
    }

    const KINDS: &str = r#"
[[accounts]]
id = "cc"
provider = "claude_code"

[[accounts]]
id = "cx"
provider = "codex"

[[api_providers]]
id = "chat"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/v1"

[[api_providers]]
id = "resp"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9/v1"

[[api_providers]]
id = "off"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9"
enabled = false

[[models]]
model = "sub-only"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }

[[models]]
model = "api-only"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "sub-then-api"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }

[[models]]
model = "api-then-sub"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }

[[models]]
model = "sub-then-off"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["off"] }

[[models]]
model = "off-only"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["off"] }

[[models]]
model = "mixed"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["off", "chat"] }
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["resp", "chat"] }
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex" }

[[models]]
model = "image-api"
image_generation = true
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat"] }
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }
"#;

    /// `input.tiers[].kind`, deduplicated in first-seen order.
    fn input_kinds(m: &ModelCapabilities) -> Vec<&'static str> {
        let mut out: Vec<&'static str> = Vec::new();
        for t in &m.input.as_ref().expect("input").tiers {
            if !out.contains(&t.kind) {
                out.push(t.kind);
            }
        }
        out
    }

    /// Every non-image route's `tier_kinds` is its deduplicated
    /// `input.tiers[].kind`.
    fn assert_kinds_match_input(c: &Capabilities) {
        for m in c.models.iter().filter(|m| !m.image_generation) {
            assert_eq!(m.tier_kinds, input_kinds(m), "{}", m.id);
        }
    }

    #[test]
    fn tier_kinds_follow_usable_tiers_in_route_order() {
        let s = state(KINDS);
        let c = capabilities(&s, None);
        let kinds = |id: &str| model(&c, id).tier_kinds.clone();
        assert_eq!(kinds("sub-only"), vec!["subscription"]);
        assert_eq!(kinds("api-only"), vec!["api"]);
        assert_eq!(kinds("sub-then-api"), vec!["subscription", "api"]);
        assert_eq!(kinds("api-then-sub"), vec!["api", "subscription"]);
        // A disabled API provider is no tier.
        assert_eq!(kinds("sub-then-off"), vec!["subscription"]);
        assert_eq!(kinds("off-only"), Vec::<&str>::new());
        // The disabled provider leading the route does not count; `chat`
        // in the same pool does.
        assert_eq!(kinds("mixed"), vec!["api", "subscription"]);
        assert_eq!(model(&c, "mixed").input.as_ref().unwrap().tiers.len(), 4);
        assert_kinds_match_input(&c);

        // No usable tier: `[]`, still serialized.
        let v = serde_json::to_value(model(&c, "off-only")).unwrap();
        assert_eq!(v["tier_kinds"], json!([]));
        assert_eq!(v["input"]["tiers"], json!([]));

        // Image generation routes have `tier_kinds` but no `input`.
        let img = model(&c, "image-api");
        assert!(img.input.is_none());
        assert_eq!(img.tier_kinds, vec!["api", "subscription"]);
        let v = serde_json::to_value(img).unwrap();
        assert!(v.get("input").is_none(), "{v}");
        assert_eq!(v["tier_kinds"], json!(["api", "subscription"]));
    }

    #[test]
    fn tier_kinds_drop_refused_and_unusable_subscriptions() {
        // Subscriptions refused: only API tiers remain.
        let s = state(KINDS);
        s.set_subscription_gate(Arc::new(|| Some("refused".to_string())));
        let c = capabilities(&s, None);
        let kinds = |id: &str| model(&c, id).tier_kinds.clone();
        assert_eq!(kinds("sub-only"), Vec::<&str>::new());
        assert_eq!(kinds("sub-then-api"), vec!["api"]);
        assert_eq!(kinds("api-then-sub"), vec!["api"]);
        assert_eq!(kinds("mixed"), vec!["api"]);
        assert_eq!(kinds("image-api"), vec!["api"]);
        assert_kinds_match_input(&c);
        // A refused mixed route still lists its API kind, but is not
        // available: `tier_kinds` is what is set up, not what serves now.
        let mixed = model(&c, "mixed");
        assert!(!mixed.available);
        assert_eq!(mixed.tier_kinds, vec!["api"]);

        // The only Claude Code account needs sign-in: no subscription tier
        // for it; the Codex account still counts.
        let s = state(KINDS);
        s.db.upsert_account("cc", SubscriptionProvider::ClaudeCode, "", "needs_signin")
            .unwrap();
        let c = capabilities(&s, None);
        let kinds = |id: &str| model(&c, id).tier_kinds.clone();
        assert_eq!(kinds("sub-only"), Vec::<&str>::new());
        assert_eq!(kinds("sub-then-api"), vec!["api"]);
        assert_eq!(kinds("mixed"), vec!["api", "subscription"]);
        // Claude Code dropped, Codex stayed.
        let providers: Vec<&str> = model(&c, "mixed")
            .input
            .as_ref()
            .unwrap()
            .tiers
            .iter()
            .map(|t| t.provider.as_str())
            .collect();
        assert_eq!(
            providers,
            ["api:openai_chat", "api:openai_responses", "codex"]
        );
        assert_eq!(kinds("image-api"), vec!["api"]);
        assert_kinds_match_input(&c);
    }

    #[test]
    fn tier_kinds_match_input_on_the_shared_fixtures() {
        for toml in [BASE, MEDIA] {
            assert_kinds_match_input(&capabilities(&state(toml), None));
        }
        let c = capabilities(&state(BASE), None);
        assert_eq!(
            model(&c, "claude-sonnet-acp").tier_kinds,
            vec!["subscription"]
        );
        assert_eq!(
            model(&c, "gemini-4-hybrid").tier_kinds,
            vec!["subscription", "api"]
        );
        assert_eq!(model(&c, "llama-4").tier_kinds, vec!["api"]);
        assert_eq!(
            model(&c, "gemini-image").tier_kinds,
            vec!["subscription", "api"]
        );
    }
}
