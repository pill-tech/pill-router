//! Zero-PII cache diagnostics end to end: the `x-pill-router-*` headers on
//! every commit path (passthrough, translated stream, drained JSON), the
//! session's prefix tracking across turns, failovers, the terse-429 harness
//! fallback and `x-pill-private`.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use chrono::Duration;
use common::*;
use futures::StreamExt;
use pill_router_core::routing::{LockKind, session_hash};
use pill_router_core::{AccountConfig, OAuthCredential, SubscriptionProvider};
use pill_router_proxy::diagnostics::{
    HEADER_BREAKPOINT_HASHES, HEADER_CACHE_COHORT, HEADER_PREFIX_HASH, HEADER_PREV_PREFIX_MATCH,
    HEADER_ROUTE_SWITCH_REASON, HEADER_TRANSPORT,
};
use pill_router_proxy::{
    CacheDiagEntry, CacheDiagQuery, CanonicalRequest, CanonicalStream, ExecContext, ExecError,
    StreamEvent, SubscriptionBackend, Usage,
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const MODEL: &str = "claude-opus-5-5";
const TOKEN_A: &str = "at-diag-acct-a-0001";
const TOKEN_B: &str = "at-diag-acct-b-0002";
const API_KEY: &str = "sk-diag-provider-key-0003";
const SESSION: &str = "diag-session-0123456789";
const SYSTEM_TEXT: &str = "You answer in one line. SECRET-SYSTEM-MARKER";
const ALL: [&str; 6] = [
    HEADER_CACHE_COHORT,
    HEADER_ROUTE_SWITCH_REASON,
    HEADER_TRANSPORT,
    HEADER_PREFIX_HASH,
    HEADER_BREAKPOINT_HASHES,
    HEADER_PREV_PREFIX_MATCH,
];

/// Anthropic SSE whose usage reports a cache-write TTL split.
fn split_sse(text: &str) -> String {
    format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_diag\",\"model\":\"up\",\"usage\":{{\"input_tokens\":10,\"cache_read_input_tokens\":30,\"cache_creation_input_tokens\":12,\"cache_creation\":{{\"ephemeral_5m_input_tokens\":2,\"ephemeral_1h_input_tokens\":10}}}}}}}}\n\n\
event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{text}\"}}}}\n\n\
event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":5}}}}\n\n\
event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    )
}

/// A Claude `/v1/messages` OAuth mock: records the account of every call;
/// answers a terse 429 while `terse` is set, a stream cut off before its
/// stop once after `truncate_once` is set, else a streamed reply.
#[derive(Clone, Default)]
struct OAuthUpstream {
    hits: Arc<Mutex<Vec<String>>>,
    terse: Arc<AtomicBool>,
    truncate_once: Arc<AtomicBool>,
}

impl OAuthUpstream {
    fn hits(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }

    async fn spawn(&self) -> String {
        let up = self.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move |h: HeaderMap, _b: Bytes| {
                let up = up.clone();
                async move {
                    let token = h["authorization"]
                        .to_str()
                        .unwrap()
                        .trim_start_matches("Bearer ")
                        .to_string();
                    let acct = if token == TOKEN_A { "a" } else { "b" };
                    up.hits.lock().unwrap().push(acct.to_string());
                    if up.terse.load(Ordering::SeqCst) {
                        return json_resp(
                            429,
                            json!({"type": "error",
                                   "error": {"type": "rate_limit_error", "message": "Error"}}),
                        );
                    }
                    let full = split_sse(&format!("from {acct}"));
                    if up.truncate_once.swap(false, Ordering::SeqCst) {
                        let cut = full.find("event: content_block_stop").unwrap();
                        return sse(full[..cut].to_string());
                    }
                    sse(full)
                }
            }),
        );
        spawn(app).await
    }
}

/// An Anthropic Messages API provider answering whole JSON replies.
async fn anthropic_api_json() -> String {
    let app = Router::new().route(
        "/v1/messages",
        post(|_b: Bytes| async {
            json_resp(
                200,
                json!({
                    "id": "msg_api_diag",
                    "type": "message",
                    "role": "assistant",
                    "model": MODEL,
                    "content": [{"type": "text", "text": "via api"}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 3, "output_tokens": 2,
                              "cache_creation_input_tokens": 40,
                              "cache_creation": {"ephemeral_5m_input_tokens": 0,
                                                 "ephemeral_1h_input_tokens": 40}}
                }),
            )
        }),
    );
    spawn(app).await
}

/// Harness backend: always answers with text.
#[derive(Clone, Default)]
struct Harness2 {
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl SubscriptionBackend for Harness2 {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.calls.lock().unwrap().push(account.id.clone());
        let evs: Vec<Result<StreamEvent, ExecError>> = vec![
            Ok(StreamEvent::MessageStart {
                id: Some("msg_acp".into()),
                model: None,
            }),
            Ok(StreamEvent::TextDelta {
                text: "via acp".into(),
            }),
            Ok(StreamEvent::Usage {
                usage: Usage {
                    input_tokens: 4,
                    output_tokens: 3,
                    ..Default::default()
                },
            }),
            Ok(StreamEvent::Stop {
                reason: "end_turn".into(),
            }),
        ];
        Ok(futures::stream::iter(evs).boxed())
    }
}

/// Two HTTP OAuth Claude accounts `a`, `b` for [`MODEL`].
fn oauth_harness(base: &str, backend: Option<Harness2>) -> Harness {
    let toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{base}"
        [[accounts]]
        id = "a"
        provider = "claude_code"
        http_oauth_enabled = true
        [[accounts]]
        id = "b"
        provider = "claude_code"
        http_oauth_enabled = true
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        "#
    );
    let h = Harness::with(
        &toml,
        HarnessOpts {
            backend: backend.map(|b| Arc::new(b) as Arc<dyn SubscriptionBackend>),
            ..Default::default()
        },
    );
    for (id, token) in [("a", TOKEN_A), ("b", TOKEN_B)] {
        h.db.upsert_account(id, SubscriptionProvider::ClaudeCode, "", "active")
            .unwrap();
        let cred = OAuthCredential {
            access_token: token.into(),
            ..Default::default()
        };
        h.db.set_account_credential(&h.vault, id, &cred.to_secret(), None)
            .unwrap();
    }
    h
}

/// A Claude Code style body: cached tools and system, and `n` messages
/// whose last block carries the rolling breakpoint.
fn turn(system: &str, n: usize, stream: bool) -> Value {
    let msgs: Vec<Value> = (0..n)
        .map(|i| {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            let mut block = json!({"type": "text", "text": format!("message number {i}")});
            if i + 1 == n {
                block["cache_control"] = json!({"type": "ephemeral"});
            }
            json!({"role": role, "content": [block]})
        })
        .collect();
    json!({
        "model": MODEL,
        "max_tokens": 64,
        "stream": stream,
        "tools": [{"name": "read_file", "description": "Read a file",
                   "input_schema": {"type": "object"},
                   "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
        "system": [{"type": "text", "text": system,
                    "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
        "messages": msgs,
    })
}

async fn send(h: &Harness, body: Value, extra: &[(&str, &str)]) -> (u16, HeaderMap, Bytes) {
    let mut hdrs = vec![("x-claude-code-session-id", SESSION)];
    hdrs.extend_from_slice(extra);
    let (status, headers, bytes) = h.post_with("/v1/messages", body, &hdrs).await;
    (status.as_u16(), headers, bytes)
}

fn hv<'h>(h: &'h HeaderMap, name: &str) -> Option<&'h str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

/// Every diagnostic header present and well formed; none leaks an account
/// id, credential, session value or prompt text.
fn assert_diag(h: &HeaderMap, with_breakpoints: bool) {
    for name in ALL {
        if name == HEADER_BREAKPOINT_HASHES && !with_breakpoints {
            assert!(h.get(name).is_none(), "{name} unexpected");
            continue;
        }
        assert!(h.get(name).is_some(), "{name} missing: {h:?}");
    }
    let cohort = hv(h, HEADER_CACHE_COHORT).unwrap();
    assert!(cohort.starts_with("c1_") && cohort.len() == 19, "{cohort}");
    let prefix = hv(h, HEADER_PREFIX_HASH).unwrap();
    assert!(prefix.starts_with("p1_") && prefix.len() == 19, "{prefix}");
    if with_breakpoints {
        for bp in hv(h, HEADER_BREAKPOINT_HASHES).unwrap().split(',') {
            assert!(bp.starts_with("b1:"), "{bp}");
            assert_eq!(bp.rsplit(':').next().unwrap().len(), 12, "{bp}");
        }
    }
    assert_no_leaks(h);
}

fn assert_no_leaks(h: &HeaderMap) {
    for (name, v) in h {
        if !name.as_str().starts_with("x-pill-router-") {
            continue;
        }
        let v = v.to_str().unwrap();
        for bad in [
            "acct",
            "api:",
            TOKEN_A,
            TOKEN_B,
            API_KEY,
            "sk-diag",
            SESSION,
            "SECRET",
            "message number",
        ] {
            assert!(!v.contains(bad), "{name}: {v} leaks {bad}");
        }
    }
}

fn reason(h: &HeaderMap) -> &str {
    hv(h, HEADER_ROUTE_SWITCH_REASON).unwrap()
}

fn prev(h: &HeaderMap) -> &str {
    hv(h, HEADER_PREV_PREFIX_MATCH).unwrap()
}

fn cohort(h: &HeaderMap) -> String {
    hv(h, HEADER_CACHE_COHORT).unwrap().to_string()
}

#[tokio::test]
async fn passthrough_turns_slide_mutate_and_fail_over() {
    let up = OAuthUpstream::default();
    let h = oauth_harness(&up.spawn().await, None);

    // Turn 1: a new session.
    let (s, t1, body) = send(&h, turn(SYSTEM_TEXT, 3, true), &[]).await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_diag(&t1, true);
    assert_eq!(reason(&t1), "new_binding");
    assert_eq!(prev(&t1), "none");
    assert_eq!(hv(&t1, HEADER_TRANSPORT), Some("http_oauth"));
    // Passthrough keeps the upstream's own TTL split.
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("ephemeral_1h_input_tokens"), "{text}");
    let bps = hv(&t1, HEADER_BREAKPOINT_HASHES).unwrap();
    assert!(bps.starts_with("b1:t:1h:") && bps.contains(",b1:s:1h:") && bps.contains(",b1:m2:5m:"));
    let first = up.hits()[0].clone();

    // Turn 2: the breakpoint slides from m2 to m4 on the same account.
    let (_, t2, _) = send(&h, turn(SYSTEM_TEXT, 5, true), &[]).await;
    assert_diag(&t2, true);
    assert_eq!(reason(&t2), "sticky_hit");
    assert_eq!(prev(&t2), "hit");
    assert_eq!(cohort(&t2), cohort(&t1));
    assert_eq!(hv(&t2, HEADER_PREFIX_HASH), hv(&t1, HEADER_PREFIX_HASH));
    assert_eq!(up.hits()[1], first);

    // Turn 3: the system prompt changed.
    let (_, t3, _) = send(&h, turn("Now answer at length.", 7, true), &[]).await;
    assert_eq!(reason(&t3), "sticky_hit");
    assert_eq!(prev(&t3), "mutated");
    assert_eq!(cohort(&t3), cohort(&t1));
    assert_ne!(hv(&t3, HEADER_PREFIX_HASH), hv(&t1, HEADER_PREFIX_HASH));

    // Turn 4: the sticky account is hard-locked; the session fails over.
    h.router.observe_rejection(
        &format!("acct:{first}"),
        LockKind::Hard,
        Some(Duration::hours(1)),
        None,
        "429 quota",
    );
    let (s, t4, _) = send(&h, turn("Now answer at length.", 9, true), &[]).await;
    assert_eq!(s, 200);
    assert_diag(&t4, true);
    assert_eq!(reason(&t4), "failover_hard_lock");
    assert_ne!(cohort(&t4), cohort(&t1));
    assert_ne!(up.hits()[3], first);
}

#[tokio::test]
async fn a_drained_json_reply_carries_the_headers_and_the_ttl_split() {
    let up = OAuthUpstream::default();
    let h = oauth_harness(&up.spawn().await, None);
    let (s, t1, body) = send(&h, turn(SYSTEM_TEXT, 3, false), &[]).await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_diag(&t1, true);
    assert_eq!(reason(&t1), "new_binding");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["usage"]["cache_creation_input_tokens"], 12);
    assert_eq!(v["usage"]["cache_creation"]["ephemeral_5m_input_tokens"], 2);
    assert_eq!(
        v["usage"]["cache_creation"]["ephemeral_1h_input_tokens"],
        10
    );
    let (_, t2, _) = send(&h, turn(SYSTEM_TEXT, 5, false), &[]).await;
    assert_eq!(reason(&t2), "sticky_hit");
    assert_eq!(prev(&t2), "hit");
    assert_eq!(cohort(&t2), cohort(&t1));
}

#[tokio::test]
async fn a_translated_stream_from_an_api_key_carries_the_headers() {
    let api = anthropic_api_json().await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{api}"
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["an"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("an", API_KEY);
    // A streaming client over a JSON upstream: translated to SSE.
    let (s, t1, body) = send(&h, turn(SYSTEM_TEXT, 3, true), &[]).await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        hv(&t1, "content-type"),
        Some("text/event-stream"),
        "translated stream"
    );
    assert_diag(&t1, true);
    assert_eq!(hv(&t1, HEADER_TRANSPORT), Some("api"));
    assert_eq!(reason(&t1), "new_binding");
    assert_eq!(prev(&t1), "none");
    let delta = frames(&body)
        .into_iter()
        .find(|(_, d)| d["type"] == "message_delta")
        .unwrap()
        .1;
    assert_eq!(
        delta["usage"]["cache_creation"]["ephemeral_1h_input_tokens"],
        40
    );
    let (_, t2, _) = send(&h, turn(SYSTEM_TEXT, 5, true), &[]).await;
    assert_eq!(reason(&t2), "sticky_hit");
    assert_eq!(prev(&t2), "hit");
    assert_eq!(cohort(&t2), cohort(&t1));
    // Another key on the same provider is another cache lane: with two
    // keys rotating, consecutive turns land in distinct lanes, one of them
    // the first key's.
    h.add_key("an", "sk-diag-other-key-0004");
    let (_, t3, _) = send(&h, turn(SYSTEM_TEXT, 7, true), &[]).await;
    let (_, t4, _) = send(&h, turn(SYSTEM_TEXT, 9, true), &[]).await;
    assert_no_leaks(&t3);
    assert_no_leaks(&t4);
    assert_ne!(cohort(&t3), cohort(&t4));
    assert!(cohort(&t3) == cohort(&t1) || cohort(&t4) == cohort(&t1));
}

#[tokio::test]
async fn a_short_transient_lock_is_waited_out_on_the_sticky_account() {
    let up = OAuthUpstream::default();
    let h = oauth_harness(&up.spawn().await, None);
    let (_, t1, _) = send(&h, turn(SYSTEM_TEXT, 3, true), &[]).await;
    let first = up.hits()[0].clone();
    h.router.observe_rejection(
        &format!("acct:{first}"),
        LockKind::Transient,
        Some(Duration::milliseconds(300)),
        None,
        "overloaded",
    );
    let (s, t2, _) = send(&h, turn(SYSTEM_TEXT, 5, true), &[]).await;
    assert_eq!(s, 200);
    assert_eq!(reason(&t2), "sticky_wait_hit");
    assert_eq!(cohort(&t2), cohort(&t1));
    assert_eq!(prev(&t2), "hit");
    assert_eq!(up.hits()[1], first);
}

#[tokio::test]
async fn a_terse_429_harness_fallback_is_its_own_lane() {
    let up = OAuthUpstream::default();
    let backend = Harness2::default();
    let h = oauth_harness(&up.spawn().await, Some(backend.clone()));
    // A tool-less request (the harness cannot run client tools).
    let body = |n: usize| {
        let mut b = turn(SYSTEM_TEXT, n, true);
        b.as_object_mut().unwrap().remove("tools");
        b
    };
    let (_, t1, _) = send(&h, body(3), &[]).await;
    assert_eq!(hv(&t1, HEADER_TRANSPORT), Some("http_oauth"));
    let first = up.hits()[0].clone();
    up.terse.store(true, Ordering::SeqCst);
    let (s, t2, out) = send(&h, body(5), &[]).await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&out));
    assert_eq!(backend.calls.lock().unwrap().clone(), [first]);
    assert_eq!(reason(&t2), "failover_transport_fallback");
    assert_eq!(hv(&t2, HEADER_TRANSPORT), Some("acp"));
    assert_ne!(cohort(&t2), cohort(&t1));
    // Harness turns hash their prefix but carry no breakpoints.
    assert_diag(&t2, false);
}

#[tokio::test]
async fn private_requests_report_only_the_lane_and_leave_tracking_alone() {
    let up = OAuthUpstream::default();
    let h = oauth_harness(&up.spawn().await, None);
    let (_, t1, _) = send(&h, turn(SYSTEM_TEXT, 3, true), &[]).await;
    let key = session_hash(SESSION);
    let before = h.state.cache_prefixes.get(MODEL, &key);
    assert!(before.is_some());

    // A private turn with a different system prompt.
    let (s, p, _) = send(
        &h,
        turn("A private prompt.", 5, true),
        &[("x-pill-private", "1")],
    )
    .await;
    assert_eq!(s, 200);
    for name in [
        HEADER_CACHE_COHORT,
        HEADER_ROUTE_SWITCH_REASON,
        HEADER_TRANSPORT,
    ] {
        assert!(p.get(name).is_some(), "{name} missing");
    }
    for name in [
        HEADER_PREFIX_HASH,
        HEADER_BREAKPOINT_HASHES,
        HEADER_PREV_PREFIX_MATCH,
    ] {
        assert!(p.get(name).is_none(), "{name} on a private reply");
    }
    assert_eq!(cohort(&p), cohort(&t1));
    assert_no_leaks(&p);
    assert_eq!(h.state.cache_prefixes.get(MODEL, &key), before);

    // The next normal turn still compares with turn 1.
    let (_, t3, _) = send(&h, turn(SYSTEM_TEXT, 5, true), &[]).await;
    assert_eq!(prev(&t3), "hit");
}

#[tokio::test]
async fn no_session_means_no_tracking() {
    let up = OAuthUpstream::default();
    let h = oauth_harness(&up.spawn().await, None);
    let (s, hdrs, _) = h.post("/v1/messages", turn(SYSTEM_TEXT, 3, true)).await;
    assert_eq!(s.as_u16(), 200);
    assert_diag(&hdrs, true);
    assert_eq!(reason(&hdrs), "no_session");
    assert_eq!(prev(&hdrs), "none");
    assert!(h.state.cache_prefixes.is_empty());
}

// ------------------------------------------------- recent diagnostics ring

fn ring_lookup(h: &Harness, ids: &[&str]) -> Vec<CacheDiagEntry> {
    let q = CacheDiagQuery::new(ids.iter().copied(), None, None).unwrap();
    h.state.cache_diag_ring.lookup(&q).entries
}

#[tokio::test]
async fn served_replies_land_in_the_ring_with_their_message_id() {
    let up = OAuthUpstream::default();
    let h = oauth_harness(&up.spawn().await, None);
    // Streamed passthrough, then a drained JSON reply.
    let (_, t1, _) = send(&h, turn(SYSTEM_TEXT, 3, true), &[]).await;
    let (_, t2, _) = send(&h, turn(SYSTEM_TEXT, 5, false), &[]).await;
    let got = ring_lookup(&h, &["msg_diag"]);
    assert_eq!(got.len(), 2);
    // Newest first, mirroring each reply's headers.
    for (e, hdrs, mode) in [(&got[0], &t2, "translated"), (&got[1], &t1, "passthrough")] {
        assert_eq!(e.message_id.as_deref(), Some("msg_diag"));
        assert_eq!(e.model, MODEL);
        assert_eq!(e.mode, mode);
        assert_eq!(e.cache_cohort, cohort(hdrs));
        assert_eq!(e.route_switch_reason, reason(hdrs));
        assert_eq!(e.transport, "http_oauth");
        assert_eq!(e.prefix_hash.as_deref(), hv(hdrs, HEADER_PREFIX_HASH));
        assert_eq!(
            e.breakpoint_hashes.as_deref(),
            hv(hdrs, HEADER_BREAKPOINT_HASHES)
        );
        assert_eq!(e.prev_prefix_match, prev(hdrs));
        assert_eq!(e.session_source, "header");
        assert_eq!(e.cache_write_tokens, 12);
        assert_eq!(e.cache_write_5m_tokens, 2);
        assert_eq!(e.cache_write_1h_tokens, 10);
        assert_eq!(e.cache_read_tokens, 30);
        assert_eq!(e.output_tokens, 5);
        let json = serde_json::to_string(e).unwrap();
        for bad in [
            TOKEN_A,
            TOKEN_B,
            SESSION,
            "SECRET",
            "message number",
            "acct:",
        ] {
            assert!(!json.contains(bad), "{json} leaks {bad}");
        }
    }
    assert!(got[0].at_ms >= got[1].at_ms);
    assert!(ring_lookup(&h, &["msg_unknown"]).is_empty());
}

#[tokio::test]
async fn private_replies_and_failed_attempts_never_reach_the_ring() {
    let up = OAuthUpstream::default();
    let h = oauth_harness(&up.spawn().await, None);
    let (s, _, _) = send(&h, turn(SYSTEM_TEXT, 3, true), &[("x-pill-private", "1")]).await;
    assert_eq!(s, 200);
    let (s, _, _) = send(&h, turn(SYSTEM_TEXT, 3, false), &[("x-pill-private", "1")]).await;
    assert_eq!(s, 200);
    assert!(h.state.cache_diag_ring.is_empty());

    // A non-streaming reply whose first stream is cut off is drained, fails
    // over and is served by the other account: one entry, not two.
    up.truncate_once.store(true, Ordering::SeqCst);
    let (s, hdrs, body) = h.post("/v1/messages", turn(SYSTEM_TEXT, 3, false)).await;
    assert_eq!(s.as_u16(), 200, "{}", String::from_utf8_lossy(&body));
    let hits = up.hits();
    assert_eq!(hits.len(), 4, "{hits:?}");
    assert_ne!(hits[2], hits[3], "failed over to the other account");
    assert_eq!(h.state.cache_diag_ring.len(), 1);
    let e = &ring_lookup(&h, &[])[0];
    assert_eq!(e.cache_cohort, cohort(&hdrs));
    assert_eq!(e.route_switch_reason, "no_session");
}

#[tokio::test]
async fn translated_api_and_harness_replies_are_recorded_too() {
    let api = anthropic_api_json().await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{api}"
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["an"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("an", API_KEY);
    let (_, hdrs, _) = send(&h, turn(SYSTEM_TEXT, 3, true), &[]).await;
    let e = &ring_lookup(&h, &["msg_api_diag"])[0];
    assert_eq!(e.transport, "api");
    assert_eq!(e.mode, "translated");
    assert_eq!(e.cache_write_1h_tokens, 40);
    assert_eq!(e.cache_cohort, cohort(&hdrs));

    let up = OAuthUpstream::default();
    let h = oauth_harness(&up.spawn().await, Some(Harness2::default()));
    up.terse.store(true, Ordering::SeqCst);
    let mut b = turn(SYSTEM_TEXT, 3, true);
    b.as_object_mut().unwrap().remove("tools");
    let (s, _, _) = send(&h, b, &[]).await;
    assert_eq!(s, 200);
    let e = &ring_lookup(&h, &["msg_acp"])[0];
    assert_eq!(e.transport, "acp");
    assert_eq!(e.mode, "acp");
    assert_eq!(e.breakpoint_hashes, None);
}
