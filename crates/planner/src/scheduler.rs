//! Auto-consume scheduler: plan, publish routing hints, and spend the
//! just-in-time policy's pick (see [`crate::jit`]) when a pool runs out.
//!
//! A pass runs at least every [`JIT_CHECK_MAX_INTERVAL_SECS`], after every
//! quota poll, and soon after [`AutoConsumeScheduler::nudge`] is called (a
//! hard quota lock, or a request turned away for lack of capacity): right
//! away, or once [`NUDGE_MIN_GAP_SECS`] have passed since the last pass
//! started. Each pass spends at most one grant per pool; after one (or a
//! manual spend), every pool that account serves waits until every quota
//! window the account has was read by a request sent after the reset ended,
//! or [`RECHECK_FLOOR_SECS`] passed. After an unclear answer (or none: the
//! router stopped during the call) it waits for that reading at most
//! [`UNCLEAR_HOLD_MAX_SECS`]. Every such reset is announced
//! ([`AutoConsumeScheduler::resets`]), so the account can be polled at once.
//! While a provider's redeem endpoint cools down, its pools get no try at
//! all.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use parking_lot::{Mutex, RwLock};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration as StdDuration;

use pill_router_core::config::AccountConfig;
use pill_router_core::error::{CoreError, CoreResult};
use pill_router_core::grants::BankedGrant;
use pill_router_core::quota::{AccountQuota, QuotaBucket};
use pill_router_core::routing::HintBoard;
use pill_router_core::storage::{Database, RedemptionRecord, RedemptionStatus};

use crate::calibration::{
    CalibrationHistory, CalibrationSample, active_segment_readings, current_readings,
    repeats_in_active_segment,
};
use crate::executor::{LedgerHolds, RedemptionExecutor, ledger_holds};
use crate::jit::{RECHECK_FLOOR_SECS, UNCLEAR_HOLD_MAX_SECS};
use crate::optimizer::plan;
use crate::simulator::DRY_FRAC;
use crate::types::{PlannerInput, RecheckHold, ResetPlan};

/// The longest the scheduler waits between two just-in-time checks.
pub const JIT_CHECK_MAX_INTERVAL_SECS: u64 = 60;

/// A nudge never starts a pass sooner than this after the last one
/// started: it waits out the gap instead (and is never dropped), so a
/// stream of turned-away requests runs one pass per gap, not one after
/// another.
pub const NUDGE_MIN_GAP_SECS: u64 = 15;

/// `account_meta` key of an account's saved calibration samples: a JSON list
/// of [`CalibrationSample`], each window kind and family oldest first.
pub const META_CALIBRATION_SAMPLES: &str = "calibration_samples";

/// Saved calibration samples older than this are not loaded.
pub const CALIBRATION_RETENTION_DAYS: i64 = 30;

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

/// A reset on an account that holds the pools it serves until all the
/// account's quota windows were read by requests sent after `at`, or the
/// hold runs out: [`RECHECK_FLOOR_SECS`] after a confirmed reset,
/// [`UNCLEAR_HOLD_MAX_SECS`] after one the provider gave no clear answer to
/// (no floor: it may have gone through, and only a fresh reading tells).
#[derive(Debug, Clone, Copy)]
struct Hold {
    at: DateTime<Utc>,
    unclear: bool,
}

impl Hold {
    fn new(at: DateTime<Utc>, unclear: bool) -> Self {
        Self { at, unclear }
    }

    fn until(&self) -> DateTime<Utc> {
        self.at
            + Duration::seconds(if self.unclear {
                UNCLEAR_HOLD_MAX_SECS
            } else {
                RECHECK_FLOOR_SECS
            })
    }
}

/// Whether `quota` settles the reset behind `hold`: each window counts from
/// when its reading was asked for, across a restart too, and an account
/// without any window was not read at all ([`AccountQuota::read_after`]).
///
/// After a confirmed reset a window that still reads full is the provider
/// being late, so it settles nothing. Any window counts, not only those the
/// grant clears: which ones those are is partly inferred, and after a
/// restart the grant may no longer be listed. At worst the wait lasts to its
/// time limit. After an unclear answer a full window does settle it: the
/// reset did not go through.
fn settled(hold: &Hold, quota: &AccountQuota, now: DateTime<Utc>) -> bool {
    let full = |b: &QuotaBucket| b.eligible && b.used_at(now) / 100.0 >= DRY_FRAC;
    quota.read_after(hold.at) && (hold.unclear || !quota.buckets.iter().any(full))
}

/// The accounts in `holds` whose quota does not settle their reset yet
/// ([`settled`]): until it does, only the time limit ends the hold.
fn awaiting(
    holds: &BTreeMap<String, Hold>,
    quotas: &[AccountQuota],
    now: DateTime<Utc>,
) -> BTreeMap<String, RecheckHold> {
    holds
        .iter()
        .filter(|(account, h)| {
            !quotas
                .iter()
                .any(|q| q.account_id == **account && settled(h, q, now))
        })
        .map(|(account, h)| {
            (
                account.clone(),
                RecheckHold {
                    until: h.until(),
                    unclear: h.unclear,
                },
            )
        })
        .collect()
}

/// The longest a pass may lag behind the `now` it was started with: 10
/// minutes. A pass takes `now` first and then waits its turn behind another
/// pass or a manual reset. One reset takes up to about 4 minutes when the
/// provider hangs (a grant check, two token renewals, an organization lookup,
/// two 60 s tries), so this covers two hung resets in a row, not one in each
/// pool a pass may spend for. Too low, and a reset is dated early; too high
/// costs nothing in production, where both clocks are the same. Only a test
/// that plans at a fixed time needs an offset: keep that time further than
/// this from the wall clock.
const PASS_LAG_MAX_SECS: i64 = 10 * 60;

/// `now`, a pass's clock, minus the wall clock the ledger keeps: zero in
/// production, where both are the same clock and `now` was only read a
/// moment ago. Taking that moment for an offset would date a reset too early
/// and let a poll from just before it lift the hold.
fn clock_offset(now: DateTime<Utc>) -> Duration {
    let lag = now - Utc::now();
    if lag.abs() <= Duration::seconds(PASS_LAG_MAX_SECS) {
        Duration::zero()
    } else {
        lag
    }
}

/// A reset, automatic or manual, that went through or may have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetEnded {
    pub account_id: String,
    /// When the attempt ended (wall clock). The same time again is the same
    /// reset: a grant already redeemed was picked once more, nothing sent.
    pub at: DateTime<Utc>,
}

/// Resets a slow listener may fall behind by before it misses the oldest.
const RESETS_BUFFERED: usize = 64;

/// Result of one scheduler pass.
#[derive(Debug, Clone)]
pub struct SchedulerRun {
    pub plan: ResetPlan,
    pub redemptions: Vec<RedemptionRecord>,
}

/// Calibration history shared by every planner entry point (the scheduler,
/// `resets_plan`, `quotas_summary`, `quotas_forecast`), so they all see the
/// same measured capacities. The scheduler saves what changed on each pass
/// ([`Self::save`]) and a new process loads it before it first plans
/// ([`Self::restore`]), so a restart keeps the measured sizes.
#[derive(Clone)]
pub struct SharedCalibration {
    inner: Arc<Mutex<Recorded>>,
    /// One save at a time, so an older snapshot is never stored last.
    /// Always taken before `inner`.
    saving: Arc<Mutex<()>>,
}

struct Recorded {
    history: CalibrationHistory,
    /// Accounts whose samples changed since they were last saved.
    unsaved: BTreeSet<String>,
}

impl Recorded {
    fn push(&mut self, s: CalibrationSample) {
        let account = s.account_id.clone();
        if self.history.push(s) {
            self.unsaved.insert(account);
        }
    }
}

/// The samples of one account's saved list (`saved`, in recorded order) a
/// new process may use at `now`: its own, neither older than
/// [`CALIBRATION_RETENTION_DAYS`] nor dated in the future. The readings of
/// a window that follow one left out go with it: without the drop or the
/// reading before it they would be valued against the wrong start.
fn restorable(
    account_id: &str,
    saved: Vec<CalibrationSample>,
    now: DateTime<Utc>,
) -> Vec<CalibrationSample> {
    let oldest = now - Duration::days(CALIBRATION_RETENTION_DAYS);
    let mut left_out: Vec<CalibrationSample> = Vec::new();
    let mut keep = Vec::new();
    for s in saved.into_iter().filter(|s| s.account_id == account_id) {
        let follows_left_out = left_out
            .iter()
            .any(|o| o.kind == s.kind && o.scope == s.scope && o.in_same_window(&s));
        if follows_left_out || s.observed_at < oldest || s.observed_at > now {
            left_out.push(s);
        } else {
            keep.push(s);
        }
    }
    keep
}

impl std::fmt::Debug for SharedCalibration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedCalibration")
            .field("samples", &self.inner.lock().history.all().len())
            .finish()
    }
}

impl SharedCalibration {
    pub fn new(per_key_limit: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Recorded {
                history: CalibrationHistory::new(per_key_limit),
                unsaved: BTreeSet::new(),
            })),
            saving: Arc::new(Mutex::new(())),
        }
    }

    /// Load the samples an earlier process saved for `accounts` (the
    /// configured ones), before anything plans. Each list is replayed
    /// through [`CalibrationHistory::push`], so the limits and rules of live
    /// readings hold, and a reading repeated after the restart still counts
    /// once. A list that cannot be read is logged (never its contents) and
    /// that account starts empty. Writes nothing. Returns how many samples
    /// were loaded.
    pub fn restore(
        &self,
        db: &Database,
        accounts: &BTreeSet<String>,
        now: DateTime<Utc>,
    ) -> CoreResult<usize> {
        let mut loaded = 0;
        for (id, json) in db.list_account_meta_by_key(META_CALIBRATION_SAMPLES)? {
            if !accounts.contains(&id) {
                continue;
            }
            // The parse error may quote the stored text: it is not logged.
            let Ok(saved) = serde_json::from_str::<Vec<CalibrationSample>>(&json) else {
                tracing::warn!(account = %id, "could not read the saved quota size readings; this account starts without them");
                continue;
            };
            let samples = restorable(&id, saved, now);
            let mut inner = self.inner.lock();
            for s in samples {
                loaded += usize::from(inner.history.push(s));
            }
        }
        Ok(loaded)
    }

    /// Save the samples of every account of `accounts` whose samples changed
    /// since the last save; no database access when none did. Blocking: the
    /// scheduler runs it off the async workers, and the views never call it.
    /// The history is not locked while the database is written. What was not
    /// stored (an error, a removed account, or a data directory handed to a
    /// new process, see [`Database::set_owned_account_meta`]) stays due.
    /// Returns how many accounts were stored.
    pub fn save(&self, db: &Database, accounts: &BTreeSet<String>) -> CoreResult<usize> {
        let _one_at_a_time = self.saving.lock();
        let due: Vec<(String, Vec<CalibrationSample>)> = {
            let mut inner = self.inner.lock();
            let ids: Vec<String> = inner.unsaved.intersection(accounts).cloned().collect();
            ids.into_iter()
                .map(|id| {
                    inner.unsaved.remove(&id);
                    let samples = inner.history.of_account(&id);
                    (id, samples)
                })
                .collect()
        };
        if due.is_empty() {
            return Ok(0);
        }
        let stored = due
            .iter()
            .map(|(id, samples)| Ok((id.clone(), serde_json::to_string(samples)?)))
            .collect::<CoreResult<Vec<_>>>()
            .and_then(|values| db.set_owned_account_meta(META_CALIBRATION_SAMPLES, &values));
        let kept = stored.as_ref().ok();
        self.inner.lock().unsaved.extend(
            due.into_iter()
                .map(|(id, _)| id)
                .filter(|id| !kept.is_some_and(|k| k.contains(id))),
        );
        Ok(stored?.len())
    }

    /// Record the current-window samples of `input` and add the *historical*
    /// ones to `input.calibration_samples`. The planner derives the
    /// current-window samples itself, so they are not added again here: one
    /// observation after a restart must not count twice (and so must not mark
    /// a tier `Measured` on its own). Only readings in the active segment of
    /// their window can repeat the current ones, so readings before a
    /// same-window drop stay when use after it revisits their utilization.
    /// A window still as loaded from storage is a reading only while nothing
    /// is recorded for it ([`crate::calibration::derive_samples`]).
    pub fn augment(&self, input: &mut PlannerInput, now: DateTime<Utc>) {
        let mut readings = Vec::new();
        for a in &input.accounts {
            if let Some(q) = input.quotas.iter().find(|q| q.account_id == a.id) {
                readings.extend(current_readings(a, q, &input.usage, now));
            }
        }
        let mut inner = self.inner.lock();
        let mut current = Vec::new();
        for r in readings {
            // Looked up under the lock: a view may have recorded a live
            // reading meanwhile.
            if r.stored && inner.history.has_lane(&r.sample) {
                continue;
            }
            inner.push(r.sample.clone());
            current.push(r.sample);
        }
        let recorded = inner.history.all();
        drop(inner);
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
        let mut inner = self.inner.lock();
        for s in samples {
            inner.push(s);
        }
    }

    /// Snapshot of every recorded sample.
    pub fn samples(&self) -> Vec<CalibrationSample> {
        self.inner.lock().history.all()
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
    /// Recent resets, automatic or manual: account id -> hold. A pool such
    /// an account serves gets no new pick until the account's quota was read
    /// again (or the hold ran out); other pools go on. `None` until the first
    /// pass or view seeds it from the ledger (a restart forgets nothing).
    holds: Mutex<Option<BTreeMap<String, Hold>>>,
    /// When this scheduler was made (wall clock): a reset the process before
    /// it left unfinished may have ended as late as this.
    started: DateTime<Utc>,
    /// The pass clock minus the wall clock at the last pass: the ledger
    /// keeps wall-clock times, the holds keep the pass clock's (the same in
    /// production; tests plan at fixed times).
    clock_offset: Mutex<Duration>,
    resets: tokio::sync::broadcast::Sender<ResetEnded>,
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
            holds: Mutex::new(None),
            started: Utc::now(),
            clock_offset: Mutex::new(Duration::zero()),
            resets: tokio::sync::broadcast::Sender::new(RESETS_BUFFERED),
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
        let r = self.executor.redeem(account, grant, trigger).await?;
        // A manual reset holds its account's pools like an automatic one.
        // Before the first pass there is nothing to add to: that pass seeds
        // the holds from the ledger, this row included.
        self.hold_after(&r, None);
        Ok(r)
    }

    /// Every reset from now on that went through or may have, as it ends.
    pub fn resets(&self) -> tokio::sync::broadcast::Receiver<ResetEnded> {
        self.resets.subscribe()
    }

    /// Whether the reset on `account_id` still waits for a fresh reading, at
    /// `now` with the account's `quota` as it stands: the rule passes and
    /// views hold its pools by. True before the first pass read the ledger,
    /// when nobody knows yet.
    pub fn awaits_recheck(
        &self,
        account_id: &str,
        quota: Option<&AccountQuota>,
        now: DateTime<Utc>,
    ) -> bool {
        match self.holds.lock().as_ref() {
            None => true,
            Some(map) => map
                .get(account_id)
                .is_some_and(|h| now < h.until() && !quota.is_some_and(|q| settled(h, q, now))),
        }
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
        self.apply_holds(&mut input, now);
        Ok(input)
    }

    /// Ask the running loop ([`Self::spawn_until`], [`Self::spawn`]) for a
    /// pass soon: a pool may just have run out. It starts right away, or
    /// once [`NUDGE_MIN_GAP_SECS`] passed since the last pass started; any
    /// number of calls before then fold into that one pass.
    pub fn nudge(&self) {
        self.wake.notify_one();
    }

    /// Fill what holds picks back on `input` (one ledger read): grants the
    /// provider refused or left unclear recently
    /// ([`PlannerInput::refused_grants`]), accounts whose last reset still
    /// waits for a fresh reading ([`PlannerInput::awaiting_recheck`]), and
    /// providers whose redeem endpoint is cooling down
    /// ([`PlannerInput::redeem_cooldowns`]). The view paths call it too, so
    /// what they show matches what a pass would do.
    pub fn apply_holds(&self, input: &mut PlannerInput, now: DateTime<Utc>) {
        let ledger = ledger_holds(self.executor.db()).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not read recent resets");
            LedgerHolds::default()
        });
        let offset = clock_offset(now);
        *self.clock_offset.lock() = offset;
        input.refused_grants.extend(ledger.refused);
        let mut holds = self.holds.lock();
        let map = holds.get_or_insert_with(|| {
            ledger
                .recent
                .iter()
                .map(|s| {
                    // Nobody recorded when an unfinished one ended.
                    let ended = if s.open {
                        s.ended.max(self.started)
                    } else {
                        s.ended
                    };
                    (s.account_id.clone(), Hold::new(ended + offset, s.unclear))
                })
                .collect()
        });
        map.retain(|_, h| now < h.until());
        input.awaiting_recheck = awaiting(map, &input.quotas, now);
        drop(holds);
        input.redeem_cooldowns = self.executor.redeem_cooldowns(now);
    }

    /// A fingerprint of the holds that change without a ledger write, at
    /// `now` with `quotas` as polled: accounts awaiting their re-check (a
    /// poll or the clock lifts them) and providers cooling down. A view's
    /// cached plan is reused only while it is the same, so its copy never
    /// shows a hold that lifted. A new refusal, a spend or a new hold comes
    /// with a ledger write, which bumps the grants revision anyway; a
    /// refusal ageing out shows within the cache's 30 s. Cheap: no ledger
    /// read.
    pub fn hold_signature(&self, quotas: &[AccountQuota], now: DateTime<Utc>) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        if let Some(map) = self.holds.lock().as_ref() {
            let live: BTreeMap<String, Hold> = map
                .iter()
                .filter(|(_, hold)| now < hold.until())
                .map(|(a, hold)| (a.clone(), *hold))
                .collect();
            for (account, hold) in awaiting(&live, quotas, now) {
                account.hash(&mut h);
                hold.unclear.hash(&mut h);
                hold.until.timestamp().hash(&mut h);
            }
        }
        for p in self.executor.redeem_cooldowns(now).keys() {
            p.as_str().hash(&mut h);
        }
        h.finish()
    }

    /// Hold the pools `r`'s account serves after a reset that went through
    /// (or may have): from when the attempt ended, so a poll sent while the
    /// call was still running never releases it. `pass_now`: the pass
    /// clock when called from a pass. A refused attempt changed nothing
    /// upstream and holds nothing. Announces the others
    /// ([`Self::resets`]), which never waits for a listener.
    fn hold_after(&self, r: &RedemptionRecord, pass_now: Option<DateTime<Utc>>) {
        if r.status == RedemptionStatus::Rejected {
            return;
        }
        let ended = r.updated_at + *self.clock_offset.lock();
        let at = pass_now.map_or(ended, |now| ended.max(now));
        if let Some(map) = self.holds.lock().as_mut() {
            map.insert(
                r.account_id.clone(),
                Hold::new(at, r.status == RedemptionStatus::Ambiguous),
            );
        }
        // Nobody listening is fine: the regular polls go on.
        let _ = self.resets.send(ResetEnded {
            account_id: r.account_id.clone(),
            at: r.updated_at,
        });
    }

    /// Save the calibration samples of `accounts` that changed, on the
    /// blocking pool. A failure is logged and tried again on the next pass;
    /// it never fails this one.
    async fn save_calibration(&self, accounts: BTreeSet<String>) {
        let (calibration, db) = (self.calibration.clone(), self.executor.db().clone());
        let saved = tokio::task::spawn_blocking(move || calibration.save(&db, &accounts)).await;
        let error = match saved {
            Ok(Ok(_)) => return,
            Ok(Err(e)) => e.to_string(),
            Err(e) => e.to_string(),
        };
        tracing::warn!(error = %error, "could not save the quota size readings");
    }

    /// One pass: plan, publish hints, save changed calibration samples,
    /// spend the just-in-time pick if one is due (at most one). Overlapping
    /// calls wait for the running pass instead of running concurrently.
    pub async fn run_once(&self, now: DateTime<Utc>) -> CoreResult<SchedulerRun> {
        let _flight = self.run_lock.lock().await;
        let input = self.prepared_input(now).await?;
        // Saved while the pass plans: what a crash can lose is this pass's
        // readings at most, and a pass takes no longer for it.
        let save = self.save_calibration(input.accounts.iter().map(|a| a.id.clone()).collect());
        let (planned, ()) = tokio::join!(plan_blocking(input), save);
        let (input, p) = planned?;
        if let Some(h) = &self.hints {
            h.publish(p.routing_hints.clone());
        }
        let redemptions = self
            .executor
            .execute_due(&p, &input.accounts, &input.grants, &input.policy, now)
            .await;
        // A refused attempt changed nothing upstream: its pool is not held.
        // An unclear one may have gone through: held until a real re-poll.
        for r in &redemptions {
            self.hold_after(r, Some(now));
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
