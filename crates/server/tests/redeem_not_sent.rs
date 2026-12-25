//! A redemption that fails before it is sent, or that the provider turns away
//! without judging it, keeps its request id when an earlier try under it may
//! have been applied. A first try just ends as rejected.

mod common;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use chrono::{DateTime, Duration, Utc};
use common::*;
use parking_lot::Mutex;
use pill_router_acp::pollers::{AnthropicRedeemer, OpenAiRedeemer};
use pill_router_acp::{OAuthRefresher, SigninSettingsSource};
use pill_router_core::config::{AccountConfig, SigninProviderConfig};
use pill_router_core::grants::{
    BankedGrant, GrantClears, GrantRedeemer, GrantScope, GrantStateProbe, NOT_SENT_PREFIX,
    RedeemOutcome, SIGN_IN_NEEDED_PREFIX,
};
use pill_router_core::netguard::OutboundClient;
use pill_router_core::storage::{RedemptionRecord, RedemptionStatus};
use pill_router_core::{
    CoreError, CoreResult, CredentialRefresher, OAuthCredential, SubscriptionProvider,
};
use pill_router_planner::{
    AutoConsumeScheduler, LastTry, PlannerInput, PlannerInputSource, RedemptionExecutor, Refusal,
    ledger_holds,
};
use serde_json::{Value, json};
use std::sync::Arc;

/// What each endpoint answers now, and the id of each redemption sent.
struct Upstream {
    token: Mutex<(u16, Value)>,
    profile: Mutex<(u16, Value)>,
    redeem: Mutex<(u16, Value)>,
    /// What the redemptions after the next one get.
    then: Mutex<Option<(u16, Value)>>,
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
    let now = answer(&up.redeem);
    if let Some(then) = up.then.lock().take() {
        *up.redeem.lock() = then;
    }
    now
}

async fn upstream() -> (String, Arc<Upstream>) {
    let up = Arc::new(Upstream {
        token: Mutex::new((200, json!({"access_token": "at-new", "expires_in": 3600}))),
        profile: Mutex::new((200, json!({"organization": {"uuid": "org-1"}}))),
        redeem: Mutex::new((503, json!({}))),
        then: Mutex::default(),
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

/// Shows the reset as still there, and notes how many redemptions were sent
/// each time it was asked.
struct Probe {
    up: Arc<Upstream>,
    grant: BankedGrant,
    asked: Mutex<Vec<usize>>,
}

#[async_trait::async_trait]
impl GrantStateProbe for Probe {
    async fn current_grant(&self, _: &AccountConfig, _: &str) -> CoreResult<Option<BankedGrant>> {
        self.asked.lock().push(self.up.redeems.lock().len());
        Ok(Some(self.grant.clone()))
    }
}

/// A fleet with nothing to plan: only the ledger matters.
struct Empty;

#[async_trait::async_trait]
impl PlannerInputSource for Empty {
    async fn planner_input(&self, now: DateTime<Utc>) -> CoreResult<PlannerInput> {
        Ok(PlannerInput::new(now))
    }
}

fn http() -> OutboundClient {
    OutboundClient::new(std::time::Duration::from_secs(5))
}

fn redeemer(
    h: &Harness,
    provider: SubscriptionProvider,
    refresher: Option<Arc<dyn CredentialRefresher>>,
) -> Arc<dyn GrantRedeemer> {
    let s = &h.services;
    let (config, db, vault) = (s.config.clone(), s.db.clone(), s.vault.clone());
    if provider == SubscriptionProvider::ClaudeCode {
        let r = AnthropicRedeemer::new(http(), config, db, vault);
        Arc::new(match refresher {
            Some(f) => r.with_refresher(f),
            None => r,
        })
    } else {
        let r = OpenAiRedeemer::new(http(), config, db, vault);
        Arc::new(match refresher {
            Some(f) => r.with_refresher(f),
            None => r,
        })
    }
}

struct Case {
    h: Harness,
    up: Arc<Upstream>,
    base: String,
    redeemer: Arc<dyn GrantRedeemer>,
    probe: Arc<Probe>,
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
        let refresher = Arc::new(OAuthRefresher::new(
            s.config.clone(),
            s.db.clone(),
            s.vault.clone(),
            s.config.current().server.data_dir.clone(),
            http(),
            SigninSettingsSource::ConfigOnly,
        ));
        let redeemer = redeemer(&h, provider, Some(refresher));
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
        let probe = Arc::new(Probe {
            up: up.clone(),
            grant: grant.clone(),
            asked: Mutex::default(),
        });
        let executor = RedemptionExecutor::new(s.db.clone())
            .with_redeemer(provider, redeemer.clone())
            .with_probe(probe.clone());
        let c = Self {
            h,
            up,
            base,
            redeemer,
            probe,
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

    fn no_credential(&self) {
        let clear = "UPDATE accounts SET credential_ct=NULL WHERE id='acct'";
        let db = &self.h.services.db;
        db.with(|t| t.execute(clear, [])).unwrap();
    }

    /// The provider refuses to renew the token.
    fn refuse_renewal(&self) {
        *self.up.token.lock() = (400, json!({"error": "invalid_grant"}));
    }

    async fn redeem(&self) -> (String, RedemptionStatus) {
        let r = self.redeem_row().await;
        (r.request_id, r.status)
    }

    async fn redeem_row(&self) -> RedemptionRecord {
        let r = self.executor.redeem(&self.account, &self.grant, "manual");
        r.await.unwrap()
    }

    /// Go on with a new executor on the same database, as after a restart.
    fn restart(&mut self) {
        self.executor = RedemptionExecutor::new(self.h.services.db.clone())
            .with_redeemer(self.account.provider, self.redeemer.clone())
            .with_probe(self.probe.clone());
    }

    /// Whether a scheduler started now on the same database holds the
    /// account until its quota was read again.
    async fn held_after_restart(&self) -> bool {
        let db = self.h.services.db.clone();
        let exec = Arc::new(RedemptionExecutor::new(db));
        let sched = AutoConsumeScheduler::new(Arc::new(Empty), exec, None);
        let now = Utc::now();
        // The first pass reads the ledger.
        sched.preview(now).await.unwrap();
        sched.awaits_recheck("acct", None, &Default::default(), now)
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
async fn the_api_tells_what_the_last_try_did() {
    for provider in PROVIDERS {
        let mut c = Case::new(provider).await;
        let token = format!("{}/oauth/token", c.base);
        let good = c.up.token.lock().clone();
        let unsent = |c: &Case| {
            c.credential(true);
            c.token_url(REFUSED);
        };
        let signed_out = |c: &Case| {
            c.credential(true);
            c.refuse_renewal();
        };
        let turned_away = |c: &Case| *c.up.redeem.lock() = (403, json!({}));
        type Way<'a> = &'a dyn Fn(&Case);
        // Whether an unclear try came first, how the last one failed, and
        // what the row says of it: not sent, sign-in needed.
        let cases: [(bool, Way, bool, bool); 6] = [
            (false, &unsent, true, false),
            (false, &signed_out, true, true),
            (false, &turned_away, false, false),
            (true, &unsent, true, false),
            (true, &signed_out, true, true),
            (true, &turned_away, false, false),
        ];
        for (n, (earlier, fail, not_sent, sign_in_needed)) in cases.into_iter().enumerate() {
            let what = format!("{provider} {n}");
            c.grant.id = format!("acct:g{n}");
            c.token_url(&token);
            *c.up.token.lock() = good.clone();
            c.credential(false);
            *c.up.redeem.lock() = (503, json!({}));
            let mut earlier_at = Value::Null;
            if earlier {
                c.redeem().await;
                let row = recent(&c).await.remove(0);
                assert_eq!(row["status"], "ambiguous", "{what}");
                assert_eq!(row["not_sent"], false, "{what}");
                assert_eq!(row["sign_in_needed"], false, "{what}");
                assert_eq!(row["earlier_try_at"], Value::Null, "{what}");
                earlier_at = row["updated_at"].clone();
            }
            fail(&c);
            c.redeem().await;

            let rows = recent(&c).await;
            assert_eq!(rows.len(), n + 1);
            let (row, id) = (&rows[0], c.grant.id.as_str());
            assert_eq!(row["grant_id"], id, "{what}");
            let status = if earlier { "ambiguous" } else { "rejected" };
            assert_eq!(row["status"], status, "{what}");
            assert_eq!(row["not_sent"], not_sent, "{what}");
            assert_eq!(row["sign_in_needed"], sign_in_needed, "{what}");
            let at = |v: &Value| v.as_str().map(|t| t.parse::<DateTime<Utc>>().unwrap());
            assert_eq!(at(&row["earlier_try_at"]), at(&earlier_at), "{what}");
        }
        let stored = c.h.services.db.list_redemptions(10).unwrap();
        for (row, stored) in recent(&c).await.iter().zip(&stored) {
            let stored = serde_json::to_value(stored).unwrap();
            for (key, value) in stored.as_object().unwrap() {
                assert_eq!(&row[key], value, "{key}");
            }
        }
    }
}

/// The answer to a reset by hand has the same fields, from the API and MCP.
#[tokio::test]
async fn a_reset_by_hand_says_what_the_try_did() {
    let c = Case::new(SubscriptionProvider::ClaudeCode).await;
    c.edit(|cfg| cfg.accounts.push(c.account.clone()));
    let mut second = c.grant.clone();
    second.id = "acct:g2".into();
    let grants = [c.grant.clone(), second];
    c.h.services.db.save_grants("acct", &grants).unwrap();
    let spend = async |id: &str| {
        let req = json_req("POST", &format!("/api/resets/{id}/spend"), json!({}), &[]);
        let r = send(&c.h.app, req).await;
        assert_eq!(r.status, 200, "{}", r.text);
        r.body["redemption"].clone()
    };
    // Never sent.
    c.credential(true);
    c.token_url(REFUSED);
    let row = spend("acct:g1").await;
    assert_eq!(row["status"], "rejected", "{row}");
    assert_eq!(row["not_sent"], true, "{row}");
    assert_eq!(row["sign_in_needed"], false, "{row}");
    assert_eq!(row["earlier_try_at"], Value::Null, "{row}");
    assert_eq!(c.redeems(), 0);

    // No clear answer, then not sent.
    c.credential(false);
    let first = spend("acct:g2").await;
    assert_eq!(first["status"], "ambiguous", "{first}");
    assert_eq!(first["not_sent"], false, "{first}");
    assert_eq!(c.redeems(), 1);
    c.credential(true);
    let row = spend("acct:g2").await;
    assert_eq!(row["request_id"], first["request_id"]);
    assert_eq!(row["status"], "ambiguous", "{row}");
    assert_eq!(row["not_sent"], true, "{row}");
    assert_eq!(row["sign_in_needed"], false, "{row}");
    let at = |v: &Value| v.as_str().unwrap().parse::<DateTime<Utc>>().unwrap();
    assert_eq!(at(&row["earlier_try_at"]), at(&first["updated_at"]));

    // The tool says the same, here of a refused sign-in.
    c.token_url(&format!("{}/oauth/token", c.base));
    c.refuse_renewal();
    let args = json!({"name": "reset_spend", "arguments": {"grant_id": "acct:g2"}});
    let m = mcp(&c.h.app, "tools/call", args, None).await;
    let row = &m.body["result"]["structuredContent"]["redemption"];
    assert_eq!(row["request_id"], first["request_id"], "{}", m.text);
    assert_eq!(row["status"], "ambiguous", "{row}");
    assert_eq!(row["not_sent"], true, "{row}");
    assert_eq!(row["sign_in_needed"], true, "{row}");
    assert_eq!(at(&row["earlier_try_at"]), at(&first["updated_at"]));
    assert_eq!(c.redeems(), 1);
}

/// The newest row is not stored like one that was not sent.
fn never_reads_as_unsent(c: &Case, what: &str) {
    let row = c.h.services.db.list_redemptions(1).unwrap().remove(0);
    assert!(!row.detail.starts_with(NOT_SENT_PREFIX), "{what}: {row:?}");
    assert_eq!(LastTry::of(&row), LastTry::default(), "{what}: {row:?}");
}

/// Whatever words a provider picks, a reset it turned down is never stored
/// like one that was not sent, nor one that was not sent like one that needs
/// a sign-in.
#[tokio::test]
async fn no_answer_of_a_provider_reads_as_not_sent() {
    let says = format!("{NOT_SENT_PREFIX}{SIGN_IN_NEEDED_PREFIX}x");
    let flat = json!({
        "result": says, "code": says, "message": says, "detail": says, "error": says,
    });
    let nested = json!({"error": {"message": says, "type": says}});
    for provider in PROVIDERS {
        for status in [200, 400, 402, 403, 404, 405, 422, 501] {
            for body in [&flat, &nested, &json!(says)] {
                let c = Case::new(provider).await;
                *c.up.redeem.lock() = (status, body.clone());
                c.redeem().await;
                assert!(c.redeems() > 0);
                never_reads_as_unsent(&c, &format!("{provider} {status} {body}"));
            }
        }
        // No clear answer to the renewal of the token.
        let c = Case::new(provider).await;
        c.credential(true);
        *c.up.token.lock() = (503, flat.clone());
        assert!(!LastTry::of(&c.redeem_row().await).sign_in_needed);
    }
    // A no to the organization lookup.
    for status in [401, 403, 503] {
        let c = Case::new(SubscriptionProvider::ClaudeCode).await;
        *c.up.profile.lock() = (status, flat.clone());
        let last = LastTry::of(&c.redeem_row().await);
        assert!(last.not_sent && !last.sign_in_needed, "lookup {status}");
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
        // Nor does a refresh token the provider refuses say anything about
        // the first try.
        c.token_url(&format!("{}/oauth/token", c.base));
        c.refuse_renewal();
        let got = c.redeem().await;
        assert_eq!(got, (id, RedemptionStatus::Ambiguous), "{provider}");
    }
}

#[tokio::test]
async fn a_first_try_without_a_sign_in_is_rejected() {
    for provider in PROVIDERS {
        let c = Case::new(provider).await;
        c.credential(true);
        c.refuse_renewal();
        assert_eq!(c.redeem().await.1, RedemptionStatus::Rejected, "{provider}");
        assert_eq!(c.redeems(), 0);

        let c = Case::new(provider).await;
        c.no_credential();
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
    // A no, or an account without an organization, says nothing about the
    // first try either.
    for reply in [(401, json!({})), (200, json!({"account": {}}))] {
        let got = try_with(&base, &reply).await;
        assert_eq!(got, (id.clone(), RedemptionStatus::Ambiguous));
    }
    assert_eq!(c.redeems(), 1);
}

/// A try without a clear answer, then one that fails because the sign-in is
/// refused: that says nothing about the first. It is not forgotten, so the
/// next try is the same request to the provider, not a second reset.
#[tokio::test]
async fn a_refused_sign_in_never_hides_an_earlier_unclear_try() {
    for provider in PROVIDERS {
        for after_401 in [false, true] {
            let what = format!("{provider}, after a 401: {after_401}");
            let mut c = Case::new(provider).await;
            let first = c.redeem_row().await;
            assert_eq!(first.status, RedemptionStatus::Ambiguous, "{what}");
            assert!(c.held_after_restart().await, "{what}");

            // The renewal of the token is refused.
            let good = c.up.token.lock().clone();
            c.refuse_renewal();
            if after_401 {
                *c.up.redeem.lock() = (401, json!({}));
            } else {
                c.credential(true);
            }
            let second = c.redeem_row().await;
            let sent = c.redeems();
            assert_eq!(sent, if after_401 { 2 } else { 1 }, "{what}");
            assert_eq!(second.request_id, first.request_id, "{what}");
            assert_eq!(second.status, RedemptionStatus::Ambiguous, "{what}");
            let last = LastTry::of(&second);
            assert_eq!(last.earlier_try_at, Some(first.updated_at), "{what}");
            // What it holds back counts from the first try, after a restart
            // too.
            let held = ledger_holds(&c.h.services.db).unwrap().recent;
            assert_eq!(held.len(), 1, "{what}");
            assert_eq!(held[0].updated_at, first.updated_at, "{what}");
            assert!(c.held_after_restart().await, "{what}");
            c.restart();

            // Signed in again.
            *c.up.token.lock() = good;
            c.credential(false);
            let ok = json!({"result": "already_used", "code": "already_redeemed"});
            *c.up.redeem.lock() = (200, ok);
            let third = c.redeem_row().await;
            assert_eq!(third.request_id, first.request_id, "{what}");
            assert_eq!(third.status, RedemptionStatus::Redeemed, "{what}");
            // The provider was asked before each retry, and got one id.
            assert_eq!(*c.probe.asked.lock(), [1, sent], "{what}");
            let ids = c.up.redeems.lock().clone();
            assert_eq!(ids.len(), sent + 1, "{what}");
            assert!(ids.iter().all(|id| *id == ids[0]), "{what}: {ids:?}");
        }
    }
}

/// A try without a clear answer, then one the provider turns away: that did
/// not judge the first either. Without a first one the row is settled.
#[tokio::test]
async fn a_call_turned_away_never_hides_an_earlier_unclear_try() {
    for provider in PROVIDERS {
        // 403 stays after the renewal of the token.
        for status in [403, 404, 400] {
            let what = format!("{provider} {status}");
            let mut c = Case::new(provider).await;
            let first = c.redeem_row().await;
            *c.up.redeem.lock() = (status, json!({}));
            let second = c.redeem_row().await;
            let sent = c.redeems();
            assert_eq!(sent, if status == 403 { 3 } else { 2 }, "{what}");
            assert_eq!(second.request_id, first.request_id, "{what}");
            assert_eq!(second.status, RedemptionStatus::Ambiguous, "{what}");
            let want = LastTry {
                earlier_try_at: Some(first.updated_at),
                ..Default::default()
            };
            assert_eq!(LastTry::of(&second), want, "{what}");
            let held = ledger_holds(&c.h.services.db).unwrap().recent;
            assert_eq!(held[0].updated_at, first.updated_at, "{what}");
            assert!(c.held_after_restart().await, "{what}");

            c.grant.id = "acct:g2".into();
            if status == 404 {
                // Cooling down: not even sent.
                continue;
            }
            let other = c.redeem_row().await;
            assert_eq!(other.status, RedemptionStatus::Rejected, "{what}");
            assert_eq!(LastTry::of(&other), LastTry::default(), "{what}");
        }
    }
}

/// "Not eligible" says what the account is now, not what became of an earlier
/// try: that one keeps its request id until the provider answers for it.
#[tokio::test]
async fn an_ineligible_account_never_hides_an_earlier_unclear_try() {
    let ineligible = || (200, json!({"result": "ineligible"}));
    let c = Case::new(SubscriptionProvider::ClaudeCode).await;
    let first = c.redeem_row().await;
    assert_eq!(first.status, RedemptionStatus::Ambiguous);
    *c.up.redeem.lock() = ineligible();
    let second = c.redeem_row().await;
    assert_eq!(second.request_id, first.request_id);
    assert_eq!(second.status, RedemptionStatus::Ambiguous);
    let want = LastTry {
        earlier_try_at: Some(first.updated_at),
        ..Default::default()
    };
    assert_eq!(LastTry::of(&second), want);
    let held = ledger_holds(&c.h.services.db).unwrap().recent;
    assert_eq!(held[0].updated_at, first.updated_at);
    assert!(c.held_after_restart().await);
    *c.up.redeem.lock() = (200, json!({"result": "already_used"}));
    let third = c.redeem_row().await;
    assert_eq!(third.request_id, first.request_id);
    assert_eq!(third.status, RedemptionStatus::Redeemed);
    let ids = c.up.redeems.lock().clone();
    assert_eq!(ids.len(), 3);
    assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");

    // The answers that judge the reset settle the try before them.
    for verdict in ["not_limited", "cooldown"] {
        let c = Case::new(SubscriptionProvider::ClaudeCode).await;
        let first = c.redeem_row().await;
        *c.up.redeem.lock() = (200, json!({"result": verdict}));
        let ended = (first.request_id, RedemptionStatus::Rejected);
        assert_eq!(c.redeem().await, ended, "{verdict}");
    }
}

/// Without an earlier try that may have gone through, "not eligible" ends as
/// any other no.
#[tokio::test]
async fn a_first_try_on_an_ineligible_account_is_turned_down() {
    let c = Case::new(SubscriptionProvider::ClaudeCode).await;
    *c.up.redeem.lock() = (200, json!({"result": "ineligible"}));
    let first = c.redeem_row().await;
    assert_eq!(first.status, RedemptionStatus::Rejected);
    assert_eq!(first.detail, "ineligible");
    assert_eq!(LastTry::of(&first), LastTry::default());
    assert_eq!(c.redeemer.cooling_down(), None);
    let db = &c.h.services.db;
    let holds = ledger_holds(db).unwrap();
    assert_eq!(holds.refused["acct:g1"], Refusal::Rejected);
    assert_eq!(holds.recent, []);
    let query = pill_router_core::events::ActivityQuery::default();
    let events = db.query_activity_events(&query).unwrap().events;
    let said = events[0].detail.as_ref().unwrap();
    assert_eq!(said["outcome"], "rejected", "{said}");
    // It is settled: the next try is a new request.
    let second = c.redeem_row().await;
    assert_ne!(second.request_id, first.request_id);
    assert_eq!(c.redeems(), 2);
}

/// Fails every time, like the real one does for an account that is gone, or
/// one whose credential is never renewed here.
struct NoRefresh {
    /// Only renewals fail.
    credential: Option<OAuthCredential>,
    error: fn(String) -> CoreError,
}

#[async_trait::async_trait]
impl CredentialRefresher for NoRefresh {
    async fn fresh(&self, id: &str) -> CoreResult<OAuthCredential> {
        self.credential.clone().ok_or((self.error)(id.into()))
    }

    async fn refresh_after_unauthorized(&self, id: &str, _: &str) -> CoreResult<OAuthCredential> {
        Err((self.error)(id.into()))
    }
}

/// How `c`'s reset ends with `redeemer`.
async fn ends(c: &Case, redeemer: &dyn GrantRedeemer) -> &'static str {
    match redeemer.redeem(&c.account, &c.grant, "r-1").await {
        RedeemOutcome::Redeemed { .. } => "redeemed",
        RedeemOutcome::Ambiguous { .. } => "unclear",
        RedeemOutcome::Rejected { .. } => "rejected",
        RedeemOutcome::Refused { reason } => {
            assert!(!reason.starts_with(NOT_SENT_PREFIX), "{reason}");
            "refused"
        }
        RedeemOutcome::NotSent { reason } => {
            let why = reason.strip_prefix(NOT_SENT_PREFIX).expect(&reason);
            if why.starts_with(SIGN_IN_NEEDED_PREFIX) {
                "sign-in needed"
            } else {
                "not sent"
            }
        }
    }
}

/// What each failure counts as.
#[tokio::test]
async fn only_a_judged_reset_is_rejected() {
    for provider in PROVIDERS {
        // No stored credential, with and without a refresher.
        let c = Case::new(provider).await;
        let plain = redeemer(&c.h, provider, None);
        c.no_credential();
        assert_eq!(ends(&c, &*c.redeemer).await, "sign-in needed");
        assert_eq!(ends(&c, &*plain).await, "sign-in needed");
        // Its renewal is refused before the request.
        for status in [400, 401, 403] {
            c.credential(true);
            *c.up.token.lock() = (status, json!({"error": "invalid_grant"}));
            assert_eq!(ends(&c, &*c.redeemer).await, "sign-in needed", "{status}");
        }
        assert_eq!(c.redeems(), 0);

        for (status, stays) in [(401, "sign-in needed"), (403, "refused")] {
            let c = Case::new(provider).await;
            let plain = redeemer(&c.h, provider, None);
            *c.up.redeem.lock() = (status, json!({}));
            // Refused again with the renewed token, or nothing renews it.
            assert_eq!(ends(&c, &*c.redeemer).await, stays, "{provider} {status}");
            assert_eq!(c.redeems(), 2);
            assert_eq!(ends(&c, &*plain).await, stays, "{provider} {status}");
            assert_eq!(c.redeems(), 3);
            // The renewal is refused after it.
            c.credential(false);
            c.refuse_renewal();
            let got = ends(&c, &*c.redeemer).await;
            assert_eq!(got, "sign-in needed", "{provider} {status}");
        }

        // The renewed token gets another answer: the last one counts.
        for (first, then, ended) in [(401, 403, "refused"), (403, 401, "sign-in needed")] {
            let c = Case::new(provider).await;
            *c.up.redeem.lock() = (first, json!({}));
            *c.up.then.lock() = Some((then, json!({})));
            let got = ends(&c, &*c.redeemer).await;
            assert_eq!(got, ended, "{provider} {first}, {then}");
            assert_eq!(c.redeems(), 2, "{provider} {first}, {then}");
        }

        // The account is gone, or its credential is never renewed here.
        for error in [CoreError::NotFound, CoreError::Compliance] {
            let c = Case::new(provider).await;
            *c.up.redeem.lock() = (401, json!({}));
            let credential = OAuthCredential {
                access_token: "at".into(),
                ..Default::default()
            };
            for (credential, sent) in [(None, 0), (Some(credential), 1)] {
                let refresher = Arc::new(NoRefresh { credential, error });
                let r = redeemer(&c.h, provider, Some(refresher));
                assert_eq!(ends(&c, &*r).await, "not sent", "{provider}");
                assert_eq!(c.redeems(), sent);
            }
        }

        // The provider turns the call away; a missing endpoint is skipped
        // for a while.
        for status in [400, 402, 404, 405, 410, 422, 501] {
            let c = Case::new(provider).await;
            *c.up.redeem.lock() = (status, json!({}));
            assert_eq!(ends(&c, &*c.redeemer).await, "refused", "{status}");
            let gone = matches!(status, 404 | 405 | 501);
            assert_eq!(c.redeemer.cooling_down().is_some(), gone, "{status}");
        }

        // It judged the reset.
        let (key, verdicts) = match provider {
            SubscriptionProvider::ClaudeCode => ("result", ["not_limited", "cooldown"].as_slice()),
            _ => ("code", ["nothing_to_reset", "no_credit"].as_slice()),
        };
        let c = Case::new(provider).await;
        for verdict in verdicts {
            *c.up.redeem.lock() = (200, json!({key: verdict}));
            assert_eq!(ends(&c, &*c.redeemer).await, "rejected", "{verdict}");
        }
    }

    // It judged the account as it is now, not the reset.
    let c = Case::new(SubscriptionProvider::ClaudeCode).await;
    *c.up.redeem.lock() = (200, json!({"result": "ineligible"}));
    assert_eq!(ends(&c, &*c.redeemer).await, "refused");
    assert_eq!(c.redeemer.cooling_down(), None);

    // The organization lookup is refused, or finds none.
    for reply in [
        (401, json!({})),
        (403, json!({})),
        (200, json!({"account": {}})),
    ] {
        let c = Case::new(SubscriptionProvider::ClaudeCode).await;
        *c.up.profile.lock() = reply.clone();
        assert_eq!(ends(&c, &*c.redeemer).await, "not sent", "{reply:?}");
        assert_eq!(c.redeems(), 0);
    }
}
