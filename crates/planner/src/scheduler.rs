//! Auto-consume scheduler: plan, publish routing hints, and spend the
//! just-in-time policy's pick (see [`crate::jit`]) when a pool runs out.
//!
//! A pass runs at least every [`JIT_CHECK_MAX_INTERVAL_SECS`], after every
//! quota poll, and soon after [`AutoConsumeScheduler::nudge`] is called (a
//! hard quota lock, or a request turned away for lack of capacity): right
//! away, or once [`NUDGE_MIN_GAP_SECS`] have passed since the last pass
//! started. Each pass spends at most one grant per pool; after one, that
//! pool's next waits until the account's quota was polled again or
//! [`RECHECK_FLOOR_SECS`] passed.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use parking_lot::{Mutex, RwLock};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use pill_router_core::config::AccountConfig;
use pill_router_core::error::{CoreError, CoreResult};
use pill_router_core::grants::BankedGrant;
use pill_router_core::routing::HintBoard;
use pill_router_core::storage::{RedemptionRecord, RedemptionStatus};

use crate::calibration::{
    CalibrationHistory, CalibrationSample, active_segment_readings, derive_samples,
    repeats_in_active_segment,
};
use crate::executor::{RedemptionExecutor, recent_auto_redemptions, recently_refused_grants};
use crate::jit::RECHECK_FLOOR_SECS;
use crate::optimizer::plan;
use crate::types::{PlannerInput, ResetPlan};

/// The longest the scheduler waits between two just-in-time checks.
pub const JIT_CHECK_MAX_INTERVAL_SECS: u64 = 60;

/// A nudge never starts a pass sooner than this after the last one
/// started: it waits out the gap instead (and is never dropped), so a
/// stream of turned-away requests runs one pass per gap, not one after
/// another.
pub const NUDGE_MIN_GAP_SECS: u64 = 15;

/// Supplies fresh planner inputs (accounts, live quotas, grants, usage, policy).
#[async_trait]
pub trait PlannerInputSource: Send + Sync {
    async fn planner_input(&self, now: DateTime<Utc>) -> CoreResult<PlannerInput>;
}

/// Run [`plan`] on the blocking pool, never on an async worker: a pass
/// takes seconds on a large fleet. Hands `input` back with the plan; a
/// panicked pass is an internal error (`Io`), never a panic here.
async fn plan_blocking(input: PlannerInput) -> CoreResult<(PlannerInput, ResetPlan)> {
    tokio::task::spawn_blocking(move || {
        let p = plan(&input);
        (input, p)
    })
    .await
    .map_err(|e| CoreError::Io(std::io::Error::other(format!("planner pass failed: {e}"))))
}

/// Result of one scheduler pass.
#[derive(Debug, Clone)]
pub struct SchedulerRun {
    pub plan: ResetPlan,
    pub redemptions: Vec<RedemptionRecord>,
}

/// Calibration history shared by every planner entry point (the scheduler,
/// `resets_plan`, `quotas_summary`, `quotas_forecast`), so they all see the
/// same measured capacities.
#[derive(Clone)]
pub struct SharedCalibration {
    inner: Arc<Mutex<CalibrationHistory>>,
}

impl std::fmt::Debug for SharedCalibration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedCalibration")
            .field("samples", &self.inner.lock().all().len())
            .finish()
    }
}

impl SharedCalibration {
    pub fn new(per_key_limit: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(CalibrationHistory::new(per_key_limit))),
        }
    }

    /// Record the current-window samples of `input` and add the *historical*
    /// ones to `input.calibration_samples`. The planner derives the
    /// current-window samples itself, so they are not added again here: one
    /// observation after a restart must not count twice (and so must not mark
    /// a tier `Measured` on its own). Only readings in the active segment of
    /// their window can repeat the current ones, so readings before a
    /// same-window drop stay when use after it revisits their utilization.
    pub fn augment(&self, input: &mut PlannerInput, now: DateTime<Utc>) {
        let mut current = Vec::new();
        for a in &input.accounts {
            if let Some(q) = input.quotas.iter().find(|q| q.account_id == a.id) {
                current.extend(derive_samples(a, q, &input.usage, now));
            }
        }
        let mut hist = self.inner.lock();
        for s in &current {
            hist.push(s.clone());
        }
        let recorded = hist.all();
        drop(hist);
        // A repeat counts only inside the active segment of its window: after
        // a same-window drop, a reading that revisits a pre-drop utilization
        // repeats nothing before the drop.
        // Equal readings may repeat in the pool: membership is by value, and
        // equal neighbors are never a drop.
        let pool: Vec<&CalibrationSample> = recorded
            .iter()
            .chain(&current)
            .chain(&input.calibration_samples)
            .collect();
        let active = active_segment_readings(&pool);
        let mut add = Vec::new();
        for s in &recorded {
            let duplicate = current
                .iter()
                .any(|c| repeats_in_active_segment(&active, c, s))
                || input
                    .calibration_samples
                    .iter()
                    .any(|c| c == s || repeats_in_active_segment(&active, c, s));
            if !duplicate {
                add.push(s.clone());
            }
        }
        input.calibration_samples.extend(add);
    }

    /// Record `samples` as history (fixtures and timings only).
    #[cfg(feature = "fixture")]
    pub fn record(&self, samples: impl IntoIterator<Item = CalibrationSample>) {
        let mut hist = self.inner.lock();
        for s in samples {
            hist.push(s);
        }
    }

    /// Snapshot of every recorded sample.
    pub fn samples(&self) -> Vec<CalibrationSample> {
        self.inner.lock().all()
    }
}

impl Default for SharedCalibration {
    fn default() -> Self {
        Self::new(32)
    }
}

pub struct AutoConsumeScheduler {
    source: Arc<dyn PlannerInputSource>,
    executor: Arc<RedemptionExecutor>,
    hints: Option<Arc<HintBoard>>,
    calibration: SharedCalibration,
    latest: RwLock<Option<ResetPlan>>,
    /// Single flight: interval ticks, post-poll passes and manual spends never overlap.
    run_lock: tokio::sync::Mutex<()>,
    /// Recent automatic redemptions: account id -> when. A pool such an
    /// account serves gets no new pick until the account was polled again
    /// (or [`RECHECK_FLOOR_SECS`] passed); other pools go on. `None` until
    /// the first pass seeds it from the ledger (a restart forgets nothing).
    last_auto: Mutex<Option<BTreeMap<String, DateTime<Utc>>>>,
    /// Wakes the interval loop for a pass right away.
    wake: tokio::sync::Notify,
}

impl AutoConsumeScheduler {
    pub fn new(
        source: Arc<dyn PlannerInputSource>,
        executor: Arc<RedemptionExecutor>,
        hints: Option<Arc<HintBoard>>,
    ) -> Self {
        Self::with_calibration(source, executor, hints, SharedCalibration::default())
    }

    pub fn with_calibration(
        source: Arc<dyn PlannerInputSource>,
        executor: Arc<RedemptionExecutor>,
        hints: Option<Arc<HintBoard>>,
        calibration: SharedCalibration,
    ) -> Self {
        Self {
            source,
            executor,
            hints,
            calibration,
            latest: RwLock::new(None),
            run_lock: tokio::sync::Mutex::new(()),
            last_auto: Mutex::new(None),
            wake: tokio::sync::Notify::new(),
        }
    }

    pub fn calibration(&self) -> SharedCalibration {
        self.calibration.clone()
    }

    pub fn executor(&self) -> &Arc<RedemptionExecutor> {
        &self.executor
    }

    /// Manual spend (`reset_spend`): shares the single-flight lock with
    /// `run_once`, so it never races an auto-consume pass.
    pub async fn redeem_exclusive(
        &self,
        account: &AccountConfig,
        grant: &BankedGrant,
        trigger: &str,
    ) -> CoreResult<RedemptionRecord> {
        let _flight = self.run_lock.lock().await;
        self.executor.redeem(account, grant, trigger).await
    }

    pub fn latest_plan(&self) -> Option<ResetPlan> {
        self.latest.read().clone()
    }

    /// Plan without spending anything (for previews and `resets_plan`).
    pub async fn preview(&self, now: DateTime<Utc>) -> CoreResult<ResetPlan> {
        let input = self.prepared_input(now).await?;
        let (_, p) = plan_blocking(input).await?;
        Ok(p)
    }

    async fn prepared_input(&self, now: DateTime<Utc>) -> CoreResult<PlannerInput> {
        let mut input = self.source.planner_input(now).await?;
        self.calibration.augment(&mut input, now);
        match recently_refused_grants(self.executor.db()) {
            Ok(refused) => input.refused_grants.extend(refused),
            Err(e) => tracing::warn!(error = %e, "could not read refused resets"),
        }
        Ok(input)
    }

    /// Ask the running loop ([`Self::spawn_until`], [`Self::spawn`]) for a
    /// pass soon: a pool may just have run out. It starts right away, or
    /// once [`NUDGE_MIN_GAP_SECS`] passed since the last pass started; any
    /// number of calls before then fold into that one pass.
    pub fn nudge(&self) {
        self.wake.notify_one();
    }

    /// Seed the re-check gate from the ledger once, at the first pass: an
    /// automatic reset spent just before a restart still holds its pool.
    fn seed_last_auto(&self, now: DateTime<Utc>) {
        let mut last = self.last_auto.lock();
        if last.is_some() {
            return;
        }
        let recent = recent_auto_redemptions(self.executor.db()).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not read recent resets");
            Vec::new()
        });
        *last = Some(
            recent
                .into_iter()
                .map(|(account, ago)| (account, now - ago))
                .collect(),
        );
    }

    /// Accounts whose last automatic redemption still waits for a fresh
    /// quota poll (or [`RECHECK_FLOOR_SECS`]); entries past it are dropped.
    fn awaiting_recheck(
        &self,
        input: &PlannerInput,
        now: DateTime<Utc>,
    ) -> std::collections::BTreeSet<String> {
        let mut last = self.last_auto.lock();
        let Some(map) = last.as_mut() else {
            return Default::default();
        };
        map.retain(|_, at| now < *at + Duration::seconds(RECHECK_FLOOR_SECS));
        map.iter()
            .filter(|(account, at)| {
                !input
                    .quotas
                    .iter()
                    .any(|q| q.account_id == **account && q.updated_at > **at)
            })
            .map(|(account, _)| account.clone())
            .collect()
    }

    /// One pass: plan, publish hints, spend the just-in-time pick if one is
    /// due (at most one). Overlapping calls wait for the running pass
    /// instead of running concurrently.
    pub async fn run_once(&self, now: DateTime<Utc>) -> CoreResult<SchedulerRun> {
        let _flight = self.run_lock.lock().await;
        let mut input = self.prepared_input(now).await?;
        self.seed_last_auto(now);
        input.awaiting_recheck = self.awaiting_recheck(&input, now);
        let (input, p) = plan_blocking(input).await?;
        if let Some(h) = &self.hints {
            h.publish(p.routing_hints.clone());
        }
        let redemptions = self
            .executor
            .execute_due(&p, &input.accounts, &input.grants, &input.policy, now)
            .await;
        // A refused attempt changed nothing upstream: its pool is not held.
        if let Some(map) = self.last_auto.lock().as_mut() {
            for r in &redemptions {
                if r.status != RedemptionStatus::Rejected {
                    map.insert(r.account_id.clone(), now);
                }
            }
        }
        *self.latest.write() = Some(p.clone());
        Ok(SchedulerRun {
            plan: p,
            redemptions,
        })
    }

    /// Wait for the next pass: an interval tick, or a nudge. A nudge less
    /// than [`NUDGE_MIN_GAP_SECS`] after `last_start` waits out the gap (a
    /// tick in the meantime starts the pass at once). Nudges that came in
    /// before the pass starts are served by it.
    async fn next_pass(
        &self,
        tick: &mut tokio::time::Interval,
        last_start: Option<tokio::time::Instant>,
    ) {
        let nudged = tokio::select! {
            _ = tick.tick() => false,
            _ = self.wake.notified() => true,
        };
        if nudged && let Some(last) = last_start {
            let ready = last + StdDuration::from_secs(NUDGE_MIN_GAP_SECS);
            tokio::select! {
                _ = tokio::time::sleep_until(ready) => {}
                _ = tick.tick() => {}
            }
        }
        // Take a nudge stored meanwhile: this pass serves it.
        tokio::select! {
            biased;
            _ = self.wake.notified() => {}
            _ = std::future::ready(()) => {}
        }
    }

    /// Run a pass every `interval` until `stop` turns true. A pass already
    /// running finishes first (a redemption is never cut off half-way).
    pub fn spawn_until(
        self: Arc<Self>,
        interval: StdDuration,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut last_start = None;
            loop {
                tokio::select! {
                    _ = self.next_pass(&mut tick, last_start) => {}
                    r = stop.changed() => {
                        if r.is_err() || *stop.borrow() {
                            return;
                        }
                        continue;
                    }
                }
                if *stop.borrow() {
                    return;
                }
                last_start = Some(tokio::time::Instant::now());
                if let Err(e) = self.run_once(Utc::now()).await {
                    tracing::warn!(error = %e, "reset planner pass failed");
                }
            }
        })
    }

    /// Run a pass every `interval` forever, until the returned handle is
    /// aborted. An abort while the pass plans leaves `plan()` running on the
    /// blocking pool, but its result is dropped: nothing is published or
    /// redeemed and `latest` is not written. An abort during redemptions cuts
    /// them off; `spawn_until` lets a pass finish.
    pub fn spawn(self: Arc<Self>, interval: StdDuration) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut last_start = None;
            loop {
                self.next_pass(&mut tick, last_start).await;
                last_start = Some(tokio::time::Instant::now());
                if let Err(e) = self.run_once(Utc::now()).await {
                    tracing::warn!(error = %e, "reset planner pass failed");
                }
            }
        })
    }
}
