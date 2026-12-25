//! Codex (ChatGPT OAuth) usage poller.
//!
//! `GET {base}/backend-api/wham/usage` reports `plan_type` and a `rate_limit`
//! object with `primary_window` / `secondary_window`, each carrying
//! `used_percent`, `limit_window_seconds` and `reset_at` (unix) or
//! `reset_after_seconds`. An optional `spend_control` object reports an
//! individual spend cap. `GET {base}/backend-api/wham/rate-limit-reset-credits`
//! lists banked reset credits; redeeming one restarts the 7d clock. When that
//! second request fails, the resets are unknown, not none
//! ([`GrantsRead::Unknown`]).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use pill_router_core::config::AccountConfig;
use pill_router_core::grants::BankedGrant;
use pill_router_core::netguard::{Destination, OutboundClient, error_text};
use pill_router_core::quota::{
    BucketKey, BucketKind, QuotaBucket, UsageWindow, file_usage_windows,
};
use pill_router_core::{ConfigStore, OAuthCredential, SubscriptionProvider};
use serde_json::Value;

use super::anthropic::{grant_list, listed_counts, now, parse_grant};
use super::{GrantsRead, PollError, PollResult, QuotaPoller, read_json};
use crate::util::{first, num, parse_time, secs_from};

fn parse_window(w: &Value, now: DateTime<Utc>) -> Option<UsageWindow> {
    if !w.is_object() {
        return None;
    }
    let used_pct = num(first(w, &["used_percent", "used_pct", "utilization"]))?;
    let length_secs = num(first(w, &["limit_window_seconds", "window_seconds"]));
    let resets_at = first(w, &["reset_at", "resets_at"])
        .and_then(parse_time)
        .or_else(|| num(w.get("reset_after_seconds")).and_then(|s| secs_from(now, s)));
    Some(UsageWindow {
        used_pct,
        resets_at,
        length_secs,
    })
}

/// Parse `wham/usage` into buckets (5h, 7d, optional spend cap) and plan tier.
///
/// The windows are filed by [`file_usage_windows`], the same rule the Codex
/// response headers use, so polls and requests fill the same buckets.
pub fn parse_openai_usage(v: &Value, now: DateTime<Utc>) -> PollResult {
    let mut r = PollResult::default();
    let rl = v.get("rate_limit").unwrap_or(v);
    let window = |keys: &[&str]| first(rl, keys).and_then(|w| parse_window(w, now));
    let filed = file_usage_windows(
        window(&["primary_window", "primary"]),
        window(&["secondary_window", "secondary"]),
    );
    if let Some((slot, dropped)) = &filed.dropped {
        tracing::debug!(
            slot = slot.as_str(),
            dropped_used_pct = dropped.used_pct,
            dropped_window_seconds = dropped.length_secs,
            "codex usage poll: both windows map to one slot; keeping the more constraining one"
        );
    }
    for (kind, w) in [
        (BucketKind::FiveHour, filed.five_hour),
        (BucketKind::SevenDay, filed.seven_day),
    ] {
        if let Some(w) = w {
            r.buckets.push(QuotaBucket::new(
                BucketKey::new(kind),
                w.used_pct.clamp(0.0, 100.0),
                w.resets_at,
            ));
        }
    }
    if let Some(sc) = first(v, &["spend_control", "spend_cap", "individual_spend_cap"]) {
        let used = num(first(sc, &["used_usd", "spent_usd", "used"]));
        let limit = num(first(sc, &["limit_usd", "cap_usd", "limit"]));
        if let (Some(u), Some(l)) = (used, limit)
            && l > 0.0
        {
            let resets = first(sc, &["resets_at", "reset_at"]).and_then(parse_time);
            r.buckets.push(QuotaBucket::new(
                BucketKey::new(BucketKind::SpendCap),
                (u / l * 100.0).clamp(0.0, 100.0),
                resets,
            ));
        }
    }
    r.plan_tier = first(v, &["plan_type", "plan"])
        .and_then(Value::as_str)
        .map(str::to_string);
    r
}

/// The list of credits in a `wham/rate-limit-reset-credits` answer. `None`: it
/// holds none, so it does not say what is banked.
fn credit_list(v: &Value) -> Option<&[Value]> {
    grant_list(first(v, &["credits", "reset_credits"]).unwrap_or(v))
}

/// Parse `wham/rate-limit-reset-credits` into banked grants (`restarts_week = true`).
/// `None`: the answer holds no list.
pub fn parse_openai_credits(account_id: &str, v: &Value) -> Option<Vec<BankedGrant>> {
    let grants = credit_list(v)?
        .iter()
        .filter_map(|g| parse_grant(account_id, SubscriptionProvider::Codex, g, true))
        .collect();
    Some(grants)
}

/// The longest the reset list may take, well under what a whole poll may
/// ([`super::DEFAULT_POLL_TIMEOUT`]): one that hangs is unknown, and the usage
/// read before it still counts.
const RESET_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How often the "reset list did not load" warning repeats per account while
/// it lasts.
const RESET_LIST_WARN_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

pub struct OpenAiPoller {
    http: OutboundClient,
    config: ConfigStore,
    reset_list_timeout: std::time::Duration,
    /// Accounts whose reset list did not load the last time, and when that
    /// was last logged.
    reset_list_warned: parking_lot::Mutex<std::collections::HashMap<String, std::time::Instant>>,
}

impl OpenAiPoller {
    pub fn new(http: OutboundClient, config: ConfigStore) -> Self {
        Self {
            http,
            config,
            reset_list_timeout: RESET_LIST_TIMEOUT,
            reset_list_warned: Default::default(),
        }
    }

    /// How long the reset list may take (tests shorten it).
    pub fn with_reset_list_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.reset_list_timeout = timeout;
        self
    }

    /// Reads the account's banked resets into `r`, with what the list is worth.
    /// Else why nobody knows them (no body, no token).
    async fn reset_list(
        &self,
        base: &str,
        account_id: &str,
        cred: &OAuthCredential,
        r: &mut PollResult,
    ) -> Result<(), String> {
        let url = format!("{base}/backend-api/wham/rate-limit-reset-credits");
        let resp = self
            .get(url, cred)
            .map_err(|e| e.to_string())?
            .timeout(self.reset_list_timeout)
            .send()
            .await
            .map_err(error_text)?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("HTTP {}", status.as_u16()));
        }
        let body = resp.bytes().await.map_err(error_text)?;
        let v: Value =
            serde_json::from_slice(&body).map_err(|_| "the answer is not JSON".to_string())?;
        let no_list = || "the answer holds no list".to_string();
        let items = credit_list(&v).ok_or_else(no_list)?;
        r.grants = parse_openai_credits(account_id, &v).ok_or_else(no_list)?;
        r.grants_read = GrantsRead::of_list(items);
        r.listed_counts = listed_counts(account_id, items);
        Ok(())
    }

    /// Note that the reset list of `account_id` did not load. Whether to log
    /// it: when it starts and then once per [`RESET_LIST_WARN_EVERY`], not on
    /// every poll.
    fn reset_list_warning_due(&self, account_id: &str) -> bool {
        let now = std::time::Instant::now();
        let mut warned = self.reset_list_warned.lock();
        if warned
            .get(account_id)
            .is_some_and(|t| now.duration_since(*t) < RESET_LIST_WARN_EVERY)
        {
            return false;
        }
        warned.insert(account_id.to_string(), now);
        true
    }

    fn get(
        &self,
        url: String,
        cred: &OAuthCredential,
    ) -> Result<reqwest::RequestBuilder, PollError> {
        let mut rb = self
            .http
            .get(Destination::Account, url)
            .map_err(|why| PollError::Transport(why.to_string()))?
            .bearer_auth(cred.access_token.expose())
            .header(
                "user-agent",
                concat!("pill-router/", env!("CARGO_PKG_VERSION")),
            );
        if let Some(acct) = &cred.account_ref {
            rb = rb.header("chatgpt-account-id", acct);
        }
        Ok(rb)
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
            .openai_base()
            .map_err(|e| PollError::Transport(e.to_string()))?
            .to_string();
        let resp = self
            .get(format!("{base}/backend-api/wham/usage"), cred)?
            .send()
            .await
            .map_err(|e| PollError::Transport(error_text(e)))?;
        if matches!(resp.status().as_u16(), 401 | 403) {
            return Ok(PollResult::unauthorized());
        }
        let usage = read_json(resp).await?;
        let mut r = parse_openai_usage(&usage, now());
        match self.reset_list(&base, &account.id, cred, &mut r).await {
            Ok(()) => {
                self.reset_list_warned.lock().remove(&account.id);
            }
            Err(why) => {
                if self.reset_list_warning_due(&account.id) {
                    tracing::warn!(
                        account_id = %account.id,
                        reason = %why,
                        "the list of banked resets did not load; keeping the ones last known"
                    );
                }
                r.grants_read = GrantsRead::Unknown;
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

    fn bucket(r: &PollResult, kind: BucketKind) -> Option<&QuotaBucket> {
        r.buckets.iter().find(|b| b.key.kind == kind)
    }

    #[test]
    fn placeholder_window_is_skipped_like_the_headers() {
        let now = Utc::now();
        for secondary in [
            json!({"used_percent": 0, "limit_window_seconds": 0, "reset_after_seconds": 0}),
            json!({"used_percent": 0, "reset_after_seconds": 0}),
        ] {
            let v = json!({"rate_limit": {
                "primary_window": {"used_percent": 37, "limit_window_seconds": 604800, "reset_after_seconds": 400000},
                "secondary_window": secondary
            }});
            let r = parse_openai_usage(&v, now);
            assert_eq!(bucket(&r, BucketKind::SevenDay).unwrap().used_pct, 37.0);
            assert!(bucket(&r, BucketKind::FiveHour).is_none());
            assert_eq!(r.buckets.len(), 1);
        }
    }

    #[test]
    fn windows_up_to_a_day_are_five_hour_and_collisions_keep_the_higher() {
        let now = Utc::now();
        // An 8h window is the short window (it was 7d under the old 6h rule).
        let v = json!({"rate_limit": {
            "primary_window": {"used_percent": 20, "limit_window_seconds": 28800},
            "secondary_window": {"used_percent": 50, "limit_window_seconds": 604800}
        }});
        let r = parse_openai_usage(&v, now);
        assert_eq!(bucket(&r, BucketKind::FiveHour).unwrap().used_pct, 20.0);
        assert_eq!(bucket(&r, BucketKind::SevenDay).unwrap().used_pct, 50.0);
        // Two weekly windows: the higher one wins, not the first.
        let v = json!({"rate_limit": {
            "primary_window": {"used_percent": 20, "limit_window_seconds": 604800},
            "secondary_window": {"used_percent": 70, "limit_window_seconds": 172800}
        }});
        let r = parse_openai_usage(&v, now);
        assert_eq!(bucket(&r, BucketKind::SevenDay).unwrap().used_pct, 70.0);
        assert!(bucket(&r, BucketKind::FiveHour).is_none());
        // An unlabeled window takes the slot the labeled one leaves free.
        let v = json!({"rate_limit": {
            "primary_window": {"used_percent": 37, "limit_window_seconds": 604800},
            "secondary_window": {"used_percent": 5}
        }});
        let r = parse_openai_usage(&v, now);
        assert_eq!(bucket(&r, BucketKind::SevenDay).unwrap().used_pct, 37.0);
        assert_eq!(bucket(&r, BucketKind::FiveHour).unwrap().used_pct, 5.0);
    }

    #[test]
    fn out_of_range_reset_after_seconds_drops_the_reset() {
        let now = Utc::now();
        for s in [json!(9.3e18), json!(-9.3e18), json!(9.0e15)] {
            let v = json!({"rate_limit": {
                "primary_window": {"used_percent": 10, "limit_window_seconds": 18000, "reset_after_seconds": s}
            }});
            let r = parse_openai_usage(&v, now);
            let five = bucket(&r, BucketKind::FiveHour).unwrap();
            assert_eq!(five.used_pct, 10.0);
            assert_eq!(five.resets_at, None, "{s}");
        }
    }

    #[test]
    fn a_reset_years_away_keeps_the_usage_without_a_reset() {
        let now = Utc::now();
        // Seconds from now, and a point in time (read as milliseconds).
        for (key, v) in [
            ("reset_after_seconds", json!(1.8e12)),
            ("reset_after_seconds", json!(366 * 86400 + 1)),
            ("reset_at", json!(1.8e15)),
        ] {
            let r = parse_openai_usage(
                &json!({"rate_limit": {"primary_window":
                    {"used_percent": 10, "limit_window_seconds": 18000, key: v}}}),
                now,
            );
            let five = bucket(&r, BucketKind::FiveHour).unwrap();
            assert_eq!((five.used_pct, five.resets_at), (10.0, None), "{key} {v}");
        }
    }

    #[test]
    fn credits_restart_week() {
        let v = json!({"credits": [
            {"id": "rc_1", "expires_at": "2030-01-01T00:00:00Z", "requires_limit": true},
            {"id": "rc_2", "status": "redeemed"}
        ]});
        let g = parse_openai_credits("cx-1", &v).unwrap();
        assert_eq!(g.len(), 2);
        assert!(g[0].restarts_week && g[0].requires_limit);
        assert_eq!(g[0].id, "cx-1:rc_1");
        assert_eq!(
            g[0].clears,
            vec![GrantClears::FiveHour, GrantClears::SevenDay]
        );
        assert!(!g[1].usable_now);
        let arr = parse_openai_credits("cx-1", &json!([{"id": "x"}])).unwrap();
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
        let g = parse_openai_credits("cx-1", &v).unwrap();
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

    #[test]
    fn an_answer_without_a_list_is_not_an_empty_one() {
        for v in [json!([]), json!({"credits": []}), json!({"items": []})] {
            assert_eq!(parse_openai_credits("cx-1", &v), Some(vec![]), "{v}");
        }
        for v in [
            json!(null),
            json!({}),
            json!({"credits": null}),
            json!({"credits": {}}),
            json!({"credits": 2}),
            json!({"error": "busy"}),
        ] {
            assert_eq!(parse_openai_credits("cx-1", &v), None, "{v}");
        }
    }

    #[test]
    fn what_the_grants_are_worth_is_only_serialized_when_not_listed() {
        for (read, text) in [
            (GrantsRead::Listed, None),
            (GrantsRead::Unproven, Some("unproven")),
            (GrantsRead::Missing, Some("missing")),
            (GrantsRead::Unknown, Some("unknown")),
        ] {
            let r = PollResult {
                grants_read: read,
                ..Default::default()
            };
            let v = serde_json::to_value(&r).unwrap();
            assert_eq!(v.get("grants_read").and_then(Value::as_str), text);
            assert_eq!(serde_json::from_value::<PollResult>(v).unwrap(), r);
        }
    }

    #[test]
    fn a_reset_list_that_keeps_failing_is_logged_once() {
        let config = ConfigStore::new(Default::default(), None).unwrap();
        let http = OutboundClient::new(std::time::Duration::from_secs(1));
        let p = OpenAiPoller::new(http, config);
        assert!(p.reset_list_warning_due("cx-1"));
        assert!(!p.reset_list_warning_due("cx-1"));
        assert!(p.reset_list_warning_due("cx-2"));
        // It loaded in between: news again.
        p.reset_list_warned.lock().remove("cx-1");
        assert!(p.reset_list_warning_due("cx-1"));
        assert!(!p.reset_list_warning_due("cx-2"));
    }
}
