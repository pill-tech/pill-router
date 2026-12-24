//! A closed session starts nothing more, and an account that is removed while
//! a session is bound to it is nobody's failure.
#![cfg(unix)]

mod common;

use common::{Client, Env, count_of, env, wait_until};
use pill_router_acp::protocol::codes;
use pill_router_acp::{AcpError, Message, RequestId, RpcError};
use pill_router_core::catalog::{DiscoveredEntry, DiscoveredSourceKind};
use pill_router_core::config::HarnessBinary;
use pill_router_core::routing::{LockKind, TierTarget, account_key, account_model_key};
use pill_router_core::{RouterConfig, SubscriptionProvider};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::task::JoinHandle;

const MODEL: &str = "claude-opus-5-5";
const CC: SubscriptionProvider = SubscriptionProvider::ClaudeCode;
const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;

/// Two Antigravity accounts, with valid tokens.
fn ag_env() -> Env {
    let mut cfg = RouterConfig::parse(&format!(
        r#"
        [[accounts]]
        id = "a1"
        provider = "antigravity"
        [[accounts]]
        id = "a2"
        provider = "antigravity"
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "antigravity", accounts = ["a1", "a2"] }}
        "#
    ))
    .unwrap();
    cfg.harness.binaries.insert(
        AG,
        HarnessBinary {
            path: common::mock_bin(),
            args: vec![],
        },
    );
    let e = common::env_with(cfg);
    for id in ["a1", "a2"] {
        e.store_credential(id, AG, &format!("token-{id}"));
    }
    e
}

fn put(e: &Env, p: SubscriptionProvider, id: &str, file: &str, text: &str) {
    let home = e.home(p, id);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(file), text).unwrap();
}

fn count(e: &Env, p: SubscriptionProvider, id: &str, method: &str) -> usize {
    count_of(&e.home(p, id).join("mock-methods.log"), method)
}

/// Requests for `method` on `id` wait until [`release`].
fn hold(e: &Env, p: SubscriptionProvider, id: &str, method: &str) {
    put(e, p, id, "mock-hold", method);
}

/// The home, and the hold with it, may be gone already.
fn release(e: &Env, p: SubscriptionProvider, id: &str) {
    let _ = std::fs::remove_file(e.home(p, id).join("mock-hold"));
}

fn prompt(c: &Client, sid: &str, text: &str) -> JoinHandle<Result<Value, RpcError>> {
    let (router, tx, ctx) = (c.router.clone(), c.tx.clone(), c.ctx.clone());
    let msg = Message::request(
        RequestId::Num(99),
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]}),
    );
    tokio::spawn(async move {
        match router.handle_with(msg, Some(&tx), &ctx).await {
            Some(Message::Response { result, .. }) => result,
            other => panic!("expected a response, got {other:?}"),
        }
    })
}

async fn assert_unknown_session(answer: JoinHandle<Result<Value, RpcError>>, sid: &str) {
    let e = tokio::time::timeout(Duration::from_secs(20), answer)
        .await
        .expect("the prompt of a closed session ends")
        .unwrap()
        .unwrap_err();
    assert_eq!(e.code, codes::SESSION_NOT_FOUND, "{e:?}");
    assert_eq!(e.message, format!("unknown session `{sid}`"));
}

async fn no_slot_held(e: &Env) {
    wait_until("the slots released", || {
        e.router.total_sessions_in_use() == 0
    })
    .await;
}

fn locked(e: &Env, id: &str) -> Option<LockKind> {
    let lock = e.pool.locks().get(&account_key(id), e.pool.now());
    lock.map(|l| l.kind)
}

fn rows(e: &Env) -> Vec<String> {
    let rows = e.db.recent_errors(50).unwrap();
    rows.into_iter().map(|r| r.kind).collect()
}

// ------------------------------------------------ a closed session is not retried

/// The turn fails over a limit, or over a verification request, after the
/// session was closed. What it says of the account is kept; nothing is tried
/// on the next one.
#[tokio::test]
async fn a_closed_session_does_not_fail_over() {
    for (e, p, mode) in [
        (env("strict_priority"), CC, "quota"),
        (ag_env(), AG, "antigravity_validation_banner"),
    ] {
        put(&e, p, "a1", "mock-mode", mode);
        let mut c = Client::new(e.router.clone());
        let (sid, _) = c.new_session().await;
        hold(&e, p, "a1", "session/prompt");
        let answer = prompt(&c, &sid, "go");
        wait_until("the prompt", || count(&e, p, "a1", "session/prompt") == 1).await;
        assert!(e.router.close_session(&sid));
        release(&e, p, "a1");
        assert_unknown_session(answer, &sid).await;
        assert_eq!(count(&e, p, "a2", "initialize"), 0, "{mode}");
        if p == CC {
            assert_eq!(locked(&e, "a1"), Some(LockKind::Hard), "{mode}");
        } else {
            let q = e.pool.quotas().get("a1").expect("flagged");
            assert!(q.validation_required, "{mode}");
        }
        no_slot_held(&e).await;
    }
}

/// How the harness of an idle session went away.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Gone {
    /// Retired: the same account is bound again.
    Retired,
    /// It ended: the next account is bound.
    Ended,
}

/// The session is closed while its next prompt binds it again: during the
/// harness start, or while the harness opens its session.
#[tokio::test]
async fn a_session_closed_while_it_binds_sends_nothing_more() {
    for gone in [Gone::Retired, Gone::Ended] {
        for (held, sessions) in [("initialize", 0), ("session/new", 1)] {
            let case = format!("{gone:?}, {held}");
            let e = env("strict_priority");
            let mut c = Client::new(e.router.clone());
            let (sid, _) = c.new_session().await;
            c.prompt(&sid, "one").await.unwrap();
            let child = e.harness.current("a1").unwrap();
            let id = if gone == Gone::Retired {
                assert!(e.harness.retire_if_idle("a1", &child).await);
                "a1"
            } else {
                e.harness.stop("a1").await;
                "a2"
            };
            let before = |method| count(&e, CC, id, method);
            let (starts, opened, prompts) = (
                before(held),
                before("session/new"),
                before("session/prompt"),
            );
            hold(&e, CC, id, held);
            let answer = prompt(&c, &sid, "two");
            wait_until("the bind", || count(&e, CC, id, held) == starts + 1).await;
            assert!(e.router.close_session(&sid));
            release(&e, CC, id);
            assert_unknown_session(answer, &sid).await;
            no_slot_held(&e).await;
            assert_eq!(
                count(&e, CC, id, "session/new"),
                opened + sessions,
                "{case}"
            );
            assert_eq!(count(&e, CC, id, "session/prompt"), prompts, "{case}");
            // One the harness opened all the same is closed in it.
            assert!(count(&e, CC, id, "session/close") >= sessions, "{case}");
            assert!(rows(&e).is_empty(), "{case}: {:?}", rows(&e));
            // The harness is left clean, for the next session to use.
            let harness = e.harness.current(id).expect("still warm");
            assert_eq!(harness.unclosed_sessions(), 0, "{case}");
        }
    }
}

/// A session closed while it waits for a slot neither waits on nor takes the
/// slot, and the full account gets no `session_limit` row for it.
#[tokio::test]
async fn a_session_closed_while_it_waits_for_a_slot_stops_waiting() {
    for freed in [false, true] {
        let e = env("strict_priority");
        e.config
            .update(|c| {
                c.acp.max_concurrent_sessions_per_account = 1;
                Ok(())
            })
            .unwrap();
        let mut c = Client::new(e.router.clone());
        let (waits, _) = c.new_session().await;
        let (holds, _) = c.new_session().await;
        assert_eq!(e.router.sessions_in_use("a2"), 1);
        // Its own harness is gone: only the full `a2` is left.
        e.harness.stop("a1").await;
        let answer = prompt(&c, &waits, "go");
        wait_until("its old slot freed", || e.router.sessions_in_use("a1") == 0).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!answer.is_finished());
        assert!(e.router.close_session(&waits));
        if freed {
            assert!(e.router.close_session(&holds));
        }
        assert_unknown_session(answer, &waits).await;
        assert_eq!(count(&e, CC, "a2", "session/new"), 1, "freed: {freed}");
        assert!(rows(&e).is_empty(), "freed: {freed}: {:?}", rows(&e));
        if freed {
            no_slot_held(&e).await;
        }
    }
}

/// A close that comes while its prompt is being written cancels that prompt,
/// whichever of the two reaches the harness first: the turn never runs on.
/// A large prompt takes long to write, so some of these closes come in the
/// middle of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_close_is_never_overtaken_by_its_prompt() {
    let e = env("strict_priority");
    let text = "x".repeat(4 << 20);
    let mut c = Client::new(e.router.clone());
    c.new_session().await;
    put(&e, CC, "a1", "mock-mode", "hang");
    for round in 0..24u64 {
        let (sid, _) = c.new_session().await;
        let answer = prompt(&c, &sid, &text);
        tokio::time::sleep(Duration::from_millis(2 * round)).await;
        assert!(e.router.close_session(&sid));
        let ended = tokio::time::timeout(Duration::from_secs(30), answer)
            .await
            .unwrap_or_else(|_| panic!("round {round}: the closed turn runs on"));
        match ended.unwrap() {
            Ok(v) => assert_eq!(v["stopReason"], "cancelled", "round {round}"),
            Err(e) => assert_eq!(e.code, codes::SESSION_NOT_FOUND, "round {round}: {e:?}"),
        }
    }
}

// ------------------------------------------------ an account that is removed

/// Take `id` out of the config, as `account_remove` does first.
fn unconfigure(e: &Env, id: &str) {
    e.config
        .update(|c| {
            c.accounts.retain(|a| a.id != id);
            for t in c.models.iter_mut().flat_map(|m| &mut m.tiers) {
                if let TierTarget::SubscriptionPool { accounts, .. } = &mut t.target {
                    accounts.retain(|a| a != id);
                }
            }
            Ok(())
        })
        .unwrap();
}

/// What a bind of `a1` can be held at: its harness start, its `session/new`
/// and its model selection.
const BINDING: [&str; 3] = ["initialize", "session/new", "session/set_model"];

/// An environment whose route selects a harness model, held at `held` on `a1`.
fn env_held_at(held: &str) -> Env {
    let e = env("strict_priority");
    e.config
        .update(|c| {
            for t in c.models.iter_mut().flat_map(|m| &mut m.tiers) {
                if let TierTarget::SubscriptionPool { harness_model, .. } = &mut t.target {
                    *harness_model = Some("opus".into());
                }
            }
            Ok(())
        })
        .unwrap();
    hold(&e, CC, "a1", held);
    e
}

async fn remove_once_held(e: &Env, held: &str) {
    wait_until("the bind", || count(e, CC, "a1", held) == 1).await;
    unconfigure(e, "a1");
    e.harness.stop("a1").await;
    release(e, CC, "a1");
}

fn assert_nothing_said_of_a1(e: &Env, case: &str) {
    assert!(rows(e).is_empty(), "{case}: {:?}", rows(e));
    assert_eq!(locked(e, "a1"), None, "{case}");
    let pair = account_model_key("a1", MODEL);
    assert!(e.pool.locks().get(&pair, e.pool.now()).is_none(), "{case}");
}

#[tokio::test]
async fn a_native_session_moves_on_from_an_account_removed_while_it_binds() {
    for held in BINDING {
        let e = env_held_at(held);
        let mut c = Client::new(e.router.clone());
        let ((sid, _), ()) = tokio::join!(c.new_session(), remove_once_held(&e, held));
        let sessions = e.router.sessions();
        assert_eq!(sessions[0].session_id, sid);
        assert_eq!(sessions[0].account_id.as_deref(), Some("a2"), "{held}");
        assert_nothing_said_of_a1(&e, held);
    }
}

#[tokio::test]
async fn a_pinned_session_reports_an_account_removed_while_it_binds() {
    for held in BINDING {
        let e = env_held_at(held);
        let text = vec![json!({"type": "text", "text": "hi"})];
        let (got, ()) = tokio::join!(
            e.router.run_prompt_on_account("a1", MODEL, text),
            remove_once_held(&e, held)
        );
        let err = got.unwrap_err();
        assert!(
            matches!(err, AcpError::AccountRemoved { .. }),
            "{held}: {err:?}"
        );
        assert_nothing_said_of_a1(&e, held);
        no_slot_held(&e).await;
        // Gone before the session is opened at all.
        let gone = e.router.run_prompt_on_account("a1", MODEL, vec![]).await;
        assert!(matches!(gone, Err(AcpError::AccountRemoved { .. })));
    }
}

/// The harness of an account that just left the config still answers, and
/// refuses the model: that keeps no lock on the removed account.
#[tokio::test]
async fn a_model_refused_for_a_removed_account_is_not_held_against_it() {
    let held = "session/set_model";
    let e = env_held_at(held);
    e.config
        .update(|c| {
            for t in c.models.iter_mut().flat_map(|m| &mut m.tiers) {
                if let TierTarget::SubscriptionPool { harness_model, .. } = &mut t.target {
                    *harness_model = Some("bad-model".into());
                }
            }
            Ok(())
        })
        .unwrap();
    let mut c = Client::new(e.router.clone());
    let new = json!({"cwd": "/tmp", "mcpServers": []});
    let (got, ()) = tokio::join!(c.call("session/new", new), async {
        wait_until("the bind", || count(&e, CC, "a1", held) == 1).await;
        unconfigure(&e, "a1");
        release(&e, CC, "a1");
    });
    // `a2` stays, and refuses it too.
    assert_eq!(got.unwrap_err().code, codes::INVALID_PARAMS);
    let pair = |id| account_model_key(id, MODEL);
    let lock = |id| e.pool.locks().get(&pair(id), e.pool.now());
    assert!(lock("a1").is_none());
    assert!(lock("a2").is_some());
    let rows = e.db.recent_errors(10).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].target.as_deref(), Some("acct:a2"));
}

/// With no other account left, the client learns that there is no capacity,
/// never which account went.
#[tokio::test]
async fn the_last_account_removed_while_a_session_binds_is_not_named() {
    let e = env_held_at("session/new");
    unconfigure(&e, "a2");
    let mut c = Client::new(e.router.clone());
    let new = json!({"cwd": "/tmp", "mcpServers": []});
    let (got, ()) = tokio::join!(
        c.call("session/new", new),
        remove_once_held(&e, "session/new")
    );
    let err = got.unwrap_err();
    assert_eq!(err.code, codes::NO_CAPACITY, "{err:?}");
    assert!(!err.message.contains("a1"), "{err:?}");
    assert_nothing_said_of_a1(&e, "the last account");
}

/// A model that no `[[models]]` route or wildcard names.
const FOUND: &str = "found-model-1";

/// `a1` listed [`FOUND`], so its provider serves it; with `also_g1` an
/// Antigravity account did too. `a1` is held at `session/new`.
fn found_env(also_g1: bool) -> Env {
    let mut cfg = common::base_config("strict_priority");
    let mut g1 = cfg.accounts[0].clone();
    (g1.id, g1.provider) = ("g1".into(), AG);
    cfg.accounts.push(g1);
    let mock = HarnessBinary {
        path: common::mock_bin(),
        args: vec![],
    };
    cfg.harness.binaries.insert(AG, mock);
    let e = common::env_with(cfg);
    e.store_credential("g1", AG, "token-g1");
    for id in ["a1"].into_iter().chain(also_g1.then_some("g1")) {
        let kind = DiscoveredSourceKind::Subscription;
        let entry = DiscoveredEntry::new(FOUND);
        let catalog = e.pool.catalog();
        catalog
            .replace_discovery(&e.db, kind, id, vec![entry], e.pool.now())
            .unwrap();
    }
    hold(&e, CC, "a1", "session/new");
    e
}

/// `a1` goes with the models it listed, while its harness still answers.
async fn remove_with_its_models(e: &Env) {
    wait_until("the bind", || count(e, CC, "a1", "session/new") == 1).await;
    unconfigure(e, "a1");
    let kind = DiscoveredSourceKind::Subscription;
    e.pool.catalog().forget_source(&e.db, kind, "a1").unwrap();
    release(e, CC, "a1");
}

/// The model of a discovered route goes with the account that listed it, or
/// stays with another provider's: still no failure of the removed one.
#[tokio::test]
async fn an_account_removed_with_its_models_while_a_session_binds_is_not_blamed() {
    for also_g1 in [false, true] {
        let case = format!("also g1: {also_g1}");
        let e = found_env(also_g1);
        let text = vec![json!({"type": "text", "text": "hi"})];
        let (got, ()) = tokio::join!(
            e.router.run_prompt_on_account("a1", FOUND, text),
            remove_with_its_models(&e)
        );
        let err = got.expect_err("nothing runs on a removed account");
        assert!(
            matches!(err, AcpError::AccountRemoved { .. }),
            "{case}: {err:?}"
        );
        assert_nothing_said_of_a1(&e, &case);
        no_slot_held(&e).await;

        // A native session goes on to `a2`, which the plan still held.
        let e = found_env(also_g1);
        let mut c = Client::new(e.router.clone());
        let new = json!({"cwd": "/tmp", "mcpServers": [], "model": FOUND});
        let (got, ()) = tokio::join!(c.call("session/new", new), remove_with_its_models(&e));
        assert_eq!(count(&e, CC, "a2", "session/new"), 1, "{case}");
        if also_g1 {
            got.unwrap();
            let sessions = e.router.sessions();
            assert_eq!(sessions[0].account_id.as_deref(), Some("g1"));
        } else {
            // Nobody lists the model any more.
            let err = got.unwrap_err();
            assert!(err.message.contains("unknown model"), "{err:?}");
            assert!(!err.message.contains("a1"), "{err:?}");
            no_slot_held(&e).await;
        }
        assert_nothing_said_of_a1(&e, &case);
    }
}

/// Models offered in `session/new`.
fn offer() -> Value {
    json!({"sessionId": "s", "configOptions": [{"id": "model", "name": "Model",
        "category": "model", "type": "select", "currentValue": MODEL,
        "options": [{"value": MODEL, "name": MODEL}]}]})
}

#[tokio::test]
async fn the_models_of_a_removed_account_are_not_kept() {
    let e = env("strict_priority");
    let account = e.config.current().account("a1").cloned().unwrap();
    let stored = || e.db.list_discovered_models().unwrap().len();
    let served = || e.pool.catalog().discovered().len();
    let add = || {
        e.config
            .update(|c| {
                c.accounts.push(account.clone());
                Ok(())
            })
            .unwrap();
    };
    let forget = || {
        let kind = DiscoveredSourceKind::Subscription;
        e.pool.catalog().forget_source(&e.db, kind, "a1").unwrap();
    };
    let capture = || {
        let now = e.pool.now();
        e.router.capture_session_models(&account, &offer(), now);
    };
    let pair = account_model_key("a1", MODEL);
    let (for_, excluded) = pill_router_core::routing::HarnessRejection::Excluded.lock();
    e.pool
        .observe_rejection(&pair, LockKind::Hard, Some(for_), None, excluded);

    unconfigure(&e, "a1");
    capture();
    assert_eq!((stored(), served()), (0, 0));
    let lock = e.pool.locks().get(&pair, e.pool.now());
    assert!(lock.is_some(), "lifted for a removed account");

    // It left no note of the offer either: the account, added again, is
    // offered the same models and they are stored.
    add();
    capture();
    assert_eq!((stored(), served()), (1, 1));
    assert!(e.pool.locks().get(&pair, e.pool.now()).is_none());

    // The note of an account that goes later is dropped with the next prune.
    unconfigure(&e, "a1");
    forget();
    e.router.prune_idle(Duration::from_secs(3600));
    add();
    capture();
    assert_eq!((stored(), served()), (1, 1));
}
