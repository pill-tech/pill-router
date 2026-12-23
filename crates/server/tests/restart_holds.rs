//! A restart inside the hold after a banked reset: what the stored quota
//! says was read before the reset, so it never frees the pool for a second
//! one. Only a real poll does, or the hold's time limit.

mod common;

use chrono::{DateTime, Duration, Utc};
use std::path::Path;

use common::{get, send};
use pill_router::app::{Services, bootstrap, build_router};
use pill_router_acp::pollers::{PollResult, apply_poll_result};
use pill_router_acp::validation::{META_VALIDATION_OBSERVED, latch_validation_required};
use pill_router_core::grants::{BankedGrant, GrantClears, GrantScope};
use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket};
use pill_router_core::storage::RedemptionStatus;
use pill_router_core::usage::UsageRecord;
use pill_router_core::{ConfigStore, MasterKey, RouterConfig, SubscriptionProvider, system_clock};
use pill_router_planner::jit::{RECHECK_FLOOR_SECS, UNCLEAR_HOLD_MAX_SECS};

const CC: SubscriptionProvider = SubscriptionProvider::ClaudeCode;
const REDEEMED: RedemptionStatus = RedemptionStatus::Redeemed;
const UNCLEAR: RedemptionStatus = RedemptionStatus::Ambiguous;

/// No credential is stored, so a reset picked here is refused before any
/// request; the addresses make sure of it.
fn start(dir: &Path) -> Services {
    let text = format!(
        r#"
[server]
data_dir = {data:?}

[pollers]
enabled = false
anthropic_base_url = "http://127.0.0.1:9"
openai_base_url = "http://127.0.0.1:9"

[[accounts]]
id = "cc-reset"
provider = "claude_code"
plan_tier = "pro"

[[accounts]]
id = "cc-banked"
provider = "claude_code"
plan_tier = "pro"

[[accounts]]
id = "ag-1"
provider = "antigravity"
plan_tier = "g1-pro-tier"

[[models]]
model = "claude-opus-5-5"
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "claude_code" }}
"#,
        data = dir.join("data").display().to_string(),
    );
    let store = ConfigStore::new(RouterConfig::parse(&text).unwrap(), None).unwrap();
    bootstrap(store, system_clock(), Some(MasterKey::from_bytes([7; 32]))).unwrap()
}

fn restart(old: Services, dir: &Path) -> Services {
    old.db.release_lock();
    start(dir)
}

/// The week spent, back in `hours`.
fn spent_week(hours: i64) -> Vec<QuotaBucket> {
    let window = |kind, used, h| {
        QuotaBucket::new(
            BucketKey::new(kind),
            used,
            Some(Utc::now() + Duration::hours(h)),
        )
    };
    vec![
        window(BucketKind::FiveHour, 0.0, 3),
        window(BucketKind::SevenDay, 100.0, hours),
    ]
}

/// The router stored `buckets` for `id` from a poll at `at`.
fn store(s: &Services, id: &str, buckets: &[QuotaBucket], at: DateTime<Utc>) {
    s.db.save_buckets(id, buckets, at).unwrap();
}

/// Claude Code is in use, both accounts have spent their week, and
/// `cc-banked` holds a reset: with nothing holding the pool, it goes now.
fn a_pool_that_ran_out(s: &Services, read_at: DateTime<Utc>) {
    let now = Utc::now();
    for h in 1..=167 {
        s.db.record_usage(&UsageRecord {
            ts: now - Duration::hours(h),
            model: "claude-opus-5-5".into(),
            target: "acct:elsewhere".into(),
            requests: 1,
            input_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            api_equiv_usd: 3.0,
            actual_api_usd: 0.0,
            bucket_delta_pct: 0.0,
        })
        .unwrap();
    }
    store(s, "cc-reset", &spent_week(100), read_at);
    store(s, "cc-banked", &spent_week(50), read_at);
    s.db.save_grants(
        "cc-banked",
        &[BankedGrant {
            id: "cc-banked:reset".into(),
            account_id: "cc-banked".into(),
            provider: CC,
            label: "Full reset".into(),
            scope: GrantScope::AllModels,
            clears: vec![GrantClears::FiveHour, GrantClears::SevenDay],
            gives_back_weekly: false,
            restarts_week: false,
            requires_limit: false,
            starts_at: None,
            expires_at: None,
            cooldown_until: None,
            usable_now: true,
            paused: false,
            unavailable_reason: None,
            resets_left: 1,
        }],
    )
    .unwrap();
}

/// The router spent a reset on `cc-reset`; the attempt ended at `ended`.
fn reset_spent(s: &Services, status: RedemptionStatus, ended: DateTime<Utc>) {
    let id = "rdm_cc-reset:reset_1";
    s.db.insert_redemption(id, "cc-reset:reset", "cc-reset", "auto")
        .unwrap();
    assert!(s.db.update_redemption(id, status, "").unwrap());
    s.db.with(|c| {
        c.execute(
            "UPDATE redemptions SET created_at=?1, updated_at=?1",
            [ended.to_rfc3339()],
        )
    })
    .unwrap();
}

/// A router that stored its last poll at `read_at`, spent a reset that ended
/// at `ended`, and was started again.
fn restarted_after_a_reset(
    dir: &Path,
    status: RedemptionStatus,
    read_at: DateTime<Utc>,
    ended: DateTime<Utc>,
) -> Services {
    let old = start(dir);
    a_pool_that_ran_out(&old, read_at);
    reset_spent(&old, status, ended);
    restart(old, dir)
}

/// The grants a pass spends now.
async fn due(s: &Services) -> Vec<String> {
    let run = s.scheduler.run_once(Utc::now()).await.unwrap();
    run.plan
        .due_now
        .iter()
        .map(|d| d.grant_id.clone())
        .collect()
}

fn held(s: &Services) -> bool {
    let input = s.control.calibrated_input(None).unwrap();
    input.awaiting_recheck.contains_key("cc-reset")
}

fn polled(s: &Services, buckets: Vec<QuotaBucket>) {
    let cfg = s.config.current();
    let r = PollResult {
        buckets,
        ..Default::default()
    };
    apply_poll_result(&s.pool, &s.db, cfg.account("cc-reset").unwrap(), &r).unwrap();
}

fn ago(secs: i64) -> DateTime<Utc> {
    Utc::now() - Duration::seconds(secs)
}

async fn first_pass_spends_nothing(status: RedemptionStatus, reset_ago: i64) {
    let dir = tempfile::tempdir().unwrap();
    let s = restarted_after_a_reset(dir.path(), status, ago(reset_ago + 30), ago(reset_ago));
    assert_eq!(due(&s).await, [""; 0], "{status:?} {reset_ago}s ago");
    assert_eq!(s.db.list_redemptions(10).unwrap().len(), 1, "{status:?}");
    assert!(held(&s), "{status:?} {reset_ago}s ago");
}

#[tokio::test]
async fn the_first_pass_after_a_restart_spends_no_second_reset() {
    first_pass_spends_nothing(REDEEMED, 30).await;
}

/// The provider gave no clear answer: held for longer.
#[tokio::test]
async fn nor_does_it_after_an_unclear_reset() {
    first_pass_spends_nothing(UNCLEAR, 30).await;
    first_pass_spends_nothing(UNCLEAR, 600).await;
}

/// What held the pool above: once `cc-reset` is polled again (its week still
/// spent), the next reset goes.
#[tokio::test]
async fn a_real_poll_after_the_restart_releases_the_hold() {
    for status in [REDEEMED, UNCLEAR] {
        let dir = tempfile::tempdir().unwrap();
        let s = restarted_after_a_reset(dir.path(), status, ago(60), ago(30));
        assert_eq!(due(&s).await, [""; 0], "{status:?}");
        polled(&s, spent_week(100));
        assert!(!held(&s), "{status:?}");
        assert_eq!(due(&s).await, ["cc-banked:reset"], "{status:?}");
    }
}

/// So does a poll the old process stored after the reset ended, but not one
/// stored just before it.
#[tokio::test]
async fn a_poll_stored_before_the_restart_counts_from_when_it_was_read() {
    let ended = ago(30);
    let ms = Duration::milliseconds(1);
    for (read_at, held_after) in [(ended - ms, true), (ended, true), (ended + ms, false)] {
        let dir = tempfile::tempdir().unwrap();
        let s = restarted_after_a_reset(dir.path(), REDEEMED, read_at, ended);
        assert_eq!(held(&s), held_after, "{}", read_at - ended);
        assert_eq!(due(&s).await.is_empty(), held_after, "{}", read_at - ended);
    }
}

#[tokio::test]
async fn the_hold_still_ends_at_its_time_limit() {
    for (status, limit) in [
        (REDEEMED, RECHECK_FLOOR_SECS),
        (UNCLEAR, UNCLEAR_HOLD_MAX_SECS),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let s = restarted_after_a_reset(dir.path(), status, ago(limit + 60), ago(limit + 1));
        assert_eq!(due(&s).await, ["cc-banked:reset"], "{status:?}");
    }
}

/// Something else about the account changes before its first poll: its
/// windows are still the ones read before the reset.
#[tokio::test]
async fn a_flag_or_one_window_does_not_release_the_hold_on_stored_windows() {
    let dir = tempfile::tempdir().unwrap();
    let s = restarted_after_a_reset(dir.path(), REDEEMED, ago(60), ago(30));
    // A poll that could read no quota.
    let cfg = s.config.current();
    let r = PollResult {
        passive: true,
        ..Default::default()
    };
    apply_poll_result(&s.pool, &s.db, cfg.account("cc-reset").unwrap(), &r).unwrap();
    assert!(held(&s));
    assert_eq!(due(&s).await, [""; 0]);
    // The 5h window alone, from a response.
    let mut q = s.pool.quotas().get("cc-reset").unwrap();
    q.bucket_mut(&BucketKey::new(BucketKind::FiveHour))
        .unwrap()
        .stored_at = None;
    q.mark_polled(Utc::now());
    s.pool.quotas().upsert(q);
    assert!(held(&s));
    assert_eq!(due(&s).await, [""; 0]);
    // Verification asked for on a live turn.
    latch_validation_required(&s.pool, &s.db, "cc-reset", CC, "verify", Utc::now()).unwrap();
    assert!(held(&s));
}

/// An account restored for its flags alone: out of routing, never polled,
/// and no release of its hold.
#[tokio::test]
async fn an_account_restored_without_a_reading_was_never_polled() {
    let dir = tempfile::tempdir().unwrap();
    let old = start(dir.path());
    old.db
        .set_account_status("cc-reset", "needs_signin", Some("rejected"))
        .unwrap();
    // The verification latch, on a status a poll error rewrote.
    old.db
        .set_account_meta("ag-1", META_VALIDATION_OBSERVED, &Utc::now().to_rfc3339())
        .unwrap();
    reset_spent(&old, REDEEMED, ago(30));
    let s = restart(old, dir.path());
    assert!(s.pool.quotas().get("cc-reset").unwrap().needs_signin);
    assert!(s.pool.quotas().get("ag-1").unwrap().validation_required);
    assert!(held(&s));
    latch_validation_required(&s.pool, &s.db, "cc-reset", CC, "verify", Utc::now()).unwrap();
    assert!(held(&s), "a flag is no poll");

    let app = build_router(&s);
    let r = send(&app, get("/api/overview", &[])).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let cap = &r.body["capacity"];
    let of = |list: &str, key: &str, id: &str| {
        let list = cap[list].as_array().unwrap();
        list.iter().find(|v| v[key] == id).unwrap().clone()
    };
    for id in ["cc-reset", "cc-banked", "ag-1"] {
        let a = of("accounts", "account_id", id);
        assert!(a["updated_at"].is_null(), "{id}: {a}");
    }
    let ag = of("providers", "provider", "antigravity");
    assert_eq!(ag["unmetered_accounts"], 0, "{ag}");

    // A poll ends all of that.
    polled(&s, spent_week(100));
    assert!(!held(&s));
    assert!(!s.pool.quotas().get("cc-reset").unwrap().needs_signin);
}

/// The portal shows when the stored quota was read, not when the router
/// started.
#[tokio::test]
async fn restored_quota_shows_its_real_age() {
    let dir = tempfile::tempdir().unwrap();
    let old = start(dir.path());
    let read_at = ago(3600);
    store(&old, "cc-reset", &spent_week(100), read_at);
    let s = restart(old, dir.path());
    let q = s.pool.quotas().get("cc-reset").unwrap();
    assert_eq!(q.polled_at(), Some(read_at));
    let r = send(&build_router(&s), get("/api/overview", &[])).await;
    let accounts = r.body["capacity"]["accounts"].as_array().unwrap();
    let a = accounts
        .iter()
        .find(|a| a["account_id"] == "cc-reset")
        .unwrap();
    let shown: DateTime<Utc> = a["updated_at"].as_str().unwrap().parse().unwrap();
    assert_eq!(shown, read_at);
}
