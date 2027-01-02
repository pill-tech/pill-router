//! What is stored about the end of a Claude Code login, all of it in the
//! account meta. See [`crate::login_end`] for what it means.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, params};
use std::collections::{BTreeSet, HashMap};

use super::Database;
use super::repo::{insert_activity, parse_opt, parse_ts, ts};
use crate::credentials::META_VAULT_WRITTEN;
use crate::error::CoreResult;
use crate::events::{ActivityEventKind, ActivitySeverity, NewActivityEvent, summary_logins_end};
use crate::login_end::{
    LoginEnds, META_ENDS, META_REPORTED, META_REPORTED_SINCE, META_SIGNED_IN, META_WARNED,
    ReportedEnd, StoredLogin, batches,
};
use crate::provider::SubscriptionProvider;

fn put(c: &Connection, id: &str, key: &str, at: DateTime<Utc>) -> rusqlite::Result<usize> {
    c.execute(
        "INSERT INTO account_meta(account_id, meta_key, meta_value, updated_at) VALUES (?1,?2,?3,?4)
         ON CONFLICT(account_id, meta_key) DO UPDATE SET meta_value=excluded.meta_value, updated_at=excluded.updated_at",
        params![id, key, ts(at), ts(Utc::now())],
    )
}

/// Store all that is known of a login, and nothing else of it.
fn save(
    c: &Connection,
    id: &str,
    signed_in_at: Option<DateTime<Utc>>,
    ends_at: Option<DateTime<Utc>>,
    warned_at: Option<DateTime<Utc>>,
    reported: Option<ReportedEnd>,
) -> rusqlite::Result<()> {
    for (key, at) in [
        (META_SIGNED_IN, signed_in_at),
        (META_ENDS, ends_at),
        (META_WARNED, warned_at),
        (META_REPORTED, reported.map(|r| r.ends)),
        (META_REPORTED_SINCE, reported.map(|r| r.since)),
    ] {
        match at {
            Some(at) => put(c, id, key, at)?,
            None => c.execute(
                "DELETE FROM account_meta WHERE account_id=?1 AND meta_key=?2",
                params![id, key],
            )?,
        };
    }
    Ok(())
}

fn save_login(c: &Connection, l: &StoredLogin) -> rusqlite::Result<()> {
    let id = &l.account_id;
    save(c, id, l.signed_in_at, l.ends_at, l.warned_at, l.reported)
}

/// The statement of [`read_logins`]: `?1` the provider and, for one account,
/// `?2` its id. The sign-ins in the log are found among the lines of their
/// kind, which are few: the index is named, so that SQLite never walks all
/// that an account did instead.
fn logins_sql(one_account: bool) -> String {
    let meta = |key: &str| {
        format!("(SELECT meta_value FROM account_meta WHERE account_id=a.id AND meta_key='{key}')")
    };
    format!(
        "SELECT a.id, a.status='needs_signin' OR a.credential_ct IS NULL, a.created_at, l.ts,
           {}, {}, {}, {}, {}, {}
         FROM accounts a LEFT JOIN (
           SELECT account_id, MAX(ts) AS ts
           FROM activity_events INDEXED BY idx_activity_events_kind_ts
           WHERE kind='{}' AND severity='{}' GROUP BY account_id
         ) l ON l.account_id=a.id
         WHERE a.provider=?1{}",
        meta(META_SIGNED_IN),
        meta(META_ENDS),
        meta(META_WARNED),
        meta(META_REPORTED),
        meta(META_REPORTED_SINCE),
        meta(META_VAULT_WRITTEN),
        ActivityEventKind::SigninAlert.as_str(),
        ActivitySeverity::Info.as_str(),
        if one_account { " AND a.id=?2" } else { "" },
    )
}

/// The logins of every Claude Code account, or of `id` alone, and whether the
/// log knew of a sign-in that is not stored.
fn read_logins(c: &Connection, id: Option<&str>) -> rusqlite::Result<Vec<(StoredLogin, bool)>> {
    // Counted by the test of how often a request reads them.
    tracing::trace!(account = id, "reading Claude Code logins");
    let provider = SubscriptionProvider::ClaudeCode.as_str();
    let mut st = c.prepare_cached(&logins_sql(id.is_some()))?;
    let rows = st.query_map(
        rusqlite::params_from_iter([Some(provider), id].into_iter().flatten()),
        |r| {
            let at = |i| r.get(i).map(parse_opt);
            let mut login = StoredLogin {
                account_id: r.get(0)?,
                needs_signin: r.get(1)?,
                created_at: parse_ts(&r.get::<_, String>(2)?).unwrap_or_else(Utc::now),
                signed_in_at: at(4)?,
                ends_at: at(5)?,
                warned_at: at(6)?,
                reported: at(7)?
                    .zip(at(8)?)
                    .map(|(ends, since)| ReportedEnd { ends, since }),
                stored_at: at(9)?,
            };
            let unseen = at(3)?.is_some_and(|ready_at| login.take_in_log(ready_at));
            Ok((login, unseen))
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
        self.tx(|t| save(t, id, Some(at), ends, None, None))
    }

    /// A renewal of the Claude Code account `id` said, `now`, that its login
    /// ends at `ends` (see [`StoredLogin::report`]).
    pub fn note_login_end(
        &self,
        id: &str,
        ends: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> CoreResult<()> {
        self.tx_immediate(|t| {
            for (mut login, _) in read_logins(t, Some(id))? {
                login.report(ends, now);
                save_login(t, &login)?;
            }
            Ok(())
        })
    }

    /// When the login of account `id` ends. `None` unless it is a Claude Code
    /// account that is signed in, and when the date proved wrong.
    pub fn login_ends(&self, id: &str) -> CoreResult<Option<LoginEnds>> {
        let logins = self.with(|c| read_logins(c, Some(id)))?;
        Ok(logins.first().and_then(|(l, _)| l.ends()))
    }

    /// [`Self::login_ends`] of every account that has one, by account id.
    pub fn all_login_ends(&self) -> CoreResult<HashMap<String, LoginEnds>> {
        let logins = self.with(|c| read_logins(c, None))?;
        let ends = |(l, _): (StoredLogin, bool)| l.ends().map(|ends| (l.account_id, ends));
        Ok(logins.into_iter().filter_map(ends).collect())
    }

    /// Write one warning to the activity log for each batch of logins that end
    /// soon, among the Claude Code accounts `ids`. Each login is warned about
    /// once: what was warned about is read and marked in the transaction that
    /// writes the warning, also against another process. Returns how many
    /// warnings.
    ///
    /// Also stores the sign-ins of all accounts that only the log knew of:
    /// its lines are deleted in time.
    pub fn warn_of_login_ends(
        &self,
        now: DateTime<Utc>,
        ids: &BTreeSet<String>,
    ) -> CoreResult<usize> {
        self.tx_immediate(|t| {
            let mut due = Vec::new();
            for (login, unseen) in read_logins(t, None)? {
                if unseen {
                    save_login(t, &login)?;
                }
                if let Some(ends) = login.ends()
                    && ids.contains(&login.account_id)
                    && !login.warned(now)
                {
                    due.push((login.account_id, ends));
                }
            }
            let batches = batches(due, now);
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

    /// "Signed in and ready" in the log, which is all another build stores.
    fn log_ready(db: &Database, id: &str, at: DateTime<Utc>) {
        log(db, id, ActivitySeverity::Info, at);
    }

    fn log(db: &Database, id: &str, severity: ActivitySeverity, at: DateTime<Utc>) {
        let kind = ActivityEventKind::SigninAlert;
        let ev = NewActivityEvent::new(kind, severity, summary_signed_in(id));
        db.insert_activity_event(&ev.at(at).account(id)).unwrap();
    }

    /// Two renewals, 8 hours apart up to `now`, that report `ends`.
    fn confirm(db: &Database, id: &str, ends: DateTime<Utc>, now: DateTime<Utc>) {
        db.note_login_end(id, ends, now - Duration::hours(8))
            .unwrap();
        db.note_login_end(id, ends, now).unwrap();
    }

    fn meta(db: &Database, id: &str, key: &str) -> Option<DateTime<Utc>> {
        parse_opt(db.account_meta(id, key).unwrap())
    }

    #[test]
    fn a_sign_in_replaces_what_was_known_and_two_renewals_agree_on_an_end() {
        let db = Database::open_in_memory().unwrap();
        add(&db, "a", dec(1));
        let ends = || db.login_ends("a").unwrap();
        assert_eq!(ends(), range(dec(28), dec(31), true));

        db.note_login_end("a", dec(30), dec(2)).unwrap();
        assert_eq!(ends(), range(dec(28), dec(31), true), "one alone");
        assert_eq!(meta(&db, "a", META_REPORTED), Some(dec(30)));
        assert_eq!(meta(&db, "a", META_REPORTED_SINCE), Some(dec(2)));
        db.note_login_end("a", dec(30), dec(3)).unwrap();
        assert_eq!(ends(), range(dec(27), dec(30), false));
        assert_eq!(meta(&db, "a", META_REPORTED_SINCE), Some(dec(2)));
        confirm(&db, "a", dec(29), dec(5));
        assert_eq!(ends(), range(dec(26), dec(29), false));
        assert_eq!(meta(&db, "a", META_SIGNED_IN), None, "no sign-in");

        db.record_login("a", dec(20), Some(dec(50))).unwrap();
        assert_eq!(ends(), range(dec(47), dec(50), false));
        for key in [META_REPORTED, META_REPORTED_SINCE, META_WARNED] {
            assert_eq!(meta(&db, "a", key), None, "{key}");
        }
        db.record_login("a", dec(21), None).unwrap();
        assert_eq!(ends(), range(dec(48), dec(51), true));

        // Of an account that is gone.
        db.note_login_end("gone", dec(30), dec(2)).unwrap();
        assert_eq!(meta(&db, "gone", META_REPORTED), None);
    }

    #[test]
    fn a_missed_sign_in_is_warned_about_again() {
        let db = Database::open_in_memory().unwrap();
        add(&db, "a", dec(1));
        db.record_login("a", dec(1), Some(dec(31))).unwrap();
        assert_eq!(db.warn_of_login_ends(dec(25), &all(&db)).unwrap(), 1);
        // Signed in inside the harness on day 26.
        confirm(&db, "a", dec(56), dec(27));
        assert_eq!(db.login_ends("a").unwrap(), range(dec(53), dec(56), false));
        assert_eq!(meta(&db, "a", META_SIGNED_IN), Some(dec(26)));
        assert_eq!(db.warn_of_login_ends(dec(45), &all(&db)).unwrap(), 0);
        assert_eq!(db.warn_of_login_ends(dec(46), &all(&db)).unwrap(), 1);
        assert_eq!(db.warn_of_login_ends(dec(47), &all(&db)).unwrap(), 0);
    }

    #[test]
    fn the_log_says_when_an_older_login_began() {
        let db = Database::open_in_memory().unwrap();
        add(&db, "a", dec(1));
        add(&db, "b", dec(1));
        log_ready(&db, "a", dec(5));
        log_ready(&db, "a", dec(3));
        log(&db, "a", ActivitySeverity::Warn, dec(7));
        log_ready(&db, "b", dec(9));
        let ends = db.login_ends("a").unwrap();
        assert_eq!(ends, range(dec(32), dec(35), true));
    }

    /// A build without these dates signed the account in again.
    #[test]
    fn a_sign_in_only_the_log_knows_is_read_at_once() {
        let db = Database::open_in_memory().unwrap();
        add(&db, "a", dec(1));
        db.record_login("a", dec(1), Some(dec(30))).unwrap();
        assert_eq!(db.warn_of_login_ends(dec(24), &all(&db)).unwrap(), 1);
        log_ready(&db, "a", dec(25));
        let want = range(dec(52), dec(55), true);
        assert_eq!(db.login_ends("a").unwrap(), want);
        assert_eq!(db.all_login_ends().unwrap().get("a").copied(), want);
        assert_eq!(meta(&db, "a", META_ENDS), Some(dec(30)), "a read only");
        // The warning is due again, for the new login.
        assert_eq!(db.warn_of_login_ends(dec(44), &all(&db)).unwrap(), 0);
        assert_eq!(db.warn_of_login_ends(dec(45), &all(&db)).unwrap(), 1);
    }

    /// The log keeps only its newest lines.
    #[test]
    fn what_the_log_knew_outlives_it() {
        let prune = |db: &Database| {
            db.prune_activity_events(0).unwrap();
        };
        // By the hourly check, also of an account it is not asked about, and
        // with nothing due.
        let db = Database::open_in_memory().unwrap();
        add(&db, "a", dec(1));
        add(&db, "b", dec(1));
        db.record_login("b", dec(1), Some(dec(30))).unwrap();
        db.note_login_end("b", dec(30), dec(9)).unwrap();
        log_ready(&db, "a", dec(10));
        log_ready(&db, "b", dec(10));
        assert_eq!(db.warn_of_login_ends(dec(11), &BTreeSet::new()).unwrap(), 0);
        prune(&db);
        for id in ["a", "b"] {
            let ends = db.login_ends(id).unwrap();
            assert_eq!(ends, range(dec(37), dec(40), true), "{id}");
            for key in [META_ENDS, META_REPORTED, META_REPORTED_SINCE] {
                assert_eq!(meta(&db, id, key), None, "{id} {key}");
            }
        }

        // By a renewal's report, before or after the check.
        for check_first in [true, false] {
            let db = Database::open_in_memory().unwrap();
            add(&db, "a", dec(1));
            db.record_login("a", dec(1), Some(dec(30))).unwrap();
            // Of the login before the line.
            db.note_login_end("a", dec(39), dec(9)).unwrap();
            log_ready(&db, "a", dec(10));
            let check = || db.warn_of_login_ends(dec(11), &all(&db)).unwrap();
            if check_first {
                assert_eq!(check(), 0);
            }
            db.note_login_end("a", dec(39), dec(11)).unwrap();
            if !check_first {
                assert_eq!(check(), 0);
            }
            prune(&db);
            let ends = || db.login_ends("a").unwrap();
            assert_eq!(ends(), range(dec(37), dec(40), true), "{check_first}");
            db.note_login_end("a", dec(39), dec(12)).unwrap();
            assert_eq!(ends(), range(dec(36), dec(39), false), "{check_first}");
            assert_eq!(meta(&db, "a", META_SIGNED_IN), Some(dec(10)));
        }
    }

    /// Neither walks all that an account did, nor one account's all accounts.
    #[test]
    fn logins_are_found_by_index() {
        let db = Database::open_in_memory().unwrap();
        for (one_account, accounts) in [
            (
                true,
                "SEARCH a USING INDEX sqlite_autoindex_accounts_1 (id=?)",
            ),
            (false, "SCAN a"),
        ] {
            let plan: Vec<String> = db
                .with(|c| {
                    let sql = format!("EXPLAIN QUERY PLAN {}", logins_sql(one_account));
                    let mut st = c.prepare(&sql)?;
                    let params = &["claude_code", "a"][..1 + usize::from(one_account)];
                    let rows = st.query_map(rusqlite::params_from_iter(params), |r| r.get(3))?;
                    rows.collect()
                })
                .unwrap();
            let shown = plan.join("\n");
            println!("{shown}\n");
            let reads = |table: &str| -> Vec<&String> {
                let of = |l: &&String| {
                    let mut words = l.split(' ');
                    words.next().is_some_and(|w| w == "SEARCH" || w == "SCAN")
                        && words.next() == Some(table)
                };
                plan.iter().filter(of).collect()
            };
            assert_eq!(reads("a"), [accounts], "{shown}");
            let log = "SEARCH activity_events USING INDEX idx_activity_events_kind_ts (kind=?)";
            assert_eq!(reads("activity_events"), [log], "{shown}");
            let meta = "SEARCH account_meta USING INDEX sqlite_autoindex_account_meta_1 (account_id=? AND meta_key=?)";
            assert_eq!(reads("account_meta"), [meta; 6], "{shown}");
        }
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

        // All at once says the same.
        add(&db, "c", dec(1));
        let ends = db.login_ends("c").unwrap().unwrap();
        assert_eq!(db.all_login_ends().unwrap(), [("c".into(), ends)].into());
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

    /// The new process of a hot swap reads its clock, waits for the old one's
    /// transaction, and finds a mark that is later than its own time.
    #[test]
    fn a_warning_written_a_moment_later_counts() {
        let db = Database::open_in_memory().unwrap();
        add(&db, "a", dec(1));
        let now = dec(25);
        let later = now + Duration::seconds(5);
        assert_eq!(db.warn_of_login_ends(later, &all(&db)).unwrap(), 1);
        assert_eq!(db.warn_of_login_ends(now, &all(&db)).unwrap(), 0);
    }

    #[test]
    fn a_new_sign_in_is_warned_about_again_and_another_date_is_not() {
        let db = Database::open_in_memory().unwrap();
        add(&db, "a", dec(1));
        let warn = |now| db.warn_of_login_ends(now, &all(&db)).unwrap();
        assert_eq!(warn(dec(25)), 1);
        confirm(&db, "a", dec(29), dec(26));
        assert_eq!(db.login_ends("a").unwrap(), range(dec(26), dec(29), false));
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
        confirm(&db, "a", dec(29), dec(4));
        assert_eq!(db.warn_of_login_ends(dec(25), &all(&db)).unwrap(), 1);
        assert_eq!(
            (db.schema_version().unwrap(), schema(&db)),
            (version, before)
        );
        drop(db);
        assert!(Database::pending_migrations(dir.path()).unwrap().is_empty());
        let mut keys = [
            META_SIGNED_IN,
            META_ENDS,
            META_WARNED,
            META_REPORTED,
            META_REPORTED_SINCE,
        ];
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
