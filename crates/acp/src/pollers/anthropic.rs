//! Claude Code (Anthropic OAuth) usage poller.
//!
//! `GET {base}/api/oauth/usage?cedar_ember=1&skip_spend=1` returns, per window, an object
//! like `{"utilization": 42.0, "resets_at": "2026-12-04T10:00:00Z"}`:
//! - `five_hour`, `seven_day` — all-model windows,
//! - `seven_day_<scope>` (e.g. `seven_day_opus`) — scoped weekly allowances,
//! - optional `scoped: [{scope, utilization, resets_at, allowance_of_weekly, independent}]`,
//! - optional `limits: [{kind: "weekly_scoped", percent, resets_at, scope: {model: {display_name}}}]`
//!   with `weekly_scoped_shares: [{limit_index, allowance_percent_of_weekly}]`,
//! - banked reset grants under `cedar_ember` (array, or object with `grants`,
//!   `eligible` and an optional account-wide `cooldown_until`); what an
//!   answer without them means is [`GrantsRead`].
//!
//! The usage endpoint only reports `cedar_ember` grants to the Claude CLI
//! client surface, so every request carries [`super::ANTHROPIC_CLI_USER_AGENT`]
//! (or the configured `pollers.anthropic_user_agent`).
//!
//! `GET {base}/api/oauth/profile` reports the organization (`organization.uuid`,
//! cached in account meta for redemptions) and its rate-limit tier.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{BankedGrant, GrantClears, GrantScope};
use pill_router_core::netguard::{Destination, OutboundClient, error_text};
use pill_router_core::quota::{
    BucketKey, BucketKind, QuotaBucket, is_non_model_scope_suffix, scoped_weekly_matches_text,
};
use pill_router_core::{ConfigStore, OAuthCredential, SubscriptionProvider};
use serde_json::Value;
use std::collections::BTreeMap;

use super::{
    ANTHROPIC_OAUTH_BETA, GrantsRead, PollError, PollResult, QuotaPoller, anthropic_user_agent,
    raw_grant_id, read_json, scoped_grant_id,
};
use crate::util::{first, num, parse_time, parse_time_to_limit};

/// Whether `r` already reports a scoped weekly bucket for `scope`, in any
/// casing.
fn has_scoped(r: &PollResult, scope: &str) -> bool {
    r.buckets.iter().any(|b| {
        b.key.kind == BucketKind::ScopedWeekly
            && b.key
                .scope
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(scope))
    })
}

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
                "scoped_weekly"
                | "scoped"
                | "model_weekly"
                | "seven_day_scoped"
                | "seven_day_overage_included"
                | "overage_included" => GrantClears::ScopedWeekly,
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

/// The fields that may hold a grant's id.
const GRANT_ID_FIELDS: [&str; 4] = ["id", "grant_id", "credit_id", "uuid"];

/// The provider's id for the grant that the list entry `g` is about. `None`
/// when it does not say which: it could not be redeemed, as that takes the id.
pub(super) fn listed_id(g: &Value) -> Option<String> {
    match first(g, &GRANT_ID_FIELDS)? {
        Value::String(id) if !id.trim().is_empty() => Some(id.clone()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

/// The fields that may hold how many resets a grant has left.
const COUNT_FIELDS: [&str; 4] = ["resets_left", "remaining", "count", "quantity"];

/// How many resets the list entry `g` counts as having left. Without a count,
/// or with one that cannot be, it is one reset.
fn assumed_left(g: &Value) -> u32 {
    num(first(g, &COUNT_FIELDS))
        .filter(|n| n.is_finite() && *n <= f64::from(u32::MAX))
        .map_or(1, |n| n.max(0.0) as u32)
}

/// How many resets the list entry `g` clearly says are left: a whole number of
/// 0 or more. `None`: whatever [`assumed_left`] makes of it proves nothing.
fn named_left(g: &Value) -> Option<u32> {
    let named = first(g, &COUNT_FIELDS).filter(|v| v.as_str().is_none_or(|s| !s.contains('%')));
    num(named)
        .filter(|n| (0.0..=f64::from(u32::MAX)).contains(n) && n.fract() == 0.0)
        .map(|n| n as u32)
}

/// [`PollResult::listed_counts`] of the list `items`.
pub(super) fn listed_counts(account_id: &str, items: &[Value]) -> BTreeMap<String, Option<u32>> {
    let entry = |g| Some((scoped_grant_id(account_id, &listed_id(g)?), named_left(g)));
    items.iter().filter_map(entry).collect()
}

/// Parse one provider grant object (shared with the OpenAI credits parser).
/// `None` when it does not say which grant it is, or has none left.
pub(crate) fn parse_grant(
    account_id: &str,
    provider: SubscriptionProvider,
    g: &Value,
    restarts_week: bool,
) -> Option<BankedGrant> {
    let id = scoped_grant_id(account_id, &listed_id(g)?);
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
    let resets_left = assumed_left(g);
    if resets_left == 0 {
        // Spent history (e.g. last month's reset): nothing left to redeem.
        return None;
    }
    Some(BankedGrant {
        id,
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
                "use_requires_limit",
                "requires_rate_limited",
                "requires_limit_reached",
            ],
        )
        .and_then(Value::as_bool)
        .unwrap_or(false),
        // Dropped, an absurd date would open what it keeps closed.
        starts_at: first(g, &["starts_at", "available_at", "valid_from"])
            .and_then(parse_time_to_limit),
        expires_at: first(g, &["expires_at", "ends_at", "expiry", "valid_until"])
            .and_then(parse_time_to_limit),
        cooldown_until: first(g, &["cooldown_until", "next_available_at"])
            .and_then(parse_time_to_limit),
        usable_now: usable,
        paused: g.get("paused").and_then(Value::as_bool).unwrap_or(false),
        unavailable_reason,
        resets_left,
    })
}

/// Grants may be an array, or an object holding the array under a known key.
/// The list of grants in `v` (the list itself, or an object that holds it).
/// `None`: there is none, not even an empty one.
pub(crate) fn grant_list(v: &Value) -> Option<&[Value]> {
    let list = match v {
        Value::Object(_) => first(v, &["grants", "resets", "credits", "items", "data"])?,
        v => v,
    };
    list.as_array().map(Vec::as_slice)
}

/// What the usage payload's field about banked resets, `raw`, says.
fn grants_read(raw: Option<&Value>) -> GrantsRead {
    let field = |k| raw.and_then(|r| r.get(k));
    let eligible = field("eligible").filter(|e| !e.is_null());
    let ineligible = eligible.and_then(Value::as_bool) == Some(false);
    // Withheld from this client surface: Anthropic no longer accepts the user
    // agent sent, and a list that comes with it says nothing.
    if ineligible && field("ineligible_reason").and_then(Value::as_str) == Some("surface") {
        return GrantsRead::Unknown;
    }
    match raw.and_then(grant_list) {
        None => GrantsRead::Missing,
        // Neither yes nor no is not a yes.
        Some(_) if eligible.is_some_and(|e| e.as_bool() != Some(true)) => GrantsRead::Unproven,
        Some(items) => GrantsRead::of_list(items),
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
            if is_non_model_scope_suffix(scope) {
                continue;
            }
            if let Some(b) = window(w, BucketKey::scoped(BucketKind::ScopedWeekly, scope)) {
                r.buckets.push(b);
            }
        }
    }
    if let Some(Value::Array(items)) = v.get("scoped") {
        for it in items {
            if let Some(scope) = first(it, &["scope", "model", "family"])
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !is_non_model_scope_suffix(s))
            {
                if has_scoped(&r, scope) {
                    continue;
                }
                let key = BucketKey::scoped(BucketKind::ScopedWeekly, scope);
                if let Some(b) = window(it, key) {
                    r.buckets.push(b);
                }
            }
        }
    }
    add_scoped_limits(&mut r, v);
    let raw = first(v, &["cedar_ember", "banked_resets", "reset_grants"]);
    r.grants_read = grants_read(raw);
    let listed = match r.grants_read {
        GrantsRead::Unknown => None,
        _ => raw.and_then(grant_list),
    };
    // An account-wide cooldown applies to every grant that names none itself.
    let cooldown = raw
        .filter(|c| c.is_object())
        .and_then(|c| first(c, &["cooldown_until", "next_available_at"]))
        .and_then(parse_time_to_limit);
    let scopes: Vec<String> = r
        .buckets
        .iter()
        .filter(|b| b.key.kind == BucketKind::ScopedWeekly)
        .filter_map(|b| b.key.scope.clone())
        .collect();
    let listed = listed.unwrap_or_default();
    r.listed_counts = listed_counts(account_id, listed);
    for g in listed {
        if let Some(mut grant) = parse_grant(account_id, SubscriptionProvider::ClaudeCode, g, false)
        {
            // Go writes `0001-01-01` for none: read as the start of 1970.
            let own = grant.cooldown_until;
            if own.is_none_or(|t| t <= DateTime::UNIX_EPOCH) {
                grant.cooldown_until = cooldown.or(own);
            }
            let was_all_models = grant.scope == GrantScope::AllModels;
            infer_grant_scope(account_id, &mut grant, &scopes);
            // A grant read as one model's only now gets that model's default:
            // a scoped reset that keeps the week's clock hands its use back to
            // the weekly limit. An explicit flag always wins.
            let explicit = g
                .get("gives_back_weekly")
                .and_then(Value::as_bool)
                .is_some();
            if was_all_models && grant.scope != GrantScope::AllModels && !explicit {
                grant.gives_back_weekly = !grant.restarts_week;
            }
            r.grants.push(grant);
        }
    }
    r
}

/// Scope name of a `limits[]` entry: a string, or `{model: {display_name | id | name}}`.
fn limit_scope(v: &Value) -> Option<String> {
    let s = match v {
        Value::String(s) => s.clone(),
        Value::Object(_) => [
            "/model/display_name",
            "/model/id",
            "/model/name",
            "/display_name",
            "/name",
            "/id",
        ]
        .iter()
        .find_map(|p| v.pointer(p).and_then(Value::as_str))?
        .to_string(),
        _ => return None,
    };
    let s = s
        .trim()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("_");
    (!s.is_empty()).then_some(s)
}

/// Scoped weekly limits reported under `limits[]` (`kind: "weekly_scoped"`),
/// with their share of the base weekly allowance from `weekly_scoped_shares[]`
/// (matched by `limit_index`). Scopes already reported elsewhere are kept.
fn add_scoped_limits(r: &mut PollResult, v: &Value) {
    let Some(Value::Array(limits)) = v.get("limits") else {
        return;
    };
    let shares: Vec<(usize, f64)> = v
        .get("weekly_scoped_shares")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| {
                    let idx = num(s.get("limit_index"))?;
                    let pct = num(s.get("allowance_percent_of_weekly"))?;
                    (idx >= 0.0).then_some((idx as usize, pct))
                })
                .collect()
        })
        .unwrap_or_default();
    for (i, l) in limits.iter().enumerate() {
        let kind = l.get("kind").and_then(Value::as_str).unwrap_or("");
        if !kind.eq_ignore_ascii_case("weekly_scoped") {
            continue;
        }
        let Some(scope) = l.get("scope").and_then(limit_scope) else {
            continue;
        };
        if is_non_model_scope_suffix(&scope) || has_scoped(r, &scope) {
            continue;
        }
        let key = BucketKey::scoped(BucketKind::ScopedWeekly, scope);
        let Some(used) = num(first(l, &["percent", "utilization", "used_percent"])) else {
            continue;
        };
        let resets = first(l, &["resets_at", "reset_at", "resetsAt"]).and_then(parse_time);
        let mut b = QuotaBucket::new(key, used.clamp(0.0, 100.0), resets);
        b.allowance_of_weekly = shares
            .iter()
            .find(|(idx, _)| *idx == i)
            .map(|(_, pct)| pct / 100.0)
            .or_else(|| num(l.get("allowance_of_weekly")));
        r.buckets.push(b);
    }
}

/// A grant without an explicit scope that clears a scoped weekly window but
/// not the base weekly one (e.g. a model-launch reset clearing `five_hour` and
/// `seven_day_overage_included`) belongs to one model: the scoped weekly
/// bucket its id or label names, else the only scoped weekly bucket reported.
/// Left as all-models when that is ambiguous. Names match by whole token, in
/// any casing, with codenames read as their family (see
/// `scoped_weekly_matches_text`): `An Opus reset` names `omelette`, and
/// `Fable 5.2 reset` names `claude_fable_5.2`. The id and the label must each
/// name the scope on their own, so a stray digit in one never completes a
/// version the other leaves out (id `ce_2` with `Fable 5.1 reset` does not
/// name `claude_fable_5.2`). Only the provider's own grant
/// id and the label are matched: the `<account_id>:` prefix of `grant.id`
/// must never pick a scope (an account named `fable-max` is not a hint).
fn infer_grant_scope(account_id: &str, grant: &mut BankedGrant, scopes: &[String]) {
    if grant.scope != GrantScope::AllModels
        || !grant.clears(GrantClears::ScopedWeekly)
        || grant.clears(GrantClears::SevenDay)
    {
        return;
    }
    let raw = raw_grant_id(account_id, &grant.id);
    let named: Vec<&String> = scopes
        .iter()
        .filter(|s| {
            scoped_weekly_matches_text(s, raw) || scoped_weekly_matches_text(s, &grant.label)
        })
        .collect();
    let pick = match (named.as_slice(), scopes) {
        ([one], _) => Some(*one),
        ([], [only]) => Some(only),
        _ => None,
    };
    if let Some(s) = pick {
        grant.scope = GrantScope::Scoped(s.clone());
    }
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

/// How often the "banked resets hidden from this surface" warning repeats
/// per account.
const SURFACE_WARN_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

pub struct AnthropicPoller {
    http: OutboundClient,
    config: ConfigStore,
    /// Last "surface" warning per account (throttles the log line).
    surface_warned: parking_lot::Mutex<std::collections::HashMap<String, std::time::Instant>>,
}

impl AnthropicPoller {
    pub fn new(http: OutboundClient, config: ConfigStore) -> Self {
        Self {
            http,
            config,
            surface_warned: parking_lot::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn get(
        &self,
        url: String,
        token: &str,
        user_agent: &str,
    ) -> Result<reqwest::RequestBuilder, PollError> {
        let rb = self
            .http
            .get(Destination::Account, url)
            .map_err(|why| PollError::Transport(why.to_string()))?
            .bearer_auth(token)
            .header("anthropic-beta", ANTHROPIC_OAUTH_BETA)
            .header("user-agent", user_agent);
        Ok(rb)
    }

    /// Log (at most hourly per account) that banked resets are hidden because
    /// the user agent is no longer accepted, so version drift is visible.
    fn warn_surface(&self, account_id: &str, user_agent: &str) {
        let now = std::time::Instant::now();
        let mut seen = self.surface_warned.lock();
        if seen
            .get(account_id)
            .is_some_and(|t| now.duration_since(*t) < SURFACE_WARN_EVERY)
        {
            return;
        }
        seen.insert(account_id.to_string(), now);
        tracing::warn!(
            account_id = %account_id,
            ineligible_reason = "surface",
            user_agent = %user_agent,
            "Anthropic withholds banked resets from this client surface; \
             set pollers.anthropic_user_agent to a current Claude CLI user agent"
        );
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
        let cfg = self.config.current();
        let base = cfg
            .pollers
            .anthropic_base()
            .map_err(|e| PollError::Transport(e.to_string()))?;
        let ua = anthropic_user_agent(&cfg.pollers);
        let token = cred.access_token.expose();
        let resp = self
            .get(
                format!("{base}/api/oauth/usage?cedar_ember=1&skip_spend=1"),
                token,
                &ua,
            )?
            .send()
            .await
            .map_err(|e| PollError::Transport(error_text(e)))?;
        if matches!(resp.status().as_u16(), 401 | 403) {
            return Ok(PollResult::unauthorized());
        }
        let usage = read_json(resp).await?;
        let mut r = parse_anthropic_usage(&account.id, &usage);
        if r.grants_read == GrantsRead::Unknown {
            self.warn_surface(&account.id, &ua);
        }
        if r.buckets.is_empty() {
            // A payload with no recognizable window must not wipe live quota.
            return Err(PollError::Parse(
                "usage payload contained no quota windows".into(),
            ));
        }
        // Profile is best-effort: a failure there must not hide live quota.
        if let Ok(resp) = self
            .get(format!("{base}/api/oauth/profile"), token, &ua)?
            .send()
            .await
            && resp.status().is_success()
            && let Ok(p) = resp.json::<Value>().await
        {
            r.plan_tier = parse_anthropic_profile(&p);
            r.org_ref = parse_anthropic_org_uuid(&p);
        }
        // The credential's plan is coarser than a polled one (Claude Code
        // writes `max` for both 5x and 20x): use it only when nothing is
        // configured, so a failed profile call never downgrades a known plan.
        if r.plan_tier.is_none() && account.plan_tier.trim().is_empty() {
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

    /// The `cedar_ember` / `limits[]` shape the usage endpoint returns to the
    /// Claude CLI surface.
    fn live_payload() -> Value {
        json!({
            "five_hour": {"utilization": 12.0, "resets_at": "2026-12-05T03:00:00+00:00"},
            "seven_day": {"utilization": 40.0, "resets_at": "2026-12-09T08:00:00+00:00"},
            "seven_day_oauth_apps": null,
            "seven_day_opus": null,
            "limits": [
                {"kind": "five_hour", "percent": 12, "resets_at": "2026-12-05T03:00:00+00:00"},
                {"kind": "weekly", "percent": 40, "resets_at": "2026-12-09T08:00:00+00:00"},
                {"kind": "weekly_scoped", "percent": 92, "resets_at": "2026-12-09T08:00:00+00:00",
                 "scope": {"model": {"display_name": "Fable"}}}
            ],
            "weekly_scoped_shares": [{"limit_index": 2, "allowance_percent_of_weekly": 50}],
            "cedar_ember": {
                "eligible": true,
                "grants": [
                    {
                        "id": "launch-2610-fable",
                        "label": "New model launch: one Fable reset for Max, Team Premium and Enterprise Premium",
                        "resets_total": 1,
                        "resets_left": 1,
                        "starts_at": "2026-11-09T18:00:00+00:00",
                        "ends_at": "2027-03-09T07:59:00+00:00",
                        "clears": ["five_hour", "seven_day_overage_included"],
                        "paused": false,
                        "usable_now": true,
                        "use_requires_limit": false,
                        "type": "full",
                        "unavailable_reason": null,
                        "gives_back_weekly": true
                    },
                    {
                        "id": "full-reset-2611",
                        "label": "One full limit reset (November 2026)",
                        "resets_total": 1,
                        "resets_left": 0,
                        "starts_at": "2026-11-10T21:30:00+00:00",
                        "ends_at": "2026-12-10T22:00:00+00:00",
                        "clears": ["five_hour", "seven_day", "seven_day_overage_included"],
                        "paused": false,
                        "usable_now": false,
                        "use_requires_limit": false,
                        "type": "full",
                        "unavailable_reason": "unavailable",
                        "gives_back_weekly": false
                    }
                ]
            }
        })
    }

    #[test]
    fn parses_live_cedar_ember_grants_and_scoped_limits() {
        let r = parse_anthropic_usage("cc-1", &live_payload());
        let keys: Vec<String> = r.buckets.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(
            keys,
            vec!["five_hour", "seven_day", "scoped_weekly:fable"],
            "limits[] adds the Fable lane; the five_hour / weekly entries are not duplicated"
        );
        let fable = &r.buckets[2];
        assert_eq!(fable.used_pct, 92.0);
        assert_eq!(fable.allowance_of_weekly, Some(0.5));
        assert!(fable.resets_at.is_some());

        // The spent November grant is history, not a bankable reset.
        assert_eq!(r.grants.len(), 1);
        let g = &r.grants[0];
        assert_eq!(g.id, "cc-1:launch-2610-fable");
        assert_eq!(
            g.clears,
            vec![GrantClears::FiveHour, GrantClears::ScopedWeekly]
        );
        assert_eq!(g.scope, GrantScope::Scoped("fable".into()));
        assert!(g.gives_back_weekly && g.usable_now && !g.requires_limit);
        assert_eq!(
            g.expires_at,
            parse_time(&json!("2027-03-09T07:59:00+00:00"))
        );
        assert!(g.starts_at.is_some());
        assert_eq!(g.unavailable_reason, None);
        assert_eq!(g.resets_left, 1);
    }

    #[test]
    fn inferred_scope_gives_back_weekly_unless_the_payload_says_otherwise() {
        let parse = |flag: Option<bool>| {
            let mut v = live_payload();
            let g = &mut v["cedar_ember"]["grants"][0];
            let obj = g.as_object_mut().unwrap();
            match flag {
                Some(b) => {
                    obj.insert("gives_back_weekly".into(), json!(b));
                }
                None => {
                    obj.remove("gives_back_weekly");
                }
            }
            parse_anthropic_usage("cc-1", &v).grants.remove(0)
        };
        // Omitted: the grant names no scope, but it is inferred as Fable's,
        // and a Fable reset that keeps the week's clock gives its share back.
        let g = parse(None);
        assert_eq!(g.scope, GrantScope::Scoped("fable".into()));
        assert!(!g.restarts_week);
        assert!(g.gives_back_weekly);
        // An explicit `false` is kept.
        let g = parse(Some(false));
        assert_eq!(g.scope, GrantScope::Scoped("fable".into()));
        assert!(!g.gives_back_weekly);
        assert!(parse(Some(true)).gives_back_weekly);
    }

    #[test]
    fn a_count_that_cannot_be_is_one_reset() {
        for (count, left) in [
            (json!(3), Some(3)),
            (json!("3"), Some(3)),
            (json!(4294967295_u64), Some(u32::MAX)),
            (json!(4294967296_u64), Some(1)),
            (json!("inf"), Some(1)),
            (json!("-inf"), Some(1)),
            (json!("1e400"), Some(1)),
            (json!("NaN"), Some(1)),
            (json!("x"), Some(1)),
            (json!(null), Some(1)),
            // Odd, but read as ever.
            (json!("2%"), Some(2)),
            (json!(1.9), Some(1)),
            (json!(0.5), None),
            (json!(-1), None),
            (json!(0), None),
        ] {
            let entry = json!({"id": "g", "count": count});
            let g = parse_grant("cc", SubscriptionProvider::ClaudeCode, &entry, false);
            assert_eq!(g.map(|g| g.resets_left), left, "{entry}");
        }
    }

    fn text(at: Option<DateTime<Utc>>) -> Option<String> {
        at.map(|t| t.to_rfc3339())
    }

    /// The ends of the years 1970 to 9999.
    const START: &str = "1970-01-01T00:00:00+00:00";
    const END: &str = "9999-12-31T23:59:59+00:00";

    /// Dates of a reset outside 1970 to 9999, and which end each is moved to.
    fn absurd_dates() -> Vec<(Value, &'static str)> {
        vec![
            (json!("9999-12-31T23:59:59-00:01"), END),
            // The first second after 9999.
            (json!(253_402_300_800_u64), END),
            (json!("253402300800"), END),
            (json!(1.8e15), END),
            (json!("1.8e15"), END),
            // Too large for chrono.
            (json!(1e30), END),
            (json!("1e30"), END),
            (json!("0001-01-01T00:00:00Z"), START),
            (json!("1969-12-31T23:59:59Z"), START),
            (json!("1970-01-01T00:00:00+00:01"), START),
        ]
    }

    #[test]
    fn a_resets_absurd_date_closes_it_as_a_real_one_would() {
        let now = Utc::now();
        let later = now + chrono::Duration::hours(5);
        let db = pill_router_core::Database::open_in_memory().unwrap();
        for (v, end) in absurd_dates() {
            for (field, open) in [
                ("starts_at", end == START),
                ("cooldown_until", end == START),
                ("expires_at", end == END),
            ] {
                // Nothing but the date says whether it is usable.
                let entry = json!({"id": "g", "clears": ["five_hour"], field: v});
                let claude = json!({"cedar_ember": {"grants": [entry]}});
                let claude = parse_anthropic_usage("a", &claude).grants;
                let codex = json!({"credits": [entry]});
                let codex = super::super::parse_openai_credits("a", &codex).unwrap();
                for grants in [claude, codex] {
                    let g = &grants[0];
                    assert!(g.usable_now, "{entry}");
                    assert_eq!(g.redeemable_at(now), open, "{entry}");
                    assert_eq!(g.redeemable_at(later), open, "{entry}");
                    let at = match field {
                        "starts_at" => g.starts_at,
                        "expires_at" => g.expires_at,
                        _ => g.cooldown_until,
                    };
                    assert_eq!(text(at).as_deref(), Some(end), "{entry}");
                    db.save_grants("a", &grants).unwrap();
                    assert_eq!(db.list_grants().unwrap(), grants, "{entry}");
                }
            }
        }
        for v in [json!(0), json!(-1), json!("-1"), json!("soon"), json!(null)] {
            let entry = json!({"id": "g", "starts_at": v, "cooldown_until": v, "expires_at": v});
            let g = parse_grant("a", SubscriptionProvider::ClaudeCode, &entry, false).unwrap();
            assert_eq!((g.starts_at, g.cooldown_until), (None, None), "{entry}");
            assert_eq!(g.expires_at, None, "{entry}");
        }
    }

    /// The last second of 9999 is a date like any other far one, not one of
    /// 1978 in milliseconds.
    #[test]
    fn the_last_second_of_9999_closes_a_reset_as_far_off_dates_do() {
        let now = Utc::now();
        for v in [json!(253_402_300_799_u64), json!("253402300799")] {
            for (field, open) in [
                ("starts_at", false),
                ("cooldown_until", false),
                ("expires_at", true),
            ] {
                let entry = json!({"id": "g", field: v});
                let g = parse_grant("a", SubscriptionProvider::ClaudeCode, &entry, false).unwrap();
                assert_eq!(g.redeemable_at(now), open, "{entry}");
                let at = g.starts_at.or(g.cooldown_until).or(g.expires_at);
                assert_eq!(text(at).as_deref(), Some(END), "{entry}");
            }
        }
    }

    #[test]
    fn a_resets_own_cooldown_of_no_date_leaves_the_account_wide_one() {
        let now = Utc::now();
        let hour = chrono::Duration::hours(1);
        let (running, over) = (now + hour, now - hour);
        let parse = |own: &Value, account: Option<DateTime<Utc>>| {
            let v = json!({"cedar_ember": {
                "cooldown_until": account.map(|t| t.to_rfc3339()),
                "grants": [{"id": "g", "cooldown_until": own}]
            }});
            parse_anthropic_usage("cc", &v).grants.remove(0)
        };
        for own in [
            json!("0001-01-01T00:00:00Z"),
            json!("1969-12-31T23:59:59Z"),
            json!("1970-01-01T00:00:00Z"),
        ] {
            let g = parse(&own, Some(running));
            assert_eq!(g.cooldown_until, Some(running), "{own}");
            assert!(!g.redeemable_at(now), "{own}");
            assert!(g.redeemable_at(running), "{own}");
            assert!(parse(&own, Some(over)).redeemable_at(now), "{own}");
            assert!(parse(&own, None).redeemable_at(now), "{own}");
        }
        // One of its own wins, over or still running.
        for (own, account, open) in [
            (json!("1970-01-01T00:00:01Z"), running, true),
            (json!(over.to_rfc3339()), running, true),
            (json!(running.to_rfc3339()), over, false),
        ] {
            let g = parse(&own, Some(account));
            assert_ne!(g.cooldown_until, Some(account), "{own}");
            assert_eq!(g.redeemable_at(now), open, "{own}");
        }
    }

    #[test]
    fn an_absurd_account_wide_cooldown_closes_every_reset_without_its_own() {
        let now = Utc::now();
        for (v, end) in absurd_dates() {
            for field in ["cooldown_until", "next_available_at"] {
                let v = json!({"cedar_ember": {field: v, "grants": [
                    {"id": "a", "clears": ["five_hour"]},
                    {"id": "b", "clears": ["five_hour"], "cooldown_until": "0001-01-01T00:00:00Z"},
                    {"id": "c", "clears": ["five_hour"], "cooldown_until": "2020-01-01T00:00:00Z"}
                ]}});
                let g = parse_anthropic_usage("cc", &v).grants;
                // `b` names none either: that is how Go writes "none".
                for g in &g[..2] {
                    assert_eq!(text(g.cooldown_until).as_deref(), Some(end), "{v}");
                    assert_eq!(g.redeemable_at(now), end == START, "{v}");
                }
                // Its own cooldown is over, whatever the account's says.
                assert!(g[2].redeemable_at(now), "{v}");
            }
        }
    }

    #[test]
    fn grant_field_aliases_and_inherited_cooldown() {
        let v = json!({
            "five_hour": {"utilization": 1},
            "cedar_ember": {
                "eligible": true,
                "cooldown_until": "2030-01-02T00:00:00Z",
                "grants": [
                    {"id": "a", "use_requires_limit": true, "clears": ["seven_day_scoped"]},
                    {"id": "b", "clears": ["overage_included"], "cooldown_until": "2030-01-03T00:00:00Z"},
                    {"id": "c", "clears": ["five_hour", "seven_day"]}
                ]
            }
        });
        let r = parse_anthropic_usage("cc", &v);
        assert_eq!(r.grants.len(), 3);
        assert!(r.grants[0].requires_limit);
        assert_eq!(r.grants[0].clears, vec![GrantClears::ScopedWeekly]);
        assert_eq!(r.grants[1].clears, vec![GrantClears::ScopedWeekly]);
        let at = |s: &str| parse_time(&json!(s));
        assert_eq!(r.grants[0].cooldown_until, at("2030-01-02T00:00:00Z"));
        assert_eq!(r.grants[1].cooldown_until, at("2030-01-03T00:00:00Z"));
        assert_eq!(r.grants[2].cooldown_until, at("2030-01-02T00:00:00Z"));
        // No scoped weekly bucket to attach to: scope stays all-models.
        assert_eq!(r.grants[0].scope, GrantScope::AllModels);
        assert_eq!(r.grants[2].scope, GrantScope::AllModels);
    }

    #[test]
    fn scope_inference_needs_an_unambiguous_model() {
        let grant = |label: &str| json!({"id": "g", "label": label, "clears": ["five_hour", "seven_day_overage_included"]});
        let payload = |label: &str| {
            json!({
                "five_hour": {"utilization": 1},
                "seven_day_opus": {"utilization": 5},
                "limits": [{"kind": "weekly_scoped", "percent": 3,
                            "scope": {"model": {"display_name": "Fable"}}}],
                "cedar_ember": {"grants": [grant(label)]}
            })
        };
        let scope = |label: &str| {
            parse_anthropic_usage("cc", &payload(label)).grants[0]
                .scope
                .clone()
        };
        assert_eq!(scope("A Fable reset"), GrantScope::Scoped("fable".into()));
        assert_eq!(scope("An Opus reset"), GrantScope::Scoped("opus".into()));
        // Two scoped lanes and no model named: left all-models.
        assert_eq!(scope("A reset"), GrantScope::AllModels);
    }

    #[test]
    fn tells_withheld_missing_and_listed_grants_apart() {
        let live = parse_anthropic_usage("cc", &live_payload());
        assert_eq!(live.grants_read, GrantsRead::Listed);
        let one = json!([{"id": "g"}]);
        for (reason, list, want, grants) in [
            (json!("surface"), json!(null), GrantsRead::Unknown, 0),
            (json!("surface"), json!([]), GrantsRead::Unknown, 0),
            (json!("surface"), one.clone(), GrantsRead::Unknown, 0),
            (json!("plan"), json!(null), GrantsRead::Missing, 0),
            (json!("plan"), json!([]), GrantsRead::Unproven, 0),
            (json!(null), one.clone(), GrantsRead::Unproven, 1),
        ] {
            for field in ["cedar_ember", "banked_resets", "reset_grants"] {
                let v = json!({field: {
                    "eligible": false, "ineligible_reason": reason, "grants": list
                }});
                let r = parse_anthropic_usage("cc", &v);
                assert_eq!((r.grants_read, r.grants.len()), (want, grants), "{v}");
            }
        }
        for (v, want, grants) in [
            (json!({}), GrantsRead::Missing, 0),
            (json!({"cedar_ember": null}), GrantsRead::Missing, 0),
            (json!({"cedar_ember": {}}), GrantsRead::Missing, 0),
            (
                json!({"cedar_ember": {"eligible": true}}),
                GrantsRead::Missing,
                0,
            ),
            (json!({"cedar_ember": []}), GrantsRead::Listed, 0),
            (
                json!({"cedar_ember": {"grants": []}}),
                GrantsRead::Listed,
                0,
            ),
            // Only an account that is not eligible is told why.
            (
                json!({"cedar_ember": {"ineligible_reason": "surface", "grants": one}}),
                GrantsRead::Listed,
                1,
            ),
        ] {
            let r = parse_anthropic_usage("cc", &v);
            assert_eq!((r.grants_read, r.grants.len()), (want, grants), "{v}");
        }
    }

    #[test]
    fn account_id_never_picks_a_grant_scope() {
        // The account is named after a model; the grant names none, and two
        // scoped lanes exist, so it must stay all-models.
        let v = json!({
            "five_hour": {"utilization": 1},
            "seven_day_opus": {"utilization": 5},
            "limits": [{"kind": "weekly_scoped", "percent": 3,
                        "scope": {"model": {"display_name": "Fable"}}}],
            "cedar_ember": {"grants": [{
                "id": "full-reset-2611",
                "label": "One limit reset (November 2026)",
                "clears": ["five_hour", "seven_day_overage_included"]
            }]}
        });
        let r = parse_anthropic_usage("fable-max", &v);
        assert_eq!(r.grants[0].id, "fable-max:full-reset-2611");
        assert_eq!(r.grants[0].scope, GrantScope::AllModels);
        // The provider's own id still names a model when it does.
        let mut named = v.clone();
        named["cedar_ember"]["grants"][0]["id"] = json!("launch-2610-fable");
        let r = parse_anthropic_usage("opus-team", &named);
        assert_eq!(r.grants[0].scope, GrantScope::Scoped("fable".into()));
    }

    /// A usage payload with an Opus lane under its codename and a second
    /// scoped lane (`second`), plus one scope-less grant clearing a scoped
    /// weekly window.
    fn two_lane_grant(second: Value, id: &str, label: &str) -> Value {
        let mut v = json!({
            "five_hour": {"utilization": 1},
            "seven_day_omelette": {"utilization": 20},
            "cedar_ember": {"grants": [{
                "id": id,
                "label": label,
                "clears": ["five_hour", "seven_day_overage_included"]
            }]}
        });
        let obj = v.as_object_mut().unwrap();
        for (k, w) in second.as_object().unwrap() {
            obj.insert(k.clone(), w.clone());
        }
        v
    }

    fn inferred_scope(account: &str, v: &Value) -> GrantScope {
        let r = parse_anthropic_usage(account, v);
        assert_eq!(r.grants.len(), 1);
        r.grants[0].scope.clone()
    }

    #[test]
    fn grant_scope_reads_codenames_case_and_display_names() {
        let fable = json!({"scoped": [{"scope": "Fable", "utilization": 10}]});
        let fable_5_2 = json!({"limits": [{"kind": "weekly_scoped", "percent": 3,
            "scope": {"model": {"display_name": "Claude Fable 5.2"}}}]});
        // Space-separated display names with a context size become
        // `_`-joined lanes (`claude_opus_4.6_1m`).
        let opus_1m = json!({"limits": [{"kind": "weekly_scoped", "percent": 3,
            "scope": {"model": {"display_name": "Claude Opus 4.6 1M"}}}]});
        let sonnet_200k = json!({"limits": [{"kind": "weekly_scoped", "percent": 3,
            "scope": {"model": {"display_name": "Claude Sonnet 4.5 200K"}}}]});
        // Lowercase lanes the old substring match would have picked.
        let fable_lower = json!({"seven_day_fable": {"utilization": 10}});
        let opus_lower = json!({"seven_day_opus": {"utilization": 10}});
        let omelette = GrantScope::Scoped("omelette".into());
        for (second, id, label, want) in [
            (&fable, "r-1", "An Opus reset", omelette.clone()),
            (&fable, "r-1", "Reset: Opus weekly", omelette.clone()),
            (
                &fable,
                "omelette-launch",
                "One limit reset",
                omelette.clone(),
            ),
            (&fable_5_2, "r-1", "An Opus reset", omelette.clone()),
            (
                &fable_5_2,
                "r-1",
                "Fable 5.2 reset",
                GrantScope::Scoped("claude_fable_5.2".into()),
            ),
            (
                &fable_5_2,
                "launch-fable-5-2",
                "One limit reset",
                GrantScope::Scoped("claude_fable_5.2".into()),
            ),
            (&fable_5_2, "r-1", "Fable 5.1 reset", GrantScope::AllModels),
            // Id digits never complete a version the label leaves out.
            (&fable_5_2, "ce_2", "Fable 5.1 reset", GrantScope::AllModels),
            (&fable_5_2, "r-2", "Fable 5.1 reset", GrantScope::AllModels),
            (
                &fable_5_2,
                "3f2a9c1e-5b7d-4e8a-9123-abcdef012345",
                "Fable launch reset",
                GrantScope::AllModels,
            ),
            (
                &fable,
                "r-1",
                "a fable reset",
                GrantScope::Scoped("Fable".into()),
            ),
            // Substrings are not names.
            (&fable, "r-1", "An octopus reset", GrantScope::AllModels),
            (
                &opus_lower,
                "r-1",
                "An octopus reset",
                GrantScope::AllModels,
            ),
            (
                &fable_lower,
                "unaffable",
                "One limit reset",
                GrantScope::AllModels,
            ),
            // Naming both lanes is ambiguous.
            (&fable, "r-1", "Opus and Fable reset", GrantScope::AllModels),
            // Stray digits in one label never complete a version.
            (
                &fable_5_2,
                "r-1",
                "Fable 5.1 reset (2 left)",
                GrantScope::AllModels,
            ),
            (&fable_5_2, "r-1", "Fable 2.5 reset", GrantScope::AllModels),
            (
                &fable_5_2,
                "r-1",
                "Fable v5.2 reset",
                GrantScope::Scoped("claude_fable_5.2".into()),
            ),
            // A context-size lane and `omelette` both name an Opus 4.6 1M
            // reset, so it stays ambiguous; another version names only
            // `omelette`.
            (
                &opus_1m,
                "r-1",
                "Claude Opus 4.6 1M reset",
                GrantScope::AllModels,
            ),
            (
                &opus_1m,
                "r-1",
                "Claude Opus 4.5 1M reset",
                omelette.clone(),
            ),
            (
                &sonnet_200k,
                "r-1",
                "Claude Sonnet 4.5 200K reset",
                GrantScope::Scoped("claude_sonnet_4.5_200k".into()),
            ),
        ] {
            let v = two_lane_grant(second.clone(), id, label);
            assert_eq!(inferred_scope("cc", &v), want, "{id:?} / {label:?}");
        }

        // Without an Opus codename lane, the context-size lane is the only
        // one an Opus 4.6 1M reset names.
        let v = json!({
            "five_hour": {"utilization": 1},
            "seven_day_sonnet": {"utilization": 20},
            "limits": [{"kind": "weekly_scoped", "percent": 3,
                        "scope": {"model": {"display_name": "Claude Opus 4.6 1M"}}}],
            "cedar_ember": {"grants": [{
                "id": "r-1",
                "label": "Claude Opus 4.6 1M reset",
                "clears": ["five_hour", "seven_day_overage_included"]
            }]}
        });
        assert_eq!(
            inferred_scope("cc", &v),
            GrantScope::Scoped("claude_opus_4.6_1m".into())
        );
    }

    #[test]
    fn model_named_account_never_picks_a_codename_scope() {
        let fable = json!({"scoped": [{"scope": "Fable", "utilization": 10}]});
        for account in ["opus-max", "omelette-max", "fable-max"] {
            let v = two_lane_grant(fable.clone(), "full-reset-2611", "One limit reset");
            assert_eq!(
                inferred_scope(account, &v),
                GrantScope::AllModels,
                "{account}"
            );
        }
        // With one scoped lane, an unnamed grant still falls to it.
        let v = json!({
            "five_hour": {"utilization": 1},
            "seven_day_omelette": {"utilization": 20},
            "cedar_ember": {"grants": [{
                "id": "full-reset-2611",
                "label": "One limit reset",
                "clears": ["five_hour", "seven_day_overage_included"]
            }]}
        });
        assert_eq!(
            inferred_scope("fable-max", &v),
            GrantScope::Scoped("omelette".into())
        );
    }

    #[test]
    fn overage_included_window_is_not_a_model_lane() {
        let v = json!({
            "five_hour": {"utilization": 1},
            "seven_day_overage_included": {"utilization": 30}
        });
        let r = parse_anthropic_usage("cc", &v);
        assert_eq!(r.buckets.len(), 1);
    }

    #[test]
    fn cowork_window_is_not_a_model_lane() {
        let v = json!({
            "five_hour": {"utilization": 1},
            "seven_day_cowork": {"utilization": 70},
            "seven_day_omelette": {"utilization": 20}
        });
        let r = parse_anthropic_usage("cc", &v);
        let keys: Vec<String> = r.buckets.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(keys, vec!["five_hour", "scoped_weekly:omelette"]);
    }

    #[test]
    fn scoped_entries_dedupe_and_skip_non_scopes_in_any_casing() {
        let v = json!({
            "five_hour": {"utilization": 1},
            "seven_day_fable": {"utilization": 25},
            "scoped": [
                {"scope": "Fable", "utilization": 90},
                {"scope": "cowork", "utilization": 70},
                {"scope": "Cowork", "utilization": 70}
            ],
            "limits": [
                {"kind": "weekly_scoped", "percent": 80,
                 "scope": {"model": {"display_name": "FABLE"}}},
                {"kind": "weekly_scoped", "percent": 60, "scope": "Cowork"}
            ]
        });
        let r = parse_anthropic_usage("cc", &v);
        let keys: Vec<String> = r.buckets.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(keys, vec!["five_hour", "scoped_weekly:fable"]);
        assert_eq!(r.buckets[1].used_pct, 25.0, "the first report is kept");
    }

    #[test]
    fn scoped_entries_are_trimmed_and_blank_ones_skipped() {
        let v = json!({
            "five_hour": {"utilization": 1},
            "scoped": [
                {"scope": "  fable ", "utilization": 10},
                {"scope": "   ", "utilization": 20},
                {"scope": "", "utilization": 30}
            ]
        });
        let r = parse_anthropic_usage("cc", &v);
        let keys: Vec<String> = r.buckets.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(keys, vec!["five_hour", "scoped_weekly:fable"]);
    }

    #[test]
    fn display_name_limit_resolves_for_its_model_only() {
        use pill_router_core::quota::resolve_buckets;
        let v = json!({
            "five_hour": {"utilization": 1},
            "seven_day": {"utilization": 30},
            "limits": [{"kind": "weekly_scoped", "percent": 40,
                        "scope": {"model": {"display_name": "Claude Fable 5.2"}}}]
        });
        let r = parse_anthropic_usage("cc", &v);
        let key = BucketKey::scoped(BucketKind::ScopedWeekly, "claude_fable_5.2");
        assert!(r.buckets.iter().any(|b| b.key == key), "{:?}", r.buckets);
        let draws = |model: &str| {
            resolve_buckets(SubscriptionProvider::ClaudeCode, model, &r.buckets).contains(&key)
        };
        assert!(draws("claude-fable-5-2"));
        assert!(draws("claude-fable-5-2-20261201"));
        assert!(!draws("claude-fable-5-1"));
        assert!(!draws("claude-opus-5-5"));
    }
}
