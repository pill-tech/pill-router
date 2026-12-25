//! Config hot reload (file watch + SIGHUP) and the shutdown signal.

use std::sync::Arc;
use std::time::Duration;

use pill_router_core::panics::contain;
use pill_router_core::routing::ModelPoolRouter;
use pill_router_core::{ConfigStore, CoreResult};
use tokio::task::JoinHandle;

/// Resolves on Ctrl-C or SIGTERM.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
}

/// Reload the config when the file's content changes (polled) or on SIGHUP.
/// Invalid edits are logged and ignored; the previous config stays live.
///
/// A change made since the store was loaded is taken up before this returns.
/// A look that panics is over, and the next one comes at its usual time.
pub fn spawn_config_watcher(store: ConfigStore, poll: Duration) -> Option<JoinHandle<()>> {
    store.path()?;
    let mut refused = None;
    log_reload(store.refresh(), &mut refused);
    Some(tokio::spawn(async move {
        #[cfg(unix)]
        let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();
        loop {
            #[cfg(unix)]
            let hup_fut = async {
                match hup.as_mut() {
                    Some(h) => {
                        h.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            #[cfg(not(unix))]
            let hup_fut = std::future::pending::<()>();
            let forced = tokio::select! {
                _ = tokio::time::sleep(poll) => false,
                _ = hup_fut => true,
            };
            contain("a config reload", async {
                if forced {
                    refused = None;
                    log_reload(store.reload().map(|_| true), &mut refused);
                } else {
                    log_reload(store.refresh(), &mut refused);
                }
            })
            .await;
        }
    }))
}

/// Log what came of a look at the file, a refusal (`refused` holds the last)
/// only when it is a new one.
fn log_reload(reloaded: CoreResult<bool>, refused: &mut Option<String>) {
    match reloaded {
        Ok(changed) => {
            *refused = None;
            if changed {
                tracing::info!("config reloaded");
            }
        }
        Err(e) => {
            let e = Some(e.to_string());
            if *refused != e {
                tracing::warn!(
                    error = e.as_deref(),
                    "config reload rejected; keeping previous config"
                );
                *refused = e;
            }
        }
    }
}

/// Lift an account's learned model exclusions whenever its plan tier
/// changes in the live config (a poll learned a new plan, or an operator
/// edited it): a new plan may include what the old one refused. See
/// [`ModelPoolRouter::lift_exclusions_for_plan_changes`]. Runs until the
/// process exits.
///
/// Not in a process that handed over: the lifts go to the stored ledger, where
/// a late one would cancel what the new process has learned since.
pub fn spawn_plan_change_watch(store: &ConfigStore, pool: Arc<ModelPoolRouter>) -> JoinHandle<()> {
    let store = store.clone();
    let mut rx = store.subscribe();
    let mut seen = rx.borrow_and_update().clone();
    tokio::spawn(async move {
        while rx.changed().await.is_ok() {
            let next = rx.borrow_and_update().clone();
            if store.handed_over() {
                continue;
            }
            // Before the lifts: a change that makes them panic is not tried
            // again with the next one.
            let before = std::mem::replace(&mut seen, next);
            contain("lifting model exclusions after a plan change", async {
                pool.lift_exclusions_for_plan_changes(&before, &seen);
            })
            .await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_log::TestLog;
    use pill_router_core::ManualClock;
    use pill_router_core::RouterConfig;
    use pill_router_core::routing::{
        HARNESS_MODEL_EXCLUDED, HARNESS_MODEL_REJECTED, LockKind, account_model_key,
    };

    #[tokio::test]
    async fn a_plan_change_lifts_only_that_accounts_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(
            &path,
            "[[accounts]]\nid='a'\nprovider='antigravity'\nplan_tier='g1-pro-tier'\n\
             [[accounts]]\nid='b'\nprovider='antigravity'\nplan_tier='g1-pro-tier'\n",
        )
        .unwrap();
        let store = ConfigStore::load(&path).unwrap();
        let clock: pill_router_core::SharedClock = Arc::new(ManualClock::new(chrono::Utc::now()));
        let pool = Arc::new(ModelPoolRouter::new(clock));
        let hold = chrono::Duration::hours(24);
        for (key, reason) in [
            (account_model_key("a", "m1"), HARNESS_MODEL_EXCLUDED),
            (account_model_key("a", "m2"), HARNESS_MODEL_REJECTED),
            (account_model_key("b", "m1"), HARNESS_MODEL_EXCLUDED),
        ] {
            pool.observe_rejection(&key, LockKind::Hard, Some(hold), None, reason);
        }
        let watch = spawn_plan_change_watch(&store, pool.clone());
        let locked = |key: &str| pool.locks().get(key, pool.now()).is_some();
        // The watcher works through changes in order: wait (bounded) for
        // the lift a change makes, never for a fixed time.
        let lifted = |key: String| {
            let pool = pool.clone();
            async move {
                for _ in 0..500 {
                    if pool.locks().get(&key, pool.now()).is_none() {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                false
            }
        };

        // Renaming `a` leaves every plan alone and lifts nothing; then `b`'s
        // plan changes. Once `b`'s exclusion is gone, the rename (seen
        // before it, or folded into the same change) has been handled, and
        // `a`'s exclusion must still hold.
        store
            .update(|c| {
                c.accounts[0].label = "renamed".into();
                Ok(())
            })
            .unwrap();
        store
            .update(|c| {
                c.accounts[1].plan_tier = "g1-ultra-tier".into();
                Ok(())
            })
            .unwrap();
        assert!(
            lifted(account_model_key("b", "m1")).await,
            "plan change did not lift b's exclusion"
        );
        assert!(
            locked(&account_model_key("a", "m1")),
            "a rename lifted a's exclusion"
        );

        // `a`'s plan changes: its exclusion goes, its short rejection stays.
        store
            .update(|c| {
                c.accounts[0].plan_tier = "g1-ultra-tier".into();
                Ok(())
            })
            .unwrap();
        assert!(
            lifted(account_model_key("a", "m1")).await,
            "plan change did not lift the exclusion"
        );
        assert!(locked(&account_model_key("a", "m2")));
        watch.abort();
    }

    /// The new process of a hot swap lifts them, and the ledger is its own.
    #[tokio::test]
    async fn a_plan_change_after_a_handover_lifts_nothing() {
        let accounts = "[[accounts]]\nid='a'\nprovider='antigravity'\nplan_tier='g1-pro-tier'\n";
        let config = RouterConfig::parse(accounts).unwrap();
        let store = ConfigStore::new(config, None).unwrap();
        let clock: pill_router_core::SharedClock = Arc::new(ManualClock::new(chrono::Utc::now()));
        let pool = Arc::new(ModelPoolRouter::new(clock));
        let key = account_model_key("a", "m1");
        let hold = Some(chrono::Duration::hours(24));
        pool.observe_rejection(&key, LockKind::Hard, hold, None, HARNESS_MODEL_EXCLUDED);
        let watch = spawn_plan_change_watch(&store, pool.clone());
        let set_plan = |plan: &str| {
            let plan = plan.to_string();
            let set = store.update(|c| {
                c.accounts[0].plan_tier = plan;
                Ok(())
            });
            set.unwrap();
        };
        store.set_handed_over(true);
        set_plan("g1-ultra-tier");
        // One thread runs all of this: the watch has its turns here.
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert!(pool.locks().get(&key, pool.now()).is_some());
        // Taken back: the next change is this process's to act on.
        store.set_handed_over(false);
        set_plan("g1-other-tier");
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert!(pool.locks().get(&key, pool.now()).is_none());
        watch.abort();
    }

    #[tokio::test]
    async fn the_watcher_takes_up_a_change_made_before_it_began() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, "[affinity]\nshort_lock_wait_ms = 1000\n").unwrap();
        let store = ConfigStore::load(&path).unwrap();
        std::fs::write(&path, "[affinity]\nshort_lock_wait_ms = 2000\n").unwrap();
        let watch = spawn_config_watcher(store.clone(), Duration::from_secs(3600)).unwrap();
        assert_eq!(store.current().affinity.short_lock_wait_ms, 2000);
        watch.abort();
    }

    #[tokio::test]
    async fn watcher_reloads_valid_and_ignores_invalid_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, "[affinity]\nshort_lock_wait_ms = 1000\n").unwrap();
        let store = ConfigStore::load(&path).unwrap();
        spawn_config_watcher(store.clone(), Duration::from_millis(20));
        tokio::time::sleep(Duration::from_millis(1100)).await;
        std::fs::write(&path, "[affinity]\nshort_lock_wait_ms = 2000\n").unwrap();
        let mut ok = false;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if store.current().affinity.short_lock_wait_ms == 2000 {
                ok = true;
                break;
            }
        }
        assert!(ok, "valid edit not picked up");
        tokio::time::sleep(Duration::from_millis(1100)).await;
        std::fs::write(
            &path,
            "[[accounts]]\nid='x'\nprovider='antigravity'\nhttp_oauth_enabled=true\n",
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(store.current().affinity.short_lock_wait_ms, 2000);
        assert!(store.current().accounts.is_empty());
        let _ = RouterConfig::default();
    }

    /// Wait for `done`, at most 10 s; whether it came.
    async fn within(done: impl Fn() -> bool) -> bool {
        for _ in 0..1000 {
            if done() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn the_watcher_outlives_a_look_that_panics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        let write = |ms: u32| {
            let text = format!("[affinity]\nshort_lock_wait_ms = {ms}\n");
            std::fs::write(&path, text).unwrap();
        };
        write(1000);
        let store = ConfigStore::load(&path).unwrap();
        let watch = spawn_config_watcher(store.clone(), Duration::from_millis(20)).unwrap();
        // Right after the new config is live.
        let log = TestLog::panicking_at("config reloaded");
        for (n, ms) in [(1, 2000), (2, 3000)] {
            write(ms);
            let ended = || log.lines("a config reload ended unexpectedly");
            assert!(within(|| ended().len() == n).await, "{:?}", ended());
            assert_eq!(u64::from(ms), store.current().affinity.short_lock_wait_ms);
        }
        assert_eq!(log.lines("hunter2"), [""; 0]);
        assert!(!watch.is_finished());
        watch.abort();
    }

    #[tokio::test]
    async fn the_plan_watch_outlives_a_change_that_panics_and_does_not_repeat_it() {
        let accounts = "[[accounts]]\nid='a'\nprovider='antigravity'\nplan_tier='g1-pro-tier'\n\
             [[accounts]]\nid='b'\nprovider='antigravity'\nplan_tier='g1-pro-tier'\n";
        let config = RouterConfig::parse(accounts).unwrap();
        let store = ConfigStore::new(config, None).unwrap();
        let clock: pill_router_core::SharedClock = Arc::new(ManualClock::new(chrono::Utc::now()));
        let pool = Arc::new(ModelPoolRouter::new(clock));
        let exclude = |id: &str| {
            let hold = Some(chrono::Duration::hours(24));
            let key = account_model_key(id, "m1");
            pool.observe_rejection(&key, LockKind::Hard, hold, None, HARNESS_MODEL_EXCLUDED);
        };
        let excluded = |id: &str| {
            let key = account_model_key(id, "m1");
            pool.locks().get(&key, pool.now()).is_some()
        };
        let upgrade = |n: usize| {
            let set = store.update(|c| {
                c.accounts[n].plan_tier = "g1-ultra-tier".into();
                Ok(())
            });
            set.unwrap();
        };
        exclude("a");
        exclude("b");
        let watch = spawn_plan_change_watch(&store, pool.clone());
        // Right after the exclusions of an account were lifted.
        let log = TestLog::panicking_at("plan changed");
        let ended = || log.lines("after a plan change ended unexpectedly").len();
        upgrade(0);
        assert!(within(|| ended() == 1).await);
        // Learned after the change: the next one must not lift it.
        exclude("a");
        upgrade(1);
        assert!(within(|| ended() == 2).await);
        assert!(excluded("a"), "the first change was tried again");
        assert!(!excluded("b"));
        assert_eq!(log.lines("hunter2"), [""; 0]);
        assert!(!watch.is_finished());
        watch.abort();
    }

    #[tokio::test]
    async fn a_refused_edit_is_logged_without_the_key_in_it() {
        #[derive(Clone, Default)]
        struct Log(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        for bad in [
            "api_keys = [\"sk-mock-0123456789\", \"open\n",
            "api_keys = \"sk-mock-0123456789\"\n",
        ] {
            std::fs::write(&path, "").unwrap();
            let store = ConfigStore::load(&path).unwrap();
            std::fs::write(&path, format!("[[api_providers]]\nid = \"p\"\n{bad}")).unwrap();
            let log = Log::default();
            let writer = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            // Its first look at the file is made before it returns.
            tracing::subscriber::with_default(subscriber, || {
                spawn_config_watcher(store, Duration::from_secs(3600))
            })
            .unwrap()
            .abort();
            let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
            assert!(text.contains("config reload rejected"), "{text}");
            assert!(text.contains("line 3, column "), "{text}");
            assert!(!text.contains("mock"), "{text}");
        }
    }
}
