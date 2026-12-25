//! Account health monitor: the Dec 16 fixture (seats that never served, a
//! seat that served and then died, then a whole drained Workspace domain),
//! a working fleet that must never be flagged, recovery by a real success or
//! a passing probe, probes (auto for Antigravity only, re-check backoff,
//! daily cap, a dropped manual request, disabled accounts, the plan's
//! models only) and `enforce = false`.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;

use pill_router_acp::account_identity::META_WORKSPACE_DOMAIN;
use pill_router_acp::health::{
    HealthMonitor, ProbeRefusal, Prober, TRIGGER_MANUAL, TRIGGER_RECHECK,
};
use pill_router_acp::{ModelFilter, ProbeModels};
use pill_router_core::account_health::{
    HealthReason, HealthRecord, HealthState, ProbeErrorClass, ProbeResult,
};
use pill_router_core::catalog::{DiscoveredEntry, DiscoveredSourceKind};
use pill_router_core::config::RouterConfig;
use pill_router_core::events::{ActivityEventKind, ActivityQuery};
use pill_router_core::routing::{ModelPoolRouter, ModelRoute, RouteTier, TierTarget};
use pill_router_core::usage_study::{LedgerKind, NewLedgerEntry, SOURCE_DATA_PLANE, SOURCE_GRANT};
use pill_router_core::{
    AccountConfig, ConfigStore, Database, ManualClock, MasterKey, SecretString,
    SubscriptionProvider, Vault,
};

#[path = "../../test_log.rs"]
mod test_log;

const WS: &str = "ws-gemini-teams-premium-tier";
/// The drained tenant, and two healthy ones of the same plan.
const TENANT_A: &str = "tenant-a.example";
const TENANT_B: &str = "tenant-b.example";
const TENANT_C: &str = "tenant-c.example";

fn at(hhmm: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&format!("2026-12-16T{hhmm}:00Z"))
        .unwrap()
        .with_timezone(&Utc)
}

/// Scripted probe results (a pass when the script runs out), each after
/// `delay`; records each call.
#[derive(Default)]
struct FakeProber {
    script: Mutex<VecDeque<bool>>,
    calls: Mutex<Vec<(String, bool, ProbeModels)>>,
    unsupported: Option<SubscriptionProvider>,
    delay_ms: u64,
    /// A failure's error text (default: a quota error).
    fail_text: Option<&'static str>,
    /// Every probe panics.
    probe_panics: bool,
    /// So does every question whether a provider can be probed.
    supports_panics: bool,
}

#[async_trait]
impl Prober for FakeProber {
    fn supports(&self, p: SubscriptionProvider) -> bool {
        assert!(!self.supports_panics, "{}", test_log::PANIC_TEXT);
        self.unsupported != Some(p)
    }

    async fn probe(
        &self,
        account: &AccountConfig,
        models: ProbeModels,
        _allow: ModelFilter,
        _timeout: std::time::Duration,
    ) -> ProbeResult {
        // The fake runs the first model it is given.
        let model = models.first().map(str::to_string);
        self.calls
            .lock()
            .push((account.id.clone(), account.enabled, models));
        if self.delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
        }
        if self.probe_panics {
            tokio::task::yield_now().await;
            panic!("{}", test_log::PANIC_TEXT);
        }
        let pass = self.script.lock().pop_front().unwrap_or(true);
        // The monitor stamps its own clock over this.
        let t = Utc::now();
        if pass {
            ProbeResult::passed(t, 800, model)
        } else {
            let text = self
                .fail_text
                .unwrap_or("429 RESOURCE_EXHAUSTED: QUOTA_EXHAUSTED");
            ProbeResult::failed(t, text, 300, model)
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

fn route(model: &str, provider: SubscriptionProvider) -> ModelRoute {
    ModelRoute {
        model: model.into(),
        aliases: Vec::new(),
        image_generation: false,
        efforts: Vec::new(),
        default_effort: None,
        speeds: Vec::new(),
        default_speed: None,
        input_modalities: None,
        tiers: vec![RouteTier {
            name: None,
            strategy: Default::default(),
            target: TierTarget::SubscriptionPool {
                provider,
                accounts: Vec::new(),
                harness_model: Some(model.into()),
            },
        }],
    }
}

fn fixture_with(
    accounts: Vec<(AccountConfig, Option<&str>)>,
    prober: FakeProber,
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
    cfg.models = vec![
        route("claude-sonnet-x", SubscriptionProvider::Antigravity),
        route("gemini-3-flash", SubscriptionProvider::Antigravity),
        route("claude-haiku-x", SubscriptionProvider::ClaudeCode),
    ];
    tweak(&mut cfg);
    let config = ConfigStore::new(cfg, None).unwrap();
    let clock = ManualClock::new(at("00:00"));
    let pool = Arc::new(ModelPoolRouter::new(Arc::new(clock.clone())));
    let prober = Arc::new(prober);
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

fn fixture(
    accounts: Vec<(AccountConfig, Option<&str>)>,
    tweak: impl FnOnce(&mut RouterConfig),
) -> Fx {
    fixture_with(accounts, FakeProber::default(), tweak)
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

    fn acct(&self, id: &str) -> AccountConfig {
        self.config.current().account(id).cloned().unwrap()
    }
}

fn ws(id: &str) -> AccountConfig {
    account(id, SubscriptionProvider::Antigravity, WS)
}

/// The Dec 16 day, all times UTC (the router was deployed and first
/// evaluated at 07:00):
/// - 02:00 seat p0 (tenant A) serves; 06:00 seat p6 (tenant A) serves.
/// - 08:00 five new tenant-A seats p1..p5 sign in. 08:00-11:00 their 1,309
///   leases all fail with QUOTA_EXHAUSTED within seconds; none serves.
/// - 10:00-17:00 p0's 24 leases all fail; p6 still serves at 12:00 and
///   14:00, then fails from 15:00.
/// - Tenants B and C (same plan, one seat each), an Ultra personal account
///   and a Claude Code account serve all day.
fn dec16() -> Fx {
    let accounts = vec![
        (ws("ws-p0"), Some(TENANT_A)),
        (ws("ws-p1"), Some(TENANT_A)),
        (ws("ws-p2"), Some(TENANT_A)),
        (ws("ws-p3"), Some(TENANT_A)),
        (ws("ws-p4"), Some(TENANT_A)),
        (ws("ws-p5"), Some(TENANT_A)),
        (ws("ws-p6"), Some(TENANT_A)),
        (ws("ws-b1"), Some(TENANT_B)),
        (ws("ws-c1"), Some(TENANT_C)),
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
    // Deploy: every account is first seen before the new seats sign in.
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
        fx.lease("ws-b1", t, Some("ok"), 40);
        fx.lease("ws-c1", t, Some("ok"), 40);
        fx.lease("ag-ultra", t, Some("ok"), 40);
    }
    fx
}

const TENANT_A_SEATS: [&str; 7] = [
    "ws-p0", "ws-p1", "ws-p2", "ws-p3", "ws-p4", "ws-p5", "ws-p6",
];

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
    for id in ["ws-p0", "ws-p6", "ws-b1", "ws-c1", "ag-ultra", "cc-1"] {
        assert_eq!(fx.state(id), (HealthState::Healthy, None), "{id}");
    }

    // 17:30: p0 served once (02:00), then failed 24 times since the
    // deploy. p6 still served at 14:00, so tenant A is not drained yet.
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

    // 22:30: p6 has not served for six hours and failed 6 times since:
    // every tenant-A seat is out while tenants B and C (same plan) serve.
    fx.evaluate(at("22:30"));
    for id in TENANT_A_SEATS {
        assert_eq!(
            fx.state(id),
            (HealthState::Broken, Some(HealthReason::TenantDrain)),
            "{id}"
        );
        assert_eq!(
            fx.db.account_health(id).unwrap().unwrap().domain.as_deref(),
            Some(TENANT_A)
        );
    }
    for id in ["ws-b1", "ws-c1", "ag-ultra", "cc-1"] {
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
    assert_eq!(drained[0]["domain"], TENANT_A);
    assert_eq!(drained[0]["accounts"].as_array().unwrap().len(), 7);
    assert_eq!(attention.len(), 1);
    assert_eq!(attention[0]["kind"], "tenant_drain");
    assert_eq!(attention[0]["domain"], TENANT_A);
    assert_eq!(attention[0]["accounts"].as_array().unwrap().len(), 7);
    assert_eq!(attention[0]["reason"], "TENANT_DRAIN");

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
    let v = fx.monitor.view(&fx.acct("ws-p1"));
    assert_eq!(v["state"], "broken");
    assert_eq!(v["reason"], "TENANT_DRAIN");
    assert_eq!(v["excluded"], true);
    assert_eq!(v["domain"], TENANT_A);
    assert!(!v.to_string().contains('@'));

    // Capacity, forecast and auto-consume treat the seats as hard locked
    // until their re-check.
    let locked = fx.monitor.excluded_until(at("22:45"));
    assert_eq!(locked.len(), 7);
    assert!(locked.values().all(|t| *t > at("22:45")));
}

#[test]
fn a_working_fleet_flags_nothing_on_its_first_evaluation() {
    // Fourteen days of normal use before the deploy: a Claude Max that hit
    // its 5h window about daily (data-plane limits), an Ultra whose leases
    // sometimes ran out, Workspace seats serving with the odd limit.
    let accounts = vec![
        (
            account("cc-max", SubscriptionProvider::ClaudeCode, "max_20x"),
            None,
        ),
        (
            account(
                "ag-ultra",
                SubscriptionProvider::Antigravity,
                "g1-ultra-tier",
            ),
            None,
        ),
        (ws("ws-a1"), Some(TENANT_A)),
        (ws("ws-a2"), Some(TENANT_A)),
        (ws("ws-b1"), Some(TENANT_B)),
    ];
    let fx = fixture(accounts, |_| {});
    let start = at("00:00") - Duration::days(14);
    for d in 0..14 {
        let day = start + Duration::days(d);
        let mut e = NewLedgerEntry::new(
            day + Duration::hours(15),
            LedgerKind::Limit,
            SOURCE_DATA_PLANE,
            "cc-max",
        );
        e.model = Some("claude-opus-x".into());
        fx.db.insert_ledger_entry(&e).unwrap();
        for h in [9, 13, 17] {
            fx.lease("ag-ultra", day + Duration::hours(h), Some("ok"), 60);
        }
        fx.failing("ag-ultra", day + Duration::hours(20), 3, 600);
        for id in ["ws-a1", "ws-a2", "ws-b1"] {
            fx.lease(id, day + Duration::hours(10), Some("ok"), 30);
            fx.failing(id, day + Duration::hours(22), 2, 900);
        }
    }
    // A data-plane refusal now, and its success afterwards, are counted
    // once each.
    fx.pool.health().note_failure("cc-max", at("06:59"));
    fx.evaluate(at("07:00"));
    for id in ["cc-max", "ag-ultra", "ws-a1", "ws-a2", "ws-b1"] {
        assert_eq!(fx.state(id), (HealthState::Healthy, None), "{id}");
    }
    let (summary, attention) = fx.monitor.summary();
    assert_eq!(summary["attention"], 0);
    assert!(attention.is_empty());
    // Data-plane ledger rows are never read as health evidence.
    let ev = fx.db.account_health("cc-max").unwrap().unwrap();
    assert_eq!(ev.evidence.unwrap().failed, 0);
    // A data-plane success is stored and survives a restart.
    fx.pool.health().note_success("cc-max", at("07:05"));
    fx.evaluate(at("07:10"));
    let stored = fx.db.account_health("cc-max").unwrap().unwrap();
    assert_eq!(stored.last_success_at, Some(at("07:05")));
    // After the deploy, a dozen hard refusals of an account that has
    // served are never NEVER_SERVED.
    for i in 0..12 {
        fx.pool
            .health()
            .note_failure("cc-max", at("08:00") + Duration::minutes(i * 30));
    }
    fx.evaluate(at("14:30"));
    assert_eq!(fx.state("cc-max"), (HealthState::Healthy, None));
}

#[test]
fn the_first_real_success_heals_an_account() {
    let fx = dec16();
    fx.evaluate(at("22:30"));
    assert_eq!(fx.state("ws-p3").0, HealthState::Broken);
    // A real success (an `ok` about a lease) on one seat: healthy at once
    // for routing, stored by the next evaluation; the others stay broken.
    fx.lease("ws-p3", at("22:50"), Some("ok"), 20);
    fx.pool.health().heal("ws-p3");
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
    // The domain flag ended with the drain: the six seats still broken are
    // each flagged, p6 (still carrying its drain reason) included.
    let (summary, attention) = fx.monitor.summary();
    assert!(summary["drained_domains"].as_array().unwrap().is_empty());
    assert!(attention.iter().all(|a| a["kind"] == "account_health"));
    let ids: Vec<&str> = attention
        .iter()
        .map(|a| a["account_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 6);
    assert!(ids.contains(&"ws-p6"));
    assert!(!ids.contains(&"ws-p3"));
}

#[tokio::test]
async fn a_passing_probe_clears_a_drained_seat_for_good() {
    let fx = dec16();
    fx.evaluate(at("22:30"));
    assert_eq!(
        fx.state("ws-p6"),
        (HealthState::Broken, Some(HealthReason::TenantDrain))
    );
    // Run test turn on p6 at 22:40: it passes.
    fx.clock.set(at("22:40"));
    let (r, rec) = fx.monitor.probe_now("ws-p6", TRIGGER_MANUAL).await.unwrap();
    assert!(r.ok);
    assert_eq!(r.at, at("22:40"));
    assert_eq!((rec.state, rec.reason), (HealthState::Healthy, None));
    assert_eq!(rec.last_success_at, Some(at("22:40")));
    // It stays healthy across the next evaluations (its failures before the
    // probe no longer count), and the domain flag lifts seat by seat.
    for t in ["22:41", "23:00", "23:30"] {
        fx.evaluate(at(t));
        assert_eq!(fx.state("ws-p6"), (HealthState::Healthy, None), "{t}");
    }
    // With p6 serving, tenant A is no longer wholly out: the domain flag is
    // gone and the other six seats are flagged on their own evidence
    // (never served, stopped serving).
    let (summary, attention) = fx.monitor.summary();
    assert!(attention.iter().all(|a| a["kind"] == "account_health"));
    assert_eq!(attention.len(), 6);
    assert!(summary["drained_domains"].as_array().unwrap().is_empty());
    assert_eq!(
        fx.state("ws-p5"),
        (HealthState::Broken, Some(HealthReason::NeverServed))
    );

    // The other seats are re-checked on the 5h path: p5 comes due at
    // 03:30, and its passing re-check clears it too.
    let p5 = fx.db.account_health("ws-p5").unwrap().unwrap();
    assert_eq!(p5.probe_due_at, Some(at("22:30") + Duration::hours(5)));
    let due_at = at("22:30") + Duration::hours(5);
    assert!(
        fx.monitor
            .due_probes(due_at - Duration::minutes(1))
            .unwrap()
            .is_empty()
    );
    let due = fx.monitor.due_probes(due_at).unwrap();
    assert!(due.contains(&("ws-p5".to_string(), TRIGGER_RECHECK)));
    fx.clock.set(due_at);
    let (_, rec) = fx
        .monitor
        .probe_now("ws-p5", TRIGGER_RECHECK)
        .await
        .unwrap();
    assert_eq!(rec.state, HealthState::Healthy);
    fx.evaluate(due_at + Duration::minutes(1));
    assert_eq!(fx.state("ws-p5"), (HealthState::Healthy, None));
}

#[test]
fn a_domain_is_only_drained_by_real_failures_on_two_or_more_seats() {
    let accounts = vec![
        (ws("ws-solo"), Some(TENANT_A)),
        (ws("ws-x1"), Some(TENANT_C)),
        (ws("ws-x2"), Some(TENANT_C)),
        (ws("ws-b1"), Some(TENANT_B)),
    ];
    let fx = fixture(accounts, |_| {});
    fx.evaluate(at("00:00"));
    for h in 0..10 {
        fx.lease("ws-b1", at("01:00") + Duration::hours(h), Some("ok"), 30);
    }
    // A single seat idle for six hours after one limit: never "the whole
    // domain out".
    fx.failing("ws-solo", at("02:00"), 1, 60);
    // Two seats with a couple of limits each: not enough either.
    fx.failing("ws-x1", at("02:00"), 2, 600);
    fx.failing("ws-x2", at("02:00"), 2, 600);
    fx.evaluate(at("09:00"));
    for id in ["ws-solo", "ws-x1", "ws-x2", "ws-b1"] {
        assert_eq!(fx.state(id), (HealthState::Healthy, None), "{id}");
    }
    // Three failures on each of the two seats in the window: drained.
    fx.failing("ws-x1", at("09:30"), 3, 600);
    fx.failing("ws-x2", at("09:30"), 3, 600);
    fx.evaluate(at("11:00"));
    for id in ["ws-x1", "ws-x2"] {
        assert_eq!(
            fx.state(id),
            (HealthState::Broken, Some(HealthReason::TenantDrain)),
            "{id}"
        );
    }
    assert_eq!(fx.state("ws-solo"), (HealthState::Healthy, None));
}

#[test]
fn enforce_false_only_flags() {
    let accounts = vec![(ws("ws-n1"), Some(TENANT_A)), (ws("ws-ok"), Some(TENANT_B))];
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
    assert!(fx.monitor.excluded_until(at("09:00")).is_empty());
    let v = fx.monitor.view(&fx.acct("ws-n1"));
    assert_eq!(
        (v["enforced"].as_bool(), v["excluded"].as_bool()),
        (Some(false), Some(false))
    );
}

#[tokio::test]
async fn a_new_account_is_probed_once_and_verified() {
    let fx = fixture(vec![(ws("ws-new"), Some(TENANT_B))], |_| {});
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
    // A Workspace seat is probed on a Gemini model, never the Claude route.
    assert_eq!(r.model.as_deref(), Some("gemini-3-flash"));
    assert_eq!((rec.state, rec.reason), (HealthState::Healthy, None));
    assert_eq!(fx.pool.health().state("ws-new"), HealthState::Healthy);
    assert!(fx.monitor.due_probes(at("09:00")).unwrap().is_empty());
}

#[tokio::test]
async fn only_antigravity_is_probed_automatically() {
    let accounts = vec![
        (
            account("cc-new", SubscriptionProvider::ClaudeCode, "max_5x"),
            None,
        ),
        (ws("ws-new"), Some(TENANT_B)),
    ];
    let fx = fixture(accounts, |_| {});
    fx.monitor.start_epoch("cc-new", at("08:00")).unwrap();
    fx.monitor.start_epoch("ws-new", at("08:00")).unwrap();
    let due = fx.monitor.due_probes(at("08:01")).unwrap();
    assert_eq!(due, vec![("ws-new".to_string(), "auto")]);
    let v = fx.monitor.view(&fx.acct("cc-new"));
    assert_eq!(v["auto_probe"], false);
    assert!(v["next_probe_at"].is_null());
    // It can still be probed on demand, on a model its plan serves.
    let (r, _) = fx
        .monitor
        .probe_now("cc-new", TRIGGER_MANUAL)
        .await
        .unwrap();
    assert_eq!(r.model.as_deref(), Some("claude-haiku-x"));
}

#[tokio::test]
async fn a_workspace_probe_never_asks_for_a_model_its_plan_excludes() {
    // A configured third-party probe model and a Claude-only route list:
    // the seat cannot be probed (never the harness default either).
    let fx = fixture(vec![(ws("ws-z"), Some(TENANT_B))], |c| {
        c.health
            .probe_models
            .insert("antigravity".into(), "claude-sonnet-x".into());
        c.models = vec![route("claude-sonnet-x", SubscriptionProvider::Antigravity)];
    });
    assert_eq!(
        fx.monitor
            .probe_now("ws-z", TRIGGER_MANUAL)
            .await
            .unwrap_err(),
        ProbeRefusal::NoAllowedModel
    );
    assert!(fx.prober.calls.lock().is_empty());
    // A configured Gemini probe model is used as is.
    let fx = fixture(vec![(ws("ws-g"), Some(TENANT_B))], |c| {
        c.health
            .probe_models
            .insert("antigravity".into(), "gemini-3-flash-lite".into());
    });
    let (r, _) = fx.monitor.probe_now("ws-g", TRIGGER_MANUAL).await.unwrap();
    assert_eq!(r.model.as_deref(), Some("gemini-3-flash-lite"));
}

/// A deployment's shape: a stale `flash` route the harness no longer offers
/// next to the current `neon` ones.
fn hub_routes(c: &mut RouterConfig) {
    c.models = vec![
        route("claude-sonnet-x", SubscriptionProvider::Antigravity),
        route("gemini-3.8-flash-high", SubscriptionProvider::Antigravity),
        route("gemini-4-neon-low", SubscriptionProvider::Antigravity),
        route("gemini-4-neon-high", SubscriptionProvider::Antigravity),
    ];
}

fn candidates(fx: &Fx, id: &str) -> ProbeModels {
    fx.monitor.probe_model(&fx.acct(id)).unwrap()
}

#[tokio::test]
async fn probe_candidates_are_ordered_override_then_preferred_then_the_rest() {
    let personal = account("ag-p", SubscriptionProvider::Antigravity, "");
    let fx = fixture(vec![(personal.clone(), None)], hub_routes);
    // flash first (the lightest preferred), then the other Gemini routes,
    // then whatever else serves the account; another effort of a base
    // already listed after every other base.
    assert_eq!(
        candidates(&fx, "ag-p"),
        ProbeModels::Candidates(vec![
            "gemini-3.8-flash-high".into(),
            "gemini-4-neon-low".into(),
            "claude-sonnet-x".into(),
            "gemini-4-neon-high".into(),
        ])
    );
    // A configured probe model leads (never twice).
    let fx = fixture(vec![(personal, None)], |c| {
        hub_routes(c);
        c.health
            .probe_models
            .insert("antigravity".into(), "gemini-4-neon-low".into());
    });
    assert_eq!(
        candidates(&fx, "ag-p"),
        ProbeModels::Candidates(vec![
            "gemini-4-neon-low".into(),
            "gemini-3.8-flash-high".into(),
            "claude-sonnet-x".into(),
            "gemini-4-neon-high".into(),
        ])
    );
    // A Workspace seat: Gemini only, never the harness default.
    let fx = fixture(vec![(ws("ws-h"), Some(TENANT_B))], hub_routes);
    assert_eq!(
        candidates(&fx, "ws-h"),
        ProbeModels::Candidates(vec![
            "gemini-3.8-flash-high".into(),
            "gemini-4-neon-low".into(),
            "gemini-4-neon-high".into(),
        ])
    );
    // A personal account with no preferred route runs its harness default.
    let fx = fixture(
        vec![(account("cc-o", SubscriptionProvider::ClaudeCode, ""), None)],
        |c| c.models = vec![route("claude-opus-x", SubscriptionProvider::ClaudeCode)],
    );
    assert_eq!(candidates(&fx, "cc-o"), ProbeModels::HarnessDefault);
    // The candidates reach the prober as they are.
    let fx = fixture(vec![(ws("ws-h"), Some(TENANT_B))], hub_routes);
    fx.monitor.probe_now("ws-h", TRIGGER_MANUAL).await.unwrap();
    assert_eq!(fx.prober.calls.lock()[0].2, candidates(&fx, "ws-h"));
}

#[tokio::test]
async fn an_explicit_probe_model_runs_exactly_and_only_when_the_plan_includes_it() {
    let fx = fixture(vec![(ws("ws-e"), Some(TENANT_B))], hub_routes);
    discover(&fx, "ws-e", &["gemini-4-carbon"]);
    // A routed model, or a model id the account serves (its own model list
    // offers it) the plan includes: exactly that.
    let (r, _) = fx
        .monitor
        .probe_now_on("ws-e", TRIGGER_MANUAL, Some("gemini-4-neon-low"))
        .await
        .unwrap();
    assert_eq!(r.model.as_deref(), Some("gemini-4-neon-low"));
    fx.monitor
        .probe_now_on("ws-e", TRIGGER_MANUAL, Some(" gemini-4-carbon-high "))
        .await
        .unwrap();
    assert_eq!(
        fx.prober
            .calls
            .lock()
            .iter()
            .map(|c| c.2.clone())
            .collect::<Vec<_>>(),
        vec![
            ProbeModels::Exact("gemini-4-neon-low".into()),
            ProbeModels::Exact("gemini-4-carbon-high".into()),
        ]
    );
    // A route serving it that names no harness model runs the model as
    // routed (never the harness's own choice in its place).
    let fx2 = fixture(
        vec![(account("cc-r", SubscriptionProvider::ClaudeCode, ""), None)],
        |c| {
            let mut r = route("claude-opus-x", SubscriptionProvider::ClaudeCode);
            if let TierTarget::SubscriptionPool { harness_model, .. } = &mut r.tiers[0].target {
                *harness_model = None;
            }
            c.models = vec![r];
        },
    );
    fx2.monitor
        .probe_now_on("cc-r", TRIGGER_MANUAL, Some("claude-opus-x"))
        .await
        .unwrap();
    assert_eq!(
        fx2.prober.calls.lock()[0].2,
        ProbeModels::Exact("claude-opus-x".into())
    );
    // ...but it is no automatic candidate (its harness picks the model).
    assert_eq!(candidates(&fx2, "cc-r"), ProbeModels::HarnessDefault);
    // A name only the built-in `gemini-*` wildcard routes to the account
    // runs as given (the harness decides; a refusal is `model_disabled`).
    let (r, _) = fx
        .monitor
        .probe_now_on("ws-e", TRIGGER_MANUAL, Some(" gemini-unrouted "))
        .await
        .unwrap();
    assert_eq!(r.model.as_deref(), Some("gemini-unrouted"));
    // One the plan includes but nothing routes to the account (a `gpt-*`
    // name on a personal Antigravity account: the wildcard gives it to
    // Codex, which has no account here) is refused, never swapped.
    let fx3 = fixture(vec![(g1("ag-e"), None)], hub_routes);
    assert_eq!(
        fx3.monitor
            .probe_now_on("ag-e", TRIGGER_MANUAL, Some("gpt-x"))
            .await
            .unwrap_err(),
        ProbeRefusal::ModelNotServed("gpt-x".into())
    );
    // Nor once Codex has an account: its wildcard serves Codex only.
    let fx4 = fixture(
        vec![
            (g1("ag-e"), None),
            (account("cx-1", SubscriptionProvider::Codex, ""), None),
        ],
        hub_routes,
    );
    assert_eq!(
        fx4.monitor
            .probe_now_on("ag-e", TRIGGER_MANUAL, Some("gpt-x"))
            .await
            .unwrap_err(),
        ProbeRefusal::ModelNotServed("gpt-x".into())
    );
    // With wildcards off, a wildcard-only name is not served either.
    let fx5 = fixture(vec![(ws("ws-w"), Some(TENANT_B))], |c| {
        hub_routes(c);
        c.catalog.wildcard_enabled = false;
    });
    assert_eq!(
        fx5.monitor
            .probe_now_on("ws-w", TRIGGER_MANUAL, Some("gemini-unrouted"))
            .await
            .unwrap_err(),
        ProbeRefusal::ModelNotServed("gemini-unrouted".into())
    );
    assert!(fx3.prober.calls.lock().is_empty());
    assert!(fx4.prober.calls.lock().is_empty());
    assert!(fx5.prober.calls.lock().is_empty());
    // One the plan excludes is refused before any probe.
    for m in ["claude-sonnet-x", "gpt-x"] {
        assert!(matches!(
            fx.monitor
                .probe_now_on("ws-e", TRIGGER_MANUAL, Some(m))
                .await
                .unwrap_err(),
            ProbeRefusal::ModelNotAllowed(ref n) if n == m
        ));
    }
    // So is no model id at all, never echoed back.
    let long = format!("gemini-{}", "x".repeat(256));
    for m in [
        "  ",
        "gemini-4-neon?x=1",
        "gemini/../x",
        "gemini 4",
        long.as_str(),
    ] {
        assert_eq!(
            fx.monitor
                .probe_now_on("ws-e", TRIGGER_MANUAL, Some(m))
                .await
                .unwrap_err(),
            ProbeRefusal::ModelNotAllowed(String::new()),
            "{m}"
        );
    }
    assert_eq!(fx.prober.calls.lock().len(), 3);
}

#[tokio::test]
async fn an_explicit_probe_model_may_be_a_route_alias() {
    // The example config's shape: `claude-opus-x` with alias `opus` and no
    // harness model. The alias runs as given (the harness accepts it).
    let fx = fixture(
        vec![(account("cc-al", SubscriptionProvider::ClaudeCode, ""), None)],
        |c| {
            let mut r = route("claude-opus-x", SubscriptionProvider::ClaudeCode);
            r.aliases = vec!["opus".into()];
            if let TierTarget::SubscriptionPool { harness_model, .. } = &mut r.tiers[0].target {
                *harness_model = None;
            }
            c.models = vec![r];
        },
    );
    let (r, _) = fx
        .monitor
        .probe_now_on("cc-al", TRIGGER_MANUAL, Some("opus"))
        .await
        .unwrap();
    assert_eq!(r.model.as_deref(), Some("opus"));
    assert_eq!(
        fx.prober.calls.lock()[0].2,
        ProbeModels::Exact("opus".into())
    );
    // On a Workspace seat, an alias of a Gemini route runs as its harness
    // model (never refused for not naming Gemini); an alias of a route the
    // plan excludes is refused as such.
    let fx = fixture(vec![(ws("ws-al"), Some(TENANT_B))], |c| {
        hub_routes(c);
        c.models[2].aliases = vec!["fast".into()];
        c.models[0].aliases = vec!["sonnet".into()];
    });
    let (r, _) = fx
        .monitor
        .probe_now_on("ws-al", TRIGGER_MANUAL, Some("fast"))
        .await
        .unwrap();
    assert_eq!(r.model.as_deref(), Some("gemini-4-neon-low"));
    assert_eq!(
        fx.monitor
            .probe_now_on("ws-al", TRIGGER_MANUAL, Some("sonnet"))
            .await
            .unwrap_err(),
        ProbeRefusal::ModelNotAllowed("sonnet".into())
    );
    // An alias of a route that serves another provider only is not served.
    let fx = fixture(
        vec![
            (account("cc-x", SubscriptionProvider::ClaudeCode, ""), None),
            (g1("ag-x"), None),
        ],
        |c| {
            let mut r = route("claude-opus-x", SubscriptionProvider::ClaudeCode);
            r.aliases = vec!["opus".into()];
            c.models = vec![r];
        },
    );
    assert_eq!(
        fx.monitor
            .probe_now_on("ag-x", TRIGGER_MANUAL, Some("opus"))
            .await
            .unwrap_err(),
        ProbeRefusal::ModelNotServed("opus".into())
    );
}

/// Record `models` as the ones `id`'s harness offers (its own catalogue).
fn discover(fx: &Fx, id: &str, models: &[&str]) {
    fx.pool
        .catalog()
        .upsert_discovery(
            &fx.db,
            DiscoveredSourceKind::Subscription,
            id,
            models.iter().map(|m| DiscoveredEntry::new(*m)).collect(),
            fx.pool.now(),
        )
        .unwrap();
}

/// A g1-ultra consumer account whose own model list holds no `flash`.
fn g1(id: &str) -> AccountConfig {
    account(id, SubscriptionProvider::Antigravity, "g1-ultra-tier")
}

#[tokio::test]
async fn auto_probe_models_come_from_each_accounts_own_catalogue_by_tier() {
    // g1-ultra: the hub's stale `flash` route (which its sign-in refuses)
    // drops behind the models its own list offers (also routed now, as
    // discovered models), lightest family first.
    let fx = fixture(vec![(g1("ag-u"), None)], hub_routes);
    discover(
        &fx,
        "ag-u",
        &["gemini-4-neon", "gemini-4-carbon", "claude-sonnet-x"],
    );
    // One try per base model first: the other `neon` forms come last.
    let want = ProbeModels::Candidates(vec![
        "gemini-4-neon-low".into(),
        "gemini-4-carbon".into(),
        "claude-sonnet-x".into(),
        "gemini-3.8-flash-high".into(),
        "gemini-4-neon-high".into(),
        "gemini-4-neon".into(),
    ]);
    assert_eq!(candidates(&fx, "ag-u"), want);
    // Deterministic: the same list recorded in another order (and again)
    // gives the same candidates.
    let fx2 = fixture(vec![(g1("ag-u"), None)], hub_routes);
    discover(
        &fx2,
        "ag-u",
        &["claude-sonnet-x", "gemini-4-carbon", "gemini-4-neon"],
    );
    discover(&fx2, "ag-u", &["gemini-4-neon"]);
    assert_eq!(candidates(&fx2, "ag-u"), want);
    // Another account's list is no list of its own: its models only join
    // as routed ones, in the routed order.
    let fx3 = fixture(vec![(g1("ag-u"), None), (g1("ag-v"), None)], hub_routes);
    discover(&fx3, "ag-v", &["gemini-4-carbon"]);
    assert_eq!(
        candidates(&fx3, "ag-u"),
        ProbeModels::Candidates(vec![
            "gemini-3.8-flash-high".into(),
            "gemini-4-neon-low".into(),
            "gemini-4-carbon".into(),
            "claude-sonnet-x".into(),
            "gemini-4-neon-high".into(),
        ])
    );
    assert_eq!(
        candidates(&fx3, "ag-v"),
        ProbeModels::Candidates(vec![
            "gemini-4-carbon".into(),
            "gemini-3.8-flash-high".into(),
            "gemini-4-neon-low".into(),
            "claude-sonnet-x".into(),
            "gemini-4-neon-high".into(),
        ])
    );

    // Workspace: Gemini only, from its list as from the routes.
    let fx = fixture(vec![(ws("ws-c"), Some(TENANT_B))], hub_routes);
    discover(
        &fx,
        "ws-c",
        &["gemini-4-carbon", "claude-sonnet-x", "gpt-x"],
    );
    assert_eq!(
        candidates(&fx, "ws-c"),
        ProbeModels::Candidates(vec![
            "gemini-4-carbon".into(),
            "gemini-3.8-flash-high".into(),
            "gemini-4-neon-low".into(),
            "gemini-4-neon-high".into(),
        ])
    );
    // With no route at all, its list alone still gives a Gemini model.
    let fx = fixture(vec![(ws("ws-n"), Some(TENANT_B))], |c| c.models.clear());
    assert_eq!(
        fx.monitor.probe_model(&fx.acct("ws-n")).unwrap_err(),
        ProbeRefusal::NoAllowedModel
    );
    discover(&fx, "ws-n", &["claude-sonnet-x", "gemini-4-neon"]);
    assert_eq!(
        candidates(&fx, "ws-n"),
        ProbeModels::Candidates(vec!["gemini-4-neon".into()])
    );

    // A Claude Code (API-billed plan) account with no preferred route:
    // its own list, lightest first, instead of the harness default.
    let cc = || account("cc-a", SubscriptionProvider::ClaudeCode, "api");
    let opus_only = |c: &mut RouterConfig| {
        c.models = vec![route("claude-opus-x", SubscriptionProvider::ClaudeCode)];
    };
    let fx = fixture(vec![(cc(), None)], opus_only);
    assert_eq!(candidates(&fx, "cc-a"), ProbeModels::HarnessDefault);
    discover(&fx, "cc-a", &["claude-opus-x", "claude-haiku-y"]);
    assert_eq!(
        candidates(&fx, "cc-a"),
        ProbeModels::Candidates(vec!["claude-haiku-y".into(), "claude-opus-x".into()])
    );
    // A pin still leads.
    let fx = fixture(vec![(cc(), None)], |c| {
        opus_only(c);
        c.health
            .probe_models
            .insert("claude_code".into(), "claude-sonnet-z".into());
    });
    discover(&fx, "cc-a", &["claude-haiku-y"]);
    assert_eq!(
        candidates(&fx, "cc-a"),
        ProbeModels::Candidates(vec![
            "claude-sonnet-z".into(),
            "claude-haiku-y".into(),
            "claude-opus-x".into(),
        ])
    );

    // The auto probe runs them, and the record names the model that ran.
    let fx = fixture(vec![(g1("ag-u"), None)], hub_routes);
    discover(&fx, "ag-u", &["gemini-4-neon"]);
    let (r, rec) = fx.monitor.probe_now("ag-u", "auto").await.unwrap();
    assert_eq!(r.model.as_deref(), Some("gemini-4-neon-low"));
    assert_eq!(
        rec.last_probe.as_ref().and_then(|p| p.model.as_deref()),
        Some("gemini-4-neon-low")
    );
    assert_eq!(rec.state, HealthState::Healthy);
}

#[tokio::test]
async fn an_accounts_own_list_counts_only_while_the_router_routes_it() {
    // `nano-x` matches no wildcard: only the account's own list serves it.
    let fx = fixture(vec![(g1("ag-s"), None)], |c| c.models.clear());
    discover(&fx, "ag-s", &["nano-x"]);
    assert_eq!(
        fx.monitor.catalogue(&fx.acct("ag-s")),
        vec!["nano-x".to_string()]
    );
    fx.monitor
        .probe_now_on("ag-s", TRIGGER_MANUAL, Some("nano-x"))
        .await
        .unwrap();
    // Past the stale cutoff it is no longer listed, probed or offered.
    fx.clock
        .set(fx.pool.now() + Duration::seconds(86_400) + Duration::seconds(1));
    assert!(fx.monitor.catalogue(&fx.acct("ag-s")).is_empty());
    assert_eq!(candidates(&fx, "ag-s"), ProbeModels::HarnessDefault);
    assert_eq!(
        fx.monitor
            .probe_now_on("ag-s", TRIGGER_MANUAL, Some("nano-x"))
            .await
            .unwrap_err(),
        ProbeRefusal::ModelNotServed("nano-x".into())
    );
    // Nor while the catalog is off.
    let fx = fixture(vec![(g1("ag-o"), None)], |c| {
        c.models.clear();
        c.catalog.enabled = false;
    });
    discover(&fx, "ag-o", &["nano-x"]);
    assert!(fx.monitor.catalogue(&fx.acct("ag-o")).is_empty());
    assert_eq!(
        fx.monitor
            .probe_now_on("ag-o", TRIGGER_MANUAL, Some("nano-x"))
            .await
            .unwrap_err(),
        ProbeRefusal::ModelNotServed("nano-x".into())
    );
    assert!(fx.prober.calls.lock().is_empty());
}

#[tokio::test]
async fn a_model_the_sign_in_cannot_run_is_no_evidence_and_leaves_the_latch() {
    use pill_router_acp::pollers::apply_poll_result;
    use pill_router_acp::validation::{latch_validation_required, validation_latched_at};
    let prober = FakeProber {
        fail_text: Some(
            "Model 'gemini-3.8-flash-high' is not available for the current authentication method.",
        ),
        ..Default::default()
    };
    let fx = fixture_with(vec![(g1("ag-l"), None)], prober, hub_routes);
    fx.clock.set(at("08:00"));
    fx.monitor.start_epoch("ag-l", at("08:00")).unwrap();
    // A verification seen live, latched before the probe.
    latch_validation_required(
        &fx.pool,
        &fx.db,
        "ag-l",
        SubscriptionProvider::Antigravity,
        "verification needed",
        at("07:59"),
    )
    .unwrap();
    let latched = validation_latched_at(&fx.db, "ag-l").unwrap();
    assert!(latched.is_some());
    let before = fx.db.account_health("ag-l").unwrap().unwrap();
    assert_eq!(before.state, HealthState::Unverified);

    fx.prober.script.lock().extend([false; 3]);
    for _ in 0..3 {
        let (r, rec) = fx.monitor.probe_now("ag-l", "auto").await.unwrap();
        assert_eq!(r.error_class, Some(ProbeErrorClass::ModelDisabled));
        // Not evidence: the state, misses and backoff step stay, and it is
        // asked again at the first step.
        assert_eq!((rec.state, rec.reason), (HealthState::Unverified, None));
        assert_eq!(rec.probe_misses, before.probe_misses);
        assert_eq!(rec.probe_step, before.probe_step);
        assert_eq!(rec.probe_due_at, Some(r.at + Duration::hours(5)));
        assert_eq!(validation_latched_at(&fx.db, "ag-l").unwrap(), latched);
    }
    // Nor does a clean passive poll lift the latch.
    let passive = pill_router_acp::PollResult {
        passive: true,
        ..Default::default()
    };
    let status = apply_poll_result(&fx.pool, &fx.db, &fx.acct("ag-l"), &passive).unwrap();
    assert_eq!(status, "validation_required");
    assert_eq!(validation_latched_at(&fx.db, "ag-l").unwrap(), latched);
    // A real quota failure afterwards still counts as before.
    let fx = fixture(vec![(g1("ag-q"), None)], hub_routes);
    fx.monitor.start_epoch("ag-q", at("08:00")).unwrap();
    fx.clock.set(at("08:00"));
    fx.prober.script.lock().push_back(false);
    let (r, rec) = fx.monitor.probe_now("ag-q", "auto").await.unwrap();
    assert_eq!(r.error_class, Some(ProbeErrorClass::Quota));
    assert_eq!(rec.state, HealthState::Broken);
}

#[tokio::test]
async fn broken_accounts_are_rechecked_with_backoff_and_a_daily_cap() {
    let fx = fixture(vec![(ws("ws-b"), Some(TENANT_B))], |_| {});
    fx.monitor.start_epoch("ws-b", at("00:10")).unwrap();
    fx.clock.set(at("00:10"));
    // The auto probe after sign-in fails with a quota error on a seat that
    // never served: broken.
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
        fx.clock.set(due);
        let (r, rec) = fx.monitor.probe_now("ws-b", "recheck").await.unwrap();
        assert_eq!(rec.state, HealthState::Broken);
        let next = rec.probe_due_at.unwrap();
        gaps.push((next - r.at).num_hours());
        due = next;
    }
    assert_eq!(gaps, vec![10, 24, 24]);

    // The daily cap: at most 4 automatic probes per UTC day.
    let fx = fixture(vec![(ws("ws-c"), Some(TENANT_B))], |c| {
        c.health.probe_backoff_hours = vec![1];
        c.health.probe_daily_cap = 4;
    });
    fx.monitor.start_epoch("ws-c", at("00:00")).unwrap();
    fx.prober.script.lock().extend([false; 20]);
    let mut picked = 0;
    for h in 0..12 {
        let t = at("00:05") + Duration::hours(h) + Duration::minutes(h * 2);
        fx.clock.set(t);
        for (id, trig) in fx.monitor.due_probes(t).unwrap() {
            picked += 1;
            fx.monitor.probe_now(&id, trig).await.unwrap();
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
async fn a_dropped_manual_probe_still_lands_and_frees_the_account() {
    let prober = FakeProber {
        delay_ms: 300,
        ..Default::default()
    };
    let fx = fixture_with(vec![(ws("ws-d"), Some(TENANT_B))], prober, |_| {});
    fx.monitor.start_epoch("ws-d", at("08:00")).unwrap();
    fx.clock.set(at("08:00"));
    let m = fx.monitor.clone();
    let caller = tokio::spawn(async move { m.probe_now("ws-d", TRIGGER_MANUAL).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(fx.monitor.probing("ws-d"));
    // A second probe of the same account while one runs is refused.
    assert_eq!(
        fx.monitor
            .probe_now("ws-d", TRIGGER_MANUAL)
            .await
            .unwrap_err(),
        ProbeRefusal::Busy
    );
    // The caller goes away (a client timeout): the probe still finishes,
    // its result is stored and the account is free again.
    caller.abort();
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert!(!fx.monitor.probing("ws-d"));
    let rec = fx.db.account_health("ws-d").unwrap().unwrap();
    assert_eq!(rec.state, HealthState::Healthy);
    assert!(rec.last_probe.is_some_and(|p| p.ok));
    assert_eq!(fx.prober.calls.lock().len(), 1);
}

#[tokio::test]
async fn a_disabled_account_is_probed_only_on_demand_and_the_pool_stays_untouched() {
    let mut off = ws("ws-off");
    off.enabled = false;
    let fx = fixture(vec![(off, Some(TENANT_B))], |_| {});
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
    assert_eq!(fx.prober.calls.lock().len(), 1);
    assert!(!fx.prober.calls.lock()[0].1);
    // Nothing in the pool moved: no locks, no bindings, no usage, no
    // ledger rows.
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
    let rec = fx.db.account_health("ws-off").unwrap().unwrap();
    assert!(!rec.enabled);
}

#[tokio::test]
async fn unknown_and_unsupported_accounts_are_refused() {
    let fx = fixture(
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
    let prober = FakeProber {
        unsupported: Some(SubscriptionProvider::ClaudeCode),
        ..Default::default()
    };
    let fx = fixture_with(
        vec![(
            account("cc-x", SubscriptionProvider::ClaudeCode, "pro"),
            None,
        )],
        prober,
        |_| {},
    );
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
    let fx = fixture(vec![(a, Some(TENANT_B))], |_| {});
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

#[test]
fn an_account_that_served_before_the_deploy_is_never_never_served() {
    // A Claude Max with data-plane usage three days before the deploy, then
    // a limit spanning the deploy: a dozen refusals before any success
    // afterwards.
    let fx = fixture(
        vec![(
            account("cc-max", SubscriptionProvider::ClaudeCode, "max_20x"),
            None,
        )],
        |_| {},
    );
    fx.db
        .record_usage(&pill_router_core::usage::UsageRecord {
            ts: at("10:00") - Duration::days(3),
            model: "claude-opus-x".into(),
            target: "acct:cc-max".into(),
            requests: 4,
            ..Default::default()
        })
        .unwrap();
    fx.evaluate(at("07:00"));
    let rec = fx.db.account_health("cc-max").unwrap().unwrap();
    assert_eq!(rec.last_success_at, Some(at("10:00") - Duration::days(3)));
    for i in 0..12 {
        fx.pool
            .health()
            .note_failure("cc-max", at("07:10") + Duration::minutes(i * 20));
    }
    fx.evaluate(at("11:30"));
    assert_eq!(fx.state("cc-max"), (HealthState::Healthy, None));
}

#[test]
fn a_seat_blocked_on_sign_in_is_never_part_of_a_drain() {
    let accounts = vec![
        (ws("ws-s1"), Some(TENANT_C)),
        (ws("ws-s2"), Some(TENANT_C)),
        (ws("ws-b1"), Some(TENANT_B)),
    ];
    let fx = fixture(accounts, |_| {});
    fx.evaluate(at("00:00"));
    fx.db
        .set_account_status("ws-s2", "needs_signin", Some("token revoked"))
        .unwrap();
    for h in 0..10 {
        fx.lease("ws-b1", at("01:00") + Duration::hours(h), Some("ok"), 30);
    }
    fx.failing("ws-s1", at("09:30"), 3, 600);
    fx.failing("ws-s2", at("09:30"), 3, 600);
    fx.evaluate(at("11:00"));
    assert_eq!(
        fx.state("ws-s2"),
        (HealthState::Broken, Some(HealthReason::Signin))
    );
    // One seat left in the drain count: below the two-seat minimum.
    assert_eq!(fx.state("ws-s1"), (HealthState::Healthy, None));
    let (summary, _) = fx.monitor.summary();
    assert!(summary["drained_domains"].as_array().unwrap().is_empty());
}

#[test]
fn a_broken_account_that_is_never_probed_is_released_to_suspect() {
    use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
    use pill_router_core::routing::LockKind;
    let fx = fixture(
        vec![(
            account("cc-new", SubscriptionProvider::ClaudeCode, "max_5x"),
            None,
        )],
        |_| {},
    );
    fx.evaluate(at("00:00"));
    // Ten hard refusals, never a success: never served. The last one comes
    // through the router and installs its default one-hour lock, which has
    // no provider date: it never moves the re-check.
    for i in 0..9 {
        fx.pool
            .health()
            .note_failure("cc-new", at("01:00") + Duration::minutes(i * 6));
    }
    fx.clock.set(at("02:00"));
    fx.pool
        .observe_rejection("acct:cc-new", LockKind::Hard, None, None, "429 limit");
    assert!(fx.pool.locks().get("acct:cc-new", at("02:00")).is_some());
    fx.evaluate(at("02:00"));
    assert_eq!(
        fx.state("cc-new"),
        (HealthState::Broken, Some(HealthReason::NeverServed))
    );
    let rec = fx.db.account_health("cc-new").unwrap().unwrap();
    assert_eq!(rec.probe_due_at, Some(at("02:00") + Duration::hours(5)));
    // Never probed automatically (only Antigravity is): released instead,
    // and the view says when.
    let v = fx.monitor.view(&fx.acct("cc-new"));
    assert!(v["next_probe_at"].is_null());
    assert!(v["next_release_at"].is_string());
    let due = at("07:00");
    assert!(fx.monitor.due_probes(due).unwrap().is_empty());
    assert!(
        fx.monitor
            .release_due(due - Duration::minutes(1))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        fx.monitor.release_due(due).unwrap(),
        vec!["cc-new".to_string()]
    );
    assert_eq!(
        fx.state("cc-new"),
        (HealthState::Suspect, Some(HealthReason::NeverServed))
    );
    assert_eq!(fx.pool.health().excluded("cc-new"), None);
    assert!(fx.prober.calls.lock().is_empty());
    // The old refusals no longer count.
    fx.evaluate(due + Duration::minutes(5));
    assert_eq!(fx.state("cc-new").0, HealthState::Suspect);
    // Each new real refusal (default lock again) breaks it one backoff
    // step further on: 5 h -> 10 h -> 24 h, never the lock's hour.
    let mut t = due;
    let mut gaps = Vec::new();
    for _ in 0..2 {
        fx.clock.set(t + Duration::minutes(10));
        fx.pool
            .observe_rejection("acct:cc-new", LockKind::Hard, None, None, "429 limit");
        let eval_at = t + Duration::minutes(15);
        fx.evaluate(eval_at);
        let rec = fx.db.account_health("cc-new").unwrap().unwrap();
        assert_eq!(
            (rec.state, rec.reason),
            (HealthState::Broken, Some(HealthReason::NeverServed))
        );
        let next = rec.probe_due_at.unwrap();
        gaps.push((next - eval_at).num_hours());
        assert_eq!(fx.monitor.release_due(next).unwrap().len(), 1);
        t = next;
    }
    assert_eq!(gaps, vec![10, 24]);
    // One real success heals it.
    fx.pool
        .health()
        .note_success("cc-new", t + Duration::minutes(5));
    fx.evaluate(t + Duration::minutes(10));
    assert_eq!(fx.state("cc-new"), (HealthState::Healthy, None));

    // A reset the provider dated (a spent window from its poll) comes
    // first: the re-check is then, the latest of the blocking windows.
    let fx = fixture(
        vec![(
            account("cc-dated", SubscriptionProvider::ClaudeCode, "max_5x"),
            None,
        )],
        |_| {},
    );
    fx.evaluate(at("00:00"));
    for i in 0..10 {
        fx.pool
            .health()
            .note_failure("cc-dated", at("01:00") + Duration::minutes(i * 6));
    }
    let mut q = AccountQuota::new("cc-dated", SubscriptionProvider::ClaudeCode, at("02:00"));
    q.buckets = vec![
        QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            100.0,
            Some(at("03:00")),
        ),
        QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            100.0,
            Some(at("04:00")),
        ),
    ];
    fx.pool.quotas().upsert(q);
    fx.evaluate(at("02:00"));
    let rec = fx.db.account_health("cc-dated").unwrap().unwrap();
    assert_eq!(rec.state, HealthState::Broken);
    assert_eq!(rec.probe_due_at, Some(at("04:00")));
}

/// When a seat broken at 02:00 by ten refusals and no success is re-checked,
/// with `buckets` as its polled quota. The plain backoff is 07:00.
fn recheck_with(
    acct: AccountConfig,
    buckets: Vec<pill_router_core::quota::QuotaBucket>,
) -> Option<DateTime<Utc>> {
    recheck_after(acct, buckets, |_, _| {})
}

/// [`recheck_with`], with `refusal` run on the account at 02:00, after the
/// poll and before the evaluation that finds the seat broken.
fn recheck_after(
    acct: AccountConfig,
    buckets: Vec<pill_router_core::quota::QuotaBucket>,
    refusal: impl FnOnce(&Fx, &str),
) -> Option<DateTime<Utc>> {
    use pill_router_core::quota::AccountQuota;
    let id = acct.id.clone();
    let provider = acct.provider;
    let fx = fixture(vec![(acct, None)], |_| {});
    fx.evaluate(at("00:00"));
    for i in 0..10 {
        fx.pool
            .health()
            .note_failure(&id, at("01:00") + Duration::minutes(i * 6));
    }
    let mut q = AccountQuota::new(&id, provider, at("02:00"));
    q.buckets = buckets;
    fx.pool.quotas().upsert(q);
    fx.clock.set(at("02:00"));
    refusal(&fx, &id);
    fx.evaluate(at("02:00"));
    let rec = fx.db.account_health(&id).unwrap().unwrap();
    assert_eq!(
        (rec.state, rec.reason),
        (HealthState::Broken, Some(HealthReason::NeverServed))
    );
    rec.probe_due_at
}

#[test]
fn a_family_the_plan_excludes_never_holds_back_the_recheck() {
    use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket, plan_not_included_marker};
    let window = |kind, family: &str, used, reset: Option<&str>| {
        QuotaBucket::new(BucketKey::scoped(kind, family), used, reset.map(at))
    };
    let five = |used, reset| window(BucketKind::FamilyFiveHour, "gemini", used, reset);
    let week = |used, reset| window(BucketKind::FamilySevenDay, "gemini", used, reset);
    let marker = || plan_not_included_marker("claude_gpt");
    // Ineligible for another reason: the same family, but no plan exclusion.
    let mut blocked = window(BucketKind::FamilyFiveHour, "claude_gpt", 10.0, None);
    blocked.eligible = false;
    blocked.ineligible_reason = Some("VALIDATION_REQUIRED".into());

    let cases = [
        (
            "a spent 5h window: its reset",
            vec![five(100.0, Some("03:00")), marker()],
            "03:00",
        ),
        (
            "the marker listed first: the same",
            vec![marker(), five(100.0, Some("03:00"))],
            "03:00",
        ),
        (
            "a spent 5h window and week: the later reset",
            vec![
                five(100.0, Some("03:00")),
                week(100.0, Some("06:00")),
                marker(),
            ],
            "06:00",
        ),
        (
            "a week that resets after the backoff: the backoff",
            vec![
                five(100.0, Some("03:00")),
                week(100.0, Some("09:00")),
                marker(),
            ],
            "07:00",
        ),
        ("the marker alone: the backoff", vec![marker()], "07:00"),
        (
            "the marker and unspent windows: the backoff",
            vec![
                five(20.0, Some("03:00")),
                week(40.0, Some("06:00")),
                marker(),
            ],
            "07:00",
        ),
        (
            "a spent window without a reset: the backoff",
            vec![five(100.0, None), week(100.0, Some("04:00")), marker()],
            "07:00",
        ),
        (
            "a spent window whose reset has passed: the backoff",
            vec![five(100.0, Some("01:30")), marker()],
            "07:00",
        ),
        (
            "a window blocked for another reason: the backoff",
            vec![five(100.0, Some("03:00")), blocked, marker()],
            "07:00",
        ),
        (
            "no marker, a spent 5h window: its reset",
            vec![five(100.0, Some("03:00")), week(40.0, Some("06:00"))],
            "03:00",
        ),
        (
            "no marker, a spent window without a reset: the backoff",
            vec![five(100.0, None)],
            "07:00",
        ),
    ];
    for (name, buckets, want) in cases {
        assert_eq!(recheck_with(ws("ws-m"), buckets), Some(at(want)), "{name}");
    }
    // The marker counts by what it is, not by the account's plan: polls put
    // it on other plans too.
    let ultra = account("ag-m", SubscriptionProvider::Antigravity, "g1-ultra-tier");
    assert_eq!(
        recheck_with(ultra, vec![five(100.0, Some("03:00")), marker()]),
        Some(at("03:00"))
    );
}

#[test]
fn a_refusal_moves_the_recheck_only_to_a_reset_the_provider_named() {
    use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket, plan_not_included_marker};
    use pill_router_core::routing::LockKind;
    let five = |reset: Option<&str>| {
        QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
            0.0,
            reset.map(at),
        )
    };
    let marker = || plan_not_included_marker("claude_gpt");
    let ultra = || account("ag-r", SubscriptionProvider::Antigravity, "g1-ultra-tier");
    // As the router answers a quota refusal: a hard lock until `lock_end`,
    // and the window spent until the reset the refusal named, if any.
    let refused = |named: Option<&'static str>, lock_end: &'static str| {
        move |fx: &Fx, id: &str| {
            fx.pool.observe_rejection(
                &format!("acct:{id}"),
                LockKind::Hard,
                None,
                Some(at(lock_end)),
                "QUOTA_EXHAUSTED",
            );
            let key = fx.pool.quotas().mark_model_exhausted(
                id,
                "gemini-3-flash",
                at("02:00"),
                named.map(at),
                Some(at(lock_end)),
            );
            assert_eq!(key, Some(five(None).key));
        }
    };

    let cases = [
        (
            "an idle window, no reset named: the backoff, not the lock's end",
            ws("ws-r"),
            vec![five(None), marker()],
            refused(None, "03:00"),
            "07:00",
        ),
        (
            "a longer retry hint: the same",
            ws("ws-r"),
            vec![five(None), marker()],
            refused(None, "05:30"),
            "07:00",
        ),
        (
            "an idle window, a reset named: that reset",
            ws("ws-r"),
            vec![five(None), marker()],
            refused(Some("04:00"), "04:00"),
            "04:00",
        ),
        (
            "a window the poll dated, no reset named: the poll's reset",
            ws("ws-r"),
            vec![five(Some("04:30")), marker()],
            refused(None, "03:00"),
            "04:30",
        ),
        (
            "no marker, no reset named: the backoff",
            ultra(),
            vec![five(None)],
            refused(None, "03:00"),
            "07:00",
        ),
        (
            "no marker, a reset named: that reset",
            ultra(),
            vec![five(None)],
            refused(Some("04:00"), "04:00"),
            "04:00",
        ),
    ];
    // Every wrong case is listed, not only the first.
    let wrong: Vec<_> = cases
        .into_iter()
        .filter_map(|(name, acct, buckets, refusal, want)| {
            let got = recheck_after(acct, buckets, refusal);
            (got != Some(at(want))).then_some((name, got))
        })
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn a_failed_probe_rechecks_a_workspace_seat_at_its_quota_reset() {
    use pill_router_core::quota::{
        AccountQuota, BucketKey, BucketKind, QuotaBucket, plan_not_included_marker,
    };
    let fx = fixture(vec![(ws("ws-f"), Some(TENANT_B))], |_| {});
    fx.monitor.start_epoch("ws-f", at("00:10")).unwrap();
    fx.clock.set(at("00:10"));
    let mut q = AccountQuota::new("ws-f", SubscriptionProvider::Antigravity, at("00:10"));
    q.buckets = vec![
        QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
            100.0,
            Some(at("03:00")),
        ),
        plan_not_included_marker("claude_gpt"),
    ];
    fx.pool.quotas().upsert(q);
    fx.prober.script.lock().push_back(false);
    let (r, rec) = fx.monitor.probe_now("ws-f", "auto").await.unwrap();
    assert_eq!(r.error_class, Some(ProbeErrorClass::Quota));
    assert_eq!(
        (rec.state, rec.reason),
        (HealthState::Broken, Some(HealthReason::ProbeFailed))
    );
    // The backoff alone would be 05:10.
    assert_eq!(rec.probe_due_at, Some(at("03:00")));
}

// ------------------------------------------------------------------- panics

/// The panic's text can quote a harness's reply: only a fixed one is logged.
#[tokio::test]
async fn a_probe_that_panics_is_answered_and_keeps_its_text_out_of_the_log() {
    let log = test_log::TestLog::listen();
    let prober = FakeProber {
        probe_panics: true,
        ..Default::default()
    };
    let fx = fixture_with(vec![(ws("ws-f"), None)], prober, |_| {});
    fx.clock.set(at("09:00"));
    // The first one does not leave the account marked as being probed.
    for n in 1..=2 {
        let refused = fx.monitor.probe_now("ws-f", TRIGGER_MANUAL).await;
        assert!(matches!(refused, Err(ProbeRefusal::Failed)), "{refused:?}");
        let failed = log.lines("probe task failed");
        assert_eq!(failed.len(), n, "{failed:?}");
        for part in ["WARN", "account=ws-f", "it ended unexpectedly"] {
            assert!(failed[n - 1].contains(part), "{failed:?}");
        }
    }
    assert_eq!(log.lines("hunter2"), [""; 0]);
}

#[tokio::test]
async fn a_health_pass_that_panics_keeps_its_text_out_of_the_log() {
    let log = test_log::TestLog::listen();
    let prober = FakeProber {
        supports_panics: true,
        ..Default::default()
    };
    let fx = fixture_with(vec![(ws("ws-f"), None)], prober, |_| {});
    fx.clock.set(at("09:00"));
    fx.monitor.start_epoch("ws-f", at("08:00")).unwrap();
    fx.monitor.tick().await;
    let panicked = log.lines("account health pass panicked");
    assert_eq!(panicked.len(), 1, "{panicked:?}");
    assert!(
        panicked[0].contains("it ended unexpectedly"),
        "{panicked:?}"
    );
    assert_eq!(log.lines("hunter2"), [""; 0]);
}

// ------------------------------------------------ an account that is removed

/// Holds the monitor's write lock from inside: the first question whether a
/// provider can be probed is answered only once released.
struct HoldsWrites {
    asked: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
    probed: tokio::sync::watch::Sender<bool>,
    answer: tokio::sync::watch::Sender<bool>,
}

#[async_trait]
impl Prober for HoldsWrites {
    fn supports(&self, _provider: SubscriptionProvider) -> bool {
        if let Some(asked) = self.asked.lock().take() {
            asked.send(()).unwrap();
            let _ = self.release.lock().recv();
        }
        true
    }

    async fn probe(
        &self,
        _account: &AccountConfig,
        _models: ProbeModels,
        _allow: ModelFilter,
        _timeout: std::time::Duration,
    ) -> ProbeResult {
        self.probed.send_replace(true);
        let mut answer = self.answer.subscribe();
        answer.wait_for(|answer| *answer).await.unwrap();
        ProbeResult::failed(Utc::now(), "QUOTA_EXHAUSTED", 1, None)
    }
}

/// Who writes about `ag-x` or `cc-x`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Writer {
    Evaluation,
    Release,
    DueProbes,
    Probe,
    Epoch,
}

/// `writer` waits for the write lock; the account leaves the config (or not);
/// then it gets the lock.
async fn an_account_removed_before_the_write(writer: Writer, removed: bool) {
    let case = format!("{writer:?}, removed: {removed}");
    let id = if writer == Writer::Release {
        "cc-x"
    } else {
        "ag-x"
    };
    let fx = fixture(
        vec![
            (
                account("ag-hold", SubscriptionProvider::Antigravity, ""),
                None,
            ),
            (account("ag-x", SubscriptionProvider::Antigravity, ""), None),
            (account("cc-x", SubscriptionProvider::ClaudeCode, ""), None),
        ],
        |_| {},
    );
    let now = at("09:00");
    fx.clock.set(now);
    fx.monitor.start_epoch("ag-hold", at("08:00")).unwrap();
    match writer {
        Writer::Evaluation => fx.failing(id, at("08:00"), 12, 30),
        Writer::Release => {
            let mut broken = HealthRecord::new(id, at("08:00"));
            broken.set_state(
                HealthState::Broken,
                Some(HealthReason::NeverServed),
                at("08:00"),
            );
            broken.probe_due_at = Some(at("08:30"));
            fx.db.put_account_health(&broken).unwrap();
        }
        Writer::DueProbes => fx.monitor.start_epoch(id, at("08:00")).unwrap(),
        Writer::Probe | Writer::Epoch => {}
    }
    let board = |fx: &Fx| fx.pool.health().get(id);
    let before = (fx.db.account_health(id).unwrap(), board(&fx));
    let (asked, holds) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let prober = Arc::new(HoldsWrites {
        asked: Mutex::new(None),
        release: Mutex::new(released),
        probed: tokio::sync::watch::Sender::new(false),
        answer: tokio::sync::watch::Sender::new(false),
    });
    let monitor = Arc::new(HealthMonitor::new(
        fx.config.clone(),
        fx.db.clone(),
        fx.pool.clone(),
        prober.clone(),
    ));
    let probe = (writer == Writer::Probe).then(|| {
        let monitor = monitor.clone();
        let id = id.to_string();
        tokio::spawn(async move { monitor.probe_now(&id, TRIGGER_MANUAL).await })
    });
    if probe.is_some() {
        let mut probed = prober.probed.subscribe();
        probed.wait_for(|probed| *probed).await.unwrap();
    }
    *prober.asked.lock() = Some(asked);
    let holder = std::thread::spawn({
        let monitor = monitor.clone();
        move || monitor.due_probes(at("07:00")).unwrap()
    });
    holds.recv().unwrap();
    let write = std::thread::spawn({
        let (monitor, prober, id) = (monitor.clone(), prober.clone(), id.to_string());
        move || match writer {
            Writer::Evaluation => drop(monitor.evaluate(now).unwrap()),
            Writer::Release => drop(monitor.release_due(now).unwrap()),
            Writer::DueProbes => {
                let due = monitor.due_probes(now).unwrap();
                assert_eq!(due.iter().any(|(a, _)| *a == id), !removed);
            }
            Writer::Probe => drop(prober.answer.send_replace(true)),
            Writer::Epoch => monitor.start_epoch(&id, now).unwrap(),
        }
    });
    // Long enough to get to the lock.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    if removed {
        let gone = fx.config.update(|c| {
            c.accounts.retain(|a| a.id != id);
            Ok(())
        });
        gone.unwrap();
    }
    release.send(()).unwrap();
    holder.join().unwrap();
    write.join().unwrap_or_else(|_| panic!("{case}"));
    if let Some(probe) = probe {
        probe.await.unwrap().unwrap();
    }
    let after = fx.db.account_health(id).unwrap();
    assert_eq!(after == before.0, removed, "{case}: {after:?}");
    if removed {
        assert_eq!(fx.events(id), Vec::<String>::new(), "{case}");
        assert_eq!(board(&fx), before.1, "{case}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_writes_look_at_the_config_in_their_turn() {
    for writer in [
        Writer::Evaluation,
        Writer::Release,
        Writer::DueProbes,
        Writer::Probe,
        Writer::Epoch,
    ] {
        for removed in [true, false] {
            an_account_removed_before_the_write(writer, removed).await;
        }
    }
}

/// Whoever writes at that moment is through first, and cleaned up after.
#[test]
fn a_removed_account_is_forgotten_in_its_turn() {
    let x = account("ag-x", SubscriptionProvider::Antigravity, "");
    let fx = fixture(vec![(x, None)], |_| {});
    fx.monitor.start_epoch("ag-x", at("08:00")).unwrap();
    let (asked, holds) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let prober = Arc::new(HoldsWrites {
        asked: Mutex::new(Some(asked)),
        release: Mutex::new(released),
        probed: tokio::sync::watch::Sender::new(false),
        answer: tokio::sync::watch::Sender::new(false),
    });
    let (config, db, pool) = (fx.config.clone(), fx.db.clone(), fx.pool.clone());
    let monitor = HealthMonitor::new(config, db, pool, prober);
    std::thread::scope(|s| {
        // Dropped if this fails, so that the writer ends too.
        let release = release;
        let write = s.spawn(|| monitor.due_probes(at("09:00")).unwrap());
        holds.recv().unwrap();
        let forget = s.spawn(|| monitor.forget("ag-x").unwrap());
        // Only one that takes no turn can end in this time.
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert!(!forget.is_finished(), "it did not wait for its turn");
        release.send(()).unwrap();
        assert_eq!(write.join().unwrap().len(), 1);
        forget.join().unwrap();
    });
    assert_eq!(fx.db.account_health("ag-x").unwrap(), None);
    assert_eq!(fx.pool.health().state("ag-x"), HealthState::Healthy);
}
