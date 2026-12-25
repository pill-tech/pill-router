//! The hold after a banked reset, on a running router and across a restart:
//! what was asked for before the reset ended never frees the pool for a
//! second one, however late it is applied or stored. Only a reading of every
//! window asked for after it does, or the hold's time limit.

mod common;

use chrono::{DateTime, Duration, Utc};
use std::path::Path;
use std::sync::Arc;

use common::{get, send};
use pill_router::app::{Services, bootstrap, build_router};
use pill_router_acp::pollers::{PollResult, apply_poll_result, apply_poll_result_at};
use pill_router_acp::validation::{META_VALIDATION_OBSERVED, latch_validation_required};
use pill_router_core::grants::{BankedGrant, GrantClears, GrantScope};
use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::LockKind;
use pill_router_core::storage::RedemptionStatus;
use pill_router_core::usage::UsageRecord;
use pill_router_core::{
    Clock, ConfigStore, ManualClock, MasterKey, OAuthCredential, RouterConfig, SharedClock,
    SubscriptionProvider, system_clock,
};
use pill_router_mcp::control::PlanKey;
use pill_router_planner::jit::{RECHECK_FLOOR_SECS, UNCLEAR_HOLD_MAX_SECS};
use pill_router_proxy::oauth::{RateLimitApplier, UnifiedRateLimit, WindowStatus};

const CC: SubscriptionProvider = SubscriptionProvider::ClaudeCode;
const REDEEMED: RedemptionStatus = RedemptionStatus::Redeemed;
const UNCLEAR: RedemptionStatus = RedemptionStatus::Ambiguous;

/// No credential is stored, so a reset picked here is refused before any
/// request; the addresses make sure of it.
fn start(dir: &Path) -> Services {
    start_at(dir, system_clock())
}

fn start_at(dir: &Path, clock: SharedClock) -> Services {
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
    bootstrap(store, clock, Some(MasterKey::from_bytes([7; 32]))).unwrap()
}

fn restart(old: Services, dir: &Path) -> Services {
    old.db.release_lock();
    start(dir)
}

/// The same, on a clock stopped at `now`: a time counted from `now` is as
/// long ago as it says, however slowly the test runs. Only the ledger still
/// goes by the real time.
fn restart_at(old: Services, dir: &Path, now: DateTime<Utc>) -> Services {
    old.db.release_lock();
    start_at(dir, Arc::new(ManualClock::new(now)))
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

/// The windows whose reading settles a reset at once, confirmed or unclear:
/// they show room again. (Full ones after an unclear answer: see
/// `a_full_reading_soon_after_an_unclear_answer_settles_nothing`.)
fn settling() -> Vec<QuotaBucket> {
    let mut windows = spent_week(100);
    windows[1].used_pct = 5.0;
    windows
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
    bank_a_reset(s);
}

/// `cc-banked` holds a reset (a poll of it here reports none).
fn bank_a_reset(s: &Services) {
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
/// at `ended`, and was started again, on a clock stopped at `now`.
fn restarted_after_a_reset(
    dir: &Path,
    status: RedemptionStatus,
    now: DateTime<Utc>,
    read_at: DateTime<Utc>,
    ended: DateTime<Utc>,
) -> Services {
    let old = start(dir);
    a_pool_that_ran_out(&old, read_at);
    reset_spent(&old, status, ended);
    restart_at(old, dir, now)
}

/// The same, but no window of the account was ever stored: it is restored
/// for its status `flag` alone. The reset ended 30 s before `now`.
fn restarted_without_windows(
    dir: &Path,
    status: RedemptionStatus,
    flag: &str,
    now: DateTime<Utc>,
) -> Services {
    let old = start(dir);
    a_pool_that_ran_out(&old, ago(now, 60));
    store(&old, "cc-reset", &[], ago(now, 60));
    old.db
        .set_account_status("cc-reset", flag, Some("refused"))
        .unwrap();
    reset_spent(&old, status, ago(now, 30));
    let s = restart_at(old, dir, now);
    let q = s.pool.quotas().get("cc-reset").unwrap();
    assert!(q.buckets.is_empty() && q.polled_at().is_none(), "{q:?}");
    s
}

/// The grants a pass spends now.
async fn due(s: &Services) -> Vec<String> {
    due_at(s, s.pool.now()).await
}

/// The grants a pass spends now that [`settling`] windows were read, once
/// `cc-reset` is out for another reason.
async fn due_once_settled(s: &Services) -> Vec<String> {
    assert_eq!(due(s).await, [""; 0], "cc-reset serves again");
    latch_validation_required(&s.pool, &s.db, "cc-reset", CC, "verify", s.pool.now()).unwrap();
    due(s).await
}

/// The grants a pass started at `now` spends.
async fn due_at(s: &Services, now: DateTime<Utc>) -> Vec<String> {
    let run = s.scheduler.run_once(now).await.unwrap();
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

fn poll_of(s: &Services, id: &str, r: PollResult) {
    let cfg = s.config.current();
    apply_poll_result(&s.pool, &s.db, cfg.account(id).unwrap(), &r).unwrap();
}

fn polled(s: &Services, buckets: Vec<QuotaBucket>) {
    let r = PollResult {
        buckets,
        ..Default::default()
    };
    poll_of(s, "cc-reset", r);
}

/// A poll that could read no quota.
fn passive() -> PollResult {
    PollResult {
        passive: true,
        ..Default::default()
    }
}

/// The rate-limit headers of a response `cc-reset` just gave.
fn answered(s: &Services, rl: UnifiedRateLimit) {
    answered_to(s, rl, s.pool.now());
}

/// The headers of a response to a request sent at `sent_at`, seen only now.
fn answered_to(s: &Services, rl: UnifiedRateLimit, sent_at: DateTime<Utc>) {
    let cfg = s.config.current();
    let account = cfg.account("cc-reset").unwrap();
    assert!(RateLimitApplier::new().apply(&s.pool, account, &rl, sent_at));
}

/// `secs` before `now`, which a test takes once: read again for every step,
/// a slow run would move the steps apart.
fn ago(now: DateTime<Utc>, secs: i64) -> DateTime<Utc> {
    now - Duration::seconds(secs)
}

async fn first_pass_spends_nothing(status: RedemptionStatus, reset_ago: i64) {
    let dir = tempfile::tempdir().unwrap();
    let now = Utc::now();
    let ended = ago(now, reset_ago);
    let s = restarted_after_a_reset(dir.path(), status, now, ago(now, reset_ago + 30), ended);
    assert_eq!(due(&s).await, [""; 0], "{status:?} {reset_ago}s ago");
    assert_eq!(s.db.list_redemptions(10).unwrap().len(), 1, "{status:?}");
    assert!(held(&s), "{status:?} {reset_ago}s ago");
}

#[tokio::test]
async fn the_first_pass_after_a_restart_spends_no_second_reset() {
    first_pass_spends_nothing(REDEEMED, 30).await;
    // Nobody could read the account since.
    first_pass_spends_nothing(REDEEMED, 300).await;
    first_pass_spends_nothing(REDEEMED, 800).await;
}

/// Read again after the reset and still full, before the restart or after it:
/// held for two minutes, or until that reading when it comes later.
#[tokio::test]
async fn a_confirmed_reset_read_since_is_held_for_two_minutes() {
    for (ended, read, held_after) in [(100, 50, true), (125, 60, false), (600, 120, false)] {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let old = start(dir.path());
        a_pool_that_ran_out(&old, ago(now, ended + 30));
        store(&old, "cc-reset", &spent_week(100), ago(now, read));
        reset_spent(&old, REDEEMED, ago(now, ended));
        let s = restart_at(old, dir.path(), now);
        assert_eq!(
            held(&s),
            held_after,
            "ended {ended} s ago, read {read} s ago"
        );
        assert_eq!(due(&s).await.is_empty(), held_after);
    }
    let dir = tempfile::tempdir().unwrap();
    let now = Utc::now();
    let s = restarted_after_a_reset(dir.path(), REDEEMED, now, ago(now, 510), ago(now, 480));
    assert!(held(&s));
    polled(&s, spent_week(100));
    assert!(!held(&s));
    assert_eq!(due(&s).await, ["cc-banked:reset"]);
}

/// Nobody can read an account that needs a new sign-in until a person acts:
/// it is held no longer than one that was read.
#[tokio::test]
async fn an_account_that_needs_a_sign_in_is_held_for_two_minutes() {
    let signed_out = || PollResult {
        needs_signin: true,
        ..Default::default()
    };
    for (ended, held_after) in [(100, true), (300, false)] {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let (read_at, ended_at) = (ago(now, ended + 30), ago(now, ended));
        let s = restarted_after_a_reset(dir.path(), REDEEMED, now, read_at, ended_at);
        assert!(held(&s), "{ended}");
        poll_of(&s, "cc-reset", signed_out());
        assert_eq!(held(&s), held_after, "{ended}");
        assert_eq!(due(&s).await.is_empty(), held_after, "{ended}");
    }
}

/// The provider gave no clear answer: held for longer.
#[tokio::test]
async fn nor_does_it_after_an_unclear_reset() {
    first_pass_spends_nothing(UNCLEAR, 30).await;
    first_pass_spends_nothing(UNCLEAR, 600).await;
}

/// What held the pool above: once `cc-reset` is polled again and the pool is
/// still out, the next reset goes.
#[tokio::test]
async fn a_real_poll_after_the_restart_releases_the_hold() {
    for status in [REDEEMED, UNCLEAR] {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let s = restarted_after_a_reset(dir.path(), status, now, ago(now, 60), ago(now, 30));
        assert_eq!(due(&s).await, [""; 0], "{status:?}");
        polled(&s, settling());
        assert!(!held(&s), "{status:?}");
        let spent = due_once_settled(&s).await;
        assert_eq!(spent, ["cc-banked:reset"], "{status:?}");
    }
}

/// So does a poll the old process stored after the reset ended, but not one
/// stored just before it.
#[tokio::test]
async fn a_poll_stored_before_the_restart_counts_from_when_it_was_read() {
    let ended = ago(Utc::now(), 60);
    let ms = Duration::milliseconds(1);
    // One that still reads full counts 45 s after the unclear answer.
    let full_from = ended + Duration::seconds(45);
    for (windows, from) in [(settling(), ended), (spent_week(100), full_from)] {
        for (read_at, held_after) in [(from - ms, true), (from, true), (from + ms, false)] {
            let dir = tempfile::tempdir().unwrap();
            let old = start(dir.path());
            a_pool_that_ran_out(&old, read_at);
            store(&old, "cc-reset", &windows, read_at);
            reset_spent(&old, UNCLEAR, ended);
            let s = restart(old, dir.path());
            assert_eq!(held(&s), held_after, "{}", read_at - ended);
            if from == full_from {
                assert_eq!(due(&s).await.is_empty(), held_after, "{}", read_at - ended);
            }
        }
    }
}

#[tokio::test]
async fn the_hold_still_ends_at_its_time_limit() {
    let limit = UNCLEAR_HOLD_MAX_SECS;
    for status in [REDEEMED, UNCLEAR] {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let (read_at, ended) = (ago(now, limit + 60), ago(now, limit + 1));
        let s = restarted_after_a_reset(dir.path(), status, now, read_at, ended);
        assert_eq!(due(&s).await, ["cc-banked:reset"], "{status:?}");
    }
}

/// Something else about the account changes before its first poll: its
/// windows are still the ones read before the reset.
#[tokio::test]
async fn a_flag_or_one_window_does_not_release_the_hold_on_stored_windows() {
    let dir = tempfile::tempdir().unwrap();
    let now = Utc::now();
    let s = restarted_after_a_reset(dir.path(), REDEEMED, now, ago(now, 60), ago(now, 30));
    poll_of(&s, "cc-reset", passive());
    assert!(held(&s));
    assert_eq!(due(&s).await, [""; 0]);
    // The 5h window alone, from a response.
    answered(
        &s,
        UnifiedRateLimit {
            status: Some("allowed".into()),
            five_hour: Some(WindowStatus {
                utilization: 0.0,
                reset: Some(Utc::now() + Duration::hours(3)),
            }),
            ..Default::default()
        },
    );
    let q = s.pool.quotas().get("cc-reset").unwrap();
    let stored = |kind| q.bucket(&BucketKey::new(kind)).unwrap().stored_at.is_some();
    assert!(!stored(BucketKind::FiveHour) && stored(BucketKind::SevenDay));
    assert!(held(&s));
    assert_eq!(due(&s).await, [""; 0]);
    // Verification asked for on a live turn.
    latch_validation_required(&s.pool, &s.db, "cc-reset", CC, "verify", s.pool.now()).unwrap();
    assert!(held(&s));
}

/// With no window at all there is nothing to judge the reset by: a poll or a
/// response that reads none leaves the account held, until one reads its
/// windows.
#[tokio::test]
async fn an_account_without_windows_stays_held_until_one_is_read() {
    let signin = || PollResult {
        needs_signin: true,
        ..Default::default()
    };
    type Touch = Box<dyn Fn(&Services)>;
    let poll = |r: fn() -> PollResult| -> Touch { Box::new(move |s| poll_of(s, "cc-reset", r())) };
    let cases: [(&str, &str, Touch); 4] = [
        ("sign-in poll", "needs_signin", poll(signin)),
        ("passive poll, signed out", "needs_signin", poll(passive)),
        ("passive poll", "validation_required", poll(passive)),
        (
            "status-only response",
            "needs_signin",
            Box::new(|s| {
                let status = Some("allowed".into());
                answered(
                    s,
                    UnifiedRateLimit {
                        status,
                        ..Default::default()
                    },
                )
            }),
        ),
    ];
    let mut lifted = Vec::new();
    for (name, flag, touch) in &cases {
        for status in [REDEEMED, UNCLEAR] {
            let dir = tempfile::tempdir().unwrap();
            let s = restarted_without_windows(dir.path(), status, flag, Utc::now());
            assert!(held(&s), "{name} {status:?}");
            touch(&s);
            let q = s.pool.quotas().get("cc-reset").unwrap();
            assert!(q.polled_at().is_some(), "{name}: heard from");
            let spent = due(&s).await;
            if !held(&s) || !spent.is_empty() {
                lifted.push(format!("{name} {status:?}: spends {spent:?}"));
                continue;
            }
            polled(&s, settling());
            assert!(!held(&s), "{name} {status:?}");
            let spent = due_once_settled(&s).await;
            assert_eq!(spent, ["cc-banked:reset"], "{name} {status:?}");
        }
    }
    assert_eq!(lifted, [""; 0]);
}

#[tokio::test]
async fn an_account_without_windows_is_held_no_longer_than_the_time_limit() {
    for (status, flag, limit) in [
        (REDEEMED, "needs_signin", RECHECK_FLOOR_SECS),
        (REDEEMED, "validation_required", UNCLEAR_HOLD_MAX_SECS),
        (UNCLEAR, "needs_signin", UNCLEAR_HOLD_MAX_SECS),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let s = restarted_without_windows(dir.path(), status, flag, now);
        poll_of(&s, "cc-reset", passive());
        // Read from the ledger at `now`, before the passes further on.
        assert!(held(&s), "{status:?} {flag}");
        // The reset ended 30 s ago.
        due_at(&s, now + Duration::seconds(limit - 90)).await;
        assert!(held(&s), "{status:?} {flag}");
        due_at(&s, now + Duration::seconds(limit - 25)).await;
        assert!(!held(&s), "{status:?} {flag}");
    }
}

/// A poll that reads no window still counts as one for what the portal
/// shows.
#[tokio::test]
async fn a_passive_poll_after_the_restart_counts_the_account_as_unmetered() {
    let dir = tempfile::tempdir().unwrap();
    let old = start(dir.path());
    // Signed in: without a credential it would only read as signed out.
    let cred = OAuthCredential {
        access_token: "at-test".into(),
        ..Default::default()
    };
    old.db
        .set_account_credential(&old.vault, "ag-1", &cred.to_secret(), None)
        .unwrap();
    old.db
        .set_account_status("ag-1", "validation_required", Some("verify"))
        .unwrap();
    let s = restart(old, dir.path());
    let q = s.pool.quotas().get("ag-1").unwrap();
    assert!(q.validation_required && q.polled_at().is_none(), "{q:?}");
    poll_of(&s, "ag-1", passive());
    let r = send(&build_router(&s), get("/api/overview", &[])).await;
    let cap = &r.body["capacity"];
    let of = |list: &str, key: &str, id: &str| {
        let list = cap[list].as_array().unwrap();
        list.iter().find(|v| v[key] == id).unwrap().clone()
    };
    let ag = of("providers", "provider", "antigravity");
    assert_eq!(ag["unmetered_accounts"], 1, "{ag}");
    let a = of("accounts", "account_id", "ag-1");
    assert!(a["updated_at"].is_string(), "{a}");
}

/// A pass that waited over a minute for its turn still dates the reset by
/// the ledger, so a poll from just before it lifts nothing. The answer is
/// unclear because only then may a full reading settle a reset: were the lag
/// taken for a clock that is off, the reset would end 91 s ago, its 45 s
/// would be up 46 s ago, and the poll from 31 s ago would count.
#[tokio::test]
async fn a_pass_that_lags_a_minute_does_not_date_the_reset_early() {
    let dir = tempfile::tempdir().unwrap();
    let now = Utc::now();
    let ended = ago(now, 30);
    let before = ended - Duration::seconds(1);
    let s = restarted_after_a_reset(dir.path(), UNCLEAR, now, before, ended);
    assert_eq!(due_at(&s, ago(now, 61)).await, [""; 0]);
    assert!(held(&s));
}

/// An account restored for its flags alone: out of routing, never polled,
/// and no release of its hold.
#[tokio::test]
async fn an_account_restored_without_a_reading_was_never_polled() {
    let dir = tempfile::tempdir().unwrap();
    let now = Utc::now();
    let old = start(dir.path());
    old.db
        .set_account_status("cc-reset", "needs_signin", Some("rejected"))
        .unwrap();
    // The verification latch, on a status a poll error rewrote.
    old.db
        .set_account_meta("ag-1", META_VALIDATION_OBSERVED, &now.to_rfc3339())
        .unwrap();
    reset_spent(&old, REDEEMED, ago(now, 30));
    let s = restart_at(old, dir.path(), now);
    assert!(s.pool.quotas().get("cc-reset").unwrap().needs_signin);
    assert!(s.pool.quotas().get("ag-1").unwrap().validation_required);
    assert!(held(&s));
    latch_validation_required(&s.pool, &s.db, "cc-reset", CC, "verify", s.pool.now()).unwrap();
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
    polled(&s, settling());
    assert!(!held(&s));
    assert!(!s.pool.quotas().get("cc-reset").unwrap().needs_signin);
}

/// The portal shows when the stored quota was read, not when the router
/// started.
#[tokio::test]
async fn restored_quota_shows_its_real_age() {
    let dir = tempfile::tempdir().unwrap();
    let old = start(dir.path());
    let read_at = ago(Utc::now(), 3600);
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

// ------------------------------------------------ on a running router

/// A poll of `id` sent at `sent_at` that answered only now.
fn polled_at(s: &Services, id: &str, buckets: Vec<QuotaBucket>, sent_at: DateTime<Utc>) {
    let cfg = s.config.current();
    let r = PollResult {
        buckets,
        ..Default::default()
    };
    apply_poll_result_at(&s.pool, &s.db, cfg.account(id).unwrap(), &r, Some(sent_at)).unwrap();
}

/// A router that polled both accounts itself (`cc-reset` reported
/// `windows`), then spent a reset on `cc-reset` that ended just now.
fn running_after_a_reset(
    dir: &Path,
    status: RedemptionStatus,
    windows: Vec<QuotaBucket>,
) -> (Services, DateTime<Utc>) {
    let ended = Utc::now();
    let s = running_since(dir, system_clock(), status, windows, ended);
    (s, ended)
}

/// The same on `clock`, with the reset ended at `ended`.
fn running_since(
    dir: &Path,
    clock: SharedClock,
    status: RedemptionStatus,
    windows: Vec<QuotaBucket>,
    ended: DateTime<Utc>,
) -> Services {
    let s = start_at(dir, clock);
    let read_at = ended - Duration::seconds(60);
    polled_at(&s, "cc-reset", windows, read_at);
    polled_at(&s, "cc-banked", spent_week(50), read_at);
    a_pool_that_ran_out(&s, read_at);
    reset_spent(&s, status, ended);
    s
}

fn window(utilization: f64, hours: i64) -> Option<WindowStatus> {
    Some(WindowStatus {
        utilization,
        reset: Some(Utc::now() + Duration::hours(hours)),
    })
}

/// Response headers that report the given windows.
fn headers(five_hour: Option<WindowStatus>, seven_day: Option<WindowStatus>) -> UnifiedRateLimit {
    UnifiedRateLimit {
        status: Some("allowed".into()),
        five_hour,
        seven_day,
        ..Default::default()
    }
}

#[tokio::test]
async fn a_poll_sent_before_the_reset_never_releases_the_hold() {
    for status in [REDEEMED, UNCLEAR] {
        let dir = tempfile::tempdir().unwrap();
        let (s, ended) = running_after_a_reset(dir.path(), status, spent_week(100));
        assert!(held(&s), "{status:?}");
        let before = ended - Duration::seconds(1);
        for old in [spent_week(100), settling()] {
            polled_at(&s, "cc-reset", old, before);
            assert_eq!(due(&s).await, [""; 0], "{status:?}");
            assert!(held(&s), "{status:?}");
        }
        polled_at(&s, "cc-reset", settling(), Utc::now());
        assert!(!held(&s), "{status:?}");
        let spent = due_once_settled(&s).await;
        assert_eq!(spent, ["cc-banked:reset"], "{status:?}");
    }
}

#[tokio::test]
async fn nor_do_the_headers_of_a_request_sent_before_it() {
    for status in [REDEEMED, UNCLEAR] {
        let dir = tempfile::tempdir().unwrap();
        let (s, ended) = running_after_a_reset(dir.path(), status, spent_week(100));
        let both = |week| headers(window(0.0, 3), window(week, 100));
        let settles = settling()[1].used_pct / 100.0;
        for old in [1.0, settles] {
            answered_to(&s, both(old), ended - Duration::seconds(1));
            assert_eq!(due(&s).await, [""; 0], "{status:?}");
            assert!(held(&s), "{status:?}");
        }
        answered(&s, both(settles));
        assert!(!held(&s), "{status:?}");
        let spent = due_once_settled(&s).await;
        assert_eq!(spent, ["cc-banked:reset"], "{status:?}");
    }
}

/// A refusal says its window is spent as of the request it answers.
#[tokio::test]
async fn nor_does_a_refusal_of_a_request_sent_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let fable = BucketKey::scoped(BucketKind::ScopedWeekly, "fable");
    let resets_at = Some(Utc::now() + Duration::hours(100));
    let only = vec![QuotaBucket::new(fable, 100.0, resets_at)];
    // Long enough ago for a full window to count.
    let ended = ago(Utc::now(), 60);
    let s = running_since(dir.path(), system_clock(), UNCLEAR, only, ended);
    let refused = || UnifiedRateLimit {
        status: Some("rejected".into()),
        representative_claim: Some("seven_day_fable".into()),
        ..Default::default()
    };
    answered_to(&s, refused(), ended - Duration::seconds(1));
    assert!(held(&s));
    answered(&s, refused());
    assert!(!held(&s));
}

/// The week still shows what it did before the reset.
#[tokio::test]
async fn an_update_that_leaves_the_week_unread_does_not_release_the_hold() {
    type Touch = fn(&Services);
    let cases: [(&str, Touch); 4] = [
        ("status only", |s| answered(s, headers(None, None))),
        ("5h only", |s| answered(s, headers(window(0.0, 3), None))),
        ("a flag", |s| {
            latch_validation_required(&s.pool, &s.db, "cc-reset", CC, "verify", s.pool.now())
                .unwrap();
        }),
        ("a passive poll", |s| poll_of(s, "cc-reset", passive())),
    ];
    let mut lifted = Vec::new();
    for (name, touch) in cases {
        for status in [REDEEMED, UNCLEAR] {
            let dir = tempfile::tempdir().unwrap();
            let (s, _) = running_after_a_reset(dir.path(), status, spent_week(100));
            assert!(held(&s), "{name} {status:?}");
            touch(&s);
            let spent = due(&s).await;
            if !held(&s) || !spent.is_empty() {
                lifted.push(format!("{name} {status:?}: spends {spent:?}"));
            }
        }
    }
    assert_eq!(lifted, [""; 0]);
}

/// A plan that reports the week alone is released by the week alone.
#[tokio::test]
async fn one_window_releases_an_account_that_has_only_one() {
    let week = || spent_week(100).split_off(1);
    let touches: [fn(&Services, Vec<QuotaBucket>); 2] = [
        |s, w| polled_at(s, "cc-reset", w, Utc::now()),
        |s, _| answered(s, headers(None, window(1.0, 100))),
    ];
    for touch in touches {
        let dir = tempfile::tempdir().unwrap();
        let ended = ago(Utc::now(), 60);
        let s = running_since(dir.path(), system_clock(), UNCLEAR, week(), ended);
        assert!(held(&s));
        touch(&s, week());
        assert!(!held(&s));
        assert_eq!(due(&s).await, ["cc-banked:reset"]);
    }
}

/// Right after a confirmed reset the provider may still report the numbers
/// from before it. That reading settles nothing; one with room does.
#[tokio::test]
async fn a_window_still_full_after_a_confirmed_reset_does_not_release_the_hold() {
    let dir = tempfile::tempdir().unwrap();
    let ended = Utc::now();
    let clock = Arc::new(ManualClock::new(ended));
    let s = running_since(dir.path(), clock.clone(), REDEEMED, spent_week(100), ended);
    let week_at = |used| {
        let mut windows = spent_week(100);
        windows[1].used_pct = used;
        windows
    };
    for (used, held_after) in [(100.0, true), (99.0, true), (98.9, false), (100.0, true)] {
        clock.advance(Duration::seconds(1));
        polled_at(&s, "cc-reset", week_at(used), clock.now());
        assert_eq!(held(&s), held_after, "{used}%");
    }
    let at = |secs| ended + Duration::seconds(RECHECK_FLOOR_SECS + secs);
    assert_eq!(due_at(&s, at(-1)).await, [""; 0]);
    assert_eq!(due_at(&s, at(1)).await, ["cc-banked:reset"]);
}

#[tokio::test]
async fn the_hold_of_a_running_account_ends_at_its_time_limit() {
    // The last poll was sent before the reset ended.
    let limit = UNCLEAR_HOLD_MAX_SECS;
    for status in [REDEEMED, UNCLEAR] {
        let dir = tempfile::tempdir().unwrap();
        let (s, ended) = running_after_a_reset(dir.path(), status, spent_week(100));
        polled_at(&s, "cc-reset", spent_week(100), ended);
        assert_eq!(due(&s).await, [""; 0], "{status:?}");
        let at = |secs| ended + Duration::seconds(secs);
        assert_eq!(due_at(&s, at(limit - 1)).await, [""; 0], "{status:?}");
        let spent = due_at(&s, at(limit + 1)).await;
        assert_eq!(spent, ["cc-banked:reset"], "{status:?}");
    }
}

/// The poll is stored with the time it was sent, so a restart holds too.
#[tokio::test]
async fn a_late_poll_does_not_release_the_hold_after_a_restart_either() {
    let dir = tempfile::tempdir().unwrap();
    let (old, ended) = running_after_a_reset(dir.path(), REDEEMED, spent_week(100));
    let before = ended - Duration::seconds(1);
    polled_at(&old, "cc-reset", spent_week(100), before);
    let s = restart(old, dir.path());
    for b in &s.pool.quotas().get("cc-reset").unwrap().buckets {
        assert_eq!(b.stored_at, Some(before), "{}", b.key);
    }
    assert!(held(&s));
    assert_eq!(due(&s).await, [""; 0]);
}

/// See [`restarted_during_a_reset`].
struct CutOff {
    router: Services,
    /// The start fell between these two times. How long it took is no
    /// matter: what must still hold is counted from the first, what must be
    /// over from the second.
    before: DateTime<Utc>,
    after: DateTime<Utc>,
    /// Stopped at `after`.
    clock: Arc<ManualClock>,
}

/// A router that sent a reset, was cut off before it knew how it ended
/// (`status`) and was started again `sent_ago` seconds after sending it; the
/// last poll it stored was sent `read_ago` seconds before that start.
fn restarted_during_a_reset(
    dir: &Path,
    status: RedemptionStatus,
    read_ago: i64,
    sent_ago: i64,
) -> CutOff {
    let old = start(dir);
    a_pool_that_ran_out(&old, ago(Utc::now(), sent_ago + 30));
    // From here on the ledger's age counts, by the real time.
    let before = Utc::now();
    store(&old, "cc-reset", &spent_week(100), ago(before, read_ago));
    reset_spent(&old, status, ago(before, sent_ago));
    old.db.release_lock();
    let clock = Arc::new(ManualClock::new(before));
    let router = start_at(dir, clock.clone());
    let after = Utc::now();
    clock.set(after);
    CutOff {
        router,
        before,
        after,
        clock,
    }
}

/// The router stopped in the middle of a reset: nobody knows whether it went
/// through, or when. A poll stored during the call tells nothing.
#[tokio::test]
async fn a_reset_cut_off_by_a_restart_holds_as_unclear_from_the_restart() {
    let unclear = |s: &Services| {
        let input = s.control.calibrated_input(None).unwrap();
        input.awaiting_recheck.get("cc-reset").map(|h| h.unclear)
    };
    for status in [RedemptionStatus::InFlight, RedemptionStatus::Pending] {
        let dir = tempfile::tempdir().unwrap();
        let s = restarted_during_a_reset(dir.path(), status, 20, 30).router;
        assert_eq!(due(&s).await, [""; 0], "{status:?}");
        assert_eq!(unclear(&s), Some(true), "{status:?}");
        polled_at(&s, "cc-reset", settling(), s.pool.now());
        assert_eq!(unclear(&s), None, "{status:?}");
        assert_eq!(
            due_once_settled(&s).await,
            ["cc-banked:reset"],
            "{status:?}"
        );

        // Started 14 minutes ago: held for 15 from the restart. Longer ago
        // than that, it holds nothing.
        let dir = tempfile::tempdir().unwrap();
        let r = restarted_during_a_reset(dir.path(), status, 20, 14 * 60);
        let s = r.router;
        assert_eq!(due(&s).await, [""; 0], "{status:?}");
        let limit = |secs| Duration::seconds(UNCLEAR_HOLD_MAX_SECS + secs);
        assert_eq!(due_at(&s, r.before + limit(-60)).await, [""; 0]);
        assert_eq!(due_at(&s, r.after + limit(1)).await, ["cc-banked:reset"]);
        let dir = tempfile::tempdir().unwrap();
        let sent_ago = UNCLEAR_HOLD_MAX_SECS + 1;
        let s = restarted_during_a_reset(dir.path(), status, 20, sent_ago).router;
        assert_eq!(unclear(&s), None, "{status:?}");
    }
}

// ------------------------------------------------ answers that come late

/// Like [`spent_week`], with a Fable week too.
fn with_fable(week: f64, fable: f64) -> Vec<QuotaBucket> {
    let mut windows = spent_week(100);
    windows[1].used_pct = week;
    let key = BucketKey::scoped(BucketKind::ScopedWeekly, "fable");
    let resets_at = Some(Utc::now() + Duration::hours(100));
    windows.push(QuotaBucket::new(key, fable, resets_at));
    windows
}

fn refused(claim: &str) -> UnifiedRateLimit {
    UnifiedRateLimit {
        status: Some("rejected".into()),
        representative_claim: Some(claim.into()),
        ..headers(window(0.0, 3), window(1.0, 100))
    }
}

/// What the account's windows show, live and stored.
fn used(s: &Services) -> [Vec<(String, f64)>; 2] {
    let of = |buckets: Vec<QuotaBucket>| {
        let mut v: Vec<_> = buckets
            .iter()
            .map(|b| (b.key.to_string(), b.used_pct))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    };
    [
        of(s.pool.quotas().get("cc-reset").unwrap().buckets),
        of(s.db.load_buckets("cc-reset").unwrap()),
    ]
}

/// The poll right after the reset read the new numbers. An answer to a
/// request from before the reset comes only now: it changes nothing, so no
/// second reset is spent on it once the hold is over.
#[tokio::test]
async fn an_older_answer_never_replaces_a_newer_reading() {
    type Late = fn(&Services, DateTime<Utc>);
    let cases: [(&str, Late); 3] = [
        ("poll", |s, at| {
            polled_at(s, "cc-reset", with_fable(100.0, 100.0), at)
        }),
        ("headers", |s, at| {
            answered_to(s, headers(window(1.0, 3), window(1.0, 100)), at)
        }),
        ("scoped refusal", |s, at| {
            let rl = UnifiedRateLimit {
                five_hour: None,
                seven_day: None,
                ..refused("seven_day_fable")
            };
            answered_to(s, rl, at)
        }),
    ];
    let mut wrong = Vec::new();
    for (name, late) in cases {
        let dir = tempfile::tempdir().unwrap();
        let before = with_fable(100.0, 100.0);
        let (s, ended) = running_after_a_reset(dir.path(), REDEEMED, before.clone());
        polled_at(&s, "cc-banked", before, ago(ended, 60));
        bank_a_reset(&s);
        for h in 1..=167 {
            s.db.record_usage(&UsageRecord {
                ts: Utc::now() - Duration::hours(h),
                model: "claude-fable-5-2".into(),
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
        assert!(held(&s), "{name}");
        polled_at(&s, "cc-reset", with_fable(5.0, 5.0), Utc::now());
        assert!(!held(&s), "{name}");
        let fresh = used(&s);
        late(&s, ended - Duration::seconds(5));
        let past = ended + Duration::seconds(RECHECK_FLOOR_SECS + 1);
        let spent = due_at(&s, past).await;
        if used(&s) != fresh || held(&s) || !spent.is_empty() {
            wrong.push(format!("{name}: {:?}, spends {spent:?}", used(&s)));
        }
    }
    assert_eq!(wrong, [""; 0]);
}

/// The newest poll no longer reported the Fable window: one sent earlier
/// does not bring it back, and still updates what was read before it.
#[tokio::test]
async fn an_older_poll_does_not_bring_back_a_dropped_window() {
    let dir = tempfile::tempdir().unwrap();
    let s = start(dir.path());
    let now = Utc::now();
    polled_at(&s, "cc-reset", with_fable(10.0, 100.0), ago(now, 60));
    let mut newest = spent_week(100);
    newest[1].used_pct = 20.0;
    polled_at(&s, "cc-reset", newest, ago(now, 10));
    let after = used(&s);
    assert_eq!(after[0].len(), 2);
    polled_at(&s, "cc-reset", with_fable(15.0, 100.0), ago(now, 30));
    assert_eq!(used(&s), after);
}

/// A request sent before the reset is refused only once the account was read
/// again: the account stays free, and no reset goes for it. One sent after
/// that reading says something new.
#[tokio::test]
async fn a_late_refusal_does_not_lock_a_freshly_reset_account() {
    let dir = tempfile::tempdir().unwrap();
    let (s, ended) = running_after_a_reset(dir.path(), REDEEMED, spent_week(100));
    assert!(held(&s));
    polled_at(&s, "cc-reset", settling(), Utc::now());
    let refuse = |sent_at| {
        let cfg = s.config.current();
        let account = cfg.account("cc-reset").unwrap();
        RateLimitApplier::new().apply_detailed(&s.pool, account, &refused("seven_day"), sent_at);
        s.pool.locks().get("acct:cc-reset", Utc::now()).is_some()
    };
    assert!(!refuse(ended - Duration::seconds(5)));
    assert_eq!(due(&s).await, [""; 0]);
    assert!(refuse(Utc::now()));
}

/// The views reuse their plan while nothing changed. A lock that goes ends
/// the hold it kept, without a write: they plan again.
#[tokio::test]
async fn a_lock_that_goes_ends_the_hold_in_the_views() {
    let dir = tempfile::tempdir().unwrap();
    // The clock stands still: neither the hold nor a kept plan runs out.
    let ended = Utc::now();
    let now = ended + Duration::seconds(1);
    let clock = Arc::new(ManualClock::new(now));
    let s = running_since(dir.path(), clock, REDEEMED, spent_week(100), ended);
    polled_at(&s, "cc-reset", settling(), now);
    s.pool.observe_rejection(
        "acct:cc-reset",
        LockKind::Hard,
        Some(Duration::hours(1)),
        None,
        "unified rate limit rejected",
    );
    // The first look takes the reset in from the ledger.
    assert!(held(&s));
    let waits = async || {
        let plan = s.control.cached_plan(PlanKey::PLAN).await.unwrap();
        plan.input.awaiting_recheck.contains_key("cc-reset")
    };
    assert!(waits().await);
    let passes = s.control.plan_cache.computes();
    assert!(waits().await);
    assert_eq!(s.control.plan_cache.computes(), passes, "reused");
    s.pool.locks().clear("acct:cc-reset");
    assert!(!waits().await);
}

// ------------------------------------------------ a reset nobody here saw end

/// What the listeners were told so far.
fn told(rx: &mut tokio::sync::broadcast::Receiver<pill_router_planner::ResetEnded>) -> Vec<String> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .map(|r| r.account_id)
        .collect()
}

/// Another process (a draining router) resets the account by hand after this
/// one read the ledger.
#[tokio::test]
async fn a_reset_another_process_makes_is_held_and_announced_once() {
    for (status, held_after) in [
        (REDEEMED, true),
        (UNCLEAR, true),
        (RedemptionStatus::Rejected, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let s = start(dir.path());
        let now = Utc::now();
        polled_at(&s, "cc-reset", settling(), ago(now, 60));
        polled_at(&s, "cc-banked", spent_week(50), ago(now, 60));
        a_pool_that_ran_out(&s, ago(now, 60));
        let mut rx = s.scheduler.resets();
        assert_eq!(due(&s).await, [""; 0], "nothing is out yet");
        polled_at(&s, "cc-reset", spent_week(100), ago(now, 50));

        let id = "rdm_cc-reset:other_1";
        s.db.insert_redemption(id, "cc-reset:other", "cc-reset", "manual")
            .unwrap();
        s.db.update_redemption(id, RedemptionStatus::InFlight, "")
            .unwrap();
        assert!(held(&s), "{status:?}");
        assert_eq!(due(&s).await, [""; 0], "{status:?}");
        assert_eq!(told(&mut rx), ["cc-reset"], "{status:?}: once");

        s.db.update_redemption(id, status, "").unwrap();
        assert_eq!(held(&s), held_after, "{status:?}");
        if held_after {
            assert_eq!(due(&s).await, [""; 0], "{status:?}");
            assert_eq!(due(&s).await, [""; 0], "{status:?}");
            assert_eq!(told(&mut rx), ["cc-reset"], "{status:?}: once");
            // Whoever listens next, after a failed hot swap, is told again.
            let mut next = s.scheduler.resets();
            assert!(held(&s) && held(&s), "{status:?}");
            assert_eq!(told(&mut next), ["cc-reset"], "{status:?}");
        } else {
            assert_eq!(told(&mut rx), [""; 0], "{status:?}");
            assert_eq!(due(&s).await, ["cc-banked:reset"], "{status:?}");
        }
    }
}

/// An unclear reset is sent once more and refused: that says nothing about
/// the first try, which may have gone through.
#[tokio::test]
async fn a_refused_retry_does_not_lift_the_hold_of_the_first_try() {
    let dir = tempfile::tempdir().unwrap();
    let s = start(dir.path());
    polled_at(&s, "cc-reset", spent_week(100), ago(Utc::now(), 60));
    let id = "rdm_cc-reset:other_1";
    s.db.insert_redemption(id, "cc-reset:other", "cc-reset", "manual")
        .unwrap();
    let becomes = |status| s.db.update_redemption(id, status, "").unwrap();
    for status in [
        RedemptionStatus::InFlight,
        UNCLEAR,
        RedemptionStatus::InFlight,
    ] {
        becomes(status);
        assert!(held(&s), "{status:?}");
    }
    becomes(RedemptionStatus::Rejected);
    assert!(held(&s));
}

/// The last of an account's resets to change counts, whichever was started
/// last.
#[tokio::test]
async fn the_newest_reset_of_an_account_is_the_last_to_change() {
    let dir = tempfile::tempdir().unwrap();
    let s = start(dir.path());
    let reset = |grant: &str, created, updated, status: RedemptionStatus| {
        let id = format!("rdm_{grant}_1");
        s.db.insert_redemption(&id, grant, "cc-reset", "manual")
            .unwrap();
        s.db.update_redemption(&id, status, "").unwrap();
        let at = |t: DateTime<Utc>| t.to_rfc3339();
        s.db.with(|c| {
            c.execute(
                "UPDATE redemptions SET created_at=?1, updated_at=?2 WHERE request_id=?3",
                [at(created), at(updated), id.clone()],
            )
        })
        .unwrap();
    };
    let now = Utc::now();
    reset("cc-reset:first", ago(now, 100), ago(now, 10), REDEEMED);
    reset("cc-reset:second", ago(now, 90), ago(now, 80), REDEEMED);
    polled_at(&s, "cc-reset", settling(), ago(now, 40));
    assert!(held(&s));
}

// ------------------------------------------------ after an unclear answer

/// A router started again on a clock stopped at `now`, 60 s after a reset
/// that got an unclear answer.
fn unclear_a_minute_ago(dir: &Path, now: DateTime<Utc>) -> Services {
    unclear_a_minute_before(dir, &Arc::new(ManualClock::new(now)))
}

/// The same on `clock`, for a test that moves it on.
fn unclear_a_minute_before(dir: &Path, clock: &Arc<ManualClock>) -> Services {
    let now = clock.now();
    let old = start(dir);
    a_pool_that_ran_out(&old, ago(now, 120));
    reset_spent(&old, UNCLEAR, ago(now, 60));
    old.db.release_lock();
    start_at(dir, clock.clone())
}

/// The provider may show the reset late: numbers that still read full count
/// only 45 s after the attempt ended, ones with room at once.
#[tokio::test]
async fn a_full_reading_soon_after_an_unclear_answer_settles_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let now = Utc::now();
    let s = unclear_a_minute_ago(dir.path(), now);
    let after = |secs: i64| ago(now, 60 - secs);
    for secs in [5, 20, 44] {
        polled_at(&s, "cc-reset", spent_week(100), after(secs));
        assert!(held(&s), "+{secs}s");
        assert_eq!(due(&s).await, [""; 0], "+{secs}s");
    }
    polled_at(&s, "cc-reset", spent_week(100), after(50));
    assert!(!held(&s));
    assert_eq!(due(&s).await, ["cc-banked:reset"]);

    let dir = tempfile::tempdir().unwrap();
    let s = unclear_a_minute_ago(dir.path(), now);
    assert!(held(&s));
    polled_at(&s, "cc-reset", settling(), after(5));
    assert!(!held(&s));
}

/// A locked account that still reads full settles it like an unlocked one.
#[tokio::test]
async fn a_locked_account_that_reads_full_settles_an_unclear_answer_after_45_s() {
    let dir = tempfile::tempdir().unwrap();
    let now = Utc::now();
    let s = unclear_a_minute_ago(dir.path(), now);
    answered_to(&s, refused("seven_day"), ago(now, 120));
    for (secs, held_after) in [(5, true), (20, true), (40, true), (50, false)] {
        polled_at(&s, "cc-reset", spent_week(100), ago(now, 60 - secs));
        assert_eq!(held(&s), held_after, "+{secs}s");
        let spent: &[&str] = if held_after {
            &[]
        } else {
            &["cc-banked:reset"]
        };
        assert_eq!(due(&s).await, spent, "+{secs}s");
    }
    assert!(s.pool.locks().get("acct:cc-reset", s.pool.now()).is_some());
}

/// The first two tries read full. While the third is out, a request from
/// before the reset is refused and locks the account; then the try reads
/// room. The reset went through: the lock is no reason for another one, and
/// the next try clears it.
#[tokio::test]
async fn a_lock_on_an_account_with_room_never_settles_an_unclear_answer() {
    let locked = |s: &Services| s.pool.locks().get("acct:cc-reset", s.pool.now()).is_some();
    let dir = tempfile::tempdir().unwrap();
    let now = Utc::now();
    let clock = Arc::new(ManualClock::new(now));
    let s = unclear_a_minute_before(dir.path(), &clock);
    for secs in [5, 20] {
        polled_at(&s, "cc-reset", spent_week(100), ago(now, 60 - secs));
    }
    answered_to(&s, refused("seven_day"), ago(now, 90));
    polled_at(&s, "cc-reset", settling(), ago(now, 10));
    assert!(locked(&s));
    assert!(held(&s));
    assert_eq!(due(&s).await, [""; 0]);
    let quota = s.pool.quotas().get("cc-reset");
    let locks = s.control.hard_account_locks();
    let awaits = |now| {
        s.scheduler
            .awaits_recheck("cc-reset", quota.as_ref(), &locks, now)
    };
    assert!(awaits(now), "the next try goes");
    // Without one, the limit still ends it, 15 min after the reset.
    let limit = |secs| ago(now, 60) + Duration::seconds(UNCLEAR_HOLD_MAX_SECS + secs);
    assert!(awaits(limit(-5)) && !awaits(limit(5)));
    // Sent after the lock was set, not at the same instant.
    clock.advance(Duration::seconds(1));
    polled_at(&s, "cc-reset", settling(), clock.now());
    assert!(!locked(&s) && !held(&s));
    assert_eq!(due(&s).await, [""; 0]);
}

/// The reset went through but does not clear the Fable week, and a request
/// from before it is refused late. The lock is no reason for another reset,
/// and the next poll clears it.
#[tokio::test]
async fn a_full_model_week_never_settles_an_unclear_answer_on_a_locked_account() {
    let locked = |s: &Services| s.pool.locks().get("acct:cc-reset", s.pool.now()).is_some();
    let dir = tempfile::tempdir().unwrap();
    let now = Utc::now();
    let clock = Arc::new(ManualClock::new(now));
    let s = unclear_a_minute_before(dir.path(), &clock);
    answered_to(&s, refused("seven_day"), ago(now, 90));
    polled_at(&s, "cc-reset", with_fable(0.0, 100.0), ago(now, 10));
    assert!(locked(&s) && held(&s));
    assert_eq!(due(&s).await, [""; 0]);
    // Sent after the lock was set, not at the same instant.
    clock.advance(Duration::seconds(1));
    polled_at(&s, "cc-reset", with_fable(0.0, 100.0), clock.now());
    assert!(!locked(&s) && !held(&s));
    assert_eq!(due(&s).await, [""; 0]);
}

/// The planner and the polls go by the same number: a week a poll keeps the
/// lock at settles an unclear answer, any other leaves it to the next poll,
/// which lifts the lock.
#[tokio::test]
async fn a_lock_a_poll_keeps_settles_an_unclear_answer_and_one_it_lifts_does_not() {
    let locked = |s: &Services| s.pool.locks().get("acct:cc-reset", s.pool.now()).is_some();
    for (week, keeps) in [(98.5, true), (98.0, true), (97.9, false)] {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let clock = Arc::new(ManualClock::new(now));
        let s = unclear_a_minute_before(dir.path(), &clock);
        answered_to(&s, refused("seven_day"), ago(now, 90));
        polled_at(&s, "cc-reset", with_fable(week, 0.0), ago(now, 60 - 40));
        assert!(locked(&s) && held(&s), "{week}%: too soon");
        polled_at(&s, "cc-reset", with_fable(week, 0.0), ago(now, 60 - 50));
        assert!(locked(&s), "{week}%: refused after that poll was sent");
        assert_eq!(held(&s), !keeps, "{week}%");
        // Sent after the lock was set, not at the same instant.
        clock.advance(Duration::seconds(1));
        polled_at(&s, "cc-reset", with_fable(week, 0.0), clock.now());
        assert_eq!(locked(&s), keeps, "{week}%");
        let spent: &[&str] = if keeps { &["cc-banked:reset"] } else { &[] };
        assert_eq!(due(&s).await, spent, "{week}%");
    }
}

/// The router stopped during the call, which may run on for 5 minutes. A
/// full reading counts 45 s after that, never sooner than after the restart.
#[tokio::test]
async fn a_full_reading_while_a_cut_off_reset_may_still_run_settles_nothing() {
    for (started_ago, settles_at) in [(20, 5 * 60 - 20 + 45), (14 * 60, 45)] {
        let dir = tempfile::tempdir().unwrap();
        let in_flight = RedemptionStatus::InFlight;
        let r = restarted_during_a_reset(dir.path(), in_flight, started_ago + 30, started_ago);
        let s = r.router;
        assert!(held(&s));
        for (from, secs, held_after) in [
            (r.before, 1, true),
            (r.before, settles_at - 5, true),
            (r.after, settles_at + 5, false),
        ] {
            r.clock.set(from + Duration::seconds(secs));
            polled_at(&s, "cc-reset", spent_week(100), r.clock.now());
            assert_eq!(held(&s), held_after, "started {started_ago}s ago, +{secs}s");
        }
    }
}
