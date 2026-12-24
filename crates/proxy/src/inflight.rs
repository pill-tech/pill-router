//! The data-plane requests running now: counted for the graceful drain, and
//! named (in the log and the error log) when the process exits before they
//! end.
//!
//! An entry never holds the body, the prompt, a session key, an API key or
//! the full User-Agent.

use parking_lot::Mutex;
use pill_router_core::ErrorCaller;
use pill_router_core::routing::SessionKey;
use pill_router_core::shutdown::SHUTDOWN_CUT_KIND;
use pill_router_core::usage::ErrorProvenance;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

use crate::engine::{error_event, session_tag};
use crate::state::ProxyState;

/// Most requests named one by one at the end of a drain, in the log and in
/// the error log each.
pub const MAX_NAMED: usize = 50;
/// Longest model name an entry keeps, in characters: the client chooses it.
pub const MAX_MODEL_CHARS: usize = 128;

/// How the current target is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Straight to the upstream's HTTP API.
    Http,
    /// Through a harness process (ACP).
    Harness,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Http => "http",
            Transport::Harness => "harness",
        }
    }
}

/// Counts and names the requests in flight (including open streams), for the
/// graceful drain.
#[derive(Clone, Default)]
pub struct InFlight {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    running: Mutex<Running>,
    idle: Notify,
}

#[derive(Default)]
struct Running {
    next: u64,
    /// By arrival, oldest first.
    entries: BTreeMap<u64, RequestEntry>,
}

/// What is known of one running request. Clones share it; it outlives its
/// place in [`InFlight`] harmlessly.
#[derive(Clone)]
pub struct RequestEntry(Arc<Entry>);

struct Entry {
    started: Instant,
    route: &'static str,
    /// The session's short hash (see `engine::session_tag`), never its key.
    session: String,
    client_product: Option<String>,
    caller: ErrorCaller,
    now: Mutex<Now>,
    cut: Arc<AtomicBool>,
}

/// The part of an entry that changes while the request runs.
struct Now {
    model: String,
    target: Option<(String, Transport)>,
}

impl RequestEntry {
    /// The request's non-identifying caller class, for error rows.
    pub fn caller(&self) -> ErrorCaller {
        self.0.caller
    }

    /// The model the request turned out to route as.
    pub fn set_model(&self, model: &str) {
        let model = named_model(model);
        self.0.now.lock().model = model;
    }

    /// The target being tried from now on.
    pub fn set_target(&self, key: &str, transport: Transport) {
        let target = Some((key.to_string(), transport));
        self.0.now.lock().target = target;
    }

    /// The target being tried, `None` before the first attempt.
    pub fn target(&self) -> Option<(String, Transport)> {
        self.0.now.lock().target.clone()
    }

    pub fn model(&self) -> String {
        self.0.now.lock().model.clone()
    }

    /// The request's one "cut by the router's shutdown" mark: whoever sets
    /// it records the request's `shutdown_cut` row.
    pub(crate) fn cut_mark(&self) -> Arc<AtomicBool> {
        self.0.cut.clone()
    }

    fn age_secs(&self) -> u64 {
        self.0.started.elapsed().as_secs()
    }
}

/// A model name fit for a log line: one line, at most [`MAX_MODEL_CHARS`].
fn named_model(model: &str) -> String {
    model
        .chars()
        .take(MAX_MODEL_CHARS)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Held for the life of a request/stream.
pub struct RequestGuard {
    id: u64,
    entry: RequestEntry,
    inner: Arc<Inner>,
}

impl RequestGuard {
    pub fn entry(&self) -> RequestEntry {
        self.entry.clone()
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        let idle = {
            let mut running = self.inner.running.lock();
            running.entries.remove(&self.id);
            running.entries.is_empty()
        };
        if idle {
            self.inner.idle.notify_waiters();
        }
    }
}

/// The requests a drain owes time past its limit (see
/// [`InFlight::started_between`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartedLate {
    pub requests: usize,
    /// When the last of them started.
    pub newest: Instant,
}

impl InFlight {
    /// A request on `route` starts. `client_product` is the client's product
    /// token (see `handlers::client_product`); it and the hash of `session`
    /// are for log lines only.
    pub fn enter(
        &self,
        route: &'static str,
        model: &str,
        session: Option<&SessionKey>,
        client_product: Option<String>,
        caller: ErrorCaller,
    ) -> RequestGuard {
        let (session, model) = (session_tag(session), named_model(model));
        let (id, entry) = {
            let mut running = self.inner.running.lock();
            let entry = RequestEntry(Arc::new(Entry {
                // Read under the lock: a drain at its limit then either sees
                // this request, or it started after the limit.
                started: Instant::now(),
                route,
                session,
                client_product,
                caller,
                now: Mutex::new(Now {
                    model,
                    target: None,
                }),
                cut: Arc::default(),
            }));
            let id = running.next;
            running.next += 1;
            running.entries.insert(id, entry.clone());
            (id, entry)
        };
        RequestGuard {
            id,
            entry,
            inner: self.inner.clone(),
        }
    }

    pub fn count(&self) -> usize {
        self.inner.running.lock().entries.len()
    }

    /// The requests running now, oldest first.
    pub fn running(&self) -> Vec<RequestEntry> {
        self.inner
            .running
            .lock()
            .entries
            .values()
            .cloned()
            .collect()
    }

    /// The requests running now that started after `from` and before `to`;
    /// `None` when there are none.
    pub fn started_between(&self, from: Instant, to: Instant) -> Option<StartedLate> {
        let running = self.inner.running.lock();
        let started = running.entries.values().map(|r| r.0.started);
        let late = started.filter(|at| *at > from && *at < to);
        let (mut requests, mut newest) = (0, None);
        for at in late {
            requests += 1;
            newest = newest.max(Some(at));
        }
        newest.map(|newest| StartedLate { requests, newest })
    }

    /// Wait until no request is in flight or `timeout` elapses. Returns `true` when drained.
    pub async fn drain(&self, timeout: Duration) -> bool {
        let wait = async {
            loop {
                let notified = self.inner.idle.notified();
                if self.count() == 0 {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(timeout, wait).await.is_ok()
    }

    /// Log one line per request still running at the end of a drain, at most
    /// [`MAX_NAMED`], then how many more there are.
    pub fn log_running(&self) {
        let running = self.running();
        for r in running.iter().take(MAX_NAMED) {
            let (target, transport) = match r.target() {
                Some((key, t)) => (key, t.as_str()),
                None => ("-".to_string(), "-"),
            };
            tracing::warn!(
                route = r.0.route,
                model = %r.model(),
                session = %r.0.session,
                client_product = r.0.client_product.as_deref().unwrap_or("-"),
                client = r.0.caller.client.as_str(),
                session_source = r.0.caller.session_source.map_or("-", |s| s.as_str()),
                target = %target,
                transport,
                age_secs = r.age_secs(),
                "request still running at the end of the drain"
            );
        }
        let left_out = running.len().saturating_sub(MAX_NAMED);
        if left_out > 0 {
            tracing::warn!(
                left_out,
                "more requests still running at the end of the drain"
            );
        }
    }
}

impl ProxyState {
    /// Record a `shutdown_cut` row for each request still running as the
    /// process exits, unless its "cut" mark says it has one (a harness reply
    /// the shutdown cut records its own); at most [`MAX_NAMED`]. The rows
    /// name no target and touch nothing else, like the engine's.
    ///
    /// Returns by `until`, written or not. The write runs on a thread of its
    /// own, not the runtime's: a runtime waits for its blocking tasks when
    /// it is dropped, but the process exits past this thread. The thread
    /// gives the shared connection back by `until` too.
    pub async fn record_cut_requests(&self, until: tokio::time::Instant) {
        let (mut rows, mut left_out) = (Vec::new(), 0usize);
        for r in self.inflight.running() {
            if rows.len() == MAX_NAMED {
                left_out += usize::from(!r.0.cut.load(Ordering::SeqCst));
                continue;
            }
            if r.0.cut.swap(true, Ordering::SeqCst) {
                continue;
            }
            rows.push(error_event(
                self,
                r.caller(),
                ErrorProvenance::Local,
                &r.model(),
                None,
                None,
                SHUTDOWN_CUT_KIND,
                &format!(
                    "still running when pill-router upgraded or restarted; cut off after {} s",
                    r.age_secs()
                ),
            ));
        }
        if rows.is_empty() {
            return;
        }
        let n = rows.len();
        let (tx, done) = tokio::sync::oneshot::channel();
        let ledger = self.ledger.clone();
        let started = std::thread::Builder::new()
            .name("cut-requests".into())
            .spawn(move || {
                let _ = tx.send(ledger.record_errors_by(&rows, until.into_std()));
            });
        if let Err(e) = started {
            tracing::warn!(rows = n, error = %e, "could not record the requests the exit cuts");
            return;
        }
        match tokio::time::timeout_at(until, done).await {
            Ok(Ok(Ok(()))) => {
                tracing::info!(rows = n, left_out, "recorded the requests the exit cuts");
            }
            Ok(Ok(Err(e))) => {
                tracing::warn!(rows = n, error = %e, "could not record the requests the exit cuts");
            }
            Ok(Err(_)) | Err(_) => {
                // The thread may still finish before the process is gone.
                tracing::warn!(
                    rows = n,
                    "no time left to record the requests the exit cuts; their rows may be missing"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request held up on its way in counts from when it is in, so a drain
    /// that looked at its limit never missed one that started before it.
    #[test]
    fn a_request_starts_when_it_can_be_seen() {
        let inflight = InFlight::default();
        let looking = inflight.inner.running.lock();
        std::thread::scope(|t| {
            let entering = t.spawn(|| {
                let caller = ErrorCaller::default();
                inflight.enter("/v1/messages", "m", None, None, caller)
            });
            std::thread::sleep(Duration::from_millis(200));
            let looked = Instant::now();
            drop(looking);
            let guard = entering.join().unwrap();
            assert!(guard.entry.0.started >= looked);
        });
    }
}
