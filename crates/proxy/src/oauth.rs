//! Opt-in HTTP OAuth executors (Claude Code and Codex only) and provider
//! rate-limit header handling with the monotonic `sent_at` guard.

use chrono::{DateTime, Duration, TimeZone, Utc};
use http::HeaderMap;
use parking_lot::Mutex;
use pill_router_core::config::PollerConfig;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::routing::{LockKind, ModelPoolRouter, account_key};
use pill_router_core::{
    AccountConfig, ApiDialect, CoreError, OAuthCredential, SubscriptionProvider,
};
use serde::Serialize;
use std::collections::HashMap;

/// Compliance guard: the HTTP OAuth path is only for Claude Code / Codex
/// accounts that explicitly opted in. Antigravity and Muse are refused always.
pub fn http_oauth_allowed(account: &AccountConfig) -> Result<(), CoreError> {
    if !account.provider.supports_http_oauth() {
        return Err(CoreError::Compliance(format!(
            "{} accounts are ACP-only; the HTTP OAuth executor is never used for them",
            account.provider
        )));
    }
    if !account.http_oauth_enabled {
        return Err(CoreError::Compliance(format!(
            "account `{}` has not opted in to http_oauth_enabled",
            account.id
        )));
    }
    Ok(())
}

/// A ready-to-send OAuth upstream request.
#[derive(Debug, Clone)]
pub struct OAuthTarget {
    pub url: String,
    pub dialect: ApiDialect,
    pub headers: Vec<(String, String)>,
}

/// Build the endpoint, dialect and headers for an opted-in subscription account.
pub fn oauth_target(
    account: &AccountConfig,
    cred: &OAuthCredential,
    pollers: &PollerConfig,
    client_betas: Option<&str>,
    compact: bool,
) -> Result<OAuthTarget, CoreError> {
    http_oauth_allowed(account)?;
    let bearer = format!("Bearer {}", cred.access_token.expose());
    match account.provider {
        SubscriptionProvider::ClaudeCode => {
            let mut beta = "oauth-2025-04-20".to_string();
            if let Some(b) = client_betas.filter(|b| !b.trim().is_empty()) {
                beta.push(',');
                beta.push_str(b);
            }
            Ok(OAuthTarget {
                url: format!(
                    "{}/v1/messages",
                    pollers.anthropic_base_url.trim_end_matches('/')
                ),
                dialect: ApiDialect::AnthropicMessages,
                headers: vec![
                    ("authorization".into(), bearer),
                    ("anthropic-version".into(), "2023-06-01".into()),
                    ("anthropic-beta".into(), beta),
                ],
            })
        }
        SubscriptionProvider::Codex => {
            let mut headers = vec![("authorization".into(), bearer)];
            if let Some(acct) = &cred.account_ref {
                headers.push(("chatgpt-account-id".into(), acct.clone()));
            }
            let suffix = if compact {
                "/responses/compact"
            } else {
                "/responses"
            };
            Ok(OAuthTarget {
                url: format!(
                    "{}/backend-api/codex{suffix}",
                    pollers.openai_base_url.trim_end_matches('/')
                ),
                dialect: ApiDialect::OpenaiResponses,
                headers,
            })
        }
        // Unreachable: guarded above, kept explicit for the compliance invariant.
        SubscriptionProvider::Antigravity | SubscriptionProvider::Muse => {
            Err(CoreError::Compliance("ACP-only provider".into()))
        }
    }
}

/// One window from the unified rate-limit headers.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WindowStatus {
    /// 0..1
    pub utilization: f64,
    pub reset: Option<DateTime<Utc>>,
}

/// Parsed `anthropic-ratelimit-unified-*` headers.
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct UnifiedRateLimit {
    /// `allowed`, `allowed_warning` or `rejected`.
    pub status: Option<String>,
    pub reset: Option<DateTime<Utc>>,
    pub five_hour: Option<WindowStatus>,
    pub seven_day: Option<WindowStatus>,
    pub representative_claim: Option<String>,
}

impl UnifiedRateLimit {
    pub fn rejected(&self) -> bool {
        self.status.as_deref() == Some("rejected")
    }

    pub fn is_empty(&self) -> bool {
        self.status.is_none() && self.five_hour.is_none() && self.seven_day.is_none()
    }
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok()).map(str::trim)
}

fn epoch(s: &str) -> Option<DateTime<Utc>> {
    if let Ok(n) = s.parse::<i64>() {
        return Utc.timestamp_opt(n, 0).single();
    }
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

pub fn parse_unified_headers(h: &HeaderMap) -> UnifiedRateLimit {
    let p = "anthropic-ratelimit-unified";
    let window = |w: &str| {
        let util =
            header(h, &format!("{p}-{w}-utilization")).and_then(|v| v.parse::<f64>().ok())?;
        Some(WindowStatus {
            utilization: util,
            reset: header(h, &format!("{p}-{w}-reset")).and_then(epoch),
        })
    };
    UnifiedRateLimit {
        status: header(h, &format!("{p}-status")).map(str::to_string),
        reset: header(h, &format!("{p}-reset")).and_then(epoch),
        five_hour: window("5h"),
        seven_day: window("7d"),
        representative_claim: header(h, &format!("{p}-representative-claim")).map(str::to_string),
    }
}

/// Codex usage headers (`x-codex-primary-*` = 5h, `x-codex-secondary-*` = 7d).
pub fn parse_codex_headers(h: &HeaderMap, now: DateTime<Utc>) -> UnifiedRateLimit {
    let window = |w: &str| {
        let pct =
            header(h, &format!("x-codex-{w}-used-percent")).and_then(|v| v.parse::<f64>().ok())?;
        let reset = header(h, &format!("x-codex-{w}-reset-after-seconds"))
            .and_then(|v| v.parse::<i64>().ok())
            .map(|s| now + Duration::seconds(s));
        Some(WindowStatus {
            utilization: pct / 100.0,
            reset,
        })
    };
    let five = window("primary");
    let seven = window("secondary");
    let rejected = [five.as_ref(), seven.as_ref()]
        .into_iter()
        .flatten()
        .any(|w| w.utilization >= 1.0);
    UnifiedRateLimit {
        status: (five.is_some() || seven.is_some())
            .then(|| if rejected { "rejected" } else { "allowed" }.to_string()),
        reset: None,
        five_hour: five,
        seven_day: seven,
        representative_claim: None,
    }
}

/// Applies header-derived quota state with a per-account monotonic guard: data
/// from a request sent before the most recently applied one is ignored.
#[derive(Debug, Default)]
pub struct RateLimitApplier {
    last_applied: Mutex<HashMap<String, DateTime<Utc>>>,
}

impl RateLimitApplier {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when the snapshot was applied to the quota graph.
    pub fn apply(
        &self,
        router: &ModelPoolRouter,
        account: &AccountConfig,
        rl: &UnifiedRateLimit,
        sent_at: DateTime<Utc>,
    ) -> bool {
        if rl.is_empty() {
            return false;
        }
        let key = account_key(&account.id);
        if rl.rejected() {
            // A rejection is always fresh information about *now*.
            let window = match rl.representative_claim.as_deref() {
                Some(c) if c.contains("7d") || c.contains("seven") => rl.seven_day.as_ref(),
                _ => rl.five_hour.as_ref().or(rl.seven_day.as_ref()),
            };
            let until = rl.reset.or(window.and_then(|w| w.reset));
            router.observe_rejection(
                &key,
                LockKind::Hard,
                None,
                until,
                "unified rate limit rejected",
            );
        }
        {
            let mut g = self.last_applied.lock();
            if let Some(prev) = g.get(&account.id) {
                if sent_at < *prev {
                    return false;
                }
            }
            g.insert(account.id.clone(), sent_at);
        }
        let now = router.now();
        let mut q = router
            .quotas()
            .get(&account.id)
            .unwrap_or_else(|| AccountQuota::new(account.id.clone(), account.provider, now));
        for (kind, w) in [
            (BucketKind::FiveHour, &rl.five_hour),
            (BucketKind::SevenDay, &rl.seven_day),
        ] {
            if let Some(w) = w {
                let k = BucketKey::new(kind);
                let mut b = q
                    .bucket(&k)
                    .cloned()
                    .unwrap_or_else(|| QuotaBucket::new(k.clone(), 0.0, None));
                b.used_pct = (w.utilization * 100.0).clamp(0.0, 100.0);
                if w.reset.is_some() {
                    b.resets_at = w.reset;
                }
                q.upsert_bucket(b);
            }
        }
        q.updated_at = now;
        router.quotas().upsert(q);
        if !rl.rejected() {
            router.observe_success(&key, sent_at);
        }
        true
    }
}
