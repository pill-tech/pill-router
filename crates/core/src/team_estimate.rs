//! Estimated Workspace Team quota: display-only quota windows for Google
//! Workspace Team (`ws-*`) seats, which may report no Gemini quota at all.
//!
//! Every seat of one Workspace domain draws on one pool. A pool's budgets
//! come from `[estimates.workspace_team]` (tokens per short window and per
//! week); its use is the seats' grant-reported tokens (`lease_ledger`
//! feedback rows) plus their data-plane rollups. Its windows are anchored
//! on the quota-limit hard locks the router saw on its seats
//! ([`is_quota_limit_reason`]): a long lock is a weekly limit, a shorter one
//! a short-window limit. Only the router's lock table says a lock is
//! running; the ledger's lock rows give ended anchors.
//!
//! Pure: no clock, no storage, no network. The control plane gathers the
//! inputs and applies the result only to view paths (overview, forecast,
//! reset preview). Routing, locks, health and auto-consume never read it.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::config::{Pricing, WorkspaceTeamEstimates, estimate_key};
use crate::pricing::token_cost_usd;
use crate::provider::antigravity_family;
use crate::quota::{
    ANTIGRAVITY_GEMINI, BucketKey, BucketKind, QuotaBucket, antigravity_lane_of,
    is_workspace_plan_tier,
};
use crate::routing::is_harness_rejection_reason;
use crate::usage::{UsageRollup, floor_hour};
use crate::usage_study::{LedgerKind, LedgerRow, SOURCE_ROUTER, TokenCounts, grant_tokens};

/// A window anchored on a hard lock.
pub const ANCHOR_LOCK: &str = "lock";
/// A rolling window (no lock to anchor it).
pub const ANCHOR_ROLLING: &str = "rolling";
/// How far back locks anchor a pool's week.
pub const LOCK_LOOKBACK_DAYS: i64 = 14;
/// Share of the last 24 hours' burn in a pool's blended burn (the last 7
/// days carry the rest).
pub const BURN_RECENT_SHARE: f64 = 0.6;

const WEEK_HOURS: i64 = 168;

/// Lock reason prefixes the Antigravity grant broker installs for problems
/// other than a quota limit: a seat to sign in again (or with no Cloud Code
/// project), an unusable token, a rejected token. Kept in step with the
/// broker's own list (`server::grants`, tested there).
pub const BROKER_NON_LIMIT_REASONS: [&str; 3] = [
    "grant:needs_signin",
    "grant:token_unavailable",
    "grant:unauthorized",
];

/// Whether a hard lock with this reason says its seat hit a quota limit.
/// A harness's refusal of a model (a short rejection or a learned
/// exclusion) and the broker's sign-in and token locks are not limits: they
/// never anchor a pool's windows.
pub fn is_quota_limit_reason(reason: &str) -> bool {
    !is_harness_rejection_reason(reason)
        && !BROKER_NON_LIMIT_REASONS
            .iter()
            .any(|p| reason.starts_with(p))
}

/// One Antigravity account, as pool membership reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct TeamSeat {
    pub account_id: String,
    pub plan_tier: String,
    /// The account's Workspace domain (account meta), as stored.
    pub domain: Option<String>,
    pub enabled: bool,
    /// Serving now: enabled, signed in, not excluded by account health and
    /// not resting.
    pub active: bool,
}

/// A hard lock on a seat: account-wide (`model` `None`) or on one model.
#[derive(Debug, Clone, PartialEq)]
pub struct TeamLock {
    pub account_id: String,
    pub model: Option<String>,
    pub rejected_at: DateTime<Utc>,
    pub until: DateTime<Utc>,
    /// Why it was installed: only a quota limit ([`is_quota_limit_reason`])
    /// anchors a window.
    pub reason: String,
}

/// Everything [`estimate_pools`] reads.
pub struct TeamEstimateInput<'a> {
    pub now: DateTime<Utc>,
    pub config: &'a WorkspaceTeamEstimates,
    /// Antigravity accounts in config order.
    pub seats: &'a [TeamSeat],
    /// `lease_ledger` rows in id order: the router's `lock` / `unlock` rows
    /// from [`ledger_since`] on, the rest from 7 days back (any account;
    /// others are ignored, and so is use older than a week).
    pub ledger: &'a [LedgerRow],
    /// Data-plane hourly rollups of the last 7 days (any target).
    pub rollups: &'a [UsageRollup],
    /// Hard locks running now in the router's lock table (any account): the
    /// only source of a running lock.
    pub running_locks: &'a [TeamLock],
}

/// One estimated window of a pool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EstimatedWindow {
    pub budget_tokens: u64,
    pub used_tokens: u64,
    pub remaining_pct: f64,
    pub started_at: Option<DateTime<Utc>>,
    pub resets_at: Option<DateTime<Utc>>,
    /// A running lock says the window is out: 0% left, whatever the tokens say.
    pub limited: bool,
    /// More tokens used than the budget, with no lock: clamped to 0% left.
    pub over_budget: bool,
    /// When the window runs out at the pool's burn; `None` with no burn or
    /// when it resets first.
    pub exhausts_at: Option<DateTime<Utc>>,
    /// [`ANCHOR_LOCK`] or [`ANCHOR_ROLLING`].
    pub anchor: String,
}

impl EstimatedWindow {
    /// Share used, 0..=100.
    pub fn used_pct(&self) -> f64 {
        (100.0 - self.remaining_pct).clamp(0.0, 100.0)
    }
}

/// One Workspace domain pool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EstimatedPool {
    pub domain: String,
    pub profile: String,
    /// Enabled seats, in config order.
    pub seats: Vec<String>,
    pub active_seats: usize,
    /// Length of `short`, in hours (`short_window_hours`).
    pub short_window_hours: i64,
    pub short: Option<EstimatedWindow>,
    pub week: Option<EstimatedWindow>,
    pub burn_tokens_per_hour: f64,
    /// USD per million tokens the forecast prices the budgets at; `None`
    /// with no priced use anywhere (the forecast keeps its own capacity).
    pub usd_per_mtok: Option<f64>,
}

/// One seat's estimated windows.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SeatEstimate {
    pub domain: String,
    /// `family_five_hour:gemini` / `family_seven_day:gemini`, each
    /// `estimated`, read from the pool.
    pub buckets: Vec<QuotaBucket>,
    /// The seat's share of the pool's budgets in USD, when priced.
    pub cap_5h_usd: Option<f64>,
    pub cap_7d_usd: Option<f64>,
}

/// The estimates of every pool.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TeamEstimates {
    pub generated_at: Option<DateTime<Utc>>,
    /// Length of the estimated short window.
    pub short_window_hours: i64,
    pub pools: Vec<EstimatedPool>,
    /// Account id to its estimate.
    pub seats: BTreeMap<String, SeatEstimate>,
    /// The seats' grant-reported tokens as hourly `acct:<id>` rollups
    /// (priced), so forecast demand includes leased traffic.
    pub grant_rollups: Vec<UsageRollup>,
    /// Seats whose estimated windows were applied to a planner input (a
    /// seat reporting real Gemini windows keeps those and is left out).
    pub applied: BTreeSet<String>,
}

impl TeamEstimates {
    /// Whether any seat's estimate was applied.
    pub fn any_applied(&self) -> bool {
        !self.applied.is_empty()
    }
}

/// Where the ledger rows [`estimate_pools`] reads start: far enough back
/// for a weekly lock that ended inside [`LOCK_LOOKBACK_DAYS`].
pub fn ledger_since(now: DateTime<Utc>, cfg: &WorkspaceTeamEstimates) -> DateTime<Utc> {
    now - Duration::days(LOCK_LOOKBACK_DAYS) - hours(i64::from(cfg.weekly_lock_min_hours))
}

/// Whether `model` is metered in Antigravity's Gemini lane.
pub fn is_gemini_model(model: &str) -> bool {
    antigravity_lane_of(&antigravity_family(model)) == Some(ANTIGRAVITY_GEMINI)
}

/// One use of tokens on a seat.
struct Use<'a> {
    at: DateTime<Utc>,
    model: Option<&'a str>,
    tokens: TokenCounts,
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn hours(h: i64) -> Duration {
    Duration::hours(h)
}

/// Tokens of `uses` at or after `from`.
fn tokens_since(uses: &[Use<'_>], from: DateTime<Utc>) -> u64 {
    uses.iter()
        .filter(|u| u.at >= from)
        .map(|u| u.tokens.total_tokens())
        .fold(0u64, u64::saturating_add)
}

fn first_use_since(uses: &[Use<'_>], from: DateTime<Utc>) -> Option<DateTime<Utc>> {
    uses.iter()
        .filter(|u| u.at >= from && u.tokens.total_tokens() > 0)
        .map(|u| u.at)
        .min()
}

/// The window's figures: `used` tokens of `budget`, snapped to 0% left
/// when `limited`, clamped when over budget, with its run-out at `burn`.
#[allow(clippy::too_many_arguments)]
fn window(
    budget: u64,
    used: u64,
    started_at: Option<DateTime<Utc>>,
    resets_at: Option<DateTime<Utc>>,
    limited: bool,
    anchor: &str,
    burn: f64,
    period_hours: i64,
    now: DateTime<Utc>,
) -> EstimatedWindow {
    let over_budget = !limited && used > budget;
    let remaining_tokens = if limited {
        0.0
    } else {
        budget.saturating_sub(used) as f64
    };
    let remaining_pct = if limited || over_budget {
        0.0
    } else {
        round1(100.0 * remaining_tokens / budget as f64).clamp(0.0, 100.0)
    };
    // With no reset known yet (no use in the window), it cannot run longer
    // than one window from now.
    let bound = resets_at.unwrap_or(now + hours(period_hours));
    let exhausts_at = (remaining_tokens > 0.0 && burn > 0.0 && burn.is_finite())
        .then(|| {
            let secs = remaining_tokens / burn * 3600.0;
            (secs.is_finite() && secs < (bound - now).num_seconds() as f64)
                .then(|| now + Duration::seconds(secs.ceil() as i64))
        })
        .flatten();
    EstimatedWindow {
        budget_tokens: budget,
        used_tokens: used,
        remaining_pct,
        started_at,
        resets_at,
        limited,
        over_budget,
        exhausts_at,
        anchor: anchor.to_string(),
    }
}

/// A quota-limit lock a pool's windows are anchored on.
struct Anchor {
    rejected_at: DateTime<Utc>,
    /// When it ended (or ends, while running).
    until: DateTime<Utc>,
    /// Installed for [`WorkspaceTeamEstimates::weekly_lock_min_hours`] or
    /// longer: a weekly limit (even when lifted earlier).
    weekly: bool,
}

/// What the ledger says about the router's hard locks on a pool's seats.
///
/// A lock is a chain of hard `lock` rows on one key (account, or account
/// and model): a row written while the chain's lock was still running that
/// keeps or moves out its `until` (a re-rejection that extended it or
/// changed its reason; the router never shortens a lock) joins it. Any
/// other row ends it: an `unlock`, a transient `lock`, or a hard `lock`
/// written after it ran out or ending sooner, which starts a new lock.
struct LedgerLocks<'a> {
    /// Each lock that has ended by `now`, once: `rejected_at` its first
    /// row, `until` when it ended (its last row's `until`, or earlier at the
    /// row that lifted or replaced it), the reason of its last row, and the
    /// longest length any of its rows was installed for.
    ended: Vec<(TeamLock, Duration)>,
    /// Per key whose lock is still running by the ledger at `now`: the
    /// longest length any of its rows was installed for. A running lock is
    /// classed by this, not by its `rejected_at`, which the router raises
    /// on every re-rejection without writing a row. Running locks are never
    /// ended anchors: only the router's lock table says a lock is running.
    open: BTreeMap<(&'a str, Option<&'a str>), Duration>,
}

/// One lock being read from its rows (see [`LedgerLocks`]).
struct Chain<'a> {
    first: &'a LedgerRow,
    last: &'a LedgerRow,
    until: DateTime<Utc>,
    installed: Duration,
}

impl Chain<'_> {
    /// The lock, ended at `end`: an ended anchor when that is by `now`.
    fn close(&self, end: DateTime<Utc>, now: DateTime<Utc>, ended: &mut Vec<(TeamLock, Duration)>) {
        if end > now {
            return;
        }
        ended.push((
            TeamLock {
                account_id: self.first.entry.account_id.clone(),
                model: self.first.entry.model.clone(),
                rejected_at: self.first.entry.ts,
                until: end,
                reason: self.last.entry.reason.clone().unwrap_or_default(),
            },
            self.installed,
        ));
    }
}

/// Read the router's hard lock rows on `ids` (see [`LedgerLocks`]).
fn ledger_locks<'a>(
    ledger: &'a [LedgerRow],
    ids: &BTreeSet<&str>,
    now: DateTime<Utc>,
) -> LedgerLocks<'a> {
    let mut rows: Vec<&LedgerRow> = ledger
        .iter()
        .filter(|r| {
            let e = &r.entry;
            matches!(e.kind, LedgerKind::Lock | LedgerKind::Unlock)
                && e.source == SOURCE_ROUTER
                && ids.contains(e.account_id.as_str())
        })
        .collect();
    rows.sort_by_key(|r| (r.entry.ts, r.id));
    let mut out = LedgerLocks {
        ended: Vec::new(),
        open: BTreeMap::new(),
    };
    // Oldest first: each key's lock being read.
    let mut chains: BTreeMap<(&str, Option<&str>), Chain<'_>> = BTreeMap::new();
    for r in rows {
        let e = &r.entry;
        let key = (e.account_id.as_str(), e.model.as_deref());
        let until = e
            .lock_until
            .filter(|_| e.kind == LedgerKind::Lock && e.lock_kind.as_deref() == Some("hard"));
        let Some(until) = until else {
            // An unlock, or a transient lock: it ends the key's lock.
            if let Some(c) = chains.remove(&key) {
                c.close(c.until.min(e.ts), now, &mut out.ended);
            }
            continue;
        };
        let installed = until - e.ts;
        // Still running when this row came, and not cut short: the same
        // lock.
        if let Some(c) = chains
            .get_mut(&key)
            .filter(|c| c.until > e.ts && until >= c.until)
        {
            c.last = r;
            c.until = until;
            c.installed = c.installed.max(installed);
            continue;
        }
        let next = Chain {
            first: r,
            last: r,
            until,
            installed,
        };
        if let Some(c) = chains.insert(key, next) {
            c.close(c.until.min(e.ts), now, &mut out.ended);
        }
    }
    for (key, c) in chains {
        if c.until > now {
            out.open.insert(key, c.installed);
        } else {
            c.close(c.until, now, &mut out.ended);
        }
    }
    out
}

/// `(usd, tokens)` of the priced uses in `uses` since `from`.
fn priced(uses: &[Use<'_>], from: DateTime<Utc>, pricing: &dyn Fn(&str) -> Pricing) -> (f64, u64) {
    let mut usd = 0.0;
    let mut tokens = 0u64;
    for u in uses.iter().filter(|u| u.at >= from) {
        let Some(m) = u.model else { continue };
        let t = &u.tokens;
        let cost = token_cost_usd(&pricing(m), t.input, t.output, t.cache_read, t.cache_write);
        if cost.is_finite() && cost > 0.0 {
            usd += cost;
            tokens = tokens.saturating_add(t.total_tokens());
        }
    }
    (usd, tokens)
}

/// Estimate every Workspace Team domain pool (see the module docs).
/// `pricing` gives a model's reference pricing.
pub fn estimate_pools(
    input: &TeamEstimateInput<'_>,
    pricing: &dyn Fn(&str) -> Pricing,
) -> TeamEstimates {
    let cfg = input.config;
    let now = input.now;
    let short_h = i64::from(cfg.short_window_hours);
    let weekly_min = hours(i64::from(cfg.weekly_lock_min_hours));

    // Pools: enabled Workspace seats with a domain, by domain (first seen
    // order), each with its profile.
    let mut order: Vec<String> = Vec::new();
    let mut members: BTreeMap<String, Vec<&TeamSeat>> = BTreeMap::new();
    for s in input.seats {
        if !s.enabled || !is_workspace_plan_tier(&s.plan_tier) {
            continue;
        }
        let Some(domain) = s
            .domain
            .as_deref()
            .map(estimate_key)
            .filter(|d| !d.is_empty())
        else {
            continue;
        };
        if !members.contains_key(&domain) {
            order.push(domain.clone());
        }
        members.entry(domain).or_default().push(s);
    }

    struct Built<'a> {
        pool: EstimatedPool,
        uses: Vec<Use<'a>>,
    }
    let mut built: Vec<Built<'_>> = Vec::new();
    let mut grant_rollups: BTreeMap<(DateTime<Utc>, String, String), UsageRollup> = BTreeMap::new();
    for domain in order {
        let seats = &members[&domain];
        // The domain's profile, else the first seat tier that has one.
        let profile = seats
            .iter()
            .find_map(|s| cfg.profile_for(&domain, &s.plan_tier));
        let Some((profile, budgets)) =
            profile.and_then(|p| cfg.profiles.get(p).map(|b| (p.to_string(), b.clone())))
        else {
            continue;
        };
        let ids: BTreeSet<&str> = seats.iter().map(|s| s.account_id.as_str()).collect();

        // Use: grant-reported tokens plus data-plane rollups, of the last
        // week (nothing older is ever read).
        let week_ago = now - hours(WEEK_HOURS);
        let mut uses: Vec<Use<'_>> = Vec::new();
        for r in input.ledger {
            if !ids.contains(r.entry.account_id.as_str()) {
                continue;
            }
            let Some((at, tokens)) = grant_tokens(r) else {
                continue;
            };
            if tokens.total_tokens() == 0 || at < week_ago {
                continue;
            }
            let model = r.entry.model.as_deref();
            if let Some(m) = model {
                let hour = floor_hour(at);
                let target = format!("acct:{}", r.entry.account_id);
                let row = grant_rollups
                    .entry((hour, m.to_string(), target.clone()))
                    .or_insert_with(|| UsageRollup {
                        hour,
                        model: m.to_string(),
                        target,
                        requests: 0,
                        input_tokens: 0,
                        output_tokens: 0,
                        reasoning_tokens: 0,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                        api_equiv_usd: 0.0,
                        actual_api_usd: 0.0,
                        bucket_delta_pct: 0.0,
                    });
                row.requests = row.requests.saturating_add(tokens.requests);
                row.input_tokens = row.input_tokens.saturating_add(tokens.input);
                row.output_tokens = row.output_tokens.saturating_add(tokens.output);
                row.reasoning_tokens = row.reasoning_tokens.saturating_add(tokens.reasoning);
                row.cache_read_tokens = row.cache_read_tokens.saturating_add(tokens.cache_read);
                row.cache_write_tokens = row.cache_write_tokens.saturating_add(tokens.cache_write);
                let cost = token_cost_usd(
                    &pricing(m),
                    tokens.input,
                    tokens.output,
                    tokens.cache_read,
                    tokens.cache_write,
                );
                if cost.is_finite() && cost > 0.0 {
                    row.api_equiv_usd += cost;
                }
            }
            uses.push(Use { at, model, tokens });
        }
        for r in input.rollups {
            let Some(id) = r.target.strip_prefix("acct:") else {
                continue;
            };
            if !ids.contains(id) {
                continue;
            }
            let tokens = TokenCounts::from_rollup(r);
            if tokens.total_tokens() == 0 {
                continue;
            }
            uses.push(Use {
                at: r.hour,
                model: Some(r.model.as_str()),
                tokens,
            });
        }
        uses.sort_by_key(|u| u.at);

        // Anchors: quota-limit hard locks on any seat, account-wide or on a
        // Gemini model. Ended ones from the ledger, running ones from the
        // router's lock table. A running lock is as long as the ledger's
        // open row on its key says it was installed for; the router's own
        // `until - rejected_at` (shortened by every re-rejection) only
        // counts when longer, or when there is no such row.
        let recorded = ledger_locks(input.ledger, &ids, now);
        let locks: Vec<Anchor> = recorded
            .ended
            .into_iter()
            .chain(
                input
                    .running_locks
                    .iter()
                    .filter(|l| ids.contains(l.account_id.as_str()) && l.until > now)
                    .map(|l| {
                        let router = l.until - l.rejected_at;
                        let length = recorded
                            .open
                            .get(&(l.account_id.as_str(), l.model.as_deref()))
                            .map_or(router, |installed| router.max(*installed));
                        (l.clone(), length)
                    }),
            )
            .filter(|(l, _)| l.model.as_deref().is_none_or(is_gemini_model))
            .filter(|(l, _)| is_quota_limit_reason(&l.reason))
            .filter(|(l, _)| l.until > l.rejected_at)
            .map(|(l, length)| Anchor {
                rejected_at: l.rejected_at,
                until: l.until,
                weekly: length >= weekly_min,
            })
            .collect();
        let is_weekly = |l: &Anchor| l.weekly;

        // Week.
        let lookback = now - Duration::days(LOCK_LOOKBACK_DAYS);
        let weekly_lock = locks
            .iter()
            .filter(|l| is_weekly(l) && l.until >= lookback)
            .max_by_key(|l| (l.rejected_at, l.until));
        // (start counted from, started_at, resets_at, limited, anchor)
        let (week_start, week_started, week_resets, week_limited, week_anchor) = match weekly_lock {
            Some(l) if l.until > now => (None, None, Some(l.until), true, ANCHOR_LOCK),
            Some(l) => {
                let mut resets = l.until + hours(WEEK_HOURS);
                while resets <= now {
                    resets += hours(WEEK_HOURS);
                }
                let start = resets - hours(WEEK_HOURS);
                (Some(start), Some(start), Some(resets), false, ANCHOR_LOCK)
            }
            None => match first_use_since(&uses, now - hours(WEEK_HOURS)) {
                Some(first) => (
                    Some(first),
                    Some(first),
                    Some(first + hours(WEEK_HOURS)),
                    false,
                    ANCHOR_ROLLING,
                ),
                None => (Some(now), None, None, false, ANCHOR_ROLLING),
            },
        };

        // Burn: tokens per hour, recent day blended with the week.
        let burn = BURN_RECENT_SHARE * tokens_since(&uses, now - hours(24)) as f64 / 24.0
            + (1.0 - BURN_RECENT_SHARE) * tokens_since(&uses, now - hours(WEEK_HOURS)) as f64
                / WEEK_HOURS as f64;

        let week = budgets.weekly_tokens.map(|budget| {
            // A limited week's own start is unknown: its last 7 days.
            let used = match week_start {
                Some(s) => tokens_since(&uses, s),
                None => tokens_since(&uses, now - hours(WEEK_HOURS)),
            };
            window(
                budget,
                used,
                week_started,
                week_resets,
                week_limited,
                week_anchor,
                burn,
                WEEK_HOURS,
                now,
            )
        });

        // Short window.
        let running_short: Vec<&Anchor> = locks
            .iter()
            .filter(|l| !is_weekly(l) && l.until > now)
            .collect();
        let short = budgets.short_window_tokens.map(|budget| {
            if let Some(until) = running_short.iter().map(|l| l.until).max() {
                let used = tokens_since(&uses, now - hours(short_h));
                return window(
                    budget,
                    used,
                    None,
                    Some(until),
                    true,
                    ANCHOR_LOCK,
                    burn,
                    short_h,
                    now,
                );
            }
            let rolling = now - hours(short_h);
            let lock_end = locks
                .iter()
                .filter(|l| !is_weekly(l) && l.until <= now)
                .map(|l| l.until)
                .max()
                .filter(|u| *u > rolling);
            let mut start = rolling;
            let mut anchor = ANCHOR_ROLLING;
            if let Some(u) = lock_end {
                start = u;
                anchor = ANCHOR_LOCK;
            }
            if let Some(ws) = week_start.filter(|_| !week_limited && week_anchor == ANCHOR_LOCK)
                && ws > start
            {
                start = ws;
                anchor = ANCHOR_LOCK;
            }
            let start = start.min(now);
            let opened = first_use_since(&uses, start);
            window(
                budget,
                tokens_since(&uses, start),
                opened,
                opened.map(|t| t + hours(short_h)),
                false,
                anchor,
                burn,
                short_h,
                now,
            )
        });

        let active_seats = seats.iter().filter(|s| s.active).count();
        built.push(Built {
            pool: EstimatedPool {
                domain,
                profile,
                seats: seats.iter().map(|s| s.account_id.clone()).collect(),
                active_seats,
                short_window_hours: short_h,
                short,
                week,
                burn_tokens_per_hour: round1(burn),
                usd_per_mtok: None,
            },
            uses,
        });
    }

    // Tokens to USD: the configured rate, else the pool's own priced use
    // over the week, else every pool's.
    let week_ago = now - hours(WEEK_HOURS);
    let all: (f64, u64) = built
        .iter()
        .map(|b| priced(&b.uses, week_ago, pricing))
        .fold((0.0, 0), |(u, t), (bu, bt)| (u + bu, t.saturating_add(bt)));
    let ratio = |(usd, tokens): (f64, u64)| {
        (tokens > 0 && usd > 0.0 && usd.is_finite()).then_some(usd * 1_000_000.0 / tokens as f64)
    };
    let mut out = TeamEstimates {
        generated_at: Some(now),
        short_window_hours: short_h,
        ..TeamEstimates::default()
    };
    for b in built {
        let mut pool = b.pool;
        pool.usd_per_mtok = if cfg.usd_per_mtok > 0.0 {
            Some(cfg.usd_per_mtok)
        } else {
            ratio(priced(&b.uses, week_ago, pricing)).or_else(|| ratio(all))
        };
        let cap = |w: &Option<EstimatedWindow>| -> Option<f64> {
            let w = w.as_ref()?;
            let rate = pool.usd_per_mtok?;
            (pool.active_seats > 0)
                .then_some(w.budget_tokens as f64 * rate / 1_000_000.0 / pool.active_seats as f64)
        };
        let (cap5, cap7) = (cap(&pool.short), cap(&pool.week));
        let bucket = |kind: BucketKind, w: &EstimatedWindow| {
            let mut b = QuotaBucket::new(
                BucketKey::scoped(kind, ANTIGRAVITY_GEMINI),
                w.used_pct(),
                w.resets_at,
            );
            b.estimated = true;
            b
        };
        let mut buckets = Vec::new();
        if let Some(w) = &pool.short {
            buckets.push(bucket(BucketKind::FamilyFiveHour, w));
        }
        if let Some(w) = &pool.week {
            buckets.push(bucket(BucketKind::FamilySevenDay, w));
        }
        for id in &pool.seats {
            out.seats.insert(
                id.clone(),
                SeatEstimate {
                    domain: pool.domain.clone(),
                    buckets: buckets.clone(),
                    cap_5h_usd: cap5,
                    cap_7d_usd: cap7,
                },
            );
        }
        out.pools.push(pool);
    }
    out.grant_rollups = grant_rollups.into_values().collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TeamEstimateProfile;
    use crate::usage_study::{NewLedgerEntry, ReportedUsage, SOURCE_GRANT, SOURCE_ROUTER};

    const WS: &str = "ws-gemini-teams-premium-tier";

    fn now() -> DateTime<Utc> {
        "2026-12-21T12:00:00Z".parse().unwrap()
    }

    fn config() -> WorkspaceTeamEstimates {
        let mut c = WorkspaceTeamEstimates::default();
        c.profiles.insert(
            "standard".into(),
            TeamEstimateProfile {
                short_window_tokens: Some(1_000_000),
                weekly_tokens: Some(10_000_000),
            },
        );
        c.tiers.insert(WS.into(), "standard".into());
        c
    }

    fn seat(id: &str, domain: Option<&str>) -> TeamSeat {
        TeamSeat {
            account_id: id.into(),
            plan_tier: WS.into(),
            domain: domain.map(str::to_string),
            enabled: true,
            active: true,
        }
    }

    fn grant(id: &str, at: DateTime<Utc>, model: &str, tokens: u64) -> LedgerRow {
        let mut e = NewLedgerEntry::new(at, LedgerKind::Feedback, SOURCE_GRANT, id);
        e.model = Some(model.into());
        e.usage = Some(ReportedUsage {
            input: Some(tokens),
            requests: Some(1),
            ..ReportedUsage::default()
        });
        LedgerRow { id: 0, entry: e }
    }

    /// The router's quota-limit hard lock on `id`, as the ledger records it.
    fn lock_row(id: &str, at: DateTime<Utc>, until: DateTime<Utc>) -> LedgerRow {
        let mut e = NewLedgerEntry::new(at, LedgerKind::Lock, SOURCE_ROUTER, id);
        e.lock_kind = Some("hard".into());
        e.lock_until = Some(until);
        e.reason = Some("RESOURCE_EXHAUSTED".into());
        LedgerRow { id: 0, entry: e }
    }

    /// The ledger row of a running lock lifted at `at`.
    fn unlock_row(id: &str, at: DateTime<Utc>, until: DateTime<Utc>) -> LedgerRow {
        let mut e = NewLedgerEntry::new(at, LedgerKind::Unlock, SOURCE_ROUTER, id);
        e.lock_kind = Some("hard".into());
        e.lock_until = Some(until);
        e.reason = Some("RESOURCE_EXHAUSTED".into());
        LedgerRow { id: 0, entry: e }
    }

    /// A quota-limit hard lock running in the router's lock table.
    fn running(
        id: &str,
        model: Option<&str>,
        from: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> TeamLock {
        TeamLock {
            account_id: id.into(),
            model: model.map(str::to_string),
            rejected_at: from,
            until,
            reason: "RESOURCE_EXHAUSTED".into(),
        }
    }

    fn rollup(id: &str, hour: DateTime<Utc>, model: &str, tokens: u64) -> UsageRollup {
        UsageRollup {
            hour,
            model: model.into(),
            target: format!("acct:{id}"),
            requests: 1,
            input_tokens: tokens,
            output_tokens: 0,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            api_equiv_usd: 0.0,
            actual_api_usd: 0.0,
            bucket_delta_pct: 0.0,
        }
    }

    /// $1 per million input tokens.
    fn flat(_: &str) -> Pricing {
        Pricing {
            input_per_mtok: 1.0,
            output_per_mtok: 1.0,
            ..Pricing::default()
        }
    }

    fn unpriced(_: &str) -> Pricing {
        Pricing::default()
    }

    fn run(
        cfg: &WorkspaceTeamEstimates,
        seats: &[TeamSeat],
        ledger: &[LedgerRow],
        rollups: &[UsageRollup],
        running: &[TeamLock],
    ) -> TeamEstimates {
        estimate_pools(
            &TeamEstimateInput {
                now: now(),
                config: cfg,
                seats,
                ledger,
                rollups,
                running_locks: running,
            },
            &flat,
        )
    }

    fn h(n: i64) -> Duration {
        Duration::hours(n)
    }

    #[test]
    fn rolling_week_without_locks() {
        let seats = [
            seat("a", Some("example.com")),
            seat("b", Some("example.com")),
        ];
        let ledger = [grant("a", now() - h(30), "gemini-3-flash", 1_000_000)];
        let rollups = [rollup("b", now() - h(2), "gemini-3-flash", 1_000_000)];
        let e = run(&config(), &seats, &ledger, &rollups, &[]);
        assert_eq!(e.pools.len(), 1);
        let p = &e.pools[0];
        assert_eq!(p.domain, "example.com");
        assert_eq!(p.seats, vec!["a", "b"]);
        let w = p.week.as_ref().unwrap();
        assert_eq!(w.anchor, ANCHOR_ROLLING);
        assert_eq!(w.used_tokens, 2_000_000);
        assert_eq!(w.remaining_pct, 80.0);
        assert_eq!(w.started_at, Some(now() - h(30)));
        assert_eq!(w.resets_at, Some(now() - h(30) + h(168)));
        assert!(!w.limited && !w.over_budget);
        // The short window counts the last 5 hours only.
        let s = p.short.as_ref().unwrap();
        assert_eq!(s.used_tokens, 1_000_000);
        assert!(s.over_budget || s.remaining_pct == 0.0);
        // Seats carry the pool's figures as estimated buckets.
        let b = &e.seats["a"].buckets;
        assert!(b.iter().all(|b| b.estimated));
        let week = b
            .iter()
            .find(|b| b.key.kind == BucketKind::FamilySevenDay)
            .unwrap();
        assert_eq!(week.key.scope.as_deref(), Some("gemini"));
        assert_eq!(week.used_pct, 20.0);
    }

    #[test]
    fn no_use_is_a_fresh_week_with_no_reset() {
        let e = run(&config(), &[seat("a", Some("example.com"))], &[], &[], &[]);
        let w = e.pools[0].week.as_ref().unwrap();
        assert_eq!(w.remaining_pct, 100.0);
        assert_eq!(w.resets_at, None);
        assert_eq!(w.started_at, None);
        assert_eq!(w.exhausts_at, None);
        assert_eq!(w.anchor, ANCHOR_ROLLING);
        assert_eq!(e.pools[0].short.as_ref().unwrap().resets_at, None);
    }

    #[test]
    fn running_weekly_lock_limits_the_week_until_it_ends() {
        let until = now() + h(50);
        let ledger = [
            grant("a", now() - h(10), "gemini-3-flash", 100),
            lock_row("b", now() - h(150), until),
        ];
        let seats = [
            seat("a", Some("example.com")),
            seat("b", Some("example.com")),
        ];
        // The ledger alone never says a lock is running: only the router's
        // lock table does.
        let e = run(&config(), &seats, &ledger, &[], &[]);
        assert!(!e.pools[0].week.as_ref().unwrap().limited);
        let table = [running("b", None, now() - h(150), until)];
        let e = run(&config(), &seats, &ledger, &[], &table);
        let w = e.pools[0].week.as_ref().unwrap();
        assert!(w.limited);
        assert_eq!(w.remaining_pct, 0.0);
        assert_eq!(w.resets_at, Some(until));
        assert_eq!(w.anchor, ANCHOR_LOCK);
        assert_eq!(w.exhausts_at, None);
        let week = e.seats["a"]
            .buckets
            .iter()
            .find(|b| b.key.kind == BucketKind::FamilySevenDay)
            .unwrap();
        assert_eq!(week.used_pct, 100.0);
        assert_eq!(week.resets_at, Some(until));
    }

    #[test]
    fn a_running_lock_from_the_router_counts_too() {
        let until = now() + h(100);
        let running = [running("a", Some("gemini-3-pro"), now() - h(80), until)];
        let e = run(
            &config(),
            &[seat("a", Some("example.com"))],
            &[],
            &[],
            &running,
        );
        assert!(e.pools[0].week.as_ref().unwrap().limited);
        // A lock on a third-party model says nothing about Gemini.
        let other = [TeamLock {
            model: Some("claude-opus-5-5".into()),
            ..running[0].clone()
        }];
        let e = run(
            &config(),
            &[seat("a", Some("example.com"))],
            &[],
            &[],
            &other,
        );
        assert!(!e.pools[0].week.as_ref().unwrap().limited);
    }

    #[test]
    fn ended_weekly_lock_anchors_the_week() {
        let ended = now() - h(30);
        let ledger = [
            lock_row("a", ended - h(170), ended),
            grant("a", now() - h(40), "gemini-3-flash", 5_000_000),
            grant("a", now() - h(3), "gemini-3-flash", 1_000_000),
        ];
        let e = run(
            &config(),
            &[seat("a", Some("example.com"))],
            &ledger,
            &[],
            &[],
        );
        let w = e.pools[0].week.as_ref().unwrap();
        assert_eq!(w.anchor, ANCHOR_LOCK);
        assert_eq!(w.started_at, Some(ended));
        assert_eq!(w.resets_at, Some(ended + h(168)));
        // Use before the lock ended is last week's.
        assert_eq!(w.used_tokens, 1_000_000);
        assert!(!w.limited);
        // An anchor more than a week ago rolls forward in whole weeks.
        let old = now() - h(200);
        let ledger = [lock_row("a", old - h(170), old)];
        let e = run(
            &config(),
            &[seat("a", Some("example.com"))],
            &ledger,
            &[],
            &[],
        );
        let w = e.pools[0].week.as_ref().unwrap();
        assert_eq!(w.resets_at, Some(old + h(336)));
        assert_eq!(w.started_at, Some(old + h(168)));
    }

    #[test]
    fn running_short_lock_limits_the_short_window() {
        let running = [running("a", None, now() - h(1), now() + h(1))];
        let e = run(
            &config(),
            &[seat("a", Some("example.com"))],
            &[],
            &[],
            &running,
        );
        let p = &e.pools[0];
        let s = p.short.as_ref().unwrap();
        assert!(s.limited);
        assert_eq!(s.remaining_pct, 0.0);
        assert_eq!(s.resets_at, Some(now() + h(1)));
        // A one-hour lock is never a weekly one.
        assert!(!p.week.as_ref().unwrap().limited);
    }

    #[test]
    fn only_quota_limits_anchor_a_pool() {
        use crate::routing::{HARNESS_MODEL_EXCLUDED, HARNESS_MODEL_REJECTED};
        let seats = [seat("a", Some("example.com"))];
        let with = |reason: &str, model: Option<&str>, length: i64| TeamLock {
            reason: reason.into(),
            ..running(
                "a",
                model,
                now() - Duration::minutes(30),
                now() - Duration::minutes(30) + h(length),
            )
        };
        // A learned exclusion on a Gemini pair, a harness rejection, and the
        // broker's sign-in and token locks say nothing about the pool's
        // quota: running in the router's table, they leave it unlimited.
        for lock in [
            with(HARNESS_MODEL_EXCLUDED, Some("gemini-3-pro"), 24),
            with(HARNESS_MODEL_REJECTED, Some("gemini-3-flash"), 1),
            with("grant:needs_signin", None, 1),
            with("grant:needs_signin: no Cloud Code project", None, 1),
            with("grant:token_unavailable", None, 1),
            with("grant:unauthorized", None, 1),
            with(HARNESS_MODEL_EXCLUDED, Some("gemini-3-pro"), 200),
        ] {
            let e = run(&config(), &seats, &[], &[], std::slice::from_ref(&lock));
            let p = &e.pools[0];
            assert!(!p.short.as_ref().unwrap().limited, "{lock:?}");
            assert!(!p.week.as_ref().unwrap().limited, "{lock:?}");
            assert_eq!(p.short.as_ref().unwrap().anchor, ANCHOR_ROLLING, "{lock:?}");
            assert_eq!(p.week.as_ref().unwrap().anchor, ANCHOR_ROLLING, "{lock:?}");
        }
        // Nor do they anchor anything once ended, from the ledger.
        let mut row = lock_row("a", now() - h(3), now() - h(2));
        row.entry.reason = Some("grant:needs_signin".into());
        let e = run(&config(), &seats, &[row], &[], &[]);
        assert_eq!(e.pools[0].short.as_ref().unwrap().anchor, ANCHOR_ROLLING);
        // A quota limit does.
        let e = run(
            &config(),
            &seats,
            &[],
            &[],
            &[with("grant:rate_limited", None, 1)],
        );
        assert!(e.pools[0].short.as_ref().unwrap().limited);
        assert!(is_quota_limit_reason("RESOURCE_EXHAUSTED"));
        assert!(is_quota_limit_reason(""));
        assert!(!is_quota_limit_reason(HARNESS_MODEL_EXCLUDED));
    }

    #[test]
    fn a_lifted_lock_ends_when_it_is_lifted() {
        let seats = [seat("a", Some("example.com"))];
        // A short lock lifted an hour ago, though it was to run 3 more:
        // not limited, and the short window counts from the lift.
        let lifted = now() - h(1);
        let ledger = [
            lock_row("a", now() - h(2), now() + h(3)),
            grant("a", now() - h(3), "gemini-3-flash", 100_000),
            unlock_row("a", lifted, now() + h(3)),
            grant(
                "a",
                now() - Duration::minutes(30),
                "gemini-3-flash",
                200_000,
            ),
        ];
        let e = run(&config(), &seats, &ledger, &[], &[]);
        let s = e.pools[0].short.as_ref().unwrap();
        assert!(!s.limited);
        assert_eq!(s.anchor, ANCHOR_LOCK);
        assert_eq!(s.used_tokens, 200_000);
        assert_eq!(s.remaining_pct, 80.0);
        // A newer lock on the same key ends the older one too.
        let ledger = [
            lock_row("a", now() - h(2), now() + h(200)),
            lock_row("a", now() - h(1), now() - Duration::minutes(30)),
        ];
        let e = run(&config(), &seats, &ledger, &[], &[]);
        assert!(!e.pools[0].week.as_ref().unwrap().limited);
        // A weekly lock lifted early is still a weekly limit: the week
        // starts again from the lift.
        let lifted = now() - h(10);
        let ledger = [
            lock_row("a", now() - h(20), now() + h(150)),
            unlock_row("a", lifted, now() + h(150)),
        ];
        let e = run(&config(), &seats, &ledger, &[], &[]);
        let w = e.pools[0].week.as_ref().unwrap();
        assert!(!w.limited);
        assert_eq!(w.anchor, ANCHOR_LOCK);
        assert_eq!(w.started_at, Some(lifted));
        assert_eq!(w.resets_at, Some(lifted + h(168)));
        // A row on another key (one model) does not end an account-wide
        // lock: it ran to its own end an hour ago.
        let mut other = unlock_row("a", lifted, now() + h(150));
        other.entry.model = Some("gemini-3-pro".into());
        let ledger = [lock_row("a", now() - h(20), now() - h(1)), other];
        let e = run(&config(), &seats, &ledger, &[], &[]);
        let s = e.pools[0].short.as_ref().unwrap();
        assert_eq!(s.anchor, ANCHOR_LOCK);
        assert!(!s.limited);
        assert_eq!(e.pools[0].week.as_ref().unwrap().anchor, ANCHOR_ROLLING);
    }

    #[test]
    fn a_lock_of_six_days_or_more_is_weekly() {
        let cfg = config();
        assert_eq!(cfg.weekly_lock_min_hours, 144);
        let seats = [seat("a", Some("example.com"))];
        let from = now() - h(1);
        // "7 days" measured a hair short (the reset read before the lock's
        // own clock): weekly.
        let seven = [running(
            "a",
            None,
            from,
            from + h(168) - Duration::seconds(1),
        )];
        let e = run(&cfg, &seats, &[], &[], &seven);
        assert!(e.pools[0].week.as_ref().unwrap().limited);
        assert!(!e.pools[0].short.as_ref().unwrap().limited);
        let six = [running("a", None, from, from + h(144))];
        let e = run(&cfg, &seats, &[], &[], &six);
        assert!(e.pools[0].week.as_ref().unwrap().limited);
        // 143 hours: a short-window limit.
        let short = [running("a", None, from, from + h(143))];
        let e = run(&cfg, &seats, &[], &[], &short);
        assert!(!e.pools[0].week.as_ref().unwrap().limited);
        assert!(e.pools[0].short.as_ref().unwrap().limited);
    }

    /// Whether the pool's week is limited and its short window is not:
    /// a running weekly lock.
    fn reads_weekly(e: &TeamEstimates) -> bool {
        e.pools[0].week.as_ref().unwrap().limited && !e.pools[0].short.as_ref().unwrap().limited
    }

    #[test]
    fn a_re_rejected_weekly_lock_stays_weekly() {
        let seats = [seat("a", Some("example.com"))];
        // Installed 3 days ago for 7 days; re-rejected an hour ago with the
        // same reset. The router raised its `rejected_at` (96 h left) and
        // wrote no row.
        let installed = now() - h(72);
        let until = installed + h(168);
        let table = [running("a", None, now() - h(1), until)];
        let ledger = [lock_row("a", installed, until)];
        let e = run(&config(), &seats, &ledger, &[], &table);
        assert!(reads_weekly(&e));
        let w = e.pools[0].week.as_ref().unwrap();
        assert_eq!(w.resets_at, Some(until));
        // Per model too.
        let table = [running("a", Some("gemini-3-pro"), now() - h(1), until)];
        let mut row = lock_row("a", installed, until);
        row.entry.model = Some("gemini-3-pro".into());
        let e = run(&config(), &seats, &[row], &[], &table);
        assert!(reads_weekly(&e));

        // A re-rejection that moved the reset a little wrote a row of its
        // own (96 h long): the lock it extended was installed for a week.
        let later = until + Duration::seconds(30);
        let table = [running("a", None, now() - h(1), later)];
        let ledger = [
            lock_row("a", installed, until),
            lock_row("a", now() - h(1), later),
        ];
        let e = run(&config(), &seats, &ledger, &[], &table);
        assert!(reads_weekly(&e));

        // No ledger row: the router's own length decides (96 h: short).
        let table = [running("a", None, now() - h(1), until)];
        let e = run(&config(), &seats, &[], &[], &table);
        assert!(!e.pools[0].week.as_ref().unwrap().limited);
        assert!(e.pools[0].short.as_ref().unwrap().limited);
    }

    #[test]
    fn an_extended_lock_is_one_lock_once_it_ends() {
        let seats = [seat("a", Some("example.com"))];
        let day = Duration::days(1);
        // A 7-day lock installed 8 days ago, extended by 30 s on day 3 (a
        // row of its own, 4 days long), ended yesterday.
        let installed = now() - day * 8;
        let extended_at = now() - day * 5;
        let ended = installed + h(168) + Duration::seconds(30);
        let ledger = [
            lock_row("a", installed, installed + h(168)),
            lock_row("a", extended_at, ended),
        ];
        let e = run(&config(), &seats, &ledger, &[], &[]);
        let w = e.pools[0].week.as_ref().unwrap();
        assert!(!w.limited);
        assert_eq!(w.anchor, ANCHOR_LOCK);
        assert_eq!(w.started_at, Some(ended));
        assert_eq!(w.resets_at, Some(ended + h(168)));
        // Read as it would be with no extension row.
        let plain = [lock_row("a", installed, ended)];
        let p = run(&config(), &seats, &plain, &[], &[]);
        assert_eq!(p.pools[0].week, e.pools[0].week);
        assert_eq!(p.pools[0].short, e.pools[0].short);
        // The extension row is no short lock of its own.
        let s = e.pools[0].short.as_ref().unwrap();
        assert_eq!(s.anchor, ANCHOR_ROLLING);
        assert!(!s.limited);

        // While it runs, its extension rows end nothing: no short anchor
        // two hours ago.
        let until = now() + h(50);
        let ledger = [
            lock_row("a", now() - h(118), now() + h(50) - Duration::seconds(60)),
            lock_row("a", now() - h(30), now() + h(50) - Duration::seconds(30)),
            lock_row("a", now() - h(2), until),
        ];
        let table = [running("a", None, now() - h(1), until)];
        let e = run(&config(), &seats, &ledger, &[], &table);
        assert!(reads_weekly(&e));
        assert_eq!(e.pools[0].short.as_ref().unwrap().anchor, ANCHOR_ROLLING);

        // An unlock still ends the lock, and a row after it ran out starts
        // a new one.
        let ledger = [
            lock_row("a", now() - h(100), now() + h(68)),
            unlock_row("a", now() - h(20), now() + h(68)),
            lock_row("a", now() - h(4), now() - h(1)),
        ];
        let e = run(&config(), &seats, &ledger, &[], &[]);
        let w = e.pools[0].week.as_ref().unwrap();
        assert_eq!(w.started_at, Some(now() - h(20)));
        let s = e.pools[0].short.as_ref().unwrap();
        assert_eq!(s.anchor, ANCHOR_LOCK);
    }

    #[test]
    fn only_the_running_locks_own_rows_make_it_weekly() {
        let seats = [seat("a", Some("example.com"))];
        let until = now() + h(4);
        let table = [running("a", None, now() - h(1), until)];
        // A weekly lock that ran out before this short one was installed is
        // another lock.
        let ledger = [
            lock_row("a", now() - h(200), now() - h(32)),
            lock_row("a", now() - h(1), until),
        ];
        let e = run(&config(), &seats, &ledger, &[], &table);
        assert!(e.pools[0].short.as_ref().unwrap().limited);
        // So is one lifted before it.
        let ledger = [
            lock_row("a", now() - h(30), now() + h(138)),
            unlock_row("a", now() - h(2), now() + h(138)),
            lock_row("a", now() - h(1), until),
        ];
        let e = run(&config(), &seats, &ledger, &[], &table);
        assert!(e.pools[0].short.as_ref().unwrap().limited);
        // A weekly row on another key (one model) says nothing about the
        // account-wide lock.
        let mut other = lock_row("a", now() - h(30), now() + h(138));
        other.entry.model = Some("gemini-3-pro".into());
        let ledger = [other, lock_row("a", now() - h(1), until)];
        let e = run(&config(), &seats, &ledger, &[], &table);
        assert!(e.pools[0].short.as_ref().unwrap().limited);
    }

    #[test]
    fn use_older_than_a_week_is_never_read() {
        let ledger = [grant("a", now() - h(169), "gemini-3-flash", 1_000_000)];
        let e = run(
            &config(),
            &[seat("a", Some("example.com"))],
            &ledger,
            &[],
            &[],
        );
        assert_eq!(e.pools[0].week.as_ref().unwrap().used_tokens, 0);
        assert!(e.grant_rollups.is_empty());
    }

    #[test]
    fn short_window_starts_after_a_lock_ends() {
        let ended = now() - h(2);
        let ledger = [
            lock_row("a", ended - h(3), ended),
            grant("a", now() - h(4), "gemini-3-flash", 400_000),
            grant("a", now() - h(1), "gemini-3-flash", 200_000),
        ];
        let e = run(
            &config(),
            &[seat("a", Some("example.com"))],
            &ledger,
            &[],
            &[],
        );
        let s = e.pools[0].short.as_ref().unwrap();
        assert_eq!(s.anchor, ANCHOR_LOCK);
        assert_eq!(s.used_tokens, 200_000);
        assert_eq!(s.remaining_pct, 80.0);
        assert_eq!(s.started_at, Some(now() - h(1)));
        assert_eq!(s.resets_at, Some(now() - h(1) + h(5)));
    }

    #[test]
    fn use_over_budget_clamps_to_nothing_left() {
        let ledger = [grant("a", now() - h(1), "gemini-3-flash", 1_500_000)];
        let e = run(
            &config(),
            &[seat("a", Some("example.com"))],
            &ledger,
            &[],
            &[],
        );
        let s = e.pools[0].short.as_ref().unwrap();
        assert!(s.over_budget);
        assert!(!s.limited);
        assert_eq!(s.remaining_pct, 0.0);
        assert_eq!(s.exhausts_at, None);
        let b = e.seats["a"]
            .buckets
            .iter()
            .find(|b| b.key.kind == BucketKind::FamilyFiveHour)
            .unwrap();
        assert_eq!(b.used_pct, 100.0);
    }

    #[test]
    fn pools_follow_domains_profiles_and_membership() {
        let mut cfg = config();
        cfg.profiles.insert(
            "big".into(),
            TeamEstimateProfile {
                short_window_tokens: None,
                weekly_tokens: Some(50_000_000),
            },
        );
        cfg.domains.insert("Example.ORG".into(), "big".into());
        let mut other_tier = seat("c", Some("example.net"));
        other_tier.plan_tier = "ws-gemini-teams-standard-tier".into();
        let mut disabled = seat("d", Some("example.com"));
        disabled.enabled = false;
        let mut personal = seat("e", Some("example.com"));
        personal.plan_tier = "g1-ultra-tier".into();
        let seats = [
            seat("a", Some("example.com")),
            seat("b", Some(" example.org ")),
            other_tier,
            disabled,
            personal,
            seat("f", None),
        ];
        let e = run(&cfg, &seats, &[], &[], &[]);
        let domains: Vec<&str> = e.pools.iter().map(|p| p.domain.as_str()).collect();
        // No profile for example.net's tier: no pool.
        assert_eq!(domains, vec!["example.com", "example.org"]);
        assert_eq!(e.pools[0].profile, "standard");
        assert_eq!(e.pools[0].seats, vec!["a"]);
        // The domain mapping wins over the tier.
        assert_eq!(e.pools[1].profile, "big");
        assert!(e.pools[1].short.is_none());
        assert_eq!(e.pools[1].week.as_ref().unwrap().budget_tokens, 50_000_000);
        // A seat without a domain, a disabled one and a non-Workspace one
        // are left out.
        for id in ["c", "d", "e", "f"] {
            assert!(!e.seats.contains_key(id), "{id}");
        }
        assert_eq!(e.seats["b"].buckets.len(), 1);
    }

    #[test]
    fn burn_sets_the_run_out_time() {
        // 2.4M tokens in the last day: burn 0.6 * 100k + 0.4 * 2.4M / 168.
        let ledger: Vec<LedgerRow> = (1..=24)
            .map(|i| {
                grant(
                    "a",
                    now() - h(i) + Duration::minutes(30),
                    "gemini-3-flash",
                    100_000,
                )
            })
            .collect();
        let e = run(
            &config(),
            &[seat("a", Some("example.com"))],
            &ledger,
            &[],
            &[],
        );
        let p = &e.pools[0];
        let burn = 0.6 * 100_000.0 + 0.4 * 2_400_000.0 / 168.0;
        assert!((p.burn_tokens_per_hour - burn).abs() < 0.1, "{p:?}");
        let w = p.week.as_ref().unwrap();
        let hours_left = 7_600_000.0 / burn;
        let at = w.exhausts_at.unwrap();
        let got = (at - now()).num_seconds() as f64 / 3600.0;
        assert!((got - hours_left).abs() < 0.01, "{got} vs {hours_left}");
        // The short window resets before it would run out.
        let s = p.short.as_ref().unwrap();
        assert!(s.resets_at.is_some());
        assert_eq!(s.exhausts_at, None);
        // No burn, no run-out.
        let e = run(&config(), &[seat("a", Some("example.com"))], &[], &[], &[]);
        assert_eq!(e.pools[0].burn_tokens_per_hour, 0.0);
        assert_eq!(e.pools[0].week.as_ref().unwrap().exhausts_at, None);
    }

    #[test]
    fn usd_rate_override_derived_and_fallback() {
        let seats = [
            seat("a", Some("example.com")),
            seat("b", Some("example.org")),
        ];
        let ledger = [grant("a", now() - h(2), "gemini-3-flash", 2_000_000)];
        // Derived from the pool's own priced use: $1 per million.
        let e = run(&config(), &seats, &ledger, &[], &[]);
        assert_eq!(e.pools[0].usd_per_mtok, Some(1.0));
        // example.org has no use of its own: every pool's ratio.
        assert_eq!(e.pools[1].usd_per_mtok, Some(1.0));
        // Per-seat caps: budget x rate / active seats.
        assert_eq!(e.seats["a"].cap_7d_usd, Some(10.0));
        assert_eq!(e.seats["a"].cap_5h_usd, Some(1.0));
        // The configured rate wins.
        let mut cfg = config();
        cfg.usd_per_mtok = 2.5;
        let e = run(&cfg, &seats, &ledger, &[], &[]);
        assert_eq!(e.pools[0].usd_per_mtok, Some(2.5));
        assert_eq!(e.seats["a"].cap_7d_usd, Some(25.0));
        // No priced use anywhere: no rate, no caps.
        let e = estimate_pools(
            &TeamEstimateInput {
                now: now(),
                config: &config(),
                seats: &seats,
                ledger: &ledger,
                rollups: &[],
                running_locks: &[],
            },
            &unpriced,
        );
        assert_eq!(e.pools[0].usd_per_mtok, None);
        assert_eq!(e.seats["a"].cap_7d_usd, None);
        // No active seat: nothing to split the budget over.
        let mut idle = seat("a", Some("example.com"));
        idle.active = false;
        let e = run(&config(), &[idle], &ledger, &[], &[]);
        assert_eq!(e.pools[0].active_seats, 0);
        assert_eq!(e.seats["a"].cap_7d_usd, None);
    }

    #[test]
    fn grant_tokens_become_priced_hourly_rollups() {
        let at = now() - h(2) + Duration::minutes(10);
        let ledger = [
            grant("a", at, "gemini-3-flash", 1_000_000),
            grant("a", at + Duration::minutes(5), "gemini-3-flash", 1_000_000),
            grant("z", at, "gemini-3-flash", 1_000_000),
        ];
        let e = run(
            &config(),
            &[seat("a", Some("example.com"))],
            &ledger,
            &[],
            &[],
        );
        assert_eq!(e.grant_rollups.len(), 1);
        let r = &e.grant_rollups[0];
        assert_eq!(r.target, "acct:a");
        assert_eq!(r.hour, floor_hour(at));
        assert_eq!(r.input_tokens, 2_000_000);
        assert_eq!(r.requests, 2);
        assert!((r.api_equiv_usd - 2.0).abs() < 1e-9);
    }

    /// A report covers a whole lease, so the limit on one request's count
    /// does not apply to it.
    #[test]
    fn a_grant_report_above_the_request_limit_keeps_its_full_value() {
        let n = 3 * crate::usage::MAX_TOKEN_COUNT;
        let e = run(
            &config(),
            &[seat("a", Some("example.com"))],
            &[grant("a", now() - h(2), "gemini-3-flash", n)],
            &[],
            &[],
        );
        assert_eq!(e.grant_rollups.len(), 1);
        let r = &e.grant_rollups[0];
        assert_eq!(r.input_tokens, n);
        assert!((r.api_equiv_usd - 3_000.0).abs() < 1e-6, "{r:?}");
        assert_eq!(e.pools[0].week.as_ref().unwrap().used_tokens, n);
    }

    /// Reports go up to `i64::MAX` a field: three in one hour pass `u64::MAX`.
    #[test]
    fn absurd_grant_reports_saturate() {
        const HUGE: u64 = 9_000_000_000_000_000_000;
        let at = now() - h(2) + Duration::minutes(10);
        let ledger: Vec<LedgerRow> = (0..3)
            .map(|n| {
                let mut r = grant("a", at + Duration::minutes(n), "gemini-3-flash", HUGE);
                r.entry.usage = Some(ReportedUsage {
                    input: Some(HUGE),
                    output: Some(HUGE),
                    cache_read: Some(HUGE),
                    cache_write: Some(HUGE),
                    reasoning: Some(HUGE),
                    requests: Some(HUGE),
                });
                r
            })
            .collect();
        let e = run(
            &config(),
            &[seat("a", Some("example.com"))],
            &ledger,
            &[],
            &[],
        );
        assert_eq!(e.grant_rollups.len(), 1);
        let r = &e.grant_rollups[0];
        assert_eq!(r.requests, u64::MAX);
        assert_eq!(r.input_tokens, u64::MAX);
        assert_eq!(r.output_tokens, u64::MAX);
        assert_eq!(r.reasoning_tokens, u64::MAX);
        assert_eq!(r.cache_read_tokens, u64::MAX);
        assert_eq!(r.cache_write_tokens, u64::MAX);
        assert!(r.api_equiv_usd.is_finite());
        let week = e.pools[0].week.as_ref().unwrap();
        assert_eq!(week.used_tokens, u64::MAX);
        assert_eq!(week.remaining_pct, 0.0);
        assert!(e.seats.contains_key("a"));
    }

    #[test]
    fn config_validation() {
        let ok = config();
        assert!(ok.validate().is_ok());
        let mut c = config();
        c.short_window_hours = 0;
        assert!(c.validate().is_err());
        c.short_window_hours = 25;
        assert!(c.validate().is_err());
        let mut c = config();
        c.weekly_lock_min_hours = 5;
        assert!(c.validate().is_err());
        let mut c = config();
        c.usd_per_mtok = f64::NAN;
        assert!(c.validate().is_err());
        c.usd_per_mtok = -1.0;
        assert!(c.validate().is_err());
        let mut c = config();
        c.profiles
            .insert("empty".into(), TeamEstimateProfile::default());
        assert!(c.validate().is_err());
        let mut c = config();
        c.profiles.get_mut("standard").unwrap().weekly_tokens = Some(0);
        assert!(c.validate().is_err());
        let mut c = config();
        c.domains.insert("example.com".into(), "missing".into());
        assert!(c.validate().is_err());
        let mut c = config();
        c.domains.insert("example.com".into(), "standard".into());
        c.domains.insert("EXAMPLE.com".into(), "standard".into());
        assert!(c.validate().is_err());
    }

    #[test]
    fn config_parses_and_absent_is_off() {
        let off: crate::RouterConfig = toml::from_str("").unwrap();
        assert!(off.estimates.workspace_team_enabled().is_none());
        assert!(off.estimates.is_default());
        let text = r#"
[estimates.workspace_team]
short_window_hours = 5

[estimates.workspace_team.profiles.team-default]
short_window_tokens = 100_000_000
weekly_tokens = 1_000_000_000

[estimates.workspace_team.tiers]
"ws-gemini-teams-premium-tier" = "team-default"

[estimates.workspace_team.domains]
"example.com" = "team-default"
"#;
        let cfg: crate::RouterConfig = toml::from_str(text).unwrap();
        cfg.validate().unwrap();
        let w = cfg.estimates.workspace_team_enabled().unwrap();
        assert!(w.enabled, "on by default once the section exists");
        assert_eq!(w.weekly_lock_min_hours, 144);
        assert_eq!(
            w.profiles["team-default"].weekly_tokens,
            Some(1_000_000_000)
        );
        assert_eq!(w.profile_for("example.com", "other"), Some("team-default"));
        let off: crate::RouterConfig =
            toml::from_str("[estimates.workspace_team]\nenabled = false\n").unwrap();
        assert!(off.estimates.workspace_team_enabled().is_none());
        // Unknown keys are refused, not ignored.
        assert!(
            toml::from_str::<crate::RouterConfig>("[estimates.workspace_team]\nshort_hours = 5\n")
                .is_err()
        );
    }
}
