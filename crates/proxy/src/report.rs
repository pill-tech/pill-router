//! `GET /v1/models` listing and `route_test` dry-run reports.

use pill_router_core::catalog::RouteSource;
use pill_router_core::routing::{
    AffinityDecision, ModelPoolRouter, ModelRoute, PlannedTierKind, RetryAt, RoutePlan,
    RoutingStrategy, SessionKey, SessionKeySource,
};
use pill_router_core::{CallerIdentity, RouterConfig};
use serde::Serialize;

use crate::engine::{capacity_returns_at, route_dry_until};
use crate::pool::ProviderHealth;
use crate::state::ProxyState;

#[derive(Debug, Clone, Serialize)]
pub struct ApiTierReport {
    pub tier_index: Option<usize>,
    pub strategy: RoutingStrategy,
    /// Order the pool would try right now.
    pub order: Vec<String>,
    /// Providers the pool would skip now (this model's breaker / spend caps),
    /// with reasons.
    pub pool_skipped: Vec<(String, String)>,
}

/// Dry-run routing report. Contains no secrets.
#[derive(Debug, Clone, Serialize)]
pub struct RouteTestReport {
    /// The route's canonical model (the name asked, for an unknown model).
    pub model: String,
    pub session: Option<String>,
    pub ok: bool,
    pub error: Option<String>,
    /// Where the route came from (explicit, discovered or wildcard).
    pub source: Option<RouteSource>,
    pub affinity: Option<AffinityDecision>,
    /// Flattened failover chain (`acct:<id>` / `api:<id>`) after pool ordering.
    pub chain: Vec<String>,
    pub selected: Option<String>,
    pub plan: Option<RoutePlan>,
    pub api_tiers: Vec<ApiTierReport>,
    pub skipped: Vec<(String, String)>,
    /// When the router would next admit each target it skipped, in skip
    /// order: the router plan's own [`RoutePlan::skipped_retry`] (also on a
    /// no-capacity plan). These raw times do not count an open breaker: the
    /// proxy's `Retry-After` puts a locked API further out, to the end of an
    /// open breaker on its upstream model, by raising each one through
    /// [`crate::engine::skipped_retry_at`], and the route preview reads them
    /// through that same function, so it dates the breaker as the router
    /// does. API pool skips (`api_tiers[].pool_skipped`) are not in it.
    /// Never serialized.
    #[serde(skip)]
    pub skipped_retry: Vec<(String, RetryAt)>,
    pub providers: Vec<ProviderHealth>,
}

impl RouteTestReport {
    /// Whether the planned route would run a subscription (harness) tier, the
    /// ones a subscription refusal blocks. `false` when planning failed.
    pub(crate) fn has_subscription_tier(&self) -> bool {
        self.plan.as_ref().is_some_and(|p| {
            p.tiers
                .iter()
                .any(|t| matches!(t.kind, PlannedTierKind::Subscription { .. }))
        })
    }
}

/// Plan `model` (optionally for `session`) without sending anything.
///
/// Dry run: uses read-only planning, so it never binds or unbinds session
/// affinity, never advances weighted round-robin cursors and never reserves a
/// half-open breaker probe. Building the `providers` health snapshot calls
/// `pool.status`, which lazily forgets idle breaker entries of upstream models
/// no route sends to their provider any more; that never changes a routed
/// model's availability.
pub async fn route_test(state: &ProxyState, model: &str, session: Option<&str>) -> RouteTestReport {
    let cfg = state.config.current();
    route_test_with_cfg(state, &cfg, model, session, true)
}

/// [`route_test`] against the `cfg` snapshot with no session and an empty
/// `providers` list, for callers that only read availability (model listings):
/// it skips the `pool.status` health snapshot, so it touches no breaker entry.
pub fn route_test_summary(state: &ProxyState, cfg: &RouterConfig, model: &str) -> RouteTestReport {
    route_test_with_cfg(state, cfg, model, None, false)
}

fn route_test_with_cfg(
    state: &ProxyState,
    cfg: &RouterConfig,
    model: &str,
    session: Option<&str>,
    include_providers: bool,
) -> RouteTestReport {
    let key = session.map(|s| SessionKey {
        value: s.to_string(),
        source: SessionKeySource::Header,
        field: "x-session-id".into(),
    });
    let providers = if include_providers {
        let routes: Vec<ModelRoute> = state
            .router
            .effective_models(cfg)
            .into_iter()
            .map(|r| r.route)
            .collect();
        state.pool.status_with(cfg, &routes)
    } else {
        Vec::new()
    };
    match state.router.plan_readonly(cfg, model, key.as_ref()) {
        Err(e) => {
            let error = Some(e.to_string());
            // A no-capacity plan names the route's canonical model, as a
            // plan does; an unknown model has none, so it keeps the name asked.
            let (model, skipped, skipped_retry) = match e {
                pill_router_core::routing::RouteError::NoCapacity {
                    model,
                    skipped,
                    skipped_retry,
                    ..
                } => (model, skipped, skipped_retry),
                _ => (model.to_string(), Vec::new(), Vec::new()),
            };
            RouteTestReport {
                model,
                session: session.map(str::to_string),
                ok: false,
                error,
                source: None,
                affinity: None,
                chain: Vec::new(),
                selected: None,
                plan: None,
                api_tiers: Vec::new(),
                skipped,
                skipped_retry,
                providers,
            }
        }
        Ok(plan) => {
            let mut chain = Vec::new();
            let mut api_tiers = Vec::new();
            let mut skipped = Vec::new();
            for t in &plan.tiers {
                skipped.extend(t.skipped.clone());
                match &t.kind {
                    PlannedTierKind::Subscription { candidates, .. } => {
                        chain.extend(candidates.iter().map(|c| c.key()));
                    }
                    PlannedTierKind::Api { providers: ids } => {
                        let ordered = state.pool.order_readonly(ids, t.strategy, cfg);
                        let mut order = Vec::new();
                        let mut pool_skipped = Vec::new();
                        for id in ordered {
                            match cfg.api_provider(&id).map(|p| {
                                state.pool.peek_available(p, p.upstream_model(&plan.model))
                            }) {
                                Some(Ok(())) => {
                                    chain.push(pill_router_core::routing::api_key(&id));
                                    order.push(id);
                                }
                                Some(Err(r)) => pool_skipped.push((id, r.as_str().to_string())),
                                None => pool_skipped.push((id, "UNKNOWN".into())),
                            }
                        }
                        api_tiers.push(ApiTierReport {
                            tier_index: t.tier_index,
                            strategy: t.strategy,
                            order,
                            pool_skipped,
                        });
                    }
                }
            }
            // A sticky target waiting out a short lock leads the plan but
            // keeps its skip in its own tier: it is not skipped.
            skipped.retain(|(k, _)| !chain.contains(k));
            let mut skipped_retry = plan.skipped_retry.clone();
            skipped_retry.retain(|(k, _)| !chain.contains(k));
            RouteTestReport {
                model: plan.model.clone(),
                session: session.map(str::to_string),
                ok: !chain.is_empty(),
                error: chain.is_empty().then(|| NO_TARGET_AVAILABLE.to_string()),
                source: Some(plan.source.clone()),
                affinity: Some(plan.affinity.clone()),
                selected: chain.first().cloned(),
                chain,
                plan: Some(plan),
                api_tiers,
                skipped,
                skipped_retry,
                providers,
            }
        }
    }
}

/// The name and aliases of `m` this caller may use, canonical name first, or
/// `None` when it may use none of them. Every returned name passes
/// `caller.allows` and resolves to `m` (an alias that collides with another
/// route's name or alias reaches that route instead, so it is left out).
/// Names are resolved through the catalog's listed routes (explicit, then
/// discovered), never through a wildcard.
///
/// Shared by `GET /v1/models` and `GET /v1/capabilities`, so both list the
/// same routes under the same names for every caller.
pub(crate) fn visible_names(
    router: &ModelPoolRouter,
    cfg: &RouterConfig,
    m: &ModelRoute,
    caller: Option<&CallerIdentity>,
) -> Option<(String, Vec<String>)> {
    let mut names: Vec<String> = Vec::new();
    for name in std::iter::once(&m.model).chain(&m.aliases) {
        if caller.is_none_or(|c| c.allows(name))
            && router
                .resolve_listed_route(cfg, name)
                .is_some_and(|r| r.route.model == m.model)
            && !names.contains(name)
        {
            names.push(name.clone());
        }
    }
    let mut names = names.into_iter();
    let id = names.next()?;
    Some((id, names.collect()))
}

/// Neutral `health.error` of a route with no usable target. Never the
/// planner's own message: that one names the canonical model, which an
/// alias-only key must not learn.
pub const NO_TARGET_AVAILABLE: &str = "no target is currently available";

/// `GET /v1/models` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelsList {
    pub object: &'static str,
    pub data: Vec<ModelEntry>,
}

/// One route as the caller may name it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelEntry {
    pub id: String,
    pub object: &'static str,
    pub created: u64,
    pub owned_by: &'static str,
    pub aliases: Vec<String>,
    pub image_generation: bool,
    pub health: ModelHealth,
}

/// Live availability of a route. Carries no target identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelHealth {
    pub available: bool,
    /// The route's pool is dry, as `GET /v1/capabilities` says it
    /// ([`crate::engine::route_dry_until`]).
    pub dry: bool,
    /// When a dry pool's capacity returns (RFC 3339 UTC); `null` unless
    /// `dry`.
    pub available_at: Option<String>,
    pub available_targets: usize,
    pub tiers: usize,
    pub error: Option<String>,
}

/// `GET /v1/models` for `caller` (`None`: the data plane is open and no
/// identity was attached): the routes it may use (explicit routes in config
/// order, then discovered models), under the names it may use, with live
/// health. Wildcard routes are never listed, and nothing says where a
/// route came from.
///
/// Strictly read-only, like `GET /v1/capabilities`: availability comes from
/// [`route_test_summary`] and the refusal from
/// [`ProxyState::subscription_refusal`] (never `plan_subscription_refusal`,
/// which records an error event). The body holds no account or provider ids.
pub fn models_list(state: &ProxyState, caller: Option<&CallerIdentity>) -> ModelsList {
    let cfg = state.config.current();
    let sub_refusal = state.subscription_refusal();
    let mut data = Vec::new();
    for resolved in state.router.effective_models(&cfg) {
        let m = &resolved.route;
        let Some((id, aliases)) = visible_names(&state.router, &cfg, m, caller) else {
            continue;
        };
        let report = route_test_summary(state, &cfg, &m.model);
        let dry_until = route_dry_until(state, &cfg, &report, sub_refusal.is_some());
        let (available, available_targets, error) =
            if sub_refusal.is_some() && report.has_subscription_tier() {
                (false, 0, sub_refusal.clone())
            } else if report.ok {
                (true, report.chain.len(), None)
            } else {
                (false, 0, Some(NO_TARGET_AVAILABLE.to_string()))
            };
        data.push(ModelEntry {
            id,
            object: "model",
            created: 0,
            owned_by: "pill-router",
            aliases,
            image_generation: m.image_generation,
            health: ModelHealth {
                available,
                dry: dry_until.is_some(),
                available_at: dry_until.map(capacity_returns_at),
                available_targets,
                tiers: m.tiers.len(),
                error,
            },
        });
    }
    ModelsList {
        object: "list",
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ProxyDeps;
    use pill_router_core::routing::{LockKind, ModelPoolRouter, account_key, api_key};
    use pill_router_core::{ConfigStore, Database, MasterKey, Vault};
    use serde_json::{Value, json};
    use std::sync::Arc;

    const CFG: &str = r#"
[[accounts]]
id = "acct-sentinel"
provider = "claude_code"
label = "label-sentinel@example.invalid"

[[api_providers]]
id = "prov-sentinel"
dialect = "openai_chat"
base_url = "http://base-sentinel.invalid/v1"
api_keys = ["sk-sentinel-0123456789"]

[[api_providers]]
id = "prov-two"
dialect = "openai_chat"
base_url = "http://base-sentinel.invalid/v1"

[[models]]
model = "claude-opus-5-5"
aliases = ["opus", "opus-latest"]
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code", accounts = ["acct-sentinel"] }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["prov-sentinel"] }

[[models]]
model = "llama-4"
aliases = ["llama"]
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["prov-sentinel", "prov-two"] }

[[models]]
model = "claude-haiku-5"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }

[[models]]
model = "gemini-image"
image_generation = true
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["prov-two"] }
"#;

    /// Strings no `GET /v1/models` body may hold.
    const SENTINELS: &[&str] = &[
        "acct:",
        "api:",
        "acct-sentinel",
        "prov-sentinel",
        "prov-two",
        "label-sentinel",
        "base-sentinel",
        "sk-sentinel",
        "selected",
    ];

    fn state(toml: &str) -> ProxyState {
        let cfg = RouterConfig::parse(toml).expect("config");
        let config = ConfigStore::new(cfg, None).unwrap();
        let db = Database::open_in_memory().unwrap();
        let vault = Arc::new(Vault::new(MasterKey::generate()));
        let clock = pill_router_core::system_clock();
        let router = Arc::new(ModelPoolRouter::new(clock.clone()));
        ProxyState::new(ProxyDeps::new(config, router, db, vault, clock))
    }

    fn caller(models: &[&str]) -> CallerIdentity {
        CallerIdentity {
            api_key_id: Some("k".into()),
            allowed_models: models.iter().map(|s| s.to_string()).collect(),
            private: false,
        }
    }

    fn body(l: &ModelsList) -> String {
        let text = serde_json::to_string(l).unwrap();
        for s in SENTINELS {
            assert!(!text.contains(s), "`{s}` leaked: {text}");
        }
        text
    }

    fn entry<'a>(l: &'a ModelsList, id: &str) -> &'a ModelEntry {
        l.data
            .iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("{id} missing: {l:?}"))
    }

    fn ids(l: &ModelsList) -> Vec<&str> {
        l.data.iter().map(|m| m.id.as_str()).collect()
    }

    fn health(available: bool, targets: usize, tiers: usize, error: Option<&str>) -> ModelHealth {
        ModelHealth {
            available,
            dry: false,
            available_at: None,
            available_targets: targets,
            tiers,
            error: error.map(str::to_string),
        }
    }

    fn lock_everything(s: &ProxyState) {
        for k in [
            account_key("acct-sentinel"),
            api_key("prov-sentinel"),
            api_key("prov-two"),
        ] {
            s.router
                .observe_rejection(&k, LockKind::Hard, None, None, "x");
        }
    }

    fn sorted_keys(v: &Value) -> Vec<String> {
        let mut k: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    }

    #[test]
    fn unrestricted_callers_see_every_route_in_config_order() {
        let s = state(CFG);
        let l = models_list(&s, None);
        body(&l);
        assert_eq!(l.object, "list");
        assert_eq!(
            ids(&l),
            [
                "claude-opus-5-5",
                "llama-4",
                "claude-haiku-5",
                "gemini-image"
            ]
        );
        assert_eq!(
            *entry(&l, "claude-opus-5-5"),
            ModelEntry {
                id: "claude-opus-5-5".into(),
                object: "model",
                created: 0,
                owned_by: "pill-router",
                aliases: vec!["opus".into(), "opus-latest".into()],
                image_generation: false,
                health: health(true, 2, 2, None),
            }
        );
        assert_eq!(entry(&l, "llama-4").aliases, vec!["llama"]);
        assert_eq!(entry(&l, "llama-4").health, health(true, 2, 1, None));
        assert_eq!(entry(&l, "claude-haiku-5").health, health(true, 1, 1, None));
        let img = entry(&l, "gemini-image");
        assert!(img.image_generation);
        assert_eq!(img.health, health(true, 1, 1, None));
        // An identity with no allowlist is unrestricted too.
        assert_eq!(models_list(&s, Some(&caller(&[]))), l);
    }

    #[test]
    fn canonical_restricted_callers_see_only_allowed_names() {
        let s = state(CFG);
        let l = models_list(&s, Some(&caller(&["claude-opus-5-5"])));
        body(&l);
        assert_eq!(ids(&l), ["claude-opus-5-5"]);
        assert!(l.data[0].aliases.is_empty());
        let l = models_list(&s, Some(&caller(&["opus-latest", "claude-opus-5-5"])));
        assert_eq!(ids(&l), ["claude-opus-5-5"]);
        assert_eq!(l.data[0].aliases, vec!["opus-latest"]);
        let l = models_list(&s, Some(&caller(&["llama-4", "gemini-image"])));
        assert_eq!(ids(&l), ["llama-4", "gemini-image"]);
        assert!(l.data[0].aliases.is_empty());
    }

    #[test]
    fn alias_only_callers_never_see_the_canonical_name() {
        let s = state(CFG);
        let l = models_list(&s, Some(&caller(&["opus"])));
        let text = body(&l);
        assert_eq!(ids(&l), ["opus"]);
        assert!(l.data[0].aliases.is_empty());
        assert_eq!(l.data[0].health, health(true, 2, 2, None));
        assert!(!text.contains("claude-opus-5-5"), "{text}");

        // Several aliases, canonical not allowed: the first in config order
        // is the id, the rest follow in config order.
        let l = models_list(&s, Some(&caller(&["opus-latest", "opus"])));
        let text = body(&l);
        assert_eq!(ids(&l), ["opus"]);
        assert_eq!(l.data[0].aliases, vec!["opus-latest"]);
        assert!(!text.contains("claude-opus-5-5"), "{text}");
    }

    #[test]
    fn locked_alias_only_route_reports_a_neutral_error() {
        let s = state(CFG);
        lock_everything(&s);
        let cfg = s.config.current();
        // The planner's own message names the canonical model...
        let report = route_test_summary(&s, &cfg, "claude-opus-5-5");
        assert!(!report.ok);
        assert!(report.plan.is_none(), "{report:?}");
        assert!(
            report.error.as_deref().unwrap().contains("claude-opus-5-5"),
            "{report:?}"
        );
        // ...which the listing never forwards.
        let l = models_list(&s, Some(&caller(&["opus"])));
        let text = body(&l);
        assert_eq!(ids(&l), ["opus"]);
        // Every target is hard-locked for an hour: dry, back when the
        // locks end.
        let at = l.data[0].health.available_at.clone();
        assert!(at.as_deref().is_some_and(|t| t.ends_with('Z')), "{at:?}");
        assert_eq!(
            l.data[0].health,
            ModelHealth {
                dry: true,
                available_at: at,
                ..health(false, 0, 2, Some(NO_TARGET_AVAILABLE))
            }
        );
        assert!(!text.contains("claude-opus-5-5"), "{text}");
        assert!(!text.contains("no capacity"), "{text}");

        // Unrestricted: every route is down with the same neutral error.
        let l = models_list(&s, None);
        body(&l);
        for m in &l.data {
            assert!(!m.health.available, "{}", m.id);
            assert_eq!(m.health.available_targets, 0, "{}", m.id);
            assert_eq!(m.health.error.as_deref(), Some(NO_TARGET_AVAILABLE));
            // Every route is dry, an image route too: a chat request to it
            // gets the dry-pool 503 (`/v1/images/generations` keeps its
            // plain one).
            assert!(m.health.dry, "{}", m.id);
            assert!(m.health.available_at.is_some(), "{}", m.id);
        }
        let img = entry(&l, "gemini-image");
        assert!(img.image_generation);
        assert_eq!(
            (img.health.dry, img.health.available_at.is_some()),
            (true, true)
        );
    }

    /// A mixed route whose Claude Code account is locked for an hour and
    /// whose API provider the pool refuses for 10 minutes (open breaker) is
    /// dry until the breaker ends, on both listings. Under a subscription
    /// refusal its request answers the refusal's `403`, not the dry 503: the
    /// listings say neither available nor dry.
    #[test]
    fn a_subscription_refusal_is_never_dry() {
        const MIXED: &str = r#"
[[accounts]]
id = "acct-sentinel"
provider = "claude_code"

[[api_providers]]
id = "prov-sentinel"
dialect = "openai_chat"
base_url = "http://base-sentinel.invalid/v1"
api_keys = ["sk-sentinel-0123456789"]
[api_providers.breaker]
failure_threshold = 1
cooldown_secs = 600

[[models]]
model = "claude-opus-5-5"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code", accounts = ["acct-sentinel"] }
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["prov-sentinel"] }
"#;
        let s = state(MIXED);
        let cfg = s.config.current();
        s.router.observe_rejection(
            &account_key("acct-sentinel"),
            LockKind::Hard,
            None,
            None,
            "x",
        );
        s.pool.record_failure(
            cfg.api_provider("prov-sentinel").unwrap(),
            "claude-opus-5-5",
        );
        let breaker = s
            .pool
            .breaker_open_until("prov-sentinel", "claude-opus-5-5")
            .unwrap();
        let report = route_test_summary(&s, &cfg, "claude-opus-5-5");
        assert!(!report.ok && report.has_subscription_tier(), "{report:?}");
        let want = Some(capacity_returns_at(breaker));
        let listed = |s: &ProxyState| {
            let m = models_list(s, None).data.remove(0).health;
            let c = crate::capabilities::capabilities(s, None).models.remove(0);
            assert_eq!(
                (m.available, m.dry, &m.available_at),
                (c.available, c.dry, &c.available_at)
            );
            (m.available, m.dry, m.available_at)
        };
        assert_eq!(listed(&s), (false, true, want));

        s.set_subscription_gate(Arc::new(|| Some("refused".to_string())));
        assert_eq!(listed(&s), (false, false, None));
    }

    #[test]
    fn breaker_open_route_reports_a_neutral_error() {
        // A planned route whose only provider is skipped by the pool (not by
        // the planner): `ok` is false with a plan.
        let s = state(CFG);
        let cfg = s.config.current();
        let p = cfg.api_provider("prov-two").unwrap();
        for _ in 0..p.breaker.failure_threshold.max(1) {
            s.pool.record_failure(p, "gemini-image");
        }
        let l = models_list(&s, None);
        body(&l);
        assert_eq!(
            entry(&l, "gemini-image").health,
            health(false, 0, 1, Some(NO_TARGET_AVAILABLE))
        );
        // The sibling route on the same provider keeps its other target.
        assert_eq!(entry(&l, "llama-4").health, health(true, 2, 1, None));
    }

    #[test]
    fn unknown_only_callers_get_an_empty_list() {
        let s = state(CFG);
        let l = models_list(&s, Some(&caller(&["nope", "claude-opus-4"])));
        assert!(l.data.is_empty());
        assert_eq!(
            serde_json::to_value(&l).unwrap(),
            json!({"object": "list", "data": []})
        );
    }

    #[test]
    fn colliding_aliases_only_name_the_route_they_reach() {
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
        let l = models_list(&s, None);
        assert_eq!(entry(&l, "alpha").aliases, vec!["shared", "alpha-latest"]);
        assert_eq!(entry(&l, "beta-model").aliases, vec!["beta-latest"]);
        let l = models_list(&s, Some(&caller(&["shared", "alpha"])));
        assert_eq!(ids(&l), ["alpha"]);
        assert_eq!(l.data[0].aliases, vec!["shared"]);
        let l = models_list(&s, Some(&caller(&["shared", "alpha", "beta-latest"])));
        assert_eq!(ids(&l), ["alpha", "beta-latest"]);
        assert!(l.data[1].aliases.is_empty());
        // Only the colliding alias: it reaches `alpha`, which is listed under
        // that alias (its canonical name is not allowed, so it never shows);
        // `beta-model` is not reachable by it.
        let l = models_list(&s, Some(&caller(&["shared"])));
        assert_eq!(ids(&l), ["shared"]);
        assert!(l.data[0].aliases.is_empty());
        let text = serde_json::to_string(&l).unwrap();
        assert!(!text.contains("alpha") && !text.contains("beta"), "{text}");
    }

    #[test]
    fn subscription_refusal_blocks_subscription_routes_without_recording() {
        let s = state(CFG);
        s.set_subscription_gate(Arc::new(|| Some("refused".to_string())));
        let l = models_list(&s, None);
        body(&l);
        // A subscription tier anywhere in the plan blocks the route, as a
        // real request would be refused 403.
        assert_eq!(
            entry(&l, "claude-opus-5-5").health,
            health(false, 0, 2, Some("refused"))
        );
        assert_eq!(
            entry(&l, "claude-haiku-5").health,
            health(false, 0, 1, Some("refused"))
        );
        // API-only routes are untouched.
        assert_eq!(entry(&l, "llama-4").health, health(true, 2, 1, None));
        assert_eq!(entry(&l, "gemini-image").health, health(true, 1, 1, None));
        // Same for an alias-only caller.
        let l = models_list(&s, Some(&caller(&["opus"])));
        assert_eq!(l.data[0].health, health(false, 0, 2, Some("refused")));
        // Reading the refusal recorded nothing.
        assert!(s.db.recent_errors(100).unwrap().is_empty());
    }

    #[test]
    fn json_key_sets_are_pinned() {
        let s = state(CFG);
        lock_everything(&s);
        let mut views = vec![serde_json::to_value(models_list(&s, None)).unwrap()];
        let s = state(CFG);
        views.push(serde_json::to_value(models_list(&s, None)).unwrap());
        s.set_subscription_gate(Arc::new(|| Some("refused".to_string())));
        views.push(serde_json::to_value(models_list(&s, None)).unwrap());
        let mut saw_null = false;
        let mut saw_error = false;
        for v in &views {
            assert_eq!(sorted_keys(v), ["data", "object"]);
            assert_eq!(v["object"], "list");
            for m in v["data"].as_array().unwrap() {
                assert_eq!(
                    sorted_keys(m),
                    [
                        "aliases",
                        "created",
                        "health",
                        "id",
                        "image_generation",
                        "object",
                        "owned_by"
                    ]
                );
                assert_eq!(
                    sorted_keys(&m["health"]),
                    [
                        "available",
                        "available_at",
                        "available_targets",
                        "dry",
                        "error",
                        "tiers"
                    ]
                );
                saw_null |= m["health"]["error"].is_null();
                saw_error |= m["health"]["error"].is_string();
            }
        }
        assert!(saw_null && saw_error);
    }

    #[test]
    fn matches_capabilities_for_every_caller() {
        for refused in [false, true] {
            let s = state(CFG);
            if refused {
                s.set_subscription_gate(Arc::new(|| Some("refused".to_string())));
            }
            for allowed in [
                &[][..],
                &["claude-opus-5-5"][..],
                &["opus"][..],
                &["opus-latest", "opus"][..],
                &["llama", "gemini-image"][..],
                &["nope"][..],
            ] {
                let c = (!allowed.is_empty()).then(|| caller(allowed));
                let ours: Vec<_> = models_list(&s, c.as_ref())
                    .data
                    .into_iter()
                    .map(|m| (m.id, m.aliases, m.image_generation, m.health.available))
                    .collect();
                let theirs: Vec<_> = crate::capabilities::capabilities(&s, c.as_ref())
                    .models
                    .into_iter()
                    .map(|m| (m.id, m.aliases, m.image_generation, m.available))
                    .collect();
                assert_eq!(ours, theirs, "refused={refused} {allowed:?}");
            }
        }
    }

    #[test]
    fn has_subscription_tier_follows_the_plan() {
        let s = state(CFG);
        let cfg = s.config.current();
        assert!(route_test_summary(&s, &cfg, "claude-opus-5-5").has_subscription_tier());
        assert!(route_test_summary(&s, &cfg, "claude-haiku-5").has_subscription_tier());
        assert!(!route_test_summary(&s, &cfg, "llama-4").has_subscription_tier());
        // No plan (unknown model): no subscription tier.
        assert!(!route_test_summary(&s, &cfg, "nope").has_subscription_tier());
    }
}
