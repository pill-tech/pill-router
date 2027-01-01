//! Live quota pollers and grant redeemers for each subscription provider.
//!
//! Provider usage endpoints are not formally documented. Every parser here is
//! deliberately lenient: it accepts the field names observed in practice plus
//! common aliases, ignores unknown fields, and never fails the whole poll over
//! one malformed window.

mod anthropic;
mod antigravity;
mod antigravity_plan;
mod grok;
mod muse;
mod openai;
mod poll_loop;
mod redeem;

pub use anthropic::{
    AnthropicPoller, parse_anthropic_org_uuid, parse_anthropic_profile, parse_anthropic_usage,
};
pub use antigravity::{
    ANTIGRAVITY_PROBE_CONCURRENCY, ANTIGRAVITY_PROBE_TIMEOUT, ANTIGRAVITY_QUOTA_ENDPOINTS,
    AntigravityPoller, GRANT_PROJECT_DEADLINE, OnboardPacing, POLL_PROJECT_DEADLINE,
    ProjectDiscovery, ProjectLookup, antigravity_cloud_code_enabled,
    antigravity_cloud_code_endpoints, discover_antigravity_project, merge_antigravity_buckets,
    merge_antigravity_buckets_at, parse_antigravity_models, parse_antigravity_quota,
};
pub(crate) use antigravity::{MODELS_NEED_SIGNIN, MODELS_NONE_LISTED, MODELS_SESSION_REFUSED};
pub use antigravity_plan::{
    BankedResetInfo, Credit, META_PLAN_DETAILS, ModelAvailability, PlanDetails, QuotaOverride,
    parse_plan_details, redacted_dump, stored_plan_details,
};
pub use grok::{GrokPoller, parse_grok_billing, parse_grok_models};
pub use muse::{MusePoller, parse_muse_usage_json, parse_muse_usage_text};
pub use openai::{OpenAiPoller, parse_openai_credits, parse_openai_usage};
pub use pill_router_core::quota::POLL_CLEAR_MAX_GENERAL_PCT;
pub use pill_router_core::routing::{
    GRANT_QUOTA_SETTLE_SECS, LOCK_REASON_GRANT_QUOTA_EXHAUSTED, PLAN_EXCLUDED_HEAL_WAIT_SECS,
    is_grant_quota_exhausted_lock,
};
pub use poll_loop::{
    ANTIGRAVITY_POLL_TIMEOUT, AccountHealth, DEFAULT_POLL_TIMEOUT, PollerLoop, PostPollHook,
    apply_poll_result, apply_poll_result_at, backfill_emails_from_vault,
    backfill_plan_tiers_from_vault,
};
pub(crate) use poll_loop::{
    persist_plan_tiers, plan_tier_change, record_polled_models, record_unless_removed,
    removed_during_poll,
};
pub use redeem::{
    ANTHROPIC_PROFILE_PATH, AnthropicRedeemer, OPENAI_REDEEM_PATH, OpenAiRedeemer,
    REDEEM_UNAVAILABLE_COOLDOWN, anthropic_redeem_path, anthropic_redeem_request_id,
    map_anthropic_result, map_openai_code, openai_redeem_request_id,
};

use async_trait::async_trait;
use pill_router_core::catalog::DiscoveredEntry;
use pill_router_core::config::AccountConfig;
use pill_router_core::grants::BankedGrant;
use pill_router_core::netguard::error_text;
use pill_router_core::quota::{AccountQuota, QuotaBucket};
use pill_router_core::usage_study::{QuotaSample, QuotaSource};
use pill_router_core::{OAuthCredential, SubscriptionProvider};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use thiserror::Error;

/// `anthropic-beta` value required by the OAuth-authenticated endpoints.
pub const ANTHROPIC_OAUTH_BETA: &str = "oauth-2025-04-20";

/// `user-agent` sent to Anthropic's OAuth endpoints. The usage endpoint only
/// reports banked resets (`cedar_ember`) to the Claude CLI surface; any other
/// agent gets `{"eligible": false, "ineligible_reason": "surface"}`.
pub const ANTHROPIC_CLI_USER_AGENT: &str = "claude-cli/2.1.354 (external, cli)";

/// The `user-agent` for Anthropic's OAuth endpoints: the configured
/// `pollers.anthropic_user_agent` when set and non-blank, else
/// [`ANTHROPIC_CLI_USER_AGENT`].
pub fn anthropic_user_agent(cfg: &pill_router_core::config::PollerConfig) -> String {
    cfg.anthropic_user_agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(ANTHROPIC_CLI_USER_AGENT)
        .to_string()
}

/// Antigravity hub version reported with quota requests. Google hides some
/// quota groups (e.g. `Gemini Models`) from older hub versions.
pub const ANTIGRAVITY_HUB_VERSION: &str = "2.24.0";

/// Default `user-agent` for Antigravity quota requests.
pub const ANTIGRAVITY_HUB_USER_AGENT: &str = "antigravity/hub/2.24.0 darwin/arm64";

/// The `user-agent` for Antigravity quota requests: the configured
/// `pollers.antigravity_user_agent` when set and non-blank, else
/// [`ANTIGRAVITY_HUB_USER_AGENT`].
pub fn antigravity_user_agent(cfg: &pill_router_core::config::PollerConfig) -> String {
    cfg.antigravity_user_agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(ANTIGRAVITY_HUB_USER_AGENT)
        .to_string()
}

/// The `x-client-version` matching an Antigravity user agent: the `<ver>` of
/// `antigravity/hub/<ver>` (up to whitespace), else [`ANTIGRAVITY_HUB_VERSION`].
/// Overriding `pollers.antigravity_user_agent` thus moves both headers.
pub fn antigravity_client_version(user_agent: &str) -> String {
    user_agent
        .split_once("antigravity/hub/")
        .and_then(|(_, rest)| rest.split(char::is_whitespace).next())
        .filter(|v| !v.is_empty())
        .unwrap_or(ANTIGRAVITY_HUB_VERSION)
        .to_string()
}

/// What a poll learned about the account's banked resets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantsRead {
    /// The provider listed them, and the whole list could be read: one that is
    /// not in `grants` is gone.
    #[default]
    Listed,
    /// It listed them, but for an account that is not, or not clearly,
    /// eligible, with an entry that cannot be read, or with one reset twice:
    /// `grants` is stored, but a reset missing from it, or listed with fewer
    /// left, may not have been used.
    Unproven,
    /// It answered without a list: `grants` is empty and stored as none, but
    /// that does not prove that a reset was used.
    Missing,
    /// It did not say (Codex's list, a request of its own, failed, or
    /// Anthropic withholds them from this client): `grants` is empty but
    /// means nothing, and the last known ones stay for a day.
    Unknown,
}

impl GrantsRead {
    /// What a list with these entries says. One that is no object or names no
    /// id may be any reset, so none can be called gone, and of two with one id
    /// nobody knows which counts. One with nothing left can be read.
    fn of_list(items: &[Value]) -> Self {
        let mut seen = HashSet::new();
        let mut reads = |g| anthropic::listed_id(g).is_some_and(|id| seen.insert(id));
        if items.iter().all(&mut reads) {
            Self::Listed
        } else {
            Self::Unproven
        }
    }

    /// Whether a reset that `grants` does not hold was used.
    pub fn is_proof(&self) -> bool {
        *self == Self::Listed
    }
}

/// Normalized result of one quota poll.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PollResult {
    pub buckets: Vec<QuotaBucket>,
    pub grants: Vec<BankedGrant>,
    pub needs_signin: bool,
    pub validation_required: bool,
    pub plan_tier: Option<String>,
    /// The provider rejected the access token (401/403): the poll loop may
    /// refresh the credential and retry once before reporting `needs_signin`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unauthorized: bool,
    /// No live quota source: keep the last known (harness-observed) buckets
    /// and grants instead of replacing them with this empty result.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub passive: bool,
    /// What `grants` is worth. The rest of the poll counts whatever it says.
    #[serde(default, skip_serializing_if = "GrantsRead::is_proof")]
    pub grants_read: GrantsRead,
    /// How many are left of each reset the provider listed, also of one used
    /// up, which is not in `grants`. `None`: it named no whole number, so the
    /// count in `grants` is only assumed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub listed_counts: BTreeMap<String, Option<u32>>,
    /// Non-secret provider organization / workspace id (cached in account meta).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_ref: Option<String>,
    /// Antigravity: the account's Cloud Code project (non-secret, cached in
    /// account meta as [`crate::antigravity_project::META_PROJECT_ID`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// A non-secret problem that keeps the account from being healthy even
    /// though the poll answered (e.g. no Cloud Code project): the account's
    /// status becomes `error` with this reason, or it is the reason given for
    /// `needs_signin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// Models the provider listed while answering this poll (Antigravity's
    /// `fetchAvailableModels` payload), recorded in the model catalog for
    /// this account. `None`: the poll saw no model list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<pill_router_core::catalog::DiscoveredEntry>>,
    /// Models a harness offered in `session/new` while answering this poll
    /// (an ACP probe), recorded as the account's *passive* rows: added or
    /// refreshed, never removing anything.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offered_models: Vec<pill_router_core::catalog::DiscoveredEntry>,
    /// Antigravity: what Google said about the plan beyond its quota windows
    /// (display only, stored in account meta as [`META_PLAN_DETAILS`]).
    /// `None`: the poll did not read them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_details: Option<PlanDetails>,
    /// Where `buckets` came from, for the usage study's quota history
    /// (`None`: the provider's own quota read, recorded as `summary`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_source: Option<QuotaSource>,
    /// Per-model windows exactly as the provider reported them (Cloud Code
    /// `retrieveUserQuota`), recorded in the quota history only: never
    /// routed on (the routed windows are in `buckets`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quota_samples: Vec<QuotaSample>,
    /// Keys of `buckets` kept from an earlier poll rather than read now
    /// (stored windows after a failed read, a probe's preserved layout):
    /// routed on as usual, but never written to the quota history, and when
    /// the plan excludes a family, a Gemini window among them keeps an
    /// account-wide quota lock from being lifted (see
    /// [`apply_poll_result_at`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub carried: Vec<String>,
}

/// Account meta key holding the provider organization / workspace id.
pub use pill_router_core::META_ORG_REF;

impl PollResult {
    /// `self`, marked as read from `source`.
    pub fn with_quota_source(mut self, source: QuotaSource) -> Self {
        self.quota_source = Some(source);
        self
    }

    pub fn unauthorized() -> Self {
        Self {
            needs_signin: true,
            unauthorized: true,
            ..Default::default()
        }
    }

    pub fn signin_required() -> Self {
        Self {
            needs_signin: true,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Error, PartialEq)]
pub enum PollError {
    #[error("upstream returned HTTP {status}: {message}")]
    Http { status: u16, message: String },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("could not parse provider response: {0}")]
    Parse(String),
    #[error("{0}")]
    Other(String),
}

impl PollError {
    /// Whether the provider (not pill-router) produced the failure.
    pub fn is_upstream(&self) -> bool {
        matches!(self, PollError::Http { .. } | PollError::Parse(_))
    }
}

/// Polls one provider's live quota for an account.
#[async_trait]
pub trait QuotaPoller: Send + Sync {
    fn provider(&self) -> SubscriptionProvider;
    /// `credential` is the decrypted vault credential, when the account has one.
    async fn poll(
        &self,
        account: &AccountConfig,
        credential: Option<&OAuthCredential>,
    ) -> Result<PollResult, PollError>;

    /// Whether [`Self::list_models`] can ask the provider at all here (for
    /// Antigravity: its server is installed). Checked before any credential
    /// is read. The default: no.
    fn lists_models(&self) -> bool {
        false
    }

    /// Ask the provider which models `account` can use now, for the model
    /// catalog, without touching quota state. `quota` is the account's last
    /// polled quota (read only, for the plan's exclusions). `Ok(None)` (the
    /// default): this poller cannot list models actively, so they only
    /// arrive passively. `Err` words reach the catalog refresh summary: no
    /// secrets.
    async fn list_models(
        &self,
        _account: &AccountConfig,
        _credential: Option<&OAuthCredential>,
        _quota: Option<AccountQuota>,
    ) -> Result<Option<ListedModels>, PollError> {
        Ok(None)
    }
}

/// What a provider listed for one account when asked actively.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListedModels {
    /// The provider's own model list (Antigravity's `fetchAvailableModels`),
    /// replacing the account's earlier *poll* rows. `None`: it did not
    /// answer with one, so the poll rows stay.
    pub fetched: Option<Vec<DiscoveredEntry>>,
    /// Models a harness offered in `session/new`, with the efforts it
    /// advertised for each: the account's *passive* rows, only added or
    /// refreshed.
    pub offered: Vec<DiscoveredEntry>,
}

impl ListedModels {
    /// Whether it lists no model at all.
    pub fn is_empty(&self) -> bool {
        self.fetched.as_ref().is_none_or(Vec::is_empty) && self.offered.is_empty()
    }
}

/// Pollers keyed by provider.
pub type PollerRegistry = HashMap<SubscriptionProvider, Arc<dyn QuotaPoller>>;

/// Prefix provider grant ids with the account id so they are globally unique.
pub fn scoped_grant_id(account_id: &str, raw: &str) -> String {
    format!("{account_id}:{raw}")
}

/// The provider's own id for a grant created with [`scoped_grant_id`].
pub fn raw_grant_id<'a>(account_id: &str, scoped: &'a str) -> &'a str {
    scoped
        .strip_prefix(account_id)
        .and_then(|s| s.strip_prefix(':'))
        .unwrap_or(scoped)
}

/// Short, secret-free description of an error response body.
pub fn error_summary(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        for p in [
            "/error/message",
            "/error/type",
            "/error",
            "/message",
            "/detail",
        ] {
            if let Some(s) = v.pointer(p).and_then(serde_json::Value::as_str) {
                return s.chars().take(200).collect();
            }
        }
    }
    "unexpected response".to_string()
}

pub(crate) async fn read_json(resp: reqwest::Response) -> Result<serde_json::Value, PollError> {
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| PollError::Transport(error_text(e)))?;
    if !status.is_success() {
        return Err(PollError::Http {
            status: status.as_u16(),
            message: error_summary(&text),
        });
    }
    serde_json::from_str(&text).map_err(|e| PollError::Parse(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_user_agent_defaults_and_overrides() {
        let mut cfg = pill_router_core::config::PollerConfig::default();
        assert_eq!(anthropic_user_agent(&cfg), ANTHROPIC_CLI_USER_AGENT);
        cfg.anthropic_user_agent = Some("   ".into());
        assert_eq!(anthropic_user_agent(&cfg), ANTHROPIC_CLI_USER_AGENT);
        cfg.anthropic_user_agent = Some(" claude-cli/9.9.9 (external, cli) ".into());
        assert_eq!(
            anthropic_user_agent(&cfg),
            "claude-cli/9.9.9 (external, cli)"
        );
    }

    #[test]
    fn antigravity_user_agent_defaults_and_overrides() {
        let mut cfg = pill_router_core::config::PollerConfig::default();
        assert_eq!(antigravity_user_agent(&cfg), ANTIGRAVITY_HUB_USER_AGENT);
        assert!(ANTIGRAVITY_HUB_USER_AGENT.starts_with("antigravity/hub/2.24.0"));
        cfg.antigravity_user_agent = Some(" ".into());
        assert_eq!(antigravity_user_agent(&cfg), ANTIGRAVITY_HUB_USER_AGENT);
        cfg.antigravity_user_agent = Some(" antigravity/hub/9.9.9 linux/x64 ".into());
        assert_eq!(
            antigravity_user_agent(&cfg),
            "antigravity/hub/9.9.9 linux/x64"
        );
    }

    #[test]
    fn antigravity_client_version_follows_the_user_agent() {
        assert_eq!(
            antigravity_client_version(ANTIGRAVITY_HUB_USER_AGENT),
            ANTIGRAVITY_HUB_VERSION
        );
        assert_eq!(
            antigravity_client_version("antigravity/hub/9.9.9 linux/x64"),
            "9.9.9"
        );
        assert_eq!(
            antigravity_client_version("Mozilla/5.0 antigravity/hub/3.1.0-beta"),
            "3.1.0-beta"
        );
        for fallback in ["custom-agent/1.0", "antigravity/hub/", "antigravity/hub/ x"] {
            assert_eq!(
                antigravity_client_version(fallback),
                ANTIGRAVITY_HUB_VERSION,
                "{fallback:?}"
            );
        }
    }

    #[test]
    fn grant_ids() {
        let s = scoped_grant_id("acct-1", "g:9");
        assert_eq!(s, "acct-1:g:9");
        assert_eq!(raw_grant_id("acct-1", &s), "g:9");
        assert_eq!(raw_grant_id("other", "x"), "x");
        assert_eq!(error_summary("{\"error\":{\"message\":\"nope\"}}"), "nope");
        assert_eq!(error_summary("<html>"), "unexpected response");
    }
}
