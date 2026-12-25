//! Soft routing hints emitted by the reset planner (closed-loop reset prep).

use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingHintKind {
    /// A freshly reset account holds a `restarts_week` credit: drain it first so the
    /// credit is redeemed at limit and recovers a full week.
    DrainForRestartCredit,
    /// The plan spends a `requires_limit` grant at a later hour, and its
    /// account is not at its limit yet: concentrate traffic there so that the
    /// grant can be used by then. A grant that only nears its expiry gives no
    /// hint.
    ReachLimitForExpiringGrant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingHint {
    pub account_id: String,
    pub kind: RoutingHintKind,
    /// Higher = stronger preference.
    pub weight: f64,
    pub expires_at: DateTime<Utc>,
    pub reason: String,
}

/// Latest hints published by the planner.
#[derive(Debug, Default)]
pub struct HintBoard {
    hints: RwLock<Vec<RoutingHint>>,
}

impl HintBoard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn publish(&self, hints: Vec<RoutingHint>) {
        *self.hints.write() = hints;
    }

    pub fn active(&self, now: DateTime<Utc>) -> Vec<RoutingHint> {
        self.hints
            .read()
            .iter()
            .filter(|h| h.expires_at > now)
            .cloned()
            .collect()
    }

    /// Combined hint weight for an account (0 when none).
    pub fn weight_for(&self, account_id: &str, now: DateTime<Utc>) -> f64 {
        self.hints
            .read()
            .iter()
            .filter(|h| h.account_id == account_id && h.expires_at > now)
            .map(|h| h.weight)
            .sum()
    }
}
