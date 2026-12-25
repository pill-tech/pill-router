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

/// An expiry that cannot be read back would make a key that never expires.
#[tokio::test]
async fn an_expiry_outside_1970_to_9999_makes_no_key_or_token() {
    let h = harness().await;
    let db = &h.services.db;
    let expiries = || {
        let keys = db.list_api_keys().unwrap();
        let tokens = db.list_mcp_tokens().unwrap();
        [
            keys.into_iter().map(|k| k.expires_at).collect::<Vec<_>>(),
            tokens.into_iter().map(|t| t.expires_at).collect(),
        ]
    };
    let paths = ["/api/auth/keys", "/api/auth/mcp-tokens"];
    let create = async |path: &str, expires_at: serde_json::Value| {
        let body = json!({"name": "ide", "scope": "read_only", "expires_at": expires_at});
        send(&h.app, json_req("POST", path, body, &[])).await
    };
    for path in paths {
        for at in [
            "-0001-01-01T00:00:00Z",
            "+33714-01-01T00:00:00Z",
            "9999-12-31T23:59:59-00:01",
            "1969-12-31T23:59:59Z",
        ] {
            let r = create(path, json!(at)).await;
            assert_eq!(r.status, 400, "{path} {at}: {}", r.text);
            assert_eq!(r.body["error"]["type"], "invalid_request", "{path} {at}");
            assert!(r.body.get("secret_once").is_none(), "{path} {at}");
        }
    }
    assert_eq!(expiries(), [vec![], vec![]], "nothing is stored");

    for path in paths {
        for at in [json!("2030-01-01T00:00:00Z"), json!(null)] {
            let r = create(path, at.clone()).await;
            assert_eq!(r.status, 200, "{path} {at}: {}", r.text);
            assert!(r.body["secret_once"].is_string(), "{path} {at}");
        }
    }
    let day = "2030-01-01T00:00:00Z".parse().unwrap();
    for stored in expiries() {
        assert_eq!(stored.len(), 2);
        assert!(stored.contains(&Some(day)) && stored.contains(&None));
    }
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

fn login_req(password: &str) -> axum::http::Request<axum::body::Body> {
    json_req(
        "POST",
        "/api/auth/login",
        json!({ "password": password }),
        &[],
    )
}

/// A harness with a portal password, and the cookie of one session.
async fn signed_in() -> (Harness, String) {
    let h = harness().await;
    let hash = pill_router::auth::hash_password("portal-pass-123").unwrap();
    h.services.db.set_portal_password_hash(Some(&hash)).unwrap();
    set_modes(&h, false, true, false);
    let r = send(&h.app, login_req("portal-pass-123")).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let cookie = r.headers["set-cookie"].to_str().unwrap();
    let pair = cookie.split(';').next().unwrap().to_string();
    (h, pair)
}

async fn logout(h: &Harness, cookie: Option<&str>) -> Resp {
    let extra: Vec<(&str, &str)> = cookie.map(|c| ("cookie", c)).into_iter().collect();
    send(
        &h.app,
        json_req("POST", "/api/auth/logout", json!({}), &extra),
    )
    .await
}

fn clears_cookie(r: &Resp) -> bool {
    let v = r.headers["set-cookie"].to_str().unwrap();
    v.starts_with("pr_session=;") && v.contains("Max-Age=0")
}

#[tokio::test]
async fn logout_answers_the_same_for_any_cookie() {
    let (h, pair) = signed_in().await;
    for cookie in [
        None,
        Some("pr_session="),
        Some("pr_session=0.1.a.b"),
        Some("pr_session=garbage"),
        Some("other=1"),
    ] {
        let r = logout(&h, cookie).await;
        assert_eq!(r.status, 200, "{cookie:?}: {}", r.text);
        assert!(clears_cookie(&r), "{cookie:?}");
    }
    assert!(h.services.db.portal_signed_out().unwrap().0.is_empty());
    let r = send(&h.app, get("/api/overview", &[("cookie", &pair)])).await;
    assert_eq!(r.status, 200, "{}", r.text);
}

#[tokio::test]
async fn logout_that_cannot_be_stored_is_an_error_and_still_signs_out() {
    let (h, pair) = signed_in().await;
    let read_only = |on: i64| {
        h.services
            .db
            .with(|c| c.pragma_update(None, "query_only", on))
            .unwrap()
    };
    read_only(1);
    let r = logout(&h, Some(&pair)).await;
    read_only(0);
    assert_eq!(r.status, 500, "{}", r.text);
    assert_eq!(r.body["error"]["type"], "internal_error");
    assert!(clears_cookie(&r));
    let overview = get("/api/overview", &[("cookie", &pair)]);
    assert_eq!(send(&h.app, overview).await.status, 401);
    // Trying again stores it.
    assert!(h.services.db.portal_signed_out().unwrap().0.is_empty());
    assert_eq!(logout(&h, Some(&pair)).await.status, 200);
    assert_eq!(h.services.db.portal_signed_out().unwrap().0.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_wrong_passwords_stay_within_the_throttle() {
    use pill_router::auth::LOGIN_FAILURES_PER_IP;
    let (h, _) = signed_in().await;
    let tries = (0..LOGIN_FAILURES_PER_IP * 3).map(|_| {
        let app = h.app.clone();
        tokio::spawn(async move { send(&app, login_req("wrong-pass-123")).await.status })
    });
    let statuses: Vec<u16> = futures::future::join_all(tries)
        .await
        .into_iter()
        .map(|s| s.unwrap().as_u16())
        .collect();
    let count = |code: u16| statuses.iter().filter(|s| **s == code).count();
    assert_eq!(count(401), LOGIN_FAILURES_PER_IP, "{statuses:?}");
    assert_eq!(count(409), LOGIN_FAILURES_PER_IP * 2, "{statuses:?}");
    // The right password is throttled too.
    let r = send(&h.app, login_req("portal-pass-123")).await;
    assert_eq!(r.status, 409, "{}", r.text);
}

#[tokio::test]
async fn changing_the_password_ends_sessions_and_their_sign_outs() {
    let (h, pair) = signed_in().await;
    let r = send(&h.app, login_req("portal-pass-123")).await;
    let other = r.headers["set-cookie"].to_str().unwrap();
    let other = other.split(';').next().unwrap().to_string();
    assert_eq!(logout(&h, Some(&other)).await.status, 200);
    assert_eq!(h.services.db.portal_signed_out().unwrap().0.len(), 1);

    let put = |password: &str| {
        json_req(
            "PUT",
            "/api/auth/settings",
            json!({ "password": password }),
            &[("cookie", &pair)],
        )
    };
    let r = send(&h.app, put("short")).await;
    assert_eq!(r.status, 400, "{}", r.text);
    let r = send(&h.app, put("another-pass-123")).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(h.services.db.portal_signed_out().unwrap().0.is_empty());
    for cookie in [&pair, &other] {
        let r = send(&h.app, get("/api/overview", &[("cookie", cookie)])).await;
        assert_eq!(r.status, 401);
    }
    assert_eq!(send(&h.app, login_req("portal-pass-123")).await.status, 401);
    assert_eq!(
        send(&h.app, login_req("another-pass-123")).await.status,
        200
    );
}

#[tokio::test]
async fn login_tells_a_missing_password_from_one_it_cannot_read() {
    use pill_router::auth::LOGIN_FAILURES_PER_IP;
    let (h, _) = signed_in().await;
    let db = &h.services.db;
    let run = |sql: &str| db.with(|c| c.execute_batch(sql)).unwrap();
    // Neither answer counts as a failed sign-in.
    run("ALTER TABLE portal_auth RENAME TO away");
    for _ in 0..=LOGIN_FAILURES_PER_IP {
        let r = send(&h.app, login_req("portal-pass-123")).await;
        assert_eq!(r.status, 500, "{}", r.text);
        assert_eq!(r.body["error"]["type"], "internal_error");
    }
    run("ALTER TABLE away RENAME TO portal_auth");
    assert_eq!(send(&h.app, login_req("portal-pass-123")).await.status, 200);
    db.set_portal_password_hash(None).unwrap();
    for _ in 0..=LOGIN_FAILURES_PER_IP {
        let r = send(&h.app, login_req("portal-pass-123")).await;
        assert_eq!(r.status, 400, "{}", r.text);
        assert!(r.text.contains("no portal password is set"), "{}", r.text);
    }
}

#[tokio::test]
async fn a_start_that_cannot_read_the_sign_outs_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let db = pill_router_core::Database::open(dir.path()).unwrap();
    db.with(|c| c.execute_batch("DROP TABLE portal_signed_out"))
        .unwrap();
    drop(db);
    let mut cfg = pill_router_core::RouterConfig::default();
    cfg.server.data_dir = dir.path().to_path_buf();
    let Err(e) = pill_router::app::bootstrap(
        pill_router_core::ConfigStore::new(cfg, None).unwrap(),
        pill_router_core::system_clock(),
        Some(pill_router_core::MasterKey::generate()),
    ) else {
        panic!("started without the stored sign-outs");
    };
    let text = format!("{e:#}");
    assert!(text.contains("stored portal sign-outs"), "{text}");
}

/// The `name=value` pair of the cookie `name` that `r` sets.
fn set_cookie(r: &Resp, name: &str) -> Option<String> {
    r.headers
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap())
        .find(|pair| pair.split_once('=').unwrap().0 == name)
        .map(str::to_string)
}

/// Sign in from the address `ip`, sending `cookie` if there is one.
async fn login_from(h: &Harness, ip: &str, password: &str, cookie: Option<&str>) -> Resp {
    let mut req = login_req(password);
    let peer = std::net::SocketAddr::new(ip.parse().unwrap(), 40000);
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(peer));
    if let Some(c) = cookie {
        req.headers_mut().insert("cookie", c.parse().unwrap());
    }
    send(&h.app, req).await
}

const RIGHT: &str = "portal-pass-123";
const WRONG: &str = "wrong-pass-123";
const NEW: &str = "another-pass-123";

/// A harness whose portal password is [`RIGHT`], hashed cheaply: these tests
/// check it hundreds of times.
async fn cheap_password() -> Harness {
    use argon2::password_hash::{PasswordHasher, SaltString};
    let h = harness().await;
    let params = argon2::Params::new(8, 1, 1, None).unwrap();
    let hash = argon2::Argon2::new(Default::default(), Default::default(), params)
        .hash_password(
            RIGHT.as_bytes(),
            &SaltString::from_b64("c29tZXNhbHQxMjM0").unwrap(),
        )
        .unwrap()
        .to_string();
    h.services.db.set_portal_password_hash(Some(&hash)).unwrap();
    set_modes(&h, false, true, false);
    h
}

/// Sign in from an address no test floods; the session and device cookies.
async fn new_browser(h: &Harness, password: &str) -> (String, String) {
    let r = login_from(h, "198.51.100.1", password, None).await;
    assert_eq!(r.status, 200, "{}", r.text);
    (
        set_cookie(&r, "pr_session").unwrap(),
        set_cookie(&r, "pr_device").unwrap(),
    )
}

#[tokio::test]
async fn a_flood_from_many_addresses_locks_out_only_new_browsers() {
    let h = cheap_password().await;
    let (_, device) = new_browser(&h, RIGHT).await;
    for i in 0..200 {
        let r = login_from(&h, &format!("192.0.2.{}", i % 20), WRONG, None).await;
        assert_eq!(r.status, 401, "{i}: {}", r.text);
    }
    let r = login_from(&h, "203.0.113.9", RIGHT, None).await;
    assert_eq!(r.status, 409, "{}", r.text);
    assert!(set_cookie(&r, "pr_device").is_none());
    // Its own typing error is refused as one, and it can still sign in, also
    // from an address the flood came from.
    let r = login_from(&h, "192.0.2.1", WRONG, Some(&device)).await;
    assert_eq!(r.status, 401, "{}", r.text);
    assert!(set_cookie(&r, "pr_device").is_none());
    let r = login_from(&h, "192.0.2.1", RIGHT, Some(&device)).await;
    assert_eq!(r.status, 200, "{}", r.text);
    // Neither cookie nor id is in the answer.
    let id = device.rsplit('.').nth(1).unwrap();
    assert!(!r.text.contains("pr_device") && !r.text.contains(id));
}

#[tokio::test]
async fn a_flood_through_a_shared_address_locks_out_only_new_browsers() {
    let h = cheap_password().await;
    let (session, device) = new_browser(&h, RIGHT).await;
    for _ in 0..10 {
        assert_eq!(login_from(&h, "127.0.0.1", WRONG, None).await.status, 401);
    }
    let shared = |cookie| login_from(&h, "127.0.0.1", RIGHT, cookie);
    assert_eq!(shared(None).await.status, 409);
    // A cookie that is not a valid one is no better than none.
    let forged = format!("{device}0");
    let as_device = session.replace("pr_session=", "pr_device=");
    for bad in [&forged, &as_device, &session] {
        assert_eq!(shared(Some(bad)).await.status, 409, "{bad}");
    }
    // Signing out keeps the browser known, and signing in again renews the
    // same id.
    let r = logout(&h, Some(&format!("{session}; {device}"))).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(set_cookie(&r, "pr_device").is_none());
    let r = shared(Some(&device)).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let renewed = set_cookie(&r, "pr_device").unwrap();
    let id = |pair: &str| pair.split('.').nth(2).unwrap().to_string();
    assert_eq!(id(&renewed), id(&device));
    // The device cookie opens nothing by itself.
    let as_session = renewed.replace("pr_device=", "pr_session=");
    for cookie in [&renewed, &as_session] {
        let r = send(&h.app, get("/api/overview", &[("cookie", cookie)])).await;
        assert_eq!(r.status, 401);
    }
}

#[tokio::test]
async fn a_known_device_has_its_own_limit() {
    let h = cheap_password().await;
    let (_, one) = new_browser(&h, RIGHT).await;
    let (_, two) = new_browser(&h, RIGHT).await;
    for i in 0..10 {
        // Moving to another address does not help.
        let r = login_from(&h, &format!("192.0.2.{i}"), WRONG, Some(&one)).await;
        assert_eq!(r.status, 401, "{}", r.text);
    }
    let r = login_from(&h, "192.0.2.99", RIGHT, Some(&one)).await;
    assert_eq!(r.status, 409, "{}", r.text);
    let r = login_from(&h, "192.0.2.1", RIGHT, Some(&two)).await;
    assert_eq!(r.status, 200, "{}", r.text);
    // Nothing was counted against the address.
    for _ in 0..10 {
        assert_eq!(login_from(&h, "192.0.2.1", WRONG, None).await.status, 401);
    }
    assert_eq!(login_from(&h, "192.0.2.1", WRONG, None).await.status, 409);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_wrong_passwords_of_one_device_stay_within_its_limit() {
    let h = std::sync::Arc::new(cheap_password().await);
    let (_, device) = new_browser(&h, RIGHT).await;
    let tries = (0..30).map(|_| {
        let (h, device) = (h.clone(), device.clone());
        tokio::spawn(async move {
            login_from(&h, "192.0.2.1", WRONG, Some(&device))
                .await
                .status
                .as_u16()
        })
    });
    let mut statuses = Vec::new();
    for t in tries.collect::<Vec<_>>() {
        statuses.push(t.await.unwrap());
    }
    let count = |code: u16| statuses.iter().filter(|s| **s == code).count();
    assert_eq!((count(401), count(409)), (10, 20), "{statuses:?}");
}

#[tokio::test]
async fn sign_in_failures_are_shared_within_an_ipv6_64() {
    let h = cheap_password().await;
    for (first, second, other) in [
        ("2001:db8:0:1::1", "2001:db8:0:1:ffff::2", "2001:db8:0:2::1"),
        ("192.0.2.1", "::ffff:192.0.2.1", "::ffff:192.0.2.2"),
    ] {
        for i in 0..10 {
            let ip = if i % 2 == 0 { first } else { second };
            assert_eq!(login_from(&h, ip, WRONG, None).await.status, 401);
        }
        for ip in [first, second] {
            assert_eq!(login_from(&h, ip, RIGHT, None).await.status, 409, "{ip}");
        }
        assert_eq!(login_from(&h, other, RIGHT, None).await.status, 200);
    }
}

#[tokio::test]
async fn ending_every_session_keeps_only_the_asking_browser_known() {
    let h = cheap_password().await;
    for change_password in [false, true] {
        let (session, asking) = new_browser(&h, RIGHT).await;
        let (_, other) = new_browser(&h, RIGHT).await;
        let cookies = format!("{session}; {asking}");
        let headers = [("cookie", cookies.as_str())];
        let r = if change_password {
            let body = json!({ "password": NEW });
            send(
                &h.app,
                json_req("PUT", "/api/auth/settings", body, &headers),
            )
            .await
        } else {
            send(
                &h.app,
                json_req("POST", "/api/auth/logout-all", json!({}), &headers),
            )
            .await
        };
        assert_eq!(r.status, 200, "{}", r.text);
        let renewed = set_cookie(&r, "pr_device").unwrap();
        // One address each, so the two rounds do not add up.
        let ip = if change_password {
            "192.0.2.1"
        } else {
            "192.0.2.2"
        };
        for _ in 0..10 {
            assert_eq!(login_from(&h, ip, WRONG, None).await.status, 401);
        }
        let password = if change_password { NEW } else { RIGHT };
        for old in [&asking, &other] {
            let r = login_from(&h, ip, password, Some(old)).await;
            assert_eq!(r.status, 409, "{}", r.text);
        }
        let r = login_from(&h, ip, password, Some(&renewed)).await;
        assert_eq!(r.status, 200, "{}", r.text);
    }
}

#[tokio::test]
async fn only_a_new_password_renews_the_device_cookie() {
    let h = cheap_password().await;
    let (session, _) = new_browser(&h, RIGHT).await;
    let put = |body| {
        let r = json_req("PUT", "/api/auth/settings", body, &[("cookie", &session)]);
        send(&h.app, r)
    };
    // Nothing changed: no new cookie.
    let r = put(json!({ "password": "short" })).await;
    assert_eq!(r.status, 400, "{}", r.text);
    assert!(set_cookie(&r, "pr_device").is_none());
    let r = put(json!({ "mcp_accept_api_keys": true })).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(set_cookie(&r, "pr_device").is_none());
}

#[tokio::test]
async fn a_stored_password_renews_the_device_cookie_even_if_the_save_then_fails() {
    let h = cheap_password().await;
    let (session, _) = new_browser(&h, RIGHT).await;
    // A directory in the config file's place: it can no longer be written.
    let config = h.services.config.path().unwrap().to_path_buf();
    std::fs::remove_file(&config).unwrap();
    std::fs::create_dir_all(config.join("x")).unwrap();
    let body = json!({ "password": "another-pass-123", "mcp_accept_api_keys": true });
    let r = json_req("PUT", "/api/auth/settings", body, &[("cookie", &session)]);
    let r = send(&h.app, r).await;
    assert!(r.status.is_server_error(), "{}: {}", r.status, r.text);
    let device = set_cookie(&r, "pr_device").unwrap();
    for _ in 0..10 {
        assert_eq!(login_from(&h, "192.0.2.1", WRONG, None).await.status, 401);
    }
    let r = login_from(&h, "192.0.2.1", "another-pass-123", Some(&device)).await;
    assert_eq!(r.status, 200, "{}", r.text);
}

#[tokio::test]
async fn an_open_portal_makes_no_known_devices() {
    let h = cheap_password().await;
    for (method, uri, body) in [
        ("POST", "/api/auth/login", json!({ "password": RIGHT })),
        ("POST", "/api/auth/logout-all", json!({})),
        (
            "PUT",
            "/api/auth/settings",
            json!({ "password": "another-pass-123" }),
        ),
    ] {
        // A live session of its own for each: signing out everywhere ends them.
        set_modes(&h, false, true, false);
        let (session, _) = new_browser(&h, RIGHT).await;
        set_modes(&h, false, false, false);
        let headers = [("cookie", session.as_str())];
        let r = send(&h.app, json_req(method, uri, body, &headers)).await;
        assert_eq!(r.status, 200, "{uri}: {}", r.text);
        assert!(set_cookie(&r, "pr_device").is_none(), "{uri}");
    }
}

/// Holds every password hashing slot, one per sender, until it is dropped.
async fn hold_hashing_slots(h: &Harness) -> Vec<std::sync::mpsc::Sender<()>> {
    let mut slots = Vec::new();
    for _ in 0..pill_router::auth::PASSWORD_HASHES_AT_ONCE {
        let (slot, released) = std::sync::mpsc::channel();
        let (started, running) = tokio::sync::oneshot::channel();
        let auth = h.services.auth.clone();
        tokio::spawn(async move {
            auth.hash_off_thread(move || {
                started.send(()).unwrap();
                let _ = released.recv();
            })
            .await
        });
        running.await.unwrap();
        slots.push(slot);
    }
    slots
}

type Queued = std::pin::Pin<Box<dyn Future<Output = Resp>>>;

/// A change to the password `password` and to another setting, sent with
/// `cookie`, that waits for a hashing slot (all must be held).
fn queued_change(h: &Harness, password: &str, cookie: Option<&str>) -> Queued {
    use std::sync::atomic::{AtomicBool, Ordering};
    let let_in = std::sync::Arc::new(AtomicBool::new(false));
    let (app, flag) = (h.app.clone(), let_in.clone());
    let body = json!({ "password": password, "mcp_accept_api_keys": true }).to_string();
    let extra: Vec<(&str, &str)> = cookie.map(|c| ("cookie", c)).into_iter().collect();
    let mut req = json_req("PUT", "/api/auth/settings", json!(null), &extra);
    *req.body_mut() = axum::body::Body::from_stream(futures::stream::once(async move {
        flag.store(true, Ordering::SeqCst);
        Ok::<_, std::convert::Infallible>(body)
    }));
    let mut change: Queued = Box::pin(async move { send(&app, req).await });
    // The body is read only once the gate let the request in, and all that is
    // waited for after that is the slot.
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(change.as_mut().poll(&mut cx).is_pending());
    assert!(let_in.load(Ordering::SeqCst));
    change
}

/// The stored password, epoch and sign-outs, and the other setting.
fn portal_state(h: &Harness) -> impl PartialEq + std::fmt::Debug + use<> {
    let db = &h.services.db;
    (
        db.portal_password_hash().unwrap(),
        db.portal_session_state().unwrap(),
        db.portal_signed_out().unwrap(),
        h.services.config.current().auth.mcp_accept_api_keys,
    )
}

/// `change` is refused as the gate would, and leaves everything as it was:
/// `password` still signs in and [`NEW`] does not.
async fn assert_refused(h: &Harness, change: Queued, password: &str) {
    let before = portal_state(h);
    let r = change.await;
    let gate = send(&h.app, get("/api/overview", &[])).await;
    assert_eq!(gate.status, 401, "{}", gate.text);
    assert_eq!((r.status, &r.text), (gate.status, &gate.text));
    assert!(r.headers.get("set-cookie").is_none());
    assert_eq!(portal_state(h), before);
    assert!(!h.services.config.current().auth.mcp_accept_api_keys);
    assert_eq!(send(&h.app, login_req(NEW)).await.status, 401);
    assert_eq!(send(&h.app, login_req(password)).await.status, 200);
}

/// The other process of a hot swap: its own connection to the same database
/// and nothing of this one's memory.
fn other_process(h: &Harness) -> pill_router::auth::AuthState {
    let s = &h.services;
    s.db.release_lock();
    let db = pill_router_core::Database::open(&s.config.current().server.data_dir).unwrap();
    pill_router::auth::AuthState::new(s.config.clone(), db, s.vault.clone(), s.clock.clone())
        .unwrap()
}

#[tokio::test]
async fn signing_out_everywhere_stops_a_waiting_password_change() {
    let h = cheap_password().await;
    let (stolen, _) = new_browser(&h, RIGHT).await;
    let (owner, _) = new_browser(&h, RIGHT).await;
    let slots = hold_hashing_slots(&h).await;
    let change = queued_change(&h, NEW, Some(&stolen));
    let all = json_req(
        "POST",
        "/api/auth/logout-all",
        json!({}),
        &[("cookie", &owner)],
    );
    assert_eq!(send(&h.app, all).await.status, 200);
    drop(slots);
    assert_refused(&h, change, RIGHT).await;
}

#[tokio::test]
async fn signing_out_stops_that_sessions_waiting_password_change() {
    let h = cheap_password().await;
    let (session, _) = new_browser(&h, RIGHT).await;
    let slots = hold_hashing_slots(&h).await;
    let change = queued_change(&h, NEW, Some(&session));
    assert_eq!(logout(&h, Some(&session)).await.status, 200);
    drop(slots);
    assert_refused(&h, change, RIGHT).await;
}

#[tokio::test]
async fn a_password_changed_elsewhere_stops_a_waiting_change() {
    const OWNERS: &str = "owners-pass-123";
    let h = cheap_password().await;
    let (stolen, _) = new_browser(&h, RIGHT).await;
    let (owner, _) = new_browser(&h, RIGHT).await;
    let mut slots = hold_hashing_slots(&h).await;
    let first = queued_change(&h, OWNERS, Some(&owner));
    let change = queued_change(&h, NEW, Some(&stolen));
    // One slot, so the owner's goes first.
    slots.pop();
    let r = first.await;
    assert_eq!(r.status, 200, "{}", r.text);
    // So that the refused one would be seen to change it.
    h.services
        .config
        .update(|c| {
            c.auth.mcp_accept_api_keys = false;
            Ok(())
        })
        .unwrap();
    drop(slots);
    assert_refused(&h, change, OWNERS).await;
}

#[tokio::test]
async fn a_session_ended_by_another_process_stops_its_waiting_password_change() {
    for everywhere in [true, false] {
        let h = cheap_password().await;
        let (session, _) = new_browser(&h, RIGHT).await;
        let other = other_process(&h);
        let slots = hold_hashing_slots(&h).await;
        let change = queued_change(&h, NEW, Some(&session));
        if everywhere {
            other.logout_all().unwrap();
        } else {
            let token = session.strip_prefix("pr_session=").unwrap();
            other.revoke_session(token).unwrap();
        }
        drop(slots);
        assert_refused(&h, change, RIGHT).await;
    }
}

#[tokio::test]
async fn a_sign_out_that_could_not_be_stored_stops_a_waiting_password_change() {
    let h = cheap_password().await;
    let (session, _) = new_browser(&h, RIGHT).await;
    let slots = hold_hashing_slots(&h).await;
    let change = queued_change(&h, NEW, Some(&session));
    let read_only = |on: i64| {
        h.services
            .db
            .with(|c| c.pragma_update(None, "query_only", on))
            .unwrap()
    };
    read_only(1);
    assert_eq!(logout(&h, Some(&session)).await.status, 500);
    read_only(0);
    assert!(h.services.db.portal_signed_out().unwrap().0.is_empty());
    drop(slots);
    assert_refused(&h, change, RIGHT).await;
}

#[tokio::test]
async fn an_undisturbed_password_change_is_stored_after_its_wait() {
    let h = cheap_password().await;
    let (session, _) = new_browser(&h, RIGHT).await;
    let slots = hold_hashing_slots(&h).await;
    let change = queued_change(&h, NEW, Some(&session));
    drop(slots);
    let r = change.await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(set_cookie(&r, "pr_device").is_some());
    assert!(h.services.config.current().auth.mcp_accept_api_keys);
    let overview = get("/api/overview", &[("cookie", &session)]);
    assert_eq!(send(&h.app, overview).await.status, 401);
    assert_eq!(send(&h.app, login_req(RIGHT)).await.status, 401);
    assert_eq!(send(&h.app, login_req(NEW)).await.status, 200);
}

#[tokio::test]
async fn of_two_waiting_password_changes_of_one_session_one_is_stored() {
    let h = cheap_password().await;
    let (session, _) = new_browser(&h, RIGHT).await;
    let slots = hold_hashing_slots(&h).await;
    let passwords = [NEW, "a-third-pass-123"];
    let changes = passwords.map(|p| queued_change(&h, p, Some(&session)));
    drop(slots);
    let answers = futures::future::join_all(changes).await;
    let mut statuses: Vec<u16> = answers.iter().map(|r| r.status.as_u16()).collect();
    for (r, password) in answers.iter().zip(passwords) {
        let stored = r.status == 200;
        assert_eq!(set_cookie(r, "pr_device").is_some(), stored);
        let expected = if stored { 200 } else { 401 };
        assert_eq!(send(&h.app, login_req(password)).await.status, expected);
    }
    statuses.sort();
    assert_eq!(statuses, [200, 401]);
    assert_eq!(h.services.db.portal_session_epoch().unwrap(), 1);
}

#[tokio::test]
async fn a_password_change_needs_a_session_only_if_the_portal_asks_for_one_when_it_is_stored() {
    // The first password of an open portal.
    let h = harness().await;
    set_modes(&h, false, false, false);
    let slots = hold_hashing_slots(&h).await;
    let change = queued_change(&h, NEW, None);
    drop(slots);
    let r = change.await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(r.headers.get("set-cookie").is_none());
    set_modes(&h, false, true, false);
    assert_eq!(send(&h.app, login_req(NEW)).await.status, 200);

    // Opened during the wait: the session no longer matters.
    let h = cheap_password().await;
    let (session, _) = new_browser(&h, RIGHT).await;
    let slots = hold_hashing_slots(&h).await;
    let change = queued_change(&h, NEW, Some(&session));
    assert_eq!(logout(&h, Some(&session)).await.status, 200);
    set_modes(&h, false, false, false);
    drop(slots);
    let r = change.await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(r.headers.get("set-cookie").is_none());
    set_modes(&h, false, true, false);
    assert_eq!(send(&h.app, login_req(NEW)).await.status, 200);

    // Closed during the wait: a session is needed now.
    let h = cheap_password().await;
    set_modes(&h, false, false, false);
    let slots = hold_hashing_slots(&h).await;
    let change = queued_change(&h, NEW, None);
    set_modes(&h, false, true, false);
    drop(slots);
    assert_refused(&h, change, RIGHT).await;
}

#[tokio::test]
async fn a_password_change_that_cannot_check_its_session_is_an_error() {
    for table in ["portal_auth", "portal_signed_out"] {
        let h = cheap_password().await;
        let (session, _) = new_browser(&h, RIGHT).await;
        let before = portal_state(&h);
        let slots = hold_hashing_slots(&h).await;
        let change = queued_change(&h, NEW, Some(&session));
        let rename = |from: &str, to: &str| {
            let sql = format!("ALTER TABLE {from} RENAME TO {to}");
            h.services.db.with(|c| c.execute_batch(&sql)).unwrap()
        };
        rename(table, "away");
        drop(slots);
        let r = change.await;
        rename("away", table);
        assert_eq!(r.status, 500, "{table}: {}", r.text);
        assert_eq!(r.body["error"]["type"], "internal_error");
        assert!(r.headers.get("set-cookie").is_none());
        assert_eq!(portal_state(&h), before, "{table}");
        assert_eq!(send(&h.app, login_req(NEW)).await.status, 401);
        assert_eq!(send(&h.app, login_req(RIGHT)).await.status, 200);
    }
}
