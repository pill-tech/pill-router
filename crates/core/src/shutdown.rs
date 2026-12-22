//! The process-wide "shutting down" marks.
//!
//! Two marks, both set once and never undone:
//!
//! - **stopping** ([`ShutdownFlag::mark_stopping`]): a stop (`SIGTERM`,
//!   Ctrl-C) reached the process. It changes nothing about serving, and
//!   starting harnesses is still allowed. A stop of the whole service
//!   (systemd's `KillMode=control-group`) also signals every harness at once,
//!   long before the router stops them itself, so while it is set a harness
//!   that dies ([`is_harness_death`]) was most likely stopped with the
//!   router: see [`ShutdownFlag::cuts_harness`].
//! - **cut** ([`ShutdownFlag::set`], implies stopping): the router itself is
//!   tearing down in-flight upstream work (the harness processes) at the end
//!   of a drain: on a stop, at a hot swap's drain deadline, or when the new
//!   process died during a swap. No harness starts after it.
//!
//! A failure either mark explains is the router's own doing, never the
//! upstream's: it is recorded as a local [`SHUTDOWN_CUT_KIND`] error with no
//! blame on the account or target, and nothing fails over in the exiting
//! process.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Error kind (and `error_events.kind`) of a request cut by the router's own
/// shutdown.
pub const SHUTDOWN_CUT_KIND: &str = "shutdown_cut";

/// What a harness's pending calls fail with when the router stops it to shut
/// down, or when it died while the router was stopping (in place of "harness
/// exited").
pub const HARNESS_SHUTDOWN_MSG: &str = "harness stopped for shutdown";

/// What a client is told when its request is cut by the router's shutdown.
pub const SHUTDOWN_CUT_MSG: &str = "pill-router is restarting; retry the request";

/// How long a harness that died on its own waits for a stop to be seen before
/// it fails its pending calls (see [`ShutdownFlag::stopping_within`]). A
/// service stop signals the router and its harnesses together; the router's
/// signal task usually marks the stop first, but a harness can exit (and
/// close its output) before that task runs.
pub const STOP_RACE: Duration = Duration::from_millis(250);

/// Failure texts that mean a harness process went away (rather than an
/// upstream answer): the harness layer's own words for a dead, exited or
/// stopped harness. Only ever read for a harness attempt's failure (see
/// [`ShutdownFlag::cuts_harness`]), never for an HTTP upstream's text.
const HARNESS_DEATH: [&str; 5] = [
    HARNESS_SHUTDOWN_MSG,
    "harness exited",
    "harness is not running",
    "harness stdin closed",
    "harness dropped the request",
];

/// Whether `msg` says a harness process went away (see [`HARNESS_DEATH`]).
/// Matched anywhere in the text, case aside: the proxy sees these words
/// wrapped in its own error text.
pub fn is_harness_death(msg: &str) -> bool {
    let msg = msg.to_ascii_lowercase();
    HARNESS_DEATH.iter().any(|p| msg.contains(p))
}

#[derive(Debug, Default)]
struct Marks {
    stopping: AtomicBool,
    cut: AtomicBool,
}

/// The shared "stopping" and "cut" marks. Clones share them.
#[derive(Clone, Debug, Default)]
pub struct ShutdownFlag(Arc<Marks>);

impl ShutdownFlag {
    pub fn new() -> Self {
        Self::default()
    }

    /// The router is tearing down its in-flight upstream work (idempotent,
    /// never undone). Implies [`Self::mark_stopping`].
    pub fn set(&self) {
        self.0.stopping.store(true, Ordering::SeqCst);
        self.0.cut.store(true, Ordering::SeqCst);
    }

    /// Whether [`Self::set`] ran: no harness starts, nothing fails over.
    pub fn is_set(&self) -> bool {
        self.0.cut.load(Ordering::SeqCst)
    }

    /// A stop reached the process (idempotent, never undone). Serving goes on
    /// as usual.
    pub fn mark_stopping(&self) {
        self.0.stopping.store(true, Ordering::SeqCst);
    }

    /// Whether a stop reached the process (or [`Self::set`] ran).
    pub fn is_stopping(&self) -> bool {
        self.0.stopping.load(Ordering::SeqCst)
    }

    /// Whether a harness (ACP) attempt's failure `msg` is the router's own
    /// shutdown cutting the request: the router stopped its harnesses, or the
    /// harness died ([`is_harness_death`]) while the process is stopping. A
    /// real upstream error keeps its verdict while stopping. An HTTP
    /// upstream's failure is a cut only once [`Self::is_set`]: its text is
    /// the upstream's, never read here.
    pub fn cuts_harness(&self, msg: &str) -> bool {
        self.is_set() || (self.is_stopping() && is_harness_death(msg))
    }

    /// Whether the process is stopping now, or a stop is seen within `d`
    /// (checked every 10 ms).
    pub async fn stopping_within(&self, d: Duration) -> bool {
        let until = tokio::time::Instant::now() + d;
        loop {
            if self.is_stopping() {
                return true;
            }
            if tokio::time::Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_the_marks() {
        let a = ShutdownFlag::new();
        let b = a.clone();
        assert!(!b.is_set() && !b.is_stopping());
        a.mark_stopping();
        assert!(b.is_stopping());
        assert!(!b.is_set(), "a stop alone never refuses work");
        a.set();
        assert!(b.is_set() && b.is_stopping());
        a.set();
        assert!(a.is_set());
    }

    #[test]
    fn a_stop_explains_harness_deaths_only() {
        let f = ShutdownFlag::new();
        assert!(!f.cuts_harness("harness exited"));
        f.mark_stopping();
        for death in [
            "harness exited",
            "transient: harness stopped for shutdown",
            "harness is not running",
            "harness stdin closed",
        ] {
            assert!(f.cuts_harness(death), "{death}");
        }
        for real in [
            "upstream overloaded",
            "rate limited",
            "prompt is too long",
            "write failed: Broken pipe (os error 32)",
        ] {
            assert!(!f.cuts_harness(real), "{real}");
        }
        f.set();
        assert!(
            f.cuts_harness("upstream overloaded"),
            "the router's own stop cuts everything"
        );
    }

    #[tokio::test]
    async fn stopping_within_sees_a_stop_that_comes_in_time() {
        let f = ShutdownFlag::new();
        assert!(!f.stopping_within(Duration::from_millis(30)).await);
        let g = f.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            g.mark_stopping();
        });
        assert!(f.stopping_within(STOP_RACE).await);
    }
}
