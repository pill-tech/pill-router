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

use pill_router_acp::account_identity::{META_EMAIL, META_WORKSPACE_DOMAIN};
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
        display_name: None,
        context_window: None,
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
    // for routing, stored by the next evaluation.
    fx.lease("ws-p3", at("22:50"), Some("ok"), 20);
    fx.pool.health().heal("ws-p3");
    assert_eq!(fx.pool.health().excluded("ws-p3"), None);
    fx.evaluate(at("23:00"));
    assert_eq!(fx.state("ws-p3"), (HealthState::Healthy, None));
    // One seat served, so the domain does: every seat is released with it,
    // each with a new epoch, so the old failures count no more.
    for id in TENANT_A_SEATS {
        assert_eq!(fx.state(id), (HealthState::Healthy, None), "{id}");
        let rec = fx.db.account_health(id).unwrap().unwrap();
        assert_eq!(rec.epoch_at, Some(at("23:00")), "{id}");
        assert_eq!(rec.probe_due_at, None, "{id}");
    }
    assert_eq!(fx.events("ws-p3").last().unwrap(), "WS-P3: healthy again");
    let (summary, attention) = fx.monitor.summary();
    assert!(summary["drained_domains"].as_array().unwrap().is_empty());
    assert!(attention.is_empty(), "{attention:?}");
    fx.evaluate(at("23:10"));
    assert_eq!(fx.state("ws-p4"), (HealthState::Healthy, None));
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
    // The whole domain is released with it at once, and stays healthy across
    // the next evaluations: failures before the probe no longer count.
    for t in ["22:40", "22:41", "23:00", "23:30"] {
        if t != "22:40" {
            fx.evaluate(at(t));
        }
        for id in TENANT_A_SEATS {
            assert_eq!(fx.state(id), (HealthState::Healthy, None), "{t} {id}");
        }
        let (summary, attention) = fx.monitor.summary();
        assert!(attention.is_empty(), "{t}: {attention:?}");
        assert!(summary["drained_domains"].as_array().unwrap().is_empty());
    }
    let p5 = fx.db.account_health("ws-p5").unwrap().unwrap();
    assert_eq!((p5.epoch_at, p5.probe_due_at), (Some(at("22:40")), None));
    assert!(
        fx.monitor
            .due_probes(at("22:30") + Duration::hours(6))
            .unwrap()
            .is_empty()
    );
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
            // Requests are enough here, unlike for a domain's recorded use.
            output_tokens: 0,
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

// ---------------------------------------------------------------- a domain cut off with quota left

use pill_router_acp::PollResult;
use pill_router_acp::pollers::apply_poll_result_at;
use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket};
use pill_router_core::usage_study::ReportedUsage;
use std::collections::BTreeSet;

const HEAVY: &str = "gemini-4-neon";
const CUT: [&str; 5] = ["ws-1", "ws-2", "ws-3", "ws-4", "ws-5"];
const DRAINED: (HealthState, Option<HealthReason>) =
    (HealthState::Broken, Some(HealthReason::TenantDrain));
const HEALTHY: (HealthState, Option<HealthReason>) = (HealthState::Healthy, None);

/// Minutes into the fixture day.
fn m(mins: i64) -> DateTime<Utc> {
    at("00:00") + Duration::minutes(mins)
}

/// Five seats of one domain, a personal account on another plan and one seat
/// of another domain; first evaluated at 00:00.
fn cut_with(prober: FakeProber, tweak: impl FnOnce(&mut RouterConfig)) -> Fx {
    cut_and(Vec::new(), prober, tweak)
}

/// [`cut_with`], and the accounts `more`.
fn cut_and(
    more: Vec<(AccountConfig, Option<&str>)>,
    prober: FakeProber,
    tweak: impl FnOnce(&mut RouterConfig),
) -> Fx {
    let mut accounts: Vec<_> = CUT.iter().map(|id| (ws(id), Some("example.com"))).collect();
    let ultra = account(
        "ag-ultra",
        SubscriptionProvider::Antigravity,
        "g1-ultra-tier",
    );
    accounts.push((ultra, None));
    accounts.push((ws("ws-other"), Some(TENANT_B)));
    accounts.extend(more);
    let fx = fixture_with(accounts, prober, |c| {
        c.models
            .push(route(HEAVY, SubscriptionProvider::Antigravity));
        tweak(c);
    });
    fx.evaluate(m(0));
    fx
}

fn cut() -> Fx {
    cut_with(FakeProber::default(), |_| {})
}

fn failing_prober(text: Option<&'static str>, passes: &[bool]) -> FakeProber {
    let mut script: VecDeque<bool> = passes.iter().copied().collect();
    script.extend([false; 40]);
    FakeProber {
        script: Mutex::new(script),
        fail_text: text,
        ..Default::default()
    }
}

impl Fx {
    /// A poll of `id` sent and answered at `t`: the Gemini 5 h and weekly
    /// windows used `five` and `week` percent.
    fn poll(&self, id: &str, t: DateTime<Utc>, five: f64, week: f64) {
        self.poll_sent(id, t, t, five, week);
    }

    fn poll_sent(&self, id: &str, sent: DateTime<Utc>, t: DateTime<Utc>, five: f64, week: f64) {
        self.clock.set(t);
        let window = |kind, used, hours| {
            let reset = Some(at("00:00") + Duration::hours(hours));
            QuotaBucket::new(BucketKey::scoped(kind, "gemini"), used, reset)
        };
        let r = PollResult {
            buckets: vec![
                window(BucketKind::FamilyFiveHour, five, 24 * 20),
                window(BucketKind::FamilySevenDay, week, 24 * 21),
            ],
            plan_tier: Some(self.acct(id).plan_tier),
            ..Default::default()
        };
        apply_poll_result_at(&self.pool, &self.db, &self.acct(id), &r, Some(sent)).unwrap();
    }

    /// A lease of `id` for the heavy model, refused for quota at `t`.
    fn refuse(&self, id: &str, t: DateTime<Utc>) {
        self.refuse_on(id, t, HEAVY);
    }

    fn refuse_on(&self, id: &str, t: DateTime<Utc>, model: &str) {
        let lease = self.lease_id();
        for (kind, when) in [
            (LedgerKind::Lease, t - Duration::seconds(3)),
            (LedgerKind::Feedback, t),
            (LedgerKind::Limit, t),
        ] {
            let mut e = NewLedgerEntry::new(when, kind, SOURCE_GRANT, id);
            e.lease_id = Some(lease.clone());
            e.model = Some(model.into());
            if kind != LedgerKind::Lease {
                e.outcome = Some("quota_exhausted".into());
            }
            self.db.insert_ledger_entry(&e).unwrap();
        }
    }

    /// Refused at `t` with room: polled a minute before and two after.
    fn refused_with_room(&self, id: &str, t: DateTime<Utc>) {
        self.poll(id, t - Duration::minutes(1), 0.0, 30.0);
        self.refuse(id, t);
        self.poll(id, t + Duration::minutes(2), 0.0, 30.0);
    }

    /// A `usage` report arriving at `t` for output that began at `from`.
    fn used(&self, id: &str, from: DateTime<Utc>, t: DateTime<Utc>, output: u64) {
        let mut e = NewLedgerEntry::new(t, LedgerKind::Feedback, SOURCE_GRANT, id);
        e.outcome = Some("usage".into());
        e.interval_start = Some(from);
        e.interval_end = Some(t);
        e.usage = Some(ReportedUsage {
            output: Some(output),
            ..Default::default()
        });
        self.db.insert_ledger_entry(&e).unwrap();
    }

    fn rec(&self, id: &str) -> HealthRecord {
        self.db.account_health(id).unwrap().unwrap()
    }

    /// Whether every seat of the cut domain is flagged; never only some.
    fn is_cut(&self) -> bool {
        let out = CUT.iter().filter(|id| self.state(id) == DRAINED).count();
        assert!(out == 0 || out == CUT.len(), "{out} of {}", CUT.len());
        let (summary, _) = self.monitor.summary();
        let flagged = summary["drained_domains"].as_array().unwrap();
        assert_eq!(flagged.len(), usize::from(out > 0), "{flagged:?}");
        out > 0
    }

    /// The first three seats refused with room at 01:00, 01:20 and 01:40
    /// while the personal account serves, and evaluated at 01:45.
    fn cut_off(&self) {
        self.used("ag-ultra", m(90), m(90), 500);
        for (i, id) in CUT.iter().take(3).enumerate() {
            self.refused_with_room(id, m(60 + 20 * i as i64));
        }
        self.evaluate(m(105));
        assert!(self.is_cut());
    }

    async fn run_due(&self, t: DateTime<Utc>) -> Vec<(String, ProbeResult)> {
        self.clock.set(t);
        let mut out = Vec::new();
        for (id, trigger) in self.monitor.due_probes(t).unwrap() {
            assert_eq!(trigger, TRIGGER_RECHECK);
            let (r, _) = self.monitor.probe_now(&id, trigger).await.unwrap();
            out.push((id, r));
        }
        out
    }
}

/// Must prove 1: one refusal per seat, spread over most of two hours, the 5 h
/// window empty and 16-36% of the week used.
#[tokio::test]
async fn a_domain_refused_with_room_is_flagged_at_the_third_seat_and_tested_as_one() {
    let fx = cut_with(failing_prober(None, &[]), |_| {});
    let refusals = [60, 75, 130, 150, 165];
    let week = [16.0, 21.0, 26.0, 31.0, 36.0];
    let mut flagged_at = None;
    let mut tests: Vec<(i64, String)> = Vec::new();
    for t in (5..=132 + 24 * 60).step_by(1) {
        if t % 5 == 0 {
            for (id, w) in CUT.iter().zip(week) {
                fx.poll(id, m(t), 0.0, w);
            }
        }
        if t % 30 == 0 {
            fx.used("ag-ultra", m(t), m(t), 100);
        }
        if let Some(i) = refusals.iter().position(|r| *r == t)
            && fx.pool.health().excluded(CUT[i]).is_none()
        {
            fx.refuse(CUT[i], m(t));
        }
        fx.evaluate(m(t));
        if fx.is_cut() {
            flagged_at.get_or_insert(t);
        }
        // Once out, it never comes back on its own.
        assert_eq!(fx.is_cut(), flagged_at.is_some(), "{t}");
        let ran = fx.run_due(m(t)).await;
        assert!(ran.len() <= 1, "{t}: {ran:?}");
        tests.extend(ran.into_iter().map(|(id, _)| (t, id)));
    }
    // Refused at 130, judged by the poll at 135: not at the second seat.
    let flagged = flagged_at.unwrap();
    assert_eq!(flagged, 135);
    assert!((4..=5).contains(&tests.len()), "{tests:?}");
    assert_eq!(tests[0].0, flagged + 5 * 60);
    assert!(
        tests.windows(2).all(|w| w[1].0 - w[0].0 == 5 * 60),
        "{tests:?}"
    );
    let seats: BTreeSet<&String> = tests.iter().map(|(_, id)| id).collect();
    assert_eq!(seats.len(), tests.len(), "{tests:?}");
    // Every held seat shows the same next test.
    let next = m(tests.last().unwrap().0 + 5 * 60);
    for id in CUT {
        assert_eq!(fx.rec(id).probe_due_at, Some(next), "{id}");
        let v = fx.monitor.view(&fx.acct(id));
        assert_eq!(v["next_probe_at"], serde_json::json!(next), "{id}");
        assert!(v["next_release_at"].is_null());
        assert!(!v.to_string().contains("last_use_at"), "{v}");
    }
}

/// Must prove 2: seats that spend their own windows are never a cut-off
/// domain, however many at once and however idle the rest.
#[test]
fn seats_that_spend_their_own_windows_are_never_flagged() {
    let ids: Vec<String> = (0..24).map(|i| format!("ws-{i:02}")).collect();
    let mut accounts: Vec<_> = ids.iter().map(|id| (ws(id), Some("example.com"))).collect();
    accounts.push((
        account(
            "ag-ultra",
            SubscriptionProvider::Antigravity,
            "g1-ultra-tier",
        ),
        None,
    ));
    let fx = fixture(accounts, |_| {});
    fx.evaluate(m(0));
    // 14 seats spend their 5 h window from 60 to 112; all of them, and the
    // other ten, their week from 600 on.
    let short = |i: usize| 60 + 4 * i as i64;
    let long = |i: usize| 600 + 2 * i as i64;
    for t in (5..=1500).step_by(5) {
        fx.used("ag-ultra", m(t), m(t), 100);
        for (i, id) in ids.iter().enumerate() {
            let spent = |at: i64, hours: i64| t > at && t <= at + hours * 60;
            let five = match i {
                _ if i >= 14 => 0.0,
                _ if spent(short(i), 5) => 100.0,
                _ if t <= short(i) => 70.0,
                // Five hours later it reads empty again.
                _ => 0.0,
            };
            // The week reads empty again by the end, too.
            let week = match t {
                _ if spent(long(i), 10) => 100.0,
                _ if t <= long(i) => 80.0,
                _ => 0.0,
            };
            for at in [short(i), long(i)] {
                if (t - 5..t).contains(&at) && (at != short(i) || i < 14) {
                    fx.refuse(id, m(at));
                }
            }
            fx.poll(id, m(t), five, week);
        }
        fx.evaluate(m(t));
        for id in &ids {
            assert_eq!(fx.state(id), HEALTHY, "{t} {id}");
        }
    }
}

/// Must prove 3, and what else leaves room unproven.
#[test]
fn a_refusal_counts_only_when_the_windows_had_room_then() {
    type Refused<'a> = &'a dyn Fn(&Fx, &str, i64);
    let cases: [(&str, Refused); 6] = [
        ("spent by the next poll", &|fx, id, t| {
            fx.poll(id, m(t - 1), 85.0, 30.0);
            fx.refuse(id, m(t));
            fx.poll(id, m(t + 2), 100.0, 30.0);
            fx.evaluate(m(t + 3));
            // Empty again later: still judged as it was then.
            fx.poll(id, m(t + 4), 0.0, 30.0);
        }),
        ("spent before", &|fx, id, t| {
            fx.poll(id, m(t - 1), 95.0, 30.0);
            fx.refuse(id, m(t));
            fx.poll(id, m(t + 2), 0.0, 30.0);
        }),
        ("no reading before", &|fx, id, t| {
            fx.refuse(id, m(t));
            fx.poll(id, m(t + 2), 0.0, 30.0);
        }),
        ("no poll since", &|fx, id, t| {
            fx.poll(id, m(t - 1), 0.0, 30.0);
            fx.refuse(id, m(t));
        }),
        ("only a poll sent before", &|fx, id, t| {
            fx.poll(id, m(t - 5), 0.0, 30.0);
            fx.refuse(id, m(t));
            fx.poll_sent(id, m(t - 1), m(t + 2), 0.0, 31.0);
        }),
        ("the reading was kept, not read", &|fx, id, t| {
            fx.poll(id, m(t - 1), 0.0, 30.0);
            fx.refuse(id, m(t));
            let r = PollResult {
                buckets: fx.db.load_buckets(id).unwrap(),
                carried: vec![
                    "family_five_hour:gemini".into(),
                    "family_seven_day:gemini".into(),
                ],
                ..Default::default()
            };
            fx.clock.set(m(t + 2));
            let sent = Some(m(t + 2));
            apply_poll_result_at(&fx.pool, &fx.db, &fx.acct(id), &r, sent).unwrap();
        }),
    ];
    for (why, refused) in cases {
        let fx = cut();
        fx.used("ag-ultra", m(150), m(150), 500);
        for (i, id) in CUT.iter().enumerate() {
            refused(&fx, id, 60 + 20 * i as i64);
        }
        for t in [160, 170, 300] {
            fx.evaluate(m(t));
            assert!(!fx.is_cut(), "{why} at {t}");
        }
    }
}

/// Must prove 4.
#[test]
fn only_recorded_use_since_the_refusals_stops_the_flag() {
    let flagged = |what: &dyn Fn(&Fx)| {
        let fx = cut();
        fx.used("ag-ultra", m(90), m(90), 500);
        for (i, id) in CUT.iter().take(3).enumerate() {
            fx.refused_with_room(id, m(60 + 20 * i as i64));
        }
        what(&fx);
        fx.evaluate(m(120));
        fx.is_cut()
    };
    assert!(flagged(&|_| {}));
    // A lease nobody reported on: it may have served nothing.
    assert!(flagged(&|fx| fx.lease("ws-4", m(105), None, 0)));
    // A report without tokens says as little.
    assert!(flagged(&|fx| fx.used("ws-4", m(105), m(106), 0)));
    assert!(!flagged(&|fx| fx.used("ws-4", m(105), m(106), 10)));
    assert!(!flagged(&|fx| fx.lease("ws-4", m(105), Some("ok"), 30)));
    assert!(!flagged(&|fx| fx
        .pool
        .health()
        .note_success("ws-4", m(105))));
    // Reported now, used before the first refusal.
    assert!(flagged(&|fx| fx.used("ws-4", m(50), m(110), 10)));
    // Used between the refusals: two of them are left, too few of five.
    assert!(!flagged(&|fx| fx.used("ws-4", m(70), m(110), 10)));
}

#[test]
fn data_plane_use_from_before_a_restart_still_counts() {
    let fx = cut();
    fx.used("ag-ultra", m(90), m(90), 500);
    fx.pool.health().note_success("ws-4", m(105));
    fx.evaluate(m(106));
    let after = fx.restarted();
    for (i, id) in CUT.iter().take(3).enumerate() {
        after.refused_with_room(id, m(60 + 20 * i as i64));
    }
    after.evaluate(m(120));
    assert!(!after.is_cut());
}

/// Must prove 5.
#[test]
fn a_domain_is_flagged_only_while_antigravity_serves_someone_else() {
    let refused = |fx: &Fx| {
        for (i, id) in CUT.iter().take(3).enumerate() {
            fx.refused_with_room(id, m(60 + 20 * i as i64));
        }
        fx.evaluate(m(105));
        fx.is_cut()
    };
    // Nobody serves anywhere: Google may be down.
    let fx = cut();
    assert!(!refused(&fx));
    // Use before the first refusal says nothing about the time since.
    let fx = cut();
    fx.used("ag-ultra", m(55), m(56), 500);
    assert!(!refused(&fx));
    // Nor does another provider's.
    let fx = cut_with(FakeProber::default(), |c| {
        c.accounts
            .push(account("cc-1", SubscriptionProvider::ClaudeCode, "max_20x"));
    });
    fx.pool.health().note_success("cc-1", m(90));
    assert!(!refused(&fx));
    // An account on another plan serves, none on this one.
    let fx = cut();
    fx.used("ag-ultra", m(90), m(90), 500);
    assert!(refused(&fx));
    // It stops too, and the evidence ages out: the hold stays.
    for h in 2..100 {
        fx.evaluate(m(h * 60));
        assert!(fx.is_cut(), "{h} h");
    }
}

/// A domain found by the older rule is held the same way.
#[test]
fn a_domain_drained_by_failures_is_held_too() {
    let fx = dec16();
    fx.evaluate(at("22:30"));
    // The last use anywhere was at 22:30.
    for h in 1..72 {
        fx.evaluate(at("22:30") + Duration::hours(h));
        for id in TENANT_A_SEATS {
            assert_eq!(fx.state(id), DRAINED, "{h} h: {id}");
        }
    }
    let (summary, _) = fx.monitor.summary();
    assert_eq!(summary["drained_domains"][0]["domain"], TENANT_A);
}

impl Fx {
    /// The same database read by a new process.
    fn restarted(&self) -> Fx {
        let pool = Arc::new(ModelPoolRouter::new(Arc::new(self.clock.clone())));
        for a in &self.config.current().accounts {
            let buckets = self.db.load_buckets(&a.id).unwrap();
            let q = pill_router_core::quota::AccountQuota::restored(
                &a.id,
                a.provider,
                buckets,
                pool.now(),
            );
            pool.quotas().upsert(q);
        }
        let prober = Arc::new(failing_prober(None, &[]));
        let monitor = Arc::new(HealthMonitor::new(
            self.config.clone(),
            self.db.clone(),
            pool.clone(),
            prober.clone(),
        ));
        monitor.restore().unwrap();
        let seq = Mutex::new(*self.seq.lock());
        Fx {
            db: self.db.clone(),
            pool,
            clock: self.clock.clone(),
            config: self.config.clone(),
            prober,
            monitor,
            seq,
        }
    }
}

/// Must prove 6.
#[tokio::test]
async fn a_restart_changes_nothing_about_a_held_domain() {
    let fx = cut_with(failing_prober(None, &[]), |_| {});
    fx.cut_off();
    let due = m(105 + 300);
    // Before the first test, in the middle of one, and between two.
    fx.clock.set(m(200));
    let fx = fx.restarted();
    assert!(fx.is_cut(), "before the first evaluation");
    assert!(fx.pool.health().excluded("ws-5").is_some());
    fx.evaluate(m(201));
    assert!(fx.is_cut());
    assert_eq!(fx.rec("ws-1").probe_due_at, Some(due));
    assert!(fx.monitor.due_probes(m(404)).unwrap().is_empty());
    let picked = fx.monitor.due_probes(due).unwrap();
    assert_eq!(picked.len(), 1);
    fx.clock.set(due);
    let fx = fx.restarted();
    for t in [406, 410, 500, 704] {
        fx.evaluate(m(t));
        assert!(fx.is_cut());
        assert!(fx.monitor.due_probes(m(t)).unwrap().is_empty(), "{t}");
    }
    let ran = fx.run_due(due + Duration::hours(5)).await;
    assert_eq!(ran.len(), 1);
    assert_ne!(ran[0].0, picked[0].0, "the next seat");
    // Down for two days: one test, not one per missed turn.
    let later = m(105 + 48 * 60);
    fx.clock.set(later);
    let fx = fx.restarted();
    fx.evaluate(later);
    assert_eq!(fx.run_due(later).await.len(), 1);
    fx.evaluate(later + Duration::minutes(1));
    assert!(fx.run_due(later + Duration::minutes(1)).await.is_empty());
}

/// Must prove 7.
#[tokio::test]
async fn a_held_domain_is_tested_on_the_refused_model_and_released_as_one() {
    for manual in [false, true] {
        let fx = cut_with(failing_prober(None, &[false, true]), |_| {});
        // An older refusal of a lighter model is not the one to test.
        fx.refuse_on("ws-5", m(30), "gemini-3-flash");
        fx.cut_off();
        let due = m(105 + 300);
        let ran = fx.run_due(due).await;
        assert_eq!(ran[0].1.error_class, Some(ProbeErrorClass::Quota));
        assert!(fx.is_cut(), "a quota failure releases none");
        fx.evaluate(due + Duration::minutes(1));
        assert!(fx.is_cut());
        let again = due + Duration::hours(5);
        if manual {
            let sooner = again - Duration::hours(1);
            fx.clock.set(sooner);
            fx.monitor.probe_now("ws-2", TRIGGER_MANUAL).await.unwrap();
        } else {
            assert!(fx.run_due(again).await[0].1.ok);
        }
        for (_, _, models) in fx.prober.calls.lock().iter() {
            assert_eq!(*models, ProbeModels::Exact(HEAVY.into()));
        }
        // Every seat at once, each with a new epoch.
        for t in [None, Some(again + Duration::minutes(1))] {
            if let Some(t) = t {
                fx.evaluate(t);
            }
            assert!(!fx.is_cut());
            for id in CUT {
                assert_eq!(fx.state(id), HEALTHY, "{id}");
                assert!(fx.rec(id).epoch_at.unwrap() > due, "{id}");
                assert_eq!(fx.pool.health().excluded(id), None);
            }
        }
        assert!(
            fx.monitor
                .due_probes(again + Duration::days(1))
                .unwrap()
                .is_empty()
        );
    }
    // Nothing routes the refused model any more: the usual list.
    let fx = cut_with(failing_prober(None, &[]), |c| {
        c.models.retain(|r| r.model != HEAVY);
        c.catalog.enabled = false;
    });
    fx.cut_off();
    fx.run_due(m(105 + 300)).await;
    let calls = fx.prober.calls.lock();
    assert_eq!(
        calls[0].2,
        ProbeModels::Candidates(vec!["gemini-3-flash".into()])
    );
}

/// A refused model the harness no longer runs would hold its domain for good:
/// after one test found that, the usual models follow it.
#[tokio::test]
async fn a_retired_model_does_not_hold_a_domain_for_good() {
    let text =
        Some("Model 'gemini-4-neon' is not available for the current authentication method.");
    let fx = cut_with(failing_prober(text, &[false, true]), |_| {});
    fx.cut_off();
    let ran = fx.run_due(m(105 + 300)).await;
    let class = ran[0].1.error_class;
    assert_eq!(class, Some(ProbeErrorClass::ModelDisabled));
    fx.evaluate(m(406));
    assert!(fx.is_cut());
    assert_eq!(fx.rec("ws-1").probe_due_at, Some(m(105 + 600)));
    assert!(fx.run_due(m(105 + 600)).await[0].1.ok);
    assert!(!fx.is_cut());
    let calls = fx.prober.calls.lock();
    assert_eq!(calls[0].2, ProbeModels::Exact(HEAVY.into()));
    let ProbeModels::Candidates(models) = &calls[1].2 else {
        panic!("{:?}", calls[1].2);
    };
    assert_eq!(models[..2], [HEAVY, "gemini-3-flash"]);
}

#[test]
fn recorded_use_releases_the_whole_domain() {
    let fx = cut();
    fx.cut_off();
    // Used before the hold, reported during it: not yet.
    fx.used("ws-4", m(50), m(110), 10);
    fx.lease("ws-5", m(104), None, 0);
    fx.evaluate(m(115));
    assert!(fx.is_cut());
    fx.used("ws-4", m(120), m(121), 10);
    fx.evaluate(m(122));
    assert!(!fx.is_cut());
    for id in CUT {
        assert_eq!(fx.state(id), HEALTHY, "{id}");
        assert_eq!(fx.rec(id).epoch_at, Some(m(122)), "{id}");
    }
    // The refusals from before count no more.
    fx.evaluate(m(130));
    assert!(!fx.is_cut());
}

/// A suspended account is not freed with its domain.
#[tokio::test]
async fn a_test_that_fails_for_the_account_itself_marks_only_that_account() {
    let text = Some("403: account suspended for violating the terms of service");
    let fx = cut_with(failing_prober(text, &[false, true]), |_| {});
    fx.cut_off();
    let due = m(105 + 300);
    let bad = fx.run_due(due).await[0].0.clone();
    let own = (HealthState::Broken, Some(HealthReason::ProbeFailed));
    for t in [406, 700] {
        fx.evaluate(m(t));
        for id in CUT {
            let want = if id == bad { own } else { DRAINED };
            assert_eq!(fx.state(id), want, "{t} {id}");
        }
    }
    // It is named on its own, the other four with their domain.
    let (summary, attention) = fx.monitor.summary();
    let seats = summary["drained_domains"][0]["accounts"]
        .as_array()
        .unwrap();
    assert_eq!(seats.len(), 4);
    assert_eq!(attention.len(), 2);
    let ran = fx.run_due(due + Duration::hours(5)).await;
    assert!(ran[0].1.ok && ran[0].0 != bad);
    fx.evaluate(m(710));
    for id in CUT {
        let want = if id == bad { own } else { HEALTHY };
        assert_eq!(fx.state(id), want, "{id}");
    }
}

#[tokio::test]
async fn a_timeout_or_harness_error_keeps_the_hold() {
    let fx = cut_with(failing_prober(Some("probe timed out"), &[]), |_| {});
    fx.cut_off();
    let mut seats = BTreeSet::new();
    for i in 1..=5 {
        let t = m(105 + 300 * i);
        fx.evaluate(t);
        let ran = fx.run_due(t).await;
        assert_eq!(ran.len(), 1);
        seats.insert(ran[0].0.clone());
        assert!(fx.is_cut());
    }
    assert_eq!(seats.len(), CUT.len());
}

#[test]
fn a_seat_that_joins_or_signs_in_again_is_held_too() {
    let fx = cut();
    fx.cut_off();
    let due = Some(m(105 + 300));
    fx.monitor.start_epoch("ws-2", m(110)).unwrap();
    // One turned off and on again, and a new one.
    let set = |id: &str, on: bool| {
        fx.config
            .update(|c| {
                c.accounts.iter_mut().find(|a| a.id == id).unwrap().enabled = on;
                Ok(())
            })
            .unwrap();
    };
    set("ws-3", false);
    fx.evaluate(m(112));
    set("ws-3", true);
    let new = ws("ws-new");
    fx.db
        .upsert_account(&new.id, new.provider, "", "active")
        .unwrap();
    let vault = Vault::new(MasterKey::generate());
    fx.db
        .set_account_credential(&vault, &new.id, &SecretString::new("cred"), None)
        .unwrap();
    fx.db
        .set_account_meta(&new.id, META_WORKSPACE_DOMAIN, "example.com")
        .unwrap();
    fx.config
        .update(|c| {
            c.accounts.push(new.clone());
            Ok(())
        })
        .unwrap();
    fx.evaluate(m(114));
    for id in CUT.into_iter().chain(["ws-new"]) {
        assert_eq!(fx.state(id), DRAINED, "{id}");
        assert_eq!(fx.rec(id).probe_due_at, due, "{id}");
    }
    // Every seat signed out at once: the domain is still held when they
    // come back.
    let status = |s: &str| {
        for id in CUT.into_iter().chain(["ws-new"]) {
            fx.db.set_account_status(id, s, None).unwrap();
        }
    };
    status("needs_signin");
    fx.evaluate(m(120));
    assert_eq!(fx.state("ws-1").1, Some(HealthReason::Signin));
    status("active");
    for id in CUT {
        fx.monitor.start_epoch(id, m(130)).unwrap();
    }
    fx.evaluate(m(131));
    for id in CUT {
        assert_eq!(fx.state(id), DRAINED, "{id}");
        assert_eq!(fx.rec(id).probe_due_at, due, "{id}");
    }
    // Fewer than two seats enabled: no domain left to hold.
    for id in ["ws-1", "ws-2", "ws-3", "ws-4", "ws-new"] {
        set(id, false);
    }
    fx.evaluate(m(140));
    let (summary, _) = fx.monitor.summary();
    assert!(summary["drained_domains"].as_array().unwrap().is_empty());
}

/// Without a test coming, each seat is released at its own re-check time.
#[test]
fn without_automatic_tests_each_seat_is_released_as_before() {
    let off: [fn(&mut RouterConfig); 2] = [
        |c| c.health.probe = false,
        |c| c.health.auto_probe_providers.clear(),
    ];
    for tweak in off {
        let fx = cut_with(FakeProber::default(), tweak);
        fx.cut_off();
        let due = m(105 + 300);
        assert_eq!(fx.rec("ws-1").probe_due_at, Some(due));
        assert!(fx.monitor.due_probes(due).unwrap().is_empty());
        assert_eq!(fx.monitor.release_due(due).unwrap().len(), 5);
        for t in [406, 420] {
            fx.evaluate(m(t));
            for id in CUT {
                let want = (HealthState::Suspect, Some(HealthReason::TenantDrain));
                assert_eq!(fx.state(id), want, "{t} {id}");
            }
        }
    }
}

#[test]
fn a_cut_off_domain_is_only_flagged_without_enforcement() {
    let fx = cut_with(FakeProber::default(), |c| c.health.enforce = false);
    fx.cut_off();
    for id in CUT {
        assert_eq!(fx.pool.health().excluded(id), None);
        assert_eq!(fx.pool.health().rank(id), 0);
    }
    assert!(fx.monitor.excluded_until(m(106)).is_empty());
}

/// The daily cap holds per seat, and the shown time says so.
#[tokio::test]
async fn a_domain_out_of_tests_for_the_day_waits_for_the_next() {
    let fx = cut_with(failing_prober(None, &[]), |c| {
        c.health.probe_daily_cap = 1;
        c.health.probe_backoff_hours = vec![1];
    });
    fx.cut_off();
    let mut ran = Vec::new();
    for t in (106..24 * 60).step_by(1) {
        fx.evaluate(m(t));
        ran.extend(fx.run_due(m(t)).await);
    }
    assert_eq!(ran.len(), CUT.len());
    assert_eq!(fx.rec("ws-1").probe_due_at, Some(m(24 * 60)));
    fx.evaluate(m(24 * 60));
    assert_eq!(fx.run_due(m(24 * 60)).await.len(), 1);
}

// ---------------------------------------------------------------- use that arrives late

use pill_router_core::account_health::DomainEvidence;
use pill_router_core::usage::UsageRecord;

impl Fx {
    /// The first four seats refused with room, 20 minutes apart from 01:00,
    /// and first evaluated at 02:05: three of the five are enough, so the
    /// evidence rests on the second refusal, at 01:20.
    fn cut_off_by_four(&self) {
        self.used("ag-ultra", m(90), m(90), 500);
        for (i, id) in CUT.iter().take(4).enumerate() {
            self.refused_with_room(id, m(60 + 20 * i as i64));
        }
        self.evaluate(m(125));
        assert!(self.is_cut());
    }

    /// A data-plane turn on `id` that ended at `t`, as the usage rollups keep
    /// it.
    fn rolled_up(&self, id: &str, t: DateTime<Utc>) {
        self.rolled_up_with(id, t, 10);
    }

    fn rolled_up_with(&self, id: &str, t: DateTime<Utc>, output_tokens: u64) {
        self.db
            .record_usage(&UsageRecord {
                ts: t,
                model: HEAVY.into(),
                target: format!("acct:{id}"),
                requests: 1,
                output_tokens,
                ..Default::default()
            })
            .unwrap();
    }

    fn set_probe(&self, on: bool) {
        self.config
            .update(|c| {
                c.health.probe = on;
                Ok(())
            })
            .unwrap();
    }

    /// Store `id` as a router from before holds left it: `state` since `t`,
    /// nothing known of its domain.
    fn stored_before_holds(
        &self,
        id: &str,
        (state, reason): (HealthState, Option<HealthReason>),
        t: DateTime<Utc>,
    ) {
        let mut rec = self.rec(id);
        rec.epoch_at = Some(m(0));
        rec.set_state(state, reason, t);
        rec.drain = DomainEvidence::default();
        rec.probe_due_at = (state == HealthState::Broken).then(|| t + Duration::hours(5));
        self.db.put_account_health(&rec).unwrap();
    }
}

#[test]
fn use_reported_after_the_flag_ends_the_hold_when_it_would_have_prevented_it() {
    type Late<'a> = &'a dyn Fn(&Fx);
    let cases: [(&str, Late, bool); 7] = [
        (
            "began before the flag, reported after it",
            &|fx| {
                let mut e = NewLedgerEntry::new(m(140), LedgerKind::Feedback, SOURCE_GRANT, "ws-5");
                e.outcome = Some("usage".into());
                e.interval_start = Some(m(122));
                e.interval_end = Some(m(124));
                e.usage = Some(ReportedUsage {
                    output: Some(10),
                    ..Default::default()
                });
                fx.db.insert_ledger_entry(&e).unwrap();
            },
            true,
        ),
        (
            "ran while the flag was raised",
            &|fx| fx.used("ws-5", m(122), m(140), 10),
            true,
        ),
        (
            "a data-plane turn that did",
            &|fx| {
                fx.clock.set(m(140));
                fx.pool.observe_success("acct:ws-5", m(122));
            },
            true,
        ),
        (
            "leaves one refusal too few",
            &|fx| fx.used("ws-5", m(80), m(140), 10),
            true,
        ),
        (
            "leaves enough of them",
            &|fx| fx.used("ws-5", m(79), m(140), 10),
            false,
        ),
        (
            "from before them all",
            &|fx| fx.used("ws-5", m(59), m(140), 10),
            false,
        ),
        (
            "nothing served",
            &|fx| fx.used("ws-5", m(122), m(140), 0),
            false,
        ),
    ];
    for (why, late, released) in cases {
        for restart in [false, true] {
            let mut fx = cut();
            fx.cut_off_by_four();
            for id in CUT {
                let d = fx.rec(id).drain;
                assert_eq!((d.held_since, d.rests_on), (Some(m(125)), Some(m(80))));
                // Tested from the flag on, not from the evidence.
                assert_eq!(fx.rec(id).probe_due_at, Some(m(125 + 300)));
            }
            if restart {
                fx = fx.restarted();
                fx.evaluate(m(130));
            }
            late(&fx);
            fx.evaluate(m(141));
            assert_eq!(!fx.is_cut(), released, "{why}, restart: {restart}");
            // And it stays so.
            fx.evaluate(m(150));
            assert_eq!(!fx.is_cut(), released, "{why}, restart: {restart}");
        }
    }
}

#[test]
fn a_hold_noted_without_its_evidence_time_falls_back_to_its_start() {
    for (from, released) in [(122, false), (125, true)] {
        let fx = cut();
        fx.cut_off_by_four();
        for id in CUT {
            let mut rec = fx.rec(id);
            rec.drain.rests_on = None;
            fx.db.put_account_health(&rec).unwrap();
        }
        fx.used("ws-5", m(from), m(140), 10);
        fx.evaluate(m(141));
        assert_eq!(!fx.is_cut(), released, "{from}");
    }
}

/// A seat that joins during the hold can end it with the same use.
#[test]
fn a_seat_that_joins_a_held_domain_gets_its_evidence_time() {
    let fx = cut();
    let set = |on: bool| {
        fx.config
            .update(|c| {
                c.accounts
                    .iter_mut()
                    .find(|a| a.id == "ws-5")
                    .unwrap()
                    .enabled = on;
                Ok(())
            })
            .unwrap();
    };
    set(false);
    fx.used("ag-ultra", m(90), m(90), 500);
    for (i, id) in CUT.iter().take(3).enumerate() {
        fx.refused_with_room(id, m(60 + 20 * i as i64));
    }
    fx.evaluate(m(105));
    assert_eq!(fx.rec("ws-5").drain.rests_on, None);
    // Two of four seats are enough.
    let want = fx.rec("ws-1").drain.rests_on;
    assert_eq!(want, Some(m(80)));
    set(true);
    fx.evaluate(m(110));
    assert!(fx.is_cut());
    let d = fx.rec("ws-5").drain;
    assert_eq!((d.held_since, d.rests_on), (Some(m(105)), want));
}

/// The older rule rests on its window: six hours without a success.
#[test]
fn late_use_ends_a_hold_by_failures_when_it_falls_in_their_window() {
    for (from, released) in [("16:29", false), ("16:30", true), ("22:10", true)] {
        let fx = dec16();
        fx.evaluate(at("22:30"));
        assert_eq!(fx.rec("ws-p3").drain.rests_on, Some(at("16:30")));
        fx.used("ws-p3", at(from), at("22:40"), 10);
        for t in ["22:41", "22:50"] {
            fx.evaluate(at(t));
            let want = if released { HEALTHY } else { DRAINED };
            for id in TENANT_A_SEATS {
                assert_eq!(fx.state(id), want, "{from} {t} {id}");
            }
        }
    }
}

/// Use known when the older rule flagged the domain did not prevent it, so it
/// does not end the hold a minute later either.
#[test]
fn use_known_at_the_flag_never_ends_the_hold() {
    let accounts = vec![
        (ws("ws-x1"), Some(TENANT_C)),
        (ws("ws-x2"), Some(TENANT_C)),
        (ws("ws-b1"), Some(TENANT_B)),
    ];
    let fx = fixture(accounts, |_| {});
    fx.evaluate(at("00:00"));
    fx.lease("ws-b1", at("10:00"), Some("ok"), 30);
    fx.failing("ws-x1", at("09:30"), 3, 600);
    fx.failing("ws-x2", at("09:30"), 3, 600);
    // Tokens reported for a lease that was refused all the same.
    fx.used("ws-x1", at("09:50"), at("09:51"), 10);
    for t in ["11:00", "11:01", "12:00", "14:00"] {
        fx.evaluate(at(t));
        for id in ["ws-x1", "ws-x2"] {
            assert_eq!(fx.state(id), DRAINED, "{t} {id}");
        }
    }
    // Later use does.
    fx.used("ws-x1", at("09:52"), at("14:05"), 10);
    fx.evaluate(at("14:06"));
    assert_eq!(fx.state("ws-x2"), HEALTHY);
}

// ---------------------------------------------------------------- which seat takes the test

#[tokio::test]
async fn seats_out_on_their_own_window_are_tested_last() {
    for (cap, want) in [
        (4, ["ws-4", "ws-5", "ws-4", "ws-5"]),
        // Out of tests for the day, the spent ones take their turn.
        (1, ["ws-4", "ws-5", "ws-1", "ws-2"]),
    ] {
        let fx = cut_with(failing_prober(None, &[]), |c| {
            c.health.probe_daily_cap = cap;
        });
        for id in &CUT[..3] {
            fx.poll(id, m(50), 0.0, 100.0);
        }
        fx.used("ag-ultra", m(75), m(75), 500);
        fx.refused_with_room("ws-4", m(60));
        fx.refused_with_room("ws-5", m(80));
        fx.evaluate(m(85));
        assert!(fx.is_cut());
        for (i, id) in want.into_iter().enumerate() {
            let t = m(85 + 300 * (i as i64 + 1));
            let ran = fx.run_due(t).await;
            assert_eq!(ran.len(), 1, "cap {cap}, test {i}");
            assert_eq!(ran[0].0, id, "cap {cap}, test {i}");
        }
    }
}

// ---------------------------------------------------------------- flags from before holds were kept

/// Flags, one per account, and the domains named as out.
fn flags(fx: &Fx) -> (Vec<String>, usize) {
    let (summary, attention) = fx.monitor.summary();
    let named = attention
        .iter()
        .filter(|a| a["kind"] == "account_health")
        .map(|a| a["account_id"].as_str().unwrap().to_string())
        .collect();
    (named, summary["drained_domains"].as_array().unwrap().len())
}

#[tokio::test]
async fn one_leftover_flag_does_not_hold_a_healthy_domain() {
    let fx = cut_with(failing_prober(None, &[]), |_| {});
    fx.stored_before_holds("ws-5", DRAINED, m(60));
    let after = fx.restarted();
    let alone = (vec!["ws-5".to_string()], 0);
    assert_eq!(flags(&after), alone, "before the first evaluation");
    for t in [200, 201, 359] {
        after.evaluate(m(t));
        for id in &CUT[..4] {
            assert_eq!(after.state(id), HEALTHY, "{t} {id}");
            assert_eq!(after.pool.health().excluded(id), None);
        }
        assert_eq!(after.state("ws-5"), DRAINED);
        assert_eq!(after.rec("ws-5").drain.held_since, None);
        assert_eq!(flags(&after), alone, "{t}");
        assert!(after.monitor.due_probes(m(t)).unwrap().is_empty());
    }
    // Re-checked by itself at its own time, on the usual model, and one
    // backoff step on when that fails.
    let ran = after.run_due(m(360)).await;
    assert_eq!(ran.len(), 1);
    assert_eq!(ran[0].0, "ws-5");
    let models = after.prober.calls.lock()[0].2.clone();
    assert!(matches!(models, ProbeModels::Candidates(_)), "{models:?}");
    let next = Some(m(360) + Duration::hours(10));
    assert_eq!(after.rec("ws-5").probe_due_at, next);
    after.evaluate(m(361));
    assert_eq!(after.rec("ws-5").probe_due_at, next);
    assert_eq!(after.state("ws-1"), HEALTHY);
}

/// The same when `probe` goes from `false` to `true`.
#[test]
fn turning_tests_on_does_not_hold_a_domain_that_recovered() {
    let fx = cut_with(FakeProber::default(), |c| c.health.probe = false);
    fx.cut_off();
    // All five are released at their re-check time; four serve quietly, one
    // is refused again.
    assert_eq!(fx.monitor.release_due(m(405)).unwrap().len(), 5);
    for id in &CUT[..4] {
        fx.lease(id, m(410), None, 0);
    }
    fx.refuse("ws-5", m(412));
    let recovered = |t: i64| {
        fx.evaluate(m(t));
        for id in &CUT[..4] {
            assert_eq!(fx.state(id), HEALTHY, "{t} {id}");
        }
        assert_eq!(fx.state("ws-5"), DRAINED, "{t}");
        assert_eq!(flags(&fx), (vec!["ws-5".to_string()], 0), "{t}");
    };
    recovered(420);
    fx.set_probe(true);
    recovered(421);
    recovered(430);
}

#[tokio::test]
async fn a_domain_all_flagged_before_holds_is_held() {
    let fx = cut_with(failing_prober(None, &[]), |_| {});
    for (i, id) in CUT.iter().enumerate().skip(1) {
        fx.stored_before_holds(id, DRAINED, m(60 + i as i64));
    }
    // One is blocked on its sign-in: that says nothing about the domain.
    let signed_out = (HealthState::Broken, Some(HealthReason::Signin));
    fx.stored_before_holds("ws-1", signed_out, m(30));
    fx.db
        .set_account_status("ws-1", "needs_signin", None)
        .unwrap();
    let after = fx.restarted();
    assert_eq!(flags(&after), (vec![], 1), "before the first evaluation");
    for t in [200, 210] {
        after.evaluate(m(t));
        for id in &CUT[1..] {
            assert_eq!(after.state(id), DRAINED, "{t} {id}");
            let d = after.rec(id).drain;
            assert_eq!((d.held_since, d.rests_on), (Some(m(61)), Some(m(61))));
            assert_eq!(after.rec(id).probe_due_at, Some(m(361)), "{t} {id}");
        }
        assert_eq!(flags(&after), (vec![], 1), "{t}");
    }
    assert_eq!(after.run_due(m(361)).await.len(), 1);
}

/// Without a hold a drained seat is named by itself once its domain's
/// evidence is gone.
#[test]
fn a_leftover_drained_seat_is_flagged_on_its_own() {
    let fx = cut_with(FakeProber::default(), |c| c.health.probe = false);
    fx.cut_off();
    assert_eq!(flags(&fx), (vec![], 1));
    // Six hours after the refusals nothing says that the domain is out.
    fx.evaluate(m(480));
    let all: Vec<String> = CUT.iter().map(|id| id.to_string()).collect();
    for id in CUT {
        assert_eq!(fx.state(id), DRAINED, "{id}");
    }
    assert_eq!(flags(&fx), (all, 0));
    let (_, attention) = fx.monitor.summary();
    for a in &attention {
        assert_eq!(a["reason"], "TENANT_DRAIN");
        assert_eq!(a["state"], "broken");
        assert_eq!(a["domain"], "example.com");
    }
    // One serves again: the other four stay named.
    fx.lease("ws-2", m(485), Some("ok"), 30);
    fx.evaluate(m(490));
    let named = flags(&fx).0;
    assert_eq!(named, ["ws-1", "ws-3", "ws-4", "ws-5"]);
}

// ---------------------------------------------------------------- what proves room

impl Fx {
    /// A poll of `id` at `t` that reported these Gemini windows only.
    fn poll_only(&self, id: &str, t: DateTime<Utc>, windows: &[(BucketKind, f64)]) {
        self.clock.set(t);
        let reset = Some(at("00:00") + Duration::days(20));
        let r = PollResult {
            buckets: windows
                .iter()
                .map(|(kind, used)| {
                    QuotaBucket::new(BucketKey::scoped(*kind, "gemini"), *used, reset)
                })
                .collect(),
            plan_tier: Some(self.acct(id).plan_tier),
            ..Default::default()
        };
        apply_poll_result_at(&self.pool, &self.db, &self.acct(id), &r, Some(t)).unwrap();
    }
}

#[test]
fn room_is_not_proven_for_a_window_that_may_have_refilled_or_was_not_read() {
    type Poll<'a> = &'a dyn Fn(&Fx, &str, i64);
    let read = |fx: &Fx, id: &str, t: i64| fx.poll(id, m(t), 0.0, 30.0);
    let cases: [(&str, Poll, i64, bool); 4] = [
        ("a poll soon after", &read, 2, true),
        ("a poll just in time", &read, 298, true),
        ("a poll after five hours", &read, 305, false),
        (
            "no reading of the short window before",
            &|fx, id, t| fx.poll_only(id, m(t), &[(BucketKind::FamilySevenDay, 30.0)]),
            2,
            false,
        ),
    ];
    for (why, before, after, flagged) in cases {
        let fx = cut();
        for (i, id) in CUT.iter().take(3).enumerate() {
            let t = 60 + i as i64;
            before(&fx, id, t - 1);
            fx.refuse(id, m(t));
        }
        fx.used("ag-ultra", m(65), m(65), 500);
        for (i, id) in CUT.iter().take(3).enumerate() {
            fx.poll(id, m(60 + i as i64 + after), 0.0, 30.0);
        }
        fx.evaluate(m(63 + after));
        assert_eq!(fx.is_cut(), flagged, "{why}");
    }
}

/// The provider's summary can lag a refusal by a few seconds.
#[test]
fn a_poll_within_a_minute_of_the_refusal_does_not_judge_it() {
    // What the poll at 30 s and the one at 5 min read of the 5 h window.
    for (soon, later, flagged) in [
        (0.0, 0.0, true),
        (0.0, 100.0, false),
        // A reading in between still counts against room.
        (95.0, 0.0, false),
    ] {
        let fx = cut();
        for id in &CUT[..3] {
            fx.poll(id, m(59), 0.0, 30.0);
            fx.refuse(id, m(60));
            fx.poll(id, m(60) + Duration::seconds(30), soon, 30.0);
        }
        fx.used("ag-ultra", m(61), m(61), 500);
        fx.evaluate(m(61));
        assert!(!fx.is_cut(), "{soon} {later}");
        assert_eq!(fx.rec("ws-1").drain.refusal, None);
        for id in &CUT[..3] {
            fx.poll(id, m(65), later, 30.0);
        }
        fx.evaluate(m(66));
        assert_eq!(fx.is_cut(), flagged, "{soon} {later}");
        let judged = fx.rec("ws-1").drain.refusal.unwrap();
        assert_eq!((judged.at, judged.with_room), (m(60), flagged));
    }
}

// ---------------------------------------------------------------- use on record before a restart

/// A turn served just before a restart is only in the usage rollups, also for
/// an account whose older use is known.
#[test]
fn use_from_just_before_a_restart_is_recovered_once() {
    for turn in [None, Some(190)] {
        let fx = cut();
        fx.used("ws-4", m(10), m(11), 10);
        fx.evaluate(m(12));
        assert_eq!(fx.rec("ws-4").drain.last_use_at, Some(m(10)));
        for (i, id) in CUT.iter().take(3).enumerate() {
            fx.refused_with_room(id, m(60 + 20 * i as i64));
        }
        if let Some(t) = turn {
            fx.rolled_up("ws-4", m(t));
        }
        let after = fx.restarted();
        after.used("ag-ultra", m(195), m(195), 500);
        after.evaluate(m(200));
        assert_eq!(after.is_cut(), turn.is_none());
        // It ended in the hour from 03:00 on, so it began at 02:50 or later.
        let known = turn.map_or(m(10), |_| m(170));
        assert_eq!(after.rec("ws-4").drain.last_use_at, Some(known));
        // Every later turn is noted as it ends: the rollups are not asked
        // again.
        after.rolled_up("ws-4", m(250));
        after.evaluate(m(300));
        assert_eq!(after.rec("ws-4").drain.last_use_at, Some(known));
    }
}

/// A native turn that failed without output leaves a usage row too. It is no
/// use while the router runs, nor after a restart.
#[test]
fn a_failed_turn_from_before_a_restart_does_not_end_a_hold() {
    for (output, held) in [(0, true), (10, false)] {
        let fx = cut();
        fx.used("ag-ultra", m(660), m(660), 500);
        fx.refused_with_room("ws-1", m(605));
        fx.refused_with_room("ws-2", m(620));
        fx.poll("ws-3", m(689), 0.0, 30.0);
        fx.refuse("ws-3", m(690));
        fx.poll("ws-3", m(691), 0.0, 30.0);
        // Ended at 11:10, so from 10:50 at the earliest: after 10:05, which
        // the hold rests on.
        fx.rolled_up_with("ws-4", m(670), output);
        fx.evaluate(m(691));
        assert!(fx.is_cut(), "output {output}");
        assert_eq!(fx.rec("ws-1").drain.rests_on, Some(m(605)));
        fx.clock.set(m(720));
        let after = fx.restarted();
        for t in [720, 721, 740] {
            after.evaluate(m(t));
            assert_eq!(after.is_cut(), held, "output {output} at {t}");
        }
        let known = (!held).then(|| m(650));
        assert_eq!(after.rec("ws-4").drain.last_use_at, known);
    }
}

/// A domain flagged before use was kept, which has served since on the data
/// plane only, long before the six hours the rule looks at.
#[test]
fn a_flag_from_before_holds_looks_for_use_days_back() {
    let day = 24 * 60;
    for (turn, held) in [(None, true), (Some(-30), true), (Some(day), false)] {
        let fx = cut();
        for id in CUT {
            fx.stored_before_holds(id, DRAINED, m(60));
        }
        if let Some(t) = turn {
            fx.rolled_up("ws-4", m(t));
        }
        let after = fx.restarted();
        after.evaluate(m(4 * day));
        assert_eq!(after.is_cut(), held, "{turn:?}");
    }
}

// ---------------------------------------------------------------- a seat with no stored domain

/// A sixth seat of the cut domain, signed in before Google's name for its
/// domain was kept.
const MAILED: &str = "ws-mailed";

/// [`cut`] with [`MAILED`], of which not even the email is known yet.
fn cut_and_mailed() -> Fx {
    cut_and(vec![(ws(MAILED), None)], FakeProber::default(), |_| {})
}

impl Fx {
    fn set_email(&self, id: &str, email: &str) {
        self.db.set_account_meta(id, META_EMAIL, email).unwrap();
    }
}

#[test]
fn a_seat_known_by_its_email_is_counted_held_and_released_with_its_domain() {
    for serves in ["ws-4", MAILED] {
        let fx = cut_and_mailed();
        fx.set_email(MAILED, "Person@Example.com");
        fx.refused_with_room("ws-1", m(60));
        fx.refused_with_room("ws-2", m(80));
        fx.used("ag-ultra", m(84), m(84), 500);
        fx.evaluate(m(85));
        assert!(!fx.is_cut(), "two of six");
        // Its own refusal is the third, and three of six are enough.
        fx.refused_with_room(MAILED, m(100));
        fx.evaluate(m(105));
        assert!(fx.is_cut());
        let seats = || CUT.into_iter().chain([MAILED]);
        for id in seats() {
            let rec = fx.rec(id);
            assert_eq!(fx.state(id), DRAINED, "{id}");
            assert_eq!(rec.domain.as_deref(), Some("example.com"), "{id}");
            assert_eq!(rec.drain.held_since, Some(m(105)), "{id}");
            assert_eq!(rec.probe_due_at, Some(m(105 + 300)), "{id}");
        }
        let (summary, _) = fx.monitor.summary();
        let flagged = summary["drained_domains"][0]["accounts"].as_array();
        assert_eq!(flagged.unwrap().len(), 6, "{summary}");
        fx.used(serves, m(120), m(121), 10);
        fx.evaluate(m(122));
        for id in seats() {
            assert_eq!(fx.state(id), HEALTHY, "{serves}: {id}");
        }
        // Only the domain is kept or shown, never the email.
        let events = fx
            .db
            .query_activity_events(&ActivityQuery {
                limit: 100,
                account_id: Some(MAILED.into()),
                ..Default::default()
            })
            .unwrap()
            .events;
        assert!(!events.is_empty());
        for shown in [
            serde_json::to_string(&fx.rec(MAILED)).unwrap(),
            fx.monitor.view(&fx.acct(MAILED)).to_string(),
            summary.to_string(),
            serde_json::to_string(&events).unwrap(),
        ] {
            assert!(shown.contains("example.com"), "{shown}");
            assert!(!shown.to_lowercase().contains("person"), "{shown}");
            assert!(!shown.contains('@'), "{shown}");
        }
        let hosted = fx.db.account_meta(MAILED, META_WORKSPACE_DOMAIN).unwrap();
        assert_eq!(hosted, None);
    }
}

#[test]
fn use_of_a_seat_known_by_its_email_is_use_of_its_domain() {
    let flagged = |refused: usize, what: &dyn Fn(&Fx)| {
        let fx = cut_and_mailed();
        fx.set_email(MAILED, "person@example.com");
        for (i, id) in CUT.iter().take(refused).enumerate() {
            fx.refused_with_room(id, m(60 + 20 * i as i64));
        }
        what(&fx);
        fx.evaluate(m(130));
        fx.is_cut()
    };
    // It served after three of the six were refused: the domain is alive.
    let elsewhere = |fx: &Fx| fx.used("ag-ultra", m(110), m(110), 500);
    assert!(flagged(3, &elsewhere));
    assert!(!flagged(3, &|fx| {
        elsewhere(fx);
        fx.used(MAILED, m(105), m(106), 10);
    }));
    // It served after the first of four refusals. The other three are enough,
    // but nobody outside the domain served: Google may be down.
    let own = |fx: &Fx| fx.used(MAILED, m(70), m(71), 10);
    assert!(!flagged(4, &own));
    assert!(flagged(4, &|fx| {
        own(fx);
        elsewhere(fx);
    }));
}

/// The records of a held domain, written while one of its seats counted as
/// outside it.
#[test]
fn a_held_domain_takes_in_a_seat_known_by_its_email_after_a_restart() {
    for served in [false, true] {
        let fx = cut_and_mailed();
        fx.cut_off();
        if served {
            fx.used(MAILED, m(110), m(111), 10);
        }
        fx.evaluate(m(115));
        assert!(fx.is_cut());
        let before = fx.rec(MAILED);
        assert_eq!(fx.state(MAILED), HEALTHY);
        assert_eq!((before.domain, before.drain.held_since), (None, None));
        let hold = fx.rec("ws-1").drain;
        assert_eq!(hold.held_since, Some(m(105)));

        fx.set_email(MAILED, "person@example.com");
        let fx = fx.restarted();
        assert!(fx.is_cut(), "before the first evaluation");
        fx.evaluate(m(120));
        // Its use since the flag was the domain's all along.
        assert_eq!(fx.is_cut(), !served);
        for id in CUT.into_iter().chain([MAILED]) {
            let rec = fx.rec(id);
            assert_eq!(rec.domain.as_deref(), Some("example.com"), "{id}");
            if served {
                assert_eq!(fx.state(id), HEALTHY, "{id}");
                continue;
            }
            assert_eq!(fx.state(id), DRAINED, "{id}");
            assert_eq!(rec.drain.held_since, hold.held_since, "{id}");
            assert_eq!(rec.drain.rests_on, hold.rests_on, "{id}");
            assert_eq!(rec.probe_due_at, Some(m(105 + 300)), "{id}");
        }
        if !served {
            assert!(fx.monitor.due_probes(m(404)).unwrap().is_empty());
            assert_eq!(fx.monitor.due_probes(m(405)).unwrap().len(), 1);
        }
    }
}

#[test]
fn an_email_names_a_domain_only_for_a_workspace_seat_without_a_stored_one() {
    let claude = account("cc-1", SubscriptionProvider::ClaudeCode, "max_20x");
    let accounts = vec![
        (ws("ws-hosted"), Some("Example.com")),
        (ws("ws-blank"), Some(" ")),
        (ws("ws-broken"), None),
        (g1("ag-personal"), None),
        (g1("ag-hosted"), Some(TENANT_B)),
        (claude, None),
    ];
    let fx = fixture(accounts, |_| {});
    for a in &fx.config.current().accounts {
        fx.set_email(&a.id, "person@mail.example.com");
    }
    fx.set_email("ws-broken", "person@");
    fx.evaluate(m(0));
    for (id, want) in [
        ("ws-hosted", Some("example.com")),
        ("ws-blank", Some("mail.example.com")),
        ("ws-broken", None),
        ("ag-personal", None),
        ("ag-hosted", Some(TENANT_B)),
        ("cc-1", None),
    ] {
        assert_eq!(fx.rec(id).domain.as_deref(), want, "{id}");
    }
    // A later sign-in stores the domain Google names, which takes over.
    fx.db
        .set_account_meta("ws-blank", META_WORKSPACE_DOMAIN, "example.com")
        .unwrap();
    fx.evaluate(m(1));
    assert_eq!(fx.rec("ws-blank").domain.as_deref(), Some("example.com"));
}
