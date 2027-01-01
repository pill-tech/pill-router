//! An account removed while something still works on it (a quota poll, a
//! sign-in, a project lookup, a harness start, a provider's CLI) stays
//! removed: whatever ends after `account_remove` brings back neither a row nor
//! its home, and leaves no process. Everything that writes takes its turn in
//! `credential_writes`; processes, which cannot, are cleaned up after.

mod common;

use async_trait::async_trait;
use common::{Harness, harness, json_req, send};
use parking_lot::Mutex;
use pill_router_acp::antigravity_project::{META_PROJECT_ID, persist_project};
use pill_router_acp::credentials::credential_writes;
use pill_router_acp::harness::ANTIGRAVITY_TOKEN_FILE;
use pill_router_acp::health::{HealthMonitor, Prober, TRIGGER_MANUAL};
use pill_router_acp::pollers::PlanDetails;
use pill_router_acp::signin::WorkspaceTierRetry;
use pill_router_acp::{
    AcpChild, AnthropicRedeemer, CatalogSync, ListedModels, ModelFilter, PollError, PollResult,
    PollerLoop, PollerRegistry, ProbeModels, QuotaPoller, RefreshScope, SigninManager,
    SigninSettings, account_home, store_vault_credential, sweep_ownerless_homes,
};
use pill_router_core::META_ORG_REF;
use pill_router_core::account_health::{HealthReason, HealthState, ProbeResult};
use pill_router_core::catalog::DiscoveredEntry;
use pill_router_core::config::{AccountConfig, HarnessBinary, SigninProviderConfig};
use pill_router_core::events::{ActivityEventKind, ActivityQuery};
use pill_router_core::grants::GrantRedeemer;
use pill_router_core::layout::DataLayout;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{LockChange, LockKind, LockObserver, account_key};
use pill_router_core::{
    ConfigStore, OAuthCredential, OutboundClient, RouterConfig, SubscriptionProvider,
};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};
use tokio::sync::watch;
use tokio::task::JoinHandle;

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
        Turn::of(ID)
    }

    fn of(id: &'static str) -> Turn {
        let (release, released) = mpsc::channel();
        let (taken, wait) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            credential_writes(id, || {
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
    home_of(h, AG, ID)
}

fn home_of(h: &Harness, provider: SubscriptionProvider, id: &str) -> PathBuf {
    account_home(h.services.harness.data_dir(), provider, id)
}

/// Waits for a home that nobody writes to any more to be deleted: work that
/// ends without a caller to wait for it deletes in the background.
async fn deleted(h: &Harness, provider: SubscriptionProvider, id: &str) {
    let home = home_of(h, provider, id);
    wait_until("the home deleted", || !home.exists()).await;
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
    remove_id(h, ID).await;
}

async fn remove_id(h: &Harness, id: &str) {
    h.services
        .control
        .account_remove(json!({"account_id": id}))
        .await
        .unwrap();
}

fn update(h: &Harness, edit: impl FnOnce(&mut RouterConfig)) {
    h.services
        .config
        .update(|c| {
            edit(c);
            Ok(())
        })
        .unwrap();
}

fn account(h: &Harness, id: &str) -> AccountConfig {
    h.services.config.current().account(id).cloned().unwrap()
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

/// A client still connected to the old process of a hot swap may ask it.
#[tokio::test]
async fn a_removal_asked_of_a_process_that_handed_over_deletes_the_home_too() {
    let h = harness().await;
    write_token_file(&h);
    h.services.config.set_handed_over(true);
    remove(&h).await;
    assert!(h.services.db.get_account(ID).unwrap().is_none());
    assert!(!home(&h).exists());
}

/// The new process was faster: it removed the account after this request came
/// in, and may be signing it in again by now.
#[tokio::test]
async fn a_removal_the_new_process_did_first_leaves_the_home() {
    let h = harness().await;
    write_token_file(&h);
    h.services.config.set_handed_over(true);
    let new = ConfigStore::load(h.services.config.path().unwrap()).unwrap();
    new.update(|c| {
        c.accounts.retain(|a| a.id != ID);
        Ok(())
    })
    .unwrap();
    assert!(h.services.db.delete_account(ID).unwrap());
    assert!(configured(&h), "this process has not looked yet");
    remove(&h).await;
    assert!(!configured(&h));
    assert!(home(&h).join(ANTIGRAVITY_TOKEN_FILE).exists());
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
    /// No live quota: what is known stays.
    Passive,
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
            Reply::Passive => Ok(PollResult {
                passive: true,
                ..Default::default()
            }),
            Reply::Fails => Err(PollError::Http {
                status: 500,
                message: "down".into(),
            }),
            Reply::Never => std::future::pending().await,
        }
    }

    fn lists_models(&self) -> bool {
        true
    }

    async fn list_models(
        &self,
        account: &AccountConfig,
        credential: Option<&OAuthCredential>,
        _quota: Option<AccountQuota>,
    ) -> Result<Option<ListedModels>, PollError> {
        let listed = self.poll(account, credential).await?;
        Ok(Some(ListedModels {
            fetched: listed.models,
            offered: vec![DiscoveredEntry::new("gemini-4-argon")],
        }))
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
    rows_of(db, ID)
}

fn rows_of(db: &PathBuf, id: &str) -> Vec<(&'static str, i64)> {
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
        let n = c.query_row(&sql, [id.to_string(), account_key(id)], |r| r.get(0));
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
        OutboundClient::new(Duration::from_secs(10)),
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
                let callback = format!("{}&hd=workspace.example.invalid", callback(&flow.auth_url));
                let done = signin.complete_signin(&flow.flow_id, &callback).await;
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
    for reply in [Reply::Refused, Reply::Passive] {
        a_removed_account_stays_removed(Caller::GrantCheck, reply, Removed::MidPoll).await;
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
    // One that failed has nothing to record, so no turn to wait for.
    a_removed_account_stays_removed(Caller::FollowUp, Reply::Fails, Removed::MidPoll).await;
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

// ---------------------------------------------- the wait for a home's deletion

/// The deletion of a large home holds the account's turn for long. A poll of
/// the removed account that ends then has nothing to wait for, not even when
/// its command wrote into the home again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_that_ends_during_the_deletion_waits_for_nothing() {
    for (provider, id) in [(MUSE, MUSE_ID), (AG, ID)] {
        let h = harness().await;
        let s = h.services.clone();
        let signals = Signals::new();
        let script = format!("{} {WRITES} exit 1", signals.held());
        if provider == MUSE {
            add_muse(&h, id);
            muse_script(&h, id, "usage", &script);
        } else {
            store_vault_credential(&s.db, &s.vault, id, &credential()).unwrap();
            update(&h, |c| {
                c.pollers.antigravity_status_command = Some(sh(script));
            });
        }
        let lp = s.poller.clone();
        let (polled, answer) = mpsc::channel();
        tokio::spawn(async move { polled.send(lp.account_health_check(id).await.unwrap()) });
        signals.seen("started").await;
        Fate::Removed.befall(&h, provider, id).await;
        let deleting = Turn::of(id);
        signals.go();
        // Waited for by the thread itself: one of the runtime's that is held
        // up may be the one that keeps its time.
        let health = answer
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("the poll by {provider} waited for the deletion"));
        assert!(health.error.unwrap().contains("was removed"));
        assert!(home_of(&h, provider, id).join("late/file").exists());
        deleting.release();
        deleted(&h, provider, id).await;
    }
}

/// The same with nothing of its own in the home.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_poll_that_ends_during_the_deletion_waits_for_nothing() {
    let h = harness().await;
    let s = h.services.clone();
    let poller = Arc::new(GatedPoller {
        held: 1,
        reply: Reply::Full,
        asked: watch::Sender::new(0),
        open: watch::Sender::new(false),
    });
    let pollers = PollerRegistry::from([(AG, poller.clone() as Arc<dyn QuotaPoller>)]);
    let lp = PollerLoop::new(
        s.config.clone(),
        s.pool.clone(),
        s.db.clone(),
        s.vault.clone(),
        pollers,
    );
    let poll = tokio::spawn(async move { lp.account_health_check(ID).await.unwrap() });
    poller.asked().await;
    remove(&h).await;
    let _deleting = Turn::take();
    poller.open.send_replace(true);
    let health = tokio::time::timeout(Duration::from_secs(10), poll)
        .await
        .expect("the poll waited for the deletion")
        .unwrap();
    assert!(health.error.unwrap().contains("was removed"));
}

// ------------------------------------------------------- processes in the home

const CC: SubscriptionProvider = SubscriptionProvider::ClaudeCode;
const MUSE: SubscriptionProvider = SubscriptionProvider::Muse;
const MUSE_ID: &str = "mu-1";

/// Shell that writes into the account's home, made again if need be.
const WRITES: &str = r#"mkdir -p "$HOME/late/.muse" "$HOME/.muse"; echo x > "$HOME/late/file"; echo x > "$HOME/.muse/credentials.json";"#;

/// What a test and its shell script tell each other: files in a folder.
struct Signals(tempfile::TempDir);

impl Signals {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// Shell that says `started`, with its pid, then waits for `go`.
    fn held(&self) -> String {
        let d = self.0.path().display();
        format!(
            "echo $$ > '{d}/pid'; mv '{d}/pid' '{d}/started'; \
             while [ -d '{d}' ] && [ ! -e '{d}/go' ]; do sleep 0.02; done;"
        )
    }

    /// Shell that tells its pid as `pid`.
    fn pid(&self) -> String {
        let d = self.0.path().display();
        format!("echo $$ > '{d}/p'; mv '{d}/p' '{d}/pid';")
    }

    /// Shell that runs `each` all the time, until it is killed or the test is
    /// over.
    fn stubborn(&self, each: &str) -> String {
        format!(
            "while [ -d '{}' ]; do {each} sleep 0.02; done",
            self.0.path().display()
        )
    }

    fn says(&self, name: &str) -> String {
        format!("touch '{}';", self.at(name).display())
    }

    async fn seen(&self, name: &str) -> String {
        wait_until(name, || self.at(name).exists()).await;
        std::fs::read_to_string(self.at(name)).unwrap()
    }

    /// Waits for what a process says once it is asked to end, or for `ending`,
    /// the task that ends it, to finish. Returns whether it was said: on a busy
    /// machine the process may be killed before its trap runs.
    async fn seen_before_end<T>(&self, name: &str, ending: &JoinHandle<T>) -> bool {
        let said = self.at(name);
        wait_until(name, || said.exists() || ending.is_finished()).await;
        // Once more: it may have come just before the task finished.
        said.exists()
    }

    fn go(&self) {
        std::fs::write(self.at("go"), "").unwrap();
    }
}

fn runs(pid: &str) -> bool {
    let kill = format!("kill -0 {} 2>/dev/null", pid.trim());
    let status = std::process::Command::new("sh")
        .args(["-c", &kill])
        .status();
    status.unwrap().success()
}

async fn ended(pid: &str) {
    wait_until("the end of the process", || !runs(pid)).await;
}

/// `sh -c script` as a binary.
fn sh(script: String) -> HarnessBinary {
    HarnessBinary {
        path: "sh".into(),
        args: vec!["-c".into(), script],
    }
}

/// What becomes of the account while a process works for it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fate {
    Removed,
    /// Taken out by editing the config file: its row and home are kept.
    EditedOut,
    Stays,
}

impl Fate {
    async fn befall(self, h: &Harness, provider: SubscriptionProvider, id: &str) {
        match self {
            Fate::Removed => {
                remove_id(h, id).await;
                assert!(!home_of(h, provider, id).exists());
            }
            Fate::EditedOut => update(h, |c| c.accounts.retain(|a| a.id != id)),
            Fate::Stays => {}
        }
    }
}

/// How the work of a process ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Answers,
    Exits,
    /// It never does, and its caller goes away.
    CallerGone,
    /// It never does, and its caller's time is up.
    TimesOut,
}

/// The ACP answer to `initialize`, the first request of a harness.
const INITIALIZED: &str = r#"echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}';"#;

async fn a_cold_start(end: End, fate: Fate) {
    let case = format!("{end:?}, {fate:?}");
    let h = harness().await;
    let s = &h.services;
    let signals = Signals::new();
    let then = match end {
        End::Answers => format!("{INITIALIZED} cat > /dev/null"),
        End::Exits => "exit 1".into(),
        End::CallerGone | End::TimesOut => format!("{} cat > /dev/null", signals.says("wrote")),
    };
    let script = format!("{} {WRITES} {then}", signals.held());
    update(&h, |c| {
        c.harness.binaries.insert(CC, sh(script));
    });
    let account = account(&h, "cc-1");
    let home = home_of(&h, CC, "cc-1");
    let harness = s.harness.clone();
    let started = account.clone();
    let start = tokio::spawn(async move { harness.child(&started).await });
    let pid = signals.seen("started").await;
    fate.befall(&h, CC, "cc-1").await;
    signals.go();
    let started = match end {
        End::CallerGone => {
            signals.seen("wrote").await;
            start.abort();
            assert!(start.await.unwrap_err().is_cancelled());
            None
        }
        _ => Some(start.await.unwrap()),
    };
    if let Some(started) = &started {
        let said = started.as_ref().err().map(|e| e.to_string());
        let removed = "harness error: account `cc-1` was removed during its harness start";
        match (fate, end) {
            (Fate::Stays, End::Answers) => assert_eq!(said, None, "{case}"),
            (Fate::Stays, _) => assert!(!said.unwrap().contains("removed"), "{case}"),
            _ => assert_eq!(said.as_deref(), Some(removed), "{case}"),
        }
    }
    let left = fate != Fate::Removed;
    if end == End::CallerGone {
        ended(&pid).await;
        deleted(&h, CC, "cc-1").await;
    }
    assert_eq!(home.join("late/file").exists(), left, "{case}");
    assert_eq!(home.exists(), left, "{case}");
    let caps = s.pool.prompt_caps().get("cc-1").is_some();
    if fate == Fate::Stays && end == End::Answers {
        assert_eq!(s.harness.running().await, ["cc-1"], "{case}");
        assert!(caps, "{case}");
        let again = s.harness.child(&account).await.unwrap();
        assert!(Arc::ptr_eq(&again, &started.unwrap().unwrap()), "{case}");
        s.harness.stop("cc-1").await;
    } else {
        assert!(s.harness.running().await.is_empty(), "{case}");
        assert!(!caps, "{case}");
    }
    ended(&pid).await;
}

#[tokio::test]
async fn a_harness_that_starts_during_a_removal_ends_with_its_account() {
    for end in [End::Answers, End::Exits, End::CallerGone] {
        a_cold_start(end, Fate::Removed).await;
    }
}

#[tokio::test]
async fn a_harness_of_an_account_edited_out_ends_and_its_home_stays() {
    a_cold_start(End::Answers, Fate::EditedOut).await;
    a_cold_start(End::Exits, Fate::EditedOut).await;
}

#[tokio::test]
async fn a_harness_of_an_account_that_stays_is_kept() {
    a_cold_start(End::Answers, Fate::Stays).await;
    a_cold_start(End::Exits, Fate::Stays).await;
}

/// The router flags an account whose start says it needs a sign-in, so a start
/// must not say that of an account that is gone.
#[tokio::test]
async fn a_refused_renewal_says_nothing_of_a_removed_account() {
    let h = harness().await;
    let s = h.services.clone();
    let (base, google) = HeldServer::start(400, json!({"error": "invalid_grant"})).await;
    update(&h, |c| c.signin.antigravity = Some(oauth_client(&base)));
    let expired = OAuthCredential {
        expires_at: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
        ..credential()
    };
    store_vault_credential(&s.db, &s.vault, ID, &expired).unwrap();
    let (harness, account) = (s.harness.clone(), account(&h, ID));
    let start = tokio::spawn(async move { harness.child(&account).await.map(|_| ()) });
    google.asked(1).await;
    // Seen before the removal reaches the credential.
    Fate::EditedOut.befall(&h, AG, ID).await;
    google.open.send_replace(true);
    let said = start.await.unwrap().unwrap_err().to_string();
    let removed = format!("account `{ID}` was removed during its harness start");
    assert!(said.contains(&removed), "{said}");
}

/// A harness that is being retired is in nobody's list any more, and may write
/// as it ends.
#[tokio::test]
async fn a_harness_retired_during_a_removal_leaves_no_home() {
    for idle in [false, true] {
        until_it_counts(|| async move {
            let h = harness().await;
            let s = &h.services;
            let signals = Signals::new();
            let writes = format!("{} {WRITES} {}", signals.held(), signals.says("wrote"));
            let script = format!(
                "trap \"{}\" TERM; read -r _; {INITIALIZED} while :; do sleep 0.02; done",
                format!("{writes} exit 0")
                    .replace('"', "\\\"")
                    .replace('$', "\\$")
            );
            update(&h, |c| {
                c.harness.binaries.insert(CC, sh(script));
            });
            let child = s.harness.child(&account(&h, "cc-1")).await.unwrap();
            let retire = retire(&h, idle, child);
            if !signals.seen_before_end("started", &retire).await {
                assert!(retire.await.unwrap(), "not retired, idle: {idle}");
                return false;
            }
            Fate::Removed.befall(&h, CC, "cc-1").await;
            signals.go();
            assert!(retire.await.unwrap());
            assert!(!home_of(&h, CC, "cc-1").exists(), "idle: {idle}");
            signals.at("wrote").exists()
        })
        .await;
    }
}

/// Runs `round` until its script did what the test is about, as the round says.
/// A script asked to end is killed after a while, on a busy machine perhaps
/// before its trap ran or before it wrote: such a round proves nothing.
async fn until_it_counts<F: Future<Output = bool>>(round: impl Fn() -> F) {
    for _ in 0..20 {
        if round().await {
            return;
        }
    }
    panic!("the script was killed too early in every round");
}

/// Retires the harness `child` of `cc-1`, by the idle sweep or before a turn.
fn retire(h: &Harness, idle: bool, child: Arc<AcpChild>) -> JoinHandle<bool> {
    let harness = h.services.harness.clone();
    tokio::spawn(async move {
        if idle {
            harness.prune_idle_harnesses(Duration::ZERO).await == 1
        } else {
            harness.retire_if_idle("cc-1", &child).await
        }
    })
}

/// A harness that does not end when it is asked to, and writes into its home
/// after `go`. Its pid is in `pid`.
async fn stubborn_harness(
    h: &Harness,
    signals: &Signals,
    provider: SubscriptionProvider,
    id: &str,
) -> Arc<AcpChild> {
    let writes = format!(
        "if [ -e '{}' ]; then {WRITES} {} fi;",
        signals.at("go").display(),
        signals.says("wrote")
    );
    let script = format!(
        "trap \"{}\" TERM; {} read -r _; {INITIALIZED} {}",
        signals.says("stopping"),
        signals.pid(),
        signals.stubborn(&writes)
    );
    update(h, |c| {
        c.harness.binaries.insert(provider, sh(script));
    });
    h.services.harness.child(&account(h, id)).await.unwrap()
}

/// The client whose turn retires the harness hangs up while the harness is
/// ending, and a session still holds it.
#[tokio::test]
async fn a_retired_harness_ends_before_its_home_goes_though_its_caller_left() {
    for idle in [false, true] {
        until_it_counts(|| async move {
            let h = harness().await;
            let signals = Signals::new();
            let held = stubborn_harness(&h, &signals, CC, "cc-1").await;
            let pid = signals.seen("pid").await;
            let retire = retire(&h, idle, held.clone());
            if !signals.seen_before_end("stopping", &retire).await {
                assert!(retire.await.unwrap(), "not retired, idle: {idle}");
                return false;
            }
            Fate::Removed.befall(&h, CC, "cc-1").await;
            retire.abort();
            let _ = retire.await;
            signals.go();
            ended(&pid).await;
            deleted(&h, CC, "cc-1").await;
            drop(held);
            signals.at("wrote").exists()
        })
        .await;
    }
}

/// The router's own shutdown waits for a harness that is already being ended,
/// and is not hung up by it.
#[tokio::test]
async fn a_shutdown_leaves_no_harness_that_was_being_ended() {
    for stopped in [false, true] {
        until_it_counts(|| async move {
            let h = harness().await;
            let signals = Signals::new();
            let held = stubborn_harness(&h, &signals, CC, "cc-1").await;
            let pid = signals.seen("pid").await;
            let ending = if stopped {
                let harness = h.services.harness.clone();
                tokio::spawn(async move {
                    harness.stop("cc-1").await;
                    true
                })
            } else {
                retire(&h, false, held.clone())
            };
            if !signals.seen_before_end("stopping", &ending).await {
                assert!(ending.await.unwrap(), "not retired");
                return false;
            }
            ending.abort();
            let shutdown = h.services.harness.shutdown();
            tokio::time::timeout(Duration::from_secs(60), shutdown)
                .await
                .expect("the shutdown hangs");
            assert!(!runs(&pid), "stopped: {stopped}");
            drop(held);
            true
        })
        .await;
    }
}

/// The client that removes the account hangs up while its login is ending.
#[tokio::test]
async fn a_removal_goes_on_though_its_caller_left() {
    until_it_counts(|| async {
        let h = harness().await;
        add_muse(&h, MUSE_ID);
        let login = Signals::new();
        let script = format!(
            "trap \"{}\" TERM; {} {URL} {}",
            login.says("stopping"),
            login.pid(),
            login.stubborn("")
        );
        muse_script(&h, MUSE_ID, "login", &script);
        start_login(&h, again()).await;
        let signals = Signals::new();
        let held = stubborn_harness(&h, &signals, MUSE, MUSE_ID).await;
        let pids = [login.seen("pid").await, signals.seen("pid").await];
        let control = h.services.control.clone();
        let removal = json!({"account_id": MUSE_ID});
        let removal = tokio::spawn(async move { control.account_remove(removal).await });
        if !login.seen_before_end("stopping", &removal).await {
            removal.await.unwrap().unwrap();
            return false;
        }
        removal.abort();
        match removal.await {
            Ok(removed) => drop(removed.unwrap()),
            Err(e) => assert!(e.is_cancelled(), "{e}"),
        }
        for pid in pids {
            ended(&pid).await;
        }
        assert!(h.services.harness.running().await.is_empty());
        deleted(&h, MUSE, MUSE_ID).await;
        drop(held);
        true
    })
    .await;
}

/// Runs its closure once the account's row is gone and its locks are cleared,
/// which is just before what else is known of it is deleted.
struct OnceTheRowIsGone<F>(String, F);

impl<F: Fn() + Send + Sync> LockObserver for OnceTheRowIsGone<F> {
    fn on_change(&self, change: LockChange<'_>) {
        if matches!(change, LockChange::PrefixCleared { prefix } if prefix == self.0) {
            (self.1)();
        }
    }
}

impl<F: Fn() + Send + Sync + 'static> OnceTheRowIsGone<F> {
    fn watch(h: &Harness, id: &str, then: F) {
        let watch = Self(format!("{}:", account_key(id)), then);
        h.services.pool.locks().add_observer(Arc::new(watch));
    }
}

/// Storage fails halfway. A second removal would find no account, so this one
/// must see to the harness and the home.
#[tokio::test]
async fn a_storage_error_leaves_neither_harness_nor_home() {
    for table in ["account_health", "discovered_models"] {
        let h = harness().await;
        let script = format!("{INITIALIZED} cat > /dev/null");
        update(&h, |c| {
            c.harness.binaries.insert(CC, sh(script));
        });
        let held = h.services.harness.child(&account(&h, "cc-1")).await;
        let db = DataLayout::of(h.services.harness.data_dir()).db_path();
        OnceTheRowIsGone::watch(&h, "cc-1", move || {
            let db = rusqlite::Connection::open(&db).unwrap();
            db.execute_batch(&format!("DROP TABLE {table}")).unwrap();
        });
        let removal = json!({"account_id": "cc-1"});
        let removal = h.services.control.account_remove(removal).await;
        let said = removal.unwrap_err().to_string();
        assert_eq!(said, "storage operation failed", "{table}");
        assert!(h.services.harness.running().await.is_empty(), "{table}");
        assert!(!held.unwrap().is_alive(), "{table}");
        assert!(!home_of(&h, CC, "cc-1").exists(), "{table}");
    }
}

/// A harness prepared for an account that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_home_is_prepared_for_a_removed_account() {
    let h = harness().await;
    let s = h.services.clone();
    let account = account(&h, "cc-1");
    // Removed while it waits for its turn, then before it asks.
    let turn = Turn::of("cc-1");
    let (harness, waiting) = (s.harness.clone(), account.clone());
    let prepared = tokio::task::spawn_blocking(move || harness.prepare_home(&waiting));
    tokio::time::sleep(GRACE).await;
    Fate::EditedOut.befall(&h, CC, "cc-1").await;
    s.db.delete_account("cc-1").unwrap();
    turn.release();
    for prepared in [prepared.await.unwrap(), s.harness.prepare_home(&account)] {
        let said = prepared.unwrap_err().to_string();
        assert!(said.contains("was removed"), "{said}");
        assert!(!home_of(&h, CC, "cc-1").exists());
    }
}

/// Adds the Muse account `id`, whose CLI is `sh`: `muse login` runs the script
/// `login` in the account's home, `muse usage` the script `usage`.
fn add_muse(h: &Harness, id: &str) {
    update(h, |c| {
        c.accounts.push(AccountConfig {
            id: id.into(),
            provider: MUSE,
            label: "Laptop".into(),
            enabled: true,
            http_oauth_enabled: false,
            plan_tier: String::new(),
            priority: 0,
            weight: 1,
        });
        let sh = HarnessBinary {
            path: "sh".into(),
            args: vec![],
        };
        c.harness.binaries.insert(MUSE, sh);
    });
    let db = &h.services.db;
    db.upsert_account(id, MUSE, "Laptop", "active").unwrap();
}

/// The script behind `muse <command>` of account `id`.
fn muse_script(h: &Harness, id: &str, command: &str, script: &str) {
    let home = home_of(h, MUSE, id);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(command), script).unwrap();
}

/// A poll that runs a command in the home: `muse usage`, or Antigravity's
/// status command.
async fn a_poll_by_command(provider: SubscriptionProvider, end: End, fate: Fate) {
    let case = format!("{provider}, {end:?}, {fate:?}");
    let h = harness().await;
    let signals = Signals::new();
    let then = match end {
        End::Answers => r#"echo '{"five_hour": {"used_percent": 20}}'"#.into(),
        End::Exits => "exit 1".into(),
        End::CallerGone | End::TimesOut => {
            format!("{} exec sleep 600", signals.says("wrote"))
        }
    };
    let script = format!("{} {WRITES} {then}", signals.held());
    let id = if provider == MUSE {
        add_muse(&h, MUSE_ID);
        muse_script(&h, MUSE_ID, "usage", &script);
        MUSE_ID
    } else {
        update(&h, |c| {
            c.pollers.antigravity_status_command = Some(sh(script));
        });
        ID
    };
    let account = account(&h, id);
    let poller = h.services.poller.poller(provider).unwrap();
    let (polled, by) = (account.clone(), poller.clone());
    let poll = tokio::spawn(async move { by.poll(&polled, Some(&credential())).await });
    let pid = signals.seen("started").await;
    fate.befall(&h, provider, id).await;
    signals.go();
    match end {
        End::CallerGone => {
            signals.seen("wrote").await;
            poll.abort();
            assert!(poll.await.unwrap_err().is_cancelled());
        }
        End::TimesOut => {
            signals.seen("wrote").await;
            // Nothing else is under way: the clock jumps to its deadline.
            tokio::time::pause();
            let said = poll.await.unwrap().unwrap_err().to_string();
            tokio::time::resume();
            assert!(said.contains("timed out"), "{case}: {said}");
        }
        End::Answers | End::Exits => {
            let ok = poll.await.unwrap().is_ok();
            assert!(ok || end == End::Exits || fate != Fate::Stays, "{case}");
        }
    }
    let home = home_of(&h, provider, id);
    let left = fate != Fate::Removed;
    ended(&pid).await;
    if !left {
        deleted(&h, provider, id).await;
    }
    assert_eq!(home.join("late/file").exists(), left, "{case}");
    if fate == Fate::Removed {
        // One that begins now has no home to run in, and makes none.
        assert!(poller.poll(&account, Some(&credential())).await.is_err());
        assert!(!home.exists(), "{case}");
    }
}

const COMMANDS: [SubscriptionProvider; 2] = [MUSE, AG];

#[tokio::test]
async fn a_command_that_ends_after_the_removal_leaves_no_home() {
    for provider in COMMANDS {
        for end in [End::Answers, End::Exits, End::CallerGone, End::TimesOut] {
            a_poll_by_command(provider, end, Fate::Removed).await;
        }
    }
}

#[tokio::test]
async fn a_command_of_an_account_that_is_not_removed_keeps_its_home() {
    for provider in COMMANDS {
        for fate in [Fate::EditedOut, Fate::Stays] {
            for end in [End::Answers, End::CallerGone] {
                a_poll_by_command(provider, end, fate).await;
            }
        }
    }
}

/// A poll that starts after the removal, with no other work beside it.
#[tokio::test]
async fn a_poll_of_a_removed_account_makes_no_home() {
    let h = harness().await;
    add_muse(&h, MUSE_ID);
    update(&h, |c| {
        c.pollers.antigravity_status_command = Some(sh("exit 1".into()));
    });
    for (provider, id) in [(MUSE, MUSE_ID), (AG, ID)] {
        let account = account(&h, id);
        // Its row is still there: the cleanup is not what this is about.
        Fate::EditedOut.befall(&h, provider, id).await;
        let poller = h.services.poller.poller(provider).unwrap();
        assert!(poller.poll(&account, Some(&credential())).await.is_err());
        assert!(!home_of(&h, provider, id).exists(), "{provider}");
    }
}

/// Work that comes too late to begin deletes nothing: the id may be a new
/// account's by now, whose login has the home and is not stored yet.
#[tokio::test]
async fn work_turned_away_leaves_a_new_accounts_home_alone() {
    let h = harness().await;
    add_muse(&h, MUSE_ID);
    update(&h, |c| {
        c.pollers.antigravity_status_command = Some(sh("exit 1".into()));
    });
    for (provider, id) in [(MUSE, MUSE_ID), (AG, ID), (CC, "cc-1")] {
        let account = account(&h, id);
        Fate::Removed.befall(&h, provider, id).await;
        let credential_file = home_of(&h, MUSE, id).join(".muse/credentials.json");
        std::fs::create_dir_all(credential_file.parent().unwrap()).unwrap();
        std::fs::write(&credential_file, "new").unwrap();
        if provider != CC {
            let poller = h.services.poller.poller(provider).unwrap();
            assert!(poller.poll(&account, Some(&credential())).await.is_err());
        }
        assert!(h.services.harness.child(&account).await.is_err());
        // Long enough for a delete in the background.
        tokio::time::sleep(GRACE).await;
        assert!(credential_file.exists(), "{provider}");
    }
}

/// A sign-in manager whose `muse login` is `sh -c script`.
fn muse_logins(h: &Harness, script: String) -> Arc<SigninManager> {
    let settings = SigninSettings {
        muse_login_args: vec!["-c".into(), script],
        ..Default::default()
    };
    let s = &h.services;
    Arc::new(SigninManager::new(
        s.config.clone(),
        s.db.clone(),
        s.vault.clone(),
        s.pool.clone(),
        s.harness.data_dir(),
        OutboundClient::new(Duration::from_secs(10)),
        settings,
        PollerRegistry::new(),
    ))
}

const WORK_ID: &str = "muse-work";

/// The old login of the account "work" is still held by its completion when
/// the account is removed and one is added under the same name.
#[tokio::test]
async fn an_old_login_does_not_delete_the_home_of_a_new_account() {
    let h = harness().await;
    add_muse(&h, WORK_ID);
    let (old, new) = (Signals::new(), Signals::new());
    let script = format!(
        "{URL} if mkdir '{}' 2>/dev/null; then {} exit 1; fi; {WRITES} {}",
        old.at("first").display(),
        old.held(),
        new.says("wrote")
    );
    let logins = muse_logins(&h, script);
    let flow = logins.start(MUSE, "", Some(WORK_ID)).await.unwrap();
    old.seen("started").await;
    let by = logins.clone();
    let complete = tokio::spawn(async move { by.complete_signin(&flow.flow_id, "").await });
    none_pending(&logins).await;
    Fate::Removed.befall(&h, MUSE, WORK_ID).await;

    let fresh = logins.start(MUSE, "Work", None).await.unwrap();
    new.seen("wrote").await;
    old.go();
    let said = complete.await.unwrap().unwrap_err().to_string();
    assert!(said.contains("was removed during its sign-in"), "{said}");
    let done = logins.complete_signin(&fresh.flow_id, "").await.unwrap();
    let id = done.account_id.as_str();
    let file = home_of(&h, MUSE, id).join(".muse/credentials.json");
    assert!(file.exists(), "the new account's home was deleted");
    let s = &h.services;
    let secret = s.db.account_credential_secret(&s.vault, id).unwrap();
    assert!(secret.is_some(), "the new account has no credential");
    assert_eq!(id, "muse-work-2");

    // The old one is all over, so its id is free again.
    logins.start(MUSE, "Work", None).await.unwrap();
    assert!(home_of(&h, MUSE, WORK_ID).exists());
}

/// A new account added while the old one's removal still has its home to
/// delete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_id_is_taken_until_its_removal_is_through() {
    let h = harness().await;
    add_muse(&h, WORK_ID);
    let logins = muse_logins(&h, format!("{URL} {WRITES} sleep 600"));
    let (reached, removing) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let released = Mutex::new(released);
    OnceTheRowIsGone::watch(&h, WORK_ID, move || {
        reached.send(()).unwrap();
        let _ = released.lock().recv();
    });
    let control = h.services.control.clone();
    let removal =
        tokio::spawn(async move { control.account_remove(json!({"account_id": WORK_ID})).await });
    tokio::task::spawn_blocking(move || removing.recv().unwrap())
        .await
        .unwrap();
    assert!(h.services.db.get_account(WORK_ID).unwrap().is_none());
    logins.start(MUSE, "Work", None).await.unwrap();
    release.send(()).unwrap();
    removal.await.unwrap().unwrap();
    assert!(home_of(&h, MUSE, "muse-work-2").exists());
    assert!(!home_of(&h, MUSE, WORK_ID).exists());
}

// ------------------------------------------------------------ Muse's own login

const URL: &str = "echo 'open https://example.invalid/device and enter code: WXYZ-1234';";

/// `POST /api/accounts/signin/<step>`: the HTTP status and the body.
async fn signin(app: axum::Router, step: &str, body: Value) -> (u16, String) {
    let uri = format!("/api/accounts/signin/{step}");
    let r = send(&app, json_req("POST", &uri, body, &[])).await;
    (r.status.as_u16(), r.text)
}

async fn start_login(h: &Harness, body: Value) -> String {
    let (status, text) = signin(h.app.clone(), "start", body).await;
    assert_eq!(status, 200, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    v["flow_id"].as_str().unwrap().to_string()
}

/// Waits until no sign-in waits to be completed: one that is being completed
/// is not among them.
async fn none_pending(signin: &SigninManager) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while signin.pending().await > 0 {
        assert!(std::time::Instant::now() < deadline, "never completed");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn again() -> Value {
    json!({"provider": "muse", "account_id": MUSE_ID})
}

fn assert_removed_during(answer: (u16, String), id: &str) {
    let (status, text) = answer;
    let said = format!("sign-in error: account `{id}` was removed during its sign-in");
    assert_eq!(status, 409, "{text}");
    assert!(text.contains(&said) && text.contains("conflict"), "{text}");
}

#[tokio::test]
async fn a_removal_ends_the_login_that_waits_for_it() {
    let h = harness().await;
    add_muse(&h, MUSE_ID);
    let signals = Signals::new();
    let ends = format!("trap 'mkdir -p \"$HOME/late\"; exit 0' TERM; {URL}");
    let script = format!("{ends} {}", signals.held());
    muse_script(&h, MUSE_ID, "login", &script);
    let flow = start_login(&h, again()).await;
    let pid = signals.seen("started").await;
    assert_eq!(h.services.signin.pending().await, 1);
    Fate::Removed.befall(&h, MUSE, MUSE_ID).await;
    assert!(!runs(&pid), "the login outlived the removal");
    assert_eq!(h.services.signin.pending().await, 0);
    // Completed after the removal: the account is not found.
    let (status, text) = signin(h.app.clone(), "complete", json!({"flow_id": flow})).await;
    assert_eq!(status, 404, "{text}");
    assert!(!home_of(&h, MUSE, MUSE_ID).exists());
}

#[tokio::test]
async fn a_login_still_starting_ends_with_its_account() {
    for prints in [true, false] {
        let h = harness().await;
        add_muse(&h, MUSE_ID);
        let signals = Signals::new();
        let url = if prints { URL } else { "exit 0;" };
        let script = format!("{} {WRITES} {url} exec sleep 600", signals.held());
        muse_script(&h, MUSE_ID, "login", &script);
        let start = tokio::spawn(signin(h.app.clone(), "start", again()));
        let pid = signals.seen("started").await;
        Fate::Removed.befall(&h, MUSE, MUSE_ID).await;
        signals.go();
        assert_removed_during(start.await.unwrap(), MUSE_ID);
        assert!(!home_of(&h, MUSE, MUSE_ID).exists());
        assert_eq!(h.services.signin.pending().await, 0);
        ended(&pid).await;
    }
}

#[tokio::test]
async fn a_login_held_by_its_completion_ends_with_its_account() {
    for (then, hangs) in [
        ("exit 0", false),
        ("exit 1", false),
        ("exec sleep 600", true),
    ] {
        let h = harness().await;
        add_muse(&h, MUSE_ID);
        let signals = Signals::new();
        let script = format!(
            "{URL} {} {WRITES} {} {then}",
            signals.held(),
            signals.says("wrote")
        );
        muse_script(&h, MUSE_ID, "login", &script);
        let flow = start_login(&h, again()).await;
        let pid = signals.seen("started").await;
        let complete = signin(h.app.clone(), "complete", json!({"flow_id": flow}));
        let complete = tokio::spawn(complete);
        none_pending(&h.services.signin).await;
        Fate::Removed.befall(&h, MUSE, MUSE_ID).await;
        signals.go();
        signals.seen("wrote").await;
        if hangs {
            // Nothing else is under way: the clock jumps to its deadline.
            tokio::time::pause();
        }
        let answer = complete.await.unwrap();
        if hangs {
            tokio::time::resume();
        }
        assert_removed_during(answer, MUSE_ID);
        assert!(!home_of(&h, MUSE, MUSE_ID).exists(), "{then}");
        assert_eq!(h.services.signin.pending().await, 0, "{then}");
        ended(&pid).await;
    }
}

/// A new account's login has no account yet, so no removal is about it.
#[tokio::test]
async fn a_new_accounts_login_is_not_touched() {
    let h = harness().await;
    add_muse(&h, MUSE_ID);
    let signals = Signals::new();
    let script = format!("{URL} {} {WRITES}", signals.held());
    muse_script(&h, "muse-new", "login", &script);
    let flow = start_login(&h, json!({"provider": "muse", "label": "New"})).await;
    let pid = signals.seen("started").await;
    Fate::Removed.befall(&h, MUSE, MUSE_ID).await;
    assert!(runs(&pid));
    assert_eq!(h.services.signin.pending().await, 1);
    signals.go();
    let (status, text) = signin(h.app.clone(), "complete", json!({"flow_id": flow})).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(account(&h, "muse-new").label, "New");
    assert!(home_of(&h, MUSE, "muse-new").join("late/file").exists());
}

// ------------------------------------------------- homes without an account

/// Makes the home of `id` with a token in it, last changed two days ago.
fn leftover(h: &Harness, provider: SubscriptionProvider, id: &str) -> PathBuf {
    let home = home_of(h, provider, id);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("token"), "t").unwrap();
    for path in [home.join("token"), home.clone()] {
        let file = std::fs::File::open(path).unwrap();
        file.set_modified(SystemTime::now() - 48 * HOUR).unwrap();
    }
    home
}

fn sweep(h: &Harness) {
    let s = &h.services;
    let (dir, now) = (s.harness.data_dir(), SystemTime::now());
    sweep_ownerless_homes(&s.config, &s.db, dir, now, &|| false);
}

/// A new account's login in a home that an earlier one left behind.
#[tokio::test]
async fn a_new_login_in_an_old_home_is_not_swept_while_it_waits() {
    let h = harness().await;
    add_muse(&h, MUSE_ID);
    let signals = Signals::new();
    let logins = muse_logins(&h, format!("{URL} {} {WRITES}", signals.held()));
    let home = leftover(&h, MUSE, WORK_ID);
    let other = leftover(&h, MUSE, "muse-other");
    let flow = logins.start(MUSE, "Work", None).await.unwrap();
    signals.seen("started").await;
    sweep(&h);
    assert!(home.join("token").exists(), "swept under the login");
    assert!(!other.exists(), "the sweep did nothing");
    signals.go();
    let done = logins.complete_signin(&flow.flow_id, "").await.unwrap();
    assert_eq!(done.account_id, WORK_ID);
    assert!(home.join(".muse/credentials.json").exists());
}

#[tokio::test]
async fn a_storage_error_keeps_every_home() {
    let h = harness().await;
    let home = leftover(&h, MUSE, "muse-other");
    let path = DataLayout::of(h.services.harness.data_dir()).db_path();
    let db = rusqlite::Connection::open(path).unwrap();
    let rename = |from: &str, to: &str| {
        let sql = format!("ALTER TABLE {from} RENAME TO {to}");
        db.execute_batch(&sql).unwrap();
    };
    rename("accounts", "away");
    sweep(&h);
    assert!(home.join("token").exists());
    rename("away", "accounts");
    sweep(&h);
    assert!(!home.exists());
}

thread_local! {
    /// What this test's thread logged, while it listens.
    static LOGGED: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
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

/// The warnings of a sweep. One subscriber for the whole binary: a scoped one
/// can miss lines another test's thread logged first.
fn sweep_warnings(h: &Harness) -> Vec<String> {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(|| ThreadLog)
            .finish();
        tracing::subscriber::set_global_default(subscriber).unwrap();
    });
    LOGGED.set(Some(Vec::new()));
    sweep(h);
    let log = String::from_utf8(LOGGED.take().unwrap()).unwrap();
    let warnings = log.lines().filter(|l| l.contains("WARN"));
    warnings.map(str::to_string).collect()
}

#[tokio::test]
async fn a_config_error_and_a_storage_error_each_warn_once() {
    let h = harness().await;
    let home = leftover(&h, MUSE, "muse-other");
    let data_dir = h.services.harness.data_dir();
    let file = data_dir.parent().unwrap().join("pill-router.toml");
    let good = std::fs::read_to_string(&file).unwrap();
    let break_config = || std::fs::write(&file, format!("{good}\nsecret-value [")).unwrap();
    let one = |warnings: Vec<String>, which: &str, other: &str| {
        let [warning] = &warnings[..] else {
            panic!("not one warning: {warnings:?}");
        };
        assert!(
            warning.contains(which) && !warning.contains(other),
            "{warning}"
        );
        let inner = data_dir.display().to_string();
        for private in ["secret-value", common::PROVIDER_SECRET, &inner] {
            assert!(!warning.contains(private), "{warning}");
        }
    };

    break_config();
    one(sweep_warnings(&h), "cannot load the config", "in storage");
    assert!(sweep_warnings(&h).is_empty());

    std::fs::write(&file, &good).unwrap();
    let db = rusqlite::Connection::open(DataLayout::of(data_dir).db_path()).unwrap();
    db.execute_batch("ALTER TABLE accounts RENAME TO away")
        .unwrap();
    one(sweep_warnings(&h), "accounts in storage", "the config");
    assert!(sweep_warnings(&h).is_empty());

    break_config();
    assert!(sweep_warnings(&h).is_empty());
    assert!(home.join("token").exists());
}

// ------------------------------------------------------- re-sign-ins by OAuth

/// Answers every request alike, once opened, and lists them.
struct HeldServer {
    requests: watch::Sender<Vec<String>>,
    open: watch::Sender<bool>,
}

impl HeldServer {
    async fn start(status: u16, body: Value) -> (String, Arc<HeldServer>) {
        let server = Arc::new(HeldServer {
            requests: watch::Sender::new(Vec::new()),
            open: watch::Sender::new(false),
        });
        let this = server.clone();
        let app = axum::Router::new().fallback(move |r: axum::extract::Request| async move {
            let request = format!("{} {}", r.method(), r.uri().path());
            this.requests.send_modify(|seen| seen.push(request));
            let mut open = this.open.subscribe();
            open.wait_for(|open| *open).await.unwrap();
            let status = axum::http::StatusCode::from_u16(status).unwrap();
            (status, axum::Json(body.clone()))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, server)
    }

    async fn asked(&self, n: usize) {
        let mut requests = self.requests.subscribe();
        tokio::time::timeout(
            Duration::from_secs(60),
            requests.wait_for(|seen| seen.len() >= n),
        )
        .await
        .expect("never asked")
        .unwrap();
    }
}

fn oauth_client(base: &str) -> SigninProviderConfig {
    SigninProviderConfig {
        client_id: Some("cid".into()),
        client_secret: Some("test-client-secret".into()),
        token_url: Some(format!("{base}/token")),
        ..Default::default()
    }
}

/// The callback URL that ends the sign-in begun at `auth_url`.
fn callback(auth_url: &str) -> String {
    let (_, state) = auth_url.rsplit_once("&state=").unwrap();
    format!("http://localhost:51121/oauth-callback?code=c&state={state}")
}

#[tokio::test]
async fn completing_a_sign_in_of_a_removed_account_is_never_an_upstream_error() {
    for mid_exchange in [false, true] {
        let h = harness().await;
        // An upstream error, were it the answer.
        let (base, google) = HeldServer::start(400, json!({"error": "invalid_grant"})).await;
        update(&h, |c| c.signin.antigravity = Some(oauth_client(&base)));
        let flow = start_login(&h, json!({"provider": "antigravity", "account_id": ID})).await;
        let complete = json!({"flow_id": flow, "input": "c"});
        let complete = signin(h.app.clone(), "complete", complete);
        if mid_exchange {
            let complete = tokio::spawn(complete);
            google.asked(1).await;
            remove(&h).await;
            google.open.send_replace(true);
            assert_removed_during(complete.await.unwrap(), ID);
        } else {
            remove(&h).await;
            google.open.send_replace(true);
            let (status, text) = complete.await;
            assert_eq!(status, 404, "{text}");
            assert!(google.requests.borrow().is_empty(), "the code was sent");
        }
    }
}

/// Removed during the first probe, here by the status command.
#[tokio::test]
async fn a_sign_in_whose_account_was_removed_is_a_conflict() {
    let h = harness().await;
    let tokens = json!({"access_token": "at-2", "refresh_token": "rt-2", "expires_in": 3600});
    let (base, google) = HeldServer::start(200, tokens).await;
    google.open.send_replace(true);
    let signals = Signals::new();
    let status = sh(format!("{} echo '{{}}'", signals.held()));
    update(&h, |c| {
        c.signin.antigravity = Some(oauth_client(&base));
        c.pollers.antigravity_status_command = Some(status);
    });
    let flow = start_login(&h, json!({"provider": "antigravity", "account_id": ID})).await;
    let complete = json!({"flow_id": flow, "input": "c"});
    let complete = tokio::spawn(signin(h.app.clone(), "complete", complete));
    signals.seen("started").await;
    remove(&h).await;
    signals.go();
    assert_removed_during(complete.await.unwrap(), ID);
    assert!(!home(&h).exists());
}

/// Everything a re-sign-in stores waits for the account's turn, and none of it
/// is stored once the account is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_re_sign_in_stores_all_of_it_in_its_turn_or_nothing() {
    for removed in [true, false] {
        let h = harness().await;
        let s = h.services.clone();
        // Another identity, with an email.
        let tokens = json!({
            "access_token": "at-2", "refresh_token": "rt-2", "expires_in": 3600,
            "account_id": "id-2", "account": {"email_address": "someone@example.com"},
        });
        let (base, google) = HeldServer::start(200, tokens).await;
        let old = OAuthCredential {
            account_ref: Some("id-1".into()),
            ..credential()
        };
        store_vault_credential(&s.db, &s.vault, ID, &old).unwrap();
        write_token_file(&h);
        s.db.set_account_meta(ID, META_PROJECT_ID, "p-1").unwrap();
        s.db.set_account_meta(ID, META_ORG_REF, "org-1").unwrap();
        s.pool.orgs().set(ID, "org-1");
        let now = s.pool.now();
        let until = now + chrono::Duration::hours(1);
        let key = account_key(ID);
        let lock = |kind| {
            s.pool
                .locks()
                .observe_rejection(&key, kind, now, until, "auth")
        };
        lock(LockKind::Hard);
        let locked = || s.pool.locks().get(&key, now).is_some();
        let org = || s.db.account_meta(ID, META_ORG_REF).unwrap();
        let project = || s.db.account_meta(ID, META_PROJECT_ID).unwrap();
        let signin = signin_manager(&h, &base, PollerRegistry::new(), Arc::default());
        let flow = signin.start(AG, "", Some(ID)).await.unwrap();
        let complete = tokio::spawn(async move {
            let done = signin
                .complete_signin(&flow.flow_id, &callback(&flow.auth_url))
                .await;
            done.map(|r| r.email).map_err(|e| e.to_string())
        });
        google.asked(1).await;
        let turn = Turn::take();
        google.open.send_replace(true);
        tokio::time::sleep(GRACE).await;
        // It has the answer by now, but not its turn.
        assert_eq!(project().as_deref(), Some("p-1"));
        assert_eq!(org().as_deref(), Some("org-1"));
        assert_eq!(s.pool.orgs().get(ID).as_deref(), Some("org-1"));
        assert!(locked());
        if removed {
            remove_in_turn(&s);
        }
        let db = DataLayout::of(s.harness.data_dir()).db_path();
        let left = rows(&db);
        turn.release();
        let done = complete.await.unwrap();
        let file = std::fs::read_to_string(home(&h).join(ANTIGRAVITY_TOKEN_FILE)).unwrap();
        if removed {
            let said = done.unwrap_err();
            assert!(said.contains("was removed during its sign-in"), "{said}");
            assert_eq!(rows(&db), left);
            assert!(left[..6].iter().all(|(_, n)| *n == 0), "{left:?}");
            assert!(!file.contains("at-2"), "{file}");
            assert!(locked());
        } else {
            assert_eq!(done.unwrap().as_deref(), Some("someone@example.com"));
            assert_eq!((project(), org(), locked()), (None, None, false));
            assert_eq!(s.pool.orgs().get(ID), None);
            assert!(file.contains("at-2") && !file.contains("p-1"), "{file}");
        }
    }
}

/// The account goes between the sign-in's last status write and its end: the
/// plan is written in between, which waits for the config's own lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sign_in_is_not_announced_for_an_account_removed_at_its_end() {
    let h = harness().await;
    let s = h.services.clone();
    store_vault_credential(&s.db, &s.vault, ID, &credential()).unwrap();
    let poller = Arc::new(GatedPoller {
        held: 1,
        reply: Reply::Full,
        asked: watch::Sender::new(0),
        open: watch::Sender::new(false),
    });
    let pollers = PollerRegistry::from([(AG, poller.clone() as Arc<dyn QuotaPoller>)]);
    let signed_in = Arc::new(AtomicBool::new(false));
    let base = token_endpoint().await;
    let signin = signin_manager(&h, &base, pollers, signed_in.clone());
    let flow = signin.start(AG, "", Some(ID)).await.unwrap();
    let complete = tokio::spawn(async move {
        let callback = format!("{}&hd=workspace.example.invalid", callback(&flow.auth_url));
        let done = signin.complete_signin(&flow.flow_id, &callback).await;
        done.map(|_| ()).map_err(|e| e.to_string())
    });
    poller.asked().await;
    let (holds, held) = mpsc::channel();
    let services = s.clone();
    let removal = std::thread::spawn(move || {
        let pending = || {
            let key = pill_router_acp::account_identity::META_WORKSPACE_TIER_PENDING;
            services.db.account_meta(ID, key).unwrap().is_some()
        };
        services.config.update(|c| {
            holds.send(()).unwrap();
            // The sign-in is past its last status write.
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            while !pending() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(pending(), "never got to the plan");
            c.accounts.retain(|a| a.id != ID);
            Ok(())
        })
    });
    held.recv().unwrap();
    poller.open.send_replace(true);
    let said = complete.await.unwrap().unwrap_err();
    removal.join().unwrap().unwrap();
    assert!(said.contains("was removed during its sign-in"), "{said}");
    assert!(!signed_in.load(Ordering::SeqCst));
    let alerts = ActivityQuery {
        kind: Some(ActivityEventKind::SigninAlert),
        ..Default::default()
    };
    let alerts = s.db.query_activity_events(&alerts).unwrap().events;
    assert!(alerts.is_empty(), "{alerts:?}");
}

/// The renewal makes the home in the account's turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renewal_makes_the_home_only_in_its_turn() {
    let h = harness().await;
    assert!(!home(&h).exists());
    let turn = Turn::take();
    let harness = h.services.harness.clone();
    let renewal = tokio::spawn(async move { harness.antigravity_token_rejected(ID, "at").await });
    tokio::time::sleep(GRACE).await;
    assert!(!home(&h).exists(), "the renewal did not wait for its turn");
    turn.release();
    renewal.await.unwrap().unwrap();
    assert!(home(&h).exists());
}

// ---------------------------------------------------------- other late writers

#[tokio::test]
async fn a_model_list_that_comes_after_the_removal_is_not_stored() {
    for removed in [true, false] {
        let h = harness().await;
        let s = h.services.clone();
        let listed = |id: &str| {
            let of = s.pool.catalog().discovered();
            of.iter().filter(|m| m.source_id == id).count()
        };
        // Over HTTP.
        let models = json!({"data": [{"id": "claude-opus-5-5"}]});
        let (base, provider) = HeldServer::start(200, models).await;
        update(&h, |c| c.pollers.anthropic_base_url = base);
        // By the account's own server.
        let poller = Arc::new(GatedPoller {
            held: 1,
            reply: Reply::Full,
            asked: watch::Sender::new(0),
            open: watch::Sender::new(false),
        });
        let pollers = PollerRegistry::from([(AG, poller.clone() as Arc<dyn QuotaPoller>)]);
        let lp = PollerLoop::new(
            s.config.clone(),
            s.pool.clone(),
            s.db.clone(),
            s.vault.clone(),
            pollers,
        );
        let sync = CatalogSync::new(
            s.config.clone(),
            s.db.clone(),
            s.pool.clone(),
            s.vault.clone(),
            Arc::new(lp),
        );
        let pass = tokio::spawn(async move { sync.refresh(&RefreshScope::default()).await });
        provider.asked(1).await;
        poller.asked().await;
        if removed {
            remove(&h).await;
            remove_id(&h, "cc-1").await;
        }
        provider.open.send_replace(true);
        poller.open.send_replace(true);
        let summary = pass.await.unwrap().unwrap();
        assert_eq!(
            (listed("cc-1"), listed(ID)),
            if removed { (0, 0) } else { (1, 2) }
        );
        let db = DataLayout::of(s.harness.data_dir()).db_path();
        for id in ["cc-1", ID] {
            let (table, n) = rows_of(&db, id)[5];
            assert_eq!((table, n > 0), ("discovered_models", !removed), "{id}");
            let failed = summary.errors.iter().any(|e| e.source_id == id);
            assert_eq!(failed, removed, "{id}: {summary:?}");
        }
    }
}

#[tokio::test]
async fn an_organization_looked_up_after_the_removal_is_not_stored() {
    for removed in [true, false] {
        let h = harness().await;
        let s = h.services.clone();
        let answer = json!({"organization": {"uuid": "org-1"}, "result": "reset"});
        let (base, provider) = HeldServer::start(200, answer).await;
        update(&h, |c| c.pollers.anthropic_base_url = base);
        let redeemer = AnthropicRedeemer::new(
            OutboundClient::new(Duration::from_secs(10)),
            s.config.clone(),
            s.db.clone(),
            s.vault.clone(),
        )
        .with_orgs(s.pool.orgs().clone());
        let account = account(&h, "cc-1");
        let grant = json!({
            "id": "cc-1:g", "account_id": "cc-1", "provider": "claude_code",
            "scope": {"type": "all_models"}, "clears": ["five_hour"],
        });
        let grant = serde_json::from_value(grant).unwrap();
        let redeem = tokio::spawn(async move { redeemer.redeem(&account, &grant, "rdm_1").await });
        provider.asked(1).await;
        if removed {
            remove_id(&h, "cc-1").await;
        }
        provider.open.send_replace(true);
        redeem.await.unwrap();
        let stored = s.db.account_meta("cc-1", META_ORG_REF).unwrap();
        let kept = (!removed).then(|| "org-1".to_string());
        assert_eq!((stored, s.pool.orgs().get("cc-1")), (kept.clone(), kept));
        // The reset itself still names the organization.
        let last = provider.requests.borrow().last().cloned().unwrap();
        assert_eq!(last, "POST /api/organizations/org-1/reset_rate_limits");
    }
}

/// Fails every probe, once opened.
struct GatedProber {
    asked: watch::Sender<bool>,
    open: watch::Sender<bool>,
}

#[async_trait]
impl Prober for GatedProber {
    fn supports(&self, _provider: SubscriptionProvider) -> bool {
        true
    }

    async fn probe(
        &self,
        _account: &AccountConfig,
        _models: ProbeModels,
        _allow: ModelFilter,
        _timeout: Duration,
    ) -> ProbeResult {
        self.asked.send_replace(true);
        let mut open = self.open.subscribe();
        open.wait_for(|open| *open).await.unwrap();
        ProbeResult::failed(chrono::Utc::now(), "QUOTA_EXHAUSTED", 1, None)
    }
}

#[tokio::test]
async fn a_probe_that_ends_after_the_removal_is_only_answered() {
    for removed in [true, false] {
        let h = harness().await;
        let s = h.services.clone();
        let prober = Arc::new(GatedProber {
            asked: watch::Sender::new(false),
            open: watch::Sender::new(false),
        });
        let (config, db, pool) = (s.config.clone(), s.db.clone(), s.pool.clone());
        let monitor = Arc::new(HealthMonitor::new(config, db, pool, prober.clone()));
        monitor.start_epoch(ID, s.pool.now()).unwrap();
        let probe = tokio::spawn(async move { monitor.probe_now(ID, TRIGGER_MANUAL).await });
        let mut asked = prober.asked.subscribe();
        asked.wait_for(|asked| *asked).await.unwrap();
        if removed {
            remove(&h).await;
        }
        let db = DataLayout::of(s.harness.data_dir()).db_path();
        let left = rows(&db);
        prober.open.send_replace(true);
        let (result, record) = probe.await.unwrap().unwrap();
        assert!(!result.ok && record.last_probe.is_some());
        let state = s.pool.health().state(ID);
        if removed {
            assert_eq!(rows(&db), left);
            assert_eq!(state, HealthState::Healthy, "an entry on the board");
        } else {
            assert_ne!(state, HealthState::Healthy);
            assert_eq!(s.db.account_health(ID).unwrap().unwrap().state, state);
        }
    }
}

#[tokio::test]
async fn a_removal_takes_the_account_off_the_health_board() {
    let h = harness().await;
    let board = h.services.pool.health();
    for id in [ID, "cc-1"] {
        board.set(id, HealthState::Broken, Some(HealthReason::NeverServed));
    }
    remove(&h).await;
    assert_eq!(board.get(ID), (HealthState::Healthy, None));
    assert_eq!(board.state("cc-1"), HealthState::Broken);
}
