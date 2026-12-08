//! `/v1/models` listing and `route_test` dry-run reports.

use pill_router_core::RouterConfig;
use pill_router_core::routing::{
    AffinityDecision, PlannedTierKind, RoutePlan, RoutingStrategy, SessionKey, SessionKeySource,
};
use serde::Serialize;
use serde_json::{Value, json};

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
    pub model: String,
    pub session: Option<String>,
    pub ok: bool,
    pub error: Option<String>,
    pub affinity: Option<AffinityDecision>,
    /// Flattened failover chain (`acct:<id>` / `api:<id>`) after pool ordering.
    pub chain: Vec<String>,
    pub selected: Option<String>,
    pub plan: Option<RoutePlan>,
    pub api_tiers: Vec<ApiTierReport>,
    pub skipped: Vec<(String, String)>,
    pub providers: Vec<ProviderHealth>,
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
        state.pool.status(cfg)
    } else {
        Vec::new()
    };
    match state.router.plan_readonly(cfg, model, key.as_ref()) {
        Err(e) => RouteTestReport {
            model: model.to_string(),
            session: session.map(str::to_string),
            ok: false,
            error: Some(e.to_string()),
            affinity: None,
            chain: Vec::new(),
            selected: None,
            plan: None,
            api_tiers: Vec::new(),
            skipped: match e {
                pill_router_core::routing::RouteError::NoCapacity { skipped, .. } => skipped,
                _ => Vec::new(),
            },
            providers,
        },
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
            RouteTestReport {
                model: plan.model.clone(),
                session: session.map(str::to_string),
                ok: !chain.is_empty(),
                error: chain
                    .is_empty()
                    .then(|| "no target is currently available".to_string()),
                affinity: Some(plan.affinity.clone()),
                selected: chain.first().cloned(),
                chain,
                plan: Some(plan),
                api_tiers,
                skipped,
                providers,
            }
        }
    }
}

/// `GET /v1/models` body: canonical models with live health.
pub async fn models_list(state: &ProxyState) -> Value {
    let cfg = state.config.current();
    let mut data = Vec::new();
    for m in &cfg.models {
        let report = route_test_summary(state, &cfg, &m.model);
        data.push(json!({
            "id": m.model,
            "object": "model",
            "created": 0,
            "owned_by": "pill-router",
            "aliases": m.aliases,
            "image_generation": m.image_generation,
            "health": {
                "available": report.ok,
                "available_targets": report.chain.len(),
                "tiers": m.tiers.len(),
                "selected": report.selected,
                "error": report.error,
            }
        }));
    }
    json!({"object": "list", "data": data})
}
