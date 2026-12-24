//! Sound through the real router: the Host/Origin guard, the API key gate
//! and the exposed-bind refusal. Its own behaviour is tested in
//! `crates/proxy/tests/sound.rs`.

mod common;

use chrono::{Duration, Utc};
use common::*;
use pill_router_core::config::{ApiAuthMode, RouterConfig};
use pill_router_core::storage::NewApiKey;
use serde_json::{Value, json};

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
