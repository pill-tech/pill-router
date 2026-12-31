//! One shared planner pass for the read paths (overview / `quotas_summary`,
//! `/api/quotas`, `resets_plan` and the detailed forecast without a
//! what-if).
//!
//! A full pass (calibrated input plus [`plan_run`]: the hourly simulations
//! behind the forecast and the just-in-time reset policy) takes a few
//! hundred milliseconds on a large fleet, so it is reused for up to
//! [`PLAN_CACHE_SECS`], keyed on what changes its result (view or planning
//! input and horizon hours; clamped as the planner clamps them, so values
//! past the limits share one pass). Callers asking at the same time wait on one
//! pass (single flight), which runs on the blocking pool, never on an async
//! worker. A config change (its revision), a change to the stored grants or
//! redemptions ([`pill_router_core::storage::Database::grants_revision`]:
//! a poll's grant save, a spend tried, refused or done), a hold that lifts
//! or starts without a ledger write (an account's re-check, a provider's
//! redeem cooldown:
//! [`pill_router_planner::AutoConsumeScheduler::hold_signature`]) or an
//! operator write ([`PlanCache::invalidate`]) starts a new pass. At most
//! [`PLAN_CACHE_MAX_SLOTS`] passes are kept; stale ones go first, then the
//! oldest. What-if forecasts and the reset preview never read it.

use chrono::{DateTime, Duration, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use pill_router_planner::{MAX_HORIZON_HOURS, PlanRun, PlannerInput, clamp_horizon_days, plan_run};

use super::planning::ms;
use super::{ControlError, ControlPlane};

/// How long a planner pass is reused, in seconds.
pub const PLAN_CACHE_SECS: i64 = 30;

/// Most passes kept at once (one per [`PlanKey`]).
pub const PLAN_CACHE_MAX_SLOTS: usize = 8;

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

    /// The same pass under one key: `days` clamped with
    /// [`clamp_horizon_days`] as `planner_input` clamps it, `horizon_hours`
    /// to `1..=`[`MAX_HORIZON_HOURS`] as the planner does.
    pub fn normalized(self) -> PlanKey {
        PlanKey {
            view: self.view,
            days: self.days.map(clamp_horizon_days),
            horizon_hours: self.horizon_hours.map(|h| h.clamp(1, MAX_HORIZON_HOURS)),
        }
    }
}

/// A planner pass and the input it ran on.
pub struct CachedPlan {
    pub input: PlannerInput,
    pub run: PlanRun,
}

type PlanResult = Result<Arc<CachedPlan>, Arc<ControlError>>;
type SharedPlan = Shared<BoxFuture<'static, PlanResult>>;

/// What a pass was planned from beside its key: the config revision, the
/// stored grants revision and the reset holds' signature.
pub type PlanRevision = (u64, u64, u64);

struct Slot {
    revision: PlanRevision,
    at: DateTime<Utc>,
    plan: SharedPlan,
}

impl Slot {
    /// Planned from `revision` and started under [`PLAN_CACHE_SECS`]
    /// before `now`.
    fn fresh(&self, revision: PlanRevision, now: DateTime<Utc>) -> bool {
        self.revision == revision
            && now >= self.at
            && now - self.at < Duration::seconds(PLAN_CACHE_SECS)
    }
}

#[derive(Default)]
struct Inner {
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
        self.lock().slots.clear();
    }

    /// Planner passes computed so far.
    pub fn computes(&self) -> u64 {
        self.computes.load(Ordering::SeqCst)
    }

    /// Passes kept now (at most [`PLAN_CACHE_MAX_SLOTS`]).
    pub fn slots(&self) -> usize {
        self.lock().slots.len()
    }

    /// Hand the cache its control plane (once, after it is shared).
    pub fn set_owner(&self, owner: Weak<ControlPlane>) {
        let _ = self.owner.set(owner);
    }

    /// The pass for `key` (normalized): a fresh one (same revisions,
    /// started under [`PLAN_CACHE_SECS`] ago) or a new one from `start`.
    /// Starting one drops every pass that is no longer fresh, then the
    /// oldest while [`PLAN_CACHE_MAX_SLOTS`] are kept.
    fn get_or_start(
        &self,
        key: PlanKey,
        revision: PlanRevision,
        now: DateTime<Utc>,
        start: impl FnOnce() -> BoxFuture<'static, PlanResult>,
    ) -> SharedPlan {
        let mut g = self.lock();
        if let Some(s) = g.slots.get(&key)
            && s.fresh(revision, now)
        {
            return s.plan.clone();
        }
        g.slots.retain(|_, s| s.fresh(revision, now));
        while g.slots.len() >= PLAN_CACHE_MAX_SLOTS {
            let Some(oldest) = g.slots.iter().min_by_key(|(_, s)| s.at).map(|(k, _)| *k) else {
                break;
            };
            g.slots.remove(&oldest);
        }
        let plan = start().shared();
        g.slots.insert(
            key,
            Slot {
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
        ControlError::ModelState {
            message,
            state,
            route,
        } => ControlError::ModelState {
            message: message.clone(),
            state: *state,
            route: route.clone(),
        },
    }
}

/// A pass's result once its blocking task ends. A panicked (or cancelled)
/// pass is logged and answered with a fixed message each: the panic's text can
/// quote a provider's reply.
fn pass_outcome(r: Result<Result<CachedPlan, ControlError>, tokio::task::JoinError>) -> PlanResult {
    match r {
        Ok(r) => r.map(Arc::new).map_err(Arc::new),
        Err(_) => {
            tracing::error!("planner pass failed: it ended unexpectedly");
            Err(Arc::new(ControlError::Internal(
                "planner pass failed".into(),
            )))
        }
    }
}

impl ControlPlane {
    /// The shared planner pass for `key` (see the module docs).
    pub async fn cached_plan(&self, key: PlanKey) -> Result<Arc<CachedPlan>, ControlError> {
        let key = key.normalized();
        let Some(owner) = self.plan_cache.owner.get().and_then(Weak::upgrade) else {
            return self.compute_plan(key).map(Arc::new);
        };
        let wait = Instant::now();
        let plan = self.plan_cache.get_or_start(
            key,
            (
                self.config.revision(),
                self.db.grants_revision(),
                self.hold_signature(),
            ),
            self.clock.now(),
            move || {
                // Started now, not on first poll: a caller that goes away
                // never stops the pass the others wait on.
                let pass = tokio::task::spawn_blocking(move || owner.compute_plan(key));
                async move { pass_outcome(pass.await) }.boxed()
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

    /// The scheduler's [`pill_router_planner::AutoConsumeScheduler::hold_signature`]
    /// for the live quotas and locks (0 without a scheduler).
    fn hold_signature(&self) -> u64 {
        self.scheduler.get().and_then(Weak::upgrade).map_or(0, |s| {
            s.hold_signature(
                &self.router.quotas().snapshot(),
                &self.hard_account_locks(),
                self.clock.now(),
            )
        })
    }

    /// One planner pass for `key`, now (blocking: a few hundred
    /// milliseconds on a large fleet).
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_log::{PANIC_TEXT, TestLog};
    use std::cell::Cell;

    /// A pass that is never polled (only its slot matters here).
    fn idle() -> BoxFuture<'static, PlanResult> {
        async { Err(Arc::new(ControlError::Internal("idle".into()))) }.boxed()
    }

    fn forecast(days: u32, hours: usize) -> PlanKey {
        PlanKey {
            view: true,
            days: Some(days),
            horizon_hours: Some(hours),
        }
        .normalized()
    }

    fn t0() -> DateTime<Utc> {
        "2026-12-21T20:00:00Z".parse().unwrap()
    }

    /// A panicked pass is a fixed internal error and a fixed log line: the
    /// panic's text reaches neither.
    #[tokio::test]
    async fn a_panicked_pass_answers_a_fixed_message() {
        let log = TestLog::listen();
        let pass = tokio::task::spawn_blocking(|| -> Result<CachedPlan, ControlError> {
            panic!("{PANIC_TEXT}")
        });
        let Err(e) = pass_outcome(pass.await) else {
            panic!("a panicked pass is an error");
        };
        assert!(
            matches!(&*e, ControlError::Internal(m) if m == "planner pass failed"),
            "{e:?}"
        );
        assert_eq!(log.lines("planner pass failed").len(), 1);
        assert_eq!(log.lines("hunter2"), [""; 0]);
    }

    #[test]
    fn crafted_days_and_hours_past_the_limits_share_one_pass() {
        let cache = PlanCache::default();
        let started = Cell::new(0);
        for days in (30..400).chain([u32::MAX]) {
            for hours in [720, 721, 5_000, usize::MAX] {
                drop(
                    cache.get_or_start(forecast(days, hours), (0, 0, 0), t0(), || {
                        started.set(started.get() + 1);
                        idle()
                    }),
                );
            }
        }
        assert_eq!(started.get(), 1, "one pass for every clamped key");
        assert_eq!(cache.slots(), 1);
        assert_eq!(forecast(0, 0), forecast(1, 1));
    }

    #[test]
    fn distinct_keys_never_grow_the_cache_past_its_cap() {
        let cache = PlanCache::default();
        let mut started = 0;
        for days in 1..=30 {
            for hours in [1, 24, 36, 168, 336, 720] {
                drop(
                    cache.get_or_start(forecast(days, hours), (0, 0, 0), t0(), || {
                        started += 1;
                        idle()
                    }),
                );
                assert!(cache.slots() <= PLAN_CACHE_MAX_SLOTS);
            }
        }
        assert_eq!(started, 30 * 6);
        assert_eq!(cache.slots(), PLAN_CACHE_MAX_SLOTS);
    }

    #[test]
    fn the_oldest_pass_goes_first_once_the_cache_is_full() {
        let cache = PlanCache::default();
        let at = |s: i64| t0() + Duration::seconds(s);
        for d in 1..=PLAN_CACHE_MAX_SLOTS as u32 {
            drop(cache.get_or_start(forecast(d, 24), (0, 0, 0), at(i64::from(d)), idle));
        }
        drop(cache.get_or_start(forecast(20, 24), (0, 0, 0), at(10), idle));
        assert_eq!(cache.slots(), PLAN_CACHE_MAX_SLOTS);
        let kept = |d: u32| cache.lock().slots.contains_key(&forecast(d, 24));
        assert!(!kept(1), "the oldest went");
        assert!((2..=PLAN_CACHE_MAX_SLOTS as u32).all(kept));
        assert!(kept(20));
    }

    #[test]
    fn stale_passes_go_when_a_new_one_starts() {
        let cache = PlanCache::default();
        drop(cache.get_or_start(PlanKey::VIEW, (0, 0, 0), t0(), idle));
        drop(cache.get_or_start(PlanKey::PLAN, (0, 0, 0), t0(), idle));
        // Past the reuse window: both are expired once another starts.
        let later = t0() + Duration::seconds(PLAN_CACHE_SECS);
        drop(cache.get_or_start(forecast(7, 168), (0, 0, 0), later, idle));
        assert_eq!(cache.slots(), 1, "expired passes dropped on insert");
        // A new grants revision makes the kept one stale too.
        let mut started = false;
        drop(cache.get_or_start(forecast(7, 168), (0, 1, 0), later, || {
            started = true;
            idle()
        }));
        assert!(started, "a new revision plans afresh");
        drop(cache.get_or_start(PlanKey::VIEW, (0, 1, 0), later, idle));
        assert_eq!(cache.slots(), 2);
        drop(cache.get_or_start(PlanKey::PLAN, (1, 1, 0), later, idle));
        assert_eq!(cache.slots(), 1, "a new config revision drops the rest");
        // A hold that lifts (or a new one) plans afresh too.
        let mut started = false;
        drop(cache.get_or_start(PlanKey::PLAN, (1, 1, 7), later, || {
            started = true;
            idle()
        }));
        assert!(started, "a changed hold signature plans afresh");
    }
}
