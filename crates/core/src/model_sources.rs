//! Model sources: what one API provider, or one subscription provider, may
//! do with a model name on the shared list. One rule ([`SourceStates::of`])
//! decides it for the portal's lists and, under the config write lock, for
//! every add and remove.

use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::HashMap;

use crate::catalog::{DiscoveredSourceKind, ModelCatalog, ResolvedRoute, RouteSource};
use crate::config::{ApiProviderConfig, RouterConfig};
use crate::provider::SubscriptionProvider;
use crate::routing::{ModelRoute, RouteTier, RoutingStrategy, TierTarget};

/// Where models come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelSource {
    /// One custom API provider, by id.
    ApiProvider(String),
    /// All enabled accounts of one subscription provider together.
    Subscription(SubscriptionProvider),
}

impl ModelSource {
    pub fn kind(&self) -> DiscoveredSourceKind {
        match self {
            Self::ApiProvider(_) => DiscoveredSourceKind::ApiProvider,
            Self::Subscription(_) => DiscoveredSourceKind::Subscription,
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::ApiProvider(id) => id,
            Self::Subscription(p) => p.as_str(),
        }
    }

    /// Whether `t` draws on this source.
    fn in_tier(&self, t: &RouteTier) -> bool {
        match (self, &t.target) {
            (Self::ApiProvider(id), TierTarget::ApiProviderPool { providers }) => {
                providers.contains(id)
            }
            (Self::Subscription(p), TierTarget::SubscriptionPool { provider, .. }) => provider == p,
            _ => false,
        }
    }
}

/// What a source may do with a model name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceState {
    /// Routed plainly from this source: it can be removed.
    Added,
    /// No route has the name: it can be added.
    Available,
    /// Another route has it.
    Elsewhere,
}

impl SourceState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Available => "available",
            Self::Elsewhere => "elsewhere",
        }
    }
}

/// The route an API's model gets when it is added: one tier of this API
/// alone, asked for the model by the route's own name.
pub fn plain_api_route(provider: &str, model: &str) -> ModelRoute {
    ModelRoute {
        model: model.to_string(),
        aliases: Vec::new(),
        display_name: None,
        context_window: None,
        image_generation: false,
        efforts: Vec::new(),
        default_effort: None,
        speeds: Vec::new(),
        default_speed: None,
        input_modalities: None,
        tiers: vec![RouteTier {
            name: None,
            strategy: RoutingStrategy::StrictPriority,
            target: TierTarget::ApiProviderPool {
                providers: vec![provider.to_string()],
            },
        }],
    }
}

/// Whether the explicit route `r` is no more than [`plain_api_route`] of `p`
/// with details (a name, efforts, a context window, input types, the image
/// flag): nothing a remove would lose for good.
fn is_plain(r: &ModelRoute, p: &ApiProviderConfig) -> bool {
    let [tier] = r.tiers.as_slice() else {
        return false;
    };
    matches!(&tier.target, TierTarget::ApiProviderPool { providers } if *providers == [p.id.as_str()])
        // The default of an API tier, written out (as the portal does) or not.
        && tier.strategy.resolve(None) == RoutingStrategy::StrictPriority
        && tier.name.is_none()
        && r.aliases.is_empty()
        && r.speeds.is_empty()
        && r.default_speed.is_none()
        && p.upstream_model(&r.model) == r.model
}

/// The state of every model name for one source, from one config and one
/// look at the catalog.
pub struct SourceStates {
    source: ModelSource,
    routes: Vec<ResolvedRoute>,
    /// Route name or alias, to its place in `routes`.
    names: HashMap<String, usize>,
    /// Routed plainly from the source, by place in `routes`.
    plain: Vec<bool>,
    /// Upstream id a current route maps its own name to at this API, to the
    /// route's place.
    mapped: HashMap<String, usize>,
}

impl SourceStates {
    pub fn new(
        catalog: &ModelCatalog,
        cfg: &RouterConfig,
        source: ModelSource,
        now: DateTime<Utc>,
    ) -> Self {
        let routes = catalog.effective_models(cfg, now);
        let api = match &source {
            ModelSource::ApiProvider(id) => cfg.api_provider(id),
            ModelSource::Subscription(_) => None,
        };
        // As `RouterConfig::route` resolves: any route's name before any alias.
        let mut names = HashMap::new();
        for (i, r) in routes.iter().enumerate() {
            names.entry(r.route.model.clone()).or_insert(i);
        }
        for (i, r) in routes.iter().enumerate() {
            for a in &r.route.aliases {
                names.entry(a.clone()).or_insert(i);
            }
        }
        let mut plain = Vec::with_capacity(routes.len());
        let mut mapped = HashMap::new();
        for (i, r) in routes.iter().enumerate() {
            let here = r.route.tiers.iter().any(|t| source.in_tier(t));
            let upstream = api
                .filter(|_| here)
                .map(|p| p.upstream_model(&r.route.model))
                .filter(|u| *u != r.route.model);
            plain.push(match &r.source {
                RouteSource::Explicit => api.is_some_and(|p| is_plain(&r.route, p)),
                // A mapping is an edit by hand, to be kept.
                RouteSource::Discovered { .. } => here && upstream.is_none(),
                RouteSource::Wildcard { .. } => false,
            });
            if let Some(u) = upstream {
                mapped.entry(u.to_string()).or_insert(i);
            }
        }
        Self {
            source,
            routes,
            names,
            plain,
            mapped,
        }
    }

    pub fn source(&self) -> &ModelSource {
        &self.source
    }

    /// The state of `model`, and the route that has it.
    pub fn of(&self, model: &str) -> (SourceState, Option<&ResolvedRoute>) {
        if let Some(&i) = self.names.get(model) {
            let r = &self.routes[i];
            let state = if self.plain[i] && r.route.model == model {
                SourceState::Added
            } else {
                SourceState::Elsewhere
            };
            return (state, Some(r));
        }
        match self.mapped.get(model) {
            Some(&i) => (SourceState::Elsewhere, Some(&self.routes[i])),
            None => (SourceState::Available, None),
        }
    }

    /// Every route the source plainly has ([`SourceState::Added`]).
    pub fn added(&self) -> impl Iterator<Item = &ResolvedRoute> {
        self.routes
            .iter()
            .zip(&self.plain)
            .filter(|(_, plain)| **plain)
            .map(|(r, _)| r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::DiscoveredEntry;

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn cfg() -> RouterConfig {
        RouterConfig::parse(
            r#"
            [[accounts]]
            id = "cx-1"
            provider = "codex"
            [[accounts]]
            id = "cc-1"
            provider = "claude_code"

            [[api_providers]]
            id = "or"
            dialect = "openai_chat"
            base_url = "https://or.example.invalid/v1"
            model_aliases = { "nick" = "org/real", "gone" = "org/stale", "self" = "self", "renamed" = "org/other", "found" = "org/found-up", "gpt-9" = "org/unused" }
            [api_providers.discovery]
            enabled = true
            [[api_providers]]
            id = "two"
            dialect = "openai_chat"
            base_url = "https://two.example.invalid/v1"

            [[models]]
            model = "plain"
            display_name = "Plain"
            context_window = 1000
            input_modalities = ["text", "pdf"]
            efforts = ["low"]
            default_effort = "low"
            [[models.tiers]]
            strategy = "strict_priority"
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models]]
            model = "self"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models]]
            model = "nick"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["two", "or"] }
            [[models]]
            model = "renamed"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models]]
            model = "aliased"
            aliases = ["short"]
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models]]
            model = "two-tiers"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["two"] }
            [[models]]
            model = "named-tier"
            [[models.tiers]]
            name = "mine"
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models]]
            model = "other-order"
            [[models.tiers]]
            strategy = "lowest_cost"
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models]]
            model = "fast"
            speeds = ["standard"]
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models]]
            model = "sub-made"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "codex" }
            "#,
        )
        .unwrap()
    }

    fn catalog(rows: &[(DiscoveredSourceKind, &str, &str)]) -> ModelCatalog {
        let cat = ModelCatalog::new();
        cat.upsert_models(
            rows.iter()
                .map(|(k, s, m)| DiscoveredEntry::new(*m).into_row(*k, s, t0())),
        );
        cat
    }

    #[test]
    fn every_state_for_both_kinds_of_source() {
        use DiscoveredSourceKind::{ApiProvider, Subscription};
        use SourceState::{Added, Available, Elsewhere};
        let mut c = cfg();
        c.catalog.removed_models.insert("dropped".into());
        let cat = catalog(&[
            (Subscription, "cx-1", "gpt-9"),
            (Subscription, "cx-1", "dropped"),
            (Subscription, "cx-1", "plain"),
            (Subscription, "cc-1", "claude-9"),
            (ApiProvider, "or", "llama-9"),
            (ApiProvider, "or", "found"),
        ]);
        let check = |source: ModelSource, want: &[(&str, SourceState, Option<&str>)]| {
            let s = SourceStates::new(&cat, &c, source, t0());
            for (model, state, route) in want {
                let (got, by) = s.of(model);
                let by = by.map(|r| r.route.model.as_str());
                assert_eq!((got, by), (*state, *route), "{} {model}", s.source().id());
            }
        };
        check(
            ModelSource::ApiProvider("or".into()),
            &[
                ("plain", Added, Some("plain")),
                ("self", Added, Some("self")),
                ("llama-9", Added, Some("llama-9")),
                ("never-seen", Available, None),
                ("dropped", Available, None),
                // Its route maps the name to another id, and has that id.
                ("renamed", Elsewhere, Some("renamed")),
                ("org/other", Elsewhere, Some("renamed")),
                // So does a discovered one.
                ("found", Elsewhere, Some("found")),
                ("org/found-up", Elsewhere, Some("found")),
                // A mapping here says nothing about a subscription's route.
                ("org/unused", Available, None),
                ("nick", Elsewhere, Some("nick")),
                ("org/real", Elsewhere, Some("nick")),
                // The mapping's route is gone.
                ("org/stale", Available, None),
                ("aliased", Elsewhere, Some("aliased")),
                ("short", Elsewhere, Some("aliased")),
                ("two-tiers", Elsewhere, Some("two-tiers")),
                ("named-tier", Elsewhere, Some("named-tier")),
                ("other-order", Elsewhere, Some("other-order")),
                ("fast", Elsewhere, Some("fast")),
                ("gpt-9", Elsewhere, Some("gpt-9")),
                ("sub-made", Elsewhere, Some("sub-made")),
            ],
        );
        check(
            ModelSource::Subscription(SubscriptionProvider::Codex),
            &[
                ("gpt-9", Added, Some("gpt-9")),
                ("dropped", Available, None),
                ("claude-9", Elsewhere, Some("claude-9")),
                ("llama-9", Elsewhere, Some("llama-9")),
                ("plain", Elsewhere, Some("plain")),
                // An explicit route is edited, not removed.
                ("sub-made", Elsewhere, Some("sub-made")),
                // Another API's mapping says nothing about a subscription.
                ("org/real", Available, None),
            ],
        );
        let or = SourceStates::new(&cat, &c, ModelSource::ApiProvider("or".into()), t0());
        let added: Vec<_> = or.added().map(|r| r.route.model.as_str()).collect();
        assert_eq!(added, ["plain", "self", "llama-9"]);
        assert!(is_plain(
            &plain_api_route("or", "x"),
            c.api_provider("or").unwrap()
        ));
    }

    #[test]
    fn a_discovered_route_belongs_to_every_provider_in_its_tiers() {
        let c = cfg();
        // Codex lists a `claude-` name: Claude Code owns the first tier.
        let cat = catalog(&[(DiscoveredSourceKind::Subscription, "cx-1", "claude-9")]);
        for p in [
            SubscriptionProvider::Codex,
            SubscriptionProvider::ClaudeCode,
        ] {
            let s = SourceStates::new(&cat, &c, ModelSource::Subscription(p), t0());
            assert_eq!(s.of("claude-9").0, SourceState::Added, "{p}");
        }
        let s = SourceStates::new(
            &cat,
            &c,
            ModelSource::Subscription(SubscriptionProvider::Muse),
            t0(),
        );
        assert_eq!(s.of("claude-9").0, SourceState::Elsewhere);
    }
}
