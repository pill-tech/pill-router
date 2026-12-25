//! Banked reset grants, consume policy, and the redeemer abstraction.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::config::AccountConfig;
use crate::provider::SubscriptionProvider;

/// Which models a grant applies to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "value")]
pub enum GrantScope {
    AllModels,
    /// Model or family (e.g. `fable`, `claude_gpt`).
    Scoped(String),
}

/// Which windows a redemption clears.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum GrantClears {
    FiveHour,
    SevenDay,
    ScopedWeekly,
}

/// A normalized banked-reset grant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BankedGrant {
    pub id: String,
    pub account_id: String,
    pub provider: SubscriptionProvider,
    #[serde(default)]
    pub label: String,
    pub scope: GrantScope,
    pub clears: Vec<GrantClears>,
    /// Anthropic scoped grants hand consumed weekly share back.
    #[serde(default)]
    pub gives_back_weekly: bool,
    /// OpenAI semantics: redemption restarts the 7d clock at `now + 7d`,
    /// forfeiting the upcoming natural refill.
    #[serde(default)]
    pub restarts_week: bool,
    /// Provider only accepts redemption at/near the limit.
    #[serde(default)]
    pub requires_limit: bool,
    #[serde(default)]
    pub starts_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub cooldown_until: Option<DateTime<Utc>>,
    #[serde(default = "default_true")]
    pub usable_now: bool,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub unavailable_reason: Option<String>,
    #[serde(default = "default_one")]
    pub resets_left: u32,
}

fn default_true() -> bool {
    true
}
fn default_one() -> u32 {
    1
}

impl BankedGrant {
    /// Whether the grant can be redeemed at `at` (ignoring `requires_limit`).
    pub fn redeemable_at(&self, at: DateTime<Utc>) -> bool {
        if self.paused || self.resets_left == 0 || self.unavailable_reason.is_some() {
            return false;
        }
        if self.starts_at.is_some_and(|s| at < s) {
            return false;
        }
        if self.expires_at.is_some_and(|e| at >= e) {
            return false;
        }
        if self.cooldown_until.is_some_and(|c| at < c) {
            return false;
        }
        true
    }

    pub fn clears(&self, c: GrantClears) -> bool {
        self.clears.contains(&c)
    }
}

/// Per-provider or per-grant override.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConsumeMode {
    #[default]
    Inherit,
    Auto,
    SuggestOnly,
    Hold,
}

/// The resolved behaviour for one grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveConsume {
    Auto,
    SuggestOnly,
    Hold,
}

/// Default [`ResetPolicyConfig::jit_lead_minutes`].
pub const DEFAULT_JIT_LEAD_MINUTES: u32 = 10;
/// Default [`ResetPolicyConfig::jit_min_refill_minutes`].
pub const DEFAULT_JIT_MIN_REFILL_MINUTES: u32 = 60;

/// Auto-consume policy. **ON by default.**
///
/// Automatic redemption is just in time: a reset is spent only when a pool
/// has run out, or is projected to within `jit_lead_minutes`, one at a
/// time, on the blocked account whose limit refills last (never one that
/// refills within `jit_min_refill_minutes`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResetPolicyConfig {
    pub auto_consume_enabled: bool,
    pub per_provider: BTreeMap<SubscriptionProvider, ConsumeMode>,
    pub per_grant: BTreeMap<String, ConsumeMode>,
    /// A pool whose capacity runs out within this many minutes at the
    /// current burn rate counts as run out.
    pub jit_lead_minutes: u32,
    /// An account whose blocking limit refills on its own within this many
    /// minutes is never reset: the pool waits for it instead.
    pub jit_min_refill_minutes: u32,
}

impl Default for ResetPolicyConfig {
    fn default() -> Self {
        Self {
            auto_consume_enabled: true,
            per_provider: BTreeMap::new(),
            per_grant: BTreeMap::new(),
            jit_lead_minutes: DEFAULT_JIT_LEAD_MINUTES,
            jit_min_refill_minutes: DEFAULT_JIT_MIN_REFILL_MINUTES,
        }
    }
}

impl ResetPolicyConfig {
    /// Resolution order:
    /// 1. `Hold` anywhere (grant or provider) always wins: nothing is spent.
    /// 2. The global switch is an instant pause: when OFF, nothing auto-spends.
    /// 3. Otherwise the most specific non-`Inherit` override applies (grant, then
    ///    provider), defaulting to `Auto`.
    pub fn effective(&self, provider: SubscriptionProvider, grant_id: &str) -> EffectiveConsume {
        let grant = self.per_grant.get(grant_id).copied().unwrap_or_default();
        let prov = self
            .per_provider
            .get(&provider)
            .copied()
            .unwrap_or_default();
        if grant == ConsumeMode::Hold
            || (grant == ConsumeMode::Inherit && prov == ConsumeMode::Hold)
        {
            return EffectiveConsume::Hold;
        }
        if !self.auto_consume_enabled {
            return EffectiveConsume::SuggestOnly;
        }
        let specific = if grant != ConsumeMode::Inherit {
            grant
        } else {
            prov
        };
        match specific {
            ConsumeMode::Inherit | ConsumeMode::Auto => EffectiveConsume::Auto,
            ConsumeMode::SuggestOnly => EffectiveConsume::SuggestOnly,
            ConsumeMode::Hold => EffectiveConsume::Hold,
        }
    }
}

/// Outcome from a provider redemption call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum RedeemOutcome {
    /// Provider confirmed the redemption.
    Redeemed { detail: String },
    /// The provider judged this request id and said no (not at limit, nothing
    /// to reset...). That settles every try under it; the next one takes a
    /// new id.
    Rejected { reason: String },
    /// Transport failure / unknown result. Must retry with the *same* request id.
    Ambiguous { reason: String },
    /// This call cannot have redeemed anything: it failed before the request,
    /// or the provider did not take the account's sign-in. It says nothing
    /// about an earlier try under the same request id. When the account needs
    /// signing in again, the reason is a [`sign_in_needed_detail`].
    NotSent { reason: String },
    /// The provider turned the call away without judging the request id
    /// (forbidden, no such endpoint, a malformed request, an account that is
    /// not eligible now). Nothing was redeemed, and like [`Self::NotSent`] it
    /// says nothing about an earlier try under the same request id.
    Refused { reason: String },
}

/// How a try that sent nothing starts in the stored detail of a redemption
/// (after the note of an earlier try, if there is one). It tells such a try
/// from one the provider turned down, so no reason for
/// [`RedeemOutcome::Rejected`] or [`RedeemOutcome::Refused`] may start with it.
pub const NOT_SENT_PREFIX: &str = "not sent: ";

/// Comes right after [`NOT_SENT_PREFIX`] when nothing was sent because the
/// account needs to be signed in again.
pub const SIGN_IN_NEEDED_PREFIX: &str = "sign-in needed: ";

/// `why` with [`NOT_SENT_PREFIX`] in front, unless it is there already.
pub fn not_sent_detail(why: impl std::fmt::Display) -> String {
    let why = why.to_string();
    if why.starts_with(NOT_SENT_PREFIX) {
        why
    } else {
        format!("{NOT_SENT_PREFIX}{why}")
    }
}

/// `why` as the detail of a try that sent nothing because the account needs
/// to be signed in again.
pub fn sign_in_needed_detail(why: impl std::fmt::Display) -> String {
    not_sent_detail(format!("{SIGN_IN_NEEDED_PREFIX}{why}"))
}

/// The longest one [`GrantRedeemer::redeem`] call may run. The requests it
/// makes add up to 210 s at most (two token renewals and an organization
/// lookup of 30 s each, two tries of 60 s), and it may wait for another
/// renewal of the same token. A call cut off here counts as unclear.
pub const REDEEM_CALL_MAX: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// The longest a [`GrantStateProbe`] may take before an unfinished attempt is
/// sent again: one poll of the account.
pub const GRANT_CHECK_MAX: std::time::Duration = std::time::Duration::from_secs(25);

/// Implemented by provider-specific grant redeemers (Anthropic, OpenAI...).
#[async_trait]
pub trait GrantRedeemer: Send + Sync {
    /// Redeem `grant` for `account`. Implementations must forward `request_id`
    /// as the upstream idempotency key so a retry never double-spends.
    async fn redeem(
        &self,
        account: &AccountConfig,
        grant: &BankedGrant,
        request_id: &str,
    ) -> RedeemOutcome;

    /// How long the provider's redeem endpoint is still being skipped
    /// (it answered "not available"), if it is. Nothing is sent until then,
    /// so automatic spends wait instead of logging a refusal per try.
    fn cooling_down(&self) -> Option<std::time::Duration> {
        None
    }
}

/// Fresh provider view of a grant, used to reconcile an ambiguous or
/// interrupted redemption before it is ever re-sent.
#[async_trait]
pub trait GrantStateProbe: Send + Sync {
    /// Fresh provider view of the grant (`None` = grant gone/consumed). An
    /// error when the provider does not say whether it is gone, or how many
    /// resets it has left.
    async fn current_grant(
        &self,
        account: &AccountConfig,
        grant_id: &str,
    ) -> crate::error::CoreResult<Option<BankedGrant>>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn auto_consume_on_by_default() {
        let p = ResetPolicyConfig::default();
        assert!(p.auto_consume_enabled);
        assert_eq!(
            p.effective(SubscriptionProvider::Codex, "g1"),
            EffectiveConsume::Auto
        );
    }

    #[test]
    fn precedence() {
        let mut p = ResetPolicyConfig::default();
        p.per_provider
            .insert(SubscriptionProvider::Codex, ConsumeMode::SuggestOnly);
        assert_eq!(
            p.effective(SubscriptionProvider::Codex, "g1"),
            EffectiveConsume::SuggestOnly
        );
        p.per_grant.insert("g1".into(), ConsumeMode::Auto);
        assert_eq!(
            p.effective(SubscriptionProvider::Codex, "g1"),
            EffectiveConsume::Auto
        );
        p.per_grant.insert("g2".into(), ConsumeMode::Hold);
        assert_eq!(
            p.effective(SubscriptionProvider::ClaudeCode, "g2"),
            EffectiveConsume::Hold
        );
        p.auto_consume_enabled = false;
        assert_eq!(
            p.effective(SubscriptionProvider::Codex, "g1"),
            EffectiveConsume::SuggestOnly
        );
        assert_eq!(
            p.effective(SubscriptionProvider::ClaudeCode, "g2"),
            EffectiveConsume::Hold
        );
        p.per_provider
            .insert(SubscriptionProvider::Muse, ConsumeMode::Hold);
        p.auto_consume_enabled = true;
        assert_eq!(
            p.effective(SubscriptionProvider::Muse, "gx"),
            EffectiveConsume::Hold
        );
    }

    #[test]
    fn a_not_sent_detail_is_marked_once() {
        let marked = not_sent_detail("no token");
        assert_eq!(marked, "not sent: no token");
        assert_eq!(not_sent_detail(&marked), marked);
        let marked = sign_in_needed_detail("no token");
        assert_eq!(marked, "not sent: sign-in needed: no token");
        assert_eq!(not_sent_detail(&marked), marked);
    }

    #[test]
    fn redeemable_window() {
        let now = Utc::now();
        let mut g = BankedGrant {
            id: "g".into(),
            account_id: "a".into(),
            provider: SubscriptionProvider::ClaudeCode,
            label: String::new(),
            scope: GrantScope::AllModels,
            clears: vec![GrantClears::SevenDay],
            gives_back_weekly: false,
            restarts_week: false,
            requires_limit: false,
            starts_at: Some(now + Duration::hours(1)),
            expires_at: Some(now + Duration::days(2)),
            cooldown_until: None,
            usable_now: true,
            paused: false,
            unavailable_reason: None,
            resets_left: 1,
        };
        assert!(!g.redeemable_at(now));
        assert!(g.redeemable_at(now + Duration::hours(2)));
        assert!(!g.redeemable_at(now + Duration::days(3)));
        g.paused = true;
        assert!(!g.redeemable_at(now + Duration::hours(2)));
    }
}
