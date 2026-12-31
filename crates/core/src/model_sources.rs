//! Model sources: what one API provider, or one subscription provider, may
//! do with a model name on the shared list. One rule ([`SourceStates::of`])
//! decides it for the portal's lists and, under the config write lock, for
//! every add and remove.

use chrono::{DateTime, Utc};
use serde::Serialize;
use std::cell::LazyCell;
use std::collections::{BTreeMap, HashMap};

use crate::catalog::{
    DiscoveredEntry, DiscoveredSourceKind, ModelCatalog, ResolvedRoute, RouteSource,
};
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

    /// What the source listed when it was last asked for discovery, by id,
    /// and when that was seen: a subscription's is what its enabled accounts
    /// list. A subscription adds back only a model on it.
    pub fn listed(
        &self,
        catalog: &ModelCatalog,
        cfg: &RouterConfig,
        now: DateTime<Utc>,
    ) -> BTreeMap<String, (DiscoveredEntry, DateTime<Utc>)> {
        catalog.listed_by(cfg, now, |kind, id| {
            kind == self.kind()
                && match self {
                    Self::ApiProvider(p) => p == id,
                    Self::Subscription(p) => cfg
                        .account(id)
                        .is_some_and(|a| a.enabled && a.provider == *p),
                }
        })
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
/// flag) and maybe a tier name, which only labels it: nothing else a remove
/// would lose for good.
fn is_plain(r: &ModelRoute, p: &ApiProviderConfig) -> bool {
    let [tier] = r.tiers.as_slice() else {
        return false;
    };
    matches!(&tier.target, TierTarget::ApiProviderPool { providers } if *providers == [p.id.as_str()])
        // The default of an API tier, written out (as the portal does) or not.
        && tier.strategy.resolve(None) == RoutingStrategy::StrictPriority
        && r.aliases.is_empty()
        && r.speeds.is_empty()
        && r.default_speed.is_none()
        && p.upstream_model(&r.model) == r.model
}

/// Whether two routes differ in nothing but their tiers' names, which only
/// label them. A default strategy equals the one it stands for.
fn same_but_tier_names(a: &ModelRoute, b: &ModelRoute) -> bool {
    let unnamed = |r: &ModelRoute| {
        let mut r = r.clone();
        for t in &mut r.tiers {
            t.name = None;
            t.strategy = t.strategy.resolve(match &t.target {
                TierTarget::SubscriptionPool { provider, .. } => Some(*provider),
                TierTarget::ApiProviderPool { .. } => None,
            });
        }
        r
    };
    unnamed(a) == unnamed(b)
}

/// The state of every model name for one source, from one config and the
/// catalog as it is now.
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
        let listed = LazyCell::new(|| source.listed(catalog, cfg, now));
        let mut plain = Vec::with_capacity(routes.len());
        let mut mapped = HashMap::new();
        for (i, r) in routes.iter().enumerate() {
            let here = r.route.tiers.iter().any(|t| source.in_tier(t));
            let upstream = api
                .filter(|_| here)
                .map(|p| p.upstream_model(&r.route.model))
                .filter(|u| *u != r.route.model);
            plain.push(match &r.source {
                RouteSource::Explicit => match &source {
                    // Once it is gone, no other route has the name.
                    ModelSource::ApiProvider(_) => {
                        api.is_some_and(|p| is_plain(&r.route, p))
                            && !cfg.another_routes_alias(&r.route.model)
                    }
                    // No more than discovery gives once it is gone, and an
                    // add from here brings back.
                    ModelSource::Subscription(_) => {
                        here && catalog
                            .discovered_under(cfg, &r.route.model, now)
                            .is_some_and(|d| same_but_tier_names(&r.route, &d.route))
                            && listed.contains_key(&r.route.model)
                    }
                },
                // A mapping is an edit by hand, to be kept.
                RouteSource::Discovered { .. } => here && upstream.is_none(),
                RouteSource::Wildcard { .. } => false,
            });
            if let Some(u) = upstream {
                mapped.entry(u.to_string()).or_insert(i);
            }
        }
        drop(listed);
        // An explicit route whose name another route is mapped to here could
        // not be added back once it is gone. (No mapping counts for a
        // subscription.) Only now are all the mappings known.
        for (plain, r) in plain.iter_mut().zip(&routes) {
            if r.source == RouteSource::Explicit && mapped.contains_key(&r.route.model) {
                *plain = false;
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
            model_aliases = { "nick" = "org/real", "gone" = "org/stale", "self" = "self", "renamed" = "org/other", "found" = "org/found-up", "gpt-9" = "org/unused", "maps-1" = "taken-1", "maps-2" = "taken-2", "maps-3" = "llama-9" }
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
            aliases = ["short", "shadowed", "shadowed-named"]
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models]]
            model = "shadowed"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models]]
            model = "shadowed-named"
            [[models.tiers]]
            name = "mine"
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
            model = "maps-1"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models]]
            model = "taken-1"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models]]
            model = "taken-2"
            [[models.tiers]]
            name = "mine"
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models]]
            model = "maps-2"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["or"] }
            [[models]]
            model = "maps-3"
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
                // `maps-3` is mapped to it, which a discovered route ignores.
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
                // Plain, but `aliased` would take the name after a remove.
                ("shadowed", Elsewhere, Some("shadowed")),
                ("shadowed-named", Elsewhere, Some("shadowed-named")),
                // Plain, but a route before it, or after it, is mapped to
                // its name: an add after a remove would be refused.
                ("taken-1", Elsewhere, Some("taken-1")),
                ("taken-2", Elsewhere, Some("taken-2")),
                ("two-tiers", Elsewhere, Some("two-tiers")),
                // A tier's name says nothing of where it goes.
                ("named-tier", Added, Some("named-tier")),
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
                // An explicit route discovery would not give.
                ("sub-made", Elsewhere, Some("sub-made")),
                // Another API's mapping says nothing about a subscription.
                ("org/real", Available, None),
            ],
        );
        let or = SourceStates::new(&cat, &c, ModelSource::ApiProvider("or".into()), t0());
        let added: Vec<_> = or.added().map(|r| r.route.model.as_str()).collect();
        assert_eq!(added, ["plain", "self", "named-tier", "llama-9"]);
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

    /// The state of `model` for the subscription `p`.
    fn sub_state(
        cat: &ModelCatalog,
        c: &RouterConfig,
        p: SubscriptionProvider,
        model: &str,
    ) -> SourceState {
        SourceStates::new(cat, c, ModelSource::Subscription(p), t0())
            .of(model)
            .0
    }

    /// The explicit route equal to the one discovery gives a Codex `gpt-9`.
    fn as_discovered() -> ModelRoute {
        serde_json::from_value(serde_json::json!({
            "model": "gpt-9",
            "tiers": [{"target": {
                "kind": "subscription_pool", "provider": "codex", "harness_model": "gpt-9"
            }}]
        }))
        .unwrap()
    }

    #[test]
    fn an_explicit_subscription_route_equal_to_discoverys_is_added() {
        use SourceState::{Added, Elsewhere};
        use SubscriptionProvider::{ClaudeCode, Codex};
        let cat = catalog(&[(DiscoveredSourceKind::Subscription, "cx-1", "gpt-9")]);
        for name in [None, Some("mine")] {
            for strategy in [
                RoutingStrategy::OptimalDefault,
                // What the default stands for on Codex.
                RoutingStrategy::Soonest7dReset,
            ] {
                let mut c = cfg();
                let mut r = as_discovered();
                r.tiers[0].name = name.map(str::to_string);
                r.tiers[0].strategy = strategy;
                c.models.push(r);
                let what = format!("{name:?} {strategy:?}");
                assert_eq!(sub_state(&cat, &c, Codex, "gpt-9"), Added, "{what}");
                assert_eq!(
                    sub_state(&cat, &c, ClaudeCode, "gpt-9"),
                    Elsewhere,
                    "{what}"
                );
                let api = ModelSource::ApiProvider("or".into());
                let api = SourceStates::new(&cat, &c, api, t0());
                assert_eq!(api.of("gpt-9").0, Elsewhere, "{what}");
            }
        }
    }

    #[test]
    fn an_explicit_subscription_route_with_any_difference_is_elsewhere() {
        type Edit = fn(&mut ModelRoute);
        type ConfigEdit = fn(&mut RouterConfig);
        fn pool(r: &mut ModelRoute) -> (&mut Vec<String>, &mut Option<String>) {
            match &mut r.tiers[0].target {
                TierTarget::SubscriptionPool {
                    accounts,
                    harness_model,
                    ..
                } => (accounts, harness_model),
                TierTarget::ApiProviderPool { .. } => unreachable!(),
            }
        }
        let cat = catalog(&[(DiscoveredSourceKind::Subscription, "cx-1", "gpt-9")]);
        let state = |c: &RouterConfig| sub_state(&cat, c, SubscriptionProvider::Codex, "gpt-9");
        let edits: [(&str, Edit); 15] = [
            ("alias", |r| r.aliases = vec!["short".into()]),
            ("display name", |r| r.display_name = Some("Nine".into())),
            ("context window", |r| r.context_window = Some(9)),
            ("image flag", |r| r.image_generation = true),
            ("efforts", |r| r.efforts = vec!["low".into()]),
            ("default effort", |r| r.default_effort = Some("low".into())),
            ("speeds", |r| r.speeds = vec!["standard".into()]),
            ("default speed", |r| {
                r.default_speed = Some("standard".into())
            }),
            ("input types", |r| {
                r.input_modalities = Some(vec![crate::Modality::Text])
            }),
            ("strategy", |r| {
                r.tiers[0].strategy = RoutingStrategy::MostRemaining
            }),
            ("accounts", |r| *pool(r).0 = vec!["cx-1".into()]),
            ("harness model", |r| *pool(r).1 = Some("gpt-8".into())),
            ("no harness model", |r| *pool(r).1 = None),
            ("same tier twice", |r| r.tiers.push(r.tiers[0].clone())),
            ("API tier behind", |r| {
                r.tiers.extend(plain_api_route("or", "gpt-9").tiers)
            }),
        ];
        for (what, edit) in edits {
            let mut c = cfg();
            c.models.push(as_discovered());
            assert_eq!(state(&c), SourceState::Added, "{what}");
            edit(c.models.last_mut().unwrap());
            assert_eq!(state(&c), SourceState::Elsewhere, "{what}");
        }

        // The same route, when discovery would not give it.
        let edits: [(&str, ConfigEdit); 4] = [
            ("discovery off", |c| c.catalog.enabled = false),
            ("removed", |c| {
                c.catalog.removed_models.insert("gpt-9".into());
            }),
            ("another route's alias", |c| {
                c.models[0].aliases = vec!["gpt-9".into()]
            }),
            ("no enabled account", |c| c.accounts[0].enabled = false),
        ];
        for (what, edit) in edits {
            let mut c = cfg();
            c.models.push(as_discovered());
            assert_eq!(state(&c), SourceState::Added, "{what}");
            edit(&mut c);
            assert_eq!(state(&c), SourceState::Elsewhere, "{what}");
        }

        let mut c = cfg();
        c.models.push(as_discovered());
        let codex = |cat: &ModelCatalog| sub_state(cat, &c, SubscriptionProvider::Codex, "gpt-9");
        assert_eq!(codex(&ModelCatalog::new()), SourceState::Elsewhere);
        // Listed by an API alone.
        let api = [(DiscoveredSourceKind::ApiProvider, "or", "gpt-9")];
        assert_eq!(codex(&catalog(&api)), SourceState::Elsewhere);
        // Listed too long ago.
        let old = t0() - chrono::Duration::days(3650);
        let stale = ModelCatalog::new();
        stale.upsert_models([DiscoveredEntry::new("gpt-9").into_row(
            DiscoveredSourceKind::Subscription,
            "cx-1",
            old,
        )]);
        assert_eq!(codex(&stale), SourceState::Elsewhere);
        // Listed as an image model.
        let mut image = DiscoveredEntry::new("gpt-9");
        image.image_generation = true;
        let paints = ModelCatalog::new();
        paints.upsert_models([image.into_row(DiscoveredSourceKind::Subscription, "cx-1", t0())]);
        assert_eq!(codex(&paints), SourceState::Elsewhere);
        c.models.last_mut().unwrap().image_generation = true;
        assert_eq!(
            sub_state(&paints, &c, SubscriptionProvider::Codex, "gpt-9"),
            SourceState::Added
        );
    }

    #[test]
    fn an_explicit_subscription_route_no_enabled_account_lists_is_elsewhere() {
        use SourceState::{Added, Elsewhere};
        use SubscriptionProvider::Codex;
        let cat = catalog(&[(DiscoveredSourceKind::Subscription, "cx-1", "gpt-9")]);
        let mut c = cfg();
        c.accounts.push(crate::config::AccountConfig {
            id: "cx-2".into(),
            ..c.accounts[0].clone()
        });
        c.models.push(as_discovered());
        assert_eq!(sub_state(&cat, &c, Codex, "gpt-9"), Added);
        // Discovery still routes it, by the other account.
        c.accounts[0].enabled = false;
        let under = cat.discovered_under(&c, "gpt-9", t0()).unwrap();
        assert!(same_but_tier_names(&under.route, &as_discovered()));
        assert_eq!(sub_state(&cat, &c, Codex, "gpt-9"), Elsewhere);
        // A discovered route's state does not ask who lists it.
        c.models.pop();
        assert_eq!(sub_state(&cat, &c, Codex, "gpt-9"), Added);
    }

    #[test]
    fn an_explicit_route_with_discoverys_two_tiers_is_added_where_it_is_listed() {
        use DiscoveredSourceKind::Subscription;
        use SourceState::{Added, Elsewhere};
        use SubscriptionProvider::{ClaudeCode, Codex, Muse};
        // Claude Code owns the name, whether or not it lists it.
        let codex = (Subscription, "cx-1", "claude-9");
        let claude = (Subscription, "cc-1", "claude-9");
        for (rows, by_claude) in [(vec![codex], Elsewhere), (vec![codex, claude], Added)] {
            let cat = catalog(&rows);
            let mut c = cfg();
            let both = cat.resolve(&c, "claude-9", t0()).unwrap().route;
            assert_eq!(both.tiers.len(), 2);
            c.models.push(both);
            let state = |p| sub_state(&cat, &c, p, "claude-9");
            assert_eq!(state(Codex), Added, "{rows:?}");
            assert_eq!(state(ClaudeCode), by_claude, "{rows:?}");
            assert_eq!(state(Muse), Elsewhere, "{rows:?}");
        }
    }

    #[test]
    fn an_explicit_route_with_one_of_discoverys_two_tiers_is_elsewhere() {
        use SubscriptionProvider::{ClaudeCode, Codex};
        // Both list it: a tier each.
        let cat = catalog(&[
            (DiscoveredSourceKind::Subscription, "cx-1", "claude-9"),
            (DiscoveredSourceKind::Subscription, "cc-1", "claude-9"),
        ]);
        let mut c = cfg();
        let both = cat.resolve(&c, "claude-9", t0()).unwrap().route;
        assert_eq!(both.tiers.len(), 2);
        c.models.push(both.clone());
        for i in 0..2 {
            let mut one = both.clone();
            one.tiers.remove(i);
            *c.models.last_mut().unwrap() = one;
            for p in [ClaudeCode, Codex] {
                let state = sub_state(&cat, &c, p, "claude-9");
                assert_eq!(state, SourceState::Elsewhere, "without tier {i}: {p}");
            }
        }
        // Both, in the other order.
        let mut turned = both;
        turned.tiers.reverse();
        *c.models.last_mut().unwrap() = turned;
        for p in [ClaudeCode, Codex] {
            let state = sub_state(&cat, &c, p, "claude-9");
            assert_eq!(state, SourceState::Elsewhere, "{p}");
        }
    }
}
