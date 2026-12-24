//! A removed account stays removed.
//!
//! `account_remove` changes the config first and cleans up after, each cleanup
//! under the lock its writers take. So work that ends late looks at the config
//! inside that lock: either it sees the account gone and writes nothing, or the
//! cleanup comes after it. [`unless_removed`] is that look for whatever is
//! written under [`credential_writes`]; [`HomeWork`] is for what a process
//! writes into the account's home, which takes no lock.

use pill_router_core::config::AccountConfig;
use pill_router_core::{ConfigStore, Database, SubscriptionProvider};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::credentials::credential_writes;
use crate::harness::account_home;

/// Run `write` on the account as it is configured now, in one
/// [`credential_writes`] step with the look at the config. `None`, and nothing
/// is run, once the account has left the config.
///
/// An account that is already gone is seen before the wait for that step: the
/// deletion of its home, which can take long, holds nobody up.
///
/// `write` must not call [`credential_writes`] itself (it is not reentrant).
pub(crate) fn unless_removed<T>(
    config: &ConfigStore,
    account_id: &str,
    write: impl FnOnce(&AccountConfig) -> T,
) -> Option<T> {
    if !configured(config, account_id) {
        return None;
    }
    credential_writes(account_id, || {
        let cfg = config.current();
        cfg.account(account_id).map(write)
    })
}

/// Whether the account is in the config now.
pub(crate) fn configured(config: &ConfigStore, account_id: &str) -> bool {
    config.current().account(account_id).is_some()
}

/// Held while something may write into an account's home without taking turns
/// (a harness, a provider's CLI). However that ends, a home it left behind for
/// an account removed meanwhile is deleted again.
///
/// Declare it before the process, so that the process is ended first.
///
/// Removed means gone from the config and from storage. An account taken out by
/// editing the config file keeps its row, its credential and its home.
#[must_use = "the home is looked at when this is dropped"]
pub struct HomeWork {
    config: ConfigStore,
    db: Database,
    data_dir: PathBuf,
    account_id: String,
}

impl HomeWork {
    pub fn new(config: &ConfigStore, db: &Database, data_dir: &Path, account_id: &str) -> Self {
        Self {
            config: config.clone(),
            db: db.clone(),
            data_dir: data_dir.to_path_buf(),
            account_id: account_id.to_string(),
        }
    }

    fn removed(&self) -> bool {
        !configured(&self.config, &self.account_id)
            && matches!(self.db.get_account(&self.account_id), Ok(None))
    }
}

impl Drop for HomeWork {
    fn drop(&mut self) {
        if !self.removed() {
            return;
        }
        credential_writes(&self.account_id, || {
            if self.removed() {
                delete_homes(&self.data_dir, &self.account_id);
            }
        });
    }
}

/// Delete the account's home, whichever provider it was for.
fn delete_homes(data_dir: &Path, account_id: &str) {
    for p in SubscriptionProvider::ALL {
        let home = account_home(data_dir, p, account_id);
        let mut tries = 0;
        while home.exists()
            && let Err(e) = std::fs::remove_dir_all(&home)
        {
            tries += 1;
            // A process killed just now may still finish its last write.
            if e.kind() == std::io::ErrorKind::DirectoryNotEmpty && tries < 5 {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            tracing::warn!(account = %account_id, error = %e, "could not remove account home");
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::RouterConfig;
    use std::sync::mpsc;

    fn config() -> ConfigStore {
        let cfg = "[[accounts]]\nid = \"unless-1\"\nprovider = \"codex\"";
        ConfigStore::new(RouterConfig::parse(cfg).unwrap(), None).unwrap()
    }

    fn remove(config: &ConfigStore) {
        let gone = config.update(|c| {
            c.accounts.clear();
            Ok(())
        });
        gone.unwrap();
    }

    #[test]
    fn an_account_that_is_gone_waits_for_no_turn() {
        let config = config();
        assert_eq!(unless_removed(&config, "unless-1", |a| a.weight), Some(1));
        remove(&config);
        credential_writes("unless-1", || {
            let (done, wait) = mpsc::channel();
            let look = config.clone();
            std::thread::spawn(move || done.send(unless_removed(&look, "unless-1", |_| ())));
            let answer = wait.recv_timeout(Duration::from_secs(10));
            assert_eq!(answer.expect("it waited for its turn"), None);
        });
    }

    #[test]
    fn an_account_removed_before_its_turn_is_seen_in_it() {
        let config = config();
        let looked = std::thread::scope(|s| {
            credential_writes("unless-1", || {
                let look = s.spawn(|| unless_removed(&config, "unless-1", |_| ()));
                // Long enough for its first look.
                std::thread::sleep(Duration::from_millis(250));
                remove(&config);
                look
            })
            .join()
            .unwrap()
        });
        assert_eq!(looked, None);
    }

    /// Added again before the late work of the first one ended.
    #[test]
    fn a_configured_accounts_home_is_never_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let (config, db) = (config(), Database::open_in_memory().unwrap());
        let home = account_home(dir.path(), SubscriptionProvider::Codex, "unless-1");
        std::fs::create_dir_all(home.join("sub")).unwrap();
        let work = || HomeWork::new(&config, &db, dir.path(), "unless-1");
        drop(work());
        assert!(home.exists(), "configured");
        remove(&config);
        db.upsert_account("unless-1", SubscriptionProvider::Codex, "", "active")
            .unwrap();
        drop(work());
        assert!(home.exists(), "still stored");
        db.delete_account("unless-1").unwrap();
        drop(work());
        assert!(!home.exists());
    }

    /// Added again while the cleanup waits for its turn.
    #[test]
    fn the_cleanup_looks_again_in_its_turn() {
        let dir = tempfile::tempdir().unwrap();
        let (config, db) = (config(), Database::open_in_memory().unwrap());
        let account = config.current().account("unless-1").cloned().unwrap();
        let home = account_home(dir.path(), SubscriptionProvider::Codex, "unless-1");
        std::fs::create_dir_all(&home).unwrap();
        remove(&config);
        std::thread::scope(|s| {
            credential_writes("unless-1", || {
                s.spawn(|| drop(HomeWork::new(&config, &db, dir.path(), "unless-1")));
                // Long enough for its first look.
                std::thread::sleep(Duration::from_millis(250));
                let back = config.update(|c| {
                    c.accounts.push(account);
                    Ok(())
                });
                back.unwrap();
            });
        });
        assert!(home.exists());
    }
}
