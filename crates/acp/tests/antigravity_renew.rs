//! Pre-spawn renewal of expired Antigravity access tokens (see
//! `HarnessManager::child`), against a local mock token endpoint.

mod common;

use axum::Json;
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::routing::post;
use common::{
    Client, Env, chunk_texts, count_of, env_with, held_probe_poll_loop, mock_bin, serve, wait_until,
};
use parking_lot::Mutex;
use pill_router_acp::antigravity_project::META_PROJECT_ID;
use pill_router_acp::credentials::{REFRESH_SKEW_SECS, load_vault_credential};
use pill_router_acp::harness::{ANTIGRAVITY_TOKEN_FILE, AcpChild, account_home};
use pill_router_acp::protocol::codes;
use pill_router_acp::{AcpError, AntigravityPoller, QuotaPoller, RpcError, store_vault_credential};
use pill_router_core::config::{AccountConfig, HarnessBinary};
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{ModelPoolRouter, RoutingPriority};
use pill_router_core::{OAuthCredential, OutboundClient, RouterConfig, SubscriptionProvider};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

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

/// Record `project` as ag1's Cloud Code project (as a sign-in would).
fn seed_project(e: &Env, project: &str) {
    e.db.set_account_meta("ag1", META_PROJECT_ID, project)
        .unwrap();
}

fn meta_project(e: &Env, id: &str) -> Option<String> {
    e.db.account_meta(id, META_PROJECT_ID).unwrap()
}

/// A known provider organization, in storage and on the router's board.
fn seed_org(e: &Env, id: &str, org: &str) {
    e.db.set_account_meta(id, pill_router_core::META_ORG_REF, org)
        .unwrap();
    e.pool.orgs().set(id, org);
}

/// The organization in storage and on the board.
fn org_of(e: &Env, id: &str) -> (Option<String>, Option<String>) {
    (
        e.db.account_meta(id, pill_router_core::META_ORG_REF)
            .unwrap(),
        e.pool.orgs().get(id),
    )
}

fn token_file_of(e: &Env, id: &str) -> Value {
    serde_json::from_slice(
        &std::fs::read(account_home(&e.data_dir(), AG, id).join(ANTIGRAVITY_TOKEN_FILE)).unwrap(),
    )
    .unwrap()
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

/// Go's `0001-01-01T00:00:00Z`, "no date", in a token file is an expired token.
#[tokio::test]
async fn a_zero_date_in_the_token_file_is_an_expired_token() {
    let zero = "0001-01-01T00:00:00Z".parse().unwrap();
    // The vault's copy, with a real expiry, wins over a later file.
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    store(&e, "vault-at", "rt-vault", expiring_in(3600));
    write_token_file(&e, &base, "file-at", "rt-file", zero);
    std::fs::File::options()
        .write(true)
        .open(home(&e).join(ANTIGRAVITY_TOKEN_FILE))
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(2))
        .unwrap();
    e.harness.child(&account(&e)).await.unwrap();
    assert!(mock.posts.lock().is_empty());
    assert_eq!(auth_token(&e), "vault-at");
    assert_eq!(vault(&e).refresh_token.unwrap().expose(), "rt-vault");
    assert_eq!(token_file(&e)["token"], "vault-at");

    // The only copy: renewed before the harness starts.
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    write_token_file(&e, &base, "file-at", "rt-file", zero);
    e.harness.child(&account(&e)).await.unwrap();
    let posts = mock.posts.lock().clone();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_refresh_form(&posts[0].1, "rt-file", "issuer-id", "issuer-secret");
    assert_eq!(auth_token(&e), "fresh-at");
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

const CANON: &str = "canonical-acp-secret";
const ALIAS: &str = "public-acp-alias";

/// [`ag_env`] with `ag1` serving [`CANON`] under [`ALIAS`], and a renewal
/// the token endpoint rejects with HTTP 401.
async fn alias_env_with_a_rejected_renewal() -> (Env, Mock) {
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    // Parsed with its account so the route validates; only the route is used.
    let route = RouterConfig::parse(&format!(
        r#"
        [[accounts]]
        id = "ag1"
        provider = "antigravity"

        [[models]]
        model = "{CANON}"
        aliases = ["{ALIAS}"]
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "antigravity", accounts = ["ag1"] }}
        "#
    ))
    .unwrap()
    .models;
    e.config
        .update(|c| {
            c.models = route.clone();
            Ok(())
        })
        .unwrap();
    *mock.reply.lock() = (
        401,
        json!({"error": "invalid_grant", "error_description": "Token has been expired or revoked."}),
    );
    let exp = expiring_in(-600);
    store(&e, "expired-at", "rt-1", exp);
    write_token_file(&e, &base, "expired-at", "rt-1", exp);
    (e, mock)
}

/// `msg` says the account needs sign-in and names only the alias the client
/// asked for: no canonical model, account id or refresh token.
fn assert_client_safe(what: &str, msg: &str) {
    assert!(msg.contains("needs sign-in"), "{what}: {msg}");
    assert!(msg.contains(ALIAS), "{what}: {msg}");
    assert!(
        !msg.contains(CANON),
        "{what} leaked the canonical model: {msg}"
    );
    assert!(!msg.contains("ag1"), "{what} leaked the account id: {msg}");
    assert!(!msg.contains("rt-1"), "{what} leaked a secret: {msg}");
}

/// The operator record of the rejected renewal keeps the account id and the
/// canonical model.
fn assert_operator_record(e: &Env) {
    let errs = e.db.recent_errors(20).unwrap();
    assert!(
        errs.iter().any(|x| x.kind == "needs_signin"
            && x.message.contains("`ag1`")
            && x.model.as_deref() == Some(CANON)),
        "{errs:?}"
    );
}

/// A rejected renewal reaches an alias-only client as "needs sign-in" naming
/// only the alias it asked for, and so does a pinned call on the account it
/// flagged; the operator record keeps the account id and the canonical model.
#[tokio::test]
async fn needs_signin_reaches_alias_clients_without_internal_names() {
    let (e, mock) = alias_env_with_a_rejected_renewal().await;

    // Pooled ACP session for an alias-only key.
    let ctx = pill_router_acp::ConnCtx::connection(
        "ws",
        pill_router_core::CallerIdentity {
            api_key_id: Some("k-alias".into()),
            allowed_models: vec![ALIAS.into()],
            private: false,
        },
    );
    let (tx, _rx) = e.router.client_channel();
    let msg = pill_router_acp::Message::request(
        pill_router_acp::RequestId::Num(1),
        "session/new",
        json!({"cwd": "/tmp", "mcpServers": [], "model": ALIAS}),
    );
    let err = match e.router.handle_with(msg, Some(&tx), &ctx).await {
        Some(pill_router_acp::Message::Response { result, .. }) => result.unwrap_err(),
        other => panic!("{other:?}"),
    };
    assert_client_safe("session/new", &serde_json::to_string(&err).unwrap());

    assert_eq!(mock.posts.lock().len(), 1);

    // Pinned bridge path: the account is flagged by now, so it is skipped
    // without sending the rejected refresh token again.
    let err = e
        .router
        .run_prompt_on_account_for_client("ag1", CANON, ALIAS, vec![])
        .await
        .unwrap_err();
    assert!(
        matches!(err, pill_router_acp::AcpError::Unavailable(_)),
        "{err:?}"
    );
    assert_client_safe("pinned", &err.to_string());
    assert_eq!(mock.posts.lock().len(), 1, "the rejected token again");

    // The operator record keeps both.
    assert_operator_record(&e);
}

/// A pinned call whose own renewal is rejected (nothing flagged the account
/// before it) tells its alias-only caller the account needs sign-in, without
/// internal names, and flags the account; the next pinned call skips it.
#[tokio::test]
async fn pinned_call_whose_own_renewal_is_rejected_needs_signin_without_internal_names() {
    let (e, mock) = alias_env_with_a_rejected_renewal().await;
    assert!(e.pool.quotas().get("ag1").is_none_or(|q| !q.needs_signin));

    let err = e
        .router
        .run_prompt_on_account_for_client("ag1", CANON, ALIAS, vec![])
        .await
        .unwrap_err();
    assert!(matches!(err, AcpError::Unavailable(_)), "{err:?}");
    assert_client_safe("pinned", &err.to_string());
    assert_eq!(mock.posts.lock().len(), 1);
    assert!(e.pool.quotas().get("ag1").unwrap().needs_signin);
    assert_eq!(status(&e), "needs_signin");
    assert!(!e.harness.is_live("ag1"));
    assert!(
        !home(&e).join("mock-methods.log").exists(),
        "the harness must not be spawned"
    );
    assert_operator_record(&e);

    // The flag now keeps the next pinned call off the account.
    let err = e
        .router
        .run_prompt_on_account_for_client("ag1", CANON, ALIAS, vec![])
        .await
        .unwrap_err();
    assert_client_safe("pinned again", &err.to_string());
    assert_eq!(mock.posts.lock().len(), 1, "the rejected token again");
    // The skip writes no second needs_signin row.
    assert_eq!(needs_signin_rows(&e, "ag1"), 1);
}

/// Changes `id`'s quota as fast as it can, as polls do, until `done`. How
/// many of its changes something else undid.
fn poll_nonstop(
    pool: Arc<ModelPoolRouter>,
    id: &'static str,
    done: Arc<AtomicBool>,
) -> std::thread::JoinHandle<usize> {
    std::thread::spawn(move || {
        // A window no model draws on, so it never decides anything.
        let key = BucketKey::scoped(BucketKind::ScopedWeekly, "polls");
        let (mut last, mut lost) = (0.0, 0);
        while !done.load(Ordering::Relaxed) {
            pool.quotas().update(id, AG, chrono::Utc::now(), |q| {
                let known = q.bucket(&key).map_or(0.0, |b| b.used_pct);
                lost += usize::from(known != last);
                last += 1e-6;
                q.upsert_bucket(QuotaBucket::new(key.clone(), last, None));
            });
        }
        lost
    })
}

/// A poll applied while a rejected renewal flags the account is kept.
#[tokio::test(flavor = "multi_thread")]
async fn flagging_a_rejected_renewal_loses_no_poll() {
    let (e, _) = alias_env_with_a_rejected_renewal().await;
    let done = Arc::new(AtomicBool::new(false));
    let polls = poll_nonstop(e.pool.clone(), "ag1", done.clone());
    for _ in 0..100 {
        e.pool.quotas().set_flags("ag1", Some(false), None);
        let bound = e
            .router
            .run_prompt_on_account_for_client("ag1", CANON, ALIAS, vec![])
            .await;
        assert!(bound.is_err());
        assert!(e.pool.quotas().get("ag1").unwrap().needs_signin);
    }
    done.store(true, Ordering::Relaxed);
    assert_eq!(polls.join().unwrap(), 0);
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

#[tokio::test]
async fn token_response_with_an_absurd_expires_in_assumes_one_hour() {
    for expires_in in [json!(1e30), json!(1.8e12), json!(366 * 86400 + 1)] {
        let (base, mock) = token_mock().await;
        let e = ag_env(&base);
        *mock.reply.lock() = (
            200,
            json!({"access_token": "fresh-at", "expires_in": expires_in}),
        );
        let exp = expiring_in(-600);
        store(&e, "expired-at", "rt-1", exp);
        write_token_file(&e, &base, "expired-at", "rt-1", exp);

        e.harness.child(&account(&e)).await.unwrap();

        let v = vault(&e).expires_at.expect("vault expiry set");
        assert!(
            v > expiring_in(3500) && v < expiring_in(3700),
            "{expires_in}: {v}"
        );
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
        // Accounts as a sign-in leaves them: their Cloud Code project known.
        e.db.set_account_meta(id, META_PROJECT_ID, &format!("p-{id}"))
            .unwrap();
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
    let skew = chrono::Duration::seconds(REFRESH_SKEW_SECS);
    // Ends only a test whose token never nears expiry: the wait itself is
    // at most the margin it was renewed with.
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_secs(EXPIRY_MARGIN_SECS.unsigned_abs() + 60);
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

/// Renewals answer with a token that enters the skew about two seconds later,
/// for a turn that must outlast it. The harness spawned with it is watched
/// whatever its spawn took: it is judged against the moment the renewal
/// check started (see `watch_token` and `TokenWatch::renewable`). Tests
/// that assert a harness is not yet expiring use [`expiring_soon`].
fn short_lived(mock: &Mock, access: &str) {
    *mock.reply.lock() = (200, json!({"access_token": access, "expires_in": 302}));
}

/// How long a token renewed by [`expiring_soon`] stays clear of the refresh
/// skew: the tests using it assert a fresh harness is not yet expiring, is
/// reused, or opens sessions before the token nears expiry, so all of that
/// must fit in it, under load too. Whether the harness is retired once it
/// nears expiry is decided at spawn (`watch_token`, `TokenWatch::renewable`
/// in `harness.rs`). The tests waiting for expiry wait this long.
const EXPIRY_MARGIN_SECS: i64 = 20;

/// Renewals answer with a token that enters the skew
/// [`EXPIRY_MARGIN_SECS`] later, for tests that spawn a harness with it and
/// then wait for it to near expiry ([`wait_until_expiring`]).
fn expiring_soon(mock: &Mock, access: &str) {
    *mock.reply.lock() = (
        200,
        json!({"access_token": access, "expires_in": REFRESH_SKEW_SECS + EXPIRY_MARGIN_SECS}),
    );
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
    // The failover is in the activity log, in plain words.
    let switches =
        e.db.query_activity_events(&pill_router_core::events::ActivityQuery {
            kind: Some(pill_router_core::events::ActivityEventKind::AccountSwitch),
            ..Default::default()
        })
        .unwrap()
        .events;
    assert_eq!(switches.len(), 1, "{switches:?}");
    assert_eq!(switches[0].account_id.as_deref(), Some("a2"));
    assert_eq!(
        switches[0].detail.as_ref().unwrap()["from_account_id"],
        "a1"
    );
    assert!(
        switches[0].summary.starts_with("Switched "),
        "{}",
        switches[0].summary
    );
    assert!(!switches[0].summary.contains("invalid_grant"));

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
            OutboundClient::new(Duration::from_secs(10)),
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
    // Exactly one sign-in alert: written by the rejected renewal itself; the
    // two polls after it find the account already blocked.
    let alerts =
        e.db.query_activity_events(&pill_router_core::events::ActivityQuery {
            kind: Some(pill_router_core::events::ActivityEventKind::SigninAlert),
            ..Default::default()
        })
        .unwrap()
        .events;
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0].account_id.as_deref(), Some("a1"));
    assert_eq!(
        alerts[0].severity,
        pill_router_core::events::ActivitySeverity::Warn
    );
    assert!(
        alerts[0].summary.ends_with("needs to be signed in again"),
        "{}",
        alerts[0].summary
    );
    assert!(!alerts[0].summary.contains("invalid_grant"));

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
    expiring_soon(&mock, "fresh-at-1");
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
    expiring_soon(&mock, "fresh-at-1");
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
    wait_until("the prompt in flight", || child.has_in_flight()).await;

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
    expiring_soon(&mock, "fresh-at-1");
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
async fn soft_renewal_failure_keeps_the_harness_across_turns() {
    // Expired, and still valid but inside the refresh skew: either way the
    // token endpoint's outage leaves the harness on the old token, and later
    // turns reuse it instead of retiring and respawning it every turn.
    for (access, expires_in) in [("expired-at", -600), ("expiring-at", 120)] {
        let (base, mock) = token_mock().await;
        *mock.reply.lock() = (503, json!({"error": "backend_error"}));
        let e = ag_pool_env(&base, &["a1"]);
        store_for(&e, "a1", access, expiring_in(expires_in));

        let mut c = Client::new(e.router.clone());
        let (sid, _) = c.new_session().await;
        c.prompt(&sid, "first question").await.unwrap();
        assert_eq!(
            chunk_texts(&c.drain())[0],
            "echo: first question",
            "{access}"
        );
        assert_eq!(mock.posts.lock().len(), 1, "{access}: one renewal attempt");
        assert_eq!(auth_token_of(&e, "a1"), access);
        let first = e.harness.current("a1").expect("a live harness");
        assert!(!first.token_expiring(), "{access}");

        // Later turns, in the same session and a new one, run on it.
        c.prompt(&sid, "second question").await.unwrap();
        assert_eq!(
            chunk_texts(&c.drain())[0],
            "echo: second question",
            "{access}"
        );
        let mut c2 = Client::new(e.router.clone());
        let (sid2, _) = c2.new_session().await;
        c2.prompt(&sid2, "third question").await.unwrap();
        assert_eq!(
            chunk_texts(&c2.drain())[0],
            "echo: third question",
            "{access}"
        );

        let now = e.harness.current("a1").expect("a live harness");
        assert!(Arc::ptr_eq(&first, &now), "{access}: respawned");
        assert!(first.is_alive(), "{access}");
        assert!(!first.was_retired(), "{access}");
        assert_eq!(spawns(&e, "a1"), 1, "{access}");
        assert_eq!(mock.posts.lock().len(), 1, "{access}: renewed again");
        assert_eq!(
            e.db.get_account("a1").unwrap().unwrap().status,
            "active",
            "{access}"
        );
    }
}

#[tokio::test]
async fn harness_left_on_an_old_token_is_retired_once_a_later_renewal_lands() {
    // Expired, and still valid but inside the refresh skew: the token
    // endpoint's outage leaves the harness on the old token. Once the outage
    // clears and a renewal elsewhere (here the one the quota poller runs)
    // lands a fresh token, the next idle turn retires that harness and
    // respawns it once on the fresh token.
    for (access, expires_in) in [("expired-at", -600), ("expiring-at", 120)] {
        let (base, mock) = token_mock().await;
        *mock.reply.lock() = (503, json!({"error": "backend_error"}));
        let e = ag_pool_env(&base, &["a1"]);
        store_for(&e, "a1", access, expiring_in(expires_in));

        let mut c = Client::new(e.router.clone());
        let (sid, _) = c.new_session().await;
        c.prompt(&sid, "first question").await.unwrap();
        assert_eq!(
            chunk_texts(&c.drain())[0],
            "echo: first question",
            "{access}"
        );
        assert_eq!(auth_token_of(&e, "a1"), access);
        let first = e.harness.current("a1").expect("a live harness");
        assert!(!first.token_expiring(), "{access}");

        // The outage clears; the poller's renewal stores a fresh token.
        long_lived(&mock, "fresh-at");
        let renewed = pill_router_acp::harness::renew_expiring_antigravity_token(
            &e.config,
            &e.db,
            &e.vault,
            &OutboundClient::new(Duration::from_secs(10)),
            &e.data_dir(),
            "a1",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(renewed.access_token.expose(), "fresh-at", "{access}");
        assert_eq!(mock.posts.lock().len(), 2, "{access}");
        // The harness still runs on the old token, and now counts as expiring.
        assert_eq!(auth_token_of(&e, "a1"), access);
        assert!(first.token_expiring(), "{access}");

        // The next turn retires it and replays the history on a new harness.
        c.prompt(&sid, "second question").await.unwrap();
        let texts = chunk_texts(&c.drain());
        let echo = &texts[0];
        assert!(echo.contains("User: first question"), "{access}: {echo}");
        assert!(echo.ends_with("second question"), "{access}: {echo}");
        assert_eq!(spawns(&e, "a1"), 2, "{access}");
        assert_eq!(auth_token_of(&e, "a1"), "fresh-at", "{access}");
        assert!(first.was_retired(), "{access}");
        assert!(!first.is_alive(), "{access}");
        let second = e.harness.current("a1").expect("a live harness");
        assert!(!Arc::ptr_eq(&first, &second), "{access}");
        assert!(!second.token_expiring(), "{access}");

        // Later turns, in the same session and a new one, stay on it.
        c.prompt(&sid, "third question").await.unwrap();
        assert_eq!(
            chunk_texts(&c.drain())[0],
            "echo: third question",
            "{access}"
        );
        let mut c2 = Client::new(e.router.clone());
        let (sid2, _) = c2.new_session().await;
        c2.prompt(&sid2, "fourth question").await.unwrap();
        assert_eq!(
            chunk_texts(&c2.drain())[0],
            "echo: fourth question",
            "{access}"
        );
        let now = e.harness.current("a1").expect("a live harness");
        assert!(Arc::ptr_eq(&second, &now), "{access}: respawned again");
        assert_eq!(spawns(&e, "a1"), 2, "{access}");
        assert_eq!(mock.posts.lock().len(), 2, "{access}: renewed again");
        assert_eq!(
            e.db.get_account("a1").unwrap().unwrap().status,
            "active",
            "{access}"
        );
    }
}

/// How early a grant lease renews an Antigravity token (the server's
/// `GRANT_REFRESH_SKEW_SECS`): well before the harness's own refresh skew.
const GRANT_RENEWAL_SKEW_SECS: i64 = 900;

/// Which reuse check meets a harness whose token a router-side renewal
/// replaced: the router's pre-turn check (the next turn in its session) or
/// `HarnessManager::child` (a new session opened first).
#[derive(Clone, Copy, Debug)]
enum FirstAfterRenewal {
    Turn,
    NewSession,
}

/// A harness spawned on a token clear of the refresh skew is watched. A
/// renewal by the router (here a grant lease, renewing 900 s before expiry)
/// then writes a fresh token into its home, which the running harness never
/// reads. Once its own token enters the skew, it is retired on the next idle
/// reuse and respawned once on the fresh token, without another renewal:
/// otherwise its in-process refresh would run on the old grant.
async fn harness_is_retired_after_a_router_renewal(first_after: FirstAfterRenewal) {
    let (base, mock) = token_mock().await;
    let e = ag_pool_env(&base, &["a1"]);
    let spawned_on = expiring_in(REFRESH_SKEW_SECS + EXPIRY_MARGIN_SECS);
    store_for(&e, "a1", "spawn-at", spawned_on);

    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "first question").await.unwrap();
    assert_eq!(chunk_texts(&c.drain())[0], "echo: first question");
    assert_eq!(auth_token_of(&e, "a1"), "spawn-at");
    assert_eq!(mock.posts.lock().len(), 0, "clear of the skew: not renewed");
    let first = e.harness.current("a1").expect("a live harness");
    assert!(!first.token_expiring());

    // A grant lease renews the token early, into the vault and the live home.
    long_lived(&mock, "fresh-at");
    let renewed = pill_router_acp::harness::renew_expiring_antigravity_token_with_skew(
        &e.config,
        &e.db,
        &e.vault,
        &OutboundClient::new(Duration::from_secs(10)),
        &e.data_dir(),
        "a1",
        GRANT_RENEWAL_SKEW_SECS,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(renewed.access_token.expose(), "fresh-at");
    assert_eq!(mock.posts.lock().len(), 1);
    assert_eq!(token_file_of(&e, "a1")["token"], "fresh-at");
    // The harness still runs on the token it was spawned with.
    assert_eq!(auth_token_of(&e, "a1"), "spawn-at");

    // Its token enters the skew (it only drifts deeper from here).
    let skew = chrono::Duration::seconds(REFRESH_SKEW_SECS);
    wait_until("the spawn token inside the refresh skew", || {
        spawned_on <= chrono::Utc::now() + skew
    })
    .await;

    let mut c2 = Client::new(e.router.clone());
    let sid2 = match first_after {
        FirstAfterRenewal::Turn => None,
        FirstAfterRenewal::NewSession => {
            let (sid2, _) = c2.new_session().await;
            assert!(first.was_retired(), "{first_after:?}: kept by child()");
            Some(sid2)
        }
    };
    // The next turn of the first session runs on a new harness and replays
    // the history.
    c.prompt(&sid, "second question").await.unwrap();
    assert_eq!(
        spawns(&e, "a1"),
        2,
        "{first_after:?}: kept on the old token"
    );
    let texts = chunk_texts(&c.drain());
    let echo = &texts[0];
    assert!(
        echo.contains("User: first question"),
        "{first_after:?}: {echo}"
    );
    assert!(echo.ends_with("second question"), "{first_after:?}: {echo}");
    assert_eq!(auth_token_of(&e, "a1"), "fresh-at", "{first_after:?}");
    assert!(first.was_retired(), "{first_after:?}");
    assert!(!first.is_alive(), "{first_after:?}");
    let second = e.harness.current("a1").expect("a live harness");
    assert!(!Arc::ptr_eq(&first, &second), "{first_after:?}");
    assert!(!second.token_expiring(), "{first_after:?}");
    assert_eq!(
        mock.posts.lock().len(),
        1,
        "{first_after:?}: the respawn renewed again"
    );

    // Later turns, in the same session and a new one, stay on it.
    c.prompt(&sid, "third question").await.unwrap();
    assert_eq!(
        chunk_texts(&c.drain())[0],
        "echo: third question",
        "{first_after:?}"
    );
    let sid2 = match sid2 {
        Some(sid2) => sid2,
        None => c2.new_session().await.0,
    };
    c2.prompt(&sid2, "fourth question").await.unwrap();
    assert_eq!(
        chunk_texts(&c2.drain())[0],
        "echo: fourth question",
        "{first_after:?}"
    );
    let now = e.harness.current("a1").expect("a live harness");
    assert!(
        Arc::ptr_eq(&second, &now),
        "{first_after:?}: respawned again"
    );
    assert_eq!(spawns(&e, "a1"), 2, "{first_after:?}");
    assert_eq!(mock.posts.lock().len(), 1, "{first_after:?}: renewed again");
    assert_eq!(
        e.db.get_account("a1").unwrap().unwrap().status,
        "active",
        "{first_after:?}"
    );
}

#[tokio::test]
async fn next_turn_retires_a_harness_whose_token_a_router_renewal_replaced() {
    harness_is_retired_after_a_router_renewal(FirstAfterRenewal::Turn).await;
}

#[tokio::test]
async fn new_session_retires_a_harness_whose_token_a_router_renewal_replaced() {
    harness_is_retired_after_a_router_renewal(FirstAfterRenewal::NewSession).await;
}

#[tokio::test]
async fn router_keeps_a_shared_harness_while_another_turn_runs_on_it() {
    let (base, mock) = token_mock().await;
    let e = ag_pool_env(&base, &["a1"]);
    expiring_soon(&mock, "fresh-at-1");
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
    wait_until("s1's turn in flight", || child.has_in_flight()).await;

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

// ---- Sessions left on a harness another session retired ----

/// Account switches in the activity log.
fn account_switches(e: &Env) -> Vec<pill_router_core::events::ActivityEvent> {
    e.db.query_activity_events(&pill_router_core::events::ActivityQuery {
        kind: Some(pill_router_core::events::ActivityEventKind::AccountSwitch),
        ..Default::default()
    })
    .unwrap()
    .events
}

/// `needs_signin` error rows for account `id`.
fn needs_signin_rows(e: &Env, id: &str) -> usize {
    let target = format!("acct:{id}");
    e.db.recent_errors(100)
        .unwrap()
        .iter()
        .filter(|x| x.kind == "needs_signin" && x.target.as_deref() == Some(target.as_str()))
        .count()
}

/// Who retires the shared harness once its token nears expiry: a peer
/// session's pre-turn check (`retire_if_idle`) or a new session's
/// `HarnessManager::child`.
#[derive(Clone, Copy, Debug)]
enum Retirer {
    PeerTurn,
    NewSession,
}

/// Two sessions on one a1 harness (a2, when listed, is the spare), both with
/// a turn behind them, and that harness, once its token is inside the
/// refresh skew. One renewal so far: the spawn's.
async fn two_sessions_on_an_expiring_a1_harness(
    ids: &[&str],
) -> (Env, Mock, Client, String, Client, String, Arc<AcpChild>) {
    let (base, mock) = token_mock().await;
    let e = ag_pool_env(&base, ids);
    expiring_soon(&mock, "fresh-at-1");
    store_for(&e, "a1", "expired-at", expiring_in(-600));
    if ids.contains(&"a2") {
        store_for(&e, "a2", "valid-at", expiring_in(3600));
    }
    let mut c1 = Client::new(e.router.clone());
    let mut c2 = Client::new(e.router.clone());
    let (s1, m1) = c1.new_session().await;
    let (s2, m2) = c2.new_session().await;
    assert_eq!(m1["_meta"]["pillRouter"]["accountId"], "a1");
    assert_eq!(m2["_meta"]["pillRouter"]["accountId"], "a1");
    c1.prompt(&s1, "first question").await.unwrap();
    assert_eq!(chunk_texts(&c1.drain())[0], "echo: first question");
    c2.prompt(&s2, "first question").await.unwrap();
    assert_eq!(chunk_texts(&c2.drain())[0], "echo: first question");
    let first = e.harness.current("a1").expect("a live harness");
    assert_eq!(spawns(&e, "a1"), 1);
    assert_eq!(mock.posts.lock().len(), 1);
    wait_until_expiring(&e, "a1").await;
    assert!(first.token_expiring());
    (e, mock, c1, s1, c2, s2, first)
}

/// `c2`'s binding is left on a harness another session retired for its
/// token: by `c1`'s next turn, or by a new session (`c3`, returned).
async fn retire_under_a_peer(
    e: &Env,
    retirer: Retirer,
    c1: &mut Client,
    s1: &str,
) -> (Option<Client>, Result<Value, RpcError>) {
    match retirer {
        Retirer::PeerTurn => (None, c1.prompt(s1, "second question").await),
        Retirer::NewSession => {
            let mut c3 = Client::new(e.router.clone());
            let r = c3
                .call("session/new", json!({"cwd": "/tmp", "mcpServers": []}))
                .await;
            (Some(c3), r)
        }
    }
}

/// A session whose harness another session retired for its token binds the
/// same account again (history replayed on the new harness), never the
/// next account in its plan.
async fn stranded_session_stays_on_its_account(retirer: Retirer) {
    let (e, mock, mut c1, s1, mut c2, s2, first) =
        two_sessions_on_an_expiring_a1_harness(&["a1", "a2"]).await;
    long_lived(&mock, "fresh-at-2");

    let (_c3, r) = retire_under_a_peer(&e, retirer, &mut c1, &s1).await;
    let r = r.unwrap();
    if let Retirer::NewSession = retirer {
        assert_eq!(r["_meta"]["pillRouter"]["accountId"], "a1", "{retirer:?}");
    }
    assert!(first.was_retired(), "{retirer:?}");
    assert_eq!(spawns(&e, "a1"), 2, "{retirer:?}");
    c1.drain();

    // c2's binding is on the retired harness: its next turn rebinds a1.
    c2.prompt(&s2, "second question").await.unwrap();
    let texts = chunk_texts(&c2.drain());
    let echo = &texts[0];
    assert!(echo.contains("User: first question"), "{retirer:?}: {echo}");
    assert!(echo.ends_with("second question"), "{retirer:?}: {echo}");
    assert!(texts[1].ends_with("/a1"), "{retirer:?}: {texts:?}");
    assert_eq!(spawns(&e, "a1"), 2, "{retirer:?}: respawned again");
    assert_eq!(spawns(&e, "a2"), 0, "{retirer:?}");
    assert_eq!(mock.posts.lock().len(), 2, "{retirer:?}");
    assert_eq!(auth_token_of(&e, "a1"), "fresh-at-2", "{retirer:?}");
    assert!(account_switches(&e).is_empty(), "{retirer:?}");

    // The replay happens once.
    c2.prompt(&s2, "third").await.unwrap();
    assert_eq!(chunk_texts(&c2.drain())[0], "echo: third", "{retirer:?}");
}

#[tokio::test]
async fn session_left_on_a_harness_a_new_session_retired_stays_on_its_account() {
    stranded_session_stays_on_its_account(Retirer::NewSession).await;
}

#[tokio::test]
async fn session_left_on_a_harness_a_peer_turn_retired_stays_on_its_account() {
    stranded_session_stays_on_its_account(Retirer::PeerTurn).await;
}

#[tokio::test]
async fn session_left_on_a_retired_harness_of_a_rested_account_moves_on() {
    let (e, mock, mut c1, s1, mut c2, s2, first) =
        two_sessions_on_an_expiring_a1_harness(&["a1", "a2"]).await;
    long_lived(&mock, "fresh-at-2");
    let (_c3, r) = retire_under_a_peer(&e, Retirer::NewSession, &mut c1, &s1).await;
    r.unwrap();
    assert!(first.was_retired());
    assert_eq!(spawns(&e, "a1"), 2);

    // Rested since: the conversation moves to a2, not back to a1.
    e.pool.priorities().set("a1", RoutingPriority::Rest);
    c2.prompt(&s2, "second question").await.unwrap();
    let texts = chunk_texts(&c2.drain());
    assert!(texts[0].contains("User: first question"), "{texts:?}");
    assert!(texts[1].ends_with("/a2"), "{texts:?}");
    assert_eq!(spawns(&e, "a1"), 2);
    assert_eq!(spawns(&e, "a2"), 1);
    assert_eq!(mock.posts.lock().len(), 2);
    let info = e
        .router
        .sessions()
        .into_iter()
        .find(|s| s.session_id == s2)
        .unwrap();
    assert_eq!(info.account_id.as_deref(), Some("a2"));
}

/// The harness's token nears expiry and its renewal is then rejected, by
/// whichever session retires it first. A session left on that harness
/// rebinds without sending the rejected refresh token again: it moves to
/// the spare account, or (with none) fails with the usual no-capacity
/// error.
async fn stranded_session_skips_an_account_needing_signin(retirer: Retirer, spare: bool) {
    let ids: &[&str] = if spare { &["a1", "a2"] } else { &["a1"] };
    let (e, mock, mut c1, s1, mut c2, s2, first) =
        two_sessions_on_an_expiring_a1_harness(ids).await;
    let case = format!("{retirer:?}, spare: {spare}");
    *mock.reply.lock() = (
        400,
        json!({"error": "invalid_grant", "error_description": "Token has been expired or revoked."}),
    );

    let (_c3, r) = retire_under_a_peer(&e, retirer, &mut c1, &s1).await;
    match (spare, retirer) {
        (true, Retirer::NewSession) => {
            assert_eq!(
                r.unwrap()["_meta"]["pillRouter"]["accountId"],
                "a2",
                "{case}"
            )
        }
        (true, Retirer::PeerTurn) => {
            r.unwrap();
            assert!(chunk_texts(&c1.drain())[1].ends_with("/a2"), "{case}");
        }
        (false, _) => {
            let err = r.unwrap_err();
            assert!(err.message.contains("needs sign-in"), "{case}: {err:?}");
        }
    }
    assert!(first.was_retired(), "{case}");
    assert!(e.pool.quotas().get("a1").unwrap().needs_signin, "{case}");
    assert_eq!(mock.posts.lock().len(), 2, "{case}");
    assert_eq!(needs_signin_rows(&e, "a1"), 1, "{case}");

    let r = c2.prompt(&s2, "second question").await;
    if spare {
        r.unwrap();
        let texts = chunk_texts(&c2.drain());
        assert!(
            texts[0].contains("User: first question"),
            "{case}: {texts:?}"
        );
        assert!(texts[1].ends_with("/a2"), "{case}: {texts:?}");
    } else {
        let err = r.unwrap_err();
        assert_eq!(err.code, codes::NO_CAPACITY, "{case}: {err:?}");
    }
    // No second token request, no second error row, no respawn.
    assert_eq!(
        mock.posts.lock().len(),
        2,
        "{case}: the rejected token again"
    );
    assert_eq!(needs_signin_rows(&e, "a1"), 1, "{case}");
    assert_eq!(spawns(&e, "a1"), 1, "{case}");
    assert!(!e.harness.is_live("a1"), "{case}");
}

#[tokio::test]
async fn session_left_on_a_harness_whose_renewal_a_peer_turn_got_rejected_moves_on() {
    stranded_session_skips_an_account_needing_signin(Retirer::PeerTurn, true).await;
}

#[tokio::test]
async fn session_left_on_a_harness_whose_renewal_a_new_session_got_rejected_moves_on() {
    stranded_session_skips_an_account_needing_signin(Retirer::NewSession, true).await;
}

#[tokio::test]
async fn session_left_on_a_harness_whose_renewal_was_rejected_has_no_capacity_without_a_spare() {
    stranded_session_skips_an_account_needing_signin(Retirer::PeerTurn, false).await;
}

#[tokio::test]
async fn pinned_prompt_skips_an_account_needing_signin() {
    let (base, mock) = token_mock().await;
    let e = ag_pool_env(&base, &["a1"]);
    store_for(&e, "a1", "valid-at", expiring_in(3600));
    let mut q = AccountQuota::new("a1", AG, chrono::Utc::now());
    q.needs_signin = true;
    e.pool.quotas().upsert(q);

    let err = e
        .router
        .run_prompt_on_account("a1", AG_MODEL, vec![json!({"type": "text", "text": "hi"})])
        .await
        .unwrap_err();
    // The caller learns why, as from a rejected renewal.
    assert!(matches!(err, AcpError::Unavailable(_)), "{err:?}");
    assert!(err.to_string().contains("needs sign-in"), "{err}");
    assert!(!err.to_string().contains("a1"), "{err}");
    assert_eq!(spawns(&e, "a1"), 0);
    assert!(!e.harness.is_live("a1"));
    assert_eq!(mock.posts.lock().len(), 0);
}

/// A pooled session waiting on full a1 (its only slot held by another
/// session) when a1 gets flagged `needs_signin`: the wait ends with the
/// usual no-capacity error, without a token request, a capacity record or a
/// bind. With `cap_raised`, the per-account cap goes to 2 right after the
/// flag, so the wait's next recheck always wins a slot on the flagged
/// account and must still not bind it (the check after the wait); otherwise
/// the cap stays at 1 and the wait's own periodic recheck drops a1.
async fn full_account_wait_skips_an_account_needing_signin(cap_raised: bool) {
    let (base, mock) = token_mock().await;
    let e = ag_pool_env(&base, &["a1"]);
    e.config
        .update(|c| {
            c.acp.max_concurrent_sessions_per_account = 1;
            Ok(())
        })
        .unwrap();
    store_for(&e, "a1", "valid-at", expiring_in(3600));
    let mut holder = Client::new(e.router.clone());
    let (_held, _) = holder.new_session().await;
    assert_eq!(e.router.sessions_in_use("a1"), 1);

    let mut waiter = Client::new(e.router.clone());
    let waiting = tokio::spawn(async move {
        waiter
            .call("session/new", json!({"cwd": "/tmp", "mcpServers": []}))
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "cap_raised: {cap_raised}");

    let started = std::time::Instant::now();
    let mut q = AccountQuota::new("a1", AG, chrono::Utc::now());
    q.needs_signin = true;
    e.pool.quotas().upsert(q);
    // No await between the flag and the raise: the wait's next recheck
    // reads the raised cap and wins a slot on the flagged account.
    if cap_raised {
        e.config
            .update(|c| {
                c.acp.max_concurrent_sessions_per_account = 2;
                Ok(())
            })
            .unwrap();
    }
    let err = tokio::time::timeout(std::time::Duration::from_secs(10), waiting)
        .await
        .expect("the wait ends")
        .unwrap()
        .unwrap_err();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "cap_raised: {cap_raised}: {:?}",
        started.elapsed()
    );
    assert_eq!(
        err.code,
        codes::NO_CAPACITY,
        "cap_raised: {cap_raised}: {err:?}"
    );
    assert!(
        !e.db
            .recent_errors(50)
            .unwrap()
            .iter()
            .any(|x| x.kind == "session_limit"),
        "cap_raised: {cap_raised}"
    );
    assert_eq!(mock.posts.lock().len(), 0, "cap_raised: {cap_raised}");
    assert_eq!(needs_signin_rows(&e, "a1"), 0, "cap_raised: {cap_raised}");
    assert_eq!(spawns(&e, "a1"), 1, "cap_raised: {cap_raised}");
    // Only the holder's slot (a slot the wait won is given back).
    assert_eq!(
        e.router.sessions_in_use("a1"),
        1,
        "cap_raised: {cap_raised}"
    );
}

#[tokio::test]
async fn full_account_wait_drops_an_account_flagged_needs_signin() {
    full_account_wait_skips_an_account_needing_signin(false).await;
}

#[tokio::test]
async fn full_account_wait_with_a_raised_cap_never_binds_an_account_flagged_needs_signin() {
    full_account_wait_skips_an_account_needing_signin(true).await;
}

/// The unflagged companion of the `cap_raised` case above: a pooled session
/// waiting on full a1 (its only slot held by another session) binds a1 once
/// the per-account cap goes to 2. Only a cap read live while the wait runs
/// sees the raise; a value captured when the wait started would keep it
/// waiting until `PERMIT_WAIT` and end in a `session_limit` record.
#[tokio::test]
async fn full_account_wait_binds_once_the_cap_is_raised() {
    let (base, mock) = token_mock().await;
    let e = ag_pool_env(&base, &["a1"]);
    e.config
        .update(|c| {
            c.acp.max_concurrent_sessions_per_account = 1;
            Ok(())
        })
        .unwrap();
    store_for(&e, "a1", "valid-at", expiring_in(3600));
    let mut holder = Client::new(e.router.clone());
    let (_held, _) = holder.new_session().await;
    assert_eq!(e.router.sessions_in_use("a1"), 1);

    let mut waiter = Client::new(e.router.clone());
    // The waiter comes back with its result, so its connection stays open
    // while the slots are counted.
    let waiting = tokio::spawn(async move {
        let r = waiter
            .call("session/new", json!({"cwd": "/tmp", "mcpServers": []}))
            .await;
        (waiter, r)
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());

    let started = std::time::Instant::now();
    e.config
        .update(|c| {
            c.acp.max_concurrent_sessions_per_account = 2;
            Ok(())
        })
        .unwrap();
    let (_waiter, r) = tokio::time::timeout(std::time::Duration::from_secs(10), waiting)
        .await
        .expect("the wait ends")
        .unwrap();
    let session = r.expect("the waiter binds a1");
    assert!(session["sessionId"].is_string(), "{session}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    // The holder's slot and the waiter's.
    assert_eq!(e.router.sessions_in_use("a1"), 2);
    assert!(
        !e.db
            .recent_errors(50)
            .unwrap()
            .iter()
            .any(|x| x.kind == "session_limit")
    );
    assert_eq!(mock.posts.lock().len(), 0);
    assert_eq!(needs_signin_rows(&e, "a1"), 0);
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
    AntigravityPoller::new(e.config.clone(), e.data_dir())
        .with_token_renewal(
            e.db.clone(),
            e.vault.clone(),
            OutboundClient::new(Duration::from_secs(10)),
        )
        .with_quota_endpoints(vec![])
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
    assert!(
        rejected_marker(&e, "ag1")
            .unwrap()
            .contains("invalid_grant")
    );

    // Later polls keep the account out without spending another request.
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(r.needs_signin && !r.passive, "{r:?}");
    assert_eq!(mock.posts.lock().len(), 1);
}

fn rejected_marker(e: &Env, id: &str) -> Option<String> {
    e.db.account_meta(id, pill_router_acp::credentials::META_RENEWAL_REJECTED)
        .unwrap()
}

/// Point the Antigravity binary at the mock server with `extra` probe flags,
/// logging `log` on `session/new`.
fn use_probe_log(e: &Env, log: &str, extra: &[String]) {
    let path = e.data_dir().join("ag-debug.log");
    std::fs::write(&path, log).unwrap();
    let mut args = vec!["--mock-ag-debug".to_string(), path.display().to_string()];
    args.extend_from_slice(extra);
    e.config
        .update(|c| {
            c.harness.binaries.insert(
                AG,
                HarnessBinary {
                    path: mock_bin(),
                    args,
                },
            );
            Ok(())
        })
        .unwrap();
}

const QUOTA_LOG: &str = "loadCodeAssist response: {'currentTier': {'id': 'free-tier'}}\n\
     CCPA fetchAvailableModels raw response: {\"models\": {\"gemini-4-flash\": {\"quotaInfo\": {\"remainingFraction\": 0.5}}}}\n";

fn poll_loop(e: &Env) -> pill_router_acp::PollerLoop {
    use pill_router_acp::PollerLoop;
    PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        PollerLoop::default_pollers(
            &e.config,
            &e.data_dir(),
            OutboundClient::new(Duration::from_secs(10)),
            &e.db,
            &e.vault,
        ),
    )
}

/// Ten accounts, two probe slots: two model listings held at `session/new`
/// keep both slots for longer than the per-account budget while all ten
/// quota polls queue behind them. The budget must only start once an
/// account holds a slot, so every poll still answers. The hold is a lower
/// bound (slowness only makes the queue longer), the held listings end only
/// on the test's release (`common::HELD_PROBE_TIMEOUT`), and the budget is ample
/// for one probe that is not held.
#[tokio::test]
async fn queued_accounts_do_not_time_out_waiting_for_a_probe_slot() {
    let ids: Vec<String> = (0..10).map(|i| format!("q{i}")).collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let (base, mock) = token_mock().await;
    let e = ag_pool_env(&base, &refs);
    for id in &refs {
        store_for(&e, id, "valid-at", expiring_in(3600));
    }
    let hold = e.data_dir().join("ag-hold");
    let methods = e.data_dir().join("ag-probe-methods.log");
    use_probe_log(
        &e,
        QUOTA_LOG,
        &[
            "--mock-ag-hold".into(),
            hold.display().to_string(),
            "--mock-methods-log".into(),
            methods.display().to_string(),
            "--mock-ag-litter".into(),
        ],
    );
    let lp = held_probe_poll_loop(&e);
    lp.set_poll_timeout(std::time::Duration::from_millis(100));
    let budget = std::time::Duration::from_secs(10);
    lp.set_antigravity_poll_timeout(budget);

    // Two model listings take both probe slots and hold them.
    let (a0, a1) = (account_of(&e, "q0"), account_of(&e, "q1"));
    let listings = futures::future::join(lp.list_account_models(&a0), lp.list_account_models(&a1));
    tokio::pin!(listings);
    tokio::select! {
        r = &mut listings => panic!("the model listings ended while held: {r:?}"),
        () = wait_until("two held probes", || count_of(&methods, "session/new") >= 2) => {}
    }
    // Then the ten quota polls, queued behind them for longer than their
    // budget; no third probe starts while both slots are held.
    let release = async {
        tokio::time::sleep(budget + std::time::Duration::from_millis(500)).await;
        assert_eq!(
            count_of(&methods, "session/new"),
            2,
            "a probe started while both slots were held"
        );
        std::fs::write(&hold, "").unwrap();
    };
    let (health, (l0, l1), ()) =
        tokio::join!(lp.poll_accounts(None, false), &mut listings, release);
    assert!(matches!(l0, Ok(Some(_))), "{l0:?}");
    assert!(matches!(l1, Ok(Some(_))), "{l1:?}");
    assert_eq!(health.len(), 10);
    for h in &health {
        assert_eq!(h.status, "active", "{}: {:?}", h.account_id, h.error);
        assert!(!h.buckets.is_empty(), "{}", h.account_id);
    }
    assert_eq!(count_of(&methods, "session/new"), 12);
    assert!(mock.posts.lock().is_empty(), "valid tokens are not renewed");
    // Probe homes are gone; the two slot dirs stay, emptied: twelve probes
    // each left files in their TMPDIR and none of them remain.
    let homes = e.data_dir().join("tmp/ag-probes");
    assert_eq!(std::fs::read_dir(&homes).unwrap().count(), 0);
    let unpack = e.data_dir().join("tmp/ag-unpack");
    let slots: Vec<PathBuf> = std::fs::read_dir(&unpack)
        .unwrap()
        .map(|d| d.unwrap().path())
        .collect();
    assert_eq!(slots.len(), 2, "{slots:?}");
    for slot in &slots {
        assert_eq!(std::fs::read_dir(slot).unwrap().count(), 0, "{slot:?}");
    }
}

#[tokio::test]
async fn probes_wipe_their_private_tmpdir_and_keep_the_isolated_home() {
    let (base, _mock) = token_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    let env_file = e.data_dir().join("probe-env");
    use_probe_log(
        &e,
        QUOTA_LOG,
        &[
            "--mock-ag-env".into(),
            env_file.display().to_string(),
            "--mock-ag-litter".into(),
        ],
    );
    let p = probe_poller_keep_args(&e);
    let mut seen = Vec::new();
    let mut litter = Vec::new();
    for _ in 0..3 {
        let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
        assert!(!r.buckets.is_empty(), "{r:?}");
        let text = std::fs::read_to_string(&env_file).unwrap();
        let get = |k: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(&format!("{k}=")))
                .unwrap()
                .to_string()
        };
        seen.push((get("TMPDIR"), get("HOME")));
        litter.push(get("LITTER"));
        // Every probe leaves a uniquely named file in its TMPDIR (the server
        // is killed before it cleans up); the slot is empty once it returns.
        let tmp = PathBuf::from(get("TMPDIR"));
        assert_eq!(
            std::fs::read_dir(&tmp).unwrap().count(),
            0,
            "leaked files in {tmp:?}"
        );
    }
    for (i, f) in litter.iter().enumerate() {
        assert!(!f.is_empty(), "probe {i} wrote no file into its TMPDIR");
        assert!(PathBuf::from(f).starts_with(&seen[i].0), "{f}");
        assert!(!PathBuf::from(f).exists(), "{f} leaked");
    }
    assert_ne!(litter[0], litter[1], "each probe writes a new file");
    let unpack = e.data_dir().join("tmp/ag-unpack");
    for (tmp, home) in &seen {
        assert!(PathBuf::from(tmp).starts_with(&unpack), "{tmp}");
        assert!(
            PathBuf::from(home).starts_with(e.data_dir().join("tmp/ag-probes")),
            "{home}"
        );
        assert!(!PathBuf::from(home).exists(), "probe home removed");
    }
    assert_eq!(
        seen[0].0, seen[1].0,
        "a sequential probe reuses its slot dir"
    );
    assert_ne!(seen[0].1, seen[1].1, "every probe gets a fresh home");
    assert!(
        walkdir_files(&unpack).is_empty(),
        "{:?}",
        walkdir_files(&unpack)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&seen[0].0).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
    // The unpack dir never receives the token.
    let walk = walkdir_files(&unpack);
    assert!(
        walk.iter().all(|f| !f.ends_with("acp_token.json")),
        "{walk:?}"
    );
}

fn walkdir_files(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walkdir_files(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

/// An Antigravity poller with token renewal, using the binary as configured.
fn probe_poller_keep_args(e: &Env) -> AntigravityPoller {
    AntigravityPoller::new(e.config.clone(), e.data_dir())
        .with_token_renewal(
            e.db.clone(),
            e.vault.clone(),
            OutboundClient::new(Duration::from_secs(10)),
        )
        .with_quota_endpoints(vec![])
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_a_probe_kills_its_server() {
    let (base, _mock) = token_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    let pidfile = e.data_dir().join("probe.pid");
    use_probe_log(
        &e,
        "__hang__\n",
        &["--mock-ag-pidfile".into(), pidfile.display().to_string()],
    );
    let p = Arc::new(probe_poller_keep_args(&e));
    let (acct, cred) = (account(&e), vault(&e));
    let task = {
        let p = p.clone();
        tokio::spawn(async move { p.poll(&acct, Some(&cred)).await })
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let pid = loop {
        if let Some(pid) = std::fs::read_to_string(&pidfile)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            break pid;
        }
        assert!(std::time::Instant::now() < deadline, "probe never started");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    // The server is killed (gone, or a zombie awaiting its reaper).
    let alive = |pid: u32| {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
        !stat.is_empty() && !stat.starts_with('Z')
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while alive(pid) {
        assert!(
            std::time::Instant::now() < deadline,
            "probe server {pid} outlived its probe"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // Its private home (with the token copy) is gone too.
    let homes = e.data_dir().join("tmp/ag-probes");
    assert_eq!(std::fs::read_dir(&homes).unwrap().count(), 0);
}

#[tokio::test]
async fn refresh_error_with_a_fresh_token_does_not_stick() {
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    seed_project(&e, "p-1");
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    use_probe_log(
        &e,
        "google.auth.exceptions.RefreshError: ('backendError: 503', {})\n",
        &[],
    );
    let lp = poll_loop(&e);
    let h = lp.check_account(&account(&e)).await;
    assert_eq!(h.status, "error", "{h:?}");
    assert!(!h.needs_signin);
    assert!(h.error.as_deref().unwrap().contains("transient"), "{h:?}");
    assert_eq!(status(&e), "error");
    assert!(rejected_marker(&e, "ag1").is_none());
    assert!(
        !e.pool.quotas().get("ag1").is_some_and(|q| q.needs_signin),
        "never taken out of routing"
    );

    // Even an account a weaker signal left in needs_signin is probed again.
    e.db.set_account_status("ag1", "needs_signin", Some("RefreshError"))
        .unwrap();
    use_probe_log(&e, QUOTA_LOG, &[]);
    let h = lp.check_account(&account(&e)).await;
    assert_eq!(h.status, "active", "{h:?}");
    assert!(!h.buckets.is_empty());
    assert_eq!(status(&e), "active");
    assert!(mock.posts.lock().is_empty());
}

#[tokio::test]
async fn resignin_clears_a_rejected_renewal_and_resumes_probing() {
    use pill_router_acp::SigninManager;
    use pill_router_acp::signin::{SigninSettings, TokenFormat};
    let (base, mock) = token_mock().await;
    let e = ag_env(&base);
    *mock.reply.lock() = (400, json!({"error": "invalid_grant"}));
    let exp = expiring_in(-600);
    store(&e, "expired-at", "rt-1", exp);
    write_token_file(&e, &base, "expired-at", "rt-1", exp);
    seed_project(&e, "p-1");
    use_probe_log(&e, QUOTA_LOG, &[]);

    let mut settings = SigninSettings::default();
    settings.antigravity.token_url = format!("{base}/cfg/token");
    settings.antigravity.client_id = Some("cfg-id".into());
    settings.antigravity.client_secret = Some("cfg-secret".into());
    settings.antigravity.token_format = TokenFormat::Form;
    let http = OutboundClient::new(Duration::from_secs(10));
    let pollers = pill_router_acp::PollerLoop::default_pollers(
        &e.config,
        &e.data_dir(),
        http.clone(),
        &e.db,
        &e.vault,
    );
    let m = SigninManager::new(
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
        e.pool.clone(),
        e.data_dir(),
        http,
        settings,
        pollers,
    );

    // The renewal is rejected once; later polls skip the account.
    let lp = poll_loop(&e);
    let h = lp.check_account(&account(&e)).await;
    assert_eq!(h.status, "needs_signin", "{h:?}");
    assert!(rejected_marker(&e, "ag1").is_some());
    lp.check_account(&account(&e)).await;
    assert_eq!(mock.posts.lock().len(), 1, "no request for a revoked grant");

    // A real re-sign-in through the sign-in manager clears the marker, and
    // its own first probe already reads quota again.
    *mock.reply.lock() = (
        200,
        json!({"access_token": "signed-in-at", "refresh_token": "rt-2", "expires_in": 3599}),
    );
    let s = m.start(AG, "", Some("ag1")).await.unwrap();
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(r.account_id, "ag1");
    assert_eq!(r.status, "active", "{r:?}");
    assert_eq!(r.plan_tier.as_deref(), Some("free-tier"));
    assert!(rejected_marker(&e, "ag1").is_none());
    // The new grant (rt-2) rewrote the token file and kept its project.
    let file = token_file(&e);
    assert_eq!(file["refresh_token"], "rt-2");
    assert_eq!(file["project_id"], "p-1");

    let h = lp.check_account(&account(&e)).await;
    assert_eq!(h.status, "active", "{h:?}");
    assert!(!h.buckets.is_empty());
}

// ---- Cloud Code quota summary (`retrieveUserQuotaSummary`) ----

const SUMMARY_PATH: &str = "/v1internal:retrieveUserQuotaSummary";
const LOAD_PATH: &str = "/v1internal:loadCodeAssist";

/// One recorded Cloud Code call.
#[derive(Clone, Debug)]
struct CcCall {
    path: String,
    headers: HashMap<String, String>,
    body: Value,
    at: std::time::Instant,
}

/// One-off Cloud Code replies per path, in order.
type QueuedReplies = HashMap<String, std::collections::VecDeque<(u16, Value)>>;

#[derive(Clone, Default)]
struct CloudCode {
    calls: Arc<Mutex<Vec<CcCall>>>,
    /// Reply per path (default: 404).
    replies: Arc<Mutex<HashMap<String, (u16, Value)>>>,
    /// One-off replies per path, used up in order before `replies`.
    queued: Arc<Mutex<QueuedReplies>>,
    /// Access tokens answered with 401.
    rejected: Arc<Mutex<Vec<String>>>,
    /// How long every answer waits (a slow endpoint).
    delay: Arc<Mutex<std::time::Duration>>,
}

impl CloudCode {
    fn reply(&self, path: &str, status: u16, body: Value) {
        self.replies.lock().insert(path.into(), (status, body));
    }
    fn queue(&self, path: &str, status: u16, body: Value) {
        self.queued
            .lock()
            .entry(path.into())
            .or_default()
            .push_back((status, body));
    }
    fn calls_to(&self, path: &str) -> Vec<CcCall> {
        self.calls
            .lock()
            .iter()
            .filter(|c| c.path == path)
            .cloned()
            .collect()
    }
}

/// A mock Cloud Code endpoint (base URL, handle).
async fn cloud_code_mock() -> (String, CloudCode) {
    let cc = CloudCode::default();
    let app = axum::Router::new()
        .route(
            "/{*path}",
            post(
                |State(cc): State<CloudCode>,
                 uri: Uri,
                 headers: axum::http::HeaderMap,
                 body: String| async move {
                    let headers: HashMap<String, String> = headers
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
                        .collect();
                    let token = headers
                        .get("authorization")
                        .and_then(|a| a.strip_prefix("Bearer "))
                        .unwrap_or("")
                        .to_string();
                    cc.calls.lock().push(CcCall {
                        path: uri.path().to_string(),
                        headers,
                        body: serde_json::from_str(&body).unwrap_or(Value::Null),
                        at: std::time::Instant::now(),
                    });
                    let delay = *cc.delay.lock();
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    if cc.rejected.lock().contains(&token) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"error": {"code": 401, "status": "UNAUTHENTICATED"}})),
                        );
                    }
                    let queued = cc
                        .queued
                        .lock()
                        .get_mut(uri.path())
                        .and_then(|q| q.pop_front());
                    let (status, v) = queued
                        .or_else(|| cc.replies.lock().get(uri.path()).cloned())
                        .unwrap_or((404, json!({"error": {"message": "not found"}})));
                    (StatusCode::from_u16(status).unwrap(), Json(v))
                },
            ),
        )
        .with_state(cc.clone());
    (serve(app).await, cc)
}

/// Google's answer once the Gemini weekly limit is spent: the 5h bucket is
/// disabled (and reads fully remaining).
fn weekly_spent_summary(claude_weekly_left: f64) -> Value {
    json!({"groups": [
        {
            "displayName": "Gemini Models",
            "description": "Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Hydrogen",
            "buckets": [
                {"bucketId": "gemini-weekly", "displayName": "Weekly Limit Remaining", "window": "weekly",
                 "resetTime": "2030-12-08T07:11:18Z", "remainingFraction": 0},
                {"bucketId": "gemini-5h", "displayName": "Five Hour Limit Remaining", "window": "5h",
                 "resetTime": "2030-12-05T19:56:20Z", "disabled": true, "remainingFraction": 1}
            ]
        },
        {
            "displayName": "Claude and GPT models",
            "buckets": [
                {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": claude_weekly_left},
                {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 1}
            ]
        }
    ]})
}

fn summary_poller(e: &Env, endpoints: &[&str]) -> AntigravityPoller {
    AntigravityPoller::new(e.config.clone(), e.data_dir())
        .with_token_renewal(
            e.db.clone(),
            e.vault.clone(),
            OutboundClient::new(Duration::from_secs(10)),
        )
        .with_quota_endpoints(endpoints.iter().map(|s| s.to_string()).collect())
}

fn bucket_keys(r: &pill_router_acp::PollResult) -> Vec<String> {
    r.buckets.iter().map(|b| b.key.to_string()).collect()
}

fn used(r: &pill_router_acp::PollResult, key: &str) -> f64 {
    r.buckets
        .iter()
        .find(|b| b.key.to_string() == key)
        .unwrap_or_else(|| panic!("no {key} in {r:?}"))
        .used_pct
}

fn set_token_project(e: &Env, project: &str) {
    let mut v = token_file(e);
    v["project_id"] = json!(project);
    std::fs::write(
        home(e).join(ANTIGRAVITY_TOKEN_FILE),
        serde_json::to_vec_pretty(&v).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn quota_summary_reports_weekly_and_five_hour_windows_without_a_probe() {
    let (base, token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    cc.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-discovered",
               "currentTier": {"id": "standard-tier"}, "paidTier": {"id": "g1-ultra-tier"}}),
    );
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));

    let p = summary_poller(&e, &[&cc_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(
        !r.passive && !r.needs_signin && !r.validation_required,
        "{r:?}"
    );
    assert_eq!(
        bucket_keys(&r),
        vec![
            "family_five_hour:claude_gpt",
            "family_five_hour:gemini",
            "family_seven_day:claude_gpt",
            "family_seven_day:gemini",
        ]
    );
    assert_eq!(used(&r, "family_seven_day:gemini"), 100.0);
    assert_eq!(used(&r, "family_five_hour:gemini"), 100.0);
    let weekly_reset: chrono::DateTime<chrono::Utc> =
        chrono::DateTime::parse_from_rfc3339("2030-12-08T07:11:18Z")
            .unwrap()
            .into();
    let five = r
        .buckets
        .iter()
        .find(|b| b.key.to_string() == "family_five_hour:gemini")
        .unwrap();
    assert_eq!(five.resets_at, Some(weekly_reset));
    assert_eq!(used(&r, "family_seven_day:claude_gpt"), 0.0);
    assert_eq!(r.plan_tier.as_deref(), Some("g1-ultra-tier"));

    // Read-only calls with the account's token and the hub headers.
    let load = cc.calls_to(LOAD_PATH);
    assert_eq!(load.len(), 1);
    assert_eq!(
        load[0].body,
        json!({"metadata": {"ideType": "ANTIGRAVITY"}})
    );
    let summary = cc.calls_to(SUMMARY_PATH);
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0].body, json!({"project": "p-discovered"}));
    for c in [&load[0], &summary[0]] {
        assert_eq!(c.headers["authorization"], "Bearer valid-at");
        assert_eq!(
            c.headers["user-agent"],
            "antigravity/hub/2.24.0 darwin/arm64"
        );
        assert_eq!(c.headers["x-client-name"], "antigravity");
        assert_eq!(c.headers["x-client-version"], "2.24.0");
    }
    assert!(
        token.posts.lock().is_empty(),
        "a valid token is not renewed"
    );

    // A known plan still runs loadCodeAssist and reports the plan it reads
    // (the poll loop ignores an unchanged plan and records a changed one).
    e.config
        .update(|c| {
            c.accounts[0].plan_tier = "standard-tier".into();
            Ok(())
        })
        .unwrap();
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(r.plan_tier.as_deref(), Some("g1-ultra-tier"), "{r:?}");
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 2);
    assert_eq!(
        cc.calls_to(SUMMARY_PATH)[1].body,
        json!({"project": "p-discovered"})
    );

    // A project in acp_token.json: loadCodeAssist still runs (alongside the
    // summary), so a plan change is picked up.
    set_token_project(&e, "p-file");
    cc.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-discovered", "paidTier": {"id": "g1-pro-tier"}}),
    );
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(r.buckets.len(), 4);
    assert_eq!(r.plan_tier.as_deref(), Some("g1-pro-tier"), "{r:?}");
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 3);
    assert_eq!(
        cc.calls_to(SUMMARY_PATH)[2].body,
        json!({"project": "p-file"})
    );

    // A configured user agent and base URL are used (without the override).
    e.config
        .update(|c| {
            c.pollers.antigravity_user_agent = Some("antigravity/hub/9.9.9 linux/x64".into());
            c.pollers.antigravity_quota_base_url = Some(format!("{cc_base}/"));
            Ok(())
        })
        .unwrap();
    let plain = AntigravityPoller::new(e.config.clone(), e.data_dir());
    let r = plain.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(r.buckets.len(), 4);
    let last = cc.calls_to(SUMMARY_PATH).pop().unwrap();
    assert_eq!(
        last.headers["user-agent"],
        "antigravity/hub/9.9.9 linux/x64"
    );
    // The client version follows the configured user agent.
    assert_eq!(last.headers["x-client-version"], "9.9.9");
    let last_load = cc.calls_to(LOAD_PATH).pop().unwrap();
    assert_eq!(last_load.headers["x-client-version"], "9.9.9");
}

#[tokio::test]
async fn quota_summary_merges_endpoints_and_survives_one_failing() {
    let (base, _token) = token_mock().await;
    let (a_base, a) = cloud_code_mock().await;
    let (b_base, b) = cloud_code_mock().await;
    let e = ag_env(&base);
    e.config
        .update(|c| {
            c.accounts[0].plan_tier = "standard-tier".into();
            Ok(())
        })
        .unwrap();
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-1");
    a.reply(SUMMARY_PATH, 200, weekly_spent_summary(0.7));
    b.reply(SUMMARY_PATH, 200, weekly_spent_summary(0.4));

    let p = summary_poller(&e, &[&a_base, &b_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!((used(&r, "family_seven_day:claude_gpt") - 60.0).abs() < 1e-9);
    assert_eq!(r.buckets.len(), 4);

    // One endpoint down: the other one's answer is used.
    b.reply(SUMMARY_PATH, 503, json!({"error": {"message": "backend"}}));
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(!r.passive);
    assert!((used(&r, "family_seven_day:claude_gpt") - 30.0).abs() < 1e-9);
}

/// `daily-cloudcode-pa`'s answer on a Google Workspace plan: a Gemini group
/// with no bucket and a third-party group billed pay-as-you-go.
fn workspace_daily_summary() -> Value {
    json!({"groups": [
        {"displayName": "Gemini Models",
         "description": "Gemini usage counts against your plan's quota, plus optional admin-managed pay-as-you-go overages.",
         "buckets": []},
        {"displayName": "Third-Party Models",
         "description": "Not included in base quota. Usage is billed pay-as-you-go."}
    ]})
}

/// `cloudcode-pa`'s answer for the same account: the Starter Quota's
/// Hydrogen-only weekly bucket, never this plan's quota.
fn starter_quota_summary() -> Value {
    json!({"groups": [
        {"displayName": "Gemini Models",
         "description": "Models within this group: Gemini 4 Hydrogen",
         "buckets": [
            {"bucketId": "gemini-weekly", "window": "weekly",
             "resetTime": "2030-12-08T07:11:18Z", "remainingFraction": 1.0}
         ]}
    ]})
}

#[tokio::test]
async fn workspace_plan_is_unmetered_and_excludes_third_party_models() {
    let (base, _token) = token_mock().await;
    let (daily_base, daily) = cloud_code_mock().await;
    let (prod_base, prod) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-ws");
    // A probe must never run for an unmetered plan: it would write here.
    let env_file = e.data_dir().join("probe-env");
    use_probe_log(
        &e,
        QUOTA_LOG,
        &["--mock-ag-env".into(), env_file.display().to_string()],
    );
    daily.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-ws",
               "currentTier": {"id": "standard-tier"},
               "paidTier": {"id": "ws-gemini-teams-premium-tier", "name": "Gemini Teams Premium"}}),
    );
    daily.reply(SUMMARY_PATH, 200, workspace_daily_summary());
    prod.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-ws",
               "paidTier": {"id": "free-tier", "name": "Antigravity Starter Quota"}}),
    );
    prod.reply(SUMMARY_PATH, 200, starter_quota_summary());

    let p = summary_poller(&e, &[&daily_base, &prod_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(
        !r.passive && !r.needs_signin && !r.validation_required,
        "{r:?}"
    );
    assert_eq!(r.plan_tier.as_deref(), Some("ws-gemini-teams-premium-tier"));
    // No Gemini bucket (unmetered, never the Starter Quota's 0% used), and
    // third-party models marked as not on the plan.
    assert_eq!(bucket_keys(&r), vec!["family_seven_day:claude_gpt"]);
    let marker = &r.buckets[0];
    assert!(!marker.eligible);
    assert_eq!(
        marker.ineligible_reason.as_deref(),
        Some(pill_router_core::quota::PLAN_NOT_INCLUDED)
    );
    assert!(!env_file.exists(), "no ACP probe for an unmetered plan");

    // The prod endpoint alone confirming the Workspace plan still never
    // brings back a Hydrogen-only group.
    prod.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-ws",
               "paidTier": {"id": "ws-gemini-teams-premium-tier"}}),
    );
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(
        bucket_keys(&r),
        vec!["family_seven_day:claude_gpt"],
        "{r:?}"
    );
    assert!(!env_file.exists());
}

#[tokio::test]
async fn paid_plan_ignores_a_free_tier_endpoint() {
    let (base, _token) = token_mock().await;
    let (a_base, a) = cloud_code_mock().await;
    let (b_base, b) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-1");
    a.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-1", "paidTier": {"id": "g1-ultra-tier"}}),
    );
    a.reply(SUMMARY_PATH, 200, weekly_spent_summary(0.5));
    b.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-1", "currentTier": {"id": "free-tier"}}),
    );
    // Fresher-looking but another plan's quota: never merged.
    b.reply(SUMMARY_PATH, 200, weekly_spent_summary(0.1));
    let p = summary_poller(&e, &[&a_base, &b_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(r.plan_tier.as_deref(), Some("g1-ultra-tier"));
    assert!(
        (used(&r, "family_seven_day:claude_gpt") - 50.0).abs() < 1e-9,
        "{r:?}"
    );
    assert_eq!(used(&r, "family_seven_day:gemini"), 100.0);
    assert!(r.buckets.iter().all(|b| b.eligible), "{r:?}");
}

/// Plan details Google already sends: read from the endpoint that named the
/// Workspace plan (never its free-tier twin) and attached to the poll; the
/// quota itself is unchanged.
#[tokio::test]
async fn workspace_plan_details_come_from_the_endpoint_naming_the_plan() {
    let (base, _token) = token_mock().await;
    let (daily_base, daily) = cloud_code_mock().await;
    let (prod_base, prod) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-ws");
    daily.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-ws",
               "isWorkspaceUser": true,
               "paidTier": {"id": "ws-gemini-teams-premium-tier",
                            "availableCredits": [{"creditType": "GOOGLE_ONE_AI", "creditAmount": "300"}],
                            "quotaAccessOverride": {"label": "Managed by your admin",
                                                    "description": "Your admin sets Gemini usage."}}}),
    );
    let mut summary = workspace_daily_summary();
    summary["modelAvailabilities"] = json!({
        "gemini-4-neon": {"state": "QUOTA_EXHAUSTED", "explanation": "Usage Limit Reached"}
    });
    summary["bankedResets"] = json!([{"displayLabel": "Weekly reset", "remainingCount": 1}]);
    daily.reply(SUMMARY_PATH, 200, summary);
    prod.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-ws",
               "paidTier": {"id": "free-tier",
                            "quotaAccessOverride": {"label": "Starter Quota"}}}),
    );
    let mut starter = starter_quota_summary();
    starter["bankedResets"] = json!([{"displayLabel": "Starter reset", "remainingCount": 9}]);
    prod.reply(SUMMARY_PATH, 200, starter);

    let p = summary_poller(&e, &[&daily_base, &prod_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(
        bucket_keys(&r),
        vec!["family_seven_day:claude_gpt"],
        "{r:?}"
    );
    let d = r.plan_details.clone().expect("plan details");
    assert_eq!(d.workspace_user, Some(true));
    assert_eq!(
        d.quota_override.and_then(|o| o.label).as_deref(),
        Some("Managed by your admin")
    );
    assert_eq!(d.credits[0].amount, Some(300.0));
    assert_eq!(
        d.model_availability["gemini-4-neon"].state.as_deref(),
        Some("QUOTA_EXHAUSTED")
    );
    assert_eq!(d.banked_resets.len(), 1);
    assert_eq!(d.banked_resets[0].label.as_deref(), Some("Weekly reset"));

    // Stored in account meta for the portal, and replaced by the next read.
    pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &account(&e), &r).unwrap();
    let stored = pill_router_acp::pollers::stored_plan_details(&e.db, "ag1").expect("stored");
    assert_eq!(stored.credits[0].amount, Some(300.0));
    let mut next = r.clone();
    next.plan_details = Some(Default::default());
    pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &account(&e), &next).unwrap();
    assert_eq!(
        pill_router_acp::pollers::stored_plan_details(&e.db, "ag1"),
        None
    );
}

/// An Ultra plan's quota is exactly what it was; answers without the new
/// fields give empty plan details.
#[tokio::test]
async fn ultra_quota_is_unchanged_by_plan_details() {
    let (base, _token) = token_mock().await;
    let (a_base, a) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-1");
    a.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-1", "paidTier": {"id": "g1-ultra-tier"}}),
    );
    a.reply(SUMMARY_PATH, 200, weekly_spent_summary(0.5));
    let p = summary_poller(&e, &[&a_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(r.plan_tier.as_deref(), Some("g1-ultra-tier"));
    assert_eq!(r.buckets.len(), 4, "{r:?}");
    assert_eq!(used(&r, "family_seven_day:gemini"), 100.0);
    assert!((used(&r, "family_seven_day:claude_gpt") - 50.0).abs() < 1e-9);
    assert!(r.plan_details.expect("read").is_empty());
}

const USER_QUOTA_PATH: &str = "/v1internal:retrieveUserQuota";

fn is_gemini_scope(b: &pill_router_core::quota::QuotaBucket) -> bool {
    matches!(b.key.scope.as_deref(), Some("gemini" | "gemini_argon"))
}

/// A `retrieveUserQuota` answer: per-model Gemini windows (resets 3 hours
/// and 5 days away) and a third-party model that must stay off a Workspace
/// plan.
fn workspace_user_quota() -> Value {
    let soon = (chrono::Utc::now() + chrono::Duration::hours(3)).to_rfc3339();
    let later = (chrono::Utc::now() + chrono::Duration::days(5)).to_rfc3339();
    json!({"buckets": [
        {"modelId": "gemini-4-neon-high", "remainingFraction": 0.25, "remainingAmount": "250",
         "resetTime": soon, "tokenType": "REQUESTS"},
        {"modelId": "gemini-4-hydrogen", "remainingFraction": 0.9, "resetTime": soon,
         "tokenType": "REQUESTS"},
        {"modelId": "gemini-4-carbon", "remainingFraction": 0.6, "resetTime": later,
         "tokenType": "WTUS"},
        {"modelId": "claude-opus-5-5", "remainingFraction": 1.0, "resetTime": later}
    ]})
}

fn workspace_endpoints() -> (Value, Value) {
    (
        json!({"cloudaicompanionProject": "p-ws",
               "paidTier": {"id": "ws-gemini-teams-premium-tier"}}),
        json!({"cloudaicompanionProject": "p-ws",
               "paidTier": {"id": "free-tier"}}),
    )
}

/// Turned off, a Workspace plan's per-model quota is never asked for.
#[tokio::test]
async fn workspace_user_quota_can_be_turned_off() {
    let (base, _token) = token_mock().await;
    let (daily_base, daily) = cloud_code_mock().await;
    let (prod_base, prod) = cloud_code_mock().await;
    let e = ag_env(&base);
    e.config
        .update(|c| {
            c.pollers.antigravity_workspace_user_quota = false;
            Ok(())
        })
        .unwrap();
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-ws");
    let (ws, free) = workspace_endpoints();
    daily.reply(LOAD_PATH, 200, ws);
    daily.reply(SUMMARY_PATH, 200, workspace_daily_summary());
    daily.reply(USER_QUOTA_PATH, 200, workspace_user_quota());
    prod.reply(LOAD_PATH, 200, free);
    prod.reply(SUMMARY_PATH, 200, starter_quota_summary());
    let p = summary_poller(&e, &[&daily_base, &prod_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(
        bucket_keys(&r),
        vec!["family_seven_day:claude_gpt"],
        "{r:?}"
    );
    assert!(daily.calls_to(USER_QUOTA_PATH).is_empty());
    assert!(prod.calls_to(USER_QUOTA_PATH).is_empty());
}

/// On by default: asked only of the endpoint that named the Workspace plan,
/// its Gemini windows become real usage and resets, and third-party models
/// stay off the plan.
#[tokio::test]
async fn workspace_user_quota_gives_real_gemini_windows_by_default() {
    let (base, _token) = token_mock().await;
    let (daily_base, daily) = cloud_code_mock().await;
    let (prod_base, prod) = cloud_code_mock().await;
    let e = ag_env(&base);
    assert!(e.config.current().pollers.antigravity_workspace_user_quota);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-ws");
    let env_file = e.data_dir().join("probe-env");
    use_probe_log(
        &e,
        QUOTA_LOG,
        &["--mock-ag-env".into(), env_file.display().to_string()],
    );
    let (ws, free) = workspace_endpoints();
    daily.reply(LOAD_PATH, 200, ws);
    daily.reply(SUMMARY_PATH, 200, workspace_daily_summary());
    daily.reply(USER_QUOTA_PATH, 200, workspace_user_quota());
    prod.reply(LOAD_PATH, 200, free);
    prod.reply(SUMMARY_PATH, 200, starter_quota_summary());
    // The free-tier twin's per-model quota is never this plan's.
    prod.reply(
        USER_QUOTA_PATH,
        200,
        json!({"buckets": [{"modelId": "gemini-4-hydrogen", "remainingFraction": 1.0}]}),
    );
    let p = summary_poller(&e, &[&daily_base, &prod_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    // One window per family, whatever its reset's distance.
    assert_eq!(
        bucket_keys(&r),
        vec![
            "family_five_hour:gemini",
            "family_five_hour:gemini_argon",
            "family_seven_day:claude_gpt",
        ],
        "{r:?}"
    );
    // Real usage per window (flagship Neon on its own, next to Gemini; the
    // most-used Gemini model, Carbon, with its reset).
    assert!((used(&r, "family_five_hour:gemini_argon") - 75.0).abs() < 1e-9);
    assert!((used(&r, "family_five_hour:gemini") - 40.0).abs() < 1e-9);
    let gemini_resets = r
        .buckets
        .iter()
        .filter(|b| is_gemini_scope(b))
        .all(|b| b.resets_at.is_some() && b.eligible);
    assert!(gemini_resets, "{r:?}");
    let marker = r
        .buckets
        .iter()
        .find(|b| b.key.scope.as_deref() == Some("claude_gpt"))
        .unwrap();
    assert_eq!(
        marker.ineligible_reason.as_deref(),
        Some(pill_router_core::quota::PLAN_NOT_INCLUDED)
    );
    let calls = daily.calls_to(USER_QUOTA_PATH);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].body, json!({"project": "p-ws"}));
    assert!(
        prod.calls_to(USER_QUOTA_PATH).is_empty(),
        "never the free-tier twin"
    );
    assert!(!env_file.exists(), "no ACP probe");

    // No Gemini model in the answer, or a failing call: still unmetered.
    daily.reply(USER_QUOTA_PATH, 200, json!({"buckets": []}));
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(
        bucket_keys(&r),
        vec!["family_seven_day:claude_gpt"],
        "{r:?}"
    );
    // Nothing stored yet: a failing call leaves it unmetered too (see
    // `a_failed_per_model_read_keeps_the_known_windows`).
    daily.reply(
        USER_QUOTA_PATH,
        503,
        json!({"error": {"message": "backend"}}),
    );
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(
        bucket_keys(&r),
        vec!["family_seven_day:claude_gpt"],
        "{r:?}"
    );
    assert!(!r.needs_signin && !r.passive, "{r:?}");
}

/// A Workspace account whose per-model quota was read and stored.
async fn workspace_with_stored_windows() -> (
    Env,
    AntigravityPoller,
    CloudCode,
    CloudCode,
    pill_router_acp::PollResult,
) {
    let (base, _token) = token_mock().await;
    let (daily_base, daily) = cloud_code_mock().await;
    let (prod_base, prod) = cloud_code_mock().await;
    let e = ag_env(&base);
    e.config
        .update(|c| {
            c.accounts[0].plan_tier = "ws-gemini-teams-premium-tier".into();
            Ok(())
        })
        .unwrap();
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-ws");
    let (ws, free) = workspace_endpoints();
    daily.reply(LOAD_PATH, 200, ws);
    daily.reply(SUMMARY_PATH, 200, workspace_daily_summary());
    daily.reply(USER_QUOTA_PATH, 200, workspace_user_quota());
    prod.reply(LOAD_PATH, 200, free);
    prod.reply(SUMMARY_PATH, 200, starter_quota_summary());
    let p = summary_poller(&e, &[&daily_base, &prod_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(has_gemini_windows(&r), "{r:?}");
    pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &account(&e), &r).unwrap();
    (e, p, daily, prod, r)
}

fn has_gemini_windows(r: &pill_router_acp::PollResult) -> bool {
    r.buckets.iter().any(is_gemini_scope)
}

/// The Gemini windows of `r` (key, used, reset to the second).
fn gemini_windows(r: &pill_router_acp::PollResult) -> Vec<(String, f64, Option<i64>)> {
    r.buckets
        .iter()
        .filter(|b| is_gemini_scope(b))
        .map(|b| {
            (
                b.key.to_string(),
                b.used_pct,
                b.resets_at.map(|t| t.timestamp()),
            )
        })
        .collect()
}

/// A per-model read that fails (an outage, a refused token, a refusal)
/// keeps the windows already known until they reset while at least one
/// shows any use or is blocked by `VALIDATION_REQUIRED`; only an answer
/// reporting no Gemini model clears them.
#[tokio::test]
async fn a_failed_per_model_read_keeps_the_known_windows() {
    let (e, p, daily, _prod, first) = workspace_with_stored_windows().await;
    let known = gemini_windows(&first);
    assert_eq!(known.len(), 2, "{first:?}");
    for (status, body) in [
        (503, json!({"error": {"message": "backend"}})),
        (
            401,
            json!({"error": {"code": 401, "message": "token refused"}}),
        ),
        (
            403,
            json!({"error": {"code": 403, "message": "project p-ws is not allowed"}}),
        ),
    ] {
        daily.reply(USER_QUOTA_PATH, status, body);
        let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
        assert_eq!(gemini_windows(&r), known, "HTTP {status}: {r:?}");
        assert!(!r.needs_signin && !r.passive, "HTTP {status}: {r:?}");
        let marker = r
            .buckets
            .iter()
            .find(|b| b.key.scope.as_deref() == Some("claude_gpt"))
            .expect("the plan exclusion stays");
        assert_eq!(
            marker.ineligible_reason.as_deref(),
            Some(pill_router_core::quota::PLAN_NOT_INCLUDED)
        );
        pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &account(&e), &r).unwrap();
    }
    // Google answering with no Gemini model: the plan is unmetered again.
    daily.reply(USER_QUOTA_PATH, 200, json!({"buckets": []}));
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(
        bucket_keys(&r),
        vec!["family_seven_day:claude_gpt"],
        "{r:?}"
    );
}

/// Every Cloud Code call down: the poll fails over to the ACP probe (a total
/// outage never reads as a successful poll), but on a Workspace plan the
/// probe's Gemini reading is never the plan's quota. The stored per-model
/// windows (and the plan exclusion) stay.
#[tokio::test]
async fn a_workspace_outage_keeps_stored_windows_never_the_probes() {
    let (e, p, daily, prod, first) = workspace_with_stored_windows().await;
    let known = gemini_windows(&first);
    // The probe reports Gemini at 50% used, and leaves a mark when it runs.
    let env_file = e.data_dir().join("probe-env");
    use_probe_log(
        &e,
        QUOTA_LOG,
        &["--mock-ag-env".into(), env_file.display().to_string()],
    );
    let down = json!({"error": {"message": "backend"}});
    for cc in [&daily, &prod] {
        cc.reply(LOAD_PATH, 503, down.clone());
        cc.reply(SUMMARY_PATH, 503, down.clone());
        cc.reply(USER_QUOTA_PATH, 503, down.clone());
    }
    let asked_before = daily.calls_to(USER_QUOTA_PATH).len();
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(env_file.exists(), "the ACP probe ran: {r:?}");
    assert_eq!(gemini_windows(&r), known, "{r:?}");
    assert!(r.buckets.iter().all(|b| b.used_pct != 50.0), "{r:?}");
    assert!(
        r.buckets
            .iter()
            .any(|b| b.key.scope.as_deref() == Some("claude_gpt")
                && b.ineligible_reason.as_deref()
                    == Some(pill_router_core::quota::PLAN_NOT_INCLUDED)),
        "{r:?}"
    );
    assert_eq!(
        daily.calls_to(USER_QUOTA_PATH).len(),
        asked_before,
        "nothing confirmed the plan, so no per-model read"
    );
}

/// From Google's answer to a lifted lock: a Workspace summary with Gemini 5h
/// and weekly buckets (untouched, so without a reset) next to the third-party
/// group the plan excludes, read by the poller, lifts the seat's quota lock
/// 5 hours after its rejection.
#[tokio::test]
async fn a_workspace_summary_with_gemini_headroom_lifts_a_quota_lock_after_five_hours() {
    use pill_router_acp::pollers::apply_poll_result_at;
    use pill_router_core::quota::is_plan_not_included;
    use pill_router_core::routing::LockKind;
    let (base, _token) = token_mock().await;
    let (daily_base, daily) = cloud_code_mock().await;
    let (prod_base, prod) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-ws");
    let (ws, free) = workspace_endpoints();
    let mut summary = workspace_daily_summary();
    summary["groups"][0]["buckets"] = json!([
        {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 1},
        {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 1}
    ]);
    daily.reply(LOAD_PATH, 200, ws);
    daily.reply(SUMMARY_PATH, 200, summary);
    prod.reply(LOAD_PATH, 200, free);
    prod.reply(SUMMARY_PATH, 200, starter_quota_summary());

    let rejected_at = e.pool.now();
    e.pool.locks().observe_rejection(
        "acct:ag1",
        LockKind::Hard,
        rejected_at,
        rejected_at + chrono::Duration::days(7),
        "grant:quota_exhausted",
    );
    let p = summary_poller(&e, &[&daily_base, &prod_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(
        bucket_keys(&r),
        vec![
            "family_five_hour:gemini",
            "family_seven_day:claude_gpt",
            "family_seven_day:gemini",
        ],
        "{r:?}"
    );
    for i in [0, 2] {
        assert_eq!(r.buckets[i].used_pct, 0.0, "{r:?}");
        assert_eq!(r.buckets[i].resets_at, None, "{r:?}");
    }
    assert!(is_plan_not_included(&r.buckets[1]), "{r:?}");
    assert!(r.carried.is_empty(), "{r:?}");

    let wait = chrono::Duration::hours(5);
    let early = rejected_at + wait - chrono::Duration::milliseconds(1);
    apply_poll_result_at(&e.pool, &e.db, &account(&e), &r, Some(early)).unwrap();
    assert!(e.pool.locks().get("acct:ag1", e.pool.now()).is_some());
    apply_poll_result_at(&e.pool, &e.db, &account(&e), &r, Some(rejected_at + wait)).unwrap();
    assert!(e.pool.locks().get("acct:ag1", e.pool.now()).is_none());
}

/// A stored flagship window whose `gemini` sibling has reset comes back as
/// `gemini` while Cloud Code is down. It is still a stored window, not one
/// this poll read, so it never lifts a quota lock.
#[tokio::test]
async fn a_workspace_outage_marks_a_renamed_stored_window_as_carried() {
    use pill_router_acp::pollers::{PLAN_EXCLUDED_HEAL_WAIT_SECS, apply_poll_result_at};
    use pill_router_core::quota::{QuotaBucket, plan_not_included_marker};
    use pill_router_core::routing::LockKind;
    let (e, p, daily, prod, _) = workspace_with_stored_windows().await;
    e.db.save_buckets(
        "ag1",
        &[
            QuotaBucket::new(
                "family_five_hour:gemini_argon".parse().unwrap(),
                40.0,
                Some(chrono::Utc::now() + chrono::Duration::days(2)),
            ),
            plan_not_included_marker("claude_gpt"),
        ],
        chrono::Utc::now(),
    )
    .unwrap();
    // The probe reads Gemini too; on a Workspace plan it never counts.
    use_probe_log(&e, QUOTA_LOG, &[]);
    let down = json!({"error": {"message": "backend"}});
    for cc in [&daily, &prod] {
        cc.reply(LOAD_PATH, 503, down.clone());
        cc.reply(SUMMARY_PATH, 503, down.clone());
        cc.reply(USER_QUOTA_PATH, 503, down.clone());
    }
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(
        bucket_keys(&r),
        vec!["family_five_hour:gemini", "family_seven_day:claude_gpt"],
        "{r:?}"
    );
    assert!((used(&r, "family_five_hour:gemini") - 40.0).abs() < 1e-9);
    assert!(
        r.carried.contains(&"family_five_hour:gemini".to_string()),
        "{r:?}"
    );
    let rejected_at = e.pool.now();
    e.pool.locks().observe_rejection(
        "acct:ag1",
        LockKind::Hard,
        rejected_at,
        rejected_at + chrono::Duration::days(7),
        "grant:quota_exhausted",
    );
    let after = Some(rejected_at + chrono::Duration::seconds(PLAN_EXCLUDED_HEAL_WAIT_SECS + 60));
    apply_poll_result_at(&e.pool, &e.db, &account(&e), &r, after).unwrap();
    assert!(e.pool.locks().get("acct:ag1", e.pool.now()).is_some());
}

/// A weekly Gemini window an older router stored for a Workspace account
/// (the free-tier Starter Quota at 0%) never comes back when the per-model
/// read fails: the poll stays unmetered.
#[tokio::test]
async fn a_failed_per_model_read_never_brings_back_a_stored_starter_quota() {
    use pill_router_core::quota::QuotaBucket;
    let (base, _token) = token_mock().await;
    let (daily_base, daily) = cloud_code_mock().await;
    let (prod_base, prod) = cloud_code_mock().await;
    let e = ag_env(&base);
    e.config
        .update(|c| {
            c.accounts[0].plan_tier = "ws-gemini-teams-premium-tier".into();
            Ok(())
        })
        .unwrap();
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-ws");
    let week = chrono::Utc::now() + chrono::Duration::days(7);
    e.db.save_buckets(
        "ag1",
        &[QuotaBucket::new(
            "family_seven_day:gemini".parse().unwrap(),
            0.0,
            Some(week),
        )],
        chrono::Utc::now(),
    )
    .unwrap();
    let (ws, free) = workspace_endpoints();
    daily.reply(LOAD_PATH, 200, ws);
    daily.reply(SUMMARY_PATH, 200, workspace_daily_summary());
    daily.reply(
        USER_QUOTA_PATH,
        503,
        json!({"error": {"message": "backend"}}),
    );
    prod.reply(LOAD_PATH, 200, free);
    prod.reply(SUMMARY_PATH, 200, starter_quota_summary());
    let p = summary_poller(&e, &[&daily_base, &prod_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(daily.calls_to(USER_QUOTA_PATH).len(), 1);
    assert_eq!(
        bucket_keys(&r),
        vec!["family_seven_day:claude_gpt"],
        "only the plan exclusion: {r:?}"
    );
    assert!(!has_gemini_windows(&r), "{r:?}");
}

/// An untouched flagship window stored next to a `gemini` window that has
/// since reset never stands alone when the per-model read fails: no stored
/// window is spent, so the poll stays unmetered and Carbon stays routable
/// (a lone `gemini_argon` would read as plain Gemini missing).
#[tokio::test]
async fn a_failed_per_model_read_never_leaves_an_untouched_flagship_window_alone() {
    use pill_router_acp::pollers::apply_poll_result;
    use pill_router_core::quota::{QuotaBucket, plan_not_included_marker};
    let (base, _token) = token_mock().await;
    let (daily_base, daily) = cloud_code_mock().await;
    let (prod_base, prod) = cloud_code_mock().await;
    let e = ag_env(&base);
    e.config
        .update(|c| {
            c.accounts[0].plan_tier = "ws-gemini-teams-premium-tier".into();
            Ok(())
        })
        .unwrap();
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-ws");
    let week = chrono::Utc::now() + chrono::Duration::days(7);
    e.db.save_buckets(
        "ag1",
        &[
            QuotaBucket::new(
                "family_five_hour:gemini_argon".parse().unwrap(),
                0.0,
                Some(week),
            ),
            plan_not_included_marker("claude_gpt"),
        ],
        chrono::Utc::now(),
    )
    .unwrap();
    let (ws, free) = workspace_endpoints();
    daily.reply(LOAD_PATH, 200, ws);
    daily.reply(SUMMARY_PATH, 200, workspace_daily_summary());
    daily.reply(
        USER_QUOTA_PATH,
        503,
        json!({"error": {"message": "backend"}}),
    );
    prod.reply(LOAD_PATH, 200, free);
    prod.reply(SUMMARY_PATH, 200, starter_quota_summary());
    let p = summary_poller(&e, &[&daily_base, &prod_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(daily.calls_to(USER_QUOTA_PATH).len(), 1);
    assert_eq!(
        bucket_keys(&r),
        vec!["family_seven_day:claude_gpt"],
        "only the plan exclusion: {r:?}"
    );
    assert!(!has_gemini_windows(&r), "{r:?}");
    apply_poll_result(&e.pool, &e.db, &account(&e), &r).unwrap();
    let q = e.pool.quotas().get("ag1").expect("quota applied");
    let now = chrono::Utc::now();
    let el = q.eligibility("gemini-4-carbon", now);
    assert!(el.eligible, "{el:?}");
}

/// Prod confirming the Workspace plan while its per-model answer is the
/// Starter Quota (Hydrogen only), unspent or spent: no Gemini window.
#[tokio::test]
async fn a_hydrogen_only_per_model_answer_gives_no_gemini_window() {
    let (base, _token) = token_mock().await;
    let (daily_base, daily) = cloud_code_mock().await;
    let (prod_base, prod) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-ws");
    let (ws, _) = workspace_endpoints();
    daily.reply(LOAD_PATH, 200, ws.clone());
    daily.reply(SUMMARY_PATH, 200, workspace_daily_summary());
    daily.reply(USER_QUOTA_PATH, 200, json!({"buckets": []}));
    prod.reply(LOAD_PATH, 200, ws);
    prod.reply(SUMMARY_PATH, 200, starter_quota_summary());
    let p = summary_poller(&e, &[&daily_base, &prod_base]);
    let week = (chrono::Utc::now() + chrono::Duration::days(7)).to_rfc3339();
    for (what, hydrogen) in [
        (
            "unspent",
            json!({"modelId": "gemini-4-hydrogen", "remainingFraction": 1.0,
                   "resetTime": week, "tokenType": "REQUESTS"}),
        ),
        (
            "spent",
            json!({"modelId": "gemini-4-hydrogen", "resetTime": week,
                   "tokenType": "REQUESTS"}),
        ),
    ] {
        prod.reply(
            USER_QUOTA_PATH,
            200,
            json!({"buckets": [
                hydrogen,
                {"modelId": "claude-opus-5-5", "remainingFraction": 1.0, "resetTime": week}
            ]}),
        );
        let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
        assert_eq!(
            bucket_keys(&r),
            vec!["family_seven_day:claude_gpt"],
            "{what}: {r:?}"
        );
        assert_eq!(r.plan_tier.as_deref(), Some("ws-gemini-teams-premium-tier"));
    }
    assert_eq!(prod.calls_to(USER_QUOTA_PATH).len(), 2, "prod was asked");
}

/// A Workspace plan's summary that omits the Gemini group: the ACP probe
/// fills the other families and the model list, never Gemini.
#[tokio::test]
async fn a_workspace_summary_without_gemini_never_takes_the_probes_gemini() {
    let (base, _token) = token_mock().await;
    let (daily_base, daily) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-ws");
    let env_file = e.data_dir().join("probe-env");
    use_probe_log(
        &e,
        QUOTA_LOG,
        &["--mock-ag-env".into(), env_file.display().to_string()],
    );
    let (ws, _) = workspace_endpoints();
    daily.reply(LOAD_PATH, 200, ws);
    daily.reply(
        SUMMARY_PATH,
        200,
        json!({"groups": [
            {"displayName": "Claude and GPT models",
             "buckets": [{"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.5}]}
        ]}),
    );
    daily.reply(USER_QUOTA_PATH, 200, json!({"buckets": []}));
    let p = summary_poller(&e, &[&daily_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(env_file.exists(), "the ACP probe ran: {r:?}");
    assert!(!has_gemini_windows(&r), "{r:?}");
    assert!((used(&r, "family_seven_day:claude_gpt") - 50.0).abs() < 1e-9);
}

/// The summary down but `loadCodeAssist` and the per-model quota answering:
/// real windows, still with third-party models off the plan, and no probe.
#[tokio::test]
async fn per_model_quota_alone_still_excludes_third_party_models() {
    let (e, p, daily, prod, _) = workspace_with_stored_windows().await;
    let env_file = e.data_dir().join("probe-env");
    use_probe_log(
        &e,
        QUOTA_LOG,
        &["--mock-ag-env".into(), env_file.display().to_string()],
    );
    let down = json!({"error": {"message": "backend"}});
    daily.reply(SUMMARY_PATH, 503, down.clone());
    prod.reply(SUMMARY_PATH, 503, down);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(
        bucket_keys(&r),
        vec![
            "family_five_hour:gemini",
            "family_five_hour:gemini_argon",
            "family_seven_day:claude_gpt",
        ],
        "{r:?}"
    );
    assert_eq!(
        r.buckets[2].ineligible_reason.as_deref(),
        Some(pill_router_core::quota::PLAN_NOT_INCLUDED)
    );
    assert!(!env_file.exists(), "no ACP probe");
}

/// An account Google wants verified is never asked for per-model quota.
#[tokio::test]
async fn validation_required_skips_the_per_model_read() {
    let (base, _token) = token_mock().await;
    let (daily_base, daily) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-ws");
    let (ws, _) = workspace_endpoints();
    daily.reply(LOAD_PATH, 200, ws);
    daily.reply(
        SUMMARY_PATH,
        403,
        json!({"error": {"code": 403, "status": "PERMISSION_DENIED",
            "message": "VALIDATION_REQUIRED: verify your account"}}),
    );
    daily.reply(USER_QUOTA_PATH, 200, workspace_user_quota());
    let p = summary_poller(&e, &[&daily_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(r.validation_required, "{r:?}");
    assert!(daily.calls_to(USER_QUOTA_PATH).is_empty());
}

/// Each endpoint confirming the Workspace plan is asked with the project
/// its own `loadCodeAssist` named.
#[tokio::test]
async fn each_endpoint_is_asked_with_its_own_project() {
    let (base, _token) = token_mock().await;
    let (daily_base, daily) = cloud_code_mock().await;
    let (prod_base, prod) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-ws");
    for (cc, project) in [(&daily, "p-daily"), (&prod, "p-prod")] {
        cc.reply(
            LOAD_PATH,
            200,
            json!({"cloudaicompanionProject": project,
                   "paidTier": {"id": "ws-gemini-teams-premium-tier"}}),
        );
        cc.reply(SUMMARY_PATH, 200, workspace_daily_summary());
        cc.reply(USER_QUOTA_PATH, 200, workspace_user_quota());
    }
    let p = summary_poller(&e, &[&daily_base, &prod_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(has_gemini_windows(&r), "{r:?}");
    assert_eq!(
        daily.calls_to(USER_QUOTA_PATH)[0].body,
        json!({"project": "p-daily"})
    );
    assert_eq!(
        prod.calls_to(USER_QUOTA_PATH)[0].body,
        json!({"project": "p-prod"})
    );
}

/// Ultra never asks for per-model quota, even with the switch on: its
/// summary already reports its windows.
#[tokio::test]
async fn ultra_never_asks_for_per_model_quota() {
    let (base, _token) = token_mock().await;
    let (a_base, a) = cloud_code_mock().await;
    let e = ag_env(&base);
    e.config
        .update(|c| {
            c.pollers.antigravity_workspace_user_quota = true;
            Ok(())
        })
        .unwrap();
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-1");
    a.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-1", "paidTier": {"id": "g1-ultra-tier"}}),
    );
    a.reply(SUMMARY_PATH, 200, weekly_spent_summary(0.5));
    a.reply(USER_QUOTA_PATH, 200, workspace_user_quota());
    let p = summary_poller(&e, &[&a_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(r.buckets.len(), 4, "{r:?}");
    assert_eq!(used(&r, "family_seven_day:gemini"), 100.0);
    assert!(a.calls_to(USER_QUOTA_PATH).is_empty());
}

#[tokio::test]
async fn quota_summary_unauthorized_renews_once_and_retries() {
    let (base, token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    e.config
        .update(|c| {
            c.accounts[0].plan_tier = "standard-tier".into();
            Ok(())
        })
        .unwrap();
    // Not expiring, so only the 401 makes pill-router renew it.
    store(&e, "stale-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "stale-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-1");
    cc.rejected.lock().push("stale-at".into());
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));

    let p = summary_poller(&e, &[&cc_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(!r.needs_signin && r.buckets.len() == 4, "{r:?}");
    let posts = token.posts.lock().clone();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_refresh_form(&posts[0].1, "rt-1", "issuer-id", "issuer-secret");
    let calls = cc.calls_to(SUMMARY_PATH);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].headers["authorization"], "Bearer stale-at");
    assert_eq!(calls[1].headers["authorization"], "Bearer fresh-at");
    assert_eq!(vault(&e).access_token.expose(), "fresh-at");

    // A token that stays refused is renewed once per poll, then the ACP
    // probe decides, started with the renewed token (not the refused one).
    let env_file = e.data_dir().join("probe-env");
    use_probe_log(
        &e,
        "",
        &["--mock-ag-env".into(), env_file.display().to_string()],
    );
    cc.rejected.lock().push("fresh-at".into());
    *token.reply.lock() = (
        200,
        json!({"access_token": "fresh-at-2", "expires_in": 3599}),
    );
    cc.rejected.lock().push("fresh-at-2".into());
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(r.passive && !r.needs_signin, "{r:?}");
    assert_eq!(token.posts.lock().len(), 2);
    assert_eq!(probe_env(&env_file, "TOKEN"), "fresh-at-2");
    let summary_calls = cc.calls_to(SUMMARY_PATH).len();
    assert_eq!(summary_calls, 4);

    // The summary then pauses for that token: later polls go straight to the
    // probe and spend no more refresh grants.
    std::fs::remove_file(&env_file).unwrap();
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(r.passive && !r.needs_signin, "{r:?}");
    assert_eq!(cc.calls_to(SUMMARY_PATH).len(), summary_calls);
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 4);
    assert_eq!(token.posts.lock().len(), 2);
    assert_eq!(probe_env(&env_file, "TOKEN"), "fresh-at-2");

    // A new token (a sign-in) ends the pause.
    store(&e, "signed-in-at", "rt-2", expiring_in(3600));
    write_token_file(&e, &base, "signed-in-at", "rt-2", expiring_in(3600));
    set_token_project(&e, "p-1");
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(!r.passive && r.buckets.len() == 4, "{r:?}");
    assert_eq!(cc.calls_to(SUMMARY_PATH).len(), summary_calls + 1);

    // A revoked grant is a sign-in.
    cc.rejected.lock().push("signed-in-at".into());
    *token.reply.lock() = (400, json!({"error": "invalid_grant"}));
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(r.needs_signin, "{r:?}");
    assert!(
        rejected_marker(&e, "ag1")
            .unwrap()
            .contains("invalid_grant")
    );
}

#[tokio::test]
async fn quota_summary_validation_required_flags_the_account() {
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    let blocked = json!({"error": {"code": 403, "status": "PERMISSION_DENIED",
        "message": "VALIDATION_REQUIRED: verify your account"}});
    cc.reply(LOAD_PATH, 403, blocked.clone());
    cc.reply(SUMMARY_PATH, 403, blocked);
    let p = summary_poller(&e, &[&cc_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(
        r.validation_required && r.passive && !r.needs_signin,
        "{r:?}"
    );
}

#[tokio::test]
async fn quota_summary_failures_fall_back_to_the_acp_probe() {
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    use_probe_log(&e, QUOTA_LOG, &[]);
    let probe_keys = vec!["family_five_hour:gemini".to_string()];

    // A server error, an empty summary and an unreachable endpoint all fall back.
    cc.reply(SUMMARY_PATH, 500, json!({"error": {"message": "boom"}}));
    let p = summary_poller(&e, &[&cc_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(bucket_keys(&r), probe_keys, "{r:?}");

    cc.reply(SUMMARY_PATH, 200, json!({"groups": []}));
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(bucket_keys(&r), probe_keys, "{r:?}");

    let down = summary_poller(&e, &[common::CLOSED_PORT_URL]);
    let r = down.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(bucket_keys(&r), probe_keys, "{r:?}");
}

/// One `KEY=value` line of a `--mock-ag-env` file.
fn probe_env(file: &std::path::Path, key: &str) -> String {
    let text = std::fs::read_to_string(file).unwrap();
    text.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("no {key} in {text}"))
        .to_string()
}

/// A probe log reporting `gemini-4-neon` (the `gemini_argon` family) half used.
const ARGON_LOG: &str = "CCPA fetchAvailableModels raw response: {\"models\": {\"gemini-4-neon\": {\"quotaInfo\": {\"remainingFraction\": 0.5}}}}\n";

#[tokio::test]
async fn load_code_assist_runs_alongside_the_summary_on_every_poll() {
    let (base, _token) = token_mock().await;
    let (a_base, a) = cloud_code_mock().await;
    let (b_base, b) = cloud_code_mock().await;
    let e = ag_env(&base);
    e.config
        .update(|c| {
            c.accounts[0].plan_tier = "g1-ultra-tier".into();
            Ok(())
        })
        .unwrap();
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-1");
    for cc in [&a, &b] {
        cc.reply(
            LOAD_PATH,
            200,
            json!({"cloudaicompanionProject": "p-1", "paidTier": {"id": "g1-ultra-tier"}}),
        );
        cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
        *cc.delay.lock() = std::time::Duration::from_millis(1000);
    }
    let p = summary_poller(&e, &[&a_base, &b_base]);
    let started = std::time::Instant::now();
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    let took = started.elapsed();
    assert_eq!(r.buckets.len(), 4, "{r:?}");
    assert_eq!(r.plan_tier.as_deref(), Some("g1-ultra-tier"));
    for cc in [&a, &b] {
        assert_eq!(cc.calls_to(LOAD_PATH).len(), 1);
        assert_eq!(cc.calls_to(SUMMARY_PATH).len(), 1);
    }
    // Four 1 s calls in about one round trip, not four.
    assert!(
        took < std::time::Duration::from_millis(2500),
        "calls ran one after another: {took:?}"
    );

    // loadCodeAssist asking for validation flags the account even when the
    // summary itself answers.
    let blocked = json!({"error": {"code": 403, "status": "PERMISSION_DENIED",
        "message": "VALIDATION_REQUIRED: verify your account"}});
    for cc in [&a, &b] {
        *cc.delay.lock() = std::time::Duration::ZERO;
        cc.reply(LOAD_PATH, 403, blocked.clone());
    }
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(r.validation_required && !r.passive, "{r:?}");
    assert_eq!(r.buckets.len(), 4);
}

#[tokio::test]
async fn summary_without_gemini_buckets_is_filled_from_the_probe() {
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-1");
    use_probe_log(&e, ARGON_LOG, &[]);
    // Google hid the "Gemini Models" group (e.g. the hub version is too old).
    cc.reply(
        SUMMARY_PATH,
        200,
        json!({"groups": [{"displayName": "Claude and GPT models", "buckets": [
            {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.8},
            {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 1}
        ]}]}),
    );
    let p = summary_poller(&e, &[&cc_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(
        bucket_keys(&r),
        vec![
            "family_five_hour:claude_gpt",
            "family_five_hour:gemini",
            "family_seven_day:claude_gpt",
        ],
        "{r:?}"
    );
    // The probe's gemini_argon window counts as gemini (the summary layout).
    assert_eq!(used(&r, "family_five_hour:gemini"), 50.0);
    assert!((used(&r, "family_seven_day:claude_gpt") - 20.0).abs() < 1e-9);
    assert!(!r.passive);
}

#[tokio::test]
async fn acp_fallback_keeps_stored_weekly_windows_and_the_gemini_family() {
    use pill_router_core::quota::QuotaBucket;
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    use_probe_log(&e, ARGON_LOG, &[]);
    let soon = chrono::Utc::now() + chrono::Duration::days(2);
    let past = chrono::Utc::now() - chrono::Duration::hours(1);
    let b = |k: &str, used: f64, at| QuotaBucket::new(k.parse().unwrap(), used, at);
    let read_at = chrono::Utc::now() - chrono::Duration::hours(3);
    // What the last summary poll stored: Gemini's weekly limit is spent.
    e.db.save_buckets(
        "ag1",
        &[
            b("family_five_hour:gemini", 100.0, Some(soon)),
            b("family_seven_day:gemini", 100.0, Some(soon)),
            b("family_seven_day:claude_gpt", 30.0, Some(past)),
        ],
        read_at,
    )
    .unwrap();
    cc.reply(SUMMARY_PATH, 500, json!({"error": {"message": "boom"}}));
    let p = summary_poller(&e, &[&cc_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(
        bucket_keys(&r),
        vec!["family_five_hour:gemini", "family_seven_day:gemini"],
        "{r:?}"
    );
    assert_eq!(used(&r, "family_five_hour:gemini"), 50.0);
    assert_eq!(used(&r, "family_seven_day:gemini"), 100.0);
    let week = r
        .buckets
        .iter()
        .find(|b| b.key.to_string() == "family_seven_day:gemini")
        .unwrap();
    let kept = week.resets_at.expect("the stored weekly reset is kept");
    assert!((kept - soon).num_seconds().abs() <= 1, "{kept} vs {soon}");
    // Stored again, the kept week still says when it was read; the window
    // the probe read is new.
    let applied = e.pool.now();
    pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &account(&e), &r).unwrap();
    let stored = |k: &str| {
        let all = e.db.load_buckets("ag1").unwrap();
        let b = all.into_iter().find(|b| b.key.to_string() == k).unwrap();
        b.stored_at.unwrap()
    };
    assert_eq!(stored("family_seven_day:gemini"), read_at);
    assert!(stored("family_five_hour:gemini") >= applied);
    // Nor is it a reading from after a reset spent since.
    let q = e.pool.quotas().get("ag1").unwrap();
    assert!(!q.read_after(read_at + chrono::Duration::hours(1)));
}

#[tokio::test]
async fn quota_summary_switch_off_goes_straight_to_the_probe() {
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    use_probe_log(&e, QUOTA_LOG, &[]);
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    e.config
        .update(|c| {
            c.pollers.antigravity_quota_summary = false;
            Ok(())
        })
        .unwrap();
    let p = summary_poller(&e, &[&cc_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(bucket_keys(&r), vec!["family_five_hour:gemini"], "{r:?}");
    assert!(cc.calls.lock().is_empty(), "no Cloud Code call");
    // No project is stored, and none may be looked up: never `active`.
    let why = r.problem.as_deref().expect("a problem");
    assert!(why.contains("lookups with Google are turned off"), "{why}");
    assert!(!r.needs_signin, "{r:?}");
    let status =
        pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &account(&e), &r).unwrap();
    assert_eq!(status, "error");

    // With a stored project the account is healthy, still with no call.
    seed_project(&e, "p-1");
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(r.problem, None, "{r:?}");
    assert_eq!(r.project_id.as_deref(), Some("p-1"));
    assert!(cc.calls.lock().is_empty(), "no Cloud Code call");
    // The stored project reached the token file without asking anyone.
    assert_eq!(token_file(&e)["project_id"], "p-1");

    // Back on: the summary is read again.
    e.config
        .update(|c| {
            c.pollers.antigravity_quota_summary = true;
            Ok(())
        })
        .unwrap();
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(r.buckets.len(), 4, "{r:?}");
}

// ---- Cloud Code project (`project_id`) discovery and persistence ----

const ONBOARD_PATH: &str = "/v1internal:onboardUser";

/// Point every Antigravity Cloud Code call at `cc_base`.
fn use_cloud_code(e: &Env, cc_base: &str) {
    let cc_base = cc_base.to_string();
    e.config
        .update(move |c| {
            c.pollers.antigravity_quota_base_url = Some(cc_base);
            Ok(())
        })
        .unwrap();
}

/// A sign-in manager with the production pollers, signing in through the
/// configured client at `<base>/cfg/token`.
fn signin_manager(e: &Env, base: &str) -> pill_router_acp::SigninManager {
    use pill_router_acp::signin::{SigninSettings, TokenFormat};
    let mut settings = SigninSettings::default();
    settings.antigravity.token_url = format!("{base}/cfg/token");
    settings.antigravity.client_id = Some("cfg-id".into());
    settings.antigravity.client_secret = Some("cfg-secret".into());
    settings.antigravity.token_format = TokenFormat::Form;
    let http = OutboundClient::new(Duration::from_secs(10));
    let pollers = pill_router_acp::PollerLoop::default_pollers(
        &e.config,
        &e.data_dir(),
        http.clone(),
        &e.db,
        &e.vault,
    );
    pill_router_acp::SigninManager::new(
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
        e.pool.clone(),
        e.data_dir(),
        http,
        settings,
        pollers,
    )
}

fn sign_in_reply(mock: &Mock, access: &str, refresh: &str) {
    *mock.reply.lock() = (
        200,
        json!({"access_token": access, "refresh_token": refresh, "expires_in": 3599}),
    );
}

#[tokio::test]
async fn signin_persists_the_cloud_code_project_of_a_new_account() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    cc.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-new", "currentTier": {"id": "free-tier"}}),
    );
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    sign_in_reply(&mock, "new-at", "rt-new");

    let m = signin_manager(&e, &base);
    let s = m.start_signin(AG, "Fresh").await.unwrap();
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(r.account_id, "ag-fresh");
    assert_eq!(r.status, "active", "{r:?}");
    assert_eq!(r.probe_error, None);
    // Both the account meta and the (new) account home's token file.
    assert_eq!(meta_project(&e, "ag-fresh").as_deref(), Some("p-new"));
    let file = token_file_of(&e, "ag-fresh");
    assert_eq!(file["project_id"], "p-new");
    assert_eq!(file["token"], "new-at");
    assert_eq!(file["refresh_token"], "rt-new");
    // Discovery used the new account's own token.
    let load = cc.calls_to(LOAD_PATH);
    assert_eq!(load.len(), 1, "{load:?}");
    assert_eq!(load[0].headers["authorization"], "Bearer new-at");
    assert!(cc.calls_to(ONBOARD_PATH).is_empty());
    assert_eq!(
        cc.calls_to(SUMMARY_PATH)[0].body,
        json!({"project": "p-new"})
    );
}

#[tokio::test]
async fn signin_onboards_an_account_without_a_project() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    cc.reply(
        LOAD_PATH,
        200,
        json!({"allowedTiers": [{"id": "standard-tier"}, {"id": "free-tier", "isDefault": true}]}),
    );
    cc.reply(
        ONBOARD_PATH,
        200,
        json!({"name": "operations/1", "done": true,
               "response": {"cloudaicompanionProject": {"id": "p-onboarded", "name": "p"}}}),
    );
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    sign_in_reply(&mock, "new-at", "rt-new");

    let m = signin_manager(&e, &base);
    let s = m.start_signin(AG, "Fresh").await.unwrap();
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(r.status, "active", "{r:?}");
    assert_eq!(r.probe_error, None);
    let onboard = cc.calls_to(ONBOARD_PATH);
    assert_eq!(onboard.len(), 1);
    assert_eq!(
        onboard[0].body,
        json!({"tierId": "free-tier", "metadata": {"ideType": "ANTIGRAVITY"}})
    );
    assert_eq!(onboard[0].headers["authorization"], "Bearer new-at");
    assert_eq!(meta_project(&e, "ag-fresh").as_deref(), Some("p-onboarded"));
    assert_eq!(token_file_of(&e, "ag-fresh")["project_id"], "p-onboarded");

    // Known from now on: later polls ask for the summary with it and never
    // onboard again.
    let lp = poll_loop(&e);
    let h = lp.account_health_check("ag-fresh").await.unwrap();
    assert_eq!(h.status, "active", "{h:?}");
    assert_eq!(cc.calls_to(ONBOARD_PATH).len(), 1);
    assert_eq!(
        cc.calls_to(SUMMARY_PATH).pop().unwrap().body,
        json!({"project": "p-onboarded"})
    );
}

#[tokio::test]
async fn resignin_with_a_new_grant_keeps_then_refreshes_the_project() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    store(&e, "old-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "old-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-old");
    seed_project(&e, "p-old");
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    // Cloud Code cannot say which project the account has right now.
    cc.reply(LOAD_PATH, 500, json!({"error": {"message": "backend"}}));
    let m = signin_manager(&e, &base);

    // A new refresh token: the token file starts over, the project stays.
    sign_in_reply(&mock, "second-at", "rt-2");
    let s = m.start(AG, "", Some("ag1")).await.unwrap();
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(r.status, "active", "{r:?}");
    assert_eq!(r.probe_error, None);
    let file = token_file(&e);
    assert_eq!(file["refresh_token"], "rt-2");
    assert_eq!(file["token"], "second-at");
    assert_eq!(file["project_id"], "p-old");
    assert_eq!(meta_project(&e, "ag1").as_deref(), Some("p-old"));

    // Cloud Code names the project again (here a new one): both copies follow.
    cc.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-new", "currentTier": {"id": "free-tier"}}),
    );
    sign_in_reply(&mock, "third-at", "rt-3");
    let s = m.start(AG, "", Some("ag1")).await.unwrap();
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(r.status, "active", "{r:?}");
    let file = token_file(&e);
    assert_eq!(file["refresh_token"], "rt-3");
    assert_eq!(file["project_id"], "p-new");
    assert_eq!(meta_project(&e, "ag1").as_deref(), Some("p-new"));
}

#[tokio::test]
async fn an_account_without_a_project_is_never_reported_healthy() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    // Cloud Code has no project for the account, which is already on a plan.
    cc.reply(LOAD_PATH, 200, json!({"currentTier": {"id": "free-tier"}}));
    sign_in_reply(&mock, "new-at", "rt-new");

    let m = signin_manager(&e, &base);
    let s = m.start_signin(AG, "Fresh").await.unwrap();
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(r.status, "needs_signin", "{r:?}");
    let why = r.probe_error.as_deref().expect("a probe error");
    assert!(why.contains("Google has not set up a project"), "{why}");
    assert!(!why.contains("new-at") && !why.contains("rt-new"), "{why}");
    let row = e.db.get_account("ag-fresh").unwrap().unwrap();
    assert_eq!(row.status, "needs_signin");
    assert!(
        row.last_error
            .unwrap()
            .contains("Google has not set up a project")
    );
    assert!(meta_project(&e, "ag-fresh").is_none());
    assert!(token_file_of(&e, "ag-fresh").get("project_id").is_none());
    // Already on a plan: Cloud Code's contract never onboards it again, and
    // the poll's own `loadCodeAssist` answer was reused (one call).
    assert!(cc.calls_to(ONBOARD_PATH).is_empty());
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 1);

    // The health check says the same.
    let lp = poll_loop(&e);
    let h = lp.account_health_check("ag-fresh").await.unwrap();
    assert_eq!(h.status, "needs_signin", "{h:?}");
    assert!(h.needs_signin);
    assert!(
        h.error
            .as_deref()
            .unwrap()
            .contains("Google has not set up a project")
    );

    // Cloud Code unreachable: the project is unknown for now, an error (not
    // a sign-in), still never `active` without one.
    cc.reply(LOAD_PATH, 503, json!({"error": {"message": "backend"}}));
    let h = lp.account_health_check("ag-fresh").await.unwrap();
    assert_eq!(h.status, "error", "{h:?}");
    assert!(!h.needs_signin);
    assert!(
        h.error
            .as_deref()
            .unwrap()
            .contains("Couldn't check this account's project"),
        "{h:?}"
    );
    let why = h.error.as_deref().unwrap();
    assert!(
        !why.contains("http") && !why.contains("loadCodeAssist"),
        "{why}"
    );
    assert_eq!(
        e.db.get_account("ag-fresh").unwrap().unwrap().status,
        "error"
    );

    // Once Cloud Code names one, the account is healthy and the project kept.
    cc.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-late", "currentTier": {"id": "free-tier"}}),
    );
    let h = lp.account_health_check("ag-fresh").await.unwrap();
    assert_eq!(h.status, "active", "{h:?}");
    assert_eq!(h.error, None);
    assert_eq!(meta_project(&e, "ag-fresh").as_deref(), Some("p-late"));
    assert_eq!(token_file_of(&e, "ag-fresh")["project_id"], "p-late");
}

// ---- Discovery control flow, single flight, deadlines (no real sleeps) ----

use pill_router_acp::pollers::{
    OnboardPacing, ProjectDiscovery, ProjectLookup, discover_antigravity_project,
};

/// Five calls per onboarding, no pause between them.
const NO_WAIT: OnboardPacing = OnboardPacing {
    attempts: 5,
    interval: std::time::Duration::ZERO,
};

/// `loadCodeAssist` for an account never onboarded, offered `free-tier`.
fn not_onboarded() -> Value {
    json!({"allowedTiers": [{"id": "free-tier", "isDefault": true}]})
}

async fn discover(e: &Env, endpoints: &[&str]) -> ProjectLookup {
    let endpoints: Vec<String> = endpoints.iter().map(|s| s.to_string()).collect();
    discover_antigravity_project(
        &OutboundClient::new(Duration::from_secs(10)),
        &e.config,
        &endpoints,
        "tok",
        NO_WAIT,
    )
    .await
}

#[tokio::test]
async fn onboarding_is_asked_again_until_it_is_done() {
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    cc.reply(LOAD_PATH, 200, not_onboarded());
    cc.queue(
        ONBOARD_PATH,
        200,
        json!({"name": "operations/1", "done": false}),
    );
    cc.queue(
        ONBOARD_PATH,
        200,
        json!({"name": "operations/1", "done": false}),
    );
    cc.queue(
        ONBOARD_PATH,
        200,
        json!({"done": true, "response": {"cloudaicompanionProject": {"id": "p-lro"}}}),
    );
    assert_eq!(
        discover(&e, &[&cc_base]).await,
        ProjectLookup::Found("p-lro".into())
    );
    assert_eq!(cc.calls_to(ONBOARD_PATH).len(), 3);
}

#[tokio::test]
async fn a_running_onboarding_is_capped_and_never_restarted_elsewhere() {
    let (base, _token) = token_mock().await;
    let (a_base, a) = cloud_code_mock().await;
    let (b_base, b) = cloud_code_mock().await;
    let e = ag_env(&base);
    for cc in [&a, &b] {
        cc.reply(LOAD_PATH, 200, not_onboarded());
    }
    a.reply(
        ONBOARD_PATH,
        200,
        json!({"name": "operations/1", "done": false}),
    );
    b.reply(
        ONBOARD_PATH,
        200,
        json!({"done": true, "response": {"cloudaicompanionProject": "p-b"}}),
    );
    let l = discover(&e, &[&a_base, &b_base]).await;
    assert!(matches!(l, ProjectLookup::Pending(_)), "{l:?}");
    assert_eq!(a.calls_to(ONBOARD_PATH).len(), 5);
    assert!(b.calls_to(ONBOARD_PATH).is_empty());

    // Failing after it was accepted: no second onboarding elsewhere either.
    a.queued.lock().clear();
    a.queue(
        ONBOARD_PATH,
        200,
        json!({"name": "operations/2", "done": false}),
    );
    a.reply(ONBOARD_PATH, 503, json!({"error": {"message": "backend"}}));
    let l = discover(&e, &[&a_base, &b_base]).await;
    assert!(matches!(l, ProjectLookup::Failed(_)), "{l:?}");
    assert!(b.calls_to(ONBOARD_PATH).is_empty());
}

#[tokio::test]
async fn onboarding_fails_over_one_endpoint_at_a_time() {
    let (base, _token) = token_mock().await;
    let (a_base, a) = cloud_code_mock().await;
    let (b_base, b) = cloud_code_mock().await;
    let e = ag_env(&base);
    for cc in [&a, &b] {
        cc.reply(LOAD_PATH, 200, not_onboarded());
    }
    a.reply(ONBOARD_PATH, 503, json!({"error": {"message": "backend"}}));
    b.reply(
        ONBOARD_PATH,
        200,
        json!({"done": true, "response": {"cloudaicompanionProject": "p-b"}}),
    );
    assert_eq!(
        discover(&e, &[&a_base, &b_base]).await,
        ProjectLookup::Found("p-b".into())
    );
    let (first, second) = (a.calls_to(ONBOARD_PATH), b.calls_to(ONBOARD_PATH));
    assert_eq!((first.len(), second.len()), (1, 1));
    assert!(first[0].at < second[0].at, "asked one after the other");
    assert_eq!(second[0].body["tierId"], "free-tier");

    // An unreachable first endpoint fails over the same way.
    assert_eq!(
        discover(&e, &[common::CLOSED_PORT_URL, &b_base]).await,
        ProjectLookup::Found("p-b".into())
    );
}

#[tokio::test]
async fn definitive_refusals_are_final_and_operation_errors_transient() {
    let (base, _token) = token_mock().await;
    let (a_base, a) = cloud_code_mock().await;
    let (b_base, b) = cloud_code_mock().await;
    let e = ag_env(&base);
    for cc in [&a, &b] {
        cc.reply(LOAD_PATH, 200, not_onboarded());
        cc.reply(
            ONBOARD_PATH,
            200,
            json!({"done": true, "response": {"cloudaicompanionProject": "p-b"}}),
        );
    }
    // A 400 (e.g. a tier that wants the user's own project): final.
    a.reply(
        ONBOARD_PATH,
        400,
        json!({"error": {"message": "precondition failed"}}),
    );
    let l = discover(&e, &[&a_base, &b_base]).await;
    assert!(matches!(l, ProjectLookup::Missing(_)), "{l:?}");
    assert!(b.calls_to(ONBOARD_PATH).is_empty());
    // A 429 is not final: the next endpoint is asked.
    a.reply(
        ONBOARD_PATH,
        429,
        json!({"error": {"message": "slow down"}}),
    );
    assert_eq!(
        discover(&e, &[&a_base, &b_base]).await,
        ProjectLookup::Found("p-b".into())
    );
    // An operation that ended in an error is transient, never "missing".
    a.reply(
        ONBOARD_PATH,
        200,
        json!({"done": true, "error": {"code": 13, "message": "internal"}}),
    );
    let before = b.calls_to(ONBOARD_PATH).len();
    let l = discover(&e, &[&a_base, &b_base]).await;
    assert!(
        matches!(l, ProjectLookup::Failed(ref d) if d.contains("internal")),
        "{l:?}"
    );
    assert_eq!(b.calls_to(ONBOARD_PATH).len(), before);
}

#[tokio::test]
async fn accounts_onboarding_cannot_help_are_never_onboarded() {
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    cc.reply(
        ONBOARD_PATH,
        200,
        json!({"done": true, "response": {"cloudaicompanionProject": "p-x"}}),
    );
    for load in [
        // Already on a plan without a project.
        json!({"currentTier": {"id": "standard-tier"},
               "allowedTiers": [{"id": "free-tier", "isDefault": true}]}),
        // Only a tier that wants the user's own Google Cloud project.
        json!({"allowedTiers": [{"id": "standard-tier", "isDefault": true,
                                 "userDefinedCloudaicompanionProject": true}],
               "ineligibleTiers": [{"reasonMessage": "free tier unavailable"}]}),
    ] {
        cc.reply(LOAD_PATH, 200, load.clone());
        let l = discover(&e, &[&cc_base]).await;
        assert!(matches!(l, ProjectLookup::Missing(_)), "{load}: {l:?}");
    }
    assert!(cc.calls_to(ONBOARD_PATH).is_empty());
}

fn discovery(e: &Env, cc_base: &str, deadline_ms: u64) -> ProjectDiscovery {
    ProjectDiscovery::new(
        OutboundClient::new(Duration::from_secs(10)),
        e.config.clone(),
        Some(e.db.clone()),
        e.data_dir(),
        std::time::Duration::from_millis(deadline_ms),
    )
    .with_endpoints(vec![cc_base.to_string()])
    .with_pacing(NO_WAIT)
}

#[tokio::test]
async fn concurrent_discoveries_coalesce_into_one_lookup() {
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    cc.reply(LOAD_PATH, 200, not_onboarded());
    cc.reply(
        ONBOARD_PATH,
        200,
        json!({"done": true, "response": {"cloudaicompanionProject": "p-once"}}),
    );
    *cc.delay.lock() = std::time::Duration::from_millis(300);
    let d = discovery(&e, &cc_base, 10_000);
    let (x, y, z) = tokio::join!(
        d.ensure("ag1", "tok"),
        d.ensure("ag1", "tok"),
        d.ensure("ag1", "tok")
    );
    for l in [x, y, z] {
        assert_eq!(l, ProjectLookup::Found("p-once".into()));
    }
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 1, "one lookup");
    assert_eq!(cc.calls_to(ONBOARD_PATH).len(), 1, "one onboarding");
    assert_eq!(meta_project(&e, "ag1").as_deref(), Some("p-once"));
}

#[tokio::test]
async fn a_caller_that_stops_waiting_never_loses_the_project() {
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    cc.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-late", "currentTier": {"id": "free-tier"}}),
    );
    *cc.delay.lock() = std::time::Duration::from_millis(400);
    let l = discovery(&e, &cc_base, 50).ensure("ag1", "tok").await;
    assert!(matches!(l, ProjectLookup::Pending(_)), "{l:?}");
    // Discovery carries on by itself and records the project.
    let mut found = None;
    for _ in 0..100 {
        found = meta_project(&e, "ag1");
        if found.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(found.as_deref(), Some("p-late"));
}

#[tokio::test]
async fn switched_off_discovery_never_calls_cloud_code() {
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    e.config
        .update(|c| {
            c.pollers.antigravity_quota_summary = false;
            Ok(())
        })
        .unwrap();
    let d = discovery(&e, &cc_base, 10_000);
    assert_eq!(d.ensure("ag1", "tok").await, ProjectLookup::Disabled);
    seed_project(&e, "p-1");
    assert_eq!(
        d.ensure("ag1", "tok").await,
        ProjectLookup::Found("p-1".into())
    );
    assert!(cc.calls.lock().is_empty());
}

#[tokio::test]
async fn a_meta_project_is_merged_into_an_existing_token_file() {
    let (base, _token) = token_mock().await;
    let e = ag_env(&base);
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    let path = home(&e).join(ANTIGRAVITY_TOKEN_FILE);
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let before = token_file(&e);
    seed_project(&e, "p-meta");
    let p =
        pill_router_acp::antigravity_project::sync_stored_project(&e.db, &home(&e), "ag1").await;
    assert_eq!(p.as_deref(), Some("p-meta"));
    let mut after = token_file(&e);
    assert_eq!(after["project_id"], "p-meta");
    after.as_object_mut().unwrap().remove("project_id");
    assert_eq!(after, before, "every other field kept");
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), old);
}

#[tokio::test]
async fn status_command_mode_never_reports_a_projectless_account_active() {
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    e.config
        .update(|c| {
            c.pollers.antigravity_status_command = Some(HarnessBinary {
                path: mock_bin(),
                args: vec!["ag-status".into()],
            });
            Ok(())
        })
        .unwrap();
    let p = summary_poller(&e, &[&cc_base]);
    // Cloud Code unreachable: the quota is read, but the account is an error.
    cc.reply(LOAD_PATH, 503, json!({"error": {"message": "backend"}}));
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(!r.buckets.is_empty(), "{r:?}");
    assert!(r.problem.is_some(), "{r:?}");
    let status =
        pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &account(&e), &r).unwrap();
    assert_eq!(status, "error");
    // Cloud Code names it: healthy, and recorded.
    cc.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-status", "currentTier": {"id": "free-tier"}}),
    );
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(r.problem, None, "{r:?}");
    assert_eq!(meta_project(&e, "ag1").as_deref(), Some("p-status"));
    let status =
        pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &account(&e), &r).unwrap();
    assert_eq!(status, "active");
}

#[tokio::test]
async fn a_poll_that_finds_the_project_lifts_the_grant_lock() {
    use pill_router_core::routing::{LockKind, account_key};
    let (base, _token) = token_mock().await;
    let e = ag_env(&base);
    let key = account_key("ag1");
    e.pool.observe_rejection(
        &key,
        LockKind::Hard,
        None,
        None,
        pill_router_acp::antigravity_project::LOCK_REASON_NO_PROJECT,
    );
    let r = pill_router_acp::PollResult {
        passive: true,
        ..Default::default()
    };
    pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &account(&e), &r).unwrap();
    assert!(
        e.pool.locks().get(&key, e.pool.now()).is_some(),
        "no project yet"
    );
    let r = pill_router_acp::PollResult {
        passive: true,
        project_id: Some("p-1".into()),
        ..Default::default()
    };
    pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &account(&e), &r).unwrap();
    assert!(e.pool.locks().get(&key, e.pool.now()).is_none());
    // Other locks are not touched.
    e.pool
        .observe_rejection(&key, LockKind::Hard, None, None, "grant:quota_exhausted");
    pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &account(&e), &r).unwrap();
    assert!(e.pool.locks().get(&key, e.pool.now()).is_some());
}

#[tokio::test]
async fn resignin_as_another_google_identity_drops_the_old_project() {
    use base64::Engine;
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    // Signed in as `user-ref` (see `store`) with its project.
    store(&e, "old-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "old-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-old");
    seed_project(&e, "p-old");
    seed_org(&e, "ag1", "org-old");
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    cc.reply(LOAD_PATH, 500, json!({"error": {"message": "backend"}}));
    // The new grant belongs to another Google identity.
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(json!({"email": "someone-else@example.invalid"}).to_string());
    *mock.reply.lock() = (
        200,
        json!({"access_token": "other-at", "refresh_token": "rt-other",
               "id_token": format!("e30.{claims}.sig"), "expires_in": 3599}),
    );
    let m = signin_manager(&e, &base);
    let s = m.start(AG, "", Some("ag1")).await.unwrap();
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    // The old identity's project is gone; the new one's is unknown for now.
    assert_eq!(meta_project(&e, "ag1"), None);
    assert!(token_file(&e).get("project_id").is_none());
    // So is its organization, in storage and on the router's board.
    assert_eq!(org_of(&e, "ag1"), (None, None));
    assert_eq!(r.status, "error", "{r:?}");
    assert!(r.probe_error.is_some());
}

#[tokio::test]
async fn pinned_rebind_after_token_expiry_reuses_its_own_slot_at_the_cap() {
    let (base, mock) = token_mock().await;
    let e = ag_pool_env(&base, &["a1"]);
    // One session slot, and a slow `session/new`: the token renewed at spawn
    // enters the refresh skew while the session is being opened.
    e.config
        .update(|c| {
            c.acp.max_concurrent_sessions_per_account = 1;
            c.harness.binaries.insert(
                AG,
                HarnessBinary {
                    path: mock_bin(),
                    args: vec!["--mock-ag-delay-ms".into(), "3500".into()],
                },
            );
            Ok(())
        })
        .unwrap();
    short_lived(&mock, "fresh-at-1");
    store_for(&e, "a1", "expired-at", expiring_in(-600));

    let run = {
        let r = e.router.clone();
        tokio::spawn(async move {
            let mut rx = r
                .run_prompt_on_account("a1", AG_MODEL, vec![json!({"type": "text", "text": "hi"})])
                .await
                .unwrap();
            let mut events = Vec::new();
            while let Some(ev) = rx.recv().await {
                events.push(ev);
            }
            events
        })
    };
    wait_until("the renewal at spawn", || !mock.posts.lock().is_empty()).await;
    long_lived(&mock, "fresh-at-2");

    // The expiring harness is retired before the turn and the pinned session
    // binds the same account again on the slot it already holds, instead of
    // being refused by its own slot.
    let events = tokio::time::timeout(std::time::Duration::from_secs(30), run)
        .await
        .expect("the turn ends")
        .unwrap();
    match events.last() {
        Some(pill_router_acp::PromptEvent::Done { account_id, .. }) => {
            assert_eq!(account_id, "a1")
        }
        other => panic!("{other:?} in {events:?}"),
    }
    assert_eq!(spawns(&e, "a1"), 2);
    assert_eq!(mock.posts.lock().len(), 2);
    assert_eq!(auth_token_of(&e, "a1"), "fresh-at-2");
    wait_until("the session slot released", || {
        e.router.sessions_in_use("a1") == 0
    })
    .await;
    assert!(
        !e.db
            .recent_errors(50)
            .unwrap()
            .iter()
            .any(|x| x.kind == "session_limit")
    );
}

#[tokio::test]
async fn resignin_over_an_unreadable_vault_entry_recovers_and_drops_the_project() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    write_token_file(&e, &base, "old-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-old");
    seed_project(&e, "p-old");
    seed_org(&e, "ag1", "org-old");
    // The stored credential is sealed but not a credential any more.
    e.db.set_account_credential(&e.vault, "ag1", &"not a credential".into(), None)
        .unwrap();
    assert!(load_vault_credential(&e.db, &e.vault, AG, "ag1").is_err());
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    cc.reply(LOAD_PATH, 500, json!({"error": {"message": "backend"}}));
    *mock.reply.lock() = (
        200,
        json!({"access_token": "new-at", "refresh_token": "rt-new", "expires_in": 3599}),
    );
    let m = signin_manager(&e, &base);
    let s = m.start(AG, "", Some("ag1")).await.unwrap();
    m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    // The re-sign-in went through and replaced the broken entry...
    assert_eq!(vault(&e).access_token.expose(), "new-at");
    // ...and the unknown old identity's project is not kept.
    assert_eq!(meta_project(&e, "ag1"), None);
    assert!(token_file(&e).get("project_id").is_none());
    // Nor its organization.
    assert_eq!(org_of(&e, "ag1"), (None, None));
}

#[tokio::test]
async fn resignin_keeps_the_organization_only_for_a_proven_same_identity() {
    use base64::Engine;
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    // Signed in as `user-ref` (see `store`), its organization known.
    store(&e, "old-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "old-at", "rt-1", expiring_in(3600));
    seed_org(&e, "ag1", "org-same");
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    cc.reply(LOAD_PATH, 500, json!({"error": {"message": "backend"}}));
    let id_token = |claims: Value| {
        let c = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        format!("e30.{c}.sig")
    };
    // The same identity signs in again: its organization stays.
    *mock.reply.lock() = (
        200,
        json!({"access_token": "same-at", "refresh_token": "rt-2",
               "id_token": id_token(json!({"email": "user-ref"})), "expires_in": 3599}),
    );
    let m = signin_manager(&e, &base);
    let s = m.start(AG, "", Some("ag1")).await.unwrap();
    m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(vault(&e).access_token.expose(), "same-at");
    assert_eq!(
        org_of(&e, "ag1"),
        (Some("org-same".into()), Some("org-same".into()))
    );
    // A grant with no identity at all cannot prove it is the same one.
    *mock.reply.lock() = (
        200,
        json!({"access_token": "anon-at", "refresh_token": "rt-3", "expires_in": 3599}),
    );
    let s = m.start(AG, "", Some("ag1")).await.unwrap();
    m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(vault(&e).access_token.expose(), "anon-at");
    assert_eq!(org_of(&e, "ag1"), (None, None));
}

#[tokio::test]
async fn queued_discoveries_take_a_failed_lookups_answer_instead_of_repeating_it() {
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    cc.reply(LOAD_PATH, 503, json!({"error": {"message": "backend"}}));
    *cc.delay.lock() = std::time::Duration::from_millis(300);
    let d = discovery(&e, &cc_base, 10_000);
    let (x, y, z) = tokio::join!(
        d.ensure("ag1", "tok"),
        d.ensure("ag1", "tok"),
        d.ensure("ag1", "tok")
    );
    for l in [&x, &y, &z] {
        assert!(matches!(l, ProjectLookup::Failed(_)), "{l:?}");
    }
    assert_eq!(y, x, "the queued ones share the first answer");
    assert_eq!(z, x);
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 1, "one lookup for all three");
    // A discovery that starts after it ended asks again.
    *cc.delay.lock() = std::time::Duration::ZERO;
    assert!(matches!(
        d.ensure("ag1", "tok").await,
        ProjectLookup::Failed(_)
    ));
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 2);
    // So does one queued with another token (its answer may differ).
    *cc.delay.lock() = std::time::Duration::from_millis(300);
    cc.queue(LOAD_PATH, 503, json!({"error": {"message": "backend"}}));
    cc.queue(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-new", "currentTier": {"id": "free-tier"}}),
    );
    let (a, b) = tokio::join!(d.ensure("ag1", "tok"), async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        d.ensure("ag1", "tok-renewed").await
    });
    assert!(matches!(a, ProjectLookup::Failed(_)), "{a:?}");
    assert_eq!(b, ProjectLookup::Found("p-new".into()));
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 4);
}

#[tokio::test]
async fn a_queued_discovery_stops_when_the_switch_is_turned_off_meanwhile() {
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    cc.reply(LOAD_PATH, 503, json!({"error": {"message": "backend"}}));
    *cc.delay.lock() = std::time::Duration::from_millis(400);
    let d = discovery(&e, &cc_base, 10_000);
    let first = tokio::spawn({
        let d = d.clone();
        async move { d.ensure("ag1", "tok").await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    // Another token, so it would not take the first one's answer.
    let queued = tokio::spawn({
        let d = d.clone();
        async move { d.ensure("ag1", "tok-other").await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    e.config
        .update(|c| {
            c.pollers.antigravity_quota_summary = false;
            Ok(())
        })
        .unwrap();
    assert!(matches!(first.await.unwrap(), ProjectLookup::Failed(_)));
    assert_eq!(queued.await.unwrap(), ProjectLookup::Disabled);
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 1, "no call once it is off");
    // The free function honours the switch by itself too.
    assert_eq!(discover(&e, &[&cc_base]).await, ProjectLookup::Disabled);
    assert_eq!(cc.calls.lock().len(), 1);
}

#[tokio::test]
async fn status_command_mode_renews_an_expired_token_before_looking_up_the_project() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "expired-at", "rt-1", expiring_in(-600));
    write_token_file(&e, &base, "expired-at", "rt-1", expiring_in(-600));
    e.config
        .update(|c| {
            c.pollers.antigravity_status_command = Some(HarnessBinary {
                path: mock_bin(),
                args: vec!["ag-status".into()],
            });
            Ok(())
        })
        .unwrap();
    cc.rejected.lock().push("expired-at".into());
    cc.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-status", "currentTier": {"id": "free-tier"}}),
    );
    let p = summary_poller(&e, &[&cc_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(r.problem, None, "{r:?}");
    assert_eq!(r.project_id.as_deref(), Some("p-status"));
    assert_eq!(meta_project(&e, "ag1").as_deref(), Some("p-status"));
    assert!(!mock.posts.lock().is_empty(), "the token was renewed");
    let calls = cc.calls_to(LOAD_PATH);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(
        calls[0].headers.get("authorization").map(String::as_str),
        Some("Bearer fresh-at")
    );
    assert_eq!(vault(&e).access_token.expose(), "fresh-at");
}

#[tokio::test]
async fn a_passive_poll_that_finds_the_project_lifts_a_no_project_signin_block() {
    let e = ag_env("http://127.0.0.1:9");
    let acct = account(&e);
    // A poll found no project: the account was marked `needs_signin`.
    let r = pill_router_acp::PollResult {
        needs_signin: true,
        problem: Some(pill_router_acp::antigravity_project::NO_PROJECT_PROBLEM.into()),
        ..Default::default()
    };
    let s = pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &acct, &r).unwrap();
    assert_eq!(s, "needs_signin");
    // A passive poll without a project keeps it blocked.
    let passive = pill_router_acp::PollResult {
        passive: true,
        ..Default::default()
    };
    let s = pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &acct, &passive).unwrap();
    assert_eq!(s, "needs_signin");
    // One that finds the project lifts it, in the quota graph and the DB.
    let found = pill_router_acp::PollResult {
        passive: true,
        project_id: Some("p-1".into()),
        ..Default::default()
    };
    let s = pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &acct, &found).unwrap();
    assert_eq!(s, "active");
    assert!(!e.pool.quotas().get("ag1").unwrap().needs_signin);
    let rec = e.db.get_account("ag1").unwrap().unwrap();
    assert_eq!(rec.status, "active");
    assert_eq!(rec.last_error, None);
}

#[tokio::test]
async fn a_passive_poll_keeps_a_rejected_credential_blocked_even_with_a_project() {
    let e = ag_env("http://127.0.0.1:9");
    let acct = account(&e);
    let r = pill_router_acp::PollResult::unauthorized();
    let s = pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &acct, &r).unwrap();
    assert_eq!(s, "needs_signin");
    let found = pill_router_acp::PollResult {
        passive: true,
        project_id: Some("p-1".into()),
        ..Default::default()
    };
    let s = pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &acct, &found).unwrap();
    assert_eq!(s, "needs_signin");
    assert!(e.pool.quotas().get("ag1").unwrap().needs_signin);
}

/// `ag1` with an expired token, polled through the mock status command.
fn status_command_env(base: &str, cc_base: &str) -> Env {
    let e = ag_env(base);
    store(&e, "expired-at", "rt-1", expiring_in(-600));
    write_token_file(&e, base, "expired-at", "rt-1", expiring_in(-600));
    e.config
        .update(|c| {
            c.pollers.antigravity_status_command = Some(HarnessBinary {
                path: mock_bin(),
                args: vec!["ag-status".into()],
            });
            Ok(())
        })
        .unwrap();
    use_cloud_code(&e, cc_base);
    e
}

#[tokio::test]
async fn status_command_mode_renews_only_when_it_looks_up_a_project() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    // A stored project: nothing to look up, so nothing is renewed.
    let e = status_command_env(&base, &cc_base);
    seed_project(&e, "p-stored");
    let p = summary_poller(&e, &[&cc_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert_eq!(r.project_id.as_deref(), Some("p-stored"), "{r:?}");
    assert_eq!(r.problem, None, "{r:?}");
    // An account the status command already flagged: no lookup either.
    let e = status_command_env(&base, &cc_base);
    std::fs::write(home(&e).join("mock-ag-blocked"), "").unwrap();
    let p = summary_poller(&e, &[&cc_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(r.validation_required, "{r:?}");
    assert!(mock.posts.lock().is_empty(), "no renewal");
    assert!(cc.calls.lock().is_empty(), "no Cloud Code call");
}

#[tokio::test]
async fn status_command_mode_stops_at_a_credential_whose_renewal_was_rejected() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = status_command_env(&base, &cc_base);
    e.db.set_account_meta(
        "ag1",
        pill_router_acp::credentials::META_RENEWAL_REJECTED,
        "the token endpoint refused this credential",
    )
    .unwrap();
    let p = summary_poller(&e, &[&cc_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(r.needs_signin, "{r:?}");
    assert_eq!(r.project_id, None);
    assert!(mock.posts.lock().is_empty(), "no renewal");
    assert!(cc.calls.lock().is_empty(), "no Cloud Code call");
}

// ---- Google Workspace plans, pending plan reads and account email ----

use pill_router_acp::account_identity::{
    META_EMAIL, META_WORKSPACE_DOMAIN, META_WORKSPACE_TIER_PENDING,
};
use pill_router_acp::signin::WorkspaceTierRetry;

const PREMIUM: &str = "ws-gemini-teams-premium-tier";
const WS_DOMAIN: &str = "workspace.example.invalid";
/// The callback Google redirects a Workspace account to (`hd=` names its domain).
fn ws_callback(auth_url: &str) -> String {
    let (_, state) = auth_url.rsplit_once("&state=").unwrap();
    format!(
        "http://localhost:51121/oauth-callback?state={state}&code=agcode&hd=workspace.example.invalid"
    )
}
/// An id token payload `{"email": "person@workspace.example.invalid",
/// "hd": "workspace.example.invalid", "sub": "sub-ws-1"}` (unsigned: only
/// non-secret claims are read).
const WS_ID_TOKEN: &str = "h.eyJlbWFpbCI6InBlcnNvbkB3b3Jrc3BhY2UuZXhhbXBsZS5pbnZhbGlkIiwiaGQiOiJ3b3Jrc3BhY2UuZXhhbXBsZS5pbnZhbGlkIiwic3ViIjoic3ViLXdzLTEifQ.s";

fn ms(n: u64) -> std::time::Duration {
    std::time::Duration::from_millis(n)
}

fn assist(tier: &str) -> Value {
    json!({"cloudaicompanionProject": "p-ws", "currentTier": {"id": tier}})
}

fn meta(e: &Env, id: &str, key: &str) -> Option<String> {
    e.db.account_meta(id, key).unwrap()
}

fn plan_of(e: &Env, id: &str) -> String {
    e.config.current().account(id).unwrap().plan_tier.clone()
}

/// Wait (at most five seconds) until `done` holds.
async fn eventually(mut done: impl FnMut() -> bool) {
    for _ in 0..250 {
        if done() {
            return;
        }
        tokio::time::sleep(ms(20)).await;
    }
    assert!(done(), "condition never held");
}

#[tokio::test]
async fn onboarding_rereads_the_plan_the_new_project_shows() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    // Before onboarding Google offers only the managed tier and names no plan.
    cc.queue(
        LOAD_PATH,
        200,
        json!({"allowedTiers": [{"id": "free-tier", "isDefault": true}]}),
    );
    cc.reply(
        ONBOARD_PATH,
        200,
        json!({"done": true, "response": {"cloudaicompanionProject": {"id": "p-ws"}}}),
    );
    // Once the project exists, the paid Workspace plan shows.
    cc.reply(
        LOAD_PATH,
        200,
        json!({"cloudaicompanionProject": "p-ws", "currentTier": {"id": "free-tier"},
               "paidTier": {"id": PREMIUM}}),
    );
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    sign_in_reply(&mock, "new-at", "rt-new");

    let m = signin_manager(&e, &base);
    let s = m.start_signin(AG, "Fresh").await.unwrap();
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(r.status, "active", "{r:?}");
    assert_eq!(r.plan_tier.as_deref(), Some(PREMIUM), "{r:?}");
    assert!(!r.plan_tier_pending);
    assert_eq!(plan_of(&e, "ag-fresh"), PREMIUM);
    assert_eq!(cc.calls_to(ONBOARD_PATH).len(), 1);
    // One read before onboarding, one after it.
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 2);
    assert_eq!(meta_project(&e, "ag-fresh").as_deref(), Some("p-ws"));

    // A later poll with the project known asks only once again.
    let lp = poll_loop(&e);
    let h = lp.account_health_check("ag-fresh").await.unwrap();
    assert_eq!(h.status, "active", "{h:?}");
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 3);
    assert_eq!(cc.calls_to(ONBOARD_PATH).len(), 1);
}

#[tokio::test]
async fn a_workspace_signin_rereads_a_free_plan_once_before_answering() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    cc.queue(LOAD_PATH, 200, assist("free-tier"));
    cc.reply(LOAD_PATH, 200, assist(PREMIUM));
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    sign_in_reply(&mock, "new-at", "rt-new");

    let m = signin_manager(&e, &base).with_workspace_tier_retry(WorkspaceTierRetry {
        inline: std::time::Duration::ZERO,
        background: vec![],
    });
    let s = m.start_signin(AG, "Workspace").await.unwrap();
    let r = m
        .complete_signin(&s.flow_id, &ws_callback(&s.auth_url))
        .await
        .unwrap();
    assert_eq!(r.status, "active", "{r:?}");
    assert_eq!(r.plan_tier.as_deref(), Some(PREMIUM), "{r:?}");
    assert!(!r.plan_tier_pending, "{r:?}");
    assert_eq!(plan_of(&e, "ag-workspace"), PREMIUM);
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 2);
    assert_eq!(
        meta(&e, "ag-workspace", META_WORKSPACE_DOMAIN).as_deref(),
        Some(WS_DOMAIN)
    );
    assert_eq!(meta(&e, "ag-workspace", META_WORKSPACE_TIER_PENDING), None);
}

#[tokio::test]
async fn a_workspace_plan_still_free_is_pending_until_a_background_poll_reads_it() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    // The first probe and the re-read inside the sign-in both say free.
    cc.queue(LOAD_PATH, 200, assist("free-tier"));
    cc.queue(LOAD_PATH, 200, assist("free-tier"));
    cc.reply(LOAD_PATH, 200, assist(PREMIUM));
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    sign_in_reply(&mock, "new-at", "rt-new");

    let m = signin_manager(&e, &base).with_workspace_tier_retry(WorkspaceTierRetry {
        inline: std::time::Duration::ZERO,
        background: vec![ms(300), ms(600)],
    });
    let s = m.start_signin(AG, "Workspace").await.unwrap();
    let r = m
        .complete_signin(&s.flow_id, &ws_callback(&s.auth_url))
        .await
        .unwrap();
    assert_eq!(r.status, "active", "{r:?}");
    assert_eq!(r.plan_tier.as_deref(), Some("free-tier"), "{r:?}");
    assert!(r.plan_tier_pending, "{r:?}");
    assert!(meta(&e, "ag-workspace", META_WORKSPACE_TIER_PENDING).is_some());
    assert_eq!(plan_of(&e, "ag-workspace"), "free-tier");

    // The first background poll reads the paid plan: written, pending over,
    // and no further poll.
    eventually(|| plan_of(&e, "ag-workspace") == PREMIUM).await;
    eventually(|| meta(&e, "ag-workspace", META_WORKSPACE_TIER_PENDING).is_none()).await;
    tokio::time::sleep(ms(500)).await;
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 3);
}

#[tokio::test]
async fn a_workspace_pending_plan_ends_after_the_last_background_poll() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    cc.reply(LOAD_PATH, 200, assist("free-tier"));
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    sign_in_reply(&mock, "new-at", "rt-new");

    let m = signin_manager(&e, &base).with_workspace_tier_retry(WorkspaceTierRetry {
        inline: std::time::Duration::ZERO,
        background: vec![ms(100), ms(200)],
    });
    let s = m.start_signin(AG, "Workspace").await.unwrap();
    let r = m
        .complete_signin(&s.flow_id, &ws_callback(&s.auth_url))
        .await
        .unwrap();
    assert!(r.plan_tier_pending, "{r:?}");
    eventually(|| meta(&e, "ag-workspace", META_WORKSPACE_TIER_PENDING).is_none()).await;
    // First probe, the re-read, then the two background polls.
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 4);
    assert_eq!(plan_of(&e, "ag-workspace"), "free-tier");
}

#[tokio::test]
async fn a_background_plan_poll_stops_for_a_disabled_account() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    cc.reply(LOAD_PATH, 200, assist("free-tier"));
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    sign_in_reply(&mock, "new-at", "rt-new");

    let m = signin_manager(&e, &base).with_workspace_tier_retry(WorkspaceTierRetry {
        inline: std::time::Duration::ZERO,
        background: vec![ms(300), ms(400)],
    });
    let s = m.start_signin(AG, "Workspace").await.unwrap();
    let r = m
        .complete_signin(&s.flow_id, &ws_callback(&s.auth_url))
        .await
        .unwrap();
    assert!(r.plan_tier_pending, "{r:?}");
    e.config
        .update(|c| {
            for a in c.accounts.iter_mut().filter(|a| a.id == "ag-workspace") {
                a.enabled = false;
            }
            Ok(())
        })
        .unwrap();
    eventually(|| meta(&e, "ag-workspace", META_WORKSPACE_TIER_PENDING).is_none()).await;
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 2, "no background poll");
}

#[tokio::test]
async fn a_signin_without_a_workspace_domain_never_rereads_or_waits() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    cc.reply(LOAD_PATH, 200, assist("free-tier"));
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    sign_in_reply(&mock, "new-at", "rt-new");
    let m = signin_manager(&e, &base);
    let s = m.start_signin(AG, "Personal").await.unwrap();
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(r.plan_tier.as_deref(), Some("free-tier"));
    assert!(!r.plan_tier_pending);
    assert_eq!(cc.calls_to(LOAD_PATH).len(), 1);
    assert_eq!(meta(&e, "ag-personal", META_WORKSPACE_DOMAIN), None);
    assert_eq!(meta(&e, "ag-personal", META_EMAIL), None);
    assert_eq!(r.email, None);
}

#[tokio::test]
async fn the_id_token_names_the_workspace_domain_and_email() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    cc.reply(LOAD_PATH, 200, assist(PREMIUM));
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    *mock.reply.lock() = (
        200,
        json!({"access_token": "new-at", "refresh_token": "rt-new", "expires_in": 3599,
               "id_token": WS_ID_TOKEN}),
    );
    let m = signin_manager(&e, &base);
    let s = m.start_signin(AG, "Workspace").await.unwrap();
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(r.status, "active", "{r:?}");
    assert_eq!(r.email.as_deref(), Some("person@workspace.example.invalid"));
    assert_eq!(
        meta(&e, "ag-workspace", META_EMAIL).as_deref(),
        Some("person@workspace.example.invalid")
    );
    assert_eq!(
        meta(&e, "ag-workspace", META_WORKSPACE_DOMAIN).as_deref(),
        Some(WS_DOMAIN)
    );
    // The email rides along in the vault copy too (for the boot backfill).
    let cred = load_vault_credential(&e.db, &e.vault, AG, "ag-workspace")
        .unwrap()
        .unwrap();
    assert_eq!(
        cred.email.as_deref(),
        Some("person@workspace.example.invalid")
    );
    assert!(!r.plan_tier_pending);
}

/// A userinfo endpoint answering `GET /userinfo` with `reply`, recording the
/// `authorization` header of each call.
async fn userinfo_mock(status: u16, reply: Value) -> (String, Arc<Mutex<Vec<String>>>) {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let s = seen.clone();
    let app = axum::Router::new().route(
        "/userinfo",
        axum::routing::get(move |headers: axum::http::HeaderMap| {
            let s = s.clone();
            let reply = reply.clone();
            async move {
                s.lock().push(
                    headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string(),
                );
                (StatusCode::from_u16(status).unwrap(), Json(reply))
            }
        }),
    );
    (format!("{}/userinfo", serve(app).await), seen)
}

const EMAIL_SCOPE: &str =
    "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email";

#[tokio::test]
async fn userinfo_fills_the_email_and_domain_the_token_lacks() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    cc.reply(LOAD_PATH, 200, assist(PREMIUM));
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    *mock.reply.lock() = (
        200,
        json!({"access_token": "new-at", "refresh_token": "rt-new", "expires_in": 3599,
               "scope": EMAIL_SCOPE}),
    );
    let (url, seen) = userinfo_mock(
        200,
        json!({"email": "person@workspace.example.invalid", "hd": WS_DOMAIN}),
    )
    .await;
    let m = signin_manager(&e, &base).with_userinfo_url(url);
    let s = m.start_signin(AG, "Workspace").await.unwrap();
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(r.status, "active", "{r:?}");
    assert_eq!(*seen.lock(), ["Bearer new-at"]);
    assert_eq!(r.email.as_deref(), Some("person@workspace.example.invalid"));
    assert_eq!(
        meta(&e, "ag-workspace", META_WORKSPACE_DOMAIN).as_deref(),
        Some(WS_DOMAIN)
    );
}

#[tokio::test]
async fn a_failing_userinfo_never_fails_the_signin() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    cc.reply(LOAD_PATH, 200, assist(PREMIUM));
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    *mock.reply.lock() = (
        200,
        json!({"access_token": "new-at", "refresh_token": "rt-new", "expires_in": 3599,
               "scope": EMAIL_SCOPE}),
    );
    let (url, seen) = userinfo_mock(500, json!({"error": "backend"})).await;
    let m = signin_manager(&e, &base).with_userinfo_url(url);
    let s = m.start_signin(AG, "Personal").await.unwrap();
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(r.status, "active", "{r:?}");
    assert_eq!(seen.lock().len(), 1);
    assert_eq!(r.email, None);
    assert_eq!(meta(&e, "ag-personal", META_EMAIL), None);

    // Unreachable: the same.
    let m = signin_manager(&e, &base)
        .with_userinfo_url(format!("{}/userinfo", common::CLOSED_PORT_URL));
    let s = m.start_signin(AG, "Other").await.unwrap();
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(r.status, "active", "{r:?}");
    assert_eq!(r.email, None);
}

#[tokio::test]
async fn a_resignin_as_another_identity_replaces_or_clears_the_stored_email() {
    let (base, mock) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    use_cloud_code(&e, &cc_base);
    cc.reply(LOAD_PATH, 200, assist(PREMIUM));
    cc.reply(SUMMARY_PATH, 200, weekly_spent_summary(1.0));
    store(&e, "old-at", "rt-1", expiring_in(3600));
    e.db.set_account_meta("ag1", META_EMAIL, "old@example.invalid")
        .unwrap();
    e.db.set_account_meta("ag1", META_WORKSPACE_DOMAIN, "old.example.invalid")
        .unwrap();
    let m = signin_manager(&e, &base);

    // A new identity with an email: replaced; no Workspace domain: cleared.
    *mock.reply.lock() = (
        200,
        json!({"access_token": "new-at", "refresh_token": "rt-2", "expires_in": 3599,
               "id_token": WS_ID_TOKEN}),
    );
    let s = m.start(AG, "", Some("ag1")).await.unwrap();
    m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(
        meta(&e, "ag1", META_EMAIL).as_deref(),
        Some("person@workspace.example.invalid")
    );
    assert_eq!(
        meta(&e, "ag1", META_WORKSPACE_DOMAIN).as_deref(),
        Some(WS_DOMAIN)
    );

    // An identity that cannot be shown to be the same, without an email:
    // the stale email and domain go.
    sign_in_reply(&mock, "third-at", "rt-3");
    let s = m.start(AG, "", Some("ag1")).await.unwrap();
    m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(meta(&e, "ag1", META_EMAIL), None);
    assert_eq!(meta(&e, "ag1", META_WORKSPACE_DOMAIN), None);
}

#[tokio::test]
async fn boot_backfills_emails_from_stored_credentials_without_the_network() {
    let e = ag_env(common::CLOSED_PORT_URL);
    e.config
        .update(|c| {
            for (id, provider) in [
                ("cx1", SubscriptionProvider::Codex),
                ("cc1", SubscriptionProvider::ClaudeCode),
                ("cc2", SubscriptionProvider::ClaudeCode),
            ] {
                c.accounts.push(AccountConfig {
                    id: id.into(),
                    provider,
                    label: id.into(),
                    enabled: true,
                    http_oauth_enabled: false,
                    plan_tier: String::new(),
                    priority: 0,
                    weight: 1,
                });
            }
            Ok(())
        })
        .unwrap();
    for (id, provider) in [
        ("cx1", SubscriptionProvider::Codex),
        ("cc1", SubscriptionProvider::ClaudeCode),
        ("cc2", SubscriptionProvider::ClaudeCode),
    ] {
        e.db.upsert_account(id, provider, id, "active").unwrap();
    }
    // An email address as the account reference.
    let ag = OAuthCredential {
        access_token: "a".into(),
        account_ref: Some("person@example.invalid".into()),
        ..Default::default()
    };
    store_vault_credential(&e.db, &e.vault, "ag1", &ag).unwrap();
    // The credential's own email.
    let cx = OAuthCredential {
        access_token: "b".into(),
        account_ref: Some("org-1".into()),
        email: Some("coder@example.invalid".into()),
        ..Default::default()
    };
    store_vault_credential(&e.db, &e.vault, "cx1", &cx).unwrap();
    // Nothing that names an email.
    let cc = OAuthCredential {
        access_token: "c".into(),
        account_ref: Some("uuid-1".into()),
        ..Default::default()
    };
    store_vault_credential(&e.db, &e.vault, "cc1", &cc).unwrap();
    // Already known: kept.
    store_vault_credential(&e.db, &e.vault, "cc2", &cx).unwrap();
    e.db.set_account_meta("cc2", META_EMAIL, "kept@example.invalid")
        .unwrap();

    let n = pill_router_acp::backfill_emails_from_vault(&e.config, &e.db, &e.vault);
    assert_eq!(n, 2);
    assert_eq!(
        meta(&e, "ag1", META_EMAIL).as_deref(),
        Some("person@example.invalid")
    );
    assert_eq!(
        meta(&e, "cx1", META_EMAIL).as_deref(),
        Some("coder@example.invalid")
    );
    assert_eq!(meta(&e, "cc1", META_EMAIL), None);
    assert_eq!(
        meta(&e, "cc2", META_EMAIL).as_deref(),
        Some("kept@example.invalid")
    );
    // Idempotent.
    assert_eq!(
        pill_router_acp::backfill_emails_from_vault(&e.config, &e.db, &e.vault),
        0
    );
}

#[tokio::test]
async fn a_poll_with_a_paid_plan_ends_a_pending_plan() {
    use pill_router_acp::pollers::apply_poll_result;
    let e = ag_env(common::CLOSED_PORT_URL);
    let now = chrono::Utc::now();
    pill_router_acp::account_identity::mark_workspace_tier_pending(&e.db, "ag1", now).unwrap();
    assert!(pill_router_acp::account_identity::workspace_tier_pending(
        &e.db,
        "ag1",
        "free-tier",
        now
    ));
    assert!(!pill_router_acp::account_identity::workspace_tier_pending(
        &e.db, "ag1", PREMIUM, now
    ));
    let free = pill_router_acp::PollResult {
        plan_tier: Some("free-tier".into()),
        ..Default::default()
    };
    apply_poll_result(&e.pool, &e.db, &account(&e), &free).unwrap();
    assert!(meta(&e, "ag1", META_WORKSPACE_TIER_PENDING).is_some());
    let paid = pill_router_acp::PollResult {
        plan_tier: Some(PREMIUM.into()),
        ..Default::default()
    };
    apply_poll_result(&e.pool, &e.db, &account(&e), &paid).unwrap();
    assert_eq!(meta(&e, "ag1", META_WORKSPACE_TIER_PENDING), None);
    // A mark that ran out goes on the next poll, whatever it read.
    e.db.set_account_meta(
        "ag1",
        META_WORKSPACE_TIER_PENDING,
        &(now - chrono::Duration::seconds(1)).to_rfc3339(),
    )
    .unwrap();
    assert!(!pill_router_acp::account_identity::workspace_tier_pending(
        &e.db,
        "ag1",
        "free-tier",
        now
    ));
    apply_poll_result(&e.pool, &e.db, &account(&e), &free).unwrap();
    assert_eq!(meta(&e, "ag1", META_WORKSPACE_TIER_PENDING), None);
}

#[tokio::test]
async fn a_summary_without_gemini_and_no_probe_keeps_gemini_models_eligible() {
    use pill_router_acp::pollers::apply_poll_result;
    let (base, _token) = token_mock().await;
    let (cc_base, cc) = cloud_code_mock().await;
    let e = ag_env(&base);
    store(&e, "valid-at", "rt-1", expiring_in(3600));
    write_token_file(&e, &base, "valid-at", "rt-1", expiring_in(3600));
    set_token_project(&e, "p-1");
    // The ACP probe cannot fill the gap: its binary is missing.
    e.config
        .update(|c| {
            c.harness.binaries.insert(
                AG,
                HarnessBinary {
                    path: "pill-router-test-missing-antigravity-binary".into(),
                    args: vec![],
                },
            );
            Ok(())
        })
        .unwrap();
    // Google hid the "Gemini Models" group.
    cc.reply(
        SUMMARY_PATH,
        200,
        json!({"groups": [{"displayName": "Claude and GPT models", "buckets": [
            {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.8},
            {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 1}
        ]}]}),
    );
    let p = summary_poller(&e, &[&cc_base]);
    let r = p.poll(&account(&e), Some(&vault(&e))).await.unwrap();
    assert!(
        bucket_keys(&r).iter().all(|k| k.ends_with(":claude_gpt")),
        "{r:?}"
    );
    apply_poll_result(&e.pool, &e.db, &account(&e), &r).unwrap();
    let q = e.pool.quotas().get("ag1").expect("quota applied");
    let now = chrono::Utc::now();
    // Nothing says Gemini is missing: it stays routable.
    for model in ["gemini-4-flash", "gemini-4-neon-high"] {
        let el = q.eligibility(model, now);
        assert!(el.eligible, "{model}: {el:?}");
        assert_eq!(q.missing_family(model), None, "{model}");
    }
    assert!(q.eligibility("claude-opus-5-5", now).eligible);
}
