//! Sound through the real router: the Host/Origin guard, the API key gate
//! and the exposed-bind refusal, and what the real token refresher does when
//! a Sound call goes away. Its own behaviour is tested in
//! `crates/proxy/tests/sound.rs`.

mod common;

use chrono::{Duration, Utc};
use common::*;
use pill_router_core::config::{ApiAuthMode, RouterConfig, SigninProviderConfig};
use pill_router_core::storage::NewApiKey;
use pill_router_core::{CoreResult, CredentialRefresher, OAuthCredential, SubscriptionProvider};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::watch;

const MCP: &str = "/v1/mcp/sound";
const FILE: &str = "/v1/sound/files/sndf_0";

fn update(h: &Harness, f: impl FnOnce(&mut RouterConfig)) {
    h.services
        .config
        .update(|c| {
            f(c);
            Ok(())
        })
        .unwrap();
}

async fn sound() -> Harness {
    let h = harness().await;
    update(&h, |c| c.sound.enabled = true);
    h
}

fn ping() -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})
}

async fn post(h: &Harness, extra: &[(&str, &str)]) -> Resp {
    send(&h.app, json_req("POST", MCP, ping(), extra)).await
}

#[tokio::test]
async fn off_by_default() {
    let h = harness().await;
    assert_eq!(post(&h, &[]).await.status, 404);
    assert_eq!(send(&h.app, get(FILE, &[])).await.status, 404);
    let caps = send(&h.app, get("/v1/capabilities", &[])).await;
    assert!(caps.body.get("sound").is_none());
}

#[tokio::test]
async fn the_browser_guard_covers_sound_as_it_does_mcp() {
    let h = sound().await;
    for path in [MCP, "/mcp"] {
        let post = async |extra: &[(&str, &str)]| {
            send(&h.app, json_req("POST", path, ping(), extra))
                .await
                .status
        };
        assert_eq!(post(&[("host", "localhost:8317")]).await, 200, "{path}");
        assert_eq!(post(&[("host", "evil.example")]).await, 421, "{path}");
        let cross = [
            ("host", "localhost:8317"),
            ("origin", "https://evil.example"),
        ];
        assert_eq!(post(&cross).await, 403, "{path}");
        let mut form = json_req("POST", path, ping(), &[]);
        form.headers_mut()
            .insert("content-type", "text/plain".parse().unwrap());
        assert_eq!(send(&h.app, form).await.status, 415, "{path}");
    }
    assert_eq!(send(&h.app, get(MCP, &[])).await.status, 405);
    let evil = [("host", "evil.example")];
    assert_eq!(send(&h.app, get(FILE, &evil)).await.status, 421);
}

#[tokio::test]
async fn i_the_key_gate_applies_to_sound() {
    let h = sound().await;
    update(&h, |c| c.auth.api = ApiAuthMode::ApiKeys);
    let key = |k: NewApiKey| {
        let (_, secret) = h.services.db.create_api_key(&k).unwrap();
        format!("Bearer {}", secret.expose())
    };
    let none = post(&h, &[]).await;
    assert_eq!(none.status, 401);
    assert_eq!(send(&h.app, get(FILE, &[])).await.status, 401);

    let open = key(NewApiKey::default());
    assert_eq!(post(&h, &[("authorization", &open)]).await.status, 200);
    let models = |m: &[&str]| NewApiKey {
        allowed_models: m.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    let other = key(models(&["gpt-test"]));
    assert_eq!(post(&h, &[("authorization", &other)]).await.status, 403);
    let named = key(models(&["codex-sound"]));
    assert_eq!(post(&h, &[("authorization", &named)]).await.status, 200);

    let expired = key(NewApiKey {
        expires_at: Some(Utc::now() - Duration::minutes(1)),
        ..Default::default()
    });
    assert_eq!(post(&h, &[("authorization", &expired)]).await.status, 401);
    let capped = key(NewApiKey {
        monthly_cap_usd: Some(0.0),
        ..Default::default()
    });
    assert_eq!(post(&h, &[("authorization", &capped)]).await.status, 429);
    let slow = key(NewApiKey {
        rate_limit_rpm: Some(1),
        ..Default::default()
    });
    assert_eq!(post(&h, &[("authorization", &slow)]).await.status, 200);
    assert_eq!(post(&h, &[("authorization", &slow)]).await.status, 429);
}

#[tokio::test]
async fn an_exposed_router_without_keys_refuses_sound() {
    let h = sound().await;
    h.services.auth.set_effective_bind("0.0.0.0:8317");
    assert_eq!(post(&h, &[]).await.status, 403);
    assert_eq!(send(&h.app, get(FILE, &[])).await.status, 403);
    let caps = send(&h.app, get("/v1/capabilities", &[])).await;
    assert_eq!(caps.body["sound"]["available"], false);
    update(&h, |c| c.server.allow_insecure_remote = true);
    assert_eq!(post(&h, &[]).await.status, 200);
}

// ------------------------------------- a call that goes away during a refresh

const CX: &str = "cx-1";

/// The provider behind one Codex account: refresh tokens work once, and every
/// token answer waits for `open`. Its Sound endpoint takes any token.
struct Provider {
    /// Whether exchanges fail (HTTP 500).
    fails: bool,
    exchanges: watch::Sender<usize>,
    open: watch::Sender<bool>,
    spent: parking_lot::Mutex<HashSet<String>>,
    /// The `authorization` of each Sound request.
    served: parking_lot::Mutex<Vec<String>>,
}

impl Provider {
    async fn start(fails: bool) -> (String, Arc<Provider>) {
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::routing::post;
        let provider = Arc::new(Provider {
            fails,
            exchanges: watch::Sender::new(0),
            open: watch::Sender::new(false),
            spent: Default::default(),
            served: Default::default(),
        });
        let (tokens, sound) = (provider.clone(), provider.clone());
        let app = axum::Router::new()
            .route(
                "/oauth/token",
                post(move |body: String| async move {
                    let refresh = body
                        .split('&')
                        .find_map(|kv| kv.strip_prefix("refresh_token="))
                        .unwrap()
                        .to_string();
                    let first_use = tokens.spent.lock().insert(refresh);
                    tokens.exchanges.send_modify(|n| *n += 1);
                    let mut open = tokens.open.subscribe();
                    open.wait_for(|o| *o).await.unwrap();
                    let (status, answer) = if tokens.fails {
                        (500, json!({"error": "server_error"}))
                    } else if !first_use {
                        (400, json!({"error": "invalid_grant"}))
                    } else {
                        let pair = json!({"access_token": "new-at", "refresh_token": "new-rt",
                            "expires_in": 3600});
                        (200, pair)
                    };
                    (StatusCode::from_u16(status).unwrap(), axum::Json(answer))
                }),
            )
            .route(
                "/backend-api/ps/mcp",
                post(move |headers: HeaderMap| async move {
                    let auth = headers[header::AUTHORIZATION].to_str().unwrap();
                    sound.served.lock().push(auth.to_string());
                    let voices = json!([{"voice_id": "voice_calm", "description": "Calm"}]);
                    let answer = json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [],
                        "structuredContent": {"source": "voicecaster", "total": 1, "voices": voices}}});
                    axum::Json(answer)
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, provider)
    }

    fn exchanges(&self) -> usize {
        *self.exchanges.borrow()
    }

    fn served(&self) -> Vec<String> {
        self.served.lock().clone()
    }
}

async fn reached(count: &watch::Sender<usize>, n: usize) {
    let mut count = count.subscribe();
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        count.wait_for(|c| *c >= n),
    )
    .await
    .expect("the refresh was never asked for")
    .unwrap();
}

/// A router with one Codex account, whose access token expires in a minute:
/// soon enough to be refreshed first, and valid until then.
async fn codex(provider: &str) -> Harness {
    let h = sound().await;
    update(&h, |c| {
        c.pollers.openai_base_url = provider.to_string();
        c.signin.codex = Some(SigninProviderConfig {
            token_url: Some(format!("{provider}/oauth/token")),
            ..Default::default()
        });
        c.accounts.push(
            serde_json::from_value(
                json!({"id": CX, "provider": "codex", "http_oauth_enabled": true}),
            )
            .unwrap(),
        );
    });
    let s = &h.services;
    let codex = SubscriptionProvider::Codex;
    s.db.upsert_account(CX, codex, CX, "active").unwrap();
    let old = OAuthCredential {
        access_token: "old-at".into(),
        refresh_token: Some("old-rt".into()),
        expires_at: Some(Utc::now() + Duration::seconds(60)),
        ..Default::default()
    };
    pill_router_acp::store_vault_credential(&s.db, &s.vault, CX, &old).unwrap();
    let quota = pill_router_core::quota::AccountQuota::new(CX, codex, s.pool.now());
    s.pool.quotas().upsert(quota);
    h
}

fn stored(h: &Harness) -> (String, String) {
    let s = &h.services;
    let codex = SubscriptionProvider::Codex;
    let c = pill_router_acp::credentials::load_vault_credential(&s.db, &s.vault, codex, CX)
        .unwrap()
        .unwrap();
    let refresh = c.refresh_token.unwrap().expose().to_string();
    (c.access_token.expose().to_string(), refresh)
}

async fn voices(h: &Harness) -> Value {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "list_voices", "arguments": {}}});
    let r = send(&h.app, json_req("POST", MCP, body, &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    r.body["result"]["structuredContent"].clone()
}

/// The refresh that `provider` holds is stored though nobody waits for it, and
/// the next call uses it.
async fn the_refresh_is_kept(h: &Harness, provider: &Provider) {
    assert_eq!(stored(h), ("old-at".into(), "old-rt".into()));
    assert!(provider.served().is_empty());
    provider.open.send_replace(true);
    let r = voices(h).await;
    assert_eq!(provider.exchanges(), 1, "{r}");
    assert_eq!(stored(h), ("new-at".into(), "new-rt".into()));
    assert_eq!(provider.served(), ["Bearer new-at"], "{r}");
}

#[tokio::test]
async fn a_client_that_hangs_up_during_a_refresh_keeps_the_new_token() {
    let (base, provider) = Provider::start(false).await;
    let h = codex(&base).await;
    tokio::select! {
        r = voices(&h) => panic!("ended before its refresh: {r}"),
        _ = reached(&provider.exchanges, 1) => {}
    }
    the_refresh_is_kept(&h, &provider).await;
}

#[tokio::test]
async fn a_call_out_of_time_during_a_refresh_keeps_the_new_token() {
    let (base, provider) = Provider::start(false).await;
    let h = codex(&base).await;
    let usual = h.services.config.current().sound.reply_wait_secs;
    update(&h, |c| c.sound.reply_wait_secs = 5);
    let r = voices(&h).await;
    assert_eq!(r["status"], "failed", "{r}");
    assert_eq!(r["error"]["code"], "unavailable", "{r}");
    assert_eq!(provider.exchanges(), 1);
    update(&h, |c| c.sound.reply_wait_secs = usual);
    the_refresh_is_kept(&h, &provider).await;
}

/// The router's own refresher, counting the callers that reached it.
struct Counted {
    refresher: Arc<dyn CredentialRefresher>,
    callers: watch::Sender<usize>,
}

#[async_trait::async_trait]
impl CredentialRefresher for Counted {
    async fn fresh(&self, id: &str) -> CoreResult<OAuthCredential> {
        self.callers.send_modify(|n| *n += 1);
        self.refresher.fresh(id).await
    }

    async fn refresh_after_unauthorized(
        &self,
        id: &str,
        rejected: &str,
    ) -> CoreResult<OAuthCredential> {
        self.refresher
            .refresh_after_unauthorized(id, rejected)
            .await
    }
}

/// Clients that hung up while they waited for a refresh send none of their
/// own once it failed.
#[tokio::test]
async fn clients_that_hung_up_behind_a_failed_refresh_send_none() {
    let (base, provider) = Provider::start(true).await;
    let h = codex(&base).await;
    let counted = Arc::new(Counted {
        refresher: h.services.proxy.refresher().unwrap(),
        callers: watch::Sender::new(0),
    });
    h.services.proxy.set_refresher(Some(counted.clone()));
    // One after the other: the voice list is read by one caller at a time.
    for n in 1..=4 {
        tokio::select! {
            r = voices(&h) => panic!("ended before the refresh: {r}"),
            _ = async {
                reached(&counted.callers, n).await;
                reached(&provider.exchanges, 1).await;
            } => {}
        }
    }
    assert_eq!(provider.exchanges(), 1);
    provider.open.send_replace(true);
    // Its own refresh fails too; the stored token is still valid.
    let r = voices(&h).await;
    assert_eq!(provider.exchanges(), 2, "{r}");
    assert_eq!(provider.served(), ["Bearer old-at"], "{r}");
    assert_eq!(stored(&h), ("old-at".into(), "old-rt".into()));
}
