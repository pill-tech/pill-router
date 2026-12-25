//! Background polling loop: refreshes every enabled account's quota buckets and
//! banked grants, persists them, updates account status, then calls the
//! post-poll hook (wired by the server to the reset planner's auto-consume
//! scheduler, which is ON by default).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::FutureExt;
use parking_lot::Mutex;
use pill_router_core::ClientFamily;
use pill_router_core::OutboundClient;
use pill_router_core::config::AccountConfig;
use pill_router_core::events::note_signin_transition;
use pill_router_core::grants::BankedGrant;
use pill_router_core::panics::contain;
use pill_router_core::quota::{
    BucketKind, POLL_CLEAR_MAX_GENERAL_PCT, QuotaBucket, is_plan_not_included,
};
use pill_router_core::routing::{LockKind, ModelPoolRouter, ResetsDropped, account_key};
use pill_router_core::usage::{ErrorEvent, ErrorProvenance};
use pill_router_core::usage_study::{QuotaSample, QuotaSource};
use pill_router_core::{
    ConfigStore, CoreResult, CredentialRefresher, Database, OAuthCredential, SubscriptionProvider,
    Vault,
};
use serde::{Deserialize, Serialize};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::antigravity::{ANTIGRAVITY_PROBE_CONCURRENCY, is_gemini_family};
use super::{
    AnthropicPoller, AntigravityPoller, GrantsRead, META_ORG_REF, META_PLAN_DETAILS, MusePoller,
    OpenAiPoller, PollError, PollResult, PollerRegistry, QuotaPoller,
};
use crate::antigravity_project::{LOCK_REASON_NO_PROJECT, META_PROJECT_ID, NO_PROJECT_PROBLEM};

/// Default per-account poll budget: one slow upstream cannot stall a pass.
/// Also how long the grant check before a repeated reset may take
/// ([`PollerLoop::refresh_grant`]).
pub const DEFAULT_POLL_TIMEOUT: Duration = pill_router_core::grants::GRANT_CHECK_MAX;
/// Least per-account budget for Antigravity: it may renew the token, query
/// the Cloud Code quota summary (renewing once more after a 401) and, when
/// that gives nothing, fall back to an ACP probe that may cold-start the
/// server (up to [`super::antigravity::ANTIGRAVITY_PROBE_TIMEOUT`]). The
/// budget starts only once the account holds a probe slot, so accounts queued
/// behind others never burn it while waiting.
pub const ANTIGRAVITY_POLL_TIMEOUT: Duration = Duration::from_secs(120);
use crate::error::{AccountWork, AcpError, AcpResult};
use crate::removal::{configured, unless_removed};

/// What an account shows when its poll panicked. Fixed: the panic's own text
/// can quote a provider's reply, so it is dropped.
const POLL_PANICKED: &str = "quota poll ended unexpectedly";

/// Called after every polling pass.
#[async_trait]
pub trait PostPollHook: Send + Sync {
    async fn after_poll(&self);
}

/// Serializable per-account health (no credentials).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountHealth {
    pub account_id: String,
    pub provider: SubscriptionProvider,
    /// `active`, `needs_signin`, `validation_required`, `error`, `disabled`.
    pub status: String,
    pub needs_signin: bool,
    pub validation_required: bool,
    pub buckets: Vec<QuotaBucket>,
    pub grants: usize,
    pub plan_tier: Option<String>,
    pub error: Option<String>,
    pub checked_at: DateTime<Utc>,
}

/// Locks whose reason starts with this were installed by the grant broker.
/// Most belong to the grant lifecycle (sign-in, token, project setup, a
/// rate limit), not to a quota window, so a clean quota poll never
/// clears them. The one exception is [`LOCK_REASON_GRANT_QUOTA_EXHAUSTED`].
const GRANT_LOCK_REASON_PREFIX: &str = "grant:";

/// Lock reason the grant broker installs (as an account-wide hard lock) for
/// `quota_exhausted` feedback, optionally followed by `": <detail>"`. It is
/// the only `grant:` lock a clean quota poll may clear: the poll is the
/// authoritative word on the account's quota, and the feedback may have been
/// misattributed or outlived an early reset.
pub const LOCK_REASON_GRANT_QUOTA_EXHAUSTED: &str = "grant:quota_exhausted";

/// How long after a [`LOCK_REASON_GRANT_QUOTA_EXHAUSTED`] lock's latest
/// rejection (its `rejected_at`: each new rejection merged into the lock
/// moves it forward and restarts the wait) a poll must have been sent before
/// it may clear the lock. The quota summary can lag a fresh, genuine
/// exhaustion by a few seconds; the next regular poll still heals a stale
/// lock. A poll that carries a plan exclusion waits the longer
/// [`PLAN_EXCLUDED_HEAL_WAIT_SECS`] instead.
pub const GRANT_QUOTA_SETTLE_SECS: i64 = 60;

/// How long after an account-wide quota lock's latest rejection (its
/// `rejected_at`) a poll carrying a plan exclusion
/// ([`is_plan_not_included`], a Google Workspace plan's third-party models)
/// must have been sent before it may clear the lock, whatever the quota
/// lock's reason: one 5h window. The Gemini windows Google reports for such
/// a plan are not proven to match the limit its requests hit, so an account
/// refused while its windows still show headroom would otherwise be freed
/// and refused again on every poll. This caps it at one heal per account per
/// 5h; requests already under way together when it is freed may each still
/// be refused.
pub const PLAN_EXCLUDED_HEAL_WAIT_SECS: i64 = 5 * 60 * 60;

/// How long the banked resets last known are kept while the provider does not
/// say which there are ([`GrantsRead::Unknown`]).
const KEPT_GRANTS_MAX_HOURS: i64 = 24;

/// Whether `reason` is a [`LOCK_REASON_GRANT_QUOTA_EXHAUSTED`] lock reason:
/// exactly the reason, or the reason followed by `": <detail>"`.
pub fn is_grant_quota_exhausted_lock(reason: &str) -> bool {
    reason
        .strip_prefix(LOCK_REASON_GRANT_QUOTA_EXHAUSTED)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

/// Apply a poll result to the live quota graph and the database. Returns the account status.
///
/// Without the poll's start time, a stale account-wide quota lock is never
/// cleared and its windows count as asked for now; see
/// [`apply_poll_result_at`]. Every poll the router itself makes knows its
/// start time.
pub fn apply_poll_result(
    pool: &ModelPoolRouter,
    db: &Database,
    account: &AccountConfig,
    r: &PollResult,
) -> CoreResult<String> {
    apply_poll_result_at(pool, db, account, r, None)
}

/// [`apply_poll_result`] for a poll sent at `poll_started_at`. Its windows
/// count as asked for then, live and stored: numbers sent for before a
/// banked reset ended never pass for a reading after it, and never replace a
/// window read by a request sent later, nor bring back one that a poll sent
/// later no longer reported ([`pill_router_core::quota::AccountQuota::take_poll`]).
///
/// An active poll that answered cleanly (no sign-in, validation or other
/// problem) is ground truth about the account's quota: when it reports at
/// least one headroom window and every one of them (`five_hour`,
/// `seven_day`, `spend_cap`, and Antigravity's per-family
/// `family_five_hour` / `family_seven_day`) is eligible and below
/// [`POLL_CLEAR_MAX_GENERAL_PCT`], an account-wide hard lock last rejected at
/// or before `poll_started_at` is cleared. An Antigravity account also needs
/// at least one Gemini family window (`gemini` or `gemini_argon`) among
/// them: a poll that left Gemini out (the summary hid it and the probe could
/// not fill it) says nothing about the family most locks are for. A grant
/// broker [`LOCK_REASON_GRANT_QUOTA_EXHAUSTED`] lock clears only when its
/// latest rejection was at least [`GRANT_QUOTA_SETTLE_SECS`] before
/// `poll_started_at`.
///
/// The marker of a family the account's plan excludes
/// ([`is_plan_not_included`], on every Google Workspace poll) is not a
/// window that ran out, so it never keeps a lock by itself. A poll carrying
/// one is held to more: any quota lock's latest rejection must be at least
/// [`PLAN_EXCLUDED_HEAL_WAIT_SECS`] before `poll_started_at`, and its Gemini
/// windows must have been read by this poll (one listed in
/// [`PollResult::carried`] may predate the limit) and not be a week nobody
/// has started.
///
/// Scoped buckets the poll reports exhausted keep their models off the
/// account on their own. A lock installed after the poll was sent, a
/// transient lock (and its streak), a missing-project lock and every other
/// grant lifecycle lock (`grant:` sign-in, token, unauthorized, rate limit)
/// are never cleared here.
pub fn apply_poll_result_at(
    pool: &ModelPoolRouter,
    db: &Database,
    account: &AccountConfig,
    r: &PollResult,
    poll_started_at: Option<DateTime<Utc>>,
) -> CoreResult<String> {
    let now = pool.now();
    // A paid plan read (or the pending window over) ends a just-signed-in
    // Workspace account's pending plan.
    crate::account_identity::settle_workspace_tier_pending(
        db,
        &account.id,
        r.plan_tier.as_deref(),
        now,
    )?;
    if let Some(org) = r
        .org_ref
        .as_deref()
        .map(str::trim)
        .filter(|o| !o.is_empty())
    {
        db.set_account_meta(&account.id, META_ORG_REF, org)?;
        pool.orgs().set(&account.id, org);
    }
    let has_project = r
        .project_id
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty());
    if let Some(p) = r
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        if db.account_meta(&account.id, META_PROJECT_ID)?.as_deref() != Some(p) {
            db.set_account_meta(&account.id, META_PROJECT_ID, p)?;
        }
        // The project is known now: a grant lock for its absence is over.
        if !r.needs_signin {
            let key = account_key(&account.id);
            if pool
                .locks()
                .get(&key, now)
                .is_some_and(|l| l.reason.starts_with(LOCK_REASON_NO_PROJECT))
            {
                pool.locks().clear(&key);
            }
        }
    }
    // Verification seen live (a streamed banner or grant feedback) outlasts
    // polls that see nothing wrong: `loadCodeAssist` cannot see that
    // challenge. Only a sign-in or other recovery lifts it (see
    // [`crate::validation`]).
    let latched = crate::validation::validation_latched_at(db, &account.id)?.is_some();
    let validation_required = r.validation_required || latched;
    let status = if r.needs_signin {
        "needs_signin"
    } else if validation_required {
        "validation_required"
    } else if r.problem.is_some() {
        // The poll answered, but something keeps the account from working.
        "error"
    } else {
        "active"
    };
    if r.needs_signin {
        // Keep the last known buckets but stop routing to the account.
        pool.quotas()
            .update(&account.id, account.provider, now, |q| {
                q.needs_signin = true;
                q.mark_polled(now);
            });
    } else if r.passive {
        // No live quota source: keep harness-observed buckets, refresh flags only.
        let blocked = pool
            .quotas()
            .get(&account.id)
            .is_some_and(|q| q.needs_signin);
        // A block set only because Google had no project ends once a poll
        // finds it (the DB is read only here, for a blocked account).
        let still_blocked = blocked && !(has_project && no_project_block(db, account)?);
        pool.quotas()
            .update(&account.id, account.provider, now, |q| {
                q.needs_signin = still_blocked;
                q.validation_required = validation_required;
                q.mark_polled(now);
            });
        if still_blocked {
            // A passive poll cannot tell whether a rejected credential works
            // again: keep the account out of routing (and its DB status and
            // last error) until a sign-in clears the flag.
            db.ensure_account(&account.id, account.provider, &account.label)?;
            let prior = db.set_account_status_keeping_error(&account.id, "needs_signin")?;
            note_signin_transition(db, &account.id, Some(&prior), "needs_signin", now);
            return Ok("needs_signin".to_string());
        }
    } else {
        let sent_at = poll_started_at.map_or(now, |t| t.min(now));
        let newest = pool
            .quotas()
            .update(&account.id, account.provider, now, |q| {
                q.provider = account.provider;
                q.validation_required = validation_required;
                q.needs_signin = false;
                q.mark_polled(now);
                q.take_poll(r.buckets.clone(), sent_at, now)
            });
        db.save_poll_buckets(&account.id, &r.buckets, sent_at, now, newest)?;
        match r.grants_read {
            GrantsRead::Unknown => keep_known_grants(pool, db, account, now)?,
            GrantsRead::Missing => drop_unlisted_grants(pool, db, account, now)?,
            GrantsRead::Unproven => store_unproven_grants(pool, db, account, r, now)?,
            GrantsRead::Listed => {
                db.save_grants(&account.id, &r.grants)?;
                pool.reset_lists().loaded(&account.id);
            }
        }
        record_quota_history(db, account, r, now);
        if let Some(started) =
            poll_started_at.filter(|_| !validation_required && r.problem.is_none())
        {
            clear_stale_quota_lock(pool, account, r, started, now);
        }
    }
    db.ensure_account(&account.id, account.provider, &account.label)?;
    // Plan details are display only: stored as the poll read them (written
    // only when they changed), after the quota, and never failing the poll.
    if let Some(d) = &r.plan_details {
        store_plan_details(db, &account.id, d);
    }
    // A sign-in block caused by a rejected token renewal keeps saying why.
    let why = if r.needs_signin {
        db.account_meta(&account.id, crate::credentials::META_RENEWAL_REJECTED)?
            .or_else(|| r.problem.clone())
    } else if latched && !r.validation_required {
        // The poll saw nothing wrong: keep saying why the account is out.
        r.problem
            .clone()
            .or_else(|| Some(crate::protocol::HARNESS_VALIDATION_SUMMARY.to_string()))
    } else {
        r.problem.clone()
    };
    // The status this replaced, read under the same lock as the write: only
    // a change into needing sign-in is reported, whichever writer made it
    // (a rejected refresh during this poll already did, and logged it).
    let prior = db.set_account_status(&account.id, status, why.as_deref())?;
    note_signin_transition(db, &account.id, Some(&prior), status, now);
    Ok(status.to_string())
}

/// A poll could not tell which banked resets `account` has. Unknown is not
/// none, so the ones last known stay, but no longer than
/// [`KEPT_GRANTS_MAX_HOURS`] of that without a break: the account may have
/// none any more, and a try on one that is gone can make the provider's whole
/// endpoint look missing.
fn keep_known_grants(
    pool: &ModelPoolRouter,
    db: &Database,
    account: &AccountConfig,
    now: DateTime<Utc>,
) -> CoreResult<()> {
    let since = pool.reset_lists().failed(&account.id, now);
    if now - since < chrono::Duration::hours(KEPT_GRANTS_MAX_HOURS) {
        return Ok(());
    }
    if db.count_grants(&account.id)? > 0 {
        let kept = unexpired_grants(db, account, now).len();
        db.save_grants(&account.id, &[])?;
        if kept > 0 {
            tracing::warn!(
                account_id = %account.id,
                kept,
                %since,
                "the provider has not said which banked resets there are for {KEPT_GRANTS_MAX_HOURS} hours; dropped the ones last known"
            );
        }
    }
    Ok(())
}

/// The stored resets of `account` whose loss is worth a log line: one that
/// expired is gone anyway. Only for that line, so failing to read them does
/// not fail the poll.
fn unexpired_grants(db: &Database, account: &AccountConfig, now: DateTime<Utc>) -> Vec<String> {
    db.unexpired_grant_ids(&account.id, now).unwrap_or_default()
}

/// A poll answered without a list of banked resets: `account` counts as having
/// none. It may simply be how the provider says so, and keeping a reset that
/// is gone could make the router try it: a 404 on that would stop every Claude
/// reset for [`super::REDEEM_UNAVAILABLE_COOLDOWN`]. Logged when it drops any
/// that had not expired, to show how often that happens.
fn drop_unlisted_grants(
    pool: &ModelPoolRouter,
    db: &Database,
    account: &AccountConfig,
    now: DateTime<Utc>,
) -> CoreResult<()> {
    let dropped = unexpired_grants(db, account, now).len();
    db.save_grants(&account.id, &[])?;
    pool.reset_lists().loaded(&account.id);
    let log = pool.reset_lists();
    if dropped > 0 && log.drop_log_due(&account.id, ResetsDropped::NoList, now) {
        tracing::warn!(
            account_id = %account.id,
            dropped,
            "the usage answer had no list of banked resets; dropped the ones last known"
        );
    }
    Ok(())
}

/// A poll listed the banked resets of `account`, but the list proves nothing
/// ([`GrantsRead::Unproven`]). It is stored all the same; logged when it drops
/// any that it does not list and that had not expired, as nothing says that
/// they were used.
fn store_unproven_grants(
    pool: &ModelPoolRouter,
    db: &Database,
    account: &AccountConfig,
    r: &PollResult,
    now: DateTime<Utc>,
) -> CoreResult<()> {
    let known = unexpired_grants(db, account, now);
    let unlisted = known.iter().filter(|id| !r.listed_counts.contains_key(*id));
    let dropped = unlisted.count();
    db.save_grants(&account.id, &r.grants)?;
    pool.reset_lists().loaded(&account.id);
    let log = pool.reset_lists();
    if dropped > 0 && log.drop_log_due(&account.id, ResetsDropped::NotListed, now) {
        tracing::warn!(
            account_id = %account.id,
            dropped,
            "the list of banked resets may be incomplete; dropped the ones last known that it does not list"
        );
    }
    Ok(())
}

/// Record an active poll's readings in the usage study's quota history:
/// every routed window the poll read (as `summary`, or `probe` when a
/// harness probe read them; windows carried over from an earlier poll are
/// skipped) and every per-model window the provider reported. Only changes and
/// hourly heartbeats are written; a failure is logged, never returned (the
/// history is observational and never steers routing).
fn record_quota_history(
    db: &Database,
    account: &AccountConfig,
    r: &PollResult,
    now: DateTime<Utc>,
) {
    let source = r.quota_source.unwrap_or(QuotaSource::Summary);
    let samples: Vec<QuotaSample> = r
        .buckets
        .iter()
        .filter(|b| !r.carried.contains(&b.key.to_string()))
        .map(|b| QuotaSample::from_bucket(b, source))
        .chain(r.quota_samples.iter().cloned())
        .collect();
    if samples.is_empty() {
        return;
    }
    let plan_tier = r
        .plan_tier
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .or_else(|| Some(account.plan_tier.trim()).filter(|p| !p.is_empty()));
    if let Err(e) = db.record_quota_samples(
        &account.id,
        account.provider.as_str(),
        plan_tier,
        &samples,
        now,
    ) {
        tracing::warn!(account = %account.id, error = %e, "usage study: quota history not written");
    }
}

/// Store `d` as the account's plan details when they changed; a failure is
/// logged, never returned (they are display only).
fn store_plan_details(db: &Database, account_id: &str, d: &super::PlanDetails) {
    let json = match serde_json::to_string(d) {
        Ok(j) => j,
        Err(e) => {
            tracing::debug!(account = %account_id, error = %e, "antigravity plan details could not be encoded");
            return;
        }
    };
    let res = match db.account_meta(account_id, META_PLAN_DETAILS) {
        Ok(cur) if cur.as_deref() == Some(json.as_str()) => Ok(()),
        Ok(_) => db.set_account_meta(account_id, META_PLAN_DETAILS, &json),
        Err(e) => Err(e),
    };
    if let Err(e) = res {
        tracing::warn!(account = %account_id, error = %e, "antigravity plan details were not stored");
    }
}

/// Clear `account`'s account-wide hard lock when a poll sent at `started`
/// (after the lock's latest rejection, and for a grant broker quota lock at
/// least [`GRANT_QUOTA_SETTLE_SECS`] after) reports at least one headroom
/// window (for Antigravity, at least one Gemini family window) and every one
/// eligible and below [`POLL_CLEAR_MAX_GENERAL_PCT`]. Plan exclusion markers
/// are no headroom window; a poll carrying one must have been sent at least
/// [`PLAN_EXCLUDED_HEAL_WAIT_SECS`] after the rejection and have read its
/// Gemini windows itself. See [`apply_poll_result_at`].
fn clear_stale_quota_lock(
    pool: &ModelPoolRouter,
    account: &AccountConfig,
    r: &PollResult,
    started: DateTime<Utc>,
    now: DateTime<Utc>,
) {
    let key = account_key(&account.id);
    let Some(lock) = pool.locks().get(&key, now) else {
        return;
    };
    if lock.kind != LockKind::Hard || lock.reason.starts_with(LOCK_REASON_NO_PROJECT) {
        return;
    }
    // Only quota locks heal from a poll; of the grant broker's locks, that is
    // `quota_exhausted` alone, and only once it has settled.
    let grant_quota_lock = is_grant_quota_exhausted_lock(&lock.reason);
    if !grant_quota_lock && lock.reason.starts_with(GRANT_LOCK_REASON_PREFIX) {
        return;
    }
    let plan_excludes = r.buckets.iter().any(is_plan_not_included);
    let wait_secs = if plan_excludes {
        PLAN_EXCLUDED_HEAL_WAIT_SECS
    } else if grant_quota_lock {
        GRANT_QUOTA_SETTLE_SECS
    } else {
        0
    };
    let clear_cutoff = started - chrono::Duration::seconds(wait_secs);
    if lock.rejected_at > clear_cutoff {
        return;
    }
    // A family the plan excludes is no window: its marker is always full and
    // says nothing about the limit the request hit.
    let windows: Vec<&QuotaBucket> = r
        .buckets
        .iter()
        .filter(|b| !is_plan_not_included(b))
        .filter(|b| {
            matches!(
                b.key.kind,
                BucketKind::FiveHour
                    | BucketKind::SevenDay
                    | BucketKind::SpendCap
                    | BucketKind::FamilyFiveHour
                    | BucketKind::FamilySevenDay
            )
        })
        .collect();
    // An Antigravity poll without a Gemini family window cannot vouch for
    // Gemini, which most of its locks are for.
    let covers_gemini = account.provider != SubscriptionProvider::Antigravity
        || windows
            .iter()
            .any(|b| is_gemini_family(b.key.scope.as_deref()));
    // On a plan with an exclusion, a Gemini window kept from an earlier poll
    // may have been read before the limit was hit: it proves nothing.
    if plan_excludes
        && windows.iter().any(|b| {
            is_gemini_family(b.key.scope.as_deref()) && r.carried.contains(&b.key.to_string())
        })
    {
        return;
    }
    // A grant broker quota lock on Antigravity, or any quota lock of an
    // account whose plan excludes a family, is never vouched for by a Gemini
    // week that has not started: a weekly-only window at 0% whose
    // reset floats a full week ahead is what Google shows for quota that
    // does not meter this plan (the Starter Quota of a Workspace account),
    // never proof that the limit the request hit has lifted.
    if account.provider == SubscriptionProvider::Antigravity
        && (grant_quota_lock || plan_excludes)
        && only_unstarted_weekly_gemini(&windows, now)
    {
        return;
    }
    let healthy = !windows.is_empty()
        && covers_gemini
        && windows
            .iter()
            .all(|b| b.eligible && b.used_pct < POLL_CLEAR_MAX_GENERAL_PCT);
    if !healthy {
        return;
    }
    // The cutoff is checked again under the lock table's write lock, so a
    // lock installed since the read above is never cleared.
    if pool.clear_hard_lock(&key, clear_cutoff) {
        let pct = |kind: BucketKind| {
            windows
                .iter()
                .find(|b| b.key.kind == kind && b.key.scope.is_none())
                .map(|b| b.used_pct)
        };
        let max_used_pct = windows.iter().map(|b| b.used_pct).fold(0.0_f64, f64::max);
        tracing::info!(
            account = %account.id,
            five_hour_pct = ?pct(BucketKind::FiveHour),
            seven_day_pct = ?pct(BucketKind::SevenDay),
            max_used_pct,
            lock_reason = %lock.reason,
            locked_at = %lock.rejected_at,
            locked_until = %lock.until,
            "quota poll shows headroom; cleared the stale account-wide quota lock"
        );
    }
}

/// How close to a full week ahead (in hours) a weekly reset must float for
/// its window to count as not started (a fresh window resets a week after
/// it starts).
pub(super) const UNSTARTED_WEEK_MIN_AHEAD_HOURS: i64 = 7 * 24 - 1;

/// Whether every Gemini window in `windows` is a weekly-only window (no 5h
/// window for its family) at 0% used whose reset is a full week ahead, or
/// none: a week nobody has started. `false` without any Gemini window.
fn only_unstarted_weekly_gemini(windows: &[&QuotaBucket], now: DateTime<Utc>) -> bool {
    let gemini: Vec<&&QuotaBucket> = windows
        .iter()
        .filter(|b| is_gemini_family(b.key.scope.as_deref()))
        .collect();
    !gemini.is_empty()
        && gemini.iter().all(|b| {
            b.key.kind == BucketKind::FamilySevenDay
                && !windows
                    .iter()
                    .any(|o| o.key.kind == BucketKind::FamilyFiveHour && o.key.scope == b.key.scope)
                && b.used_pct <= 0.0
                && b.resets_at.is_none_or(|r| {
                    r >= now + chrono::Duration::hours(UNSTARTED_WEEK_MIN_AHEAD_HOURS)
                })
        })
}

/// Whether the account's sign-in block was set only because Google had no
/// Cloud Code project for it (never one for a rejected credential, which
/// keeps its own reason): a poll that finds the project lifts it.
fn no_project_block(db: &Database, account: &AccountConfig) -> CoreResult<bool> {
    Ok(db
        .get_account(&account.id)?
        .and_then(|a| a.last_error)
        .as_deref()
        == Some(NO_PROJECT_PROBLEM)
        && db
            .account_meta(&account.id, crate::credentials::META_RENEWAL_REJECTED)?
            .is_none())
}

/// Record what a poll of `account` brought, unless the account has left the
/// config meanwhile: then nothing is written, and this is `None`. `record`
/// gets `account` with the label it has now: a rename made during the poll
/// must not be overwritten by the snapshot taken when it started.
///
/// Both happen in one step ([`unless_removed`]), so `record` must not call
/// [`credential_writes`](crate::credentials::credential_writes) itself.
pub(crate) fn record_unless_removed<T>(
    config: &ConfigStore,
    account: &AccountConfig,
    record: impl FnOnce(&AccountConfig) -> T,
) -> Option<T> {
    unless_removed(config, &account.id, |now| {
        let mut live = account.clone();
        live.label.clone_from(&now.label);
        record(&live)
    })
}

/// Why nothing of a poll was recorded ([`record_unless_removed`]).
pub(crate) fn removed_during_poll(account_id: &str) -> String {
    format!("account `{account_id}` was removed during its poll")
}

/// The trimmed plan tier a poll reported, when it is non-empty and differs
/// from what `account` has configured. A poll that could not read the plan
/// (`None` or blank) never clears a known one.
pub(crate) fn plan_tier_change(account: &AccountConfig, polled: Option<&str>) -> Option<String> {
    let p = polled.map(str::trim).filter(|p| !p.is_empty())?;
    (account.plan_tier != p).then(|| p.to_string())
}

/// Write polled plan tiers back to the config in one update. Entries that are
/// already current (or whose account was removed meanwhile) are skipped, and
/// nothing is written when no entry changes anything.
pub(crate) fn persist_plan_tiers(config: &ConfigStore, polled: Vec<(String, String)>) {
    let cfg = config.current();
    let changes: Vec<(String, String)> = polled
        .into_iter()
        .filter_map(|(id, p)| {
            let account = cfg.account(&id)?;
            plan_tier_change(account, Some(&p)).map(|p| (id, p))
        })
        .collect();
    if changes.is_empty() {
        return;
    }
    let res = config.update(|c| {
        for (id, p) in &changes {
            if let Some(a) = c.accounts.iter_mut().find(|a| &a.id == id) {
                a.plan_tier.clone_from(p);
            }
        }
        Ok(())
    });
    if let Err(e) = res {
        tracing::warn!(error = %e, "could not persist polled plan tiers");
    }
}

/// Fill every blank configured plan tier from the plan the account's stored
/// credential recorded at sign-in or token refresh. The poller only reaches
/// enabled accounts whose polls succeed, so a disabled account, one that
/// needs sign-in, or any account while `pollers.enabled` is off would
/// otherwise list a blank plan for good. A plan set meanwhile (by a poll or
/// by hand) is never overwritten, and a credential that cannot be read is
/// skipped. Writes the config at most once; returns how many were filled.
pub fn backfill_plan_tiers_from_vault(config: &ConfigStore, db: &Database, vault: &Vault) -> usize {
    let found: Vec<(String, String)> = config
        .current()
        .accounts
        .iter()
        .filter(|a| a.plan_tier.trim().is_empty())
        .filter_map(|a| {
            let cred = match crate::credentials::load_vault_credential(db, vault, a.provider, &a.id)
            {
                Ok(c) => c?,
                Err(e) => {
                    tracing::debug!(account = %a.id, error = %e, "plan backfill: credential unreadable");
                    return None;
                }
            };
            let plan = cred.plan_tier?.trim().to_string();
            (!plan.is_empty()).then(|| (a.id.clone(), plan))
        })
        .collect();
    if found.is_empty() {
        return 0;
    }
    let mut filled = 0;
    let res = config.update(|c| {
        for (id, plan) in &found {
            if let Some(a) = c
                .accounts
                .iter_mut()
                .find(|a| &a.id == id && a.plan_tier.trim().is_empty())
            {
                a.plan_tier.clone_from(plan);
                filled += 1;
            }
        }
        Ok(())
    });
    match res {
        Ok(_) => filled,
        Err(e) => {
            tracing::warn!(error = %e, "could not backfill plan tiers from stored credentials");
            0
        }
    }
}

/// Fill the stored email of every account that has none from what its stored
/// credential already says: the credential's own email, its OIDC id-token
/// `email` claim, or an `account_ref` that is an email address. Makes no
/// network call. A credential that cannot be read is skipped. Returns how
/// many were filled.
pub fn backfill_emails_from_vault(config: &ConfigStore, db: &Database, vault: &Vault) -> usize {
    use crate::account_identity::{META_EMAIL, clean_email};
    let mut filled = 0;
    for a in &config.current().accounts {
        if db.account_meta(&a.id, META_EMAIL).ok().flatten().is_some() {
            continue;
        }
        let cred = match crate::credentials::load_vault_credential(db, vault, a.provider, &a.id) {
            Ok(Some(c)) => c,
            Ok(None) => continue,
            Err(e) => {
                tracing::debug!(account = %a.id, error = %e, "email backfill: credential unreadable");
                continue;
            }
        };
        let email = cred
            .email
            .as_deref()
            .and_then(clean_email)
            .or_else(|| {
                cred.id_token
                    .as_ref()
                    .and_then(|t| crate::signin::id_token_claim(t.expose(), "email"))
                    .and_then(|e| clean_email(&e))
            })
            .or_else(|| cred.account_ref.as_deref().and_then(clean_email));
        let Some(email) = email else { continue };
        match db.set_account_meta(&a.id, META_EMAIL, &email) {
            Ok(()) => filled += 1,
            Err(e) => {
                tracing::debug!(account = %a.id, error = %e, "email backfill: could not store it");
            }
        }
    }
    filled
}

pub struct PollerLoop {
    config: ConfigStore,
    pool: Arc<ModelPoolRouter>,
    db: Database,
    vault: Arc<Vault>,
    pollers: PollerRegistry,
    hook: Mutex<Option<Arc<dyn PostPollHook>>>,
    refresher: Mutex<Option<Arc<dyn CredentialRefresher>>>,
    poll_timeout: Mutex<Duration>,
    /// Least budget of one Antigravity account ([`ANTIGRAVITY_POLL_TIMEOUT`]).
    antigravity_timeout: Mutex<Duration>,
    /// Antigravity probe slots. An account takes one before its budget
    /// starts, so a pass with more accounts than slots queues them instead of
    /// timing them out. The poller keeps its own slots as a safety net for
    /// direct callers; both have the same capacity, so this never deadlocks.
    antigravity_slots: Arc<tokio::sync::Semaphore>,
}

impl PollerLoop {
    pub fn new(
        config: ConfigStore,
        pool: Arc<ModelPoolRouter>,
        db: Database,
        vault: Arc<Vault>,
        pollers: PollerRegistry,
    ) -> Self {
        Self {
            config,
            pool,
            db,
            vault,
            pollers,
            hook: Mutex::new(None),
            refresher: Mutex::new(None),
            poll_timeout: Mutex::new(DEFAULT_POLL_TIMEOUT),
            antigravity_timeout: Mutex::new(ANTIGRAVITY_POLL_TIMEOUT),
            antigravity_slots: Arc::new(tokio::sync::Semaphore::new(ANTIGRAVITY_PROBE_CONCURRENCY)),
        }
    }

    /// Refresh expiring credentials (and retry once after a 401) through `refresher`.
    pub fn set_refresher(&self, refresher: Arc<dyn CredentialRefresher>) {
        *self.refresher.lock() = Some(refresher);
    }

    /// Per-account poll budget (default [`DEFAULT_POLL_TIMEOUT`]).
    pub fn set_poll_timeout(&self, timeout: Duration) {
        *self.poll_timeout.lock() = timeout;
    }

    /// Least per-account budget for Antigravity (default
    /// [`ANTIGRAVITY_POLL_TIMEOUT`]; tests shorten it).
    pub fn set_antigravity_poll_timeout(&self, timeout: Duration) {
        *self.antigravity_timeout.lock() = timeout;
    }

    /// The budget for one account of `provider`: Antigravity gets at least
    /// its own budget for the ACP probe.
    fn timeout_for(&self, provider: SubscriptionProvider) -> Duration {
        let t = *self.poll_timeout.lock();
        match provider {
            SubscriptionProvider::Antigravity => t.max(*self.antigravity_timeout.lock()),
            _ => t,
        }
    }

    /// A probe slot for an Antigravity account (`None` for other providers),
    /// taken before the account's poll budget starts.
    async fn probe_slot(
        &self,
        provider: SubscriptionProvider,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        if provider != SubscriptionProvider::Antigravity {
            return None;
        }
        self.antigravity_slots.clone().acquire_owned().await.ok()
    }

    /// The standard pollers for all four providers. `db` and `vault` let the
    /// Antigravity poller renew an expiring token before its ACP probe.
    pub fn default_pollers(
        config: &ConfigStore,
        data_dir: &Path,
        http: OutboundClient,
        db: &Database,
        vault: &Arc<Vault>,
    ) -> PollerRegistry {
        let mut reg: PollerRegistry = PollerRegistry::new();
        reg.insert(
            SubscriptionProvider::ClaudeCode,
            Arc::new(AnthropicPoller::new(http.clone(), config.clone())),
        );
        reg.insert(
            SubscriptionProvider::Codex,
            Arc::new(OpenAiPoller::new(http.clone(), config.clone())),
        );
        reg.insert(
            SubscriptionProvider::Antigravity,
            Arc::new(
                AntigravityPoller::new(config.clone(), data_dir).with_token_renewal(
                    db.clone(),
                    vault.clone(),
                    http,
                ),
            ),
        );
        reg.insert(
            SubscriptionProvider::Muse,
            Arc::new(MusePoller::new(config.clone(), db.clone(), data_dir)),
        );
        reg
    }

    pub fn set_hook(&self, hook: Arc<dyn PostPollHook>) {
        *self.hook.lock() = Some(hook);
    }

    pub fn poller(&self, provider: SubscriptionProvider) -> Option<Arc<dyn QuotaPoller>> {
        self.pollers.get(&provider).cloned()
    }

    async fn credential(
        &self,
        account: &AccountConfig,
    ) -> Result<Option<OAuthCredential>, PollError> {
        let refresher = self.refresher.lock().clone();
        if let Some(r) = refresher {
            // ACP-only providers never go through the OAuth refresher, and an
            // expired vault timestamp is not a sign-in signal for them.
            if account.provider.supports_http_oauth() {
                match r.fresh(&account.id).await {
                    Ok(c) => return Ok(Some(c)),
                    Err(e) if e.to_string().contains("needs_signin") => return Ok(None),
                    Err(e) => {
                        tracing::debug!(account = %account.id, error = %e, "credential refresh failed; using the stored credential");
                    }
                }
            }
        }
        let secret = self
            .db
            .account_credential_secret(&self.vault, &account.id)
            .map_err(|e| PollError::Other(e.to_string()))?;
        Ok(secret.and_then(|s| OAuthCredential::from_secret(&s).ok()))
    }

    /// A usable credential for `account` (refreshed first when expiring, for
    /// HTTP OAuth providers), as the quota poll uses it. `Ok(None)`: the
    /// account has none or needs to sign in again.
    pub async fn account_credential(
        &self,
        account: &AccountConfig,
    ) -> Result<Option<OAuthCredential>, PollError> {
        self.credential(account).await
    }

    /// The models `account` can use now, asked actively through its
    /// provider's poller ([`QuotaPoller::list_models`]), for the model
    /// catalog. `Ok(None)`: the provider has no poller here or it cannot
    /// list models actively (they only arrive passively); decided before
    /// any credential is read. An Antigravity listing first takes one of
    /// this loop's probe slots, the ones quota polls take (first come first
    /// served): a quota poll may queue behind it, but a poll's budget starts
    /// only once it holds a slot, so the wait never times it out. The
    /// caller's own budget covers this listing's wait. The poller gets the
    /// account's last polled quota, for the plan's exclusions.
    pub async fn list_account_models(
        &self,
        account: &AccountConfig,
    ) -> Result<Option<super::ListedModels>, PollError> {
        let Some(poller) = self.poller(account.provider).filter(|p| p.lists_models()) else {
            return Ok(None);
        };
        let _slot = self.probe_slot(account.provider).await;
        let cred = self.credential(account).await?;
        let quota = self.pool.quotas().get(&account.id);
        poller.list_models(account, cred.as_ref(), quota).await
    }

    /// Record the models a poll listed (Antigravity's `fetchAvailableModels`)
    /// in the catalog for `account`, replacing its earlier poll rows, and the
    /// models its probe's `session/new` offered as passive rows (added or
    /// refreshed only; ids the provider's passive filter rejects are not
    /// stored, but still lift exclusions). A poll that listed none changes nothing. What was
    /// recorded lifts the account's learned exclusions of those models that
    /// predate `poll_started_at`.
    fn record_polled_models(
        &self,
        account: &AccountConfig,
        r: &PollResult,
        poll_started_at: DateTime<Utc>,
    ) {
        let fetched = r.models.as_ref().filter(|m| !m.is_empty());
        if (fetched.is_none() && r.offered_models.is_empty())
            || !self.config.current().catalog.enabled
        {
            return;
        }
        let catalog = self.pool.catalog();
        let kind = pill_router_core::catalog::DiscoveredSourceKind::Subscription;
        let now = self.pool.now();
        let mut recorded: Vec<&str> = Vec::new();
        if let Some(models) = fetched {
            match catalog.replace_discovery(&self.db, kind, &account.id, models.clone(), now) {
                Ok(_) => recorded.extend(models.iter().map(|m| m.model_id.as_str())),
                Err(e) => {
                    tracing::warn!(account = %account.id, error = %e, "could not record polled models")
                }
            }
        }
        let offered: Vec<_> = r
            .offered_models
            .iter()
            .filter(|m| {
                pill_router_core::catalog::passive_model_id_ok(account.provider, &m.model_id)
            })
            .cloned()
            .collect();
        if offered.is_empty() {
            // Nothing to store, but the offer still lifts exclusions.
            recorded.extend(r.offered_models.iter().map(|m| m.model_id.as_str()));
        } else {
            match catalog.upsert_discovery(&self.db, kind, &account.id, offered, now) {
                Ok(_) => recorded.extend(r.offered_models.iter().map(|m| m.model_id.as_str())),
                Err(e) => {
                    tracing::warn!(account = %account.id, error = %e, "could not record the models a probe was offered")
                }
            }
        }
        if !recorded.is_empty() {
            let cfg = self.config.current();
            self.pool
                .lift_listed_exclusions(&cfg, &account.id, recorded, poll_started_at);
        }
    }

    /// Run the provider poller, refreshing and retrying once on a rejected token.
    async fn run_poller(
        &self,
        poller: &Arc<dyn QuotaPoller>,
        account: &AccountConfig,
    ) -> Result<PollResult, PollError> {
        let cred = self.credential(account).await?;
        let r = poller.poll(account, cred.as_ref()).await?;
        if !r.unauthorized {
            return Ok(r);
        }
        let refresher = self.refresher.lock().clone();
        match (refresher, cred) {
            (Some(rf), Some(c)) => {
                match rf
                    .refresh_after_unauthorized(&account.id, c.access_token.expose())
                    .await
                {
                    Ok(fresh) => poller.poll(account, Some(&fresh)).await,
                    Err(_) => Ok(r),
                }
            }
            _ => Ok(r),
        }
    }

    /// Poll one account and return its fresh grants (no post-poll hook). An
    /// error when a grant missing from the poll may still be there
    /// ([`GrantsRead::is_proof`]); the poll is applied. A `resets_left` may be
    /// only assumed: [`Self::refresh_grant`] says whether one was used.
    pub async fn refresh_grants(&self, account_id: &str) -> AcpResult<Vec<BankedGrant>> {
        Ok(self.refresh_listed(account_id).await?.grants)
    }

    /// The grant `grant_id` from [`Self::refresh_grants`], `None` when it is
    /// gone. Used by the redemption executor to reconcile an ambiguous
    /// redemption before retrying it: a grant that is gone, or whose
    /// `resets_left` dropped, was already spent upstream. An error also when
    /// the provider names no whole number for it: its `resets_left` is then
    /// only assumed, and proves no use.
    pub async fn refresh_grant(
        &self,
        account_id: &str,
        grant_id: &str,
    ) -> AcpResult<Option<BankedGrant>> {
        let r = self.refresh_listed(account_id).await?;
        if r.listed_counts.get(grant_id) == Some(&None) {
            return Err(AcpError::Harness(format!(
                "the provider's list does not say how many of a banked reset of `{account_id}` are left"
            )));
        }
        Ok(r.grants.into_iter().find(|g| g.id == grant_id))
    }

    /// Poll one account for a list of its grants that proves which were used.
    /// A panic in the poll or in storing it fails like a poll that times out:
    /// this runs inside a planner pass, which goes on with its other resets.
    async fn refresh_listed(&self, account_id: &str) -> AcpResult<PollResult> {
        let check = AssertUnwindSafe(self.poll_listed(account_id)).catch_unwind();
        // Without the panic's own text, as in POLL_PANICKED.
        check.await.unwrap_or_else(|_| {
            Err(AcpError::Harness(format!(
                "poll of `{account_id}` ended unexpectedly"
            )))
        })
    }

    /// [`Self::refresh_listed`], where a panic is not caught.
    async fn poll_listed(&self, account_id: &str) -> AcpResult<PollResult> {
        let account = self
            .config
            .current()
            .account(account_id)
            .cloned()
            .ok_or_else(|| AcpError::Config(format!("unknown account `{account_id}`")))?;
        let poller = self
            .poller(account.provider)
            .ok_or_else(|| AcpError::Config(format!("no poller for {}", account.provider)))?;
        let timeout = self.timeout_for(account.provider);
        let _slot = self.probe_slot(account.provider).await;
        let poll_started_at = self.pool.now();
        let r = tokio::time::timeout(timeout, self.run_poller(&poller, &account))
            .await
            .map_err(|_| AcpError::Harness(format!("poll of `{account_id}` timed out")))?
            .map_err(|e| AcpError::Harness(e.to_string()))?;
        let removed = || AcpError::removed(account_id, AccountWork::Poll);
        if r.needs_signin || r.passive {
            if !configured(&self.config, account_id) {
                return Err(removed());
            }
            return Err(AcpError::Harness(format!(
                "no live grant state for `{account_id}`"
            )));
        }
        record_unless_removed(&self.config, &account, |live| {
            apply_poll_result_at(&self.pool, &self.db, live, &r, Some(poll_started_at))
        })
        .ok_or_else(removed)??;
        if let Some(p) = plan_tier_change(&account, r.plan_tier.as_deref()) {
            persist_plan_tiers(&self.config, vec![(account.id.clone(), p)]);
        }
        if !r.grants_read.is_proof() {
            return Err(AcpError::Harness(format!(
                "the provider's answer does not prove which banked resets of `{account_id}` were used"
            )));
        }
        Ok(r)
    }

    /// Poll one account and apply the result.
    pub async fn check_account(&self, account: &AccountConfig) -> AccountHealth {
        let now = self.pool.now();
        let mut health = AccountHealth {
            account_id: account.id.clone(),
            provider: account.provider,
            status: "disabled".into(),
            needs_signin: false,
            validation_required: false,
            buckets: Vec::new(),
            grants: 0,
            plan_tier: None,
            error: None,
            checked_at: now,
        };
        if !account.enabled {
            return health;
        }
        let Some(poller) = self.poller(account.provider) else {
            health.status = "error".into();
            health.error = Some(format!("no poller for {}", account.provider));
            return health;
        };
        // Taken before the poll is sent: only locks installed before it can
        // be cleared by what it reports.
        let poll_started_at = self.pool.now();
        let result = self.run_poller(&poller, account).await;
        let recorded = record_unless_removed(&self.config, account, |account| match result {
            Ok(r) => {
                if !r.needs_signin {
                    self.record_polled_models(account, &r, poll_started_at);
                }
                match apply_poll_result_at(&self.pool, &self.db, account, &r, Some(poll_started_at))
                {
                    Ok(status) => {
                        health.needs_signin = r.needs_signin || status == "needs_signin";
                        health.validation_required =
                            r.validation_required || status == "validation_required";
                        health.status = status;
                        health.buckets = r.buckets;
                        health.grants = if r.grants_read == GrantsRead::Unknown {
                            self.db.count_grants(&account.id).unwrap_or(0)
                        } else {
                            r.grants.len()
                        };
                        health.plan_tier = r.plan_tier;
                        health.error = r.problem;
                    }
                    Err(e) => {
                        health.status = "error".into();
                        health.error = Some(e.to_string());
                    }
                }
            }
            Err(e) => {
                let msg = e.to_string();
                let _ = self.db.record_error(&ErrorEvent {
                    ts: Utc::now(),
                    provenance: if e.is_upstream() {
                        ErrorProvenance::Upstream
                    } else {
                        ErrorProvenance::Local
                    },
                    model: None,
                    target: Some(account_key(&account.id)),
                    status: match &e {
                        PollError::Http { status, .. } => Some(*status),
                        _ => None,
                    },
                    kind: "quota_poll".into(),
                    message: msg.clone(),
                    client: Some(ClientFamily::Unknown),
                    session_source: None,
                });
                let _ = self
                    .db
                    .ensure_account(&account.id, account.provider, &account.label);
                let _ = self.db.set_account_check_failed(&account.id, &msg);
                health.status = "error".into();
                health.error = Some(msg);
            }
        });
        if recorded.is_none() {
            health.status = "error".into();
            health.error = Some(removed_during_poll(&account.id));
        }
        health
    }

    /// Poll one account with the per-account budget. An Antigravity account
    /// first waits for a probe slot; its budget starts once it holds one. A
    /// poll that panics fails like one that times out: the other accounts of
    /// the pass are polled all the same.
    async fn check_account_bounded(&self, account: &AccountConfig) -> AccountHealth {
        let timeout = self.timeout_for(account.provider);
        let _slot = if account.enabled {
            self.probe_slot(account.provider).await
        } else {
            None
        };
        let poll = AssertUnwindSafe(self.check_account(account)).catch_unwind();
        let (msg, provenance) = match tokio::time::timeout(timeout, poll).await {
            Ok(Ok(h)) => return h,
            Ok(Err(_)) => (POLL_PANICKED.to_string(), ErrorProvenance::Local),
            Err(_) => (
                format!("quota poll timed out after {}s", timeout.as_secs()),
                ErrorProvenance::Upstream,
            ),
        };
        let recorded = record_unless_removed(&self.config, account, |account| {
            let _ = self.db.record_error(&ErrorEvent {
                ts: Utc::now(),
                provenance,
                model: None,
                target: Some(account_key(&account.id)),
                status: None,
                kind: "quota_poll".into(),
                message: msg.clone(),
                client: Some(ClientFamily::Unknown),
                session_source: None,
            });
            let _ = self.db.set_account_check_failed(&account.id, &msg);
        });
        AccountHealth {
            account_id: account.id.clone(),
            provider: account.provider,
            status: "error".into(),
            needs_signin: false,
            validation_required: false,
            buckets: Vec::new(),
            grants: 0,
            plan_tier: None,
            error: Some(match recorded {
                Some(()) => msg,
                None => removed_during_poll(&account.id),
            }),
            checked_at: self.pool.now(),
        }
    }

    /// Poll one account (`Some(id)`) or every account. The post-poll hook
    /// (reset planner / auto-consume) runs only when `run_hook` is true.
    pub async fn poll_accounts(
        &self,
        account_id: Option<&str>,
        run_hook: bool,
    ) -> Vec<AccountHealth> {
        let cfg = self.config.current();
        let accounts: Vec<AccountConfig> = cfg
            .accounts
            .iter()
            .filter(|a| account_id.is_none_or(|id| a.id == id))
            .cloned()
            .collect();
        let results =
            futures::future::join_all(accounts.iter().map(|a| self.check_account_bounded(a))).await;
        // One config write for the whole pass, however many plans changed.
        let plans = accounts
            .iter()
            .zip(&results)
            .filter_map(|(a, h)| {
                plan_tier_change(a, h.plan_tier.as_deref()).map(|p| (a.id.clone(), p))
            })
            .collect();
        persist_plan_tiers(&self.config, plans);
        if run_hook {
            let hook = self.hook.lock().clone();
            if let Some(h) = hook {
                h.after_poll().await;
            }
        }
        results
    }

    /// Poll one account (`Some(id)`) or every account, then run the hook.
    /// This is the background loop's pass.
    pub async fn poll_now(&self, account_id: Option<&str>) -> Vec<AccountHealth> {
        self.poll_accounts(account_id, true).await
    }

    /// Live probe of one account. Never triggers the post-poll hook, so a
    /// health check cannot silently start auto-consume.
    pub async fn account_health_check(&self, account_id: &str) -> AcpResult<AccountHealth> {
        let unknown = || AcpError::Config(format!("unknown account `{account_id}`"));
        if !configured(&self.config, account_id) {
            return Err(unknown());
        }
        // None is polled if the account is removed right after that look.
        let polled = self.poll_accounts(Some(account_id), false).await;
        polled.into_iter().next().ok_or_else(unknown)
    }

    /// Run until `shutdown` flips to `true`, polling every `pollers.interval_secs`.
    /// A pass that panics (the post-poll hook, for one) is over, and the next
    /// one comes at its usual time.
    pub fn spawn(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let cfg = self.config.current();
                if cfg.pollers.enabled {
                    contain("a quota polling pass", self.poll_now(None)).await;
                }
                let wait = Duration::from_secs(cfg.pollers.interval_secs.max(10));
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod signin_alert_tests {
    use super::*;
    use pill_router_core::events::{ActivityEventKind, ActivityQuery, ActivitySeverity};

    fn alerts(db: &Database) -> Vec<pill_router_core::events::ActivityEvent> {
        db.query_activity_events(&ActivityQuery {
            kind: Some(ActivityEventKind::SigninAlert),
            ..Default::default()
        })
        .unwrap()
        .events
    }

    #[test]
    fn signin_alerts_fire_only_on_a_change_into_a_blocked_status() {
        let db = Database::open_in_memory().unwrap();
        let pool = ModelPoolRouter::new(pill_router_core::system_clock());
        let account = AccountConfig {
            id: "cx-1".into(),
            provider: SubscriptionProvider::Codex,
            label: "Work".into(),
            enabled: true,
            http_oauth_enabled: false,
            plan_tier: "plus".into(),
            priority: 0,
            weight: 1,
        };
        let ok = PollResult::default();
        let signin = PollResult {
            needs_signin: true,
            problem: Some("upstream said {\"error\":\"invalid_grant\"}".into()),
            ..Default::default()
        };
        let validation = PollResult {
            validation_required: true,
            ..Default::default()
        };
        let apply = |r: &PollResult| apply_poll_result(&pool, &db, &account, r).unwrap();

        assert_eq!(apply(&ok), "active");
        assert!(alerts(&db).is_empty());
        assert_eq!(apply(&signin), "needs_signin");
        // Still blocked on the next polls: no new alert.
        assert_eq!(apply(&signin), "needs_signin");
        assert_eq!(apply(&signin), "needs_signin");
        let a = alerts(&db);
        assert_eq!(a.len(), 1, "{a:?}");
        assert_eq!(a[0].severity, ActivitySeverity::Warn);
        assert_eq!(a[0].summary, "Work needs to be signed in again");
        assert_eq!(a[0].account_id.as_deref(), Some("cx-1"));
        assert_eq!(a[0].provider.as_deref(), Some("codex"));
        assert_eq!(a[0].detail.as_ref().unwrap()["previous_status"], "active");
        // The provider's wording stays out of the log.
        assert!(!a[0].summary.contains("invalid_grant"));
        assert!(
            !a[0]
                .detail
                .as_ref()
                .unwrap()
                .to_string()
                .contains("invalid_grant")
        );

        // Back to active, then into validation: one more alert.
        assert_eq!(apply(&ok), "active");
        assert_eq!(apply(&validation), "validation_required");
        assert_eq!(apply(&validation), "validation_required");
        let a = alerts(&db);
        assert_eq!(a.len(), 2);
        assert!(a[0].summary.contains("verified"), "{}", a[0].summary);

        // A first-ever poll that finds the account blocked is a change too.
        let other = AccountConfig {
            id: "cx-2".into(),
            label: String::new(),
            ..account.clone()
        };
        apply_poll_result(&pool, &db, &other, &signin).unwrap();
        let a = alerts(&db);
        assert_eq!(a.len(), 3);
        assert_eq!(a[0].summary, "cx-2 needs to be signed in again");
    }

    #[test]
    fn active_polls_write_quota_history_on_change_only() {
        use pill_router_core::ManualClock;
        use pill_router_core::quota::BucketKey;
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-16T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let clock = Arc::new(ManualClock::new(t0));
        let db = Database::open_in_memory().unwrap();
        let pool = ModelPoolRouter::new(clock.clone());
        let account = AccountConfig {
            id: "ws-1".into(),
            provider: SubscriptionProvider::Antigravity,
            label: "Team".into(),
            enabled: true,
            http_oauth_enabled: false,
            plan_tier: "ws-gemini-teams-premium-tier".into(),
            priority: 0,
            weight: 1,
        };
        let window = |used| {
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
                used,
                Some(t0 + chrono::Duration::hours(5)),
            )
        };
        let per_model = QuotaSample {
            source: QuotaSource::PerModel,
            bucket: "gemini-4-carbon".into(),
            used_pct: Some(30.0),
            remaining_fraction: Some(0.7),
            remaining_amount: Some(70),
            token_type: Some("REQUESTS".into()),
            resets_at: Some(t0 + chrono::Duration::hours(5)),
            eligible: true,
        };
        let poll = |used| PollResult {
            buckets: vec![window(used)],
            quota_samples: vec![per_model.clone()],
            ..Default::default()
        };
        let apply = |r: &PollResult| apply_poll_result(&pool, &db, &account, r).unwrap();
        let rows = || {
            db.quota_history(
                None,
                t0 - chrono::Duration::days(1),
                t0 + chrono::Duration::days(1),
            )
            .unwrap()
        };
        assert_eq!(apply(&poll(30.0)), "active");
        clock.advance(chrono::Duration::minutes(2));
        assert_eq!(apply(&poll(30.0)), "active");
        assert_eq!(rows().len(), 2, "an unchanged poll writes nothing");
        clock.advance(chrono::Duration::minutes(2));
        apply(&poll(45.0));
        let r = rows();
        assert_eq!(r.len(), 3);
        let last = r.last().unwrap();
        assert_eq!(last.sample.source, QuotaSource::Summary);
        assert_eq!(last.sample.bucket, "family_five_hour:gemini");
        assert_eq!(last.sample.used_pct, Some(45.0));
        assert_eq!(
            last.plan_tier.as_deref(),
            Some("ws-gemini-teams-premium-tier")
        );
        assert_eq!(r[1].sample, per_model);
        // A probe's windows are tagged as such.
        clock.advance(chrono::Duration::minutes(2));
        apply(&poll(50.0).with_quota_source(QuotaSource::Probe));
        assert_eq!(rows().last().unwrap().sample.source, QuotaSource::Probe);
        // Windows carried over from an earlier poll are not new readings.
        let n = rows().len();
        clock.advance(chrono::Duration::minutes(2));
        apply(&PollResult {
            carried: vec!["family_five_hour:gemini".into()],
            quota_samples: Vec::new(),
            ..poll(55.0)
        });
        assert_eq!(rows().len(), n);
        apply(&poll(50.0).with_quota_source(QuotaSource::Probe));
        // Passive and sign-in polls record nothing.
        let n = rows().len();
        clock.advance(chrono::Duration::hours(2));
        apply(&PollResult {
            passive: true,
            ..poll(60.0)
        });
        apply(&PollResult {
            needs_signin: true,
            ..poll(60.0)
        });
        assert_eq!(rows().len(), n);
        // Routing state is what the poll said, history or not.
        let q = pool.quotas().get("ws-1").unwrap();
        let mut read = window(50.0);
        read.mark_read(pool.now() - chrono::Duration::hours(2));
        assert_eq!(q.buckets, vec![read]);
    }

    #[test]
    fn live_validation_latch_survives_clean_polls_until_lifted() {
        use crate::validation::{
            clear_validation_latch, clear_validation_latch_set_by, latch_validation_required,
            validation_latched_at,
        };
        let db = Database::open_in_memory().unwrap();
        let pool = ModelPoolRouter::new(pill_router_core::system_clock());
        let account = AccountConfig {
            id: "ag-1".into(),
            provider: SubscriptionProvider::Antigravity,
            label: "Gem".into(),
            enabled: true,
            http_oauth_enabled: false,
            plan_tier: String::new(),
            priority: 0,
            weight: 1,
        };
        let ok = PollResult::default();
        let passive_ok = PollResult {
            passive: true,
            ..Default::default()
        };
        let polled_validation = PollResult {
            validation_required: true,
            ..Default::default()
        };
        let signin = PollResult {
            needs_signin: true,
            ..Default::default()
        };
        let apply = |r: &PollResult| apply_poll_result(&pool, &db, &account, r).unwrap();
        let flagged = || {
            pool.quotas()
                .get("ag-1")
                .is_some_and(|q| q.validation_required)
        };
        let row = || db.get_account("ag-1").unwrap().unwrap();

        // A flag the poll raised itself clears with the next clean poll.
        assert_eq!(apply(&ok), "active");
        assert_eq!(apply(&polled_validation), "validation_required");
        assert!(flagged());
        assert_eq!(apply(&ok), "active");
        assert!(!flagged());
        assert!(validation_latched_at(&db, "ag-1").unwrap().is_none());

        // Seen live: neither an active nor a passive clean poll lifts it.
        let now = pool.now();
        latch_validation_required(
            &pool,
            &db,
            "ag-1",
            SubscriptionProvider::Antigravity,
            crate::protocol::HARNESS_VALIDATION_SUMMARY,
            now,
        )
        .unwrap();
        for r in [&ok, &passive_ok, &ok] {
            assert_eq!(apply(r), "validation_required", "{r:?}");
            assert!(flagged());
            assert_eq!(
                row().last_error.as_deref(),
                Some(crate::protocol::HARNESS_VALIDATION_SUMMARY)
            );
        }
        // Staying flagged is not news: one sign-in alert for the live flag.
        let a = alerts(&db);
        assert_eq!(
            a.iter()
                .filter(|e| e.detail.as_ref().unwrap()["status"] == "validation_required")
                .count(),
            2,
            "{a:?}"
        );
        // A sign-in block still wins while it lasts; the latch outlives it.
        assert_eq!(apply(&signin), "needs_signin");
        assert_eq!(apply(&ok), "validation_required");

        // Evidence from before the latch does not lift it.
        let before = now - chrono::Duration::seconds(1);
        assert!(!clear_validation_latch_set_by(Some(&pool), &db, "ag-1", before).unwrap());
        assert_eq!(apply(&ok), "validation_required");

        // Recovery lifts it everywhere, and polls rule again.
        assert!(clear_validation_latch(Some(&pool), &db, "ag-1").unwrap());
        assert!(!flagged());
        assert_eq!(row().status, "active");
        assert!(!clear_validation_latch(Some(&pool), &db, "ag-1").unwrap());
        assert_eq!(apply(&ok), "active");
        assert_eq!(apply(&passive_ok), "active");
        // ...including a poll that finds verification needed after all.
        assert_eq!(apply(&polled_validation), "validation_required");
        assert_eq!(apply(&ok), "active");

        // Lifting by evidence from after the latch.
        latch_validation_required(
            &pool,
            &db,
            "ag-1",
            SubscriptionProvider::Antigravity,
            crate::protocol::HARNESS_VALIDATION_SUMMARY,
            pool.now(),
        )
        .unwrap();
        assert!(clear_validation_latch_set_by(Some(&pool), &db, "ag-1", pool.now()).unwrap());
        assert_eq!(apply(&ok), "active");

        // A latch value that does not parse still counts (and still lifts).
        db.set_account_meta(
            "ag-1",
            crate::validation::META_VALIDATION_OBSERVED,
            "garbage",
        )
        .unwrap();
        assert_eq!(apply(&ok), "validation_required");
        assert!(clear_validation_latch_set_by(Some(&pool), &db, "ag-1", pool.now()).unwrap());
        assert_eq!(apply(&ok), "active");
    }
}
