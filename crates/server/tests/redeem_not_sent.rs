//! A redemption that fails before it is sent keeps its request id when an
//! earlier try under it may have been applied, unless the provider, or what
//! is stored here, gave a clear no. A first try just ends as rejected.

mod common;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use chrono::{Duration, Utc};
use common::*;
use parking_lot::Mutex;
use pill_router_acp::pollers::{AnthropicRedeemer, OpenAiRedeemer};
use pill_router_acp::{OAuthRefresher, SigninSettingsSource};
use pill_router_core::config::{AccountConfig, SigninProviderConfig};
use pill_router_core::grants::{
    BankedGrant, GrantClears, GrantRedeemer, GrantScope, NOT_SENT_PREFIX,
};
use pill_router_core::netguard::OutboundClient;
use pill_router_core::storage::RedemptionStatus;
use pill_router_core::{OAuthCredential, SubscriptionProvider};
use pill_router_planner::{LastTry, RedemptionExecutor};
use serde_json::{Value, json};
use std::sync::Arc;

/// What each endpoint answers now, and the id of each redemption sent.
struct Upstream {
    token: Mutex<(u16, Value)>,
    profile: Mutex<(u16, Value)>,
    redeem: Mutex<(u16, Value)>,
    redeems: Mutex<Vec<String>>,
}

type Up = State<Arc<Upstream>>;

fn answer(m: &Mutex<(u16, Value)>) -> (StatusCode, Json<Value>) {
    let (status, body) = m.lock().clone();
    (StatusCode::from_u16(status).unwrap(), Json(body))
}

async fn redeem(State(up): Up, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    let id = body.get("request_id").or(body.get("redeem_request_id"));
    let id = id.and_then(Value::as_str).unwrap();
    up.redeems.lock().push(id.into());
    answer(&up.redeem)
}

async fn upstream() -> (String, Arc<Upstream>) {
    let up = Arc::new(Upstream {
        token: Mutex::new((200, json!({"access_token": "at-new", "expires_in": 3600}))),
        profile: Mutex::new((200, json!({"organization": {"uuid": "org-1"}}))),
        redeem: Mutex::new((503, json!({}))),
        redeems: Mutex::default(),
    });
    let app = axum::Router::new()
        .route(
            "/oauth/token",
            post(|State(up): Up| async move { answer(&up.token) }),
        )
        .route(
            "/api/oauth/profile",
            get(|State(up): Up| async move { answer(&up.profile) }),
        )
        .route("/api/organizations/{org}/reset_rate_limits", post(redeem))
        .route(
            "/backend-api/wham/rate-limit-reset-credits/consume",
            post(redeem),
        )
        .with_state(up.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), up)
}

const PROVIDERS: [SubscriptionProvider; 2] = [
    SubscriptionProvider::ClaudeCode,
    SubscriptionProvider::Codex,
];

struct Case {
    h: Harness,
    up: Arc<Upstream>,
    base: String,
    executor: RedemptionExecutor,
    account: AccountConfig,
    grant: BankedGrant,
}

impl Case {
    async fn new(provider: SubscriptionProvider) -> Self {
        let h = harness().await;
        let (base, up) = upstream().await;
        let account = AccountConfig {
            id: "acct".into(),
            provider,
            label: String::new(),
            enabled: true,
            http_oauth_enabled: false,
            plan_tier: String::new(),
            priority: 0,
            weight: 1,
        };
        let s = &h.services;
        s.db.upsert_account("acct", provider, "", "active").unwrap();
        let http = OutboundClient::new(std::time::Duration::from_secs(5));
        let (config, db, vault) = (s.config.clone(), s.db.clone(), s.vault.clone());
        let refresher = Arc::new(OAuthRefresher::new(
            config.clone(),
            db.clone(),
            vault.clone(),
            s.config.current().server.data_dir.clone(),
            http.clone(),
            SigninSettingsSource::ConfigOnly,
        ));
        let redeemer: Arc<dyn GrantRedeemer> = match provider {
            SubscriptionProvider::ClaudeCode => {
                Arc::new(AnthropicRedeemer::new(http, config, db, vault).with_refresher(refresher))
            }
            _ => Arc::new(OpenAiRedeemer::new(http, config, db, vault).with_refresher(refresher)),
        };
        let executor = RedemptionExecutor::new(s.db.clone()).with_redeemer(provider, redeemer);
        let grant = BankedGrant {
            id: "acct:g1".into(),
            account_id: "acct".into(),
            provider,
            label: String::new(),
            scope: GrantScope::AllModels,
            clears: vec![GrantClears::SevenDay],
            gives_back_weekly: false,
            restarts_week: false,
            requires_limit: false,
            starts_at: None,
            expires_at: None,
            cooldown_until: None,
            usable_now: true,
            paused: false,
            unavailable_reason: None,
            resets_left: 1,
        };
        let c = Self {
            h,
            up,
            base,
            executor,
            account,
            grant,
        };
        c.credential(false);
        c.token_url(&format!("{}/oauth/token", c.base));
        c.base_url(&c.base);
        c
    }

    fn credential(&self, expired: bool) {
        let left = if expired { -60 } else { 7200 };
        let cred = OAuthCredential {
            access_token: "at-old".into(),
            refresh_token: Some("rt".into()),
            expires_at: Some(Utc::now() + Duration::seconds(left)),
            account_ref: Some("ws-1".into()),
            ..Default::default()
        };
        let s = &self.h.services;
        s.db.set_account_credential(&s.vault, "acct", &cred.to_secret(), cred.expires_at)
            .unwrap();
    }

    /// Set as a stored config has it: bad values too.
    fn edit(&self, f: impl FnOnce(&mut pill_router_core::RouterConfig)) {
        let mut cfg = (*self.h.services.config.current()).clone();
        f(&mut cfg);
        self.h.services.config.replace(cfg).unwrap();
    }

    fn token_url(&self, url: &str) {
        let set = Some(SigninProviderConfig {
            token_url: Some(url.into()),
            ..Default::default()
        });
        self.edit(|c| {
            c.signin.claude_code = set.clone();
            c.signin.codex = set;
        });
    }

    fn base_url(&self, url: &str) {
        self.edit(|c| {
            c.pollers.anthropic_base_url = url.into();
            c.pollers.openai_base_url = url.into();
        });
    }

    async fn redeem(&self) -> (String, RedemptionStatus) {
        let r = self
            .executor
            .redeem(&self.account, &self.grant, "manual")
            .await
            .unwrap();
        (r.request_id, r.status)
    }

    fn redeems(&self) -> usize {
        self.up.redeems.lock().len()
    }
}

const REFUSED: &str = "http://192.168.1.10/oauth/token";

#[tokio::test]
async fn a_failed_token_refresh_keeps_the_request_id() {
    for provider in PROVIDERS {
        let c = Case::new(provider).await;
        // Sent, with no clear answer.
        let (id, status) = c.redeem().await;
        assert_eq!((status, c.redeems()), (RedemptionStatus::Ambiguous, 1));

        let token = format!("{}/oauth/token", c.base);
        let good = c.up.token.lock().clone();
        c.credential(true);
        for (url, reply) in [
            (REFUSED, good.clone()),
            ("http://127.0.0.1:9/token", good.clone()),
            (&token, (503, json!({}))),
            (&token, (200, json!("no token"))),
        ] {
            c.token_url(url);
            *c.up.token.lock() = reply;
            let got = c.redeem().await;
            assert_eq!(
                got,
                (id.clone(), RedemptionStatus::Ambiguous),
                "{provider} {url}"
            );
        }
        assert_eq!(c.redeems(), 1, "{provider}: nothing more was sent");

        // It works again: the same id goes out.
        *c.up.token.lock() = good;
        let ok = json!({"result": "already_used", "code": "already_redeemed"});
        *c.up.redeem.lock() = (200, ok);
        assert_eq!(c.redeem().await, (id, RedemptionStatus::Redeemed));
        let sent = c.up.redeems.lock().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], sent[1], "{provider}: the provider knows it");
    }
}

#[tokio::test]
async fn a_first_try_that_is_not_sent_is_rejected() {
    for provider in PROVIDERS {
        let c = Case::new(provider).await;
        c.credential(true);
        c.token_url(REFUSED);
        let (first, status) = c.redeem().await;
        assert_eq!(status, RedemptionStatus::Rejected, "{provider}");
        let (second, status) = c.redeem().await;
        assert_eq!(status, RedemptionStatus::Rejected, "{provider}");
        assert_ne!(first, second);
        assert_eq!(c.redeems(), 0);
    }
}

/// The recent resets as the portal and MCP get them, newest first.
async fn recent(c: &Case) -> Vec<Value> {
    let r = send(&c.h.app, common::get("/api/resets", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let args = json!({"name": "resets_plan", "arguments": {}});
    let m = mcp(&c.h.app, "tools/call", args, None).await;
    let rows = &r.body["recent_redemptions"];
    let tool = &m.body["result"]["structuredContent"];
    assert_eq!(&tool["recent_redemptions"], rows);
    rows.as_array().unwrap().clone()
}

/// The resets API says what the last try did beside the stored row, which
/// stays as it is.
#[tokio::test]
async fn the_api_tells_an_unsent_try_from_a_refused_one() {
    for provider in PROVIDERS {
        let mut c = Case::new(provider).await;
        // Never sent.
        c.credential(true);
        c.token_url(REFUSED);
        c.redeem().await;
        // Turned down.
        c.credential(false);
        c.grant.id = "acct:g2".into();
        *c.up.redeem.lock() = (400, json!({}));
        c.redeem().await;
        // No clear answer, then not sent.
        c.grant.id = "acct:g3".into();
        *c.up.redeem.lock() = (503, json!({}));
        c.redeem().await;
        let before = recent(&c).await.remove(0);
        assert_eq!(before["not_sent"], false);
        assert_eq!(before["earlier_try_at"], Value::Null);
        c.credential(true);
        c.redeem().await;

        let rows = recent(&c).await;
        let ids: Vec<_> = rows.iter().map(|r| r["grant_id"].clone()).collect();
        assert_eq!(ids, ["acct:g3", "acct:g2", "acct:g1"]);
        let stored = c.h.services.db.list_redemptions(10).unwrap();
        for (row, stored) in rows.iter().zip(&stored) {
            let stored = serde_json::to_value(stored).unwrap();
            for (key, value) in stored.as_object().unwrap() {
                assert_eq!(&row[key], value, "{key}");
            }
        }
        assert_eq!(rows[0]["status"], "ambiguous");
        assert_eq!(rows[0]["not_sent"], true);
        let at = |v: &Value| chrono::DateTime::parse_from_rfc3339(v.as_str().unwrap()).unwrap();
        assert_eq!(at(&rows[0]["earlier_try_at"]), at(&before["updated_at"]));
        for (row, not_sent) in [(&rows[1], false), (&rows[2], true)] {
            assert_eq!(row["status"], "rejected");
            assert_eq!(row["not_sent"], not_sent, "{row}");
            assert_eq!(row["earlier_try_at"], Value::Null);
        }
    }
}

/// The answer to a reset by hand has the same two fields.
#[tokio::test]
async fn a_reset_by_hand_says_that_it_was_not_sent() {
    let c = Case::new(SubscriptionProvider::ClaudeCode).await;
    c.edit(|cfg| cfg.accounts.push(c.account.clone()));
    let grants = [c.grant.clone()];
    c.h.services.db.save_grants("acct", &grants).unwrap();
    c.credential(true);
    c.token_url(REFUSED);
    let req = json_req("POST", "/api/resets/acct:g1/spend", json!({}), &[]);
    let r = send(&c.h.app, req).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let row = &r.body["redemption"];
    assert_eq!(row["status"], "rejected", "{row}");
    assert_eq!(row["not_sent"], true, "{row}");
    assert_eq!(row["earlier_try_at"], Value::Null, "{row}");
    assert_eq!(c.redeems(), 0);
}

/// The newest row is not stored like one that was not sent.
fn never_reads_as_unsent(c: &Case, what: &str) {
    let row = c.h.services.db.list_redemptions(1).unwrap().remove(0);
    assert!(!row.detail.starts_with(NOT_SENT_PREFIX), "{what}: {row:?}");
    assert_eq!(LastTry::of(&row), LastTry::default(), "{what}: {row:?}");
}

/// Whatever words a provider picks, a reset it turned down is never stored
/// like one that was not sent.
#[tokio::test]
async fn no_answer_of_a_provider_reads_as_not_sent() {
    let says = format!("{NOT_SENT_PREFIX}x");
    let flat = json!({
        "result": says, "code": says, "message": says, "detail": says, "error": says,
    });
    let nested = json!({"error": {"message": says, "type": says}});
    for provider in PROVIDERS {
        for status in [200, 400, 401, 402, 403, 404, 405, 422, 501] {
            for body in [&flat, &nested, &json!(says)] {
                let c = Case::new(provider).await;
                *c.up.redeem.lock() = (status, body.clone());
                c.redeem().await;
                assert!(c.redeems() > 0);
                never_reads_as_unsent(&c, &format!("{provider} {status} {body}"));
            }
        }
        // A clear no to the renewal of the token.
        let c = Case::new(provider).await;
        c.credential(true);
        let body = json!({"error": "invalid_grant", "error_description": says});
        *c.up.token.lock() = (400, body);
        assert_eq!(c.redeem().await.1, RedemptionStatus::Rejected);
        never_reads_as_unsent(&c, &format!("{provider} renewal"));
    }
    // A clear no to the organization lookup.
    for status in [401, 403] {
        let c = Case::new(SubscriptionProvider::ClaudeCode).await;
        *c.up.profile.lock() = (status, flat.clone());
        assert_eq!(c.redeem().await.1, RedemptionStatus::Rejected);
        never_reads_as_unsent(&c, &format!("lookup {status}"));
    }
}

#[tokio::test]
async fn a_try_while_the_endpoint_cools_down_is_not_sent() {
    for provider in PROVIDERS {
        let mut c = Case::new(provider).await;
        // Sent, with no clear answer.
        let (id, status) = c.redeem().await;
        assert_eq!(status, RedemptionStatus::Ambiguous);
        // Another reset finds the endpoint gone.
        let first = c.grant.clone();
        c.grant.id = "acct:g2".into();
        *c.up.redeem.lock() = (404, json!({}));
        assert_eq!(c.redeem().await.1, RedemptionStatus::Rejected);
        assert_eq!(c.redeems(), 2);
        // The first one keeps its id; one never tried is rejected.
        c.grant = first;
        assert_eq!(c.redeem().await, (id, RedemptionStatus::Ambiguous));
        c.grant.id = "acct:g3".into();
        assert_eq!(c.redeem().await.1, RedemptionStatus::Rejected);
        assert_eq!(c.redeems(), 2, "{provider}: nothing more was sent");
        let row = c.h.services.db.list_redemptions(1).unwrap().remove(0);
        assert!(LastTry::of(&row).not_sent, "{provider}: {row:?}");
    }
}

#[tokio::test]
async fn a_failed_refresh_after_a_401_keeps_the_request_id() {
    for provider in PROVIDERS {
        let c = Case::new(provider).await;
        let (id, _) = c.redeem().await;
        *c.up.redeem.lock() = (401, json!({}));
        c.token_url(REFUSED);
        let got = c.redeem().await;
        assert_eq!(got, (id.clone(), RedemptionStatus::Ambiguous), "{provider}");
        // A refresh token the provider refuses is a clear no.
        c.token_url(&format!("{}/oauth/token", c.base));
        *c.up.token.lock() = (400, json!({"error": "invalid_grant"}));
        assert_eq!(
            c.redeem().await,
            (id, RedemptionStatus::Rejected),
            "{provider}"
        );
    }
}

#[tokio::test]
async fn a_clear_no_before_sending_is_rejected() {
    for provider in PROVIDERS {
        let c = Case::new(provider).await;
        c.credential(true);
        *c.up.token.lock() = (400, json!({"error": "invalid_grant"}));
        assert_eq!(c.redeem().await.1, RedemptionStatus::Rejected, "{provider}");
        assert_eq!(c.redeems(), 0);

        let c = Case::new(provider).await;
        let s = &c.h.services;
        s.db.with(|t| t.execute("UPDATE accounts SET credential_ct=NULL WHERE id='acct'", []))
            .unwrap();
        assert_eq!(c.redeem().await.1, RedemptionStatus::Rejected, "{provider}");
        assert_eq!(c.redeems(), 0);
    }
}

#[tokio::test]
async fn an_organization_lookup_without_an_answer_keeps_the_request_id() {
    let c = Case::new(SubscriptionProvider::ClaudeCode).await;
    let good = c.up.profile.lock().clone();
    let base = c.base.clone();
    let lookups = [
        ("http://192.168.1.10", good.clone()),
        ("http://127.0.0.1:9", good.clone()),
        (&base, (503, json!({}))),
    ];
    let try_with = async |base: &str, reply: &(u16, Value)| {
        c.base_url(base);
        *c.up.profile.lock() = reply.clone();
        c.redeem().await
    };
    // First tries: nothing was sent, now or before.
    for (url, reply) in &lookups {
        let (_, status) = try_with(url, reply).await;
        assert_eq!(status, RedemptionStatus::Rejected, "{url}");
    }
    assert_eq!(c.redeems(), 0);

    // Sent, with no clear answer; then the organization is looked up again.
    let (id, status) = try_with(&base, &good).await;
    assert_eq!((status, c.redeems()), (RedemptionStatus::Ambiguous, 1));
    c.h.services
        .db
        .with(|t| t.execute("DELETE FROM account_meta WHERE account_id='acct'", []))
        .unwrap();
    for (url, reply) in &lookups {
        let got = try_with(url, reply).await;
        assert_eq!(got, (id.clone(), RedemptionStatus::Ambiguous), "{url}");
    }
    // An account without an organization has nothing to redeem.
    let got = try_with(&base, &(200, json!({"account": {}}))).await;
    assert_eq!(got, (id, RedemptionStatus::Rejected));
    assert_eq!(c.redeems(), 1);
}
