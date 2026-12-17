//! Account health monitor: the Dec 16 fixture (seats that never served, a
//! seat that served and then died, then a whole drained Workspace domain),
//! recovery, probes (auto, re-check backoff, daily cap, disabled accounts)
//! and `enforce = false`.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;

use pill_router_acp::account_identity::META_WORKSPACE_DOMAIN;
use pill_router_acp::health::{HealthMonitor, ProbeRefusal, Prober, TRIGGER_MANUAL};
use pill_router_core::account_health::{HealthReason, HealthState, ProbeErrorClass, ProbeResult};
use pill_router_core::config::RouterConfig;
use pill_router_core::events::{ActivityEventKind, ActivityQuery};
use pill_router_core::routing::ModelPoolRouter;
use pill_router_core::usage_study::{LedgerKind, NewLedgerEntry, SOURCE_GRANT};
use pill_router_core::{
    AccountConfig, ConfigStore, Database, ManualClock, MasterKey, SecretString,
    SubscriptionProvider, Vault,
};

const WS: &str = "ws-gemini-teams-premium-tier";
/// The drained tenant, and two healthy ones of the same plan.
const DRAINED: &str = "tenant-a.example";
const JUNO: &str = "tenant-b.example";
const FUND: &str = "tenant-c.example";

fn at(hhmm: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&format!("2026-12-16T{hhmm}:00Z"))
        .unwrap()
        .with_timezone(&Utc)
}

/// Scripted probe results (a pass when the script runs out); records each
/// call.
#[derive(Default)]
struct FakeProber {
    script: Mutex<VecDeque<bool>>,
    calls: Mutex<Vec<(String, bool)>>,
    unsupported: Option<SubscriptionProvider>,
}

#[async_trait]
impl Prober for FakeProber {
    fn supports(&self, p: SubscriptionProvider) -> bool {
        self.unsupported != Some(p)
    }

    async fn probe(
        &self,
        account: &AccountConfig,
        model: Option<String>,
        _timeout: std::time::Duration,
    ) -> ProbeResult {
        self.calls
            .lock()
            .push((account.id.clone(), account.enabled));
        let pass = self.script.lock().pop_front().unwrap_or(true);
        let now = Utc::now();
        if pass {
            ProbeResult::passed(now, 800, model)
        } else {
            ProbeResult::failed(now, "429 RESOURCE_EXHAUSTED: QUOTA_EXHAUSTED", 300, model)
        }
    }
}

struct Fx {
    db: Database,
    pool: Arc<ModelPoolRouter>,
    clock: ManualClock,
    config: ConfigStore,
    prober: Arc<FakeProber>,
    monitor: Arc<HealthMonitor>,
    seq: Mutex<u64>,
}

fn account(id: &str, provider: SubscriptionProvider, plan: &str) -> AccountConfig {
    AccountConfig {
        id: id.into(),
        provider,
        label: id.to_uppercase(),
        enabled: true,
        http_oauth_enabled: false,
        plan_tier: plan.into(),
        priority: 0,
        weight: 1,
    }
}

fn fixture(
    accounts: Vec<(AccountConfig, Option<&str>)>,
    tweak: impl FnOnce(&mut RouterConfig),
) -> Fx {
    let db = Database::open_in_memory().unwrap();
    let vault = Vault::new(MasterKey::generate());
    let mut cfg = RouterConfig::default();
    for (a, domain) in &accounts {
        db.upsert_account(&a.id, a.provider, &a.label, "active")
            .unwrap();
        db.set_account_credential(&vault, &a.id, &SecretString::new("cred"), None)
            .unwrap();
        if let Some(d) = domain {
            db.set_account_meta(&a.id, META_WORKSPACE_DOMAIN, d)
                .unwrap();
        }
        cfg.accounts.push(a.clone());
    }
    tweak(&mut cfg);
    let config = ConfigStore::new(cfg, None).unwrap();
    let clock = ManualClock::new(at("00:00"));
    let pool = Arc::new(ModelPoolRouter::new(Arc::new(clock.clone())));
    let prober = Arc::new(FakeProber::default());
    let monitor = Arc::new(HealthMonitor::new(
        config.clone(),
        db.clone(),
        pool.clone(),
        prober.clone(),
    ));
    Fx {
        db,
        pool,
        clock,
        config,
        prober,
        monitor,
        seq: Mutex::new(0),
    }
}

impl Fx {
    fn lease_id(&self) -> String {
        let mut s = self.seq.lock();
        *s += 1;
        format!("lease{:06}", *s)
    }

    /// A lease at `t`, answered `outcome` (`None`: no report) `after` seconds
    /// later.
    fn lease(&self, account: &str, t: DateTime<Utc>, outcome: Option<&str>, after: i64) {
        let id = self.lease_id();
        let mut e = NewLedgerEntry::new(t, LedgerKind::Lease, SOURCE_GRANT, account);
        e.lease_id = Some(id.clone());
        e.model = Some("gemini-3-flash".into());
        self.db.insert_ledger_entry(&e).unwrap();
        if let Some(o) = outcome {
            let mut f = NewLedgerEntry::new(
                t + Duration::seconds(after),
                LedgerKind::Feedback,
                SOURCE_GRANT,
                account,
            );
            f.lease_id = Some(id);
            f.model = Some("gemini-3-flash".into());
            f.outcome = Some(o.into());
            self.db.insert_ledger_entry(&f).unwrap();
        }
    }

    /// `n` failing leases from `from`, one every `every` seconds.
    fn failing(&self, account: &str, from: DateTime<Utc>, n: i64, every: i64) {
        for i in 0..n {
            self.lease(
                account,
                from + Duration::seconds(i * every),
                Some("quota_exhausted"),
                3,
            );
        }
    }

    fn evaluate(&self, t: DateTime<Utc>) {
        self.clock.set(t);
        self.monitor.evaluate(t).unwrap();
    }

    fn state(&self, id: &str) -> (HealthState, Option<HealthReason>) {
        let r = self.db.account_health(id).unwrap().unwrap();
        (r.state, r.reason)
    }

    fn events(&self, id: &str) -> Vec<String> {
        self.db
            .query_activity_events(&ActivityQuery {
                limit: 100,
                kind: Some(ActivityEventKind::AccountHealth),
                account_id: Some(id.into()),
                ..Default::default()
            })
            .unwrap()
            .events
            .into_iter()
            .rev()
            .map(|e| e.summary)
            .collect()
    }
}

fn ws(id: &str) -> AccountConfig {
    account(id, SubscriptionProvider::Antigravity, WS)
}

/// The Dec 16 day, all times UTC:
/// - 02:00 seat p0 (tenant A) serves; 06:00 seat p6 (tenant A) serves.
/// - 08:00 five new tenant-A seats p1..p5 sign in. 08:00-11:00 their 1,309
///   leases all fail with QUOTA_EXHAUSTED within seconds; none serves.
/// - 10:00-17:00 p0's 24 leases all fail; p6 still serves at 12:00 and
///   14:00, then fails from 15:00.
/// - Tenants B and C (same plan), an Ultra personal account and a Claude
///   Code account serve all day.
fn dec16() -> Fx {
    let accounts = vec![
        (ws("ws-p0"), Some(DRAINED)),
        (ws("ws-p1"), Some(DRAINED)),
        (ws("ws-p2"), Some(DRAINED)),
        (ws("ws-p3"), Some(DRAINED)),
        (ws("ws-p4"), Some(DRAINED)),
        (ws("ws-p5"), Some(DRAINED)),
        (ws("ws-p6"), Some(DRAINED)),
        (ws("ws-j1"), Some(JUNO)),
        (ws("ws-f1"), Some(FUND)),
        (
            account(
                "ag-ultra",
                SubscriptionProvider::Antigravity,
                "g1-ultra-tier",
            ),
            None,
        ),
        (
            account("cc-1", SubscriptionProvider::ClaudeCode, "max_20x"),
            None,
        ),
    ];
    let fx = fixture(accounts, |_| {});
    fx.lease("ws-p0", at("02:00"), Some("ok"), 60);
    fx.lease("ws-p6", at("06:00"), Some("ok"), 60);
    // Every account is known before the new seats sign in.
    fx.evaluate(at("07:00"));
    for id in ["ws-p1", "ws-p2", "ws-p3", "ws-p4", "ws-p5"] {
        fx.monitor.start_epoch(id, at("08:00")).unwrap();
    }
    // 1,309 leases over three hours: 262 x 4 + 261.
    for (i, id) in ["ws-p1", "ws-p2", "ws-p3", "ws-p4", "ws-p5"]
        .iter()
        .enumerate()
    {
        let n = if i == 4 { 261 } else { 262 };
        fx.failing(id, at("08:00") + Duration::seconds(i as i64), n, 41);
    }
    fx.failing("ws-p0", at("10:00"), 24, 1050);
    fx.lease("ws-p6", at("12:00"), Some("ok"), 30);
    fx.lease("ws-p6", at("14:00"), Some("ok"), 30);
    fx.failing("ws-p6", at("15:00"), 8, 3000);
    for h in 0..23 {
        let t = at("00:00") + Duration::hours(h) + Duration::minutes(30);
        fx.lease("ws-j1", t, Some("ok"), 40);
        fx.lease("ws-f1", t, Some("ok"), 40);
        fx.lease("ag-ultra", t, Some("ok"), 40);
    }
    fx
}

#[test]
fn dec16_never_served_then_persistent_failure_then_tenant_drain() {
    let fx = dec16();
    let total: usize = ["ws-p1", "ws-p2", "ws-p3", "ws-p4", "ws-p5"]
        .iter()
        .map(|id| {
            fx.db
                .ledger_health_rows(id, at("00:00"), at("23:59"), 100_000)
                .unwrap()
                .iter()
                .filter(|r| r.entry.kind == LedgerKind::Lease)
                .count()
        })
        .sum();
    assert_eq!(total, 1309);

    // 11:30: the five new seats never served.
    fx.evaluate(at("11:30"));
    for id in ["ws-p1", "ws-p2", "ws-p3", "ws-p4", "ws-p5"] {
        assert_eq!(
            fx.state(id),
            (HealthState::Broken, Some(HealthReason::NeverServed)),
            "{id}"
        );
        let r = fx.db.account_health(id).unwrap().unwrap();
        assert_eq!(r.evidence.unwrap().succeeded, 0);
        assert!(r.evidence.unwrap().failed >= 10);
        // Excluded from routing like a hard lock.
        assert_eq!(
            fx.pool.health().excluded(id),
            Some(HealthReason::NeverServed)
        );
    }
    for id in ["ws-p0", "ws-p6", "ws-j1", "ws-f1", "ag-ultra", "cc-1"] {
        assert_eq!(fx.state(id), (HealthState::Healthy, None), "{id}");
    }

    // 17:30: p0 served once (02:00), then failed 24 times in 12 hours.
    // p6 still served at 14:00, so tenant A is not drained yet.
    fx.evaluate(at("17:30"));
    assert_eq!(
        fx.state("ws-p0"),
        (HealthState::Broken, Some(HealthReason::PersistentFailure))
    );
    assert_eq!(fx.state("ws-p6"), (HealthState::Healthy, None));
    assert_eq!(
        fx.state("ws-p1"),
        (HealthState::Broken, Some(HealthReason::NeverServed))
    );

    // 22:30: p6 has not served for six hours either: every tenant-A seat
    // is out while tenants B and C (same plan) serve.
    fx.evaluate(at("22:30"));
    for id in [
        "ws-p0", "ws-p1", "ws-p2", "ws-p3", "ws-p4", "ws-p5", "ws-p6",
    ] {
        assert_eq!(
            fx.state(id),
            (HealthState::Broken, Some(HealthReason::TenantDrain)),
            "{id}"
        );
        assert_eq!(
            fx.db.account_health(id).unwrap().unwrap().domain.as_deref(),
            Some(DRAINED)
        );
    }
    for id in ["ws-j1", "ws-f1", "ag-ultra", "cc-1"] {
        assert_eq!(fx.state(id), (HealthState::Healthy, None), "{id}");
        // Unchanged accounts log nothing.
        assert!(fx.events(id).is_empty(), "{id}");
    }

    // The domain is flagged once, not seven times.
    let (summary, attention) = fx.monitor.summary();
    assert_eq!(summary["counts"]["broken"], 7);
    assert_eq!(summary["counts"]["healthy"], 4);
    assert_eq!(summary["attention"], 7);
    let drained = summary["drained_domains"].as_array().unwrap();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0]["domain"], DRAINED);
    assert_eq!(drained[0]["accounts"].as_array().unwrap().len(), 7);
    let kinds: Vec<&str> = attention
        .iter()
        .map(|a| a["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["tenant_drain"]);

    // One activity event per state change.
    assert_eq!(
        fx.events("ws-p1"),
        vec![
            "WS-P1: broken (Never served)".to_string(),
            "WS-P1: broken (Whole domain out)".to_string(),
        ]
    );
    assert_eq!(
        fx.events("ws-p0"),
        vec![
            "WS-P0: broken (Stopped serving)".to_string(),
            "WS-P0: broken (Whole domain out)".to_string(),
        ]
    );
    // Re-evaluating changes nothing and logs nothing more.
    fx.evaluate(at("22:45"));
    assert_eq!(fx.events("ws-p1").len(), 2);

    // The API view: no email anywhere, the domain and counts are there.
    let acct = fx.config.current().account("ws-p1").cloned().unwrap();
    let v = fx.monitor.view(&acct);
    assert_eq!(v["state"], "broken");
    assert_eq!(v["reason"], "TENANT_DRAIN");
    assert_eq!(v["excluded"], true);
    assert_eq!(v["domain"], DRAINED);
    assert!(!v.to_string().contains('@'));
}

#[test]
fn the_first_real_success_heals_an_account() {
    let fx = dec16();
    fx.evaluate(at("22:30"));
    assert_eq!(fx.state("ws-p3").0, HealthState::Broken);
    // A real success (an `ok` about a lease) on one seat: healthy at once
    // for routing, stored by the next evaluation; the others stay broken.
    fx.lease("ws-p3", at("22:50"), Some("ok"), 20);
    fx.pool.health().note_success("ws-p3", at("22:51"));
    assert_eq!(fx.pool.health().excluded("ws-p3"), None);
    fx.evaluate(at("23:00"));
    assert_eq!(fx.state("ws-p3"), (HealthState::Healthy, None));
    // The domain is no longer wholly out: the other seats stay broken on
    // their own evidence (p4 never served, p0 stopped serving), and p6,
    // with nothing new against it, keeps its drain flag until a success or
    // a re-check clears it.
    assert_eq!(
        fx.state("ws-p4"),
        (HealthState::Broken, Some(HealthReason::NeverServed))
    );
    assert_eq!(
        fx.state("ws-p0"),
        (HealthState::Broken, Some(HealthReason::PersistentFailure))
    );
    assert_eq!(
        fx.state("ws-p6"),
        (HealthState::Broken, Some(HealthReason::TenantDrain))
    );
    assert_eq!(fx.events("ws-p3").last().unwrap(), "WS-P3: healthy again");
}

#[test]
fn enforce_false_only_flags() {
    let accounts = vec![(ws("ws-n1"), Some(DRAINED)), (ws("ws-ok"), Some(JUNO))];
    let fx = fixture(accounts, |c| c.health.enforce = false);
    fx.monitor.start_epoch("ws-n1", at("08:00")).unwrap();
    fx.failing("ws-n1", at("08:00"), 12, 30);
    fx.evaluate(at("09:00"));
    assert_eq!(
        fx.state("ws-n1"),
        (HealthState::Broken, Some(HealthReason::NeverServed))
    );
    assert_eq!(fx.pool.health().excluded("ws-n1"), None);
    assert_eq!(fx.pool.health().rank("ws-n1"), 0);
    let acct = fx.config.current().account("ws-n1").cloned().unwrap();
    let v = fx.monitor.view(&acct);
    assert_eq!(
        (v["enforced"].as_bool(), v["excluded"].as_bool()),
        (Some(false), Some(false))
    );
}

#[tokio::test]
async fn a_new_account_is_probed_once_and_verified() {
    let fx = fixture(vec![(ws("ws-new"), Some(JUNO))], |_| {});
    fx.monitor.start_epoch("ws-new", at("08:00")).unwrap();
    assert_eq!(fx.pool.health().state("ws-new"), HealthState::Unverified);
    fx.clock.set(at("08:01"));
    let due = fx.monitor.due_probes(at("08:01")).unwrap();
    assert_eq!(due, vec![("ws-new".to_string(), "auto")]);
    // Picked once: not again while it runs.
    assert!(fx.monitor.due_probes(at("08:02")).unwrap().is_empty());
    let (r, rec) = fx.monitor.probe_now("ws-new", "auto").await.unwrap();
    assert!(r.ok);
    assert_eq!(r.trigger.as_deref(), Some("auto"));
    assert_eq!((rec.state, rec.reason), (HealthState::Healthy, None));
    assert_eq!(fx.pool.health().state("ws-new"), HealthState::Healthy);
    assert!(fx.monitor.due_probes(at("09:00")).unwrap().is_empty());
}

#[tokio::test]
async fn broken_accounts_are_rechecked_with_backoff_and_a_daily_cap() {
    let fx = fixture(vec![(ws("ws-b"), Some(JUNO))], |_| {});
    fx.monitor.start_epoch("ws-b", at("00:10")).unwrap();
    // The auto probe after sign-in fails with a quota error: broken.
    fx.prober.script.lock().extend([false; 10]);
    let (r, rec) = fx.monitor.probe_now("ws-b", "auto").await.unwrap();
    assert_eq!(r.error_class, Some(ProbeErrorClass::Quota));
    assert_eq!(
        (rec.state, rec.reason),
        (HealthState::Broken, Some(HealthReason::ProbeFailed))
    );
    let first = rec.probe_due_at.unwrap();
    assert_eq!(first - r.at, Duration::hours(5));
    // Not due before then.
    assert!(
        fx.monitor
            .due_probes(first - Duration::minutes(1))
            .unwrap()
            .is_empty()
    );
    // Re-checks: 5h, then 10h, then daily.
    let mut gaps = Vec::new();
    let mut due = first;
    for _ in 0..3 {
        let picked = fx.monitor.due_probes(due).unwrap();
        assert_eq!(picked, vec![("ws-b".to_string(), "recheck")]);
        let (r, rec) = fx.monitor.probe_now("ws-b", "recheck").await.unwrap();
        assert_eq!(rec.state, HealthState::Broken);
        let next = rec.probe_due_at.unwrap();
        gaps.push((next - r.at).num_hours());
        due = next;
    }
    assert_eq!(gaps, vec![10, 24, 24]);

    // The daily cap: at most 4 automatic probes per UTC day.
    let fx = fixture(vec![(ws("ws-c"), Some(JUNO))], |c| {
        c.health.probe_backoff_hours = vec![1];
        c.health.probe_daily_cap = 4;
    });
    fx.monitor.start_epoch("ws-c", at("00:00")).unwrap();
    fx.prober.script.lock().extend([false; 20]);
    let mut picked = 0;
    for h in 0..12 {
        let t = at("00:05") + Duration::hours(h) + Duration::minutes(h * 2);
        for (id, trig) in fx.monitor.due_probes(t).unwrap() {
            picked += 1;
            fx.monitor.probe_now(&id, trig).await.unwrap();
            // Results land with the real clock: pin the next due to the
            // fixture's day so the loop stays inside it.
            let mut rec = fx.db.account_health(&id).unwrap().unwrap();
            rec.probe_due_at = Some(t + Duration::hours(1));
            fx.db.put_account_health(&rec).unwrap();
        }
    }
    assert_eq!(picked, 4);
    // The next UTC day it may probe again.
    assert_eq!(
        fx.monitor
            .due_probes(at("00:00") + Duration::days(1) + Duration::hours(1))
            .unwrap()
            .len(),
        1
    );
    // A manual probe is never capped.
    assert!(fx.monitor.probe_now("ws-c", TRIGGER_MANUAL).await.is_ok());
}

#[tokio::test]
async fn a_disabled_account_is_probed_only_on_demand_and_the_pool_stays_untouched() {
    let mut off = ws("ws-off");
    off.enabled = false;
    let fx = fixture(vec![(off, Some(JUNO))], |_| {});
    fx.monitor.start_epoch("ws-off", at("08:00")).unwrap();
    fx.evaluate(at("08:01"));
    // Never automatically.
    assert!(fx.monitor.due_probes(at("08:02")).unwrap().is_empty());
    assert!(fx.prober.calls.lock().is_empty());
    // On demand: it runs, on the disabled account.
    let (r, _) = fx
        .monitor
        .probe_now("ws-off", TRIGGER_MANUAL)
        .await
        .unwrap();
    assert!(r.ok);
    assert_eq!(r.trigger.as_deref(), Some("manual"));
    assert_eq!(*fx.prober.calls.lock(), vec![("ws-off".to_string(), false)]);
    // Nothing in the pool moved: no locks, no bindings, no usage, no
    // ledger rows, no routing state for the disabled account.
    let now = at("08:03");
    assert!(fx.pool.locks().snapshot_prefix("", now).is_empty());
    assert!(
        fx.pool
            .affinity()
            .warm_target_counts(now, Duration::hours(1))
            .is_empty()
    );
    assert!(
        fx.db
            .usage_between(at("00:00"), at("23:59"))
            .unwrap()
            .is_empty()
    );
    assert!(
        fx.db
            .ledger_entries(None, at("00:00"), at("23:59"))
            .unwrap()
            .is_empty()
    );
    // A later re-enable starts afresh (unverified, probed once).
    let rec = fx.db.account_health("ws-off").unwrap().unwrap();
    assert!(!rec.enabled);
}

#[tokio::test]
async fn unknown_and_unsupported_accounts_are_refused() {
    let mut fx = fixture(
        vec![(
            account("cc-x", SubscriptionProvider::ClaudeCode, "pro"),
            None,
        )],
        |_| {},
    );
    assert_eq!(
        fx.monitor
            .probe_now("nope", TRIGGER_MANUAL)
            .await
            .unwrap_err(),
        ProbeRefusal::UnknownAccount
    );
    let prober = Arc::new(FakeProber {
        unsupported: Some(SubscriptionProvider::ClaudeCode),
        ..Default::default()
    });
    fx.monitor = Arc::new(HealthMonitor::new(
        fx.config.clone(),
        fx.db.clone(),
        fx.pool.clone(),
        prober,
    ));
    assert_eq!(
        fx.monitor
            .probe_now("cc-x", TRIGGER_MANUAL)
            .await
            .unwrap_err(),
        ProbeRefusal::Unsupported(SubscriptionProvider::ClaudeCode)
    );
}

#[test]
fn a_reenabled_account_starts_a_new_epoch() {
    let mut a = ws("ws-r");
    a.enabled = false;
    let fx = fixture(vec![(a, Some(JUNO))], |_| {});
    fx.evaluate(at("08:00"));
    fx.config
        .update(|c| {
            c.accounts[0].enabled = true;
            Ok(())
        })
        .unwrap();
    fx.evaluate(at("09:00"));
    let rec = fx.db.account_health("ws-r").unwrap().unwrap();
    assert_eq!(rec.state, HealthState::Unverified);
    assert_eq!(rec.epoch_at, Some(at("09:00")));
    assert_eq!(rec.probe_due_at, Some(at("09:00")));
}
