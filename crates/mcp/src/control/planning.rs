//! Quotas, forecast and banked-reset operations (planner-backed).

use chrono::Duration;
use serde_json::{Value, json};
use std::sync::Weak;

use pill_router_core::SubscriptionProvider;
use pill_router_core::routing::{PlannedTierKind, account_key};
use pill_router_core::usage::UsageTotals;
use pill_router_planner::{PlannerInput, ResetPlan, plan, plan_run, runway_parts};
use pill_router_proxy::pool::CreditWarningKind;

use super::{ControlError, ControlPlane, arg, opt_arg};

impl ControlPlane {
    /// Snapshot everything the planner needs from live state.
    pub fn planner_input(&self, horizon_days: Option<u32>) -> Result<PlannerInput, ControlError> {
        let cfg = self.config.current();
        let now = self.clock.now();
        let mut input = PlannerInput::new(now);
        input.accounts = cfg.accounts.clone();
        input.quotas = self.router.quotas().snapshot();
        input.grants = self.db.list_grants()?;
        input.usage = self.db.usage_since(now - Duration::days(30))?;
        input.policy = cfg.reset_policy.clone();
        input.config = cfg.planner.clone();
        if let Some(d) = horizon_days {
            input.config.horizon_days = d.clamp(1, 30);
        }
        // Explicit and discovered routes (M8). A discovered subscription
        // route never carries an API tier (subscription wins), so a model a
        // subscription discovered never counts as API fallback here.
        input.api_fallback_available = self.router.effective_models(&cfg).iter().any(|r| {
            r.route.tiers.iter().any(|t| {
                matches!(
                    t.target,
                    pill_router_core::routing::TierTarget::ApiProviderPool { .. }
                )
            })
        });
        Ok(input)
    }

    /// Planner input augmented with the calibration history shared with the
    /// auto-consume scheduler.
    pub fn calibrated_input(
        &self,
        horizon_days: Option<u32>,
    ) -> Result<PlannerInput, ControlError> {
        let mut input = self.planner_input(horizon_days)?;
        let now = input.now;
        self.calibration.augment(&mut input, now);
        Ok(input)
    }

    pub fn build_plan(&self, horizon_days: Option<u32>) -> Result<ResetPlan, ControlError> {
        Ok(plan(&self.calibrated_input(horizon_days)?))
    }

    pub async fn quotas_summary(&self) -> Result<Value, ControlError> {
        let cfg = self.config.current();
        let now = self.clock.now();
        let input = self.calibrated_input(None)?;
        let run = plan_run(&input);
        let p = &run.plan;
        let usage_24h = self.db.usage_since(now - Duration::hours(24))?;
        let lead = self.lead_models(&usage_24h);
        let capacity = self.capacity_snapshot(&input, &run.calibration, &p.runway, &lead)?;

        // Pooled remaining capacity per canonical model across its subscription candidates.
        let mut models = Vec::new();
        for resolved in self.router.effective_models(&cfg) {
            let m = &resolved.route;
            let mut remaining = Vec::new();
            let mut api_tiers = 0usize;
            if let Ok(plan) = self.router.plan_readonly(&cfg, &m.model, None) {
                for t in &plan.tiers {
                    match &t.kind {
                        PlannedTierKind::Subscription { candidates, .. } => {
                            remaining.extend(candidates.iter().map(|c| c.remaining_pct))
                        }
                        PlannedTierKind::Api { providers } => api_tiers += providers.len(),
                    }
                }
            }
            // Tier-weighted share the model can draw now (each account
            // bounded by its tightest window; skipped accounts count as 0).
            let truthful = self.model_capacity(&cfg, &m.model, &capacity);
            models.push(json!({
                "model": m.model,
                "source": resolved.source.label(),
                "subscription_accounts_available": remaining.len(),
                "pooled_remaining_pct": truthful["pooled_remaining_pct"],
                "api_fallback_providers": api_tiers,
                "ready_accounts": truthful["ready_accounts"],
                "waiting_accounts": truthful["waiting_accounts"],
                "next_account_id": truthful["next_account_id"],
                "next_account_label": truthful["next_account_label"],
            }));
        }

        // 24h cache hit rate.
        let mut totals = UsageTotals::default();
        for r in &usage_24h {
            totals.add_rollup(r);
        }
        let cache = totals.cache_hit_rate();
        let next_up = self.next_up(&lead, &capacity, &usage_24h);

        // Attention flags.
        let mut attention = Vec::new();
        for a in &cfg.accounts {
            let v = self.account_view(&a.id)?;
            if !a.enabled {
                continue;
            }
            if v["needs_signin"].as_bool() == Some(true) {
                attention.push(
                    json!({"kind": "needs_signin", "account_id": a.id, "provider": a.provider}),
                );
            }
            if v["validation_required"].as_bool() == Some(true) {
                attention.push(json!({"kind": "validation_required", "account_id": a.id, "provider": a.provider}));
            }
            if self.router.locks().get(&account_key(&a.id), now).is_some() {
                attention
                    .push(json!({"kind": "locked", "account_id": a.id, "provider": a.provider}));
            }
        }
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

        Ok(json!({
            "headline": headline,
            "runway": p.runway,
            "models": models,
            "cache_hit_rate_24h": cache,
            "attention": attention,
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
    pub async fn quotas_forecast(&self, args: Value) -> Result<Value, ControlError> {
        let days: Option<u32> = opt_arg(&args, "days")?;
        let horizon_hours: Option<usize> = opt_arg(&args, "horizon_hours")?;
        let provider: Option<SubscriptionProvider> = opt_arg(&args, "provider")?;
        let group: Option<String> = opt_arg(&args, "group")?;
        self.detailed_forecast(horizon_hours, Some(days.unwrap_or(7)), provider, group)
    }

    pub async fn resets_plan(&self) -> Result<Value, ControlError> {
        let p = self.build_plan(None)?;
        let cfg = self.config.current();
        Ok(json!({
            "auto_consume_enabled": cfg.reset_policy.auto_consume_enabled,
            "policy": cfg.reset_policy,
            "plan": p,
            "recent_redemptions": self.db.list_redemptions(20)?,
        }))
    }

    pub async fn reset_spend(&self, args: Value) -> Result<Value, ControlError> {
        let grant_id: String = arg(&args, "grant_id")?;
        let grant = self
            .db
            .get_grant(&grant_id)?
            .ok_or_else(|| ControlError::NotFound(format!("grant `{grant_id}`")))?;
        let cfg = self.config.current();
        let account = cfg
            .account(&grant.account_id)
            .ok_or_else(|| ControlError::NotFound(format!("account `{}`", grant.account_id)))?;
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
        let rec = match scheduler {
            Some(s) => s.redeem_exclusive(account, &grant, "manual").await?,
            None => self.executor.redeem(account, &grant, "manual").await?,
        };
        Ok(json!({ "redemption": rec }))
    }
}
