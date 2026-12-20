//! Config hot reload (file mtime watch + SIGHUP) and the shutdown signal.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use pill_router_core::ConfigStore;
use pill_router_core::routing::ModelPoolRouter;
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

fn mtime(path: &PathBuf) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Reload the config when the file changes (polled) or on SIGHUP. Invalid
/// edits are logged and ignored; the previous config stays live.
pub fn spawn_config_watcher(store: ConfigStore, poll: Duration) {
    let Some(path) = store.path().map(|p| p.to_path_buf()) else {
        return;
    };
    tokio::spawn(async move {
        let mut last = mtime(&path);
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
            let now = mtime(&path);
            if forced || now != last {
                last = now;
                match store.reload() {
                    Ok(_) => tracing::info!("config reloaded"),
                    Err(e) => {
                        tracing::warn!(error = %e, "config reload rejected; keeping previous config")
                    }
                }
            }
        }
    });
}

/// Lift an account's learned model exclusions whenever its plan tier
/// changes in the live config (a poll learned a new plan, or an operator
/// edited it): a new plan may include what the old one refused. See
/// [`ModelPoolRouter::lift_exclusions_for_plan_changes`]. Ends with the
/// store.
pub fn spawn_plan_change_watch(store: &ConfigStore, pool: Arc<ModelPoolRouter>) -> JoinHandle<()> {
    let mut rx = store.subscribe();
    let mut seen = rx.borrow_and_update().clone();
    tokio::spawn(async move {
        while rx.changed().await.is_ok() {
            let next = rx.borrow_and_update().clone();
            pool.lift_exclusions_for_plan_changes(&seen, &next);
            seen = next;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
