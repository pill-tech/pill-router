//! The tokens a harness reports for its turn (the `usage` of a
//! `session/prompt` result), from the mock harness to the `/v1` caller, the
//! usage ledger and the cache diagnostics.

mod common;

use axum::http::StatusCode;
use common::*;
use pill_router_core::SubscriptionProvider;
use pill_router_core::config::{AccountConfig, HarnessBinary};
use pill_router_core::credentials::OAuthCredential;
use pill_router_core::pricing::{reference_pricing, token_cost_usd};
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::ModelRoute;
use pill_router_core::usage::UsageRollup;
use pill_router_planner::{META_CALIBRATION_SAMPLES, WindowKind};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

/// Served by the Claude Code accounts, `cc-1` first.
const OPUS: &str = "claude-opus-5-5";
/// Served by the Codex account `cx-1`.
const GPT: &str = "gpt-acp";
/// Served by the Antigravity account `ag-1`.
const GEMINI: &str = "gemini-acp";
/// Served by the Muse account `mu-1`.
const MUSE: &str = "muse-acp";
/// An image route, with a built-in price per image and per token.
const IMAGE: &str = "gpt-image-acp";

/// The mock harness on every account, each route on its subscription tier
/// only, so an API tier never answers for a harness. `claude`: the Claude
/// Code accounts of [`OPUS`]'s route, in order.
async fn usage_harness(claude: &[&str]) -> Harness {
    let h = harness().await;
    let account = |id: &str, provider: &str| -> AccountConfig {
        serde_json::from_value(json!({"id": id, "provider": provider, "label": id})).unwrap()
    };
    let route = |model: &str, provider: &str, accounts: &[&str]| -> ModelRoute {
        serde_json::from_value(
            json!({"model": model, "tiers": [{"strategy": "strict_priority",
            "target": {"kind": "subscription_pool", "provider": provider, "accounts": accounts}}]}),
        )
        .unwrap()
    };
    h.services
        .config
        .update(|c| {
            for id in claude.iter().filter(|id| **id != "cc-1") {
                c.accounts.push(account(id, "claude_code"));
            }
            c.accounts.push(account("cx-1", "codex"));
            c.accounts.push(account("mu-1", "muse"));
            c.models.retain(|m| m.model != OPUS);
            c.models.push(route(OPUS, "claude_code", claude));
            c.models.push(route(GPT, "codex", &["cx-1"]));
            c.models.push(route(GEMINI, "antigravity", &["ag-1"]));
            c.models.push(route(MUSE, "muse", &["mu-1"]));
            for p in SubscriptionProvider::ALL {
                let path = mock_bin();
                c.harness
                    .binaries
                    .insert(p, HarnessBinary { path, args: vec![] });
            }
            c.acp.prompt_timeout_secs = 20;
            Ok(())
        })
        .unwrap();
    let extra = claude
        .iter()
        .filter(|id| **id != "cc-1")
        .map(|id| (*id, SubscriptionProvider::ClaudeCode));
    for (id, provider) in extra.chain([
        ("cx-1", SubscriptionProvider::Codex),
        ("ag-1", SubscriptionProvider::Antigravity),
        ("mu-1", SubscriptionProvider::Muse),
    ]) {
        let db = &h.services.db;
        db.upsert_account(id, provider, id, "active").unwrap();
        let cred = OAuthCredential {
            access_token: "harness-access-value".into(),
            refresh_token: Some("harness-refresh-value".into()),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            ..Default::default()
        };
        db.set_account_credential(&h.services.vault, id, &cred.to_secret(), cred.expires_at)
            .unwrap();
    }
    h
}

fn home(h: &Harness, account: &str) -> PathBuf {
    let provider = match account {
        "cx-1" => "codex",
        "ag-1" => "antigravity",
        "mu-1" => "muse",
        _ => "claude_code",
    };
    let data = h.services.config.current().server.data_dir.clone();
    data.join("homes").join(provider).join(account)
}

fn write(h: &Harness, account: &str, file: &str, body: &str) {
    let dir = home(h, account);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(file), body).unwrap();
}

/// How many prompts the harness of `account` was sent.
fn prompts(h: &Harness, account: &str) -> usize {
    std::fs::read_to_string(home(h, account).join("mock-methods.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| *l == "session/prompt")
        .count()
}

const MESSAGES: &str = "/v1/messages";
const CHAT: &str = "/v1/chat/completions";
const RESPONSES: &str = "/v1/responses";

async fn ask(h: &Harness, endpoint: &str, model: &str, stream: bool) -> Resp {
    let body = if endpoint == RESPONSES {
        json!({"model": model, "stream": stream, "input": "hi"})
    } else {
        json!({"model": model, "max_tokens": 100, "stream": stream,
            "messages": [{"role": "user", "content": "hi"}]})
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        send(&h.app, json_req("POST", endpoint, body, &[])),
    )
    .await
    .expect("the harness must answer")
}

/// The `usage` a reply ends with, streamed or not (a Responses stream has it
/// in the `response` of its last event).
fn usage(r: &Resp) -> Value {
    if !r.body.is_null() {
        return r.body["usage"].clone();
    }
    r.text
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|v| {
            let usage = v.get("usage").or_else(|| v.pointer("/response/usage"));
            usage.filter(|u| !u.is_null()).cloned()
        })
        .next_back()
        .unwrap_or_else(|| panic!("no usage in {}", r.text))
}

fn ledger(h: &Harness) -> Vec<UsageRollup> {
    let hour_ago = chrono::Utc::now() - chrono::Duration::hours(1);
    h.services.db.usage_since(hour_ago).unwrap()
}

/// `[input, output, reasoning, cache read, cache write]` of a ledger row.
fn counts(r: &UsageRollup) -> [u64; 5] {
    [
        r.input_tokens,
        r.output_tokens,
        r.reasoning_tokens,
        r.cache_read_tokens,
        r.cache_write_tokens,
    ]
}

/// Asks `model` on every endpoint, streamed and not, with the harness of
/// `account` reporting `reported`: the caller, the one ledger row and the
/// cache diagnostic each get `want` (see [`counts`]).
async fn assert_counted(account: &str, model: &str, reported: Value, want: [u64; 5]) {
    let [input, output, reasoning, read, written] = want;
    for endpoint in [MESSAGES, CHAT, RESPONSES] {
        for stream in [false, true] {
            let what = format!("{endpoint}, stream: {stream}");
            let h = usage_harness(&["cc-1"]).await;
            write(&h, account, "mock-usage", &reported.to_string());
            let r = ask(&h, endpoint, model, stream).await;
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
            assert!(r.text.contains("echo: "), "{what}: {}", r.text);
            let prompt = input + read + written;
            let told = match endpoint {
                MESSAGES => json!({"input_tokens": input, "output_tokens": output,
                    "cache_read_input_tokens": read, "cache_creation_input_tokens": written}),
                CHAT => json!({"prompt_tokens": prompt, "completion_tokens": output,
                    "total_tokens": prompt + output,
                    "prompt_tokens_details": {"cached_tokens": read},
                    "completion_tokens_details": {"reasoning_tokens": reasoning}}),
                _ => json!({"input_tokens": prompt, "output_tokens": output,
                    "total_tokens": prompt + output,
                    "input_tokens_details": {"cached_tokens": read},
                    "output_tokens_details": {"reasoning_tokens": reasoning}}),
            };
            assert_eq!(usage(&r), told, "{what}");

            let rows = ledger(&h);
            assert_eq!(rows.len(), 1, "{what}: {rows:?}");
            let row = &rows[0];
            assert_eq!(row.target, format!("acct:{account}"), "{what}");
            assert_eq!(row.requests, 1, "{what}");
            assert_eq!(counts(row), want, "{what}");
            // Reasoning is priced as the output it is part of, not again.
            let pricing = reference_pricing(&h.services.config.current(), model);
            let price = token_cost_usd(&pricing, input, output, read, written);
            assert_eq!(price > 0.0, want != [0; 5], "{what}");
            assert!((row.api_equiv_usd - price).abs() < 1e-9, "{what}: {row:?}");

            let diag = send(&h.app, get("/api/diagnostics/cache-recent", &[])).await;
            let entries = diag.body["entries"].as_array().unwrap();
            assert_eq!(entries.len(), 1, "{what}: {}", diag.text);
            for (key, n) in [
                ("input_tokens", input),
                ("output_tokens", output),
                ("cache_read_tokens", read),
                ("cache_write_tokens", written),
            ] {
                assert_eq!(entries[0][key], n, "{what}: {key}");
            }
        }
    }
}

#[tokio::test]
async fn a_harness_reply_is_counted_as_the_harness_reports() {
    let reported = json!({"inputTokens": 11, "outputTokens": 22, "cachedReadTokens": 3300,
        "cachedWriteTokens": 440, "totalTokens": 3773});
    assert_counted("cc-1", OPUS, reported, [11, 22, 0, 3300, 440]).await;
}

#[tokio::test]
async fn codex_thought_tokens_are_reasoning_inside_the_output() {
    let reported = json!({"inputTokens": 11, "outputTokens": 220, "cachedReadTokens": 3300,
        "cachedWriteTokens": 0, "thoughtTokens": 150, "totalTokens": 3531});
    assert_counted("cx-1", GPT, reported, [11, 220, 150, 3300, 0]).await;
}

/// The `usage` of a real Antigravity turn (the second of its session).
fn antigravity_usage() -> Value {
    json!({"inputTokens": 2241, "outputTokens": 120, "cachedReadTokens": 10414,
        "cachedWriteTokens": 0, "thoughtTokens": 116, "totalTokens": 12775})
}

/// [`antigravity_usage`] as [`counts`] gives it.
const ANTIGRAVITY_COUNTS: [u64; 5] = [2241, 120, 116, 10414, 0];

#[tokio::test]
async fn an_antigravity_reply_is_counted_as_its_harness_reports() {
    assert_counted("ag-1", GEMINI, antigravity_usage(), ANTIGRAVITY_COUNTS).await;
}

/// A `usage_update` says how full the context is. It is no count of the
/// turn, neither in place of the result's `usage` nor on top of it.
#[tokio::test]
async fn a_usage_update_changes_no_count() {
    for (reported, want, total) in [
        (Value::Null, [0; 5], 0),
        (antigravity_usage(), ANTIGRAVITY_COUNTS, 12775),
    ] {
        for stream in [false, true] {
            let what = format!("{reported}, stream: {stream}");
            let h = usage_harness(&["cc-1"]).await;
            write(
                &h,
                "ag-1",
                "mock-usage-update",
                r#"{"used": 777777, "size": 1048576}"#,
            );
            write(&h, "ag-1", "mock-usage", &reported.to_string());
            let r = ask(&h, CHAT, GEMINI, stream).await;
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
            assert!(r.text.contains("echo: "), "{what}: {}", r.text);
            assert!(!r.text.contains("777777"), "{what}: {}", r.text);
            assert_eq!(usage(&r)["total_tokens"], total, "{what}");
            let rows = ledger(&h);
            assert_eq!(rows.len(), 1, "{what}: {rows:?}");
            assert_eq!(counts(&rows[0]), want, "{what}");
        }
    }
}

/// An Antigravity reply cut at its token limit before any text is delivered
/// as cut short, like every other target's, and not taken for an empty one.
#[tokio::test]
async fn an_antigravity_reply_cut_before_any_text_is_delivered_as_cut_short() {
    let h = usage_harness(&["cc-1"]).await;
    write(&h, "ag-1", "mock-mode", "silent");
    write(&h, "ag-1", "mock-stop-reason", "max_tokens");
    write(&h, "ag-1", "mock-usage", &antigravity_usage().to_string());
    let r = ask(&h, CHAT, GEMINI, false).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["choices"][0]["finish_reason"], "length");
    assert_eq!(prompts(&h, "ag-1"), 1);
    let rows = ledger(&h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].target.as_str(), rows[0].requests),
        ("acct:ag-1", 1)
    );
    assert_eq!(counts(&rows[0]), ANTIGRAVITY_COUNTS);
}

/// The ledger keeps what an Antigravity turn used; the planner sees that a
/// request was made, but neither its tokens nor its value, and learns no
/// window size from it. A Claude Code turn just like it does count.
#[tokio::test]
async fn the_planner_leaves_out_what_an_antigravity_turn_is_worth() {
    // Large enough to be a calibration reading of a window 10% used.
    let reported = json!({"inputTokens": 900_000, "outputTokens": 90_000,
        "cachedReadTokens": 9000, "thoughtTokens": 900});
    let want = [900_000, 90_000, 900, 9000, 0];
    let h = usage_harness(&["cc-1"]).await;
    let now = chrono::Utc::now();
    for (account, model, provider, scope) in [
        ("cc-1", OPUS, SubscriptionProvider::ClaudeCode, None),
        (
            "ag-1",
            GEMINI,
            SubscriptionProvider::Antigravity,
            Some("gemini"),
        ),
    ] {
        write(&h, account, "mock-usage", &reported.to_string());
        let r = ask(&h, CHAT, model, false).await;
        assert_eq!(r.status, StatusCode::OK, "{account}: {}", r.text);
        let mut q = AccountQuota::new(account, provider, chrono::Utc::now());
        for (kind, family, hours) in [
            (BucketKind::FiveHour, BucketKind::FamilyFiveHour, 5),
            (BucketKind::SevenDay, BucketKind::FamilySevenDay, 168),
        ] {
            let key = match scope {
                Some(s) => BucketKey::scoped(family, s),
                None => BucketKey::new(kind),
            };
            let resets = now + chrono::Duration::hours(hours - 2);
            q.upsert_bucket(QuotaBucket::new(key, 10.0, Some(resets)));
        }
        h.services.pool.quotas().upsert(q);
    }
    let row_of = |rows: Vec<UsageRollup>, account: &str| {
        let target = format!("acct:{account}");
        let mut rows = rows.into_iter().filter(|r| r.target == target);
        let row = rows.next().unwrap();
        assert!(rows.next().is_none(), "{account}: one row");
        row
    };
    let input = h.services.control.calibrated_input(None).unwrap();
    for (account, seen) in [("cc-1", want), ("ag-1", [0; 5])] {
        let recorded = row_of(ledger(&h), account);
        assert_eq!(counts(&recorded), want, "{account}");
        assert!(recorded.api_equiv_usd > 0.0, "{account}");
        let planned = row_of(input.usage.clone(), account);
        assert_eq!(planned.requests, 1, "{account}");
        assert_eq!(planned.model, recorded.model, "{account}");
        assert_eq!(counts(&planned), seen, "{account}");
        let value = if account == "ag-1" {
            0.0
        } else {
            recorded.api_equiv_usd
        };
        assert_eq!(planned.api_equiv_usd, value, "{account}");
    }

    // A scheduler pass saves the readings it took.
    let pass = h.services.scheduler.run_once(chrono::Utc::now()).await;
    pass.unwrap();
    let saved = |id: &str| {
        let db = &h.services.db;
        db.account_meta(id, META_CALIBRATION_SAMPLES).unwrap()
    };
    let claude = saved("cc-1").expect("the Claude Code readings");
    assert!(claude.contains("spent_usd"), "{claude}");
    assert_eq!(saved("ag-1"), None);
    let mut learned = h.services.control.calibration.samples();
    learned.retain(|s| s.kind == WindowKind::FiveHour);
    let accounts: Vec<&str> = learned.iter().map(|s| s.account_id.as_str()).collect();
    assert_eq!(accounts, ["cc-1"]);
}

/// What Muse counts is not known: it may count the cache inside the input
/// and reasoning beside the output, as here. Read the way the others count,
/// 8000 cached tokens would be told and priced twice.
#[tokio::test]
async fn counts_of_a_harness_whose_meaning_is_unknown_are_not_used() {
    let reported = json!({"inputTokens": 10000, "outputTokens": 200, "cachedReadTokens": 8000,
        "thoughtTokens": 1500, "totalTokens": 11700});
    assert_counted("mu-1", MUSE, reported.clone(), [0; 5]).await;

    // Nor do they tell a reply cut at its token limit from an empty one.
    let h = usage_harness(&["cc-1"]).await;
    write(&h, "mu-1", "mock-mode", "silent");
    write(&h, "mu-1", "mock-stop-reason", "max_tokens");
    write(&h, "mu-1", "mock-usage", &reported.to_string());
    let r = ask(&h, CHAT, MUSE, false).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.text);
    assert!(ledger(&h).is_empty(), "{:?}", ledger(&h));
}

/// Nothing is made up, and nothing a harness reports breaks a reply.
#[tokio::test]
async fn missing_or_unreadable_counts_are_zero_and_leave_the_reply_alone() {
    let h = usage_harness(&["cc-1"]).await;
    let content = |r: &Resp| r.body["choices"][0]["message"]["content"].clone();
    let plain = ask(&h, CHAT, OPUS, false).await;
    assert_eq!(plain.status, StatusCode::OK, "{}", plain.text);
    let mut before = ledger(&h);
    assert_eq!(counts(&before[0]), [0; 5], "no usage reported");
    for (reported, want) in [
        ("null", [0; 5]),
        ("{}", [0; 5]),
        ("[1, 2]", [0; 5]),
        ("\"many\"", [0; 5]),
        (
            r#"{"inputTokens": 0, "outputTokens": 0, "cachedReadTokens": 0,
                "cachedWriteTokens": 0, "thoughtTokens": 0}"#,
            [0; 5],
        ),
        (
            r#"{"inputTokens": -5, "outputTokens": "9", "cachedReadTokens": 1e300,
                "cachedWriteTokens": 18446744073709551615, "thoughtTokens": null}"#,
            [0; 5],
        ),
        (
            r#"{"inputTokens": 9223372036854775807, "outputTokens": 7,
                "cachedReadTokens": 99999999999999999999, "cachedWriteTokens": {}}"#,
            [0, 7, 0, 0, 0],
        ),
    ] {
        write(&h, "cc-1", "mock-usage", reported);
        for stream in [false, true] {
            let r = ask(&h, CHAT, OPUS, stream).await;
            assert_eq!(r.status, StatusCode::OK, "{reported}: {}", r.text);
            if stream {
                assert!(r.text.contains("echo: "), "{reported}: {}", r.text);
                assert!(r.text.ends_with("data: [DONE]\n\n"), "{reported}");
            } else {
                assert_eq!(content(&r), content(&plain), "{reported}");
            }
            assert_eq!(usage(&r)["prompt_tokens"], want[0], "{reported}");
            assert_eq!(usage(&r)["completion_tokens"], want[1], "{reported}");
        }
        // Two more requests, in the one row of this hour (or the next).
        let after = ledger(&h);
        let sum = |rows: &[UsageRollup]| {
            rows.iter().fold([0; 6], |mut s, r| {
                s[0] += r.requests;
                for (s, n) in s[1..].iter_mut().zip(counts(r)) {
                    *s += n;
                }
                s
            })
        };
        let (was, is) = (sum(&before), sum(&after));
        let grew: Vec<u64> = is.iter().zip(was).map(|(is, was)| is - was).collect();
        let twice: Vec<u64> = [1].into_iter().chain(want).map(|n| 2 * n).collect();
        assert_eq!(grew, twice, "{reported}");
        before = after;
    }
}

/// A turn without output is an empty completion, whatever tokens it used:
/// the caller gets the same error, and no ledger row is written.
#[tokio::test]
async fn usage_without_output_is_still_an_empty_completion() {
    let h = usage_harness(&["cc-1"]).await;
    write(&h, "cc-1", "mock-mode", "silent");
    let without = ask(&h, CHAT, OPUS, false).await;
    assert_eq!(without.status, StatusCode::BAD_GATEWAY, "{}", without.text);
    let reported = json!({"inputTokens": 11, "outputTokens": 22}).to_string();
    write(&h, "cc-1", "mock-usage", &reported);
    let with = ask(&h, CHAT, OPUS, false).await;
    assert_eq!(with.status, StatusCode::BAD_GATEWAY, "{}", with.text);
    assert_eq!(with.headers["x-should-retry"], "false");
    assert!(ledger(&h).is_empty(), "{:?}", ledger(&h));
    let now = h.services.pool.now();
    assert!(h.services.pool.locks().get("acct:cc-1", now).is_none());

    // The one exception every target has: a reply cut at its token limit
    // after spending output tokens is a truncation the caller must see.
    write(&h, "cc-1", "mock-stop-reason", "max_tokens");
    let cut = ask(&h, CHAT, OPUS, false).await;
    assert_eq!(cut.status, StatusCode::OK, "{}", cut.text);
    assert_eq!(cut.body["choices"][0]["finish_reason"], "length");
    assert_eq!(counts(&ledger(&h)[0]), [11, 22, 0, 0, 0]);
}

/// An attempt that failed over counts no request and no tokens, even when
/// its harness reported some with the turn that failed.
#[tokio::test]
async fn an_attempt_that_failed_over_counts_nothing() {
    // A limit before any output, on a turn that then ends and reports its
    // tokens, and one after some of a reply that was still being collected,
    // on a turn that ends in an error and so reports none.
    for mode in ["quota_error_update", "quota_after_output"] {
        let h = usage_harness(&["cc-1", "cc-2"]).await;
        write(&h, "cc-1", "mock-mode", mode);
        write(&h, "cc-1", "mock-usage", r#"{"outputTokens": 9000}"#);
        write(&h, "cc-2", "mock-usage", r#"{"outputTokens": 22}"#);
        let r = ask(&h, CHAT, OPUS, false).await;
        assert_eq!(r.status, StatusCode::OK, "{mode}: {}", r.text);
        assert_eq!((prompts(&h, "cc-1"), prompts(&h, "cc-2")), (1, 1), "{mode}");
        assert_eq!(usage(&r)["completion_tokens"], 22, "{mode}");
        let rows = ledger(&h);
        assert_eq!(rows.len(), 1, "{mode}: {rows:?}");
        assert_eq!(rows[0].target, "acct:cc-2", "{mode}");
        assert_eq!(rows[0].requests, 1, "{mode}");
        assert_eq!(counts(&rows[0]), [0, 22, 0, 0, 0], "{mode}");
    }
}

/// [`usage_harness`] with [`IMAGE`] served by `accounts` of `provider`, in
/// order.
async fn image_harness(provider: &str, accounts: &[&str]) -> Harness {
    let h = usage_harness(&["cc-1", "cc-2"]).await;
    let route = json!({"model": IMAGE, "image_generation": true, "tiers": [{
        "strategy": "strict_priority",
        "target": {"kind": "subscription_pool", "provider": provider, "accounts": accounts}}]});
    h.services
        .config
        .update(|c| {
            c.models.push(serde_json::from_value(route).unwrap());
            Ok(())
        })
        .unwrap();
    h
}

async fn draw(h: &Harness) -> Resp {
    let body = json!({"model": IMAGE, "prompt": "a red fox"});
    let req = json_req("POST", "/v1/images/generations", body, &[]);
    tokio::time::timeout(Duration::from_secs(30), send(&h.app, req))
        .await
        .expect("the harness must answer")
}

/// The one ledger row of an image request: its tokens are the harness's, its
/// price is per image alone.
fn assert_image_row(h: &Harness, target: &str, want: [u64; 5], images: u32, what: &str) {
    let rows = ledger(h);
    assert_eq!(rows.len(), 1, "{what}: {rows:?}");
    let row = &rows[0];
    assert_eq!((row.target.as_str(), row.requests), (target, 1), "{what}");
    assert_eq!(counts(row), want, "{what}");
    let pricing = reference_pricing(&h.services.config.current(), IMAGE);
    assert!(pricing.per_image > 0.0 && pricing.input_per_mtok > 0.0);
    let price = pricing.per_image * f64::from(images);
    assert!((row.api_equiv_usd - price).abs() < 1e-12, "{what}: {row:?}");
    assert_eq!(row.actual_api_usd, 0.0, "{what}");
}

/// An image, a policy refusal and a turn without an image each used the
/// plan, and their row says how much.
#[tokio::test]
async fn an_image_request_records_the_tokens_of_its_turn() {
    let reported = json!({"inputTokens": 11, "outputTokens": 220, "cachedReadTokens": 3300,
        "cachedWriteTokens": 440, "thoughtTokens": 150});
    for (mode, stop, status, images) in [
        ("tool_image", "end_turn", StatusCode::OK, 1),
        ("ok", "refusal", StatusCode::BAD_REQUEST, 0),
        ("ok", "end_turn", StatusCode::UNPROCESSABLE_ENTITY, 0),
    ] {
        let what = format!("{mode}, {stop}");
        let h = image_harness("codex", &["cx-1"]).await;
        write(&h, "cx-1", "mock-mode", mode);
        write(&h, "cx-1", "mock-stop-reason", stop);
        write(&h, "cx-1", "mock-usage", &reported.to_string());
        let r = draw(&h).await;
        assert_eq!(r.status, status, "{what}: {}", r.text);
        assert_image_row(&h, "acct:cx-1", [11, 220, 150, 3300, 440], images, &what);
    }
}

/// The harness builds the result of an image turn as it does any other's.
#[tokio::test]
async fn an_antigravity_image_request_records_the_tokens_of_its_turn() {
    let h = image_harness("antigravity", &["ag-1"]).await;
    write(&h, "ag-1", "mock-mode", "tool_image");
    write(&h, "ag-1", "mock-usage", &antigravity_usage().to_string());
    let r = draw(&h).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_image_row(&h, "acct:ag-1", ANTIGRAVITY_COUNTS, 1, "antigravity");
}

/// Nothing is made up: a harness that reports nothing, or whose counts have
/// no known meaning, records 0 tokens and the same price.
#[tokio::test]
async fn an_image_request_without_usable_counts_records_none() {
    for (provider, account, reported) in [
        ("codex", "cx-1", None),
        ("antigravity", "ag-1", None),
        ("muse", "mu-1", Some(r#"{"outputTokens": 200}"#)),
    ] {
        let h = image_harness(provider, &[account]).await;
        write(&h, account, "mock-mode", "tool_image");
        if let Some(reported) = reported {
            write(&h, account, "mock-usage", reported);
        }
        let r = draw(&h).await;
        assert_eq!(r.status, StatusCode::OK, "{provider}: {}", r.text);
        assert_image_row(&h, &format!("acct:{account}"), [0; 5], 1, provider);
    }
}

/// An image attempt that failed over leaves no row, whatever it reported.
#[tokio::test]
async fn an_image_attempt_that_failed_over_counts_nothing() {
    let h = image_harness("claude_code", &["cc-1", "cc-2"]).await;
    write(&h, "cc-1", "mock-mode", "quota_error_update");
    write(&h, "cc-1", "mock-usage", r#"{"outputTokens": 9000}"#);
    write(&h, "cc-2", "mock-mode", "tool_image");
    write(&h, "cc-2", "mock-usage", r#"{"outputTokens": 22}"#);
    let r = draw(&h).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!((prompts(&h, "cc-1"), prompts(&h, "cc-2")), (1, 1));
    assert_image_row(&h, "acct:cc-2", [0, 22, 0, 0, 0], 1, "failed over");
}
