mod common;

use async_trait::async_trait;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use common::{base_config, env_with, mock_bin, serve};
use parking_lot::Mutex;
use pill_router_acp::pollers::{GrantsRead, OPENAI_REDEEM_PATH, anthropic_redeem_request_id};
use pill_router_acp::{
    AnthropicPoller, AntigravityPoller, MusePoller, OpenAiPoller, OpenAiRedeemer, PollerLoop,
    PostPollHook, QuotaPoller,
};
use pill_router_acp::{AnthropicRedeemer, harness::account_home};
use pill_router_core::config::AccountConfig;
use pill_router_core::config::HarnessBinary;
use pill_router_core::grants::{
    BankedGrant, GrantClears, GrantRedeemer, GrantScope, RedeemOutcome,
};
use pill_router_core::quota::BucketKind;
use pill_router_core::{
    CredentialRefresher, OAuthCredential, OutboundClient, SubscriptionProvider,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

#[derive(Default)]
struct Seen {
    headers: Mutex<Vec<(String, String)>>,
    bodies: Mutex<Vec<Value>>,
    redeem_posts: AtomicUsize,
    profile_gets: AtomicUsize,
    token_posts: AtomicUsize,
}

fn header(h: &HeaderMap, k: &str) -> String {
    h.get(k)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

async fn mock(seen: Arc<Seen>) -> String {
    let app = axum::Router::new()
        .route(
            "/api/oauth/usage",
            get(|State(s): State<Arc<Seen>>, h: HeaderMap| async move {
                let auth = header(&h, "authorization");
                s.headers.lock().push(("anthropic-beta".into(), header(&h, "anthropic-beta")));
                s.headers.lock().push(("usage-user-agent".into(), header(&h, "user-agent")));
                if auth == "Bearer expired" || auth == "Bearer stale" {
                    return (StatusCode::UNAUTHORIZED, Json(json!({"error": {"message": "token expired"}})));
                }
                if auth == "Bearer empty" {
                    return (StatusCode::OK, Json(json!({"unrelated": true})));
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "five_hour": {"utilization": 30, "resets_at": "2030-01-01T05:00:00Z"},
                        "seven_day": {"utilization": 50, "resets_at": "2030-01-07T00:00:00Z"},
                        "seven_day_opus": {"utilization": 70, "resets_at": "2030-01-07T00:00:00Z"},
                        "cedar_ember": [{"id": "ce_9", "scope": "all", "expires_at": "2030-02-01T00:00:00Z"}]
                    })),
                )
            }),
        )
        .route(
            "/api/oauth/profile",
            get(|State(s): State<Arc<Seen>>, h: HeaderMap| async move {
                s.profile_gets.fetch_add(1, Ordering::SeqCst);
                s.headers.lock().push(("profile-user-agent".into(), header(&h, "user-agent")));
                Json(json!({"organization": {"uuid": "org-uuid-1", "rate_limit_tier": "claude_pro"}}))
            }),
        )
        .route(
            "/backend-api/wham/usage",
            get(|State(s): State<Arc<Seen>>, h: HeaderMap| async move {
                s.headers.lock().push(("chatgpt-account-id".into(), header(&h, "chatgpt-account-id")));
                Json(json!({"plan_type": "plus", "rate_limit": {
                    "primary_window": {"used_percent": 10, "limit_window_seconds": 18000, "reset_after_seconds": 100},
                    "secondary_window": {"used_percent": 60, "limit_window_seconds": 604800, "reset_at": 1893456000}
                }}))
            }),
        )
        .route(
            "/backend-api/wham/rate-limit-reset-credits",
            get(|| async { Json(json!({"credits": [{"id": "rc_1", "requires_limit": true}]})) }),
        )
        .route(
            "/api/organizations/{org}/reset_rate_limits",
            post(anthropic_redeem),
        )
        .route(OPENAI_REDEEM_PATH, post(openai_redeem))
        .route("/oauth/token", post(token))
        .with_state(seen);
    serve(app).await
}

fn record(s: &Seen, h: &HeaderMap, body: &Value) -> String {
    s.redeem_posts.fetch_add(1, Ordering::SeqCst);
    for k in [
        "idempotency-key",
        "chatgpt-account-id",
        "authorization",
        "user-agent",
    ] {
        s.headers.lock().push((k.into(), header(h, k)));
    }
    s.bodies.lock().push(body.clone());
    body.get("grant_id")
        .or_else(|| body.get("credit_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Anthropic's `request_id` pattern: non-empty, only `[A-Za-z0-9_-]`.
fn wire_safe(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

async fn anthropic_redeem(
    State(s): State<Arc<Seen>>,
    axum::extract::Path(org): axum::extract::Path<String>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    assert_eq!(org, "org-uuid-1");
    let id = record(&s, &h, &body);
    // Anthropic's live validation: `request_id` must match `^[A-Za-z0-9_-]+$`.
    let request_id = body.get("request_id").and_then(Value::as_str).unwrap_or("");
    if !wire_safe(request_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({"error": {"message": "request_id: String should match pattern '^[A-Za-z0-9_-]+$'"}}),
            ),
        );
    }
    assert_eq!(header(&h, "idempotency-key"), request_id);
    if header(&h, "authorization") == "Bearer stale" {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    match id.as_str() {
        "limited" => (StatusCode::OK, Json(json!({"result": "not_limited"}))),
        "gone" => (StatusCode::NOT_FOUND, Json(json!({}))),
        "busy" => (StatusCode::CONFLICT, Json(json!({}))),
        "unavail" => (StatusCode::OK, Json(json!({"result": "unavailable"}))),
        _ => (StatusCode::OK, Json(json!({"result": "reset"}))),
    }
}

async fn openai_redeem(
    State(s): State<Arc<Seen>>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let id = record(&s, &h, &body);
    match id.as_str() {
        "used" => (StatusCode::OK, Json(json!({"code": "already_redeemed"}))),
        "none" => (StatusCode::OK, Json(json!({"code": "nothing_to_reset"}))),
        "boom" => (StatusCode::BAD_GATEWAY, Json(json!({}))),
        "slow" => (StatusCode::TOO_MANY_REQUESTS, Json(json!({}))),
        "gone" => (StatusCode::METHOD_NOT_ALLOWED, Json(json!({}))),
        _ => (StatusCode::OK, Json(json!({"code": "reset"}))),
    }
}

async fn token(State(s): State<Arc<Seen>>, body: String) -> (StatusCode, Json<Value>) {
    s.token_posts.fetch_add(1, Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    if body.contains("revoked") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        );
    }
    let n = s.token_posts.load(Ordering::SeqCst);
    (
        StatusCode::OK,
        Json(json!({
            "access_token": format!("fresh-{n}"),
            "refresh_token": format!("rotated-{n}"),
            "expires_in": if body.contains("absurd") {
                json!(1e30)
            } else if body.contains("millennia") {
                json!(1.8e12)
            } else {
                json!(3600)
            }
        })),
    )
}

fn account(id: &str, provider: SubscriptionProvider) -> AccountConfig {
    AccountConfig {
        id: id.into(),
        provider,
        label: id.into(),
        enabled: true,
        http_oauth_enabled: false,
        plan_tier: String::new(),
        priority: 0,
        weight: 1,
    }
}

fn cred(token: &str) -> OAuthCredential {
    OAuthCredential {
        access_token: token.into(),
        account_ref: Some("acct-ref-1".into()),
        ..Default::default()
    }
}

fn grant(account_id: &str, raw: &str, provider: SubscriptionProvider) -> BankedGrant {
    BankedGrant {
        id: format!("{account_id}:{raw}"),
        account_id: account_id.into(),
        provider,
        label: String::new(),
        scope: GrantScope::AllModels,
        clears: vec![GrantClears::SevenDay],
        gives_back_weekly: false,
        restarts_week: provider == SubscriptionProvider::Codex,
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

async fn setup() -> (common::Env, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let base = mock(seen.clone()).await;
    let mut cfg = base_config("strict_priority");
    cfg.pollers.anthropic_base_url = base.clone();
    cfg.pollers.openai_base_url = base;
    cfg.accounts
        .push(account("cx1", SubscriptionProvider::Codex));
    (env_with(cfg), seen)
}

/// Add `a` to the config: only a configured account gets a home.
fn configure(e: &common::Env, a: &pill_router_core::AccountConfig) {
    e.config
        .update(|c| {
            c.accounts.push(a.clone());
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn anthropic_poller_parses_and_handles_401() {
    let (e, seen) = setup().await;
    let p = AnthropicPoller::new(
        OutboundClient::new(Duration::from_secs(10)),
        e.config.clone(),
    );
    let a = account("a1", SubscriptionProvider::ClaudeCode);
    let r = p.poll(&a, Some(&cred("good"))).await.unwrap();
    assert_eq!(r.buckets.len(), 3);
    assert_eq!(r.grants[0].id, "a1:ce_9");
    assert_eq!(r.plan_tier.as_deref(), Some("pro"));
    assert!(
        seen.headers
            .lock()
            .iter()
            .any(|(k, v)| k == "anthropic-beta" && v == "oauth-2025-04-20")
    );
    assert_eq!(r.org_ref.as_deref(), Some("org-uuid-1"));
    // Banked resets are only reported to the Claude CLI surface.
    for k in ["usage-user-agent", "profile-user-agent"] {
        assert!(
            seen.headers
                .lock()
                .iter()
                .any(|(h, v)| h == k && v == pill_router_acp::pollers::ANTHROPIC_CLI_USER_AGENT),
            "{k}"
        );
    }
    let r = p.poll(&a, Some(&cred("expired"))).await.unwrap();
    assert!(r.needs_signin && r.unauthorized && r.buckets.is_empty());
    // A payload without quota windows is an error, never "0 buckets, all clear".
    assert!(matches!(
        p.poll(&a, Some(&cred("empty"))).await,
        Err(pill_router_acp::PollError::Parse(_))
    ));
    assert!(p.poll(&a, None).await.unwrap().needs_signin);
}

/// Answers every name with this machine and a link-local address.
struct Mixed;

impl pill_router_core::netguard::HostLookup for Mixed {
    fn lookup(&self, _: &str) -> pill_router_core::netguard::LookupFuture {
        Box::pin(async {
            Ok(vec![
                "127.0.0.1".parse().unwrap(),
                "169.254.169.254".parse().unwrap(),
            ])
        })
    }
}

#[tokio::test]
async fn account_tokens_only_go_to_allowed_addresses() {
    let seen = Arc::new(Seen::default());
    let base = mock(seen.clone()).await;
    let by_name = base.replace("127.0.0.1", "localhost");
    // Stored values are never refused at load: the poll is.
    for (url, why) in [
        (by_name.as_str(), "never allowed"),
        ("https://169.254.169.254", "never allowed"),
        ("http://192.168.1.10", "must be https://"),
        ("http://usage.example.test", "must be https://"),
        ("https://usage.example.test/?q=1", "query string"),
    ] {
        let mut cfg = base_config("strict_priority");
        cfg.pollers.anthropic_base_url = url.into();
        cfg.pollers.openai_base_url = url.into();
        let e = env_with(cfg);
        let http = OutboundClient::with_lookup(Duration::from_secs(10), Arc::new(Mixed));
        let anthropic = AnthropicPoller::new(http.clone(), e.config.clone());
        let openai = OpenAiPoller::new(http.clone(), e.config.clone());
        for (p, provider) in [
            (
                &anthropic as &dyn QuotaPoller,
                SubscriptionProvider::ClaudeCode,
            ),
            (&openai, SubscriptionProvider::Codex),
        ] {
            let err = p
                .poll(&account("a1", provider), Some(&cred("good")))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(why), "{url}: {err}");
        }

        // A refused redemption says so: one sent before it may have gone
        // through.
        e.store_credential("a1", SubscriptionProvider::ClaudeCode, "tok-a");
        e.store_credential("cx1", SubscriptionProvider::Codex, "tok-c");
        e.db.set_account_meta("a1", pill_router_acp::pollers::META_ORG_REF, "org-uuid-1")
            .unwrap();
        let (cfg, db, vault) = (e.config.clone(), e.db.clone(), e.vault.clone());
        let anthropic =
            AnthropicRedeemer::new(http.clone(), cfg.clone(), db.clone(), vault.clone());
        let openai = OpenAiRedeemer::new(http.clone(), cfg.clone(), db.clone(), vault.clone());
        for (r, id, provider) in [
            (
                &anthropic as &dyn GrantRedeemer,
                "a1",
                SubscriptionProvider::ClaudeCode,
            ),
            (&openai, "cx1", SubscriptionProvider::Codex),
        ] {
            let o = r
                .redeem(&account(id, provider), &grant(id, "g", provider), "r-1")
                .await;
            assert!(
                matches!(&o, RedeemOutcome::NotSent { reason } if reason.contains(why)),
                "{url}: {o:?}"
            );
        }

        // Renewing a token follows the same rule, but for the query string.
        let mut s = pill_router_acp::SigninSettings::default();
        s.claude_code.token_url = format!("{url}/oauth/token");
        let rf = pill_router_acp::OAuthRefresher::new(cfg, db, vault, e.data_dir(), http, s);
        let err = rf.refresh_after_unauthorized("a1", "tok-a").await;
        let err = err.unwrap_err().to_string();
        let why = if url.contains('?') {
            "never allowed"
        } else {
            why
        };
        assert!(err.contains(why), "{url}: {err}");
    }
    assert!(seen.headers.lock().is_empty(), "nothing was sent");
    assert!(seen.bodies.lock().is_empty(), "nothing was sent");
    assert_eq!(seen.token_posts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn anthropic_user_agent_can_be_overridden_in_config() {
    let (e, seen) = setup().await;
    let custom = "claude-cli/9.9.9 (external, cli)";
    e.config
        .update(|c| {
            c.pollers.anthropic_user_agent = Some(custom.into());
            Ok(())
        })
        .unwrap();
    let p = AnthropicPoller::new(
        OutboundClient::new(Duration::from_secs(10)),
        e.config.clone(),
    );
    let a = account("a1", SubscriptionProvider::ClaudeCode);
    p.poll(&a, Some(&cred("good"))).await.unwrap();
    let uas = |k: &str| -> Vec<String> {
        seen.headers
            .lock()
            .iter()
            .filter(|(h, _)| h == k)
            .map(|(_, v)| v.clone())
            .collect()
    };
    assert_eq!(uas("usage-user-agent"), [custom]);
    assert_eq!(uas("profile-user-agent"), [custom]);

    // Blank falls back to the built-in Claude CLI user agent.
    e.config
        .update(|c| {
            c.pollers.anthropic_user_agent = Some(" ".into());
            Ok(())
        })
        .unwrap();
    seen.headers.lock().clear();
    p.poll(&a, Some(&cred("good"))).await.unwrap();
    assert_eq!(
        uas("usage-user-agent"),
        [pill_router_acp::pollers::ANTHROPIC_CLI_USER_AGENT]
    );
}

#[tokio::test]
async fn openai_poller_sends_account_header_and_parses_credits() {
    let (e, seen) = setup().await;
    let p = OpenAiPoller::new(
        OutboundClient::new(Duration::from_secs(10)),
        e.config.clone(),
    );
    let r = p
        .poll(
            &account("cx1", SubscriptionProvider::Codex),
            Some(&cred("t")),
        )
        .await
        .unwrap();
    assert_eq!(r.buckets.len(), 2);
    assert_eq!(
        r.buckets
            .iter()
            .find(|b| b.key.kind == BucketKind::SevenDay)
            .unwrap()
            .used_pct,
        60.0
    );
    assert_eq!(r.grants.len(), 1);
    assert!(r.grants[0].restarts_week && r.grants[0].requires_limit);
    assert!(
        seen.headers
            .lock()
            .iter()
            .any(|(k, v)| k == "chatgpt-account-id" && v == "acct-ref-1")
    );
}

/// How the Codex mock answers for the reset list.
#[derive(Clone, Debug)]
enum ResetList {
    Says(u16, &'static str),
    /// The answer breaks off in the middle of its body.
    BreaksOff,
    /// Never answers.
    Hangs,
}

/// Every way the reset list can fail to say what is banked.
fn unknown_lists() -> Vec<ResetList> {
    let mut all = vec![ResetList::BreaksOff];
    // Whatever the body says.
    let one = r#"{"credits": [{"id": "rc_9"}]}"#;
    all.extend([302, 401, 403, 404, 429, 500, 503].map(|s| ResetList::Says(s, one)));
    all.extend(
        [
            "",
            "<html>",
            r#"{"credits": ["#,
            "null",
            "3",
            r#""none""#,
            "{}",
            r#"{"error": {"message": "busy"}}"#,
            r#"{"credits": null}"#,
            r#"{"credits": 0}"#,
            r#"{"credits": {"available": false}}"#,
        ]
        .map(|body| ResetList::Says(200, body)),
    );
    all
}

/// A Codex account `cx1` whose usage says `used` percent, and whose reset list
/// answers as set.
struct CodexMock {
    used: Mutex<f64>,
    list: Mutex<ResetList>,
}

async fn codex_env() -> (common::Env, Arc<CodexMock>) {
    let mock = Arc::new(CodexMock {
        used: Mutex::new(10.0),
        list: Mutex::new(ResetList::Says(
            200,
            r#"{"credits": [{"id": "rc_1"}, {"id": "rc_2"}]}"#,
        )),
    });
    async fn list(State(m): State<Arc<CodexMock>>) -> axum::response::Response {
        use axum::body::Body;
        let (status, body) = match m.list.lock().clone() {
            ResetList::Says(status, body) => (status, Body::from(body)),
            ResetList::BreaksOff => {
                let parts = [
                    Ok(r#"{"credits": ["#),
                    Err(std::io::Error::other("connection lost")),
                ];
                (200, Body::from_stream(futures::stream::iter(parts)))
            }
            ResetList::Hangs => (
                200,
                Body::from_stream(futures::stream::pending::<Result<&str, std::io::Error>>()),
            ),
        };
        let mut r = axum::response::Response::new(body);
        *r.status_mut() = StatusCode::from_u16(status).unwrap();
        r
    }
    let app = axum::Router::new()
        .route(
            "/backend-api/wham/usage",
            get(|State(m): State<Arc<CodexMock>>| async move {
                Json(
                    json!({"plan_type": "plus", "rate_limit": {"primary_window": {
                        "used_percent": *m.used.lock(), "limit_window_seconds": 604800,
                        "reset_after_seconds": 100
                    }}}),
                )
            }),
        )
        .route("/backend-api/wham/rate-limit-reset-credits", get(list))
        .with_state(mock.clone());
    let mut cfg = base_config("strict_priority");
    cfg.pollers.openai_base_url = serve(app).await;
    cfg.accounts = vec![account("cx1", SubscriptionProvider::Codex)];
    cfg.models.clear();
    let e = env_with(cfg);
    e.store_credential("cx1", SubscriptionProvider::Codex, "good");
    (e, mock)
}

fn default_loop(e: &common::Env) -> PollerLoop {
    let http = OutboundClient::new(Duration::from_secs(10));
    PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        PollerLoop::default_pollers(&e.config, &e.data_dir(), http, &e.db, &e.vault),
    )
}

/// The poll itself says that it does not know the resets, also when the list
/// never comes.
#[tokio::test]
async fn the_codex_poll_tells_an_unknown_reset_list_from_an_empty_one() {
    let (e, mock) = codex_env().await;
    let poller = || {
        let http = OutboundClient::new(Duration::from_secs(10));
        OpenAiPoller::new(http, e.config.clone())
    };
    let p = poller();
    let hurried = poller().with_reset_list_timeout(Duration::from_millis(200));
    let (a, c) = (account("cx1", SubscriptionProvider::Codex), cred("t"));
    let known = p.poll(&a, Some(&c)).await.unwrap();
    assert_eq!(
        (known.grants.len(), known.grants_read),
        (2, GrantsRead::Listed)
    );
    let mut replies = unknown_lists();
    replies.push(ResetList::Hangs);
    for reply in replies {
        *mock.list.lock() = reply.clone();
        let p = match reply {
            ResetList::Hangs => &hurried,
            _ => &p,
        };
        let r = p.poll(&a, Some(&c)).await.unwrap();
        assert_eq!(r.grants_read, GrantsRead::Unknown, "{reply:?}");
        assert!(r.grants.is_empty(), "{reply:?}");
        // Nothing else of the poll differs.
        let same = (&r.plan_tier, &r.org_ref, r.needs_signin, &r.problem);
        let want = (&known.plan_tier, &known.org_ref, false, &None);
        assert_eq!(same, want, "{reply:?}");
        assert_eq!(r.buckets.len(), known.buckets.len(), "{reply:?}");
    }
    *mock.list.lock() = ResetList::Says(200, r#"{"credits": []}"#);
    let r = p.poll(&a, Some(&c)).await.unwrap();
    assert!(r.grants.is_empty() && r.grants_read == GrantsRead::Listed);
}

/// A reset list that fails to load is unknown, not empty: the resets last
/// known stay, everything else of the poll counts, and the executor is not
/// told that the resets are gone.
#[tokio::test]
async fn an_unknown_reset_list_keeps_the_known_resets() {
    let (e, mock) = codex_env().await;
    let lp = default_loop(&e);
    let stored = || {
        let grants = e.db.list_grants().unwrap().into_iter();
        grants.map(|g| g.id).collect::<Vec<_>>()
    };
    let used = || e.pool.quotas().get("cx1").unwrap().buckets[0].used_pct;
    assert_eq!(lp.account_health_check("cx1").await.unwrap().grants, 2);
    assert_eq!(stored(), ["cx1:rc_1", "cx1:rc_2"]);

    for (n, reply) in unknown_lists().into_iter().enumerate() {
        *mock.list.lock() = reply.clone();
        let now_used = 11.0 + n as f64;
        *mock.used.lock() = now_used;
        let h = lp.account_health_check("cx1").await.unwrap();
        assert_eq!(
            (h.status.as_str(), &h.error),
            ("active", &None),
            "{reply:?}"
        );
        assert_eq!(h.grants, 2, "{reply:?}");
        assert_eq!(h.plan_tier.as_deref(), Some("plus"), "{reply:?}");
        assert_eq!(used(), now_used, "{reply:?}");
        assert_eq!(stored(), ["cx1:rc_1", "cx1:rc_2"], "{reply:?}");

        // The check before a repeated reset applies the poll, but has no
        // answer about the reset.
        *mock.used.lock() = now_used + 0.5;
        let err = lp.refresh_grants("cx1").await.unwrap_err().to_string();
        assert!(err.contains("cx1") && !err.contains("rc_"), "{err}");
        assert_eq!(used(), now_used + 0.5, "{reply:?}");
        assert_eq!(stored(), ["cx1:rc_1", "cx1:rc_2"], "{reply:?}");
        let row = e.db.get_account("cx1").unwrap().unwrap();
        assert_eq!((row.status.as_str(), row.last_error), ("active", None));
    }

    // Once it answers again it counts, and an empty list is empty.
    for (body, want) in [
        (r#"{"credits": [{"id": "rc_2"}]}"#, vec!["cx1:rc_2"]),
        (r#"{"credits": []}"#, vec![]),
        (r#"[{"id": "rc_3"}]"#, vec!["cx1:rc_3"]),
        ("[]", vec![]),
        (
            r#"{"reset_credits": {"items": [{"id": "rc_4"}]}}"#,
            vec!["cx1:rc_4"],
        ),
        // Spent resets are left out of a list that was read.
        (r#"{"data": [{"id": "rc_4", "resets_left": 0}]}"#, vec![]),
    ] {
        *mock.list.lock() = ResetList::Says(200, body);
        let grants = lp.refresh_grants("cx1").await.unwrap();
        let ids: Vec<_> = grants.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(ids, want, "{body}");
        assert_eq!(stored(), want, "{body}");
        let h = lp.account_health_check("cx1").await.unwrap();
        assert_eq!(h.grants, want.len(), "{body}");
    }
}

/// The resets last known are kept for a day of a list that does not load, and
/// then dropped: the account may no longer have any.
#[tokio::test]
async fn kept_resets_end_after_a_day_without_a_list() {
    use pill_router_core::ManualClock;
    use pill_router_core::routing::ModelPoolRouter;
    const GOOD: ResetList = ResetList::Says(200, r#"{"credits": [{"id": "rc_1"}]}"#);
    const FAILS: ResetList = ResetList::Says(404, "{}");
    let (e, mock) = codex_env().await;
    let clock = ManualClock::new(chrono::Utc::now());
    let http = OutboundClient::new(Duration::from_secs(10));
    let lp = PollerLoop::new(
        e.config.clone(),
        Arc::new(ModelPoolRouter::new(Arc::new(clock.clone()))),
        e.db.clone(),
        e.vault.clone(),
        PollerLoop::default_pollers(&e.config, &e.data_dir(), http, &e.db, &e.vault),
    );
    let day = chrono::Duration::hours(24);
    let second = chrono::Duration::seconds(1);
    let polled = async |list: ResetList| {
        *mock.list.lock() = list;
        let h = lp.account_health_check("cx1").await.unwrap();
        assert_eq!(h.status, "active");
        assert_eq!(h.grants, e.db.list_grants().unwrap().len());
        h.grants
    };
    assert_eq!(polled(GOOD).await, 1);
    // A day after the last good list is not a day of failures.
    clock.advance(day);
    assert_eq!(polled(FAILS).await, 1);
    clock.advance(day - second);
    assert_eq!(polled(FAILS).await, 1);

    // A good one starts the count again.
    assert_eq!(polled(GOOD).await, 1);
    assert_eq!(polled(FAILS).await, 1);
    clock.advance(day - second);
    assert_eq!(polled(FAILS).await, 1);
    clock.advance(second);
    // The check before a repeated reset drops them too, but still has no
    // answer: nothing is taken for used.
    *mock.list.lock() = FAILS;
    assert!(lp.refresh_grants("cx1").await.is_err());
    assert_eq!(e.db.list_grants().unwrap(), []);
    clock.advance(day);
    assert_eq!(polled(FAILS).await, 0);

    // It loads again: they are back, and kept for a day again.
    assert_eq!(polled(GOOD).await, 1);
    assert_eq!(polled(FAILS).await, 1);
}

/// A Claude account `a1` whose usage says `used` percent, with `resets` as
/// the fields about banked resets.
struct ClaudeMock {
    used: Mutex<f64>,
    resets: Mutex<Value>,
}

impl ClaudeMock {
    /// Set what the next answers say; returns the new percentage used.
    fn say(&self, resets: &Value) -> f64 {
        *self.resets.lock() = resets.clone();
        let mut used = self.used.lock();
        *used += 0.5;
        *used
    }
}

async fn claude_env() -> (common::Env, Arc<ClaudeMock>) {
    let mock = Arc::new(ClaudeMock {
        used: Mutex::new(10.0),
        resets: Mutex::new(claude_resets()),
    });
    let app = axum::Router::new()
        .route(
            "/api/oauth/usage",
            get(|State(m): State<Arc<ClaudeMock>>| async move {
                let mut body = m.resets.lock().clone();
                body["seven_day"] = json!({"utilization": *m.used.lock()});
                Json(body)
            }),
        )
        .route(
            "/api/oauth/profile",
            get(|| async { Json(json!({"organization": {"rate_limit_tier": "claude_pro"}})) }),
        )
        .with_state(mock.clone());
    let mut cfg = base_config("strict_priority");
    cfg.pollers.anthropic_base_url = serve(app).await;
    cfg.accounts = vec![account("a1", SubscriptionProvider::ClaudeCode)];
    cfg.models.clear();
    let e = env_with(cfg);
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "good");
    (e, mock)
}

/// A poll loop for `e` on `clock`.
fn loop_at(e: &common::Env, clock: &pill_router_core::ManualClock) -> PollerLoop {
    let http = OutboundClient::new(Duration::from_secs(10));
    let clock = Arc::new(clock.clone());
    PollerLoop::new(
        e.config.clone(),
        Arc::new(pill_router_core::routing::ModelPoolRouter::new(clock)),
        e.db.clone(),
        e.vault.clone(),
        PollerLoop::default_pollers(&e.config, &e.data_dir(), http, &e.db, &e.vault),
    )
}

/// Two banked resets, `ce_1` and `ce_2`.
fn claude_resets() -> Value {
    json!({"cedar_ember": {"eligible": true, "grants": [{"id": "ce_1"}, {"id": "ce_2"}]}})
}

/// The resets are hidden from this client, under every name of the field.
fn withheld_resets() -> Vec<Value> {
    let hidden = json!({"eligible": false, "ineligible_reason": "surface"});
    let with = |list: Value| {
        let mut v = hidden.clone();
        v["grants"] = list;
        v
    };
    vec![
        json!({"cedar_ember": hidden}),
        json!({"cedar_ember": with(json!([]))}),
        json!({"cedar_ember": with(json!(null))}),
        json!({"cedar_ember": with(json!([{"id": "ce_9"}]))}),
        json!({"banked_resets": with(json!([]))}),
        json!({"reset_grants": hidden}),
    ]
}

/// Answers without a list of resets.
fn missing_resets() -> Vec<Value> {
    vec![
        json!({}),
        json!({"cedar_ember": null}),
        json!({"cedar_ember": {}}),
        json!({"cedar_ember": {"eligible": true}}),
        json!({"cedar_ember": {"eligible": true, "grants": null}}),
        json!({"cedar_ember": {"grants": {"available": 1}}}),
        json!({"cedar_ember": "none"}),
        json!({"banked_resets": {"eligible": true}}),
        json!({"cedar_ember": {"eligible": false, "ineligible_reason": "plan"}}),
        json!({"cedar_ember": {"eligible": false}}),
    ]
}

/// The ids of the stored resets.
fn stored_resets(e: &common::Env) -> Vec<String> {
    let grants = e.db.list_grants().unwrap().into_iter();
    grants.map(|g| g.id).collect()
}

/// Anthropic hides the resets from this client: the ones last known stay,
/// everything else of the poll counts, and the executor is not told that they
/// are gone.
#[tokio::test]
async fn withheld_claude_resets_keep_the_known_ones() {
    let (e, mock) = claude_env().await;
    let lp = default_loop(&e);
    let used = || e.pool.quotas().get("a1").unwrap().buckets[0].used_pct;
    assert_eq!(lp.account_health_check("a1").await.unwrap().grants, 2);
    for answer in withheld_resets() {
        let now_used = mock.say(&answer);
        let h = lp.account_health_check("a1").await.unwrap();
        assert_eq!((h.status.as_str(), &h.error), ("active", &None), "{answer}");
        assert_eq!(h.grants, 2, "{answer}");
        assert!(h.plan_tier.is_some(), "{answer}");
        assert_eq!(used(), now_used, "{answer}");
        assert_eq!(stored_resets(&e), ["a1:ce_1", "a1:ce_2"], "{answer}");

        // The check before a repeated reset applies the poll, but has no
        // answer about the reset.
        let now_used = mock.say(&answer);
        let err = lp.refresh_grants("a1").await.unwrap_err().to_string();
        assert!(err.contains("a1") && !err.contains("ce_"), "{err}");
        assert_eq!(used(), now_used, "{answer}");
        assert_eq!(stored_resets(&e), ["a1:ce_1", "a1:ce_2"], "{answer}");
    }
}

/// Withheld for a day, the resets last known go, as for a list that does not
/// load.
#[tokio::test]
async fn kept_claude_resets_end_after_a_day_withheld() {
    let (e, mock) = claude_env().await;
    let clock = pill_router_core::ManualClock::new(chrono::Utc::now());
    let lp = loop_at(&e, &clock);
    let polled = async |answer: &Value| {
        mock.say(answer);
        lp.account_health_check("a1").await.unwrap().grants
    };
    let withheld = &withheld_resets()[1];
    let second = chrono::Duration::seconds(1);
    let day = chrono::Duration::hours(24);
    assert_eq!(polled(&claude_resets()).await, 2);
    assert_eq!(polled(withheld).await, 2);
    clock.advance(day - second);
    assert_eq!(polled(withheld).await, 2);
    // A list starts the count again.
    assert_eq!(polled(&claude_resets()).await, 2);
    clock.advance(day);
    assert_eq!(polled(withheld).await, 2);
    clock.advance(day);
    assert_eq!(polled(withheld).await, 0);
    assert_eq!(stored_resets(&e), [""; 0]);
    assert!(lp.refresh_grants("a1").await.is_err());
}

/// An answer without a list, or for an account that is not eligible, sets the
/// stored resets as ever, but does not prove that a reset was used.
#[tokio::test]
async fn a_claude_answer_without_a_list_of_resets_proves_nothing() {
    let (e, mock) = claude_env().await;
    let lp = default_loop(&e);
    let ineligible = |list: Value| {
        json!({"cedar_ember": {
            "eligible": false, "ineligible_reason": "plan", "grants": list
        }})
    };
    let mut answers: Vec<_> = missing_resets().into_iter().map(|v| (v, vec![])).collect();
    answers.push((ineligible(json!([])), vec![]));
    answers.push((ineligible(json!([{"id": "ce_2"}])), vec!["a1:ce_2"]));
    for (answer, want) in answers {
        // By the regular poll, and by the check before a repeated reset.
        mock.say(&claude_resets());
        assert_eq!(lp.refresh_grants("a1").await.unwrap().len(), 2);
        let now_used = mock.say(&answer);
        let h = lp.account_health_check("a1").await.unwrap();
        assert_eq!((h.status.as_str(), h.grants), ("active", want.len()));
        assert_eq!(h.buckets[0].used_pct, now_used, "{answer}");
        assert_eq!(stored_resets(&e), want, "{answer}");

        mock.say(&claude_resets());
        assert_eq!(lp.refresh_grants("a1").await.unwrap().len(), 2);
        let now_used = mock.say(&answer);
        assert!(lp.refresh_grants("a1").await.is_err(), "{answer}");
        let quota = e.pool.quotas().get("a1").unwrap();
        assert_eq!(quota.buckets[0].used_pct, now_used, "{answer}");
        assert_eq!(stored_resets(&e), want, "{answer}");
    }
}

/// A list says which resets there are, also when it is empty.
#[tokio::test]
async fn a_claude_list_of_resets_counts_also_when_empty() {
    let (e, mock) = claude_env().await;
    let lp = default_loop(&e);
    for (answer, want) in [
        (json!({"cedar_ember": {"grants": []}}), vec![]),
        (json!({"cedar_ember": []}), vec![]),
        (json!({"banked_resets": []}), vec![]),
        (
            json!({"cedar_ember": {"eligible": true, "grants": [{"id": "ce_2"}]}}),
            vec!["a1:ce_2"],
        ),
        (json!({"reset_grants": [{"id": "ce_3"}]}), vec!["a1:ce_3"]),
    ] {
        mock.say(&claude_resets());
        assert_eq!(lp.refresh_grants("a1").await.unwrap().len(), 2);
        mock.say(&answer);
        let grants = lp.refresh_grants("a1").await.unwrap();
        let ids: Vec<_> = grants.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(ids, want, "{answer}");
        assert_eq!(stored_resets(&e), want, "{answer}");
    }
}

/// Lists in which one entry cannot be read, and the resets of the others.
fn half_read_lists() -> Vec<(&'static str, Vec<&'static str>)> {
    vec![
        (r#"["r_1"]"#, vec![]),
        ("[null]", vec![]),
        ("[7]", vec![]),
        ("[[]]", vec![]),
        (r#"[{"id": "other"}, null]"#, vec!["other"]),
        (r#"[{"id": "r_2"}, "r_1"]"#, vec!["r_2"]),
        (r#"[{"id": "r_2"}, {"label": "One reset"}]"#, vec!["r_2"]),
        (r#"[{"id": "r_2"}, {"id": null}]"#, vec!["r_2"]),
        (r#"[{"id": "r_2"}, {"id": " "}]"#, vec!["r_2"]),
        (r#"[{"label": "One reset"}, {"id": "r_2"}]"#, vec!["r_2"]),
        (r#"[{"id": {"n": 1}}, {"id": "r_2"}]"#, vec!["r_2"]),
        // One reset twice, also when the entries agree.
        (r#"[{"id": "r_2"}, {"id": "r_2"}]"#, vec!["r_2"]),
        (r#"[{"id": "12"}, {"grant_id": 12}]"#, vec!["12"]),
        (
            r#"[{"id": "r_2", "count": 2}, {"id": "r_2", "count": 0}]"#,
            vec!["r_2"],
        ),
        // Used up, but whose?
        (r#"[{"id": "r_2"}, {"resets_left": 0}]"#, vec!["r_2"]),
    ]
}

/// Lists that can be read in full, and the resets left in them.
fn full_read_lists() -> Vec<(&'static str, Vec<&'static str>)> {
    vec![
        ("[]", vec![]),
        (r#"[{"id": "r_1", "resets_left": 0}]"#, vec![]),
        (
            r#"[{"id": "r_1", "resets_left": 0}, {"id": "r_2"}]"#,
            vec!["r_2"],
        ),
        (r#"[{"grant_id": 12}]"#, vec!["12"]),
    ]
}

/// The list `answer` was just polled for `id`, the regular way and by the
/// check before a repeated reset: what it holds is stored, and only a list
/// read in full says that the others are gone.
async fn check_list(
    e: &common::Env,
    lp: &PollerLoop,
    id: &str,
    (list, want, proof): (&str, &[&str], bool),
) {
    let want: Vec<_> = want.iter().map(|w| format!("{id}:{w}")).collect();
    let h = lp.account_health_check(id).await.unwrap();
    assert_eq!((h.status.as_str(), &h.error), ("active", &None), "{list}");
    let checked = lp.refresh_grants(id).await;
    let stored = stored_resets(e);
    assert_eq!(stored, want, "{list}");
    if proof {
        let ids: Vec<_> = checked.unwrap().into_iter().map(|g| g.id).collect();
        assert_eq!(ids, want, "{list}");
    } else {
        let err = checked.expect_err(list).to_string();
        assert!(err.contains(id) && !err.contains("r_"), "{err}");
    }
}

/// An entry of the list that cannot be read may be any reset, so the list
/// does not say that one is gone. What can be read is stored.
#[tokio::test]
async fn a_claude_list_with_an_unreadable_entry_proves_nothing() {
    let (e, mock) = claude_env().await;
    let lp = default_loop(&e);
    let half = half_read_lists().into_iter().map(|(l, w)| (l, w, false));
    let full = full_read_lists().into_iter().map(|(l, w)| (l, w, true));
    for (list, want, proof) in half.chain(full) {
        let items: Value = serde_json::from_str(list).unwrap();
        for answer in [
            json!({"cedar_ember": items}),
            json!({"cedar_ember": {"eligible": true, "grants": items}}),
        ] {
            mock.say(&answer);
            check_list(&e, &lp, "a1", (list, &want, proof)).await;
        }
    }
}

/// The same for Codex.
#[tokio::test]
async fn a_codex_list_with_an_unreadable_entry_proves_nothing() {
    let (e, mock) = codex_env().await;
    let lp = default_loop(&e);
    let half = half_read_lists().into_iter().map(|(l, w)| (l, w, false));
    let full = full_read_lists().into_iter().map(|(l, w)| (l, w, true));
    for (list, want, proof) in half.chain(full) {
        let wrapped: &'static str = format!(r#"{{"credits": {list}}}"#).leak();
        for body in [list, wrapped] {
            *mock.list.lock() = ResetList::Says(200, body);
            check_list(&e, &lp, "cx1", (list, &want, proof)).await;
        }
    }
}

/// `eligible` that is neither yes nor no: the list with it proves nothing.
#[tokio::test]
async fn a_claude_list_with_an_unreadable_eligible_proves_nothing() {
    let (e, mock) = claude_env().await;
    let lp = default_loop(&e);
    for (eligible, proof) in [
        (json!("false"), false),
        (json!("true"), false),
        (json!(0), false),
        (json!({}), false),
        (json!(null), true),
        (json!(true), true),
    ] {
        let grants = json!([{"id": "r_2"}]);
        let answer = json!({"cedar_ember": {"eligible": eligible, "grants": grants}});
        mock.say(&answer);
        let case = answer.to_string();
        check_list(&e, &lp, "a1", (&case, &["r_2"], proof)).await;
    }
}

/// An answer that could not be stored does not end the day the resets last
/// known are kept for.
#[tokio::test]
async fn an_answer_that_is_not_stored_does_not_restart_the_day() {
    for answer in [claude_resets(), json!({})] {
        let (e, mock) = claude_env().await;
        let clock = pill_router_core::ManualClock::new(chrono::Utc::now());
        let lp = loop_at(&e, &clock);
        let polled = async |answer: &Value| {
            mock.say(answer);
            lp.account_health_check("a1").await.unwrap()
        };
        let sql = |sql: &str| e.db.with(|c| c.execute_batch(sql)).unwrap();
        let withheld = &withheld_resets()[1];
        assert_eq!(polled(&claude_resets()).await.grants, 2);
        assert_eq!(polled(withheld).await.grants, 2);
        clock.advance(chrono::Duration::hours(23));
        sql("CREATE TRIGGER full_disk BEFORE DELETE ON banked_grants
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;");
        assert_eq!(polled(&answer).await.status, "error", "{answer}");
        sql("DROP TRIGGER full_disk;");
        assert_eq!(polled(withheld).await.grants, 2, "{answer}");
        clock.advance(chrono::Duration::hours(1));
        assert_eq!(polled(withheld).await.grants, 0, "{answer}");
    }
}

thread_local! {
    /// What this test's thread logged, while it listens.
    static LOGGED: std::cell::RefCell<Option<Vec<u8>>> = const { std::cell::RefCell::new(None) };
}

struct ThreadLog;

impl std::io::Write for ThreadLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        LOGGED.with_borrow_mut(|l| {
            if let Some(l) = l {
                l.extend_from_slice(buf);
            }
        });
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Listen to what this thread logs from now on. One subscriber for the whole
/// binary: a scoped one can miss lines another test's thread logged first.
fn listen() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let sub = tracing_subscriber::fmt()
            .with_writer(|| ThreadLog)
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_global_default(sub).unwrap();
    });
    LOGGED.set(Some(Vec::new()));
}

/// The lines logged since that hold `text`.
fn logged(text: &str) -> Vec<String> {
    let all = LOGGED.with_borrow(|l| String::from_utf8(l.clone().unwrap()).unwrap());
    let lines = all.lines().filter(|l| l.contains(text));
    lines.map(str::to_string).collect()
}

/// Resets dropped because the answer had no list are logged, at most once an
/// hour per account, without saying which.
#[tokio::test]
async fn resets_dropped_without_a_list_are_logged_hourly() {
    const LINE: &str = "no list of banked resets";
    let (e, mock) = claude_env().await;
    let clock = pill_router_core::ManualClock::new(chrono::Utc::now());
    let lp = loop_at(&e, &clock);
    listen();
    let polled = async |answer: &Value| {
        mock.say(answer);
        lp.account_health_check("a1").await.unwrap().grants
    };
    let missing = json!({});
    // Nothing stored, nothing dropped.
    assert_eq!(polled(&missing).await, 0);
    assert_eq!(logged(LINE), [""; 0]);

    assert_eq!(polled(&claude_resets()).await, 2);
    assert_eq!(polled(&missing).await, 0);
    let lines = logged(LINE);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("a1") && lines[0].contains("dropped=2"));
    assert!(!lines[0].contains("ce_"), "{lines:?}");

    // Also when they come and go; an hour later it is news again.
    assert_eq!(polled(&missing).await, 0);
    assert_eq!(polled(&claude_resets()).await, 2);
    clock.advance(chrono::Duration::minutes(59));
    assert_eq!(polled(&missing).await, 0);
    assert_eq!(logged(LINE).len(), 1);
    assert_eq!(polled(&claude_resets()).await, 2);
    clock.advance(chrono::Duration::minutes(1));
    assert_eq!(polled(&missing).await, 0);
    assert_eq!(logged(LINE).len(), 2);

    // An empty list, withheld resets or a list for an account that is not
    // eligible are not that.
    clock.advance(chrono::Duration::hours(2));
    let ineligible = json!({"cedar_ember": {"eligible": false, "grants": []}});
    for answer in [json!({"cedar_ember": []}), ineligible] {
        assert_eq!(polled(&claude_resets()).await, 2);
        assert_eq!(polled(&answer).await, 0);
    }
    assert_eq!(polled(&claude_resets()).await, 2);
    assert_eq!(polled(&withheld_resets()[0]).await, 2);
    assert_eq!(logged(LINE).len(), 2);
}

/// Resets dropped because a list that proves nothing does not hold them are
/// logged too, apart from the ones above.
#[tokio::test]
async fn resets_dropped_by_an_unproven_list_are_logged_hourly() {
    const LINE: &str = "does not list";
    let (e, mock) = claude_env().await;
    let clock = pill_router_core::ManualClock::new(chrono::Utc::now());
    let lp = loop_at(&e, &clock);
    listen();
    let polled = async |answer: &Value| {
        mock.say(answer);
        lp.account_health_check("a1").await.unwrap().grants
    };
    let list = |eligible: bool, grants: Value| {
        json!({"cedar_ember": {
            "eligible": eligible, "ineligible_reason": "plan", "grants": grants
        }})
    };
    let three = list(
        true,
        json!([{"id": "ce_1"}, {"id": "ce_2"}, {"id": "ce_3"}]),
    );
    let one = list(false, json!([{"id": "ce_2"}]));
    // It drops none: all are listed, one of them as used up.
    let all = json!([{"id": "ce_1", "count": 0}, {"id": "ce_2"}, {"id": "ce_3"}]);
    assert_eq!(polled(&three).await, 3);
    assert_eq!(polled(&list(false, all)).await, 2);
    assert_eq!(logged(LINE), [""; 0]);

    assert_eq!(polled(&three).await, 3);
    assert_eq!(polled(&one).await, 1);
    let lines = logged(LINE);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("a1") && lines[0].contains("dropped=2"));
    assert!(!lines[0].contains("ce_"), "{lines:?}");

    // At most once an hour, by the check before a repeated reset as well.
    clock.advance(chrono::Duration::minutes(59));
    assert_eq!(polled(&three).await, 3);
    mock.say(&one);
    assert!(lp.refresh_grants("a1").await.is_err());
    assert_eq!(logged(LINE).len(), 1);
    // An answer without a list is logged on its own.
    assert_eq!(polled(&json!({})).await, 0);
    assert_eq!(logged("no list of banked resets").len(), 1);

    // An entry that cannot be read; and a list that counts is not that.
    clock.advance(chrono::Duration::minutes(1));
    assert_eq!(polled(&three).await, 3);
    let unreadable = json!([{"id": "ce_1"}, {"id": "ce_3"}, {}]);
    assert_eq!(polled(&list(true, unreadable)).await, 2);
    let lines = logged(LINE);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[1].contains("dropped=1"), "{lines:?}");
    clock.advance(chrono::Duration::hours(2));
    assert_eq!(polled(&three).await, 3);
    assert_eq!(polled(&list(true, json!([]))).await, 0);
    assert_eq!(logged(LINE).len(), 2);
}

/// A list of Claude resets: each an id, and when it expires.
fn expiring_resets(resets: &[(&str, Option<chrono::DateTime<chrono::Utc>>)]) -> Value {
    let entry = |(id, at): &(&str, Option<chrono::DateTime<chrono::Utc>>)| match at {
        Some(at) => json!({"id": id, "expires_at": at.to_rfc3339()}),
        None => json!({"id": id}),
    };
    let grants: Vec<Value> = resets.iter().map(entry).collect();
    json!({"cedar_ember": {"eligible": true, "grants": grants}})
}

/// Resets that expired are gone anyway: dropping them is not logged, nor does
/// it hide a real drop within the hour.
#[tokio::test]
async fn dropping_resets_that_expired_is_not_logged() {
    let nothing_left = json!({"cedar_ember": {"eligible": false, "grants": []}});
    for (line, answer) in [
        ("no list of banked resets", json!({})),
        ("does not list", nothing_left),
    ] {
        let (e, mock) = claude_env().await;
        let start = chrono::Utc::now();
        let clock = pill_router_core::ManualClock::new(start);
        let lp = loop_at(&e, &clock);
        listen();
        let polled = async |answer: &Value| {
            mock.say(answer);
            lp.account_health_check("a1").await.unwrap().grants
        };
        let hour = chrono::Duration::hours(1);
        let ends = Some(start + hour);
        let expired = expiring_resets(&[("ce_1", ends), ("ce_2", ends)]);
        assert_eq!(polled(&expired).await, 2);
        clock.advance(hour);
        assert_eq!(polled(&answer).await, 0, "{line}");
        assert_eq!(stored_resets(&e), [""; 0], "{line}");
        assert_eq!(logged(line), [""; 0]);

        // Within the hour, one that had not expired: only it is counted.
        let later = Some(start + hour * 9);
        let mixed = expiring_resets(&[("ce_1", ends), ("ce_2", ends), ("ce_3", later)]);
        assert_eq!(polled(&mixed).await, 3);
        assert_eq!(polled(&answer).await, 0, "{line}");
        let lines = logged(line);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("dropped=1"), "{lines:?}");
    }
}

/// The same for the resets last known, after a day without word of them.
#[tokio::test]
async fn resets_that_expired_end_their_day_without_a_line() {
    const LINE: &str = "has not said which banked resets";
    let (e, mock) = claude_env().await;
    let start = chrono::Utc::now();
    let clock = pill_router_core::ManualClock::new(start);
    let lp = loop_at(&e, &clock);
    listen();
    let polled = async |answer: &Value| {
        mock.say(answer);
        lp.account_health_check("a1").await.unwrap().grants
    };
    let withheld = &withheld_resets()[0];
    let day = chrono::Duration::hours(24);
    let ends = Some(start + day);
    assert_eq!(
        polled(&expiring_resets(&[("ce_1", ends), ("ce_2", ends)])).await,
        2
    );
    assert_eq!(polled(withheld).await, 2);
    clock.advance(day);
    // Dropped all the same.
    assert_eq!(polled(withheld).await, 0);
    assert_eq!(stored_resets(&e), [""; 0]);
    assert_eq!(logged(LINE), [""; 0]);

    let mixed = expiring_resets(&[("ce_1", ends), ("ce_2", ends), ("ce_3", None)]);
    assert_eq!(polled(&mixed).await, 3);
    assert_eq!(polled(withheld).await, 3);
    clock.advance(day);
    assert_eq!(polled(withheld).await, 0);
    let lines = logged(LINE);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("kept=1"), "{lines:?}");
}

/// Stored resets this build cannot read, of the account and of another one:
/// a list that proves nothing is stored all the same, and the line counts.
#[tokio::test]
async fn an_unproven_list_is_stored_beside_resets_that_cannot_be_read() {
    let (e, mock) = claude_env().await;
    let lp = default_loop(&e);
    listen();
    let sql = "INSERT INTO banked_grants(id, account_id, provider, grant_json, updated_at)
               VALUES ('a1:old', 'a1', 'claude_code', '{}', ''),
                      ('b1:old', 'b1', 'claude_code', '{}', '')";
    e.db.with(|c| c.execute_batch(sql)).unwrap();
    mock.say(&json!({"cedar_ember": [{"id": "ce_1"}, null]}));
    let h = lp.account_health_check("a1").await.unwrap();
    assert_eq!((h.status.as_str(), &h.error), ("active", &None));
    let ids: Vec<String> =
        e.db.with(|c| {
            let mut st = c.prepare("SELECT id FROM banked_grants ORDER BY id")?;
            st.query_map([], |r| r.get(0))?.collect()
        })
        .unwrap();
    assert_eq!(ids, ["a1:ce_1", "b1:old"]);
    let lines = logged("does not list");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("dropped=1"), "{lines:?}");
}

#[tokio::test]
async fn antigravity_poller_uses_only_the_harness_status_probe() {
    let (e, _) = setup().await;
    let a = account("ag1", SubscriptionProvider::Antigravity);
    configure(&e, &a);
    // No probe and no quota summary: passive (harness-observed) state, no network at all.
    let p = AntigravityPoller::new(e.config.clone(), e.data_dir()).with_quota_endpoints(vec![]);
    let r = p.poll(&a, Some(&cred("ok"))).await.unwrap();
    assert!(r.passive && r.buckets.is_empty());
    assert!(p.poll(&a, None).await.unwrap().needs_signin);

    e.config
        .update(|c| {
            c.pollers.antigravity_status_command = Some(HarnessBinary {
                path: mock_bin(),
                args: vec!["ag-status".into()],
            });
            Ok(())
        })
        .unwrap();
    let r = p.poll(&a, Some(&cred("ok"))).await.unwrap();
    assert_eq!(r.buckets[0].key.to_string(), "family_five_hour:claude_gpt");
    assert!(!r.passive);
    let home = account_home(&e.data_dir(), SubscriptionProvider::Antigravity, "ag1");
    std::fs::write(home.join("mock-ag-blocked"), "").unwrap();
    let r = p.poll(&a, Some(&cred("ok"))).await.unwrap();
    assert!(r.validation_required);
}

const AG_DEBUG_LOG: &str = r#"DEBUG agy: loadCodeAssist response: {'currentTier': {'id': 'free-tier'}, 'paidTier': {'id': 'g1-pro-tier'}}
DEBUG agy: CCPA fetchAvailableModels raw response:
{
  "models": {
    "claude-opus-5-5": {"quotaInfo": {"remainingFraction": 0.25, "resetTime": "2030-01-01T05:00:00Z"}},
    "gemini-4-argon": {"quotaInfo": {"remainingFraction": 0.5}},
    "tab_flash_lite_preview": {"quotaInfo": {"remainingFraction": 0.0}}
  }
}
"#;

fn use_ag_probe(e: &common::Env, args: Vec<String>) {
    e.config
        .update(|c| {
            c.harness.binaries.insert(
                SubscriptionProvider::Antigravity,
                HarnessBinary {
                    path: mock_bin(),
                    args: args.clone(),
                },
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn antigravity_poller_reads_quota_from_an_acp_debug_probe() {
    let (e, _) = setup().await;
    let a = account("ag1", SubscriptionProvider::Antigravity);
    let log = e.data_dir().join("ag-debug.log");
    std::fs::write(&log, AG_DEBUG_LOG).unwrap();
    use_ag_probe(
        &e,
        vec!["--mock-ag-debug".into(), log.display().to_string()],
    );
    let p = AntigravityPoller::new(e.config.clone(), e.data_dir()).with_quota_endpoints(vec![]);
    let r = p.poll(&a, Some(&cred("ok"))).await.unwrap();
    assert!(!r.passive && !r.needs_signin, "{r:?}");
    assert_eq!(r.plan_tier.as_deref(), Some("g1-pro-tier"));
    let mut keys: Vec<String> = r.buckets.iter().map(|b| b.key.to_string()).collect();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "family_five_hour:claude_gpt",
            "family_five_hour:gemini_argon"
        ]
    );
    // The probe ran in its own short-lived home: the account home is untouched.
    let home = account_home(&e.data_dir(), SubscriptionProvider::Antigravity, "ag1");
    assert!(!home.join("mock-methods.log").exists());
    assert!(!home.join("tmp").exists());

    // A server that falls back to a browser login is stopped at once.
    std::fs::write(
        &log,
        "DEBUG agy: RefreshError('invalid_scope')\nDEBUG agy: Launching browser login flow\n",
    )
    .unwrap();
    let started = std::time::Instant::now();
    let r = p.poll(&a, Some(&cred("ok"))).await.unwrap();
    assert!(r.needs_signin, "{r:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(20));

    // A server without quota in its debug log: keep harness-observed state.
    use_ag_probe(&e, vec![]);
    let r = p.poll(&a, Some(&cred("ok"))).await.unwrap();
    assert!(r.passive && r.buckets.is_empty());

    // A server that never answers is bounded by the probe timeout.
    std::fs::write(&log, "still starting __hang__\n").unwrap();
    use_ag_probe(
        &e,
        vec!["--mock-ag-debug".into(), log.display().to_string()],
    );
    let quick = AntigravityPoller::new(e.config.clone(), e.data_dir())
        .with_quota_endpoints(vec![])
        .with_probe_timeout(std::time::Duration::from_secs(2));
    assert!(matches!(
        quick.poll(&a, Some(&cred("ok"))).await,
        Err(pill_router_acp::PollError::Transport(_))
    ));

    // The configured status command still takes precedence over the probe.
    configure(&e, &a);
    e.config
        .update(|c| {
            c.pollers.antigravity_status_command = Some(HarnessBinary {
                path: mock_bin(),
                args: vec!["ag-status".into()],
            });
            Ok(())
        })
        .unwrap();
    let r = p.poll(&a, Some(&cred("ok"))).await.unwrap();
    assert_eq!(r.buckets.len(), 1);
    assert_eq!(r.buckets[0].key.to_string(), "family_five_hour:claude_gpt");
}

#[tokio::test]
async fn passive_poll_keeps_harness_observed_buckets() {
    let (e, _) = setup().await;
    let a = account("ag1", SubscriptionProvider::Antigravity);
    let mut q = pill_router_core::quota::AccountQuota::new(
        "ag1",
        SubscriptionProvider::Antigravity,
        e.pool.now(),
    );
    q.upsert_bucket(pill_router_core::quota::QuotaBucket::new(
        pill_router_core::quota::BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
        42.0,
        None,
    ));
    e.pool.quotas().upsert(q);
    let r = pill_router_acp::PollResult {
        passive: true,
        ..Default::default()
    };
    let status = pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &a, &r).unwrap();
    assert_eq!(status, "active");
    assert_eq!(e.pool.quotas().get("ag1").unwrap().buckets.len(), 1);
}

#[tokio::test]
async fn poll_org_ref_reaches_storage_and_the_router_board() {
    let (e, _) = setup().await;
    let a = account("a1", SubscriptionProvider::ClaudeCode);
    let meta = |id: &str| {
        e.db.account_meta(id, pill_router_acp::pollers::META_ORG_REF)
            .unwrap()
    };
    let r = pill_router_acp::PollResult {
        org_ref: Some("  org-team  ".into()),
        ..Default::default()
    };
    pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &a, &r).unwrap();
    assert_eq!(meta("a1").as_deref(), Some("org-team"));
    assert_eq!(e.pool.orgs().get("a1").as_deref(), Some("org-team"));
    // A blank or missing org ref keeps what is known.
    for org_ref in [Some("   ".to_string()), None] {
        let r = pill_router_acp::PollResult {
            org_ref,
            ..Default::default()
        };
        pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &a, &r).unwrap();
        assert_eq!(meta("a1").as_deref(), Some("org-team"));
        assert_eq!(e.pool.orgs().get("a1").as_deref(), Some("org-team"));
    }
    // One shared meta key across crates.
    assert_eq!(
        pill_router_acp::pollers::META_ORG_REF,
        pill_router_core::META_ORG_REF
    );
}

#[tokio::test]
async fn muse_poller_runs_cli_in_isolated_home() {
    let (e, _) = setup().await;
    let p = MusePoller::new(e.config.clone(), e.db.clone(), e.data_dir());
    let a = account("m1", SubscriptionProvider::Muse);
    configure(&e, &a);
    let r = p.poll(&a, None).await.unwrap();
    assert_eq!(r.buckets.len(), 2);
    assert_eq!(r.plan_tier.as_deref(), Some("plus"));
    // Custom usage written into that account's home is what gets reported.
    let home = account_home(&e.data_dir(), SubscriptionProvider::Muse, "m1");
    std::fs::write(
        home.join("mock-usage.json"),
        r#"{"five_hour": {"used_percent": 99}}"#,
    )
    .unwrap();
    let r = p.poll(&a, None).await.unwrap();
    assert_eq!(r.buckets[0].used_pct, 99.0);
}

#[tokio::test]
async fn anthropic_redeemer_uses_org_reset_endpoint_and_maps_results() {
    let (e, seen) = setup().await;
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "tok-a");
    let ar = AnthropicRedeemer::new(
        OutboundClient::new(Duration::from_secs(10)),
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
    )
    .with_orgs(e.pool.orgs().clone());
    let a1 = account("a1", SubscriptionProvider::ClaudeCode);
    let g = |raw: &str| grant("a1", raw, SubscriptionProvider::ClaudeCode);
    assert_eq!(e.pool.orgs().get("a1"), None);

    // Internal ids hold a `:`; the wire id is derived and regex-safe.
    let wire = anthropic_redeem_request_id("org-uuid-1", "ce_9", "rdm_a1:ce_9_1");
    assert!(wire_safe(&wire) && !wire.contains(':'), "{wire}");
    let o = ar.redeem(&a1, &g("ce_9"), "rdm_a1:ce_9_1").await;
    assert!(matches!(o, RedeemOutcome::Redeemed { .. }), "{o:?}");
    let body = seen.bodies.lock()[0].clone();
    assert_eq!(
        body,
        json!({"program": "cedar_ember", "grant_id": "ce_9", "request_id": wire})
    );
    // The org uuid is cached after the first profile lookup.
    assert_eq!(
        e.db.account_meta("a1", pill_router_acp::pollers::META_ORG_REF)
            .unwrap()
            .as_deref(),
        Some("org-uuid-1")
    );
    // ...and mirrored on the router's organization board.
    assert_eq!(e.pool.orgs().get("a1").as_deref(), Some("org-uuid-1"));
    let o = ar.redeem(&a1, &g("ce_9"), "rdm_a1:ce_9_1").await;
    assert!(matches!(o, RedeemOutcome::Redeemed { .. }), "{o:?}");
    assert_eq!(seen.profile_gets.load(Ordering::SeqCst), 1);
    {
        // Both calls sent the same wire id, in the body and the header.
        let bodies = seen.bodies.lock();
        assert_eq!(bodies.len(), 2);
        assert!(bodies.iter().all(|b| b["request_id"] == wire.as_str()));
    }
    {
        let ua = pill_router_acp::pollers::ANTHROPIC_CLI_USER_AGENT;
        let h = seen.headers.lock();
        let keys: Vec<&String> = h
            .iter()
            .filter(|(k, _)| k == "idempotency-key")
            .map(|(_, v)| v)
            .collect();
        assert_eq!(keys, vec![&wire, &wire]);
        assert!(h.iter().any(|(k, v)| k == "profile-user-agent" && v == ua));
        let redeem_uas: Vec<&String> = h
            .iter()
            .filter(|(k, _)| k == "user-agent")
            .map(|(_, v)| v)
            .collect();
        assert_eq!(redeem_uas.len(), 2);
        assert!(redeem_uas.iter().all(|v| *v == ua));
    }

    assert!(matches!(
        ar.redeem(&a1, &g("limited"), "r2").await,
        RedeemOutcome::Rejected { .. }
    ));
    assert!(matches!(
        ar.redeem(&a1, &g("unavail"), "r3").await,
        RedeemOutcome::Ambiguous { .. }
    ));
    // 409 is ambiguous (maybe applied): retry with the same id, never reject.
    assert!(matches!(
        ar.redeem(&a1, &g("busy"), "r4").await,
        RedeemOutcome::Ambiguous { .. }
    ));
    // 404: refused, then the provider cools down without further POSTs.
    assert!(matches!(
        ar.redeem(&a1, &g("gone"), "r5").await,
        RedeemOutcome::Refused { .. }
    ));
    let posts = seen.redeem_posts.load(Ordering::SeqCst);
    assert!(matches!(
        ar.redeem(&a1, &g("ce_9"), "r6").await,
        RedeemOutcome::NotSent { .. }
    ));
    assert_eq!(seen.redeem_posts.load(Ordering::SeqCst), posts);

    // No credential => not sent, no network call (by a redeemer that
    // is not cooling down).
    let fresh = AnthropicRedeemer::new(
        OutboundClient::new(Duration::from_secs(10)),
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
    );
    let o = fresh
        .redeem(
            &account("a2", SubscriptionProvider::ClaudeCode),
            &grant("a2", "x", SubscriptionProvider::ClaudeCode),
            "req-5",
        )
        .await;
    assert!(matches!(o, RedeemOutcome::NotSent { .. }), "{o:?}");
    assert_eq!(seen.redeem_posts.load(Ordering::SeqCst), posts);
}

#[tokio::test]
async fn openai_redeemer_consumes_with_deterministic_uuid_and_maps_codes() {
    let (e, seen) = setup().await;
    e.store_credential("cx1", SubscriptionProvider::Codex, "tok-c");
    let or = OpenAiRedeemer::new(
        OutboundClient::new(Duration::from_secs(10)),
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
    );
    let cx = account("cx1", SubscriptionProvider::Codex);
    let g = |raw: &str| grant("cx1", raw, SubscriptionProvider::Codex);

    assert!(matches!(
        or.redeem(&cx, &g("rc_1"), "rdm_cx1:rc_1_1").await,
        RedeemOutcome::Redeemed { .. }
    ));
    assert!(matches!(
        or.redeem(&cx, &g("rc_1"), "rdm_cx1:rc_1_1").await,
        RedeemOutcome::Redeemed { .. }
    ));
    let bodies = seen.bodies.lock().clone();
    assert_eq!(bodies[0]["credit_id"], "rc_1");
    let id0 = bodies[0]["redeem_request_id"].as_str().unwrap().to_string();
    assert_eq!(bodies[1]["redeem_request_id"].as_str().unwrap(), id0);
    assert_eq!(uuid::Uuid::parse_str(&id0).unwrap().get_version_num(), 5);
    assert!(
        seen.headers
            .lock()
            .iter()
            .any(|(k, v)| k == "chatgpt-account-id" && v == "acct-ref-1")
    );
    for (raw, want) in [
        ("used", "redeemed"),
        ("none", "rejected"),
        ("boom", "ambiguous"),
        ("slow", "ambiguous"),
        ("gone", "refused"),
    ] {
        let got = match or.redeem(&cx, &g(raw), &format!("r-{raw}")).await {
            RedeemOutcome::Redeemed { .. } => "redeemed",
            RedeemOutcome::Rejected { .. } => "rejected",
            RedeemOutcome::Ambiguous { .. } => "ambiguous",
            RedeemOutcome::NotSent { .. } => "not sent",
            RedeemOutcome::Refused { .. } => "refused",
        };
        assert_eq!(got, want, "{raw}");
    }
    // Unreachable endpoint => ambiguous (retry with the same request id).
    let or2 = OpenAiRedeemer::new(
        OutboundClient::new(Duration::from_secs(10)),
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
    );
    e.config
        .update(|c| {
            c.pollers.openai_base_url = "http://127.0.0.1:9".into();
            Ok(())
        })
        .unwrap();
    assert!(matches!(
        or2.redeem(&cx, &g("x"), "req-4").await,
        RedeemOutcome::Ambiguous { .. }
    ));
}

fn refresher(e: &common::Env, base: &str) -> Arc<pill_router_acp::OAuthRefresher> {
    let mut s = pill_router_acp::SigninSettings::default();
    for ep in [&mut s.claude_code, &mut s.codex] {
        ep.token_url = format!("{base}/oauth/token");
        ep.client_id = Some("cid".into());
    }
    Arc::new(pill_router_acp::OAuthRefresher::new(
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
        e.data_dir(),
        OutboundClient::new(Duration::from_secs(10)),
        s,
    ))
}

fn store(e: &common::Env, id: &str, at: &str, rt: &str, expires_in_secs: i64) {
    e.db.upsert_account(id, SubscriptionProvider::ClaudeCode, id, "active")
        .unwrap();
    let c = OAuthCredential {
        access_token: at.into(),
        refresh_token: Some(rt.into()),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::seconds(expires_in_secs)),
        account_ref: Some("acct-ref-1".into()),
        ..Default::default()
    };
    pill_router_acp::store_vault_credential(&e.db, &e.vault, id, &c).unwrap();
}

#[tokio::test]
async fn refresher_is_single_flight_and_persists_rotated_tokens() {
    let (e, seen) = setup().await;
    let base = e.config.current().pollers.anthropic_base_url.clone();
    let rf = refresher(&e, &base);
    store(&e, "a1", "old-at", "old-rt", 30);
    // Two concurrent callers, one refresh.
    let (x, y) = tokio::join!(rf.fresh("a1"), rf.fresh("a1"));
    let (x, y) = (x.unwrap(), y.unwrap());
    assert_eq!(seen.token_posts.load(Ordering::SeqCst), 1);
    assert_eq!(x.access_token.expose(), y.access_token.expose());
    assert!(x.access_token.expose().starts_with("fresh-"));
    let v = pill_router_acp::credentials::load_vault_credential(
        &e.db,
        &e.vault,
        SubscriptionProvider::ClaudeCode,
        "a1",
    )
    .unwrap()
    .unwrap();
    assert_eq!(v.access_token.expose(), x.access_token.expose());
    assert!(v.refresh_token.unwrap().expose().starts_with("rotated-"));
    assert_eq!(v.account_ref.as_deref(), Some("acct-ref-1"));

    // Not expiring: no refresh.
    rf.fresh("a1").await.unwrap();
    assert_eq!(seen.token_posts.load(Ordering::SeqCst), 1);
    // A 401 for an already-rotated token returns the newer one without a POST.
    let again = rf.refresh_after_unauthorized("a1", "old-at").await.unwrap();
    assert_eq!(again.access_token.expose(), x.access_token.expose());
    assert_eq!(seen.token_posts.load(Ordering::SeqCst), 1);
    // A 401 for the current token forces a refresh.
    let forced = rf
        .refresh_after_unauthorized("a1", x.access_token.expose())
        .await
        .unwrap();
    assert_ne!(forced.access_token.expose(), x.access_token.expose());

    // A revoked refresh token marks the account needs_signin.
    store(&e, "a2", "dead-at", "revoked", 10);
    assert!(rf.fresh("a2").await.is_err());
    assert_eq!(
        e.db.get_account("a2").unwrap().unwrap().status,
        "needs_signin"
    );
}

/// The provider has spent the old refresh token by the time its answer is
/// read, so the new pair must be stored whatever `expires_in` says.
#[tokio::test]
async fn a_refresh_with_an_absurd_lifetime_keeps_the_rotated_tokens() {
    let (e, seen) = setup().await;
    let base = e.config.current().pollers.anthropic_base_url.clone();
    let rf = refresher(&e, &base);
    store(&e, "a1", "old-at", "absurd-rt", 30);
    let c = rf.fresh("a1").await.unwrap();
    assert_eq!(c.access_token.expose(), "fresh-1");
    // As when the provider sends no `expires_in`.
    assert_eq!(c.expires_at, None);
    let v = pill_router_acp::credentials::load_vault_credential(
        &e.db,
        &e.vault,
        SubscriptionProvider::ClaudeCode,
        "a1",
    )
    .unwrap()
    .unwrap();
    assert_eq!(v.access_token.expose(), "fresh-1");
    assert_eq!(v.refresh_token.unwrap().expose(), "rotated-1");
    assert_eq!(e.db.get_account("a1").unwrap().unwrap().status, "active");

    // Used as it is until the provider refuses it, then renewed.
    rf.fresh("a1").await.unwrap();
    assert_eq!(seen.token_posts.load(Ordering::SeqCst), 1);
    let renewed = rf
        .refresh_after_unauthorized("a1", "fresh-1")
        .await
        .unwrap();
    assert_eq!(renewed.access_token.expose(), "fresh-2");
    assert!(renewed.expires_at.is_some());
}

/// An access token that names its expiry, as Codex reads it.
fn jwt_expiring(at: i64) -> String {
    use base64::Engine;
    let exp = json!({"exp": at}).to_string();
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(exp);
    format!("e30.{b64}.sig")
}

/// Write `cred` into `home` as its harness does, last changed at `at`.
fn write_home_at(
    provider: SubscriptionProvider,
    home: &std::path::Path,
    cred: &OAuthCredential,
    at: std::time::SystemTime,
) {
    pill_router_acp::harness::materialize_credential(provider, home, cred).unwrap();
    std::fs::File::options()
        .write(true)
        .open(pill_router_acp::harness::credential_path(provider, home))
        .unwrap()
        .set_modified(at)
        .unwrap();
}

/// An expiry in the year 59,000 would outrank the one a harness writes when it
/// rotates the token itself, and its new tokens would be lost.
#[tokio::test]
async fn a_harness_rotation_after_a_refresh_for_millennia_reaches_the_vault() {
    let (e, _) = setup().await;
    let base = e.config.current().pollers.anthropic_base_url.clone();
    let rf = refresher(&e, &base);
    let expires = chrono::Utc::now().timestamp() + 8 * 3600;
    let jwt = jwt_expiring(expires);
    for (id, provider, harness_at) in [
        ("a1", SubscriptionProvider::ClaudeCode, "harness-at"),
        ("cx1", SubscriptionProvider::Codex, jwt.as_str()),
    ] {
        store_for(&e, id, provider, "old-at", "millennia-rt", 30);
        let home = e.home(provider, id);
        std::fs::create_dir_all(&home).unwrap();
        let c = rf.fresh(id).await.unwrap();
        assert!(c.access_token.expose().starts_with("fresh-"), "{provider}");
        assert_eq!(c.expires_at, None, "{provider}");

        // The harness started on that token renews it itself.
        let rotated = OAuthCredential {
            access_token: harness_at.into(),
            refresh_token: Some("harness-rt".into()),
            expires_at: chrono::DateTime::from_timestamp(expires, 0),
            ..Default::default()
        };
        // Later than the vault's copy, however coarse the file times are.
        let later = std::time::SystemTime::now() + Duration::from_secs(1);
        write_home_at(provider, &home, &rotated, later);

        let c = rf.fresh(id).await.unwrap();
        assert_eq!(c.access_token.expose(), harness_at, "{provider}");
        let v = pill_router_acp::credentials::load_vault_credential(&e.db, &e.vault, provider, id)
            .unwrap()
            .unwrap();
        assert_eq!(v.access_token.expose(), harness_at, "{provider}");
        assert_eq!(v.refresh_token.unwrap().expose(), "harness-rt");
        assert_eq!(v.expires_at, rotated.expires_at, "{provider}");
    }
}

/// The other order: the router's refresh is the later one, and a stop kept it
/// from the home, whose file still names a real expiry.
#[tokio::test]
async fn a_refresh_without_an_expiry_beats_an_older_home_file_with_one() {
    let (e, _) = setup().await;
    let base = e.config.current().pollers.anthropic_base_url.clone();
    let rf = refresher(&e, &base);
    let expires = chrono::Utc::now().timestamp() + 8 * 3600;
    let jwt = jwt_expiring(expires);
    for (id, provider, spent_at) in [
        ("a1", SubscriptionProvider::ClaudeCode, "spent-at"),
        ("cx1", SubscriptionProvider::Codex, jwt.as_str()),
    ] {
        store_for(&e, id, provider, "old-at", "millennia-rt", 30);
        let home = e.home(provider, id);
        std::fs::create_dir_all(&home).unwrap();
        let fresh = rf.fresh(id).await.unwrap();
        assert_eq!(fresh.expires_at, None, "{provider}");
        let spent = OAuthCredential {
            access_token: spent_at.into(),
            refresh_token: Some("spent-rt".into()),
            expires_at: chrono::DateTime::from_timestamp(expires, 0),
            ..Default::default()
        };
        let earlier = std::time::SystemTime::now() - Duration::from_secs(60);
        write_home_at(provider, &home, &spent, earlier);
        let read = |home| {
            let (c, _) = pill_router_acp::harness::read_home_credential(provider, home).unwrap();
            (c.access_token.expose().to_string(), c.expires_at)
        };
        assert_eq!(read(&home), (spent_at.to_string(), spent.expires_at));

        let c = rf.fresh(id).await.unwrap();
        assert_eq!(c.access_token.expose(), fresh.access_token.expose());
        let v = pill_router_acp::credentials::load_vault_credential(&e.db, &e.vault, provider, id)
            .unwrap()
            .unwrap();
        assert_eq!(v.access_token.expose(), fresh.access_token.expose());
        assert_eq!(
            v.refresh_token.unwrap().expose(),
            fresh.refresh_token.unwrap().expose()
        );
        // The home gets it too.
        assert_eq!(read(&home).0, fresh.access_token.expose(), "{provider}");
    }
}

/// A reset time out of range costs neither the account's own reading nor the
/// other accounts' polls.
#[tokio::test]
async fn an_absurd_reset_time_does_not_stop_the_other_accounts_polls() {
    let (e, _) = setup().await;
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "good");
    let muse = account("m1", SubscriptionProvider::Muse);
    configure(&e, &muse);
    e.db.upsert_account("m1", muse.provider, "m1", "active")
        .unwrap();
    let home = account_home(&e.data_dir(), muse.provider, "m1");
    std::fs::create_dir_all(&home).unwrap();
    let lp = default_loop(&e);
    for used in [40.0, 50.0] {
        let usage = json!({"five_hour": {"used_percent": used, "resets_in_seconds": 1e30}});
        std::fs::write(home.join("mock-usage.json"), usage.to_string()).unwrap();
        let health = lp.poll_now(None).await;
        let of = |id: &str| health.iter().find(|h| h.account_id == id).unwrap();
        assert_eq!(of("a1").status, "active");
        assert_eq!(of("a1").buckets.len(), 3);
        assert_eq!(of("m1").status, "active");
        assert_eq!(of("m1").buckets.len(), 1);
        assert_eq!(of("m1").buckets[0].used_pct, used);
        assert_eq!(of("m1").buckets[0].resets_at, None);
    }
}

#[tokio::test]
async fn refresh_rejected_during_a_poll_logs_exactly_one_signin_alert() {
    use pill_router_core::events::{ActivityEventKind, ActivityQuery, ActivitySeverity};
    let (e, seen) = setup().await;
    let base = e.config.current().pollers.anthropic_base_url.clone();
    // Expiring with a revoked refresh token: the poll's own credential
    // refresh is rejected and marks the account before the poll result lands.
    store(&e, "a2", "dead-at", "revoked", 10);
    let pollers = PollerLoop::default_pollers(
        &e.config,
        &e.data_dir(),
        OutboundClient::new(Duration::from_secs(10)),
        &e.db,
        &e.vault,
    );
    let lp = PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        pollers,
    );
    lp.set_refresher(refresher(&e, &base));
    let alerts = || {
        e.db.query_activity_events(&ActivityQuery {
            kind: Some(ActivityEventKind::SigninAlert),
            account_id: Some("a2".into()),
            ..Default::default()
        })
        .unwrap()
        .events
    };

    let h = lp.poll_now(Some("a2")).await;
    assert_eq!(h[0].status, "needs_signin", "{h:?}");
    assert!(seen.token_posts.load(Ordering::SeqCst) >= 1);
    let a = alerts();
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!(a[0].severity, ActivitySeverity::Warn);
    assert_eq!(a[0].summary, "a2 needs to be signed in again");
    assert_eq!(a[0].detail.as_ref().unwrap()["previous_status"], "active");

    // Later polls that find it still blocked add nothing.
    lp.poll_now(Some("a2")).await;
    lp.poll_now(Some("a2")).await;
    assert_eq!(alerts().len(), 1);
}

#[tokio::test]
async fn redeemer_refreshes_once_after_401_and_retries_same_request_id() {
    let (e, seen) = setup().await;
    let base = e.config.current().pollers.anthropic_base_url.clone();
    store(&e, "a1", "stale", "rt", 3600);
    let ar = AnthropicRedeemer::new(
        OutboundClient::new(Duration::from_secs(10)),
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
    )
    .with_refresher(refresher(&e, &base));
    let o = ar
        .redeem(
            &account("a1", SubscriptionProvider::ClaudeCode),
            &grant("a1", "ce_9", SubscriptionProvider::ClaudeCode),
            "rdm_a1:ce_9_1",
        )
        .await;
    assert!(matches!(o, RedeemOutcome::Redeemed { .. }), "{o:?}");
    assert_eq!(seen.token_posts.load(Ordering::SeqCst), 1);
    // Pre- and post-refresh attempts send the same derived wire id.
    let wire = anthropic_redeem_request_id("org-uuid-1", "ce_9", "rdm_a1:ce_9_1");
    assert!(wire_safe(&wire), "{wire}");
    let keys: Vec<String> = seen
        .headers
        .lock()
        .iter()
        .filter(|(k, _)| k == "idempotency-key")
        .map(|(_, v)| v.clone())
        .collect();
    assert_eq!(keys, vec![wire.clone(), wire.clone()]);
    let ids: Vec<Value> = seen
        .bodies
        .lock()
        .iter()
        .map(|b| b["request_id"].clone())
        .collect();
    assert_eq!(ids, vec![json!(wire), json!(wire)]);
}

struct CountHook(AtomicUsize);

#[async_trait]
impl PostPollHook for CountHook {
    async fn after_poll(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn poller_loop_updates_graph_db_status_and_calls_hook() {
    let (e, _) = setup().await;
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "good");
    e.store_credential("a2", SubscriptionProvider::ClaudeCode, "expired");
    e.store_credential("cx1", SubscriptionProvider::Codex, "good");
    let http = OutboundClient::new(Duration::from_secs(10));
    let pollers = PollerLoop::default_pollers(&e.config, &e.data_dir(), http, &e.db, &e.vault);
    let lp = PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        pollers,
    );
    let hook = Arc::new(CountHook(AtomicUsize::new(0)));
    lp.set_hook(hook.clone());

    let health = lp.poll_now(None).await;
    assert_eq!(health.len(), 3);
    assert_eq!(hook.0.load(Ordering::SeqCst), 1);

    let a1 = health.iter().find(|h| h.account_id == "a1").unwrap();
    assert_eq!(a1.status, "active");
    assert_eq!(a1.grants, 1);
    assert_eq!(e.pool.quotas().get("a1").unwrap().buckets.len(), 3);
    assert_eq!(e.db.load_buckets("a1").unwrap().len(), 3);
    assert_eq!(e.db.get_account("a1").unwrap().unwrap().status, "active");
    assert!(
        e.db.list_grants()
            .unwrap()
            .iter()
            .any(|g| g.id == "cx1:rc_1")
    );

    let a2 = health.iter().find(|h| h.account_id == "a2").unwrap();
    assert_eq!(a2.status, "needs_signin");
    assert!(e.pool.quotas().get("a2").unwrap().needs_signin);
    assert_eq!(
        e.db.get_account("a2").unwrap().unwrap().status,
        "needs_signin"
    );
    // needs_signin accounts drop out of routing.
    let plan = e
        .pool
        .plan(&e.config.current(), "claude-opus-5-5", None)
        .unwrap();
    assert_eq!(plan.chain(), vec!["acct:a1".to_string()]);

    let h = lp.account_health_check("cx1").await.unwrap();
    assert_eq!(h.plan_tier.as_deref(), Some("plus"));
    // A health check never triggers the post-poll hook (auto-consume).
    assert_eq!(hook.0.load(Ordering::SeqCst), 1);
    lp.poll_accounts(None, false).await;
    assert_eq!(hook.0.load(Ordering::SeqCst), 1);
    lp.poll_accounts(Some("cx1"), true).await;
    assert_eq!(hook.0.load(Ordering::SeqCst), 2);
    assert!(lp.account_health_check("nope").await.is_err());
    let json = serde_json::to_string(&health).unwrap();
    assert!(!json.contains("good") && !json.contains("refresh-value"));

    // Transport failures become error status + an error event.
    e.config
        .update(|c| {
            c.pollers.openai_base_url = "http://127.0.0.1:9".into();
            Ok(())
        })
        .unwrap();
    let h = lp.account_health_check("cx1").await.unwrap();
    assert_eq!(h.status, "error");
    assert!(
        e.db.recent_errors(5)
            .unwrap()
            .iter()
            .any(|x| x.kind == "quota_poll")
    );

    // The background loop runs and stops on shutdown.
    let (tx, rx) = tokio::sync::watch::channel(false);
    let handle = Arc::new(lp).spawn(rx);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    tx.send(true).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .unwrap()
        .unwrap();
    assert!(hook.0.load(Ordering::SeqCst) >= 3);
}

struct SlowPoller;

#[async_trait]
impl QuotaPoller for SlowPoller {
    fn provider(&self) -> SubscriptionProvider {
        SubscriptionProvider::ClaudeCode
    }
    async fn poll(
        &self,
        _account: &AccountConfig,
        _credential: Option<&OAuthCredential>,
    ) -> Result<pill_router_acp::PollResult, pill_router_acp::PollError> {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        Ok(Default::default())
    }
}

#[tokio::test]
async fn one_slow_account_cannot_stall_a_polling_pass() {
    let (e, _) = setup().await;
    e.store_credential("cx1", SubscriptionProvider::Codex, "good");
    let mut pollers = PollerLoop::default_pollers(
        &e.config,
        &e.data_dir(),
        OutboundClient::new(Duration::from_secs(10)),
        &e.db,
        &e.vault,
    );
    pollers.insert(SubscriptionProvider::ClaudeCode, Arc::new(SlowPoller));
    let lp = PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        pollers,
    );
    lp.set_poll_timeout(std::time::Duration::from_millis(300));
    let started = std::time::Instant::now();
    let health = lp.poll_accounts(None, false).await;
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    let a1 = health.iter().find(|h| h.account_id == "a1").unwrap();
    assert_eq!(a1.status, "error");
    assert!(a1.error.as_deref().unwrap().contains("timed out"));
    let cx = health.iter().find(|h| h.account_id == "cx1").unwrap();
    assert_eq!(cx.status, "active");
}

/// What the panics below say: as if they quoted a provider's reply.
const PANIC_TEXT: &str = "cannot read reply {token: hunter2}";
/// The fixed message an account shows instead.
const POLL_PANICKED: &str = "quota poll ended unexpectedly";

/// Panics for the accounts it holds, and counts every poll.
#[derive(Default)]
struct PanickingPoller {
    panics_for: Mutex<Vec<&'static str>>,
    polls: AtomicUsize,
}

#[async_trait]
impl QuotaPoller for PanickingPoller {
    fn provider(&self) -> SubscriptionProvider {
        SubscriptionProvider::ClaudeCode
    }
    async fn poll(
        &self,
        account: &AccountConfig,
        _credential: Option<&OAuthCredential>,
    ) -> Result<pill_router_acp::PollResult, pill_router_acp::PollError> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        // Not at its first step, as a real poll would.
        tokio::task::yield_now().await;
        let panics = self.panics_for.lock().contains(&account.id.as_str());
        assert!(!panics, "{PANIC_TEXT}");
        Ok(claude_poll(Some(10.0), 20.0))
    }
}

/// The two Claude accounts of [`base_config`], polled by a
/// [`PanickingPoller`] that panics for `panics_for`.
fn panicking_loop(panics_for: &[&'static str]) -> (common::Env, PollerLoop, Arc<PanickingPoller>) {
    let e = env_with(base_config("strict_priority"));
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "t1");
    e.store_credential("a2", SubscriptionProvider::ClaudeCode, "t2");
    let poller = Arc::new(PanickingPoller::default());
    poller.panics_for.lock().extend(panics_for);
    let mut pollers = pill_router_acp::PollerRegistry::new();
    pollers.insert(SubscriptionProvider::ClaudeCode, poller.clone());
    let lp = PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        pollers,
    );
    (e, lp, poller)
}

fn status(e: &common::Env, id: &str) -> (String, Option<String>) {
    let a = e.db.get_account(id).unwrap().unwrap();
    (a.status, a.last_error)
}

#[tokio::test]
async fn a_poll_that_panics_fails_alone_with_a_fixed_message() {
    listen();
    let (e, lp, _) = panicking_loop(&["a1"]);
    let health = lp.poll_accounts(None, false).await;
    let of = |id: &str| health.iter().find(|h| h.account_id == id).unwrap();
    assert_eq!(of("a2").status, "active");
    assert_eq!(e.pool.quotas().get("a2").unwrap().buckets.len(), 3);
    assert_eq!(of("a1").status, "error");
    assert_eq!(of("a1").error.as_deref(), Some(POLL_PANICKED));
    assert_eq!(
        status(&e, "a1"),
        ("error".to_string(), Some(POLL_PANICKED.to_string()))
    );
    let errors = e.db.recent_errors(10).unwrap();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].kind, "quota_poll");
    assert_eq!(errors[0].message, POLL_PANICKED);
    assert_eq!(errors[0].target.as_deref(), Some("acct:a1"));
    assert_eq!(
        errors[0].provenance,
        pill_router_core::usage::ErrorProvenance::Local
    );
    // A health check polls in its caller's task: it answers, too.
    let h = lp.account_health_check("a1").await.unwrap();
    assert_eq!(h.error.as_deref(), Some(POLL_PANICKED));
    assert!(logged("hunter2").is_empty());
}

/// How a poll of a [`ScriptedPoller`] ends.
#[derive(Clone, Debug)]
enum PollEnds {
    Answers(Box<pill_router_acp::PollResult>),
    Fails,
    Hangs,
    Panics,
}

/// The ways a poll fails, and a part of what the account then shows.
const POLL_FAILURES: [(PollEnds, &str); 3] = [
    (PollEnds::Fails, "upstream down"),
    (PollEnds::Hangs, "timed out"),
    (PollEnds::Panics, POLL_PANICKED),
];

struct ScriptedPoller(Mutex<PollEnds>);

#[async_trait]
impl QuotaPoller for ScriptedPoller {
    fn provider(&self) -> SubscriptionProvider {
        SubscriptionProvider::ClaudeCode
    }
    async fn poll(
        &self,
        _account: &AccountConfig,
        _credential: Option<&OAuthCredential>,
    ) -> Result<pill_router_acp::PollResult, pill_router_acp::PollError> {
        let ends = self.0.lock().clone();
        match ends {
            PollEnds::Answers(r) => Ok(*r),
            PollEnds::Fails => Err(pill_router_acp::PollError::Transport(
                "upstream down".into(),
            )),
            PollEnds::Hangs => std::future::pending().await,
            PollEnds::Panics => panic!("{PANIC_TEXT}"),
        }
    }
}

/// `a1`, polled by a [`ScriptedPoller`].
struct Scripted {
    e: common::Env,
    lp: PollerLoop,
    poller: Arc<ScriptedPoller>,
}

impl Scripted {
    fn new() -> Self {
        let e = env_with(base_config("strict_priority"));
        e.store_credential("a1", SubscriptionProvider::ClaudeCode, "t1");
        Self::of(e, SubscriptionProvider::ClaudeCode)
    }

    fn of(e: common::Env, provider: SubscriptionProvider) -> Self {
        let poller = Arc::new(ScriptedPoller(Mutex::new(PollEnds::Fails)));
        let mut pollers = pill_router_acp::PollerRegistry::new();
        pollers.insert(provider, poller.clone());
        let lp = PollerLoop::new(
            e.config.clone(),
            e.pool.clone(),
            e.db.clone(),
            e.vault.clone(),
            pollers,
        );
        Self { e, lp, poller }
    }

    async fn poll(&self, ends: &PollEnds) -> pill_router_acp::AccountHealth {
        *self.poller.0.lock() = ends.clone();
        self.lp.account_health_check("a1").await.unwrap()
    }

    async fn answers(&self, r: &pill_router_acp::PollResult) -> String {
        self.poll(&PollEnds::Answers(Box::new(r.clone())))
            .await
            .status
    }

    /// A poll that ends as `ends`: the check says so, with `text`, and so
    /// does the error log.
    async fn fails(&self, ends: &PollEnds, text: &str) {
        let h = self.poll(ends).await;
        assert_eq!(h.status, "error", "{ends:?}");
        assert!(!h.needs_signin && !h.validation_required, "{ends:?}");
        let error = h.error.unwrap();
        assert!(error.contains(text), "{error}");
        let newest = &self.e.db.recent_errors(1).unwrap()[0];
        assert_eq!(
            (newest.kind.as_str(), &newest.message),
            ("quota_poll", &error)
        );
    }

    fn row(&self) -> (String, Option<String>) {
        status(&self.e, "a1")
    }

    fn signin_alerts(&self) -> usize {
        use pill_router_core::events::{ActivityEventKind, ActivityQuery};
        let query = ActivityQuery {
            kind: Some(ActivityEventKind::SigninAlert),
            ..Default::default()
        };
        self.e
            .db
            .query_activity_events(&query)
            .unwrap()
            .events
            .len()
    }
}

/// A poll that fails says nothing about a stored sign-in block, which is all
/// that keeps the account out after a restart.
#[tokio::test(start_paused = true)]
async fn a_failed_poll_keeps_a_stored_sign_in_block_and_its_reason() {
    let blocked = |validation_required: bool| pill_router_acp::PollResult {
        needs_signin: !validation_required,
        validation_required,
        problem: Some("the reason".into()),
        ..Default::default()
    };
    for (r, stored) in [
        (blocked(false), "needs_signin"),
        (blocked(true), "validation_required"),
    ] {
        for (ends, text) in POLL_FAILURES {
            let s = Scripted::new();
            let block = (stored.to_string(), Some("the reason".to_string()));
            assert_eq!(s.answers(&r).await, stored);
            assert_eq!((s.row(), s.signin_alerts()), (block.clone(), 1));
            for _ in 0..2 {
                s.fails(&ends, text).await;
                assert_eq!(s.row(), block, "{ends:?}");
            }
            // Seen again: no news.
            assert_eq!(s.answers(&r).await, stored);
            assert_eq!((s.row(), s.signin_alerts()), (block, 1), "{ends:?}");

            // A poll that answers rules, also right after one that failed.
            s.fails(&ends, text).await;
            assert_eq!(s.answers(&Default::default()).await, "active");
            assert_eq!(s.row(), ("active".to_string(), None));

            // Any other status becomes `error`, with the failure's text.
            s.fails(&ends, text).await;
            let (status, why) = s.row();
            assert_eq!(status, "error");
            assert!(why.as_deref().unwrap().contains(text), "{why:?}");
        }
    }
}

/// The first poll of an account without a stored row still makes one.
#[tokio::test]
async fn a_failed_first_poll_stores_the_account() {
    let s = Scripted::new();
    s.e.db
        .with(|c| c.execute_batch("DELETE FROM accounts"))
        .unwrap();
    s.fails(&PollEnds::Fails, "upstream down").await;
    let (status, why) = s.row();
    assert_eq!(status, "error");
    assert!(why.unwrap().contains("upstream down"));
}

/// A block for want of a project is known by its reason: a failed poll leaves
/// that, so a poll that finds the project still lifts it.
#[tokio::test(start_paused = true)]
async fn a_no_project_block_is_lifted_after_a_failed_poll() {
    use pill_router_acp::antigravity_project::NO_PROJECT_PROBLEM;
    let no_project = pill_router_acp::PollResult {
        needs_signin: true,
        problem: Some(NO_PROJECT_PROBLEM.into()),
        ..Default::default()
    };
    let passive = |project: Option<&str>| pill_router_acp::PollResult {
        passive: true,
        project_id: project.map(str::to_string),
        ..Default::default()
    };
    for (ends, text) in POLL_FAILURES {
        let s = Scripted::new();
        assert_eq!(s.answers(&no_project).await, "needs_signin");
        s.fails(&ends, text).await;
        assert_eq!(s.answers(&passive(None)).await, "needs_signin");
        assert_eq!(s.row().1.as_deref(), Some(NO_PROJECT_PROBLEM), "{ends:?}");
        s.fails(&ends, text).await;
        assert_eq!(s.answers(&passive(Some("p-1"))).await, "active", "{ends:?}");
        assert_eq!(s.row(), ("active".to_string(), None));
        assert!(!s.e.pool.quotas().get("a1").unwrap().needs_signin);
    }
}

/// Refuses every credential, and marks the account as the real one does.
struct RejectedRenewal(pill_router_core::Database);

#[async_trait]
impl CredentialRefresher for RejectedRenewal {
    async fn fresh(&self, id: &str) -> pill_router_core::CoreResult<OAuthCredential> {
        pill_router_core::events::set_account_status_noting_signin(
            &self.0,
            id,
            "needs_signin",
            Some("renewal rejected"),
            chrono::Utc::now(),
        )?;
        Err(pill_router_core::CoreError::NoCredential(
            "needs_signin: renewal rejected".into(),
        ))
    }
    async fn refresh_after_unauthorized(
        &self,
        id: &str,
        _: &str,
    ) -> pill_router_core::CoreResult<OAuthCredential> {
        self.fresh(id).await
    }
}

/// The block was stored by the very poll that then fails.
#[tokio::test(start_paused = true)]
async fn a_failed_poll_keeps_the_block_its_own_renewal_stored() {
    for (ends, text) in POLL_FAILURES {
        let s = Scripted::new();
        s.lp.set_refresher(Arc::new(RejectedRenewal(s.e.db.clone())));
        s.fails(&ends, text).await;
        let block = ("needs_signin".into(), Some("renewal rejected".into()));
        assert_eq!((s.row(), s.signin_alerts()), (block, 1), "{ends:?}");
    }
}

/// `a1`, whose token is due for a renewal at every use: `rejects` says how the
/// token endpoint answers. `model` is served by it alone.
struct Renewing {
    s: Scripted,
    rf: Arc<pill_router_acp::OAuthRefresher>,
    rejects: Arc<AtomicBool>,
}

impl Renewing {
    async fn new(provider: SubscriptionProvider) -> Self {
        let rejects = Arc::new(AtomicBool::new(false));
        let answer = |State(rejects): State<Arc<AtomicBool>>| async move {
            if rejects.load(Ordering::SeqCst) {
                let refused = json!({"error": "forbidden"});
                return (StatusCode::FORBIDDEN, Json(refused));
            }
            let pair = json!({"access_token": "at", "refresh_token": "rt", "expires_in": 60});
            (StatusCode::OK, Json(pair))
        };
        let app = axum::Router::new()
            .route("/oauth/token", post(answer))
            .with_state(rejects.clone());
        let base = serve(app).await;
        let cfg = pill_router_core::RouterConfig::parse(&format!(
            r#"
            [[accounts]]
            id = "a1"
            provider = "{provider}"
            [[models]]
            model = "model"
            [[models.tiers]]
            target = {{ kind = "subscription_pool", provider = "{provider}" }}
            "#
        ))
        .unwrap();
        let e = env_with(cfg);
        store_for(&e, "a1", provider, "old-at", "old-rt", 30);
        let rf = refresher(&e, &base);
        let s = Scripted::of(e, provider);
        s.lp.set_refresher(rf.clone());
        Self { s, rf, rejects }
    }

    /// A request's renewal, as it may come between two polls.
    async fn renew(&self, works: bool) {
        self.rejects.store(!works, Ordering::SeqCst);
        assert_eq!(self.rf.fresh("a1").await.is_ok(), works);
    }

    /// The accounts `pool` sends requests to after a health pass.
    fn routed(&self, pool: &Arc<pill_router_core::routing::ModelPoolRouter>) -> Vec<String> {
        let e = &self.s.e;
        let health = pill_router_acp::health::HealthMonitor::new(
            e.config.clone(),
            e.db.clone(),
            pool.clone(),
            Arc::new(NoProbes),
        );
        health.restore().unwrap();
        health.evaluate(pool.now()).unwrap();
        let plan = pool.plan(&e.config.current(), "model", None);
        plan.map(|p| p.chain()).unwrap_or_default()
    }

    /// The same for this router and for one started now on its database.
    fn assert_routed(&self, want: &[&str]) {
        let clock = pill_router_core::system_clock();
        let restarted = Arc::new(pill_router_core::routing::ModelPoolRouter::new(clock));
        assert_eq!(self.routed(&self.s.e.pool), want);
        assert_eq!(self.routed(&restarted), want, "after a restart");
    }
}

struct NoProbes;

#[async_trait]
impl pill_router_acp::health::Prober for NoProbes {
    fn supports(&self, _: SubscriptionProvider) -> bool {
        false
    }
    async fn probe(
        &self,
        _: &AccountConfig,
        _: pill_router_acp::ProbeModels,
        _: pill_router_acp::ModelFilter,
        _: Duration,
    ) -> pill_router_core::account_health::ProbeResult {
        unreachable!("a health pass probes nothing itself")
    }
}

const OAUTH: [SubscriptionProvider; 2] = [
    SubscriptionProvider::ClaudeCode,
    SubscriptionProvider::Codex,
];

/// A failed poll proves nothing, but a renewal that works does: the account
/// is back although no poll answers.
#[tokio::test]
async fn a_renewal_that_works_again_ends_the_block_of_a_rejected_one() {
    for provider in OAUTH {
        for (ends, text) in [
            (PollEnds::Fails, "upstream down"),
            (PollEnds::Panics, POLL_PANICKED),
        ] {
            let r = Renewing::new(provider).await;
            r.assert_routed(&["acct:a1"]);
            r.renew(false).await;
            let (status, why) = r.s.row();
            assert_eq!(status, "needs_signin", "{provider}");
            assert!(why.as_deref().unwrap().contains("HTTP 403"), "{why:?}");
            assert_eq!(r.s.signin_alerts(), 1);
            r.assert_routed(&[]);

            // The failing poll renews the token first.
            r.rejects.store(false, Ordering::SeqCst);
            r.s.fails(&ends, text).await;
            let (status, why) = r.s.row();
            assert_eq!(status, "error", "{provider} {ends:?}");
            assert!(why.as_deref().unwrap().contains(text), "{why:?}");
            r.assert_routed(&["acct:a1"]);

            // Rejected again: that is news.
            r.renew(false).await;
            assert_eq!(r.s.row().0, "needs_signin", "{provider}");
            assert_eq!(r.s.signin_alerts(), 2, "{provider}");
            r.assert_routed(&[]);
        }
    }
}

/// The provider refuses the token itself: a renewal does not make up for that.
#[tokio::test]
async fn a_good_renewal_does_not_end_a_block_the_provider_answered_with() {
    for provider in OAUTH {
        let r = Renewing::new(provider).await;
        r.renew(false).await;
        r.renew(true).await;
        assert_eq!(r.s.row(), ("pending".to_string(), None), "{provider}");

        let refused = pill_router_acp::PollResult::unauthorized();
        assert_eq!(r.s.answers(&refused).await, "needs_signin");
        let block = ("needs_signin".to_string(), None);
        assert_eq!(r.s.row(), block, "{provider}");
        r.renew(true).await;
        r.s.fails(&PollEnds::Fails, "upstream down").await;
        assert_eq!(r.s.row(), block, "{provider}");
        r.assert_routed(&[]);
    }
}

/// A poll that finds the renewal rejected keeps the reason, so the next good
/// one still ends the stored block. The live flag is a poll's to clear.
#[tokio::test]
async fn a_poll_that_confirms_a_rejected_renewal_keeps_its_reason() {
    for provider in OAUTH {
        let r = Renewing::new(provider).await;
        r.renew(false).await;
        let block = r.s.row();
        let signed_out = pill_router_acp::PollResult::signin_required();
        assert_eq!(r.s.answers(&signed_out).await, "needs_signin");
        assert_eq!((r.s.row(), r.s.signin_alerts()), (block, 1), "{provider}");

        r.renew(true).await;
        assert_eq!(r.s.row(), ("pending".to_string(), None), "{provider}");
        let flagged = || r.s.e.pool.quotas().get("a1").unwrap().needs_signin;
        assert!(flagged(), "{provider}");
        assert_eq!(r.s.answers(&Default::default()).await, "active");
        assert!(!flagged(), "{provider}");
    }
}

/// Blocks a renewal has nothing to do with outlast a good one.
#[tokio::test]
async fn a_good_renewal_leaves_other_blocks_alone() {
    use pill_router_acp::antigravity_project::NO_PROJECT_PROBLEM;
    for provider in OAUTH {
        let r = Renewing::new(provider).await;
        for (status, why) in [
            ("needs_signin", NO_PROJECT_PROBLEM),
            ("validation_required", "verify the account"),
        ] {
            let db = &r.s.e.db;
            db.set_account_status("a1", status, Some(why)).unwrap();
            r.renew(true).await;
            let block = (status.to_string(), Some(why.to_string()));
            assert_eq!(r.s.row(), block, "{provider}");
        }
    }
}

/// The background loop on paused time: the first pass runs at once, the next
/// ones every [`PASS_EVERY`].
fn spawn_loop(
    e: &common::Env,
    lp: PollerLoop,
) -> (
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<()>,
) {
    let edit = e.config.update(|c| {
        c.pollers.interval_secs = PASS_EVERY.as_secs();
        Ok(())
    });
    edit.unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    (stop, Arc::new(lp).spawn(stopped))
}

const PASS_EVERY: Duration = Duration::from_secs(60);

/// The loop is still there, and ends when told to, long before its next pass.
async fn stops(stop: tokio::sync::watch::Sender<bool>, task: tokio::task::JoinHandle<()>) {
    assert!(!task.is_finished());
    stop.send(true).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(1), task).await;
    ended.expect("the loop did not stop").unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_loop_outlives_a_poll_that_panics_and_the_account_recovers() {
    let (e, lp, poller) = panicking_loop(&["a1"]);
    let (stop, task) = spawn_loop(&e, lp);
    let polls = || poller.polls.load(Ordering::SeqCst);

    // Not retried before the next pass.
    tokio::time::sleep(PASS_EVERY / 2).await;
    assert_eq!(polls(), 2);
    assert_eq!(status(&e, "a1").0, "error");
    assert_eq!(status(&e, "a2").0, "active");
    tokio::time::sleep(PASS_EVERY).await;
    assert_eq!(polls(), 4);
    assert_eq!(status(&e, "a1").0, "error");

    poller.panics_for.lock().clear();
    tokio::time::sleep(PASS_EVERY).await;
    assert_eq!(polls(), 6);
    assert_eq!(status(&e, "a1"), ("active".to_string(), None));
    assert_eq!(e.pool.quotas().get("a1").unwrap().buckets.len(), 3);
    stops(stop, task).await;
}

/// The check before an unclear reset is sent again runs inside a planner pass,
/// which it must not end: a poll that panics fails like one that times out.
#[tokio::test]
async fn the_check_of_an_unclear_reset_that_panics_is_an_error() {
    listen();
    let (e, lp, poller) = panicking_loop(&["a1"]);
    let grants = lp.refresh_grants("a1").await.unwrap_err();
    let grant = lp.refresh_grant("a1", "g").await.unwrap_err();
    for said in [grants, grant] {
        assert_eq!(
            said.to_string(),
            "harness error: poll of `a1` ended unexpectedly"
        );
    }
    assert!(logged("hunter2").is_empty());
    // Nothing of it was stored.
    assert!(e.pool.quotas().get("a1").is_none());

    poller.panics_for.lock().clear();
    assert_eq!(lp.refresh_grants("a1").await.unwrap(), []);
    assert_eq!(e.pool.quotas().get("a1").unwrap().buckets.len(), 3);
}

/// Counts its calls and panics in each.
struct PanickingHook(AtomicUsize);

#[async_trait]
impl PostPollHook for PanickingHook {
    async fn after_poll(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("{PANIC_TEXT}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_loop_outlives_a_hook_that_panics() {
    listen();
    let (e, lp, poller) = panicking_loop(&[]);
    let hook = Arc::new(PanickingHook(AtomicUsize::new(0)));
    lp.set_hook(hook.clone());
    let (stop, task) = spawn_loop(&e, lp);
    tokio::time::sleep(PASS_EVERY / 2).await;
    assert_eq!(hook.0.load(Ordering::SeqCst), 1);
    tokio::time::sleep(PASS_EVERY).await;
    assert_eq!(hook.0.load(Ordering::SeqCst), 2);
    assert_eq!(poller.polls.load(Ordering::SeqCst), 4);
    let lines = logged("a quota polling pass ended unexpectedly");
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines.iter().all(|l| l.contains("ERROR")), "{lines:?}");
    assert!(logged("hunter2").is_empty());
    assert_eq!(status(&e, "a1").0, "active");
    stops(stop, task).await;
}

/// Answers after a short delay, with one bucket or (when `fail`) an error.
struct DelayedPoller {
    fail: bool,
}

#[async_trait]
impl QuotaPoller for DelayedPoller {
    fn provider(&self) -> SubscriptionProvider {
        SubscriptionProvider::ClaudeCode
    }
    async fn poll(
        &self,
        _account: &AccountConfig,
        _credential: Option<&OAuthCredential>,
    ) -> Result<pill_router_acp::PollResult, pill_router_acp::PollError> {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        if self.fail {
            return Err(pill_router_acp::PollError::Transport(
                "upstream down".into(),
            ));
        }
        Ok(pill_router_acp::PollResult {
            buckets: vec![pill_router_core::quota::QuotaBucket::new(
                pill_router_core::quota::BucketKey::new(BucketKind::FiveHour),
                10.0,
                None,
            )],
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn a_rename_during_a_poll_is_not_overwritten() {
    for fail in [false, true] {
        let (e, _) = setup().await;
        e.store_credential("a1", SubscriptionProvider::ClaudeCode, "good");
        let mut pollers = pill_router_acp::PollerRegistry::new();
        pollers.insert(
            SubscriptionProvider::ClaudeCode,
            Arc::new(DelayedPoller { fail }),
        );
        let lp = Arc::new(PollerLoop::new(
            e.config.clone(),
            e.pool.clone(),
            e.db.clone(),
            e.vault.clone(),
            pollers,
        ));
        let running = {
            let lp = lp.clone();
            tokio::spawn(async move { lp.poll_accounts(Some("a1"), false).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        // The same two writes the rename control makes.
        e.config
            .update(|c| {
                c.accounts.iter_mut().find(|a| a.id == "a1").unwrap().label = "Renamed".into();
                Ok(())
            })
            .unwrap();
        e.db.set_account_label("a1", "Renamed").unwrap();
        let health = running.await.unwrap();
        assert_eq!(
            health[0].status,
            if fail { "error" } else { "active" },
            "fail={fail}"
        );
        let row = e.db.get_account("a1").unwrap().unwrap();
        assert_eq!(row.label, "Renamed", "fail={fail}");
    }
}

#[tokio::test]
async fn poll_loop_refreshes_after_401_and_retries() {
    let (e, seen) = setup().await;
    let base = e.config.current().pollers.anthropic_base_url.clone();
    store(&e, "a1", "expired", "rt", 3600);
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
    lp.set_refresher(refresher(&e, &base));
    let h = lp.account_health_check("a1").await.unwrap();
    assert_eq!(h.status, "active", "{h:?}");
    assert_eq!(seen.token_posts.load(Ordering::SeqCst), 1);
    // Fresh grants for executor reconciliation.
    let grants = lp.refresh_grants("a1").await.unwrap();
    assert_eq!(grants[0].id, "a1:ce_9");
}

fn store_for(
    e: &common::Env,
    id: &str,
    provider: SubscriptionProvider,
    at: &str,
    rt: &str,
    expires_in_secs: i64,
) {
    e.db.upsert_account(id, provider, id, "active").unwrap();
    let c = OAuthCredential {
        access_token: at.into(),
        refresh_token: Some(rt.into()),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::seconds(expires_in_secs)),
        ..Default::default()
    };
    pill_router_acp::store_vault_credential(&e.db, &e.vault, id, &c).unwrap();
}

#[tokio::test]
async fn acp_only_accounts_never_refresh_over_http() {
    let (e, seen) = setup().await;
    let base = e.config.current().pollers.anthropic_base_url.clone();
    // Even if every endpoint pointed at the token mock, nothing may be posted.
    let mut s = pill_router_acp::SigninSettings::default();
    for ep in [&mut s.claude_code, &mut s.codex, &mut s.antigravity] {
        ep.token_url = format!("{base}/oauth/token");
        ep.client_id = Some("cid".into());
    }
    let rf = Arc::new(pill_router_acp::OAuthRefresher::new(
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
        e.data_dir(),
        OutboundClient::new(Duration::from_secs(10)),
        s,
    ));
    for (id, provider) in [
        ("ag1", SubscriptionProvider::Antigravity),
        ("mu1", SubscriptionProvider::Muse),
    ] {
        store_for(&e, id, provider, "expired-at", "rt", -3600);
        let c = rf.fresh(id).await.unwrap();
        assert_eq!(c.access_token.expose(), "expired-at", "returned as-is");
        assert!(
            rf.refresh_after_unauthorized(id, "expired-at")
                .await
                .is_err()
        );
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
        lp.set_refresher(rf.clone());
        let h = lp.check_account(&account(id, provider)).await;
        assert!(!h.needs_signin, "{h:?}");
        assert_ne!(
            e.db.get_account(id).unwrap().unwrap().status,
            "needs_signin"
        );
    }
    assert_eq!(seen.token_posts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn rejected_refresh_adopts_a_harness_rotated_credential() {
    let (e, seen) = setup().await;
    let base = e.config.current().pollers.anthropic_base_url.clone();
    let rf = refresher(&e, &base);
    let p = SubscriptionProvider::ClaudeCode;
    store_for(&e, "a1", p, "old-at", "revoked-race", -10);
    let task = {
        let rf = rf.clone();
        tokio::spawn(async move { rf.fresh("a1").await })
    };
    // While the token endpoint is still answering, the harness rotates on disk.
    while seen.token_posts.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let home = e.home(p, "a1");
    std::fs::create_dir_all(&home).unwrap();
    pill_router_acp::harness::materialize_credential(
        p,
        &home,
        &OAuthCredential {
            access_token: "harness-at".into(),
            refresh_token: Some("harness-rt".into()),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(8)),
            ..Default::default()
        },
    )
    .unwrap();
    let c = task.await.unwrap().unwrap();
    assert_eq!(c.access_token.expose(), "harness-at");
    let v = pill_router_acp::credentials::load_vault_credential(&e.db, &e.vault, p, "a1")
        .unwrap()
        .unwrap();
    assert_eq!(v.refresh_token.unwrap().expose(), "harness-rt");
    assert_ne!(
        e.db.get_account("a1").unwrap().unwrap().status,
        "needs_signin"
    );
}

#[tokio::test]
async fn live_harness_skips_proactive_refresh() {
    let (e, seen) = setup().await;
    let base = e.config.current().pollers.anthropic_base_url.clone();
    let rf = refresher(&e, &base);
    rf.set_live_probe(Arc::new(|id: &str| id == "a1"));
    store_for(
        &e,
        "a1",
        SubscriptionProvider::ClaudeCode,
        "soon-at",
        "rt",
        30,
    );
    assert_eq!(
        rf.fresh("a1").await.unwrap().access_token.expose(),
        "soon-at"
    );
    assert_eq!(seen.token_posts.load(Ordering::SeqCst), 0);
    // Already expired: refreshed even under a live harness.
    store_for(
        &e,
        "a1",
        SubscriptionProvider::ClaudeCode,
        "dead-at",
        "rt",
        -5,
    );
    assert_ne!(
        rf.fresh("a1").await.unwrap().access_token.expose(),
        "dead-at"
    );
    assert_eq!(seen.token_posts.load(Ordering::SeqCst), 1);
}

/// Reports a scripted plan tier per account, with one live bucket.
#[derive(Default)]
struct PlanPoller(Mutex<std::collections::HashMap<String, Option<String>>>);

impl PlanPoller {
    fn set(&self, id: &str, plan: Option<&str>) {
        self.0.lock().insert(id.into(), plan.map(str::to_string));
    }
}

#[async_trait]
impl QuotaPoller for PlanPoller {
    fn provider(&self) -> SubscriptionProvider {
        SubscriptionProvider::ClaudeCode
    }
    async fn poll(
        &self,
        account: &AccountConfig,
        _credential: Option<&OAuthCredential>,
    ) -> Result<pill_router_acp::PollResult, pill_router_acp::PollError> {
        Ok(pill_router_acp::PollResult {
            plan_tier: self.0.lock().get(&account.id).cloned().flatten(),
            ..Default::default()
        })
    }
}

fn plan_loop(e: &common::Env) -> (PollerLoop, Arc<PlanPoller>) {
    let poller = Arc::new(PlanPoller::default());
    let mut pollers = pill_router_acp::PollerRegistry::new();
    pollers.insert(SubscriptionProvider::ClaudeCode, poller.clone());
    let lp = PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        pollers,
    );
    (lp, poller)
}

fn plan(e: &common::Env, id: &str) -> String {
    e.config.current().account(id).unwrap().plan_tier.clone()
}

#[tokio::test]
async fn a_polling_pass_persists_plan_tiers_in_one_config_write() {
    let e = env_with(base_config("strict_priority"));
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "t1");
    e.store_credential("a2", SubscriptionProvider::ClaudeCode, "t2");
    let (lp, poller) = plan_loop(&e);
    poller.set("a1", Some("max_5x"));
    poller.set("a2", Some(" max_20x "));

    let rev = e.config.revision();
    lp.poll_now(None).await;
    assert_eq!(e.config.revision(), rev + 1, "one write for the whole pass");
    assert_eq!(plan(&e, "a1"), "max_5x");
    assert_eq!(plan(&e, "a2"), "max_20x");

    // Same plans again: nothing to write.
    lp.poll_now(None).await;
    assert_eq!(e.config.revision(), rev + 1);

    // A poll that cannot read the plan never clears a known one.
    poller.set("a1", None);
    poller.set("a2", Some("  "));
    lp.poll_accounts(None, false).await;
    assert_eq!(e.config.revision(), rev + 1);
    assert_eq!(plan(&e, "a1"), "max_5x");
    assert_eq!(plan(&e, "a2"), "max_20x");

    // Only the changed account is written.
    poller.set("a1", Some("max_20x"));
    poller.set("a2", Some("max_20x"));
    lp.poll_accounts(None, false).await;
    assert_eq!(e.config.revision(), rev + 2);
    assert_eq!(plan(&e, "a1"), "max_20x");
}

#[tokio::test]
async fn health_checks_and_grant_refreshes_persist_plan_tiers() {
    let e = env_with(base_config("strict_priority"));
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "t1");
    e.store_credential("a2", SubscriptionProvider::ClaudeCode, "t2");
    let (lp, poller) = plan_loop(&e);

    poller.set("a1", Some("max_5x"));
    let h = lp.account_health_check("a1").await.unwrap();
    assert_eq!(h.plan_tier.as_deref(), Some("max_5x"));
    assert_eq!(plan(&e, "a1"), "max_5x");
    assert_eq!(plan(&e, "a2"), "");

    poller.set("a1", None);
    let rev = e.config.revision();
    let h = lp.account_health_check("a1").await.unwrap();
    assert!(h.plan_tier.is_none());
    assert_eq!(plan(&e, "a1"), "max_5x");
    assert_eq!(e.config.revision(), rev);

    poller.set("a2", Some("pro"));
    lp.refresh_grants("a2").await.unwrap();
    assert_eq!(plan(&e, "a2"), "pro");
    assert_eq!(plan(&e, "a1"), "max_5x");
}

fn store_plan_credential(e: &common::Env, id: &str, plan: Option<&str>) {
    e.db.upsert_account(id, SubscriptionProvider::ClaudeCode, id, "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: format!("at-{id}").into(),
        plan_tier: plan.map(str::to_string),
        ..Default::default()
    };
    e.db.set_account_credential(&e.vault, id, &cred.to_secret(), None)
        .unwrap();
}

#[tokio::test]
async fn startup_backfill_fills_only_blank_plans_from_stored_credentials() {
    let cfg = pill_router_core::RouterConfig::parse(
        r#"
        [[accounts]]
        id = "blank"
        provider = "claude_code"
        [[accounts]]
        id = "known"
        provider = "claude_code"
        plan_tier = "max_20x"
        [[accounts]]
        id = "disabled"
        provider = "claude_code"
        enabled = false
        plan_tier = "  "
        [[accounts]]
        id = "no-cred"
        provider = "claude_code"
        [[accounts]]
        id = "no-plan"
        provider = "claude_code"
        [[accounts]]
        id = "corrupt"
        provider = "claude_code"
        "#,
    )
    .unwrap();
    let e = env_with(cfg);
    store_plan_credential(&e, "blank", Some("max"));
    store_plan_credential(&e, "known", Some("pro"));
    store_plan_credential(&e, "disabled", Some(" pro "));
    store_plan_credential(&e, "no-plan", Some("   "));
    e.db.upsert_account(
        "corrupt",
        SubscriptionProvider::ClaudeCode,
        "corrupt",
        "active",
    )
    .unwrap();
    e.db.set_account_credential(&e.vault, "corrupt", &"not json".into(), None)
        .unwrap();

    let rev = e.config.revision();
    let filled = pill_router_acp::backfill_plan_tiers_from_vault(&e.config, &e.db, &e.vault);
    assert_eq!(filled, 2);
    assert_eq!(e.config.revision(), rev + 1, "one config write");
    assert_eq!(plan(&e, "blank"), "max");
    assert_eq!(
        plan(&e, "known"),
        "max_20x",
        "a known plan is never replaced"
    );
    assert_eq!(
        plan(&e, "disabled"),
        "pro",
        "trimmed, and disabled accounts too"
    );
    assert_eq!(plan(&e, "no-cred"), "");
    assert_eq!(plan(&e, "no-plan"), "");
    assert_eq!(plan(&e, "corrupt"), "");

    // Nothing left to fill: no write at all.
    assert_eq!(
        pill_router_acp::backfill_plan_tiers_from_vault(&e.config, &e.db, &e.vault),
        0
    );
    assert_eq!(e.config.revision(), rev + 1);
}

#[tokio::test]
async fn a_later_poll_replaces_the_backfilled_plan() {
    let e = env_with(base_config("strict_priority"));
    store_plan_credential(&e, "a1", Some("max"));
    assert_eq!(
        pill_router_acp::backfill_plan_tiers_from_vault(&e.config, &e.db, &e.vault),
        1
    );
    assert_eq!(plan(&e, "a1"), "max");
    let (lp, poller) = plan_loop(&e);
    poller.set("a1", Some("max_5x"));
    lp.poll_now(None).await;
    assert_eq!(plan(&e, "a1"), "max_5x");
}

/// Usage answers, but no plan: Anthropic's profile fails and OpenAI's usage
/// carries no `plan_type`.
async fn planless_mock() -> String {
    let app = axum::Router::new()
        .route(
            "/api/oauth/usage",
            get(|| async {
                Json(json!({
                    "five_hour": {"utilization": 10, "resets_at": "2030-01-01T05:00:00Z"},
                    "seven_day": {"utilization": 20, "resets_at": "2030-01-07T00:00:00Z"}
                }))
            }),
        )
        .route(
            "/api/oauth/profile",
            get(|| async {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": "unavailable"})),
                )
            }),
        )
        .route(
            "/backend-api/wham/usage",
            get(|| async {
                Json(json!({"rate_limit": {
                    "primary_window": {"used_percent": 10, "limit_window_seconds": 18000, "reset_after_seconds": 100}
                }}))
            }),
        )
        .route(
            "/backend-api/wham/rate-limit-reset-credits",
            get(|| async { Json(json!({"credits": []})) }),
        );
    serve(app).await
}

fn store_cred_with_plan(e: &common::Env, id: &str, provider: SubscriptionProvider, plan: &str) {
    e.db.upsert_account(id, provider, id, "active").unwrap();
    let cred = OAuthCredential {
        access_token: format!("at-{id}").into(),
        plan_tier: Some(plan.into()),
        ..Default::default()
    };
    e.db.set_account_credential(&e.vault, id, &cred.to_secret(), None)
        .unwrap();
}

#[tokio::test]
async fn a_failed_plan_lookup_never_downgrades_a_configured_plan() {
    let base = planless_mock().await;
    let mut cfg = base_config("strict_priority");
    cfg.pollers.anthropic_base_url = base.clone();
    cfg.pollers.openai_base_url = base;
    cfg.accounts[0].plan_tier = "max_20x".into();
    let mut cx = account("cx1", SubscriptionProvider::Codex);
    cx.plan_tier = "pro".into();
    cfg.accounts.push(cx);
    cfg.accounts[1].plan_tier = "max_5x".into(); // a2: no credential, never polled for a plan
    let e = env_with(cfg);
    // The credentials only know the coarse plan ("max" for 5x and 20x alike).
    store_cred_with_plan(&e, "a1", SubscriptionProvider::ClaudeCode, "max");
    store_cred_with_plan(&e, "cx1", SubscriptionProvider::Codex, "plus");

    let claude = Arc::new(AnthropicPoller::new(
        OutboundClient::new(Duration::from_secs(10)),
        e.config.clone(),
    ));
    let openai = Arc::new(OpenAiPoller::new(
        OutboundClient::new(Duration::from_secs(10)),
        e.config.clone(),
    ));
    let a1 = e.config.current().account("a1").unwrap().clone();
    let cx1 = e.config.current().account("cx1").unwrap().clone();
    let coarse = |plan: &str| OAuthCredential {
        access_token: "t".into(),
        plan_tier: Some(plan.into()),
        ..Default::default()
    };
    let r = claude.poll(&a1, Some(&coarse("max"))).await.unwrap();
    assert!(!r.buckets.is_empty(), "usage still counts");
    assert!(r.plan_tier.is_none(), "{:?}", r.plan_tier);
    let r = openai.poll(&cx1, Some(&coarse("plus"))).await.unwrap();
    assert!(r.plan_tier.is_none(), "{:?}", r.plan_tier);

    // A full pass writes nothing and keeps both plans.
    let mut pollers = pill_router_acp::PollerRegistry::new();
    pollers.insert(SubscriptionProvider::ClaudeCode, claude.clone());
    pollers.insert(SubscriptionProvider::Codex, openai.clone());
    let lp = PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        pollers,
    );
    let rev = e.config.revision();
    lp.poll_now(None).await;
    assert_eq!(plan(&e, "a1"), "max_20x");
    assert_eq!(plan(&e, "cx1"), "pro");
    assert_eq!(plan(&e, "a2"), "max_5x");
    assert_eq!(e.config.revision(), rev, "no config write");

    // With nothing configured, the credential's plan is still the fallback.
    let mut blank = a1.clone();
    blank.plan_tier = "  ".into();
    let r = claude.poll(&blank, Some(&coarse("max"))).await.unwrap();
    assert_eq!(r.plan_tier.as_deref(), Some("max"));
    let mut blank = cx1.clone();
    blank.plan_tier.clear();
    let r = openai.poll(&blank, Some(&coarse("plus"))).await.unwrap();
    assert_eq!(r.plan_tier.as_deref(), Some("plus"));
}

/// A clean active Claude poll: `five_hour` (when given), `seven_day` and a
/// spent `scoped_weekly:fable` allowance.
fn claude_poll(five_hour: Option<f64>, seven_day: f64) -> pill_router_acp::PollResult {
    use pill_router_core::quota::{BucketKey, QuotaBucket};
    let reset = chrono::Utc::now() + chrono::Duration::days(3);
    let mut buckets = Vec::new();
    if let Some(p) = five_hour {
        buckets.push(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            p,
            Some(reset),
        ));
    }
    buckets.push(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        seven_day,
        Some(reset),
    ));
    buckets.push(QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "fable"),
        100.0,
        Some(reset),
    ));
    pill_router_acp::PollResult {
        buckets,
        ..Default::default()
    }
}

/// Install a week-long account-wide hard (quota) lock on `id` with `reason`;
/// returns when it was installed.
fn hard_lock(e: &common::Env, id: &str, reason: &str) -> chrono::DateTime<chrono::Utc> {
    use pill_router_core::routing::LockKind;
    let key = format!("acct:{id}");
    e.pool.observe_rejection(
        &key,
        LockKind::Hard,
        None,
        Some(e.pool.now() + chrono::Duration::days(6)),
        reason,
    );
    e.pool.locks().get(&key, e.pool.now()).unwrap().rejected_at
}

#[tokio::test]
async fn active_poll_after_a_stale_hard_lock_clears_it_and_keeps_scoped_exhaustion() {
    use pill_router_acp::pollers::apply_poll_result_at;
    let (e, _) = setup().await;
    let a = account("a1", SubscriptionProvider::ClaudeCode);
    let locked_at = hard_lock(&e, "a1", "unified rate limit rejected");
    let r = claude_poll(None, 66.0);
    let status = apply_poll_result_at(
        &e.pool,
        &e.db,
        &a,
        &r,
        Some(locked_at + chrono::Duration::seconds(1)),
    )
    .unwrap();
    assert_eq!(status, "active");
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
    let q = e.pool.quotas().get("a1").unwrap();
    let fable = q
        .bucket(&pill_router_core::quota::BucketKey::scoped(
            BucketKind::ScopedWeekly,
            "fable",
        ))
        .unwrap();
    assert_eq!(fable.used_pct, 100.0);
    let now = e.pool.now();
    assert!(!q.eligibility("claude-fable-5-2", now).eligible);
    for m in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"] {
        assert!(q.eligibility(m, now).eligible, "{m}");
    }
}

#[tokio::test]
async fn active_poll_sent_before_the_lock_never_clears_it() {
    use pill_router_acp::pollers::{apply_poll_result, apply_poll_result_at};
    let (e, _) = setup().await;
    let a = account("a1", SubscriptionProvider::ClaudeCode);
    let locked_at = hard_lock(&e, "a1", "unified rate limit rejected");
    let r = claude_poll(Some(10.0), 50.0);
    apply_poll_result_at(
        &e.pool,
        &e.db,
        &a,
        &r,
        Some(locked_at - chrono::Duration::seconds(1)),
    )
    .unwrap();
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_some());
    // Without a known send time, nothing is cleared either.
    apply_poll_result(&e.pool, &e.db, &a, &r).unwrap();
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_some());
}

#[tokio::test]
async fn nearly_full_or_ineligible_general_windows_keep_the_lock() {
    use pill_router_acp::pollers::apply_poll_result_at;
    use pill_router_core::quota::{BucketKey, QuotaBucket};
    let (e, _) = setup().await;
    let a = account("a1", SubscriptionProvider::ClaudeCode);
    let locked_at = hard_lock(&e, "a1", "unified rate limit rejected");
    let after = Some(locked_at + chrono::Duration::seconds(1));
    let mut ineligible = claude_poll(Some(10.0), 50.0);
    ineligible.buckets[1].eligible = false;
    let mut scoped_only = claude_poll(None, 50.0);
    scoped_only
        .buckets
        .retain(|b| b.key.kind == BucketKind::ScopedWeekly);
    let mut spend_cap_full = claude_poll(Some(10.0), 50.0);
    spend_cap_full.buckets.push(QuotaBucket::new(
        BucketKey::new(BucketKind::SpendCap),
        100.0,
        None,
    ));
    for (what, r) in [
        ("five_hour at 99%", claude_poll(Some(99.0), 50.0)),
        ("seven_day at 100%", claude_poll(None, 100.0)),
        ("seven_day at 98%", claude_poll(Some(10.0), 98.0)),
        ("an ineligible general window", ineligible),
        ("no general window", scoped_only),
        ("a full spend cap", spend_cap_full),
    ] {
        apply_poll_result_at(&e.pool, &e.db, &a, &r, after).unwrap();
        assert!(
            e.pool.locks().get("acct:a1", e.pool.now()).is_some(),
            "{what}"
        );
    }
    // A poll that reports a problem or needs validation clears nothing.
    for r in [
        pill_router_acp::PollResult {
            problem: Some("not healthy".into()),
            ..claude_poll(Some(10.0), 50.0)
        },
        pill_router_acp::PollResult {
            validation_required: true,
            ..claude_poll(Some(10.0), 50.0)
        },
    ] {
        apply_poll_result_at(&e.pool, &e.db, &a, &r, after).unwrap();
        assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_some());
    }
}

#[tokio::test]
async fn transient_and_no_project_locks_survive_a_healthy_poll() {
    use pill_router_acp::antigravity_project::LOCK_REASON_NO_PROJECT;
    use pill_router_acp::pollers::apply_poll_result_at;
    use pill_router_core::routing::LockKind;
    let (e, _) = setup().await;
    let a = account("a1", SubscriptionProvider::ClaudeCode);
    e.pool.observe_rejection(
        "acct:a1",
        LockKind::Transient,
        Some(chrono::Duration::seconds(60)),
        None,
        "overloaded",
    );
    assert_eq!(e.pool.locks().transient_streak("acct:a1"), 1);
    let later = Some(e.pool.now() + chrono::Duration::seconds(1));
    apply_poll_result_at(&e.pool, &e.db, &a, &claude_poll(None, 50.0), later).unwrap();
    let lock = e.pool.locks().get("acct:a1", e.pool.now()).unwrap();
    assert_eq!(lock.kind, LockKind::Transient);
    assert_eq!(e.pool.locks().transient_streak("acct:a1"), 1);

    let locked_at = hard_lock(&e, "a2", LOCK_REASON_NO_PROJECT);
    apply_poll_result_at(
        &e.pool,
        &e.db,
        &account("a2", SubscriptionProvider::ClaudeCode),
        &claude_poll(None, 50.0),
        Some(locked_at + chrono::Duration::seconds(1)),
    )
    .unwrap();
    let lock = e.pool.locks().get("acct:a2", e.pool.now()).unwrap();
    assert_eq!(lock.kind, LockKind::Hard);
    assert!(lock.reason.starts_with(LOCK_REASON_NO_PROJECT));
}

/// A clean active Antigravity poll: `family_five_hour` and `family_seven_day`
/// for the `gemini` and `claude_gpt` families at the given shares used.
fn antigravity_poll(gemini: f64, claude_gpt: f64) -> pill_router_acp::PollResult {
    use pill_router_core::quota::{BucketKey, QuotaBucket};
    let reset = chrono::Utc::now() + chrono::Duration::hours(4);
    let mut buckets = Vec::new();
    for (family, pct) in [("gemini", gemini), ("claude_gpt", claude_gpt)] {
        for kind in [BucketKind::FamilyFiveHour, BucketKind::FamilySevenDay] {
            buckets.push(QuotaBucket::new(
                BucketKey::scoped(kind, family),
                pct,
                Some(reset),
            ));
        }
    }
    pill_router_acp::PollResult {
        buckets,
        ..Default::default()
    }
}

#[test]
fn grant_quota_exhausted_lock_reasons_match_exactly() {
    use pill_router_acp::pollers::{
        LOCK_REASON_GRANT_QUOTA_EXHAUSTED, is_grant_quota_exhausted_lock,
    };
    assert_eq!(LOCK_REASON_GRANT_QUOTA_EXHAUSTED, "grant:quota_exhausted");
    assert!(is_grant_quota_exhausted_lock("grant:quota_exhausted"));
    assert!(is_grant_quota_exhausted_lock(
        "grant:quota_exhausted: Usage Limit Reached"
    ));
    for other in [
        "grant:quota_exhausted_soon",
        "grant:quota_exhaustedx: y",
        "grant:quota",
        "grant:rate_limited: quota_exhausted",
        "grant:needs_signin",
        "quota_exhausted",
        "harness quota exhausted",
        "",
    ] {
        assert!(!is_grant_quota_exhausted_lock(other), "{other}");
    }
}

#[tokio::test]
async fn grant_lifecycle_locks_survive_a_healthy_poll() {
    use pill_router_acp::antigravity_project::LOCK_REASON_NO_PROJECT;
    use pill_router_acp::pollers::{GRANT_QUOTA_SETTLE_SECS, apply_poll_result_at};
    use pill_router_core::routing::LockKind;
    // Well past the quota settle window: only the reason keeps these locks.
    let past_settle = chrono::Duration::seconds(GRANT_QUOTA_SETTLE_SECS * 10);
    for reason in [
        "grant:needs_signin",
        LOCK_REASON_NO_PROJECT,
        "grant:token_unavailable",
        "grant:unauthorized",
        "grant:unauthorized: bad token",
        "grant:rate_limited",
        "grant:rate_limited: quota_exhausted",
        "grant:quota_exhausted_soon",
        "grant:something_new",
    ] {
        for (provider, r) in [
            (
                SubscriptionProvider::ClaudeCode,
                claude_poll(Some(10.0), 50.0),
            ),
            (
                SubscriptionProvider::Antigravity,
                antigravity_poll(10.0, 0.0),
            ),
        ] {
            let (e, _) = setup().await;
            let a = account("a1", provider);
            let locked_at = hard_lock(&e, "a1", reason);
            apply_poll_result_at(&e.pool, &e.db, &a, &r, Some(locked_at + past_settle)).unwrap();
            let lock = e
                .pool
                .locks()
                .get("acct:a1", e.pool.now())
                .unwrap_or_else(|| panic!("{reason} ({provider:?}): the grant lock must stay"));
            assert_eq!(lock.kind, LockKind::Hard, "{reason}");
            assert_eq!(lock.reason, reason);
        }
    }
}

#[tokio::test]
async fn grant_quota_exhausted_lock_waits_out_the_settle_window_then_clears() {
    use pill_router_acp::pollers::{GRANT_QUOTA_SETTLE_SECS, apply_poll_result_at};
    let settle = chrono::Duration::seconds(GRANT_QUOTA_SETTLE_SECS);
    for reason in [
        "grant:quota_exhausted",
        "grant:quota_exhausted: Usage Limit Reached. Resets in 51m",
    ] {
        let (e, _) = setup().await;
        let a = account("ag1", SubscriptionProvider::Antigravity);
        let locked_at = hard_lock(&e, "ag1", reason);
        let r = antigravity_poll(20.0, 0.0);
        for early in [
            chrono::Duration::seconds(1),
            chrono::Duration::seconds(GRANT_QUOTA_SETTLE_SECS - 1),
            settle - chrono::Duration::milliseconds(1),
        ] {
            let status =
                apply_poll_result_at(&e.pool, &e.db, &a, &r, Some(locked_at + early)).unwrap();
            assert_eq!(status, "active");
            let lock = e
                .pool
                .locks()
                .get("acct:ag1", e.pool.now())
                .unwrap_or_else(|| panic!("{reason}: kept {early} after the lock"));
            assert_eq!(lock.reason, reason);
        }
        apply_poll_result_at(&e.pool, &e.db, &a, &r, Some(locked_at + settle)).unwrap();
        assert!(
            e.pool.locks().get("acct:ag1", e.pool.now()).is_none(),
            "{reason}: cleared once settled"
        );
    }
}

#[tokio::test]
async fn grant_quota_exhausted_lock_ignores_an_unstarted_weekly_only_gemini_window() {
    use pill_router_acp::pollers::{GRANT_QUOTA_SETTLE_SECS, apply_poll_result_at};
    use pill_router_core::quota::{BucketKey, QuotaBucket, plan_not_included_marker};
    let weekly = |used: f64, ahead: chrono::Duration, now: chrono::DateTime<chrono::Utc>| {
        QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
            used,
            Some(now + ahead),
        )
    };
    let week = chrono::Duration::days(7);
    for (what, floating) in [
        ("an unstarted weekly-only Gemini window", true),
        ("an unmetered Workspace plan", true),
        ("a started weekly-only Gemini window", false),
    ] {
        let (e, _) = setup().await;
        let a = account("ag1", SubscriptionProvider::Antigravity);
        let locked_at = hard_lock(&e, "ag1", "grant:quota_exhausted: Usage Limit Reached");
        let after = Some(locked_at + chrono::Duration::seconds(GRANT_QUOTA_SETTLE_SECS + 1));
        let now = e.pool.now();
        let buckets = match what {
            "an unstarted weekly-only Gemini window" => vec![weekly(0.0, week, now)],
            "an unmetered Workspace plan" => vec![plan_not_included_marker("claude_gpt")],
            _ => vec![weekly(0.0, chrono::Duration::days(3), now)],
        };
        let r = pill_router_acp::PollResult {
            buckets,
            ..Default::default()
        };
        apply_poll_result_at(&e.pool, &e.db, &a, &r, after).unwrap();
        let held = e.pool.locks().get("acct:ag1", e.pool.now()).is_some();
        assert_eq!(held, floating, "{what}");
    }
    // A Claude Code account's quota lock is untouched by this rule.
    let (e, _) = setup().await;
    let a = account("c1", SubscriptionProvider::ClaudeCode);
    let locked_at = hard_lock(&e, "c1", "grant:quota_exhausted");
    let after = Some(locked_at + chrono::Duration::seconds(GRANT_QUOTA_SETTLE_SECS + 1));
    apply_poll_result_at(&e.pool, &e.db, &a, &claude_poll(Some(10.0), 10.0), after).unwrap();
    assert!(e.pool.locks().get("acct:c1", e.pool.now()).is_none());
}

#[tokio::test]
async fn grant_quota_exhausted_lock_stays_while_any_family_window_is_out() {
    use pill_router_acp::pollers::{GRANT_QUOTA_SETTLE_SECS, apply_poll_result_at};
    use pill_router_core::quota::{BucketKey, QuotaBucket};
    let (e, _) = setup().await;
    let a = account("ag1", SubscriptionProvider::Antigravity);
    let locked_at = hard_lock(&e, "ag1", "grant:quota_exhausted");
    let after = Some(locked_at + chrono::Duration::seconds(GRANT_QUOTA_SETTLE_SECS + 1));
    let one_bucket = |kind: BucketKind, family: &str, pct: f64, eligible: bool| {
        let mut r = antigravity_poll(10.0, 0.0);
        let b = r
            .buckets
            .iter_mut()
            .find(|b| b.key == BucketKey::scoped(kind, family))
            .unwrap();
        b.used_pct = pct;
        b.eligible = eligible;
        r
    };
    let mut scoped_only = antigravity_poll(10.0, 0.0);
    scoped_only.buckets = vec![QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "gemini"),
        10.0,
        None,
    )];
    for (what, r) in [
        ("gemini at 100%", antigravity_poll(100.0, 0.0)),
        ("gemini at 98%", antigravity_poll(98.0, 0.0)),
        ("claude_gpt at 99%", antigravity_poll(10.0, 99.0)),
        (
            "gemini five-hour at 98%",
            one_bucket(BucketKind::FamilyFiveHour, "gemini", 98.0, true),
        ),
        (
            "claude_gpt seven-day at 100%",
            one_bucket(BucketKind::FamilySevenDay, "claude_gpt", 100.0, true),
        ),
        (
            "an ineligible gemini five-hour window",
            one_bucket(BucketKind::FamilyFiveHour, "gemini", 10.0, false),
        ),
        (
            "an ineligible claude_gpt seven-day window",
            one_bucket(BucketKind::FamilySevenDay, "claude_gpt", 0.0, false),
        ),
        (
            "no buckets",
            pill_router_acp::PollResult {
                buckets: Vec::new(),
                ..Default::default()
            },
        ),
        ("no headroom window", scoped_only),
        (
            "a problem",
            pill_router_acp::PollResult {
                problem: Some("not healthy".into()),
                ..antigravity_poll(10.0, 0.0)
            },
        ),
        (
            "validation required",
            pill_router_acp::PollResult {
                validation_required: true,
                ..antigravity_poll(10.0, 0.0)
            },
        ),
        (
            "needs sign-in",
            pill_router_acp::PollResult {
                needs_signin: true,
                ..antigravity_poll(10.0, 0.0)
            },
        ),
    ] {
        apply_poll_result_at(&e.pool, &e.db, &a, &r, after).unwrap();
        let lock = e
            .pool
            .locks()
            .get("acct:ag1", e.pool.now())
            .unwrap_or_else(|| panic!("{what}: the lock must stay"));
        assert_eq!(lock.reason, "grant:quota_exhausted", "{what}");
    }
    // Without a known send time, nothing is cleared either.
    pill_router_acp::pollers::apply_poll_result(&e.pool, &e.db, &a, &antigravity_poll(10.0, 0.0))
        .unwrap();
    assert!(e.pool.locks().get("acct:ag1", e.pool.now()).is_some());
    // A clean poll with every family window below 98% heals it.
    apply_poll_result_at(&e.pool, &e.db, &a, &antigravity_poll(97.9, 0.0), after).unwrap();
    assert!(e.pool.locks().get("acct:ag1", e.pool.now()).is_none());
}

#[tokio::test]
async fn antigravity_router_quota_lock_clears_on_family_headroom() {
    use pill_router_acp::pollers::apply_poll_result_at;
    let (e, _) = setup().await;
    let a = account("ag1", SubscriptionProvider::Antigravity);
    // A hard quota lock from the ACP router (not the grant broker) needs no
    // settle window, only a poll sent after it.
    let locked_at = hard_lock(&e, "ag1", "harness quota exhausted");
    let before = Some(locked_at - chrono::Duration::seconds(1));
    apply_poll_result_at(&e.pool, &e.db, &a, &antigravity_poll(10.0, 0.0), before).unwrap();
    assert!(e.pool.locks().get("acct:ag1", e.pool.now()).is_some());
    let after = Some(locked_at + chrono::Duration::seconds(1));
    apply_poll_result_at(&e.pool, &e.db, &a, &antigravity_poll(100.0, 0.0), after).unwrap();
    assert!(
        e.pool.locks().get("acct:ag1", e.pool.now()).is_some(),
        "a full family keeps it"
    );
    apply_poll_result_at(&e.pool, &e.db, &a, &antigravity_poll(40.0, 5.0), after).unwrap();
    assert!(e.pool.locks().get("acct:ag1", e.pool.now()).is_none());
}

/// A clean active Antigravity poll reporting `family_five_hour` and
/// `family_seven_day` for exactly the given families at the given shares used.
fn family_poll(families: &[(&str, f64)]) -> pill_router_acp::PollResult {
    use pill_router_core::quota::{BucketKey, QuotaBucket};
    let reset = chrono::Utc::now() + chrono::Duration::hours(4);
    let mut buckets = Vec::new();
    for (family, pct) in families {
        for kind in [BucketKind::FamilyFiveHour, BucketKind::FamilySevenDay] {
            buckets.push(QuotaBucket::new(
                BucketKey::scoped(kind, *family),
                *pct,
                Some(reset),
            ));
        }
    }
    pill_router_acp::PollResult {
        buckets,
        ..Default::default()
    }
}

#[tokio::test]
async fn antigravity_heal_needs_a_gemini_family_window() {
    use pill_router_acp::pollers::{GRANT_QUOTA_SETTLE_SECS, apply_poll_result_at};
    use pill_router_core::quota::{BucketKey, QuotaBucket};
    let past_settle = chrono::Duration::seconds(GRANT_QUOTA_SETTLE_SECS + 1);
    for reason in [
        "grant:quota_exhausted",
        "grant:quota_exhausted: Usage Limit Reached. Resets in 3d",
        "harness quota exhausted",
    ] {
        let (e, _) = setup().await;
        let a = account("ag1", SubscriptionProvider::Antigravity);
        let locked_at = hard_lock(&e, "ag1", reason);
        let after = Some(locked_at + past_settle);
        // The summary hid Gemini and the probe could not fill it in.
        let claude_gpt_only = family_poll(&[("claude_gpt", 20.0)]);
        // A scoped (not family) Gemini bucket is no Gemini headroom window.
        let mut scoped_gemini = family_poll(&[("claude_gpt", 20.0)]);
        scoped_gemini.buckets.push(QuotaBucket::new(
            BucketKey::scoped(BucketKind::ScopedWeekly, "gemini"),
            10.0,
            None,
        ));
        for (what, r) in [
            ("claude_gpt only", claude_gpt_only),
            ("claude_gpt and a scoped gemini bucket", scoped_gemini),
        ] {
            let status = apply_poll_result_at(&e.pool, &e.db, &a, &r, after).unwrap();
            assert_eq!(status, "active", "{reason}: {what}");
            let lock = e
                .pool
                .locks()
                .get("acct:ag1", e.pool.now())
                .unwrap_or_else(|| panic!("{reason}: {what} must keep the lock"));
            assert_eq!(lock.reason, reason, "{what}");
        }
        // The probe's flagship family is a Gemini family too.
        apply_poll_result_at(
            &e.pool,
            &e.db,
            &a,
            &family_poll(&[("gemini_argon", 30.0), ("claude_gpt", 20.0)]),
            after,
        )
        .unwrap();
        assert!(
            e.pool.locks().get("acct:ag1", e.pool.now()).is_none(),
            "{reason}: a clean gemini_argon poll heals"
        );
    }
    // Other providers need no Gemini window: a Claude account heals on its
    // general windows alone.
    let (e, _) = setup().await;
    let locked_at = hard_lock(&e, "a1", "grant:quota_exhausted");
    apply_poll_result_at(
        &e.pool,
        &e.db,
        &account("a1", SubscriptionProvider::ClaudeCode),
        &claude_poll(Some(10.0), 50.0),
        Some(locked_at + past_settle),
    )
    .unwrap();
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
}

#[tokio::test]
async fn a_second_quota_rejection_restarts_the_settle_window() {
    use pill_router_acp::pollers::{GRANT_QUOTA_SETTLE_SECS, apply_poll_result_at};
    use pill_router_core::routing::LockKind;
    let (e, _) = setup().await;
    let a = account("ag1", SubscriptionProvider::Antigravity);
    let locked_at = hard_lock(&e, "ag1", "grant:quota_exhausted");
    let until = e.pool.locks().get("acct:ag1", e.pool.now()).unwrap().until;
    // A second rejection 50s later merges into the lock and moves its
    // `rejected_at` forward.
    let again = locked_at + chrono::Duration::seconds(50);
    e.pool.locks().observe_rejection(
        "acct:ag1",
        LockKind::Hard,
        again,
        until,
        "grant:quota_exhausted",
    );
    let lock = e.pool.locks().get("acct:ag1", e.pool.now()).unwrap();
    assert_eq!(lock.rejected_at, again);
    let r = antigravity_poll(20.0, 0.0);
    let settle = chrono::Duration::seconds(GRANT_QUOTA_SETTLE_SECS);
    // Settled for the first rejection, not for the second.
    apply_poll_result_at(&e.pool, &e.db, &a, &r, Some(locked_at + settle)).unwrap();
    assert!(
        e.pool.locks().get("acct:ag1", e.pool.now()).is_some(),
        "the second rejection restarts the wait"
    );
    apply_poll_result_at(
        &e.pool,
        &e.db,
        &a,
        &r,
        Some(again + settle - chrono::Duration::milliseconds(1)),
    )
    .unwrap();
    assert!(e.pool.locks().get("acct:ag1", e.pool.now()).is_some());
    apply_poll_result_at(
        &e.pool,
        &e.db,
        &a,
        &r,
        Some(locked_at + chrono::Duration::seconds(110)),
    )
    .unwrap();
    assert!(e.pool.locks().get("acct:ag1", e.pool.now()).is_none());
}

/// A clean active poll of a Workspace Team seat: `gemini` at the given shares
/// used of its 5h window and its week, both running, and the marker of the
/// third-party family the plan excludes.
fn team_poll(five_hour: f64, seven_day: f64) -> pill_router_acp::PollResult {
    use pill_router_core::quota::{BucketKey, QuotaBucket, plan_not_included_marker};
    let now = chrono::Utc::now();
    pill_router_acp::PollResult {
        buckets: vec![
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
                five_hour,
                Some(now + chrono::Duration::hours(4)),
            ),
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
                seven_day,
                Some(now + chrono::Duration::days(3)),
            ),
            plan_not_included_marker("claude_gpt"),
        ],
        ..Default::default()
    }
}

#[tokio::test]
async fn a_poll_replaces_a_reset_the_router_guessed() {
    use pill_router_acp::pollers::apply_poll_result;
    let (e, _) = setup().await;
    let a = account("ag1", SubscriptionProvider::Antigravity);
    let mut idle = team_poll(0.0, 40.0);
    idle.buckets[0].resets_at = None;
    apply_poll_result(&e.pool, &e.db, &a, &idle).unwrap();
    let five = || e.pool.quotas().get("ag1").unwrap().buckets[0].clone();
    let now = e.pool.now();
    let guess = now + chrono::Duration::hours(1);
    e.pool
        .quotas()
        .mark_model_exhausted("ag1", "gemini-3-flash", now, None, Some(guess));
    assert_eq!(
        (five().resets_at, five().reset_guessed),
        (Some(guess), true)
    );
    // Never stored: the database keeps what the poll read.
    assert_eq!(e.db.load_buckets("ag1").unwrap()[0].resets_at, None);

    let read = team_poll(20.0, 40.0);
    apply_poll_result(&e.pool, &e.db, &a, &read).unwrap();
    let mut expected = read.buckets[0].clone();
    assert!(five().requested_at.is_some_and(|t| t >= now));
    expected.requested_at = five().requested_at;
    assert_eq!(five(), expected);
    assert!(!five().reset_guessed);
}

/// Polls dated later than now, from before the clock was set back, keep no
/// new one out: live or stored.
#[tokio::test]
async fn polls_still_apply_after_the_clock_was_set_back() {
    use pill_router_acp::pollers::apply_poll_result_at;
    let (e, _) = setup().await;
    let a = account("ag1", SubscriptionProvider::Antigravity);
    let t0 = chrono::Utc::now();
    let clock = pill_router_core::ManualClock::new(t0);
    let pool = pill_router_core::routing::ModelPoolRouter::new(Arc::new(clock.clone()));
    let used = |week, at| {
        apply_poll_result_at(&pool, &e.db, &a, &team_poll(0.0, week), Some(at)).unwrap();
        let live = pool.quotas().get("ag1").unwrap().buckets;
        [live, e.db.load_buckets("ag1").unwrap()].map(|buckets| {
            let week = |b: &&pill_router_core::quota::QuotaBucket| {
                b.key.kind == BucketKind::FamilySevenDay && b.used_pct < 100.0
            };
            buckets.iter().find(week).unwrap().used_pct
        })
    };
    assert_eq!(used(90.0, t0), [90.0, 90.0]);
    let back = t0 - chrono::Duration::minutes(10);
    clock.set(back);
    assert_eq!(used(25.0, back), [25.0, 25.0]);
}

/// The wait a plan exclusion puts on a heal: 5 hours, spelled out here so a
/// change to the constant is noticed.
const TEAM_WAIT: chrono::Duration = chrono::Duration::hours(5);
const MS: chrono::Duration = chrono::Duration::milliseconds(1);

/// Every account-wide quota lock a healthy poll may lift.
const QUOTA_LOCK_REASONS: [&str; 3] = [
    "grant:quota_exhausted",
    "grant:quota_exhausted: Usage Limit Reached. Resets in 7d",
    "harness quota exhausted",
];

#[tokio::test]
async fn a_team_seat_quota_lock_clears_five_hours_after_its_rejection() {
    use pill_router_acp::pollers::apply_poll_result_at;
    for reason in QUOTA_LOCK_REASONS {
        let (e, _) = setup().await;
        let a = account("ag1", SubscriptionProvider::Antigravity);
        let locked_at = hard_lock(&e, "ag1", reason);
        let r = team_poll(20.0, 40.0);
        for early in [
            chrono::Duration::seconds(61),
            chrono::Duration::hours(1),
            TEAM_WAIT - MS,
        ] {
            apply_poll_result_at(&e.pool, &e.db, &a, &r, Some(locked_at + early)).unwrap();
            assert!(
                e.pool.locks().get("acct:ag1", e.pool.now()).is_some(),
                "{reason}: kept {early} after the lock"
            );
        }
        apply_poll_result_at(&e.pool, &e.db, &a, &r, Some(locked_at + TEAM_WAIT)).unwrap();
        assert!(
            e.pool.locks().get("acct:ag1", e.pool.now()).is_none(),
            "{reason}: cleared after 5h"
        );
    }
}

/// Windows as Google reports them for idle Team seats: an untouched 5h
/// window has no reset, and neither has an untouched week.
#[tokio::test]
async fn a_team_seat_with_idle_windows_clears_after_five_hours() {
    use pill_router_acp::pollers::apply_poll_result_at;
    let week_reset = chrono::Utc::now() + chrono::Duration::days(3);
    for (what, week_used, week_resets_at) in [
        ("an untouched week without a reset", 0.0, None),
        ("a barely started week", 0.0084, Some(week_reset)),
        ("a started week with a fixed reset", 25.0, Some(week_reset)),
    ] {
        for reason in QUOTA_LOCK_REASONS {
            let (e, _) = setup().await;
            let a = account("ag1", SubscriptionProvider::Antigravity);
            let locked_at = hard_lock(&e, "ag1", reason);
            let mut r = team_poll(0.0, week_used);
            r.buckets[0].resets_at = None;
            r.buckets[1].resets_at = week_resets_at;
            apply_poll_result_at(&e.pool, &e.db, &a, &r, Some(locked_at + TEAM_WAIT - MS)).unwrap();
            assert!(
                e.pool.locks().get("acct:ag1", e.pool.now()).is_some(),
                "{reason}: {what}: kept until 5h"
            );
            apply_poll_result_at(&e.pool, &e.db, &a, &r, Some(locked_at + TEAM_WAIT)).unwrap();
            assert!(
                e.pool.locks().get("acct:ag1", e.pool.now()).is_none(),
                "{reason}: {what}: cleared after 5h"
            );
        }
    }
}

#[tokio::test]
async fn a_second_rejection_restarts_a_team_seats_five_hours() {
    use pill_router_acp::pollers::apply_poll_result_at;
    use pill_router_core::routing::LockKind;
    let (e, _) = setup().await;
    let a = account("ag1", SubscriptionProvider::Antigravity);
    let locked_at = hard_lock(&e, "ag1", "grant:quota_exhausted");
    let until = e.pool.locks().get("acct:ag1", e.pool.now()).unwrap().until;
    let again = locked_at + chrono::Duration::hours(2);
    e.pool.locks().observe_rejection(
        "acct:ag1",
        LockKind::Hard,
        again,
        until,
        "grant:quota_exhausted",
    );
    let r = team_poll(20.0, 40.0);
    for early in [locked_at + TEAM_WAIT, again + TEAM_WAIT - MS] {
        apply_poll_result_at(&e.pool, &e.db, &a, &r, Some(early)).unwrap();
        assert!(e.pool.locks().get("acct:ag1", e.pool.now()).is_some());
    }
    apply_poll_result_at(&e.pool, &e.db, &a, &r, Some(again + TEAM_WAIT)).unwrap();
    assert!(e.pool.locks().get("acct:ag1", e.pool.now()).is_none());
}

#[tokio::test]
async fn a_team_seat_without_fresh_gemini_headroom_keeps_its_quota_lock() {
    use pill_router_acp::pollers::apply_poll_result_at;
    use pill_router_core::quota::{BucketKey, QuotaBucket, plan_not_included_marker};
    let gemini_five = "family_five_hour:gemini".to_string();
    let gemini_week = "family_seven_day:gemini".to_string();
    let marker = "family_seven_day:claude_gpt".to_string();
    let carrying = |keys: &[&String]| pill_router_acp::PollResult {
        carried: keys.iter().map(|k| k.to_string()).collect(),
        ..team_poll(20.0, 40.0)
    };
    let with_buckets = |buckets| pill_router_acp::PollResult {
        buckets,
        ..Default::default()
    };
    let unstarted_week = QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
        0.0,
        Some(chrono::Utc::now() + chrono::Duration::days(7)),
    );
    let mut week_without_reset = unstarted_week.clone();
    week_without_reset.resets_at = None;
    // An ineligible third-party window that is no plan exclusion, alone and
    // next to a marker of another key.
    let mut blocked = QuotaBucket::new(
        BucketKey::scoped(BucketKind::FamilySevenDay, "claude_gpt"),
        10.0,
        None,
    );
    blocked.eligible = false;
    blocked.ineligible_reason = Some("VALIDATION_REQUIRED".into());
    let mut blocked_no_marker = team_poll(20.0, 40.0);
    blocked_no_marker.buckets[2] = blocked.clone();
    let mut blocked_and_marker = team_poll(20.0, 40.0);
    blocked.key = BucketKey::scoped(BucketKind::FamilyFiveHour, "claude_gpt");
    blocked_and_marker.buckets.push(blocked);
    let kept = [
        ("a spent 5h window", team_poll(100.0, 40.0)),
        ("a 5h window at 98%", team_poll(98.0, 40.0)),
        ("a spent week", team_poll(20.0, 100.0)),
        (
            "the marker alone",
            with_buckets(vec![plan_not_included_marker("claude_gpt")]),
        ),
        (
            "an unstarted weekly-only Gemini window",
            with_buckets(vec![unstarted_week, plan_not_included_marker("claude_gpt")]),
        ),
        (
            "an untouched weekly-only Gemini window without a reset",
            with_buckets(vec![
                week_without_reset,
                plan_not_included_marker("claude_gpt"),
            ]),
        ),
        (
            "carried Gemini windows",
            carrying(&[&gemini_five, &gemini_week, &marker]),
        ),
        ("a carried 5h window", carrying(&[&gemini_five])),
        ("a carried week", carrying(&[&gemini_week])),
        ("a blocked claude_gpt window", blocked_no_marker),
        (
            "a blocked claude_gpt window and a marker",
            blocked_and_marker,
        ),
    ];
    for reason in QUOTA_LOCK_REASONS {
        let (e, _) = setup().await;
        let a = account("ag1", SubscriptionProvider::Antigravity);
        let after = Some(hard_lock(&e, "ag1", reason) + TEAM_WAIT * 2);
        for (what, r) in &kept {
            apply_poll_result_at(&e.pool, &e.db, &a, r, after).unwrap();
            assert!(
                e.pool.locks().get("acct:ag1", e.pool.now()).is_some(),
                "{reason}: {what} must keep the lock"
            );
        }
        // The same windows read by this poll clear it; a carried marker is
        // no obstacle.
        apply_poll_result_at(&e.pool, &e.db, &a, &carrying(&[&marker]), after).unwrap();
        assert!(
            e.pool.locks().get("acct:ag1", e.pool.now()).is_none(),
            "{reason}: fresh windows clear it"
        );
    }
}

#[tokio::test]
async fn a_poll_without_a_plan_exclusion_keeps_the_short_settle_window() {
    use pill_router_acp::pollers::apply_poll_result_at;
    for (reason, settle) in [
        ("grant:quota_exhausted", 60),
        ("harness quota exhausted", 0),
    ] {
        let settle = chrono::Duration::seconds(settle);
        let (e, _) = setup().await;
        let a = account("ag1", SubscriptionProvider::Antigravity);
        let locked_at = hard_lock(&e, "ag1", reason);
        // Without a marker, windows kept from an earlier poll count as ever.
        let mut r = antigravity_poll(20.0, 5.0);
        r.carried = r.buckets.iter().map(|b| b.key.to_string()).collect();
        apply_poll_result_at(&e.pool, &e.db, &a, &r, Some(locked_at + settle - MS)).unwrap();
        assert!(
            e.pool.locks().get("acct:ag1", e.pool.now()).is_some(),
            "{reason}"
        );
        apply_poll_result_at(&e.pool, &e.db, &a, &r, Some(locked_at + settle)).unwrap();
        assert!(
            e.pool.locks().get("acct:ag1", e.pool.now()).is_none(),
            "{reason}"
        );
    }
}

/// A lock put back from the lease ledger after a restart keeps the time of
/// its rejection, so the restart neither shortens nor restarts the wait.
#[tokio::test]
async fn a_team_seat_lock_restored_after_a_restart_heals_on_the_same_schedule() {
    use pill_router_acp::pollers::apply_poll_result_at;
    use pill_router_core::ManualClock;
    use pill_router_core::routing::{LockKind, ModelPoolRouter, QuotaLock};
    use pill_router_core::usage_study::LedgerLockRecorder;
    let (e, _) = setup().await;
    let a = account("ag1", SubscriptionProvider::Antigravity);
    let rejected_at = chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp(), 0).unwrap();
    let clock = ManualClock::new(rejected_at);
    let shared: pill_router_core::SharedClock = Arc::new(clock.clone());
    let before = ModelPoolRouter::new(shared.clone());
    before
        .locks()
        .add_observer(Arc::new(LedgerLockRecorder::new(
            e.db.clone(),
            shared.clone(),
        )));
    before.locks().observe_rejection(
        "acct:ag1",
        LockKind::Hard,
        rejected_at,
        rejected_at + chrono::Duration::days(7),
        "grant:quota_exhausted",
    );
    drop(before);

    clock.advance(chrono::Duration::hours(3));
    let pool = ModelPoolRouter::new(shared.clone());
    for l in e.db.running_hard_locks(pool.now()).unwrap() {
        let lock = QuotaLock {
            kind: LockKind::Hard,
            rejected_at: l.rejected_at,
            until: l.until,
            reason: l.reason,
        };
        let target = format!("acct:{}", l.account_id);
        assert!(pool.locks().restore(&target, lock, pool.now()));
    }
    let held = || pool.locks().get("acct:ag1", pool.now());
    assert_eq!(held().expect("restored").rejected_at, rejected_at);
    clock.advance(chrono::Duration::hours(2) - MS);
    let r = team_poll(20.0, 40.0);
    apply_poll_result_at(&pool, &e.db, &a, &r, Some(pool.now())).unwrap();
    assert!(held().is_some());
    clock.advance(MS);
    apply_poll_result_at(&pool, &e.db, &a, &r, Some(pool.now())).unwrap();
    assert!(held().is_none());
}

#[tokio::test]
async fn poller_loop_clears_a_stale_quota_lock_once_the_poll_shows_headroom() {
    let (e, _) = setup().await;
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "good");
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
    hard_lock(&e, "a1", "unified rate limit rejected");
    // The mock reports five_hour 30%, seven_day 50%.
    let h = lp
        .check_account(&account("a1", SubscriptionProvider::ClaudeCode))
        .await;
    assert_eq!(h.status, "active");
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
}

/// Reports a scripted model list per account (none for the others).
#[derive(Default)]
struct ModelsPoller(Mutex<std::collections::HashMap<String, Vec<String>>>);

#[async_trait]
impl QuotaPoller for ModelsPoller {
    fn provider(&self) -> SubscriptionProvider {
        SubscriptionProvider::ClaudeCode
    }
    async fn poll(
        &self,
        account: &AccountConfig,
        _credential: Option<&OAuthCredential>,
    ) -> Result<pill_router_acp::PollResult, pill_router_acp::PollError> {
        let models = self.0.lock().get(&account.id).map(|ids| {
            ids.iter()
                .map(|id| pill_router_core::catalog::DiscoveredEntry::new(id.as_str()))
                .collect()
        });
        Ok(pill_router_acp::PollResult {
            models,
            ..Default::default()
        })
    }
}

/// A quota poll that lists models lifts the polled account's learned
/// exclusions of exactly those models; unlisted models, other accounts and
/// other locks keep theirs.
#[tokio::test]
async fn a_poll_listing_a_model_lifts_that_accounts_exclusion_of_it() {
    use pill_router_core::routing::{
        HARNESS_MODEL_REJECTED, HarnessRejection, LockKind, account_model_key,
    };
    let e = env_with(base_config("strict_priority"));
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "t1");
    e.store_credential("a2", SubscriptionProvider::ClaudeCode, "t2");
    let poller = Arc::new(ModelsPoller::default());
    poller.0.lock().insert(
        "a1".into(),
        vec!["claude-opus-5-5".into(), "claude-haiku-9".into()],
    );
    let mut pollers = pill_router_acp::PollerRegistry::new();
    pollers.insert(SubscriptionProvider::ClaudeCode, poller.clone());
    let lp = PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        pollers,
    );
    let (for_, excluded) = HarnessRejection::Excluded.lock();
    let lock = |key: &str, reason: &str| {
        e.pool
            .observe_rejection(key, LockKind::Hard, Some(for_), None, reason)
    };
    let lifted = account_model_key("a1", "claude-opus-5-5");
    let kept = [
        account_model_key("a1", "claude-unlisted"),
        // a2's poll lists nothing.
        account_model_key("a2", "claude-opus-5-5"),
    ];
    let short = account_model_key("a1", "claude-haiku-9");
    lock(&lifted, excluded);
    for k in &kept {
        lock(k, excluded);
    }
    lock(&short, HARNESS_MODEL_REJECTED);

    lp.poll_now(None).await;
    let held = |key: &str| e.pool.locks().get(key, e.pool.now()).is_some();
    assert!(!held(&lifted), "the poll did not lift the exclusion");
    for k in kept.iter().chain([&short]) {
        assert!(held(k), "{k}: lifted");
    }
}

/// The account may go between the check's own look and the poll's.
#[tokio::test]
async fn a_health_check_beside_a_removal_answers() {
    let (e, _) = setup().await;
    let mut a = account("cx-off", SubscriptionProvider::Codex);
    a.enabled = false;
    let lp = pill_router_acp::PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        Default::default(),
    );
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flips = std::thread::spawn({
        let (config, done) = (e.config.clone(), done.clone());
        move || {
            while !done.load(Ordering::SeqCst) {
                let flip = config.update(|c| {
                    let n = c.accounts.len();
                    c.accounts.retain(|x| x.id != a.id);
                    if c.accounts.len() == n {
                        c.accounts.push(a.clone());
                    }
                    Ok(())
                });
                flip.unwrap();
            }
        }
    });
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut answers = [0, 0];
    while std::time::Instant::now() < until || answers.contains(&0) {
        match lp.account_health_check("cx-off").await {
            Ok(h) => {
                assert_eq!(h.status, "disabled");
                answers[0] += 1;
            }
            Err(e) => {
                assert!(e.to_string().contains("unknown account `cx-off`"), "{e}");
                answers[1] += 1;
            }
        }
    }
    done.store(true, Ordering::SeqCst);
    flips.join().unwrap();
}
