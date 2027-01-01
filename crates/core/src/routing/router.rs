//! The model pool router: turns `(model, session)` into an ordered failover plan.

use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;

use super::hints::HintBoard;
use super::lock::{
    LockKind, QuotaLockTable, TRANSIENT_ESCALATED_LOCK_SECS, TRANSIENT_ESCALATION_THRESHOLD,
};
use super::org::OrgBoard;
use super::priority::PriorityBoard;
use super::reset_lists::ResetListBoard;
use super::session::{AffinityTable, SessionKey};
use super::{ModelRoute, RouteTier, RoutingStrategy, TierTarget};
use crate::account_health::{HealthBoard, account_of_key};
use crate::catalog::{ModelCatalog, ResolvedRoute, RouteSource, lists_model};
use crate::clock::SharedClock;
use crate::config::{AccountConfig, RouterConfig};
use crate::provider::SubscriptionProvider;
use crate::quota::{DISABLED, Eligibility, QuotaGraph};

/// Lock/affinity key for a subscription account.
pub fn account_key(id: &str) -> String {
    format!("acct:{id}")
}

/// Lock key for one canonical model on a subscription account: a plan that
/// does not include the model locks only this pair, so the account keeps
/// serving its other models and other accounts keep serving this model.
pub fn account_model_key(account_id: &str, canonical_model: &str) -> String {
    format!("acct:{account_id}:{canonical_model}")
}

/// Lock/affinity key for a custom API provider (provider-wide: spend ledger,
/// session affinity, error targets and provider-wide hard locks).
pub fn api_key(id: &str) -> String {
    format!("api:{id}")
}

/// Lock key for one upstream model on a custom API provider: transient locks
/// and failure streaks are scoped here so one failing model never takes its
/// healthy siblings on the same provider down with it.
pub fn api_model_key(provider_id: &str, upstream_model: &str) -> String {
    format!("api:{provider_id}:{upstream_model}")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub account_id: String,
    pub provider: SubscriptionProvider,
    /// Wait this long before using the candidate (short transient lock on a sticky account).
    pub wait_ms: Option<u64>,
    pub remaining_pct: f64,
    pub hint_weight: f64,
    pub reason: String,
}

impl Candidate {
    pub fn key(&self) -> String {
        account_key(&self.account_id)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum PlannedTierKind {
    Subscription {
        provider: SubscriptionProvider,
        candidates: Vec<Candidate>,
    },
    /// Ordering inside API pools is decided by the proxy's provider pool
    /// (breakers, spend caps, EWMA latency, cost).
    Api { providers: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedTier {
    /// Index of the tier in the model route (`None` for the leading affinity tier).
    pub tier_index: Option<usize>,
    pub strategy: RoutingStrategy,
    #[serde(flatten)]
    pub kind: PlannedTierKind,
    /// Targets excluded from this tier and why.
    pub skipped: Vec<(String, String)>,
}

impl PlannedTier {
    pub fn is_empty(&self) -> bool {
        match &self.kind {
            PlannedTierKind::Subscription { candidates, .. } => candidates.is_empty(),
            PlannedTierKind::Api { providers } => providers.is_empty(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "decision")]
pub enum AffinityDecision {
    /// No session signal.
    None,
    /// Session seen for the first time; it will be bound to whatever serves it.
    NewBinding,
    /// Sticky target is healthy and leads the plan.
    Hit { target: String },
    /// Sticky target is briefly locked: wait to keep its warm prompt cache.
    WaitThenUse { target: String, wait_ms: u64 },
    /// Sticky target cannot serve (hard quota, ineligible, long lock): fail over.
    Failover { from: String, reason: String },
    /// The session sat idle past the warm-cache window and the router now
    /// prefers another account: it moves there (its prompt cache is cold anyway).
    ColdRotation {
        from: String,
        to: String,
        idle_secs: u64,
    },
}

/// Prefix of the skip reason for a transiently locked target.
const LOCKED_TRANSIENT: &str = "LOCKED:Transient";

/// Prefix of the skip reason for an account whose plan refused this model
/// (a hard lock on [`account_model_key`]), followed by `:` and the short
/// reason. Distinct from `LOCKED:` so the proxy can tell "this route cannot
/// serve the model at all" (a 400) from "out of capacity for now" (a 503).
pub const MODEL_UNSUPPORTED: &str = "MODEL_UNSUPPORTED";

/// Skip reason for a route's API provider id that is missing from the
/// config: nothing could serve through it, now or later.
pub const UNKNOWN_TARGET: &str = "UNKNOWN";

/// Lock reason for an account whose harness rejected the model it was asked
/// to select (`session/set_model` or the model option). Locked on
/// [`account_model_key`] only, for [`HARNESS_MODEL_REJECT_LOCK_SECS`]: a
/// client-chosen model name can never take a whole account out of service.
pub const HARNESS_MODEL_REJECTED: &str = "harness rejected this model";

/// How long a harness model rejection keeps the (account, model) pair off.
pub const HARNESS_MODEL_REJECT_LOCK_SECS: i64 = 300;

/// Lock reason for a learned model exclusion: the harness said this account
/// cannot use the model as signed in (Antigravity: "not available for the
/// current authentication method"; any of [`ACCOUNT_REFUSAL_WORDINGS`]).
/// Locked on [`account_model_key`] only, for
/// [`HARNESS_MODEL_EXCLUDED_SECS`]. Such a refusal holds until the account's
/// sign-in or plan changes, so a short lock only makes every request walk
/// the pool again. Lifted early by a success on the pair, the account
/// listing the model ([`ModelPoolRouter::lift_listed_exclusions`]), a plan
/// change ([`ModelPoolRouter::lift_exclusions`]), a fresh sign-in
/// ([`ModelPoolRouter::clear_account_model_locks`]), or a manual clear.
pub const HARNESS_MODEL_EXCLUDED: &str = "model not available for this account";

/// How long a learned model exclusion keeps the (account, model) pair off.
pub const HARNESS_MODEL_EXCLUDED_SECS: i64 = 86_400;

/// The harness wordings (matched lowercase, anywhere in the refusal) that
/// say this account, as signed in, cannot use the model: the only refusals
/// [`HarnessRejection::classify`] reads as a learned exclusion. Deliberately
/// narrower than the probe classifier
/// ([`crate::account_health::classify_probe_error_for`]): "not found",
/// "unknown model", "unsupported model", "model is not available" or a bare
/// "model disabled" describe a harness version, a rollout or a client-typed
/// name, never the account, so they keep the short
/// [`HARNESS_MODEL_REJECTED`] lock.
pub const ACCOUNT_REFUSAL_WORDINGS: &[&str] = &[
    // Antigravity: "Model 'x' is not available for the current
    // authentication method." (also covers a shortened "auth").
    "not available for the current auth",
    "not available for your plan",
    "not supported for this account",
    "does not have access to model",
    "not enabled for",
];

/// What a harness's refusal of a model says about the (account, model)
/// pair. Read from the harness's own words where they are seen
/// ([`HarnessRejection::classify`]) and carried with the client-safe error,
/// so every lock site locks the pair the same way ([`HarnessRejection::lock`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessRejection {
    /// This account cannot use the model as signed in (a plan, sign-in
    /// method or availability refusal): a learned exclusion,
    /// [`HARNESS_MODEL_EXCLUDED`].
    Excluded,
    /// Any other refusal: the short [`HARNESS_MODEL_REJECTED`] lock.
    #[default]
    Rejected,
}

impl HarnessRejection {
    /// Classify a harness's refusal `message` of a model:
    /// [`HarnessRejection::Excluded`] exactly when it carries one of the
    /// account-scoped [`ACCOUNT_REFUSAL_WORDINGS`]; anything else (a model
    /// not found, unknown, unsupported or disabled harness-wide) is
    /// [`HarnessRejection::Rejected`].
    pub fn classify(message: &str) -> Self {
        let t = message.to_ascii_lowercase();
        if ACCOUNT_REFUSAL_WORDINGS.iter().any(|w| t.contains(w)) {
            HarnessRejection::Excluded
        } else {
            HarnessRejection::Rejected
        }
    }

    /// How long to hard-lock the (account, model) pair, and the lock reason.
    pub fn lock(self) -> (Duration, &'static str) {
        match self {
            HarnessRejection::Excluded => (
                Duration::seconds(HARNESS_MODEL_EXCLUDED_SECS),
                HARNESS_MODEL_EXCLUDED,
            ),
            HarnessRejection::Rejected => (
                Duration::seconds(HARNESS_MODEL_REJECT_LOCK_SECS),
                HARNESS_MODEL_REJECTED,
            ),
        }
    }

    /// The lock reason alone (see [`HarnessRejection::lock`]).
    pub fn reason(self) -> &'static str {
        self.lock().1
    }

    /// The rejection a pair lock with `reason` stands for, if it is one.
    pub fn of_reason(reason: &str) -> Option<Self> {
        match reason {
            HARNESS_MODEL_EXCLUDED => Some(HarnessRejection::Excluded),
            HARNESS_MODEL_REJECTED => Some(HarnessRejection::Rejected),
            _ => None,
        }
    }

    /// What a plan that left nothing says about the model (`skipped` is
    /// its `(key, reason)` skips): `Some` only when every skip is
    /// [`skip_is_harness_rejection`] and at least one is a harness's own
    /// refusal, an exclusion only when every refusal is one. `None` when any
    /// target may serve once a lock, quota or plan clears.
    pub fn of_skips<'a>(skipped: impl IntoIterator<Item = &'a (String, String)>) -> Option<Self> {
        let mut seen: Option<Self> = None;
        for (_, why) in skipped {
            if why == DISABLED {
                continue;
            }
            let r = why
                .strip_prefix(MODEL_UNSUPPORTED)
                .and_then(|r| r.strip_prefix(':'))
                .and_then(Self::of_reason)?;
            seen = Some(seen.map_or(r, |s| s.and(r)));
        }
        seen
    }

    /// Two refusals as one: an exclusion only when both are.
    pub fn and(self, other: Self) -> Self {
        if self == HarnessRejection::Excluded && other == HarnessRejection::Excluded {
            HarnessRejection::Excluded
        } else {
            HarnessRejection::Rejected
        }
    }
}

/// Whether a pair lock reason is a harness's own refusal of the model
/// ([`HARNESS_MODEL_REJECTED`] or [`HARNESS_MODEL_EXCLUDED`]), not a plan
/// refusal or a limit.
pub fn is_harness_rejection_reason(reason: &str) -> bool {
    HarnessRejection::of_reason(reason).is_some()
}

/// Skip reason for an account its operator set to rest
/// ([`super::RoutingPriority::Rest`]): it takes no traffic, and a session bound to
/// it fails over.
pub const RESTING: &str = "RESTING";

/// Prefix of the skip reason for an account its health check found broken
/// ([`crate::account_health::HealthState::Broken`], while
/// `[health] enforce` is on), followed by `:` and the reason code
/// (`BROKEN:NEVER_SERVED`). Like a hard lock, it takes no traffic until a
/// probe or a real success clears it.
pub const BROKEN: &str = "BROKEN";

/// Whether a plan skip reason ([`PlannedTier::skipped`]) leaves nothing
/// that target could serve for this model: the target
/// is disabled, or its harness already rejected the model
/// ([`HARNESS_MODEL_REJECTED`] or [`HARNESS_MODEL_EXCLUDED`]). A plan
/// refusal, a lock or an ineligible account does not count: the model
/// exists or may be servable later. Only when every skip is one of these
/// may a wildcard miss be negative-cached.
pub fn skip_is_harness_rejection(why: &str) -> bool {
    why == DISABLED
        || why
            .strip_prefix(MODEL_UNSUPPORTED)
            .and_then(|r| r.strip_prefix(':'))
            .is_some_and(is_harness_rejection_reason)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutePlan {
    pub model: String,
    pub session: Option<String>,
    pub affinity: AffinityDecision,
    pub tiers: Vec<PlannedTier>,
    /// Stamp to pass back to `observe_success` for the monotonic lock guard.
    pub sent_at: DateTime<Utc>,
    /// Where the route came from (explicit, discovered or wildcard).
    #[serde(default)]
    pub source: RouteSource,
    /// When each target the plan skipped can serve again, in skip order
    /// (feeds the router's own `Retry-After`). Never serialized: plan views
    /// (`route_test`, MCP) are unchanged.
    #[serde(skip)]
    pub skipped_retry: Vec<(String, RetryAt)>,
}

impl RoutePlan {
    /// Flattened failover chain of target keys, in order.
    pub fn chain(&self) -> Vec<String> {
        let mut out = Vec::new();
        for t in &self.tiers {
            match &t.kind {
                PlannedTierKind::Subscription { candidates, .. } => {
                    out.extend(candidates.iter().map(Candidate::key))
                }
                PlannedTierKind::Api { providers } => {
                    out.extend(providers.iter().map(|p| api_key(p)))
                }
            }
        }
        out
    }

    /// The [`RetryFloor`] of the skipped targets `keep` accepts.
    pub fn skipped_retry_floor(&self, keep: impl Fn(&str) -> bool) -> RetryFloor {
        let mut floor = RetryFloor::default();
        for (key, at) in &self.skipped_retry {
            if keep(key) {
                floor.note(*at);
            }
        }
        floor
    }
}

/// When a target that cannot serve a request now can serve one again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryAt {
    /// At a known time (a lock ends, a quota window resets, a breaker
    /// closes, a spend cap rolls over).
    At(DateTime<Utc>),
    /// Nothing on a clock brings it back (disabled, resting, broken, plan
    /// refusal, ineligible, unknown target, a $0 spend cap).
    Never,
    /// It may serve at any moment, or when is unknown (a failure that left
    /// no lock, a quota exhaustion with no known reset).
    Unknown,
}

impl RetryAt {
    /// When an account ineligible for a model (`e.eligible == false`) can
    /// serve it again: only quota exhaustion waits on a clock (its reset,
    /// unknown without one); any other cause is never.
    pub fn of_ineligible(e: &Eligibility) -> RetryAt {
        let exhausted = e
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with("EXHAUSTED:"));
        if exhausted {
            e.eligible_again_at.map_or(RetryAt::Unknown, RetryAt::At)
        } else {
            RetryAt::Never
        }
    }
}

/// Folds [`RetryAt`]s into the earliest time any target can serve again:
/// `Never` targets are ignored, and any `Unknown` one means there is no such
/// time (an immediate retry may succeed).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetryFloor {
    earliest: Option<DateTime<Utc>>,
    unknown: bool,
}

impl RetryFloor {
    pub fn note(&mut self, at: RetryAt) {
        match at {
            RetryAt::At(t) => self.earliest = Some(self.earliest.map_or(t, |e| e.min(t))),
            RetryAt::Never => {}
            RetryAt::Unknown => self.unknown = true,
        }
    }

    pub fn merge(&mut self, other: RetryFloor) {
        if let Some(t) = other.earliest {
            self.note(RetryAt::At(t));
        }
        self.unknown |= other.unknown;
    }

    /// The earliest time a target can serve again: `None` when no target has
    /// a known time, or when any may serve now or at an unknown time.
    pub fn earliest(&self) -> Option<DateTime<Utc>> {
        if self.unknown { None } else { self.earliest }
    }

    /// Whether any target noted can serve again at all: at a known time or
    /// an unknown one. Only `Never` targets (or none) make this `false`.
    pub fn any(&self) -> bool {
        self.unknown || self.earliest.is_some()
    }
}

#[derive(Debug, Error, Clone, PartialEq, Serialize, Deserialize)]
pub enum RouteError {
    #[error("unknown model `{0}`")]
    UnknownModel(String),
    #[error("no capacity for `{model}`: every tier is exhausted or ineligible")]
    NoCapacity {
        model: String,
        skipped: Vec<(String, String)>,
        /// [`RetryFloor::earliest`] of every skipped target: when one of
        /// them can serve again, if known. Derived from `skipped_retry` and
        /// kept for the serialized form only; no operator view reads it. The
        /// proxy's `Retry-After` reads `skipped_retry`, filtered by the
        /// request's shape.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_at: Option<DateTime<Utc>>,
        /// When each skipped target can serve again, in skip order, as on
        /// [`RoutePlan::skipped_retry`]. Never serialized.
        #[serde(skip)]
        skipped_retry: Vec<(String, RetryAt)>,
    },
}

impl RouteError {
    /// The message for a data-plane caller. It names only the model the
    /// caller asked for (which may be an alias), never the resolved route
    /// name; `Display` keeps the resolved name for operator diagnostics.
    pub fn client_message(&self, requested_model: &str) -> String {
        self.client_message_until(requested_model, None)
    }

    /// [`Self::client_message`], naming when capacity returns (`until`,
    /// already formatted for the client) for a pool that stays dry past the
    /// router's retry hint.
    pub fn client_message_until(&self, requested_model: &str, until: Option<&str>) -> String {
        match self {
            RouteError::UnknownModel(m) => format!("unknown model `{m}`"),
            RouteError::NoCapacity { .. } => {
                let until = until.map(|t| format!(" until {t}")).unwrap_or_default();
                format!(
                    "no capacity for `{requested_model}`{until}: every tier is exhausted or \
                     ineligible"
                )
            }
        }
    }
}

/// Decrements the active-session counter when dropped.
pub struct SessionGuard {
    key: String,
    active: Arc<Mutex<HashMap<String, usize>>>,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut g = self.active.lock();
        if let Some(n) = g.get_mut(&self.key) {
            *n = n.saturating_sub(1);
        }
    }
}

struct Scored {
    cand: Candidate,
    elig: Eligibility,
    priority: i32,
    weight: u32,
    order: usize,
    /// Routing priority band ([`super::RoutingPriority::band`]): `0` use first,
    /// `1` normal, `2` save for last.
    band: u8,
    /// Health rank ([`crate::account_health::HealthState::rank`]): `0`
    /// healthy, `1` unverified, `2` suspect (always `0` when health is not
    /// enforced).
    health: u8,
}

/// Whether `s` orders accounts by an upcoming quota reset: the strategies
/// that pour traffic onto one account until its window runs out, and so the
/// only ones warm-session admission smoothing applies to.
fn is_quota_reset_strategy(s: RoutingStrategy) -> bool {
    matches!(
        s,
        RoutingStrategy::Soonest7dReset
            | RoutingStrategy::Soonest5hReset
            | RoutingStrategy::FamilySoonestReset
    )
}

/// Soft admission smoothing for one plan (quota-reset strategies only):
/// inside a priority band, after planner hints, accounts with healthy 5h
/// headroom go before low ones, then accounts holding fewer warm sessions
/// (in buckets of `cap`) before busier ones. Sessions already bound to an
/// account are pulled out by affinity first, so they are never moved.
#[derive(Debug, Default)]
struct Admission {
    /// Effective 5h headroom floor in percent; `0` = off.
    floor: f64,
    /// Warm sessions per account bucket; `0` = off.
    cap: usize,
    /// Warm sessions per target key.
    warm: HashMap<String, usize>,
}

impl Admission {
    fn low_headroom(&self, e: &Eligibility) -> bool {
        self.floor > 0.0 && e.short_window_remaining_pct.is_some_and(|r| r < self.floor)
    }

    fn warm_bucket(&self, key: &str) -> usize {
        if self.cap == 0 {
            return 0;
        }
        self.warm.get(key).copied().unwrap_or(0) / self.cap
    }
}

pub struct ModelPoolRouter {
    quotas: Arc<QuotaGraph>,
    locks: Arc<QuotaLockTable>,
    affinity: Arc<AffinityTable>,
    hints: Arc<HintBoard>,
    clock: SharedClock,
    active: Arc<Mutex<HashMap<String, usize>>>,
    latency_ms: Mutex<HashMap<String, f64>>,
    wrr: Mutex<HashMap<(String, usize), HashMap<String, i64>>>,
    catalog: Arc<ModelCatalog>,
    priorities: Arc<PriorityBoard>,
    orgs: Arc<OrgBoard>,
    reset_lists: ResetListBoard,
    health: Arc<HealthBoard>,
    prompt_caps: Arc<crate::modality::PromptCapsBoard>,
    cli_versions: Arc<crate::grok::CliVersions>,
    harness_speeds: Arc<crate::catalog::HarnessSpeedBoard>,
}

impl ModelPoolRouter {
    pub fn new(clock: SharedClock) -> Self {
        Self {
            quotas: Arc::new(QuotaGraph::new()),
            locks: Arc::new(QuotaLockTable::new()),
            affinity: Arc::new(AffinityTable::new()),
            hints: Arc::new(HintBoard::new()),
            clock,
            active: Arc::new(Mutex::new(HashMap::new())),
            latency_ms: Mutex::new(HashMap::new()),
            wrr: Mutex::new(HashMap::new()),
            catalog: Arc::new(ModelCatalog::new()),
            priorities: Arc::new(PriorityBoard::new()),
            orgs: Arc::new(OrgBoard::new()),
            reset_lists: ResetListBoard::default(),
            health: Arc::new(HealthBoard::new()),
            prompt_caps: Arc::new(crate::modality::PromptCapsBoard::new()),
            cli_versions: Arc::default(),
            harness_speeds: Arc::new(crate::catalog::HarnessSpeedBoard::new()),
        }
    }

    /// The speed option each account's ACP harness offered per route
    /// (see [`crate::catalog::HarnessSpeedBoard`]).
    pub fn harness_speeds(&self) -> &Arc<crate::catalog::HarnessSpeedBoard> {
        &self.harness_speeds
    }

    /// What each account's ACP harness advertised in `promptCapabilities`
    /// (a hint only; see [`crate::modality::PromptCaps`]).
    pub fn prompt_caps(&self) -> &Arc<crate::modality::PromptCapsBoard> {
        &self.prompt_caps
    }

    /// The version each Grok account's CLI reported.
    pub fn cli_versions(&self) -> &Arc<crate::grok::CliVersions> {
        &self.cli_versions
    }

    /// Live account health (broken accounts excluded, unverified and suspect
    /// ones ranked last, while enforced).
    pub fn health(&self) -> &Arc<HealthBoard> {
        &self.health
    }

    /// Provider organization of each account (org-aware warm failover).
    pub fn orgs(&self) -> &Arc<OrgBoard> {
        &self.orgs
    }

    /// The accounts whose list of banked resets does not load.
    pub fn reset_lists(&self) -> &ResetListBoard {
        &self.reset_lists
    }

    /// Operator routing priorities (use first, save for last, rest).
    pub fn priorities(&self) -> &Arc<PriorityBoard> {
        &self.priorities
    }

    /// The dynamic model catalog (discovered models, negative cache).
    pub fn catalog(&self) -> &Arc<ModelCatalog> {
        &self.catalog
    }

    /// Resolve `model` now: explicit route, then discovered, then wildcard
    /// (see [`crate::catalog`]).
    pub fn resolve_route(&self, cfg: &RouterConfig, model: &str) -> Option<ResolvedRoute> {
        self.catalog.resolve(cfg, model, self.clock.now())
    }

    /// Resolve `model` to an explicit or discovered route only: the routes
    /// model listings show. Never a wildcard.
    pub fn resolve_listed_route(&self, cfg: &RouterConfig, model: &str) -> Option<ResolvedRoute> {
        self.catalog.resolve_listed(cfg, model, self.clock.now())
    }

    /// Explicit routes (config order), then active discovered routes. Never
    /// wildcards.
    pub fn effective_models(&self, cfg: &RouterConfig) -> Vec<ResolvedRoute> {
        self.catalog.effective_models(cfg, self.clock.now())
    }

    /// The `harness_model` of the first subscription tier of `model`'s
    /// resolved route that serves `account`.
    pub fn harness_model_for(
        &self,
        cfg: &RouterConfig,
        model: &str,
        account: &AccountConfig,
    ) -> Option<String> {
        self.resolve_route(cfg, model)?
            .route
            .harness_model_for(account)
    }

    pub fn quotas(&self) -> &Arc<QuotaGraph> {
        &self.quotas
    }
    pub fn locks(&self) -> &Arc<QuotaLockTable> {
        &self.locks
    }
    pub fn affinity(&self) -> &Arc<AffinityTable> {
        &self.affinity
    }
    pub fn hints(&self) -> &Arc<HintBoard> {
        &self.hints
    }
    pub fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    pub fn active_sessions(&self, key: &str) -> usize {
        self.active.lock().get(key).copied().unwrap_or(0)
    }

    /// Count an in-flight session on `key` until the guard drops.
    pub fn session_started(&self, key: &str) -> SessionGuard {
        *self.active.lock().entry(key.to_string()).or_insert(0) += 1;
        SessionGuard {
            key: key.to_string(),
            active: self.active.clone(),
        }
    }

    /// Feed a time-to-first-token sample (EWMA, alpha 0.2).
    pub fn record_latency(&self, key: &str, ttft_ms: f64) {
        let mut g = self.latency_ms.lock();
        let e = g.entry(key.to_string()).or_insert(ttft_ms);
        *e = 0.8 * *e + 0.2 * ttft_ms;
    }

    pub fn latency(&self, key: &str) -> Option<f64> {
        self.latency_ms.lock().get(key).copied()
    }

    pub fn bind(&self, model: &str, session: &SessionKey, target_key: &str) {
        self.affinity
            .bind(model, &session.value, target_key, self.clock.now());
    }

    /// Drop the session's binding only while it still points at
    /// `expected_target` (see [`AffinityTable::unbind_if_target`]).
    pub fn unbind_if_target(
        &self,
        model: &str,
        session: &SessionKey,
        expected_target: &str,
    ) -> bool {
        self.affinity
            .unbind_if_target(model, &session.value, expected_target)
    }

    /// Successful response for a request stamped `sent_at`.
    pub fn observe_success(&self, target_key: &str, sent_at: DateTime<Utc>) -> bool {
        if let Some(id) = account_of_key(target_key) {
            self.health.note_success(id, sent_at);
        }
        self.locks.observe_success(target_key, sent_at)
    }

    /// Clear a hard lock on `target_key` installed at or before `sent_at`,
    /// leaving transient locks and streaks alone. See
    /// [`QuotaLockTable::clear_hard_lock`].
    pub fn clear_hard_lock(&self, target_key: &str, sent_at: DateTime<Utc>) -> bool {
        self.locks.clear_hard_lock(target_key, sent_at)
    }

    /// Lift the learned model exclusions ([`HARNESS_MODEL_EXCLUDED`]) on
    /// `account_id` for every model it now lists in `listed` (model ids its
    /// catalog poll returned or its `session/new` offered), each matched by
    /// its canonical name or by the harness model the route selects for the
    /// account. Only an exclusion installed at or before `listed_at` (when
    /// the listing was asked for) goes: a refusal seen since is newer
    /// evidence. Other locks are never touched. Returns how many it lifted.
    pub fn lift_listed_exclusions<'a>(
        &self,
        cfg: &RouterConfig,
        account_id: &str,
        listed: impl IntoIterator<Item = &'a str>,
        listed_at: DateTime<Utc>,
    ) -> usize {
        let prefix = format!("{}:", account_key(account_id));
        let excluded: Vec<String> = self
            .locks
            .snapshot_prefix(&prefix, self.clock.now())
            .into_iter()
            .filter(|(_, l)| l.reason == HARNESS_MODEL_EXCLUDED)
            .map(|(k, _)| k)
            .collect();
        if excluded.is_empty() {
            return 0;
        }
        let listed: Vec<&str> = listed.into_iter().collect();
        let account = cfg.account(account_id);
        let lists = |id: &str| lists_model(listed.iter().copied(), id);
        let mut lifted = 0;
        for key in excluded {
            let canonical = &key[prefix.len()..];
            let harness = account.and_then(|a| self.harness_model_for(cfg, canonical, a));
            if !(lists(canonical) || harness.as_deref().is_some_and(lists)) {
                continue;
            }
            if self.locks.clear_if(&key, |l| {
                l.reason == HARNESS_MODEL_EXCLUDED && l.rejected_at <= listed_at
            }) {
                tracing::info!(
                    account = %account_id,
                    model = %canonical,
                    "account lists the model again; lifting its exclusion"
                );
                self.evict_lifted(canonical);
                lifted += 1;
            }
        }
        lifted
    }

    /// Lift every learned model exclusion ([`HARNESS_MODEL_EXCLUDED`]) on
    /// `account_id`: its plan changed, so what it refused may serve now (a
    /// re-sign-in clears every model lock through
    /// [`Self::clear_account_model_locks`]). Other locks are never touched.
    /// Returns how many it lifted.
    pub fn lift_exclusions(&self, account_id: &str) -> usize {
        let prefix = format!("{}:", account_key(account_id));
        let mut lifted = 0;
        for (key, lock) in self.locks.snapshot_prefix(&prefix, self.clock.now()) {
            if lock.reason != HARNESS_MODEL_EXCLUDED {
                continue;
            }
            if self
                .locks
                .clear_if(&key, |l| l.reason == HARNESS_MODEL_EXCLUDED)
            {
                self.evict_lifted(&key[prefix.len()..]);
                lifted += 1;
            }
        }
        lifted
    }

    /// Clear every per-model lock on `account_id` (`acct:{id}:*`), whatever
    /// its reason: a fresh sign-in, so every model the old credential
    /// refused gets a fresh look. The account-wide lock is left alone.
    /// Returns how many it cleared.
    pub fn clear_account_model_locks(&self, account_id: &str) -> usize {
        let prefix = format!("{}:", account_key(account_id));
        let cleared = self.locks.clear_prefix(&prefix);
        for key in &cleared {
            self.evict_lifted(&key[prefix.len()..]);
        }
        cleared.len()
    }

    /// Drop `model` from the negative cache once a lock refusing it on an
    /// account is lifted: a wildcard miss cached while the pair was refused
    /// would otherwise keep answering 404 until it ran out, though the
    /// account may serve the name now.
    fn evict_lifted(&self, model: &str) {
        if self.catalog.evict_negative(model) {
            tracing::debug!(model = %model, "lock lifted; dropping the cached unknown model");
        }
    }

    /// Lift the learned model exclusions of every account whose plan tier
    /// differs between `before` and `after` (a poll learned a new plan, or
    /// an operator edited it). An account new in `after`, a blank plan
    /// filled in (a backfill learns, it does not change) or a plan that went
    /// blank lifts nothing. Returns how many it lifted.
    pub fn lift_exclusions_for_plan_changes(
        &self,
        before: &RouterConfig,
        after: &RouterConfig,
    ) -> usize {
        after
            .accounts
            .iter()
            .filter(|a| {
                let now = a.plan_tier.trim();
                !now.is_empty()
                    && before.account(&a.id).is_some_and(|b| {
                        let was = b.plan_tier.trim();
                        !was.is_empty() && was != now
                    })
            })
            .map(|a| {
                let n = self.lift_exclusions(&a.id);
                if n > 0 {
                    tracing::info!(account = %a.id, lifted = n, "plan changed; lifting model exclusions");
                }
                n
            })
            .sum()
    }

    /// Upstream rejection of a request sent now. See
    /// [`ModelPoolRouter::observe_rejection_at`].
    pub fn observe_rejection(
        &self,
        target_key: &str,
        kind: LockKind,
        retry_after: Option<Duration>,
        until: Option<DateTime<Utc>>,
        reason: &str,
    ) {
        self.observe_rejection_at(target_key, kind, retry_after, until, reason, None);
    }

    /// Upstream rejection of a request sent at `sent_at` (now when `None`).
    /// `until` defaults to 30s (transient) or 1h (hard).
    ///
    /// Transient rejections are counted per target, by send time (see
    /// [`QuotaLockTable::record_transient`]): once
    /// [`TRANSIENT_ESCALATION_THRESHOLD`] arrive in a row (no success sent
    /// after them), the lock is stretched to at least
    /// [`TRANSIENT_ESCALATED_LOCK_SECS`] so pinned sessions fail over instead
    /// of waiting on a target that keeps failing. Failures of requests that
    /// were in flight together count once but still extend the lock; such an
    /// uncounted failure never escalates (or re-escalates) the lock.
    pub fn observe_rejection_at(
        &self,
        target_key: &str,
        kind: LockKind,
        retry_after: Option<Duration>,
        until: Option<DateTime<Utc>>,
        reason: &str,
        sent_at: Option<DateTime<Utc>>,
    ) {
        self.observe_rejection_inner(target_key, kind, retry_after, until, reason, sent_at, true);
    }

    /// [`ModelPoolRouter::observe_rejection_at`] for a refusal already
    /// counted against the account's health (the same reply locked it once
    /// already, e.g. from its rate-limit headers): the lock is installed,
    /// the failure is not counted a second time.
    pub fn observe_rejection_uncounted_at(
        &self,
        target_key: &str,
        kind: LockKind,
        retry_after: Option<Duration>,
        until: Option<DateTime<Utc>>,
        reason: &str,
        sent_at: Option<DateTime<Utc>>,
    ) {
        self.observe_rejection_inner(target_key, kind, retry_after, until, reason, sent_at, false);
    }

    #[allow(clippy::too_many_arguments)]
    fn observe_rejection_inner(
        &self,
        target_key: &str,
        kind: LockKind,
        retry_after: Option<Duration>,
        until: Option<DateTime<Utc>>,
        reason: &str,
        sent_at: Option<DateTime<Utc>>,
        count: bool,
    ) {
        let now = self.clock.now();
        // A hard refusal of the whole account on the data plane counts
        // against its health, once per reply. Grant broker locks (`grant:`
        // reasons) are judged from the lease ledger instead, so they are not
        // counted twice.
        if count
            && kind == LockKind::Hard
            && !reason.starts_with("grant:")
            && let Some(id) = account_of_key(target_key)
        {
            self.health.note_failure(id, now);
        }
        let until = until
            .or(retry_after.map(|d| now + d))
            .unwrap_or_else(|| match kind {
                LockKind::Transient => now + Duration::seconds(30),
                LockKind::Hard => now + Duration::hours(1),
            });
        if kind == LockKind::Transient {
            let sent_at = sent_at.unwrap_or(now).min(now);
            let (streak, counted) = self.locks.record_transient(target_key, sent_at, now);
            if counted && streak >= TRANSIENT_ESCALATION_THRESHOLD {
                let until = until.max(now + Duration::seconds(TRANSIENT_ESCALATED_LOCK_SECS));
                let reason = format!("{reason} (transient failure {streak} in a row)");
                self.locks
                    .observe_rejection(target_key, kind, now, until, reason);
                return;
            }
        }
        self.locks
            .observe_rejection(target_key, kind, now, until, reason);
    }

    /// Build the failover plan for `model`.
    pub fn plan(
        &self,
        cfg: &RouterConfig,
        model: &str,
        session: Option<&SessionKey>,
    ) -> Result<RoutePlan, RouteError> {
        self.plan_inner(cfg, model, session, false)
    }

    /// Dry-run planning for observability (`route_test`, `models_list`,
    /// `quotas_summary`): never advances weighted round-robin cursors and never
    /// mutates or unbinds session affinity.
    pub fn plan_readonly(
        &self,
        cfg: &RouterConfig,
        model: &str,
        session: Option<&SessionKey>,
    ) -> Result<RoutePlan, RouteError> {
        self.plan_inner(cfg, model, session, true)
    }

    fn plan_inner(
        &self,
        cfg: &RouterConfig,
        model: &str,
        session: Option<&SessionKey>,
        readonly: bool,
    ) -> Result<RoutePlan, RouteError> {
        let resolved = self
            .resolve_route(cfg, model)
            .ok_or_else(|| RouteError::UnknownModel(model.to_string()))?;
        self.plan_resolved(cfg, resolved, session, readonly)
    }

    /// The `accounts` of `provider` that can serve now, in the order a model
    /// route over them would try them (health, routing priority, quota,
    /// planner hints), for a feature no model route covers. `label` stands in
    /// for the model name. Read-only, as [`ModelPoolRouter::plan_readonly`];
    /// empty when none can serve.
    pub fn plan_accounts(
        &self,
        cfg: &RouterConfig,
        label: &str,
        provider: SubscriptionProvider,
        accounts: Vec<String>,
    ) -> Vec<String> {
        // An empty list would mean every account of the provider.
        if accounts.is_empty() {
            return Vec::new();
        }
        let resolved = ResolvedRoute {
            route: ModelRoute {
                model: label.to_string(),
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
                    strategy: RoutingStrategy::OptimalDefault,
                    target: TierTarget::SubscriptionPool {
                        provider,
                        accounts,
                        harness_model: None,
                    },
                }],
            },
            source: RouteSource::Explicit,
        };
        let Ok(plan) = self.plan_resolved(cfg, resolved, None, true) else {
            return Vec::new();
        };
        plan.tiers
            .into_iter()
            .flat_map(|t| match t.kind {
                PlannedTierKind::Subscription { candidates, .. } => candidates,
                PlannedTierKind::Api { .. } => Vec::new(),
            })
            .map(|c| c.account_id)
            .collect()
    }

    fn plan_resolved(
        &self,
        cfg: &RouterConfig,
        resolved: ResolvedRoute,
        session: Option<&SessionKey>,
        readonly: bool,
    ) -> Result<RoutePlan, RouteError> {
        let ResolvedRoute { route, source } = resolved;
        let route = &route;
        let canonical = route.model.clone();
        let now = self.clock.now();
        let mut tiers = Vec::with_capacity(route.tiers.len() + 1);
        // Transient-locked sticky candidates we may wait on.
        let mut transient: HashMap<String, (Candidate, u64)> = HashMap::new();
        // Why each sticky-able target was excluded.
        let mut excluded: HashMap<String, String> = HashMap::new();
        // When each skipped target can serve again.
        let mut skipped_retry: Vec<(String, RetryAt)> = Vec::new();
        let warm_ttl = Duration::seconds(cfg.affinity.effective_warm_cache_ttl_secs() as i64);
        let cap = cfg.affinity.max_warm_sessions_per_account;
        let smooths = route.tiers.iter().any(|t| match &t.target {
            TierTarget::SubscriptionPool { provider, .. } => {
                is_quota_reset_strategy(t.strategy.resolve(Some(*provider)))
            }
            TierTarget::ApiProviderPool { .. } => false,
        });
        let admission = Admission {
            floor: cfg.affinity.effective_five_hour_headroom_floor_pct(),
            cap,
            // Read-only count: a dry-run plan stays pure.
            warm: if cap > 0 && smooths {
                self.affinity.warm_target_counts(now, warm_ttl)
            } else {
                HashMap::new()
            },
        };

        for (idx, tier) in route.tiers.iter().enumerate() {
            match &tier.target {
                TierTarget::SubscriptionPool {
                    provider, accounts, ..
                } => {
                    let members: Vec<&AccountConfig> = if accounts.is_empty() {
                        cfg.accounts
                            .iter()
                            .filter(|a| a.provider == *provider)
                            .collect()
                    } else {
                        accounts.iter().filter_map(|id| cfg.account(id)).collect()
                    };
                    let strategy = tier.strategy.resolve(Some(*provider));
                    let mut skipped = Vec::new();
                    let mut scored = Vec::new();
                    for (order, acct) in members.into_iter().enumerate() {
                        let key = account_key(&acct.id);
                        if !acct.enabled {
                            skipped_retry.push((key.clone(), RetryAt::Never));
                            skipped.push((key.clone(), DISABLED.to_string()));
                            excluded.insert(key, DISABLED.to_string());
                            continue;
                        }
                        // Resting: no traffic at all, and a session bound to
                        // it fails over (the binding is dropped).
                        let routing_priority = self.priorities.get(&acct.id);
                        if routing_priority.is_rest() {
                            skipped_retry.push((key.clone(), RetryAt::Never));
                            skipped.push((key.clone(), RESTING.to_string()));
                            excluded.insert(key, RESTING.to_string());
                            continue;
                        }
                        // Broken (health enforced): no traffic, and a
                        // session bound to it fails over.
                        if let Some(why) = self.health.excluded(&acct.id) {
                            let r = format!("{BROKEN}:{}", why.as_str());
                            skipped_retry.push((key.clone(), RetryAt::Never));
                            skipped.push((key.clone(), r.clone()));
                            excluded.insert(key, r);
                            continue;
                        }
                        // The account's plan refused this model: skip it for
                        // this model only, whatever its quota or locks say.
                        let model_lock = self
                            .locks
                            .get(&account_model_key(&acct.id, &canonical), now);
                        if let Some(l) = model_lock.as_ref().filter(|l| l.kind == LockKind::Hard) {
                            let r = format!("{MODEL_UNSUPPORTED}:{}", l.reason);
                            skipped_retry.push((key.clone(), RetryAt::Never));
                            skipped.push((key.clone(), r.clone()));
                            excluded.insert(key, r);
                            continue;
                        }
                        // A Workspace plan refuses third-party models even
                        // before its first poll (`with_plan_exclusions`).
                        let quota = crate::quota::with_plan_exclusions(
                            acct,
                            self.quotas.get(&acct.id),
                            now,
                        );
                        let elig = match quota {
                            Some(q) => q.eligibility(&canonical, now),
                            None => Eligibility {
                                eligible: true,
                                reason: None,
                                remaining_pct: 100.0,
                                five_hour_reset: None,
                                seven_day_reset: None,
                                family_reset: None,
                                exhausted_short_window_only: false,
                                short_window_remaining_pct: None,
                                eligible_again_at: None,
                                buckets: Vec::new(),
                            },
                        };
                        if !elig.eligible {
                            let r = elig.reason.clone().unwrap_or_else(|| "INELIGIBLE".into());
                            // A known reset frees it only once its locks
                            // have run out too.
                            let retry = match RetryAt::of_ineligible(&elig) {
                                RetryAt::At(t) => RetryAt::At(
                                    self.locks
                                        .get(&key, now)
                                        .map(|l| l.until)
                                        .into_iter()
                                        .chain(model_lock.as_ref().map(|l| l.until))
                                        .fold(t, DateTime::max),
                                ),
                                other => other,
                            };
                            skipped_retry.push((key.clone(), retry));
                            skipped.push((key.clone(), r.clone()));
                            excluded.insert(key, r);
                            continue;
                        }
                        let hint_weight = self.hints.weight_for(&acct.id, now);
                        let cand = Candidate {
                            account_id: acct.id.clone(),
                            provider: *provider,
                            wait_ms: None,
                            remaining_pct: elig.remaining_pct,
                            hint_weight,
                            reason: String::new(),
                        };
                        // The account-wide lock, then any (transient) lock
                        // on this model for this account, reported under the
                        // account's key.
                        let account_lock = self.locks.get(&key, now);
                        // Free again once every lock on it has run out.
                        let until = account_lock
                            .iter()
                            .chain(&model_lock)
                            .map(|l| l.until)
                            .max();
                        if let Some(lock) = account_lock.or(model_lock) {
                            let r = format!("LOCKED:{:?}:{}", lock.kind, lock.reason);
                            skipped_retry
                                .push((key.clone(), RetryAt::At(until.unwrap_or(lock.until))));
                            if lock.kind == LockKind::Transient {
                                let wait = lock.remaining(now).num_milliseconds().max(0) as u64;
                                transient.insert(key.clone(), (cand, wait));
                            }
                            skipped.push((key.clone(), r.clone()));
                            excluded.insert(key, r);
                            continue;
                        }
                        scored.push(Scored {
                            cand,
                            elig,
                            priority: acct.priority,
                            weight: acct.weight,
                            order,
                            band: routing_priority.band(),
                            health: self.health.rank(&acct.id).min(2),
                        });
                    }
                    let candidates =
                        self.order(&canonical, idx, strategy, scored, readonly, &admission);
                    tiers.push(PlannedTier {
                        tier_index: Some(idx),
                        strategy,
                        kind: PlannedTierKind::Subscription {
                            provider: *provider,
                            candidates,
                        },
                        skipped,
                    });
                }
                TierTarget::ApiProviderPool { providers } => {
                    let strategy = tier.strategy.resolve(None);
                    let mut skipped = Vec::new();
                    let mut ok = Vec::new();
                    for id in providers {
                        let key = api_key(id);
                        match cfg.api_provider(id) {
                            Some(p) if !p.enabled => {
                                skipped_retry.push((key.clone(), RetryAt::Never));
                                skipped.push((key.clone(), DISABLED.into()));
                                excluded.insert(key, DISABLED.into());
                            }
                            Some(p) => {
                                // Provider-wide lock first, then the lock on
                                // this route's upstream model. Both are
                                // reported under the provider's key so
                                // session affinity sees a transient lock
                                // and keeps the binding.
                                let wide = self.locks.get(&key, now);
                                let narrow = self
                                    .locks
                                    .get(&api_model_key(id, p.upstream_model(&canonical)), now);
                                // Free again once both locks have run out.
                                let until = wide.iter().chain(&narrow).map(|l| l.until).max();
                                if let Some(lock) = wide.or(narrow) {
                                    let r = format!("LOCKED:{:?}:{}", lock.kind, lock.reason);
                                    skipped_retry.push((
                                        key.clone(),
                                        RetryAt::At(until.unwrap_or(lock.until)),
                                    ));
                                    skipped.push((key.clone(), r.clone()));
                                    excluded.insert(key, r);
                                } else {
                                    ok.push(id.clone());
                                }
                            }
                            None => {
                                skipped_retry.push((key.clone(), RetryAt::Never));
                                skipped.push((key, UNKNOWN_TARGET.into()));
                            }
                        }
                    }
                    tiers.push(PlannedTier {
                        tier_index: Some(idx),
                        strategy,
                        kind: PlannedTierKind::Api { providers: ok },
                        skipped,
                    });
                }
            }
        }

        let mut affinity = AffinityDecision::None;
        if let Some(sess) = session {
            let ttl = Duration::seconds(cfg.affinity.session_ttl_secs as i64);
            let warm = warm_ttl;
            let bound = if readonly {
                self.affinity
                    .peek_binding(&canonical, &sess.value, now, ttl)
            } else {
                self.affinity.get_binding(&canonical, &sess.value, now, ttl)
            };
            affinity = match bound {
                None => AffinityDecision::NewBinding,
                Some(b) => {
                    let idle = (now - b.last_used).max(Duration::zero());
                    let cold_to = if idle > warm {
                        cold_rotation_target(&b.target, &tiers, &transient, &excluded)
                    } else {
                        None
                    };
                    match cold_to {
                        Some(to) => AffinityDecision::ColdRotation {
                            from: b.target,
                            to,
                            idle_secs: idle.num_seconds().max(0) as u64,
                        },
                        None => {
                            let d = self.apply_affinity(
                                cfg,
                                &canonical,
                                &sess.value,
                                &b.target,
                                &mut tiers,
                                &transient,
                                &excluded,
                                idle <= warm,
                                readonly,
                            );
                            // Slide the warm window on every request that stays.
                            if !readonly
                                && matches!(
                                    d,
                                    AffinityDecision::Hit { .. }
                                        | AffinityDecision::WaitThenUse { .. }
                                )
                            {
                                self.affinity.touch(&canonical, &sess.value, now);
                            }
                            d
                        }
                    }
                }
            };
        }

        if tiers.iter().all(PlannedTier::is_empty) {
            let skipped = tiers.iter().flat_map(|t| t.skipped.clone()).collect();
            let mut floor = RetryFloor::default();
            for (_, at) in &skipped_retry {
                floor.note(*at);
            }
            return Err(RouteError::NoCapacity {
                model: canonical,
                skipped,
                retry_at: floor.earliest(),
                skipped_retry,
            });
        }

        Ok(RoutePlan {
            model: canonical,
            session: session.map(|s| s.value.clone()),
            affinity,
            tiers,
            sent_at: now,
            source,
            skipped_retry,
        })
    }

    /// Apply a binding (within the session TTL) to `tiers`. Then, for a
    /// `warm` session of a Claude Code seat that may leave its account (a
    /// failover, or a later runtime fallback past the sticky lead), prefer
    /// seats of the bound account's Anthropic organization: they share its
    /// prompt cache. A cold session's cache has expired, and a plan refusal
    /// ([`MODEL_UNSUPPORTED`]) is likely organization-wide, so neither is
    /// steered.
    #[allow(clippy::too_many_arguments)]
    fn apply_affinity(
        &self,
        cfg: &RouterConfig,
        model: &str,
        session: &str,
        target: &str,
        tiers: &mut Vec<PlannedTier>,
        transient: &HashMap<String, (Candidate, u64)>,
        excluded: &HashMap<String, String>,
        warm: bool,
        readonly: bool,
    ) -> AffinityDecision {
        let d = self.apply_binding(
            model,
            session,
            target,
            tiers,
            transient,
            excluded,
            cfg.affinity.short_lock_wait_ms,
            readonly,
        );
        if !cfg.affinity.prefer_same_org_failover || !warm {
            return d;
        }
        let Some(from_id) = target.strip_prefix("acct:") else {
            return d;
        };
        // Only Anthropic is known to share prompt caches across an
        // organization's seats; other providers' org refs are observed only.
        let Some(from_provider) = cfg
            .account(from_id)
            .map(|a| a.provider)
            .filter(|p| *p == SubscriptionProvider::ClaudeCode)
        else {
            return d;
        };
        let Some(from_org) = self.orgs.get(from_id) else {
            return d;
        };
        match &d {
            AffinityDecision::Failover { reason, .. } if reason.starts_with(MODEL_UNSUPPORTED) => {}
            AffinityDecision::Failover { .. } => {
                self.promote_same_org_candidates(tiers, from_provider, &from_org);
            }
            // The sticky lead stays first; only the fallbacks behind it move.
            AffinityDecision::Hit { .. } | AffinityDecision::WaitThenUse { .. } => {
                if let Some(rest) = tiers.get_mut(1..) {
                    self.promote_same_org_candidates(rest, from_provider, &from_org);
                }
            }
            AffinityDecision::None
            | AffinityDecision::NewBinding
            | AffinityDecision::ColdRotation { .. } => {}
        }
        d
    }

    /// Inside every subscription tier of `from_provider`, move seats of
    /// `from_org` ahead of other seats of the same routing priority band and
    /// planner hint weight. Bands and hints are never crossed, and the
    /// strategy's order holds among same-org seats and among the others.
    fn promote_same_org_candidates(
        &self,
        tiers: &mut [PlannedTier],
        from_provider: SubscriptionProvider,
        from_org: &str,
    ) {
        for t in tiers.iter_mut() {
            let PlannedTierKind::Subscription {
                provider,
                candidates,
            } = &mut t.kind
            else {
                continue;
            };
            if *provider != from_provider {
                continue;
            }
            let mut keyed: Vec<(Candidate, u8, bool)> = candidates
                .drain(..)
                .map(|c| {
                    // Health rank first, then the routing band, as `order`.
                    let band = self.health.rank(&c.account_id).min(2) * 4
                        + self.priorities.get(&c.account_id).band();
                    let same = self.orgs.get(&c.account_id).as_deref() == Some(from_org);
                    (c, band, same)
                })
                .collect();
            if keyed.iter().any(|(_, _, same)| *same) {
                keyed.sort_by(|(a, a_band, a_same), (b, b_band, b_same)| {
                    a_band
                        .cmp(b_band)
                        .then_with(|| {
                            b.hint_weight
                                .partial_cmp(&a.hint_weight)
                                .unwrap_or(Ordering::Equal)
                        })
                        .then(b_same.cmp(a_same))
                });
                for (c, _, same) in keyed.iter_mut() {
                    if *same {
                        c.reason.push_str("; same org");
                    }
                }
            }
            candidates.extend(keyed.into_iter().map(|(c, _, _)| c));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_binding(
        &self,
        model: &str,
        session: &str,
        target: &str,
        tiers: &mut Vec<PlannedTier>,
        transient: &HashMap<String, (Candidate, u64)>,
        excluded: &HashMap<String, String>,
        short_lock_wait_ms: u64,
        readonly: bool,
    ) -> AffinityDecision {
        // Healthy sticky target: pull it out of its tier and lead with it.
        for t in tiers.iter_mut() {
            match &mut t.kind {
                PlannedTierKind::Subscription {
                    provider,
                    candidates,
                } => {
                    if let Some(pos) = candidates.iter().position(|c| c.key() == target) {
                        let mut c = candidates.remove(pos);
                        c.reason = format!("session affinity ({})", c.reason);
                        let lead = PlannedTier {
                            tier_index: None,
                            strategy: t.strategy,
                            kind: PlannedTierKind::Subscription {
                                provider: *provider,
                                candidates: vec![c],
                            },
                            skipped: Vec::new(),
                        };
                        tiers.insert(0, lead);
                        return AffinityDecision::Hit {
                            target: target.to_string(),
                        };
                    }
                }
                PlannedTierKind::Api { providers } => {
                    if let Some(pos) = providers.iter().position(|p| api_key(p) == target) {
                        let p = providers.remove(pos);
                        let lead = PlannedTier {
                            tier_index: None,
                            strategy: t.strategy,
                            kind: PlannedTierKind::Api { providers: vec![p] },
                            skipped: Vec::new(),
                        };
                        tiers.insert(0, lead);
                        return AffinityDecision::Hit {
                            target: target.to_string(),
                        };
                    }
                }
            }
        }
        // Briefly locked sticky account: wait to preserve the warm prompt cache.
        if let Some((cand, wait)) = transient.get(target)
            && *wait <= short_lock_wait_ms
        {
            let mut c = cand.clone();
            c.wait_ms = Some(*wait);
            c.reason =
                "session affinity: short transient lock, waiting to keep prompt cache".into();
            let provider = c.provider;
            tiers.insert(
                0,
                PlannedTier {
                    tier_index: None,
                    strategy: RoutingStrategy::StrictPriority,
                    kind: PlannedTierKind::Subscription {
                        provider,
                        candidates: vec![c],
                    },
                    skipped: Vec::new(),
                },
            );
            return AffinityDecision::WaitThenUse {
                target: target.to_string(),
                wait_ms: *wait,
            };
        }
        let reason = excluded
            .get(target)
            .cloned()
            .unwrap_or_else(|| "target no longer in route".to_string());
        // A transient lock is not a reason to forget the session: if the
        // failover target serves it, `commit` rebinds; otherwise the session
        // returns once the lock clears. Hard locks, ineligible or disabled
        // accounts and removed targets drop the binding.
        let transient_lock = reason.starts_with(LOCKED_TRANSIENT);
        if !readonly && !transient_lock {
            self.affinity.unbind(model, session);
        }
        AffinityDecision::Failover {
            from: target.to_string(),
            reason,
        }
    }

    /// Order a tier's eligible accounts: by health rank first (healthy,
    /// unverified, suspect; see [`HealthBoard::rank`]), then by routing
    /// priority band (use first, normal, save for last), then by the tier's strategy and
    /// planner hints inside each band. Weighted round robin only runs (and
    /// only advances its cursors) in the first non-empty band, so accounts
    /// held back never perturb it.
    fn order(
        &self,
        model: &str,
        tier_idx: usize,
        strategy: RoutingStrategy,
        v: Vec<Scored>,
        readonly: bool,
        admission: &Admission,
    ) -> Vec<Candidate> {
        // Health first (healthy, then unverified, then suspect), then the
        // routing priority band inside each.
        let mut bands: [Vec<Scored>; 9] = Default::default();
        for s in v {
            bands[usize::from(s.health.min(2)) * 3 + usize::from(s.band.min(2))].push(s);
        }
        let mut out = Vec::new();
        let mut first = true;
        for (idx, items) in bands.into_iter().enumerate() {
            if items.is_empty() {
                continue;
            }
            let band = match idx % 3 {
                0 => "; use first",
                2 => "; save for last",
                _ => "",
            };
            let health = match idx / 3 {
                1 => "; unverified",
                2 => "; suspect",
                _ => "",
            };
            let suffix = format!("{band}{health}");
            let suffix = suffix.as_str();
            out.extend(self.order_band(
                model, tier_idx, strategy, items, readonly, first, suffix, admission,
            ));
            first = false;
        }
        out
    }

    /// [`ModelPoolRouter::order`] inside one priority band. `run_wrr`: pick
    /// the weighted round robin winner (only for the first non-empty band);
    /// otherwise a weighted tier is ordered by weight alone. Quota-reset
    /// strategies then apply [`Admission`] smoothing behind planner hints.
    #[allow(clippy::too_many_arguments)]
    fn order_band(
        &self,
        model: &str,
        tier_idx: usize,
        strategy: RoutingStrategy,
        mut v: Vec<Scored>,
        readonly: bool,
        run_wrr: bool,
        suffix: &str,
        admission: &Admission,
    ) -> Vec<Candidate> {
        fn opt_asc(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> Ordering {
            match (a, b) {
                (Some(x), Some(y)) => x.cmp(&y),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            }
        }
        let rem_desc = |a: &Scored, b: &Scored| {
            b.elig
                .remaining_pct
                .partial_cmp(&a.elig.remaining_pct)
                .unwrap_or(Ordering::Equal)
        };
        let reason = match strategy {
            RoutingStrategy::Soonest7dReset => {
                v.sort_by(|a, b| {
                    opt_asc(a.elig.seven_day_reset, b.elig.seven_day_reset)
                        .then_with(|| rem_desc(a, b))
                        .then(a.order.cmp(&b.order))
                });
                "soonest 7d reset"
            }
            RoutingStrategy::Soonest5hReset => {
                v.sort_by(|a, b| {
                    opt_asc(a.elig.five_hour_reset, b.elig.five_hour_reset)
                        .then_with(|| rem_desc(a, b))
                        .then(a.order.cmp(&b.order))
                });
                "soonest 5h reset"
            }
            RoutingStrategy::FamilySoonestReset => {
                v.sort_by(|a, b| {
                    opt_asc(
                        a.elig.family_reset.or(a.elig.seven_day_reset),
                        b.elig.family_reset.or(b.elig.seven_day_reset),
                    )
                    .then_with(|| rem_desc(a, b))
                    .then(a.order.cmp(&b.order))
                });
                "soonest family reset"
            }
            RoutingStrategy::MostRemaining => {
                v.sort_by(|a, b| rem_desc(a, b).then(a.order.cmp(&b.order)));
                "most remaining"
            }
            RoutingStrategy::LeastActiveSessions => {
                v.sort_by(|a, b| {
                    self.active_sessions(&a.cand.key())
                        .cmp(&self.active_sessions(&b.cand.key()))
                        .then_with(|| rem_desc(a, b))
                        .then(a.order.cmp(&b.order))
                });
                "least active sessions"
            }
            RoutingStrategy::StrictPriority
            | RoutingStrategy::OptimalDefault
            | RoutingStrategy::LowestCost => {
                v.sort_by(|a, b| a.priority.cmp(&b.priority).then(a.order.cmp(&b.order)));
                "priority order"
            }
            RoutingStrategy::LowestLatencyEwma => {
                v.sort_by(|a, b| {
                    let la = self.latency(&a.cand.key()).unwrap_or(0.0);
                    let lb = self.latency(&b.cand.key()).unwrap_or(0.0);
                    la.partial_cmp(&lb)
                        .unwrap_or(Ordering::Equal)
                        .then(a.order.cmp(&b.order))
                });
                "lowest EWMA latency"
            }
            RoutingStrategy::WeightedLb => {
                // The pick is computed over the accounts in member order
                // (its tie-break), before they are sorted by weight.
                let pick = (run_wrr && !v.is_empty()).then(|| {
                    let items = v
                        .iter()
                        .map(|s| (s.cand.key(), s.weight))
                        .collect::<Vec<_>>();
                    if readonly {
                        self.peek_wrr(model, tier_idx, &items)
                    } else {
                        self.smooth_wrr(model, tier_idx, &items)
                    }
                });
                v.sort_by(|a, b| b.weight.cmp(&a.weight).then(a.order.cmp(&b.order)));
                if let Some(pos) = pick.and_then(|p| v.iter().position(|s| s.cand.key() == p)) {
                    let s = v.remove(pos);
                    v.insert(0, s);
                }
                "weighted round robin"
            }
        };
        // Admission smoothing (quota-reset strategies only): `(low 5h
        // headroom, warm session bucket)`, both `(false, 0)` otherwise.
        let smooth = is_quota_reset_strategy(strategy);
        let mut v: Vec<(Scored, bool, usize)> = v
            .into_iter()
            .map(|s| {
                if smooth {
                    let low = admission.low_headroom(&s.elig);
                    let bucket = admission.warm_bucket(&s.cand.key());
                    (s, low, bucket)
                } else {
                    (s, false, 0)
                }
            })
            .collect();
        // Planner hints are soft: they reorder among eligible accounts only,
        // and outrank admission smoothing.
        v.sort_by(|(a, a_low, a_bucket), (b, b_low, b_bucket)| {
            b.cand
                .hint_weight
                .partial_cmp(&a.cand.hint_weight)
                .unwrap_or(Ordering::Equal)
                .then(a_low.cmp(b_low))
                .then(a_bucket.cmp(b_bucket))
        });
        v.into_iter()
            .map(|(s, low, bucket)| {
                let mut c = s.cand;
                let hint = if c.hint_weight > 0.0 {
                    "; planner hint"
                } else {
                    ""
                };
                let low = if low { "; low 5h headroom" } else { "" };
                let busy = if bucket > 0 { "; warm session cap" } else { "" };
                c.reason = format!("{reason}{hint}{low}{busy}{suffix}");
                c
            })
            .collect()
    }

    /// The key `smooth_wrr` would pick next, without advancing the cursor.
    fn peek_wrr(&self, model: &str, tier_idx: usize, items: &[(String, u32)]) -> String {
        let g = self.wrr.lock();
        let state = g.get(&(model.to_string(), tier_idx));
        let mut best: Option<(&String, i64)> = None;
        for (k, w) in items {
            let cur = state.and_then(|s| s.get(k)).copied().unwrap_or(0) + *w as i64;
            if best.is_none_or(|(_, b)| cur > b) {
                best = Some((k, cur));
            }
        }
        best.map(|(k, _)| k.clone()).unwrap_or_default()
    }

    /// Nginx-style smooth weighted round robin. Returns the chosen key.
    fn smooth_wrr(&self, model: &str, tier_idx: usize, items: &[(String, u32)]) -> String {
        let mut g = self.wrr.lock();
        let state = g.entry((model.to_string(), tier_idx)).or_default();
        state.retain(|k, _| items.iter().any(|(ik, _)| ik == k));
        let total: i64 = items.iter().map(|(_, w)| *w as i64).sum();
        let mut best: Option<(&String, i64)> = None;
        for (k, w) in items {
            let cur = state.entry(k.clone()).or_insert(0);
            *cur += *w as i64;
            if best.is_none_or(|(_, b)| *cur > b) {
                best = Some((k, *cur));
            }
        }
        let chosen = best.map(|(k, _)| k.clone()).unwrap_or_default();
        if let Some(c) = state.get_mut(&chosen) {
            *c -= total;
        }
        chosen
    }
}

/// Where a cold session should move, if anywhere: the plan's natural first
/// account, when it differs from the bound one. Only subscription accounts
/// rotate; a bound target that can no longer serve (hard lock, ineligible,
/// removed) is left to the failover path.
fn cold_rotation_target(
    bound: &str,
    tiers: &[PlannedTier],
    transient: &HashMap<String, (Candidate, u64)>,
    excluded: &HashMap<String, String>,
) -> Option<String> {
    if !bound.starts_with("acct:") {
        return None;
    }
    let listed = tiers.iter().any(|t| match &t.kind {
        PlannedTierKind::Subscription { candidates, .. } => {
            candidates.iter().any(|c| c.key() == bound)
        }
        PlannedTierKind::Api { .. } => false,
    });
    let briefly_locked = transient.contains_key(bound)
        && excluded
            .get(bound)
            .is_some_and(|r| r.starts_with(LOCKED_TRANSIENT));
    if !listed && !briefly_locked {
        return None;
    }
    let top = tiers.iter().find_map(|t| match &t.kind {
        PlannedTierKind::Subscription { candidates, .. } => candidates.first().map(Candidate::key),
        PlannedTierKind::Api { providers } => providers.first().map(|p| api_key(p)),
    })?;
    (top != bound && top.starts_with("acct:")).then_some(top)
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_disabled_or_harness_rejected_skips_allow_a_negative_cache() {
        assert!(skip_is_harness_rejection(DISABLED));
        assert!(skip_is_harness_rejection(&format!(
            "{MODEL_UNSUPPORTED}:{HARNESS_MODEL_REJECTED}"
        )));
        assert!(skip_is_harness_rejection(&format!(
            "{MODEL_UNSUPPORTED}:{HARNESS_MODEL_EXCLUDED}"
        )));
        for why in [
            "MODEL_UNSUPPORTED:model not on plan",
            "LOCKED:Transient",
            "LOCKED:Hard",
            "QUOTA_EXHAUSTED",
            HARNESS_MODEL_REJECTED,
            HARNESS_MODEL_EXCLUDED,
        ] {
            assert!(!skip_is_harness_rejection(why), "{why}");
        }
    }

    use super::*;
    use crate::clock::ManualClock;
    use crate::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
    use crate::routing::session::SessionKeySource;
    use crate::routing::{RoutingHint, RoutingHintKind, RoutingPriority};

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn cfg() -> RouterConfig {
        RouterConfig::parse(
            r#"
            [[accounts]]
            id = "a"
            provider = "claude_code"
            [[accounts]]
            id = "b"
            provider = "claude_code"
            [[accounts]]
            id = "c"
            provider = "claude_code"
            weight = 3

            [[api_providers]]
            id = "api"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"

            [[models]]
            model = "claude-opus-5-5"
            aliases = ["opus"]
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code" }
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["api"] }
            "#,
        )
        .unwrap()
    }

    fn router() -> (ModelPoolRouter, ManualClock) {
        let clock = ManualClock::new(t0());
        let r = ModelPoolRouter::new(Arc::new(clock.clone()));
        for (id, used7, reset7_h) in [("a", 50.0, 100), ("b", 20.0, 10), ("c", 90.0, 50)] {
            let mut q = AccountQuota::new(id, SubscriptionProvider::ClaudeCode, t0());
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::new(BucketKind::FiveHour),
                10.0,
                Some(t0() + Duration::hours(3)),
            ));
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::new(BucketKind::SevenDay),
                used7,
                Some(t0() + Duration::hours(reset7_h)),
            ));
            r.quotas().upsert(q);
        }
        (r, clock)
    }

    fn sess(v: &str) -> SessionKey {
        SessionKey {
            value: v.into(),
            source: SessionKeySource::Header,
            field: "x-session-id".into(),
        }
    }

    #[test]
    fn soonest_7d_default_ordering_and_api_fallback() {
        let (r, _) = router();
        let plan = r.plan(&cfg(), "opus", None).unwrap();
        assert_eq!(plan.model, "claude-opus-5-5");
        assert_eq!(plan.chain(), vec!["acct:b", "acct:c", "acct:a", "api:api"]);
    }

    #[test]
    fn plan_accounts_orders_a_pool_without_a_model_route() {
        let (r, _) = router();
        let c = cfg();
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let cc = SubscriptionProvider::ClaudeCode;
        // The order a model route over the same accounts would use.
        assert_eq!(
            r.plan_accounts(&c, "a-feature", cc, ids(&["a", "b", "c"])),
            ids(&["b", "c", "a"])
        );
        // Only the accounts named; none named is none, never the whole pool.
        assert_eq!(
            r.plan_accounts(&c, "a-feature", cc, ids(&["a", "b"])),
            ids(&["b", "a"])
        );
        assert!(r.plan_accounts(&c, "a-feature", cc, Vec::new()).is_empty());
        // A resting or locked account is left out.
        r.priorities().set("b", RoutingPriority::Rest);
        r.observe_rejection("acct:c", LockKind::Hard, None, None, "limit");
        assert_eq!(
            r.plan_accounts(&c, "a-feature", cc, ids(&["a", "b", "c"])),
            ids(&["a"])
        );
    }

    #[test]
    fn five_hour_exhaustion_spills_to_next_account() {
        let (r, _) = router();
        let mut q = r.quotas().get("b").unwrap();
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            100.0,
            Some(t0() + Duration::hours(2)),
        ));
        r.quotas().upsert(q);
        let plan = r.plan(&cfg(), "claude-opus-5-5", None).unwrap();
        assert_eq!(plan.chain()[0], "acct:c");
        assert!(
            plan.tiers[0]
                .skipped
                .iter()
                .any(|(k, why)| k == "acct:b" && why.starts_with("EXHAUSTED"))
        );
    }

    #[test]
    fn sticky_session_hit_leads_plan() {
        let (r, _) = router();
        let c = cfg();
        let s = sess("s1");
        r.bind("claude-opus-5-5", &s, "acct:a");
        let plan = r.plan(&c, "claude-opus-5-5", Some(&s)).unwrap();
        assert_eq!(
            plan.affinity,
            AffinityDecision::Hit {
                target: "acct:a".into()
            }
        );
        assert_eq!(plan.chain(), vec!["acct:a", "acct:b", "acct:c", "api:api"]);
    }

    #[test]
    fn short_transient_lock_waits_but_hard_lock_fails_over() {
        let (r, clock) = router();
        let c = cfg();
        let s = sess("s1");
        r.bind("claude-opus-5-5", &s, "acct:a");
        r.observe_rejection(
            "acct:a",
            LockKind::Transient,
            Some(Duration::seconds(3)),
            None,
            "overloaded",
        );
        let plan = r.plan(&c, "claude-opus-5-5", Some(&s)).unwrap();
        assert_eq!(
            plan.affinity,
            AffinityDecision::WaitThenUse {
                target: "acct:a".into(),
                wait_ms: 3000
            }
        );
        assert_eq!(plan.chain()[0], "acct:a");

        // a long transient lock exceeds the 8s wait budget: fail over
        clock.advance(Duration::seconds(1));
        r.observe_rejection(
            "acct:a",
            LockKind::Transient,
            Some(Duration::seconds(60)),
            None,
            "slow",
        );
        let plan = r.plan(&c, "claude-opus-5-5", Some(&s)).unwrap();
        assert!(matches!(plan.affinity, AffinityDecision::Failover { .. }));

        // hard quota lock: immediate failover, binding dropped
        r.bind("claude-opus-5-5", &s, "acct:b");
        r.observe_rejection("acct:b", LockKind::Hard, None, None, "429 quota");
        let plan = r.plan(&c, "claude-opus-5-5", Some(&s)).unwrap();
        assert!(
            matches!(plan.affinity, AffinityDecision::Failover { ref from, .. } if from == "acct:b")
        );
        assert!(!plan.chain().contains(&"acct:b".to_string()));
        assert!(
            r.affinity()
                .get("claude-opus-5-5", "s1", r.now(), Duration::hours(1))
                .is_none()
        );
    }

    #[test]
    fn monotonic_guard_through_router() {
        let (r, clock) = router();
        let c = cfg();
        let early = r.plan(&c, "claude-opus-5-5", None).unwrap();
        clock.advance(Duration::seconds(5));
        r.observe_rejection("acct:b", LockKind::Hard, None, None, "429");
        assert!(!r.observe_success("acct:b", early.sent_at));
        assert!(
            !r.plan(&c, "claude-opus-5-5", None)
                .unwrap()
                .chain()
                .contains(&"acct:b".to_string())
        );
        clock.advance(Duration::seconds(5));
        let later = r.now();
        assert!(r.observe_success("acct:b", later));
    }

    #[test]
    fn hints_boost_eligible_accounts() {
        let (r, _) = router();
        r.hints().publish(vec![RoutingHint {
            account_id: "a".into(),
            kind: RoutingHintKind::DrainForRestartCredit,
            weight: 1.0,
            expires_at: t0() + Duration::hours(1),
            reason: "drain".into(),
        }]);
        let plan = r.plan(&cfg(), "claude-opus-5-5", None).unwrap();
        assert_eq!(plan.chain()[0], "acct:a");
    }

    #[test]
    fn weighted_lb_and_least_active_and_most_remaining() {
        let (r, _) = router();
        let mut c = cfg();
        c.models[0].tiers[0].strategy = RoutingStrategy::WeightedLb;
        let mut firsts = HashMap::new();
        for _ in 0..50 {
            let p = r.plan(&c, "claude-opus-5-5", None).unwrap();
            *firsts.entry(p.chain()[0].clone()).or_insert(0) += 1;
        }
        assert_eq!(firsts["acct:c"], 30);
        assert_eq!(firsts["acct:a"], 10);

        c.models[0].tiers[0].strategy = RoutingStrategy::LeastActiveSessions;
        let _g1 = r.session_started("acct:a");
        let _g2 = r.session_started("acct:b");
        assert_eq!(
            r.plan(&c, "claude-opus-5-5", None).unwrap().chain()[0],
            "acct:c"
        );
        drop(_g2);
        assert_eq!(r.active_sessions("acct:b"), 0);

        c.models[0].tiers[0].strategy = RoutingStrategy::MostRemaining;
        assert_eq!(
            r.plan(&c, "claude-opus-5-5", None).unwrap().chain()[0],
            "acct:b"
        );
    }

    #[test]
    fn readonly_plan_never_advances_wrr_or_unbinds() {
        let (r, _) = router();
        let mut c = cfg();
        c.models[0].tiers[0].strategy = RoutingStrategy::WeightedLb;
        let first = r
            .plan_readonly(&c, "claude-opus-5-5", None)
            .unwrap()
            .chain()[0]
            .clone();
        for _ in 0..20 {
            assert_eq!(
                r.plan_readonly(&c, "claude-opus-5-5", None)
                    .unwrap()
                    .chain()[0],
                first
            );
        }
        // The live plan picks exactly what the dry run predicted.
        assert_eq!(
            r.plan(&c, "claude-opus-5-5", None).unwrap().chain()[0],
            first
        );

        // A hard-locked sticky target is reported as failover but stays bound.
        let s = sess("ro");
        r.bind("claude-opus-5-5", &s, "acct:b");
        r.observe_rejection("acct:b", LockKind::Hard, None, None, "429 quota");
        let p = r.plan_readonly(&c, "claude-opus-5-5", Some(&s)).unwrap();
        assert!(matches!(p.affinity, AffinityDecision::Failover { .. }));
        assert_eq!(
            r.affinity()
                .get("claude-opus-5-5", "ro", r.now(), Duration::hours(1))
                .as_deref(),
            Some("acct:b")
        );
    }

    #[test]
    fn no_capacity_and_unknown_model() {
        let (r, _) = router();
        assert!(matches!(
            r.plan(&cfg(), "nope", None),
            Err(RouteError::UnknownModel(_))
        ));
        for k in ["acct:a", "acct:b", "acct:c", "api:api"] {
            r.observe_rejection(k, LockKind::Hard, None, None, "x");
        }
        assert!(matches!(
            r.plan(&cfg(), "claude-opus-5-5", None),
            Err(RouteError::NoCapacity { .. })
        ));
    }

    #[test]
    fn retry_floor_ignores_never_and_unknown_removes_the_time() {
        let t = t0();
        let fold = |ats: &[RetryAt]| {
            let mut f = RetryFloor::default();
            for a in ats {
                f.note(*a);
            }
            f.earliest()
        };
        let later = t + Duration::seconds(9);
        assert_eq!(fold(&[]), None);
        assert_eq!(fold(&[RetryAt::Never, RetryAt::Never]), None);
        assert_eq!(fold(&[RetryAt::At(later), RetryAt::Never]), Some(later));
        assert_eq!(
            fold(&[RetryAt::At(later), RetryAt::Never, RetryAt::At(t)]),
            Some(t)
        );
        assert_eq!(fold(&[RetryAt::At(t), RetryAt::Unknown]), None);
        assert_eq!(fold(&[RetryAt::Unknown, RetryAt::At(t)]), None);
        // Merging keeps both rules.
        let mut a = RetryFloor::default();
        a.note(RetryAt::At(later));
        let mut b = RetryFloor::default();
        b.note(RetryAt::At(t));
        a.merge(b);
        assert_eq!(a.earliest(), Some(t));
        let mut u = RetryFloor::default();
        u.note(RetryAt::Unknown);
        a.merge(u);
        assert_eq!(a.earliest(), None);
        // `any`: some target comes back, at a known time or an unknown one.
        let any = |ats: &[RetryAt]| {
            let mut f = RetryFloor::default();
            for a in ats {
                f.note(*a);
            }
            f.any()
        };
        assert!(!any(&[]));
        assert!(!any(&[RetryAt::Never, RetryAt::Never]));
        assert!(any(&[RetryAt::Never, RetryAt::At(t)]));
        assert!(any(&[RetryAt::Never, RetryAt::Unknown]));
        assert!(a.any());
    }

    #[test]
    fn no_capacity_carries_when_the_earliest_skipped_target_frees_up() {
        let (r, clock) = router();
        let c = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "a"
            provider = "claude_code"
            [[accounts]]
            id = "b"
            provider = "claude_code"
            [[accounts]]
            id = "c"
            provider = "claude_code"
            enabled = false

            [[api_providers]]
            id = "api"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"

            [[models]]
            model = "claude-opus-5-5"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code" }
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["api"] }
            "#,
        )
        .unwrap();
        let now = r.now();
        let secs = Duration::seconds;
        // a: account lock 20s, and a 40s pair lock: free once both end.
        r.observe_rejection("acct:a", LockKind::Transient, Some(secs(20)), None, "429");
        r.observe_rejection(
            &account_model_key("a", M),
            LockKind::Transient,
            Some(secs(40)),
            None,
            "429",
        );
        // b: a 12s lock. c: disabled (never, ignored). api: a 30s model lock.
        r.observe_rejection("acct:b", LockKind::Transient, Some(secs(12)), None, "429");
        r.observe_rejection(
            &api_model_key("api", M),
            LockKind::Transient,
            Some(secs(30)),
            None,
            "429",
        );
        let retry_at = |r: &ModelPoolRouter| match r.plan(&c, M, None) {
            Err(RouteError::NoCapacity { retry_at, .. }) => retry_at,
            other => panic!("expected no capacity, got {other:?}"),
        };
        assert_eq!(retry_at(&r), Some(now + secs(12)));
        // The error carries each skip's class too, in skip order, so the
        // proxy can filter it by request shape.
        let Err(RouteError::NoCapacity { skipped_retry, .. }) = r.plan(&c, M, None) else {
            panic!("expected no capacity")
        };
        assert_eq!(
            skipped_retry,
            vec![
                ("acct:a".to_string(), RetryAt::At(now + secs(40))),
                ("acct:b".to_string(), RetryAt::At(now + secs(12))),
                ("acct:c".to_string(), RetryAt::Never),
                ("api:api".to_string(), RetryAt::At(now + secs(30))),
            ]
        );
        // b frees up: it is planned, so the plan carries the other skips.
        clock.advance(secs(13));
        let plan = r.plan(&c, M, None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:b"]);
        assert_eq!(
            plan.skipped_retry,
            vec![
                ("acct:a".to_string(), RetryAt::At(now + secs(40))),
                ("acct:c".to_string(), RetryAt::Never),
                ("api:api".to_string(), RetryAt::At(now + secs(30))),
            ]
        );
        assert_eq!(
            plan.skipped_retry_floor(|k| k != "api:api").earliest(),
            Some(now + secs(40))
        );
        // Never serialized: plan views are unchanged.
        let json = serde_json::to_value(&plan).unwrap();
        assert!(json.get("skipped_retry").is_none(), "{json}");

        // b runs out of its 5h window with no known reset: unknown, so no
        // time at all.
        let mut q = r.quotas().get("b").unwrap();
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            100.0,
            None,
        ));
        r.quotas().upsert(q.clone());
        assert_eq!(retry_at(&r), None);
        // With a known reset 10s out: the earlier of that and the locks.
        let reset = r.now() + secs(10);
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            100.0,
            Some(reset),
        ));
        r.quotas().upsert(q);
        assert_eq!(retry_at(&r), Some(reset));
        // An error without a time serializes as before.
        let Err(e) = r.plan(&c, M, None) else {
            panic!("expected no capacity")
        };
        let json = serde_json::to_value(&e).unwrap();
        assert!(json.to_string().contains("retry_at"), "{json}");
        assert!(!json.to_string().contains("skipped_retry"), "{json}");
        let none = RouteError::NoCapacity {
            model: M.into(),
            skipped: Vec::new(),
            retry_at: None,
            skipped_retry: Vec::new(),
        };
        let json = serde_json::to_value(&none).unwrap();
        assert!(!json.to_string().contains("retry_at"), "{json}");
    }

    #[test]
    fn client_message_names_only_the_requested_model() {
        let e = RouteError::NoCapacity {
            model: "canonical-secret".into(),
            skipped: vec![("acct:a".into(), "DISABLED".into())],
            retry_at: None,
            skipped_retry: Vec::new(),
        };
        let client = e.client_message("public-alias");
        assert_eq!(
            client,
            "no capacity for `public-alias`: every tier is exhausted or ineligible"
        );
        assert!(!client.contains("canonical-secret"), "{client}");
        let dry = e.client_message_until("public-alias", Some("2026-12-20T21:00:16Z"));
        assert_eq!(
            dry,
            "no capacity for `public-alias` until 2026-12-20T21:00:16Z: every tier is \
             exhausted or ineligible"
        );
        assert!(!dry.contains("canonical-secret"), "{dry}");
        // Operator diagnostics keep the resolved route name.
        let operator = e.to_string();
        assert!(operator.contains("canonical-secret"), "{operator}");
        // Asked by its canonical name, the wording is unchanged.
        assert_eq!(e.client_message("canonical-secret"), operator);

        let e = RouteError::UnknownModel("nope".into());
        assert_eq!(e.client_message("ignored"), "unknown model `nope`");
        assert_eq!(e.client_message("ignored"), e.to_string());
    }

    const M: &str = "claude-opus-5-5";

    /// What the proxy does when a request is served: bind to the target.
    fn serve(r: &ModelPoolRouter, c: &RouterConfig, s: &SessionKey) -> RoutePlan {
        let plan = r.plan(c, M, Some(s)).unwrap();
        r.bind(M, s, &plan.chain()[0]);
        plan
    }

    fn hit(target: &str) -> AffinityDecision {
        AffinityDecision::Hit {
            target: target.into(),
        }
    }

    fn bound(r: &ModelPoolRouter, s: &str) -> Option<String> {
        r.affinity().peek(M, s, r.now(), Duration::hours(1))
    }

    fn set_7d_reset(r: &ModelPoolRouter, id: &str, hours: i64) {
        let mut q = r.quotas().get(id).unwrap();
        let mut b = q
            .bucket(&BucketKey::new(BucketKind::SevenDay))
            .unwrap()
            .clone();
        b.resets_at = Some(r.now() + Duration::hours(hours));
        q.upsert_bucket(b);
        r.quotas().upsert(q);
    }

    #[test]
    fn interleaved_warm_sessions_stay_pinned_across_hint_and_ranking_flips() {
        let (r, clock) = router();
        let c = cfg();
        let (s1, s2) = (sess("sess-1"), sess("sess-2"));
        // sess-1 lands on a (planner drains a), sess-2 on b (soonest 7d reset).
        r.hints().publish(vec![RoutingHint {
            account_id: "a".into(),
            kind: RoutingHintKind::DrainForRestartCredit,
            weight: 1.0,
            expires_at: t0() + Duration::hours(2),
            reason: "drain".into(),
        }]);
        assert_eq!(serve(&r, &c, &s1).chain()[0], "acct:a");
        r.hints().publish(Vec::new());
        assert_eq!(serve(&r, &c, &s2).chain()[0], "acct:b");

        for step in 0..6 {
            clock.advance(Duration::minutes(3));
            match step % 3 {
                // optimizer now drains c
                0 => r.hints().publish(vec![RoutingHint {
                    account_id: "c".into(),
                    kind: RoutingHintKind::ReachLimitForExpiringGrant,
                    weight: 2.0,
                    expires_at: r.now() + Duration::hours(1),
                    reason: "grant".into(),
                }]),
                // hints withdrawn, but a now resets soonest
                1 => {
                    r.hints().publish(Vec::new());
                    set_7d_reset(&r, "a", 1);
                }
                // b resets soonest again, a is hinted
                _ => {
                    set_7d_reset(&r, "a", 100);
                    r.hints().publish(vec![RoutingHint {
                        account_id: "a".into(),
                        kind: RoutingHintKind::DrainForRestartCredit,
                        weight: 1.0,
                        expires_at: r.now() + Duration::hours(1),
                        reason: "drain".into(),
                    }]);
                }
            }
            let p1 = serve(&r, &c, &s1);
            let p2 = serve(&r, &c, &s2);
            assert_eq!(p1.affinity, hit("acct:a"), "step {step}");
            assert_eq!(p2.affinity, hit("acct:b"), "step {step}");
            assert_eq!(p1.chain()[0], "acct:a");
            assert_eq!(p2.chain()[0], "acct:b");
        }
    }

    #[test]
    fn cold_session_rotates_to_preferred_account_while_warm_one_stays() {
        let (r, clock) = router();
        let c = cfg();
        let (cold, warm) = (sess("cold"), sess("warm"));
        // Both were placed on a while the planner drained it.
        r.bind(M, &cold, "acct:a");
        r.bind(M, &warm, "acct:a");
        clock.advance(Duration::minutes(9));
        assert_eq!(serve(&r, &c, &warm).affinity, hit("acct:a"));
        clock.advance(Duration::minutes(2));

        let p = r.plan(&c, M, Some(&cold)).unwrap();
        assert_eq!(
            p.affinity,
            AffinityDecision::ColdRotation {
                from: "acct:a".into(),
                to: "acct:b".into(),
                idle_secs: 660,
            }
        );
        // natural order: the preferred account leads, the old one stays a fallback
        assert_eq!(p.chain(), vec!["acct:b", "acct:c", "acct:a", "api:api"]);
        // serving it rebinds the session to the new account
        r.bind(M, &cold, &p.chain()[0]);
        assert_eq!(bound(&r, "cold").as_deref(), Some("acct:b"));

        let p = r.plan(&c, M, Some(&warm)).unwrap();
        assert_eq!(p.affinity, hit("acct:a"));
        assert_eq!(p.chain()[0], "acct:a");

        // A cold session already on the preferred account just stays.
        let top = sess("top");
        r.bind(M, &top, "acct:b");
        clock.advance(Duration::minutes(30));
        assert_eq!(r.plan(&c, M, Some(&top)).unwrap().affinity, hit("acct:b"));

        // Past the session TTL the binding expires.
        clock.advance(Duration::minutes(61));
        assert_eq!(
            r.plan(&c, M, Some(&top)).unwrap().affinity,
            AffinityDecision::NewBinding
        );
    }

    #[test]
    fn cold_session_on_briefly_locked_account_rotates_without_waiting() {
        let (r, clock) = router();
        let c = cfg();
        let s = sess("s");
        r.bind(M, &s, "acct:a");
        clock.advance(Duration::minutes(15));
        r.observe_rejection(
            "acct:a",
            LockKind::Transient,
            Some(Duration::seconds(5)),
            None,
            "529",
        );
        let p = r.plan(&c, M, Some(&s)).unwrap();
        assert!(matches!(
            p.affinity,
            AffinityDecision::ColdRotation { ref from, ref to, .. } if from == "acct:a" && to == "acct:b"
        ));
        assert!(p.tiers.iter().all(|t| match &t.kind {
            PlannedTierKind::Subscription { candidates, .. } =>
                candidates.iter().all(|c| c.wait_ms.is_none()),
            PlannedTierKind::Api { .. } => true,
        }));
    }

    #[test]
    fn sliding_warm_window_survives_long_sessions() {
        let (r, clock) = router();
        let c = cfg();
        let s = sess("long");
        r.bind(M, &s, "acct:a");
        // Activity every 4 minutes for 16 minutes (> warm window of 10m).
        for _ in 0..4 {
            clock.advance(Duration::minutes(4));
            let p = r.plan(&c, M, Some(&s)).unwrap();
            assert_eq!(p.affinity, hit("acct:a"));
        }
        let last = r
            .affinity()
            .peek_binding(M, "long", r.now(), Duration::hours(1))
            .unwrap();
        assert_eq!(last.last_used, r.now());
    }

    #[test]
    fn readonly_plan_never_slides_or_rotates() {
        let (r, clock) = router();
        let c = cfg();
        let s = sess("ro");
        r.bind(M, &s, "acct:a");
        let bound_at = r.now();
        clock.advance(Duration::minutes(5));
        assert_eq!(
            r.plan_readonly(&c, M, Some(&s)).unwrap().affinity,
            hit("acct:a")
        );
        let b = r
            .affinity()
            .peek_binding(M, "ro", r.now(), Duration::hours(1))
            .unwrap();
        assert_eq!(b.last_used, bound_at);
        clock.advance(Duration::minutes(6));
        assert!(matches!(
            r.plan_readonly(&c, M, Some(&s)).unwrap().affinity,
            AffinityDecision::ColdRotation { .. }
        ));
        assert_eq!(bound(&r, "ro").as_deref(), Some("acct:a"));
    }

    #[test]
    fn single_transient_blip_waits_and_keeps_the_binding() {
        let (r, _) = router();
        let c = cfg();
        let s = sess("blip");
        r.bind(M, &s, "acct:a");
        // The proxy's default lock for a transient error without Retry-After.
        r.observe_rejection(
            "acct:a",
            LockKind::Transient,
            Some(Duration::seconds(5)),
            None,
            "529",
        );
        let p = r.plan(&c, M, Some(&s)).unwrap();
        assert_eq!(
            p.affinity,
            AffinityDecision::WaitThenUse {
                target: "acct:a".into(),
                wait_ms: 5000
            }
        );
        assert!(5000 <= c.affinity.short_lock_wait_ms);
        assert_eq!(p.chain()[0], "acct:a");
        assert_eq!(bound(&r, "blip").as_deref(), Some("acct:a"));
    }

    #[test]
    fn repeated_transient_failures_escalate_and_fail_over_cleanly() {
        let (r, clock) = router();
        let c = cfg();
        let s = sess("broken");
        r.bind(M, &s, "acct:a");
        for i in 0..2 {
            r.observe_rejection(
                "acct:a",
                LockKind::Transient,
                Some(Duration::seconds(5)),
                None,
                "503",
            );
            assert!(
                matches!(
                    r.plan(&c, M, Some(&s)).unwrap().affinity,
                    AffinityDecision::WaitThenUse { .. }
                ),
                "failure {i}"
            );
            clock.advance(Duration::seconds(6));
        }
        r.observe_rejection(
            "acct:a",
            LockKind::Transient,
            Some(Duration::seconds(5)),
            None,
            "503",
        );
        let lock = r.locks().get("acct:a", r.now()).unwrap();
        assert!(lock.remaining(r.now()).num_milliseconds() as u64 > c.affinity.short_lock_wait_ms);
        assert!(lock.reason.contains("3 in a row"), "{}", lock.reason);
        let p = r.plan(&c, M, Some(&s)).unwrap();
        assert!(matches!(
            p.affinity,
            AffinityDecision::Failover { ref from, .. } if from == "acct:a"
        ));
        assert!(!p.chain().contains(&"acct:a".to_string()));
        // a transient failover keeps the binding until another account serves it
        assert_eq!(bound(&r, "broken").as_deref(), Some("acct:a"));
        r.bind(M, &s, &p.chain()[0]);
        assert_eq!(r.plan(&c, M, Some(&s)).unwrap().affinity, hit("acct:b"));
    }

    #[test]
    fn success_between_transient_failures_prevents_escalation() {
        let (r, clock) = router();
        let s = sess("flaky");
        r.bind(M, &s, "acct:a");
        for _ in 0..2 {
            r.observe_rejection(
                "acct:a",
                LockKind::Transient,
                Some(Duration::seconds(5)),
                None,
                "529",
            );
            clock.advance(Duration::seconds(6));
        }
        assert!(r.observe_success("acct:a", r.now()));
        r.observe_rejection(
            "acct:a",
            LockKind::Transient,
            Some(Duration::seconds(5)),
            None,
            "529",
        );
        let lock = r.locks().get("acct:a", r.now()).unwrap();
        assert_eq!(lock.remaining(r.now()), Duration::seconds(5));
        assert!(matches!(
            r.plan(&cfg(), M, Some(&s)).unwrap().affinity,
            AffinityDecision::WaitThenUse { .. }
        ));
    }

    #[test]
    fn auth_failure_and_quota_exhaustion_fail_over_and_unbind() {
        let (r, _) = router();
        let c = cfg();
        // 401 after a failed refresh: needs sign-in + hard lock
        let s = sess("auth");
        r.bind(M, &s, "acct:a");
        r.quotas().set_flags("a", Some(true), None);
        r.observe_rejection(
            "acct:a",
            LockKind::Hard,
            Some(Duration::minutes(5)),
            None,
            "401",
        );
        let p = r.plan(&c, M, Some(&s)).unwrap();
        assert!(
            matches!(p.affinity, AffinityDecision::Failover { ref from, .. } if from == "acct:a")
        );
        assert!(bound(&r, "auth").is_none());
        r.bind(M, &s, &p.chain()[0]);
        assert_eq!(bound(&r, "auth").as_deref(), Some("acct:b"));

        // weekly quota exhausted on b
        let mut q = r.quotas().get("b").unwrap();
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            100.0,
            Some(r.now() + Duration::hours(10)),
        ));
        r.quotas().upsert(q);
        let p = r.plan(&c, M, Some(&s)).unwrap();
        assert!(matches!(
            p.affinity,
            AffinityDecision::Failover { ref from, ref reason } if from == "acct:b" && reason.starts_with("EXHAUSTED")
        ));
        assert!(bound(&r, "auth").is_none());
        assert_eq!(p.chain()[0], "acct:c");
    }

    #[test]
    fn cold_rotation_serializes_snake_case() {
        let d = AffinityDecision::ColdRotation {
            from: "acct:a".into(),
            to: "acct:b".into(),
            idle_secs: 700,
        };
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"decision": "cold_rotation", "from": "acct:a", "to": "acct:b", "idle_secs": 700})
        );
        assert_eq!(serde_json::from_value::<AffinityDecision>(v).unwrap(), d);
    }

    #[test]
    fn overlapping_failures_from_one_blip_never_escalate() {
        let (r, clock) = router();
        let c = cfg();
        let s = sess("pinned");
        r.bind(M, &s, "acct:a");
        // three requests sent together all fail in the same blip
        let sent = r.now();
        for _ in 0..3 {
            clock.advance(Duration::milliseconds(200));
            r.observe_rejection_at(
                "acct:a",
                LockKind::Transient,
                Some(Duration::seconds(5)),
                None,
                "529",
                Some(sent),
            );
        }
        assert_eq!(r.locks().transient_streak("acct:a"), 1);
        let lock = r.locks().get("acct:a", r.now()).unwrap();
        assert_eq!(lock.remaining(r.now()), Duration::seconds(5));
        assert!(!lock.reason.contains("in a row"));
        assert!(matches!(
            r.plan(&c, M, Some(&s)).unwrap().affinity,
            AffinityDecision::WaitThenUse { wait_ms: 5000, .. }
        ));
        // retries each sent after the previous failure do escalate on strike 3
        for _ in 0..2 {
            clock.advance(Duration::seconds(6));
            let sent = r.now();
            clock.advance(Duration::milliseconds(300));
            r.observe_rejection_at(
                "acct:a",
                LockKind::Transient,
                Some(Duration::seconds(5)),
                None,
                "529",
                Some(sent),
            );
        }
        assert_eq!(r.locks().transient_streak("acct:a"), 3);
        assert!(matches!(
            r.plan(&c, M, Some(&s)).unwrap().affinity,
            AffinityDecision::Failover { .. }
        ));
    }

    #[test]
    fn a_straggler_never_re_escalates_an_escalated_lock() {
        let (r, clock) = router();
        // three counted strikes, each sent after the previous one failed
        let mut last_sent = r.now();
        for _ in 0..3 {
            last_sent = r.now();
            clock.advance(Duration::milliseconds(300));
            r.observe_rejection_at(
                "acct:a",
                LockKind::Transient,
                Some(Duration::seconds(5)),
                None,
                "529",
                Some(last_sent),
            );
            clock.advance(Duration::seconds(6));
        }
        clock.advance(Duration::seconds(-6));
        let escalated_at = r.now();
        let lock = r.locks().get("acct:a", escalated_at).unwrap();
        assert_eq!(
            lock.until,
            escalated_at + Duration::seconds(TRANSIENT_ESCALATED_LOCK_SECS)
        );
        assert!(lock.reason.contains("3 in a row"), "{}", lock.reason);
        // a straggler sent with the third strike only fails 10s later: it is
        // not counted, so it must not push the lock out to now + 30s
        clock.advance(Duration::seconds(10));
        r.observe_rejection_at(
            "acct:a",
            LockKind::Transient,
            Some(Duration::seconds(5)),
            None,
            "529",
            Some(last_sent),
        );
        assert_eq!(r.locks().transient_streak("acct:a"), 3);
        let lock = r.locks().get("acct:a", r.now()).unwrap();
        assert_eq!(
            lock.until,
            escalated_at + Duration::seconds(TRANSIENT_ESCALATED_LOCK_SECS)
        );
        assert!(lock.until < r.now() + Duration::seconds(TRANSIENT_ESCALATED_LOCK_SECS));
        assert!(lock.reason.contains("3 in a row"), "{}", lock.reason);
        // a genuine fourth strike, sent after the last counted failure, escalates again
        let sent = r.now();
        clock.advance(Duration::milliseconds(300));
        r.observe_rejection_at(
            "acct:a",
            LockKind::Transient,
            Some(Duration::seconds(5)),
            None,
            "529",
            Some(sent),
        );
        assert_eq!(r.locks().transient_streak("acct:a"), 4);
        let lock = r.locks().get("acct:a", r.now()).unwrap();
        assert_eq!(
            lock.until,
            r.now() + Duration::seconds(TRANSIENT_ESCALATED_LOCK_SECS)
        );
    }

    #[test]
    fn clear_hard_lock_keeps_transient_locks() {
        let (r, _) = router();
        r.observe_rejection("acct:h", LockKind::Hard, None, None, "quota");
        r.observe_rejection(
            "acct:t",
            LockKind::Transient,
            Some(Duration::seconds(5)),
            None,
            "529",
        );
        let now = r.now();
        assert!(r.clear_hard_lock("acct:h", now));
        assert!(r.locks().get("acct:h", now).is_none());
        assert!(!r.clear_hard_lock("acct:t", now));
        assert!(r.locks().get("acct:t", now).is_some());
        assert_eq!(r.locks().transient_streak("acct:t"), 1);
    }

    /// One API provider serving several upstream models, one of them through
    /// an alias.
    fn api_models_cfg() -> RouterConfig {
        RouterConfig::parse(
            r#"
            [[api_providers]]
            id = "shared"
            dialect = "openai_chat"
            base_url = "https://example.invalid/v1"
            model_aliases = { "route-a2" = "model-a" }
            [[api_providers]]
            id = "backup"
            dialect = "openai_chat"
            base_url = "https://example.invalid/v1"

            [[models]]
            model = "model-a"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["shared", "backup"] }
            [[models]]
            model = "model-b"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["shared"] }
            [[models]]
            model = "route-a2"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["shared"] }
            "#,
        )
        .unwrap()
    }

    #[test]
    fn api_model_key_is_scoped_by_provider_and_upstream_model() {
        assert_eq!(api_key("shared"), "api:shared");
        assert_eq!(api_model_key("shared", "model-a"), "api:shared:model-a");
    }

    #[test]
    fn api_transient_locks_are_scoped_to_the_upstream_model() {
        let (r, _) = router();
        let c = api_models_cfg();
        r.observe_rejection(
            &api_model_key("shared", "model-a"),
            LockKind::Transient,
            None,
            None,
            "502",
        );
        // model-a skips shared (reported under the provider key) and keeps backup
        let plan = r.plan(&c, "model-a", None).unwrap();
        assert_eq!(plan.chain(), vec!["api:backup"]);
        assert!(
            plan.tiers[0]
                .skipped
                .iter()
                .any(|(k, why)| k == "api:shared" && why.starts_with(LOCKED_TRANSIENT))
        );
        // a route aliased to the same upstream model shares the lock
        assert!(matches!(
            r.plan(&c, "route-a2", None),
            Err(RouteError::NoCapacity { .. })
        ));
        // a sibling model on the same provider is untouched
        assert_eq!(
            r.plan(&c, "model-b", None).unwrap().chain(),
            vec!["api:shared"]
        );
        // a sibling's success never clears the failing model's lock or streak
        r.observe_success(&api_model_key("shared", "model-b"), r.now());
        r.observe_success(&api_key("shared"), r.now() - Duration::seconds(1));
        let key = api_model_key("shared", "model-a");
        assert!(r.locks().get(&key, r.now()).is_some());
        assert_eq!(r.locks().transient_streak(&key), 1);
        // a provider-wide hard lock still blocks every model
        r.observe_rejection(
            &api_key("shared"),
            LockKind::Hard,
            None,
            None,
            "quota exhausted",
        );
        assert!(matches!(
            r.plan(&c, "model-b", None),
            Err(RouteError::NoCapacity { .. })
        ));
    }

    #[test]
    fn a_per_model_transient_lock_keeps_the_session_bound() {
        let (r, _) = router();
        let c = api_models_cfg();
        let s = sess("s-api");
        r.bind("model-a", &s, "api:shared");
        r.observe_rejection(
            &api_model_key("shared", "model-a"),
            LockKind::Transient,
            None,
            None,
            "503",
        );
        let plan = r.plan(&c, "model-a", Some(&s)).unwrap();
        assert!(
            matches!(plan.affinity, AffinityDecision::Failover { ref from, .. } if from == "api:shared")
        );
        assert_eq!(plan.chain(), vec!["api:backup"]);
        assert_eq!(
            r.affinity()
                .get("model-a", "s-api", r.now(), Duration::hours(1))
                .as_deref(),
            Some("api:shared")
        );
    }

    fn two_model_cfg() -> RouterConfig {
        RouterConfig::parse(
            r#"
            [[accounts]]
            id = "a"
            provider = "claude_code"
            [[accounts]]
            id = "b"
            provider = "claude_code"

            [[models]]
            model = "claude-opus-5-5"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code" }

            [[models]]
            model = "claude-sonnet-5-5"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code" }
            "#,
        )
        .unwrap()
    }

    #[test]
    fn an_account_or_plan_refusal_is_a_day_long_exclusion_anything_else_five_minutes() {
        use HarnessRejection::{Excluded, Rejected};
        for (text, want) in [
            // Antigravity, word for word (and as the router records it).
            (
                "Model 'gemini-3.8-flash-high' is not available for the current authentication method.",
                Excluded,
            ),
            (
                "-32603: Model 'gemini-3.8-flash-high' is not available for the current auth",
                Excluded,
            ),
            // Every account-scoped wording, any case.
            ("This model is not available for your plan", Excluded),
            ("Model x is NOT SUPPORTED FOR THIS ACCOUNT", Excluded),
            ("user does not have access to model x", Excluded),
            ("model x is not enabled for this organization", Excluded),
            // A harness version, a rollout or a client-typed name, never the
            // account: the short lock, even where the probe reads the model
            // as disabled.
            ("model `gemini-3.8-flash-high` not found", Rejected),
            ("model gemini-3.8-flash-high does not exist", Rejected),
            ("not_found_error: gemini-3.8-flash-high", Rejected),
            ("model not found", Rejected),
            ("model_not_found", Rejected),
            ("unknown model: x", Rejected),
            ("unsupported model x", Rejected),
            ("model is not available", Rejected),
            ("model disabled", Rejected),
            ("model is disabled", Rejected),
            ("model x has been disabled", Rejected),
            ("invalid model: gemini-3.8-flash-high", Rejected),
            ("set_model refused", Rejected),
            ("Method not found", Rejected),
            ("", Rejected),
        ] {
            assert_eq!(HarnessRejection::classify(text), want, "{text}");
        }
        for w in ACCOUNT_REFUSAL_WORDINGS {
            assert_eq!(HarnessRejection::classify(w), Excluded, "{w}");
            assert_eq!(
                HarnessRejection::classify(w).lock().0,
                Duration::seconds(86_400),
                "{w}"
            );
        }
        assert_eq!(
            HarnessRejection::classify("model `x` not found").lock().0,
            Duration::seconds(300)
        );
        assert_eq!(
            Excluded.lock(),
            (
                Duration::seconds(HARNESS_MODEL_EXCLUDED_SECS),
                HARNESS_MODEL_EXCLUDED
            )
        );
        assert_eq!(HARNESS_MODEL_EXCLUDED_SECS, 86_400);
        assert_eq!(
            Rejected.lock(),
            (
                Duration::seconds(HARNESS_MODEL_REJECT_LOCK_SECS),
                HARNESS_MODEL_REJECTED
            )
        );
        // Round trip through the lock reason; other reasons are not one.
        for r in [Excluded, Rejected] {
            assert_eq!(HarnessRejection::of_reason(r.reason()), Some(r));
            assert!(is_harness_rejection_reason(r.reason()));
        }
        assert_eq!(HarnessRejection::of_reason("model not on plan"), None);
        // Several refusals are an exclusion only when every one is.
        assert_eq!(Excluded.and(Excluded), Excluded);
        assert_eq!(Excluded.and(Rejected), Rejected);
        assert_eq!(Rejected.and(Excluded), Rejected);
        // A plan's skips: every refused target, disabled ones aside.
        let skip = |why: String| ("acct:a".to_string(), why);
        let ex = skip(format!("{MODEL_UNSUPPORTED}:{HARNESS_MODEL_EXCLUDED}"));
        let rj = skip(format!("{MODEL_UNSUPPORTED}:{HARNESS_MODEL_REJECTED}"));
        let off = skip(DISABLED.to_string());
        let of = |s: &[&(String, String)]| HarnessRejection::of_skips(s.iter().copied());
        assert_eq!(of(&[&ex, &off, &ex]), Some(Excluded));
        assert_eq!(of(&[&ex, &rj]), Some(Rejected));
        // Nothing refused, or a target that may serve later: none.
        assert_eq!(of(&[]), None);
        assert_eq!(of(&[&off]), None);
        let plan = skip(format!("{MODEL_UNSUPPORTED}:model not on plan"));
        let locked = skip("LOCKED".to_string());
        assert_eq!(of(&[&ex, &plan]), None);
        assert_eq!(of(&[&ex, &locked]), None);
    }

    /// An excluded (account, model) pair is skipped by the plan for that
    /// model only, as a refusal (never a lock or a capacity skip); with
    /// every member excluded the model has no capacity at all.
    #[test]
    fn excluded_pairs_skip_only_that_model_and_leave_no_capacity_when_all_are() {
        let (r, _) = router();
        let c = two_model_cfg();
        let (for_, reason) = HarnessRejection::Excluded.lock();
        r.observe_rejection(
            &account_model_key("a", "claude-opus-5-5"),
            LockKind::Hard,
            Some(for_),
            None,
            reason,
        );
        let plan = r.plan_readonly(&c, "claude-opus-5-5", None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:b"]);
        let excluded = format!("{MODEL_UNSUPPORTED}:{HARNESS_MODEL_EXCLUDED}");
        assert!(
            plan.tiers[0]
                .skipped
                .iter()
                .any(|(k, why)| k == "acct:a" && *why == excluded)
        );
        assert_eq!(
            r.plan_readonly(&c, "claude-sonnet-5-5", None)
                .unwrap()
                .chain(),
            vec!["acct:b", "acct:a"]
        );
        // The account itself carries no lock.
        assert!(r.locks().get("acct:a", t0()).is_none());
        r.observe_rejection(
            &account_model_key("b", "claude-opus-5-5"),
            LockKind::Hard,
            Some(for_),
            None,
            reason,
        );
        let Err(RouteError::NoCapacity { skipped, .. }) =
            r.plan_readonly(&c, "claude-opus-5-5", None)
        else {
            panic!("every member excluded still plans");
        };
        assert!(
            skipped
                .iter()
                .all(|(_, why)| skip_is_harness_rejection(why))
        );
        // Still there a day less a second later, gone after the day.
        let late = t0() + Duration::seconds(HARNESS_MODEL_EXCLUDED_SECS - 1);
        assert!(
            r.locks()
                .get(&account_model_key("a", "claude-opus-5-5"), late)
                .is_some()
        );
        let after = t0() + Duration::seconds(HARNESS_MODEL_EXCLUDED_SECS);
        assert!(
            r.locks()
                .get(&account_model_key("a", "claude-opus-5-5"), after)
                .is_none()
        );
    }

    #[test]
    fn a_listing_lifts_only_older_exclusions_of_the_models_it_lists() {
        let (r, clock) = router();
        let c = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "a"
            provider = "antigravity"
            [[accounts]]
            id = "b"
            provider = "antigravity"

            [[models]]
            model = "flash-alias"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity", harness_model = "gemini-3.8-flash-high" }

            [[models]]
            model = "gemini-pro-x"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity" }
            "#,
        )
        .unwrap();
        let (for_, excluded) = HarnessRejection::Excluded.lock();
        let lock = |key: &str, reason: &str| {
            r.observe_rejection(key, LockKind::Hard, Some(for_), None, reason)
        };
        lock(&account_model_key("a", "flash-alias"), excluded);
        lock(&account_model_key("a", "gemini-pro-x"), excluded);
        lock(&account_model_key("a", "other"), excluded);
        lock(&account_model_key("a", "plan-refused"), "model not on plan");
        lock(&account_model_key("a", "short"), HARNESS_MODEL_REJECTED);
        lock(&account_model_key("b", "flash-alias"), excluded);
        let listed_at = r.now();
        for name in ["flash-alias", "gemini-pro-x", "other", "short"] {
            r.catalog().record_negative(name, r.now(), 600);
        }
        clock.advance(Duration::seconds(5));
        // Refused again after the listing was asked for: newer evidence.
        lock(&account_model_key("a", "late"), excluded);
        let held = |key: &str| r.locks().get(key, r.now()).is_some();

        let n = r.lift_listed_exclusions(
            &c,
            "a",
            [
                // Matched through the harness model the route selects...
                "gemini-3.8-flash-high",
                // ...or by the canonical name (any case).
                "GEMINI-PRO-X",
                "plan-refused",
                "short",
                "late",
            ],
            listed_at,
        );
        assert_eq!(n, 2);
        assert!(!held(&account_model_key("a", "flash-alias")));
        assert!(!held(&account_model_key("a", "gemini-pro-x")));
        // Not listed, not an exclusion, or newer than the listing: kept.
        assert!(held(&account_model_key("a", "other")));
        assert!(held(&account_model_key("a", "plan-refused")));
        assert!(held(&account_model_key("a", "short")));
        assert!(held(&account_model_key("a", "late")));
        // Another account's exclusion of the same model is its own.
        assert!(held(&account_model_key("b", "flash-alias")));
        // A lifted name leaves the negative cache; a kept one stays in it.
        let negative = |m: &str| r.catalog().is_negative(m, r.now());
        assert!(!negative("flash-alias"));
        assert!(!negative("gemini-pro-x"));
        assert!(negative("other"));
        assert!(negative("short"));
        // Nothing excluded: nothing to do.
        assert_eq!(r.lift_listed_exclusions(&c, "a", ["nope"], r.now()), 0);
    }

    /// A listing lifts an exclusion the way the probe and the unlisted-model
    /// warning read a listing ([`lists_model`]): an effort suffix on either
    /// side (`-<effort>` or `/<effort>`) still matches the bare id.
    #[test]
    fn a_listing_lifts_an_exclusion_of_an_effort_suffixed_harness_model() {
        let (r, _) = router();
        let c = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "ag"
            provider = "antigravity"
            [[accounts]]
            id = "cx"
            provider = "codex"

            [[models]]
            model = "neon-low"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity", harness_model = "gemini-4-neon-low" }

            [[models]]
            model = "codex-high"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "codex", harness_model = "gpt-9-codex/high" }
            "#,
        )
        .unwrap();
        let (for_, excluded) = HarnessRejection::Excluded.lock();
        for key in [
            account_model_key("ag", "neon-low"),
            account_model_key("cx", "codex-high"),
        ] {
            r.observe_rejection(&key, LockKind::Hard, Some(for_), None, excluded);
        }
        let listed_at = r.now();
        let held = |key: &str| r.locks().get(key, r.now()).is_some();
        // agy lists the bare id; the route selects its `-low` effort.
        assert_eq!(
            r.lift_listed_exclusions(&c, "ag", ["gemini-4-neon"], listed_at),
            1
        );
        assert!(!held(&account_model_key("ag", "neon-low")));
        // A Codex listing folds efforts apart; the route asks `/high`.
        assert_eq!(
            r.lift_listed_exclusions(&c, "cx", ["gpt-9-codex"], listed_at),
            1
        );
        assert!(!held(&account_model_key("cx", "codex-high")));
    }

    #[test]
    fn lifting_an_accounts_exclusions_leaves_every_other_lock() {
        let (r, _) = router();
        let (for_, excluded) = HarnessRejection::Excluded.lock();
        let lock = |key: &str, reason: &str| {
            r.observe_rejection(key, LockKind::Hard, Some(for_), None, reason)
        };
        lock(&account_model_key("a", "m1"), excluded);
        lock(&account_model_key("a", "m2"), excluded);
        lock(&account_model_key("a", "m3"), HARNESS_MODEL_REJECTED);
        lock(&account_model_key("ab", "m1"), excluded);
        lock("acct:a", "weekly spent");
        for name in ["m1", "m2", "m3"] {
            r.catalog().record_negative(name, r.now(), 600);
        }
        assert_eq!(r.lift_exclusions("a"), 2);
        let held = |key: &str| r.locks().get(key, r.now()).is_some();
        assert!(!held(&account_model_key("a", "m1")));
        assert!(!held(&account_model_key("a", "m2")));
        assert!(held(&account_model_key("a", "m3")));
        assert!(held(&account_model_key("ab", "m1")));
        assert!(held("acct:a"));
        // The lifted names leave the negative cache; the kept lock's stays.
        let negative = |m: &str| r.catalog().is_negative(m, r.now());
        assert!(!negative("m1"));
        assert!(!negative("m2"));
        assert!(negative("m3"));
        assert_eq!(r.lift_exclusions("a"), 0);
    }

    #[test]
    fn clearing_an_accounts_model_locks_evicts_their_names_only() {
        let (r, _) = router();
        let (for_, excluded) = HarnessRejection::Excluded.lock();
        let lock = |key: &str, reason: &str| {
            r.observe_rejection(key, LockKind::Hard, Some(for_), None, reason)
        };
        lock(&account_model_key("a", "m1"), excluded);
        lock(&account_model_key("a", "m2"), HARNESS_MODEL_REJECTED);
        lock(&account_model_key("ab", "m3"), excluded);
        lock("acct:a", "weekly spent");
        for name in ["m1", "m2", "m3", "m4"] {
            r.catalog().record_negative(name, r.now(), 600);
        }
        assert_eq!(r.clear_account_model_locks("a"), 2);
        let held = |key: &str| r.locks().get(key, r.now()).is_some();
        assert!(!held(&account_model_key("a", "m1")));
        assert!(!held(&account_model_key("a", "m2")));
        assert!(held(&account_model_key("ab", "m3")));
        assert!(held("acct:a"));
        let negative = |m: &str| r.catalog().is_negative(m, r.now());
        assert!(!negative("m1"));
        assert!(!negative("m2"));
        // Another account's lock, or no lock at all: cached as before.
        assert!(negative("m3"));
        assert!(negative("m4"));
        assert_eq!(r.clear_account_model_locks("a"), 0);
    }

    #[test]
    fn only_a_real_plan_change_lifts_exclusions() {
        let (r, _) = router();
        let cfg = |a: &str, b: &str, c: &str| {
            RouterConfig::parse(&format!(
                r#"
                [[accounts]]
                id = "a"
                provider = "antigravity"
                plan_tier = "{a}"
                [[accounts]]
                id = "b"
                provider = "antigravity"
                plan_tier = "{b}"
                [[accounts]]
                id = "c"
                provider = "antigravity"
                plan_tier = "{c}"
                "#
            ))
            .unwrap()
        };
        let (for_, excluded) = HarnessRejection::Excluded.lock();
        for id in ["a", "b", "c"] {
            r.observe_rejection(
                &account_model_key(id, "m"),
                LockKind::Hard,
                Some(for_),
                None,
                excluded,
            );
        }
        // `a` changes plan, `b` has a blank plan filled in, `c` goes blank.
        let before = cfg("g1-pro-tier", "", "g1-pro-tier");
        let after = cfg("g1-ultra-tier", "g1-pro-tier", "");
        assert_eq!(r.lift_exclusions_for_plan_changes(&before, &after), 1);
        let held = |id: &str| {
            r.locks()
                .get(&account_model_key(id, "m"), r.now())
                .is_some()
        };
        assert!(!held("a"));
        assert!(held("b"));
        assert!(held("c"));
        // The same config again: nothing.
        assert_eq!(r.lift_exclusions_for_plan_changes(&after, &after), 0);
    }

    #[test]
    fn account_model_key_format() {
        assert_eq!(account_model_key("a", "gpt-x"), "acct:a:gpt-x");
        assert_ne!(account_model_key("a", "gpt-x"), account_key("a"));
    }

    #[test]
    fn account_model_lock_skips_only_that_pair() {
        let (r, _) = router();
        let c = two_model_cfg();
        r.observe_rejection(
            &account_model_key("a", "claude-opus-5-5"),
            LockKind::Hard,
            Some(Duration::hours(1)),
            None,
            "model not on plan",
        );
        // This model skips account `a`, reported under the account's key.
        let plan = r.plan(&c, "claude-opus-5-5", None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:b"]);
        assert!(
            plan.tiers[0]
                .skipped
                .iter()
                .any(|(k, why)| k == "acct:a" && why == "MODEL_UNSUPPORTED:model not on plan")
        );
        // Another model on the same account is untouched.
        let plan = r.plan(&c, "claude-sonnet-5-5", None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:b", "acct:a"]);
        // The account as a whole carries no lock.
        assert!(r.locks().get("acct:a", t0()).is_none());
    }

    #[test]
    fn hard_account_model_lock_fails_over_without_waiting() {
        let (r, _) = router();
        let c = two_model_cfg();
        let s = sess("s1");
        r.bind("claude-opus-5-5", &s, "acct:a");
        // A short transient lock on the account alone would be waited on...
        r.observe_rejection(
            "acct:a",
            LockKind::Transient,
            Some(Duration::seconds(2)),
            None,
            "overloaded",
        );
        // ...but a hard lock on (account, model) wins: immediate failover.
        r.observe_rejection(
            &account_model_key("a", "claude-opus-5-5"),
            LockKind::Hard,
            Some(Duration::hours(1)),
            None,
            "model not on plan",
        );
        let plan = r.plan(&c, "claude-opus-5-5", Some(&s)).unwrap();
        assert!(
            matches!(plan.affinity, AffinityDecision::Failover { .. }),
            "{:?}",
            plan.affinity
        );
        assert_eq!(plan.chain(), vec!["acct:b"]);
        for t in &plan.tiers {
            if let PlannedTierKind::Subscription { candidates, .. } = &t.kind {
                assert!(candidates.iter().all(|c| c.wait_ms.is_none()));
            }
        }
    }

    #[test]
    fn model_unsupported_wins_over_quota_and_account_locks() {
        let (r, _) = router();
        let c = two_model_cfg();
        // `a` is out of quota and transiently locked, `b` hard-locked: a pair
        // lock still names the real reason for this model.
        let mut q = r.quotas().get("a").unwrap();
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            100.0,
            Some(t0() + Duration::hours(2)),
        ));
        r.quotas().upsert(q);
        r.observe_rejection("acct:a", LockKind::Transient, None, None, "blip");
        r.observe_rejection("acct:b", LockKind::Hard, None, None, "429 quota");
        for id in ["a", "b"] {
            r.observe_rejection(
                &account_model_key(id, "claude-opus-5-5"),
                LockKind::Hard,
                None,
                None,
                "not on plan",
            );
        }
        let Err(RouteError::NoCapacity { skipped, .. }) = r.plan(&c, "claude-opus-5-5", None)
        else {
            panic!("expected no capacity");
        };
        assert_eq!(
            skipped,
            vec![
                (
                    "acct:a".to_string(),
                    "MODEL_UNSUPPORTED:not on plan".to_string()
                ),
                (
                    "acct:b".to_string(),
                    "MODEL_UNSUPPORTED:not on plan".to_string()
                ),
            ]
        );
        // The other model still reports the real capacity reasons.
        let Err(RouteError::NoCapacity { skipped, .. }) = r.plan(&c, "claude-sonnet-5-5", None)
        else {
            panic!("expected no capacity");
        };
        assert!(
            skipped
                .iter()
                .all(|(_, why)| !why.starts_with(MODEL_UNSUPPORTED))
        );
    }

    #[test]
    fn older_in_flight_success_keeps_a_newer_account_model_lock() {
        let (r, clock) = router();
        let c = two_model_cfg();
        let key = account_model_key("a", "claude-opus-5-5");
        // A request sent now is still in flight when a later one is refused.
        let sent_early = r.now();
        clock.advance(Duration::seconds(5));
        r.observe_rejection(&key, LockKind::Hard, None, None, "not on plan");
        clock.advance(Duration::seconds(1));
        // The early request's success must not lift the newer refusal.
        assert!(!r.observe_success(&key, sent_early));
        let plan = r.plan(&c, "claude-opus-5-5", None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:b"]);
    }

    #[test]
    fn account_model_lock_clears_on_success() {
        let (r, clock) = router();
        let c = two_model_cfg();
        let key = account_model_key("a", "claude-opus-5-5");
        r.observe_rejection(&key, LockKind::Hard, None, None, "model not on plan");
        clock.advance(Duration::seconds(1));
        assert!(r.observe_success(&key, r.now()));
        let plan = r.plan(&c, "claude-opus-5-5", None).unwrap();
        assert!(plan.chain().contains(&"acct:a".to_string()));
    }

    #[test]
    fn plans_carry_their_route_source_through_catalog_precedence() {
        use crate::catalog::{DiscoveredModel, DiscoveredSourceKind};
        let (r, _) = router();
        let c = cfg();
        let plan = r.plan(&c, "opus", None).unwrap();
        assert_eq!(plan.source, RouteSource::Explicit);

        // An unconfigured Claude model routes day 0 through the built-in rule.
        let plan = r.plan_readonly(&c, "claude-fable-9", None).unwrap();
        assert_eq!(plan.model, "claude-fable-9");
        assert!(plan.source.is_wildcard());
        assert_eq!(plan.chain(), vec!["acct:b", "acct:c", "acct:a"]);
        let acct = c.account("a").unwrap();
        assert_eq!(
            r.harness_model_for(&c, "claude-fable-9", acct).as_deref(),
            Some("claude-fable-9")
        );
        assert!(r.harness_model_for(&c, "opus", acct).is_none());
        // No Codex account: `gpt-*` stays unknown.
        assert!(matches!(
            r.plan(&c, "gpt-7", None),
            Err(RouteError::UnknownModel(_))
        ));

        // The negative cache fails a wildcard fast.
        r.catalog().record_negative("claude-fable-9", r.now(), 60);
        assert!(matches!(
            r.plan(&c, "claude-fable-9", None),
            Err(RouteError::UnknownModel(_))
        ));

        // Discovery evicts it and wins over the wildcard.
        r.catalog().upsert_models([DiscoveredModel {
            source_kind: DiscoveredSourceKind::Subscription,
            source_id: "a".into(),
            origin: Default::default(),
            model_id: "claude-fable-9".into(),
            display_name: None,
            image_generation: false,
            efforts: Vec::new(),
            default_effort: None,
            speeds: Vec::new(),
            default_speed: None,
            context_window: None,
            first_seen_at: r.now(),
            last_seen_at: r.now(),
        }]);
        let plan = r.plan(&c, "claude-fable-9", None).unwrap();
        assert!(matches!(plan.source, RouteSource::Discovered { .. }));
        let names: Vec<_> = r
            .effective_models(&c)
            .into_iter()
            .map(|m| m.route.model)
            .collect();
        assert_eq!(names, vec!["claude-opus-5-5", "claude-fable-9"]);
        assert!(r.resolve_listed_route(&c, "claude-other").is_none());
    }

    fn tier0_reason(plan: &RoutePlan, key: &str) -> String {
        plan.tiers
            .iter()
            .find_map(|t| match &t.kind {
                PlannedTierKind::Subscription { candidates, .. } => candidates
                    .iter()
                    .find(|c| c.key() == key)
                    .map(|c| c.reason.clone()),
                PlannedTierKind::Api { .. } => None,
            })
            .unwrap_or_default()
    }

    #[test]
    fn routing_priority_bands_order_before_the_strategy() {
        let (r, _) = router();
        let c = cfg();
        // Soonest 7d reset alone: b, c, a.
        assert_eq!(
            r.plan(&c, "claude-opus-5-5", None).unwrap().chain(),
            vec!["acct:b", "acct:c", "acct:a", "api:api"]
        );
        r.priorities().set("a", RoutingPriority::UseFirst);
        r.priorities().set("b", RoutingPriority::SaveForLast);
        let plan = r.plan(&c, "claude-opus-5-5", None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:a", "acct:c", "acct:b", "api:api"]);
        assert_eq!(tier0_reason(&plan, "acct:a"), "soonest 7d reset; use first");
        assert_eq!(tier0_reason(&plan, "acct:c"), "soonest 7d reset");
        assert_eq!(
            tier0_reason(&plan, "acct:b"),
            "soonest 7d reset; save for last"
        );
        // The strategy still orders accounts inside one band.
        r.priorities().set("c", RoutingPriority::UseFirst);
        assert_eq!(
            r.plan(&c, "claude-opus-5-5", None).unwrap().chain(),
            vec!["acct:c", "acct:a", "acct:b", "api:api"]
        );
        // Back to normal: the original order.
        for id in ["a", "b", "c"] {
            r.priorities().set(id, RoutingPriority::Normal);
        }
        assert_eq!(
            r.plan(&c, "claude-opus-5-5", None).unwrap().chain(),
            vec!["acct:b", "acct:c", "acct:a", "api:api"]
        );
    }

    #[test]
    fn planner_hints_reorder_only_inside_a_band() {
        let (r, _) = router();
        r.priorities().set("a", RoutingPriority::SaveForLast);
        r.hints().publish(vec![RoutingHint {
            account_id: "a".into(),
            kind: RoutingHintKind::DrainForRestartCredit,
            weight: 1.0,
            expires_at: t0() + Duration::hours(1),
            reason: "drain".into(),
        }]);
        let plan = r.plan(&cfg(), "claude-opus-5-5", None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:b", "acct:c", "acct:a", "api:api"]);
        assert_eq!(
            tier0_reason(&plan, "acct:a"),
            "soonest 7d reset; planner hint; save for last"
        );
        // Inside the same band the hint wins.
        r.priorities().set("a", RoutingPriority::Normal);
        assert_eq!(
            r.plan(&cfg(), "claude-opus-5-5", None).unwrap().chain()[0],
            "acct:a"
        );
    }

    #[test]
    fn health_ranks_before_bands_and_broken_accounts_are_skipped() {
        use crate::account_health::{HealthReason, HealthState};
        let (r, _) = router();
        let c = cfg();
        // Soonest 7d reset alone: b, c, a.
        r.health()
            .set("b", HealthState::Suspect, Some(HealthReason::ProbeFailed));
        r.health().set("c", HealthState::Unverified, None);
        r.priorities().set("a", RoutingPriority::SaveForLast);
        let plan = r.plan(&c, "claude-opus-5-5", None).unwrap();
        // Healthy (even save-for-last) first, then unverified, then suspect.
        assert_eq!(plan.chain(), vec!["acct:a", "acct:c", "acct:b", "api:api"]);
        assert_eq!(
            tier0_reason(&plan, "acct:a"),
            "soonest 7d reset; save for last"
        );
        assert_eq!(
            tier0_reason(&plan, "acct:c"),
            "soonest 7d reset; unverified"
        );
        assert_eq!(tier0_reason(&plan, "acct:b"), "soonest 7d reset; suspect");

        // Broken: skipped, and a session bound to it fails over.
        let s = sess("s1");
        r.bind("claude-opus-5-5", &s, "acct:c");
        r.health()
            .set("c", HealthState::Broken, Some(HealthReason::NeverServed));
        let plan = r.plan(&c, "claude-opus-5-5", Some(&s)).unwrap();
        assert_eq!(plan.chain(), vec!["acct:a", "acct:b", "api:api"]);
        assert!(
            plan.tiers[0]
                .skipped
                .iter()
                .any(|(k, why)| k == "acct:c" && why == "BROKEN:NEVER_SERVED")
        );
        assert!(matches!(plan.affinity, AffinityDecision::Failover { .. }));

        // Not enforced: flagged only, the strategy's order as before.
        r.health().set_enforce(false);
        r.priorities().set("a", RoutingPriority::Normal);
        assert_eq!(
            r.plan(&c, "claude-opus-5-5", None).unwrap().chain(),
            vec!["acct:b", "acct:c", "acct:a", "api:api"]
        );
        r.health().set_enforce(true);

        // A data-plane success heals at once.
        r.observe_success("acct:c", t0());
        r.health().set("b", HealthState::Healthy, None);
        assert_eq!(
            r.plan(&c, "claude-opus-5-5", None).unwrap().chain(),
            vec!["acct:b", "acct:c", "acct:a", "api:api"]
        );
        assert_eq!(r.health().outcomes("c").len(), 1);
        // Hard data-plane refusals count against health; grant locks and
        // transient ones do not.
        r.observe_rejection("acct:a", LockKind::Hard, None, None, "429 quota");
        r.observe_rejection("acct:a", LockKind::Hard, None, None, "grant:rate_limited");
        r.observe_rejection("acct:a", LockKind::Transient, None, None, "529");
        r.observe_rejection("acct:a:m", LockKind::Hard, None, None, "plan");
        assert_eq!(r.health().outcomes("a").len(), 1);
        // The same reply locking the account a second time is not counted.
        r.observe_rejection_uncounted_at("acct:a", LockKind::Hard, None, None, "429 quota", None);
        assert_eq!(r.health().outcomes("a").len(), 1);
        assert!(r.locks().get("acct:a", r.now()).is_some());
    }

    #[test]
    fn resting_accounts_are_skipped_and_break_session_affinity() {
        let (r, _) = router();
        let c = cfg();
        r.priorities().set("c", RoutingPriority::Rest);
        let plan = r.plan(&c, "claude-opus-5-5", None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:b", "acct:a", "api:api"]);
        assert!(
            plan.tiers[0]
                .skipped
                .iter()
                .any(|(k, why)| k == "acct:c" && why == RESTING)
        );

        // A session pinned to an account that goes to rest fails over and
        // forgets the binding.
        let s = sess("s1");
        r.bind("claude-opus-5-5", &s, "acct:b");
        assert_eq!(serve(&r, &c, &s).affinity, hit("acct:b"));
        r.priorities().set("b", RoutingPriority::Rest);
        let plan = r.plan(&c, "claude-opus-5-5", Some(&s)).unwrap();
        assert_eq!(
            plan.affinity,
            AffinityDecision::Failover {
                from: "acct:b".into(),
                reason: RESTING.into()
            }
        );
        assert_eq!(plan.chain(), vec!["acct:a", "api:api"]);
        assert_eq!(bound(&r, "s1"), None);

        // Every account resting: the API tier serves.
        r.priorities().set("a", RoutingPriority::Rest);
        assert_eq!(
            r.plan(&c, "claude-opus-5-5", None).unwrap().chain(),
            vec!["api:api"]
        );
        // Waking one up brings it back.
        r.priorities().set("a", RoutingPriority::Normal);
        assert_eq!(
            r.plan(&c, "claude-opus-5-5", None).unwrap().chain(),
            vec!["acct:a", "api:api"]
        );
    }

    #[test]
    fn weighted_round_robin_runs_only_in_the_first_band() {
        let (r, _) = router();
        let mut c = cfg();
        c.models[0].tiers[0].strategy = RoutingStrategy::WeightedLb;
        r.priorities().set("b", RoutingPriority::SaveForLast);
        let mut firsts: HashMap<String, usize> = HashMap::new();
        for _ in 0..40 {
            let chain = r.plan(&c, "claude-opus-5-5", None).unwrap().chain();
            assert_eq!(chain[2], "acct:b", "{chain:?}");
            *firsts.entry(chain[0].clone()).or_insert(0) += 1;
        }
        // a (weight 1) and c (weight 3) share the rotation; b never enters it.
        assert_eq!(firsts["acct:c"], 30);
        assert_eq!(firsts["acct:a"], 10);
        assert!(!firsts.contains_key("acct:b"));
        let wrr = r.wrr.lock();
        let cursors = wrr.get(&("claude-opus-5-5".to_string(), 0)).unwrap();
        assert!(!cursors.contains_key("acct:b"), "{cursors:?}");
        drop(wrr);

        // With everything held back but one account, it alone rotates.
        r.priorities().set("a", RoutingPriority::SaveForLast);
        let plan = r.plan(&c, "claude-opus-5-5", None).unwrap();
        assert_eq!(plan.chain()[0], "acct:c");
        // The held-back band is ordered by weight (equal here: member order).
        assert_eq!(plan.chain(), vec!["acct:c", "acct:a", "acct:b", "api:api"]);
    }

    // ------------------------------------------------ org-aware warm failover

    /// `t1`..`t3` share one team organization, `s1` and `s2` are solo
    /// organizations, and a Codex seat `x1` sits in the team organization.
    fn org_cfg() -> RouterConfig {
        RouterConfig::parse(
            r#"
            [[accounts]]
            id = "t1"
            provider = "claude_code"
            [[accounts]]
            id = "s1"
            provider = "claude_code"
            [[accounts]]
            id = "s2"
            provider = "claude_code"
            [[accounts]]
            id = "t2"
            provider = "claude_code"
            [[accounts]]
            id = "t3"
            provider = "claude_code"
            [[accounts]]
            id = "x1"
            provider = "codex"

            [[models]]
            model = "claude-opus-5-5"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code" }
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "codex" }
            "#,
        )
        .unwrap()
    }

    fn set_quota(r: &ModelPoolRouter, id: &str, used5: f64, used7: f64, reset7_h: i64) {
        let mut q = AccountQuota::new(id, SubscriptionProvider::ClaudeCode, r.now());
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            used5,
            Some(r.now() + Duration::hours(3)),
        ));
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::SevenDay),
            used7,
            Some(r.now() + Duration::hours(reset7_h)),
        ));
        r.quotas().upsert(q);
    }

    /// Soonest 7d reset alone orders `s1, s2, t2, t3, t1` (then `x1`).
    fn org_router() -> (ModelPoolRouter, ManualClock) {
        let clock = ManualClock::new(t0());
        let r = ModelPoolRouter::new(Arc::new(clock.clone()));
        for (id, reset7_h) in [("s1", 10), ("s2", 20), ("t2", 30), ("t3", 40), ("t1", 50)] {
            set_quota(&r, id, 10.0, 20.0, reset7_h);
        }
        for id in ["t1", "t2", "t3", "x1"] {
            r.orgs().set(id, "org-team");
        }
        r.orgs().set("s1", "org-solo-1");
        r.orgs().set("s2", "org-solo-2");
        (r, clock)
    }

    fn keys(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| account_key(id)).collect()
    }

    fn exhaust_5h(r: &ModelPoolRouter, id: &str) {
        let mut q = r.quotas().get(id).unwrap();
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            100.0,
            Some(r.now() + Duration::hours(2)),
        ));
        r.quotas().upsert(q);
    }

    fn reasons_with(plan: &RoutePlan, needle: &str) -> Vec<String> {
        plan.tiers
            .iter()
            .flat_map(|t| match &t.kind {
                PlannedTierKind::Subscription { candidates, .. } => candidates
                    .iter()
                    .filter(|c| c.reason.contains(needle))
                    .map(Candidate::key)
                    .collect::<Vec<_>>(),
                PlannedTierKind::Api { .. } => Vec::new(),
            })
            .collect()
    }

    #[test]
    fn exhausted_warm_session_fails_over_to_a_same_org_seat() {
        let (r, _) = org_router();
        let c = org_cfg();
        let s = sess("warm");
        r.bind(M, &s, "acct:t1");
        exhaust_5h(&r, "t1");
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert!(matches!(
            plan.affinity,
            AffinityDecision::Failover { ref from, ref reason }
                if from == "acct:t1" && reason.starts_with("EXHAUSTED")
        ));
        assert_eq!(plan.chain(), keys(&["t2", "t3", "s1", "s2", "x1"]));
        assert_eq!(tier0_reason(&plan, "acct:t2"), "soonest 7d reset; same org");
        assert_eq!(tier0_reason(&plan, "acct:s1"), "soonest 7d reset");
        // The Codex seat of the same organization is another provider: untouched.
        assert_eq!(reasons_with(&plan, "same org"), keys(&["t2", "t3"]));
        // The failed-over plan is what a new session would see otherwise.
        let fresh = r.plan(&c, M, Some(&sess("new"))).unwrap();
        assert_eq!(fresh.affinity, AffinityDecision::NewBinding);
        assert_eq!(fresh.chain(), keys(&["s1", "s2", "t2", "t3", "x1"]));
    }

    #[test]
    fn same_org_failover_never_crosses_priority_bands() {
        let (r, _) = org_router();
        let c = org_cfg();
        let s = sess("warm");
        exhaust_5h(&r, "t1");
        // A different-org seat set to use first still goes first; a same-org
        // seat saved for last stays behind every normal seat.
        r.priorities().set("s2", RoutingPriority::UseFirst);
        r.priorities().set("t3", RoutingPriority::SaveForLast);
        r.bind(M, &s, "acct:t1");
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert!(matches!(plan.affinity, AffinityDecision::Failover { .. }));
        assert_eq!(plan.chain(), keys(&["s2", "t2", "s1", "t3", "x1"]));
        assert_eq!(
            tier0_reason(&plan, "acct:t3"),
            "soonest 7d reset; save for last; same org"
        );
        // A resting same-org seat is skipped outright.
        r.priorities().set("t2", RoutingPriority::Rest);
        r.bind(M, &s, "acct:t1");
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert_eq!(plan.chain(), keys(&["s2", "s1", "t3", "x1"]));
        assert!(
            plan.tiers[0]
                .skipped
                .iter()
                .any(|(k, why)| k == "acct:t2" && why == RESTING)
        );
    }

    #[test]
    fn planner_hints_outrank_same_org_failover() {
        let (r, _) = org_router();
        let c = org_cfg();
        let s = sess("warm");
        exhaust_5h(&r, "t1");
        r.hints().publish(vec![RoutingHint {
            account_id: "s2".into(),
            kind: RoutingHintKind::ReachLimitForExpiringGrant,
            weight: 1.0,
            expires_at: t0() + Duration::hours(1),
            reason: "grant".into(),
        }]);
        r.bind(M, &s, "acct:t1");
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert_eq!(plan.chain(), keys(&["s2", "t2", "t3", "s1", "x1"]));
        assert_eq!(
            tier0_reason(&plan, "acct:s2"),
            "soonest 7d reset; planner hint"
        );
    }

    #[test]
    fn a_warm_hit_keeps_its_lead_and_same_org_seats_back_it_up() {
        let (r, _) = org_router();
        let c = org_cfg();
        let s = sess("warm");
        r.bind(M, &s, "acct:t1");
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert_eq!(plan.affinity, hit("acct:t1"));
        assert_eq!(plan.tiers[0].tier_index, None);
        assert_eq!(plan.chain(), keys(&["t1", "t2", "t3", "s1", "s2", "x1"]));
        assert!(!tier0_reason(&plan, "acct:t1").contains("same org"));
        // A short transient lock: the session waits, its fallbacks stay same-org.
        r.observe_rejection(
            "acct:t1",
            LockKind::Transient,
            Some(Duration::seconds(2)),
            None,
            "overloaded",
        );
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert!(matches!(
            plan.affinity,
            AffinityDecision::WaitThenUse { .. }
        ));
        assert_eq!(plan.chain(), keys(&["t1", "t2", "t3", "s1", "s2", "x1"]));
    }

    #[test]
    fn new_and_cold_sessions_are_never_steered_by_organization() {
        let (r, clock) = org_router();
        let c = org_cfg();
        let natural = keys(&["s1", "s2", "t2", "t3", "t1", "x1"]);
        let fresh = r.plan(&c, M, Some(&sess("new"))).unwrap();
        assert_eq!(fresh.affinity, AffinityDecision::NewBinding);
        assert_eq!(fresh.chain(), natural);
        assert!(reasons_with(&fresh, "same org").is_empty());
        let none = r.plan(&c, M, None).unwrap();
        assert!(reasons_with(&none, "same org").is_empty());

        let s = sess("idle");
        r.bind(M, &s, "acct:t1");
        clock.advance(Duration::minutes(11));
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert!(matches!(
            plan.affinity,
            AffinityDecision::ColdRotation { ref to, .. } if to == "acct:s1"
        ));
        assert_eq!(plan.chain(), natural);
        assert!(reasons_with(&plan, "same org").is_empty());
    }

    #[test]
    fn same_org_failover_falls_back_cleanly_and_can_be_turned_off() {
        let (r, _) = org_router();
        let mut c = org_cfg();
        let s = sess("warm");
        for id in ["t1", "t2"] {
            exhaust_5h(&r, id);
        }
        r.observe_rejection("acct:t3", LockKind::Hard, None, None, "429 quota");
        r.bind(M, &s, "acct:t1");
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert!(matches!(plan.affinity, AffinityDecision::Failover { .. }));
        assert_eq!(plan.chain(), keys(&["s1", "s2", "x1"]));
        assert!(reasons_with(&plan, "same org").is_empty());

        // Turned off: the plain strategy order.
        let (r, _) = org_router();
        c.affinity.prefer_same_org_failover = false;
        exhaust_5h(&r, "t1");
        r.bind(M, &s, "acct:t1");
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert_eq!(plan.chain(), keys(&["s1", "s2", "t2", "t3", "x1"]));
        // Unknown organization of the bound account: nothing to prefer.
        c.affinity.prefer_same_org_failover = true;
        r.orgs().remove("t1");
        r.bind(M, &s, "acct:t1");
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert_eq!(plan.chain(), keys(&["s1", "s2", "t2", "t3", "x1"]));
    }

    #[test]
    fn same_org_failover_prefers_healthy_seats_inside_the_org() {
        let (r, _) = org_router();
        let c = org_cfg();
        let s = sess("warm");
        exhaust_5h(&r, "t1");
        // t2 is under the 5h headroom floor: behind t3, still ahead of
        // other organizations (its cache is warm).
        set_quota(&r, "t2", 90.0, 20.0, 30);
        let plan = r.plan(&c, M, None).unwrap();
        assert_eq!(plan.chain(), keys(&["s1", "s2", "t3", "t2", "x1"]));
        r.bind(M, &s, "acct:t1");
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert_eq!(plan.chain(), keys(&["t3", "t2", "s1", "s2", "x1"]));
        assert_eq!(
            tier0_reason(&plan, "acct:t2"),
            "soonest 7d reset; low 5h headroom; same org"
        );
    }

    // ------------------------------------------- warm-session admission smoothing

    #[test]
    fn low_5h_headroom_goes_last_in_its_band_but_keeps_warm_sessions() {
        let (r, _) = router();
        let mut c = cfg();
        // c has only 10% of its week left, but a healthy 5h window: untouched.
        assert_eq!(
            r.plan(&c, M, None).unwrap().chain(),
            vec!["acct:b", "acct:c", "acct:a", "api:api"]
        );
        let s = sess("warm-on-b");
        r.bind(M, &s, "acct:b");
        let mut q = r.quotas().get("b").unwrap();
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            90.0,
            Some(t0() + Duration::hours(1)),
        ));
        r.quotas().upsert(q);
        let plan = r.plan(&c, M, None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:c", "acct:a", "acct:b", "api:api"]);
        assert_eq!(
            tier0_reason(&plan, "acct:b"),
            "soonest 7d reset; low 5h headroom"
        );
        // The warm session finishes its window on b.
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert_eq!(plan.affinity, hit("acct:b"));
        assert_eq!(plan.chain()[0], "acct:b");
        // A hint still outranks the floor.
        r.hints().publish(vec![RoutingHint {
            account_id: "b".into(),
            kind: RoutingHintKind::DrainForRestartCredit,
            weight: 1.0,
            expires_at: t0() + Duration::hours(1),
            reason: "drain".into(),
        }]);
        assert_eq!(r.plan(&c, M, None).unwrap().chain()[0], "acct:b");
        r.hints().publish(Vec::new());
        // The floor sits inside a band: a use-first low account still leads.
        r.priorities().set("b", RoutingPriority::UseFirst);
        assert_eq!(r.plan(&c, M, None).unwrap().chain()[0], "acct:b");
        r.priorities().set("b", RoutingPriority::Normal);
        // Floor at 0: off.
        c.affinity.five_hour_headroom_floor_pct = 0.0;
        assert_eq!(
            r.plan(&c, M, None).unwrap().chain(),
            vec!["acct:b", "acct:c", "acct:a", "api:api"]
        );
        // A floor below the remaining headroom does nothing either.
        c.affinity.five_hour_headroom_floor_pct = 10.0;
        assert_eq!(r.plan(&c, M, None).unwrap().chain()[0], "acct:b");
    }

    #[test]
    fn warm_session_cap_spreads_new_sessions_in_buckets() {
        let (r, clock) = router();
        let mut c = cfg();
        c.affinity.max_warm_sessions_per_account = 2;
        let mut landed = Vec::new();
        for i in 0..8 {
            let plan = serve(&r, &c, &sess(&format!("s{i}")));
            assert_eq!(plan.affinity, AffinityDecision::NewBinding);
            landed.push(plan.chain()[0].clone());
        }
        assert_eq!(
            landed,
            vec![
                "acct:b", "acct:b", "acct:c", "acct:c", "acct:a", "acct:a", "acct:b", "acct:b"
            ]
        );
        // b now holds 4 warm sessions (two full buckets), c and a 2 (one).
        let plan = r.plan(&c, M, None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:c", "acct:a", "acct:b", "api:api"]);
        assert_eq!(
            tier0_reason(&plan, "acct:b"),
            "soonest 7d reset; warm session cap"
        );
        assert_eq!(
            tier0_reason(&plan, "acct:c"),
            "soonest 7d reset; warm session cap"
        );
        // Warm sessions on a full account are never moved.
        assert_eq!(serve(&r, &c, &sess("s0")).affinity, hit("acct:b"));

        // A dry run counts without touching the table.
        r.affinity().enable_persistence();
        let _ = r.affinity().take_changes();
        let before = r.affinity().len();
        let _ = r.plan_readonly(&c, M, Some(&sess("s1"))).unwrap();
        let _ = r.plan_readonly(&c, M, Some(&sess("dry"))).unwrap();
        assert_eq!(r.affinity().len(), before);
        assert!(r.affinity().take_changes().is_empty());

        // Cap 0: off, everything follows the strategy.
        c.affinity.max_warm_sessions_per_account = 0;
        assert_eq!(
            r.plan(&c, M, None).unwrap().chain(),
            vec!["acct:b", "acct:c", "acct:a", "api:api"]
        );
        // Sessions idle past the warm window stop counting.
        c.affinity.max_warm_sessions_per_account = 2;
        clock.advance(Duration::minutes(11));
        assert_eq!(r.plan(&c, M, None).unwrap().chain()[0], "acct:b");
    }

    #[test]
    fn admission_smoothing_leaves_other_strategies_untouched() {
        let (r, _) = router();
        let mut c = cfg();
        c.affinity.max_warm_sessions_per_account = 1;
        // a: under the 5h floor and holding warm sessions.
        let mut q = r.quotas().get("a").unwrap();
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            95.0,
            Some(t0() + Duration::hours(1)),
        ));
        r.quotas().upsert(q);
        for i in 0..3 {
            r.bind(M, &sess(&format!("w{i}")), "acct:a");
        }
        for (strategy, want, label) in [
            (
                RoutingStrategy::StrictPriority,
                vec!["acct:a", "acct:b", "acct:c", "api:api"],
                "priority order",
            ),
            (
                RoutingStrategy::LeastActiveSessions,
                vec!["acct:b", "acct:c", "acct:a", "api:api"],
                "least active sessions",
            ),
            (
                RoutingStrategy::LowestLatencyEwma,
                vec!["acct:a", "acct:b", "acct:c", "api:api"],
                "lowest EWMA latency",
            ),
        ] {
            c.models[0].tiers[0].strategy = strategy;
            let plan = r.plan(&c, M, None).unwrap();
            assert_eq!(plan.chain(), want, "{strategy:?}");
            assert_eq!(tier0_reason(&plan, "acct:a"), label, "{strategy:?}");
        }
        // The quota-reset strategy demotes a.
        c.models[0].tiers[0].strategy = RoutingStrategy::Soonest5hReset;
        let plan = r.plan(&c, M, None).unwrap();
        assert_eq!(plan.chain().last().unwrap(), "api:api");
        assert_eq!(plan.chain()[2], "acct:a");
        assert_eq!(
            tier0_reason(&plan, "acct:a"),
            "soonest 5h reset; low 5h headroom; warm session cap"
        );
    }

    // ------------------------------------------------------- Step 4 fix round

    #[test]
    fn a_cold_session_failover_follows_the_smoothed_order() {
        let (r, clock) = org_router();
        let c = org_cfg();
        let s = sess("cold");
        r.bind(M, &s, "acct:t1");
        // Idle past the warm window: its prompt cache has expired.
        clock.advance(Duration::minutes(11));
        exhaust_5h(&r, "t1");
        // t2 is under the 5h floor: last in its band.
        set_quota(&r, "t2", 90.0, 20.0, 30);
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert!(matches!(
            plan.affinity,
            AffinityDecision::Failover { ref from, .. } if from == "acct:t1"
        ));
        assert_eq!(plan.chain(), keys(&["s1", "s2", "t3", "t2", "x1"]));
        assert!(reasons_with(&plan, "same org").is_empty());
        // The same failover for a warm session is steered.
        let w = sess("warm");
        r.bind(M, &w, "acct:t1");
        let plan = r.plan(&c, M, Some(&w)).unwrap();
        assert_eq!(plan.chain(), keys(&["t3", "t2", "s1", "s2", "x1"]));
    }

    #[test]
    fn codex_failover_is_never_org_steered() {
        let c = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "k1"
            provider = "codex"
            [[accounts]]
            id = "k2"
            provider = "codex"
            [[accounts]]
            id = "k3"
            provider = "codex"

            [[models]]
            model = "claude-opus-5-5"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "codex" }
            "#,
        )
        .unwrap();
        let r = ModelPoolRouter::new(Arc::new(ManualClock::new(t0())));
        for (id, reset7_h) in [("k2", 10), ("k3", 20), ("k1", 50)] {
            set_quota(&r, id, 10.0, 20.0, reset7_h);
        }
        // k1 and k3 share a workspace; k2 is in another.
        r.orgs().set("k1", "ws-team");
        r.orgs().set("k3", "ws-team");
        r.orgs().set("k2", "ws-other");
        let s = sess("warm");
        r.bind(M, &s, "acct:k1");
        exhaust_5h(&r, "k1");
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert!(matches!(plan.affinity, AffinityDecision::Failover { .. }));
        assert_eq!(plan.chain(), keys(&["k2", "k3"]));
        assert!(reasons_with(&plan, "same org").is_empty());
        // Nor are the fallbacks behind a warm hit.
        set_quota(&r, "k1", 10.0, 20.0, 50);
        r.bind(M, &s, "acct:k1");
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert_eq!(plan.affinity, hit("acct:k1"));
        assert_eq!(plan.chain(), keys(&["k1", "k2", "k3"]));
        assert!(reasons_with(&plan, "same org").is_empty());
    }

    #[test]
    fn a_plan_refusal_failover_is_not_org_steered() {
        let (r, _) = org_router();
        let c = org_cfg();
        let s = sess("warm");
        r.bind(M, &s, "acct:t1");
        // The seat's plan refused the model: likely the whole organization's.
        r.observe_rejection(
            &account_model_key("t1", M),
            LockKind::Hard,
            None,
            None,
            "model not on plan",
        );
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert!(matches!(
            plan.affinity,
            AffinityDecision::Failover { ref reason, .. } if reason.starts_with(MODEL_UNSUPPORTED)
        ));
        assert_eq!(plan.chain(), keys(&["s1", "s2", "t2", "t3", "x1"]));
        assert!(reasons_with(&plan, "same org").is_empty());
    }

    #[test]
    fn an_unpolled_workspace_account_is_never_routed_third_party_models() {
        let c = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "ws"
            provider = "antigravity"
            plan_tier = "ws-gemini-teams-premium-tier"
            [[accounts]]
            id = "ultra"
            provider = "antigravity"
            plan_tier = "g1-ultra-tier"

            [[models]]
            model = "claude-opus-5-5"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity" }
            [[models]]
            model = "gemini-4-neon-high"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity" }
            "#,
        )
        .unwrap();
        // Neither account has been polled yet.
        let r = ModelPoolRouter::new(Arc::new(ManualClock::new(t0())));
        let plan = r.plan_readonly(&c, M, None).unwrap();
        assert_eq!(plan.chain(), keys(&["ultra"]));
        assert!(
            plan.tiers[0].skipped.contains(&(
                "acct:ws".to_string(),
                crate::quota::PLAN_NOT_INCLUDED.to_string()
            )),
            "{:?}",
            plan.tiers[0].skipped
        );
        // Gemini still routes to it (unmetered).
        let plan = r.plan_readonly(&c, "gemini-4-neon-high", None).unwrap();
        let mut chain = plan.chain();
        chain.sort();
        assert_eq!(chain, keys(&["ultra", "ws"]));
    }

    #[test]
    fn family_soonest_reset_is_smoothed_too() {
        let mut c = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "g1"
            provider = "antigravity"
            [[accounts]]
            id = "g2"
            provider = "antigravity"
            [[accounts]]
            id = "g3"
            provider = "antigravity"

            [[models]]
            model = "claude-opus-5-5"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity" }
            "#,
        )
        .unwrap();
        let r = ModelPoolRouter::new(Arc::new(ManualClock::new(t0())));
        // Family resets g1, g2, g3; g1 has 10% of its family 5h window left.
        for (id, used5, reset5_h) in [("g1", 90.0, 1), ("g2", 10.0, 2), ("g3", 10.0, 3)] {
            let mut q = AccountQuota::new(id, SubscriptionProvider::Antigravity, t0());
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "claude_gpt"),
                used5,
                Some(t0() + Duration::hours(reset5_h)),
            ));
            q.upsert_bucket(QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilySevenDay, "claude_gpt"),
                20.0,
                Some(t0() + Duration::hours(100)),
            ));
            r.quotas().upsert(q);
        }
        let plan = r.plan(&c, M, None).unwrap();
        assert_eq!(plan.tiers[0].strategy, RoutingStrategy::FamilySoonestReset);
        assert_eq!(plan.chain(), keys(&["g2", "g3", "g1"]));
        assert_eq!(
            tier0_reason(&plan, "acct:g1"),
            "soonest family reset; low 5h headroom"
        );
        // A full warm-session bucket goes behind an empty one.
        c.affinity.max_warm_sessions_per_account = 1;
        r.bind(M, &sess("w"), "acct:g2");
        let plan = r.plan(&c, M, None).unwrap();
        assert_eq!(plan.chain(), keys(&["g3", "g2", "g1"]));
        assert_eq!(
            tier0_reason(&plan, "acct:g2"),
            "soonest family reset; warm session cap"
        );
        // Both knobs off: the plain family reset order.
        c.affinity.max_warm_sessions_per_account = 0;
        c.affinity.five_hour_headroom_floor_pct = 0.0;
        assert_eq!(
            r.plan(&c, M, None).unwrap().chain(),
            keys(&["g1", "g2", "g3"])
        );
    }

    #[test]
    fn weighted_lb_and_most_remaining_ignore_admission_smoothing() {
        let (r, _) = router();
        let mut c = cfg();
        c.affinity.max_warm_sessions_per_account = 1;
        // c: under the 5h floor; b and c: three warm sessions each.
        let mut q = r.quotas().get("c").unwrap();
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            95.0,
            Some(t0() + Duration::hours(1)),
        ));
        r.quotas().upsert(q);
        for i in 0..3 {
            r.bind(M, &sess(&format!("on-b-{i}")), "acct:b");
            r.bind(M, &sess(&format!("on-c-{i}")), "acct:c");
        }
        // Weighted round robin picks c (weight 3) first, as it would anyway.
        c.models[0].tiers[0].strategy = RoutingStrategy::WeightedLb;
        let plan = r.plan_readonly(&c, M, None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:c", "acct:a", "acct:b", "api:api"]);
        assert_eq!(tier0_reason(&plan, "acct:c"), "weighted round robin");
        // Most remaining keeps b (most left, busiest) first.
        c.models[0].tiers[0].strategy = RoutingStrategy::MostRemaining;
        let plan = r.plan(&c, M, None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:b", "acct:a", "acct:c", "api:api"]);
        assert_eq!(tier0_reason(&plan, "acct:b"), "most remaining");
        // The quota-reset strategy smooths the same accounts.
        c.models[0].tiers[0].strategy = RoutingStrategy::Soonest7dReset;
        let plan = r.plan(&c, M, None).unwrap();
        assert_eq!(plan.chain(), vec!["acct:a", "acct:b", "acct:c", "api:api"]);
        assert_eq!(
            tier0_reason(&plan, "acct:c"),
            "soonest 7d reset; low 5h headroom; warm session cap"
        );
    }

    #[test]
    fn a_cold_session_rotates_past_a_low_headroom_account() {
        let (r, clock) = router();
        let mut c = cfg();
        let s = sess("idle-on-a");
        r.bind(M, &s, "acct:a");
        clock.advance(Duration::minutes(11));
        // b would be the natural pick, but its 5h window is nearly spent.
        let mut q = r.quotas().get("b").unwrap();
        q.upsert_bucket(QuotaBucket::new(
            BucketKey::new(BucketKind::FiveHour),
            90.0,
            Some(r.now() + Duration::hours(1)),
        ));
        r.quotas().upsert(q);
        let plan = r.plan(&c, M, Some(&s)).unwrap();
        assert!(matches!(
            plan.affinity,
            AffinityDecision::ColdRotation { ref from, ref to, .. }
                if from == "acct:a" && to == "acct:c"
        ));
        assert_eq!(plan.chain(), vec!["acct:c", "acct:a", "acct:b", "api:api"]);
        // Without the floor it rotates onto b.
        c.affinity.five_hour_headroom_floor_pct = 0.0;
        assert!(matches!(
            r.plan(&c, M, Some(&s)).unwrap().affinity,
            AffinityDecision::ColdRotation { ref to, .. } if to == "acct:b"
        ));
    }
}
