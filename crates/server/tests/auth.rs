//! The three auth gates are independent: every on/off combination only affects
//! its own surface.

mod common;

use common::*;
use pill_router_core::config::{ApiAuthMode, McpAuthMode, PortalAuthMode};
use pill_router_core::storage::{McpScope, NewApiKey};
use serde_json::json;

fn set_modes(h: &Harness, api: bool, portal: bool, mcp_on: bool) {
    h.services
        .config
        .update(|c| {
            c.auth.api = if api {
                ApiAuthMode::ApiKeys
            } else {
                ApiAuthMode::None
            };
            c.auth.portal = if portal {
                PortalAuthMode::Password
            } else {
                PortalAuthMode::None
            };
            c.auth.mcp = if mcp_on {
                McpAuthMode::BearerTokens
            } else {
                McpAuthMode::None
            };
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn all_eight_combinations_are_independent() {
    let h = harness().await;
    h.services
        .db
        .set_portal_password_hash(Some(
            &pill_router::auth::hash_password("portal-pass-123").unwrap(),
        ))
        .unwrap();
    let (_, key) = h
        .services
        .db
        .create_api_key(&NewApiKey {
            name: "k".into(),
            ..Default::default()
        })
        .unwrap();
    let (_, tok) = h
        .services
        .db
        .create_mcp_token("t", McpScope::Admin, None)
        .unwrap();
    let key_hdr = format!("Bearer {}", key.expose());

    for mask in 0..8u8 {
        let (api, portal, mcp_on) = (mask & 1 != 0, mask & 2 != 0, mask & 4 != 0);
        set_modes(&h, api, portal, mcp_on);

        let models = send(&h.app, get("/v1/models", &[])).await;
        assert_eq!(
            models.status,
            if api { 401 } else { 200 },
            "api={api} {}",
            models.text
        );
        let admin = send(&h.app, get("/api/models", &[])).await;
        assert_eq!(
            admin.status,
            if portal { 401 } else { 200 },
            "portal={portal} {}",
            admin.text
        );
        let m = mcp(&h.app, "ping", json!({}), None).await;
        assert_eq!(m.status, if mcp_on { 401 } else { 200 }, "mcp={mcp_on}");

        // valid credentials always pass their own gate
        let models = send(&h.app, get("/v1/models", &[("authorization", &key_hdr)])).await;
        assert_eq!(models.status, 200);
        let m = mcp(&h.app, "ping", json!({}), Some(tok.expose())).await;
        assert_eq!(m.status, 200);

        // the open portal endpoints and the UI shell stay reachable
        assert_eq!(send(&h.app, get("/api/auth/status", &[])).await.status, 200);
        assert_eq!(send(&h.app, get("/", &[])).await.status, 200);
        assert_eq!(send(&h.app, get("/healthz", &[])).await.status, 200);
    }
}

#[tokio::test]
async fn api_keys_enforce_allowlist_cap_expiry_and_header_variants() {
    let h = harness().await;
    set_modes(&h, true, false, false);
    let db = &h.services.db;
    let (_, scoped) = db
        .create_api_key(&NewApiKey {
            name: "scoped".into(),
            allowed_models: vec!["gpt-test".into()],
            ..Default::default()
        })
        .unwrap();
    let body = json!({"model": "claude-opus-5-5", "messages": [{"role": "user", "content": "hi"}]});
    let denied = send(
        &h.app,
        json_req(
            "POST",
            "/v1/chat/completions",
            body,
            &[("x-api-key", scoped.expose())],
        ),
    )
    .await;
    assert_eq!(denied.status, 403, "{}", denied.text);

    let (capped_rec, capped) = db
        .create_api_key(&NewApiKey {
            name: "capped".into(),
            monthly_cap_usd: Some(0.5),
            ..Default::default()
        })
        .unwrap();
    db.add_api_key_spend(&capped_rec.id, 1.0, chrono::Utc::now())
        .unwrap();
    let r = send(&h.app, get("/v1/models", &[("x-api-key", capped.expose())])).await;
    assert_eq!(r.status, 429);

    let (_, expired) = db
        .create_api_key(&NewApiKey {
            name: "old".into(),
            expires_at: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        send(
            &h.app,
            get("/v1/models", &[("x-api-key", expired.expose())])
        )
        .await
        .status,
        401
    );

    let (_, limited) = db
        .create_api_key(&NewApiKey {
            name: "rl".into(),
            rate_limit_rpm: Some(2),
            ..Default::default()
        })
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            send(
                &h.app,
                get("/v1/models", &[("x-goog-api-key", limited.expose())])
            )
            .await
            .status,
            200
        );
    }
    assert_eq!(
        send(
            &h.app,
            get("/v1/models", &[("x-goog-api-key", limited.expose())])
        )
        .await
        .status,
        429
    );
}

#[tokio::test]
async fn portal_password_login_cookie_logout() {
    let h = harness().await;
    // enabling password mode without a password is refused
    let r = send(
        &h.app,
        json_req(
            "PUT",
            "/api/auth/settings",
            json!({"portal": "password"}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.text);

    let r = send(
        &h.app,
        json_req(
            "PUT",
            "/api/auth/settings",
            json!({"portal": "password", "password": "hunter2-hunter2"}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["portal"], "password");
    assert!(!r.text.contains("hunter2"));

    assert_eq!(send(&h.app, get("/api/overview", &[])).await.status, 401);
    let wrong = send(
        &h.app,
        json_req(
            "POST",
            "/api/auth/login",
            json!({"password": "nope-nope"}),
            &[],
        ),
    )
    .await;
    assert_eq!(wrong.status, 401);

    let ok = send(
        &h.app,
        json_req(
            "POST",
            "/api/auth/login",
            json!({"password": "hunter2-hunter2"}),
            &[],
        ),
    )
    .await;
    assert_eq!(ok.status, 200);
    let cookie = ok
        .headers
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax"));
    let pair = cookie.split(';').next().unwrap().to_string();

    let overview = send(&h.app, get("/api/overview", &[("cookie", &pair)])).await;
    assert_eq!(overview.status, 200, "{}", overview.text);
    assert_no_secrets(&overview.text);
    let status = send(&h.app, get("/api/auth/status", &[("cookie", &pair)])).await;
    assert_eq!(status.body["authenticated"], true);

    // forged / tampered cookie
    let forged = format!("{}x", pair);
    assert_eq!(
        send(&h.app, get("/api/overview", &[("cookie", &forged)]))
            .await
            .status,
        401
    );

    let out = send(
        &h.app,
        json_req("POST", "/api/auth/logout", json!({}), &[("cookie", &pair)]),
    )
    .await;
    assert_eq!(out.status, 200);
    assert_eq!(
        send(&h.app, get("/api/overview", &[("cookie", &pair)]))
            .await
            .status,
        401
    );

    // Admin API tokens are shown exactly once and stored hashed.
    let ok = send(
        &h.app,
        json_req(
            "POST",
            "/api/auth/login",
            json!({"password": "hunter2-hunter2"}),
            &[],
        ),
    )
    .await;
    let pair = ok
        .headers
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let created = send(
        &h.app,
        json_req(
            "POST",
            "/api/auth/keys",
            json!({"name": "ide"}),
            &[("cookie", &pair)],
        ),
    )
    .await;
    let plain = created.body["secret_once"].as_str().unwrap().to_string();
    assert!(plain.starts_with("pr-"));
    let listed = send(&h.app, get("/api/auth/keys", &[("cookie", &pair)])).await;
    assert!(!listed.text.contains(&plain));
    let tok = send(
        &h.app,
        json_req(
            "POST",
            "/api/auth/mcp-tokens",
            json!({"name": "agent", "scope": "read_only"}),
            &[("cookie", &pair)],
        ),
    )
    .await;
    let tplain = tok.body["secret_once"].as_str().unwrap().to_string();
    let tlisted = send(&h.app, get("/api/auth/mcp-tokens", &[("cookie", &pair)])).await;
    assert!(!tlisted.text.contains(&tplain));
}

/// `mcp = none` must not escalate past `portal = password`.
#[tokio::test]
async fn open_mcp_is_read_only_when_portal_requires_password() {
    let h = harness().await;
    h.services
        .config
        .update(|c| {
            c.auth.portal = PortalAuthMode::Password;
            c.auth.mcp = McpAuthMode::None;
            Ok(())
        })
        .unwrap();
    let r = mcp(&h.app, "tools/list", json!({}), None).await;
    let names: Vec<String> = r.body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"quotas_summary".to_string()));
    assert!(!names.contains(&"account_remove".to_string()), "{names:?}");
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "account_remove", "arguments": {"account_id": "cc-1"}}),
        None,
    )
    .await;
    assert_eq!(r.body["error"]["code"], -32003, "{}", r.text);

    // Explicit opt-in restores admin.
    h.services
        .config
        .update(|c| {
            c.auth.mcp_open_admin = true;
            Ok(())
        })
        .unwrap();
    let r = mcp(&h.app, "tools/list", json!({}), None).await;
    assert!(r.text.contains("account_remove"));
}

/// `/mcp` holds an accepted API key to the same limits as the data plane,
/// counted together; MCP tokens have none.
#[tokio::test]
async fn api_key_limits_hold_on_mcp_and_are_shared_with_the_data_plane() {
    let h = harness().await;
    set_modes(&h, true, false, true);
    h.services
        .config
        .update(|c| {
            c.auth.mcp_accept_api_keys = true;
            Ok(())
        })
        .unwrap();
    let db = &h.services.db;
    let key = |name: &str, rpm: Option<i64>, cap: Option<f64>, models: &[&str]| {
        db.create_api_key(&NewApiKey {
            name: name.into(),
            rate_limit_rpm: rpm,
            monthly_cap_usd: cap,
            allowed_models: models.iter().map(|m| m.to_string()).collect(),
            ..Default::default()
        })
        .unwrap()
    };
    let ping = async |token: &str| mcp(&h.app, "ping", json!({}), Some(token)).await;
    let models = async |token: &str| send(&h.app, get("/v1/models", &[("x-api-key", token)])).await;

    // One request on each side fills a limit of two, for both.
    let (_, limited) = key("rl", Some(2), None, &[]);
    assert_eq!(ping(limited.expose()).await.status, 200);
    assert_eq!(models(limited.expose()).await.status, 200);
    for r in [ping(limited.expose()).await, models(limited.expose()).await] {
        assert_eq!(r.status, 429, "{}", r.text);
        assert_eq!(r.body["error"]["type"], "rate_limit_error");
    }

    let (rec, capped) = key("capped", None, Some(0.5), &[]);
    assert_eq!(ping(capped.expose()).await.status, 200);
    db.add_api_key_spend(&rec.id, 1.0, chrono::Utc::now())
        .unwrap();
    for r in [ping(capped.expose()).await, models(capped.expose()).await] {
        assert_eq!(r.status, 429, "{}", r.text);
        assert_eq!(r.body["error"]["type"], "budget_exceeded");
    }

    // A model-restricted key is refused as before, and spends none of its
    // minute on it.
    let (_, narrow) = key("narrow", Some(1), None, &["gpt-test"]);
    for _ in 0..2 {
        assert_eq!(ping(narrow.expose()).await.status, 401);
    }
    assert_eq!(models(narrow.expose()).await.status, 200);

    let (_, token) = db.create_mcp_token("t", McpScope::ReadOnly, None).unwrap();
    for _ in 0..5 {
        assert_eq!(ping(token.expose()).await.status, 200);
    }
}

/// An API key that cannot be looked up is no wrong key: `/mcp` answers as the
/// data plane does.
#[tokio::test]
async fn a_failed_key_lookup_is_500_on_mcp_and_the_data_plane() {
    let h = harness().await;
    set_modes(&h, true, false, true);
    let db = &h.services.db;
    let (_, key) = db
        .create_api_key(&NewApiKey {
            name: "k".into(),
            ..Default::default()
        })
        .unwrap();
    let (_, token) = db.create_mcp_token("t", McpScope::ReadOnly, None).unwrap();
    db.with(|c| c.execute_batch("DROP TABLE api_keys")).unwrap();
    // Keys not accepted on `/mcp`: none is looked up.
    let r = mcp(&h.app, "ping", json!({}), Some(key.expose())).await;
    assert_eq!(r.status, 401, "{}", r.text);
    h.services
        .config
        .update(|c| {
            c.auth.mcp_accept_api_keys = true;
            Ok(())
        })
        .unwrap();
    for r in [
        mcp(&h.app, "ping", json!({}), Some(key.expose())).await,
        send(&h.app, get("/v1/models", &[("x-api-key", key.expose())])).await,
    ] {
        assert_eq!(r.status, 500, "{}", r.text);
        assert_eq!(r.body["error"]["type"], "api_error");
        assert!(!r.text.contains(key.expose()), "{}", r.text);
    }
    // MCP tokens do not depend on it.
    let r = mcp(&h.app, "ping", json!({}), Some(token.expose())).await;
    assert_eq!(r.status, 200, "{}", r.text);
}

/// Only a token that was looked up and found wanting is refused as invalid.
#[tokio::test]
async fn a_failed_mcp_token_lookup_is_500_and_a_bad_token_401() {
    let h = harness().await;
    set_modes(&h, false, false, true);
    let db = &h.services.db;
    let (_, token) = db.create_mcp_token("t", McpScope::Admin, None).unwrap();
    let past = chrono::Utc::now() - chrono::Duration::hours(1);
    let (_, expired) = db
        .create_mcp_token("old", McpScope::Admin, Some(past))
        .unwrap();
    for bad in ["prm-unknown", expired.expose()] {
        let r = mcp(&h.app, "ping", json!({}), Some(bad)).await;
        assert_eq!(r.status, 401, "{}", r.text);
        assert_eq!(r.body["error"]["type"], "authentication_error");
        assert_eq!(r.headers["www-authenticate"], "Bearer");
    }
    let r = mcp(&h.app, "ping", json!({}), Some(token.expose())).await;
    assert_eq!(r.status, 200, "{}", r.text);

    db.with(|c| c.execute_batch("DROP TABLE mcp_tokens"))
        .unwrap();
    let r = mcp(&h.app, "ping", json!({}), Some(token.expose())).await;
    assert_eq!(r.status, 500, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "api_error");
    assert!(r.headers.get("www-authenticate").is_none());
    assert!(!r.text.contains(token.expose()), "{}", r.text);
}

/// Codex web search never gets a `429` from the router's own key gate (older
/// gateways read it as a lock on the turn's model): a key over its RPM or
/// monthly cap gets `503 overloaded_error` on `/v1/alpha/search`, while
/// `/v1/responses` keeps its `429`s.
#[tokio::test]
async fn key_limits_answer_503_to_web_search_and_429_elsewhere() {
    let h = harness().await;
    set_modes(&h, true, false, false);
    let db = &h.services.db;
    let search = json!({"model": "gpt-test", "query": "q"});
    let turn = json!({"model": "gpt-test", "input": "hi"});

    // RPM: the first search takes the one slot in the window.
    let (_, limited) = db
        .create_api_key(&NewApiKey {
            name: "rl".into(),
            rate_limit_rpm: Some(1),
            ..Default::default()
        })
        .unwrap();
    let hdr = [("x-api-key", limited.expose())];
    let first = send(
        &h.app,
        json_req("POST", "/v1/alpha/search", search.clone(), &hdr),
    )
    .await;
    assert_ne!(first.status, 429, "{}", first.text);
    let second = send(
        &h.app,
        json_req("POST", "/v1/alpha/search", search.clone(), &hdr),
    )
    .await;
    assert_eq!(second.status, 503, "{}", second.text);
    assert_eq!(second.body["error"]["type"], "overloaded_error");
    assert!(
        second.text.contains("API key reached its rate limit"),
        "{}",
        second.text
    );
    let wait: i64 = second.headers["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=60).contains(&wait), "Retry-After {wait}");
    assert_eq!(second.headers["x-pill-router-error"], "no_capacity");
    assert!(!second.text.contains(limited.expose()), "{}", second.text);
    let turn_r = send(
        &h.app,
        json_req("POST", "/v1/responses", turn.clone(), &hdr),
    )
    .await;
    assert_eq!(turn_r.status, 429, "{}", turn_r.text);
    assert_eq!(turn_r.body["error"]["type"], "rate_limit_error");

    // Monthly cap: 503 with no Retry-After (it lifts only at the month's
    // rollover or when the cap is raised); the spend is never echoed.
    let (capped_rec, capped) = db
        .create_api_key(&NewApiKey {
            name: "capped".into(),
            monthly_cap_usd: Some(0.5),
            ..Default::default()
        })
        .unwrap();
    db.add_api_key_spend(&capped_rec.id, 1.25, chrono::Utc::now())
        .unwrap();
    let hdr = [("x-api-key", capped.expose())];
    let r = send(
        &h.app,
        json_req("POST", "/v1/alpha/search", search.clone(), &hdr),
    )
    .await;
    assert_eq!(r.status, 503, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "overloaded_error");
    assert!(
        r.text.contains("API key reached its monthly USD cap"),
        "{}",
        r.text
    );
    assert!(r.headers.get("retry-after").is_none());
    assert_eq!(r.headers["x-pill-router-error"], "no_capacity");
    assert!(!r.text.contains("1.25") && !r.text.contains(capped.expose()));
    let turn_r = send(&h.app, json_req("POST", "/v1/responses", turn, &hdr)).await;
    assert_eq!(turn_r.status, 429, "{}", turn_r.text);
    assert_eq!(turn_r.body["error"]["type"], "budget_exceeded");
}
