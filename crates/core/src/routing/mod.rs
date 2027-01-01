//! Canonical model routes, routing strategies, session affinity and the model pool router.

mod heal;
mod hints;
mod lock;
mod org;
mod priority;
mod reset_lists;
mod router;
mod session;

pub use heal::{
    GRANT_QUOTA_SETTLE_SECS, LOCK_REASON_GRANT_QUOTA_EXHAUSTED, PLAN_EXCLUDED_HEAL_WAIT_SECS,
    PollHeal, covers_gemini, earliest_poll_heal, has_heal_headroom, heal_windows,
    is_grant_quota_exhausted_lock, weekly_only_gemini,
};
pub use hints::{HintBoard, RoutingHint, RoutingHintKind};
pub use lock::{
    LockChange, LockKind, LockObserver, QuotaLock, QuotaLockTable, TRANSIENT_ESCALATED_LOCK_SECS,
    TRANSIENT_ESCALATION_THRESHOLD, TRANSIENT_STREAK_WINDOW_SECS,
};
pub use org::{META_ORG_REF, OrgBoard};
pub use priority::{PriorityBoard, RoutingPriority};
pub use reset_lists::{ResetListBoard, ResetsDropped};
pub use router::{
    ACCOUNT_REFUSAL_WORDINGS, AffinityDecision, BROKEN, Candidate, HARNESS_MODEL_EXCLUDED,
    HARNESS_MODEL_EXCLUDED_SECS, HARNESS_MODEL_REJECT_LOCK_SECS, HARNESS_MODEL_REJECTED,
    HarnessRejection, MODEL_UNSUPPORTED, ModelPoolRouter, PlannedTier, PlannedTierKind, RESTING,
    RetryAt, RetryFloor, RouteError, RoutePlan, SessionGuard, UNKNOWN_TARGET, account_key,
    account_model_key, api_key, api_model_key, is_harness_rejection_reason,
    skip_is_harness_rejection,
};
pub use session::{
    AffinityChange, AffinityTable, BindingInfo, SESSION_BODY_FIELDS, SESSION_HEADERS, SessionKey,
    SessionKeySource, extract_session_key, session_hash,
};

use serde::{Deserialize, Serialize};

use crate::provider::SubscriptionProvider;

/// Per-tier selection strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RoutingStrategy {
    /// Provider-specific optimal default (see [`RoutingStrategy::resolve`]).
    #[default]
    OptimalDefault,
    #[serde(rename = "soonest_7d_reset", alias = "soonest7d_reset")]
    Soonest7dReset,
    #[serde(rename = "soonest_5h_reset", alias = "soonest5h_reset")]
    Soonest5hReset,
    FamilySoonestReset,
    MostRemaining,
    LeastActiveSessions,
    StrictPriority,
    WeightedLb,
    LowestLatencyEwma,
    LowestCost,
}

impl RoutingStrategy {
    /// Resolve `OptimalDefault` for a subscription provider.
    pub fn resolve(self, provider: Option<SubscriptionProvider>) -> RoutingStrategy {
        if self != RoutingStrategy::OptimalDefault {
            return self;
        }
        match provider {
            Some(SubscriptionProvider::ClaudeCode) | Some(SubscriptionProvider::Codex) => {
                RoutingStrategy::Soonest7dReset
            }
            Some(SubscriptionProvider::Antigravity) => RoutingStrategy::FamilySoonestReset,
            Some(SubscriptionProvider::Muse) | Some(SubscriptionProvider::Grok) => {
                RoutingStrategy::MostRemaining
            }
            // API pools default to ordered failover.
            None => RoutingStrategy::StrictPriority,
        }
    }
}

/// What a tier draws from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum TierTarget {
    /// Subscription accounts of one provider. Empty `accounts` = every account of that provider.
    SubscriptionPool {
        provider: SubscriptionProvider,
        #[serde(default)]
        accounts: Vec<String>,
        /// Model id selected inside the harness with ACP `session/set_model`.
        /// When set, a harness that rejects it fails over instead of silently
        /// serving its default model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness_model: Option<String>,
    },
    /// Custom API providers, in priority order.
    ApiProviderPool { providers: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteTier {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub strategy: RoutingStrategy,
    pub target: TierTarget,
}

/// A canonical model with its ordered tiers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRoute {
    pub model: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// A readable name for people (1-128 characters, trimmed, no control
    /// characters), reported by `/v1/capabilities`. Never used to route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The context window in tokens (1 to 100,000,000), reported by
    /// `/v1/capabilities`. The router never enforces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// The model produces images (served by `/v1/images/generations`).
    #[serde(default)]
    pub image_generation: bool,
    /// Reasoning efforts clients may pick, overriding what providers
    /// advertise (`/v1/capabilities`). Empty: use discovered metadata.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    /// The default effort, overriding what providers advertise. Must be one
    /// of `efforts` when both are set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// Speed tiers clients may pick (canonical names from
    /// [`CANONICAL_SPEEDS`](crate::catalog::CANONICAL_SPEEDS)), overriding
    /// what providers advertise (`/v1/capabilities`). `["standard"]` says
    /// the route is known to run at standard only. Empty: use discovered
    /// metadata. On an Anthropic upstream it also decides whether a speed
    /// mapped from another wire is sent as fast mode (listing `fast` allows
    /// it; a list without it keeps such requests at standard); when empty,
    /// the built-in fast mode model list decides.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speeds: Vec<String>,
    /// The speed the upstream's own client defaults to, reported by
    /// `/v1/capabilities`. The router never applies it: a request naming no
    /// speed is sent no speed (an HTTP upstream runs its own default, a
    /// harness session as the harness starts it). Must be one of `speeds`
    /// when both are set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_speed: Option<String>,
    /// Input modalities every target of this route is verified to take
    /// (text is implied). Unset: text and images only. A target's own
    /// `input_modalities` override wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<Vec<crate::modality::Modality>>,
    pub tiers: Vec<RouteTier>,
}

impl ModelRoute {
    /// The `harness_model` of the first subscription tier that serves `account`.
    pub fn harness_model_for(&self, account: &crate::config::AccountConfig) -> Option<String> {
        self.tiers.iter().find_map(|t| match &t.target {
            TierTarget::SubscriptionPool {
                provider,
                accounts,
                harness_model,
            } if *provider == account.provider
                && (accounts.is_empty() || accounts.iter().any(|a| a == &account.id)) =>
            {
                Some(harness_model.clone())
            }
            _ => None,
        })?
    }

    /// Whether any tier draws from subscription accounts.
    pub fn has_subscription_tier(&self) -> bool {
        self.tiers
            .iter()
            .any(|t| matches!(t.target, TierTarget::SubscriptionPool { .. }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strategy_wire_names_match_spec() {
        for (s, want) in [
            (RoutingStrategy::Soonest7dReset, "\"soonest_7d_reset\""),
            (RoutingStrategy::Soonest5hReset, "\"soonest_5h_reset\""),
            (
                RoutingStrategy::FamilySoonestReset,
                "\"family_soonest_reset\"",
            ),
            (
                RoutingStrategy::LowestLatencyEwma,
                "\"lowest_latency_ewma\"",
            ),
        ] {
            assert_eq!(serde_json::to_string(&s).unwrap(), want);
            assert_eq!(serde_json::from_str::<RoutingStrategy>(want).unwrap(), s);
        }
        assert_eq!(
            RoutingStrategy::OptimalDefault.resolve(Some(SubscriptionProvider::Muse)),
            RoutingStrategy::MostRemaining
        );
    }
}
