//! A removed account stays removed.
//!
//! `account_remove` changes the config first and cleans up after, each cleanup
//! under the lock its writers take. So work that ends late looks at the config
//! inside that lock: either it sees the account gone and writes nothing, or the
//! cleanup comes after it. [`unless_removed`] is that look for whatever is
//! written under [`credential_writes`]; [`HomeWork`] is for what a process
//! writes into the account's home, which takes no lock.

use parking_lot::Mutex;
use pill_router_core::config::AccountConfig;
use pill_router_core::{ConfigStore, Database, SubscriptionProvider};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::Instrument;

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
/// an account removed meanwhile is deleted again, off the async threads: the
/// wait for the account's turn and the delete can both take long.
///
/// Begin it in the step that looked at the config ([`unless_removed`]), so
/// that work turned away there deletes nothing. Declare it before the process,
/// so that the process is ended first. Once a process is where nobody else
/// ends it, use [`HomeWork::after`].
///
/// Until it is all over, no new account gets the id ([`in_use`]).
///
/// Removed means gone from the config and from storage. An account taken out by
/// editing the config file keeps its row, its credential and its home.
#[must_use = "the home is looked at when this is dropped"]
pub struct HomeWork(Option<Home>);

impl HomeWork {
    pub fn new(config: &ConfigStore, db: &Database, data_dir: &Path, account_id: &str) -> Self {
        let mut in_use = IN_USE.lock();
        in_use.entry(key(data_dir, account_id)).or_default().count += 1;
        Self(Some(Home {
            config: config.clone(),
            db: db.clone(),
            data_dir: data_dir.to_path_buf(),
            account_id: account_id.to_string(),
            delete: false,
        }))
    }

    /// This work removed the account, from the config or from storage. After a
    /// hot swap only that has the old process delete the home, by this work or
    /// by any other there until this one is over.
    pub fn removed_account(&self) {
        if let Some(home) = &self.0
            && let Some(works) = IN_USE
                .lock()
                .get_mut(&key(&home.data_dir, &home.account_id))
        {
            works.removed = true;
        }
    }

    /// Drop this, and wait until the home is dealt with.
    pub async fn finish(mut self) {
        if let Some(deleting) = self.0.take().and_then(Home::leave) {
            let _ = deleting.await;
        }
    }

    /// Run `end`, which ends the process, then [`HomeWork::finish`]: on a task
    /// of its own from here on, so both happen even if the caller goes away.
    /// The caller waits for the task.
    pub fn after(self, end: impl Future<Output = ()> + Send + 'static) -> JoinHandle<()> {
        let work = async move {
            end.await;
            self.finish().await;
        };
        tokio::spawn(work.in_current_span())
    }
}

impl Drop for HomeWork {
    fn drop(&mut self) {
        // Not waited for: it runs all the same.
        drop(self.0.take().and_then(Home::leave));
    }
}

type InUse = Mutex<HashMap<(PathBuf, String), Works>>;

/// The [`HomeWork`]s of an account, cleanup included.
#[derive(Default)]
struct Works {
    count: usize,
    /// One of them removed the account ([`HomeWork::removed_account`]).
    removed: bool,
}

/// The accounts with any.
static IN_USE: LazyLock<InUse> = LazyLock::new(InUse::default);

fn key(data_dir: &Path, account_id: &str) -> (PathBuf, String) {
    (data_dir.to_path_buf(), account_id.to_string())
}

/// Whether something still works in the home of `account_id`, and may yet
/// delete it: no id for a new account.
pub(crate) fn in_use(data_dir: &Path, account_id: &str) -> bool {
    IN_USE.lock().contains_key(&key(data_dir, account_id))
}

/// The home behind a [`HomeWork`]. The delete is in its drop, so it is not lost
/// when the runtime, on its way out, takes no more work.
struct Home {
    config: ConfigStore,
    db: Database,
    data_dir: PathBuf,
    account_id: String,
    /// Seen gone when the work ended.
    delete: bool,
}

impl Home {
    fn removed(&self) -> bool {
        // After a hot swap the homes are the new process's: a sign-in there
        // may use this one again before the config or storage says so. Only
        // after a removal by this process is it still its own to delete. A
        // sign-in under the same id in the new one within moments of such a
        // removal can still lose its home: accepted, it is done again.
        if self.config.handed_over() {
            let in_use = IN_USE.lock();
            let works = in_use.get(&key(&self.data_dir, &self.account_id));
            if !works.is_some_and(|w| w.removed) {
                return false;
            }
        }
        if configured(&self.config, &self.account_id) {
            return false;
        }
        match self.db.get_account(&self.account_id) {
            Ok(row) => row.is_none(),
            Err(e) => {
                tracing::warn!(account = %self.account_id, error = %e, "cannot tell whether the account was removed; its home is kept");
                false
            }
        }
    }

    /// The work is over. For an account that stays that is all; else the
    /// delete, on a blocking thread if there is a runtime. An account removed
    /// only after this look has its home deleted by that removal.
    fn leave(mut self) -> Option<JoinHandle<()>> {
        self.delete = self.removed();
        if !self.delete {
            return None;
        }
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(runtime.spawn_blocking(move || drop(self)))
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        if self.delete {
            credential_writes(&self.account_id, || {
                if self.removed() {
                    delete_homes(&self.data_dir, &self.account_id);
                }
            });
        }
        // Only now may a new account get the id.
        let mut in_use = IN_USE.lock();
        if let Entry::Occupied(mut n) = in_use.entry(key(&self.data_dir, &self.account_id)) {
            n.get_mut().count -= 1;
            if n.get().count == 0 {
                n.remove();
            }
        }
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

    /// A sign-in in the new process may use the home again already, but for a
    /// removal asked of this one nobody else deletes it.
    #[test]
    fn a_process_that_handed_over_deletes_a_home_only_for_its_own_removal() {
        let dir = tempfile::tempdir().unwrap();
        let (config, db) = (config(), Database::open_in_memory().unwrap());
        let home = account_home(dir.path(), SubscriptionProvider::Codex, "unless-1");
        std::fs::create_dir_all(&home).unwrap();
        config.set_handed_over(true);
        remove(&config);
        drop(HomeWork::new(&config, &db, dir.path(), "unless-1"));
        assert!(home.exists());
        // Work that outlives the removal may have written the home again.
        let late = HomeWork::new(&config, &db, dir.path(), "unless-1");
        let removal = HomeWork::new(&config, &db, dir.path(), "unless-1");
        removal.removed_account();
        drop(removal);
        assert!(!home.exists());
        std::fs::create_dir_all(&home).unwrap();
        drop(late);
        assert!(!home.exists());
        // Over: the next work is late work again.
        std::fs::create_dir_all(&home).unwrap();
        drop(HomeWork::new(&config, &db, dir.path(), "unless-1"));
        assert!(home.exists());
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

    /// Work on `unless-1`, removed, with its home still there.
    fn late_work(dir: &Path) -> (HomeWork, PathBuf) {
        let (config, db) = (config(), Database::open_in_memory().unwrap());
        let home = account_home(dir, SubscriptionProvider::Codex, "unless-1");
        std::fs::create_dir_all(&home).unwrap();
        let work = HomeWork::new(&config, &db, dir, "unless-1");
        remove(&config);
        (work, home)
    }

    #[tokio::test]
    async fn the_cleanup_holds_up_no_async_thread_and_keeps_the_id() {
        let dir = tempfile::tempdir().unwrap();
        let (work, home) = late_work(dir.path());
        let used = || in_use(dir.path(), "unless-1");
        let dropped = credential_writes("unless-1", || {
            // On another thread, which would wait for its turn here.
            let runtime = tokio::runtime::Handle::current();
            let (done, wait) = mpsc::channel();
            std::thread::spawn(move || {
                let _here = runtime.enter();
                drop(work);
                done.send(())
            });
            let dropped = wait.recv_timeout(Duration::from_secs(10));
            // Long enough for the cleanup to get as far as its turn.
            std::thread::sleep(Duration::from_millis(250));
            assert!(home.exists() && used());
            dropped
        });
        dropped.expect("it waited for its turn");
        while used() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!home.exists(), "the id is free before the home is gone");
    }

    #[tokio::test]
    async fn finishing_waits_for_the_delete() {
        let dir = tempfile::tempdir().unwrap();
        let (work, home) = late_work(dir.path());
        work.finish().await;
        assert!(!home.exists());
        assert!(!in_use(dir.path(), "unless-1"));
    }

    /// A runtime that takes no more work: the router is on its way out.
    #[test]
    fn a_runtime_on_its_way_out_loses_no_delete() {
        let dir = tempfile::tempdir().unwrap();
        let (work, home) = late_work(dir.path());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let handle = runtime.handle().clone();
        runtime.shutdown_background();
        let _here = handle.enter();
        drop(work);
        assert!(!home.exists());
    }
}
