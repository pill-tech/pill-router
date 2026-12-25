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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration as StdDuration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use pill_router::app::{Services, bootstrap, build_router};
use pill_router::recheck;
use pill_router_acp::PostPollHook;
use pill_router_core::storage::RedemptionStatus;
use pill_router_core::usage::UsageRecord;
use pill_router_core::{
    ConfigStore, CoreResult, CredentialRefresher, MasterKey, OAuthCredential, RouterConfig,
    system_clock,
};
use pill_router_mcp::control::PlanKey;
use pill_router_planner::jit::{RECHECK_FLOOR_SECS, UNCLEAR_HOLD_MAX_SECS};
use pill_router_proxy::oauth::{UnifiedRateLimit, WindowStatus};

#[path = "../../test_log.rs"]
mod test_log;
use test_log::{PANIC_TEXT, TestLog};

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
    /// The next poll alone does, with the numbers as they are now.
    next_hangs: bool,
    polls: usize,
    /// How a reset is answered.
    reset: &'static str,
    /// A reset is answered only once the gate opens.
    slow_reset: bool,
    /// Codex: the list of resets does not load.
    list_fails: bool,
    /// What the answer about resets (Claude: the usage answer) says instead of
    /// its list.
    instead_of_list: Option<Value>,
}

struct Provider {
    accounts: Mutex<BTreeMap<String, Upstream>>,
    /// Every reset request, `account:grant`.
    resets: Mutex<Vec<String>>,
    /// The id the provider knows each Codex one by.
    codex_ids: Mutex<Vec<String>>,
    /// The same for the Claude ones.
    claude_ids: Mutex<Vec<String>>,
    gate: watch::Sender<bool>,
}

async fn usage(State(p): State<Arc<Provider>>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    let token = headers["authorization"].to_str().unwrap();
    let id = token.trim_start_matches("Bearer at-").to_string();
    let (reply, hangs) = {
        let mut accounts = p.accounts.lock();
        let a = accounts.get_mut(&id).unwrap();
        a.polls += 1;
        let hangs = a.hangs_from.is_some_and(|n| a.polls >= n) || std::mem::take(&mut a.next_hangs);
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
            let listed = json!({"cedar_ember": {"eligible": true, "grants": grants}});
            let mut body = a.instead_of_list.clone().unwrap_or(listed);
            body["five_hour"] = window(five);
            body["seven_day"] = window(week);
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
    let wire_id = body["request_id"].as_str().unwrap();
    p.claude_ids.lock().push(wire_id.into());
    let (result, slow) = p.reset(&id, grant);
    if slow {
        let _ = p.gate.subscribe().wait_for(|open| *open).await;
    }
    if result == "error" {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
    }
    (StatusCode::OK, Json(json!({"result": result})))
}

impl Provider {
    /// Note a reset request and do what it asks; how it is answered, and
    /// whether only once the gate opens.
    fn reset(&self, id: &str, grant: &str) -> (&'static str, bool) {
        self.resets.lock().push(format!("{id}:{grant}"));
        let mut accounts = self.accounts.lock();
        let a = accounts.get_mut(id).unwrap();
        if a.reset == "reset" {
            a.grants.retain(|g| *g != grant);
            a.windows = ((0.0, 5), (0.0, a.windows.1.1));
        }
        (a.reset, a.slow_reset)
    }
}

// Codex, for a second pool: the accounts `x` and `y`.

fn codex_account(headers: &HeaderMap) -> String {
    let token = headers["authorization"].to_str().unwrap();
    token.trim_start_matches("Bearer at-").to_string()
}

async fn codex_usage(State(p): State<Arc<Provider>>, headers: HeaderMap) -> Json<Value> {
    let mut accounts = p.accounts.lock();
    let x = accounts.get_mut(&codex_account(&headers)).unwrap();
    x.polls += 1;
    let window = |(used, hours): Window, secs: i64| {
        let after = hours * 3600;
        json!({"used_percent": used, "limit_window_seconds": secs, "reset_after_seconds": after})
    };
    Json(json!({"plan_type": "pro", "rate_limit": {
        "primary_window": window(x.windows.0, 5 * 3600),
        "secondary_window": window(x.windows.1, 7 * 24 * 3600)
    }}))
}

async fn codex_credits(
    State(p): State<Arc<Provider>>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let accounts = p.accounts.lock();
    let x = &accounts[&codex_account(&headers)];
    if x.list_fails {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})));
    }
    if let Some(body) = &x.instead_of_list {
        return (StatusCode::OK, Json(body.clone()));
    }
    let credits: Vec<Value> = x.grants.iter().map(|id| json!({ "id": id })).collect();
    (StatusCode::OK, Json(json!({ "credits": credits })))
}

async fn codex_reset(
    State(p): State<Arc<Provider>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let id = body["redeem_request_id"].as_str().unwrap();
    p.codex_ids.lock().push(id.into());
    let (code, slow) = p.reset(
        &codex_account(&headers),
        body["credit_id"].as_str().unwrap(),
    );
    if slow {
        let _ = p.gate.subscribe().wait_for(|open| *open).await;
    }
    if code == "error" {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
    }
    (StatusCode::OK, Json(json!({ "code": code })))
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
    fixture_with(tries, &[]).await
}

/// [`fixture`] with the Codex accounts `codex` too (`x` and `y`, which
/// refills first): each has spent its week and holds a reset.
async fn fixture_with(tries: &'static [StdDuration], codex: &[&'static str]) -> Fixture {
    let out = |windows| Upstream {
        windows,
        before: windows,
        grants: vec!["full"],
        script: VecDeque::new(),
        always_fails: false,
        hangs_from: None,
        next_hangs: false,
        polls: 0,
        reset: "reset",
        slow_reset: false,
        list_fails: false,
        instead_of_list: None,
    };
    let p = Arc::new(Provider {
        accounts: Mutex::new(BTreeMap::from([
            ("a".to_string(), out(((0.0, 3), (100.0, 100)))),
            ("b".to_string(), out(((0.0, 3), (100.0, 30)))),
            ("c".to_string(), out(((100.0, 3), (40.0, 120)))),
            ("x".to_string(), out(((0.0, 3), (100.0, 90)))),
            ("y".to_string(), out(((0.0, 3), (100.0, 40)))),
        ])),
        resets: Mutex::default(),
        codex_ids: Mutex::default(),
        claude_ids: Mutex::default(),
        gate: watch::Sender::new(false),
    });
    let app = Router::new()
        .route("/api/oauth/usage", get(usage))
        .route("/api/oauth/profile", get(profile))
        .route("/api/organizations/{id}/reset_rate_limits", post(reset))
        .route("/backend-api/wham/usage", get(codex_usage))
        .route(
            "/backend-api/wham/rate-limit-reset-credits",
            get(codex_credits),
        )
        .route(
            "/backend-api/wham/rate-limit-reset-credits/consume",
            post(codex_reset),
        )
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
openai_base_url = "http://{addr}"

[[models]]
model = "claude-opus-5-5"
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "claude_code" }}
"#,
        data = dir.path().join("data").display().to_string(),
    );
    let mut ids = vec!["a", "b", "c"];
    if !codex.is_empty() {
        ids.extend(codex);
        text.push_str(
            "\n[[models]]\nmodel = \"gpt-6.1-terra\"\n[[models.tiers]]\n\
             target = { kind = \"subscription_pool\", provider = \"codex\" }\n",
        );
    }
    for id in &ids {
        let provider = if codex.contains(id) {
            "codex"
        } else {
            "claude_code"
        };
        text.push_str(&format!(
            "\n[[accounts]]\nid = \"{id}\"\nprovider = \"{provider}\"\nplan_tier = \"pro\"\n"
        ));
    }
    let path = dir.path().join("router.toml");
    std::fs::write(&path, text).unwrap();
    let store = ConfigStore::load(&path).unwrap();
    let key = MasterKey::from_bytes([7; 32]);
    let s = bootstrap(store, system_clock(), Some(key)).unwrap();
    for id in &ids {
        let cred = OAuthCredential {
            access_token: format!("at-{id}").into(),
            ..Default::default()
        };
        s.db.set_account_credential(&s.vault, id, &cred.to_secret(), None)
            .unwrap();
    }
    let models = ["claude-opus-5-5", "gpt-6.1-terra"];
    let used = &models[..if codex.is_empty() { 1 } else { 2 }];
    for (h, model) in (1..=167).flat_map(|h| used.iter().map(move |m| (h, *m))) {
        s.db.record_usage(&UsageRecord {
            ts: Utc::now() - Duration::hours(h),
            model: model.into(),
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
        let locks = self.s.control.hard_account_locks();
        self.s.scheduler.awaits_recheck(id, q.as_ref(), &locks, now)
    }

    fn held(&self, id: &str) -> bool {
        self.held_at(id, Utc::now())
    }

    /// The provider refuses a request `id` was sent at `sent_at`: its week
    /// is spent.
    fn refuse(&self, id: &str, sent_at: DateTime<Utc>) {
        let week = WindowStatus {
            utilization: 1.0,
            reset: Some(Utc::now() + Duration::hours(100)),
        };
        let rl = UnifiedRateLimit {
            status: Some("rejected".into()),
            representative_claim: Some("seven_day".into()),
            seven_day: Some(week),
            ..Default::default()
        };
        let cfg = self.s.config.current();
        let account = cfg.account(id).unwrap();
        self.s
            .proxy
            .apply_oauth_rate_limits(account, &rl, sent_at, "claude-opus-5-5");
    }

    fn locked(&self, id: &str) -> bool {
        self.s.control.hard_account_locks().contains_key(id)
    }

    /// `a` was reset, and the poll right after it is out. A request from
    /// before the reset is refused only now, then the poll answers with
    /// room: `a` is left locked, by a refusal newer than the poll.
    async fn locked_while_the_first_poll_is_out(&self, later_polls_fail: bool) {
        let sent_at = Utc::now();
        self.upstream("a", |a| a.hangs_from = Some(1));
        assert_eq!(self.pass(Utc::now()).await, ["a:full"]);
        assert!(within(|| self.polls("a") == 1).await);
        self.refuse("a", sent_at);
        self.upstream("a", |a| a.always_fails = later_polls_fail);
        self.p.gate.send_replace(true);
        let room = || {
            let q = self.s.pool.quotas().get("a").unwrap();
            q.buckets.iter().all(|b| b.used_pct == 0.0)
        };
        assert!(within(room).await);
        assert!(self.locked("a"));
    }

    async fn pass(&self, now: DateTime<Utc>) -> Vec<String> {
        let run = self.s.scheduler.run_once(now).await.unwrap();
        run.plan.due_now.into_iter().map(|d| d.grant_id).collect()
    }

    /// A pass that is resetting `a` and gets no answer until the gate opens.
    async fn pass_that_hangs(&self) -> JoinHandle<Vec<String>> {
        self.upstream("a", |a| a.slow_reset = true);
        let scheduler = self.s.scheduler.clone();
        let pass = tokio::spawn(async move {
            let run = scheduler.run_once(Utc::now()).await.unwrap();
            run.redemptions.into_iter().map(|r| r.grant_id).collect()
        });
        assert!(within(|| self.resets() == ["a:full"]).await);
        pass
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

/// Past the hold of a reset whose account was read since.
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

/// `a` is reset, and from then on `unreadable` cannot be read. No other reset
/// goes until `a`'s hold ends at its time limit.
async fn one_reset_while_unread(unreadable: &[&str]) {
    let f = fixture(TRIES).await;
    for id in unreadable {
        f.upstream(id, |a| a.always_fails = true);
    }
    let sent = Utc::now();
    assert_eq!(f.pass(sent).await, ["a:full"]);
    let ended = Utc::now();
    assert!(within(|| f.polls("a") == TRIES.len()).await);
    // The views name the time the passes follow.
    let input = f.s.control.calibrated_input(None).unwrap();
    let until = input.awaiting_recheck["a"].until;
    let limit = Duration::seconds(UNCLEAR_HOLD_MAX_SECS);
    assert!(sent + limit <= until && until <= ended + limit, "{until}");
    for secs in [
        RECHECK_FLOOR_SECS + 1,
        2 * RECHECK_FLOOR_SECS,
        UNCLEAR_HOLD_MAX_SECS - 1,
    ] {
        let at = sent + Duration::seconds(secs);
        assert!(f.held_at("a", at), "+{secs}s");
        assert_eq!(f.pass(at).await, [""; 0], "+{secs}s");
    }
    let past = ended + limit + Duration::seconds(1);
    assert!(!f.held_at("a", past));
    // Still planning on the old numbers, the pass leaves the used reset out,
    // though it is still listed: the next one goes.
    assert_eq!(f.pass(past).await, ["b:full"]);
    all_tries().await;
    assert_eq!(f.polls("a"), TRIES.len());
    assert_eq!(f.resets(), ["a:full", "b:full"]);
}

#[tokio::test]
async fn when_every_poll_fails_the_tries_stop_and_one_reset_goes_in_fifteen_minutes() {
    one_reset_while_unread(&["a", "b", "c"]).await;
}

/// The others can be read: `a` may serve again for all anybody knows.
#[tokio::test]
async fn when_only_the_reset_account_cannot_be_read_the_others_wait_too() {
    one_reset_while_unread(&["a"]).await;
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
    let again = within(|| f.polls("a") >= 2 * TRIES.len()).await;
    assert!(again, "{}", f.polls("a"));
    all_tries().await;
    assert_eq!(f.polls("a"), 2 * TRIES.len());
}

/// Full numbers right after an unclear answer may only be late: every try
/// goes, and nothing else is reset. (When such a reading does settle it:
/// `restart_holds.rs`.)
#[tokio::test]
async fn after_an_unclear_answer_a_poll_that_still_reads_full_changes_nothing_yet() {
    let f = fixture(TRIES).await;
    f.upstream("a", |a| a.reset = "error");
    assert_eq!(f.pass(Utc::now()).await, ["a:full"]);
    assert!(within(|| f.polls("a") == TRIES.len()).await);
    all_tries().await;
    assert!(f.held("a"));
    f.pass(past_the_limit()).await;
    assert_eq!(f.resets(), ["a:full"]);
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

/// Nobody polls a disabled account, and it serves nothing: a reset on it by
/// hand holds nobody up. Turned on again without a poll, it does, in the
/// views too, though they had a plan at hand.
#[tokio::test]
async fn a_reset_on_a_disabled_account_holds_nobody_up_until_it_is_turned_on() {
    let f = fixture(&[]).await;
    let turn = |on: bool| {
        let set = |c: &mut RouterConfig| {
            c.accounts.iter_mut().find(|a| a.id == "b").unwrap().enabled = on;
            Ok(())
        };
        f.s.config.update(set).unwrap();
    };
    // What the views say goes now, and whether they name `b` on another
    // account's reset.
    let view = async || {
        let plan = f.s.control.cached_plan(PlanKey::PLAN).await.unwrap();
        let due: Vec<String> = plan
            .run
            .plan
            .due_now
            .iter()
            .map(|d| d.grant_id.clone())
            .collect();
        let named = plan
            .run
            .plan
            .recommendations
            .iter()
            .any(|r| r.account_id != "b" && r.reason.contains("`b`"));
        (due, named)
    };
    let goes = |id: &str| (vec![id.to_string()], false);
    turn(false);
    assert_eq!(f.spend("b:full").await, "redeemed");
    assert_eq!(view().await, goes("a:full"));
    turn(true);
    assert_eq!(view().await, (vec![], true));
    assert_eq!(f.pass(Utc::now()).await, [""; 0]);
    turn(false);
    assert_eq!(view().await, goes("a:full"));
    assert_eq!(f.pass(Utc::now()).await, ["a:full"]);
    assert_eq!(f.resets(), ["b:full", "a:full"]);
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

/// A poll of `b` was already under way when it was reset by hand. It answers
/// with the old numbers only after the poll right after the reset.
#[tokio::test]
async fn a_slow_poll_from_before_the_reset_brings_no_second_one() {
    let f = fixture(TRIES).await;
    f.upstream("b", |b| b.next_hangs = true);
    let poller = f.s.poller.clone();
    let slow = tokio::spawn(async move { poller.poll_accounts(Some("b"), false).await });
    assert!(within(|| f.polls("b") == 1).await);
    assert_eq!(f.spend("b:full").await, "redeemed");
    assert!(within(|| !f.held("b")).await);
    all_tries().await;
    f.p.gate.send_replace(true);
    slow.await.unwrap();
    f.pass(past_the_limit()).await;
    assert_eq!(f.resets(), ["b:full"]);
    let q = f.s.pool.quotas().get("b").unwrap();
    assert!(q.buckets.iter().all(|b| b.used_pct == 0.0), "{q:?}");
}

/// A try finds the account read already and is skipped. A later answer still
/// shows the old numbers: the next try goes.
#[tokio::test]
async fn a_try_that_is_not_needed_does_not_end_the_later_ones() {
    const TRIES: &[StdDuration] = &[
        StdDuration::from_millis(20),
        StdDuration::from_millis(500),
        StdDuration::from_millis(2500),
    ];
    let f = fixture(TRIES).await;
    assert_eq!(f.pass(Utc::now()).await, ["a:full"]);
    assert!(within(|| !f.held("a")).await);
    tokio::time::sleep(StdDuration::from_millis(1000)).await;
    assert_eq!(f.polls("a"), 1, "the second try was skipped");
    f.upstream("a", |a| a.script.push_back(Reply::Old));
    f.s.poller.poll_accounts(Some("a"), false).await;
    assert!(f.held("a"));
    assert!(within(|| f.polls("a") == 3 && !f.held("a")).await);
}

/// The lock keeps the hold, so nothing else is reset for it. The next try
/// clears it.
#[tokio::test]
async fn a_late_refusal_during_the_first_poll_brings_no_second_reset() {
    const TRIES: &[StdDuration] = &[StdDuration::from_millis(20), StdDuration::from_millis(2500)];
    let f = fixture(TRIES).await;
    f.locked_while_the_first_poll_is_out(false).await;
    assert_eq!(f.pass(Utc::now()).await, [""; 0]);
    assert_eq!(f.resets(), ["a:full"]);
    assert_eq!(f.polls("a"), 1);
    assert!(f.locked("a") && f.held("a"));
    assert!(within(|| !f.locked("a") && !f.held("a")).await);
    assert_eq!(f.polls("a"), 2);
    f.pass(past_the_limit()).await;
    assert_eq!(f.resets(), ["a:full"]);
}

#[tokio::test]
async fn a_lock_that_never_clears_holds_no_longer_than_the_limit() {
    let f = fixture(TRIES).await;
    f.locked_while_the_first_poll_is_out(true).await;
    assert!(within(|| f.polls("a") == TRIES.len()).await, "every try");
    let limit = |secs| Utc::now() + Duration::seconds(RECHECK_FLOOR_SECS + secs);
    assert!(f.locked("a") && f.held_at("a", limit(-30)));
    assert_eq!(f.pass(limit(-30)).await, [""; 0]);
    assert!(!f.held_at("a", limit(1)));
    assert_eq!(f.pass(limit(1)).await, ["b:full"]);
}

/// The browser tab is closed while the provider still works on it.
#[tokio::test]
async fn a_manual_reset_whose_client_leaves_is_still_held_and_polled() {
    let f = fixture(TRIES).await;
    f.upstream("b", |b| b.slow_reset = true);
    tokio::select! {
        _ = f.spend("b:full") => panic!("the provider has not answered"),
        sent = within(|| f.resets() == ["b:full"]) => assert!(sent),
    }
    assert!(f.held("b"));
    let input = f.s.control.calibrated_input(None).unwrap();
    assert!(input.awaiting_recheck.contains_key("b"));
    f.p.gate.send_replace(true);
    let status = || f.s.db.list_redemptions(10).unwrap()[0].status;
    assert!(within(|| status() == RedemptionStatus::Redeemed).await);
    assert!(within(|| f.polls("b") > 0 && !f.held("b")).await);
    f.pass(past_the_limit()).await;
    assert_eq!(f.resets(), ["b:full"]);
}

/// `a`'s automatic reset hangs, and `b` is reset by hand meanwhile. The
/// client leaves before it is `b`'s turn: `a` may refill the pool.
#[tokio::test]
async fn a_manual_reset_whose_client_leaves_while_it_waits_is_not_sent() {
    let f = fixture(TRIES).await;
    let pass = f.pass_that_hangs().await;
    let left = tokio::time::timeout(StdDuration::from_millis(200), f.spend("b:full")).await;
    assert!(left.is_err(), "it waits: {left:?}");
    f.p.gate.send_replace(true);
    assert_eq!(pass.await.unwrap(), ["a:full"]);
    all_tries().await;
    assert_eq!(f.resets(), ["a:full"]);
    assert_eq!(f.s.db.list_redemptions(10).unwrap().len(), 1);
    // Its place in the queue is free again.
    assert_eq!(f.spend("c:full").await, "redeemed");
}

/// The same over a real connection, which the browser closes.
#[tokio::test]
async fn closing_the_connection_withdraws_a_waiting_manual_reset() {
    let f = fixture(TRIES).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(&f.s);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let post = |id: &str| {
        let url = format!("http://{addr}/api/resets/{id}/spend");
        reqwest::Client::new().post(url).json(&json!({}))
    };
    let pass = f.pass_that_hangs().await;
    let left = post("b:full").timeout(StdDuration::from_millis(300)).send();
    assert!(left.await.unwrap_err().is_timeout());
    // The server notices.
    tokio::time::sleep(StdDuration::from_millis(300)).await;
    f.p.gate.send_replace(true);
    assert_eq!(pass.await.unwrap(), ["a:full"]);
    all_tries().await;
    assert_eq!(f.resets(), ["a:full"]);
    // One whose client stays is answered as ever.
    let stays = post("c:full").send().await.unwrap();
    assert_eq!(stays.status(), 200);
    let body: Value = stays.json().await.unwrap();
    assert_eq!(body["redemption"]["status"], "redeemed", "{body}");
}

#[tokio::test]
async fn a_manual_reset_whose_client_waits_goes_in_its_turn() {
    let f = fixture(TRIES).await;
    let pass = f.pass_that_hangs().await;
    let answer = async {
        tokio::time::sleep(StdDuration::from_millis(200)).await;
        assert_eq!(f.resets(), ["a:full"], "not before its turn");
        f.p.gate.send_replace(true);
    };
    let (status, ()) = tokio::join!(f.spend("b:full"), answer);
    assert_eq!(status, "redeemed");
    assert_eq!(pass.await.unwrap(), ["a:full"]);
    assert_eq!(f.resets(), ["a:full", "b:full"]);
}

/// Before the first pass a view reads the ledger while the call runs. The
/// provider then refuses it: nothing is left to wait for.
#[tokio::test]
async fn a_refused_manual_reset_a_view_saw_running_holds_nothing() {
    let f = fixture(TRIES).await;
    f.upstream("b", |b| {
        b.slow_reset = true;
        b.reset = "not_limited";
    });
    let waiting = || {
        let input = f.s.control.calibrated_input(None).unwrap();
        input.awaiting_recheck.contains_key("b")
    };
    let view = async {
        assert!(within(|| f.resets() == ["b:full"]).await);
        assert!(waiting());
        f.p.gate.send_replace(true);
    };
    let (status, ()) = tokio::join!(f.spend("b:full"), view);
    assert_eq!(status, "rejected");
    assert!(!waiting() && !f.held("b"));
    all_tries().await;
    assert_eq!(f.polls("b"), 0);
}

/// Claude and Codex are both out, and one of the two resets takes long. The
/// other account is held and polled meanwhile.
#[tokio::test]
async fn a_reset_is_held_and_polled_while_another_pools_still_runs() {
    let f = fixture_with(TRIES, &["x"]).await;
    // Whichever goes first answers at once.
    let first = {
        let input = f.s.control.calibrated_input(None).unwrap();
        let plan = pill_router_planner::plan(&input);
        assert_eq!(plan.due_now.len(), 2, "{:?}", plan.due_now);
        plan.due_now[0].account_id.clone()
    };
    let second = if first == "a" { "x" } else { "a" };
    f.upstream(second, |s| s.slow_reset = true);
    let scheduler = f.s.scheduler.clone();
    let pass = tokio::spawn(async move { scheduler.run_once(Utc::now()).await.unwrap() });
    assert!(within(|| f.resets().len() == 2).await);
    assert!(within(|| f.polls(&first) > 0).await, "polled");
    let input = f.s.control.calibrated_input(None).unwrap();
    assert!(input.awaiting_recheck.contains_key(second), "still running");
    assert!(!pass.is_finished());
    f.p.gate.send_replace(true);
    assert_eq!(pass.await.unwrap().redemptions.len(), 2);
    assert!(within(|| f.polls(second) > 0 && !f.held(second)).await);
    assert_eq!(f.resets().len(), 2);
}

/// The same two, and automatic resets are paused while the first one runs:
/// the second is not sent, by the live config of the router itself.
#[tokio::test]
async fn a_pause_while_a_reset_runs_stops_the_next_pools() {
    let f = fixture_with(TRIES, &["x"]).await;
    for id in ["a", "x"] {
        f.upstream(id, |a| a.slow_reset = true);
    }
    let scheduler = f.s.scheduler.clone();
    let pass = tokio::spawn(async move { scheduler.run_once(Utc::now()).await.unwrap() });
    assert!(within(|| f.resets().len() == 1).await);
    let pause = |c: &mut RouterConfig| {
        c.reset_policy.auto_consume_enabled = false;
        Ok(())
    };
    f.s.config.update(pause).unwrap();
    f.p.gate.send_replace(true);
    let run = pass.await.unwrap();
    assert_eq!(run.plan.due_now.len(), 2, "{:?}", run.plan.due_now);
    assert_eq!(run.redemptions.len(), 1, "{:?}", run.redemptions);
    assert_eq!(f.resets().len(), 1);
    assert_eq!(f.s.db.list_redemptions(10).unwrap().len(), 1);
}

/// A reset without a clear answer is tried again, and resets are paused while
/// the provider is asked about it: it is not sent, and goes out later under
/// the same id.
#[tokio::test]
async fn a_pause_while_the_provider_is_asked_withdraws_the_reset() {
    let f = fixture(&[]).await;
    f.upstream("a", |a| a.reset = "error");
    assert_eq!(f.spend("a:full").await, "ambiguous");
    assert_eq!(f.pass(Utc::now()).await, [""; 0]);
    // Its waits are over.
    let ago = (Utc::now() - Duration::minutes(40)).to_rfc3339();
    f.s.db
        .with(|c| c.execute("UPDATE redemptions SET updated_at=?1", [ago]))
        .unwrap();
    let later = Utc::now() + Duration::minutes(40);
    let rows = || f.s.db.list_redemptions(10).unwrap();
    let before = rows();
    let paused = |paused: bool| {
        let set = |c: &mut RouterConfig| {
            c.reset_policy.auto_consume_enabled = !paused;
            Ok(())
        };
        f.s.config.update(set).unwrap();
    };

    let polls = f.polls("a");
    f.upstream("a", |a| {
        a.reset = "reset";
        a.next_hangs = true;
    });
    let scheduler = f.s.scheduler.clone();
    let pass = tokio::spawn(async move { scheduler.run_once(later).await.unwrap() });
    assert!(within(|| f.polls("a") == polls + 1).await);
    paused(true);
    f.p.gate.send_replace(true);
    let run = pass.await.unwrap();
    assert_eq!(run.plan.due_now.len(), 1, "{:?}", run.plan.due_now);
    assert!(run.redemptions.is_empty(), "{:?}", run.redemptions);
    assert_eq!(f.resets(), ["a:full"]);
    assert_eq!(rows(), before);

    paused(false);
    f.pass(later + Duration::seconds(5)).await;
    assert_eq!(f.resets(), ["a:full", "a:full"]);
    let ids = f.p.claude_ids.lock().clone();
    assert_eq!(ids[0], ids[1]);
    assert_eq!(rows().len(), 1);
}

/// Panics in every poll of `a`, until it is told to stop.
#[derive(Default)]
struct PanickingRefresher {
    recovered: AtomicBool,
    panics: AtomicUsize,
}

#[async_trait::async_trait]
impl CredentialRefresher for PanickingRefresher {
    async fn fresh(&self, id: &str) -> CoreResult<OAuthCredential> {
        if id == "a" && !self.recovered.load(Ordering::SeqCst) {
            self.panics.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            panic!("{PANIC_TEXT}");
        }
        Ok(OAuthCredential {
            access_token: format!("at-{id}").into(),
            ..Default::default()
        })
    }
    async fn refresh_after_unauthorized(&self, id: &str, _: &str) -> CoreResult<OAuthCredential> {
        self.fresh(id).await
    }
}

/// An unclear reset is asked about before it is sent again, and that poll
/// panics. The pass goes on: this reset goes out once more under its own id, as
/// after any check without an answer, and the other pool's is sent too. The
/// next check that works settles it.
#[tokio::test]
async fn a_check_that_panics_blocks_no_reset_and_loses_none() {
    a_check_panics(false).await;
}

/// The same when the answer is read, and storing it panics.
#[tokio::test]
async fn a_check_whose_storing_panics_blocks_no_reset_and_loses_none() {
    a_check_panics(true).await;
}

/// `storing`: not the poll itself panics, but what stores its answer.
async fn a_check_panics(storing: bool) {
    const NOT_WRITTEN: &str = "quota history not written";
    let f = fixture_with(&[], &["x"]).await;
    let refresher = Arc::new(PanickingRefresher::default());
    refresher.recovered.store(storing, Ordering::SeqCst);
    f.s.poller.set_refresher(refresher.clone());
    let auto = |on: bool| {
        let set = |c: &mut RouterConfig| {
            c.reset_policy.auto_consume_enabled = on;
            Ok(())
        };
        f.s.config.update(set).unwrap();
    };
    let row = |grant: &str| {
        let rows = f.s.db.list_redemptions(10).unwrap();
        let mut of = rows.into_iter().filter(|r| r.grant_id == grant);
        let row = of.next().unwrap();
        assert!(of.next().is_none(), "one row for `{grant}`");
        row
    };
    f.upstream("a", |a| a.reset = "error");
    assert_eq!(f.spend("a:full").await, "ambiguous");
    let first = row("a:full");
    // The first pass sets the scheduler's clock by the wall clock.
    auto(false);
    assert_eq!(f.pass(Utc::now()).await, [""; 0]);
    auto(true);
    // Its waits are over.
    let ago = (Utc::now() - Duration::minutes(40)).to_rfc3339();
    f.s.db
        .with(|c| c.execute("UPDATE redemptions SET updated_at=?1", [ago]))
        .unwrap();

    let log = if storing {
        // A reading that differs is written to the history. That fails, and
        // the line that says so panics.
        f.upstream("a", |a| a.windows.0.0 = 1.0);
        let refuse = "CREATE TRIGGER refuse BEFORE INSERT ON quota_history
             WHEN NEW.account_id='a' BEGIN SELECT RAISE(ABORT, 'no'); END";
        f.s.db.with(|c| c.execute_batch(refuse)).unwrap();
        TestLog::panicking_at(NOT_WRITTEN)
    } else {
        TestLog::listen()
    };

    let later = Utc::now() + Duration::minutes(40);
    let run = f.s.scheduler.run_once(later).await.unwrap();
    assert_eq!(run.plan.due_now_grant_ids(), ["a:full", "x:full"]);
    let panics = refresher.panics.load(Ordering::SeqCst) + log.lines(NOT_WRITTEN).len();
    assert_eq!(panics, 1);
    assert_eq!(log.lines("hunter2"), [""; 0]);
    assert_eq!(f.resets(), ["a:full", "a:full", "x:full"]);
    let ids = f.p.claude_ids.lock().clone();
    assert_eq!(ids[0], ids[1], "the same request");
    let again = row("a:full");
    assert_eq!(again.request_id, first.request_id);
    assert_eq!(
        (again.status, again.attempts),
        (RedemptionStatus::Ambiguous, 2)
    );
    assert_eq!(row("x:full").status, RedemptionStatus::Redeemed);

    // The check works again and finds it used: it is not sent a third time.
    drop(log);
    refresher.recovered.store(true, Ordering::SeqCst);
    f.upstream("a", |a| a.grants.clear());
    assert_eq!(f.spend("a:full").await, "redeemed");
    assert_eq!(row("a:full").request_id, first.request_id);
    assert_eq!(f.resets().len(), 3);
}

/// Counts its calls and panics in each.
struct PanickingHook(AtomicUsize);

#[async_trait::async_trait]
impl PostPollHook for PanickingHook {
    async fn after_poll(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("{PANIC_TEXT}");
    }
}

/// A poll after a reset that panics leaves the later ones to come.
#[tokio::test]
async fn a_poll_after_a_reset_that_panics_does_not_end_the_others() {
    let f = fixture(TRIES).await;
    let hook = Arc::new(PanickingHook(AtomicUsize::new(0)));
    f.s.poller.set_hook(hook.clone());
    f.upstream("a", |a| a.always_fails = true);
    assert_eq!(f.spend("a:full").await, "redeemed");
    assert!(within(|| f.polls("a") == TRIES.len()).await);
    assert!(within(|| hook.0.load(Ordering::SeqCst) == TRIES.len()).await);
    assert!(!f.task.is_finished());
    f.stop.send(true).unwrap();
    f.task.await.unwrap();
}

/// After a hot swap the settings are the new process's. A pass that still
/// runs in the old one goes by them, and sends nothing when it cannot load
/// them.
#[tokio::test]
async fn a_handed_over_process_sends_no_reset_without_the_new_settings() {
    let f = fixture_with(&[], &["x"]).await;
    let path = f.s.config.path().unwrap().to_path_buf();
    let good = std::fs::read_to_string(&path).unwrap();
    let unknown = format!("{good}\n[auth]\nportal = \"passkey\"\n");
    f.s.config.set_handed_over(true);
    std::fs::write(&path, &unknown).unwrap();
    assert!(f.s.scheduler.run_once(Utc::now()).await.is_err());
    assert_eq!(f.resets(), [""; 0]);

    let paused = format!("{good}\n[reset_policy]\nauto_consume_enabled = false\n");
    std::fs::write(&path, paused).unwrap();
    assert_eq!(f.pass(Utc::now()).await, [""; 0]);

    // It loads, and no longer does while the first of two resets runs.
    std::fs::write(&path, &good).unwrap();
    for id in ["a", "x"] {
        f.upstream(id, |a| a.slow_reset = true);
    }
    let scheduler = f.s.scheduler.clone();
    let pass = tokio::spawn(async move { scheduler.run_once(Utc::now()).await.unwrap() });
    assert!(within(|| f.resets().len() == 1).await);
    std::fs::write(&path, &unknown).unwrap();
    f.p.gate.send_replace(true);
    let run = pass.await.unwrap();
    assert_eq!(run.plan.due_now.len(), 2, "{:?}", run.plan.due_now);
    assert_eq!(run.redemptions.len(), 1, "{:?}", run.redemptions);
    assert_eq!(f.resets().len(), 1);
}

/// The router is started again right after a reset: its first pass finds it
/// in the ledger, and the account is polled.
#[tokio::test]
async fn a_restart_during_a_hold_starts_the_tries() {
    let f = fixture(TRIES).await;
    let id = "rdm_b:full_1";
    f.s.db
        .insert_redemption(id, "b:full", "b", "manual")
        .unwrap();
    f.s.db
        .update_redemption(id, RedemptionStatus::Redeemed, "reset")
        .unwrap();
    f.p.reset("b", "full");
    assert_eq!(f.pass(Utc::now()).await, [""; 0]);
    assert!(within(|| f.polls("b") > 0 && !f.held("b")).await);
    f.pass(past_the_limit()).await;
    assert_eq!(f.resets(), ["b:full"]);
}

/// The account cannot be read, so its used reset is still listed. Used again
/// by hand, nothing is sent, and the hold does not run again.
#[tokio::test]
async fn a_used_reset_spent_again_does_not_renew_the_hold() {
    let f = fixture(TRIES).await;
    f.upstream("a", |a| a.always_fails = true);
    assert_eq!(f.pass(Utc::now()).await, ["a:full"]);
    let sent = Utc::now();
    assert!(within(|| f.polls("a") == TRIES.len()).await);
    all_tries().await;
    assert_eq!(f.spend("a:full").await, "redeemed");
    let limit = sent + Duration::seconds(UNCLEAR_HOLD_MAX_SECS + 1);
    assert!(f.held("a"));
    assert!(!f.held_at("a", limit));
    all_tries().await;
    assert_eq!(f.polls("a"), TRIES.len(), "no new reset to poll after");
    assert_eq!(f.resets(), ["a:full"]);
}

/// The resets the Codex accounts sent.
fn codex_resets(f: &Fixture) -> Vec<String> {
    let mut all = f.resets();
    all.retain(|r| r.starts_with(['x', 'y']));
    all
}

/// `x` used its reset, its list of resets no longer loads, and both Codex
/// accounts are out.
async fn used_while_its_list_fails() -> Fixture {
    let f = fixture_with(&[], &["x", "y"]).await;
    f.pass(Utc::now()).await;
    assert_eq!(codex_resets(&f), ["x:full"]);
    f.upstream("x", |x| {
        x.list_fails = true;
        x.windows = x.before;
    });
    let h = f.s.poller.poll_accounts(Some("x"), false).await;
    assert_eq!(h[0].status, "active");
    let stored = f.s.db.list_grants().unwrap();
    assert!(stored.iter().any(|g| g.id == "x:full"), "kept: unknown");
    f
}

/// The used one is not picked again, so `y`'s goes.
#[tokio::test]
async fn a_used_reset_does_not_block_a_good_one_while_the_list_fails() {
    let f = used_while_its_list_fails().await;
    let picked = f.pass(past_the_limit()).await;
    assert!(picked.contains(&"y:full".to_string()), "{picked:?}");
    assert_eq!(codex_resets(&f), ["x:full", "y:full"]);
}

/// The views do not count the used one either.
#[tokio::test]
async fn the_views_leave_a_used_reset_out_while_the_list_fails() {
    let f = used_while_its_list_fails().await;
    let input = f.s.control.calibrated_input(None).unwrap();
    let left = |id: &str| input.grants.iter().any(|g| g.id == id);
    assert!(!left("x:full") && left("y:full"));
    let accounts = f.s.control.accounts_list().await.unwrap();
    let account = |id: &str| {
        let all = accounts["accounts"].as_array().unwrap();
        all.iter().find(|a| a["id"] == id).unwrap()["grants"].clone()
    };
    assert_eq!(account("x"), json!([]));
    assert_eq!(account("y")[0]["id"], "y:full");
    // Asked what it would bring, the answer is not that it is unknown.
    let args = json!({"grant_id": "x:full", "dry_run": true});
    let e = f.s.control.reset_spend(args).await.unwrap_err();
    assert!(e.to_string().contains("already used"), "{e}");
}

/// The last reset is dated later than now: the clock was set back since. The
/// next one is still held and polled.
#[tokio::test]
async fn a_reset_after_the_clock_was_set_back_starts_the_tries() {
    let f = fixture(TRIES).await;
    f.upstream("b", |b| b.always_fails = true);
    let id = "rdm_b:other_1";
    f.s.db
        .insert_redemption(id, "b:other", "b", "manual")
        .unwrap();
    f.s.db
        .update_redemption(id, RedemptionStatus::Redeemed, "reset")
        .unwrap();
    let later = Utc::now() + Duration::minutes(10);
    f.s.db
        .with(|c| c.execute("UPDATE redemptions SET updated_at=?1", [later.to_rfc3339()]))
        .unwrap();
    assert_eq!(f.pass(Utc::now()).await, [""; 0]);
    assert!(within(|| f.polls("b") == TRIES.len()).await);
    assert_eq!(f.spend("b:full").await, "redeemed");
    let again = within(|| f.polls("b") >= 2 * TRIES.len()).await;
    assert!(again, "{}", f.polls("b"));
    assert!(f.held("b"));
}

/// A Codex reset gets no clear answer, and then the list of resets does not
/// load: nobody knows whether it was used, so it is asked for again under the
/// same id and never taken for used.
#[tokio::test]
async fn a_reset_list_that_fails_does_not_confirm_an_unclear_reset() {
    let f = fixture_with(&[], &["x"]).await;
    let row = || f.s.db.list_redemptions(10).unwrap();
    f.upstream("x", |x| x.reset = "error");
    assert_eq!(f.spend("x:full").await, "ambiguous");
    let first = row().remove(0);

    f.upstream("x", |x| x.list_fails = true);
    assert_eq!(f.spend("x:full").await, "ambiguous");
    let rows = row();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].request_id, first.request_id);
    assert_eq!(rows[0].attempts, 2);
    let ids = f.p.codex_ids.lock().clone();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1]);
    // The plan and the API still have it.
    let grants = f.s.db.list_grants().unwrap();
    assert!(grants.iter().any(|g| g.id == "x:full"));

    // The list loads again, without the reset: it was used.
    f.upstream("x", |x| {
        x.list_fails = false;
        x.grants.clear();
    });
    assert_eq!(f.spend("x:full").await, "redeemed");
    assert_eq!(f.p.codex_ids.lock().len(), 2, "not sent again");
}

/// A Claude reset gets no clear answer, and the next usage answer does not
/// say which resets there are: it goes out again under the same id, and what
/// the provider says to that settles it.
#[tokio::test]
async fn a_claude_answer_without_its_resets_does_not_confirm_an_unclear_one() {
    let surface = json!({"cedar_ember": {
        "eligible": false, "ineligible_reason": "surface", "grants": []
    }});
    let plan = json!({"cedar_ember": {
        "eligible": false, "ineligible_reason": "plan", "grants": []
    }});
    let no_list = json!({"cedar_ember": {"eligible": true}});
    for (says, stays) in [
        (json!({}), false),
        (no_list, false),
        (plan, false),
        (surface, true),
    ] {
        for (answer, status) in [
            ("reset", "redeemed"),
            ("already_used", "redeemed"),
            ("error", "ambiguous"),
        ] {
            let case = format!("{says} {answer}");
            let f = fixture(&[]).await;
            f.upstream("a", |a| a.reset = "error");
            assert_eq!(f.spend("a:full").await, "ambiguous", "{case}");
            let first = f.s.db.list_redemptions(10).unwrap().remove(0);

            f.upstream("a", |a| {
                a.instead_of_list = Some(says.clone());
                a.reset = answer;
            });
            assert_eq!(f.spend("a:full").await, status, "{case}");
            let rows = f.s.db.list_redemptions(10).unwrap();
            assert_eq!(rows.len(), 1, "{case}");
            assert_eq!(rows[0].request_id, first.request_id, "{case}");
            assert_eq!(rows[0].attempts, 2, "{case}");
            let ids = f.p.claude_ids.lock().clone();
            assert_eq!(ids.len(), 2, "sent again: {case}");
            assert_eq!(ids[0], ids[1], "{case}");
            let grants = f.s.db.list_grants().unwrap();
            assert_eq!(grants.iter().any(|g| g.id == "a:full"), stays, "{case}");
        }
    }
}

/// A Claude list without the unclear reset still says that it was used.
#[tokio::test]
async fn a_claude_list_without_an_unclear_reset_confirms_it() {
    for says in [
        json!({"cedar_ember": {"grants": []}}),
        json!({"cedar_ember": []}),
        json!({"cedar_ember": {"eligible": true, "grants": [{"id": "other"}]}}),
    ] {
        let f = fixture(&[]).await;
        f.upstream("a", |a| a.reset = "error");
        assert_eq!(f.spend("a:full").await, "ambiguous", "{says}");
        f.upstream("a", |a| a.instead_of_list = Some(says.clone()));
        assert_eq!(f.spend("a:full").await, "redeemed", "{says}");
        assert_eq!(f.p.claude_ids.lock().len(), 1, "not sent again: {says}");
    }
}

/// The answer about the resets of `id` (`a`: Claude, `x`: Codex) that lists
/// `entries`.
fn list_of(id: &str, entries: &Value) -> Value {
    match id {
        "x" => json!({ "credits": entries }),
        _ => json!({"cedar_ember": {"eligible": true, "grants": entries}}),
    }
}

/// `id` has a reset with two uses left, whose first try got no clear answer;
/// from now on its list is `says`, which was not read yet.
async fn unclear_at_two(id: &str, says: &Value) -> Fixture {
    let codex: &[_] = if id == "x" { &["x"] } else { &[] };
    let f = fixture_with(&[], codex).await;
    let two = list_of(id, &json!([{"id": "full", "resets_left": 2}]));
    f.upstream(id, |a| {
        a.instead_of_list = Some(two);
        a.reset = "error";
    });
    f.s.poller.poll_accounts(Some(id), false).await;
    let grant = format!("{id}:full");
    assert_eq!(f.spend(&grant).await, "ambiguous", "{says}");
    f.upstream(id, |a| a.instead_of_list = Some(says.clone()));
    f
}

/// [`unclear_at_two`], and then a poll reads `says`.
async fn unclear_with_two_left(id: &str, says: &Value) -> Fixture {
    let f = unclear_at_two(id, says).await;
    let h = f.s.poller.poll_accounts(Some(id), false).await;
    assert_eq!(h[0].status, "active", "{says}");
    let stored = f.s.db.get_grant(&format!("{id}:full")).unwrap();
    let stored = stored.expect("stored");
    assert_eq!(stored.resets_left, 1, "{says}");
    f
}

/// The unclear try of [`unclear_with_two_left`] goes out again under its id
/// after `says`, and the provider settles it.
async fn goes_out_again(id: &str, says: &Value) {
    for (answer, status) in [("error", "ambiguous"), ("already_used", "redeemed")] {
        let case = format!("{id} {says} {answer}");
        let f = unclear_with_two_left(id, says).await;
        let first = f.s.db.list_redemptions(10).unwrap().remove(0);
        let codex = id == "x" && answer == "already_used";
        let answer = if codex { "already_redeemed" } else { answer };
        f.upstream(id, |a| a.reset = answer);
        assert_eq!(f.spend(&format!("{id}:full")).await, status, "{case}");
        let rows = f.s.db.list_redemptions(10).unwrap();
        assert_eq!(rows.len(), 1, "{case}");
        assert_eq!(rows[0].request_id, first.request_id, "{case}");
        assert_eq!(rows[0].attempts, 2, "{case}");
        let sent = if id == "x" {
            &f.p.codex_ids
        } else {
            &f.p.claude_ids
        };
        let ids = sent.lock().clone();
        assert_eq!(ids.len(), 2, "sent again: {case}");
        assert_eq!(ids[0], ids[1], "{case}");
    }
}

/// A list for an account that is not eligible shows fewer uses left: that is
/// stored, but the unclear try goes out again under its id and the provider
/// settles it.
#[tokio::test]
async fn a_lower_count_for_an_account_not_eligible_does_not_confirm_an_unclear_reset() {
    for entry in [
        json!({"id": "full", "resets_left": 1}),
        json!({"id": "full"}),
    ] {
        let says = json!({"cedar_ember": {
            "eligible": false, "ineligible_reason": "plan", "grants": [entry]
        }});
        goes_out_again("a", &says).await;
    }
}

/// An entry that names no count, or one that is no number, may still have two
/// uses left: the 1 it is stored with confirms nothing. Only a list without
/// the reset does.
#[tokio::test]
async fn an_entry_without_a_count_does_not_confirm_an_unclear_reset() {
    for id in ["a", "x"] {
        for entry in [
            json!({"id": "full"}),
            json!({"id": "full", "count": "x"}),
            json!({"id": "full", "count": "NaN"}),
            json!({"id": "full", "resets_left": null}),
        ] {
            goes_out_again(id, &list_of(id, &json!([entry]))).await;
        }
        let f = unclear_with_two_left(id, &list_of(id, &json!([{"id": "full"}]))).await;
        let gone = list_of(id, &json!([]));
        f.upstream(id, |a| a.instead_of_list = Some(gone));
        assert_eq!(f.spend(&format!("{id}:full")).await, "redeemed", "{id}");
        assert_eq!(f.resets().len(), 1, "not sent again: {id}");
    }
}

/// Whether a list of `entries` alone confirms a try made at two uses left. If
/// not, it went out again as the same request, which settled it.
async fn confirmed_by(id: &str, entries: &Value) -> bool {
    let case = format!("{id} {entries}");
    let f = unclear_at_two(id, &list_of(id, entries)).await;
    let used = match id {
        "x" => "already_redeemed",
        _ => "already_used",
    };
    f.upstream(id, |a| a.reset = used);
    assert_eq!(f.spend(&format!("{id}:full")).await, "redeemed", "{case}");
    assert_eq!(f.s.db.list_redemptions(10).unwrap().len(), 1, "{case}");
    let mut ids = f.p.claude_ids.lock().clone();
    ids.extend(f.p.codex_ids.lock().clone());
    assert!(ids.iter().all(|sent| *sent == ids[0]), "{case}: {ids:?}");
    ids.len() == 1
}

/// The ones of `lists` that confirm a try made at two uses left.
async fn confirming(lists: &[Value]) -> Vec<String> {
    let mut all = Vec::new();
    for id in ["a", "x"] {
        for entries in lists {
            if confirmed_by(id, entries).await {
                all.push(format!("{id} {entries}"));
            }
        }
    }
    all
}

/// A list that names the reset twice does not say how many are left.
#[tokio::test]
async fn a_reset_listed_twice_does_not_confirm_an_unclear_one() {
    let lists = [
        json!([{"id": "full"}, {"id": "full", "count": 2}]),
        json!([{"id": "full", "count": 1}, {"id": "full", "count": 2}]),
        json!([{"id": "full", "count": 2}, {"id": "full", "count": 0}]),
        json!([{"id": "full", "count": 1}, {"id": "full", "count": 1}]),
        json!([{"id": "full", "count": 0}, {"grant_id": "full", "count": 0}]),
    ];
    assert_eq!(confirming(&lists).await, [""; 0]);
}

/// Only a whole number of 0 or more says how many uses are left.
#[tokio::test]
async fn an_odd_count_does_not_confirm_an_unclear_reset() {
    let entry = |count: Value| json!([{"id": "full", "count": count}]);
    let odd = [
        json!("-inf"),
        json!("inf"),
        json!("1e400"),
        json!(-1),
        json!("-1"),
        json!(0.5),
        json!(1.5),
        json!("1%"),
        json!("2%"),
        json!(4294967296_u64),
        json!(true),
    ];
    assert_eq!(confirming(&odd.map(entry)).await, [""; 0]);
    let whole = [json!(0), json!(1), json!("1"), json!(1.0)].map(entry);
    assert_eq!(confirming(&whole).await.len(), 2 * whole.len());
}

/// An entry without an id cannot be sent: it is not stored, and never picked
/// beside a good one or alone.
#[tokio::test]
async fn an_entry_without_an_id_is_never_picked() {
    let f = fixture_with(&[], &["x"]).await;
    for id in ["b", "c"] {
        f.upstream(id, |a| a.grants.clear());
    }
    let nameless = json!({"label": "One full limit reset", "resets_left": 1});
    for (entries, picked) in [
        (json!([nameless]), vec![]),
        (
            json!([nameless, {"id": "full", "resets_left": 1}]),
            vec!["a:full", "x:full"],
        ),
    ] {
        for id in ["a", "x"] {
            let says = list_of(id, &entries);
            f.upstream(id, |a| a.instead_of_list = Some(says));
        }
        f.s.poller.poll_accounts(None, false).await;
        let stored = f.s.db.list_grants().unwrap();
        let ids: Vec<_> = stored.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(ids, picked, "{entries}");
        let mut due = f.pass(Utc::now()).await;
        due.sort();
        assert_eq!(due, picked, "{entries}");
        let mut sent = f.resets();
        sent.sort();
        assert_eq!(sent, picked, "{entries}");
    }
}

/// The same count from a list that counts confirms it: nothing is sent.
#[tokio::test]
async fn a_lower_count_in_a_list_confirms_an_unclear_reset() {
    for id in ["a", "x"] {
        let says = list_of(id, &json!([{"id": "full", "resets_left": 1}]));
        let f = unclear_with_two_left(id, &says).await;
        assert_eq!(f.spend(&format!("{id}:full")).await, "redeemed", "{id}");
        let rows = f.s.db.list_redemptions(10).unwrap();
        assert_eq!((rows.len(), rows[0].attempts), (1, 1), "{id}");
        assert_eq!(f.resets().len(), 1, "not sent again: {id}");
    }
}
