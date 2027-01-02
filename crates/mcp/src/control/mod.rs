//! The control plane: one service behind both the hosted MCP tools and the
//! Admin REST API, so the two surfaces are always in parity.

mod catalog;
mod dashboard;
mod error;
mod estimates;
mod events;
mod model_sources;
mod plan_cache;
mod planning;

pub use error::ControlError;
pub use estimates::{ESTIMATES_CACHE_SECS, EstimatesCache};
pub use plan_cache::{
    CachedPlan, PLAN_CACHE_MAX_SLOTS, PLAN_CACHE_SECS, PlanCache, PlanKey, PlanRevision,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};

use pill_router_acp::{CatalogSync, HarnessManager, HomeWork, PollerLoop, SigninManager};
use pill_router_core::config::validate_resource_id;
use pill_router_core::login_end::LoginEnds;
use pill_router_core::routing::ModelPoolRouter;
use pill_router_core::usage::UsageLedger;
use pill_router_core::{
    ConfigStore, CoreResult, Database, SharedClock, SubscriptionProvider, Vault,
};
use pill_router_planner::{
    AutoConsumeScheduler, PlannerInput, PlannerInputSource, RedemptionExecutor, SharedCalibration,
};
use pill_router_proxy::ProxyState;

/// Shared control-plane service.
pub struct ControlPlane {
    pub config: ConfigStore,
    pub db: Database,
    pub vault: Arc<Vault>,
    pub clock: SharedClock,
    pub router: Arc<ModelPoolRouter>,
    pub ledger: UsageLedger,
    pub proxy: ProxyState,
    pub executor: Arc<RedemptionExecutor>,
    pub signin: Arc<SigninManager>,
    pub poller: Arc<PollerLoop>,
    /// Live model discovery (`models_catalog_refresh`, catalog status).
    pub catalog_sync: Arc<CatalogSync>,
    /// The models.dev directory, fetched only when a lookup asks for it.
    pub model_directory: pill_router_acp::ModelDirectory,
    pub harness: Arc<HarnessManager>,
    pub data_dir: PathBuf,
    /// Calibration state shared with the auto-consume scheduler, so
    /// `resets_plan` / `quotas_*` and auto-consume see the same tiers.
    pub calibration: SharedCalibration,
    /// The auto-consume scheduler (set after construction; weak to avoid a
    /// cycle, since the scheduler reads its input through this control plane).
    pub scheduler: OnceLock<Weak<AutoConsumeScheduler>>,
    /// Serializes routing priority changes (read, store, apply, log), so
    /// concurrent changes to one account never leave storage and the live
    /// board disagreeing, or log one change twice.
    pub priority_writes: std::sync::Mutex<()>,
    /// Serializes the copying of routes from the config to storage
    /// ([`ControlPlane::sync_stored_route`]).
    pub stored_routes: std::sync::Mutex<()>,
    /// Account health: evaluation, validation probes, API views.
    pub health: Arc<pill_router_acp::health::HealthMonitor>,
    /// Estimated Workspace Team quota, reused briefly by the view paths
    /// ([`ControlPlane::view_input`]); never read by planning for
    /// auto-consume or routing hints.
    pub estimates_cache: EstimatesCache,
    /// The shared planner pass of the read paths ([`ControlPlane::cached_plan`]);
    /// operator writes invalidate it.
    pub plan_cache: PlanCache,
}

/// Required argument.
pub(crate) fn arg<T: DeserializeOwned>(args: &Value, name: &str) -> Result<T, ControlError> {
    let v = args
        .get(name)
        .filter(|v| !v.is_null())
        .ok_or_else(|| ControlError::Invalid(format!("missing argument `{name}`")))?;
    serde_json::from_value(v.clone())
        .map_err(|e| ControlError::Invalid(format!("argument `{name}`: {e}")))
}

/// Optional argument (`null` counts as absent).
pub(crate) fn opt_arg<T: DeserializeOwned>(
    args: &Value,
    name: &str,
) -> Result<Option<T>, ControlError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| ControlError::Invalid(format!("argument `{name}`: {e}"))),
    }
}

fn acp_err(e: pill_router_acp::AcpError) -> ControlError {
    let msg = e.to_string();
    if matches!(e, pill_router_acp::AcpError::AccountRemoved { .. }) {
        return ControlError::Conflict(msg);
    }
    let lower = msg.to_ascii_lowercase();
    if lower.contains("not found") || lower.contains("unknown flow") {
        ControlError::NotFound(msg)
    } else if lower.contains("compliance") || lower.contains("acp-only") {
        ControlError::Compliance(msg)
    } else if lower.contains("expired")
        || lower.contains("state")
        || lower.contains("invalid")
        || lower.contains("config")
    {
        ControlError::Invalid(msg)
    } else {
        ControlError::Upstream(msg)
    }
}

/// When the login of each account that has an end ends, by account id.
pub type LoginEndsById = HashMap<String, LoginEnds>;

impl ControlPlane {
    /// Dispatch an MCP tool by name.
    pub async fn call_tool(&self, name: &str, args: Value) -> Result<Value, ControlError> {
        match name {
            "accounts_list" => self.accounts_list().await,
            "accounts_signin_providers" => self.accounts_signin_providers().await,
            "account_signin_start" => self.account_signin_start(args).await,
            "account_signin_complete" => self.account_signin_complete(args).await,
            "account_health_check" => self.account_health_check(args).await,
            "account_probe" => self.account_probe(args).await,
            "account_toggle" => self.account_toggle(args).await,
            "account_remove" => self.account_remove(args).await,
            "account_model_lock_clear" => self.account_model_lock_clear(args).await,
            "quotas_summary" => self.quotas_summary().await,
            "quotas_forecast" => self.quotas_forecast(args).await,
            "resets_plan" => self.resets_plan().await,
            "reset_spend" => self.reset_spend(args).await,
            "reset_policy_set" => self.reset_policy_set(args).await,
            "models_list" => self.models_list().await,
            "models_catalog_refresh" => self.models_catalog_refresh(args).await,
            "model_route_get" => self.model_route_get(args).await,
            "model_route_set" => self.model_route_set(args).await,
            "model_route_delete" => self.model_route_delete(args).await,
            "api_provider_list" => self.api_provider_list().await,
            "api_provider_upsert" => self.api_provider_upsert(args).await,
            "api_provider_delete" => self.api_provider_delete(args).await,
            "api_provider_models" => self.api_provider_models(args).await,
            "route_test" => self.route_test(args).await,
            "route_preview" => self.route_preview(args).await,
            "usage_series" => self.usage_series(args).await,
            "usage_stats" => self.usage_stats(args).await,
            "errors_recent" => self.errors_recent(args).await,
            "events_recent" => self.events_recent(args).await,
            "diagnostics_cache_recent" => self.diagnostics_cache_recent(args).await,
            other => Err(ControlError::NotFound(format!("tool `{other}`"))),
        }
    }

    /// Non-secret sign-in readiness of every provider (which OAuth client
    /// settings are still missing, and where to set them).
    pub async fn accounts_signin_providers(&self) -> Result<Value, ControlError> {
        Ok(json!({ "providers": self.signin.providers() }))
    }

    pub async fn account_signin_start(&self, args: Value) -> Result<Value, ControlError> {
        let provider: SubscriptionProvider = arg(&args, "provider")?;
        let mut label: String = opt_arg(&args, "label")?.unwrap_or_default();
        let account_id: Option<String> = opt_arg(&args, "account_id")?;
        if let Some(id) = &account_id {
            validate_resource_id("account", id)?;
        }
        // Left out, a new account takes its provider's default (Claude Code
        // starts on HTTP OAuth, the rest ACP-only); an explicit `false` keeps
        // a new Claude Code account ACP-only.
        let http_oauth_enabled: Option<bool> = opt_arg(&args, "http_oauth_enabled")?;
        // A new account's label follows the rename rules and is refused
        // before any OAuth flow starts. A blank one still falls back to the
        // generated account id; a re-sign keeps the account's own label.
        if account_id.is_none() && !label.trim().is_empty() {
            label = catalog::validate_account_label(&label)?;
            let cfg = self.config.current();
            if let Some(other) = catalog::label_taken_by(&cfg.accounts, provider, &label, "") {
                return Err(catalog::label_conflict(provider, &label, other));
            }
        }
        let start = self
            .signin
            .start_with(provider, &label, account_id.as_deref(), http_oauth_enabled)
            .await
            .map_err(acp_err)?;
        Ok(serde_json::to_value(start)?)
    }

    pub async fn account_signin_complete(&self, args: Value) -> Result<Value, ControlError> {
        let flow_id: String = arg(&args, "flow_id")?;
        let input: String = opt_arg(&args, "input")?.unwrap_or_default();
        let result = self
            .signin
            .complete_signin(&flow_id, &input)
            .await
            .map_err(acp_err)?;
        self.plan_cache.invalidate();
        let account = self.account_view(&result.account_id).ok();
        Ok(json!({ "result": result, "account": account }))
    }

    /// Poll one account or all of them now. Whatever the polls read
    /// (quota, grants, status) and whatever the planner hook spent, the
    /// shared planner pass starts afresh after it.
    pub async fn account_health_check(&self, args: Value) -> Result<Value, ControlError> {
        let out = self.account_health_check_inner(args).await;
        self.plan_cache.invalidate();
        out
    }

    async fn account_health_check_inner(&self, args: Value) -> Result<Value, ControlError> {
        let id: Option<String> = opt_arg(&args, "account_id")?;
        match id {
            Some(id) => {
                validate_resource_id("account", &id)?;
                if self.config.current().account(&id).is_none() {
                    return Err(ControlError::NotFound(format!("account `{id}`")));
                }
                let h = self
                    .poller
                    .account_health_check(&id)
                    .await
                    .map_err(acp_err)?;
                Ok(json!({ "accounts": [h] }))
            }
            // A health check never spends grants as a side effect: the planner
            // hook only runs when explicitly requested (or by the background poller).
            None => {
                let run_planner: bool = opt_arg(&args, "run_planner")?.unwrap_or(false);
                Ok(json!({ "accounts": self.poller.poll_accounts(None, run_planner).await }))
            }
        }
    }

    /// Run one isolated validation probe on an account now (works on a
    /// disabled account too): one tiny turn in a throwaway session that
    /// never touches grants, affinity, locks, usage or demand. Its result
    /// updates the account's health.
    pub async fn account_probe(&self, args: Value) -> Result<Value, ControlError> {
        use pill_router_acp::health::{ProbeRefusal, TRIGGER_MANUAL};
        let id: String = arg(&args, "account_id")?;
        validate_resource_id("account", &id)?;
        let model: Option<String> = opt_arg(&args, "model")?;
        let (result, _) = match self
            .health
            .probe_now_on(&id, TRIGGER_MANUAL, model.as_deref())
            .await
        {
            // The probe may change the account's health, which planning reads.
            Ok(r) => {
                self.plan_cache.invalidate();
                r
            }
            Err(ProbeRefusal::UnknownAccount) => {
                return Err(ControlError::NotFound(format!("account `{id}`")));
            }
            Err(ProbeRefusal::Unsupported(p)) => {
                return Err(ControlError::NotImplemented(format!(
                    "{} accounts have no validation probe",
                    p.as_str()
                )));
            }
            Err(ProbeRefusal::Busy) => {
                return Err(ControlError::Conflict(format!(
                    "a test turn on account `{id}` is already running"
                )));
            }
            Err(ProbeRefusal::Failed) => {
                return Err(ControlError::Internal(
                    "the test turn stopped before it finished".into(),
                ));
            }
            Err(ProbeRefusal::ModelNotAllowed(m)) if m.is_empty() => {
                return Err(ControlError::Invalid(
                    "model is not a valid model id (1-256 printable characters)".into(),
                ));
            }
            Err(ProbeRefusal::ModelNotAllowed(m)) => {
                return Err(ControlError::Invalid(format!(
                    "model `{m}` is not one account `{id}`'s plan includes"
                )));
            }
            Err(ProbeRefusal::ModelNotServed(m)) => {
                return Err(ControlError::Invalid(format!(
                    "model `{m}` is not one account `{id}` serves"
                )));
            }
            Err(ProbeRefusal::NoAllowedModel) => {
                return Err(ControlError::Conflict(format!(
                    "account `{id}` serves no model its plan includes, so it cannot be tested"
                )));
            }
        };
        let cfg = self.config.current();
        let health = cfg.account(&id).map(|a| self.health.view(a));
        Ok(json!({
            "ok": result.ok,
            "error_class": result.error_class,
            "error": result.error,
            "latency_ms": result.latency_ms,
            "model": result.model,
            "at": result.at,
            "account_health": health,
        }))
    }

    pub async fn route_test(&self, args: Value) -> Result<Value, ControlError> {
        let model: String = arg(&args, "model")?;
        let session: Option<String> = opt_arg(&args, "session")?;
        let report = pill_router_proxy::route_test(&self.proxy, &model, session.as_deref()).await;
        Ok(serde_json::to_value(report)?)
    }

    pub(crate) fn api_provider_health(&self) -> HashMap<String, Value> {
        let cfg = self.config.current();
        let routes: Vec<_> = self
            .router
            .effective_models(&cfg)
            .into_iter()
            .map(|r| r.route)
            .collect();
        self.proxy
            .pool
            .status_with(&cfg, &routes)
            .into_iter()
            .map(|h| {
                let id = h.id.clone();
                (id, serde_json::to_value(h).unwrap_or(Value::Null))
            })
            .collect()
    }

    /// Stop what runs in the account's isolated home (its harness, a device
    /// login), then delete it, never in the middle of another write to it
    /// (which would bring it back). All of it happens even if the caller goes
    /// away. The account must have left the config and storage: until then its
    /// home is kept.
    pub(crate) async fn remove_account_home(&self, id: &str, work: HomeWork) {
        let (signin, harness) = (self.signin.clone(), self.harness.clone());
        let account = id.to_string();
        let removed = work.after(async move {
            futures::join!(signin.end_logins_of(&account), harness.stop(&account));
        });
        if let Err(e) = removed.await {
            home_removal_cut_off(id, e);
        }
    }
}

/// The removal of `account`'s home did not finish (it panicked or was
/// cancelled). Logged with a fixed text: the [`tokio::task::JoinError`] can
/// quote the panic's own.
fn home_removal_cut_off(account: &str, _: tokio::task::JoinError) {
    tracing::warn!(
        account = %account,
        error = "it ended unexpectedly",
        "the removal of the account's home stopped early"
    );
}

/// The planner's auto-consume scheduler reads live state through the control plane.
#[async_trait]
impl PlannerInputSource for ControlPlane {
    async fn planner_input(&self, now: DateTime<Utc>) -> CoreResult<PlannerInput> {
        // After a hot swap the settings are the new process's: a pass still
        // running here sends nothing when it cannot know them.
        self.config.follow_after_handover()?;
        let mut input = self
            .planner_input(None)
            .map_err(|e| pill_router_core::CoreError::Invalid(e.to_string()))?;
        input.now = now;
        Ok(input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_log::{PANIC_TEXT, TestLog};

    #[tokio::test]
    async fn a_home_removal_that_panics_keeps_its_text_out_of_the_log() {
        let log = TestLog::listen();
        let task = tokio::spawn(async { panic!("{PANIC_TEXT}") });
        home_removal_cut_off("a1", task.await.unwrap_err());
        let lines = log.lines("the removal of the account's home stopped early");
        assert_eq!(lines.len(), 1, "{lines:?}");
        for part in ["WARN", "account=a1", "it ended unexpectedly"] {
            assert!(lines[0].contains(part), "{lines:?}");
        }
        assert_eq!(log.lines("hunter2"), [""; 0]);
    }
}
