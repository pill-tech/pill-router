//! Config hot reload (file mtime watch + SIGHUP) and the shutdown signal.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use pill_router_core::ConfigStore;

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

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::RouterConfig;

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
