//! Antigravity quota poller.
//!
//! Antigravity meters models in dynamic families (`claude_gpt`, `gemini_argon`,
//! `gemini`, ...), each with a 5h and a 7d window. Three payload shapes are accepted:
//! - `{"families": {"<family>": {"five_hour": {...}, "seven_day": {...}, "status": "...", "models": {...}}}}`
//! - `{"quotas": [{"family", "window": "5h"|"7d", "used_percent" | "remaining_fraction", "reset_time", "status"}]}`
//! - `{"models": {"<model>": {"family"?, "quotaInfo": {"remainingFraction", "resetTime"}}}}`
//!   (per-model entries are aggregated into their family's 5h bucket).
//!
//! `VALIDATION_REQUIRED` anywhere in a family's status marks that family's
//! buckets ineligible; at the top level it flags the whole account.
//!
//! **Compliance:** Antigravity is strictly ACP-only. pill-router never calls
//! Google's internal quota endpoints itself. Quota comes from the official
//! harness: an optional configured status command
//! (`pollers.antigravity_status_command`, run in the account's isolated home
//! with a scrubbed environment, printing one of the JSON shapes above), or
//! otherwise passive harness-observed state.

use async_trait::async_trait;
use pill_router_core::config::AccountConfig;
use pill_router_core::provider::antigravity_family;
use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket, VALIDATION_REQUIRED};
use pill_router_core::{ConfigStore, OAuthCredential, SubscriptionProvider};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;

use super::{PollError, PollResult, QuotaPoller};
use crate::harness::{account_home, provider_command};
use crate::util::{first, num, parse_time};

fn used_of(w: &Value) -> Option<f64> {
    if let Some(u) = num(first(w, &["used_percent", "used_pct", "utilization"])) {
        return Some(u.clamp(0.0, 100.0));
    }
    num(first(w, &["remaining_fraction", "remainingFraction"]))
        .map(|f| ((1.0 - f) * 100.0).clamp(0.0, 100.0))
}

fn resets_of(w: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    first(w, &["resets_at", "reset_time", "resetTime", "reset_at"]).and_then(parse_time)
}

fn mentions_validation(v: &Value) -> bool {
    ["status", "reason", "error", "state"].iter().any(|k| {
        v.get(*k)
            .map(|x| {
                x.to_string()
                    .to_ascii_uppercase()
                    .contains(VALIDATION_REQUIRED)
            })
            .unwrap_or(false)
    })
}

fn window_kind(name: &str) -> Option<BucketKind> {
    match name.to_ascii_lowercase().as_str() {
        "5h" | "five_hour" | "fivehour" | "session" | "hourly" => Some(BucketKind::FamilyFiveHour),
        "7d" | "seven_day" | "sevenday" | "weekly" | "week" => Some(BucketKind::FamilySevenDay),
        _ => None,
    }
}

#[derive(Default)]
struct Agg {
    used: f64,
    resets: Option<chrono::DateTime<chrono::Utc>>,
}

/// Parse an Antigravity quota payload.
pub fn parse_antigravity_quota(v: &Value) -> PollResult {
    let mut r = PollResult::default();
    let mut blocked: BTreeMap<String, bool> = BTreeMap::new();
    let push = |r: &mut PollResult, kind: BucketKind, fam: &str, used: f64, resets| {
        let key = BucketKey::scoped(kind, fam);
        if !r.buckets.iter().any(|b| b.key == key) {
            r.buckets.push(QuotaBucket::new(key, used, resets));
        }
    };

    if let Some(Value::Object(fams)) = v.get("families") {
        for (fam, f) in fams {
            if mentions_validation(f) {
                blocked.insert(fam.clone(), true);
            }
            for (k, kind) in [
                ("five_hour", BucketKind::FamilyFiveHour),
                ("seven_day", BucketKind::FamilySevenDay),
            ] {
                if let Some(w) = f.get(k) {
                    if let Some(u) = used_of(w) {
                        push(&mut r, kind, fam, u, resets_of(w));
                    }
                    if mentions_validation(w) {
                        blocked.insert(fam.clone(), true);
                    }
                }
            }
        }
    }

    if let Some(Value::Array(items)) = v.get("quotas") {
        for q in items {
            let Some(fam) = first(q, &["family", "quota_family"]).and_then(Value::as_str) else {
                continue;
            };
            if mentions_validation(q) {
                blocked.insert(fam.to_string(), true);
            }
            let Some(kind) = first(q, &["window", "period"])
                .and_then(Value::as_str)
                .and_then(window_kind)
            else {
                continue;
            };
            if let Some(u) = used_of(q) {
                push(&mut r, kind, fam, u, resets_of(q));
            }
        }
    }

    if let Some(Value::Object(models)) = v.get("models") {
        let mut agg: BTreeMap<String, Agg> = BTreeMap::new();
        for (model, m) in models {
            let fam = first(m, &["family", "quota_family"])
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| antigravity_family(model));
            let info = first(m, &["quotaInfo", "quota_info"]).unwrap_or(m);
            if mentions_validation(m) || mentions_validation(info) {
                blocked.insert(fam.clone(), true);
            }
            // A model entry with a reset time but no remaining fraction is exhausted.
            let used = used_of(info).or_else(|| resets_of(info).map(|_| 100.0));
            if let Some(u) = used {
                let e = agg.entry(fam).or_default();
                e.used = e.used.max(u);
                let rs = resets_of(info);
                e.resets = match (e.resets, rs) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
            }
        }
        for (fam, a) in agg {
            push(&mut r, BucketKind::FamilyFiveHour, &fam, a.used, a.resets);
        }
    }

    for b in &mut r.buckets {
        if b.key
            .scope
            .as_ref()
            .is_some_and(|s| blocked.contains_key(s))
        {
            b.eligible = false;
            b.ineligible_reason = Some(VALIDATION_REQUIRED.to_string());
        }
    }
    // A blocked family with no reported windows still needs an ineligible marker.
    for fam in blocked.keys() {
        if !r
            .buckets
            .iter()
            .any(|b| b.key.scope.as_deref() == Some(fam))
        {
            let mut b = QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, fam),
                0.0,
                None,
            );
            b.eligible = false;
            b.ineligible_reason = Some(VALIDATION_REQUIRED.to_string());
            r.buckets.push(b);
        }
    }
    r.validation_required = mentions_validation(v)
        || v.get("validation_required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    r.plan_tier = first(v, &["tier", "plan", "plan_tier"])
        .and_then(Value::as_str)
        .map(str::to_string);
    r
}

pub struct AntigravityPoller {
    config: ConfigStore,
    data_dir: PathBuf,
    timeout: std::time::Duration,
}

impl AntigravityPoller {
    pub fn new(config: ConfigStore, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            config,
            data_dir: data_dir.into(),
            timeout: std::time::Duration::from_secs(30),
        }
    }
}

fn signin_text(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    [
        "not logged in",
        "login required",
        "sign in",
        "unauthorized",
        "unauthenticated",
    ]
    .iter()
    .any(|p| l.contains(p))
}

#[async_trait]
impl QuotaPoller for AntigravityPoller {
    fn provider(&self) -> SubscriptionProvider {
        SubscriptionProvider::Antigravity
    }

    async fn poll(
        &self,
        account: &AccountConfig,
        credential: Option<&OAuthCredential>,
    ) -> Result<PollResult, PollError> {
        if credential.is_none() {
            return Ok(PollResult::signin_required());
        }
        let Some(probe) = self
            .config
            .current()
            .pollers
            .antigravity_status_command
            .clone()
        else {
            // No official status surface configured: keep harness-observed state.
            return Ok(PollResult {
                passive: true,
                ..Default::default()
            });
        };
        let home = account_home(
            &self.data_dir,
            SubscriptionProvider::Antigravity,
            &account.id,
        );
        crate::util::create_private_dir(&home).map_err(|e| PollError::Other(e.to_string()))?;
        let mut cmd = provider_command(SubscriptionProvider::Antigravity, &probe.path, &home)
            .map_err(|e| PollError::Other(e.to_string()))?;
        cmd.args(&probe.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = tokio::time::timeout(self.timeout, cmd.output())
            .await
            .map_err(|_| PollError::Transport("antigravity status probe timed out".into()))?
            .map_err(|e| PollError::Other(format!("cannot run `{}`: {e}", probe.path)))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() {
            let all = format!("{stdout}\n{stderr}");
            if all.to_ascii_uppercase().contains(VALIDATION_REQUIRED) {
                return Ok(PollResult {
                    validation_required: true,
                    ..Default::default()
                });
            }
            if signin_text(&all) {
                return Ok(PollResult::signin_required());
            }
            return Err(PollError::Other(format!(
                "antigravity status probe failed: {}",
                stderr.lines().next().unwrap_or("unknown error")
            )));
        }
        let v: Value =
            serde_json::from_str(stdout.trim()).map_err(|e| PollError::Parse(e.to_string()))?;
        Ok(parse_antigravity_quota(&v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn families_shape_with_validation_required() {
        let v = json!({"families": {
            "claude_gpt": {"five_hour": {"used_percent": 40, "resets_at": "2030-01-01T00:00:00Z"},
                           "seven_day": {"used_percent": 10}},
            "gemini_argon": {"status": "VALIDATION_REQUIRED", "five_hour": {"used_percent": 0}},
            "gemini": {"five_hour": {"remaining_fraction": 0.25}}
        }});
        let r = parse_antigravity_quota(&v);
        let get = |k: &str| r.buckets.iter().find(|b| b.key.to_string() == k).unwrap();
        assert_eq!(get("family_five_hour:claude_gpt").used_pct, 40.0);
        assert_eq!(get("family_seven_day:claude_gpt").used_pct, 10.0);
        assert_eq!(get("family_five_hour:gemini").used_pct, 75.0);
        let argon = get("family_five_hour:gemini_argon");
        assert!(!argon.eligible);
        assert_eq!(
            argon.ineligible_reason.as_deref(),
            Some(VALIDATION_REQUIRED)
        );
        assert!(!r.validation_required);
    }

    #[test]
    fn quotas_array_and_models_shapes() {
        let v = json!({
            "quotas": [
                {"family": "claude_gpt", "window": "7d", "used_percent": 55, "reset_time": 1893456000},
                {"family": "gemini", "window": "5h", "remaining_fraction": 1.0}
            ],
            "models": {
                "gemini-4-neon": {"quotaInfo": {"remainingFraction": 0.1, "resetTime": "2030-01-01T00:00:00Z"}},
                "gemini-4-neon-high": {"quotaInfo": {"remainingFraction": 0.5}},
                "claude-opus-5-5": {"quotaInfo": {"remainingFraction": 0.9}, "status": "VALIDATION_REQUIRED"}
            }
        });
        let r = parse_antigravity_quota(&v);
        let get = |k: &str| r.buckets.iter().find(|b| b.key.to_string() == k).unwrap();
        assert_eq!(get("family_seven_day:claude_gpt").used_pct, 55.0);
        assert_eq!(get("family_five_hour:gemini").used_pct, 0.0);
        assert!((get("family_five_hour:gemini_argon").used_pct - 90.0).abs() < 1e-9);
        assert!(!get("family_five_hour:claude_gpt").eligible);
        assert!(!get("family_seven_day:claude_gpt").eligible);
    }

    #[test]
    fn model_with_reset_but_no_remaining_fraction_is_exhausted() {
        let r = parse_antigravity_quota(&json!({"models": {
            "gemini-4-neon": {"quotaInfo": {"resetTime": "2030-01-01T00:00:00Z"}}
        }}));
        assert_eq!(r.buckets[0].used_pct, 100.0);
        assert!(r.buckets[0].resets_at.is_some());
    }

    #[test]
    fn top_level_validation_required() {
        let r = parse_antigravity_quota(&json!({"error": {"status": "VALIDATION_REQUIRED"}}));
        assert!(r.validation_required);
    }
}
