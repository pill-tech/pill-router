mod common;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use base64::Engine;
use common::{Env, base_config, env_with, serve};
use parking_lot::Mutex;
use pill_router_acp::signin::{SigninSettings, TokenFormat, pkce_challenge};
use pill_router_acp::{AcpError, PollerLoop, SigninKind, SigninManager};
use pill_router_core::netguard::{HostLookup, LookupFuture};
use pill_router_core::{CoreError, OAuthCredential, OutboundClient, SubscriptionProvider};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::time::Duration;

type Seen = Arc<Mutex<Vec<Map<String, Value>>>>;

fn b64(v: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v)
}

async fn token(
    State(seen): State<Seen>,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, Json<Value>) {
    let is_json = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|c| c.contains("json"));
    let fields: Map<String, Value> = if is_json {
        serde_json::from_str(&body).unwrap()
    } else {
        url::form_urlencoded::parse(body.as_bytes())
            .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
            .collect()
    };
    let code = fields["code"].as_str().unwrap().to_string();
    seen.lock().push(fields);
    if code == "bad" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant", "error_description": "code expired"})),
        );
    }
    // Google issues plain OIDC claims; OpenAI adds its own account claims.
    let claims = if code.starts_with("ag") {
        json!({"email": "person@example.invalid", "sub": "sub-1"})
    } else {
        json!({"https://api.openai.com/auth": {"chatgpt_account_id": "acc-123", "chatgpt_plan_type": "pro"}, "email": "person@example.invalid", "sub": "sub-1"})
    };
    let id_token = format!("e30.{}.sig", b64(claims.to_string().as_bytes()));
    let mut reply = json!({
        "access_token": format!("at-{code}"),
        "refresh_token": "rt-secret-value",
        "id_token": id_token,
        "expires_in": match code.rsplit('-').next() {
            Some("absurd") => json!(1e30),
            Some("millennia") => json!(1.8e12),
            Some("null") => json!(null),
            Some("text") => json!("3600s"),
            _ => json!(3600),
        }
    });
    if code.ends_with("missing") {
        reply.as_object_mut().unwrap().remove("expires_in");
    }
    // `ends=<JSON>`: what the answer says of the login's end.
    if let Some((_, ends)) = code.split_once("ends=") {
        reply["refresh_token_expires_in"] = serde_json::from_str(ends).unwrap();
    }
    (StatusCode::OK, Json(reply))
}

async fn mock_provider() -> (String, Seen) {
    let seen: Seen = Arc::default();
    let app = axum::Router::new()
        .route("/oauth/token", post(token))
        .route(
            "/api/oauth/usage",
            get(|| async {
                Json(json!({
                    "five_hour": {"utilization": 5, "resets_at": "2030-01-01T05:00:00Z"},
                    "seven_day": {"utilization": 20, "resets_at": "2030-01-07T00:00:00Z"},
                    "cedar_ember": [{"id": "ce_1", "scope": "all"}]
                }))
            }),
        )
        .route(
            "/api/oauth/profile",
            get(|| async {
                Json(json!({"organization": {"rate_limit_tier": "default_claude_max_20x"}}))
            }),
        )
        .with_state(seen.clone());
    (serve(app).await, seen)
}

fn manager(e: &Env, settings: SigninSettings) -> SigninManager {
    manager_with(e, settings, OutboundClient::new(Duration::from_secs(10)))
}

fn manager_with(e: &Env, settings: SigninSettings, http: OutboundClient) -> SigninManager {
    let pollers =
        PollerLoop::default_pollers(&e.config, &e.data_dir(), http.clone(), &e.db, &e.vault);
    SigninManager::new(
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

async fn setup() -> (Env, String, Seen, SigninSettings) {
    let (base, seen) = mock_provider().await;
    let mut cfg = base_config("strict_priority");
    cfg.pollers.anthropic_base_url = base.clone();
    cfg.pollers.openai_base_url = base.clone();
    let e = env_with(cfg);
    let mut s = SigninSettings::default();
    for ep in [&mut s.claude_code, &mut s.codex, &mut s.antigravity] {
        ep.token_url = format!("{base}/oauth/token");
    }
    s.claude_code.client_id = Some("test-client".into());
    (e, base, seen, s)
}

fn query(url: &str, key: &str) -> String {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.to_string())
        .unwrap()
}

#[tokio::test]
async fn pkce_flow_with_callback_url_seals_credential_and_adds_account() {
    let (e, _base, seen, settings) = setup().await;
    let m = manager(&e, settings);
    let start = m
        .start_signin(SubscriptionProvider::ClaudeCode, "Work")
        .await
        .unwrap();
    assert_eq!(start.kind, SigninKind::OauthUrl);
    assert_eq!(query(&start.auth_url, "client_id"), "test-client");
    assert_eq!(query(&start.auth_url, "code_challenge_method"), "S256");
    let state = query(&start.auth_url, "state");
    let challenge = query(&start.auth_url, "code_challenge");

    // A code minted for a different sign-in is refused and the flow survives.
    let err = m
        .complete_signin(&start.flow_id, "code1#not-the-state")
        .await
        .unwrap_err();
    assert!(matches!(err, AcpError::Signin(ref s) if s.contains("state mismatch")));
    assert_eq!(m.pending().await, 1);

    let cb = format!("https://console.example/oauth/code/callback?code=code1&state={state}");
    let res = m.complete_signin(&start.flow_id, &cb).await.unwrap();
    assert_eq!(res.account_id, "cc-work");
    assert_eq!(res.status, "active");
    assert_eq!(res.plan_tier.as_deref(), Some("max_20x"));
    assert_eq!(m.pending().await, 0);

    // PKCE verifier matches the challenge; JSON format for Claude carries state.
    let sent = seen.lock()[0].clone();
    let verifier = sent["code_verifier"].as_str().unwrap();
    assert_eq!(pkce_challenge(verifier), challenge);
    assert_eq!(sent["state"], state.as_str());
    assert_eq!(sent["grant_type"], "authorization_code");

    // Sealed in the vault, never in plaintext at rest.
    let secret =
        e.db.account_credential_secret(&e.vault, "cc-work")
            .unwrap()
            .unwrap();
    let cred = OAuthCredential::from_secret(&secret).unwrap();
    assert_eq!(cred.access_token.expose(), "at-code1");
    let raw: Vec<u8> =
        e.db.with(|c| {
            c.query_row(
                "SELECT credential_ct FROM accounts WHERE id='cc-work'",
                [],
                |r| r.get(0),
            )
        })
        .unwrap();
    assert!(!String::from_utf8_lossy(&raw).contains("at-code1"));

    // Added to the live config on HTTP OAuth (Claude Code's default for a
    // new account), and probed into the quota graph.
    let cfg = e.config.current();
    let acct = cfg.account("cc-work").unwrap();
    assert!(acct.http_oauth_enabled);
    assert_eq!(acct.label, "Work");
    let q = e.pool.quotas().get("cc-work").unwrap();
    assert_eq!(q.buckets.len(), 2);
    assert_eq!(e.db.list_grants().unwrap()[0].id, "cc-work:ce_1");

    // Nothing secret in any public output.
    for s in [
        format!("{start:?}"),
        serde_json::to_string(&start).unwrap(),
        format!("{res:?}"),
        serde_json::to_string(&res).unwrap(),
    ] {
        for needle in ["at-code1", "rt-secret-value", verifier] {
            assert!(!s.contains(needle), "{needle} leaked in {s}");
        }
    }

    // Finished flows cannot be replayed.
    assert!(m.complete_signin(&start.flow_id, &cb).await.is_err());
}

#[tokio::test]
async fn pasted_platform_claude_callback_url_sends_its_code_and_state() {
    let (e, _base, seen, settings) = setup().await;
    let m = manager(&e, settings);
    let start = m
        .start_signin(SubscriptionProvider::ClaudeCode, "Platform")
        .await
        .unwrap();
    let state = query(&start.auth_url, "state");
    // The full URL the platform.claude.com callback page shows, pasted as is.
    let pasted = format!(
        "  https://platform.claude.com/oauth/code/callback?code=plat-code-1&state={state}\n"
    );
    let res = m.complete_signin(&start.flow_id, &pasted).await.unwrap();
    assert_eq!(res.account_id, "cc-platform");
    let sent = seen.lock()[0].clone();
    assert_eq!(sent["code"], "plat-code-1");
    assert_eq!(sent["state"], state.as_str());
    assert_eq!(
        sent["redirect_uri"],
        "https://platform.claude.com/oauth/code/callback"
    );
    let cred = OAuthCredential::from_secret(
        &e.db
            .account_credential_secret(&e.vault, "cc-platform")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cred.access_token.expose(), "at-plat-code-1");
}

#[tokio::test]
async fn bare_code_and_code_hash_state_with_form_exchange() {
    let (e, _base, seen, settings) = setup().await;
    let m = manager(&e, settings);

    let s1 = m
        .start_signin(SubscriptionProvider::Codex, "")
        .await
        .unwrap();
    let r1 = m.complete_signin(&s1.flow_id, "plain-code").await.unwrap();
    assert!(r1.account_id.starts_with("codex-"));
    let cred = OAuthCredential::from_secret(
        &e.db
            .account_credential_secret(&e.vault, &r1.account_id)
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cred.account_ref.as_deref(), Some("acc-123"));
    assert_eq!(cred.plan_tier.as_deref(), Some("pro"));
    assert!(cred.id_token.is_some());
    let sent = seen.lock()[0].clone();
    assert_eq!(sent["client_id"], "app_EMoamEEZ73f0CkXaXp7hrann");
    assert!(sent.get("state").is_none(), "form exchange omits state");

    let s2 = m
        .start_signin(SubscriptionProvider::Codex, "home")
        .await
        .unwrap();
    let state = query(&s2.auth_url, "state");
    let r2 = m
        .complete_signin(&s2.flow_id, &format!("code2#{state}"))
        .await
        .unwrap();
    assert_eq!(r2.account_id, "codex-home");

    // A second sign-in with the same label gets a unique id.
    let s3 = m
        .start_signin(SubscriptionProvider::Codex, "home")
        .await
        .unwrap();
    let r3 = m.complete_signin(&s3.flow_id, "code3").await.unwrap();
    assert_eq!(r3.account_id, "codex-home-2");
    // New Codex accounts still start ACP-only.
    let cfg = e.config.current();
    for id in [&r1.account_id, &r2.account_id, &r3.account_id] {
        assert!(!cfg.account(id).unwrap().http_oauth_enabled, "{id}");
    }

    // Token endpoint failures are reported without leaking the request.
    let s4 = m
        .start_signin(SubscriptionProvider::Codex, "x")
        .await
        .unwrap();
    let err = m
        .complete_signin(&s4.flow_id, "bad")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("HTTP 400") && err.contains("invalid_grant"),
        "{err}"
    );
}

#[tokio::test]
async fn a_pasted_address_needs_the_state_of_its_sign_in() {
    let (e, _base, seen, settings) = setup().await;
    let m = manager(&e, settings);
    let start = m
        .start_signin(SubscriptionProvider::ClaudeCode, "Work")
        .await
        .unwrap();
    for input in [
        "https://platform.claude.com/oauth/code/callback?code=c1",
        "http://localhost:1455/auth/callback#code=c1",
        "code=c1",
        "?code=c1&scope=x",
    ] {
        let err = m.complete_signin(&start.flow_id, input).await.unwrap_err();
        assert!(
            matches!(err, AcpError::Signin(ref s) if s.contains("no `state`")),
            "{input}: {err}"
        );
        assert_eq!(m.pending().await, 1, "{input}");
    }
    assert!(seen.lock().is_empty(), "no code was exchanged");

    // The same flow still ends with the whole address.
    let state = query(&start.auth_url, "state");
    let whole = format!("code=c1&state={state}");
    let res = m.complete_signin(&start.flow_id, &whole).await.unwrap();
    assert_eq!(res.account_id, "cc-work");
}

/// Answers every name with these addresses.
struct Names(Vec<std::net::IpAddr>);

impl HostLookup for Names {
    fn lookup(&self, _: &str) -> LookupFuture {
        let ips = self.0.clone();
        Box::pin(async move { Ok(ips) })
    }
}

fn names(ips: &[&str]) -> OutboundClient {
    let ips = ips.iter().map(|ip| ip.parse().unwrap()).collect();
    OutboundClient::with_lookup(Duration::from_secs(10), Arc::new(Names(ips)))
}

#[tokio::test]
async fn sign_in_codes_only_go_to_allowed_addresses() {
    let (e, base, seen, mut settings) = setup().await;
    let by_name = base.replace("127.0.0.1", "localhost");
    let mixed: &[&str] = &["127.0.0.1", "169.254.169.254"];
    let cases: [(String, &[&str], &str); 5] = [
        (by_name.clone(), mixed, "never allowed"),
        (
            by_name.clone(),
            &["127.0.0.1", "192.168.1.10"],
            "must be https://",
        ),
        (
            "https://169.254.169.254".into(),
            &["127.0.0.1"],
            "never allowed",
        ),
        (
            "http://192.168.1.10".into(),
            &["127.0.0.1"],
            "must be https://",
        ),
        (
            "http://sso.example.test".into(),
            &["127.0.0.1"],
            "must be https://",
        ),
    ];
    for (base, ips, why) in cases {
        settings.codex.token_url = format!("{base}/oauth/token");
        let m = manager_with(&e, settings.clone(), names(ips));
        let s = m.start_signin(SubscriptionProvider::Codex, "x").await;
        let err = m
            .complete_signin(&s.unwrap().flow_id, "code1")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(why), "{base}: {err}");
    }
    assert!(seen.lock().is_empty(), "no code was sent");

    // The same name, once it only leads to this machine.
    settings.codex.token_url = format!("{by_name}/oauth/token");
    let m = manager_with(&e, settings, names(&["127.0.0.1"]));
    let s = m
        .start_signin(SubscriptionProvider::Codex, "x")
        .await
        .unwrap();
    m.complete_signin(&s.flow_id, "code1").await.unwrap();
    assert_eq!(seen.lock().len(), 1);
}

#[tokio::test]
async fn a_sign_in_with_an_absurd_token_lifetime_completes() {
    let (e, _base, _seen, mut settings) = setup().await;
    settings.antigravity.client_id = Some("ag-client".into());
    settings.antigravity.client_secret = Some("ag-client-secret".into());
    let m = manager(&e, settings);
    for (provider, code) in [
        (SubscriptionProvider::ClaudeCode, "absurd"),
        (SubscriptionProvider::Codex, "absurd"),
        (SubscriptionProvider::Antigravity, "ag-absurd"),
    ] {
        let before = chrono::Utc::now();
        let s = m.start_signin(provider, "far").await.unwrap();
        let r = m.complete_signin(&s.flow_id, code).await.unwrap();
        let after = chrono::Utc::now();
        let secret =
            e.db.account_credential_secret(&e.vault, &r.account_id)
                .unwrap()
                .unwrap();
        let cred = OAuthCredential::from_secret(&secret).unwrap();
        assert_eq!(cred.access_token.expose(), format!("at-{code}"));
        assert_eq!(cred.refresh_token.unwrap().expose(), "rt-secret-value");
        if provider == SubscriptionProvider::Antigravity {
            // Its harness is only started on a renewed token when the expiry
            // is known.
            let hour = chrono::Duration::hours(1);
            let at = cred.expires_at.unwrap();
            assert!(before + hour <= at && at <= after + hour, "{at}");
        } else {
            // As when the provider sends no `expires_in`.
            assert_eq!(cred.expires_at, None, "{provider}");
        }
    }
}

/// What is stored of the login of `id`: when it began, and its end.
fn login(e: &Env, id: &str) -> [Option<chrono::DateTime<chrono::Utc>>; 2] {
    use pill_router_core::login_end::{META_ENDS, META_SIGNED_IN};
    [META_SIGNED_IN, META_ENDS].map(|key| {
        let at = e.db.account_meta(id, key).unwrap();
        at.map(|t| t.parse().unwrap())
    })
}

#[tokio::test]
async fn a_claude_code_sign_in_stores_when_its_login_ends() {
    use pill_router_core::login_end::{META_REPORTED, META_REPORTED_SINCE, META_WARNED};
    const DAYS_29: i64 = 29 * 86_400;
    let (e, _base, _seen, settings) = setup().await;
    let m = manager(&e, settings);
    let provider = SubscriptionProvider::ClaudeCode;
    let code = format!("ends={DAYS_29}");

    let before = chrono::Utc::now();
    let s = m.start_signin(provider, "new").await.unwrap();
    let id = m
        .complete_signin(&s.flow_id, &code)
        .await
        .unwrap()
        .account_id;
    let after = chrono::Utc::now();
    let [began, ends] = login(&e, &id).map(Option::unwrap);
    assert!(before <= began && began <= after, "{began}");
    let lasts = chrono::Duration::seconds(DAYS_29);
    assert!(before + lasts <= ends && ends <= after + lasts, "{ends}");

    // Signed in again, each time without a usable date: the sign-in counts,
    // and nothing of the login before it is left.
    let mut last = began;
    for bad in [
        "", "null", "0", "-5", "1e30", "31622401", "\"soon\"", "true", "[9]",
    ] {
        e.db.set_account_meta(&id, META_WARNED, "2026-12-01T00:00:00Z")
            .unwrap();
        e.db.note_login_end(&id, ends, last, last).unwrap();
        let s = m.start(provider, "new", Some(&id)).await.unwrap();
        let code = match bad {
            "" => "plain".to_string(),
            _ => format!("ends={bad}"),
        };
        let r = m.complete_signin(&s.flow_id, &code).await.unwrap();
        assert_eq!((r.account_id, r.status.as_str()), (id.clone(), "active"));
        let [began, ends] = login(&e, &id);
        assert!(began.unwrap() > last, "{bad}");
        assert_eq!(ends, None, "{bad}");
        for key in [META_WARNED, META_REPORTED, META_REPORTED_SINCE] {
            assert_eq!(e.db.account_meta(&id, key).unwrap(), None, "{bad} {key}");
        }
        last = began.unwrap();
    }
}

/// The credential is stored by then and its code spent: when the login ends
/// is all that is missing, for a new account and for one signed in again.
#[tokio::test]
async fn a_sign_in_completes_though_its_date_cannot_be_stored() {
    use pill_router_acp::credentials::load_vault_credential;
    let (e, _base, _seen, settings) = setup().await;
    e.db.with(|c| {
        c.execute_batch(
            "CREATE TRIGGER no_dates BEFORE INSERT ON account_meta
             WHEN NEW.meta_key LIKE 'login%' BEGIN SELECT RAISE(ABORT, 'no dates'); END",
        )
    })
    .unwrap();
    let m = manager(&e, settings);
    let provider = SubscriptionProvider::ClaudeCode;
    let mut id = None;
    for code in ["ends=2505600", "ends=2505601"] {
        let s = m.start(provider, "new", id.as_deref()).await.unwrap();
        let r = m.complete_signin(&s.flow_id, code).await.unwrap();
        assert_eq!(r.status, "active", "{code}");
        assert_eq!(login(&e, &r.account_id), [None, None], "{code}");
        let cred = load_vault_credential(&e.db, &e.vault, provider, &r.account_id);
        assert!(cred.unwrap().is_some(), "{code}");
        assert!(
            e.config.current().account(&r.account_id).is_some(),
            "{code}"
        );
        assert!(
            !e.pool
                .quotas()
                .get(&r.account_id)
                .is_some_and(|q| q.needs_signin)
        );
        id = Some(r.account_id);
    }
}

#[tokio::test]
async fn other_providers_store_no_login_end() {
    let (e, _base, _seen, mut settings) = setup().await;
    settings.antigravity.client_id = Some("ag-client".into());
    settings.antigravity.client_secret = Some("ag-client-secret".into());
    let m = manager(&e, settings);
    for (provider, code) in [
        (SubscriptionProvider::Codex, "ends=2505600"),
        (SubscriptionProvider::Antigravity, "ag-ends=2505600"),
    ] {
        let s = m.start_signin(provider, "other").await.unwrap();
        let r = m.complete_signin(&s.flow_id, code).await.unwrap();
        assert_eq!(login(&e, &r.account_id), [None, None], "{provider}");
    }
}

/// The expiry a sign-in to `provider` with `code` stores, and the times just
/// before and after it.
async fn expiry_after_signin(
    provider: SubscriptionProvider,
    code: &str,
) -> (
    chrono::DateTime<chrono::Utc>,
    Option<chrono::DateTime<chrono::Utc>>,
    chrono::DateTime<chrono::Utc>,
) {
    let (e, _base, _seen, mut settings) = setup().await;
    settings.antigravity.client_id = Some("ag-client".into());
    settings.antigravity.client_secret = Some("ag-client-secret".into());
    let m = manager(&e, settings);
    let before = chrono::Utc::now();
    let s = m.start_signin(provider, "x").await.unwrap();
    let r = m.complete_signin(&s.flow_id, code).await.unwrap();
    let after = chrono::Utc::now();
    let secret =
        e.db.account_credential_secret(&e.vault, &r.account_id)
            .unwrap()
            .unwrap();
    let cred = OAuthCredential::from_secret(&secret).unwrap();
    assert_eq!(cred.access_token.expose(), format!("at-{code}"));
    (before, cred.expires_at, after)
}

#[tokio::test]
async fn a_sign_in_for_millennia_has_no_expiry_of_its_own() {
    for provider in [
        SubscriptionProvider::ClaudeCode,
        SubscriptionProvider::Codex,
    ] {
        let (_, at, _) = expiry_after_signin(provider, "millennia").await;
        assert_eq!(at, None, "{provider}");
    }
}

/// Its token is renewed before a harness starts only when an expiry is known.
#[tokio::test]
async fn an_antigravity_sign_in_without_a_usable_lifetime_gets_one_hour() {
    let hour = chrono::Duration::hours(1);
    for code in ["ag-missing", "ag-null", "ag-text", "ag-millennia"] {
        let (before, at, after) =
            expiry_after_signin(SubscriptionProvider::Antigravity, code).await;
        let at = at.unwrap_or_else(|| panic!("{code}: no expiry"));
        assert!(before + hour <= at && at <= after + hour, "{code}: {at}");
    }
}

#[tokio::test]
async fn antigravity_requires_client_id_and_stays_acp_only() {
    let (e, _base, seen, mut settings) = setup().await;
    let m = manager(&e, settings.clone());
    let err = m
        .start_signin(SubscriptionProvider::Antigravity, "g")
        .await
        .unwrap_err();
    assert!(matches!(err, AcpError::Config(ref s) if s.contains("client id")));

    // Google rejects the exchange without the client secret: refuse up front.
    settings.antigravity.client_id = Some("ag-client".into());
    let m = manager(&e, settings.clone());
    let err = m
        .start_signin(SubscriptionProvider::Antigravity, "g")
        .await
        .unwrap_err();
    assert!(matches!(err, AcpError::Config(ref s) if s.contains("client secret")));

    settings.antigravity.client_secret = Some("ag-client-secret".into());
    settings.antigravity.token_format = TokenFormat::Form;
    let m = manager(&e, settings);
    let s = m
        .start_signin(SubscriptionProvider::Antigravity, "g")
        .await
        .unwrap();
    assert_eq!(query(&s.auth_url, "access_type"), "offline");
    assert_eq!(query(&s.auth_url, "state").len(), 43);
    assert!(!s.auth_url.contains("ag-client-secret"));
    let r = m.complete_signin(&s.flow_id, "agcode").await.unwrap();
    assert_eq!(r.provider, SubscriptionProvider::Antigravity);
    assert_eq!(
        seen.lock().last().unwrap()["client_secret"],
        "ag-client-secret"
    );
    let cfg = e.config.current();
    assert!(!cfg.account(&r.account_id).unwrap().http_oauth_enabled);
    // The OIDC id token's email fills the account reference.
    let secret =
        e.db.account_credential_secret(&e.vault, &r.account_id)
            .unwrap()
            .unwrap();
    let cred = pill_router_core::OAuthCredential::from_secret(&secret).unwrap();
    assert_eq!(cred.account_ref.as_deref(), Some("person@example.invalid"));

    // The compliance invariant still blocks turning HTTP OAuth on later.
    let err = e
        .config
        .update(|c| {
            c.accounts
                .iter_mut()
                .find(|a| a.id == r.account_id)
                .unwrap()
                .http_oauth_enabled = true;
            Ok(())
        })
        .unwrap_err();
    assert!(matches!(err, CoreError::Compliance(_)));
}

#[tokio::test]
async fn claude_code_defaults_build_the_current_authorize_url() {
    let (e, _base, _seen, _) = setup().await;
    let m = manager(&e, SigninSettings::default());
    let s = m
        .start_signin(SubscriptionProvider::ClaudeCode, "cc")
        .await
        .unwrap();
    assert!(
        s.auth_url
            .starts_with("https://claude.com/cai/oauth/authorize?"),
        "{}",
        s.auth_url
    );
    assert_eq!(
        query(&s.auth_url, "redirect_uri"),
        "https://platform.claude.com/oauth/code/callback"
    );
    assert_eq!(
        query(&s.auth_url, "client_id"),
        "9d1c250a-e61b-44d9-88ed-5944d1962f5e"
    );
    assert_eq!(
        query(&s.auth_url, "scope"),
        "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload user:plugins"
    );
    let state = query(&s.auth_url, "state");
    assert_eq!(state.len(), 43);
    assert!(
        state
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    );
    let s = m
        .start_signin(SubscriptionProvider::Codex, "cx")
        .await
        .unwrap();
    assert_eq!(query(&s.auth_url, "state").len(), 43);
}

#[tokio::test]
async fn live_signin_settings_follow_config_reloads() {
    use pill_router_acp::SigninSettingsSource;
    let (e, _base, _seen, _) = setup().await;
    let http = OutboundClient::new(Duration::from_secs(10));
    let pollers =
        PollerLoop::default_pollers(&e.config, &e.data_dir(), http.clone(), &e.db, &e.vault);
    let m = SigninManager::new(
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
        e.pool.clone(),
        e.data_dir(),
        http,
        // Config only: OAuth variables in the outer environment must not leak in.
        SigninSettingsSource::ConfigOnly,
        pollers,
    );
    assert!(m.settings().antigravity.client_id.is_none());
    e.config
        .update(|c| {
            c.signin.claude_code = Some(pill_router_core::config::SigninProviderConfig {
                redirect_uri: Some("https://example.invalid/cb".into()),
                ..Default::default()
            });
            Ok(())
        })
        .unwrap();
    assert_eq!(
        m.settings().claude_code.redirect_uri,
        "https://example.invalid/cb"
    );
    let s = m
        .start_signin(SubscriptionProvider::ClaudeCode, "cc")
        .await
        .unwrap();
    assert_eq!(
        query(&s.auth_url, "redirect_uri"),
        "https://example.invalid/cb"
    );
}

#[tokio::test]
async fn muse_device_signin_via_cli() {
    let (e, _base, _seen, settings) = setup().await;
    let m = manager(&e, settings);
    let s = m
        .start_signin(SubscriptionProvider::Muse, "Laptop")
        .await
        .unwrap();
    assert_eq!(s.kind, SigninKind::DeviceCode);
    assert_eq!(s.auth_url, "https://example.invalid/device");
    assert_eq!(s.user_code.as_deref(), Some("WXYZ-1234"));
    let r = m.complete_signin(&s.flow_id, "").await.unwrap();
    assert_eq!(r.account_id, "muse-laptop");
    assert_eq!(r.status, "active");
    assert_eq!(r.plan_tier.as_deref(), Some("plus"));
    let secret =
        e.db.account_credential_secret(&e.vault, "muse-laptop")
            .unwrap()
            .unwrap();
    let cred = OAuthCredential::from_secret(&secret).unwrap();
    assert!(cred.access_token.expose().contains("mock-device-token"));
    let cfg = e.config.current();
    let acct = cfg.account("muse-laptop").unwrap();
    assert_eq!(acct.provider, SubscriptionProvider::Muse);
    assert!(!acct.http_oauth_enabled);
    assert_eq!(e.pool.quotas().get("muse-laptop").unwrap().buckets.len(), 2);
    // `muse login` takes no arguments.
    assert_eq!(login_args(&e), ["login"]);
}

#[tokio::test]
async fn muse_login_args_can_be_overridden() {
    let (e, _base, _seen, mut settings) = setup().await;
    settings.muse_login_args = vec!["login".into(), "--profile".into(), "work".into()];
    let m = manager(&e, settings);
    let s = m
        .start_signin(SubscriptionProvider::Muse, "Work")
        .await
        .unwrap();
    assert_eq!(s.user_code.as_deref(), Some("WXYZ-1234"));
    m.complete_signin(&s.flow_id, "").await.unwrap();
    assert_eq!(login_args(&e), ["login --profile work"]);
}

/// Every `mock-login-args` the mock CLI recorded under the data dir.
fn login_args(e: &Env) -> Vec<String> {
    fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.file_name().is_some_and(|n| n == "mock-login-args") {
                out.push(std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    let mut out = Vec::new();
    walk(&e.data_dir(), &mut out);
    out.iter()
        .map(|a| format!("login {a}").trim().to_string())
        .collect()
}

#[tokio::test]
async fn expired_flows_are_rejected() {
    let (e, _base, _seen, mut settings) = setup().await;
    settings.flow_ttl_secs = 0;
    let m = manager(&e, settings);
    let s = m
        .start_signin(SubscriptionProvider::Codex, "")
        .await
        .unwrap();
    let err = m.complete_signin(&s.flow_id, "c").await.unwrap_err();
    assert!(err.to_string().contains("expired") || err.to_string().contains("unknown"));
}

#[tokio::test]
async fn failed_first_probe_marks_the_account_error_not_active() {
    let (e, _base, _seen, settings) = setup().await;
    e.config
        .update(|c| {
            c.pollers.anthropic_base_url = "http://127.0.0.1:9".into();
            Ok(())
        })
        .unwrap();
    let m = manager(&e, settings);
    let start = m
        .start_signin(SubscriptionProvider::ClaudeCode, "Down")
        .await
        .unwrap();
    let state = query(&start.auth_url, "state");
    let res = m
        .complete_signin(&start.flow_id, &format!("code1#{state}"))
        .await
        .unwrap();
    assert_eq!(res.status, "error");
    assert!(res.probe_error.is_some());
    assert_eq!(
        e.db.get_account(&res.account_id).unwrap().unwrap().status,
        "error"
    );
}

#[tokio::test]
async fn resignin_updates_the_existing_account_in_place() {
    use pill_router_acp::harness::materialize_credential;
    use pill_router_acp::reconcile_home_credential;
    use pill_router_core::quota::AccountQuota;
    use pill_router_core::routing::{LockKind, account_key};

    let (e, _base, _seen, settings) = setup().await;
    let m = manager(&e, settings);
    let now = chrono::Utc::now();

    // `a1` is signed out: stale credential, needs_signin everywhere, locked.
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "old-token");
    e.db.set_account_status("a1", "needs_signin", Some("credential rejected"))
        .unwrap();
    let mut q = AccountQuota::new("a1", SubscriptionProvider::ClaudeCode, now);
    q.needs_signin = true;
    e.pool.quotas().upsert(q);
    e.pool.locks().observe_rejection(
        &account_key("a1"),
        LockKind::Hard,
        now,
        now + chrono::Duration::hours(1),
        "auth",
    );
    // A model the old plan refused, and another account's refusal.
    for key in ["acct:a1:claude-opus-5-5", "acct:a2:claude-opus-5-5"] {
        e.pool.locks().observe_rejection(
            key,
            LockKind::Hard,
            now,
            now + chrono::Duration::hours(1),
            "model not on plan",
        );
    }
    // A learned model exclusion (a day long) goes with a fresh sign-in too.
    let (excluded_for, excluded) = pill_router_core::routing::HarnessRejection::Excluded.lock();
    e.pool.locks().observe_rejection(
        "acct:a1:noauth-x",
        LockKind::Hard,
        now,
        now + excluded_for,
        excluded,
    );
    // The harness home still holds the old credential, with a later expiry
    // than the new one: it must not win reconciliation afterwards.
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    std::fs::create_dir_all(&home).unwrap();
    materialize_credential(
        SubscriptionProvider::ClaudeCode,
        &home,
        &OAuthCredential {
            access_token: "old-token".into(),
            expires_at: Some(now + chrono::Duration::days(30)),
            ..Default::default()
        },
    )
    .unwrap();
    // The plan is already known, so the sign-in must not rewrite the config.
    e.config
        .update(|c| {
            c.accounts[0].plan_tier = "max_20x".into();
            Ok(())
        })
        .unwrap();
    let accounts_before = e.config.current().accounts.clone();
    let revision_before = e.config.revision();

    // Unknown accounts and provider mismatches are refused up front.
    let err = m
        .start(SubscriptionProvider::ClaudeCode, "", Some("nope"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, AcpError::Core(CoreError::NotFound(_))),
        "{err}"
    );
    let err = m
        .start(SubscriptionProvider::Codex, "", Some("a1"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, AcpError::Core(CoreError::Invalid(_))),
        "{err}"
    );
    assert_eq!(m.pending().await, 0);

    // A re-sign keeps the account's own HTTP OAuth setting: choosing one is refused.
    for http in [true, false] {
        let err = m
            .start_with(SubscriptionProvider::ClaudeCode, "", Some("a1"), Some(http))
            .await
            .unwrap_err();
        assert!(
            matches!(err, AcpError::Core(CoreError::Invalid(_))),
            "{err}"
        );
    }
    assert_eq!(m.pending().await, 0);

    let start = m
        .start(SubscriptionProvider::ClaudeCode, "", Some("a1"))
        .await
        .unwrap();
    let state = query(&start.auth_url, "state");
    let res = m
        .complete_signin(&start.flow_id, &format!("code9#{state}"))
        .await
        .unwrap();
    assert_eq!(res.account_id, "a1");
    assert_eq!(res.status, "active");

    // No duplicate account: same config entries, same storage rows. The
    // ACP-only Claude Code account stays ACP-only: the new-account default
    // never touches an account already configured.
    assert!(!accounts_before[0].http_oauth_enabled);
    assert_eq!(e.config.current().accounts, accounts_before);
    assert_eq!(e.config.revision(), revision_before);
    assert!(e.db.get_account("a1-2").unwrap().is_none());
    assert_eq!(e.db.list_accounts().unwrap().len(), 1);

    // Credential replaced in place, everywhere.
    let secret =
        e.db.account_credential_secret(&e.vault, "a1")
            .unwrap()
            .unwrap();
    let cred = OAuthCredential::from_secret(&secret).unwrap();
    assert_eq!(cred.access_token.expose(), "at-code9");
    let effective = reconcile_home_credential(
        &e.db,
        &e.vault,
        SubscriptionProvider::ClaudeCode,
        "a1",
        &home,
    )
    .unwrap()
    .unwrap();
    assert_eq!(effective.access_token.expose(), "at-code9");

    // No longer signed out or locked.
    assert_eq!(e.db.get_account("a1").unwrap().unwrap().status, "active");
    assert!(!e.pool.quotas().get("a1").unwrap().needs_signin);
    assert!(e.pool.locks().get(&account_key("a1"), now).is_none());
    // The new plan gets a fresh look at every model; other accounts keep theirs.
    assert!(e.pool.locks().get("acct:a1:claude-opus-5-5", now).is_none());
    assert!(e.pool.locks().get("acct:a1:noauth-x", now).is_none());
    assert!(e.pool.locks().get("acct:a2:claude-opus-5-5", now).is_some());
}

#[tokio::test]
async fn resignin_lifts_a_live_verification_latch() {
    use pill_router_acp::validation::{latch_validation_required, validation_latched_at};
    let (e, _base, _seen, settings) = setup().await;
    let m = manager(&e, settings);
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "old-token");
    latch_validation_required(
        &e.pool,
        &e.db,
        "a1",
        SubscriptionProvider::ClaudeCode,
        "Google account verification required",
        chrono::Utc::now(),
    )
    .unwrap();
    assert!(e.pool.quotas().get("a1").unwrap().validation_required);
    assert!(validation_latched_at(&e.db, "a1").unwrap().is_some());

    let start = m
        .start(SubscriptionProvider::ClaudeCode, "", Some("a1"))
        .await
        .unwrap();
    let state = query(&start.auth_url, "state");
    let res = m
        .complete_signin(&start.flow_id, &format!("code9#{state}"))
        .await
        .unwrap();
    assert_eq!(res.status, "active");
    assert!(validation_latched_at(&e.db, "a1").unwrap().is_none());
    assert!(
        e.pool
            .quotas()
            .get("a1")
            .is_none_or(|q| !q.validation_required)
    );
    assert_eq!(e.db.get_account("a1").unwrap().unwrap().status, "active");
}

#[tokio::test]
async fn first_signin_persists_the_plan_the_probe_reads() {
    let (e, _base, _seen, settings) = setup().await;
    let m = manager(&e, settings);
    let start = m
        .start_signin(SubscriptionProvider::ClaudeCode, "Plan")
        .await
        .unwrap();
    let state = query(&start.auth_url, "state");
    // An `ag…` code gets plain OIDC claims: the token carries no plan tier.
    let res = m
        .complete_signin(&start.flow_id, &format!("agplan#{state}"))
        .await
        .unwrap();
    let secret =
        e.db.account_credential_secret(&e.vault, &res.account_id)
            .unwrap()
            .unwrap();
    assert!(
        OAuthCredential::from_secret(&secret)
            .unwrap()
            .plan_tier
            .is_none()
    );
    assert_eq!(res.plan_tier.as_deref(), Some("max_20x"));
    assert_eq!(
        e.config
            .current()
            .account(&res.account_id)
            .unwrap()
            .plan_tier,
        "max_20x"
    );
}

#[tokio::test]
async fn resignin_records_an_upgraded_plan() {
    let (e, _base, _seen, settings) = setup().await;
    let m = manager(&e, settings);
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "old-token");
    e.config
        .update(|c| {
            c.accounts[0].plan_tier = "max_5x".into();
            Ok(())
        })
        .unwrap();
    let start = m
        .start(SubscriptionProvider::ClaudeCode, "", Some("a1"))
        .await
        .unwrap();
    let state = query(&start.auth_url, "state");
    let res = m
        .complete_signin(&start.flow_id, &format!("agup#{state}"))
        .await
        .unwrap();
    assert_eq!(res.account_id, "a1");
    assert_eq!(res.plan_tier.as_deref(), Some("max_20x"));
    let cfg = e.config.current();
    assert_eq!(cfg.account("a1").unwrap().plan_tier, "max_20x");
    // Nothing else about the account changed.
    assert_eq!(cfg.account("a1").unwrap().label, "");
    assert_eq!(cfg.accounts.len(), 2);
}

#[tokio::test]
async fn new_claude_code_signin_honours_an_explicit_http_oauth_choice() {
    let (e, _base, _seen, settings) = setup().await;
    let m = manager(&e, settings);
    let mut added = Vec::new();
    for (label, choice, want) in [
        ("Default", None, true),
        ("Opted out", Some(false), false),
        ("Opted in", Some(true), true),
    ] {
        let start = m
            .start_with(SubscriptionProvider::ClaudeCode, label, None, choice)
            .await
            .unwrap();
        let state = query(&start.auth_url, "state");
        let res = m
            .complete_signin(&start.flow_id, &format!("code-{want}#{state}"))
            .await
            .unwrap();
        let acct = e.config.current().account(&res.account_id).unwrap().clone();
        assert_eq!(acct.http_oauth_enabled, want, "{label}");
        added.push((res.account_id, want));
    }
    // Pre-existing accounts are untouched by any new sign-in.
    let cfg = e.config.current();
    assert!(!cfg.account("a1").unwrap().http_oauth_enabled);
    assert!(!cfg.account("a2").unwrap().http_oauth_enabled);
    // The written config persists each choice explicitly, so a reload keeps it.
    let reparsed = pill_router_core::config::RouterConfig::parse(&cfg.to_toml().unwrap()).unwrap();
    for (id, want) in added {
        assert_eq!(
            reparsed.account(&id).unwrap().http_oauth_enabled,
            want,
            "{id}"
        );
    }
}

#[tokio::test]
async fn acp_only_providers_refuse_an_http_oauth_choice_before_any_flow() {
    let (e, _base, _seen, settings) = setup().await;
    let m = manager(&e, settings);
    for p in [
        SubscriptionProvider::Antigravity,
        SubscriptionProvider::Muse,
    ] {
        let err = m.start_with(p, "x", None, Some(true)).await.unwrap_err();
        assert!(
            matches!(err, AcpError::Core(CoreError::Compliance(_))),
            "{p}: {err}"
        );
    }
    assert_eq!(m.pending().await, 0);
    assert_eq!(e.config.current().accounts.len(), 2);
}

/// A Codex account signed in again, while its list of resets does not load:
/// the resets last known are another workspace's, or still its own.
#[tokio::test]
async fn a_sign_in_to_another_workspace_drops_the_old_resets() {
    // Whose credential was there before (the sign-in is `acc-123`'s).
    for (before, stay) in [
        (Some("acc-other"), false),
        (Some("acc-123"), true),
        (None, true),
    ] {
        let seen: Seen = Arc::default();
        let app = axum::Router::new()
            .route("/oauth/token", post(token))
            .route(
                "/backend-api/wham/usage",
                get(|| async {
                    Json(
                        json!({"plan_type": "pro", "rate_limit": {"primary_window": {
                            "used_percent": 10, "limit_window_seconds": 604800,
                            "reset_after_seconds": 100
                        }}}),
                    )
                }),
            )
            .route(
                "/backend-api/wham/rate-limit-reset-credits",
                get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "{}") }),
            )
            .with_state(seen);
        let base = serve(app).await;
        let mut cfg = base_config("strict_priority");
        cfg.pollers.openai_base_url = base.clone();
        cfg.accounts[0].id = "cx1".into();
        cfg.accounts[0].provider = SubscriptionProvider::Codex;
        cfg.accounts.truncate(1);
        cfg.models.clear();
        let e = env_with(cfg);
        let mut settings = SigninSettings::default();
        settings.codex.token_url = format!("{base}/oauth/token");
        e.db.upsert_account("cx1", SubscriptionProvider::Codex, "cx1", "active")
            .unwrap();
        let old = OAuthCredential {
            access_token: "old".into(),
            account_ref: before.map(Into::into),
            ..Default::default()
        };
        e.db.set_account_credential(&e.vault, "cx1", &old.to_secret(), None)
            .unwrap();
        let list = json!({"credits": [{"id": "rc_1"}]});
        let grants = pill_router_acp::pollers::parse_openai_credits("cx1", &list).unwrap();
        e.db.save_grants("cx1", &grants).unwrap();

        let m = manager(&e, settings);
        let s = m
            .start(SubscriptionProvider::Codex, "", Some("cx1"))
            .await
            .unwrap();
        let r = m.complete_signin(&s.flow_id, "code1").await.unwrap();
        assert_eq!(
            (r.account_id.as_str(), r.status.as_str()),
            ("cx1", "active")
        );
        let left = e.db.list_grants().unwrap();
        assert_eq!(left, if stay { grants } else { vec![] }, "{before:?}");
    }
}
