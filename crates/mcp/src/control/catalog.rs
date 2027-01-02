//! Control-plane operations over accounts, model routes, API providers, policy,
//! usage and errors. Every DTO here is secret-free by construction.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

use pill_router_acp::HomeWork;
use pill_router_core::catalog::{DiscoveredSourceKind, RouteSource};
use pill_router_core::config::{
    AccountConfig, ApiProviderConfig, ApiProviderDiscoveryConfig, BreakerConfig, ParamTransforms,
    Pricing, ProviderNetwork, check_provider_url, validate_resource_id,
};
use pill_router_core::events::{
    ActivityEventKind, ActivitySeverity, NewActivityEvent, summary_enabled_changed,
    summary_model_lock_cleared, summary_priority_changed,
};
use pill_router_core::grants::ConsumeMode;
use pill_router_core::harness_offer::{UnlistedHarnessModel, unlisted_harness_models};
use pill_router_core::routing::{
    LockKind, ModelRoute, RouteTier, RoutingPriority, TierTarget, account_key, account_model_key,
    api_model_key,
};
use pill_router_core::usage::{ERROR_ROLLUP_MAX_HOURS, UsageTotals};
use pill_router_core::{ApiDialect, CoreError, Modality, SecretString, SubscriptionProvider};
use pill_router_proxy::pool::is_not_public;

use super::{ControlError, ControlPlane, LoginEndsById, arg, opt_arg};

/// How an API provider save treats a saved ID.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SaveMode {
    /// Add, or update the saved API.
    Upsert,
    /// Add only; a saved ID is a conflict.
    CreateOnly,
}

/// For `Option<Option<T>>` update fields with `#[serde(default)]`: an omitted
/// field stays `None` (keep), JSON `null` becomes `Some(None)` (clear) and a
/// value becomes `Some(Some(v))` (set). Plain `Option<Option<T>>` would read
/// `null` as omitted, so a value could never be cleared.
fn deserialize_nullable_option<'de, T, D>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// An update argument: absent `None` (keep), `null` `Some(None)` (clear).
fn nullable_arg<T: serde::de::DeserializeOwned>(
    args: &Value,
    name: &str,
) -> Result<Option<Option<T>>, ControlError> {
    match args.get(name) {
        None => Ok(None),
        Some(_) => opt_arg(args, name).map(Some),
    }
}

/// Longest account label accepted, in characters.
pub const MAX_ACCOUNT_LABEL_CHARS: usize = 128;

/// Trim a new account label and reject blank, over-long or control-character values.
pub(super) fn validate_account_label(raw: &str) -> Result<String, ControlError> {
    let label = raw.trim();
    if label.is_empty() {
        return Err(ControlError::Invalid("`label` cannot be empty".into()));
    }
    if label.chars().any(char::is_control) {
        return Err(ControlError::Invalid(
            "`label` cannot contain control characters".into(),
        ));
    }
    if label.chars().count() > MAX_ACCOUNT_LABEL_CHARS {
        return Err(ControlError::Invalid(format!(
            "`label` is longer than {MAX_ACCOUNT_LABEL_CHARS} characters"
        )));
    }
    Ok(label.to_string())
}

/// Longest upstream model id accepted in `provider_upstream_models`.
pub const MAX_UPSTREAM_MODEL_CHARS: usize = 256;

/// An upstream model id (already trimmed, not blank): no control
/// characters, at most [`MAX_UPSTREAM_MODEL_CHARS`].
fn validate_upstream_model(provider: &str, upstream: &str) -> Result<(), ControlError> {
    if upstream.chars().any(char::is_control) {
        return Err(ControlError::Invalid(format!(
            "upstream model for `{provider}` cannot contain control characters"
        )));
    }
    if upstream.chars().count() > MAX_UPSTREAM_MODEL_CHARS {
        return Err(ControlError::Invalid(format!(
            "upstream model for `{provider}` is longer than {MAX_UPSTREAM_MODEL_CHARS} characters"
        )));
    }
    Ok(())
}

/// Whether `model` can name a model lock: 1-256 characters, none of them
/// a control character. Anything else is refused before any lookup.
fn valid_lock_model(model: &str) -> bool {
    !model.is_empty() && model.chars().count() <= 256 && !model.chars().any(char::is_control)
}

/// Labels compare trimmed and case-insensitively.
fn label_key(label: &str) -> String {
    label.trim().to_lowercase()
}

/// The id of another account of `provider` already labelled `label`. Labels
/// only need to be unique per provider: the same person often holds a Claude,
/// a Codex and an Antigravity account under one name.
pub(super) fn label_taken_by<'a>(
    accounts: &'a [AccountConfig],
    provider: SubscriptionProvider,
    label: &str,
    except_id: &str,
) -> Option<&'a str> {
    let key = label_key(label);
    accounts
        .iter()
        .find(|a| a.id != except_id && a.provider == provider && label_key(&a.label) == key)
        .map(|a| a.id.as_str())
}

/// The 409 for a label another account of `provider` (`other`) already uses.
pub(super) fn label_conflict(
    provider: SubscriptionProvider,
    label: &str,
    other: &str,
) -> ControlError {
    ControlError::Conflict(format!(
        "label `{label}` is already used by {} account `{other}`",
        provider.as_str()
    ))
}

impl ControlPlane {
    /// When the logins end, by account id: read once for a request that shows
    /// many accounts.
    pub fn login_ends(&self) -> Result<LoginEndsById, ControlError> {
        Ok(self.db.all_login_ends(self.clock.now())?)
    }

    pub(crate) fn account_view(&self, id: &str) -> Result<Value, ControlError> {
        self.account_view_with(id, None)
    }

    /// [`Self::account_view`], with the end of its login from `logins` if the
    /// caller has read them all.
    pub(super) fn account_view_with(
        &self,
        id: &str,
        logins: Option<&LoginEndsById>,
    ) -> Result<Value, ControlError> {
        let cfg = self.config.current();
        let acct = cfg
            .account(id)
            .ok_or_else(|| ControlError::NotFound(format!("account `{id}`")))?;
        let rec = self.db.get_account(id)?;
        let now = self.clock.now();
        let quota = self.router.quotas().get(id);
        let lock = self.router.locks().get(&account_key(id), now);
        // Locks on single models of this account (`acct:{id}:{model}`), such
        // as a model its plan does not include.
        let prefix = format!("{}:", account_key(id));
        let model_locks: Vec<Value> = self
            .router
            .locks()
            .snapshot_prefix(&prefix, now)
            .into_iter()
            .map(|(key, l)| {
                json!({
                    "model": key.strip_prefix(&prefix).unwrap_or(&key),
                    "kind": l.kind, "rejected_at": l.rejected_at,
                    "until": l.until, "reason": l.reason,
                })
            })
            .collect();
        let grants: Vec<Value> = self
            .db
            .list_unused_grants()?
            .into_iter()
            .filter(|g| g.account_id == id)
            .map(|g| {
                let expiring_soon = g
                    .expires_at
                    .is_some_and(|e| e > now && e - now < Duration::hours(48));
                json!({
                    "id": g.id, "label": g.label, "scope": g.scope, "clears": g.clears,
                    "restarts_week": g.restarts_week, "requires_limit": g.requires_limit,
                    "gives_back_weekly": g.gives_back_weekly,
                    "expires_at": g.expires_at, "usable_now": g.redeemable_at(now),
                    "resets_left": g.resets_left, "expiring_soon": expiring_soon,
                    "effective_mode": cfg.reset_policy.effective(g.provider, &g.id),
                })
            })
            .collect();
        let expiring_soon = grants
            .iter()
            .any(|g| g.get("expiring_soon").and_then(Value::as_bool) == Some(true));
        let status = rec
            .as_ref()
            .map(|r| r.status.clone())
            .unwrap_or_else(|| "pending".into());
        let needs_signin = rec.as_ref().is_none_or(|r| !r.has_credential)
            || status == "needs_signin"
            || quota.as_ref().is_some_and(|q| q.needs_signin);
        let validation_required = status == "validation_required"
            || quota.as_ref().is_some_and(|q| q.validation_required);
        // What keeps requests off a direct connection, which the account's
        // checks go around: they ask its CLI.
        let skipped = self
            .direct_connection_problem(acct)
            .filter(|_| !needs_signin && !validation_required);
        let direct_problem = skipped.as_ref().map(|(code, _)| *code);
        let (status, last_error) = match skipped {
            Some((_, why)) => ("error".to_string(), Some(why)),
            None => (status, rec.as_ref().and_then(|r| r.last_error.clone())),
        };
        // When a Claude Code account has to be signed in again.
        let login_ends = if acct.provider != SubscriptionProvider::ClaudeCode || needs_signin {
            None
        } else if let Some(logins) = logins {
            logins.get(id).copied()
        } else {
            self.db.login_ends(id, now)?
        };
        Ok(json!({
            "id": acct.id,
            "provider": acct.provider,
            "label": acct.label,
            "plan_tier": acct.plan_tier.trim(),
            // A just-signed-in Workspace account whose plan still reads as free.
            "plan_tier_pending": pill_router_acp::account_identity::workspace_tier_pending(
                &self.db,
                id,
                &acct.plan_tier,
                now,
            ),
            // Operator metadata for the portal only (never on the data plane).
            "email": pill_router_acp::account_identity::account_email(&self.db, id),
            "enabled": acct.enabled,
            "routing_priority": self.router.priorities().get(id),
            "http_oauth_enabled": acct.http_oauth_enabled,
            "http_oauth_supported": acct.provider.supports_http_oauth(),
            "status": status,
            "needs_signin": needs_signin,
            "validation_required": validation_required,
            "expiring_soon": expiring_soon,
            "last_error": last_error,
            "direct_problem": direct_problem,
            "last_checked_at": rec.as_ref().and_then(|r| r.last_checked_at),
            "credential_expires_at": rec.as_ref().and_then(|r| r.credential_expires_at),
            "login_ends": login_ends,
            "buckets": quota.as_ref().map(|q| q.buckets.clone()).unwrap_or_default(),
            "lock": lock,
            "model_locks": model_locks,
            "active_sessions": self.router.active_sessions(&account_key(id)),
            "harness": self.harness.account_metrics(id),
            "grants": grants,
            // What Google says about an Antigravity plan beyond its quota
            // (display only; `null` when none was read).
            "plan_details": (acct.provider == SubscriptionProvider::Antigravity)
                .then(|| pill_router_acp::pollers::stored_plan_details(&self.db, id))
                .flatten(),
            // Whether the account actually serves (see `account_health`).
            "account_health": self.health.view(acct),
        }))
    }

    /// The accounts that serve no `/v1` request now though they are on and
    /// signed in, for [`pill_router_planner::PlannerInput::health_excluded`]:
    /// those account health excludes, and those with a
    /// [`Self::direct_connection_problem`].
    pub(crate) fn excluded_accounts(&self, now: DateTime<Utc>) -> BTreeSet<String> {
        let cfg = self.config.current();
        let direct = cfg.accounts.iter();
        let direct = direct.filter(|a| self.direct_connection_problem(a).is_some());
        let broken = self.health.excluded_until(now).into_keys();
        broken.chain(direct.map(|a| a.id.clone())).collect()
    }

    /// Why requests skip `acct`, a Grok account connected to xAI directly, as
    /// far as its owner can do something about it: a code, and the words.
    fn direct_connection_problem(&self, acct: &AccountConfig) -> Option<(&'static str, String)> {
        if acct.provider != SubscriptionProvider::Grok || !acct.enabled || !acct.http_oauth_enabled
        {
            return None;
        }
        if self.router.cli_versions().too_old(&acct.id) {
            return Some(("cli_too_old", pill_router_core::grok::CLI_TOO_OLD.into()));
        }
        let home = pill_router_acp::harness::account_home(&self.data_dir, acct.provider, &acct.id);
        pill_router_acp::credentials::unusable_sign_in(&home)
            .map(|why| ("bad_sign_in_file", why.to_string()))
    }

    pub async fn accounts_list(&self) -> Result<Value, ControlError> {
        self.accounts_list_with(&self.login_ends()?).await
    }

    /// [`Self::accounts_list`] with the logins the request has read.
    pub async fn accounts_list_with(&self, logins: &LoginEndsById) -> Result<Value, ControlError> {
        let cfg = self.config.current();
        let accounts = cfg
            .accounts
            .iter()
            .map(|a| self.account_view_with(&a.id, Some(logins)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({ "accounts": accounts }))
    }

    pub async fn account_toggle(&self, args: Value) -> Result<Value, ControlError> {
        let id: String = arg(&args, "account_id")?;
        validate_resource_id("account", &id)?;
        let enabled: Option<bool> = opt_arg(&args, "enabled")?;
        let http: Option<bool> = opt_arg(&args, "http_oauth_enabled")?;
        let label = opt_arg::<String>(&args, "label")?
            .map(|l| validate_account_label(&l))
            .transpose()?;
        let priority = opt_arg::<String>(&args, "routing_priority")?
            .map(|p| {
                RoutingPriority::parse(&p).ok_or_else(|| {
                    ControlError::Invalid(format!(
                        "`routing_priority` must be one of {}",
                        RoutingPriority::ALL
                            .iter()
                            .map(|p| p.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                })
            })
            .transpose()?;
        if enabled.is_none() && http.is_none() && label.is_none() && priority.is_none() {
            return Err(ControlError::Invalid(
                "pass `label`, `enabled`, `http_oauth_enabled` and/or `routing_priority`".into(),
            ));
        }
        let was_enabled = self.config.current().account(&id).map(|a| a.enabled);
        if enabled.is_none() && http.is_none() && label.is_none() {
            // Only the priority changes: nothing to write to the config file.
            if was_enabled.is_none() {
                return Err(ControlError::NotFound(format!("account `{id}`")));
            }
            self.set_routing_priority(&id, priority)?;
            return self.account_view(&id);
        }
        // Checked inside the config write, so two concurrent renames can
        // never both take the same label. Re-sending the account's own label
        // (any case) is not a rename and is never refused, even where an
        // older duplicate exists.
        let mut clash: Option<(SubscriptionProvider, String)> = None;
        let res = self.config.update(|c| {
            let idx =
                c.accounts.iter().position(|a| a.id == id).ok_or_else(|| {
                    pill_router_core::CoreError::NotFound(format!("account `{id}`"))
                })?;
            let provider = c.accounts[idx].provider;
            let own = label_key(&c.accounts[idx].label);
            if let Some(other) = label
                .as_deref()
                .filter(|l| label_key(l) != own)
                .and_then(|l| label_taken_by(&c.accounts, provider, l, &id))
            {
                clash = Some((provider, other.to_string()));
                return Err(pill_router_core::CoreError::Invalid(String::new()));
            }
            let a = &mut c.accounts[idx];
            if let Some(h) = http {
                a.provider.check_http_oauth(h)?;
                a.http_oauth_enabled = h;
            }
            if let Some(e) = enabled {
                a.enabled = e;
            }
            if let Some(l) = &label {
                a.label.clone_from(l);
            }
            Ok(())
        });
        if let Some((provider, other)) = clash {
            return Err(label_conflict(
                provider,
                label.as_deref().unwrap_or_default(),
                &other,
            ));
        }
        res?;
        // Planning reads the config, health and status this writes: the
        // shared pass starts afresh once the last write is done, failed or
        // not.
        let out = self.account_toggle_writes(&id, label.as_deref(), enabled, was_enabled);
        self.plan_cache.invalidate();
        out?;
        self.set_routing_priority(&id, priority)?;
        self.account_view(&id)
    }

    /// The storage, latch, health and status writes of an account toggle,
    /// after its config write.
    fn account_toggle_writes(
        &self,
        id: &str,
        label: Option<&str>,
        enabled: Option<bool>,
        was_enabled: Option<bool>,
    ) -> Result<(), ControlError> {
        if let Some(l) = label {
            self.db.set_account_label(id, l)?;
        }
        if let Some(e) = enabled {
            if e && was_enabled == Some(false) {
                // Re-enabling is the operator saying the account was dealt
                // with: a live verification latch goes with it (the next
                // poll still flags the account if Google says so).
                let _ = pill_router_acp::validation::clear_validation_latch(
                    Some(&self.router),
                    &self.db,
                    id,
                );
                // A new health epoch: unverified, probed once.
                if let Err(e) = self.health.start_epoch(id, self.clock.now()) {
                    tracing::warn!(account = %id, error = %e, "could not start a health epoch");
                }
                // The next catalog pass probes it again, not waiting out
                // its failed-probe backoff.
                self.catalog_sync.clear_probe_backoff(id);
            }
            if was_enabled != Some(e) {
                // Only a real toggle rewrites the status: enabling an account
                // already enabled keeps `validation_required`,
                // `needs_signin` or `error` (and its reason) as they are.
                let status = if e { "active" } else { "disabled" };
                let _ = self.db.set_account_status(id, status, None);
                self.record_account_control(
                    id,
                    summary_enabled_changed(&self.account_label(id), e),
                    json!({"change": "enabled", "enabled": e}),
                );
            }
        }
        Ok(())
    }

    /// Clear the hard lock on one (account, model) pair, such as a learned
    /// model exclusion, so the router tries that pair again. `model` is the
    /// name `model_locks[].model` shows. The account-wide lock, a transient
    /// lock on the pair and every transient streak are left alone. Returns
    /// `{cleared, model, account}`; `cleared` is false when the pair held no
    /// hard lock still in force. A clear records an `account_control` event
    /// and forgets an earlier "no such model" for that name.
    pub async fn account_model_lock_clear(&self, args: Value) -> Result<Value, ControlError> {
        let id: String = arg(&args, "account_id")?;
        validate_resource_id("account", &id)?;
        let model: String = arg(&args, "model")?;
        let model = model.trim().to_string();
        if !valid_lock_model(&model) {
            return Err(ControlError::Invalid(
                "model is not a valid model id (1-256 printable characters)".into(),
            ));
        }
        if self.config.current().account(&id).is_none() {
            return Err(ControlError::NotFound(format!("account `{id}`")));
        }
        let mut reason: Option<String> = None;
        // An ended lock stays in the table until something replaces it; it
        // no longer refuses the pair, so there is nothing to clear.
        let now = self.clock.now();
        let cleared = self
            .router
            .locks()
            .clear_if(&account_model_key(&id, &model), |l| {
                let hard = l.kind == LockKind::Hard && l.active_at(now);
                if hard {
                    reason = Some(l.reason.clone());
                }
                hard
            });
        if cleared {
            self.plan_cache.invalidate();
            // A wildcard miss cached while this pair was locked would keep
            // refusing the name until it ran out.
            self.router.catalog().evict_negative(&model);
            self.record_account_control(
                &id,
                summary_model_lock_cleared(&self.account_label(&id), &model),
                json!({"change": "model_lock_cleared", "model": model, "reason": reason}),
            );
        }
        Ok(json!({
            "cleared": cleared,
            "model": model,
            "account": self.account_view(&id)?,
        }))
    }

    /// The account's display label (its id when blank or unknown).
    pub(crate) fn account_label(&self, id: &str) -> String {
        self.config
            .current()
            .account(id)
            .map(|a| a.label.trim().to_string())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| id.to_string())
    }

    /// Persist and apply a routing priority (`None`: unchanged), recording
    /// an `account_control` event when it changed.
    fn set_routing_priority(
        &self,
        id: &str,
        priority: Option<RoutingPriority>,
    ) -> Result<(), ControlError> {
        let Some(p) = priority else {
            return Ok(());
        };
        // Held through the read, the write and the event (no await inside).
        let _serial = self
            .priority_writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Re-checked under the lock: a removal that got there first must not
        // leave a priority row behind for an account that is gone.
        if self.config.current().account(id).is_none() {
            return Err(ControlError::NotFound(format!("account `{id}`")));
        }
        let before = self.router.priorities().get(id);
        // Storage first: a failed write leaves the live board untouched.
        self.db.set_account_routing_priority(id, p)?;
        self.router.priorities().set(id, p);
        self.plan_cache.invalidate();
        if before != p {
            self.record_account_control(
                id,
                summary_priority_changed(&self.account_label(id), p),
                json!({"change": "routing_priority", "from": before, "to": p}),
            );
        }
        Ok(())
    }

    fn record_account_control(&self, id: &str, summary: String, detail: Value) {
        let mut ev = NewActivityEvent::new(
            ActivityEventKind::AccountControl,
            ActivitySeverity::Info,
            summary,
        )
        .at(self.clock.now())
        .account(id)
        .detail(detail);
        if let Some(a) = self.config.current().account(id) {
            ev = ev.provider(a.provider.as_str());
        }
        self.ledger.record_activity_event(ev);
    }

    pub async fn account_remove(&self, args: Value) -> Result<Value, ControlError> {
        let id: String = arg(&args, "account_id")?;
        validate_resource_id("account", &id)?;
        // Verify the account exists *before* touching anything on disk, so a
        // typo can never delete another account's (or an unrelated) home dir.
        let in_config = self.config.current().account(&id).is_some();
        let in_db = self.db.get_account(&id)?.is_some();
        if !in_config && !in_db {
            return Err(ControlError::NotFound(format!("account `{id}`")));
        }
        // Before the account leaves the config: its id is not given to a new
        // account until its home is gone.
        let home = HomeWork::new(&self.config, &self.db, &self.data_dir, &id);
        let mut existed = false;
        self.config.update(|c| {
            let before = c.accounts.len();
            c.accounts.retain(|a| a.id != id);
            existed = c.accounts.len() != before;
            let wildcard_tiers = c.catalog.wildcards.iter_mut().flat_map(|w| &mut w.tiers);
            for t in c
                .models
                .iter_mut()
                .flat_map(|m| &mut m.tiers)
                .chain(wildcard_tiers)
            {
                if let pill_router_core::routing::TierTarget::SubscriptionPool {
                    accounts, ..
                } = &mut t.target
                {
                    accounts.retain(|a| a != &id);
                }
            }
            Ok(())
        })?;
        // Taken after the account left the config, so a priority write
        // waiting on it finds the account gone; dropped before any await.
        let wiped = {
            let _serial = self
                .priority_writes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Between a token refresh's look at the credential and its
            // writes, never in the middle: nothing it wrote is left behind.
            let wiped = pill_router_acp::credentials::credential_writes(&id, || {
                self.db.delete_account(&id)
            })?;
            // Live state goes first, so a failure below never leaves the
            // removed account's priority, quota or locks behind in memory.
            self.router.priorities().remove(&id);
            self.router.orgs().remove(&id);
            self.router.reset_lists().forget(&id);
            wiped
        };
        // Neither: another process removed it first (a hot swap's new one),
        // and may be signing it in again in this home.
        if existed || wiped {
            home.removed_account();
        }
        self.router.quotas().remove(&id);
        // The prompt capabilities its harness advertised: an account
        // re-added under this id reports its own once its harness starts.
        self.router.prompt_caps().remove(&id);
        // So does its Grok CLI's version, and what its direct connection left.
        self.router.cli_versions().remove(&id);
        self.proxy.forget_account(&id);
        self.router.locks().clear(&account_key(&id));
        // Its per-model locks too, so a later account with this id starts clean.
        self.router
            .locks()
            .clear_prefix(&format!("{}:", account_key(&id)));
        // Again in the monitor's own turn: a pass or a probe that saw the
        // account may have written after the row went.
        let health = self.health.forget(&id);
        // What it discovered goes too: an account re-added under this id
        // must not inherit discoveries it never made.
        let models =
            self.router
                .catalog()
                .forget_source(&self.db, DiscoveredSourceKind::Subscription, &id);
        self.plan_cache.invalidate();
        // Whatever failed above: a second removal finds no account, so the
        // harness and the credential in the home would stay for good.
        self.remove_account_home(&id, home).await;
        if let Err(e) = &health {
            tracing::warn!(account = %id, error = %e, "could not delete the removed account's health");
        }
        if let Err(e) = &models {
            tracing::warn!(account = %id, error = %e, "could not delete the removed account's discovered models");
        }
        health?;
        models?;
        Ok(json!({"removed": id, "was_configured": existed, "vault_entry_wiped": wiped}))
    }

    pub async fn models_list(&self) -> Result<Value, ControlError> {
        let cfg = self.config.current();
        let effective = self.router.effective_models(&cfg);
        let mut models = Vec::with_capacity(effective.len());
        for r in &effective {
            let m = &r.route;
            // Same dry run as `/v1/models` and `route_test`, so per-model
            // breakers and spend caps count here too; the summary skips the
            // per-provider health snapshot this listing never reads.
            let report = pill_router_proxy::route_test_summary(&self.proxy, &cfg, &m.model);
            let health = if report.ok {
                json!({"available": true, "targets": report.chain.len(), "first": report.selected})
            } else {
                json!({"available": false, "targets": 0, "reason": report.error})
            };
            let mut v = json!({
                "model": m.model,
                "aliases": m.aliases,
                "image_generation": m.image_generation,
                "tiers": m.tiers.len(),
                "source": r.source.label(),
                "health": health,
            });
            // Each source once, in tier order.
            let (mut apis, mut subscriptions) = (Vec::new(), Vec::new());
            for t in &m.tiers {
                match &t.target {
                    TierTarget::ApiProviderPool { providers } => {
                        for p in providers {
                            if !apis.contains(p) {
                                apis.push(p.clone());
                            }
                        }
                    }
                    TierTarget::SubscriptionPool { provider, .. } => {
                        if !subscriptions.contains(provider) {
                            subscriptions.push(*provider);
                        }
                    }
                }
            }
            v["api_providers"] = json!(apis);
            v["subscriptions"] = json!(subscriptions);
            if let RouteSource::Discovered {
                source_kind,
                sources,
            } = &r.source
            {
                v["discovered_from"] = json!({"kind": source_kind, "sources": sources});
            }
            models.push(v);
        }
        // Wildcards route at request time only; they are listed here for
        // operators, never on `/v1/models`.
        let wildcards = self.router.catalog().active_wildcards(&cfg);
        let catalog = json!({
            "enabled": cfg.catalog.enabled,
            "wildcard_enabled": cfg.catalog.wildcard_enabled,
            "poll_interval_secs": cfg.catalog.poll_interval_secs,
            "stale_ttl_secs": cfg.catalog.stale_ttl_secs,
            "last_refresh_at": self.catalog_sync.last_refresh_at(),
            "discovered_count": self.router.catalog().discovered_model_count(),
        });
        Ok(json!({ "models": models, "wildcards": wildcards, "catalog": catalog }))
    }

    /// `models_catalog_refresh`: ask providers for their model lists now
    /// (every source, one kind, or one source) and report what was
    /// refreshed. Ids, counts and plain error words only, never secrets.
    pub async fn models_catalog_refresh(&self, args: Value) -> Result<Value, ControlError> {
        let source_kind = match opt_arg::<String>(&args, "source_kind")? {
            None => None,
            Some(k) => Some(DiscoveredSourceKind::parse(&k).ok_or_else(|| {
                ControlError::Invalid(format!(
                    "argument `source_kind`: expected `subscription` or `api_provider`, got `{k}`"
                ))
            })?),
        };
        let source_id: Option<String> = opt_arg(&args, "source_id")?;
        let scope = pill_router_acp::RefreshScope {
            source_kind,
            source_id,
        };
        let summary = self
            .catalog_sync
            .refresh(&scope)
            .await
            .map_err(|e| match e {
                pill_router_acp::RefreshScopeError::UnknownSource(_) => {
                    ControlError::NotFound(e.to_string())
                }
                pill_router_acp::RefreshScopeError::DiscoveryDisabled(_) => {
                    ControlError::Invalid(e.to_string())
                }
            })?;
        Ok(serde_json::to_value(summary)?)
    }

    /// `api_provider_models`: one API provider's model list, asked now for
    /// picking a model by hand (`refresh: true` skips the short-lived
    /// cache). Works whether or not the provider's discovery is on, and
    /// never adds the models to the catalog. Ids, names and plain error
    /// words only, never secrets.
    pub async fn api_provider_models(&self, args: Value) -> Result<Value, ControlError> {
        let id: String = arg(&args, "id")?;
        validate_resource_id("api provider", &id)?;
        let refresh: bool = opt_arg(&args, "refresh")?.unwrap_or(false);
        let preview = self
            .catalog_sync
            .preview_api_models(&id, refresh)
            .await
            .map_err(|e| match e {
                pill_router_acp::PreviewError::UnknownProvider(_) => {
                    ControlError::NotFound(format!("api provider `{id}`"))
                }
                pill_router_acp::PreviewError::NoList(m)
                | pill_router_acp::PreviewError::Upstream(m) => {
                    ControlError::Upstream(format!("could not list the models of `{id}`: {m}"))
                }
            })?;
        Ok(serde_json::to_value(preview)?)
    }

    pub async fn model_route_get(&self, args: Value) -> Result<Value, ControlError> {
        let model: String = arg(&args, "model")?;
        let cfg = self.config.current();
        let resolved = self
            .router
            .resolve_route(&cfg, &model)
            .ok_or_else(|| ControlError::NotFound(format!("model `{model}`")))?;
        let mut v = serde_json::to_value(&resolved.route)?;
        v["source"] = serde_json::to_value(&resolved.source)?;
        if matches!(resolved.source, RouteSource::Explicit) {
            // Warn only: an explicit route is operator intent and keeps
            // routing as configured.
            let rows = self.router.catalog().discovered();
            let unlisted: Vec<UnlistedHarnessModel> =
                unlisted_harness_models(&cfg, &rows, self.clock.now())
                    .into_iter()
                    .filter(|u| u.model == resolved.route.model)
                    .collect();
            v["unlisted_harness_models"] = serde_json::to_value(unlisted)?;
        }
        Ok(v)
    }

    pub async fn model_route_set(&self, args: Value) -> Result<Value, ControlError> {
        let model: String = arg(&args, "model")?;
        let model_name = model.clone();
        let tiers: Vec<RouteTier> = arg(&args, "tiers")?;
        let aliases: Vec<String> = opt_arg(&args, "aliases")?.unwrap_or_default();
        let image_generation: bool = opt_arg(&args, "image_generation")?.unwrap_or(false);
        // Effort overrides: an absent key keeps the route's current value
        // (callers that only edit tiers, like the portal, must not wipe
        // them); `null` or `[]` clears it.
        let efforts: Option<Vec<String>> = match args.get("efforts") {
            None => None,
            Some(Value::Null) => Some(Vec::new()),
            Some(_) => opt_arg(&args, "efforts")?,
        };
        let default_effort: Option<Option<String>> = match args.get("default_effort") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(_) => Some(opt_arg(&args, "default_effort")?),
        };
        // Speed overrides, the same way: absent keeps, `null`/`[]` clears.
        let speeds: Option<Vec<String>> = match args.get("speeds") {
            None => None,
            Some(Value::Null) => Some(Vec::new()),
            Some(_) => opt_arg(&args, "speeds")?,
        };
        let default_speed: Option<Option<String>> = match args.get("default_speed") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(_) => Some(opt_arg(&args, "default_speed")?),
        };
        // What the model is and takes, the same way.
        let display_name: Option<Option<String>> = nullable_arg(&args, "display_name")?
            .map(|n: Option<String>| n.map(|n| n.trim().to_string()));
        let context_window: Option<Option<u64>> = nullable_arg(&args, "context_window")?;
        let input_modalities: Option<Option<Vec<Modality>>> =
            nullable_arg(&args, "input_modalities")?;
        // Per API provider, the upstream model this route's name maps to
        // (`model_aliases[model]`), set in the same write as the route.
        // Left out: every provider keeps its aliases. `null`, blank or the
        // route's own name: the provider sends the name as it is.
        let upstream: Option<BTreeMap<String, Option<String>>> =
            opt_arg(&args, "provider_upstream_models")?;
        let upstream: Option<BTreeMap<String, Option<String>>> = upstream
            .map(|m| {
                m.into_iter()
                    .map(|(id, v)| {
                        let v = v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                        if let Some(u) = &v {
                            validate_upstream_model(&id, u)?;
                        }
                        Ok((id, v))
                    })
                    .collect::<Result<_, ControlError>>()
            })
            .transpose()?;
        let upstream_given = upstream.clone();
        let next = self.config.update(move |c| {
            if let Some(map) = &upstream {
                for (id, up) in map {
                    let p = c
                        .api_providers
                        .iter_mut()
                        .find(|p| &p.id == id)
                        .ok_or_else(|| {
                            pill_router_core::CoreError::Invalid(format!(
                                "`provider_upstream_models` names unknown api provider `{id}`"
                            ))
                        })?;
                    match up.as_deref().filter(|u| *u != model) {
                        Some(u) => {
                            p.model_aliases.insert(model.clone(), u.to_string());
                        }
                        None => {
                            p.model_aliases.remove(&model);
                        }
                    }
                }
            }
            let existing = c.models.iter().find(|m| m.model == model);
            let efforts_given = efforts.is_some();
            let efforts = efforts
                .or_else(|| existing.map(|m| m.efforts.clone()))
                .unwrap_or_default();
            let default_effort = match default_effort {
                Some(d) => d,
                // Kept only while it still fits the efforts: a new effort
                // list without it drops the old default.
                None => existing.and_then(|m| m.default_effort.clone()).filter(|d| {
                    if efforts_given {
                        efforts.contains(d)
                    } else {
                        efforts.is_empty() || efforts.contains(d)
                    }
                }),
            };
            let speeds_given = speeds.is_some();
            let speeds = speeds
                .or_else(|| existing.map(|m| m.speeds.clone()))
                .unwrap_or_default();
            let default_speed = match default_speed {
                Some(d) => d,
                None => existing.and_then(|m| m.default_speed.clone()).filter(|d| {
                    if speeds_given {
                        speeds.contains(d)
                    } else {
                        speeds.is_empty() || speeds.contains(d)
                    }
                }),
            };
            let display_name =
                display_name.unwrap_or_else(|| existing.and_then(|m| m.display_name.clone()));
            let context_window =
                context_window.unwrap_or_else(|| existing.and_then(|m| m.context_window));
            let input_modalities = input_modalities
                .unwrap_or_else(|| existing.and_then(|m| m.input_modalities.clone()));
            let route = ModelRoute {
                model: model.clone(),
                aliases,
                display_name,
                context_window,
                image_generation,
                efforts,
                default_effort,
                speeds,
                default_speed,
                input_modalities,
                tiers,
            };
            // An explicit route brings a removed name back.
            c.catalog.removed_models.remove(&route.model);
            match c.models.iter_mut().find(|m| m.model == route.model) {
                Some(m) => *m = route,
                None => c.models.push(route),
            }
            Ok(())
        })?;
        let route = next
            .models
            .iter()
            .find(|m| m.model == model_name)
            .cloned()
            .ok_or_else(|| ControlError::NotFound(format!("model `{model_name}`")))?;
        // The names now route explicitly: forget any earlier "no such model".
        let catalog = self.router.catalog();
        for name in std::iter::once(&route.model).chain(&route.aliases) {
            catalog.evict_negative(name);
        }
        self.sync_stored_route(&route.model);
        let mut v = serde_json::to_value(&route)?;
        if let Some(map) = upstream_given {
            // What each named provider now sends upstream for this name.
            let applied: serde_json::Map<String, Value> = map
                .keys()
                .filter_map(|id| next.api_provider(id))
                .map(|p| {
                    (
                        p.id.clone(),
                        p.model_aliases
                            .get(&route.model)
                            .map_or(Value::Null, |u| json!(u)),
                    )
                })
                .collect();
            v["provider_upstream_models"] = Value::Object(applied);
        }
        Ok(v)
    }

    /// Make the stored copy of the route named `model` match the live config,
    /// after a write that set or deleted it. The config is what routes; the
    /// copy only follows it. So it goes by the config as it is now, one
    /// caller at a time: whichever of two racing writes gets here last still
    /// stores what is live. A copy that cannot be written is logged and no
    /// more, for the change itself is made.
    pub fn sync_stored_route(&self, model: &str) {
        let _serial = self
            .stored_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cfg = self.config.current();
        let stored = match cfg.models.iter().find(|m| m.model == model) {
            Some(r) => self.db.save_model_route(r),
            None => self.db.delete_model_route(model).map(|_| ()),
        };
        if let Err(e) = stored {
            tracing::warn!(model = ?model, error = %e, "could not update the stored copy of a model route");
        }
    }

    pub async fn model_route_delete(&self, args: Value) -> Result<Value, ControlError> {
        let model: String = arg(&args, "model")?;
        if !self
            .config
            .current()
            .models
            .iter()
            .any(|m| m.model == model)
        {
            return Err(ControlError::NotFound(format!("model `{model}`")));
        }
        let mut existed = false;
        self.config.update(|c| {
            let before = c.models.len();
            c.models.retain(|m| m.model != model);
            existed = c.models.len() != before;
            Ok(())
        })?;
        // A concurrent delete may have won between the check and the update.
        if !existed {
            return Err(ControlError::NotFound(format!("model `{model}`")));
        }
        self.sync_stored_route(&model);
        Ok(json!({"deleted": true, "model": model}))
    }

    pub(crate) fn provider_view(&self, p: &ApiProviderConfig) -> Result<Value, ControlError> {
        let keys = self.db.list_api_provider_keys(&p.id)?;
        Ok(json!({
            "id": p.id,
            "name": p.name,
            "dialect": p.dialect,
            "base_url": p.base_url,
            "enabled": p.enabled,
            "headers": p.display_headers(),
            "model_aliases": p.model_aliases,
            "transforms": p.transforms,
            "daily_cap_usd": p.daily_cap_usd,
            "monthly_cap_usd": p.monthly_cap_usd,
            "weight": p.weight,
            "priority": p.priority,
            "pricing": p.pricing,
            "breaker": p.breaker,
            "discovery": p.discovery,
            "network": p.network,
            "keys": keys.iter().map(|k| json!({"id": k.id, "hint": k.hint})).collect::<Vec<_>>(),
        }))
    }

    pub async fn api_provider_list(&self) -> Result<Value, ControlError> {
        let cfg = self.config.current();
        let health = self.api_provider_health();
        let providers = cfg
            .api_providers
            .iter()
            .map(|p| {
                let mut v = self.provider_view(p)?;
                if let Some(h) = health.get(&p.id) {
                    v["health"] = h.clone();
                }
                Ok(v)
            })
            .collect::<Result<Vec<_>, ControlError>>()?;
        Ok(json!({ "providers": providers }))
    }

    /// MCP `api_provider_upsert` and `PUT /api/providers/{id}`: add the API,
    /// or update it if the ID is saved.
    pub async fn api_provider_upsert(&self, args: Value) -> Result<Value, ControlError> {
        self.api_provider_save(args, SaveMode::Upsert).await
    }

    /// `POST /api/providers`: add only. A saved ID is a 409 `conflict` and
    /// nothing is changed (config, keys, credit state, preview).
    pub async fn api_provider_create(&self, args: Value) -> Result<Value, ControlError> {
        self.api_provider_save(args, SaveMode::CreateOnly).await
    }

    async fn api_provider_save(&self, args: Value, mode: SaveMode) -> Result<Value, ControlError> {
        #[derive(Deserialize)]
        struct Upsert {
            id: String,
            #[serde(default)]
            name: Option<String>,
            dialect: ApiDialect,
            base_url: String,
            #[serde(default)]
            api_keys: Vec<SecretString>,
            #[serde(default)]
            headers: Option<BTreeMap<String, String>>,
            #[serde(default)]
            model_aliases: Option<BTreeMap<String, String>>,
            #[serde(default)]
            transforms: Option<ParamTransforms>,
            #[serde(default, deserialize_with = "deserialize_nullable_option")]
            daily_cap_usd: Option<Option<f64>>,
            #[serde(default, deserialize_with = "deserialize_nullable_option")]
            monthly_cap_usd: Option<Option<f64>>,
            #[serde(default)]
            weight: Option<u32>,
            #[serde(default)]
            priority: Option<i32>,
            #[serde(default)]
            pricing: Option<Pricing>,
            #[serde(default)]
            breaker: Option<BreakerConfig>,
            #[serde(default)]
            enabled: Option<bool>,
            #[serde(default)]
            discovery: Option<ApiProviderDiscoveryConfig>,
        }
        let u: Upsert =
            serde_json::from_value(args).map_err(|e| ControlError::Invalid(e.to_string()))?;
        validate_resource_id("api provider", &u.id)?;
        // Refuse an empty key before the config write: the vault step after
        // it would refuse it anyway, but by then the API is saved and a
        // retried add hits a 409.
        if u.api_keys.iter().any(SecretString::is_empty) {
            return Err(ControlError::Invalid("api key must not be empty".into()));
        }
        // Looked up before the config write lock is taken.
        let network = match check_provider_url(&u.id, &u.base_url) {
            Ok(url) => self.proxy.http.provider_network(&url).await,
            Err(e) => {
                // One stored already stays, refused when it is used, so the
                // rest of the provider can still be edited. The update
                // refuses it should the stored one have changed by then.
                let cfg = self.config.current();
                let stored = cfg.api_provider(&u.id);
                if stored.is_none_or(|p| p.base_url != u.base_url) {
                    return Err(e.into());
                }
                ProviderNetwork::Public
            }
        };
        let id = u.id.clone();
        let mut was = None;
        self.config.update(|c| {
            let existing = c.api_providers.iter().position(|p| p.id == u.id);
            // Checked under the config write lock, so two adds of one ID (or
            // an add racing an upsert) cannot both write.
            if mode == SaveMode::CreateOnly && existing.is_some() {
                return Err(CoreError::Conflict(format!(
                    "api provider `{}` already exists; change it with PUT /api/providers/{}",
                    u.id, u.id
                )));
            }
            let mut p = match existing {
                Some(i) => c.api_providers[i].clone(),
                None => ApiProviderConfig {
                    id: u.id.clone(),
                    name: String::new(),
                    dialect: u.dialect,
                    base_url: u.base_url.clone(),
                    api_keys: Vec::new(),
                    headers: BTreeMap::new(),
                    model_aliases: BTreeMap::new(),
                    transforms: ParamTransforms::default(),
                    retry_statuses: vec![408, 429, 500, 502, 503, 504, 529],
                    breaker: BreakerConfig::default(),
                    daily_cap_usd: None,
                    monthly_cap_usd: None,
                    weight: 1,
                    priority: 0,
                    pricing: Pricing::default(),
                    enabled: true,
                    timeout_secs: 600,
                    discovery: ApiProviderDiscoveryConfig::default(),
                    input_modalities: BTreeMap::new(),
                    file_ids: false,
                    network: None,
                },
            };
            was = p.network.replace(network);
            p.dialect = u.dialect;
            p.base_url = u.base_url.clone();
            if let Some(n) = &u.name {
                p.name = n.clone();
            }
            if let Some(h) = &u.headers {
                p.headers = h.clone();
            }
            if let Some(a) = &u.model_aliases {
                p.model_aliases = a.clone();
            }
            if let Some(t) = &u.transforms {
                p.transforms = t.clone();
            }
            if let Some(d) = u.daily_cap_usd {
                p.daily_cap_usd = d;
            }
            if let Some(m) = u.monthly_cap_usd {
                p.monthly_cap_usd = m;
            }
            if let Some(w) = u.weight {
                p.weight = w;
            }
            if let Some(pr) = u.priority {
                p.priority = pr;
            }
            if let Some(pr) = &u.pricing {
                p.pricing = pr.clone();
            }
            if let Some(b) = &u.breaker {
                p.breaker = b.clone();
            }
            if let Some(e) = u.enabled {
                p.enabled = e;
            }
            if let Some(d) = &u.discovery {
                p.discovery = d.clone();
            }
            match existing {
                Some(i) => c.api_providers[i] = p,
                None => c.api_providers.push(p),
            }
            Ok(())
        })?;
        if was != Some(network) {
            tracing::info!(provider = %id, from = ?was, to = ?network, "API provider network mark set");
        }
        let cfg = self.config.current();
        let p = cfg
            .api_provider(&id)
            .ok_or_else(|| ControlError::Internal("provider vanished after upsert".into()))?;
        self.db
            .upsert_api_provider_meta(&p.id, p.dialect.as_str(), &p.base_url)?;
        for key in &u.api_keys {
            self.db.add_api_provider_key(&self.vault, &id, key)?;
        }
        if (was, network) == (Some(ProviderNetwork::Public), ProviderNetwork::Local) {
            // What it was refused for is allowed now: serve it at once.
            self.proxy.pool.clear_not_public(p);
            let locks = self.router.locks();
            for (key, _) in locks.snapshot_prefix(&api_model_key(&id, ""), self.router.now()) {
                locks.clear_if(&key, |l| {
                    l.kind == LockKind::Transient && is_not_public(&l.reason)
                });
            }
        }
        if !u.api_keys.is_empty() {
            // New keys may have fresh credit: drop the old credit verdict.
            self.proxy.pool.clear_credit_state(&id);
        }
        // Its address, headers or keys may have changed: list it afresh.
        self.catalog_sync.invalidate_api_preview(&id);
        self.provider_view(p)
    }

    /// `POST /api/providers/{id}/discovery`: switch one API's automatic
    /// model discovery (`enabled`). Its include and exclude lists, its list
    /// path and everything else stay.
    pub async fn api_provider_discovery_set(&self, args: Value) -> Result<Value, ControlError> {
        let id: String = arg(&args, "id")?;
        validate_resource_id("api provider", &id)?;
        let enabled: bool = arg(&args, "enabled")?;
        let next = self.config.update(|c| {
            let p = c.api_providers.iter_mut().find(|p| p.id == id);
            let p = p.ok_or_else(|| CoreError::NotFound(format!("api provider `{id}`")))?;
            p.discovery.enabled = enabled;
            Ok(())
        })?;
        let p = next
            .api_provider(&id)
            .ok_or_else(|| ControlError::NotFound(format!("api provider `{id}`")))?;
        self.provider_view(p)
    }

    pub async fn api_provider_delete(&self, args: Value) -> Result<Value, ControlError> {
        let id: String = arg(&args, "id")?;
        let cfg = self.config.current();
        if cfg.api_provider(&id).is_none() {
            return Err(ControlError::NotFound(format!("api provider `{id}`")));
        }
        let referenced: Vec<String> = cfg
            .models
            .iter()
            .filter(|m| {
                m.tiers.iter().any(|t| {
                    matches!(&t.target, pill_router_core::routing::TierTarget::ApiProviderPool { providers } if providers.contains(&id))
                })
            })
            .map(|m| m.model.clone())
            .collect();
        // Wildcard rules drawing on the provider: kept with their other
        // tiers, or dropped when it was their only one.
        let uses_provider = |t: &pill_router_core::routing::RouteTier| matches!(&t.target, pill_router_core::routing::TierTarget::ApiProviderPool { providers } if providers.contains(&id));
        let (wildcards_removed, wildcards_updated): (Vec<_>, Vec<_>) = cfg
            .catalog
            .wildcards
            .iter()
            .filter(|w| w.tiers.iter().any(uses_provider))
            .partition(|w| {
                w.tiers.iter().all(|t| match &t.target {
                    pill_router_core::routing::TierTarget::ApiProviderPool { providers } => {
                        providers.iter().all(|p| p == &id)
                    }
                    _ => false,
                })
            });
        let wildcards_removed: Vec<String> = wildcards_removed
            .into_iter()
            .map(|w| w.pattern.clone())
            .collect();
        let wildcards_updated: Vec<String> = wildcards_updated
            .into_iter()
            .map(|w| w.pattern.clone())
            .collect();
        self.config.update(|c| {
            c.api_providers.retain(|p| p.id != id);
            for m in &mut c.models {
                for t in &mut m.tiers {
                    if let pill_router_core::routing::TierTarget::ApiProviderPool { providers } = &mut t.target {
                        providers.retain(|p| p != &id);
                    }
                }
                m.tiers.retain(|t| {
                    !matches!(&t.target, pill_router_core::routing::TierTarget::ApiProviderPool { providers } if providers.is_empty())
                });
            }
            c.models.retain(|m| !m.tiers.is_empty());
            for w in &mut c.catalog.wildcards {
                for t in &mut w.tiers {
                    if let pill_router_core::routing::TierTarget::ApiProviderPool { providers } = &mut t.target {
                        providers.retain(|p| p != &id);
                    }
                }
                w.tiers.retain(|t| {
                    !matches!(&t.target, pill_router_core::routing::TierTarget::ApiProviderPool { providers } if providers.is_empty())
                });
            }
            c.catalog.wildcards.retain(|w| !w.tiers.is_empty());
            Ok(())
        })?;
        self.db.delete_api_provider(&id)?;
        // Its discoveries go too: a provider re-created under this id must
        // not inherit models it never listed.
        self.router
            .catalog()
            .forget_source(&self.db, DiscoveredSourceKind::ApiProvider, &id)?;
        // A provider re-created under this id starts without old verdicts.
        self.proxy.pool.clear_credit_state(&id);
        self.catalog_sync.invalidate_api_preview(&id);
        Ok(json!({
            "deleted": id,
            "routes_updated": referenced,
            "wildcards_updated": wildcards_updated,
            "wildcards_removed": wildcards_removed,
        }))
    }

    pub async fn reset_policy_set(&self, args: Value) -> Result<Value, ControlError> {
        let global: Option<bool> = opt_arg(&args, "auto_consume_enabled")?;
        let provider: Option<SubscriptionProvider> = opt_arg(&args, "provider")?;
        let grant: Option<String> = opt_arg(&args, "grant_id")?;
        let mode: Option<ConsumeMode> = opt_arg(&args, "mode")?;
        if global.is_none() && mode.is_none() {
            return Err(ControlError::Invalid(
                "pass `auto_consume_enabled` and/or `mode`".into(),
            ));
        }
        if mode.is_some() && provider.is_none() && grant.is_none() {
            return Err(ControlError::Invalid(
                "`mode` needs `provider` or `grant_id`".into(),
            ));
        }
        if provider.is_some() && grant.is_some() {
            return Err(ControlError::Invalid(
                "set `provider` or `grant_id`, not both".into(),
            ));
        }
        let next = self.config.update(|c| {
            if let Some(g) = global {
                c.reset_policy.auto_consume_enabled = g;
            }
            if let Some(m) = mode {
                if let Some(p) = provider {
                    if m == ConsumeMode::Inherit {
                        c.reset_policy.per_provider.remove(&p);
                    } else {
                        c.reset_policy.per_provider.insert(p, m);
                    }
                }
                if let Some(g) = &grant {
                    if m == ConsumeMode::Inherit {
                        c.reset_policy.per_grant.remove(g);
                    } else {
                        c.reset_policy.per_grant.insert(g.clone(), m);
                    }
                }
            }
            Ok(())
        })?;
        if let Some(g) = global {
            self.db
                .set_reset_policy("global", if g { "auto" } else { "suggest_only" })?;
        }
        if let Some(m) = mode {
            let mode_s = serde_json::to_value(m)?
                .as_str()
                .unwrap_or("inherit")
                .to_string();
            if let Some(p) = provider {
                self.db
                    .set_reset_policy(&format!("provider:{p}"), &mode_s)?;
            }
            if let Some(g) = &grant {
                self.db.set_reset_policy(&format!("grant:{g}"), &mode_s)?;
            }
        }
        self.plan_cache.invalidate();
        Ok(json!({ "policy": next.reset_policy }))
    }

    pub async fn usage_stats(&self, args: Value) -> Result<Value, ControlError> {
        let hours: i64 = opt_arg(&args, "hours")?.unwrap_or(24);
        let hours = hours.clamp(1, 720);
        let since = self.clock.now() - Duration::hours(hours);
        let rows = self.db.usage_since(since)?;
        let mut by_model: BTreeMap<String, UsageTotals> = BTreeMap::new();
        let mut by_target: BTreeMap<String, UsageTotals> = BTreeMap::new();
        let mut overall = UsageTotals::default();
        for r in &rows {
            by_model.entry(r.model.clone()).or_default().add_rollup(r);
            by_target.entry(r.target.clone()).or_default().add_rollup(r);
            overall.add_rollup(r);
        }
        let fmt = |m: &BTreeMap<String, UsageTotals>| -> Value {
            m.iter()
                .map(|(k, t)| {
                    (
                        k.clone(),
                        json!({
                            "requests": t.requests, "input_tokens": t.input_tokens, "output_tokens": t.output_tokens,
                            "reasoning_tokens": t.reasoning_tokens, "cache_read_tokens": t.cache_read_tokens,
                            "cache_write_tokens": t.cache_write_tokens, "cache_hit_rate": t.cache_hit_rate(),
                            "api_equiv_usd": t.api_equiv_usd, "actual_api_usd": t.actual_api_usd,
                        }),
                    )
                })
                .collect::<serde_json::Map<_, _>>()
                .into()
        };
        let subscription_value: f64 = by_target
            .iter()
            .filter(|(k, _)| k.starts_with("acct:"))
            .map(|(_, t)| t.api_equiv_usd)
            .sum();
        Ok(json!({
            "window_hours": hours,
            "overall": {
                "requests": overall.requests,
                "cache_hit_rate": overall.cache_hit_rate(),
                "subscription_value_usd": subscription_value,
                "paid_api_usd": overall.actual_api_usd,
            },
            "by_model": fmt(&by_model),
            "by_target": fmt(&by_target),
            "live": self.ledger.live().snapshot(),
        }))
    }

    /// Recent failures, newest first; with `rollup_hours` (1..=168) also
    /// `rollup`: failure counts per UTC hour and `{client, model, kind}`
    /// over that many hours, the current one included.
    pub async fn errors_recent(&self, args: Value) -> Result<Value, ControlError> {
        // Numbers or numeric text (the admin query string carries text).
        let limit = super::events::int_arg(&args, "limit")?.unwrap_or(50);
        if limit < 0 {
            return Err(ControlError::Invalid(
                "argument `limit`: must not be negative".into(),
            ));
        }
        let rollup_hours = match super::events::int_arg(&args, "rollup_hours")? {
            None => None,
            Some(h) => Some(
                u32::try_from(h)
                    .ok()
                    .filter(|h| (1..=ERROR_ROLLUP_MAX_HOURS).contains(h))
                    .ok_or_else(|| {
                        ControlError::Invalid(format!(
                            "argument `rollup_hours`: must be 1..={ERROR_ROLLUP_MAX_HOURS}"
                        ))
                    })?,
            ),
        };
        let events = self.db.recent_errors(limit.clamp(1, 500) as usize)?;
        let upstream = events
            .iter()
            .filter(|e| e.provenance == pill_router_core::usage::ErrorProvenance::Upstream)
            .count();
        let mut out = json!({
            "errors": events,
            "counts": {"upstream": upstream, "local": events.len() - upstream},
        });
        if let Some(h) = rollup_hours {
            let rollup = self.db.error_rollup(self.clock.now(), h)?;
            out["rollup"] =
                serde_json::to_value(rollup).map_err(|e| ControlError::Internal(e.to_string()))?;
        }
        Ok(out)
    }

    /// Recent served replies' cache diagnostics from the in-memory ring,
    /// newest first: by client-visible `message_ids` (at most 256), from
    /// `since_ms` (inclusive) and/or up to `limit` (default 200, 1..=1000).
    /// Digests, enums and counters only; private replies are never held.
    pub async fn diagnostics_cache_recent(&self, args: Value) -> Result<Value, ControlError> {
        let ids: Vec<String> = opt_arg(&args, "message_ids")?.unwrap_or_default();
        let since_ms: Option<i64> = opt_arg(&args, "since_ms")?;
        let limit: Option<usize> = opt_arg(&args, "limit")?;
        let q = pill_router_proxy::CacheDiagQuery::new(&ids, since_ms, limit)
            .map_err(ControlError::Invalid)?;
        serde_json::to_value(self.proxy.cache_diag_ring.lookup(&q))
            .map_err(|_| ControlError::Internal("cannot encode cache diagnostics".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Caps {
        #[serde(default, deserialize_with = "deserialize_nullable_option")]
        cap: Option<Option<f64>>,
    }

    fn cap(v: Value) -> Option<Option<f64>> {
        serde_json::from_value::<Caps>(v).unwrap().cap
    }

    #[test]
    fn a_lock_model_is_one_to_256_characters_without_control_characters() {
        assert!(valid_lock_model("claude-opus-5-5"));
        assert!(valid_lock_model("models/gemini 4 neon"));
        assert!(valid_lock_model(&"é".repeat(256)));
        assert!(!valid_lock_model(""));
        assert!(!valid_lock_model(&"m".repeat(257)));
        assert!(!valid_lock_model("a\nb"));
        assert!(!valid_lock_model("a\u{7f}"));
    }

    #[test]
    fn nullable_option_distinguishes_omitted_null_and_value() {
        assert_eq!(cap(json!({})), None);
        assert_eq!(cap(json!({"cap": null})), Some(None));
        assert_eq!(cap(json!({"cap": 2.5})), Some(Some(2.5)));
    }
}
