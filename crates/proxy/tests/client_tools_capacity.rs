//! Client-side `tools` on a route mixing ACP-only accounts (which cannot run
//! them) with targets that can (HTTP OAuth accounts, API providers). The
//! terminal `400 client_tools_unsupported` is only for routes where no
//! target that could run the tools can serve the model at all. While such a
//! target is merely out of service for now (exhausted, locked, out of
//! credit), the request is a `503` (past 5 minutes it says not to retry).
//! The error ledger names those targets and why; the client text names only
//! the requested model, never account ids or other requests' upstream
//! errors.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use chrono::{Duration, SubsecRound, Utc};
use common::*;
use pill_router_core::catalog::{DiscoveredModel, DiscoveredSourceKind};
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{
    AffinityDecision, LockKind, ModelPoolRouter, SessionKey, SessionKeySource, account_model_key,
};
use pill_router_core::usage::{ErrorEvent, ErrorProvenance, UsageRecord};
use pill_router_core::{ClientFamily, Clock, ManualClock, OAuthCredential, SubscriptionProvider};
use pill_router_proxy::canonical::classify_error_text;
use pill_router_proxy::{CreditWarningKind, ErrorKind};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const MODEL: &str = "claude-haiku-5-5";
/// The account that can run client tools (HTTP OAuth opted in).
const OAUTH: &str = "oauth-acct";
/// The ACP-only account (no HTTP OAuth): it cannot run client tools.
const ACP: &str = "acp-acct";
/// The API provider of the optional API tier.
const API: &str = "tools-api";
/// A lock reason no client may ever see: it stands for an earlier upstream
/// error body, possibly from another caller's request.
const PRIVATE_REASON: &str = "upstream-detail-7f3a-for-operators-only";
/// The Claude Code session header.
const SESSION_HEADER: &str = "x-claude-code-session-id";

/// What the mock Anthropic upstream answers instead of success.
type Failure = Arc<Mutex<Option<(u16, Value)>>>;

/// A mock Anthropic `/v1/messages`: the set failure (status and body) when
/// there is one, a normal reply otherwise.
async fn anthropic_mock() -> (String, Recorder, Failure) {
    let rec = Recorder::default();
    let fail: Failure = Arc::default();
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            let fail = fail.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                let fail = fail.lock().unwrap().clone();
                async move {
                    rec.record(&h, &b);
                    if let Some((status, body)) = fail {
                        return json_resp(status, body);
                    }
                    json_resp(200, ok_reply())
                }
            }
        }),
    );
    (spawn(app).await, rec, fail)
}

/// A normal Anthropic Messages reply.
fn ok_reply() -> Value {
    json!({
        "id": "msg_ok",
        "type": "message",
        "role": "assistant",
        "model": MODEL,
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 3, "output_tokens": 2}
    })
}

/// A mock Anthropic `/v1/messages` answering its calls in order with
/// `replies` (status and body), then normally once they run out.
async fn anthropic_sequence_mock(replies: Vec<(u16, Value)>) -> (String, Recorder) {
    let rec = Recorder::default();
    let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(replies)));
    let app = Router::new().route(
        "/v1/messages",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                let next = queue.lock().unwrap().pop_front();
                async move {
                    rec.record(&h, &b);
                    let (status, body) = next.unwrap_or_else(|| (200, ok_reply()));
                    json_resp(status, body)
                }
            }
        }),
    );
    (spawn(app).await, rec)
}

/// The upstream's plan refusal: the model is not on the account's plan.
fn plan_refusal() -> (u16, Value) {
    (
        400,
        json!({"type": "error", "error": {
            "type": "invalid_request_error",
            "message": "model unavailable",
            "subreason": "model_not_in_accessible_catalog"
        }}),
    )
}

/// Accounts [`OAUTH`] (enabled or not) and [`ACP`] in one Claude Code
/// subscription tier, then an optional API tier of [`API`].
fn harness(anthropic: &str, oauth_enabled: bool, api: Option<&str>) -> Harness {
    harness_with(anthropic, oauth_enabled, api, HarnessOpts::default())
}

/// [`harness`] with options (a manual clock).
fn harness_with(
    anthropic: &str,
    oauth_enabled: bool,
    api: Option<&str>,
    opts: HarnessOpts,
) -> Harness {
    let mut toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{anthropic}"
        [[accounts]]
        id = "{OAUTH}"
        provider = "claude_code"
        enabled = {oauth_enabled}
        http_oauth_enabled = true
        [[accounts]]
        id = "{ACP}"
        provider = "claude_code"
        "#
    );
    if let Some(api) = api {
        toml.push_str(&format!(
            r#"
        [[api_providers]]
        id = "{API}"
        dialect = "anthropic_messages"
        base_url = "{api}"
        "#
        ));
    }
    toml.push_str(&format!(
        r#"
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        "#
    ));
    if api.is_some() {
        toml.push_str(&format!(
            r#"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["{API}"] }}
        "#
        ));
    }
    let h = Harness::with(&toml, opts);
    if api.is_some() {
        h.add_key(API, "sk-test-tools-api-000000001");
    }
    for id in [OAUTH, ACP] {
        h.db.upsert_account(id, SubscriptionProvider::ClaudeCode, "", "active")
            .unwrap();
    }
    store_oauth_credential(&h);
    h
}

fn store_oauth_credential(h: &Harness) {
    store_oauth_credential_for(h, OAUTH);
}

fn store_oauth_credential_for(h: &Harness, id: &str) {
    let cred = OAuthCredential {
        access_token: format!("at-client-tools-test-{id}").into(),
        account_ref: Some("org-test".into()),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, id, &cred.to_secret(), None)
        .unwrap();
}

fn tools_request(model: &str) -> Value {
    json!({
        "model": model,
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "look it up"}],
        "tools": [{
            "name": "lookup",
            "description": "Look something up.",
            "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}}
        }]
    })
}

async fn ask_with(h: &Harness, model: &str, headers: &[(&str, &str)]) -> (u16, HeaderMap, String) {
    let (st, hd, body) = h
        .post_with("/v1/messages", tools_request(model), headers)
        .await;
    (st.as_u16(), hd, String::from_utf8_lossy(&body).to_string())
}

async fn ask(h: &Harness) -> (u16, HeaderMap, String) {
    ask_with(h, MODEL, &[]).await
}

fn errors_of_kind(h: &Harness, kind: &str) -> Vec<ErrorEvent> {
    h.db.recent_errors(100)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == kind)
        .collect()
}

fn lock(h: &Harness, key: &str, kind: LockKind, reason: &str) {
    let now = h.router.now();
    h.router
        .locks()
        .observe_rejection(key, kind, now, now + Duration::hours(1), reason);
}

/// Exhaust `id`'s five-hour window.
fn exhaust_five_hour(h: &Harness, id: &str) {
    let now = Utc::now();
    let mut q = AccountQuota::new(id, SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        100.0,
        Some(now + Duration::hours(3)),
    ));
    h.router.quotas().upsert(q);
}

/// `body` without the ` until <RFC 3339 UTC time>` a dry pool's 503 names
/// (the first target that can serve again is over 300 s away), so one
/// wording check covers both answers.
fn without_until(body: &str) -> String {
    const STAMP: usize = "2026-12-20T21:00:16Z".len();
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(i) = rest.find(" until ") {
        let after = &rest[i + " until ".len()..];
        let stamp = after
            .get(..STAMP)
            .filter(|t| chrono::DateTime::parse_from_rfc3339(t).is_ok() && t.ends_with('Z'));
        out.push_str(&rest[..i]);
        match stamp {
            Some(_) => rest = &after[STAMP..],
            None => {
                out.push_str(" until ");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The error type of a capacity `503`: a dry pool's (its message names when
/// capacity returns) is an `api_error` to an Anthropic client, so Claude
/// Code honours its `x-should-retry: false`; any other is `overloaded_error`.
fn dry_pool_error_type(body: &str) -> &'static str {
    let v: Value = serde_json::from_str(body).unwrap_or_else(|_| panic!("{body}"));
    let anthropic = v["type"] == "error";
    if anthropic && without_until(body) != body {
        "api_error"
    } else {
        "overloaded_error"
    }
}

/// A retryable 503 for client tools while the tool-capable targets are out:
/// the ledger records a local `no_capacity` naming `target` (and
/// `ledger_reason`), while the client text names only the requested model,
/// never the target, its id or why it is out.
fn assert_retryable_503(h: &Harness, st: u16, body: &str, target: &str, ledger_reason: &str) {
    assert_eq!(st, 503, "{body}");
    let kind = dry_pool_error_type(body);
    let body = &without_until(body);
    assert!(
        body.contains(&format!(
            "no capacity for `{MODEL}` with client-side `tools`: every target that can run \
             them is exhausted or locked for now"
        )),
        "{body}"
    );
    assert!(body.contains(&format!("\"type\":\"{kind}\"")), "{body}");
    for private in [target, OAUTH, API, "acct:", "api:", ledger_reason] {
        assert!(!body.contains(private), "leaked `{private}`: {body}");
    }
    assert!(!body.contains(PRIVATE_REASON), "{body}");
    assert!(errors_of_kind(h, "client_tools_unsupported").is_empty());
    assert!(errors_of_kind(h, "all_targets_failed").is_empty());
    let ledger = errors_of_kind(h, "no_capacity");
    assert_eq!(ledger.len(), 1, "{ledger:?}");
    let ev = &ledger[0];
    assert_eq!(ev.provenance, ErrorProvenance::Local, "{ev:?}");
    assert_eq!(ev.status, Some(503), "{ev:?}");
    assert!(!ev.message.contains("unsupported"), "{ev:?}");
    assert!(ev.message.contains(target), "{ev:?}");
    assert!(ev.message.contains(ledger_reason), "{ev:?}");
}

fn assert_client_tools_400(h: &Harness, st: u16, body: &str) {
    assert_client_tools_400_for(h, st, body, "");
}

/// [`assert_client_tools_400`] naming the case (`label`) in every failure.
fn assert_client_tools_400_for(h: &Harness, st: u16, body: &str, label: &str) {
    assert_eq!(st, 400, "{label}: {body}");
    assert!(
        body.contains("client-side `tools` are not supported"),
        "{label}: {body}"
    );
    assert_eq!(
        errors_of_kind(h, "client_tools_unsupported").len(),
        1,
        "{label}"
    );
    assert!(
        errors_of_kind(h, "all_targets_failed").is_empty(),
        "{label}"
    );
    assert!(errors_of_kind(h, "no_capacity").is_empty(), "{label}");
}

#[tokio::test]
async fn exhausted_oauth_account_beside_acp_only_one_is_503_not_400() {
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = harness(&anthropic, true, None);
    exhaust_five_hour(&h, OAUTH);
    let (st, _, body) = ask(&h).await;
    assert_retryable_503(&h, st, &body, "acct:oauth-acct", "five_hour");
    assert_eq!(rec.count(), 0);
}

#[tokio::test]
async fn locked_oauth_account_beside_acp_only_one_is_503_not_400() {
    for kind in [LockKind::Transient, LockKind::Hard] {
        let (anthropic, rec, _) = anthropic_mock().await;
        let h = harness(&anthropic, true, None);
        lock(&h, "acct:oauth-acct", kind, PRIVATE_REASON);
        let (st, _, body) = ask(&h).await;
        // The lock reason reaches the ledger, never the client.
        assert_retryable_503(&h, st, &body, "acct:oauth-acct", PRIVATE_REASON);
        assert_eq!(rec.count(), 0, "{kind:?}");
    }
}

/// `(Retry-After, retry-after-ms)` when both are sent.
fn retry_hint(hd: &HeaderMap) -> Option<(u64, u64)> {
    let get = |n: &str| {
        hd.get(n)
            .map(|v| v.to_str().unwrap().parse::<u64>().unwrap())
    };
    match (get("retry-after"), get("retry-after-ms")) {
        (Some(s), Some(ms)) => Some((s, ms)),
        (None, None) => None,
        other => panic!("both or neither: {other:?}"),
    }
}

/// A capacity `503` on `/v1/messages` whose only retry time is a reached
/// daily cap's rollover at the next UTC midnight: the usual hint when that
/// is at most 300 s away (an `overloaded_error`), else a dry pool told not
/// to retry (`x-should-retry: false`, no hint, an `api_error`) that names
/// the rollover. Within a few seconds of the boundary either answer passes.
/// Neither names a target, provider or account.
fn assert_waits_for_the_daily_rollover(h: &Harness, hd: &HeaderMap, body: &str, label: &str) {
    let now = h.router.now();
    let midnight = pill_router_proxy::pool::start_of_day(now) + Duration::days(1);
    let wait = (midnight - now).num_seconds();
    let dry = hd.get("x-should-retry").map(|v| v.to_str().unwrap()) == Some("false");
    let v: Value = serde_json::from_str(body).unwrap_or_else(|_| panic!("{label}: {body}"));
    assert_eq!(v["type"], "error", "{label}: an Anthropic body: {body}");
    if wait > 305 || (wait > 295 && dry) {
        assert!(dry, "{label}: {hd:?}");
        assert_eq!(retry_hint(hd), None, "{label}");
        assert_eq!(v["error"]["type"], "api_error", "{label}: {body}");
        let at = midnight.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        assert!(body.contains(&format!(" until {at}")), "{label}: {body}");
        // A dry pool's text has no last error at all (the ledger keeps it).
        assert!(!body.contains("last error"), "{label}: {body}");
    } else {
        assert!(!dry, "{label}: {hd:?}");
        assert!(retry_hint(hd).is_some(), "{label}: {hd:?}");
        assert_eq!(v["error"]["type"], "overloaded_error", "{label}: {body}");
        assert!(!body.contains(" until "), "{label}: {body}");
    }
    // Neither names the target, as its key or its id, nor (outside the
    // ledger) the provider's own skip reason when dry.
    for private in [API, OAUTH, SECOND, "api:", "acct:"] {
        assert!(
            !body.contains(private),
            "{label}: leaked `{private}`: {body}"
        );
    }
    if dry {
        assert!(!body.contains("DAILY_SPEND_CAP"), "{label}: {body}");
    }
}

#[tokio::test]
async fn the_client_tools_503_names_when_a_tool_capable_target_frees_up() {
    // On a manual clock, so the times are exact however slow the reply.
    let on_clock = |anthropic: &str| {
        harness_with(
            anthropic,
            true,
            None,
            HarnessOpts {
                clock: Some(Arc::new(ManualClock::new(Utc::now()))),
                ..Default::default()
            },
        )
    };
    // The ACP-only account is free but cannot run the tools: only the
    // locked HTTP OAuth account counts.
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = on_clock(&anthropic);
    let now = h.router.now();
    h.router.locks().observe_rejection(
        "acct:oauth-acct",
        LockKind::Transient,
        now,
        now + Duration::seconds(7),
        PRIVATE_REASON,
    );
    let (st, hd, body) = ask(&h).await;
    assert_retryable_503(&h, st, &body, "acct:oauth-acct", PRIVATE_REASON);
    assert_eq!(retry_hint(&hd), Some((7, 7000)));
    assert_eq!(rec.count(), 0);

    // The HTTP OAuth account is tried and fails (locked 5s); the ACP-only
    // account, locked for less, cannot run the tools: its earlier end is no
    // hint for this request's generic 503.
    let (anthropic, rec, fail) = anthropic_mock().await;
    let h = on_clock(&anthropic);
    *fail.lock().unwrap() = Some((
        500,
        json!({"type": "error", "error": {"type": "api_error", "message": "boom"}}),
    ));
    let now = h.router.now();
    h.router.locks().observe_rejection(
        "acct:acp-acct",
        LockKind::Transient,
        now,
        now + Duration::seconds(2),
        PRIVATE_REASON,
    );
    let (st, hd, body) = ask(&h).await;
    assert_eq!(st, 503, "{body}");
    assert!(body.contains("every target failed"), "{body}");
    assert_eq!(rec.count(), 1);
    assert_eq!(retry_hint(&hd), Some((5, 5000)));

    // Locked an hour: past the cap, no hint. The pool is dry: told not to
    // retry, with the time the lock ends (rounded up to the second).
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = on_clock(&anthropic);
    let now = h.router.now();
    let end = now + Duration::hours(1) + Duration::milliseconds(250);
    h.router.locks().observe_rejection(
        "acct:oauth-acct",
        LockKind::Transient,
        now,
        end,
        PRIVATE_REASON,
    );
    let (st, hd, body) = ask(&h).await;
    assert_retryable_503(&h, st, &body, "acct:oauth-acct", PRIVATE_REASON);
    assert_eq!(retry_hint(&hd), None);
    assert_eq!(
        hd.get("x-should-retry").map(|v| v.to_str().unwrap()),
        Some("false")
    );
    let at = (end + Duration::nanoseconds(999_999_999))
        .trunc_subsecs(0)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    assert!(
        body.contains(&format!(
            "no capacity for `{MODEL}` with client-side `tools` until {at}: every target \
             that can run them is exhausted or locked for now"
        )),
        "{body}"
    );
    assert_eq!(rec.count(), 0);
}

#[tokio::test]
async fn locked_api_tier_beside_acp_only_account_is_503_not_400() {
    for kind in [LockKind::Transient, LockKind::Hard] {
        let (anthropic, rec, _) = anthropic_mock().await;
        let (api, api_rec, _) = anthropic_mock().await;
        // The HTTP OAuth account is disabled: only the API tier could run
        // the tools, and it is locked for now.
        let h = harness(&anthropic, false, Some(&api));
        lock(&h, "api:tools-api", kind, PRIVATE_REASON);
        let (st, _, body) = ask(&h).await;
        assert_retryable_503(&h, st, &body, "api:tools-api", PRIVATE_REASON);
        assert_eq!(rec.count(), 0, "{kind:?}");
        assert_eq!(api_rec.count(), 0, "{kind:?}");
    }
}

#[tokio::test]
async fn out_of_credit_api_tier_beside_acp_only_account_is_the_credit_503() {
    let (anthropic, _, _) = anthropic_mock().await;
    let (api, api_rec, _) = anthropic_mock().await;
    let h = harness(&anthropic, false, Some(&api));
    let cfg = h.state.config.current();
    let p = cfg.api_provider(API).unwrap();
    h.state.pool.record_credit_warning(
        API,
        CreditWarningKind::Exhausted,
        MODEL,
        "insufficient credit",
        Some(402),
    );
    h.state.pool.trip_credit_breaker(p, MODEL, None);
    let (st, hd, body) = ask(&h).await;
    assert_eq!(st, 503, "{body}");
    assert!(body.contains("out of credit"), "{body}");
    assert!(!body.contains("not supported"), "{body}");
    assert_eq!(hd["x-pill-router-upstream-status"], "402");
    assert!(errors_of_kind(&h, "client_tools_unsupported").is_empty());
    assert_eq!(api_rec.count(), 0);
}

#[tokio::test]
async fn failed_oauth_attempt_then_acp_only_skip_reports_the_upstream_failure() {
    // The HTTP OAuth account is tried and fails; the ACP-only account is
    // then skipped for the tools. The 503 carries the real failure, never
    // "tools unsupported".
    let (anthropic, rec, fail) = anthropic_mock().await;
    let h = harness(&anthropic, true, None);
    *fail.lock().unwrap() = Some((
        500,
        json!({"type": "error", "error": {
            "type": "api_error",
            "message": "upstream exploded on purpose"
        }}),
    ));
    let (st, _, body) = ask(&h).await;
    assert_eq!(st, 503, "{body}");
    assert_eq!(rec.count(), 1);
    assert!(body.contains("upstream exploded on purpose"), "{body}");
    assert!(!body.contains("client-side tools"), "{body}");
    assert!(!body.contains("client tools"), "{body}");
    assert!(!body.contains("unsupported"), "{body}");
    assert!(errors_of_kind(&h, "client_tools_unsupported").is_empty());
    let failed = errors_of_kind(&h, "all_targets_failed");
    assert_eq!(failed.len(), 1, "{failed:?}");
    let msg = &failed[0].message;
    assert!(msg.contains("upstream exploded on purpose"), "{msg}");
    assert!(!msg.contains("client tools"), "{msg}");
    assert!(!msg.contains("unsupported"), "{msg}");
}

#[tokio::test]
async fn acp_only_pool_with_a_disabled_oauth_account_stays_400() {
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = harness(&anthropic, false, None);
    let (st, _, body) = ask(&h).await;
    assert_client_tools_400(&h, st, &body);
    assert_eq!(rec.count(), 0);
}

#[tokio::test]
async fn acp_only_pool_with_a_disabled_but_locked_oauth_account_stays_400() {
    // A lock on a disabled account changes nothing: it still cannot serve.
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = harness(&anthropic, false, None);
    lock(&h, "acct:oauth-acct", LockKind::Hard, "quota exhausted");
    let (st, _, body) = ask(&h).await;
    assert_client_tools_400(&h, st, &body);
    assert_eq!(rec.count(), 0);
}

#[tokio::test]
async fn oauth_account_refusing_the_model_by_plan_stays_400() {
    // Known before planning: the (account, model) pair is hard-locked.
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = harness(&anthropic, true, None);
    lock(
        &h,
        &account_model_key(OAUTH, MODEL),
        LockKind::Hard,
        "model not on this plan",
    );
    let (st, _, body) = ask(&h).await;
    assert_client_tools_400(&h, st, &body);
    assert_eq!(rec.count(), 0);
}

#[tokio::test]
async fn oauth_account_refusing_the_model_during_the_request_is_400() {
    // Found out on this request: the upstream refuses the model by plan.
    let (anthropic, rec, fail) = anthropic_mock().await;
    *fail.lock().unwrap() = Some(plan_refusal());
    let h = harness(&anthropic, true, None);
    let (st, _, body) = ask(&h).await;
    assert_client_tools_400(&h, st, &body);
    assert_eq!(rec.count(), 1);
    // The refusal locked only that (account, model) pair.
    let now = h.router.now();
    let pair = h
        .router
        .locks()
        .get(&account_model_key(OAUTH, MODEL), now)
        .map(|l| l.kind);
    assert_eq!(pair, Some(LockKind::Hard));
    assert!(h.router.locks().get("acct:oauth-acct", now).is_none());
}

#[tokio::test]
async fn sticky_oauth_account_waited_on_then_refusing_the_model_is_400() {
    // A session pinned to the HTTP OAuth account, which has a short
    // transient lock: the plan waits it out (keeping the account's
    // `LOCKED:Transient` skip in its tier), then the account refuses the
    // model. That stale skip is no target "out for now": the answer is the
    // same 400 as when the refusal is known before planning.
    let (anthropic, rec, fail) = anthropic_mock().await;
    let h = harness(&anthropic, true, None);
    let session = [(SESSION_HEADER, "pinned-session")];
    let (st, _, body) = ask_with(&h, MODEL, &session).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(rec.count(), 1);

    h.router.observe_rejection(
        "acct:oauth-acct",
        LockKind::Transient,
        Some(Duration::seconds(1)),
        None,
        PRIVATE_REASON,
    );
    let key = SessionKey {
        value: "pinned-session".into(),
        source: SessionKeySource::Header,
        field: SESSION_HEADER.into(),
    };
    let plan = h
        .router
        .plan_readonly(&h.state.config.current(), MODEL, Some(&key))
        .unwrap();
    assert!(
        matches!(&plan.affinity, AffinityDecision::WaitThenUse { target, .. } if target == "acct:oauth-acct"),
        "{:?}",
        plan.affinity
    );
    // The shape this guards: planned (in the chain) and skipped at once.
    assert!(plan.chain().contains(&"acct:oauth-acct".to_string()));
    assert!(
        plan.tiers
            .iter()
            .flat_map(|t| t.skipped.iter())
            .any(|(k, _)| k == "acct:oauth-acct"),
        "{:?}",
        plan.tiers
    );

    *fail.lock().unwrap() = Some(plan_refusal());
    let (st, _, body) = ask_with(&h, MODEL, &session).await;
    assert_client_tools_400(&h, st, &body);
    assert_eq!(rec.count(), 2);
    assert!(!body.contains(PRIVATE_REASON), "{body}");
}

/// A discovered `claude-*` model: the Claude Code owner account (HTTP OAuth)
/// does not list it, the ACP-only Antigravity account does.
const DISCOVERED: &str = "claude-opus-9-thinking";
const AG: &str = "ag-acct";

fn discovered_harness(anthropic: &str) -> Harness {
    let toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{anthropic}"
        [[accounts]]
        id = "{OAUTH}"
        provider = "claude_code"
        http_oauth_enabled = true
        [[accounts]]
        id = "{AG}"
        provider = "antigravity"
        "#
    );
    let h = Harness::new(&toml);
    h.db.upsert_account(OAUTH, SubscriptionProvider::ClaudeCode, "", "active")
        .unwrap();
    h.db.upsert_account(AG, SubscriptionProvider::Antigravity, "", "active")
        .unwrap();
    store_oauth_credential(&h);
    h.router.catalog().upsert_models([DiscoveredModel {
        source_kind: DiscoveredSourceKind::Subscription,
        source_id: AG.into(),
        origin: Default::default(),
        model_id: DISCOVERED.into(),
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
    h
}

#[tokio::test]
async fn discovered_owner_not_found_with_only_an_acp_lister_is_400() {
    // The owner is tried, does not know the model (404), and only an
    // ACP-only provider listed it: no target here can run client tools for
    // this model, on the first request and its repeat alike.
    let (anthropic, rec, fail) = anthropic_mock().await;
    *fail.lock().unwrap() = Some((
        404,
        json!({"type": "error", "error": {
            "type": "not_found_error",
            "message": format!("model: {DISCOVERED}")
        }}),
    ));
    let h = discovered_harness(&anthropic);
    let plan = h
        .router
        .plan_readonly(&h.state.config.current(), DISCOVERED, None)
        .unwrap();
    assert_eq!(plan.source.label(), "discovered");

    let (st, _, body) = ask_with(&h, DISCOVERED, &[]).await;
    assert_client_tools_400(&h, st, &body);
    assert_eq!(rec.count(), 1);
    let now = h.router.now();
    assert_eq!(
        h.router
            .locks()
            .get(&account_model_key(OAUTH, DISCOVERED), now)
            .map(|l| l.kind),
        Some(LockKind::Hard)
    );

    // The repeat plans the owner as refusing the model: the same 400,
    // without another round trip.
    let (st, _, body) = ask_with(&h, DISCOVERED, &[]).await;
    assert_eq!(st, 400, "{body}");
    assert!(
        body.contains("client-side `tools` are not supported"),
        "{body}"
    );
    assert_eq!(rec.count(), 1);
}

#[tokio::test]
async fn healthy_oauth_account_serves_tools_beside_acp_only_one() {
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = harness(&anthropic, true, None);
    let (st, _, body) = ask(&h).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(rec.count(), 1);
}

// ------------------------------------------------ Retry-After by request shape

/// A [`harness_with`] on a manual clock.
fn clocked(anthropic: &str, oauth_enabled: bool, api: Option<&str>) -> Harness {
    harness_with(
        anthropic,
        oauth_enabled,
        api,
        HarnessOpts {
            clock: Some(Arc::new(ManualClock::new(Utc::now()))),
            ..Default::default()
        },
    )
}

/// Lock `key` for `secs` seconds on the router's clock.
fn lock_for(h: &Harness, key: &str, secs: i64) {
    h.router.observe_rejection(
        key,
        LockKind::Transient,
        Some(Duration::seconds(secs)),
        None,
        PRIVATE_REASON,
    );
}

/// [`tools_request`] with its `tools` replaced (or removed, for `None`).
fn request_with_tools(tools: Option<Value>) -> Value {
    let mut req = tools_request(MODEL);
    match tools {
        Some(t) => req["tools"] = t,
        None => {
            req.as_object_mut().unwrap().remove("tools");
        }
    }
    req
}

async fn post_messages(h: &Harness, req: Value) -> (u16, HeaderMap, String) {
    let (st, hd, body) = h.post("/v1/messages", req).await;
    (st.as_u16(), hd, String::from_utf8_lossy(&body).to_string())
}

fn assert_plan_time_503(st: u16, body: &str) {
    assert_eq!(st, 503, "{body}");
    let body = &without_until(body);
    assert!(
        body.contains(&format!(
            "no capacity for `{MODEL}`: every tier is exhausted or ineligible"
        )),
        "{body}"
    );
}

/// B1 + B3. Plan time, every target out: a tools request counts only the
/// targets that could run its tools, so the ACP-only account's 5s lock is
/// no hint (the lock alone says 5); the same route without tools still
/// says 5.
#[tokio::test]
async fn plan_time_hint_for_tools_counts_only_tool_capable_targets() {
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = clocked(&anthropic, false, Some(&anthropic));
    lock_for(&h, "acct:acp-acct", 5);
    lock_for(&h, "api:tools-api", 60);
    let (st, hd, body) = post_messages(&h, tools_request(MODEL)).await;
    assert_plan_time_503(st, &body);
    assert_eq!(retry_hint(&hd), Some((60, 60000)));
    let (st, hd, body) = post_messages(&h, request_with_tools(None)).await;
    assert_plan_time_503(st, &body);
    assert_eq!(retry_hint(&hd), Some((5, 5000)));
    assert_eq!(rec.count(), 0);
}

/// B2. Only an ACP-only account is out (5s): a tools request has no target
/// that could run its tools on a clock, so no header. Same status and
/// body bytes as without tools (which still names the 5s).
#[tokio::test]
async fn plan_time_tools_request_with_only_acp_skips_sends_no_header() {
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = clocked(&anthropic, false, None);
    lock_for(&h, "acct:acp-acct", 5);
    let (st, hd, tools_body) = post_messages(&h, tools_request(MODEL)).await;
    assert_plan_time_503(st, &tools_body);
    assert_eq!(retry_hint(&hd), None);
    let (st2, hd2, plain_body) = post_messages(&h, request_with_tools(None)).await;
    assert_eq!(st2, st);
    assert_eq!(retry_hint(&hd2), Some((5, 5000)));
    assert_eq!(tools_body, plain_body);
    assert_eq!(errors_of_kind(&h, "no_capacity").len(), 2);
    assert!(errors_of_kind(&h, "client_tools_unsupported").is_empty());
    assert_eq!(rec.count(), 0);
}

/// A plan-time `no_capacity` row names the client family and session key
/// source of the request behind it, never its User-Agent or session key.
#[tokio::test]
async fn no_capacity_rows_name_the_client() {
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = clocked(&anthropic, false, None);
    lock_for(&h, "acct:acp-acct", 5);
    let (st, _, body) = h
        .post_with(
            "/v1/messages",
            request_with_tools(None),
            &[
                ("user-agent", "claude-cli/2.1.0 (external, cli)"),
                ("x-stainless-lang", "js"),
                ("x-session-id", "conversation-key-1"),
            ],
        )
        .await;
    assert_plan_time_503(st.as_u16(), &String::from_utf8_lossy(&body));
    let (st, _, body) = h
        .post_with(
            "/v1/messages",
            request_with_tools(None),
            &[("user-agent", "OpenAI/Python 1.55.0")],
        )
        .await;
    assert_plan_time_503(st.as_u16(), &String::from_utf8_lossy(&body));
    let (st, _, body) = h.post("/v1/messages", request_with_tools(None)).await;
    assert_plan_time_503(st.as_u16(), &String::from_utf8_lossy(&body));
    // Newest first.
    let rows = errors_of_kind(&h, "no_capacity");
    let got: Vec<_> = rows.iter().map(|e| (e.client, e.session_source)).collect();
    assert_eq!(
        got,
        [
            (Some(ClientFamily::Other), None),
            (Some(ClientFamily::Sdk), None),
            (
                Some(ClientFamily::ClaudeCode),
                Some(SessionKeySource::Header)
            ),
        ]
    );
    let dump = format!("{rows:?}");
    assert!(!dump.contains("conversation-key-1"), "{dump}");
    assert!(!dump.contains("claude-cli"), "{dump}");
    assert_eq!(rec.count(), 0);
}

/// B4. `"tools": []` is no client tools: at plan time (the ACP-only lock
/// counts) and in the failover loop alike (the ACP-only account is tried,
/// never the tools 400).
#[tokio::test]
async fn empty_tools_are_no_tools_at_plan_time_and_in_the_loop() {
    let (anthropic, _, _) = anthropic_mock().await;
    let h = clocked(&anthropic, false, Some(&anthropic));
    lock_for(&h, "acct:acp-acct", 5);
    lock_for(&h, "api:tools-api", 60);
    let (st, hd, body) = post_messages(&h, request_with_tools(Some(json!([])))).await;
    assert_plan_time_503(st, &body);
    assert_eq!(retry_hint(&hd), Some((5, 5000)));

    // The loop agrees: the ACP-only account is not tool-skipped.
    let (anthropic, _, _) = anthropic_mock().await;
    let h = clocked(&anthropic, false, None);
    let (st, _, body) = post_messages(&h, request_with_tools(Some(json!([])))).await;
    assert_ne!(st, 400, "{body}");
    assert!(errors_of_kind(&h, "client_tools_unsupported").is_empty());
    // Control: real tools on the same route are the tools 400.
    let (anthropic, _, _) = anthropic_mock().await;
    let h = clocked(&anthropic, false, None);
    let (st, _, body) = post_messages(&h, tools_request(MODEL)).await;
    assert_client_tools_400(&h, st, &body);
}

/// B4 under the Anthropic tool allow-list (A1): a `tools` entry with no
/// string `name` has no canonical form, so it is Anthropic wire only
/// (`wire_tools`), never dropped for an ACP harness. At plan time only the
/// Anthropic API provider counts (its 60 s lock is the hint, not the
/// harness's 5 s). In the loop, with only the ACP-only account switched on,
/// it is a media 400 naming `Anthropic-only tools`, never the tools 400 and
/// never run by the harness without the entry: `input_modality_disabled`
/// while the disabled HTTP OAuth account, which could take it, is on the
/// route, `unsupported_input_modality` once it is gone.
#[tokio::test]
async fn nameless_tools_reach_the_anthropic_wire_only() {
    let dropped = json!([{"description": "no name", "input_schema": {"type": "object"}}]);
    let (anthropic, _, _) = anthropic_mock().await;
    let h = clocked(&anthropic, false, Some(&anthropic));
    lock_for(&h, "acct:acp-acct", 5);
    lock_for(&h, "api:tools-api", 60);
    let (st, hd, body) = post_messages(&h, request_with_tools(Some(dropped.clone()))).await;
    assert_plan_time_503(st, &body);
    assert_eq!(retry_hint(&hd), Some((60, 60000)));

    let (anthropic, _, _) = anthropic_mock().await;
    let h = clocked(&anthropic, false, None);
    let (st, hd, body) = post_messages(&h, request_with_tools(Some(dropped.clone()))).await;
    assert_eq!(st, 400, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["code"], "input_modality_disabled", "{body}");
    assert_eq!(
        v["error"]["message"],
        format!(
            "model {MODEL} has no target switched on that can take Anthropic-only tools: one \
             that can is disabled or paused by a $0 spend cap"
        ),
        "{body}"
    );
    assert_eq!(hd["x-should-retry"], "false", "{hd:?}");
    assert_eq!(retry_hint(&hd), None, "{hd:?}");
    let rows = errors_of_kind(&h, "input_modality_disabled");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].status, Some(400), "{rows:?}");
    assert_eq!(rows[0].target, None, "{rows:?}");
    assert_eq!(
        rows[0].message,
        "no target of this route that is switched on can take Anthropic-only tools: one that \
         can is disabled or paused by a $0 spend cap"
    );
    assert!(errors_of_kind(&h, "client_tools_unsupported").is_empty());

    // Without the disabled account no target could ever take it.
    h.state
        .config
        .update(|c| {
            c.accounts.retain(|a| a.id != OAUTH);
            Ok(())
        })
        .unwrap();
    let (st, hd, body) = post_messages(&h, request_with_tools(Some(dropped))).await;
    assert_eq!(st, 400, "{body}");
    assert!(body.contains("unsupported_input_modality"), "{body}");
    assert!(body.contains("cannot take Anthropic-only tools"), "{body}");
    assert!(hd.get("x-should-retry").is_none(), "{hd:?}");
    assert!(errors_of_kind(&h, "client_tools_unsupported").is_empty());
}

/// The account beside [`OAUTH`] in [`refusal_harness`].
const SECOND: &str = "second-acct";

/// Claude Code [`OAUTH`] (HTTP OAuth, free) then [`SECOND`] (HTTP OAuth or
/// ACP-only) in one strict-priority tier, then the API tier [`API`], on a
/// manual clock.
fn refusal_harness(anthropic: &str, second_http_oauth: bool) -> Harness {
    claude_code_harness(anthropic, &[(OAUTH, true), (SECOND, second_http_oauth)])
}

/// Claude Code `accounts` (id, HTTP OAuth opted in) in one strict-priority
/// tier, in order, then the API tier [`API`], on a manual clock. Each HTTP
/// OAuth account has a stored credential.
fn claude_code_harness(anthropic: &str, accounts: &[(&str, bool)]) -> Harness {
    claude_code_harness_with_api(anthropic, accounts, "")
}

/// [`claude_code_harness`] with `api_extra` (TOML lines such as a spend cap)
/// in [`API`]'s table.
fn claude_code_harness_with_api(
    anthropic: &str,
    accounts: &[(&str, bool)],
    api_extra: &str,
) -> Harness {
    let mut toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{anthropic}"
        "#
    );
    for (id, http_oauth) in accounts {
        toml.push_str(&format!(
            r#"
        [[accounts]]
        id = "{id}"
        provider = "claude_code"
        http_oauth_enabled = {http_oauth}
        "#
        ));
    }
    toml.push_str(&format!(
        r#"
        [[api_providers]]
        id = "{API}"
        dialect = "anthropic_messages"
        base_url = "{anthropic}"
        {api_extra}
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["{API}"] }}
        "#
    ));
    let h = Harness::with(
        &toml,
        HarnessOpts {
            clock: Some(Arc::new(ManualClock::new(Utc::now()))),
            ..Default::default()
        },
    );
    h.add_key(API, "sk-test-tools-api-000000002");
    for (id, http_oauth) in accounts {
        h.db.upsert_account(id, SubscriptionProvider::ClaudeCode, "", "active")
            .unwrap();
        if *http_oauth {
            store_oauth_credential_for(&h, id);
        }
    }
    h
}

/// Anthropic's terse transport refusal over HTTP OAuth.
fn terse_429() -> (u16, Value) {
    (
        429,
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": "Error"}}),
    )
}

/// A body with no client tools that does not parse to the neutral form, so
/// no harness could take it over: a terse 429 on it is a shape refusal.
fn unparseable_request() -> Value {
    json!({"model": MODEL, "max_tokens": 16, "messages": "look it up"})
}

fn assert_all_failed_503(st: u16, body: &str) {
    assert_eq!(st, 503, "{body}");
    assert!(body.contains("every target failed"), "{body}");
}

/// The text of the 400 for a shape no Claude Code account serves: it names
/// the requested model and no account or provider, and neither a client nor
/// another router in front of this one can take it for a limit.
fn assert_refusal_is_no_limit(body: &str, tools: bool, case: &str) {
    let v: Value = serde_json::from_str(body).unwrap();
    assert_eq!(v["error"]["type"], "invalid_request_error", "{case}");
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(msg.contains(&format!("`{MODEL}`")), "{case}: {msg}");
    assert_eq!(msg.contains("client-side tools"), tools, "{case}: {msg}");
    let lower = msg.to_ascii_lowercase();
    for word in ["429", "rate limit", "quota", OAUTH, SECOND, API] {
        assert!(!lower.contains(word), "{case}: `{word}` in {msg}");
    }
    // By its words alone, with its error type, and as a whole body.
    assert_eq!(classify_error_text("", msg), ErrorKind::Other, "{case}");
    assert_eq!(
        classify_error_text("invalid_request_error", msg),
        ErrorKind::Invalid,
        "{case}"
    );
    assert_eq!(classify_error_text("", body), ErrorKind::Invalid, "{case}");
}

/// C1 + C2. After the first Claude Code HTTP OAuth account's shape refusal,
/// the plan-skipped Claude Code HTTP OAuth account (5s) would refuse alike:
/// only the API provider (60s) counts, with or without tools (the sibling's
/// lock alone says 5).
#[tokio::test]
async fn after_a_claude_oauth_shape_refusal_its_siblings_are_no_hint() {
    for (label, req) in [
        ("tools", tools_request(MODEL)),
        ("no tools", unparseable_request()),
    ] {
        let (anthropic, rec, fail) = anthropic_mock().await;
        *fail.lock().unwrap() = Some(terse_429());
        let h = refusal_harness(&anthropic, true);
        lock_for(&h, &format!("acct:{SECOND}"), 5);
        lock_for(&h, &format!("api:{API}"), 60);
        let (st, hd, body) = post_messages(&h, req).await;
        assert_all_failed_503(st, &body);
        assert_eq!(retry_hint(&hd), Some((60, 60000)), "{label}");
        assert_eq!(rec.count(), 1, "{label}: only the first account is called");
        assert_eq!(
            errors_of_kind(&h, "oauth_terse_429_unfallbackable").len(),
            1,
            "{label}"
        );
    }
}

/// C3. An ACP-only Claude Code account (5s) is no hint after the refusal
/// either: its harness declines every shape Anthropic refuses over HTTP
/// OAuth (a body that does not parse, here), so only the API provider (60s)
/// counts.
#[tokio::test]
async fn after_a_claude_oauth_shape_refusal_harness_only_accounts_are_no_hint() {
    let (anthropic, rec, fail) = anthropic_mock().await;
    *fail.lock().unwrap() = Some(terse_429());
    let h = refusal_harness(&anthropic, false);
    lock_for(&h, &format!("acct:{SECOND}"), 5);
    lock_for(&h, &format!("api:{API}"), 60);
    let (st, hd, body) = post_messages(&h, unparseable_request()).await;
    assert_all_failed_503(st, &body);
    assert_eq!(retry_hint(&hd), Some((60, 60000)));
    assert_eq!(rec.count(), 1);
}

/// C4. No refusal: the first account fails without a lock (an empty
/// completion) and is the only target tried: the non-retryable empty
/// completion 502, never a refusal 400, and no header.
#[tokio::test]
async fn without_a_refusal_a_lockless_failure_still_sends_no_header() {
    let (anthropic, rec, fail) = anthropic_mock().await;
    *fail.lock().unwrap() = Some((
        200,
        json!({
            "id": "msg_empty",
            "type": "message",
            "role": "assistant",
            "model": MODEL,
            "content": [],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 3, "output_tokens": 0}
        }),
    ));
    let h = refusal_harness(&anthropic, true);
    lock_for(&h, &format!("acct:{SECOND}"), 5);
    lock_for(&h, &format!("api:{API}"), 60);
    let (st, hd, body) = post_messages(&h, tools_request(MODEL)).await;
    assert_eq!(st, 502, "{body}");
    assert!(body.contains("empty completion"), "{body}");
    assert_eq!(hd["x-should-retry"], "false");
    assert_eq!(retry_hint(&hd), None);
    assert_eq!(rec.count(), 1);
    assert!(errors_of_kind(&h, "oauth_terse_429_unfallbackable").is_empty());
}

/// An upstream `500`: a transient failure, which locks the account for the
/// default 5s.
fn upstream_500() -> (u16, Value) {
    (
        500,
        json!({"type": "error", "error": {"type": "api_error", "message": "Internal error"}}),
    )
}

/// C4a and C4b: no refusal. The first Claude Code HTTP OAuth account fails
/// with a 500 (5s lock), the plan-skipped one beside it is locked
/// `second_secs`, the API provider 60s: the hint is `want`.
async fn assert_no_refusal_hint(second_secs: i64, want: (u64, u64)) {
    let (anthropic, rec, fail) = anthropic_mock().await;
    *fail.lock().unwrap() = Some(upstream_500());
    let h = refusal_harness(&anthropic, true);
    lock_for(&h, &format!("acct:{SECOND}"), second_secs);
    lock_for(&h, &format!("api:{API}"), 60);
    let (st, hd, body) = post_messages(&h, tools_request(MODEL)).await;
    assert_all_failed_503(st, &body);
    assert_eq!(retry_hint(&hd), Some(want));
    assert_eq!(rec.count(), 1);
    assert!(
        h.router
            .locks()
            .get(&format!("acct:{OAUTH}"), h.router.now())
            .is_some(),
        "the 500 locked the tried account"
    );
    assert!(errors_of_kind(&h, "oauth_terse_429_unfallbackable").is_empty());
}

/// C4a. Without a refusal, a plan-skipped Claude Code HTTP OAuth account
/// counts: it frees up first (3s).
#[tokio::test]
async fn without_a_refusal_a_skipped_claude_oauth_account_counts() {
    assert_no_refusal_hint(3, (3, 3000)).await;
}

/// C4b. Without a refusal, a tried Claude Code HTTP OAuth account counts:
/// its 5s lock ends before the skipped one's 10s.
#[tokio::test]
async fn without_a_refusal_a_tried_claude_oauth_account_counts() {
    assert_no_refusal_hint(10, (5, 5000)).await;
}

/// C5. A Claude Code HTTP OAuth account fails first (500, 5s lock), then the
/// next refuses the request's shape: the first would refuse it alike, so
/// its 5s is no hint either; only the API provider (60s) counts.
#[tokio::test]
async fn a_claude_oauth_account_tried_before_the_refusal_is_no_hint() {
    let (anthropic, rec) = anthropic_sequence_mock(vec![upstream_500(), terse_429()]).await;
    let h = claude_code_harness(&anthropic, &[(OAUTH, true), (SECOND, true)]);
    lock_for(&h, &format!("api:{API}"), 60);
    let (st, hd, body) = post_messages(&h, tools_request(MODEL)).await;
    assert_all_failed_503(st, &body);
    assert_eq!(retry_hint(&hd), Some((60, 60000)));
    assert_eq!(rec.count(), 2, "both accounts are called once");
    assert!(
        h.router
            .locks()
            .get(&format!("acct:{OAUTH}"), h.router.now())
            .is_some(),
        "the 500 locked the first account"
    );
    assert_eq!(
        errors_of_kind(&h, "oauth_terse_429_unfallbackable").len(),
        1
    );
}

/// C6. After a Claude Code HTTP OAuth shape refusal, an API provider the
/// pool refuses with no retry time (a $0 daily or monthly spend cap pauses
/// it) gives a retry nothing, as a disabled one does: the refusal is the
/// non-retryable 400, with or without tools, and the provider is never
/// called. Control: a reached $5 daily cap frees up at the next UTC day, so
/// the same refusal stays a 503, never the 400 (the next UTC day is usually
/// past the 300 s limit: then it says not to retry and names that time).
#[tokio::test]
async fn after_a_claude_oauth_shape_refusal_a_paused_api_is_no_retry() {
    for api_extra in [
        "daily_cap_usd = 0.0",
        "monthly_cap_usd = 0.0",
        "daily_cap_usd = 5.0\nmonthly_cap_usd = 0.0",
        "enabled = false",
    ] {
        for (label, req) in [
            ("tools", tools_request(MODEL)),
            ("no tools", unparseable_request()),
        ] {
            let (anthropic, rec, fail) = anthropic_mock().await;
            *fail.lock().unwrap() = Some(terse_429());
            let h = claude_code_harness_with_api(
                &anthropic,
                &[(OAUTH, true), (SECOND, true)],
                api_extra,
            );
            let (st, hd, body) = post_messages(&h, req).await;
            assert_eq!(st, 400, "{api_extra} / {label}: {body}");
            assert_eq!(
                hd["x-pill-router-error"], "oauth_terse_429_unsupported",
                "{api_extra} / {label}"
            );
            assert_eq!(hd["x-should-retry"], "false", "{api_extra} / {label}");
            assert_eq!(retry_hint(&hd), None, "{api_extra} / {label}");
            assert_refusal_is_no_limit(&body, label == "tools", &format!("{api_extra} / {label}"));
            assert_eq!(
                rec.count(),
                1,
                "{api_extra} / {label}: only the first account is called"
            );
        }
    }

    // Control: a reached $5 daily cap is only for now.
    let (anthropic, rec, fail) = anthropic_mock().await;
    *fail.lock().unwrap() = Some(terse_429());
    let h = claude_code_harness_with_api(
        &anthropic,
        &[(OAUTH, true), (SECOND, true)],
        "daily_cap_usd = 5.0",
    );
    h.state
        .ledger
        .record(&UsageRecord {
            ts: h.router.now(),
            model: MODEL.into(),
            target: format!("api:{API}"),
            requests: 1,
            actual_api_usd: 5.0,
            ..Default::default()
        })
        .unwrap();
    assert!(h.state.pool.spend_today(API) >= 5.0);
    let (st, hd, body) = post_messages(&h, tools_request(MODEL)).await;
    assert_all_failed_503(st, &body);
    assert_eq!(hd["x-pill-router-error"], "all_targets_failed", "{body}");
    // A 503 (no 400) until the cap rolls over at the next UTC day.
    assert_waits_for_the_daily_rollover(&h, &hd, &body, "reached cap");
    assert_eq!(rec.count(), 1);
}

/// C6b. A paused API provider the plan skipped as locked (the lock began
/// before its cap went to $0) is no retry target either: no lock end brings
/// it back, so the refusal is the non-retryable 400 and the provider is
/// never called. Control: a locked API whose $5 daily cap is not reached
/// frees up when its lock ends, so the refusal stays a retryable 503 naming
/// that lock.
#[tokio::test]
async fn after_a_claude_oauth_shape_refusal_a_locked_paused_api_is_no_retry() {
    for api_extra in ["daily_cap_usd = 0.0", "monthly_cap_usd = 0.0"] {
        for (label, req) in [
            ("tools", tools_request(MODEL)),
            ("no tools", unparseable_request()),
        ] {
            let (anthropic, rec, fail) = anthropic_mock().await;
            *fail.lock().unwrap() = Some(terse_429());
            let h = claude_code_harness_with_api(
                &anthropic,
                &[(OAUTH, true), (SECOND, true)],
                api_extra,
            );
            lock_for(&h, &format!("api:{API}"), 60);
            let (st, hd, body) = post_messages(&h, req).await;
            assert_eq!(st, 400, "{api_extra} / {label}: {body}");
            assert_eq!(
                hd["x-pill-router-error"], "oauth_terse_429_unsupported",
                "{api_extra} / {label}"
            );
            assert_eq!(hd["x-should-retry"], "false", "{api_extra} / {label}");
            assert_eq!(retry_hint(&hd), None, "{api_extra} / {label}");
            assert_refusal_is_no_limit(&body, label == "tools", &format!("{api_extra} / {label}"));
            assert_eq!(
                rec.count(),
                1,
                "{api_extra} / {label}: only the first account is called"
            );
        }
    }

    // Control: a locked API with a nonzero cap is only out for now.
    for (label, req) in [
        ("tools", tools_request(MODEL)),
        ("no tools", unparseable_request()),
    ] {
        let (anthropic, rec, fail) = anthropic_mock().await;
        *fail.lock().unwrap() = Some(terse_429());
        let h = claude_code_harness_with_api(
            &anthropic,
            &[(OAUTH, true), (SECOND, true)],
            "daily_cap_usd = 5.0",
        );
        lock_for(&h, &format!("api:{API}"), 60);
        let (st, hd, body) = post_messages(&h, req).await;
        assert_all_failed_503(st, &body);
        assert_eq!(
            hd["x-pill-router-error"], "all_targets_failed",
            "{label}: {body}"
        );
        assert_ne!(
            hd.get("x-should-retry").map(|v| v.to_str().unwrap()),
            Some("false"),
            "{label}: {body}"
        );
        assert_eq!(retry_hint(&hd), Some((60, 60000)), "{label}");
        assert_eq!(rec.count(), 1, "{label}");
    }
}

// ------------------------------------- a paused API reads as a disabled one

/// D1. ACP-only Claude Code accounts (which cannot run client tools) beside
/// an API provider a $0 daily or monthly spend cap pauses: no wait brings
/// that provider back, so like a disabled one it leaves the tools request
/// nothing that could run them. The answer is `client_tools_unsupported`
/// (a non-retryable 400, no `Retry-After`), whether the pool refused the
/// provider or the plan skipped it as locked, and nothing upstream is
/// called. A disabled provider, locked or not, gives the same 400.
#[tokio::test]
async fn acp_only_accounts_beside_a_paused_api_is_the_client_tools_400() {
    for api_extra in [
        "daily_cap_usd = 0.0",
        "monthly_cap_usd = 0.0",
        "daily_cap_usd = 5.0\nmonthly_cap_usd = 0.0",
        "enabled = false",
    ] {
        for locked in [false, true] {
            let (anthropic, rec, _) = anthropic_mock().await;
            let h = claude_code_harness_with_api(
                &anthropic,
                &[(ACP, false), (SECOND, false)],
                api_extra,
            );
            if locked {
                lock_for(&h, &format!("api:{API}"), 60);
            }
            let label = format!("{api_extra} / locked {locked}");
            let (st, hd, body) = post_messages(&h, tools_request(MODEL)).await;
            assert_client_tools_400_for(&h, st, &body, &label);
            assert_eq!(retry_hint(&hd), None, "{label}");
            assert_eq!(rec.count(), 0, "{label}");
        }
    }
}

/// D2. Control for D1: a $5 daily cap the API provider has reached frees up
/// at the next UTC day, so beside ACP-only accounts the tools request stays
/// a 503 (past 5 minutes from that day, one that says not to retry), never
/// the 400, and the provider is not called.
#[tokio::test]
async fn acp_only_accounts_beside_a_reached_nonzero_cap_stay_a_503() {
    let (anthropic, rec, _) = anthropic_mock().await;
    let h = claude_code_harness_with_api(
        &anthropic,
        &[(ACP, false), (SECOND, false)],
        "daily_cap_usd = 5.0",
    );
    h.state
        .ledger
        .record(&UsageRecord {
            ts: h.router.now(),
            model: MODEL.into(),
            target: format!("api:{API}"),
            requests: 1,
            actual_api_usd: 5.0,
            ..Default::default()
        })
        .unwrap();
    assert!(h.state.pool.spend_today(API) >= 5.0);
    let (st, hd, body) = post_messages(&h, tools_request(MODEL)).await;
    assert_all_failed_503(st, &body);
    assert!(!body.contains("not supported"), "{body}");
    assert_eq!(hd["x-pill-router-error"], "all_targets_failed", "{body}");
    assert_waits_for_the_daily_rollover(&h, &hd, &body, "reached cap");
    assert!(errors_of_kind(&h, "client_tools_unsupported").is_empty());
    assert_eq!(rec.count(), 0);
}

/// D3. D1 with a tool-capable target merely out for now: beside ACP-only
/// accounts and an API provider a $0 daily cap pauses (locked or not), the
/// Claude Code HTTP OAuth account [`OAUTH`] is locked for 60 s. The paused
/// provider reads as disabled, but the locked account will serve the tools
/// again, so the answer is the retryable client-tools `no_capacity` 503
/// with that account's 60 s hint, never the 400, and nothing upstream is
/// called.
#[tokio::test]
async fn acp_only_accounts_beside_a_paused_api_and_a_locked_oauth_account_is_a_503() {
    for api_locked in [false, true] {
        let label = format!("daily_cap_usd = 0.0 / API locked {api_locked}");
        let (anthropic, rec, _) = anthropic_mock().await;
        let h = claude_code_harness_with_api(
            &anthropic,
            &[(ACP, false), (SECOND, false), (OAUTH, true)],
            "daily_cap_usd = 0.0",
        );
        lock_for(&h, &format!("acct:{OAUTH}"), 60);
        if api_locked {
            lock_for(&h, &format!("api:{API}"), 60);
        }
        let (st, hd, body) = post_messages(&h, tools_request(MODEL)).await;
        assert_eq!(st, 503, "{label}: {body}");
        assert!(
            body.contains(&format!(
                "no capacity for `{MODEL}` with client-side `tools`: every target that can run \
                 them is exhausted or locked for now"
            )),
            "{label}: {body}"
        );
        assert!(!body.contains("not supported"), "{label}: {body}");
        for private in [OAUTH, API, "acct:", "api:", PRIVATE_REASON] {
            assert!(
                !body.contains(private),
                "{label}: leaked `{private}`: {body}"
            );
        }
        assert_eq!(retry_hint(&hd), Some((60, 60000)), "{label}");
        assert_ne!(
            hd.get("x-should-retry").map(|v| v.to_str().unwrap()),
            Some("false"),
            "{label}: {body}"
        );
        assert_eq!(hd["x-pill-router-error"], "no_capacity", "{label}: {body}");
        let ledger = errors_of_kind(&h, "no_capacity");
        assert_eq!(ledger.len(), 1, "{label}: {ledger:?}");
        assert_eq!(ledger[0].status, Some(503), "{label}: {ledger:?}");
        assert!(
            ledger[0].message.contains(&format!("acct:{OAUTH}")),
            "{label}: {ledger:?}"
        );
        assert!(
            errors_of_kind(&h, "client_tools_unsupported").is_empty(),
            "{label}"
        );
        assert!(
            errors_of_kind(&h, "all_targets_failed").is_empty(),
            "{label}"
        );
        assert_eq!(rec.count(), 0, "{label}");
    }
}

/// The Codex account of [`late_refusal`].
const CODEX: &str = "codex-acct";

/// Claude Code [`OAUTH`] refuses the request's shape, then Codex [`CODEX`]
/// its quota: with `headers` that say so, or in the body alone. A poll sent
/// after that request read room on Codex first, so nothing is locked.
async fn late_refusal(headers: bool) -> (Harness, u16, HeaderMap, String) {
    let (anthropic, _, fail) = anthropic_mock().await;
    *fail.lock().unwrap() = Some(terse_429());
    let clock = Arc::new(ManualClock::new(Utc::now()));
    let polled: Arc<std::sync::OnceLock<Arc<ModelPoolRouter>>> = Arc::default();
    let refuse = {
        let (clock, polled) = (clock.clone(), polled.clone());
        move || {
            let (clock, polled) = (clock.clone(), polled.clone());
            async move {
                clock.advance(Duration::seconds(2));
                let read_at = clock.now() - Duration::seconds(1);
                let mut q = AccountQuota::new(CODEX, SubscriptionProvider::Codex, read_at);
                for kind in [BucketKind::FiveHour, BucketKind::SevenDay] {
                    let mut b = QuotaBucket::new(BucketKey::new(kind), 0.0, None);
                    b.mark_read(read_at);
                    q.upsert_bucket(b);
                }
                polled.get().unwrap().quotas().upsert(q);
                let mut r = json_resp(
                    429,
                    json!({"error": {"type": "usage_limit_reached", "message": "limit"}}),
                );
                if headers {
                    for (k, v) in [
                        ("x-codex-secondary-used-percent", "100"),
                        ("x-codex-secondary-window-minutes", "10080"),
                        ("x-codex-secondary-reset-after-seconds", "7200"),
                    ] {
                        r.headers_mut().insert(k, v.parse().unwrap());
                    }
                }
                r
            }
        }
    };
    let codex = spawn(Router::new().route("/backend-api/codex/responses", post(refuse))).await;
    let toml = format!(
        r#"
        [pollers]
        anthropic_base_url = "{anthropic}"
        openai_base_url = "{codex}"
        [[accounts]]
        id = "{OAUTH}"
        provider = "claude_code"
        http_oauth_enabled = true
        [[accounts]]
        id = "{CODEX}"
        provider = "codex"
        http_oauth_enabled = true
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "codex" }}
        "#
    );
    let opts = HarnessOpts {
        clock: Some(clock),
        ..Default::default()
    };
    let h = Harness::with(&toml, opts);
    assert!(polled.set(h.router.clone()).is_ok());
    for (id, provider) in [
        (OAUTH, SubscriptionProvider::ClaudeCode),
        (CODEX, SubscriptionProvider::Codex),
    ] {
        h.db.upsert_account(id, provider, "", "active").unwrap();
        store_oauth_credential_for(&h, id);
    }
    let (st, hd, body) = ask(&h).await;
    (h, st, hd, body)
}

/// A refusal out of date by the time it comes locks nothing, but the account
/// did fail for now: beside a Claude Code shape refusal the answer stays the
/// retryable 503, never the final 400.
#[tokio::test]
async fn a_late_refusal_beside_a_claude_oauth_shape_refusal_is_retryable() {
    for headers in [true, false] {
        let (h, st, hd, body) = late_refusal(headers).await;
        assert_all_failed_503(st, &body);
        assert!(hd.get("x-should-retry").is_none_or(|v| v != "false"));
        assert_eq!(
            errors_of_kind(&h, "oauth_terse_429_unfallbackable").len(),
            1
        );
        assert_eq!(errors_of_kind(&h, "quota_exhausted").len(), 1);
        let key = format!("acct:{CODEX}");
        let lock = h.router.locks().get(&key, h.router.now());
        assert!(lock.is_none(), "headers {headers}: {lock:?}");
    }
}
