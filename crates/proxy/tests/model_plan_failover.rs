//! A subscription account whose plan does not include a model: the refusal
//! locks only that (account, model) pair and the request fails over.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::post;
use chrono::Duration;
use common::*;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{AffinityDecision, LockKind, account_model_key};
use pill_router_core::usage::ErrorProvenance;
use pill_router_core::{OAuthCredential, SubscriptionProvider};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const ACCOUNTS: [&str; 2] = ["a", "b"];
const TERRA: &str = "gpt-6.1-terra";
const CODEX: &str = "gpt-5.3-codex";
const OPUS: &str = "claude-opus-5-5";

fn token(id: &str) -> String {
    format!("at-plan-test-{id}")
}

fn sentence(model: &str) -> String {
    format!("The '{model}' model is not supported when using Codex with a ChatGPT account.")
}

/// How the mock answers one (account, model).
#[derive(Clone)]
enum Reply {
    /// The real ChatGPT backend refusal: prose plus the structured subreason.
    CodexRefusal,
    /// Only the structured subreason, no prose.
    SubreasonOnly,
    /// An Anthropic-style error carrying the subreason.
    AnthropicRefusal,
    /// Any other 400 body.
    Status400(Value),
}

impl Reply {
    fn response(&self, model: &str) -> Response {
        match self {
            Reply::CodexRefusal => json_resp(
                400,
                json!({
                    "detail": sentence(model),
                    "error": {
                        "type": "invalid_request_error",
                        "code": "model_not_found",
                        "message": sentence(model),
                        "subreason": "model_not_in_accessible_catalog"
                    }
                }),
            ),
            Reply::SubreasonOnly => json_resp(
                400,
                json!({"error": {"type": "invalid_request_error", "code": "model_not_found", "subreason": "model_not_in_accessible_catalog"}}),
            ),
            Reply::AnthropicRefusal => json_resp(
                400,
                json!({"type": "error", "error": {"type": "invalid_request_error", "message": "model unavailable", "subreason": "model_not_in_accessible_catalog"}}),
            ),
            Reply::Status400(v) => json_resp(400, v.clone()),
        }
    }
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

/// Mock subscription backend (Codex `/responses` and Anthropic `/messages`)
/// shared by every account, telling them apart by token.
#[derive(Clone, Default)]
struct Upstream {
    /// How an (account, model) answers; anything else succeeds.
    replies: Arc<Mutex<HashMap<(String, String), Reply>>>,
    /// (account, model) of every request received.
    hits: Arc<Mutex<Vec<(String, String)>>>,
}

impl Upstream {
    fn set(&self, acct: &str, model: &str, reply: Reply) {
        self.replies
            .lock()
            .unwrap()
            .insert((acct.into(), model.into()), reply);
    }

    fn refuse(&self, acct: &str, model: &str) {
        self.set(acct, model, Reply::CodexRefusal);
    }

    fn hits(&self) -> Vec<(String, String)> {
        self.hits.lock().unwrap().clone()
    }

    fn hits_for(&self, acct: &str) -> usize {
        self.hits().iter().filter(|(a, _)| a == acct).count()
    }

    fn answer(&self, h: &HeaderMap, b: &Bytes, anthropic: bool) -> Response {
        let bearer = h["authorization"]
            .to_str()
            .unwrap()
            .trim_start_matches("Bearer ")
            .to_string();
        let acct = ACCOUNTS
            .into_iter()
            .find(|a| token(a) == bearer)
            .expect("known account")
            .to_string();
        let v: Value = serde_json::from_slice(b).unwrap();
        let model = v["model"].as_str().unwrap_or_default().to_string();
        self.hits
            .lock()
            .unwrap()
            .push((acct.clone(), model.clone()));
        if let Some(r) = self
            .replies
            .lock()
            .unwrap()
            .get(&(acct.clone(), model.clone()))
        {
            return r.response(&model);
        }
        let text = format!("from {acct}");
        if anthropic {
            sse(anthropic_text_sse(&text))
        } else {
            sse(codex_text_sse(&text))
        }
    }

    async fn spawn(&self) -> String {
        let (codex, anthropic) = (self.clone(), self.clone());
        let app = Router::new()
            .route(
                "/backend-api/codex/responses",
                post(move |h: HeaderMap, b: Bytes| {
                    let up = codex.clone();
                    async move { up.answer(&h, &b, false) }
                }),
            )
            .route(
                "/v1/messages",
                post(move |h: HeaderMap, b: Bytes| {
                    let up = anthropic.clone();
                    async move { up.answer(&h, &b, true) }
                }),
            );
        spawn(app).await
    }
}

/// An OpenAI Responses API provider answering every request with `status`.
async fn api_mock(status: u16) -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/responses",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    if status != 200 {
                        return json_resp(
                            status,
                            json!({"error": {"message": "upstream exploded", "type": "server_error"}}),
                        );
                    }
                    json_resp(
                        200,
                        json!({
                            "id": "resp_api",
                            "object": "response",
                            "status": "completed",
                            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "via api"}]}],
                            "usage": {"input_tokens": 3, "output_tokens": 2}
                        }),
                    )
                }
            }
        }),
    );
    (spawn(app).await, rec)
}

/// Accounts `a` and `b` of `provider` (strict priority: `a` first) serving
/// `models`, optionally followed by an API provider tier.
fn build(
    base: &str,
    provider: SubscriptionProvider,
    models: &[&str],
    api: Option<&str>,
) -> Harness {
    let (name, base_key) = match provider {
        SubscriptionProvider::ClaudeCode => ("claude_code", "anthropic_base_url"),
        _ => ("codex", "openai_base_url"),
    };
    let mut toml = format!(
        r#"
        [pollers]
        {base_key} = "{base}"
        "#
    );
    if let Some(api) = api {
        toml.push_str(&format!(
            r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{api}/v1"
        "#
        ));
    }
    for id in ACCOUNTS {
        toml.push_str(&format!(
            r#"
        [[accounts]]
        id = "{id}"
        provider = "{name}"
        http_oauth_enabled = true
        "#
        ));
    }
    for model in models {
        toml.push_str(&format!(
            r#"
        [[models]]
        model = "{model}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "{name}" }}
        "#
        ));
        if api.is_some() {
            toml.push_str(
                r#"
        [[models.tiers]]
        target = { kind = "api_provider_pool", providers = ["oa"] }
        "#,
            );
        }
    }
    let h = Harness::new(&toml);
    if api.is_some() {
        h.add_key("oa", "sk-test-oa-000000001");
    }
    for id in ACCOUNTS {
        h.db.upsert_account(id, provider, "", "active").unwrap();
        let cred = OAuthCredential {
            access_token: token(id).into(),
            ..Default::default()
        };
        h.db.set_account_credential(&h.vault, id, &cred.to_secret(), None)
            .unwrap();
    }
    h
}

fn harness(base: &str) -> Harness {
    build(base, SubscriptionProvider::Codex, &[TERRA, CODEX], None)
}

async fn ask_with(h: &Harness, model: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let (st, _, body) = h
        .post_with(
            "/v1/responses",
            json!({
                "model": model,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "stream": false
            }),
            headers,
        )
        .await;
    (st.as_u16(), String::from_utf8_lossy(&body).to_string())
}

async fn ask(h: &Harness, model: &str) -> (u16, String) {
    ask_with(h, model, &[]).await
}

fn lock(h: &Harness, key: &str) -> Option<(LockKind, String)> {
    h.router
        .locks()
        .get(key, h.router.now())
        .map(|l| (l.kind, l.reason))
}

fn lock_kind(h: &Harness, key: &str) -> Option<LockKind> {
    lock(h, key).map(|(k, _)| k)
}

fn assert_no_locks(h: &Harness) {
    let locks = h.router.locks().snapshot(h.router.now());
    assert!(locks.is_empty(), "{locks:?}");
}

fn refusals(h: &Harness) -> usize {
    h.db.recent_errors(50)
        .unwrap()
        .iter()
        .filter(|e| e.kind == "model_unsupported")
        .count()
}

#[tokio::test]
async fn plan_refusal_fails_over_and_locks_only_the_account_model_pair() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await);
    up.refuse("a", TERRA);

    // 1. `a` refuses the model, `b` serves it on the same request.
    let (st, body) = ask(&h, TERRA).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from b"), "{body}");
    assert_eq!(
        up.hits(),
        vec![("a".into(), TERRA.into()), ("b".into(), TERRA.into())]
    );
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        errors.iter().any(|e| e.target.as_deref() == Some("acct:a")
            && e.kind == "model_unsupported"
            && e.status == Some(400)
            && e.provenance == ErrorProvenance::Upstream
            && e.model.as_deref() == Some(TERRA)),
        "{errors:?}"
    );
    // The lock carries a short fixed reason, never the upstream body.
    assert_eq!(
        lock(&h, &account_model_key("a", TERRA)),
        Some((
            LockKind::Hard,
            "plan does not include this model (model_not_in_accessible_catalog)".to_string()
        ))
    );
    assert_eq!(lock_kind(&h, "acct:a"), None);
    assert_eq!(lock_kind(&h, "acct:b"), None);
    assert_eq!(lock_kind(&h, &account_model_key("b", TERRA)), None);

    // 2. The next request for this model skips `a` without asking it.
    let (st, body) = ask(&h, TERRA).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from b"), "{body}");
    assert_eq!(up.hits_for("a"), 1);

    // 3. Another model on `a` still routes to `a` first.
    let (st, body) = ask(&h, CODEX).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from a"), "{body}");
    assert_eq!(up.hits().last(), Some(&("a".into(), CODEX.into())));
    assert_eq!(up.hits_for("a"), 2);
}

#[tokio::test]
async fn subreason_without_prose_is_a_plan_refusal() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await);
    up.set("a", TERRA, Reply::SubreasonOnly);
    let (st, body) = ask(&h, TERRA).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from b"), "{body}");
    assert_eq!(
        lock_kind(&h, &account_model_key("a", TERRA)),
        Some(LockKind::Hard)
    );
}

#[tokio::test]
async fn every_account_refusing_the_model_returns_400_not_503() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await);
    up.refuse("a", TERRA);
    up.refuse("b", TERRA);

    // 4. Both accounts refuse: the client gets the plan refusal as a 400.
    let (st, body) = ask(&h, TERRA).await;
    assert_eq!(st, 400, "{body}");
    assert!(
        body.contains("not supported when using Codex with a ChatGPT account"),
        "{body}"
    );
    assert_eq!(up.hits().len(), 2);
    assert_eq!(refusals(&h), 2);
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        !errors.iter().any(|e| e.kind == "all_targets_failed"),
        "{errors:?}"
    );
    for id in ACCOUNTS {
        assert_eq!(
            lock_kind(&h, &account_model_key(id, TERRA)),
            Some(LockKind::Hard)
        );
        assert_eq!(lock_kind(&h, &format!("acct:{id}")), None);
    }

    // While the refusals last, later requests get the same 400 without any
    // upstream round trip (not a retryable 503 `no_capacity`).
    let (st, body) = ask(&h, TERRA).await;
    assert_eq!(st, 400, "{body}");
    assert!(body.contains("no account in this route can use"), "{body}");
    assert!(body.contains("model_not_in_accessible_catalog"), "{body}");
    assert_eq!(up.hits().len(), 2);
    let errors = h.db.recent_errors(20).unwrap();
    assert!(
        !errors.iter().any(|e| e.kind == "no_capacity"),
        "{errors:?}"
    );

    // Other models on both accounts are unaffected.
    let (st, body) = ask(&h, CODEX).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from a"), "{body}");
}

#[tokio::test]
async fn exhausted_paid_account_and_refusing_free_account_is_503() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await);
    // `a` (entitled) is out of quota for now; only `b` (free) is tried.
    let now = h.router.now();
    let mut q = AccountQuota::new("a", SubscriptionProvider::Codex, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        100.0,
        Some(now + Duration::hours(5)),
    ));
    h.router.quotas().upsert(q);
    up.refuse("b", TERRA);

    let (st, body) = ask(&h, TERRA).await;
    assert_eq!(st, 503, "{body}");
    assert_eq!(up.hits(), vec![("b".into(), TERRA.into())]);
    assert_eq!(
        lock_kind(&h, &account_model_key("b", TERRA)),
        Some(LockKind::Hard)
    );
    // The next request is still a capacity problem, not a refusal.
    let (st, body) = ask(&h, TERRA).await;
    assert_eq!(st, 503, "{body}");
    assert_eq!(up.hits().len(), 1);
}

#[tokio::test]
async fn generic_400_fails_fast_without_failover_or_locks() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await);
    up.set(
        "a",
        TERRA,
        Reply::Status400(
            json!({"error": {"message": "invalid temperature", "type": "invalid_request_error"}}),
        ),
    );

    // 5. A malformed request is the client's problem: no failover, no lock.
    let (st, body) = ask(&h, TERRA).await;
    assert_eq!(st, 400, "{body}");
    assert!(body.contains("invalid temperature"), "{body}");
    assert_eq!(up.hits_for("a"), 1);
    assert_eq!(up.hits_for("b"), 0);
    assert_no_locks(&h);
    assert_eq!(refusals(&h), 0);
}

#[tokio::test]
async fn echoed_refusal_text_in_a_validation_400_never_locks() {
    // Validation errors echo request values: a caller putting refusal text
    // in a field must not lock the model on every account.
    for echo in [
        json!({"error": {"message": format!("Invalid value: '{}'. Supported values are: 'low', 'high'.", sentence(TERRA)), "type": "invalid_request_error", "param": "reasoning.effort"}}),
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": "input.0.content.0: Input tag 'model_not_in_accessible_catalog requires a paid plan' found using 'type' does not match any of the expected tags"}}),
        json!({"error": {"message": "This model is not available on your plan", "type": "invalid_request_error"}}),
    ] {
        let up = Upstream::default();
        let h = harness(&up.spawn().await);
        up.set("a", TERRA, Reply::Status400(echo.clone()));
        let (st, body) = ask(&h, TERRA).await;
        assert_eq!(st, 400, "{echo}: {body}");
        assert_eq!(up.hits_for("a"), 1, "{echo}");
        assert_eq!(up.hits_for("b"), 0, "{echo}");
        assert_no_locks(&h);
        assert_eq!(refusals(&h), 0, "{echo}");
    }
}

#[tokio::test]
async fn pinned_session_fails_over_rebinds_and_stays_without_waiting() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await);
    let session = [("x-session-id", "s1")];
    let bound = |h: &Harness| {
        h.router
            .affinity()
            .peek(TERRA, "s1", h.router.now(), chrono::Duration::hours(1))
    };

    let (st, body) = ask_with(&h, TERRA, &session).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from a"), "{body}");
    assert_eq!(bound(&h).as_deref(), Some("acct:a"));

    // `a` drops the model from its plan: the pinned session moves to `b`.
    up.refuse("a", TERRA);
    let (st, body) = ask_with(&h, TERRA, &session).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from b"), "{body}");
    assert_eq!(bound(&h).as_deref(), Some("acct:b"));
    assert_eq!(up.hits_for("a"), 2);

    // And stays there: straight to `b`, no wait on `a`, no second refusal.
    let started = Instant::now();
    let (st, body) = ask_with(&h, TERRA, &session).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from b"), "{body}");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert_eq!(up.hits_for("a"), 2);
    assert_eq!(up.hits().last(), Some(&("b".into(), TERRA.into())));
    assert_eq!(refusals(&h), 1);
}

#[tokio::test]
async fn pinned_session_waiting_out_a_short_lock_then_refused_is_400_at_once() {
    // `b` either is already known to refuse the model (pair-locked, never
    // asked) or refuses it on this request.
    for b_locked in [true, false] {
        let up = Upstream::default();
        let h = harness(&up.spawn().await);
        let session = [("x-session-id", "s1")];
        let (st, body) = ask_with(&h, TERRA, &session).await;
        assert_eq!(st, 200, "{body}");
        assert!(body.contains("from a"), "{body}");

        up.refuse("a", TERRA);
        up.refuse("b", TERRA);
        let locks = h.router.locks();
        let now = h.router.now();
        if b_locked {
            locks.observe_rejection(
                &account_model_key("b", TERRA),
                LockKind::Hard,
                now,
                now + Duration::hours(1),
                "plan does not include this model (model_not_in_accessible_catalog)",
            );
        }
        // A short lock on the pinned account: the session waits for it,
        // and its plan skip stays behind in the account's own tier.
        locks.observe_rejection(
            "acct:a",
            LockKind::Transient,
            now,
            now + Duration::milliseconds(300),
            "529",
        );

        // The first request after waiting is the plan refusal, not a 503.
        let started = Instant::now();
        let (st, body) = ask_with(&h, TERRA, &session).await;
        assert_eq!(st, 400, "b_locked={b_locked}: {body}");
        assert!(
            body.contains("not supported when using Codex with a ChatGPT account"),
            "{body}"
        );
        assert!(started.elapsed() >= std::time::Duration::from_millis(250));
        assert_eq!(up.hits_for("a"), 2, "b_locked={b_locked}");
        assert_eq!(up.hits_for("b"), usize::from(!b_locked));
        let errors = h.db.recent_errors(20).unwrap();
        assert!(
            !errors
                .iter()
                .any(|e| e.kind == "all_targets_failed" || e.kind == "no_capacity"),
            "{errors:?}"
        );
        assert_eq!(
            lock_kind(&h, &account_model_key("a", TERRA)),
            Some(LockKind::Hard)
        );

        // Later requests get the same 400 without asking either account.
        let (st, body) = ask_with(&h, TERRA, &session).await;
        assert_eq!(st, 400, "{body}");
        assert!(body.contains("no account in this route can use"), "{body}");
        assert_eq!(up.hits_for("a"), 2);
        assert_eq!(up.hits_for("b"), usize::from(!b_locked));
    }
}

#[tokio::test]
async fn route_test_never_lists_the_waiting_sticky_target_as_skipped() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await);
    let (st, body) = ask_with(&h, TERRA, &[("x-session-id", "s1")]).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from a"), "{body}");

    let locks = h.router.locks();
    let now = h.router.now();
    // The pinned account is briefly locked (the session waits for it); `b`
    // is out of quota and stays skipped.
    locks.observe_rejection(
        "acct:a",
        LockKind::Transient,
        now,
        now + Duration::seconds(5),
        "529",
    );
    locks.observe_rejection(
        "acct:b",
        LockKind::Hard,
        now,
        now + Duration::hours(1),
        "quota",
    );

    let report = pill_router_proxy::route_test(&h.state, TERRA, Some("s1")).await;
    assert!(
        matches!(
            &report.affinity,
            Some(AffinityDecision::WaitThenUse { target, .. }) if target == "acct:a"
        ),
        "{:?}",
        report.affinity
    );
    assert_eq!(report.selected.as_deref(), Some("acct:a"));
    assert_eq!(report.chain, ["acct:a"]);
    assert!(
        report.skipped.iter().all(|(k, _)| k != "acct:a"),
        "{:?}",
        report.skipped
    );
    assert!(
        report
            .skipped
            .iter()
            .any(|(k, why)| k == "acct:b" && why.starts_with("LOCKED:Hard")),
        "{:?}",
        report.skipped
    );
}

#[tokio::test]
async fn refusals_fall_back_to_a_healthy_api_tier() {
    let up = Upstream::default();
    let base = up.spawn().await;
    up.refuse("a", TERRA);
    up.refuse("b", TERRA);
    let (api, rec) = api_mock(200).await;
    let h = build(&base, SubscriptionProvider::Codex, &[TERRA], Some(&api));
    let (st, body) = ask(&h, TERRA).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("via api"), "{body}");
    assert_eq!(rec.count(), 1);
    // Both accounts stay off the model; the API keeps serving it.
    let (st, body) = ask(&h, TERRA).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(rec.count(), 2);
    assert_eq!(up.hits().len(), 2);
}

#[tokio::test]
async fn refusals_with_a_failing_api_tier_are_503() {
    let up = Upstream::default();
    let base = up.spawn().await;
    up.refuse("a", TERRA);
    up.refuse("b", TERRA);
    let (api, rec) = api_mock(500).await;
    let h = build(&base, SubscriptionProvider::Codex, &[TERRA], Some(&api));
    // The API could serve the model once it recovers: a capacity problem.
    let (st, body) = ask(&h, TERRA).await;
    assert_eq!(st, 503, "{body}");
    assert!(rec.count() >= 1);
    assert_eq!(up.hits().len(), 2);
}

#[tokio::test]
async fn anthropic_refusal_with_subreason_fails_over() {
    let up = Upstream::default();
    let h = build(
        &up.spawn().await,
        SubscriptionProvider::ClaudeCode,
        &[OPUS],
        None,
    );
    up.set("a", OPUS, Reply::AnthropicRefusal);
    let (st, _, body) = h
        .post(
            "/v1/messages",
            json!({
                "model": OPUS,
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
    let body = String::from_utf8_lossy(&body).to_string();
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from b"), "{body}");
    assert_eq!(
        up.hits(),
        vec![("a".into(), OPUS.into()), ("b".into(), OPUS.into())]
    );
    assert_eq!(
        lock_kind(&h, &account_model_key("a", OPUS)),
        Some(LockKind::Hard)
    );
    assert_eq!(lock_kind(&h, "acct:a"), None);
}
