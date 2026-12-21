//! `POST /v1/alpha/search` failures stay with the request: they never touch
//! the sign-in flag, account or `(account, model)` locks, the quota graph,
//! the negative model cache, the effort-clamp memo, session affinity or the
//! breakers `/v1/responses` reads, and the client never gets a 401, 402 or
//! 429 or the upstream's own text.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use common::*;
use pill_router_core::quota::AccountQuota;
use pill_router_core::routing::account_model_key;
use pill_router_core::{OAuthCredential, SubscriptionProvider};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const ACCT: &str = "cx";
/// A wildcard-routed Codex model (no `[[models]]` entry): the only kind of
/// route the negative model cache applies to.
const WILD: &str = "gpt-7.1-codex";
const API_MODEL: &str = "gpt-6-astra";
/// Marks upstream text that must never reach the client.
const SECRET: &str = "upstream-secret";

const REPLY: &str = r#"{"output":"search result","encrypted_output":"ciphertext","results":[]}"#;

fn search_req(model: &str) -> Value {
    json!({
        "id": "search-session",
        "model": model,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "find this"}]
        }],
        "commands": {"search_query": [{"q": "rust 2024 edition"}]},
        "settings": {"search_context_size": "low"}
    })
}

fn responses_req(model: &str) -> Value {
    json!({"model": model, "input": "hi"})
}

fn codex_text_sse(text: &str) -> String {
    format!(
        "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_codex\",\"status\":\"in_progress\",\"output\":[]}}}}\n\n\
event: response.output_item.added\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[]}}}}\n\n\
event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"{text}\"}}\n\n\
event: response.output_item.done\ndata: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text}\"}}]}}}}\n\n\
event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_codex\",\"status\":\"completed\",\"output\":[],\"usage\":{{\"input_tokens\":5,\"output_tokens\":2,\"total_tokens\":7}}}}}}\n\n"
    )
}

/// One canned upstream answer.
#[derive(Clone)]
struct Reply {
    status: u16,
    body: String,
    headers: Vec<(&'static str, String)>,
}

/// An upstream serving both a Codex backend (`/backend-api/codex/...`) and
/// an OpenAI API (`/v1/...`): search and responses replies are queued per
/// call, and succeed once their queue is empty.
#[derive(Clone, Default)]
struct Upstream {
    search: Recorder,
    responses: Recorder,
    search_replies: Arc<Mutex<VecDeque<Reply>>>,
    responses_replies: Arc<Mutex<VecDeque<Reply>>>,
}

impl Upstream {
    fn fail_search(&self, status: u16, body: &str) {
        self.fail_search_with(status, body, &[]);
    }

    fn fail_search_with(&self, status: u16, body: &str, headers: &[(&'static str, &str)]) {
        self.search_replies.lock().unwrap().push_back(Reply {
            status,
            body: body.to_string(),
            headers: headers.iter().map(|(k, v)| (*k, v.to_string())).collect(),
        });
    }

    fn fail_responses(&self, status: u16, body: &str) {
        self.responses_replies.lock().unwrap().push_back(Reply {
            status,
            body: body.to_string(),
            headers: Vec::new(),
        });
    }

    fn canned(r: Reply) -> Response {
        let mut resp = chunked(vec![r.body], Some("application/json"));
        *resp.status_mut() = StatusCode::from_u16(r.status).unwrap();
        for (k, v) in r.headers {
            resp.headers_mut().insert(k, v.parse().unwrap());
        }
        resp
    }

    async fn spawn(&self) -> String {
        let search = {
            let up = self.clone();
            post(move |h: HeaderMap, b: Bytes| {
                let up = up.clone();
                async move {
                    up.search.record(&h, &b);
                    match up.search_replies.lock().unwrap().pop_front() {
                        Some(r) => Self::canned(r),
                        None => chunked(vec![REPLY.to_string()], Some("application/json")),
                    }
                }
            })
        };
        let codex_responses = {
            let up = self.clone();
            post(move |h: HeaderMap, b: Bytes| {
                let up = up.clone();
                async move {
                    up.responses.record(&h, &b);
                    match up.responses_replies.lock().unwrap().pop_front() {
                        Some(r) => Self::canned(r),
                        None => sse(codex_text_sse("served by codex")),
                    }
                }
            })
        };
        let api_responses = {
            let up = self.clone();
            post(move |h: HeaderMap, b: Bytes| {
                let up = up.clone();
                async move {
                    up.responses.record(&h, &b);
                    match up.responses_replies.lock().unwrap().pop_front() {
                        Some(r) => Self::canned(r),
                        None => json_resp(
                            200,
                            json!({
                                "id": "resp_api",
                                "object": "response",
                                "status": "completed",
                                "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "served by api"}]}],
                                "usage": {"input_tokens": 3, "output_tokens": 2}
                            }),
                        ),
                    }
                }
            })
        };
        spawn(
            Router::new()
                .route("/backend-api/codex/alpha/search", search.clone())
                .route("/backend-api/codex/responses", codex_responses)
                .route("/v1/alpha/search", search)
                .route("/v1/responses", api_responses),
        )
        .await
    }
}

fn add_codex_account(h: &Harness) {
    h.db.upsert_account(ACCT, SubscriptionProvider::Codex, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-search-test-0001".into(),
        account_ref: Some("org-123".into()),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, ACCT, &cred.to_secret(), None)
        .unwrap();
    // A known quota, so its sign-in flag and windows can be read back.
    h.router.quotas().upsert(AccountQuota::new(
        ACCT,
        SubscriptionProvider::Codex,
        h.router.now(),
    ));
}

/// One Codex HTTP OAuth account; `WILD` reaches it through the built-in
/// wildcard rule.
fn codex_harness(base: &str) -> Harness {
    let h = Harness::new(&format!(
        r#"
        [pollers]
        openai_base_url = "{base}"
        [[accounts]]
        id = "{ACCT}"
        provider = "codex"
        http_oauth_enabled = true
        [[models]]
        model = "gpt-explicit"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "codex" }}
        "#
    ));
    add_codex_account(&h);
    h
}

/// A Codex HTTP OAuth tier, then an OpenAI Responses API tier, for `API_MODEL`.
fn codex_then_api_harness(codex: &str, api: &str) -> Harness {
    let h = Harness::new(&format!(
        r#"
        [pollers]
        openai_base_url = "{codex}"
        [[accounts]]
        id = "{ACCT}"
        provider = "codex"
        http_oauth_enabled = true
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{api}/v1"
        [[models]]
        model = "{API_MODEL}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "codex" }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    ));
    add_codex_account(&h);
    h
}

/// OpenAI Responses API providers `ids` (one upstream each), in order.
fn api_harness(providers: &[(&str, &str)]) -> Harness {
    api_harness_with(providers, "")
}

/// [`api_harness`], with `extra` TOML lines on every provider.
fn api_harness_with(providers: &[(&str, &str)], extra: &str) -> Harness {
    let mut toml = String::new();
    for (id, base) in providers {
        toml.push_str(&format!(
            "[[api_providers]]\nid = \"{id}\"\ndialect = \"openai_responses\"\nbase_url = \"{base}/v1\"\n{extra}"
        ));
    }
    let ids: Vec<String> = providers
        .iter()
        .map(|(id, _)| format!("\"{id}\""))
        .collect();
    toml.push_str(&format!(
        "[[models]]\nmodel = \"{API_MODEL}\"\n[[models.tiers]]\ntarget = {{ kind = \"api_provider_pool\", providers = [{}] }}\n",
        ids.join(", ")
    ));
    Harness::new(&toml)
}

fn text(b: &Bytes) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// The router's own OpenAI-shaped error with `kind`, naming `model`, and
/// none of the upstream's text.
fn assert_own_error(body: &Bytes, kind: &str, model: &str) {
    let t = text(body);
    let v: Value = serde_json::from_str(&t).unwrap_or_else(|_| panic!("not JSON: {t}"));
    assert_eq!(v["error"]["type"], kind, "{t}");
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(msg.starts_with("web search for model"), "{msg}");
    assert!(msg.contains(&format!("`{model}`")), "{msg}");
    assert!(!t.contains(SECRET), "upstream text leaked: {t}");
    assert!(!t.contains("\"detail\""), "ChatGPT detail leaked: {t}");
}

fn retry_after(h: &HeaderMap) -> Option<i64> {
    h.get("retry-after")?.to_str().ok()?.parse().ok()
}

/// Nothing `/v1/responses` reads about account `ACCT` and `model` changed.
fn assert_account_untouched(h: &Harness, model: &str) {
    let now = h.router.now();
    let quota = h.router.quotas().get(ACCT).expect("seeded quota");
    assert!(!quota.needs_signin, "needs_signin set");
    assert!(
        h.router.health().excluded(ACCT).is_none(),
        "health excluded"
    );
    assert_eq!(h.router.locks().get(&format!("acct:{ACCT}"), now), None);
    assert_eq!(
        h.router.locks().get(&account_model_key(ACCT, model), now),
        None
    );
    assert!(
        !h.router.catalog().is_negative(model, now),
        "negative cache"
    );
}

fn error_kinds(h: &Harness) -> Vec<String> {
    h.db.recent_errors(100)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect()
}

// ------------------------------------------------------------------ P1-1

#[tokio::test]
async fn oauth_search_refusals_leave_the_account_serving_responses() {
    let up = Upstream::default();
    let h = codex_harness(&up.spawn().await);
    let plan_refusal = json!({"detail": format!(
        "The '{WILD}' model is not supported when using Codex with a ChatGPT account. {SECRET}"
    )})
    .to_string();
    let not_found = json!({"error": {
        "code": "model_not_found",
        "message": format!("The model `{WILD}` does not exist {SECRET}")
    }})
    .to_string();
    let cases = [
        (
            401,
            format!(r#"{{"detail":"Unauthorized {SECRET}"}}"#),
            "search_auth",
        ),
        (
            403,
            format!(r#"{{"error":{{"message":"web search is off {SECRET}"}}}}"#),
            "search_auth",
        ),
        (400, plan_refusal, "search_refused"),
        (404, not_found, "search_refused"),
        (
            404,
            r#"{"detail":"Not Found"}"#.to_string(),
            "search_no_endpoint",
        ),
    ];
    for (n, (status, body, code)) in cases.iter().enumerate() {
        up.fail_search(*status, body);
        let (st, hd, b) = h.post("/v1/alpha/search", search_req(WILD)).await;
        // Refused by the only target: a 502, never the upstream status.
        assert_eq!(st, 502, "{status}: {}", text(&b));
        assert_eq!(hd["x-should-retry"], "false");
        assert_own_error(&b, "api_error", WILD);
        assert!(
            error_kinds(&h).iter().any(|k| k == code),
            "{status} → {code}"
        );
        assert_account_untouched(&h, WILD);

        // The same account still serves the conversation.
        let (st, _, b) = h.post("/v1/responses", responses_req(WILD)).await;
        assert_eq!(st, 200, "{status}: {}", text(&b));
        assert!(text(&b).contains("served by codex"), "{}", text(&b));
        assert_eq!(up.responses.count(), n + 1);
    }
    assert_eq!(up.search.count(), cases.len());
}

#[tokio::test]
async fn oauth_search_rate_limit_headers_never_reach_the_quota_graph() {
    let up = Upstream::default();
    let h = codex_harness(&up.spawn().await);
    let before = h.router.quotas().get(ACCT);
    up.fail_search_with(
        429,
        &format!(r#"{{"error":{{"type":"usage_limit_reached","message":"{SECRET}"}}}}"#),
        &[
            ("retry-after", "30"),
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-reset-after-seconds", "3600"),
            ("x-codex-secondary-used-percent", "100"),
            ("x-codex-secondary-window-minutes", "10080"),
            ("x-codex-secondary-reset-after-seconds", "86400"),
        ],
    );
    let (st, hd, b) = h.post("/v1/alpha/search", search_req(WILD)).await;
    assert_eq!(st, 503, "{}", text(&b));
    assert_own_error(&b, "overloaded_error", WILD);
    let wait = retry_after(&hd).expect("Retry-After");
    assert!((1..=30).contains(&wait), "{wait}");
    assert_eq!(h.router.quotas().get(ACCT), before, "quota graph changed");
    assert_account_untouched(&h, WILD);
    assert!(error_kinds(&h).iter().any(|k| k == "search_unavailable"));
}

// ------------------------------------------------------------------ P1-2

#[tokio::test]
async fn oauth_search_never_answers_401_402_or_429() {
    let up = Upstream::default();
    let h = codex_harness(&up.spawn().await);
    for status in [401, 402] {
        up.fail_search(status, &format!(r#"{{"detail":"{SECRET} {status}"}}"#));
        let (st, _, b) = h.post("/v1/alpha/search", search_req(WILD)).await;
        assert_eq!(st, 502, "{status}: {}", text(&b));
        assert_own_error(&b, "api_error", WILD);
        assert_account_untouched(&h, WILD);
    }
    up.fail_search_with(
        429,
        &format!(r#"{{"error":{{"type":"rate_limit_exceeded","message":"{SECRET}"}}}}"#),
        &[("retry-after", "20")],
    );
    let (st, hd, b) = h.post("/v1/alpha/search", search_req(WILD)).await;
    assert_eq!(st, 503, "{}", text(&b));
    assert_own_error(&b, "overloaded_error", WILD);
    assert!(
        retry_after(&hd).is_some_and(|s| (1..=20).contains(&s)),
        "{hd:?}"
    );
    assert_account_untouched(&h, WILD);
    assert_eq!(up.search.count(), 3);

    // M4: web search alone backs off the account; nothing is sent upstream.
    let (st, hd, b) = h.post("/v1/alpha/search", search_req(WILD)).await;
    assert_eq!(st, 503, "{}", text(&b));
    assert!(retry_after(&hd).is_some(), "{hd:?}");
    assert_eq!(up.search.count(), 3);
    // ... while the conversation keeps its account.
    let (st, _, b) = h.post("/v1/responses", responses_req(WILD)).await;
    assert_eq!(st, 200, "{}", text(&b));
    assert_eq!(up.responses.count(), 1);
}

#[tokio::test]
async fn api_search_never_answers_401_402_or_429() {
    // 401: refused (502); 402: out of credit, may serve later (503).
    for (status, want, kind) in [(401, 502, "api_error"), (402, 503, "overloaded_error")] {
        let up = Upstream::default();
        let h = api_harness(&[("oa", &up.spawn().await)]);
        h.add_key("oa", "sk-search-test-00001");
        up.fail_search(
            status,
            &format!(
                r#"{{"error":{{"message":"{SECRET} {status}","type":"insufficient_quota"}}}}"#
            ),
        );
        let (st, _, b) = h.post("/v1/alpha/search", search_req(API_MODEL)).await;
        assert_eq!(st, want, "{status}: {}", text(&b));
        assert_own_error(&b, kind, API_MODEL);
        // `/v1/responses` still reaches the provider.
        let (st, _, b) = h.post("/v1/responses", responses_req(API_MODEL)).await;
        assert_eq!(st, 200, "{status}: {}", text(&b));
    }

    // Every target rate-limited: a 503 that names the earliest retry. One
    // failure would open a shared breaker, so a closed one proves none is fed.
    let (a, b) = (Upstream::default(), Upstream::default());
    let h = api_harness_with(
        &[("a", &a.spawn().await), ("b", &b.spawn().await)],
        "breaker = { failure_threshold = 1 }\n",
    );
    a.fail_search_with(
        429,
        &format!(r#"{{"error":{{"message":"{SECRET}"}}}}"#),
        &[("retry-after", "40")],
    );
    b.fail_search_with(
        429,
        &format!(r#"{{"error":{{"message":"{SECRET}"}}}}"#),
        &[("retry-after", "12")],
    );
    let (st, hd, body) = h.post("/v1/alpha/search", search_req(API_MODEL)).await;
    assert_eq!(st, 503, "{}", text(&body));
    assert_own_error(&body, "overloaded_error", API_MODEL);
    let wait = retry_after(&hd).expect("Retry-After");
    assert!((1..=12).contains(&wait), "{wait}");
    assert_eq!(hd["x-pill-router-error"], "all_targets_failed", "{hd:?}");
    assert!(hd.get("x-should-retry").is_none(), "{hd:?}");
    assert_eq!((a.search.count(), b.search.count()), (1, 1));
    // M4: only the search keys are locked; no breaker or model lock is shared
    // with `/v1/responses`.
    let now = h.router.now();
    for id in ["a", "b"] {
        assert_eq!(
            h.router.locks().get(&format!("api:{id}:{API_MODEL}"), now),
            None
        );
        assert!(
            h.router
                .locks()
                .get(&format!("search:api:{id}:{API_MODEL}"), now)
                .is_some()
        );
        assert_eq!(h.state.pool.breaker_open_until(id, API_MODEL), None);
    }
    let (st, _, body) = h.post("/v1/responses", responses_req(API_MODEL)).await;
    assert_eq!(st, 200, "{}", text(&body));
    assert_eq!(a.responses.count(), 1);
}

#[tokio::test]
async fn a_genuine_body_error_is_a_400_without_upstream_text() {
    let up = Upstream::default();
    let h = api_harness(&[("oa", &up.spawn().await)]);
    up.fail_search(
        400,
        &format!(
            r#"{{"error":{{"message":"Invalid type for 'commands.search_query': {SECRET}","type":"invalid_request_error","param":"commands.search_query"}}}}"#
        ),
    );
    let (st, _, b) = h.post("/v1/alpha/search", search_req(API_MODEL)).await;
    assert_eq!(st, 400, "{}", text(&b));
    assert_own_error(&b, "invalid_request_error", API_MODEL);
    assert!(error_kinds(&h).iter().any(|k| k == "search_bad_request"));
}

#[tokio::test]
async fn an_error_inside_a_2xx_search_reply_is_never_a_429() {
    let up = Upstream::default();
    let h = api_harness(&[("oa", &up.spawn().await)]);
    up.fail_search(
        200,
        &format!(
            r#"{{"error":{{"type":"rate_limit_exceeded","code":"rate_limit_exceeded","message":"Rate limit reached. {SECRET}"}}}}"#
        ),
    );
    let (st, _, b) = h.post("/v1/alpha/search", search_req(API_MODEL)).await;
    assert_eq!(st, 503, "{}", text(&b));
    assert_own_error(&b, "overloaded_error", API_MODEL);
}

// ------------------------------------------- P1-2 regression: /v1/responses

#[tokio::test]
async fn responses_keeps_its_own_statuses_and_account_verdicts() {
    // An upstream 400 is still relayed verbatim to a same-dialect client.
    let up = Upstream::default();
    let h = api_harness(&[("oa", &up.spawn().await)]);
    let raw = r#"{"error":{"message":"bad field upstream-secret","type":"invalid_request_error"}}"#;
    up.fail_responses(400, raw);
    let (st, _, b) = h.post("/v1/responses", responses_req(API_MODEL)).await;
    assert_eq!(st, 400);
    assert_eq!(text(&b), raw);
    // A rate limit still locks the provider's model for `/v1/responses`.
    up.fail_responses(429, r#"{"error":{"message":"slow down"}}"#);
    let (st, _, b) = h.post("/v1/responses", responses_req(API_MODEL)).await;
    assert_eq!(st, 503, "{}", text(&b));
    assert!(text(&b).contains("every target failed"), "{}", text(&b));
    assert!(
        h.router
            .locks()
            .get(&format!("api:oa:{API_MODEL}"), h.router.now())
            .is_some()
    );

    // A Codex 401 on `/v1/responses` still pauses the account for sign-in.
    let up = Upstream::default();
    let h = codex_harness(&up.spawn().await);
    up.fail_responses(401, r#"{"detail":"Unauthorized"}"#);
    let (st, _, b) = h.post("/v1/responses", responses_req(WILD)).await;
    assert_eq!(st, 503, "{}", text(&b));
    assert!(h.router.quotas().get(ACCT).is_some_and(|q| q.needs_signin));
    assert!(
        h.router
            .locks()
            .get(&format!("acct:{ACCT}"), h.router.now())
            .is_some()
    );
}

// ------------------------------------------------------------------ P2-2

#[tokio::test]
async fn providers_without_alpha_search_fail_over_without_a_lock() {
    let (a, b, c) = (
        Upstream::default(),
        Upstream::default(),
        Upstream::default(),
    );
    let h = api_harness(&[
        ("a", &a.spawn().await),
        ("b", &b.spawn().await),
        ("c", &c.spawn().await),
    ]);
    a.fail_search(
        404,
        &format!(r#"{{"error":{{"message":"Not found {SECRET}"}}}}"#),
    );
    b.fail_search(405, "Method Not Allowed");
    let (st, _, body) = h.post("/v1/alpha/search", search_req(API_MODEL)).await;
    assert_eq!(st, 200, "{}", text(&body));
    assert_eq!(body.as_ref(), REPLY.as_bytes());
    assert_eq!(
        (a.search.count(), b.search.count(), c.search.count()),
        (1, 1, 1)
    );
    let now = h.router.now();
    for id in ["a", "b"] {
        for key in [
            format!("api:{id}"),
            format!("api:{id}:{API_MODEL}"),
            format!("search:api:{id}:{API_MODEL}"),
        ] {
            assert_eq!(h.router.locks().get(&key, now), None, "{key}");
        }
    }
    assert!(error_kinds(&h).iter().any(|k| k == "search_no_endpoint"));
}

#[tokio::test]
async fn a_codex_not_found_fails_over_to_the_api_tier() {
    let (codex, api) = (Upstream::default(), Upstream::default());
    let h = codex_then_api_harness(&codex.spawn().await, &api.spawn().await);
    codex.fail_search(404, r#"{"detail":"Not Found"}"#);
    let (st, _, body) = h.post("/v1/alpha/search", search_req(API_MODEL)).await;
    assert_eq!(st, 200, "{}", text(&body));
    assert_eq!(body.as_ref(), REPLY.as_bytes());
    assert_eq!((codex.search.count(), api.search.count()), (1, 1));
    assert_account_untouched(&h, API_MODEL);
}

// ------------------------------------------------------------------ P2-3

#[tokio::test]
async fn search_never_learns_or_applies_an_effort_clamp() {
    let up = Upstream::default();
    let h = api_harness(&[("oa", &up.spawn().await)]);
    let mut req = search_req(API_MODEL);
    req["reasoning"] = json!({"effort": "xhigh"});
    up.fail_search(
        400,
        r#"{"error":{"message":"Invalid value: 'xhigh'. Supported values are: 'low', 'medium', 'high'.","type":"invalid_request_error","param":"reasoning.effort","code":null}}"#,
    );
    let (st, _, b) = h.post("/v1/alpha/search", req.clone()).await;
    assert_eq!(st, 400, "{}", text(&b));
    // Sent once, as asked: no clamped retry, nothing learnt.
    assert_eq!(up.search.count(), 1);
    assert_eq!(up.search.last_body()["reasoning"]["effort"], "xhigh");
    assert!(h.state.effort_clamp_memo.is_empty());

    // A clamp `/v1/responses` learnt is neither applied to a search nor
    // forgotten because the search's effort went through.
    let rev = h.state.config.revision();
    let now = h.router.now();
    assert!(h.state.effort_clamp_memo.record(
        "oa",
        API_MODEL,
        "xhigh",
        "high",
        &["low", "medium", "high"],
        now,
        rev
    ));
    let (st, _, b) = h.post("/v1/alpha/search", req).await;
    assert_eq!(st, 200, "{}", text(&b));
    assert_eq!(up.search.last_body()["reasoning"]["effort"], "xhigh");
    assert_eq!(
        h.state
            .effort_clamp_memo
            .get("oa", API_MODEL, "xhigh", h.router.now(), rev),
        Some("high")
    );
}

// ------------------------------------------------------------------ P2-4

#[tokio::test]
async fn a_search_served_elsewhere_keeps_the_session_binding() {
    let (codex, api) = (Upstream::default(), Upstream::default());
    let h = codex_then_api_harness(&codex.spawn().await, &api.spawn().await);
    let session = [("x-pill-thread-id", "thread-search-1")];
    let bound = |h: &Harness| {
        h.router.affinity().peek(
            API_MODEL,
            "thread-search-1",
            h.router.now(),
            chrono::Duration::hours(1),
        )
    };
    let (st, _, b) = h
        .post_with("/v1/responses", responses_req(API_MODEL), &session)
        .await;
    assert_eq!(st, 200, "{}", text(&b));
    let before = bound(&h);
    assert_eq!(before.as_deref(), Some("acct:cx"));

    // The account is rate-limited for search only: the API tier serves it.
    codex.fail_search(429, r#"{"error":{"message":"slow"}}"#);
    let (st, _, b) = h
        .post_with("/v1/alpha/search", search_req(API_MODEL), &session)
        .await;
    assert_eq!(st, 200, "{}", text(&b));
    assert_eq!(api.search.count(), 1);
    assert_eq!(bound(&h), before);

    // The next turn stays on the subscription account.
    let (st, _, b) = h
        .post_with("/v1/responses", responses_req(API_MODEL), &session)
        .await;
    assert_eq!(st, 200, "{}", text(&b));
    assert_eq!((codex.responses.count(), api.responses.count()), (2, 0));
}

// ------------------------------------------------------------------ M3

#[tokio::test]
async fn a_search_takes_no_prefix_diagnostics_lane() {
    let up = Upstream::default();
    let h = api_harness(&[("oa", &up.spawn().await)]);
    let session = [("x-pill-thread-id", "thread-search-2")];
    let (st, _, b) = h
        .post_with("/v1/alpha/search", search_req(API_MODEL), &session)
        .await;
    assert_eq!(st, 200, "{}", text(&b));
    assert!(h.state.cache_prefixes.is_empty());
    // The same session's turn does take one, so the check above can fail.
    let (st, _, b) = h
        .post_with("/v1/responses", responses_req(API_MODEL), &session)
        .await;
    assert_eq!(st, 200, "{}", text(&b));
    assert!(!h.state.cache_prefixes.is_empty());
}

// ------------------------------------------------------------------ M1

#[tokio::test]
async fn a_route_whose_search_targets_never_come_back_is_a_400() {
    let (codex, an) = (Upstream::default(), Upstream::default());
    let (codex_base, an_base) = (codex.spawn().await, an.spawn().await);
    // A disabled Codex account (skipped for good) and a Messages provider.
    let h = Harness::new(&format!(
        r#"
        [pollers]
        openai_base_url = "{codex_base}"
        [[accounts]]
        id = "{ACCT}"
        provider = "codex"
        http_oauth_enabled = true
        enabled = false
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{an_base}"
        [[models]]
        model = "{API_MODEL}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "codex" }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["an"] }}
        "#
    ));
    add_codex_account(&h);
    let (st, _, b) = h.post("/v1/alpha/search", search_req(API_MODEL)).await;
    assert_eq!(st, 400, "{}", text(&b));
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("web search is not supported"),
        "{v}"
    );
    assert_eq!(codex.search.count() + an.search.count(), 0);

    // The only OpenAI Responses provider is disabled.
    let up = Upstream::default();
    let base = up.spawn().await;
    let h = Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{base}/v1"
        enabled = false
        [[models]]
        model = "{API_MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    ));
    let (st, _, b) = h.post("/v1/alpha/search", search_req(API_MODEL)).await;
    assert_eq!(st, 400, "{}", text(&b));
    assert_eq!(up.search.count(), 0);
    // M2: the operator log keeps the canonical route name.
    let errors = h.db.recent_errors(10).unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e.kind == "search_unsupported" && e.model.as_deref() == Some(API_MODEL)),
        "{errors:?}"
    );
}

// ---------------------------------------------------------- tail redaction

/// A provider whose every identifying string an upstream error can echo.
const LEAK_PROVIDER: &str = "leaky-relay-3";
const LEAK_PROVIDER_NAME: &str = "Acme Search Relay";
const LEAK_UPSTREAM_MODEL: &str = "acme/astra-up";
const LEAK_EMAIL: &str = "ops@relay.example.com";
const LEAK_ORG: &str = "org-AbCdEf0123456789XyZ01234";

/// The client-facing search `503`, `400` and `502` name no account,
/// provider, upstream model, email or upstream id (nor the route's
/// canonical model, as the client asked by alias), whatever the upstream
/// text said; the error log keeps that text whole, on the attempt's row.
#[tokio::test]
async fn search_failures_name_no_target_to_the_client() {
    let leaky = format!(
        r#"{{"error":{{"message":"{LEAK_PROVIDER} ({LEAK_PROVIDER_NAME}) failed on {LEAK_UPSTREAM_MODEL} for {LEAK_EMAIL} in {LEAK_ORG}"}}}}"#
    );
    for (upstream, status, kind, row_kind) in [
        (503, 503, "overloaded_error", "search_unavailable"),
        (400, 400, "invalid_request_error", "search_bad_request"),
        (404, 502, "api_error", "search_no_endpoint"),
    ] {
        let up = Upstream::default();
        let base = up.spawn().await;
        let h = Harness::new(&format!(
            r#"
            [[api_providers]]
            id = "{LEAK_PROVIDER}"
            name = "{LEAK_PROVIDER_NAME}"
            dialect = "openai_responses"
            base_url = "{base}/v1"
            model_aliases = {{ "{API_MODEL}" = "{LEAK_UPSTREAM_MODEL}" }}
            [[models]]
            model = "{API_MODEL}"
            aliases = ["astra"]
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["{LEAK_PROVIDER}"] }}
            "#
        ));
        h.add_key(LEAK_PROVIDER, "sk-test-search-leak-0001");
        up.fail_search(upstream, &leaky);
        let (st, _, b) = h.post("/v1/alpha/search", search_req("astra")).await;
        let t = text(&b);
        assert_eq!(st, status, "{upstream}: {t}");
        assert_own_error(&b, kind, "astra");
        for private in [
            LEAK_PROVIDER,
            LEAK_PROVIDER_NAME,
            LEAK_UPSTREAM_MODEL,
            LEAK_EMAIL,
            LEAK_ORG,
            API_MODEL,
            "api:",
            "127.0.0.1",
            "sk-test",
        ] {
            assert!(!t.contains(private), "{upstream} leaked `{private}`: {t}");
        }
        let rows = h.db.recent_errors(100).unwrap();
        let failed = rows
            .iter()
            .find(|e| e.kind == "search_failed")
            .unwrap_or_else(|| panic!("{upstream}: {rows:?}"));
        assert_eq!(failed.status, Some(status), "{failed:?}");
        let attempt = rows
            .iter()
            .find(|e| e.kind == row_kind)
            .unwrap_or_else(|| panic!("{upstream}: {rows:?}"));
        assert!(
            attempt
                .target
                .as_deref()
                .is_some_and(|k| k.contains(LEAK_PROVIDER)),
            "{attempt:?}"
        );
        for kept in [
            LEAK_PROVIDER_NAME,
            LEAK_UPSTREAM_MODEL,
            LEAK_EMAIL,
            LEAK_ORG,
        ] {
            assert!(attempt.message.contains(kept), "{upstream}: {attempt:?}");
        }
    }
}
