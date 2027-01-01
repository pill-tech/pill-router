//! `POST /v1/grants/antigravity` and its `/feedback` route, end to end
//! through the real router, against a local mock Google token endpoint.

mod common;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use chrono::{DateTime, Duration, Utc};
use common::{Resp, json_req, send};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use pill_router::app::{Services, bootstrap, build_router};
use pill_router_acp::antigravity_project::META_PROJECT_ID;
use pill_router_acp::credentials::load_vault_credential;
use pill_router_acp::harness::ANTIGRAVITY_TOKEN_FILE;
use pill_router_acp::{account_home, store_vault_credential};
use pill_router_core::config::ApiAuthMode;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{
    LockKind, ModelPoolRouter, ModelRoute, RouteTier, RoutingPriority, RoutingStrategy, TierTarget,
    account_key, account_model_key,
};
use pill_router_core::storage::NewApiKey;
use pill_router_core::usage_study::{
    LedgerKind, NewLedgerEntry, SOURCE_GRANT, SOURCE_ROUTER, lease_id,
};
use pill_router_core::{
    ConfigStore, Database, MasterKey, OAuthCredential, RouterConfig, SubscriptionProvider,
    system_clock,
};

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
const MODEL: &str = "ag/gemini-4-neon-high";
const IMAGE_MODEL: &str = "ag/gemini-image";
const CLIENT_SECRET: &str = "cfg-client-secret-must-not-leak";
const FILE_CLIENT_SECRET: &str = "file-client-secret-must-not-leak";
const GRANT: &str = "/v1/grants/antigravity";
const FEEDBACK: &str = "/v1/grants/antigravity/feedback";

fn refresh_of(id: &str) -> String {
    format!("refresh-secret-{id}-0123456789")
}

/// The access token the mock issues for `refresh` (never contains it).
fn fresh_from_refresh(refresh: &str) -> String {
    let id = refresh
        .strip_prefix("refresh-secret-")
        .and_then(|r| r.strip_suffix("-0123456789"))
        .unwrap_or("unknown");
    format!("fresh-access-{id}")
}

fn fresh_of(id: &str) -> String {
    fresh_from_refresh(&refresh_of(id))
}

/// The token [`H::feedback`] reports with when a test names none.
fn reported_token(id: &str) -> String {
    format!("reported-access-{id}")
}

fn access_of(id: &str) -> String {
    format!("access-{id}-valid")
}

const LOAD_PATH: &str = "/v1internal:loadCodeAssist";
const ONBOARD_PATH: &str = "/v1internal:onboardUser";
/// The project the Cloud Code mock names unless told otherwise.
const DISCOVERED: &str = "proj-discovered";

/// One recorded Cloud Code call: path, bearer token, body.
type CcCall = (String, String, Value);

/// Token endpoint mock: answers by refresh token (default: a fresh token),
/// recording the refresh token of every request. It also stands in for Cloud
/// Code (`loadCodeAssist` names [`DISCOVERED`] by default), answering per
/// `"<path> <access token>"`, then per path.
#[derive(Clone, Default)]
struct TokenMock {
    posts: Arc<Mutex<Vec<String>>>,
    /// While set, token answers wait (the request itself is recorded).
    held: Arc<tokio::sync::watch::Sender<bool>>,
    replies: Arc<Mutex<HashMap<String, (u16, Value)>>>,
    cc_calls: Arc<Mutex<Vec<CcCall>>>,
    cc_replies: Arc<Mutex<HashMap<String, (u16, Value)>>>,
    /// How long every Cloud Code answer waits.
    cc_delay: Arc<Mutex<std::time::Duration>>,
}

impl TokenMock {
    fn reply(&self, refresh: &str, status: u16, body: Value) {
        self.replies
            .lock()
            .insert(refresh.to_string(), (status, body));
    }
    fn posts(&self) -> Vec<String> {
        self.posts.lock().clone()
    }
    /// Answer Cloud Code `path` with `body` (for `token` only, when given).
    fn cc_reply(&self, path: &str, token: Option<&str>, status: u16, body: Value) {
        let key = match token {
            Some(t) => format!("{path} {t}"),
            None => path.to_string(),
        };
        self.cc_replies.lock().insert(key, (status, body));
    }
    fn cc_calls_to(&self, path: &str) -> Vec<CcCall> {
        self.cc_calls
            .lock()
            .iter()
            .filter(|c| c.0 == path)
            .cloned()
            .collect()
    }
}

async fn cloud_code(
    State(m): State<TokenMock>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    body: String,
) -> (StatusCode, axum::Json<Value>) {
    let path = uri.path().to_string();
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|a| a.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_string();
    let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    m.cc_calls.lock().push((path.clone(), token.clone(), body));
    let delay = *m.cc_delay.lock();
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let replies = m.cc_replies.lock();
    let (status, v) = replies
        .get(&format!("{path} {token}"))
        .or_else(|| replies.get(&path))
        .cloned()
        .unwrap_or_else(|| {
            if path == LOAD_PATH {
                (
                    200,
                    json!({"cloudaicompanionProject": DISCOVERED,
                           "currentTier": {"id": "free-tier"}}),
                )
            } else {
                (404, json!({"error": {"message": "not found"}}))
            }
        });
    (StatusCode::from_u16(status).unwrap(), axum::Json(v))
}

fn form_field(body: &str, key: &str) -> Option<String> {
    body.split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
}

async fn token_mock() -> (String, TokenMock) {
    let mock = TokenMock::default();
    let app = axum::Router::new()
        .route(
            "/token",
            post(|State(m): State<TokenMock>, body: String| async move {
                let refresh = form_field(&body, "refresh_token").unwrap_or_default();
                m.posts.lock().push(refresh.clone());
                let mut held = m.held.subscribe();
                held.wait_for(|h| !*h).await.unwrap();
                let (status, v) = m.replies.lock().get(&refresh).cloned().unwrap_or_else(|| {
                    (
                        200,
                        json!({
                            "access_token": fresh_from_refresh(&refresh),
                            "expires_in": 3599,
                            "token_type": "Bearer"
                        }),
                    )
                });
                (StatusCode::from_u16(status).unwrap(), axum::Json(v))
            }),
        )
        .route(LOAD_PATH, post(cloud_code))
        .route(ONBOARD_PATH, post(cloud_code))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), mock)
}

struct H {
    s: Services,
    app: axum::Router,
    mock: TokenMock,
    base: String,
    /// Accounts [`H::feedback`] stored a lease of.
    reported: Mutex<HashSet<String>>,
    _dir: tempfile::TempDir,
}

/// Router with Antigravity accounts `ag_ids` (priority in list order), one
/// Claude Code account `cc-1`, and an `ag/gemini-4-neon-high` route.
async fn harness(ag_ids: &[&str]) -> H {
    harness_with(ag_ids, "").await
}

/// [`harness`] with `extra` TOML (more routes) appended to the config.
async fn harness_with(ag_ids: &[&str], extra: &str) -> H {
    harness_seeded(ag_ids, extra, |_| {}).await
}

/// [`harness_with`] whose storage `seed` fills before the router starts, as
/// if it had run before (a restart).
async fn harness_seeded(ag_ids: &[&str], extra: &str, seed: impl FnOnce(&Database)) -> H {
    let (base, mock) = token_mock().await;
    let dir = tempfile::tempdir().unwrap();
    let mut accounts = String::new();
    for (i, id) in ag_ids.iter().enumerate() {
        let tier = if i == 0 {
            "plan_tier = \"ultra\"\nlabel = \"Alpha\"\n"
        } else {
            ""
        };
        accounts.push_str(&format!(
            "[[accounts]]\nid = \"{id}\"\nprovider = \"antigravity\"\npriority = {i}\n{tier}\n"
        ));
    }
    let text = format!(
        r#"
[server]
data_dir = {data:?}

[pollers]
enabled = false
anthropic_base_url = "http://127.0.0.1:9"
openai_base_url = "http://127.0.0.1:9"
antigravity_quota_base_url = "{base}"

[signin.antigravity]
token_url = "{base}/token"
client_id = "cfg-client"
client_secret = "{secret}"

{accounts}
[[accounts]]
id = "cc-1"
provider = "claude_code"

[[models]]
model = "{MODEL}"
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "antigravity" }}
{extra}
"#,
        data = dir.path().join("data").display().to_string(),
        secret = CLIENT_SECRET,
    );
    let path = dir.path().join("pill-router.toml");
    std::fs::write(&path, &text).unwrap();
    let data = dir.path().join("data");
    pill_router_core::layout::create_private_dir(&data).unwrap();
    // Dropped before the router opens the same directory.
    seed(&Database::open(&data).unwrap());
    let cfg = RouterConfig::load(&path).unwrap();
    let store = ConfigStore::new(cfg, Some(path)).unwrap();
    let s = bootstrap(store, system_clock(), Some(MasterKey::generate())).unwrap();
    let app = build_router(&s);
    H {
        s,
        app,
        mock,
        base,
        reported: Mutex::default(),
        _dir: dir,
    }
}

impl H {
    fn home(&self, id: &str) -> PathBuf {
        account_home(self.s.harness.data_dir(), AG, id)
    }

    /// Store `id`'s credential in the vault (access token expiring at `exp`).
    fn store(&self, id: &str, access: &str, exp: Option<DateTime<Utc>>) {
        let cred = OAuthCredential {
            access_token: access.into(),
            refresh_token: Some(refresh_of(id).into()),
            expires_at: exp,
            ..Default::default()
        };
        store_vault_credential(&self.s.db, &self.s.vault, id, &cred).unwrap();
    }

    fn store_cred(&self, id: &str, cred: &OAuthCredential) {
        store_vault_credential(&self.s.db, &self.s.vault, id, cred).unwrap();
    }

    /// Drop the home token file, so the next vault credential is the only copy.
    fn clear_home_token(&self, id: &str) {
        let _ = std::fs::remove_file(self.home(id).join(ANTIGRAVITY_TOKEN_FILE));
    }

    fn store_valid(&self, id: &str) {
        self.store(id, &access_of(id), Some(Utc::now() + Duration::hours(1)));
    }

    /// The home `acp_token.json` the harness would have, naming its issuing
    /// client (with a secret), its scopes and a project.
    fn write_token_file(&self, id: &str, access: &str, exp: DateTime<Utc>) {
        let path = self.home(id).join(ANTIGRAVITY_TOKEN_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = json!({
            "type": "authorized_user",
            "token": access,
            "access_token": access,
            "refresh_token": refresh_of(id),
            "token_uri": format!("{}/token", self.base),
            "client_id": "file-client",
            "client_secret": FILE_CLIENT_SECRET,
            "scopes": ["https://www.googleapis.com/auth/cloud-platform", "openid"],
            "project_id": "proj-123",
            "expiry": exp.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&body).unwrap()).unwrap();
    }

    fn token_file(&self, id: &str) -> Value {
        serde_json::from_slice(&std::fs::read(self.home(id).join(ANTIGRAVITY_TOKEN_FILE)).unwrap())
            .unwrap()
    }

    fn meta_project(&self, id: &str) -> Option<String> {
        self.s.db.account_meta(id, META_PROJECT_ID).unwrap()
    }

    async fn grant(&self, body: Value) -> Resp {
        send(&self.app, json_req("POST", GRANT, body, &[])).await
    }

    /// Store a lease of `id`'s `token` to API key `key` (`None`: the open
    /// data plane), its token expiring at `exp`, as a grant records it.
    fn store_lease(&self, id: &str, token: &str, key: Option<&str>, exp: DateTime<Utc>) {
        let mut e = NewLedgerEntry::new(Utc::now(), LedgerKind::Lease, SOURCE_GRANT, id);
        e.lease_id = Some(lease_id(token));
        e.api_key_id = key.map(Into::into);
        e.expires_at = Some(exp);
        self.s.db.insert_ledger_entry(&e).unwrap();
    }

    /// Post feedback as a caller holding a lease: a report that acts and
    /// names no `access_token` is sent with one leased for its account.
    async fn feedback(&self, mut body: Value) -> Resp {
        let acts = body["outcome"].as_str().is_some_and(|o| o != "usage");
        if let Some(id) = body["account_id"].as_str().map(str::to_string)
            && acts
            && body.get("access_token").is_none()
        {
            let token = reported_token(&id);
            if self.reported.lock().insert(id.clone()) {
                self.store_lease(&id, &token, None, Utc::now() + Duration::hours(1));
            }
            body["access_token"] = json!(token);
        }
        self.feedback_as_is(body).await
    }

    /// Post feedback exactly as given.
    async fn feedback_as_is(&self, body: Value) -> Resp {
        send(&self.app, json_req("POST", FEEDBACK, body, &[])).await
    }

    fn bound(&self, model: &str, session: &str) -> Option<String> {
        self.s
            .pool
            .affinity()
            .peek(model, session, Utc::now(), Duration::hours(1))
    }
}

/// No secret (refresh token, either client secret) anywhere in `r`.
fn assert_no_secrets(r: &Resp, ids: &[&str]) {
    for id in ids {
        assert!(
            !r.text.contains(&refresh_of(id)),
            "refresh token leaked: {}",
            r.text
        );
    }
    for s in [
        CLIENT_SECRET,
        FILE_CLIENT_SECRET,
        "refresh_token",
        "client_secret",
    ] {
        assert!(!r.text.contains(s), "`{s}` leaked: {}", r.text);
    }
}

#[tokio::test]
async fn grants_a_fresh_token_with_metadata_and_no_secrets() {
    let h = harness(&["ag-a", "ag-b"]).await;
    let exp = Utc::now() + Duration::hours(1);
    h.store("ag-a", &access_of("ag-a"), Some(exp));
    h.write_token_file("ag-a", &access_of("ag-a"), exp);
    h.store_valid("ag-b");

    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.headers["cache-control"], "no-store");
    let b = &r.body;
    assert_eq!(b["account_id"], "ag-a");
    assert_eq!(b["account_label"], "Alpha");
    assert_eq!(b["plan_tier"], "ultra");
    assert_eq!(b["access_token"], access_of("ag-a"));
    assert_eq!(b["token_type"], "Bearer");
    assert_eq!(b["token_uri"], format!("{}/token", h.base));
    assert_eq!(
        b["scopes"],
        json!(["https://www.googleapis.com/auth/cloud-platform", "openid"])
    );
    assert_eq!(b["project_id"], "proj-123");
    let ms = b["expires_at_ms"].as_i64().unwrap();
    assert!((ms - exp.timestamp_millis()).abs() < 1000, "{ms} vs {exp}");
    let at = DateTime::parse_from_rfc3339(b["expires_at"].as_str().unwrap()).unwrap();
    assert_eq!(at.timestamp(), ms / 1000);
    assert!(b["expires_at"].as_str().unwrap().ends_with('Z'));
    assert_no_secrets(&r, &["ag-a", "ag-b"]);
    // A valid token is handed out as is: no token endpoint call.
    assert!(h.mock.posts().is_empty());

    // The stored project is used: Cloud Code is not asked.
    assert!(h.mock.cc_calls.lock().is_empty());

    // A token file without scopes or project: scopes are omitted, label = id,
    // and the project is discovered with the account's token and persisted.
    let r = h.grant(json!({"exclude_accounts": ["ag-a"]})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-b");
    assert_eq!(r.body["account_label"], "ag-b");
    // Reconciliation writes the home token file naming the configured client.
    assert_eq!(r.body["token_uri"], format!("{}/token", h.base));
    for k in ["plan_tier", "scopes"] {
        assert!(r.body.get(k).is_none(), "{k}: {}", r.text);
    }
    assert_eq!(r.body["project_id"], DISCOVERED);
    let load = h.mock.cc_calls_to(LOAD_PATH);
    assert_eq!(load.len(), 1);
    assert_eq!(load[0].1, access_of("ag-b"));
    assert_eq!(load[0].2, json!({"metadata": {"ideType": "ANTIGRAVITY"}}));
    assert_eq!(h.token_file("ag-b")["project_id"], DISCOVERED);
    assert_eq!(h.meta_project("ag-b").as_deref(), Some(DISCOVERED));
    assert_no_secrets(&r, &["ag-a", "ag-b"]);

    // Persisted: the next grant asks Cloud Code nothing.
    let r = h.grant(json!({"exclude_accounts": ["ag-a"]})).await;
    assert_eq!(r.body["project_id"], DISCOVERED, "{}", r.text);
    assert_eq!(h.mock.cc_calls_to(LOAD_PATH).len(), 1);
}

#[tokio::test]
async fn expiring_token_is_renewed_and_persisted() {
    let h = harness(&["ag-a"]).await;
    // Inside the 5-minute refresh skew.
    h.store(
        "ag-a",
        "old-access",
        Some(Utc::now() + Duration::seconds(60)),
    );

    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let fresh = fresh_of("ag-a");
    assert_eq!(r.body["access_token"], fresh);
    let ms = r.body["expires_at_ms"].as_i64().unwrap();
    let want = (Utc::now() + Duration::seconds(3599)).timestamp_millis();
    assert!((ms - want).abs() < 10_000, "{ms} vs {want}");
    assert_eq!(h.mock.posts(), vec![refresh_of("ag-a")]);
    assert_no_secrets(&r, &["ag-a"]);

    // Persisted to the vault and the account home.
    let v = load_vault_credential(&h.s.db, &h.s.vault, AG, "ag-a")
        .unwrap()
        .unwrap();
    assert_eq!(v.access_token.expose(), fresh);
    let file = std::fs::read_to_string(h.home("ag-a").join(ANTIGRAVITY_TOKEN_FILE)).unwrap();
    assert!(file.contains(&fresh));

    // The renewed token is now handed out without another renewal.
    let r = h.grant(json!({})).await;
    assert_eq!(r.body["access_token"], fresh);
    assert_eq!(h.mock.posts().len(), 1);
}

#[tokio::test]
async fn token_without_expiry_is_renewed_once() {
    let h = harness(&["ag-a"]).await;
    h.store("ag-a", "no-expiry-access", None);
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["access_token"], fresh_of("ag-a"));
    assert!(r.body["expires_at_ms"].as_i64().is_some());
    assert_eq!(h.mock.posts().len(), 1);
}

#[tokio::test]
async fn needs_signin_fails_over_and_stays_locked() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store("ag-a", "old-a", Some(Utc::now() - Duration::minutes(5)));
    h.store_valid("ag-b");
    h.mock.reply(
        &refresh_of("ag-a"),
        401,
        json!({"error": "invalid_grant", "error_description": "Token has been expired or revoked."}),
    );

    let r = h.grant(json!({"model": MODEL, "session": "thr-1"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-b");
    assert_eq!(h.bound(MODEL, "thr-1").as_deref(), Some("acct:ag-b"));
    let lock =
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .expect("ag-a locked");
    assert_eq!(lock.kind, pill_router_core::routing::LockKind::Hard);
    assert_eq!(
        h.s.db.get_account("ag-a").unwrap().unwrap().status,
        "needs_signin"
    );

    // The next grant (no model: fallback scan) skips ag-a without spending
    // its refresh token again.
    let r = h.grant(json!({})).await;
    assert_eq!(r.body["account_id"], "ag-b");
    assert_eq!(h.mock.posts().len(), 1);
}

#[tokio::test]
async fn exclude_accounts_and_rate_limited_feedback_rotate() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");

    for body in [json!({}), json!({"model": MODEL})] {
        let r = h.grant(body.clone()).await;
        assert_eq!(r.body["account_id"], "ag-a", "{body}");
        let mut ex = body.clone();
        ex["exclude_accounts"] = json!(["ag-a"]);
        let r = h.grant(ex).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.body["account_id"], "ag-b", "{body}");
    }

    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "rate_limited", "retry_after_secs": 300, "reason": "quota exhausted"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.body,
        json!({"ok": true, "account_id": "ag-a", "locked": true})
    );
    let lock =
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .unwrap();
    let left = (lock.until - Utc::now()).num_seconds();
    assert!((290..=300).contains(&left), "{left}");

    for body in [json!({}), json!({"model": MODEL})] {
        let r = h.grant(body.clone()).await;
        assert_eq!(r.body["account_id"], "ag-b", "{body}");
    }
}

#[tokio::test]
async fn session_affinity_holds_then_rotates_after_rate_limit() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");

    // Fallback (no model): affinity namespace `antigravity`.
    let r = h.grant(json!({"session": "thr-1"})).await;
    assert_eq!(r.body["account_id"], "ag-a");
    assert_eq!(
        h.bound("antigravity", "thr-1").as_deref(),
        Some("acct:ag-a")
    );
    // ag-b now has more room, but the session sticks to healthy ag-a.
    let mut q = AccountQuota::new("ag-a", AG, Utc::now());
    q.buckets.push(QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
        50.0,
        Some(Utc::now() + Duration::hours(3)),
    ));
    h.s.pool.quotas().upsert(q);
    let r = h.grant(json!({"session": "thr-1"})).await;
    assert_eq!(r.body["account_id"], "ag-a");
    // A new session goes to the account with the most remaining quota.
    let r = h.grant(json!({"session": "thr-2"})).await;
    assert_eq!(r.body["account_id"], "ag-b");

    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "rate_limited", "session": "thr-1"}))
        .await;
    assert_eq!(r.body["locked"], true);
    assert_eq!(h.bound("antigravity", "thr-1"), None, "unbound");
    let r = h.grant(json!({"session": "thr-1"})).await;
    assert_eq!(r.body["account_id"], "ag-b");
    assert_eq!(
        h.bound("antigravity", "thr-1").as_deref(),
        Some("acct:ag-b")
    );

    // Routed model: affinity namespace is the canonical route model.
    let r = h.grant(json!({"model": MODEL, "session": "thr-9"})).await;
    assert_eq!(r.body["account_id"], "ag-b");
    let r = h.grant(json!({"model": MODEL, "session": "thr-9"})).await;
    assert_eq!(r.body["account_id"], "ag-b");
    assert_eq!(h.bound(MODEL, "thr-9").as_deref(), Some("acct:ag-b"));
    // Feedback for another session's binding leaves this one alone.
    h.feedback(json!({"account_id": "ag-b", "outcome": "ok", "model": MODEL, "session": "thr-9"}))
        .await;
    assert_eq!(h.bound(MODEL, "thr-9").as_deref(), Some("acct:ag-b"));
    h.s.pool.locks().clear(&account_key("ag-a"));
    let r = h
        .feedback(json!({"account_id": "ag-b", "outcome": "rate_limited", "model": MODEL, "session": "thr-9", "retry_after_secs": 30}))
        .await;
    assert_eq!(r.body["locked"], true);
    assert_eq!(h.bound(MODEL, "thr-9"), None);
    let r = h.grant(json!({"model": MODEL, "session": "thr-9"})).await;
    assert_eq!(r.body["account_id"], "ag-a");
    assert_eq!(h.bound(MODEL, "thr-9").as_deref(), Some("acct:ag-a"));
}

#[tokio::test]
async fn fallback_grants_skip_resting_accounts_and_follow_priority_bands() {
    let h = harness(&["ag-a", "ag-b", "ag-c"]).await;
    for id in ["ag-a", "ag-b", "ag-c"] {
        h.store_valid(id);
    }
    // A session on ag-a, then the operator rests ag-a.
    let r = h.grant(json!({"session": "thr-r"})).await;
    assert_eq!(r.body["account_id"], "ag-a", "{}", r.text);
    h.s.pool.priorities().set("ag-a", RoutingPriority::Rest);

    // Never leased, even though it is idle and has the most room; the
    // session bound to it unbinds and moves on.
    let r = h.grant(json!({})).await;
    assert_eq!(r.body["account_id"], "ag-b", "{}", r.text);
    let r = h.grant(json!({"session": "thr-r"})).await;
    assert_eq!(r.body["account_id"], "ag-b", "{}", r.text);
    assert_eq!(
        h.bound("antigravity", "thr-r").as_deref(),
        Some("acct:ag-b")
    );

    // The band comes before remaining quota: a use-first account with less
    // room beats a normal one with more, and save-for-last goes behind it.
    let mut q = AccountQuota::new("ag-c", AG, Utc::now());
    q.buckets.push(QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
        40.0,
        Some(Utc::now() + Duration::hours(3)),
    ));
    h.s.pool.quotas().upsert(q);
    h.s.pool.priorities().set("ag-c", RoutingPriority::UseFirst);
    let r = h.grant(json!({})).await;
    assert_eq!(r.body["account_id"], "ag-c", "{}", r.text);
    h.s.pool
        .priorities()
        .set("ag-c", RoutingPriority::SaveForLast);
    let r = h.grant(json!({})).await;
    assert_eq!(r.body["account_id"], "ag-b", "{}", r.text);
    let r = h.grant(json!({"exclude_accounts": ["ag-b"]})).await;
    assert_eq!(r.body["account_id"], "ag-c", "{}", r.text);

    // Only resting accounts left: no grant.
    let r = h.grant(json!({"exclude_accounts": ["ag-b", "ag-c"]})).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
}

#[tokio::test]
async fn admission_gates() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");

    // Non-object / malformed bodies.
    for body in ["[]", "\"x\"", "{not json", "42"] {
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(GRANT)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        let r = send(&h.app, req).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}: {}", r.text);
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(FEEDBACK)
            .body(axum::body::Body::from(body))
            .unwrap();
        assert_eq!(send(&h.app, req).await.status, StatusCode::BAD_REQUEST);
    }
    // Empty body = `{}`.
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(GRANT)
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(send(&h.app, req).await.status, StatusCode::OK);
    // Oversized body.
    let big = json!({"model": "x".repeat(70 * 1024)});
    let r = h.grant(big).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", r.text);

    // Feedback validation.
    for (body, status) in [
        (json!({"outcome": "ok"}), StatusCode::BAD_REQUEST),
        (json!({"account_id": "ag-a"}), StatusCode::BAD_REQUEST),
        (
            json!({"account_id": "ag-a", "outcome": "nope"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"account_id": "nobody", "outcome": "ok"}),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({"account_id": "cc-1", "outcome": "rate_limited"}),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({"account_id": "ag-a", "outcome": "ok"}),
            StatusCode::OK,
        ),
    ] {
        let r = h.feedback(body.clone()).await;
        assert_eq!(r.status, status, "{body}: {}", r.text);
    }
    assert!(
        h.s.pool
            .locks()
            .get(&account_key("cc-1"), Utc::now())
            .is_none()
    );

    // API keys on: missing / invalid keys are refused.
    h.s.config
        .update(|c| {
            c.auth.api = ApiAuthMode::ApiKeys;
            Ok(())
        })
        .unwrap();
    let (_, open) =
        h.s.db
            .create_api_key(&NewApiKey {
                name: "open".into(),
                ..Default::default()
            })
            .unwrap();
    let (_, narrow) =
        h.s.db
            .create_api_key(&NewApiKey {
                name: "narrow".into(),
                allowed_models: vec!["gpt-test".into()],
                ..Default::default()
            })
            .unwrap();
    for uri in [GRANT, FEEDBACK] {
        let body = json!({"account_id": "ag-a", "outcome": "ok"});
        let r = send(&h.app, json_req("POST", uri, body.clone(), &[])).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{uri}: {}", r.text);
        let r = send(
            &h.app,
            json_req(
                "POST",
                uri,
                body,
                &[("authorization", "Bearer pr-wrong-key")],
            ),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{uri}: {}", r.text);
    }
    let open_hdr = format!("Bearer {}", open.expose());
    let narrow_hdr = format!("Bearer {}", narrow.expose());
    let r = send(
        &h.app,
        json_req(
            "POST",
            GRANT,
            json!({"model": MODEL}),
            &[("authorization", &open_hdr)],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    // A key restricted to other models.
    let r = send(
        &h.app,
        json_req(
            "POST",
            GRANT,
            json!({"model": MODEL}),
            &[("authorization", &narrow_hdr)],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "model_not_allowed");
    assert!(!r.text.contains("access-ag-a"));
    let r = send(
        &h.app,
        json_req(
            "POST",
            GRANT,
            json!({"model": "gpt-test"}),
            &[("authorization", &narrow_hdr)],
        ),
    )
    .await;
    // Allowed, but no Antigravity tier serves it: a leased token would be
    // usable for any Antigravity model, so none is handed out.
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "model_not_allowed");
    assert!(!r.text.contains("access-ag-a"));

    // Unauthenticated data plane on an exposed bind: refused.
    h.s.config
        .update(|c| {
            c.auth.api = ApiAuthMode::None;
            Ok(())
        })
        .unwrap();
    h.s.auth.set_effective_bind("0.0.0.0:8317");
    for uri in [GRANT, FEEDBACK] {
        let r = send(
            &h.app,
            json_req(
                "POST",
                uri,
                json!({"account_id": "ag-a", "outcome": "ok"}),
                &[],
            ),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{uri}: {}", r.text);
        assert_eq!(r.body["error"]["type"], "permission_error");
        assert!(!r.text.contains("access-ag-a"));
    }
    // Explicit opt-in restores it.
    h.s.config
        .update(|c| {
            c.server.allow_insecure_remote = true;
            Ok(())
        })
        .unwrap();
    assert_eq!(h.grant(json!({})).await.status, StatusCode::OK);
}

#[tokio::test]
async fn all_rate_limited_is_429_with_retry_after() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    for (id, secs) in [("ag-a", 300), ("ag-b", 120)] {
        h.feedback(json!({"account_id": id, "outcome": "rate_limited", "retry_after_secs": secs}))
            .await;
    }
    for body in [json!({}), json!({"model": MODEL})] {
        let r = h.grant(body.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::TOO_MANY_REQUESTS,
            "{body}: {}",
            r.text
        );
        assert_eq!(r.body["error"]["type"], "rate_limit_error");
        let ra: i64 = r.headers["retry-after"].to_str().unwrap().parse().unwrap();
        assert!((110..=120).contains(&ra), "{ra}");
    }
    // Excluding the soonest-free account moves Retry-After to the other one.
    let r = h.grant(json!({"exclude_accounts": ["ag-b"]})).await;
    let ra: i64 = r.headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((290..=300).contains(&ra), "{ra}");
    // Retry-after is clamped to 24h.
    h.feedback(
        json!({"account_id": "ag-a", "outcome": "rate_limited", "retry_after_secs": 10_000_000}),
    )
    .await;
    let lock =
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .unwrap();
    assert!((lock.until - Utc::now()).num_seconds() <= 24 * 3600);
}

#[tokio::test]
async fn exhausted_quota_is_429_with_reset_time() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    let reset = Utc::now() + Duration::minutes(40);
    let mut q = AccountQuota::new("ag-a", AG, Utc::now());
    q.buckets.push(QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
        100.0,
        Some(reset),
    ));
    h.s.pool.quotas().upsert(q);
    for body in [json!({}), json!({"model": MODEL})] {
        let r = h.grant(body.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::TOO_MANY_REQUESTS,
            "{body}: {}",
            r.text
        );
        let ra: i64 = r.headers["retry-after"].to_str().unwrap().parse().unwrap();
        assert!((2390..=2400).contains(&ra), "{ra}");
    }
}

#[tokio::test]
async fn no_usable_account_is_503() {
    // No Antigravity account at all.
    let h = harness(&[]).await;
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "no_eligible_account");
    assert!(r.headers.get("retry-after").is_none());
    // The router's own 503: it answered, it is not down.
    assert_eq!(r.headers["x-pill-router-error"], "no_capacity");

    // Accounts without credentials, or needing sign-in: 503, not 429.
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store("ag-b", "old-b", Some(Utc::now() - Duration::minutes(1)));
    h.mock
        .reply(&refresh_of("ag-b"), 400, json!({"error": "invalid_grant"}));
    for body in [json!({}), json!({"model": MODEL})] {
        let r = h.grant(body.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{body}: {}",
            r.text
        );
        assert_eq!(r.body["error"]["type"], "no_eligible_account");
    }
    // Renewal was tried once; the hard lock and status then skip it.
    assert_eq!(h.mock.posts().len(), 1);
    assert_no_secrets(&h.grant(json!({})).await, &["ag-a", "ag-b"]);
}

#[tokio::test]
async fn stale_token_after_soft_renewal_failure_fails_over() {
    let h = harness(&["ag-a", "ag-b"]).await;
    // Expired; the token endpoint is down (500): renewal fails softly and
    // returns the old token, which must not be handed out.
    h.store("ag-a", "stale-a", Some(Utc::now() - Duration::seconds(5)));
    h.mock
        .reply(&refresh_of("ag-a"), 500, json!({"error": "backend"}));
    h.store_valid("ag-b");
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-b");
    assert!(!r.text.contains("stale-a"));
    let lock =
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .unwrap();
    assert_eq!(lock.kind, pill_router_core::routing::LockKind::Transient);

    // Alone, that is 503 (no rate limit), not 429.
    let r = h.grant(json!({"exclude_accounts": ["ag-b"]})).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
}

#[tokio::test]
async fn unauthorized_feedback_renews_or_locks() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let r = h.grant(json!({"session": "s"})).await;
    assert_eq!(r.body["account_id"], "ag-a");

    // An older token of the account: nothing is spent, nothing locked.
    h.store_lease(
        "ag-a",
        "not-the-current-one",
        None,
        Utc::now() + Duration::hours(1),
    );
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "unauthorized", "access_token": "not-the-current-one", "session": "s"}))
        .await;
    assert_eq!(r.body["locked"], false, "{}", r.text);
    assert!(h.mock.posts().is_empty());

    // The current token was rejected: renewed at once, stays usable.
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "unauthorized", "access_token": access_of("ag-a"), "session": "s"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["locked"], false);
    assert_no_secrets(&r, &["ag-a"]);
    let fresh = fresh_of("ag-a");
    let r = h.grant(json!({"session": "s"})).await;
    assert_eq!(r.body["access_token"], fresh);
    assert_eq!(h.bound("antigravity", "s").as_deref(), Some("acct:ag-a"));

    // The renewal itself is refused: hard lock, session unbound, rotation.
    h.mock
        .reply(&refresh_of("ag-a"), 401, json!({"error": "invalid_grant"}));
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "unauthorized", "access_token": fresh, "session": "s"}))
        .await;
    assert_eq!(r.body["locked"], true);
    assert_eq!(h.bound("antigravity", "s"), None);
    let r = h.grant(json!({"session": "s"})).await;
    assert_eq!(r.body["account_id"], "ag-b");

    // The renewal fails for now: a short lock.
    h.mock
        .reply(&refresh_of("ag-b"), 500, json!({"error": "backend"}));
    let r = h
        .feedback(json!({"account_id": "ag-b", "outcome": "unauthorized", "access_token": access_of("ag-b")}))
        .await;
    assert_eq!(r.body["locked"], true);
    let lock =
        h.s.pool
            .locks()
            .get(&account_key("ag-b"), Utc::now())
            .unwrap();
    assert!((lock.until - Utc::now()).num_seconds() <= 60);
}

#[tokio::test]
async fn token_file_without_token_uri_reports_google_default() {
    let h = harness(&["ag-a"]).await;
    let exp = Utc::now() + Duration::hours(1);
    h.store("ag-a", &access_of("ag-a"), Some(exp));
    // Same tokens as the vault, so reconciliation leaves the file alone.
    let path = h.home("ag-a").join(ANTIGRAVITY_TOKEN_FILE);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = json!({
        "type": "authorized_user",
        "token": access_of("ag-a"),
        "refresh_token": refresh_of("ag-a"),
        "expiry": exp.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        "scopes": "scope-a scope-b",
    });
    std::fs::write(&path, body.to_string()).unwrap();
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["token_uri"], "https://oauth2.googleapis.com/token");
    assert_eq!(r.body["scopes"], json!(["scope-a", "scope-b"]));
    assert_no_secrets(&r, &["ag-a"]);
}

/// Turn data-plane API keys on.
fn api_keys_on(h: &H) {
    h.s.config
        .update(|c| {
            c.auth.api = ApiAuthMode::ApiKeys;
            Ok(())
        })
        .unwrap();
}

/// A new API key's `Authorization` header value.
fn api_key(h: &H, name: &str, allowed: &[&str], rpm: Option<i64>) -> String {
    let (_, key) =
        h.s.db
            .create_api_key(&NewApiKey {
                name: name.into(),
                allowed_models: allowed.iter().map(|m| m.to_string()).collect(),
                rate_limit_rpm: rpm,
                ..Default::default()
            })
            .unwrap();
    format!("Bearer {}", key.expose())
}

async fn post_as(h: &H, uri: &str, body: Value, auth: &str) -> Resp {
    send(
        &h.app,
        json_req("POST", uri, body, &[("authorization", auth)]),
    )
    .await
}

#[tokio::test]
async fn restricted_keys_need_an_allowed_antigravity_model() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    api_keys_on(&h);
    let ag_key = api_key(&h, "ag", &[MODEL], None);
    let other_key = api_key(&h, "other", &["gpt-test"], None);
    let open_key = api_key(&h, "open", &[], None);

    for (auth, body) in [
        (&ag_key, json!({})),
        (&ag_key, json!({"session": "x"})),
        (&ag_key, json!({"model": "ag/other-model"})),
        (&other_key, json!({"model": "gpt-test"})),
        (&other_key, json!({"model": MODEL})),
        (&other_key, json!({})),
    ] {
        let r = post_as(&h, GRANT, body.clone(), auth).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{body}: {}", r.text);
        assert_eq!(r.body["error"]["type"], "model_not_allowed", "{body}");
        assert!(!r.text.contains("access-ag-a"));
    }
    let r = post_as(&h, GRANT, json!({"model": MODEL}), &ag_key).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["access_token"], access_of("ag-a"));
    // An unrestricted key may still ask without a model.
    let r = post_as(&h, GRANT, json!({}), &open_key).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
}

#[tokio::test]
async fn image_only_keys_get_no_grant() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    h.s.config
        .update(|c| {
            c.models.push(ModelRoute {
                model: IMAGE_MODEL.into(),
                aliases: vec![],
                display_name: None,
                context_window: None,
                image_generation: true,
                efforts: Vec::new(),
                default_effort: None,
                speeds: Vec::new(),
                default_speed: None,
                input_modalities: None,
                tiers: vec![RouteTier {
                    name: None,
                    strategy: RoutingStrategy::default(),
                    target: TierTarget::SubscriptionPool {
                        provider: AG,
                        accounts: vec![],
                        harness_model: None,
                    },
                }],
            });
            Ok(())
        })
        .unwrap();
    api_keys_on(&h);
    let image_variant = format!("{IMAGE_MODEL}-high");
    let open_key = api_key(&h, "open", &[], None);

    // A real lease, so feedback is refused for the model, not the token.
    let r = post_as(&h, GRANT, json!({"model": MODEL}), &open_key).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let token = r.body["access_token"].as_str().unwrap().to_string();

    // The image route by name, and an effort-variant name that would
    // otherwise resolve to it.
    for (name, says) in [
        (IMAGE_MODEL, "is an image model"),
        (
            image_variant.as_str(),
            "is not served by Antigravity accounts",
        ),
    ] {
        let key = api_key(&h, name, &[name], None);
        for body in [json!({"model": name}), json!({})] {
            let r = post_as(&h, GRANT, body.clone(), &key).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{body}: {}", r.text);
            assert_eq!(r.body["error"]["type"], "model_not_allowed", "{body}");
            assert!(!r.text.contains("access-ag-a"), "{}", r.text);
        }
        let r = post_as(&h, GRANT, json!({"model": name}), &key).await;
        assert!(r.text.contains(says), "{name}: {}", r.text);
        for body in [
            json!({"account_id": "ag-a", "outcome": "ok", "model": name}),
            json!({"account_id": "ag-a", "outcome": "rate_limited", "model": name, "access_token": token}),
        ] {
            let r = post_as(&h, FEEDBACK, body.clone(), &key).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{body}: {}", r.text);
            assert_eq!(r.body["error"]["type"], "model_not_allowed", "{body}");
        }
    }
    // Control: an effort variant of the chat route is still admitted, so the
    // refusals above come from the image rule.
    let chat_variant = MODEL.replace("-high", "-xhigh");
    let key = api_key(&h, "chat-variant", &[&chat_variant], None);
    let r = post_as(&h, GRANT, json!({"model": chat_variant}), &key).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    // The refused feedback locked nothing.
    assert!(
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .is_none()
    );
}

#[tokio::test]
async fn feedback_is_bound_to_the_lessee() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    api_keys_on(&h);
    let k1 = api_key(&h, "k1", &[MODEL], None);
    let k2 = api_key(&h, "k2", &[MODEL], None);
    let open = api_key(&h, "open", &[], None);

    let r = post_as(&h, GRANT, json!({"model": MODEL, "session": "s1"}), &k1).await;
    assert_eq!(r.body["account_id"], "ag-a", "{}", r.text);
    let t1 = r.body["access_token"].as_str().unwrap().to_string();

    let fb = |account: &str, token: Option<&str>, model: Option<&str>| {
        let mut b = json!({"account_id": account, "outcome": "rate_limited", "session": "s1"});
        if let Some(t) = token {
            b["access_token"] = json!(t);
        }
        if let Some(m) = model {
            b["model"] = json!(m);
        }
        b
    };
    let refused = [
        // Restricted key: no model, no token, forged token, wrong account,
        // another key's lease.
        (&k1, fb("ag-a", Some(&t1), None), "model_not_allowed"),
        (&k1, fb("ag-a", None, Some(MODEL)), "permission_error"),
        (
            &k1,
            fb("ag-a", Some("forged"), Some(MODEL)),
            "permission_error",
        ),
        (&k1, fb("ag-b", Some(&t1), Some(MODEL)), "permission_error"),
        (&k2, fb("ag-a", Some(&t1), Some(MODEL)), "permission_error"),
        // Unrestricted key: someone else's lease, no token, a token not
        // leased here.
        (&open, fb("ag-a", Some(&t1), None), "permission_error"),
        (&open, fb("ag-a", None, None), "permission_error"),
        (&open, fb("ag-a", Some("forged"), None), "permission_error"),
    ];
    for (auth, body, kind) in refused {
        let r = post_as(&h, FEEDBACK, body.clone(), auth).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{body}: {}", r.text);
        assert_eq!(r.body["error"]["type"], kind, "{body}");
    }
    // Nothing was locked or unbound by the refused calls.
    assert!(
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .is_none()
    );
    assert!(
        h.s.pool
            .locks()
            .get(&account_key("ag-b"), Utc::now())
            .is_none()
    );
    assert_eq!(h.bound(MODEL, "s1").as_deref(), Some("acct:ag-a"));

    // The lessee reporting on its own lease.
    let r = post_as(&h, FEEDBACK, fb("ag-a", Some(&t1), Some(MODEL)), &k1).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["locked"], true);
    assert_eq!(h.bound(MODEL, "s1"), None);
    let r = post_as(&h, GRANT, json!({"model": MODEL, "session": "s1"}), &k1).await;
    assert_eq!(r.body["account_id"], "ag-b");
}

#[tokio::test]
async fn unauthorized_feedback_renews_an_expiring_or_expired_token() {
    let h = harness(&["ag-a", "ag-b", "ag-c"]).await;
    for (id, token) in [
        ("ag-a", "expiring-a"),
        ("ag-b", "expired-b"),
        ("ag-c", "expired-c"),
    ] {
        h.store_lease(id, token, None, Utc::now() + Duration::seconds(60));
    }
    h.store(
        "ag-a",
        "expiring-a",
        Some(Utc::now() + Duration::seconds(60)),
    );
    let r = h
        .feedback(
            json!({"account_id": "ag-a", "outcome": "unauthorized", "access_token": "expiring-a"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["locked"], false, "{}", r.text);
    assert_eq!(h.mock.posts(), vec![refresh_of("ag-a")]);
    let v = load_vault_credential(&h.s.db, &h.s.vault, AG, "ag-a")
        .unwrap()
        .unwrap();
    assert_eq!(v.access_token.expose(), fresh_of("ag-a"));

    // Already expired: renewed too.
    h.store("ag-b", "expired-b", Some(Utc::now() - Duration::seconds(5)));
    let r = h
        .feedback(
            json!({"account_id": "ag-b", "outcome": "unauthorized", "access_token": "expired-b"}),
        )
        .await;
    assert_eq!(r.body["locked"], false, "{}", r.text);
    assert_eq!(h.mock.posts().len(), 2);

    // Renewal refused by Google: locked hard.
    h.store("ag-c", "expired-c", Some(Utc::now() - Duration::seconds(5)));
    h.mock
        .reply(&refresh_of("ag-c"), 401, json!({"error": "invalid_grant"}));
    let r = h
        .feedback(
            json!({"account_id": "ag-c", "outcome": "unauthorized", "access_token": "expired-c"}),
        )
        .await;
    assert_eq!(r.body["locked"], true);
    let lock =
        h.s.pool
            .locks()
            .get(&account_key("ag-c"), Utc::now())
            .unwrap();
    assert_eq!(lock.kind, pill_router_core::routing::LockKind::Hard);
}

#[tokio::test]
async fn concurrent_grants_renew_once() {
    let h = harness(&["ag-a"]).await;
    h.store("ag-a", "old-a", Some(Utc::now() + Duration::seconds(30)));
    let calls = (0..8).map(|i| h.grant(json!({"session": format!("s{i}")})));
    let rs = futures::future::join_all(calls).await;
    for r in &rs {
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.body["access_token"], fresh_of("ag-a"));
    }
    assert_eq!(h.mock.posts().len(), 1, "one refresh for 8 grants");
}

#[tokio::test]
async fn proxy_auth_hard_lock_is_503_but_quota_hard_lock_is_429() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    // What the proxy does on an upstream auth error: needs_signin flag plus a
    // 5-minute hard lock.
    h.s.pool
        .quotas()
        .upsert(AccountQuota::new("ag-a", AG, Utc::now()));
    h.s.pool.quotas().set_flags("ag-a", Some(true), None);
    h.s.pool.observe_rejection(
        &account_key("ag-a"),
        pill_router_core::routing::LockKind::Hard,
        Some(Duration::minutes(5)),
        None,
        "401 invalid authentication credentials",
    );
    for body in [json!({}), json!({"model": MODEL})] {
        let r = h.grant(body.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{body}: {}",
            r.text
        );
        assert!(r.headers.get("retry-after").is_none());
    }

    // A hard lock from quota exhaustion (no sign-in problem) is a rate limit.
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    h.s.pool.observe_rejection(
        &account_key("ag-a"),
        pill_router_core::routing::LockKind::Hard,
        None,
        None,
        "harness quota exhausted",
    );
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
    let ra: i64 = r.headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((3590..=3600).contains(&ra), "{ra}");
}

#[tokio::test]
async fn routed_grant_skips_blocked_db_status() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    for status in ["needs_signin", "disabled"] {
        h.s.db.set_account_status("ag-a", status, None).unwrap();
        for body in [json!({"model": MODEL}), json!({})] {
            let r = h.grant(body.clone()).await;
            assert_eq!(r.status, StatusCode::OK, "{status} {body}: {}", r.text);
            assert_eq!(r.body["account_id"], "ag-b", "{status} {body}");
        }
        // Alone, it is 503, not 429.
        let r = h
            .grant(json!({"model": MODEL, "exclude_accounts": ["ag-b"]}))
            .await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{status}: {}",
            r.text
        );
    }
    h.s.db.set_account_status("ag-a", "active", None).unwrap();
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.body["account_id"], "ag-a");
}

#[tokio::test]
async fn per_key_rpm_limit_applies_to_grants() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    api_keys_on(&h);
    let key = api_key(&h, "slow", &[], Some(2));
    for _ in 0..2 {
        let r = post_as(&h, GRANT, json!({}), &key).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    }
    let r = post_as(&h, GRANT, json!({}), &key).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "rate_limit_error");
    assert!(!r.text.contains("access-ag-a"));
}

#[tokio::test]
async fn grants_renew_fifteen_minutes_ahead() {
    let h = harness(&["ag-a"]).await;
    // Valid for 8 more minutes: past the harness skew, inside the grant skew.
    h.store("ag-a", "eight-min", Some(Utc::now() + Duration::minutes(8)));
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["access_token"], fresh_of("ag-a"));
    assert_eq!(h.mock.posts().len(), 1);

    // 20 minutes left: handed out as is by default ...
    h.clear_home_token("ag-a");
    h.store(
        "ag-a",
        "twenty-min",
        Some(Utc::now() + Duration::minutes(20)),
    );
    let r = h.grant(json!({})).await;
    assert_eq!(r.body["access_token"], "twenty-min");
    assert_eq!(h.mock.posts().len(), 1);
    // ... and renewed when the caller needs 30 minutes.
    let r = h.grant(json!({"min_validity_secs": 1800})).await;
    assert_eq!(r.body["access_token"], fresh_of("ag-a"));
    assert_eq!(h.mock.posts().len(), 2);
    // Out-of-range values are clamped (a token valid for 1h satisfies both).
    for v in [0, 999_999] {
        let r = h.grant(json!({"min_validity_secs": v})).await;
        assert_eq!(r.status, StatusCode::OK, "{v}: {}", r.text);
    }
    assert_eq!(h.mock.posts().len(), 2);
}

#[tokio::test]
async fn token_below_minimum_validity_is_not_granted() {
    let h = harness(&["ag-a", "ag-b"]).await;
    // 100 s left (< 120 s minimum) and the token endpoint is failing.
    h.store("ag-a", "short-a", Some(Utc::now() + Duration::seconds(100)));
    h.mock
        .reply(&refresh_of("ag-a"), 500, json!({"error": "backend"}));
    h.store_valid("ag-b");
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-b");
    assert!(!r.text.contains("short-a"));
    let ms = r.body["expires_at_ms"].as_i64().unwrap();
    assert!(ms > (Utc::now() + Duration::seconds(120)).timestamp_millis());
}

#[tokio::test]
async fn unrenewable_token_is_skipped_without_a_router_lock() {
    let h = harness(&["ag-a", "ag-b"]).await;
    // No refresh token and no expiry: the router cannot vouch for it.
    h.store_cred(
        "ag-a",
        &OAuthCredential {
            access_token: "bare-a".into(),
            ..Default::default()
        },
    );
    let r = h.grant(json!({"exclude_accounts": ["ag-b"]})).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert!(!r.text.contains("bare-a"));
    assert!(
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .is_none(),
        "no router-wide lock"
    );
    assert!(h.mock.posts().is_empty());
    h.store_valid("ag-b");
    let r = h.grant(json!({})).await;
    assert_eq!(r.body["account_id"], "ag-b");
}

#[tokio::test]
async fn input_hygiene() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    let long = "x".repeat(257);
    for body in [
        json!({"model": long}),
        json!({"session": long}),
        json!({"exclude_accounts": [long]}),
        json!({"exclude_accounts": "ag-a"}),
        json!({"min_validity_secs": -1}),
    ] {
        let r = h.grant(body.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}: {}", r.text);
        assert_eq!(r.body["error"]["type"], "invalid_request_error");
    }
    for body in [
        json!({"account_id": long, "outcome": "ok"}),
        json!({"account_id": "ag-a", "outcome": "ok", "session": long}),
        json!({"account_id": "ag-a", "outcome": "ok", "model": long}),
    ] {
        let r = h.feedback(body.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}: {}", r.text);
    }
    // 256 bytes is fine; `null` exclusions read as none.
    let ok = "y".repeat(256);
    let r = h
        .grant(json!({"session": ok, "exclude_accounts": null, "model": null}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-a");
}

const BANNER_31M: &str = "Usage Limit Reached\n\nYou have reached your current quota for this period. Your limit will reset in 31 minutes, 7 seconds.";
const BANNER_3D: &str = "Usage Limit Reached\n\nYou have reached your current quota for this period. Your limit will reset in 3 days, 59 minutes.";

impl H {
    /// Polled Gemini windows on `id`: 5h and 7d, both with room.
    fn seed_gemini(&self, id: &str, five_reset: Option<DateTime<Utc>>) {
        let mut q = AccountQuota::new(id, AG, Utc::now());
        q.buckets.push(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
            30.0,
            five_reset,
        ));
        q.buckets.push(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
            20.0,
            None,
        ));
        self.s.pool.quotas().upsert(q);
    }

    fn gemini(&self, id: &str, kind: BucketKind) -> QuotaBucket {
        self.s
            .pool
            .quotas()
            .get(id)
            .unwrap()
            .bucket(&BucketKey::scoped(kind, "gemini"))
            .cloned()
            .unwrap()
    }

    /// `id`'s lock: its kind, seconds left and reason.
    fn lock_of(&self, id: &str) -> (LockKind, i64, String) {
        let now = Utc::now();
        let lock = self.s.pool.locks().get(&account_key(id), now).unwrap();
        (lock.kind, (lock.until - now).num_seconds(), lock.reason)
    }
}

fn near(got: i64, want: i64) -> bool {
    (want - 15..=want).contains(&got)
}

#[tokio::test]
async fn rate_limited_feedback_with_a_quota_banner_hard_locks_until_the_reset() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let session = "sess-banner";
    let r = h.grant(json!({"model": MODEL, "session": session})).await;
    assert_eq!(r.body["account_id"], "ag-a");
    assert_eq!(h.bound(MODEL, session).as_deref(), Some("acct:ag-a"));
    // Polled after the grant, so the bound account keeps the session.
    h.seed_gemini("ag-a", None);

    let r = h
        .feedback(
            json!({"account_id": "ag-a", "outcome": "rate_limited", "model": MODEL,
            "session": session, "reason": BANNER_31M}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.body,
        json!({"ok": true, "account_id": "ag-a", "locked": true})
    );
    let (kind, left, reason) = h.lock_of("ag-a");
    assert_eq!(kind, LockKind::Hard);
    assert!(near(left, 1867), "{left}");
    assert!(reason.starts_with("grant:quota_exhausted"), "{reason}");
    let five = h.gemini("ag-a", BucketKind::FamilyFiveHour);
    assert_eq!(five.used_pct, 100.0);
    let reset_left = (five.resets_at.unwrap() - Utc::now()).num_seconds();
    assert!(near(reset_left, 1867), "{reset_left}");
    assert_eq!(h.gemini("ag-a", BucketKind::FamilySevenDay).used_pct, 20.0);
    assert_ne!(h.bound(MODEL, session).as_deref(), Some("acct:ag-a"));

    // The next grant rotates; once ag-b is limited too, 429 names ag-a's reset.
    let r = h.grant(json!({"model": MODEL, "session": session})).await;
    assert_eq!(r.body["account_id"], "ag-b");
    h.feedback(json!({"account_id": "ag-b", "outcome": "rate_limited", "reason": BANNER_3D}))
        .await;
    for body in [json!({}), json!({"model": MODEL})] {
        let r = h.grant(body.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::TOO_MANY_REQUESTS,
            "{body}: {}",
            r.text
        );
        assert_eq!(r.body["error"]["type"], "rate_limit_error");
        let ra: i64 = r.headers["retry-after"].to_str().unwrap().parse().unwrap();
        assert!((1850..=1868).contains(&ra), "{ra}");
    }
}

#[tokio::test]
async fn weekly_quota_banner_locks_for_days_and_marks_the_weekly_window() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    h.seed_gemini("ag-a", None);
    let r = h
        .feedback(
            json!({"account_id": "ag-a", "outcome": "rate_limited", "model": MODEL,
            "reason": BANNER_3D}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let want = 3 * 86_400 + 59 * 60;
    let (kind, left, _) = h.lock_of("ag-a");
    assert_eq!(kind, LockKind::Hard);
    assert!(near(left, want), "{left}: not clamped to 24h");
    let week = h.gemini("ag-a", BucketKind::FamilySevenDay);
    assert_eq!(week.used_pct, 100.0);
    assert!(near(
        (week.resets_at.unwrap() - Utc::now()).num_seconds(),
        want
    ));
    assert_eq!(h.gemini("ag-a", BucketKind::FamilyFiveHour).used_pct, 30.0);

    // A longer banner is capped at 7 days.
    h.feedback(json!({"account_id": "ag-a", "outcome": "rate_limited",
        "reason": "Usage Limit Reached\n\nYou have reached your current quota for this period. Your limit will reset in 12 days."}))
        .await;
    let (kind, left, _) = h.lock_of("ag-a");
    assert_eq!(kind, LockKind::Hard);
    assert!(near(left, 7 * 86_400), "{left}");
}

#[tokio::test]
async fn quota_exhausted_outcome_hard_locks_with_or_without_a_reset() {
    let h = harness(&["ag-a", "ag-b", "ag-c"]).await;
    for id in ["ag-a", "ag-b", "ag-c"] {
        h.store_valid(id);
    }

    // With `retry_after_secs`.
    h.seed_gemini("ag-a", None);
    let r = h
        .feedback(
            json!({"account_id": "ag-a", "outcome": "quota_exhausted", "model": MODEL,
            "retry_after_secs": 900}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.body,
        json!({"ok": true, "account_id": "ag-a", "locked": true})
    );
    let (kind, left, reason) = h.lock_of("ag-a");
    assert_eq!(kind, LockKind::Hard);
    assert!(near(left, 900), "{left}");
    assert_eq!(reason, "grant:quota_exhausted");
    let five = h.gemini("ag-a", BucketKind::FamilyFiveHour);
    assert_eq!(five.used_pct, 100.0);
    assert!(near(
        (five.resets_at.unwrap() - Utc::now()).num_seconds(),
        900
    ));

    // With reset text (no banner title needed for this outcome).
    h.seed_gemini("ag-b", None);
    h.feedback(
        json!({"account_id": "ag-b", "outcome": "quota_exhausted", "model": MODEL,
        "reason": "limit hit, resets in 2 hours"}),
    )
    .await;
    let (kind, left, _) = h.lock_of("ag-b");
    assert_eq!(kind, LockKind::Hard);
    assert!(near(left, 7200), "{left}");
    assert_eq!(h.gemini("ag-b", BucketKind::FamilyFiveHour).used_pct, 100.0);

    // With neither: a 1h hard lock; the window keeps its own future reset.
    let own = Utc::now() + Duration::hours(3);
    h.seed_gemini("ag-c", Some(own));
    h.feedback(json!({"account_id": "ag-c", "outcome": "quota_exhausted", "model": MODEL}))
        .await;
    let (kind, left, _) = h.lock_of("ag-c");
    assert_eq!(kind, LockKind::Hard);
    assert!(near(left, 3600), "{left}");
    let five = h.gemini("ag-c", BucketKind::FamilyFiveHour);
    assert_eq!(five.used_pct, 100.0);
    assert_eq!(five.resets_at, Some(own));

    // Without a model the lock still lands, and the one family the
    // Antigravity routes draw from is marked spent.
    h.s.pool.locks().clear(&account_key("ag-c"));
    h.seed_gemini("ag-c", None);
    h.feedback(json!({"account_id": "ag-c", "outcome": "quota_exhausted"}))
        .await;
    assert_eq!(h.lock_of("ag-c").0, LockKind::Hard);
    assert_eq!(h.gemini("ag-c", BucketKind::FamilyFiveHour).used_pct, 100.0);
}

#[tokio::test]
async fn long_reason_is_parsed_before_it_is_truncated() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    let reason = format!("{} reset in 45 minutes", "x".repeat(300));
    h.feedback(json!({"account_id": "ag-a", "outcome": "quota_exhausted", "reason": reason}))
        .await;
    let (kind, left, stored) = h.lock_of("ag-a");
    assert_eq!(kind, LockKind::Hard);
    assert!(near(left, 2700), "{left}");
    assert!(stored.chars().count() <= "grant:quota_exhausted: ".len() + 200);
    assert!(!stored.contains("45 minutes"), "{stored}");
}

#[tokio::test]
async fn explicit_retry_after_beats_the_reset_in_the_reason() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    h.seed_gemini("ag-a", None);
    h.feedback(
        json!({"account_id": "ag-a", "outcome": "rate_limited", "model": MODEL,
        "retry_after_secs": 600, "reason": BANNER_3D}),
    )
    .await;
    let (kind, left, _) = h.lock_of("ag-a");
    assert_eq!(kind, LockKind::Hard);
    assert!(near(left, 600), "{left}");
    // The lock follows the hint; the window follows the banner's own reset.
    let week = h.gemini("ag-a", BucketKind::FamilySevenDay);
    assert_eq!(week.used_pct, 100.0);
    let want = 3 * 86_400 + 59 * 60;
    let reset_left = (week.resets_at.unwrap() - Utc::now()).num_seconds();
    assert!(near(reset_left, want), "{reset_left}");
    let five = h.gemini("ag-a", BucketKind::FamilyFiveHour);
    assert_eq!(five.used_pct, 30.0);
    assert_eq!(five.resets_at, None);
}

#[tokio::test]
async fn short_retry_hint_never_reopens_a_window_spent_until_later() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    let polled = Utc::now() + Duration::hours(2);
    let mut q = AccountQuota::new("ag-a", AG, Utc::now());
    q.buckets.push(QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
        100.0,
        Some(polled),
    ));
    q.buckets.push(QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
        20.0,
        None,
    ));
    h.s.pool.quotas().upsert(q);
    let r = h
        .feedback(
            json!({"account_id": "ag-a", "outcome": "quota_exhausted", "model": MODEL,
            "retry_after_secs": 30}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let (kind, left, _) = h.lock_of("ag-a");
    assert_eq!(kind, LockKind::Hard);
    assert!(near(left, 30), "{left}");
    let five = h.gemini("ag-a", BucketKind::FamilyFiveHour);
    assert_eq!(five.used_pct, 100.0);
    assert_eq!(five.resets_at, Some(polled), "polled reset kept");
    assert!(five.exhausted_at(Utc::now() + Duration::minutes(5)));
    assert_eq!(h.gemini("ag-a", BucketKind::FamilySevenDay).used_pct, 20.0);
}

#[tokio::test]
async fn plain_rate_limit_stays_transient_and_capped_at_a_day() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    h.seed_gemini("ag-a", None);
    h.feedback(
        json!({"account_id": "ag-a", "outcome": "rate_limited", "model": MODEL,
        "reason": "429 too many requests, reset in 3 days"}),
    )
    .await;
    let (kind, left, reason) = h.lock_of("ag-a");
    assert_eq!(kind, LockKind::Transient);
    assert!(near(left, 24 * 3600), "{left}");
    assert!(reason.starts_with("grant:rate_limited"), "{reason}");
    assert_eq!(h.gemini("ag-a", BucketKind::FamilyFiveHour).used_pct, 30.0);
    assert_eq!(h.gemini("ag-a", BucketKind::FamilySevenDay).used_pct, 20.0);

    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "bogus"}))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.text.contains("quota_exhausted"), "{}", r.text);
}

// --- Served-family verdicts and effort-variant routes ---------------------

const BANNER_51M: &str = "Usage Limit Reached\n\nYou have reached your current quota for this period. Your limit will reset in 51 minutes, 9 seconds.";
const XHIGH: &str = "ag/gemini-4-neon-xhigh";
const BASE: &str = "ag/gemini-4-neon";

impl H {
    /// `id` as the live accounts report: both families, `gemini` at
    /// `gemini_used`% (5h window resetting at `reset`), `claude_gpt` idle.
    fn seed_families(&self, id: &str, gemini_used: f64, reset: DateTime<Utc>) {
        let mut q = AccountQuota::new(id, AG, Utc::now());
        for (kind, fam, used, at) in [
            (
                BucketKind::FamilyFiveHour,
                "gemini",
                gemini_used,
                Some(reset),
            ),
            (BucketKind::FamilySevenDay, "gemini", 20.0, None),
            (BucketKind::FamilyFiveHour, "claude_gpt", 0.0, None),
            (BucketKind::FamilySevenDay, "claude_gpt", 0.0, None),
        ] {
            q.buckets
                .push(QuotaBucket::new(BucketKey::scoped(kind, fam), used, at));
        }
        self.s.pool.quotas().upsert(q);
    }

    fn bucket_of(&self, id: &str, kind: BucketKind, fam: &str) -> QuotaBucket {
        self.s
            .pool
            .quotas()
            .get(id)
            .unwrap()
            .bucket(&BucketKey::scoped(kind, fam))
            .cloned()
            .unwrap()
    }
}

fn retry_after(r: &Resp) -> i64 {
    r.headers["retry-after"].to_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn idle_unrouted_family_never_masks_a_spent_gemini_account() {
    // ag-a has the higher priority and a fully idle `claude_gpt` family.
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let reset_a = Utc::now() + Duration::minutes(40);
    let reset_b = Utc::now() + Duration::minutes(90);
    h.seed_families("ag-a", 100.0, reset_a);
    h.seed_families("ag-b", 50.0, reset_b);
    for body in [
        json!({}),
        json!({"model": null}),
        json!({"session": "s-1"}),
        json!({"model": MODEL}),
    ] {
        let r = h.grant(body.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{body}: {}", r.text);
        assert_eq!(r.body["account_id"], "ag-b", "{body}");
    }

    // Both spent on Gemini: 429 at the soonest Gemini reset, not eligible
    // through the idle `claude_gpt` windows.
    h.seed_families("ag-b", 100.0, reset_b);
    for body in [json!({}), json!({"model": MODEL})] {
        let r = h.grant(body.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::TOO_MANY_REQUESTS,
            "{body}: {}",
            r.text
        );
        assert_eq!(r.body["error"]["type"], "rate_limit_error");
        let ra = retry_after(&r);
        assert!((2390..=2400).contains(&ra), "{body}: {ra}");
    }
    let r = h.grant(json!({"exclude_accounts": ["ag-a"]})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
    assert!((5390..=5400).contains(&retry_after(&r)));
}

#[tokio::test]
async fn idle_family_counts_when_a_route_serves_it() {
    // `claude_gpt` is routed on Antigravity too: its room is real.
    let h = harness_with(
        &["ag-a", "ag-b"],
        r#"
[[models]]
model = "ag/claude-opus-5-5"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "antigravity" }
"#,
    )
    .await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let reset = Utc::now() + Duration::minutes(40);
    h.seed_families("ag-a", 100.0, reset);
    h.seed_families("ag-b", 100.0, reset);
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-a");
    // Gemini itself stays spent on both.
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
    // A named Claude model sees only its own (idle) family.
    let r = h.grant(json!({"model": "ag/claude-opus-5-5"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);

    // Ranked by the tightest served family: ag-b, with Gemini room as well,
    // beats higher-priority ag-a, whose only room is the idle Claude family.
    h.seed_families("ag-b", 53.0, reset);
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-b");

    // Feedback without a model: two served families, so only the hard lock
    // lands; neither family is guessed at.
    h.seed_families("ag-b", 30.0, reset);
    h.feedback(json!({"account_id": "ag-b", "outcome": "quota_exhausted", "reason": BANNER_51M}))
        .await;
    assert_eq!(h.lock_of("ag-b").0, LockKind::Hard);
    let five = |fam| {
        h.bucket_of("ag-b", BucketKind::FamilyFiveHour, fam)
            .used_pct
    };
    assert_eq!(five("gemini"), 30.0);
    assert_eq!(five("claude_gpt"), 0.0);
}

#[tokio::test]
async fn quota_banner_without_a_model_hard_locks_and_rotates() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let later = Utc::now() + Duration::hours(3);
    h.seed_families("ag-a", 10.0, later);
    h.seed_families("ag-b", 50.0, later);
    let session = "sess-51m";
    let r = h.grant(json!({"session": session})).await;
    assert_eq!(r.body["account_id"], "ag-a");
    assert_eq!(
        h.bound("antigravity", session).as_deref(),
        Some("acct:ag-a")
    );

    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "quota_exhausted",
            "session": session, "reason": BANNER_51M}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.body,
        json!({"ok": true, "account_id": "ag-a", "locked": true})
    );
    let want = 51 * 60 + 9;
    let (kind, left, reason) = h.lock_of("ag-a");
    assert_eq!(kind, LockKind::Hard);
    assert!(near(left, want), "{left}");
    assert!(reason.starts_with("grant:quota_exhausted"), "{reason}");
    // The served family's 5h window is spent; its existing later reset is
    // kept, `claude_gpt` untouched.
    let five = h.bucket_of("ag-a", BucketKind::FamilyFiveHour, "gemini");
    assert_eq!(five.used_pct, 100.0);
    assert_eq!(five.resets_at, Some(later));
    assert_eq!(
        h.bucket_of("ag-a", BucketKind::FamilyFiveHour, "claude_gpt")
            .used_pct,
        0.0
    );
    assert_eq!(h.bound("antigravity", session), None, "unbound");

    // The very next grant, with or without the session or a model, is ag-b.
    for body in [
        json!({"session": session}),
        json!({}),
        json!({"model": MODEL}),
        json!({"model": XHIGH}),
    ] {
        let r = h.grant(body.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{body}: {}", r.text);
        assert_eq!(r.body["account_id"], "ag-b", "{body}");
    }
}

#[tokio::test]
async fn hard_lock_blocks_both_the_planned_and_the_fallback_paths() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    // No quota data at all: only the lock can keep ag-a out.
    h.feedback(json!({"account_id": "ag-a", "outcome": "quota_exhausted", "reason": BANNER_51M}))
        .await;
    assert_eq!(h.lock_of("ag-a").0, LockKind::Hard);
    for body in [
        json!({}),
        json!({"model": MODEL}),
        json!({"model": XHIGH}),
        json!({"model": BASE}),
        json!({"model": "gemini-4-neon-xhigh"}),
    ] {
        let r = h.grant(body.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{body}: {}", r.text);
        assert_eq!(r.body["account_id"], "ag-b", "{body}");
        let r = h
            .grant(json!({"model": body["model"], "exclude_accounts": ["ag-b"]}))
            .await;
        assert_eq!(
            r.status,
            StatusCode::TOO_MANY_REQUESTS,
            "{body}: {}",
            r.text
        );
        assert!(near(retry_after(&r), 51 * 60 + 10), "{body}");
    }
}

#[tokio::test]
async fn effort_variants_and_the_base_model_use_the_configured_route() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let reset = Utc::now() + Duration::minutes(40);
    h.seed_families("ag-a", 100.0, reset);
    h.seed_families("ag-b", 50.0, reset);
    // Planned on the sibling route: spent ag-a is skipped, the session binds
    // in the route's namespace.
    for (m, sess) in [(XHIGH, "v-1"), (BASE, "v-2")] {
        let r = h.grant(json!({"model": m, "session": sess})).await;
        assert_eq!(r.status, StatusCode::OK, "{m}: {}", r.text);
        assert_eq!(r.body["account_id"], "ag-b", "{m}");
        assert_eq!(h.bound(MODEL, sess).as_deref(), Some("acct:ag-b"), "{m}");
    }

    // Feedback naming a variant marks the Gemini window and unbinds.
    let r = h
        .feedback(
            json!({"account_id": "ag-b", "outcome": "quota_exhausted", "model": XHIGH,
            "session": "v-1", "reason": BANNER_51M}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(h.lock_of("ag-b").0, LockKind::Hard);
    let five = h.bucket_of("ag-b", BucketKind::FamilyFiveHour, "gemini");
    assert_eq!(five.used_pct, 100.0);
    assert!(near(
        (five.resets_at.unwrap() - Utc::now()).num_seconds(),
        51 * 60 + 9
    ));
    assert_eq!(h.bound(MODEL, "v-1"), None);
    // Every account spent: 429 at the soonest reset (ag-a's 40m window).
    for m in [XHIGH, BASE, MODEL] {
        let r = h.grant(json!({"model": m})).await;
        assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{m}: {}", r.text);
        assert!((2390..=2400).contains(&retry_after(&r)), "{m}");
    }

    // A base model without any routed sibling is marked through its own
    // family (unrestricted keys only).
    h.seed_families("ag-a", 0.0, reset);
    h.s.pool.locks().clear(&account_key("ag-a"));
    h.feedback(json!({"account_id": "ag-a", "outcome": "quota_exhausted",
        "model": "gemini-4-neon", "reason": BANNER_51M}))
        .await;
    assert_eq!(
        h.bucket_of("ag-a", BucketKind::FamilyFiveHour, "gemini")
            .used_pct,
        100.0
    );
}

#[tokio::test]
async fn restricted_keys_stay_strict_for_effort_variants() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    api_keys_on(&h);
    let route_key = api_key(&h, "route", &[MODEL], None);
    let xhigh_key = api_key(&h, "xhigh", &[XHIGH], None);
    let stray_key = api_key(
        &h,
        "stray",
        &["ag/gemini-4-neonx-high", "ag/other-high"],
        None,
    );

    // Each key gets only the exact names it allows, and only when an
    // Antigravity route (or a sibling effort of one) serves them.
    for (auth, m) in [
        (&route_key, XHIGH),
        (&route_key, BASE),
        (&xhigh_key, MODEL),
        (&xhigh_key, BASE),
        (&stray_key, "ag/gemini-4-neonx-high"),
        (&stray_key, "ag/other-high"),
    ] {
        let r = post_as(&h, GRANT, json!({"model": m}), auth).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{m}: {}", r.text);
        assert_eq!(r.body["error"]["type"], "model_not_allowed", "{m}");
    }
    for (auth, m) in [(&route_key, MODEL), (&xhigh_key, XHIGH)] {
        let r = post_as(&h, GRANT, json!({"model": m}), auth).await;
        assert_eq!(r.status, StatusCode::OK, "{m}: {}", r.text);
        assert_eq!(r.body["account_id"], "ag-a");
    }
}

#[tokio::test]
async fn served_families_are_judged_per_account() {
    // Claude is routed on ag-a only: ag-b's idle `claude_gpt` is not served.
    let h = harness_with(
        &["ag-a", "ag-b"],
        r#"
[[models]]
model = "ag/claude-opus-5-5"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "antigravity", accounts = ["ag-a"] }
"#,
    )
    .await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let reset = Utc::now() + Duration::minutes(40);
    h.seed_families("ag-a", 50.0, reset);
    h.seed_families("ag-b", 100.0, reset);
    // ag-b has lower priority but would read 100% through `claude_gpt` if
    // every route's families counted for every account.
    for body in [json!({}), json!({"exclude_accounts": []})] {
        let r = h.grant(body.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{body}: {}", r.text);
        assert_eq!(r.body["account_id"], "ag-a", "{body}");
    }
    let r = h.grant(json!({"exclude_accounts": ["ag-a"]})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
    assert!((2390..=2400).contains(&retry_after(&r)));

    // Model-less quota feedback on ag-b: one served family (Gemini) there.
    h.seed_families("ag-b", 30.0, reset);
    h.feedback(json!({"account_id": "ag-b", "outcome": "quota_exhausted", "reason": BANNER_51M}))
        .await;
    assert_eq!(
        h.bucket_of("ag-b", BucketKind::FamilyFiveHour, "gemini")
            .used_pct,
        100.0
    );
    assert_eq!(
        h.bucket_of("ag-b", BucketKind::FamilyFiveHour, "claude_gpt")
            .used_pct,
        0.0
    );
}

#[tokio::test]
async fn variant_lookup_prefers_the_base_route_and_its_aliases() {
    let h = harness_with(
        &["ag-a", "ag-b"],
        r#"
[[models]]
model = "ag/gemini-5-low"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "antigravity", accounts = ["ag-a"] }

[[models]]
model = "ag/gemini-5"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "antigravity", accounts = ["ag-b"] }

[[models]]
model = "ag/gemini-6-flash"
aliases = ["ag/gemini-6-medium"]
[[models.tiers]]
target = { kind = "subscription_pool", provider = "antigravity", accounts = ["ag-b"] }
"#,
    )
    .await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    // `ag/gemini-5-xhigh`: the base route (ag-b only) wins over the earlier
    // `-low` sibling (ag-a only).
    let r = h
        .grant(json!({"model": "ag/gemini-5-xhigh", "session": "b-1"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-b");
    assert_eq!(h.bound("ag/gemini-5", "b-1").as_deref(), Some("acct:ag-b"));
    // A sibling matched through an alias.
    let r = h
        .grant(json!({"model": "ag/gemini-6-high", "session": "b-2"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-b");
    assert_eq!(
        h.bound("ag/gemini-6-flash", "b-2").as_deref(),
        Some("acct:ag-b")
    );
}

// ---- Cloud Code project (`project_id`) ----

#[tokio::test]
async fn grant_copies_a_meta_only_project_into_the_token_file() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    // A sign-in recorded the project before the account home existed.
    h.s.db
        .set_account_meta("ag-a", META_PROJECT_ID, "proj-from-signin")
        .unwrap();
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["project_id"], "proj-from-signin");
    assert!(h.mock.cc_calls.lock().is_empty(), "no discovery needed");
    assert_eq!(h.token_file("ag-a")["project_id"], "proj-from-signin");

    // A renewal that rewrites the token file keeps the project.
    h.clear_home_token("ag-a");
    h.store(
        "ag-a",
        "old-access",
        Some(Utc::now() + Duration::seconds(60)),
    );
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["access_token"], fresh_of("ag-a"));
    assert_eq!(r.body["project_id"], "proj-from-signin");
    assert_eq!(h.token_file("ag-a")["project_id"], "proj-from-signin");
    assert!(h.mock.cc_calls.lock().is_empty());
}

#[tokio::test]
async fn grant_onboards_an_account_cloud_code_has_no_project_for() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    h.mock.cc_reply(
        LOAD_PATH,
        None,
        200,
        json!({"allowedTiers": [{"id": "standard-tier"}, {"id": "free-tier", "isDefault": true}]}),
    );
    h.mock.cc_reply(
        ONBOARD_PATH,
        None,
        200,
        json!({"name": "operations/1", "done": true,
               "response": {"cloudaicompanionProject": {"id": "proj-onboarded", "name": "x"}}}),
    );
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["project_id"], "proj-onboarded");
    let onboard = h.mock.cc_calls_to(ONBOARD_PATH);
    assert_eq!(onboard.len(), 1);
    assert_eq!(onboard[0].1, access_of("ag-a"));
    assert_eq!(
        onboard[0].2,
        json!({"tierId": "free-tier", "metadata": {"ideType": "ANTIGRAVITY"}})
    );
    assert_eq!(h.meta_project("ag-a").as_deref(), Some("proj-onboarded"));
    assert_eq!(h.token_file("ag-a")["project_id"], "proj-onboarded");
}

#[tokio::test]
async fn grant_never_hands_out_a_project_less_token() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    // Cloud Code has no project for ag-a, which is already on a plan (so it
    // is never onboarded).
    let a = access_of("ag-a");
    h.mock.cc_reply(
        LOAD_PATH,
        Some(&a),
        200,
        json!({"currentTier": {"id": "free-tier"}}),
    );
    h.mock.cc_reply(
        ONBOARD_PATH,
        Some(&a),
        200,
        json!({"done": true, "response": {}}),
    );

    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-b");
    assert_eq!(r.body["project_id"], DISCOVERED);
    // ag-a is out until it signs in again, with a clear (non-secret) reason.
    let row = h.s.db.get_account("ag-a").unwrap().unwrap();
    assert_eq!(row.status, "needs_signin");
    assert!(
        row.last_error
            .as_deref()
            .unwrap()
            .contains("Google has not set up a project"),
        "{row:?}"
    );
    let lock =
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .expect("ag-a is locked");
    assert_eq!(lock.kind, LockKind::Hard);
    assert!(lock.reason.contains("no Cloud Code project"), "{lock:?}");
    assert_no_secrets(&r, &["ag-a", "ag-b"]);

    // Alone, it is refused outright: 503, never a grant without a project.
    let r = h.grant(json!({"exclude_accounts": ["ag-b"]})).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert!(r.body.get("access_token").is_none());
}

#[tokio::test]
async fn grant_skips_an_account_whose_project_is_unknown_for_now() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    h.mock.cc_reply(
        LOAD_PATH,
        None,
        503,
        json!({"error": {"message": "backend"}}),
    );
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert!(r.body.get("access_token").is_none());
    assert!(
        r.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("known project"),
        "{}",
        r.text
    );
    // A transient failure neither locks the account nor asks for a sign-in.
    assert!(
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .is_none()
    );
    assert_ne!(
        h.s.db.get_account("ag-a").unwrap().unwrap().status,
        "needs_signin"
    );
    assert!(h.meta_project("ag-a").is_none());

    assert_eq!(h.mock.cc_calls_to(LOAD_PATH).len(), 1);

    // Cloud Code is back, but grants wait out the failure: no new lookup.
    h.mock.cc_replies.lock().clear();
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert_eq!(h.mock.cc_calls_to(LOAD_PATH).len(), 1);

    // A new sign-in (another grant) ends the wait: discovered and persisted.
    let cred = OAuthCredential {
        access_token: "access-ag-a-resigned".into(),
        refresh_token: Some("refresh-secret-ag-a-2-0123456789".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..Default::default()
    };
    h.store_cred("ag-a", &cred);
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["project_id"], DISCOVERED);
    assert_eq!(h.meta_project("ag-a").as_deref(), Some(DISCOVERED));
    assert_eq!(h.mock.cc_calls_to(LOAD_PATH).len(), 2);
}

#[tokio::test]
async fn a_stored_project_ends_the_grant_wait_at_once() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    h.mock.cc_reply(
        LOAD_PATH,
        None,
        503,
        json!({"error": {"message": "backend"}}),
    );
    assert_eq!(
        h.grant(json!({})).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    // A poll (or sign-in) records the project meanwhile.
    h.s.db
        .set_account_meta("ag-a", META_PROJECT_ID, "proj-from-poll")
        .unwrap();
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["project_id"], "proj-from-poll");
    assert_eq!(h.mock.cc_calls_to(LOAD_PATH).len(), 1);
}

#[tokio::test]
async fn switched_off_grants_never_call_cloud_code() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.s.config
        .update(|c| {
            c.pollers.antigravity_quota_summary = false;
            Ok(())
        })
        .unwrap();
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    // ag-a has no stored project: skipped, with no lock and no sign-in ask.
    h.s.db
        .set_account_meta("ag-b", META_PROJECT_ID, "proj-b")
        .unwrap();
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-b");
    assert_eq!(r.body["project_id"], "proj-b");
    assert!(
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .is_none()
    );
    assert_ne!(
        h.s.db.get_account("ag-a").unwrap().unwrap().status,
        "needs_signin"
    );
    // Alone: 503, never a grant without a project.
    let r = h.grant(json!({"exclude_accounts": ["ag-b"]})).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert!(r.body.get("access_token").is_none());
    assert!(h.mock.cc_calls.lock().is_empty(), "no Cloud Code call");
}

#[tokio::test]
async fn concurrent_grants_share_one_project_lookup() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    *h.mock.cc_delay.lock() = std::time::Duration::from_millis(300);
    let (x, y, z) = tokio::join!(h.grant(json!({})), h.grant(json!({})), h.grant(json!({})));
    for r in [x, y, z] {
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.body["project_id"], DISCOVERED);
    }
    assert_eq!(h.mock.cc_calls_to(LOAD_PATH).len(), 1);
}

#[tokio::test]
async fn grant_validation_is_flagged_like_a_poll() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    h.mock.cc_reply(
        LOAD_PATH,
        None,
        403,
        json!({"error": {"code": 403, "message": "VALIDATION_REQUIRED: verify your account"}}),
    );
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    let row = h.s.db.get_account("ag-a").unwrap().unwrap();
    assert_eq!(row.status, "validation_required");
    assert!(row.last_error.unwrap().contains("verify"));
    assert!(h.s.pool.quotas().get("ag-a").unwrap().validation_required);
    // No sign-in lock: verifying the account is what helps.
    assert!(
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .is_none()
    );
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

/// A poll applied while a grant flags the account is kept.
#[tokio::test(flavor = "multi_thread")]
async fn grant_validation_loses_no_poll() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    h.mock.cc_reply(
        LOAD_PATH,
        None,
        403,
        json!({"error": {"code": 403, "message": "VALIDATION_REQUIRED: verify your account"}}),
    );
    let done = Arc::new(AtomicBool::new(false));
    let polls = poll_nonstop(h.s.pool.clone(), "ag-a", done.clone());
    for _ in 0..100 {
        h.s.pool.quotas().set_flags("ag-a", None, Some(false));
        h.s.db.set_account_status("ag-a", "active", None).unwrap();
        let r = h.grant(json!({})).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
        assert!(h.s.pool.quotas().get("ag-a").unwrap().validation_required);
    }
    done.store(true, Ordering::Relaxed);
    assert_eq!(polls.join().unwrap(), 0);
}

const VERIFY_BANNER: &str = "Verify your account to continue.\n\nVerify your account: https://accounts.google.com/v3/signin/continue?plt=FAKEPLTTOKEN&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini";

/// No stored status, lock reason, recorded error or activity event holds a
/// sign-in token.
fn assert_no_plt(h: &H) {
    for r in h.s.db.list_accounts().unwrap() {
        let le = r.last_error.unwrap_or_default();
        assert!(!le.contains("FAKEPLTTOKEN"), "{le}");
    }
    for e in h.s.db.recent_errors(100).unwrap() {
        assert!(!e.message.contains("FAKEPLTTOKEN"), "{e:?}");
    }
    for id in ["ag-a", "ag-b"] {
        if let Some(l) = h.s.pool.locks().get(&account_key(id), Utc::now()) {
            assert!(!l.reason.contains("FAKEPLTTOKEN"), "{l:?}");
        }
    }
    let events =
        h.s.db
            .query_activity_events(&pill_router_core::events::ActivityQuery::default())
            .unwrap()
            .events;
    for ev in events {
        let text = serde_json::to_string(&ev).unwrap();
        assert!(!text.contains("FAKEPLTTOKEN"), "{text}");
    }
}

#[tokio::test]
async fn validation_required_feedback_flags_unbinds_and_rotates() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    for body in [
        json!({"session": "v1"}),
        json!({"model": MODEL, "session": "v2"}),
    ] {
        let r = h.grant(body.clone()).await;
        assert_eq!(r.body["account_id"], "ag-a", "{body}: {}", r.text);
    }
    assert_eq!(h.bound("antigravity", "v1").as_deref(), Some("acct:ag-a"));
    assert_eq!(h.bound(MODEL, "v2").as_deref(), Some("acct:ag-a"));

    let r = h
        .feedback(json!({
            "account_id": "ag-a",
            "outcome": "validation_required",
            "model": MODEL,
            "session": "v2",
            "reason": VERIFY_BANNER,
        }))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.body,
        json!({"ok": true, "account_id": "ag-a", "locked": false, "validation_required": true})
    );
    assert!(!r.text.contains("FAKEPLTTOKEN"), "{}", r.text);
    // Flagged as a poll would flag it, with a fixed reason.
    assert!(h.s.pool.quotas().get("ag-a").unwrap().validation_required);
    let row = h.s.db.get_account("ag-a").unwrap().unwrap();
    assert_eq!(row.status, "validation_required");
    assert_eq!(
        row.last_error.as_deref(),
        Some("Google account verification required")
    );
    assert_no_plt(&h);
    // The reporting session's binding is gone; the next grants rotate away
    // on both the routed and the fallback paths, sessions included.
    assert_eq!(h.bound(MODEL, "v2"), None);
    for body in [
        json!({}),
        json!({"model": MODEL}),
        json!({"session": "v1"}),
        json!({"model": MODEL, "session": "v2"}),
    ] {
        let r = h.grant(body.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{body}: {}", r.text);
        assert_eq!(r.body["account_id"], "ag-b", "{body}");
    }
    assert_eq!(h.bound(MODEL, "v2").as_deref(), Some("acct:ag-b"));

    // With ag-b flagged too, nothing is left: a clean 503, not a rate limit.
    let r = h
        .feedback(json!({"account_id": "ag-b", "outcome": "validation_required"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["validation_required"], true);
    assert_eq!(
        h.s.db
            .get_account("ag-b")
            .unwrap()
            .unwrap()
            .last_error
            .as_deref(),
        Some("Google account verification required")
    );
    for body in [json!({}), json!({"model": MODEL})] {
        let r = h.grant(body.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{body}: {}",
            r.text
        );
    }
}

#[tokio::test]
async fn validation_required_feedback_sanitizes_its_reason() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    // A free-form reason keeps its words but never a link's query string.
    let r = h
        .feedback(json!({
            "account_id": "ag-a",
            "outcome": "validation_required",
            "reason": "google asked to verify at https://accounts.google.com/v3/signin/continue?plt=FAKEPLTTOKEN&x=1 (plt=FAKEPLTTOKEN)",
        }))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let le =
        h.s.db
            .get_account("ag-a")
            .unwrap()
            .unwrap()
            .last_error
            .unwrap();
    assert!(
        le.starts_with("Google account verification required: google asked to verify at https://accounts.google.com/v3/signin/continue?[redacted]"),
        "{le}"
    );
    assert!(le.ends_with("(plt=[redacted])"), "{le}");
    assert_no_plt(&h);

    // The banner filed under another outcome still means verification:
    // flagged (no rate-limit lock, no token renewal) with the fixed reason.
    for outcome in ["rate_limited", "unauthorized", "quota_exhausted"] {
        let r = h
            .feedback(json!({"account_id": "ag-b", "outcome": outcome, "reason": VERIFY_BANNER}))
            .await;
        assert_eq!(r.status, StatusCode::OK, "{outcome}: {}", r.text);
        assert_eq!(r.body["validation_required"], true, "{outcome}");
        assert_eq!(r.body["locked"], false, "{outcome}");
        let row = h.s.db.get_account("ag-b").unwrap().unwrap();
        assert_eq!(row.status, "validation_required", "{outcome}");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Google account verification required")
        );
        assert_no_plt(&h);
    }
    // Every other reason is redacted the same way, whatever the outcome.
    h.s.pool.locks().clear(&account_key("ag-a"));
    let r = h
        .feedback(json!({
            "account_id": "ag-a",
            "outcome": "rate_limited",
            "reason": "slow down, see https://example.com/x?plt=FAKEPLTTOKEN",
        }))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.body.get("validation_required").is_none(), "{}", r.text);
    assert_no_plt(&h);
}

#[tokio::test]
async fn validation_required_feedback_is_bound_to_the_lessee() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    api_keys_on(&h);
    let k1 = api_key(&h, "k1", &[MODEL], None);
    let k2 = api_key(&h, "k2", &[MODEL], None);
    let open = api_key(&h, "open", &[], None);
    let r = post_as(&h, GRANT, json!({"model": MODEL, "session": "s1"}), &k1).await;
    assert_eq!(r.body["account_id"], "ag-a", "{}", r.text);
    let t1 = r.body["access_token"].as_str().unwrap().to_string();

    let fb = |account: &str, token: Option<&str>, model: Option<&str>| {
        let mut b =
            json!({"account_id": account, "outcome": "validation_required", "session": "s1"});
        if let Some(t) = token {
            b["access_token"] = json!(t);
        }
        if let Some(m) = model {
            b["model"] = json!(m);
        }
        b
    };
    for (auth, body, kind) in [
        (&k1, fb("ag-a", Some(&t1), None), "model_not_allowed"),
        (&k1, fb("ag-a", None, Some(MODEL)), "permission_error"),
        (&k1, fb("ag-b", Some(&t1), Some(MODEL)), "permission_error"),
        (&k2, fb("ag-a", Some(&t1), Some(MODEL)), "permission_error"),
        (&open, fb("ag-a", Some(&t1), None), "permission_error"),
        (&open, fb("ag-a", None, None), "permission_error"),
    ] {
        let r = post_as(&h, FEEDBACK, body.clone(), auth).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{body}: {}", r.text);
        assert_eq!(r.body["error"]["type"], kind, "{body}");
    }
    // Refused calls flag nothing and unbind nothing.
    for id in ["ag-a", "ag-b"] {
        assert!(
            h.s.pool
                .quotas()
                .get(id)
                .is_none_or(|q| !q.validation_required),
            "{id}"
        );
        assert_ne!(
            h.s.db.get_account(id).unwrap().unwrap().status,
            "validation_required"
        );
    }
    assert_eq!(h.bound(MODEL, "s1").as_deref(), Some("acct:ag-a"));
    // Unknown accounts are refused too.
    let r = post_as(
        &h,
        FEEDBACK,
        json!({"account_id": "nope", "outcome": "validation_required"}),
        &open,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);

    // The lessee reporting on its own lease.
    let r = post_as(&h, FEEDBACK, fb("ag-a", Some(&t1), Some(MODEL)), &k1).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["validation_required"], true);
    assert_eq!(h.bound(MODEL, "s1"), None);
    let r = post_as(&h, GRANT, json!({"model": MODEL, "session": "s1"}), &k1).await;
    assert_eq!(r.body["account_id"], "ag-b", "{}", r.text);
}

#[tokio::test]
async fn reported_verification_outlasts_polls_until_a_settled_ok() {
    use pill_router_acp::pollers::{PollResult, apply_poll_result};
    use pill_router_acp::validation::{META_VALIDATION_OBSERVED, validation_latched_at};
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "validation_required", "reason": VERIFY_BANNER}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(validation_latched_at(&h.s.db, "ag-a").unwrap().is_some());

    // A quota poll that sees nothing wrong (all `loadCodeAssist` can see)
    // keeps the account flagged and out of grants.
    let acct = h.s.config.current().account("ag-a").unwrap().clone();
    for passive in [false, true] {
        let poll = PollResult {
            passive,
            ..Default::default()
        };
        assert_eq!(
            apply_poll_result(&h.s.pool, &h.s.db, &acct, &poll).unwrap(),
            "validation_required"
        );
        assert!(h.s.pool.quotas().get("ag-a").unwrap().validation_required);
        assert_eq!(
            h.s.db
                .get_account("ag-a")
                .unwrap()
                .unwrap()
                .last_error
                .as_deref(),
            Some("Google account verification required")
        );
        let r = h.grant(json!({"model": MODEL})).await;
        assert_eq!(r.body["account_id"], "ag-b", "{}", r.text);
    }
    assert_no_plt(&h);

    // `ok` right after the report may be about a token used before the
    // challenge: the latch holds.
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "ok"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(validation_latched_at(&h.s.db, "ag-a").unwrap().is_some());
    assert_eq!(
        h.s.db.get_account("ag-a").unwrap().unwrap().status,
        "validation_required"
    );
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.body["account_id"], "ag-b", "{}", r.text);

    // Once settled, `ok` means the account works again: lifted everywhere,
    // and ag-a (first by priority) is granted again.
    let old = (Utc::now() - Duration::seconds(120)).to_rfc3339();
    h.s.db
        .set_account_meta("ag-a", META_VALIDATION_OBSERVED, &old)
        .unwrap();
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "ok"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(validation_latched_at(&h.s.db, "ag-a").unwrap().is_none());
    assert!(!h.s.pool.quotas().get("ag-a").unwrap().validation_required);
    assert_eq!(
        h.s.db.get_account("ag-a").unwrap().unwrap().status,
        "active"
    );
    assert_eq!(
        apply_poll_result(&h.s.pool, &h.s.db, &acct, &PollResult::default()).unwrap(),
        "active"
    );
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.body["account_id"], "ag-a", "{}", r.text);
}

#[tokio::test]
async fn a_polled_verification_flag_is_not_latched() {
    // `ProjectRefusal::ValidationRequired` comes from `loadCodeAssist`
    // itself: the next poll that says otherwise clears it, as before.
    use pill_router_acp::pollers::{PollResult, apply_poll_result};
    use pill_router_acp::validation::validation_latched_at;
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    h.mock.cc_reply(
        LOAD_PATH,
        None,
        403,
        json!({"error": {"code": 403, "message": "VALIDATION_REQUIRED: verify your account"}}),
    );
    let r = h.grant(json!({})).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert!(h.s.pool.quotas().get("ag-a").unwrap().validation_required);
    assert!(validation_latched_at(&h.s.db, "ag-a").unwrap().is_none());
    let acct = h.s.config.current().account("ag-a").unwrap().clone();
    assert_eq!(
        apply_poll_result(&h.s.pool, &h.s.db, &acct, &PollResult::default()).unwrap(),
        "active"
    );
    assert!(!h.s.pool.quotas().get("ag-a").unwrap().validation_required);
}

#[tokio::test]
async fn unknown_outcome_lists_validation_required() {
    let h = harness(&["ag-a"]).await;
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "verify"}))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.text.contains("validation_required"), "{}", r.text);
}

fn discovered_on(account: &str, model: &str) -> pill_router_core::catalog::DiscoveredModel {
    pill_router_core::catalog::DiscoveredModel {
        source_kind: pill_router_core::catalog::DiscoveredSourceKind::Subscription,
        source_id: account.into(),
        origin: Default::default(),
        model_id: model.into(),
        display_name: None,
        image_generation: false,
        efforts: Vec::new(),
        default_effort: None,
        speeds: Vec::new(),
        default_speed: None,
        context_window: None,
        first_seen_at: Utc::now(),
        last_seen_at: Utc::now(),
    }
}

#[tokio::test]
async fn catalog_models_get_grants_only_for_keys_that_allow_them() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    api_keys_on(&h);
    h.s.pool
        .catalog()
        .upsert_models([discovered_on("ag-a", "gemini-9-found")]);
    let found = api_key(&h, "found", &["gemini-9-found"], None);
    let wild = api_key(&h, "wild", &["gemini-9-wild"], None);
    let image = api_key(&h, "image", &["gemini-9-image"], None);

    // A discovered model and an unconfigured `gemini-*` model (built-in
    // wildcard) are Antigravity chat models for keys that allow them.
    for (key, model) in [(&found, "gemini-9-found"), (&wild, "gemini-9-wild")] {
        let r = post_as(&h, GRANT, json!({"model": model}), key).await;
        assert_eq!(r.status, StatusCode::OK, "{model}: {}", r.text);
        assert_eq!(r.body["access_token"], access_of("ag-a"));
    }
    // Never a model the key does not name, whatever the catalog serves.
    for (key, model) in [
        (&found, "gemini-9-wild"),
        (&wild, "gemini-9-found"),
        (&found, MODEL),
        (&found, "claude-fable-9"),
    ] {
        let r = post_as(&h, GRANT, json!({"model": model}), key).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{model}: {}", r.text);
        assert_eq!(r.body["error"]["type"], "model_not_allowed", "{model}");
        assert!(!r.text.contains("access-ag-a"));
    }
    // Image names never match the Antigravity wildcard.
    let r = post_as(&h, GRANT, json!({"model": "gemini-9-image"}), &image).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert!(!r.text.contains("access-ag-a"));
    // Discovery never reached the config file.
    let text = std::fs::read_to_string(h.s.config.path().unwrap()).unwrap();
    assert!(!text.contains("gemini-9-found"), "{text}");
}

/// A name removed from the shared list (`catalog.removed_models`) is one no
/// catalog has: leases go on for the names a configured route covers and for
/// open callers, and a restricted key gets none by a removed name alone.
#[tokio::test]
async fn a_removed_name_changes_no_grant_a_configured_route_covers() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let reset = Utc::now() + Duration::minutes(40);
    h.seed_families("ag-a", 100.0, reset);
    h.seed_families("ag-b", 50.0, reset);
    h.s.pool
        .catalog()
        .upsert_models([discovered_on("ag-b", "gemini-9-found")]);
    let names = [MODEL, XHIGH, BASE, "gemini-9-found", "gemini-9-wild"];
    let open = async || {
        let mut out = Vec::new();
        for m in names {
            let r = h.grant(json!({"model": m})).await;
            assert_eq!(r.status, StatusCode::OK, "{m}: {}", r.text);
            out.push((m, r.body["account_id"].clone()));
        }
        out
    };
    let before = open().await;
    assert!(before.iter().all(|(_, a)| a == "ag-b"), "{before:?}");
    let remove = |names: &[&str]| {
        let names = names.iter().map(|m| m.to_string()).collect();
        h.s.config
            .update(|c| {
                c.catalog.removed_models = names;
                Ok(())
            })
            .unwrap();
    };
    remove(&names);
    assert_eq!(open().await, before);

    remove(&[]);
    api_keys_on(&h);
    let keys = names.map(|m| (m, api_key(&h, m, &[m], None)));
    for (gone, covered) in [(false, true), (true, false)] {
        if gone {
            remove(&names);
        }
        for (m, key) in &keys {
            // A route, or a sibling effort of one, still covers these.
            let ok = covered || [MODEL, XHIGH, BASE].contains(m);
            let r = post_as(&h, GRANT, json!({"model": m}), key).await;
            let want = if ok {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            };
            assert_eq!(r.status, want, "{m}, removed: {gone}: {}", r.text);
        }
    }
}

#[tokio::test]
async fn operator_catalog_views_name_sources_and_wildcards() {
    let h = harness(&["ag-a"]).await;
    h.s.pool
        .catalog()
        .upsert_models([discovered_on("ag-a", "gemini-9-found")]);
    let v = h.s.control.models_list().await.unwrap();
    let models = v["models"].as_array().unwrap();
    let by = |name: &str| {
        models
            .iter()
            .find(|m| m["model"] == name)
            .unwrap_or_else(|| panic!("{name} missing: {v}"))
            .clone()
    };
    assert_eq!(by(MODEL)["source"], "explicit");
    assert!(by(MODEL).get("discovered_from").is_none());
    let found = by("gemini-9-found");
    assert_eq!(found["source"], "discovered");
    assert_eq!(found["discovered_from"]["kind"], "subscription");
    assert_eq!(found["discovered_from"]["sources"], json!(["ag-a"]));
    let patterns: Vec<&str> = v["wildcards"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["pattern"].as_str().unwrap())
        .collect();
    // Antigravity and Claude Code have accounts; Codex and Muse have none.
    assert!(patterns.contains(&"gemini-*") && patterns.contains(&"claude-*"));
    assert!(!patterns.contains(&"gpt-*") && !patterns.contains(&"muse-*"));
    assert!(models.iter().all(|m| m["source"] != "wildcard"));

    let r =
        h.s.control
            .model_route_get(json!({"model": "gemini-9-wild"}))
            .await
            .unwrap();
    assert_eq!(r["source"]["kind"], "wildcard");
    assert_eq!(r["model"], "gemini-9-wild");

    // An explicit route evicts its names from the negative cache.
    let cat = h.s.pool.catalog().clone();
    let now = h.s.pool.now();
    cat.record_negative("gemini-9-new", now, 300);
    cat.record_negative("gemini-9-alias", now, 300);
    h.s.control
        .model_route_set(json!({
            "model": "gemini-9-new",
            "aliases": ["gemini-9-alias"],
            "tiers": [{"target": {"kind": "subscription_pool", "provider": "antigravity"}}]
        }))
        .await
        .unwrap();
    assert!(!cat.is_negative("gemini-9-new", now));
    assert!(!cat.is_negative("gemini-9-alias", now));
    let r =
        h.s.control
            .model_route_get(json!({"model": "gemini-9-alias"}))
            .await
            .unwrap();
    assert_eq!(r["source"]["kind"], "explicit");
}

#[tokio::test]
async fn an_explicit_route_names_a_harness_model_no_member_lists_without_changing_it() {
    let h = harness_with(
        &["ag-a", "ag-b"],
        r#"
[[models]]
model = "flash-high"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "antigravity", harness_model = "gemini-9-flash-high" }
"#,
    )
    .await;
    let get = |model: &'static str| {
        let c = h.s.control.clone();
        async move { c.model_route_get(json!({"model": model})).await.unwrap() }
    };
    // No fresh lists yet: nothing can be concluded, so nothing is said.
    assert_eq!(
        get("flash-high").await["unlisted_harness_models"],
        json!([])
    );

    let now = h.s.pool.now();
    let at = |account: &str, model: &str| {
        let mut r = discovered_on(account, model);
        r.first_seen_at = now;
        r.last_seen_at = now;
        r
    };
    h.s.pool
        .catalog()
        .upsert_models([at("ag-a", "gemini-9-pro")]);
    let r = get("flash-high").await;
    assert_eq!(
        r["unlisted_harness_models"],
        json!([{
            "model": "flash-high",
            "tier": 0,
            "provider": "antigravity",
            "harness_model": "gemini-9-flash-high",
            "checked": 1,
            "members": 2,
        }])
    );
    // Warn only: the route keeps its tier and still plans.
    assert_eq!(
        r["tiers"][0]["target"]["harness_model"],
        "gemini-9-flash-high"
    );
    let v = h.s.control.models_list().await.unwrap();
    assert!(
        v["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["model"] == "flash-high" && m["source"] == "explicit"),
        "{v}"
    );
    // The other explicit route has no harness model to check.
    assert_eq!(get(MODEL).await["unlisted_harness_models"], json!([]));

    // One member listing it clears the warning.
    h.s.pool
        .catalog()
        .upsert_models([at("ag-b", "gemini-9-flash-high")]);
    assert_eq!(
        get("flash-high").await["unlisted_harness_models"],
        json!([])
    );
    // Discovered routes carry no such field.
    assert!(
        get("gemini-9-pro")
            .await
            .get("unlisted_harness_models")
            .is_none()
    );
}

#[tokio::test]
async fn removing_a_source_forgets_its_discoveries() {
    use pill_router_core::catalog::DiscoveredSourceKind as Kind;
    let h = harness(&["ag-a", "ag-b"]).await;
    let cat = h.s.pool.catalog().clone();
    let now = h.s.pool.now();
    h.s.control
        .api_provider_upsert(json!({
            "id": "disc-p",
            "dialect": "openai_chat",
            "base_url": "https://example.invalid/v1",
            "discovery": {"enabled": true}
        }))
        .await
        .unwrap();
    let one = |id: &str| vec![(id.to_string(), None, false)];
    cat.record_discovery(&h.s.db, Kind::Subscription, "ag-a", &one("gemini-9-a"), now)
        .unwrap();
    cat.record_discovery(&h.s.db, Kind::Subscription, "ag-b", &one("gemini-9-b"), now)
        .unwrap();
    cat.record_discovery(&h.s.db, Kind::ApiProvider, "disc-p", &one("llama-9-p"), now)
        .unwrap();
    let held = |kind: Kind, id: &str| {
        let in_db =
            h.s.db
                .list_discovered_models()
                .unwrap()
                .iter()
                .any(|m| m.source_kind == kind && m.source_id == id);
        let in_memory = cat
            .discovered()
            .iter()
            .any(|m| m.source_kind == kind && m.source_id == id);
        (in_db, in_memory)
    };
    assert_eq!(held(Kind::ApiProvider, "disc-p"), (true, true));

    h.s.control
        .api_provider_delete(json!({"id": "disc-p"}))
        .await
        .unwrap();
    assert_eq!(held(Kind::ApiProvider, "disc-p"), (false, false));

    h.s.control
        .account_remove(json!({"account_id": "ag-a"}))
        .await
        .unwrap();
    assert_eq!(held(Kind::Subscription, "ag-a"), (false, false));
    // Other sources are untouched.
    assert_eq!(held(Kind::Subscription, "ag-b"), (true, true));
}

#[tokio::test]
async fn removing_an_account_forgets_its_prompt_caps() {
    use pill_router_core::modality::PromptCaps;
    let h = harness(&["ag-a", "ag-b"]).await;
    let board = h.s.pool.prompt_caps().clone();
    let caps = PromptCaps {
        image: true,
        audio: true,
        embedded_context: false,
    };
    board.set("ag-a", caps);
    board.set("ag-b", caps);
    h.s.control
        .account_remove(json!({"account_id": "ag-a"}))
        .await
        .unwrap();
    assert_eq!(board.get("ag-a"), None, "a removed account keeps no caps");
    assert_eq!(board.get("ag-b"), Some(caps), "other accounts keep theirs");
}

#[tokio::test]
async fn deleting_an_api_provider_reports_the_wildcard_rules_it_left() {
    use pill_router_core::config::WildcardRoute;
    use pill_router_core::routing::{RouteTier, RoutingStrategy, TierTarget};
    let h = harness(&["ag-a"]).await;
    for id in ["gone-p", "kept-p"] {
        h.s.control
            .api_provider_upsert(json!({
                "id": id,
                "dialect": "openai_chat",
                "base_url": "https://example.invalid/v1"
            }))
            .await
            .unwrap();
    }
    let api = |providers: &[&str]| RouteTier {
        name: None,
        strategy: RoutingStrategy::OptimalDefault,
        target: TierTarget::ApiProviderPool {
            providers: providers.iter().map(|p| p.to_string()).collect(),
        },
    };
    let rule = |pattern: &str, tiers: Vec<RouteTier>| WildcardRoute {
        pattern: pattern.into(),
        image_generation: false,
        tiers,
    };
    h.s.config
        .update(|c| {
            c.catalog.wildcards = vec![
                rule("only-gone-*", vec![api(&["gone-p"])]),
                rule("shared-*", vec![api(&["gone-p", "kept-p"])]),
                rule("other-*", vec![api(&["kept-p"])]),
            ];
            Ok(())
        })
        .unwrap();
    let r =
        h.s.control
            .api_provider_delete(json!({"id": "gone-p"}))
            .await
            .unwrap();
    assert_eq!(r["wildcards_removed"], json!(["only-gone-*"]), "{r}");
    assert_eq!(r["wildcards_updated"], json!(["shared-*"]), "{r}");
    let left: Vec<String> =
        h.s.config
            .current()
            .catalog
            .wildcards
            .iter()
            .map(|w| w.pattern.clone())
            .collect();
    assert_eq!(left, ["shared-*", "other-*"]);
}

#[tokio::test]
async fn discovery_models_path_must_stay_on_the_provider_host() {
    let h = harness(&["ag-a"]).await;
    for bad in [
        "https://evil.invalid/models",
        "//evil.invalid/models",
        "/v1/../models",
        "/models?key=x",
        "@evil.example/models",
        "/%2e%2e/models",
    ] {
        let err =
            h.s.control
                .api_provider_upsert(json!({
                    "id": "disc-p",
                    "dialect": "openai_chat",
                    "base_url": "https://example.invalid/v1",
                    "discovery": {"enabled": true, "models_path": bad}
                }))
                .await
                .unwrap_err();
        assert!(err.to_string().contains("models_path"), "{bad}: {err}");
    }
    h.s.control
        .api_provider_upsert(json!({
            "id": "disc-p",
            "dialect": "openai_chat",
            "base_url": "https://example.invalid/v1",
            "discovery": {"enabled": true, "models_path": "/models"}
        }))
        .await
        .unwrap();
}

/// The `quota_lock` activity events of `account`, oldest first.
fn quota_locks(h: &H, account: &str) -> Vec<pill_router_core::events::ActivityEvent> {
    use pill_router_core::events::{ActivityEventKind, ActivityQuery};
    let mut v =
        h.s.db
            .query_activity_events(&ActivityQuery {
                kind: Some(ActivityEventKind::QuotaLock),
                account_id: Some(account.into()),
                ..ActivityQuery::default()
            })
            .unwrap()
            .events;
    v.reverse();
    v
}

#[tokio::test]
async fn grant_feedback_and_sign_in_locks_are_logged_once() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");

    // A limit learned through feedback: one event, not one per report.
    for _ in 0..2 {
        let r = h
            .feedback(json!({"account_id": "ag-a", "model": MODEL, "outcome": "quota_exhausted", "retry_after_secs": 3600}))
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    }
    let evs = quota_locks(&h, "ag-a");
    assert_eq!(evs.len(), 1, "{evs:?}");
    let ev = &evs[0];
    assert_eq!(ev.detail.as_ref().unwrap()["why"], "limit");
    assert_eq!(ev.model.as_deref(), Some(MODEL));
    assert_eq!(ev.provider.as_deref(), Some("antigravity"));
    assert!(
        ev.summary.starts_with("Alpha reached its limit for"),
        "{}",
        ev.summary
    );

    // Rate limits: one event when repeated failures stretch the lock.
    for _ in 0..4 {
        let r = h
            .feedback(
                json!({"account_id": "ag-b", "outcome": "rate_limited", "retry_after_secs": 5}),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    }
    let evs = quota_locks(&h, "ag-b");
    assert_eq!(evs.len(), 1, "{evs:?}");
    assert_eq!(evs[0].detail.as_ref().unwrap()["why"], "repeated_failures");
    for e in quota_locks(&h, "ag-a").iter().chain(&evs) {
        for bad in ["LOCKED:", "acct:", "ACP", "refresh"] {
            assert!(!e.summary.contains(bad), "{bad} in {}", e.summary);
        }
    }
}

#[tokio::test]
async fn a_grant_that_finds_the_account_signed_out_logs_the_pause() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store("ag-a", "old-a", Some(Utc::now() - Duration::minutes(5)));
    h.store_valid("ag-b");
    h.mock.reply(
        &refresh_of("ag-a"),
        401,
        json!({"error": "invalid_grant", "error_description": "Token has been expired or revoked."}),
    );
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let evs = quota_locks(&h, "ag-a");
    assert_eq!(evs.len(), 1, "{evs:?}");
    assert_eq!(evs[0].detail.as_ref().unwrap()["why"], "sign_in");
    assert!(
        evs[0].summary.contains("needs sign-in"),
        "{}",
        evs[0].summary
    );
    // Still locked: the next grant skips it and logs nothing new.
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.body["account_id"], "ag-b");
    assert_eq!(quota_locks(&h, "ag-a").len(), 1);
}

#[tokio::test]
async fn a_single_invalid_argument_or_one_session_retrying_never_locks() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let r = h.grant(json!({"model": MODEL, "session": "thr-1"})).await;
    assert_eq!(r.body["account_id"], "ag-a");

    for _ in 0..3 {
        let r = h
            .feedback(
                json!({"account_id": "ag-a", "model": MODEL, "session": "thr-1",
                             "outcome": "invalid_argument",
                             "reason": "Request contains an invalid argument."}),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.body["locked"], false, "{}", r.text);
    }
    assert!(
        h.s.pool
            .locks()
            .get(&account_model_key("ag-a", MODEL), Utc::now())
            .is_none()
    );
    assert!(
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .is_none()
    );
    assert!(quota_locks(&h, "ag-a").is_empty());
    // The session stays where it was.
    let r = h.grant(json!({"model": MODEL, "session": "thr-1"})).await;
    assert_eq!(r.body["account_id"], "ag-a");
    let r = h.grant(json!({"model": MODEL, "session": "thr-9"})).await;
    assert_eq!(r.body["account_id"], "ag-a");
}

#[tokio::test]
async fn repeated_invalid_argument_from_distinct_sessions_moves_the_model_elsewhere() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    for sess in ["thr-1", "thr-2"] {
        let r = h.grant(json!({"model": MODEL, "session": sess})).await;
        assert_eq!(r.body["account_id"], "ag-a", "{sess}");
    }

    let report = |sess: &str| {
        json!({"account_id": "ag-a", "model": MODEL, "session": sess,
               "outcome": "invalid_argument",
               "reason": "Request contains an invalid argument."})
    };
    let r = h.feedback(report("thr-1")).await;
    assert_eq!(r.body["locked"], false, "{}", r.text);
    let r = h.feedback(report("thr-2")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["locked"], true, "{}", r.text);

    // A short transient lock on (ag-a, model) only: no account lock, no
    // quota marked spent.
    let lock =
        h.s.pool
            .locks()
            .get(&account_model_key("ag-a", MODEL), Utc::now())
            .expect("model paused on ag-a");
    assert_eq!(lock.kind, LockKind::Transient);
    assert!(
        lock.reason.starts_with("grant:invalid_argument"),
        "{}",
        lock.reason
    );
    let left = (lock.until - Utc::now()).num_seconds();
    assert!((590..=600).contains(&left), "{left}");
    assert!(
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .is_none()
    );
    assert!(
        h.s.pool
            .quotas()
            .get("ag-a")
            .is_none_or(|q| q.buckets.is_empty())
    );

    // The next grant for the model, sticky session or new, goes to ag-b.
    for sess in ["thr-1", "thr-3"] {
        let r = h.grant(json!({"model": MODEL, "session": sess})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.body["account_id"], "ag-b", "{sess}");
    }
    // One plain-English activity event, tagged with the model.
    let evs = quota_locks(&h, "ag-a");
    assert_eq!(evs.len(), 1, "{evs:?}");
    assert_eq!(evs[0].model.as_deref(), Some(MODEL));
    assert_eq!(evs[0].detail.as_ref().unwrap()["why"], "repeated_failures");
}

#[tokio::test]
async fn a_paused_model_on_the_only_account_answers_503_with_a_retry_hint() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    for sess in ["thr-1", "thr-2"] {
        let r = h
            .feedback(
                json!({"account_id": "ag-a", "model": MODEL, "session": sess,
                             "outcome": "invalid_argument"}),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    }
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "no_eligible_account", "{}", r.text);
    assert_eq!(
        r.headers["x-pill-router-error"], "no_capacity",
        "{}",
        r.text
    );
    let retry: i64 = r.headers[axum::http::header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=600).contains(&retry), "{retry}");
}

#[tokio::test]
async fn an_unknown_feedback_outcome_lists_invalid_argument() {
    let h = harness(&["ag-a"]).await;
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "bogus"}))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.text.contains("`invalid_argument`"), "{}", r.text);
}

fn invalid_argument(account: &str, session: Option<&str>) -> Value {
    let mut b = json!({"account_id": account, "model": MODEL,
                       "outcome": "invalid_argument",
                       "reason": "Request contains an invalid argument."});
    if let Some(s) = session {
        b["session"] = json!(s);
    }
    b
}

fn model_lock(h: &H, account: &str) -> Option<pill_router_core::routing::QuotaLock> {
    h.s.pool
        .locks()
        .get(&account_model_key(account, MODEL), Utc::now())
}

#[tokio::test]
async fn reports_during_a_cooldown_neither_extend_it_nor_log_again() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    for sess in ["thr-1", "thr-2"] {
        h.feedback(invalid_argument("ag-a", Some(sess))).await;
    }
    let until = model_lock(&h, "ag-a").expect("model paused on ag-a").until;
    assert_eq!(quota_locks(&h, "ag-a").len(), 1);

    // Sessions still running on tokens leased before the pause report too.
    for sess in ["thr-3", "thr-4", "thr-5", "thr-6"] {
        let r = h.feedback(invalid_argument("ag-a", Some(sess))).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.body["locked"], true, "{}", r.text);
    }
    assert_eq!(model_lock(&h, "ag-a").unwrap().until, until);
    assert_eq!(quota_locks(&h, "ag-a").len(), 1);
}

#[tokio::test]
async fn the_activity_log_names_when_the_pause_ends() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    for sess in ["thr-1", "thr-2"] {
        h.feedback(invalid_argument("ag-a", Some(sess))).await;
    }
    let evs = quota_locks(&h, "ag-a");
    assert_eq!(evs.len(), 1, "{evs:?}");
    let s = &evs[0].summary;
    assert!(s.contains("kept failing for"), "{s}");
    assert!(s.contains("paused until "), "{s}");
    assert!(s.ends_with(" UTC"), "{s}");
    for wrong in ["limit", "quota", "few minutes"] {
        assert!(!s.contains(wrong), "{wrong} in {s}");
    }
}

#[tokio::test]
async fn a_cooldown_that_ends_sooner_shortens_a_429_retry_hint() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    // ag-a cools down for 10 minutes; ag-b is out of quota for 5 hours.
    for sess in ["thr-1", "thr-2"] {
        h.feedback(invalid_argument("ag-a", Some(sess))).await;
    }
    let r = h
        .feedback(
            json!({"account_id": "ag-b", "outcome": "quota_exhausted", "model": MODEL,
                         "retry_after_secs": 5 * 3600}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);

    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
    let ra = retry_after(&r);
    assert!((1..=600).contains(&ra), "{ra}");
}

#[tokio::test]
async fn a_cooldown_never_undercuts_the_same_accounts_own_limit() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    // ag-a cools down for 10 minutes and is also out of quota for 5 hours:
    // it is free for the model only once both have ended.
    for sess in ["thr-1", "thr-2"] {
        h.feedback(invalid_argument("ag-a", Some(sess))).await;
    }
    assert!(model_lock(&h, "ag-a").is_some());
    let r = h
        .feedback(
            json!({"account_id": "ag-a", "outcome": "quota_exhausted", "model": MODEL,
                         "retry_after_secs": 5 * 3600}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);

    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
    let ra = retry_after(&r);
    assert!(ra > 600, "{ra}");
    assert!(near(ra, 5 * 3600), "{ra}");
}

#[tokio::test]
async fn a_pause_cleared_by_a_sign_in_lets_reports_count_again_from_scratch() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    for sess in ["thr-1", "thr-2"] {
        h.feedback(invalid_argument("ag-a", Some(sess))).await;
    }
    assert!(model_lock(&h, "ag-a").is_some());

    // A re-sign-in (or removal) clears the account's per-model locks.
    h.s.pool.locks().clear_prefix("acct:ag-a:");
    assert!(model_lock(&h, "ag-a").is_none());

    // Two distinct sessions failing again pause the pair again, for the
    // first step (the old cooldown's strike is forgotten too).
    let r = h.feedback(invalid_argument("ag-a", Some("thr-3"))).await;
    assert_eq!(r.body["locked"], false, "{}", r.text);
    let r = h.feedback(invalid_argument("ag-a", Some("thr-4"))).await;
    assert_eq!(r.body["locked"], true, "{}", r.text);
    let lock = model_lock(&h, "ag-a").expect("model paused on ag-a again");
    assert!(
        lock.reason.starts_with("grant:invalid_argument"),
        "{}",
        lock.reason
    );
    let left = (lock.until - Utc::now()).num_seconds();
    assert!((590..=600).contains(&left), "{left}");
}

/// Pause `MODEL` on `account` with two distinct sessions' reports.
async fn cool_down(h: &H, account: &str) {
    for sess in ["thr-1", "thr-2"] {
        h.feedback(invalid_argument(account, Some(sess))).await;
    }
    assert!(model_lock(h, account).is_some());
}

/// `account`'s only Gemini window: `used` percent, resetting at `reset`,
/// and on its plan when `eligible`.
fn seed_gemini(h: &H, account: &str, used: f64, reset: Option<DateTime<Utc>>, eligible: bool) {
    let mut q = AccountQuota::new(account, AG, Utc::now());
    let mut b = QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
        used,
        reset,
    );
    b.eligible = eligible;
    q.buckets.push(b);
    h.s.pool.quotas().upsert(q);
}

#[tokio::test]
async fn a_cooldown_never_undercuts_the_same_accounts_spent_quota_either() {
    // Spent quota (no account lock): free once both the reset and the
    // cooldown have passed, whichever is later.
    for (reset_secs, want) in [(300, 600), (40 * 60, 40 * 60)] {
        let h = harness(&["ag-a"]).await;
        h.store_valid("ag-a");
        cool_down(&h, "ag-a").await;
        seed_gemini(
            &h,
            "ag-a",
            100.0,
            Some(Utc::now() + Duration::seconds(reset_secs)),
            true,
        );
        assert!(
            h.s.pool
                .locks()
                .get(&account_key("ag-a"), Utc::now())
                .is_none()
        );
        let r = h.grant(json!({"model": MODEL})).await;
        assert_eq!(
            r.status,
            StatusCode::TOO_MANY_REQUESTS,
            "{reset_secs}: {}",
            r.text
        );
        let ra = retry_after(&r);
        assert!(near(ra, want), "{reset_secs}: {ra}");
    }
}

#[tokio::test]
async fn a_spent_account_with_an_unknown_reset_gives_no_cooldown_hint() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    cool_down(&h, "ag-a").await;
    seed_gemini(&h, "ag-a", 100.0, None, true);
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
    assert!(r.headers.get("retry-after").is_none(), "{:?}", r.headers);
}

#[tokio::test]
async fn an_account_held_back_for_sign_in_or_its_token_gives_no_cooldown_hint() {
    // Locked for an unusable token.
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    cool_down(&h, "ag-a").await;
    h.s.pool.observe_rejection(
        &account_key("ag-a"),
        LockKind::Hard,
        None,
        Some(Utc::now() + Duration::hours(1)),
        "grant:token_unavailable: test",
    );
    // Needing sign-in.
    let h2 = harness(&["ag-a"]).await;
    h2.store_valid("ag-a");
    cool_down(&h2, "ag-a").await;
    let mut q = AccountQuota::new("ag-a", AG, Utc::now());
    q.needs_signin = true;
    h2.s.pool.quotas().upsert(q);

    for h in [&h, &h2] {
        let r = h.grant(json!({"model": MODEL})).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
        assert_eq!(r.body["error"]["type"], "no_eligible_account", "{}", r.text);
        assert!(!r.text.contains("paused"), "{}", r.text);
        assert!(r.headers.get("retry-after").is_none(), "{:?}", r.headers);
    }
}

#[tokio::test]
async fn an_ineligible_account_gives_no_cooldown_hint() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    // ag-a cools down, then a poll finds the model off its plan (not
    // spent); ag-b is out of quota for 5 hours.
    cool_down(&h, "ag-a").await;
    seed_gemini(&h, "ag-a", 10.0, None, false);
    let r = h
        .feedback(
            json!({"account_id": "ag-b", "outcome": "quota_exhausted", "model": MODEL,
                         "retry_after_secs": 5 * 3600}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);

    // ag-a cannot serve the model when its cooldown ends: ag-b's reset is
    // the hint.
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
    let ra = retry_after(&r);
    assert!(ra > 600, "{ra}");
    assert!(near(ra, 5 * 3600), "{ra}");
    // Without ag-b, nothing is paused that could serve it: no hint.
    let r = h
        .grant(json!({"model": MODEL, "exclude_accounts": ["ag-b"]}))
        .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert!(!r.text.contains("paused"), "{}", r.text);
    assert!(r.headers.get("retry-after").is_none(), "{:?}", r.headers);
}

#[tokio::test]
async fn without_a_session_a_leased_token_tells_reports_apart() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.body["account_id"], "ag-a", "{}", r.text);
    let token = r.body["access_token"].as_str().unwrap().to_string();

    let leased = || {
        let mut b = invalid_argument("ag-a", None);
        b["access_token"] = json!(token);
        b
    };
    // The same leased token counts once, however often it reports.
    for _ in 0..3 {
        let r = h.feedback(leased()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.body["locked"], false, "{}", r.text);
    }
    // A token that was never leased is refused: not counted.
    let mut b = invalid_argument("ag-a", None);
    b["access_token"] = json!("never-leased");
    let r = h.feedback(b).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert!(model_lock(&h, "ag-a").is_none());
    // A session is a second, distinct report.
    let r = h.feedback(invalid_argument("ag-a", Some("thr-1"))).await;
    assert_eq!(r.body["locked"], true, "{}", r.text);
    assert!(model_lock(&h, "ag-a").is_some());
}

#[tokio::test]
async fn reports_without_a_model_or_a_lease_never_count() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    // No model: there is no pair to cool down.
    for sess in ["thr-1", "thr-2", "thr-3"] {
        let r = h
            .feedback(json!({"account_id": "ag-a", "session": sess,
                             "outcome": "invalid_argument"}))
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.body["locked"], false, "{}", r.text);
    }
    // No access token: refused, whatever the session.
    for sess in [None, Some("thr-1"), Some("thr-2")] {
        let r = h.feedback_as_is(invalid_argument("ag-a", sess)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    }
    // None of those counted: one session alone still does not lock.
    let r = h.feedback(invalid_argument("ag-a", Some("thr-9"))).await;
    assert_eq!(r.body["locked"], false, "{}", r.text);
    assert!(model_lock(&h, "ag-a").is_none());
    assert!(
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .is_none()
    );
    assert!(quota_locks(&h, "ag-a").is_empty());
}

#[tokio::test]
async fn a_healthy_poll_leaves_the_cooldown_in_place() {
    use pill_router_acp::pollers::{PollResult, apply_poll_result};
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    for sess in ["thr-1", "thr-2"] {
        h.feedback(invalid_argument("ag-a", Some(sess))).await;
    }
    let until = model_lock(&h, "ag-a").expect("model paused on ag-a").until;

    // A clean poll showing plenty of headroom in every window.
    let reset = Some(Utc::now() + Duration::hours(3));
    let buckets = [
        (BucketKind::FamilyFiveHour, "gemini"),
        (BucketKind::FamilySevenDay, "gemini"),
        (BucketKind::FamilyFiveHour, "claude_gpt"),
        (BucketKind::FamilySevenDay, "claude_gpt"),
    ]
    .into_iter()
    .map(|(kind, fam)| QuotaBucket::new(BucketKey::scoped(kind, fam), 5.0, reset))
    .collect();
    let poll = PollResult {
        buckets,
        ..Default::default()
    };
    let acct = h.s.config.current().account("ag-a").unwrap().clone();
    assert_eq!(
        apply_poll_result(&h.s.pool, &h.s.db, &acct, &poll).unwrap(),
        "active"
    );

    let lock = model_lock(&h, "ag-a").expect("still paused after the poll");
    assert_eq!(lock.until, until);
    assert_eq!(lock.kind, LockKind::Transient);
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.body["account_id"], "ag-b", "{}", r.text);
}

// ------------------------------------------------------------ usage study

fn ledger(h: &H, id: &str) -> Vec<pill_router_core::usage_study::LedgerRow> {
    h.s.db
        .ledger_entries(
            Some(id),
            Utc::now() - Duration::days(1),
            Utc::now() + Duration::days(1),
        )
        .unwrap()
}

fn kinds(rows: &[pill_router_core::usage_study::LedgerRow]) -> Vec<&'static str> {
    rows.iter().map(|r| r.entry.kind.as_str()).collect()
}

#[tokio::test]
async fn leases_and_feedback_are_ledgered_with_usage_and_raw_reason_fields() {
    use pill_router_core::usage_study::ReportedUsage;
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    let r = h
        .grant(json!({"model": MODEL, "session": "sess-1", "node": "hub-node-1"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let tok = r.body["access_token"].as_str().unwrap().to_string();
    let rows = ledger(&h, "ag-a");
    assert_eq!(kinds(&rows), ["lease"]);
    let lease = &rows[0].entry;
    assert_eq!(lease.lease_id.as_deref(), Some(lease_id(&tok).as_str()));
    assert_eq!(lease.model.as_deref(), Some(MODEL));
    assert_eq!(lease.node.as_deref(), Some("hub-node-1"));
    let sess = lease.session.as_deref().unwrap();
    assert_ne!(sess, "sess-1");
    assert!(lease.expires_at.is_some());

    // Usage for a report interval; unknown keys are ignored. The answer is
    // exactly what it was before usage existed.
    let start = Utc::now() - Duration::minutes(5);
    let end = Utc::now();
    let r = h
        .feedback(json!({
            "account_id": "ag-a", "outcome": "ok", "model": MODEL, "access_token": tok,
            "session": "sess-1",
            "usage": {"input": 1000, "output": 200, "cache_read": 3000, "cache_write": 50,
                      "requests": 4, "reasoning": 7, "audio": 9},
            "interval_start": start.timestamp_millis(),
            "interval_end": end.timestamp_millis()
        }))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.body,
        json!({"ok": true, "account_id": "ag-a", "locked": false})
    );
    let rows = ledger(&h, "ag-a");
    let fb = &rows.last().unwrap().entry;
    assert_eq!(fb.kind, LedgerKind::Feedback);
    assert_eq!(fb.outcome.as_deref(), Some("ok"));
    assert_eq!(fb.lease_id, lease.lease_id);
    assert_eq!(fb.session.as_deref(), Some(sess));
    assert_eq!(
        fb.usage,
        Some(ReportedUsage {
            input: Some(1000),
            output: Some(200),
            cache_read: Some(3000),
            cache_write: Some(50),
            reasoning: Some(7),
            requests: Some(4),
        })
    );
    assert_eq!(
        fb.interval_start.map(|t| t.timestamp_millis()),
        Some(start.timestamp_millis())
    );
    assert_eq!(
        fb.interval_end.map(|t| t.timestamp_millis()),
        Some(end.timestamp_millis())
    );

    // A quota limit with Google's raw fields: a feedback row, a limit row
    // and the router's lock row, each with the reason kept clean.
    let long = format!(
        "RESOURCE_EXHAUSTED for someone@example.com {}",
        "z".repeat(900)
    );
    let r = h
        .feedback(json!({
            "account_id": "ag-a", "outcome": "quota_exhausted", "model": MODEL,
            "access_token": tok, "retry_after_secs": 900,
            "reason": "Usage Limit Reached on projects/proj-123",
            "quotaResetDelay": "3h12m5s",
            "quotaResetTimeStamp": "2030-01-01T00:00:00Z",
            "message": long,
            "usage": {"input": 10, "requests": 1}
        }))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.body,
        json!({"ok": true, "account_id": "ag-a", "locked": true})
    );
    let rows = ledger(&h, "ag-a");
    let mut k = kinds(&rows);
    k.sort_unstable();
    assert_eq!(k, ["feedback", "feedback", "lease", "limit", "lock"]);
    for kind in [LedgerKind::Feedback, LedgerKind::Limit] {
        let e = &rows
            .iter()
            .rev()
            .find(|r| r.entry.kind == kind)
            .unwrap()
            .entry;
        assert_eq!(e.outcome.as_deref(), Some("quota_exhausted"));
        assert_eq!(e.retry_after_secs, Some(900));
        assert_eq!(e.quota_reset_delay.as_deref(), Some("3h12m5s"));
        assert_eq!(
            e.quota_reset_timestamp.as_deref(),
            Some("2030-01-01T00:00:00Z")
        );
        let reason = e.reason.as_deref().unwrap();
        assert!(reason.starts_with("Usage Limit Reached"), "{reason}");
        assert!(!reason.contains("proj-123"), "{reason}");
        let msg = e.message.as_deref().unwrap();
        assert_eq!(msg.chars().count(), 300);
        assert!(!msg.contains("someone@example.com"), "{msg}");
    }
    let lock = &rows
        .iter()
        .find(|r| r.entry.kind == LedgerKind::Lock)
        .unwrap()
        .entry;
    assert_eq!(lock.lock_kind.as_deref(), Some("hard"));
    assert!(lock.lock_until.is_some());

    // No access token, refresh token or session name is stored anywhere.
    let dump = serde_json::to_string(&rows).unwrap();
    for secret in [tok.as_str(), "sess-1", &refresh_of("ag-a"), CLIENT_SECRET] {
        assert!(!dump.contains(secret), "{secret} stored");
    }
}

#[tokio::test]
async fn malformed_usage_never_costs_the_outcome_and_absent_usage_changes_nothing() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    // Malformed usage fields are dropped; the outcome still lands.
    let r = h
        .feedback(json!({
            "account_id": "ag-a", "outcome": "rate_limited", "retry_after_secs": 60,
            "usage": {"input": -5, "output": "lots", "requests": 1.5},
            "interval_start": "soon", "quotaResetDelay": null, "node": 7
        }))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.body,
        json!({"ok": true, "account_id": "ag-a", "locked": true})
    );
    let (kind, _, reason) = h.lock_of("ag-a");
    assert_eq!(kind, LockKind::Transient);
    assert_eq!(reason, "grant:rate_limited");
    let fb = ledger(&h, "ag-a")
        .into_iter()
        .rev()
        .find(|r| r.entry.kind.as_str() == "feedback")
        .unwrap()
        .entry;
    assert_eq!(fb.usage, None);
    assert_eq!(fb.interval_start, None);
    assert_eq!(fb.node, None);
    assert_eq!(fb.quota_reset_delay, None);
    // `usage` that is not an object is ignored too.
    let r = h
        .feedback(json!({"account_id": "ag-b", "outcome": "ok", "usage": [1, 2]}))
        .await;
    assert_eq!(
        r.body,
        json!({"ok": true, "account_id": "ag-b", "locked": false})
    );
    // Today's request, byte for byte today's answer.
    let r = h
        .feedback(json!({"account_id": "ag-b", "outcome": "ok"}))
        .await;
    assert_eq!(r.text, r#"{"ok":true,"account_id":"ag-b","locked":false}"#);
}

#[tokio::test]
async fn usage_study_read_api_reports_leases_tokens_and_limits() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    let r = h.grant(json!({"model": MODEL})).await;
    let tok = r.body["access_token"].as_str().unwrap().to_string();
    h.feedback(
        json!({"account_id": "ag-a", "outcome": "ok", "access_token": tok,
                      "usage": {"input": 100, "output": 10, "requests": 2}}),
    )
    .await;
    h.feedback(
        json!({"account_id": "ag-a", "outcome": "quota_exhausted", "model": MODEL,
                      "access_token": tok, "usage": {"input": 5, "requests": 1}}),
    )
    .await;

    let r = send(
        &h.app,
        common::get("/api/accounts/ag-a/usage-history?grain=1h", &[]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let b = &r.body;
    assert_eq!(b["account_id"], "ag-a");
    assert_eq!(b["grain"], "1h");
    assert_eq!(b["leases"].as_array().unwrap().len(), 1);
    assert_eq!(b["feedback"].as_array().unwrap().len(), 2);
    let limits: Vec<&str> = b["limit_events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(
        limits.contains(&"limit") && limits.contains(&"lock"),
        "{limits:?}"
    );
    let grant_input: u64 = b["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["grant"]["input"].as_u64().unwrap())
        .sum();
    assert_eq!(grant_input, 105);
    assert!(!r.text.contains(&tok));

    let r = send(&h.app, common::get("/api/usage-study/summary", &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let acct = r.body["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["account_id"] == "ag-a")
        .unwrap()
        .clone();
    let day = &acct["days"][0];
    assert_eq!(day["tokens"]["grant"]["input"], 105);
    assert_eq!(day["tokens"]["total"]["requests"], 3);
    assert_eq!(day["leases"], 1);
    assert_eq!(day["limit_events"], 1);
    assert_eq!(day["recoveries"].as_array().unwrap().len(), 1);

    // Bad input is a 400, never a panic.
    for uri in [
        "/api/accounts/ag-a/usage-history?grain=1d",
        "/api/accounts/ag-a/usage-history?from=yesterday",
        "/api/accounts/Not%20An%20Id/usage-history",
        "/api/accounts/ag-a/usage-history?from=2026-01-01T00:00:00Z&to=2026-03-01T00:00:00Z&grain=5m",
        "/api/usage-study/summary?from=2026-12-17T00:00:00Z&to=2026-12-16T00:00:00Z",
    ] {
        let r = send(&h.app, common::get(uri, &[])).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{uri}: {}", r.text);
    }
}

#[tokio::test]
async fn a_usage_range_at_either_end_of_the_calendar_is_refused() {
    let h = harness(&["ag-a"]).await;
    let first = chrono::DateTime::<chrono::Utc>::MIN_UTC.timestamp_millis();
    let last = chrono::DateTime::<chrono::Utc>::MAX_UTC.timestamp_millis();
    for path in [
        "/api/accounts/ag-a/usage-history",
        "/api/usage-study/summary",
    ] {
        for range in [
            format!("from={}&to={last}", last - 1),
            format!("from={first}&to={}", first + 1),
            format!("to={first}"),
            format!("from={last}"),
        ] {
            let uri = format!("{path}?{range}");
            let r = send(&h.app, common::get(&uri, &[])).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{uri}: {}", r.text);
            assert!(r.text.contains("is out of range"), "{uri}: {}", r.text);
        }
        // The first and last instants it takes, and the default range after them.
        for range in ["?to=0", "?to=253402300799999", ""] {
            let uri = format!("{path}{range}");
            let r = send(&h.app, common::get(&uri, &[])).await;
            assert_eq!(r.status, StatusCode::OK, "{uri}: {}", r.text);
        }
    }
}

#[tokio::test]
async fn record_only_usage_reports_change_nothing_but_the_ledger() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    let r = h.grant(json!({"model": MODEL, "session": "s-1"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let tok = r.body["access_token"].as_str().unwrap().to_string();
    let bound_before = h.bound(MODEL, "s-1");
    assert!(bound_before.is_some());
    let untouched = |h: &H| {
        assert!(
            h.s.pool
                .locks()
                .get(&account_key("ag-a"), Utc::now())
                .is_none()
        );
        assert!(
            h.s.pool
                .quotas()
                .get("ag-a")
                .is_none_or(|q| !q.validation_required && !q.needs_signin)
        );
        assert_eq!(h.bound(MODEL, "s-1"), bound_before);
    };
    // Banners in the text of a usage report change nothing.
    for body in [
        json!({"account_id": "ag-a", "outcome": "usage", "model": MODEL, "session": "s-1",
               "access_token": tok, "reason": BANNER_31M, "message": VERIFY_BANNER,
               "usage": {"input": 1, "requests": 1}}),
        // No outcome, with usage: the same.
        json!({"account_id": "ag-a", "model": MODEL, "session": "s-1", "access_token": tok,
               "reason": VERIFY_BANNER, "usage": {"output": 2}}),
    ] {
        let r = h.feedback(body).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.text, r#"{"ok":true,"account_id":"ag-a","locked":false}"#);
        untouched(&h);
    }
    let fb: Vec<_> = ledger(&h, "ag-a")
        .into_iter()
        .filter(|r| r.entry.kind.as_str() == "feedback")
        .collect();
    assert_eq!(fb.len(), 2);
    assert!(
        fb.iter()
            .all(|r| r.entry.outcome.as_deref() == Some("usage"))
    );
    assert!(!kinds(&ledger(&h, "ag-a")).contains(&"limit"));
    // A usage report with no outcome is record-only even when none of its
    // counts is valid (an idle interval, unknown keys, bad values).
    for usage in [
        json!({}),
        json!({"audio": 3}),
        json!({"input": -1}),
        json!("x"),
    ] {
        let r = h
            .feedback(json!({"account_id": "ag-a", "usage": usage, "reason": BANNER_31M}))
            .await;
        assert_eq!(r.status, StatusCode::OK, "{usage}: {}", r.text);
        assert_eq!(r.text, r#"{"ok":true,"account_id":"ag-a","locked":false}"#);
        untouched(&h);
    }
    let usage_rows = ledger(&h, "ag-a")
        .into_iter()
        .filter(|r| r.entry.outcome.as_deref() == Some("usage"))
        .count();
    assert_eq!(usage_rows, 6);
    // No outcome and no usage (or a null one) is still refused.
    for body in [
        json!({"account_id": "ag-a"}),
        json!({"account_id": "ag-a", "usage": null}),
    ] {
        let r = h.feedback(body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    }
}

#[tokio::test]
async fn a_repeated_report_id_changes_nothing_the_second_time() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let quota = json!({"account_id": "ag-a", "outcome": "quota_exhausted", "model": MODEL,
                       "retry_after_secs": 900, "report_id": "rep-quota-1",
                       "usage": {"input": 10, "requests": 1}});
    let r = h.feedback(quota.clone()).await;
    assert_eq!(r.body["locked"], true, "{}", r.text);
    // The lock is lifted; the retried report must not install it again.
    h.s.pool.locks().clear(&account_key("ag-a"));
    let r = h.feedback(quota).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.body,
        json!({"ok": true, "account_id": "ag-a", "locked": false})
    );
    // Retried usage reports count once; the same id on another account is
    // its own report.
    for _ in 0..3 {
        h.feedback(
            json!({"account_id": "ag-a", "outcome": "usage", "report_id": "rep-u-1",
                          "usage": {"input": 100}}),
        )
        .await;
    }
    h.feedback(
        json!({"account_id": "ag-b", "outcome": "usage", "report_id": "rep-u-1",
                      "usage": {"input": 100}}),
    )
    .await;
    let input = |id: &str| -> u64 {
        ledger(&h, id)
            .iter()
            .filter_map(|r| r.entry.usage.and_then(|u| u.input))
            .sum()
    };
    assert_eq!(input("ag-a"), 110);
    assert_eq!(input("ag-b"), 100);
    assert_eq!(
        kinds(&ledger(&h, "ag-a"))
            .iter()
            .filter(|k| **k == "limit")
            .count(),
        1
    );
}

#[tokio::test]
async fn late_usage_from_a_restricted_key_is_kept_and_plausible_intervals_only() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    api_keys_on(&h);
    let key = api_key(&h, "hub", &[MODEL], None);
    // A token this router never leased (pruned, or before a restart).
    let r = post_as(
        &h,
        FEEDBACK,
        json!({"account_id": "ag-a", "outcome": "usage", "model": MODEL,
               "access_token": "expired-token-from-before-restart",
               "usage": {"input": 5, "output": 7, "reasoning": 3},
               // Seconds sent as milliseconds: dropped, counted at report time.
               "interval_start": 1_797_452_076i64, "interval_end": 1_797_452_376i64}),
        &key,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let fb = ledger(&h, "ag-a").pop().unwrap().entry;
    assert_eq!(fb.outcome.as_deref(), Some("usage"));
    assert_eq!(fb.lease_known, Some(false));
    assert!(fb.api_key_id.is_some());
    assert_eq!(fb.interval_start, None);
    assert_eq!(fb.interval_end, None);
    let u = fb.usage.unwrap();
    assert_eq!(
        (u.input, u.output, u.reasoning),
        (Some(5), Some(7), Some(3))
    );
    // Anything that acts still needs a token the key leased.
    let r = post_as(
        &h,
        FEEDBACK,
        json!({"account_id": "ag-a", "outcome": "ok", "model": MODEL,
               "access_token": "expired-token-from-before-restart"}),
        &key,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    // A plausible interval is kept; values beyond i64 are dropped.
    let start = Utc::now() - Duration::minutes(5);
    let r = post_as(
        &h,
        FEEDBACK,
        json!({"account_id": "ag-a", "outcome": "usage", "model": MODEL,
               "usage": {"input": 18_446_744_073_709_551_615u64, "output": 1},
               "interval_start": start.timestamp_millis(),
               "interval_end": Utc::now().timestamp_millis()}),
        &key,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let fb = ledger(&h, "ag-a").pop().unwrap().entry;
    assert_eq!(
        fb.interval_start.map(|t| t.timestamp_millis()),
        Some(start.timestamp_millis())
    );
    assert_eq!(fb.usage.unwrap().input, None);
    assert_eq!(fb.usage.unwrap().output, Some(1));
}

#[tokio::test]
async fn invalid_argument_cooldowns_are_ledgered_but_never_limit_episodes() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    for sess in ["thr-1", "thr-2"] {
        let r = h.grant(json!({"model": MODEL, "session": sess})).await;
        assert_eq!(r.body["account_id"], "ag-a", "{sess}");
        let r = h
            .feedback(
                json!({"account_id": "ag-a", "model": MODEL, "session": sess,
                             "outcome": "invalid_argument",
                             "reason": "Request contains an invalid argument.",
                             "usage": {"input": 4, "requests": 1}}),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    }
    let rows = ledger(&h, "ag-a");
    let fb: Vec<_> = rows
        .iter()
        .filter(|r| r.entry.kind.as_str() == "feedback")
        .collect();
    assert_eq!(fb.len(), 2);
    assert!(
        fb.iter()
            .all(|r| r.entry.outcome.as_deref() == Some("invalid_argument")
                && r.entry.usage.and_then(|u| u.input) == Some(4))
    );
    // The cooldown is a transient lock on (ag-a, model): recorded, but no
    // limit and no episode.
    let lock = rows
        .iter()
        .find(|r| r.entry.kind.as_str() == "lock")
        .expect("cooldown lock row");
    assert_eq!(lock.entry.lock_kind.as_deref(), Some("transient"));
    assert_eq!(lock.entry.model.as_deref(), Some(MODEL));
    assert!(!kinds(&rows).contains(&"limit"));
    let r = send(&h.app, common::get("/api/usage-study/summary", &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let acct = r.body["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["account_id"] == "ag-a")
        .unwrap()
        .clone();
    for d in acct["days"].as_array().unwrap() {
        assert_eq!(d["limit_events"], 0);
        assert!(d["recoveries"].as_array().unwrap().is_empty());
        assert_eq!(d["tokens"]["grant"]["input"], 8);
    }
}

#[tokio::test]
async fn count_strings_must_be_plain_digits() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "usage",
                         "usage": {"input": "+5", "output": " 7 ", "cache_read": "-1",
                                   "cache_write": "1e3", "requests": "0x10", "reasoning": "١٢"}}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let u = ledger(&h, "ag-a").pop().unwrap().entry.usage.unwrap();
    assert_eq!(u.output, Some(7));
    for v in [
        u.input,
        u.cache_read,
        u.cache_write,
        u.requests,
        u.reasoning,
    ] {
        assert_eq!(v, None);
    }
}

#[tokio::test]
async fn one_limit_row_per_account_and_model() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    let quota = |model: Option<&str>| {
        let mut b = json!({"account_id": "ag-a", "outcome": "quota_exhausted",
                           "retry_after_secs": 900});
        if let Some(m) = model {
            b["model"] = json!(m);
        }
        b
    };
    // The same model reported again while its limit is open: one row.
    for _ in 0..3 {
        h.feedback(quota(Some(MODEL))).await;
    }
    // A report naming no model is its own scope.
    h.feedback(quota(None)).await;
    let limits: Vec<Option<String>> = ledger(&h, "ag-a")
        .into_iter()
        .filter(|r| r.entry.kind.as_str() == "limit")
        .map(|r| r.entry.model)
        .collect();
    assert_eq!(limits, [Some(MODEL.to_string()), None]);
}

/// A poll heals the account's quota lock early, a re-lease goes out and
/// Google refuses it again: the refusal is a new `limit` row (the router
/// had released the account), and the re-lease is no recovery.
#[tokio::test]
async fn a_limit_after_an_early_heal_is_recorded_and_the_re_lease_is_no_recovery() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    h.seed_gemini("ag-a", None);
    let quota = json!({"account_id": "ag-a", "outcome": "quota_exhausted", "model": MODEL,
                       "retry_after_secs": 3600});
    let r = h.feedback(quota.clone()).await;
    assert_eq!(r.body["locked"], true, "{}", r.text);
    // A poll found room and lifted the lock long before its end.
    h.s.pool.locks().clear(&account_key("ag-a"));
    h.seed_gemini("ag-a", None);
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = h.feedback(quota).await;
    assert_eq!(r.body["locked"], true, "{}", r.text);
    let rows = ledger(&h, "ag-a");
    assert_eq!(
        kinds(&rows).iter().filter(|k| **k == "limit").count(),
        2,
        "{:?}",
        kinds(&rows)
    );
    let r = send(&h.app, common::get("/api/usage-study/summary", &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let acct = r.body["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["account_id"] == "ag-a")
        .unwrap()
        .clone();
    let recoveries: Vec<Value> = acct["days"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|d| d["recoveries"].as_array().unwrap().clone())
        .collect();
    assert_eq!(recoveries.len(), 1, "{recoveries:?}");
    assert_eq!(recoveries[0]["limits"], 2);
    assert!(recoveries[0]["recovered_at"].is_null(), "{recoveries:?}");
}

/// Re-add `id` (labelled "Alpha") as a new sign-in would: back in the
/// config and the store, holding a different credential.
fn re_add(h: &H, id: &str, access: &str, refresh: &str) {
    let acct = pill_router_core::AccountConfig {
        id: id.to_string(),
        provider: AG,
        label: "Alpha".into(),
        enabled: true,
        http_oauth_enabled: false,
        plan_tier: String::new(),
        priority: 0,
        weight: 1,
    };
    h.s.config
        .update(move |c| {
            if c.account(&acct.id).is_none() {
                c.accounts.push(acct);
            }
            Ok(())
        })
        .unwrap();
    h.s.db.upsert_account(id, AG, "Alpha", "active").unwrap();
    h.store_cred(
        id,
        &OAuthCredential {
            access_token: access.into(),
            refresh_token: Some(refresh.into()),
            expires_at: Some(Utc::now() + Duration::hours(1)),
            ..Default::default()
        },
    );
}

#[tokio::test]
async fn a_removed_accounts_reports_and_tokens_never_reach_the_account_re_added_under_its_id() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let r = h.grant(json!({"model": MODEL, "session": "thr-1"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-a");
    let old = r.body["access_token"].as_str().unwrap().to_string();
    // One session's report: counted, nothing paused yet.
    let r = h.feedback(invalid_argument("ag-a", Some("thr-1"))).await;
    assert_eq!(r.body["locked"], false, "{}", r.text);

    h.s.control
        .account_remove(json!({"account_id": "ag-a"}))
        .await
        .unwrap();
    re_add(&h, "ag-a", "access-ag-a-2", "refresh-ag-a-2");

    // The old report is forgotten: one new session alone pauses nothing.
    let r = h.feedback(invalid_argument("ag-a", Some("thr-2"))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["locked"], false, "{}", r.text);
    assert!(model_lock(&h, "ag-a").is_none());

    // Sessions still on the removed account's token: every outcome but
    // `usage` is dropped, with the same answer whatever the state, and
    // leaves no ledger row.
    let rows = ledger(&h, "ag-a").len();
    for outcome in [
        "quota_exhausted",
        "rate_limited",
        "invalid_argument",
        "validation_required",
        "unauthorized",
        "ok",
    ] {
        let r = h
            .feedback(
                json!({"account_id": "ag-a", "outcome": outcome, "model": MODEL,
                             "access_token": old, "session": "thr-3",
                             "retry_after_secs": 3600,
                             "reason": "Usage Limit Reached"}),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{outcome}: {}", r.text);
        assert_eq!(
            r.body,
            json!({"ok": true, "account_id": "ag-a", "locked": false}),
            "{outcome}"
        );
    }
    let now = Utc::now();
    assert!(h.s.pool.locks().get(&account_key("ag-a"), now).is_none());
    assert!(model_lock(&h, "ag-a").is_none());
    assert!(
        h.s.pool
            .quotas()
            .get("ag-a")
            .is_none_or(|q| !q.validation_required),
    );
    assert!(quota_locks(&h, "ag-a").is_empty());
    assert_eq!(ledger(&h, "ag-a").len(), rows, "dropped reports left a row");
    // A record-only `usage` report on it is still kept.
    let r = h
        .feedback(
            json!({"account_id": "ag-a", "outcome": "usage", "model": MODEL,
                         "access_token": old, "usage": {"input": 5}}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(ledger(&h, "ag-a").len(), rows + 1);

    // The re-added account is granted, and its own token's reports land.
    h.s.db
        .set_account_meta("ag-a", META_PROJECT_ID, "proj-123")
        .unwrap();
    let r = h
        .grant(json!({"model": MODEL, "exclude_accounts": ["ag-b"]}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-a");
    let new = r.body["access_token"].as_str().unwrap().to_string();
    assert_eq!(new, "access-ag-a-2");
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "quota_exhausted",
                         "model": MODEL, "access_token": new}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["locked"], true, "{}", r.text);
}

#[tokio::test]
async fn a_renewed_access_token_keeps_its_leases_reports_landing() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.body["account_id"], "ag-a", "{}", r.text);
    let leased = r.body["access_token"].as_str().unwrap().to_string();
    // The access token renews under the same grant (same refresh token).
    h.store(
        "ag-a",
        &fresh_of("ag-a"),
        Some(Utc::now() + Duration::hours(1)),
    );
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "quota_exhausted",
                         "model": MODEL, "access_token": leased}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["locked"], true, "{}", r.text);
}

#[tokio::test]
async fn a_lease_from_before_a_restart_acts_whoever_signed_in_since() {
    // The stored lease keeps no stamp of the Google account it came from:
    // there is nothing to compare, so the report acts.
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let old = lease_ag_a(&h).await;
    let restarted = build_router(&h.s);
    h.store_cred(
        "ag-a",
        &OAuthCredential {
            access_token: "access-ag-a-2".into(),
            refresh_token: Some("refresh-ag-a-2".into()),
            expires_at: Some(Utc::now() + Duration::hours(1)),
            ..Default::default()
        },
    );
    let body = json!({"account_id": "ag-a", "outcome": "quota_exhausted", "model": MODEL,
                      "access_token": old});
    let r = send(&restarted, json_req("POST", FEEDBACK, body, &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["locked"], true, "{}", r.text);
}

/// Every outcome that changes an account's state.
const ACTING: [&str; 6] = [
    "rate_limited",
    "quota_exhausted",
    "unauthorized",
    "validation_required",
    "invalid_argument",
    "ok",
];

/// Neither locked, paused for [`MODEL`], flagged nor bound to a change.
fn assert_untouched(h: &H, id: &str) {
    let locks = h.s.pool.locks();
    assert!(
        locks.get(&account_key(id), Utc::now()).is_none(),
        "{id} locked"
    );
    assert!(model_lock(h, id).is_none(), "{id} paused");
    assert!(
        h.s.pool
            .quotas()
            .get(id)
            .is_none_or(|q| !q.validation_required && !q.needs_signin),
        "{id} flagged"
    );
    assert_ne!(
        h.s.db.get_account(id).unwrap().unwrap().status,
        "validation_required",
        "{id}"
    );
}

#[tokio::test]
async fn reports_that_act_need_a_lease_and_leave_no_trace_without_one() {
    let (cap, _guard) = LogCapture::start();
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    // Expired past the grace period: proof no more.
    h.store_lease(
        "ag-a",
        "long-expired",
        None,
        Utc::now() - Duration::minutes(11),
    );
    let rows = ledger(&h, "ag-a").len();
    let report = |outcome: &str, token: Option<&str>| {
        let mut b = json!({"account_id": "ag-a", "outcome": outcome, "model": MODEL,
                           "session": "thr-1", "retry_after_secs": 3600,
                           "reason": BANNER_31M, "report_id": format!("rep-{outcome}"),
                           "usage": {"input": 3}});
        if let Some(t) = token {
            b["access_token"] = json!(t);
        }
        b
    };
    // The open data plane, then an unrestricted key.
    let mut key: Option<String> = None;
    for _ in 0..2 {
        let headers: Vec<(&str, &str)> =
            key.iter().map(|k| ("authorization", k.as_str())).collect();
        for token in [None, Some(""), Some("never-leased"), Some("long-expired")] {
            for outcome in ACTING {
                let body = report(outcome, token);
                let r = send(&h.app, json_req("POST", FEEDBACK, body, &headers)).await;
                assert_eq!(r.status, StatusCode::FORBIDDEN, "{outcome}: {}", r.text);
                assert_eq!(r.body["error"]["type"], "permission_error", "{outcome}");
            }
        }
        // One log line however many are refused.
        let lines = cap.lines("feedback rejected");
        assert_eq!(lines.len(), 1 + usize::from(key.is_some()), "{lines:#?}");
        if key.is_none() {
            api_keys_on(&h);
            key = Some(api_key(&h, "open", &[], None));
        }
    }
    assert_untouched(&h, "ag-a");
    assert!(h.mock.posts().is_empty(), "a token was renewed");
    assert_eq!(
        ledger(&h, "ag-a").len(),
        rows,
        "a refused report left a row"
    );

    // The same reports as record-only `usage` are kept, and still do nothing.
    let key = key.unwrap();
    for (i, token) in [None, Some("never-leased"), Some("long-expired")]
        .into_iter()
        .enumerate()
    {
        let mut body = report("usage", token);
        body["report_id"] = json!(format!("rep-usage-{i}"));
        let r = post_as(&h, FEEDBACK, body, &key).await;
        assert_eq!(r.status, StatusCode::OK, "{token:?}: {}", r.text);
        assert_eq!(r.body["locked"], false, "{token:?}");
        assert_eq!(ledger(&h, "ag-a").len(), rows + i + 1, "{token:?}");
    }
    assert_untouched(&h, "ag-a");
}

#[tokio::test]
async fn a_lease_keeps_proving_its_reports_after_a_restart() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    api_keys_on(&h);
    let k1 = api_key(&h, "k1", &[], None);
    let k2 = api_key(&h, "k2", &[], None);
    let narrow = api_key(&h, "narrow", &[MODEL], None);
    let id_of = |name: &str| {
        let keys = h.s.db.list_api_keys().unwrap();
        keys.into_iter().find(|k| k.name == name).unwrap().id
    };
    let r = post_as(&h, GRANT, json!({"model": MODEL}), &k1).await;
    assert_eq!(r.body["account_id"], "ag-a", "{}", r.text);
    let token = r.body["access_token"].as_str().unwrap().to_string();
    let now = Utc::now();
    h.store_lease(
        "ag-b",
        "in-grace",
        Some(&id_of("narrow")),
        now - Duration::minutes(9),
    );
    h.store_lease(
        "ag-b",
        "expired",
        Some(&id_of("narrow")),
        now - Duration::minutes(11),
    );

    // Same storage, nothing in memory.
    let restarted = build_router(&h.s);
    let report = async |account: &str, token: &str, key: Option<&str>| {
        let headers: Vec<(&str, &str)> = key.iter().map(|k| ("authorization", *k)).collect();
        let body = json!({"account_id": account, "outcome": "quota_exhausted", "model": MODEL,
                          "retry_after_secs": 900, "access_token": token});
        send(&restarted, json_req("POST", FEEDBACK, body, &headers)).await
    };
    for (what, account, token, key) in [
        ("another key", "ag-a", token.as_str(), &k2),
        ("another account", "ag-b", token.as_str(), &k1),
        ("another token", "ag-a", "never-leased", &k1),
        ("an expired lease", "ag-b", "expired", &narrow),
    ] {
        let r = report(account, token, Some(key)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{what}: {}", r.text);
        assert_eq!(r.body["error"]["type"], "permission_error", "{what}");
    }
    assert_untouched(&h, "ag-a");
    assert_untouched(&h, "ag-b");

    for (account, token, key) in [("ag-a", token.as_str(), &k1), ("ag-b", "in-grace", &narrow)] {
        let r = report(account, token, Some(key)).await;
        assert_eq!(r.status, StatusCode::OK, "{account}: {}", r.text);
        assert_eq!(r.body["locked"], true, "{account}: {}", r.text);
        let fb = ledger(&h, account)
            .into_iter()
            .rev()
            .find(|r| r.entry.kind == LedgerKind::Feedback)
            .unwrap()
            .entry;
        assert_eq!(fb.lease_known, Some(true), "{account}");
    }

    // The open data plane is a caller of its own: a key's lease is no proof
    // there, its own lease is.
    for id in ["ag-a", "ag-b"] {
        h.s.pool.locks().clear(&account_key(id));
    }
    h.s.config
        .update(|c| {
            c.auth.api = ApiAuthMode::None;
            Ok(())
        })
        .unwrap();
    h.store_lease("ag-a", "open-lease", None, now + Duration::hours(1));
    let r = report("ag-a", &token, None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    let r = report("ag-a", "open-lease", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["locked"], true, "{}", r.text);
}

#[tokio::test]
async fn every_lessee_of_a_shared_token_may_report_on_it() {
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    api_keys_on(&h);
    let k1 = api_key(&h, "k1", &[], None);
    let k2 = api_key(&h, "k2", &[], None);
    let k3 = api_key(&h, "k3", &[], None);
    let mut tokens = Vec::new();
    for key in [&k1, &k2] {
        let r = post_as(&h, GRANT, json!({"model": MODEL}), key).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        tokens.push(r.body["access_token"].as_str().unwrap().to_string());
    }
    assert_eq!(tokens[0], tokens[1]);
    let report = json!({"account_id": "ag-a", "outcome": "rate_limited",
                        "access_token": tokens[0]});
    let r = post_as(&h, FEEDBACK, report.clone(), &k3).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert_untouched(&h, "ag-a");
    // The first lessee, though the token went to another caller since.
    let r = post_as(&h, FEEDBACK, report, &k1).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["locked"], true, "{}", r.text);
}

/// Lease rows that cannot be stored cost no grant and, while the router runs,
/// no caller its reports.
#[tokio::test]
async fn unstored_leases_still_prove_every_callers_reports() {
    let (cap, _guard) = LogCapture::start();
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    api_keys_on(&h);
    let k1 = api_key(&h, "k1", &[], None);
    let k2 = api_key(&h, "k2", &[], None);
    let k3 = api_key(&h, "k3", &[], None);
    h.s.db
        .with(|c| {
            c.execute_batch(
                "CREATE TRIGGER no_leases BEFORE INSERT ON lease_ledger WHEN NEW.kind='lease'
                 BEGIN SELECT RAISE(ABORT, 'no room'); END",
            )
        })
        .unwrap();
    let mut token = String::new();
    for key in [&k1, &k2] {
        let r = post_as(&h, GRANT, json!({"model": MODEL}), key).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        token = r.body["access_token"].as_str().unwrap().to_string();
    }
    assert!(ledger(&h, "ag-a").is_empty(), "no lease row");
    let lines = cap.lines("lease not stored");
    assert_eq!(lines.len(), 2, "{lines:#?}");
    for l in &lines {
        assert!(l.contains(" WARN "), "{l}");
        assert!(l.contains("refused after a restart"), "{l}");
        assert!(!l.contains(&token) && !l.contains(&lease_id(&token)), "{l}");
    }

    let report = |outcome: &str| {
        json!({"account_id": "ag-a", "outcome": outcome, "access_token": token,
               "retry_after_secs": 300, "usage": {"input": 1}})
    };
    for outcome in ["rate_limited", "usage"] {
        let r = post_as(&h, FEEDBACK, report(outcome), &k3).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{outcome}: {}", r.text);
        assert_eq!(r.body["error"]["type"], "permission_error", "{outcome}");
    }
    assert_untouched(&h, "ag-a");
    for (name, key) in [("first", &k1), ("last", &k2)] {
        let r = post_as(&h, FEEDBACK, report("usage"), key).await;
        assert_eq!(r.status, StatusCode::OK, "{name}: {}", r.text);
        assert_eq!(r.body["locked"], false, "{name}: {}", r.text);
        let r = post_as(&h, FEEDBACK, report("rate_limited"), key).await;
        assert_eq!(r.status, StatusCode::OK, "{name}: {}", r.text);
        assert_eq!(r.body["locked"], true, "{name}: {}", r.text);
        h.s.pool.locks().clear(&account_key("ag-a"));
    }
    let known: Vec<_> = ledger(&h, "ag-a")
        .into_iter()
        .filter(|r| r.entry.kind == LedgerKind::Feedback)
        .map(|r| r.entry.lease_known)
        .collect();
    assert_eq!(known, [Some(true); 4]);
    assert!(!cap.text().contains(&token), "token logged");

    // The proof was in memory only: a restart ends it.
    let restarted = build_router(&h.s);
    let req = json_req(
        "POST",
        FEEDBACK,
        report("rate_limited"),
        &[("authorization", &k1)],
    );
    let r = send(&restarted, req).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert_untouched(&h, "ag-a");
}

#[tokio::test]
async fn a_shared_tokens_reports_follow_each_lease_own_sign_in() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-b");
    api_keys_on(&h);
    let k1 = api_key(&h, "k1", &[], None);
    let k2 = api_key(&h, "k2", &[], None);
    h.s.db
        .set_account_meta("ag-a", META_PROJECT_ID, "proj-123")
        .unwrap();
    // One token, leased while the account held one Google account, then
    // another.
    for (key, identity) in [(&k1, "x@example.com"), (&k2, "y@example.com")] {
        store_identity(&h, "ag-a", "access-shared", "refresh-s", Some(identity));
        let body = json!({"model": MODEL, "exclude_accounts": ["ag-b"]});
        let r = post_as(&h, GRANT, body, key).await;
        assert_eq!(r.body["access_token"], "access-shared", "{}", r.text);
    }
    let report = json!({"account_id": "ag-a", "outcome": "rate_limited",
                        "access_token": "access-shared"});
    for (key, locked) in [(&k1, false), (&k2, true)] {
        let r = post_as(&h, FEEDBACK, report.clone(), key).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.body["locked"], locked, "{}", r.text);
    }
}

#[tokio::test]
async fn a_failed_lease_lookup_is_500_and_changes_nothing() {
    let (cap, _guard) = LogCapture::start();
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    let leased = lease_ag_a(&h).await;
    h.s.db
        .with(|c| c.execute_batch("DROP TABLE lease_ledger"))
        .unwrap();
    // Caller text where the account belongs, holding the token itself.
    let token = "ya29.unknown-token-0123456789";
    let account = format!("ag-x\nforged=1 {token}");
    for account in ["ag-a", account.as_str()] {
        for outcome in ACTING {
            let body = json!({"account_id": account, "outcome": outcome, "model": MODEL,
                              "session": "thr-1", "access_token": token});
            let r = h.feedback_as_is(body).await;
            assert_eq!(
                r.status,
                StatusCode::INTERNAL_SERVER_ERROR,
                "{outcome}: {}",
                r.text
            );
            assert_eq!(r.body["error"]["type"], "api_error", "{outcome}");
        }
    }
    assert_untouched(&h, "ag-a");
    assert!(h.mock.posts().is_empty(), "a token was renewed");
    // One line per account, its text scrubbed and on one line.
    let lines = cap.lines("could not read the lease ledger");
    assert_eq!(lines.len(), 2, "{lines:#?}");
    let all = cap.text();
    assert!(!all.contains(token), "token logged:\n{all}");
    assert!(
        !all.lines().any(|l| l.starts_with("forged=1")),
        "forged line:\n{all}"
    );

    // A lease still in memory needs no lookup, nor does `usage`.
    let r = h
        .feedback_as_is(json!({"account_id": "ag-a", "outcome": "usage", "access_token": token}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = quota_exhausted_on(&h, &leased).await;
    assert_eq!(r.body["locked"], true, "{}", r.text);
}

/// Store `id`'s credential for Google account `identity` (`account_ref`),
/// valid for an hour.
fn store_identity(h: &H, id: &str, access: &str, refresh: &str, identity: Option<&str>) {
    h.store_cred(
        id,
        &OAuthCredential {
            access_token: access.into(),
            refresh_token: Some(refresh.into()),
            expires_at: Some(Utc::now() + Duration::hours(1)),
            account_ref: identity.map(str::to_string),
            ..Default::default()
        },
    );
}

/// Lease `ag-a`'s token (its project already known): the token.
async fn lease_ag_a(h: &H) -> String {
    h.s.db
        .set_account_meta("ag-a", META_PROJECT_ID, "proj-123")
        .unwrap();
    let r = h
        .grant(json!({"model": MODEL, "exclude_accounts": ["ag-b"]}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account_id"], "ag-a", "{}", r.text);
    r.body["access_token"].as_str().unwrap().to_string()
}

async fn quota_exhausted_on(h: &H, token: &str) -> Resp {
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "quota_exhausted",
                         "model": MODEL, "access_token": token}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    r
}

#[tokio::test]
async fn an_ok_on_another_sign_ins_token_never_lifts_the_new_verification_flag() {
    use pill_router_acp::validation::{META_VALIDATION_OBSERVED, validation_latched_at};
    let h = harness(&["ag-a", "ag-b"]).await;
    store_identity(&h, "ag-a", "access-x", "refresh-x", Some("x@example.com"));
    h.store_valid("ag-b");
    let old = lease_ag_a(&h).await;
    // ag-a now holds another Google account, which Google wants verified.
    store_identity(&h, "ag-a", "access-y", "refresh-y", Some("y@example.com"));
    let r = h
        .feedback(
            json!({"account_id": "ag-a", "outcome": "validation_required",
                         "reason": VERIFY_BANNER}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let settled = (Utc::now() - Duration::seconds(120)).to_rfc3339();
    h.s.db
        .set_account_meta("ag-a", META_VALIDATION_OBSERVED, &settled)
        .unwrap();
    // A session still on the first account's token says all is well.
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "ok", "access_token": old}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.body,
        json!({"ok": true, "account_id": "ag-a", "locked": false})
    );
    assert!(validation_latched_at(&h.s.db, "ag-a").unwrap().is_some());
    assert!(h.s.pool.quotas().get("ag-a").unwrap().validation_required);
    let r = h.grant(json!({"model": MODEL})).await;
    assert_eq!(r.body["account_id"], "ag-b", "{}", r.text);
}

#[tokio::test]
async fn signing_the_same_google_account_in_again_keeps_old_tokens_reports_landing() {
    let h = harness(&["ag-a", "ag-b"]).await;
    store_identity(&h, "ag-a", "access-x1", "refresh-x1", Some("x@example.com"));
    h.store_valid("ag-b");
    let old = lease_ag_a(&h).await;
    // A new sign-in of the same Google account: a new grant, same identity.
    store_identity(&h, "ag-a", "access-x2", "refresh-x2", Some("x@example.com"));
    let r = quota_exhausted_on(&h, &old).await;
    assert_eq!(r.body["locked"], true, "{}", r.text);
}

#[tokio::test]
async fn another_google_account_under_the_same_id_drops_old_tokens_reports() {
    let h = harness(&["ag-a", "ag-b"]).await;
    store_identity(&h, "ag-a", "access-x", "refresh-x", Some("x@example.com"));
    h.store_valid("ag-b");
    let old = lease_ag_a(&h).await;
    store_identity(&h, "ag-a", "access-y", "refresh-y", Some("y@example.com"));
    let rows = ledger(&h, "ag-a").len();
    let r = quota_exhausted_on(&h, &old).await;
    assert_eq!(
        r.body,
        json!({"ok": true, "account_id": "ag-a", "locked": false})
    );
    assert!(
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .is_none()
    );
    assert_eq!(ledger(&h, "ag-a").len(), rows);
}

#[tokio::test]
async fn a_renewal_that_rotates_the_refresh_token_keeps_old_tokens_reports_landing() {
    let h = harness(&["ag-a", "ag-b"]).await;
    store_identity(&h, "ag-a", "access-x1", "refresh-x1", Some("x@example.com"));
    h.store_valid("ag-b");
    let old = lease_ag_a(&h).await;
    // The token is about to expire: the next grant renews it, and Google
    // rotates the refresh token.
    h.store_cred(
        "ag-a",
        &OAuthCredential {
            access_token: "access-x1".into(),
            refresh_token: Some("refresh-x1".into()),
            expires_at: Some(Utc::now() + Duration::seconds(60)),
            account_ref: Some("x@example.com".into()),
            ..Default::default()
        },
    );
    h.mock.reply(
        "refresh-x1",
        200,
        json!({"access_token": "access-x2", "refresh_token": "refresh-x2",
               "expires_in": 3599, "token_type": "Bearer"}),
    );
    let renewed = lease_ag_a(&h).await;
    assert_eq!(renewed, "access-x2");
    let v = load_vault_credential(&h.s.db, &h.s.vault, AG, "ag-a")
        .unwrap()
        .unwrap();
    assert_eq!(v.refresh_token.as_ref().unwrap().expose(), "refresh-x2");
    let r = quota_exhausted_on(&h, &old).await;
    assert_eq!(r.body["locked"], true, "{}", r.text);
}

#[tokio::test]
async fn a_token_whose_credential_is_gone_is_dropped() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let old = lease_ag_a(&h).await;
    // The stored account (and its credential) is gone; the config still
    // names it.
    assert!(h.s.db.delete_account("ag-a").unwrap());
    let r = quota_exhausted_on(&h, &old).await;
    assert_eq!(
        r.body,
        json!({"ok": true, "account_id": "ag-a", "locked": false})
    );
    assert!(
        h.s.pool
            .locks()
            .get(&account_key("ag-a"), Utc::now())
            .is_none()
    );
}

#[tokio::test]
async fn a_credential_that_cannot_be_read_lets_the_report_act_as_before() {
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    let old = lease_ag_a(&h).await;
    h.s.db
        .set_account_credential(
            &h.s.vault,
            "ag-a",
            &pill_router_core::SecretString::new("not a credential"),
            None,
        )
        .unwrap();
    assert!(load_vault_credential(&h.s.db, &h.s.vault, AG, "ag-a").is_err());
    let r = quota_exhausted_on(&h, &old).await;
    assert_eq!(r.body["locked"], true, "{}", r.text);
}

/// Everything logged on this thread while the guard lives (all levels).
///
/// One global subscriber writes each event to its own thread's capture, if
/// any: a scoped (`set_default`) subscriber per test is unreliable here, as
/// a parallel test can register a callsite while none is live and its
/// cached interest then hides the event.
#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

thread_local! {
    static CAPTURE: std::cell::RefCell<Option<LogCapture>> = const { std::cell::RefCell::new(None) };
}

/// Writes to the calling thread's [`LogCapture`], else nowhere.
struct ThreadWriter;

impl std::io::Write for ThreadWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        CAPTURE.with(|c| {
            if let Some(cap) = c.borrow().as_ref() {
                cap.0.lock().extend_from_slice(b);
            }
        });
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Ends this thread's capture.
struct CaptureGuard;

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        CAPTURE.with(|c| c.borrow_mut().take());
    }
}

impl LogCapture {
    fn start() -> (Self, CaptureGuard) {
        static GLOBAL: std::sync::Once = std::sync::Once::new();
        GLOBAL.call_once(|| {
            let sub = tracing_subscriber::fmt()
                .with_writer(|| ThreadWriter)
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .finish();
            tracing::subscriber::set_global_default(sub).expect("one global subscriber");
        });
        let cap = Self::default();
        CAPTURE.with(|c| *c.borrow_mut() = Some(cap.clone()));
        (cap, CaptureGuard)
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock()).to_string()
    }
    /// The lines holding `msg`.
    fn lines(&self, msg: &str) -> Vec<String> {
        self.text()
            .lines()
            .filter(|l| l.contains(msg))
            .map(str::to_string)
            .collect()
    }
}

#[tokio::test]
async fn feedback_rejections_log_one_redacted_line_per_key_and_status() {
    let (cap, _guard) = LogCapture::start();
    let h = harness(&["ag-a", "ag-b"]).await;
    h.store_valid("ag-a");
    h.store_valid("ag-b");
    api_keys_on(&h);
    let key = api_key(&h, "open", &[], None);
    let r = post_as(&h, GRANT, json!({"session": "s1"}), &key).await;
    assert_eq!(r.body["account_id"], "ag-a", "{}", r.text);
    let token = r.body["access_token"].as_str().unwrap().to_string();
    let bearer = "Bearer abcdefghijklmnop0123";

    // 400: unknown outcome (token, bearer text, usage and report_id sent).
    let bad_outcome = json!({"account_id": "ag-a", "outcome": "bogus", "access_token": token,
                             "message": bearer, "usage": {"input": 1}, "report_id": "rep-12345"});
    // 400: the token sent where a number belongs (serde quotes it back).
    let echoed = json!({"account_id": "ag-b", "outcome": "ok", "retry_after_secs": token,
                        "access_token": token});
    // 403: the lease is ag-a's.
    let foreign = json!({"account_id": "ag-b", "outcome": "rate_limited", "access_token": token});
    // 404: no such account.
    let unknown = json!({"account_id": "ag-nope", "outcome": "usage"});
    for (body, want) in [
        (&bad_outcome, StatusCode::BAD_REQUEST),
        (&echoed, StatusCode::BAD_REQUEST),
        (&foreign, StatusCode::FORBIDDEN),
        (&unknown, StatusCode::NOT_FOUND),
    ] {
        let r = post_as(&h, FEEDBACK, body.clone(), &key).await;
        assert_eq!(r.status, want, "{body}: {}", r.text);
    }
    // The same (key, account, status) again inside the minute: suppressed.
    for _ in 0..3 {
        let r = post_as(&h, FEEDBACK, bad_outcome.clone(), &key).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
    }

    let lines = cap.lines("feedback rejected");
    assert_eq!(lines.len(), 4, "{lines:#?}");
    let one = |needles: &[&str]| {
        let hits: Vec<_> = lines
            .iter()
            .filter(|l| needles.iter().all(|n| l.contains(n)))
            .collect();
        assert_eq!(hits.len(), 1, "{needles:?}: {lines:#?}");
        hits[0].clone()
    };
    let l400 = one(&["account=\"ag-a\""]);
    for want in [
        " INFO ",
        "status=400",
        "error_type=\"invalid_request_error\"",
        "outcome=\"bogus\"",
        "usage_present=true",
        "report_id_present=true",
        "report_id_len=9",
        "suppressed=0",
        "api_key_id=\"",
    ] {
        assert!(l400.contains(want), "{want}: {l400}");
    }
    assert!(
        l400.contains("error=\"`outcome` must be one of `rate_limited`"),
        "{l400}"
    );
    let echo = one(&["status=400", "account=\"ag-b\""]);
    assert!(
        echo.contains("error=\"invalid request: invalid type"),
        "{echo}"
    );
    assert!(echo.contains("[REDACTED]"), "{echo}");
    assert!(echo.contains("usage_present=false"), "{echo}");
    assert!(echo.contains("report_id_present=false"), "{echo}");
    let l403 = one(&["status=403"]);
    assert!(l403.contains("error_type=\"permission_error\""), "{l403}");
    assert!(l403.contains("account=\"ag-b\""), "{l403}");
    let l404 = one(&["status=404"]);
    assert!(l404.contains("error_type=\"not_found\""), "{l404}");
    assert!(l404.contains("account=\"ag-nope\""), "{l404}");

    // No token, key or secret anywhere in the output, at any level.
    let all = cap.text();
    let api_secret = key.strip_prefix("Bearer ").unwrap();
    for secret in [
        token.as_str(),
        api_secret,
        "abcdefghijklmnop0123",
        &refresh_of("ag-a"),
        &refresh_of("ag-b"),
        CLIENT_SECRET,
        FILE_CLIENT_SECRET,
    ] {
        assert!(!all.contains(secret), "`{secret}` logged:\n{all}");
    }
}

#[tokio::test]
async fn a_repeated_report_id_is_logged_at_info_once() {
    let (cap, _guard) = LogCapture::start();
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    let usage = json!({"account_id": "ag-a", "outcome": "usage", "report_id": "rep-once-1",
                       "usage": {"input": 5}});
    for _ in 0..4 {
        let r = h.feedback(usage.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    }
    let lines = cap.lines("repeated feedback report_id ignored");
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" INFO "), "{}", lines[0]);
    assert!(
        lines[0].contains("report_id=\"rep-once-1\""),
        "{}",
        lines[0]
    );
    assert!(lines[0].contains("account=ag-a"), "{}", lines[0]);
    assert!(cap.lines("feedback rejected").is_empty());
}

#[tokio::test]
async fn caller_text_in_a_rejection_is_logged_quoted_and_escaped() {
    let (cap, _guard) = LogCapture::start();
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    api_keys_on(&h);
    let key = api_key(&h, "restricted", &[MODEL], None);
    // The model is echoed into the 403's message.
    let model = "ag/x\nfoo=bar \u{1b}[31m suppressed=0";
    let r = post_as(
        &h,
        FEEDBACK,
        json!({"account_id": "ag-a", "outcome": "rate_limited", "model": model}),
        &key,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "model_not_allowed");
    let lines = cap.lines("feedback rejected");
    assert_eq!(lines.len(), 1, "{lines:#?}");
    let l = &lines[0];
    assert!(
        l.contains(
            "error=\"model `ag/x foo=bar \\u{1b}[31m suppressed=0` is not allowed for this API key\""
        ),
        "{l}"
    );
    assert!(l.contains("error_type=\"model_not_allowed\""), "{l}");
    assert!(l.trim_end().ends_with("overflow=false suppressed=0"), "{l}");
    let all = cap.text();
    assert!(!all.contains('\u{1b}'), "raw ESC logged:\n{all}");
    assert!(
        !all.lines().any(|l| l.starts_with("foo=bar")),
        "forged line:\n{all}"
    );
}

#[tokio::test]
async fn feedback_rejections_before_the_handler_are_logged_too() {
    let (cap, _guard) = LogCapture::start();
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    let filler = "x".repeat(70 * 1024);
    // 413: over the grant routes' 64 KiB body limit.
    let r = h
        .feedback(json!({"account_id": "ag-a", "outcome": "usage", "message": filler}))
        .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", r.text);

    api_keys_on(&h);
    let usage = json!({"account_id": "ag-a", "outcome": "usage", "usage": {"input": 1}});
    // 401: an unknown key, then no key (same window: suppressed).
    let bogus = "Bearer pr-bogus0123456789abcdefghij";
    let r = post_as(&h, FEEDBACK, usage.clone(), bogus).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.text);
    let r = send(&h.app, json_req("POST", FEEDBACK, usage.clone(), &[])).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.text);
    // 429: a key over its per-minute limit, twice (suppressed).
    let slow = api_key(&h, "slow", &[], Some(1));
    let r = post_as(&h, FEEDBACK, usage.clone(), &slow).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    for _ in 0..2 {
        let r = post_as(&h, FEEDBACK, usage.clone(), &slow).await;
        assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
    }
    // A handler rejection is logged once, by the handler only.
    let open = api_key(&h, "open", &[], None);
    let r = post_as(
        &h,
        FEEDBACK,
        json!({"account_id": "ag-a", "outcome": "bogus"}),
        &open,
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    // Other routes are not this log's business.
    let r = post_as(&h, GRANT, json!({}), bogus).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.text);

    let lines = cap.lines("feedback rejected");
    assert_eq!(lines.len(), 4, "{lines:#?}");
    let one = |needle: &str| {
        let hits: Vec<_> = lines.iter().filter(|l| l.contains(needle)).collect();
        assert_eq!(hits.len(), 1, "{needle}: {lines:#?}");
        hits[0].clone()
    };
    let unknown = [
        "account=\"-\"",
        "outcome=\"-\"",
        "usage_present=-",
        "report_id_present=-",
        "report_id_len=-",
    ];
    let l413 = one("status=413");
    for want in unknown.iter().chain(&[
        "error_type=\"request_too_large\"",
        "api_key_id=\"-\"",
        "error=\"-\"",
    ]) {
        assert!(l413.contains(want), "{want}: {l413}");
    }
    let l401 = one("status=401");
    for want in unknown.iter().chain(&[
        "error_type=\"authentication_error\"",
        "error=\"invalid API key\"",
        "api_key_id=\"-\"",
        "suppressed=0",
    ]) {
        assert!(l401.contains(want), "{want}: {l401}");
    }
    let l429 = one("status=429");
    for want in unknown.iter().chain(&[
        "error_type=\"rate_limit_error\"",
        "error=\"API key rate limit\"",
        "api_key_id=\"key_",
    ]) {
        assert!(l429.contains(want), "{want}: {l429}");
    }
    let l400 = one("status=400");
    assert!(l400.contains("account=\"ag-a\""), "{l400}");

    // No key, token or body text anywhere in the output.
    let all = cap.text();
    for secret in [
        "pr-bogus0123456789abcdefghij",
        slow.strip_prefix("Bearer ").unwrap(),
        open.strip_prefix("Bearer ").unwrap(),
        &"x".repeat(64),
    ] {
        assert!(!all.contains(secret), "`{secret}` logged:\n{all}");
    }
}

#[tokio::test]
async fn gate_and_body_rejections_name_the_callers_key() {
    let (cap, _guard) = LogCapture::start();
    let h = harness(&["ag-a"]).await;
    h.store_valid("ag-a");
    api_keys_on(&h);
    let new_key = |name: &str, cap_usd: Option<f64>, expires_at: Option<DateTime<Utc>>| {
        let (rec, key) =
            h.s.db
                .create_api_key(&NewApiKey {
                    name: name.into(),
                    monthly_cap_usd: cap_usd,
                    expires_at,
                    ..Default::default()
                })
                .unwrap();
        (rec.id, format!("Bearer {}", key.expose()))
    };
    let usage = json!({"account_id": "ag-a", "outcome": "usage", "usage": {"input": 1}});

    // 413 from an admitted key, with a token-shaped value in the body:
    // logged once, by the handler, with its id (the second is suppressed).
    let (open_id, open) = new_key("open", None, None);
    let big = json!({"account_id": "ag-a", "outcome": "usage",
                     "access_token": "ya29.bodysecret0123456789",
                     "message": "x".repeat(70 * 1024)});
    for _ in 0..2 {
        let r = post_as(&h, FEEDBACK, big.clone(), &open).await;
        assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", r.text);
        // The answer is axum's own extractor rejection, unchanged.
        assert_eq!(
            r.text,
            "Failed to buffer the request body: length limit exceeded"
        );
    }
    // 401: an expired key.
    let (old_id, old) = new_key("old", None, Some(Utc::now() - Duration::hours(1)));
    let r = post_as(&h, FEEDBACK, usage.clone(), &old).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.text);
    // 429: a key over its monthly cap.
    let (capped_id, capped) = new_key("capped", Some(0.5), None);
    h.s.db
        .add_api_key_spend(&capped_id, 1.0, Utc::now())
        .unwrap();
    let r = post_as(&h, FEEDBACK, usage.clone(), &capped).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "budget_exceeded", "{}", r.text);

    let lines = cap.lines("feedback rejected");
    assert_eq!(lines.len(), 3, "{lines:#?}");
    let one = |needle: &str| {
        let hits: Vec<_> = lines.iter().filter(|l| l.contains(needle)).collect();
        assert_eq!(hits.len(), 1, "{needle}: {lines:#?}");
        hits[0].clone()
    };
    let unknown = [
        "account=\"-\"",
        "outcome=\"-\"",
        "usage_present=-",
        "report_id_present=-",
        "report_id_len=-",
        "overflow=false",
        "suppressed=0",
    ];
    let open_line = format!("api_key_id=\"{open_id}\"");
    let l413 = one("status=413");
    for want in unknown.iter().copied().chain([
        "error_type=\"request_too_large\"",
        "error=\"-\"",
        open_line.as_str(),
    ]) {
        assert!(l413.contains(want), "{want}: {l413}");
    }
    let old_line = format!("api_key_id=\"{old_id}\"");
    let l401 = one("status=401");
    for want in unknown.iter().copied().chain([
        "error_type=\"authentication_error\"",
        "error=\"API key expired\"",
        old_line.as_str(),
    ]) {
        assert!(l401.contains(want), "{want}: {l401}");
    }
    let capped_line = format!("api_key_id=\"{capped_id}\"");
    let l429 = one("status=429");
    for want in unknown.iter().copied().chain([
        "error_type=\"budget_exceeded\"",
        "error=\"API key monthly USD cap reached\"",
        capped_line.as_str(),
    ]) {
        assert!(l429.contains(want), "{want}: {l429}");
    }

    // No key (nor any prefix of it) and no body text, at any level.
    let all = cap.text();
    for key in [&open, &old, &capped] {
        let prefix: String = key
            .strip_prefix("Bearer ")
            .unwrap()
            .chars()
            .take(12)
            .collect();
        assert!(!all.contains(&prefix), "`{prefix}` logged:\n{all}");
    }
    for body_text in ["bodysecret", &"x".repeat(64)] {
        assert!(!all.contains(body_text), "`{body_text}` logged:\n{all}");
    }
}

/// A router restarted with hard locks still running in the lease ledger puts
/// them back as they were: those accounts are never leased (no re-probe),
/// an account whose lock ran out is, and nothing is extended or rewritten.
#[tokio::test]
async fn restart_restores_running_hard_locks_from_the_ledger() {
    // Whole seconds: the ledger keeps microseconds.
    let now = DateTime::from_timestamp(Utc::now().timestamp(), 0).unwrap();
    let weekly = now + Duration::days(6);
    let hour = now + Duration::minutes(40);
    let model_until = now + Duration::hours(3);
    let lock = |acct: &str, model: Option<&str>, until| {
        let mut e = NewLedgerEntry::new(
            now - Duration::minutes(20),
            LedgerKind::Lock,
            SOURCE_ROUTER,
            acct,
        );
        e.model = model.map(Into::into);
        e.lock_kind = Some("hard".into());
        e.lock_until = Some(until);
        e.reason = Some("grant:quota_exhausted".into());
        e
    };
    let seeded = [
        lock("ag-weekly", None, weekly),
        lock("ag-hour", None, hour),
        lock("ag-ended", None, now - Duration::minutes(5)),
        // Another model of an account: only that pair stays locked.
        lock("ag-ended", Some(IMAGE_MODEL), model_until),
        // No longer configured.
        lock("ag-gone", None, weekly),
    ];
    let h = harness_seeded(&["ag-weekly", "ag-hour", "ag-ended"], "", |db| {
        for e in &seeded {
            db.insert_ledger_entry(e).unwrap();
        }
    })
    .await;
    for id in ["ag-weekly", "ag-hour", "ag-ended"] {
        h.store_valid(id);
    }
    let locks = h.s.pool.locks();
    let at = Utc::now();
    for (key, until) in [
        (account_key("ag-weekly"), weekly),
        (account_key("ag-hour"), hour),
        (account_model_key("ag-ended", IMAGE_MODEL), model_until),
    ] {
        let l = locks
            .get(&key, at)
            .unwrap_or_else(|| panic!("{key} not restored"));
        assert_eq!((l.kind, l.until), (LockKind::Hard, until), "{key}");
        assert_eq!(l.reason, "grant:quota_exhausted", "{key}");
    }
    assert!(locks.get(&account_key("ag-ended"), at).is_none());
    assert!(locks.get(&account_key("ag-gone"), at).is_none());
    // Restoring wrote no new ledger rows.
    let rows =
        h.s.db
            .ledger_entries(None, now - Duration::days(1), now + Duration::days(1))
            .unwrap();
    assert_eq!(rows.len(), seeded.len());

    // The first two accounts rank first, but only the third is leased.
    for _ in 0..3 {
        let r = h.grant(json!({"model": MODEL})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.body["account_id"], "ag-ended");
    }
    // Bracket the request: the router reads its clock somewhere in between,
    // so the expected `Retry-After` follows from these two instants rather
    // than from how long the test has been running.
    let before = Utc::now();
    let r = h
        .grant(json!({"model": MODEL, "exclude_accounts": ["ag-ended"]}))
        .await;
    let after = Utc::now();
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
    // The soonest stored end, not a fresh hour: whole seconds until `hour`,
    // rounded up as the router does.
    let secs_until = |t: DateTime<Utc>| ((hour - t).num_milliseconds() + 999).div_euclid(1000);
    let (lo, hi) = (secs_until(after), secs_until(before));
    let got = retry_after(&r);
    assert!((lo..=hi).contains(&got), "{got} not in [{lo}, {hi}]");
    // Nothing went upstream for the locked accounts.
    for id in ["ag-weekly", "ag-hour"] {
        assert!(!h.mock.posts().contains(&refresh_of(id)), "{id} refreshed");
        let calls = h.mock.cc_calls.lock();
        assert!(calls.iter().all(|c| c.1 != access_of(id)), "{id} re-probed");
    }
}

/// Drive `call` until the token endpoint was asked, which holds its answer.
async fn until_asked(h: &H, call: impl Future<Output = Resp>) {
    let asked = async {
        while h.mock.posts().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        r = call => panic!("ended before its answer: {}", r.text),
        r = tokio::time::timeout(std::time::Duration::from_secs(60), asked) => {
            r.expect("the token endpoint was never asked");
        }
    }
}

/// Leases (and feedback on a refused token) that wait for the account's
/// renewal and give up send no renewal of their own: a live one waits for
/// the exchange under way alone.
#[tokio::test]
async fn a_lease_dropped_while_it_waits_for_its_turn_renews_nothing() {
    let refused = json!({"account_id": "ag-a", "outcome": "unauthorized", "access_token": "old-a"});
    for queued in [None, Some(refused)] {
        let h = harness(&["ag-a"]).await;
        h.store("ag-a", "old-a", Some(Utc::now() + Duration::seconds(60)));
        h.store_lease("ag-a", "old-a", None, Utc::now() + Duration::seconds(60));
        // Every renewal that is sent fails, so none spares the next one.
        h.mock
            .reply(&refresh_of("ag-a"), 503, json!({"error": "unavailable"}));
        h.mock.held.send_replace(true);
        until_asked(&h, h.grant(json!({}))).await;
        for _ in 0..3 {
            let waiting = async {
                match &queued {
                    None => h.grant(json!({})).await,
                    Some(body) => h.feedback(body.clone()).await,
                }
            };
            tokio::pin!(waiting);
            assert!(futures::poll!(&mut waiting).is_pending(), "{queued:?}");
        }
        let live = h.grant(json!({}));
        tokio::pin!(live);
        assert!(futures::poll!(&mut live).is_pending(), "{queued:?}");
        assert_eq!(h.mock.posts().len(), 1, "{queued:?}");

        h.mock.held.send_replace(false);
        let r = live.await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
        // Behind whatever is still queued; it names a token nobody holds, so
        // it sends nothing itself.
        h.s.harness
            .antigravity_token_rejected("ag-a", "another-token")
            .await
            .unwrap();
        // The first one's and the live one's own.
        assert_eq!(h.mock.posts().len(), 2, "{queued:?}");
    }
}

/// An account removed while a lease renews its token stays removed, whatever
/// the token endpoint answers.
#[tokio::test]
async fn an_account_removed_during_a_renewal_leaves_nothing_behind() {
    use pill_router_acp::credentials::{
        META_HOME_WRITTEN, META_RENEWAL_REJECTED, META_VAULT_WRITTEN,
    };
    for refused in [false, true] {
        let h = harness(&["ag-a"]).await;
        h.store("ag-a", "old-a", Some(Utc::now() + Duration::seconds(60)));
        if refused {
            h.mock
                .reply(&refresh_of("ag-a"), 401, json!({"error": "invalid_grant"}));
        }
        h.mock.held.send_replace(true);
        let lease = h.grant(json!({}));
        tokio::pin!(lease);
        until_asked(&h, &mut lease).await;
        h.s.control
            .account_remove(json!({"account_id": "ag-a"}))
            .await
            .unwrap();

        h.mock.held.send_replace(false);
        let r = lease.await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
        assert!(h.s.db.get_account("ag-a").unwrap().is_none());
        assert!(!h.home("ag-a").exists(), "refused {refused}");
        for key in [META_RENEWAL_REJECTED, META_VAULT_WRITTEN, META_HOME_WRITTEN] {
            let left = h.s.db.account_meta("ag-a", key).unwrap();
            assert_eq!(left, None, "refused {refused}: {key}");
        }
    }
}
