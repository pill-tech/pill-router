mod common;

use common::{Client, Env, base_config, chunk_texts, env, env_with};
use pill_router_acp::ConnCtx;
use pill_router_acp::protocol::codes;
use pill_router_acp::{Message, PromptEvent, RequestId};
use pill_router_core::events::{ActivityEventKind, ActivitySeverity};
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{LockKind, RoutingPriority};
use pill_router_core::{CallerIdentity, CallerPolicy, RouterConfig, SubscriptionProvider};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn routes_through_pool_streams_updates_and_isolates_homes() {
    let e = env("strict_priority");
    e.store_credential("a1", SubscriptionProvider::ClaudeCode, "access-a1");
    let mut c = Client::new(e.router.clone());

    let init = c
        .call("initialize", json!({"protocolVersion": 1}))
        .await
        .unwrap();
    assert_eq!(init["protocolVersion"], 1);
    assert_eq!(init["agentInfo"]["name"], "pill-router");

    let (sid, meta) = c.new_session().await;
    assert!(sid.starts_with("pr-"));
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a1");
    assert_eq!(meta["_meta"]["pillRouter"]["model"], "claude-opus-5-5");

    let r = c.prompt(&sid, "hello").await.unwrap();
    assert_eq!(r["stopReason"], "end_turn");
    let msgs = c.drain();
    assert!(
        msgs.iter()
            .all(|m| m["params"]["sessionId"] == sid.as_str())
    );
    let texts = chunk_texts(&msgs);
    assert_eq!(texts[0], "echo: hello");
    let home_a1 = e.home(SubscriptionProvider::ClaudeCode, "a1");
    assert_eq!(texts[1], format!("home: {}", home_a1.display()));

    // The vault credential was materialized into the isolated home, owner-only.
    let cred_file = home_a1.join(".claude/.credentials.json");
    let v: Value = serde_json::from_slice(&std::fs::read(&cred_file).unwrap()).unwrap();
    assert_eq!(v["claudeAiOauth"]["accessToken"], "access-a1");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&cred_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&home_a1).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a1"));

    // Same harness, second prompt on the same session.
    let r = c.prompt(&sid, "again").await.unwrap();
    assert_eq!(r["stopReason"], "end_turn");
    assert_eq!(chunk_texts(&c.drain())[0], "echo: again");
    assert_eq!(e.harness.running().await, vec!["a1".to_string()]);
}

#[tokio::test]
async fn fails_over_on_quota_error_before_first_output() {
    let e = env("strict_priority");
    e.set_mode("a1", "quota");
    let mut c = Client::new(e.router.clone());
    let (sid, meta) = c.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a1");

    let r = c.prompt(&sid, "work").await.unwrap();
    assert_eq!(r["stopReason"], "end_turn");
    let texts = chunk_texts(&c.drain());
    let home_a2 = e.home(SubscriptionProvider::ClaudeCode, "a2");
    assert_eq!(
        texts,
        vec![
            "echo: work".to_string(),
            format!("home: {}", home_a2.display())
        ]
    );

    let lock = e
        .pool
        .locks()
        .get("acct:a1", e.pool.now())
        .expect("a1 locked");
    assert_eq!(lock.kind, LockKind::Hard);
    assert_eq!(lock.until.to_rfc3339(), "2030-01-01T00:00:00+00:00");
    let errs = e.db.recent_errors(10).unwrap();
    assert!(
        errs.iter()
            .any(|x| x.kind == "quota_exhausted" && x.target.as_deref() == Some("acct:a1"))
    );
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a2"));
    assert_eq!(
        e.harness.running().await,
        vec!["a1".to_string(), "a2".to_string()]
    );

    // New sessions skip the locked account up front.
    let (_, meta) = c.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a2");

    // Both the pause and the move are logged once, in plain words.
    let locks = activity(&e, ActivityEventKind::QuotaLock);
    assert_eq!(locks.len(), 1, "{locks:?}");
    assert_eq!(locks[0].account_id.as_deref(), Some("a1"));
    assert_eq!(locks[0].severity, ActivitySeverity::Warn);
    assert!(
        locks[0]
            .summary
            .ends_with("paused until Jan 1 2030 00:00 UTC"),
        "{}",
        locks[0].summary
    );
    assert_eq!(locks[0].detail.as_ref().unwrap()["why"], "limit");
    let switches = activity(&e, ActivityEventKind::AccountSwitch);
    assert_eq!(switches.len(), 1, "{switches:?}");
    assert_eq!(switches[0].account_id.as_deref(), Some("a2"));
    assert_eq!(
        switches[0].summary,
        format!(
            "Switched {} from a1 to a2",
            switches[0].model.as_deref().unwrap()
        )
    );
}

fn activity(
    e: &common::Env,
    kind: ActivityEventKind,
) -> Vec<pill_router_core::events::ActivityEvent> {
    e.db.query_activity_events(&pill_router_core::events::ActivityQuery {
        kind: Some(kind),
        ..Default::default()
    })
    .unwrap()
    .events
}

#[tokio::test]
async fn quota_error_for_a_scoped_model_pauses_only_that_family() {
    let e = env("strict_priority");
    let now = e.pool.now();
    let mut q = AccountQuota::new("a1", SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        60.0,
        Some(now + chrono::Duration::days(4)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "opus"),
        50.0,
        None,
    ));
    e.pool.quotas().upsert(q);
    e.set_mode("a1", "quota");
    let mut c = Client::new(e.router.clone());
    let (sid, meta) = c.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a1");
    let r = c.prompt(&sid, "work").await.unwrap();
    assert_eq!(r["stopReason"], "end_turn");
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a2"));

    // Only the scoped allowance is spent: the account itself stays unlocked.
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
    let q = e.pool.quotas().get("a1").unwrap();
    let opus = q
        .bucket(&BucketKey::scoped(BucketKind::ScopedWeekly, "opus"))
        .unwrap();
    assert_eq!(opus.used_pct, 100.0);
    assert_eq!(
        opus.resets_at.unwrap().to_rfc3339(),
        "2030-01-01T00:00:00+00:00"
    );
    assert_eq!(
        q.bucket(&BucketKey::new(BucketKind::SevenDay))
            .unwrap()
            .used_pct,
        60.0
    );
    let errs = e.db.recent_errors(10).unwrap();
    assert!(
        errs.iter()
            .any(|x| x.kind == "quota_exhausted" && x.target.as_deref() == Some("acct:a1"))
    );
}

#[tokio::test]
async fn sessions_hitting_one_limit_log_one_pause() {
    let e = env("strict_priority");
    let mut c = Client::new(e.router.clone());
    let (s1, m1) = c.new_session().await;
    let (s2, m2) = c.new_session().await;
    assert_eq!(m1["_meta"]["pillRouter"]["accountId"], "a1");
    assert_eq!(m2["_meta"]["pillRouter"]["accountId"], "a1");

    // Both sessions run into a1's limit; each fails over, one pause is logged.
    e.set_mode("a1", "quota");
    let prompt = |id: i64, sid: &str, text: &str| {
        Message::request(
            RequestId::Num(id),
            "session/prompt",
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]}),
        )
    };
    let (r1, r2) = tokio::join!(
        e.router.handle(prompt(900, &s1, "one"), Some(&c.tx)),
        e.router.handle(prompt(901, &s2, "two"), Some(&c.tx)),
    );
    for r in [r1, r2] {
        assert!(
            matches!(r, Some(Message::Response { result: Ok(_), .. })),
            "{r:?}"
        );
    }
    assert_eq!(e.router.sessions().len(), 2);
    assert!(
        e.router
            .sessions()
            .iter()
            .all(|s| s.account_id.as_deref() == Some("a2"))
    );
    let locks = activity(&e, ActivityEventKind::QuotaLock);
    assert_eq!(locks.len(), 1, "{locks:?}");
    assert_eq!(locks[0].detail.as_ref().unwrap()["why"], "limit");
}

/// Prompts sessions `s1` and `s2` at once and expects both turns to succeed.
async fn prompt_both_at_once(e: &common::Env, c: &Client, s1: &str, s2: &str) {
    let prompt = |id: i64, sid: &str, text: &str| {
        Message::request(
            RequestId::Num(id),
            "session/prompt",
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]}),
        )
    };
    let (r1, r2) = tokio::join!(
        e.router.handle(prompt(900, s1, "one"), Some(&c.tx)),
        e.router.handle(prompt(901, s2, "two"), Some(&c.tx)),
    );
    for r in [r1, r2] {
        assert!(
            matches!(r, Some(Message::Response { result: Ok(_), .. })),
            "{r:?}"
        );
    }
}

#[tokio::test]
async fn sessions_hitting_one_limit_with_no_readable_reset_log_one_pause() {
    // With no reset time the lock runs an hour from each hit, so the second
    // hit's end is moments later than the first: still the same pause.
    let e = env("strict_priority");
    let mut c = Client::new(e.router.clone());
    let (s1, _) = c.new_session().await;
    let (s2, _) = c.new_session().await;
    e.set_mode("a1", "quota");
    std::fs::write(
        e.home(SubscriptionProvider::ClaudeCode, "a1")
            .join("mock-quota-resets-at"),
        "not a date",
    )
    .unwrap();
    prompt_both_at_once(&e, &c, &s1, &s2).await;
    assert!(
        e.router
            .sessions()
            .iter()
            .all(|s| s.account_id.as_deref() == Some("a2"))
    );
    let now = e.pool.now();
    let lock = e.pool.locks().get("acct:a1", now).expect("a1 locked");
    assert_eq!(lock.kind, LockKind::Hard);
    let off = (lock.until - (now + chrono::Duration::hours(1)))
        .num_seconds()
        .abs();
    assert!(off < 120, "{}", lock.until);
    let locks = activity(&e, ActivityEventKind::QuotaLock);
    assert_eq!(locks.len(), 1, "{locks:?}");
    assert_eq!(locks[0].detail.as_ref().unwrap()["why"], "limit");
}

#[tokio::test]
async fn sessions_hitting_one_antigravity_banner_log_one_pause() {
    // The banner's reset is relative ("3 days, 59 minutes"), read against
    // each hit's own clock.
    let e = ag_env();
    let mut c = Client::new(e.router.clone());
    let (s1, m1) = c.new_session().await;
    let (s2, m2) = c.new_session().await;
    assert_eq!(m1["_meta"]["pillRouter"]["accountId"], "a1");
    assert_eq!(m2["_meta"]["pillRouter"]["accountId"], "a1");
    set_ag_mode(&e, "a1", "antigravity_quota_banner");
    prompt_both_at_once(&e, &c, &s1, &s2).await;
    assert!(
        e.router
            .sessions()
            .iter()
            .all(|s| s.account_id.as_deref() == Some("a2"))
    );
    assert_banner_lock(&e, "a1");
    let locks = activity(&e, ActivityEventKind::QuotaLock);
    assert_eq!(locks.len(), 1, "{locks:?}");
    assert_eq!(locks[0].detail.as_ref().unwrap()["why"], "limit");
}

#[tokio::test]
async fn sessions_hitting_one_model_group_limit_log_one_pause() {
    let e = env("strict_priority");
    let now = e.pool.now();
    let mut q = AccountQuota::new("a1", SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        60.0,
        Some(now + chrono::Duration::days(4)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "opus"),
        50.0,
        None,
    ));
    e.pool.quotas().upsert(q);
    let mut c = Client::new(e.router.clone());
    let (s1, _) = c.new_session().await;
    let (s2, _) = c.new_session().await;
    e.set_mode("a1", "quota");
    // One after the other: the second finds the family already paused until
    // the same reset, so only the first is news.
    c.prompt(&s1, "one").await.unwrap();
    c.prompt(&s2, "two").await.unwrap();
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
    let locks = activity(&e, ActivityEventKind::QuotaLock);
    assert_eq!(locks.len(), 1, "{locks:?}");
    assert_eq!(locks[0].detail.as_ref().unwrap()["why"], "model_group");
    // Both hits are still on the operator's error record.
    let errs = e.db.recent_errors(10).unwrap();
    assert_eq!(
        errs.iter()
            .filter(|x| x.kind == "quota_exhausted" && x.target.as_deref() == Some("acct:a1"))
            .count(),
        2
    );
    // One limit, one usage-study row: the second hit finds the family still
    // paused.
    assert_eq!(limit_rows(&e, "a1"), 1);
}

/// Seed Claude Code account `id` with a general weekly window that has room
/// and an `opus` scoped weekly bucket at `opus_pct`.
fn seed_opus_weekly(e: &common::Env, id: &str, opus_pct: f64) {
    let now = e.pool.now();
    let mut q = AccountQuota::new(id, SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        60.0,
        Some(now + chrono::Duration::days(4)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "opus"),
        opus_pct,
        None,
    ));
    e.pool.quotas().upsert(q);
}

#[tokio::test]
async fn a_model_group_limit_hit_again_after_its_weekly_allowance_healed_is_a_new_limit_row() {
    let e = env("strict_priority");
    seed_opus_weekly(&e, "a1", 50.0);
    let mut c = Client::new(e.router.clone());
    let (s1, m1) = c.new_session().await;
    let (s2, m2) = c.new_session().await;
    assert_eq!(m1["_meta"]["pillRouter"]["accountId"], "a1");
    assert_eq!(m2["_meta"]["pillRouter"]["accountId"], "a1");
    e.set_mode("a1", "quota");
    c.prompt(&s1, "one").await.unwrap();
    assert_eq!(limit_rows(&e, "a1"), 1);
    // A poll found room: the model's weekly allowance is no longer spent, so
    // the next hit is a new limit even though the first one is still open.
    seed_opus_weekly(&e, "a1", 40.0);
    c.prompt(&s2, "two").await.unwrap();
    assert_eq!(limit_rows(&e, "a1"), 2);
}

/// The usage ledger's `limit` rows for `id`.
fn limit_rows(e: &common::Env, id: &str) -> usize {
    let now = e.pool.now();
    e.db.ledger_entries(
        Some(id),
        now - chrono::Duration::hours(1),
        now + chrono::Duration::hours(1),
    )
    .unwrap()
    .iter()
    .filter(|r| r.entry.kind.as_str() == "limit")
    .count()
}

#[tokio::test]
async fn quota_error_with_a_nearly_full_general_window_locks_the_account() {
    let e = env("strict_priority");
    let now = e.pool.now();
    let mut q = AccountQuota::new("a1", SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        99.0,
        Some(now + chrono::Duration::hours(2)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::scoped(BucketKind::ScopedWeekly, "opus"),
        50.0,
        None,
    ));
    e.pool.quotas().upsert(q);
    e.set_mode("a1", "quota");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "work").await.unwrap();
    let lock = e
        .pool
        .locks()
        .get("acct:a1", e.pool.now())
        .expect("a1 locked");
    assert_eq!(lock.kind, LockKind::Hard);
}

#[tokio::test]
async fn usage_limit_text_from_the_assistant_is_forwarded_and_never_locks() {
    // Assistant prose that mentions a usage limit is not a quota signal.
    let e = env("strict_priority");
    e.set_mode("a1", "quota_text");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "x").await.unwrap();
    let texts = chunk_texts(&c.drain());
    assert_eq!(
        texts,
        vec!["You've hit your usage limit. Resets at 5pm.".to_string()]
    );
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a1"));
}

#[tokio::test]
async fn error_frame_before_output_fails_over_with_a_transient_lock() {
    let e = env("strict_priority");
    e.set_mode("a1", "quota_error_update");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "x").await.unwrap();
    let texts = chunk_texts(&c.drain());
    assert!(texts.iter().any(|t| t.ends_with("/a2")), "{texts:?}");
    let lock = e
        .pool
        .locks()
        .get("acct:a1", e.pool.now())
        .expect("a1 locked");
    assert_eq!(lock.kind, LockKind::Transient);
    // A single blip is not news; the move to a2 is.
    assert!(activity(&e, ActivityEventKind::QuotaLock).is_empty());
    assert_eq!(activity(&e, ActivityEventKind::AccountSwitch).len(), 1);
}

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;
const AG_MODEL: &str = "gemini-test";

/// Two Antigravity accounts (`a1`, `a2`) behind `gemini-test`, served by the
/// mock harness with valid (one hour) tokens.
fn ag_env() -> common::Env {
    let mut cfg = pill_router_core::RouterConfig::parse(&format!(
        r#"
        [[accounts]]
        id = "a1"
        provider = "antigravity"
        [[accounts]]
        id = "a2"
        provider = "antigravity"

        [[models]]
        model = "{AG_MODEL}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "antigravity", accounts = ["a1", "a2"] }}
        "#
    ))
    .unwrap();
    cfg.harness.binaries.insert(
        AG,
        pill_router_core::config::HarnessBinary {
            path: common::mock_bin(),
            args: vec![],
        },
    );
    let e = common::env_with(cfg);
    for id in ["a1", "a2"] {
        e.store_credential(id, AG, &format!("token-{id}"));
    }
    e
}

fn set_ag_mode(e: &common::Env, id: &str, mode: &str) {
    let home = e.home(AG, id);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("mock-mode"), mode).unwrap();
}

/// A hard lock on `id` lasting until the banner's "3 days, 59 minutes".
fn assert_banner_lock(e: &common::Env, id: &str) {
    let now = e.pool.now();
    let lock = e
        .pool
        .locks()
        .get(&format!("acct:{id}"), now)
        .unwrap_or_else(|| panic!("{id} locked"));
    assert_eq!(lock.kind, LockKind::Hard);
    let expected = now + chrono::Duration::days(3) + chrono::Duration::minutes(59);
    let off = (lock.until - expected).num_seconds().abs();
    assert!(off < 120, "lock until {} vs {expected}", lock.until);
}

#[tokio::test]
async fn antigravity_quota_banner_is_withheld_and_fails_over() {
    // Antigravity reports quota exhaustion as a plain assistant message chunk
    // followed by a normal `end_turn`.
    let e = ag_env();
    set_ag_mode(&e, "a1", "antigravity_quota_banner");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    let res = c.prompt(&sid, "hello").await.unwrap();
    assert_eq!(res["stopReason"], "end_turn");
    let texts = chunk_texts(&c.drain());
    assert!(
        texts.iter().all(|t| !t.contains("Usage Limit Reached")),
        "banner leaked: {texts:?}"
    );
    assert!(texts.iter().any(|t| t == "echo: hello"), "{texts:?}");
    assert!(texts.iter().any(|t| t.ends_with("/a2")), "{texts:?}");
    assert_banner_lock(&e, "a1");
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a2"));
    // Antigravity is never told it may send notices: its banners stay
    // assistant text, where they are recognized.
    for id in ["a1", "a2"] {
        let caps: Value = serde_json::from_str(
            &std::fs::read_to_string(e.home(AG, id).join("mock-client-capabilities")).unwrap(),
        )
        .unwrap();
        assert!(caps.get("session").is_none(), "{id}: {caps}");
        assert_eq!(caps["fs"]["readTextFile"], true, "{id}: {caps}");
    }
}

#[tokio::test]
async fn a_limit_hit_again_after_its_lock_healed_is_a_new_limit_row() {
    let e = ag_env();
    set_ag_mode(&e, "a1", "antigravity_quota_banner");
    let mut c = Client::new(e.router.clone());
    let (s1, _) = c.new_session().await;
    c.prompt(&s1, "one").await.unwrap();
    assert_banner_lock(&e, "a1");
    assert_eq!(limit_rows(&e, "a1"), 1);
    // A poll found room: the lock heals early, and the next banner is a new
    // limit even though the first one's reset still lies ahead.
    assert!(e.pool.clear_hard_lock("acct:a1", e.pool.now()));
    let (s2, meta) = c.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a1");
    c.prompt(&s2, "two").await.unwrap();
    assert_banner_lock(&e, "a1");
    assert_eq!(limit_rows(&e, "a1"), 2);
}

/// Seed `id` with polled, mostly unused Gemini and Claude/GPT windows.
fn seed_ag_quota(e: &common::Env, id: &str) {
    let mut q = AccountQuota::new(id, AG, e.pool.now());
    for fam in ["gemini", "claude_gpt"] {
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, fam),
            20.0,
            None,
        ));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, fam),
            10.0,
            None,
        ));
    }
    e.pool.quotas().upsert(q);
}

fn ag_bucket(e: &common::Env, id: &str, kind: BucketKind, fam: &str) -> QuotaBucket {
    e.pool
        .quotas()
        .get(id)
        .unwrap()
        .bucket(&BucketKey::scoped(kind, fam))
        .cloned()
        .unwrap()
}

#[tokio::test]
async fn antigravity_quota_banner_marks_the_five_hour_window_spent_right_away() {
    let e = ag_env();
    seed_ag_quota(&e, "a1");
    set_ag_mode(&e, "a1", "antigravity_quota_banner");
    std::fs::write(e.home(AG, "a1").join("mock-banner-reset"), "45 minutes").unwrap();
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "hello").await.unwrap();
    c.drain();

    let now = e.pool.now();
    let expected = now + chrono::Duration::minutes(45);
    let lock = e.pool.locks().get("acct:a1", now).expect("a1 locked");
    assert_eq!(lock.kind, LockKind::Hard);
    assert!((lock.until - expected).num_seconds().abs() < 120);

    let five = ag_bucket(&e, "a1", BucketKind::FamilyFiveHour, "gemini");
    assert_eq!(five.used_pct, 100.0);
    let reset = five.resets_at.expect("parsed reset");
    assert!((reset - expected).num_seconds().abs() < 120, "{reset}");
    assert!(five.exhausted_at(now));
    // Other windows are left to the poller.
    assert_eq!(
        ag_bucket(&e, "a1", BucketKind::FamilySevenDay, "gemini").used_pct,
        10.0
    );
    assert_eq!(
        ag_bucket(&e, "a1", BucketKind::FamilyFiveHour, "claude_gpt").used_pct,
        20.0
    );
    let q = e.pool.quotas().get("a1").unwrap();
    assert!(!q.eligibility(AG_MODEL, now).eligible);
}

#[tokio::test]
async fn antigravity_weekly_quota_banner_marks_the_weekly_window_spent() {
    let e = ag_env();
    seed_ag_quota(&e, "a1");
    set_ag_mode(&e, "a1", "antigravity_quota_banner");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "hello").await.unwrap();
    c.drain();
    assert_banner_lock(&e, "a1");

    let now = e.pool.now();
    let week = ag_bucket(&e, "a1", BucketKind::FamilySevenDay, "gemini");
    assert_eq!(week.used_pct, 100.0);
    let expected = now + chrono::Duration::days(3) + chrono::Duration::minutes(59);
    let reset = week.resets_at.expect("parsed reset");
    assert!((reset - expected).num_seconds().abs() < 120, "{reset}");
    assert_eq!(
        ag_bucket(&e, "a1", BucketKind::FamilyFiveHour, "gemini").used_pct,
        20.0
    );
}

#[tokio::test]
async fn other_harnesses_hard_limits_leave_the_quota_graph_alone() {
    let e = env("strict_priority");
    let reset = e.pool.now() + chrono::Duration::hours(2);
    let mut q = AccountQuota::new("a1", SubscriptionProvider::ClaudeCode, e.pool.now());
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        30.0,
        Some(reset),
    ));
    e.pool.quotas().upsert(q);
    e.set_mode("a1", "quota");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "work").await.unwrap();
    c.drain();
    let lock = e
        .pool
        .locks()
        .get("acct:a1", e.pool.now())
        .expect("a1 locked");
    assert_eq!(lock.kind, LockKind::Hard);
    let five = e
        .pool
        .quotas()
        .get("a1")
        .unwrap()
        .bucket(&BucketKey::new(BucketKind::FiveHour))
        .cloned()
        .unwrap();
    assert_eq!(five.used_pct, 30.0, "polled usage untouched");
    assert_eq!(five.resets_at, Some(reset));
}

#[tokio::test]
async fn past_reset_on_a_hard_limit_locks_for_the_default_hour() {
    let e = ag_env();
    seed_ag_quota(&e, "a1");
    set_ag_mode(&e, "a1", "quota");
    std::fs::write(
        e.home(AG, "a1").join("mock-quota-resets-at"),
        "2020-01-01T00:00:00Z",
    )
    .unwrap();
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "hello").await.unwrap();
    c.drain();

    let now = e.pool.now();
    let expected = now + chrono::Duration::hours(1);
    let lock = e.pool.locks().get("acct:a1", now).expect("an active lock");
    assert_eq!(lock.kind, LockKind::Hard);
    assert!(
        (lock.until - expected).num_seconds().abs() < 120,
        "{}",
        lock.until
    );
    // The quota mark agrees with the lock.
    let five = ag_bucket(&e, "a1", BucketKind::FamilyFiveHour, "gemini");
    assert_eq!(five.used_pct, 100.0);
    let reset = five.resets_at.expect("fallback reset");
    assert!((reset - expected).num_seconds().abs() < 120, "{reset}");
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a2"));
}

#[tokio::test]
async fn antigravity_quota_banner_is_withheld_from_the_http_bridge() {
    let e = ag_env();
    set_ag_mode(&e, "a1", "antigravity_quota_banner");
    let mut rx = e
        .router
        .run_prompt(AG_MODEL, None, vec![json!({"type": "text", "text": "hi"})])
        .await
        .unwrap();
    let mut texts = Vec::new();
    let mut done = None;
    while let Some(ev) = rx.recv().await {
        match ev {
            PromptEvent::Update(u) => {
                if let Some(t) = u.pointer("/content/text").and_then(Value::as_str) {
                    texts.push(t.to_string());
                }
            }
            PromptEvent::Done { account_id, .. } => done = Some(account_id),
            PromptEvent::Error { message, .. } => panic!("unexpected error: {message}"),
            PromptEvent::CallerStalled => panic!("the caller read everything"),
        }
    }
    assert_eq!(done.as_deref(), Some("a2"));
    assert!(
        texts.iter().all(|t| !t.contains("Usage Limit Reached")),
        "{texts:?}"
    );
    assert!(texts.iter().any(|t| t == "echo: hi"), "{texts:?}");
    assert_banner_lock(&e, "a1");
}

#[tokio::test]
async fn quota_banner_text_from_other_harnesses_is_forwarded_and_never_locks() {
    // Only Antigravity's harness sends the banner; the same words from a
    // Claude Code account are assistant output.
    let e = env("strict_priority");
    e.set_mode("a1", "antigravity_quota_banner");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    let res = c.prompt(&sid, "hello").await.unwrap();
    assert_eq!(res["stopReason"], "end_turn");
    let texts = chunk_texts(&c.drain());
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].starts_with("Usage Limit Reached"), "{texts:?}");
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
    assert!(e.pool.locks().get("acct:a2", e.pool.now()).is_none());
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a1"));
    // The next turn stays on a1.
    e.set_mode("a1", "ok");
    c.prompt(&sid, "again").await.unwrap();
    assert!(
        chunk_texts(&c.drain())
            .iter()
            .any(|t| t.ends_with("/claude_code/a1")),
    );
}

#[tokio::test]
async fn quota_banner_split_across_chunks_is_not_detected() {
    // Antigravity sends the banner as one chunk; a title-only chunk is output.
    let e = ag_env();
    set_ag_mode(&e, "a1", "antigravity_quota_banner_split");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "hello").await.unwrap();
    let texts = chunk_texts(&c.drain());
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert_eq!(texts[0], "Usage Limit Reached");
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a1"));
}

#[tokio::test]
async fn antigravity_quota_banner_after_output_locks_the_account_for_the_next_turn() {
    let e = ag_env();
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "first question").await.unwrap();
    assert_eq!(chunk_texts(&c.drain())[0], "echo: first question");

    // The answer is already streaming when the harness reports its quota.
    set_ag_mode(&e, "a1", "antigravity_quota_banner_after_output");
    let res = c.prompt(&sid, "second question").await.unwrap();
    assert_eq!(res["stopReason"], "end_turn");
    let texts = chunk_texts(&c.drain());
    assert_eq!(texts[0], "partial answer");
    assert!(texts[1].starts_with("Usage Limit Reached"), "{texts:?}");
    // Hard-locked until the parsed reset, and not undone by the turn's success.
    assert_banner_lock(&e, "a1");

    // The next turn fails over to a2 and replays history without the banner.
    c.prompt(&sid, "third question").await.unwrap();
    let texts = chunk_texts(&c.drain());
    let echo = &texts[0];
    assert!(echo.contains("User: first question"), "{echo}");
    assert!(echo.contains("Assistant: echo: first question"), "{echo}");
    assert!(echo.contains("User: second question"), "{echo}");
    assert!(echo.contains("Assistant: partial answer"), "{echo}");
    assert!(!echo.contains("Usage Limit Reached"), "{echo}");
    assert!(!echo.contains("current quota"), "{echo}");
    assert!(echo.ends_with("third question"), "{echo}");
    assert!(texts[1].ends_with("/a2"), "{texts:?}");
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a2"));
    assert_banner_lock(&e, "a1");
}

/// The fake sign-in token inside the mock harness's verification banner.
const MOCK_PLT: &str = "MOCKPLTSECRET";

/// `id` is flagged `validation_required` in the pool and the DB with the
/// fixed reason, and no stored error or lock reason holds the sign-in link.
fn assert_validation_flagged(e: &common::Env, id: &str) {
    let q = e.pool.quotas().get(id).expect("quota row");
    assert!(q.validation_required, "{q:?}");
    let row = e.db.get_account(id).unwrap().expect("account row");
    assert_eq!(row.status, "validation_required");
    assert_eq!(
        row.last_error.as_deref(),
        Some("Google account verification required")
    );
    assert_no_plt_leak(e);
}

fn assert_no_plt_leak(e: &common::Env) {
    for r in e.db.list_accounts().unwrap() {
        let le = r.last_error.unwrap_or_default();
        assert!(!le.contains(MOCK_PLT) && !le.contains("plt="), "{le}");
    }
    for err in e.db.recent_errors(100).unwrap() {
        assert!(
            !err.message.contains(MOCK_PLT) && !err.message.contains("accounts.google.com"),
            "{err:?}"
        );
    }
    for id in ["a1", "a2"] {
        if let Some(l) = e.pool.locks().get(&format!("acct:{id}"), e.pool.now()) {
            assert!(!l.reason.contains(MOCK_PLT), "{l:?}");
        }
    }
    for ev in
        e.db.query_activity_events(&pill_router_core::events::ActivityQuery::default())
            .unwrap()
            .events
    {
        let text = serde_json::to_string(&ev).unwrap();
        assert!(!text.contains(MOCK_PLT), "{text}");
    }
}

#[tokio::test]
async fn antigravity_validation_banner_is_withheld_flags_and_fails_over() {
    // Google wants a1 verified: Antigravity says so as a plain assistant
    // chunk with a sign-in link, then ends the turn normally.
    let e = ag_env();
    set_ag_mode(&e, "a1", "antigravity_validation_banner");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    let res = c.prompt(&sid, "hello").await.unwrap();
    assert_eq!(res["stopReason"], "end_turn");
    let msgs = c.drain();
    let raw = serde_json::to_string(&msgs).unwrap();
    assert!(!raw.contains(MOCK_PLT), "sign-in link leaked: {raw}");
    assert!(!raw.contains("Verify your account"), "banner leaked: {raw}");
    let texts = chunk_texts(&msgs);
    assert!(texts.iter().any(|t| t == "echo: hello"), "{texts:?}");
    assert!(texts.iter().any(|t| t.ends_with("/a2")), "{texts:?}");
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a2"));
    assert_validation_flagged(&e, "a1");
    // Not a quota limit: no lock, no spent window, one sign-in alert.
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
    assert!(activity(&e, ActivityEventKind::QuotaLock).is_empty());
    assert_eq!(activity(&e, ActivityEventKind::SigninAlert).len(), 1);

    // The history replayed on a2 never holds the banner, and new sessions
    // skip a1 from the start.
    c.prompt(&sid, "again").await.unwrap();
    let echo = chunk_texts(&c.drain()).join("\n");
    assert!(!echo.contains(MOCK_PLT), "{echo}");
    let (sid2, meta) = c.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a2");
    c.prompt(&sid2, "x").await.unwrap();
    assert!(chunk_texts(&c.drain()).iter().any(|t| t.ends_with("/a2")));
    assert_no_plt_leak(&e);
}

#[tokio::test]
async fn antigravity_validation_banner_unbinds_affinity_on_the_http_bridge() {
    let e = ag_env();
    set_ag_mode(&e, "a1", "antigravity_validation_banner");
    let now = e.pool.now();
    e.pool.affinity().bind(AG_MODEL, "hint-1", "acct:a1", now);
    let mut rx = e
        .router
        .run_prompt(
            AG_MODEL,
            Some("hint-1"),
            vec![json!({"type": "text", "text": "hi"})],
        )
        .await
        .unwrap();
    let mut texts = Vec::new();
    let mut done = None;
    while let Some(ev) = rx.recv().await {
        match ev {
            PromptEvent::Update(u) => {
                if let Some(t) = u.pointer("/content/text").and_then(Value::as_str) {
                    texts.push(t.to_string());
                }
            }
            PromptEvent::Done { account_id, .. } => done = Some(account_id),
            PromptEvent::Error { message, .. } => panic!("unexpected error: {message}"),
            PromptEvent::CallerStalled => panic!("the caller read everything"),
        }
    }
    assert_eq!(done.as_deref(), Some("a2"));
    assert!(texts.iter().all(|t| !t.contains(MOCK_PLT)), "{texts:?}");
    assert!(texts.iter().any(|t| t == "echo: hi"), "{texts:?}");
    assert_validation_flagged(&e, "a1");
    // The hint moved with the turn to a2.
    let ttl = chrono::Duration::hours(1);
    let peek = |h: &str| e.pool.affinity().peek(AG_MODEL, h, e.pool.now(), ttl);
    assert_eq!(peek("hint-1").as_deref(), Some("acct:a2"));

    // A banner after output ends the turn on a1 itself, so nothing rebinds
    // the hint: only the unbind takes it off the flagged account.
    let e = ag_env();
    set_ag_mode(&e, "a1", "antigravity_validation_banner_after_output");
    let now = e.pool.now();
    e.pool.affinity().bind(AG_MODEL, "hint-2", "acct:a1", now);
    let rx = e
        .router
        .run_prompt(
            AG_MODEL,
            Some("hint-2"),
            vec![json!({"type": "text", "text": "hi"})],
        )
        .await
        .unwrap();
    // The turn ends cleanly (its account already let go of the session, as
    // after a quota banner past output).
    let done = drain_prompt(rx).await;
    assert!(done.is_ok(), "{done:?}");
    assert_validation_flagged(&e, "a1");
    assert_eq!(
        e.pool
            .affinity()
            .peek(AG_MODEL, "hint-2", e.pool.now(), ttl),
        None
    );
}

#[tokio::test]
async fn pinned_antigravity_validation_banner_is_a_clean_error() {
    // The proxy's `/v1` path pins the account: no failover here, a fixed
    // error without the sign-in link, and the account is flagged for the
    // planner's next pick.
    let e = ag_env();
    set_ag_mode(&e, "a1", "antigravity_validation_banner");
    let mut rx = e
        .router
        .run_prompt_on_account("a1", AG_MODEL, vec![json!({"type": "text", "text": "hi"})])
        .await
        .unwrap();
    let mut err = None;
    while let Some(ev) = rx.recv().await {
        match ev {
            PromptEvent::Update(u) => {
                let raw = u.to_string();
                assert!(!raw.contains(MOCK_PLT), "{raw}");
            }
            PromptEvent::Done { .. } | PromptEvent::CallerStalled => {
                panic!("pinned turn should fail")
            }
            PromptEvent::Error {
                message,
                quota,
                lock_kind,
                ..
            } => err = Some((message, quota, lock_kind)),
        }
    }
    let (message, quota, lock_kind) = err.expect("an error event");
    assert!(
        message.contains("Google account verification required"),
        "{message}"
    );
    assert!(!message.contains(MOCK_PLT), "{message}");
    assert!(!quota && lock_kind.is_none(), "not a quota limit");
    assert_validation_flagged(&e, "a1");
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
}

#[tokio::test]
async fn antigravity_validation_banner_after_output_moves_the_next_turn() {
    let e = ag_env();
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "first question").await.unwrap();
    assert_eq!(chunk_texts(&c.drain())[0], "echo: first question");

    // Output is already streaming when the verification banner arrives: the
    // turn ends as it is, without the banner.
    set_ag_mode(&e, "a1", "antigravity_validation_banner_after_output");
    let res = c.prompt(&sid, "second question").await.unwrap();
    assert_eq!(res["stopReason"], "end_turn");
    let msgs = c.drain();
    let raw = serde_json::to_string(&msgs).unwrap();
    assert!(!raw.contains(MOCK_PLT), "{raw}");
    assert_eq!(chunk_texts(&msgs), vec!["partial answer".to_string()]);
    assert_validation_flagged(&e, "a1");

    // The next turn fails over to a2 and replays history without the banner.
    c.prompt(&sid, "third question").await.unwrap();
    let texts = chunk_texts(&c.drain());
    let echo = &texts[0];
    assert!(echo.contains("Assistant: partial answer"), "{echo}");
    assert!(!echo.contains("Verify your account"), "{echo}");
    assert!(!echo.contains(MOCK_PLT), "{echo}");
    assert!(echo.ends_with("third question"), "{echo}");
    assert!(texts[1].ends_with("/a2"), "{texts:?}");
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a2"));
    assert_no_plt_leak(&e);
}

/// Drain a bridge prompt: `Ok(account)` when it finished, else its error.
async fn drain_prompt(mut rx: pill_router_acp::PromptEvents) -> Result<String, String> {
    let mut out = Err("no end".to_string());
    while let Some(ev) = rx.recv().await {
        match ev {
            PromptEvent::Update(_) => {}
            PromptEvent::Done { account_id, .. } => out = Ok(account_id),
            PromptEvent::Error { message, .. } => out = Err(message),
            PromptEvent::CallerStalled => out = Err("caller stalled".into()),
        }
    }
    out
}

#[tokio::test]
async fn sessions_bound_to_a_flagged_account_move_before_their_next_turn() {
    use pill_router_acp::validation::validation_latched_at;
    let e = ag_env();
    let mut c = Client::new(e.router.clone());
    let (s1, m1) = c.new_session().await;
    let (s2, m2) = c.new_session().await;
    for m in [&m1, &m2] {
        assert_eq!(m["_meta"]["pillRouter"]["accountId"], "a1");
    }
    c.prompt(&s2, "first").await.unwrap();
    c.drain();

    // S1 meets the banner: a1 is flagged and S1 moves to a2.
    set_ag_mode(&e, "a1", "antigravity_validation_banner");
    c.prompt(&s1, "hello").await.unwrap();
    c.drain();
    assert_validation_flagged(&e, "a1");

    // a1 would answer now, but S2 must not try it: its binding is dropped
    // before the turn, it moves to a2 with its history, and the latch stays.
    set_ag_mode(&e, "a1", "ok");
    c.prompt(&s2, "second").await.unwrap();
    let texts = chunk_texts(&c.drain());
    assert!(texts.iter().any(|t| t.ends_with("/a2")), "{texts:?}");
    assert!(
        texts.iter().any(|t| t.contains("User: first")),
        "history replayed: {texts:?}"
    );
    assert!(texts.iter().all(|t| !t.ends_with("/a1")), "{texts:?}");
    for s in e.router.sessions() {
        assert_eq!(s.account_id.as_deref(), Some("a2"), "{s:?}");
    }
    assert!(validation_latched_at(&e.db, "a1").unwrap().is_some());
    assert_validation_flagged(&e, "a1");
}

#[tokio::test]
async fn live_verification_latch_holds_until_the_account_serves_again() {
    use pill_router_acp::pollers::{PollResult, apply_poll_result};
    use pill_router_acp::validation::validation_latched_at;
    let e = ag_env();
    let a1 = e.config.current().account("a1").unwrap().clone();
    let hi = || vec![json!({"type": "text", "text": "hi"})];

    set_ag_mode(&e, "a1", "antigravity_validation_banner");
    let r = drain_prompt(
        e.router
            .run_prompt_on_account("a1", AG_MODEL, hi())
            .await
            .unwrap(),
    )
    .await;
    assert!(r.is_err(), "{r:?}");
    assert_validation_flagged(&e, "a1");
    assert!(validation_latched_at(&e.db, "a1").unwrap().is_some());

    // Google's quota poll cannot see the challenge: it never lifts the flag.
    for passive in [false, true] {
        let poll = PollResult {
            passive,
            ..Default::default()
        };
        assert_eq!(
            apply_poll_result(&e.pool, &e.db, &a1, &poll).unwrap(),
            "validation_required"
        );
        assert_validation_flagged(&e, "a1");
    }
    // Routed sessions keep skipping a1.
    let mut c = Client::new(e.router.clone());
    let (_, meta) = c.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a2");

    // The account was verified: a turn sent to it now succeeds and lifts it.
    set_ag_mode(&e, "a1", "ok");
    let r = drain_prompt(
        e.router
            .run_prompt_on_account("a1", AG_MODEL, hi())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r.as_deref(), Ok("a1"));
    assert!(validation_latched_at(&e.db, "a1").unwrap().is_none());
    assert!(!e.pool.quotas().get("a1").unwrap().validation_required);
    assert_eq!(e.db.get_account("a1").unwrap().unwrap().status, "active");
    assert_eq!(
        apply_poll_result(&e.pool, &e.db, &a1, &PollResult::default()).unwrap(),
        "active"
    );
    let (_, meta) = c.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a1");
}

#[tokio::test]
async fn validation_banner_text_from_other_harnesses_is_forwarded() {
    // Only Antigravity's harness sends the banner; the same words from a
    // Claude Code account are assistant output and flag nothing.
    let e = env("strict_priority");
    e.set_mode("a1", "antigravity_validation_banner");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "hello").await.unwrap();
    let texts = chunk_texts(&c.drain());
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].starts_with("Verify your account to continue."));
    assert!(
        e.pool
            .quotas()
            .get("a1")
            .is_none_or(|q| !q.validation_required)
    );
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a1"));
}

#[tokio::test]
async fn quota_error_after_first_output_is_surfaced_not_retried() {
    let e = env("strict_priority");
    e.set_mode("a1", "quota_after_output");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    let err = c.prompt(&sid, "x").await.unwrap_err();
    assert!(err.is_quota());
    assert_eq!(chunk_texts(&c.drain()), vec!["partial".to_string()]);
    // No replay on a2, but a1 is protected for future sessions.
    assert_eq!(e.harness.running().await, vec!["a1".to_string()]);
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_some());
}

#[tokio::test]
async fn session_new_quota_error_fails_over() {
    let e = env("strict_priority");
    e.set_mode("a1", "quota_new");
    let mut c = Client::new(e.router.clone());
    let (_, meta) = c.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a2");
}

#[tokio::test]
async fn all_accounts_exhausted_reports_quota_error() {
    let e = env("strict_priority");
    e.set_mode("a1", "quota");
    e.set_mode("a2", "quota");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    let err = c.prompt(&sid, "x").await.unwrap_err();
    assert_eq!(err.code, codes::QUOTA_EXHAUSTED);
    assert!(chunk_texts(&c.drain()).is_empty());
}

#[tokio::test]
async fn strategy_ordering_uses_quota_graph() {
    let e = env("most_remaining");
    let now = e.pool.now();
    for (id, used) in [("a1", 80.0), ("a2", 10.0)] {
        let mut q = AccountQuota::new(id, SubscriptionProvider::ClaudeCode, now);
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            used,
            None,
        ));
        e.pool.quotas().upsert(q);
    }
    let mut c = Client::new(e.router.clone());
    let (_, meta) = c.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a2");

    // An unknown model and a missing session are clean JSON-RPC errors.
    let err = c
        .call(
            "session/new",
            json!({"cwd": "/tmp", "mcpServers": [], "model": "nope"}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, codes::NO_CAPACITY);
    let err = c.prompt("pr-missing", "x").await.unwrap_err();
    assert_eq!(err.code, codes::SESSION_NOT_FOUND);
    let err = c.call("bogus/method", json!({})).await.unwrap_err();
    assert_eq!(err.code, codes::METHOD_NOT_FOUND);
}

#[tokio::test]
async fn agent_to_client_requests_round_trip() {
    let e = env("strict_priority");
    e.set_mode("a1", "permission");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    let router = e.router.clone();
    let tx = c.tx.clone();
    let sid2 = sid.clone();
    let prompt = tokio::spawn(async move {
        let msg = Message::request(
            RequestId::Num(99),
            "session/prompt",
            json!({"sessionId": sid2, "prompt": [{"type": "text", "text": "edit"}]}),
        );
        router.handle(msg, Some(&tx)).await
    });
    let req = tokio::time::timeout(Duration::from_secs(10), c.rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(req["method"], "session/request_permission");
    assert_eq!(req["params"]["sessionId"], sid.as_str());
    let id = req["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("pr-req-"));
    let answer = Message::response(
        RequestId::Str(id),
        Ok(json!({"outcome": {"outcome": "selected", "optionId": "allow"}})),
    );
    assert!(e.router.handle(answer, Some(&c.tx)).await.is_none());
    let resp = prompt.await.unwrap().unwrap();
    match resp {
        Message::Response { result, .. } => assert_eq!(result.unwrap()["stopReason"], "end_turn"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        chunk_texts(&c.drain()),
        vec!["permission: allow".to_string()]
    );
}

#[tokio::test]
async fn run_prompt_bridge_streams_and_fails_over() {
    let e = env("strict_priority");
    e.set_mode("a1", "quota");
    let mut rx = e
        .router
        .run_prompt(
            "claude-opus-5-5",
            Some("sess-hint"),
            vec![json!({"type": "text", "text": "bridge"})],
        )
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.push(ev);
    }
    let texts: Vec<String> = events
        .iter()
        .filter_map(|ev| match ev {
            PromptEvent::Update(u) => u
                .pointer("/content/text")
                .and_then(Value::as_str)
                .map(str::to_string),
            _ => None,
        })
        .collect();
    assert_eq!(texts[0], "echo: bridge");
    assert_eq!(
        events.last().unwrap(),
        &PromptEvent::Done {
            stop_reason: "end_turn".into(),
            account_id: "a2".into(),
            usage: None,
        }
    );
    // The ephemeral session is cleaned up; the hint is now bound to a2.
    assert!(e.router.sessions().is_empty());
    let key = pill_router_core::routing::SessionKey {
        value: "sess-hint".into(),
        source: pill_router_core::routing::SessionKeySource::AcpSessionId,
        field: "session_hint".into(),
    };
    let plan = e
        .pool
        .plan(&e.config.current(), "claude-opus-5-5", Some(&key))
        .unwrap();
    assert_eq!(plan.chain()[0], "acct:a2");
}

#[tokio::test]
async fn run_prompt_on_account_is_pinned_and_never_fails_over() {
    let e = env("strict_priority");
    e.set_mode("a1", "quota");

    let collect = |mut rx: pill_router_acp::PromptEvents| async move {
        let mut v = Vec::new();
        while let Some(ev) = rx.recv().await {
            v.push(ev);
        }
        v
    };

    // Quota before first output: reported to the caller, no failover, no lock.
    let rx = e
        .router
        .run_prompt_on_account(
            "a1",
            "claude-opus-5-5",
            vec![json!({"type": "text", "text": "x"})],
        )
        .await
        .unwrap();
    let events = collect(rx).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(matches!(&events[0], PromptEvent::Error { quota: true, .. }));
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
    assert_eq!(e.pool.active_sessions("acct:a1"), 0);
    assert_eq!(e.harness.running().await, vec!["a1".to_string()]);

    // A healthy pinned account streams updates then Done for exactly that account.
    let rx = e
        .router
        .run_prompt_on_account(
            "a2",
            "claude-opus-5-5",
            vec![json!({"type": "text", "text": "pinned"})],
        )
        .await
        .unwrap();
    let events = collect(rx).await;
    match &events[0] {
        PromptEvent::Update(u) => assert_eq!(u.pointer("/content/text").unwrap(), "echo: pinned"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        events.last().unwrap(),
        &PromptEvent::Done {
            stop_reason: "end_turn".into(),
            account_id: "a2".into(),
            usage: None,
        }
    );
    assert!(e.router.sessions().is_empty());
    assert!(
        e.router
            .run_prompt_on_account("nope", "claude-opus-5-5", vec![])
            .await
            .is_err()
    );
}

async fn collect(mut rx: pill_router_acp::PromptEvents) -> Vec<PromptEvent> {
    let mut v = Vec::new();
    while let Some(ev) = rx.recv().await {
        v.push(ev);
    }
    v
}

fn update_texts(events: &[PromptEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|ev| match ev {
            PromptEvent::Update(u) => u
                .pointer("/content/text")
                .and_then(Value::as_str)
                .map(str::to_string),
            _ => None,
        })
        .collect()
}

fn text(t: &str) -> Vec<Value> {
    vec![json!({"type": "text", "text": t})]
}

#[tokio::test]
async fn sessions_run_in_a_scratch_dir_outside_the_data_dir() {
    let e = env("strict_priority");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "__echo_cwd__").await.unwrap();
    let texts = chunk_texts(&c.drain());
    let cwd = texts
        .iter()
        .find_map(|t| t.strip_prefix("cwd="))
        .expect("cwd echoed")
        .to_string();
    // The client-supplied "/tmp" is ignored by default.
    assert_ne!(cwd, "/tmp");
    let p = std::path::PathBuf::from(&cwd);
    assert!(p.is_dir());
    assert!(!p.starts_with(e.data_dir().canonicalize().unwrap()));
    assert!(
        p.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("sess-")
    );
    assert!(e.router.close_session(&sid));
    assert!(!p.exists(), "scratch dir removed with the session");
}

#[tokio::test]
async fn client_cwd_is_validated_when_allowed() {
    let e = env("strict_priority");
    e.config
        .update(|c| {
            c.acp.allow_client_cwd = true;
            Ok(())
        })
        .unwrap();
    let mut c = Client::new(e.router.clone());
    let data = e.data_dir().display().to_string();
    for bad in [
        data.clone(),
        format!("{data}/homes"),
        "relative/dir".into(),
        "/".into(),
    ] {
        let err = c
            .call("session/new", json!({"cwd": bad, "mcpServers": []}))
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::INVALID_PARAMS, "{bad}");
    }
    let ok = tempfile::tempdir().unwrap();
    let r = c
        .call(
            "session/new",
            json!({"cwd": ok.path().display().to_string(), "mcpServers": []}),
        )
        .await
        .unwrap();
    let sid = r["sessionId"].as_str().unwrap().to_string();
    c.prompt(&sid, "__echo_cwd__").await.unwrap();
    let want = format!("cwd={}", ok.path().canonicalize().unwrap().display());
    assert!(chunk_texts(&c.drain()).contains(&want));
}

#[tokio::test]
async fn headless_prompts_auto_cancel_permission_and_forward_the_model() {
    let e = env("strict_priority");
    let events = collect(
        e.router
            .run_prompt_on_account("a1", "claude-opus-5-5", text("__permission__"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        update_texts(&events),
        vec!["permission:cancelled".to_string()]
    );
    assert!(matches!(events.last().unwrap(), PromptEvent::Done { .. }));
    assert_eq!(e.router.pending_agent_requests(), 0);

    let events = collect(
        e.router
            .run_prompt("claude-opus-5-5", None, text("__echo_model__"))
            .await
            .unwrap(),
    )
    .await;
    assert!(update_texts(&events).contains(&"model=claude-opus-5-5".to_string()));
    // Headless bridge prompts are metered by the proxy, not here.
    assert!(
        e.db.usage_since(chrono::Utc::now() - chrono::Duration::hours(1))
            .unwrap()
            .is_empty()
    );
}

/// A native client's row stays an estimate from the text, whatever the
/// harness reports. A headless turn hands the report to the proxy, which
/// records it: no row is written here.
#[tokio::test]
async fn reported_usage_goes_to_the_proxy_and_never_to_a_native_row() {
    let e = env("strict_priority");
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("mock-usage"),
        r#"{"inputTokens": 50001, "outputTokens": 60002, "cachedReadTokens": 70003}"#,
    )
    .unwrap();
    let ledger = || {
        e.db.usage_since(chrono::Utc::now() - chrono::Duration::hours(1))
            .unwrap()
    };
    let events = collect(
        e.router
            .run_prompt_on_account("a1", "claude-opus-5-5", text("hi"))
            .await
            .unwrap(),
    )
    .await;
    match events.last().unwrap() {
        PromptEvent::Done { usage: Some(u), .. } => assert_eq!(
            (u.input_tokens, u.output_tokens, u.cache_read_tokens),
            (50001, 60002, 70003)
        ),
        other => panic!("{other:?}"),
    }
    assert!(ledger().is_empty());

    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    let r = c.prompt(&sid, "hi").await.unwrap();
    // The native client still gets the harness's result as it is.
    assert_eq!(r["usage"]["outputTokens"], 60002);
    let shown: usize = chunk_texts(&c.drain())
        .iter()
        .map(|t| t.chars().count())
        .sum();
    let rows = ledger();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].requests, 1);
    assert_eq!(rows[0].input_tokens, 1);
    assert_eq!(rows[0].output_tokens, (shown as u64).div_ceil(4));
    assert_eq!(rows[0].cache_read_tokens, 0);
}

#[tokio::test]
async fn headless_prompt_times_out() {
    let e = env("strict_priority");
    e.set_mode("a1", "hang");
    e.config
        .update(|c| {
            c.acp.prompt_timeout_secs = 1;
            Ok(())
        })
        .unwrap();
    let started = std::time::Instant::now();
    let events = tokio::time::timeout(
        Duration::from_secs(20),
        collect(
            e.router
                .run_prompt_on_account("a1", "claude-opus-5-5", text("x"))
                .await
                .unwrap(),
        ),
    )
    .await
    .expect("bounded");
    assert!(started.elapsed() < Duration::from_secs(15));
    match events.last().unwrap() {
        PromptEvent::Error { quota, message, .. } => {
            assert!(!quota);
            assert!(message.contains("timed out"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert!(e.router.sessions().is_empty());
}

struct DenyAfter(std::sync::atomic::AtomicUsize, usize);

impl CallerPolicy for DenyAfter {
    fn admit_prompt(&self, _caller: &CallerIdentity, _model: &str) -> Result<(), String> {
        let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n >= self.1 {
            Err("rate limit exceeded for this API key".into())
        } else {
            Ok(())
        }
    }
}

fn caller(key: &str, models: &[&str]) -> ConnCtx {
    ConnCtx::connection(
        "ws",
        CallerIdentity {
            api_key_id: Some(key.into()),
            allowed_models: models.iter().map(|m| m.to_string()).collect(),
            private: false,
        },
    )
}

async fn call_as(
    e: &common::Env,
    ctx: &ConnCtx,
    tx: &pill_router_acp::ClientSink,
    method: &str,
    params: Value,
) -> Result<Value, pill_router_acp::RpcError> {
    let msg = Message::request(RequestId::Num(1), method, params);
    match e.router.handle_with(msg, Some(tx), ctx).await {
        Some(Message::Response { result, .. }) => result,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn caller_policy_model_allowlist_and_session_ownership() {
    let e = env("strict_priority");
    let (tx, mut rx) = e.router.client_channel();
    // Model allowlist on the key.
    let narrow = caller("k-narrow", &["other-model"]);
    let err = call_as(
        &e,
        &narrow,
        &tx,
        "session/new",
        json!({"cwd": "/tmp", "mcpServers": []}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, codes::FORBIDDEN);

    // Policy admits session/new and the first prompt, then rejects.
    e.router
        .set_caller_policy(Arc::new(DenyAfter(Default::default(), 2)));
    let k1 = caller("k1", &[]);
    let r = call_as(
        &e,
        &k1,
        &tx,
        "session/new",
        json!({"cwd": "/tmp", "mcpServers": []}),
    )
    .await
    .unwrap();
    let sid = r["sessionId"].as_str().unwrap().to_string();
    let prompt = json!({"sessionId": sid, "prompt": [{"type": "text", "text": "hi"}]});
    call_as(&e, &k1, &tx, "session/prompt", prompt.clone())
        .await
        .unwrap();
    let err = call_as(&e, &k1, &tx, "session/prompt", prompt.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code, codes::FORBIDDEN);
    assert!(err.message.contains("rate limit"));

    // Another key cannot see or drive the session.
    let k2 = caller("k2", &[]);
    let err = call_as(&e, &k2, &tx, "session/prompt", prompt)
        .await
        .unwrap_err();
    assert_eq!(err.code, codes::SESSION_NOT_FOUND);
    while rx.try_recv().is_some() {}

    // Interactive prompts are recorded in the usage ledger.
    let usage =
        e.db.usage_since(chrono::Utc::now() - chrono::Duration::hours(1))
            .unwrap();
    assert_eq!(usage.iter().map(|u| u.requests).sum::<u64>(), 1);
    assert_eq!(usage[0].target, "acct:a1");
    assert!(usage[0].input_tokens > 0 && usage[0].output_tokens > 0);
    // Valued at reference prices even without a priced API tier in the route.
    assert!(usage[0].api_equiv_usd > 0.0, "{:?}", usage[0]);
}

#[tokio::test]
async fn agent_requests_are_bound_to_their_connection_and_purged_on_close() {
    let e = env("strict_priority");
    e.set_mode("a1", "permission");
    let owner = caller("k1", &[]);
    let (tx, mut rx) = e.router.client_channel();
    let r = call_as(
        &e,
        &owner,
        &tx,
        "session/new",
        json!({"cwd": "/tmp", "mcpServers": []}),
    )
    .await
    .unwrap();
    let sid = r["sessionId"].as_str().unwrap().to_string();
    let router = e.router.clone();
    let (tx2, owner2) = (tx.clone(), owner.clone());
    let sid2 = sid.clone();
    let prompt = tokio::spawn(async move {
        let msg = Message::request(
            RequestId::Num(7),
            "session/prompt",
            json!({"sessionId": sid2, "prompt": [{"type": "text", "text": "edit"}]}),
        );
        router.handle_with(msg, Some(&tx2), &owner2).await
    });
    let req = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(req["method"], "session/request_permission");
    let id = RequestId::Str(req["id"].as_str().unwrap().to_string());
    let allow = || Ok(json!({"outcome": {"outcome": "selected", "optionId": "allow"}}));

    // Same key, different connection: ignored.
    let other_conn = caller("k1", &[]);
    e.router
        .handle_client_response_from(&other_conn, &id, allow());
    e.router.handle_client_response(&id, allow());
    assert_eq!(e.router.pending_agent_requests(), 1);

    // Closing the session answers the request (cancelled) so the harness is not stuck.
    assert!(e.router.close_session(&sid));
    assert_eq!(e.router.pending_agent_requests(), 0);
    let resp = tokio::time::timeout(Duration::from_secs(10), prompt)
        .await
        .unwrap()
        .unwrap();
    assert!(resp.is_some());
}

#[tokio::test]
async fn prune_idle_skips_connected_sessions() {
    let e = env("strict_priority");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(e.router.prune_idle(Duration::from_millis(1)), 0);
    assert!(e.router.has_session(&sid));
    // Once the client goes away the idle session is pruned.
    drop(c);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(e.router.prune_idle(Duration::from_millis(1)), 1);
    assert!(!e.router.has_session(&sid));
}

#[tokio::test]
async fn failover_between_turns_replays_the_conversation() {
    let e = env("strict_priority");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "first question").await.unwrap();
    assert_eq!(chunk_texts(&c.drain())[0], "echo: first question");

    // a1 runs out between turns: the next prompt moves to a2 with the history.
    e.set_mode("a1", "quota");
    c.prompt(&sid, "second question").await.unwrap();
    let texts = chunk_texts(&c.drain());
    let echo = &texts[0];
    assert!(echo.contains("User: first question"), "{echo}");
    assert!(echo.contains("Assistant: echo: first question"), "{echo}");
    assert!(echo.ends_with("second question"), "{echo}");
    assert!(texts[1].ends_with("/a2"));
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a2"));

    // The replay happens once: the following turn is plain.
    c.prompt(&sid, "third").await.unwrap();
    assert_eq!(chunk_texts(&c.drain())[0], "echo: third");
}

#[tokio::test]
async fn a_session_moves_off_an_account_rested_between_turns() {
    let e = env("strict_priority");
    let mut c = Client::new(e.router.clone());
    let (sid, meta) = c.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a1");
    c.prompt(&sid, "first question").await.unwrap();
    assert_eq!(chunk_texts(&c.drain())[0], "echo: first question");

    // Rested mid-conversation: the next turn moves to a2 with the history,
    // and a1 is neither locked nor charged with an error.
    e.pool.priorities().set("a1", RoutingPriority::Rest);
    c.prompt(&sid, "second question").await.unwrap();
    let texts = chunk_texts(&c.drain());
    assert!(texts[0].contains("User: first question"), "{}", texts[0]);
    assert!(texts[0].ends_with("second question"), "{}", texts[0]);
    assert!(texts[1].ends_with("/a2"), "{}", texts[1]);
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a2"));
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
    let switches = activity(&e, ActivityEventKind::AccountSwitch);
    assert_eq!(switches.len(), 1, "{switches:?}");
    assert_eq!(switches[0].account_id.as_deref(), Some("a2"));

    // Un-resting a1 does not pull the warm session back.
    e.pool.priorities().set("a1", RoutingPriority::Normal);
    c.prompt(&sid, "third").await.unwrap();
    let texts = chunk_texts(&c.drain());
    assert_eq!(texts[0], "echo: third");
    assert!(texts[1].ends_with("/a2"), "{}", texts[1]);
}

#[tokio::test]
async fn a_rebind_skips_an_account_rested_after_the_session_was_planned() {
    let mut cfg = pill_router_core::RouterConfig::parse(
        r#"
        [[accounts]]
        id = "a1"
        provider = "claude_code"
        [[accounts]]
        id = "a2"
        provider = "claude_code"
        [[accounts]]
        id = "a3"
        provider = "claude_code"

        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "claude_code", accounts = ["a1", "a2", "a3"] }
        "#,
    )
    .unwrap();
    cfg.harness.binaries.insert(
        SubscriptionProvider::ClaudeCode,
        pill_router_core::config::HarnessBinary {
            path: common::mock_bin(),
            args: vec![],
        },
    );
    let e = common::env_with(cfg);
    let mut c = Client::new(e.router.clone());
    let (sid, meta) = c.new_session().await;
    assert_eq!(meta["_meta"]["pillRouter"]["accountId"], "a1");

    // Planned as a1 → a2 → a3; a2 is rested afterwards. When a1 runs out,
    // the session skips a2 (its quota stays untouched) and lands on a3.
    e.pool.priorities().set("a2", RoutingPriority::Rest);
    e.set_mode("a1", "quota");
    let r = c.prompt(&sid, "work").await.unwrap();
    assert_eq!(r["stopReason"], "end_turn");
    let texts = chunk_texts(&c.drain());
    assert!(texts[1].ends_with("/a3"), "{}", texts[1]);
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a3"));
    let running = e.harness.running().await;
    assert!(!running.contains(&"a2".to_string()), "{running:?}");

    // With a3 rested too, nothing is left: the turn fails, a2 still unused.
    e.pool.priorities().set("a3", RoutingPriority::Rest);
    assert!(c.prompt(&sid, "more").await.is_err());
    let running = e.harness.running().await;
    assert!(!running.contains(&"a2".to_string()), "{running:?}");
}

fn set_harness_model(e: &common::Env, model: Option<&str>) {
    e.config
        .update(|c| {
            for m in &mut c.models {
                for t in &mut m.tiers {
                    if let pill_router_core::routing::TierTarget::SubscriptionPool {
                        harness_model,
                        ..
                    } = &mut t.target
                    {
                        *harness_model = model.map(str::to_string);
                    }
                }
            }
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn harness_model_is_selected_with_session_set_model() {
    let e = env("strict_priority");
    set_harness_model(&e, Some("sonnet-harness-1"));
    let events = collect(
        e.router
            .run_prompt_on_account("a1", "claude-opus-5-5", text("hi __echo_model__"))
            .await
            .unwrap(),
    )
    .await;
    let all = format!("{events:?}");
    assert!(all.contains("model=sonnet-harness-1"), "{all}");
}

fn model_config_options(current: &str) -> String {
    serde_json::json!([
        {"id": "mode", "name": "Mode", "category": "mode", "type": "select",
         "currentValue": "auto", "options": [{"value": "auto", "name": "Auto"}]},
        {"id": "model-choice", "name": "Model", "category": "model", "type": "select",
         "currentValue": current,
         "options": [{"value": "harness-default", "name": "Default"},
                     {"value": "sonnet-harness-1", "name": "Sonnet"}]}
    ])
    .to_string()
}

#[tokio::test]
async fn harness_model_is_selected_with_set_config_option_when_advertised() {
    let e = env("strict_priority");
    set_harness_model(&e, Some("sonnet-harness-1"));
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("mock-config-options"),
        model_config_options("harness-default"),
    )
    .unwrap();
    let events = collect(
        e.router
            .run_prompt_on_account("a1", "claude-opus-5-5", text("hi __echo_model__"))
            .await
            .unwrap(),
    )
    .await;
    let all = format!("{events:?}");
    assert!(all.contains("model=sonnet-harness-1"), "{all}");
    assert_eq!(
        std::fs::read_to_string(home.join("mock-set-config-option")).unwrap(),
        "model-choice=sonnet-harness-1\n"
    );
    let log = std::fs::read_to_string(home.join("mock-methods.log")).unwrap();
    assert!(log.contains("session/set_config_option"), "{log}");
    assert!(!log.contains("session/set_model"), "{log}");
}

#[tokio::test]
async fn advertised_current_model_is_not_reselected() {
    let e = env("strict_priority");
    set_harness_model(&e, Some("sonnet-harness-1"));
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("mock-config-options"),
        model_config_options("sonnet-harness-1"),
    )
    .unwrap();
    let events = collect(
        e.router
            .run_prompt_on_account("a1", "claude-opus-5-5", text("hi"))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        matches!(events.last().unwrap(), PromptEvent::Done { .. }),
        "{events:?}"
    );
    assert!(!home.join("mock-set-config-option").exists());
    let log = std::fs::read_to_string(home.join("mock-methods.log")).unwrap();
    assert!(!log.contains("session/set_model"), "{log}");
    assert!(!log.contains("session/set_config_option"), "{log}");
}

#[tokio::test]
async fn harness_without_config_options_still_gets_session_set_model() {
    let e = env("strict_priority");
    set_harness_model(&e, Some("sonnet-harness-1"));
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    collect(
        e.router
            .run_prompt_on_account("a1", "claude-opus-5-5", text("hi"))
            .await
            .unwrap(),
    )
    .await;
    let log = std::fs::read_to_string(home.join("mock-methods.log")).unwrap();
    assert!(log.contains("session/set_model"), "{log}");
    assert!(!log.contains("session/set_config_option"), "{log}");
}

#[tokio::test]
async fn rejected_config_option_model_fails_over_with_a_clear_error() {
    let e = env("strict_priority");
    set_harness_model(&e, Some("bad-model"));
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("mock-config-options"),
        model_config_options("harness-default"),
    )
    .unwrap();
    let err = e
        .router
        .run_prompt_on_account("a1", "claude-opus-5-5", text("hi"))
        .await
        .unwrap_err();
    // The client sees the model it asked for; the operator record keeps the
    // harness model.
    assert!(
        matches!(&err, pill_router_acp::AcpError::ModelUnsupported(m, _)
            if m.contains("claude-opus-5-5") && !m.contains("bad-model")),
        "{err:?}"
    );
    assert!(operator_errors_mention(&e, "bad-model"));
    // Not an advertised value: selected (and rejected) through set_model.
    let log = std::fs::read_to_string(home.join("mock-methods.log")).unwrap();
    assert!(log.contains("session/set_model"), "{log}");
    assert!(!log.contains("session/set_config_option"), "{log}");
}

#[tokio::test]
async fn unadvertised_model_alias_falls_back_to_session_set_model() {
    let e = env("strict_priority");
    set_harness_model(&e, Some("opus-alias"));
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("mock-config-options"),
        model_config_options("harness-default"),
    )
    .unwrap();
    let events = collect(
        e.router
            .run_prompt_on_account("a1", "claude-opus-5-5", text("hi __echo_model__"))
            .await
            .unwrap(),
    )
    .await;
    let all = format!("{events:?}");
    assert!(all.contains("model=opus-alias"), "{all}");
    let log = std::fs::read_to_string(home.join("mock-methods.log")).unwrap();
    assert!(log.contains("session/set_model"), "{log}");
    assert!(!log.contains("session/set_config_option"), "{log}");
}

#[tokio::test]
async fn refused_model_config_option_call_retries_with_session_set_model() {
    for code in [codes::INVALID_PARAMS, codes::METHOD_NOT_FOUND] {
        let e = env("strict_priority");
        set_harness_model(&e, Some("sonnet-harness-1"));
        let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("mock-config-options"),
            model_config_options("harness-default"),
        )
        .unwrap();
        std::fs::write(home.join("mock-set-config-option-error"), code.to_string()).unwrap();
        let events = collect(
            e.router
                .run_prompt_on_account("a1", "claude-opus-5-5", text("hi __echo_model__"))
                .await
                .unwrap(),
        )
        .await;
        let all = format!("{events:?}");
        assert!(all.contains("model=sonnet-harness-1"), "{code}: {all}");
        let log = std::fs::read_to_string(home.join("mock-methods.log")).unwrap();
        let opt = log.find("session/set_config_option").expect("option tried");
        let legacy = log.find("session/set_model").expect("set_model retried");
        assert!(opt < legacy, "{code}: {log}");
        assert_eq!(log.matches("session/set_model").count(), 1, "{log}");
    }
}

/// Whether any operator error record names `needle`.
fn operator_errors_mention(e: &common::Env, needle: &str) -> bool {
    e.db.recent_errors(50)
        .unwrap()
        .iter()
        .any(|x| x.message.contains(needle))
}

/// Model options the way claude-agent-acp advertises them: short aliases,
/// not the full model ids it also accepts.
fn alias_model_config_options() -> String {
    serde_json::json!([
        {"id": "model", "name": "Model", "category": "model", "type": "select",
         "currentValue": "default",
         "options": [{"value": "default"}, {"value": "haiku"},
                     {"value": "sonnet"}, {"value": "opus"}]}
    ])
    .to_string()
}

fn alias_harness(e: &common::Env, model: &str, set_model_error: &str) -> std::path::PathBuf {
    set_harness_model(e, Some(model));
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("mock-config-options"),
        alias_model_config_options(),
    )
    .unwrap();
    std::fs::write(home.join("mock-set-model-error"), set_model_error).unwrap();
    home
}

#[tokio::test]
async fn missing_set_model_retries_once_through_the_model_option() {
    let e = env("strict_priority");
    let home = alias_harness(&e, "claude-haiku-5-5", &codes::METHOD_NOT_FOUND.to_string());
    let events = collect(
        e.router
            .run_prompt_on_account("a1", "claude-opus-5-5", text("hi __echo_model__"))
            .await
            .unwrap(),
    )
    .await;
    let all = format!("{events:?}");
    assert!(all.contains("model=claude-haiku-5-5"), "{all}");
    assert_eq!(
        std::fs::read_to_string(home.join("mock-set-config-option")).unwrap(),
        "model=claude-haiku-5-5\n"
    );
    let log = std::fs::read_to_string(home.join("mock-methods.log")).unwrap();
    let legacy = log.find("session/set_model").expect("set_model tried");
    let opt = log
        .find("session/set_config_option")
        .expect("option retried");
    assert!(legacy < opt, "{log}");
    assert_eq!(log.matches("session/set_model").count(), 1, "{log}");
    assert_eq!(log.matches("session/set_config_option").count(), 1, "{log}");
}

#[tokio::test]
async fn failed_model_option_retry_names_set_config_option_and_fails_over() {
    for code in [codes::METHOD_NOT_FOUND, codes::INVALID_PARAMS] {
        let e = env("strict_priority");
        let home = alias_harness(&e, "claude-haiku-5-5", &codes::METHOD_NOT_FOUND.to_string());
        std::fs::write(home.join("mock-set-config-option-error"), code.to_string()).unwrap();
        let err = e
            .router
            .run_prompt_on_account("a1", "claude-opus-5-5", text("hi"))
            .await
            .unwrap_err();
        let pill_router_acp::AcpError::ModelUnsupported(msg, _) = &err else {
            panic!("{code}: {err:?}");
        };
        assert!(msg.contains("claude-opus-5-5"), "{code}: {msg}");
        assert!(!msg.contains("claude-haiku-5-5"), "{code}: {msg}");
        assert!(operator_errors_mention(&e, "claude-haiku-5-5"), "{code}");
        if code == codes::METHOD_NOT_FOUND {
            assert!(msg.contains("session/set_config_option"), "{msg}");
        }
        let log = std::fs::read_to_string(home.join("mock-methods.log")).unwrap();
        assert_eq!(log.matches("session/set_model").count(), 1, "{code}: {log}");
        assert_eq!(
            log.matches("session/set_config_option").count(),
            1,
            "{code}: {log}"
        );
    }
}

#[tokio::test]
async fn invalid_or_quota_set_model_errors_are_not_retried_by_option() {
    for forced in [codes::INVALID_PARAMS.to_string(), "quota".to_string()] {
        let e = env("strict_priority");
        let home = alias_harness(&e, "claude-haiku-5-5", &forced);
        let _ = e
            .router
            .run_prompt_on_account("a1", "claude-opus-5-5", text("hi"))
            .await;
        let log = std::fs::read_to_string(home.join("mock-methods.log")).unwrap();
        assert!(log.contains("session/set_model"), "{forced}: {log}");
        assert!(
            !log.contains("session/set_config_option"),
            "{forced}: {log}"
        );
        assert!(!home.join("mock-set-config-option").exists(), "{forced}");
    }
}

#[tokio::test]
async fn headless_mode_reads_config_options_returned_by_model_selection() {
    let e = env("strict_priority");
    set_harness_model(&e, Some("sonnet-harness-1"));
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    std::fs::create_dir_all(&home).unwrap();
    // session/new advertises no mode option; it appears once the model changes.
    std::fs::write(
        home.join("mock-config-options"),
        serde_json::json!([{"id": "model-choice", "category": "model", "type": "select",
            "currentValue": "harness-default", "options": [
                {"value": "harness-default"}, {"value": "sonnet-harness-1"}]}])
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join("mock-config-options-after-model"),
        serde_json::json!([
            {"id": "model-choice", "category": "model", "type": "select",
             "currentValue": "sonnet-harness-1", "options": [
                {"value": "harness-default"}, {"value": "sonnet-harness-1"}]},
            {"id": "approval", "category": "mode", "type": "select",
             "currentValue": "auto", "options": [
                {"value": "auto"}, {"value": "read-only"}]}])
        .to_string(),
    )
    .unwrap();
    let events = collect(
        e.router
            .run_prompt_on_account("a1", "claude-opus-5-5", text("hi"))
            .await
            .unwrap(),
    )
    .await;
    assert!(matches!(events.last().unwrap(), PromptEvent::Done { .. }));
    assert_eq!(
        std::fs::read_to_string(home.join("mock-set-config-option")).unwrap(),
        "model-choice=sonnet-harness-1\napproval=read-only\n"
    );
}

#[tokio::test]
async fn rejected_harness_model_locks_only_the_model_pair() {
    let e = env("strict_priority");
    set_harness_model(&e, Some("bad-model"));
    // Pinned (proxy) path: a typed model rejection the proxy fails over on;
    // the proxy owns the locks, so none is taken here.
    let err = e
        .router
        .run_prompt_on_account("a1", "claude-opus-5-5", text("hi"))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, pill_router_acp::AcpError::ModelUnsupported(m, _)
            if m.contains("claude-opus-5-5") && !m.contains("bad-model")),
        "{err:?}"
    );
    assert_eq!(err.to_rpc().code, codes::INVALID_PARAMS);
    assert!(operator_errors_mention(&e, "bad-model"));
    let now = e.pool.now();
    assert!(e.pool.locks().get("acct:a1:claude-opus-5-5", now).is_none());
    // Pooled path: every account rejects the model. Only the (account,
    // model) pairs are locked; no account is locked as a whole.
    let err = e
        .router
        .run_prompt("claude-opus-5-5", None, text("hi"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, pill_router_acp::AcpError::ModelUnsupported(..)),
        "{err:?}"
    );
    let now = e.pool.now();
    for a in ["a1", "a2"] {
        assert!(
            e.pool.locks().get(&format!("acct:{a}"), now).is_none(),
            "{a}"
        );
        let pair = e
            .pool
            .locks()
            .get(&format!("acct:{a}:claude-opus-5-5"), now)
            .unwrap_or_else(|| panic!("{a}: no pair lock"));
        assert_eq!(pair.kind, LockKind::Hard, "{a}");
        assert_eq!(
            pair.reason,
            pill_router_core::routing::HARNESS_MODEL_REJECTED
        );
        // A refusal that says nothing about the account: five minutes.
        assert_eq!(
            pair.until - pair.rejected_at,
            chrono::Duration::seconds(pill_router_core::routing::HARNESS_MODEL_REJECT_LOCK_SECS),
            "{a}"
        );
    }
    // A repeat is refused without opening a harness session.
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    let before = std::fs::read_to_string(home.join("mock-methods.log"))
        .unwrap_or_default()
        .matches("session/new")
        .count();
    assert!(
        e.router
            .run_prompt("claude-opus-5-5", None, text("hi"))
            .await
            .is_err()
    );
    let after = std::fs::read_to_string(home.join("mock-methods.log"))
        .unwrap_or_default()
        .matches("session/new")
        .count();
    assert_eq!(before, after);
}

/// Antigravity's "not available for the current authentication method"
/// is a learned exclusion: the (account, model) pair is locked for a day
/// (never the account), and the next request selects nothing on it.
#[tokio::test]
async fn auth_method_refusal_excludes_the_model_pair_for_a_day() {
    use pill_router_core::routing::{
        HARNESS_MODEL_EXCLUDED, HARNESS_MODEL_EXCLUDED_SECS, HarnessRejection,
    };
    let e = env("strict_priority");
    set_harness_model(&e, Some("noauth-model"));
    // Pinned (proxy) path: no lock here, but the error says how the proxy
    // locks the pair.
    let err = e
        .router
        .run_prompt_on_account("a1", "claude-opus-5-5", text("hi"))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, pill_router_acp::AcpError::ModelUnsupported(m, HarnessRejection::Excluded)
            if m.contains("claude-opus-5-5") && !m.contains("noauth-model")),
        "{err:?}"
    );
    assert!(
        e.pool
            .locks()
            .get("acct:a1:claude-opus-5-5", e.pool.now())
            .is_none()
    );
    // Pooled path: every account refuses it.
    let err = e
        .router
        .run_prompt("claude-opus-5-5", None, text("hi"))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            pill_router_acp::AcpError::ModelUnsupported(_, HarnessRejection::Excluded)
        ),
        "{err:?}"
    );
    let now = e.pool.now();
    for a in ["a1", "a2"] {
        assert!(
            e.pool.locks().get(&format!("acct:{a}"), now).is_none(),
            "{a}"
        );
        let pair = e
            .pool
            .locks()
            .get(&format!("acct:{a}:claude-opus-5-5"), now)
            .unwrap_or_else(|| panic!("{a}: no pair lock"));
        assert_eq!(pair.kind, LockKind::Hard, "{a}");
        assert_eq!(pair.reason, HARNESS_MODEL_EXCLUDED, "{a}");
        assert_eq!(
            pair.until - pair.rejected_at,
            chrono::Duration::seconds(HARNESS_MODEL_EXCLUDED_SECS),
            "{a}"
        );
    }
    // The next request is refused without selecting the model on any
    // account (no `session/set_model`, no `session/new`).
    let calls = |a: &str| {
        std::fs::read_to_string(
            e.home(SubscriptionProvider::ClaudeCode, a)
                .join("mock-methods.log"),
        )
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains("session/set_model") || l.contains("session/new"))
        .count()
    };
    let before = (calls("a1"), calls("a2"));
    // Every pair is excluded, so the plan itself has no candidate: the
    // same model error as the refusal (never a retryable "no capacity"),
    // as the proxy answers it with a 400.
    let err = e
        .router
        .run_prompt("claude-opus-5-5", None, text("hi"))
        .await
        .unwrap_err();
    assert!(
        matches!(
            &err,
            pill_router_acp::AcpError::ModelUnsupported(m, HarnessRejection::Excluded)
                if m.contains("claude-opus-5-5") && !m.contains("noauth-model")
        ),
        "{err:?}"
    );
    assert_eq!(err.to_rpc().code, codes::INVALID_PARAMS);
    assert_eq!((calls("a1"), calls("a2")), before);
}

#[tokio::test]
async fn missing_harness_binary_is_not_a_quota_error() {
    let e = env("strict_priority");
    e.config
        .update(|c| {
            c.harness.binaries.insert(
                SubscriptionProvider::ClaudeCode,
                pill_router_core::config::HarnessBinary {
                    path: "/nonexistent/harness-binary".into(),
                    args: vec![],
                },
            );
            Ok(())
        })
        .unwrap();
    let err = e
        .router
        .run_prompt_on_account("a1", "claude-opus-5-5", text("hi"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, pill_router_acp::AcpError::Unavailable(_)),
        "{err:?}"
    );
    let err = e
        .router
        .run_prompt("claude-opus-5-5", None, text("hi"))
        .await
        .unwrap_err();
    let pill_router_acp::AcpError::Unavailable(m) = &err else {
        panic!("{err:?}");
    };
    // The client sees a neutral reason; the operator keeps the full error.
    assert!(m.contains("harness failed to start"), "{m}");
    assert!(!m.contains("/nonexistent/harness-binary"), "{m}");
    assert!(
        !err.to_string().contains("/nonexistent/harness-binary"),
        "{err}"
    );
    assert!(operator_errors_mention(&e, "/nonexistent/harness-binary"));
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
}

#[tokio::test]
async fn quota_errors_carry_kind_and_exact_reset_time() {
    let e = env("strict_priority");
    e.set_mode("a1", "quota");
    let events = collect(
        e.router
            .run_prompt_on_account("a1", "claude-opus-5-5", text("x"))
            .await
            .unwrap(),
    )
    .await;
    let want: chrono::DateTime<chrono::Utc> = "2030-01-01T00:00:00Z".parse().unwrap();
    match events.last().unwrap() {
        PromptEvent::Error {
            quota,
            lock_kind,
            resets_at,
            ..
        } => {
            assert!(quota);
            assert_eq!(*lock_kind, Some(LockKind::Hard));
            assert_eq!(*resets_at, Some(want));
        }
        other => panic!("{other:?}"),
    }
    // Pooled path: both accounts exhausted, the lock keeps the provider reset time.
    e.set_mode("a2", "quota");
    let events = collect(
        e.router
            .run_prompt("claude-opus-5-5", None, text("x"))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        matches!(events.last(), Some(PromptEvent::Error { quota: true, .. })),
        "{events:?}"
    );
    for key in ["acct:a1", "acct:a2"] {
        let lock = e.pool.locks().get(key, e.pool.now()).unwrap();
        assert_eq!(lock.kind, LockKind::Hard);
        assert_eq!(lock.until, want, "{key}");
    }
}

#[cfg(unix)]
#[test]
fn symlinked_scratch_root_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let data = d.path().join("data");
    let real = d.path().join("real");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&real).unwrap();
    let link = d.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let err = pill_router_acp::ScratchDir::create(&link, &data).unwrap_err();
    assert!(err.to_string().contains("symlink"), "{err}");
    // A real per-user root works, is private and stays outside the data dir.
    let s = pill_router_acp::ScratchDir::create(&real, &data).unwrap();
    assert!(s.path().starts_with(real.canonicalize().unwrap()));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
        0o700
    );
    // Inside the data dir: refused.
    assert!(pill_router_acp::ScratchDir::create(&data.join("scratch"), &data).is_err());
}

#[test]
fn default_scratch_root_is_per_user_and_outside_the_data_dir() {
    let root = pill_router_core::config::AcpConfig::default().scratch_root();
    let name = root.file_name().unwrap().to_string_lossy().to_string();
    assert!(name.starts_with("pill-router-sessions"), "{name}");
    assert!(name != "pill-router-sessions" || std::env::var_os("XDG_RUNTIME_DIR").is_some());
}

/// One account `a1` of `provider`, serving `test-model` on the mock harness.
fn one_account(provider: SubscriptionProvider) -> Env {
    let name = provider.as_str();
    let mut cfg = RouterConfig::parse(&format!(
        r#"
        [[accounts]]
        id = "a1"
        provider = "{name}"
        [[models]]
        model = "test-model"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "{name}", accounts = ["a1"] }}
        "#
    ))
    .unwrap();
    cfg.harness.binaries.insert(
        provider,
        pill_router_core::config::HarnessBinary {
            path: common::mock_bin(),
            args: vec![],
        },
    );
    let e = env_with(cfg);
    e.store_credential("a1", provider, "token-a1");
    std::fs::create_dir_all(e.home(provider, "a1")).unwrap();
    e
}

/// The mode a `/v1` session and an account check each ask a harness of
/// `provider` for, when it offers `modes` (the first is current).
async fn headless_mode_requested(
    provider: SubscriptionProvider,
    modes: Option<&str>,
) -> Option<String> {
    use pill_router_acp::{ProbeModels, probe_account_with};
    let e = one_account(provider);
    let home = e.home(provider, "a1");
    if let Some(m) = modes {
        std::fs::write(home.join("mock-modes"), m).unwrap();
    }
    let asked = || {
        let mode = std::fs::read_to_string(home.join("mock-set-mode")).ok();
        let _ = std::fs::remove_file(home.join("mock-set-mode"));
        mode
    };
    let events = collect(
        e.router
            .run_prompt_on_account("a1", "test-model", text("hi"))
            .await
            .unwrap(),
    )
    .await;
    assert!(matches!(events.last().unwrap(), PromptEvent::Done { .. }));
    let request = asked();
    let acct = e.config.current().account("a1").cloned().unwrap();
    let model = ProbeModels::Exact("test-model".into());
    let r = probe_account_with(&e.harness, &acct, &model, Duration::from_secs(20)).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(asked(), request, "{provider:?} {modes:?}: an account check");
    request
}

#[tokio::test]
async fn headless_sessions_only_request_advertised_modes() {
    use SubscriptionProvider::{Antigravity, ClaudeCode, Codex, Muse};
    for (provider, modes, want) in [
        // Claude Code changes the model in planning mode.
        (
            ClaudeCode,
            Some(r#"["auto","default","acceptEdits","plan"]"#),
            Some("default"),
        ),
        (ClaudeCode, Some(r#"["auto","plan"]"#), Some("plan")),
        (Muse, Some(r#"["default","plan"]"#), Some("plan")),
        // No plan mode advertised.
        (
            Antigravity,
            Some(r#"["auto_edit","default","yolo"]"#),
            Some("default"),
        ),
        // Already in the wanted mode (the mock's first mode is current): no
        // request.
        (Antigravity, Some(r#"["default","auto_edit","yolo"]"#), None),
        (ClaudeCode, Some(r#"["default","auto","plan"]"#), None),
        // codex-acp style: read-only preferred over the asking default.
        (
            Codex,
            Some(r#"["auto","read-only","full-access"]"#),
            Some("read-only"),
        ),
        (Antigravity, Some(r#"["yolo"]"#), None),
        (ClaudeCode, None, None),
    ] {
        assert_eq!(
            headless_mode_requested(provider, modes).await.as_deref(),
            want,
            "{provider:?} {modes:?}"
        );
    }
}

#[tokio::test]
async fn headless_sessions_select_their_mode_through_config_options() {
    use SubscriptionProvider::{ClaudeCode, Codex};
    // Both harnesses offer legacy modes and a mode config option.
    for (provider, modes, want) in [
        (Codex, ["auto", "read-only", "full-access"], "read-only"),
        (ClaudeCode, ["auto", "plan", "default"], "default"),
    ] {
        let e = one_account(provider);
        let home = e.home(provider, "a1");
        std::fs::write(home.join("mock-modes"), json!(modes).to_string()).unwrap();
        std::fs::write(
            home.join("mock-config-options"),
            json!([{"id": "mode", "name": "Mode", "category": "mode", "type": "select",
                "currentValue": "auto",
                "options": modes.map(|m| json!({"value": m, "name": m}))}])
            .to_string(),
        )
        .unwrap();
        let events = collect(
            e.router
                .run_prompt_on_account("a1", "test-model", text("hi"))
                .await
                .unwrap(),
        )
        .await;
        assert!(matches!(events.last().unwrap(), PromptEvent::Done { .. }));
        assert_eq!(
            std::fs::read_to_string(home.join("mock-set-config-option")).unwrap(),
            format!("mode={want}\n")
        );
        assert!(!home.join("mock-set-mode").exists());
    }
}

#[tokio::test]
async fn antigravity_authenticates_with_oauth_personal_when_offered() {
    use pill_router_core::config::HarnessBinary;
    let mut cfg = common::base_config("strict_priority");
    cfg.accounts.push(
        pill_router_core::RouterConfig::parse(
            "[[accounts]]\nid = \"ag1\"\nprovider = \"antigravity\"\n",
        )
        .unwrap()
        .accounts
        .remove(0),
    );
    cfg.harness.binaries.insert(
        SubscriptionProvider::Antigravity,
        HarnessBinary {
            path: common::mock_bin(),
            args: vec![],
        },
    );
    cfg.signin.antigravity = Some(pill_router_core::config::SigninProviderConfig {
        client_id: Some("test-client".into()),
        client_secret: Some("test-client-secret".into()),
        ..Default::default()
    });
    let e = common::env_with(cfg);
    e.store_credential("ag1", SubscriptionProvider::Antigravity, "ag-token");
    let offered = r#"[{"id":"oauth-personal","name":"Google"}]"#;
    let ag_home = e.home(SubscriptionProvider::Antigravity, "ag1");
    std::fs::create_dir_all(&ag_home).unwrap();
    std::fs::write(ag_home.join("mock-auth-methods"), offered).unwrap();
    let acct = e.config.current().account("ag1").cloned().unwrap();
    let child = e.harness.child(&acct).await.unwrap();
    assert!(child.is_alive());
    assert_eq!(
        std::fs::read_to_string(ag_home.join("mock-authenticated")).unwrap(),
        "oauth-personal"
    );
    // The isolated home carries the settings and the authorized-user token.
    let settings =
        std::fs::read_to_string(ag_home.join(".gemini/antigravity-acp/settings.json")).unwrap();
    assert_eq!(settings, "{\"auth\":{\"type\":\"oauth-personal\"}}\n");
    let token: Value = serde_json::from_str(
        &std::fs::read_to_string(ag_home.join(".gemini/antigravity-acp/acp_token.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(token["type"], "authorized_user");
    assert_eq!(token["token"], "ag-token");
    assert_eq!(token["client_id"], "test-client");
    assert_eq!(token["client_secret"], "test-client-secret");
    assert!(ag_home.join("tmp").is_dir());

    // Other providers never authenticate, even when a method is offered.
    let cc_home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    std::fs::create_dir_all(&cc_home).unwrap();
    std::fs::write(cc_home.join("mock-auth-methods"), offered).unwrap();
    let acct = e.config.current().account("a1").cloned().unwrap();
    e.harness.child(&acct).await.unwrap();
    assert!(!cc_home.join("mock-authenticated").exists());
    let log = std::fs::read_to_string(cc_home.join("mock-methods.log")).unwrap();
    assert!(!log.contains("authenticate"));
}

/// Canonical route names an alias-only caller must never see.
const CANON_SUB: &str = "canonical-acp-sentinel";
const CANON_API: &str = "canonical-api-only-sentinel";

/// `public-acp-alias` resolves to a route whose only account is disabled
/// (`RouteError::NoCapacity`); `public-api-alias` to an API-only route (no
/// subscription candidates for ACP).
fn alias_no_capacity_env() -> common::Env {
    let cfg = pill_router_core::RouterConfig::parse(&format!(
        r#"
        [[accounts]]
        id = "a1"
        provider = "claude_code"
        enabled = false

        [[api_providers]]
        id = "api-x"
        dialect = "openai_chat"
        base_url = "http://127.0.0.1:9/v1"

        [[models]]
        model = "{CANON_SUB}"
        aliases = ["public-acp-alias"]
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code", accounts = ["a1"] }}

        [[models]]
        model = "{CANON_API}"
        aliases = ["public-api-alias"]
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["api-x"] }}
        "#
    ))
    .unwrap();
    common::env_with(cfg)
}

#[tokio::test]
async fn session_new_no_capacity_echoes_the_alias_never_the_canonical_name() {
    let e = alias_no_capacity_env();
    let (tx, _rx) = e.router.client_channel();
    let narrow = caller("k-alias", &["public-acp-alias", "public-api-alias"]);
    for alias in ["public-acp-alias", "public-api-alias"] {
        let err = call_as(
            &e,
            &narrow,
            &tx,
            "session/new",
            json!({"cwd": "/tmp", "mcpServers": [], "model": alias}),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, codes::NO_CAPACITY, "{alias}: {}", err.message);
        assert_eq!(
            err.message,
            format!("no subscription capacity for `{alias}`")
        );
        let full = serde_json::to_string(&err).unwrap();
        for canon in [CANON_SUB, CANON_API] {
            assert!(!full.contains(canon), "{alias} leaked `{canon}`: {full}");
        }
    }

    // Asked by its canonical name, the wording is unchanged.
    let open = caller("k-open", &[]);
    for canon in [CANON_SUB, CANON_API] {
        let err = call_as(
            &e,
            &open,
            &tx,
            "session/new",
            json!({"cwd": "/tmp", "mcpServers": [], "model": canon}),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, codes::NO_CAPACITY);
        assert_eq!(
            err.message,
            format!("no subscription capacity for `{canon}`")
        );
    }
    assert!(e.router.sessions().is_empty());
}

/// Canonical route name behind `public-acp-alias`; an alias-only key must
/// never see it, nor the internal account ids below.
const CANON_SECRET: &str = "canonical-acp-secret";
const ALIAS: &str = "public-acp-alias";
const INTERNAL_IDS: [&str; 2] = ["sub-internal-1", "sub-internal-2"];

/// Two Claude Code accounts behind `canonical-acp-secret` (alias
/// `public-acp-alias`), served by the mock harness.
fn alias_env() -> common::Env {
    let mut cfg = common::base_config("strict_priority");
    let [a, b] = INTERNAL_IDS;
    let parsed = pill_router_core::RouterConfig::parse(&format!(
        r#"
        [[accounts]]
        id = "{a}"
        provider = "claude_code"
        [[accounts]]
        id = "{b}"
        provider = "claude_code"

        [[models]]
        model = "{CANON_SECRET}"
        aliases = ["{ALIAS}"]
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "claude_code", accounts = ["{a}", "{b}"] }}
        "#
    ))
    .unwrap();
    cfg.accounts = parsed.accounts;
    cfg.models = parsed.models;
    common::env_with(cfg)
}

/// Fails unless `text` is free of the canonical name and internal account ids.
fn assert_no_internal_names(what: &str, text: &str) {
    assert!(
        !text.contains(CANON_SECRET),
        "{what} leaked the canonical model: {text}"
    );
    for id in INTERNAL_IDS {
        assert!(!text.contains(id), "{what} leaked account `{id}`: {text}");
    }
}

fn new_session_params(model: Option<&str>) -> Value {
    let mut p = json!({"cwd": "/tmp", "mcpServers": []});
    if let Some(m) = model {
        p["model"] = json!(m);
    }
    p
}

#[tokio::test]
async fn alias_only_key_opens_and_prompts_sessions_by_its_alias() {
    let e = alias_env();
    let (tx, mut rx) = e.router.client_channel();
    let narrow = caller("k-alias", &[ALIAS]);

    for model in [Some(ALIAS), None] {
        let r = call_as(&e, &narrow, &tx, "session/new", new_session_params(model))
            .await
            .unwrap_or_else(|err| panic!("{model:?}: {err:?}"));
        assert_eq!(r["_meta"]["pillRouter"]["model"], ALIAS, "{model:?}: {r}");
        assert!(r["_meta"]["pillRouter"].get("accountId").is_none(), "{r}");
        assert_no_internal_names("session/new", &r.to_string());
        let sid = r["sessionId"].as_str().unwrap().to_string();

        // The prompt is admitted by the alias the key was given, and the
        // harness still runs the canonical model.
        let p = call_as(
            &e,
            &narrow,
            &tx,
            "session/prompt",
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": "hi __echo_model__"}]}),
        )
        .await
        .unwrap_or_else(|err| panic!("{model:?}: {err:?}"));
        assert_eq!(p["stopReason"], "end_turn");
        let mut msgs = Vec::new();
        while let Some(m) = rx.try_recv() {
            msgs.push(m);
        }
        let texts = chunk_texts(&msgs);
        assert!(
            texts
                .iter()
                .any(|t| t.contains(&format!("model={CANON_SECRET}"))),
            "{texts:?}"
        );
    }

    // Operator views keep the canonical model.
    let sessions = e.router.sessions();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().all(|s| s.model == CANON_SECRET));

    // An unrestricted key still defaults to the canonical name.
    let open = caller("k-open", &[]);
    let r = call_as(&e, &open, &tx, "session/new", new_session_params(None))
        .await
        .unwrap();
    assert_eq!(r["_meta"]["pillRouter"]["model"], CANON_SECRET);
    // ...and still sees the account serving it.
    assert_eq!(r["_meta"]["pillRouter"]["accountId"], INTERNAL_IDS[0]);
}

/// Names that resolve to another route than the one listing them: the
/// API-only `api-canon` (alias `api-alias`) comes first, then `shadow-route`,
/// whose alias `api-canon` is shadowed by that canonical name, then
/// `canonical-acp-secret`, whose alias `api-alias` is shadowed by the earlier
/// alias (`public-acp-alias` is not).
fn shadowed_alias_env() -> common::Env {
    let e = alias_env();
    let extra = pill_router_core::RouterConfig::parse(&format!(
        r#"
        [[accounts]]
        id = "{a}"
        provider = "claude_code"

        [[api_providers]]
        id = "api-x"
        dialect = "openai_chat"
        base_url = "http://127.0.0.1:9/v1"

        [[models]]
        model = "api-canon"
        aliases = ["api-alias"]
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["api-x"] }}

        [[models]]
        model = "shadow-route"
        aliases = ["api-canon"]
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "claude_code", accounts = ["{a}"] }}
        "#,
        a = INTERNAL_IDS[0]
    ))
    .unwrap();
    e.config
        .update(|c| {
            c.api_providers = extra.api_providers.clone();
            c.models[0].aliases.insert(0, "api-alias".into());
            let mut models = extra.models.clone();
            models.append(&mut c.models);
            c.models = models;
            Ok(())
        })
        .unwrap();
    e
}

#[tokio::test]
async fn default_model_skips_aliases_shadowed_by_another_route() {
    let e = shadowed_alias_env();
    let cfg = e.config.current();
    for shadowed in ["api-canon", "api-alias"] {
        assert_eq!(cfg.route(shadowed).unwrap().model, "api-canon");
    }
    assert_eq!(cfg.route(ALIAS).unwrap().model, CANON_SECRET);
    let (tx, _rx) = e.router.client_channel();

    // The shadowed names lead to the API-only route: skipped, so the
    // default is the first allowed name that reaches its own route.
    let narrow = caller("k-alias", &["api-canon", "api-alias", ALIAS]);
    let r = call_as(&e, &narrow, &tx, "session/new", new_session_params(None))
        .await
        .unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(r["_meta"]["pillRouter"]["model"], ALIAS, "{r}");
    let sessions = e.router.sessions();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].model, CANON_SECRET);

    // Only shadowed names allowed: refused, naming no route.
    let shadowed = caller("k-shadowed", &["api-canon", "api-alias"]);
    let err = call_as(&e, &shadowed, &tx, "session/new", new_session_params(None))
        .await
        .unwrap_err();
    assert_eq!(err.code, codes::FORBIDDEN, "{err:?}");
    assert_eq!(
        err.message,
        "this API key may not use any available subscription model"
    );
    let full = serde_json::to_string(&err).unwrap();
    assert_no_internal_names("shadowed default", &full);
    assert!(!full.contains("shadow-route"), "{full}");
    assert_eq!(e.router.sessions().len(), 1);
}

/// A session on its only account whose harness died between turns has no
/// account left to bind: the error names the alias it was opened by.
#[tokio::test]
async fn rebind_with_no_account_left_names_the_alias_never_the_canonical_name() {
    let e = alias_env();
    let [a, b] = INTERNAL_IDS;
    e.config
        .update(|c| {
            c.accounts.retain(|x| x.id == a);
            for m in &mut c.models {
                for t in &mut m.tiers {
                    if let pill_router_core::routing::TierTarget::SubscriptionPool {
                        accounts,
                        ..
                    } = &mut t.target
                    {
                        accounts.retain(|x| x != b);
                    }
                }
            }
            Ok(())
        })
        .unwrap();
    let (tx, _rx) = e.router.client_channel();
    let narrow = caller("k-alias", &[ALIAS]);
    let r = call_as(
        &e,
        &narrow,
        &tx,
        "session/new",
        new_session_params(Some(ALIAS)),
    )
    .await
    .unwrap();
    let sid = r["sessionId"].as_str().unwrap().to_string();

    e.harness.stop(a).await;
    let err = call_as(
        &e,
        &narrow,
        &tx,
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "hi"}]}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, codes::NO_CAPACITY, "{err:?}");
    assert_eq!(
        err.message,
        format!("no subscription capacity for `{ALIAS}`")
    );
    assert_no_internal_names("rebind", &serde_json::to_string(&err).unwrap());
}

#[tokio::test]
async fn default_model_for_a_key_without_any_subscription_model_is_forbidden() {
    let e = alias_env();
    let (tx, _rx) = e.router.client_channel();
    let narrow = caller("k-other", &["some-other-model"]);
    let err = call_as(&e, &narrow, &tx, "session/new", new_session_params(None))
        .await
        .unwrap_err();
    assert_eq!(err.code, codes::FORBIDDEN);
    assert_eq!(
        err.message,
        "this API key may not use any available subscription model"
    );
    assert_no_internal_names("forbidden default", &serde_json::to_string(&err).unwrap());
    assert!(e.router.sessions().is_empty());

    // With no subscription route at all the configuration error is unchanged.
    e.config
        .update(|c| {
            c.models.clear();
            Ok(())
        })
        .unwrap();
    let err = call_as(&e, &narrow, &tx, "session/new", new_session_params(None))
        .await
        .unwrap_err();
    assert!(
        err.message
            .contains("no model route with a subscription tier"),
        "{err:?}"
    );
}

#[tokio::test]
async fn alias_session_quota_exhaustion_names_only_the_alias() {
    let e = alias_env();
    for id in INTERNAL_IDS {
        e.set_mode(id, "quota_new");
    }
    let (tx, _rx) = e.router.client_channel();
    let narrow = caller("k-alias", &[ALIAS]);
    let err = call_as(
        &e,
        &narrow,
        &tx,
        "session/new",
        new_session_params(Some(ALIAS)),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, codes::QUOTA_EXHAUSTED, "{err:?}");
    assert!(
        err.message
            .contains(&format!("every account for `{ALIAS}` is exhausted")),
        "{err:?}"
    );
    assert_no_internal_names("quota", &serde_json::to_string(&err).unwrap());
    // Operators still see the canonical model.
    let errs = e.db.recent_errors(20).unwrap();
    assert!(
        errs.iter()
            .any(|x| x.kind == "quota_exhausted" && x.model.as_deref() == Some(CANON_SECRET)),
        "{errs:?}"
    );
}

#[tokio::test]
async fn alias_session_rejected_harness_model_never_names_the_harness_model() {
    // An invalid-params rejection and a harness without any model selection.
    for (harness_model, forced) in [
        ("bad-harness-x", None),
        ("harness-x", Some(codes::METHOD_NOT_FOUND)),
    ] {
        let e = alias_env();
        set_harness_model(&e, Some(harness_model));
        if let Some(code) = forced {
            for id in INTERNAL_IDS {
                let home = e.home(SubscriptionProvider::ClaudeCode, id);
                std::fs::create_dir_all(&home).unwrap();
                std::fs::write(home.join("mock-set-model-error"), code.to_string()).unwrap();
            }
        }
        let (tx, _rx) = e.router.client_channel();
        let narrow = caller("k-alias", &[ALIAS]);
        let err = call_as(
            &e,
            &narrow,
            &tx,
            "session/new",
            new_session_params(Some(ALIAS)),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, codes::INVALID_PARAMS, "{harness_model}: {err:?}");
        let full = serde_json::to_string(&err).unwrap();
        assert!(
            err.message
                .contains(&format!("no harness could serve `{ALIAS}`")),
            "{full}"
        );
        assert!(err.message.contains(&format!("model `{ALIAS}`")), "{full}");
        assert!(
            !full.contains(harness_model),
            "{harness_model} leaked: {full}"
        );
        assert_no_internal_names(harness_model, &full);

        // The pinned bridge path gives the same client-safe error.
        let perr = e
            .router
            .run_prompt_on_account_for_client(INTERNAL_IDS[0], CANON_SECRET, ALIAS, text("hi"))
            .await
            .unwrap_err();
        let pmsg = perr.to_string();
        assert!(
            matches!(perr, pill_router_acp::AcpError::ModelUnsupported(..)),
            "{pmsg}"
        );
        assert!(pmsg.contains(ALIAS), "{pmsg}");
        assert!(!pmsg.contains(harness_model), "{pmsg}");
        assert_no_internal_names("pinned", &pmsg);

        // Operators keep the full detail, recorded under the canonical model.
        let errs = e.db.recent_errors(50).unwrap();
        assert!(
            errs.iter().any(|x| x.kind == "set_model"
                && x.message.contains(harness_model)
                && x.model.as_deref() == Some(CANON_SECRET)),
            "{errs:?}"
        );
        assert!(
            e.pool
                .locks()
                .get("acct:sub-internal-1", e.pool.now())
                .is_none()
        );
    }
}

#[tokio::test]
async fn pinned_client_prompt_errors_never_name_the_account_or_canonical_model() {
    let e = alias_env();
    // Unknown account.
    let err = e
        .router
        .run_prompt_on_account_for_client("sub-internal-missing", CANON_SECRET, ALIAS, text("hi"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, pill_router_acp::AcpError::AccountRemoved { .. }),
        "{err}"
    );
    // The error itself names the account, for the logs; a client reads this.
    let msg = err.to_rpc().message;
    assert!(!msg.contains("sub-internal-missing"), "{msg}");
    assert_no_internal_names("unknown account", &msg);

    // Disabled account.
    e.config
        .update(|c| {
            c.accounts[0].enabled = false;
            Ok(())
        })
        .unwrap();
    let err = e
        .router
        .run_prompt_on_account_for_client(INTERNAL_IDS[0], CANON_SECRET, ALIAS, text("hi"))
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, pill_router_acp::AcpError::NoCapacity(_)),
        "{msg}"
    );
    assert_eq!(msg, format!("no subscription capacity for `{ALIAS}`"));
    assert_no_internal_names("disabled account", &msg);

    // A healthy pinned prompt still runs the canonical model on the harness.
    let events = collect(
        e.router
            .run_prompt_on_account_for_client(
                INTERNAL_IDS[1],
                CANON_SECRET,
                ALIAS,
                text("hi __echo_model__"),
            )
            .await
            .unwrap(),
    )
    .await;
    assert!(
        update_texts(&events)
            .iter()
            .any(|t| t.contains(&format!("model={CANON_SECRET}"))),
        "{events:?}"
    );
}

fn discovered_on(account: &str, model: &str) -> pill_router_core::catalog::DiscoveredModel {
    pill_router_core::catalog::DiscoveredModel {
        source_kind: pill_router_core::catalog::DiscoveredSourceKind::Subscription,
        source_id: account.into(),
        origin: Default::default(),
        model_id: model.into(),
        display_name: None,
        image_generation: false,
        efforts: Vec::new(),
        default_effort: None,
        speeds: Vec::new(),
        default_speed: None,
        context_window: None,
        first_seen_at: chrono::Utc::now(),
        last_seen_at: chrono::Utc::now(),
    }
}

#[tokio::test]
async fn wildcard_model_selects_itself_in_the_harness() {
    let e = env("strict_priority");
    // No route names `claude-fable-9`: the built-in `claude-*` rule serves it
    // and the harness is told to use exactly that model.
    let events = collect(
        e.router
            .run_prompt_on_account("a1", "claude-fable-9", text("hi __echo_model__"))
            .await
            .unwrap(),
    )
    .await;
    let all = format!("{events:?}");
    assert!(all.contains("model=claude-fable-9"), "{all}");
}

#[tokio::test]
async fn rebind_of_a_wildcard_session_fails_once_its_route_stops_resolving() {
    for stop in ["negative", "wildcards_off", "catalog_off"] {
        let e = env("strict_priority");
        let mut c = Client::new(e.router.clone());
        let r = c
            .call(
                "session/new",
                json!({"cwd": "/tmp", "mcpServers": [], "model": "claude-wild-7"}),
            )
            .await
            .unwrap();
        let sid = r["sessionId"].as_str().unwrap().to_string();
        c.prompt(&sid, "hi __echo_model__").await.unwrap();
        let first = chunk_texts(&c.drain()).join(" ");
        assert!(first.contains("model=claude-wild-7"), "{stop}: {first}");

        if stop == "negative" {
            e.pool
                .catalog()
                .record_negative("claude-wild-7", e.pool.now(), 300);
        } else {
            e.config
                .update(|c| {
                    if stop == "wildcards_off" {
                        c.catalog.wildcard_enabled = false;
                    } else {
                        c.catalog.enabled = false;
                    }
                    Ok(())
                })
                .unwrap();
        }
        // The harness dies between turns: the next turn must rebind.
        let account = e.router.sessions()[0].account_id.clone().unwrap();
        e.harness.stop(&account).await;
        let err = c.prompt(&sid, "again __echo_model__").await.unwrap_err();
        assert_eq!(err.code, codes::NO_CAPACITY, "{stop}: {err:?}");
        assert!(
            err.message.contains("unknown model `claude-wild-7`"),
            "{stop}: {}",
            err.message
        );
        // Nothing ran on the harness's default model under this name.
        let texts = chunk_texts(&c.drain()).join(" ");
        assert!(!texts.contains("model="), "{stop}: {texts}");
    }
}

/// Take the explicit route of `model` away as a remove does: the route goes,
/// and the name is remembered as removed.
fn remove_model(c: &mut RouterConfig, model: &str) {
    c.models.retain(|m| m.model != model);
    c.catalog.removed_models.insert(model.into());
}

/// How many sessions the mock harnesses of `a1` and `a2` were asked for.
fn harness_sessions(e: &Env) -> usize {
    let opened = |a: &str| {
        let home = e.home(SubscriptionProvider::ClaudeCode, a);
        std::fs::read_to_string(home.join("mock-methods.log"))
            .unwrap_or_default()
            .matches("session/new")
            .count()
    };
    opened("a1") + opened("a2")
}

#[tokio::test]
async fn rebind_of_an_explicit_session_fails_once_its_model_is_removed() {
    const MODEL: &str = "claude-opus-5-5";
    for removed in [true, false] {
        let e = env("strict_priority");
        let mut c = Client::new(e.router.clone());
        let (sid, _) = c.new_session().await;
        assert_eq!(e.router.sessions()[0].model, MODEL);
        c.prompt(&sid, "hi").await.unwrap();
        c.drain();
        e.config
            .update(|c| {
                if removed {
                    remove_model(c, MODEL);
                } else {
                    // Gone for another reason: nothing serves it either.
                    c.models.clear();
                    c.catalog.enabled = false;
                }
                Ok(())
            })
            .unwrap();
        assert!(
            e.pool.resolve_route(&e.config.current(), MODEL).is_none(),
            "removed: {removed}"
        );
        // The harness dies between turns: the next turn must rebind.
        let account = e.router.sessions()[0].account_id.clone().unwrap();
        e.harness.stop(&account).await;
        assert_eq!(harness_sessions(&e), 1);
        let r = c.prompt(&sid, "again").await;
        let texts = chunk_texts(&c.drain()).join(" ");
        if removed {
            let err = r.unwrap_err();
            assert_eq!(err.code, codes::NO_CAPACITY, "{err:?}");
            let want = format!("unknown model `{MODEL}`");
            assert!(err.message.contains(&want), "{}", err.message);
            assert!(!texts.contains("echo:"), "{texts}");
            // Refused before any harness was asked.
            assert_eq!(harness_sessions(&e), 1);
        } else {
            // An explicit route may leave the model to the harness.
            r.unwrap();
            assert!(texts.contains("again"), "{texts}");
        }
    }
}

#[tokio::test]
async fn an_explicit_model_removed_while_its_session_waits_for_a_slot_is_never_run() {
    const MODEL: &str = "claude-opus-5-5";
    let mut cfg = base_config("strict_priority");
    cfg.accounts[1].enabled = false;
    cfg.acp.max_concurrent_sessions_per_account = 1;
    let e = env_with(cfg);
    let mut holder = Client::new(e.router.clone());
    let (_held, _) = holder.new_session().await;
    assert_eq!(e.router.sessions_in_use("a1"), 1);
    assert_eq!(harness_sessions(&e), 1);

    // Its route resolved when the bind began; then it waits for the slot.
    let mut waiter = Client::new(e.router.clone());
    let waiting = tokio::spawn(async move {
        waiter
            .call("session/new", json!({"cwd": "/tmp", "mcpServers": []}))
            .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());
    e.config
        .update(|c| {
            remove_model(c, MODEL);
            c.acp.max_concurrent_sessions_per_account = 2;
            Ok(())
        })
        .unwrap();
    let err = tokio::time::timeout(Duration::from_secs(20), waiting)
        .await
        .expect("the wait ends")
        .unwrap()
        .unwrap_err();
    assert_eq!(err.code, codes::NO_CAPACITY, "{err:?}");
    let want = format!("unknown model `{MODEL}`");
    assert!(err.message.contains(&want), "{}", err.message);
    // Refused by the check after the harness opened its session.
    assert_eq!(harness_sessions(&e), 2);
}

#[tokio::test]
async fn wildcard_name_every_harness_rejects_is_negative_cached_without_account_locks() {
    let mut cfg = common::base_config("strict_priority");
    cfg.catalog.wildcards = vec![pill_router_core::config::WildcardRoute {
        pattern: "bad-*".into(),
        image_generation: false,
        tiers: vec![pill_router_core::routing::RouteTier {
            name: None,
            strategy: pill_router_core::routing::RoutingStrategy::OptimalDefault,
            target: pill_router_core::routing::TierTarget::SubscriptionPool {
                provider: SubscriptionProvider::ClaudeCode,
                accounts: Vec::new(),
                harness_model: None,
            },
        }],
    }];
    let e = common::env_with(cfg);
    let mut c = Client::new(e.router.clone());
    let new = |m: &str| json!({"cwd": "/tmp", "mcpServers": [], "model": m});
    let err = c.call("session/new", new("bad-wild-1")).await.unwrap_err();
    assert_eq!(err.code, codes::INVALID_PARAMS, "{err:?}");
    assert!(err.message.contains("bad-wild-1"), "{}", err.message);
    let now = e.pool.now();
    assert!(e.pool.catalog().is_negative("bad-wild-1", now));
    for a in ["a1", "a2"] {
        assert!(
            e.pool.locks().get(&format!("acct:{a}"), now).is_none(),
            "{a}"
        );
    }
    // Every other model keeps flowing on the same accounts.
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "still here").await.unwrap();
    // The repeat answers at once, without opening a harness session.
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    let opened = || {
        std::fs::read_to_string(home.join("mock-methods.log"))
            .unwrap_or_default()
            .matches("session/new")
            .count()
    };
    let before = opened();
    let err = c.call("session/new", new("bad-wild-1")).await.unwrap_err();
    assert!(err.message.contains("unknown model"), "{}", err.message);
    assert_eq!(opened(), before);
}

#[tokio::test]
async fn default_model_includes_discovered_routes_and_honours_restricted_keys() {
    let mut cfg = common::base_config("strict_priority");
    cfg.models.clear();
    let e = common::env_with(cfg);
    // Nothing explicit and nothing discovered: no default.
    let mut c = Client::new(e.router.clone());
    let err = c
        .call("session/new", json!({"cwd": "/tmp", "mcpServers": []}))
        .await
        .unwrap_err();
    assert!(err.message.contains("subscription tier"), "{}", err.message);

    e.pool
        .catalog()
        .upsert_models([discovered_on("a1", "claude-found-1")]);
    let (_, _) = c.new_session().await;
    assert_eq!(e.router.sessions()[0].model, "claude-found-1");

    // A restricted key that may not use it is refused without naming it.
    let (tx, _rx) = e.router.client_channel();
    let new = json!({"cwd": "/tmp", "mcpServers": []});
    let err = call_as(
        &e,
        &caller("k-other", &["claude-other"]),
        &tx,
        "session/new",
        new.clone(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, codes::FORBIDDEN);
    assert!(!err.message.contains("claude-found-1"), "{}", err.message);
    // A key allowed only an unconfigured wildcard model gets no default
    // either: wildcards are never offered unasked.
    let err = call_as(
        &e,
        &caller("k-wild", &["claude-wild-2"]),
        &tx,
        "session/new",
        new.clone(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, codes::FORBIDDEN);
    call_as(
        &e,
        &caller("k-found", &["claude-found-1"]),
        &tx,
        "session/new",
        new,
    )
    .await
    .unwrap();
    assert!(
        e.router
            .sessions()
            .iter()
            .all(|s| s.model == "claude-found-1")
    );
}

// ------------------------------------------------- client model names in harness errors

/// The base config plus custom wildcard rules sending each of `patterns`
/// to the Claude Code accounts, the requested name as the harness model.
fn wildcard_env(patterns: &[&str]) -> common::Env {
    let mut cfg = common::base_config("strict_priority");
    cfg.catalog.wildcards = patterns
        .iter()
        .map(|p| pill_router_core::config::WildcardRoute {
            pattern: (*p).into(),
            image_generation: false,
            tiers: vec![pill_router_core::routing::RouteTier {
                name: None,
                strategy: pill_router_core::routing::RoutingStrategy::OptimalDefault,
                target: pill_router_core::routing::TierTarget::SubscriptionPool {
                    provider: SubscriptionProvider::ClaudeCode,
                    accounts: Vec::new(),
                    harness_model: None,
                },
            }],
        })
        .collect();
    common::env_with(cfg)
}

/// No account lock of any kind on `a1` or `a2`.
fn assert_no_account_locks(e: &common::Env, what: &str) {
    let now = e.pool.now();
    for a in ["a1", "a2"] {
        assert!(
            e.pool.locks().get(&format!("acct:{a}"), now).is_none(),
            "{what}: acct:{a} locked"
        );
    }
}

#[tokio::test]
async fn limit_words_in_a_rejected_wildcard_name_never_lock_the_account() {
    // The harness answers `invalid model: <name>`: the echoed name holds a
    // quota, per-minute or overload phrase, but it is still only a model
    // rejection.
    for model in ["bad-quota", "bad-tpm-1", "bad-overloaded", "bad-rate_limit"] {
        let e = wildcard_env(&["bad-*"]);
        let mut c = Client::new(e.router.clone());
        let new = |m: &str| json!({"cwd": "/tmp", "mcpServers": [], "model": m});
        let err = c.call("session/new", new(model)).await.unwrap_err();
        assert_eq!(err.code, codes::INVALID_PARAMS, "{model}: {err:?}");
        assert_no_account_locks(&e, model);
        let now = e.pool.now();
        for a in ["a1", "a2"] {
            let pair = e
                .pool
                .locks()
                .get(&format!("acct:{a}:{model}"), now)
                .unwrap_or_else(|| panic!("{model}: no pair lock on {a}"));
            assert_eq!(
                pair.reason,
                pill_router_core::routing::HARNESS_MODEL_REJECTED
            );
        }
        assert!(e.pool.catalog().is_negative(model, now), "{model}");
        // The configured model keeps flowing on the same accounts.
        let (sid, _) = c.new_session().await;
        c.prompt(&sid, "still here").await.unwrap();
        // The repeat is a negative-cache miss.
        let err = c.call("session/new", new(model)).await.unwrap_err();
        assert!(
            err.message.contains("unknown model"),
            "{model}: {}",
            err.message
        );
    }
}

#[tokio::test]
async fn limit_words_in_a_turn_error_naming_the_model_never_lock_the_account() {
    // The harness accepts the name, then fails the turn with ``model
    // `<name>` not found``.
    for model in ["ghost-quota-1", "ghost-tpm-1", "ghost-overloaded-1"] {
        let e = wildcard_env(&["ghost-*"]);
        // Pinned (bridge) path: no limit is reported to the proxy.
        let events = collect(
            e.router
                .run_prompt_on_account_for_client("a1", model, model, text("hi"))
                .await
                .unwrap(),
        )
        .await;
        match events.last() {
            Some(PromptEvent::Error {
                quota,
                lock_kind,
                message,
                ..
            }) => {
                assert!(!quota, "{model}: {message}");
                assert_eq!(*lock_kind, None, "{model}: {message}");
                assert!(message.contains("not found"), "{model}: {message}");
            }
            other => panic!("{model}: {other:?}"),
        }
        // Pooled path: the turn fails, but no account is locked.
        let mut c = Client::new(e.router.clone());
        let r = c
            .call(
                "session/new",
                json!({"cwd": "/tmp", "mcpServers": [], "model": model}),
            )
            .await
            .unwrap();
        let sid = r["sessionId"].as_str().unwrap().to_string();
        let err = c.prompt(&sid, "hi").await.unwrap_err();
        assert!(err.message.contains("not found"), "{model}: {err:?}");
        assert_no_account_locks(&e, model);
        let (sid, _) = c.new_session().await;
        c.prompt(&sid, "still here").await.unwrap();
    }
}

#[tokio::test]
async fn a_failed_model_selection_that_is_no_harness_answer_never_counts_as_a_rejection() {
    // The harness exits, or never answers, while `bad-quota` is being
    // selected: nothing was said about the model, and the name (spliced into
    // the operator message) is no quota either.
    for failure in ["exit", "hang"] {
        let e = wildcard_env(&["bad-*"]);
        e.router
            .set_model_select_timeout(Duration::from_millis(300));
        for a in ["a1", "a2"] {
            let home = e.home(SubscriptionProvider::ClaudeCode, a);
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(home.join("mock-set-model-error"), failure).unwrap();
        }
        let mut c = Client::new(e.router.clone());
        let err = c
            .call(
                "session/new",
                json!({"cwd": "/tmp", "mcpServers": [], "model": "bad-quota"}),
            )
            .await
            .unwrap_err();
        assert_ne!(err.code, codes::INVALID_PARAMS, "{failure}: {err:?}");
        assert_ne!(err.code, codes::QUOTA_EXHAUSTED, "{failure}: {err:?}");
        assert!(
            err.message.contains("failed to select model `bad-quota`"),
            "{failure}: {}",
            err.message
        );
        assert!(
            !err.message.contains("rejected"),
            "{failure}: {}",
            err.message
        );
        assert_no_account_locks(&e, failure);
        let now = e.pool.now();
        for a in ["a1", "a2"] {
            let pair = e.pool.locks().get(&format!("acct:{a}:bad-quota"), now);
            assert!(
                pair.as_ref().is_none_or(|l| {
                    !pill_router_core::routing::is_harness_rejection_reason(&l.reason)
                }),
                "{failure}: {a} pair lock {pair:?}"
            );
        }
        assert!(
            !e.pool.catalog().is_negative("bad-quota", now),
            "{failure}: negative-cached"
        );
        // Pinned (bridge) path: no typed rejection and no limit either.
        let err = e
            .router
            .run_prompt_on_account_for_client("a1", "bad-quota", "bad-quota", text("hi"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, pill_router_acp::AcpError::Unavailable(_)),
            "{failure}: {err:?}"
        );
        // Once the harness behaves again, the configured model is served.
        for a in ["a1", "a2"] {
            let home = e.home(SubscriptionProvider::ClaudeCode, a);
            std::fs::remove_file(home.join("mock-set-model-error")).unwrap();
        }
        let (sid, _) = c.new_session().await;
        c.prompt(&sid, "still here").await.unwrap();
    }
}

#[tokio::test]
async fn a_first_bind_never_runs_the_default_model_for_a_name_that_stopped_resolving() {
    let e = env("strict_priority");
    // A concurrent request negative-cached the name before this one bound.
    e.pool
        .catalog()
        .record_negative("claude-wild-7", e.pool.now(), 300);
    let err = e
        .router
        .run_prompt_on_account_for_client("a1", "claude-wild-7", "claude-wild-7", text("hi"))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, pill_router_acp::AcpError::UnknownModel(m) if m == "claude-wild-7"),
        "{err:?}"
    );
    // No harness session was opened under that name.
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    let log = std::fs::read_to_string(home.join("mock-methods.log")).unwrap_or_default();
    assert!(!log.contains("session/prompt"), "{log}");
}

#[tokio::test]
async fn a_wildcard_miss_is_not_negative_cached_while_another_account_was_skipped() {
    let e = wildcard_env(&["bad-*"]);
    // a2 is briefly locked: it never got to answer for the name.
    e.pool.observe_rejection(
        "acct:a2",
        LockKind::Transient,
        Some(chrono::Duration::seconds(60)),
        None,
        "rate limited",
    );
    let mut c = Client::new(e.router.clone());
    let err = c
        .call(
            "session/new",
            json!({"cwd": "/tmp", "mcpServers": [], "model": "bad-wild-2"}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, codes::INVALID_PARAMS, "{err:?}");
    assert!(!e.pool.catalog().is_negative("bad-wild-2", e.pool.now()));
}

#[tokio::test]
async fn harness_notices_reach_only_clients_that_declared_them() {
    for declared in [true, false] {
        let e = env("strict_priority");
        e.store_credential("a1", SubscriptionProvider::ClaudeCode, "access-a1");
        let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
        std::fs::create_dir_all(&home).unwrap();
        // The harness turns fast mode off with a notice (it was told the
        // router takes notices), then answers as usual.
        std::fs::write(home.join("mock-mode"), "fast_mode_off").unwrap();
        let mut c = Client::new(e.router.clone());
        let caps = if declared {
            json!({"session": {"notices": {}}})
        } else {
            json!({"session": {"notices": null}})
        };
        c.call(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": caps}),
        )
        .await
        .unwrap();
        let (sid, _) = c.new_session().await;
        c.prompt(&sid, "hello").await.unwrap();
        let msgs = c.drain();
        let notices: Vec<&Value> = msgs
            .iter()
            .filter(|m| m["params"]["update"]["sessionUpdate"] == "notice")
            .collect();
        assert_eq!(notices.len(), usize::from(declared), "{msgs:?}");
        if declared {
            assert_eq!(notices[0]["params"]["sessionId"], sid.as_str());
            assert_eq!(
                notices[0]["params"]["update"]["title"],
                "Fast mode turned off"
            );
        }
        // Never reply text, and not replayed as history.
        let texts = chunk_texts(&msgs);
        assert_eq!(texts[0], "echo: hello", "{declared}");
        assert!(texts.iter().all(|t| !t.contains("Fast mode")), "{texts:?}");
        let harness_caps: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join("mock-client-capabilities")).unwrap(),
        )
        .unwrap();
        assert_eq!(harness_caps["session"]["notices"], json!({}));
    }
}

#[tokio::test]
async fn a_notice_for_a_dead_sink_is_never_replayed_to_the_next_client() {
    let e = env("strict_priority");
    e.set_mode("a1", "fast_mode_off");
    // Client A takes notices; its writer dies while its connection lives on.
    let mut a = Client::new(e.router.clone());
    a.call(
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {"session": {"notices": {}}}}),
    )
    .await
    .unwrap();
    let (sid, _) = a.new_session().await;
    let (_tx, rx) = e.router.client_channel();
    drop(std::mem::replace(&mut a.rx, rx));
    // The harness sends its notice (and its reply) with no live sink.
    a.prompt(&sid, "first").await.unwrap();
    // Client B, which never declared notices, takes the session over.
    let mut b = Client::new(e.router.clone());
    b.call(
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    )
    .await
    .unwrap();
    b.prompt(&sid, "second").await.unwrap();
    let msgs = b.drain();
    // The ordinary updates were kept for it; the notice was not.
    let texts = chunk_texts(&msgs);
    assert!(texts.iter().any(|t| t == "echo: first"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "echo: second"), "{texts:?}");
    assert!(
        msgs.iter()
            .all(|m| m["params"]["update"]["sessionUpdate"] != "notice"),
        "{msgs:?}"
    );
    // A's connection still lives (its opt-in never lapsed).
    drop(a);
}

#[tokio::test]
async fn codex_warnings_reach_only_clients_that_declared_notices() {
    let mut cfg = pill_router_core::RouterConfig::parse(
        r#"
        [[accounts]]
        id = "cx1"
        provider = "codex"

        [[models]]
        model = "gpt-5.5"
        [[models.tiers]]
        target = { kind = "subscription_pool", provider = "codex", accounts = ["cx1"] }
        "#,
    )
    .unwrap();
    cfg.harness.binaries.insert(
        SubscriptionProvider::Codex,
        pill_router_core::config::HarnessBinary {
            path: common::mock_bin(),
            args: vec![],
        },
    );
    let e = common::env_with(cfg);
    e.store_credential("cx1", SubscriptionProvider::Codex, "access-cx1");
    let home = e.home(SubscriptionProvider::Codex, "cx1");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("mock-mode"), "codex_warning").unwrap();
    for declared in [true, false] {
        let mut c = Client::new(e.router.clone());
        let caps = if declared {
            json!({"session": {"notices": {}}})
        } else {
            json!({})
        };
        c.call(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": caps}),
        )
        .await
        .unwrap();
        let r = c
            .call(
                "session/new",
                json!({"cwd": "/tmp", "mcpServers": [], "model": "gpt-5.5"}),
            )
            .await
            .unwrap();
        let sid = r["sessionId"].as_str().unwrap().to_string();
        c.prompt(&sid, "hello").await.unwrap();
        let msgs = c.drain();
        let notices: Vec<&Value> = msgs
            .iter()
            .filter(|m| m["params"]["update"]["sessionUpdate"] == "notice")
            .collect();
        assert_eq!(notices.len(), usize::from(declared), "{msgs:?}");
        if declared {
            assert_eq!(
                notices[0]["params"]["update"]["title"],
                "Warning: model metadata not found"
            );
        }
        // Declared to the harness either way: never reply text.
        let texts = chunk_texts(&msgs);
        assert_eq!(texts[0], "echo: hello", "{declared}");
        assert!(texts.iter().all(|t| !t.contains("Warning")), "{texts:?}");
    }
    let caps: Value = serde_json::from_str(
        &std::fs::read_to_string(home.join("mock-client-capabilities")).unwrap(),
    )
    .unwrap();
    assert_eq!(caps["session"]["notices"], json!({}));
}

#[tokio::test]
async fn a_notice_before_a_quota_error_still_fails_over() {
    // A notice is no output: the limit that follows it before any output
    // fails over silently, and the notice is never replayed.
    let e = env("strict_priority");
    e.set_mode("a1", "notice_then_quota");
    let mut c = Client::new(e.router.clone());
    c.call(
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {"session": {"notices": {}}}}),
    )
    .await
    .unwrap();
    let (sid, _) = c.new_session().await;
    let r = c.prompt(&sid, "work").await.unwrap();
    assert_eq!(r["stopReason"], "end_turn");
    let msgs = c.drain();
    let texts = chunk_texts(&msgs);
    let home_a2 = e.home(SubscriptionProvider::ClaudeCode, "a2");
    assert_eq!(
        texts,
        vec![
            "echo: work".to_string(),
            format!("home: {}", home_a2.display())
        ]
    );
    // Shown live once, as it came; a2 was sent the prompt alone (its echo).
    let notices = msgs
        .iter()
        .filter(|m| m["params"]["update"]["sessionUpdate"] == "notice")
        .count();
    assert_eq!(notices, 1, "{msgs:?}");
    assert!(
        e.pool.locks().get("acct:a1", e.pool.now()).is_some(),
        "a1 locked"
    );
    assert_eq!(e.router.sessions()[0].account_id.as_deref(), Some("a2"));

    // The HTTP bridge sees neither the notice nor any error.
    let e = env("strict_priority");
    e.set_mode("a1", "notice_then_quota");
    let mut rx = e
        .router
        .run_prompt(
            "claude-opus-5-5",
            None,
            vec![json!({"type": "text", "text": "hi"})],
        )
        .await
        .unwrap();
    let mut done = None;
    while let Some(ev) = rx.recv().await {
        match ev {
            PromptEvent::Update(u) => assert_ne!(u["sessionUpdate"], "notice", "{u}"),
            PromptEvent::Done { account_id, .. } => done = Some(account_id),
            PromptEvent::Error { message, .. } => panic!("unexpected error: {message}"),
            PromptEvent::CallerStalled => panic!("the caller read everything"),
        }
    }
    assert_eq!(done.as_deref(), Some("a2"));
}

/// Claude Code's picker offers short aliases next to full ids in
/// `session/new`: only the `claude-*` ids are stored as passive rows, but
/// the whole offer still lifts learned exclusions (a tier may select an
/// alias as its harness model).
#[tokio::test]
async fn a_claude_code_offer_stores_only_full_ids_and_aliases_still_lift_exclusions() {
    use pill_router_core::catalog::{DiscoveredOrigin, DiscoveredSourceKind};
    use pill_router_core::routing::{HarnessRejection, account_model_key};
    let mut cfg = common::base_config("strict_priority");
    let extra = pill_router_core::RouterConfig::parse(
        r#"
        [[accounts]]
        id = "a1"
        provider = "claude_code"

        [[models]]
        model = "claude-big-alias"
        [[models.tiers]]
        target = { kind = "subscription_pool", provider = "claude_code", accounts = ["a1"], harness_model = "opus" }
        "#,
    )
    .unwrap();
    cfg.models.extend(extra.models);
    let e = common::env_with(cfg);
    let (for_, excluded) = HarnessRejection::Excluded.lock();
    let key = account_model_key("a1", "claude-big-alias");
    e.pool
        .observe_rejection(&key, LockKind::Hard, Some(for_), None, excluded);
    assert!(e.pool.locks().get(&key, e.pool.now()).is_some());
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    std::fs::create_dir_all(&home).unwrap();
    let offer: Vec<Value> = [
        "default",
        "fable",
        "haiku",
        "opus",
        "sonnet",
        "claude-opus-5-5",
    ]
    .iter()
    .map(|v| json!({"value": v, "name": v}))
    .collect();
    std::fs::write(
        home.join("mock-config-options"),
        json!([{"id": "model", "name": "Model", "category": "model", "type": "select",
                "currentValue": "claude-opus-5-5", "options": offer}])
        .to_string(),
    )
    .unwrap();
    collect(
        e.router
            .run_prompt_on_account("a1", "claude-opus-5-5", text("hi"))
            .await
            .unwrap(),
    )
    .await;
    let passive = |rows: Vec<pill_router_core::catalog::DiscoveredModel>| {
        let mut ids: Vec<String> = rows
            .into_iter()
            .filter(|r| {
                r.source_kind == DiscoveredSourceKind::Subscription
                    && r.source_id == "a1"
                    && r.origin == DiscoveredOrigin::Passive
            })
            .map(|r| r.model_id)
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(
        passive(e.db.list_discovered_models().unwrap()),
        ["claude-opus-5-5"]
    );
    assert_eq!(passive(e.pool.catalog().discovered()), ["claude-opus-5-5"]);
    // `opus` was offered: the exclusion of the model it serves is lifted.
    assert!(e.pool.locks().get(&key, e.pool.now()).is_none());
}

/// A native `/acp` session (not pinned) whose turn the router's own shutdown
/// cuts: no upstream row and no lock on the account, one local
/// `shutdown_cut` row naming no account.
#[tokio::test]
async fn a_native_turn_cut_by_the_shutdown_blames_no_account() {
    let e = env("strict_priority");
    e.set_mode("a1", "hang");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    let turn = tokio::spawn(async move { c.prompt(&sid, "x").await });
    let log = e
        .home(SubscriptionProvider::ClaudeCode, "a1")
        .join("mock-methods.log");
    common::wait_until("the turn reaching the harness", || {
        common::count_of(&log, "session/prompt") > 0
    })
    .await;
    e.harness.shutdown().await;
    let err = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the turn ends with the shutdown")
        .unwrap()
        .unwrap_err();
    assert!(
        err.message
            .contains(pill_router_core::shutdown::HARNESS_SHUTDOWN_MSG),
        "{err:?}"
    );
    assert_cut_blames_no_account(&e);
}

/// A service stop signals the router and its harnesses together: a harness
/// killed from outside while the stop is marked (here it dies first, and the
/// mark comes 50 ms later) cuts its native turn like the router's own
/// shutdown, and no other account is tried.
#[cfg(unix)]
#[tokio::test]
async fn a_harness_killed_with_the_router_stop_blames_no_account() {
    let (e, _pids, pidfile) = env_with_pidfile();
    e.set_mode("a1", "hang");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    let turn = tokio::spawn(async move { c.prompt(&sid, "x").await });
    let log = e
        .home(SubscriptionProvider::ClaudeCode, "a1")
        .join("mock-methods.log");
    common::wait_until("the turn reaching the harness", || {
        common::count_of(&log, "session/prompt") > 0
    })
    .await;
    let pid = std::fs::read_to_string(&pidfile).unwrap();
    let status = std::process::Command::new("kill")
        .args(["-TERM", pid.trim()])
        .status()
        .unwrap();
    assert!(status.success());
    tokio::time::sleep(Duration::from_millis(50)).await;
    e.harness.shutdown_flag().mark_stopping();
    let err = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the turn ends with the harness")
        .unwrap()
        .unwrap_err();
    assert!(
        err.message
            .contains(pill_router_core::shutdown::HARNESS_SHUTDOWN_MSG),
        "{err:?}"
    );
    assert_cut_blames_no_account(&e);
    // No other account was tried, and nothing refuses work yet.
    let a2_log = e
        .home(SubscriptionProvider::ClaudeCode, "a2")
        .join("mock-methods.log");
    assert_eq!(common::count_of(&a2_log, "session/new"), 0);
    assert!(!e.harness.shutdown_flag().is_set());
}

/// No upstream row and no lock on `a1`; one local, account-free
/// `shutdown_cut` row.
fn assert_cut_blames_no_account(e: &common::Env) {
    use pill_router_core::usage::ErrorProvenance;
    let rows = e.db.recent_errors(20).unwrap();
    assert!(
        rows.iter()
            .all(|r| r.provenance != ErrorProvenance::Upstream),
        "{rows:?}"
    );
    let cut: Vec<_> = rows.iter().filter(|r| r.kind == "shutdown_cut").collect();
    assert_eq!(cut.len(), 1, "{rows:?}");
    assert_eq!(cut[0].provenance, ErrorProvenance::Local);
    assert_eq!(cut[0].target, None);
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
}

/// An env whose harnesses write their pid to the returned file (the temp
/// dir holding it lives as long as the second value is kept).
fn env_with_pidfile() -> (common::Env, tempfile::TempDir, std::path::PathBuf) {
    let pids = tempfile::tempdir().unwrap();
    let pidfile = pids.path().join("harness.pid");
    let mut cfg = common::base_config("strict_priority");
    for b in cfg.harness.binaries.values_mut() {
        b.args = vec!["--mock-ag-pidfile".into(), pidfile.display().to_string()];
    }
    (common::env_with(cfg), pids, pidfile)
}

/// A harness that crashed while idle, with no stop in sight, is dead at
/// once for new turns: one arriving while its pending calls (none here) wait
/// out the stop window starts a fresh harness (the session's next
/// candidate), with no upstream row and no lock.
#[cfg(unix)]
#[tokio::test]
async fn a_turn_right_after_an_idle_harness_crash_starts_a_fresh_harness() {
    let (e, _pids, pidfile) = env_with_pidfile();
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    c.prompt(&sid, "first").await.unwrap();
    let log = e
        .home(SubscriptionProvider::ClaudeCode, "a1")
        .join("mock-methods.log");
    assert_eq!(common::count_of(&log, "initialize"), 1);
    let pid = std::fs::read_to_string(&pidfile).unwrap();
    let status = std::process::Command::new("kill")
        .args(["-KILL", pid.trim()])
        .status()
        .unwrap();
    assert!(status.success());
    // Inside the 250 ms window the dead harness's reader waits for a stop.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let r = c.prompt(&sid, "second").await.unwrap();
    assert_eq!(r["stopReason"], "end_turn");
    // A second harness started (on whichever account the session moved to).
    let a2_log = e
        .home(SubscriptionProvider::ClaudeCode, "a2")
        .join("mock-methods.log");
    assert_eq!(
        common::count_of(&log, "initialize") + common::count_of(&a2_log, "initialize"),
        2
    );
    let rows = e.db.recent_errors(20).unwrap();
    assert!(
        rows.iter()
            .all(|r| r.provenance != pill_router_core::usage::ErrorProvenance::Upstream),
        "{rows:?}"
    );
    assert!(e.pool.locks().get("acct:a1", e.pool.now()).is_none());
}

/// The `session/new` params the harness of `account` received, in order.
fn sessions_new(e: &Env, provider: SubscriptionProvider, account: &str) -> Vec<Value> {
    std::fs::read_to_string(e.home(provider, account).join("mock-session-new.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Only a headless Claude Code session (and an account check) turns tools,
/// attachments, automatic memory and the transcript off; a native `/acp`
/// session on the same account, and every other provider, is asked for as
/// before.
#[tokio::test]
async fn only_headless_claude_sessions_turn_tools_attachments_memory_and_transcripts_off() {
    use pill_router_acp::{ProbeModels, probe_account_with};
    const CLAUDE: &str = "claude-opus-5-5";
    const MUSE: &str = "muse-test";
    let mut cfg = base_config("strict_priority");
    let extra = RouterConfig::parse(
        r#"
        [[accounts]]
        id = "m1"
        provider = "muse"
        [[models]]
        model = "muse-test"
        [[models.tiers]]
        target = { kind = "subscription_pool", provider = "muse", accounts = ["m1"] }
        "#,
    )
    .unwrap();
    cfg.accounts.extend(extra.accounts);
    cfg.models.extend(extra.models);
    let e = env_with(cfg);
    let off = json!({"options": {
        "tools": [],
        "strictMcpConfig": true,
        "persistSession": false,
        "env": {
            "CLAUDE_CODE_DISABLE_ATTACHMENTS": "1",
            "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1"
        }
    }});
    let timeout = Duration::from_secs(20);
    for (provider, account, model, headless, unnamed) in [
        (
            SubscriptionProvider::ClaudeCode,
            "a1",
            CLAUDE,
            json!({"model": CLAUDE, "claudeCode": off}),
            json!({"claudeCode": off}),
        ),
        (
            SubscriptionProvider::Muse,
            "m1",
            MUSE,
            json!({"model": MUSE}),
            Value::Null,
        ),
    ] {
        // Headless, then a native client on the same harness process.
        collect(
            e.router
                .run_prompt_on_account(account, model, text("hi"))
                .await
                .unwrap(),
        )
        .await;
        let mut c = Client::new(e.router.clone());
        c.call(
            "session/new",
            json!({"cwd": "/tmp", "mcpServers": [], "model": model}),
        )
        .await
        .unwrap();
        // Account checks: one on a named model, one on the harness default.
        let acct = e.config.current().account(account).cloned().unwrap();
        for models in [
            ProbeModels::Exact(model.into()),
            ProbeModels::HarnessDefault,
        ] {
            let r = probe_account_with(&e.harness, &acct, &models, timeout).await;
            assert!(r.ok, "{r:?}");
        }
        let metas: Vec<Value> = sessions_new(&e, provider, account)
            .iter()
            .map(|p| p["_meta"].clone())
            .collect();
        assert_eq!(
            metas,
            [headless.clone(), json!({"model": model}), headless, unnamed],
            "{provider:?}"
        );
    }
}
