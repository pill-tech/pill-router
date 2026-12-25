//! A removed account stays removed.
//!
//! `account_remove` changes the config first and cleans up after, each cleanup
//! under the lock its writers take. So work that ends late looks at the config
//! inside that lock: either it sees the account gone and writes nothing, or the
//! cleanup comes after it. [`unless_removed`] is that look for whatever is
//! written under [`credential_writes`]; [`HomeWork`] is for what a process
//! writes into the account's home, which takes no lock.
//!
//! [`sweep_ownerless_homes`] is for the homes that all of this misses: one that
//! the old process of a hot swap wrote again, or that a crash or a sign-in
//! given up left behind.

use parking_lot::Mutex;
use pill_router_core::config::{AccountConfig, validate_resource_id};
use pill_router_core::layout::DataLayout;
use pill_router_core::{ConfigStore, Database, SubscriptionProvider};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};
use tokio::task::JoinHandle;
use tracing::Instrument;

use crate::credentials::credential_writes;
use crate::harness::{account_home, sanitize_component};
use crate::util::create_private_dir;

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

/// How long nothing may have changed in a home without an account before
/// [`sweep_ownerless_homes`] deletes it. Far longer than the old process of a
/// hot swap may drain or a sign-in may take, so the sweep needs to know of
/// neither.
const OWNERLESS_FOR: Duration = Duration::from_secs(24 * 3600);

/// Delete the homes that belong to no account, neither in the config nor in
/// storage, and in which nothing has changed for [`OWNERLESS_FOR`] at `now`
/// (compared with file times, so the real time). In doubt a home is kept.
///
/// Blocks: on the turn of each such home, and on its delete. Once `stopped`
/// says so, at most the look at one home's files or the delete in progress is
/// finished: a delete is never cut off.
///
/// Turns are per process. During a hot swap, a login that one process starts on
/// such a home while the other looks at its files or deletes it can lose it.
/// That is as long as both take for this home, not just a moment, and it goes
/// both ways: the new process may sweep while the old one drains, and a delete
/// that the old one began before the handover may still run after it. Accepted:
/// the login is done again.
pub fn sweep_ownerless_homes(
    config: &ConfigStore,
    db: &Database,
    data_dir: &Path,
    now: SystemTime,
    stopped: &dyn Fn() -> bool,
) {
    let Some(owned) = owned_homes(config, db, data_dir, stopped) else {
        return;
    };
    for provider in SubscriptionProvider::ALL {
        for name in home_names(data_dir, provider) {
            // Seen without a wait for the account's turn.
            if owned.contains(&name) {
                continue;
            }
            // Another's turn can take long.
            if stopped() {
                return;
            }
            let swept = credential_writes(&name, || {
                if stopped() {
                    return ControlFlow::Break(());
                }
                sweep_home(config, db, data_dir, provider, &name, now, stopped)
            });
            if swept.is_break() {
                return;
            }
        }
    }
}

/// The directory names of all accounts' homes, in lower case: a home is an
/// account's under any provider. `None` ends the pass: it was stopped, they
/// cannot be told, or the homes are another process's by now.
fn owned_homes(
    config: &ConfigStore,
    db: &Database,
    data_dir: &Path,
    stopped: &dyn Fn() -> bool,
) -> Option<HashSet<String>> {
    let over = || stopped() || config.handed_over();
    // First, as a changed config file is taken up below.
    if over() {
        return None;
    }
    let known = config.refresh().map(|changed| {
        if changed {
            // The config watcher finds nothing new now.
            tracing::info!("config reloaded");
        }
        db.list_accounts()
    });
    // Last, as reading storage can wait for the other process of a hot swap.
    if over() {
        return None;
    }
    // Each has a warning of its own, so that neither hides the other.
    let layout = DataLayout::of(data_dir);
    let stored = match known {
        Ok(Ok(stored)) => stored,
        Ok(Err(e)) => {
            if first_warning(&layout.db_path()) {
                tracing::warn!(error = %e, "cannot read the accounts in storage; homes without an account are kept");
            }
            return None;
        }
        Err(e) => {
            if first_warning(&layout.homes) {
                tracing::warn!(error = %e, "cannot load the config; homes without an account are kept");
            }
            return None;
        }
    };
    let cfg = config.current();
    let configured = cfg.accounts.iter().map(|a| a.id.as_str());
    let owned: HashSet<String> = configured
        .chain(stored.iter().map(|a| a.id.as_str()))
        .map(|id| sanitize_component(id).to_ascii_lowercase())
        .collect();
    // Rather the wrong config or storage than a router without accounts.
    (!owned.is_empty()).then_some(owned)
}

/// What may be a home of `provider`, by its name.
fn home_names(data_dir: &Path, provider: SubscriptionProvider) -> Vec<String> {
    let homes = DataLayout::of(data_dir).homes;
    let dir = homes.join(provider.as_str());
    if !is_real_dir(&homes) || !is_real_dir(&dir) {
        return Vec::new();
    }
    match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| validate_resource_id("account", name).is_ok())
            .collect(),
        Err(e) => {
            if first_warning(&dir) {
                tracing::warn!(%provider, error = %e, "cannot list the homes; those without an account are kept");
            }
            Vec::new()
        }
    }
}

/// Delete one home if all that [`sweep_ownerless_homes`] asks for holds now.
/// In the turn of `name`. Break: the pass is over.
fn sweep_home(
    config: &ConfigStore,
    db: &Database,
    data_dir: &Path,
    provider: SubscriptionProvider,
    name: &str,
    now: SystemTime,
    stopped: &dyn Fn() -> bool,
) -> ControlFlow<()> {
    let homes = DataLayout::of(data_dir).homes;
    let home = account_home(data_dir, provider, name);
    if ![&homes, &homes.join(provider.as_str()), &home]
        .into_iter()
        .all(|dir| is_real_dir(dir))
    {
        return ControlFlow::Continue(());
    }
    let old = unchanged_since(&home, now - OWNERLESS_FOR);
    // Something in it that went away meanwhile is a change too.
    if matches!(&old, Ok(false)) || matches!(&old, Err(e) if e.kind() == ErrorKind::NotFound) {
        tracing::debug!(account = %name, %provider, "a home without an account changed lately; kept for now");
        return ControlFlow::Continue(());
    }
    // After the look at the files, which can take long.
    let Some(owned) = owned_homes(config, db, data_dir, stopped) else {
        return ControlFlow::Break(());
    };
    if owned.contains(name) || in_use(data_dir, name) {
        return ControlFlow::Continue(());
    }
    let deleted = old.and_then(|_| match std::fs::remove_dir_all(&home) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        deleted => deleted,
    });
    match deleted {
        Ok(()) => tracing::info!(account = %name, %provider, "deleted a home without an account"),
        Err(e) => {
            if first_warning(&home) {
                tracing::warn!(account = %name, %provider, error = %e, "could not read or delete a home without an account");
            }
        }
    }
    ControlFlow::Continue(())
}

/// A directory, and not a link to one.
fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Whether `dir` and all in it were last changed at `limit` or before. Links
/// are not followed; the first later change ends the look.
fn unchanged_since(dir: &Path, limit: SystemTime) -> std::io::Result<bool> {
    let mut left = vec![dir.to_path_buf()];
    while let Some(path) = left.pop() {
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.modified()? > limit {
            return Ok(false);
        }
        if meta.is_dir() {
            for entry in std::fs::read_dir(&path)? {
                left.push(entry?.path());
            }
        }
    }
    Ok(true)
}

/// Whether this process has not warned about `path` yet: the sweep comes back
/// every hour.
fn first_warning(path: &Path) -> bool {
    static WARNED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
    WARNED.lock().insert(path.to_path_buf())
}

/// Create the home of an account that is only being signed in, in its turn. A
/// leftover used again counts as changed now, so that
/// [`sweep_ownerless_homes`] leaves it to the sign-in.
pub(crate) fn create_new_home(home: &Path, account_id: &str) -> std::io::Result<()> {
    credential_writes(account_id, || {
        create_private_dir(home)?;
        std::fs::File::open(home)?.set_modified(SystemTime::now())
    })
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

    // ------------------------------------------------ homes without an account

    const DAY: Duration = Duration::from_secs(24 * 3600);
    const HOUR: Duration = Duration::from_secs(3600);
    const MUSE: SubscriptionProvider = SubscriptionProvider::Muse;

    /// A data directory of a router with the account `unless-1`, looked at two
    /// days from now: what a test makes is old unless it says otherwise.
    struct Homes {
        dir: tempfile::TempDir,
        config: ConfigStore,
        db: Database,
        now: SystemTime,
        stopped: Box<dyn Fn() -> bool + Sync>,
    }

    impl Homes {
        fn new() -> Homes {
            Homes::with(config())
        }

        fn with(config: ConfigStore) -> Homes {
            Homes {
                dir: tempfile::tempdir().unwrap(),
                config,
                db: Database::open_in_memory().unwrap(),
                now: SystemTime::now() + 2 * DAY,
                stopped: Box::new(|| false),
            }
        }

        fn path(&self, provider: SubscriptionProvider, id: &str) -> PathBuf {
            account_home(self.dir.path(), provider, id)
        }

        /// A home with a file two folders deep.
        fn make(&self, provider: SubscriptionProvider, id: &str) -> PathBuf {
            let home = self.path(provider, id);
            std::fs::create_dir_all(home.join("a/b")).unwrap();
            std::fs::write(home.join("a/b/token"), "t").unwrap();
            home
        }

        fn sweep(&self) {
            let (dir, stopped) = (self.dir.path(), &*self.stopped);
            sweep_ownerless_homes(&self.config, &self.db, dir, self.now, stopped);
        }

        /// The pass keeps `kept`, but not another home that it also sees.
        fn keeps(&self, kept: &Path) {
            let other = self.make(MUSE, "other");
            self.sweep();
            assert!(std::fs::symlink_metadata(kept).is_ok(), "deleted");
            assert!(!other.exists(), "the pass did nothing");
        }

        /// The pass deletes nothing at all.
        fn does_nothing(&self) {
            let home = self.make(MUSE, "other");
            self.sweep();
            assert!(home.join("a/b/token").exists());
        }
    }

    fn set_time(path: &Path, time: SystemTime) {
        let file = std::fs::File::open(path).unwrap();
        file.set_modified(time).unwrap();
    }

    fn account_of(provider: SubscriptionProvider, id: &str, enabled: bool) -> AccountConfig {
        let cfg =
            format!("[[accounts]]\nid = \"{id}\"\nprovider = \"{provider}\"\nenabled = {enabled}");
        RouterConfig::parse(&cfg).unwrap().accounts.remove(0)
    }

    fn add(config: &ConfigStore, account: AccountConfig) {
        let added = config.update(|c| {
            c.accounts.push(account);
            Ok(())
        });
        added.unwrap();
    }

    #[test]
    fn an_old_home_without_an_account_is_deleted() {
        let h = Homes::new();
        let homes = SubscriptionProvider::ALL.map(|p| h.make(p, "gone"));
        let provider_dir = homes[0].parent().unwrap().to_path_buf();
        h.sweep();
        assert!(homes.iter().all(|home| !home.exists()));
        assert!(provider_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn what_a_deleted_home_links_to_stays() {
        let h = Homes::new();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("file"), "x").unwrap();
        // The links decide by their own age, not by that of what they lead to.
        set_time(outside.path(), h.now);
        let home = h.make(MUSE, "gone");
        std::os::unix::fs::symlink(outside.path(), home.join("a/dir")).unwrap();
        let file = outside.path().join("file");
        std::os::unix::fs::symlink(&file, home.join("a/file")).unwrap();
        h.sweep();
        assert!(!home.exists());
        assert_eq!(std::fs::read(file).unwrap(), b"x");
    }

    #[test]
    fn an_accounts_home_is_kept() {
        // Configured and stored.
        let h = Homes::new();
        h.db.upsert_account("unless-1", SubscriptionProvider::Codex, "", "active")
            .unwrap();
        h.keeps(&h.make(SubscriptionProvider::Codex, "unless-1"));

        // Disabled.
        let h = Homes::new();
        add(&h.config, account_of(MUSE, "off", false));
        h.keeps(&h.make(MUSE, "off"));

        // Only in storage.
        let h = Homes::new();
        h.db.upsert_account("stored", MUSE, "", "active").unwrap();
        h.keeps(&h.make(MUSE, "stored"));

        // Only in the config.
        let h = Homes::new();
        assert!(h.db.get_account("unless-1").unwrap().is_none());
        h.keeps(&h.make(SubscriptionProvider::Codex, "unless-1"));

        // The name is that of another provider's account.
        let h = Homes::new();
        h.keeps(&h.make(MUSE, "unless-1"));

        // An id from before ids were all lower case.
        let h = Homes::new();
        h.db.upsert_account("Old-1", MUSE, "", "active").unwrap();
        h.keeps(&h.make(MUSE, "old-1"));
    }

    #[test]
    fn a_home_something_still_works_in_is_kept() {
        let h = Homes::new();
        let home = h.make(MUSE, "gone");
        let work = HomeWork::new(&h.config, &h.db, h.dir.path(), "gone");
        h.keeps(&home);
        drop(work);
    }

    #[test]
    fn a_home_changed_within_a_day_is_kept() {
        let ages = [
            (Some(DAY), false),
            (Some(DAY - Duration::from_secs(1)), true),
            (Some(Duration::ZERO), true),
            // In the future.
            (None, true),
        ];
        // The home itself, a folder and a file deep inside.
        for part in ["", "a", "a/b/token"] {
            for (age, kept) in ages {
                let h = Homes::new();
                let home = h.make(MUSE, "gone");
                let time = age.map_or(h.now + HOUR, |age| h.now - age);
                set_time(&home.join(part), time);
                h.sweep();
                assert_eq!(home.exists(), kept, "`{part}`, {age:?}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_deleted_through_a_link() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("gone");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("file"), "x").unwrap();

        // The home.
        let h = Homes::new();
        let home = h.path(MUSE, "gone");
        std::fs::create_dir_all(home.parent().unwrap()).unwrap();
        symlink(&target, &home).unwrap();
        h.keeps(&home);
        assert!(target.join("file").exists());

        // The provider's directory.
        let h = Homes::new();
        let codex = h.path(SubscriptionProvider::Codex, "gone");
        std::fs::create_dir_all(h.dir.path().join("homes")).unwrap();
        symlink(outside.path(), codex.parent().unwrap()).unwrap();
        h.keeps(&codex);
        assert!(target.join("file").exists());

        // The directory of all homes.
        let h = Homes::new();
        let muse = outside.path().join("muse");
        std::fs::create_dir(&muse).unwrap();
        symlink(outside.path(), h.dir.path().join("homes")).unwrap();
        h.does_nothing();
    }

    #[test]
    fn what_is_no_home_is_kept() {
        let h = Homes::new();
        let muse = h.dir.path().join("homes/muse");
        std::fs::create_dir_all(&muse).unwrap();
        std::fs::write(muse.join("file"), "x").unwrap();
        h.keeps(&muse.join("file"));
        for name in ["Upper", ".hidden", "with space", "_"] {
            std::fs::create_dir(muse.join(name)).unwrap();
            h.keeps(&muse.join(name));
        }
        // Not a provider.
        let unknown = h.dir.path().join("homes/unknown/gone");
        std::fs::create_dir_all(&unknown).unwrap();
        h.keeps(&unknown);
    }

    #[test]
    fn a_config_that_does_not_load_keeps_every_home() {
        let file = tempfile::tempdir().unwrap();
        let path = file.path().join("c.toml");
        let good = "[[accounts]]\nid = \"unless-1\"\nprovider = \"codex\"\n";
        std::fs::write(&path, good).unwrap();
        let h = Homes::with(ConfigStore::load(&path).unwrap());
        std::fs::write(&path, format!("{good}[")).unwrap();
        h.does_nothing();
        std::fs::remove_file(&path).unwrap();
        h.does_nothing();

        // An account the live config does not have yet.
        let more = format!("{good}[[accounts]]\nid = \"new\"\nprovider = \"muse\"\n");
        std::fs::write(&path, more).unwrap();
        let log = logged(|| h.keeps(&h.make(MUSE, "new")));
        assert_eq!(log.matches("config reloaded").count(), 1, "{log}");
    }

    #[test]
    fn a_process_that_handed_over_sweeps_nothing() {
        let h = Homes::new();
        h.config.set_handed_over(true);
        h.does_nothing();
        h.config.set_handed_over(false);
        h.sweep();
        assert!(!h.path(MUSE, "other").exists());
    }

    #[test]
    fn a_router_that_knows_no_account_sweeps_nothing() {
        let h = Homes::new();
        remove(&h.config);
        h.does_nothing();
    }

    /// Runs `meanwhile` while a pass, which has already found that `gone` has
    /// no account, waits for its turn.
    fn while_it_waits(h: &Homes, meanwhile: impl FnOnce()) {
        let [first, .., last] = SubscriptionProvider::ALL;
        let before = h.make(first, "before");
        let home = h.make(last, "gone");
        std::thread::scope(|s| {
            credential_writes("gone", || {
                let pass = s.spawn(|| h.sweep());
                // The pass goes by provider, so it has had its first look.
                let until = std::time::Instant::now() + Duration::from_secs(60);
                while before.exists() {
                    assert!(std::time::Instant::now() < until, "it never swept");
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(!pass.is_finished());
                meanwhile();
            });
        });
        assert!(home.join("a/b/token").exists());
    }

    #[test]
    fn the_sweep_looks_again_in_its_turn() {
        let [.., last] = SubscriptionProvider::ALL;
        let h = Homes::new();
        while_it_waits(&h, || add(&h.config, account_of(last, "gone", true)));

        let h = Homes::new();
        while_it_waits(&h, || {
            h.db.upsert_account("gone", last, "", "pending").unwrap();
        });

        let h = Homes::new();
        while_it_waits(&h, || h.config.set_handed_over(true));

        let h = Homes::new();
        while_it_waits(&h, || set_time(&h.path(last, "gone"), h.now));
    }

    /// A config file with the account `unless-1`.
    struct ConfigFile {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    impl ConfigFile {
        fn new() -> (ConfigFile, Homes) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("c.toml");
            let file = ConfigFile { _dir: dir, path };
            file.write("");
            let homes = Homes::with(ConfigStore::load(&file.path).unwrap());
            (file, homes)
        }

        fn write(&self, more: &str) {
            let one = "[[accounts]]\nid = \"unless-1\"\nprovider = \"codex\"\n";
            std::fs::write(&self.path, format!("{one}{more}")).unwrap();
        }

        /// Adds an account that the live config does not have yet.
        fn add(&self, id: &str) {
            self.write(&format!(
                "[[accounts]]\nid = \"{id}\"\nprovider = \"muse\"\n"
            ));
        }
    }

    fn knows(config: &ConfigStore, id: &str) -> bool {
        config.current().account(id).is_some()
    }

    #[test]
    fn a_sweep_that_is_stopped_already_does_nothing() {
        let (file, mut h) = ConfigFile::new();
        file.add("new");
        h.stopped = Box::new(|| true);
        h.does_nothing();
        assert!(!knows(&h.config, "new"), "it read the config");
        // The next one has a signal of its own.
        h.stopped = Box::new(|| false);
        h.sweep();
        assert!(!h.path(MUSE, "other").exists());
        assert!(knows(&h.config, "new"));
    }

    #[test]
    fn a_stop_after_one_home_keeps_the_others_and_waits_for_no_turn() {
        let [first, .., last] = SubscriptionProvider::ALL;
        let mut h = Homes::new();
        let (before, later) = (h.make(first, "before"), h.make(last, "later"));
        let gone = before.clone();
        h.stopped = Box::new(move || !gone.exists());
        std::thread::scope(|s| {
            credential_writes("later", || {
                let (done, wait) = mpsc::channel();
                let h = &h;
                s.spawn(move || {
                    h.sweep();
                    done.send(())
                });
                let ended = wait.recv_timeout(Duration::from_secs(10));
                ended.expect("it waited for a turn");
            });
        });
        assert!(!before.exists(), "it never swept");
        assert!(later.join("a/b/token").exists());
    }

    #[test]
    fn a_stop_during_the_wait_for_a_turn_keeps_the_home() {
        let mut h = Homes::new();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        h.stopped = Box::new(move || *stopped.borrow());
        while_it_waits(&h, || stop.send(true).unwrap());
    }

    /// Both come once the second look has taken up the changed config file.
    #[test]
    fn a_stop_or_handover_during_the_second_look_keeps_the_home() {
        let (file, mut h) = ConfigFile::new();
        let config = h.config.clone();
        h.stopped = Box::new(move || knows(&config, "new"));
        while_it_waits(&h, || file.add("new"));
        assert!(knows(&h.config, "new"), "no second look");

        let (file, mut h) = ConfigFile::new();
        let config = h.config.clone();
        h.stopped = Box::new(move || {
            if knows(&config, "new") {
                config.set_handed_over(true);
            }
            false
        });
        while_it_waits(&h, || file.add("new"));
        assert!(h.config.handed_over(), "no second look");
    }

    #[test]
    fn a_process_that_handed_over_takes_up_no_changed_config() {
        let (file, h) = ConfigFile::new();
        file.add("new");
        h.config.set_handed_over(true);
        h.does_nothing();
        assert!(!knows(&h.config, "new"));
    }

    #[test]
    fn the_second_look_reads_the_config_file_again() {
        let (file, h) = ConfigFile::new();
        while_it_waits(&h, || {
            file.add("gone");
            assert!(!knows(&h.config, "gone"));
        });
    }

    /// The home has the name that such an id is given on disk.
    #[test]
    fn a_stored_id_that_is_no_directory_name_protects_its_home() {
        let h = Homes::new();
        h.db.upsert_account("a b", MUSE, "", "active").unwrap();
        let home = h.make(MUSE, "a b");
        assert!(home.ends_with("a_b"));
        h.keeps(&home);
    }

    #[test]
    fn a_new_sign_in_waits_for_the_turn_of_its_home() {
        let h = Homes::new();
        let home = h.make(MUSE, "sign-in");
        set_time(&home, SystemTime::now() - 2 * DAY);
        let changed = || std::fs::metadata(&home).unwrap().modified().unwrap();
        let before = changed();
        std::thread::scope(|s| {
            let made = credential_writes("sign-in", || {
                let made = s.spawn(|| create_new_home(&home, "sign-in"));
                // Long enough for one that does not wait.
                std::thread::sleep(Duration::from_millis(250));
                assert_eq!(changed(), before, "it did not wait");
                made
            });
            made.join().unwrap().unwrap();
        });
        assert!(changed() > before);
    }

    #[test]
    fn a_leftover_used_for_a_new_sign_in_counts_as_changed_now() {
        let h = Homes::new();
        let home = h.make(MUSE, "gone");
        set_time(&home, SystemTime::now() - 2 * DAY);
        let began = SystemTime::now() - Duration::from_secs(1);
        create_new_home(&home, "gone").unwrap();
        let changed = std::fs::metadata(&home).unwrap().modified().unwrap();
        assert!(changed >= began);
        assert!(home.join("a/b/token").exists());
    }

    /// A tree whose paths are too long to be read by their full name, which
    /// also holds for root, unlike a mode.
    fn make_unreadable(h: &Homes, home: &Path) {
        let mut tree = h.dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        for n in 0..25 {
            let outer = h.dir.path().join(format!("{n:03}{}", "s".repeat(197)));
            std::fs::create_dir(&outer).unwrap();
            std::fs::rename(&tree, outer.join(tree.file_name().unwrap())).unwrap();
            tree = outer;
        }
        std::fs::create_dir_all(home).unwrap();
        std::fs::rename(&tree, home.join(tree.file_name().unwrap())).unwrap();
    }

    thread_local! {
        /// What this test's thread logged, while it listens.
        static LOGGED: std::cell::RefCell<Option<Vec<u8>>> = const { std::cell::RefCell::new(None) };
    }

    struct ThreadLog;

    impl std::io::Write for ThreadLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            LOGGED.with_borrow_mut(|l| {
                if let Some(l) = l {
                    l.extend_from_slice(bytes);
                }
            });
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// What this thread logs at `info` and above during `run`. One subscriber
    /// for the whole binary: a scoped one can miss lines another test's thread
    /// logged first.
    fn logged(run: impl FnOnce()) -> String {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(|| ThreadLog)
                .finish();
            tracing::subscriber::set_global_default(subscriber).unwrap();
        });
        LOGGED.set(Some(Vec::new()));
        run();
        String::from_utf8(LOGGED.take().unwrap()).unwrap()
    }

    #[test]
    fn a_home_that_cannot_be_read_is_kept_with_one_warning() {
        let h = Homes::new();
        let home = h.path(MUSE, "odd");
        make_unreadable(&h, &home);
        let young = h.make(MUSE, "young");
        set_time(&young, h.now);
        let first = logged(|| h.keeps(&home));
        let warned = first.lines().filter(|l| l.contains("WARN")).count();
        assert_eq!(warned, 1, "{first}");
        for part in ["account=odd", "account=other", "provider=muse"] {
            assert!(first.contains(part), "{part}: {first}");
        }
        assert!(!first.contains("sss"), "names what is inside: {first}");
        assert!(!first.contains("young"), "{first}");
        assert_eq!(logged(|| h.sweep()), "");
        assert!(home.exists());
    }
}
