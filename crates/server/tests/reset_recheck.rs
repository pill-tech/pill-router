//! An account is polled right after its banked reset, so the next pass plans
//! on what the reset gave and never spends a second one on the old numbers.
//! Through the real poller, redeemer, scheduler and ledger, with a mock
//! provider.

use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration as StdDuration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use pill_router::app::{Services, bootstrap};
use pill_router::recheck;
use pill_router_core::usage::UsageRecord;
use pill_router_core::{ConfigStore, MasterKey, OAuthCredential, RouterConfig, system_clock};
use pill_router_planner::jit::RECHECK_FLOOR_SECS;

const TRIES: &[StdDuration] = &[
    StdDuration::from_millis(20),
    StdDuration::from_millis(60),
    StdDuration::from_millis(100),
    StdDuration::from_millis(140),
];

/// A window: percent used, hours until it refills.
type Window = (f64, i64);

#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Fail,
    /// The windows and grants from before the reset.
    Old,
}

/// One account as the provider sees it.
struct Upstream {
    windows: (Window, Window),
    before: (Window, Window),
    grants: Vec<&'static str>,
    /// Answers to the next polls; after them, what is true.
    script: VecDeque<Reply>,
    always_fails: bool,
    /// Polls from this one on hang until the gate opens.
    hangs_from: Option<usize>,
    polls: usize,
    /// How a reset is answered.
    reset: &'static str,
}

struct Provider {
    accounts: Mutex<BTreeMap<String, Upstream>>,
    /// Every reset request, `account:grant`.
    resets: Mutex<Vec<String>>,
    gate: watch::Sender<bool>,
}

async fn usage(State(p): State<Arc<Provider>>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    let token = headers["authorization"].to_str().unwrap();
    let id = token.trim_start_matches("Bearer at-").to_string();
    let (reply, hangs) = {
        let mut accounts = p.accounts.lock();
        let a = accounts.get_mut(&id).unwrap();
        a.polls += 1;
        let hangs = a.hangs_from.is_some_and(|n| a.polls >= n);
        let next = a.script.pop_front();
        if a.always_fails || next == Some(Reply::Fail) {
            (None, hangs)
        } else {
            let old = next == Some(Reply::Old);
            let (five, week) = if old { a.before } else { a.windows };
            let window = |(used, hours): Window| {
                let at = Utc::now() + Duration::hours(hours);
                json!({"utilization": used, "resets_at": at.to_rfc3339()})
            };
            let grant = |id: &&str| {
                json!({
                    "id": id, "label": "One full limit reset", "resets_left": 1,
                    "clears": ["five_hour", "seven_day", "seven_day_overage_included"],
                    "usable_now": true, "type": "full"
                })
            };
            let grants: Vec<Value> = a.grants.iter().map(grant).collect();
            let body = json!({
                "five_hour": window(five),
                "seven_day": window(week),
                "cedar_ember": {"eligible": true, "grants": grants}
            });
            (Some(body), hangs)
        }
    };
    if hangs {
        let _ = p.gate.subscribe().wait_for(|open| *open).await;
    }
    match reply {
        Some(body) => (StatusCode::OK, Json(body)),
        None => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({}))),
    }
}

async fn profile(headers: HeaderMap) -> Json<Value> {
    let token = headers["authorization"].to_str().unwrap();
    let id = token.trim_start_matches("Bearer at-");
    Json(json!({"organization": {"uuid": id, "organization_type": "claude_pro"}}))
}

async fn reset(
    State(p): State<Arc<Provider>>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let grant = body["grant_id"].as_str().unwrap();
    p.resets.lock().push(format!("{id}:{grant}"));
    let mut accounts = p.accounts.lock();
    let a = accounts.get_mut(&id).unwrap();
    if a.reset == "error" {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
    }
    if a.reset == "reset" {
        a.grants.retain(|g| *g != grant);
        a.windows = ((0.0, 5), (0.0, a.windows.1.1));
    }
    (StatusCode::OK, Json(json!({"result": a.reset})))
}

struct Fixture {
    s: Services,
    p: Arc<Provider>,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
    _dir: tempfile::TempDir,
}

/// Three Claude accounts, all out: `a` and `b` have spent their week (`a`
/// refills last, so the planner takes it first), `c` its 5h window. Each
/// holds a reset, was polled once, and is polled again `tries` after one.
async fn fixture(tries: &'static [StdDuration]) -> Fixture {
    let out = |windows| Upstream {
        windows,
        before: windows,
        grants: vec!["full"],
        script: VecDeque::new(),
        always_fails: false,
        hangs_from: None,
        polls: 0,
        reset: "reset",
    };
    let p = Arc::new(Provider {
        accounts: Mutex::new(BTreeMap::from([
            ("a".to_string(), out(((0.0, 3), (100.0, 100)))),
            ("b".to_string(), out(((0.0, 3), (100.0, 30)))),
            ("c".to_string(), out(((100.0, 3), (40.0, 120)))),
        ])),
        resets: Mutex::default(),
        gate: watch::Sender::new(false),
    });
    let app = Router::new()
        .route("/api/oauth/usage", get(usage))
        .route("/api/oauth/profile", get(profile))
        .route("/api/organizations/{id}/reset_rate_limits", post(reset))
        .with_state(p.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let mut text = format!(
        r#"
[server]
data_dir = {data:?}

[pollers]
enabled = true
anthropic_base_url = "http://{addr}"

[[models]]
model = "claude-opus-5-5"
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "claude_code" }}
"#,
        data = dir.path().join("data").display().to_string(),
    );
    for id in ["a", "b", "c"] {
        text.push_str(&format!(
            "\n[[accounts]]\nid = \"{id}\"\nprovider = \"claude_code\"\nplan_tier = \"pro\"\n"
        ));
    }
    let store = ConfigStore::new(RouterConfig::parse(&text).unwrap(), None).unwrap();
    let key = MasterKey::from_bytes([7; 32]);
    let s = bootstrap(store, system_clock(), Some(key)).unwrap();
    for id in ["a", "b", "c"] {
        let cred = OAuthCredential {
            access_token: format!("at-{id}").into(),
            ..Default::default()
        };
        s.db.set_account_credential(&s.vault, id, &cred.to_secret(), None)
            .unwrap();
    }
    for h in 1..=167 {
        s.db.record_usage(&UsageRecord {
            ts: Utc::now() - Duration::hours(h),
            model: "claude-opus-5-5".into(),
            target: "acct:elsewhere".into(),
            requests: 1,
            input_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            api_equiv_usd: 3.0,
            actual_api_usd: 0.0,
            bucket_delta_pct: 0.0,
        })
        .unwrap();
    }
    for h in s.poller.poll_accounts(None, false).await {
        assert_eq!(h.status, "active", "{h:?}");
    }
    p.accounts.lock().values_mut().for_each(|a| a.polls = 0);
    let (stop, stopped) = watch::channel(false);
    let task = recheck::spawn(&s, tries, stopped);
    Fixture {
        s,
        p,
        stop,
        task,
        _dir: dir,
    }
}

impl Fixture {
    fn upstream(&self, id: &str, f: impl FnOnce(&mut Upstream)) {
        f(self.p.accounts.lock().get_mut(id).unwrap());
    }

    fn polls(&self, id: &str) -> usize {
        self.p.accounts.lock()[id].polls
    }

    fn resets(&self) -> Vec<String> {
        self.p.resets.lock().clone()
    }

    fn held_at(&self, id: &str, now: DateTime<Utc>) -> bool {
        let q = self.s.pool.quotas().get(id);
        self.s.scheduler.awaits_recheck(id, q.as_ref(), now)
    }

    fn held(&self, id: &str) -> bool {
        self.held_at(id, Utc::now())
    }

    async fn pass(&self, now: DateTime<Utc>) -> Vec<String> {
        let run = self.s.scheduler.run_once(now).await.unwrap();
        run.plan.due_now.into_iter().map(|d| d.grant_id).collect()
    }

    /// Reset by hand; the status it ended with.
    async fn spend(&self, grant: &str) -> String {
        let args = json!({ "grant_id": grant });
        let r = self.s.control.reset_spend(args).await.unwrap();
        r["redemption"]["status"].as_str().unwrap().to_string()
    }
}

/// Wait for `done`, at most 10 s; whether it came.
async fn within(done: impl Fn() -> bool) -> bool {
    for _ in 0..1000 {
        if done() {
            return true;
        }
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }
    false
}

/// Long enough for every try to have gone out.
async fn all_tries() {
    tokio::time::sleep(StdDuration::from_millis(600)).await;
}

fn past_the_limit() -> DateTime<Utc> {
    Utc::now() + Duration::seconds(RECHECK_FLOOR_SECS + 1)
}

/// The planner itself would have taken `a`.
#[tokio::test]
async fn a_manual_reset_is_not_followed_by_a_second_one() {
    let f = fixture(TRIES).await;
    assert_eq!(f.spend("b:full").await, "redeemed");
    all_tries().await;
    f.pass(past_the_limit()).await;
    assert_eq!(f.resets(), ["b:full"]);
}

/// `c` runs out of its week meanwhile, and refills after `a`.
#[tokio::test]
async fn an_automatic_reset_is_not_followed_by_a_second_one() {
    let f = fixture(TRIES).await;
    assert_eq!(f.pass(Utc::now()).await, ["a:full"]);
    f.upstream("c", |c| c.windows = ((100.0, 3), (100.0, 120)));
    f.s.poller.poll_accounts(Some("c"), false).await;
    all_tries().await;
    f.pass(past_the_limit()).await;
    assert_eq!(f.resets(), ["a:full"]);
}

#[tokio::test]
async fn a_failed_poll_and_old_numbers_are_tried_again() {
    let f = fixture(TRIES).await;
    f.upstream("a", |a| {
        a.script = VecDeque::from([Reply::Fail, Reply::Old]);
        a.hangs_from = Some(3);
    });
    assert_eq!(f.pass(Utc::now()).await, ["a:full"]);
    // The third poll is out, so what the first two said was applied.
    assert!(within(|| f.polls("a") == 3).await);
    let q = f.s.pool.quotas().get("a").unwrap();
    assert!(q.buckets.iter().any(|b| b.used_pct == 100.0), "{q:?}");
    assert!(f.held("a"));
    assert_eq!(f.pass(Utc::now()).await, [""; 0]);
    f.p.gate.send_replace(true);
    assert!(within(|| !f.held("a")).await);
    all_tries().await;
    assert_eq!(f.polls("a"), 3, "read: no more tries");
    f.pass(past_the_limit()).await;
    assert_eq!(f.resets(), ["a:full"]);
}

#[tokio::test]
async fn when_every_poll_fails_the_tries_stop_and_the_hold_ends_at_its_limit() {
    let f = fixture(TRIES).await;
    f.upstream("a", |a| a.always_fails = true);
    assert_eq!(f.pass(Utc::now()).await, ["a:full"]);
    assert!(within(|| f.polls("a") == TRIES.len()).await);
    let limit = |secs| Utc::now() + Duration::seconds(RECHECK_FLOOR_SECS + secs);
    assert!(f.held_at("a", limit(-30)));
    assert_eq!(f.pass(limit(-30)).await, [""; 0]);
    assert!(!f.held_at("a", limit(1)));
    // Still planning on the old numbers, the pass picks the same grant: the
    // ledger knows it is spent, and that is no new reset to poll after.
    assert_eq!(f.pass(limit(1)).await, ["a:full"]);
    all_tries().await;
    assert_eq!(f.polls("a"), TRIES.len());
    assert_eq!(f.resets(), ["a:full"]);
}

#[tokio::test]
async fn a_newer_reset_on_the_account_starts_the_tries_again() {
    let f = fixture(TRIES).await;
    f.upstream("a", |a| a.grants.push("extra"));
    f.s.poller.poll_accounts(Some("a"), false).await;
    f.upstream("a", |a| {
        a.always_fails = true;
        a.polls = 0;
    });
    assert_eq!(f.spend("a:full").await, "redeemed");
    assert!(within(|| f.polls("a") == TRIES.len()).await);
    assert_eq!(f.spend("a:extra").await, "redeemed");
    all_tries().await;
    assert_eq!(f.polls("a"), 2 * TRIES.len());
}

/// The reset did not go through: `b`'s goes next.
#[tokio::test]
async fn after_an_unclear_answer_a_poll_that_still_reads_full_ends_the_hold() {
    let f = fixture(TRIES).await;
    f.upstream("a", |a| a.reset = "error");
    assert_eq!(f.pass(Utc::now()).await, ["a:full"]);
    assert!(within(|| f.resets() == ["a:full", "b:full"]).await);
    assert!(!f.held("a"));
    all_tries().await;
    assert_eq!(f.polls("a"), 1);
    assert_eq!(f.resets(), ["a:full", "b:full"]);
}

#[tokio::test]
async fn a_refused_reset_or_polling_turned_off_starts_no_poll() {
    let f = fixture(TRIES).await;
    f.upstream("a", |a| a.reset = "not_limited");
    assert_eq!(f.spend("a:full").await, "rejected");
    // A disabled account can still be reset by hand.
    let disable = |c: &mut RouterConfig| {
        c.accounts.iter_mut().find(|a| a.id == "b").unwrap().enabled = false;
        Ok(())
    };
    f.s.config.update(disable).unwrap();
    assert_eq!(f.spend("b:full").await, "redeemed");
    all_tries().await;
    f.s.config
        .update(|c| {
            c.pollers.enabled = false;
            Ok(())
        })
        .unwrap();
    assert_eq!(f.spend("c:full").await, "redeemed");
    all_tries().await;
    assert_eq!(["a", "b", "c"].map(|id| f.polls(id)), [0, 0, 0]);
}

#[tokio::test]
async fn neither_a_manual_reset_nor_a_pass_waits_for_the_poll() {
    let f = fixture(TRIES).await;
    f.upstream("b", |b| b.hangs_from = Some(1));
    let limit = StdDuration::from_secs(5);
    let status = tokio::time::timeout(limit, f.spend("b:full")).await;
    assert_eq!(status.unwrap(), "redeemed");
    assert!(within(|| f.polls("b") == 1).await);
    let due = tokio::time::timeout(limit, f.pass(Utc::now())).await;
    assert_eq!(due.unwrap(), [""; 0]);
    f.p.gate.send_replace(true);
    assert!(within(|| !f.held("b")).await);
}

#[tokio::test]
async fn a_shutdown_stops_the_tries() {
    const FAR: &[StdDuration] = &[StdDuration::from_millis(20), StdDuration::from_secs(60)];
    let f = fixture(FAR).await;
    f.upstream("a", |a| a.always_fails = true);
    assert_eq!(f.pass(Utc::now()).await, ["a:full"]);
    assert!(within(|| f.polls("a") == 1).await);
    f.stop.send(true).unwrap();
    let ended = tokio::time::timeout(StdDuration::from_secs(5), f.task).await;
    ended.unwrap().unwrap();
    assert_eq!(f.p.accounts.lock()["a"].polls, 1);
}
