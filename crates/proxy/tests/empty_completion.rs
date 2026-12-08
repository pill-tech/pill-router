//! Empty completions: a target whose stream ends without output is skipped
//! without a lock or a strike, never retried warm, and a request stops after
//! `MAX_EMPTY_COMPLETION_ATTEMPTS` of them with a non-retryable `502`.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use futures::StreamExt;
use pill_router_core::routing::AffinityDecision;
use pill_router_core::usage::ErrorProvenance;
use pill_router_core::{AccountConfig, OAuthCredential, SubscriptionProvider};
use pill_router_proxy::engine::MAX_EMPTY_COMPLETION_ATTEMPTS;
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ExecContext, ExecError, StreamEvent, SubscriptionBackend,
    Usage,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

const OPUS: &str = "claude-opus-5-5";
const ACCOUNTS: [&str; 4] = ["a", "b", "c", "d"];

/// An Anthropic stream that starts and stops without any output.
const EMPTY_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":1}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

fn token(acct: &str) -> String {
    format!("at-empty-acct-{acct}-0001")
}

/// Claude `/v1/messages` mock: the accounts in `empty` answer an empty
/// stream, the others a text stream naming the account.
#[derive(Clone, Default)]
struct Upstream {
    empty: Arc<Mutex<HashSet<String>>>,
    hits: Arc<Mutex<Vec<String>>>,
}

impl Upstream {
    fn set_empty(&self, accts: &[&str]) {
        let mut e = self.empty.lock().unwrap();
        e.clear();
        e.extend(accts.iter().map(|a| a.to_string()));
    }

    fn hits(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }

    async fn spawn(&self) -> String {
        let up = self.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move |h: HeaderMap, _b: Bytes| {
                let up = up.clone();
                async move {
                    let bearer = h["authorization"]
                        .to_str()
                        .unwrap()
                        .trim_start_matches("Bearer ")
                        .to_string();
                    let acct = ACCOUNTS
                        .into_iter()
                        .find(|a| token(a) == bearer)
                        .expect("known account");
                    up.hits.lock().unwrap().push(acct.to_string());
                    if up.empty.lock().unwrap().contains(acct) {
                        sse(EMPTY_SSE)
                    } else {
                        sse(anthropic_text_sse(&format!("from {acct}")))
                    }
                }
            }),
        );
        spawn(app).await
    }
}

/// An Anthropic API provider that answers every request with an empty stream.
async fn api_mock() -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let r = rec.clone();
            move |h: HeaderMap, b: Bytes| async move {
                r.record(&h, &b);
                sse(EMPTY_SSE)
            }
        }),
    );
    (spawn(app).await, rec)
}

/// Four HTTP OAuth Claude accounts in priority order, then an API tier.
fn oauth_harness(base: &str, api: &str) -> Harness {
    let mut toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{base}"
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{api}"
        "#
    );
    for id in ACCOUNTS {
        toml.push_str(&format!(
            r#"
        [[accounts]]
        id = "{id}"
        provider = "claude_code"
        http_oauth_enabled = true
        "#
        ));
    }
    toml.push_str(&format!(
        r#"
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["an"] }}
        "#
    ));
    let h = Harness::new(&toml);
    h.add_key("an", "sk-test-an-000000001");
    for id in ACCOUNTS {
        h.db.upsert_account(id, SubscriptionProvider::ClaudeCode, "", "active")
            .unwrap();
        let cred = OAuthCredential {
            access_token: token(id).into(),
            ..Default::default()
        };
        h.db.set_account_credential(&h.vault, id, &cred.to_secret(), None)
            .unwrap();
    }
    h
}

async fn ask(h: &Harness, session: &str) -> (u16, HeaderMap, String) {
    let (status, headers, body) = h
        .post_with(
            "/v1/messages",
            json!({"model": OPUS, "max_tokens": 8, "stream": true,
                   "messages": [{"role": "user", "content": "hi"}]}),
            &[("x-claude-code-session-id", session)],
        )
        .await;
    (
        status.as_u16(),
        headers,
        String::from_utf8_lossy(&body).into_owned(),
    )
}

fn bound(h: &Harness, session: &str) -> Option<String> {
    h.router
        .affinity()
        .peek(OPUS, session, h.router.now(), chrono::Duration::hours(1))
}

/// No target was locked or given a transient strike.
fn assert_nothing_locked(h: &Harness, keys: &[String]) {
    let now = h.router.now();
    for k in keys {
        assert!(h.router.locks().get(k, now).is_none(), "{k} is locked");
        assert_eq!(h.router.locks().transient_streak(k), 0, "{k} has a strike");
    }
}

fn all_keys() -> Vec<String> {
    ACCOUNTS
        .iter()
        .map(|a| format!("acct:{a}"))
        .chain(["api:an".to_string()])
        .collect()
}

#[tokio::test]
async fn one_empty_completion_fails_over_without_locking_or_a_warm_retry() {
    let up = Upstream::default();
    let (api, api_rec) = api_mock().await;
    let h = oauth_harness(&up.spawn().await, &api);
    // pin the session to `a`
    let (st, _, body) = ask(&h, "s1").await;
    assert_eq!(st, 200);
    assert!(body.contains("from a"), "{body}");
    assert_eq!(bound(&h, "s1").as_deref(), Some("acct:a"));
    let cfg = h.state.config.current();
    assert!(matches!(
        h.router
            .plan_readonly(
                &cfg,
                OPUS,
                Some(&pill_router_core::routing::SessionKey {
                    value: "s1".into(),
                    source: pill_router_core::routing::SessionKeySource::Header,
                    field: "x-claude-code-session-id".into(),
                })
            )
            .unwrap()
            .affinity,
        AffinityDecision::Hit { ref target } if target == "acct:a"
    ));

    up.set_empty(&["a"]);
    let before = up.hits().len();
    let started = std::time::Instant::now();
    let (st, _, body) = ask(&h, "s1").await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from b"), "{body}");
    // the sticky lead is not retried (no wait on a lock) before `b`
    assert_eq!(up.hits()[before..], ["a".to_string(), "b".to_string()]);
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    assert_eq!(api_rec.count(), 0);
    // `a` stays healthy: no lock, no strike
    assert_nothing_locked(&h, &all_keys());
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        errors.iter().any(|e| e.target.as_deref() == Some("acct:a")
            && e.kind == "empty_completion"
            && e.provenance == ErrorProvenance::Upstream
            && e.message.contains("empty completion from upstream")),
        "{errors:?}"
    );
}

#[tokio::test]
async fn repeated_empty_completions_fail_fast_with_a_non_retryable_502() {
    let up = Upstream::default();
    let (api, api_rec) = api_mock().await;
    let h = oauth_harness(&up.spawn().await, &api);
    assert!(ask(&h, "s1").await.2.contains("from a"));
    assert_eq!(bound(&h, "s1").as_deref(), Some("acct:a"));

    up.set_empty(&ACCOUNTS);
    let before = up.hits().len();
    let (st, headers, body) = ask(&h, "s1").await;
    assert_eq!(st, 502, "{body}");
    assert_eq!(headers["x-should-retry"], "false");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["type"], "error");
    assert_eq!(v["error"]["type"], "api_error");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("empty completion"),
        "{body}"
    );
    // exactly two upstream calls: c, d and the API tier are never tried
    assert_eq!(MAX_EMPTY_COMPLETION_ATTEMPTS, 2);
    assert_eq!(up.hits()[before..], ["a".to_string(), "b".to_string()]);
    assert_eq!(api_rec.count(), 0);
    assert_nothing_locked(&h, &all_keys());
    // the session stays where it was
    assert_eq!(bound(&h, "s1").as_deref(), Some("acct:a"));
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        errors.iter().any(|e| e.target.is_none()
            && e.status == Some(502)
            && e.kind == "empty_completion"
            && e.provenance == ErrorProvenance::Upstream),
        "{errors:?}"
    );
    assert!(!errors.iter().any(|e| e.kind == "all_targets_failed"));

    // a new conversation is capped the same way
    let before = up.hits().len();
    let (st, headers, _) = ask(&h, "fresh").await;
    assert_eq!(st, 502);
    assert_eq!(headers["x-should-retry"], "false");
    assert_eq!(up.hits().len() - before, MAX_EMPTY_COMPLETION_ATTEMPTS);
    assert_eq!(api_rec.count(), 0);
    assert_nothing_locked(&h, &all_keys());
}

/// Harness backend: accounts in `empty` finish without output, the others
/// stream text naming the account.
#[derive(Clone, Default)]
struct AcpBackend {
    empty: Arc<Mutex<HashSet<String>>>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl AcpBackend {
    fn with_empty(accts: &[&str]) -> Self {
        let b = Self::default();
        b.empty
            .lock()
            .unwrap()
            .extend(accts.iter().map(|a| a.to_string()));
        b
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl SubscriptionBackend for AcpBackend {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.calls.lock().unwrap().push(account.id.clone());
        let start = Ok(StreamEvent::MessageStart {
            id: None,
            model: None,
        });
        let stop = Ok(StreamEvent::Stop {
            reason: "end_turn".into(),
        });
        let evs: Vec<Result<StreamEvent, ExecError>> =
            if self.empty.lock().unwrap().contains(&account.id) {
                vec![start, stop]
            } else {
                vec![
                    start,
                    Ok(StreamEvent::TextDelta {
                        text: format!("via acp {}", account.id),
                    }),
                    Ok(StreamEvent::Usage {
                        usage: Usage {
                            input_tokens: 4,
                            output_tokens: 3,
                            ..Default::default()
                        },
                    }),
                    stop,
                ]
            };
        Ok(futures::stream::iter(evs).boxed())
    }
}

/// Four harness (ACP) Claude accounts in priority order, then an API tier.
fn acp_harness(api: &str, backend: AcpBackend) -> Harness {
    let mut toml = format!(
        r#"
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{api}"
        "#
    );
    for id in ACCOUNTS {
        toml.push_str(&format!(
            r#"
        [[accounts]]
        id = "{id}"
        provider = "claude_code"
        "#
        ));
    }
    toml.push_str(&format!(
        r#"
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["an"] }}
        "#
    ));
    let h = Harness::with(
        &toml,
        HarnessOpts {
            backend: Some(Arc::new(backend)),
            ..Default::default()
        },
    );
    h.add_key("an", "sk-test-an-000000001");
    h
}

async fn chat(h: &Harness) -> (u16, HeaderMap, String) {
    let (status, headers, body) = h
        .post_with(
            "/v1/chat/completions",
            json!({"model": OPUS, "stream": true,
                   "messages": [{"role": "user", "content": "hi"}]}),
            &[("x-session-id", "acp-1")],
        )
        .await;
    (
        status.as_u16(),
        headers,
        String::from_utf8_lossy(&body).into_owned(),
    )
}

#[tokio::test]
async fn harness_empty_completion_fails_over_without_locking() {
    let (api, api_rec) = api_mock().await;
    let backend = AcpBackend::with_empty(&["a"]);
    let h = acp_harness(&api, backend.clone());
    let (st, _, body) = chat(&h).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("via acp b"), "{body}");
    assert_eq!(backend.calls(), ["a", "b"]);
    assert_eq!(api_rec.count(), 0);
    assert_nothing_locked(&h, &all_keys());
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        errors.iter().any(|e| e.target.as_deref() == Some("acct:a")
            && e.kind == "empty_completion"
            && e.message.contains("empty completion from harness")),
        "{errors:?}"
    );
}

#[tokio::test]
async fn repeated_harness_empty_completions_fail_fast_with_a_non_retryable_502() {
    let (api, api_rec) = api_mock().await;
    let backend = AcpBackend::with_empty(&ACCOUNTS);
    let h = acp_harness(&api, backend.clone());
    let (st, headers, body) = chat(&h).await;
    assert_eq!(st, 502, "{body}");
    assert_eq!(headers["x-should-retry"], "false");
    // OpenAI-dialect error body for a chat-completions client
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["type"], "api_error");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("empty completion"),
        "{body}"
    );
    assert_eq!(backend.calls(), ["a", "b"]);
    assert_eq!(api_rec.count(), 0);
    assert_nothing_locked(&h, &all_keys());
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        errors.iter().any(|e| e.target.is_none()
            && e.status == Some(502)
            && e.kind == "empty_completion"
            && e.provenance == ErrorProvenance::Upstream),
        "{errors:?}"
    );
}
