//! Single-writer SQLite (WAL) storage guarded by an exclusive data-dir lockfile.

mod exit;
mod health;
mod lockfile;
mod login;
mod migrations;
mod repo;
mod study;

pub use lockfile::{DataDirLock, LOCK_FILE};
pub use repo::*;
pub use study::*;

use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::CoreResult;

pub const DB_FILE: &str = "pill-router.db";

/// How long a statement waits for another writer (the other process during a
/// hot swap) before it fails.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Shared handle to the single SQLite connection. All writes are serialized
/// through one connection owned by the one process holding the lockfile.
#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
    path: Option<PathBuf>,
    lock: Option<Arc<HeldLock>>,
    /// Bumped by every write that changes the stored grant set or a
    /// redemption ([`Database::grants_revision`]), shared by every clone.
    grants_rev: Arc<AtomicU64>,
    /// What bounds the last writes of a stopping process.
    exit: Arc<exit::Exit>,
}

/// The data-dir lock a writable [`Database`] holds. A hot-swap upgrade lets
/// it go (the connection stays open for in-flight writes) so the new
/// process can take it, and takes it back if the new process fails.
struct HeldLock {
    data_dir: PathBuf,
    lock: Mutex<Option<DataDirLock>>,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("path", &self.path)
            .finish()
    }
}

impl Database {
    /// Open `<data_dir>/private/pill-router.db` (mode `0600`), acquiring the
    /// exclusive lockfile first. A second process (or a second open in this
    /// process) fails cleanly with [`crate::CoreError::AlreadyRunning`] instead
    /// of splitting the brain. Legacy `<data_dir>/pill-router.db` files are
    /// moved into `private/` (see [`crate::layout`]).
    pub fn open(data_dir: &Path) -> CoreResult<Self> {
        crate::layout::create_private_dir(data_dir)?;
        let lock = DataDirLock::acquire(data_dir)?;
        let layout = crate::layout::DataLayout::prepare(data_dir)?;
        let path = layout.db_path();
        let conn = Connection::open(&path)?;
        crate::layout::set_mode(&path, 0o600)?;
        let lock = HeldLock {
            data_dir: data_dir.to_path_buf(),
            lock: Mutex::new(Some(lock)),
        };
        Self::init(conn, Some(path), Some(Arc::new(lock)))
    }

    /// Release the data-dir lock while keeping the connection open (a
    /// hot-swap upgrade hands the lock to the new process; in-flight
    /// requests still write through this handle, which SQLite WAL and the
    /// busy timeout allow). A no-op without a lock or when already released.
    pub fn release_lock(&self) {
        if let Some(held) = &self.lock {
            drop(held.lock.lock().take());
        }
    }

    /// Take the data-dir lock back after [`Self::release_lock`] (a failed
    /// upgrade). Fails with [`crate::CoreError::AlreadyRunning`] while
    /// another process holds it. A no-op when held or lock-less.
    pub fn reacquire_lock(&self) -> CoreResult<()> {
        let Some(held) = &self.lock else {
            return Ok(());
        };
        let mut slot = held.lock.lock();
        if slot.is_none() {
            *slot = Some(DataDirLock::acquire(&held.data_dir)?);
        }
        Ok(())
    }

    /// Whether this handle holds the data-dir lock now.
    pub fn holds_lock(&self) -> bool {
        self.lock.as_ref().is_some_and(|h| h.lock.lock().is_some())
    }

    /// Run `f` only while this handle owns the data directory; `None` when
    /// the lock was given up ([`Self::release_lock`]). The lock cannot be
    /// released while `f` runs, so what `f` writes is stored before another
    /// process can open the directory, or not at all. For state the new
    /// process of a hot swap owns from then on. A handle that never had a
    /// lock always counts as the owner: an in-memory database, and one from
    /// [`Self::open_read_only`], where SQLite refuses the write itself. `f`
    /// must not release or take back the lock, and this must not be called
    /// from inside [`Self::with`] or a transaction.
    pub fn while_owner<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        match &self.lock {
            None => Some(f()),
            Some(held) => {
                let slot = held.lock.lock();
                slot.is_some().then(f)
            }
        }
    }

    /// Schema migrations this binary knows that the database in `data_dir`
    /// has not applied, read without the lock beside a running router.
    /// Empty when there is no database yet (a first start creates it).
    pub fn pending_migrations(data_dir: &Path) -> CoreResult<Vec<i64>> {
        let Some(db) = Self::open_read_only(data_dir)? else {
            return Ok(Vec::new());
        };
        let applied: std::collections::BTreeSet<i64> = db.with(|c| {
            let mut st = c.prepare("SELECT version FROM schema_migrations")?;
            let rows = st.query_map([], |r| r.get::<_, i64>(0))?;
            rows.collect()
        })?;
        Ok(migrations::versions()
            .filter(|v| !applied.contains(v))
            .collect())
    }

    /// Open an existing database for reading only, beside a router that may
    /// be running: no lockfile, no migrations, and writes refused
    /// (`query_only`). `None` when there is no database yet; a path that
    /// cannot be looked at (for example, permission denied) is an error, not
    /// a missing database. Reads may fail on a database older than the table
    /// asked for.
    pub fn open_read_only(data_dir: &Path) -> CoreResult<Option<Self>> {
        let layout = crate::layout::DataLayout::of(data_dir);
        let mut found = None;
        // Pre-layout location second; moved into `private/` on next start.
        for candidate in [layout.db_path(), data_dir.join(DB_FILE)] {
            match std::fs::metadata(&candidate) {
                Ok(m) if m.is_file() => {
                    found = Some(candidate);
                    break;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        let Some(path) = found else {
            return Ok(None);
        };
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch("PRAGMA query_only=ON;")?;
        Ok(Some(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: Some(path),
            lock: None,
            grants_rev: Arc::default(),
            exit: Arc::default(),
        }))
    }

    /// In-memory database for tests (no lockfile).
    pub fn open_in_memory() -> CoreResult<Self> {
        Self::init(Connection::open_in_memory()?, None, None)
    }

    fn init(
        conn: Connection,
        path: Option<PathBuf>,
        lock: Option<Arc<HeldLock>>,
    ) -> CoreResult<Self> {
        conn.busy_timeout(BUSY_TIMEOUT)?;
        if path.is_some() {
            let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
            debug_assert_eq!(mode.to_ascii_lowercase(), "wal");
        }
        conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")?;
        migrations::migrate(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path,
            lock,
            grants_rev: Arc::default(),
            exit: Arc::default(),
        })
    }

    /// A counter of this process's writes to the stored grants and
    /// redemptions: a grant set that changed (a poll's save, an account's
    /// removal) or a redemption that moved on. Readers that keep something
    /// planned from grants compare it to know it is stale.
    pub fn grants_revision(&self) -> u64 {
        self.grants_rev.load(Ordering::SeqCst)
    }

    fn bump_grants_revision(&self) {
        self.grants_rev.fetch_add(1, Ordering::SeqCst);
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn journal_mode(&self) -> CoreResult<String> {
        let c = self.conn.lock();
        Ok(c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?)
    }

    /// Run `f` with exclusive access to the connection.
    pub fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> CoreResult<T> {
        let c = self.conn.lock();
        Ok(f(&c)?)
    }

    /// Run `f` inside a transaction.
    pub fn tx<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<T>,
    ) -> CoreResult<T> {
        let mut c = self.conn.lock();
        let tx = c.transaction()?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// [`Self::tx`] that takes the write lock up front (`BEGIN IMMEDIATE`),
    /// for a transaction that reads, then writes what it read. A deferred
    /// one fails at once (`SQLITE_BUSY`, past the busy timeout) when another
    /// writer, e.g. the other process during a hot-swap handover, commits
    /// between its read and its write; this one waits its turn instead.
    pub fn tx_immediate<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<T>,
    ) -> CoreResult<T> {
        let mut c = self.conn.lock();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    pub fn schema_version(&self) -> CoreResult<i64> {
        self.with(|c| {
            c.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::CoreError;

    #[test]
    fn wal_mode_and_migrations() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        assert_eq!(db.journal_mode().unwrap().to_ascii_lowercase(), "wal");
        assert!(db.schema_version().unwrap() >= 6);
        let db_path = dir.path().join("private").join(DB_FILE);
        assert_eq!(db.path(), Some(db_path.as_path()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let tables: Vec<String> = db
            .with(|c| {
                let mut st =
                    c.prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")?;
                let rows = st.query_map([], |r| r.get(0))?;
                rows.collect()
            })
            .unwrap();
        for t in [
            "accounts",
            "api_providers",
            "api_provider_keys",
            "model_routes",
            "quota_buckets",
            "banked_grants",
            "usage_rollups",
            "thought_signatures",
            "redemptions",
            "api_keys",
            "mcp_tokens",
            "portal_auth",
            "reset_policies",
            "error_events",
            "session_affinity",
            "discovered_models",
            "account_routing_priorities",
            "activity_events",
            "quota_history",
            "lease_ledger",
            "account_health",
        ] {
            assert!(tables.iter().any(|x| x == t), "missing table {t}");
        }
    }

    #[test]
    fn read_only_open_reads_beside_a_running_writer_and_refuses_writes() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Database::open_read_only(dir.path()).unwrap().is_none());

        let db = Database::open(dir.path()).unwrap();
        let at = chrono::Utc::now();
        db.upsert_discovered_models(&[crate::catalog::DiscoveredModel {
            source_kind: crate::catalog::DiscoveredSourceKind::Subscription,
            source_id: "ag-1".into(),
            origin: Default::default(),
            model_id: "gemini-pro".into(),
            display_name: None,
            image_generation: false,
            efforts: Vec::new(),
            default_effort: None,
            speeds: Vec::new(),
            default_speed: None,
            context_window: None,
            first_seen_at: at,
            last_seen_at: at,
        }])
        .unwrap();

        // The writer still holds the lockfile.
        let ro = Database::open_read_only(dir.path()).unwrap().unwrap();
        let rows = ro.list_discovered_models().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].model_id, "gemini-pro");
        assert!(ro.upsert_discovered_models(&rows).is_err());
        assert!(
            ro.with(|c| c.execute("DELETE FROM discovered_models", []))
                .is_err()
        );
        drop(ro);
        assert_eq!(db.list_discovered_models().unwrap().len(), 1);
    }

    /// An unreadable data dir is an error, never "no database yet".
    #[cfg(unix)]
    #[test]
    fn read_only_open_reports_an_unreadable_data_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        drop(Database::open(dir.path()).unwrap());
        let private = dir.path().join("private");
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root (or a process with CAP_DAC_OVERRIDE) ignores the mode: nothing
        // to test there.
        let ignores_modes = std::fs::read_dir(&private).is_ok();
        let res = Database::open_read_only(dir.path());
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        if ignores_modes {
            eprintln!("skipped: running with permission overrides (root)");
            return;
        }
        match res {
            Err(CoreError::Io(e)) => {
                assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}")
            }
            Err(other) => panic!("expected an I/O error, got {other:?}"),
            Ok(db) => panic!("expected an error, got {:?}", db.map(|d| d.path)),
        }
        // Readable again: opens.
        assert!(Database::open_read_only(dir.path()).unwrap().is_some());
    }

    /// A directory where the `private/` database belongs is not a
    /// database: the read-only open falls through to the legacy root one,
    /// or finds none.
    #[test]
    fn read_only_open_skips_a_directory_at_the_private_db_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("private").join(DB_FILE)).unwrap();
        assert!(Database::open_read_only(dir.path()).unwrap().is_none());

        let legacy = dir.path().join(DB_FILE);
        drop(Database::init(Connection::open(&legacy).unwrap(), None, None).unwrap());
        let ro = Database::open_read_only(dir.path()).unwrap().unwrap();
        assert_eq!(ro.path(), Some(legacy.as_path()));
        assert!(ro.list_discovered_models().unwrap().is_empty());
    }

    #[test]
    fn second_instance_is_refused_then_allowed_after_release() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        match Database::open(dir.path()) {
            Err(CoreError::AlreadyRunning(p)) => assert!(p.contains("pill-router.lock")),
            other => panic!("expected AlreadyRunning, got {other:?}"),
        }
        drop(db);
        let reopened = Database::open(dir.path()).unwrap();
        assert!(reopened.schema_version().unwrap() >= 1);
    }

    #[test]
    fn v3_database_migrates_to_v4_keeping_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v3.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
            )
            .unwrap();
            // Apply v1..v3 by hand, as an older build would have.
            migrations::migrate_to(&conn, 3).unwrap();
            conn.execute(
                "INSERT INTO session_affinity(model, session_hash, target, last_used_at) VALUES ('m','h','acct:a','2026-12-01T00:00:00.000000Z')",
                [],
            )
            .unwrap();
            let v: i64 = conn
                .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(v, 3);
        }
        let db = Database::init(Connection::open(&path).unwrap(), None, None).unwrap();
        assert_eq!(db.schema_version().unwrap(), 13);
        assert!(db.list_discovered_models().unwrap().is_empty());
        let kept: i64 = db
            .with(|c| c.query_row("SELECT COUNT(*) FROM session_affinity", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(kept, 1);
    }

    #[test]
    fn v4_rows_survive_v5_as_poll_rows_and_read_without_efforts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v4.db");
        {
            let conn = Connection::open(&path).unwrap();
            migrations::migrate_to(&conn, 4).unwrap();
            conn.execute(
                "INSERT INTO discovered_models(source_kind, source_id, model_id, display_name, image_generation, first_seen_at, last_seen_at)
                 VALUES ('subscription','cx-1','gpt-9',NULL,0,'2026-12-01T00:00:00.000000Z','2026-12-01T00:00:00.000000Z')",
                [],
            )
            .unwrap();
        }
        let db = Database::init(Connection::open(&path).unwrap(), None, None).unwrap();
        assert_eq!(db.schema_version().unwrap(), 13);
        let rows = db.list_discovered_models().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].model_id, "gpt-9");
        assert_eq!(
            rows[0].origin,
            crate::catalog::DiscoveredOrigin::Poll,
            "rows from before v5 came from polls"
        );
        assert!(rows[0].efforts.is_empty());
        assert_eq!(rows[0].default_effort, None);
        // Malformed effort JSON degrades to none instead of hiding the row.
        db.with(|c| {
            c.execute(
                "UPDATE discovered_models SET efforts_json='not json', default_effort='High'",
                [],
            )
        })
        .unwrap();
        let rows = db.list_discovered_models().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].efforts.is_empty());
        assert_eq!(rows[0].default_effort.as_deref(), Some("high"));
    }

    #[test]
    fn v5_database_migrates_to_v6_keeping_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v5.db");
        {
            let conn = Connection::open(&path).unwrap();
            migrations::migrate_to(&conn, 5).unwrap();
            conn.execute(
                "INSERT INTO session_affinity(model, session_hash, target, last_used_at) VALUES ('m','h','acct:a','2026-12-01T00:00:00.000000Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO discovered_models(source_kind, source_id, origin, model_id, display_name, image_generation, first_seen_at, last_seen_at)
                 VALUES ('subscription','cx-1','poll','gpt-9',NULL,0,'2026-12-01T00:00:00.000000Z','2026-12-01T00:00:00.000000Z')",
                [],
            )
            .unwrap();
            let missing: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('account_routing_priorities','activity_events')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(missing, 0);
        }
        let db = Database::init(Connection::open(&path).unwrap(), None, None).unwrap();
        assert_eq!(db.schema_version().unwrap(), 13);
        let kept: i64 = db
            .with(|c| c.query_row("SELECT COUNT(*) FROM session_affinity", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(kept, 1);
        assert_eq!(db.list_discovered_models().unwrap().len(), 1);
        assert!(db.list_account_routing_priorities().unwrap().is_empty());
        let indexes: Vec<String> = db
            .with(|c| {
                let mut st = c.prepare(
                    "SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='activity_events' ORDER BY name",
                )?;
                let rows = st.query_map([], |r| r.get(0))?;
                rows.collect()
            })
            .unwrap();
        for want in [
            "idx_activity_events_account_ts",
            "idx_activity_events_kind_ts",
            "idx_activity_events_ts",
        ] {
            assert!(indexes.iter().any(|i| i == want), "missing index {want}");
        }
    }

    #[test]
    fn v8_database_migrates_to_v9_keeping_its_error_rows() {
        use crate::caller::ClientFamily;
        use crate::routing::SessionKeySource;
        use crate::usage::{ErrorEvent, ErrorProvenance};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v8.db");
        {
            let conn = Connection::open(&path).unwrap();
            migrations::migrate_to(&conn, 8).unwrap();
            for (i, kind) in ["no_capacity", "empty_completion"].iter().enumerate() {
                conn.execute(
                    "INSERT INTO error_events(ts, provenance, model, target, status, kind, message) VALUES (?1,'local','m-1',NULL,503,?2,'old')",
                    rusqlite::params![format!("2026-12-01T0{i}:00:00+00:00"), kind],
                )
                .unwrap();
            }
            let has_client: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('error_events') WHERE name = 'client'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(has_client, 0);
        }
        let db = Database::init(Connection::open(&path).unwrap(), None, None).unwrap();
        assert_eq!(db.schema_version().unwrap(), 13);
        // Old rows stay readable, with no caller.
        let old = db.recent_errors(10).unwrap();
        assert_eq!(old.len(), 2);
        assert!(
            old.iter()
                .all(|e| e.client.is_none() && e.session_source.is_none())
        );
        assert_eq!(old[0].kind, "empty_completion");
        assert_eq!(old[1].message, "old");
        // New rows carry it.
        db.record_error(&ErrorEvent {
            ts: chrono::Utc::now(),
            provenance: ErrorProvenance::Local,
            model: Some("m-1".into()),
            target: None,
            status: Some(503),
            kind: "no_capacity".into(),
            message: "new".into(),
            client: Some(ClientFamily::CodexCli),
            session_source: Some(SessionKeySource::Body),
        })
        .unwrap();
        let newest = &db.recent_errors(1).unwrap()[0];
        assert_eq!(newest.client, Some(ClientFamily::CodexCli));
        assert_eq!(newest.session_source, Some(SessionKeySource::Body));
        // Reopening applies nothing twice.
        drop(db);
        let db = Database::init(Connection::open(&path).unwrap(), None, None).unwrap();
        assert_eq!(db.schema_version().unwrap(), 13);
        assert_eq!(db.recent_errors(10).unwrap().len(), 3);
    }

    #[test]
    fn v9_database_migrates_to_v10_normalizing_quota_kinds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v9.db");
        {
            let conn = Connection::open(&path).unwrap();
            migrations::migrate_to(&conn, 9).unwrap();
            for (i, kind) in [
                "quotaexhausted",
                "quota_exhausted",
                "quotaexhausted",
                "transient",
                "credit_exhausted",
            ]
            .iter()
            .enumerate()
            {
                conn.execute(
                    "INSERT INTO error_events(ts, provenance, model, target, status, kind, message, client, session_source) VALUES (?1,'upstream','m-1','acct:a',429,?2,'old','codex-cli','header')",
                    rusqlite::params![format!("2026-12-01T0{i}:00:00+00:00"), kind],
                )
                .unwrap();
            }
        }
        let db = Database::init(Connection::open(&path).unwrap(), None, None).unwrap();
        assert_eq!(db.schema_version().unwrap(), 13);
        // Oldest first: every row kept, only the Debug spelling rewritten.
        let mut rows = db.recent_errors(10).unwrap();
        rows.reverse();
        let kinds: Vec<&str> = rows.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "quota_exhausted",
                "quota_exhausted",
                "quota_exhausted",
                "transient",
                "credit_exhausted",
            ]
        );
        // The rest of each row is untouched.
        assert!(rows.iter().all(|e| e.message == "old"
            && e.status == Some(429)
            && e.target.as_deref() == Some("acct:a")
            && e.client.is_some()
            && e.session_source.is_some()));
        // Reopening applies nothing twice.
        drop(db);
        let db = Database::init(Connection::open(&path).unwrap(), None, None).unwrap();
        assert_eq!(db.schema_version().unwrap(), 13);
        assert_eq!(db.recent_errors(10).unwrap().len(), 5);
    }

    #[test]
    fn v10_database_migrates_to_v11_with_unknown_speeds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v10.db");
        {
            let conn = Connection::open(&path).unwrap();
            migrations::migrate_to(&conn, 10).unwrap();
            conn.execute(
                "INSERT INTO discovered_models(source_kind, source_id, origin, model_id, display_name, image_generation, first_seen_at, last_seen_at, efforts_json, default_effort) VALUES ('subscription','cx-1','poll','gpt-9',NULL,0,'2026-12-01T00:00:00.000000Z','2026-12-01T00:00:00.000000Z','[\"low\",\"high\"]','high')",
                [],
            )
            .unwrap();
        }
        let db = Database::init(Connection::open(&path).unwrap(), None, None).unwrap();
        assert_eq!(db.schema_version().unwrap(), 13);
        let rows = db.list_discovered_models().unwrap();
        assert_eq!(rows.len(), 1);
        // The old row keeps its efforts; its speeds read as unknown.
        assert_eq!(rows[0].efforts, vec!["low", "high"]);
        assert!(rows[0].speeds.is_empty());
        assert_eq!(rows[0].default_speed, None);
        // Speed data round-trips; unreadable speed data reads as none.
        let mut row = rows[0].clone();
        row.speeds = vec![
            crate::catalog::SpeedTier::new("standard", "default"),
            crate::catalog::SpeedTier::new("fast", "priority"),
        ];
        row.default_speed = Some("fast".into());
        db.upsert_discovered_models(std::slice::from_ref(&row))
            .unwrap();
        assert_eq!(db.list_discovered_models().unwrap(), vec![row.clone()]);
        db.with(|c| {
            c.execute_batch(
                "UPDATE discovered_models SET speeds_json='not json', default_speed='Fast'",
            )
        })
        .unwrap();
        let got = db.list_discovered_models().unwrap();
        assert!(got[0].speeds.is_empty());
        assert_eq!(got[0].default_speed, None, "no default without speeds");
    }

    #[test]
    fn v11_database_migrates_to_v12_keeping_the_portal_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v11.db");
        {
            let conn = Connection::open(&path).unwrap();
            migrations::migrate_to(&conn, 11).unwrap();
            conn.execute_batch(
                "INSERT INTO portal_auth(id, password_hash, session_secret_ct, session_epoch, updated_at)
                     VALUES (1, 'h', x'0102', 7, '2026-12-01T00:00:00+00:00');
                 INSERT INTO session_affinity(model, session_hash, target, last_used_at)
                     VALUES ('m','h','acct:a','2026-12-01T00:00:00.000000Z');",
            )
            .unwrap();
        }
        let db = Database::init(Connection::open(&path).unwrap(), None, None).unwrap();
        assert_eq!(db.schema_version().unwrap(), 13);
        assert_eq!(db.portal_password_hash().unwrap().as_deref(), Some("h"));
        let state = db.portal_session_state().unwrap();
        assert_eq!((state.epoch, state.signed_out_rev), (7, 0));
        assert!(db.portal_signed_out().unwrap().0.is_empty());
        let kept: (Vec<u8>, i64) = db
            .with(|c| {
                c.query_row(
                    "SELECT session_secret_ct, (SELECT COUNT(*) FROM session_affinity) FROM portal_auth",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
            })
            .unwrap();
        assert_eq!(kept, (vec![1, 2], 1));
        // Reopening applies nothing twice and keeps what was recorded.
        let now = chrono::Utc::now();
        db.sign_out_portal_session("s", now + chrono::Duration::hours(1), now)
            .unwrap();
        drop(db);
        let db = Database::init(Connection::open(&path).unwrap(), None, None).unwrap();
        assert_eq!(db.schema_version().unwrap(), 13);
        assert_eq!(db.portal_signed_out().unwrap().0.len(), 1);
    }

    /// A new database and an upgraded one find old signatures by their age.
    #[test]
    fn v13_prunes_signatures_through_an_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v12.db");
        {
            let conn = Connection::open(&path).unwrap();
            migrations::migrate_to(&conn, 12).unwrap();
            conn.execute_batch(
                "INSERT INTO thought_signatures(family, sig_key, signature, created_at) VALUES
                     ('claude', 'old', 's', '2026-12-01T00:00:00+00:00'),
                     ('claude', 'new', 's', '2026-12-31T00:00:00+00:00');",
            )
            .unwrap();
        }
        let upgraded = Database::init(Connection::open(&path).unwrap(), None, None).unwrap();
        for db in [&upgraded, &Database::open_in_memory().unwrap()] {
            assert_eq!(db.schema_version().unwrap(), 13);
            let plan: Vec<String> = db
                .with(|c| {
                    let sql = format!("EXPLAIN QUERY PLAN {}", repo::PRUNE_SIGNATURES);
                    let mut st = c.prepare(&sql)?;
                    let rows = st.query_map(["2026-12-15"], |r| r.get(3))?;
                    rows.collect()
                })
                .unwrap();
            assert_eq!(plan.len(), 1, "{plan:?}");
            assert!(
                plan[0].starts_with("SEARCH")
                    && plan[0].contains("idx_thought_signatures_created (created_at<?)"),
                "{plan:?}"
            );
        }
        let cutoff = "2026-12-15T00:00:00Z".parse().unwrap();
        assert_eq!(upgraded.prune_signatures(cutoff).unwrap(), 1);
        assert_eq!(upgraded.prune_signatures(cutoff).unwrap(), 0);
    }

    #[test]
    fn reopen_is_idempotent_for_migrations() {
        let dir = tempfile::tempdir().unwrap();
        let v1 = Database::open(dir.path())
            .unwrap()
            .schema_version()
            .unwrap();
        let v2 = Database::open(dir.path())
            .unwrap()
            .schema_version()
            .unwrap();
        assert_eq!(v1, v2);
    }

    /// A hot-swap handover: the lock goes to another process while this
    /// handle keeps writing, and comes back once that process lets go.
    #[test]
    fn the_lock_is_released_and_reacquired_while_the_connection_stays_open() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        assert!(db.holds_lock());
        assert!(matches!(
            DataDirLock::acquire(dir.path()),
            Err(CoreError::AlreadyRunning(_))
        ));
        db.release_lock();
        db.release_lock();
        assert!(!db.holds_lock());
        // The new process takes the lock and opens the database too.
        let next = Database::open(dir.path()).unwrap();
        assert!(next.holds_lock());
        // Both handles write (WAL + busy timeout).
        db.with(|c| c.execute_batch("CREATE TABLE handover_probe (v INTEGER)"))
            .unwrap();
        next.with(|c| c.execute("INSERT INTO handover_probe VALUES (1)", []))
            .unwrap();
        db.with(|c| c.execute("INSERT INTO handover_probe VALUES (2)", []))
            .unwrap();
        // Taking it back fails while the new process holds it.
        assert!(matches!(
            db.reacquire_lock(),
            Err(CoreError::AlreadyRunning(_))
        ));
        assert!(!db.holds_lock());
        drop(next);
        db.reacquire_lock().unwrap();
        db.reacquire_lock().unwrap();
        assert!(db.holds_lock());
        assert!(matches!(
            Database::open(dir.path()),
            Err(CoreError::AlreadyRunning(_))
        ));
        let n: i64 = db
            .with(|c| c.query_row("SELECT COUNT(*) FROM handover_probe", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(n, 2);
        // An in-memory database has no lock to give up.
        let mem = Database::open_in_memory().unwrap();
        assert!(!mem.holds_lock());
        mem.release_lock();
        mem.reacquire_lock().unwrap();
    }

    /// Values the process that owns the data directory keeps: a handle that
    /// gave its lock up writes none, and never over the new owner's.
    #[test]
    fn owned_account_values_are_written_by_the_lock_holder_only() {
        let dir = tempfile::tempdir().unwrap();
        let value = |id: &str, v: &str| vec![(id.to_string(), v.to_string())];
        let old = Database::open(dir.path()).unwrap();
        old.upsert_account("a", crate::SubscriptionProvider::Codex, "", "active")
            .unwrap();
        let stored = old.set_owned_account_meta("k", &value("a", "1")).unwrap();
        assert!(stored.contains("a"));
        old.release_lock();
        let new = Database::open(dir.path()).unwrap();
        new.set_owned_account_meta("k", &value("a", "2")).unwrap();
        let stored = old.set_owned_account_meta("k", &value("a", "3")).unwrap();
        assert!(stored.is_empty());
        assert_eq!(new.account_meta("a", "k").unwrap().as_deref(), Some("2"));
        // The new process failed: the old one owns the directory again.
        drop(new);
        old.reacquire_lock().unwrap();
        old.set_owned_account_meta("k", &value("a", "4")).unwrap();
        assert_eq!(old.account_meta("a", "k").unwrap().as_deref(), Some("4"));
        // Nothing is stored for an account that has no row (removed).
        let stored = old
            .set_owned_account_meta("k", &value("gone", "5"))
            .unwrap();
        assert!(stored.is_empty());
        assert_eq!(old.account_meta("gone", "k").unwrap(), None);
    }

    /// A poll the old process still had in flight at a hot swap stores
    /// nothing over what the new process read.
    #[test]
    fn quota_windows_are_stored_by_the_lock_holder_only() {
        use crate::quota::{BucketKey, BucketKind, QuotaBucket};
        let dir = tempfile::tempdir().unwrap();
        let week = |used| {
            [QuotaBucket::new(
                BucketKey::new(BucketKind::SevenDay),
                used,
                None,
            )]
        };
        let now = chrono::Utc::now();
        let old = Database::open(dir.path()).unwrap();
        old.release_lock();
        let new = Database::open(dir.path()).unwrap();
        new.save_buckets("a", &week(5.0), now).unwrap();
        let before = now - chrono::Duration::seconds(9);
        old.save_buckets("a", &week(100.0), before).unwrap();
        let stored = new.load_buckets("a").unwrap();
        assert_eq!((stored[0].used_pct, stored[0].stored_at), (5.0, Some(now)));
    }

    /// The handover waits for a write in progress: until it is done, the
    /// lock is not released and no other process can open the directory.
    #[test]
    fn releasing_the_lock_waits_for_a_write_in_progress() {
        use std::sync::mpsc::{RecvTimeoutError, channel};
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        std::thread::scope(|s| {
            let (writing, started) = channel();
            let (finish, finished) = channel::<()>();
            let (released, release) = channel();
            let db = &db;
            let writer = s.spawn(move || {
                db.while_owner(|| {
                    writing.send(()).unwrap();
                    finished.recv().unwrap();
                })
            });
            started.recv().unwrap();
            s.spawn(move || {
                db.release_lock();
                released.send(()).unwrap();
            });
            assert_eq!(
                release.recv_timeout(Duration::from_millis(200)),
                Err(RecvTimeoutError::Timeout)
            );
            assert!(matches!(
                DataDirLock::acquire(dir.path()),
                Err(CoreError::AlreadyRunning(_))
            ));
            finish.send(()).unwrap();
            assert_eq!(writer.join().unwrap(), Some(()));
            release.recv_timeout(Duration::from_secs(30)).unwrap();
        });
        assert_eq!(db.while_owner(|| ()), None);
        DataDirLock::acquire(dir.path()).unwrap();
    }

    /// An immediate transaction holds the write lock from its first
    /// statement: a second writer cannot slip in between its read and its
    /// write.
    #[test]
    fn an_immediate_transaction_takes_the_write_lock_up_front() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        db.with(|c| c.execute_batch("CREATE TABLE probe (v INTEGER)"))
            .unwrap();
        let other = Connection::open(crate::layout::DataLayout::of(dir.path()).db_path()).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        db.tx_immediate(|t| {
            let n: i64 = t.query_row("SELECT COUNT(*) FROM probe", [], |r| r.get(0))?;
            // The other connection cannot begin a write now.
            let err = other.execute_batch("BEGIN IMMEDIATE").unwrap_err();
            assert!(err.to_string().contains("locked"), "{err}");
            t.execute("INSERT INTO probe VALUES (?1)", [n + 1])?;
            Ok(())
        })
        .unwrap();
        other.execute_batch("BEGIN IMMEDIATE; COMMIT").unwrap();
    }

    /// The last rows of an exiting process: all in one go, given up when
    /// another writer holds the database past the deadline, and every other
    /// write keeps its usual wait.
    #[test]
    fn errors_recorded_by_a_deadline_never_wait_past_it() {
        use crate::usage::{ErrorEvent, ErrorProvenance};
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let event = |model: &str| ErrorEvent {
            ts: chrono::Utc::now(),
            provenance: ErrorProvenance::Local,
            model: Some(model.into()),
            target: None,
            status: None,
            kind: "shutdown_cut".into(),
            message: "m".into(),
            client: None,
            session_source: None,
        };
        let events = [event("a"), event("b")];
        let other = Connection::open(crate::layout::DataLayout::of(dir.path()).db_path()).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        for budget in [Duration::ZERO, Duration::from_millis(200)] {
            let began = Instant::now();
            let err = db.record_errors_by(&events, began + budget).unwrap_err();
            assert!(err.to_string().contains("locked"), "{err}");
            let took = began.elapsed();
            assert!(took >= budget / 2, "{took:?}");
            assert!(took < Duration::from_secs(3), "{took:?}");
        }
        other.execute_batch("COMMIT").unwrap();
        assert!(db.recent_errors(10).unwrap().is_empty());
        let usual_wait = || {
            let wait: i64 = db
                .with(|c| c.query_row("PRAGMA busy_timeout", [], |r| r.get(0)))
                .unwrap();
            assert_eq!(wait, BUSY_TIMEOUT.as_millis() as i64);
        };
        usual_wait();
        // A free database takes them even with no time to wait.
        db.record_errors_by(&events, Instant::now()).unwrap();
        usual_wait();
        assert_eq!(db.recent_errors(10).unwrap().len(), 2);

        // This process's own connection in use past the deadline.
        let (held, is_held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = db.clone();
        std::thread::scope(|s| {
            s.spawn(move || {
                holder
                    .with(|_| {
                        held.send(()).unwrap();
                        // Bounded, so a wait past the deadline fails the test
                        // instead of hanging it.
                        let _ = released.recv_timeout(Duration::from_secs(10));
                        Ok(())
                    })
                    .unwrap();
            });
            is_held.recv().unwrap();
            let budget = Duration::from_millis(200);
            let began = Instant::now();
            let err = db.record_errors_by(&events, began + budget).unwrap_err();
            let took = began.elapsed();
            release.send(()).unwrap();
            assert!(err.to_string().contains("stayed in use"), "{err}");
            assert!(took >= budget && took < Duration::from_secs(3), "{took:?}");
        });
        assert_eq!(db.recent_errors(10).unwrap().len(), 2);
    }

    #[test]
    fn pending_migrations_are_read_beside_a_running_writer() {
        let dir = tempfile::tempdir().unwrap();
        // No database yet: nothing pending (a first start creates it).
        assert!(Database::pending_migrations(dir.path()).unwrap().is_empty());
        let db = Database::open(dir.path()).unwrap();
        assert!(Database::pending_migrations(dir.path()).unwrap().is_empty());
        let latest = db.schema_version().unwrap();
        db.with(|c| c.execute("DELETE FROM schema_migrations WHERE version = ?1", [latest]))
            .unwrap();
        assert_eq!(
            Database::pending_migrations(dir.path()).unwrap(),
            vec![latest]
        );
        // Read only: the writer keeps its lock and nothing was applied.
        assert!(db.holds_lock());
        assert_eq!(
            Database::pending_migrations(dir.path()).unwrap(),
            vec![latest]
        );
    }
}
