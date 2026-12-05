//! Pre-spawn renewal of expired Antigravity access tokens (see
//! `HarnessManager::child`), against a local mock token endpoint.

mod common;

use axum::Json;
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::routing::post;
use common::{Client, Env, chunk_texts, env_with, mock_bin, serve};
use parking_lot::Mutex;
use pill_router_acp::credentials::load_vault_credential;
use pill_router_acp::harness::{ANTIGRAVITY_TOKEN_FILE, account_home};
use pill_router_acp::{AntigravityPoller, QuotaPoller, store_vault_credential};
use pill_router_core::config::{AccountConfig, HarnessBinary};
use pill_router_core::{OAuthCredential, RouterConfig, SubscriptionProvider};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;

type Posts = Arc<Mutex<Vec<(String, HashMap<String, String>)>>>;

#[derive(Clone)]
struct Mock {
    posts: Posts,
    reply: Arc<Mutex<(u16, Value)>>,
}

/// A token endpoint answering every `POST` with the configured reply and
/// recording the path and form fields of each request.
async fn token_mock() -> (String, Mock) {
    let mock = Mock {
        posts: Arc::default(),
        reply: Arc::new(Mutex::new((
            200,
            json!({
                "access_token": "fresh-at",
                "expires_in": 3599,
                "scope": "scope-a scope-b",
                "token_type": "Bearer"
            }),
        ))),
    };
    let app = axum::Router::new()
        .route(
            "/{*path}",
            post(|State(m): State<Mock>, uri: Uri, body: String| async move {
                let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
                    .into_owned()
                    .collect();
                m.posts.lock().push((uri.path().to_string(), form));
                let (status, v) = m.reply.lock().clone();
                (StatusCode::from_u16(status).unwrap(), Json(v))
            }),
        )
        .with_state(mock.clone());
    (serve(app).await, mock)
}

/// One Antigravity account `ag1` served by the mock harness, with the
/// configured `[signin.antigravity]` client at `<base>/cfg/token`.
fn ag_env(base: &str) -> Env {
    let mut cfg = RouterConfig::parse(&format!(
        r#"
        [[accounts]]
        id = "ag1"
        provider = "antigravity"

        [signin.antigravity]
        token_url = "{base}/cfg/token"
        client_id = "cfg-id"
        client_secret = "cfg-secret"
        "#
    ))
    .unwrap();
    cfg.harness.binaries.insert(
        AG,
        HarnessBinary {
            path: mock_bin(),
            args: vec![],
        },
    );
    let e = env_with(cfg);
    e.db.upsert_account("ag1", AG, "ag1", "active").unwrap();
    // Make the mock harness authenticate, so it records the token it read.
    let home = home(&e);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("mock-auth-methods"),
        r#"[{"id": "oauth-personal", "name": "Google"}]"#,
    )
    .unwrap();
    e
}

fn home(e: &Env) -> PathBuf {
    account_home(&e.data_dir(), AG, "ag1")
}

fn account(e: &Env) -> AccountConfig {
    e.config.current().account("ag1").cloned().unwrap()
}

fn expiring_in(secs: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() + chrono::Duration::seconds(secs)
}

fn store(e: &Env, access: &str, refresh: &str, expires_at: chrono::DateTime<chrono::Utc>) {
    let cred = OAuthCredential {
        access_token: access.into(),
        refresh_token: Some(refresh.into()),
        expires_at: Some(expires_at),
        account_ref: Some("user-ref".into()),
        ..Default::default()
    };
    store_vault_credential(&e.db, &e.vault, "ag1", &cred).unwrap();
}

/// An `acp_token.json` written by the client at `<base>/issuer/token`.
fn write_token_file(
    e: &Env,
    base: &str,
    access: &str,
    refresh: &str,
    expires_at: chrono::DateTime<chrono::Utc>,
) {
    let path = home(e).join(ANTIGRAVITY_TOKEN_FILE);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = json!({
        "type": "authorized_user",
        "token": access,
        "access_token": access,
        "refresh_token": refresh,
        "token_uri": format!("{base}/issuer/token"),
        "client_id": "issuer-id",
        "client_secret": "issuer-secret",
        "expiry": expires_at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
    });
    std::fs::write(path, serde_json::to_vec_pretty(&body).unwrap()).unwrap();
}

fn token_file(e: &Env) -> Value {
    serde_json::from_slice(&std::fs::read(home(e).join(ANTIGRAVITY_TOKEN_FILE)).unwrap()).unwrap()
}

fn auth_token(e: &Env) -> String {
    std::fs::read_to_string(home(e).join("mock-auth-token")).unwrap()
}

fn status(e: &Env) -> String {
    e.db.get_account("ag1").unwrap().unwrap().status
}

fn vault(e: &Env) -> OAuthCredential {
    load_vault_credential(&e.db, &e.vault, AG, "ag1")
        .unwrap()
        .unwrap()
}

fn assert_refresh_form(form: &HashMap<String, String>, refresh: &str, id: &str, secret: &str) {
    assert_eq!(
        form.get("grant_type").map(String::as_str),
        Some("refresh_token")
    );
    assert_eq!(form.get("refresh_token").map(String::as_str), Some(refresh));
    assert_eq!(form.get("client_id").map(String::as_str), Some(id));
    assert_eq!(form.get("client_secret").map(String::as_str), Some(secret));
    assert!(
        !form.contains_key("scope"),
        "no scope may be sent: {form:?}"
    );
}

#[tokio::test]
async fn expired_token_is_renewed_with_the_issuing_client_before_spawning() {
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    let exp = expiring_in(-600);
    store(&e, "expired-at", "rt-1", exp);
    write_token_file(&e, &base, "expired-at", "rt-1", exp);

    e.harness.child(&account(&e)).await.unwrap();

    let posts = mock.posts.lock().clone();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(
        posts[0].0, "/issuer/token",
        "the client in acp_token.json wins"
    );
    assert_refresh_form(&posts[0].1, "rt-1", "issuer-id", "issuer-secret");

    let v = vault(&e);
    assert_eq!(v.access_token.expose(), "fresh-at");
    assert_eq!(v.refresh_token.as_ref().unwrap().expose(), "rt-1");
    assert_eq!(v.scopes, Some(vec!["scope-a".into(), "scope-b".into()]));
    assert_eq!(v.account_ref.as_deref(), Some("user-ref"));
    assert!(v.expires_at.unwrap() > expiring_in(3000));

    let f = token_file(&e);
    assert_eq!(f["token"], "fresh-at");
    assert_eq!(f["refresh_token"], "rt-1");
    assert_eq!(f["scopes"], json!(["scope-a", "scope-b"]));
    assert_eq!(f["client_id"], "issuer-id");
    assert_eq!(f["token_uri"], format!("{base}/issuer/token"));

    // The harness authenticated with the renewed token.
    assert!(e.harness.is_live("ag1"));
    assert_eq!(auth_token(&e), "fresh-at");
    assert_eq!(status(&e), "active");
}

#[tokio::test]
async fn token_close_to_expiry_without_a_token_file_uses_the_configured_client() {
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    store(&e, "expiring-at", "rt-1", expiring_in(120));

    e.harness.child(&account(&e)).await.unwrap();

    let posts = mock.posts.lock().clone();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0].0, "/cfg/token");
    assert_refresh_form(&posts[0].1, "rt-1", "cfg-id", "cfg-secret");
    assert_eq!(token_file(&e)["token"], "fresh-at");
    assert_eq!(token_file(&e)["client_id"], "cfg-id");
    assert_eq!(auth_token(&e), "fresh-at");
}

#[tokio::test]
async fn token_file_from_another_grant_does_not_pick_the_client() {
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    // The home still holds an older grant issued by another client.
    write_token_file(&e, &base, "old-at", "rt-old", expiring_in(-7200));
    store(&e, "expired-at", "rt-new", expiring_in(-60));

    e.harness.child(&account(&e)).await.unwrap();

    let posts = mock.posts.lock().clone();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0].0, "/cfg/token");
    assert_refresh_form(&posts[0].1, "rt-new", "cfg-id", "cfg-secret");
    let f = token_file(&e);
    assert_eq!(f["token"], "fresh-at");
    assert_eq!(f["refresh_token"], "rt-new");
    assert_eq!(f["client_id"], "cfg-id");
    assert_eq!(auth_token(&e), "fresh-at");
}

#[tokio::test]
async fn rotated_refresh_token_keeps_the_issuing_client() {
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    *mock.reply.lock() = (
        200,
        json!({"access_token": "fresh-at", "refresh_token": "rt-2", "expires_in": 3599}),
    );
    let exp = expiring_in(-600);
    store(&e, "expired-at", "rt-1", exp);
    write_token_file(&e, &base, "expired-at", "rt-1", exp);

    e.harness.child(&account(&e)).await.unwrap();

    let f = token_file(&e);
    assert_eq!(f["refresh_token"], "rt-2");
    assert_eq!(f["client_id"], "issuer-id");
    assert_eq!(f["client_secret"], "issuer-secret");
    assert_eq!(f["token_uri"], format!("{base}/issuer/token"));
    assert_eq!(vault(&e).refresh_token.unwrap().expose(), "rt-2");
}

#[tokio::test]
async fn valid_token_is_not_renewed() {
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    let exp = expiring_in(301 + 60);
    store(&e, "valid-at", "rt-1", exp);
    write_token_file(&e, &base, "valid-at", "rt-1", exp);

    e.harness.child(&account(&e)).await.unwrap();

    assert!(mock.posts.lock().is_empty());
    assert_eq!(auth_token(&e), "valid-at");
    assert_eq!(vault(&e).access_token.expose(), "valid-at");
}

#[tokio::test]
async fn rejected_renewal_marks_needs_signin_and_never_spawns() {
    for code in [400u16, 401, 403] {
        let (base, mock) = token_mock().await;
        let e = ag_env(&base);
        *mock.reply.lock() = (
            code,
            json!({"error": "invalid_grant", "error_description": "Token has been expired or revoked."}),
        );
        let exp = expiring_in(-600);
        store(&e, "expired-at", "rt-1", exp);
        write_token_file(&e, &base, "expired-at", "rt-1", exp);

        let started = std::time::Instant::now();
        let err = e.harness.child(&account(&e)).await.unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        let msg = err.to_string();
        assert!(msg.contains("needs sign-in"), "{msg}");
        assert!(msg.contains(&format!("HTTP {code}")), "{msg}");
        assert!(!msg.contains("rt-1"), "no secrets in errors: {msg}");

        assert_eq!(mock.posts.lock().len(), 1);
        assert_eq!(status(&e), "needs_signin", "HTTP {code}");
        let row = e.db.get_account("ag1").unwrap().unwrap();
        assert!(row.last_error.unwrap().contains("invalid_grant"));
        assert!(!e.harness.is_live("ag1"));
        assert!(
            !home(&e).join("mock-methods.log").exists(),
            "the harness must not be spawned"
        );
        assert_eq!(vault(&e).access_token.expose(), "expired-at");
    }
}

#[tokio::test]
async fn server_error_falls_through_and_still_spawns() {
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    *mock.reply.lock() = (503, json!({"error": "backend_error"}));
    let exp = expiring_in(-600);
    store(&e, "expired-at", "rt-1", exp);
    write_token_file(&e, &base, "expired-at", "rt-1", exp);

    e.harness.child(&account(&e)).await.unwrap();

    assert_eq!(mock.posts.lock().len(), 1);
    assert!(e.harness.is_live("ag1"));
    assert_eq!(auth_token(&e), "expired-at");
    assert_eq!(status(&e), "active");
}

#[tokio::test]
async fn unreachable_token_endpoint_falls_through_and_still_spawns() {
    // A port nothing listens on: the connection is refused.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let e = ag_env(&closed);
    let exp = expiring_in(-600);
    store(&e, "expired-at", "rt-1", exp);
    write_token_file(&e, &closed, "expired-at", "rt-1", exp);

    e.harness.child(&account(&e)).await.unwrap();

    assert!(e.harness.is_live("ag1"));
    assert_eq!(auth_token(&e), "expired-at");
    assert_eq!(status(&e), "active");
}

#[tokio::test]
async fn token_response_without_expires_in_assumes_one_hour() {
    for reply in [
        json!({"access_token": "fresh-at"}),
        json!({"access_token": "fresh-at", "expires_in": 0}),
    ] {
        let (base, mock) = token_mock().await;
        let e = ag_env(&base);
        *mock.reply.lock() = (200, reply.clone());
        let exp = expiring_in(-600);
        store(&e, "expired-at", "rt-1", exp);
        write_token_file(&e, &base, "expired-at", "rt-1", exp);

        e.harness.child(&account(&e)).await.unwrap();

        assert_eq!(mock.posts.lock().len(), 1);
        let v = vault(&e).expires_at.expect("vault expiry set");
        assert!(
            v > expiring_in(3500) && v < expiring_in(3700),
            "{reply}: {v}"
        );
        let f = token_file(&e);
        assert_eq!(f["token"], "fresh-at");
        let file_exp = chrono::DateTime::parse_from_rfc3339(f["expiry"].as_str().unwrap())
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!((file_exp - v).num_seconds().abs() <= 1, "{f}");
        assert_eq!(auth_token(&e), "fresh-at");
    }
}

// ---- Long-lived harnesses and rejected renewals inside the router ----

const AG_MODEL: &str = "gemini-test";

/// Antigravity accounts `ids` behind `gemini-test` (strict priority, in that
/// order), with the configured client at `<base>/cfg/token`.
fn ag_pool_env(base: &str, ids: &[&str]) -> Env {
    let accounts: String = ids
        .iter()
        .map(|id| format!("[[accounts]]\nid = \"{id}\"\nprovider = \"antigravity\"\n"))
        .collect();
    let list = ids
        .iter()
        .map(|id| format!("\"{id}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let mut cfg = RouterConfig::parse(&format!(
        r#"
        {accounts}
        [[models]]
        model = "{AG_MODEL}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "antigravity", accounts = [{list}] }}

        [signin.antigravity]
        token_url = "{base}/cfg/token"
        client_id = "cfg-id"
        client_secret = "cfg-secret"
        "#
    ))
    .unwrap();
    cfg.harness.binaries.insert(
        AG,
        HarnessBinary {
            path: mock_bin(),
            args: vec![],
        },
    );
    let e = env_with(cfg);
    for id in ids {
        e.db.upsert_account(id, AG, id, "active").unwrap();
        let h = account_home(&e.data_dir(), AG, id);
        std::fs::create_dir_all(&h).unwrap();
        std::fs::write(
            h.join("mock-auth-methods"),
            r#"[{"id": "oauth-personal", "name": "Google"}]"#,
        )
        .unwrap();
    }
    e
}

fn store_for(e: &Env, id: &str, access: &str, expires_at: chrono::DateTime<chrono::Utc>) {
    let cred = OAuthCredential {
        access_token: access.into(),
        refresh_token: Some(format!("rt-{id}").into()),
        expires_at: Some(expires_at),
        ..Default::default()
    };
    store_vault_credential(&e.db, &e.vault, id, &cred).unwrap();
}

fn account_of(e: &Env, id: &str) -> AccountConfig {
    e.config.current().account(id).cloned().unwrap()
}

fn spawns(e: &Env, id: &str) -> usize {
    std::fs::read_to_string(account_home(&e.data_dir(), AG, id).join("mock-methods.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.trim() == "initialize")
        .count()
}

fn auth_token_of(e: &Env, id: &str) -> String {
    std::fs::read_to_string(account_home(&e.data_dir(), AG, id).join("mock-auth-token")).unwrap()
}

/// Wait (bounded) until the vault token of `id` is inside the 300s refresh skew.
async fn wait_until_expiring(e: &Env, id: &str) {
    let skew = chrono::Duration::seconds(300);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let exp = load_vault_credential(&e.db, &e.vault, AG, id)
            .unwrap()
            .unwrap()
            .expires_at
            .unwrap();
        if exp <= chrono::Utc::now() + skew {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "token never expired");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Renewals answer with a token that enters the skew about two seconds later.
fn short_lived(mock: &Mock, access: &str) {
    *mock.reply.lock() = (200, json!({"access_token": access, "expires_in": 302}));
}

fn long_lived(mock: &Mock, access: &str) {
    *mock.reply.lock() = (200, json!({"access_token": access, "expires_in": 3599}));
}

#[tokio::test]
async fn rejected_renewal_takes_the_account_out_of_routing_until_signin() {
    use pill_router_acp::pollers::{PollerLoop, apply_poll_result};
    let (base, mock) = token_mock().await;
    *mock.reply.lock() = (
        400,
        json!({"error": "invalid_grant", "error_description": "Token has been expired or revoked."}),
    );
    let e = ag_pool_env(&base, &["a1", "a2"]);
    store_for(&e, "a1", "expired-at", expiring_in(-600));
    store_for(&e, "a2", "valid-at", expiring_in(3600));

    // The first session fails over to a2 after a single rejected renewal.
    let mut c = Client::new(e.router.clone());
    let (sid, meta) = c.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a2");
    c.prompt(&sid, "hi").await.unwrap();
    assert!(chunk_texts(&c.drain()).iter().any(|t| t.ends_with("/a2")));
    assert_eq!(mock.posts.lock().len(), 1);
    let row = e.db.get_account("a1").unwrap().unwrap();
    assert_eq!(row.status, "needs_signin");
    assert!(row.last_error.unwrap().contains("invalid_grant"));
    assert!(e.pool.quotas().get("a1").unwrap().needs_signin);
    assert!(!e.harness.is_live("a1"));

    // A passive poll (no Antigravity status command) keeps the account out.
    let r = pill_router_acp::PollResult {
        passive: true,
        ..Default::default()
    };
    let status = apply_poll_result(&e.pool, &e.db, &account_of(&e, "a1"), &r).unwrap();
    assert_eq!(status, "needs_signin");
    let lp = PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        PollerLoop::default_pollers(
            &e.config,
            &e.data_dir(),
            reqwest::Client::new(),
            &e.db,
            &e.vault,
        ),
    );
    let health = lp.check_account(&account_of(&e, "a1")).await;
    assert_eq!(health.status, "needs_signin");
    assert!(health.needs_signin);
    let row = e.db.get_account("a1").unwrap().unwrap();
    assert_eq!(row.status, "needs_signin");
    assert!(row.last_error.unwrap().contains("invalid_grant"));
    assert!(e.pool.quotas().get("a1").unwrap().needs_signin);

    // Later sessions skip a1 without another renewal attempt.
    let mut c2 = Client::new(e.router.clone());
    let (_, meta) = c2.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a2");
    assert_eq!(mock.posts.lock().len(), 1, "no second token request");

    // A fresh sign-in stores a new credential and clears the pool flag; the
    // next passive poll is active.
    store_for(&e, "a1", "signed-in-at", expiring_in(3600));
    e.pool.quotas().set_flags("a1", Some(false), None);
    let status = apply_poll_result(&e.pool, &e.db, &account_of(&e, "a1"), &r).unwrap();
    assert_eq!(status, "active");
    assert_eq!(e.db.get_account("a1").unwrap().unwrap().status, "active");
    assert!(!e.pool.quotas().get("a1").unwrap().needs_signin);
    let health = lp.check_account(&account_of(&e, "a1")).await;
    assert_eq!(health.status, "active");
    assert!(!health.needs_signin);
    assert_eq!(mock.posts.lock().len(), 1, "a valid token is not renewed");
}

#[tokio::test]
async fn idle_harness_is_retired_and_respawned_before_its_token_expires() {
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    short_lived(&mock, "fresh-at-1");
    let exp = expiring_in(-600);
    store(&e, "expired-at", "rt-1", exp);
    write_token_file(&e, &base, "expired-at", "rt-1", exp);

    let first = e.harness.child(&account(&e)).await.unwrap();
    assert_eq!(auth_token(&e), "fresh-at-1");
    assert!(!first.token_expiring());
    // Still valid: the live harness is reused.
    let again = e.harness.child(&account(&e)).await.unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(mock.posts.lock().len(), 1);

    wait_until_expiring(&e, "ag1").await;
    assert!(first.token_expiring());
    long_lived(&mock, "fresh-at-2");
    let second = e.harness.child(&account(&e)).await.unwrap();

    assert!(!Arc::ptr_eq(&first, &second));
    assert!(!first.is_alive());
    assert!(first.was_retired());
    assert!(second.is_alive());
    assert!(!second.token_expiring());
    assert_eq!(mock.posts.lock().len(), 2);
    assert_eq!(auth_token(&e), "fresh-at-2");
    assert_eq!(token_file(&e)["token"], "fresh-at-2");
    assert_eq!(vault(&e).access_token.expose(), "fresh-at-2");
    assert_eq!(spawns(&e, "ag1"), 2);
}

#[tokio::test]
async fn harness_serving_a_request_is_never_retired() {
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    short_lived(&mock, "fresh-at-1");
    let exp = expiring_in(-600);
    store(&e, "expired-at", "rt-1", exp);
    write_token_file(&e, &base, "expired-at", "rt-1", exp);
    let child = e.harness.child(&account(&e)).await.unwrap();

    // A prompt the harness never answers stays in flight.
    std::fs::write(home(&e).join("mock-mode"), "hang").unwrap();
    let busy = child.clone();
    let task = tokio::spawn(async move {
        busy.request(
            "session/prompt",
            json!({"sessionId": "s", "prompt": []}),
            None,
        )
        .await
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !child.has_in_flight() {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    wait_until_expiring(&e, "ag1").await;
    assert!(child.token_expiring());
    long_lived(&mock, "fresh-at-2");
    let same = e.harness.child(&account(&e)).await.unwrap();
    assert!(Arc::ptr_eq(&child, &same));
    assert!(!e.harness.retire_if_idle("ag1", &child).await);
    assert!(child.is_alive());
    assert!(!child.was_retired());
    assert!(!task.is_finished());
    assert_eq!(mock.posts.lock().len(), 1);
    assert_eq!(spawns(&e, "ag1"), 1);
    task.abort();
}

#[tokio::test]
async fn router_renews_between_turns_and_replays_history() {
    let (base, mock) = token_mock().await;
    let e = ag_pool_env(&base, &["a1"]);
    short_lived(&mock, "fresh-at-1");
    store_for(&e, "a1", "expired-at", expiring_in(-600));

    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "first question").await.unwrap();
    assert_eq!(chunk_texts(&c.drain())[0], "echo: first question");
    assert_eq!(auth_token_of(&e, "a1"), "fresh-at-1");

    wait_until_expiring(&e, "a1").await;
    long_lived(&mock, "fresh-at-2");
    c.prompt(&sid, "second question").await.unwrap();
    let texts = chunk_texts(&c.drain());
    let echo = &texts[0];
    assert!(echo.contains("User: first question"), "{echo}");
    assert!(echo.contains("Assistant: echo: first question"), "{echo}");
    assert!(echo.ends_with("second question"), "{echo}");
    assert!(texts[1].ends_with("/a1"), "{texts:?}");
    assert_eq!(mock.posts.lock().len(), 2);
    assert_eq!(auth_token_of(&e, "a1"), "fresh-at-2");
    assert_eq!(spawns(&e, "a1"), 2);
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a1"));

    // The replay happens once.
    c.prompt(&sid, "third").await.unwrap();
    assert_eq!(chunk_texts(&c.drain())[0], "echo: third");
    assert_eq!(mock.posts.lock().len(), 2);
}

#[tokio::test]
async fn router_keeps_a_shared_harness_while_another_turn_runs_on_it() {
    let (base, mock) = token_mock().await;
    let e = ag_pool_env(&base, &["a1"]);
    short_lived(&mock, "fresh-at-1");
    store_for(&e, "a1", "expired-at", expiring_in(-600));
    let mode = account_home(&e.data_dir(), AG, "a1").join("mock-mode");

    let mut c1 = Client::new(e.router.clone());
    let mut c2 = Client::new(e.router.clone());
    let (s1, _) = c1.new_session().await;
    let (s2, _) = c2.new_session().await;
    let child = e.harness.child(&account_of(&e, "a1")).await.unwrap();
    assert_eq!(spawns(&e, "a1"), 1);

    // s1's turn is in flight on the shared harness (still a valid token)...
    std::fs::write(&mode, "hang").unwrap();
    let t1 = tokio::spawn(async move { c1.prompt(&s1, "one").await });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !child.has_in_flight() {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    // ...when the token nears expiry and s2's turn starts on the same harness.
    wait_until_expiring(&e, "a1").await;
    assert!(child.token_expiring());
    long_lived(&mock, "fresh-at-2");
    std::fs::write(&mode, "ok").unwrap();
    c2.prompt(&s2, "two").await.unwrap();
    assert_eq!(chunk_texts(&c2.drain())[0], "echo: two");

    // s1's turn was not cut off and the harness was not replaced.
    assert!(!t1.is_finished());
    assert!(child.is_alive());
    assert!(!child.was_retired());
    assert_eq!(mock.posts.lock().len(), 1);
    assert_eq!(spawns(&e, "a1"), 1);
    t1.abort();
}

/// An Antigravity poller probing the mock server, which logs quota on `--debug`.
fn probe_poller(e: &Env) -> AntigravityPoller {
    let log = e.data_dir().join("ag-debug.log");
    std::fs::write(
        &log,
        "loadCodeAssist response: {'currentTier': {'id': 'free-tier'}}\n\
         CCPA fetchAvailableModels raw response: {\"models\": {\"gemini-4-flash\": {\"quotaInfo\": {\"remainingFraction\": 0.5}}}}\n",
    )
    .unwrap();
    e.config
        .update(|c| {
            c.harness.binaries.insert(
                AG,
                HarnessBinary {
                    path: mock_bin(),
                    args: vec!["--mock-ag-debug".into(), log.display().to_string()],
                },
            );
            Ok(())
        })
        .unwrap();
    AntigravityPoller::new(e.config.clone(), e.data_dir()).with_token_renewal(
        e.db.clone(),
        e.vault.clone(),
        reqwest::Client::new(),
    )
}

#[tokio::test]
async fn quota_probe_renews_an_expiring_token_first() {
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    let exp = expiring_in(-600);
    store(&e, "expired-at", "rt-1", exp);
    write_token_file(&e, &base, "expired-at", "rt-1", exp);
    let p = probe_poller(&e);

    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(!r.passive && !r.needs_signin, "{r:?}");
    assert_eq!(r.buckets[0].key.to_string(), "family_five_hour:gemini");
    assert_eq!(r.plan_tier.as_deref(), Some("free-tier"));

    let posts = mock.posts.lock().clone();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0].0, "/issuer/token");
    assert_refresh_form(&posts[0].1, "rt-1", "issuer-id", "issuer-secret");
    assert_eq!(vault(&e).access_token.expose(), "fresh-at");
    assert_eq!(token_file(&e)["token"], "fresh-at");
    // The probe never ran the server inside the account home.
    assert!(!home(&e).join("mock-methods.log").exists());

    // A valid token is not renewed again.
    p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(mock.posts.lock().len(), 1);
}

#[tokio::test]
async fn quota_probe_with_a_rejected_renewal_needs_signin() {
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    *mock.reply.lock() = (400, json!({"error": "invalid_grant"}));
    let exp = expiring_in(-600);
    store(&e, "expired-at", "rt-1", exp);
    write_token_file(&e, &base, "expired-at", "rt-1", exp);

    let p = probe_poller(&e);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(r.needs_signin && r.buckets.is_empty(), "{r:?}");
    assert_eq!(status(&e), "needs_signin");
    assert_eq!(vault(&e).access_token.expose(), "expired-at");

    // Later polls keep the account out without spending another request.
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(r.passive, "{r:?}");
    assert_eq!(mock.posts.lock().len(), 1);
}
