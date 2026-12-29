//! Auto-consume scheduler: plan, publish routing hints, and spend the
//! just-in-time policy's pick (see [`crate::jit`]) when a pool runs out.
//!
//! A pass runs at least every [`JIT_CHECK_MAX_INTERVAL_SECS`], after every
//! quota poll, and soon after [`AutoConsumeScheduler::nudge`] is called (a
//! hard quota lock, or a request turned away for lack of capacity): right
//! away, or once [`NUDGE_MIN_GAP_SECS`] have passed since the last pass
//! started. Each pass spends at most one grant per pool; after one (or a
//! manual spend), every pool that account serves waits until every quota
//! window the account has was read by a request sent after the reset ended.
//! A reading that does not show the reset ends the wait once
//! [`RECHECK_FLOOR_SECS`] passed; without any, or after an unclear answer (or
//! none: the router stopped during the call), it lasts at most
//! [`UNCLEAR_HOLD_MAX_SECS`]. The hold is there from before the provider is
//! called, and each pass takes in resets the ledger shows that this process
//! did not see end. Every such reset is announced
//! ([`AutoConsumeScheduler::resets`]), so the account can be polled at once.
//! While a provider's redeem endpoint cools down, its pools get no try at
//! all.
//!
//! A pass can take minutes, so right before each reset it reads the settings,
//! the accounts and the ledger again. What changed meanwhile only ever stops a
//! planned reset, never adds one, and when it cannot be read none is sent.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use parking_lot::{Mutex, RwLock};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration as StdDuration;
use tokio::task::JoinError;

use pill_router_core::config::AccountConfig;
use pill_router_core::error::{CoreError, CoreResult};
use pill_router_core::grants::{BankedGrant, GRANT_CHECK_MAX, REDEEM_CALL_MAX};
use pill_router_core::panics::contain;
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{
    AccountQuota, GENERAL_WINDOWS, POLL_CLEAR_MAX_GENERAL_PCT, QuotaBucket,
};
use pill_router_core::routing::HintBoard;
use pill_router_core::storage::{Database, RedemptionRecord, RedemptionStatus};

use crate::calibration::{
    CalibrationHistory, CalibrationSample, active_segment_readings, current_readings,
    repeats_in_active_segment,
};
use crate::executor::{
    Allowed, Caller, LedgerHolds, MayResend, RecentSpend, RedemptionExecutor, Tried, ledger_holds,
    only_earlier_try_counts,
};
use crate::jit::{FULL_READING_WAIT_SECS, RECHECK_FLOOR_SECS, UNCLEAR_HOLD_MAX_SECS};
use crate::optimizer::{PlanRun, held_since, plan_run};
use crate::simulator::DRY_FRAC;
use crate::types::{DuePick, PlannerInput, RecheckHold, ResetPlan};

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

/// Run [`plan_run`] on the blocking pool, never on an async worker: a pass
/// takes seconds on a large fleet. Hands `input` back with the run; a
/// panicked pass is an internal error (`Io`) with a fixed text, never a panic
/// here.
async fn plan_blocking(input: PlannerInput) -> CoreResult<(PlannerInput, PlanRun)> {
    tokio::task::spawn_blocking(move || {
        let run = plan_run(&input);
        (input, run)
    })
    .await
    .map_err(pass_cut_off)
}

/// What is said of a task on the blocking pool that panicked or was cut off.
/// Fixed: a [`JoinError`] can quote the panic's own text.
const TASK_CUT_OFF: &str = "it ended unexpectedly";

fn pass_cut_off(_: JoinError) -> CoreError {
    CoreError::Io(std::io::Error::other(format!(
        "planner pass failed: {TASK_CUT_OFF}"
    )))
}

/// Why the calibration samples were not saved; `None`: they were.
fn save_error(saved: Result<CoreResult<usize>, JoinError>) -> Option<String> {
    match saved {
        Ok(Ok(_)) => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(_) => Some(TASK_CUT_OFF.into()),
    }
}

/// A reset on an account that holds the pools it serves until all the
/// account's quota windows were read by requests sent after `at` and show how
/// it went ([`settled`]), or the hold runs out ([`Self::until`]).
#[derive(Debug, Clone)]
struct Hold {
    at: DateTime<Utc>,
    unclear: bool,
    /// After an unclear answer: the latest the attempt can have ended. A
    /// reading that still shows a full window counts only
    /// [`FULL_READING_WAIT_SECS`] after it.
    ended_by: DateTime<Utc>,
    request_id: String,
    /// How often the request was sent, up to the first try that may have
    /// gone through: a refusal of a later one says nothing about it.
    attempts: i64,
    /// Taken in from the ledger ([`Self::from_ledger`]). Only what a plan
    /// says depends on it.
    from_ledger: bool,
}

impl Hold {
    /// The hold of the attempt `r` that ended at `at`.
    fn ended(r: &RedemptionRecord, at: DateTime<Utc>) -> Self {
        Self {
            at,
            unclear: r.status == RedemptionStatus::Ambiguous,
            ended_by: at,
            request_id: r.request_id.clone(),
            attempts: r.attempts,
            from_ledger: false,
        }
    }

    /// The hold of the attempt `r`, sent at `at` and not answered yet.
    fn sent(r: &RedemptionRecord, at: DateTime<Utc>) -> Self {
        Self {
            unclear: true,
            ended_by: at + REDEEM_CALL,
            ..Self::ended(r, at)
        }
    }

    /// The hold of a reset the ledger shows, `offset` from its clock. Nobody
    /// recorded when an unfinished one ended: it counts from its row, never
    /// before this process `started`.
    fn from_ledger(s: &RecentSpend, started: DateTime<Utc>, offset: Duration) -> Self {
        let (at, ended_by) = if s.open {
            (s.ended.max(started), (s.ended + REDEEM_CALL).max(started))
        } else {
            (s.ended, s.ended)
        };
        Self {
            at: at + offset,
            unclear: s.unclear,
            ended_by: ended_by + offset,
            request_id: s.request_id.clone(),
            attempts: s.attempts,
            from_ledger: true,
        }
    }

    /// When the hold ends if nothing settles it sooner, with its account's
    /// `quota` as it stands: [`UNCLEAR_HOLD_MAX_SECS`] after an attempt the
    /// provider gave no clear answer to, and after a confirmed one while the
    /// account was not read since. Else a pool whose accounts cannot be read
    /// would spend reset after reset on the numbers from before the first.
    /// [`RECHECK_FLOOR_SECS`] after a confirmed one once it was read, whatever
    /// it shows, or while it needs a new sign-in: nobody can read it until a
    /// person acts.
    ///
    /// With quota polling off an account is read only when somebody refreshes
    /// it by hand, or when the headers of an answer name every window it has.
    /// Until then a confirmed reset is waited for as long as an unclear one.
    /// That is on purpose: after the shorter wait each pass would spend the
    /// next reset on the same old numbers. A disabled account is not read
    /// either; its hold keeps its time too, for when it is enabled again, but
    /// holds no pool until then ([`PlannerInput::awaiting_recheck`]).
    fn until(&self, quota: Option<&AccountQuota>) -> DateTime<Utc> {
        let looked_at = quota.is_some_and(|q| q.needs_signin || q.read_after(self.at));
        self.at
            + Duration::seconds(if self.unclear || !looked_at {
                UNCLEAR_HOLD_MAX_SECS
            } else {
                RECHECK_FLOOR_SECS
            })
    }

    /// When the hold ends at the latest, while it still holds at `now`: the
    /// one rule passes, views and the re-checks go by. `None`: `quota`, its
    /// account's, settles the reset ([`settled`]), or its time is up.
    fn holds_until(
        &self,
        quota: Option<&AccountQuota>,
        locked: bool,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let until = self.until(quota);
        let over = now >= until || quota.is_some_and(|q| settled(self, q, locked, now));
        (!over).then_some(until)
    }

    /// Whether the call may still be running at `now`: nobody recorded its
    /// end, and its time ([`REDEEM_CALL_MAX`]) is not up. Only what a plan
    /// says depends on it.
    fn running(&self, now: DateTime<Utc>) -> bool {
        self.ended_by > self.at && now < self.ended_by
    }
}

/// [`REDEEM_CALL_MAX`] as a time difference.
const REDEEM_CALL: Duration = Duration::seconds(REDEEM_CALL_MAX.as_secs() as i64);

/// The holds, and what this process knows of the resets behind them.
#[derive(Default)]
struct Holds {
    by_account: BTreeMap<String, Hold>,
    /// The newest reset taken in per account.
    known: BTreeMap<String, Known>,
    /// The account this process is resetting right now: its rows in the
    /// ledger are no news, except while the reset waits to be sent again.
    trying: Option<String>,
    /// The ledger was read at least once.
    read: bool,
}

/// A reset as the ledger last had it: the same row changed again (another
/// process finished it) is news.
struct Known {
    request_id: String,
    updated_at: DateTime<Utc>,
    /// Somebody listening was told.
    announced: bool,
}

impl Holds {
    /// Put `hold` on `account` in place of the one there. The same request
    /// sent once more may have gone through on the earlier try.
    fn put(&mut self, account: &str, mut hold: Hold) {
        if let Some(h) = self.by_account.get(account)
            && h.unclear
            && h.request_id == hold.request_id
        {
            hold.attempts = hold.attempts.min(h.attempts);
        }
        self.by_account.insert(account.to_string(), hold);
    }

    /// Note a reset taken in. False when it is not newer than the one known.
    fn learn(&mut self, account: &str, request_id: &str, updated_at: DateTime<Utc>) -> bool {
        if self
            .known
            .get(account)
            .is_some_and(|k| k.updated_at >= updated_at)
        {
            return false;
        }
        let known = Known {
            request_id: request_id.to_string(),
            updated_at,
            announced: false,
        };
        self.known.insert(account.to_string(), known);
        true
    }

    /// Lift the holds of attempts the ledger now says were refused.
    fn drop_rejected(&mut self, rejected: &BTreeMap<String, i64>) {
        let known = &mut self.known;
        self.by_account.retain(|account, h| {
            // A row not sent yet when it was taken in was sent once since.
            let refused = h.unclear
                && rejected
                    .get(&h.request_id)
                    .is_some_and(|sent| *sent <= h.attempts.max(1));
            if refused
                && known
                    .get(account)
                    .is_some_and(|k| k.request_id == h.request_id)
            {
                // An earlier reset on the account counts again.
                known.remove(account);
            }
            !refused
        });
    }
}

/// Marks the account being reset until dropped, also when the pass is cut
/// off: its row is then taken in like another process's.
struct Trying<'a>(&'a Mutex<Holds>);

impl<'a> Trying<'a> {
    fn new(holds: &'a Mutex<Holds>, account_id: &str) -> Self {
        holds.lock().trying = Some(account_id.to_string());
        Self(holds)
    }
}

impl Drop for Trying<'_> {
    fn drop(&mut self) {
        self.0.lock().trying = None;
    }
}

/// Whether `quota` settles the reset behind `hold`, on an account that is
/// hard `locked` or not: each window counts from when its reading was asked
/// for, across a restart too, and an account without any window was not read
/// at all ([`AccountQuota::read_after`]).
///
/// After a confirmed reset a window that still reads full is the provider
/// being late, so it settles nothing. Any window counts, not only those the
/// grant clears: which ones those are is partly inferred, and after a
/// restart the grant may no longer be listed. At worst the wait lasts to its
/// time limit. After an unclear answer a full window does settle it once
/// the provider had time to show the reset ([`FULL_READING_WAIT_SECS`]):
/// either it did not go through, or it does not clear that window (a spend
/// cap, a model's own week). Waiting longer would not tell.
///
/// A locked account whose windows all show room settles nothing, however the
/// provider answered: it serves nothing, so its pool would look out and spend
/// another reset. The lock may come from a request sent before the reset and
/// refused only after the poll was sent; the next poll usually lifts it.
///
/// So after an unclear answer a locked account is judged by what a poll lifts
/// the lock by: its [`GENERAL_WINDOWS`], full from
/// [`POLL_CLEAR_MAX_GENERAL_PCT`]. With one at that or more the lock stays, so
/// there is nothing to wait for: either the reset did not go through, or the
/// full window is a spend cap, which a banked reset does not clear. With all
/// of them below it the lock is out of date, and a model's own full week says
/// nothing: the reset may not clear that one. An account that reports no
/// general window goes by any window.
///
/// The hold still lasts to its time limit when the windows show room and no
/// poll lifts the lock, as on an account that health keeps out: it counts as
/// locked until health lets it back in.
fn settled(hold: &Hold, quota: &AccountQuota, locked: bool, now: DateTime<Utc>) -> bool {
    let general = |b: &&QuotaBucket| GENERAL_WINDOWS.contains(&b.key.kind);
    let by_lock = hold.unclear && locked && quota.buckets.iter().any(|b| general(&b));
    let full = if by_lock {
        let kept = |b: &QuotaBucket| b.eligible && b.used_at(now) >= POLL_CLEAR_MAX_GENERAL_PCT;
        quota.buckets.iter().filter(general).any(kept)
    } else {
        let dry = |b: &QuotaBucket| b.eligible && b.used_at(now) / 100.0 >= DRY_FRAC;
        quota.buckets.iter().any(dry)
    };
    if full {
        let from = hold.ended_by + Duration::seconds(FULL_READING_WAIT_SECS);
        hold.unclear && quota.read_after(from)
    } else {
        !locked && quota.read_after(hold.at)
    }
}

/// Whether `account` is locked at `now` by `locks`, in the form of
/// [`PlannerInput::active_locks`].
fn is_locked(locks: &BTreeMap<String, DateTime<Utc>>, account: &str, now: DateTime<Utc>) -> bool {
    locks.get(account).is_some_and(|until| now < *until)
}

/// The quota of `account` in `quotas`.
fn quota_of<'a>(quotas: &'a [AccountQuota], account: &str) -> Option<&'a AccountQuota> {
    quotas.iter().find(|q| q.account_id == account)
}

/// The accounts in `holds` that are still held at `now`
/// ([`Hold::holds_until`]).
fn awaiting(
    holds: &BTreeMap<String, Hold>,
    quotas: &[AccountQuota],
    locks: &BTreeMap<String, DateTime<Utc>>,
    now: DateTime<Utc>,
) -> BTreeMap<String, RecheckHold> {
    holds
        .iter()
        .filter_map(|(account, h)| {
            let locked = is_locked(locks, account, now);
            let until = h.holds_until(quota_of(quotas, account), locked, now)?;
            let hold = RecheckHold {
                until,
                unclear: h.unclear,
                running: h.running(now),
                from_ledger: h.from_ledger,
            };
            Some((account.clone(), hold))
        })
        .collect()
}

/// The longest a pass may lag behind the `now` it was started with: just
/// under 13 minutes. A pass takes `now` first and then waits its turn behind
/// another pass or a manual reset. One reset that hangs takes up to a grant
/// check and a call cut off at its limit, so this covers two in a row, and
/// [`PASS_LAG_SLACK_SECS`]; not one in each pool a pass may spend for. Too
/// low, and a reset is dated early; too high costs nothing in production,
/// where both clocks are the same. Only a test that plans at a fixed time
/// needs an offset: keep that time further than this from the wall clock.
const PASS_LAG_MAX_SECS: i64 =
    2 * (GRANT_CHECK_MAX.as_secs() + REDEEM_CALL_MAX.as_secs()) as i64 + PASS_LAG_SLACK_SECS;

/// What a pass does besides its resets (planning, the database) before the
/// next one gets its turn, with room to spare.
const PASS_LAG_SLACK_SECS: i64 = 2 * 60;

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
    /// reset, told once more to a new listener.
    pub at: DateTime<Utc>,
}

/// A manual reset's turn ([`AutoConsumeScheduler::turn`]): while it is held
/// no pass and no other reset runs.
#[must_use = "the turn ends when this is dropped"]
pub struct ResetTurn {
    _flight: tokio::sync::OwnedMutexGuard<()>,
}

/// A pass that planned and now sends its resets.
struct Pass<'a> {
    now: DateTime<Utc>,
    run: &'a PlanRun,
    /// Those it planned with: with a newer count one would be another reset.
    grants: &'a [BankedGrant],
    /// The request ids it sent so far. The plan counted on them, so they hold
    /// back none of its later picks.
    sent: BTreeSet<String>,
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
///
/// Antigravity readings, told by their own tier key, are left out as if never
/// saved: they were valued from an unknown share of the use, and since its
/// recorded value stays out of the planner
/// ([`PlannerInput::leave_out_antigravity_value`]) no new reading could ever
/// replace a wrong size. Only a list saved by an earlier version has any.
fn restorable(
    account_id: &str,
    saved: Vec<CalibrationSample>,
    now: DateTime<Utc>,
) -> Vec<CalibrationSample> {
    let oldest = now - Duration::days(CALIBRATION_RETENTION_DAYS);
    let mut left_out: Vec<CalibrationSample> = Vec::new();
    let mut keep = Vec::new();
    for s in saved
        .into_iter()
        .filter(|s| s.account_id == account_id && !is_antigravity(s))
    {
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

/// Whether `s` was read from an Antigravity account, by the provider part of
/// its [`tier_key`](crate::calibration::tier_key): the account may have
/// another provider by now.
fn is_antigravity(s: &CalibrationSample) -> bool {
    s.tier_key
        .split_once(':')
        .is_some_and(|(provider, _)| provider == SubscriptionProvider::Antigravity.as_str())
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
    /// that account starts empty. Antigravity readings an earlier version
    /// saved are left out: they measured only part of the use, and no new
    /// reading would replace them. Writes nothing, so the stored lists stay
    /// as they are. Returns how many samples were loaded.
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
    run_lock: Arc<tokio::sync::Mutex<()>>,
    /// Recent resets, automatic or manual: account id -> hold. A pool such
    /// an account serves gets no new pick until the account's quota was read
    /// again (or the hold ran out); other pools go on. Every pass and view
    /// takes in what the ledger has that this process does not know, so a
    /// restart forgets nothing.
    holds: Mutex<Holds>,
    /// When this scheduler was made (wall clock): a reset the process before
    /// it left unfinished may have ended as late as this.
    started: DateTime<Utc>,
    /// The pass clock minus the wall clock at the last pass: the ledger
    /// keeps wall-clock times, the holds keep the pass clock's (the same in
    /// production; tests plan at fixed times). `None` before the first pass.
    clock_offset: Mutex<Option<Duration>>,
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
            run_lock: Arc::default(),
            holds: Mutex::default(),
            started: Utc::now(),
            clock_offset: Mutex::new(None),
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

    /// Wait for this caller's turn to reset by hand ([`Self::redeem_in_turn`]),
    /// behind a running pass and earlier callers. Dropping the wait gives the
    /// place up: nothing was sent.
    pub async fn turn(&self) -> ResetTurn {
        ResetTurn {
            _flight: self.run_lock.clone().lock_owned().await,
        }
    }

    /// Manual spend: shares the single-flight lock with `run_once`, so it
    /// never races an auto-consume pass.
    pub async fn redeem_exclusive(
        &self,
        account: &AccountConfig,
        grant: &BankedGrant,
        trigger: &str,
    ) -> CoreResult<RedemptionRecord> {
        let turn = self.turn().await;
        self.redeem_in_turn(turn, account, grant, trigger).await
    }

    /// [`Self::redeem_exclusive`] for a caller whose `turn` it already is,
    /// kept until the reset ends. `reset_spend` waits in its request and runs
    /// this in a task of its own.
    pub async fn redeem_in_turn(
        &self,
        turn: ResetTurn,
        account: &AccountConfig,
        grant: &BankedGrant,
        trigger: &str,
    ) -> CoreResult<RedemptionRecord> {
        let _turn = turn;
        // What a refusal goes back to: also before the first pass.
        self.take_in(self.offset());
        let tried = self.attempt(account, grant, trigger, None, None).await?;
        Ok(tried.record)
    }

    /// Redeem `grant` with its account held from right before the provider
    /// is called: whoever drops this call, and whatever a view plans
    /// meanwhile, the reset may go through. The result then replaces that
    /// hold ([`Self::hold_after`]). `pass_now`: the pass clock when called
    /// from a pass. `may_resend`: [`Caller::may_resend`]. Only under
    /// `run_lock`.
    async fn attempt(
        &self,
        account: &AccountConfig,
        grant: &BankedGrant,
        trigger: &str,
        pass_now: Option<DateTime<Utc>>,
        may_resend: Option<&MayResend<'_>>,
    ) -> CoreResult<Tried> {
        let trying = Trying::new(&self.holds, &account.id);
        // Once the call is sent: the hold there was before it, if any.
        let before: Mutex<Option<Option<Hold>>> = Mutex::new(None);
        let sending = |r: &RedemptionRecord| {
            let mut holds = self.holds.lock();
            *before.lock() = Some(holds.by_account.get(&r.account_id).cloned());
            holds.put(&r.account_id, Hold::sent(r, Utc::now() + self.offset()));
        };
        // On an error after the call was sent nobody knows how it ended: the
        // hold stays as it is.
        let caller = Caller {
            may_resend,
            sending: &sending,
        };
        let tried = self
            .executor
            .redeem_noting(account, grant, trigger, caller)
            .await?;
        let r = &tried.record;
        let Some(before) = before.into_inner() else {
            // Nothing was sent, so this try holds nothing by itself. What the
            // ledger has that this process does not know counts as ever: a
            // reset the provider says was used, or another process's try.
            drop(trying);
            self.take_in(self.offset());
            return Ok(tried);
        };
        if tried.unclear_aside {
            // The row says nothing of this try, so it is held as if it had
            // one of its own that ended now: older rows are no news then.
            let own = RedemptionRecord {
                status: RedemptionStatus::Ambiguous,
                updated_at: Utc::now(),
                ..r.clone()
            };
            self.hold_after(&own, pass_now, before);
        } else {
            self.hold_after(r, pass_now, before);
        }
        Ok(tried)
    }

    /// Every reset from now on that went through or may have, as it ends or
    /// as a pass finds it in the ledger. A new listener is also told of those
    /// that may still be waiting for a fresh reading: the one before it may
    /// have been stopped in the middle of its polls.
    pub fn resets(&self) -> tokio::sync::broadcast::Receiver<ResetEnded> {
        let mut holds = self.holds.lock();
        holds.known.values_mut().for_each(|k| k.announced = false);
        self.resets.subscribe()
    }

    /// Whether the reset on `account_id` still waits for a fresh reading, at
    /// `now` with the account's `quota` and the `locks` as they stand (those
    /// of [`PlannerInput::active_locks`]): the rule passes and views hold its
    /// pools by. True before the first pass read the ledger, when nobody
    /// knows yet.
    pub fn awaits_recheck(
        &self,
        account_id: &str,
        quota: Option<&AccountQuota>,
        locks: &BTreeMap<String, DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> bool {
        let locked = is_locked(locks, account_id, now);
        let holds = self.holds.lock();
        !holds.read
            || holds
                .by_account
                .get(account_id)
                .is_some_and(|h| h.holds_until(quota, locked, now).is_some())
    }

    pub fn latest_plan(&self) -> Option<ResetPlan> {
        self.latest.read().clone()
    }

    /// Plan without spending anything (for previews and `resets_plan`).
    pub async fn preview(&self, now: DateTime<Utc>) -> CoreResult<ResetPlan> {
        let input = self.prepared_input(now).await?;
        let (_, run) = plan_blocking(input).await?;
        Ok(run.plan)
    }

    async fn prepared_input(&self, now: DateTime<Utc>) -> CoreResult<PlannerInput> {
        let mut input = self.source.planner_input(now).await?;
        self.calibration.augment(&mut input, now);
        self.apply_holds(&mut input, now);
        Ok(input)
    }

    /// The input as it is now, for a pass that already planned, with the
    /// accounts awaiting their re-check ([`PlannerInput::awaiting_recheck`]).
    /// By the time it is now: the pass may have started many minutes ago, and
    /// its `now` would pass for a clock that is off ([`clock_offset`]).
    ///
    /// The resets the pass `sent` itself (request ids) are left out. Another
    /// one on the same account is not, also when it ended before the pass's
    /// own did and so is not the account's last. `resending`: an open request
    /// waits for this look to be sent again ([`Self::try_take_in`]). Fails when
    /// the input or the ledger cannot be read.
    async fn look_again(
        &self,
        sent: &BTreeSet<String>,
        resending: bool,
    ) -> CoreResult<PlannerInput> {
        let offset = self.offset();
        let now = Utc::now() + offset;
        let mut live = self.source.planner_input(now).await?;
        let ledger = self.try_take_in(offset, resending)?;
        let mut held = self.holds.lock().by_account.clone();
        held.retain(|account, h| {
            if !sent.contains(&h.request_id) {
                return true;
            }
            let all = ledger.recent.iter().chain(&ledger.hidden);
            let other = all
                .filter(|s| s.account_id == *account && !sent.contains(&s.request_id))
                .max_by_key(|s| s.updated_at);
            if let Some(s) = other {
                *h = Hold::from_ledger(s, self.started, offset);
            }
            other.is_some()
        });
        live.awaiting_recheck = awaiting(&held, &live.quotas, &live.active_locks, now);
        Ok(live)
    }

    /// The account and grant of the pick `due`, if it may be sent by what is
    /// configured and held right now. In doubt it may not.
    async fn still_due(
        &self,
        pass: &Pass<'_>,
        due: &DuePick,
        resending: bool,
    ) -> Option<(AccountConfig, BankedGrant)> {
        let live = match self.look_again(&pass.sent, resending).await {
            Ok(live) => live,
            Err(e) => {
                tracing::warn!(grant = %due.grant_id, error = %e, "could not check a planned reset again; not sent");
                return None;
            }
        };
        let (plan, accounts, policy) = (&pass.run.plan, &live.accounts, &live.policy);
        let still = self
            .executor
            .still_due(due, plan, accounts, pass.grants, policy, pass.now)
            .filter(|_| !held_since(pass.run, due, &live));
        if still.is_none() {
            tracing::info!(grant = %due.grant_id, "a planned reset is not due any more; not sent");
        }
        still.map(|(account, grant)| (account.clone(), grant.clone()))
    }

    /// Try the pick `due` of `pass`, if it is still due: right before, and
    /// again once the provider was asked about an earlier try of it. `None`:
    /// it was not due any more, or nobody knows how it ended.
    async fn spend(&self, pass: &Pass<'_>, due: &DuePick) -> Option<Tried> {
        let (account, grant) = self.still_due(pass, due, false).await?;
        let may_resend = || -> Allowed<'_> {
            Box::pin(async move { self.still_due(pass, due, true).await.is_some() })
        };
        let tried = self
            .attempt(&account, &grant, "auto", Some(pass.now), Some(&may_resend))
            .await;
        tried
            .inspect_err(
                |e| tracing::warn!(grant = %grant.id, error = %e, "auto redemption failed"),
            )
            .ok()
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
        let offset = clock_offset(now);
        if self.clock_offset.lock().replace(offset).is_none() {
            // A manual reset before the first pass was dated by the wall
            // clock.
            for h in self.holds.lock().by_account.values_mut() {
                h.at += offset;
                h.ended_by += offset;
            }
        }
        input.refused_grants.extend(self.take_in(offset).refused);
        let mut holds = self.holds.lock();
        holds
            .by_account
            .retain(|account, h| now < h.until(quota_of(&input.quotas, account)));
        input.awaiting_recheck =
            awaiting(&holds.by_account, &input.quotas, &input.active_locks, now);
        drop(holds);
        input.redeem_cooldowns = self.executor.redeem_cooldowns(now);
    }

    fn offset(&self) -> Duration {
        self.clock_offset.lock().unwrap_or_default()
    }

    /// [`Self::try_take_in`] for whoever goes on without the ledger: nothing
    /// was read when it could not be, and the next pass tries again.
    fn take_in(&self, offset: Duration) -> LedgerHolds {
        self.try_take_in(offset, false).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not read recent resets");
            LedgerHolds::default()
        })
    }

    /// Read the ledger and take in what this process does not know: a reset
    /// from before a restart, one another process made (a manual one in a
    /// draining router) or finished since, one a stopped pass left behind.
    /// Each is held and announced once per change of its row. One that turned
    /// out refused no longer holds anything. Returns what was read.
    ///
    /// The rows of the account this process is resetting are left alone, but
    /// not while that reset waits to be sent again (`resending`): another
    /// process may have reset the account since, or sent the same request. Its
    /// own row is no news as long as nobody changed it.
    fn try_take_in(&self, offset: Duration, resending: bool) -> CoreResult<LedgerHolds> {
        // Read under the lock: an attempt that ends meanwhile is not taken
        // in as it was before.
        let mut holds = self.holds.lock();
        let ledger = ledger_holds(self.executor.db())?;
        holds.read = true;
        holds.drop_rejected(&ledger.rejected);
        for s in &ledger.recent {
            let account = s.account_id.as_str();
            if holds.trying.as_deref() == Some(account) && !resending {
                continue;
            }
            if holds.learn(account, &s.request_id, s.updated_at) {
                holds.put(account, Hold::from_ledger(s, self.started, offset));
            }
            self.announce(&mut holds, account, &s.request_id, s.updated_at);
        }
        Ok(ledger)
    }

    /// Tell the listeners of the reset known on `account`, if it is this one
    /// and they were not told yet. Without a listener it stays due, and the
    /// next pass tries again.
    fn announce(
        &self,
        holds: &mut Holds,
        account: &str,
        request_id: &str,
        updated_at: DateTime<Utc>,
    ) {
        if let Some(k) = holds.known.get_mut(account)
            && !k.announced
            && k.request_id == request_id
            && k.updated_at == updated_at
        {
            let reset = ResetEnded {
                account_id: account.to_string(),
                at: updated_at,
            };
            k.announced = self.resets.send(reset).is_ok();
        }
    }

    /// A fingerprint of the holds that change without a ledger write, at
    /// `now` with `quotas` as polled and `locks` as in
    /// [`PlannerInput::active_locks`]: accounts awaiting their re-check (a
    /// poll, a lock that ends or the clock lifts them), whether their reset
    /// may still be running and is known from the ledger alone, and providers
    /// cooling down. A view's cached plan is reused only while it is the
    /// same, so its copy never shows a hold that lifted. A new refusal, a
    /// spend or a new hold comes with a ledger write, which bumps the grants
    /// revision anyway; a refusal ageing out shows within the cache's 30 s.
    /// Cheap: no ledger read.
    pub fn hold_signature(
        &self,
        quotas: &[AccountQuota],
        locks: &BTreeMap<String, DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for (account, hold) in awaiting(&self.holds.lock().by_account, quotas, locks, now) {
            account.hash(&mut h);
            hold.unclear.hash(&mut h);
            hold.running.hash(&mut h);
            hold.from_ledger.hash(&mut h);
            hold.until.timestamp().hash(&mut h);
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
    /// upstream: the hold from `before` the call is back, if there was one.
    /// So it is after one that changed nothing; when another process is still
    /// trying the same reset, the account is then held for that try. Announces
    /// the others ([`Self::resets`]), which never waits for a listener. Only
    /// for one that was sent.
    fn hold_after(
        &self,
        r: &RedemptionRecord,
        pass_now: Option<DateTime<Utc>>,
        before: Option<Hold>,
    ) {
        let mut holds = self.holds.lock();
        let account = r.account_id.as_str();
        let still_out = r.status == RedemptionStatus::InFlight;
        if still_out || r.status == RedemptionStatus::Rejected || only_earlier_try_counts(r) {
            match before {
                Some(h) => holds.by_account.insert(account.to_string(), h),
                None => holds.by_account.remove(account),
            };
            if still_out {
                // Taken in from the ledger, and announced, by the next look.
                holds.put(account, Hold::sent(r, r.updated_at + self.offset()));
            }
            return;
        }
        let ended = r.updated_at + self.offset();
        let at = pass_now.map_or(ended, |now| ended.max(now));
        holds.put(account, Hold::ended(r, at));
        // News whatever its time says: the clock may have been set back.
        holds.known.remove(account);
        holds.learn(account, &r.request_id, r.updated_at);
        self.announce(&mut holds, account, &r.request_id, r.updated_at);
    }

    /// Save the calibration samples of `accounts` that changed, on the
    /// blocking pool. A failure is logged and tried again on the next pass;
    /// it never fails this one.
    async fn save_calibration(&self, accounts: BTreeSet<String>) {
        let (calibration, db) = (self.calibration.clone(), self.executor.db().clone());
        let saved = tokio::task::spawn_blocking(move || calibration.save(&db, &accounts)).await;
        if let Some(error) = save_error(saved) {
            tracing::warn!(error = %error, "could not save the quota size readings");
        }
    }

    /// One pass: plan, publish hints, save changed calibration samples,
    /// spend the just-in-time picks that are due (at most one per pool).
    /// Overlapping calls wait for the running pass instead of running
    /// concurrently.
    pub async fn run_once(&self, now: DateTime<Utc>) -> CoreResult<SchedulerRun> {
        let _flight = self.run_lock.lock().await;
        let input = self.prepared_input(now).await?;
        // Saved while the pass plans: what a crash can lose is this pass's
        // readings at most, and a pass takes no longer for it.
        let save = self.save_calibration(input.accounts.iter().map(|a| a.id.clone()).collect());
        let (planned, ()) = tokio::join!(plan_blocking(input), save);
        let (input, run) = planned?;
        let p = &run.plan;
        if let Some(h) = &self.hints {
            h.publish(p.routing_hints.clone());
        }
        // Each reset is held and announced as it ends, not after the last
        // pool's call, which may take minutes. So what is configured, and who
        // is held, is read again for each. That only ever stops a pick: the
        // next pass plans afresh.
        let mut pass = Pass {
            now,
            run: &run,
            grants: &input.grants,
            sent: BTreeSet::new(),
        };
        let mut redemptions = Vec::new();
        // The accounts a pick of this pass did not go through on. Their later
        // picks were planned as if it had, and may be worth nothing without.
        let mut without = BTreeSet::new();
        for due in &p.due_now {
            if without.contains(&due.account_id) {
                tracing::info!(grant = %due.grant_id, "a planned reset counted on one before it that did not go through; not sent");
                continue;
            }
            let tried = self.spend(&pass, due).await;
            let through = |t: &Tried| t.record.status == RedemptionStatus::Redeemed;
            if !tried.as_ref().is_some_and(through) {
                without.insert(due.account_id.clone());
            }
            let Some(tried) = tried.filter(|t| !t.withdrawn) else {
                continue;
            };
            if tried.sent {
                pass.sent.insert(tried.record.request_id.clone());
            }
            redemptions.push(tried.record);
        }
        *self.latest.write() = Some(run.plan.clone());
        Ok(SchedulerRun {
            plan: run.plan,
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
    /// One that panics is over, and the next one comes at its usual time.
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
                let pass = contain("a reset planner pass", self.run_once(Utc::now()));
                if let Some(Err(e)) = pass.await {
                    tracing::warn!(error = %e, "reset planner pass failed");
                }
            }
        })
    }

    /// Run a pass every `interval` forever, until the returned handle is
    /// aborted. An abort while the pass plans leaves `plan()` running on the
    /// blocking pool, but its result is dropped: nothing is published or
    /// redeemed and `latest` is not written. An abort during redemptions cuts
    /// them off; `spawn_until` lets a pass finish. A pass that panics ends as
    /// it does there.
    pub fn spawn(self: Arc<Self>, interval: StdDuration) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut last_start = None;
            loop {
                self.next_pass(&mut tick, last_start).await;
                last_start = Some(tokio::time::Instant::now());
                let pass = contain("a reset planner pass", self.run_once(Utc::now()));
                if let Some(Err(e)) = pass.await {
                    tracing::warn!(error = %e, "reset planner pass failed");
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The error of a task that panicked as if it quoted a provider's reply.
    async fn panicked() -> JoinError {
        let quoted = "{token: hunter2}";
        let task = tokio::task::spawn_blocking(move || panic!("cannot read reply {quoted}"));
        let e: Result<(), JoinError> = task.await;
        let e = e.unwrap_err();
        assert!(e.to_string().contains("hunter2"), "{e}");
        e
    }

    #[tokio::test]
    async fn a_planner_pass_that_panics_fails_with_a_fixed_text() {
        const SAID: &str = "planner pass failed: it ended unexpectedly";
        let e = pass_cut_off(panicked().await);
        assert!(
            matches!(&e, CoreError::Io(e) if e.to_string() == SAID),
            "{e}"
        );
        // A real one: it cannot plan past the end of time.
        let input = PlannerInput::new(DateTime::<Utc>::MAX_UTC);
        let e = plan_blocking(input).await.err().unwrap();
        assert!(
            matches!(&e, CoreError::Io(e) if e.to_string() == SAID),
            "{e}"
        );
    }

    /// What is logged of samples that were not saved.
    #[tokio::test]
    async fn a_save_that_panics_is_logged_with_a_fixed_text() {
        assert_eq!(save_error(Ok(Ok(1))), None);
        let real = CoreError::Invalid("the disk is full".into());
        assert!(save_error(Ok(Err(real))).unwrap().contains("disk is full"));
        let e = save_error(Err(panicked().await));
        assert_eq!(e.as_deref(), Some("it ended unexpectedly"));
    }
}
