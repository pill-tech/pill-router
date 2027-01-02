//! Quotas, forecast and banked-reset operations (planner-backed).

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Weak;
use std::time::Instant;

use pill_router_core::SubscriptionProvider;
use pill_router_core::config::RouterConfig;
use pill_router_core::login_end::LoginEnds;
use pill_router_core::routing::{PlannedTierKind, TierTarget, account_key};
use pill_router_core::storage::RedemptionRecord;
use pill_router_core::usage::UsageTotals;
use pill_router_planner::{
    ForecastOptions, LastTry, MAX_DEMAND_MULTIPLIER, MIN_DEMAND_MULTIPLIER, PlannerInput,
    preview_reset_grant, runway_parts,
};
use pill_router_proxy::pool::CreditWarningKind;

use super::{ControlError, ControlPlane, LoginEndsById, PlanKey, arg, opt_arg};

/// Milliseconds since `t` (debug timings).
pub(crate) fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// A ledger row as the API shows it: the stored fields as they are, and what
/// the planner reads in them about the last try ([`LastTry`]).
#[derive(serde::Serialize)]
struct RedemptionView {
    #[serde(flatten)]
    record: RedemptionRecord,
    not_sent: bool,
    sign_in_needed: bool,
    earlier_try_at: Option<DateTime<Utc>>,
}

impl From<RedemptionRecord> for RedemptionView {
    fn from(record: RedemptionRecord) -> Self {
        let LastTry {
            not_sent,
            sign_in_needed,
            earlier_try_at,
        } = LastTry::of(&record);
        Self {
            record,
            not_sent,
            sign_in_needed,
            earlier_try_at,
        }
    }
}

/// Whether some route sends `provider`'s subscription spill on to a paid API
/// tier: a `SubscriptionPool` tier of that provider followed, at a later
/// index, by an `ApiProviderPool` tier naming at least one API provider that
/// exists in `cfg` and is enabled (the router skips the rest).
fn provider_has_api_fallback(
    cfg: &RouterConfig,
    routes: &[Vec<TierTarget>],
    provider: SubscriptionProvider,
) -> bool {
    routes.iter().any(|tiers| {
        tiers
            .iter()
            .position(
                |t| matches!(t, TierTarget::SubscriptionPool { provider: p, .. } if *p == provider),
            )
            .is_some_and(|i| {
                tiers[i + 1..].iter().any(|t| match t {
                    TierTarget::ApiProviderPool { providers } => providers
                        .iter()
                        .any(|id| cfg.api_provider(id).is_some_and(|p| p.enabled)),
                    _ => false,
                })
            })
    })
}

/// The forecast's `provider` argument: a provider (`antigravity`), or an
/// Antigravity lane shown as its own provider (`antigravity:gemini`,
/// `antigravity:claude_gpt`), which narrows to that lane as `group` would.
fn forecast_provider_arg(
    args: &Value,
) -> Result<(Option<SubscriptionProvider>, Option<String>), ControlError> {
    let Some(raw) = opt_arg::<String>(args, "provider")? else {
        return Ok((None, None));
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok((None, None));
    }
    let invalid = || {
        ControlError::Invalid(format!(
            "`provider` must be one of {}, antigravity:gemini, antigravity:claude_gpt",
            SubscriptionProvider::ALL
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    };
    let (name, lane) = match raw.split_once(':') {
        Some((p, l)) => (p, Some(l.trim().to_ascii_lowercase())),
        None => (raw, None),
    };
    let provider = name
        .trim()
        .parse::<SubscriptionProvider>()
        .map_err(|_| invalid())?;
    match lane {
        None => Ok((Some(provider), None)),
        Some(l)
            if provider == SubscriptionProvider::Antigravity
                && pill_router_core::quota::ANTIGRAVITY_LANES.contains(&l.as_str()) =>
        {
            Ok((Some(provider), Some(l)))
        }
        Some(_) => Err(invalid()),
    }
}

/// `demand_multiplier`: a number (MCP) or its text (HTTP query), finite and
/// within `0.25..=4`. Absent, `null` or empty text is no multiplier.
fn demand_multiplier_arg(args: &Value) -> Result<Option<f64>, ControlError> {
    let invalid = || {
        ControlError::Invalid(format!(
            "argument `demand_multiplier` must be a number from {MIN_DEMAND_MULTIPLIER} to {MAX_DEMAND_MULTIPLIER}"
        ))
    };
    let m = match args.get("demand_multiplier") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Number(n)) => n.as_f64().ok_or_else(invalid)?,
        Some(Value::String(s)) if s.trim().is_empty() => return Ok(None),
        Some(Value::String(s)) => s.trim().parse::<f64>().map_err(|_| invalid())?,
        Some(_) => return Err(invalid()),
    };
    if !m.is_finite() || !(MIN_DEMAND_MULTIPLIER..=MAX_DEMAND_MULTIPLIER).contains(&m) {
        return Err(invalid());
    }
    Ok(Some(m))
}

/// `offline_accounts`: a list of account ids (MCP) or comma-separated text
/// (HTTP query). Ids are trimmed, empty ones skipped and repeats dropped.
fn offline_accounts_arg(args: &Value) -> Result<BTreeSet<String>, ControlError> {
    let invalid = || {
        ControlError::Invalid(
            "argument `offline_accounts` must be a list of account ids or comma-separated text"
                .into(),
        )
    };
    let raw: Vec<String> = match args.get("offline_accounts") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) => s.split(',').map(str::to_string).collect(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map(str::to_string).ok_or_else(invalid))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(invalid()),
    };
    Ok(raw
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect())
}

/// `dry_run`: a boolean (MCP) or `1`/`true`/`0`/`false` (HTTP query).
/// Absent or `null` is `false`.
fn dry_run_arg(args: &Value) -> Result<bool, ControlError> {
    let invalid = || ControlError::Invalid("argument `dry_run` must be true or false".into());
    match args.get("dry_run") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" => Ok(true),
            "0" | "false" => Ok(false),
            _ => Err(invalid()),
        },
        Some(_) => Err(invalid()),
    }
}

impl ControlPlane {
    /// Snapshot everything the planner needs from live state.
    pub fn planner_input(&self, horizon_days: Option<u32>) -> Result<PlannerInput, ControlError> {
        let cfg = self.config.current();
        let now = self.clock.now();
        let mut input = PlannerInput::new(now);
        input.accounts = cfg.accounts.clone();
        input.quotas = self.router.quotas().snapshot();
        // A used one can never be sent again, however long it is still listed:
        // it must not take the place of one that can.
        input.grants = self.db.list_unused_grants()?;
        input.usage = self.db.usage_since(now - Duration::days(30))?;
        input.leave_out_antigravity_value();
        input.policy = cfg.reset_policy.clone();
        input.config = cfg.planner.clone();
        if let Some(d) = horizon_days {
            input.config.horizon_days = pill_router_planner::clamp_horizon_days(d);
        }
        // Explicit and discovered routes (M8). A discovered subscription
        // route never carries an API tier (subscription wins), so a model a
        // subscription discovered never counts as API fallback here. Each
        // provider is judged on its own routes: an API tier behind another
        // provider's subscriptions never catches this one's spill.
        let routes = self.router.effective_models(&cfg);
        let tiers: Vec<Vec<TierTarget>> = routes
            .iter()
            .map(|r| r.route.tiers.iter().map(|t| t.target.clone()).collect())
            .collect();
        // Every provider gets its own entry, accounts enabled or not, so none
        // ever borrows another's fallback through the global default.
        input.api_fallback_by_provider = SubscriptionProvider::ALL
            .iter()
            .map(|&p| (p, provider_has_api_fallback(&cfg, &tiers, p)))
            .collect();
        input.api_fallback_available = input.api_fallback_by_provider.values().any(|&v| v);
        // Hard-locked (quota-exhausted) accounts serve nothing until their
        // lock ends, even when their last quota reading still shows headroom.
        // Transient overload locks last seconds and stay out of the hourly
        // simulation. An Antigravity seat's lock the router lifts itself on a
        // clean poll is expected to end once its full windows refresh.
        (input.active_locks, input.lock_heals) = self.hard_locks_and_heals(&input.quotas);
        // An account locked on every model its provider is asked for (its
        // plan does not include them, or they are out for now) serves none
        // of that demand, whatever its quota reading shows.
        input.active_model_locks = self.hard_model_locks();
        // Resting accounts serve nothing and get no grant schedule.
        input.routing_priorities = self.router.priorities().snapshot();
        // Excluded accounts serve nothing either; capacity counts them on
        // their own.
        input.health_excluded = self.excluded_accounts(input.now);
        Ok(input)
    }

    /// Planner input augmented with the calibration history shared with the
    /// auto-consume scheduler.
    pub fn calibrated_input(
        &self,
        horizon_days: Option<u32>,
    ) -> Result<PlannerInput, ControlError> {
        let t = Instant::now();
        let mut input = self.planner_input(horizon_days)?;
        let input_ms = ms(t);
        let t = Instant::now();
        let now = input.now;
        self.calibration.augment(&mut input, now);
        // What holds resets back right now (a refused or unclear try, an
        // account awaiting its re-check, a provider cooling down), so the
        // views show what the scheduler's next pass would do.
        match self.scheduler.get().and_then(|s| s.upgrade()) {
            Some(s) => s.apply_holds(&mut input, now),
            None => {
                input.refused_grants = pill_router_planner::recently_refused_grants(&self.db)?;
                input.redeem_cooldowns = self.executor.redeem_cooldowns(now);
            }
        }
        tracing::debug!(
            target: "pill_router::timing",
            phase = "calibrated_input",
            input_ms,
            augment_ms = ms(t),
            "calibrated planner input built"
        );
        Ok(input)
    }

    pub async fn quotas_summary(&self) -> Result<Value, ControlError> {
        self.quotas_summary_with(&self.login_ends()?).await
    }

    /// [`Self::quotas_summary`] with the logins the request has read.
    pub async fn quotas_summary_with(&self, logins: &LoginEndsById) -> Result<Value, ControlError> {
        let started = Instant::now();
        // A view: estimated Workspace Team quota shows here when it is on.
        // The planner pass is shared and reused briefly (`cached_plan`).
        let cached = self.cached_plan(PlanKey::VIEW).await?;
        let plan_ms = ms(started);
        let cfg = self.config.current();
        let now = self.clock.now();
        let (input, run) = (&cached.input, &cached.run);
        let p = &run.plan;
        let t = Instant::now();
        let usage_24h = self.db.usage_since(now - Duration::hours(24))?;
        let lead = self.lead_models(&usage_24h);
        let usage_ms = ms(t);
        let t = Instant::now();
        // Capacity reads live quota, locks and health over the pass, so a
        // fresh reading shows at once; the runway is the pass's.
        let capacity = self.capacity_snapshot(
            &self.live_input(input),
            &run.calibration,
            &p.runway,
            &run.world.demand.family_shares(),
            &lead,
        )?;
        let capacity_ms = ms(t);
        let t = Instant::now();

        // Pooled remaining capacity per canonical model across its subscription candidates.
        let mut models = Vec::new();
        for resolved in self.router.effective_models(&cfg) {
            let m = &resolved.route;
            let mut remaining = Vec::new();
            let mut api_tiers = 0usize;
            if let Ok(plan) = self.router.plan_readonly(&cfg, &m.model, None) {
                for t in &plan.tiers {
                    match &t.kind {
                        PlannedTierKind::Subscription { candidates, .. } => remaining.extend(
                            candidates
                                .iter()
                                .filter(|c| !capacity.excludes(&c.account_id))
                                .map(|c| c.remaining_pct),
                        ),
                        PlannedTierKind::Api { providers } => api_tiers += providers.len(),
                    }
                }
            }
            // Tier-weighted share the model can draw now (each account
            // bounded by its tightest window; skipped accounts count as 0).
            let truthful = self.model_capacity(&cfg, &m.model, &capacity);
            let mut entry = json!({
                "model": m.model,
                "source": resolved.source.label(),
                "subscription_accounts_available": remaining.len(),
                "pooled_remaining_pct": truthful["pooled_remaining_pct"],
                "unmetered_accounts": truthful["unmetered_accounts"],
                "quota_known": truthful["quota_known"],
                "api_fallback_providers": api_tiers,
                "ready_accounts": truthful["ready_accounts"],
                "waiting_accounts": truthful["waiting_accounts"],
                "next_account_id": truthful["next_account_id"],
                "next_account_label": truthful["next_account_label"],
            });
            // Present only when estimated members count in the figures.
            for key in ["quota_estimated", "estimated_accounts"] {
                if let Some(v) = truthful.get(key) {
                    entry[key] = v.clone();
                }
            }
            models.push(entry);
        }

        let models_ms = ms(t);
        // 24h cache hit rate.
        let mut totals = UsageTotals::default();
        for r in &usage_24h {
            totals.add_rollup(r);
        }
        let cache = totals.cache_hit_rate();
        let t = Instant::now();
        let next_up = self.next_up(&lead, &capacity, &usage_24h);
        let next_up_ms = ms(t);

        // Attention flags.
        let t = Instant::now();
        let mut attention = Vec::new();
        let mut logins_ending = Vec::new();
        for a in &cfg.accounts {
            if !a.enabled {
                continue;
            }
            let v = self.account_view_with(&a.id, Some(logins))?;
            if v["needs_signin"].as_bool() == Some(true) {
                attention.push(
                    json!({"kind": "needs_signin", "account_id": a.id, "provider": a.provider}),
                );
            }
            if v["validation_required"].as_bool() == Some(true) {
                attention.push(json!({"kind": "validation_required", "account_id": a.id, "provider": a.provider}));
            }
            if let Ok(Some(ends)) =
                serde_json::from_value::<Option<LoginEnds>>(v["login_ends"].clone())
                && ends.soon(now)
            {
                logins_ending.push((a.id.as_str(), ends));
            }
            // An excluded account is never flagged as locked: account health
            // flags a broken one, `direct_problem` is on the account itself.
            if self.router.locks().get(&account_key(&a.id), now).is_some()
                && self.router.health().excluded(&a.id).is_none()
                && v["direct_problem"].is_null()
            {
                attention
                    .push(json!({"kind": "locked", "account_id": a.id, "provider": a.provider}));
            }
        }
        // One flag for all Claude Code logins that end soon. They still
        // work, so no count of accounts that need something includes them.
        if let Some(ends) = LoginEnds::spanning(logins_ending.iter().map(|(_, e)| *e)) {
            let ids: Vec<&str> = logins_ending.iter().map(|(id, _)| *id).collect();
            attention.push(json!({
                "kind": "logins_ending",
                "provider": SubscriptionProvider::ClaudeCode,
                "accounts": ids,
                "earliest": ends.earliest,
                "latest": ends.latest,
                "estimated": ends.estimated,
            }));
        }
        // Account health: one `account_health` flag per enabled suspect or
        // broken account, one `tenant_drain` flag per drained Workspace
        // domain instead of its accounts. With the `account_health` activity
        // events, this list is the hook an assistant reads; the router sends
        // nothing itself.
        let (account_health, health_flags) = self.health.summary();
        attention.extend(health_flags);
        // API provider models whose upstream reported a credit problem: one
        // flag per (provider, model); the headline counts providers.
        let mut credit_warnings = 0usize;
        for prov in &cfg.api_providers {
            let warnings = self.proxy.pool.credit_warnings(&prov.id);
            if warnings.is_empty() {
                continue;
            }
            credit_warnings += 1;
            let name = if prov.name.is_empty() {
                prov.id.as_str()
            } else {
                prov.name.as_str()
            };
            for w in warnings {
                let kind = match w.kind {
                    CreditWarningKind::LowCredit => "low_credit",
                    CreditWarningKind::Exhausted => "credit_exhausted",
                };
                attention.push(json!({
                    "kind": kind,
                    "provider_id": prov.id,
                    "provider_name": name,
                    "model": w.model,
                    "message": w.message,
                    "at": w.at,
                }));
            }
        }
        for r in &p.recommendations {
            if r.expires_at
                .is_some_and(|e| e > now && e - now < Duration::hours(48))
            {
                attention.push(json!({"kind": "grant_expiring", "grant_id": r.grant_id, "account_id": r.account_id, "expires_at": r.expires_at}));
            }
        }

        // Plain-English headline: "3.8 days Claude Code · 14+ days Codex ·
        // No recent usage: Antigravity · 87% cache hit".
        let mut parts = runway_parts(&p.runway, false);
        if totals.requests > 0 {
            parts.push(format!("{:.0}% cache hit", cache * 100.0));
        }
        let needs = attention
            .iter()
            .filter(|a| a["kind"] == "needs_signin")
            .count();
        if needs > 0 {
            parts.push(format!(
                "{needs} account{} need{} sign-in",
                if needs == 1 { "" } else { "s" },
                if needs == 1 { "s" } else { "" }
            ));
        }
        let unhealthy: usize = attention
            .iter()
            .map(|a| match a["kind"].as_str() {
                Some("account_health") => 1,
                Some("tenant_drain") => a["accounts"].as_array().map_or(0, Vec::len),
                _ => 0,
            })
            .sum();
        if unhealthy > 0 {
            parts.push(format!(
                "{unhealthy} account{} not serving",
                if unhealthy == 1 { "" } else { "s" }
            ));
        }
        if credit_warnings > 0 {
            parts.push(format!(
                "{credit_warnings} API provider{} need{} credit",
                if credit_warnings == 1 { "" } else { "s" },
                if credit_warnings == 1 { "s" } else { "" }
            ));
        }
        let headline = if parts.is_empty() {
            "No subscription accounts yet".to_string()
        } else {
            parts.join(" · ")
        };
        tracing::debug!(
            target: "pill_router::timing",
            phase = "quotas_summary",
            plan_ms,
            usage_ms,
            capacity_ms,
            models_ms,
            next_up_ms,
            attention_ms = ms(t),
            total_ms = ms(started),
            "quotas summary built"
        );

        Ok(json!({
            "headline": headline,
            "runway": p.runway,
            "models": models,
            "cache_hit_rate_24h": cache,
            "attention": attention,
            "account_health": account_health,
            "auto_consume_enabled": cfg.reset_policy.auto_consume_enabled,
            "planner_summary": p.summary,
            "capacity": capacity,
            "next_up": next_up,
            "usage_24h": {
                "requests": totals.requests,
                "api_equiv_usd": (totals.api_equiv_usd * 100.0).round() / 100.0,
                "actual_api_usd": (totals.actual_api_usd * 100.0).round() / 100.0,
                "saved_vs_api_usd": ((totals.api_equiv_usd - totals.actual_api_usd).max(0.0) * 100.0).round() / 100.0,
                "cache_hit_rate": cache,
            },
        }))
    }

    /// Hourly projection with and without smart resets. `horizon_hours`
    /// (`1..=720`) wins over the legacy `days` (`1..=30`, default 7);
    /// `provider` and `group` narrow the result. The legacy per-point fields
    /// (`t`, `without_resets`, `with_resets`, `api_spill_usd_*`) are kept.
    ///
    /// What-if (read-only; nothing live changes): `demand_multiplier`
    /// (`0.25..=4`), `offline_accounts` (simulated offline) and
    /// `preview_grant_id` (simulated as redeemed now). Any of them runs a
    /// fast single pass and adds `what_if` with the change in plain English.
    pub async fn quotas_forecast(&self, args: Value) -> Result<Value, ControlError> {
        let days: Option<u32> = opt_arg(&args, "days")?;
        let horizon_hours: Option<usize> = opt_arg(&args, "horizon_hours")?;
        let (provider, lane) = forecast_provider_arg(&args)?;
        let group: Option<String> = opt_arg::<String>(&args, "group")?
            .filter(|g| !g.trim().is_empty())
            .or(lane);
        let demand_multiplier = demand_multiplier_arg(&args)?;
        let offline_accounts = offline_accounts_arg(&args)?;
        let preview_grant_id: Option<String> = opt_arg::<String>(&args, "preview_grant_id")?
            .map(|g| g.trim().to_string())
            .filter(|g| !g.is_empty());
        let cfg = self.config.current();
        if let Some(id) = offline_accounts.iter().find(|id| cfg.account(id).is_none()) {
            return Err(ControlError::NotFound(format!("account `{id}`")));
        }
        if let Some(gid) = &preview_grant_id
            && self.db.get_grant(gid)?.is_none()
        {
            return Err(ControlError::NotFound(format!("grant `{gid}`")));
        }
        if let Some(gid) = &preview_grant_id
            && !self.db.list_unused_grants()?.iter().any(|g| g.id == *gid)
        {
            return Err(already_used(gid));
        }
        let what_if = ForecastOptions {
            demand_multiplier,
            offline_accounts,
            preview_grant_id,
            ..ForecastOptions::default()
        };
        self.detailed_forecast(
            horizon_hours,
            Some(days.unwrap_or(7)),
            provider,
            group,
            what_if,
        )
        .await
    }

    pub async fn resets_plan(&self) -> Result<Value, ControlError> {
        // The planning input (no estimates), as auto-consume plans; shared
        // and reused briefly (`cached_plan`).
        let cached = self.cached_plan(PlanKey::PLAN).await?;
        let cfg = self.config.current();
        let recent = self.db.list_redemptions(20)?.into_iter();
        let recent: Vec<RedemptionView> = recent.map(Into::into).collect();
        Ok(json!({
            "auto_consume_enabled": cfg.reset_policy.auto_consume_enabled,
            "policy": cfg.reset_policy,
            "plan": cached.run.plan,
            "recent_redemptions": recent,
        }))
    }

    /// Redeem a banked grant now. With `dry_run` it only previews what
    /// redeeming now would do (see [`Self::reset_preview`]): nothing is
    /// stored, locked or sent upstream.
    pub async fn reset_spend(&self, args: Value) -> Result<Value, ControlError> {
        let grant_id: String = arg(&args, "grant_id")?;
        let dry_run = dry_run_arg(&args)?;
        let grant = self
            .db
            .get_grant(&grant_id)?
            .ok_or_else(|| ControlError::NotFound(format!("grant `{grant_id}`")))?;
        let cfg = self.config.current();
        let account = cfg
            .account(&grant.account_id)
            .ok_or_else(|| ControlError::NotFound(format!("account `{}`", grant.account_id)))?;
        if dry_run {
            return self.reset_preview(&grant_id);
        }
        if cfg.reset_policy.effective(grant.provider, &grant.id)
            == pill_router_core::grants::EffectiveConsume::Hold
        {
            return Err(ControlError::Invalid(format!(
                "grant `{grant_id}` is on hold; change its policy first"
            )));
        }
        if !grant.redeemable_at(self.clock.now()) {
            return Err(ControlError::Invalid(format!(
                "grant `{grant_id}` cannot be redeemed now (paused, expired, cooling down or used)"
            )));
        }
        // Share the scheduler's single-flight lock so a manual spend never
        // overlaps an auto-consume pass for the same grant.
        let scheduler = self.scheduler.get().and_then(Weak::upgrade);
        let executor = self.executor.clone();
        let account = account.clone();
        // A client that disconnects drops this request. While it waits for
        // its turn that withdraws the reset: the one before it may have
        // refilled the pool. From then on it runs in its own task, so a call
        // already sent is still recorded and held.
        let turn = match scheduler {
            Some(s) => Some((s.turn().await, s)),
            None => None,
        };
        let task = tokio::spawn(async move {
            match turn {
                Some((turn, s)) => s.redeem_in_turn(turn, &account, &grant, "manual").await,
                None => executor.redeem(&account, &grant, "manual").await,
            }
        });
        let rec = task.await.map_err(reset_cut_off)?;
        // Tried or done, the grant's state may have moved: plan afresh.
        self.plan_cache.invalidate();
        Ok(json!({ "redemption": RedemptionView::from(rec?) }))
    }

    /// Dry run of redeeming `grant_id` now: the forecast without and with it
    /// (one pass each, no search) for its provider. Read-only: no redeemer
    /// call, no grant lock and no stored row. On hold or not redeemable now
    /// still answers, with those flags and a plain-English summary.
    fn reset_preview(&self, grant_id: &str) -> Result<Value, ControlError> {
        let input = self.view_input(None)?;
        // It is stored, so the planner only leaves it out when it is used.
        let preview =
            preview_reset_grant(&input, grant_id).ok_or_else(|| already_used(grant_id))?;
        Ok(serde_json::to_value(preview)?)
    }
}

/// What a dry run says about a stored grant that was already redeemed: there
/// is nothing left of it to simulate.
fn already_used(grant_id: &str) -> ControlError {
    ControlError::Invalid(format!("grant `{grant_id}` was already used"))
}

/// A reset whose task did not finish (it panicked or was cancelled). The log
/// and the caller get a fixed message each: the [`tokio::task::JoinError`] can
/// quote the panic's text, which can quote a provider's reply.
fn reset_cut_off(_: tokio::task::JoinError) -> ControlError {
    tracing::error!("manual reset failed: it ended unexpectedly");
    ControlError::Internal("the reset was cut off; it may have gone through".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_log::{PANIC_TEXT, TestLog};

    /// A panicked reset is a fixed internal error and a fixed log line: the
    /// panic's text reaches neither.
    #[tokio::test]
    async fn a_panicked_reset_answers_a_fixed_message() {
        let log = TestLog::listen();
        let task = tokio::spawn(async { panic!("{PANIC_TEXT}") });
        let e = task.await.map_err(reset_cut_off).unwrap_err();
        assert!(
            matches!(&e, ControlError::Internal(m) if m == "the reset was cut off; it may have gone through"),
            "{e:?}"
        );
        assert_eq!(log.lines("manual reset failed").len(), 1);
        assert_eq!(log.lines("hunter2"), [""; 0]);
    }

    fn sub(provider: SubscriptionProvider) -> TierTarget {
        TierTarget::SubscriptionPool {
            provider,
            accounts: Vec::new(),
            harness_model: None,
        }
    }

    fn api(id: &str) -> TierTarget {
        TierTarget::ApiProviderPool {
            providers: vec![id.into()],
        }
    }

    /// A config with API providers `paid` (enabled) and `off` (disabled).
    fn config() -> RouterConfig {
        let provider = |id: &str, enabled: bool| {
            serde_json::from_value(json!({
                "id": id,
                "dialect": "openai_chat",
                "base_url": "http://127.0.0.1:9/v1",
                "enabled": enabled,
            }))
            .unwrap()
        };
        RouterConfig {
            api_providers: vec![provider("paid", true), provider("off", false)],
            ..RouterConfig::default()
        }
    }

    #[test]
    fn api_fallback_is_judged_per_provider() {
        let cfg = config();
        let cc = SubscriptionProvider::ClaudeCode;
        let cx = SubscriptionProvider::Codex;
        // Codex spills onto a paid API tier; Claude Code routes are
        // subscription-only.
        let routes = vec![vec![sub(cx), api("paid")], vec![sub(cc)]];
        assert!(provider_has_api_fallback(&cfg, &routes, cx));
        assert!(!provider_has_api_fallback(&cfg, &routes, cc));
        // An API tier ahead of the subscription tier never catches its spill.
        let routes = vec![vec![api("paid"), sub(cc)]];
        assert!(!provider_has_api_fallback(&cfg, &routes, cc));
        // Behind another provider's tier, after this one's: it does.
        let routes = vec![vec![sub(cc), sub(cx), api("paid")]];
        assert!(provider_has_api_fallback(&cfg, &routes, cc));
        assert!(provider_has_api_fallback(&cfg, &routes, cx));
        assert!(!provider_has_api_fallback(&cfg, &[], cc));
    }

    #[test]
    fn a_disabled_or_unknown_api_provider_is_no_fallback() {
        let cfg = config();
        let cc = SubscriptionProvider::ClaudeCode;
        // The router skips disabled and unknown API providers, so the
        // subscription's spill has nowhere paid to go.
        for id in ["off", "gone"] {
            let routes = vec![vec![sub(cc), api(id)]];
            assert!(!provider_has_api_fallback(&cfg, &routes, cc), "{id}");
        }
        // One usable provider in the tier is enough.
        let routes = vec![vec![
            sub(cc),
            TierTarget::ApiProviderPool {
                providers: vec!["off".into(), "gone".into(), "paid".into()],
            },
        ]];
        assert!(provider_has_api_fallback(&cfg, &routes, cc));
    }

    #[test]
    fn forecast_provider_accepts_antigravity_lanes() {
        let ag = SubscriptionProvider::Antigravity;
        let parse = |v: Value| forecast_provider_arg(&json!({ "provider": v }));
        assert_eq!(parse(json!("antigravity")).unwrap(), (Some(ag), None));
        assert_eq!(
            parse(json!("antigravity:gemini")).unwrap(),
            (Some(ag), Some("gemini".into()))
        );
        assert_eq!(
            parse(json!("antigravity:claude_gpt")).unwrap(),
            (Some(ag), Some("claude_gpt".into()))
        );
        assert_eq!(parse(json!(null)).unwrap(), (None, None));
        assert_eq!(parse(json!("")).unwrap(), (None, None));
        for bad in ["antigravity:other", "codex:gemini", "nope"] {
            assert!(parse(json!(bad)).is_err(), "{bad}");
        }
    }
}
