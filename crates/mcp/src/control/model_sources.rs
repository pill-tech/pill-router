//! Adding and removing models one at a time, by where they come from: one
//! custom API, or one subscription provider. The lists and the writes share
//! one rule for what may be done with a name ([`SourceStates`]); a write
//! applies it again under the config write lock, so a page left open can
//! neither overwrite nor delete a route changed since.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

use pill_router_acp::catalog_sync::looks_like_image_model;
use pill_router_acp::{Lookup, PreviewError, PreviewModel};
use pill_router_core::catalog::{DiscoveredEntry, DiscoveredSourceKind, RouteSource};
use pill_router_core::config::{MAX_REMOVED_MODEL_CHARS, MAX_REMOVED_MODELS, validate_resource_id};
use pill_router_core::model_sources::{ModelSource, SourceState, SourceStates, plain_api_route};
use pill_router_core::routing::ModelRoute;
use pill_router_core::{CoreError, Modality, RouterConfig, SubscriptionProvider};

use super::{ControlError, ControlPlane, arg, opt_arg};

/// Shortest and longest text a directory search takes, in characters.
const SEARCH_CHARS: std::ops::RangeInclusive<usize> = 2..=200;

/// What a person may say about a custom API's model they add: `details` of
/// an add, and of the answer to a remove, so that adding again brings it all
/// back.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_modalities: Option<Vec<Modality>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    efforts: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_generation: Option<bool>,
}

impl ModelDetails {
    fn of(r: &ModelRoute) -> Self {
        Self {
            display_name: r.display_name.clone(),
            context_window: r.context_window,
            input_modalities: r.input_modalities.clone(),
            efforts: (!r.efforts.is_empty()).then(|| r.efforts.clone()),
            default_effort: r.default_effort.clone(),
            image_generation: Some(r.image_generation),
        }
    }

    fn apply(self, r: &mut ModelRoute) {
        r.display_name = self.display_name.map(|n| n.trim().to_string());
        r.context_window = self.context_window;
        r.input_modalities = self.input_modalities;
        r.efforts = self.efforts.unwrap_or_default();
        r.default_effort = self.default_effort;
        r.image_generation = self.image_generation.unwrap_or(false);
    }
}

/// One model as its source describes it.
#[derive(Debug, Clone)]
struct SourceModel {
    id: String,
    display_name: Option<String>,
    image_generation: bool,
    efforts: Vec<String>,
    default_effort: Option<String>,
    /// The source's own list has it.
    listed: bool,
}

impl SourceModel {
    fn unknown(id: &str) -> Self {
        Self {
            id: id.to_string(),
            display_name: None,
            image_generation: looks_like_image_model(id),
            efforts: Vec::new(),
            default_effort: None,
            listed: false,
        }
    }

    fn listed(m: PreviewModel) -> Self {
        Self {
            id: m.id,
            display_name: m.display_name,
            image_generation: m.image_generation,
            efforts: m.efforts,
            default_effort: m.default_effort,
            listed: true,
        }
    }

    fn discovered(e: DiscoveredEntry, listed: bool) -> Self {
        Self {
            display_name: e.display_name.filter(|n| *n != e.model_id),
            id: e.model_id,
            image_generation: e.image_generation,
            efforts: e.efforts,
            default_effort: e.default_effort,
            listed,
        }
    }

    /// As the portal gets it: what the model's own explicit route sets wins
    /// over what the source says.
    fn view(mut self, states: &SourceStates) -> Value {
        let (state, route) = states.of(&self.id);
        let own = route
            .filter(|r| r.source == RouteSource::Explicit && r.route.model == self.id)
            .map(|r| &r.route);
        if let Some(r) = own {
            self.image_generation = r.image_generation;
            self.display_name = r.display_name.clone().or(self.display_name);
            if !r.efforts.is_empty() {
                self.efforts.clone_from(&r.efforts);
                self.default_effort = None;
            }
            self.default_effort = r.default_effort.clone().or(self.default_effort);
        }
        let mut v = json!({
            "id": self.id,
            "image_generation": self.image_generation,
            "listed": self.listed,
            "state": state,
        });
        if let Some(n) = self.display_name {
            v["display_name"] = json!(n);
        }
        if !self.efforts.is_empty() {
            v["efforts"] = json!(self.efforts);
        }
        if let Some(d) = self.default_effort {
            v["default_effort"] = json!(d);
        }
        if let Some(w) = own.and_then(|r| r.context_window) {
            v["context_window"] = json!(w);
        }
        if let Some(m) = own.and_then(|r| r.input_modalities.as_ref()) {
            v["input_modalities"] = json!(m);
        }
        if let Some(r) = route {
            v["route"] = json!(r.route.model);
        }
        v
    }
}

/// The source `kind` and `id` name in `cfg`.
fn source_of(cfg: &RouterConfig, kind: &str, id: &str) -> Result<ModelSource, ControlError> {
    let unknown = || ControlError::NotFound(format!("model source `{kind}/{id}`"));
    match DiscoveredSourceKind::parse(kind).ok_or_else(unknown)? {
        DiscoveredSourceKind::ApiProvider => match cfg.api_provider(id) {
            Some(p) => Ok(ModelSource::ApiProvider(p.id.clone())),
            None => Err(unknown()),
        },
        DiscoveredSourceKind::Subscription => {
            let provider = SubscriptionProvider::ALL
                .into_iter()
                .find(|p| p.as_str() == id)
                .ok_or_else(unknown)?;
            if cfg
                .accounts
                .iter()
                .any(|a| a.enabled && a.provider == provider)
            {
                Ok(ModelSource::Subscription(provider))
            } else {
                Err(ControlError::NotFound(format!(
                    "an enabled {provider} account"
                )))
            }
        }
    }
}

/// The `model` of an add or remove.
fn model_arg(args: &Value) -> Result<String, ControlError> {
    let model: String = arg(args, "model")?;
    let ok = !model.is_empty()
        && model.trim() == model
        && model.chars().count() <= MAX_REMOVED_MODEL_CHARS
        && !model.chars().any(char::is_control);
    if ok {
        Ok(model)
    } else {
        Err(ControlError::Invalid(format!(
            "`model` must be 1-{MAX_REMOVED_MODEL_CHARS} characters with no control characters and no leading or trailing whitespace"
        )))
    }
}

/// The 409 for a model that is not in the state a write needs.
fn wrong_state(
    states: &SourceStates,
    model: &str,
    wanted: SourceState,
) -> Result<(), ControlError> {
    let (state, route) = states.of(model);
    if state == wanted {
        return Ok(());
    }
    let route = route.map(|r| r.route.model.clone());
    let message = match (state, &route) {
        (SourceState::Available, _) => format!("`{model}` is not added"),
        (SourceState::Added, _) => format!("`{model}` is already added"),
        (SourceState::Elsewhere, Some(r)) => format!("route `{r}` already has `{model}`"),
        (SourceState::Elsewhere, None) => format!("another route already has `{model}`"),
    };
    Err(ControlError::ModelState {
        message,
        state,
        route,
    })
}

const DISCOVERY_OFF: &str = "model discovery is off (`[catalog] enabled = false`)";

impl ControlPlane {
    fn source_states(&self, cfg: &RouterConfig, source: &ModelSource) -> SourceStates {
        let now = self.router.now();
        SourceStates::new(self.router.catalog(), cfg, source.clone(), now)
    }

    /// What `source` listed when it was last asked for discovery, by id.
    fn discovered_by(
        &self,
        cfg: &RouterConfig,
        source: &ModelSource,
    ) -> BTreeMap<String, (DiscoveredEntry, chrono::DateTime<chrono::Utc>)> {
        self.router
            .catalog()
            .listed_by(cfg, self.router.now(), |kind, id| {
                kind == source.kind()
                    && match source {
                        ModelSource::ApiProvider(p) => p == id,
                        ModelSource::Subscription(p) => cfg
                            .account(id)
                            .is_some_and(|a| a.enabled && a.provider == *p),
                    }
            })
    }

    /// `GET /api/model-sources/{kind}/{id}/models`: the source's models,
    /// each with its [`SourceState`]. A list that cannot be read still
    /// answers, with the models already routed from the source.
    pub async fn model_source_models(
        &self,
        kind: &str,
        id: &str,
        refresh: bool,
    ) -> Result<Value, ControlError> {
        let source = source_of(&self.config.current(), kind, id)?;
        let mut models: BTreeMap<String, SourceModel> = BTreeMap::new();
        let mut out = json!({"list": {"status": "ok"}, "cached": true, "truncated": false});
        if let ModelSource::ApiProvider(id) = &source {
            match self.catalog_sync.preview_api_models(id, refresh).await {
                Ok(p) => {
                    out["fetched_at"] = json!(p.fetched_at);
                    out["cached"] = json!(p.cached);
                    out["truncated"] = json!(p.truncated);
                    out["total"] = json!(p.total);
                    for m in p.models {
                        models.insert(m.id.clone(), SourceModel::listed(m));
                    }
                }
                Err(PreviewError::UnknownProvider(_)) => {
                    return Err(ControlError::NotFound(format!("api provider `{id}`")));
                }
                Err(PreviewError::NoList(_)) => {
                    out["list"] = json!({"status": "none"});
                    out["cached"] = json!(false);
                }
                Err(PreviewError::Upstream(m)) => {
                    out["list"] = json!({"status": "failed", "message": m});
                    out["cached"] = json!(false);
                }
            }
        } else if refresh {
            return Err(ControlError::Invalid(
                "a subscription's models are refreshed with POST /api/models/refresh".into(),
            ));
        }
        // Read again: the config may have changed while the list was asked.
        let cfg = self.config.current();
        let states = self.source_states(&cfg, &source);
        let discovered = self.discovered_by(&cfg, &source);
        match &source {
            ModelSource::ApiProvider(_) => {
                for r in states.added() {
                    let id = &r.route.model;
                    if !models.contains_key(id) {
                        let m = match discovered.get(id) {
                            Some((e, _)) => SourceModel::discovered(e.clone(), false),
                            None => SourceModel::unknown(id),
                        };
                        models.insert(id.clone(), m);
                    }
                }
            }
            ModelSource::Subscription(_) => {
                if !cfg.catalog.enabled {
                    out["list"] = json!({"status": "failed", "message": DISCOVERY_OFF});
                }
                if let Some(seen) = discovered.values().map(|(_, seen)| *seen).max() {
                    out["fetched_at"] = json!(seen);
                }
                out["total"] = json!(discovered.len());
                for (id, (e, _)) in discovered {
                    models.insert(id, SourceModel::discovered(e, true));
                }
            }
        }
        let models: Vec<Value> = models.into_values().map(|m| m.view(&states)).collect();
        out["models"] = json!(models);
        Ok(out)
    }

    /// `model` as the source described it last, without asking it again.
    fn held_source_model(
        &self,
        cfg: &RouterConfig,
        source: &ModelSource,
        model: &str,
    ) -> SourceModel {
        let held = match source {
            ModelSource::ApiProvider(id) => self.catalog_sync.held_api_model(id, model),
            ModelSource::Subscription(_) => None,
        };
        // Nothing known of the list: discovery's own look at it says what is
        // on it. A list that failed has nothing, as the list endpoint says.
        let listed = held.is_none();
        if let Some(m) = held.flatten() {
            return SourceModel::listed(m);
        }
        match self.discovered_by(cfg, source).remove(model) {
            Some((e, _)) => SourceModel::discovered(e, listed),
            None => SourceModel::unknown(model),
        }
    }

    /// `POST /api/model-sources/{kind}/{id}/add` `{model, details?}`: only a
    /// model no route has ([`SourceState::Available`]). An API's model need
    /// not be on its list. A subscription's must be, and takes no details:
    /// adding it only takes it off `catalog.removed_models`.
    pub async fn model_source_add(
        &self,
        kind: &str,
        id: &str,
        args: Value,
    ) -> Result<Value, ControlError> {
        let cfg = self.config.current();
        let source = source_of(&cfg, kind, id)?;
        let model = model_arg(&args)?;
        if matches!(source, ModelSource::Subscription(_))
            && args.get("details").is_some_and(|d| !d.is_null())
        {
            return Err(ControlError::Invalid(
                "`details` can only be set on a custom API's model".into(),
            ));
        }
        let details: Option<ModelDetails> =
            opt_arg(&args, "details")?.filter(|d| *d != ModelDetails::default());
        let mut extras = ModelDetails::default();
        match &source {
            ModelSource::Subscription(p) => {
                if !cfg.catalog.enabled {
                    return Err(ControlError::Invalid(DISCOVERY_OFF.into()));
                }
                if !self.discovered_by(&cfg, &source).contains_key(&model) {
                    return Err(ControlError::Invalid(format!(
                        "no enabled {p} account lists `{model}`"
                    )));
                }
            }
            ModelSource::ApiProvider(id) => {
                wrong_state(
                    &self.source_states(&cfg, &source),
                    &model,
                    SourceState::Available,
                )?;
                if let Some(d) = &details {
                    extras = d.clone();
                } else {
                    // What the provider's list says of it. No list, or not on
                    // it: the id alone says whether it makes images.
                    let list = self.catalog_sync.preview_api_models(id, false).await.ok();
                    let m = list
                        .and_then(|l| l.models.into_iter().find(|m| m.id == model))
                        .map_or_else(|| SourceModel::unknown(&model), SourceModel::listed);
                    extras.image_generation = Some(m.image_generation);
                    extras.default_effort = m.default_effort.filter(|d| m.efforts.contains(d));
                    extras.efforts = Some(m.efforts);
                }
            }
        }
        let mut refused = None;
        let mut created = false;
        let res = self.config.update(|c| {
            let mut add = || -> Result<(), ControlError> {
                let source = source_of(c, kind, id)?;
                wrong_state(
                    &self.source_states(c, &source),
                    &model,
                    SourceState::Available,
                )?;
                c.catalog.removed_models.remove(&model);
                // Asked for by its own name, by discovery's route or its own,
                // whatever an earlier route of this name was mapped to.
                if let ModelSource::ApiProvider(id) = &source
                    && let Some(p) = c.api_providers.iter_mut().find(|p| p.id == *id)
                {
                    p.model_aliases.remove(&model);
                }
                // What discovery routes from here again needs no route of
                // its own, unless there is more to say about it.
                if details.is_none()
                    && self.source_states(c, &source).of(&model).0 == SourceState::Added
                {
                    return Ok(());
                }
                let ModelSource::ApiProvider(id) = &source else {
                    // Listed a moment ago, and not any more.
                    return Err(ControlError::Invalid(format!(
                        "no enabled {id} account lists `{model}`"
                    )));
                };
                let mut route = plain_api_route(id, &model);
                extras.clone().apply(&mut route);
                c.models.push(route);
                created = true;
                Ok(())
            };
            add().map_err(|e| {
                refused = Some(e);
                CoreError::Conflict(String::new())
            })
        });
        if let Some(e) = refused {
            return Err(e);
        }
        let cfg = res?;
        // The name routes now: forget any earlier "no such model".
        self.router.catalog().evict_negative(&model);
        if created {
            self.sync_stored_route(&model);
        }
        let m = self.held_source_model(&cfg, &source, &model);
        Ok(json!({"model": m.view(&self.source_states(&cfg, &source))}))
    }

    /// `POST /api/model-sources/{kind}/{id}/remove` `{model}`: only a model
    /// routed plainly from the source ([`SourceState::Added`]). Its own
    /// route goes, and the name is remembered as removed whether or not
    /// anything lists it now, so that no later discovery pass and no wildcard
    /// brings it back. A custom API's answer has the `details` that went with
    /// the route; a subscription's has none: its route said no more than
    /// discovery does, and its add takes none.
    pub async fn model_source_remove(
        &self,
        kind: &str,
        id: &str,
        args: Value,
    ) -> Result<Value, ControlError> {
        let source = source_of(&self.config.current(), kind, id)?;
        let model = model_arg(&args)?;
        let mut refused = None;
        let mut dropped: Option<ModelRoute> = None;
        let res = self.config.update(|c| {
            let mut remove = || -> Result<(), ControlError> {
                let source = source_of(c, kind, id)?;
                wrong_state(&self.source_states(c, &source), &model, SourceState::Added)?;
                if let Some(at) = c.models.iter().position(|m| m.model == model) {
                    dropped = Some(c.models.remove(at));
                    if let ModelSource::ApiProvider(id) = &source
                        && let Some(p) = c.api_providers.iter_mut().find(|p| p.id == *id)
                    {
                        p.model_aliases.remove(&model);
                    }
                }
                let names = &mut c.catalog.removed_models;
                if names.len() >= MAX_REMOVED_MODELS && !names.contains(&model) {
                    return Err(ControlError::Conflict(format!(
                        "{MAX_REMOVED_MODELS} models are removed already, the most there can be"
                    )));
                }
                names.insert(model.clone());
                Ok(())
            };
            remove().map_err(|e| {
                refused = Some(e);
                CoreError::Conflict(String::new())
            })
        });
        if let Some(e) = refused {
            return Err(e);
        }
        let cfg = res?;
        if dropped.is_some() {
            self.sync_stored_route(&model);
        }
        let m = self.held_source_model(&cfg, &source, &model);
        let mut v = json!({"model": m.view(&self.source_states(&cfg, &source))});
        if let (Some(r), ModelSource::ApiProvider(_)) = (&dropped, &source) {
            v["details"] = serde_json::to_value(ModelDetails::of(r))?;
        }
        Ok(v)
    }

    /// `GET /api/model-directory`: look a model up in the models.dev file
    /// for one API provider, by words (`q`) or exact `id`.
    pub async fn model_directory_find(&self, args: Value) -> Result<Value, ControlError> {
        let provider: String = arg(&args, "provider")?;
        validate_resource_id("api provider", &provider)?;
        let q: Option<String> = opt_arg(&args, "q")?;
        let id: Option<String> = opt_arg(&args, "id")?;
        let lookup = match (q.as_deref().map(str::trim), id.as_deref().map(str::trim)) {
            (Some(q), None) if SEARCH_CHARS.contains(&q.chars().count()) => Lookup::Search(q),
            (Some(_), None) => {
                return Err(ControlError::Invalid(format!(
                    "`q` must be {}-{} characters",
                    SEARCH_CHARS.start(),
                    SEARCH_CHARS.end()
                )));
            }
            (None, Some(id)) if !id.is_empty() => Lookup::Id(id),
            _ => return Err(ControlError::Invalid("pass `q` or `id`".into())),
        };
        let cfg = self.config.current();
        let unknown = || ControlError::NotFound(format!("api provider `{provider}`"));
        if cfg.api_provider(&provider).is_none() {
            return Err(unknown());
        }
        let nothing = |status: &str| json!({"status": status, "exact": false, "models": []});
        if !cfg.catalog.models_dev {
            return Ok(nothing("off"));
        }
        let Some(directory) = self.model_directory.get().await else {
            return Ok(nothing("unreachable"));
        };
        // Read again: the file may have taken a while.
        let cfg = self.config.current();
        let p = cfg.api_provider(&provider).ok_or_else(unknown)?;
        let (exact, found) = directory.find(&p.base_url, lookup);
        let states = self.source_states(&cfg, &ModelSource::ApiProvider(provider.clone()));
        let models: Vec<Value> = found
            .into_iter()
            .map(|m| {
                let (state, route) = states.of(&m.id);
                let mut v = json!({
                    "id": m.id,
                    "image_generation": m.image_generation,
                    "state": state,
                });
                if let Some(n) = &m.display_name {
                    v["display_name"] = json!(n);
                }
                if let Some(w) = m.context_window {
                    v["context_window"] = json!(w);
                }
                if !m.input_modalities.is_empty() {
                    v["input_modalities"] = json!(m.input_modalities);
                }
                if !m.efforts.is_empty() {
                    v["efforts"] = json!(m.efforts);
                }
                if let Some(r) = route {
                    v["route"] = json!(r.route.model);
                }
                v
            })
            .collect();
        Ok(json!({
            "status": "ok",
            "exact": exact,
            "fetched_at": directory.fetched_at,
            "models": models,
        }))
    }
}
