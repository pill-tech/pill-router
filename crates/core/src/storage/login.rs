//! What is stored about the end of a Claude Code login, all of it in the
//! account meta. See [`crate::login_end`] for what it means.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeSet;

use super::Database;
use super::repo::{insert_activity, parse_opt, parse_ts, ts};
use crate::credentials::META_VAULT_WRITTEN;
use crate::error::CoreResult;
use crate::events::{ActivityEventKind, ActivitySeverity, NewActivityEvent, summary_logins_end};
use crate::login_end::{LoginEnds, META_ENDS, META_SIGNED_IN, META_WARNED, StoredLogin, batches};
use crate::provider::SubscriptionProvider;

fn put(c: &Connection, id: &str, key: &str, at: DateTime<Utc>) -> rusqlite::Result<usize> {
    c.execute(
        "INSERT INTO account_meta(account_id, meta_key, meta_value, updated_at) VALUES (?1,?2,?3,?4)
         ON CONFLICT(account_id, meta_key) DO UPDATE SET meta_value=excluded.meta_value, updated_at=excluded.updated_at",
        params![id, key, ts(at), ts(Utc::now())],
    )
}

fn delete(c: &Connection, id: &str, key: &str) -> rusqlite::Result<usize> {
    c.execute(
        "DELETE FROM account_meta WHERE account_id=?1 AND meta_key=?2",
        params![id, key],
    )
}

/// The stored logins of every Claude Code account, or of `id` alone.
fn read_logins(c: &Connection, id: Option<&str>) -> rusqlite::Result<Vec<StoredLogin>> {
    let meta = |key: &str| {
        format!("(SELECT meta_value FROM account_meta WHERE account_id=a.id AND meta_key='{key}')")
    };
    // By `ts`, not by id: there is an index for it.
    let sql = format!(
        "SELECT a.id, a.status='needs_signin' OR a.credential_ct IS NULL, a.created_at,
           (SELECT ts FROM activity_events WHERE account_id=a.id AND kind='{}' AND severity='{}'
            ORDER BY ts DESC LIMIT 1),
           {}, {}, {}, {}
         FROM accounts a WHERE a.provider=?1 AND (?2 IS NULL OR a.id=?2)",
        ActivityEventKind::SigninAlert.as_str(),
        ActivitySeverity::Info.as_str(),
        meta(META_SIGNED_IN),
        meta(META_ENDS),
        meta(META_WARNED),
        meta(META_VAULT_WRITTEN),
    );
    let mut st = c.prepare(&sql)?;
    let rows = st.query_map(
        params![SubscriptionProvider::ClaudeCode.as_str(), id],
        |r| {
            Ok(StoredLogin {
                account_id: r.get(0)?,
                needs_signin: r.get(1)?,
                created_at: parse_ts(&r.get::<_, String>(2)?).unwrap_or_else(Utc::now),
                ready_at: parse_opt(r.get(3)?),
                signed_in_at: parse_opt(r.get(4)?),
                ends_at: parse_opt(r.get(5)?),
                warned_at: parse_opt(r.get(6)?),
                stored_at: parse_opt(r.get(7)?),
            })
        },
    )?;
    rows.collect()
}

impl Database {
    /// The Claude Code account `id` was signed in `at`, for a login that ends
    /// at `ends` (`None`: the provider did not say). Replaces all that was
    /// known of the login before it.
    pub fn record_login(
        &self,
        id: &str,
        at: DateTime<Utc>,
        ends: Option<DateTime<Utc>>,
    ) -> CoreResult<()> {
        self.tx(|t| {
            put(t, id, META_SIGNED_IN, at)?;
            match ends {
                Some(ends) => put(t, id, META_ENDS, ends)?,
                None => delete(t, id, META_ENDS)?,
            };
            delete(t, id, META_WARNED)?;
            Ok(())
        })
    }

    /// A renewal of the Claude Code account `id` says its login ends at
    /// `ends`. The earlier of this and the stored date is kept: a renewal
    /// makes no login last longer.
    pub fn note_login_end(&self, id: &str, ends: DateTime<Utc>) -> CoreResult<()> {
        self.tx_immediate(|t| {
            let stored: Option<String> = t
                .query_row(
                    "SELECT meta_value FROM account_meta WHERE account_id=?1 AND meta_key=?2",
                    params![id, META_ENDS],
                    |r| r.get(0),
                )
                .optional()?;
            if parse_opt(stored).is_none_or(|stored| ends < stored) {
                put(t, id, META_ENDS, ends)?;
            }
            Ok(())
        })
    }

    /// When the login of account `id` ends. `None` unless it is a Claude Code
    /// account that is signed in, and when the date proved wrong.
    pub fn login_ends(&self, id: &str) -> CoreResult<Option<LoginEnds>> {
        let logins = self.with(|c| read_logins(c, Some(id)))?;
        Ok(logins.first().and_then(StoredLogin::ends))
    }

    /// Write one warning to the activity log for each batch of logins that end
    /// soon, among the Claude Code accounts `ids`. Each login is warned about
    /// once: what was warned about is read and marked in the transaction that
    /// writes the warning, also against another process. Returns how many
    /// warnings.
    pub fn warn_of_login_ends(
        &self,
        now: DateTime<Utc>,
        ids: &BTreeSet<String>,
    ) -> CoreResult<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        self.tx_immediate(|t| {
            let logins = read_logins(t, None)?
                .into_iter()
                .filter(|l| ids.contains(&l.account_id) && !l.warned())
                .filter_map(|l| l.ends().map(|ends| (l.account_id, ends)))
                .collect();
            let batches = batches(logins, now);
            for batch in &batches {
                let Some(ends) = LoginEnds::spanning(batch.iter().map(|(_, e)| *e)) else {
                    continue;
                };
                let accounts: Vec<&str> = batch.iter().map(|(id, _)| id.as_str()).collect();
                let event = NewActivityEvent::new(
                    ActivityEventKind::SigninAlert,
                    ActivitySeverity::Warn,
                    summary_logins_end(accounts.len(), &ends),
                )
                .at(now)
                .provider(SubscriptionProvider::ClaudeCode.as_str())
                .detail(serde_json::json!({ "accounts": accounts, "login_ends": ends }));
                insert_activity(t, &event)?;
                for id in accounts {
                    put(t, id, META_WARNED, now)?;
                }
            }
            Ok(batches.len())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{ActivityEvent, ActivityQuery, summary_signed_in};
    use chrono::{Duration, TimeZone};

    /// Noon, `n` days into December 2026.
    fn dec(n: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 30, 12, 0, 0).unwrap() + Duration::days(n)
    }

    /// A Claude Code account with a credential, added `at`.
    fn add(db: &Database, id: &str, at: DateTime<Utc>) {
        db.upsert_account(id, SubscriptionProvider::ClaudeCode, id, "active")
            .unwrap();
        db.with(|c| {
            c.execute(
                "UPDATE accounts SET created_at=?2, credential_ct=x'00' WHERE id=?1",
                params![id, ts(at)],
            )
        })
        .unwrap();
    }

    fn all(db: &Database) -> BTreeSet<String> {
        let rows = db.list_accounts().unwrap();
        rows.into_iter().map(|a| a.id).collect()
    }

    /// The warnings in the log, oldest first.
    fn warnings(db: &Database) -> Vec<ActivityEvent> {
        let q = ActivityQuery {
            kind: Some(ActivityEventKind::SigninAlert),
            ..Default::default()
        };
        let mut events = db.query_activity_events(&q).unwrap().events;
        events.retain(|e| e.severity == ActivitySeverity::Warn);
        events.reverse();
        events
    }

    fn range(earliest: DateTime<Utc>, latest: DateTime<Utc>, estimated: bool) -> Option<LoginEnds> {
        Some(LoginEnds {
            earliest,
            latest,
            estimated,
        })
    }

    #[test]
    fn a_sign_in_replaces_what_was_known_and_a_renewal_keeps_the_earlier_date() {
        let db = Database::open_in_memory().unwrap();
        add(&db, "a", dec(1));
        let ends = || db.login_ends("a").unwrap();
        assert_eq!(ends(), range(dec(28), dec(31), true));

        // Only a renewal said so: it is kept.
        db.note_login_end("a", dec(30)).unwrap();
        assert_eq!(ends(), range(dec(27), dec(30), false));
        db.note_login_end("a", dec(33)).unwrap();
        assert_eq!(ends(), range(dec(27), dec(30), false));
        db.note_login_end("a", dec(29)).unwrap();
        assert_eq!(ends(), range(dec(26), dec(29), false));
        let signed_in = db.account_meta("a", META_SIGNED_IN).unwrap();
        assert_eq!(signed_in, None, "a renewal is no sign-in");

        db.record_login("a", dec(20), Some(dec(50))).unwrap();
        assert_eq!(ends(), range(dec(47), dec(50), false));
        db.record_login("a", dec(21), None).unwrap();
        assert_eq!(ends(), range(dec(48), dec(51), true));
    }

    #[test]
    fn the_log_says_when_an_older_login_began() {
        let db = Database::open_in_memory().unwrap();
        add(&db, "a", dec(1));
        add(&db, "b", dec(1));
        let log = |id: &str, severity, at| {
            let ev = NewActivityEvent::new(
                ActivityEventKind::SigninAlert,
                severity,
                summary_signed_in(id),
            );
            db.insert_activity_event(&ev.at(at).account(id)).unwrap();
        };
        log("a", ActivitySeverity::Info, dec(3));
        log("a", ActivitySeverity::Info, dec(5));
        log("a", ActivitySeverity::Warn, dec(7));
        log("b", ActivitySeverity::Info, dec(9));
        let ends = db.login_ends("a").unwrap();
        assert_eq!(ends, range(dec(32), dec(35), true));
    }

    #[test]
    fn only_a_signed_in_claude_code_account_has_an_end() {
        let db = Database::open_in_memory().unwrap();
        add(&db, "a", dec(1));
        assert!(db.login_ends("a").unwrap().is_some());
        db.set_account_status("a", "needs_signin", None).unwrap();
        assert_eq!(db.login_ends("a").unwrap(), None);
        db.set_account_status("a", "error", None).unwrap();
        assert!(db.login_ends("a").unwrap().is_some());
        db.with(|c| c.execute("UPDATE accounts SET credential_ct=NULL", []))
            .unwrap();
        assert_eq!(db.login_ends("a").unwrap(), None);
        assert_eq!(db.login_ends("gone").unwrap(), None);

        add(&db, "x", dec(1));
        db.upsert_account("x", SubscriptionProvider::Codex, "x", "active")
            .unwrap();
        assert_eq!(db.login_ends("x").unwrap(), None);
        // Renewed after the date.
        add(&db, "b", dec(1));
        db.set_account_meta("b", META_VAULT_WRITTEN, &ts(dec(32)))
            .unwrap();
        assert_eq!(db.login_ends("b").unwrap(), None);
    }

    /// Accounts signed in on 5, 13 to 15 and 20 to 21 December.
    fn three_batches(db: &Database) {
        for (id, day) in [
            ("a1", 5),
            ("a2", 5),
            ("b1", 13),
            ("b2", 14),
            ("b3", 15),
            ("c1", 20),
            ("c2", 21),
        ] {
            add(db, id, dec(day));
        }
    }

    #[test]
    fn each_batch_is_warned_about_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Database::open(dir.path()).unwrap();
        three_batches(&db);
        for hour in 0..24 * 50 {
            let now = dec(5) + Duration::hours(hour);
            db.warn_of_login_ends(now, &all(&db)).unwrap();
            // A restart now and then.
            if hour % 100 == 0 {
                drop(db);
                db = Database::open(dir.path()).unwrap();
            }
        }
        let got: Vec<_> = warnings(&db)
            .into_iter()
            .map(|e| {
                assert_eq!(e.provider.as_deref(), Some("claude_code"));
                assert_eq!(e.account_id, None);
                let accounts = e.detail.unwrap()["accounts"].clone();
                (e.ts, e.summary, accounts)
            })
            .collect();
        assert_eq!(
            got,
            [
                (
                    dec(25),
                    "2 Claude logins end 1–4 Jan (estimated)".to_string(),
                    serde_json::json!(["a1", "a2"])
                ),
                (
                    dec(33),
                    "3 Claude logins end 9–14 Jan (estimated)".to_string(),
                    serde_json::json!(["b1", "b2", "b3"])
                ),
                (
                    dec(40),
                    "2 Claude logins end 16–20 Jan (estimated)".to_string(),
                    serde_json::json!(["c1", "c2"])
                ),
            ]
        );
    }

    #[test]
    fn what_is_due_at_the_first_look_is_warned_about_once() {
        let db = Database::open_in_memory().unwrap();
        three_batches(&db);
        assert_eq!(db.warn_of_login_ends(dec(35), &all(&db)).unwrap(), 2);
        assert_eq!(db.warn_of_login_ends(dec(35), &all(&db)).unwrap(), 0);
        assert_eq!(warnings(&db).len(), 2);
    }

    #[test]
    fn two_processes_write_one_warning() {
        let dir = tempfile::tempdir().unwrap();
        let old = Database::open(dir.path()).unwrap();
        add(&old, "a", dec(1));
        let ids = all(&old);
        old.release_lock();
        let new = Database::open(dir.path()).unwrap();
        let start = std::sync::Barrier::new(2);
        let warn = |db: &Database| {
            start.wait();
            db.warn_of_login_ends(dec(25), &ids).unwrap()
        };
        let written: usize = std::thread::scope(|s| {
            let (one, two) = (s.spawn(|| warn(&old)), s.spawn(|| warn(&new)));
            one.join().unwrap() + two.join().unwrap()
        });
        assert_eq!((written, warnings(&new).len()), (1, 1));
    }

    #[test]
    fn a_new_sign_in_is_warned_about_again_and_another_date_is_not() {
        let db = Database::open_in_memory().unwrap();
        add(&db, "a", dec(1));
        let warn = |now| db.warn_of_login_ends(now, &all(&db)).unwrap();
        assert_eq!(warn(dec(25)), 1);
        db.note_login_end("a", dec(29)).unwrap();
        assert_eq!(warn(dec(26)), 0);
        db.record_login("a", dec(27), Some(dec(56))).unwrap();
        assert_eq!(warn(dec(45)), 0);
        assert_eq!(warn(dec(46)), 1);
        assert_eq!(warn(dec(47)), 0);
        assert_eq!(
            warnings(&db).pop().unwrap().summary,
            "1 Claude login ends 22–25 Jan"
        );
    }

    #[test]
    fn accounts_not_asked_about_are_neither_named_nor_marked() {
        let db = Database::open_in_memory().unwrap();
        add(&db, "off", dec(1));
        add(&db, "on", dec(1));
        add(&db, "out", dec(1));
        db.set_account_status("out", "needs_signin", None).unwrap();
        let mut ids = all(&db);
        ids.remove("off");
        assert_eq!(db.warn_of_login_ends(dec(25), &ids).unwrap(), 1);
        let detail = warnings(&db).pop().unwrap().detail.unwrap();
        assert_eq!(detail["accounts"], serde_json::json!(["on"]));
        // Turned on later, it gets its own.
        assert_eq!(db.warn_of_login_ends(dec(26), &all(&db)).unwrap(), 1);
        assert_eq!(db.warn_of_login_ends(dec(26), &BTreeSet::new()).unwrap(), 0);
    }

    /// No migration, so a hot swap can take this build, and the build before
    /// it can take over again: all it finds is rows of `account_meta` with
    /// keys it does not read, and an event of a kind it knows.
    #[test]
    fn the_schema_stays_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let schema = |db: &Database| -> Vec<String> {
            db.with(|c| {
                let mut st = c.prepare("SELECT COALESCE(sql, name) FROM sqlite_master")?;
                let rows = st.query_map([], |r| r.get(0))?;
                rows.collect()
            })
            .unwrap()
        };
        let db = Database::open(dir.path()).unwrap();
        let (version, before) = (db.schema_version().unwrap(), schema(&db));
        add(&db, "a", dec(1));
        db.record_login("a", dec(2), Some(dec(30))).unwrap();
        db.note_login_end("a", dec(29)).unwrap();
        assert_eq!(db.warn_of_login_ends(dec(25), &all(&db)).unwrap(), 1);
        assert_eq!(
            (db.schema_version().unwrap(), schema(&db)),
            (version, before)
        );
        drop(db);
        assert!(Database::pending_migrations(dir.path()).unwrap().is_empty());
        let mut keys = [META_SIGNED_IN, META_ENDS, META_WARNED];
        keys.sort_unstable();
        let stored: Vec<String> = Database::open(dir.path())
            .unwrap()
            .with(|c| {
                let mut st = c.prepare("SELECT meta_key FROM account_meta ORDER BY meta_key")?;
                let rows = st.query_map([], |r| r.get(0))?;
                rows.collect()
            })
            .unwrap();
        assert_eq!(stored, keys);
    }
}
