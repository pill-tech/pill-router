//! Claude Code (Anthropic OAuth) usage poller.
//!
//! `GET {base}/api/oauth/usage?cedar_ember=1&skip_spend=1` returns, per window, an object
//! like `{"utilization": 42.0, "resets_at": "2026-12-04T10:00:00Z"}`:
//! - `five_hour`, `seven_day` — all-model windows,
//! - `seven_day_<scope>` (e.g. `seven_day_opus`) — scoped weekly allowances,
//! - optional `scoped: [{scope, utilization, resets_at, allowance_of_weekly, independent}]`,
//! - banked reset grants under `cedar_ember` (array, or object with `grants`).
//!
//! `GET {base}/api/oauth/profile` reports the organization (`organization.uuid`,
//! cached in account meta for redemptions) and its rate-limit tier.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{BankedGrant, GrantClears, GrantScope};
use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket};
use pill_router_core::{ConfigStore, OAuthCredential, SubscriptionProvider};
use serde_json::Value;

use super::{ANTHROPIC_OAUTH_BETA, PollError, PollResult, QuotaPoller, read_json, scoped_grant_id};
use crate::util::{first, num, parse_time};

/// Windows under `seven_day_*` that are not model allowances.
const NON_SCOPE_SUFFIXES: &[&str] = &["oauth_apps"];

fn window(v: &Value, key: BucketKey) -> Option<QuotaBucket> {
    if !v.is_object() {
        return None;
    }
    let used = num(first(
        v,
        &["utilization", "used_percent", "used_pct", "percent_used"],
    ))?;
    let resets = first(v, &["resets_at", "reset_at", "resetsAt"]).and_then(parse_time);
    let mut b = QuotaBucket::new(key, used.clamp(0.0, 100.0), resets);
    b.allowance_of_weekly = num(v.get("allowance_of_weekly"));
    b.independent = v
        .get("independent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(b)
}

fn clears_from(v: Option<&Value>, scope: &GrantScope) -> Vec<GrantClears> {
    let mut out = Vec::new();
    if let Some(Value::Array(items)) = v {
        for it in items.iter().filter_map(Value::as_str) {
            let c = match it.to_ascii_lowercase().as_str() {
                "five_hour" | "5h" | "session" => GrantClears::FiveHour,
                "seven_day" | "7d" | "weekly" | "week" => GrantClears::SevenDay,
                "scoped_weekly" | "scoped" | "model_weekly" => GrantClears::ScopedWeekly,
                _ => continue,
            };
            if !out.contains(&c) {
                out.push(c);
            }
        }
    }
    if out.is_empty() {
        out = match scope {
            GrantScope::AllModels => vec![GrantClears::FiveHour, GrantClears::SevenDay],
            GrantScope::Scoped(_) => vec![GrantClears::ScopedWeekly],
        };
    }
    out
}

/// Parse one provider grant object (shared with the OpenAI credits parser).
pub(crate) fn parse_grant(
    account_id: &str,
    provider: SubscriptionProvider,
    idx: usize,
    g: &Value,
    restarts_week: bool,
) -> Option<BankedGrant> {
    if !g.is_object() {
        return None;
    }
    let raw_id = first(g, &["id", "grant_id", "credit_id", "uuid"])
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .unwrap_or_else(|| v.to_string())
        })
        .unwrap_or_else(|| format!("grant-{idx}"));
    let scope = match first(g, &["scope", "model_scope", "model", "family"]).and_then(Value::as_str)
    {
        None => GrantScope::AllModels,
        Some(s)
            if matches!(
                s.to_ascii_lowercase().as_str(),
                "all" | "all_models" | "*" | ""
            ) =>
        {
            GrantScope::AllModels
        }
        Some(s) => GrantScope::Scoped(s.to_string()),
    };
    let clears = clears_from(g.get("clears"), &scope);
    let status = g
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let usable = first(g, &["usable_now", "available", "usable", "redeemable"])
        .and_then(Value::as_bool)
        .unwrap_or(
            status.is_empty() || matches!(status.as_str(), "available" | "active" | "ready"),
        );
    let unavailable_reason = first(g, &["unavailable_reason", "reason"])
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            (!usable && matches!(status.as_str(), "used" | "redeemed" | "expired" | "revoked"))
                .then(|| status.to_uppercase())
        });
    let resets_left = num(first(g, &["resets_left", "remaining", "count", "quantity"]))
        .map(|n| n.max(0.0) as u32)
        .unwrap_or(1);
    Some(BankedGrant {
        id: scoped_grant_id(account_id, &raw_id),
        account_id: account_id.to_string(),
        provider,
        label: first(g, &["label", "name", "title", "description"])
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        gives_back_weekly: g
            .get("gives_back_weekly")
            .and_then(Value::as_bool)
            .unwrap_or(!restarts_week && matches!(scope, GrantScope::Scoped(_))),
        scope,
        clears,
        restarts_week: g
            .get("restarts_week")
            .and_then(Value::as_bool)
            .unwrap_or(restarts_week),
        requires_limit: first(
            g,
            &[
                "requires_limit",
                "requires_rate_limited",
                "requires_limit_reached",
            ],
        )
        .and_then(Value::as_bool)
        .unwrap_or(false),
        starts_at: first(g, &["starts_at", "available_at", "valid_from"]).and_then(parse_time),
        expires_at: first(g, &["expires_at", "expiry", "valid_until"]).and_then(parse_time),
        cooldown_until: first(g, &["cooldown_until", "next_available_at"]).and_then(parse_time),
        usable_now: usable,
        paused: g.get("paused").and_then(Value::as_bool).unwrap_or(false),
        unavailable_reason,
        resets_left,
    })
}

/// Grants may be an array, or an object holding the array under a known key.
pub(crate) fn grant_items(v: Option<&Value>) -> Vec<Value> {
    match v {
        Some(Value::Array(a)) => a.clone(),
        Some(o @ Value::Object(_)) => first(o, &["grants", "resets", "credits", "items", "data"])
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Parse the usage payload into buckets and banked grants.
pub fn parse_anthropic_usage(account_id: &str, v: &Value) -> PollResult {
    let mut r = PollResult::default();
    if let Some(b) = v
        .get("five_hour")
        .and_then(|w| window(w, BucketKey::new(BucketKind::FiveHour)))
    {
        r.buckets.push(b);
    }
    if let Some(b) = v
        .get("seven_day")
        .and_then(|w| window(w, BucketKey::new(BucketKind::SevenDay)))
    {
        r.buckets.push(b);
    }
    if let Some(obj) = v.as_object() {
        for (k, w) in obj {
            let Some(scope) = k.strip_prefix("seven_day_") else {
                continue;
            };
            if NON_SCOPE_SUFFIXES.contains(&scope) {
                continue;
            }
            if let Some(b) = window(w, BucketKey::scoped(BucketKind::ScopedWeekly, scope)) {
                r.buckets.push(b);
            }
        }
    }
    if let Some(Value::Array(items)) = v.get("scoped") {
        for it in items {
            if let Some(scope) = first(it, &["scope", "model", "family"]).and_then(Value::as_str) {
                let key = BucketKey::scoped(BucketKind::ScopedWeekly, scope);
                if r.buckets.iter().any(|b| b.key == key) {
                    continue;
                }
                if let Some(b) = window(it, key) {
                    r.buckets.push(b);
                }
            }
        }
    }
    let raw = first(v, &["cedar_ember", "banked_resets", "reset_grants"]);
    for (i, g) in grant_items(raw).iter().enumerate() {
        if let Some(grant) = parse_grant(account_id, SubscriptionProvider::ClaudeCode, i, g, false)
        {
            r.grants.push(grant);
        }
    }
    r
}

/// The organization uuid from a profile payload.
pub fn parse_anthropic_org_uuid(v: &Value) -> Option<String> {
    v.pointer("/organization/uuid")
        .or_else(|| v.pointer("/organization/id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Map the profile's organization tier to a plan tier name.
pub fn parse_anthropic_profile(v: &Value) -> Option<String> {
    let org = v.get("organization").unwrap_or(v);
    let hay = [
        first(org, &["rate_limit_tier"]),
        first(org, &["organization_type", "subscription_type", "plan"]),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .collect::<Vec<_>>()
    .join(" ")
    .to_ascii_lowercase();
    if hay.is_empty() {
        return None;
    }
    let tier = if hay.contains("20x") {
        "max_20x"
    } else if hay.contains("5x") || hay.contains("max") {
        "max_5x"
    } else if hay.contains("enterprise") {
        "enterprise"
    } else if hay.contains("team") {
        "team"
    } else if hay.contains("pro") {
        "pro"
    } else {
        return Some(hay);
    };
    Some(tier.to_string())
}

pub struct AnthropicPoller {
    http: reqwest::Client,
    config: ConfigStore,
}

impl AnthropicPoller {
    pub fn new(http: reqwest::Client, config: ConfigStore) -> Self {
        Self { http, config }
    }

    fn get(&self, url: String, token: &str) -> reqwest::RequestBuilder {
        self.http
            .get(url)
            .bearer_auth(token)
            .header("anthropic-beta", ANTHROPIC_OAUTH_BETA)
            .header(
                "user-agent",
                concat!("pill-router/", env!("CARGO_PKG_VERSION")),
            )
    }
}

pub(crate) fn now() -> DateTime<Utc> {
    Utc::now()
}

#[async_trait]
impl QuotaPoller for AnthropicPoller {
    fn provider(&self) -> SubscriptionProvider {
        SubscriptionProvider::ClaudeCode
    }

    async fn poll(
        &self,
        account: &AccountConfig,
        credential: Option<&OAuthCredential>,
    ) -> Result<PollResult, PollError> {
        let Some(cred) = credential else {
            return Ok(PollResult::signin_required());
        };
        if cred.expired_at(now()) && cred.refresh_token.is_none() {
            return Ok(PollResult::signin_required());
        }
        let base = self
            .config
            .current()
            .pollers
            .anthropic_base_url
            .trim_end_matches('/')
            .to_string();
        let token = cred.access_token.expose();
        let resp = self
            .get(
                format!("{base}/api/oauth/usage?cedar_ember=1&skip_spend=1"),
                token,
            )
            .send()
            .await
            .map_err(|e| PollError::Transport(e.to_string()))?;
        if matches!(resp.status().as_u16(), 401 | 403) {
            return Ok(PollResult::unauthorized());
        }
        let usage = read_json(resp).await?;
        let mut r = parse_anthropic_usage(&account.id, &usage);
        if r.buckets.is_empty() {
            // A payload with no recognizable window must not wipe live quota.
            return Err(PollError::Parse(
                "usage payload contained no quota windows".into(),
            ));
        }
        // Profile is best-effort: a failure there must not hide live quota.
        if let Ok(resp) = self
            .get(format!("{base}/api/oauth/profile"), token)
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(p) = resp.json::<Value>().await {
                    r.plan_tier = parse_anthropic_profile(&p);
                    r.org_ref = parse_anthropic_org_uuid(&p);
                }
            }
        }
        if r.plan_tier.is_none() {
            r.plan_tier = cred.plan_tier.clone();
        }
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_windows_scoped_and_grants() {
        let v = json!({
            "five_hour": {"utilization": 37.5, "resets_at": "2030-01-01T05:00:00Z"},
            "seven_day": {"utilization": 61, "resets_at": "2030-01-05T00:00:00Z"},
            "seven_day_oauth_apps": null,
            "seven_day_opus": {"utilization": 80, "resets_at": "2030-01-05T00:00:00Z", "allowance_of_weekly": 0.5},
            "scoped": [{"scope": "fable", "utilization": 10, "resets_at": 1893456000}],
            "cedar_ember": {"grants": [
                {"id": "ce_1", "label": "Weekly reset", "scope": "all", "expires_at": "2030-02-01T00:00:00Z"},
                {"id": "ce_2", "scope": "fable", "status": "used"}
            ]}
        });
        let r = parse_anthropic_usage("cc-1", &v);
        assert_eq!(r.buckets.len(), 4);
        let opus = r
            .buckets
            .iter()
            .find(|b| b.key.to_string() == "scoped_weekly:opus")
            .unwrap();
        assert_eq!(opus.allowance_of_weekly, Some(0.5));
        assert!(
            r.buckets
                .iter()
                .any(|b| b.key.to_string() == "scoped_weekly:fable")
        );
        assert_eq!(r.grants.len(), 2);
        let g1 = &r.grants[0];
        assert_eq!(g1.id, "cc-1:ce_1");
        assert!(!g1.restarts_week);
        assert_eq!(g1.scope, GrantScope::AllModels);
        assert_eq!(
            g1.clears,
            vec![GrantClears::FiveHour, GrantClears::SevenDay]
        );
        assert!(g1.usable_now && g1.expires_at.is_some());
        let g2 = &r.grants[1];
        assert!(g2.gives_back_weekly);
        assert_eq!(g2.clears, vec![GrantClears::ScopedWeekly]);
        assert!(!g2.usable_now);
        assert_eq!(g2.unavailable_reason.as_deref(), Some("USED"));
    }

    #[test]
    fn profile_tiers() {
        assert_eq!(
            parse_anthropic_profile(
                &json!({"organization": {"rate_limit_tier": "default_claude_max_20x"}})
            )
            .as_deref(),
            Some("max_20x")
        );
        assert_eq!(
            parse_anthropic_profile(&json!({"organization": {"organization_type": "claude_pro"}}))
                .as_deref(),
            Some("pro")
        );
        assert!(parse_anthropic_profile(&json!({})).is_none());
    }
}
