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
    BankedGrant, GrantClears, GrantRedeemer, GrantScope, RedeemOutcome,
};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::storage::{Database, RedemptionRecord, RedemptionStatus};
use pill_router_planner::jit::{RECHECK_FLOOR_SECS, UNCLEAR_HOLD_MAX_SECS};
use pill_router_planner::*;

const CODEX: SubscriptionProvider = SubscriptionProvider::Codex;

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
        let (tx, calls) = mpsc::unbounded_channel();
        let executor = RedemptionExecutor::new(db.clone()).with_redeemer(CODEX, Arc::new(Held(tx)));
        Self {
            executor: Arc::new(executor),
            calls,
        }
    }

    /// Start a try, up to its call.
    async fn starts(&mut self) -> Try {
        let executor = self.executor.clone();
        let ends = tokio::spawn(async move {
            let r = executor.redeem(&account(), &grant(), "manual").await;
            r.unwrap()
        });
        let call = self.calls.recv().await.unwrap();
        Try { call, ends }
    }
}

impl Try {
    async fn ends(self, outcome: RedeemOutcome) -> RedemptionRecord {
        self.call.answer.send(outcome).unwrap();
        self.ends.await.unwrap()
    }
}

fn unclear() -> RedeemOutcome {
    RedeemOutcome::Ambiguous {
        reason: "HTTP 503: busy".into(),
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
        let db = Database::open_in_memory().unwrap();
        let (mut one, mut two) = (Process::new(&db), Process::new(&db));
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
            let db = Database::open_in_memory().unwrap();
            let (mut one, mut two) = (Process::new(&db), Process::new(&db));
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
        let db = Database::open_in_memory().unwrap();
        let (mut one, mut two) = (Process::new(&db), Process::new(&db));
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
        let db = Database::open_in_memory().unwrap();
        let (mut one, mut two) = (Process::new(&db), Process::new(&db));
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
    let db = Database::open_in_memory().unwrap();
    let (mut one, mut two) = (Process::new(&db), Process::new(&db));
    let first = one.starts().await;
    let second = two.starts().await;
    let done = second.ends(redeemed()).await;
    let [refused, _] = changed_nothing();
    assert_eq!(first.ends(refused).await, done);
    assert_eq!(logged(&db), ["confirmed"]);

    let db = Database::open_in_memory().unwrap();
    let (mut one, mut two) = (Process::new(&db), Process::new(&db));
    let first = one.starts().await;
    let second = two.starts().await;
    let no = RedeemOutcome::Rejected {
        reason: "no_credit".into(),
    };
    let judged = second.ends(no).await;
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

/// A scheduler whose own try changed nothing keeps the account held while
/// the other process's try is out, as one that may go through, and lifts the
/// hold once that one was turned down.
#[tokio::test]
async fn the_account_is_held_while_the_other_try_is_out() {
    for outcome in changed_nothing() {
        let what = format!("{outcome:?}");
        let db = Database::open_in_memory().unwrap();
        let (mut one, mut two) = (Process::new(&db), Process::new(&db));
        let scheduler = Arc::new(AutoConsumeScheduler::new(
            Arc::new(Empty),
            one.executor.clone(),
            None,
        ));
        scheduler.preview(Utc::now()).await.unwrap();
        let spend = {
            let s = scheduler.clone();
            tokio::spawn(async move {
                let r = s.redeem_exclusive(&account(), &grant(), "manual").await;
                r.unwrap()
            })
        };
        let first = Try {
            call: one.calls.recv().await.unwrap(),
            ends: spend,
        };
        let second = two.starts().await;
        let got = first.ends(outcome).await;
        assert_eq!(got.status, RedemptionStatus::InFlight, "{what}");

        let held = |after: i64| {
            let now = Utc::now() + Duration::seconds(after);
            scheduler.awaits_recheck("a", None, &Default::default(), now)
        };
        // Longer than after a confirmed reset, before and after the ledger is
        // read again.
        assert!(held(RECHECK_FLOOR_SECS + 60), "{what}");
        assert!(!held(UNCLEAR_HOLD_MAX_SECS + 60), "{what}");
        scheduler.preview(Utc::now()).await.unwrap();
        assert!(held(RECHECK_FLOOR_SECS + 60), "{what}");

        let no = RedeemOutcome::Rejected {
            reason: "no_credit".into(),
        };
        second.ends(no).await;
        scheduler.preview(Utc::now()).await.unwrap();
        assert!(!held(0), "{what}");
    }
}
