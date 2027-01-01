//! A discovered route that leads with its family's built-in owner, over HTTP
//! OAuth: when the owner's upstream does not know the model, only that
//! (account, model) pair is locked and the providers that listed it serve.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::response::Response;
use axum::routing::post;
use chrono::Utc;
use common::*;
use pill_router_core::catalog::{DiscoveredModel, DiscoveredSourceKind};
use pill_router_core::routing::{LockKind, account_key, account_model_key};
use pill_router_core::{OAuthCredential, SubscriptionProvider};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const CC: &str = "cc-a";
const CX: &str = "cx-a";

fn codex_text_sse(text: &str) -> String {
    format!(
        "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_codex\",\"status\":\"in_progress\",\"output\":[]}}}}\n\n\
event: response.output_item.added\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[]}}}}\n\n\
event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"{text}\"}}\n\n\
event: response.output_item.done\ndata: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text}\"}}]}}}}\n\n\
event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_codex\",\"status\":\"completed\",\"output\":[],\"usage\":{{\"input_tokens\":5,\"output_tokens\":2,\"total_tokens\":7}}}}}}\n\n"
    )
}

/// Anthropic's answer for a model its API does not serve.
fn anthropic_not_found(model: &str) -> Value {
    json!({"type": "error", "error": {"type": "not_found_error", "message": format!("model: {model}")}})
}

/// Canned failures by (upstream, model): status and body.
type Replies = HashMap<(&'static str, String), (u16, Value)>;

/// Mock Anthropic `/v1/messages` and Codex `/responses`: per (upstream,
/// model) canned failures, else success naming the upstream.
#[derive(Clone, Default)]
struct Upstream {
    replies: Arc<Mutex<Replies>>,
    hits: Arc<Mutex<Vec<(&'static str, String)>>>,
}

impl Upstream {
    fn fail(&self, upstream: &'static str, model: &str, status: u16, body: Value) {
        self.replies
            .lock()
            .unwrap()
            .insert((upstream, model.into()), (status, body));
    }

    fn hits(&self, upstream: &str, model: &str) -> usize {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|(u, m)| *u == upstream && m == model)
            .count()
    }

    fn answer(&self, upstream: &'static str, b: &Bytes) -> Response {
        let v: Value = serde_json::from_slice(b).unwrap();
        let model = v["model"].as_str().unwrap_or_default().to_string();
        self.hits.lock().unwrap().push((upstream, model.clone()));
        if let Some((status, body)) = self.replies.lock().unwrap().get(&(upstream, model)) {
            return json_resp(*status, body.clone());
        }
        let text = format!("from {upstream}");
        if upstream == "anthropic" {
            sse(anthropic_text_sse(&text))
        } else {
            sse(codex_text_sse(&text))
        }
    }

    async fn spawn(&self) -> String {
        let (codex, anthropic) = (self.clone(), self.clone());
        spawn(
            Router::new()
                .route(
                    "/backend-api/codex/responses",
                    post(move |b: Bytes| {
                        let up = codex.clone();
                        async move { up.answer("codex", &b) }
                    }),
                )
                .route(
                    "/v1/messages",
                    post(move |b: Bytes| {
                        let up = anthropic.clone();
                        async move { up.answer("anthropic", &b) }
                    }),
                ),
        )
        .await
    }
}

/// One Claude Code and one Codex account, both over HTTP OAuth, and an
/// explicit route that tries Claude Code before Codex.
fn harness(base: &str) -> Harness {
    let toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{base}"
        openai_base_url = "{base}"

        [[accounts]]
        id = "{CC}"
        provider = "claude_code"
        http_oauth_enabled = true

        [[accounts]]
        id = "{CX}"
        provider = "codex"
        http_oauth_enabled = true

        [[models]]
        model = "claude-explicit"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "codex" }}
        "#
    );
    let h = Harness::new(&toml);
    for (id, provider) in [
        (CC, SubscriptionProvider::ClaudeCode),
        (CX, SubscriptionProvider::Codex),
    ] {
        h.db.upsert_account(id, provider, "", "active").unwrap();
        let cred = OAuthCredential {
            access_token: format!("at-owner-test-{id}").into(),
            ..Default::default()
        };
        h.db.set_account_credential(&h.vault, id, &cred.to_secret(), None)
            .unwrap();
    }
    h
}

/// The Codex account lists `model` (a foreign family's id).
fn codex_lists(h: &Harness, model: &str) {
    h.router.catalog().upsert_models([DiscoveredModel {
        source_kind: DiscoveredSourceKind::Subscription,
        source_id: CX.into(),
        origin: Default::default(),
        model_id: model.into(),
        display_name: None,
        image_generation: false,
        efforts: Vec::new(),
        default_effort: None,
        speeds: Vec::new(),
        default_speed: None,
        context_window: None,
        first_seen_at: Utc::now(),
        last_seen_at: Utc::now(),
    }]);
}

async fn ask(h: &Harness, model: &str) -> (u16, String) {
    let (st, _, body) = h
        .post(
            "/v1/responses",
            json!({
                "model": model,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "stream": false
            }),
        )
        .await;
    (st.as_u16(), String::from_utf8_lossy(&body).to_string())
}

fn lock_kind(h: &Harness, key: &str) -> Option<LockKind> {
    h.router.locks().get(key, h.router.now()).map(|l| l.kind)
}

#[tokio::test]
async fn unlisted_owner_not_found_fails_over_to_the_listing_provider() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await);
    let model = "claude-opus-9-thinking";
    codex_lists(&h, model);
    up.fail("anthropic", model, 404, anthropic_not_found(model));
    let plan = h
        .router
        .plan_readonly(&h.state.config.current(), model, None)
        .unwrap();
    assert_eq!(plan.source.label(), "discovered");

    // The owner is tried first, does not know the model, and the provider
    // that listed it serves the same request.
    let (st, body) = ask(&h, model).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from codex"), "{body}");
    assert_eq!(up.hits("anthropic", model), 1);
    assert_eq!(up.hits("codex", model), 1);

    // Only the (account, model) pair is locked; the lock carries the short
    // reason, never the upstream body.
    let pair = account_model_key(CC, model);
    assert_eq!(lock_kind(&h, &pair), Some(LockKind::Hard));
    let reason = h.router.locks().get(&pair, h.router.now()).unwrap().reason;
    assert!(!reason.contains("not_found_error"), "{reason}");
    assert_eq!(lock_kind(&h, &account_key(CC)), None);
    assert_eq!(h.router.catalog().negative_len(), 0);

    // The repeat skips the owner without another round trip.
    let (st, body) = ask(&h, model).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(up.hits("anthropic", model), 1);
    assert_eq!(up.hits("codex", model), 2);

    // The owner account keeps serving its own models.
    let (st, body) = ask(&h, "claude-opus-5-5").await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("from anthropic"), "{body}");
}

#[tokio::test]
async fn every_tier_not_found_answers_the_upstream_status() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await);
    let model = "claude-gone";
    codex_lists(&h, model);
    up.fail("anthropic", model, 404, anthropic_not_found(model));
    up.fail(
        "codex",
        model,
        404,
        json!({"error": {"code": "model_not_found", "message": format!("The model `{model}` does not exist")}}),
    );
    let (st, body) = ask(&h, model).await;
    assert_eq!(st, 404, "{body}");
    assert_eq!(up.hits("anthropic", model), 1);
    assert_eq!(up.hits("codex", model), 1);
    assert_eq!(
        lock_kind(&h, &account_model_key(CC, model)),
        Some(LockKind::Hard)
    );
    assert_eq!(
        lock_kind(&h, &account_model_key(CX, model)),
        Some(LockKind::Hard)
    );
    assert_eq!(lock_kind(&h, &account_key(CC)), None);
    assert_eq!(lock_kind(&h, &account_key(CX)), None);
}

#[tokio::test]
async fn explicit_and_wildcard_routes_keep_ending_on_not_found() {
    let up = Upstream::default();
    let h = harness(&up.spawn().await);

    // Explicit: the 404 goes to the client; the next tier is not tried and
    // nothing is locked.
    up.fail(
        "anthropic",
        "claude-explicit",
        404,
        anthropic_not_found("claude-explicit"),
    );
    let (st, body) = ask(&h, "claude-explicit").await;
    assert_eq!(st, 404, "{body}");
    assert_eq!(up.hits("anthropic", "claude-explicit"), 1);
    assert_eq!(up.hits("codex", "claude-explicit"), 0);
    let locks = h.router.locks().snapshot(h.router.now());
    assert!(locks.is_empty(), "{locks:?}");

    // Wildcard: the 404 goes to the client and the name is cached as
    // unknown, with no (account, model) lock.
    let wild = "claude-wild-9";
    up.fail("anthropic", wild, 404, anthropic_not_found(wild));
    let (st, body) = ask(&h, wild).await;
    assert_eq!(st, 404, "{body}");
    assert_eq!(up.hits("anthropic", wild), 1);
    assert_eq!(up.hits("codex", wild), 0);
    assert!(h.router.catalog().is_negative(wild, h.router.now()));
    assert_eq!(lock_kind(&h, &account_model_key(CC, wild)), None);
    let locks = h.router.locks().snapshot(h.router.now());
    assert!(locks.is_empty(), "{locks:?}");
}
