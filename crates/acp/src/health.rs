//! The account health monitor: judges every account from its lease ledger
//! and data-plane outcomes, flags whole drained Workspace domains, keeps the
//! routing [`HealthBoard`] current and runs validation probes.
//!
//! See [`pill_router_core::account_health`] for the states, reasons and
//! rules. This module adds the side effects:
//!
//! - [`HealthMonitor::evaluate`] (every `[health] interval_secs`): reads each
//!   enabled account's grant ledger rows and the board's data-plane
//!   outcomes, applies [`evaluate_account`] and then [`tenant_drain`] across
//!   the enabled Workspace (`ws-*`) Antigravity accounts grouped by domain,
//!   stores what changed, updates the board and writes one debounced
//!   `account_health` activity event per state change.
//! - Probes ([`HealthMonitor::probe_now`] on demand; automatic ones from
//!   [`HealthMonitor::tick`], only for `[health] auto_probe_providers`):
//!   once after sign-in or re-enable, then to re-check a broken or suspect
//!   account with backoff (`probe_backoff_hours`), at most
//!   `probe_daily_cap` automatic probes per account per UTC day and
//!   [`AUTO_PROBE_CONCURRENCY`] at a time. A disabled account is never
//!   probed automatically. A probe runs through a [`Prober`]: the harness
//!   one ([`HarnessProber`]) opens one throwaway ACP session outside the
//!   pool ([`crate::probe`]), on a model the account's plan includes.
//!
//! Nothing here notifies anyone directly: the overview's `attention` list
//! and the activity log are where an assistant reads it from.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::{Semaphore, watch};

use pill_router_core::account_health::{
    DrainMember, Evidence, HEALTH_LOOKBACK_DAYS, HEALTH_MAX_LEDGER_ROWS, HealthConfig,
    HealthReason, HealthRecord, HealthState, ProbeResult, apply_probe, attempts_from_ledger,
    broken_counts_as_failing, evaluate_account, scrub_probe_error_known, tenant_drain,
};
use pill_router_core::catalog::{DiscoveredSourceKind, discovered_model_id_ok, stale_cutoff};
use pill_router_core::events::{
    ActivityEventKind, ActivitySeverity, NewActivityEvent, record, summary_account_health,
};
use pill_router_core::quota::{
    PLAN_NOT_INCLUDED, is_plan_not_included, is_workspace_plan_tier, with_plan_exclusions,
};
use pill_router_core::routing::{ModelPoolRouter, ModelRoute, TierTarget, account_key};
use pill_router_core::{AccountConfig, ConfigStore, CoreResult, Database, SubscriptionProvider};

use crate::account_identity::META_WORKSPACE_DOMAIN;
use crate::antigravity_project::META_PROJECT_ID;
use crate::harness::HarnessManager;
use crate::probe::{ModelFilter, ProbeModels, distinct_bases_first, offers, probe_rank};
use crate::removal::configured;

/// A change of a non-broken account's state is written to the activity log
/// at most this often (changes into or out of `broken` always are).
pub const HEALTH_EVENT_DEBOUNCE_SECS: i64 = 600;

/// Automatic probes running at once (all seats of a drained domain come due
/// together).
pub const AUTO_PROBE_CONCURRENCY: usize = 2;

/// What is said of a task that panicked or was cut off. Fixed: a
/// [`tokio::task::JoinError`] can quote the panic's own text, and with it a
/// provider's reply.
const TASK_CUT_OFF: &str = "it ended unexpectedly";

/// Runs one validation probe on one account.
#[async_trait]
pub trait Prober: Send + Sync {
    /// Whether accounts of `provider` can be probed (else the on-demand
    /// call answers 501).
    fn supports(&self, provider: SubscriptionProvider) -> bool;

    /// `allow` filters the models a refused harness default gives way to
    /// (ids the harness itself lists): the account's plan.
    async fn probe(
        &self,
        account: &AccountConfig,
        models: ProbeModels,
        allow: ModelFilter,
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
        models: ProbeModels,
        allow: ModelFilter,
        timeout: std::time::Duration,
    ) -> ProbeResult {
        crate::probe::probe_account_filtered(&self.harness, account, &models, Some(allow), timeout)
            .await
    }
}

/// Why a probe could not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeRefusal {
    UnknownAccount,
    /// The provider has no probe.
    Unsupported(SubscriptionProvider),
    /// A probe of this account is already running.
    Busy,
    /// The account's plan includes no model a probe could ask for (a
    /// Workspace seat with no Gemini route).
    NoAllowedModel,
    /// The model a caller asked for is not one the account's plan includes
    /// (empty: not a model id at all, e.g. blank, over 256 bytes, or holding
    /// `..`, `?`, `#`, `%`, `\`, `"` or non-printable bytes).
    ModelNotAllowed(String),
    /// The model a caller asked for is one the plan includes, but the
    /// account does not serve it: no routed model serving the account is
    /// (or runs as) it, and the account's own model list does not offer it.
    ModelNotServed(String),
    /// The probe itself failed to run to its end (its task stopped).
    Failed,
}

/// What started a probe (stored with its result).
pub const TRIGGER_AUTO: &str = "auto";
pub const TRIGGER_RECHECK: &str = "recheck";
pub const TRIGGER_MANUAL: &str = pill_router_core::account_health::PROBE_TRIGGER_MANUAL;

pub struct HealthMonitor {
    config: ConfigStore,
    db: Database,
    pool: Arc<ModelPoolRouter>,
    prober: Arc<dyn Prober>,
    /// Serializes every write of `account_health` rows (held only while
    /// writing, never across a probe or the evidence reads). Never take
    /// [`crate::credentials::credential_writes`] under it: a sign-in takes the
    /// two the other way round ([`Self::start_epoch`]).
    writes: Mutex<()>,
    inflight: Arc<Mutex<HashSet<String>>>,
    auto_slots: Arc<Semaphore>,
    /// The domains the latest evaluation found drained (domain -> plans,
    /// seats): the domain flags come from this, never from sticky reasons.
    drained: Mutex<BTreeMap<String, DrainVerdict>>,
}

/// Removes its account from the in-flight set however the probe ends
/// (finished, failed, or its task dropped).
struct InflightGuard {
    set: Arc<Mutex<HashSet<String>>>,
    id: String,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.set.lock().remove(&self.id);
    }
}

/// Whether the account is on a Google Workspace plan (`ws-*`).
fn workspace_plan(acct: &AccountConfig) -> bool {
    acct.provider == SubscriptionProvider::Antigravity && is_workspace_plan_tier(&acct.plan_tier)
}

/// The harness model of `route`'s first subscription tier serving `acct`
/// (`Some(None)`: a tier serves it and names no harness model; `None`: no
/// tier serves it).
fn serving_tier(route: &ModelRoute, acct: &AccountConfig) -> Option<Option<String>> {
    route.tiers.iter().find_map(|t| match &t.target {
        TierTarget::SubscriptionPool {
            provider,
            accounts,
            harness_model,
        } if *provider == acct.provider
            && (accounts.is_empty() || accounts.iter().any(|a| a == &acct.id)) =>
        {
            Some(
                harness_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .map(str::to_string),
            )
        }
        _ => None,
    })
}

fn label_of(acct: &AccountConfig) -> &str {
    let l = acct.label.trim();
    if l.is_empty() { &acct.id } else { l }
}

fn norm(s: &str) -> String {
    s.trim().to_ascii_lowercase()
}

/// `a` with `updated_at` set to `b`'s, to compare content only.
fn same_content(a: &HealthRecord, b: &HealthRecord) -> bool {
    let mut c = a.clone();
    c.updated_at = b.updated_at;
    c == *b
}

/// A domain the latest evaluation found drained: its plans and seats.
type DrainVerdict = (BTreeSet<String>, Vec<String>);

/// A drained domain's plans, seats and earliest flag time (for
/// [`HealthMonitor::summary`]).
type DrainedSeats = (BTreeSet<String>, Vec<String>, DateTime<Utc>);

/// One account's verdict from the evidence pass (no lock held).
struct Judged {
    acct: AccountConfig,
    /// The stored record the verdict was drawn from.
    before: Option<HealthRecord>,
    rec: HealthRecord,
    state: HealthState,
    reason: Option<HealthReason>,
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
            inflight: Arc::new(Mutex::new(HashSet::new())),
            auto_slots: Arc::new(Semaphore::new(AUTO_PROBE_CONCURRENCY)),
            drained: Mutex::new(BTreeMap::new()),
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
    /// `unverified`, with its probe due at once. Nothing for an account that
    /// has left the config.
    pub fn start_epoch(&self, account_id: &str, now: DateTime<Utc>) -> CoreResult<()> {
        let _w = self.writes.lock();
        if !configured(&self.config, account_id) {
            return Ok(());
        }
        self.db.start_health_epoch(account_id, now)?;
        self.pool
            .health()
            .set(account_id, HealthState::Unverified, None);
        Ok(())
    }

    /// Forget an account that was removed: its row and its entry on the
    /// board. Call it once the account has left the config. Every write here
    /// looks at the config under the same lock, so none comes after this.
    pub fn forget(&self, account_id: &str) -> CoreResult<()> {
        let _w = self.writes.lock();
        self.pool.health().remove(account_id);
        self.db.delete_account_health(account_id)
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
        // Only evidence since the epoch counts; a little more is read so a
        // lease just before it still finds its report.
        let from =
            rec.epoch_at.unwrap_or(now).max(lookback).min(
                now - Duration::hours(cfg.persistent_failure_hours.max(cfg.tenant_drain_hours)),
            ) - Duration::seconds(cfg.success_quiet_secs);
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
        Ok(Evidence {
            attempts,
            needs_signin,
            validation_required,
        })
    }

    /// The newest success an account had before it was first seen: the
    /// newest data-plane usage hour with requests for it, or the newest
    /// served grant lease, inside [`HEALTH_LOOKBACK_DAYS`].
    fn served_before(
        &self,
        acct: &AccountConfig,
        hc: &HealthConfig,
        now: DateTime<Utc>,
    ) -> CoreResult<Option<DateTime<Utc>>> {
        let from = now - Duration::days(HEALTH_LOOKBACK_DAYS);
        let usage = self.db.newest_usage_hour(&account_key(&acct.id), from)?;
        let rows = self
            .db
            .ledger_health_rows(&acct.id, from, now, HEALTH_MAX_LEDGER_ROWS)?;
        let refs: Vec<_> = rows.iter().collect();
        let leased = attempts_from_ledger(&refs, Duration::seconds(hc.success_quiet_secs), now)
            .into_iter()
            .filter(|a| a.ok)
            .map(|a| a.at)
            .max();
        Ok(usage.max(leased))
    }

    /// `due`, or the account's provider-dated quota reset when that comes
    /// first: the latest reset among the windows that block it (spent or
    /// ineligible), as the provider dated them (a poll, response headers or
    /// a refusal that names one). A family the plan excludes
    /// ([`is_plan_not_included`]) never resets and blocks nothing the account
    /// could serve, so its marker is no blocking window. A blocking window
    /// without a provider reset ahead (none known, or only the router's own
    /// guess, `reset_guessed`) keeps `due`, and the router's own locks never
    /// move the re-check.
    fn due_or_reset(
        &self,
        account_id: &str,
        due: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> DateTime<Utc> {
        let blocking: Vec<Option<DateTime<Utc>>> = self
            .pool
            .quotas()
            .get(account_id)
            .map(|q| {
                q.buckets
                    .iter()
                    .filter(|b| !is_plan_not_included(b))
                    .filter(|b| !b.eligible || b.used_pct >= 100.0)
                    .map(|b| b.resets_at.filter(|t| *t > now && !b.reset_guessed))
                    .collect()
            })
            .unwrap_or_default();
        // Every blocking window needs a provider reset ahead; the account is
        // back only once the last of them resets.
        if blocking.is_empty() || blocking.iter().any(Option::is_none) {
            return due;
        }
        blocking
            .into_iter()
            .flatten()
            .max()
            .map_or(due, |r| r.min(due))
    }

    /// Release the broken accounts that are never probed automatically (a
    /// provider outside `auto_probe_providers`, or `probe = false`) whose
    /// re-check is due at `now`: `suspect`, routable and ranked last, so a
    /// real success can heal them (a new refusal breaks them again one
    /// backoff step on). Returns the released accounts.
    pub fn release_due(&self, now: DateTime<Utc>) -> CoreResult<Vec<String>> {
        let _w = self.writes.lock();
        let cfg = self.config.current();
        let hc = &cfg.health;
        let mut out = Vec::new();
        for mut rec in self.db.list_account_health()? {
            let Some(acct) = cfg.account(&rec.account_id) else {
                continue;
            };
            let probed =
                hc.probe && hc.auto_probes(acct.provider) && self.prober.supports(acct.provider);
            if probed
                || !acct.enabled
                || rec.state != HealthState::Broken
                || matches!(rec.reason, Some(HealthReason::Signin | HealthReason::Auth))
                || rec.probe_due_at.is_none_or(|t| t > now)
            {
                continue;
            }
            let was = (rec.state, rec.reason);
            rec.release(now);
            self.pool.health().set(&acct.id, rec.state, rec.reason);
            self.report(acct, &mut rec, was, now);
            self.db.put_account_health(&rec)?;
            out.push(acct.id.clone());
        }
        Ok(out)
    }

    /// Judge one account (reads only).
    fn judge(
        &self,
        acct: &AccountConfig,
        before: Option<HealthRecord>,
        hc: &HealthConfig,
        now: DateTime<Utc>,
    ) -> CoreResult<(Judged, Option<DrainMember>)> {
        let mut rec = match &before {
            Some(r) => r.clone(),
            None => {
                let mut r = HealthRecord::new(&acct.id, now);
                // Seen for the first time (deploy): an account that served
                // before keeps that success, so a limit spanning the
                // deploy never makes it "never served".
                r.last_success_at = self.served_before(acct, hc, now)?;
                r
            }
        };
        if !acct.enabled {
            // Never judged while off; turning it back on starts afresh.
            rec.enabled = false;
            let (state, reason) = (rec.state, rec.reason);
            return Ok((
                Judged {
                    acct: acct.clone(),
                    before,
                    rec,
                    state,
                    reason,
                },
                None,
            ));
        }
        if !rec.enabled {
            rec.start_epoch(now);
            rec.enabled = true;
        }
        rec.domain = if acct.provider == SubscriptionProvider::Antigravity {
            self.db
                .account_meta(&acct.id, META_WORKSPACE_DOMAIN)?
                .map(|d| norm(&d))
                .filter(|d| !d.is_empty())
        } else {
            None
        };
        let ev = self.evidence(acct, &rec, hc, now)?;
        let v = evaluate_account(&rec, &ev, hc, now);
        rec.last_success_at = v.last_success_at;
        rec.evidence = Some(v.counts);
        // A seat blocked on sign-in or verification is its own matter: never
        // part of a drain.
        let blocked = matches!(v.reason, Some(HealthReason::Signin | HealthReason::Auth));
        let member = (workspace_plan(acct) && !blocked)
            .then(|| rec.domain.clone())
            .flatten()
            .map(|d| DrainMember {
                account_id: acct.id.clone(),
                domain: d,
                plan_tier: norm(&acct.plan_tier),
                // A seat broken on its own evidence is excluded, so it is
                // no longer tried: it still counts as failing.
                failing: v.failing || broken_counts_as_failing(v.state, v.reason),
                serving: v.serving,
            });
        Ok((
            Judged {
                acct: acct.clone(),
                before,
                rec,
                state: v.state,
                reason: v.reason,
            },
            member,
        ))
    }

    /// Judge every account at `now`; store, publish and log what changed.
    /// Returns the accounts whose `(state, reason)` changed. One account's
    /// storage error skips that account only.
    pub fn evaluate(
        &self,
        now: DateTime<Utc>,
    ) -> CoreResult<Vec<(String, HealthState, Option<HealthReason>)>> {
        let cfg = self.config.current();
        let hc = &cfg.health;
        self.pool.health().set_enforce(hc.enforce);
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

        // Live heals seen before the evidence was read (an account healed
        // during this pass is left for the next one).
        let heals: HashMap<String, u64> = cfg
            .accounts
            .iter()
            .map(|a| (a.id.clone(), self.pool.health().heal_count(&a.id)))
            .collect();

        // Evidence pass: reads only, no lock held.
        let mut judged: Vec<Judged> = Vec::new();
        let mut members: Vec<DrainMember> = Vec::new();
        for acct in &cfg.accounts {
            let before = stored.remove(&acct.id);
            match self.judge(acct, before, hc, now) {
                Ok((j, m)) => {
                    judged.push(j);
                    members.extend(m);
                }
                Err(e) => {
                    tracing::warn!(account = %acct.id, error = %e, "account health evaluation skipped");
                }
            }
        }

        // A drained domain: every one of its accounts is flagged (a sign-in
        // or verification block keeps its own reason).
        let verdict = tenant_drain(&members, hc.tenant_drain_min_seats);
        let drained: HashSet<String> = verdict
            .iter()
            .flat_map(|d| d.accounts.iter().cloned())
            .collect();
        *self.drained.lock() = verdict
            .into_iter()
            .map(|d| {
                let plans = d
                    .plan_tier
                    .split(", ")
                    .map(str::to_string)
                    .collect::<BTreeSet<_>>();
                (d.domain, (plans, d.accounts))
            })
            .collect();

        // Write pass: each record is re-read under the lock and left for the
        // next pass if a probe, sign-in or re-enable changed it meanwhile.
        // An account removed meanwhile gets none.
        let _w = self.writes.lock();
        let live = self.config.current();
        let mut changed = Vec::new();
        for mut j in judged {
            if live.account(&j.acct.id).is_none() {
                continue;
            }
            let current = match self.db.account_health(&j.acct.id) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(account = %j.acct.id, error = %e, "account health write skipped");
                    continue;
                }
            };
            if current != j.before {
                continue;
            }
            // Healed live during this pass: a verdict that would flag the
            // account was drawn from evidence older than that success, so
            // it waits for the next pass (a healthy verdict needs no guard).
            let healed_meanwhile = heals.get(&j.acct.id).copied().unwrap_or(0)
                != self.pool.health().heal_count(&j.acct.id);
            if healed_meanwhile && (j.state != HealthState::Healthy || drained.contains(&j.acct.id))
            {
                continue;
            }
            if j.acct.enabled {
                let blocked = matches!(j.reason, Some(HealthReason::Signin | HealthReason::Auth));
                if drained.contains(&j.acct.id) && !blocked {
                    j.state = HealthState::Broken;
                    j.reason = Some(HealthReason::TenantDrain);
                }
                let was = (j.rec.state, j.rec.reason);
                if was != (j.state, j.reason) {
                    if j.state == HealthState::Broken && was.0 != HealthState::Broken {
                        // A suspect account refused again moves one backoff
                        // step on; anything else starts at the first step.
                        j.rec.probe_step = if was.0 == HealthState::Suspect {
                            j.rec.probe_step.saturating_add(1)
                        } else {
                            0
                        };
                        let due = now + hc.backoff(j.rec.probe_step);
                        j.rec.probe_due_at = Some(self.due_or_reset(&j.acct.id, due, now));
                    }
                    if j.state == HealthState::Healthy {
                        j.rec.probe_due_at = None;
                        j.rec.probe_step = 0;
                        j.rec.probe_misses = 0;
                    }
                    j.rec.set_state(j.state, j.reason, now);
                    changed.push((j.acct.id.clone(), j.state, j.reason));
                }
                self.pool.health().set(&j.acct.id, j.state, j.reason);
                self.report(&j.acct, &mut j.rec, was, now);
            }
            if j.before.as_ref().is_none_or(|b| !same_content(&j.rec, b)) {
                j.rec.updated_at = now;
                if let Err(e) = self.db.put_account_health(&j.rec) {
                    tracing::warn!(account = %j.acct.id, error = %e, "account health not stored");
                }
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

    /// Whether the account's plan includes the route model `canonical`
    /// (never a family its plan excludes, so never Claude or GPT on a
    /// Workspace seat).
    fn plan_allows(&self, acct: &AccountConfig, canonical: &str) -> bool {
        if workspace_plan(acct) && !canonical.to_ascii_lowercase().contains("gemini") {
            return false;
        }
        let now = self.pool.now();
        with_plan_exclusions(acct, self.pool.quotas().get(&acct.id), now).is_none_or(|q| {
            q.eligibility(canonical, now).reason.as_deref() != Some(PLAN_NOT_INCLUDED)
        })
    }

    /// The models a probe of `acct` tries, in order, always ones its plan
    /// includes, and always the same for the same config and catalogue:
    ///
    /// 1. `[health.probe_models]` for the provider (when the plan includes
    ///    it);
    /// 2. with the account's own model list known (its discovered
    ///    catalogue, [`Self::catalogue`]): the routed models serving it that
    ///    the list offers and the list's other models, by the provider's
    ///    preference (routed ones first within a rank), then the remaining
    ///    routed models;
    /// 3. otherwise the routed models serving it by the provider's
    ///    preference (lightest first, [`crate::probe::probe_preference`]),
    ///    then the other routed models serving it.
    ///
    /// Within that order, the first of each base model comes ahead of the
    /// other effort forms of a base already listed
    /// ([`crate::probe::distinct_bases_first`]), so a base the account
    /// cannot run takes one of the probe's tries, not several.
    ///
    /// The probe skips the ones its session does not offer and moves on
    /// after a model rejection ([`crate::probe`]). With no configured model,
    /// no model list and no preferred route, the harness's own default runs
    /// (the probe then falls back to the session's own models if the harness
    /// refuses it), never on a Workspace seat (its default may be a model
    /// the plan excludes): there every routed model is a candidate, and none
    /// is [`ProbeRefusal::NoAllowedModel`].
    pub fn probe_model(&self, acct: &AccountConfig) -> Result<ProbeModels, ProbeRefusal> {
        let cfg = self.config.current();
        fn push(out: &mut Vec<String>, m: &str) {
            let m = m.trim();
            if !m.is_empty() && !out.iter().any(|x| x == m) {
                out.push(m.to_string());
            }
        }
        let mut out: Vec<String> = Vec::new();
        if let Some(m) = cfg
            .health
            .probe_models
            .get(acct.provider.as_str())
            .map(|m| m.trim())
            .filter(|m| !m.is_empty())
            && self.plan_allows(acct, m)
        {
            push(&mut out, m);
        }
        // The harness model of each route serving the account: preferred
        // ones first (lightest first), then the rest in route order.
        let served = self.served_models(acct);
        let mut routed: Vec<String> = Vec::new();
        let mut preferred = false;
        for p in crate::probe::probe_preference(acct.provider) {
            for (c, hm) in &served {
                if c.to_ascii_lowercase().contains(p) {
                    preferred = true;
                    push(&mut routed, hm);
                }
            }
        }
        for (_, hm) in &served {
            push(&mut routed, hm);
        }
        let catalogue = self.catalogue(acct);
        if catalogue.is_empty() {
            if out.is_empty() && !preferred && !workspace_plan(acct) {
                return Ok(ProbeModels::HarnessDefault);
            }
            for m in &routed {
                push(&mut out, m);
            }
        } else {
            // The account's own models: the routed ones its list offers,
            // then the list's others (one per model, whatever the effort
            // form), by preference; routed ones first within a rank.
            let mut own: Vec<String> = Vec::new();
            for m in routed.iter().filter(|m| offers(&catalogue, m)) {
                push(&mut own, m);
            }
            for m in &catalogue {
                if !offers(&own, m) {
                    push(&mut own, m);
                }
            }
            own.sort_by_key(|m| probe_rank(acct.provider, m));
            for m in own.iter().chain(&routed) {
                push(&mut out, m);
            }
        }
        if out.is_empty() {
            return Err(ProbeRefusal::NoAllowedModel);
        }
        Ok(ProbeModels::Candidates(distinct_bases_first(out)))
    }

    /// The account's own model list: the text models discovered for it
    /// (its fresh discovered catalogue rows, polled from its provider or
    /// seen in its harness's sessions, as the router routes them: none
    /// while `catalog.enabled` is off, none older than the stale cutoff),
    /// only ones its plan includes, by [`crate::probe::probe_preference`]
    /// then id.
    pub fn catalogue(&self, acct: &AccountConfig) -> Vec<String> {
        let cfg = self.config.current();
        if !cfg.catalog.enabled {
            return Vec::new();
        }
        let cutoff = stale_cutoff(&cfg, self.pool.now());
        let mut out: Vec<String> = Vec::new();
        for r in self.pool.catalog().discovered() {
            let m = r.model_id.trim();
            if r.source_kind != DiscoveredSourceKind::Subscription
                || r.source_id != acct.id
                || r.last_seen_at < cutoff
                || r.image_generation
                || !discovered_model_id_ok(m)
                || m.eq_ignore_ascii_case("default")
                || out.iter().any(|x| x.eq_ignore_ascii_case(m))
                || !self.plan_allows(acct, m)
            {
                continue;
            }
            out.push(m.to_string());
        }
        out.sort_by(|a, b| {
            (probe_rank(acct.provider, a), a.to_ascii_lowercase())
                .cmp(&(probe_rank(acct.provider, b), b.to_ascii_lowercase()))
        });
        out
    }

    /// (canonical, harness model) of each routed model serving `acct` that
    /// its plan includes and that names its harness model, in route order.
    fn served_models(&self, acct: &AccountConfig) -> Vec<(String, String)> {
        self.routes_serving(acct)
            .into_iter()
            .filter_map(|(c, hm)| Some((c, hm?)))
            .collect()
    }

    /// (canonical, harness model if the route names one) of each routed
    /// model serving `acct` that its plan includes, in route order. An
    /// explicit route naming no harness model serves it too (on the
    /// harness's own choice).
    fn routes_serving(&self, acct: &AccountConfig) -> Vec<(String, Option<String>)> {
        let cfg = self.config.current();
        self.pool
            .effective_models(&cfg)
            .into_iter()
            .filter_map(|r| {
                let hm = serving_tier(&r.route, acct)?;
                Some((r.route.model.clone(), hm))
            })
            .filter(|(canonical, _)| self.plan_allows(acct, canonical))
            .collect()
    }

    /// The model a caller asked a probe of `acct` to run, exactly as asked
    /// (never another one), always one its plan includes:
    ///
    /// 1. a listed route serving it (an explicit route by name or alias, or
    ///    a discovered one): its harness model, or the name as given when
    ///    the route names none;
    /// 2. a routed model serving it by name, ignoring case: its harness
    ///    model, or the route's own model name when the route names none;
    /// 3. a model id it serves: one a routed model serving it runs as, or
    ///    one its own model list ([`Self::catalogue`]) offers;
    /// 4. a name a wildcard route gives the account's provider (and this
    ///    account): the name as given.
    ///
    /// Anything else is refused before any probe:
    /// [`ProbeRefusal::ModelNotAllowed`] for a model its plan excludes,
    /// [`ProbeRefusal::ModelNotServed`] for one nothing routes to it. A
    /// harness that then refuses the model reports `model_disabled`, which
    /// is no evidence about the account.
    fn explicit_probe_model(
        &self,
        acct: &AccountConfig,
        model: &str,
    ) -> Result<ProbeModels, ProbeRefusal> {
        let m = model.trim();
        // Never stored or echoed back when it is no model id at all.
        if !discovered_model_id_ok(m) {
            return Err(ProbeRefusal::ModelNotAllowed(String::new()));
        }
        let cfg = self.config.current();
        if let Some(r) = self.pool.resolve_listed_route(&cfg, m)
            && let Some(hm) = serving_tier(&r.route, acct)
        {
            if !self.plan_allows(acct, &r.route.model) {
                return Err(ProbeRefusal::ModelNotAllowed(m.to_string()));
            }
            // Its harness model, or (a route naming none) the name as
            // asked: never the harness's own choice in its place.
            return Ok(ProbeModels::Exact(hm.unwrap_or_else(|| m.to_string())));
        }
        let routes = self.routes_serving(acct);
        if let Some((c, hm)) = routes.iter().find(|(c, _)| c.eq_ignore_ascii_case(m)) {
            // Its harness model, or (a route naming none) the model as
            // routed: never the harness's own choice in its place.
            return Ok(ProbeModels::Exact(hm.clone().unwrap_or_else(|| c.clone())));
        }
        if !self.plan_allows(acct, m) {
            return Err(ProbeRefusal::ModelNotAllowed(m.to_string()));
        }
        let harness_models: Vec<String> = routes.into_iter().filter_map(|(_, hm)| hm).collect();
        let wildcard = || {
            self.pool
                .resolve_route(&cfg, m)
                .is_some_and(|r| r.source.is_wildcard() && serving_tier(&r.route, acct).is_some())
        };
        if offers(&harness_models, m) || offers(&self.catalogue(acct), m) || wildcard() {
            // Run as given: a wildcard's name is the model it routes.
            Ok(ProbeModels::Exact(m.to_string()))
        } else {
            Err(ProbeRefusal::ModelNotServed(m.to_string()))
        }
    }

    /// Run one probe on `account_id` now and apply its result. `trigger`:
    /// [`TRIGGER_AUTO`], [`TRIGGER_RECHECK`] or [`TRIGGER_MANUAL`]. A
    /// manual probe runs on a disabled account too. The probe runs on its
    /// own task: a caller that goes away (a client timeout, a cancelled
    /// call) never loses its result nor leaves the account marked running.
    pub async fn probe_now(
        self: &Arc<Self>,
        account_id: &str,
        trigger: &str,
    ) -> Result<(ProbeResult, HealthRecord), ProbeRefusal> {
        self.probe_now_on(account_id, trigger, None).await
    }

    /// [`Self::probe_now`] on the model a caller asked for, when given: that
    /// model only, no fallback, refused before any probe when the plan
    /// excludes it ([`ProbeRefusal::ModelNotAllowed`]) or nothing routes it
    /// to the account ([`ProbeRefusal::ModelNotServed`]; see
    /// `explicit_probe_model`).
    pub async fn probe_now_on(
        self: &Arc<Self>,
        account_id: &str,
        trigger: &str,
        model: Option<&str>,
    ) -> Result<(ProbeResult, HealthRecord), ProbeRefusal> {
        let cfg = self.config.current();
        let acct = cfg
            .account(account_id)
            .cloned()
            .ok_or(ProbeRefusal::UnknownAccount)?;
        if !self.prober.supports(acct.provider) {
            return Err(ProbeRefusal::Unsupported(acct.provider));
        }
        let models = match model {
            Some(m) => self.explicit_probe_model(&acct, m)?,
            None => self.probe_model(&acct)?,
        };
        if !self.inflight.lock().insert(acct.id.clone()) {
            return Err(ProbeRefusal::Busy);
        }
        let guard = InflightGuard {
            set: self.inflight.clone(),
            id: acct.id.clone(),
        };
        let timeout = std::time::Duration::from_secs(cfg.health.probe_timeout_secs.max(1));
        let allow: ModelFilter = {
            let me = self.clone();
            let acct = acct.clone();
            Arc::new(move |m: &str| me.plan_allows(&acct, m))
        };
        let me = self.clone();
        let trigger = trigger.to_string();
        let task = tokio::spawn(async move {
            let _guard = guard;
            let started = me.pool.now();
            let mut result = me.prober.probe(&acct, models, allow, timeout).await;
            // Times on the router's clock (the prober's own may differ).
            result.at = started;
            result.trigger = Some(trigger);
            if let Some(e) = result.error.take() {
                let project = me.db.account_meta(&acct.id, META_PROJECT_ID).ok().flatten();
                let known: Vec<&str> = project.as_deref().into_iter().collect();
                result.error = scrub_probe_error_known(&e, &known);
            }
            let rec = me.apply(&acct, &result);
            (result, rec)
        });
        task.await.map_err(|_| {
            tracing::warn!(account = %account_id, error = TASK_CUT_OFF, "probe task failed");
            ProbeRefusal::Failed
        })
    }

    /// Store a probe result and publish its effect. For an account removed
    /// during the probe nothing is stored, published or logged: the record is
    /// only the answer to whoever asked.
    fn apply(&self, acct: &AccountConfig, result: &ProbeResult) -> HealthRecord {
        let _w = self.writes.lock();
        let cfg = self.config.current();
        let hc = cfg.health.clone();
        if cfg.account(&acct.id).is_none() {
            let mut rec = HealthRecord::new(&acct.id, result.at);
            apply_probe(&mut rec, result, &hc);
            return rec;
        }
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
        if let Some(due) = rec.probe_due_at {
            rec.probe_due_at = Some(self.due_or_reset(&acct.id, due, result.at));
        }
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
            model = result.model.as_deref().unwrap_or("(none selected)"),
            class = result.error_class.map(|c| c.as_str()).unwrap_or(""),
            latency_ms = result.latency_ms,
            state = rec.state.as_str(),
            "account validation probe"
        );
        rec
    }

    /// Automatic probes due at `now`: enabled accounts of an
    /// `auto_probe_providers` provider, `unverified` (after sign-in or
    /// re-enable) or `broken` / `suspect` (backoff re-check), not blocked on
    /// sign-in, under the daily cap and not already running. Each is
    /// counted towards the cap as it is picked.
    pub fn due_probes(&self, now: DateTime<Utc>) -> CoreResult<Vec<(String, &'static str)>> {
        let _w = self.writes.lock();
        let cfg = self.config.current();
        let hc = &cfg.health;
        if !hc.probe {
            return Ok(Vec::new());
        }
        let inflight = self.inflight.lock().clone();
        let mut out = Vec::new();
        for mut rec in self.db.list_account_health()? {
            let Some(acct) = cfg.account(&rec.account_id) else {
                continue;
            };
            if !acct.enabled
                || !hc.auto_probes(acct.provider)
                || !self.prober.supports(acct.provider)
                || inflight.contains(&acct.id)
                || matches!(rec.reason, Some(HealthReason::Signin | HealthReason::Auth))
                || rec.probe_due_at.is_none_or(|t| t > now)
            {
                continue;
            }
            let trigger = match rec.state {
                HealthState::Unverified => TRIGGER_AUTO,
                HealthState::Broken | HealthState::Suspect => TRIGGER_RECHECK,
                HealthState::Healthy => continue,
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
    /// own task, at most [`AUTO_PROBE_CONCURRENCY`] at a time).
    pub async fn tick(self: &Arc<Self>) {
        let now = self.pool.now();
        let me = self.clone();
        let evaluated = tokio::task::spawn_blocking(move || {
            match me.evaluate(now) {
                Ok(changed) => {
                    for (id, state, reason) in changed {
                        tracing::info!(account = %id, state = state.as_str(), reason = reason.map(|r| r.as_str()).unwrap_or(""), "account health changed");
                    }
                }
                Err(e) => tracing::warn!(error = %e, "account health evaluation failed"),
            }
            if let Err(e) = me.release_due(now) {
                tracing::warn!(error = %e, "could not release due accounts");
            }
            // Probes run even when evaluation failed.
            me.due_probes(now)
        })
        .await;
        let due = match evaluated {
            Ok(Ok(due)) => due,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "could not pick due probes");
                return;
            }
            Err(_) => {
                tracing::warn!(error = TASK_CUT_OFF, "account health pass panicked");
                return;
            }
        };
        for (id, trigger) in due {
            let me = self.clone();
            let slots = self.auto_slots.clone();
            tokio::spawn(async move {
                let Ok(_slot) = slots.acquire_owned().await else {
                    return;
                };
                if let Err(r) = me.probe_now(&id, trigger).await {
                    tracing::debug!(account = %id, ?r, "automatic probe skipped");
                }
            });
        }
    }

    /// Evaluate every `[health] interval_secs` until `stop` turns true.
    pub fn spawn(self: Arc<Self>, mut stop: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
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
        })
    }

    /// Whether a probe of the account is running now.
    pub fn probing(&self, account_id: &str) -> bool {
        self.inflight.lock().contains(account_id)
    }

    /// Enabled accounts health excludes now (enforced and broken), each with
    /// the time it is next re-checked (else a day from `now`): capacity, the
    /// forecast and auto-consume treat them as hard locked until then.
    pub fn excluded_until(&self, now: DateTime<Utc>) -> BTreeMap<String, DateTime<Utc>> {
        let cfg = self.config.current();
        let due: HashMap<String, Option<DateTime<Utc>>> = self
            .db
            .list_account_health()
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.account_id, r.probe_due_at))
            .collect();
        cfg.accounts
            .iter()
            .filter(|a| a.enabled && self.pool.health().excluded(&a.id).is_some())
            .map(|a| {
                let until = due
                    .get(&a.id)
                    .copied()
                    .flatten()
                    .filter(|t| *t > now)
                    .unwrap_or(now + Duration::hours(24));
                (a.id.clone(), until)
            })
            .collect()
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
        let mut v = record_view(&rec, hc, acct.enabled, self.prober.supports(acct.provider));
        let auto = hc.probe && hc.auto_probes(acct.provider);
        if !auto {
            // Probed on demand only: no automatic test is coming. A broken
            // account is released back into rotation (as suspect) instead,
            // at its re-check time.
            v["next_release_at"] = if acct.enabled && rec_is_releasable(&v) {
                v["next_probe_at"].clone()
            } else {
                Value::Null
            };
            v["next_probe_at"] = Value::Null;
        } else {
            v["next_release_at"] = Value::Null;
        }
        v["auto_probe"] = json!(auto);
        v["probing"] = json!(self.probing(&acct.id));
        v
    }

    /// `account_health` for the overview and `quotas_summary`, and the
    /// attention flags.
    ///
    /// - Counts of enabled accounts per state; `attention` is how many
    ///   enabled accounts the flags below name (an account needing sign-in
    ///   or verification already has its own flag and is not counted
    ///   again).
    /// - One `account_health` flag per enabled suspect or broken account
    ///   outside a drained domain; one `tenant_drain` flag per drained
    ///   Workspace domain instead of its seats.
    pub fn summary(&self) -> (Value, Vec<Value>) {
        let cfg = self.config.current();
        let recs: HashMap<String, HealthRecord> = self
            .db
            .list_account_health()
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.account_id.clone(), r))
            .collect();
        // Only domains the latest evaluation found drained are flagged as
        // such; a seat keeping a drain reason after its domain recovered is
        // flagged on its own.
        let drained_now = self.drained.lock().clone();
        let in_drain: HashMap<&str, &str> = drained_now
            .iter()
            .flat_map(|(d, (_, seats))| seats.iter().map(move |s| (s.as_str(), d.as_str())))
            .collect();
        let mut counts: BTreeMap<&'static str, u32> =
            HealthState::ALL.iter().map(|s| (s.as_str(), 0)).collect();
        let mut attention_n = 0u32;
        let mut attention = Vec::new();
        let mut domains: BTreeMap<String, DrainedSeats> = BTreeMap::new();
        for acct in cfg.accounts.iter().filter(|a| a.enabled) {
            let Some(rec) = recs.get(&acct.id) else {
                *counts.entry("healthy").or_default() += 1;
                continue;
            };
            *counts.entry(rec.state.as_str()).or_default() += 1;
            if !rec.state.needs_attention()
                || matches!(rec.reason, Some(HealthReason::Signin | HealthReason::Auth))
            {
                continue;
            }
            attention_n += 1;
            if let Some(domain) = in_drain.get(acct.id.as_str()) {
                let plans = drained_now
                    .get(*domain)
                    .map(|(p, _)| p.clone())
                    .unwrap_or_default();
                let e = domains
                    .entry(domain.to_string())
                    .or_insert_with(|| (plans, Vec::new(), rec.since));
                e.1.push(acct.id.clone());
                e.2 = e.2.min(rec.since);
                continue;
            }
            let mut flag = json!({
                "kind": "account_health",
                "account_id": acct.id,
                "provider": acct.provider,
                "state": rec.state,
                "reason": rec.reason,
                "since": rec.since,
            });
            if let Some(d) = &rec.domain {
                flag["domain"] = json!(d);
            }
            attention.push(flag);
        }
        let drained: Vec<Value> = domains
            .into_iter()
            .map(|(domain, (plans, accounts, since))| {
                let plan = plans.into_iter().collect::<Vec<_>>().join(", ");
                attention.push(json!({
                    "kind": "tenant_drain",
                    "domain": domain,
                    "provider": SubscriptionProvider::Antigravity,
                    "plan_tier": plan,
                    "accounts": accounts,
                    "reason": HealthReason::TenantDrain,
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

/// Whether a record view is of a broken account the monitor releases back
/// into rotation at its re-check time.
fn rec_is_releasable(v: &Value) -> bool {
    v["state"] == "broken" && !matches!(v["reason"].as_str(), Some("SIGNIN" | "AUTH"))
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
        && matches!(
            rec.state,
            HealthState::Unverified | HealthState::Broken | HealthState::Suspect
        )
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
