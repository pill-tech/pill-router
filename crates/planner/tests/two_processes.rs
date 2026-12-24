//! Two processes on one database try the same banked reset, as during a hot
//! swap: neither may lose the other's try that may have gone through. Each
//! call to the provider is held by the test and answered when it says so.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use pill_router_core::config::AccountConfig;
use pill_router_core::events::{ActivityEventKind, ActivityQuery};
use pill_router_core::grants::{
    BankedGrant, GrantClears, GrantRedeemer, GrantScope, GrantStateProbe, RedeemOutcome,
};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::storage::{Database, RedemptionRecord, RedemptionStatus};
use pill_router_planner::jit::{RECHECK_FLOOR_SECS, UNCLEAR_HOLD_MAX_SECS};
use pill_router_planner::*;

const CODEX: SubscriptionProvider = SubscriptionProvider::Codex;

/// One data directory opened by two processes, as during a hot swap: the
/// first one gives the lock up, and both keep a connection of their own.
fn opened_twice() -> (tempfile::TempDir, Database, Database) {
    let dir = tempfile::tempdir().unwrap();
    let one = Database::open(dir.path()).unwrap();
    one.release_lock();
    let two = Database::open(dir.path()).unwrap();
    (dir, one, two)
}

/// What `next` gives, soon: a call that never comes fails the test.
async fn soon<T>(next: impl Future<Output = T>) -> T {
    let limit = std::time::Duration::from_secs(20);
    let got = tokio::time::timeout(limit, next).await;
    got.expect("nothing came within 20 s")
}

fn account() -> AccountConfig {
    AccountConfig {
        id: "a".into(),
        provider: CODEX,
        label: String::new(),
        enabled: true,
        http_oauth_enabled: false,
        plan_tier: String::new(),
        priority: 0,
        weight: 1,
    }
}

fn grant() -> BankedGrant {
    BankedGrant {
        id: "a:g".into(),
        account_id: "a".into(),
        provider: CODEX,
        label: String::new(),
        scope: GrantScope::AllModels,
        clears: vec![GrantClears::SevenDay],
        gives_back_weekly: false,
        restarts_week: true,
        requires_limit: false,
        starts_at: None,
        expires_at: None,
        cooldown_until: None,
        usable_now: true,
        paused: false,
        unavailable_reason: None,
        resets_left: 1,
    }
}

/// A call that reached the provider and waits for its answer.
struct Call {
    request_id: String,
    answer: oneshot::Sender<RedeemOutcome>,
}

struct Held(mpsc::UnboundedSender<Call>);

#[async_trait]
impl GrantRedeemer for Held {
    async fn redeem(&self, _: &AccountConfig, _: &BankedGrant, id: &str) -> RedeemOutcome {
        let (answer, answered) = oneshot::channel();
        let request_id = id.to_string();
        self.0.send(Call { request_id, answer }).ok().unwrap();
        answered.await.unwrap()
    }
}

/// Says that the reset is still there, once the test lets it.
struct HeldProbe(mpsc::UnboundedSender<oneshot::Sender<()>>);

#[async_trait]
impl GrantStateProbe for HeldProbe {
    async fn current_grant(
        &self,
        _: &AccountConfig,
        _: &str,
    ) -> pill_router_core::CoreResult<Option<BankedGrant>> {
        let (go, gone) = oneshot::channel();
        self.0.send(go).ok().unwrap();
        gone.await.unwrap();
        Ok(Some(grant()))
    }
}

/// One process: its own executor on the shared database.
struct Process {
    executor: Arc<RedemptionExecutor>,
    calls: mpsc::UnboundedReceiver<Call>,
}

/// A try whose call is out.
struct Try {
    call: Call,
    ends: JoinHandle<RedemptionRecord>,
}

impl Process {
    fn new(db: &Database) -> Self {
        Self::with(RedemptionExecutor::new(db.clone()))
    }

    fn with(executor: RedemptionExecutor) -> Self {
        let (tx, calls) = mpsc::unbounded_channel();
        Self {
            executor: Arc::new(executor.with_redeemer(CODEX, Arc::new(Held(tx)))),
            calls,
        }
    }

    /// A scheduler that resets through this process.
    async fn scheduler(&self) -> Arc<AutoConsumeScheduler> {
        let s = AutoConsumeScheduler::new(Arc::new(Empty), self.executor.clone(), None);
        // The first pass reads the ledger.
        s.preview(Utc::now()).await.unwrap();
        Arc::new(s)
    }

    /// Start a try, up to its call.
    async fn starts(&mut self) -> Try {
        let executor = self.executor.clone();
        let ends = tokio::spawn(async move {
            let r = executor.redeem(&account(), &grant(), "manual").await;
            r.unwrap()
        });
        let call = soon(self.calls.recv()).await.unwrap();
        Try { call, ends }
    }
}

impl Try {
    async fn ends(self, outcome: RedeemOutcome) -> RedemptionRecord {
        self.call.answer.send(outcome).unwrap();
        soon(self.ends).await.unwrap()
    }
}

fn unclear() -> RedeemOutcome {
    RedeemOutcome::Ambiguous {
        reason: "HTTP 503: busy".into(),
    }
}

fn no() -> RedeemOutcome {
    RedeemOutcome::Rejected {
        reason: "no_credit".into(),
    }
}

fn redeemed() -> RedeemOutcome {
    RedeemOutcome::Redeemed {
        detail: "already_redeemed".into(),
    }
}

/// The ways a try ends without changing anything.
fn changed_nothing() -> [RedeemOutcome; 2] {
    let reason = "x".to_string();
    [
        RedeemOutcome::Refused {
            reason: reason.clone(),
        },
        RedeemOutcome::NotSent { reason },
    ]
}

fn row(db: &Database, id: &str) -> RedemptionRecord {
    db.get_redemption(id).unwrap().unwrap()
}

/// How the activity log says the tries ended, oldest first.
fn logged(db: &Database) -> Vec<String> {
    let q = ActivityQuery {
        kind: Some(ActivityEventKind::ResetRedeemed),
        ..Default::default()
    };
    let mut events = db.query_activity_events(&q).unwrap().events;
    events.sort_by_key(|e| e.id);
    let outcome = |e: &pill_router_core::events::ActivityEvent| {
        e.detail.as_ref().unwrap()["outcome"]
            .as_str()
            .unwrap()
            .to_string()
    };
    events.iter().map(outcome).collect()
}

/// The first process is in its first try when the second one tries too and
/// gets no clear answer. The first then changes nothing: that settles only
/// itself.
#[tokio::test]
async fn a_try_that_changed_nothing_leaves_a_later_unclear_one() {
    for outcome in changed_nothing() {
        let what = format!("{outcome:?}");
        let (_dir, db, other) = opened_twice();
        let (mut one, mut two) = (Process::new(&db), Process::new(&other));
        let first = one.starts().await;
        let second = two.starts().await;
        let id = first.call.request_id.clone();
        assert_eq!(second.call.request_id, id, "{what}");
        let unclear = second.ends(unclear()).await;
        assert_eq!(unclear.status, RedemptionStatus::Ambiguous, "{what}");

        // The row is as the second try left it, and so is the answer.
        let got = first.ends(outcome).await;
        assert_eq!(got, unclear, "{what}");
        assert_eq!(row(&db, &id), unclear, "{what}");
        // Nothing says that no reset can have been used.
        assert_eq!(logged(&db), ["ambiguous"], "{what}");

        let next = one.starts().await;
        assert_eq!(next.call.request_id, id, "{what}");
        let done = next.ends(redeemed()).await;
        assert_eq!(done.status, RedemptionStatus::Redeemed, "{what}");
        assert_eq!(done.attempts, 3, "{what}");
    }
}

/// The same with the second try still out: the row stays that one's.
#[tokio::test]
async fn a_try_that_changed_nothing_leaves_one_that_is_still_out() {
    for outcome in changed_nothing() {
        for verdict in [redeemed(), unclear()] {
            let what = format!("{outcome:?}, {verdict:?}");
            let (_dir, db, other) = opened_twice();
            let (mut one, mut two) = (Process::new(&db), Process::new(&other));
            let first = one.starts().await;
            let second = two.starts().await;
            let id = first.call.request_id.clone();
            let got = first.ends(outcome.clone()).await;
            assert_eq!(got.status, RedemptionStatus::InFlight, "{what}");
            assert_eq!(got.attempts, 2, "{what}");
            assert_eq!(logged(&db), [""; 0], "{what}");

            let done = second.ends(verdict.clone()).await;
            assert_eq!(done.request_id, id, "{what}");
            assert_eq!(row(&db, &id), done, "{what}");
            assert_eq!(logged(&db).len(), 1, "{what}");
        }
    }
}

/// The first try gets no clear answer while the second one is out, which then
/// changes nothing: what the first one wrote stays.
#[tokio::test]
async fn a_try_that_changed_nothing_leaves_an_earlier_unclear_one() {
    for outcome in changed_nothing() {
        let what = format!("{outcome:?}");
        let (_dir, db, other) = opened_twice();
        let (mut one, mut two) = (Process::new(&db), Process::new(&other));
        let first = one.starts().await;
        let second = two.starts().await;
        let unclear = first.ends(unclear()).await;
        assert_eq!(unclear.status, RedemptionStatus::Ambiguous, "{what}");
        let got = second.ends(outcome).await;
        assert_eq!(got, unclear, "{what}");
        assert_eq!(logged(&db), ["ambiguous"], "{what}");
        let next = two.starts().await;
        assert_eq!(next.call.request_id, unclear.request_id, "{what}");
    }
}

/// Neither try went through, and the later one ends first. It cannot know how
/// the first one ends, so the row keeps waiting for an answer.
#[tokio::test]
async fn two_tries_that_changed_nothing_keep_the_request_id() {
    for outcome in changed_nothing() {
        let what = format!("{outcome:?}");
        let (_dir, db, other) = opened_twice();
        let (mut one, mut two) = (Process::new(&db), Process::new(&other));
        let first = one.starts().await;
        let started = row(&db, &first.call.request_id).updated_at;
        let second = two.starts().await;
        let kept = second.ends(outcome.clone()).await;
        assert_eq!(kept.status, RedemptionStatus::Ambiguous, "{what}");
        let last = LastTry::of(&kept);
        assert_eq!(last.earlier_try_at, Some(started), "{what}");
        assert_eq!(first.ends(outcome).await, kept, "{what}");
        let next = one.starts().await;
        assert_eq!(next.call.request_id, kept.request_id, "{what}");
    }
}

/// A provider that judged the reset settles it, whoever asked; a confirmed
/// one is final.
#[tokio::test]
async fn a_verdict_settles_the_row_for_both() {
    let (_dir, db, other) = opened_twice();
    let (mut one, mut two) = (Process::new(&db), Process::new(&other));
    let first = one.starts().await;
    let second = two.starts().await;
    let done = second.ends(redeemed()).await;
    let [refused, _] = changed_nothing();
    assert_eq!(first.ends(refused).await, done);
    assert_eq!(logged(&db), ["confirmed"]);

    let (_dir, db, other) = opened_twice();
    let (mut one, mut two) = (Process::new(&db), Process::new(&other));
    let first = one.starts().await;
    let second = two.starts().await;
    let judged = second.ends(no()).await;
    assert_eq!(judged.status, RedemptionStatus::Rejected);
    let [_, unsent] = changed_nothing();
    assert_eq!(first.ends(unsent).await, judged);
    let next = one.starts().await;
    assert_ne!(next.call.request_id, judged.request_id);
}

/// A fleet with nothing to plan: only the ledger matters.
struct Empty;

#[async_trait]
impl PlannerInputSource for Empty {
    async fn planner_input(
        &self,
        now: DateTime<Utc>,
    ) -> pill_router_core::CoreResult<PlannerInput> {
        Ok(PlannerInput::new(now))
    }
}

/// Reset by hand through `s`.
fn spend(s: &Arc<AutoConsumeScheduler>) -> JoinHandle<RedemptionRecord> {
    let s = s.clone();
    tokio::spawn(async move {
        let r = s.redeem_exclusive(&account(), &grant(), "manual").await;
        r.unwrap()
    })
}

/// Whether `s` holds the account `after` seconds from now.
fn held_in(s: &AutoConsumeScheduler, after: i64) -> bool {
    let now = Utc::now() + Duration::seconds(after);
    s.awaits_recheck("a", None, &Default::default(), now)
}

/// Whether `s` holds the account now for a try that may have gone through, as
/// a pass and the views see it once they read the ledger.
fn held_as_unclear(s: &AutoConsumeScheduler) -> bool {
    let now = Utc::now();
    let mut i = PlannerInput::new(now);
    s.apply_holds(&mut i, now);
    i.awaiting_recheck.get("a").is_some_and(|h| h.unclear)
}

/// A scheduler whose own try changed nothing keeps the account held while
/// the other process's try is out, as one that may go through, and lifts the
/// hold once that one was turned down.
#[tokio::test]
async fn the_account_is_held_while_the_other_try_is_out() {
    for outcome in changed_nothing() {
        let what = format!("{outcome:?}");
        let (_dir, db, other) = opened_twice();
        let (mut one, mut two) = (Process::new(&db), Process::new(&other));
        let scheduler = one.scheduler().await;
        let ends = spend(&scheduler);
        let call = soon(one.calls.recv()).await.unwrap();
        let first = Try { call, ends };
        let second = two.starts().await;
        let got = first.ends(outcome).await;
        assert_eq!(got.status, RedemptionStatus::InFlight, "{what}");

        let held = |after| held_in(&scheduler, after);
        // Longer than after a confirmed reset, before and after the ledger is
        // read again.
        assert!(held(RECHECK_FLOOR_SECS + 60), "{what}");
        assert!(!held(UNCLEAR_HOLD_MAX_SECS + 60), "{what}");
        scheduler.preview(Utc::now()).await.unwrap();
        assert!(held(RECHECK_FLOOR_SECS + 60), "{what}");

        second.ends(no()).await;
        scheduler.preview(Utc::now()).await.unwrap();
        assert!(!held(0), "{what}");
    }
}

/// The provider's "no" to one try says nothing about a newer one under the
/// same request, which may have gone through: the id is kept.
async fn late_no(still_out: bool) {
    let (_dir, db, other) = opened_twice();
    let (mut one, mut two) = (Process::new(&db), Process::new(&other));
    let first = one.starts().await;
    let second = two.starts().await;
    let id = first.call.request_id.clone();
    let kept = if still_out {
        let got = first.ends(no()).await;
        assert_eq!(got.status, RedemptionStatus::InFlight);
        assert_eq!(got.attempts, 2);
        assert_eq!(logged(&db), [""; 0]);
        second.ends(unclear()).await
    } else {
        let kept = second.ends(unclear()).await;
        assert_eq!(first.ends(no()).await, kept);
        kept
    };
    assert_eq!(kept.status, RedemptionStatus::Ambiguous, "{still_out}");
    assert_eq!(row(&db, &id), kept, "{still_out}");
    assert_eq!(logged(&db), ["ambiguous"], "{still_out}");
    let next = one.starts().await;
    assert_eq!(next.call.request_id, id, "{still_out}");
}

#[tokio::test]
async fn a_late_no_leaves_a_newer_unclear_try() {
    late_no(false).await;
}

/// The same while the newer one is still out.
#[tokio::test]
async fn a_late_no_leaves_a_newer_try_that_is_out() {
    late_no(true).await;
}

/// It does settle the tries before it.
#[tokio::test]
async fn a_no_settles_the_tries_before_it() {
    let (_dir, db, other) = opened_twice();
    let (mut one, mut two) = (Process::new(&db), Process::new(&other));
    let first = one.starts().await;
    let second = two.starts().await;
    let id = first.call.request_id.clone();
    assert_eq!(
        first.ends(unclear()).await.status,
        RedemptionStatus::Ambiguous
    );
    let judged = second.ends(no()).await;
    assert_eq!(judged.status, RedemptionStatus::Rejected);
    assert_eq!(logged(&db), ["ambiguous", "rejected"]);
    let next = one.starts().await;
    assert_ne!(next.call.request_id, id);
}

/// A try waits for the check before it is sent, and another process settles
/// the reset meanwhile, or even tries it again under a new id. Nothing is
/// sent under the settled one, and what holds the account goes on.
async fn settled_before_the_call(tried_again: bool) {
    let (_dir, db, other) = opened_twice();
    let (asks, mut asked) = mpsc::unbounded_channel();
    let probing = RedemptionExecutor::new(db.clone()).with_probe(Arc::new(HeldProbe(asks)));
    let (mut one, mut two) = (Process::with(probing), Process::new(&other));
    let first = two.starts().await.ends(unclear()).await;
    // The account's last reset, of another grant.
    db.insert_redemption("rdm_a:h_1", "a:h", "a", "manual")
        .unwrap();
    db.update_redemption("rdm_a:h_1", RedemptionStatus::Redeemed, "reset")
        .unwrap();
    let scheduler = one.scheduler().await;
    assert!(held_in(&scheduler, 0));

    let mut ends = spend(&scheduler);
    let go = soon(asked.recv()).await.unwrap();
    let judged = two.starts().await.ends(no()).await;
    assert_eq!(judged.status, RedemptionStatus::Rejected);
    assert_eq!(judged.request_id, first.request_id);
    let again = if tried_again {
        Some(two.starts().await)
    } else {
        None
    };
    go.send(()).unwrap();
    let got = tokio::select! {
        r = soon(&mut ends) => r.unwrap(),
        Some(call) = one.calls.recv() => panic!("{} was sent again", call.request_id),
    };
    assert_eq!(got, judged, "{tried_again}");
    assert_eq!(row(&db, &judged.request_id), judged, "{tried_again}");
    assert!(held_in(&scheduler, 0), "{tried_again}");
    if let Some(again) = again {
        let id = &again.call.request_id;
        assert_ne!(*id, judged.request_id);
        assert_eq!(row(&db, id).status, RedemptionStatus::InFlight);
    }
}

#[tokio::test]
async fn a_reset_settled_before_the_call_is_not_sent_again() {
    settled_before_the_call(false).await;
}

/// The same with the reset already tried under its new id.
#[tokio::test]
async fn a_reset_tried_again_before_the_call_is_not_sent_twice() {
    settled_before_the_call(true).await;
}

/// One process's try gets no clear answer after the other's was turned down
/// and the reset is tried under a new id. The settled row stays, without an
/// error, and the account is held for the try that may have gone through.
#[tokio::test]
async fn a_late_unclear_answer_leaves_a_settled_reset() {
    let (_dir, db, other) = opened_twice();
    let (mut one, mut two) = (Process::new(&db), Process::new(&other));
    let scheduler = one.scheduler().await;
    let ends = spend(&scheduler);
    let call = soon(one.calls.recv()).await.unwrap();
    let first = Try { call, ends };
    let judged = two.starts().await.ends(no()).await;
    assert_eq!(judged.request_id, first.call.request_id);
    assert_eq!(judged.status, RedemptionStatus::Rejected);
    let again = two.starts().await;
    assert_ne!(again.call.request_id, judged.request_id);

    assert_eq!(first.ends(unclear()).await, judged);
    assert_eq!(row(&db, &judged.request_id), judged);
    let open = row(&db, &again.call.request_id);
    assert_eq!(open.status, RedemptionStatus::InFlight);
    // The row does not say that this one may have gone through; the log does.
    assert_eq!(logged(&db), ["rejected", "ambiguous"]);
    assert!(held_as_unclear(&scheduler));
    assert!(!held_in(&scheduler, UNCLEAR_HOLD_MAX_SECS + 60));

    // The other one, seen in the ledger while it was out, is turned down too:
    // that says nothing about this one.
    again.ends(no()).await;
    assert!(held_as_unclear(&scheduler));
}

/// The same once the new id went through: no later try can settle the old
/// row, so it is not opened again.
#[tokio::test]
async fn a_late_unclear_answer_leaves_a_reset_used_under_a_new_id() {
    let (_dir, db, other) = opened_twice();
    let (mut one, mut two) = (Process::new(&db), Process::new(&other));
    let scheduler = one.scheduler().await;
    let ends = spend(&scheduler);
    let call = soon(one.calls.recv()).await.unwrap();
    let first = Try { call, ends };
    let judged = two.starts().await.ends(no()).await;
    let used = two.starts().await.ends(redeemed()).await;
    assert_ne!(used.request_id, judged.request_id);
    assert_eq!(used.status, RedemptionStatus::Redeemed);

    assert_eq!(first.ends(unclear()).await, judged);
    assert_eq!(row(&db, &judged.request_id), judged);
    assert_eq!(db.open_redemption_for_grant("a:g").unwrap(), None);
    assert_eq!(logged(&db), ["rejected", "confirmed", "ambiguous"]);
    assert!(held_as_unclear(&scheduler));
}
