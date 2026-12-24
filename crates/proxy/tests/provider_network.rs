//! Which addresses an API provider's requests may reach: by its `network`
//! mark, and never a link-local or metadata one.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use pill_router_core::credentials::OAuthCredential;
use pill_router_core::netguard::{HostLookup, LookupFuture, Refusal};
use pill_router_core::{OutboundClient, SubscriptionProvider};
use serde_json::{Value, json};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

/// Answers every name with these addresses.
struct Names(Vec<IpAddr>);

impl HostLookup for Names {
    fn lookup(&self, _: &str) -> LookupFuture {
        let ips = self.0.clone();
        Box::pin(async move { Ok(ips) })
    }
}

async fn upstream(rec: Recorder) -> String {
    let chat = {
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| async move {
            rec.record(&h, &b);
            json_resp(
                200,
                json!({"id": "c", "object": "chat.completion", "model": "m",
                       "choices": [{"index": 0, "finish_reason": "stop",
                                    "message": {"role": "assistant", "content": "pong"}}],
                       "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}),
            )
        }
    };
    let images = move |h: HeaderMap, b: Bytes| async move {
        rec.record(&h, &b);
        json_resp(200, json!({"data": [{"b64_json": "iVBORw0KGgo="}]}))
    };
    spawn(
        Router::new()
            .route("/chat/completions", post(chat))
            .route("/images/generations", post(images)),
    )
    .await
}

/// Provider `first` at `url` with `mark`, then `second` at `next`.
fn harness(url: &str, mark: &str, next: &str, ips: &[&str]) -> Harness {
    let h = Harness::with_http(
        &format!(
            r#"
            [[api_providers]]
            id = "first"
            dialect = "openai_chat"
            base_url = "{url}"
            {mark}
            [[api_providers]]
            id = "second"
            dialect = "openai_chat"
            base_url = "{next}"
            [[models]]
            model = "m"
            image_generation = true
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["first"] }}
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["second"] }}
            "#
        ),
        HarnessOpts::default(),
        Some(OutboundClient::with_lookup(
            Duration::from_secs(10),
            Arc::new(Names(ips.iter().map(|ip| ip.parse().unwrap()).collect())),
        )),
    );
    h.add_key("first", "sk-test-first-0001");
    h
}

const CHAT: &str = "/v1/chat/completions";
const IMAGES: &str = "/v1/images/generations";

fn body(path: &str) -> Value {
    if path == IMAGES {
        json!({"model": "m", "prompt": "a cat"})
    } else {
        json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]})
    }
}

const PUBLIC: &str = "network = \"public\"";
const LOCAL: &str = "network = \"local\"";

#[tokio::test]
async fn a_refused_provider_gets_nothing_and_the_next_one_answers() {
    let not_public = Refusal::NotPublic.to_string();
    let never = Refusal::NeverAllowed.to_string();
    // `{port}`: the port the first upstream really listens on.
    for (url, mark, ips, why) in [
        // Public when it was saved; its name leads to this machine now.
        (
            "http://api.example.test:{port}",
            PUBLIC,
            &["127.0.0.1"][..],
            &not_public,
        ),
        (
            "http://api.example.test:{port}",
            PUBLIC,
            &["8.8.8.8", "127.0.0.1"],
            &not_public,
        ),
        ("http://127.0.0.1:{port}", PUBLIC, &[], &not_public),
        (
            "http://api.example.test:{port}",
            "",
            &["127.0.0.1", "169.254.169.254"],
            &never,
        ),
        (
            "http://api.example.test:{port}",
            LOCAL,
            &["127.0.0.1", "fd00:ec2::23"],
            &never,
        ),
        ("http://169.254.169.254:{port}", "", &[], &never),
        ("http://[::ffff:100.100.100.200]:{port}", LOCAL, &[], &never),
    ] {
        for path in [CHAT, IMAGES] {
            let (first, second) = (Recorder::default(), Recorder::default());
            let up = upstream(first.clone()).await;
            let url = url.replace("{port}", up.rsplit_once(':').unwrap().1);
            let h = harness(&url, mark, &upstream(second.clone()).await, ips);
            let (status, _, reply) = h.post(path, body(path)).await;
            let reply = String::from_utf8_lossy(&reply);
            assert_eq!(status, 200, "{url} {path}: {reply}");
            assert_eq!((first.count(), second.count()), (0, 1), "{url} {path}");
            let errors = h.db.recent_errors(10).unwrap();
            assert!(
                errors
                    .iter()
                    .any(|e| e.target.as_deref() == Some("api:first") && e.message.contains(why)),
                "{url} {path}: {errors:?}"
            );
        }
    }
}

#[tokio::test]
async fn local_and_unmarked_providers_are_served_on_a_local_address() {
    for (host, mark) in [
        ("api.example.test", LOCAL),
        ("api.example.test", ""),
        ("127.0.0.1", LOCAL),
        ("127.0.0.1", ""),
    ] {
        for path in [CHAT, IMAGES] {
            let (first, second) = (Recorder::default(), Recorder::default());
            let up = upstream(first.clone()).await;
            let url = up.replace("127.0.0.1", host);
            let next = upstream(second.clone()).await;
            // Names on a local network often have a link-local address too.
            let h = harness(&url, mark, &next, &["fe80::1c", "127.0.0.1"]);
            let (status, _, _) = h.post(path, body(path)).await;
            assert_eq!(status, 200, "{host} {mark} {path}");
            assert_eq!(
                (first.count(), second.count()),
                (1, 0),
                "{host} {mark} {path}"
            );
            assert_eq!(
                first.last_headers()["authorization"],
                "Bearer sk-test-first-0001"
            );
        }
    }
}

#[tokio::test]
async fn account_completions_only_go_to_allowed_base_urls() {
    let rec = Recorder::default();
    let hit = rec.clone();
    let app = Router::new().fallback(move |h: HeaderMap, b: Bytes| {
        let hit = hit.clone();
        async move {
            hit.record(&h, &b);
            json_resp(500, json!({}))
        }
    });
    let base = spawn(app).await;
    let port = base.rsplit_once(':').unwrap().1;
    // The last one is allowed: the request does get to the server.
    for (url, ips, sent) in [
        (
            format!("http://api.example.test:{port}"),
            &["127.0.0.1"][..],
            false,
        ),
        (format!("{base}/?q=1"), &["127.0.0.1"], false),
        (
            format!("http://localhost:{port}"),
            &["127.0.0.1", "192.168.1.10"],
            false,
        ),
        (
            format!("http://localhost:{port}"),
            &["127.0.0.1", "169.254.169.254"],
            false,
        ),
        (format!("http://localhost:{port}"), &["127.0.0.1"], true),
    ] {
        for (id, provider, path, body) in [
            (
                "cc",
                SubscriptionProvider::ClaudeCode,
                "/v1/messages",
                json!({"model": "m", "max_tokens": 16,
                       "messages": [{"role": "user", "content": "hi"}]}),
            ),
            (
                "cx",
                SubscriptionProvider::Codex,
                "/v1/responses",
                json!({"model": "m", "input": "hi"}),
            ),
        ] {
            let before = rec.count();
            let h = Harness::with_http(
                &format!(
                    r#"
                    [pollers]
                    anthropic_base_url = "{url}"
                    openai_base_url = "{url}"
                    [[accounts]]
                    id = "{id}"
                    provider = "{provider}"
                    http_oauth_enabled = true
                    [[models]]
                    model = "m"
                    [[models.tiers]]
                    target = {{ kind = "subscription_pool", provider = "{provider}" }}
                    "#
                ),
                HarnessOpts::default(),
                Some(OutboundClient::with_lookup(
                    Duration::from_secs(10),
                    Arc::new(Names(ips.iter().map(|ip| ip.parse().unwrap()).collect())),
                )),
            );
            h.db.upsert_account(id, provider, "", "active").unwrap();
            let cred = OAuthCredential {
                access_token: "at-secret".into(),
                ..Default::default()
            };
            h.db.set_account_credential(&h.vault, id, &cred.to_secret(), None)
                .unwrap();
            let (status, _, reply) = h.post(path, body).await;
            let reply = String::from_utf8_lossy(&reply);
            assert_ne!(status, 200, "{url} {id}: {reply}");
            assert_eq!(rec.count() > before, sent, "{url} {ips:?} {id}: {reply}");
        }
    }
}
