//! One shared planner pass for the read paths (overview / `quotas_summary`,
//! `/api/quotas`, `resets_plan` and the detailed forecast without a
//! what-if).
//!
//! A full pass (calibrated input plus [`plan_run`]: a beam search over every
//! banked grant) takes seconds on a large fleet, so it is reused for up to
//! [`PLAN_CACHE_SECS`], keyed on what changes its result (view or planning
//! input, days, horizon). Callers asking at the same time wait on one pass
//! (single flight), which runs on the blocking pool, never on an async
//! worker. A config change (its revision) or an operator write
//! ([`PlanCache::invalidate`]) starts a new pass. What-if forecasts and the
//! reset preview never read it.

use chrono::{DateTime, Duration, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use pill_router_planner::{PlanRun, PlannerInput, plan_run};

use super::planning::ms;
use super::{ControlError, ControlPlane};

/// How long a planner pass is reused, in seconds.
pub const PLAN_CACHE_SECS: i64 = 30;

/// What a cached pass was planned from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PlanKey {
    /// The view input ([`ControlPlane::view_input`]: estimated Workspace
    /// Team quota applied when on) or the planning one
    /// ([`ControlPlane::calibrated_input`]), which never carries estimates.
    pub view: bool,
    /// `horizon_days` override (`None`: the configured one).
    pub days: Option<u32>,
    /// Exact horizon in hours (`None`: `horizon_days * 24`).
    pub horizon_hours: Option<usize>,
}

impl PlanKey {
    /// The overview's pass: view input, configured horizon.
    pub const VIEW: PlanKey = PlanKey {
        view: true,
        days: None,
        horizon_hours: None,
    };
    /// `resets_plan`'s pass: planning input, configured horizon.
    pub const PLAN: PlanKey = PlanKey {
        view: false,
        days: None,
        horizon_hours: None,
    };
}

/// A planner pass and the input it ran on.
pub struct CachedPlan {
    pub input: PlannerInput,
    pub run: PlanRun,
}

type PlanResult = Result<Arc<CachedPlan>, Arc<ControlError>>;
type SharedPlan = Shared<BoxFuture<'static, PlanResult>>;

struct Slot {
    epoch: u64,
    revision: u64,
    at: DateTime<Utc>,
    plan: SharedPlan,
}

#[derive(Default)]
struct Inner {
    /// Bumped by every [`PlanCache::invalidate`].
    epoch: u64,
    slots: HashMap<PlanKey, Slot>,
}

/// The shared passes, one per [`PlanKey`].
#[derive(Default)]
pub struct PlanCache {
    inner: Mutex<Inner>,
    /// Passes computed so far (tests count them).
    computes: AtomicU64,
    /// The control plane itself, so a pass can run on the blocking pool
    /// (set once it is shared; without it passes run inline, uncached).
    owner: std::sync::OnceLock<Weak<ControlPlane>>,
}

impl std::fmt::Debug for PlanCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlanCache")
            .field("computes", &self.computes())
            .finish()
    }
}

impl PlanCache {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Drop every pass: the next caller plans afresh. Callers already
    /// waiting on a pass still get it.
    pub fn invalidate(&self) {
        let mut g = self.lock();
        g.epoch += 1;
        g.slots.clear();
    }

    /// Planner passes computed so far.
    pub fn computes(&self) -> u64 {
        self.computes.load(Ordering::SeqCst)
    }

    /// Hand the cache its control plane (once, after it is shared).
    pub fn set_owner(&self, owner: Weak<ControlPlane>) {
        let _ = self.owner.set(owner);
    }

    /// The pass for `key`: a fresh one (same epoch and config revision,
    /// started under [`PLAN_CACHE_SECS`] ago) or a new one from `start`.
    fn get_or_start(
        &self,
        key: PlanKey,
        revision: u64,
        now: DateTime<Utc>,
        start: impl FnOnce() -> BoxFuture<'static, PlanResult>,
    ) -> SharedPlan {
        let mut g = self.lock();
        let epoch = g.epoch;
        if let Some(s) = g.slots.get(&key)
            && s.epoch == epoch
            && s.revision == revision
            && now >= s.at
            && now - s.at < Duration::seconds(PLAN_CACHE_SECS)
        {
            return s.plan.clone();
        }
        let plan = start().shared();
        g.slots.insert(
            key,
            Slot {
                epoch,
                revision,
                at: now,
                plan: plan.clone(),
            },
        );
        plan
    }

    /// Forget a failed pass so the next caller tries again.
    fn forget(&self, key: PlanKey, plan: &SharedPlan) {
        let mut g = self.lock();
        if g.slots.get(&key).is_some_and(|s| s.plan.ptr_eq(plan)) {
            g.slots.remove(&key);
        }
    }
}

/// A copy of a shared error for one caller.
fn copy_err(e: &ControlError) -> ControlError {
    match e {
        ControlError::Invalid(m) => ControlError::Invalid(m.clone()),
        ControlError::NotFound(m) => ControlError::NotFound(m.clone()),
        ControlError::Compliance(m) => ControlError::Compliance(m.clone()),
        ControlError::Conflict(m) => ControlError::Conflict(m.clone()),
        ControlError::Upstream(m) => ControlError::Upstream(m.clone()),
        ControlError::Internal(m) => ControlError::Internal(m.clone()),
        ControlError::NotImplemented(m) => ControlError::NotImplemented(m.clone()),
    }
}

impl ControlPlane {
    /// The shared planner pass for `key` (see the module docs).
    pub async fn cached_plan(&self, key: PlanKey) -> Result<Arc<CachedPlan>, ControlError> {
        let Some(owner) = self.plan_cache.owner.get().and_then(Weak::upgrade) else {
            return self.compute_plan(key).map(Arc::new);
        };
        let wait = Instant::now();
        let plan = self.plan_cache.get_or_start(
            key,
            self.config.revision(),
            self.clock.now(),
            move || {
                // Started now, not on first poll: a caller that goes away
                // never stops the pass the others wait on.
                let pass = tokio::task::spawn_blocking(move || owner.compute_plan(key));
                async move {
                    match pass.await {
                        Ok(r) => r.map(Arc::new).map_err(Arc::new),
                        Err(e) => Err(Arc::new(ControlError::Internal(format!(
                            "planner pass failed: {e}"
                        )))),
                    }
                }
                .boxed()
            },
        );
        let out = plan.clone().await;
        tracing::debug!(
            target: "pill_router::timing",
            phase = "plan_wait",
            view = key.view,
            ms = ms(wait),
            "planner pass ready"
        );
        out.map_err(|e| {
            self.plan_cache.forget(key, &plan);
            copy_err(&e)
        })
    }

    /// One planner pass for `key`, now (blocking: seconds on a large fleet).
    fn compute_plan(&self, key: PlanKey) -> Result<CachedPlan, ControlError> {
        self.plan_cache.computes.fetch_add(1, Ordering::SeqCst);
        let t = Instant::now();
        let mut input = if key.view {
            self.view_input(key.days)?
        } else {
            self.calibrated_input(key.days)?
        };
        if let Some(h) = key.horizon_hours {
            input.horizon_hours = Some(h);
        }
        let input_ms = ms(t);
        let t = Instant::now();
        let run = plan_run(&input);
        tracing::debug!(
            target: "pill_router::timing",
            phase = "plan_pass",
            view = key.view,
            hours = run.world.hours,
            accounts = input.accounts.len(),
            grants = input.grants.len(),
            input_ms,
            plan_run_ms = ms(t),
            "planner pass computed"
        );
        Ok(CachedPlan { input, run })
    }
}
