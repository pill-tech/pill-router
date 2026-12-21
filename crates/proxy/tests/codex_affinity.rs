//! Codex HTTP OAuth cache affinity: a Codex turn (`/responses`,
//! `/responses/compact`) forwards exactly Codex's identity, session and
//! window headers, and its `x-codex-turn-state` sticky-routing token is
//! returned to the client and echoed back only to the account that issued
//! it. API providers, other client dialects and web search never see it.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use common::*;
use pill_router_core::routing::{LockKind, account_key, extract_session_key};
use pill_router_core::{OAuthCredential, SubscriptionProvider};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A wildcard-routed Codex model: reaches every Codex account.
const WILD: &str = "gpt-7.1-codex";
const API_MODEL: &str = "gpt-6-astra";
const TURN: &str = "x-codex-turn-state";

/// The headers a Codex CLI turn carries, as Codex sends them.
const CLIENT_ALLOWED: &[(&str, &str)] = &[
    ("session-id", "thread-1"),
    ("session_id", "thread-1"),
    ("x-codex-window-id", "thread-1:0"),
    ("originator", "codex_exec"),
    ("version", "0.180.1"),
    ("user-agent", "codex_exec/0.180.1 (Linux 6.8; x86_64)"),
];

/// Codex headers (and an unrelated one) that must never travel upstream.
const CLIENT_DENIED: &[(&str, &str)] = &[
    ("thread-id", "thread-1"),
    ("x-client-request-id", "thread-1"),
    (
        "x-codex-turn-metadata",
        r#"{"session_id":"thread-1","turn_id":"turn-1"}"#,
    ),
    ("x-codex-beta-features", "remote_compaction_v2"),
    ("x-foo", "bar"),
];

/// What the router itself (and its HTTP client) may add to a Codex call.
const ROUTER_OWN: &[&str] = &[
    "authorization",
    "chatgpt-account-id",
    "content-type",
    "content-length",
    "accept",
    "accept-encoding",
    "host",
];

fn codex_sse(text: &str) -> String {
    format!(
        "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_codex\",\"status\":\"in_progress\",\"output\":[]}}}}\n\n\
event: response.output_item.added\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[]}}}}\n\n\
event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"{text}\"}}\n\n\
event: response.output_item.done\ndata: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text}\"}}]}}}}\n\n\
event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_codex\",\"status\":\"completed\",\"output\":[],\"usage\":{{\"input_tokens\":5,\"output_tokens\":2,\"total_tokens\":7}}}}}}\n\n"
    )
}

const COMPACT_REPLY: &str = r#"{"id":"cmp_1","object":"response.compaction","output":[{"type":"compaction","encrypted_content":"opaque"}],"usage":{"input_tokens":10,"output_tokens":2}}"#;

/// How one Codex account's upstream answers.
#[derive(Clone)]
struct Behavior {
    status: u16,
    /// The `x-codex-turn-state` it issues, if any.
    turn_state: Option<String>,
}

/// One Codex backend serving every account, told apart by
/// `chatgpt-account-id`. Each account answers per its [`Behavior`]
/// (default: 200 issuing `ts-<account ref>`).
#[derive(Clone, Default)]
struct Codex {
    rec: Recorder,
    behaviors: Arc<Mutex<HashMap<String, Behavior>>>,
}

impl Codex {
    fn set(&self, account_ref: &str, status: u16, turn_state: Option<&str>) {
        self.behaviors.lock().unwrap().insert(
            account_ref.to_string(),
            Behavior {
                status,
                turn_state: turn_state.map(str::to_string),
            },
        );
    }

    fn reply(&self, h: &HeaderMap, compact: bool) -> Response {
        let account = h
            .get("chatgpt-account-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let b = self
            .behaviors
            .lock()
            .unwrap()
            .get(&account)
            .cloned()
            .unwrap_or(Behavior {
                status: 200,
                turn_state: Some(format!("ts-{account}")),
            });
        let mut resp = if b.status != 200 {
            let mut r = json_resp(
                b.status,
                json!({"error": {"type": "usage_limit_reached", "message": "limit"}}),
            );
            r.headers_mut().insert("retry-after", "60".parse().unwrap());
            r
        } else if compact {
            chunked(vec![COMPACT_REPLY.to_string()], Some("application/json"))
        } else {
            sse(codex_sse("hello"))
        };
        if let Some(ts) = b.turn_state {
            resp.headers_mut().insert(TURN, ts.parse().unwrap());
        }
        resp
    }

    async fn spawn(&self) -> String {
        let route = |compact: bool| {
            let up = self.clone();
            post(move |h: HeaderMap, b: Bytes| {
                let up = up.clone();
                async move {
                    up.rec.record(&h, &b);
                    up.reply(&h, compact)
                }
            })
        };
        spawn(
            Router::new()
                .route("/backend-api/codex/responses", route(false))
                .route("/backend-api/codex/responses/compact", route(true)),
        )
        .await
    }

    /// The `chatgpt-account-id` of every call, in order.
    fn accounts(&self) -> Vec<String> {
        self.rec
            .headers
            .lock()
            .iter()
            .map(|h| {
                h.get("chatgpt-account-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string()
            })
            .collect()
    }
}

fn add_codex_account(h: &Harness, id: &str) {
    h.db.upsert_account(id, SubscriptionProvider::Codex, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: format!("at-affinity-{id}-0001").into(),
        account_ref: Some(format!("org-{id}")),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, id, &cred.to_secret(), None)
        .unwrap();
}

/// Codex HTTP OAuth accounts `ids`, in priority order.
fn codex_harness(base: &str, ids: &[&str]) -> Harness {
    let mut toml = format!("[pollers]\nopenai_base_url = \"{base}\"\n");
    for (i, id) in ids.iter().enumerate() {
        toml.push_str(&format!(
            "[[accounts]]\nid = \"{id}\"\nprovider = \"codex\"\nhttp_oauth_enabled = true\npriority = {i}\n"
        ));
    }
    let h = Harness::new(&toml);
    for id in ids {
        add_codex_account(&h, id);
    }
    h
}

fn responses_req(stream: bool) -> Value {
    json!({"model": WILD, "input": "hi", "stream": stream})
}

fn compact_req() -> Value {
    json!({"model": WILD, "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]})
}

fn header<'a>(h: &'a HeaderMap, k: &str) -> Option<&'a str> {
    h.get(k).and_then(|v| v.to_str().ok())
}

fn lock(h: &Harness, id: &str) {
    h.router
        .observe_rejection(&account_key(id), LockKind::Hard, None, None, "test lock");
}

/// The upstream got exactly the allow-list (with the client's values) and
/// the router's own headers: nothing else of the client's.
fn assert_exact_allow_list(up: &HeaderMap) {
    for (k, v) in CLIENT_ALLOWED {
        assert_eq!(header(up, k), Some(*v), "{k} must be forwarded");
    }
    for (k, _) in CLIENT_DENIED {
        assert!(up.get(*k).is_none(), "{k} must never be forwarded");
    }
    let extra: Vec<&str> = up
        .keys()
        .map(|k| k.as_str())
        .filter(|k| !ROUTER_OWN.contains(k) && !CLIENT_ALLOWED.iter().any(|(n, _)| n == k))
        .collect();
    assert!(extra.is_empty(), "unexpected upstream headers: {extra:?}");
}

fn client_headers(extra: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    CLIENT_ALLOWED
        .iter()
        .chain(CLIENT_DENIED)
        .chain(extra)
        .copied()
        .collect()
}

// T1
#[tokio::test]
async fn a_codex_turn_forwards_exactly_the_allow_list() {
    let up = Codex::default();
    let h = codex_harness(&up.spawn().await, &["a"]);
    let (st, _, body) = h
        .post_with("/v1/responses", responses_req(true), &client_headers(&[]))
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_exact_allow_list(&up.rec.last_headers());
}

// T2
#[tokio::test]
async fn a_codex_turn_without_client_identity_sends_the_search_defaults() {
    let up = Codex::default();
    let h = codex_harness(&up.spawn().await, &["a"]);
    let (st, _, _) = h.post("/v1/responses", responses_req(false)).await;
    assert_eq!(st, StatusCode::OK);
    let sent = up.rec.last_headers();
    assert_eq!(header(&sent, "originator"), Some("codex_cli_rs"));
    assert_eq!(header(&sent, "version"), Some("0.179.0"));
    assert_eq!(header(&sent, "user-agent"), Some("codex_cli_rs/0.179.0"));
    for k in ["session-id", "session_id", "x-codex-window-id", TURN] {
        assert!(sent.get(k).is_none(), "{k} is never synthesised");
    }
}

// T2 (compaction behaves like T1)
#[tokio::test]
async fn compaction_forwards_exactly_the_allow_list_and_returns_turn_state() {
    let up = Codex::default();
    let h = codex_harness(&up.spawn().await, &["a"]);
    let (st, resp, body) = h
        .post_with("/v1/responses/compact", compact_req(), &client_headers(&[]))
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_exact_allow_list(&up.rec.last_headers());
    assert_eq!(header(&resp, TURN), Some("ts-org-a"));
}

// T3 + T4
#[tokio::test]
async fn turn_state_reaches_the_client_and_its_echo_reaches_the_same_account() {
    for stream in [true, false] {
        let up = Codex::default();
        up.set("org-a", 200, Some("T1"));
        let h = codex_harness(&up.spawn().await, &["a"]);
        let (st, resp, _) = h
            .post_with("/v1/responses", responses_req(stream), CLIENT_ALLOWED)
            .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(header(&resp, TURN), Some("T1"), "stream={stream}");
        assert!(
            up.rec.last_headers().get(TURN).is_none(),
            "nothing to echo on the first turn"
        );
        let mut echo = CLIENT_ALLOWED.to_vec();
        echo.push((TURN, "T1"));
        let (st, _, _) = h
            .post_with("/v1/responses", responses_req(stream), &echo)
            .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            header(&up.rec.last_headers(), TURN),
            Some("T1"),
            "stream={stream}"
        );
    }
}

// T5
#[tokio::test]
async fn turn_state_never_follows_the_session_to_another_account() {
    let up = Codex::default();
    let h = codex_harness(&up.spawn().await, &["a", "b"]);
    let (st, resp, _) = h
        .post_with("/v1/responses", responses_req(true), CLIENT_ALLOWED)
        .await;
    assert_eq!(st, StatusCode::OK);
    let first = up.accounts().last().cloned().unwrap();
    let token = header(&resp, TURN).unwrap().to_string();
    assert_eq!(token, format!("ts-{first}"));
    // The issuing account is locked: the echo lands elsewhere and is stripped.
    lock(&h, first.trim_start_matches("org-"));
    let mut echo = CLIENT_ALLOWED.to_vec();
    let token: &'static str = Box::leak(token.into_boxed_str());
    echo.push((TURN, token));
    let (st, _, _) = h
        .post_with("/v1/responses", responses_req(true), &echo)
        .await;
    assert_eq!(st, StatusCode::OK);
    let second = up.accounts().last().cloned().unwrap();
    assert_ne!(first, second);
    assert!(up.rec.last_headers().get(TURN).is_none());
    // A token the router never issued is stripped too.
    let mut unknown = CLIENT_ALLOWED.to_vec();
    unknown.push((TURN, "never-issued"));
    let (st, _, _) = h
        .post_with("/v1/responses", responses_req(true), &unknown)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(up.rec.last_headers().get(TURN).is_none());
}

// T6
#[tokio::test]
async fn a_failed_over_turn_returns_only_the_committing_accounts_turn_state() {
    let up = Codex::default();
    up.set("org-a", 429, Some("TA"));
    up.set("org-b", 200, Some("TB"));
    let h = codex_harness(&up.spawn().await, &["a", "b"]);
    let (st, resp, _) = h
        .post_with("/v1/responses", responses_req(true), CLIENT_ALLOWED)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(up.accounts(), vec!["org-a", "org-b"], "a is tried first");
    assert_eq!(
        resp.get_all(TURN).iter().collect::<Vec<_>>(),
        vec!["TB"],
        "only the committing account's token"
    );
    // TB is bound to b; TA was never handed out, so it is bound to nobody.
    // b serves (a is locked by its 429): TB is echoed, TA is stripped.
    for (token, expect) in [("TB", Some("TB")), ("TA", None)] {
        let mut echo = CLIENT_ALLOWED.to_vec();
        echo.push((TURN, token));
        let (st, _, _) = h
            .post_with("/v1/responses", responses_req(true), &echo)
            .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(up.accounts().last().map(String::as_str), Some("org-b"));
        assert_eq!(header(&up.rec.last_headers(), TURN), expect, "{token}");
    }
    // Once a comes back it still never gets TA (it never reached a client).
    h.router.locks().clear(&account_key("a"));
    h.router.clear_account_model_locks("a");
    up.set("org-a", 200, Some("TA2"));
    lock(&h, "b");
    let mut echo = CLIENT_ALLOWED.to_vec();
    echo.push((TURN, "TA"));
    let (st, _, _) = h
        .post_with("/v1/responses", responses_req(true), &echo)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(up.accounts().last().map(String::as_str), Some("org-a"));
    assert!(up.rec.last_headers().get(TURN).is_none());
}

// T7 (a Chat Completions client on a Codex account)
#[tokio::test]
async fn a_chat_client_on_codex_never_sees_or_sends_turn_state() {
    let up = Codex::default();
    up.set("org-a", 200, Some("T1"));
    let h = codex_harness(&up.spawn().await, &["a"]);
    // Issue T1 to a Responses client first, so it is a known token.
    let (_, resp, _) = h
        .post_with("/v1/responses", responses_req(true), CLIENT_ALLOWED)
        .await;
    assert_eq!(header(&resp, TURN), Some("T1"));
    let mut hs = client_headers(&[]);
    hs.push((TURN, "T1"));
    for stream in [true, false] {
        let (st, resp, body) = h
            .post_with(
                "/v1/chat/completions",
                json!({"model": WILD, "stream": stream, "messages": [{"role": "user", "content": "hi"}]}),
                &hs,
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert!(resp.get(TURN).is_none(), "stream={stream}");
        let sent = up.rec.last_headers();
        for k in [
            TURN,
            "session-id",
            "session_id",
            "x-codex-window-id",
            "thread-id",
            "x-foo",
        ] {
            assert!(sent.get(k).is_none(), "{k} (stream={stream})");
        }
    }
}

// T7 (a Custom API Responses provider)
#[tokio::test]
async fn an_api_responses_provider_never_gets_or_returns_turn_state() {
    let rec = Recorder::default();
    let base = spawn(Router::new().route(
        "/v1/responses",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    let mut r = json_resp(
                        200,
                        json!({
                            "id": "resp_api",
                            "object": "response",
                            "status": "completed",
                            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "api"}]}],
                            "usage": {"input_tokens": 3, "output_tokens": 2}
                        }),
                    );
                    r.headers_mut().insert(TURN, "T-API".parse().unwrap());
                    r
                }
            }
        }),
    ))
    .await;
    let h = Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{base}/v1"
        [[models]]
        model = "{API_MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    ));
    h.add_key("oa", "sk-test-0001");
    let mut hs = client_headers(&[]);
    hs.push((TURN, "T1"));
    let (st, resp, body) = h
        .post_with(
            "/v1/responses",
            json!({"model": API_MODEL, "input": "hi"}),
            &hs,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(rec.count(), 1);
    assert!(rec.last_headers().get(TURN).is_none());
    assert!(resp.get(TURN).is_none());
}

// T8
#[tokio::test]
async fn oversized_or_invalid_values_are_dropped() {
    let up = Codex::default();
    let long_ts = "t".repeat(4097);
    up.set("org-a", 200, Some(&long_ts));
    let h = codex_harness(&up.spawn().await, &["a"]);
    let long_session: &'static str = Box::leak("s".repeat(257).into_boxed_str());
    let long_turn: &'static str = Box::leak("u".repeat(4097).into_boxed_str());
    let hs = [
        ("session-id", long_session),
        ("session_id", "   "),
        ("x-codex-window-id", "w:0"),
        (TURN, long_turn),
    ];
    let (st, resp, _) = h.post_with("/v1/responses", responses_req(true), &hs).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        resp.get(TURN).is_none(),
        "an oversized upstream token is dropped"
    );
    let sent = up.rec.last_headers();
    assert!(sent.get("session-id").is_none());
    assert!(sent.get("session_id").is_none());
    assert!(sent.get(TURN).is_none());
    assert_eq!(header(&sent, "x-codex-window-id"), Some("w:0"));
    // A token that is not visible ASCII (a space) is dropped too.
    up.set("org-a", 200, Some("has space"));
    let (st, resp, _) = h.post("/v1/responses", responses_req(false)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(resp.get(TURN).is_none());
    // A 4096-byte token is the largest kept.
    let max_ts = "m".repeat(4096);
    up.set("org-a", 200, Some(&max_ts));
    let (_, resp, _) = h.post("/v1/responses", responses_req(true)).await;
    assert_eq!(header(&resp, TURN), Some(max_ts.as_str()));
}

// T8 (`session_id` is a session key)
#[test]
fn codex_session_id_header_is_a_session_key() {
    let only = |n: &str| (n == "session_id").then(|| "thread-9".to_string());
    let k = extract_session_key(None, only, None).expect("session_id is a session header");
    assert_eq!(
        (k.value.as_str(), k.field.as_str()),
        ("thread-9", "session_id")
    );
}

// Web search keeps its own identity headers only.
#[tokio::test]
async fn web_search_forwards_no_session_or_turn_state() {
    let rec = Recorder::default();
    let base = spawn(Router::new().route(
        "/backend-api/codex/alpha/search",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    let mut r = chunked(
                        vec![r#"{"output":"ok","results":[]}"#.to_string()],
                        Some("application/json"),
                    );
                    r.headers_mut().insert(TURN, "T-SEARCH".parse().unwrap());
                    r
                }
            }
        }),
    ))
    .await;
    let h = codex_harness(&base, &["a"]);
    let mut hs = client_headers(&[]);
    hs.push((TURN, "T1"));
    let (st, resp, body) = h
        .post_with(
            "/v1/alpha/search",
            json!({
                "id": "search-session",
                "model": WILD,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "find"}]}],
                "commands": {"search_query": [{"q": "rust"}]},
                "settings": {"search_context_size": "low"}
            }),
            &hs,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(resp.get(TURN).is_none());
    let sent = rec.last_headers();
    assert_eq!(header(&sent, "originator"), Some("codex_exec"));
    for k in [
        TURN,
        "session-id",
        "session_id",
        "x-codex-window-id",
        "thread-id",
    ] {
        assert!(sent.get(k).is_none(), "{k}");
    }
}
