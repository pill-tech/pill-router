//! Harness sessions are closed (ACP `session/close`) however a routed session
//! ends, harness workers are recycled when sessions cannot be closed, and
//! concurrent sessions per account are bounded.
//!
//! The mock harness runs a real `sleep` worker per session (`mock-spawn-child`),
//! the way `claude-agent-acp` runs one `claude` process per session, so every
//! test checks that no worker outlives its session.
#![cfg(unix)]

mod common;

use common::{Env, env};
use pill_router_acp::protocol::codes;
use pill_router_acp::{
    AcpError, CloseOutcome, ConnCtx, HarnessAccountMetrics, HarnessMetrics, Message, PromptEvent,
    RequestId, RpcError,
};
use pill_router_core::config::AccountConfig;
use pill_router_core::config::HarnessBinary;
use pill_router_core::routing::{LockKind, account_key};
use pill_router_core::{CallerIdentity, RouterConfig, SubscriptionProvider};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MODEL: &str = "claude-opus-5-5";

fn home(e: &Env, id: &str) -> PathBuf {
    e.home(SubscriptionProvider::ClaudeCode, id)
}

/// Create a marker file in `id`'s home.
fn flag(e: &Env, id: &str, name: &str) {
    let h = home(e, id);
    std::fs::create_dir_all(&h).unwrap();
    std::fs::write(h.join(name), "1").unwrap();
}

fn lines(e: &Env, id: &str, name: &str) -> Vec<String> {
    std::fs::read_to_string(home(e, id).join(name))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn count(e: &Env, id: &str, method: &str) -> usize {
    lines(e, id, "mock-methods.log")
        .iter()
        .filter(|m| *m == method)
        .count()
}

fn worker_pids(e: &Env, id: &str) -> Vec<i32> {
    lines(e, id, "mock-child-pids")
        .iter()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

fn account(e: &Env, id: &str) -> AccountConfig {
    e.config.current().account(id).cloned().unwrap()
}

fn text(t: &str) -> Vec<Value> {
    vec![json!({"type": "text", "text": t})]
}

async fn collect(mut rx: pill_router_acp::PromptEvents) -> Vec<PromptEvent> {
    let mut v = Vec::new();
    while let Some(ev) = rx.recv().await {
        v.push(ev);
    }
    v
}

fn is_done(events: &[PromptEvent]) -> bool {
    matches!(events.last(), Some(PromptEvent::Done { .. }))
}

/// Whether `pid` is a running (not exited, not zombie) process.
async fn running(pid: i32) -> bool {
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                let state = stat
                    .rfind(')')
                    .and_then(|i| stat[i + 1..].split_whitespace().next())
                    .unwrap_or("");
                state != "Z" && state != "X"
            }
            Err(_) => false,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = tokio::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .await
            .unwrap();
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        !s.is_empty() && !s.starts_with('Z')
    }
}

async fn assert_gone(pids: &[i32]) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut alive = Vec::new();
        for &p in pids {
            if running(p).await {
                alive.push(p);
            }
        }
        if alive.is_empty() {
            return;
        }
        assert!(Instant::now() < deadline, "still running: {alive:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Poll `cond` until it holds (or fail after 10s with `what`).
async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn caller(key: &str) -> ConnCtx {
    ConnCtx::connection(
        "ws",
        CallerIdentity {
            api_key_id: Some(key.into()),
            allowed_models: vec![],
            private: false,
        },
    )
}

/// An interactive ACP client on its own connection.
struct Conn {
    e_router: Arc<pill_router_acp::AcpRouter>,
    ctx: ConnCtx,
    tx: pill_router_acp::ClientSink,
    _rx: pill_router_acp::ClientQueue,
    next: i64,
}

impl Conn {
    fn new(e: &Env, key: &str) -> Self {
        let (tx, rx) = e.router.client_channel();
        Self {
            e_router: e.router.clone(),
            ctx: caller(key),
            tx,
            _rx: rx,
            next: 0,
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next += 1;
        let msg = Message::request(RequestId::Num(self.next), method, params);
        match self
            .e_router
            .handle_with(msg, Some(&self.tx), &self.ctx)
            .await
        {
            Some(Message::Response { result, .. }) => result,
            other => panic!("expected a response, got {other:?}"),
        }
    }

    async fn open(&mut self) -> String {
        let r = self
            .call("session/new", json!({"cwd": "/tmp", "mcpServers": []}))
            .await
            .expect("session/new");
        r["sessionId"].as_str().unwrap().to_string()
    }

    async fn close(&mut self, sid: &str) -> Result<Value, RpcError> {
        self.call("session/close", json!({"sessionId": sid})).await
    }
}

#[tokio::test]
async fn one_shot_prompts_close_their_session_and_keep_the_harness_warm() {
    let e = env("strict_priority");
    flag(&e, "a1", "mock-spawn-child");

    let events = collect(
        e.router
            .run_prompt_on_account("a1", MODEL, text("hi"))
            .await
            .unwrap(),
    )
    .await;
    assert!(is_done(&events), "{events:?}");
    wait_for("mock-1 closed", || {
        lines(&e, "a1", "mock-closed-sessions") == ["mock-1"]
    })
    .await;
    assert_gone(&worker_pids(&e, "a1")).await;
    let child = e.harness.current("a1").expect("harness stays warm");
    wait_for("slot released", || e.router.sessions_in_use("a1") == 0).await;
    assert_eq!(child.active_sessions(), 0);
    assert_eq!(child.unclosed_sessions(), 0);

    // The pooled bridge closes its session too, on the same warm harness.
    let events = collect(
        e.router
            .run_prompt(MODEL, None, text("again"))
            .await
            .unwrap(),
    )
    .await;
    assert!(is_done(&events), "{events:?}");
    wait_for("mock-2 closed", || {
        lines(&e, "a1", "mock-closed-sessions") == ["mock-1", "mock-2"]
    })
    .await;
    let pids = worker_pids(&e, "a1");
    assert_eq!(pids.len(), 2);
    assert_gone(&pids).await;
    assert!(Arc::ptr_eq(&child, &e.harness.current("a1").unwrap()));
    assert_eq!(count(&e, "a1", "initialize"), 1);
    assert!(e.router.sessions().is_empty());
}

#[tokio::test]
async fn caller_disconnect_and_timeout_cancel_then_close_the_session() {
    let e = env("strict_priority");
    flag(&e, "a1", "mock-spawn-child");
    e.set_mode("a1", "hang");

    // The caller goes away mid-turn.
    let rx = e
        .router
        .run_prompt_on_account("a1", MODEL, text("x"))
        .await
        .unwrap();
    wait_for("prompt sent", || count(&e, "a1", "session/prompt") == 1).await;
    let child = e.harness.current("a1").unwrap();
    let started = Instant::now();
    drop(rx);
    wait_for("mock-1 closed", || {
        lines(&e, "a1", "mock-closed-sessions") == ["mock-1"]
    })
    .await;
    assert!(started.elapsed() < Duration::from_secs(5));
    let log = lines(&e, "a1", "mock-methods.log");
    let cancel = log.iter().position(|m| m == "session/cancel").unwrap();
    let close = log.iter().position(|m| m == "session/close").unwrap();
    assert!(cancel < close, "{log:?}");
    assert_gone(&worker_pids(&e, "a1")).await;
    wait_for("session dropped", || e.router.sessions().is_empty()).await;
    // The harness records the close before it answers it, and the session
    // leaves the registry before its teardown ends, so `session/close` can
    // still be in flight here. The slot is freed only once that answer is in.
    wait_for("slot released", || e.router.sessions_in_use("a1") == 0).await;
    // The abandoned prompt no longer counts as in flight.
    assert!(!child.has_in_flight());

    // A prompt that times out is cancelled and closed the same way.
    e.config
        .update(|c| {
            c.acp.prompt_timeout_secs = 1;
            Ok(())
        })
        .unwrap();
    let events = collect(
        e.router
            .run_prompt_on_account("a1", MODEL, text("y"))
            .await
            .unwrap(),
    )
    .await;
    match events.last().unwrap() {
        PromptEvent::Error { message, .. } => assert!(message.contains("timed out"), "{message}"),
        other => panic!("{other:?}"),
    }
    wait_for("mock-2 closed", || {
        lines(&e, "a1", "mock-closed-sessions") == ["mock-1", "mock-2"]
    })
    .await;
    assert_gone(&worker_pids(&e, "a1")).await;
    wait_for("slot released", || e.router.sessions_in_use("a1") == 0).await;
    assert!(Arc::ptr_eq(&child, &e.harness.current("a1").unwrap()));
    assert!(!child.has_in_flight());
}

#[tokio::test]
async fn abandoned_sessions_after_a_refused_model_or_failover_are_closed() {
    // A refused harness model abandons the fresh harness session.
    let e = env("strict_priority");
    flag(&e, "a1", "mock-spawn-child");
    e.config
        .update(|c| {
            for m in &mut c.models {
                for t in &mut m.tiers {
                    if let pill_router_core::routing::TierTarget::SubscriptionPool {
                        harness_model,
                        ..
                    } = &mut t.target
                    {
                        *harness_model = Some("bad-model".into());
                    }
                }
            }
            Ok(())
        })
        .unwrap();
    let err = e
        .router
        .run_prompt_on_account("a1", MODEL, text("hi"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, pill_router_acp::AcpError::ModelUnsupported(..)),
        "{err:?}"
    );
    wait_for("refused session closed", || {
        lines(&e, "a1", "mock-closed-sessions") == ["mock-1"]
    })
    .await;
    assert_gone(&worker_pids(&e, "a1")).await;
    wait_for("slot released", || e.router.sessions_in_use("a1") == 0).await;

    // A limit before any output moves the session to a2; a1's session is closed.
    let e = env("strict_priority");
    flag(&e, "a1", "mock-spawn-child");
    flag(&e, "a2", "mock-spawn-child");
    e.set_mode("a1", "quota");
    let mut c = common::Client::new(e.router.clone());
    let (sid, meta) = c.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a1");
    c.prompt(&sid, "work").await.unwrap();
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a2"));
    wait_for("a1 session closed", || {
        lines(&e, "a1", "mock-closed-sessions") == ["mock-1"]
    })
    .await;
    assert_gone(&worker_pids(&e, "a1")).await;
    assert!(lines(&e, "a2", "mock-closed-sessions").is_empty());
    assert_eq!(worker_pids(&e, "a2").len(), 1);
    assert!(running(worker_pids(&e, "a2")[0]).await);
    wait_for("a1 slot released", || e.router.sessions_in_use("a1") == 0).await;
    assert_eq!(e.router.sessions_in_use("a2"), 1);
}

#[tokio::test]
async fn client_session_close_is_advertised_owned_and_closes_the_harness_session() {
    let e = env("strict_priority");
    flag(&e, "a1", "mock-spawn-child");
    let mut owner = Conn::new(&e, "k1");
    let mut other = Conn::new(&e, "k2");

    let init = owner
        .call("initialize", json!({"protocolVersion": 1}))
        .await
        .unwrap();
    assert_eq!(
        init["agentCapabilities"]["sessionCapabilities"]["close"],
        json!({})
    );

    let sid = owner.open().await;
    // Another key cannot see (or close) the session.
    let err = other.close(&sid).await.unwrap_err();
    assert_eq!(err.code, codes::SESSION_NOT_FOUND);
    assert!(e.router.has_session(&sid));
    let err = owner.call("session/close", json!({})).await.unwrap_err();
    assert_eq!(err.code, codes::INVALID_PARAMS);

    assert_eq!(owner.close(&sid).await.unwrap(), json!({}));
    assert!(!e.router.has_session(&sid));
    wait_for("mock-1 closed", || {
        lines(&e, "a1", "mock-closed-sessions") == ["mock-1"]
    })
    .await;
    assert_gone(&worker_pids(&e, "a1")).await;
    let err = owner.close(&sid).await.unwrap_err();
    assert_eq!(err.code, codes::SESSION_NOT_FOUND);
    wait_for("slot released", || e.router.sessions_in_use("a1") == 0).await;
    assert!(e.harness.is_live("a1"));
}

#[tokio::test]
async fn harness_without_close_capability_gets_no_close_and_stays_warm_until_the_cap() {
    let e = env("strict_priority");
    e.config
        .update(|c| {
            c.acp.max_unclosed_sessions_per_harness = 3;
            Ok(())
        })
        .unwrap();
    flag(&e, "a1", "mock-spawn-child");
    flag(&e, "a1", "mock-close-unsupported");
    let child = e.harness.child(&account(&e, "a1")).await.unwrap();
    // Read from `initialize`: no `sessionCapabilities.close`.
    assert!(child.close_unsupported());
    let mut c = Conn::new(&e, "k1");
    let s1 = c.open().await;
    let s2 = c.open().await;
    c.close(&s1).await.unwrap();
    c.close(&s2).await.unwrap();
    wait_for("two unclosed", || child.unclosed_sessions() == 2).await;
    wait_for("slots released", || e.router.sessions_in_use("a1") == 0).await;
    // Not abnormal: the unused harness stays warm, and is never asked to close.
    assert_eq!(child.abnormal_unclosed_sessions(), 0);
    assert!(child.is_alive());
    assert!(Arc::ptr_eq(&child, &e.harness.current("a1").unwrap()));
    assert_eq!(count(&e, "a1", "session/close"), 0);
    let pids = worker_pids(&e, "a1");
    assert_eq!(pids.len(), 2);
    for &p in &pids {
        assert!(running(p).await);
    }

    // The cap drains it, and it stops with its last session.
    let s3 = c.open().await;
    c.close(&s3).await.unwrap();
    wait_for("recycled at the cap", || !child.is_alive()).await;
    assert_gone(&worker_pids(&e, "a1")).await;
    assert_eq!(count(&e, "a1", "session/close"), 0);
    assert_eq!(e.harness.draining_count(), 0);

    // The next request starts a fresh harness without errors.
    let events = collect(
        e.router
            .run_prompt_on_account("a1", MODEL, text("hi"))
            .await
            .unwrap(),
    )
    .await;
    assert!(is_done(&events), "{events:?}");
    assert_eq!(count(&e, "a1", "initialize"), 2);
    wait_for("slot released", || e.router.sessions_in_use("a1") == 0).await;
    assert!(e.harness.is_live("a1"));
}

#[tokio::test]
async fn advertised_but_missing_close_is_asked_once_then_cached() {
    let e = env("strict_priority");
    flag(&e, "a1", "mock-spawn-child");
    flag(&e, "a1", "mock-close-method-not-found");
    let child = e.harness.child(&account(&e, "a1")).await.unwrap();
    assert!(!child.close_unsupported());
    let mut c = Conn::new(&e, "k1");
    let s1 = c.open().await;
    let s2 = c.open().await;
    c.close(&s1).await.unwrap();
    wait_for("first close refused", || child.unclosed_sessions() == 1).await;
    assert!(child.close_unsupported());
    c.close(&s2).await.unwrap();
    wait_for("second unclosed", || child.unclosed_sessions() == 2).await;
    // Asked once; never again after "method not found".
    assert_eq!(count(&e, "a1", "session/close"), 1);
    assert_eq!(child.abnormal_unclosed_sessions(), 0);
    wait_for("slots released", || e.router.sessions_in_use("a1") == 0).await;
    assert!(child.is_alive());
}

#[tokio::test]
async fn abnormal_unclosed_sessions_recycle_the_harness_once_unused() {
    let e = env("strict_priority");
    flag(&e, "a1", "mock-spawn-child");

    // A failed close (one-shot through the router).
    flag(&e, "a1", "mock-close-error");
    let first = e.harness.child(&account(&e, "a1")).await.unwrap();
    let events = collect(
        e.router
            .run_prompt_on_account("a1", MODEL, text("hi"))
            .await
            .unwrap(),
    )
    .await;
    assert!(is_done(&events), "{events:?}");
    wait_for("recycled after a failed close", || !first.is_alive()).await;
    assert_eq!(first.abnormal_unclosed_sessions(), 1);
    assert_gone(&worker_pids(&e, "a1")).await;
    std::fs::remove_file(home(&e, "a1").join("mock-close-error")).unwrap();

    // An unanswered close.
    flag(&e, "a1", "mock-close-hang");
    let acct = account(&e, "a1");
    let guard = e.harness.acquire_session_child(&acct).await.unwrap();
    let second = guard.child().clone();
    assert!(!Arc::ptr_eq(&first, &second));
    let created = second
        .request(
            "session/new",
            json!({"cwd": "/tmp", "mcpServers": []}),
            Some(Duration::from_secs(10)),
        )
        .await
        .unwrap();
    let sid = created["sessionId"].as_str().unwrap().to_string();
    let started = Instant::now();
    let outcome = second
        .close_session_with_timeout(&sid, Duration::from_millis(200))
        .await;
    assert_eq!(outcome, CloseOutcome::Failed);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(second.abnormal_unclosed_sessions(), 1);
    drop(guard);
    e.harness.after_session_end("a1", &second).await;
    assert!(!second.is_alive());
    assert_gone(&worker_pids(&e, "a1")).await;
}

#[tokio::test]
async fn unanswered_session_new_is_abnormal_and_recycles_the_harness() {
    let e = env("strict_priority");
    flag(&e, "a1", "mock-spawn-child");
    flag(&e, "a1", "mock-new-hang");
    let child = e.harness.child(&account(&e, "a1")).await.unwrap();
    let r = e.router.clone();
    let task = tokio::spawn(async move { r.run_prompt_on_account("a1", MODEL, text("x")).await });
    wait_for("session/new sent", || worker_pids(&e, "a1").len() == 1).await;
    // The caller gives up while `session/new` is unanswered.
    task.abort();
    let _ = task.await;
    wait_for("recycled", || !child.is_alive()).await;
    assert_eq!(child.abnormal_unclosed_sessions(), 1);
    assert_gone(&worker_pids(&e, "a1")).await;
    wait_for("slot released", || e.router.sessions_in_use("a1") == 0).await;
}

#[tokio::test]
async fn dirty_harness_drains_at_the_unclosed_cap_and_ends_with_its_last_session() {
    let e = env("strict_priority");
    e.config
        .update(|c| {
            c.acp.max_unclosed_sessions_per_harness = 2;
            Ok(())
        })
        .unwrap();
    flag(&e, "a1", "mock-spawn-child");
    flag(&e, "a1", "mock-close-error");
    let old = e.harness.child(&account(&e, "a1")).await.unwrap();
    let mut c = Conn::new(&e, "k1");
    let s1 = c.open().await;
    let s2 = c.open().await;
    let s3 = c.open().await;
    let old_pids = worker_pids(&e, "a1");
    assert_eq!(old_pids.len(), 3);

    c.close(&s1).await.unwrap();
    wait_for("one unclosed", || old.unclosed_sessions() == 1).await;
    assert!(Arc::ptr_eq(&old, &e.harness.current("a1").unwrap()));
    c.close(&s2).await.unwrap();
    wait_for("draining", || old.is_draining()).await;
    assert_eq!(e.harness.draining_count(), 1);
    // Evicted, but s3 still runs on it.
    assert!(old.is_alive());
    assert!(e.harness.current("a1").is_none());

    // New sessions start a fresh harness while the old one drains.
    let s4 = c.open().await;
    let new = e.harness.current("a1").unwrap();
    assert!(!Arc::ptr_eq(&old, &new));
    assert_eq!(new.active_sessions(), 1);
    assert_eq!(count(&e, "a1", "initialize"), 2);

    // The draining harness ends with its last session, workers included.
    c.close(&s3).await.unwrap();
    wait_for("old harness stopped", || !old.is_alive()).await;
    assert_gone(&old_pids).await;
    assert_eq!(e.harness.draining_count(), 0);
    assert!(new.is_alive());
    assert!(e.router.has_session(&s4));
    let new_pid = *worker_pids(&e, "a1").last().unwrap();
    assert!(running(new_pid).await);
    e.harness.stop("a1").await;
    assert!(!new.is_alive());
    assert_gone(&[new_pid]).await;
}

#[tokio::test]
async fn concurrent_sessions_per_account_are_capped_and_queued() {
    // Pool sessions with a single usable account queue for a slot.
    let e = env("strict_priority");
    e.config
        .update(|c| {
            c.acp.max_concurrent_sessions_per_account = 2;
            for a in &mut c.accounts {
                if a.id == "a2" {
                    a.enabled = false;
                }
            }
            Ok(())
        })
        .unwrap();
    flag(&e, "a1", "mock-spawn-child");
    e.set_mode("a1", "hang");
    let r = e.router.clone();
    let rx1 = r.run_prompt(MODEL, None, text("1")).await.unwrap();
    let rx2 = r.run_prompt(MODEL, None, text("2")).await.unwrap();
    assert_eq!(e.router.sessions_in_use("a1"), 2);

    // A third waits for a slot without reaching the harness...
    let queued = {
        let r = r.clone();
        tokio::spawn(async move { r.run_prompt(MODEL, None, text("3")).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!queued.is_finished());
    assert_eq!(count(&e, "a1", "session/new"), 2);
    // ...and a waiting caller that gives up takes nothing.
    queued.abort();
    let _ = queued.await;
    assert_eq!(e.router.sessions_in_use("a1"), 2);

    let waiting = {
        let r = r.clone();
        tokio::spawn(async move { r.run_prompt(MODEL, None, text("4")).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiting.is_finished());
    // The first caller leaves: its slot goes to the waiting one.
    drop(rx1);
    let rx4 = tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("admitted once a slot freed")
        .unwrap()
        .unwrap();
    assert_eq!(count(&e, "a1", "session/new"), 3);
    assert_eq!(e.router.sessions_in_use("a1"), 2);
    assert_eq!(lines(&e, "a1", "mock-closed-sessions"), ["mock-1"]);

    drop(rx4);
    drop(rx2);
    wait_for("all slots released", || e.router.sessions_in_use("a1") == 0).await;
    assert_gone(&worker_pids(&e, "a1")).await;
}

#[tokio::test]
async fn idle_harnesses_are_pruned_but_never_with_open_sessions() {
    let e = env("strict_priority");
    flag(&e, "a1", "mock-spawn-child");
    let mut c = Conn::new(&e, "k1");
    let sid = c.open().await;
    let a1 = e.harness.current("a1").unwrap();

    let events = collect(
        e.router
            .run_prompt_on_account("a2", MODEL, text("hi"))
            .await
            .unwrap(),
    )
    .await;
    assert!(is_done(&events), "{events:?}");
    wait_for("a2 slot released", || e.router.sessions_in_use("a2") == 0).await;

    // a1 serves an open (idle) multi-turn session: never pruned.
    assert_eq!(e.harness.prune_idle_harnesses(Duration::ZERO).await, 1);
    assert!(!e.harness.is_live("a2"));
    assert!(a1.is_alive());
    assert!(running(worker_pids(&e, "a1")[0]).await);
    // A long TTL spares a recently used harness.
    assert_eq!(
        e.harness
            .prune_idle_harnesses(Duration::from_secs(3600))
            .await,
        0
    );

    c.close(&sid).await.unwrap();
    wait_for("a1 idle", || {
        a1.active_sessions() == 0 && a1.idle_for().is_some()
    })
    .await;
    assert_eq!(
        e.harness
            .prune_idle_harnesses(Duration::from_secs(3600))
            .await,
        0
    );
    assert!(a1.is_alive());
    assert_eq!(e.harness.prune_idle_harnesses(Duration::ZERO).await, 1);
    assert!(!a1.is_alive());
    assert_gone(&worker_pids(&e, "a1")).await;
    assert!(e.harness.running().await.is_empty());
}

#[tokio::test]
async fn harness_is_replaced_after_its_session_cap() {
    let e = env("strict_priority");
    e.config
        .update(|c| {
            c.acp.max_sessions_per_harness = 2;
            Ok(())
        })
        .unwrap();
    flag(&e, "a1", "mock-spawn-child");
    let mut seen: Vec<Arc<pill_router_acp::AcpChild>> = Vec::new();
    for i in 0..5 {
        let events = collect(
            e.router
                .run_prompt_on_account("a1", MODEL, text(&format!("turn {i}")))
                .await
                .unwrap(),
        )
        .await;
        assert!(is_done(&events), "turn {i}: {events:?}");
        wait_for("slot released", || e.router.sessions_in_use("a1") == 0).await;
        if let Some(c) = e.harness.current("a1")
            && !seen.iter().any(|s| Arc::ptr_eq(s, &c))
        {
            seen.push(c);
        }
    }
    // Sessions 1-2, 3-4 and 5 each ran on their own harness.
    assert_eq!(count(&e, "a1", "initialize"), 3);
    assert_eq!(lines(&e, "a1", "mock-closed-sessions").len(), 5);
    assert_gone(&worker_pids(&e, "a1")).await;
    wait_for("drained harnesses stopped", || {
        e.harness.draining_count() == 0
    })
    .await;
    let live: Vec<_> = seen.iter().filter(|c| c.is_alive()).collect();
    assert_eq!(live.len(), 1, "only the newest harness runs");
    assert_eq!(live[0].sessions_opened(), 1);
}

fn session_limit_rows(e: &Env) -> usize {
    e.db.recent_errors(200)
        .unwrap()
        .iter()
        .filter(|x| x.kind == "session_limit")
        .count()
}

fn account_of(e: &Env, sid: &str) -> Option<String> {
    e.router
        .sessions()
        .into_iter()
        .find(|s| s.session_id == sid)
        .and_then(|s| s.account_id)
}

fn set_cap(e: &Env, cap: usize) {
    e.config
        .update(|c| {
            c.acp.max_concurrent_sessions_per_account = cap;
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn pinned_prompts_on_a_full_account_fail_fast_without_a_lock() {
    let e = env("strict_priority");
    set_cap(&e, 1);
    e.set_mode("a1", "hang");
    let rx1 = e
        .router
        .run_prompt_on_account("a1", MODEL, text("1"))
        .await
        .unwrap();
    let started = Instant::now();
    let err = e
        .router
        .run_prompt_on_account("a1", MODEL, text("2"))
        .await
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(matches!(err, AcpError::AtCapacity(_)), "{err:?}");
    assert_eq!(err.to_rpc().code, codes::NO_CAPACITY);
    assert!(!err.to_string().contains("a1"), "{err}");
    assert_eq!(count(&e, "a1", "session/new"), 1);
    assert_eq!(session_limit_rows(&e), 0);
    assert!(
        e.pool
            .locks()
            .get(&account_key("a1"), e.pool.now())
            .is_none()
    );

    // Once the slot frees up, the account serves again.
    drop(rx1);
    wait_for("slot released", || e.router.sessions_in_use("a1") == 0).await;
    e.set_mode("a1", "ok");
    let events = collect(
        e.router
            .run_prompt_on_account("a1", MODEL, text("3"))
            .await
            .unwrap(),
    )
    .await;
    assert!(is_done(&events), "{events:?}");
}

#[tokio::test]
async fn full_accounts_spill_over_and_are_waited_on_when_nothing_else_is_usable() {
    let e = env("strict_priority");
    set_cap(&e, 1);
    let mut c = Conn::new(&e, "k1");
    let s1 = c.open().await;
    assert_eq!(account_of(&e, &s1).as_deref(), Some("a1"));
    // a1 is full: the next session goes straight to a2, quietly.
    let started = Instant::now();
    let s2 = c.open().await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(account_of(&e, &s2).as_deref(), Some("a2"));
    assert_eq!(session_limit_rows(&e), 0);

    // a1 full and a2 locked: the session waits for a1 instead of failing.
    c.close(&s2).await.unwrap();
    wait_for("a2 released", || e.router.sessions_in_use("a2") == 0).await;
    let until = e.pool.now() + chrono::Duration::hours(1);
    e.pool.observe_rejection(
        &account_key("a2"),
        LockKind::Hard,
        None,
        Some(until),
        "test",
    );
    let mut c3 = Conn::new(&e, "k1");
    let waiting = tokio::spawn(async move {
        c3.call("session/new", json!({"cwd": "/tmp", "mcpServers": []}))
            .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());
    c.close(&s1).await.unwrap();
    let r = tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("admitted once a1 freed up")
        .unwrap()
        .unwrap();
    assert_eq!(r["_meta"]["pillRouter"]["accountId"], "a1");
    assert_eq!(session_limit_rows(&e), 0);
}

#[tokio::test]
async fn a_draining_harness_still_counts_as_live() {
    let e = env("strict_priority");
    e.config
        .update(|c| {
            c.acp.max_sessions_per_harness = 1;
            Ok(())
        })
        .unwrap();
    flag(&e, "a1", "mock-spawn-child");
    let mut c = Conn::new(&e, "k1");
    let s1 = c.open().await;
    // Its only harness drains (session cap reached) but still runs s1.
    assert_eq!(e.harness.draining_count(), 1);
    assert!(e.harness.current("a1").is_none());
    assert!(e.harness.is_live("a1"));
    assert_eq!(e.harness.running().await, vec!["a1".to_string()]);

    c.close(&s1).await.unwrap();
    wait_for("drained harness stopped", || !e.harness.is_live("a1")).await;
    assert!(e.harness.running().await.is_empty());
    assert_eq!(e.harness.draining_count(), 0);
    assert_gone(&worker_pids(&e, "a1")).await;
}

#[tokio::test]
async fn closing_a_session_cancels_its_running_turn_then_closes_it() {
    let e = env("strict_priority");
    flag(&e, "a1", "mock-spawn-child");
    let mut c = Conn::new(&e, "k1");
    let sid = c.open().await;
    e.set_mode("a1", "hang");
    let prompt = {
        let r = e.router.clone();
        let ctx = c.ctx.clone();
        let tx = c.tx.clone();
        let sid = sid.clone();
        tokio::spawn(async move {
            let msg = Message::request(
                RequestId::Num(99),
                "session/prompt",
                json!({"sessionId": sid, "prompt": [{"type": "text", "text": "x"}]}),
            );
            r.handle_with(msg, Some(&tx), &ctx).await
        })
    };
    wait_for("prompt sent", || count(&e, "a1", "session/prompt") == 1).await;
    assert!(e.router.close_session(&sid));
    let answer = tokio::time::timeout(Duration::from_secs(10), prompt)
        .await
        .expect("the cancelled turn ends")
        .unwrap();
    match answer {
        Some(Message::Response { result, .. }) => {
            assert_eq!(result.unwrap()["stopReason"], "cancelled")
        }
        other => panic!("{other:?}"),
    }
    wait_for("closed after the turn", || {
        lines(&e, "a1", "mock-closed-sessions") == ["mock-1"]
    })
    .await;
    let log = lines(&e, "a1", "mock-methods.log");
    let cancel = log.iter().position(|m| m == "session/cancel").unwrap();
    let close = log.iter().position(|m| m == "session/close").unwrap();
    assert!(cancel < close, "{log:?}");
    assert_gone(&worker_pids(&e, "a1")).await;
}

#[tokio::test]
async fn stop_and_shutdown_end_draining_and_cached_harnesses() {
    let e = env("strict_priority");
    e.config
        .update(|c| {
            c.acp.max_sessions_per_harness = 2;
            Ok(())
        })
        .unwrap();
    flag(&e, "a1", "mock-spawn-child");
    let other = e.harness.child(&account(&e, "a2")).await.unwrap();
    let mut c = Conn::new(&e, "k1");

    // a1: one harness draining (s1, s2) and a fresh cached one (s3).
    let _s1 = c.open().await;
    let draining = e.harness.current("a1").unwrap();
    let _s2 = c.open().await;
    let _s3 = c.open().await;
    let cached = e.harness.current("a1").unwrap();
    assert!(draining.is_draining() && draining.is_alive());
    assert!(!Arc::ptr_eq(&draining, &cached));
    assert_eq!(e.harness.draining_count(), 1);
    let pids = worker_pids(&e, "a1");
    assert_eq!(pids.len(), 3);

    e.harness.stop("a1").await;
    assert!(!draining.is_alive() && !cached.is_alive());
    assert_gone(&pids).await;
    assert_eq!(e.harness.draining_count(), 0);
    assert!(other.is_alive());
    assert_eq!(e.harness.running().await, vec!["a2".to_string()]);

    // The same again, ended by `shutdown` together with a2's harness.
    let _s4 = c.open().await;
    let draining = e.harness.current("a1").unwrap();
    let _s5 = c.open().await;
    let _s6 = c.open().await;
    let cached = e.harness.current("a1").unwrap();
    assert!(draining.is_draining() && !Arc::ptr_eq(&draining, &cached));
    let pids: Vec<i32> = worker_pids(&e, "a1").into_iter().skip(3).collect();
    assert_eq!(pids.len(), 3);
    e.harness.shutdown().await;
    assert!(!draining.is_alive() && !cached.is_alive() && !other.is_alive());
    assert_gone(&pids).await;
    assert_eq!(e.harness.draining_count(), 0);
    assert!(e.harness.running().await.is_empty());
}

fn lock_hard(e: &Env, id: &str) {
    let until = e.pool.now() + chrono::Duration::hours(1);
    e.pool
        .observe_rejection(&account_key(id), LockKind::Hard, None, Some(until), "test");
}

fn update_text(ev: &PromptEvent) -> Option<String> {
    match ev {
        PromptEvent::Update(u) => u
            .pointer("/content/text")
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    }
}

#[tokio::test]
async fn a_slow_but_steady_reader_gets_every_tail_event_and_the_end() {
    let e = env("strict_priority");
    let grace = Duration::from_millis(250);
    e.router.set_tail_read_grace(grace);
    // The end of the turn waits until the caller has read everything.
    e.router.set_tail_capacity(1);
    e.set_mode("a1", "burst");
    let n = 80;
    std::fs::write(home(&e, "a1").join("mock-burst-count"), n.to_string()).unwrap();

    let mut rx = e
        .router
        .run_prompt_on_account("a1", MODEL, text("go"))
        .await
        .unwrap();
    let started = Instant::now();
    let mut texts = Vec::new();
    let mut end = None;
    // How many chunks the caller had read once the turn's slot was free and
    // its harness session closed.
    let mut released_after = None;
    while let Some(ev) = rx.recv().await {
        match update_text(&ev) {
            Some(t) => {
                texts.push(t);
                if released_after.is_none()
                    && e.router.sessions_in_use("a1") == 0
                    && lines(&e, "a1", "mock-closed-sessions") == ["mock-1"]
                {
                    released_after = Some(texts.len());
                    assert!(e.router.sessions().is_empty());
                }
                // Steady, but far slower than the harness: the turn ends
                // long before the caller has read its output.
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            None => end = Some(ev),
        }
    }
    // The slot and the harness session were freed while the caller was
    // still near the start of the output, not held for the whole drain.
    let released_after = released_after.expect("released before the drain ended");
    assert!(
        released_after < n / 2,
        "released after {released_after} of {n}"
    );
    // The drain took several times the grace, yet nothing was cut off.
    assert!(started.elapsed() > grace * 3, "{:?}", started.elapsed());
    let want: Vec<String> = (0..n).map(|i| format!("b{i}")).collect();
    assert_eq!(texts, want);
    match end {
        Some(PromptEvent::Done { account_id, .. }) => assert_eq!(account_id, "a1"),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.router.sessions_in_use("a1"), 0);
}

#[tokio::test]
async fn a_reader_that_stops_reading_is_given_up_after_the_tail_grace() {
    let e = env("strict_priority");
    let grace = Duration::from_secs(1);
    e.router.set_tail_read_grace(grace);
    e.router.set_tail_capacity(1);
    // Until the prompt's deadline it would only be waited for.
    e.config
        .update(|c| {
            c.acp.prompt_timeout_secs = 1;
            Ok(())
        })
        .unwrap();
    // `ok` streams two chunks, then ends the turn.
    let mut rx = e
        .router
        .run_prompt_on_account("a1", MODEL, text("stall"))
        .await
        .unwrap();
    let first = rx.recv().await.expect("first chunk");
    assert_eq!(update_text(&first).as_deref(), Some("echo: stall"));
    // The caller stops reading but keeps its end open: the second chunk
    // fills the buffer and the end of the turn has nowhere to go.
    let stalled = Instant::now();
    // The turn is over: its slot and harness session are freed at once,
    // without waiting for the stalled caller.
    wait_for("slot released", || e.router.sessions_in_use("a1") == 0).await;
    wait_for("mock-1 closed", || {
        lines(&e, "a1", "mock-closed-sessions") == ["mock-1"]
    })
    .await;
    assert!(stalled.elapsed() < grace, "{:?}", stalled.elapsed());
    assert!(e.router.sessions().is_empty());
    // Past the grace the stream is given up on: what was buffered is still
    // there, then the stream says so instead of ending like a whole reply.
    tokio::time::sleep_until((stalled + grace * 2).into()).await;
    let second = rx.recv().await.expect("buffered chunk");
    assert!(update_text(&second).unwrap().starts_with("home: "));
    let last = tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .expect("the stream already ended");
    assert_eq!(last, Some(PromptEvent::CallerStalled));
    assert!(rx.recv().await.is_none());
    assert_eq!(e.router.sessions_in_use("a1"), 0);
}

/// Three Claude Code accounts `a0`, `a1`, `a2` behind `claude-opus-5-5`, in
/// strict priority order.
fn three_account_env() -> Env {
    let mut cfg = RouterConfig::parse(
        r#"
        [[accounts]]
        id = "a0"
        provider = "claude_code"
        [[accounts]]
        id = "a1"
        provider = "claude_code"
        [[accounts]]
        id = "a2"
        provider = "claude_code"

        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "claude_code", accounts = ["a0", "a1", "a2"] }
        "#,
    )
    .unwrap();
    cfg.harness.binaries.insert(
        SubscriptionProvider::ClaudeCode,
        HarnessBinary {
            path: common::mock_bin(),
            args: vec![],
        },
    );
    common::env_with(cfg)
}

#[tokio::test]
async fn a_planned_account_locked_later_is_skipped_while_a_full_one_is_waited_on() {
    let e = three_account_env();
    set_cap(&e, 1);
    // Planned while every account was usable: a0, then a1, then a2.
    let mut c = Conn::new(&e, "k1");
    let sid = c.open().await;
    assert_eq!(account_of(&e, &sid).as_deref(), Some("a0"));
    // Another session fills a1 (a0 being full).
    let mut other = Conn::new(&e, "k2");
    let holder = other.open().await;
    assert_eq!(account_of(&e, &holder).as_deref(), Some("a1"));
    // After planning: a2 is locked, and a0's next turn hits its limit.
    lock_hard(&e, "a2");
    e.set_mode("a0", "quota");
    let prompt = {
        let sid = sid.clone();
        tokio::spawn(async move {
            c.call(
                "session/prompt",
                json!({"sessionId": sid, "prompt": [{"type": "text", "text": "move"}]}),
            )
            .await
        })
    };
    // Waiting on full a1; locked a2 is never tried.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!prompt.is_finished());
    assert!(
        e.pool
            .locks()
            .get(&account_key("a0"), e.pool.now())
            .is_some()
    );
    assert_eq!(count(&e, "a2", "session/new"), 0);
    assert_eq!(count(&e, "a1", "session/new"), 1);

    other.close(&holder).await.unwrap();
    let r = tokio::time::timeout(Duration::from_secs(10), prompt)
        .await
        .expect("bound once a1 freed up")
        .unwrap();
    assert_eq!(r.unwrap()["stopReason"], "end_turn");
    assert_eq!(account_of(&e, &sid).as_deref(), Some("a1"));
    assert_eq!(count(&e, "a2", "session/new"), 0);
    assert_eq!(session_limit_rows(&e), 0);
}

#[tokio::test]
async fn a_waited_on_account_that_becomes_unusable_ends_the_wait_without_a_capacity_record() {
    for how in ["locked", "disabled"] {
        let e = env("strict_priority");
        set_cap(&e, 1);
        // a2 is out before planning, a1's only slot is held.
        lock_hard(&e, "a2");
        e.set_mode("a1", "hang");
        let _hold = e
            .router
            .run_prompt_on_account("a1", MODEL, text("hold"))
            .await
            .unwrap();
        let waiting = {
            let r = e.router.clone();
            tokio::spawn(async move { r.run_prompt(MODEL, None, text("wait")).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!waiting.is_finished(), "{how}");

        let started = Instant::now();
        match how {
            "locked" => lock_hard(&e, "a1"),
            _ => {
                e.config
                    .update(|c| {
                        for a in &mut c.accounts {
                            if a.id == "a1" {
                                a.enabled = false;
                            }
                        }
                        Ok(())
                    })
                    .unwrap();
            }
        }
        let err = tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the wait ends")
            .unwrap()
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5), "{how}");
        assert!(matches!(err, AcpError::NoCapacity(_)), "{how}: {err:?}");
        assert_eq!(session_limit_rows(&e), 0, "{how}");
        assert_eq!(count(&e, "a1", "session/new"), 1, "{how}");
    }
}

#[tokio::test]
async fn harness_metrics_count_sessions_draining_and_unclosed_per_account() {
    let e = env("strict_priority");
    e.config
        .update(|c| {
            c.acp.max_unclosed_sessions_per_harness = 3;
            c.acp.max_sessions_per_harness = 3;
            Ok(())
        })
        .unwrap();
    flag(&e, "a1", "mock-close-unsupported");
    let zero = HarnessAccountMetrics::default();
    assert_eq!(e.harness.account_metrics("a1"), zero);
    assert_eq!(e.harness.metrics(), HarnessMetrics::default());
    assert_eq!(e.router.total_sessions_in_use(), 0);

    let mut c = Conn::new(&e, "k1");
    let s1 = c.open().await;
    let s2 = c.open().await;
    assert_eq!(
        e.harness.account_metrics("a1"),
        HarnessAccountMetrics {
            active_sessions: 2,
            ..zero
        }
    );
    assert_eq!(e.harness.account_metrics("a2"), zero);
    assert_eq!(e.router.total_sessions_in_use(), 2);

    // A harness without `session/close` keeps the closed session.
    c.close(&s1).await.unwrap();
    wait_for("one unclosed", || {
        e.harness.account_metrics("a1").unclosed_sessions == 1
    })
    .await;
    wait_for("one slot in use", || e.router.total_sessions_in_use() == 1).await;
    assert_eq!(e.harness.account_metrics("a1").active_sessions, 1);

    // The third session reaches the per-harness cap: the harness drains but
    // still counts for its account.
    let s3 = c.open().await;
    let want = HarnessAccountMetrics {
        active_sessions: 2,
        draining_count: 1,
        unclosed_sessions: 1,
        abnormal_unclosed_sessions: 0,
    };
    assert_eq!(e.harness.account_metrics("a1"), want);
    assert_eq!(
        e.harness.metrics(),
        HarnessMetrics {
            active_sessions: 2,
            draining_count: 1,
            unclosed_sessions: 1,
            abnormal_unclosed_sessions: 0,
        }
    );
    assert_eq!(e.router.total_sessions_in_use(), 2);

    c.close(&s2).await.unwrap();
    c.close(&s3).await.unwrap();
    wait_for("drained harness stopped", || {
        e.harness.account_metrics("a1") == zero
    })
    .await;
    assert_eq!(e.harness.metrics(), HarnessMetrics::default());
    wait_for("slots released", || e.router.total_sessions_in_use() == 0).await;

    // Failed closes are abnormal: counted until the harness is recycled.
    let e = env("strict_priority");
    flag(&e, "a1", "mock-close-error");
    let mut c = Conn::new(&e, "k1");
    let s1 = c.open().await;
    let s2 = c.open().await;
    c.close(&s1).await.unwrap();
    wait_for("one abnormal", || {
        e.harness.account_metrics("a1").abnormal_unclosed_sessions == 1
    })
    .await;
    assert_eq!(
        e.harness.account_metrics("a1"),
        HarnessAccountMetrics {
            active_sessions: 1,
            draining_count: 0,
            unclosed_sessions: 1,
            abnormal_unclosed_sessions: 1,
        }
    );
    c.close(&s2).await.unwrap();
    wait_for("recycled", || e.harness.account_metrics("a1") == zero).await;
    assert_eq!(e.harness.metrics(), HarnessMetrics::default());
}
