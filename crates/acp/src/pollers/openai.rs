//! Codex (ChatGPT OAuth) usage poller.
//!
//! `GET {base}/backend-api/wham/usage` reports `plan_type` and a `rate_limit`
//! object with `primary_window` / `secondary_window`, each carrying
//! `used_percent`, `limit_window_seconds` and `reset_at` (unix) or
//! `reset_after_seconds`. An optional `spend_control` object reports an
//! individual spend cap. `GET {base}/backend-api/wham/rate-limit-reset-credits`
//! lists banked reset credits; redeeming one restarts the 7d clock.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use pill_router_core::config::AccountConfig;
use pill_router_core::grants::BankedGrant;
use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket};
use pill_router_core::{ConfigStore, OAuthCredential, SubscriptionProvider};
use serde_json::Value;

use super::anthropic::{grant_items, now, parse_grant};
use super::{PollError, PollResult, QuotaPoller, read_json};
use crate::util::{first, num, parse_time};

fn parse_window(w: &Value, now: DateTime<Utc>) -> Option<(Option<f64>, QuotaBucketDraft)> {
    if !w.is_object() {
        return None;
    }
    let used = num(first(w, &["used_percent", "used_pct", "utilization"]))?;
    let secs = num(first(w, &["limit_window_seconds", "window_seconds"]));
    let resets = first(w, &["reset_at", "resets_at"])
        .and_then(parse_time)
        .or_else(|| num(w.get("reset_after_seconds")).map(|s| now + Duration::seconds(s as i64)));
    Some((secs, QuotaBucketDraft { used, resets }))
}

struct QuotaBucketDraft {
    used: f64,
    resets: Option<DateTime<Utc>>,
}

/// Parse `wham/usage` into buckets (5h, 7d, optional spend cap) and plan tier.
pub fn parse_openai_usage(v: &Value, now: DateTime<Utc>) -> PollResult {
    let mut r = PollResult::default();
    let rl = v.get("rate_limit").unwrap_or(v);
    let windows = [
        (
            first(rl, &["primary_window", "primary"]),
            BucketKind::FiveHour,
        ),
        (
            first(rl, &["secondary_window", "secondary"]),
            BucketKind::SevenDay,
        ),
    ];
    for (w, fallback) in windows {
        let Some((secs, d)) = w.and_then(|w| parse_window(w, now)) else {
            continue;
        };
        let kind = match secs {
            Some(s) if s <= 6.0 * 3600.0 => BucketKind::FiveHour,
            Some(_) => BucketKind::SevenDay,
            None => fallback,
        };
        if r.buckets.iter().any(|b| b.key.kind == kind) {
            continue;
        }
        r.buckets.push(QuotaBucket::new(
            BucketKey::new(kind),
            d.used.clamp(0.0, 100.0),
            d.resets,
        ));
    }
    if let Some(sc) = first(v, &["spend_control", "spend_cap", "individual_spend_cap"]) {
        let used = num(first(sc, &["used_usd", "spent_usd", "used"]));
        let limit = num(first(sc, &["limit_usd", "cap_usd", "limit"]));
        if let (Some(u), Some(l)) = (used, limit) {
            if l > 0.0 {
                let resets = first(sc, &["resets_at", "reset_at"]).and_then(parse_time);
                r.buckets.push(QuotaBucket::new(
                    BucketKey::new(BucketKind::SpendCap),
                    (u / l * 100.0).clamp(0.0, 100.0),
                    resets,
                ));
            }
        }
    }
    r.plan_tier = first(v, &["plan_type", "plan"])
        .and_then(Value::as_str)
        .map(str::to_string);
    r
}

/// Parse `wham/rate-limit-reset-credits` into banked grants (`restarts_week = true`).
pub fn parse_openai_credits(account_id: &str, v: &Value) -> Vec<BankedGrant> {
    let items = match v {
        Value::Array(_) => grant_items(Some(v)),
        _ => grant_items(first(v, &["credits", "reset_credits"]).or(Some(v))),
    };
    items
        .iter()
        .enumerate()
        .filter_map(|(i, g)| parse_grant(account_id, SubscriptionProvider::Codex, i, g, true))
        .collect()
}

pub struct OpenAiPoller {
    http: reqwest::Client,
    config: ConfigStore,
}

impl OpenAiPoller {
    pub fn new(http: reqwest::Client, config: ConfigStore) -> Self {
        Self { http, config }
    }

    fn get(&self, url: String, cred: &OAuthCredential) -> reqwest::RequestBuilder {
        let mut rb = self
            .http
            .get(url)
            .bearer_auth(cred.access_token.expose())
            .header(
                "user-agent",
                concat!("pill-router/", env!("CARGO_PKG_VERSION")),
            );
        if let Some(acct) = &cred.account_ref {
            rb = rb.header("chatgpt-account-id", acct);
        }
        rb
    }
}

#[async_trait]
impl QuotaPoller for OpenAiPoller {
    fn provider(&self) -> SubscriptionProvider {
        SubscriptionProvider::Codex
    }

    async fn poll(
        &self,
        account: &AccountConfig,
        credential: Option<&OAuthCredential>,
    ) -> Result<PollResult, PollError> {
        let Some(cred) = credential else {
            return Ok(PollResult::signin_required());
        };
        let base = self
            .config
            .current()
            .pollers
            .openai_base_url
            .trim_end_matches('/')
            .to_string();
        let resp = self
            .get(format!("{base}/backend-api/wham/usage"), cred)
            .send()
            .await
            .map_err(|e| PollError::Transport(e.to_string()))?;
        if matches!(resp.status().as_u16(), 401 | 403) {
            return Ok(PollResult::unauthorized());
        }
        let usage = read_json(resp).await?;
        let mut r = parse_openai_usage(&usage, now());
        if let Ok(resp) = self
            .get(
                format!("{base}/backend-api/wham/rate-limit-reset-credits"),
                cred,
            )
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>().await {
                    r.grants = parse_openai_credits(&account.id, &v);
                }
            }
        }
        // The credential's plan is coarser than a polled one (Claude Code
        // writes `max` for both 5x and 20x): use it only when nothing is
        // configured, so a failed profile call never downgrades a known plan.
        if r.plan_tier.is_none() && account.plan_tier.trim().is_empty() {
            r.plan_tier = cred.plan_tier.clone();
        }
        r.org_ref = cred.account_ref.clone();
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::grants::GrantClears;
    use serde_json::json;

    #[test]
    fn parses_windows_by_length_and_spend_cap() {
        let now = Utc::now();
        let v = json!({
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": {"used_percent": 100, "limit_window_seconds": 604800, "reset_at": 1893456000},
                "secondary_window": {"used_percent": 12.5, "limit_window_seconds": 18000, "reset_after_seconds": 600}
            },
            "spend_control": {"used_usd": 25, "limit_usd": 100}
        });
        let r = parse_openai_usage(&v, now);
        let seven = r
            .buckets
            .iter()
            .find(|b| b.key.kind == BucketKind::SevenDay)
            .unwrap();
        assert_eq!(seven.used_pct, 100.0);
        let five = r
            .buckets
            .iter()
            .find(|b| b.key.kind == BucketKind::FiveHour)
            .unwrap();
        assert_eq!(five.used_pct, 12.5);
        assert!((five.resets_at.unwrap() - now).num_seconds() >= 599);
        let cap = r
            .buckets
            .iter()
            .find(|b| b.key.kind == BucketKind::SpendCap)
            .unwrap();
        assert_eq!(cap.used_pct, 25.0);
        assert_eq!(r.plan_tier.as_deref(), Some("pro"));
    }

    #[test]
    fn credits_restart_week() {
        let v = json!({"credits": [
            {"id": "rc_1", "expires_at": "2030-01-01T00:00:00Z", "requires_limit": true},
            {"id": "rc_2", "status": "redeemed"}
        ]});
        let g = parse_openai_credits("cx-1", &v);
        assert_eq!(g.len(), 2);
        assert!(g[0].restarts_week && g[0].requires_limit);
        assert_eq!(g[0].id, "cx-1:rc_1");
        assert_eq!(
            g[0].clears,
            vec![GrantClears::FiveHour, GrantClears::SevenDay]
        );
        assert!(!g[1].usable_now);
        let arr = parse_openai_credits("cx-1", &json!([{"id": "x"}]));
        assert_eq!(arr.len(), 1);
    }

    #[test]
    fn spent_credits_are_dropped() {
        let v = json!({"credits": [
            {"id": "spent_left", "resets_left": 0},
            {"id": "spent_count", "count": 0},
            {"id": "spent_qty", "quantity": 0},
            {"id": "negative", "resets_left": -2},
            {"id": "one_left", "resets_left": 1},
            {"id": "two_count", "count": 2},
            {"id": "three_qty", "quantity": 3},
            {"id": "unknown"}
        ]});
        let g = parse_openai_credits("cx-1", &v);
        let ids: Vec<&str> = g.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "cx-1:one_left",
                "cx-1:two_count",
                "cx-1:three_qty",
                "cx-1:unknown"
            ]
        );
        let left: Vec<u32> = g.iter().map(|g| g.resets_left).collect();
        assert_eq!(left, [1, 2, 3, 1], "a credit without a count is one reset");
    }
}
