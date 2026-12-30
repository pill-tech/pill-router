//! Estimated Workspace Team quota for the view paths (overview /
//! `quotas_summary`, the detailed forecast and the reset preview).
//!
//! The estimates are applied to a copy of the planner input that only those
//! views read ([`ControlPlane::view_input`]). [`ControlPlane::planner_input`]
//! (which the auto-consume scheduler plans from and publishes routing hints
//! with), `resets_plan`, the live quota graph, calibration and
//! account health never see them.

use chrono::{DateTime, Duration, Utc};
use std::sync::{Arc, Mutex};

use pill_router_acp::account_identity::META_WORKSPACE_DOMAIN;
use pill_router_core::SubscriptionProvider;
use pill_router_core::config::{RouterConfig, WorkspaceTeamEstimates};
use pill_router_core::pricing::reference_pricing;
use pill_router_core::quota::is_workspace_plan_tier;
use pill_router_core::routing::{LockKind, account_key};
use pill_router_core::team_estimate::{
    TeamEstimateInput, TeamEstimates, TeamLock, TeamSeat, estimate_pools, ledger_since,
};
use pill_router_planner::PlannerInput;
use std::collections::BTreeSet;

use super::{ControlError, ControlPlane};

/// How long computed estimates, or a failure to compute them, are reused (a
/// config change recomputes them at once).
pub const ESTIMATES_CACHE_SECS: i64 = 60;

#[derive(Debug, Clone)]
struct Cached {
    revision: u64,
    at: DateTime<Utc>,
    /// `None`: computing them failed.
    value: Option<Arc<TeamEstimates>>,
}

/// The last computed estimates (or failure), keyed on the config revision.
#[derive(Debug, Default)]
pub struct EstimatesCache {
    inner: Mutex<Option<Cached>>,
}

impl EstimatesCache {
    /// The cached result while fresh: `Some(None)` is a cached failure.
    fn get(&self, revision: u64, now: DateTime<Utc>) -> Option<Option<Arc<TeamEstimates>>> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let c = guard.as_ref()?;
        let fresh = c.revision == revision
            && now >= c.at
            && now - c.at < Duration::seconds(ESTIMATES_CACHE_SECS);
        fresh.then(|| c.value.clone())
    }

    fn put(&self, revision: u64, at: DateTime<Utc>, value: Option<Arc<TeamEstimates>>) {
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(Cached {
            revision,
            at,
            value,
        });
    }

    fn clear(&self) {
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl ControlPlane {
    /// Estimated Workspace Team quota at `now`, or `None` when
    /// `[estimates.workspace_team]` is absent or turned off. Reused for
    /// [`ESTIMATES_CACHE_SECS`] while the config is unchanged.
    ///
    /// A failure (a storage error) is returned once and then cached as no
    /// estimates (`Ok(None)`) for the same [`ESTIMATES_CACHE_SECS`], so a
    /// persistent error is retried, and warned about by
    /// [`ControlPlane::view_input`], at most once per window.
    pub fn team_estimates(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Option<Arc<TeamEstimates>>, ControlError> {
        let revision = self.config.revision();
        let cfg = self.config.current();
        let Some(team) = cfg.estimates.workspace_team_enabled() else {
            self.estimates_cache.clear();
            return Ok(None);
        };
        if let Some(hit) = self.estimates_cache.get(revision, now) {
            return Ok(hit);
        }
        match self.compute_team_estimates(now, &cfg, team) {
            Ok(est) => {
                self.estimates_cache.put(revision, now, Some(est.clone()));
                Ok(Some(est))
            }
            Err(err) => {
                self.estimates_cache.put(revision, now, None);
                Err(err)
            }
        }
    }

    fn compute_team_estimates(
        &self,
        now: DateTime<Utc>,
        cfg: &RouterConfig,
        team: &WorkspaceTeamEstimates,
    ) -> Result<Arc<TeamEstimates>, ControlError> {
        let quotas = self.router.quotas();
        let priorities = self.router.priorities().snapshot();
        let excluded = self.health.excluded_until(now);
        let mut seats = Vec::new();
        let mut running = Vec::new();
        // Seats that can join a pool: only their ledger rows and locks count.
        let mut members: BTreeSet<String> = BTreeSet::new();
        for a in cfg
            .accounts
            .iter()
            .filter(|a| a.provider == SubscriptionProvider::Antigravity)
        {
            // The stored domain alone (unlike account health): the pools were
            // sized without the seats that have none.
            let domain = self.db.account_meta(&a.id, META_WORKSPACE_DOMAIN)?;
            let q = quotas.get(&a.id);
            let rec = self.db.get_account(&a.id)?;
            let signed_out = q
                .as_ref()
                .is_some_and(|q| q.needs_signin || q.validation_required)
                || rec.as_ref().is_none_or(|r| {
                    !r.has_credential
                        || r.status == "needs_signin"
                        || r.status == "validation_required"
                });
            let active = a.enabled
                && !signed_out
                && !excluded.contains_key(&a.id)
                && !priorities.get(&a.id).is_some_and(|p| p.is_rest());
            // Only seats that can join a pool need their ledger and locks.
            if a.enabled && is_workspace_plan_tier(&a.plan_tier) && domain.is_some() {
                members.insert(a.id.clone());
                let key = account_key(&a.id);
                if let Some(l) = self
                    .router
                    .locks()
                    .get(&key, now)
                    .filter(|l| l.kind == LockKind::Hard && l.until > now)
                {
                    running.push(TeamLock {
                        account_id: a.id.clone(),
                        model: None,
                        rejected_at: l.rejected_at,
                        until: l.until,
                        reason: l.reason.clone(),
                    });
                }
                let prefix = format!("{key}:");
                for (k, l) in self.router.locks().snapshot_prefix(&prefix, now) {
                    if l.kind != LockKind::Hard || l.until <= now {
                        continue;
                    }
                    let Some(model) = k.strip_prefix(&prefix).filter(|m| !m.is_empty()) else {
                        continue;
                    };
                    running.push(TeamLock {
                        account_id: a.id.clone(),
                        model: Some(model.to_string()),
                        rejected_at: l.rejected_at,
                        until: l.until,
                        reason: l.reason.clone(),
                    });
                }
            }
            seats.push(TeamSeat {
                account_id: a.id.clone(),
                plan_tier: a.plan_tier.clone(),
                domain,
                enabled: a.enabled,
                active,
            });
        }
        // The pool seats' ledger rows only, filtered in storage: the
        // router's lock rows back to where an anchor can start, use
        // (feedback) for the last week only.
        let week_ago = now - Duration::days(7);
        let member_ids: Vec<&str> = members.iter().map(String::as_str).collect();
        let ledger = self.db.team_estimate_ledger(
            &member_ids,
            ledger_since(now, team),
            week_ago,
            now + Duration::seconds(1),
        )?;
        let rollups = self.db.usage_since(week_ago)?;
        let pricing = |m: &str| reference_pricing(cfg, m);
        let est = Arc::new(estimate_pools(
            &TeamEstimateInput {
                now,
                config: team,
                seats: &seats,
                ledger: &ledger,
                rollups: &rollups,
                running_locks: &running,
            },
            &pricing,
        ));
        Ok(est)
    }

    /// The input the view paths read: [`ControlPlane::calibrated_input`]
    /// with estimated Workspace Team quota applied when it is on. Only the
    /// overview / `quotas_summary`, the detailed forecast and the reset
    /// preview use it.
    ///
    /// Estimates never fail a view: when they cannot be computed (a storage
    /// error), the view is served without them and a warning is logged.
    pub fn view_input(&self, horizon_days: Option<u32>) -> Result<PlannerInput, ControlError> {
        let mut input = self.calibrated_input(horizon_days)?;
        match self.team_estimates(input.now) {
            Ok(Some(est)) => input.apply_team_estimates((*est).clone()),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(error = %err, "estimated Team quota left out of this view");
            }
        }
        Ok(input)
    }
}
