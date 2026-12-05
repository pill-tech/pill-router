//! Pre-spawn renewal of expired Antigravity access tokens (see
//! `HarnessManager::child`), against a local mock token endpoint.

mod common;

use axum::Json;
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::routing::post;
use common::{Env, env_with, mock_bin, serve};
use parking_lot::Mutex;
use pill_router_acp::credentials::load_vault_credential;
use pill_router_acp::harness::{ANTIGRAVITY_TOKEN_FILE, account_home};
use pill_router_acp::store_vault_credential;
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
