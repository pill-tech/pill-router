//! Plan details Google already sends on every Antigravity quota poll, kept
//! for display only. They are not quota windows, so routing and planning
//! never read them.
//!
//! - `loadCodeAssist`: `paidTier.availableCredits[]`,
//!   `paidTier.quotaAccessOverride{label, description}` and `isWorkspaceUser`.
//! - `retrieveUserQuotaSummary`: `modelAvailabilities{<model>: {state,
//!   explanation}}` and `bankedResets[]` (count and expiry; claiming one is
//!   a write and out of scope here).
//!
//! The last answer is stored in account meta ([`META_PLAN_DETAILS`]) and
//! shown in the portal's account drawer.
//!
//! [`redacted_dump`] renders a raw answer for the debug log with project
//! ids, emails, tokens, account and organization names and URLs removed.

use chrono::{DateTime, Utc};
use pill_router_core::Database;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

use crate::util::{first, num, parse_time};

/// Account meta key holding an Antigravity account's [`PlanDetails`] (JSON).
pub const META_PLAN_DETAILS: &str = "antigravity_plan_details";

/// Most characters kept from one text field Google sends.
const MAX_TEXT: usize = 400;
/// Most model availabilities kept.
const MAX_MODELS: usize = 64;
/// Most banked resets kept.
const MAX_RESETS: usize = 16;
/// Most credit balances kept.
const MAX_CREDITS: usize = 8;
/// Most bytes of one redacted debug dump.
const MAX_DUMP: usize = 16 * 1024;

/// What Google says about an Antigravity account's plan beyond its quota
/// windows. Every field is optional: Google sends most of them only on some
/// plans.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlanDetails {
    /// `loadCodeAssist.isWorkspaceUser`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_user: Option<bool>,
    /// `paidTier.quotaAccessOverride`: how an admin or Google set this
    /// account's quota, in Google's words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_override: Option<QuotaOverride>,
    /// `paidTier.availableCredits`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credits: Vec<Credit>,
    /// `modelAvailabilities`, by model id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_availability: BTreeMap<String, ModelAvailability>,
    /// `bankedResets`, for display (never claimed from here).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub banked_resets: Vec<BankedResetInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Credit {
    /// `creditType`, e.g. `GOOGLE_ONE_AI`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<f64>,
    /// `minimumCreditAmountForUsage`: below it the credits cannot be used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_for_usage: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelAvailability {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BankedResetInfo {
    /// `displayLabel`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimable: Option<bool>,
    /// e.g. `USAGE_BELOW_THRESHOLD`, `PLAN_MANAGER_ONLY`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ineligible_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bucket_ids: Vec<String>,
}

impl PlanDetails {
    pub fn is_empty(&self) -> bool {
        self == &PlanDetails::default()
    }
}

/// A trimmed, non-empty, length-capped text field.
fn text(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?.trim();
    (!s.is_empty()).then(|| s.chars().take(MAX_TEXT).collect())
}

fn boolean(v: Option<&Value>) -> Option<bool> {
    match v? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// A finite, non-negative amount (proto3 JSON sends int64 as a string).
fn amount(v: Option<&Value>) -> Option<f64> {
    num(v).filter(|n| n.is_finite() && *n >= 0.0)
}

fn quota_override(v: &Value) -> Option<QuotaOverride> {
    let o = QuotaOverride {
        label: text(v.get("label")),
        description: text(v.get("description")),
    };
    (o != QuotaOverride::default()).then_some(o)
}

fn credits(v: &Value) -> Vec<Credit> {
    let Some(items) = v.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .map(|c| Credit {
            credit_type: text(first(c, &["creditType", "credit_type"])),
            amount: amount(first(c, &["creditAmount", "credit_amount", "amount"])),
            minimum_for_usage: amount(first(
                c,
                &[
                    "minimumCreditAmountForUsage",
                    "minimumUsableCreditAmount",
                    "minimum_credit_amount_for_usage",
                ],
            )),
        })
        .filter(|c| c != &Credit::default())
        .take(MAX_CREDITS)
        .collect()
}

fn availability(v: &Value) -> ModelAvailability {
    ModelAvailability {
        state: text(v.get("state")),
        explanation: text(v.get("explanation")),
    }
}

/// `{"<model>": {state, explanation}}`, or a list of entries naming their
/// model.
fn model_availability(v: &Value) -> BTreeMap<String, ModelAvailability> {
    let pairs: Vec<(String, ModelAvailability)> = match v {
        Value::Object(m) => m
            .iter()
            .map(|(k, e)| (k.trim().chars().take(MAX_TEXT).collect(), availability(e)))
            .collect(),
        Value::Array(items) => items
            .iter()
            .filter_map(|e| {
                let model = text(first(e, &["model", "modelId", "model_id"]))?;
                Some((model, availability(e)))
            })
            .collect(),
        _ => Vec::new(),
    };
    pairs
        .into_iter()
        .filter(|(k, a)| !k.is_empty() && a != &ModelAvailability::default())
        .take(MAX_MODELS)
        .collect()
}

fn banked_resets(v: &Value) -> Vec<BankedResetInfo> {
    let Some(items) = v.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .map(|r| BankedResetInfo {
            label: text(first(r, &["displayLabel", "display_label"])),
            expires_at: first(r, &["expireTime", "expire_time"]).and_then(parse_time),
            claimable: boolean(r.get("claimable")),
            ineligible_reason: text(first(r, &["ineligibleReason", "ineligible_reason"])),
            remaining: num(first(r, &["remainingCount", "remaining_count"]))
                .filter(|n| n.is_finite() && *n >= 0.0)
                .map(|n| n.min(f64::from(u32::MAX)) as u32),
            bucket_ids: first(r, &["bucketIds", "bucket_ids"])
                .and_then(Value::as_array)
                .map(|ids| ids.iter().filter_map(|i| text(Some(i))).take(16).collect())
                .unwrap_or_default(),
        })
        .filter(|r| r != &BankedResetInfo::default())
        .take(MAX_RESETS)
        .collect()
}

/// The plan details of one `loadCodeAssist` answer and one
/// `retrieveUserQuotaSummary` answer (either may be missing). Fields are read
/// from `paidTier` first, then from the top level.
pub fn parse_plan_details(assist: Option<&Value>, summary: Option<&Value>) -> PlanDetails {
    let mut d = PlanDetails::default();
    if let Some(a) = assist {
        let paid = a.get("paidTier");
        let pick = |keys: &[&str]| paid.and_then(|p| first(p, keys)).or_else(|| first(a, keys));
        d.workspace_user = boolean(pick(&["isWorkspaceUser", "is_workspace_user"]));
        d.quota_override =
            pick(&["quotaAccessOverride", "quota_access_override"]).and_then(quota_override);
        d.credits = pick(&["availableCredits", "available_credits"])
            .map(credits)
            .unwrap_or_default();
    }
    if let Some(s) = summary {
        d.model_availability = first(s, &["modelAvailabilities", "model_availabilities"])
            .map(model_availability)
            .unwrap_or_default();
        d.banked_resets = first(s, &["bankedResets", "banked_resets"])
            .map(banked_resets)
            .unwrap_or_default();
    }
    d
}

/// The account's stored [`PlanDetails`], when a poll recorded some.
pub fn stored_plan_details(db: &Database, account_id: &str) -> Option<PlanDetails> {
    let raw = db.account_meta(account_id, META_PLAN_DETAILS).ok()??;
    serde_json::from_str::<PlanDetails>(&raw)
        .ok()
        .filter(|d| !d.is_empty())
}

/// Keys whose string values are never logged (matched case-insensitively,
/// anywhere in the key).
const REDACTED_KEYS: &[&str] = &[
    "project",
    "email",
    "token",
    "secret",
    "account",
    "organization",
    "user",
    "uri",
    "url",
    "resetid",
    "session",
];
const REDACTED: &str = "<redacted>";

/// Keys shown although they match [`REDACTED_KEYS`] (compared without case
/// or `_`): a per-model window's `tokenType` names a unit (`REQUESTS`), never
/// a credential. Only an enum-shaped value ([`enum_shaped`]) is shown, and it
/// still goes through the string rules; anything else stays hidden.
const SHOWN_KEYS: &[&str] = &["tokentype"];

/// A non-empty string of upper-case letters and `_` only, as a protobuf enum
/// name (`REQUESTS`): never an opaque token.
fn enum_shaped(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_uppercase() || c == b'_'))
}

/// `v` with identifying values replaced: the string or number value of any
/// key naming a project, email, token, account, organization, user or URL
/// (a project number is a number), any string that holds an `@`, a URL or a
/// `projects/` path, and any string or number holding one of `known` (ids
/// the caller knows, such as the account's project id, wherever they turn
/// up). Booleans, other numbers and the shape stay as they are.
pub fn redacted(v: &Value, known: &[&str]) -> Value {
    let known: Vec<String> = known
        .iter()
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty())
        .collect();
    let holds_known = |l: &str| known.iter().any(|k| l.contains(k.as_str()));
    let walk_string = |s: &str| {
        let l = s.to_ascii_lowercase();
        if s.contains('@') || l.contains("://") || l.contains("projects/") || holds_known(&l) {
            Value::String(REDACTED.into())
        } else {
            Value::String(s.to_string())
        }
    };
    fn walk(
        v: &Value,
        hidden: bool,
        string: &dyn Fn(&str) -> Value,
        known: &dyn Fn(&str) -> bool,
    ) -> Value {
        match v {
            Value::String(_) | Value::Number(_) if hidden => Value::String(REDACTED.into()),
            Value::String(s) => string(s),
            Value::Number(n) if known(&n.to_string()) => Value::String(REDACTED.into()),
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|i| walk(i, hidden, string, known))
                    .collect(),
            ),
            Value::Object(m) => {
                let mut out = Map::new();
                for (k, e) in m {
                    let l = k.to_ascii_lowercase();
                    let shown = SHOWN_KEYS.contains(&l.replace('_', "").as_str());
                    let hide = hidden
                        || if shown {
                            !enum_shaped(e)
                        } else {
                            REDACTED_KEYS.iter().any(|r| l.contains(r))
                        };
                    out.insert(k.clone(), walk(e, hide, string, known));
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }
    walk(v, false, &walk_string, &holds_known)
}

/// [`redacted`] `v` as one line of JSON for the debug log, capped at
/// [`MAX_DUMP`] bytes.
pub fn redacted_dump(v: &Value, known: &[&str]) -> String {
    let mut s = redacted(v, known).to_string();
    if s.len() > MAX_DUMP {
        let mut end = MAX_DUMP;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str("…(truncated)");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A Workspace `loadCodeAssist` answer with every field this module reads.
    fn workspace_assist() -> Value {
        json!({
            "currentTier": {"id": "standard-tier"},
            "paidTier": {
                "id": "ws-gemini-teams-premium-tier",
                "name": "Gemini Teams Premium",
                "availableCredits": [
                    {"creditType": "GOOGLE_ONE_AI", "creditAmount": "1250",
                     "minimumCreditAmountForUsage": "50"}
                ],
                "quotaAccessOverride": {
                    "label": "Managed by your admin",
                    "description": "Your Workspace admin sets Gemini usage for your team."
                },
                "manageSubscriptionUri": "https://example.invalid/manage?u=someone@example.invalid"
            },
            "isWorkspaceUser": true,
            "cloudaicompanionProject": "proj-secret-123",
            "gcpManaged": false
        })
    }

    fn workspace_summary() -> Value {
        json!({
            "groups": [
                {"displayName": "Gemini Models",
                 "description": "Gemini quota + optional admin-managed PAYG overages",
                 "buckets": []}
            ],
            "modelAvailabilities": {
                "gemini-4-neon": {"state": "AVAILABLE"},
                "claude-opus-5-5": {"state": "UNAVAILABLE",
                                    "explanation": "Not included in base quota."},
                "": {"state": "AVAILABLE"}
            },
            "bankedResets": [
                {"resetId": "r-1", "displayLabel": "Weekly reset", "expireTime": "2030-01-01T00:00:00Z",
                 "claimable": false, "ineligibleReason": "PLAN_MANAGER_ONLY", "remainingCount": 2,
                 "bucketIds": ["gemini-weekly"]}
            ]
        })
    }

    #[test]
    fn workspace_answers_give_every_plan_detail() {
        let d = parse_plan_details(Some(&workspace_assist()), Some(&workspace_summary()));
        assert_eq!(d.workspace_user, Some(true));
        let o = d.quota_override.as_ref().unwrap();
        assert_eq!(o.label.as_deref(), Some("Managed by your admin"));
        assert!(
            o.description
                .as_deref()
                .unwrap()
                .contains("Workspace admin")
        );
        assert_eq!(
            d.credits,
            vec![Credit {
                credit_type: Some("GOOGLE_ONE_AI".into()),
                amount: Some(1250.0),
                minimum_for_usage: Some(50.0),
            }]
        );
        assert_eq!(d.model_availability.len(), 2, "a blank model id is skipped");
        assert_eq!(
            d.model_availability["claude-opus-5-5"]
                .explanation
                .as_deref(),
            Some("Not included in base quota.")
        );
        let r = &d.banked_resets[0];
        assert_eq!(r.label.as_deref(), Some("Weekly reset"));
        assert_eq!(r.claimable, Some(false));
        assert_eq!(r.ineligible_reason.as_deref(), Some("PLAN_MANAGER_ONLY"));
        assert_eq!(r.remaining, Some(2));
        assert_eq!(r.bucket_ids, vec!["gemini-weekly".to_string()]);
        assert!(r.expires_at.is_some());
        // Round-trips through account meta.
        let back: PlanDetails = serde_json::from_str(&serde_json::to_string(&d).unwrap()).unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn ultra_answers_without_the_new_fields_give_no_details() {
        let assist = json!({
            "currentTier": {"id": "g1-ultra-tier"},
            "paidTier": {"id": "g1-ultra-tier", "name": "Google AI Ultra"},
            "cloudaicompanionProject": "p-1"
        });
        let summary = json!({"groups": [{"displayName": "Gemini Models", "buckets": [
            {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.5}
        ]}]});
        let d = parse_plan_details(Some(&assist), Some(&summary));
        assert!(d.is_empty(), "{d:?}");
        assert!(parse_plan_details(None, None).is_empty());
        // Nothing to serialize: an empty object.
        assert_eq!(serde_json::to_value(&d).unwrap(), json!({}));
    }

    #[test]
    fn odd_shapes_are_tolerated() {
        let assist = json!({
            "isWorkspaceUser": "true",
            "availableCredits": [{"creditType": "GOOGLE_ONE_AI", "creditAmount": -5}, {}],
            "quotaAccessOverride": {"label": "  "}
        });
        let summary = json!({
            "modelAvailabilities": [{"modelId": "gemini-4-carbon", "state": "QUOTA_EXHAUSTED"}],
            "bankedResets": "not a list"
        });
        let d = parse_plan_details(Some(&assist), Some(&summary));
        assert_eq!(d.workspace_user, Some(true));
        assert_eq!(d.credits.len(), 1);
        assert_eq!(d.credits[0].amount, None, "a negative amount is dropped");
        assert_eq!(d.quota_override, None);
        assert_eq!(
            d.model_availability["gemini-4-carbon"].state.as_deref(),
            Some("QUOTA_EXHAUSTED")
        );
        assert!(d.banked_resets.is_empty());
    }

    #[test]
    fn model_ids_from_keys_are_capped() {
        let long = "m".repeat(MAX_TEXT * 3);
        let one = json!({"modelAvailabilities": {long.clone(): {"state": "AVAILABLE"}}});
        let d = parse_plan_details(None, Some(&one));
        let keys: Vec<&String> = d.model_availability.keys().collect();
        assert_eq!(keys, vec![&long[..MAX_TEXT].to_string()]);

        let mut models = serde_json::Map::new();
        for i in 0..MAX_MODELS * 2 {
            models.insert(format!("gemini-{i}"), json!({"state": "AVAILABLE"}));
        }
        let summary = json!({"modelAvailabilities": models});
        let d = parse_plan_details(None, Some(&summary));
        assert_eq!(d.model_availability.len(), MAX_MODELS);
    }

    #[test]
    fn the_debug_dump_holds_no_project_email_token_or_url() {
        let mut assist = workspace_assist();
        assist["access_token"] = json!("ya29.secret");
        assist["userEmail"] = json!("person@example.invalid");
        assist["note"] = json!("contact admin@example.invalid");
        assist["parent"] = json!("projects/123/locations/us");
        assist["projectNumber"] = json!(987654321012_u64);
        assist["userCount"] = json!(31337);
        // The project id where no key names it, and as a bare number.
        assist["notice"] = json!("quota for known-proj-77 changed");
        assist["ids"] = json!([555000111]);
        let dump = redacted_dump(&assist, &["known-proj-77", "555000111", " "]);
        for leak in [
            "proj-secret-123",
            "ya29",
            "@example.invalid",
            "https://",
            "projects/123",
            "987654321012",
            "31337",
            "known-proj-77",
            "555000111",
        ] {
            assert!(!dump.contains(leak), "{leak} leaked: {dump}");
        }
        // The shape and the plan stay readable.
        for kept in [
            "ws-gemini-teams-premium-tier",
            "GOOGLE_ONE_AI",
            "\"isWorkspaceUser\":true",
            "Managed by your admin",
            "cloudaicompanionProject",
        ] {
            assert!(dump.contains(kept), "{kept} missing: {dump}");
        }
        let summary = redacted_dump(&workspace_summary(), &[]);
        assert!(!summary.contains("r-1"), "{summary}");
        assert!(summary.contains("PLAN_MANAGER_ONLY"));
        // A per-model window's unit stays readable; credentials beside it
        // (and a token-type value that is not enum-shaped) do not.
        let quota = redacted_dump(
            &json!({"buckets": [
                {"modelId": "gemini-4-carbon", "tokenType": "REQUESTS",
                 "token_type": "WTUS", "idToken": "eyJ-secret"},
                {"tokenType": "someone@example.invalid"},
                {"tokenType": "ya29.opaque-Value_1"},
                {"tokenType": {"value": "NESTED"}},
                {"tokenType": 7}
            ]}),
            &[],
        );
        assert!(quota.contains("\"tokenType\":\"REQUESTS\""), "{quota}");
        assert!(quota.contains("\"token_type\":\"WTUS\""), "{quota}");
        for leak in ["eyJ-secret", "@example.invalid", "ya29", "NESTED", ":7"] {
            assert!(!quota.contains(leak), "{leak} leaked: {quota}");
        }
    }

    #[test]
    fn a_huge_dump_is_capped() {
        let v = json!({"groups": [{"description": "é".repeat(MAX_DUMP)}]});
        let dump = redacted_dump(&v, &[]);
        assert!(dump.len() <= MAX_DUMP + "…(truncated)".len());
        assert!(dump.ends_with("…(truncated)"));
    }
}
