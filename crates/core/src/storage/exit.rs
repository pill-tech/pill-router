//! The writes of a stopping process: the service manager kills it at a fixed
//! time, so once a stop began they no longer wait as long as they like.
//!
//! Only what an exiting process may lose goes through here: usage rows, API
//! key spend, error rows and session bindings. Everything else, credentials
//! above all, keeps [`Database::with`] and its usual wait.

use chrono::{DateTime, Utc};
use parking_lot::{Mutex, MutexGuard};
use rusqlite::{Connection, ErrorCode, TransactionBehavior};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::{BUSY_TIMEOUT, Database, repo};
use crate::error::CoreResult;
use crate::usage::{ErrorEvent, UsageRecord};

/// Longest wait for the bounded writes ahead. Past the deadline none of them
/// waits for anything, so this only covers their own work.
const TURN_GRACE: Duration = Duration::from_millis(250);

/// The exit deadline and what still waits for it, shared by every clone of a
/// [`Database`].
#[derive(Default)]
pub(super) struct Exit {
    /// When this process must be gone; unset until a stop.
    by: OnceLock<Instant>,
    late: Mutex<Late>,
    /// Bounded writes line up here, not on the connection: they come at once
    /// as the runtime drops the cut requests, and past the deadline one must
    /// not take another's moment on a free connection for a database in use.
    turn: Mutex<()>,
}

/// Rows that found the database in use, for [`Database::finish_exit_writes`].
#[derive(Default)]
struct Late {
    rows: Vec<ExitWrite>,
    /// That ran: nothing takes rows from here any more.
    finished: bool,
}

/// A row an exiting process may lose.
pub(super) enum ExitWrite {
    Usage(UsageRecord),
    Spend {
        key_id: String,
        usd: f64,
        at: DateTime<Utc>,
    },
    Error(ErrorEvent),
}

impl ExitWrite {
    fn apply(&self, c: &Connection) -> rusqlite::Result<()> {
        match self {
            ExitWrite::Usage(rec) => repo::add_usage(c, rec),
            ExitWrite::Spend { key_id, usd, at } => repo::add_spend(c, key_id, *usd, *at),
            ExitWrite::Error(e) => repo::insert_error(c, e),
        }
    }
}

fn in_use(what: &str) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
        Some(what.into()),
    )
}

fn is_busy(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

impl Database {
    /// This process is stopping and must be gone by `at` (the first call
    /// counts). From now on usage rows, API key spend, error rows and the
    /// session binding flush wait at most until then for the database, and
    /// never longer than usual; past it each still tries once, so a free
    /// database takes them however late they come. Credentials and every
    /// other write keep their usual wait.
    ///
    /// The rows do not wait where they are written, which may be the task
    /// answering a client: one that finds the database in use is kept for
    /// [`Self::finish_exit_writes`].
    pub fn set_exit_deadline(&self, at: Instant) {
        let _ = self.exit.by.set(at);
    }

    /// How long a write starting now may wait, once a stop began.
    pub(super) fn exit_wait(&self) -> Option<Instant> {
        let by = *self.exit.by.get()?;
        Some(by.min(Instant::now() + BUSY_TIMEOUT))
    }

    /// Write `row` now if the database is free, else keep it for
    /// [`Self::finish_exit_writes`], or once that ran wait until `until`.
    pub(super) fn write_exiting(&self, row: ExitWrite, until: Instant) -> CoreResult<()> {
        {
            // Held meanwhile, so these rows never find each other in the way.
            let mut late = self.exit.late.lock();
            if !late.finished {
                return match self.write_waiting(Instant::now(), |c| row.apply(c)) {
                    Err(e) if is_busy(&e) => {
                        late.rows.push(row);
                        Ok(())
                    }
                    written => Ok(written?),
                };
            }
        }
        Ok(self.write_by(until, |c| row.apply(c))?)
    }

    /// Write the rows kept since the stop began, all or none, by the exit
    /// deadline: once the answers are out, for it may wait that long. A row
    /// that comes later waits for itself. Nothing to do without a stop.
    pub fn finish_exit_writes(&self) {
        let Some(until) = self.exit_wait() else {
            return;
        };
        let rows = {
            let mut late = self.exit.late.lock();
            late.finished = true;
            std::mem::take(&mut late.rows)
        };
        if rows.is_empty() {
            return;
        }
        let written = self.write_by(until, |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for row in &rows {
                row.apply(&tx)?;
            }
            tx.commit()
        });
        if let Err(e) = written {
            tracing::warn!(rows = rows.len(), error = %e, "could not record the last usage and errors before the exit");
        }
    }

    /// Run `f`, waiting only until `until` for this process's connection and
    /// for another writer; past `until` it tries once.
    pub(super) fn write_by<T>(
        &self,
        until: Instant,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let _turn: MutexGuard<'_, ()> = self
            .exit
            .turn
            .try_lock_until(until.max(Instant::now()) + TURN_GRACE)
            .ok_or_else(|| in_use("other last writes took too long"))?;
        self.write_waiting(until, f)
    }

    /// [`Self::write_by`] without lining up. The usual busy timeout is back
    /// afterwards.
    fn write_waiting<T>(
        &self,
        until: Instant,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let mut c = self
            .conn
            .try_lock_until(until)
            .ok_or_else(|| in_use("the connection stayed in use"))?;
        c.busy_timeout(until.saturating_duration_since(Instant::now()))?;
        let written = f(&mut c);
        c.busy_timeout(BUSY_TIMEOUT)?;
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::AffinityTable;
    use crate::usage::ErrorProvenance;
    use crate::vault::{MasterKey, Vault};

    const LONG: Duration = Duration::from_secs(60);
    /// Far under the usual 5 s, with room for a loaded machine.
    const AT_ONCE: Duration = Duration::from_secs(2);

    struct Site {
        _dir: tempfile::TempDir,
        db: Database,
        /// Another process's connection.
        other: Connection,
        key: String,
        bindings: AffinityTable,
    }

    impl Site {
        fn new() -> Site {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(dir.path()).unwrap();
            let other = Connection::open(db.path().unwrap()).unwrap();
            let key = repo::NewApiKey {
                name: "k".into(),
                allowed_models: Vec::new(),
                rate_limit_rpm: None,
                monthly_cap_usd: None,
                expires_at: None,
            };
            let key = db.create_api_key(&key).unwrap().0.id;
            let bindings = AffinityTable::new();
            bindings.enable_persistence();
            Site {
                _dir: dir,
                db,
                other,
                key,
                bindings,
            }
        }

        fn lock(&self) {
            self.other.execute_batch("BEGIN IMMEDIATE").unwrap();
        }

        fn unlock(&self) {
            self.other.execute_batch("ROLLBACK").unwrap();
        }

        fn usage(&self) -> CoreResult<()> {
            self.db.record_usage(&usage())
        }

        fn spend(&self) -> CoreResult<()> {
            self.db.add_api_key_spend(&self.key, 1.0, Utc::now())
        }

        fn error(&self) -> CoreResult<()> {
            self.db.record_error(&ErrorEvent {
                ts: Utc::now(),
                provenance: ErrorProvenance::Local,
                model: Some("m".into()),
                target: None,
                status: None,
                kind: "shutdown_cut".into(),
                message: "m".into(),
                client: None,
                session_source: None,
            })
        }

        /// Bind session `s` and flush.
        fn flush(&self, s: &str) -> CoreResult<usize> {
            self.bindings.bind("m", s, "acct:a", Utc::now());
            self.db.flush_session_affinity(&self.bindings)
        }

        /// Stored (requests, spend, errors, bindings).
        fn stored(&self) -> (i64, i64, i64, i64) {
            self.other
                .query_row(
                    "SELECT (SELECT CAST(TOTAL(requests) AS INTEGER) FROM usage_rollups),
                            (SELECT CAST(TOTAL(spent_usd) AS INTEGER) FROM api_keys),
                            (SELECT COUNT(*) FROM error_events),
                            (SELECT COUNT(*) FROM session_affinity)",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap()
        }

        fn assert_usual_wait(&self) {
            let wait: i64 = self
                .db
                .with(|c| c.query_row("PRAGMA busy_timeout", [], |r| r.get(0)))
                .unwrap();
            assert_eq!(wait, BUSY_TIMEOUT.as_millis() as i64);
        }
    }

    fn usage() -> UsageRecord {
        UsageRecord {
            ts: Utc::now(),
            model: "m".into(),
            target: "api:a".into(),
            requests: 1,
            ..Default::default()
        }
    }

    /// Past the deadline nothing waits, yet a free database takes it all:
    /// before the last rows are written, and after.
    #[test]
    fn past_the_deadline_each_write_tries_once() {
        let s = Site::new();
        s.db.set_exit_deadline(Instant::now());
        // Set once: a later deadline changes nothing.
        s.db.set_exit_deadline(Instant::now() + LONG);
        for n in 1..=2 {
            s.usage().unwrap();
            s.spend().unwrap();
            s.error().unwrap();
            assert_eq!(s.flush(&format!("free{n}")).unwrap(), 1);
            assert_eq!(s.stored(), (n, n, n, n));
            s.assert_usual_wait();
            s.db.finish_exit_writes();
        }

        s.lock();
        let began = Instant::now();
        for written in [s.usage(), s.spend(), s.error(), s.flush("held").map(|_| ())] {
            let err = written.unwrap_err().to_string();
            assert!(err.contains("locked"), "{err}");
        }
        assert!(began.elapsed() < AT_ONCE, "{:?}", began.elapsed());
        s.unlock();
        s.assert_usual_wait();
        assert_eq!(s.stored(), (2, 2, 2, 2));
        // The bindings are kept for a next flush.
        assert_eq!(s.db.flush_session_affinity(&s.bindings).unwrap(), 1);
    }

    /// This process's own connection in use is not waited for either.
    #[test]
    fn past_the_deadline_a_held_connection_is_not_waited_for() {
        let s = Site::new();
        s.db.set_exit_deadline(Instant::now());
        s.db.finish_exit_writes();
        let held = s.db.conn.lock();
        let began = Instant::now();
        for written in [s.usage(), s.spend(), s.error(), s.flush("held").map(|_| ())] {
            let err = written.unwrap_err().to_string();
            assert!(err.contains("stayed in use"), "{err}");
        }
        assert!(began.elapsed() < AT_ONCE, "{:?}", began.elapsed());
        drop(held);
        s.assert_usual_wait();
    }

    /// Before the deadline a row never waits where it is written, which may
    /// be the task answering a client; the last write waits for all of them.
    #[test]
    fn rows_that_find_the_database_in_use_are_written_at_the_end() {
        let s = Site::new();
        s.db.set_exit_deadline(Instant::now() + LONG);
        s.lock();
        let began = Instant::now();
        s.usage().unwrap();
        s.spend().unwrap();
        s.error().unwrap();
        assert!(began.elapsed() < AT_ONCE, "{:?}", began.elapsed());
        assert_eq!(s.stored(), (0, 0, 0, 0));
        std::thread::scope(|t| {
            let db = s.db.clone();
            let last = t.spawn(move || db.finish_exit_writes());
            std::thread::sleep(Duration::from_millis(300));
            assert!(!last.is_finished(), "it did not wait");
            s.unlock();
        });
        assert_eq!(s.stored(), (1, 1, 1, 0));
        s.assert_usual_wait();
        // A row that comes later is written there and then.
        s.usage().unwrap();
        assert_eq!(s.stored().0, 2);
    }

    /// The deadline bounds the wait, and so does the usual 5 s.
    #[test]
    fn a_write_waits_for_the_deadline_or_the_usual_time() {
        for (deadline, least) in [
            (Duration::from_millis(400), Duration::from_millis(300)),
            (LONG, BUSY_TIMEOUT - Duration::from_millis(500)),
        ] {
            let s = Site::new();
            s.lock();
            let began = Instant::now();
            s.db.set_exit_deadline(began + deadline);
            s.flush("held").unwrap_err();
            let took = began.elapsed();
            assert!(took >= least, "{took:?}");
            assert!(
                took < deadline.min(BUSY_TIMEOUT) + AT_ONCE,
                "{deadline:?}: {took:?}"
            );
            s.assert_usual_wait();
        }
    }

    /// The runtime drops all cut requests at once: past the deadline their
    /// rows do not cost each other their one try.
    #[test]
    fn rows_written_at_once_past_the_deadline_all_land() {
        let s = Site::new();
        s.db.set_exit_deadline(Instant::now());
        s.db.finish_exit_writes();
        const THREADS: usize = 8;
        const EACH: usize = 10;
        let start = std::sync::Barrier::new(THREADS);
        std::thread::scope(|t| {
            for _ in 0..THREADS {
                let (db, start) = (s.db.clone(), &start);
                t.spawn(move || {
                    start.wait();
                    for _ in 0..EACH {
                        db.record_usage(&usage()).unwrap();
                    }
                });
            }
        });
        assert_eq!(s.stored().0, (THREADS * EACH) as i64);
    }

    /// A sign-in token is saved with the usual wait, however late.
    #[test]
    fn a_credential_save_keeps_its_whole_wait_past_the_deadline() {
        let s = Site::new();
        let vault = Vault::new(MasterKey::generate());
        s.db.upsert_account(
            "a",
            crate::provider::SubscriptionProvider::Codex,
            "",
            "active",
        )
        .unwrap();
        s.db.set_exit_deadline(Instant::now());
        s.usage().unwrap();
        s.lock();
        std::thread::scope(|t| {
            let (db, vault) = (s.db.clone(), &vault);
            let save = t.spawn(move || {
                let token = "rotated".into();
                db.set_account_credential(vault, "a", &token, None).unwrap();
            });
            std::thread::sleep(Duration::from_secs(1));
            assert!(!save.is_finished(), "it did not wait");
            s.unlock();
        });
    }
}
