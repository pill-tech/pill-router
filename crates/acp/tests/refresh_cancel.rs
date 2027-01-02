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
use pill_router_acp::credentials::{
    META_HOME_WRITTEN, META_RENEWAL_REJECTED, META_VAULT_WRITTEN, credential_writes,
    load_vault_credential,
};
use pill_router_acp::harness::{materialize_credential, read_home_credential};
use pill_router_acp::{
    AcpError, AcpResult, OAuthRefresher, SigninManager, SigninSettings,
    renew_expiring_antigravity_token, renew_rejected_antigravity_token, store_vault_credential,
};
use pill_router_core::OutboundClient;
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
    /// The `refresh_token_expires_in` of a renewal, if any.
    login_ends_in: Mutex<Option<Value>>,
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
            login_ends_in: Mutex::default(),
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
    // A sign-in's code: answered at once, and no exchange of a stored token.
    if body.contains("authorization_code") {
        return (
            StatusCode::OK,
            Json(json!({
                "access_token": "signed-in-at",
                "refresh_token": "signed-in-rt",
                "expires_in": 7200
            })),
        );
    }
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
        _ => {
            let mut pair = json!({
                "access_token": format!("new-at-{n}"),
                "refresh_token": format!("new-rt-{n}"),
                "expires_in": 3600
            });
            if let Some(secs) = ep.login_ends_in.lock().clone() {
                pair["refresh_token_expires_in"] = secs;
            }
            (StatusCode::OK, Json(pair))
        }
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
    // Codex homes hold JWTs, which these tokens are not: vault only.
    env_with_home(ep, provider, expires_in, provider != CODEX)
}

/// [`env_for`], with or without the account's home folder.
fn env_with_home(
    ep: &Endpoint,
    provider: SubscriptionProvider,
    expires_in: i64,
    home: bool,
) -> Env {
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
    if home {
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

fn settings(ep: &Endpoint) -> SigninSettings {
    let mut s = SigninSettings::default();
    for c in [&mut s.claude_code, &mut s.codex, &mut s.antigravity] {
        c.token_url = ep.url();
        c.client_id = Some("cid".into());
        c.client_secret = Some("test-client-secret".into());
    }
    s
}

fn refresher(e: &Env, ep: &Endpoint) -> OAuthRefresher {
    OAuthRefresher::new(
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
        e.data_dir(),
        OutboundClient::new(Duration::from_secs(10)),
        settings(ep),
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
        let (http, dir) = (OutboundClient::new(Duration::from_secs(10)), e.data_dir());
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

/// The harness renewed the token itself while the router's own renewal was
/// refused: its copy ends the block that stored.
#[tokio::test]
async fn a_newer_home_copy_ends_the_block_of_a_rejected_renewal() {
    for provider in [AG, CLAUDE] {
        let ep = Endpoint::start(Reply::Reject).await;
        ep.answer();
        let e = env_for(&ep, provider, 30);
        if provider == AG {
            Renewal::Expiring.run(&e).await.unwrap_err();
        } else {
            refresher(&e, &ep).fresh(ID).await.unwrap_err();
        }
        let row = || {
            let a = e.db.get_account(ID).unwrap().unwrap();
            (a.status, a.last_error)
        };
        let marker = || e.db.account_meta(ID, META_RENEWAL_REJECTED).unwrap();
        let why = marker().expect("the rejection's marker");
        assert_eq!(row(), ("needs_signin".into(), Some(why)), "{provider}");

        let home = e.home(provider, ID);
        let rotated = credential("harness-at", "harness-rt", 7200);
        materialize_credential(provider, &home, &rotated).unwrap();
        let adopted = pill_router_acp::credentials::reconcile_home_credential(
            &e.db, &e.vault, provider, ID, &home,
        );
        let harness = pair("harness-at", "harness-rt");
        assert_eq!(tokens(&adopted.unwrap().unwrap()), harness, "{provider}");
        assert_eq!(in_vault(&e, provider), harness, "{provider}");
        assert_eq!(row(), ("pending".into(), None), "{provider}");
        assert_eq!(marker(), None, "{provider}");
    }
}

/// What is stored of the login: when it began and its end.
fn login(e: &Env) -> [Option<chrono::DateTime<chrono::Utc>>; 2] {
    use pill_router_core::login_end::{META_ENDS, META_SIGNED_IN};
    [META_SIGNED_IN, META_ENDS].map(|key| {
        let at = e.db.account_meta(ID, key).unwrap();
        at.map(|t| t.parse().unwrap())
    })
}

/// The end last reported for the login, and since when.
fn reported(e: &Env) -> [Option<chrono::DateTime<chrono::Utc>>; 2] {
    use pill_router_core::login_end::{META_REPORTED, META_REPORTED_SINCE};
    [META_REPORTED, META_REPORTED_SINCE].map(|key| {
        let at = e.db.account_meta(ID, key).unwrap();
        at.map(|t| t.parse().unwrap())
    })
}

/// Let the login's first report be `hours` older than it is.
fn age_report(e: &Env, hours: i64) {
    use pill_router_core::login_end::META_REPORTED_SINCE;
    let since = reported(e)[1].unwrap() - chrono::Duration::hours(hours);
    e.db.set_account_meta(ID, META_REPORTED_SINCE, &since.to_rfc3339())
        .unwrap();
}

/// Two renewals with the same answer, the second `hours` after the first.
#[tokio::test]
async fn a_renewals_end_counts_when_the_next_one_agrees() {
    const DAY: i64 = 86_400;
    let now = chrono::Utc::now();
    let day = |n: i64| now + chrono::Duration::days(n);
    // The stored end, what both renewals say, and the end stored after them
    // (in days from now).
    for (stored, says, hours, want) in [
        (Some(20), Some(json!(10 * DAY)), 2, Some(10)),
        (Some(20), Some(json!(10 * DAY)), 0, Some(20)),
        (None, Some(json!(10 * DAY)), 2, Some(10)),
        (Some(20), None, 0, Some(20)),
        (None, None, 0, None),
        (Some(20), Some(json!(0)), 0, Some(20)),
        (Some(20), Some(json!(-DAY)), 0, Some(20)),
        (Some(20), Some(json!("soon")), 0, Some(20)),
        (None, Some(json!(1e30)), 0, None),
    ] {
        let case = format!("{stored:?} {says:?} {hours}");
        let usable = says == Some(json!(10 * DAY));
        let ep = Endpoint::start(Reply::Rotate).await;
        ep.answer();
        *ep.login_ends_in.lock() = says;
        let e = env_for(&ep, CLAUDE, 30);
        e.db.record_login(ID, day(-5), stored.map(day)).unwrap();
        let r = refresher(&e, &ep);
        let c = r.fresh(ID).await.unwrap();
        assert_eq!(tokens(&c), pair("new-at-1", "new-rt-1"), "{case}");
        assert_eq!(login(&e), [Some(day(-5)), stored.map(day)], "{case}");
        assert_eq!(reported(&e).map(|t| t.is_some()), [usable; 2], "{case}");
        if usable {
            age_report(&e, hours);
        }
        r.refresh_after_unauthorized(ID, "new-at-1").await.unwrap();
        assert_eq!(in_vault(&e, CLAUDE), pair("new-at-2", "new-rt-2"), "{case}");
        let [began, ends] = login(&e);
        assert_eq!(began, Some(day(-5)), "{case}");
        // A date from the answer is counted from when it came.
        let off = ends.zip(want).map(|(at, n)| (at - day(n)).num_seconds());
        assert_eq!(ends.is_some(), want.is_some(), "{case}");
        assert!(off.is_none_or(|s| (0..120).contains(&s)), "{case}: {off:?}");
    }
}

#[tokio::test]
async fn a_refused_renewal_or_another_provider_leaves_the_login_end() {
    let end = chrono::Utc::now() + chrono::Duration::days(9);
    let ep = Endpoint::start(Reply::Reject).await;
    ep.answer();
    let e = env_for(&ep, CLAUDE, 30);
    e.db.record_login(ID, end, Some(end)).unwrap();
    refresher(&e, &ep).fresh(ID).await.unwrap_err();
    assert_eq!(login(&e), [Some(end); 2]);
    let ends = e.db.login_ends(ID, chrono::Utc::now()).unwrap();
    assert_eq!(ends, None, "it needs a sign-in");

    let ep = Endpoint::start(Reply::Rotate).await;
    ep.answer();
    *ep.login_ends_in.lock() = Some(json!(86_400));
    let e = env_for(&ep, CODEX, 30);
    refresher(&e, &ep).fresh(ID).await.unwrap();
    assert_eq!(in_vault(&e, CODEX), pair("new-at-1", "new-rt-1"));
    assert_eq!(login(&e), [None, None]);
}

/// A newer credential in the harness's file may name the end of the login,
/// which is a report like a renewal's; the router itself never writes that
/// there.
#[tokio::test]
async fn an_adopted_credential_reports_its_login_end() {
    let now = chrono::Utc::now();
    let day = |n: i64| now + chrono::Duration::days(n);
    let at = |n: i64| json!(day(n).timestamp_millis());
    for (stored, file, hours, want) in [
        (Some(20), at(10), 2, Some(10)),
        (Some(20), at(10), 0, Some(20)),
        (None, at(10), 2, Some(10)),
        (Some(20), json!(null), 0, Some(20)),
        (Some(20), json!(0), 0, Some(20)),
        (Some(20), json!("soon"), 0, Some(20)),
        (None, at(-1), 0, None),
        (None, json!(1e30), 0, None),
    ] {
        let case = format!("{stored:?} {file} {hours}");
        let usable = file == at(10);
        let ep = Endpoint::start(Reply::Unavailable).await;
        let e = env_for(&ep, CLAUDE, 3600);
        e.db.record_login(ID, day(-5), stored.map(day)).unwrap();
        let home = e.home(CLAUDE, ID);
        for (n, lasts) in [("1", 7200), ("2", 7300)] {
            let (access, refresh) = (format!("harness-at-{n}"), format!("harness-rt-{n}"));
            let mut rotated = credential(&access, &refresh, lasts);
            rotated.login_ends_at = Some(day(1));
            let path = materialize_credential(CLAUDE, &home, &rotated).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains("refreshTokenExpiresAt"), "{text}");
            let mut v: Value = serde_json::from_str(&text).unwrap();
            v["claudeAiOauth"]["refreshTokenExpiresAt"] = file.clone();
            std::fs::write(&path, v.to_string()).unwrap();

            refresher(&e, &ep).fresh(ID).await.unwrap();
            assert_eq!(in_vault(&e, CLAUDE), pair(&access, &refresh), "{case}");
            if n == "1" {
                assert_eq!(login(&e), [Some(day(-5)), stored.map(day)], "{case}");
                assert_eq!(reported(&e).map(|t| t.is_some()), [usable; 2], "{case}");
                if usable {
                    age_report(&e, hours);
                }
            }
        }
        let [began, ends] = login(&e);
        assert_eq!(began, Some(day(-5)), "{case}");
        assert_eq!(
            ends.map(|t| t.timestamp()),
            want.map(|n| day(n).timestamp()),
            "{case}"
        );
    }
}

/// A date that is always 30 days ahead says nothing. Two renewals minutes
/// apart give nearly the same one, and finding the second in the harness's
/// file hours later makes them no further apart.
#[tokio::test]
async fn a_file_read_late_reports_from_when_it_was_written() {
    let now = chrono::Utc::now();
    let rolling = |at| at + chrono::Duration::days(30);
    // The router's renewal, and the harness's 5 minutes later, which the
    // router finds after another 2 hours. Or the file's time is ahead.
    let ours = now - chrono::Duration::minutes(125);
    let theirs = now - chrono::Duration::minutes(120);
    let ahead = now + chrono::Duration::minutes(60);
    for written in [theirs, ahead] {
        let ep = Endpoint::start(Reply::Unavailable).await;
        let e = env_for(&ep, CLAUDE, 3600);
        let (began, ends) = (now - chrono::Duration::days(15), rolling(now));
        let ends = ends - chrono::Duration::days(15);
        e.db.record_login(ID, began, Some(ends)).unwrap();
        e.db.note_login_end(ID, rolling(ours), ours, ours).unwrap();

        let rotated = credential("harness-at", "harness-rt", 7200);
        let path = materialize_credential(CLAUDE, &e.home(CLAUDE, ID), &rotated).unwrap();
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let says = rolling(written).timestamp_millis();
        v["claudeAiOauth"]["refreshTokenExpiresAt"] = json!(says);
        std::fs::write(&path, v.to_string()).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(written.into()).unwrap();

        refresher(&e, &ep).fresh(ID).await.unwrap();
        assert_eq!(in_vault(&e, CLAUDE), pair("harness-at", "harness-rt"));
        assert_eq!(login(&e), [Some(began), Some(ends)], "not confirmed");
        let [said, since] = reported(&e).map(Option::unwrap);
        if written == theirs {
            assert_eq!((said, since), (rolling(ours), ours), "the first stands");
        } else {
            assert_eq!(said.timestamp(), rolling(written).timestamp());
            let off = (since - now).num_seconds();
            assert!((0..120).contains(&off), "never ahead: {off}");
        }
    }
}

/// With nothing in the vault, the harness's file is a sign-in done inside it.
#[tokio::test]
async fn a_credential_adopted_into_an_empty_vault_is_a_sign_in() {
    let now = chrono::Utc::now();
    let day = |n: i64| now + chrono::Duration::days(n);
    // The file's time, in days from now: never one that is ahead.
    for written in [-3, 2] {
        let ep = Endpoint::start(Reply::Unavailable).await;
        let e = env_for(&ep, CLAUDE, 3600);
        e.db.record_login(ID, day(-40), Some(day(-10))).unwrap();
        e.db.with(|c| c.execute("UPDATE accounts SET credential_ct=NULL", []))
            .unwrap();
        let home = e.home(CLAUDE, ID);
        let signed_in = credential("harness-at", "harness-rt", 7200);
        let path = materialize_credential(CLAUDE, &home, &signed_in).unwrap();
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        v["claudeAiOauth"]["refreshTokenExpiresAt"] = json!(day(27).timestamp_millis());
        std::fs::write(&path, v.to_string()).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(day(written).into()).unwrap();

        refresher(&e, &ep).fresh(ID).await.unwrap();
        assert_eq!(in_vault(&e, CLAUDE), pair("harness-at", "harness-rt"));
        let [began, ends] = login(&e);
        let off = (began.unwrap() - day(written.min(0))).num_seconds();
        assert!((0..120).contains(&off), "{written}: {off}");
        assert_eq!(ends, None, "{written}: the file's date is only a report");
        let said = reported(&e)[0].unwrap();
        assert_eq!(said.timestamp(), day(27).timestamp(), "{written}");
        let ends = e.db.login_ends(ID, now).unwrap().unwrap();
        assert!(ends.estimated, "{written}");
    }
}

/// Every way to a refresh, with the account it needs.
#[derive(Clone, Copy, Debug)]
enum Way {
    OAuth(SubscriptionProvider, Call),
    Antigravity(Renewal),
}

/// Each way, with and without a home folder (an Antigravity renewal makes
/// its own).
fn ways() -> Vec<(Way, bool)> {
    let mut ways = Vec::new();
    for provider in [CLAUDE, CODEX] {
        for call in CALLS {
            for home in [true, false] {
                ways.push((Way::OAuth(provider, call), home));
            }
        }
    }
    ways.push((Way::Antigravity(Renewal::Expiring), true));
    ways.push((Way::Antigravity(Renewal::Refused), true));
    ways
}

impl Way {
    fn provider(self) -> SubscriptionProvider {
        match self {
            Way::OAuth(provider, _) => provider,
            Way::Antigravity(_) => AG,
        }
    }

    /// The tokens the caller gets, or its error.
    async fn run(self, e: &Env, rf: &OAuthRefresher) -> Result<(String, String), String> {
        match self {
            Way::OAuth(_, call) => match call.run(rf).await {
                Ok(c) => Ok(tokens(&c)),
                Err(e) => Err(e.to_string()),
            },
            Way::Antigravity(renewal) => match renewal.run(e).await {
                Ok(c) => Ok(tokens(&c.unwrap())),
                Err(e) => Err(e.to_string()),
            },
        }
    }

    /// Wait for the account's turn, so any earlier refresh has ended. Sends
    /// nothing: the stored token is neither expiring nor the one named.
    async fn settled(self, e: &Env, rf: &OAuthRefresher) {
        match self {
            Way::OAuth(..) => {
                let _ = rf.refresh_after_unauthorized(ID, "another-token").await;
            }
            Way::Antigravity(_) => {
                let (http, dir) = (OutboundClient::new(Duration::from_secs(10)), e.data_dir());
                let _ = renew_rejected_antigravity_token(
                    &e.config,
                    &e.db,
                    &e.vault,
                    &http,
                    &dir,
                    ID,
                    "another-token",
                )
                .await;
            }
        }
    }
}

/// Sign the account in again, as the portal does.
async fn sign_in_again(e: &Env, ep: &Endpoint, provider: SubscriptionProvider) {
    let manager = SigninManager::new(
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
        e.pool.clone(),
        e.data_dir(),
        OutboundClient::new(Duration::from_secs(10)),
        settings(ep),
        Default::default(),
    )
    .with_userinfo_url(common::CLOSED_PORT_URL);
    let flow = manager.start(provider, "", Some(ID)).await.unwrap();
    let done = manager
        .complete_signin(&flow.flow_id, "code")
        .await
        .unwrap();
    assert_eq!(done.status, "active");
}

/// The person signs the account in again while the old credential is being
/// refreshed: the sign-in is what remains, whatever the old one's answer.
#[tokio::test]
async fn a_sign_in_during_a_refresh_is_kept() {
    let new = pair("signed-in-at", "signed-in-rt");
    for (reply, said) in [(Reply::Rotate, "rotated"), (Reply::Reject, "refused")] {
        for (way, home) in ways() {
            for stays in [true, false] {
                let case = format!("{way:?}, home {home}, {said}, caller stays {stays}");
                let provider = way.provider();
                let ep = Endpoint::start(reply).await;
                let e = env_with_home(&ep, provider, 30, home);
                let rf = refresher(&e, &ep);
                {
                    let call = way.run(&e, &rf);
                    tokio::pin!(call);
                    tokio::select! {
                        _ = &mut call => panic!("{case}: ended before its answer"),
                        _ = ep.reached(1) => {}
                    }
                    sign_in_again(&e, &ep, provider).await;
                    if stays {
                        ep.answer();
                        assert_eq!(call.await.as_ref(), Ok(&new), "{case}");
                    }
                }
                ep.answer();
                way.settled(&e, &rf).await;
                assert_eq!(in_vault(&e, provider), new, "{case}");
                let on_disk = home.then(|| new.clone());
                assert_eq!(in_home(&e, provider), on_disk, "{case}");
                assert_eq!(status(&e), "active", "{case}");
                let marker = e.db.account_meta(ID, META_RENEWAL_REJECTED).unwrap();
                assert_eq!(marker, None, "{case}");
                assert_eq!(ep.exchanges(), 1, "{case}");
            }
        }
    }
}

/// The account is removed while its credential is being refreshed: nothing
/// of it comes back.
#[tokio::test]
async fn an_account_removed_during_a_refresh_leaves_nothing_behind() {
    for (reply, said) in [(Reply::Rotate, "rotated"), (Reply::Reject, "refused")] {
        for (way, home) in ways() {
            let case = format!("{way:?}, home {home}, {said}");
            let provider = way.provider();
            let ep = Endpoint::start(reply).await;
            let e = env_with_home(&ep, provider, 30, home);
            let rf = refresher(&e, &ep);
            let call = way.run(&e, &rf);
            tokio::pin!(call);
            tokio::select! {
                _ = &mut call => panic!("{case}: ended before its answer"),
                _ = ep.reached(1) => {}
            }
            assert!(credential_writes(ID, || e.db.delete_account(ID)).unwrap());
            let dir = e.home(provider, ID);
            if dir.exists() {
                std::fs::remove_dir_all(&dir).unwrap();
            }

            ep.answer();
            let err = call.await.unwrap_err();
            assert!(!err.contains("needs_signin"), "{case}: {err}");
            assert!(e.db.get_account(ID).unwrap().is_none(), "{case}");
            assert!(!dir.exists(), "{case}");
            for key in [META_RENEWAL_REJECTED, META_VAULT_WRITTEN, META_HOME_WRITTEN] {
                assert_eq!(e.db.account_meta(ID, key).unwrap(), None, "{case}: {key}");
            }
        }
    }
}
