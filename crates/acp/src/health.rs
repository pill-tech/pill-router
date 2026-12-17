//! The account health monitor: judges every account from its lease ledger
//! and data-plane outcomes, flags whole drained Workspace domains, keeps the
//! routing [`HealthBoard`] current and runs validation probes.
//!
//! See [`pill_router_core::account_health`] for the states, reasons and
//! rules. This module adds the side effects:
//!
//! - [`HealthMonitor::evaluate`] (every `[health] interval_secs`): reads each
//!   enabled account's ledger rows and the board's data-plane outcomes,
//!   applies [`evaluate_account`] and then [`tenant_drain`] across the
//!   enabled Workspace (`ws-*`) Antigravity accounts grouped by domain,
//!   stores what changed, updates the board and writes one debounced
//!   `account_health` activity event per state change.
//! - Probes ([`HealthMonitor::probe_now`] on demand; automatic ones from
//!   [`HealthMonitor::tick`]): once after sign-in or re-enable, then to
//!   re-check a broken account with backoff (`probe_backoff_hours`), at most
//!   `probe_daily_cap` automatic probes per account per UTC day. A disabled
//!   account is never probed automatically. A probe runs through a
//!   [`Prober`]: the harness one ([`HarnessProber`]) opens one throwaway
//!   ACP session outside the pool ([`crate::probe`]).
//!
//! Nothing here notifies anyone directly: the activity log and the
//! overview's attention flags are where an assistant reads it from.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::watch;

use pill_router_core::account_health::{
    DrainMember, Evidence, HEALTH_LOOKBACK_DAYS, HEALTH_MAX_LEDGER_ROWS, HealthConfig,
    HealthReason, HealthRecord, HealthState, ProbeResult, apply_probe, attempts_from_ledger,
    evaluate_account, tenant_drain,
};
use pill_router_core::events::{
    ActivityEventKind, ActivitySeverity, NewActivityEvent, record, summary_account_health,
};
use pill_router_core::routing::{LockKind, ModelPoolRouter, account_key};
use pill_router_core::{AccountConfig, ConfigStore, CoreResult, Database, SubscriptionProvider};

use crate::account_identity::META_WORKSPACE_DOMAIN;
use crate::harness::HarnessManager;

/// A change of a non-broken account's state is written to the activity log
/// at most this often (changes into or out of `broken` always are).
pub const HEALTH_EVENT_DEBOUNCE_SECS: i64 = 600;

/// Runs one validation probe on one account.
#[async_trait]
pub trait Prober: Send + Sync {
    /// Whether accounts of `provider` can be probed (else the on-demand
    /// call answers 501).
    fn supports(&self, provider: SubscriptionProvider) -> bool;

    async fn probe(
        &self,
        account: &AccountConfig,
        model: Option<String>,
        timeout: std::time::Duration,
    ) -> ProbeResult;
}

/// Probes through the account's own ACP harness ([`crate::probe`]).
pub struct HarnessProber {
    pub harness: Arc<HarnessManager>,
}

#[async_trait]
impl Prober for HarnessProber {
    fn supports(&self, _provider: SubscriptionProvider) -> bool {
        // Every subscription provider runs behind an ACP harness.
        true
    }

    async fn probe(
        &self,
        account: &AccountConfig,
        model: Option<String>,
        timeout: std::time::Duration,
    ) -> ProbeResult {
        crate::probe::probe_account(&self.harness, account, model.as_deref(), timeout).await
    }
}

/// Why an on-demand probe could not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeRefusal {
    UnknownAccount,
    /// The provider has no probe.
    Unsupported(SubscriptionProvider),
}

/// What started a probe (stored with its result).
pub const TRIGGER_AUTO: &str = "auto";
pub const TRIGGER_RECHECK: &str = "recheck";
pub const TRIGGER_MANUAL: &str = "manual";

pub struct HealthMonitor {
    config: ConfigStore,
    db: Database,
    pool: Arc<ModelPoolRouter>,
    prober: Arc<dyn Prober>,
    /// Serializes every read-modify-write of `account_health` rows.
    writes: Mutex<()>,
    inflight: Mutex<HashSet<String>>,
}

/// Whether the account is on a Google Workspace plan (`ws-*`).
fn workspace_plan(acct: &AccountConfig) -> bool {
    acct.provider == SubscriptionProvider::Antigravity
        && acct
            .plan_tier
            .trim()
            .to_ascii_lowercase()
            .starts_with("ws-")
}

fn label_of(acct: &AccountConfig) -> &str {
    let l = acct.label.trim();
    if l.is_empty() { &acct.id } else { l }
}

/// `rec` with `updated_at` set to `other`'s, to compare content only.
fn same_content(a: &HealthRecord, b: &HealthRecord) -> bool {
    let mut c = a.clone();
    c.updated_at = b.updated_at;
    c == *b
}

impl HealthMonitor {
    pub fn new(
        config: ConfigStore,
        db: Database,
        pool: Arc<ModelPoolRouter>,
        prober: Arc<dyn Prober>,
    ) -> Self {
        Self {
            config,
            db,
            pool,
            prober,
            writes: Mutex::new(()),
            inflight: Mutex::new(HashSet::new()),
        }
    }

    /// Load stored states into the routing board (at start).
    pub fn restore(&self) -> CoreResult<usize> {
        let cfg = self.config.current();
        self.pool.health().set_enforce(cfg.health.enforce);
        let rows = self.db.list_account_health()?;
        let mut n = 0;
        for r in rows {
            if cfg.account(&r.account_id).is_none() {
                continue;
            }
            self.pool.health().set(&r.account_id, r.state, r.reason);
            n += usize::from(r.state != HealthState::Healthy);
        }
        Ok(n)
    }

    /// Start a new epoch for the account (sign-in or re-enable):
    /// `unverified`, with its probe due at once.
    pub fn start_epoch(&self, account_id: &str, now: DateTime<Utc>) -> CoreResult<()> {
        let _w = self.writes.lock();
        self.db.start_health_epoch(account_id, now)?;
        self.pool
            .health()
            .set(account_id, HealthState::Unverified, None);
        Ok(())
    }

    /// The evidence for one enabled account.
    fn evidence(
        &self,
        acct: &AccountConfig,
        rec: &HealthRecord,
        cfg: &HealthConfig,
        now: DateTime<Utc>,
    ) -> CoreResult<Evidence> {
        let lookback = now - Duration::days(HEALTH_LOOKBACK_DAYS);
        let window_start =
            now - Duration::hours(cfg.persistent_failure_hours.max(cfg.tenant_drain_hours));
        let from = rec
            .epoch_at
            .unwrap_or(lookback)
            .max(lookback)
            .min(window_start);
        let rows = self
            .db
            .ledger_health_rows(&acct.id, from, now, HEALTH_MAX_LEDGER_ROWS)?;
        let refs: Vec<_> = rows.iter().collect();
        let mut attempts =
            attempts_from_ledger(&refs, Duration::seconds(cfg.success_quiet_secs), now);
        attempts.extend(self.pool.health().outcomes(&acct.id));

        let stored = self.db.get_account(&acct.id)?;
        let quota = self.pool.quotas().get(&acct.id);
        let status = stored
            .as_ref()
            .map(|r| r.status.as_str())
            .unwrap_or("pending");
        let needs_signin = stored.as_ref().is_none_or(|r| !r.has_credential)
            || status == "needs_signin"
            || quota.as_ref().is_some_and(|q| q.needs_signin);
        let validation_required = status == "validation_required"
            || quota.as_ref().is_some_and(|q| q.validation_required);
        let key = account_key(&acct.id);
        let locks = self.pool.locks();
        let limited = locks
            .get(&key, now)
            .is_some_and(|l| l.kind == LockKind::Hard)
            || locks
                .snapshot_prefix(&format!("{key}:"), now)
                .iter()
                .any(|(_, l)| l.kind == LockKind::Hard);
        Ok(Evidence {
            attempts,
            needs_signin,
            validation_required,
            limited,
        })
    }

    /// Judge every account at `now`; store, publish and log what changed.
    /// Returns the accounts whose `(state, reason)` changed.
    pub fn evaluate(
        &self,
        now: DateTime<Utc>,
    ) -> CoreResult<Vec<(String, HealthState, Option<HealthReason>)>> {
        let cfg = self.config.current();
        let hc = &cfg.health;
        self.pool.health().set_enforce(hc.enforce);
        let _w = self.writes.lock();
        let mut stored: HashMap<String, HealthRecord> = self
            .db
            .list_account_health()?
            .into_iter()
            .map(|r| (r.account_id.clone(), r))
            .collect();
        // Accounts gone from the config leave the board.
        for id in stored.keys() {
            if cfg.account(id).is_none() {
                self.pool.health().remove(id);
            }
        }

        struct Pending {
            acct: AccountConfig,
            before: Option<HealthRecord>,
            rec: HealthRecord,
            state: HealthState,
            reason: Option<HealthReason>,
        }
        let mut pending: Vec<Pending> = Vec::new();
        let mut members: Vec<DrainMember> = Vec::new();
        for acct in &cfg.accounts {
            let before = stored.remove(&acct.id);
            let mut rec = before
                .clone()
                .unwrap_or_else(|| HealthRecord::new(&acct.id, now));
            if !acct.enabled {
                // Never judged while off; turning it back on starts afresh.
                rec.enabled = false;
                let (state, reason) = (rec.state, rec.reason);
                pending.push(Pending {
                    acct: acct.clone(),
                    before,
                    rec,
                    state,
                    reason,
                });
                continue;
            }
            if !rec.enabled {
                rec.start_epoch(now);
                rec.enabled = true;
            }
            rec.domain = if acct.provider == SubscriptionProvider::Antigravity {
                self.db
                    .account_meta(&acct.id, META_WORKSPACE_DOMAIN)?
                    .map(|d| d.trim().to_ascii_lowercase())
                    .filter(|d| !d.is_empty())
            } else {
                None
            };
            let ev = self.evidence(acct, &rec, hc, now)?;
            let v = evaluate_account(&rec, &ev, hc, now);
            rec.last_success_at = v.last_success_at;
            rec.evidence = Some(v.counts);
            if workspace_plan(acct) {
                if let Some(d) = &rec.domain {
                    members.push(DrainMember {
                        account_id: acct.id.clone(),
                        domain: d.clone(),
                        plan_tier: acct.plan_tier.trim().to_ascii_lowercase(),
                        // A broken account is excluded, so it is no longer
                        // tried: it still counts as failing.
                        failing: v.failing || v.state == HealthState::Broken,
                        serving: v.serving,
                    });
                }
            }
            pending.push(Pending {
                acct: acct.clone(),
                before,
                rec,
                state: v.state,
                reason: v.reason,
            });
        }

        // A drained domain: every one of its accounts is flagged (a sign-in
        // or verification block keeps its own reason).
        let drained: HashSet<String> = tenant_drain(&members)
            .into_iter()
            .flat_map(|d| d.accounts)
            .collect();

        let mut changed = Vec::new();
        for mut p in pending {
            if p.acct.enabled {
                let blocked = matches!(p.reason, Some(HealthReason::Signin | HealthReason::Auth));
                if drained.contains(&p.acct.id) && !blocked {
                    p.state = HealthState::Broken;
                    p.reason = Some(HealthReason::TenantDrain);
                }
                let was = (p.rec.state, p.rec.reason);
                if was != (p.state, p.reason) {
                    if p.state == HealthState::Broken && was.0 != HealthState::Broken {
                        // First re-check after the first backoff step.
                        p.rec.probe_step = 0;
                        p.rec.probe_due_at = Some(now + hc.backoff(0));
                    }
                    if p.state == HealthState::Healthy {
                        p.rec.probe_due_at = None;
                        p.rec.probe_step = 0;
                    }
                    p.rec.set_state(p.state, p.reason, now);
                    changed.push((p.acct.id.clone(), p.state, p.reason));
                }
                self.pool.health().set(&p.acct.id, p.state, p.reason);
                self.report(&p.acct, &mut p.rec, was, now);
            }
            if p.before.as_ref().is_none_or(|b| !same_content(&p.rec, b)) {
                p.rec.updated_at = now;
                self.db.put_account_health(&p.rec)?;
            }
        }
        Ok(changed)
    }

    /// Write one `account_health` activity event if `rec`'s state is news:
    /// it differs from the one last logged, the account is or was broken or
    /// suspect, and (unless it moves into or out of `broken`) the last event
    /// is [`HEALTH_EVENT_DEBOUNCE_SECS`] old. Moves between `healthy` and
    /// `unverified` are recorded silently.
    fn report(
        &self,
        acct: &AccountConfig,
        rec: &mut HealthRecord,
        was: (HealthState, Option<HealthReason>),
        now: DateTime<Utc>,
    ) {
        let now_s = (rec.state, rec.reason);
        let prior = rec.reported.unwrap_or(was);
        if rec.reported.is_none() && !now_s.0.needs_attention() {
            rec.reported = Some(now_s);
            return;
        }
        if prior == now_s && rec.reported.is_some() {
            return;
        }
        let involves_attention = now_s.0.needs_attention() || prior.0.needs_attention();
        if !involves_attention {
            rec.reported = Some(now_s);
            return;
        }
        let broken_edge = (now_s.0 == HealthState::Broken) != (prior.0 == HealthState::Broken);
        let recent = rec
            .reported_at
            .is_some_and(|t| now - t < Duration::seconds(HEALTH_EVENT_DEBOUNCE_SECS));
        if recent && !broken_edge {
            return;
        }
        let severity = match now_s.0 {
            HealthState::Broken => ActivitySeverity::Error,
            HealthState::Suspect => ActivitySeverity::Warn,
            _ => ActivitySeverity::Info,
        };
        let mut detail = json!({
            "state": now_s.0,
            "reason": now_s.1,
            "previous_state": prior.0,
            "previous_reason": prior.1,
        });
        if let Some(d) = &rec.domain {
            detail["domain"] = json!(d);
        }
        record(
            &self.db,
            NewActivityEvent::new(
                ActivityEventKind::AccountHealth,
                severity,
                summary_account_health(label_of(acct), now_s.0, now_s.1),
            )
            .at(now)
            .provider(acct.provider.as_str())
            .account(&acct.id)
            .detail(detail),
        );
        rec.reported = Some(now_s);
        rec.reported_at = Some(now);
    }

    /// The model a probe of `acct` asks for: `[health.probe_models]`, else
    /// the lightest routed model serving it, else the harness default.
    pub fn probe_model(&self, acct: &AccountConfig) -> Option<String> {
        let cfg = self.config.current();
        if let Some(m) = cfg
            .health
            .probe_models
            .get(acct.provider.as_str())
            .map(|m| m.trim())
            .filter(|m| !m.is_empty())
        {
            return Some(m.to_string());
        }
        let served: Vec<String> = self
            .pool
            .effective_models(&cfg)
            .into_iter()
            .filter_map(|r| r.route.harness_model_for(acct))
            .filter(|m| !m.trim().is_empty())
            .collect();
        let prefs: &[&str] = match acct.provider {
            // Workspace plans serve Gemini only.
            SubscriptionProvider::Antigravity => &["flash-lite", "flash", "gemini"],
            SubscriptionProvider::ClaudeCode => &["haiku", "sonnet"],
            SubscriptionProvider::Codex => &["mini", "spark"],
            SubscriptionProvider::Muse => &[],
        };
        prefs.iter().find_map(|p| {
            served
                .iter()
                .find(|m| m.to_ascii_lowercase().contains(p))
                .cloned()
        })
    }

    /// Run one probe on `account_id` now and apply its result. `trigger`:
    /// [`TRIGGER_AUTO`], [`TRIGGER_RECHECK`] or [`TRIGGER_MANUAL`]. A
    /// manual probe runs on a disabled account too.
    pub async fn probe_now(
        &self,
        account_id: &str,
        trigger: &str,
    ) -> Result<(ProbeResult, HealthRecord), ProbeRefusal> {
        let cfg = self.config.current();
        let acct = cfg
            .account(account_id)
            .cloned()
            .ok_or(ProbeRefusal::UnknownAccount)?;
        if !self.prober.supports(acct.provider) {
            return Err(ProbeRefusal::Unsupported(acct.provider));
        }
        let model = self.probe_model(&acct);
        let timeout = std::time::Duration::from_secs(cfg.health.probe_timeout_secs.max(1));
        self.inflight.lock().insert(acct.id.clone());
        let mut result = self.prober.probe(&acct, model, timeout).await;
        self.inflight.lock().remove(&acct.id);
        result.trigger = Some(trigger.to_string());
        let rec = self.apply(&acct, &result);
        Ok((result, rec))
    }

    /// Store a probe result and publish its effect.
    fn apply(&self, acct: &AccountConfig, result: &ProbeResult) -> HealthRecord {
        let hc = self.config.current().health.clone();
        let _w = self.writes.lock();
        let mut rec = match self.db.account_health(&acct.id) {
            Ok(Some(r)) => r,
            Ok(None) => HealthRecord::new(&acct.id, result.at),
            Err(e) => {
                tracing::warn!(account = %acct.id, error = %e, "could not read account health");
                HealthRecord::new(&acct.id, result.at)
            }
        };
        let was = (rec.state, rec.reason);
        apply_probe(&mut rec, result, &hc);
        if acct.enabled {
            self.pool.health().set(&acct.id, rec.state, rec.reason);
        }
        self.report(acct, &mut rec, was, result.at);
        if let Err(e) = self.db.put_account_health(&rec) {
            tracing::warn!(account = %acct.id, error = %e, "could not store a probe result");
        }
        tracing::info!(
            account = %acct.id,
            ok = result.ok,
            class = result.error_class.map(|c| c.as_str()).unwrap_or(""),
            latency_ms = result.latency_ms,
            state = rec.state.as_str(),
            "account validation probe"
        );
        rec
    }

    /// Automatic probes due at `now`: enabled accounts, `unverified` (once
    /// after sign-in or re-enable) or `broken` (backoff re-check), not
    /// blocked on sign-in, under the daily cap and not already running.
    /// Each is counted towards the cap as it is picked.
    pub fn due_probes(&self, now: DateTime<Utc>) -> CoreResult<Vec<(String, &'static str)>> {
        let cfg = self.config.current();
        let hc = &cfg.health;
        if !hc.probe {
            return Ok(Vec::new());
        }
        let _w = self.writes.lock();
        let inflight = self.inflight.lock().clone();
        let mut out = Vec::new();
        for mut rec in self.db.list_account_health()? {
            let Some(acct) = cfg.account(&rec.account_id) else {
                continue;
            };
            if !acct.enabled
                || !self.prober.supports(acct.provider)
                || inflight.contains(&acct.id)
                || matches!(rec.reason, Some(HealthReason::Signin | HealthReason::Auth))
                || rec.probe_due_at.is_none_or(|t| t > now)
            {
                continue;
            }
            let trigger = match rec.state {
                HealthState::Unverified => TRIGGER_AUTO,
                HealthState::Broken => TRIGGER_RECHECK,
                _ => continue,
            };
            if !rec.probe_allowed(now, hc.probe_daily_cap) {
                continue;
            }
            rec.count_probe(now);
            // Not picked again until this one is applied (or a day later
            // when it never comes back).
            rec.probe_due_at = Some(now + Duration::hours(24));
            self.db.put_account_health(&rec)?;
            out.push((acct.id.clone(), trigger));
        }
        Ok(out)
    }

    /// One pass: evaluate, then start the probes that are due (each on its
    /// own task).
    pub async fn tick(self: &Arc<Self>) {
        let now = self.pool.now();
        let me = self.clone();
        let evaluated = tokio::task::spawn_blocking(move || {
            let changed = me.evaluate(now)?;
            let due = me.due_probes(now)?;
            Ok::<_, pill_router_core::CoreError>((changed, due))
        })
        .await;
        let due = match evaluated {
            Ok(Ok((changed, due))) => {
                for (id, state, reason) in changed {
                    tracing::info!(account = %id, state = state.as_str(), reason = reason.map(|r| r.as_str()).unwrap_or(""), "account health changed");
                }
                due
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "account health evaluation failed");
                return;
            }
            Err(e) => {
                tracing::warn!(error = %e, "account health evaluation panicked");
                return;
            }
        };
        for (id, trigger) in due {
            let me = self.clone();
            tokio::spawn(async move {
                if let Err(r) = me.probe_now(&id, trigger).await {
                    tracing::debug!(account = %id, ?r, "automatic probe skipped");
                }
            });
        }
    }

    /// Evaluate every `[health] interval_secs` until `stop` turns true.
    pub fn spawn(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        tokio::spawn(async move {
            loop {
                self.tick().await;
                let secs = self.config.current().health.interval_secs.max(1);
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(secs)) => {}
                    r = stop.changed() => {
                        if r.is_err() || *stop.borrow() {
                            return;
                        }
                    }
                }
            }
        });
    }

    /// The account's `account_health` as the API shows it.
    pub fn view(&self, acct: &AccountConfig) -> Value {
        let cfg = self.config.current();
        let hc = &cfg.health;
        let rec = self
            .db
            .account_health(&acct.id)
            .ok()
            .flatten()
            .unwrap_or_else(|| HealthRecord::new(&acct.id, self.pool.now()));
        record_view(&rec, hc, acct.enabled, self.prober.supports(acct.provider))
    }

    /// `account_health` for the overview and `quotas_summary`: counts of
    /// enabled accounts per state, how many need attention, and the drained
    /// Workspace domains. Plus the attention flags: one per enabled suspect
    /// or broken account (a sign-in or verification block is flagged on
    /// its own already), one per drained domain instead of its accounts.
    pub fn summary(&self) -> (Value, Vec<Value>) {
        let cfg = self.config.current();
        let recs: HashMap<String, HealthRecord> = self
            .db
            .list_account_health()
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.account_id.clone(), r))
            .collect();
        let mut counts: BTreeMap<&'static str, u32> =
            HealthState::ALL.iter().map(|s| (s.as_str(), 0)).collect();
        let mut attention_n = 0u32;
        let mut attention = Vec::new();
        let mut domains: BTreeMap<(String, String), (Vec<String>, DateTime<Utc>)> = BTreeMap::new();
        for acct in cfg.accounts.iter().filter(|a| a.enabled) {
            let Some(rec) = recs.get(&acct.id) else {
                *counts.entry("healthy").or_default() += 1;
                continue;
            };
            *counts.entry(rec.state.as_str()).or_default() += 1;
            if !rec.state.needs_attention() {
                continue;
            }
            attention_n += 1;
            match rec.reason {
                Some(HealthReason::Signin | HealthReason::Auth) => {}
                Some(HealthReason::TenantDrain) => {
                    let e = domains
                        .entry((
                            rec.domain.clone().unwrap_or_default(),
                            acct.plan_tier.trim().to_string(),
                        ))
                        .or_insert_with(|| (Vec::new(), rec.since));
                    e.0.push(acct.id.clone());
                    e.1 = e.1.min(rec.since);
                }
                _ => attention.push(json!({
                    "kind": "account_health",
                    "account_id": acct.id,
                    "provider": acct.provider,
                    "state": rec.state,
                    "reason": rec.reason,
                    "since": rec.since,
                })),
            }
        }
        let drained: Vec<Value> = domains
            .into_iter()
            .map(|((domain, plan), (accounts, since))| {
                attention.push(json!({
                    "kind": "tenant_drain",
                    "domain": domain,
                    "provider": SubscriptionProvider::Antigravity,
                    "plan_tier": plan,
                    "accounts": accounts,
                    "since": since,
                }));
                json!({"domain": domain, "plan_tier": plan, "accounts": accounts, "since": since})
            })
            .collect();
        (
            json!({
                "counts": counts,
                "attention": attention_n,
                "enforced": cfg.health.enforce,
                "drained_domains": drained,
            }),
            attention,
        )
    }
}

/// The API shape of one record.
pub fn record_view(
    rec: &HealthRecord,
    hc: &HealthConfig,
    enabled: bool,
    probe_supported: bool,
) -> Value {
    let next_probe = (hc.probe
        && enabled
        && matches!(rec.state, HealthState::Unverified | HealthState::Broken)
        && !matches!(rec.reason, Some(HealthReason::Signin | HealthReason::Auth)))
    .then_some(rec.probe_due_at)
    .flatten();
    json!({
        "state": rec.state,
        "reason": rec.reason,
        "since": rec.since,
        "enforced": hc.enforce,
        "excluded": hc.enforce && enabled && rec.state == HealthState::Broken,
        "domain": rec.domain,
        "evidence": rec.evidence,
        "last_success_at": rec.last_success_at,
        "last_probe": rec.last_probe,
        "next_probe_at": next_probe,
        "probe_supported": probe_supported,
    })
}
