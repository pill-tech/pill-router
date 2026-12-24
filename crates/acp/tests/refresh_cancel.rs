//! A caller that goes away while its token refresh is under way (a client
//! that disconnects drops the request, and the refresh with it) must not
//! lose the account: the provider has already spent the single-use refresh
//! token, so the exchange, its vault and home writes and a rejection's
//! bookkeeping run to their end without the caller, under the account's lock.
//!
//! The token endpoint here holds each answer until a test lets it go, so a
//! caller is always dropped after the provider spent its refresh token and
//! before the replacement was sent.

mod common;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use common::{Env, env_with, mock_bin, wait_until};
use futures::poll;
use parking_lot::Mutex;
use pill_router_acp::credentials::{META_RENEWAL_REJECTED, load_vault_credential};
use pill_router_acp::harness::{materialize_credential, read_home_credential};
use pill_router_acp::{
    AcpError, AcpResult, OAuthRefresher, SigninSettings, renew_expiring_antigravity_token,
    renew_rejected_antigravity_token, store_vault_credential,
};
use pill_router_core::config::HarnessBinary;
use pill_router_core::{
    CoreResult, CredentialRefresher, OAuthCredential, RouterConfig, SubscriptionProvider,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

const CLAUDE: SubscriptionProvider = SubscriptionProvider::ClaudeCode;
const CODEX: SubscriptionProvider = SubscriptionProvider::Codex;
const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
const ID: &str = "acct";

/// What the token endpoint answers.
#[derive(Clone, Copy)]
enum Reply {
    /// Spend the refresh token and issue the next pair; one already spent is
    /// refused (`invalid_grant`).
    Rotate,
    /// Refuse every refresh token.
    Reject,
    /// Fail without spending anything.
    Unavailable,
}

struct Endpoint {
    base: String,
    reply: Reply,
    /// Requests received.
    received: watch::Sender<usize>,
    /// Whether answers go out.
    open: watch::Sender<bool>,
    spent: Mutex<HashSet<String>>,
}

impl Endpoint {
    async fn start(reply: Reply) -> Arc<Endpoint> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let ep = Arc::new(Endpoint {
            base,
            reply,
            received: watch::Sender::new(0),
            open: watch::Sender::new(false),
            spent: Mutex::default(),
        });
        let app = axum::Router::new()
            .route("/token", post(token))
            .with_state(ep.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        ep
    }

    fn url(&self) -> String {
        format!("{}/token", self.base)
    }

    fn exchanges(&self) -> usize {
        *self.received.borrow()
    }

    /// Wait for the `n`th request.
    async fn reached(&self, n: usize) {
        let mut received = self.received.subscribe();
        tokio::time::timeout(Duration::from_secs(60), received.wait_for(|r| *r >= n))
            .await
            .expect("the token endpoint was never asked")
            .unwrap();
    }

    /// Let every held answer, and all later ones, go out.
    fn answer(&self) {
        self.open.send_replace(true);
    }
}

async fn token(State(ep): State<Arc<Endpoint>>, body: String) -> (StatusCode, Json<Value>) {
    let refresh = match serde_json::from_str::<Value>(&body) {
        Ok(v) => v["refresh_token"].as_str().unwrap().to_string(),
        Err(_) => url::form_urlencoded::parse(body.as_bytes())
            .find(|(k, _)| k == "refresh_token")
            .map(|(_, v)| v.into_owned())
            .unwrap(),
    };
    // The provider's side of the exchange is done once the request is in.
    let first_use = match ep.reply {
        Reply::Rotate => ep.spent.lock().insert(refresh),
        Reply::Reject => false,
        Reply::Unavailable => true,
    };
    let mut n = 0;
    ep.received.send_modify(|r| {
        *r += 1;
        n = *r;
    });
    let mut open = ep.open.subscribe();
    open.wait_for(|o| *o).await.unwrap();
    match ep.reply {
        Reply::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "unavailable"})),
        ),
        _ if !first_use => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        ),
        _ => (
            StatusCode::OK,
            Json(json!({
                "access_token": format!("new-at-{n}"),
                "refresh_token": format!("new-rt-{n}"),
                "expires_in": 3600
            })),
        ),
    }
}

/// Run `call` until the endpoint has received `n` requests, then drop it.
async fn drop_once_sent<T>(ep: &Endpoint, n: usize, call: impl Future<Output = T>) {
    tokio::pin!(call);
    tokio::select! {
        _ = &mut call => panic!("the call ended before its answer was let go"),
        _ = ep.reached(n) => {}
    }
}

/// One account whose access token `old-at` expires in `expires_in` seconds.
fn env_for(ep: &Endpoint, provider: SubscriptionProvider, expires_in: i64) -> Env {
    let mut cfg = RouterConfig::parse(&format!(
        r#"
        [[accounts]]
        id = "{ID}"
        provider = "{provider}"

        [signin.antigravity]
        token_url = "{}"
        client_id = "cid"
        client_secret = "test-client-secret"
        "#,
        ep.url()
    ))
    .unwrap();
    cfg.harness.binaries.insert(
        provider,
        HarnessBinary {
            path: mock_bin(),
            args: vec![],
        },
    );
    let e = env_with(cfg);
    e.db.upsert_account(ID, provider, ID, "active").unwrap();
    let cred = credential("old-at", "old-rt", expires_in);
    store_vault_credential(&e.db, &e.vault, ID, &cred).unwrap();
    // Codex homes hold JWTs, which these tokens are not: vault only.
    if provider != CODEX {
        let home = e.home(provider, ID);
        std::fs::create_dir_all(&home).unwrap();
    }
    e
}

fn credential(access: &str, refresh: &str, expires_in: i64) -> OAuthCredential {
    OAuthCredential {
        access_token: access.into(),
        refresh_token: Some(refresh.into()),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::seconds(expires_in)),
        ..Default::default()
    }
}

fn refresher(e: &Env, ep: &Endpoint) -> OAuthRefresher {
    let mut s = SigninSettings::default();
    for c in [&mut s.claude_code, &mut s.codex] {
        c.token_url = ep.url();
        c.client_id = Some("cid".into());
    }
    OAuthRefresher::new(
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
        e.data_dir(),
        reqwest::Client::new(),
        s,
    )
}

fn tokens(c: &OAuthCredential) -> (String, String) {
    (
        c.access_token.expose().to_string(),
        c.refresh_token.as_ref().unwrap().expose().to_string(),
    )
}

fn pair(access: &str, refresh: &str) -> (String, String) {
    (access.to_string(), refresh.to_string())
}

fn in_vault(e: &Env, provider: SubscriptionProvider) -> (String, String) {
    tokens(
        &load_vault_credential(&e.db, &e.vault, provider, ID)
            .unwrap()
            .unwrap(),
    )
}

fn in_home(e: &Env, provider: SubscriptionProvider) -> Option<(String, String)> {
    read_home_credential(provider, &e.home(provider, ID)).map(|(c, _)| tokens(&c))
}

fn status(e: &Env) -> String {
    e.db.get_account(ID).unwrap().unwrap().status
}

/// The two ways a caller reaches a refresh.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Call {
    /// `fresh` on an expiring token.
    Fresh,
    /// `refresh_after_unauthorized` on a refused one.
    Refused,
}

impl Call {
    fn expires_in(self) -> i64 {
        match self {
            Call::Fresh => 30,
            Call::Refused => 3600,
        }
    }

    async fn run(self, rf: &OAuthRefresher) -> CoreResult<OAuthCredential> {
        match self {
            Call::Fresh => rf.fresh(ID).await,
            Call::Refused => rf.refresh_after_unauthorized(ID, "old-at").await,
        }
    }
}

const CALLS: [Call; 2] = [Call::Fresh, Call::Refused];

#[tokio::test]
async fn a_rotated_token_is_stored_after_its_caller_is_gone() {
    for provider in [CLAUDE, CODEX] {
        for call in CALLS {
            let ep = Endpoint::start(Reply::Rotate).await;
            let e = env_for(&ep, provider, call.expires_in());
            let rf = refresher(&e, &ep);
            drop_once_sent(&ep, 1, call.run(&rf)).await;
            assert_eq!(in_vault(&e, provider), pair("old-at", "old-rt"));

            ep.answer();
            let new = pair("new-at-1", "new-rt-1");
            wait_until("the rotated token in the vault", || {
                in_vault(&e, provider) == new
            })
            .await;
            if provider == CLAUDE {
                wait_until("the rotated token in the home", || {
                    in_home(&e, provider).as_ref() == Some(&new)
                })
                .await;
            }
            // The next call has it at hand: nothing more is sent.
            let next = rf.fresh(ID).await.unwrap();
            assert_eq!(tokens(&next), new, "{provider} {call:?}");
            assert_eq!(ep.exchanges(), 1, "{provider} {call:?}");
            assert_eq!(status(&e), "active", "{provider} {call:?}");
        }
    }
}

#[tokio::test]
async fn a_caller_after_the_drop_waits_for_the_first_ones_token() {
    for first in CALLS {
        for second in CALLS {
            let case = format!("{first:?} then {second:?}");
            let ep = Endpoint::start(Reply::Rotate).await;
            // Both calls would refresh the stored token.
            let e = env_for(&ep, CLAUDE, Call::Fresh.expires_in());
            let rf = refresher(&e, &ep);
            drop_once_sent(&ep, 1, first.run(&rf)).await;

            let waiting = second.run(&rf);
            tokio::pin!(waiting);
            assert!(poll!(&mut waiting).is_pending(), "{case}");
            ep.answer();
            let got = waiting.await.unwrap();
            assert_eq!(tokens(&got), pair("new-at-1", "new-rt-1"), "{case}");
            assert_eq!(ep.exchanges(), 1, "{case}");
            assert_eq!(status(&e), "active", "{case}");
        }
    }
}

#[tokio::test]
async fn a_caller_dropped_while_it_waits_for_its_turn_sends_nothing() {
    for call in CALLS {
        // No exchange succeeds, so each caller that gets its turn sends one.
        let ep = Endpoint::start(Reply::Unavailable).await;
        let e = env_for(&ep, CLAUDE, Call::Fresh.expires_in());
        let rf = refresher(&e, &ep);
        let first = call.run(&rf);
        tokio::pin!(first);
        tokio::select! {
            _ = &mut first => panic!("the call ended before its answer was let go"),
            _ = ep.reached(1) => {}
        }
        {
            let waiting = call.run(&rf);
            tokio::pin!(waiting);
            assert!(poll!(&mut waiting).is_pending());
        }
        ep.answer();
        let err = first.await.unwrap_err().to_string();
        assert!(err.contains("HTTP 503"), "{call:?}: {err}");
        // Turns are taken in order: the dropped caller's came before this one.
        call.run(&rf).await.unwrap_err();
        assert_eq!(ep.exchanges(), 2, "{call:?}");
        assert_eq!(in_vault(&e, CLAUDE), pair("old-at", "old-rt"));
    }
}

/// Callers that gave up cost a live one no more than the exchange already
/// under way when the endpoint hangs: those that only queued send nothing.
#[tokio::test]
async fn a_live_caller_goes_next_after_callers_that_gave_up() {
    for (reply, exchanges) in [(Reply::Unavailable, 2), (Reply::Rotate, 1)] {
        for call in CALLS {
            let ep = Endpoint::start(reply).await;
            let e = env_for(&ep, CLAUDE, Call::Fresh.expires_in());
            let rf = refresher(&e, &ep);
            drop_once_sent(&ep, 1, call.run(&rf)).await;
            {
                let mut queued: Vec<_> = (0..4).map(|i| Box::pin(CALLS[i % 2].run(&rf))).collect();
                for q in &mut queued {
                    assert!(poll!(q).is_pending(), "{call:?}");
                }
            }
            let live = call.run(&rf);
            tokio::pin!(live);
            assert!(poll!(&mut live).is_pending(), "{call:?}");
            assert_eq!(ep.exchanges(), 1, "{call:?}");

            ep.answer();
            match (reply, live.await) {
                (Reply::Rotate, got) => {
                    assert_eq!(tokens(&got.unwrap()), pair("new-at-1", "new-rt-1"));
                }
                // It tried again itself.
                (_, got) => {
                    let err = got.unwrap_err().to_string();
                    assert!(err.contains("HTTP 503"), "{call:?}: {err}");
                }
            }
            assert_eq!(ep.exchanges(), exchanges, "{call:?}");
            assert_eq!(status(&e), "active", "{call:?}");
        }
    }
}

#[tokio::test]
async fn a_rejected_refresh_is_recorded_after_its_caller_is_gone() {
    for call in CALLS {
        let ep = Endpoint::start(Reply::Reject).await;
        let e = env_for(&ep, CLAUDE, call.expires_in());
        let rf = refresher(&e, &ep);
        drop_once_sent(&ep, 1, call.run(&rf)).await;
        assert_eq!(status(&e), "active", "{call:?}");

        ep.answer();
        // Waits its turn, then answers without an exchange: the token it
        // names is not the stored one.
        rf.refresh_after_unauthorized(ID, "another-token")
            .await
            .unwrap();
        assert_eq!(status(&e), "needs_signin", "{call:?}");
        assert_eq!(ep.exchanges(), 1, "{call:?}");
    }
}

#[tokio::test]
async fn a_harness_rotated_copy_wins_after_the_caller_is_gone() {
    for call in CALLS {
        let ep = Endpoint::start(Reply::Reject).await;
        let e = env_for(&ep, CLAUDE, call.expires_in());
        let rf = refresher(&e, &ep);
        drop_once_sent(&ep, 1, call.run(&rf)).await;
        // The harness spent the refresh token first and wrote its new pair.
        let theirs = credential("harness-at", "harness-rt", 7200);
        materialize_credential(CLAUDE, &e.home(CLAUDE, ID), &theirs).unwrap();

        ep.answer();
        // Only the refresh itself reads the home here: no other call runs.
        wait_until("the harness's token in the vault", || {
            in_vault(&e, CLAUDE) == pair("harness-at", "harness-rt")
        })
        .await;
        let next = rf.fresh(ID).await.unwrap();
        assert_eq!(tokens(&next), pair("harness-at", "harness-rt"), "{call:?}");
        assert_eq!(status(&e), "active", "{call:?}");
        assert_eq!(ep.exchanges(), 1, "{call:?}");
    }
}

/// The ways a caller reaches an Antigravity renewal.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Renewal {
    /// A session bind, before it starts the harness.
    Bind,
    /// An expiring token (the quota probe, a token lease).
    Expiring,
    /// A token the provider refused.
    Refused,
}

const RENEWALS: [Renewal; 3] = [Renewal::Bind, Renewal::Expiring, Renewal::Refused];

impl Renewal {
    async fn run(self, e: &Env) -> AcpResult<Option<OAuthCredential>> {
        let (http, dir) = (reqwest::Client::new(), e.data_dir());
        match self {
            Renewal::Bind => {
                let account = e.config.current().account(ID).cloned().unwrap();
                e.harness.child(&account).await.map(|_| None)
            }
            Renewal::Expiring => {
                renew_expiring_antigravity_token(&e.config, &e.db, &e.vault, &http, &dir, ID).await
            }
            Renewal::Refused => {
                renew_rejected_antigravity_token(
                    &e.config, &e.db, &e.vault, &http, &dir, ID, "old-at",
                )
                .await
            }
        }
    }
}

#[tokio::test]
async fn a_renewed_antigravity_token_is_stored_after_its_caller_is_gone() {
    for renewal in RENEWALS {
        let ep = Endpoint::start(Reply::Rotate).await;
        let e = env_for(&ep, AG, 30);
        drop_once_sent(&ep, 1, renewal.run(&e)).await;
        assert_eq!(in_vault(&e, AG), pair("old-at", "old-rt"));

        ep.answer();
        let new = pair("new-at-1", "new-rt-1");
        wait_until("the renewed token in the vault", || in_vault(&e, AG) == new).await;
        wait_until("the renewed token in the home", || {
            in_home(&e, AG).as_ref() == Some(&new)
        })
        .await;
        let next = Renewal::Expiring.run(&e).await.unwrap().unwrap();
        assert_eq!(tokens(&next), new, "{renewal:?}");
        assert_eq!(ep.exchanges(), 1, "{renewal:?}");
        assert_eq!(status(&e), "active", "{renewal:?}");
    }
}

#[tokio::test]
async fn an_antigravity_caller_after_the_drop_waits_for_the_first_ones_token() {
    for first in RENEWALS {
        for second in [Renewal::Expiring, Renewal::Refused] {
            let case = format!("{first:?} then {second:?}");
            let ep = Endpoint::start(Reply::Rotate).await;
            let e = env_for(&ep, AG, 30);
            drop_once_sent(&ep, 1, first.run(&e)).await;

            let waiting = second.run(&e);
            tokio::pin!(waiting);
            assert!(poll!(&mut waiting).is_pending(), "{case}");
            ep.answer();
            let got = waiting.await.unwrap().unwrap();
            assert_eq!(tokens(&got), pair("new-at-1", "new-rt-1"), "{case}");
            assert_eq!(ep.exchanges(), 1, "{case}");
            assert_eq!(status(&e), "active", "{case}");
        }
    }
}

#[tokio::test]
async fn an_antigravity_caller_dropped_while_it_waits_for_its_turn_sends_nothing() {
    for renewal in [Renewal::Expiring, Renewal::Refused] {
        let ep = Endpoint::start(Reply::Unavailable).await;
        let e = env_for(&ep, AG, 30);
        let first = renewal.run(&e);
        tokio::pin!(first);
        tokio::select! {
            _ = &mut first => panic!("the call ended before its answer was let go"),
            _ = ep.reached(1) => {}
        }
        {
            let waiting = renewal.run(&e);
            tokio::pin!(waiting);
            assert!(poll!(&mut waiting).is_pending());
        }
        ep.answer();
        // A failed renewal leaves the current token in use.
        let old = pair("old-at", "old-rt");
        assert_eq!(tokens(&first.await.unwrap().unwrap()), old, "{renewal:?}");
        let last = renewal.run(&e).await.unwrap().unwrap();
        assert_eq!(tokens(&last), old, "{renewal:?}");
        assert_eq!(ep.exchanges(), 2, "{renewal:?}");
    }
}

/// As [`a_live_caller_goes_next_after_callers_that_gave_up`].
#[tokio::test]
async fn a_live_antigravity_caller_goes_next_after_callers_that_gave_up() {
    for (reply, exchanges, got) in [
        // A failed renewal leaves the current token in use.
        (Reply::Unavailable, 2, pair("old-at", "old-rt")),
        (Reply::Rotate, 1, pair("new-at-1", "new-rt-1")),
    ] {
        for renewal in [Renewal::Expiring, Renewal::Refused] {
            let ep = Endpoint::start(reply).await;
            let e = env_for(&ep, AG, 30);
            drop_once_sent(&ep, 1, renewal.run(&e)).await;
            {
                let mut queued: Vec<_> = RENEWALS.iter().map(|r| Box::pin(r.run(&e))).collect();
                for q in &mut queued {
                    assert!(poll!(q).is_pending(), "{renewal:?}");
                }
            }
            let live = renewal.run(&e);
            tokio::pin!(live);
            assert!(poll!(&mut live).is_pending(), "{renewal:?}");
            assert_eq!(ep.exchanges(), 1, "{renewal:?}");

            ep.answer();
            let answer = live.await.unwrap().unwrap();
            assert_eq!(tokens(&answer), got, "{renewal:?}");
            assert_eq!(ep.exchanges(), exchanges, "{renewal:?}");
            assert_eq!(status(&e), "active", "{renewal:?}");
        }
    }
}

#[tokio::test]
async fn a_rejected_antigravity_renewal_is_recorded_after_its_caller_is_gone() {
    for renewal in RENEWALS {
        let ep = Endpoint::start(Reply::Reject).await;
        let e = env_for(&ep, AG, 30);
        drop_once_sent(&ep, 1, renewal.run(&e)).await;
        assert_eq!(status(&e), "active", "{renewal:?}");

        ep.answer();
        wait_until("the rejection's status", || status(&e) == "needs_signin").await;
        wait_until("the rejection's marker", || {
            e.db.account_meta(ID, META_RENEWAL_REJECTED)
                .unwrap()
                .is_some()
        })
        .await;
        assert_eq!(ep.exchanges(), 1, "{renewal:?}");
    }
    // A caller that stays is told so itself.
    let ep = Endpoint::start(Reply::Reject).await;
    ep.answer();
    let e = env_for(&ep, AG, 30);
    let err = Renewal::Expiring.run(&e).await.unwrap_err();
    assert!(matches!(err, AcpError::NeedsSignin { .. }), "{err}");
}
