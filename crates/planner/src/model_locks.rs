//! Hard locks on single models, folded into whether an account can serve its
//! provider's demand at all.
//!
//! The router locks an (account, model) pair when that account cannot serve
//! the model: its plan does not include it, or the model is out on that
//! account for a while. Such an account keeps serving its other models, so a
//! lock on one model never takes the whole account out. Only when the models
//! it is locked on carry at least [`LOCKOUT_DEMAND_COVERAGE`] of what its
//! provider's accounts served lately does it stop counting: until enough of
//! those locks end, or for the whole horizon when its plan excludes that
//! share. Models are weighed by the value served on them, so a rarely used
//! model left unlocked never hides that the account cannot serve the bulk of
//! the work. A provider whose accounts served nothing lately has no demanded
//! models, and nothing is taken out.

use chrono::{DateTime, Duration, Utc};
use std::collections::{BTreeMap, BTreeSet};

use pill_router_core::provider::SubscriptionProvider;

use crate::types::{ModelLock, PlannerInput};

/// How long recent usage names the models a provider is asked for: the same
/// week the demand forecast reads.
const DEMANDED_MODELS_WINDOW_HOURS: i64 = 168;

/// Share of a provider's recent demand an account must be locked on to stop
/// counting: one that can still serve more than the rest serves.
pub const LOCKOUT_DEMAND_COVERAGE: f64 = 0.90;

/// Tolerance on [`LOCKOUT_DEMAND_COVERAGE`] comparisons.
const COVERAGE_EPS: f64 = 1e-9;

/// Why an account cannot serve its provider's demand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelLockout {
    /// Its locks cover enough demand until then.
    Until(DateTime<Utc>),
    /// Its plan excludes enough of the demanded models.
    PlanExcluded,
}

/// Each provider's recent demand per canonical model (lowercased): the
/// API-equivalent value its own accounts served on that model over the last
/// week, or their request counts when no row carries a value. Only rows
/// served by a configured account count: work that went to a paid API, or
/// that no account took, was never theirs to serve. Providers whose weights
/// add up to nothing are left out.
pub fn demanded_model_weights(
    input: &PlannerInput,
) -> BTreeMap<SubscriptionProvider, BTreeMap<String, f64>> {
    let providers: BTreeMap<&str, SubscriptionProvider> = input
        .accounts
        .iter()
        .map(|a| (a.id.as_str(), a.provider))
        .collect();
    let since = input.now - Duration::hours(DEMANDED_MODELS_WINDOW_HOURS);
    type Weights = BTreeMap<SubscriptionProvider, BTreeMap<String, f64>>;
    let (mut usd, mut requests): (Weights, Weights) = Default::default();
    for r in &input.usage {
        if r.hour < since || r.hour > input.now {
            continue;
        }
        let model = r.model.trim();
        if model.is_empty() {
            continue;
        }
        let Some(provider) = r
            .target
            .strip_prefix("acct:")
            .and_then(|id| providers.get(id))
        else {
            continue;
        };
        let model = model.to_ascii_lowercase();
        let value = if r.api_equiv_usd.is_finite() {
            r.api_equiv_usd.max(0.0)
        } else {
            0.0
        };
        *usd.entry(*provider)
            .or_default()
            .entry(model.clone())
            .or_default() += value;
        *requests
            .entry(*provider)
            .or_default()
            .entry(model)
            .or_default() += r.requests as f64;
    }
    let total = |m: &BTreeMap<String, f64>| m.values().sum::<f64>();
    let mut out = BTreeMap::new();
    for (provider, by_usd) in usd {
        let weights = if total(&by_usd) > 0.0 {
            by_usd
        } else {
            requests.remove(&provider).unwrap_or_default()
        };
        let weights: BTreeMap<String, f64> =
            weights.into_iter().filter(|(_, w)| *w > 0.0).collect();
        if total(&weights) > 0.0 {
            out.insert(provider, weights);
        }
    }
    out
}

/// The lock on `model` that lasts longest (a plan exclusion first), among
/// `locks` still active at `now`.
fn lock_on(
    locks: &BTreeMap<String, ModelLock>,
    model: &str,
    now: DateTime<Utc>,
) -> Option<ModelLock> {
    locks
        .iter()
        .filter(|(m, l)| m.trim().eq_ignore_ascii_case(model) && l.until > now)
        .map(|(_, l)| *l)
        .max_by_key(|l| (l.plan_excluded, l.until))
}

/// Accounts that cannot serve their provider's demand, from
/// [`PlannerInput::active_model_locks`] weighed by
/// [`demanded_model_weights`]:
/// - plan exclusions covering at least [`LOCKOUT_DEMAND_COVERAGE`] of it:
///   [`ModelLockout::PlanExcluded`];
/// - else locks of any kind covering that share: [`ModelLockout::Until`] the
///   first moment the share still locked drops below it, as the temporary
///   locks end soonest first;
/// - else nothing: the account still serves enough of the work.
pub fn model_lockouts(input: &PlannerInput) -> BTreeMap<String, ModelLockout> {
    let mut out = BTreeMap::new();
    if input.active_model_locks.is_empty() {
        return out;
    }
    let now = input.now;
    let demanded = demanded_model_weights(input);
    let threshold = LOCKOUT_DEMAND_COVERAGE - COVERAGE_EPS;
    for a in &input.accounts {
        let Some(locks) = input.active_model_locks.get(&a.id) else {
            continue;
        };
        let Some(weights) = demanded.get(&a.provider) else {
            continue;
        };
        let total: f64 = weights.values().sum();
        if total <= 0.0 {
            continue;
        }
        let (mut plan_excluded, mut locked) = (0.0, 0.0);
        let mut temporary: Vec<(DateTime<Utc>, f64)> = Vec::new();
        for (model, w) in weights {
            let Some(l) = lock_on(locks, model, now) else {
                continue;
            };
            locked += w;
            if l.plan_excluded {
                plan_excluded += w;
            } else {
                temporary.push((l.until, *w));
            }
        }
        let lockout = if plan_excluded / total >= threshold {
            ModelLockout::PlanExcluded
        } else if locked / total >= threshold {
            temporary.sort_by(|x, y| x.0.cmp(&y.0).then(y.1.total_cmp(&x.1)));
            let mut remaining = locked;
            let mut frees_at = temporary.last().map(|(t, _)| *t);
            for (until, w) in &temporary {
                remaining -= w;
                if remaining / total < threshold {
                    frees_at = Some(*until);
                    break;
                }
            }
            match frees_at {
                Some(t) => ModelLockout::Until(t),
                // Unreachable: without a temporary lock, the locked share is
                // the plan-excluded one, which fell short.
                None => continue,
            }
        } else {
            continue;
        };
        out.insert(a.id.clone(), lockout);
    }
    out
}

/// `account_locks` with every temporary [`ModelLockout`] added: an account
/// under both serves again only once both end.
pub fn with_model_lockouts(
    account_locks: &BTreeMap<String, DateTime<Utc>>,
    lockouts: &BTreeMap<String, ModelLockout>,
) -> BTreeMap<String, DateTime<Utc>> {
    let mut out = account_locks.clone();
    for (id, l) in lockouts {
        if let ModelLockout::Until(t) = l {
            let e = out.entry(id.clone()).or_insert(*t);
            *e = (*e).max(*t);
        }
    }
    out
}

/// Accounts whose plan excludes the bulk of their provider's demand.
pub fn plan_excluded_accounts(lockouts: &BTreeMap<String, ModelLockout>) -> BTreeSet<String> {
    lockouts
        .iter()
        .filter(|(_, l)| **l == ModelLockout::PlanExcluded)
        .map(|(id, _)| id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::config::AccountConfig;
    use pill_router_core::usage::UsageRollup;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-07T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn acct(id: &str) -> AccountConfig {
        AccountConfig {
            id: id.into(),
            provider: SubscriptionProvider::Codex,
            label: String::new(),
            enabled: true,
            http_oauth_enabled: false,
            plan_tier: "pro".into(),
            priority: 0,
            weight: 1,
        }
    }

    fn row(h_ago: i64, model: &str, target: &str, usd: f64, requests: u64) -> UsageRollup {
        UsageRollup {
            hour: now() - Duration::hours(h_ago),
            model: model.into(),
            target: target.into(),
            requests,
            api_equiv_usd: usd,
            ..Default::default()
        }
    }

    fn lock(h: i64, plan_excluded: bool) -> ModelLock {
        ModelLock {
            until: now() + Duration::hours(h),
            plan_excluded,
        }
    }

    /// `codex-pro` served `usage` (model, USD); `codex-free` holds `locks`.
    fn input(usage: &[(&str, f64)], locks: &[(&str, ModelLock)]) -> PlannerInput {
        let mut i = PlannerInput::new(now());
        i.accounts = vec![acct("codex-pro"), acct("codex-free")];
        i.usage = usage
            .iter()
            .map(|(m, usd)| row(2, m, "acct:codex-pro", *usd, 1))
            .collect();
        i.active_model_locks.insert(
            "codex-free".into(),
            locks.iter().map(|(m, l)| (m.to_string(), *l)).collect(),
        );
        i
    }

    const EVEN: &[(&str, f64)] = &[("gpt-6.1-terra", 1.0), ("gpt-6.3-astra", 1.0)];

    fn lockout(i: &PlannerInput) -> Option<ModelLockout> {
        model_lockouts(i).get("codex-free").copied()
    }

    #[test]
    fn demand_is_weighed_by_value_served_on_the_providers_own_accounts() {
        let mut i = input(EVEN, &[]);
        i.usage.extend([
            // Older than a week.
            row(200, "gpt-old", "acct:codex-pro", 50.0, 1),
            // Served by a paid API or no known account: never the accounts'.
            row(2, "gpt-oss-120b", "api:openrouter", 500.0, 9),
            row(2, "gpt-6.1-terra", "acct:gone", 500.0, 9),
            row(2, "gpt-6.1-terra", "", 500.0, 9),
            // Twice, in another case: one model.
            row(3, "GPT-6.3-astra", "acct:codex-free", 2.0, 1),
        ]);
        let d = demanded_model_weights(&i);
        assert_eq!(
            d[&SubscriptionProvider::Codex],
            BTreeMap::from([
                ("gpt-6.1-terra".to_string(), 1.0),
                ("gpt-6.3-astra".to_string(), 3.0),
            ])
        );
        // Without any value, request counts weigh the models.
        let mut i = input(&[("gpt-6.1-terra", 0.0), ("gpt-6.3-astra", 0.0)], &[]);
        i.usage[0].requests = 3;
        let d = demanded_model_weights(&i);
        assert_eq!(
            d[&SubscriptionProvider::Codex],
            BTreeMap::from([
                ("gpt-6.1-terra".to_string(), 3.0),
                ("gpt-6.3-astra".to_string(), 1.0),
            ])
        );
        // Nothing served: no demanded models.
        assert!(demanded_model_weights(&input(&[], &[])).is_empty());
    }

    #[test]
    fn plan_locks_on_the_bulk_of_demand_exclude_the_account() {
        let i = input(
            EVEN,
            &[
                ("gpt-6.1-terra", lock(1, true)),
                ("GPT-6.3-astra", lock(1, true)),
            ],
        );
        let l = model_lockouts(&i);
        assert_eq!(l.get("codex-free"), Some(&ModelLockout::PlanExcluded));
        assert!(!l.contains_key("codex-pro"));
        assert_eq!(
            plan_excluded_accounts(&l),
            BTreeSet::from(["codex-free".to_string()])
        );
        // Plan exclusions are no timed lock.
        assert!(with_model_lockouts(&BTreeMap::new(), &l).is_empty());
    }

    #[test]
    fn paid_api_use_of_a_same_family_model_never_defeats_the_exclusion() {
        let mut i = input(
            EVEN,
            &[
                ("gpt-6.1-terra", lock(1, true)),
                ("gpt-6.3-astra", lock(1, true)),
            ],
        );
        i.usage
            .push(row(2, "gpt-oss-120b", "api:openrouter", 1_000.0, 500));
        assert_eq!(lockout(&i), Some(ModelLockout::PlanExcluded));
    }

    #[test]
    fn a_rarely_used_unlocked_model_never_defeats_the_exclusion() {
        // The live shape: two models carry 98% of the value; the tail is
        // never tried on the free account, so it holds no lock there.
        let usage = [
            ("gpt-6.1-terra", 180.0),
            ("gpt-6.3-astra", 194.0),
            ("gpt-6.2-sol", 3.0),
            ("gpt-6.2-astra", 0.06),
            ("gpt-6-luna", 0.0),
        ];
        let i = input(
            &usage,
            &[
                ("gpt-6.1-terra", lock(1, true)),
                ("gpt-6.3-astra", lock(1, true)),
            ],
        );
        assert_eq!(lockout(&i), Some(ModelLockout::PlanExcluded));
    }

    #[test]
    fn an_account_that_still_serves_a_real_share_is_not_taken_out() {
        // Half, and 85%, of the value locked.
        let i = input(EVEN, &[("gpt-6.3-astra", lock(10, true))]);
        assert_eq!(lockout(&i), None);
        let i = input(
            &[("gpt-6.1-terra", 85.0), ("gpt-6.3-astra", 15.0)],
            &[("gpt-6.1-terra", lock(10, true))],
        );
        assert_eq!(lockout(&i), None);
        // An expired lock does not count.
        let i = input(
            EVEN,
            &[
                ("gpt-6.1-terra", lock(-1, true)),
                ("gpt-6.3-astra", lock(10, true)),
            ],
        );
        assert_eq!(lockout(&i), None);
        // No usage: nothing is demanded.
        let i = input(
            &[],
            &[
                ("gpt-6.1-terra", lock(10, true)),
                ("gpt-6.3-astra", lock(10, true)),
            ],
        );
        assert_eq!(lockout(&i), None);
    }

    #[test]
    fn temporary_locks_hold_the_account_until_the_locked_share_drops_below_the_bar() {
        // Two even models: free once the first lock ends.
        let i = input(
            EVEN,
            &[
                ("gpt-6.1-terra", lock(6, false)),
                ("gpt-6.3-astra", lock(3, true)),
            ],
        );
        let l = model_lockouts(&i);
        assert_eq!(
            l.get("codex-free"),
            Some(&ModelLockout::Until(now() + Duration::hours(6)))
        );
        let base = BTreeMap::from([("codex-free".to_string(), now() + Duration::hours(2))]);
        assert_eq!(
            with_model_lockouts(&base, &l)["codex-free"],
            now() + Duration::hours(6)
        );
        // A 2% model coming back early leaves 98% locked: still out until
        // the bulk of the work comes back.
        let usage = [("gpt-6.1-terra", 98.0), ("gpt-6.2-sol", 2.0)];
        let i = input(
            &usage,
            &[
                ("gpt-6.1-terra", lock(6, false)),
                ("gpt-6.2-sol", lock(1, false)),
            ],
        );
        assert_eq!(
            lockout(&i),
            Some(ModelLockout::Until(now() + Duration::hours(6)))
        );
        // 60% until 6h, 38% until 3h, 2% unlocked: at 3h only 60% is still
        // locked, under the bar.
        let usage = [
            ("gpt-6.1-terra", 60.0),
            ("gpt-6.3-astra", 38.0),
            ("gpt-6.2-sol", 2.0),
        ];
        let i = input(
            &usage,
            &[
                ("gpt-6.1-terra", lock(6, false)),
                ("gpt-6.3-astra", lock(3, false)),
            ],
        );
        assert_eq!(
            lockout(&i),
            Some(ModelLockout::Until(now() + Duration::hours(3)))
        );
        // A plan exclusion short of the bar plus a temporary lock: out until
        // the temporary lock ends.
        let usage = [("gpt-6.1-terra", 50.0), ("gpt-6.3-astra", 50.0)];
        let i = input(
            &usage,
            &[
                ("gpt-6.1-terra", lock(1, true)),
                ("gpt-6.3-astra", lock(4, false)),
            ],
        );
        assert_eq!(
            lockout(&i),
            Some(ModelLockout::Until(now() + Duration::hours(4)))
        );
    }
}
