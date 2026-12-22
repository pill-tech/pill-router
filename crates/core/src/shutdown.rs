//! The process-wide "shutting down" mark.
//!
//! Set once the router starts tearing down in-flight upstream work (the
//! harness processes) at the end of a drain: on a stop, at a hot swap's drain
//! deadline, or when the new process died during a swap. From then on a
//! failure of an in-flight request is the router's own doing, never the
//! upstream's: it is recorded as a local [`SHUTDOWN_CUT_KIND`] error with no
//! blame on the account or target, and nothing fails over or starts a new
//! harness in the exiting process.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Error kind (and `error_events.kind`) of a request cut by the router's own
/// shutdown.
pub const SHUTDOWN_CUT_KIND: &str = "shutdown_cut";

/// What a harness's pending calls fail with when the router stops it to shut
/// down (in place of "harness exited").
pub const HARNESS_SHUTDOWN_MSG: &str = "harness stopped for shutdown";

/// What a client is told when its request is cut by the router's shutdown.
pub const SHUTDOWN_CUT_MSG: &str = "pill-router is restarting; retry the request";

/// A shared, set-once "shutting down" mark. Clones share the mark.
#[derive(Clone, Debug, Default)]
pub struct ShutdownFlag(Arc<AtomicBool>);

impl ShutdownFlag {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark the process as shutting down (idempotent, never undone).
    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_the_mark() {
        let a = ShutdownFlag::new();
        let b = a.clone();
        assert!(!b.is_set());
        a.set();
        assert!(b.is_set());
        a.set();
        assert!(a.is_set());
    }
}
