//! Browser CSRF / DNS-rebinding guards, ACP remote refusal, auth gate
//! independence and admin input hardening.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;
use pill_router_core::config::McpAuthMode;
use serde_json::{Value, json};

fn raw(method: &str, uri: &str, headers: &[(&str, &str)], body: &str) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;

#[tokio::test]
async fn cross_origin_mcp_post_is_rejected() {
    let h = harness().await;
    let r = send(
        &h.app,
        raw(
            "POST",
            "/mcp",
            &[
                ("host", "127.0.0.1:8317"),
                ("origin", "https://evil.example"),
                ("content-type", "application/json"),
            ],
            INIT,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);

    // Same-origin (the portal itself) is fine.
    let r = send(
        &h.app,
        raw(
            "POST",
            "/mcp",
            &[
                ("host", "127.0.0.1:8317"),
                ("origin", "http://127.0.0.1:8317"),
                ("content-type", "application/json"),
            ],
            INIT,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
}

#[tokio::test]
async fn non_json_mcp_post_is_rejected() {
    let h = harness().await;
    // A `no-cors` simple request: text/plain with a JSON-looking body.
    let r = send(
        &h.app,
        raw(
            "POST",
            "/mcp",
            &[("host", "localhost:8317"), ("content-type", "text/plain")],
            INIT,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{}", r.text);
    let r = send(
        &h.app,
        raw("POST", "/mcp", &[("host", "localhost:8317")], INIT),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn dns_rebound_host_is_rejected() {
    let h = harness().await;
    for uri in ["/mcp", "/api/accounts", "/v1/models", "/acp"] {
        let method = if uri == "/mcp" { "POST" } else { "GET" };
        let r = send(
            &h.app,
            raw(
                method,
                uri,
                &[
                    ("host", "evil.example:8317"),
                    ("content-type", "application/json"),
                ],
                INIT,
            ),
        )
        .await;
        assert_eq!(
            r.status,
            StatusCode::MISDIRECTED_REQUEST,
            "{uri}: {}",
            r.text
        );
    }
    // Configured extra host is accepted.
    h.services
        .config
        .update(|c| {
            c.server.allowed_hosts = vec!["router.lan".into()];
            Ok(())
        })
        .unwrap();
    let r = send(&h.app, get("/api/accounts", &[("host", "router.lan:8317")])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
}

#[tokio::test]
async fn cross_origin_acp_websocket_upgrade_is_rejected() {
    let h = harness().await;
    let r = send(
        &h.app,
        raw(
            "GET",
            "/acp/ws",
            &[
                ("host", "127.0.0.1:8317"),
                ("origin", "https://evil.example"),
                ("connection", "upgrade"),
                ("upgrade", "websocket"),
                ("sec-websocket-version", "13"),
                ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ],
            "",
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
}

#[tokio::test]
async fn admin_state_change_requires_json_or_csrf_header() {
    let h = harness().await;
    let body = r#"{"enabled":false}"#;
    let r = send(
        &h.app,
        raw(
            "PATCH",
            "/api/accounts/cc-1",
            &[("content-type", "text/plain")],
            body,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{}", r.text);
    let r = send(
        &h.app,
        raw(
            "POST",
            "/api/auth/logout",
            &[("content-type", "application/x-www-form-urlencoded")],
            "",
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    // The custom header is not settable by a cross-site simple request.
    let r = send(
        &h.app,
        raw(
            "POST",
            "/api/auth/logout",
            &[("x-pill-router-csrf", "1")],
            "",
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
}

#[tokio::test]
async fn non_object_admin_bodies_are_400_not_panics() {
    let h = harness().await;
    for (method, uri) in [
        ("PATCH", "/api/accounts/cc-1"),
        ("PUT", "/api/models/gpt-test"),
        ("PUT", "/api/providers/mock"),
        ("POST", "/api/route/test"),
    ] {
        for body in [json!([1, 2]), json!("x"), json!(7)] {
            let r = send(&h.app, json_req(method, uri, body, &[])).await;
            assert_eq!(
                r.status,
                StatusCode::BAD_REQUEST,
                "{method} {uri}: {}",
                r.text
            );
        }
    }
}

#[tokio::test]
async fn security_headers_on_portal_and_api() {
    let h = harness().await;
    for uri in ["/", "/api/auth/status"] {
        let r = send(&h.app, get(uri, &[])).await;
        let csp = r
            .headers
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(csp.contains("frame-ancestors 'none'"), "{uri}: {csp}");
        // Only pages carry the full page policy; other answers keep the short one.
        assert_eq!(csp.contains("default-src 'self'"), uri == "/", "{csp}");
        assert!(!csp.contains("unsafe"), "{uri}: {csp}");
    }
    // Every client route is the same page, so it has the same policy.
    let page = send(&h.app, get("/", &[])).await;
    let route = send(&h.app, get("/accounts", &[])).await;
    assert_eq!(
        page.headers["content-security-policy"],
        route.headers["content-security-policy"]
    );
}

#[tokio::test]
async fn acp_is_refused_on_exposed_bind_without_api_auth() {
    let h = harness().await;
    h.services.auth.set_effective_bind("0.0.0.0:8317");
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/acp",
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "acp_remote_refused");

    // Explicit opt-in restores it.
    h.services
        .config
        .update(|c| {
            c.server.allow_insecure_remote = true;
            Ok(())
        })
        .unwrap();
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/acp",
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            &[],
        ),
    )
    .await;
    assert_ne!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
}

#[tokio::test]
async fn data_plane_accepts_bodies_beyond_axum_default_limit() {
    let h = harness().await;
    // ~3 MiB of prompt: above axum's 2 MiB default, below the 64 MiB data-plane limit.
    let big = "x".repeat(3 * 1024 * 1024);
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/v1/chat/completions",
            json!({"model": "gpt-test", "messages": [{"role": "user", "content": big}]}),
            &[],
        ),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        &r.text[..r.text.len().min(300)]
    );
    // The control plane stays tight.
    let r = send(
        &h.app,
        json_req("POST", "/api/route/test", json!({"model": big}), &[]),
    )
    .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn mcp_jsonrpc_edge_cases() {
    let h = harness().await;
    // Parse error -> HTTP 400 with a JSON-RPC parse error.
    let r = send(
        &h.app,
        raw(
            "POST",
            "/mcp",
            &[("content-type", "application/json")],
            "{nope",
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.body["error"]["code"], -32700);
    // `id: null` is a request, answered with id null.
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/mcp",
            json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["id"], Value::Null);
    assert!(r.body["result"].is_object());
    // Notifications get 202 and no body.
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/mcp",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    assert!(r.text.is_empty());
}

#[tokio::test]
async fn account_ids_are_validated_and_remove_checks_existence() {
    let h = harness().await;
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "account_remove", "arguments": {"account_id": "../cc-1"}}),
        None,
    )
    .await;
    assert_eq!(r.body["result"]["isError"], true, "{}", r.text);
    // A well-formed but unknown id is NotFound and touches nothing on disk.
    let home = h
        .services
        .config
        .current()
        .server
        .data_dir
        .join("homes")
        .join("claude_code")
        .join("cc-ghost");
    std::fs::create_dir_all(&home).unwrap();
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "account_remove", "arguments": {"account_id": "cc-ghost"}}),
        None,
    )
    .await;
    assert_eq!(r.body["result"]["isError"], true, "{}", r.text);
    assert!(home.exists(), "unknown account must not delete a home dir");
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "api_provider_upsert", "arguments": {
            "id": "Bad.Provider", "dialect": "openai_chat", "base_url": "https://example.invalid"
        }}),
        None,
    )
    .await;
    assert_eq!(r.body["result"]["isError"], true, "{}", r.text);
}

#[tokio::test]
async fn health_check_is_admin_only() {
    let h = harness().await;
    let tok = h
        .services
        .db
        .create_mcp_token("ro", pill_router_core::storage::McpScope::ReadOnly, None)
        .unwrap()
        .1;
    h.services
        .config
        .update(|c| {
            c.auth.mcp = McpAuthMode::BearerTokens;
            Ok(())
        })
        .unwrap();
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "account_health_check", "arguments": {}}),
        Some(tok.expose()),
    )
    .await;
    assert_eq!(r.body["error"]["code"], -32003, "{}", r.text);
}

#[tokio::test]
async fn exposed_bind_refuses_open_admin_mcp_and_subscription_routes() {
    let h = harness().await;
    h.services.auth.set_effective_bind("0.0.0.0:8317");
    let chat = |model: &str, key: Option<&str>| {
        let auth = key.map(|k| format!("Bearer {k}"));
        let mut hdrs: Vec<(&str, &str)> = Vec::new();
        if let Some(a) = auth.as_deref() {
            hdrs.push(("authorization", a));
        }
        let req = json_req(
            "POST",
            "/v1/chat/completions",
            json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}),
            &hdrs,
        );
        send(&h.app, req)
    };

    // Open portal, open MCP and unauthenticated subscription routes: refused.
    let r = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "admin_remote_refused");
    let r = mcp(&h.app, "ping", json!({}), None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "mcp_remote_refused");
    let r = chat("claude-opus-5-5", None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert!(r.text.contains("subscription"), "{}", r.text);
    // API-provider-only routes and the portal status stay reachable.
    assert_eq!(chat("gpt-test", None).await.status, StatusCode::OK);
    assert_eq!(
        send(&h.app, get("/api/auth/status", &[])).await.status,
        StatusCode::OK
    );

    // Enabling each gate's auth restores its surface.
    h.services
        .db
        .set_portal_password_hash(Some(
            &pill_router::auth::hash_password("portal-pass-123").unwrap(),
        ))
        .unwrap();
    let (_, key) = h
        .services
        .db
        .create_api_key(&pill_router_core::storage::NewApiKey {
            name: "k".into(),
            ..Default::default()
        })
        .unwrap();
    let (_, tok) = h
        .services
        .db
        .create_mcp_token("t", pill_router_core::storage::McpScope::Admin, None)
        .unwrap();
    h.services
        .config
        .update(|c| {
            // No real harness: the subscription tier fails fast and falls back.
            c.harness.binaries.insert(
                pill_router_core::SubscriptionProvider::ClaudeCode,
                pill_router_core::config::HarnessBinary {
                    path: "/nonexistent/harness".into(),
                    args: vec![],
                },
            );
            c.auth.api = pill_router_core::config::ApiAuthMode::ApiKeys;
            c.auth.portal = pill_router_core::config::PortalAuthMode::Password;
            c.auth.mcp = McpAuthMode::BearerTokens;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        send(&h.app, get("/api/overview", &[])).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        mcp(&h.app, "ping", json!({}), Some(tok.expose()))
            .await
            .status,
        StatusCode::OK
    );
    let r = chat("claude-opus-5-5", Some(key.expose())).await;
    assert_ne!(r.status, StatusCode::FORBIDDEN, "{}", r.text);

    // Explicit opt-in with every gate open also restores them.
    h.services
        .config
        .update(|c| {
            c.auth.api = pill_router_core::config::ApiAuthMode::None;
            c.auth.portal = pill_router_core::config::PortalAuthMode::None;
            c.auth.mcp = McpAuthMode::None;
            c.server.allow_insecure_remote = true;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        send(&h.app, get("/api/overview", &[])).await.status,
        StatusCode::OK
    );
    assert_eq!(
        mcp(&h.app, "ping", json!({}), None).await.status,
        StatusCode::OK
    );
    let r = chat("claude-opus-5-5", None).await;
    assert_ne!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
}

#[tokio::test]
async fn exposed_bind_refuses_subscription_image_routes() {
    let h = harness().await;
    h.services.auth.set_effective_bind("0.0.0.0:8317");
    h.services
        .config
        .update(|c| {
            // No real harness: an allowed subscription tier fails fast.
            c.harness.binaries.insert(
                pill_router_core::SubscriptionProvider::ClaudeCode,
                pill_router_core::config::HarnessBinary {
                    path: "/nonexistent/harness".into(),
                    args: vec![],
                },
            );
            let route = c
                .models
                .iter_mut()
                .find(|m| m.model == "claude-opus-5-5")
                .expect("subscription route");
            route.image_generation = true;
            Ok(())
        })
        .unwrap();
    let image = || {
        send(
            &h.app,
            json_req(
                "POST",
                "/v1/images/generations",
                json!({"model": "claude-opus-5-5", "prompt": "a red square"}),
                &[],
            ),
        )
    };

    // Exposed bind, auth.api = none, no opt-in: refused before any harness runs.
    let r = image().await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "permission_error", "{}", r.text);
    assert!(r.text.contains("subscription"), "{}", r.text);

    // Explicit opt-in lifts the refusal (the request then fails elsewhere).
    h.services
        .config
        .update(|c| {
            c.server.allow_insecure_remote = true;
            Ok(())
        })
        .unwrap();
    let r = image().await;
    assert_ne!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
}
