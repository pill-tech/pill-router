//! An account removed while something still works on it (a quota poll, a
//! sign-in, a project lookup) stays removed: whatever ends after
//! `account_remove` brings back neither a row nor its home. Everything that
//! writes takes its turn in `credential_writes`.

mod common;

use async_trait::async_trait;
use common::{Harness, harness};
use parking_lot::Mutex;
use pill_router_acp::antigravity_project::{META_PROJECT_ID, persist_project};
use pill_router_acp::credentials::credential_writes;
use pill_router_acp::harness::ANTIGRAVITY_TOKEN_FILE;
use pill_router_acp::pollers::PlanDetails;
use pill_router_acp::signin::WorkspaceTierRetry;
use pill_router_acp::{
    PollError, PollResult, PollerLoop, PollerRegistry, QuotaPoller, SigninManager, SigninSettings,
    account_home, store_vault_credential,
};
use pill_router_core::catalog::DiscoveredEntry;
use pill_router_core::config::AccountConfig;
use pill_router_core::layout::DataLayout;
use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{LockChange, LockObserver, account_key};
use pill_router_core::{OAuthCredential, SubscriptionProvider};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;
use tokio::sync::watch;

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
const ID: &str = "ag-1";
const HOUR: Duration = Duration::from_secs(3600);
/// How long something that must be waiting for its turn is given to show that
/// it is not. Only a router without the lock can fail on it.
const GRACE: Duration = Duration::from_millis(250);

/// Ends a test whose signal never comes; no assertion depends on it.
async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "never saw {what} within 60 s"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The account's turn to write, taken by another thread until released.
struct Turn {
    release: mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

impl Turn {
    fn take() -> Turn {
        let (release, released) = mpsc::channel();
        let (taken, wait) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            credential_writes(ID, || {
                taken.send(()).unwrap();
                let _ = released.recv();
            });
        });
        wait.recv().unwrap();
        Turn { release, thread }
    }

    fn release(self) {
        self.release.send(()).unwrap();
        self.thread.join().unwrap();
    }
}

fn home(h: &Harness) -> PathBuf {
    account_home(h.services.harness.data_dir(), AG, ID)
}

fn credential() -> OAuthCredential {
    OAuthCredential {
        access_token: "at".into(),
        refresh_token: Some("rt".into()),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..Default::default()
    }
}

fn write_token_file(h: &Harness) {
    let path = home(h).join(ANTIGRAVITY_TOKEN_FILE);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = json!({"token": "at", "access_token": "at", "refresh_token": "rt"});
    std::fs::write(path, body.to_string()).unwrap();
}

async fn remove(h: &Harness) {
    h.services
        .control
        .account_remove(json!({"account_id": ID}))
        .await
        .unwrap();
}

fn configured(h: &Harness) -> bool {
    h.services.config.current().account(ID).is_some()
}

// ------------------------------------------------- account_remove's own turns

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removal_deletes_the_row_only_in_its_turn() {
    let h = harness().await;
    let turn = Turn::take();
    let control = h.services.control.clone();
    let mut removal =
        tokio::spawn(async move { control.account_remove(json!({"account_id": ID})).await });
    wait_until("the account out of the config", || !configured(&h)).await;
    assert!(
        tokio::time::timeout(GRACE, &mut removal).await.is_err(),
        "the removal did not wait for its turn"
    );
    assert!(h.services.db.get_account(ID).unwrap().is_some());

    turn.release();
    removal.await.unwrap().unwrap();
    assert!(h.services.db.get_account(ID).unwrap().is_none());
}

/// Takes the account's turn once its row is gone and its locks are cleared,
/// which is just before its home is deleted.
#[derive(Default)]
struct TakeTurnBeforeTheHomeGoes(Mutex<Option<Turn>>);

impl LockObserver for TakeTurnBeforeTheHomeGoes {
    fn on_change(&self, change: LockChange<'_>) {
        if matches!(change, LockChange::PrefixCleared { prefix } if prefix == format!("{}:", account_key(ID)))
        {
            *self.0.lock() = Some(Turn::take());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removal_deletes_the_home_only_in_its_turn() {
    let h = harness().await;
    write_token_file(&h);
    let taker = Arc::new(TakeTurnBeforeTheHomeGoes::default());
    h.services.pool.locks().add_observer(taker.clone());
    let control = h.services.control.clone();
    let mut removal =
        tokio::spawn(async move { control.account_remove(json!({"account_id": ID})).await });
    wait_until("the turn taken", || taker.0.lock().is_some()).await;
    // Held here, so a failure below gives it back to the other tests.
    let turn = taker.0.lock().take().unwrap();
    assert!(h.services.db.get_account(ID).unwrap().is_none());
    assert!(
        tokio::time::timeout(GRACE, &mut removal).await.is_err(),
        "the removal did not wait for its turn"
    );
    assert!(home(&h).join(ANTIGRAVITY_TOKEN_FILE).exists());

    turn.release();
    removal.await.unwrap().unwrap();
    assert!(!home(&h).exists());
}

// ------------------------------------------------------ the home stays deleted

/// A project lookup and a token renewal that end after the removal.
#[tokio::test]
async fn late_work_on_a_removed_account_writes_nothing() {
    let h = harness().await;
    write_token_file(&h);
    remove(&h).await;
    let db = &h.services.db;
    persist_project(Some(db), &home(&h), ID, "p-1")
        .await
        .unwrap();
    assert_eq!(db.account_meta(ID, META_PROJECT_ID).unwrap(), None);
    assert!(!home(&h).exists());

    let token = h.services.harness.antigravity_token_rejected(ID, "at");
    assert!(token.await.unwrap().is_none());
    assert!(!home(&h).exists(), "a renewal made the home again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_merge_beside_a_removal_never_brings_the_home_back() {
    let h = harness().await;
    let account = h.services.config.current().account(ID).cloned().unwrap();
    for round in 0..60 {
        h.services
            .config
            .update(|c| {
                if c.account(ID).is_none() {
                    c.accounts.push(account.clone());
                }
                Ok(())
            })
            .unwrap();
        h.services
            .db
            .upsert_account(ID, AG, "family", "active")
            .unwrap();
        write_token_file(&h);
        let (db, home) = (h.services.db.clone(), home(&h));
        let through = Arc::new(AtomicBool::new(false));
        let done = through.clone();
        let merge = tokio::spawn(async move {
            // Merges until the removal is through, each with a new project.
            let mut n = 0;
            while !done.load(Ordering::SeqCst) {
                n += 1;
                persist_project(Some(&db), &home, ID, &format!("p-{n}"))
                    .await
                    .unwrap();
                tokio::task::yield_now().await;
            }
        });
        remove(&h).await;
        through.store(true, Ordering::SeqCst);
        merge.await.unwrap();
        assert!(!self::home(&h).exists(), "round {round}");
        let project = h.services.db.account_meta(ID, META_PROJECT_ID).unwrap();
        assert_eq!(project, None, "round {round}");
    }
}

// ------------------------------------------------- polls that span a removal

/// What the held poll answers.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Reply {
    /// Everything a poll can bring, on a plan that reads as free.
    Full,
    /// The account needs a new sign-in (which is an alert).
    Refused,
    Fails,
    /// Nothing: the caller gives up.
    Never,
}

/// Answers every poll at once with a free plan, but holds the `held`th.
struct GatedPoller {
    held: usize,
    reply: Reply,
    asked: watch::Sender<usize>,
    open: watch::Sender<bool>,
}

impl GatedPoller {
    async fn asked(&self) {
        let mut asked = self.asked.subscribe();
        tokio::time::timeout(Duration::from_secs(60), asked.wait_for(|n| *n >= self.held))
            .await
            .expect("the held poll never started")
            .unwrap();
    }
}

fn full() -> PollResult {
    let grant = json!({
        "id": "g-1", "account_id": ID, "provider": "antigravity",
        "scope": {"type": "all_models"}, "clears": ["five_hour"],
    });
    PollResult {
        buckets: vec![QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            10.0,
            None,
        )],
        grants: vec![serde_json::from_value(grant).unwrap()],
        plan_tier: Some("free-tier".into()),
        org_ref: Some("org-1".into()),
        project_id: Some("p-1".into()),
        models: Some(vec![DiscoveredEntry::new("gemini-4-neon-high")]),
        plan_details: Some(PlanDetails {
            workspace_user: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[async_trait]
impl QuotaPoller for GatedPoller {
    fn provider(&self) -> SubscriptionProvider {
        AG
    }

    async fn poll(
        &self,
        _account: &AccountConfig,
        _credential: Option<&OAuthCredential>,
    ) -> Result<PollResult, PollError> {
        let mut n = 0;
        self.asked.send_modify(|asked| {
            *asked += 1;
            n = *asked;
        });
        if n != self.held {
            return Ok(full());
        }
        let mut open = self.open.subscribe();
        open.wait_for(|open| *open).await.unwrap();
        match self.reply {
            Reply::Full => Ok(full()),
            Reply::Refused => Ok(PollResult::signin_required()),
            Reply::Fails => Err(PollError::Http {
                status: 500,
                message: "down".into(),
            }),
            Reply::Never => std::future::pending().await,
        }
    }
}

/// Who polls.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Caller {
    HealthCheck,
    GrantCheck,
    /// A sign-in's first probe.
    FirstProbe,
    /// Its second look at a Workspace plan that reads as free.
    SecondProbe,
    /// The looks in the background after that.
    FollowUp,
}

/// When the account goes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Removed {
    /// Before the poll is answered.
    MidPoll,
    /// While the answered poll waits for its turn to record: a look at the
    /// config before that turn is out of date.
    BeforeItsTurn,
}

/// Rows about the account, per table. The first ones go with the account.
fn rows(db: &PathBuf) -> Vec<(&'static str, i64)> {
    let c = rusqlite::Connection::open(db).unwrap();
    [
        ("accounts", "id"),
        ("account_meta", "account_id"),
        ("quota_buckets", "account_id"),
        ("banked_grants", "account_id"),
        ("account_health", "account_id"),
        ("discovered_models", "source_id"),
        ("quota_history", "account_id"),
        ("activity_events", "account_id"),
        ("error_events", "target"),
    ]
    .into_iter()
    .map(|(table, column)| {
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE {column} IN (?1, ?2)");
        let n = c.query_row(&sql, [ID.to_string(), account_key(ID)], |r| r.get(0));
        (table, n.unwrap())
    })
    .collect()
}

/// A token endpoint for the sign-ins.
async fn token_endpoint() -> String {
    let app = axum::Router::new().route(
        "/token",
        axum::routing::post(|| async {
            axum::Json(json!({"access_token": "at-2", "refresh_token": "rt-2", "expires_in": 3600}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn signin_manager(
    h: &Harness,
    base: &str,
    pollers: PollerRegistry,
    signed_in: Arc<AtomicBool>,
) -> SigninManager {
    let mut settings = SigninSettings::default();
    settings.antigravity.token_url = format!("{base}/token");
    settings.antigravity.client_id = Some("cid".into());
    settings.antigravity.client_secret = Some("test-client-secret".into());
    let s = &h.services;
    let m = SigninManager::new(
        s.config.clone(),
        s.db.clone(),
        s.vault.clone(),
        s.pool.clone(),
        s.harness.data_dir(),
        reqwest::Client::new(),
        settings,
        pollers,
    )
    .with_userinfo_url("http://127.0.0.1:9")
    .with_workspace_tier_retry(WorkspaceTierRetry {
        inline: Duration::ZERO,
        // One that goes on would still be there at the end of the test.
        background: vec![Duration::ZERO, HOUR],
    });
    m.set_on_signed_in(Arc::new(move |_, _| {
        signed_in.store(true, Ordering::SeqCst)
    }));
    m
}

/// The removal of the account as `account_remove` does it, from inside the
/// account's turn (which `account_remove` would wait for).
fn remove_in_turn(h: &pill_router::app::Services) {
    h.config
        .update(|c| {
            c.accounts.retain(|a| a.id != ID);
            Ok(())
        })
        .unwrap();
    h.db.delete_account(ID).unwrap();
    h.pool.quotas().remove(ID);
    h.pool.orgs().remove(ID);
    h.pool
        .catalog()
        .forget_source(
            &h.db,
            pill_router_core::catalog::DiscoveredSourceKind::Subscription,
            ID,
        )
        .unwrap();
}

async fn a_removed_account_stays_removed(caller: Caller, reply: Reply, removed: Removed) {
    let case = format!("{caller:?}, {reply:?}, {removed:?}");
    let h = harness().await;
    let s = h.services.clone();
    store_vault_credential(&s.db, &s.vault, ID, &credential()).unwrap();
    let db = DataLayout::of(s.harness.data_dir()).db_path();
    let poller = Arc::new(GatedPoller {
        held: match caller {
            Caller::HealthCheck | Caller::GrantCheck | Caller::FirstProbe => 1,
            Caller::SecondProbe => 2,
            Caller::FollowUp => 3,
        },
        reply,
        asked: watch::Sender::new(0),
        open: watch::Sender::new(false),
    });
    let mut pollers = PollerRegistry::new();
    pollers.insert(AG, poller.clone());
    let lp = PollerLoop::new(
        s.config.clone(),
        s.pool.clone(),
        s.db.clone(),
        s.vault.clone(),
        pollers.clone(),
    );
    let signed_in = Arc::new(AtomicBool::new(false));
    let base = token_endpoint().await;
    let signin = signin_manager(&h, &base, pollers, signed_in.clone());
    // Beside this test's handle, only a follow-up still running adds one.
    let handles = Arc::strong_count(&poller);
    let watched = poller.clone();
    let call = tokio::spawn(async move {
        match caller {
            Caller::HealthCheck => {
                let health = lp.account_health_check(ID).await.unwrap();
                assert_eq!(health.status, "error", "{health:?}");
                assert!(!health.needs_signin && health.buckets.is_empty());
                assert_eq!((health.grants, &health.plan_tier), (0, &None));
                Err(health.error.unwrap())
            }
            Caller::GrantCheck => lp
                .refresh_grants(ID)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            _ => {
                let flow = signin.start(AG, "", Some(ID)).await.unwrap();
                let callback =
                    "http://localhost:51121/oauth-callback?code=c&hd=workspace.example.invalid";
                let done = signin.complete_signin(&flow.flow_id, callback).await;
                if caller == Caller::FollowUp {
                    assert!(done.unwrap().plan_tier_pending);
                    // One handle is this task's `watched`.
                    wait_until("the end of the follow-up", || {
                        Arc::strong_count(&watched) <= handles + 1
                    })
                    .await;
                    return Ok(());
                }
                done.map(|_| ()).map_err(|e| e.to_string())
            }
        }
    });
    poller.asked().await;
    // Nothing else is under way then: the clock jumps to the caller's deadline.
    let run_out_of_time = || {
        if reply == Reply::Never {
            tokio::time::pause();
        }
    };
    let (left, said) = match removed {
        Removed::MidPoll => {
            remove(&h).await;
            let left = rows(&db);
            poller.open.send_replace(true);
            run_out_of_time();
            (left, call.await.unwrap())
        }
        Removed::BeforeItsTurn => {
            let (taken, wait) = mpsc::channel();
            let (services, db, poller) = (s.clone(), db.clone(), poller.clone());
            let turn = std::thread::spawn(move || {
                credential_writes(ID, || {
                    taken.send(()).unwrap();
                    poller.open.send_replace(true);
                    // Long enough for the caller to get as far as it can.
                    std::thread::sleep(GRACE);
                    remove_in_turn(&services);
                    rows(&db)
                })
            });
            wait.recv().unwrap();
            run_out_of_time();
            let said = call.await.unwrap();
            (turn.join().unwrap(), said)
        }
    };

    // Gone with the account, and still gone.
    assert!(left[..6].iter().all(|(_, n)| *n == 0), "{case}: {left:?}");
    assert_eq!(rows(&db), left, "{case}");
    assert!(s.pool.quotas().get(ID).is_none(), "{case}");
    assert_eq!(s.pool.orgs().get(ID), None, "{case}");
    let listed = s.pool.catalog().discovered();
    assert!(listed.iter().all(|m| m.source_id != ID), "{case}");
    // A follow-up comes after a sign-in that ended well.
    let followed = caller == Caller::FollowUp;
    assert_eq!(signed_in.load(Ordering::SeqCst), followed, "{case}");
    let during = match caller {
        Caller::FollowUp => return assert_eq!(said, Ok(()), "{case}"),
        Caller::HealthCheck | Caller::GrantCheck => "poll",
        Caller::FirstProbe | Caller::SecondProbe => "sign-in",
    };
    let why = said.unwrap_err();
    let removed = format!("account `{ID}` was removed during its {during}");
    assert!(why.contains(&removed), "{case}: {why}");
}

const REMOVED: [Removed; 2] = [Removed::MidPoll, Removed::BeforeItsTurn];

#[tokio::test]
async fn a_health_check_never_brings_a_removed_account_back() {
    for removed in REMOVED {
        for reply in [Reply::Full, Reply::Refused, Reply::Fails] {
            a_removed_account_stays_removed(Caller::HealthCheck, reply, removed).await;
        }
    }
}

#[tokio::test]
async fn a_health_check_out_of_time_never_brings_a_removed_account_back() {
    a_removed_account_stays_removed(Caller::HealthCheck, Reply::Never, Removed::MidPoll).await;
}

#[tokio::test]
async fn a_health_check_out_of_time_looks_and_records_in_one_turn() {
    a_removed_account_stays_removed(Caller::HealthCheck, Reply::Never, Removed::BeforeItsTurn)
        .await;
}

#[tokio::test]
async fn a_grant_check_never_brings_a_removed_account_back() {
    for removed in REMOVED {
        a_removed_account_stays_removed(Caller::GrantCheck, Reply::Full, removed).await;
    }
}

#[tokio::test]
async fn a_sign_ins_first_probe_never_brings_a_removed_account_back() {
    for removed in REMOVED {
        for reply in [Reply::Full, Reply::Refused, Reply::Fails] {
            a_removed_account_stays_removed(Caller::FirstProbe, reply, removed).await;
        }
    }
}

#[tokio::test]
async fn a_sign_ins_second_probe_never_brings_a_removed_account_back() {
    for removed in REMOVED {
        for reply in [Reply::Full, Reply::Fails] {
            a_removed_account_stays_removed(Caller::SecondProbe, reply, removed).await;
        }
    }
}

#[tokio::test]
async fn a_sign_ins_second_probe_out_of_time_never_brings_a_removed_account_back() {
    a_removed_account_stays_removed(Caller::SecondProbe, Reply::Never, Removed::MidPoll).await;
}

#[tokio::test]
async fn a_sign_ins_follow_up_never_brings_a_removed_account_back() {
    for removed in REMOVED {
        for reply in [Reply::Full, Reply::Refused] {
            a_removed_account_stays_removed(Caller::FollowUp, reply, removed).await;
        }
    }
}

/// The control: an account that stays has all of it recorded, so the empty
/// tables above mean something.
#[tokio::test]
async fn an_account_that_stays_has_its_poll_recorded() {
    let h = harness().await;
    let s = &h.services;
    store_vault_credential(&s.db, &s.vault, ID, &credential()).unwrap();
    let mut pollers = PollerRegistry::new();
    pollers.insert(
        AG,
        Arc::new(GatedPoller {
            held: 0,
            reply: Reply::Full,
            asked: watch::Sender::new(0),
            open: watch::Sender::new(false),
        }),
    );
    let lp = PollerLoop::new(
        s.config.clone(),
        s.pool.clone(),
        s.db.clone(),
        s.vault.clone(),
        pollers,
    );
    let health = lp.account_health_check(ID).await.unwrap();
    assert_eq!(health.status, "active", "{health:?}");
    let left = rows(&DataLayout::of(s.harness.data_dir()).db_path());
    for (table, n) in left {
        let empty = matches!(table, "account_health" | "activity_events" | "error_events");
        assert_eq!(n > 0, !empty, "{table}: {n}");
    }
}
