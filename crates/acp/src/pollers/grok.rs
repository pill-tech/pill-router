//! Grok usage poller: asks the account's own CLI over ACP. Never a prompt,
//! and never xAI's servers directly (Grok is ACP-only).
//!
//! - `_x.ai/auth/info`: whether anyone is signed in;
//! - `_x.ai/billing`: how much of the plan's included usage is spent, over a
//!   weekly or monthly period;
//! - `_x.ai/models/list`: the models the account has.
//!
//! Accepted `billing` shapes (the CLI passes xAI's reply on):
//!
//! - `{"config": {"creditUsagePercent": 37.5, "currentPeriod": {"type":
//!   "USAGE_PERIOD_TYPE_WEEKLY", "start": "...", "end": "..."}}}`
//! - the older `{"config": {"monthlyLimit": {"val": 2000}, "used": {"val":
//!   500}, "billingPeriodEnd": "..."}}`
//!
//! xAI leaves zeros out, so a weekly or monthly period without a percentage
//! has nothing used yet. A period of any other kind, or a figure that cannot
//! be read, gives no window: none is better than a wrong one. Prepaid and
//! on-demand credit are not part of the plan and are not read.
//!
//! The CLI sends the usage request with the token it has, even an expired one,
//! and renews it only afterwards. So a request refused for its token proves
//! nothing about the sign-in: the poller waits for the renewal and asks
//! `_x.ai/auth/info` again. Only a sign-in that is gone by then is reported.

use async_trait::async_trait;
use parking_lot::Mutex;
use pill_router_core::catalog::{DiscoveredEntry, normalize_effort_pair};
use pill_router_core::config::AccountConfig;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::{OAuthCredential, SubscriptionProvider};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::{
    ListedModels, MODELS_NEED_SIGNIN, MODELS_NONE_LISTED, PollError, PollResult, QuotaPoller,
    removed_during_poll,
};
use crate::error::AcpError;
use crate::grok::{AUTH_REQUIRED, STATE_DIR, plain_error, refused_usage};
use crate::harness::{AcpChild, HarnessManager};
use crate::protocol::{RpcError, codes};
use crate::util::{first, num, parse_time};

/// How long the CLI may take to answer one of these (its own requests to xAI
/// time out after 15 s).
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);

/// How long after a refused usage request the sign-in is looked at again. The
/// CLI was seen to renew its token, or to give the sign-in up, within 5 s.
const SECOND_LOOK_AFTER: Duration = Duration::from_secs(6);

/// How long a CLI that has never read its account's models is given to do so
/// (its own request for them times out after 5 s), and how often it is asked.
const MODELS_WAIT: Duration = Duration::from_secs(6);
const MODELS_ASK_EVERY: Duration = Duration::from_millis(250);

/// Parse a `_x.ai/billing` reply.
pub fn parse_grok_billing(v: &Value) -> PollResult {
    let mut r = PollResult {
        plan_tier: first(v, &["subscription_tier", "subscriptionTier"])
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
        ..Default::default()
    };
    if let Some(b) = first(v, &["config"]).and_then(window) {
        r.buckets.push(b);
    }
    r
}

fn window(config: &Value) -> Option<QuotaBucket> {
    let of = |keys: &[&str]| first(config, keys);
    let limit = of(&["monthlyLimit", "monthly_limit"]);
    let period = of(&["currentPeriod", "current_period"]);
    let (kind, end) = match period {
        Some(p) => {
            let named = first(p, &["type", "period_type", "periodType"])?.as_str()?;
            let named = named.to_ascii_uppercase();
            let kind = match (named.contains("WEEK"), named.contains("MONTH")) {
                (true, false) => BucketKind::SevenDay,
                (false, true) => BucketKind::SpendCap,
                _ => return None,
            };
            (kind, first(p, &["end"]))
        }
        // Only the older monthly budget comes without a period.
        None => {
            limit?;
            (
                BucketKind::SpendCap,
                of(&["billingPeriodEnd", "billing_period_end"]),
            )
        }
    };
    // An amount of zero is sent as `{}`.
    let amount = |v: &Value| match v.get("val") {
        Some(n) => num(Some(n)),
        None => v.is_object().then_some(0.0),
    };
    // The older figures count a month, whatever the period is.
    let budget = limit.filter(|_| kind == BucketKind::SpendCap);
    let used = match (of(&["creditUsagePercent", "credit_usage_percent"]), budget) {
        (Some(percent), _) => num(Some(percent))?,
        (None, Some(budget)) => match (amount(budget)?, of(&["used"])) {
            (budget, Some(used)) if budget > 0.0 => amount(used)? / budget * 100.0,
            // No budget or no use of it given: a named period has the
            // percentage for that, left out at zero.
            _ => period.map(|_| 0.0)?,
        },
        (None, None) => 0.0,
    };
    used.is_finite().then(|| {
        QuotaBucket::new(
            BucketKey::new(kind),
            used.clamp(0.0, 100.0),
            end.and_then(parse_time),
        )
    })
}

/// Parse a `_x.ai/models/list` reply (`{result: {availableModels}}`): each
/// model with its context window and efforts. Models that only run under
/// another agent profile of the CLI cannot serve a router session and are
/// left out.
pub fn parse_grok_models(v: &Value) -> Vec<DiscoveredEntry> {
    let list = v
        .pointer("/result/availableModels")
        .or_else(|| v.get("availableModels"));
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let meta = m.get("_meta").unwrap_or(&Value::Null);
            let own = text(meta, "agentType").is_none_or(|a| a.starts_with("grok-build"));
            let model_id = text(m, "modelId").filter(|id| own && !id.is_empty())?;
            let efforts = meta.get("reasoningEfforts").and_then(Value::as_array);
            let efforts = efforts.map(Vec::as_slice).unwrap_or_default();
            let default = efforts
                .iter()
                .find(|e| e.get("default").and_then(Value::as_bool) == Some(true))
                .and_then(|e| text(e, "value"));
            let (efforts, default_effort) = normalize_effort_pair(
                efforts.iter().filter_map(|e| text(e, "value")),
                default.as_deref(),
            );
            Some(DiscoveredEntry {
                display_name: text(m, "name"),
                efforts,
                default_effort,
                context_window: meta.get("totalContextTokens").and_then(Value::as_u64),
                ..DiscoveredEntry::new(model_id)
            })
        })
        .collect()
}

/// Where the CLI keeps the account's models once it has read them.
fn models_cache(home: &Path) -> PathBuf {
    home.join(STATE_DIR).join("models_cache.json")
}

/// `models` without those the CLI only has built in: when it could not read
/// the account's list, it offers its built-in models in its place. The lists
/// it did read are in `models_cache.json`; without that file there was none.
fn only_fetched(home: &Path, models: Vec<DiscoveredEntry>) -> Vec<DiscoveredEntry> {
    let Ok(text) = std::fs::read_to_string(models_cache(home)) else {
        return Vec::new();
    };
    let cache: Value = serde_json::from_str(&text).unwrap_or_default();
    match cache.get("models").and_then(Value::as_object) {
        Some(fetched) => models
            .into_iter()
            .filter(|m| fetched.contains_key(&m.model_id))
            .collect(),
        // Written another way by a later CLI: a list was read all the same.
        None => models,
    }
}

pub struct GrokPoller {
    harness: Arc<HarnessManager>,
    second_look_after: Duration,
    /// The accounts whose models were waited for in vain.
    unread: Mutex<HashSet<String>>,
}

impl GrokPoller {
    /// Polls through the harness that serves the account, started when none
    /// runs (an idle one ends like any other).
    pub fn new(harness: Arc<HarnessManager>) -> Self {
        Self {
            harness,
            second_look_after: SECOND_LOOK_AFTER,
            unread: Mutex::default(),
        }
    }

    /// Wait this long before looking at the sign-in again (tests shorten it).
    pub fn with_second_look_after(mut self, wait: Duration) -> Self {
        self.second_look_after = wait;
        self
    }

    async fn child(&self, account: &AccountConfig) -> Result<Arc<AcpChild>, PollError> {
        self.harness.child(account).await.map_err(|e| match e {
            AcpError::AccountRemoved { account_id, .. } => {
                PollError::Other(removed_during_poll(&account_id))
            }
            AcpError::Harness(why) => PollError::Other(why),
            e => PollError::Other(e.to_string()),
        })
    }

    /// Whether the CLI is signed in to an account (never by an API key, which
    /// its settings refuse).
    async fn signed_in(&self, child: &AcpChild) -> Result<bool, PollError> {
        match ask(child, "_x.ai/auth/info").await {
            Ok(v) => Ok(["methodId", "email"]
                .iter()
                .any(|k| v.get(*k).is_some_and(|m| !m.is_null()))),
            Err(e) if e.code == AUTH_REQUIRED => Ok(false),
            Err(e) => Err(failed("sign-in", e)),
        }
    }

    /// What a usage request refused for its token (`why`) comes to: a needed
    /// sign-in if the CLI has none any more, else a failed poll like any other.
    async fn look_again(
        &self,
        account: &AccountConfig,
        child: &AcpChild,
        why: &str,
    ) -> Result<PollResult, PollError> {
        tokio::time::sleep(self.second_look_after).await;
        let signed_in = self.signed_in(child).await;
        self.keep_sign_in(account);
        match signed_in {
            Ok(false) => Ok(PollResult::signin_required()),
            Ok(true) | Err(_) => Err(PollError::Transport(format!(
                "could not read the Grok usage: {why}"
            ))),
        }
    }

    /// Store the sign-in as the CLI has it now: it may have renewed its tokens.
    fn keep_sign_in(&self, account: &AccountConfig) {
        if let Err(e) = self.harness.save_home_credential(account) {
            tracing::warn!(account = %account.id, error = %e, "could not store the Grok sign-in");
        }
    }

    async fn models(
        &self,
        account: &AccountConfig,
        child: &AcpChild,
    ) -> Result<Vec<DiscoveredEntry>, PollError> {
        // Looked at before the CLI is asked: read in between, the account's
        // models would not be in the answer yet.
        let read = models_cache(child.home()).exists();
        let v = ask(child, "_x.ai/models/list")
            .await
            .map_err(|e| failed("model list", e))?;
        let mut models = parse_grok_models(&v);
        if !read && !self.unread.lock().contains(&account.id) {
            let fetched = tokio::time::timeout(MODELS_WAIT, fetched_models(child, &models)).await;
            match fetched {
                Ok(fetched) => models = fetched,
                Err(_) if !models_cache(child.home()).exists() => {
                    self.unread.lock().insert(account.id.clone());
                }
                // Read, and the same as those built in.
                Err(_) => {}
            }
        }
        Ok(only_fetched(child.home(), models))
    }
}

/// The CLI's model list once it has read the account's: a new account's CLI
/// answers with its built-in models (`first`) until then. It writes the file
/// a moment before its answer changes.
async fn fetched_models(child: &AcpChild, first: &[DiscoveredEntry]) -> Vec<DiscoveredEntry> {
    loop {
        tokio::time::sleep(MODELS_ASK_EVERY).await;
        if models_cache(child.home()).exists()
            && let Ok(v) = ask(child, "_x.ai/models/list").await
        {
            let models = parse_grok_models(&v);
            if models != first {
                return models;
            }
        }
    }
}

async fn ask(child: &AcpChild, method: &str) -> Result<Value, RpcError> {
    child.request(method, json!({}), Some(ANSWER_TIMEOUT)).await
}

fn failed(what: &str, e: RpcError) -> PollError {
    if e.code == codes::METHOD_NOT_FOUND {
        return PollError::Other(format!(
            "this Grok CLI version does not report its {what}; update it"
        ));
    }
    PollError::Transport(format!("could not read the Grok {what}: {}", e.message))
}

#[async_trait]
impl QuotaPoller for GrokPoller {
    fn provider(&self) -> SubscriptionProvider {
        SubscriptionProvider::Grok
    }

    async fn poll(
        &self,
        account: &AccountConfig,
        _credential: Option<&OAuthCredential>,
    ) -> Result<PollResult, PollError> {
        let child = self.child(account).await?;
        if !self.signed_in(&child).await? {
            return Ok(PollResult::signin_required());
        }
        // In the CLI's own words: the router's would make a refused request
        // look like a sign-in the CLI says is gone.
        let billing = child
            .send("_x.ai/billing", json!({}), Some(ANSWER_TIMEOUT))
            .await;
        self.keep_sign_in(account);
        let mut r = match billing {
            Ok(v) => parse_grok_billing(&v),
            Err(e) if e.code == AUTH_REQUIRED => return Ok(PollResult::signin_required()),
            Err(e) => match refused_usage(&e) {
                Some(why) => return self.look_again(account, &child, &why).await,
                None => return Err(failed("usage", plain_error(e, None))),
            },
        };
        // Usage counts without them; the next poll asks again.
        r.models = self
            .models(account, &child)
            .await
            .ok()
            .filter(|m| !m.is_empty());
        Ok(r)
    }

    fn lists_models(&self) -> bool {
        true
    }

    async fn list_models(
        &self,
        account: &AccountConfig,
        _credential: Option<&OAuthCredential>,
        _quota: Option<AccountQuota>,
    ) -> Result<Option<ListedModels>, PollError> {
        let child = self.child(account).await?;
        if !self.signed_in(&child).await? {
            return Err(PollError::Other(MODELS_NEED_SIGNIN.into()));
        }
        let models = self.models(account, &child).await?;
        if models.is_empty() {
            return Err(PollError::Other(MODELS_NONE_LISTED.into()));
        }
        Ok(Some(ListedModels {
            fetched: Some(models),
            offered: Vec::new(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn time(s: &str) -> Option<DateTime<Utc>> {
        Some(s.parse().unwrap())
    }

    fn windows(v: Value) -> Vec<(BucketKind, f64, Option<DateTime<Utc>>)> {
        parse_grok_billing(&v)
            .buckets
            .into_iter()
            .map(|b| (b.key.kind, b.used_pct, b.resets_at))
            .collect()
    }

    #[test]
    fn a_weekly_or_monthly_period_is_that_window() {
        let period = |t: &str| {
            json!({"config": {"creditUsagePercent": 37.5, "currentPeriod":
                {"type": t, "start": "2026-12-28T00:00:00Z", "end": "2027-01-04T00:00:00Z"}}})
        };
        let end = time("2027-01-04T00:00:00Z");
        assert_eq!(
            windows(period("USAGE_PERIOD_TYPE_WEEKLY")),
            [(BucketKind::SevenDay, 37.5, end)]
        );
        assert_eq!(
            windows(period("USAGE_PERIOD_TYPE_MONTHLY")),
            [(BucketKind::SpendCap, 37.5, end)]
        );
        for unknown in [
            "USAGE_PERIOD_TYPE_DAILY",
            "USAGE_PERIOD_TYPE_UNSPECIFIED",
            "",
        ] {
            assert_eq!(windows(period(unknown)), [], "{unknown}");
        }
    }

    #[test]
    fn the_older_monthly_budget_is_a_monthly_window() {
        let old = |used: Value| {
            json!({"config": {"monthlyLimit": {"val": 2000}, "used": used,
                "billingPeriodEnd": "2027-01-31T00:00:00Z"}})
        };
        let end = time("2027-01-31T00:00:00Z");
        assert_eq!(
            windows(old(json!({"val": 500}))),
            [(BucketKind::SpendCap, 25.0, end)]
        );
        assert_eq!(windows(old(json!({}))), [(BucketKind::SpendCap, 0.0, end)]);
    }

    /// xAI leaves a zero out: a period just begun has no percentage.
    #[test]
    fn a_period_without_a_percentage_has_nothing_used() {
        let config = |t: &str, more: Value| {
            let mut c = json!({"currentPeriod": {"type": t, "end": "2027-01-04T00:00:00Z"}});
            let fields = more.as_object().unwrap().clone();
            c.as_object_mut().unwrap().extend(fields);
            windows(json!({"config": c}))
        };
        let end = time("2027-01-04T00:00:00Z");
        let (week, month) = ("USAGE_PERIOD_TYPE_WEEKLY", "USAGE_PERIOD_TYPE_MONTHLY");
        assert_eq!(config(week, json!({})), [(BucketKind::SevenDay, 0.0, end)]);
        for more in [json!({}), json!({"monthlyLimit": {}, "used": {}})] {
            assert_eq!(config(month, more), [(BucketKind::SpendCap, 0.0, end)]);
        }
    }

    /// The older figures are a month's: a full one says nothing of the week.
    #[test]
    fn a_week_never_takes_the_monthly_figures() {
        let of = |t: &str| {
            windows(json!({"config": {"currentPeriod": {"type": t},
                "monthlyLimit": {"val": 2000}, "used": {"val": 2000}}}))
        };
        assert_eq!(
            of("USAGE_PERIOD_TYPE_WEEKLY"),
            [(BucketKind::SevenDay, 0.0, None)]
        );
        assert_eq!(
            of("USAGE_PERIOD_TYPE_MONTHLY"),
            [(BucketKind::SpendCap, 100.0, None)]
        );
    }

    #[test]
    fn nothing_usable_is_no_window() {
        let weekly = json!({"type": "USAGE_PERIOD_TYPE_WEEKLY"});
        for v in [
            json!({}),
            json!({"config": null}),
            json!({"config": {}}),
            json!({"config": {"creditUsagePercent": 5}}),
            json!({"config": {"creditUsagePercent": "?", "currentPeriod": weekly}}),
            json!({"config": {"creditUsagePercent": {}, "currentPeriod": weekly}}),
            json!({"config": {"currentPeriod": {"type": "USAGE_PERIOD_TYPE_MONTHLY"},
                "monthlyLimit": {"val": 2000}, "used": "?"}}),
            json!({"config": {"currentPeriod": {"type": "USAGE_PERIOD_TYPE_DAILY"}}}),
            json!({"config": {"currentPeriod": {"end": "2027-01-04T00:00:00Z"}, "creditUsagePercent": 5}}),
            json!({"config": {"monthlyLimit": {"val": 0}, "used": {"val": 5}}}),
            json!({"config": {"onDemandUsed": {"val": 5}, "prepaidBalance": {"val": 9}}}),
        ] {
            assert_eq!(windows(v.clone()), [], "{v}");
        }
        // Past the end, and with no readable reset.
        let v = json!({"config": {"creditUsagePercent": 140, "currentPeriod":
            {"type": "weekly", "end": "soon"}}});
        assert_eq!(windows(v), [(BucketKind::SevenDay, 100.0, None)]);
    }

    #[test]
    fn the_plan_name_is_read() {
        let tier = |v: Value| parse_grok_billing(&v).plan_tier;
        assert_eq!(
            tier(json!({"subscription_tier": " SuperGrok "})).as_deref(),
            Some("SuperGrok")
        );
        assert_eq!(tier(json!({"subscription_tier": ""})), None);
    }

    fn listed() -> Value {
        json!({"result": {"currentModelId": "grok-9", "availableModels": [
            {"modelId": "grok-9", "name": "Grok 9", "_meta": {
                "totalContextTokens": 300_000, "agentType": "grok-build-plan",
                "reasoningEffort": "low",
                "reasoningEfforts": [{"value": "high", "default": true}, {"value": "low"}]}},
            {"modelId": "grok-9-mini", "name": "Grok 9 Mini"},
            {"modelId": "grok-9-last", "_meta": {"reasoningEffort": "low",
                "reasoningEfforts": [{"value": "low"}, {"value": "high"}]}},
            {"modelId": "grok-9-other", "_meta": {"agentType": "codex"}},
            {"name": "no id"},
        ]}})
    }

    #[test]
    fn models_keep_their_context_window_and_efforts() {
        let m = parse_grok_models(&listed());
        let ids: Vec<&str> = m.iter().map(|m| m.model_id.as_str()).collect();
        assert_eq!(ids, ["grok-9", "grok-9-mini", "grok-9-last"]);
        // `reasoningEffort` is the last one asked for, not a default.
        assert_eq!((m[2].efforts.len(), &m[2].default_effort), (2, &None));
        assert_eq!(m[0].context_window, Some(300_000));
        assert_eq!(m[0].efforts, ["low", "high"]);
        assert_eq!(m[0].default_effort.as_deref(), Some("high"));
        assert_eq!(m[0].display_name.as_deref(), Some("Grok 9"));
        assert_eq!((m[1].context_window, m[1].efforts.len()), (None, 0));
        assert!(parse_grok_models(&json!({})).is_empty());
    }

    #[test]
    fn built_in_models_are_not_the_accounts() {
        let home = tempfile::tempdir().unwrap();
        let models = || parse_grok_models(&listed());
        assert!(only_fetched(home.path(), models()).is_empty());
        let state = home.path().join(STATE_DIR);
        std::fs::create_dir_all(&state).unwrap();
        let cache = state.join("models_cache.json");
        std::fs::write(&cache, r#"{"models": {"grok-9": {}}}"#).unwrap();
        let kept = only_fetched(home.path(), models());
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].model_id, "grok-9");
        std::fs::write(&cache, r#"{"v2": []}"#).unwrap();
        assert_eq!(only_fetched(home.path(), models()).len(), 3);
    }
}
