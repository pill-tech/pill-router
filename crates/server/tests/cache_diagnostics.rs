//! `GET /api/diagnostics/cache-recent` and the read-only MCP tool
//! `diagnostics_cache_recent`: lookups by message id and time, `no-store`,
//! private replies left out (and given no `x-pill-router-*` header),
//! redaction leaving every field intact, and the portal gate versus a
//! read-only MCP bearer.

mod common;

use axum::http::StatusCode;
use common::*;
use pill_router_core::config::{McpAuthMode, PortalAuthMode};
use pill_router_core::storage::McpScope;
use pill_router_proxy::{CACHE_DIAG_RING_CAP, CacheDiagEntry};
use serde_json::{Value, json};

fn entry(id: &str, at_ms: i64) -> CacheDiagEntry {
    CacheDiagEntry {
        message_id: Some(id.into()),
        at_ms,
        model: "claude-opus-5-5".into(),
        cache_cohort: "c1_00112233aabbccdd".into(),
        route_switch_reason: "sticky_wait_hit".into(),
        transport: "http_oauth".into(),
        mode: "passthrough".into(),
        prefix_hash: Some("p1_8899aabbccddeeff".into()),
        breakpoint_hashes: Some("b1:t:1h:001122334455,b1:m4:5m:66778899aabb".into()),
        prev_prefix_match: "hit".into(),
        sanitizer_modified: true,
        session_source: "header".into(),
        cache_read_tokens: 1200,
        cache_write_tokens: 300,
        cache_write_5m_tokens: 100,
        cache_write_1h_tokens: 200,
        input_tokens: 7,
        output_tokens: 42,
        ttft_ms: 350,
        wait_ms: 120,
    }
}

async fn chat(h: &Harness, extra: &[(&str, &str)]) -> Resp {
    send(
        &h.app,
        json_req(
            "POST",
            "/v1/chat/completions",
            json!({"model": "gpt-test", "messages": [{"role": "user", "content": "ping"}]}),
            extra,
        ),
    )
    .await
}

#[tokio::test]
async fn served_replies_are_looked_up_by_message_id_and_time() {
    let h = harness().await;
    let r = chat(&h, &[]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.headers.get("x-pill-router-cache-cohort").is_some());

    let all = send(&h.app, get("/api/diagnostics/cache-recent", &[])).await;
    assert_eq!(all.status, StatusCode::OK, "{}", all.text);
    assert_eq!(all.headers["cache-control"], "no-store");
    assert_eq!(all.body["buffer_capacity"], CACHE_DIAG_RING_CAP);
    assert_eq!(all.body["buffered"], 1);
    let e = &all.body["entries"][0];
    assert_eq!(e["message_id"], "chatcmpl-1");
    assert_eq!(e["model"], "gpt-test");
    assert_eq!(e["transport"], "api");
    assert_eq!(e["route_switch_reason"], "no_session");
    assert_eq!(e["prev_prefix_match"], "none");
    assert_eq!(e["session_source"], "none");
    assert_eq!(e["output_tokens"], 3);
    assert_eq!(e["cache_read_tokens"], 4);
    assert_eq!(
        e["cache_cohort"],
        r.headers["x-pill-router-cache-cohort"].to_str().unwrap()
    );
    assert_eq!(all.body["oldest_at_ms"], e["at_ms"]);
    assert_no_secrets(&all.text);

    let by_id = send(
        &h.app,
        get(
            "/api/diagnostics/cache-recent?message_ids=chatcmpl-1,msg_other",
            &[],
        ),
    )
    .await;
    assert_eq!(by_id.body["entries"].as_array().unwrap().len(), 1);
    let miss = send(
        &h.app,
        get("/api/diagnostics/cache-recent?message_ids=msg_other", &[]),
    )
    .await;
    assert!(miss.body["entries"].as_array().unwrap().is_empty());
    let at = e["at_ms"].as_i64().unwrap();
    let since = send(
        &h.app,
        get(&format!("/api/diagnostics/cache-recent?since_ms={at}"), &[]),
    )
    .await;
    assert_eq!(
        since.body["entries"].as_array().unwrap().len(),
        1,
        "inclusive"
    );
    let later = send(
        &h.app,
        get(
            &format!("/api/diagnostics/cache-recent?since_ms={}", at + 1),
            &[],
        ),
    )
    .await;
    assert!(later.body["entries"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn private_replies_never_reach_the_ring() {
    let h = harness().await;
    let r = chat(&h, &[("x-pill-private", "1")]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(
        r.headers
            .keys()
            .all(|n| !n.as_str().starts_with("x-pill-router-")),
        "{:?}",
        r.headers
    );
    assert!(h.services.proxy.cache_diag_ring.is_empty());
    let all = send(&h.app, get("/api/diagnostics/cache-recent", &[])).await;
    assert_eq!(all.body["buffered"], 0);
    assert_eq!(all.body["oldest_at_ms"], Value::Null);
    assert!(all.body["entries"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn limits_order_and_oversized_lookups() {
    let h = harness().await;
    let ring = &h.services.proxy.cache_diag_ring;
    for i in 0..5 {
        ring.push(entry(&format!("msg_{i}"), 1_000 + i));
    }
    let r = send(
        &h.app,
        get("/api/diagnostics/cache-recent?limit=2&since_ms=1001", &[]),
    )
    .await;
    let ats: Vec<i64> = r.body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["at_ms"].as_i64().unwrap())
        .collect();
    assert_eq!(ats, [1004, 1003], "newest first, limited");
    let r = send(&h.app, get("/api/diagnostics/cache-recent?limit=0", &[])).await;
    assert_eq!(
        r.body["entries"].as_array().unwrap().len(),
        1,
        "clamped to 1"
    );

    // Every field survives the response's redaction pass unchanged.
    let r = send(
        &h.app,
        get("/api/diagnostics/cache-recent?message_ids=msg_3", &[]),
    )
    .await;
    let back: CacheDiagEntry = serde_json::from_value(r.body["entries"][0].clone()).unwrap();
    assert_eq!(back, entry("msg_3", 1003));

    // More than 256 distinct ids, or an overlong one, is a 400.
    let many: Vec<String> = (0..257).map(|i| format!("m{i}")).collect();
    let r = send(
        &h.app,
        get(
            &format!(
                "/api/diagnostics/cache-recent?message_ids={}",
                many.join(",")
            ),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    let r = send(
        &h.app,
        get(
            &format!(
                "/api/diagnostics/cache-recent?message_ids={}",
                "m".repeat(129)
            ),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // 256 ids with duplicates is fine.
    let ok: Vec<String> = (0..300).map(|i| format!("m{}", i % 256)).collect();
    let r = send(
        &h.app,
        get(
            &format!("/api/diagnostics/cache-recent?message_ids={}", ok.join(",")),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn the_portal_gate_holds_while_a_read_only_mcp_caller_may_look() {
    let h = harness().await;
    h.services
        .proxy
        .cache_diag_ring
        .push(entry("msg_portal", 5_000));
    let (_, ro) = h
        .services
        .db
        .create_mcp_token("reader", McpScope::ReadOnly, None)
        .unwrap();
    h.services
        .db
        .set_portal_password_hash(Some(
            &pill_router::auth::hash_password("portal-pass-123").unwrap(),
        ))
        .unwrap();
    h.services
        .config
        .update(|c| {
            c.auth.portal = PortalAuthMode::Password;
            c.auth.mcp = McpAuthMode::BearerTokens;
            Ok(())
        })
        .unwrap();
    let r = send(&h.app, get("/api/diagnostics/cache-recent", &[])).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert!(!r.text.contains("msg_portal"));

    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "diagnostics_cache_recent",
               "arguments": {"message_ids": ["msg_portal"], "limit": 5}}),
        Some(ro.expose()),
    )
    .await;
    assert_eq!(r.body["result"]["isError"], false, "{}", r.text);
    let v = &r.body["result"]["structuredContent"];
    assert_eq!(v["entries"][0]["message_id"], "msg_portal");
    assert_eq!(v["entries"][0]["cache_write_1h_tokens"], 200);
    // Bad arguments are a tool error, never a panic.
    let many: Vec<String> = (0..257).map(|i| format!("m{i}")).collect();
    let r = mcp(
        &h.app,
        "tools/call",
        json!({"name": "diagnostics_cache_recent", "arguments": {"message_ids": many}}),
        Some(ro.expose()),
    )
    .await;
    assert!(
        r.body["result"]["isError"] == true || r.body["error"].is_object(),
        "{}",
        r.text
    );
}
