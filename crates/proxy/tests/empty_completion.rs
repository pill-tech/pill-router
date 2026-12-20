//! Empty completions: a target whose stream ends without output is skipped
//! without a lock or a strike, never retried warm, and a request stops after
//! `MAX_EMPTY_COMPLETION_ATTEMPTS` of them, or once every target it tried
//! ran empty (however few), with a non-retryable `502`.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use futures::StreamExt;
use pill_router_core::ClientFamily;
use pill_router_core::routing::{AffinityDecision, SessionKeySource, session_hash};
use pill_router_core::usage::ErrorProvenance;
use pill_router_core::{AccountConfig, OAuthCredential, SubscriptionProvider};
use pill_router_proxy::engine::MAX_EMPTY_COMPLETION_ATTEMPTS;
use pill_router_proxy::{
    BreakerState, CanonicalRequest, CanonicalStream, CreditWarningKind, ExecContext, ExecError,
    ProviderHealth, StreamEvent, SubscriptionBackend, Usage,
};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};

const OPUS: &str = "claude-opus-5-5";
const ACCOUNTS: [&str; 4] = ["a", "b", "c", "d"];

/// An Anthropic stream that starts and stops without any output.
const EMPTY_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":1}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// A content-free policy refusal: no blocks, `stop_reason: "refusal"`.
const REFUSAL_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":5}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"},\"usage\":{\"output_tokens\":0}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// A genuine empty turn: `end_turn` with zero output tokens.
const EMPTY_END_TURN_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":5}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":0}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// A `max_tokens` truncation that spent one output token but streamed no
/// content (a hidden reasoning token, or a `max_tokens: 1` probe).
const MAX_TOKENS_SPENT_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":5}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// Omitted thinking cut at `max_tokens`: an empty thinking block whose only
/// payload is its signature.
const OMITTED_THINKING_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":3}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"EqQBCkgIBRABGAIiQOmitted\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":32000}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// `max_tokens` with zero output tokens: still an empty completion.
const MAX_TOKENS_ZERO_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":5}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":0}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// `max_tokens` with no usage reported at all: still an empty completion.
const MAX_TOKENS_NO_USAGE_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// `end_turn` that reports an output token but streamed nothing.
const END_TURN_SPENT_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":5}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// Chat Completions `length` stop after one hidden output token.
const CHAT_LENGTH_SPENT_SSE: &str = "data: {\"id\":\"c\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\ndata: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: {\"id\":\"c\",\"choices\":[],\"usage\":{\"prompt_tokens\":16,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";

/// Chat Completions `length` stop with zero output tokens.
const CHAT_LENGTH_ZERO_SSE: &str = "data: {\"id\":\"c\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\ndata: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: {\"id\":\"c\",\"choices\":[],\"usage\":{\"prompt_tokens\":16,\"completion_tokens\":0}}\n\ndata: [DONE]\n\n";

/// Chat Completions refusal carried in `delta.refusal`.
const CHAT_REFUSAL_SSE: &str = "data: {\"id\":\"c\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"refusal\":\"I can't help with that.\"}}]}\n\ndata: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

/// Chat Completions reply whose only output is encrypted reasoning.
const CHAT_ENCRYPTED_REASONING_SSE: &str = "data: {\"id\":\"c\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_details\":[{\"type\":\"reasoning.encrypted\",\"data\":\"gAAAAB\"}]}}]}\n\ndata: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

/// Gemini behind Chat Completions: only a signed empty part (an encrypted
/// `google-gemini-v1` thought signature), no content.
const CHAT_GEMINI_SIGNATURE_ONLY_SSE: &str = "data: {\"id\":\"c\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\",\"reasoning_details\":[{\"type\":\"reasoning.encrypted\",\"data\":\"EtcMsignature\",\"format\":\"google-gemini-v1\",\"index\":0}]}}]}\n\ndata: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"id\":\"c\",\"choices\":[],\"usage\":{\"prompt_tokens\":16,\"completion_tokens\":812}}\n\ndata: [DONE]\n\n";

/// The same signed Gemini part beside a real answer.
const CHAT_GEMINI_SIGNED_ANSWER_SSE: &str = "data: {\"id\":\"c\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\",\"reasoning_details\":[{\"type\":\"reasoning.encrypted\",\"data\":\"EtcMsignature\",\"format\":\"google-gemini-v1\",\"index\":0}]}}]}\n\ndata: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

fn token(acct: &str) -> String {
    format!("at-empty-acct-{acct}-0001")
}

/// Claude `/v1/messages` mock: the accounts in `empty` answer an empty
/// stream, the others a text stream naming the account.
#[derive(Clone, Default)]
struct Upstream {
    empty: Arc<Mutex<HashSet<String>>>,
    /// Accounts that answer with a content-free policy refusal.
    refuse: Arc<Mutex<HashSet<String>>>,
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
                    } else if up.refuse.lock().unwrap().contains(acct) {
                        sse(REFUSAL_SSE)
                    } else {
                        sse(anthropic_text_sse(&format!("from {acct}")))
                    }
                }
            }),
        );
        spawn(app).await
    }
}

/// How a mock API provider answers every request (an Anthropic body, or any
/// raw SSE body with [`ApiReply::Raw`]).
#[derive(Clone, Copy)]
enum ApiReply {
    /// A `200 text/html` page: not an API response at all.
    Html,
    /// A `200 application/json` object that is not an API response either.
    JsonOk,
    /// A well-formed stream with no output.
    Empty,
    /// A normal text stream naming the provider.
    Good(&'static str),
    /// A content-free policy refusal (`stop_reason: "refusal"`).
    Refusal,
    /// A well-formed `end_turn` stream with no output, sent with an
    /// upstream request id header.
    EmptyWithId(&'static str),
    /// This exact SSE body.
    Raw(&'static str),
    /// A `429` rate limit naming a `Retry-After` of this many seconds.
    RateLimited(u64),
}

/// Serves `reply` on the Anthropic (`/v1/messages`), OpenAI Chat Completions
/// (`/v1/chat/completions`) and OpenAI Responses (`/responses`) paths.
async fn api_with(reply: ApiReply) -> (String, Recorder) {
    let rec = Recorder::default();
    let handler = post({
        let r = rec.clone();
        move |h: HeaderMap, b: Bytes| async move {
            r.record(&h, &b);
            match reply {
                ApiReply::Html => chunked(
                    vec!["<!doctype html><html><body>Sign in</body></html>".into()],
                    Some("text/html"),
                ),
                ApiReply::JsonOk => json_resp(200, json!({"status": "ok"})),
                ApiReply::Empty => sse(EMPTY_SSE),
                ApiReply::Good(name) => sse(anthropic_text_sse(&format!("from {name}"))),
                ApiReply::Refusal => sse(REFUSAL_SSE),
                ApiReply::EmptyWithId(id) => {
                    let mut r = sse(EMPTY_END_TURN_SSE);
                    r.headers_mut().insert("request-id", id.parse().unwrap());
                    r
                }
                ApiReply::Raw(body) => sse(body),
                ApiReply::RateLimited(secs) => {
                    let mut r = json_resp(
                        429,
                        json!({"type": "error", "error": {"type": "rate_limit_error",
                               "message": "rate limited"}}),
                    );
                    r.headers_mut()
                        .insert("retry-after", secs.to_string().parse().unwrap());
                    r
                }
            }
        }
    });
    let app = Router::new()
        .route("/v1/messages", handler.clone())
        .route("/v1/chat/completions", handler.clone())
        .route("/responses", handler);
    (spawn(app).await, rec)
}

/// An Anthropic API provider that answers every request with an empty stream.
async fn api_mock() -> (String, Recorder) {
    api_with(ApiReply::Empty).await
}

fn health(h: &Harness, id: &str) -> ProviderHealth {
    h.state
        .pool
        .status(&h.state.config.current())
        .into_iter()
        .find(|p| p.id == id)
        .expect("provider")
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
        .chain(["api:an".to_string(), format!("api:an:{OPUS}")])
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
    let (st, _, body) = ask(&h, "s1").await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from b"), "{body}");
    // the sticky lead is not retried (no wait on a lock) before `b`
    assert_eq!(up.hits()[before..], ["a".to_string(), "b".to_string()]);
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

/// Every `empty_completion` row names the request's client family and
/// session key source (a Codex CLI keying its session in the body), never
/// its User-Agent or session key.
#[tokio::test]
async fn empty_completion_rows_name_the_client() {
    let up = Upstream::default();
    let (api, _) = api_mock().await;
    let h = oauth_harness(&up.spawn().await, &api);
    up.set_empty(&ACCOUNTS);
    let (st, _, body) = h
        .post_with(
            "/v1/messages",
            json!({"model": OPUS, "max_tokens": 8, "stream": true,
                   "prompt_cache_key": "conversation-key-2",
                   "messages": [{"role": "user", "content": "hi"}]}),
            &[("user-agent", "codex_cli_rs/0.179.0 (Linux; x86_64) xterm")],
        )
        .await;
    assert_eq!(st.as_u16(), 502, "{}", String::from_utf8_lossy(&body));
    let rows: Vec<_> =
        h.db.recent_errors(50)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "empty_completion")
            .collect();
    assert!(rows.iter().any(|e| e.target.is_none()), "{rows:?}");
    for e in &rows {
        assert_eq!(e.client, Some(ClientFamily::CodexCli), "{e:?}");
        assert_eq!(e.session_source, Some(SessionKeySource::Body), "{e:?}");
    }
    let dump = format!("{rows:?}");
    assert!(!dump.contains("conversation-key-2"), "{dump}");
    assert!(!dump.contains("codex_cli_rs"), "{dump}");
}

/// The `empty completion from upstream` warning names its caller by the
/// first 12 hex characters of its session key's SHA-256 and its
/// User-Agent product token, so a client re-sending one request can be
/// attributed; nothing logged holds the raw session key or the rest of the
/// User-Agent.
#[tokio::test]
async fn the_empty_completion_warning_names_a_session_hash_and_client_product() {
    let (cap, _guard) = LogCapture::start();
    let up = Upstream::default();
    let (api, _) = api_mock().await;
    let h = oauth_harness(&up.spawn().await, &api);
    up.set_empty(&ACCOUNTS);
    let session = "raw-session-key-5c1e9a";
    let ua = "codex_cli_rs/0.179.0 (Mac OS 15.1.1; arm64) iTerm.app/3.5.10 (codex_exec; 0.179.0)";
    let (st, _, body) = h
        .post_with(
            "/v1/messages",
            json!({"model": OPUS, "max_tokens": 8, "stream": true,
                   "messages": [{"role": "user", "content": "hi"}]}),
            &[("user-agent", ua), ("x-session-id", session)],
        )
        .await;
    assert_eq!(st.as_u16(), 502, "{}", String::from_utf8_lossy(&body));
    let logs = cap.text();
    let warns: Vec<&str> = logs
        .lines()
        .filter(|l| l.contains("WARN") && l.contains("empty completion from upstream"))
        .collect();
    assert_eq!(warns.len(), MAX_EMPTY_COMPLETION_ATTEMPTS, "{logs}");
    let tag = format!("session={}", &session_hash(session)[..12]);
    for l in &warns {
        assert!(l.contains(&tag), "{l}");
        assert!(l.contains("client_product=\"codex_cli_rs/0.179.0\""), "{l}");
    }
    assert!(!logs.contains(session), "{logs}");
    for rest in ["Mac OS", "arm64", "iTerm.app", "codex_exec"] {
        assert!(!logs.contains(rest), "{rest} in {logs}");
    }
}

/// A harness empty completion is logged the same way: the session's hash
/// and only the User-Agent's product token.
#[tokio::test]
async fn the_harness_empty_completion_warning_names_a_session_hash() {
    let (cap, _guard) = LogCapture::start();
    let (api, _) = api_mock().await;
    let h = acp_harness(&api, AcpBackend::with_empty(&["a"]));
    let ua = "opencode/1.0.0 (linux; x64) bun/1.2";
    let (st, _, body) = h
        .post_with(
            "/v1/chat/completions",
            json!({"model": OPUS, "stream": true,
                   "messages": [{"role": "user", "content": "hi"}]}),
            &[("x-session-id", "acp-1"), ("user-agent", ua)],
        )
        .await;
    let body = String::from_utf8_lossy(&body);
    assert_eq!(st, 200, "{body}");
    let logs = cap.text();
    let warn = logs
        .lines()
        .find(|l| l.contains("WARN") && l.contains("empty completion from harness"))
        .unwrap_or_else(|| panic!("no warning in {logs}"));
    assert!(
        warn.contains(&format!("session={}", &session_hash("acp-1")[..12])),
        "{warn}"
    );
    assert!(warn.contains("client_product=\"opencode/1.0.0\""), "{warn}");
    // neither the raw session key nor the rest of the User-Agent, anywhere
    assert!(!logs.contains("acp-1"), "{logs}");
    for rest in [ua, "(linux; x64)", "bun/1.2"] {
        assert!(!logs.contains(rest), "{rest} in {logs}");
    }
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

/// The harness fails over past an empty account without a lock. Its
/// warning, for a request with no User-Agent or `originator` (as [`chat`]
/// sends), still names the session hash and logs `client_product="-"`.
#[tokio::test]
async fn harness_empty_completion_fails_over_without_locking() {
    let (cap, _guard) = LogCapture::start();
    let (api, api_rec) = api_mock().await;
    let backend = AcpBackend::with_empty(&["a"]);
    let h = acp_harness(&api, backend.clone());
    let (st, _, body) = chat(&h).await;
    assert_eq!(st, 200, "{body}");
    let logs = cap.text();
    let warn = logs
        .lines()
        .find(|l| l.contains("WARN") && l.contains("empty completion from harness"))
        .unwrap_or_else(|| panic!("no warning in {logs}"));
    assert!(
        warn.contains(&format!("session={}", &session_hash("acp-1")[..12])),
        "{warn}"
    );
    assert!(warn.contains("client_product=\"-\""), "{warn}");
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

#[tokio::test]
async fn a_2xx_body_that_is_not_an_api_response_is_a_transient_failure_not_an_empty_completion() {
    let (html, html_rec) = api_with(ApiReply::Html).await;
    let (empty, empty_rec) = api_with(ApiReply::Empty).await;
    let (good, good_rec) = api_with(ApiReply::Good("good")).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "html"
        dialect = "anthropic_messages"
        base_url = "{html}"
        priority = 0
        [[api_providers]]
        id = "empty"
        dialect = "anthropic_messages"
        base_url = "{empty}"
        priority = 1
        [[api_providers]]
        id = "good"
        dialect = "anthropic_messages"
        base_url = "{good}"
        priority = 2
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["html", "empty", "good"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (st, headers, body) = ask(&h, "html").await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from good"), "{body}");
    assert!(headers.get("x-should-retry").is_none());
    assert_eq!(
        (html_rec.count(), empty_rec.count(), good_rec.count()),
        (1, 1, 1)
    );
    let now = h.router.now();
    // the HTML page is a misbehaving target: its model is locked briefly and
    // takes a breaker failure (the provider itself is not locked)
    let html_key = format!("api:html:{OPUS}");
    let lock = h
        .router
        .locks()
        .get(&html_key, now)
        .expect("api:html model locked");
    assert_eq!(lock.kind, pill_router_core::routing::LockKind::Transient);
    assert_eq!(h.router.locks().transient_streak(&html_key), 1);
    assert!(h.router.locks().get("api:html", now).is_none());
    assert_eq!(health(&h, "html").consecutive_failures, 1);
    // the real empty completion is not the target's fault
    for k in ["api:empty".to_string(), format!("api:empty:{OPUS}")] {
        assert!(h.router.locks().get(&k, now).is_none(), "{k}");
        assert_eq!(h.router.locks().transient_streak(&k), 0, "{k}");
    }
    assert_eq!(health(&h, "empty").consecutive_failures, 0);
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e.target.as_deref() == Some("api:html")
                && e.kind == "transient"
                && e.message.contains("not an API response")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.target.as_deref() == Some("api:empty") && e.kind == "empty_completion"),
        "{errors:?}"
    );
    assert!(!errors.iter().any(|e| e.status == Some(502)), "{errors:?}");
}

#[tokio::test]
async fn empty_completions_are_counted_across_tiers() {
    let up = Upstream::default();
    up.set_empty(&["a"]);
    let (e, e_rec) = api_with(ApiReply::Empty).await;
    let (g, g_rec) = api_with(ApiReply::Good("g")).await;
    let base = up.spawn().await;
    let toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{base}"
        [[accounts]]
        id = "a"
        provider = "claude_code"
        http_oauth_enabled = true
        [[api_providers]]
        id = "e"
        dialect = "anthropic_messages"
        base_url = "{e}"
        [[api_providers]]
        id = "g"
        dialect = "anthropic_messages"
        base_url = "{g}"
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["e"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["g"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.db.upsert_account("a", SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: token("a").into(),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "a", &cred.to_secret(), None)
        .unwrap();
    let (st, headers, body) = ask(&h, "cross").await;
    assert_eq!(st, 502, "{body}");
    assert_eq!(headers["x-should-retry"], "false");
    // one empty from the subscription tier, one from the first API tier
    assert_eq!(up.hits(), ["a".to_string()]);
    assert_eq!((e_rec.count(), g_rec.count()), (1, 0));
    let now = h.router.now();
    for k in [
        "acct:a".to_string(),
        "api:e".to_string(),
        "api:g".to_string(),
        format!("api:e:{OPUS}"),
        format!("api:g:{OPUS}"),
    ] {
        assert!(h.router.locks().get(&k, now).is_none(), "{k} is locked");
        assert_eq!(h.router.locks().transient_streak(&k), 0, "{k}");
    }
    assert_eq!(health(&h, "e").consecutive_failures, 0);
}

#[tokio::test]
async fn an_api_empty_completion_moves_to_the_next_provider_without_trying_more_keys() {
    let (e, e_rec) = api_with(ApiReply::Empty).await;
    let (g, g_rec) = api_with(ApiReply::Good("g")).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "e"
        dialect = "anthropic_messages"
        base_url = "{e}"
        [[api_providers]]
        id = "g"
        dialect = "anthropic_messages"
        base_url = "{g}"
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["e"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["g"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("e", "sk-test-e-000000001");
    h.add_key("e", "sk-test-e-000000002");
    let (st, _, body) = ask(&h, "keys").await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from g"), "{body}");
    // the second key of `e` is never tried
    assert_eq!((e_rec.count(), g_rec.count()), (1, 1));
    let now = h.router.now();
    for k in ["api:e".to_string(), format!("api:e:{OPUS}")] {
        assert!(h.router.locks().get(&k, now).is_none(), "{k}");
        assert_eq!(h.router.locks().transient_streak(&k), 0, "{k}");
    }
    // no breaker failure, nothing left in flight, still admissible
    let he = health(&h, "e");
    assert_eq!(he.breaker, BreakerState::Closed);
    assert_eq!(he.consecutive_failures, 0);
    assert_eq!(he.in_flight, 0);
    assert!(he.available, "{he:?}");
    let cfg = h.state.config.current();
    assert!(
        h.state
            .pool
            .admit(cfg.api_provider("e").unwrap(), OPUS, 0.0)
            .is_ok()
    );
}

/// The final answer once every target tried ran empty: a `502 api_error`
/// with `x-should-retry: false` and no `Retry-After`, and the ledger's
/// terminal row is the cap's (`empty_completion`, 502, no target), never
/// `all_targets_failed`.
fn assert_empty_502(h: &Harness, st: u16, headers: &HeaderMap, body: &str) {
    assert_eq!(st, 502, "{body}");
    assert_eq!(headers["x-should-retry"], "false", "{body}");
    assert!(headers.get("retry-after").is_none(), "{headers:?}");
    assert!(headers.get("retry-after-ms").is_none(), "{headers:?}");
    let v: Value = serde_json::from_str(body).unwrap();
    assert_eq!(v["error"]["type"], "api_error", "{body}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("empty completion"),
        "{body}"
    );
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        errors.iter().any(|e| e.target.is_none()
            && e.status == Some(502)
            && e.kind == "empty_completion"
            && e.provenance == ErrorProvenance::Upstream),
        "{errors:?}"
    );
    assert!(
        !errors.iter().any(|e| e.kind == "all_targets_failed"),
        "{errors:?}"
    );
}

/// One Anthropic API provider, the only target, answering `reply`.
async fn solo_api(reply: ApiReply) -> (Harness, Recorder) {
    let (solo, solo_rec) = api_with(reply).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "solo"
        dialect = "anthropic_messages"
        base_url = "{solo}"
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["solo"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("solo", "sk-test-solo-000000001");
    (h, solo_rec)
}

#[tokio::test]
async fn a_single_target_empty_completion_is_a_non_retryable_502() {
    let path = "/v1/messages";
    for stream in [true, false] {
        let (h, solo_rec) = solo_api(ApiReply::Empty).await;
        let (st, headers, body) = h.post(path, request(path, stream)).await;
        let body = String::from_utf8_lossy(&body).into_owned();
        assert_empty_502(&h, st.as_u16(), &headers, &body);
        assert!(
            body.contains("empty completion on 1 target (last: "),
            "stream={stream}: {body}"
        );
        assert_eq!(solo_rec.count(), 1, "stream={stream}");
        for k in ["api:solo".to_string(), format!("api:solo:{OPUS}")] {
            assert!(h.router.locks().get(&k, h.router.now()).is_none(), "{k}");
            assert_eq!(h.router.locks().transient_streak(&k), 0, "{k}");
        }
        let errors = h.db.recent_errors(20).unwrap();
        // The target's own row is still there, beside the terminal one.
        assert!(
            errors
                .iter()
                .any(|e| e.target.as_deref() == Some("api:solo")
                    && e.kind == "empty_completion"
                    && e.provenance == ErrorProvenance::Upstream),
            "stream={stream}: {errors:?}"
        );
        assert!(
            !errors.iter().any(|e| e.status == Some(503)),
            "stream={stream}: {errors:?}"
        );
    }
}

#[tokio::test]
async fn a_single_harness_account_that_runs_empty_is_a_non_retryable_502() {
    // A pool narrowed to one account: the others signed out, nothing else.
    let toml = format!(
        r#"
        [[accounts]]
        id = "a"
        provider = "claude_code"
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        "#
    );
    let path = "/v1/chat/completions";
    for stream in [true, false] {
        let backend = AcpBackend::with_empty(&["a"]);
        let h = Harness::with(
            &toml,
            HarnessOpts {
                backend: Some(Arc::new(backend.clone())),
                ..Default::default()
            },
        );
        let (st, headers, body) = h.post(path, request(path, stream)).await;
        let body = String::from_utf8_lossy(&body).into_owned();
        assert_empty_502(&h, st.as_u16(), &headers, &body);
        assert_eq!(backend.calls(), ["a"], "stream={stream}");
        assert_nothing_locked(&h, &["acct:a".to_string()]);
    }
}

#[tokio::test]
async fn an_empty_completion_beside_a_rate_limit_stays_a_retryable_503() {
    // Either order: one target ran empty, the other was rate limited.
    for empty_first in [true, false] {
        for stream in [true, false] {
            let (empty, empty_rec) = api_with(ApiReply::Empty).await;
            let (limited, limited_rec) = api_with(ApiReply::RateLimited(30)).await;
            let (p_empty, p_limited) = if empty_first { (0, 1) } else { (1, 0) };
            let toml = format!(
                r#"
                [[api_providers]]
                id = "empty"
                dialect = "anthropic_messages"
                base_url = "{empty}"
                priority = {p_empty}
                [[api_providers]]
                id = "limited"
                dialect = "anthropic_messages"
                base_url = "{limited}"
                priority = {p_limited}
                [[models]]
                model = "{OPUS}"
                [[models.tiers]]
                target = {{ kind = "api_provider_pool", providers = ["empty", "limited"] }}
                "#
            );
            let h = Harness::new(&toml);
            h.add_key("empty", "sk-test-empty-000000001");
            h.add_key("limited", "sk-test-limited-000000001");
            let path = "/v1/messages";
            let (st, headers, body) = h.post(path, request(path, stream)).await;
            let body = String::from_utf8_lossy(&body).into_owned();
            let case = format!("empty_first={empty_first} stream={stream}");
            assert_eq!(st.as_u16(), 503, "{case}: {body}");
            assert!(body.contains("every target failed"), "{case}: {body}");
            assert!(headers.get("x-should-retry").is_none(), "{case}");
            assert_eq!((empty_rec.count(), limited_rec.count()), (1, 1), "{case}");
            let errors = h.db.recent_errors(20).unwrap();
            assert!(
                errors.iter().any(|e| e.kind == "all_targets_failed"
                    && e.status == Some(503)
                    && e.provenance == ErrorProvenance::Upstream),
                "{case}: {errors:?}"
            );
            assert!(
                !errors.iter().any(|e| e.status == Some(502)),
                "{case}: {errors:?}"
            );
        }
    }
}

/// What [`ScriptedAcp`] answers on one call.
#[derive(Clone, Copy)]
enum Step {
    Text,
    Empty,
    /// A rate limit naming a retry this many milliseconds away: a short
    /// transient lock, so a sticky account waits it out and retries once.
    RateLimitedMs(i64),
}

/// Harness backend answering each call with the next scripted [`Step`]
/// (text once the script runs out).
#[derive(Clone, Default)]
struct ScriptedAcp {
    steps: Arc<Mutex<VecDeque<Step>>>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl ScriptedAcp {
    fn push(&self, steps: &[Step]) {
        self.steps.lock().unwrap().extend(steps.iter().copied());
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl SubscriptionBackend for ScriptedAcp {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.calls.lock().unwrap().push(account.id.clone());
        let step = self.steps.lock().unwrap().pop_front().unwrap_or(Step::Text);
        let start = Ok(StreamEvent::MessageStart {
            id: None,
            model: None,
        });
        let stop = Ok(StreamEvent::Stop {
            reason: "end_turn".into(),
        });
        let evs: Vec<Result<StreamEvent, ExecError>> = match step {
            Step::RateLimitedMs(ms) => {
                return Err(ExecError::RateLimited {
                    retry_at: Some(chrono::Utc::now() + chrono::Duration::milliseconds(ms)),
                });
            }
            Step::Empty => vec![start, stop],
            Step::Text => vec![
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
            ],
        };
        Ok(futures::stream::iter(evs).boxed())
    }
}

#[tokio::test]
async fn a_sticky_blip_retried_into_an_empty_completion_stays_a_retryable_503() {
    // A pool narrowed to one account, which this session is pinned to.
    let toml = format!(
        r#"
        [[accounts]]
        id = "a"
        provider = "claude_code"
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        "#
    );
    let backend = ScriptedAcp::default();
    let h = Harness::with(
        &toml,
        HarnessOpts {
            backend: Some(Arc::new(backend.clone())),
            ..Default::default()
        },
    );
    let (st, _, body) = chat(&h).await;
    assert_eq!(st, 200, "{body}");
    // The account fails fast on a short transient lock, is waited out and
    // retried once (it is sticky), then runs empty. Its first failure was
    // no empty completion, so the request is not all-empty: the retryable
    // every-target-failed 503, never the terminal empty-completion 502.
    backend.push(&[Step::RateLimitedMs(300), Step::Empty]);
    let (st, headers, body) = chat(&h).await;
    assert_eq!(st, 503, "{body}");
    assert!(body.contains("every target failed"), "{body}");
    assert!(headers.get("x-should-retry").is_none(), "{headers:?}");
    assert_eq!(backend.calls(), ["a", "a", "a"], "one warm retry");
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        errors.iter().any(|e| e.kind == "all_targets_failed"
            && e.status == Some(503)
            && e.provenance == ErrorProvenance::Upstream),
        "{errors:?}"
    );
    // The retry's own empty completion is still on the account's row.
    assert!(
        errors
            .iter()
            .any(|e| e.target.as_deref() == Some("acct:a") && e.kind == "empty_completion"),
        "{errors:?}"
    );
    assert!(
        !errors
            .iter()
            .any(|e| e.target.is_none() && e.kind == "empty_completion"),
        "{errors:?}"
    );
    assert!(!errors.iter().any(|e| e.status == Some(502)), "{errors:?}");
}

/// Neither the header nor the text of the out-of-credit `503` appears.
fn assert_no_credit_answer(headers: &HeaderMap, body: &str) {
    assert!(headers.get("x-pill-router-error").is_none(), "{headers:?}");
    assert!(
        headers.get("x-pill-router-upstream-status").is_none(),
        "{headers:?}"
    );
    assert!(!body.contains("upstream_credit_exhausted"), "{body}");
    assert!(!body.contains("out of credit"), "{body}");
}

#[tokio::test]
async fn running_empty_beside_a_provider_passed_over_out_of_credit_is_still_the_502() {
    let (broke, broke_rec) = api_with(ApiReply::Good("broke")).await;
    let (empty, empty_rec) = api_with(ApiReply::Empty).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "broke"
        dialect = "anthropic_messages"
        base_url = "{broke}"
        priority = 0
        [[api_providers]]
        id = "empty"
        dialect = "anthropic_messages"
        base_url = "{empty}"
        priority = 1
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "api_provider_pool", providers = ["broke", "empty"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("broke", "sk-test-broke-000000001");
    h.add_key("empty", "sk-test-empty-000000001");
    // `broke` is out of credit: its breaker is open, so it is passed over
    // and never tried.
    let cfg = h.state.config.current();
    let p = cfg.api_provider("broke").unwrap();
    let model = p.upstream_model(OPUS);
    h.state.pool.record_credit_warning(
        "broke",
        CreditWarningKind::Exhausted,
        model,
        "insufficient credit",
        Some(402),
    );
    h.state.pool.trip_credit_breaker(p, model, None);
    assert!(h.state.pool.credit_signal("broke", model).is_some());
    let path = "/v1/messages";
    for stream in [true, false] {
        let (st, headers, body) = h.post(path, request(path, stream)).await;
        let body = String::from_utf8_lossy(&body).into_owned();
        // The only target tried ran empty: the non-retryable 502 wins over
        // the retryable out-of-credit 503, which would only bring the same
        // request back to the same empty answer.
        assert_empty_502(&h, st.as_u16(), &headers, &body);
        assert_no_credit_answer(&headers, &body);
        assert!(
            body.contains("empty completion on 1 target (last: "),
            "stream={stream}: {body}"
        );
    }
    assert_eq!((broke_rec.count(), empty_rec.count()), (0, 2));
}

#[tokio::test]
async fn a_target_skipped_after_the_empty_one_never_names_its_skip_in_the_502() {
    let (empty, empty_rec) = api_with(ApiReply::EmptyWithId("req_01lone")).await;
    let (tripped, tripped_rec) = api_with(ApiReply::Good("tripped")).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "empty"
        dialect = "anthropic_messages"
        base_url = "{empty}"
        priority = 0
        [[api_providers]]
        id = "tripped"
        dialect = "anthropic_messages"
        base_url = "{tripped}"
        priority = 1
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "api_provider_pool", providers = ["empty", "tripped"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("empty", "sk-test-empty-000000001");
    h.add_key("tripped", "sk-test-tripped-000000001");
    // `tripped`'s breaker is open: the pool refuses it once `empty` has run
    // empty, and that refusal becomes the loop's last error.
    let cfg = h.state.config.current();
    let p = cfg.api_provider("tripped").unwrap();
    let model = p.upstream_model(OPUS);
    for _ in 0..p.breaker.failure_threshold.max(1) {
        h.state.pool.record_failure(p, model);
    }
    assert_eq!(
        h.state.pool.breaker_state("tripped", model),
        BreakerState::Open
    );
    let path = "/v1/messages";
    let (st, headers, body) = h.post(path, request(path, true)).await;
    let body = String::from_utf8_lossy(&body).into_owned();
    assert_empty_502(&h, st.as_u16(), &headers, &body);
    let v: Value = serde_json::from_str(&body).unwrap();
    let msg = v["error"]["message"].as_str().unwrap();
    // The 502 quotes the empty reply, never the skip after it.
    assert!(
        msg.contains("(last: empty completion from upstream (")
            && msg.ends_with("request_id=req_01lone))"),
        "{msg}"
    );
    for skip in ["skipped", "BREAKER_OPEN", "tripped"] {
        assert!(!msg.contains(skip), "{skip} in {msg}");
    }
    assert_eq!((empty_rec.count(), tripped_rec.count()), (1, 0));
}

#[tokio::test]
async fn non_api_json_2xx_bodies_are_transient_failures_in_every_dialect() {
    // Two non-API JSON bodies would be two "empty completions" (a 502) if
    // they were counted; as transient failures they let `good` answer.
    let (jsona, jsona_rec) = api_with(ApiReply::JsonOk).await;
    let (jsonr, jsonr_rec) = api_with(ApiReply::JsonOk).await;
    let (empty, empty_rec) = api_with(ApiReply::Empty).await;
    let (good, good_rec) = api_with(ApiReply::Good("good")).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "jsona"
        dialect = "anthropic_messages"
        base_url = "{jsona}"
        priority = 0
        [[api_providers]]
        id = "jsonr"
        dialect = "openai_responses"
        base_url = "{jsonr}"
        priority = 1
        [[api_providers]]
        id = "empty"
        dialect = "anthropic_messages"
        base_url = "{empty}"
        priority = 2
        [[api_providers]]
        id = "good"
        dialect = "anthropic_messages"
        base_url = "{good}"
        priority = 3
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["jsona", "jsonr", "empty", "good"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (st, headers, body) = ask(&h, "json").await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from good"), "{body}");
    assert!(headers.get("x-should-retry").is_none());
    assert_eq!(
        (
            jsona_rec.count(),
            jsonr_rec.count(),
            empty_rec.count(),
            good_rec.count()
        ),
        (1, 1, 1, 1)
    );
    let now = h.router.now();
    for id in ["jsona", "jsonr"] {
        let key = format!("api:{id}:{OPUS}");
        let lock = h.router.locks().get(&key, now).expect("locked");
        assert_eq!(
            lock.kind,
            pill_router_core::routing::LockKind::Transient,
            "{id}"
        );
        assert_eq!(h.router.locks().transient_streak(&key), 1, "{id}");
        assert_eq!(health(&h, id).consecutive_failures, 1, "{id}");
    }
    assert!(h.router.locks().get("api:empty", now).is_none());
    assert!(
        h.router
            .locks()
            .get(&format!("api:empty:{OPUS}"), now)
            .is_none()
    );
    assert_eq!(health(&h, "empty").consecutive_failures, 0);
    let errors = h.db.recent_errors(20).unwrap();
    for id in ["jsona", "jsonr"] {
        let key = format!("api:{id}");
        assert!(
            errors
                .iter()
                .any(|e| e.target.as_deref() == Some(key.as_str())
                    && e.kind == "transient"
                    && e.message.contains("not an API response")),
            "{id}: {errors:?}"
        );
        assert!(
            !errors
                .iter()
                .any(|e| e.target.as_deref() == Some(key.as_str()) && e.kind == "empty_completion"),
            "{id}: {errors:?}"
        );
    }
    assert!(!errors.iter().any(|e| e.status == Some(502)), "{errors:?}");
}

/// Two Anthropic API providers in priority order: `first` answers with
/// `reply`, `second` with a good stream.
async fn two_providers(reply: ApiReply) -> (Harness, Recorder, Recorder) {
    let (first, first_rec) = api_with(reply).await;
    let (second, second_rec) = api_with(ApiReply::Good("second")).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "first"
        dialect = "anthropic_messages"
        base_url = "{first}"
        priority = 0
        [[api_providers]]
        id = "second"
        dialect = "anthropic_messages"
        base_url = "{second}"
        priority = 1
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["first", "second"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("first", "sk-test-first-000000001");
    h.add_key("second", "sk-test-second-000000001");
    (h, first_rec, second_rec)
}

const PROMPT: &str = "prompt-marker-do-not-log";

fn request(path: &str, stream: bool) -> Value {
    match path {
        "/v1/responses" => json!({"model": OPUS, "stream": stream, "input": PROMPT}),
        "/v1/chat/completions" => json!({"model": OPUS, "stream": stream,
            "messages": [{"role": "user", "content": PROMPT}]}),
        _ => json!({"model": OPUS, "max_tokens": 8, "stream": stream,
            "messages": [{"role": "user", "content": PROMPT}]}),
    }
}

/// The final client-visible answer: the JSON body, or for a stream the
/// last SSE frame holding a stop reason / final status.
fn stop_of(path: &str, stream: bool, body: &[u8]) -> Value {
    if !stream {
        let v: Value = serde_json::from_slice(body).unwrap();
        return match path {
            "/v1/responses" => json!([v["status"], v["incomplete_details"]["reason"]]),
            "/v1/chat/completions" => v["choices"][0]["finish_reason"].clone(),
            _ => v["stop_reason"].clone(),
        };
    }
    let fs = frames(body);
    match path {
        "/v1/responses" => {
            // A refusal ends with `response.incomplete`, never `response.completed`.
            assert!(
                !fs.iter().any(|(_, v)| v["type"] == "response.completed"),
                "{fs:?}"
            );
            let done = fs
                .iter()
                .map(|(_, v)| v)
                .find(|v| v["type"] == "response.incomplete")
                .expect("final response event");
            json!([
                done["response"]["status"],
                done["response"]["incomplete_details"]["reason"]
            ])
        }
        "/v1/chat/completions" => fs
            .iter()
            .map(|(_, v)| &v["choices"][0]["finish_reason"])
            .find(|r| r.is_string())
            .cloned()
            .unwrap_or(Value::Null),
        _ => fs
            .iter()
            .map(|(_, v)| &v["delta"]["stop_reason"])
            .find(|r| r.is_string())
            .cloned()
            .unwrap_or(Value::Null),
    }
}

#[tokio::test]
async fn a_content_free_refusal_commits_on_the_first_target_in_every_dialect() {
    let cases = [
        ("/v1/messages", json!("refusal")),
        ("/v1/chat/completions", json!("content_filter")),
        ("/v1/responses", json!(["incomplete", "content_filter"])),
    ];
    for (path, want) in cases {
        for stream in [true, false] {
            let (h, first, second) = two_providers(ApiReply::Refusal).await;
            let (st, _, body) = h.post(path, request(path, stream)).await;
            let text = String::from_utf8_lossy(&body);
            assert_eq!(st.as_u16(), 200, "{path} stream={stream}: {text}");
            assert_eq!(
                stop_of(path, stream, &body),
                want,
                "{path} stream={stream}: {text}"
            );
            // no failover to a second target
            assert_eq!((first.count(), second.count()), (1, 0), "{path} {stream}");
            assert!(!text.contains("from second"), "{text}");
            let errors = h.db.recent_errors(20).unwrap();
            assert!(errors.is_empty(), "{path} stream={stream}: {errors:?}");
            for k in ["api:first".to_string(), format!("api:first:{OPUS}")] {
                assert!(h.router.locks().get(&k, h.router.now()).is_none(), "{k}");
                assert_eq!(h.router.locks().transient_streak(&k), 0, "{k}");
            }
        }
    }
}

#[tokio::test]
async fn a_passthrough_refusal_reaches_the_client_byte_for_byte() {
    let (h, first, second) = two_providers(ApiReply::Refusal).await;
    let (st, _, body) = h.post("/v1/messages", request("/v1/messages", true)).await;
    assert_eq!(st.as_u16(), 200);
    assert_eq!(String::from_utf8_lossy(&body), REFUSAL_SSE);
    assert_eq!((first.count(), second.count()), (1, 0));
}

#[tokio::test]
async fn empty_completions_carry_secret_free_diagnostics_into_events_and_the_502() {
    let (a, a_rec) = api_with(ApiReply::EmptyWithId("req_01first")).await;
    let (b, b_rec) = api_with(ApiReply::EmptyWithId("req_01second")).await;
    let (g, g_rec) = api_with(ApiReply::Good("good")).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "a"
        dialect = "anthropic_messages"
        base_url = "{a}"
        [[api_providers]]
        id = "b"
        dialect = "anthropic_messages"
        base_url = "{b}"
        [[api_providers]]
        id = "g"
        dialect = "anthropic_messages"
        base_url = "{g}"
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["a"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["b"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["g"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("a", "sk-test-secret-a-000000001");
    h.add_key("b", "sk-test-secret-b-000000001");
    let (st, headers, body) = h.post("/v1/messages", request("/v1/messages", true)).await;
    let text = String::from_utf8_lossy(&body).into_owned();
    // the genuine empty turn still fails fast after two targets
    assert_eq!(st.as_u16(), 502, "{text}");
    assert_eq!(headers["x-should-retry"], "false");
    assert_eq!((a_rec.count(), b_rec.count(), g_rec.count()), (1, 1, 0));
    let bytes = EMPTY_END_TURN_SSE.len();
    let v: Value = serde_json::from_str(&text).unwrap();
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(
        msg.contains(&format!(
            "(last: empty completion from upstream (stop_reason=end_turn, output_tokens=0, \
             body=sse, bytes={bytes}, request_id=req_01second))"
        )),
        "{msg}"
    );
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        errors.iter().any(|e| e.target.as_deref() == Some("api:a")
            && e.kind == "empty_completion"
            && e.message
                == format!(
                    "empty completion from upstream (stop_reason=end_turn, output_tokens=0, \
                     body=sse, bytes={bytes}, request_id=req_01first)"
                )),
        "{errors:?}"
    );
    for e in &errors {
        for secret in [PROMPT, "sk-test-secret", "Bearer", "x-api-key"] {
            assert!(!e.message.contains(secret), "{secret} in {e:?}");
        }
    }
    assert!(!text.contains(PROMPT) && !text.contains("sk-test-secret"));
}

#[tokio::test]
async fn a_non_api_2xx_body_names_its_shape_but_stays_transient() {
    let (html, _) = api_with(ApiReply::Html).await;
    let (good, _) = api_with(ApiReply::Good("good")).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "html"
        dialect = "anthropic_messages"
        base_url = "{html}"
        priority = 0
        [[api_providers]]
        id = "good"
        dialect = "anthropic_messages"
        base_url = "{good}"
        priority = 1
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["html", "good"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (st, _, body) = h.post("/v1/messages", request("/v1/messages", true)).await;
    assert_eq!(st.as_u16(), 200, "{}", String::from_utf8_lossy(&body));
    let errors = h.db.recent_errors(20).unwrap();
    let e = errors
        .iter()
        .find(|e| e.target.as_deref() == Some("api:html"))
        .expect("html error");
    assert_eq!(e.kind, "transient");
    assert!(
        e.message.starts_with(
            "upstream returned a 2xx body that is not an API response (body=unknown, bytes="
        ),
        "{e:?}"
    );
    assert!(!e.message.contains("Sign in"), "{e:?}");
    assert!(
        !errors.iter().any(|e| e.kind == "empty_completion"),
        "{errors:?}"
    );
}

/// Harness backend whose every account refuses without content.
struct RefusingBackend(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl SubscriptionBackend for RefusingBackend {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.0.lock().unwrap().push(account.id.clone());
        let evs: Vec<Result<StreamEvent, ExecError>> = vec![
            Ok(StreamEvent::MessageStart {
                id: None,
                model: None,
            }),
            Ok(StreamEvent::Stop {
                reason: "refusal".into(),
            }),
        ];
        Ok(futures::stream::iter(evs).boxed())
    }
}

#[tokio::test]
async fn a_harness_refusal_commits_on_the_first_account() {
    let (api, api_rec) = api_mock().await;
    let calls = Arc::new(Mutex::new(Vec::new()));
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
            "\n[[accounts]]\nid = \"{id}\"\nprovider = \"claude_code\"\n"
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
            backend: Some(Arc::new(RefusingBackend(calls.clone()))),
            ..Default::default()
        },
    );
    let (st, _, body) = chat(&h).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(
        stop_of("/v1/chat/completions", true, body.as_bytes()),
        "content_filter"
    );
    assert_eq!(*calls.lock().unwrap(), ["a"]);
    assert_eq!(api_rec.count(), 0);
    assert!(h.db.recent_errors(20).unwrap().is_empty());
}

#[tokio::test]
async fn harness_empty_completions_carry_their_stop_reason() {
    let (api, _) = api_mock().await;
    let backend = AcpBackend::with_empty(&["a"]);
    let h = acp_harness(&api, backend.clone());
    let (st, _, body) = chat(&h).await;
    assert_eq!(st, 200, "{body}");
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        errors.iter().any(|e| e.target.as_deref() == Some("acct:a")
            && e.message == "empty completion from harness (stop_reason=end_turn)"),
        "{errors:?}"
    );
}

#[tokio::test]
async fn an_oauth_account_refusal_commits_without_trying_another_account() {
    let up = Upstream::default();
    let (api, api_rec) = api_mock().await;
    let h = oauth_harness(&up.spawn().await, &api);
    up.refuse.lock().unwrap().insert("a".to_string());
    let (st, _, body) = ask(&h, "oauth-refusal").await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains(r#""stop_reason":"refusal""#), "{body}");
    // the incident's path: one account, no failover, no fake 502
    assert_eq!(up.hits(), ["a".to_string()]);
    assert_eq!(api_rec.count(), 0);
    assert_nothing_locked(&h, &all_keys());
    assert!(h.db.recent_errors(20).unwrap().is_empty());
    assert_eq!(bound(&h, "oauth-refusal").as_deref(), Some("acct:a"));
}

#[tokio::test]
async fn a_max_tokens_truncation_that_spent_tokens_commits_on_the_first_target() {
    let cases = [
        ("/v1/messages", json!("max_tokens")),
        ("/v1/chat/completions", json!("length")),
        ("/v1/responses", json!(["incomplete", "max_output_tokens"])),
    ];
    for reply in [MAX_TOKENS_SPENT_SSE, OMITTED_THINKING_SSE] {
        for (path, want) in &cases {
            for stream in [true, false] {
                let (h, first, second) = two_providers(ApiReply::Raw(reply)).await;
                let (st, headers, body) = h.post(path, request(path, stream)).await;
                let text = String::from_utf8_lossy(&body);
                assert_eq!(st.as_u16(), 200, "{path} stream={stream}: {text}");
                assert!(headers.get("x-should-retry").is_none());
                assert_eq!(
                    &stop_of(path, stream, &body),
                    want,
                    "{path} stream={stream}: {text}"
                );
                // no retry on a second target, no failure recorded
                assert_eq!((first.count(), second.count()), (1, 0), "{path} {stream}");
                assert!(!text.contains("from second"), "{text}");
                let errors = h.db.recent_errors(20).unwrap();
                assert!(errors.is_empty(), "{path} stream={stream}: {errors:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_passthrough_omitted_thinking_reply_reaches_the_client_byte_for_byte() {
    let (h, first, second) = two_providers(ApiReply::Raw(OMITTED_THINKING_SSE)).await;
    let (st, _, body) = h.post("/v1/messages", request("/v1/messages", true)).await;
    assert_eq!(st.as_u16(), 200);
    assert_eq!(String::from_utf8_lossy(&body), OMITTED_THINKING_SSE);
    assert_eq!((first.count(), second.count()), (1, 0));
}

#[tokio::test]
async fn content_free_stops_without_spent_tokens_still_fail_over_as_empty() {
    for reply in [
        MAX_TOKENS_ZERO_SSE,
        MAX_TOKENS_NO_USAGE_SSE,
        END_TURN_SPENT_SSE,
    ] {
        let (h, first, second) = two_providers(ApiReply::Raw(reply)).await;
        let (st, _, body) = h.post("/v1/messages", request("/v1/messages", true)).await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(st.as_u16(), 200, "{text}");
        assert!(text.contains("from second"), "{text}");
        assert_eq!((first.count(), second.count()), (1, 1), "{reply}");
        let errors = h.db.recent_errors(20).unwrap();
        assert!(
            errors
                .iter()
                .any(|e| e.target.as_deref() == Some("api:first") && e.kind == "empty_completion"),
            "{reply}: {errors:?}"
        );
    }
}

/// One OpenAI-compatible Chat Completions provider, the only target.
async fn solo_chat(reply: &'static str) -> (Harness, Recorder) {
    let (base, rec) = api_with(ApiReply::Raw(reply)).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "chat"
        dialect = "openai_chat"
        base_url = "{base}/v1"
        [[models]]
        model = "{OPUS}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["chat"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("chat", "sk-test-chat-000000001");
    (h, rec)
}

#[tokio::test]
async fn a_chat_length_stop_with_a_spent_token_is_a_200_not_a_502() {
    for stream in [true, false] {
        let path = "/v1/chat/completions";
        let (h, rec) = solo_chat(CHAT_LENGTH_SPENT_SSE).await;
        let (st, _, body) = h.post(path, request(path, stream)).await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(st.as_u16(), 200, "stream={stream}: {text}");
        assert_eq!(stop_of(path, stream, &body), json!("length"), "{text}");
        assert_eq!(rec.count(), 1);
        assert!(h.db.recent_errors(20).unwrap().is_empty());
    }
    // With no output token it is still an empty completion (the
    // non-retryable 502 on a single-target route).
    let (h, rec) = solo_chat(CHAT_LENGTH_ZERO_SSE).await;
    let (st, headers, body) = h
        .post(
            "/v1/chat/completions",
            request("/v1/chat/completions", true),
        )
        .await;
    assert_empty_502(&h, st.as_u16(), &headers, &String::from_utf8_lossy(&body));
    assert_eq!(rec.count(), 1);
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        errors.iter().any(|e| e.kind == "empty_completion"),
        "{errors:?}"
    );
}

#[tokio::test]
async fn chat_refusals_and_encrypted_reasoning_commit_on_the_only_target() {
    for (reply, want) in [
        (CHAT_REFUSAL_SSE, Some("I can't help with that.")),
        (CHAT_ENCRYPTED_REASONING_SSE, None),
    ] {
        for stream in [true, false] {
            let path = "/v1/chat/completions";
            let (h, rec) = solo_chat(reply).await;
            let (st, _, body) = h.post(path, request(path, stream)).await;
            let text = String::from_utf8_lossy(&body);
            assert_eq!(st.as_u16(), 200, "stream={stream}: {text}");
            if let Some(want) = want {
                assert!(text.contains(want), "stream={stream}: {text}");
            }
            assert_eq!(rec.count(), 1);
            let errors = h.db.recent_errors(20).unwrap();
            assert!(errors.is_empty(), "stream={stream}: {errors:?}");
        }
    }
}

#[tokio::test]
async fn a_gemini_signature_only_chat_reply_is_still_an_empty_completion() {
    let path = "/v1/chat/completions";
    let (h, rec) = solo_chat(CHAT_GEMINI_SIGNATURE_ONLY_SSE).await;
    let (st, headers, body) = h.post(path, request(path, true)).await;
    let text = String::from_utf8_lossy(&body);
    // A single-target route ends in the non-retryable 502, never an empty 200.
    assert_empty_502(&h, st.as_u16(), &headers, &text);
    assert_eq!(rec.count(), 1);
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e.target.as_deref() == Some("api:chat") && e.kind == "empty_completion"),
        "{errors:?}"
    );
    // The same signature beside a real answer, and a non-Gemini encrypted
    // entry, both commit.
    for reply in [CHAT_GEMINI_SIGNED_ANSWER_SSE, CHAT_ENCRYPTED_REASONING_SSE] {
        let (h, rec) = solo_chat(reply).await;
        let (st, _, body) = h.post(path, request(path, true)).await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(st.as_u16(), 200, "{text}");
        assert_eq!(rec.count(), 1);
        assert!(h.db.recent_errors(20).unwrap().is_empty(), "{text}");
        if reply == CHAT_GEMINI_SIGNED_ANSWER_SSE {
            assert!(text.contains("\"hi\""), "{text}");
        }
    }
}
