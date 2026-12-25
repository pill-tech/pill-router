//! Idempotent redemption executor.
//!
//! Every redemption attempt is claimed atomically in the `redemptions` table
//! *before* the provider is called, under the deterministic request id
//! `rdm_{grant_id}_{resets_left}` (see
//! [`pill_router_core::storage::Database::claim_redemption`]):
//!
//! - a scope that was already confirmed redeemed is never sent again;
//! - an open (pending / in-flight / ambiguous) attempt is retried with the
//!   *same* request id, after re-checking the provider's view of the grant when
//!   a [`GrantStateProbe`] is configured (a consumed grant is reconciled to
//!   `redeemed` without resending). The question takes a while, so an
//!   automatic one is sent only if it is still wanted by then
//!   ([`Caller::may_resend`]);
//! - concurrent calls for one grant are serialized by a per-grant async mutex,
//!   so two triggers racing on the same grant produce exactly one upstream call;
//! - two processes on one database (a hot swap) may still try the same row at
//!   once, with the same request id: each records its end only as far as it
//!   still has a say ([`AttemptEnd`]), and none is sent once the row is
//!   settled.

use chrono::{DateTime, Duration, Utc};
use std::collections::{BTreeMap, HashMap};
use std::pin::Pin;
use std::sync::Arc;

use pill_router_core::account_health::HealthBoard;
use pill_router_core::config::AccountConfig;
use pill_router_core::error::{CoreError, CoreResult};
use pill_router_core::events::{
    ActivityEventKind, NewActivityEvent, ResetOutcome, summary_reset_redeemed,
};
use pill_router_core::grants::{
    BankedGrant, GrantRedeemer, GrantStateProbe, NOT_SENT_PREFIX, REDEEM_CALL_MAX, RedeemOutcome,
    ResetPolicyConfig, SIGN_IN_NEEDED_PREFIX, not_sent_detail,
};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::routing::PriorityBoard;
use pill_router_core::storage::{
    AttemptEnd, Database, RedemptionClaim, RedemptionRecord, RedemptionStatus,
};

use crate::jit::{REFUSED_COOLDOWN_MINUTES, UNCLEAR_HOLD_MAX_SECS};
use crate::optimizer::auto_due;
use crate::types::{DuePick, Refusal, ResetPlan};

pub const RECONCILED_DETAIL: &str = "reconciled from provider state";

pub struct RedemptionExecutor {
    db: Database,
    redeemers: HashMap<SubscriptionProvider, Arc<dyn GrantRedeemer>>,
    probe: Option<Arc<dyn GrantStateProbe>>,
    /// Routing priorities: automatic spends skip resting accounts.
    priorities: Option<Arc<PriorityBoard>>,
    health: Option<Arc<HealthBoard>>,
    grant_locks: parking_lot::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// The answer to a [`MayResend`].
pub type Allowed<'f> = Pin<Box<dyn Future<Output = bool> + Send + 'f>>;

/// Whether the reset with this request id may still be sent.
pub type MayResend<'f> = dyn Fn(String) -> Allowed<'f> + Send + Sync + 'f;

/// What the caller of [`RedemptionExecutor::redeem_noting`] is asked and told
/// on the way.
#[derive(Clone, Copy)]
pub struct Caller<'a, 'f> {
    /// Asked before an open request is sent again: the provider was asked
    /// about its earlier try first, which takes up to
    /// [`pill_router_core::grants::GRANT_CHECK_MAX`]. On a no nothing is sent
    /// and the row stays as it is. `None`: always yes.
    pub may_resend: Option<&'a MayResend<'f>>,
    /// Called with the attempt right before the provider is asked to redeem.
    /// Not called when nothing is sent: the attempt was already confirmed or
    /// settled, it was withdrawn, or it failed before that.
    pub sending: &'a (dyn Fn(&RedemptionRecord) + Send + Sync),
}

impl Caller<'_, '_> {
    /// Has no say and is told nothing.
    const NOBODY: Self = Self {
        may_resend: None,
        sending: &|_| (),
    };
}

/// How [`RedemptionExecutor::redeem_noting`] ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Tried {
    /// The row as it is stored now: another process may have written it last.
    pub record: RedemptionRecord,
    /// This try got no clear answer, but the row was settled meanwhile and the
    /// reset tried or used under a new request id, so the row does not say so:
    /// this one may have gone through all the same.
    pub unclear_aside: bool,
    /// The request went out in this try, however it was answered.
    pub sent: bool,
    /// The caller said no ([`Caller::may_resend`]): this try did nothing.
    pub withdrawn: bool,
}

impl From<RedemptionRecord> for Tried {
    fn from(record: RedemptionRecord) -> Self {
        Self {
            record,
            unclear_aside: false,
            sent: false,
            withdrawn: false,
        }
    }
}

/// How a try ended, for the log: its kind and the HTTP status, never the
/// provider's own words.
fn in_short(outcome: &RedeemOutcome) -> String {
    let (kind, reason) = match outcome {
        RedeemOutcome::Redeemed { .. } => return "went through".into(),
        RedeemOutcome::Rejected { .. } => return "turned down".into(),
        RedeemOutcome::Ambiguous { reason } => ("no clear answer", reason),
        RedeemOutcome::Refused { reason } => ("turned away", reason),
        RedeemOutcome::NotSent { reason } => {
            let unsent = Unsent::read(&not_sent_detail(reason));
            if unsent.is_some_and(|u| u.sign_in_needed) {
                ("not sent, sign-in needed", reason)
            } else {
                ("not sent", reason)
            }
        }
    };
    let status = reason
        .split_once("HTTP ")
        .and_then(|(_, rest)| rest.get(..3)?.parse::<u16>().ok());
    match status {
        Some(status) => format!("{kind} (HTTP {status})"),
        None => kind.into(),
    }
}

/// The `resets_left` count encoded in a deterministic request id
/// (`rdm_{grant}_{n}` or `rdm_{grant}_{n}_r{k}`).
pub fn scope_count(request_id: &str, grant_id: &str) -> Option<u32> {
    let rest = request_id.strip_prefix(&format!("rdm_{grant_id}_"))?;
    let n = rest.split("_r").next()?;
    n.parse().ok()
}

impl RedemptionExecutor {
    pub fn new(db: Database) -> Self {
        Self {
            db,
            redeemers: HashMap::new(),
            probe: None,
            priorities: None,
            health: None,
            grant_locks: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    pub fn with_redeemer(
        mut self,
        provider: SubscriptionProvider,
        redeemer: Arc<dyn GrantRedeemer>,
    ) -> Self {
        self.redeemers.insert(provider, redeemer);
        self
    }

    pub fn register(&mut self, provider: SubscriptionProvider, redeemer: Arc<dyn GrantRedeemer>) {
        self.redeemers.insert(provider, redeemer);
    }

    /// Re-poll the provider before retrying an ambiguous / interrupted attempt.
    pub fn with_probe(mut self, probe: Arc<dyn GrantStateProbe>) -> Self {
        self.probe = Some(probe);
        self
    }

    pub fn set_probe(&mut self, probe: Arc<dyn GrantStateProbe>) {
        self.probe = Some(probe);
    }

    /// The live routing priorities: an account set to rest is never spent on
    /// automatically (an operator's manual spend still goes through).
    pub fn with_priorities(mut self, priorities: Arc<PriorityBoard>) -> Self {
        self.priorities = Some(priorities);
        self
    }

    /// The live account health: a broken account (enforced) is never spent
    /// on automatically, like a resting one.
    pub fn with_health(mut self, health: Arc<HealthBoard>) -> Self {
        self.health = Some(health);
        self
    }

    fn resting(&self, account_id: &str) -> bool {
        self.priorities
            .as_ref()
            .is_some_and(|p| p.get(account_id).is_rest())
            || self
                .health
                .as_ref()
                .is_some_and(|h| h.excluded(account_id).is_some())
    }

    pub fn db(&self) -> &Database {
        &self.db
    }

    /// Providers whose redeem endpoint is being skipped, and until when
    /// (it answered "not available"): nothing is sent to them meanwhile.
    pub fn redeem_cooldowns(
        &self,
        now: DateTime<Utc>,
    ) -> BTreeMap<SubscriptionProvider, DateTime<Utc>> {
        self.redeemers
            .iter()
            .filter_map(|(p, r)| {
                let left = r.cooling_down()?;
                Some((
                    *p,
                    now + Duration::from_std(left).unwrap_or(Duration::zero()),
                ))
            })
            .collect()
    }

    fn cooling_down(&self, provider: SubscriptionProvider) -> bool {
        self.redeemers
            .get(&provider)
            .is_some_and(|r| r.cooling_down().is_some())
    }

    fn grant_lock(&self, grant_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.grant_locks
            .lock()
            .entry(grant_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn release_grant_lock(&self, grant_id: &str, lock: Arc<tokio::sync::Mutex<()>>) {
        drop(lock);
        let mut g = self.grant_locks.lock();
        if g.get(grant_id).is_some_and(|l| Arc::strong_count(l) == 1) {
            g.remove(grant_id);
        }
    }

    /// Redeem `grant` idempotently. `trigger` is recorded for audit (`auto`, `manual`, ...).
    pub async fn redeem(
        &self,
        account: &AccountConfig,
        grant: &BankedGrant,
        trigger: &str,
    ) -> CoreResult<RedemptionRecord> {
        let tried = self
            .redeem_noting(account, grant, trigger, Caller::NOBODY)
            .await?;
        Ok(tried.record)
    }

    /// [`Self::redeem`] for a `caller` that has a say in it.
    pub async fn redeem_noting(
        &self,
        account: &AccountConfig,
        grant: &BankedGrant,
        trigger: &str,
        caller: Caller<'_, '_>,
    ) -> CoreResult<Tried> {
        if grant.account_id != account.id {
            return Err(CoreError::Invalid(format!(
                "grant `{}` belongs to account `{}`, not `{}`",
                grant.id, grant.account_id, account.id
            )));
        }
        let redeemer = self
            .redeemers
            .get(&grant.provider)
            .cloned()
            .ok_or_else(|| {
                CoreError::Invalid(format!("no redeemer registered for {}", grant.provider))
            })?;
        let lock = self.grant_lock(&grant.id);
        let out = {
            let _guard = lock.lock().await;
            self.redeem_locked(account, grant, trigger, redeemer.as_ref(), caller)
                .await
        };
        self.release_grant_lock(&grant.id, lock);
        out
    }

    async fn redeem_locked(
        &self,
        account: &AccountConfig,
        grant: &BankedGrant,
        trigger: &str,
        redeemer: &dyn GrantRedeemer,
        caller: Caller<'_, '_>,
    ) -> CoreResult<Tried> {
        let claim = self
            .db
            .claim_redemption(&grant.id, grant.resets_left, &account.id, trigger)?;
        self.redeem_claimed(account, grant, trigger, redeemer, caller, claim)
            .await
    }

    /// The rest of [`Self::redeem_locked`], once the row is claimed. Another
    /// process may have claimed the same row, and may use it meanwhile.
    async fn redeem_claimed(
        &self,
        account: &AccountConfig,
        grant: &BankedGrant,
        trigger: &str,
        redeemer: &dyn GrantRedeemer,
        caller: Caller<'_, '_>,
        claim: RedemptionClaim,
    ) -> CoreResult<Tried> {
        let record = match claim {
            RedemptionClaim::AlreadyRedeemed(r) => return Ok(r.into()),
            RedemptionClaim::New(r) => r,
            RedemptionClaim::Open(r) => {
                if self.already_consumed(account, grant, &r).await {
                    self.db.update_redemption(
                        &r.request_id,
                        RedemptionStatus::Redeemed,
                        RECONCILED_DETAIL,
                    )?;
                    tracing::info!(
                        grant = %grant.id,
                        request_id = %r.request_id,
                        "open redemption reconciled from provider state; not resent"
                    );
                    // Credited to the attempt that actually spent it.
                    let original = if r.trigger.is_empty() {
                        trigger
                    } else {
                        r.trigger.as_str()
                    };
                    self.record_event(
                        account,
                        grant,
                        &r.request_id,
                        ResetOutcome::Confirmed,
                        original,
                        true,
                    );
                    return Ok(self.reload(&r.request_id)?.into());
                }
                if let Some(may_resend) = caller.may_resend
                    && !may_resend(r.request_id.clone()).await
                {
                    // Neither turned down, which would give the next try a
                    // new id, nor unclear anew, which would renew its waits.
                    return Ok(Tried {
                        withdrawn: true,
                        ..r.into()
                    });
                }
                r
            }
        };
        let Some(before) = self.db.start_redemption_attempt(&record.request_id)? else {
            // Another process settled it meanwhile, one way or the other.
            return Ok(self.reload(&record.request_id)?.into());
        };
        // From the row as this try found it, not as it was claimed: another
        // process may have tried in between, or be trying now.
        let earlier = EarlierTry::of(&before);
        let record = RedemptionRecord {
            status: RedemptionStatus::InFlight,
            attempts: before.attempts + 1,
            ..before
        };
        (caller.sending)(&record);
        let call = redeemer.redeem(account, grant, &record.request_id);
        let outcome = tokio::time::timeout(REDEEM_CALL_MAX, call)
            .await
            .unwrap_or_else(|_| RedeemOutcome::Ambiguous {
                reason: format!("no answer within {}s", REDEEM_CALL_MAX.as_secs()),
            });
        // Neither says anything about an earlier try under the request id that
        // may have gone through: the row keeps waiting for that one's answer.
        // Without one the row is settled, and the next try takes a new id.
        let judged_nothing = |ended, reason: String| {
            let end = AttemptEnd::ChangedNothing {
                earlier_open: earlier.is_some(),
            };
            match earlier {
                Some(earlier) => (end, ResetOutcome::Ambiguous, earlier.note(&reason)),
                None => (end, ended, reason),
            }
        };
        let short = in_short(&outcome);
        let sent = !matches!(outcome, RedeemOutcome::NotSent { .. });
        let (end, ended, detail) = match outcome {
            RedeemOutcome::Redeemed { detail } => {
                (AttemptEnd::Redeemed, ResetOutcome::Confirmed, detail)
            }
            RedeemOutcome::Rejected { reason } => {
                (AttemptEnd::TurnedDown, ResetOutcome::Rejected, reason)
            }
            RedeemOutcome::Ambiguous { reason } => {
                (AttemptEnd::Unclear, ResetOutcome::Ambiguous, reason)
            }
            RedeemOutcome::Refused { reason } => judged_nothing(ResetOutcome::Rejected, reason),
            // The marker is what later tells it from a refusal ([`Unsent`]),
            // so it is there whatever the redeemer wrote.
            RedeemOutcome::NotSent { reason } => {
                let reason = not_sent_detail(reason);
                let sign_in_needed = Unsent::read(&reason).is_some_and(|u| u.sign_in_needed);
                judged_nothing(ResetOutcome::NotSent { sign_in_needed }, reason)
            }
        };
        let recorded =
            self.db
                .end_redemption_attempt(&record.request_id, record.attempts, end, &detail)?;
        if !recorded {
            // Another process tried meanwhile: the row, and what the activity
            // log says of it, are that try's.
            let stored = self.reload(&record.request_id)?;
            tracing::info!(
                grant = %grant.id,
                account = %account.id,
                request_id = %record.request_id,
                attempt = record.attempts,
                ended = %short,
                status = stored.status.as_str(),
                "grant redemption not recorded; another try's result stands"
            );
            let unclear_aside =
                end == AttemptEnd::Unclear && stored.status == RedemptionStatus::Rejected;
            if unclear_aside {
                // Nothing else says that this one may have gone through.
                self.record_event(account, grant, &record.request_id, ended, trigger, false);
            }
            return Ok(Tried {
                record: stored,
                unclear_aside,
                sent,
                withdrawn: false,
            });
        }
        tracing::info!(
            grant = %grant.id,
            account = %account.id,
            request_id = %record.request_id,
            status = end.status().as_str(),
            "grant redemption"
        );
        self.record_event(account, grant, &record.request_id, ended, trigger, false);
        Ok(Tried {
            sent,
            ..self.reload(&record.request_id)?.into()
        })
    }

    /// A `reset_redeemed` activity event for an attempt that ended as
    /// `outcome`. The provider's own wording is never copied into it.
    fn record_event(
        &self,
        account: &AccountConfig,
        grant: &BankedGrant,
        request_id: &str,
        outcome: ResetOutcome,
        trigger: &str,
        reconciled: bool,
    ) {
        let label = if account.label.trim().is_empty() {
            account.id.as_str()
        } else {
            account.label.trim()
        };
        let automatic = trigger == "auto";
        let mut detail = serde_json::json!({
            "grant_id": grant.id,
            "request_id": request_id,
            "outcome": outcome.as_str(),
            "trigger": trigger,
            "automatic": automatic,
            "reconciled": reconciled,
        });
        if let ResetOutcome::NotSent {
            sign_in_needed: true,
        } = outcome
        {
            detail["sign_in_needed"] = true.into();
        }
        pill_router_core::events::record(
            &self.db,
            NewActivityEvent::new(
                ActivityEventKind::ResetRedeemed,
                outcome.severity(),
                summary_reset_redeemed(label, outcome, automatic),
            )
            .provider(grant.provider.as_str())
            .account(&account.id)
            .detail(detail),
        );
    }

    /// Whether an open attempt `open` already took effect upstream.
    async fn already_consumed(
        &self,
        account: &AccountConfig,
        grant: &BankedGrant,
        open: &RedemptionRecord,
    ) -> bool {
        let scope = scope_count(&open.request_id, &grant.id);
        let Some(probe) = &self.probe else {
            // Nobody to ask: fewer resets left in the caller's grant data than
            // the attempt was made at means that it went through.
            return scope.is_some_and(|n| grant.resets_left < n);
        };
        // The caller's count is no proof here: it may come from an answer that
        // does not say what was used. Only the probe tells those apart.
        if !matches!(
            open.status,
            RedemptionStatus::Ambiguous | RedemptionStatus::InFlight
        ) {
            // Never sent, so it used nothing.
            return false;
        }
        match probe.current_grant(account, &grant.id).await {
            Ok(None) => true,
            Ok(Some(fresh)) => scope.is_some_and(|n| fresh.resets_left < n),
            Err(e) => {
                tracing::warn!(grant = %grant.id, error = %e, "no proof from the provider whether the banked reset was used; the same request may go out again");
                false
            }
        }
    }

    fn reload(&self, request_id: &str) -> CoreResult<RedemptionRecord> {
        self.db
            .get_redemption(request_id)?
            .ok_or_else(|| CoreError::NotFound(format!("redemption {request_id}")))
    }

    /// Spend the plan's just-in-time picks ([`ResetPlan::due_now`]), each
    /// when it still resolves to `Auto` under the live policy: at most one
    /// grant per pool per pass, so the pool is looked at again before
    /// another is spent in it. Suggest-only and held grants are never spent
    /// here.
    pub async fn execute_due(
        &self,
        plan: &ResetPlan,
        accounts: &[AccountConfig],
        grants: &[BankedGrant],
        policy: &ResetPolicyConfig,
        now: DateTime<Utc>,
    ) -> Vec<RedemptionRecord> {
        let mut out = Vec::new();
        for due in &plan.due_now {
            let Some((account, grant)) = self.still_due(due, plan, accounts, grants, policy, now)
            else {
                continue;
            };
            match self.redeem(account, grant, "auto").await {
                Ok(r) => out.push(r),
                Err(e) => tracing::warn!(grant = %grant.id, error = %e, "auto redemption failed"),
            }
        }
        out
    }

    /// The account and grant of the pick `due`, while it may be spent
    /// automatically ([`Self::execute_due`]). Checked right before each
    /// spend: the one before it may have taken minutes, so `accounts` and
    /// `policy` are to be read again for it, not those `plan` was made with.
    pub fn still_due<'a>(
        &self,
        due: &DuePick,
        plan: &ResetPlan,
        accounts: &'a [AccountConfig],
        grants: &'a [BankedGrant],
        policy: &ResetPolicyConfig,
        now: DateTime<Utc>,
    ) -> Option<(&'a AccountConfig, &'a BankedGrant)> {
        // Re-resolve against the live policy: a pause after planning wins.
        let mut rec = plan
            .recommendations
            .iter()
            .find(|r| r.grant_id == due.grant_id)?
            .clone();
        rec.effective_mode = policy.effective(rec.provider, &rec.grant_id);
        if !auto_due(&rec, now) {
            return None;
        }
        let account = accounts.iter().find(|a| a.id == rec.account_id)?;
        let grant = grants.iter().find(|g| g.id == rec.grant_id)?;
        // Disabled or resting: its quota is not to be used, so a reset
        // spent on it now would be wasted. A provider whose endpoint is
        // cooling down gets no try (and no refusal logged) until then.
        let usable =
            account.enabled && !self.resting(&account.id) && !self.cooling_down(grant.provider);
        usable.then_some((account, grant))
    }
}

/// The last try under a request id that may have gone through, kept with an
/// `ambiguous` row whose later tries sent nothing or were turned away
/// ([`RedeemOutcome::Refused`]): those changed nothing, so what the row holds
/// back still counts from this one. It is noted at the start of the row's
/// detail, which an older version reads as any other text.
#[derive(Debug, Clone, Copy, PartialEq)]
struct EarlierTry {
    /// When it ended, or only started when it is `open`.
    at: DateTime<Utc>,
    /// Nobody recorded its end ([`RecentSpend::open`]).
    open: bool,
}

const EARLIER_ENDED: &str = "[earlier try ended ";
const EARLIER_STARTED: &str = "[earlier try started ";

impl EarlierTry {
    /// The one behind the open row `r`, if any was sent.
    fn of(r: &RedemptionRecord) -> Option<Self> {
        let at = r.updated_at;
        match r.status {
            RedemptionStatus::InFlight => Some(Self { at, open: true }),
            RedemptionStatus::Ambiguous => Self::noted(r).or(Some(Self { at, open: false })),
            _ => None,
        }
    }

    /// The one noted with `r` when its last try changed nothing.
    fn noted(r: &RedemptionRecord) -> Option<Self> {
        Self::split(r).map(|(earlier, _)| earlier)
    }

    /// The one noted with `r`, and what its last try ended as.
    fn split(r: &RedemptionRecord) -> Option<(Self, &str)> {
        if r.status != RedemptionStatus::Ambiguous {
            return None;
        }
        let (open, rest) = match r.detail.strip_prefix(EARLIER_ENDED) {
            Some(rest) => (false, rest),
            None => (true, r.detail.strip_prefix(EARLIER_STARTED)?),
        };
        let (at, last) = rest.split_once("] ")?;
        let at = DateTime::parse_from_rfc3339(at).ok()?.with_timezone(&Utc);
        Some((Self { at, open }, last))
    }

    /// The detail of a row whose last try changed nothing because of `reason`.
    fn note(&self, reason: &str) -> String {
        let prefix = if self.open {
            EARLIER_STARTED
        } else {
            EARLIER_ENDED
        };
        format!("{prefix}{}] {reason}", self.at.to_rfc3339())
    }
}

/// Whether the last try of `r` changed nothing while an earlier one may have
/// gone through: that one's hold stands as it was.
pub(crate) fn only_earlier_try_counts(r: &RedemptionRecord) -> bool {
    EarlierTry::noted(r).is_some()
}

/// A last try that sent nothing, or was not taken for want of a valid
/// sign-in: the provider never judged the reset.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Unsent {
    /// The account needed to be signed in again.
    sign_in_needed: bool,
}

impl Unsent {
    /// The last try of `r`, if it was one.
    fn of(r: &RedemptionRecord) -> Option<Self> {
        match r.status {
            RedemptionStatus::Rejected => Self::read(&r.detail),
            RedemptionStatus::Ambiguous => Self::read(EarlierTry::split(r)?.1),
            _ => None,
        }
    }

    /// Read from what a try ended as ([`not_sent_detail`]).
    fn read(ended: &str) -> Option<Self> {
        let why = ended.strip_prefix(NOT_SENT_PREFIX)?;
        Some(Self {
            sign_in_needed: why.starts_with(SIGN_IN_NEEDED_PREFIX),
        })
    }
}

/// What a ledger row says about its last try beyond its status, for the
/// views: they never have to read the detail themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LastTry {
    /// The last try sent nothing (or the provider did not take the account's
    /// sign-in). False when the provider turned it away otherwise.
    pub not_sent: bool,
    /// Then because the account needed to be signed in again.
    pub sign_in_needed: bool,
    /// When the last try changed nothing, sent or not: the try before it that
    /// may have gone through, if there was one. When it ended, or started when
    /// nobody recorded its end.
    pub earlier_try_at: Option<DateTime<Utc>>,
}

impl LastTry {
    pub fn of(r: &RedemptionRecord) -> Self {
        let unsent = Unsent::of(r);
        Self {
            not_sent: unsent.is_some(),
            sign_in_needed: unsent.is_some_and(|u| u.sign_in_needed),
            earlier_try_at: EarlierTry::noted(r).map(|e| e.at),
        }
    }
}

/// How long ago `at` (a ledger time, wall clock) was.
fn age(at: DateTime<Utc>) -> Duration {
    (Utc::now() - at).max(Duration::zero())
}

/// A recent reset (automatic or manual) that went through, or may have.
#[derive(Debug, Clone, PartialEq)]
pub struct RecentSpend {
    pub account_id: String,
    pub request_id: String,
    /// How often it was sent, this time included.
    pub attempts: i64,
    /// The row's last change, as the ledger has it. Tries that changed nothing
    /// after one that may have gone through are left out.
    pub updated_at: DateTime<Utc>,
    /// When the attempt ended (wall clock).
    pub ended: DateTime<Utc>,
    /// The provider gave no clear answer: it may have gone through.
    pub unclear: bool,
    /// The attempt never got to record how it ended (`pending` or
    /// `in_flight`): still running, or cut off by a crash or a hot swap.
    /// `ended` is then only when it started.
    pub open: bool,
}

/// What the redemption ledger holds back right now, read once per pass.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LedgerHolds {
    /// Grants with a `rejected` or `ambiguous` attempt in the last
    /// [`REFUSED_COOLDOWN_MINUTES`]: the just-in-time pick leaves them out
    /// ([`crate::types::PlannerInput::refused_grants`]), so one grant the
    /// provider keeps turning down, or that cannot be sent, never holds up
    /// the rest of its pool.
    pub refused: BTreeMap<String, Refusal>,
    /// Resets that may still be waiting for their account's re-check, the
    /// last to change per account, from the last [`UNCLEAR_HOLD_MAX_SECS`]:
    /// how long one may hold at most. The scheduler takes in the ones it does
    /// not know on every pass, and knows which account was read since.
    pub recent: Vec<RecentSpend>,
    /// The other resets that `recent` leaves out for a newer one on their
    /// account.
    pub hidden: Vec<RecentSpend>,
    /// `rejected` attempts: turned down, or never sent (request id -> how
    /// often it was tried by then).
    pub rejected: BTreeMap<String, i64>,
}

/// Read [`LedgerHolds`] from the newest ledger rows.
pub fn ledger_holds(db: &Database) -> CoreResult<LedgerHolds> {
    let refused_window = Duration::minutes(REFUSED_COOLDOWN_MINUTES);
    let mut out = LedgerHolds::default();
    let mut recent: BTreeMap<String, RecentSpend> = BTreeMap::new();
    // Newest first: the latest attempt on a grant names how it went.
    for r in db.list_redemptions(RECENT_REDEMPTIONS)? {
        let a = age(r.updated_at);
        let ambiguous = r.status == RedemptionStatus::Ambiguous;
        // An unfinished attempt may have gone through too. Its grant is not
        // refused: trying it again asks the provider first.
        let open = matches!(
            r.status,
            RedemptionStatus::Pending | RedemptionStatus::InFlight
        );
        let unclear = ambiguous || open;
        if (ambiguous || r.status == RedemptionStatus::Rejected) && a < refused_window {
            out.refused
                .entry(r.grant_id.clone())
                .or_insert(match Unsent::of(&r) {
                    _ if ambiguous => Refusal::Unclear,
                    None => Refusal::Rejected,
                    Some(u) if u.sign_in_needed => Refusal::SignInNeeded,
                    Some(_) => Refusal::NotSent,
                });
        }
        // What it holds back counts from the last try that may have gone
        // through.
        let earlier = EarlierTry::noted(&r);
        let changed = earlier.map_or(r.updated_at, |e| e.at);
        let open = open || earlier.is_some_and(|e| e.open);
        if r.status == RedemptionStatus::Rejected {
            out.rejected.insert(r.request_id, r.attempts);
            continue;
        }
        if !matches!(r.trigger.as_str(), "auto" | "manual")
            || age(changed) >= Duration::seconds(UNCLEAR_HOLD_MAX_SECS)
        {
            continue;
        }
        let spend = RecentSpend {
            account_id: r.account_id.clone(),
            request_id: r.request_id,
            attempts: r.attempts,
            updated_at: changed,
            // Never later than now, should the clock have been set back.
            ended: changed.min(Utc::now()),
            unclear,
            open,
        };
        let newer = recent.get(&r.account_id);
        let hidden = if newer.is_some_and(|s| s.updated_at >= changed) {
            Some(spend)
        } else {
            recent.insert(r.account_id, spend)
        };
        out.hidden.extend(hidden);
    }
    out.recent = recent.into_values().collect();
    Ok(out)
}

/// The grants [`ledger_holds`] leaves out of picks.
pub fn recently_refused_grants(db: &Database) -> CoreResult<BTreeMap<String, Refusal>> {
    Ok(ledger_holds(db)?.refused)
}

/// How many of the newest ledger rows the look-backs above read: far more
/// than are written in their windows.
const RECENT_REDEMPTIONS: usize = 512;

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::grants::{GrantClears, GrantScope};

    #[test]
    fn scope_count_parses_deterministic_ids() {
        assert_eq!(scope_count("rdm_g_1_2", "g_1"), Some(2));
        assert_eq!(scope_count("rdm_g_1_2_r3", "g_1"), Some(2));
        assert_eq!(scope_count("rdm_g_12", "g"), Some(12));
        assert_eq!(scope_count("other", "g"), None);
    }

    #[test]
    fn only_a_marked_rejected_row_was_never_sent() {
        let row = |status, detail: &str| RedemptionRecord {
            request_id: "rdm_g_1".into(),
            grant_id: "g".into(),
            account_id: "a".into(),
            status,
            detail: detail.into(),
            attempts: 1,
            trigger: "auto".into(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        for (detail, sign_in_needed) in [
            ("not sent: no token", false),
            ("not sent: sign-in needed: no token", true),
            ("not sent: x: sign-in needed: y", false),
        ] {
            let r = row(RedemptionStatus::Rejected, detail);
            let want = LastTry {
                not_sent: true,
                sign_in_needed,
                earlier_try_at: None,
            };
            assert_eq!(LastTry::of(&r), want, "{detail}");
        }
        // The second to fourth are how a try during a cooldown and a refused
        // sign-in were stored before they were marked: they read as they
        // always did.
        for (status, detail) in [
            (RedemptionStatus::Rejected, "no_credit"),
            (
                RedemptionStatus::Rejected,
                "redeem endpoint unavailable; cooling down for 9s",
            ),
            (
                RedemptionStatus::Rejected,
                "credential rejected (HTTP 401/403)",
            ),
            (
                RedemptionStatus::Rejected,
                "needs_signin: account `a`: refresh rejected (HTTP 400): invalid_grant",
            ),
            (RedemptionStatus::Rejected, "HTTP 400: not sent: x"),
            (RedemptionStatus::Rejected, "sign-in needed: x"),
            (RedemptionStatus::Ambiguous, "not sent: no token"),
            (RedemptionStatus::Redeemed, "not sent: no token"),
        ] {
            let r = row(status, detail);
            assert_eq!(LastTry::of(&r), LastTry::default(), "{detail}");
        }
    }

    #[test]
    fn an_earlier_try_is_read_back_from_its_note() {
        let at = DateTime::parse_from_rfc3339("2026-12-24T08:09:10.123456789Z")
            .unwrap()
            .with_timezone(&Utc);
        let row = |status, detail: &str| RedemptionRecord {
            request_id: "rdm_g_1".into(),
            grant_id: "g".into(),
            account_id: "a".into(),
            status,
            detail: detail.into(),
            attempts: 2,
            trigger: "auto".into(),
            created_at: at,
            updated_at: at + Duration::minutes(5),
        };
        for open in [false, true] {
            let earlier = EarlierTry { at, open };
            let r = row(
                RedemptionStatus::Ambiguous,
                &earlier.note("not sent: [x] y"),
            );
            assert_eq!(EarlierTry::noted(&r), Some(earlier));
            // Another try that changes nothing goes on from the same one.
            assert_eq!(EarlierTry::of(&r), Some(earlier));
            assert!(r.detail.ends_with("] not sent: [x] y"), "{}", r.detail);
            // What the last try did is read behind the note.
            for (last, not_sent, sign_in_needed) in [
                ("not sent: [x] y", true, false),
                ("not sent: sign-in needed: y", true, true),
                ("HTTP 404: not sent: y", false, false),
            ] {
                let r = row(RedemptionStatus::Ambiguous, &earlier.note(last));
                let want = LastTry {
                    not_sent,
                    sign_in_needed,
                    earlier_try_at: Some(at),
                };
                assert_eq!(LastTry::of(&r), want, "{last}");
            }
            // Only while the row still waits for an answer.
            let r = row(RedemptionStatus::Rejected, &r.detail);
            assert_eq!((EarlierTry::noted(&r), EarlierTry::of(&r)), (None, None));
        }
        // Without a readable note, the row's own last change counts.
        for detail in [
            "",
            "HTTP 503: busy",
            "[earlier try ended x] y",
            "[earlier try ended ",
        ] {
            let r = row(RedemptionStatus::Ambiguous, detail);
            assert_eq!(EarlierTry::noted(&r), None, "{detail}");
            let own = EarlierTry {
                at: r.updated_at,
                open: false,
            };
            assert_eq!(EarlierTry::of(&r), Some(own), "{detail}");
        }
        let r = row(RedemptionStatus::InFlight, "");
        let own = EarlierTry {
            at: r.updated_at,
            open: true,
        };
        assert_eq!(EarlierTry::of(&r), Some(own));
        assert_eq!(EarlierTry::of(&row(RedemptionStatus::Pending, "")), None);
    }

    /// The provider's words, and what a credential error quotes, stay out of
    /// the log.
    #[test]
    fn a_try_in_short_quotes_nobody() {
        let refused = |r: &str| RedeemOutcome::Refused { reason: r.into() };
        let unsent = |r: &str| RedeemOutcome::NotSent { reason: r.into() };
        let unclear = |r: &str| RedeemOutcome::Ambiguous { reason: r.into() };
        for (outcome, want) in [
            (refused("HTTP 400: secret words"), "turned away (HTTP 400)"),
            (
                refused("redeem endpoint unavailable (HTTP 404: secret); cooling down"),
                "turned away (HTTP 404)",
            ),
            (unclear("HTTP 503: secret"), "no clear answer (HTTP 503)"),
            (unclear("code `secret`"), "no clear answer"),
            (unclear("transport error: HTTP "), "no clear answer"),
            (unsent("secret"), "not sent"),
            (
                unsent("not sent: sign-in needed: secret"),
                "not sent, sign-in needed",
            ),
            (
                RedeemOutcome::Rejected {
                    reason: "secret".into(),
                },
                "turned down",
            ),
            (
                RedeemOutcome::Redeemed {
                    detail: "secret".into(),
                },
                "went through",
            ),
        ] {
            assert_eq!(in_short(&outcome), want);
        }
    }

    /// Answers each call with the next outcome, and notes the request ids.
    struct Scripted {
        outcomes: parking_lot::Mutex<Vec<RedeemOutcome>>,
        ids: parking_lot::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl GrantRedeemer for Scripted {
        async fn redeem(&self, _: &AccountConfig, _: &BankedGrant, id: &str) -> RedeemOutcome {
            self.ids.lock().push(id.into());
            self.outcomes.lock().remove(0)
        }
    }

    /// Two processes claim a row before either sends anything. The first gets
    /// no clear answer, and the second, which knew of no earlier try when it
    /// claimed the row, changes nothing: the first one is not forgotten.
    #[tokio::test]
    async fn a_row_claimed_twice_keeps_the_unclear_try() {
        let account = AccountConfig {
            id: "a".into(),
            provider: SubscriptionProvider::Codex,
            label: String::new(),
            enabled: true,
            http_oauth_enabled: false,
            plan_tier: String::new(),
            priority: 0,
            weight: 1,
        };
        let grant = BankedGrant {
            id: "a:g".into(),
            account_id: "a".into(),
            provider: SubscriptionProvider::Codex,
            label: String::new(),
            scope: GrantScope::AllModels,
            clears: vec![GrantClears::SevenDay],
            gives_back_weekly: false,
            restarts_week: true,
            requires_limit: false,
            starts_at: None,
            expires_at: None,
            cooldown_until: None,
            usable_now: true,
            paused: false,
            unavailable_reason: None,
            resets_left: 1,
        };
        let reason = || "x".to_string();
        for second in [
            RedeemOutcome::Refused { reason: reason() },
            RedeemOutcome::NotSent { reason: reason() },
        ] {
            let db = Database::open_in_memory().unwrap();
            let (one, two) = (
                RedemptionExecutor::new(db.clone()),
                RedemptionExecutor::new(db.clone()),
            );
            let claim = || db.claim_redemption("a:g", 1, "a", "manual").unwrap();
            let (first_claim, second_claim) = (claim(), claim());
            assert_eq!(second_claim.record().status, RedemptionStatus::Pending);
            let what = format!("{second:?}");
            let r = Scripted {
                outcomes: parking_lot::Mutex::new(vec![
                    RedeemOutcome::Ambiguous { reason: reason() },
                    second,
                    RedeemOutcome::Redeemed { detail: reason() },
                ]),
                ids: Default::default(),
            };
            let first = one
                .redeem_claimed(&account, &grant, "manual", &r, Caller::NOBODY, first_claim)
                .await
                .unwrap()
                .record;
            assert_eq!(first.status, RedemptionStatus::Ambiguous, "{what}");
            let kept = two
                .redeem_claimed(&account, &grant, "manual", &r, Caller::NOBODY, second_claim)
                .await
                .unwrap()
                .record;
            assert_eq!(kept.status, RedemptionStatus::Ambiguous, "{what}");
            let last = LastTry::of(&kept);
            assert_eq!(last.earlier_try_at, Some(first.updated_at), "{what}");
            // The next try is the same request.
            let done = two
                .redeem_claimed(&account, &grant, "manual", &r, Caller::NOBODY, claim())
                .await
                .unwrap()
                .record;
            assert_eq!(done.status, RedemptionStatus::Redeemed, "{what}");
            let ids = r.ids.lock().clone();
            assert!(ids.iter().all(|id| *id == first.request_id), "{ids:?}");
        }
    }
}
