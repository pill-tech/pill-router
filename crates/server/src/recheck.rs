//! Polls an account right after its banked reset.
//!
//! The pools a reset account serves wait for a fresh reading of its quota,
//! and the regular poll may be minutes off: until then they get no other
//! reset, though they may need one, and in the end the next pass would plan on
//! the numbers from before the reset. So each reset that went through, or may
//! have, starts a few polls of that account, until one settles it
//! ([`AutoConsumeScheduler::awaits_recheck`]). The scheduler and a manual
//! reset never wait for them.

use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use pill_router_acp::PollerLoop;
use pill_router_core::panics::contain;
use pill_router_core::routing::ModelPoolRouter;
use pill_router_core::{ConfigStore, SharedClock};
use pill_router_mcp::ControlPlane;
use pill_router_planner::{AutoConsumeScheduler, ResetEnded};

use crate::app::Services;

/// When an account is polled after its reset. The first tries may find the
/// provider still reporting the old numbers; the last one leaves a slow poll
/// time to answer within the two minutes after which a reading ends the wait
/// whatever it shows.
pub const RECHECK_TRIES: &[Duration] = &[
    Duration::from_secs(5),
    Duration::from_secs(20),
    Duration::from_secs(50),
    Duration::from_secs(90),
];

#[derive(Clone)]
struct Recheck {
    config: ConfigStore,
    clock: SharedClock,
    pool: Arc<ModelPoolRouter>,
    poller: Arc<PollerLoop>,
    scheduler: Arc<AutoConsumeScheduler>,
    control: Arc<ControlPlane>,
    /// Each account's newest reset: a series of tries for an older one ends.
    newest: Arc<parking_lot::Mutex<HashMap<String, DateTime<Utc>>>>,
}

/// Poll each account `tries` after a reset on it, from now until `stop`
/// turns true. A poll already running then finishes first: the pass after it
/// may be spending a reset.
pub fn spawn(
    s: &Services,
    tries: &'static [Duration],
    mut stop: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let mut resets = s.scheduler.resets();
    let recheck = Recheck {
        config: s.config.clone(),
        clock: s.clock.clone(),
        pool: s.pool.clone(),
        poller: s.poller.clone(),
        scheduler: s.scheduler.clone(),
        control: s.control.clone(),
        newest: Arc::default(),
    };
    tokio::spawn(async move {
        let mut series = JoinSet::new();
        loop {
            let reset = tokio::select! {
                _ = stop.wait_for(|s| *s) => break,
                _ = series.join_next(), if !series.is_empty() => continue,
                r = resets.recv() => match r {
                    Ok(reset) => reset,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                },
            };
            if recheck.is_new(&reset) {
                series.spawn(recheck.clone().run(reset, tries, stop.clone()));
            }
        }
        while series.join_next().await.is_some() {}
    })
}

impl Recheck {
    /// Whether `reset` is another one than the account's last, which it then
    /// replaces. Its time may be earlier: the clock can be set back.
    fn is_new(&self, reset: &ResetEnded) -> bool {
        let mut newest = self.newest.lock();
        let new = newest
            .get(&reset.account_id)
            .is_none_or(|at| *at != reset.at);
        if new {
            newest.insert(reset.account_id.clone(), reset.at);
        }
        new
    }

    /// Whether `reset` is still the account's newest, and the account may be
    /// polled.
    fn current(&self, reset: &ResetEnded) -> bool {
        let id = reset.account_id.as_str();
        let cfg = self.config.current();
        cfg.pollers.enabled
            && cfg.account(id).is_some_and(|a| a.enabled)
            && self.newest.lock().get(id) == Some(&reset.at)
    }

    fn awaited(&self, reset: &ResetEnded) -> bool {
        let id = reset.account_id.as_str();
        let quota = self.pool.quotas().get(id);
        let locks = self.control.hard_account_locks();
        self.scheduler
            .awaits_recheck(id, quota.as_ref(), &locks, self.clock.now())
    }

    async fn run(
        self,
        reset: ResetEnded,
        tries: &'static [Duration],
        mut stop: watch::Receiver<bool>,
    ) {
        let start = Instant::now();
        for (n, after) in tries.iter().enumerate() {
            tokio::select! {
                _ = tokio::time::sleep_until(start + *after) => {}
                _ = stop.wait_for(|s| *s) => return,
            }
            if !self.current(&reset) {
                return;
            }
            // The first poll always goes. A later one is skipped once a
            // reading settled the reset; the ones after it look again.
            if n > 0 && !self.awaited(&reset) {
                continue;
            }
            // One that panics leaves the later ones to come.
            let poll = self.poller.poll_now(Some(&reset.account_id));
            contain("a poll after a reset", poll).await;
        }
    }
}
